//! Other processes on Windows: their names, executables, arguments, current dirs and
//! environments (read from each one's process environment block, as `/proc/<pid>` and
//! `KERN_PROCARGS2` give them on Unix), and the files they hold open.

use super::Pid;
use super::windows::{Handle, open};
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard, mpsc};
use std::time::Duration;
use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::System::Threading::{
    PROCESS_DUP_HANDLE, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_VM_READ,
};

/// One process of a snapshot: its id, its parent's, and its executable's file name.
#[derive(Clone, Debug)]
pub struct Entry {
    pub pid: Pid,
    pub parent: Pid,
    pub name: OsString,
}

/// Every process now ([`Entry`]).
pub fn snapshot() -> Vec<Entry> {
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
        let len = e.szExeFile.iter().position(|&c| c == 0).unwrap_or(0);
        out.push(Entry {
            pid: e.th32ProcessID as Pid,
            parent: e.th32ParentProcessID as Pid,
            name: OsString::from_wide(&e.szExeFile[..len]),
        });
        // SAFETY: as above.
        ok = unsafe { Process32NextW(snap.0, &mut e) } != 0;
    }
    out
}

/// The full path of process `pid`'s executable.
pub fn image_path(pid: Pid) -> Option<PathBuf> {
    use windows_sys::Win32::System::Threading::{PROCESS_NAME_WIN32, QueryFullProcessImageNameW};
    let h = open(pid, PROCESS_QUERY_LIMITED_INFORMATION).ok()?;
    let mut buf = vec![0u16; 32 * 1024];
    let mut len = buf.len() as u32;
    // SAFETY: `buf` holds `len` units; the call writes at most that and sets `len`.
    let ok =
        unsafe { QueryFullProcessImageNameW(h.0, PROCESS_NAME_WIN32, buf.as_mut_ptr(), &mut len) };
    (ok != 0).then(|| PathBuf::from(OsString::from_wide(&buf[..len as usize])))
}

/// What a process's environment block says of it.
#[derive(Clone, Debug, Default)]
pub struct Block {
    /// Its command line split into arguments as the C runtime splits it, `argv[0]` first.
    pub args: Vec<OsString>,
    /// Its current dir.
    pub cwd: Option<PathBuf>,
    /// Its environment, `K=V` each (empty unless asked for).
    pub env: Vec<OsString>,
}

/// Read `len` bytes at `addr` of process `h`.
fn read(h: HANDLE, addr: u64, len: usize) -> Option<Vec<u8>> {
    use windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory;
    let mut buf = vec![0u8; len];
    let mut got = 0usize;
    // SAFETY: `buf` holds `len` bytes; the call writes at most that and says how many.
    let ok = unsafe {
        ReadProcessMemory(
            h,
            addr as usize as *const core::ffi::c_void,
            buf.as_mut_ptr().cast(),
            len,
            &mut got,
        )
    };
    (ok != 0 && got == len).then_some(buf)
}

fn u16_at(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}

fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap_or_default())
}

fn u64_at(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().unwrap_or_default())
}

/// Where the fields a [`Block`] is read from are, for a 64-bit process and for a 32-bit one
/// under WOW64: the parameters' pointer in the PEB, then in `RTL_USER_PROCESS_PARAMETERS` the
/// current dir and command line (`UNICODE_STRING`s), the environment pointer and its size.
struct Layout {
    params: u64,
    ptr: usize,
    cwd: u64,
    cmdline: u64,
    env: u64,
    env_size: u64,
    /// A `UNICODE_STRING`'s buffer pointer, from its start.
    buffer: usize,
}

const LAYOUT64: Layout = Layout {
    params: 0x20,
    ptr: 8,
    cwd: 0x38,
    cmdline: 0x70,
    env: 0x80,
    env_size: 0x3F0,
    buffer: 8,
};

const LAYOUT32: Layout = Layout {
    params: 0x10,
    ptr: 4,
    cwd: 0x24,
    cmdline: 0x40,
    env: 0x48,
    env_size: 0x290,
    buffer: 4,
};

impl Layout {
    fn ptr(&self, h: HANDLE, addr: u64) -> Option<u64> {
        let b = read(h, addr, self.ptr)?;
        Some(if self.ptr == 8 {
            u64_at(&b, 0)
        } else {
            u64::from(u32_at(&b, 0))
        })
    }

