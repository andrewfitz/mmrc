//! Pieces of an upgrade of mmrc in place: the copy's name, the source of this build, and what
//! the service runs.

use std::path::Path;

/// A name for an upgrade's copy beside the binary it replaces: `mmrc.new.`, this process's
/// id, the time and random bits, so no other upgrade uses it.
pub(crate) fn temp_name() -> String {
    use std::hash::{BuildHasher, Hasher};
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    // Keys seeded at random per process.
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u128(nanos);
    format!(
        "mmrc.new.{}-{nanos:x}-{:016x}",
        std::process::id(),
        h.finish()
    )
}

/// The source of build `build` from checkout `dir`, as a tar (an unlinked temp file in
/// `scratch`, one per upgrade): the `git archive` of the build's commit, so what is
/// built there is exactly this build, never the tree as it is now.
/// A dirty build, or one not from a git commit, has no such source: refused.
pub(crate) fn source_tar_of(
    dir: &Path,
    build: &str,
    scratch: &Path,
) -> Result<std::fs::File, String> {
    let fix = "on that machine run cargo install --locked mmrc";
    if build.ends_with("-dirty") {
        return Err(format!(
            "this mmrc ({build}) was built from uncommitted changes: its source cannot be \
             sent as this build. {fix}"
        ));
    }
    let commit = super::build_commit(build).ok_or_else(|| {
        format!("this mmrc ({build}) was not built from a git commit: no source to send. {fix}")
    })?;
    std::fs::create_dir_all(scratch).map_err(|e| format!("{}: {e}", scratch.display()))?;
    // A name no other upgrade uses, unlinked at once (the open file stays until closed).
    let path = scratch.join(format!("upgrade-src.{}.tar", temp_name()));
    let tar = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    let _ = std::fs::remove_file(&path);
    let out = tar
        .try_clone()
        .map_err(|e| format!("the source tar: {e}"))?;
    let st = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["archive", "--format=tar", commit])
        .stdin(std::process::Stdio::null())
        .stdout(out)
        .stderr(std::process::Stdio::piped())
        .output()
        .map_err(|e| format!("git archive: {e}"))?;
    if !st.status.success() {
        return Err(format!(
            "git -C {} archive {commit}: {}. {fix}",
            dir.display(),
            String::from_utf8_lossy(&st.stderr).trim()
        ));
    }
    use std::io::Seek;
    let mut tar = tar;
    tar.rewind().map_err(|e| format!("the source tar: {e}"))?;
    Ok(tar)
}

/// Why the service, as its definition `out` says, would not run an upgrade copied over `bin`:
/// it runs another program. `None`: it runs that one, or there is no service.
pub(crate) fn other_service_program(out: &str, bin: &str) -> Option<String> {
    let program = crate::service::definition_program(out)?;
    let real = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    if program == Path::new(bin) || real(&program) == real(Path::new(bin)) {
        return None;
    }
    Some(format!(
        "its service runs {}, not {bin}: upgrade that one where it came from, or run mmrc \
         setup there",
        program.display()
    ))
}
