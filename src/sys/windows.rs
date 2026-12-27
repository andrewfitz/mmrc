//! The Windows side of [`crate::sys`]: Win32 calls through `windows-sys`.

use super::{Pid, Uid};
use std::fs::File;
use std::io;
use std::os::windows::io::{AsRawHandle, AsRawSocket};
use std::path::Path;
use std::sync::OnceLock;
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, ERROR_LOCK_VIOLATION, FILETIME, HANDLE, WAIT_TIMEOUT,
};
use windows_sys::Win32::Security::{
    EqualSid, GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, TOKEN_QUERY,
    TOKEN_USER, TokenUser,
};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle, LOCKFILE_EXCLUSIVE_LOCK,
    LOCKFILE_FAIL_IMMEDIATELY, LockFileEx, UnlockFileEx,
};
use windows_sys::Win32::System::IO::OVERLAPPED;
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetProcessTimes, OpenProcess, OpenProcessToken,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE, TerminateProcess,
    WaitForSingleObject,
};

/// `flock` operations, numbered as on Linux.
pub const LOCK_SH: i32 = 1;
pub const LOCK_EX: i32 = 2;
pub const LOCK_NB: i32 = 4;
pub const LOCK_UN: i32 = 8;

/// Where the lock byte is: far past any data, so the lock (mandatory on Windows) never stops a
/// read or write of the file itself.
const LOCK_OFFSET: u64 = 1 << 62;

/// A kernel handle closed when dropped.
#[derive(Debug)]
pub struct Handle(pub HANDLE);

impl Handle {
    /// `h` unless it is null or `INVALID_HANDLE_VALUE`, else the last error.
    pub fn check(h: HANDLE) -> io::Result<Handle> {
        if h.is_null() || h == windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE {
            Err(io::Error::last_os_error())
        } else {
            Ok(Handle(h))
        }
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: a handle we own, closed once.
        unsafe { CloseHandle(self.0) };
    }
}

// SAFETY: kernel handles may be used and closed from any thread.
unsafe impl Send for Handle {}
// SAFETY: as above; the calls made through a shared handle are thread-safe.
unsafe impl Sync for Handle {}

fn overlapped_at(offset: u64) -> OVERLAPPED {
    let mut ov = OVERLAPPED::default();
    ov.Anonymous.Anonymous.Offset = offset as u32;
    ov.Anonymous.Anonymous.OffsetHigh = (offset >> 32) as u32;
    ov
}

/// `flock(2)` for Windows: a byte-range lock (`LockFileEx`) on one byte past any data. As with
/// `flock`, a new lock replaces the one the handle holds. A lock held elsewhere is
/// `ErrorKind::WouldBlock` under `LOCK_NB`.
pub fn flock(f: &File, op: i32) -> io::Result<()> {
    let h = f.as_raw_handle() as HANDLE;
    let mut ov = overlapped_at(LOCK_OFFSET);
    // SAFETY: unlocking a range of a handle `f` keeps open; not holding it just fails.
    unsafe { UnlockFileEx(h, 0, 1, 0, &mut ov) };
    if op & LOCK_UN != 0 {
        return Ok(());
    }
    let mut flags = 0;
    if op & LOCK_EX != 0 {
        flags |= LOCKFILE_EXCLUSIVE_LOCK;
    }
    if op & LOCK_NB != 0 {
        flags |= LOCKFILE_FAIL_IMMEDIATELY;
    }
    let mut ov = overlapped_at(LOCK_OFFSET);
    // SAFETY: a synchronous handle: the call returns once the lock is had or refused.
    if unsafe { LockFileEx(h, flags, 0, 1, 0, &mut ov) } != 0 {
        return Ok(());
    }
    let e = io::Error::last_os_error();
    if e.raw_os_error() == Some(ERROR_LOCK_VIOLATION as i32) {
        return Err(io::Error::new(io::ErrorKind::WouldBlock, e));
    }
    Err(e)
}

/// The SID of the user `process` (a process handle) runs as.
fn user_sid(process: HANDLE) -> Option<Vec<u8>> {
    let mut token = std::ptr::null_mut();
    // SAFETY: `token` receives a handle we then own.
    if unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) } == 0 {
        return None;
    }
    let token = Handle(token);
    let mut buf = vec![0u8; 256];
    loop {
        let mut len = 0u32;
        // SAFETY: writes at most `buf.len()` bytes; `len` says how many it needs.
        let ok = unsafe {
            GetTokenInformation(
                token.0,
                TokenUser,
                buf.as_mut_ptr().cast(),
                buf.len() as u32,
                &mut len,
            )
        };
        if ok != 0 {
            return Some(buf);
        }
        if len as usize <= buf.len() {
            return None;
        }
        buf.resize(len as usize, 0);
    }
}

/// The SID inside a `TOKEN_USER` buffer [`user_sid`] filled.
fn sid_of(buf: &[u8]) -> *mut core::ffi::c_void {
    // SAFETY: `buf` holds a TOKEN_USER (read unaligned) whose SID points into `buf`.
    unsafe { std::ptr::read_unaligned(buf.as_ptr().cast::<TOKEN_USER>()) }
        .User
        .Sid
}

/// The last subauthority of a SID (the user's RID).
fn rid(buf: &[u8]) -> Option<Uid> {
    let sid = sid_of(buf);
    // SAFETY: a valid SID from GetTokenInformation; both calls read inside it.
    unsafe {
        let n = *GetSidSubAuthorityCount(sid);
        (n > 0).then(|| *GetSidSubAuthority(sid, u32::from(n) - 1))
    }
}

fn own_sid() -> Option<&'static [u8]> {
    static SID: OnceLock<Option<Vec<u8>>> = OnceLock::new();
    // SAFETY: the pseudo-handle of this process needs no closing.
    SID.get_or_init(|| user_sid(unsafe { GetCurrentProcess() }))
        .as_deref()
}

/// This process's user's SID.
pub fn own_sid_ptr() -> Option<windows_sys::Win32::Security::PSID> {
    own_sid().map(sid_of)
}

/// This process's user's SID as text (`S-1-5-21-...`).
pub fn own_sid_text() -> Option<String> {
    // SAFETY: this process's SID, in its buffer.
    unsafe { sid_text(sid_of(own_sid()?)) }
}

/// This process's user, in words for messages: `DOMAIN\name`.
pub fn user_text() -> String {
    // SAFETY: this process's SID, which lives as long as the process.
    own_sid_ptr().map_or_else(
        || "this user".into(),
        |s| unsafe { super::acl::sid_name(s) },
    )
}

/// The user process `pid` runs as, the same SID as this one's.
pub fn same_user(pid: Pid) -> bool {
    let Ok(p) = open(pid, PROCESS_QUERY_LIMITED_INFORMATION) else {
        return false;
    };
    match (user_sid(p.0), own_sid()) {
        // SAFETY: two valid SIDs inside their buffers.
        (Some(theirs), Some(ours)) => unsafe { EqualSid(sid_of(&theirs), sid_of(ours)) != 0 },
        _ => false,
    }
}

