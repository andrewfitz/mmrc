//! `mmrc daemon` and `mmrc stop`.

use super::{
    CONTROL_TIMEOUT, SETTLE, control_within, no_daemon, version_mismatch, wait_until_gone_within,
};
use crate::config::Paths;
use crate::daemon::server::PID_FILE;
use crate::{config, daemon, service};
use std::path::Path;
use std::time::Duration;

/// `mmrc daemon`: run the daemon on the listener it finds (a service's socket, one an
/// autostarting wrapper bound, or its own); exits 0 at once if another daemon runs.
pub(super) fn run_daemon() -> anyhow::Result<i32> {
    // Started by launchd from a binary not signed with this Mac's identity yet (a `cargo
    // install` since): sign it and run it signed, before anything is opened, so macOS checks
    // drive access against the identity it already allowed (`signing`).
    #[cfg(target_os = "macos")]
    if cfg!(target_os = "macos")
        && std::env::var_os("XPC_SERVICE_NAME").is_some_and(|v| v == service::LAUNCHD_LABEL)
        && let Some(exe) = crate::signing::sign_running_binary()
    {
        use std::os::unix::process::CommandExt;
        let e = std::process::Command::new(&exe)
            .args(std::env::args_os().skip(1))
            .exec();
        eprintln!(
            "mmrc: running the signed {} failed ({e}). Continuing",
            exe.display()
        );
    }
    daemon::server::run(&config::paths())?;
    Ok(0)
}

/// `mmrc daemon --env-file <file>`, as the Windows Task Scheduler task runs it: the environment
/// from `file` ([`service::windows::read_env_file`]); run from the installed binary, it starts
/// the daemon from a copy ([`service::windows::running_copy`]) and exits; run from the copy, it
/// lets go of a console of its own (the window Task Scheduler opened) and runs
/// [`run_daemon`].
pub(super) fn run_task_daemon(env_file: &Path) -> anyhow::Result<i32> {
    use anyhow::Context;
    service::windows::read_env_file(env_file)
        .with_context(|| format!("reading {}", env_file.display()))?;
    match service::windows::running_copy() {
        Ok(Some(copy)) => {
            service::windows::start_copy(&copy)
                .with_context(|| format!("starting {}", copy.display()))?;
            return Ok(0);
        }
        Ok(None) => {}
        // No copy can be had: the daemon runs from this binary.
        Err(e) => eprintln!("mmrc: copying the daemon's binary: {e}"),
    }
    #[cfg(windows)]
    crate::sys::detach_console();
    let code = run_daemon();
    service::windows::rerun_if_replaced();
    code
}

pub(super) fn stop() -> anyhow::Result<i32> {
    let paths = config::paths();
    // Only a service of this socket starts its daemon again.
    let served = service::serves(&paths.socket);
    Ok(stop_at(&paths, CONTROL_TIMEOUT, SETTLE, served))
}

/// `stop` against `paths`; returns the exit code: 0 if the daemon stopped or none was running,
/// 1 if it is still answering or did not take the request (silent, busy, ...). Under a service
/// (`service_installed`), a daemon that took the request is done: the socket stays. A daemon of
/// another protocol refuses the request: the service is restarted (`service_installed`), or the
/// pid in `daemon.pid` is sent SIGTERM.
fn stop_at(paths: &Paths, timeout: Duration, settle: Duration, service_installed: bool) -> i32 {
    let socket = &paths.socket;
    match control_within(socket, crate::protocol::Control::Shutdown, timeout) {
        // The service manager keeps the socket listening and starts the daemon again, so the
        // socket never goes away: nothing to wait for.
        Ok(_) if service_installed => {
            println!(
                "mmrc: daemon stopped. The service starts it again (on the next connect at \
                 the latest). `mmrc service uninstall` stops it for good"
            );
            0
        }
        Ok(_) if wait_until_gone_within(socket, settle) => {
            println!("mmrc: daemon stopped");
            0
        }
        Ok(_) => {
            eprintln!(
                "mmrc: the daemon on {} was asked to stop but is still answering after {settle:?}",
                socket.display()
            );
            1
        }
        Err(e) if no_daemon(&e) => {
            eprintln!("mmrc: no daemon running on {} ({e})", socket.display());
            0
        }
        Err(e) if version_mismatch(&e).is_some() => {
            stop_other_version(paths, &e, settle, service_installed)
        }
        Err(e) => {
            eprintln!(
                "mmrc: could not stop the daemon on {}: {e}",
                socket.display()
            );
            1
        }
    }
}

