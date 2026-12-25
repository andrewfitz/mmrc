//! Helpers tests share: the unit tests' (one copy, not one per module), and, with the test
//! hooks, [`netem`] for the integration tests too.

pub mod netem;

#[cfg(test)]
use crate::config::Paths;
#[cfg(test)]
use std::ffi::OsString;
#[cfg(test)]
use std::path::Path;

/// The running test is skipped, for want of `what`: said on stderr, or, where
/// `MMRC_TEST_NO_SKIP` is set (CI has every tool the tests use), its failure.
#[track_caller]
pub fn skip(what: &str) {
    if std::env::var_os("MMRC_TEST_NO_SKIP").is_some_and(|v| !v.is_empty()) {
        panic!("would be skipped: {what}");
    }
    eprintln!("skipped: {what}");
}

/// `c` (a `git`) without the `GIT_*` of our environment: a hook or a git command that runs the
/// tests sets `GIT_DIR` and the like, which win over the current dir.
pub fn without_git_env(c: &mut std::process::Command) -> &mut std::process::Command {
    for (k, _) in std::env::vars_os() {
        if k.to_string_lossy().starts_with("GIT_") {
            c.env_remove(k);
        }
    }
    c
}

/// `v` as an argv.
#[cfg(test)]
pub fn os(v: &[&str]) -> Vec<OsString> {
    v.iter().map(OsString::from).collect()
}

/// `p`, which starts with `/`, as an absolute path of this system: `C:<p>` on Windows, whose
/// slashes need no escaping in TOML.
#[cfg(test)]
pub fn abs(p: &str) -> String {
    let drive = if cfg!(windows) { "C:" } else { "" };
    format!("{drive}{p}")
}

/// State in `dir`, the socket `dir/<sock>`, and a config file that does not exist.
#[cfg(test)]
pub fn paths_in(dir: &Path, sock: &str) -> Paths {
    Paths {
        dir: dir.to_path_buf(),
        socket: dir.join(sock),
        config_file: dir.join("none.toml"),
    }
}

/// [`paths_in`] `d/state`, socket `d.sock`: a state dir the daemon creates itself.
#[cfg(test)]
pub fn state_paths(d: &Path) -> Paths {
    paths_in(&d.join("state"), "d.sock")
}
