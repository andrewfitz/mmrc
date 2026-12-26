//! cargo keeps every stderr line of a rustc wrapper that is not JSON with the unit
//! (`output-*` beside its fingerprint) and prints it again in each later build that finds the
//! unit fresh. A notice is about one moment, so what mmrc said is taken out again: a wrapper
//! that printed a notice notes its unit ([`note`]), and once its cargo has exited the daemon
//! blanks the lines ([`sweep`]). A unit whose lines can't be blanked now (its drive refuses or
//! hangs) stays noted, and the next sweep tries again.

use super::events::NOTICES_DIR;
use crate::daemon::procwatch::start_time;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

/// `<state dir>/notices/<STORED_DIR>/<cargo pid>-<start time>`: the units told something, one
/// JSON line each (their out dir and package).
const STORED_DIR: &str = "stored";

/// What the lines mmrc prints start with.
const OURS: &[u8] = b"mmrc: ";

/// The unit this wrapper process compiles.
struct Unit {
    state_dir: PathBuf,
    cargo_pid: u32,
    out_dir: PathBuf,
    package: String,
}

static UNIT: OnceLock<Unit> = OnceLock::new();

/// This process compiles with rustc arguments `args` for cargo `cargo_pid`: what it prints is
/// kept with that unit.
pub(super) fn compiling(state_dir: &Path, cargo_pid: u32, args: &[std::ffi::OsString]) {
    let mut out_dir = None;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if a == "--out-dir" {
            out_dir = it.next().map(PathBuf::from);
        } else if let Some(d) = a.to_str().and_then(|a| a.strip_prefix("--out-dir=")) {
            out_dir = Some(PathBuf::from(d));
        }
    }
    let (Some(out_dir), Ok(package)) = (out_dir, std::env::var("CARGO_PKG_NAME")) else {
        return;
    };
    let Ok(out_dir) = std::path::absolute(out_dir) else {
        return;
    };
    let _ = UNIT.set(Unit {
        state_dir: state_dir.to_path_buf(),
        cargo_pid,
        out_dir,
        package,
    });
}

/// This process printed a notice: its unit is noted, once. Best effort.
pub(super) fn note() {
    static NOTED: AtomicBool = AtomicBool::new(false);
    let Some(u) = UNIT.get() else { return };
    if !NOTED.swap(true, Ordering::Relaxed) {
        let _ = note_unit(u);
    }
}

fn note_unit(u: &Unit) -> std::io::Result<()> {
    let dir = u.state_dir.join(NOTICES_DIR).join(STORED_DIR);
    std::fs::create_dir_all(&dir)?;
    let start = start_time(u.cargo_pid as crate::sys::Pid).unwrap_or(0);
    let mut line = serde_json::to_vec(&(&u.out_dir, &u.package))?;
    line.push(b'\n');
    std::fs::File::options()
        .append(true)
        .create(true)
        .open(dir.join(format!("{}-{start}", u.cargo_pid)))?
        .write_all(&line)
}

/// Cargo `exited` just did (`None`: the daemon starts): [`sweep`] on a thread of its own, if there is anything to do and no
/// such thread is at it (one may hang with a drive: what it leaves is for the next).
pub fn sweep_after(state_dir: &Path, exited: Option<u32>) {
    static AT_IT: AtomicBool = AtomicBool::new(false);
    let stored = state_dir.join(NOTICES_DIR).join(STORED_DIR);
    if std::fs::read_dir(stored).is_ok_and(|mut d| d.next().is_some())
        && !AT_IT.swap(true, Ordering::AcqRel)
    {
        let dir = state_dir.to_path_buf();
        let spawned = std::thread::Builder::new()
            .name("mmrc-replay".into())
            .spawn(move || {
                sweep(&dir, exited);
                AT_IT.store(false, Ordering::Release);
            });
        if spawned.is_err() {
            AT_IT.store(false, Ordering::Release);
        }
    }
}

