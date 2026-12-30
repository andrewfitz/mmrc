//! `mmrc run <binary> [args...]`: cargo's target runner (`target.<host>.runner`).
//!
//! A test or bench binary (cargo's hashed name, `<name>-<16 hex>`, in `deps/` or, in cargo
//! 1.100's build-dir layout, a unit's `out/`) is admitted like a compile, and runs with
//! `RUST_TEST_THREADS` = the daemon's thread count (all the pool while no other build is active,
//! else the build's fair share of it, at least the granted tokens) unless the user set it or
//! passed `--test-threads`.
//! Anything else is a `cargo run` binary, often a server: counted, never admitted *(planner's
//! call)*. Every path ends in `exec`ing the binary with its arguments unchanged.

use crate::protocol::AdmitKind;
use crate::wrapper::admit::{self, Admission};
use crate::wrapper::events::{self, WrapperEvent};
use std::ffi::{OsStr, OsString};
use std::path::Path;

/// The pool slot of a `cargo run` ([`crate::pool`]), for the program it runs: a cargo that one
/// starts (`cargo xtask test`) then builds in the slot as its build dir too, not in the one a
/// config names for the checkout, where it would wait for the cargo this run was kept out of the
/// way of. Set for the program only: a build script's nested cargo would wait on this build.
pub const RUN_BUILD_DIR_ENV: &str = "MMRC_RUN_BUILD_DIR";

/// Cargo's variable for `build.build-dir`.
pub(crate) const BUILD_DIR_ENV: &str = "CARGO_BUILD_BUILD_DIR";

/// What the program `bin` of a pooled run finds in its environment, read with `getenv`, unless
/// set: the slot as `CARGO_TARGET_DIR`, where a cargo it starts builds too, and for a `cargo run`
/// one the build dir ([`RUN_BUILD_DIR_ENV`]). Only a program in that slot: one that a build
/// script's own cargo runs has these from the outer build, whose lock its cargo would wait for.
fn run_env(bin: &Path, getenv: impl Fn(&str) -> Option<OsString>) -> Vec<(String, String)> {
    [
        ("CARGO_TARGET_DIR", crate::pool::SLOT_ENV),
        (BUILD_DIR_ENV, RUN_BUILD_DIR_ENV),
    ]
    .into_iter()
    .filter(|(var, _)| getenv(var).is_none())
    .filter_map(|(var, slot)| {
        let slot = getenv(slot).filter(|d| !d.is_empty() && bin.starts_with(d))?;
        Some((var.to_string(), slot.into_string().ok()?))
    })
    .collect()
}

/// `mmrc run <binary> [args...]`; returns only if the binary can't be executed.
pub fn main(args: &[OsString]) -> i32 {
    let Some((bin, rest)) = args.split_first() else {
        eprintln!("usage: mmrc run <binary> [args...]  (cargo's target runner)");
        return 2;
    };
    // SAFETY: nothing else runs yet (dispatched before any thread starts).
    unsafe { crate::features::forget() };
    let path = Path::new(bin);
    // Cargo names a program below its own dir from there.
    let full = std::env::current_dir().map_or_else(|_| path.to_path_buf(), |d| d.join(path));
    let slot_env = run_env(&full, |k| std::env::var_os(k));
    if admit::disabled() {
        return admit::exec(bin, rest, &slot_env);
    }
    let Some(name) = test_binary(path) else {
        let paths = crate::config::paths();
        let cargo_pid = crate::sys::parent_pid() as u32;
        let name = path
            .file_name()
            .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
        events::record(&paths.dir, &WrapperEvent::UnadmittedRun, cargo_pid, &name);
        return admit::exec(bin, rest, &slot_env);
    };
    let target = crate::key::target_root(path);
    // Held until the exec (a fallback slot passes to the binary).
    let admission = admit::admit(AdmitKind::Test, &name, target);
    let mut env = match &admission {
        Admission::Admitted(g) => threads_env(g.threads, rest, |k| std::env::var_os(k)),
        Admission::Capped(_) => Vec::new(),
        Admission::CargoGone => {
            eprintln!("mmrc: cargo exited. Not running {}", path.display());
            return 1;
        }
    };
    env.extend(slot_env);
    admit::run(bin, rest, &env, &admission)
}

