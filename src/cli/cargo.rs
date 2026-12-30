//! The `cargo` shim: `~/.mmrc/bin/cargo`, a link to mmrc first on the login `PATH`. Plain
//! `cargo` keeps cargo's own target dir; with `[cargo] pool = true` it reaches the
//! target-dir pool, fetch-once and the overlay as `mmrc cargo` does. While another cargo holds
//! the checkout's build dir, `check`, `clippy`, `test`, `bench`, `run` and `nextest run` take a
//! free pool slot instead of waiting (`[cargo] when_busy`, default on;
//! [`crate::pool::would_wait`]). An alias (`cargo xtask`) counts as what it stands for.
//!
//! The real cargo is the first `cargo` on `PATH` that is not mmrc (normally rustup's proxy
//! in `~/.cargo/bin`). Every child sees `MMRC_REAL_CARGO` = it and a `PATH` without the
//! shim, so nothing it runs comes back here. Build-like subcommands go through the pool
//! ([`crate::pool::main`]); everything else, and any case where mmrc is off or not set up,
//! is the real cargo `exec`d with the same arguments: the shim never turns a working `cargo`
//! into a failing one.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

/// The subcommands that go through the pool, with cargo's built-in aliases of them.
const ROUTED: &[&str] = &[
    "build", "check", "test", "clippy", "run", "bench", "doc", "b", "c", "t", "r", "d",
];

/// `MMRC_REAL_CARGO`: the real cargo, for every process under the shim.
pub const REAL_CARGO_ENV: &str = "MMRC_REAL_CARGO";

/// `MMRC_SHIM_DEPTH`: how many shims this process descends from (inherited, one more per
/// shim). From [`MAX_DEPTH`] on the shim only `exec`s the real cargo, unrouted: something
/// keeps leading back to it.
pub const DEPTH_ENV: &str = "MMRC_SHIM_DEPTH";

/// The depth from which the shim routes nothing (no real nesting comes near it).
pub const MAX_DEPTH: u32 = 16;

/// The depth at which the shim stops with an error: a loop through a
/// wrapper that runs `cargo` as a child (a new pid each pass) would otherwise grow forever.
pub const STOP_DEPTH: u32 = 32;

/// `MMRC_SHIM_QUIET`: set for the shim's own `cargo -V` check. A shim reached from it stops
/// without the loop error: the command being checked reports the loop itself.
pub const QUIET_ENV: &str = "MMRC_SHIM_QUIET";

/// `MMRC_SHIM_EXEC`: `<pid>` then, a line each, what the shim `exec`d in that process as
/// the real cargo. A shim that finds its own pid there (on Windows its parent's:
/// [`crate::sys::execd_by`]) was started by that `exec`: those are mmrc, never taken again
/// (needs no `current_exe`).
pub const EXEC_ENV: &str = "MMRC_SHIM_EXEC";

/// What earlier shims of this process `exec`d (from [`EXEC_ENV`] = `v`, pid `pid`).
fn execd_here(v: Option<&OsStr>, pid: u32) -> Vec<PathBuf> {
    let Some(v) = v.and_then(OsStr::to_str) else {
        return Vec::new();
    };
    let mut lines = v.split('\n');
    if lines.next().and_then(|p| p.parse::<u32>().ok()) != Some(pid) {
        return Vec::new();
    }
    lines.filter(|l| !l.is_empty()).map(PathBuf::from).collect()
}

/// A file's identity, through symlinks: (device, inode).
fn identity(p: &Path) -> Option<(u64, u64)> {
    crate::sys::fs::file_id(p).ok()
}

fn executable(p: &Path) -> bool {
    crate::sys::fs::is_executable(p)
}

/// Whether the `cargo` at `p` is a link to some mmrc: the shim of another installation, too.
fn is_a_shim(p: &Path) -> bool {
    p.canonicalize()
        .is_ok_and(|t| t.file_name() == Some(crate::sys::fs::exe_name("mmrc").as_ref()))
}

/// The real cargo on this process's `PATH` ([`find_real`]).
pub(crate) fn real_on_path() -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    let me = std::env::current_exe().ok().and_then(|e| identity(&e));
    let hint = home_cargo();
    find_real(
        &path,
        &crate::activation::bin_dir(),
        me,
        &[],
        Some(hint.as_os_str()),
    )
    .0
}