/// `sid` as text (`S-1-5-21-...`).
///
/// # Safety
/// `sid` points at a valid SID.
pub unsafe fn sid_text(sid: windows_sys::Win32::Security::PSID) -> Option<String> {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
    let mut text: *mut u16 = std::ptr::null_mut();
    // SAFETY: a valid SID; the call allocates `text`, freed below.
    if unsafe { ConvertSidToStringSidW(sid, &mut text) } == 0 {
        return None;
    }
    let mut n = 0;
    // SAFETY: a NUL-terminated string the call wrote.
    while unsafe { *text.add(n) } != 0 {
        n += 1;
    }
    // SAFETY: `n` units read above; then the buffer is freed once.
    let s = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(text, n) });
    unsafe { LocalFree(text.cast()) };
    Some(s)
}

/// This process's user, as the RID of its SID.
pub fn euid() -> Uid {
    own_sid().and_then(rid).unwrap_or(0)
}

/// The user process `pid` runs as: [`euid`] when it is this user's SID, else the RID of its own
/// (`Uid::MAX` should that RID equal ours: another domain's user). `None` if it can't be read.
fn uid_of(pid: Pid) -> Option<Uid> {
    let p = open(pid, PROCESS_QUERY_LIMITED_INFORMATION).ok()?;
    let theirs = user_sid(p.0)?;
    let ours = own_sid()?;
    // SAFETY: two valid SIDs inside their buffers.
    if unsafe { EqualSid(sid_of(&theirs), sid_of(ours)) } != 0 {
        return Some(euid());
    }
    let r = rid(&theirs)?;
    Some(if r == euid() { Uid::MAX } else { r })
}

/// A handle to process `pid` with `access`.
pub fn open(pid: Pid, access: u32) -> io::Result<Handle> {
    if pid <= 0 {
        return Err(io::Error::from(io::ErrorKind::NotFound));
    }
    // SAFETY: returns a new handle or null.
    Handle::check(unsafe { OpenProcess(access, 0, pid as u32) })
}

/// The parent of process `h` (`NtQueryInformationProcess`). The number may since name another
/// process: compare start times.
fn parent_of(h: HANDLE) -> Option<Pid> {
    use windows_sys::Wdk::System::Threading::{NtQueryInformationProcess, ProcessBasicInformation};
    use windows_sys::Win32::System::Threading::PROCESS_BASIC_INFORMATION;
    // SAFETY: an all-zero struct is valid; the call writes at most its size.
    let mut info: PROCESS_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
    let mut len = 0u32;
    let status = unsafe {
        NtQueryInformationProcess(
            h,
            ProcessBasicInformation,
            (&mut info as *mut PROCESS_BASIC_INFORMATION).cast(),
            std::mem::size_of::<PROCESS_BASIC_INFORMATION>() as u32,
            &mut len,
        )
    };
    (status >= 0).then_some(info.InheritedFromUniqueProcessId as Pid)
}

/// This process's parent.
pub fn parent_pid() -> Pid {
    // SAFETY: the pseudo-handle of this process needs no closing.
    parent_of(unsafe { GetCurrentProcess() }).unwrap_or(0)
}

/// Whether `e` is what the OS answers for a file another program has open or mapped.
pub fn held_open(e: &io::Error) -> bool {
    use windows_sys::Win32::Foundation::ERROR_SHARING_VIOLATION;
    [ERROR_ACCESS_DENIED, ERROR_SHARING_VIOLATION]
        .iter()
        .any(|c| e.raw_os_error() == Some(*c as i32))
}

/// Whether the parent of process `child` still runs. Windows leaves a child naming a parent
/// that has exited, and by then the pid may be another process's: one that started after
/// `child` is not its parent.
pub fn parent_runs(child: Pid) -> bool {
    let Some((parent, started)) = parent_and_start(child) else {
        return false;
    };
    alive(parent) && parent_and_start(parent).is_none_or(|(_, at)| at <= started)
}

/// Whether process `pid` runs (one this user can't open counts).
pub fn alive(pid: Pid) -> bool {
    match open(pid, PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE) {
        // SAFETY: a zero-timeout wait on a handle we own.
        Ok(h) => (unsafe { WaitForSingleObject(h.0, 0) }) == WAIT_TIMEOUT,
        Err(e) => e.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32),
    }
}

/// The name of the event that asks process `pid` to end ([`terminate`]): a daemon waits on
/// it ([`termination_event`]).
fn term_event_name(pid: Pid) -> Vec<u16> {
    wide(&format!("Local\\mmrc-terminate-{pid}"))
}

/// The event [`terminate`] sets for this process: waited on as Unix waits for `SIGTERM`.
pub fn termination_event() -> io::Result<Handle> {
    use windows_sys::Win32::System::Threading::CreateEventW;
    let name = term_event_name(super::pid());
    // SAFETY: a NUL-terminated name; returns a new handle or null.
    Handle::check(unsafe { CreateEventW(std::ptr::null(), 1, 0, name.as_ptr()) })
}

static EXIT: OnceLock<Option<Handle>> = OnceLock::new();

/// This process's [`termination_event`], also set by Ctrl-C, Ctrl-Break and the console
/// closing (a console control handler): what a daemon waits on where Unix waits for `SIGTERM`
/// and `SIGINT`. `None` if the event can't be made.
pub fn exit_event() -> Option<&'static Handle> {
    use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;
    unsafe extern "system" fn on_console(_kind: u32) -> windows_sys::core::BOOL {
        match EXIT.get() {
            Some(Some(ev)) => {
                // SAFETY: an event handle that lives for the process.
                unsafe { windows_sys::Win32::System::Threading::SetEvent(ev.0) };
                1
            }
            _ => 0,
        }
    }
    EXIT.get_or_init(|| {
        let ev = termination_event().ok()?;
        // SAFETY: registers a handler that only reads a static.
        unsafe { SetConsoleCtrlHandler(Some(on_console), 1) };
        Some(ev)
    })
    .as_ref()
}

/// While it lives, Ctrl-C and Ctrl-Break leave this process running (the console sends them
/// to every process on it, so a child it waits for gets them as well).
pub struct CtrlAbsorb(());

unsafe extern "system" fn absorb(kind: u32) -> windows_sys::core::BOOL {
    use windows_sys::Win32::System::Console::{CTRL_BREAK_EVENT, CTRL_C_EVENT};
    (kind == CTRL_C_EVENT || kind == CTRL_BREAK_EVENT).into()
}

/// A [`CtrlAbsorb`] in effect from now on.
pub fn absorb_ctrl() -> CtrlAbsorb {
    use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;
    // SAFETY: registers a handler that touches nothing.
    unsafe { SetConsoleCtrlHandler(Some(absorb), 1) };
    CtrlAbsorb(())
}

