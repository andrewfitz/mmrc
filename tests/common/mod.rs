//! Helpers shared by the integration tests. Each test binary uses only part of them.
#![allow(dead_code)]

// A test binary added to Cargo.toml without `required-features = ["test-hooks"]` fails loudly here
// without the feature, instead of silently skipping the hooks it needs.
#[cfg(not(feature = "test-hooks"))]
compile_error!("integration tests need --features test-hooks");

#[cfg(windows)]
pub mod console;
pub mod equiv;
#[cfg(unix)]
pub mod fakes;
#[cfg(windows)]
#[path = "fakes_windows.rs"]
pub mod fakes;
pub mod harness;
pub mod inproc;
pub mod loopback;
pub mod procs;
pub mod program;
pub mod scratch;
pub mod tokens;

/// The path of test `name` of module `module` (`module_path!()`) in its test binary, as `--exact`
/// takes it: for a test that runs another of its own binary.
pub fn test_path(module: &str, name: &str) -> String {
    match module.split_once("::") {
        Some((_, m)) => format!("{m}::{name}"),
        None => name.to_string(),
    }
}

/// Hands the `mmrc` binary's build ([`mmrc::BuildInfo`], read from its `--version --protocols`)
/// to the library before any test runs, as the binary does at start-up: in-process daemons and
/// peers then say the same build as the binary.
extern "C" fn set_build() {
    let Ok(out) = std::process::Command::new(env!("CARGO_BIN_EXE_mmrc"))
        .args(["--version", "--protocols"])
        .output()
    else {
        return;
    };
    let text = String::from_utf8_lossy(&out.stdout);
    let identity = text
        .lines()
        .next()
        .and_then(|l| l.rsplit_once(" ("))
        .and_then(|(_, b)| b.strip_suffix(')'));
    let time = text.lines().find_map(|l| l.strip_prefix("built "));
    let (Some(identity), Some(time)) = (identity, time) else {
        return;
    };
    mmrc::set_build(mmrc::BuildInfo {
        identity: String::leak(identity.to_string()),
        time: String::leak(time.trim().to_string()),
        checkout: env!("CARGO_MANIFEST_DIR"),
    });
}

/// [`set_build`], run by the loader as the test binary starts.
#[used]
#[cfg_attr(
    target_vendor = "apple",
    unsafe(link_section = "__DATA,__mod_init_func")
)]
#[cfg_attr(
    all(unix, not(target_vendor = "apple")),
    unsafe(link_section = ".init_array")
)]
#[cfg_attr(windows, unsafe(link_section = ".CRT$XCU"))]
static SET_BUILD: extern "C" fn() = set_build;