/// Put rustup's dir last on this process's `PATH` if that has no real cargo: the tools a command
/// is run through (cargo-zigbuild) look for cargo and rustc there. [`shim`] does the same.
pub(crate) fn have_cargo_on_path() {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let me = std::env::current_exe().ok().and_then(|e| identity(&e));
    if find_real(&path, &crate::activation::bin_dir(), me, &[], None)
        .0
        .is_some()
    {
        return;
    }
    let cargo = home_cargo();
    let Some(dir) = cargo
        .parent()
        .filter(|_| executable(&cargo) && !is_a_shim(&cargo))
    else {
        return;
    };
    let all = std::env::split_paths(&path).chain([dir.to_path_buf()]);
    if let Ok(all) = std::env::join_paths(all) {
        // SAFETY: nothing else runs yet (`mmrc cargo` calls it before it starts any thread).
        unsafe { std::env::set_var("PATH", all) };
    }
}

/// Where rustup puts cargo: used when no `PATH` entry has one (a shell profile that names only
/// the shim's dir, a service's bare `PATH`).
fn home_cargo() -> PathBuf {
    crate::cargo_config::cargo_home(&|k| std::env::var_os(k))
        .join("bin")
        .join(crate::sys::fs::exe_name("cargo"))
}

/// The real cargo and the `PATH` without the shim, from `path`: entries that are the shim's dir
/// `bin_dir` (by any name) or hold a `cargo` that is mmrc itself (`me`, a link to any mmrc, or
/// one of `execd`: what this process already `exec`d as cargo) are left out. `hint`
/// (`MMRC_REAL_CARGO`, set by an outer shim, else [`home_cargo`]) counts only where that `PATH` has no cargo: a
/// nested shell or tool may have put another toolchain first since. Its dir is then the last of
/// that `PATH`.
pub fn find_real(
    path: &OsStr,
    bin_dir: &Path,
    me: Option<(u64, u64)>,
    execd: &[PathBuf],
    hint: Option<&OsStr>,
) -> (Option<PathBuf>, OsString) {
    let bin_dir = bin_dir.canonicalize().ok();
    let execd: Vec<_> = execd.iter().filter_map(|p| identity(p)).collect();
    let is_me = |p: &Path| {
        let id = identity(p);
        (me.is_some() && id == me) || id.is_some_and(|id| execd.contains(&id)) || is_a_shim(p)
    };
    let mut kept: Vec<PathBuf> = std::env::split_paths(path)
        .filter(|e| {
            let shim_dir = bin_dir.is_some() && e.canonicalize().ok() == bin_dir;
            !shim_dir && !is_me(&e.join(crate::sys::fs::exe_name("cargo")))
        })
        .collect();
    let on_path = kept
        .iter()
        .filter(|e| !e.as_os_str().is_empty())
        .map(|e| e.join(crate::sys::fs::exe_name("cargo")))
        .find(|c| executable(c));
    let real = on_path.or_else(|| {
        let hinted = hint
            .filter(|h| !h.is_empty())
            .map(PathBuf::from)
            .filter(|h| executable(h) && !is_me(h));
        // The tools cargo is run through look for it, and for rustc, on `PATH`.
        kept.extend(
            hinted
                .as_deref()
                .and_then(Path::parent)
                .map(Path::to_path_buf),
        );
        hinted
    });
    let cleaned = std::env::join_paths(&kept).unwrap_or_else(|_| path.to_owned());
    (real, cleaned)
}

/// Whether `args` (an alias written out) go through the pool.
pub fn routed(args: &[OsString]) -> bool {
    crate::fetch::subcommand(args).is_some_and(|(_, s)| ROUTED.contains(&s))
}