    /// The UTF-16 text of the `UNICODE_STRING` at `addr`.
    fn string(&self, h: HANDLE, addr: u64) -> Option<Vec<u16>> {
        let head = read(h, addr, self.buffer + self.ptr)?;
        let len = usize::from(u16_at(&head, 0));
        let buf = if self.ptr == 8 {
            u64_at(&head, self.buffer)
        } else {
            u64::from(u32_at(&head, self.buffer))
        };
        if len == 0 || buf == 0 {
            return Some(Vec::new());
        }
        let b = read(h, buf, len)?;
        Some(
            b.as_chunks::<2>()
                .0
                .iter()
                .map(|c| u16::from_le_bytes(*c))
                .collect(),
        )
    }
}

/// The address of process `h`'s PEB, and its layout: the 32-bit PEB of a WOW64 process, else
/// the native one.
fn peb(h: HANDLE) -> Option<(u64, &'static Layout)> {
    use windows_sys::Wdk::System::Threading::{
        NtQueryInformationProcess, ProcessBasicInformation, ProcessWow64Information,
    };
    use windows_sys::Win32::System::Threading::PROCESS_BASIC_INFORMATION;
    let mut wow: usize = 0;
    let mut len = 0u32;
    // SAFETY: the call writes one pointer-sized value.
    let status = unsafe {
        NtQueryInformationProcess(
            h,
            ProcessWow64Information,
            (&mut wow as *mut usize).cast(),
            std::mem::size_of::<usize>() as u32,
            &mut len,
        )
    };
    if status >= 0 && wow != 0 {
        return Some((wow as u64, &LAYOUT32));
    }
    // SAFETY: an all-zero struct is valid; the call writes at most its size.
    let mut info: PROCESS_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
    let status = unsafe {
        NtQueryInformationProcess(
            h,
            ProcessBasicInformation,
            (&mut info as *mut PROCESS_BASIC_INFORMATION).cast(),
            std::mem::size_of::<PROCESS_BASIC_INFORMATION>() as u32,
            &mut len,
        )
    };
    (status >= 0 && !info.PebBaseAddress.is_null())
        .then_some((info.PebBaseAddress as usize as u64, &LAYOUT64))
}

/// The most of an environment block read.
const ENV_MAX: usize = 4 << 20;

/// Process `h`'s environment block at `addr` (`size` bytes, if known), as its strings.
fn environment(h: HANDLE, addr: u64, size: u64) -> Option<Vec<OsString>> {
    let units: Vec<u16> = if size > 0 && size as usize <= ENV_MAX {
        let b = read(h, addr, size as usize)?;
        b.as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c))
            .collect()
    } else {
        // No size given: read page by page until the block's closing pair of NULs.
        const PAGE: u64 = 4096;
        let mut units = Vec::new();
        let mut at = addr;
        loop {
            let to_page = (PAGE - at % PAGE) as usize;
            let b = read(h, at, to_page)?;
            units.extend(b.as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes(*c)));
            if units.windows(2).any(|w| w == [0, 0]) || units.len() * 2 >= ENV_MAX {
                break;
            }
            at += to_page as u64;
        }
        units
    };
    let mut out = Vec::new();
    for s in units.split(|&c| c == 0) {
        if s.is_empty() {
            break;
        }
        out.push(OsString::from_wide(s));
    }
    Some(out)
}

/// Process `pid`'s [`Block`]: its arguments and current dir, and its environment if `env`.
/// `None` if it can't be read (gone, another user's, protected).
pub fn block(pid: Pid, env: bool) -> Option<Block> {
    let h = open(pid, PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_VM_READ).ok()?;
    let (peb, l) = peb(h.0)?;
    let params = l.ptr(h.0, peb + l.params)?;
    if params == 0 {
        return None;
    }
    let cmdline = l.string(h.0, params + l.cmdline)?;
    // The dir as the process keeps it ends in `\`, which only a drive's root keeps here.
    let cwd = l.string(h.0, params + l.cwd).map(|mut c| {
        if c.len() > 3 && c.last() == Some(&u16::from(b'\\')) {
            c.pop();
        }
        PathBuf::from(OsString::from_wide(&c))
    });
    let env = if env {
        let at = l.ptr(h.0, params + l.env)?;
        let size = l.ptr(h.0, params + l.env_size).unwrap_or(0);
        environment(h.0, at, size)?
    } else {
        Vec::new()
    };
    Some(Block {
        args: split_command_line(&cmdline),
        cwd: cwd.filter(|c| !c.as_os_str().is_empty()),
        env,
    })
}

