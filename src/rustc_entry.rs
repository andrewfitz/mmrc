//! `~/.mmrc/libexec/rustc`: a link to mmrc that cargo's `build.rustc` names (`mmrc setup`
//! writes it), so a cargo whose `RUSTC_WRAPPER` is empty still compiles through mmrc.
//!
//! mmrc run under this name finds the real rustc ([`real_rustc`]) and goes the wrapper's way
//! with it ([`crate::wrapper::main`]). The wrapper, handed this link as its rustc, puts the
//! real one in its place ([`substitute`]). Run with [`RAN_BY_MMRC`] in its environment (it is
//! the rustc some mmrc ran), it runs the real rustc directly, so the two never call each
//! other. `MMRC_DISABLE=1` runs the real rustc directly too (the wrapper's own switch). Only a
//! `RUSTC` set for cargo goes around the link.
//!
//! The link is not on `PATH`: a plain `rustc` stays rustup's or the system's. On Windows it is
//! `rustc.exe`, a hard link to mmrc (a copy across volumes) renewed when mmrc is replaced
//! ([`crate::activation::renew_links`]).

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

/// The link's file name: clippy-driver and other workspace wrappers take an argument whose
/// stem is `rustc` for the rustc they wrap.
pub const LINK: &str = "rustc";

/// The link's dir under `~/.mmrc`.
pub const DIR: &str = "libexec";

/// Set to `1` on every rustc mmrc's wrapper runs: the daemon tells compiles that ran outside
/// mmrc by its absence, and the link run with it runs the real rustc directly.
pub const RAN_BY_MMRC: &str = "MMRC_WRAPPED";

/// `$HOME/.mmrc/libexec/rustc` (`rustc.exe` on Windows): the link `build.rustc` names.
pub fn link_path() -> PathBuf {
    link_path_with(&|k| std::env::var_os(k))
}

/// [`link_path`] with the environment read through `getenv`.
pub fn link_path_with(getenv: &dyn Fn(&str) -> Option<OsString>) -> PathBuf {
    let bin = crate::activation::bin_dir_with(getenv);
    crate::activation::link_in(&bin.parent().unwrap_or(Path::new("/")).join(DIR), LINK)
}

/// Whether this process was run by mmrc as the rustc ([`RAN_BY_MMRC`]).
pub fn ran_by_mmrc() -> bool {
    std::env::var_os(RAN_BY_MMRC).is_some_and(|v| v == "1")
}

/// This mmrc binary, canonical.
fn me() -> PathBuf {
    std::env::current_exe()
        .and_then(std::fs::canonicalize)
        .unwrap_or_default()
}

/// Whether `p` names this link: its file name is [`LINK`] and it runs mmrc ([`is_mmrc`]).
pub fn is_link(p: &Path, me: &Path) -> bool {
    crate::sys::fs::is_program_named(p, LINK) && is_mmrc(p, me)
}

/// Whether `p` runs mmrc: it resolves to `me` (mmrc's binary, canonical); on Windows, where
/// the link is a hard link or a copy, it is the same program as `me`, or the link itself
/// ([`link_path`]) while it still holds a mmrc that was replaced since.
fn is_mmrc(p: &Path, me: &Path) -> bool {
    let Ok(c) = std::fs::canonicalize(p) else {
        return false;
    };
    if c == me {
        return true;
    }
    cfg!(windows)
        && (crate::sys::fs::same_program(&c, me)
            || std::fs::canonicalize(link_path()).is_ok_and(|l| l == c))
}

fn runnable(p: &Path) -> bool {
    crate::sys::fs::is_executable(p)
}

/// `p` if it runs a rustc that is not mmrc (`me`, canonical).
fn candidate(p: PathBuf, me: &Path) -> Option<PathBuf> {
    if !runnable(&p) {
        return None;
    }
    (!is_mmrc(&p, me)).then_some(p)
}

/// Whether `rustc` is rustup's proxy: `rustup` is in its dir, where both really are (Homebrew
/// links rustup's alone, or beside another formula's rustc).
pub(crate) fn is_proxy(rustc: &Path) -> bool {
    let dir = |p: &Path| Some(std::fs::canonicalize(p).ok()?.parent()?.to_path_buf());
    let rustup = rustc.with_file_name(crate::sys::fs::exe_name("rustup"));
    dir(&rustup).is_some_and(|d| dir(rustc) == Some(d))
}

