//! The process table without optional tools (`pgrep`, `pkill` and `ps` come from procps, which
//! minimal Linux systems leave out): Linux reads `/proc`; macOS, whose base system always has
//! `ps`, asks it; Windows reads each process's arguments from its environment block.

use mmrc::sys::Pid;
use std::path::Path;
#[cfg(unix)]
use std::process::Command;

/// One process: its pid, its parent's, and its argv joined by spaces.
#[derive(Debug, Clone)]
pub struct Proc {
    pub pid: Pid,
    pub ppid: Pid,
    pub args: String,
}

/// Every process this user can see.
pub fn all() -> Vec<Proc> {
    #[cfg(windows)]
    {
        from_snapshot()
    }
    #[cfg(unix)]
    if cfg!(target_os = "linux") {
        from_proc()
    } else {
        from_ps()
    }
}

/// [`all`] from a process snapshot; the arguments of the processes that can be read.
#[cfg(windows)]
fn from_snapshot() -> Vec<Proc> {
    mmrc::sys::winproc::snapshot()
        .into_iter()
        .map(|e| {
            let args = mmrc::sys::winproc::block(e.pid, false)
                .map(|b| {
                    (b.args.iter().map(|a| a.to_string_lossy().into_owned()))
                        .collect::<Vec<_>>()
                        .join(" ")
                })
                .unwrap_or_default();
            Proc {
                pid: e.pid,
                ppid: e.parent,
                args,
            }
        })
        .collect()
}

/// The processes whose argv contains `needle`.
pub fn matching(needle: &str) -> Vec<Proc> {
    all()
        .into_iter()
        .filter(|p| p.args.contains(needle))
        .collect()
}

/// The pids of the children of `pid`.
pub fn children(pid: Pid) -> Vec<Pid> {
    all()
        .into_iter()
        .filter(|p| p.ppid == pid)
        .map(|p| p.pid)
        .collect()
}

/// End every process whose argv contains `needle`, except this one: SIGKILL (and SIGCONT, for
/// a stopped one), or `TerminateProcess` on Windows.
pub fn kill_matching(needle: &str) {
    for p in matching(needle) {
        if p.pid != std::process::id() as Pid {
            super::harness::kill_pid(p.pid);
        }
    }
}

/// The command name of process `pid` (its executable's file name; empty if it is gone).
pub fn comm(pid: Pid) -> String {
    #[cfg(windows)]
    let name = mmrc::sys::winproc::image_path(pid)
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    #[cfg(unix)]
    let name = if cfg!(target_os = "linux") {
        std::fs::read_to_string(format!("/proc/{pid}/comm")).unwrap_or_default()
    } else {
        let o = Command::new("ps")
            .args(["-o", "comm=", "-p", &pid.to_string()])
            .output()
            .expect("ps");
        String::from_utf8_lossy(&o.stdout).into_owned()
    };
    Path::new(name.trim())
        .file_name()
        .map_or(String::new(), |n| n.to_string_lossy().into_owned())
}

/// [`all`] from `ps -A -o pid=,ppid=,args=`.
#[cfg(unix)]
fn from_ps() -> Vec<Proc> {
    let o = Command::new("ps")
        .args(["-A", "-o", "pid=,ppid=,args="])
        .output()
        .expect("ps");
    String::from_utf8_lossy(&o.stdout)
        .lines()
        .filter_map(|l| {
            let mut f = l.split_whitespace();
            let pid = f.next()?.parse().ok()?;
            let ppid = f.next()?.parse().ok()?;
            Some(Proc {
                pid,
                ppid,
                args: f.collect::<Vec<_>>().join(" "),
            })
        })
        .collect()
}

/// [`all`] from `/proc/<pid>/stat` (the parent: the 2nd field after the parenthesized command
/// name, which may itself hold spaces and parentheses) and `/proc/<pid>/cmdline`.
#[cfg(unix)]
fn from_proc() -> Vec<Proc> {
    let Ok(dir) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    dir.flatten()
        .filter_map(|e| {
            let pid: Pid = e.file_name().to_str()?.parse().ok()?;
            let stat = std::fs::read_to_string(e.path().join("stat")).ok()?;
            let after = &stat[stat.rfind(')')? + 1..];
            let ppid = after.split_whitespace().nth(1)?.parse().ok()?;
            let cmdline = std::fs::read(e.path().join("cmdline")).unwrap_or_default();
            let args = cmdline
                .split(|&b| b == 0)
                .filter(|a| !a.is_empty())
                .map(|a| String::from_utf8_lossy(a).into_owned())
                .collect::<Vec<_>>()
                .join(" ");
            Some(Proc { pid, ppid, args })
        })
        .collect()
}

/// Stop process `pid` where it is, as a hung process: SIGSTOP on Unix; on Windows each of its
/// threads suspended, until a look finds none that ran on (one may start another before it is
/// stopped). False if it could not be.
pub fn pause(pid: Pid) -> bool {
    #[cfg(unix)]
    {
        // SAFETY: kill has no memory effects; the caller names a process of its own.
        unsafe { libc::kill(pid, libc::SIGSTOP) == 0 }
    }
    #[cfg(windows)]
    {
        (0..1000).any(|_| {
            let mut ran = false;
            let all = threads::each(pid, |h| {
                threads::suspended(h) || {
                    ran = true;
                    threads::suspend(h)
                }
            });
            all && !ran
        })
    }
}