/// A command line split into arguments by the C runtime's rules (`CommandLineToArgvW`).
pub fn split_command_line(line: &[u16]) -> Vec<OsString> {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::UI::Shell::CommandLineToArgvW;
    if line
        .iter()
        .all(|&c| c == u16::from(b' ') || c == u16::from(b'\t'))
    {
        return Vec::new();
    }
    let mut z = line.to_vec();
    z.push(0);
    let mut n = 0i32;
    // SAFETY: a NUL-terminated string; the call allocates the array, freed below.
    let argv = unsafe { CommandLineToArgvW(z.as_ptr(), &mut n) };
    if argv.is_null() {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(n.max(0) as usize);
    for i in 0..n.max(0) as usize {
        // SAFETY: `n` NUL-terminated strings in the array.
        unsafe {
            let a = *argv.add(i);
            let mut len = 0;
            while *a.add(len) != 0 {
                len += 1;
            }
            out.push(OsString::from_wide(std::slice::from_raw_parts(a, len)));
        }
    }
    // SAFETY: the array the call allocated, freed once.
    unsafe { LocalFree(argv.cast()) };
    out
}

/// `SystemExtendedHandleInformation`.
const SYSTEM_EXTENDED_HANDLE_INFORMATION: i32 = 64;

/// One handle of the system's handle table (`SYSTEM_HANDLE_TABLE_ENTRY_INFO_EX`).
#[repr(C)]
#[derive(Clone, Copy)]
struct HandleEntry {
    object: usize,
    pid: usize,
    value: usize,
    access: u32,
    backtrace: u16,
    type_index: u16,
    attributes: u32,
    reserved: u32,
}

/// Every handle open in the system now.
fn handle_table() -> Option<Vec<HandleEntry>> {
    use windows_sys::Wdk::System::SystemInformation::NtQuerySystemInformation;
    let mut cap = 1usize << 20;
    loop {
        let mut buf = vec![0usize; cap / std::mem::size_of::<usize>()];
        let mut got = 0u32;
        // SAFETY: `buf` holds `cap` bytes, aligned for the table's fields.
        let status = unsafe {
            NtQuerySystemInformation(
                SYSTEM_EXTENDED_HANDLE_INFORMATION,
                buf.as_mut_ptr().cast(),
                u32::try_from(cap).ok()?,
                &mut got,
            )
        };
        // STATUS_INFO_LENGTH_MISMATCH: the table grew past the buffer.
        if status as u32 == 0xC000_0004 && cap < 1 << 30 {
            // A whole number of the buffer's words, or the call may write past its end.
            cap = ((got as usize).max(cap) * 2).next_multiple_of(std::mem::size_of::<usize>());
            continue;
        }
        if status < 0 {
            return None;
        }
        let n = buf[0];
        let head = 2 * std::mem::size_of::<usize>();
        let size = std::mem::size_of::<HandleEntry>();
        if head + n.checked_mul(size)? > cap {
            return None;
        }
        let base = buf.as_ptr().cast::<u8>();
        return Some(
            (0..n)
                // SAFETY: `n` entries follow the header, inside the buffer (checked above).
                .map(|i| unsafe { std::ptr::read_unaligned(base.add(head + i * size).cast()) })
                .collect(),
        );
    }
}

/// The type index the system gives file handles: that of a file this process opens.
fn file_type_index(table: &[HandleEntry], own: &std::fs::File) -> Option<u16> {
    use std::os::windows::io::AsRawHandle;
    let me = std::process::id() as usize;
    let h = own.as_raw_handle() as usize;
    table
        .iter()
        .find(|e| e.pid == me && e.value == h)
        .map(|e| e.type_index)
}

/// The path of open file handle `h` (a duplicate of ours), if it is a file on disk. While a
/// call on that open file waits (for a file's lock, for a change in a dir), the system lets no
/// other one on it through, this one neither: only a [`Teller`] asks.
fn disk_path(h: HANDLE) -> Option<PathBuf> {
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_NAME_NORMALIZED, FILE_TYPE_DISK, GetFileType, GetFinalPathNameByHandleW,
        VOLUME_NAME_DOS,
    };
    // SAFETY: a handle we own; the type of a pipe is told without waiting on it.
    if unsafe { GetFileType(h) } != FILE_TYPE_DISK {
        return None;
    }
    let mut buf = vec![0u16; 32 * 1024];
    // SAFETY: `buf` holds the length given.
    let n = unsafe {
        GetFinalPathNameByHandleW(
            h,
            buf.as_mut_ptr(),
            buf.len() as u32,
            FILE_NAME_NORMALIZED | VOLUME_NAME_DOS,
        )
    } as usize;
    (n > 0 && n < buf.len())
        .then(|| super::fs::simplified(&PathBuf::from(OsString::from_wide(&buf[..n]))))
}

