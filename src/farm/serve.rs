//! The daemon's side of the farm requests: from a client over its control session
//! ([`peer_request`]), and from this machine's CLI ([`control`]), which acts here or
//! through this daemon's own session to a configured peer.

use super::{FarmControl, FarmControlReply, FarmReply, FarmRequest};
use crate::daemon::state::State;
use crate::remote::peers::PeerHandle;
use crate::remote::proto::{PeerMsg, PeerReply};
use std::path::Path;
use std::time::Duration;

/// How long a farm request on a session may take (a doctor run, a cache clear).
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(180);
/// Log lines a request returns at most.
pub const LOG_LINES_MAX: u32 = 2000;
/// Bytes of log a request reads at most, from the end.
const LOG_BYTES_MAX: u64 = 4 << 20;
/// What a log request reads at a time, from the end of a file.
const LOG_CHUNK: u64 = 64 << 10;
/// Farm requests one session may have under way at once; past it, refused.
pub const SESSION_REQUESTS_MAX: usize = 4;
/// Characters of a member's note this machine logs.
const NOTE_MAX: usize = 200;
/// `mmrc doctor` runs this machine serves at once, for all sessions; past it, refused.
const DOCTORS_MAX: usize = 2;
/// How long a doctor run may take: it says so before the machine that asked gives up
/// ([`REQUEST_TIMEOUT`]). One that hangs (a dead network drive) must not count for good.
const DOCTOR_TIME: Duration = Duration::from_secs(170);

/// The doctor runs under way.
static DOCTORS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// `req` as member `key` sent it: its `by` is that member's name, and only an admin may act, or
/// read this machine's log and doctor report.
pub fn as_member(
    state: &State,
    key: &crate::net::identity::PublicKey,
    req: FarmRequest,
) -> Result<FarmRequest, String> {
    let name = state
        .membership
        .name_of(key)
        .unwrap_or_else(|| crate::net::identity::fingerprint(key));
    let only_admins = match &req {
        FarmRequest::Act { .. } => Some("acts on other machines"),
        FarmRequest::Log { .. } => Some("reads another machine's log"),
        FarmRequest::Doctor => Some("reads another machine's doctor report"),
        FarmRequest::Details | FarmRequest::Note { .. } => None,
    };
    if let Some(what) = only_admins.filter(|_| !state.membership.view().is_admin(key)) {
        return Err(format!(
            "{name} is a worker in the farm: only an admin {what}"
        ));
    }
    Ok(match req {
        FarmRequest::Act { action, from, .. } => FarmRequest::Act {
            action,
            by: name,
            from: super::from_text(&from),
        },
        FarmRequest::Note { text, .. } => FarmRequest::Note {
            by: name,
            text: (text.chars().filter(|c| !c.is_control()).take(NOTE_MAX)).collect(),
        },
        other => other,
    })
}

/// Answer a farm request from a client over its control session.
pub fn peer_request(state: &State, req: FarmRequest) -> FarmReply {
    match req {
        FarmRequest::Details => FarmReply::Details(Box::new(state.farm.details(state))),
        FarmRequest::Log { lines } => FarmReply::Log(log_tail(state, lines)),
        FarmRequest::Doctor => match doctor(state) {
            Ok(t) => FarmReply::Doctor(t),
            Err(e) => FarmReply::Refused(e),
        },
        FarmRequest::Note { by, text } => {
            tracing::info!("farm: {by}: {text}");
            FarmReply::Done("noted".into())
        }
        FarmRequest::Act { action, by, from } => {
            if !state.cfg().remote_admin() {
                return FarmReply::Refused(format!(
                    "{} is view-only from other machines (remote_admin = false)",
                    super::host_name(&state.opts.hooks)
                ));
            }
            match super::actions::apply(state, &action, &by, &from) {
                Ok(t) => FarmReply::Done(super::scrub(&t)),
                Err(e) => FarmReply::Refused(super::scrub(&e)),
            }
        }
    }
}

/// Paths in text that leaves this machine lose their user part (the privacy rule): this
/// account's home and any `/Users/<name>` or `/home/<name>` become `~`.
pub fn redact(text: &str) -> String {
    redact_home(text, &crate::fsutil::home_dir())
}

/// [`redact`] with the home dir `home`. The home is matched in any ASCII case and with either
/// separator, and a user's dir under `/Users/`, `/home/` or a drive's `\Users\` (either
/// separator, any case) becomes `~`, its drive letter dropped.
fn redact_home(text: &str, home: &Path) -> String {
    let mut t = text.to_string();
    let h = home.to_string_lossy();
    if h.len() > 1 {
        for form in [h.to_string(), h.replace('\\', "/"), h.replace('/', "\\")] {
            t = replace_ignoring_case(&t, &form, "~");
        }
    }
    for root in ["/users/", "/home/", "\\users\\"] {
        let lower = t.to_ascii_lowercase();
        let mut out = String::with_capacity(t.len());
        let mut at = 0;
        while let Some(i) = lower[at..].find(root).map(|i| at + i) {
            let mut start = i;
            let b = t.as_bytes();
            if i >= at + 2
                && b[i - 1] == b':'
                && b[i - 2].is_ascii_alphabetic()
                && (i == 2 || !b[i - 3].is_ascii_alphanumeric())
            {
                start = i - 2;
            }
            out.push_str(&t[at..start]);
            let after = i + root.len();
            let end = t[after..]
                .find(|c: char| c == '/' || c == '\\' || c.is_whitespace() || c == '"' || c == '\'')
                .map_or(t.len(), |e| after + e);
            out.push('~');
            at = end;
        }
        out.push_str(&t[at..]);
        t = out;
    }
    t
}

