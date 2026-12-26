//! [`super::spawn_long_lived`] on Windows. std's `Command` creates its pipes uninheritable and
//! makes the child's ends inheritable only under a lock held across `CreateProcess`, so a
//! concurrent spawn never inherits another's pipe: `Command` serves.

use super::{Io, Spec};
use std::fs::File;
use std::io::{self, Read};
use std::os::windows::io::OwnedHandle;
use std::os::windows::process::CommandExt;
use std::process::{Child, Command, ExitStatus, Stdio};

/// A descriptor number to keep in a child: Windows children are handed none.
pub type RawFd = i32;

/// `CREATE_NEW_PROCESS_GROUP`: Ctrl-C in our console does not reach the child.
const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
/// `CREATE_NO_WINDOW`: a console program gets no window.
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
/// `BELOW_NORMAL_PRIORITY_CLASS`.
const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x0000_4000;

/// A child started by [`spawn_long_lived`]: its pid and the parent's ends of its
/// [`Io::Pipe`]s. Dropping it neither kills nor waits for the child.
#[derive(Debug)]
pub struct LongChild {
    pub pid: crate::sys::Pid,
    pub stdin: Option<File>,
    pub stdout: Option<File>,
    pub stderr: Option<File>,
    child: Child,
}

impl LongChild {
    /// The pid, as `std::process::Child::id` gives it.
    pub fn id(&self) -> u32 {
        self.pid as u32
    }

    /// Wait for the child to exit (later calls return the same status).
    pub fn wait(&mut self) -> io::Result<ExitStatus> {
        drop(self.stdin.take());
        self.child.wait()
    }

    /// The child's status if it has exited.
    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        self.child.try_wait()
    }

    /// End the child at once (`TerminateProcess`), unless it has exited already.
    pub fn kill(&mut self) -> io::Result<()> {
        if self.child.try_wait()?.is_some() {
            return Ok(());
        }
        self.child.kill()
    }
}

/// Make this process's own standard handles uninheritable, once. A child is handed every
/// inheritable handle, and the standard handles this process was given are: a long-lived
/// child would hold the pipe a parent reads our output from, and the parent would never see
/// its end. A child given ours (`Stdio::inherit`) still gets them: `Command` hands it
/// inheritable duplicates.
pub fn std_handles_not_inherited() {
    use windows_sys::Win32::Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation};
    use windows_sys::Win32::System::Console::{
        GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
    };
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        for which in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
            // SAFETY: GetStdHandle returns a handle of this process or null/invalid, and
            // SetHandleInformation only changes its inherit flag (failing on a bad one).
            unsafe {
                let h = GetStdHandle(which);
                if !h.is_null() && h != windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE {
                    SetHandleInformation(h, HANDLE_FLAG_INHERIT, 0);
                }
            }
        }
    });
}

