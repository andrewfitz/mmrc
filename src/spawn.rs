//! Spawning long-lived children with nothing but the descriptors they are given.
//!
//! std's `Command` on macOS creates its pipes with `pipe` and then marks them close-on-exec,
//! so a child spawned by another thread in between inherits them. A short-lived child doing
//! that costs nothing much; a long-lived one (an ssh forward, a daemon) holds the write end of
//! another thread's `Command::output()` pipe, whose `read_to_end` then blocks until that child
//! exits (measured on m2). Every long-lived child goes through [`spawn_long_lived`]; short-lived
//! children whose output is read to the end (`rustc -vV`, `xcrun`, `git`) stay on `Command`.

use std::ffi::OsString;
#[cfg(unix)]
use std::fs::File;
use std::io;
#[cfg(unix)]
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
#[cfg(unix)]
use std::os::unix::process::ExitStatusExt;
use std::path::PathBuf;
use std::process::ExitStatus;

#[cfg(windows)]
#[path = "spawn_windows.rs"]
mod windows;
#[cfg(windows)]
use windows::read_both;
#[cfg(windows)]
#[cfg(feature = "test-hooks")]
pub use windows::spawn_inheriting_nothing;
#[cfg(windows)]
pub use windows::{LongChild, RawFd, spawn_long_lived, std_handles_not_inherited};

/// A descriptor handed to a child: a file descriptor (Windows: a handle).
#[cfg(unix)]
pub type OwnedIo = OwnedFd;
/// A descriptor handed to a child: a file descriptor (Windows: a handle).
#[cfg(windows)]
pub type OwnedIo = std::os::windows::io::OwnedHandle;

/// A child to start: program, arguments, its whole environment, and its working directory
/// (`None`: ours).
#[derive(Debug, Clone)]
pub struct Spec {
    pub program: PathBuf,
    pub args: Vec<OsString>,
    pub env: Vec<(OsString, OsString)>,
    pub cwd: Option<PathBuf>,
}

/// One of the child's stdio descriptors.
#[derive(Debug)]
pub enum Io {
    /// `/dev/null`.
    Null,
    /// Ours, at the same number.
    Inherit,
    /// This descriptor (closed in the parent once the child has it).
    Fd(OwnedIo),
    /// A new pipe; the parent's end is in [`LongChild`].
    Pipe,
}

/// A child started by [`spawn_long_lived`]: its pid and the parent's ends of its [`Io::Pipe`]s.
/// Dropping it neither kills nor reaps the child.
#[cfg(unix)]
#[derive(Debug)]
pub struct LongChild {
    pub pid: crate::sys::Pid,
    pub stdin: Option<File>,
    pub stdout: Option<File>,
    pub stderr: Option<File>,
    /// Set once reaped: the pid may belong to another process after that.
    status: Option<ExitStatus>,
}

#[cfg(unix)]
impl LongChild {
    /// The pid, as `std::process::Child::id` gives it.
    pub fn id(&self) -> u32 {
        self.pid as u32
    }

    /// Wait for the child to exit and reap it (once; later calls return the same status).
    pub fn wait(&mut self) -> io::Result<ExitStatus> {
        if let Some(st) = self.status {
            return Ok(st);
        }
        drop(self.stdin.take());
        let mut raw = 0;
        loop {
            // SAFETY: `pid` is our child, not yet reaped; `raw` outlives the call.
            if unsafe { libc::waitpid(self.pid, &mut raw, 0) } == self.pid {
                break;
            }
            let e = io::Error::last_os_error();
            if e.kind() != io::ErrorKind::Interrupted {
                return Err(e);
            }
        }
        let st = ExitStatus::from_raw(raw);
        self.status = Some(st);
        Ok(st)
    }