/// `text` with every occurrence of `needle` (compared in ASCII lower case) replaced by `with`.
fn replace_ignoring_case(text: &str, needle: &str, with: &str) -> String {
    if needle.is_empty() {
        return text.to_string();
    }
    let (lower, needle) = (text.to_ascii_lowercase(), needle.to_ascii_lowercase());
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    while let Some(i) = lower[at..].find(&needle).map(|i| at + i) {
        out.push_str(&text[at..i]);
        out.push_str(with);
        at = i + needle.len();
    }
    out.push_str(&text[at..]);
    out
}

/// The last `lines` lines of this daemon's log files (`<dir>/logs/daemon.log.<date>`, the
/// newest last), scrubbed ([`super::scrub`]: no user name, no full path). Files are read from
/// their ends, at most [`LOG_BYTES_MAX`] in all.
pub fn log_tail(state: &State, lines: u32) -> Vec<String> {
    log_tail_in(&state.paths.dir.join("logs"), lines)
}

/// [`log_tail`] of the logs in `dir`.
fn log_tail_in(dir: &std::path::Path, lines: u32) -> Vec<String> {
    let lines = lines.clamp(1, LOG_LINES_MAX) as usize;
    let mut files: Vec<_> = std::fs::read_dir(dir)
        .map(|rd| {
            rd.flatten()
                .map(|e| e.path())
                .filter(|p| {
                    p.file_name()
                        .is_some_and(|n| n.to_string_lossy().starts_with("daemon.log"))
                })
                .collect()
        })
        .unwrap_or_default();
    files.sort();
    let mut out: Vec<String> = Vec::new();
    let mut budget = LOG_BYTES_MAX;
    for f in files.iter().rev() {
        if budget == 0 {
            break;
        }
        let mut these = last_lines(f, lines - out.len(), &mut budget);
        these.append(&mut out);
        out = these;
        if out.len() >= lines {
            break;
        }
    }
    let skip = out.len().saturating_sub(lines);
    out.split_off(skip)
}

/// The last `n` lines of file `path`, scrubbed, read from its end in [`LOG_CHUNK`]s, taking
/// at most `budget` bytes (less what was read). A line cut by the budget is left out.
fn last_lines(path: &std::path::Path, n: usize, budget: &mut u64) -> Vec<String> {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut f) = std::fs::File::open(path) else {
        return Vec::new();
    };
    let Ok(len) = f.seek(SeekFrom::End(0)) else {
        return Vec::new();
    };
    let mut pos = len;
    let mut buf: Vec<u8> = Vec::new();
    while pos > 0 && *budget > 0 && memchr::memchr_iter(b'\n', &buf).count() <= n {
        let step = LOG_CHUNK.min(pos).min(*budget);
        pos -= step;
        *budget -= step;
        let mut chunk = vec![0u8; step as usize];
        if f.seek(SeekFrom::Start(pos)).is_err() || f.read_exact(&mut chunk).is_err() {
            return Vec::new();
        }
        chunk.extend_from_slice(&buf);
        buf = chunk;
    }
    let text = String::from_utf8_lossy(&buf);
    let mut all: Vec<&str> = text.lines().collect();
    if pos > 0 && !all.is_empty() {
        // The first line read began before the part read.
        all.remove(0);
    }
    let skip = all.len().saturating_sub(n);
    all[skip..].iter().map(|l| super::scrub(l)).collect()
}

/// A doctor run counted in [`DOCTORS`] while it lives.
struct DoctorRun;

impl DoctorRun {
    fn start() -> Option<DoctorRun> {
        use std::sync::atomic::Ordering;
        if DOCTORS.fetch_add(1, Ordering::AcqRel) >= DOCTORS_MAX {
            DOCTORS.fetch_sub(1, Ordering::AcqRel);
            return None;
        }
        Some(DoctorRun)
    }
}

impl Drop for DoctorRun {
    fn drop(&mut self) {
        DOCTORS.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
    }
}