/// The first rustc that is not mmrc (`me`, canonical) on the `PATH` read through `getenv`.
fn on_path(getenv: &dyn Fn(&str) -> Option<OsString>, me: &Path) -> Option<PathBuf> {
    std::env::split_paths(&getenv("PATH")?)
        .find_map(|d| candidate(crate::activation::link_in(&d, LINK), me))
}

/// Whether the rustc on `PATH` (none: in cargo's bin dir), read through `getenv`, is rustup's
/// proxy. `None`: there is no rustc.
pub fn from_rustup(getenv: &dyn Fn(&str) -> Option<OsString>) -> Option<bool> {
    let me = me();
    let home = crate::cargo_config::cargo_home(getenv).join("bin");
    on_path(getenv, &me)
        .or_else(|| candidate(crate::activation::link_in(&home, LINK), &me))
        .map(|p| is_proxy(&p))
}

/// The real rustc for an environment read through `getenv`, never mmrc (`me`, canonical):
///
/// 1. With `RUSTUP_TOOLCHAIN` (rustup's proxy sets it for cargo, from `+toolchain`,
///    `rust-toolchain.toml` or the default), that toolchain's rustc: `<path>/bin/rustc` for a
///    path, else `<RUSTUP_HOME>/toolchains/<name>[-<host>]/bin/rustc`. As cargo does, only if
///    the `rustc` on `PATH` is rustup's proxy or there is none: another one there (a nix shell
///    entered under a rustup cargo) is what this cargo compiles with.
/// 2. The first `rustc` on `PATH` (rustup's proxy keeps `rust-toolchain.toml` working).
/// 3. `<CARGO_HOME>/bin/rustc`, for a `PATH` without it.
pub fn real_rustc(getenv: &dyn Fn(&str) -> Option<OsString>, me: &Path) -> Option<PathBuf> {
    let set = |k: &str| getenv(k).filter(|v| !v.is_empty());
    let on_path = on_path(getenv, me);
    if let Some(tc) = set("RUSTUP_TOOLCHAIN")
        && on_path.as_deref().is_none_or(is_proxy)
    {
        let tc = PathBuf::from(tc);
        if tc.components().count() > 1 {
            if let Some(p) = candidate(crate::activation::link_in(&tc.join("bin"), LINK), me) {
                return Some(p);
            }
        } else {
            let home = set("RUSTUP_HOME").map_or_else(
                || {
                    crate::fsutil::cargos_home(getenv)
                        .unwrap_or_else(crate::fsutil::home_dir)
                        .join(".rustup")
                },
                PathBuf::from,
            );
            let name = tc.as_os_str().to_string_lossy().into_owned();
            let host = crate::remote::server::host_triple();
            for n in [name.clone(), format!("{name}-{host}")] {
                let p =
                    crate::activation::link_in(&home.join("toolchains").join(n).join("bin"), LINK);
                if let Some(p) = candidate(p, me) {
                    return Some(p);
                }
            }
        }
    }
    if on_path.is_some() {
        return on_path;
    }
    let cargo_home = crate::cargo_config::cargo_home(getenv);
    candidate(
        crate::activation::link_in(&cargo_home.join("bin"), LINK),
        me,
    )
}

/// `argv` (the wrapper's: tools, then rustc's arguments) with this link, as one of the first
/// two (`<rustc>`, or `<workspace wrapper> <rustc>`), replaced by the real rustc. Left as it
/// is if no real rustc is found: the link then runs, sees [`RAN_BY_MMRC`] and says so.
pub fn substitute(mut argv: Vec<OsString>) -> Vec<OsString> {
    let named = |a: &OsString| crate::sys::fs::is_program_named(Path::new(a), LINK);
    if !argv.iter().take(2).any(named) {
        return argv;
    }
    let me = me();
    for a in argv.iter_mut().take(2) {
        if named(a)
            && is_link(Path::new(a), &me)
            && let Some(real) = real_rustc(&|k| std::env::var_os(k), &me)
        {
            *a = real.into_os_string();
        }
    }
    argv
}

