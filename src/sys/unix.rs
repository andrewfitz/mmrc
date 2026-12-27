//! The Unix side of [`crate::sys`].

use super::{Pid, Uid};
use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;

pub use libc::{LOCK_EX, LOCK_NB, LOCK_SH, LOCK_UN};

/// `flock(2)` on `f` with `op` (`LOCK_SH`/`LOCK_EX`, `| LOCK_NB`, or `LOCK_UN`). A lock held
/// elsewhere is `ErrorKind::WouldBlock` under `LOCK_NB`.
pub fn flock(f: &File, op: i32) -> io::Result<()> {
    // SAFETY: flock on a descriptor `f` keeps open.
    if unsafe { libc::flock(f.as_raw_fd(), op) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// This process's effective uid.
pub fn euid() -> Uid {
    // SAFETY: geteuid has no preconditions.
    unsafe { libc::geteuid() }
}

/// This process's parent.
pub fn parent_pid() -> Pid {
    // SAFETY: getppid has no preconditions.
    unsafe { libc::getppid() }
}

/// Whether a process `pid` exists (one of another user's too). On Linux not one that has
/// exited and was never reaped: in a container whose first process reaps nothing, an orphan
/// stays one for good.
pub fn alive(pid: Pid) -> bool {
    // SAFETY: signal 0 only checks that the process exists.
    let exists = pid > 0
        && (unsafe { libc::kill(pid, 0) } == 0
            || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM));
    #[cfg(target_os = "linux")]
    let exists = exists
        && !std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|s| exited_stat(&s));
    exists
}

/// Whether a `/proc/<pid>/stat` line is a process's that has exited (state `Z` or `X`).
#[cfg(target_os = "linux")]
pub fn exited_stat(stat: &str) -> bool {
    stat.rsplit_once(')')
        .is_some_and(|(_, rest)| rest.trim_start().starts_with(['Z', 'X']))
}

/// What the kernel keeps of process `pid`'s memory: its footprint (what is compressed or swapped
/// out included) now and at its peak. `None` if it can't be read. A process that ended still has
/// its peak until it is reaped.
#[cfg(target_os = "macos")]
pub fn footprint(pid: Pid) -> Option<libc::rusage_info_v4> {
    // SAFETY: an all-zero struct is valid; the call fills one of the version asked for.
    unsafe {
        let mut r: libc::rusage_info_v4 = std::mem::zeroed();
        let to = (&mut r as *mut libc::rusage_info_v4).cast();
        (libc::proc_pid_rusage(pid, libc::RUSAGE_INFO_V4, to) == 0).then_some(r)
    }
}

/// Wait until our child `pid` ended, leaving it to be reaped: its peak footprint in bytes.
#[cfg(target_os = "macos")]
pub fn footprint_at_exit(pid: Pid) -> Option<u64> {
    loop {
        // SAFETY: an all-zero siginfo is valid for waitid to fill; WNOWAIT leaves the child.
        let r = unsafe {
            let mut info: libc::siginfo_t = std::mem::zeroed();
            let how = libc::WEXITED | libc::WNOWAIT;
            libc::waitid(libc::P_PID, pid as libc::id_t, &mut info, how)
        };
        if r == 0 {
            return footprint(pid).map(|f| f.ri_lifetime_max_phys_footprint);
        }
        if io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            return None;
        }
    }
}