/// The full `mmrc doctor` report of this machine, scrubbed: run by this daemon's own
/// binary (a daemon inside another program has none to run).
pub fn doctor(state: &State) -> Result<String, String> {
    if state
        .started_by
        .get()
        .copied()
        .unwrap_or(crate::protocol::StartedBy::InProcess)
        == crate::protocol::StartedBy::InProcess
    {
        return Err("this daemon runs inside another program: run mmrc doctor there".into());
    }
    let Some(_run) = DoctorRun::start() else {
        return Err(format!(
            "{DOCTORS_MAX} doctor runs are under way on this machine: ask again when they end"
        ));
    };
    let exe = crate::service::daemon_exe().map_err(|e| format!("this daemon's binary: {e}"))?;
    // The daemon's own `PATH` has no toolchain: doctor looks as plain cargo would, with the
    // login shell's environment, from the home dir.
    let spec = crate::spawn::Spec {
        program: exe,
        args: vec!["doctor".into()],
        env: with_vars(
            std::env::vars_os().collect(),
            &crate::setup::login_shell_env(),
        ),
        cwd: Some(crate::fsutil::home_dir()),
    };
    report_of(&spec, DOCTOR_TIME)
}

/// What `spec`, a doctor run, prints, scrubbed; ended after `limit`.
fn report_of(spec: &crate::spawn::Spec, limit: Duration) -> Result<String, String> {
    let out = crate::spawn::output_or_kill(spec, crate::spawn::Io::Null, limit)
        .map_err(|e| format!("running mmrc doctor: {e}"))?
        .ok_or_else(|| {
            format!(
                "mmrc doctor did not end within {} s: run it on that machine",
                limit.as_secs()
            )
        })?;
    let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&out.stderr));
    Ok(super::scrub(&text))
}

/// `env` with each of `vars` set (replacing the value it had).
fn with_vars(
    mut env: Vec<(std::ffi::OsString, std::ffi::OsString)>,
    vars: &[(String, String)],
) -> Vec<(std::ffi::OsString, std::ffi::OsString)> {
    for (k, v) in vars {
        env.retain(|(have, _)| have.as_os_str() != k.as_str());
        env.push((k.into(), v.into()));
    }
    env
}

/// This machine's session to the member `name` means ([`super::book::FarmView::find`]).
fn session_to(state: &State, name: &str) -> Option<PeerHandle> {
    let sessions = state.peers.sessions();
    if let Some(h) = sessions.iter().find(|h| h.host() == name) {
        return Some(h.clone());
    }
    let node = state.farm.view(state).find(name).ok()?.summary.node;
    sessions.into_iter().find(|h| h.node() == node)
}

/// Whether `name` is this machine: `local`, `.`, or what the view finds it by when no other
/// member goes by that name.
fn is_me(state: &State, name: &str) -> bool {
    if name == "local" || name == "." {
        return true;
    }
    !state.membership.peers().iter().any(|p| p.host == name)
        && (state.farm.view(state).find(name)).is_ok_and(|r| r.link == super::book::Link::Me)
}

/// Every machine this one may act on, as [`FarmControl::Act`] names them for an action on
/// development builds.
pub const EVERY: &str = "all";

/// Whether no machine goes by `name`.
fn view_has_no(state: &State, name: &str) -> bool {
    !state.farm.view(state).rows.iter().any(|r| r.name == name)
}

/// Machines an action on every one goes to at once.
const ACTING_AT_ONCE: usize = 64;

/// `f` of each of `items`, in their order, on at most `most` threads; `None` for one whose
/// call panicked, or that no thread could start for.
fn for_each<T: Sync, R: Send>(
    items: &[T],
    most: usize,
    f: impl Fn(&T) -> R + Sync,
) -> Vec<Option<R>> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let next = AtomicUsize::new(0);
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::scope(|s| {
        let threads: Vec<_> = (0..most.min(items.len()))
            .filter_map(|_| {
                let (next, f, tx) = (&next, &f, tx.clone());
                let work = move || {
                    loop {
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        let Some(item) = items.get(i) else { break };
                        let _ = tx.send((i, f(item)));
                    }
                };
                std::thread::Builder::new().spawn_scoped(s, work).ok()
            })
            .collect();
        for t in threads {
            let _ = t.join();
        }
    });
    drop(tx);
    let mut out: Vec<Option<R>> = items.iter().map(|_| None).collect();
    for (i, r) in rx {
        out[i] = Some(r);
    }
    out
}

/// Do `action` on this machine and on every one it may act on, a line each. Refused if one
/// failed, with the others done.
fn on_every(state: &State, action: &super::Action, from: &str) -> FarmControlReply {
    let view = state.farm.view(state);
    let rows: Vec<_> = (view.rows.iter())
        .filter(|r| r.manageable || r.link == super::book::Link::Me)
        .collect();
    let answers = for_each(&rows, ACTING_AT_ONCE, |r| {
        let machine = match r.link {
            super::book::Link::Me => "local".to_string(),
            _ => r.name.clone(),
        };
        let act = FarmControl::Act {
            machine,
            action: action.clone(),
            from: from.to_string(),
        };
        answer(state, act)
    });
    let done: Vec<(String, FarmControlReply)> = (rows.iter().zip(answers))
        .map(|(r, a)| {
            let gone = || FarmControlReply::Refused("it did not answer".into());
            (r.name.clone(), a.unwrap_or_else(gone))
        })
        .collect();
    let failed = (done.iter()).any(|(_, r)| !matches!(r, FarmControlReply::Done(_)));
    let lines: Vec<String> = (done.into_iter())
        .map(|(name, r)| match r {
            FarmControlReply::Done(t) => format!("{name}: {t}"),
            FarmControlReply::Refused(e) => format!("{name}: not changed: {e}"),
            r => format!("{name}: unexpected answer {r:?}"),
        })
        .collect();
    match failed {
        true => FarmControlReply::Refused(lines.join("\n")),
        false => FarmControlReply::Done(lines.join("\n")),
    }
}