impl Drop for CtrlAbsorb {
    fn drop(&mut self) {
        use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;
        // SAFETY: removes the handler `absorb_ctrl` added.
        unsafe { SetConsoleCtrlHandler(Some(absorb), 0) };
    }
}

/// Wait for process `pid` to exit; its exit code, `None` if it can't be waited for.
pub fn wait_pid(pid: Pid) -> Option<i32> {
    use windows_sys::Win32::System::Threading::{GetExitCodeProcess, INFINITE};
    let h = open(pid, PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION).ok()?;
    let mut code = 0u32;
    // SAFETY: a handle we own with the rights to wait and query.
    unsafe {
        WaitForSingleObject(h.0, INFINITE);
        (GetExitCodeProcess(h.0, &mut code) != 0).then_some(code as i32)
    }
}

/// The event `Local\mmrc-<what>-<pid>` for this process, reset as a wait on it returns: what
/// a daemon waits on where Unix waits for a signal other than `SIGTERM`. Tests only.
#[cfg(feature = "test-hooks")]
pub fn own_event(what: &str) -> io::Result<Handle> {
    use windows_sys::Win32::System::Threading::CreateEventW;
    let name = wide(&format!("Local\\mmrc-{what}-{}", super::pid()));
    // SAFETY: a NUL-terminated name; returns a new handle or null.
    Handle::check(unsafe { CreateEventW(std::ptr::null(), 0, 0, name.as_ptr()) })
}

/// Set process `pid`'s event `what` ([`own_event`]); false if it has none. Tests only.
#[cfg(feature = "test-hooks")]
pub fn set_event_of(pid: Pid, what: &str) -> bool {
    use windows_sys::Win32::System::Threading::{EVENT_MODIFY_STATE, OpenEventW, SetEvent};
    let name = wide(&format!("Local\\mmrc-{what}-{pid}"));
    // SAFETY: a NUL-terminated name; returns a new handle or null.
    let Ok(ev) = Handle::check(unsafe { OpenEventW(EVENT_MODIFY_STATE, 0, name.as_ptr()) }) else {
        return false;
    };
    // SAFETY: an event handle we own.
    unsafe { SetEvent(ev.0) != 0 }
}

/// Wait for an event ([`termination_event`], [`own_event`]) to be set.
pub fn wait_event(h: &Handle) {
    use windows_sys::Win32::System::Threading::INFINITE;
    // SAFETY: a wait on a handle the caller keeps open.
    unsafe { WaitForSingleObject(h.0, INFINITE) };
}

/// Reset an event [`wait_event`] saw set.
pub fn reset_event(h: &Handle) {
    // SAFETY: an event handle the caller keeps open.
    unsafe { windows_sys::Win32::System::Threading::ResetEvent(h.0) };
}

/// Ask `pid` to end: set its termination event when it has one (an mmrc daemon drains, as on
/// `SIGTERM`), else end it at once.
pub fn terminate(pid: Pid) -> io::Result<()> {
    use windows_sys::Win32::System::Threading::{EVENT_MODIFY_STATE, OpenEventW, SetEvent};
    let name = term_event_name(pid);
    // SAFETY: a NUL-terminated name; returns a new handle or null.
    if let Ok(ev) = Handle::check(unsafe { OpenEventW(EVENT_MODIFY_STATE, 0, name.as_ptr()) }) {
        // SAFETY: an event handle we own.
        if unsafe { SetEvent(ev.0) } != 0 {
            return Ok(());
        }
    }
    kill(pid)
}