    /// Reap the child if it has exited.
    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        if let Some(st) = self.status {
            return Ok(Some(st));
        }
        let mut raw = 0;
        // SAFETY: as in `wait`.
        match unsafe { libc::waitpid(self.pid, &mut raw, libc::WNOHANG) } {
            0 => Ok(None),
            p if p == self.pid => {
                let st = ExitStatus::from_raw(raw);
                self.status = Some(st);
                Ok(Some(st))
            }
            _ => Err(io::Error::last_os_error()),
        }
    }

    /// SIGKILL the child, unless it has been reaped already.
    pub fn kill(&mut self) -> io::Result<()> {
        if self.status.is_some() {
            return Ok(());
        }
        // SAFETY: `pid` is our child and not reaped, so it is not another process's pid.
        if unsafe { libc::kill(self.pid, libc::SIGKILL) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

/// Spawn a child that may outlive concurrent `Command::output` calls in other threads. It gets
/// its three stdio fds and `keep` (parent fd → child fd number), nothing else. Darwin:
/// posix_spawn with POSIX_SPAWN_CLOEXEC_DEFAULT, plus POSIX_SPAWN_SETSID when `session`.
/// Linux: our own fork/exec (no std `pre_exec`), whose exec-error pipe sits above every
/// target: the child dup2s its stdio and `keep` into place, then marks every range from 3 up
/// that holds no `keep` target close-on-exec (`close_range` with `CLOSE_RANGE_CLOEXEC`; an
/// `fcntl` sweep on kernels before 5.11), plus `setsid` when `session`.
///
/// SIGPIPE is reset to its default and the signal mask cleared, as `Command` does. A program
/// without a `/` is looked up in our `PATH` on both platforms (not the child's `env`). A
/// program that can't be run is an `Err`. `keep` targets must be distinct and above 2.
#[cfg(unix)]
pub fn spawn_long_lived(
    spec: &Spec,
    stdio: [Io; 3],
    keep: &[(RawFd, RawFd)],
    session: bool,
) -> io::Result<LongChild> {
    let mut targets: Vec<RawFd> = keep.iter().map(|&(_, to)| to).collect();
    targets.sort_unstable();
    let distinct = targets.windows(2).all(|w| w[0] != w[1]);
    if !distinct || targets.first().is_some_and(|&t| t < 3) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "keep targets must be distinct and above 2",
        ));
    }
    // Copies above every target, so no dup2 in the child overwrites a source it still needs.
    let floor = targets.last().map_or(3, |&t| t + 1).max(10);
    let mut parent: [Option<File>; 3] = [None, None, None];
    let mut child_stdio: [Option<OwnedFd>; 3] = [None, None, None];
    for (i, io) in stdio.into_iter().enumerate() {
        child_stdio[i] = match io {
            Io::Null => None,
            Io::Inherit => Some(dup_above(i as RawFd, floor)?),
            Io::Fd(fd) => Some(dup_above(fd.as_raw_fd(), floor)?),
            Io::Pipe => {
                let (r, w) = pipe()?;
                let (ours, theirs) = if i == 0 { (w, r) } else { (r, w) };
                parent[i] = Some(File::from(ours));
                Some(dup_above(theirs.as_raw_fd(), floor)?)
            }
        };
    }
    let mut kept = Vec::with_capacity(keep.len());
    for &(from, to) in keep {
        kept.push((dup_above(from, floor)?, to));
    }
    let pid = platform::spawn(spec, &child_stdio, &kept, session)?;
    #[cfg(target_os = "linux")]
    if PRIORITY.get() == Some(crate::power::JobPriority::Background) {
        // SAFETY: our child; setpriority reads no memory of ours.
        unsafe { libc::setpriority(libc::PRIO_PROCESS, pid as libc::id_t, 10) };
    }
    let [stdin, stdout, stderr] = parent;
    Ok(LongChild {
        pid,
        stdin,
        stdout,
        stderr,
        status: None,
    })
}

thread_local! {
    /// The priority children spawned on this thread run at ([`with_priority`]).
    static PRIORITY: std::cell::Cell<Option<crate::power::JobPriority>> =
        const { std::cell::Cell::new(None) };
}

thread_local! {
    /// Children spawned on this thread answer for themselves ([`with_own_identity`]).
    static OWN_IDENTITY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Run `f` with the children [`spawn_long_lived`] spawns on this thread answering for
/// themselves to macOS's privacy checks (Files and Folders, removable volumes). Otherwise the
/// process that started a chain of children answers for all of them: once its file on disk was
/// replaced by an update, its signature no longer matches, and macOS asks the user again
/// although the new program holds the permission. Nothing on other systems.
pub fn with_own_identity<T>(f: impl FnOnce() -> T) -> T {
    let old = OWN_IDENTITY.replace(true);
    let out = f();
    OWN_IDENTITY.set(old);
    out
}

/// Run `f` with the children [`spawn_long_lived`] spawns on this thread at priority `p`
/// (background: macOS's background QoS class, Linux's nice 10; waited: their default).
pub fn with_priority<T>(p: crate::power::JobPriority, f: impl FnOnce() -> T) -> T {
    let old = PRIORITY.replace(Some(p));
    let out = f();
    PRIORITY.set(old);
    out
}

/// Run `spec` to completion through [`spawn_long_lived`] (stdin null), collecting its stdout
/// and stderr: `Command::output` for a child that may run long (a remote `rustup toolchain
/// install`) while other threads run commands of their own. Both pipes are read on this thread
/// ([`read_both`]), and a read error is returned, as `Command::output` does.
pub fn output(spec: &Spec) -> io::Result<std::process::Output> {
    output_from(spec, Io::Null)
}

/// [`output`] with `stdin` as the child's stdin.
pub fn output_from(spec: &Spec, stdin: Io) -> io::Result<std::process::Output> {
    let mut child = spawn_long_lived(spec, [stdin, Io::Pipe, Io::Pipe], &[], false)?;
    // On an error both ends are closed: the child ends on its next write, and is reaped.
    let read = read_both(child.stdout.take(), child.stderr.take());
    let status = child.wait()?;
    let (stdout, stderr) = read?;
    Ok(std::process::Output {
        status,
        stdout,
        stderr,
    })
}

/// [`output`] for a child that must not hold us up: one still running after `limit` is killed,
/// and the result is an [`io::ErrorKind::TimedOut`] error.
pub fn output_within(spec: &Spec, limit: std::time::Duration) -> io::Result<std::process::Output> {
    collect_within(spec, limit, false)
}

/// [`output_within`] in a session of its own: at the limit the child is killed with what it
/// started, and none of them can wait on the terminal.
pub fn session_output_within(
    spec: &Spec,
    limit: std::time::Duration,
) -> io::Result<std::process::Output> {
    collect_within(spec, limit, true)
}

fn collect_within(
    spec: &Spec,
    limit: std::time::Duration,
    session: bool,
) -> io::Result<std::process::Output> {
    let end = std::time::Instant::now() + limit;
    let mut child = spawn_long_lived(spec, [Io::Null, Io::Pipe, Io::Pipe], &[], session)?;
    let (stdout, stderr) = (child.stdout.take(), child.stderr.take());
    // Read on a thread of its own: a grandchild may hold the pipes after the child is gone.
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || tx.send(read_both(stdout, stderr)));
    let read = rx.recv_timeout(limit);
    let status = ended_by(&mut child, end)?;
    let (Some(status), Ok(read)) = (status, read) else {
        #[cfg(unix)]
        if session && status.is_none() {
            crate::sys::signal(child.id() as crate::sys::Pid, libc::SIGKILL, true);
        }
        let _ = child.kill();
        let _ = child.wait();
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            format!(
                "{} did not end within {} s",
                spec.program.display(),
                limit.as_secs()
            ),
        ));
    };
    let (stdout, stderr) = read?;
    Ok(std::process::Output {
        status,
        stdout,
        stderr,
    })
}

