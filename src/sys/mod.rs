//! Operating-system facilities behind one interface: Unix in `unix.rs`, Windows in
//! `windows.rs`. Portable code calls these and never names an OS.

#[cfg(unix)]
mod unix;
#[cfg(unix)]
pub use unix::*;
#[cfg(windows)]
pub mod acl;
#[cfg(windows)]
pub mod windows;
#[cfg(windows)]
pub use windows::*;
#[cfg(windows)]
pub mod winproc;
#[cfg(windows)]
pub mod winreg;

pub mod firstrun;
pub mod fs;
pub mod metered;
pub mod net;
pub mod notify;
pub mod powershell;
pub mod vpn;

pub use notify::notify;

/// A process id (`pid_t` on Unix, the process id on Windows).
pub type Pid = i32;

/// A user id: the uid on Unix; on Windows the last subauthority (RID) of the user's SID.
pub type Uid = u32;

/// This process's id.
pub fn pid() -> Pid {
    std::process::id() as Pid
}

/// Process setup, first thing in `main` before any thread exists: on Windows, `HOME` is set to
/// the user's profile dir when unset. Nothing on Unix.
pub fn init() {
    #[cfg(windows)]
    windows::init();
}

/// Whether `e` says the system is short of something for now (processes, open files, memory), or
/// that the call was interrupted or the file in use: not that the file or program is bad.
pub fn passing(e: &std::io::Error) -> bool {
    use std::io::ErrorKind::{ExecutableFileBusy, Interrupted, OutOfMemory, WouldBlock};
    #[cfg(unix)]
    let short = |code| {
        matches!(
            code,
            libc::EMFILE | libc::ENFILE | libc::ENOMEM | libc::ENOBUFS | libc::EAGAIN
        )
    };
    #[cfg(windows)]
    let short = |code: i32| {
        use windows_sys::Win32::Foundation::*;
        [
            ERROR_TOO_MANY_OPEN_FILES,
            ERROR_NOT_ENOUGH_MEMORY,
            ERROR_OUTOFMEMORY,
            ERROR_SHARING_VIOLATION,
            ERROR_LOCK_VIOLATION,
            ERROR_NO_PROC_SLOTS,
            ERROR_NO_SYSTEM_RESOURCES,
            ERROR_WORKING_SET_QUOTA,
            ERROR_PAGEFILE_QUOTA,
            ERROR_COMMITMENT_LIMIT,
            ERROR_NOT_ENOUGH_QUOTA,
        ]
        .contains(&(code as u32))
    };
    matches!(
        e.kind(),
        Interrupted | WouldBlock | OutOfMemory | ExecutableFileBusy
    ) || e.raw_os_error().is_some_and(short)
}

/// [`flock`] as `flock(2)` returns: 0, or -1 when it failed (tests compare it with 0).
pub fn flock_rc(f: &std::fs::File, op: i32) -> i32 {
    if flock(f, op).is_ok() { 0 } else { -1 }
}

/// Run `cmd` in this process's place. Unix: `exec`. Windows, which has no `exec`: run it with
/// our stdio, wait (Ctrl-C reaching only the child, [`windows::absorb_ctrl`]), and exit with
/// its exit code. Returns only if it could not be started.
pub fn exec(cmd: &mut std::process::Command) -> std::io::Error {
    #[cfg(unix)]
    {
        std::os::unix::process::CommandExt::exec(cmd)
    }
    #[cfg(windows)]
    {
        let _absorb = windows::absorb_ctrl();
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => return e,
        };
        match child.wait() {
            Ok(st) => std::process::exit(st.code().unwrap_or(1)),
            Err(e) => e,
        }
    }
}

/// The pid of the process that ran this program in its place ([`exec`]), if one did: its own,
/// or on Windows, where it is a child of that process, its parent's.
pub fn execd_by() -> Pid {
    if cfg!(windows) { parent_pid() } else { pid() }
}

/// Whether `ppid`, this process's parent when it started, still runs. Unix gives a process
/// whose parent exits another one; Windows leaves the pid as it was ([`windows::parent_runs`]).
pub fn child_of(ppid: u32) -> bool {
    parent_pid() as u32 == ppid && {
        #[cfg(windows)]
        let runs = windows::parent_runs(pid());
        #[cfg(unix)]
        let runs = true;
        runs
    }
}

/// Run `cmd` under the name `arg0` (its `argv[0]`) where the OS has one apart from the
/// program's path (Unix); elsewhere the program's path is its name.
pub fn set_arg0(cmd: &mut std::process::Command, arg0: &std::ffi::OsStr) {
    #[cfg(unix)]
    std::os::unix::process::CommandExt::arg0(cmd, arg0);
    #[cfg(windows)]
    let _ = (cmd, arg0);
}

/// Whether `line` of a rustc's stderr speaks of an error.
pub fn says_error(line: &[u8]) -> bool {
    line.windows(5).any(|w| w == b"error")
}

/// The exit code to report for a rustc that ended with `code`, having said an error or not
/// (`said_error`). One ended from outside on Windows (`TerminateProcess`) has the code whoever
/// ended it gave, by custom 1: that of a failed compile, which says its error. It is reported
/// as Unix would a killed one, 128 + 9.
pub fn death_code(code: i32, said_error: bool) -> i32 {
    if cfg!(windows) && code == 1 && !said_error {
        128 + 9
    } else {
        code
    }
}

/// The signal that ended a process (`None` on Windows, where none does).
pub fn exit_signal(st: &std::process::ExitStatus) -> Option<i32> {
    #[cfg(unix)]
    {
        std::os::unix::process::ExitStatusExt::signal(st)
    }
    #[cfg(windows)]
    {
        let _ = st;
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_shortage_passes_and_a_bad_file_does_not() {
        #[cfg(unix)]
        let (short, bad) = (
            [libc::EMFILE, libc::ENOMEM, libc::EAGAIN, libc::ETXTBSY],
            [libc::ENOENT, libc::EACCES, libc::EIO, libc::ENOEXEC],
        );
        // Too many open files, not enough memory, a sharing violation, no system resources; not
        // found, access denied, a disk's CRC error (23, which is ENFILE elsewhere), a bad format.
        #[cfg(windows)]
        let (short, bad) = ([4, 8, 32, 1450], [2, 5, 23, 193]);
        for c in short {
            assert!(passing(&std::io::Error::from_raw_os_error(c)), "{c}");
        }
        for c in bad {
            assert!(!passing(&std::io::Error::from_raw_os_error(c)), "{c}");
        }
    }
}