/// mmrc run as `rustc` (`args` exclude `argv[0]`): the compile through the wrapper with the
/// real rustc; run by mmrc ([`RAN_BY_MMRC`]), the real rustc itself. A leading `+toolchain`
/// is taken as rustup's proxy takes it.
pub fn main(args: &[OsString]) -> i32 {
    let mut args = args.to_vec();
    if let Some(tc) = args
        .first()
        .and_then(|a| a.to_str())
        .and_then(|a| a.strip_prefix('+'))
        .map(str::to_owned)
    {
        // SAFETY: no other thread runs yet; nothing reads the environment concurrently.
        unsafe { std::env::set_var("RUSTUP_TOOLCHAIN", &tc) };
        args.remove(0);
    }
    let me = me();
    let Some(real) = real_rustc(&|k| std::env::var_os(k), &me) else {
        eprintln!(
            "mmrc: no rustc found to run (RUSTUP_TOOLCHAIN's toolchain, PATH, $CARGO_HOME/bin) \
             other than mmrc's own link"
        );
        return 127;
    };
    if ran_by_mmrc() {
        return crate::wrapper::admit::exec(real.as_os_str(), &args, &[]);
    }
    let mut argv = vec![real.into_os_string()];
    argv.extend(args);
    crate::wrapper::main(argv)
}