/// `child`'s status once it has exited, `None` if it still runs at `end`.
fn ended_by(child: &mut LongChild, end: std::time::Instant) -> io::Result<Option<ExitStatus>> {
    loop {
        match child.try_wait()? {
            Some(st) => return Ok(Some(st)),
            None if std::time::Instant::now() >= end => return Ok(None),
            None => std::thread::sleep(std::time::Duration::from_millis(5)),
        }
    }
}

/// Read `out` and `err` to their ends, whichever has data first (`poll`), so that a child
/// filling one pipe never blocks while we wait on the other.
#[cfg(unix)]
fn read_both(out: Option<File>, err: Option<File>) -> io::Result<(Vec<u8>, Vec<u8>)> {
    use std::io::Read;
    let mut pipes = [out, err];
    let mut bufs = [Vec::new(), Vec::new()];
    let mut chunk = vec![0u8; 64 * 1024];
    loop {
        let open: Vec<usize> = (0..2).filter(|&i| pipes[i].is_some()).collect();
        let mut fds: Vec<libc::pollfd> = open
            .iter()
            .filter_map(|&i| pipes[i].as_ref())
            .map(|f| libc::pollfd {
                fd: f.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            })
            .collect();
        if fds.is_empty() {
            let [o, e] = bufs;
            return Ok((o, e));
        }
        // SAFETY: `fds` is a valid array of `fds.len()` entries for the duration of the call.
        if unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, -1) } < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(e);
        }
        for (pfd, &i) in fds.iter().zip(&open) {
            if pfd.revents == 0 {
                continue;
            }
            let Some(f) = pipes[i].as_mut() else { continue };
            match f.read(&mut chunk) {
                Ok(0) => pipes[i] = None,
                Ok(n) => bufs[i].extend_from_slice(&chunk[..n]),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
    }
}

/// A close-on-exec copy of `fd` numbered at least `floor`.
#[cfg(unix)]
fn dup_above(fd: RawFd, floor: RawFd) -> io::Result<OwnedFd> {
    // SAFETY: F_DUPFD_CLOEXEC returns a new descriptor, which we then own.
    let new = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, floor) };
    if new < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { OwnedFd::from_raw_fd(new) })
}