/// Ask `pid` to end (`SIGTERM`).
pub fn terminate(pid: Pid) -> io::Result<()> {
    // SAFETY: kill reads no memory.
    if unsafe { libc::kill(pid, libc::SIGTERM) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// From now on what this process writes to its stdout goes to its stderr (the pipe that was
/// its stdout is let go).
pub fn stdout_to_stderr() {
    // SAFETY: dup2 of two standard descriptors this process has.
    unsafe { libc::dup2(2, 1) };
}

/// End `pid` at once (`SIGKILL`).
pub fn kill(pid: Pid) -> io::Result<()> {
    // SAFETY: kill reads no memory.
    if unsafe { libc::kill(pid, libc::SIGKILL) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// `s`'s peer process and its effective uid.
#[cfg(target_os = "macos")]
pub(crate) fn peer_of(s: &super::net::UnixStream) -> Option<(Pid, Uid)> {
    let fd = s.as_raw_fd();
    let mut pid: libc::pid_t = 0;
    let mut len = std::mem::size_of::<libc::pid_t>() as libc::socklen_t;
    let (mut uid, mut gid) = (0, 0);
    // SAFETY: getsockopt writes at most `len` bytes into `pid`; getpeereid two ids.
    let ok = unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_LOCAL,
            libc::LOCAL_PEERPID,
            (&mut pid as *mut libc::pid_t).cast(),
            &mut len,
        ) == 0
            && libc::getpeereid(fd, &mut uid, &mut gid) == 0
    };
    (ok && pid > 0).then_some((pid, uid))
}

/// `s`'s peer process and its effective uid.
#[cfg(not(target_os = "macos"))]
pub(crate) fn peer_of(s: &super::net::UnixStream) -> Option<(Pid, Uid)> {
    // SAFETY: a zeroed ucred is valid; getsockopt writes at most `len` bytes into it.
    let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let ok = unsafe {
        libc::getsockopt(
            s.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast(),
            &mut len,
        ) == 0
    };
    (ok && cred.pid > 0).then_some((cred.pid, cred.uid))
}

/// This process's real uid.
pub fn uid() -> Uid {
    // SAFETY: getuid has no preconditions.
    unsafe { libc::getuid() }
}

/// Clear `f`'s close-on-exec flag, so the programs this process runs inherit it; its descriptor.
pub fn inheritable(f: &File) -> io::Result<u64> {
    use std::os::fd::AsRawFd;
    let fd = f.as_raw_fd();
    // SAFETY: fcntl on a descriptor we own.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFD);
        if flags < 0 || libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(fd as u64)
}

/// A copy of this process's descriptor `n` as a file, close-on-exec clear as the original;
/// `None` if `n` is no open descriptor.
pub fn dup_raw(n: u64) -> Option<File> {
    use std::os::fd::{FromRawFd, OwnedFd};
    let fd = i32::try_from(n).ok()?;
    // SAFETY: dup of a descriptor number; a closed one fails with EBADF.
    let copy = unsafe { libc::dup(fd) };
    // SAFETY: `copy` is a fresh descriptor we own.
    (copy >= 0).then(|| File::from(unsafe { OwnedFd::from_raw_fd(copy) }))
}

pub use libc::{SIGKILL, SIGTERM};

/// Send `sig` to `pid`, or to its process group when `group`.
pub fn signal(pid: Pid, sig: i32, group: bool) {
    // SAFETY: kill and killpg take any numbers; a wrong one fails with ESRCH.
    unsafe {
        if group {
            libc::killpg(pid, sig);
        } else {
            libc::kill(pid, sig);
        }
    }
}

/// This process's process group.
pub fn own_group() -> Pid {
    // SAFETY: getpgrp has no preconditions.
    unsafe { libc::getpgrp() }
}

/// Whether `pid` leads a process group of its own.
pub fn leads_group(pid: Pid) -> bool {
    // SAFETY: getpgid takes any pid; a wrong one fails.
    unsafe { libc::getpgid(pid) == pid }
}

/// Lower process `pid`'s priority to nice value `nice`.
pub fn lower_priority(pid: Pid, nice: i32) {
    // SAFETY: setpriority reads no memory of ours; a process of the same user may lower its
    // priority.
    unsafe { libc::setpriority(libc::PRIO_PROCESS, pid as libc::id_t, nice) };
}

/// The terminal on stdin before [`without_echo`], for its signal handler.
static ECHOING: std::sync::OnceLock<libc::termios> = std::sync::OnceLock::new();

/// Give the terminal its echo back, then end by `s`.
extern "C" fn echo_and_end(s: libc::c_int) {
    // SAFETY: tcsetattr, signal and raise are async-signal-safe; the termios is static.
    unsafe {
        if let Some(t) = ECHOING.get() {
            libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, t);
        }
        libc::signal(s, libc::SIG_DFL);
        libc::raise(s);
    }
}

/// Run `f` with the terminal on stdin not echoing what is typed (as is if it isn't one). A
/// signal that ends this process meanwhile (Ctrl-C) gives the echo back first: not every shell
/// does.
pub fn without_echo<R>(f: impl FnOnce() -> R) -> R {
    use std::os::fd::AsRawFd;
    let fd = std::io::stdin().as_raw_fd();
    // SAFETY: termios is plain data, filled by tcgetattr before it is read.
    let mut t: libc::termios = unsafe { std::mem::zeroed() };
    // SAFETY: `fd` is stdin, open for the whole call; `t` is a valid termios.
    let saved = (unsafe { libc::tcgetattr(fd, &mut t) } == 0).then_some(t);
    let mut found = Vec::new();
    if let Some(mut quiet) = saved {
        ECHOING.get_or_init(|| quiet);
        let handler: extern "C" fn(libc::c_int) = echo_and_end;
        for s in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP, libc::SIGQUIT] {
            // SAFETY: an all-zero sigaction is valid (no flags, an empty mask); sigaction reads
            // and fills those given, and the handler only makes async-signal-safe calls.
            unsafe {
                let mut old: libc::sigaction = std::mem::zeroed();
                let mut new: libc::sigaction = std::mem::zeroed();
                new.sa_sigaction = handler as libc::sighandler_t;
                // One ignored (`nohup`) stays so.
                if libc::sigaction(s, std::ptr::null(), &mut old) == 0
                    && old.sa_sigaction != libc::SIG_IGN
                    && libc::sigaction(s, &new, std::ptr::null_mut()) == 0
                {
                    found.push((s, old));
                }
            }
        }
        quiet.c_lflag &= !libc::ECHO;
        // SAFETY: as above.
        unsafe { libc::tcsetattr(fd, libc::TCSANOW, &quiet) };
    }
    let r = f();
    if let Some(t) = saved {
        // SAFETY: as above; the terminal gets back what it had.
        unsafe { libc::tcsetattr(fd, libc::TCSANOW, &t) };
    }
    for (s, old) in found {
        // SAFETY: the action this signal had.
        unsafe { libc::sigaction(s, &old, std::ptr::null_mut()) };
    }
    r
}

