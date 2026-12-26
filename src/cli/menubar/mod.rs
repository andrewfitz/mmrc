//! `mmrc menubar [--login on|off]`: a menu bar item (macOS; a tray icon on Windows and Linux,
//! [`super::tray`], showing the same [`model::content`]) that says at a glance whether mmrc is
//! healthy and how busy it is; and opened, how far each build is, how loaded each machine is,
//! what mmrc saved and keeps on disk, and what is wrong with the command that fixes it. Its
//! commands set where builds compile and which go first, and manage each machine. One runs per
//! state dir; `--login` starts it at login, or not.

#[cfg(target_os = "macos")]
mod app;
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(super) mod chips;
#[cfg(any(test, feature = "test-hooks"))]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(super) mod demo;
#[cfg(target_os = "macos")]
mod draw;
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(super) mod icon;
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(super) mod model;

use crate::config::Paths;
use crate::farm::{Action, FarmControl, FarmControlReply};
use crate::placement::control::{PlacementControl, PlacementReply};
use crate::protocol::{Control, ControlReply};
#[cfg(target_os = "macos")]
use std::ffi::OsStr;
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// How long one question to the daemon for the menu may take.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(super) const FETCH_TIMEOUT: Duration = Duration::from_secs(3);

/// How long a command from the menu (serve, restart) may wait for the daemon's answer.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(super) const ACT_TIMEOUT: Duration = Duration::from_secs(30);

/// `<state dir>/menubar/<LOCK>`: held by the running menu bar item.
const LOCK: &str = "menubar.lock";

/// `mmrc menubar <rest>`.
pub(super) fn main(rest: &[String]) -> anyhow::Result<i32> {
    let login = match rest {
        [] => None,
        [flag, w] if flag == "--login" && (w == "on" || w == "off") => Some(w == "on"),
        // As the Windows Run value starts it at login: with the environment setup gave it.
        [flag, file] if flag == crate::service::windows::ENV_FILE_ARG => {
            crate::service::windows::set_env_from(Path::new(file))
                .map_err(|e| anyhow::anyhow!("reading {file}: {e}"))?;
            None
        }
        _ => return super::usage_error(&super::usage_of("menubar")),
    };
    match login {
        Some(on) => {
            crate::service::set_menubar_login(on, on)?;
            Ok(0)
        }
        None => {
            #[cfg(feature = "test-hooks")]
            if let Some(dir) = std::env::var_os("MMRC_TEST_MENUBAR_ICONS") {
                write_icons(Path::new(&dir))?;
                return Ok(0);
            }
            #[cfg(target_os = "macos")]
            if let Some(code) = fresh_process()? {
                return Ok(code);
            }
            let paths = crate::config::paths();
            let Some(lock) = own_instance(&paths, run_again())? else {
                println!("mmrc menubar: already running");
                return Ok(0);
            };
            #[cfg(target_os = "macos")]
            return app::run(paths, lock);
            #[cfg(not(target_os = "macos"))]
            return super::tray::run(paths, lock);
        }
    }
}

/// Set in the environment of a menu bar item [`fresh_process`] started: the build it was run
/// again for ([`crate::reexec::REEXEC_VAR`]).
#[cfg(target_os = "macos")]
const FRESH_VAR: &str = "MMRC_MENUBAR_FRESH";

/// How a menu bar item run again in place goes on.
#[cfg(target_os = "macos")]
#[derive(Debug, PartialEq, Eq)]
enum Fresh {
    /// It is a process of its own already.
    Is,
    /// Its login service starts it again once it ended with a failure.
    Service,
    /// It starts itself again, and waits for that.
    Child,
}

/// [`Fresh`] for a process with these variables ([`crate::reexec::REEXEC_VAR`], [`FRESH_VAR`],
/// and launchd's name of the job it is), launchd's own child or not.
#[cfg(target_os = "macos")]
fn fresh(again: Option<&OsStr>, made: Option<&OsStr>, job: Option<&OsStr>, launchd: bool) -> Fresh {
    if again.is_none() || again == made {
        Fresh::Is
    } else if launchd && job.is_some_and(|j| j == crate::service::MENUBAR_LABEL) {
        Fresh::Service
    } else {
        Fresh::Child
    }
}