/// Ask peer `h` `req` over this daemon's session to it.
fn ask(h: &PeerHandle, req: FarmRequest) -> Result<FarmReply, String> {
    match h.request_within(|id| PeerMsg::Farm { id, req }, REQUEST_TIMEOUT) {
        Ok(PeerReply::Farm { reply, .. }) => Ok(reply),
        Ok(other) => Err(format!("{}: unexpected answer {other:?}", h.host())),
        Err(_) => Err(format!(
            "{}: its session was lost or did not answer",
            h.host()
        )),
    }
}

/// Why `name` can't be acted on from here, if it is in the view but not reachable.
fn not_here(state: &State, name: &str) -> String {
    match state.farm.view(state).find(name) {
        Ok(r) => match &r.link {
            super::book::Link::Via(via) => format!(
                "{name} is relayed by {via}: view-only from here (act on it from a machine with \
                 a session to it)"
            ),
            super::book::Link::Client => format!(
                "{name} has a session to this machine, not this machine to it: view-only from \
                 here (mmrc farm peer local {} on links to it)",
                super::book::code_in(name)
            ),
            _ => format!("{name}: {}", r.state),
        },
        Err(e) => e,
    }
}

/// Answer this machine's CLI.
pub fn control(state: &State, c: FarmControl) -> FarmControlReply {
    use FarmControl as C;
    let changes = matches!(
        c,
        C::Join { .. }
            | C::JoinToken { .. }
            | C::JoinNearby { .. }
            | C::Remove { .. }
            | C::Restore { .. }
            | C::AddAddress { .. }
            | C::TokenCreate { .. }
            | C::TokenRevoke { .. }
            | C::Network { .. }
            | C::Leave
    );
    match answer(state, c) {
        FarmControlReply::Done(t) if changes => {
            FarmControlReply::Done(match state.membership.save_error() {
                Some(e) => format!(
                    "{t}\nbut it could not be saved here ({e}): it may be lost when this \
                     machine's daemon restarts"
                ),
                None => t,
            })
        }
        r => r,
    }
}