/// Run this thread at background priority.
pub fn background_thread() {
    #[cfg(target_os = "macos")]
    // SAFETY: changes only the calling thread's QoS class.
    unsafe {
        libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_BACKGROUND, 0);
    }
    #[cfg(not(target_os = "macos"))]
    // SAFETY: on Linux `who` 0 is the calling thread.
    unsafe {
        libc::setpriority(libc::PRIO_PROCESS, 0, 19);
    }
}

/// Run this thread a little behind the compiles, with its file access as fast as theirs. On macOS
/// a lower QoS class than the default throttles that too: while other programs use the drive, a
/// thread of the utility class walked 50 files a second where the default one walked 11,000.
pub fn low_priority_thread() {
    #[cfg(target_os = "macos")]
    // SAFETY: changes only the calling thread's QoS class.
    unsafe {
        libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_DEFAULT, -15);
    }
    #[cfg(not(target_os = "macos"))]
    // SAFETY: on Linux `who` 0 is the calling thread.
    unsafe {
        libc::setpriority(libc::PRIO_PROCESS, 0, 10);
    }
}

/// Keep the memory this process holds near what it uses: called before it has other threads.
/// glibc otherwise gives up to eight heaps a core to a process of many threads, and each keeps
/// what it once held (a daemon of 138 threads on 32 cores held 3.1 GB after two and a half
/// hours). Other allocators need nothing.
pub fn few_heaps() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    // SAFETY: sets one number of the allocator.
    unsafe {
        libc::mallopt(libc::M_ARENA_MAX, 4);
    }
}