/// Whether `argv0` is this link's name.
pub fn by_name(argv0: &OsStr) -> bool {
    crate::sys::fs::program_name(argv0) == Some(LINK)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::os::unix::fs::PermissionsExt;

    fn exe(p: &Path) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    struct World {
        _d: tempfile::TempDir,
        root: PathBuf,
        me: PathBuf,
        link: PathBuf,
    }

    fn world() -> World {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().canonicalize().unwrap();
        let me = root.join("inst/mmrc");
        exe(&me);
        let link = root.join("home/.mmrc/libexec/rustc");
        std::fs::create_dir_all(link.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&me, &link).unwrap();
        World {
            _d: d,
            root,
            me,
            link,
        }
    }

    fn env(pairs: &[(&str, &Path)]) -> HashMap<String, OsString> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.as_os_str().to_owned()))
            .collect()
    }

    fn real(w: &World, e: &HashMap<String, OsString>) -> Option<PathBuf> {
        real_rustc(&|k| e.get(k).cloned(), &w.me)
    }

    #[test]
    fn link_is_under_mmrc_home_off_path() {
        let e = env(&[("HOME", Path::new("/h"))]);
        let l = link_path_with(&|k| e.get(k).cloned());
        assert_eq!(l, PathBuf::from("/h/.mmrc/libexec/rustc"));
        assert_ne!(
            l.parent(),
            Some(crate::activation::bin_dir_with(&|k| e.get(k).cloned()).as_path())
        );
    }

    /// `RUSTUP_TOOLCHAIN` left by an outer cargo, under which another rustc was put first on
    /// `PATH` (a nix shell, say): cargo compiles with that one, and so does the link. rustup's
    /// proxy there names the toolchain, linked from its keg too.
    #[test]
    fn path_rustc_that_is_not_rustups_wins() {
        let w = world();
        let tc = w.root.join("rustup/toolchains/stable/bin/rustc");
        exe(&tc);
        let shell = w.root.join("shell");
        exe(&shell.join("rustc"));
        let keg = w.root.join("keg");
        exe(&keg.join("rustc"));
        exe(&keg.join("rustup"));
        let brew = w.root.join("brew");
        std::fs::create_dir_all(&brew).unwrap();
        for t in ["rustc", "rustup"] {
            std::os::unix::fs::symlink(keg.join(t), brew.join(t)).unwrap();
        }
        let from = |dirs: &[&Path]| {
            let e = env(&[
                ("RUSTUP_HOME", &w.root.join("rustup")),
                ("RUSTUP_TOOLCHAIN", Path::new("stable")),
                ("PATH", Path::new(&std::env::join_paths(dirs).unwrap())),
                ("HOME", &w.root.join("home")),
            ]);
            (real(&w, &e), from_rustup(&|k| e.get(k).cloned()))
        };
        assert_eq!(
            from(&[&shell, &brew]),
            (Some(shell.join("rustc")), Some(false))
        );
        assert_eq!(from(&[&brew, &shell]), (Some(tc.clone()), Some(true)));
        assert_eq!(from(&[&keg]), (Some(tc.clone()), Some(true)));
        // Another formula's rustc beside a linked rustup is not a proxy.
        std::fs::remove_file(brew.join("rustc")).unwrap();
        std::os::unix::fs::symlink(shell.join("rustc"), brew.join("rustc")).unwrap();
        assert_eq!(from(&[&brew]), (Some(brew.join("rustc")), Some(false)));
        assert_eq!(from(&[&w.root]), (Some(tc), None));
    }

    /// rustup's toolchain by name (with or without the host), or by path, before its proxy on
    /// `PATH`.
    #[test]
    fn rustup_toolchain_first() {
        let w = world();
        let rh = w.root.join("rustup");
        let host = crate::remote::server::host_triple();
        let stable = rh.join(format!("toolchains/stable-{host}/bin/rustc"));
        exe(&stable);
        let custom = w.root.join("custom");
        exe(&custom.join("bin/rustc"));
        let on_path = w.root.join("pathbin");
        exe(&on_path.join("rustc"));
        exe(&on_path.join("rustup"));
        let mut e = env(&[
            ("RUSTUP_HOME", &rh),
            ("RUSTUP_TOOLCHAIN", Path::new("stable")),
            ("PATH", &on_path),
            ("HOME", &w.root.join("home")),
        ]);
        assert_eq!(real(&w, &e), Some(stable.clone()));
        e.insert("RUSTUP_TOOLCHAIN".into(), format!("stable-{host}").into());
        assert_eq!(real(&w, &e), Some(stable));
        e.insert("RUSTUP_TOOLCHAIN".into(), custom.clone().into());
        assert_eq!(real(&w, &e), Some(custom.join("bin/rustc")));
        // A toolchain rustup names that is not installed: the proxy on PATH says so.
        e.insert("RUSTUP_TOOLCHAIN".into(), "nightly".into());
        assert_eq!(real(&w, &e), Some(on_path.join("rustc")));
    }

    /// The link itself, and any other `rustc` that resolves to mmrc, is never the real one:
    /// the next on `PATH`, else `<CARGO_HOME>/bin/rustc`, else none (no loop).
    #[test]
    fn never_mmrc_itself() {
        let w = world();
        let other = w.root.join("other");
        std::fs::create_dir_all(&other).unwrap();
        std::os::unix::fs::symlink(&w.link, other.join("rustc")).unwrap();
        let sys = w.root.join("sys");
        exe(&sys.join("rustc"));
        let path = std::env::join_paths([w.link.parent().unwrap(), &other, &sys]).unwrap();
        let ch = w.root.join("cargo-home");
        let mut e = env(&[
            ("PATH", Path::new(&path)),
            ("CARGO_HOME", &ch),
            ("HOME", &w.root.join("home")),
        ]);
        assert_eq!(real(&w, &e), Some(sys.join("rustc")));
        let path = std::env::join_paths([w.link.parent().unwrap(), &other]).unwrap();
        e.insert("PATH".into(), path.clone());
        assert_eq!(real(&w, &e), None, "only mmrc's own links");
        exe(&ch.join("bin/rustc"));
        assert_eq!(real(&w, &e), Some(ch.join("bin/rustc")));
        // A RUSTUP_TOOLCHAIN path whose rustc is the link: skipped too.
        e.insert("RUSTUP_TOOLCHAIN".into(), w.root.join("home/.mmrc").into());
        std::fs::create_dir_all(w.root.join("home/.mmrc/bin")).unwrap();
        std::os::unix::fs::symlink(&w.me, w.root.join("home/.mmrc/bin/rustc")).unwrap();
        assert_eq!(real(&w, &e), Some(ch.join("bin/rustc")));
    }

    #[test]
    fn link_recognised_by_name_and_target() {
        let w = world();
        assert!(is_link(&w.link, &w.me));
        let named_else = w.root.join("home/.mmrc/libexec/rustc-x");
        std::os::unix::fs::symlink(&w.me, &named_else).unwrap();
        assert!(!is_link(&named_else, &w.me));
        let real = w.root.join("sys/rustc");
        exe(&real);
        assert!(!is_link(&real, &w.me));
        assert!(by_name(OsStr::new("/x/rustc")));
        assert!(!by_name(OsStr::new("/x/mmrc")));
    }
}
