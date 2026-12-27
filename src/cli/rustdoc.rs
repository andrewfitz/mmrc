//! `mmrc-rustdoc` (a link to `mmrc`, dispatched on `argv[0]`; cargo's `build.rustdoc`):
//! rustdoc admitted like an uncached compile, then the real rustdoc `exec`ed with the same
//! arguments.
//!
//! The real rustdoc is the first `rustdoc` on `PATH` that is not this binary (rustup's proxy
//! keeps `+toolchain` and `rust-toolchain.toml` working), else the one beside `rustc`'s
//! sysroot. Info queries (`-vV`) pass straight through; `MMRC_DISABLE=1` and every daemon
//! problem run it unadmitted (the latter through the fallback cap).

use crate::protocol::AdmitKind;
use crate::wrapper::admit::{self, Admission};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

/// The file name `argv[0]` ends with when mmrc runs as rustdoc.
pub const RUSTDOC_LINK: &str = "mmrc-rustdoc";

/// mmrc as rustdoc: `args` exclude `argv[0]`. Returns only if rustdoc can't be run.
pub fn main(args: &[OsString]) -> i32 {
    let me = std::env::current_exe()
        .and_then(std::fs::canonicalize)
        .unwrap_or_default();
    let path = std::env::var_os("PATH").unwrap_or_default();
    let Some(real) = real_rustdoc(&path, &me) else {
        eprintln!("mmrc: no rustdoc found on PATH or beside rustc");
        return 127;
    };
    let info = args.is_empty()
        || args.iter().any(|a| {
            let b = a.as_encoded_bytes();
            matches!(b, b"-vV" | b"-V" | b"--version" | b"-h" | b"--help")
                || b.starts_with(b"--print")
        });
    if info || admit::disabled() {
        return admit::exec(real.as_os_str(), args, &[]);
    }
    let krate = crate_name(args).unwrap_or_else(|| "rustdoc".to_string());
    let target = out_dir(args).and_then(|o| crate::key::target_root(&o));
    // Held until the exec (a fallback slot passes to rustdoc).
    let admission = admit::admit(AdmitKind::Rustdoc, &krate, target);
    let env: Vec<(String, String)> = match &admission {
        Admission::Admitted(g) => match g.jobserver.as_deref() {
            // Doctests' codegen draws on the machine-wide jobserver, like a compile's. An older
            // rustdoc that can't read it keeps cargo's.
            Some(auth)
                if crate::wrapper::jobserver_exists(auth)
                    && (!auth.starts_with("fifo:")
                        || crate::wrapper::rustdoc_reads_fifo(&real)) =>
            {
                crate::wrapper::jobserver_env(|k| std::env::var(k).ok(), auth)
                    .into_iter()
                    .map(|(k, v)| (k.to_string(), v))
                    .collect()
            }
            _ => Vec::new(),
        },
        Admission::Capped(_) => Vec::new(),
        Admission::CargoGone => {
            eprintln!("mmrc: cargo exited. Not documenting {krate}");
            return 1;
        }
    };
    admit::run(real.as_os_str(), args, &env, &admission)
}

/// The first `rustdoc` on `path` whose canonical path is not `me` (so a `rustdoc` link to
/// mmrc is skipped), else `<sysroot of rustc>/bin/rustdoc`.
pub fn real_rustdoc(path: &OsStr, me: &Path) -> Option<PathBuf> {
    for dir in std::env::split_paths(path) {
        let c = dir.join(crate::sys::fs::exe_name("rustdoc"));
        if !is_executable(&c) {
            continue;
        }
        match std::fs::canonicalize(&c) {
            Ok(real) if real == me => continue,
            _ => return Some(c),
        }
    }
    let env: Vec<(String, String)> = std::env::vars_os()
        .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
        .collect();
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
    let sysroot = crate::toolchain::rustc_sysroot(Path::new("rustc"), &env, &cwd).ok()?;
    let c = sysroot
        .join("bin")
        .join(crate::sys::fs::exe_name("rustdoc"));
    is_executable(&c).then_some(c)
}

fn is_executable(p: &Path) -> bool {
    crate::sys::fs::is_executable(p)
}

/// The value of `--<flag> V` or `--<flag>=V` in `args`.
fn flag(args: &[OsString], name: &str) -> Option<OsString> {
    let eq = format!("{name}=");
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if a == name {
            return it.next().cloned();
        }
        if let Some(v) = a.to_str().and_then(|s| s.strip_prefix(&eq)) {
            return Some(v.into());
        }
    }
    None
}

fn crate_name(args: &[OsString]) -> Option<String> {
    flag(args, "--crate-name").map(|v| v.to_string_lossy().into_owned())
}

/// rustdoc's `-o` / `--out-dir`.
fn out_dir(args: &[OsString]) -> Option<PathBuf> {
    flag(args, "--out-dir")
        .or_else(|| flag(args, "-o"))
        .map(PathBuf::from)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::sys::fs::PermissionsExt;

    #[test]
    fn flags_found_in_either_spelling() {
        let os = |v: &[&str]| v.iter().map(OsString::from).collect::<Vec<_>>();
        let a = os(&["--crate-name", "core_lib", "-o", "/t/doc"]);
        assert_eq!(crate_name(&a).as_deref(), Some("core_lib"));
        assert_eq!(out_dir(&a), Some(PathBuf::from("/t/doc")));
        let a = os(&["--crate-name=x", "--out-dir=/t/doc"]);
        assert_eq!(crate_name(&a).as_deref(), Some("x"));
        assert_eq!(out_dir(&a), Some(PathBuf::from("/t/doc")));
    }

    #[test]
    fn real_rustdoc_is_first_on_path_not_me() {
        let d = tempfile::tempdir().unwrap();
        let me = d.path().join("mmrc");
        std::fs::write(&me, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&me, std::fs::Permissions::from_mode(0o755)).unwrap();
        let me = std::fs::canonicalize(&me).unwrap();
        let (a, b) = (d.path().join("a"), d.path().join("b"));
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        crate::sys::fs::symlink(&me, a.join("rustdoc")).unwrap();
        std::fs::write(b.join("rustdoc"), "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(b.join("rustdoc"), std::fs::Permissions::from_mode(0o755))
            .unwrap();
        let path = std::env::join_paths([&a, &b]).unwrap();
        assert_eq!(real_rustdoc(&path, &me), Some(b.join("rustdoc")));
    }
}