/// A menu bar item whose binary was replaced by an upgrade runs again in place
/// ([`crate::reexec`]), keeping its process id. macOS's menu bar takes that process for the one
/// that just ended and refuses its icon for as long as it runs: so it goes on as a new process.
/// `Some`: that one runs, or ran; end with this exit code.
#[cfg(target_os = "macos")]
fn fresh_process() -> io::Result<Option<i32>> {
    let var = |k: &str| std::env::var_os(k);
    let again = var(crate::reexec::REEXEC_VAR);
    let how = fresh(
        again.as_deref(),
        var(FRESH_VAR).as_deref(),
        var("XPC_SERVICE_NAME").as_deref(),
        std::os::unix::process::parent_id() == 1,
    );
    match (how, again) {
        (Fresh::Service, _) => Ok(Some(1)),
        (Fresh::Child, Some(build)) => {
            let status = std::process::Command::new(crate::service::daemon_exe()?)
                .args(std::env::args_os().skip(1))
                .env(FRESH_VAR, build)
                .status()?;
            Ok(Some(status.code().unwrap_or(1)))
        }
        _ => Ok(None),
    }
}

/// `<dir>/<glyph>.rgba`: every glyph's icon as raw RGBA pixels, [`icon::SIZE`] square.
#[cfg(feature = "test-hooks")]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn write_icons(dir: &Path) -> io::Result<()> {
    std::fs::create_dir_all(dir)?;
    for g in model::Glyph::all() {
        std::fs::write(dir.join(format!("{}.rgba", g.name())), icon::rgba(g))?;
    }
    Ok(())
}

/// How long a menu bar item run again waits for the lock of the one it takes over from: a
/// program that one had just started may hold it a moment longer.
const TAKE_OVER: Duration = Duration::from_secs(5);

/// Whether this process takes over from an earlier menu bar item: run again after an upgrade,
/// or by its login service.
fn run_again() -> bool {
    std::env::var_os(crate::reexec::REEXEC_VAR).is_some()
        || std::env::var_os("XPC_SERVICE_NAME").is_some_and(|j| j == crate::service::MENUBAR_LABEL)
}

/// [`single_instance`], waited for up to [`TAKE_OVER`] by a process that takes `over`.
fn own_instance(paths: &Paths, over: bool) -> io::Result<Option<std::fs::File>> {
    let by = std::time::Instant::now() + TAKE_OVER;
    loop {
        let lock = single_instance(paths)?;
        if lock.is_some() || !over || std::time::Instant::now() >= by {
            return Ok(lock);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The lock that makes this the one menu bar item of `paths`' state dir, made there if need
/// be; `None` if another holds it.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(super) fn single_instance(paths: &Paths) -> io::Result<Option<std::fs::File>> {
    crate::config::create_state_dir(&paths.dir)?;
    let dir = paths.dir.join(crate::service::MENUBAR_DIR);
    std::fs::create_dir_all(&dir)?;
    let f = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join(LOCK))?;
    match crate::sys::flock(&f, crate::sys::LOCK_EX | crate::sys::LOCK_NB) {
        Ok(()) => Ok(Some(f)),
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(None),
        Err(e) => Err(e),
    }
}

/// Why no daemon status came, from the error of asking.
fn down_of(e: &io::Error) -> model::Down {
    if super::version_mismatch(e).is_some() {
        model::Down::OtherVersion
    } else if super::no_daemon(e) {
        model::Down::NotRunning
    } else {
        model::Down::NotAnswering
    }
}

/// Ask the daemon on `socket` for its status and farm view, each within `timeout`.
#[cfg(test)]
fn fetch(socket: &Path, timeout: Duration) -> model::Snapshot {
    fetch_refused(socket, timeout).0
}

/// Ask the daemon on `socket` for its status and farm view, each within `timeout`; with the
/// daemon's hello when it refused this mmrc (another version).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn fetch_refused(
    socket: &Path,
    timeout: Duration,
) -> (model::Snapshot, Option<crate::protocol::Hello>) {
    let mut refused = None;
    let status = match super::control_within(socket, Control::Status, timeout) {
        Ok(ControlReply::Status(s)) => Ok(*s),
        Ok(_) => Err(model::Down::NotAnswering),
        Err(e) => {
            refused = super::version_mismatch(&e).map(|m| m.daemon.clone());
            Err(down_of(&e))
        }
    };
    let view = status.as_ref().ok().and_then(|_| {
        match super::control_within(socket, Control::Farm(FarmControl::View), timeout) {
            Ok(ControlReply::Farm(FarmControlReply::View(v))) => Some(*v),
            _ => None,
        }
    });
    (model::Snapshot { status, view }, refused)
}