/// Start `spec` as Task Scheduler starts a task: handed none of this process's handles
/// (`bInheritHandles` false, so no standard handles either), with no console, in a process
/// group of its own. Its pid.
#[cfg(feature = "test-hooks")]
pub fn spawn_inheriting_nothing(spec: &Spec) -> io::Result<u32> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        CREATE_UNICODE_ENVIRONMENT, CreateProcessW, DETACHED_PROCESS, PROCESS_INFORMATION,
        STARTUPINFOW,
    };
    let wide = |s: &std::ffi::OsStr| s.encode_wide().chain(Some(0)).collect::<Vec<u16>>();
    let mut line = Vec::new();
    quote_arg(spec.program.as_os_str(), &mut line);
    for a in &spec.args {
        line.push(u16::from(b' '));
        quote_arg(a, &mut line);
    }
    line.push(0);
    let mut env = spec.env.clone();
    env.sort_by_key(|(k, _)| k.to_ascii_uppercase());
    let mut block: Vec<u16> = Vec::new();
    for (k, v) in &env {
        block.extend(k.encode_wide());
        block.push(u16::from(b'='));
        block.extend(v.encode_wide());
        block.push(0);
    }
    if env.is_empty() {
        block.push(0);
    }
    block.push(0);
    let program = wide(spec.program.as_os_str());
    let cwd = spec.cwd.as_ref().map(|d| wide(d.as_os_str()));
    // SAFETY: all-zero structs are valid; `cb` is the size the call checks.
    let mut si: STARTUPINFOW = unsafe { std::mem::zeroed() };
    si.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
    // SAFETY: as above; the call fills it.
    let mut pi: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: NUL-terminated strings and a double-NUL-terminated environment block that live
    // across the call; `line` is writable, as the call may change it.
    let ok = unsafe {
        CreateProcessW(
            program.as_ptr(),
            line.as_mut_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            0,
            CREATE_UNICODE_ENVIRONMENT | CREATE_NEW_PROCESS_GROUP | DETACHED_PROCESS,
            block.as_ptr().cast(),
            cwd.as_ref().map_or(std::ptr::null(), |c| c.as_ptr()),
            &si,
            &mut pi,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the handles the call returned, closed once.
    unsafe {
        CloseHandle(pi.hProcess);
        CloseHandle(pi.hThread);
    }
    Ok(pi.dwProcessId)
}

/// Append `a` to a command line as the C runtime splits it back: quoted when it is empty or
/// holds a space, tab or quote, each quote escaped, and the backslashes before a quote or the
/// closing quote doubled.
#[cfg(feature = "test-hooks")]
fn quote_arg(a: &std::ffi::OsStr, out: &mut Vec<u16>) {
    use std::os::windows::ffi::OsStrExt;
    let w: Vec<u16> = a.encode_wide().collect();
    let special = |c: u16| c == u16::from(b' ') || c == u16::from(b'\t') || c == u16::from(b'"');
    if !w.is_empty() && !w.iter().any(|&c| special(c)) {
        out.extend(w);
        return;
    }
    let backslash = u16::from(b'\\');
    out.push(u16::from(b'"'));
    let mut run = 0;
    for c in w {
        if c == backslash {
            run += 1;
        } else {
            if c == u16::from(b'"') {
                out.extend(std::iter::repeat_n(backslash, run + 1));
            }
            run = 0;
        }
        out.push(c);
    }
    out.extend(std::iter::repeat_n(backslash, run));
    out.push(u16::from(b'"'));
}

fn stdio(io: Io) -> Stdio {
    match io {
        Io::Null => Stdio::null(),
        Io::Inherit => Stdio::inherit(),
        Io::Fd(h) => Stdio::from(h),
        Io::Pipe => Stdio::piped(),
    }
}

fn file(h: Option<impl Into<OwnedHandle>>) -> Option<File> {
    h.map(|h| File::from(h.into()))
}

/// Start `spec` with exactly its environment, its stdio as given, no other handle, in a
/// process group of its own; detached from our console (no window) when `session`. `keep` must
/// be empty: Windows hands a child no descriptors.
pub fn spawn_long_lived(
    spec: &Spec,
    stdio3: [Io; 3],
    keep: &[(RawFd, RawFd)],
    session: bool,
) -> io::Result<LongChild> {
    if !keep.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Windows children are handed no descriptors",
        ));
    }
    std_handles_not_inherited();
    let mut cmd = Command::new(&spec.program);
    cmd.args(&spec.args)
        .env_clear()
        .envs(spec.env.iter().cloned());
    if let Some(d) = &spec.cwd {
        cmd.current_dir(d);
    }
    let [i, o, e] = stdio3;
    cmd.stdin(stdio(i)).stdout(stdio(o)).stderr(stdio(e));
    let mut flags = CREATE_NEW_PROCESS_GROUP;
    if session {
        flags |= CREATE_NO_WINDOW;
    }
    if super::PRIORITY.get() == Some(crate::power::JobPriority::Background) {
        flags |= BELOW_NORMAL_PRIORITY_CLASS;
    }
    cmd.creation_flags(flags);
    let mut child = cmd.spawn()?;
    Ok(LongChild {
        pid: child.id() as crate::sys::Pid,
        stdin: file(child.stdin.take()),
        stdout: file(child.stdout.take()),
        stderr: file(child.stderr.take()),
        child,
    })
}

/// Read `out` and `err` to their ends at once (`err` on a thread of its own), so that a child
/// filling one pipe never blocks while we wait on the other.
pub(super) fn read_both(out: Option<File>, err: Option<File>) -> io::Result<(Vec<u8>, Vec<u8>)> {
    let err_reader = err.map(|mut f| {
        std::thread::spawn(move || {
            let mut b = Vec::new();
            f.read_to_end(&mut b).map(|_| b)
        })
    });
    let mut o = Vec::new();
    let read_out = match out {
        Some(mut f) => f.read_to_end(&mut o).map(drop),
        None => Ok(()),
    };
    let e = match err_reader {
        Some(t) => t
            .join()
            .unwrap_or_else(|_| Err(io::Error::other("stderr reader panicked")))?,
        None => Vec::new(),
    };
    read_out?;
    Ok((o, e))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runs_a_program_and_reads_both_pipes() {
        let spec = Spec {
            program: "cmd.exe".into(),
            args: vec!["/c".into(), "echo out& echo err 1>&2".into()],
            env: std::env::vars_os().collect(),
            cwd: None,
        };
        let out = super::super::output(&spec).unwrap();
        assert!(out.status.success());
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "out");
        assert_eq!(String::from_utf8_lossy(&out.stderr).trim(), "err");
    }

    /// [`super::super::output_or_kill`] returns at its limit though a process the child
    /// started, which outlives it, holds its output open.
    #[test]
    fn output_or_kill_ends_at_its_limit() {
        let spec = Spec {
            program: "cmd.exe".into(),
            args: ["/c", "start", "/b", "ping", "-n", "60", "127.0.0.1"]
                .map(std::ffi::OsString::from)
                .to_vec(),
            env: std::env::vars_os().collect(),
            cwd: None,
        };
        let started = std::time::Instant::now();
        let limit = std::time::Duration::from_secs(3);
        let out = super::super::output_or_kill(&spec, Io::Null, limit).unwrap();
        assert!(out.is_none(), "{out:?}");
        assert!(started.elapsed() < std::time::Duration::from_secs(45));
    }

    #[test]
    fn missing_program_is_an_error() {
        let spec = Spec {
            program: "mmrc-no-such-program".into(),
            args: Vec::new(),
            env: std::env::vars_os().collect(),
            cwd: None,
        };
        let e = spawn_long_lived(&spec, [Io::Null, Io::Null, Io::Null], &[], false).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::NotFound);
    }
}
