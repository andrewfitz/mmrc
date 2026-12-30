//! Build scripts under admission.
//!
//! After a build script's compile is delivered with exit code 0 (stored, hit, followed or run
//! uncached), the wrapper moves the real binary to `<out>.mmrc-real` and puts a trampoline
//! at `<out>` ([`install_if_safe`]). Cargo runs the trampoline; it runs `mmrc <real>
//! <args>`, which the wrapper routes to [`run_build_script`]: that takes an admission
//! (`Admit(BuildScript)`) and `exec`s the real script with `NUM_JOBS` = the granted tokens and a
//! private jobserver holding `tokens − 1` ([`grant_env`]: a pipe on Unix, a named semaphore on
//! Windows), so its cc, make and cmake children stay within the grant. Without the mmrc binary
//! the trampoline runs the real one directly; every failure runs it as cargo would (through the
//! fallback cap when the daemon can't admit it).
//!
//! On macOS the trampoline is native: a clone of the small `mmrc-trampoline`
//! binary installed beside mmrc, else of mmrc itself, dispatched on its name
//! ([`by_name`]); both run [`native::run`]. macOS strips `DYLD_*` from the environment when it runs `/bin/sh` (and the
//! shell rewrites `PWD`), so a shell trampoline would lose cargo's `DYLD_FALLBACK_LIBRARY_PATH`;
//! mmrc passes the environment on unchanged. On Linux it is a copy of `mmrc-trampoline`
//! ([`install_copied`]): dash and busybox drop every variable whose name is no shell
//! identifier, such as the `cc` crate's `CC_x86_64-unknown-linux-musl`. Where the clone can't
//! be made (a volume without clones), or on Linux without that helper, it is a small shell
//! script ([`script`]); on macOS a binary that loads a non-system dylib is then left as it is
//! ([`needs_dyld`]).
//!
//! What this module rests on:
//! - make 3.81 (macOS's `/usr/bin/make`) understands only `--jobserver-fds=R,W`; with the FIFO
//!   form alone it ran unlimited. So the jobserver is an inherited pipe on Unix.
//! - A build script is any `bin` crate named `build_script_<stem>`: cargo names it after the
//!   `build = "<path>"` file (aws-lc-sys's `builder/main.rs` is `build_script_main`). A bin or
//!   example target of that name is none: cargo sets `CARGO_BIN_NAME` for those
//!   ([`is_build_script`]).
//! - Stored entries hold the real binary (the trampoline goes in only after delivery), so keys
//!   and entries are unchanged.

use crate::args::{CrateType, RustcArgs};
use crate::protocol::{AdmitKind, ScriptRun};
use crate::wrapper::admit::{self, Admission};
use std::ffi::{OsStr, OsString};
use std::io::{self, Write};
#[cfg(unix)]
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub mod native;

pub use native::{REAL_SUFFIX, installed_by, is_real_script, real_beside, real_path};

/// Whether a parsed rustc invocation compiles a build script: a `bin` crate named
/// `build_script_<stem>` that is not a bin or example target. Cargo sets `CARGO_BIN_NAME`
/// (`bin_name`, from the compile's environment) for those, never for a build script; a bin
/// named `build-script-x` is compiled as crate `build_script_x` into an out dir shaped like a
/// build script's, and uplifted: a trampoline there would be the program cargo
/// hands over. A `CARGO_BIN_NAME` of another crate (inherited from an outer cargo) is not
/// this compile's.
pub fn is_build_script(a: &RustcArgs, bin_name: Option<&OsStr>) -> bool {
    let Some(name) = a.crate_name.as_deref() else {
        return false;
    };
    let named = name.starts_with("build_script_") && name.len() > "build_script_".len();
    let bin_target =
        bin_name.is_some_and(|b| b.to_str().is_some_and(|b| b.replace('-', "_") == name));
    named && !bin_target && a.crate_types == [CrateType::Bin]
}

/// The binary a build script's compile writes: `-o`, else `<out-dir>/<crate><extra>` (with
/// `.exe` on Windows).
pub fn output(a: &RustcArgs) -> Option<PathBuf> {
    if let Some(o) = &a.output {
        return Some(a.cwd.join(o));
    }
    let name = a.crate_name.as_deref()?;
    let dir = a.out_dir.as_deref()?;
    Some(a.cwd.join(dir).join(crate::sys::fs::exe_name(&format!(
        "{name}{}",
        a.extra_filename
    ))))
}

/// `s` quoted for `/bin/sh`.
fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// The trampoline: run `mmrc <real>` (the wrapper takes it for `mmrc build-script
/// <real>`: [`is_real_script`]) if `mmrc` is there, else `real`. `real` is looked for
/// beside the trampoline first (`${0%/*}`), so a target dir that was moved or copied runs its
/// own build script; the absolute path is the fallback.
///
/// No subcommand: a mmrc rolled back to a build older than trampolines
/// takes `mmrc <real>`, without arguments as cargo runs build scripts, for an info-only
/// rustc call and execs `real` as it is; `build-script` would be a rustc it can't find.
pub fn script(mmrc: &Path, real: &Path) -> String {
    let rf = sh_quote(&mmrc.to_string_lossy());
    let name = real
        .file_name()
        .map(|n| sh_quote(&n.to_string_lossy()))
        .unwrap_or_default();
    let real = sh_quote(&real.to_string_lossy());
    format!(
        "#!/bin/sh\n\
         # mmrc: this build script runs admitted (the real one is {real}).\n\
         r=\"${{0%/*}}\"/{name}\n\
         [ -x \"$r\" ] || r={real}\n\
         [ -x {rf} ] && exec {rf} \"$r\" \"$@\"\n\
         exec \"$r\" \"$@\"\n"
    )
}

/// Whether the binary at `out` loads a dylib outside `/usr/lib` and `/System`: it may need
/// cargo's `DYLD_FALLBACK_LIBRARY_PATH`, which a `/bin/sh` trampoline loses on macOS.
/// Unreadable: assumed to need it; not Mach-O: loads nothing. Elsewhere than macOS: never.
pub fn needs_dyld(out: &Path) -> bool {
    #[cfg(target_os = "macos")]
    {
        match crate::toolchain::load_commands(out) {
            Ok((loads, _)) => loads
                .iter()
                .any(|l| !(l.starts_with("/usr/lib/") || l.starts_with("/System/"))),
            Err(_) => true,
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = out;
        false
    }
}

/// Put the trampoline at `out` (calling `mmrc`): `out` is renamed to `<out>.mmrc-real`,
/// the trampoline written to a temp file beside it and renamed over `out`. On any failure the
/// real binary is put back at `out`. A trampoline already there (a second delivery) is left.
pub fn install(out: &Path, mmrc: &Path) -> io::Result<()> {
    use crate::sys::fs::OpenOptionsExt;
    let real = real_path(out);
    std::fs::rename(out, &real)?;
    let tmp = {
        let mut p = out.as_os_str().to_owned();
        p.push(format!(".mmrc-tmp-{}", std::process::id()));
        PathBuf::from(p)
    };
    let write = || -> io::Result<()> {
        #[cfg(feature = "test-hooks")]
        if std::env::var_os("MMRC_TEST_TRAMPOLINE_WRITE_FAILS").is_some() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "test hook: the trampoline cannot be written",
            ));
        }
        let _ = std::fs::remove_file(&tmp);
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o755)
            .open(&tmp)?;
        f.write_all(script(mmrc, &real).as_bytes())?;
        drop(f);
        std::fs::rename(&tmp, out)
    };
    write().inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
        let _ = std::fs::rename(&real, out);
    })
}

