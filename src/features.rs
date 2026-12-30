//! One feature set for a workspace's development builds (`features`, a part of `mmrc dev fast`,
//! [`crate::dev`]).
//!
//! Cargo picks a dependency's features from the packages a command names, so `cargo check -p a`
//! and `cargo check -p b` can build the same crate twice, and everything above it. With
//! `resolver.feature-unification = "workspace"` the whole workspace picks them, whatever is
//! named: every command builds what `cargo build --workspace` builds.
//!
//! A stable cargo has that behind an unstable flag, which opens to a cargo of the nightly
//! channel. [`CHANNEL`] tells that to cargo alone. `RUSTC_BOOTSTRAP` would do as well, but every
//! compiler, build script and program under cargo would see it.

use crate::choices::Choice;
use crate::dev::Mode;
use std::ffi::OsString;
use std::path::Path;

/// Cargo's channel, as cargo reads it before its own.
const CHANNEL: &str = "__CARGO_TEST_CHANNEL_OVERRIDE_DO_NOT_USE_THIS";

/// Set beside [`CHANNEL`] when mmrc set it, so [`forget`] leaves a user's own.
const OURS: &str = "MMRC_ONE_FEATURE_SET";

/// The first cargo trusted with it.
pub(crate) const SINCE: (u64, u64) = (1, 88);

/// The arguments that ask for it.
const CONFIGS: [&str; 4] = [
    "--config",
    "resolver.feature-unification=\"workspace\"",
    "--config",
    "unstable.feature-unification=true",
];

/// What the environment of the cargo run with [`with_args`] has.
pub(crate) const ENV: [(&str, &str); 2] = [(CHANNEL, "nightly"), (OURS, "1")];

/// `args` (an alias written out) with [`CONFIGS`].
pub(crate) fn with_args(args: &[OsString]) -> Vec<OsString> {
    crate::pool::with_configs(args, &CONFIGS.map(OsString::from))
}

/// Take [`ENV`] out of this process's environment: what a build script, a test or a program runs
/// is no part of the build.
///
/// # Safety
/// No other thread may run yet.
pub(crate) unsafe fn forget() {
    if std::env::var_os(OURS).is_some() {
        for (k, _) in ENV {
            // SAFETY: the caller's.
            unsafe { std::env::remove_var(k) };
        }
    }
}

/// Whether `cargo <args>` (an alias written out), run in `cwd`, builds with the workspace's
/// feature set.
pub(crate) fn wanted(args: &[OsString], cwd: &Path, state_dir: &Path) -> bool {
    let getenv = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty());
    if getenv("MMRC_DISABLE").is_some_and(|v| v == "1") || !fits(args, &getenv) {
        return false;
    }
    let env: Vec<(String, String)> = (std::env::var(Mode::ENV).ok())
        .map(|v| (Mode::ENV.to_string(), v))
        .into_iter()
        .collect();
    crate::dev::mode_of(state_dir, &env, cwd, None, 0).one_feature_set()
        && !crate::cargo_config::keeps_its_features(args, cwd, &getenv)
        && crate::cli::cargo::at_least(args, cwd, SINCE)
}

/// Whether `args` are a development build of this machine's platform that leaves the features to
/// the manifests. Not one for another platform: a crate for a device without `std` can't have
/// the features the rest of its workspace asks for.
fn fits(args: &[OsString], getenv: &dyn Fn(&str) -> Option<OsString>) -> bool {
    let nextest = crate::pool::is_nextest_run(args);
    let builds = crate::fetch::subcommand(args).is_some_and(|(_, s)| {
        matches!(
            s,
            "build" | "b" | "check" | "c" | "clippy" | "test" | "t" | "run" | "r" | "doc" | "d"
        )
    });
    let own = crate::fetch::own(args);
    let release = |a: &OsString| {
        let s = a.to_str().unwrap_or_default();
        s == "--release"
            || (s.strip_prefix('-'))
                .is_some_and(|s| s.contains('r') && s.chars().all(|c| matches!(c, 'q' | 'r' | 'v')))
    };
    let profile = if nextest {
        "--cargo-profile"
    } else {
        "--profile"
    };
    (builds || nextest)
        && !own.iter().any(release)
        && crate::pool::flag_value(args, profile).is_none_or(|p| p == "dev" || p == "test")
        && !own.iter().any(|a| a == "--no-default-features")
        && crate::pool::flag_value(args, "--target").is_none()
        && getenv("CARGO_BUILD_TARGET").is_none()
        && getenv("CARGO_RESOLVER_FEATURE_UNIFICATION").is_none()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::os;
    use std::ffi::OsStr;

    #[test]
    fn only_development_builds_for_this_platform() {
        let none = |_: &str| None;
        for a in [
            &["check", "-p", "a"][..],
            &["+nightly", "test"],
            &["clippy", "-v", "--", "-D", "warnings"],
            &["nextest", "run", "--profile", "ci"],
            &["build", "--profile", "dev", "--features", "x"],
            &["run", "-p", "a", "--", "--release", "--target", "x"],
        ] {
            assert!(fits(&os(a), &none), "{a:?}");
        }
        for a in [
            &["build", "--release"][..],
            &["build", "-vr"],
            &["test", "--profile", "ci"],
            &["test", "--profile=release"],
            &["nextest", "run", "--cargo-profile", "ci"],
            &["check", "--no-default-features"],
            &["build", "--target", "thumbv7em-none-eabi"],
            &["bench"],
            &["install", "x"],
            &["metadata"],
        ] {
            assert!(!fits(&os(a), &none), "{a:?}");
        }
        for var in ["CARGO_BUILD_TARGET", "CARGO_RESOLVER_FEATURE_UNIFICATION"] {
            let set = |k: &str| (k == var).then(|| OsString::from("x"));
            assert!(!fits(&os(&["check"]), &set), "{var}");
        }
    }

    /// Where the cargo that builds reads them: cargo hands clippy and nextest none of its own.
    #[test]
    fn the_configs_go_where_cargo_reads_them() {
        let at = |a: &[&str]| {
            let v = with_args(&os(a));
            v.iter().position(|x| x == OsStr::new(CONFIGS[1])).unwrap()
        };
        assert_eq!(at(&["check", "-p", "a"]), 1);
        assert_eq!(at(&["+nightly", "check"]), 2);
        assert_eq!(at(&["clippy", "-p", "a"]), 2);
        assert_eq!(at(&["nextest", "run"]), 3);
    }
}