/// The test's crate if `bin` is a test or bench binary as cargo names and places them:
/// `<name>-<16 lowercase hex>` (plus `.exe` for Windows) in a `deps` dir, or in a unit's `out`
/// dir (cargo 1.100's build-dir layout). `cargo run` binaries are uplifted without the hash.
pub fn test_binary(bin: &Path) -> Option<String> {
    let file = bin.file_name()?.to_str()?;
    let file = file.strip_suffix(".exe").unwrap_or(file);
    let (name, hash) = file.rsplit_once('-')?;
    let hashed = hash.len() == 16
        && hash
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    let dir = bin.parent()?.file_name()?;
    (hashed && !name.is_empty() && (dir == "deps" || dir == "out")).then(|| name.to_string())
}

/// `RUST_TEST_THREADS` = `threads`, unless the user set it or passed `--test-threads`
/// (`getenv` reads the environment).
pub fn threads_env(
    threads: u32,
    args: &[OsString],
    getenv: impl Fn(&str) -> Option<OsString>,
) -> Vec<(String, String)> {
    let given = args.iter().any(|a| {
        let a: &OsStr = a;
        a == "--test-threads" || a.as_encoded_bytes().starts_with(b"--test-threads=")
    });
    if given || getenv("RUST_TEST_THREADS").is_some() {
        return Vec::new();
    }
    vec![("RUST_TEST_THREADS".to_string(), threads.max(1).to_string())]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_binaries_told_from_run_binaries() {
        let t = |p: &str| test_binary(Path::new(p));
        assert_eq!(
            t("/t/debug/deps/core_lib-0123456789abcdef").as_deref(),
            Some("core_lib")
        );
        // cargo 1.100's build-dir layout.
        assert_eq!(
            t("/t/debug/build/app/65fb11e5fb944317/out/it-b90b716c4b9a9f1e").as_deref(),
            Some("it")
        );
        assert_eq!(
            t("/t/release/deps/my-bench-00000000ffffffff").as_deref(),
            Some("my-bench")
        );
        assert_eq!(
            t(r"C:\t\debug\build\app\9f25d3a0747e59a2\out\app-9f25d3a0747e59a2.exe").as_deref(),
            (cfg!(windows)).then_some("app")
        );
        assert_eq!(
            t("/t/debug/deps/app-0123456789abcdef.exe").as_deref(),
            Some("app")
        );
        // `cargo run` binaries and examples are uplifted without the hash.
        assert_eq!(t("/t/debug/app"), None);
        assert_eq!(t("/t/debug/examples/demo"), None);
        assert_eq!(t("/t/debug/my-server-0123456789abcdef"), None);
        assert_eq!(t("/t/debug/deps/app-0123456789ABCDEF"), None);
        assert_eq!(t("/t/debug/deps/app-0123"), None);
        assert_eq!(t("/t/debug/app.exe"), None);
    }

    #[test]
    fn a_pooled_runs_program_builds_in_its_slot() {
        let bin = Path::new("/s/debug/app");
        let slot = |k: &str| k.starts_with("MMRC_").then(|| OsString::from("/s"));
        let set = |k: &str| (k.to_string(), "/s".to_string());
        assert_eq!(
            run_env(bin, slot),
            [set("CARGO_TARGET_DIR"), set("CARGO_BUILD_BUILD_DIR")]
        );
        // A test's: only `cargo run` names the build dir.
        let test = |k: &str| slot(k).filter(|_| k != RUN_BUILD_DIR_ENV);
        assert_eq!(run_env(bin, test), [set("CARGO_TARGET_DIR")]);
        assert!(run_env(bin, |_| None).is_empty());
        assert!(
            run_env(bin, |_| Some("/s".into())).is_empty(),
            "the user's own"
        );
        // Of a cargo that a build script of the pooled run started.
        assert!(run_env(Path::new("/inner/target/debug/app"), slot).is_empty());
    }

    #[test]
    fn test_threads_follow_the_grant_unless_given() {
        let none = |_: &str| None;
        let os = |v: &[&str]| v.iter().map(OsString::from).collect::<Vec<_>>();
        assert_eq!(
            threads_env(3, &os(&["--quiet"]), none),
            [("RUST_TEST_THREADS".to_string(), "3".to_string())]
        );
        assert!(threads_env(3, &os(&["--test-threads", "1"]), none).is_empty());
        assert!(threads_env(3, &os(&["--test-threads=1"]), none).is_empty());
        let set = |k: &str| (k == "RUST_TEST_THREADS").then(|| OsString::from("1"));
        assert!(threads_env(3, &[], set).is_empty());
    }
}