/// Put a trampoline at `out` unless it is one already (moved to `<out>.mmrc-real`, it
/// would call itself) or a script: whether it was installed. On macOS the native one
/// ([`install_native`]); if that can't be made, the shell one ([`install`]), unless the binary
/// [`needs_dyld`] or a path is not UTF-8. On Linux the native one too ([`install_copied`]), else the shell one. On
/// Windows the native one alone ([`install_windows`]).
pub fn install_if_safe(out: &Path, mmrc: &Path) -> io::Result<bool> {
    let mut head = [0u8; 2];
    let script = std::fs::File::open(out)
        .and_then(|mut f| io::Read::read_exact(&mut f, &mut head))
        .is_ok_and(|()| head == *b"#!");
    if script || installed_by(out).is_some() {
        return Ok(false);
    }
    #[cfg(windows)]
    {
        install_windows(out, mmrc).map(|()| true)
    }
    #[cfg(not(windows))]
    {
        install_unix(out, mmrc)
    }
}

/// [`install_if_safe`] on macOS and Linux.
#[cfg(not(windows))]
fn install_unix(out: &Path, mmrc: &Path) -> io::Result<bool> {
    #[cfg(target_os = "macos")]
    if install_native(out, mmrc).is_ok() {
        return Ok(true);
    }
    // mmrc itself would be a big copy for every build script.
    #[cfg(not(target_os = "macos"))]
    if trampoline_source(mmrc) != mmrc && install_copied(out, mmrc).is_ok() {
        return Ok(true);
    }
    // The script names both files as text: a name that is not UTF-8 would name another one.
    if needs_dyld(out) || out.to_str().is_none() || mmrc.to_str().is_none() {
        return Ok(false);
    }
    install(out, mmrc).map(|()| true)
}

/// Whether `p` is a trampoline: a native one ([`installed_by`]) or the shell one.
pub fn is_trampoline(p: &Path) -> bool {
    const HEAD: &[u8] = b"#!/bin/sh\n# mmrc";
    let mut head = [0u8; HEAD.len()];
    installed_by(p).is_some()
        || std::fs::File::open(p)
            .and_then(|mut f| io::Read::read_exact(&mut f, &mut head))
            .is_ok_and(|()| head == HEAD)
}

/// Whether a file named `name` is a build script cargo runs: `build_script_<stem>[-<hash>]`
/// (rustc's output) or `build-script-<stem>` (cargo's link to it), not a real one moved aside.
fn is_build_script_name(name: &[u8]) -> bool {
    (name.starts_with(b"build_script_") || name.starts_with(b"build-script-"))
        && !name.ends_with(REAL_SUFFIX.as_bytes())
}

/// `mmrc` run as a native trampoline: under a build script's name
/// ([`is_build_script_name`]), as cargo runs it: [`native::run`]. `None`: not such a name.
pub fn by_name(argv0: &OsStr, args: &[OsString]) -> Option<i32> {
    if !is_build_script_name(crate::sys::fs::program_name(argv0)?.as_bytes()) {
        return None;
    }
    Some(native::run(argv0, args))
}

/// The small native trampoline binary, installed beside mmrc (`cargo install` puts it
/// there): what a native trampoline is cloned from ([`native`]).
pub const HELPER: &str = "mmrc-trampoline";

/// What `mmrc`'s native trampolines are cloned from: [`HELPER`] beside it, an executable
/// file; else `mmrc` itself (a build or install without it). macOS checks every new
/// executable file on its first exec, at a cost that grows with its size, and each trampoline
/// is a new file run once: a 7.7 MB mmrc took about 70 ms there, a 450 KB helper about
/// 20 ms.
pub fn trampoline_source(mmrc: &Path) -> PathBuf {
    let helper = mmrc.with_file_name(crate::sys::fs::exe_name(HELPER));
    if crate::sys::fs::is_executable(&helper) {
        helper
    } else {
        mmrc.to_path_buf()
    }
}

/// Put the native trampoline at `out` on Windows: a copy of [`trampoline_source`] (a file of
/// its own, as the mark is the file's), marked with `mmrc`'s path in its stream
/// [`native::MARK_STREAM`] and given `out`'s mtime (cargo's freshness is unchanged). `out`
/// moves to `<out>.mmrc-real` only once the copy is ready; on any failure it is back at
/// `out`.
#[cfg(windows)]
fn install_windows(out: &Path, mmrc: &Path) -> io::Result<()> {
    #[cfg(feature = "test-hooks")]
    if std::env::var_os("MMRC_TEST_TRAMPOLINE_WRITE_FAILS").is_some() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "test hook: the trampoline cannot be written",
        ));
    }
    let real = real_path(out);
    let tmp = {
        let mut p = out.as_os_str().to_owned();
        p.push(format!(".mmrc-tmp-{}", std::process::id()));
        PathBuf::from(p)
    };
    let _ = std::fs::remove_file(&tmp);
    let prepare = || -> io::Result<()> {
        let m = std::fs::metadata(out)?;
        let source = trampoline_source(mmrc);
        std::fs::copy(&source, &tmp).or_else(|e| {
            if source == mmrc {
                return Err(e);
            }
            std::fs::copy(mmrc, &tmp)
        })?;
        let mut p = std::fs::metadata(&tmp)?.permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        if p.readonly() {
            p.set_readonly(false);
            std::fs::set_permissions(&tmp, p)?;
        }
        std::fs::write(
            native::mark_path(&tmp),
            mmrc.as_os_str().to_string_lossy().as_bytes(),
        )?;
        std::fs::File::options()
            .write(true)
            .open(&tmp)?
            .set_modified(m.modified()?)?;
        // Both files were just written: a virus scanner may have either open.
        crate::sys::fs::rename(out, &real)
    };
    prepare().inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })?;
    crate::sys::fs::rename(&tmp, out).inspect_err(|_| {
        let _ = crate::sys::fs::rename(&real, out);
        let _ = std::fs::remove_file(&tmp);
    })
}

/// Put the native trampoline at `out` on Linux: a copy of [`trampoline_source`] (sharing its
/// blocks where the file system can), marked with `mmrc`'s path behind it
/// ([`native::trailer_for`]) and given `out`'s mode and mtime (cargo's freshness is unchanged).
/// `out` moves to `<out>.mmrc-real` only once the copy is ready; on any failure it is back at
/// `out`.
#[cfg(not(any(target_os = "macos", windows)))]
fn install_copied(out: &Path, mmrc: &Path) -> io::Result<()> {
    use crate::sys::fs::PermissionsExt;
    #[cfg(feature = "test-hooks")]
    if std::env::var_os("MMRC_TEST_TRAMPOLINE_WRITE_FAILS").is_some() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "test hook: the trampoline cannot be written",
        ));
    }
    let real = real_path(out);
    let tmp = {
        let mut p = out.as_os_str().to_owned();
        p.push(format!(".mmrc-tmp-{}", std::process::id()));
        PathBuf::from(p)
    };
    let _ = std::fs::remove_file(&tmp);
    let prepare = || -> io::Result<()> {
        let m = std::fs::metadata(out)?;
        std::fs::copy(trampoline_source(mmrc), &tmp)?;
        let mode = m.permissions().mode() | 0o200;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(mode))?;
        let mut f = std::fs::File::options().append(true).open(&tmp)?;
        f.write_all(&native::trailer_for(mmrc))?;
        f.set_modified(m.modified()?)?;
        std::fs::rename(out, &real)
    };
    prepare().inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })?;
    std::fs::rename(&tmp, out).inspect_err(|_| {
        let _ = std::fs::rename(&real, out);
        let _ = std::fs::remove_file(&tmp);
    })
}