/// `cargo <args>` run as the shim.
pub fn shim(args: &[OsString]) -> i32 {
    crate::daemon::server::raise_nofile_for_cargo();
    // Under a pooled run's `CARGO_HOME` overlay (a build script or test running `cargo`): the
    // real `CARGO_HOME` back, for every cargo this runs, straight or pooled.
    crate::pool::restore_real_cargo_home();
    // Nor under a build with one feature set: this one's features are worked out below.
    // SAFETY: nothing else runs yet (the shim is dispatched before any thread starts).
    unsafe { crate::features::forget() };
    let me = std::env::current_exe().ok().and_then(|e| identity(&e));
    #[cfg(feature = "test-hooks")]
    let me = me.filter(|_| std::env::var_os("MMRC_TEST_NO_CURRENT_EXE").is_none());
    let depth: u32 = std::env::var(DEPTH_ENV)
        .ok()
        .and_then(|d| d.parse().ok())
        .unwrap_or(0);
    if depth >= STOP_DEPTH {
        if std::env::var_os(QUIET_ENV).is_some() {
            return 126;
        }
        eprintln!(
            "mmrc: cargo shim loop ({DEPTH_ENV}={depth}): the cargo it finds leads back to \
             it. Put the real cargo first on PATH or remove {}",
            crate::activation::bin_dir().display()
        );
        return 126;
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    let hint = std::env::var_os(REAL_CARGO_ENV)
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| home_cargo().into_os_string());
    let mut execd = execd_here(
        std::env::var_os(EXEC_ENV).as_deref(),
        crate::sys::execd_by() as u32,
    );
    let (real, cleaned) = find_real(
        &path,
        &crate::activation::bin_dir(),
        me,
        &execd,
        Some(&hint),
    );
    let Some(real) = real else {
        eprintln!(
            "mmrc: no cargo on PATH but mmrc's shim. Install Rust (rustup) or remove {}",
            crate::activation::bin_dir().display()
        );
        return 127;
    };
    execd.push(real.clone());
    let mut exec_note = std::process::id().to_string();
    for p in &execd {
        exec_note.push('\n');
        exec_note.push_str(&p.to_string_lossy());
    }
    // SAFETY: nothing else runs yet (the shim is dispatched before any thread starts).
    unsafe {
        std::env::set_var(REAL_CARGO_ENV, &real);
        std::env::set_var("PATH", &cleaned);
        std::env::set_var(DEPTH_ENV, (depth + 1).to_string());
        std::env::set_var(EXEC_ENV, exec_note);
    }
    let off = std::env::var_os("MMRC_DISABLE").is_some_and(|v| v == "1");
    let paths = crate::config::paths();
    // Off, not set up, not a build, or this deep in shims (something on PATH keeps leading
    // back here; m-c): the real cargo, as it was asked.
    if off || !paths.dir.is_dir() || depth >= MAX_DEPTH {
        return exec_real(&real, args);
    }
    // For another platform: on a machine that is it.
    let args = match super::elsewhere::elsewhere_plain(args.to_vec()) {
        super::elsewhere::Left::Cargo(args) => args,
        super::elsewhere::Left::Exit(code) => return code,
    };
    let args = args.as_slice();
    let spelled =
        crate::cargo_config::without_alias(args, &crate::pool::run_dir(args), &crate::fetch::env);
    let routed = routed(&spelled);
    if !routed && !crate::pool::movable(&spelled) {
        return exec_real(&real, args);
    }
    // A project with a rustc wrapper of its own gets cargo untouched.
    let Some(inv) = invocation_args(args) else {
        return exec_real(&real, args);
    };
    // The pool only when configured (owner): plain cargo keeps its target dir.
    // It takes this answer rather than working it out again.
    let cfg = crate::config::Config::load_or_last_good(&paths).0;
    if cfg.cargo_pool() && (routed || crate::pool::is_nextest_run(&spelled)) {
        crate::log::init_cli();
        return crate::pool::main_with(args.to_vec(), Some(Some(inv)), None);
    }
    // Another cargo holds the checkout's build dir: a free slot instead of the wait. Only for
    // a cargo started outside cargo (depth 0).
    if depth == 0
        && cfg.cargo_when_busy()
        && let Some(own) = crate::pool::would_wait(&spelled, &paths.dir)
    {
        crate::log::init_cli();
        return crate::pool::main_with(args.to_vec(), Some(Some(inv)), Some(own));
    }
    let one_set = crate::features::wanted(&spelled, &crate::pool::run_dir(args), &paths.dir);
    let args = if one_set {
        for (k, v) in crate::features::ENV {
            // SAFETY: as above.
            unsafe { std::env::set_var(k, v) };
        }
        crate::features::with_args(&spelled)
    } else {
        args.to_vec()
    };
    if !routed {
        return exec_real(&real, &args);
    }
    exec_real(&real, &crate::cargo_config::with_config_args(&args, &inv.0))
}