/// End `pid` at once (`TerminateProcess`).
pub fn kill(pid: Pid) -> io::Result<()> {
    let h = open(pid, PROCESS_TERMINATE)?;
    // SAFETY: a handle we own with the right to terminate.
    if unsafe { TerminateProcess(h.0, 1) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// `s`'s peer process (`SIO_AF_UNIX_GETPEERPID`) and its user.
pub(crate) fn peer_of(s: &super::net::UnixStream) -> Option<(Pid, Uid)> {
    use windows_sys::Win32::Networking::WinSock::{SIO_AF_UNIX_GETPEERPID, WSAIoctl};
    let mut pid = 0u32;
    let mut got = 0u32;
    // SAFETY: the output buffer is `pid`, 4 bytes; no overlapped I/O.
    let rc = unsafe {
        WSAIoctl(
            s.as_raw_socket() as usize,
            SIO_AF_UNIX_GETPEERPID,
            std::ptr::null(),
            0,
            (&mut pid as *mut u32).cast(),
            4,
            &mut got,
            std::ptr::null_mut(),
            None,
        )
    };
    if rc != 0 || pid == 0 {
        return None;
    }
    let pid = pid as Pid;
    Some((pid, uid_of(pid)?))
}

/// 100 ns units of a FILETIME.
fn ticks(t: FILETIME) -> u64 {
    (u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime)
}

/// FILETIME ticks at the Unix epoch.
const EPOCH_TICKS: u64 = 116_444_736_000_000_000;

/// (creation time in µs since the Unix epoch, user + kernel CPU time in ns, exited) of process
/// `h`.
fn times(h: HANDLE) -> Option<(u64, u64, bool)> {
    let z = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let (mut c, mut e, mut k, mut u) = (z, z, z, z);
    // SAFETY: four FILETIMEs written by the call.
    if unsafe { GetProcessTimes(h, &mut c, &mut e, &mut k, &mut u) } == 0 {
        return None;
    }
    let start = ticks(c).saturating_sub(EPOCH_TICKS) / 10;
    Some((
        start,
        (ticks(k) + ticks(u)).saturating_mul(100),
        ticks(e) != 0,
    ))
}

/// `pid`'s parent and start time (µs since the epoch), `None` if it is gone.
pub fn parent_and_start(pid: Pid) -> Option<(Pid, u64)> {
    let h = open(pid, PROCESS_QUERY_LIMITED_INFORMATION).ok()?;
    let (start, _, exited) = times(h.0)?;
    if exited {
        return None;
    }
    Some((parent_of(h.0)?, start))
}

/// Whether `pid` is stopped (each of its threads suspended, as `NtSuspendProcess` or a
/// debugger leaves them), and its CPU time in ns. `None` if gone.
pub fn state_and_cpu(pid: Pid) -> Option<(bool, u64)> {
    let h = open(pid, PROCESS_QUERY_LIMITED_INFORMATION).ok()?;
    let (_, cpu, exited) = times(h.0)?;
    (!exited).then(|| (suspended(pid), cpu))
}

#[link(name = "ntdll", kind = "raw-dylib")]
unsafe extern "system" {
    /// A new handle in `next` to the thread of `process` after `thread` (null: its first).
    fn NtGetNextThread(
        process: HANDLE,
        thread: HANDLE,
        access: u32,
        attributes: u32,
        flags: u32,
        next: *mut HANDLE,
    ) -> i32;
}

/// Whether process `pid` has threads and every one is suspended (false if they can't be
/// read).
fn suspended(pid: Pid) -> bool {
    use windows_sys::Wdk::System::Threading::{NtQueryInformationThread, ThreadSuspendCount};
    use windows_sys::Win32::Foundation::STATUS_NO_MORE_ENTRIES;
    use windows_sys::Win32::System::Threading::{
        PROCESS_QUERY_INFORMATION, THREAD_QUERY_LIMITED_INFORMATION,
    };
    let Ok(h) = open(pid, PROCESS_QUERY_INFORMATION) else {
        return false;
    };
    let mut last: Option<Handle> = None;
    loop {
        let from = last.as_ref().map_or(std::ptr::null_mut(), |t| t.0);
        let mut next: HANDLE = std::ptr::null_mut();
        // SAFETY: handles we own; `next` outlives the call.
        let rc = unsafe {
            NtGetNextThread(h.0, from, THREAD_QUERY_LIMITED_INFORMATION, 0, 0, &mut next)
        };
        if rc != 0 {
            return rc == STATUS_NO_MORE_ENTRIES && last.is_some();
        }
        let thread = Handle(next);
        let mut count = 0u32;
        // SAFETY: writes the 4 bytes of `count`.
        let rc = unsafe {
            NtQueryInformationThread(
                thread.0,
                ThreadSuspendCount,
                (&mut count as *mut u32).cast(),
                4,
                std::ptr::null_mut(),
            )
        };
        if rc != 0 || count == 0 {
            return false;
        }
        last = Some(thread);
    }
}

/// `pid`'s working set in bytes, or what it committed if that is more (some of it may be in the
/// page file).
pub fn rss(pid: Pid) -> Option<u64> {
    use windows_sys::Win32::System::ProcessStatus::{
        K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
    };
    let h = open(pid, PROCESS_QUERY_LIMITED_INFORMATION).ok()?;
    // SAFETY: an all-zero struct is valid; the call writes at most `cb` bytes.
    let mut c: PROCESS_MEMORY_COUNTERS = unsafe { std::mem::zeroed() };
    let cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
    (unsafe { K32GetProcessMemoryInfo(h.0, &mut c, cb) } != 0)
        .then_some(c.WorkingSetSize.max(c.PagefileUsage) as u64)
}

/// Every process now: (pid, parent pid).
pub fn processes() -> Vec<(Pid, Pid)> {
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
        TH32CS_SNAPPROCESS,
    };
    // SAFETY: returns a new snapshot handle or INVALID_HANDLE_VALUE.
    let Ok(snap) = Handle::check(unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }) else {
        return Vec::new();
    };
    let mut e = PROCESSENTRY32W {
        dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    let mut out = Vec::new();
    // SAFETY: `e` has its size set; each call fills it.
    let mut ok = unsafe { Process32FirstW(snap.0, &mut e) } != 0;
    while ok {
        out.push((e.th32ProcessID as Pid, e.th32ParentProcessID as Pid));
        // SAFETY: as above.
        ok = unsafe { Process32NextW(snap.0, &mut e) } != 0;
    }
    out
}

/// `pid`'s children now: processes naming it as parent that started after it (a parent's
/// number may be reused).
pub fn children(pid: Pid) -> Vec<Pid> {
    let Some((_, born)) = parent_and_start(pid) else {
        return Vec::new();
    };
    processes()
        .into_iter()
        .filter(|&(c, p)| p == pid && c != pid)
        .filter(|&(c, _)| parent_and_start(c).is_some_and(|(_, s)| s >= born))
        .map(|(c, _)| c)
        .collect()
}

/// A file's (volume serial number, file index), opened without access so any file can be
/// asked, a directory too.
pub fn file_id(path: &Path) -> io::Result<(u64, u64)> {
    let (vol, idx, _) = file_info(path)?;
    Ok((vol, idx))
}

/// [`file_id`] and the file's number of hard links.
pub fn file_info(path: &Path) -> io::Result<(u64, u64, u32)> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_BACKUP_SEMANTICS;
    let f = std::fs::OpenOptions::new()
        .access_mode(0)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)?;
    handle_info(&f)
}

/// [`file_info`] of an open file.
pub fn handle_info(f: &File) -> io::Result<(u64, u64, u32)> {
    // SAFETY: an all-zero struct is valid; the call fills it.
    let mut i: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: `f`'s handle is open while `f` lives.
    if unsafe { GetFileInformationByHandle(f.as_raw_handle() as HANDLE, &mut i) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let idx = (u64::from(i.nFileIndexHigh) << 32) | u64::from(i.nFileIndexLow);
    Ok((u64::from(i.dwVolumeSerialNumber), idx, i.nNumberOfLinks))
}

/// [`super::fs::Stat`] of `path`, opened without access (any file can be asked, a dir too),
/// a symlink followed if `follow`.
pub fn path_stat(path: &Path, follow: bool) -> io::Result<super::fs::Stat> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    };
    let flags = if follow {
        FILE_FLAG_BACKUP_SEMANTICS
    } else {
        FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT
    };
    let f = std::fs::OpenOptions::new()
        .access_mode(0)
        .custom_flags(flags)
        .open(path)?;
    handle_stat(&f)
}

/// [`super::fs::Stat`] of an open file: its volume serial number, file index and links
/// (`GetFileInformationByHandle`), and its change time (`FILE_BASIC_INFO`).
pub fn handle_stat(f: &File) -> io::Result<super::fs::Stat> {
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_BASIC_INFO, FileBasicInfo, GetFileInformationByHandleEx,
    };
    let (dev, ino, nlink) = handle_info(f)?;
    // SAFETY: an all-zero struct is valid; the call fills at most its size.
    let mut b: FILE_BASIC_INFO = unsafe { std::mem::zeroed() };
    // SAFETY: `f`'s handle is open while `f` lives.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            f.as_raw_handle() as HANDLE,
            FileBasicInfo,
            (&mut b as *mut FILE_BASIC_INFO).cast(),
            std::mem::size_of::<FILE_BASIC_INFO>() as u32,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    let ctime_ns = (i128::from(b.ChangeTime) - i128::from(EPOCH_TICKS)) * 100;
    Ok(super::fs::Stat {
        dev,
        ino,
        nlink: u64::from(nlink),
        ctime_ns,
    })
}