/// Put the native trampoline at `out`: a clone of [`trampoline_source`] ([`clone_source`]: a
/// file of its own, so nothing written over `out` reaches it), marked with `mmrc`'s path
/// ([`native::MARK`]) and given `out`'s mode and mtime (cargo's freshness is unchanged). `out`
/// moves to `<out>.mmrc-real` only once the clone is ready; on any failure it is back at
/// `out`.
#[cfg(target_os = "macos")]
fn install_native(out: &Path, mmrc: &Path) -> io::Result<()> {
    use crate::sys::fs::OsStrExt;
    #[cfg(feature = "test-hooks")]
    if std::env::var_os("MMRC_TEST_TRAMPOLINE_WRITE_FAILS").is_some() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "test hook: the trampoline cannot be written",
        ));
    }
    let real = real_path(out);
    let tmp = {
        let mut p = out.as_os_str().to_owned();
        p.push(format!(".mmrc-tmp-{}", std::process::id()));
        PathBuf::from(p)
    };
    let _ = std::fs::remove_file(&tmp);
    let prepare = || -> io::Result<()> {
        let m = std::fs::metadata(out)?;
        clone_source(mmrc, out, &tmp)?;
        // The real binary's mode, writable by us for the mark (a mmrc installed read-only
        // clones read-only).
        use crate::sys::fs::PermissionsExt;
        let mode = m.permissions().mode() | 0o200;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(mode))?;
        let c = std::ffi::CString::new(tmp.as_os_str().as_bytes())?;
        let v = mmrc.as_os_str().as_bytes();
        // SAFETY: NUL-terminated names; `v` has the length given.
        let mark = native::MARK.as_ptr();
        if unsafe { libc::setxattr(c.as_ptr(), mark, v.as_ptr().cast(), v.len(), 0, 0) } != 0 {
            return Err(io::Error::last_os_error());
        }
        std::fs::File::open(&tmp)?.set_modified(m.modified()?)?;
        std::fs::rename(out, &real)
    };
    prepare().inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })?;
    std::fs::rename(&tmp, out).inspect_err(|_| {
        let _ = std::fs::rename(&real, out);
        let _ = std::fs::remove_file(&tmp);
    })
}