fn answer(state: &State, c: FarmControl) -> FarmControlReply {
    let me = super::host_name(&state.opts.hooks);
    let reply = |r: FarmReply| match r {
        FarmReply::Details(d) => FarmControlReply::Details(d),
        FarmReply::Log(l) => FarmControlReply::Log(l),
        FarmReply::Doctor(t) => FarmControlReply::Doctor(t),
        FarmReply::Done(t) => FarmControlReply::Done(t),
        FarmReply::Refused(e) => FarmControlReply::Refused(e),
    };
    let remote = |machine: &str, req: FarmRequest| match session_to(state, machine) {
        Some(h) => match ask(&h, req) {
            Ok(r) => reply(r),
            Err(e) => FarmControlReply::Refused(e),
        },
        None => FarmControlReply::Refused(not_here(state, machine)),
    };
    match c {
        FarmControl::View => FarmControlReply::View(Box::new(state.farm.view(state))),
        FarmControl::Details { machine } if is_me(state, &machine) => {
            FarmControlReply::Details(Box::new(state.farm.details(state)))
        }
        FarmControl::Details { machine } => remote(&machine, FarmRequest::Details),
        FarmControl::Log { machine, lines } if is_me(state, &machine) => {
            FarmControlReply::Log(log_tail(state, lines))
        }
        FarmControl::Log { machine, lines } => remote(&machine, FarmRequest::Log { lines }),
        FarmControl::Doctor { machine } if is_me(state, &machine) => match doctor(state) {
            Ok(t) => FarmControlReply::Doctor(t),
            Err(e) => FarmControlReply::Refused(e),
        },
        FarmControl::Doctor { machine } => remote(&machine, FarmRequest::Doctor),
        FarmControl::Act {
            machine,
            action: action @ super::Action::Dev(_),
            from,
        } if machine == EVERY && view_has_no(state, EVERY) => on_every(state, &action, &from),
        FarmControl::Act {
            machine,
            action,
            from,
        } if is_me(state, &machine) => match super::actions::apply(state, &action, &me, &from) {
            Ok(t) => FarmControlReply::Done(t),
            Err(e) => FarmControlReply::Refused(e),
        },
        FarmControl::Act {
            machine,
            action,
            from,
        } => {
            tracing::info!("farm: asking {machine} for {} ({from})", action.describe());
            remote(
                &machine,
                FarmRequest::Act {
                    action,
                    by: me,
                    from,
                },
            )
        }
        FarmControl::Upgrade { machine } => upgrade(state, &machine),
        FarmControl::Invite => super::manage::invite(state),
        FarmControl::Join { code, at } => super::manage::join_code(state, &code, &at),
        FarmControl::JoinToken { token, at } => super::manage::join_token(state, &token, &at),
        FarmControl::Members => FarmControlReply::Members(super::manage::members(state)),
        FarmControl::Remove { machine } => super::manage::remove(state, &machine),
        FarmControl::Leave => super::manage::leave(state),
        FarmControl::Restore { machine } => super::manage::restore(state, &machine),
        FarmControl::AddAddress { at } => super::manage::add_address(state, &at),
        FarmControl::TokenCreate {
            ephemeral,
            expires_secs,
        } => super::manage::token_create(
            state,
            ephemeral,
            expires_secs.map(std::time::Duration::from_secs),
        ),
        FarmControl::TokenRevoke { id } => super::manage::token_revoke(state, &id),
        FarmControl::Tokens => FarmControlReply::Tokens(super::manage::tokens(state)),
        FarmControl::Network { private, id } => {
            match super::nearby::mark(state, private, id.as_deref()) {
                Ok(t) => FarmControlReply::Done(t),
                Err(e) => FarmControlReply::Refused(e),
            }
        }
        FarmControl::Networks => FarmControlReply::Networks(super::nearby::network_rows(state)),
        FarmControl::Ack => {
            let n = super::nearby::ack(state);
            FarmControlReply::Done(format!("acknowledged {n} private-network join(s)"))
        }
        FarmControl::Offers => FarmControlReply::Offers(super::nearby::offers(state)),
        FarmControl::Pin { pin } => match super::pin::set(state, pin.as_deref()) {
            Ok(t) => FarmControlReply::Done(t),
            Err(e) => FarmControlReply::Refused(e),
        },
        FarmControl::PinEnter { machine, pin } => match super::pin::enter(state, &machine, &pin) {
            Ok(t) => FarmControlReply::Done(t),
            Err(e) => FarmControlReply::Refused(e),
        },
        FarmControl::JoinNearby { farm } => {
            match super::nearby::join_private(state, farm.as_deref()) {
                Ok(t) => FarmControlReply::Done(t),
                Err(e) => FarmControlReply::Refused(e),
            }
        }
    }
}

/// Start upgrading configured peer `machine` to this mmrc, on a
/// thread: its row shows the progress.
fn upgrade(state: &State, machine: &str) -> FarmControlReply {
    if is_me(state, machine) {
        return FarmControlReply::Refused("this machine: cargo install --locked mmrc".into());
    }
    let view = state.farm.view(state);
    let row = view.find(machine).ok();
    let members = state.membership.view();
    let by_row = row.and_then(|r| {
        let node = |k: &&_| crate::net::identity::node_of(k) == r.summary.node;
        members.members.keys().find(node).copied()
    });
    let Some(member) = by_row.or_else(|| members.find(machine).ok().map(|m| m.key)) else {
        return FarmControlReply::Refused(not_here(state, machine));
    };
    // Its name as its row shows it.
    let shown = state.membership.name_of(&member);
    let machine = shown.as_deref().unwrap_or(machine);
    // The true reason: how it is linked; one newer than this machine never;
    // remote_admin = false only when it said so.
    use super::book::Link;
    if row.is_some_and(|x| matches!(x.link, Link::Via(_) | Link::Client)) {
        return FarmControlReply::Refused(not_here(state, machine));
    }
    if let Some(x) = row.filter(|x| !x.manageable) {
        let newer = x.summary.problems.iter().any(|p| p.code == "new_protocol");
        return FarmControlReply::Refused(if newer {
            format!(
                "{machine} runs a newer mmrc than this machine: never a downgrade (upgrade \
                 this machine instead)"
            )
        } else {
            format!("{machine} is view-only from other machines (remote_admin = false)")
        });
    }
    // One upgrade of a machine at a time.
    let build = crate::build();
    if !state
        .farm
        .upgrade_begin(machine, format!("upgrading to {build}: starting"))
    {
        return FarmControlReply::Refused(format!(
            "{machine} is being upgraded already: its row shows the progress"
        ));
    }
    let me = super::host_name(&state.opts.hooks);
    tracing::info!("farm: upgrade of {machine} to {build} asked by {me}");
    if let Some(h) = session_to(state, machine) {
        let _ = ask(
            &h,
            FarmRequest::Note {
                by: me.clone(),
                text: format!("upgrading this machine's mmrc to {build}"),
            },
        );
    }
    let farm = state.farm.clone();
    let me_id = state.membership.identity().clone();
    let addrs = state.membership.addresses_of(&member);
    let scratch = state.paths.dir.clone();
    let protocol = state
        .opts
        .hooks
        .peer_protocol()
        .unwrap_or(crate::remote::proto::PEER_PROTOCOL);
    let name = machine.to_string();
    // A machine this one keeps a session to is upgraded once its new daemon answers on it.
    let linked = (state.membership.peers().iter())
        .any(|p| p.key == member)
        .then(|| crate::net::identity::node_of(&member));
    let spawned = std::thread::Builder::new()
        .name("mmrc-farm-upgrade".into())
        .spawn({
            let farm = farm.clone();
            let name = name.clone();
            move || {
                let step =
                    |step: &str| farm.upgrade_progress(&name, Some(format!("upgrading: {step}")));
                let began = std::time::Instant::now();
                let res = upgraded(
                    &mut || {
                        super::upgrade_exchange::upgrade_member(
                            &me_id, &member, &name, &addrs, protocol, &scratch, &step,
                        )
                    },
                    &|wait| match linked {
                        Some(node) => {
                            let runs = || farm.build_of(&node, began);
                            came_back(&runs, crate::build(), wait).is_ok()
                        }
                        None => {
                            std::thread::sleep(wait);
                            false
                        }
                    },
                    &|| step("one asked for before is under way"),
                    UNDER_WAY_WAIT,
                );
                let res = res.and_then(|t| {
                    if let Some(node) = linked {
                        let step = "upgrading: waiting for its new daemon";
                        farm.upgrade_progress(&name, Some(step.into()));
                        let done = std::time::Instant::now();
                        came_back(&|| farm.build_of(&node, done), crate::build(), BACK_WAIT)?;
                    }
                    Ok(t)
                });
                match &res {
                    Ok(t) => tracing::info!("farm: {t} (asked by {me})"),
                    Err(e) => tracing::warn!("farm: upgrade of {name} failed: {e}"),
                }
                farm.upgrade_done(&name, res);
            }
        });
    match spawned {
        Ok(_) => FarmControlReply::Done(format!(
            "upgrading {machine} to {build}: its row in mmrc top / farm status shows the \
             progress"
        )),
        Err(e) => {
            farm.upgrade_progress(&name, None);
            FarmControlReply::Refused(format!("starting the upgrade: {e}"))
        }
    }
}