/// Mark `f`'s handle inheritable by the processes this one starts; its handle value.
pub fn inheritable(f: &File) -> io::Result<u64> {
    use windows_sys::Win32::Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation};
    let h = f.as_raw_handle() as HANDLE;
    // SAFETY: `f`'s handle is open while `f` lives.
    if unsafe { SetHandleInformation(h, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(h as usize as u64)
}

/// A copy of this process's handle value `n` as a file, inheritable as the original;
/// `None` if `n` is no open handle.
pub fn dup_raw(n: u64) -> Option<File> {
    use std::os::windows::io::{FromRawHandle, RawHandle};
    use windows_sys::Win32::Foundation::{DUPLICATE_SAME_ACCESS, DuplicateHandle};
    let mut copy: HANDLE = std::ptr::null_mut();
    // SAFETY: duplicating a handle value of this process; an invalid one fails.
    let ok = unsafe {
        DuplicateHandle(
            GetCurrentProcess(),
            n as usize as HANDLE,
            GetCurrentProcess(),
            &mut copy,
            0,
            1,
            DUPLICATE_SAME_ACCESS,
        )
    };
    // SAFETY: `copy` is a fresh handle we own.
    (ok != 0).then(|| unsafe { File::from_raw_handle(copy as RawHandle) })
}

/// `s` as a NUL-terminated UTF-16 string.
pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// `p` as a NUL-terminated UTF-16 string.
pub fn wide_path(p: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    p.as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

/// Nothing to set: Windows' own heap gives memory back.
pub fn few_heaps() {}

/// See [`few_heaps`].
pub fn trim_memory() {}

/// Run this thread at background priority (lower CPU and I/O priority).
pub fn background_thread() {
    use windows_sys::Win32::System::Threading::{
        GetCurrentThread, SetThreadPriority, THREAD_MODE_BACKGROUND_BEGIN,
    };
    // SAFETY: the pseudo-handle of this thread needs no closing.
    unsafe { SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_BEGIN) };
}

/// Run this thread at low priority: behind the compiles, yet with its I/O at the usual
/// priority, so a machine that is always busy doesn't starve it.
pub fn low_priority_thread() {
    use windows_sys::Win32::System::Threading::{
        GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
    };
    // SAFETY: the pseudo-handle of this thread needs no closing.
    unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL) };
}

/// Lower process `pid`'s priority class to below normal (`nice` on Unix, whose value has no
/// counterpart here).
pub fn lower_priority(pid: Pid, _nice: i32) {
    use windows_sys::Win32::System::Threading::{
        BELOW_NORMAL_PRIORITY_CLASS, PROCESS_SET_INFORMATION, SetPriorityClass,
    };
    if let Ok(h) = open(pid, PROCESS_SET_INFORMATION) {
        // SAFETY: a handle we own with the right to set the class.
        unsafe { SetPriorityClass(h.0, BELOW_NORMAL_PRIORITY_CLASS) };
    }
}

/// This process's user ([`euid`]: Windows has no real and effective users).
pub fn uid() -> Uid {
    euid()
}

/// Set `HOME` to the user's profile dir (`USERPROFILE`) when it is unset, so every path under
/// the home dir resolves as on Unix. Must run before any thread exists.
pub fn init() {
    if std::env::var_os("HOME").is_some_and(|h| !h.is_empty()) {
        return;
    }
    if let Some(p) = std::env::var_os("USERPROFILE").filter(|p| !p.is_empty()) {
        // SAFETY: called first in `main`, before this process starts any thread.
        unsafe { std::env::set_var("HOME", p) };
    }
}

/// Let go of this process's console if no other process shares it: a console of its own is a
/// window Task Scheduler opened for it.
pub fn detach_console() {
    use windows_sys::Win32::System::Console::{FreeConsole, GetConsoleProcessList};
    let mut ids = [0u32; 2];
    // SAFETY: writes at most 2 ids into `ids`.
    if unsafe { GetConsoleProcessList(ids.as_mut_ptr(), 2) } == 1 {
        // SAFETY: no handle of ours is used after it.
        unsafe { FreeConsole() };
    }
}

/// The peak working set of `child` (exited or not) in bytes, or the most it committed if that is
/// more.
pub fn peak_rss(child: &std::process::Child) -> Option<u64> {
    use windows_sys::Win32::System::ProcessStatus::{
        K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
    };
    // SAFETY: an all-zero struct is valid; the call writes at most `cb` bytes.
    let mut c: PROCESS_MEMORY_COUNTERS = unsafe { std::mem::zeroed() };
    let cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
    let h = child.as_raw_handle() as HANDLE;
    // SAFETY: the child's own handle, open while `child` lives.
    (unsafe { K32GetProcessMemoryInfo(h, &mut c, cb) } != 0)
        .then_some(c.PeakWorkingSetSize.max(c.PeakPagefileUsage) as u64)
}

/// Each logical processor's CPU time since boot, in 100 ns units: (busy, total). Idle time is
/// part of kernel time, and not busy.
pub fn core_times() -> Option<Vec<(u64, u64)>> {
    use windows_sys::Wdk::System::SystemInformation::{
        NtQuerySystemInformation, SystemProcessorPerformanceInformation,
    };
    use windows_sys::Win32::System::WindowsProgramming::SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION;
    type Info = SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION;
    let mut n = std::thread::available_parallelism()
        .map_or(64, |n| n.get())
        .max(1)
        * 2;
    loop {
        // SAFETY: an all-zero struct is valid.
        let mut v: Vec<Info> = vec![unsafe { std::mem::zeroed() }; n];
        let len = u32::try_from(n * std::mem::size_of::<Info>()).ok()?;
        let mut got = 0u32;
        // SAFETY: `v` holds `len` bytes of processor records for the call to fill.
        let r = unsafe {
            NtQuerySystemInformation(
                SystemProcessorPerformanceInformation,
                v.as_mut_ptr().cast(),
                len,
                &mut got,
            )
        };
        // STATUS_INFO_LENGTH_MISMATCH: room for more processors.
        if r as u32 == 0xC000_0004 && n < 4096 {
            n *= 2;
            continue;
        }
        if r < 0 {
            return None;
        }
        v.truncate(got as usize / std::mem::size_of::<Info>());
        return Some(
            v.iter()
                .map(|p| {
                    let (idle, kernel, user) =
                        (p.IdleTime as u64, p.KernelTime as u64, p.UserTime as u64);
                    let total = kernel + user;
                    (total.saturating_sub(idle), total)
                })
                .collect(),
        );
    }
}

/// Physical memory and the commit limit (RAM plus page files), in bytes.
pub struct MemoryStatus {
    pub total: u64,
    pub available: u64,
    pub commit_limit: u64,
    pub commit_available: u64,
}