/// How long the path of an open file may take to tell. The system answers at once, or once what
/// the file's owner waits for has come.
const TELLS_WITHIN: Duration = Duration::from_secs(2);

/// The handles (a process and its number for it) whose path is still waited for by a thread of
/// this process, left alone: they are not asked for again until then.
static MUTE: Mutex<Vec<(Pid, usize)>> = Mutex::new(Vec::new());

fn mute() -> MutexGuard<'static, Vec<(Pid, usize)>> {
    MUTE.lock().unwrap_or_else(|p| p.into_inner())
}

/// A thread that asks for the paths of open files, so that one that does not tell ([`disk_path`])
/// holds up no one else: a cargo that waits for the lock of a build dir this process has would
/// wait for ever, and this process for it.
struct Teller {
    asks: mpsc::Sender<((Pid, usize), Handle)>,
    told: mpsc::Receiver<Option<PathBuf>>,
}

impl Teller {
    fn start() -> std::io::Result<Teller> {
        let (asks, asked) = mpsc::channel::<((Pid, usize), Handle)>();
        let (tell, told) = mpsc::channel();
        std::thread::Builder::new()
            .name("open-files".into())
            .spawn(move || {
                for (of, h) in asked {
                    let path = disk_path(h.0);
                    drop(h);
                    // In this order: `path_of` looks for the answer once more before it notes
                    // the handle as mute.
                    let heard = tell.send(path).is_ok();
                    mute().retain(|m| *m != of);
                    if !heard {
                        return;
                    }
                }
            })?;
        Ok(Teller { asks, told })
    }
}

/// The path of the file on disk `h` is, a duplicate of handle `of`. None if it does not tell in
/// time; the thread that waits for it is then left to it, and `teller` empty.
fn path_of(teller: &mut Option<Teller>, of: (Pid, usize), h: Handle) -> Option<PathBuf> {
    if teller.is_none() {
        *teller = Teller::start().ok();
    }
    let t = teller.as_ref()?;
    t.asks.send((of, h)).ok()?;
    if let Ok(path) = t.told.recv_timeout(TELLS_WITHIN) {
        return path;
    }
    let mut mute = mute();
    if let Ok(path) = t.told.try_recv() {
        return path;
    }
    mute.push(of);
    drop(mute);
    *teller = None;
    None
}