/// What the menu shows now: [`fetch_refused`]'s snapshot; in a test-hooks build, the demo snapshot
/// `MMRC_TEST_MENUBAR_DEMO` names instead, if any. A daemon that refuses this mmrc (another
/// version) has this process run again as the installed mmrc where that helps: in place
/// ([`crate::reexec::run_installed`]; the single-instance lock goes with the old image; on macOS
/// see [`fresh_process`]), or on
/// Windows once the tray's loop has ended ([`RERUN`]).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(super) fn snapshot(socket: &Path, timeout: Duration) -> model::Snapshot {
    #[cfg(feature = "test-hooks")]
    if let Some(s) = std::env::var("MMRC_TEST_MENUBAR_DEMO")
        .ok()
        .and_then(|n| demo::snapshot(&n))
    {
        return s;
    }
    let (s, refused) = fetch_refused(socket, timeout);
    #[cfg(unix)]
    if let Some(h) = refused
        && let Some(e) = crate::reexec::run_installed(&h, crate::protocol::Channel::Local)
    {
        eprintln!("mmrc menubar: running the installed mmrc again failed: {e}");
    }
    #[cfg(windows)]
    if let Some(h) = refused
        && let Some(r) = crate::reexec::rerun(&h, crate::protocol::Channel::Local)
    {
        *RERUN.lock().unwrap_or_else(|p| p.into_inner()) = Some(r);
    }
    s
}

/// The installed mmrc to run in this tray's place: its loop ends once this is set, and starts
/// it when the lock is given up.
#[cfg(windows)]
pub(super) static RERUN: std::sync::Mutex<Option<crate::reexec::Rerun>> =
    std::sync::Mutex::new(None);

/// Ask the daemon on `socket` for `action` on `machine` (`local`: this one): its answer, or
/// why not.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn act(socket: &Path, machine: &str, action: Action, timeout: Duration) -> Result<String, String> {
    let c = Control::Farm(FarmControl::Act {
        machine: machine.into(),
        action,
        from: crate::farm::asker("the menu bar item"),
    });
    farm_answer(super::control_within(socket, c, timeout))
}

/// A farm request's answer as text: what was done, or why not.
fn farm_answer(r: io::Result<ControlReply>) -> Result<String, String> {
    match r {
        Ok(ControlReply::Farm(FarmControlReply::Done(t))) => Ok(t),
        Ok(ControlReply::Farm(FarmControlReply::Refused(t))) => Err(t),
        Ok(other) => Err(format!("unexpected answer: {other:?}")),
        Err(e) => Err(format!("the daemon is {}", down_of(&e).text())),
    }
}

