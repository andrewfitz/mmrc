//! What a native build-script trampoline does when cargo runs it, in std and libc only:
//! shared by mmrc ([`super::by_name`]: a trampoline that is a clone of mmrc) and the small
//! `mmrc-trampoline` binary (`src/bin/mmrc-trampoline.rs`), which is what a trampoline is
//! cloned from when it is installed beside mmrc (macOS checks every new executable file on
//! its first exec, at a cost that grows with its size, and every trampoline is a new file run
//! once).
//!
//! The trampoline runs `<its mmrc> <real> <args>` ([`installed_by`], [`real_beside`]): the
//! wrapper takes that for `mmrc build-script` ([`is_real_script`]), the same call the shell
//! trampoline makes. Without that mmrc (or the mark), the real one directly, as cargo would.
//! The environment is passed on unchanged (cargo's `DYLD_*` and `PWD` among it).
//!
//! The mark is the mmrc's path: an extended attribute on macOS ([`MARK`]), an alternate data
//! stream of the file on Windows ([`MARK_STREAM`]), the file's last bytes elsewhere (not every
//! Linux file system takes extended attributes). Windows has no `exec`: the trampoline runs
//! what it calls, waits, and exits with its code.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

/// `<out>` + this suffix: where the real build script binary goes.
pub const REAL_SUFFIX: &str = ".mmrc-real";

/// Whether `p` names a real build script moved aside ([`REAL_SUFFIX`]): `mmrc <p> [args]`
/// is a trampoline's call, run as `mmrc build-script <p> [args]`.
pub fn is_real_script(p: &Path) -> bool {
    p.file_name()
        .is_some_and(|n| n.as_encoded_bytes().ends_with(REAL_SUFFIX.as_bytes()))
}

/// `<out>` + [`REAL_SUFFIX`].
pub fn real_path(out: &Path) -> PathBuf {
    let mut p = out.as_os_str().to_owned();
    p.push(REAL_SUFFIX);
    PathBuf::from(p)
}

/// The extended attribute marking a native trampoline; its value is the path of the mmrc
/// that installed it, which the trampoline runs.
#[cfg(target_os = "macos")]
pub const MARK: &std::ffi::CStr = c"dev.mmrc.trampoline";

/// The alternate data stream of a native trampoline on Windows that holds the path of the mmrc
/// that installed it (UTF-8).
#[cfg(windows)]
pub const MARK_STREAM: &str = "mmrc.trampoline";

/// `p`'s mark stream ([`MARK_STREAM`]) as a path of its own.
#[cfg(windows)]
pub fn mark_path(p: &Path) -> PathBuf {
    let mut s = p.as_os_str().to_owned();
    s.push(":");
    s.push(MARK_STREAM);
    PathBuf::from(s)
}

/// The mmrc a native trampoline at `p` runs ([`MARK`], [`MARK_STREAM`]); `None`: `p` is none.
pub fn installed_by(p: &Path) -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::ffi::OsStringExt;
        let path = std::ffi::CString::new(p.as_os_str().as_encoded_bytes()).ok()?;
        let mut buf = vec![0u8; libc::PATH_MAX as usize];
        // SAFETY: both names are NUL-terminated; `buf` has the length given.
        let n = unsafe {
            libc::getxattr(
                path.as_ptr(),
                MARK.as_ptr(),
                buf.as_mut_ptr().cast(),
                buf.len(),
                0,
                0,
            )
        };
        let n = usize::try_from(n).ok().filter(|&n| n > 0)?;
        buf.truncate(n);
        Some(PathBuf::from(OsString::from_vec(buf)))
    }
    #[cfg(windows)]
    {
        let v = std::fs::read(mark_path(p)).ok()?;
        let s = String::from_utf8(v).ok().filter(|s| !s.is_empty())?;
        Some(PathBuf::from(s))
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        trailer(p)
    }
}

/// The last bytes of a native trampoline elsewhere (a program may have anything behind it):
/// the path of the mmrc that installed it, its length (4 bytes, little-endian), and this.
#[cfg(any(test, not(any(target_os = "macos", windows))))]
const TRAILER: &[u8; 16] = b"mmrc.trampoline\n";

/// The bytes that mark a file they are appended to as a native trampoline of `mmrc`.
#[cfg(any(test, not(any(target_os = "macos", windows))))]
pub fn trailer_for(mmrc: &Path) -> Vec<u8> {
    let mut v = mmrc.as_os_str().as_encoded_bytes().to_vec();
    let len = v.len() as u32;
    v.extend_from_slice(&len.to_le_bytes());
    v.extend_from_slice(TRAILER);
    v
}

/// The mmrc a file that ends in [`trailer_for`] names.
#[cfg(any(test, not(any(target_os = "macos", windows))))]
fn trailer(p: &Path) -> Option<PathBuf> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(p).ok()?;
    let mut end = [0u8; 4 + TRAILER.len()];
    f.seek(SeekFrom::End(-(end.len() as i64))).ok()?;
    f.read_exact(&mut end).ok()?;
    let (len, mark) = end.split_at(4);
    if mark != TRAILER {
        return None;
    }
    let len = u32::from_le_bytes(len.try_into().ok()?);
    if len == 0 || len > 1 << 16 {
        return None;
    }
    f.seek(SeekFrom::End(-(end.len() as i64) - i64::from(len)))
        .ok()?;
    let mut path = vec![0u8; len as usize];
    f.read_exact(&mut path).ok()?;
    // SAFETY: the encoded bytes of the path this same mmrc wrote on this same platform.
    Some(PathBuf::from(unsafe {
        OsString::from_encoded_bytes_unchecked(path)
    }))
}