/// The files and dirs on disk that processes `pids` hold open now (their current dirs among
/// them), each with its process: what the system's handle table holds for them, as far as
/// this user may duplicate their handles. Not those a process waits on at this moment, such as
/// a lock file whose lock another one has.
pub fn open_files(pids: &HashSet<Pid>) -> Vec<(Pid, PathBuf)> {
    use windows_sys::Win32::Foundation::DuplicateHandle;
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let Ok(own) = std::fs::File::open(std::env::current_exe().unwrap_or_default()) else {
        return Vec::new();
    };
    let Some(table) = handle_table() else {
        return Vec::new();
    };
    let Some(file_type) = file_type_index(&table, &own) else {
        return Vec::new();
    };
    let mut procs: HashMap<Pid, Option<Handle>> = HashMap::new();
    let mut out = Vec::new();
    let mut teller = None;
    let before = mute().clone();
    for e in table {
        let pid = e.pid as Pid;
        let of = (pid, e.value);
        if e.type_index != file_type || !pids.contains(&pid) || before.contains(&of) {
            continue;
        }
        // A duplicate made below, of this process or of another mmrc: not a use of the file.
        if e.access == 0 {
            continue;
        }
        let Some(p) = procs
            .entry(pid)
            .or_insert_with(|| open(pid, PROCESS_DUP_HANDLE).ok())
        else {
            continue;
        };
        let mut dup: HANDLE = std::ptr::null_mut();
        // With no access: a path needs none, and no program's own handle has none.
        // SAFETY: duplicating a handle of a process we hold open into this one; it fails for
        // one that is gone.
        let ok = unsafe {
            DuplicateHandle(
                p.0,
                e.value as HANDLE,
                GetCurrentProcess(),
                &mut dup,
                0,
                0,
                0,
            )
        };
        if ok == 0 {
            continue;
        }
        if let Some(path) = path_of(&mut teller, of, Handle(dup)) {
            out.push((pid, path));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn own_block_read_as_the_runtime_has_it() {
        let me = crate::sys::pid();
        let b = block(me, true).unwrap();
        let args: Vec<OsString> = std::env::args_os().collect();
        assert_eq!(b.args, args);
        let cwd = std::env::current_dir().unwrap();
        assert_eq!(
            b.cwd.as_deref().map(|c| c.to_string_lossy().to_lowercase()),
            Some(cwd.to_string_lossy().trim_end_matches('\\').to_lowercase())
        );
        let path = std::env::var_os("PATH").unwrap();
        let mut want = OsString::from("PATH=");
        want.push(&path);
        assert!(
            b.env
                .iter()
                .any(|e| e.to_string_lossy().to_uppercase().starts_with("PATH=")),
            "{:?}",
            b.env
        );
        assert!(image_path(me).is_some_and(|p| p.is_file()));
    }

    #[test]
    fn a_childs_block_and_open_files_are_read() {
        let d = tempfile::tempdir().unwrap();
        let mut c = std::process::Command::new("cmd")
            .args(["/c", "more"])
            .current_dir(d.path())
            .env("MMRC_TEST_MARK", "1")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let pid = c.id() as Pid;
        std::thread::sleep(std::time::Duration::from_millis(300));
        let b = block(pid, true).unwrap();
        assert_eq!(
            b.args.first().map(|a| a.to_string_lossy().to_lowercase()),
            Some("cmd".into())
        );
        assert!(b.env.iter().any(|e| e == "MMRC_TEST_MARK=1"), "{:?}", b.env);
        let canon = super::super::fs::simplified(&d.path().canonicalize().unwrap());
        assert_eq!(
            b.cwd.map(|p| p.to_string_lossy().to_lowercase()),
            Some(canon.to_string_lossy().to_lowercase())
        );
        let files = open_files(&HashSet::from([pid]));
        assert!(
            files.iter().any(|(_, p)| p.to_string_lossy().to_lowercase()
                == canon.to_string_lossy().to_lowercase()),
            "{files:?}"
        );
        let names = snapshot();
        assert!(
            names
                .iter()
                .any(|e| e.pid == pid && e.name.to_string_lossy().eq_ignore_ascii_case("cmd.exe"))
        );
        let _ = c.kill();
        let _ = c.wait();
    }

    /// A file whose owner waits for its lock tells its path only once the lock is had: it is
    /// passed over, the others are told, and it is asked for again after that.
    #[test]
    fn a_file_whose_lock_is_waited_for_holds_up_nobody() {
        use crate::sys::{LOCK_EX, LOCK_UN, flock};
        let d = tempfile::tempdir().unwrap();
        let lock = d.path().join("lock");
        std::fs::write(&lock, "").unwrap();
        let open = || {
            let mut o = std::fs::OpenOptions::new();
            o.read(true).write(true).open(&lock).unwrap()
        };
        let (held, waits) = (open(), open());
        flock(&held, LOCK_EX).unwrap();
        let handle = {
            use std::os::windows::io::AsRawHandle;
            waits.as_raw_handle() as usize
        };
        let waiter = std::thread::spawn(move || {
            flock(&waits, LOCK_EX).unwrap();
            waits
        });
        std::thread::sleep(Duration::from_millis(500));
        let _other = std::fs::File::create(d.path().join("other")).unwrap();
        let me = crate::sys::pid();
        let is_mute = || mute().contains(&(me, handle));
        let names = || -> Vec<_> {
            (open_files(&HashSet::from([me])).iter())
                .filter_map(|(_, p)| Some(p.file_name()?.to_string_lossy().into_owned()))
                .collect()
        };
        for _ in 0..4 {
            let files = names();
            assert!(files.iter().any(|f| f == "other"), "{files:?}");
            assert!(is_mute(), "it told its path while its lock was waited for");
        }
        // Nor is the duplicate that waits there asked for in turn: another one each time.
        let mine = mute().iter().filter(|(pid, _)| *pid == me).count();
        assert!(mine < 4, "{mine}");
        flock(&held, LOCK_UN).unwrap();
        let waits = waiter.join().unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        while is_mute() {
            assert!(std::time::Instant::now() < deadline, "never told");
            std::thread::sleep(Duration::from_millis(20));
        }
        drop(waits);
    }

    #[test]
    fn command_lines_split_as_the_runtime_does() {
        let w = |s: &str| s.encode_utf16().collect::<Vec<u16>>();
        assert_eq!(
            split_command_line(&w(r#"rustc --crate-name "a b" C:\x\y.rs"#)),
            vec!["rustc", "--crate-name", "a b", r"C:\x\y.rs"]
        );
        assert!(split_command_line(&w("  ")).is_empty());
    }
}
