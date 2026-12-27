//! Filesystem helpers shared by the store, the pool and the CLI.

use std::io;
use std::path::Path;

/// Write `<dir>/<name>`, a marker that mmrc made `dir` (`what`, then `dir`'s own device and
/// inode): [`dir_marker_matches`] accepts it only in that same dir, so a marker copied
/// elsewhere (`cp -r`, a restore) does not count.
pub fn write_dir_marker(dir: &Path, name: &str, what: &str) -> io::Result<()> {
    let (dev, ino) = dir_identity(dir)?;
    std::fs::write(dir.join(name), format!("{what}\ndev={dev}\nino={ino}\n"))
}

/// `dir`'s device and inode (Windows: volume serial number and file index), not following a
/// symlink.
pub(crate) fn dir_identity(dir: &Path) -> io::Result<(u64, u64)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let m = std::fs::symlink_metadata(dir)?;
        Ok((m.dev(), m.ino()))
    }
    #[cfg(windows)]
    {
        if std::fs::symlink_metadata(dir)?.file_type().is_symlink() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "a symlink"));
        }
        crate::sys::fs::file_id(dir)
    }
}

/// Whether `<dir>/<name>` is a marker [`write_dir_marker`] wrote for this very dir.
pub fn dir_marker_matches(dir: &Path, name: &str) -> bool {
    let (Ok(m), Ok((dev, ino)), Ok(text)) = (
        std::fs::symlink_metadata(dir),
        dir_identity(dir),
        std::fs::read_to_string(dir.join(name)),
    ) else {
        return false;
    };
    let field = |k: &str| {
        text.lines()
            .find_map(|l| l.strip_prefix(k))
            .and_then(|v| v.trim().parse::<u64>().ok())
    };
    m.is_dir() && field("dev=") == Some(dev) && field("ino=") == Some(ino)
}

/// This user's home: `HOME`, else the password database's (`getpwuid_r`), else `/`.
pub fn home_dir() -> std::path::PathBuf {
    if let Some(h) = std::env::var_os("HOME").filter(|h| !h.is_empty()) {
        return h.into();
    }
    passwd_home().unwrap_or_else(|| "/".into())
}

/// The home dir cargo and rustup put theirs in, by the environment `get` reads: on Windows
/// `USERPROFILE`, whatever `HOME` says (Cygwin and some companies set it elsewhere); `HOME` on the
/// others, and there without a `USERPROFILE`.
pub fn cargos_home<T: AsRef<std::ffi::OsStr>>(
    get: impl Fn(&str) -> Option<T>,
) -> Option<std::path::PathBuf> {
    cargos_home_on(cfg!(windows), get)
}

fn cargos_home_on<T: AsRef<std::ffi::OsStr>>(
    windows: bool,
    get: impl Fn(&str) -> Option<T>,
) -> Option<std::path::PathBuf> {
    let vars: &[&str] = if windows {
        &["USERPROFILE", "HOME"]
    } else {
        &["HOME"]
    };
    (vars.iter())
        .filter_map(|v| get(v))
        .find(|h| !h.as_ref().is_empty())
        .map(|h| h.as_ref().into())
}

/// The home dir of this user in the password database (Windows: the profile dir).
pub(crate) fn passwd_home() -> Option<std::path::PathBuf> {
    crate::sys::passwd_home()
}

/// Total size of the files under `p` (0 if it can't be read; unreadable entries count 0).
/// Symlinks are not followed: one counts its own size, as removing it frees.
pub fn dir_size(p: &Path) -> u64 {
    // A few calls read a dir's files' sizes there, where others take a call for each.
    #[cfg(target_os = "macos")]
    if let Ok(all) = crate::sys::fs::list(p) {
        return (all.into_iter())
            .map(|e| match e.stamp {
                Some(s) => s.size,
                None if e.kind == crate::sys::fs::Kind::Dir => dir_size(&p.join(e.name)),
                None => std::fs::symlink_metadata(p.join(e.name)).map_or(0, |m| m.len()),
            })
            .sum();
    }
    let Ok(rd) = std::fs::read_dir(p) else {
        return 0;
    };
    rd.flatten()
        .map(|e| match e.file_type() {
            Ok(t) if t.is_dir() => dir_size(&e.path()),
            // `DirEntry::metadata` does not follow a symlink.
            Ok(_) => e.metadata().map_or(0, |m| m.len()),
            Err(_) => 0,
        })
        .sum()
}