/// Blank mmrc's lines in what cargo kept of the units noted by cargos that are gone
/// (`exited`: one that just was seen to exit, though its pid may not be free yet).
pub fn sweep(state_dir: &Path, exited: Option<u32>) {
    let Ok(rd) = std::fs::read_dir(state_dir.join(NOTICES_DIR).join(STORED_DIR)) else {
        return;
    };
    for e in rd.flatten() {
        let name = e.file_name();
        let Some((pid, start)) = name.to_str().and_then(|n| n.split_once('-')) else {
            continue;
        };
        let Ok(pid) = pid.parse::<u32>() else {
            continue;
        };
        let runs = exited != Some(pid)
            && start_time(pid as crate::sys::Pid).is_some_and(|s| s.to_string() == start);
        if runs {
            continue;
        }
        let Ok(units) = std::fs::read(e.path()) else {
            continue;
        };
        let mut left = Vec::new();
        for l in units.split(|&c| c == b'\n').filter(|l| !l.is_empty()) {
            if let Ok((out, package)) = serde_json::from_slice::<(PathBuf, String)>(l) {
                let done = fingerprints(&out, &package)
                    .and_then(|dirs| dirs.iter().try_for_each(|d| blank_kept(d)));
                if done.is_err() {
                    left.extend_from_slice(l);
                    left.push(b'\n');
                }
            }
        }
        if left.is_empty() {
            let _ = std::fs::remove_file(e.path());
        } else if left.len() < units.len() {
            let _ = crate::daemon::ingest::write_atomic(&e.path(), &left, 0o644);
        }
    }
}

/// The fingerprint dirs of the units of `package` built into `out`: `fingerprint` beside it
/// (cargo's build-dir layout), or `.fingerprint/<package>-*` in the profile dir. An error if one
/// that is there can't be read.
fn fingerprints(out: &Path, package: &str) -> std::io::Result<Vec<PathBuf>> {
    let mut dirs = Vec::new();
    let Some(unit) = out.parent() else {
        return Ok(dirs);
    };
    dirs.push(unit.join("fingerprint"));
    let prefix = format!("{package}-");
    // `deps/` and `examples/` are in the profile dir, a build script's `build/<unit>/` below it.
    for profile in [Some(unit), unit.parent()].into_iter().flatten() {
        let Some(rd) = there(std::fs::read_dir(profile.join(".fingerprint")))? else {
            continue;
        };
        dirs.extend(
            rd.flatten()
                .filter(|e| {
                    // The hash after it holds no `-`; another package's longer name does.
                    (e.file_name().to_string_lossy().strip_prefix(&prefix))
                        .is_some_and(|hash| !hash.contains('-'))
                })
                .map(|e| e.path()),
        );
    }
    Ok(dirs)
}