/// The `--config` arguments mmrc adds to `cargo <args>` here (the runner `mmrc run`,
/// `build.rustdoc`, each unless already set), and whether a config or variable names mmrc as the
/// rustc wrapper already. `None`: the project uses a rustc wrapper of its own, and cargo runs
/// untouched.
pub fn invocation_args(args: &[OsString]) -> Option<(Vec<OsString>, bool)> {
    let cwd = std::env::current_dir().ok()?;
    let cwd = match directory_arg(args) {
        Some(d) => cwd.join(d),
        None => cwd,
    };
    let env: Vec<_> = std::env::vars_os().collect();
    let inv = crate::cargo_config::invocation(args, &cwd, &env);
    let crate::cargo_config::Invocation::Admit { wrapper, .. } = inv else {
        return None;
    };
    // `--config KEY=VALUE` is cargo 1.63's: an older (or unknown) cargo gets nothing added,
    // so its tests and docs run unadmitted, as with plain cargo.
    if !takes_config_args(args, &cwd) {
        return Some((Vec::new(), wrapper));
    }
    let me = crate::service::mmrc_program().ok();
    let rustdoc = crate::cargo_config::rustdoc_link();
    Some((inv.config_args(me.as_deref(), rustdoc.as_deref()), wrapper))
}

/// The first cargo that takes `--config KEY=VALUE`.
pub(crate) const CONFIG_ARGS_SINCE: (u64, u64) = (1, 63);

/// (major, minor) of a `cargo -V` line (`cargo 1.62.0 (…)`, `cargo 1.90.0-nightly (…)`).
fn parse_version(line: &str) -> Option<(u64, u64)> {
    let v = line
        .trim()
        .strip_prefix("cargo ")?
        .split_whitespace()
        .next()?;
    let mut parts = v.split(['.', '-']);
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    Some((major, minor))
}

/// Whether the cargo that `cargo <args>` in `cwd` runs takes `--config KEY=VALUE`.
fn takes_config_args(args: &[OsString], cwd: &Path) -> bool {
    at_least(args, cwd, CONFIG_ARGS_SINCE)
}

/// Whether the cargo that `cargo <args>` in `cwd` runs is version `since` or newer
/// ([`cargo_version`]; a yes is remembered, [`Known`]). Unknown: no.
pub(crate) fn at_least(args: &[OsString], cwd: &Path, since: (u64, u64)) -> bool {
    let known = Known::of(args, cwd, since);
    if known.as_ref().is_some_and(Known::fresh) {
        return true;
    }
    let takes = cargo_version(args, cwd).is_some_and(|v| v >= since);
    if takes && let Some(k) = known {
        k.write();
    }
    takes
}

/// The state dir's dir of cargos known to be new enough ([`at_least`]).
pub(crate) const KNOWN_DIR: &str = "cargo-config-args";

/// How long [`Known`] counts.
const KNOWN_FOR: std::time::Duration = std::time::Duration::from_secs(24 * 3600);

/// `<state dir>/`[`KNOWN_DIR`]`/<hash>`: the cargo of one place is new enough, so
/// not every plain cargo command starts one just for its version. Named by all that picks the
/// cargo: the program, and what rustup goes by (`+toolchain`, `RUSTUP_TOOLCHAIN`, its settings,
/// the toolchain files above the dir, the dir). It tells no more than that: what a newer cargo
/// differs in ([`cargo_version`]'s other users) is asked each time.
struct Known(PathBuf);