/// Upgrade each of `machines` to this machine's mmrc, through the daemon on `socket` (each
/// runs in the background there): what was started, or every refusal.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn upgrade(socket: &Path, machines: &[String]) -> Result<String, String> {
    let mut done = Vec::new();
    let mut refused = Vec::new();
    for m in machines {
        let c = Control::Farm(FarmControl::Upgrade { machine: m.clone() });
        match farm_answer(super::control_within(socket, c, ACT_TIMEOUT)) {
            Ok(_) => done.push(m.clone()),
            Err(e) => refused.push(format!("{m}: {e}")),
        }
    }
    match (done.is_empty(), refused.is_empty()) {
        (_, true) => Ok(format!("Upgrading {}", done.join(", "))),
        (true, false) => Err(refused.join("; ")),
        (false, false) => Ok(format!(
            "Upgrading {}; {}",
            done.join(", "),
            refused.join("; ")
        )),
    }
}

/// Restart the daemon on `socket`: asked of the daemon (it drains and its service or the
/// next build starts it again); when that fails, through the service, if it serves `socket`.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn restart(socket: &Path) -> Result<String, String> {
    match act(socket, "local", Action::Restart, ACT_TIMEOUT) {
        Ok(t) => Ok(t),
        Err(_) if crate::service::serves(socket) => crate::service::restart()
            .map(|()| "Started mmrc through its service".to_string())
            .map_err(|e| format!("{e:#}")),
        Err(e) => Err(e),
    }
}

/// Ask the daemon on `socket` for the placement changes `list`, in order: what they came to
/// ([`placed`]), or the first refusal.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn place(socket: &Path, list: &[PlacementControl]) -> Result<String, String> {
    let mut said = Vec::new();
    for c in list {
        match super::control_within(socket, Control::Placement(c.clone()), ACT_TIMEOUT) {
            Ok(ControlReply::Placement(PlacementReply::Done(t))) => said.push(t),
            Ok(ControlReply::Placement(PlacementReply::Refused(t))) => return Err(t),
            Ok(other) => return Err(format!("unexpected answer: {other:?}")),
            Err(e) => return Err(format!("the daemon is {}", down_of(&e).text())),
        }
    }
    Ok(placed(list, said))
}

/// What the placement changes `list` came to, from what the daemon `said` to each: the rules set
/// where one was (a rule moved to a folder is set there and then removed from the machine, which
/// alone would read as if none were left), else every answer.
fn placed(list: &[PlacementControl], said: Vec<String>) -> String {
    let set = |c: &PlacementControl| matches!(c, PlacementControl::Set { .. });
    let any = list.iter().any(set);
    let texts: Vec<String> = (list.iter().zip(said))
        .filter(|(c, _)| !any || set(c))
        .map(|(_, t)| t)
        .collect();
    if texts.is_empty() {
        "nothing to change".into()
    } else {
        texts.join("; ")
    }
}

/// The alerts of `s` not shown yet (newer than `seen`), claimed from the daemon on `socket`:
/// each the menu bar item is to show, as title and body. `seen` (the daemon's pid and the
/// newest id) moves past them once the daemon answered; a daemon started since numbers its
/// alerts from 1 again.
pub(super) fn claim_alerts(
    socket: &Path,
    s: &model::Snapshot,
    seen: &mut Option<(u32, u64)>,
) -> Vec<(String, String)> {
    let Ok(st) = &s.status else {
        return Vec::new();
    };
    let alerts = &st.rules.alerts;
    let newest = alerts.iter().map(|a| a.id).max();
    // Started now: what came before is not news.
    let Some((pid, last)) = *seen else {
        *seen = Some((st.pid, newest.unwrap_or(0)));
        return Vec::new();
    };
    let last = if pid == st.pid { last } else { 0 };
    *seen = Some((st.pid, last));
    let fresh: Vec<u64> = alerts
        .iter()
        .map(|a| a.id)
        .filter(|&id| id > last)
        .collect();
    if fresh.is_empty() {
        return Vec::new();
    }
    let c = Control::Placement(PlacementControl::Claim(fresh));
    let granted = match super::control_within(socket, c, FETCH_TIMEOUT) {
        Ok(ControlReply::Placement(PlacementReply::Claimed(ids))) => ids,
        // Claimed again at the next look; the daemon shows what nobody claims.
        _ => return Vec::new(),
    };
    *seen = Some((st.pid, newest.unwrap_or(last)));
    alerts
        .iter()
        .filter(|a| granted.contains(&a.id))
        .map(|a| (a.title.clone(), a.body.clone()))
        .collect()
}