/// A pipe (read end, write end), both close-on-exec. On macOS there is no `pipe2`: between
/// `pipe` and the `fcntl`s a `Command` spawned by another thread may inherit them; our own
/// child never does (it gets only what it is given).
#[cfg(unix)]
fn pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0; 2];
    #[cfg(target_os = "macos")]
    {
        // SAFETY: pipe writes two descriptors into `fds`, which we then own.
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let (r, w) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
        for fd in [&r, &w] {
            // SAFETY: fcntl on descriptors we own.
            if unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) } != 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok((r, w))
    }
    #[cfg(not(target_os = "macos"))]
    {
        // SAFETY: pipe2 writes two descriptors into `fds`, which we then own.
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use super::Spec;
    use crate::sys::fs::OsStrExt;
    use std::ffi::CString;
    use std::io;
    use std::os::fd::{AsRawFd, OwnedFd, RawFd};

    /// <spawn.h>; the libc crate lacks it for Darwin.
    const POSIX_SPAWN_SETSID: libc::c_short = 0x0400;

    fn cstr(b: &[u8]) -> io::Result<CString> {
        CString::new(b).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))
    }

    fn check(rc: libc::c_int) -> io::Result<()> {
        if rc == 0 {
            Ok(())
        } else {
            Err(io::Error::from_raw_os_error(rc))
        }
    }

    type SetDisclaim =
        unsafe extern "C" fn(*mut libc::posix_spawnattr_t, libc::c_int) -> libc::c_int;

    /// `responsibility_spawnattrs_setdisclaim`: in no header, but in libSystem since 10.14
    /// (browsers and debuggers use it), so it is looked up. `None` where it is missing.
    fn set_disclaim() -> Option<SetDisclaim> {
        // SAFETY: the name is NUL-terminated; dlsym only looks it up.
        let p = unsafe {
            libc::dlsym(
                libc::RTLD_DEFAULT,
                c"responsibility_spawnattrs_setdisclaim".as_ptr(),
            )
        };
        // SAFETY: a function of that name has this signature.
        (!p.is_null()).then(|| unsafe { std::mem::transmute::<*mut libc::c_void, SetDisclaim>(p) })
    }

    /// `posix_spawn` with `POSIX_SPAWN_CLOEXEC_DEFAULT`: only the descriptors the file actions
    /// name survive. `stdio[i]` `None` is `/dev/null`.
    pub(super) fn spawn(
        spec: &Spec,
        stdio: &[Option<OwnedFd>; 3],
        keep: &[(OwnedFd, RawFd)],
        session: bool,
    ) -> io::Result<crate::sys::Pid> {
        let program = cstr(spec.program.as_os_str().as_bytes())?;
        let search = !spec.program.as_os_str().as_bytes().contains(&b'/');
        let mut argv = vec![program.clone()];
        for a in &spec.args {
            argv.push(cstr(a.as_bytes())?);
        }
        let mut envp = Vec::with_capacity(spec.env.len());
        for (k, v) in &spec.env {
            let mut kv = k.as_bytes().to_vec();
            kv.push(b'=');
            kv.extend_from_slice(v.as_bytes());
            envp.push(cstr(&kv)?);
        }
        let cwd = match &spec.cwd {
            Some(d) => Some(cstr(d.as_os_str().as_bytes())?),
            None => None,
        };
        let mut argv_p: Vec<*mut libc::c_char> =
            argv.iter().map(|c| c.as_ptr().cast_mut()).collect();
        argv_p.push(std::ptr::null_mut());
        let mut envp_p: Vec<*mut libc::c_char> =
            envp.iter().map(|c| c.as_ptr().cast_mut()).collect();
        envp_p.push(std::ptr::null_mut());
        // SAFETY: the attribute, file-action and signal-set objects are initialized before use
        // and destroyed after; every pointer passed (paths, argv, envp) outlives posix_spawn.
        unsafe {
            let mut attr: libc::posix_spawnattr_t = std::ptr::null_mut();
            check(libc::posix_spawnattr_init(&mut attr))?;
            let mut actions: libc::posix_spawn_file_actions_t = std::ptr::null_mut();
            if let Err(e) = check(libc::posix_spawn_file_actions_init(&mut actions)) {
                libc::posix_spawnattr_destroy(&mut attr);
                return Err(e);
            }
            let res = (|| {
                let mut flags = libc::POSIX_SPAWN_CLOEXEC_DEFAULT
                    | libc::POSIX_SPAWN_SETSIGMASK
                    | libc::POSIX_SPAWN_SETSIGDEF;
                if session {
                    flags |= POSIX_SPAWN_SETSID as libc::c_int;
                }
                check(libc::posix_spawnattr_setflags(
                    &mut attr,
                    flags as libc::c_short,
                ))?;
                // The spawn attribute only clamps a child down (utility or background).
                if super::PRIORITY.get() == Some(crate::power::JobPriority::Background) {
                    check(libc::posix_spawnattr_set_qos_class_np(
                        &mut attr,
                        libc::qos_class_t::QOS_CLASS_BACKGROUND,
                    ))?;
                }
                // Without it the child only runs under its parent's name: no reason to fail.
                if super::OWN_IDENTITY.get()
                    && let Some(set) = set_disclaim()
                {
                    let _ = set(&mut attr, 1);
                }
                let mut set: libc::sigset_t = std::mem::zeroed();
                libc::sigemptyset(&mut set);
                check(libc::posix_spawnattr_setsigmask(&mut attr, &set))?;
                libc::sigaddset(&mut set, libc::SIGPIPE);
                check(libc::posix_spawnattr_setsigdefault(&mut attr, &set))?;
                for (i, fd) in stdio.iter().enumerate() {
                    let to = i as libc::c_int;
                    match fd {
                        Some(fd) => check(libc::posix_spawn_file_actions_adddup2(
                            &mut actions,
                            fd.as_raw_fd(),
                            to,
                        ))?,
                        None => check(libc::posix_spawn_file_actions_addopen(
                            &mut actions,
                            to,
                            c"/dev/null".as_ptr(),
                            if to == 0 {
                                libc::O_RDONLY
                            } else {
                                libc::O_WRONLY
                            },
                            0,
                        ))?,
                    }
                }
                for (fd, to) in keep {
                    check(libc::posix_spawn_file_actions_adddup2(
                        &mut actions,
                        fd.as_raw_fd(),
                        *to,
                    ))?;
                }
                if let Some(d) = &cwd {
                    check(libc::posix_spawn_file_actions_addchdir_np(
                        &mut actions,
                        d.as_ptr(),
                    ))?;
                }
                let mut pid: crate::sys::Pid = 0;
                let spawn = if search {
                    libc::posix_spawnp
                } else {
                    libc::posix_spawn
                };
                check(spawn(
                    &mut pid,
                    program.as_ptr(),
                    &actions,
                    &attr,
                    argv_p.as_ptr(),
                    envp_p.as_ptr(),
                ))?;
                Ok(pid)
            })();
            libc::posix_spawn_file_actions_destroy(&mut actions);
            libc::posix_spawnattr_destroy(&mut attr);
            res
        }
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
use forked as platform;

#[cfg(all(unix, any(not(target_os = "macos"), test)))]
mod forked {
    use super::{Spec, dup_above, pipe};
    use crate::sys::fs::OsStrExt;
    use std::ffi::{CString, OsStr};
    use std::fs::File;
    use std::io::{self, Read};
    use std::os::fd::{AsRawFd, OwnedFd, RawFd};
    use std::path::{Path, PathBuf};

    fn cstr(b: &[u8]) -> io::Result<CString> {
        CString::new(b).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))
    }

    /// The fallback sweep's bound, for kernels without `CLOSE_RANGE_CLOEXEC` (before 5.11),
    /// read before the fork: getrlimit is not async-signal-safe.
    fn max_fd() -> libc::c_int {
        let mut lim = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: getrlimit only writes the struct we pass.
        let ok = unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut lim) } == 0;
        if ok && lim.rlim_cur != libc::RLIM_INFINITY {
            lim.rlim_cur.min(65536) as libc::c_int
        } else {
            65536
        }
    }

    /// `program` as a path to exec: as given if it has a `/`, else the first executable file
    /// of that name in our `PATH` (as Darwin's `posix_spawnp` looks it up).
    fn resolve(program: &Path) -> io::Result<PathBuf> {
        use crate::sys::fs::PermissionsExt;
        if program.as_os_str().as_bytes().contains(&b'/') {
            return Ok(program.to_path_buf());
        }
        let path = std::env::var_os("PATH").unwrap_or_else(|| "/usr/bin:/bin".into());
        std::env::split_paths(&path)
            .map(|d| d.join(program))
            .find(|p| {
                std::fs::metadata(p)
                    .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            })
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("{} not found in PATH", program.display()),
                )
            })
    }

    /// Mark every descriptor from `first` to `last` close-on-exec. Async-signal-safe.
    unsafe fn cloexec_range(first: libc::c_uint, last: libc::c_uint, max_fd: libc::c_int) {
        #[cfg(target_os = "linux")]
        // SAFETY: a raw syscall on integers.
        if unsafe {
            libc::syscall(
                libc::SYS_close_range,
                first,
                last,
                libc::CLOSE_RANGE_CLOEXEC,
            )
        } == 0
        {
            return;
        }
        let end = (last as i64).min(max_fd as i64 - 1);
        for fd in first as i64..=end {
            let fd = fd as libc::c_int;
            // SAFETY: fcntl on a descriptor number; a closed one just fails.
            unsafe {
                let flags = libc::fcntl(fd, libc::F_GETFD);
                if flags >= 0 {
                    libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC);
                }
            }
        }
    }

    /// fork/exec by hand, with our own exec-error pipe numbered above every target (std's
    /// `Command` puts its pipe wherever the parent has a free number, which a `keep` dup2 can
    /// overwrite: a failed exec then looked like success). The child starts a session if
    /// asked, dup2s stdio and `keep` into place, changes directory, resets SIGPIPE and the
    /// signal mask, marks every other descriptor close-on-exec and execs; a failure at any
    /// step comes back through the pipe as an errno. `stdio[i]` `None` is `/dev/null`.
    pub(super) fn spawn(
        spec: &Spec,
        stdio: &[Option<OwnedFd>; 3],
        keep: &[(OwnedFd, RawFd)],
        session: bool,
    ) -> io::Result<crate::sys::Pid> {
        let path = cstr(resolve(&spec.program)?.as_os_str().as_bytes())?;
        let mut argv = vec![cstr(spec.program.as_os_str().as_bytes())?];
        for a in &spec.args {
            argv.push(cstr(a.as_bytes())?);
        }
        let mut envp = Vec::with_capacity(spec.env.len());
        for (k, v) in &spec.env {
            let mut kv = k.as_bytes().to_vec();
            kv.push(b'=');
            kv.extend_from_slice(v.as_bytes());
            envp.push(cstr(&kv)?);
        }
        let cwd = match &spec.cwd {
            Some(d) => Some(cstr(d.as_os_str().as_bytes())?),
            None => None,
        };
        let mut argv_p: Vec<*const libc::c_char> = argv.iter().map(|c| c.as_ptr()).collect();
        argv_p.push(std::ptr::null());
        let mut envp_p: Vec<*const libc::c_char> = envp.iter().map(|c| c.as_ptr()).collect();
        envp_p.push(std::ptr::null());

        let targets: Vec<RawFd> = keep.iter().map(|(_, to)| *to).collect();
        let floor = targets.iter().copied().max().map_or(3, |t| t + 1).max(10);
        let devnull = dup_above(
            File::options()
                .read(true)
                .write(true)
                .open(OsStr::new("/dev/null"))?
                .as_raw_fd(),
            floor,
        )?;
        let from: Vec<RawFd> = (stdio.iter())
            .map(|fd| fd.as_ref().map_or(devnull.as_raw_fd(), |f| f.as_raw_fd()))
            .collect();
        let moves: Vec<(RawFd, RawFd)> = keep.iter().map(|(f, to)| (f.as_raw_fd(), *to)).collect();
        let mut gaps = targets.clone();
        gaps.sort_unstable();
        let (err_r, low_w) = pipe()?;
        let err_w = dup_above(low_w.as_raw_fd(), floor)?;
        drop(low_w);
        let err_fd = err_w.as_raw_fd();
        let max_fd = max_fd();
        // SAFETY: an all-zero sigset/sigaction is a valid starting value for these calls.
        let mut empty: libc::sigset_t = unsafe { std::mem::zeroed() };
        unsafe { libc::sigemptyset(&mut empty) };
        let mut dfl: libc::sigaction = unsafe { std::mem::zeroed() };
        dfl.sa_sigaction = libc::SIG_DFL;

        // SAFETY: between fork and exec the child makes only async-signal-safe calls (setsid,
        // chdir, sigaction, sigprocmask, fcntl, close_range, execve, write, _exit) on data
        // prepared above; it allocates nothing.
        let pid = unsafe { libc::fork() };
        if pid < 0 {
            return Err(io::Error::last_os_error());
        }
        if pid == 0 {
            unsafe {
                let fail = |_: ()| -> ! {
                    let e = io::Error::last_os_error()
                        .raw_os_error()
                        .unwrap_or(libc::EIO);
                    let b = e.to_ne_bytes();
                    libc::write(err_fd, b.as_ptr().cast(), b.len());
                    libc::_exit(127)
                };
                if session && libc::setsid() < 0 {
                    fail(());
                }
                for (i, &f) in from.iter().enumerate() {
                    if libc::dup2(f, i as RawFd) < 0 {
                        fail(());
                    }
                }
                for &(f, to) in &moves {
                    // dup2 leaves `to` without close-on-exec.
                    if libc::dup2(f, to) < 0 {
                        fail(());
                    }
                }
                if let Some(d) = &cwd
                    && libc::chdir(d.as_ptr()) < 0
                {
                    fail(());
                }
                if libc::sigaction(libc::SIGPIPE, &dfl, std::ptr::null_mut()) < 0
                    || libc::sigprocmask(libc::SIG_SETMASK, &empty, std::ptr::null_mut()) < 0
                {
                    fail(());
                }
                // Every descriptor from 3 up but the kept ones: close-on-exec (the error pipe
                // too, so a successful exec closes it).
                let mut first: libc::c_uint = 3;
                for &t in &gaps {
                    let t = t as libc::c_uint;
                    if first < t {
                        cloexec_range(first, t - 1, max_fd);
                    }
                    first = t + 1;
                }
                cloexec_range(first, libc::c_uint::MAX, max_fd);
                libc::execve(path.as_ptr(), argv_p.as_ptr(), envp_p.as_ptr());
                fail(())
            }
        }
        drop(err_w);
        let mut errno = [0u8; 4];
        let mut got = 0;
        let mut r = File::from(err_r);
        while got < errno.len() {
            match r.read(&mut errno[got..]) {
                Ok(0) => break,
                Ok(n) => got += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        if got == 0 {
            return Ok(pid);
        }
        // The exec failed: reap the child, report its errno.
        let mut st = 0;
        // SAFETY: `pid` is our child, which has exited or is about to.
        while unsafe { libc::waitpid(pid, &mut st, 0) } < 0
            && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted
        {}
        Err(io::Error::from_raw_os_error(i32::from_ne_bytes(errno)))
    }
}

/// [`output_from`], in a session of its own; the child and what it started are killed once it
/// has run for `limit` (`None` then; on Windows the child alone). What it started and is not
/// killed with it may hold its output open for as long as it likes: at the limit that is left
/// unread.
pub fn output_or_kill(
    spec: &Spec,
    stdin: Io,
    limit: std::time::Duration,
) -> io::Result<Option<std::process::Output>> {
    let end = std::time::Instant::now() + limit;
    let mut child = spawn_long_lived(spec, [stdin, Io::Pipe, Io::Pipe], &[], true)?;
    let (out, err) = (child.stdout.take(), child.stderr.take());
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || tx.send(read_both(out, err)));
    // It is reaped only once its output ended, so its pid is no other process's below.
    let ended = match rx.recv_timeout(limit) {
        Ok(read) => ended_by(&mut child, end)?.map(|status| (read, status)),
        Err(_) => None,
    };
    let Some((read, status)) = ended else {
        crate::sys::signal(child.id() as crate::sys::Pid, crate::sys::SIGKILL, true);
        child.wait()?;
        return Ok(None);
    };
    let (stdout, stderr) = read?;
    Ok(Some(std::process::Output {
        status,
        stdout,
        stderr,
    }))
}