/// Give the freed memory the allocator holds back to the system ([`few_heaps`]).
pub fn trim_memory() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    // SAFETY: takes the allocator's own locks; no pointer is passed.
    unsafe {
        libc::malloc_trim(0);
    }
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

/// `unix_secs` in local time (`localtime_r`).
pub fn local_time(unix_secs: i64) -> Option<LocalTime> {
    let t = unix_secs as libc::time_t;
    // SAFETY: `tm` is plain old data; localtime_r only writes into it.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    if unsafe { libc::localtime_r(&t, &mut tm) }.is_null() {
        return None;
    }
    Some(LocalTime {
        year: tm.tm_year + 1900,
        month: (tm.tm_mon + 1) as u32,
        day: tm.tm_mday as u32,
        hour: tm.tm_hour as u32,
        minute: tm.tm_min as u32,
        second: tm.tm_sec as u32,
        #[allow(clippy::unnecessary_cast)]
        offset: tm.tm_gmtoff as i64,
    })
}

/// This machine's host name (`gethostname`); empty if it has none.
pub fn hostname() -> String {
    let mut buf = [0u8; 256];
    // SAFETY: gethostname writes at most `buf.len()` bytes into the buffer.
    if unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) } != 0 {
        return String::new();
    }
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[..end]).into_owned()
}