/// What a click on Open the Config File says while there is none at `path`.
pub(super) fn no_config(path: &Path) -> String {
    format!(
        "There is no config file yet: mmrc runs on its defaults. To change one, write {}.",
        path.display()
    )
}

/// Carry out `command` against the daemon on `socket`: an action, upgrades, a restart,
/// placement changes, or a farm network's mark or the private-network joins accepted.
/// What came of it, or why not; `Err` for a command the platform carries out itself.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(super) fn perform(socket: &Path, command: &model::Command) -> Result<String, String> {
    match command {
        model::Command::Act { machine, action } => {
            act(socket, machine, action.clone(), ACT_TIMEOUT)
        }
        model::Command::Upgrade { machines, .. } => upgrade(socket, machines),
        model::Command::Restart => restart(socket),
        model::Command::Place(list) => place(socket, list),
        model::Command::Network { id, private } => {
            let c = Control::Farm(FarmControl::Network {
                private: *private,
                id: Some(id.clone()),
            });
            farm_answer(super::control_within(socket, c, ACT_TIMEOUT))
        }
        model::Command::Ack => farm_answer(super::control_within(
            socket,
            Control::Farm(FarmControl::Ack),
            ACT_TIMEOUT,
        )),
        other => Err(format!("not a daemon command: {other:?}")),
    }
}

/// The last snapshot of a daemon that answered, shown for one poll it is late to answer: a
/// machine that swaps for a moment is not down. One that does not run shows so at once.
#[derive(Default)]
pub(super) struct Steady {
    last: Option<model::Snapshot>,
}

impl Steady {
    /// What to show for `s`, just asked for; and whether it is the last one kept, to ask again
    /// soon.
    pub(super) fn settle(&mut self, s: model::Snapshot) -> (model::Snapshot, bool) {
        if s.status == Err(model::Down::NotAnswering)
            && let Some(last) = self.last.take()
        {
            return (last, true);
        }
        self.last = s.status.is_ok().then(|| s.clone());
        (s, false)
    }
}

/// The file name, without its extension, of the script that runs mmrc with `args` in a
/// terminal: its own for every command, as a terminal may read it a while after it is opened.
#[cfg_attr(windows, allow(dead_code))]
pub(super) fn script_name(args: &[String]) -> String {
    if args.is_empty() {
        return "mmrc".into();
    }
    let all = args.join("-");
    let plain: String = (all.chars())
        .map(|c| match c {
            'a'..='z' | 'A'..='Z' | '0'..='9' | '-' | '.' => c,
            _ => '_',
        })
        .take(40)
        .collect();
    if plain == all {
        plain
    } else {
        let id = blake3::hash(args.join("\0").as_bytes()).to_hex();
        format!("{plain}-{}", &id[..8])
    }
}

/// `s` quoted for `sh`.
fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// The variables a Terminal script passes on, so the command it runs reaches this daemon.
const PASSED: [&str; 3] = ["MMRC_DIR", "MMRC_SOCKET", "MMRC_CONFIG"];

/// A `sh` script that runs `exe` with `args`, with [`PASSED`] as `getenv` has them.
fn script_text(exe: &Path, args: &[String], getenv: &dyn Fn(&str) -> Option<OsString>) -> String {
    let mut s = String::from("#!/bin/sh\n");
    for k in PASSED {
        if let Some(v) = getenv(k).filter(|v| !v.is_empty()) {
            s.push_str(&format!("export {k}={}\n", sh_quote(&v.to_string_lossy())));
        }
    }
    let mut line = format!("exec {}", sh_quote(&exe.display().to_string()));
    for a in args {
        line.push(' ');
        line.push_str(&sh_quote(a));
    }
    s.push_str(&line);
    s.push('\n');
    s
}