/// How long an upgrade someone else asked for is waited for, and how often the machine is asked
/// meanwhile.
pub(super) const UNDER_WAY_WAIT: std::time::Duration = std::time::Duration::from_secs(3600);
const ASK_AGAIN: std::time::Duration = std::time::Duration::from_secs(30);

/// How often in a row the connection to a machine being upgraded may be lost.
const LOST_MAX: u32 = 5;

/// Upgrade a machine by `ask`. One whose upgrade someone else asked for refuses: that is no
/// failure, so it is waited for (at most `wait`; `waiting` shows it) until the machine is `back`
/// on this build within a time, and asked again meanwhile, as that upgrade may fail or be to
/// another build. So is one the connection to was lost: it goes on with its upgrade without us.
pub(super) fn upgraded(
    ask: &mut dyn FnMut() -> Result<String, String>,
    back: &dyn Fn(std::time::Duration) -> bool,
    waiting: &dyn Fn(),
    wait: std::time::Duration,
) -> Result<String, String> {
    let done = || Ok("upgraded by the upgrade that was under way".to_string());
    let began = std::time::Instant::now();
    let mut waited = false;
    let mut lost = 0;
    loop {
        let res = ask();
        let again = res.as_ref().is_err_and(|e| {
            use super::upgrade_exchange::{exchange_lost, under_way};
            lost = if exchange_lost(e) { lost + 1 } else { 0 };
            under_way(e) || (1..=LOST_MAX).contains(&lost)
        });
        match &res {
            Err(_) if again && began.elapsed() < wait => {
                waited = true;
                waiting();
                if back(ASK_AGAIN) {
                    return done();
                }
            }
            // Its daemon may be restarting, that upgrade done.
            Err(_) if waited && back(BACK_WAIT) => return done(),
            _ => return res,
        }
    }
}

/// How long an upgraded machine's new daemon may take to answer: the old one's drain
/// ([`crate::daemon::server::DRAIN_MAX`]), then a service manager's start.
const BACK_WAIT: std::time::Duration =
    std::time::Duration::from_secs(crate::daemon::server::DRAIN_MAX.as_secs() + 60);

