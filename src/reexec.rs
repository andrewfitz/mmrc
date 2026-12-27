//! A process whose mmrc can't talk to the daemon's (another protocol or wire, as after an
//! upgrade replaced the binary under it) runs again as the installed binary, once per daemon
//! build, when that binary is the daemon's build: same arguments and stdio, and the environment
//! it was started with ([`changing`]).

use crate::protocol::{Channel, Hello};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;

/// Set in the environment of a process [`run_installed`] started: the daemon build it was run
/// for. A process is never run again for that build; it is for a later one (a menu bar item or
/// `mmrc top` left open over two upgrades).
pub const REEXEC_VAR: &str = "MMRC_REEXEC";

/// Tests (`test-hooks`): a process not run again for this build ([`REEXEC_VAR`]) says this
/// wire (hex) in its hello, as an older binary would.
#[cfg(feature = "test-hooks")]
pub const TEST_OLD_WIRE_VAR: &str = "MMRC_TEST_OLD_WIRE";

/// The wire this process says in its hellos: its build's, or under `test-hooks` the one
/// [`TEST_OLD_WIRE_VAR`] names for a process not run again for this build.
pub fn own_wire() -> u64 {
    #[cfg(feature = "test-hooks")]
    if std::env::var_os(REEXEC_VAR).is_none_or(|b| b != crate::build())
        && let Some(w) = std::env::var(TEST_OLD_WIRE_VAR)
            .ok()
            .and_then(|w| u64::from_str_radix(&w, 16).ok())
    {
        return w;
    }
    crate::wire()
}

/// What a binary says of itself in `--version --protocols`: its build, wrapper and peer
/// protocols and wire.
#[derive(Debug, PartialEq, Eq)]
pub struct Reported {
    pub build: String,
    pub protocol: u32,
    pub peer_protocol: u32,
    pub wire: u64,
}

/// Parse `mmrc --version --protocols` output.
pub fn parse_reported(text: &str) -> Option<Reported> {
    let mut lines = text.lines();
    let build = lines
        .next()?
        .rsplit_once(" (")?
        .1
        .strip_suffix(')')?
        .to_string();
    let field = |name: &str| text.lines().find_map(|l| l.strip_prefix(name));
    Some(Reported {
        build,
        protocol: field("wrapper protocol ")?.trim().parse().ok()?,
        peer_protocol: field("peer protocol ")?.trim().parse().ok()?,
        wire: u64::from_str_radix(field("wire ")?.trim(), 16).ok()?,
    })
}

/// What the mmrc binary at `exe` reports, run with `--version --protocols`.
fn reported(exe: &Path) -> Option<Reported> {
    let out = Command::new(exe)
        .args(["--version", "--protocols"])
        .env_remove(REEXEC_VAR)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    parse_reported(&String::from_utf8_lossy(&out.stdout))
}

/// Whether a process refused by `daemon` (its hello) on `channel`, having been run again for
/// this daemon's build already or not (`again`), runs `installed` (what the installed binary
/// reports): only one not run again, for a binary that fits the daemon (its protocol on the
/// channel and wire).
pub fn should_run(daemon: &Hello, channel: Channel, again: bool, installed: &Reported) -> bool {
    let protocol = match channel {
        Channel::Local => installed.protocol,
        Channel::Peer => installed.peer_protocol,
    };
    !again && protocol == daemon.protocol && installed.wire == daemon.wire
}

/// Variables this process changed in its own environment, as it was started with them (`None`:
/// unset).
static STARTED_WITH: Mutex<Vec<(OsString, Option<OsString>)>> = Mutex::new(Vec::new());

/// Called before this process changes variable `name` of its own environment: it is run again
/// ([`rerun`]) with the value it was started with, which goes with its arguments. (A compile in a
/// build slot whose paths were made the real ones would else keep the slot's in its arguments
/// alone.)
pub fn changing(name: &OsStr) {
    let mut all = STARTED_WITH.lock().unwrap_or_else(|p| p.into_inner());
    if !all.iter().any(|(k, _)| k == name) {
        all.push((name.to_os_string(), std::env::var_os(name)));
    }
}

/// Give `cmd` the variables `started_with` holds as this process got them.
fn as_started(cmd: &mut Command, started_with: &[(OsString, Option<OsString>)]) {
    for (k, v) in started_with {
        match v {
            Some(v) => cmd.env(k, v),
            None => cmd.env_remove(k),
        };
    }
}

/// This process, run again as the installed mmrc ([`rerun`]).
pub struct Rerun(Command);

impl Rerun {
    /// Replace this process with it ([`crate::sys::exec`]). Returns only if it could not.
    pub fn exec(mut self) -> std::io::Error {
        crate::sys::exec(&mut self.0)
    }

    /// Start it beside this process, which then ends: for the tray, as Windows can't replace a
    /// process. It gets no console window.
    #[cfg(windows)]
    pub fn detach(mut self) -> std::io::Result<()> {
        use std::os::windows::process::CommandExt;
        use windows_sys::Win32::System::Threading::DETACHED_PROCESS;
        self.0
            .creation_flags(DETACHED_PROCESS)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map(drop)
    }
}

/// The path this process was run by, also once another file has taken its place.
fn own_path() -> std::io::Result<PathBuf> {
    if cfg!(windows) {
        std::env::current_exe()
    } else {
        crate::service::daemon_exe()
    }
}