impl Known {
    /// `None` for a cargo that may pick another one by rules of its own (a script, a version
    /// manager's shim).
    fn of(args: &[OsString], cwd: &Path, since: (u64, u64)) -> Option<Known> {
        let cargo = PathBuf::from(crate::pool::cargo_bin());
        let real = cargo.canonicalize().ok()?;
        let rustups = crate::rustc_entry::is_proxy(&cargo);
        if !rustups {
            let name = crate::sys::fs::exe_name("cargo");
            let mut start = [0; 2];
            std::fs::File::open(&real)
                .and_then(|mut f| std::io::Read::read_exact(&mut f, &mut start))
                .ok()?;
            if real.file_name() != Some(OsStr::new(&name)) || &start == b"#!" {
                return None;
            }
        }
        let mut h = blake3::Hasher::new();
        let mut part = |b: &[u8]| {
            h.update(&(b.len() as u64).to_le_bytes());
            h.update(b);
        };
        part(format!("{since:?}").as_bytes());
        let m = real.metadata().ok()?;
        part(real.as_os_str().as_encoded_bytes());
        part(format!("{} {:?}", m.len(), m.modified().ok()?).as_bytes());
        part(cwd.as_os_str().as_encoded_bytes());
        let plus = args
            .first()
            .filter(|a| a.as_encoded_bytes().starts_with(b"+"));
        let var = std::env::var_os("RUSTUP_TOOLCHAIN");
        for v in [plus, var.as_ref()] {
            part(v.map_or(b"", |v| v.as_encoded_bytes()));
        }
        let home = std::env::var_os("RUSTUP_HOME")
            .filter(|v| !v.is_empty())
            .map(|v| cwd.join(v))
            .unwrap_or_else(|| crate::fsutil::home_dir().join(".rustup"));
        part(&std::fs::read(home.join("settings.toml")).unwrap_or_default());
        for d in cwd.ancestors() {
            for f in ["rust-toolchain", "rust-toolchain.toml"] {
                part(&std::fs::read(d.join(f)).unwrap_or_default());
            }
        }
        let hex = h.finalize().to_hex();
        let dir = crate::config::paths().dir.join(KNOWN_DIR);
        Some(Known(dir.join(&hex[..32])))
    }

    fn fresh(&self) -> bool {
        std::fs::metadata(&self.0)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age < KNOWN_FOR)
    }

    /// Write it, removing those that no longer count. Best effort; nothing in a state dir that is
    /// refused ([`crate::config::create_state_dir`]), where the dir may lead anywhere.
    fn write(&self) {
        let Some(dir) = self.0.parent() else { return };
        if (dir.parent()).is_none_or(|state| crate::config::create_state_dir(state).is_err()) {
            return;
        }
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            if !Known(e.path()).fresh() {
                let _ = std::fs::remove_file(e.path());
            }
        }
        if std::fs::create_dir_all(dir).is_ok()
            && let Ok(f) = std::fs::File::create(&self.0)
        {
            let _ = f.set_modified(std::time::SystemTime::now());
        }
    }
}

/// (major, minor) of the cargo that `cargo <args>` in `cwd` runs: its `cargo -V`, with the same
/// `+toolchain`, cwd and environment. Asked by every invocation (rustup's resolution is too
/// rich to memoize across them), but once per process for each cargo, toolchain and cwd: the
/// shim, the pool it hands over to and the pool's overlay check share one answer. `None` if it
/// can't be read.
pub(crate) fn cargo_version(args: &[OsString], cwd: &Path) -> Option<(u64, u64)> {
    type Asked = ((OsString, Option<OsString>, PathBuf), Option<(u64, u64)>);
    static ASKED: std::sync::Mutex<Vec<Asked>> = std::sync::Mutex::new(Vec::new());
    let cargo = crate::pool::cargo_bin();
    let plus = args
        .first()
        .filter(|a| a.as_encoded_bytes().starts_with(b"+"))
        .cloned();
    let key = (cargo, plus, cwd.to_path_buf());
    let known = ASKED
        .lock()
        .ok()
        .and_then(|g| g.iter().find(|(k, _)| *k == key).map(|(_, v)| *v));
    if let Some(v) = known {
        return v;
    }
    let v = ask_version(&key.0, key.1.as_deref(), cwd);
    if let Ok(mut g) = ASKED.lock() {
        g.push((key, v));
    }
    v
}

/// `<cargo> [+toolchain] -V` in `cwd`, parsed.
fn ask_version(cargo: &OsStr, plus: Option<&OsStr>, cwd: &Path) -> Option<(u64, u64)> {
    let mut c = std::process::Command::new(cargo);
    c.args(plus);
    // A cargo that leads back to the shim (a spawn loop) stops one level down, quietly: the
    // check never re-enters the loop. A real cargo ignores both.
    c.env(DEPTH_ENV, (STOP_DEPTH - 1).to_string())
        .env(QUIET_ENV, "1");
    // stderr shown: rustup may install a pinned toolchain first, as cargo itself would.
    c.arg("-V")
        .current_dir(cwd)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::inherit())
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| parse_version(&String::from_utf8_lossy(&o.stdout)))
}