/// `clonefile(2)`: `dst` (which must not exist) shares `src`'s blocks, as a file of its own.
#[cfg(target_os = "macos")]
fn clonefile(src: &Path, dst: &Path) -> io::Result<()> {
    use crate::sys::fs::OsStrExt;
    let s = std::ffi::CString::new(src.as_os_str().as_bytes())?;
    let d = std::ffi::CString::new(dst.as_os_str().as_bytes())?;
    // SAFETY: both NUL-terminated.
    if unsafe { libc::clonefile(s.as_ptr(), d.as_ptr(), 0) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Clone [`trampoline_source`] to `tmp` (beside `out`); if the helper can't be, mmrc.
#[cfg(target_os = "macos")]
fn clone_source(mmrc: &Path, out: &Path, tmp: &Path) -> io::Result<()> {
    let source = trampoline_source(mmrc);
    match clone_from(&source, out, tmp) {
        Err(_) if source != mmrc => {
            let _ = std::fs::remove_file(tmp);
            clone_from(mmrc, out, tmp)
        }
        r => r,
    }
}

/// Clone `source` to `tmp` (beside `out`). From another volume, from a copy of it kept in
/// `out`'s target dir ([`copy_for`]): one copy per target dir, never one per build script.
#[cfg(target_os = "macos")]
fn clone_from(source: &Path, out: &Path, tmp: &Path) -> io::Result<()> {
    match clonefile(source, tmp) {
        Err(e) if e.raw_os_error() == Some(libc::EXDEV) => clonefile(&copy_for(source, out)?, tmp),
        r => r,
    }
}

/// The name prefix of `copy_for`'s copies, at the top of a target dir.
pub(crate) const COPY_PREFIX: &str = ".mmrc-trampoline-";

/// A copy of `source` (mmrc, or its [`HELPER`]) in `out`'s target dir (else its dir), named
/// for that file (inode, size, mtime): made once (written aside, then renamed in). Copies of
/// other files there are removed: no trampoline uses one (each is a clone of its own).
#[cfg(target_os = "macos")]
fn copy_for(source: &Path, out: &Path) -> io::Result<PathBuf> {
    use crate::sys::fs::MetadataExt;
    let parent = out.parent().ok_or(io::ErrorKind::NotFound)?;
    let dir = crate::key::target_root(parent).unwrap_or_else(|| parent.to_path_buf());
    let m = std::fs::metadata(source)?;
    let name = format!(
        "{COPY_PREFIX}{:x}-{:x}-{:x}-{:x}",
        m.ino(),
        m.size(),
        m.mtime(),
        m.mtime_nsec()
    );
    let copy = dir.join(&name);
    if copy.is_file() {
        return Ok(copy);
    }
    let part = dir.join(format!("{name}.tmp-{}", std::process::id()));
    std::fs::copy(source, &part)
        .and_then(|_| std::fs::rename(&part, &copy))
        .inspect_err(|_| {
            let _ = std::fs::remove_file(&part);
        })?;
    for e in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
        let n = e.file_name();
        let n = n.to_string_lossy();
        if n.starts_with(COPY_PREFIX) && n != name && !n.contains(".tmp-") {
            let _ = std::fs::remove_file(e.path());
        }
    }
    Ok(copy)
}

/// What keeps a script's jobserver ([`script_jobserver`]) there until it is dropped: the pipe's
/// two ends, which stay open across the `exec`.
#[cfg(unix)]
pub type Held = (OwnedFd, OwnedFd);

/// What keeps a script's jobserver ([`script_jobserver`]) there until it is dropped: the
/// semaphore's handle; `None` for a loan, which the daemon keeps.
#[cfg(windows)]
pub type Held = Option<crate::sys::windows::Handle>;

/// The environment that bounds a build script to `tokens`, and what holds its jobserver until
/// the script ends: `NUM_JOBS` = `tokens`, and `CARGO_MAKEFLAGS` naming a jobserver holding
/// `tokens − 1` (the script itself holds one), as do a `MAKEFLAGS` and `MFLAGS` that ask for
/// jobs ([`bounded_makeflags`]). `loan`: the auth of the
/// script's own loan, which the daemon filled and lends more to; it is the jobserver then,
/// holding what the daemon put in. Without one (or if it can't be opened), one made here.
pub fn grant_env(tokens: u32, loan: Option<&str>) -> io::Result<(Vec<(String, String)>, Held)> {
    let tokens = tokens.max(1);
    let (flags, held) = script_jobserver(tokens, loan)?;
    let env = vec![
        ("NUM_JOBS".to_string(), tokens.to_string()),
        ("CARGO_MAKEFLAGS".to_string(), flags.clone()),
    ]
    .into_iter()
    .chain(["MAKEFLAGS", "MFLAGS"].into_iter().filter_map(|k| {
        let v = bounded_makeflags(&std::env::var(k).ok()?, &flags)?;
        Some((k.to_string(), v))
    }))
    .collect();
    Ok((env, held))
}

/// `current`, a `MAKEFLAGS` cargo hands the script unchanged, with the jobs it asks for (`-jN`,
/// an outer make's jobserver) replaced by the script's jobserver (`flags`), the rest kept.
/// `None`: it asks for none, so it stays. An unset one stays unset: as under cargo, a plain
/// `make` the script runs goes one job at a time, which its makefile may rest on.
fn bounded_makeflags(current: &str, flags: &str) -> Option<String> {
    let jobs = |t: &&str| t.starts_with("-j") || t.starts_with("--job");
    // Behind `--` make lists variables.
    let (opts, vars) = match current.split_once("-- ") {
        Some((o, v)) if o.is_empty() || o.ends_with(' ') => (o, Some(v)),
        _ => (current, None),
    };
    if !opts.split_ascii_whitespace().any(|t| jobs(&t)) {
        return None;
    }
    // The first word may be make's short options without a dash: kept first. A number apart from
    // its option (`-j 8`) goes with it.
    let mut words = opts.split_ascii_whitespace().peekable();
    let mut kept = Vec::new();
    while let Some(t) = words.next() {
        if !jobs(&t) {
            kept.push(t);
        } else if matches!(t, "-j" | "--job" | "--jobs") {
            words.next_if(|n| n.bytes().all(|b| b.is_ascii_digit()));
        }
    }
    let mut out = kept
        .into_iter()
        .chain([flags])
        .collect::<Vec<_>>()
        .join(" ");
    if let Some(v) = vars {
        out.push_str(" -- ");
        out.push_str(v);
    }
    Some(out)
}

/// The make flags naming a script's jobserver, and what holds it: an inheritable pipe holding
/// `tokens − 1` bytes, or the loan's FIFO opened twice. Named both ways:
/// `-j --jobserver-fds=R,W --jobserver-auth=R,W` (make 3.81 reads the first).
#[cfg(unix)]
fn script_jobserver(tokens: u32, loan: Option<&str>) -> io::Result<(String, Held)> {
    use std::os::fd::{AsRawFd, FromRawFd};
    let lent = loan
        .and_then(|a| a.strip_prefix("fifo:"))
        .and_then(|p| open_loan(Path::new(p)).ok());
    let (r, w) = match lent {
        Some(ends) => ends,
        None => {
            let mut p = [0; 2];
            // SAFETY: pipe fills two descriptors (inheritable: no close-on-exec).
            if unsafe { libc::pipe(p.as_mut_ptr()) } != 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: both were just opened, and are owned here alone.
            let (r, w) = unsafe { (OwnedFd::from_raw_fd(p[0]), OwnedFd::from_raw_fd(p[1])) };
            let mut wf = std::fs::File::from(w.try_clone()?);
            wf.write_all(&vec![b'|'; tokens as usize - 1])?;
            (r, w)
        }
    };
    let (rf, wf) = (r.as_raw_fd(), w.as_raw_fd());
    let flags = format!("-j --jobserver-fds={rf},{wf} --jobserver-auth={rf},{wf}");
    Ok((flags, (r, w)))
}

/// The make flags naming a script's jobserver, and what holds it: a named semaphore holding
/// `tokens − 1`, or the loan's. `-j --jobserver-auth=<name>`.
#[cfg(windows)]
fn script_jobserver(tokens: u32, loan: Option<&str>) -> io::Result<(String, Held)> {
    use crate::daemon::jobserver;
    let (name, held) = match loan.filter(|a| jobserver::exists(a)) {
        Some(auth) => (auth.to_string(), None),
        None => {
            let (name, sem) = jobserver::private(tokens as usize - 1)?;
            (name, Some(sem))
        }
    };
    Ok((format!("-j --jobserver-auth={name}"), held))
}

/// The loan FIFO at `path` opened twice, read-write and blocking, both inheritable (no
/// close-on-exec): the jobserver pipe's two ends for a script.
#[cfg(unix)]
fn open_loan(path: &Path) -> io::Result<(OwnedFd, OwnedFd)> {
    use crate::sys::fs::OsStrExt;
    use std::os::fd::FromRawFd;
    let c = std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    let open = || {
        // SAFETY: open on a NUL-terminated path; a FIFO opened read-write never blocks.
        let fd = unsafe { libc::open(c.as_ptr(), libc::O_RDWR | libc::O_NOFOLLOW) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: just opened, owned here alone.
        let f = unsafe { OwnedFd::from_raw_fd(fd) };
        let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
        // SAFETY: fstat on a descriptor we own into a buffer of its size.
        if unsafe { libc::fstat(fd, st.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: fstat filled it.
        let mode = unsafe { st.assume_init() }.st_mode;
        if mode & libc::S_IFMT != libc::S_IFIFO {
            return Err(io::Error::other("a loan that is not a FIFO"));
        }
        Ok(f)
    };
    Ok((open()?, open()?))
}

/// `mmrc build-script <real> [args...]`.
pub fn main(args: &[OsString]) -> i32 {
    let Some((real, rest)) = args.split_first() else {
        eprintln!("usage: mmrc build-script <real build script> [args...]");
        return 2;
    };
    run_build_script(Path::new(real), rest)
}

/// The tokens the fallback cap grants a build script it runs: its one slot.
const CAPPED_TOKENS: u32 = 1;

/// How long a build script that waits for a slot leaves before it asks for a stored run again
/// (the same script of another checkout may have run since); twice as long after each, up to
/// eightfold.
const ASK_AGAIN: Duration = Duration::from_secs(4);

/// How long a build script that others run now leaves before it asks for their result; twice as
/// long after each, up to eightfold.
const ASK_OTHERS: Duration = Duration::from_secs(2);

/// The longest it waits for them before it runs too.
const OTHERS_MAX: Duration = Duration::from_secs(900);

/// A build script with a slot asks once more if it last did longer ago than this.
const ASK_LAST: Duration = Duration::from_secs(1);

/// Run the build script `real` with `args`, admitted: on `Admitted`, with [`grant_env`]; on
/// any failure, as cargo would (through the fallback cap when the daemon can't admit it, bounded
/// to the one token its slot is). A registry or git package's run is first looked up in the
/// store: a stored one is restored instead ([`crate::wrapper::scripts`]); otherwise one the
/// daemon would store asks again while it waits, runs as this process's child, and once it
/// exits 0 it is stored. The target dir it is told of is the user's, not the pool's slot
/// ([`crate::pool::target_dir_asked`]).
/// Returns only if `real` can't be executed, or once a run looked up or stored is done.
pub fn run_build_script(real: &Path, args: &[OsString]) -> i32 {
    let program = real.as_os_str();
    // SAFETY: reached from `main`, before this process starts any thread.
    unsafe { crate::features::forget() };
    for (var, asked) in crate::pool::target_dir_asked(|k| std::env::var_os(k)) {
        // SAFETY: reached from `main`, before this process starts any thread.
        unsafe {
            match asked {
                Some(v) => std::env::set_var(var, v),
                None => std::env::remove_var(var),
            }
        }
    }
    let env: Vec<(String, String)> = std::env::vars_os()
        .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
        .collect();
    crate::wrapper::home::enter_real(&env);
    // SAFETY: as above.
    unsafe { crate::wrapper::home::apply(crate::wrapper::home::script_vars(&env)) };
    if admit::disabled() {
        return admit::exec(program, args, &[]);
    }
    // cargo names the package and the script's OUT_DIR (in the target dir).
    let krate = std::env::var("CARGO_PKG_NAME").unwrap_or_else(|_| "build script".into());
    // Started after our cargo died: run once admitted, it would rewrite its
    // OUT_DIR under a rerun of the build ([`admit::started_orphaned`]).
    if admit::started_orphaned(AdmitKind::BuildScript) {
        eprintln!("mmrc: cargo exited. Not running the build script of {krate}");
        return 1;
    }
    let out_dir = std::env::var_os("OUT_DIR").map(PathBuf::from);
    let target = out_dir.as_deref().and_then(crate::key::target_root);
    let paths = crate::config::paths();
    use crate::wrapper::scripts::{Looked, lookup};
    let mut store = None;
    let waits = admit::watch_cargo(AdmitKind::BuildScript);
    if let Some(run) = crate::wrapper::scripts::run_for(real) {
        let (since, mut pause) = (Instant::now(), ASK_OTHERS);
        let mut looked = lookup(&paths, &run, false);
        while looked == Looked::Wait && since.elapsed() < OTHERS_MAX {
            std::thread::sleep(pause);
            pause = (pause * 2).min(ASK_OTHERS * 8);
            if admit::started_orphaned(AdmitKind::BuildScript) {
                eprintln!("mmrc: cargo exited. Not running the build script of {krate}");
                return 1;
            }
            looked = lookup(&paths, &run, true);
        }
        match looked {
            Looked::Hit => return 0,
            Looked::Miss { store: true } | Looked::Wait => store = Some(run),
            Looked::Miss { store: false } => {}
        }
    }
    // Held until the exec (a fallback slot passes to the script).
    let (mut asked, mut wait) = (Instant::now(), ASK_AGAIN);
    let stored = || {
        let now_stored = |r: &ScriptRun| lookup(&paths, r, true) == Looked::Hit;
        store.as_ref().is_some_and(now_stored)
    };
    let admission = admit::admit_or(AdmitKind::BuildScript, &krate, target, &mut || {
        if asked.elapsed() < wait {
            return false;
        }
        let hit = stored();
        (asked, wait) = (Instant::now(), (wait * 2).min(ASK_AGAIN * 8));
        hit
    });
    let Some(admission) = admission else {
        return 0;
    };
    drop(waits);
    if matches!(admission, Admission::Admitted(_)) && asked.elapsed() >= ASK_LAST && stored() {
        return 0;
    }
    let env = match &admission {
        Admission::Admitted(g) => grant_env(g.tokens, g.jobserver.as_deref().filter(|_| g.lent))
            .map(|(env, held)| (env, Some(held))),
        // Exec'd holding the slot, named in MMRC_FALLBACK_SLOT, so a nested cargo under
        // the script shares it instead of waiting behind it. Bounded to the
        // one token the slot is, as an admitted script is to its grant: with cargo's `-j` each
        // fanned out that many `cc` on one slot.
        Admission::Capped(Some(_)) => {
            grant_env(CAPPED_TOKENS, None).map(|(env, held)| (env, Some(held)))
        }
        // Uncapped (no usable state dir): nothing granted, so cargo's bounds stand.
        Admission::Capped(None) => Ok((Vec::new(), None)),
        Admission::CargoGone => {
            eprintln!("mmrc: cargo exited. Not running the build script of {krate}");
            return 1;
        }
    };
    // With no jobserver to be had, only `NUM_JOBS` bounds it. The jobserver is held across the
    // exec (and while the child runs).
    let (env, _held) = env.unwrap_or_else(|_| {
        let tokens = match &admission {
            Admission::Admitted(g) => g.tokens.max(1),
            _ => CAPPED_TOKENS,
        };
        (vec![("NUM_JOBS".to_string(), tokens.to_string())], None)
    });
    let Some(run) = store else {
        return admit::run(program, args, &env, &admission);
    };
    let fresh = out_dir
        .as_deref()
        .is_some_and(crate::wrapper::scripts::empty_dir);
    let started = Instant::now();
    let (code, stdout) = admit::run_captured(program, args, &env, &admission);
    if code == 0 {
        let ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        crate::wrapper::scripts::store(&paths, run, stdout, ms, fresh);
    }
    code
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::io::Read;

    /// `cmd`'s output, retried while its program is busy (`ETXTBSY`: a child another test
    /// thread forked still holds a just-written file open until its exec).
    fn output_retried(cmd: &mut std::process::Command) -> std::process::Output {
        for _ in 0..200 {
            match cmd.output() {
                #[cfg(unix)]
                Err(e) if e.raw_os_error() == Some(libc::ETXTBSY) => {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                r => return r.unwrap(),
            }
        }
        cmd.output().unwrap()
    }

    fn parsed(argv: &[&str]) -> RustcArgs {
        let argv: Vec<OsString> = argv.iter().map(OsString::from).collect();
        match crate::args::parse(&argv, Path::new("/ws")) {
            crate::args::Parsed::Args(a) => a,
            crate::args::Parsed::Unsupported(why) => panic!("{why:?}"),
        }
    }

    #[test]
    fn build_scripts_recognized_by_name_and_type() {
        let bs_as = |name: &str, ty: &str, bin: Option<&str>| {
            let a = parsed(&[
                "--crate-name",
                name,
                "--crate-type",
                ty,
                "build.rs",
                "--out-dir",
                "/t/out",
            ]);
            is_build_script(&a, bin.map(OsStr::new))
        };
        let bs = |name: &str, ty: &str| bs_as(name, ty, None);
        assert!(bs("build_script_build", "bin"));
        // `build = "builder/main.rs"` (aws-lc-sys).
        assert!(bs("build_script_main", "bin"));
        assert!(!bs("build_script_build", "lib"));
        assert!(!bs("build_script_", "bin"));
        assert!(!bs("app", "bin"));
        // A bin or example target so named (cargo says so in `CARGO_BIN_NAME`).
        assert!(!bs_as("build_script_x", "bin", Some("build-script-x")));
        assert!(!bs_as("build_script_ex", "bin", Some("build_script_ex")));
        // Another crate's, inherited from an outer cargo: this one is a build script still.
        assert!(bs_as("build_script_build", "bin", Some("xtask")));
        let a = parsed(&[
            "--crate-name",
            "build_script_build",
            "--crate-type",
            "bin",
            "build.rs",
            "--out-dir",
            "/t/out",
            "-C",
            "extra-filename=-abc",
        ]);
        assert_eq!(
            output(&a),
            Some(PathBuf::from("/t/out/build_script_build-abc"))
        );
    }

    #[test]
    fn script_runs_mmrc_or_the_real_one() {
        let s = script(Path::new("/x/mm'rc"), Path::new("/t/out/b.mmrc-real"));
        assert!(s.starts_with("#!/bin/sh\n"), "{s}");
        assert!(
            s.contains(
                "r=\"${0%/*}\"/'b.mmrc-real'\n\
                 [ -x \"$r\" ] || r='/t/out/b.mmrc-real'\n\
                 [ -x '/x/mm'\\''rc' ] && exec '/x/mm'\\''rc' \"$r\" \"$@\"\n"
            ),
            "{s}"
        );
        assert!(s.ends_with("exec \"$r\" \"$@\"\n"), "{s}");
    }

    /// A `MAKEFLAGS` of the user's keeps what it says, but for the jobs it asks for; one that
    /// asks for none is left alone.
    #[test]
    fn users_makeflags_are_kept() {
        let ours = "-j --jobserver-auth=7,8";
        let f = |s: &str| bounded_makeflags(s, ours);
        for s in ["", "s", "-s CC=clang", " -- CC=clang -j"] {
            assert_eq!(f(s), None, "{s}");
        }
        assert_eq!(f("-j8").as_deref(), Some(ours));
        assert_eq!(
            f("ks -j8 --jobserver-fds=3,4 --jobserver-auth=3,4 -- CC=clang X=-j").as_deref(),
            Some("ks -j --jobserver-auth=7,8 -- CC=clang X=-j")
        );
        assert_eq!(
            f("--jobs=4 -s").as_deref(),
            Some("-s -j --jobserver-auth=7,8")
        );
        for s in ["-j 8", "--jobs 4", "-j8 -j 2"] {
            assert_eq!(f(s).as_deref(), Some(ours), "{s}");
        }
        assert_eq!(
            f("-j 8 -s -l 4 -- 8=x").as_deref(),
            Some("-s -l 4 -j --jobserver-auth=7,8 -- 8=x")
        );
    }

    #[test]
    fn private_pipe_holds_tokens_minus_one() {
        let (env, (r, w)) = grant_env(3, None).unwrap();
        use std::os::fd::AsRawFd;
        let (rf, wf) = (r.as_raw_fd(), w.as_raw_fd());
        let flags = format!("-j --jobserver-fds={rf},{wf} --jobserver-auth={rf},{wf}");
        assert_eq!(
            env[..2],
            [
                ("NUM_JOBS".to_string(), "3".to_string()),
                ("CARGO_MAKEFLAGS".to_string(), flags),
            ]
        );
        // Inheritable: no close-on-exec.
        // SAFETY: fcntl on descriptors we own.
        assert_eq!(
            unsafe { libc::fcntl(rf, libc::F_GETFD) } & libc::FD_CLOEXEC,
            0
        );
        drop(w);
        let mut bytes = Vec::new();
        std::fs::File::from(r).read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes.len(), 2);
    }

    /// A lent grant's pipe is the loan FIFO itself, opened twice (inheritable), holding what the
    /// daemon put in: nothing is added; a loan that can't be opened falls back to a pipe.
    #[test]
    fn lent_grant_uses_the_loan_fifo() {
        let d = tempfile::tempdir().unwrap();
        let js = crate::daemon::jobserver::Jobserver::create(
            d.path(),
            4,
            std::time::Duration::from_secs(3600),
            std::time::Duration::ZERO,
        )
        .unwrap();
        let loan = js.loan(7, 2).unwrap();
        let auth = loan.auth();
        let (env, (r, w)) = grant_env(3, Some(&auth)).unwrap();
        use std::os::fd::AsRawFd;
        let (rf, wf) = (r.as_raw_fd(), w.as_raw_fd());
        assert_eq!(
            env[1].1,
            format!("-j --jobserver-fds={rf},{wf} --jobserver-auth={rf},{wf}")
        );
        // SAFETY: fcntl on a descriptor we own.
        assert_eq!(
            unsafe { libc::fcntl(rf, libc::F_GETFD) } & libc::FD_CLOEXEC,
            0
        );
        assert_eq!(loan.idle(), 2, "nothing added by the client");
        loan.lend();
        let mut b = [0u8; 3];
        std::fs::File::from(r).read_exact(&mut b).unwrap();
        assert_eq!(loan.idle(), 0, "the script took what the daemon lent");
        drop(w);
        drop(loan);
        let (_, (r, w)) = grant_env(3, Some(&auth)).unwrap();
        drop(w);
        let mut bytes = Vec::new();
        std::fs::File::from(r).read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes.len(), 2, "gone: a pipe of its own");
    }

    #[test]
    fn install_moves_the_real_binary_and_undoes_on_failure() {
        let d = tempfile::tempdir().unwrap();
        let out = d.path().join("build_script_build");
        std::fs::write(&out, b"REAL").unwrap();
        install(&out, Path::new("/rf/mmrc")).unwrap();
        assert_eq!(std::fs::read(real_path(&out)).unwrap(), b"REAL");
        let s = std::fs::read_to_string(&out).unwrap();
        assert_eq!(s, script(Path::new("/rf/mmrc"), &real_path(&out)));
        use crate::sys::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&out).unwrap().permissions().mode() & 0o777,
            0o755
        );
        // A read-only dir: nothing can move; the binary stays.
        let ro = d.path().join("ro");
        std::fs::create_dir(&ro).unwrap();
        let out = ro.join("build_script_build");
        std::fs::write(&out, b"REAL").unwrap();
        std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o555)).unwrap();
        assert!(install(&out, Path::new("/rf/mmrc")).is_err());
        std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(std::fs::read(&out).unwrap(), b"REAL");
        assert!(!real_path(&out).exists());
    }

    /// A target dir moved (or copied) elsewhere still runs its own real build script,
    /// found beside the trampoline; the absolute path is only the fallback.
    #[test]
    fn moved_trampoline_runs_the_real_one_beside_it() {
        use crate::sys::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let a = d.path().join("a");
        std::fs::create_dir(&a).unwrap();
        let out = a.join("build_script_build");
        std::fs::write(&out, "#!/bin/sh\necho A\n").unwrap();
        std::fs::set_permissions(&out, std::fs::Permissions::from_mode(0o755)).unwrap();
        // No mmrc there: the script runs the real one.
        install(&out, &d.path().join("no-mmrc")).unwrap();
        let b = d.path().join("b");
        std::fs::rename(&a, &b).unwrap();
        std::fs::write(
            b.join("build_script_build.mmrc-real"),
            "#!/bin/sh\necho B\n",
        )
        .unwrap();
        let run = |p: &Path| {
            String::from_utf8(output_retried(&mut std::process::Command::new(p)).stdout).unwrap()
        };
        assert_eq!(run(&b.join("build_script_build")), "B\n");
        // Run through a relative `$0` too.
        let o = output_retried(std::process::Command::new("./build_script_build").current_dir(&b));
        assert_eq!(String::from_utf8(o.stdout).unwrap(), "B\n");
        // Nothing beside it: the absolute path recorded at install.
        std::fs::create_dir(&a).unwrap();
        std::fs::write(
            a.join("build_script_build.mmrc-real"),
            "#!/bin/sh\necho A2\n",
        )
        .unwrap();
        std::fs::set_permissions(
            a.join("build_script_build.mmrc-real"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        std::fs::remove_file(b.join("build_script_build.mmrc-real")).unwrap();
        assert_eq!(run(&b.join("build_script_build")), "A2\n");
    }

    /// The trampoline's call works with a mmrc older than trampolines,
    /// which (as wrapper) execs an argless "rustc" it is given as it is, and would take a
    /// subcommand for a rustc it can't find. The new one routes it to `build-script`.
    #[test]
    fn trampoline_survives_a_rolled_back_mmrc() {
        use crate::sys::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let exe = |p: &Path, text: &str| {
            std::fs::write(p, text).unwrap();
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        let old = d.path().join("old-mmrc");
        exe(
            &old,
            "#!/bin/sh\n[ $# -eq 1 ] && case \"$1\" in /*) exec \"$1\";; esac\nexit 99\n",
        );
        let out = d.path().join("build_script_build");
        exe(&out, "#!/bin/sh\necho real\n");
        install(&out, &old).unwrap();
        let o = std::process::Command::new(&out).output().unwrap();
        assert_eq!(String::from_utf8_lossy(&o.stdout), "real\n", "{o:?}");
        assert!(is_real_script(&real_path(&out)));
        assert!(!is_real_script(Path::new("/x/rustc")));
        assert!(!is_real_script(Path::new("/x/build_script_build")));
    }

    /// A trampoline delivered twice is left as it is: moved aside, it would call itself.
    #[test]
    fn trampoline_never_installed_over_itself() {
        let d = tempfile::tempdir().unwrap();
        let out = d.path().join("build_script_build");
        std::fs::write(&out, b"REAL").unwrap();
        assert!(install_if_safe(&out, Path::new("/rf/mmrc")).unwrap());
        let tramp = std::fs::read(&out).unwrap();
        assert!(!install_if_safe(&out, Path::new("/rf/mmrc")).unwrap());
        assert_eq!(std::fs::read(&out).unwrap(), tramp);
        assert_eq!(std::fs::read(real_path(&out)).unwrap(), b"REAL");
    }

    /// No shell trampoline that would name another file than the one meant.
    #[test]
    fn no_shell_trampoline_for_a_path_that_is_not_utf8() {
        use std::os::unix::ffi::OsStrExt;
        let d = tempfile::tempdir().unwrap();
        let out = d.path().join("build_script_build");
        std::fs::write(&out, b"REAL").unwrap();
        let mmrc = Path::new(OsStr::from_bytes(b"/no-such-dir/\xff/mmrc"));
        assert!(!install_if_safe(&out, mmrc).unwrap());
        assert_eq!(std::fs::read(&out).unwrap(), b"REAL");
        assert!(!real_path(&out).exists());
    }

    /// The native trampoline is a clone of mmrc (a file of its own), marked with
    /// mmrc's path, with the real binary's mtime; delivered again it stays as it is.
    #[cfg(target_os = "macos")]
    #[test]
    fn native_trampoline_is_a_marked_clone() {
        use crate::sys::fs::MetadataExt;
        let d = tempfile::tempdir().unwrap();
        let rf = d.path().join("mmrc");
        std::fs::write(&rf, b"MMRC").unwrap();
        // Installed read-only.
        use crate::sys::fs::PermissionsExt;
        std::fs::set_permissions(&rf, std::fs::Permissions::from_mode(0o555)).unwrap();
        let out = d.path().join("build_script_build");
        std::fs::write(&out, b"REAL").unwrap();
        std::fs::set_permissions(&out, std::fs::Permissions::from_mode(0o711)).unwrap();
        let then = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1 << 30);
        std::fs::File::options()
            .write(true)
            .open(&out)
            .unwrap()
            .set_modified(then)
            .unwrap();
        assert!(install_if_safe(&out, &rf).unwrap());
        assert_eq!(std::fs::read(&out).unwrap(), b"MMRC");
        assert_eq!(std::fs::read(real_path(&out)).unwrap(), b"REAL");
        let (m, r) = (
            std::fs::metadata(&out).unwrap(),
            std::fs::metadata(&rf).unwrap(),
        );
        assert_ne!(m.ino(), r.ino(), "a link of mmrc itself");
        assert_eq!(m.modified().unwrap(), then);
        assert_eq!(m.permissions().mode() & 0o777, 0o711);
        assert_eq!(installed_by(&out), Some(rf.clone()));
        assert!(is_trampoline(&out));
        assert!(!is_trampoline(&real_path(&out)));
        assert!(!install_if_safe(&out, &rf).unwrap());
        assert_eq!(std::fs::read(real_path(&out)).unwrap(), b"REAL");
        assert!(
            std::fs::read_dir(d.path()).unwrap().count() == 3,
            "a temp file left"
        );
    }

    /// The native trampoline is a clone of the small helper beside mmrc
    /// when there is one (still marked with mmrc's path), else of mmrc itself.
    #[cfg(target_os = "macos")]
    #[test]
    fn native_trampoline_cloned_from_the_helper() {
        use crate::sys::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let rf = d.path().join("mmrc");
        std::fs::write(&rf, b"MMRC").unwrap();
        let helper = d.path().join(HELPER);
        std::fs::write(&helper, b"HELPER").unwrap();
        let out = |name: &str| {
            let o = d.path().join(name);
            std::fs::write(&o, b"REAL").unwrap();
            o
        };
        // Not executable: not the helper.
        std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(trampoline_source(&rf), rf);
        let a = out("build_script_a");
        assert!(install_if_safe(&a, &rf).unwrap());
        assert_eq!(std::fs::read(&a).unwrap(), b"MMRC");
        std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(trampoline_source(&rf), helper);
        let b = out("build_script_b");
        assert!(install_if_safe(&b, &rf).unwrap());
        assert_eq!(std::fs::read(&b).unwrap(), b"HELPER");
        assert_eq!(installed_by(&b), Some(rf.clone()));
        assert_eq!(std::fs::read(real_path(&b)).unwrap(), b"REAL");
        assert!(is_trampoline(&b));
        assert!(!install_if_safe(&b, &rf).unwrap(), "installed over itself");
    }

    /// The helper binary is a trampoline cargo can run: through its mmrc (here a script
    /// that says what it was given), or, that mmrc gone, the real build script directly;
    /// the environment passes unchanged (`DYLD_*` too: `trampoline_keeps_the_environment`, whose
    /// programs are not `/bin/sh` scripts, which macOS strips it from).
    #[cfg(target_os = "macos")]
    #[test]
    fn helper_binary_runs_mmrc_or_the_real_one() {
        use crate::sys::fs::PermissionsExt;
        // `target/<profile>/mmrc-trampoline`, built with the package's binaries.
        let Some(built) = std::env::current_exe()
            .ok()
            .and_then(|e| crate::key::target_root(&e))
            .map(|t| {
                t.join(if cfg!(debug_assertions) {
                    "debug"
                } else {
                    "release"
                })
            })
            .map(|p| p.join(HELPER))
            .filter(|p| p.is_file())
        else {
            crate::test_util::skip(&format!("no {HELPER} built beside this test"));
            return;
        };
        let d = tempfile::tempdir().unwrap();
        let exe = |p: &Path, text: &str| {
            std::fs::write(p, text).unwrap();
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        let rf = d.path().join("bin/mmrc");
        std::fs::create_dir_all(rf.parent().unwrap()).unwrap();
        exe(&rf, "#!/bin/sh\necho \"mmrc $* $RF_SEEN\"\n");
        std::fs::copy(&built, rf.with_file_name(HELPER)).unwrap();
        let out = d.path().join("build_script_build");
        exe(&out, "#!/bin/sh\necho \"real $* $RF_SEEN\"\n");
        // The real one is a script: install the trampoline as the wrapper would for a binary.
        install_native(&out, &rf).unwrap();
        assert_eq!(std::fs::read(&out).unwrap(), std::fs::read(&built).unwrap());
        let link = d.path().join("build-script-build");
        std::fs::hard_link(&out, &link).unwrap();
        let run = || {
            let o = std::process::Command::new(&link)
                .arg("x")
                .env("RF_SEEN", "/cargo/deps")
                .output()
                .unwrap();
            assert!(o.status.success(), "{o:?}");
            String::from_utf8(o.stdout).unwrap()
        };
        let real = real_path(&out);
        assert_eq!(run(), format!("mmrc {} x /cargo/deps\n", real.display()));
        std::fs::remove_file(&rf).unwrap();
        assert_eq!(run(), "real x /cargo/deps\n");
    }

    /// Cargo may run the trampoline through a link of another name (`build-script-build`):
    /// the real one is still the one beside it, of the same file; or the only one there.
    #[test]
    fn real_found_from_any_name() {
        let d = tempfile::tempdir().unwrap();
        let out = d.path().join("build_script_build-abc");
        std::fs::write(&out, b"T").unwrap();
        std::fs::write(real_path(&out), b"R").unwrap();
        assert_eq!(real_beside(&out), Some(real_path(&out)));
        let link = d.path().join("build-script-build");
        std::fs::hard_link(&out, &link).unwrap();
        // Another real beside it, of another trampoline: the one of the same file wins.
        let other = d.path().join("build_script_main-def");
        std::fs::write(&other, b"T2").unwrap();
        std::fs::write(real_path(&other), b"R2").unwrap();
        assert_eq!(real_beside(&link), Some(real_path(&out)));
        // A copy (not a link) with two reals beside it: none is known to be its.
        let copy = d.path().join("build-script-copy");
        std::fs::write(&copy, b"T").unwrap();
        assert_eq!(real_beside(&copy), None);
        std::fs::remove_file(real_path(&other)).unwrap();
        assert_eq!(real_beside(&copy), Some(real_path(&out)));
        assert!(is_build_script_name(b"build_script_build-abc"));
        assert!(is_build_script_name(b"build-script-build"));
        assert!(!is_build_script_name(b"build_script_build-abc.mmrc-real"));
        assert!(!is_build_script_name(b"mmrc"));
    }

    /// From another volume the clone comes from one copy of mmrc in the target dir, made
    /// once; a copy of an older mmrc there goes.
    #[cfg(target_os = "macos")]
    #[test]
    fn copy_kept_once_per_target_dir() {
        use crate::sys::fs::MetadataExt;
        let d = tempfile::tempdir().unwrap();
        let rf = d.path().join("mmrc");
        std::fs::write(&rf, b"MMRC").unwrap();
        let target = d.path().join("target");
        let out = target.join("debug/build/p/h/out/build_script_build");
        std::fs::create_dir_all(out.parent().unwrap()).unwrap();
        std::fs::write(target.join("CACHEDIR.TAG"), b"").unwrap();
        let stale = target.join(format!("{COPY_PREFIX}1-2-3-4"));
        std::fs::write(&stale, b"OLD").unwrap();
        let c = copy_for(&rf, &out).unwrap();
        assert_eq!(c.parent(), Some(target.as_path()));
        assert_eq!(std::fs::read(&c).unwrap(), b"MMRC");
        assert!(!stale.exists());
        let ino = std::fs::metadata(&c).unwrap().ino();
        assert_eq!(copy_for(&rf, &out).unwrap(), c);
        assert_eq!(std::fs::metadata(&c).unwrap().ino(), ino, "copied again");
        let tmp = out.with_extension("tmp");
        clonefile(&c, &tmp).unwrap();
        assert_eq!(std::fs::read(&tmp).unwrap(), b"MMRC");
    }

    /// Across volumes (this test binary's and `/tmp`'s, when they differ) the native
    /// trampoline is still made, from the copy in the target dir.
    #[cfg(target_os = "macos")]
    #[test]
    fn native_trampoline_across_volumes() {
        use crate::sys::fs::MetadataExt;
        let me = std::env::current_exe().unwrap().canonicalize().unwrap();
        let d = tempfile::tempdir_in("/tmp").unwrap();
        let dev = |p: &Path| std::fs::metadata(p).unwrap().dev();
        if dev(&me) == dev(d.path()) {
            eprintln!("this test binary and /tmp share a volume: skipped");
            return;
        }
        let target = d.path().join("target");
        let out = target.join("debug/build/p/h/out/build_script_build");
        std::fs::create_dir_all(out.parent().unwrap()).unwrap();
        std::fs::write(target.join("CACHEDIR.TAG"), b"").unwrap();
        std::fs::write(&out, b"REAL").unwrap();
        install_native(&out, &me).unwrap();
        assert_eq!(installed_by(&out), Some(me.clone()));
        assert_eq!(std::fs::read(real_path(&out)).unwrap(), b"REAL");
        let copies: Vec<_> = std::fs::read_dir(&target)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with(COPY_PREFIX))
            .collect();
        assert_eq!(copies.len(), 1);
        assert_eq!(
            std::fs::metadata(&out).unwrap().len(),
            std::fs::metadata(&me).unwrap().len()
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn system_only_binaries_keep_their_environment() {
        // This test binary links only system dylibs.
        let me = std::env::current_exe().unwrap();
        assert!(!needs_dyld(&me));
        let d = tempfile::tempdir().unwrap();
        let junk = d.path().join("x");
        std::fs::write(&junk, b"not mach-o").unwrap();
        // Not Mach-O: nothing to load, nothing needed.
        assert!(!needs_dyld(&junk));
        assert!(needs_dyld(&d.path().join("missing")));
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use crate::daemon::jobserver::{Jobserver, exists};

    /// The auth `env` names in `CARGO_MAKEFLAGS`.
    fn auth_of(env: &[(String, String)]) -> String {
        assert_eq!(env[1].0, "CARGO_MAKEFLAGS");
        let auth = env[1].1.strip_prefix("-j --jobserver-auth=").unwrap();
        auth.to_string()
    }

    #[test]
    fn private_semaphore_holds_tokens_minus_one() {
        use windows_sys::Win32::Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT};
        use windows_sys::Win32::System::Threading::WaitForSingleObject;
        let (env, held) = grant_env(3, None).unwrap();
        assert_eq!(env[0], ("NUM_JOBS".to_string(), "3".to_string()));
        let sem = held.expect("a semaphore of its own");
        let name = auth_of(&env);
        assert!(exists(&name));
        // SAFETY: a semaphore handle `sem` keeps open.
        let take = || unsafe { WaitForSingleObject(sem.0, 0) };
        assert_eq!(
            [take(), take(), take()],
            [WAIT_OBJECT_0, WAIT_OBJECT_0, WAIT_TIMEOUT]
        );
        drop(sem);
        assert!(!exists(&name), "gone with its script");
    }

    /// A lent grant's jobserver is the loan itself; a loan that has gone falls back to a
    /// semaphore of the script's own.
    #[test]
    fn lent_grant_uses_the_loan() {
        let d = tempfile::tempdir().unwrap();
        let hour = std::time::Duration::from_secs(3600);
        let js = Jobserver::create(d.path(), 4, hour, std::time::Duration::ZERO).unwrap();
        let loan = js.loan(7, 2).unwrap();
        let auth = loan.auth();
        let (env, held) = grant_env(3, Some(&auth)).unwrap();
        assert_eq!(auth_of(&env), auth);
        assert!(held.is_none());
        assert_eq!(loan.idle(), 2, "nothing added by the client");
        drop(loan);
        let (env, held) = grant_env(3, Some(&auth)).unwrap();
        assert_ne!(auth_of(&env), auth);
        assert!(held.is_some());
    }
}
