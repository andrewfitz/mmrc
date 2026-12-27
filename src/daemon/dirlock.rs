//! Cargos that wait for another cargo's build dir. A blocked cargo has the dir's lock file open
//! and has asked mmrc for nothing yet, so only the process table knows of it: the scan for
//! compiles outside mmrc ([`super::unmanaged`]) records each cargo with such a file open, and
//! [`waiting`] picks those another build is ahead of.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Instant;

/// The locks cargo takes on a build dir (one of cargo before build dirs, then those since).
#[cfg(unix)]
const LOCKS: [&str; 3] = [".cargo-lock", ".cargo-build-lock", ".cargo-artifact-lock"];

/// A cargo with a build dir's lock file open: it builds there, or waits to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AtLock {
    pub pid: u32,
    /// Its start time: a pid reused is another process.
    pub start: u64,
    /// Its working dir.
    pub dir: PathBuf,
    /// The build dir (the lock's profile dir is in it).
    pub target: PathBuf,
    pub args: Vec<String>,
    /// When it was first seen.
    pub since: Instant,
}

/// Those of `all` that wait: cargos whose units mmrc has not seen (`building` false) with the
/// lock of a build dir open that one it has seen has open too.
pub fn waiting(all: &[AtLock], building: impl Fn(u32) -> bool) -> Vec<&AtLock> {
    let (ahead, rest): (Vec<&AtLock>, Vec<&AtLock>) = all.iter().partition(|c| building(c.pid));
    let taken: HashSet<&Path> = ahead.iter().map(|c| c.target.as_path()).collect();
    rest.into_iter()
        .filter(|c| taken.contains(c.target.as_path()))
        .collect()
}

/// The build dir whose lock file is at `p` (`<dir>/<profile>/.cargo-build-lock`).
#[cfg(unix)]
fn target_of(p: &Path) -> Option<PathBuf> {
    let name = p.file_name()?;
    if !LOCKS.iter().any(|l| name == *l) {
        return None;
    }
    Some(p.parent()?.parent()?.to_path_buf())
}

/// The build dir one of whose lock files process `pid` has open.
#[cfg(unix)]
pub(super) fn at_lock(pid: libc::pid_t) -> Option<PathBuf> {
    open_files(pid).iter().find_map(|p| target_of(p))
}

/// Process `pid` has a build dir's lock file open, or the lease of a pool's slot
/// (`<pool>/slot-<n>.lock`).
#[cfg(unix)]
pub(super) fn at_a_build(pid: libc::pid_t) -> bool {
    let lease = |p: &Path| {
        (p.file_name().and_then(|n| n.to_str()))
            .and_then(|n| n.strip_prefix("slot-")?.strip_suffix(".lock"))
            .is_some_and(|n| n.parse::<usize>().is_ok())
    };
    (open_files(pid).iter()).any(|p| target_of(p).is_some() || lease(p))
}

#[cfg(target_os = "linux")]
fn open_files(pid: libc::pid_t) -> Vec<PathBuf> {
    let Ok(rd) = std::fs::read_dir(format!("/proc/{pid}/fd")) else {
        return Vec::new();
    };
    rd.flatten()
        .filter_map(|e| std::fs::read_link(e.path()).ok())
        .collect()
}

#[cfg(target_os = "macos")]
fn open_files(pid: libc::pid_t) -> Vec<PathBuf> {
    use std::os::unix::ffi::OsStringExt;
    /// `proc_pidfdinfo`'s flavor and answer for a file (`<sys/proc_info.h>`).
    const PROC_PIDFDVNODEPATHINFO: libc::c_int = 2;
    #[repr(C)]
    struct Info {
        /// `struct proc_fileinfo`.
        file: [u64; 3],
        path: libc::vnode_info_path,
    }
    let one = std::mem::size_of::<libc::proc_fdinfo>();
    let mut fds: Vec<libc::proc_fdinfo> = Vec::with_capacity(256);
    let room = (fds.capacity() * one) as libc::c_int;
    // SAFETY: writes at most `room` bytes into the vector's spare room.
    let n =
        unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, fds.as_mut_ptr().cast(), room) };
    let n = usize::try_from(n).unwrap_or(0) / one;
    // SAFETY: the call above filled that many entries, which fit the capacity.
    unsafe { fds.set_len(n.min(fds.capacity())) };
    let size = std::mem::size_of::<Info>() as libc::c_int;
    fds.iter()
        .filter(|f| f.proc_fdtype == libc::PROX_FDTYPE_VNODE as u32)
        .filter_map(|f| {
            // SAFETY: an all-zero Info is valid; proc_pidfdinfo fills at most its size.
            let mut info: Info = unsafe { std::mem::zeroed() };
            let got = unsafe {
                libc::proc_pidfdinfo(
                    pid,
                    f.proc_fd,
                    PROC_PIDFDVNODEPATHINFO,
                    (&mut info as *mut Info).cast(),
                    size,
                )
            };
            if got != size {
                return None;
            }
            let bytes: Vec<u8> = (info.path.vip_path.iter().flatten())
                .take_while(|&&c| c != 0)
                .map(|&c| c as u8)
                .collect();
            Some(PathBuf::from(std::ffi::OsString::from_vec(bytes)))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A cargo waits only behind one that builds in the same dir.
    #[test]
    fn waits_behind_a_build_of_the_same_dir() {
        let at = |pid, target: &str| AtLock {
            pid,
            start: 1,
            dir: "/w/core".into(),
            target: target.into(),
            args: Vec::new(),
            since: Instant::now(),
        };
        let all = [at(1, "/t/a"), at(2, "/t/a"), at(3, "/t/b"), at(4, "/t/a")];
        let pids: Vec<u32> = waiting(&all, |p| p == 1).iter().map(|c| c.pid).collect();
        assert_eq!(pids, [2, 4]);
        assert!(waiting(&all, |_| false).is_empty(), "nobody known ahead");
    }

    #[cfg(unix)]
    #[test]
    fn finds_the_lock_a_process_has_open() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("debug")).unwrap();
        let f = std::fs::File::create(root.join("debug/.cargo-build-lock")).unwrap();
        let me = std::process::id() as libc::pid_t;
        assert!(
            open_files(me)
                .iter()
                .filter_map(|p| target_of(p))
                .any(|t| t == root)
        );
        drop(f);
        assert_eq!(target_of(Path::new("/t/debug/other")), None);
    }
}