/// Wait at most `wait` until `build_of` (the build an upgraded machine's daemon says it runs,
/// once it answers) is `want`.
fn came_back(
    build_of: &dyn Fn() -> Option<String>,
    want: &str,
    wait: std::time::Duration,
) -> Result<(), String> {
    let began = std::time::Instant::now();
    loop {
        let runs = build_of();
        if runs.as_deref() == Some(want) {
            return Ok(());
        }
        if began.elapsed() >= wait {
            let now = runs.map_or(String::new(), |b| format!(" (it still runs {b})"));
            return Err(format!(
                "the new mmrc is installed there, but its daemon has not come back{now}: run \
                 mmrc doctor on it"
            ));
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every item gets its own answer, in order, on no more threads than allowed; one that
    /// panics loses only its own.
    #[test]
    fn many_items_take_few_threads() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let (now, peak) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let items: Vec<usize> = (0..500).collect();
        let got = for_each(&items, 4, |i| {
            peak.fetch_max(now.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
            std::thread::yield_now();
            now.fetch_sub(1, Ordering::SeqCst);
            assert_ne!(*i, 7, "this one panics");
            i * 2
        });
        assert!(peak.load(Ordering::SeqCst) <= 4);
        let want: Vec<Option<usize>> = (items.iter()).map(|i| (*i != 7).then_some(i * 2)).collect();
        assert_eq!(got, want);
        assert!(for_each(&[] as &[u8], 4, |_| ()).is_empty());
    }

    /// A machine counts as upgraded once its daemon answers with the new build, not when it
    /// said it would.
    #[test]
    fn an_upgraded_machine_must_come_back() {
        let ms = std::time::Duration::from_millis;
        let e = came_back(&|| None, "b2", ms(150)).unwrap_err();
        assert!(e.contains("has not come back:"), "{e}");
        let e = came_back(&|| Some("b1".into()), "b2", ms(150)).unwrap_err();
        assert!(e.contains("still runs b1"), "{e}");
        let asked = std::cell::Cell::new(0);
        let returns = || {
            asked.set(asked.get() + 1);
            (asked.get() > 2).then(|| "b2".to_string())
        };
        assert_eq!(came_back(&returns, "b2", ms(60_000)), Ok(()));
    }

    /// An upgrade refused as one is under way is no failure: it is waited for until the machine
    /// runs this build, asked for again if it does not, and fails for any other reason.
    #[test]
    fn an_upgrade_under_way_is_waited_for() {
        let hour = std::time::Duration::from_secs(3600);
        let busy = || Err("box is being upgraded already".to_string());
        let gone = || Err("box did not answer".to_string());
        // The result for these answers and whether it is back after each, and how often the
        // row said it waits.
        let run = |answers: Vec<Result<String, String>>, backs: Vec<bool>, wait| {
            let mut answers = answers.into_iter();
            let backs = std::cell::RefCell::new(backs.into_iter());
            let shown = std::cell::Cell::new(0);
            let res = upgraded(
                &mut || answers.next().expect("asked too often"),
                &|_| backs.borrow_mut().next().expect("waited too often"),
                &|| shown.set(shown.get() + 1),
                wait,
            );
            (res, shown.get())
        };
        let (res, shown) = run(vec![busy()], vec![true], hour);
        assert!(res.is_ok(), "{res:?}");
        assert_eq!(shown, 1);
        // The other upgrade failed: this one runs.
        let ours = || Ok("ours".to_string());
        let got = run(vec![busy(), busy(), ours()], vec![false, false], hour);
        assert_eq!(got, (ours(), 2));
        // Its daemon restarts as it is asked again.
        let (res, _) = run(vec![busy(), gone()], vec![false, true], hour);
        assert!(res.is_ok(), "{res:?}");
        let (res, _) = run(vec![busy(), gone()], vec![false, false], hour);
        assert_eq!(res, gone());
        assert_eq!(run(vec![gone()], vec![], hour), (gone(), 0));
        let none = std::time::Duration::ZERO;
        assert_eq!(run(vec![busy()], vec![], none), (busy(), 0));
        // The connection is lost and the machine goes on without us.
        let lost = || Err(super::super::upgrade_exchange::a_lost_exchange());
        let (res, shown) = run(vec![lost(), busy()], vec![false, true], hour);
        assert!(res.is_ok(), "{res:?}");
        assert_eq!(shown, 2);
        assert_eq!(run(vec![lost(), ours()], vec![false], hour), (ours(), 1));
        // Lost again and again: no use.
        let max = LOST_MAX as usize;
        let got = run(vec![lost(); max + 1], vec![false; max + 1], hour);
        assert_eq!(got, (lost(), max));
    }

    /// What a member writes in this machine's log is short, one line, and under its own name.
    #[test]
    fn a_members_note_is_logged_short_and_clean() {
        let td = tempfile::tempdir().unwrap();
        let paths = crate::config::Paths {
            dir: td.path().join("state"),
            socket: td.path().join("state/d.sock"),
            config_file: td.path().join("none.toml"),
        };
        let opts = crate::daemon::server::Options::for_paths(&paths);
        let st = State::new(&paths, crate::config::Config::default(), opts);
        let text = format!("hi\n\u{1b}[2J{}", "x".repeat(1 << 20));
        let by = "someone else".into();
        let key = [7; 32];
        match as_member(&st, &key, FarmRequest::Note { by, text }).unwrap() {
            FarmRequest::Note { by, text } => {
                assert_eq!(by, crate::net::identity::fingerprint(&key));
                assert_eq!(text.len(), NOTE_MAX);
                assert!(text.starts_with("hi[2Jxxx"), "{text}");
            }
            other => panic!("{other:?}"),
        }
        // Nor does one that is no admin read the log or the doctor report.
        for req in [FarmRequest::Log { lines: 5 }, FarmRequest::Doctor] {
            let why = as_member(&st, &key, req).unwrap_err();
            assert!(why.contains("only an admin reads"), "{why}");
        }
        assert!(as_member(&st, &key, FarmRequest::Details).is_ok());
    }

    /// Doctor run for the farm gets the login shell's `PATH` in place of the daemon's.
    #[cfg(unix)]
    #[test]
    fn doctor_env_takes_the_login_path() {
        let os = |k: &str, v: &str| (std::ffi::OsString::from(k), std::ffi::OsString::from(v));
        let env = vec![os("PATH", crate::service::DAEMON_PATH), os("HOME", "/h")];
        let login = [("PATH".to_string(), "/h/.cargo/bin:/usr/bin".to_string())];
        assert_eq!(
            with_vars(env, &login),
            [os("HOME", "/h"), os("PATH", "/h/.cargo/bin:/usr/bin")]
        );
        assert_eq!(with_vars(vec![os("PATH", "/p")], &[]), [os("PATH", "/p")]);
    }

    /// The privacy rule for text that leaves the machine: no user part of a path.
    #[cfg(unix)]
    #[test]
    fn redact_drops_user_names_from_paths() {
        let t = redact("cwd /Users/alice/src/core and /home/bob/api, \"/Users/carol\" ok");
        assert_eq!(t, "cwd ~/src/core and ~/api, \"~\" ok");
        // Windows paths: any drive, either separator, any case.
        let t = redact("CARGO_HOME=\"C:\\Users\\dave\\.cargo\" in d:/users/erin/src");
        assert_eq!(t, "CARGO_HOME=\"~\\.cargo\" in ~/src");
        // A list of paths: a one-letter name before the colon is no drive.
        assert_eq!(redact("PATH=/home/a:/home/b/bin"), "PATH=~~/bin");
        let home = Path::new("C:\\Users\\Frank");
        assert_eq!(
            redact_home("at c:\\users\\frank\\x and C:/Users/Frank/y", home),
            "at ~\\x and ~/y"
        );
        let home = crate::fsutil::home_dir();
        if home.as_os_str().len() > 1 {
            assert_eq!(redact(&home.join("x").display().to_string()), "~/x");
        }
    }

    /// A log request reads files from their ends: the last lines across files, newest last,
    /// and never more than its byte budget of a file however long it is.
    #[test]
    fn log_tails_read_from_the_end() {
        let td = tempfile::tempdir().unwrap();
        let older: String = (0..10).map(|i| format!("old {i}\n")).collect();
        std::fs::write(td.path().join("daemon.log.2026-01-01"), older).unwrap();
        let newer: String = (0..50_000).map(|i| format!("line {i}\n")).collect();
        std::fs::write(td.path().join("daemon.log.2026-01-02"), newer).unwrap();
        let got = log_tail_in(td.path(), 3);
        assert_eq!(got, ["line 49997", "line 49998", "line 49999"]);
        let got = log_tail_in(td.path(), 50_005);
        assert_eq!(got.len(), LOG_LINES_MAX as usize);
        assert_eq!(got.last().unwrap(), "line 49999");
        let got = log_tail_in(td.path(), 2);
        assert_eq!(got, ["line 49998", "line 49999"]);
        // Across files: the older file's last lines come first.
        std::fs::write(td.path().join("daemon.log.2026-01-02"), "new 0\nnew 1\n").unwrap();
        let got = log_tail_in(td.path(), 4);
        assert_eq!(got, ["old 8", "old 9", "new 0", "new 1"]);
        // One line longer than the budget: nothing of it.
        let huge = vec![b'x'; (LOG_BYTES_MAX + 10) as usize];
        std::fs::write(td.path().join("daemon.log.2026-01-03"), huge).unwrap();
        assert!(log_tail_in(td.path(), 5).is_empty());
    }

    /// At most [`DOCTORS_MAX`] doctor runs at once.
    #[test]
    fn doctor_runs_are_bounded() {
        let runs: Vec<DoctorRun> = std::iter::from_fn(DoctorRun::start).take(10).collect();
        assert_eq!(runs.len(), DOCTORS_MAX);
        drop(runs);
        assert!(DoctorRun::start().is_some());
    }

    /// A doctor run that hangs is ended.
    #[cfg(unix)]
    #[test]
    fn a_doctor_run_that_hangs_is_ended() {
        let sh = |script: &str| crate::spawn::Spec {
            program: "/bin/sh".into(),
            args: vec!["-c".into(), script.into()],
            env: vec![("PATH".into(), "/usr/bin:/bin".into())],
            cwd: None,
        };
        let began = std::time::Instant::now();
        let e = report_of(&sh("sleep 60 & sleep 60"), Duration::from_millis(200)).unwrap_err();
        assert!(e.contains("did not end"), "{e}");
        assert!(began.elapsed() < Duration::from_secs(30));
        let t = report_of(&sh("echo fine; echo worse >&2; exit 1"), DOCTOR_TIME).unwrap();
        assert_eq!(t, "fine\nworse\n");
    }
}
