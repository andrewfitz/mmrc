//! mmrc: compile each Rust unit once across target directories and machines.
// Test helpers of the Unix-only tests are unused in a Windows test build.
#![cfg_attr(all(test, windows), allow(dead_code))]

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
compile_error!("mmrc supports macOS, Linux and Windows");

pub mod activation;
pub mod args;
pub mod away;
pub mod bitscan;
pub mod bounded;
pub mod buildtools;
pub mod cachekey;
pub mod cargo_config;
pub mod choices;
pub mod cli;
pub mod config;
pub mod cross;
pub mod daemon;
pub mod depinfo;
pub mod dev;
pub mod envutil;
pub mod extras;
pub mod farm;
pub mod features;
pub mod fetch;
pub mod firewall;
pub mod fsutil;
pub mod hashcache;
pub mod incremental;
pub mod key;
pub mod log;
pub mod mark;
pub mod net;
pub mod notice;
pub mod offload;
pub mod outputs;
pub mod owndir;
pub mod placement;
pub mod platforms;
pub mod pool;
pub mod power;
pub mod protocol;
pub mod reexec;
pub mod remote;
pub mod rustc_entry;
pub mod scripts;
pub mod seal;
pub mod search_dirs;
pub mod service;
pub mod setup;
pub mod signing;
pub mod spawn;
pub mod storage;
pub mod store;
pub mod sys;
#[cfg(any(test, feature = "test-hooks"))]
pub mod test_util;
pub mod toolchain;
pub mod trampoline;
pub mod uninstall;
pub mod variants;
#[cfg(test)]
mod wire;
pub mod wrapper;

/// A BLAKE3 digest.
pub type Digest = [u8; 32];

/// What a binary knows of the build it is part of (`build.rs` and cargo set it for every
/// target of the package): handed to the library at start-up ([`set_build`]), so that the
/// library's own compile holds none of it. [`build_info!`] makes it in the calling crate.
#[derive(Clone, Copy, Debug)]
pub struct BuildInfo {
    /// `git describe --always --dirty --abbrev=12 --long` of the checkout it was built from,
    /// else the package version.
    pub identity: &'static str,
    /// When its sources were committed, seconds since the epoch, as text (the build's own time
    /// for uncommitted sources).
    pub time: &'static str,
    /// The package dir it was built from.
    pub checkout: &'static str,
}

/// The [`BuildInfo`] of the crate this is expanded in.
#[macro_export]
macro_rules! build_info {
    () => {
        $crate::BuildInfo {
            identity: env!("BUILD_IDENTITY"),
            time: env!("BUILD_TIME"),
            checkout: env!("CARGO_MANIFEST_DIR"),
        }
    };
}

static BUILD_INFO: std::sync::OnceLock<BuildInfo> = std::sync::OnceLock::new();

/// Record the build this process is part of; the first call wins. Until then [`build`] is
/// the package version, [`build_time`] 0 and [`build_checkout`] `None`.
pub fn set_build(b: BuildInfo) {
    let _ = BUILD_INFO.set(b);
}

/// This build's identity ([`BuildInfo::identity`]). Sent in every hello.
pub fn build() -> &'static str {
    BUILD_INFO
        .get()
        .map_or(env!("CARGO_PKG_VERSION"), |b| b.identity)
}

/// The checkout this build was made from ([`BuildInfo::checkout`]), if known.
pub fn build_checkout() -> Option<&'static std::path::Path> {
    BUILD_INFO.get().map(|b| std::path::Path::new(b.checkout))
}

/// A hash of what in the sources defines what this build sends and stores (`src/wire.rs`): two
/// builds with the same protocols and a different wire can't talk. Sent in every hello.
pub const WIRE: &str = env!("BUILD_WIRE");

/// When this build's sources were committed, seconds since the epoch ([`BuildInfo::time`]).
/// Of two builds that can't talk, the later one is newer. Sent in every hello.
pub fn build_time() -> u64 {
    BUILD_INFO
        .get()
        .and_then(|b| b.time.parse().ok())
        .unwrap_or(0)
}

/// The wire hash as a number ([`WIRE`]).
pub fn wire() -> u64 {
    u64::from_str_radix(WIRE, 16).unwrap_or(0)
}

// Dependencies used across modules: clap (the CLI), object (the debug-map scan), signal-hook,
// socket2 (the listeners), mdns-sd (the discovery).
use clap as _;
#[cfg(feature = "discovery")]
use mdns_sd as _;
use object as _;
use signal_hook as _;
use socket2 as _;