/// This process run again as the installed mmrc (the file now at this process's path, under
/// the name it was run by) with the arguments, environment and stdio it got, when the daemon
/// that refused it (`daemon`, its hello on `channel`) is that binary's protocol and wire:
/// never twice for one build ([`REEXEC_VAR`]). `None`: it would not help.
pub fn rerun(daemon: &Hello, channel: Channel) -> Option<Rerun> {
    let again = std::env::var_os(REEXEC_VAR).is_some_and(|b| b == *daemon.build);
    if again {
        return None;
    }
    let exe = own_path().ok()?;
    let mmrc = crate::service::mmrc_program().unwrap_or_else(|_| exe.clone());
    let installed = reported(&mmrc)?;
    if !should_run(daemon, channel, again, &installed) {
        return None;
    }
    let mut args = std::env::args_os();
    let argv0: OsString = args.next().unwrap_or_else(|| exe.clone().into_os_string());
    let mut cmd = Command::new(&exe);
    cmd.args(args);
    as_started(
        &mut cmd,
        &STARTED_WITH.lock().unwrap_or_else(|p| p.into_inner()),
    );
    cmd.env(REEXEC_VAR, &daemon.build);
    crate::sys::set_arg0(&mut cmd, &argv0);
    tracing::debug!(
        "mmrc {} cannot talk to the daemon's {}: running the installed {} again",
        crate::build(),
        daemon.build,
        installed.build
    );
    Some(Rerun(cmd))
}

/// [`rerun`], run at once. Returns only when it doesn't help (`None`) or the exec failed (the
/// error).
pub fn run_installed(daemon: &Hello, channel: Channel) -> Option<std::io::Error> {
    rerun(daemon, channel).map(Rerun::exec)
}

/// The daemon's hello in an error that says it can't talk to this mmrc
/// ([`crate::protocol::VersionMismatch`]), anywhere in `e`'s chain.
pub fn refused_by(e: &anyhow::Error) -> Option<Hello> {
    e.chain().find_map(|c| {
        let io = c.downcast_ref::<std::io::Error>()?;
        let m = io
            .get_ref()?
            .downcast_ref::<crate::protocol::VersionMismatch>()?;
        Some(m.daemon.clone())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hello(protocol: u32, wire: u64) -> Hello {
        Hello {
            channel: Channel::Local,
            protocol,
            build: "new".into(),
            wire,
            time: 2,
        }
    }

    #[test]
    fn version_output_parsed() {
        let text = "mmrc 1.1.0 (v1-3-gabcdef012345-dirty)\nwrapper protocol 1\npeer protocol 1\n\
                    wire 00ff00ff00ff00ff\nbuilt 1700000000\n";
        assert_eq!(
            parse_reported(text),
            Some(Reported {
                build: "v1-3-gabcdef012345-dirty".into(),
                protocol: 1,
                peer_protocol: 1,
                wire: 0x00ff_00ff_00ff_00ff,
            })
        );
        assert_eq!(parse_reported("mmrc 1.1.0 (x)\n"), None);
        assert_eq!(parse_reported(""), None);
    }

    /// Run again with the variables it was started with: a changed one as it was, one it set
    /// itself unset.
    #[test]
    fn runs_again_with_the_environment_it_got() {
        let mut cmd = Command::new("x");
        let was = |k: &str, v: Option<&str>| (k.into(), v.map(Into::into));
        as_started(
            &mut cmd,
            &[
                was("CARGO_HOME", Some("/slot")),
                was("RUSTC_BOOTSTRAP", None),
            ],
        );
        let got: Vec<_> = cmd.get_envs().collect();
        assert_eq!(
            got,
            [
                (OsStr::new("CARGO_HOME"), Some(OsStr::new("/slot"))),
                (OsStr::new("RUSTC_BOOTSTRAP"), None),
            ]
        );
    }

    /// Run again only for an installed binary that fits the daemon, and never twice.
    #[test]
    fn runs_again_once_and_only_to_fit() {
        let installed = Reported {
            build: "new".into(),
            protocol: 1,
            peer_protocol: 3,
            wire: 7,
        };
        assert!(should_run(&hello(1, 7), Channel::Local, false, &installed));
        assert!(!should_run(&hello(1, 7), Channel::Local, true, &installed));
        assert!(!should_run(&hello(2, 7), Channel::Local, false, &installed));
        assert!(!should_run(&hello(1, 8), Channel::Local, false, &installed));
        assert!(should_run(&hello(3, 7), Channel::Peer, false, &installed));
    }

    /// A process whose binary was replaced (an upgrade) still knows its path, which the new one
    /// is run by.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_replaced_binary_is_run_by_its_path() {
        let d = tempfile::tempdir().unwrap();
        let exe = d.path().canonicalize().unwrap().join("mmrc");
        std::fs::copy(std::env::current_exe().unwrap(), &exe).unwrap();
        let mut c = Command::new(&exe);
        c.args(["--exact", "reexec::tests::replaced_child", "--ignored"])
            .env("MMRC_REEXEC_TEST", &exe);
        // Busy while a child another test forked still holds the copy open for writing.
        let o = loop {
            match c.output() {
                Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy => {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                r => break r.unwrap(),
            }
        };
        let text = String::from_utf8_lossy(&o.stdout);
        assert!(o.status.success() && text.contains("1 passed"), "{o:?}");
    }

    /// The child of [`a_replaced_binary_is_run_by_its_path`].
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "run by a_replaced_binary_is_run_by_its_path"]
    fn replaced_child() {
        let Some(exe) = std::env::var_os("MMRC_REEXEC_TEST").map(PathBuf::from) else {
            return;
        };
        let new = exe.with_extension("new");
        std::fs::write(&new, b"new").unwrap();
        std::fs::rename(&new, &exe).unwrap();
        assert_ne!(std::env::current_exe().unwrap(), exe);
        assert_eq!(own_path().unwrap(), exe);
    }
}
