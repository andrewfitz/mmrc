//! Equivalence of a remote compile and a local one.

use std::path::{Path, PathBuf};
use std::process::Command;

/// Assert that the remote compile's outputs in `remote_out` are the local compile's in
/// `local_out`:
/// - no needle (the peer's scratch or state dir, say) occurs in any file of `remote_out` but a
///   Windows link's side files (PDB, import library, exports), which name it;
/// - every file of `local_out` (`.rlib`, `.rmeta`, `.d`, objects ...) is in `remote_out` byte
///   for byte; on Windows what the MSVC linker writes ([`link_stamped`]) differs between any
///   two links, and is only there;
/// - a dependent compiled against each remote `.rmeta` links with the local `.rlib`: their
///   SVHs are equal.
///
/// `deps_dir` holds the crates' own dependencies (and neither compile's outputs). The checks
/// run `rustc` from `PATH`, the toolchain both compiles used.
pub fn assert_equivalent(
    remote_out: &Path,
    local_out: &Path,
    deps_dir: &Path,
    needles: &[Vec<u8>],
) {
    for f in files(remote_out) {
        let b = std::fs::read(&f).unwrap();
        if is_link_side_file(&f) {
            continue;
        }
        for n in needles {
            assert!(
                !b.windows(n.len()).any(|w| w == n.as_slice()),
                "{} contains {}",
                f.display(),
                String::from_utf8_lossy(n)
            );
        }
    }
    let mut compared = 0;
    for f in files(local_out) {
        let remote = remote_out.join(f.file_name().unwrap());
        let (a, b) = (std::fs::read(&remote).unwrap(), std::fs::read(&f).unwrap());
        assert!(
            a == b || link_stamped(&f, &b),
            "{} ({} bytes) differs from the local {} ({} bytes)",
            remote.display(),
            a.len(),
            f.display(),
            b.len()
        );
        compared += 1;
    }
    assert!(compared > 0, "nothing in {}", local_out.display());
    for f in files(local_out) {
        if ext(&f) == "rmeta" {
            let remote = remote_out.join(f.file_name().unwrap());
            links_with_local(&remote, &crate_name(&f), local_out, deps_dir);
        }
    }
}

/// Whether `p` is a Windows link's side file: its PDB, import library or exports (Windows
/// only).
pub fn is_link_side_file(p: &Path) -> bool {
    cfg!(windows) && ["pdb", "exp", "lib"].contains(&ext(p))
}

/// Whether `p`, holding `bytes`, is written by the MSVC linker, which stamps each link with its
/// time and a fresh PDB id: an image (`MZ`) or a side file (Windows only).
pub fn link_stamped(p: &Path, bytes: &[u8]) -> bool {
    cfg!(windows) && (bytes.starts_with(b"MZ") || is_link_side_file(p))
}

fn ext(p: &Path) -> &str {
    p.extension().and_then(|x| x.to_str()).unwrap_or("")
}

/// The files directly in `dir`, sorted.
fn files(dir: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.is_file())
        .collect();
    v.sort();
    v
}

/// `lib<name>[-<extra>].rmeta` → `<name>`.
fn crate_name(rmeta: &Path) -> String {
    let stem = rmeta.file_stem().unwrap().to_str().unwrap();
    let stem = stem.strip_prefix("lib").unwrap_or(stem);
    stem.split('-').next().unwrap().to_string()
}

/// Compile a lib that re-exports crate `name` against `remote_rmeta`, then a bin using that lib
/// linked with the `.rlib` in `local_out`: rustc accepts the local rlib only if its SVH is the
/// one the lib recorded from the remote rmeta.
fn links_with_local(remote_rmeta: &Path, name: &str, local_out: &Path, deps_dir: &Path) {
    let td = tempfile::tempdir().unwrap();
    let dir = td.path();
    std::fs::write(dir.join("user.rs"), format!("pub use {name};\n")).unwrap();
    std::fs::write(
        dir.join("main.rs"),
        "extern crate rf_equiv_user;\nfn main() {}\n",
    )
    .unwrap();
    let (user, bin) = (dir.join("user"), dir.join("bin"));
    std::fs::create_dir_all(&user).unwrap();
    std::fs::create_dir_all(&bin).unwrap();
    let s = |p: &Path| p.to_str().unwrap().to_string();
    let run = |args: Vec<String>, what: &str| {
        let out = Command::new("rustc")
            .env("MMRC_DISABLE", "1")
            .args(&args)
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{what}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run(
        vec![
            "--crate-name".into(),
            "rf_equiv_user".into(),
            "--edition=2021".into(),
            "--crate-type=rlib".into(),
            "--emit=metadata,link".into(),
            "user.rs".into(),
            "--out-dir".into(),
            s(&user),
            "--extern".into(),
            format!("{name}={}", s(remote_rmeta)),
            "-L".into(),
            format!("dependency={}", s(deps_dir)),
        ],
        "a dependent of the remote rmeta",
    );
    run(
        vec![
            "--crate-name".into(),
            "rf_equiv_main".into(),
            "--edition=2021".into(),
            "--crate-type=bin".into(),
            "main.rs".into(),
            "--out-dir".into(),
            s(&bin),
            "--extern".into(),
            format!("rf_equiv_user={}", s(&user.join("librf_equiv_user.rlib"))),
            "-L".into(),
            format!("dependency={}", s(local_out)),
            "-L".into(),
            format!("dependency={}", s(deps_dir)),
        ],
        "linking it with the local rlib",
    );
}

/// Assert that a remote compile streamed exactly a local compile's output: `remote` is its
/// lines as `(stdout, bytes)`, in order; `local_stdout` and `local_stderr` the local rustc's.
pub fn assert_same_streams(remote: &[(bool, Vec<u8>)], local_stdout: &[u8], local_stderr: &[u8]) {
    let joined = |out: bool| -> Vec<u8> {
        remote
            .iter()
            .filter(|(o, _)| *o == out)
            .flat_map(|(_, l)| l.clone())
            .collect()
    };
    for (name, got, want) in [
        ("stdout", joined(true), local_stdout),
        ("stderr", joined(false), local_stderr),
    ] {
        assert!(
            got == want,
            "remote {name} differs:\n--- remote\n{}\n--- local\n{}",
            String::from_utf8_lossy(&got),
            String::from_utf8_lossy(want)
        );
    }
}