/// Let process `pid`, [`pause`]d, run again: SIGCONT on Unix; on Windows each of its threads
/// resumed until none is suspended.
pub fn resume(pid: Pid) {
    #[cfg(unix)]
    // SAFETY: as in `pause`.
    unsafe {
        libc::kill(pid, libc::SIGCONT);
    }
    #[cfg(windows)]
    threads::each(pid, threads::resume);
}

/// Whether process `pid` is [`pause`]d: state `T` in `/proc/<pid>/stat` on Linux, in
/// `ps -o stat=` on macOS; on Windows, whose threads [`pause`] suspended, that one still is
/// ([`resume`] leaves none). Not every one: the system starts threads of its own in a stopped
/// process too, such as its thread pool's once a process the daemon watches ends.
pub fn paused(pid: Pid) -> bool {
    #[cfg(windows)]
    {
        let mut any = false;
        threads::each(pid, |h| {
            any |= threads::suspended(h);
            true
        });
        any
    }
    #[cfg(unix)]
    {
        let state = if cfg!(target_os = "linux") {
            std::fs::read_to_string(format!("/proc/{pid}/stat"))
                .ok()
                .and_then(|st| {
                    st.rsplit_once(')')
                        .map(|(_, rest)| rest.trim_start().to_string())
                })
        } else {
            Command::new("ps")
                .args(["-o", "stat=", "-p", &pid.to_string()])
                .output()
                .ok()
                .map(|o| String::from_utf8_lossy(&o.stdout).trim_start().to_string())
        };
        state.is_some_and(|st| st.starts_with('T'))
    }
}

/// The threads of a process on Windows, from a thread snapshot.
#[cfg(windows)]
mod threads {
    use mmrc::sys::Pid;
    use windows_sys::Win32::Foundation::{
        CloseHandle, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
    };
    use windows_sys::Win32::System::Diagnostics::Debug::{CONTEXT, GetThreadContext};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
    };
    use windows_sys::Win32::System::Threading::{
        OpenThread, ResumeThread, SuspendThread, THREAD_GET_CONTEXT, THREAD_SUSPEND_RESUME,
        THREAD_SYNCHRONIZE, WaitForSingleObject,
    };

    /// `f` on each thread of `pid` that has not ended: true if there was one and `f` held for
    /// every one.
    pub fn each(pid: Pid, mut f: impl FnMut(HANDLE) -> bool) -> bool {
        // SAFETY: returns a new snapshot handle or INVALID_HANDLE_VALUE.
        let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
        if snap == INVALID_HANDLE_VALUE {
            return false;
        }
        let mut e = THREADENTRY32 {
            dwSize: std::mem::size_of::<THREADENTRY32>() as u32,
            ..Default::default()
        };
        let (mut any, mut all) = (false, true);
        // SAFETY: `e` has its size set; each call fills it.
        let mut ok = unsafe { Thread32First(snap, &mut e) } != 0;
        while ok {
            if e.th32OwnerProcessID == pid as u32 {
                // SAFETY: a new handle to the thread, or null.
                let h = unsafe {
                    OpenThread(
                        THREAD_SUSPEND_RESUME | THREAD_GET_CONTEXT | THREAD_SYNCHRONIZE,
                        0,
                        e.th32ThreadID,
                    )
                };
                if !h.is_null() {
                    // SAFETY: the handle opened above; it is signaled once the thread ended.
                    let ended = || unsafe { WaitForSingleObject(h, 0) } == WAIT_OBJECT_0;
                    if !ended() {
                        let held = f(h);
                        // One that ended meanwhile refuses what `f` asks of it.
                        if held || !ended() {
                            any = true;
                            all &= held;
                        }
                    }
                    // SAFETY: the handle opened above.
                    unsafe { CloseHandle(h) };
                }
            }
            // SAFETY: as above.
            ok = unsafe { Thread32Next(snap, &mut e) } != 0;
        }
        // SAFETY: the snapshot handle created above.
        unsafe { CloseHandle(snap) };
        any && all
    }

    /// Room for a thread's registers, aligned as the system asks for.
    #[repr(C, align(16))]
    struct Registers(CONTEXT);

    /// Suspend the thread, and wait until it is: `SuspendThread` only asks for it, and a thread
    /// in the kernel then runs on for a while. Its registers are given once it stands still.
    pub fn suspend(h: HANDLE) -> bool {
        use windows_sys::Win32::System::Diagnostics::Debug as debug;
        // SAFETY: a thread handle with THREAD_SUSPEND_RESUME.
        if unsafe { SuspendThread(h) } == u32::MAX {
            return false;
        }
        // SAFETY: an all-zero CONTEXT is valid; its flags name what is asked for.
        let mut r: Registers = unsafe { std::mem::zeroed() };
        r.0.ContextFlags = if cfg!(target_arch = "aarch64") {
            debug::CONTEXT_CONTROL_ARM64
        } else {
            debug::CONTEXT_CONTROL_AMD64
        };
        // SAFETY: a thread handle with THREAD_GET_CONTEXT, and room for this machine's CONTEXT.
        unsafe { GetThreadContext(h, &mut r.0) != 0 }
    }

    pub fn resume(h: HANDLE) -> bool {
        // How often it was suspended before the call; `u32::MAX` is a failure.
        // SAFETY: as above.
        let suspended = || match unsafe { ResumeThread(h) } {
            u32::MAX => 0,
            n => n,
        };
        while suspended() > 1 {}
        true
    }

    /// Whether the thread is suspended: its count before a suspend of our own, taken back.
    pub fn suspended(h: HANDLE) -> bool {
        // SAFETY: as above.
        let before = unsafe { SuspendThread(h) };
        // SAFETY: as above.
        unsafe { ResumeThread(h) };
        before != u32::MAX && before > 0
    }
}