/// The real build script the trampoline at `me` stands for: `<me>.mmrc-real`; else (cargo
/// ran its link of another name, `build-script-build`) the `<t>.mmrc-real` beside it whose
/// `<t>` is the same file as `me`, else the only `*.mmrc-real` there.
pub fn real_beside(me: &Path) -> Option<PathBuf> {
    let direct = real_path(me);
    if direct.is_file() {
        return Some(direct);
    }
    let dir = me.parent().filter(|d| !d.as_os_str().is_empty());
    let id = |p: &Path| file_id(p);
    let mine = id(me);
    let mut reals = Vec::new();
    for e in std::fs::read_dir(dir.unwrap_or(Path::new(".")))
        .ok()?
        .flatten()
    {
        let p = e.path();
        if !is_real_script(&p) || !p.is_file() {
            continue;
        }
        let n = p.as_os_str().as_encoded_bytes();
        // SAFETY: cut before an ASCII suffix, so still a valid encoding.
        let t = Path::new(unsafe {
            OsStr::from_encoded_bytes_unchecked(&n[..n.len() - REAL_SUFFIX.len()])
        });
        if mine.is_some() && id(t) == mine {
            return Some(p);
        }
        reals.push(p);
    }
    if reals.len() == 1 { reals.pop() } else { None }
}

/// A file's identity through symlinks: (device, inode); on Windows the volume serial number
/// and file index.
fn file_id(p: &Path) -> Option<(u64, u64)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(p).ok().map(|m| (m.dev(), m.ino()))
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, FILE_FLAG_BACKUP_SEMANTICS, GetFileInformationByHandle,
        };
        let f = std::fs::OpenOptions::new()
            .access_mode(0)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(p)
            .ok()?;
        // SAFETY: an all-zero struct is valid; the call fills it from a handle `f` keeps open.
        let mut i: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
        let ok = unsafe { GetFileInformationByHandle(f.as_raw_handle() as _, &mut i) };
        (ok != 0).then(|| {
            (
                u64::from(i.dwVolumeSerialNumber),
                (u64::from(i.nFileIndexHigh) << 32) | u64::from(i.nFileIndexLow),
            )
        })
    }
}

/// Run `cmd` in this process's place: `exec` on Unix; on Windows, which has none, run it,
/// wait, and exit with its code. Returns only if it could not be started.
fn replace_with(cmd: &mut std::process::Command) -> std::io::Error {
    #[cfg(unix)]
    {
        std::os::unix::process::CommandExt::exec(cmd)
    }
    #[cfg(windows)]
    {
        match cmd.status() {
            Ok(st) => std::process::exit(st.code().unwrap_or(1)),
            Err(e) => e,
        }
    }
}

/// Replace this process with `program` and `args`, the environment unchanged. Returns only on
/// failure: the exit code a shell gives (127 not found, else 126), after saying why.
pub fn exec(program: &OsStr, args: &[OsString]) -> i32 {
    let err = replace_with(std::process::Command::new(program).args(args));
    eprintln!(
        "mmrc: could not execute `{}`: {err}",
        Path::new(program).display()
    );
    if err.kind() == std::io::ErrorKind::NotFound {
        127
    } else {
        126
    }
}

/// The file of the trampoline run as `argv0`. On Unix, `argv0` when it is a path (cargo runs
/// it by its path, which may be a link of another name), else `current_exe`, the file found on
/// `PATH`. On Windows, `current_exe`: the file Windows ran, with the `.exe` that cargo's
/// `argv0` leaves out.
fn own_path(argv0: &OsStr) -> std::io::Result<PathBuf> {
    if cfg!(unix) && argv0.as_encoded_bytes().contains(&b'/') {
        return Ok(PathBuf::from(argv0));
    }
    std::env::current_exe()
}

/// Run as the trampoline cargo ran as `argv0` with `args`: `<its mmrc> <real> <args>`, or
/// the real one directly. Returns only if nothing could be run: the exit code.
pub fn run(argv0: &OsStr, args: &[OsString]) -> i32 {
    let me = match own_path(argv0) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("mmrc: build script trampoline: where it runs from: {e}");
            return 127;
        }
    };
    let Some(real) = real_beside(&me) else {
        eprintln!(
            "mmrc: {}: the real build script ({}) is missing; `cargo clean` rebuilds it",
            me.display(),
            real_path(&me).display()
        );
        return 127;
    };
    if let Some(mmrc) = installed_by(&me) {
        // Returns only if it can't be run (uninstalled): then the real one.
        let _ = replace_with(std::process::Command::new(mmrc).arg(&real).args(args));
    }
    exec(real.as_os_str(), args)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The mark behind a program names the mmrc; a program without one, or a file too short to
    /// hold one, is no trampoline.
    #[test]
    fn trailer_names_the_mmrc() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("t");
        let mmrc = Path::new("/opt/some dir/mmrc");
        let mut bytes = std::fs::read(std::env::current_exe().unwrap()).unwrap();
        bytes.truncate(4096);
        for (file, want) in [
            (bytes.clone(), None),
            (b"x".to_vec(), None),
            (TRAILER.to_vec(), None),
            ([&bytes[..], &trailer_for(mmrc)].concat(), Some(mmrc)),
        ] {
            std::fs::write(&p, file).unwrap();
            assert_eq!(trailer(&p).as_deref(), want);
        }
    }

    #[test]
    fn own_path_is_the_file_run() {
        let exe = std::env::current_exe().unwrap();
        assert_eq!(own_path(OsStr::new("build_script_build")).unwrap(), exe);
        if cfg!(windows) {
            let named = OsStr::new(r"C:\t\build\x/0123\out\build_script_build");
            assert_eq!(own_path(named).unwrap(), exe);
        } else {
            let named = OsStr::new("/t/build/x/0123/build-script-build");
            assert_eq!(own_path(named).unwrap(), Path::new(named));
        }
    }
}