/// Copy-on-write clone of `src` to a new file `dst` (`clonefile` on macOS, the `FICLONE` ioctl
/// on Linux), without a plain-copy fallback. An error if the filesystem can't clone; `NotFound`
/// on every OS if `src` is missing.
pub fn clone_file_raw(src: &Path, dst: &Path) -> io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        use crate::sys::fs::OsStrExt;
        use std::ffi::CString;
        let s = CString::new(src.as_os_str().as_bytes()).map_err(io::Error::other)?;
        let d = CString::new(dst.as_os_str().as_bytes()).map_err(io::Error::other)?;
        // SAFETY: both pointers are valid NUL-terminated strings for the call's duration.
        if unsafe { libc::clonefile(s.as_ptr(), d.as_ptr(), 0) } == 0 {
            return Ok(());
        }
        Err(io::Error::last_os_error())
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::io::AsRawFd;
        // libc encodes `_IOW(0x94, 9, int)` per architecture (powerpc, mips and sparc differ).
        let sf = std::fs::File::open(src)?;
        let df = std::fs::File::create(dst)?;
        // SAFETY: both fds are open for the duration of the call.
        if unsafe { libc::ioctl(df.as_raw_fd(), libc::FICLONE as _, sf.as_raw_fd()) } == 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        drop(df);
        let _ = std::fs::remove_file(dst);
        Err(err)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = dst;
        std::fs::metadata(src)?;
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A marker counts only in the dir it was written for.
    #[test]
    fn dir_marker_counts_only_in_its_own_dir() {
        let td = tempfile::tempdir().unwrap();
        let a = td.path().join("a");
        let b = td.path().join("b");
        std::fs::create_dir(&a).unwrap();
        std::fs::create_dir(&b).unwrap();
        assert!(!dir_marker_matches(&a, ".m"));
        write_dir_marker(&a, ".m", "mmrc").unwrap();
        assert!(dir_marker_matches(&a, ".m"));
        std::fs::copy(a.join(".m"), b.join(".m")).unwrap();
        assert!(!dir_marker_matches(&b, ".m"), "a copied marker");
    }

    /// Cargo's own rule: `USERPROFILE` alone counts on Windows, `HOME` elsewhere.
    #[test]
    fn cargos_home_is_the_profile_on_windows() {
        let both = |k: &str| match k {
            "HOME" => Some("/cygwin/home/u"),
            "USERPROFILE" => Some("/profiles/u"),
            _ => None,
        };
        let home = |k: &str| both(k).filter(|_| k == "HOME");
        assert_eq!(cargos_home_on(true, both), Some("/profiles/u".into()));
        assert_eq!(cargos_home_on(true, home), Some("/cygwin/home/u".into()));
        assert_eq!(cargos_home_on(false, both), Some("/cygwin/home/u".into()));
        assert_eq!(cargos_home_on(false, |_| Some("")), None);
    }

    /// The password database knows this uid's home (used when HOME is unset).
    #[test]
    fn passwd_home_is_known() {
        let h = passwd_home().expect("this uid has a home");
        assert!(h.is_absolute(), "{h:?}");
    }

    #[cfg(unix)]
    #[test]
    fn dir_size_counts_files_recursively() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join("a/b")).unwrap();
        std::fs::write(d.path().join("x"), b"123").unwrap();
        std::fs::write(d.path().join("a/b/y"), b"4567").unwrap();
        assert_eq!(dir_size(d.path()), 7);
        assert_eq!(dir_size(&d.path().join("missing")), 0);
        // A symlink counts its own size (its target's path), never its target's.
        crate::sys::fs::symlink("a/b/y", d.path().join("l")).unwrap();
        crate::sys::fs::symlink("a", d.path().join("dir-link")).unwrap();
        assert_eq!(dir_size(d.path()), 7 + 5 + 1);
    }

    #[test]
    fn raw_clone_copies_or_fails_cleanly() {
        let d = tempfile::tempdir().unwrap();
        let (src, dst) = (d.path().join("src"), d.path().join("dst"));
        std::fs::write(&src, b"clone me").unwrap();
        // APFS / btrfs / XFS clone; other filesystems refuse, leaving nothing behind.
        match clone_file_raw(&src, &dst) {
            Ok(()) => assert_eq!(std::fs::read(&dst).unwrap(), b"clone me"),
            Err(_) => assert!(!dst.exists()),
        }
        assert!(clone_file_raw(&d.path().join("missing"), &d.path().join("x")).is_err());
    }
}