/// This machine's memory now (`GlobalMemoryStatusEx`).
pub fn memory_status() -> io::Result<MemoryStatus> {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    // SAFETY: an all-zero struct is valid; dwLength is set before the call, which fills it.
    let mut m: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    m.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
    // SAFETY: `m` is a MEMORYSTATUSEX with its length set.
    if unsafe { GlobalMemoryStatusEx(&mut m) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(MemoryStatus {
        total: m.ullTotalPhys,
        available: m.ullAvailPhys,
        commit_limit: m.ullTotalPageFile,
        commit_available: m.ullAvailPageFile,
    })
}

/// The signals [`signal`] tells apart, numbered as on Unix.
pub const SIGTERM: i32 = 15;
pub const SIGKILL: i32 = 9;

/// [`SIGKILL`]: end `pid` at once; any other: [`terminate`]. Windows has no process groups.
pub fn signal(pid: Pid, sig: i32, _group: bool) {
    let _ = if sig == SIGKILL {
        kill(pid)
    } else {
        terminate(pid)
    };
}

/// This process's process group: none on Windows (0, no pid).
pub fn own_group() -> Pid {
    0
}

/// Whether `pid` leads a process group of its own: never on Windows.
pub fn leads_group(_pid: Pid) -> bool {
    false
}

/// From now on what this process writes to its stdout goes to its stderr (the pipe that was
/// its stdout is let go).
pub fn stdout_to_stderr() {
    use windows_sys::Win32::System::Console::{
        GetStdHandle, STD_ERROR_HANDLE, STD_OUTPUT_HANDLE, SetStdHandle,
    };
    // SAFETY: the process's standard handles. The old stdout is closed once, when nothing
    // names it any more: std asks for the handle at each write.
    unsafe {
        let (out, err) = (
            GetStdHandle(STD_OUTPUT_HANDLE),
            GetStdHandle(STD_ERROR_HANDLE),
        );
        if SetStdHandle(STD_OUTPUT_HANDLE, err) != 0 && out != err {
            drop(Handle::check(out));
        }
    }
}

/// Run `f` with the console on stdin not echoing what is typed (as is if it isn't one). Ctrl-C
/// meanwhile gives the echo back before it ends this process: the console outlives it.
pub fn without_echo<R>(f: impl FnOnce() -> R) -> R {
    use std::sync::atomic::{AtomicU32, Ordering::SeqCst};
    use windows_sys::Win32::System::Console::{
        ENABLE_ECHO_INPUT, GetConsoleMode, GetStdHandle, STD_INPUT_HANDLE, SetConsoleCtrlHandler,
        SetConsoleMode,
    };
    /// The console's mode before.
    static ECHOING: AtomicU32 = AtomicU32::new(0);
    unsafe extern "system" fn echo_again(_kind: u32) -> windows_sys::core::BOOL {
        // SAFETY: the process's standard input handle, and the mode its console had.
        unsafe { SetConsoleMode(GetStdHandle(STD_INPUT_HANDLE), ECHOING.load(SeqCst)) };
        // Not handled: the next handler, the system's, ends the process.
        0
    }
    // SAFETY: the process's standard input handle, not owned here.
    let h = unsafe { GetStdHandle(STD_INPUT_HANDLE) };
    let mut mode = 0;
    // SAFETY: a console handle (else the call fails) and a mode to fill.
    let saved = (unsafe { GetConsoleMode(h, &mut mode) } != 0).then_some(mode);
    if let Some(m) = saved {
        ECHOING.store(m, SeqCst);
        // SAFETY: as above; the handler reads a static alone.
        unsafe {
            SetConsoleCtrlHandler(Some(echo_again), 1);
            SetConsoleMode(h, m & !ENABLE_ECHO_INPUT);
        }
    }
    let r = f();
    if let Some(m) = saved {
        // SAFETY: as above; the console gets back what it had, and the handler is let go.
        unsafe {
            SetConsoleMode(h, m);
            SetConsoleCtrlHandler(Some(echo_again), 0);
        }
    }
    r
}

/// A moment in local time: the calendar fields and the offset from UTC in seconds.
pub struct LocalTime {
    pub year: i32,
    pub month: u32,
    pub day: u32,
    pub hour: u32,
    pub minute: u32,
    pub second: u32,
    pub offset: i64,
}

/// `unix_secs` in local time, by the time zone's rules for that date.
pub fn local_time(unix_secs: i64) -> Option<LocalTime> {
    use windows_sys::Win32::Foundation::SYSTEMTIME;
    use windows_sys::Win32::System::Time::{
        FileTimeToSystemTime, SystemTimeToFileTime, SystemTimeToTzSpecificLocalTime,
    };
    /// 100 ns ticks from 1601-01-01 to 1970-01-01.
    const EPOCH: i64 = 116_444_736_000_000_000;
    let ticks = unix_secs.checked_mul(10_000_000)?.checked_add(EPOCH)?;
    let ft = FILETIME {
        dwLowDateTime: ticks as u32,
        dwHighDateTime: (ticks >> 32) as u32,
    };
    // SAFETY: all-zero structs are valid; each call fills its output.
    let (mut utc, mut local): (SYSTEMTIME, SYSTEMTIME) = unsafe { std::mem::zeroed() };
    let mut back: FILETIME = unsafe { std::mem::zeroed() };
    // SAFETY: valid in and out pointers for each call.
    unsafe {
        if FileTimeToSystemTime(&ft, &mut utc) == 0
            || SystemTimeToTzSpecificLocalTime(std::ptr::null(), &utc, &mut local) == 0
            || SystemTimeToFileTime(&local, &mut back) == 0
        {
            return None;
        }
    }
    let local_ticks = (i64::from(back.dwHighDateTime) << 32) | i64::from(back.dwLowDateTime);
    Some(LocalTime {
        year: i32::from(local.wYear),
        month: u32::from(local.wMonth),
        day: u32::from(local.wDay),
        hour: u32::from(local.wHour),
        minute: u32::from(local.wMinute),
        second: u32::from(local.wSecond),
        offset: (local_ticks - ticks) / 10_000_000,
    })
}

/// What tells this boot of the system from another: the number of its boot, which the loader
/// raises at each start, whatever the clock says, after this installation's `MachineGuid` (another
/// machine's boots have the same numbers). A resumed hibernation, as a start after a "shut
/// down" with fast startup is, goes on with the boot it left, its unwritten data included.
/// `None` where the system doesn't tell (before Windows 10).
pub fn boot_id() -> Option<String> {
    /// `KUSER_SHARED_DATA.BootId`, where every process has that page mapped.
    const BOOT_ID: usize = 0x7FFE_0000 + 0x2C4;
    // SAFETY: the system maps the page at this address, read-only, in every process for good.
    let boot = unsafe { std::ptr::read_volatile(BOOT_ID as *const u32) };
    let machine = machine_id().unwrap_or_default();
    (boot != 0).then(|| format!("{machine}-{boot}"))
}

/// What tells this installation of Windows from others: its `MachineGuid`.
pub fn machine_id() -> Option<String> {
    let id = super::winreg::get(
        super::winreg::Hive::Machine,
        r"SOFTWARE\Microsoft\Cryptography",
        "MachineGuid",
    );
    let (id, _) = id.ok().flatten()?;
    let id: String = id.split_whitespace().collect();
    (!id.is_empty()).then_some(id)
}

/// Whether this process runs in a container: never told here.
pub fn in_container() -> bool {
    false
}

/// The major version of this macOS: 0 here.
pub fn os_major() -> u32 {
    0
}

/// This machine's host name (its DNS host name); empty if it has none.
pub fn hostname() -> String {
    use windows_sys::Win32::System::SystemInformation::{
        ComputerNameDnsHostname, GetComputerNameExW,
    };
    let mut buf = [0u16; 256];
    let mut len = buf.len() as u32;
    // SAFETY: `buf` holds `len` units; the call writes at most that.
    if unsafe { GetComputerNameExW(ComputerNameDnsHostname, buf.as_mut_ptr(), &mut len) } == 0 {
        return String::new();
    }
    String::from_utf16_lossy(&buf[..len as usize])
}

/// The user's profile dir (`USERPROFILE`), Windows' home.
pub fn passwd_home() -> Option<std::path::PathBuf> {
    std::env::var_os("USERPROFILE")
        .filter(|p| !p.is_empty())
        .map(Into::into)
}

/// The user's login shell: Windows has none of the POSIX kind.
pub fn passwd_shell() -> Option<std::path::PathBuf> {
    None
}

/// A pipe end as [`wait_readable`] takes it.
pub type RawPipe = std::os::windows::io::RawHandle;

/// `p` as a [`RawPipe`].
pub fn raw_pipe(p: &impl AsRawHandle) -> RawPipe {
    p.as_raw_handle()
}

/// Wait until one of `pipes` (`None`: not watched) has data or is closed: which ones. Pipes
/// can't be waited on, so their byte counts are looked at every 5 ms.
pub fn wait_readable(pipes: &[Option<RawPipe>]) -> io::Result<Vec<bool>> {
    use windows_sys::Win32::System::Pipes::PeekNamedPipe;
    loop {
        let ready: Vec<bool> = pipes
            .iter()
            .map(|p| {
                p.is_some_and(|h| {
                    let mut avail = 0u32;
                    // SAFETY: a pipe handle the caller keeps open; only its byte count is read.
                    let ok = unsafe {
                        PeekNamedPipe(
                            h as HANDLE,
                            std::ptr::null_mut(),
                            0,
                            std::ptr::null_mut(),
                            &mut avail,
                            std::ptr::null_mut(),
                        )
                    };
                    ok == 0 || avail > 0
                })
            })
            .collect();
        if ready.iter().any(|r| *r) {
            return Ok(ready);
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

/// The efficiency class of each logical CPU (`GetLogicalProcessorInformationEx`'s per-core
/// `EfficiencyClass`: higher is faster); empty if it can't be read.
pub fn efficiency_classes() -> Vec<u8> {
    use windows_sys::Win32::System::SystemInformation::{
        GetLogicalProcessorInformationEx, RelationProcessorCore,
        SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX,
    };
    let mut len = 0u32;
    // SAFETY: a null buffer of length 0 asks for the length needed.
    unsafe {
        GetLogicalProcessorInformationEx(RelationProcessorCore, std::ptr::null_mut(), &mut len)
    };
    if len == 0 {
        return Vec::new();
    }
    // u64 words: the entries are 8-byte aligned. Room for a whole struct past the end: a
    // short last entry is read through the struct's type.
    let room = len as usize + std::mem::size_of::<SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX>();
    let mut buf = vec![0u64; room.div_ceil(8)];
    // SAFETY: `buf` holds at least `len` bytes.
    let ok = unsafe {
        GetLogicalProcessorInformationEx(RelationProcessorCore, buf.as_mut_ptr().cast(), &mut len)
    };
    if ok == 0 {
        return Vec::new();
    }
    let base = buf.as_ptr().cast::<u8>();
    let mut classes = Vec::new();
    let mut off = 0usize;
    // Each entry is as long as its `Size`, which may be less than the struct's (its union is
    // sized for the largest kind of entry).
    while off + 8 <= len as usize {
        // SAFETY: the entry's header (its kind, then its size) is within the bytes written.
        let size = unsafe { base.add(off + 4).cast::<u32>().read() } as usize;
        if size == 0 || off + size > len as usize {
            break;
        }
        // SAFETY: an entry starts at `off`, and `buf` holds a whole struct past it.
        let e = unsafe {
            &*base
                .add(off)
                .cast::<SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX>()
        };
        if e.Relationship == RelationProcessorCore {
            // SAFETY: a processor-core entry holds a PROCESSOR_RELATIONSHIP.
            let p = unsafe { &e.Anonymous.Processor };
            let masks = p.GroupMask.as_ptr();
            let cpus: u32 = (0..usize::from(p.GroupCount))
                // SAFETY: `GroupCount` masks follow, within the entry's `Size`.
                .map(|i| unsafe { (*masks.add(i)).Mask }.count_ones())
                .sum();
            classes.extend(std::iter::repeat_n(p.EfficiencyClass, cpus as usize));
        }
        off += size;
    }
    classes
}

/// Whether Windows saves power now: battery saver (energy saver) is on, or the active power
/// plan is "Power saver".
pub fn power_saving() -> bool {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::System::Power::{
        GetSystemPowerStatus, PowerGetActiveScheme, SYSTEM_POWER_STATUS,
    };
    use windows_sys::Win32::System::SystemServices::GUID_MAX_POWER_SAVINGS;
    let mut st = SYSTEM_POWER_STATUS::default();
    // SAFETY: fills the struct given.
    if unsafe { GetSystemPowerStatus(&mut st) } != 0 && st.SystemStatusFlag == 1 {
        return true;
    }
    let mut g: *mut windows_sys::core::GUID = std::ptr::null_mut();
    // SAFETY: on success `g` points at a GUID the call allocated, freed below.
    if unsafe { PowerGetActiveScheme(std::ptr::null_mut(), &mut g) } != 0 || g.is_null() {
        return false;
    }
    // SAFETY: a GUID the call wrote.
    let saver = unsafe {
        let a = &*g;
        let b = &GUID_MAX_POWER_SAVINGS;
        (a.data1, a.data2, a.data3, a.data4) == (b.data1, b.data2, b.data3, b.data4)
    };
    // SAFETY: allocated by the call with LocalAlloc.
    unsafe { LocalFree(g.cast()) };
    saver
}

/// The other hosts (target triples) whose programs this machine runs, emulated, besides its own
/// `host`: Windows on arm64 runs x64 and x86 programs, Windows on x64 runs x86 ones.
pub fn runs_hosts(host: &str) -> Vec<String> {
    let mut v = Vec::new();
    if host.starts_with("aarch64-") && host.ends_with("-windows-msvc") {
        v.push("x86_64-pc-windows-msvc".to_string());
    }
    if !host.starts_with("i686-") && host.ends_with("-windows-msvc") {
        v.push("i686-pc-windows-msvc".to_string());
    }
    v
}

/// As on Linux, where qemu-user needs one; never here.
pub fn emulated_libs() -> Option<(&'static str, std::path::PathBuf)> {
    None
}

/// The MSVC linker rustc runs for an MSVC target by default, as it finds it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MsvcLink {
    /// `link.exe`.
    pub link: std::path::PathBuf,
    /// The MSVC tools' version (the `VC\Tools\MSVC\<version>` dir `link.exe` is in), empty
    /// when its path names none.
    pub tools_version: String,
    /// The host and target dirs `link.exe` is in (`Hostarm64/arm64`): which build of the tools
    /// it is, and for which target.
    pub tools_arch: String,
    /// The newest Windows SDK's version (whose import libraries it links against), empty
    /// without one.
    pub sdk_version: String,
}

/// The `link.exe` of the newest Visual Studio's MSVC tools for MSVC target `target`, as rustc
/// finds it (the developer prompt's when `VCINSTALLDIR` is set), with the tools' and the
/// Windows SDK's versions; `None` when no MSVC tools are installed. Memoized per target while
/// the `link.exe` found is there.
pub fn msvc_link(target: &str) -> Option<MsvcLink> {
    use std::collections::HashMap;
    use std::sync::Mutex;
    static MEMO: Mutex<Option<HashMap<String, MsvcLink>>> = Mutex::new(None);
    let lock = || MEMO.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(m) = lock().as_ref().and_then(|m| m.get(target))
        && m.link.is_file()
    {
        return Some(m.clone());
    }
    let tool = find_msvc_tools::find_tool(target, "link.exe")?;
    let link = tool.path().to_path_buf();
    let parts: Vec<String> = (link.components())
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    let tools_version = (parts.windows(2))
        .find(|w| w[0].eq_ignore_ascii_case("MSVC"))
        .map(|w| w[1].clone())
        .unwrap_or_default();
    let tools_arch = parts
        .len()
        .checked_sub(3)
        .map(|i| parts[i..parts.len() - 1].join("/"))
        .unwrap_or_default();
    let arch = target.split('-').next().unwrap_or_default();
    let sdk_version = find_msvc_tools::find_windows_sdk(arch)
        .map(|s| s.sdk_version().trim_end_matches('\\').to_string())
        .unwrap_or_default();
    let found = MsvcLink {
        link,
        tools_version,
        tools_arch,
        sdk_version,
    };
    lock()
        .get_or_insert_with(HashMap::new)
        .insert(target.to_string(), found.clone());
    Some(found)
}

/// The Network List Manager's cost of the connection to `peer` (its `NLM_CONNECTION_COST`
/// bits), if it answers. Joins this thread to COM's multithreaded apartment for the call.
pub fn connection_cost(peer: std::net::SocketAddr) -> Option<u32> {
    use std::ffi::c_void;
    use windows_sys::Win32::System::Com::{
        CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
    };
    use windows_sys::core::GUID;
    const CLSID_NETWORK_LIST_MANAGER: GUID =
        GUID::from_u128(0xdcb00c01_570f_4a9b_8d69_199fdba5723b);
    const IID_INETWORK_COST_MANAGER: GUID = GUID::from_u128(0xdcb00008_570f_4a9b_8d69_199fdba5723b);
    /// `INetworkCostManager`'s vtable: `IUnknown`'s three entries, then `GetCost`,
    /// `GetDataPlanStatus` and `SetDestinationAddresses`.
    #[repr(C)]
    struct Vtbl {
        query_interface: usize,
        add_ref: usize,
        release: unsafe extern "system" fn(*mut c_void) -> u32,
        get_cost: unsafe extern "system" fn(*mut c_void, *mut u32, *const NlmSockaddr) -> i32,
        get_data_plan_status: usize,
        set_destination_addresses: usize,
    }
    /// `NLM_SOCKADDR`: a `SOCKADDR_IN` or `SOCKADDR_IN6` in 128 bytes.
    #[repr(C)]
    struct NlmSockaddr {
        data: [u8; 128],
    }
    let mut addr = NlmSockaddr { data: [0; 128] };
    match peer {
        std::net::SocketAddr::V4(a) => {
            addr.data[..2].copy_from_slice(&2u16.to_le_bytes());
            addr.data[2..4].copy_from_slice(&a.port().to_be_bytes());
            addr.data[4..8].copy_from_slice(&a.ip().octets());
        }
        std::net::SocketAddr::V6(a) => {
            addr.data[..2].copy_from_slice(&23u16.to_le_bytes());
            addr.data[2..4].copy_from_slice(&a.port().to_be_bytes());
            addr.data[4..8].copy_from_slice(&a.flowinfo().to_be_bytes());
            addr.data[8..24].copy_from_slice(&a.ip().octets());
            addr.data[24..28].copy_from_slice(&a.scope_id().to_le_bytes());
        }
    }
    // SAFETY: COM is initialized for this thread before use and uninitialized after when this
    // call initialized it; the object is used only through its documented vtable and released
    // once.
    unsafe {
        let init = CoInitializeEx(std::ptr::null(), COINIT_MULTITHREADED as u32);
        let mut obj: *mut c_void = std::ptr::null_mut();
        let hr = CoCreateInstance(
            &CLSID_NETWORK_LIST_MANAGER,
            std::ptr::null_mut(),
            CLSCTX_ALL,
            &IID_INETWORK_COST_MANAGER,
            &mut obj,
        );
        let cost = if hr >= 0 && !obj.is_null() {
            let vtbl = *(obj as *const *const Vtbl);
            let mut cost = 0u32;
            let hr = ((*vtbl).get_cost)(obj, &mut cost, &addr);
            ((*vtbl).release)(obj);
            (hr >= 0).then_some(cost)
        } else {
            None
        };
        if init >= 0 {
            CoUninitialize();
        }
        cost
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Command, Stdio};

    #[link(name = "ntdll", kind = "raw-dylib")]
    unsafe extern "system" {
        fn NtSuspendProcess(process: HANDLE) -> i32;
        fn NtResumeProcess(process: HANDLE) -> i32;
    }

    /// This boot has an id, one word, the same each time.
    #[test]
    fn the_boot_is_told() {
        let id = boot_id().unwrap();
        assert!(!id.contains(char::is_whitespace), "{id:?}");
        assert!(!id.starts_with('-'), "no MachineGuid: {id:?}");
        assert_eq!(boot_id().as_ref(), Some(&id));
        // The page is laid out as expected: the major version, at 0x26C, reads right.
        // SAFETY: as in `boot_id`.
        let major = unsafe { std::ptr::read_volatile((0x7FFE_0000 + 0x26C) as *const u32) };
        assert_eq!(major, 10);
    }

    /// A process whose every thread is suspended is stopped, and none that runs or waits is; one
    /// that ended has no state, though a handle to it is open.
    #[test]
    fn a_suspended_process_is_stopped() {
        // Waits for its input.
        let mut c = Command::new("cmd")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let pid = c.id() as Pid;
        let stopped = || state_and_cpu(pid).map(|(stopped, _)| stopped);
        assert_eq!(stopped(), Some(false));
        let h = c.as_raw_handle();
        // SAFETY: our own child's handle, with every right.
        assert_eq!(unsafe { NtSuspendProcess(h) }, 0);
        assert_eq!(stopped(), Some(true));
        // SAFETY: as above.
        assert_eq!(unsafe { NtResumeProcess(h) }, 0);
        assert_eq!(stopped(), Some(false));
        assert!(parent_runs(pid));
        c.kill().unwrap();
        c.wait().unwrap();
        assert_eq!(stopped(), None);
    }
}