#[cfg(all(test, unix))]
mod tests {
    /// A child spawned under either priority runs.
    #[test]
    fn children_run_at_either_priority() {
        use crate::power::JobPriority;
        for p in [JobPriority::Waited, JobPriority::Background] {
            let spec = super::Spec {
                program: "sh".into(),
                args: vec!["-c".into(), "echo ok".into()],
                env: vec![("PATH".into(), "/usr/bin:/bin".into())],
                cwd: None,
            };
            let out = super::with_priority(p, || super::output(&spec)).unwrap();
            assert_eq!(out.stdout, b"ok\n", "{p:?}");
        }
    }
    /// A child spawned under its own identity answers for itself to macOS's privacy checks.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_child_with_its_own_identity_answers_for_itself() {
        // SAFETY: the name is NUL-terminated; dlsym only looks it up.
        let f = unsafe {
            libc::dlsym(
                libc::RTLD_DEFAULT,
                c"responsibility_get_pid_responsible_for_pid".as_ptr(),
            )
        };
        if f.is_null() {
            return;
        }
        // SAFETY: a function of that name has this signature.
        let responsible: unsafe extern "C" fn(libc::pid_t) -> libc::pid_t =
            unsafe { std::mem::transmute(f) };
        let spec = super::Spec {
            program: "/bin/sleep".into(),
            args: vec!["30".into()],
            env: Vec::new(),
            cwd: None,
        };
        let start = || {
            super::spawn_long_lived(
                &spec,
                [super::Io::Null, super::Io::Null, super::Io::Null],
                &[],
                false,
            )
            .unwrap()
        };
        let mut own = super::with_own_identity(start);
        let mut ours = start();
        // SAFETY: both take a pid and read no memory of ours.
        let (of_own, of_ours) = unsafe { (responsible(own.pid), responsible(ours.pid)) };
        for c in [&mut own, &mut ours] {
            let _ = c.kill();
            let _ = c.wait();
        }
        assert_eq!(of_own, own.pid);
        assert_ne!(of_ours, ours.pid);
    }
    use super::*;

    type Raw = fn(&Spec, &[Option<OwnedFd>; 3], &[(OwnedFd, RawFd)], bool) -> io::Result<i32>;

    /// The platform's path, and the fork/exec path (Linux's) wherever these tests run.
    fn paths() -> Vec<(&'static str, Raw)> {
        vec![
            ("fork/exec", forked::spawn as Raw),
            #[cfg(target_os = "macos")]
            ("posix_spawn", platform::spawn as Raw),
        ]
    }

    fn spec(program: &str) -> Spec {
        Spec {
            program: PathBuf::from(program),
            args: Vec::new(),
            env: std::env::vars_os().collect(),
            cwd: None,
        }
    }

    /// A child that never ends is killed at the limit; one that ends gives its output.
    #[test]
    fn output_within_kills_a_hung_child() {
        let sh = |script: &str| Spec {
            args: vec!["-c".into(), script.into()],
            ..spec("/bin/sh")
        };
        let limit = std::time::Duration::from_millis(300);
        let started = std::time::Instant::now();
        let e = output_within(&sh("exec sleep 300"), limit).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::TimedOut, "{e}");
        assert!(started.elapsed() < std::time::Duration::from_secs(60));
        let o = output_within(
            &sh("echo out; echo err >&2; exit 3"),
            std::time::Duration::from_secs(60),
        )
        .unwrap();
        assert_eq!(o.status.code(), Some(3));
        assert_eq!(
            (&o.stdout[..], &o.stderr[..]),
            (&b"out\n"[..], &b"err\n"[..])
        );
    }

    const DETACHES_ENV: &str = "MMRC_SPAWN_TEST_DETACHES";

    /// [`output_or_kill`] returns at its limit, also when what the child started holds its
    /// output open in a session of its own, or the child closed its output and runs on.
    #[test]
    fn output_or_kill_ends_at_its_limit() {
        let mut env: Vec<(OsString, OsString)> = std::env::vars_os().collect();
        env.push((DETACHES_ENV.into(), "1".into()));
        let detaches = Spec {
            program: std::env::current_exe().unwrap(),
            args: ["--exact", "spawn::tests::detaching_child", "--ignored"]
                .map(OsString::from)
                .to_vec(),
            env,
            cwd: None,
        };
        let silent = Spec {
            args: vec!["-c".into(), "exec sleep 60 >/dev/null 2>&1".into()],
            ..spec("/bin/sh")
        };
        for (what, s) in [("detached", detaches), ("silent", silent)] {
            let started = std::time::Instant::now();
            let out = output_or_kill(&s, Io::Null, std::time::Duration::from_secs(3)).unwrap();
            let took = started.elapsed();
            assert!(out.is_none(), "{what}: {out:?}");
            assert!(
                took < std::time::Duration::from_secs(45),
                "{what}: {took:?}"
            );
        }
        let ends = Spec {
            args: vec!["-c".into(), "echo out; echo err >&2; exit 3".into()],
            ..spec("/bin/sh")
        };
        let o = output_or_kill(&ends, Io::Null, std::time::Duration::from_secs(60))
            .unwrap()
            .expect("it ends by itself");
        assert_eq!(o.status.code(), Some(3));
        assert_eq!(
            (&o.stdout[..], &o.stderr[..]),
            (&b"out\n"[..], &b"err\n"[..])
        );
    }

    /// The child of [`output_or_kill_ends_at_its_limit`]: it leaves a process in a session of
    /// its own with its output, and ends.
    #[test]
    #[ignore = "run by output_or_kill_ends_at_its_limit"]
    fn detaching_child() {
        if std::env::var_os(DETACHES_ENV).is_none() {
            return;
        }
        let sleep = Spec {
            args: vec!["60".into()],
            ..spec("/bin/sleep")
        };
        spawn_long_lived(&sleep, [Io::Null, Io::Inherit, Io::Inherit], &[], true).unwrap();
    }

    const LOW_KEEP_ENV: &str = "MMRC_SPAWN_TEST_LOW_KEEP";

    /// A program that can't be run is an error, on every path, even with
    /// `keep` targets 3 to 12, which cover wherever a fork/exec's own exec-error pipe lands.
    /// Run in a child process that has only its stdio, so the low numbers are free.
    #[test]
    fn missing_program_is_an_error() {
        let exe = std::env::current_exe().unwrap();
        let mut env: Vec<(OsString, OsString)> = std::env::vars_os().collect();
        env.push((LOW_KEEP_ENV.into(), "1".into()));
        let child = Spec {
            program: exe,
            args: [
                "--exact",
                "spawn::tests::missing_program_child",
                "--ignored",
            ]
            .map(OsString::from)
            .to_vec(),
            env,
            cwd: None,
        };
        let out = output(&child).unwrap();
        let text = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
        assert!(
            out.status.success() && text(&out.stdout).contains("1 passed"),
            "{}\n{}",
            text(&out.stdout),
            text(&out.stderr)
        );
    }

    /// The child of [`missing_program_is_an_error`].
    #[test]
    #[ignore = "run by missing_program_is_an_error"]
    fn missing_program_child() {
        if std::env::var_os(LOW_KEEP_ENV).is_none() {
            return;
        }
        // Kept well away from 3 and 4, so that those are free when the spawn runs.
        let devnull = dup_above(File::open("/dev/null").unwrap().as_raw_fd(), 20).unwrap();
        for (name, spawn) in paths() {
            for program in ["/nonexistent/mmrc-test", "mmrc-no-such-program"] {
                let keep: Vec<(OwnedFd, RawFd)> = (3..=12)
                    .map(|to| (dup_above(devnull.as_raw_fd(), 20).unwrap(), to))
                    .collect();
                let r = spawn(&spec(program), &[None, None, None], &keep, false);
                let pid = r.as_ref().ok().copied();
                if let Some(pid) = pid {
                    // SAFETY: reaps the child just spawned.
                    unsafe { libc::waitpid(pid, std::ptr::null_mut(), 0) };
                }
                let e = r
                    .err()
                    .unwrap_or_else(|| panic!("{name}: {program} spawned as {pid:?}"));
                assert_eq!(e.kind(), io::ErrorKind::NotFound, "{name}: {program}: {e}");
            }
        }
        // And through the public entry point.
        let e = spawn_long_lived(
            &spec("/nonexistent/x"),
            [Io::Null, Io::Null, Io::Null],
            &[],
            false,
        )
        .unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::NotFound);
    }

    /// `output` collects both pipes whole, also when the child fills each
    /// many times over, alternating, and keeps the child's exit status.
    #[test]
    fn output_collects_both_pipes() {
        let s = Spec {
            program: PathBuf::from("/bin/sh"),
            args: [
                "-c",
                "i=0; while [ $i -lt 400 ]; do \
                 printf '%0512d\\n' $i; printf '%0512d\\n' $i >&2; i=$((i+1)); done; exit 3",
            ]
            .map(OsString::from)
            .to_vec(),
            env: std::env::vars_os().collect(),
            cwd: None,
        };
        let out = output(&s).unwrap();
        assert_eq!(out.status.code(), Some(3));
        let want: String = (0..400).map(|i| format!("{i:0512}\n")).collect();
        assert_eq!(String::from_utf8(out.stdout).unwrap(), want);
        assert_eq!(String::from_utf8(out.stderr).unwrap(), want);
    }

    /// The fork/exec path (Linux's, run here too): the child gets its stdio and the `keep`
    /// targets, in its `cwd`, with only `env`; nothing else the parent holds.
    #[test]
    fn forked_child_gets_only_named_fds() {
        let devnull = File::open("/dev/null").unwrap();
        let held: Vec<OwnedFd> = (0..20)
            .map(|_| {
                // SAFETY: F_DUPFD returns a new descriptor (no close-on-exec) that we own.
                let fd = unsafe { libc::fcntl(devnull.as_raw_fd(), libc::F_DUPFD, 100) };
                assert!(fd >= 100);
                unsafe { OwnedFd::from_raw_fd(fd) }
            })
            .collect();
        let (r, w) = pipe().unwrap();
        let s = Spec {
            program: PathBuf::from("/bin/sh"),
            args: ["-c", "pwd; echo \"$ONLY\"; exec ls /dev/fd"]
                .map(OsString::from)
                .to_vec(),
            env: vec![("ONLY".into(), "yes".into())],
            cwd: Some(PathBuf::from("/")),
        };
        let keep = [(dup_above(devnull.as_raw_fd(), 10).unwrap(), 5)];
        let stdio = [None, Some(dup_above(w.as_raw_fd(), 10).unwrap()), None];
        let pid = forked::spawn(&s, &stdio, &keep, true).unwrap();
        drop((stdio, w));
        let mut text = String::new();
        std::io::Read::read_to_string(&mut File::from(r), &mut text).unwrap();
        let mut status = 0;
        // SAFETY: reaps the child just spawned.
        assert_eq!(unsafe { libc::waitpid(pid, &mut status, 0) }, pid);
        assert_eq!(status, 0, "{text}");
        let mut lines = text.lines();
        assert_eq!(lines.next(), Some("/"));
        assert_eq!(lines.next(), Some("yes"));
        let fds: Vec<i32> = lines
            .flat_map(str::split_whitespace)
            .map(|w| w.parse().unwrap())
            .collect();
        for want in [0, 1, 2, 5] {
            assert!(fds.contains(&want), "{want} missing from {fds:?}");
        }
        assert!(fds.iter().all(|&fd| fd < 100), "leaked: {fds:?}");
        drop(held);
    }
}
