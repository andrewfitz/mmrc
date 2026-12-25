//! Small stand-in programs the tests compile from Rust source with the toolchain's `rustc`:
//! the Windows counterpart of a shell script, for a tool Windows runs only as an `.exe`.

use std::path::{Path, PathBuf};
use std::process::Command;

/// `src` compiled to an executable in the tests' temp dir, once per source text (one
/// compile at a time in this process).
pub fn compiled(src: &str) -> PathBuf {
    use std::hash::{Hash, Hasher};
    static ONE: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _one = ONE.lock().unwrap_or_else(|p| p.into_inner());
    let mut h = std::collections::hash_map::DefaultHasher::new();
    src.hash(&mut h);
    let base = PathBuf::from(env!("CARGO_TARGET_TMPDIR"));
    let exe = base.join(mmrc::sys::fs::exe_name(&format!(
        "program-{:016x}",
        h.finish()
    )));
    if exe.is_file() {
        return exe;
    }
    let tmp = base.join(format!(
        "program-build-{}-{:016x}",
        std::process::id(),
        h.finish()
    ));
    let built = tmp.join(mmrc::sys::fs::exe_name("main"));
    compile(src, &tmp, &built);
    // Another test may have made it meanwhile: either copy is the same.
    let _ = std::fs::rename(&built, &exe);
    let _ = std::fs::remove_dir_all(&tmp);
    assert!(exe.is_file(), "{}", exe.display());
    exe
}

/// `src` compiled and placed at `to`: a hard link on Unix; on Windows, where no link to a
/// program can be removed while it runs by another, a copy.
pub fn place(src: &str, to: &Path) {
    let from = compiled(src);
    if cfg!(windows) {
        std::fs::create_dir_all(to.parent().unwrap()).unwrap();
        std::fs::copy(from, to).unwrap();
    } else {
        link_program(&from, to);
    }
}

/// The program `from` at `to` too: a hard link, a copy where none can be made.
pub fn link_program(from: &Path, to: &Path) {
    if let Some(dir) = to.parent() {
        std::fs::create_dir_all(dir).unwrap();
    }
    if std::fs::hard_link(from, to).is_err() {
        copy_program(from, to);
    }
}

/// A copy of the program `from` at `to` that can be run at once.
pub fn copy_program(from: &Path, to: &Path) {
    std::fs::copy(from, to).unwrap();
    settled(to);
}

/// Wait until no one has `p` open for writing. A child another test thread forked while `p`
/// was written holds it open until its exec, and Linux refuses to run a program that is
/// (`ETXTBSY`).
pub fn settled(p: &Path) {
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        let f = std::fs::File::open(p).unwrap();
        let lease = |kind: i32| {
            // SAFETY: fcntl on a descriptor `f` keeps open.
            unsafe { libc::fcntl(f.as_raw_fd(), libc::F_SETLEASE, kind) == 0 }
        };
        // A read lease is granted only while no one has the file open for writing.
        let end = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !lease(libc::F_RDLCK) {
            let e = std::io::Error::last_os_error();
            let busy = e.raw_os_error() == Some(libc::EAGAIN);
            if !busy || std::time::Instant::now() > end {
                return; // no leases here, or a writer that stays
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        lease(libc::F_UNLCK);
    }
    let _ = p;
}

/// `sleep <secs>` without its argument: the system's `sleep` on Unix, a program on Windows.
pub fn sleep_command() -> Command {
    if cfg!(windows) {
        Command::new(compiled(
            "fn main() {\n    let s = std::env::args().nth(1).and_then(|s| s.parse().ok()).unwrap_or(60);\n    \
             std::thread::sleep(std::time::Duration::from_secs(s));\n}\n",
        ))
    } else {
        Command::new("sleep")
    }
}

/// `src`, with a `const <name>: &str` for each of `consts` in front, compiled to `to`: for what
/// only this test runs (paths in it), so nothing of it stays behind.
pub fn build(consts: &[(&str, &dyn AsRef<std::ffi::OsStr>)], src: &str, to: &Path) {
    let consts: String = (consts.iter())
        .map(|(name, value)| format!("const {name}: &str = {};\n", lit(value)))
        .collect();
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(to.parent().unwrap()).unwrap();
    compile(&(consts + src), tmp.path(), to);
}

/// Compile `src`, written to a file in `dir`, to `to`.
fn compile(src: &str, dir: &Path, to: &Path) {
    std::fs::create_dir_all(dir).unwrap();
    let file = dir.join("main.rs");
    std::fs::write(&file, src).unwrap();
    let rustc = Path::new(env!("CARGO")).with_file_name(mmrc::sys::fs::exe_name("rustc"));
    let o = Command::new(rustc)
        .args(["--edition", "2021", "--crate-name", "main", "-o"])
        .arg(to)
        .arg(&file)
        .output()
        .unwrap();
    assert!(
        o.status.success(),
        "compiling a test program: {}",
        String::from_utf8_lossy(&o.stderr)
    );
}

/// `s` as a Rust string literal.
pub fn lit(s: impl AsRef<std::ffi::OsStr>) -> String {
    format!("{:?}", s.as_ref().to_string_lossy())
}

/// Shell script `text` at `at`, to run as a program.
#[cfg(unix)]
pub fn script(at: &Path, text: &str) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(at, text).unwrap();
    std::fs::set_permissions(at, std::fs::Permissions::from_mode(0o755)).unwrap();
}