/// `-C <dir>` (cargo's working-directory option: `-C dir`, `-Cdir`, `--directory dir`,
/// `--directory=dir`), before the subcommand. The values of the other global options that take
/// one (`--config f.toml -C dir build`) are passed over, not taken for the subcommand.
pub(crate) fn directory_arg(args: &[OsString]) -> Option<&OsStr> {
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let s = a.to_str()?;
        if s == "-C" || s == "--directory" {
            return it.next().map(OsString::as_os_str);
        }
        if let Some(d) = s.strip_prefix("--directory=") {
            return Some(OsStr::new(d));
        }
        if let Some(d) = s.strip_prefix("-C").filter(|d| !d.is_empty()) {
            return Some(OsStr::new(d));
        }
        if crate::fetch::GLOBAL_WITH_VALUE.contains(&s) {
            it.next();
        } else if !s.starts_with('+') && !s.starts_with('-') {
            return None;
        }
    }
    None
}

/// `exec` the real cargo with `args`. Returns only if it can't be executed.
fn exec_real(real: &Path, args: &[OsString]) -> i32 {
    let err = crate::sys::exec(std::process::Command::new(real).args(args));
    eprintln!("mmrc: could not execute {}: {err}", real.display());
    if err.kind() == std::io::ErrorKind::NotFound {
        127
    } else {
        126
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::os;

    #[test]
    fn build_like_subcommands_routed() {
        for a in [
            &["build"][..],
            &["+nightly", "test", "-p", "x"],
            &["b"],
            &["doc"],
            &["-v", "build"],
            &["--config", "a=1", "build"],
        ] {
            assert!(routed(&os(a)), "{a:?}");
        }
        for a in [
            &["fmt"][..],
            &["+nightly"],
            &[],
            &["-v"],
            &["install", "x"],
            &["metadata"],
        ] {
            assert!(!routed(&os(a)), "{a:?}");
        }
    }

    #[test]
    fn cargo_versions_parsed() {
        assert_eq!(
            parse_version("cargo 1.62.0 (a748cf5a3 2022-06-08)\n"),
            Some((1, 62))
        );
        assert_eq!(parse_version("cargo 1.90.0-nightly (x)"), Some((1, 90)));
        assert_eq!(parse_version("cargo 1.100.1"), Some((1, 100)));
        assert_eq!(parse_version("rustup 1.27"), None);
        assert_eq!(parse_version(""), None);
        assert!((1, 62) < CONFIG_ARGS_SINCE && (1, 100) >= CONFIG_ARGS_SINCE);
    }

    /// In a state dir others can write to, [`KNOWN_DIR`] may be a link to a folder of this
    /// user's: nothing there is removed or written.
    #[cfg(unix)]
    #[test]
    fn a_refused_state_dir_is_not_cleaned() {
        use crate::sys::fs::{PermissionsExt, symlink};
        let d = tempfile::tempdir().unwrap();
        let (state, own) = (d.path().join("state"), d.path().join("own"));
        std::fs::create_dir(&state).unwrap();
        std::fs::create_dir(&own).unwrap();
        symlink(&own, state.join(KNOWN_DIR)).unwrap();
        let old = own.join("old");
        let f = std::fs::File::create(&old).unwrap();
        f.set_modified(std::time::SystemTime::now() - 2 * KNOWN_FOR)
            .unwrap();
        let known = Known(state.join(KNOWN_DIR).join("k"));
        let mode = |m| std::fs::set_permissions(&state, std::fs::Permissions::from_mode(m));
        mode(0o777).unwrap();
        known.write();
        assert!(old.exists() && !own.join("k").exists());
        mode(0o700).unwrap();
        known.write();
        assert!(!old.exists() && own.join("k").exists());
    }

    #[cfg(unix)]
    #[test]
    fn real_cargo_skips_the_shim_however_named() {
        use crate::sys::fs::{PermissionsExt, symlink};
        let d = tempfile::tempdir().unwrap();
        let root = d.path().canonicalize().unwrap();
        let me_file = root.join("mmrc");
        std::fs::write(&me_file, "").unwrap();
        std::fs::set_permissions(&me_file, std::fs::Permissions::from_mode(0o755)).unwrap();
        let me = identity(&me_file);
        let bin = root.join("bin");
        let alias = root.join("alias");
        let other = root.join("other");
        let real = root.join("real");
        for p in [&bin, &other, &real] {
            std::fs::create_dir_all(p).unwrap();
        }
        symlink(&bin, &alias).unwrap();
        symlink(&me_file, bin.join("cargo")).unwrap();
        symlink(&me_file, other.join("cargo")).unwrap();
        std::fs::write(real.join("cargo"), "").unwrap();
        std::fs::set_permissions(real.join("cargo"), std::fs::Permissions::from_mode(0o755))
            .unwrap();
        let path = std::env::join_paths([&bin, &bin, &alias, &other, &real]).unwrap();
        let (got, cleaned) = find_real(&path, &bin, me, &[], None);
        assert_eq!(got, Some(real.join("cargo")));
        assert_eq!(cleaned, real.as_os_str());
        // A hint counts only where PATH has no cargo but the shim, and never names the shim.
        let elsewhere = root.join("elsewhere-cargo");
        std::fs::copy(real.join("cargo"), &elsewhere).unwrap();
        let (got, _) = find_real(&path, &bin, me, &[], Some(elsewhere.as_os_str()));
        assert_eq!(got, Some(real.join("cargo")), "another toolchain put first");
        let shims = std::env::join_paths([&bin, &other]).unwrap();
        let (got, cleaned) = find_real(&shims, &bin, me, &[], Some(elsewhere.as_os_str()));
        assert_eq!(got, Some(elsewhere));
        assert_eq!(cleaned, root.as_os_str(), "its dir is on PATH then");
        let shim = bin.join("cargo");
        let (got, _) = find_real(&shims, &bin, me, &[], Some(shim.as_os_str()));
        assert_eq!(got, None);
        // No identity: what this process already exec'd is skipped instead.
        let (got, _) = find_real(
            &path,
            &root.join("not-bin"),
            None,
            &[other.join("cargo"), bin.join("cargo")],
            Some(bin.join("cargo").as_os_str()),
        );
        assert_eq!(got, Some(real.join("cargo")));
        assert_eq!(
            execd_here(Some(OsStr::new("7\n/a/cargo\n/b/cargo")), 7),
            [PathBuf::from("/a/cargo"), PathBuf::from("/b/cargo")]
        );
        assert!(execd_here(Some(OsStr::new("8\n/a/cargo")), 7).is_empty());
        // The shim of another installation: its mmrc is another file.
        let theirs = root.join("theirs");
        std::fs::create_dir_all(theirs.join("bin")).unwrap();
        std::fs::copy(&me_file, theirs.join("mmrc")).unwrap();
        symlink(theirs.join("mmrc"), theirs.join("bin/cargo")).unwrap();
        let both = std::env::join_paths([&theirs.join("bin"), &real]).unwrap();
        let (got, _) = find_real(&both, &bin, me, &[], None);
        assert_eq!(got, Some(real.join("cargo")));
        // Nothing but the shim: none.
        let only = std::env::join_paths([&bin, &alias]).unwrap();
        assert_eq!(find_real(&only, &bin, me, &[], None).0, None);
    }

    /// `-C dir` is found after global options that take a value (`--config f.toml -C
    /// dir build`), in each of its spellings, and never after the subcommand.
    #[test]
    fn directory_found_past_option_values() {
        let d = |v: &[&str]| directory_arg(&os(v)).map(OsStr::to_os_string);
        let dir = Some(OsString::from("dir"));
        assert_eq!(d(&["--config", "f.toml", "-C", "dir", "build"]), dir);
        assert_eq!(
            d(&["+nightly", "-Z", "x", "--color", "never", "-C", "dir", "b"]),
            dir
        );
        assert_eq!(d(&["-Cdir", "build"]), dir);
        assert_eq!(d(&["--directory=dir", "build"]), dir);
        assert_eq!(d(&["--directory", "dir", "build"]), dir);
        assert_eq!(d(&["--config=a=1", "-v", "-C", "dir", "build"]), dir);
        assert_eq!(d(&["build", "-C", "dir"]), None);
        assert_eq!(d(&["--config", "f.toml", "build"]), None);
    }
}