/// What tells this boot of the system from another; `None` where it can't be read.
pub fn boot_id() -> Option<String> {
    #[cfg(target_os = "macos")]
    let id = {
        let mut buf = [0u8; 64];
        let mut len = buf.len();
        // SAFETY: the name is NUL-terminated; sysctl writes at most `len` bytes into `buf`.
        let rc = unsafe {
            libc::sysctlbyname(
                c"kern.bootsessionuuid".as_ptr(),
                buf.as_mut_ptr().cast(),
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        (rc == 0).then(|| String::from_utf8_lossy(&buf[..len.min(64)]).into_owned())
    };
    #[cfg(not(target_os = "macos"))]
    let id = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").ok();
    let id = id?;
    let id = id.trim_end_matches('\0').trim();
    (!id.is_empty() && !id.contains(char::is_whitespace)).then(|| id.to_string())
}

/// What tells this machine from others: on macOS the hardware's UUID, elsewhere the installation's
/// `/etc/machine-id`. `None` where there is none, or none that lasts.
pub fn machine_id() -> Option<String> {
    #[cfg(target_os = "macos")]
    {
        let mut id = [0u8; 16];
        let wait = libc::timespec {
            tv_sec: 1,
            tv_nsec: 0,
        };
        // SAFETY: the call writes 16 bytes into `id` and reads `wait`.
        let rc = unsafe { libc::gethostuuid(id.as_mut_ptr(), &wait) };
        (rc == 0 && id != [0; 16]).then(|| crate::net::identity::hex(&id))
    }
    #[cfg(not(target_os = "macos"))]
    {
        let id = std::fs::read_to_string("/etc/machine-id").ok()?;
        let id = id.trim();
        // Empty or `uninitialized` in an image not started yet.
        (id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit())).then(|| id.to_string())
    }
}

/// Whether this process runs in a container.
pub fn in_container() -> bool {
    cfg!(not(target_os = "macos"))
        && (std::env::var_os("container").is_some()
            || [
                "/.dockerenv",
                "/run/.containerenv",
                "/run/systemd/container",
            ]
            .iter()
            .any(|p| std::path::Path::new(p).exists()))
}

/// The major version of this macOS (`kern.osproductversion`); 0 elsewhere, or when it can't be
/// read.
pub fn os_major() -> u32 {
    #[cfg(target_os = "macos")]
    {
        let mut buf = [0u8; 64];
        let mut len = buf.len();
        // SAFETY: the name is NUL-terminated; sysctl writes at most `len` bytes into `buf`.
        let rc = unsafe {
            libc::sysctlbyname(
                c"kern.osproductversion".as_ptr(),
                buf.as_mut_ptr().cast(),
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        if rc != 0 {
            return 0;
        }
        let text = String::from_utf8_lossy(&buf[..len.min(buf.len())]);
        text.trim_end_matches('\0')
            .split('.')
            .next()
            .and_then(|m| m.trim().parse().ok())
            .unwrap_or(0)
    }
    #[cfg(not(target_os = "macos"))]
    0
}

/// The home dir of this user in the password database.
pub fn passwd_home() -> Option<std::path::PathBuf> {
    passwd_field(|pw| pw.pw_dir)
}

/// The login shell of this user in the password database.
pub fn passwd_shell() -> Option<std::path::PathBuf> {
    passwd_field(|pw| pw.pw_shell)
}

/// The string field `field` picks of this user's password database entry; `None` if it is
/// empty or the entry can't be read.
fn passwd_field(field: fn(&libc::passwd) -> *mut libc::c_char) -> Option<std::path::PathBuf> {
    use std::ffi::CStr;
    use std::os::unix::ffi::OsStrExt;
    let mut buf = vec![0u8; 16 * 1024];
    // SAFETY: `pw` and `buf` outlive the call; `out` is set to `&pw` or null by it.
    let mut pw: libc::passwd = unsafe { std::mem::zeroed() };
    let mut out: *mut libc::passwd = std::ptr::null_mut();
    let rc = unsafe {
        libc::getpwuid_r(
            libc::getuid(),
            &mut pw,
            buf.as_mut_ptr().cast(),
            buf.len(),
            &mut out,
        )
    };
    let p = field(&pw);
    if rc != 0 || out.is_null() || p.is_null() {
        return None;
    }
    // SAFETY: the field points into `buf`, NUL-terminated, while `buf` lives.
    let s = unsafe { CStr::from_ptr(p) };
    let s = std::ffi::OsStr::from_bytes(s.to_bytes());
    (!s.is_empty()).then(|| s.into())
}

/// A pipe end as [`wait_readable`] takes it.
pub type RawPipe = std::os::fd::RawFd;

/// `p` as a [`RawPipe`].
pub fn raw_pipe(p: &impl AsRawFd) -> RawPipe {
    p.as_raw_fd()
}

/// Wait until one of `pipes` (`None`: not watched) has data or is closed: which ones.
/// An interrupted wait is `ErrorKind::Interrupted`.
pub fn wait_readable(pipes: &[Option<RawPipe>]) -> io::Result<Vec<bool>> {
    let mut fds: Vec<libc::pollfd> = pipes
        .iter()
        .map(|p| libc::pollfd {
            fd: p.unwrap_or(-1),
            events: libc::POLLIN,
            revents: 0,
        })
        .collect();
    // SAFETY: `fds` is a live array of `fds.len()` pollfds.
    if unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, -1) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(fds.iter().map(|f| f.revents != 0).collect())
}

/// Whether group `gid` is private to this user (the user-private-group convention most Linux
/// distributions follow): named after the user (the effective uid's name), with no other
/// listed member. macOS's `staff`, every local user's primary group, is not one; nor is any
/// group whose entries can't be read.
pub fn own_private_group(gid: libc::gid_t) -> bool {
    use std::ffi::CStr;
    let mut pbuf = vec![0u8; 16 * 1024];
    // SAFETY: `pw` and `pbuf` outlive the call; `out` is set to `&pw` or null by it.
    let mut pw: libc::passwd = unsafe { std::mem::zeroed() };
    let mut out: *mut libc::passwd = std::ptr::null_mut();
    let rc = unsafe {
        libc::getpwuid_r(
            libc::geteuid(),
            &mut pw,
            pbuf.as_mut_ptr().cast(),
            pbuf.len(),
            &mut out,
        )
    };
    if rc != 0 || out.is_null() || pw.pw_name.is_null() {
        return false;
    }
    // SAFETY: getpwuid_r succeeded: `pw_name` is a C string in `pbuf`.
    let user = unsafe { CStr::from_ptr(pw.pw_name) }.to_bytes();
    let mut gbuf = vec![0u8; 16 * 1024];
    // SAFETY: as above, for the group entry and `gbuf`.
    let mut gr: libc::group = unsafe { std::mem::zeroed() };
    let mut gout: *mut libc::group = std::ptr::null_mut();
    loop {
        let rc = unsafe {
            libc::getgrgid_r(
                gid,
                &mut gr,
                gbuf.as_mut_ptr().cast(),
                gbuf.len(),
                &mut gout,
            )
        };
        if rc == libc::ERANGE && gbuf.len() < 16 << 20 {
            gbuf.resize(gbuf.len() * 4, 0);
            continue;
        }
        if rc != 0 || gout.is_null() || gr.gr_name.is_null() {
            return false;
        }
        break;
    }
    // SAFETY: getgrgid_r succeeded: `gr_name` and the null-terminated `gr_mem` array of C
    // strings live in `gbuf`.
    unsafe {
        if CStr::from_ptr(gr.gr_name).to_bytes() != user {
            return false;
        }
        let mut m = gr.gr_mem;
        while !m.is_null() && !(*m).is_null() {
            if CStr::from_ptr(*m).to_bytes() != user {
                return false;
            }
            m = m.add(1);
        }
    }
    true
}

/// This process's user, in words for messages: `uid 501`.
pub fn user_text() -> String {
    format!("uid {}", euid())
}

/// The other hosts (target triples) whose programs this machine runs, emulated, besides its own
/// `host`: on an arm64 Mac with Rosetta 2, `x86_64-apple-darwin`; on Linux, each
/// architecture's `-unknown-linux-gnu` whose binfmt_misc handler (qemu-user) is enabled and whose
/// C library is here ([`emulated_libs`]).
pub fn runs_hosts(host: &str) -> Vec<String> {
    if cfg!(target_os = "macos") {
        let rosetta = std::path::Path::new("/Library/Apple/usr/libexec/oah/libRosettaRuntime");
        return if host == "aarch64-apple-darwin" && rosetta.exists() {
            vec!["x86_64-apple-darwin".to_string()]
        } else {
            Vec::new()
        };
    }
    let enabled = |handler: &str| {
        std::fs::read_to_string(format!("/proc/sys/fs/binfmt_misc/{handler}"))
            .is_ok_and(|t| t.lines().next() == Some("enabled"))
    };
    LOADERS
        .into_iter()
        .map(|(arch, loader)| (arch, loader, format!("{arch}-unknown-linux-gnu")))
        .filter(|(arch, loader, triple)| {
            triple != host
                && host.ends_with("-linux-gnu")
                && enabled(&format!("qemu-{arch}"))
                && (std::path::Path::new(loader).exists()
                    || libs_at("/usr", arch, loader).is_some())
        })
        .map(|(.., triple)| triple)
        .collect()
}

/// The dynamic loader glibc programs of each CPU name.
const LOADERS: [(&str, &str); 2] = [
    ("x86_64", "/lib64/ld-linux-x86-64.so.2"),
    ("aarch64", "/lib/ld-linux-aarch64.so.1"),
];

/// Where a distribution's cross C library for `arch` is under `usr`, if its loader is there.
fn libs_at(usr: &str, arch: &str, loader: &str) -> Option<std::path::PathBuf> {
    let root = std::path::Path::new(usr).join(format!("{arch}-linux-gnu"));
    root.join(&loader[1..]).exists().then_some(root)
}

/// The variable that tells qemu-user where the C library of the CPU it plays is, and its value,
/// when that is not where the programs look for it: for this process's children.
pub fn emulated_libs() -> Option<(&'static str, std::path::PathBuf)> {
    const VAR: &str = "QEMU_LD_PREFIX";
    if !cfg!(target_os = "linux") || std::env::var_os(VAR).is_some() {
        return None;
    }
    let other = |(arch, loader): &(&str, &str)| {
        *arch != std::env::consts::ARCH && !std::path::Path::new(loader).exists()
    };
    let (arch, loader) = LOADERS.into_iter().find(other)?;
    Some((VAR, libs_at("/usr", arch, loader)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The peak of a child that ended is had before it is reaped, and memory it gave back counts
    /// in it.
    #[cfg(target_os = "macos")]
    #[test]
    fn an_ended_child_still_tells_its_peak() {
        let mut c = std::process::Command::new("/usr/bin/perl")
            .args(["-e", "my $x = 'a' x (64 << 20); undef $x;"])
            .spawn()
            .unwrap();
        let peak = footprint_at_exit(c.id() as Pid).unwrap();
        assert!(peak >= 64 << 20, "{peak}");
        assert!(c.wait().unwrap().success());
        assert!(
            footprint(std::process::id() as Pid)
                .unwrap()
                .ri_phys_footprint
                > 0
        );
    }

    const NO_ECHO_CHILD: &str = "MMRC_NO_ECHO_TEST";

    /// A process ended at a prompt for a secret leaves a terminal that echoes. In a child
    /// process, whose terminal and signals are its own.
    #[test]
    fn a_signal_at_a_secret_gives_the_echo_back() {
        use std::os::fd::{FromRawFd, OwnedFd};
        use std::os::unix::process::ExitStatusExt;
        use std::time::{Duration, Instant};
        for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
            let (mut m, mut s) = (0, 0);
            // SAFETY: openpty fills the two descriptors; the rest may be null.
            let r = unsafe {
                libc::openpty(
                    &mut m,
                    &mut s,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            };
            assert_eq!(r, 0);
            // SAFETY: both were just opened and are owned by nothing else.
            let (_master, slave) = unsafe { (OwnedFd::from_raw_fd(m), OwnedFd::from_raw_fd(s)) };
            let echoes = || {
                // SAFETY: an all-zero termios is valid; tcgetattr fills it.
                let mut t: libc::termios = unsafe { std::mem::zeroed() };
                // SAFETY: as above, of an open terminal.
                assert_eq!(unsafe { libc::tcgetattr(slave.as_raw_fd(), &mut t) }, 0);
                t.c_lflag & libc::ECHO != 0
            };
            assert!(echoes());
            let mut child = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "sys::unix::tests::no_echo_child", "--ignored"])
                .env(NO_ECHO_CHILD, "1")
                .stdin(slave.try_clone().unwrap())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .unwrap();
            let end = Instant::now() + Duration::from_secs(60);
            while echoes() {
                assert!(Instant::now() < end, "the child did not turn the echo off");
                std::thread::sleep(Duration::from_millis(10));
            }
            signal(child.id() as Pid, sig, false);
            assert_eq!(child.wait().unwrap().signal(), Some(sig));
            assert!(echoes(), "after signal {sig}");
        }
    }

    /// Not a test: run by [`a_signal_at_a_secret_gives_the_echo_back`] as a child process.
    #[test]
    #[ignore = "run by a_signal_at_a_secret_gives_the_echo_back"]
    fn no_echo_child() {
        if std::env::var_os(NO_ECHO_CHILD).is_some() {
            // A shell's background job ignores SIGINT, and so would this child of one.
            for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
                // SAFETY: the default disposition, set before any handler.
                unsafe { libc::signal(sig, libc::SIG_DFL) };
            }
            without_echo(|| std::thread::sleep(std::time::Duration::from_secs(120)));
        }
    }
}