/// `r`, or `None` where nothing is there.
fn there<T>(r: std::io::Result<T>) -> std::io::Result<Option<T>> {
    match r {
        Ok(v) => Ok(Some(v)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Blank mmrc's lines in the `output-*` files of fingerprint dir `dir`.
fn blank_kept(dir: &Path) -> std::io::Result<()> {
    let Some(rd) = there(std::fs::read_dir(dir))? else {
        return Ok(());
    };
    for e in rd {
        let e = e?;
        if e.file_name().to_string_lossy().starts_with("output-") {
            there(blank(&e.path()))?;
        }
    }
    Ok(())
}

/// Overwrite each of mmrc's lines in `path` with a message of the same length that cargo reads
/// and shows nothing for (rustc's note that an artifact was written, naming none). The file
/// keeps its size and every other byte, so a cargo reading it or replacing it meanwhile is not
/// disturbed.
fn blank(path: &Path) -> std::io::Result<()> {
    let text = std::fs::read(path)?;
    if !text.split(|&c| c == b'\n').any(|l| l.starts_with(OURS)) {
        return Ok(());
    }
    blank_open(std::fs::File::options().read(true).write(true).open(path)?)
}

/// [`blank`] for the open file `f`. It is read here, not taken from an earlier read of its
/// path: cargo may have put another file there since, whose lines are elsewhere.
fn blank_open(mut f: std::fs::File) -> std::io::Result<()> {
    let mut text = Vec::new();
    f.read_to_end(&mut text)?;
    let mut at = 0;
    for line in text.split(|&c| c == b'\n') {
        const EMPTY: &str = "{\"artifact\":\"\"";
        if line.starts_with(OURS) && line.len() > EMPTY.len() {
            let mut b = EMPTY.as_bytes().to_vec();
            b.resize(line.len() - 1, b' ');
            b.push(b'}');
            f.seek(SeekFrom::Start(at))?;
            f.write_all(&b)?;
        }
        at += line.len() as u64 + 1;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Both of cargo's layouts are cleaned once the cargo is gone, not while it runs, and only
    /// mmrc's own lines change.
    #[test]
    fn sweep_blanks_our_lines_of_a_gone_cargo() {
        let d = tempfile::tempdir().unwrap();
        let state = d.path().join("state");
        let t = d.path().join("t/debug");
        let kept =
            "mmrc: a: queued 5 s for a compile slot\n{\"message\":\"unused\"}\nplain mmrc: \n";
        let files = [
            t.join(".fingerprint/my-pkg-0123/output-lib-my_pkg"),
            t.join("build/my-pkg/4567/fingerprint/output-lib-my_pkg"),
        ];
        let others = [
            t.join(".fingerprint/other-0123/output-lib-other"),
            t.join(".fingerprint/my-pkg-two-0123/output-lib-my_pkg_two"),
        ];
        for f in files.iter().chain(&others) {
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::fs::write(f, kept).unwrap();
        }
        let me = std::process::id();
        for out in [t.join("deps"), t.join("build/my-pkg/4567/out")] {
            note_unit(&Unit {
                state_dir: state.clone(),
                cargo_pid: me,
                out_dir: out,
                package: "my-pkg".into(),
            })
            .unwrap();
        }
        sweep(&state, None);
        assert_eq!(std::fs::read_to_string(&files[0]).unwrap(), kept, "it runs");
        sweep(&state, Some(me));
        for f in &files {
            let now = std::fs::read_to_string(f).unwrap();
            assert_eq!(now.len(), kept.len());
            let lines: Vec<&str> = now.lines().collect();
            let v: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
            assert_eq!(v, serde_json::json!({ "artifact": "" }));
            assert_eq!(lines[1..], kept.lines().collect::<Vec<_>>()[1..]);
        }
        for f in &others {
            assert_eq!(std::fs::read_to_string(f).unwrap(), kept);
        }
        let left = std::fs::read_dir(state.join(NOTICES_DIR).join(STORED_DIR)).unwrap();
        assert_eq!(left.count(), 0, "nothing left to do");
    }

    /// What is written goes where the lines of the file written to are, and a file cargo puts
    /// in its place meanwhile stays as it is.
    #[test]
    fn a_replaced_file_is_not_written_to() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("output-lib-x");
        let open = || {
            std::fs::File::options()
                .read(true)
                .write(true)
                .open(&path)
                .unwrap()
        };
        std::fs::write(&path, "mmrc: x: queued 5 s for a compile slot\n").unwrap();
        let old = open();
        let new = "{\"message\":\"unused variable\"}\nmmrc: x: queued\n";
        std::fs::rename(&path, d.path().join("gone")).unwrap();
        std::fs::write(&path, new).unwrap();
        blank_open(old).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), new);
        let gone = std::fs::read(d.path().join("gone")).unwrap();
        assert!(!gone.starts_with(OURS));
        blank_open(open()).unwrap();
        let now = std::fs::read_to_string(&path).unwrap();
        let mut lines = now.lines();
        assert_eq!(lines.next(), new.lines().next());
        assert!(lines.next().unwrap().starts_with("{\"artifact\":\"\""));
    }

    /// Lines that can't be blanked now (their drive refuses) are at a later sweep.
    #[cfg(unix)]
    #[test]
    fn a_unit_that_can_not_be_cleaned_stays_noted() {
        let d = tempfile::tempdir().unwrap();
        let state = d.path().join("state");
        let me = std::process::id();
        let unit = |name: &str| {
            let dir = d.path().join("build").join(name).join("01/fingerprint");
            std::fs::create_dir_all(&dir).unwrap();
            let file = dir.join("output-lib-x");
            std::fs::write(&file, "mmrc: x: the drive has not answered\n").unwrap();
            note_unit(&Unit {
                state_dir: state.clone(),
                cargo_pid: me,
                out_dir: dir.with_file_name("out"),
                package: name.into(),
            })
            .unwrap();
            file
        };
        let (a, b) = (unit("a"), unit("b"));
        let ours = |f: &Path| std::fs::read(f).unwrap().starts_with(OURS);
        crate::sys::fs::set_mode(&b, 0o444).unwrap();
        if std::fs::File::options().write(true).open(&b).is_ok() {
            return; // root writes anyway
        }
        sweep(&state, Some(me));
        assert!(!ours(&a) && ours(&b));
        crate::sys::fs::set_mode(&b, 0o644).unwrap();
        sweep(&state, Some(me));
        assert!(!ours(&b));
        let left = std::fs::read_dir(state.join(NOTICES_DIR).join(STORED_DIR)).unwrap();
        assert_eq!(left.count(), 0, "nothing left to do");
    }
}