/// Stop a daemon that refuses our hello, without the protocol.
fn stop_other_version(
    paths: &Paths,
    e: &std::io::Error,
    settle: Duration,
    service_installed: bool,
) -> i32 {
    if service_installed {
        return match service::restart() {
            Ok(()) => {
                println!("mmrc: {e}. Restarted the service, which runs the installed binary");
                0
            }
            Err(err) => {
                eprintln!("mmrc: {e}. Restarting the service failed: {err:#}");
                1
            }
        };
    }
    let Some(pid) = lock_holder_pid(&paths.dir) else {
        eprintln!(
            "mmrc: {e}, and {} names no running daemon. Stop it by hand",
            paths.dir.join(PID_FILE).display()
        );
        return 1;
    };
    // SIGTERM (Windows: the daemon's termination event).
    if let Err(err) = crate::sys::terminate(pid) {
        eprintln!("mmrc: {e}. Signalling pid {pid} failed: {err}");
        return 1;
    }
    if wait_until_gone_within(&paths.socket, settle) {
        println!("mmrc: {e}. Stopped it (pid {pid})");
        0
    } else {
        eprintln!("mmrc: {e}. Sent pid {pid} SIGTERM, but it still answers after {settle:?}");
        1
    }
}

/// The pid in `<dir>/daemon.pid`, if a process holds `daemon.lock`: the daemon writes the file
/// after taking the lock, so with the lock free the file is stale and its pid may be another
/// process's by now.
pub(crate) fn lock_holder_pid(dir: &Path) -> Option<crate::sys::Pid> {
    let pid: crate::sys::Pid = std::fs::read_to_string(dir.join(PID_FILE))
        .ok()?
        .trim()
        .parse()
        .ok()?;
    (pid > 1 && !service::daemon_lock_free(dir)).then_some(pid)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::fake;
    use crate::protocol::ServerMsg;
    use crate::test_util::paths_in as paths;

    const SHORT: Duration = Duration::from_millis(300);

    fn stop_at(p: &Paths, timeout: Duration, settle: Duration) -> i32 {
        super::stop_at(p, timeout, settle, false)
    }

    #[test]
    fn stop_without_a_daemon_succeeds() {
        let d = tempfile::tempdir().unwrap();
        assert_eq!(stop_at(&paths(d.path(), "none.sock"), SHORT, SHORT), 0);
        let stale = paths(d.path(), "stale.sock");
        drop(crate::sys::net::UnixListener::bind(&stale.socket).unwrap());
        assert_eq!(stop_at(&stale, SHORT, SHORT), 0);
    }

    #[test]
    fn stop_fails_when_the_daemon_keeps_answering() {
        let d = tempfile::tempdir().unwrap();
        let p = paths(d.path(), "d.sock");
        fake::daemon(
            &p.socket,
            Some(ServerMsg::Control(crate::protocol::ControlReply::Done)),
        );
        assert_eq!(stop_at(&p, Duration::from_secs(10), SHORT), 1);
    }

    #[test]
    fn stop_fails_when_the_daemon_is_silent_or_busy() {
        let d = tempfile::tempdir().unwrap();
        let silent = paths(d.path(), "silent.sock");
        fake::daemon(&silent.socket, None);
        assert_eq!(stop_at(&silent, SHORT, SHORT), 1);
        let busy = paths(d.path(), "busy.sock");
        fake::daemon(
            &busy.socket,
            Some(ServerMsg::Busy("protocol version".into())),
        );
        assert_eq!(stop_at(&busy, Duration::from_secs(10), SHORT), 1);
    }

    /// Under a service the socket stays (the service manager owns it), so a
    /// daemon that took the request is not waited on.
    #[test]
    fn stop_under_a_service_does_not_wait_for_the_socket() {
        let d = tempfile::tempdir().unwrap();
        let p = paths(d.path(), "d.sock");
        fake::daemon(
            &p.socket,
            Some(ServerMsg::Control(crate::protocol::ControlReply::Done)),
        );
        let t = std::time::Instant::now();
        let long = Duration::from_secs(60);
        assert_eq!(super::stop_at(&p, Duration::from_secs(10), long, true), 0);
        assert!(t.elapsed() < long, "waited for the socket");
    }

    /// A daemon of another protocol with no `daemon.pid` whose pid holds `daemon.lock`: nothing
    /// to signal, so `stop` fails (and signals nobody: a stale pid may be anyone's by now).
    #[test]
    fn stop_of_another_version_needs_the_lock_holders_pid() {
        let d = tempfile::tempdir().unwrap();
        let p = paths(d.path(), "d.sock");
        fake::mismatched(&p.socket);
        assert_eq!(stop_at(&p, Duration::from_secs(10), SHORT), 1);
        // A pid file, but nobody holds the lock: stale.
        std::fs::write(d.path().join(PID_FILE), "999999\n").unwrap();
        assert_eq!(lock_holder_pid(d.path()), None);
        let held = std::fs::File::create(d.path().join("daemon.lock")).unwrap();
        // SAFETY: flock on a descriptor this test owns; dropping it releases the lock.
        assert_eq!(
            crate::sys::flock_rc(&held, crate::sys::LOCK_EX | crate::sys::LOCK_NB),
            0
        );
        assert_eq!(lock_holder_pid(d.path()), Some(999999));
    }
}