/// `<dir>/<name>.command`, written to run `exe` with `args` ([`script_text`]), executable:
/// what Terminal opens.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn terminal_script(
    dir: &Path,
    name: &str,
    exe: &Path,
    args: &[String],
    getenv: &dyn Fn(&str) -> Option<OsString>,
) -> io::Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    let path = dir.join(format!("{name}.command"));
    std::fs::write(&path, script_text(exe, args, getenv))?;
    crate::sys::fs::set_mode(&path, 0o700)?;
    Ok(path)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::protocol::ServerMsg;

    fn paths(d: &Path) -> Paths {
        Paths {
            dir: d.join("state"),
            socket: d.join("d.sock"),
            config_file: d.join("none.toml"),
        }
    }

    /// A second menu bar item for the same state dir finds the lock held; once the first
    /// is gone the next one gets it. A child another test forks in this process holds a copy
    /// of the lock's descriptor until it execs, so the next one may wait for that.
    #[test]
    fn one_menubar_per_state_dir() {
        let d = tempfile::tempdir().unwrap();
        let p = paths(d.path());
        let first = single_instance(&p).unwrap();
        assert!(first.is_some());
        assert!(p.dir.join("menubar/menubar.lock").is_file());
        assert!(single_instance(&p).unwrap().is_none());
        drop(first);
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let next = loop {
            match single_instance(&p).unwrap() {
                Some(f) => break Some(f),
                None if std::time::Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(20))
                }
                None => break None,
            }
        };
        assert!(next.is_some());
    }

    /// No daemon: down, said short; a daemon of another protocol: that; one answering the
    /// status but not the view: the status alone.
    #[test]
    fn fetch_reads_the_daemon() {
        let d = tempfile::tempdir().unwrap();
        let t = Duration::from_secs(5);
        let none = fetch(&d.path().join("none.sock"), t);
        assert_eq!(none.status, Err(model::Down::NotRunning));
        assert_eq!(none.view, None);

        let old = d.path().join("old.sock");
        super::super::fake::mismatched(&old);
        assert_eq!(fetch(&old, t).status, Err(model::Down::OtherVersion));

        let sock = d.path().join("d.sock");
        let st = demo::status();
        super::super::fake::daemon(
            &sock,
            Some(ServerMsg::Control(ControlReply::Status(Box::new(
                st.clone(),
            )))),
        );
        let s = fetch(&sock, t);
        assert_eq!(s.status, Ok(st));
        assert_eq!(s.view, None);
        let c = model::content(&s, &model::Local::default());
        assert_eq!(
            c.glyph,
            model::Glyph::Up {
                here: model::Load::Idle,
                farm: false,
                badge: model::Badge::None
            }
        );

        let refused = d.path().join("refused.sock");
        super::super::fake::daemon(
            &refused,
            Some(ServerMsg::Control(ControlReply::Farm(
                FarmControlReply::Refused("this daemon is not serving".into()),
            ))),
        );
        assert_eq!(
            act(&refused, "local", Action::Serve(false), t),
            Err("this daemon is not serving".to_string())
        );
        let none = d.path().join("none.sock");
        assert_eq!(
            act(&none, "node-s", Action::Tidy, t),
            Err("the daemon is not running".to_string())
        );
        assert_eq!(
            upgrade(&refused, &["node-s".into(), "node-t".into()]),
            Err(
                "node-s: this daemon is not serving; node-t: this daemon is not serving"
                    .to_string()
            )
        );
        let tidy = model::Command::Act {
            machine: "node-s".into(),
            action: Action::Tidy,
        };
        assert_eq!(
            perform(&refused, &tidy),
            Err("this daemon is not serving".to_string())
        );
        assert!(perform(&refused, &model::Command::Quit).is_err());

        let done = d.path().join("done.sock");
        super::super::fake::daemon(
            &done,
            Some(ServerMsg::Control(ControlReply::Farm(
                FarmControlReply::Done("upgrading".into()),
            ))),
        );
        assert_eq!(
            upgrade(&done, &["node-s".into(), "node-t".into()]),
            Ok("Upgrading node-s, node-t".to_string())
        );
    }

    /// A rule moved from the machine to a folder reads as the rule now there, not as the one
    /// removed; several rules removed read as each.
    #[test]
    fn moving_a_rule_to_a_folder_says_where_it_is() {
        use crate::placement::control::Until;
        use crate::placement::rule::Scope;
        let auto = |scope| PlacementControl::Auto { scope: Some(scope) };
        let moved = [
            PlacementControl::Set {
                scope: Scope::Dir("/w".into()),
                machines: vec!["a1".into()],
                here: false,
                until: Until::Changed,
                keep_serving: false,
            },
            auto(Scope::Machine),
        ];
        let said = vec![
            "compiling on node-s only for /w until changed".to_string(),
            "compiles go anywhere again".to_string(),
        ];
        assert_eq!(
            placed(&moved, said),
            "compiling on node-s only for /w until changed"
        );
        let gone = [auto(Scope::Dir("/a".into())), auto(Scope::Dir("/b".into()))];
        assert_eq!(placed(&gone, vec!["a".into(), "b".into()]), "a; b");
        assert_eq!(placed(&[], Vec::new()), "nothing to change");
    }

    /// One late answer leaves the last figures up; a second one, or no daemon, shows.
    #[test]
    fn one_late_answer_is_not_down() {
        let up = demo::snapshot("solo").unwrap();
        let down = |d| model::Snapshot {
            status: Err(d),
            view: None,
        };
        let late = || down(model::Down::NotAnswering);
        let mut s = Steady::default();
        assert_eq!(s.settle(late()), (late(), false), "nothing to keep");
        assert_eq!(s.settle(up.clone()), (up.clone(), false));
        assert_eq!(s.settle(late()), (up.clone(), true));
        assert_eq!(s.settle(late()), (late(), false));
        assert_eq!(s.settle(up.clone()), (up, false));
        let none = down(model::Down::NotRunning);
        assert_eq!(s.settle(none.clone()), (none, false));
    }

    /// One that takes over waits for the lock of the one before it; another does not.
    #[test]
    fn taking_over_waits_for_the_lock() {
        let td = tempfile::tempdir().unwrap();
        let p = crate::test_util::state_paths(td.path());
        let held = single_instance(&p).unwrap().unwrap();
        assert!(own_instance(&p, false).unwrap().is_none());
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            drop(held);
        });
        assert!(own_instance(&p, true).unwrap().is_some());
        t.join().unwrap();
    }

    /// Run again in place, it goes on as a new process, once: started again by its login
    /// service, or by itself; and again after the next upgrade.
    #[cfg(target_os = "macos")]
    #[test]
    fn run_again_in_place_goes_on_as_a_new_process() {
        let o = |s: &'static str| Some(OsStr::new(s));
        let job = o(crate::service::MENUBAR_LABEL);
        assert_eq!(fresh(None, None, job, true), Fresh::Is);
        assert_eq!(fresh(o("b2"), None, job, true), Fresh::Service);
        // Run in a terminal the item itself opened, or by hand.
        assert_eq!(fresh(o("b2"), None, job, false), Fresh::Child);
        assert_eq!(fresh(o("b2"), None, None, true), Fresh::Child);
        assert_eq!(fresh(o("b2"), o("b2"), None, false), Fresh::Is);
        assert_eq!(fresh(o("b3"), o("b2"), None, false), Fresh::Child);
    }

    /// After the daemon restarted its alerts count from 1 again and are still shown.
    #[test]
    fn alerts_of_a_restarted_daemon_are_shown() {
        let d = tempfile::tempdir().unwrap();
        let sock = d.path().join("d.sock");
        super::super::fake::daemon(
            &sock,
            Some(ServerMsg::Control(ControlReply::Placement(
                PlacementReply::Claimed(vec![1, 9, 10]),
            ))),
        );
        let snap = |pid: u32, id: u64| {
            let mut s = demo::snapshot("solo").unwrap();
            let st = s.status.as_mut().unwrap();
            st.pid = pid;
            st.rules.alerts = vec![crate::placement::live::Alert {
                id,
                title: format!("alert {id}"),
                body: String::new(),
                unix: 0,
                waiting: true,
            }];
            s
        };
        let mut seen = None;
        let mut titles = |s| -> Vec<String> {
            (claim_alerts(&sock, &s, &mut seen).into_iter())
                .map(|(t, _)| t)
                .collect()
        };
        assert!(titles(snap(5, 9)).is_empty(), "from before this item ran");
        assert_eq!(titles(snap(5, 10)), ["alert 10"]);
        assert!(titles(snap(5, 10)).is_empty());
        assert_eq!(titles(snap(6, 1)), ["alert 1"], "another daemon's first");
        assert!(titles(snap(6, 1)).is_empty());
    }

    /// Alerts the daemon did not answer the claim of are claimed again at the next look.
    #[test]
    fn an_unanswered_claim_is_made_again() {
        let d = tempfile::tempdir().unwrap();
        let sock = d.path().join("d.sock");
        let snap = |id: u64| {
            let mut s = demo::snapshot("solo").unwrap();
            s.status.as_mut().unwrap().rules.alerts = vec![crate::placement::live::Alert {
                id,
                title: format!("alert {id}"),
                body: String::new(),
                unix: 0,
                waiting: true,
            }];
            s
        };
        let mut seen = None;
        let mut shown = |s| claim_alerts(&sock, &s, &mut seen).len();
        assert_eq!(shown(snap(1)), 0, "from before this item ran");
        assert_eq!(shown(snap(2)), 0, "no daemon answers");
        super::super::fake::daemon(
            &sock,
            Some(ServerMsg::Control(ControlReply::Placement(
                PlacementReply::Claimed(vec![2]),
            ))),
        );
        assert_eq!(shown(snap(2)), 1);
        assert_eq!(shown(snap(2)), 0, "claimed");
    }

    /// Two commands never share a script file.
    #[test]
    fn each_command_has_its_own_script() {
        let name = |a: &[&str]| script_name(&a.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        assert_eq!(name(&["farm", "invite"]), "farm-invite");
        assert_eq!(name(&["doctor"]), "doctor");
        assert_eq!(name(&[]), "mmrc");
        let odd = name(&["farm", "remove", "../a b"]);
        assert!(odd.starts_with("farm-remove-.._a_b-"), "{odd}");
        assert_ne!(odd, name(&["farm", "remove", "../a_b"]));
    }

    /// Terminal's script runs this binary with the command's arguments, passing on the
    /// state dir, socket and config file it was given, quoted.
    #[test]
    fn terminal_script_runs_mmrc() {
        let env = |k: &str| match k {
            "MMRC_DIR" => Some(OsString::from("/s/it's here")),
            "MMRC_SOCKET" => Some(OsString::new()),
            "HOME" => Some(OsString::from("/h")),
            _ => None,
        };
        assert_eq!(
            script_text(Path::new("/opt/bin/mmrc"), &["top".into()], &env),
            "#!/bin/sh\nexport MMRC_DIR='/s/it'\\''s here'\nexec '/opt/bin/mmrc' 'top'\n"
        );
        let d = tempfile::tempdir().unwrap();
        let p = terminal_script(
            &d.path().join("menubar"),
            "doctor",
            Path::new("/opt/bin/mmrc"),
            &["doctor".into()],
            &|_| None,
        )
        .unwrap();
        assert_eq!(p, d.path().join("menubar/doctor.command"));
        assert_eq!(
            std::fs::read_to_string(&p).unwrap(),
            "#!/bin/sh\nexec '/opt/bin/mmrc' 'doctor'\n"
        );
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&p).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
    }
}
