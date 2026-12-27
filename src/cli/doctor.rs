//! `mmrc doctor`.

use super::status::{ago, config_error_line, daemon_status, drift_line, now_ms};
use crate::config::{self, Config};
use crate::daemon::stats::{PassthroughReason, StatsSnapshot};
use crate::daemon::stores;
use crate::protocol::{Control, ControlReply, PeerStatus, Status};
use crate::toolchain::{LocalOnly, ToolchainOrigin};
use crate::{store, toolchain, variants};
use serde_json::Value;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Level {
    Ok,
    Info,
    Warn,
    Fail,
}

struct Report {
    failed: bool,
    /// The last check that ended, and when.
    last: Arc<Mutex<(String, Instant)>>,
}

/// A check that takes longer than this waits for something that hangs (a drive, a program).
const CHECK_MAX: Duration = Duration::from_secs(60);

/// What doctor says when nothing followed the check `last` for `limit`.
fn hung_line(last: &str, limit: Duration) -> String {
    let secs = limit.as_secs();
    line_text(
        Level::Fail,
        "doctor",
        format!(
            "the check after \"{last}\" got no answer for {secs} s, so the rest was not checked: \
             the drive of the working dir, TMPDIR, cargo's config or the storage folder may hang"
        ),
    )
}

/// One doctor line: tag, check, detail; text from other machines in it can't drive the
/// terminal ([`super::farm_printable`]).
fn line_text(level: Level, what: &str, detail: impl std::fmt::Display) -> String {
    let tag = match level {
        Level::Ok => "ok  ",
        Level::Info => "    ",
        Level::Warn => "warn",
        Level::Fail => "FAIL",
    };
    super::farm_printable(&format!("{tag}  {what}: {detail}"))
}

impl Report {
    fn new() -> Report {
        Report {
            failed: false,
            last: Arc::new(Mutex::new(("start".to_string(), Instant::now()))),
        }
    }

    /// End doctor when a check takes longer than `limit`, until the returned sender drops.
    fn watch(&self, limit: Duration) -> mpsc::Sender<()> {
        let (watched, ended) = mpsc::channel();
        let last = self.last.clone();
        std::thread::spawn(move || {
            let tick = Duration::from_millis(500);
            while ended.recv_timeout(tick) == Err(mpsc::RecvTimeoutError::Timeout) {
                let g = last.lock().unwrap_or_else(|e| e.into_inner());
                if g.1.elapsed() > limit {
                    println!("{}", hung_line(&g.0, limit));
                    std::process::exit(1);
                }
            }
        });
        watched
    }

    fn line(&mut self, level: Level, what: &str, detail: impl std::fmt::Display) {
        self.failed |= level == Level::Fail;
        *self.last.lock().unwrap_or_else(|e| e.into_inner()) = (what.to_string(), Instant::now());
        println!("{}", line_text(level, what, detail));
    }
}

/// Copy-on-write clone of a scratch file in `dir`, without the plain-copy fallback; `None`
/// when `dir` is not there (it is never made here).
fn clone_supported(dir: &Path) -> io::Result<Option<bool>> {
    if !dir.is_dir() {
        return Ok(None);
    }
    let src = dir.join(format!(".mmrc-clone-probe-{}", std::process::id()));
    let dst = dir.join(format!(".mmrc-clone-probe-{}.clone", std::process::id()));
    std::fs::write(&src, b"mmrc clone probe")?;
    let _ = std::fs::remove_file(&dst);
    let ok = crate::fsutil::clone_file_raw(&src, &dst).is_ok()
        && std::fs::read(&dst).is_ok_and(|b| b == b"mmrc clone probe");
    let _ = std::fs::remove_file(&src);
    let _ = std::fs::remove_file(&dst);
    Ok(Some(ok))
}

/// What a `RUSTC_WRAPPER` value points at.
fn wrapper_kind(v: &str) -> &'static str {
    let name = Path::new(v)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    if v.is_empty() {
        "unset"
    } else if crate::sys::fs::is_program_named(Path::new(v), "mmrc") {
        "mmrc"
    } else if name.contains("sccache") {
        "sccache"
    } else {
        "something else"
    }
}

/// Cargo config files that apply in `cwd`, highest precedence first.
fn cargo_config_files(cwd: &Path) -> Vec<PathBuf> {
    let cargo_home = crate::cargo_config::cargo_home(&|k| std::env::var_os(k));
    cargo_config_files_with(cwd, Some(cargo_home))
}

/// [`cargo_config_files`] with the cargo home `cargo_home`: in each dir, the file cargo reads
/// there ([`crate::cargo_config::config_file_in`]).
fn cargo_config_files_with(cwd: &Path, cargo_home: Option<PathBuf>) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = cwd
        .ancestors()
        .filter_map(|d| crate::cargo_config::config_file_in(&d.join(".cargo")))
        .collect();
    if let Some(f) = cargo_home.and_then(|h| crate::cargo_config::config_file_in(&h))
        && !v.contains(&f)
    {
        v.push(f);
    }
    v
}

/// The effective `RUSTC_WRAPPER` for cargo in `cwd`: (value, where it comes from).
fn effective_wrapper(cwd: &Path) -> Option<(String, String)> {
    for var in ["RUSTC_WRAPPER", "CARGO_BUILD_RUSTC_WRAPPER"] {
        if let Ok(v) = std::env::var(var) {
            return Some((v, format!("environment {var}")));
        }
    }
    build_setting(cargo_config_files(cwd), "rustc-wrapper")
}

/// `build.<key>` of the config files `files` (highest precedence first) and what they include,
/// as cargo merges them: (value, the file that sets it).
fn build_setting(files: Vec<PathBuf>, key: &str) -> Option<(String, String)> {
    (files.iter())
        .flat_map(|f| crate::cargo_config::with_includes(f))
        .find_map(|(f, doc)| {
            let v = doc.get("build")?.get(key)?.as_str()?.to_string();
            Some((v, f.display().to_string()))
        })
}

/// The rustc cargo in `cwd` runs: `RUSTC`, `CARGO_BUILD_RUSTC`, then `build.rustc` of the
/// config files ((value, where it comes from)); `None`: cargo's own choice.
fn effective_rustc(cwd: &Path) -> Option<(String, String)> {
    for var in ["RUSTC", "CARGO_BUILD_RUSTC"] {
        if let Some(v) = std::env::var(var).ok().filter(|v| !v.is_empty()) {
            return Some((v, format!("environment {var}")));
        }
    }
    build_setting(cargo_config_files(cwd), "rustc")
}

/// Whether `p` runs a mmrc binary (mmrc's rustc link resolving to one; on Windows a hard
/// link to one, or a copy).
fn runs_mmrc(p: &Path) -> bool {
    p.canonicalize().is_ok_and(|c| {
        crate::sys::fs::is_executable(&c)
            && (crate::sys::fs::is_program_named(&c, "mmrc")
                || (cfg!(windows) && crate::sys::fs::is_mmrc_binary(&c)))
    })
}

/// What doctor says of the rustc cargo runs (`rustc`: [`effective_rustc`]): mmrc's link, so an
/// empty `RUSTC_WRAPPER` still compiles through mmrc; a `RUSTC` or another `build.rustc`
/// in the link's place; none set, as setup leaves it where rustc is not rustup's
/// ([`crate::cargo_config::rustc_plan`]). `runs`: whether a path runs mmrc ([`runs_mmrc`]);
/// `rustup`: whether rustc here is rustup's ([`crate::rustc_entry::from_rustup`]).
fn rustc_check(
    rustc: Option<(String, String)>,
    runs: &dyn Fn(&Path) -> bool,
    rustup: Option<bool>,
) -> (Level, String) {
    const OFF: &str = "MMRC_DISABLE=1 is the one way to bypass mmrc";
    match rustc {
        Some((v, from)) if crate::cargo_config::is_our_rustc(&v) => {
            if runs(Path::new(&v)) && rustup == Some(false) {
                (
                    Level::Warn,
                    format!(
                        "mmrc's rustc link ({v} from {from}), but rustc here is not rustup's: \
                         cargo does not see it change behind the link, and mixes builds of two \
                         versions (E0514, which `cargo clean` ends). Run `mmrc setup`, which takes \
                         the link out if your login shell runs this rustc"
                    ),
                )
            } else if runs(Path::new(&v)) {
                (
                    Level::Ok,
                    format!(
                        "mmrc's rustc link ({v} from {from}): a cargo with an empty \
                         RUSTC_WRAPPER still compiles through mmrc"
                    ),
                )
            } else {
                (
                    Level::Fail,
                    format!(
                        "{v} (from {from}) does not run mmrc. Cargo cannot run rustc. Run \
                         `mmrc setup`"
                    ),
                )
            }
        }
        Some((v, from)) if from.starts_with("environment") => (
            Level::Warn,
            format!(
                "{v:?} from {from} is in the place of mmrc's rustc link: a cargo with an empty \
                 RUSTC_WRAPPER compiles outside mmrc. Unset it ({OFF})"
            ),
        ),
        Some((v, from)) => (
            Level::Warn,
            format!("{v:?} from {from}: a cargo with an empty RUSTC_WRAPPER compiles outside mmrc"),
        ),
        None if rustup == Some(false) => (
            Level::Ok,
            "not set, as rustc here is not rustup's (cargo would not see it change behind \
             mmrc's link): a cargo with an empty RUSTC_WRAPPER compiles outside mmrc"
                .into(),
        ),
        None => (
            Level::Warn,
            "not set. A cargo with an empty RUSTC_WRAPPER compiles outside mmrc. Run `mmrc \
             setup` (it names mmrc's rustc link as build.rustc)"
                .into(),
        ),
    }
}

/// What to say of a shell that lets a program have `files` open, when cargo started there needs
/// more for the jobs `jobs` ([`crate::cargo_config::JOBS_FILE`]'s text) gives it.
fn few_files(files: u64, jobs: &str) -> Option<String> {
    let doc: toml::Table = jobs.parse().ok()?;
    let jobs = doc.get("build")?.get("jobs")?.as_integer()?;
    // Two pipes each, and up to four files more for one that is starting.
    let needs = u64::try_from(jobs).ok()?.saturating_mul(6);
    (files < needs).then(|| {
        format!(
            "this shell lets a program have {files} files open, and cargo runs up to {jobs} jobs \
             at once here: a build may end with \"Too many open files\". Run cargo through mmrc's \
             shim, which raises the limit, or put `ulimit -n {}` in the shell's profile",
            crate::daemon::server::CARGO_FILES
        )
    })
}

/// Whether `cargo` on `path` is the shim in `bin`, and whether the real cargo
/// (`real`: `MMRC_REAL_CARGO`, set under the shim) resolves. `setup_fixes`: `mmrc setup` would
/// link the shim or put `bin` first in the login profile (Windows: on the user's `PATH`), so
/// the fix names it.
fn shim_check(
    path: &std::ffi::OsStr,
    bin: &Path,
    real: Option<&std::ffi::OsStr>,
    setup_fixes: bool,
) -> (Level, String) {
    const GUI: &str = if cfg!(windows) {
        "Terminals and apps started before setup keep their PATH"
    } else {
        "Apps started from the GUI do not read login profiles"
    };
    let on_path = crate::activation::cargo_on_path(path, bin);
    if let Some(r) = real {
        let r = Path::new(r);
        if !r.is_file() {
            return (
                Level::Fail,
                format!("MMRC_REAL_CARGO = {} does not resolve", r.display()),
            );
        }
        // Set by a shim this process runs under, whose PATH leaves the shim out; or inherited
        // by a shell started from one. Only `PATH` says what plain cargo runs here.
        return match on_path {
            Some((_, true)) => (
                Level::Ok,
                format!(
                    "plain cargo runs through mmrc's shim (real cargo {})",
                    r.display()
                ),
            ),
            _ => (
                Level::Warn,
                format!(
                    "this runs under mmrc's cargo shim (MMRC_REAL_CARGO = {}), so plain \
                     cargo here is the real one. Run `mmrc doctor` from a new {} to check \
                     the shim",
                    r.display(),
                    if cfg!(windows) {
                        "terminal"
                    } else {
                        "login shell"
                    }
                ),
            ),
        };
    }
    match on_path {
        Some((c, true)) => (
            Level::Ok,
            format!(
                "plain cargo runs through mmrc's shim ({}). {GUI}",
                c.display()
            ),
        ),
        Some((c, false)) => {
            let fix = if setup_fixes && cfg!(windows) {
                format!(
                    "run `mmrc setup`: it links the shim and puts {} first on your user PATH",
                    bin.display()
                )
            } else if cfg!(windows) {
                format!(
                    "your user PATH already puts {} first, but this PATH does not come from it \
                     (a terminal opened before setup, or a cargo on the machine's PATH, which \
                     comes first): open a new terminal, or put {} first on the machine's PATH",
                    bin.display(),
                    bin.display()
                )
            } else if setup_fixes {
                format!(
                    "run `mmrc setup`: it links the shim and puts {} first on PATH in your \
                     login profile. {GUI}",
                    bin.display()
                )
            } else {
                format!(
                    "your login profile already puts {} first, but this PATH does not come \
                     from it (apps started from the GUI and agent harnesses build their own): \
                     open a new login shell, or put {} first in that app's PATH",
                    bin.display(),
                    bin.display()
                )
            };
            (
                Level::Warn,
                format!(
                    "cargo on PATH is {}, not mmrc's shim: plain cargo still compiles through \
                     mmrc, but its test binaries and rustdoc run outside mmrc's limits; {fix}",
                    c.display()
                ),
            )
        }
        None => (
            Level::Warn,
            "no cargo on PATH: install Rust (https://rustup.rs), or open a new terminal if it was \
             just installed"
                .to_string(),
        ),
    }
}

/// Which per-invocation case applies to plain cargo in `cwd`.
fn invocation_check(inv: &crate::cargo_config::Invocation) -> (Level, String) {
    use crate::cargo_config::Invocation;
    match inv {
        Invocation::Foreign { wrapper, from } => (
            Level::Warn,
            format!(
                "the rustc wrapper here is {wrapper:?} (from {from}), not mmrc: plain cargo \
                 runs untouched here (nothing cached or admitted)"
            ),
        ),
        Invocation::Admit {
            runner: Some(src), ..
        } => (
            Level::Warn,
            format!("this project sets its own runner ({src}). Its tests run unadmitted"),
        ),
        Invocation::Admit {
            rustdoc: Some(src), ..
        } => (
            Level::Ok,
            format!(
                "test binaries admitted (mmrc adds the runner per invocation). Rustdoc is \
                 set by {src}, so cargo doc runs unadmitted"
            ),
        ),
        Invocation::Admit { .. } => (
            Level::Ok,
            "test binaries and rustdoc admitted (mmrc adds the runner and rustdoc per \
             invocation)"
                .to_string(),
        ),
    }
}

/// Where cargo's home has its rustc, whether or not it is on `PATH`.
fn cargos_rustc() -> PathBuf {
    (crate::fsutil::cargos_home(|k| std::env::var_os(k)))
        .unwrap_or_else(crate::fsutil::home_dir)
        .join(".cargo")
        .join("bin")
        .join(crate::sys::fs::exe_name("rustc"))
}

/// What `get` says of `on_path`; where no such program is on `PATH`, of `beside`: a doctor run
/// for the farm has the daemon's bare `PATH` when the login shell was too slow to say its own.
fn ask_rustc<T>(
    on_path: &Path,
    beside: &Path,
    get: impl Fn(&Path) -> std::io::Result<T>,
) -> std::io::Result<T> {
    match get(on_path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && beside.is_file() => get(beside),
        r => r,
    }
}

/// The toolchain file a project gives its toolchain by path in, if rustup would run that one's
/// `rustc` and `cargo` in `cwd`: they are the project's choice, and may be the project's own
/// programs, so looking at a project just fetched must not run them. `RUSTUP_TOOLCHAIN` (`env`)
/// goes before any such file.
fn toolchain_by_path(cwd: &Path, env: Option<&str>) -> Option<PathBuf> {
    if env.is_some_and(|v| !v.is_empty()) {
        return None;
    }
    // The nearest dir with one counts; both there are looked at, whichever this rustup prefers.
    let files = cwd.ancestors().find_map(|d| {
        let here = ["rust-toolchain", "rust-toolchain.toml"].map(|n| d.join(n));
        here.iter().any(|f| f.is_file()).then_some(here)
    })?;
    let slash = |s: &str| s.contains(['/', '\\']);
    files.into_iter().find(|f| {
        let Some(text) = f.is_file().then(|| std::fs::read(f).ok()).flatten() else {
            return false;
        };
        let text = String::from_utf8_lossy(&text);
        match text.parse::<toml::Table>() {
            Ok(t) => t.get("toolchain").is_some_and(|t| {
                t.get("path").is_some()
                    || t.get("channel").and_then(|c| c.as_str()).is_some_and(slash)
            }),
            // The old form: the toolchain's name or path alone.
            Err(_) => slash(&text),
        }
    })
}

/// Why nothing of the toolchain `file` names ([`toolchain_by_path`]) was run.
fn not_run(file: &Path) -> String {
    format!(
        "not checked: {} names a toolchain by its path, and doctor runs no program a project \
         brings (`rustc -V` here does)",
        file.display()
    )
}

/// Target dir cargo would use in `cwd`, and its workspace root; `None` if `cwd` is in no cargo
/// project, `Err` with cargo's reason if it is in one cargo can't read, or with [`not_run`] if
/// its toolchain is `by_path`.
fn cargo_target_dir(
    cwd: &Path,
    by_path: Option<&Path>,
) -> Result<Option<(PathBuf, PathBuf)>, String> {
    if !cwd.ancestors().any(|d| d.join("Cargo.toml").is_file()) {
        return Ok(None);
    }
    if let Some(file) = by_path {
        return Err(not_run(file));
    }
    let out = Command::new(
        std::env::var_os("CARGO")
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| "cargo".into()),
    )
    .args([
        "metadata",
        "--format-version",
        "1",
        "--no-deps",
        "--offline",
    ])
    .current_dir(cwd)
    .stdin(Stdio::null())
    .output()
    .map_err(|e| format!("cargo metadata: {e}"))?;
    if !out.status.success() {
        return Err(metadata_error(&String::from_utf8_lossy(&out.stderr)));
    }
    let v: Value =
        serde_json::from_slice(&out.stdout).map_err(|e| format!("cargo metadata: {e}"))?;
    let dir = |k: &str| v[k].as_str().map(PathBuf::from);
    Ok(dir("target_directory").zip(dir("workspace_root")))
}

/// Why `cargo metadata` failed, from its stderr: its error and causes in one line.
fn metadata_error(stderr: &str) -> String {
    let lines: Vec<&str> = (stderr.lines())
        .map(str::trim)
        .skip_while(|l| !l.starts_with("error"))
        .filter(|l| !l.is_empty() && *l != "Caused by:")
        .take(4)
        .collect();
    match lines.as_slice() {
        [] => "cargo metadata failed: run it here to see why".into(),
        l => format!("cargo metadata: {}", l.join(", ")),
    }
}

/// Whether plain cargo builds in the target-dir pool here: `[cargo] pool = true`,
/// and cargo's target dir `target` is the workspace's own `<ws_root>/target` (the pool steps
/// aside for one configured elsewhere, as `pool::steps_aside` does).
fn pool_builds_here(cfg: &Config, target: &Path, ws_root: &Path) -> bool {
    cfg.cargo_pool() && target == ws_root.join("target")
}

/// The `store` line for builds in `dir` (`what`: "the target dir", "the pool"): the store the
/// daemon picks for it, ok on the same device, `bad` (with why) on another. Returns the store.
fn store_line(
    r: &mut Report,
    cfg: &Config,
    dir: &Path,
    what: &str,
    default_store: &Path,
    bad: Level,
) -> PathBuf {
    let root = store_for(
        cfg,
        dir,
        default_store,
        &store::device_of,
        &store::mount_point,
    );
    if store::same_device(dir, &root) {
        r.line(
            Level::Ok,
            "store",
            format!("{} (same device as {what})", root.display()),
        );
    } else {
        r.line(
            bad,
            "store",
            format!(
                "{} is on another device than {what} ({}): restores are plain copies{}",
                root.display(),
                dir.display(),
                if what == "the target dir" {
                    " (`mmrc setup --build-dir` moves build dirs to the store's drive)"
                } else {
                    ""
                }
            ),
        );
    }
    root
}

/// The daemon line: running, not reachable (builds still work), or of another version (a
/// failure: the wrapper runs every compile as plain rustc until one of them is replaced).
#[cfg(test)]
fn daemon_check(socket: &Path) -> (Level, String) {
    daemon_check_status(socket).0
}

/// [`daemon_check`], with the running daemon's status.
fn daemon_check_status(socket: &Path) -> ((Level, String), Option<crate::protocol::Status>) {
    let s = daemon_status(socket);
    let line = match &s {
        Ok(s) => (
            Level::Ok,
            format!(
                "running on {} ({} slots, {} in use)",
                socket.display(),
                s.slots_total,
                s.slots_in_use
            ),
        ),
        Err(e) => match super::version_mismatch(e) {
            Some(m) => (Level::Fail, m.to_string()),
            // One that took the connection runs: nothing starts another.
            None if !super::no_daemon(e) => (
                Level::Warn,
                format!(
                    "{}. If it stays so, use `mmrc stop` or end its process",
                    super::status::not_running(socket, e)
                ),
            ),
            None => (
                Level::Warn,
                format!(
                    "not reachable on {} ({e}). Builds still work (plain rustc, at most one \
                     per core machine-wide) and the wrapper asks launchd, systemd or Task \
                     Scheduler for a daemon unless MMRC_AUTOSTART=0",
                    socket.display()
                ),
            ),
        },
    };
    (line, s.ok())
}

/// What is wrong with the store at `store`, on a drive mounted without owners
/// ([`crate::sys::fs::ignores_owners`]): the other users of this Mac, whose homes are in
/// `homes`, can change the cached outputs the builds of user `me` take. `None` without any.
fn no_owners_hint(store: &Path, homes: &Path, me: crate::sys::Uid) -> Option<String> {
    use crate::sys::fs::MetadataExt;
    // A Mac's own accounts are below 500, as is `/Users/Shared`'s root.
    let others = std::fs::read_dir(homes)
        .ok()?
        .flatten()
        .filter_map(|e| e.metadata().ok())
        .any(|m| m.is_dir() && m.uid() >= 500 && m.uid() != me);
    others.then(|| {
        format!(
            "the drive of {} ignores owners, so other users of this Mac can change what your \
             builds take from it: `sudo diskutil enableOwnership /Volumes/<the drive>` ends that",
            store.display()
        )
    })
}

/// Storage. A failure while its drive hangs. A warning when `tidy = false` (only disk
/// pressure cleans up), or when free space stayed below `janitor_free` after two tidy passes
/// in a row (tidying can't keep up); else the status storage line.
fn storage_check(st: &crate::protocol::StorageStatus) -> (Level, String) {
    if let Some(s) = st.drive_hung_secs {
        return (
            Level::Fail,
            format!(
                "its drive has not answered for {s} s: compiles run uncached until it does ({})",
                crate::daemon::drive::hint()
            ),
        );
    }
    if let Some(low) = &st.drive_low {
        return (Level::Warn, format!("{low}. {}", crate::daemon::room::FIX));
    }
    if !st.tidy {
        return (
            Level::Warn,
            "tidy = false: target dirs of removed worktrees and superseded outputs are cleaned \
             up only under disk pressure. Remove `tidy = false` from the config"
                .to_string(),
        );
    }
    if let Some(u) = st.usage.filter(|u| u.held() > u.budget) {
        let raise =
            if u.auto && !u.kept_free() && u.share < crate::daemon::budget::SHARE_MAX_PERCENT {
                ", or raise storage_share"
            } else {
                ""
            };
        return (
            Level::Warn,
            format!(
                "the storage folder stays over its budget: {}. What is left is in use (built \
                 lately); free disk space, or build fewer workspaces at once{raise}",
                u.line()
            ),
        );
    }
    if st.short_passes >= 2 {
        return (
            Level::Warn,
            format!(
                "free space stayed short after {} tidy passes in a row. Tidying cannot keep up. \
                 free disk space, or set a smaller cache_size_gb",
                st.short_passes
            ),
        );
    }
    let mut line = super::status::storage_line(st);
    if let Some(u) = &st.usage {
        line.push_str(&format!(
            ", folder budget {} GiB ({})",
            u.budget >> 30,
            u.sizing()
        ));
    }
    (Level::Ok, line)
}

/// Refused connects (a full listen backlog) that wrappers retried today, from the wrapper
/// events in `dir`, when `kern.ipc.somaxconn` (`somaxconn`) is below setup's offer.
fn somaxconn_hint(dir: &Path, somaxconn: Option<u32>) -> Option<String> {
    if somaxconn? >= crate::setup::SOMAXCONN {
        return None;
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    // Event files are per UTC day.
    let today = std::time::UNIX_EPOCH + std::time::Duration::from_secs(now - now % 86_400);
    let n = crate::wrapper::events::tally(dir, today).reconnects;
    (n > 100).then(|| {
        format!(
            "{n} connects were retried today because the daemon's listen backlog was full: \
             accept mmrc setup's kern.ipc.somaxconn offer"
        )
    })
}

/// The fix doctor gives for compiles passed through uncached for `reason`. `flag` is the
/// last unknown flag, if seen. No catch-all: a new reason must come with its fix.
fn passthrough_fix(reason: PassthroughReason, flag: Option<&str>) -> String {
    use PassthroughReason as R;
    match reason {
        R::Incremental => {
            "cargo's dev profile is incremental for these workspace units, so mmrc runs them \
                          uncached and never sends them to a peer. To keep fast edits \
                          and the cache, set `[profile.dev] incremental = false` (or \
                          `CARGO_INCREMENTAL=0`) and run `mmrc incremental cache-first`: \
                          mmrc then uses a cached unit when there is one and compiles \
                          incrementally when there is not"
                .into()
        }
        R::UnknownFlag => format!(
            "rustc passed a flag mmrc does not know ({}). Update mmrc",
            flag.unwrap_or("not seen since the daemon started")
        ),
        R::LocalOnly => "these crates are in the config's `local_only`, which mmrc never \
                         caches. Take them out if that is not intended"
            .into(),
        R::PackedDebuginfo => "packed split debuginfo (`-C split-debuginfo=packed`, or rustc's \
                               default on Apple targets when `-g` comes from RUSTFLAGS) writes \
                               a .dSYM or .dwp mmrc does not store. To cache these, turn \
                               debuginfo on with the profile's `debug` and \
                               `split-debuginfo = \"unpacked\"`, or add \
                               `-C split-debuginfo=unpacked` to RUSTFLAGS"
            .into(),
        R::SideFiles => "an option such as `-C save-temps`, `-Z self-profile` or a linker's \
                         `-Map` writes files mmrc does not store. Take it out of RUSTFLAGS when you are done \
                         with it"
            .into(),
        R::WorkspaceWrapper => "a RUSTC_WORKSPACE_WRAPPER other than clippy-driver runs these, \
                                and mmrc cannot know what it does"
            .into(),
        R::NoDepInfo => "these compiles emit no dep-info, so mmrc cannot key their inputs. \
                          nothing to do"
            .into(),
        R::Unparseable => "mmrc could not work out these command lines or their outputs. \
                          update mmrc"
            .into(),
        R::Stdout => "output to stdout (`-o -`, `--print`) is never cached. Nothing to do".into(),
        R::Disabled => "MMRC_DISABLE=1 is set for these compiles. Unset it to cache them".into(),
        R::StorageMissing => "the storage folder (`storage` in the config) was missing, or its \
                              drive did not answer (mmrc status says so while it lasts): plug \
                              the drive back in, or run mmrc setup (it finishes a move, or \
                              sets the folder up)"
            .into(),
    }
}

/// The `first runs` line where the OS assesses new programs (macOS): measured in `dir`
/// ([`crate::sys::firstrun::probe`]), with what to do when it is slow; `None` elsewhere.
fn first_run_line(dir: &Path) -> Option<(Level, String)> {
    match crate::sys::firstrun::probe(dir, 2) {
        Ok(Some(fr)) => Some(match fr.advice() {
            Some(a) => (Level::Warn, a),
            None => (
                Level::Ok,
                format!(
                    "a new program starts without a check ({} ms the first time, {} ms after)",
                    fr.first.as_millis(),
                    fr.second.as_millis()
                ),
            ),
        }),
        Ok(None) => None,
        Err(e) => Some((Level::Info, format!("not measured: {e}"))),
    }
}

/// The `incremental` line: the mode of builds in `cwd` (state dir `dir`, config `cfg`) and
/// where it came from, with the daemon's `cache-first` hits and misses when it had any.
fn incremental_line(dir: &Path, cwd: &Path, cfg: &Config, stats: Option<&StatsSnapshot>) -> String {
    use crate::choices::Choice;
    use crate::incremental::{Book, Mode};
    let book = Book::load(&dir.join(Mode::FILE)).unwrap_or_default();
    let env = std::env::var(Mode::ENV).ok();
    let here = [crate::placement::rule::canonical(cwd, cwd)];
    let (mode, source) = book.resolve(env.as_deref(), &here, cfg.incremental);
    let mut s = format!(
        "{mode} here ({}): {}",
        source.describe::<Mode>(),
        mode.explain()
    );
    if let Some(st) = stats
        && st.cache_first_hits + st.cache_first_misses > 0
    {
        s.push_str(&format!(
            ". Since the daemon started, {} workspace units came from the cache and {} \
             compiled incrementally",
            st.cache_first_hits, st.cache_first_misses
        ));
    }
    if mode == Mode::Off {
        s.push_str(". `mmrc incremental cache-first` gives fast edits and keeps the cache");
    }
    s
}

/// The `dev` line: how fast development builds in `cwd` compile (state dir `dir`), and where that
/// came from.
fn dev_line(dir: &Path, cwd: &Path) -> String {
    use crate::choices::Choice;
    use crate::dev::{Book, Mode};
    let book = match Book::load(&dir.join(Mode::FILE)) {
        Ok(b) => b,
        Err(e) => return format!("the choices cannot be read ({e}): none is in force"),
    };
    let env = std::env::var(Mode::ENV).ok();
    let here = [crate::placement::rule::canonical(cwd, cwd)];
    let (mode, source) = book.resolve(env.as_deref(), &here, None);
    let mut s = format!(
        "{mode} here ({}): {}",
        source.describe::<Mode>(),
        mode.explain()
    );
    if mode == Mode::Off {
        s.push_str(". `mmrc dev fast` makes them compile faster");
    }
    s
}

/// The passthrough hint for `n` passthroughs for `reason` out of `requests`.
fn passthrough_hint(
    reason: PassthroughReason,
    n: u64,
    requests: u64,
    flag: Option<&str>,
) -> String {
    format!(
        "{}: {n} of {requests} compiles passed through uncached: {}",
        reason.as_str(),
        passthrough_fix(reason, flag)
    )
}

/// The hints doctor prints from the daemon's status `st`, its counters `stats` and the config
/// `cfg`, one line each, only those that apply:
/// - a mmrc of another protocol talked to this daemon;
/// - the top passthrough reason with its fix; incremental passthroughs over half the
///   requests even when not the top;
/// - restores to a volume with no store are plain copies;
/// - target dirs several checkouts build in;
/// - compiles keyed to their own directories.
fn hints(st: &Status, stats: &StatsSnapshot, cfg: &Config) -> Vec<String> {
    let mut out = Vec::new();
    if stats.version_mismatch > 0 {
        out.push(format!(
            "a mmrc of another build talked to this daemon (daemon {}, protocol {}): check \
             `which -a mmrc`",
            st.build, st.protocol
        ));
    }
    let flag = st.last_unknown_flag.as_deref();
    let count = |r: PassthroughReason| {
        stats
            .passthrough_reasons
            .get(r.as_str())
            .copied()
            .unwrap_or(0)
    };
    // The first of the most frequent, in the fixed order.
    let top = PassthroughReason::ALL
        .into_iter()
        .filter(|&r| count(r) > 0)
        .fold(None, |best: Option<PassthroughReason>, r| match best {
            Some(b) if count(b) >= count(r) => Some(b),
            _ => Some(r),
        });
    if let Some(r) = top {
        out.push(passthrough_hint(r, count(r), stats.requests, flag));
    }
    let incremental = count(PassthroughReason::Incremental);
    if top != Some(PassthroughReason::Incremental) && incremental * 2 > stats.requests {
        let r = PassthroughReason::Incremental;
        out.push(passthrough_hint(r, incremental, stats.requests, flag));
    }
    if !cfg.per_volume_stores() {
        for m in &st.plain_copy_mounts {
            if cfg.store.iter().any(|s| s.mount == *m) {
                continue;
            }
            let m = m.display().to_string();
            let copied = match st.storage.copied_week_bytes {
                0 => String::new(),
                b => format!(" ({} copied this week)", crate::notice::gib(b)),
            };
            out.push(format!(
                "restores to {m} are plain copies{copied}. For copy-on-write, set \
                 `per_volume_stores = true`, keep builds on the store's drive (`mmrc setup \
                 --build-dir`), or add to the config file:\n{}",
                super::status::store_block(&m).join("\n")
            ));
        }
    }
    if !st.bound_crates.is_empty() {
        let names: Vec<String> = (st.bound_crates.iter())
            .map(|c| match &c.cause {
                Some(why) => format!("{} ({})", c.krate, super::farm_printable(why)),
                None => c.krate.clone(),
            })
            .collect();
        out.push(format!(
            "{} crate(s) hold their checkout's or target dir's path, so each, and every crate \
             that depends on it, rebuilds in every new worktree or target dir: {}; read such \
             a path at run time (or only in tests) to share them",
            names.len(),
            names.join(", ")
        ));
    }
    for (target, checkouts) in &st.shared_targets {
        let names: Vec<String> = checkouts.iter().map(|c| c.display().to_string()).collect();
        out.push(format!(
            "{} checkouts build in one target dir, {}: {}. Each waits on the others' cargo \
             lock and rebuilds what they built: give each its own target dir (unset \
             CARGO_TARGET_DIR or build.target-dir for them), or build through `mmrc cargo`, \
             which gives each checkout a pool of its own",
            checkouts.len(),
            target.display(),
            names.join(", ")
        ));
    }
    // Only a user remap binds a unit (`key::bound_to_roots`), so the advice fits all.
    if stats.bound_by_user_remap > 0 {
        out.push(format!(
            "{} compiles were keyed to their own checkout or target dir and are shared with no \
             other, for a --remap-path-prefix of yours over a dir mmrc remaps: drop such \
             remaps to share them",
            stats.bound_by_user_remap
        ));
    }
    out
}

/// What doctor says when cargo has no rustc wrapper: run `mmrc setup`, which names
/// this binary (`exe`, the path setup writes) by its absolute path. Never a bare `mmrc`,
/// which resolves through each build's `PATH` to whichever mmrc comes first there.
fn wrapper_unset_hint(exe: Option<&Path>) -> String {
    let named = exe.map_or_else(
        || "this binary".to_string(),
        |p| format!("this binary ({})", p.display()),
    );
    format!("not set. Run `mmrc setup`. It names {named} as cargo's build.rustc-wrapper")
}

/// The service is installed (`installed`) but its socket is missing (`socket_exists`).
fn service_hint(installed: bool, socket_exists: bool) -> Option<String> {
    (installed && !socket_exists).then(|| {
        "a service is installed but its socket is missing: run `mmrc service install`".to_string()
    })
}

/// What doctor says of peer `p`, given where the local toolchain comes from (`local`): (level,
/// check, detail) for its link, its session (welcome or refusal), its toolchain state and
/// both toolchains' origins, linking and its developer dir.
fn peer_report(p: &PeerStatus, local: Option<&ToolchainOrigin>) -> Vec<(Level, String, String)> {
    let what = format!("peer {}", p.host);
    let mut out = Vec::new();
    let mut line = |level, detail: String| out.push((level, what.clone(), detail));
    let link_level = if p.connection.starts_with("up") {
        Level::Ok
    } else if p.connection == "starting" {
        Level::Info
    } else {
        Level::Warn
    };
    line(link_level, format!("link: {}", p.connection));
    let session_level = if p.session.starts_with("welcome:") {
        Level::Ok
    } else {
        Level::Warn
    };
    line(session_level, p.session.clone());
    let toolchain = match p.toolchain.as_str() {
        _ if p.local_only.is_some() => (
            Level::Info,
            "toolchain: this machine's own, so its compiles stay here (see `toolchain` above)"
                .to_string(),
        ),
        "ready" => (Level::Ok, "toolchain: ready".to_string()),
        "checking" | "syncing" | "not checked yet" | "" => {
            (Level::Info, format!("toolchain: {}", p.toolchain))
        }
        why => (Level::Warn, format!("toolchain: {why}")),
    };
    line(toolchain.0, toolchain.1);
    let theirs = if p.toolchains.is_empty() {
        if p.build.is_some() {
            "none".to_string()
        } else {
            "unknown until connected".to_string()
        }
    } else {
        p.toolchains.join(", ")
    };
    let ours = local.map_or_else(|| "unknown".to_string(), ToString::to_string);
    line(
        Level::Info,
        format!("toolchains: local {ours}, peer {theirs}"),
    );
    match p.linking.as_str() {
        "same" => line(Level::Ok, "linking: same".into()),
        "" => line(Level::Info, "linking: unknown until connected".into()),
        l => line(Level::Warn, format!("linking: stays {l}")),
    }
    match p.crossing.as_str() {
        "" => {}
        c if c.starts_with("every compile") => line(Level::Ok, format!("takes {c}")),
        c if c.starts_with("no compile") => line(Level::Warn, format!("takes {c}")),
        c => line(Level::Info, format!("takes {c}")),
    }
    // Only Macs have one: a connected peer without one says nothing of it, and `linking` above
    // whether it links.
    match (&p.developer_dir, p.build.is_some()) {
        (Some(d), _) => line(Level::Info, format!("developer dir: {d}")),
        (None, true) => {}
        (None, false) => line(
            Level::Info,
            "developer dir: unknown until connected".to_string(),
        ),
    }
    out
}

/// What doctor says of this machine's direct interfaces `ifs` (a cable to another machine), on
/// macOS when `macos`; `driver_missing` when Thunderbolt or USB4 is here without its network
/// driver. An
/// interface with no cable in is left out.
fn direct_report(
    ifs: &[crate::net::direct::Health],
    driver_missing: bool,
    macos: bool,
) -> Vec<(Level, String, String)> {
    let mut out = Vec::new();
    if driver_missing {
        out.push((
            Level::Warn,
            "direct link".to_string(),
            "Thunderbolt/USB4 is here but its network driver is not loaded, so a cable to \
             another machine carries no network: run `sudo modprobe thunderbolt_net`"
                .to_string(),
        ));
    }
    // Windows lists an adapter as up only while its cable links: a down one has no cable in.
    for h in ifs.iter().filter(|h| h.linked || !(macos || cfg!(windows))) {
        let what = format!("direct link {}", h.name);
        let mut line = |level, detail: String| out.push((level, what.clone(), detail));
        if !h.up {
            let fix = if macos {
                format!("run `sudo ifconfig {} up`", h.name)
            } else {
                format!("run `sudo ip link set {} up`", h.name)
            };
            line(
                Level::Warn,
                format!("cable in but the interface is down: {fix}"),
            );
            continue;
        }
        if h.addrs.is_empty() {
            let fix = if macos {
                "turn on the Thunderbolt Bridge service in System Settings > Network".to_string()
            } else if cfg!(windows) {
                format!(
                    "turn on Internet Protocol Version 6 in the properties of adapter {}",
                    h.name
                )
            } else {
                format!(
                    "give it a link-local address, e.g. `sudo ip link set {} up` with IPv6 on",
                    h.name
                )
            };
            line(Level::Warn, format!("cable in but no address: {fix}"));
            continue;
        }
        let addrs: Vec<String> = h.addrs.iter().map(ToString::to_string).collect();
        line(Level::Ok, format!("up, {}", addrs.join(", ")));
        if h.mtu == Some(1500) {
            let cmd = if macos {
                format!("Run `sudo ifconfig {} mtu 9000`", h.name)
            } else if cfg!(windows) {
                format!(
                    "Set Jumbo Packet in the Advanced properties of adapter {} (Device Manager)",
                    h.name
                )
            } else {
                format!("Run `sudo ip link set {} mtu 9000`", h.name)
            };
            line(
                Level::Info,
                format!(
                    "MTU 1500: jumbo frames (MTU 9000) on both machines raise throughput. \
                     mmrc does not change it. {cmd} on each"
                ),
            );
        }
    }
    out
}

/// The daemon's counters, if it answers.
fn daemon_stats(socket: &Path) -> Option<StatsSnapshot> {
    match super::control(socket, Control::Stats) {
        Ok(ControlReply::Stats(s)) => Some(*s),
        _ => None,
    }
}

/// The lines about this machine's toolchains no peer can install: those the peers found
/// (each once), else `own` (the rustc doctor runs) when there are peers. `me`: this machine's
/// name, as the farm view says it.
fn local_only_lines(peers: &[PeerStatus], own: Option<&LocalOnly>, me: &str) -> Vec<String> {
    let mut found: Vec<&LocalOnly> = Vec::new();
    for l in peers.iter().filter_map(|p| p.local_only.as_ref()) {
        if !found.contains(&l) {
            found.push(l);
        }
    }
    if found.is_empty()
        && !peers.is_empty()
        && let Some(l) = own
    {
        found.push(l);
    }
    found
        .into_iter()
        .map(|l| format!("{}: {}", l.text(me), l.fix(me)))
        .collect()
}

/// Doctor's remote section from the daemon's status `s`: the VPNs this machine is on, this
/// machine's toolchains no peer can install ([`local_only_lines`]; `own` is the rustc doctor
/// runs), each peer ([`peer_report`]), each suggested peer, and the maintenance events.
fn report_remote(
    r: &mut Report,
    s: &Status,
    local: Option<&ToolchainOrigin>,
    own: Option<&LocalOnly>,
) {
    if s.peers.is_empty() {
        r.line(
            Level::Info,
            "peers",
            "none: no other machine is in this farm",
        );
    }
    if s.vpns.is_empty() {
        r.line(Level::Info, "vpn", "none");
    }
    for v in &s.vpns {
        r.line(Level::Info, "vpn", v);
    }
    let me = crate::remote::discovery::own_host();
    for l in local_only_lines(&s.peers, own, &me) {
        r.line(Level::Warn, "toolchain", l);
    }
    for p in &s.peers {
        for (level, what, detail) in peer_report(p, local) {
            r.line(level, &what, detail);
        }
    }
    for n in &s.farm_notes {
        r.line(Level::Warn, "nearby", n);
    }
    let now = now_ms();
    for m in &s.maintenance {
        r.line(
            Level::Info,
            "maintenance",
            format!("{}, {} ago", m.what, ago(now, m.unix_ms)),
        );
    }
}

/// The config line: `ok`, or the file's error (a failure; the last good config is in force).
fn config_check(paths: &config::Paths) -> (Level, String) {
    match Config::load(paths) {
        Ok(_) => (Level::Ok, "ok".to_string()),
        Err(e) => (Level::Fail, config_error_line(&e.to_string())),
    }
}

/// Variants `doctor` lists; the rest are counted.
const VARIANTS_SHOWN: usize = 10;

/// The feature-variants section: registry units stored in many variants (when enough are),
/// then packages built with more than one feature set in the stores at `stores`
/// ([`crate::daemon::stores::all_roots`]).
fn doctor_variants(stores: &[PathBuf]) -> String {
    const WHAT: &str = "feature variants";
    let found = variants::find(stores);
    // A store that can't be read is named; the variants are the other stores'.
    let mut out = String::new();
    for (root, e) in &found.unreadable {
        let why = format!("cannot read the store at {}: {e}", root.display());
        out.push_str(&line_text(Level::Warn, WHAT, why));
        out.push('\n');
    }
    let spread = found.registry;
    if spread.worth_unifying() {
        let report = spread.report();
        let mut lines = report.lines();
        let first = lines.next().unwrap_or_default();
        out.push_str(&line_text(Level::Info, "registry variants", first));
        for l in lines {
            out.push_str("\n        ");
            out.push_str(l);
        }
        out.push('\n');
    }
    let v = found.variants;
    if v.is_empty() {
        let none = "none (each package was built with one feature set)";
        out.push_str(&line_text(Level::Ok, WHAT, none));
        return out;
    }
    let report = variants::report(&v, VARIANTS_SHOWN);
    // The report's further lines go under the check's name.
    let mut lines = report.lines();
    out.push_str(&line_text(
        Level::Info,
        WHAT,
        lines.next().unwrap_or_default(),
    ));
    for l in lines {
        out.push_str("\n        ");
        out.push_str(l);
    }
    out
}

pub(super) fn doctor() -> anyhow::Result<i32> {
    let paths = config::paths();
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
    let mut r = Report::new();
    let watch = r.watch(CHECK_MAX);

    // Config.
    let (level, detail) = config_check(&paths);
    r.line(level, "config", detail);

    // State dir.
    let probe = paths.dir.join(format!(".doctor-{}", std::process::id()));
    match config::create_state_dir(&paths.dir).and_then(|()| std::fs::write(&probe, b"")) {
        Ok(()) => {
            let _ = std::fs::remove_file(&probe);
            r.line(
                Level::Ok,
                "state dir",
                format!("{} writable", paths.dir.display()),
            );
        }
        Err(e) => r.line(
            Level::Fail,
            "state dir",
            format!("{} not writable: {e}", paths.dir.display()),
        ),
    }

    // Daemon.
    let ((level, detail), status) = daemon_check_status(&paths.socket);
    r.line(level, "daemon", detail);
    if let Some(s) = &status {
        if let Some(d) = &s.wrapper_drift {
            r.line(Level::Warn, "wrapper drift", drift_line(d));
        }
        for p in &s.farm_problems {
            r.line(
                Level::Fail,
                "farm",
                format!("{}. {}", p.text, crate::farm::capital(&p.fix)),
            );
        }
        let elsewhere = super::status::service_elsewhere(&paths.socket);
        if let Some(note) = super::status::service_note(s.started_by_service, elsewhere) {
            // On demand by design for a daemon of another socket: nothing to fix.
            let level = if elsewhere { Level::Ok } else { Level::Warn };
            r.line(level, "service", note);
        }
        let (level, detail) = storage_check(&s.storage);
        r.line(level, "storage", detail);
        if let Some(line) = super::status::encryption_line(&s.storage) {
            let level = if s.storage.key_problem.is_some() {
                Level::Warn
            } else {
                Level::Ok
            };
            r.line(level, "encryption", line);
        }
        for line in super::status::degraded(s) {
            r.line(Level::Warn, "admission", line);
        }
    }
    if cfg!(target_os = "macos") {
        let somaxconn = crate::setup::sysctl_program()
            .and_then(|p| crate::setup::read_sysctl(&p, &["kern.ipc.somaxconn"]).ok())
            .map(|v| v[0]);
        if let Some(hint) = somaxconn_hint(&paths.dir, somaxconn) {
            r.line(Level::Warn, "listen backlog", hint);
        }
    }
    if let Some((level, detail)) = first_run_line(&paths.dir) {
        r.line(level, "first runs", detail);
    }

    if let Some(hint) = service_hint(crate::service::serves(&paths.socket), paths.socket.exists()) {
        r.line(Level::Warn, "service", hint);
    }
    // A Mac with no GUI login session runs the service only while a session exists
    // (said only when the service is this socket's).
    if crate::service::serves(&paths.socket)
        && let Some(hint) = crate::service::session_hint()
    {
        r.line(Level::Warn, "service", hint);
    }

    // Toolchain.
    // A variable that is not Unicode is left out: none of cargo's or rustc's is one.
    let env: Vec<(String, String)> = std::env::vars_os()
        .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
        .collect();
    let mut own = None;
    let by_path = toolchain_by_path(&cwd, std::env::var("RUSTUP_TOOLCHAIN").ok().as_deref());
    let asked = match &by_path {
        Some(_) => None,
        None => Some(ask_rustc(&PathBuf::from("rustc"), &cargos_rustc(), |p| {
            toolchain::ToolchainCache::new().get(&[p.to_path_buf()], &env, &cwd)
        })),
    };
    let origin = match asked {
        None => {
            let why = by_path.as_deref().map(not_run).unwrap_or_default();
            r.line(Level::Warn, "rustc", why);
            None
        }
        Some(Ok(tc)) => {
            let origin = toolchain::origin(&tc);
            own = LocalOnly::from_origin(&origin, &tc.sysroot, &tc.release);
            r.line(
                Level::Ok,
                "rustc",
                format!(
                    "{} ({}), fingerprint {}, from {origin}",
                    tc.release,
                    tc.host,
                    &crate::hashcache::hex(&tc.fingerprint)[..16]
                ),
            );
            Some(origin)
        }
        Some(Err(e)) => {
            r.line(Level::Fail, "rustc", format!("rustc on PATH unusable: {e}"));
            None
        }
    };

    // Peers, suggestions, what the daemon did on its own, and the hints from its counters.
    let cfg = Config::load_or_last_good(&paths).0;
    if let Some(s) = &status {
        report_remote(&mut r, s, origin.as_ref(), own.as_ref());
    }
    let ifs = crate::net::direct::health();
    let lines = direct_report(
        &ifs,
        crate::net::direct::driver_missing(),
        cfg!(target_os = "macos"),
    );
    for (level, what, detail) in lines {
        r.line(level, &what, detail);
    }
    let stats = status.as_ref().and_then(|_| daemon_stats(&paths.socket));
    if let Some(stats) = &stats {
        let log = &stats.log_suppressed;
        if !log.is_empty() {
            let kinds: Vec<String> = log.iter().map(|(k, n)| format!("{k} {n}")).collect();
            r.line(
                Level::Info,
                "log",
                format!(
                    "{} repeated warnings were logged once a minute instead of each time ({})",
                    log.values().sum::<u64>(),
                    kinds.join(", ")
                ),
            );
        }
    }

    // What a missing cross tool would add is a hint: most projects need none.
    for (ready, line) in super::elsewhere::platform_lines() {
        let level = if ready { Level::Ok } else { Level::Info };
        r.line(level, "platform", line);
    }

    r.line(Level::Info, "tools", super::install::doctor_line(&cfg));
    if status.is_some() {
        for l in super::install::farm_lines(&paths.socket) {
            r.line(Level::Info, "farm tools", l);
        }
    }

    r.line(
        Level::Info,
        "incremental",
        incremental_line(&paths.dir, &cwd, &cfg, stats.as_ref()),
    );
    r.line(Level::Info, "dev", dev_line(&paths.dir, &cwd));

    // Target dir, its store, clone support there. Nothing on the storage's drive is asked
    // while it hangs (the storage line says so).
    let hung = (status.as_ref()).is_some_and(|s| s.storage.drive_hung_secs.is_some());
    if !hung {
        let default_store = cfg.store_root();
        let store_root = match cargo_target_dir(&cwd, by_path.as_deref()) {
            Ok(Some((t, ws))) => {
                // Pooled builds (plain cargo with `[cargo] pool = true`, and `mmrc cargo`)
                // build in the pool's slots, not in cargo's own target dir.
                let pool = cfg.pool_root_dir();
                if pool_builds_here(&cfg, &t, &ws) {
                    r.line(
                        Level::Info,
                        "target dir",
                        format!(
                            "{} (cargo's). Pooled builds go to the pool {} (`[cargo] pool = true`)",
                            t.display(),
                            pool.display()
                        ),
                    );
                    store_line(&mut r, &cfg, &pool, "the pool", &default_store, Level::Warn)
                } else {
                    r.line(Level::Info, "target dir", t.display());
                    let root = store_line(
                        &mut r,
                        &cfg,
                        &t,
                        "the target dir",
                        &default_store,
                        Level::Warn,
                    );
                    // `mmrc cargo` builds in the pool: said only when its store is elsewhere.
                    let pool_store = store_for(
                        &cfg,
                        &pool,
                        &default_store,
                        &store::device_of,
                        &store::mount_point,
                    );
                    if !store::same_device(&pool, &pool_store) {
                        r.line(
                            Level::Info,
                            "pool",
                            format!(
                                "`mmrc cargo` builds in {}, on another device than its store \
                             {}: restores there are plain copies",
                                pool.display(),
                                pool_store.display()
                            ),
                        );
                    }
                    root
                }
            }
            none => {
                match none {
                    Err(why) => r.line(Level::Warn, "target dir", why),
                    Ok(_) => r.line(
                        Level::Info,
                        "target dir",
                        format!("{} is not in a cargo project", cwd.display()),
                    ),
                }
                r.line(Level::Info, "store", default_store.display());
                default_store
            }
        };
        match clone_supported(&store_root) {
            Ok(None) => match cfg.storage_missing().filter(|s| store_root.starts_with(s)) {
                Some(s) => r.line(
                    Level::Warn,
                    "clone",
                    format!(
                        "the storage folder {} is missing (compiles run uncached): plug its drive \
                     back in, or run mmrc setup",
                        s.display()
                    ),
                ),
                None => r.line(
                    Level::Info,
                    "clone",
                    format!(
                        "{} is not there yet (the first cached compile makes it): not checked",
                        store_root.display()
                    ),
                ),
            },
            Ok(Some(true)) => r.line(
                Level::Ok,
                "clone",
                format!("copy-on-write clones work in {}", store_root.display()),
            ),
            // Never on Windows, where nothing here changes it.
            Ok(Some(false)) => r.line(
                if cfg!(windows) {
                    Level::Info
                } else {
                    Level::Warn
                },
                "clone",
                format!(
                    "no copy-on-write clones in {}: stores and restores are full copies{}",
                    store_root.display(),
                    if cfg!(windows) {
                        ""
                    } else {
                        " (its filesystem has none: APFS, Btrfs and XFS do)"
                    }
                ),
            ),
            Err(e) => r.line(
                Level::Fail,
                "clone",
                format!("cannot write in {}: {e}", store_root.display()),
            ),
        }
        if crate::sys::fs::ignores_owners(&store_root)
            && let Some(hint) = no_owners_hint(&store_root, Path::new("/Users"), crate::sys::euid())
        {
            r.line(Level::Warn, "store", hint);
        }
    }
    if let Some((level, text)) = overlay_gc_line(&paths.dir) {
        r.line(level, "pool", text);
    }

    // Is mmrc actually in use here?
    let rustc = effective_rustc(&cwd);
    let through_link = rustc
        .as_ref()
        .is_some_and(|(v, _)| crate::cargo_config::is_our_rustc(v) && runs_mmrc(Path::new(v)));
    match effective_wrapper(&cwd) {
        Some((v, from)) => {
            let mut kind = wrapper_kind(&v);
            // An absolute path that runs no mmrc: cargo can't start it, so every build fails.
            if kind == "mmrc" && Path::new(&v).is_absolute() && !runs_mmrc(Path::new(&v)) {
                kind = "missing";
            }
            let level = match kind {
                "mmrc" => Level::Ok,
                "missing" => Level::Fail,
                "unset" if through_link => Level::Ok,
                _ => Level::Warn,
            };
            let hint = match kind {
                "sccache" => ". Run `mmrc setup` to replace it with mmrc",
                "unset" if through_link => ". Cargo's build.rustc still runs mmrc",
                "unset" => ". mmrc is not in use",
                "something else" => ". mmrc is not in use",
                "missing" => {
                    ". No mmrc is there, so every cargo build here fails. Install mmrc again and \
                     run `mmrc setup`, or take the line out"
                }
                _ => "",
            };
            r.line(
                level,
                "RUSTC_WRAPPER",
                format!("{kind} ({v:?} from {from}){hint}"),
            );
        }
        None => r.line(
            Level::Warn,
            "RUSTC_WRAPPER",
            wrapper_unset_hint(crate::service::program().ok().as_deref()),
        ),
    }
    let rustup = crate::rustc_entry::from_rustup(&|k| std::env::var_os(k));
    let (level, detail) = rustc_check(rustc, &runs_mmrc, rustup);
    r.line(level, "build.rustc", detail);
    // What the shim adds to cargo here.
    let env: Vec<_> = std::env::vars_os().collect();
    let (level, detail) = invocation_check(&crate::cargo_config::invocation(&[], &cwd, &env));
    r.line(level, "runner", detail);
    // Plain cargo through the shim.
    let bin = crate::activation::bin_dir();
    let setup_fixes = crate::service::program().is_ok_and(|mmrc| {
        crate::activation::shim_pending(&bin, &mmrc, &crate::activation::login_shell())
    });
    let (level, detail) = shim_check(
        &std::env::var_os("PATH").unwrap_or_default(),
        &bin,
        std::env::var_os(crate::cli::cargo::REAL_CARGO_ENV).as_deref(),
        setup_fixes,
    );
    let shimmed = level == Level::Ok;
    r.line(level, "cargo", detail);
    // The shim raises the limit itself.
    let jobs =
        std::fs::read_to_string((crate::config::paths().dir).join(crate::cargo_config::JOBS_FILE));
    if !shimmed
        && let Some(files) = crate::daemon::server::nofile_soft()
        && let Some(detail) = few_files(files, &jobs.unwrap_or_default())
    {
        r.line(Level::Warn, "open files", detail);
    }
    // Windows: whether members can reach the farm port.
    match crate::firewall::rules() {
        Ok(rules) if rules.farm == crate::firewall::Rule::NotNeeded => {}
        Ok(rules) => {
            let port = cfg.farm_port();
            let program = crate::service::windows::daemon_program(&crate::config::paths());
            if rules.cover(port, &program) {
                r.line(
                    Level::Ok,
                    "firewall",
                    format!(
                        "rules {} and {} let members connect to port {port}",
                        crate::firewall::RULE_NAME,
                        crate::firewall::DAEMON_RULE_NAME
                    ),
                );
            } else if rules.farm.lets_in(port) {
                r.line(
                    Level::Warn,
                    "firewall",
                    format!(
                        "no rule lets {} in. Windows asks whether to allow it when it listens. \
                         run `mmrc setup` (it adds rule {})",
                        program.display(),
                        crate::firewall::DAEMON_RULE_NAME
                    ),
                );
            } else {
                r.line(
                    Level::Warn,
                    "firewall",
                    format!(
                        "no rule lets members connect to port {port}: this machine sends its \
                         compiles, but members cannot send it theirs. Run `mmrc setup` (it adds \
                         rule {})",
                        crate::firewall::RULE_NAME
                    ),
                );
            }
        }
        Err(e) => r.line(
            Level::Warn,
            "firewall",
            format!("its rules cannot be read: {e}"),
        ),
    }
    // Windows: hard links keep the binary they were made to.
    if cfg!(windows)
        && let Ok(mmrc) = crate::service::program()
    {
        for l in crate::activation::links() {
            if crate::activation::is_mmrc_link(&l)
                && l != mmrc
                && !crate::activation::link_is(&l, &mmrc)
            {
                r.line(
                    Level::Warn,
                    "links",
                    format!(
                        "{} runs another mmrc than {}: run `mmrc setup` to link it again",
                        l.display(),
                        mmrc.display()
                    ),
                );
            }
        }
    }
    if std::env::var_os("MMRC_DISABLE").is_some_and(|v| v == "1") {
        r.line(
            Level::Warn,
            "MMRC_DISABLE",
            "=1: the wrapper runs plain rustc",
        );
    }

    if let (Some(s), Some(stats)) = (&status, &stats) {
        for h in hints(s, stats, &cfg) {
            r.line(Level::Warn, "hint", h);
        }
    }

    // Packages built with more than one feature set, in every store (a large one takes long).
    drop(watch);
    if !hung {
        println!("{}", doctor_variants(&stores::all_roots(&cfg)));
    }

    Ok(if r.failed { 1 } else { 0 })
}

/// Pooled runs whose crate use never reached cargo's `.global-cache`: a warning
/// with the cause while merges fail, then a note of the count.
fn overlay_gc_line(dir: &Path) -> Option<(Level, String)> {
    let n = crate::fetch::overlay_gc_unrecorded(dir);
    if n == 0 {
        return None;
    }
    Some(match crate::fetch::overlay_gc_failure(dir) {
        Some(why) => (
            Level::Warn,
            format!(
                "{n} pooled runs did not record their crate use in cargo's .global-cache \
                 ({why}): cargo's automatic gc may delete sources they use"
            ),
        ),
        None => (
            Level::Info,
            format!(
                "{n} earlier pooled runs did not record their crate use in cargo's .global-cache"
            ),
        ),
    })
}

/// The store the daemon picks for target dir `t` (as `daemon::stores` does): under the
/// config's `[[store]]` entries and `per_volume_stores`, with `device` and
/// `mount` reading the filesystem.
fn store_for(
    cfg: &Config,
    t: &Path,
    default_store: &Path,
    device: &dyn Fn(&Path) -> Option<u64>,
    mount: &dyn Fn(&Path) -> Option<PathBuf>,
) -> PathBuf {
    store::choose_store_root(
        t,
        default_store,
        &cfg.store_overrides(),
        cfg.per_volume_stores(),
        device,
        mount,
    )
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// A rustc that is not on `PATH` is looked for in cargo's home; one there that fails is
    /// not passed over.
    #[test]
    fn a_rustc_off_the_path_is_found_in_cargos_home() {
        use std::io::{Error, ErrorKind};
        let td = tempfile::tempdir().unwrap();
        let (named, beside) = (Path::new("rustc"), td.path().join("rustc"));
        let ask = |kind: ErrorKind| {
            ask_rustc(named, &beside, |p| match p == named {
                true => Err(Error::from(kind)),
                false => Ok(p.to_path_buf()),
            })
            .map_err(|e| e.kind())
        };
        assert_eq!(ask(ErrorKind::NotFound), Err(ErrorKind::NotFound));
        std::fs::write(&beside, "").unwrap();
        assert_eq!(ask(ErrorKind::NotFound), Ok(beside.clone()));
        let denied = ErrorKind::PermissionDenied;
        assert_eq!(ask(denied), Err(denied));
    }

    /// With `[cargo] pool = true`, plain cargo builds in the pool unless the
    /// target dir is configured elsewhere (the pool steps aside); with the pool off, in cargo's.
    #[test]
    fn pool_builds_here_follows_the_pool_setting() {
        let ws = Path::new("/w/ws");
        let mut cfg = Config::default();
        assert!(!pool_builds_here(&cfg, &ws.join("target"), ws));
        cfg.cargo.pool = Some(true);
        assert!(pool_builds_here(&cfg, &ws.join("target"), ws));
        assert!(!pool_builds_here(&cfg, Path::new("/elsewhere/t"), ws));
    }

    /// A project just cloned can name programs of its own as its toolchain: doctor runs none of
    /// them.
    #[test]
    fn a_projects_own_toolchain_is_not_run() {
        let d = tempfile::tempdir().unwrap();
        let ws = d.path().join("ws");
        let member = ws.join("crates/a");
        std::fs::create_dir_all(&member).unwrap();
        std::fs::write(ws.join("Cargo.toml"), "[workspace]\n").unwrap();
        let (new, old) = (ws.join("rust-toolchain.toml"), ws.join("rust-toolchain"));
        let of = |file: &Path, text: &str| {
            std::fs::write(file, text).unwrap();
            let found = toolchain_by_path(&member, None);
            assert_eq!(toolchain_by_path(&member, Some("")), found);
            assert_eq!(toolchain_by_path(&member, Some("stable")), None);
            std::fs::remove_file(file).unwrap();
            found
        };
        let by_path = "[toolchain]\npath = \"/proc/self/cwd/tools\"\n";
        assert_eq!(of(&new, by_path), Some(new.clone()));
        assert_eq!(of(&old, by_path), Some(old.clone()));
        assert_eq!(of(&old, "/w/ws/tools\n"), Some(old.clone()));
        assert_eq!(of(&old, "C:\\ws\\tools\n"), Some(old.clone()));
        for plain in [
            "1.95.0\n",
            "[toolchain]\nchannel = \"nightly-2026-01-01\"\ntargets = [\"a/b\"]\n",
        ] {
            assert_eq!(of(&old, plain), None, "{plain}");
            assert_eq!(of(&new, plain), None, "{plain}");
        }
        // Whichever of two in one dir rustup prefers; one further out does not count.
        std::fs::write(&new, "[toolchain]\nchannel = \"stable\"\n").unwrap();
        assert_eq!(of(&old, by_path), Some(old.clone()));
        assert_eq!(of(&d.path().join("rust-toolchain"), by_path), None);

        let why = cargo_target_dir(&member, Some(&old)).unwrap_err();
        assert!(why.contains("rust-toolchain"), "{why}");
        assert_eq!(cargo_target_dir(d.path(), Some(&old)), Ok(None));
    }

    /// A store on a drive that ignores owners is reported where another user could change it.
    #[cfg(unix)]
    #[test]
    fn a_store_other_users_can_change_is_reported() {
        let d = tempfile::tempdir().unwrap();
        assert!(!crate::sys::fs::ignores_owners(&d.path().join("none")));
        let homes = d.path().join("Users");
        std::fs::create_dir_all(homes.join("one")).unwrap();
        let me = crate::sys::euid();
        let store = Path::new("/Volumes/Ext/mmrc/store");
        assert_eq!(no_owners_hint(store, &homes, me), None);
        assert_eq!(no_owners_hint(store, &d.path().join("none"), me), None);
        if me >= 500 {
            // As the other user of this Mac sees it.
            let hint = no_owners_hint(store, &homes, me + 1).unwrap();
            assert!(hint.contains("/Volumes/Ext/mmrc/store"), "{hint}");
        }
    }

    /// Doctor's store for a target dir on another volume is the one the daemon uses:
    /// the `[[store]]` entry for that volume, or with `per_volume_stores` its own store.
    #[test]
    fn store_line_follows_store_overrides_and_per_volume() {
        let td = tempfile::tempdir().unwrap();
        let default = td.path().join("state/store");
        let vol = td.path().join("vol");
        std::fs::create_dir_all(&vol).unwrap();
        let t = vol.join("proj/target");
        let device = |p: &Path| Some(if p.starts_with(&vol) { 2 } else { 1 });
        let mount = |p: &Path| p.starts_with(&vol).then(|| vol.clone());
        let plain = Config::default();
        assert_eq!(store_for(&plain, &t, &default, &device, &mount), default);
        let root = vol.join("my-store");
        let listed = Config {
            store: vec![config::StoreOverride {
                mount: vol.clone(),
                root: root.clone(),
            }],
            ..Config::default()
        };
        assert_eq!(store_for(&listed, &t, &default, &device, &mount), root);
        let per_volume = Config {
            per_volume_stores: Some(true),
            ..Config::default()
        };
        assert_eq!(
            store_for(&per_volume, &t, &default, &device, &mount),
            store::per_volume_root(&vol)
        );
    }
    use crate::protocol::{Channel, Hello};

    /// Failed usage merges are reported with their cause, then as a note.
    #[test]
    fn overlay_gc_failures_reported() {
        let d = tempfile::tempdir().unwrap();
        assert_eq!(overlay_gc_line(d.path()), None);
        let f = d.path().join(crate::fetch::OVERLAY_GC_UNRECORDED);
        std::fs::write(&f, "3\nno sqlite3 on PATH\n").unwrap();
        let (level, text) = overlay_gc_line(d.path()).unwrap();
        assert_eq!(level, Level::Warn);
        assert!(text.contains("no sqlite3 on PATH"), "{text}");
        std::fs::write(&f, "3\n").unwrap();
        assert_eq!(overlay_gc_line(d.path()).unwrap().0, Level::Info);
    }

    /// A daemon of another protocol is a doctor failure naming both versions; a missing one
    /// only a warning.
    #[test]
    fn daemon_version_mismatch_fails() {
        let d = tempfile::tempdir().unwrap();
        let sock = d.path().join("d.sock");
        crate::cli::fake::mismatched(&sock);
        let (level, detail) = daemon_check(&sock);
        assert!(level == Level::Fail, "{detail}");
        assert_eq!(
            detail,
            format!(
                "daemon b99 (protocol 99) differs from this mmrc {}",
                Hello::ours(Channel::Local)
            )
        );
        let mut r = Report::new();
        r.line(level, "daemon", detail);
        assert!(r.failed, "doctor exits 1");
        // A check that hangs after it is placed by it.
        let line = hung_line(&r.last.lock().unwrap().0, CHECK_MAX);
        let start = "FAIL  doctor: the check after \"daemon\" got no answer for 60 s";
        assert!(line.starts_with(start), "{line}");

        let (level, detail) = daemon_check(&d.path().join("none.sock"));
        assert!(level == Level::Warn, "{detail}");
    }

    /// `config: ok`, or the same error line as `status`.
    #[test]
    fn config_ok_or_its_error() {
        let d = tempfile::tempdir().unwrap();
        let paths = config::Paths {
            dir: d.path().join("state"),
            socket: d.path().join("d.sock"),
            config_file: d.path().join("c.toml"),
        };
        let (level, detail) = config_check(&paths);
        assert!(level == Level::Ok && detail == "ok", "{detail}");
        std::fs::write(&paths.config_file, "cores = 2\nbogus = 1\n").unwrap();
        let (level, detail) = config_check(&paths);
        assert!(level == Level::Fail, "{detail}");
        let want = format!(
            "ERROR {}:2:1: unknown field `bogus`",
            paths.config_file.display()
        );
        assert!(detail.starts_with(&want), "{detail}");
        assert!(detail.ends_with(" (using last good config)"), "{detail}");
    }

    #[test]
    fn a_shell_with_few_files_is_named() {
        let jobs = crate::cargo_config::jobs_text(66);
        let s = few_files(256, &jobs).unwrap();
        assert!(s.contains("256 files") && s.contains("66 jobs"), "{s}");
        assert!(s.contains("ulimit -n 10240"), "{s}");
        assert_eq!(few_files(1024, &jobs), None);
        assert_eq!(few_files(256, &crate::cargo_config::jobs_text(18)), None);
        assert_eq!(few_files(1, ""), None);
    }

    /// Doctor says whether `cargo` on PATH is the shim, and whether a
    /// `MMRC_REAL_CARGO` resolves.
    #[test]
    fn shim_on_path_or_not() {
        use crate::sys::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let (bin, real) = (d.path().join("bin"), d.path().join("real"));
        for (dir, body) in [(&bin, "shim"), (&real, "real")] {
            std::fs::create_dir_all(dir).unwrap();
            std::fs::write(dir.join("cargo"), body).unwrap();
            std::fs::set_permissions(dir.join("cargo"), std::fs::Permissions::from_mode(0o755))
                .unwrap();
        }
        let path = |v: &[&Path]| std::env::join_paths(v).unwrap();
        let (l, s) = shim_check(&path(&[&bin, &real]), &bin, None, false);
        assert_eq!(l, Level::Ok, "{s}");
        assert!(s.contains("GUI"), "{s}");
        // Another cargo first: `mmrc setup` is the fix only when setup would change something.
        let (l, s) = shim_check(&path(&[&real, &bin]), &bin, None, true);
        assert_eq!(l, Level::Warn, "{s}");
        assert!(s.contains("not mmrc's shim"), "{s}");
        assert!(s.contains("run `mmrc setup`"), "{s}");
        let (l, s) = shim_check(&path(&[&real, &bin]), &bin, None, false);
        assert_eq!(l, Level::Warn, "{s}");
        assert!(!s.contains("mmrc setup"), "{s}");
        assert!(
            s.contains("this PATH does not come from it") && s.contains("open a new login shell"),
            "{s}"
        );
        let gone = d.path().join("gone/cargo");
        let (l, _) = shim_check(&path(&[&real]), &bin, Some(gone.as_os_str()), false);
        assert_eq!(l, Level::Fail);
        // A MMRC_REAL_CARGO (under a shim, or inherited by a shell started from
        // one) says nothing of what plain cargo runs here: PATH does.
        let real_cargo = real.join("cargo");
        let (l, s) = shim_check(&path(&[&real]), &bin, Some(real_cargo.as_os_str()), false);
        assert_eq!(l, Level::Warn, "{s}");
        assert!(s.contains("plain cargo here is the real one"), "{s}");
        let (l, s) = shim_check(
            &path(&[&bin, &real]),
            &bin,
            Some(real_cargo.as_os_str()),
            false,
        );
        assert_eq!(l, Level::Ok, "{s}");
    }

    /// The toolchain no peer can install is said once, naming this machine, however many peers
    /// found it; their own lines point at it instead of repeating it. Doctor's own rustc stands
    /// in when no peer has said yet, and only when there are peers.
    #[test]
    fn local_only_said_once() {
        use crate::protocol::PeerStatus;
        let brew = LocalOnly {
            what: "Homebrew rust 1.100.1".into(),
            release: "1.100.1".into(),
            homebrew: true,
        };
        let peer = |host: &str| PeerStatus {
            host: host.into(),
            state: "connected".into(),
            toolchain: "local only: this machine's Homebrew rust 1.100.1 cannot be installed there"
                .into(),
            local_only: Some(brew.clone()),
            ..PeerStatus::default()
        };
        let peers = [peer("a"), peer("b")];
        let want = "studio builds with Homebrew rust 1.100.1, which other machines cannot \
                    install: run `mmrc setup` on studio to switch it to rustup's 1.100.1";
        assert_eq!(local_only_lines(&peers, None, "studio"), [want]);
        assert_eq!(local_only_lines(&peers, Some(&brew), "studio"), [want]);
        let mut ready = peer("c");
        ready.toolchain = "ready".into();
        ready.local_only = None;
        assert_eq!(
            local_only_lines(std::slice::from_ref(&ready), Some(&brew), "studio"),
            [want]
        );
        assert!(local_only_lines(&[ready], None, "studio").is_empty());
        assert!(local_only_lines(&[], Some(&brew), "studio").is_empty());
        let lines: Vec<String> = peer_report(&peers[0], None)
            .into_iter()
            .map(|(l, w, d)| line_text(l, &w, d))
            .collect();
        assert!(
            lines.contains(
                &"      peer a: toolchain: this machine's own, so its compiles stay here (see \
                  `toolchain` above)"
                    .to_string()
            ),
            "{lines:#?}"
        );
        assert!(
            !lines.iter().any(|l| l.contains("Homebrew rust")),
            "{lines:#?}"
        );
    }

    /// The advice for a missing wrapper is `mmrc setup` and this
    /// binary's absolute path, never a bare `mmrc`.
    #[test]
    fn wrapper_unset_hint_names_setup_and_the_absolute_path() {
        let h = wrapper_unset_hint(Some(Path::new("/opt/rf/bin/mmrc")));
        assert_eq!(
            h,
            "not set. Run `mmrc setup`. It names this binary (/opt/rf/bin/mmrc) as \
             cargo's build.rustc-wrapper"
        );
        let h = wrapper_unset_hint(None);
        assert!(h.contains("`mmrc setup`"), "{h}");
        assert!(!h.contains("=mmrc") && !h.contains("\"mmrc\""), "{h}");
    }

    #[test]
    fn wrapper_kinds() {
        assert_eq!(wrapper_kind("mmrc"), "mmrc");
        assert_eq!(wrapper_kind("/home/u/.cargo/bin/mmrc"), "mmrc");
        assert_eq!(wrapper_kind("/opt/homebrew/bin/sccache"), "sccache");
        assert_eq!(wrapper_kind(""), "unset");
        assert_eq!(wrapper_kind("ccache"), "something else");
    }

    #[test]
    fn rustc_check_lines() {
        let runs = |_: &Path| true;
        let broken = |_: &Path| false;
        let link = "/h/.mmrc/libexec/rustc".to_string();
        let cfg = "/h/.cargo/config.toml".to_string();
        let (l, t) = rustc_check(Some((link.clone(), cfg.clone())), &runs, Some(true));
        assert_eq!(l, Level::Ok, "{t}");
        assert!(
            t.contains("empty RUSTC_WRAPPER still compiles through mmrc"),
            "{t}"
        );
        let (l, t) = rustc_check(Some((link, cfg.clone())), &broken, Some(true));
        assert_eq!(l, Level::Fail, "{t}");
        assert!(t.contains("mmrc setup"), "{t}");
        let (l, t) = rustc_check(
            Some(("/x/rustc".into(), "environment RUSTC".into())),
            &runs,
            Some(true),
        );
        assert_eq!(l, Level::Warn, "{t}");
        // The wrapper still runs, with that rustc.
        assert!(
            t.contains("empty RUSTC_WRAPPER compiles outside mmrc") && t.contains("MMRC_DISABLE=1"),
            "{t}"
        );
        let (l, t) = rustc_check(Some(("/opt/rustc".into(), cfg)), &runs, Some(true));
        assert_eq!(l, Level::Warn, "{t}");
        assert!(t.contains("outside mmrc"), "{t}");
        let (l, t) = rustc_check(None, &runs, Some(true));
        assert_eq!(l, Level::Warn, "{t}");
        assert!(t.contains("mmrc setup"), "{t}");
        // A rustc that is not rustup's: the link hides its upgrades, none is right.
        let link = "/h/.mmrc/libexec/rustc".to_string();
        let (l, t) = rustc_check(Some((link, "/c".into())), &runs, Some(false));
        assert_eq!(l, Level::Warn, "{t}");
        assert!(t.contains("E0514") && t.contains("mmrc setup"), "{t}");
        let (l, t) = rustc_check(None, &runs, Some(false));
        assert_eq!(l, Level::Ok, "{t}");
    }

    #[test]
    fn wrapper_from_cargo_config() {
        let d = tempfile::tempdir().unwrap();
        let sub = d.path().join("a/b");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::create_dir_all(d.path().join("a/.cargo")).unwrap();
        std::fs::write(
            d.path().join("a/.cargo/config.toml"),
            "[build]\nrustc-wrapper = \"sccache\"\n",
        )
        .unwrap();
        let files = cargo_config_files(&sub);
        assert_eq!(files[0], d.path().join("a/.cargo/config.toml"));
    }

    /// A wrapper set in a file the config includes is the one cargo runs: a file goes before
    /// what it includes, and both before the next file.
    #[test]
    fn a_wrapper_in_an_included_config_file_is_found() {
        let d = tempfile::tempdir().unwrap();
        let file = |name: &str, text: &str| {
            let f = d.path().join(name);
            std::fs::write(&f, text).unwrap();
            f
        };
        let inner = file(
            "inner.toml",
            "[build]\nrustc-wrapper = \"sccache\"\nrustc = \"r\"\n",
        );
        let near = file(
            "near.toml",
            "include = [\"inner.toml\"]\nbuild.rustc = \"near\"\n",
        );
        let home = file("home.toml", "[build]\nrustc-wrapper = \"mmrc\"\n");
        let files = vec![near.clone(), home];
        assert_eq!(
            build_setting(files.clone(), "rustc-wrapper"),
            Some(("sccache".into(), inner.display().to_string()))
        );
        assert_eq!(
            build_setting(files.clone(), "rustc"),
            Some(("near".into(), near.display().to_string()))
        );
        assert_eq!(build_setting(files, "target-dir"), None);
    }

    /// With both `config` and `config.toml` in a dir, the files are the ones cargo reads:
    /// `config`, in the project and in the cargo home.
    #[test]
    fn config_files_prefer_extensionless_config() {
        let d = tempfile::tempdir().unwrap();
        let sub = d.path().join("p/b");
        std::fs::create_dir_all(&sub).unwrap();
        let home = d.path().join("home");
        for dir in [d.path().join("p/.cargo"), home.clone()] {
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("config"), "[build]\nrustc-wrapper = \"m\"\n").unwrap();
            std::fs::write(dir.join("config.toml"), "[build]\nrustc-wrapper = \"s\"\n").unwrap();
        }
        let files = cargo_config_files_with(&sub, Some(home.clone()));
        assert_eq!(
            files,
            vec![d.path().join("p/.cargo/config"), home.join("config")]
        );
    }

    /// Entries of one package with two feature sets: the section names them and recommends
    /// `cargo hakari`.
    #[test]
    fn doctor_prints_hakari_recommendation() {
        use crate::variants::tests::{entry, store_with, unit};
        let d = tempfile::tempdir().unwrap();
        store_with(
            &d.path().join("s"),
            &[
                entry(Some(unit("serde", &["derive"]))),
                entry(Some(unit("serde", &["derive", "std"]))),
                entry(None),
            ],
        );
        let out = doctor_variants(&[d.path().join("s"), d.path().join("none")]);
        assert!(out.contains("feature variants"), "{out}");
        assert!(out.contains("serde 1.0.0"), "{out}");
        assert!(out.contains("cargo hakari"), "{out}");

        assert!(!out.contains("registry variants"), "{out}");

        // Registry units in many variants: two lines on what they cost and what unifies them.
        let d = tempfile::tempdir().unwrap();
        let mut entries = Vec::new();
        for i in 0..crate::variants::SPREAD_UNITS_MIN {
            for n in 0..3 {
                let e = crate::variants::tests::registry_entry(&format!("dep{i}"), &[], n, true);
                entries.push(e);
            }
        }
        store_with(&d.path().join("s"), &entries);
        let out = doctor_variants(&[d.path().join("s")]);
        assert!(out.contains("registry variants"), "{out}");
        assert!(out.contains("workspace-hack"), "{out}");

        // Nothing to unify: no recommendation.
        let d = tempfile::tempdir().unwrap();
        store_with(&d.path().join("s"), &[entry(Some(unit("serde", &["std"])))]);
        let out = doctor_variants(&[d.path().join("s")]);
        assert!(out.contains("feature variants"), "{out}");
        assert!(!out.contains("cargo hakari"), "{out}");
    }

    fn status() -> Status {
        Status {
            pid: 7,
            build: "1.0.0-b1".into(),
            protocol: 1,
            started_by: crate::protocol::StartedBy::Launchd,
            config_file: "/c.toml".into(),
            config_error: None,
            slots_total: 4,
            slots_in_use: 0,
            waiting: 0,
            flights: Vec::new(),
            stores: Vec::new(),
            store_bytes: 0,
            pool_bytes: None,
            peers: Vec::new(),
            queue: Vec::new(),
            slots_follow_rustc: true,
            swap_used: 0,
            swap_total: 0,
            wrapper_drift: None,
            started_by_service: true,
            maintenance: Vec::new(),
            plain_copy_mounts: Vec::new(),
            last_unknown_flag: None,
            slots_stopped: 0,
            slots_outside: 0,
            builds: Vec::new(),
            storage: Default::default(),
            jobserver_off: None,
            liveness_off: false,
            placement: None,
            farm_problems: Vec::new(),
            farm_notes: Vec::new(),
            vpns: Vec::new(),
            estimates: Vec::new(),
            rules: Default::default(),
            bound_crates: Vec::new(),
            shared_targets: Vec::new(),
            days: Vec::new(),
            build_scripts: Default::default(),
        }
    }

    fn passthrough(stats: &mut StatsSnapshot, reason: &str, n: u64) {
        stats.passthrough += n;
        stats.passthrough_reasons.insert(reason.into(), n);
    }

    const INCREMENTAL: &str = "cargo's dev profile is incremental for these workspace units, \
        so mmrc runs them uncached and never sends them to a peer. To keep fast edits and the \
        cache, set `[profile.dev] incremental = false` (or `CARGO_INCREMENTAL=0`) and run `mmrc \
        incremental cache-first`: mmrc then uses a cached unit when there is one and compiles \
        incrementally when there is not";

    #[test]
    fn dev_line_says_the_mode_here() {
        use crate::choices::Choice;
        use crate::dev::{Book, Mode};
        let d = tempfile::tempdir().unwrap();
        let cwd = crate::placement::rule::canonical(d.path(), d.path());
        assert_eq!(
            dev_line(d.path(), &cwd),
            "off here (the default): development builds are compiled as cargo asks. `mmrc dev \
             fast` makes them compile faster"
        );
        let mut b = Book::default();
        b.set(None, Mode::parse("fast opt-level=1").unwrap());
        b.save(&d.path().join(Mode::FILE)).unwrap();
        let line = dev_line(d.path(), &cwd);
        assert!(
            line.starts_with("fast opt-level=1 here (this machine's choice): "),
            "{line}"
        );
        std::fs::write(d.path().join(Mode::FILE), r#"{"machine":"faster"}"#).unwrap();
        let line = dev_line(d.path(), &cwd);
        assert!(line.contains("cannot be read"), "{line}");
    }

    /// The mode here, where it came from, and the daemon's counts when there are any.
    #[test]
    fn incremental_line_says_the_mode_here() {
        use crate::choices::Choice;
        use crate::incremental::{Book, Mode};
        const FILE: &str = Mode::FILE;
        let d = tempfile::tempdir().unwrap();
        let cwd = crate::placement::rule::canonical(d.path(), d.path());
        let line = incremental_line(d.path(), &cwd, &Config::default(), None);
        assert!(line.starts_with("off here (the default): "), "{line}");
        assert!(
            line.ends_with("`mmrc incremental cache-first` gives fast edits and keeps the cache")
        );
        let mut b = Book::default();
        b.set(Some(&cwd), Mode::CacheFirst);
        b.save(&d.path().join(FILE)).unwrap();
        let stats = StatsSnapshot {
            cache_first_hits: 7,
            cache_first_misses: 3,
            ..StatsSnapshot::default()
        };
        let line = incremental_line(d.path(), &cwd, &Config::default(), Some(&stats));
        assert!(
            line.starts_with(&format!(
                "cache-first here (the choice for {}): ",
                cwd.display()
            )),
            "{line}"
        );
        assert!(
            line.ends_with("7 workspace units came from the cache and 3 compiled incrementally"),
            "{line}"
        );
    }

    /// Each doctor hint from a synthetic status and counters, exactly; none when nothing
    /// applies.
    #[test]
    fn hints_table() {
        let cfg = Config::default();
        let st = status();
        let quiet = StatsSnapshot {
            requests: 100,
            ..StatsSnapshot::default()
        };
        assert!(hints(&st, &quiet, &cfg).is_empty());

        let stats = StatsSnapshot {
            version_mismatch: 3,
            ..quiet.clone()
        };
        assert_eq!(
            hints(&st, &stats, &cfg),
            [
                "a mmrc of another build talked to this daemon (daemon 1.0.0-b1, protocol \
              1): check `which -a mmrc`"
            ]
        );

        // The top reason with its fix.
        let mut stats = quiet.clone();
        passthrough(&mut stats, "incremental", 30);
        passthrough(&mut stats, "stdout", 2);
        assert_eq!(
            hints(&st, &stats, &cfg),
            [format!(
                "incremental: 30 of 100 compiles passed through uncached: {INCREMENTAL}"
            )]
        );
        let mut stats = quiet.clone();
        passthrough(&mut stats, "unknown_flag", 4);
        let mut flagged = status();
        flagged.last_unknown_flag = Some("--new-flag".into());
        assert_eq!(
            hints(&flagged, &stats, &cfg),
            [
                "unknown_flag: 4 of 100 compiles passed through uncached: rustc passed a flag \
              mmrc does not know (--new-flag). Update mmrc"
            ]
        );
        assert_eq!(
            hints(&st, &stats, &cfg),
            [
                "unknown_flag: 4 of 100 compiles passed through uncached: rustc passed a flag \
              mmrc does not know (not seen since the daemon started). Update mmrc"
            ]
        );

        // Incremental over half the requests, even when it isn't the top reason.
        let mut stats = quiet.clone();
        stats.requests = 10;
        passthrough(&mut stats, "local_only", 7);
        passthrough(&mut stats, "incremental", 6);
        assert_eq!(
            hints(&st, &stats, &cfg),
            [
                "local_only: 7 of 10 compiles passed through uncached: these crates are in \
                 the config's `local_only`, which mmrc never caches. Take them out if that \
                 is not intended"
                    .to_string(),
                format!("incremental: 6 of 10 compiles passed through uncached: {INCREMENTAL}"),
            ]
        );
        // Not over half: only the top one.
        passthrough(&mut stats, "incremental", 5);
        assert_eq!(hints(&st, &stats, &cfg).len(), 1);

        // Plain copies, unless the config already gives the volume a store.
        let mut plain = status();
        plain.plain_copy_mounts = vec!["/Volumes/Work".into()];
        let d4 = "restores to /Volumes/Work are plain copies. For copy-on-write, set \
                  `per_volume_stores = true`, keep builds on the store's drive (`mmrc setup \
                  --build-dir`), or add to the config file:\n  [[store]]\n  mount = \
                  \"/Volumes/Work\"\n  root = \"/Volumes/Work/.mmrc-store\"";
        assert_eq!(hints(&plain, &quiet, &cfg), [d4]);
        // With what that cost this week.
        plain.storage.copied_week_bytes = 3 << 30;
        assert!(
            hints(&plain, &quiet, &cfg)[0].starts_with(
                "restores to /Volumes/Work are plain copies (3.0 GiB copied this week)."
            ),
            "{:?}",
            hints(&plain, &quiet, &cfg)
        );
        plain.storage.copied_week_bytes = 0;
        let per_volume = Config {
            per_volume_stores: Some(true),
            ..Config::default()
        };
        assert!(hints(&plain, &quiet, &per_volume).is_empty());

        // Units bound to their own directories.
        let stats = StatsSnapshot {
            bound_by_user_remap: 2,
            ..quiet.clone()
        };
        assert_eq!(
            hints(&st, &stats, &cfg),
            [
                "2 compiles were keyed to their own checkout or target dir and are shared with \
              no other, for a --remap-path-prefix of yours over a dir mmrc remaps: drop \
              such remaps to share them"
            ]
        );

        // A target dir several checkouts build in.
        let mut shared = status();
        shared.shared_targets = vec![("/t".into(), vec!["/w/a".into(), "/w/b".into()])];
        assert_eq!(
            hints(&shared, &quiet, &cfg),
            [
                "2 checkouts build in one target dir, /t: /w/a, /w/b. Each waits on the others' \
                 cargo lock and rebuilds what they built: give each its own target dir (unset \
                 CARGO_TARGET_DIR or build.target-dir for them), or build through `mmrc \
                 cargo`, which gives each checkout a pool of its own"
            ]
        );

        assert_eq!(
            service_hint(true, false).as_deref(),
            Some("a service is installed but its socket is missing: run `mmrc service install`")
        );
        assert_eq!(service_hint(true, true), None);
        assert_eq!(service_hint(false, false), None);
    }

    /// A daemon that took the connection and stays silent runs: doctor does not say another is
    /// asked for.
    #[test]
    fn a_silent_daemon_is_said_to_run() {
        let d = tempfile::tempdir().unwrap();
        let sock = d.path().join("d.sock");
        let e = io::Error::from(io::ErrorKind::TimedOut);
        let said = super::super::status::not_running(&sock, &e).to_string();
        assert!(said.contains("running but busy or stuck"), "{said}");
        let ((l, text), s) = daemon_check_status(&sock);
        assert!(s.is_none());
        assert_eq!(l, Level::Warn);
        assert!(text.contains("not reachable"), "nothing there: {text}");
        crate::cli::fake::daemon(
            &sock,
            Some(crate::protocol::ServerMsg::Control(
                crate::protocol::ControlReply::Pong,
            )),
        );
        let ((l, text), s) = daemon_check_status(&sock);
        assert!(s.is_none());
        assert_eq!(l, Level::Warn);
        assert!(!text.contains("asks launchd"), "{text}");
    }

    /// A project cargo can't read is not called no project: cargo's reason shows.
    #[test]
    fn a_broken_manifest_is_not_no_project() {
        assert_eq!(
            metadata_error(
                "warning: x\nerror: failed to parse manifest at `/p/Cargo.toml`\n\nCaused by:\n  \
                 no targets specified\n"
            ),
            "cargo metadata: error: failed to parse manifest at `/p/Cargo.toml`, no targets \
             specified"
        );
        assert!(metadata_error("").contains("run it here"));
    }

    /// Doctor's per-peer report: link, session, toolchain (with origins), linking and the
    /// developer dir.
    #[test]
    fn peer_report_lines() {
        use crate::protocol::PeerStatus;
        use crate::toolchain::ToolchainOrigin;
        let up = PeerStatus {
            host: "build-box.local".into(),
            state: "connected".into(),
            build: Some("1.0.0".into()),
            toolchain: "ready".into(),
            toolchains: vec!["1.100.1 (rustup 1.100.1-aarch64-apple-darwin)".into()],
            linking: "local: Apple clang 17 vs Apple clang 16".into(),
            connection: "up (10.0.0.2:47811)".into(),
            session: "welcome: mmrc 1.0.0 (peer protocol 1), 8 cores, 3 serve slots".into(),
            developer_dir: Some("/Library/Developer/CommandLineTools".into()),
            crossing: "every compile (the same host)".into(),
            ..PeerStatus::default()
        };
        let rustup = ToolchainOrigin::Rustup {
            toolchain: "1.100.1-aarch64-apple-darwin".into(),
        };
        let lines: Vec<String> = peer_report(&up, Some(&rustup))
            .into_iter()
            .map(|(l, w, d)| line_text(l, &w, d))
            .collect();
        assert_eq!(
            lines,
            [
                "ok    peer build-box.local: link: up (10.0.0.2:47811)",
                "ok    peer build-box.local: welcome: mmrc 1.0.0 (peer protocol 1), 8 cores, 3 \
                 serve slots",
                "ok    peer build-box.local: toolchain: ready",
                "      peer build-box.local: toolchains: local rustup \
                 1.100.1-aarch64-apple-darwin, peer 1.100.1 (rustup \
                 1.100.1-aarch64-apple-darwin)",
                "warn  peer build-box.local: linking: stays local: Apple clang 17 vs Apple clang 16",
                "ok    peer build-box.local: takes every compile (the same host)",
                "      peer build-box.local: developer dir: /Library/Developer/CommandLineTools",
            ]
        );
        let down = PeerStatus {
            host: "laptop".into(),
            toolchain: "synced, but laptop still lacks toolchain 0123456789ab".into(),
            connection: "down: laptop does not answer".into(),
            session: "refused: the peer does not serve peers (serve_peers = false)".into(),
            ..PeerStatus::default()
        };
        let brew = ToolchainOrigin::Homebrew {
            formula: "rust".into(),
            version: "1.100.1".into(),
        };
        let lines: Vec<String> = peer_report(&down, Some(&brew))
            .into_iter()
            .map(|(l, w, d)| line_text(l, &w, d))
            .collect();
        assert_eq!(
            lines,
            [
                "warn  peer laptop: link: down: laptop does not answer",
                "warn  peer laptop: refused: the peer does not serve peers (serve_peers = false)",
                "warn  peer laptop: toolchain: synced, but laptop still lacks toolchain \
                 0123456789ab",
                "      peer laptop: toolchains: local homebrew rust 1.100.1, peer unknown until \
                 connected",
                "      peer laptop: linking: unknown until connected",
                "      peer laptop: developer dir: unknown until connected",
            ]
        );
        let hostile = PeerStatus {
            host: "laptop".into(),
            session: "refused: x\u{1b}]52;c;aGk=\u{7}".into(),
            developer_dir: Some("/d\u{1b}[1A\u{1b}[2K".into()),
            toolchains: vec!["1.0\u{9b}2J".into()],
            ..PeerStatus::default()
        };
        // A peer that has no developer dir (Linux, Windows) is not said to link nothing.
        let linux = PeerStatus {
            linking: "same".into(),
            developer_dir: None,
            ..up.clone()
        };
        let lines = peer_report(&linux, None);
        assert!(lines.iter().any(|(_, _, d)| d == "linking: same"));
        assert!(
            !lines.iter().any(|(_, _, d)| d.contains("developer dir")),
            "a line about a developer dir"
        );
        for (l, w, d) in peer_report(&hostile, None) {
            let t = line_text(l, &w, d);
            assert!(!t.contains(['\u{1b}', '\u{7}', '\u{9b}']), "{t:?}");
        }
    }

    /// Doctor's direct-link lines: an interface down, one without an address, one at MTU 1500,
    /// one with no cable (left out on macOS), and the missing Linux driver.
    #[test]
    fn direct_report_lines() {
        use crate::net::direct::Health;
        let h = |name: &str, up, linked, addrs: &[&str], mtu| Health {
            name: name.into(),
            up,
            linked,
            addrs: addrs.iter().map(|a| a.parse().unwrap()).collect(),
            mtu: Some(mtu),
        };
        let ifs = [
            h("bridge0", true, true, &["fe80::1", "169.254.3.4"], 1500),
            h("bridge1", true, true, &["fe80::2"], 9000),
            h("bridge2", true, true, &[], 1500),
            h("bridge3", false, true, &[], 1500),
            h("bridge4", true, false, &[], 1500),
        ];
        let text = |lines: Vec<(Level, String, String)>| -> Vec<String> {
            lines
                .into_iter()
                .map(|(l, w, d)| line_text(l, &w, d))
                .collect()
        };
        assert_eq!(
            text(direct_report(&ifs, false, true)),
            [
                "ok    direct link bridge0: up, fe80::1, 169.254.3.4",
                "      direct link bridge0: MTU 1500: jumbo frames (MTU 9000) on both machines \
                 raise throughput. mmrc does not change it. Run `sudo ifconfig bridge0 mtu 9000` \
                 on each",
                "ok    direct link bridge1: up, fe80::2",
                "warn  direct link bridge2: cable in but no address: turn on the Thunderbolt \
                 Bridge service in System Settings > Network",
                "warn  direct link bridge3: cable in but the interface is down: run `sudo \
                 ifconfig bridge3 up`",
            ]
        );
        let linux = [h("thunderbolt0", false, true, &[], 1500)];
        assert_eq!(
            text(direct_report(&linux, true, false)),
            [
                "warn  direct link: Thunderbolt/USB4 is here but its network driver is not \
                 loaded, so a cable to another machine carries no network: run `sudo modprobe \
                 thunderbolt_net`",
                "warn  direct link thunderbolt0: cable in but the interface is down: run `sudo ip \
                 link set thunderbolt0 up`",
            ]
        );
        assert!(direct_report(&[], false, true).is_empty());
    }

    #[test]
    fn clone_probe_runs() {
        let d = tempfile::tempdir().unwrap();
        // APFS / btrfs / XFS say true, others false; it must not error either way.
        assert!(clone_supported(d.path()).unwrap().is_some());
        assert_eq!(std::fs::read_dir(d.path()).unwrap().count(), 0);
    }

    /// A store root that is not there (a storage drive unplugged) is not probed, and not made.
    #[test]
    fn clone_probe_makes_no_missing_dir() {
        let d = tempfile::tempdir().unwrap();
        let store = d.path().join("big/mmrc/store");
        assert_eq!(clone_supported(&store).unwrap(), None);
        assert!(!d.path().join("big").exists());
    }

    #[test]
    fn storage_check_fails_while_the_drive_hangs() {
        let st = crate::protocol::StorageStatus {
            tidy: true,
            drive_hung_secs: Some(14),
            ..Default::default()
        };
        let (level, text) = storage_check(&st);
        assert!(matches!(level, Level::Fail));
        let start = "its drive has not answered for 14 s: compiles run uncached";
        assert!(text.starts_with(start), "{text}");
    }

    /// Doctor warns with tidying off, and when two passes in a row left a volume short.
    #[test]
    fn storage_check_warns_when_tidying_cannot_keep_up() {
        let mut st = crate::protocol::StorageStatus {
            tidy: true,
            ..Default::default()
        };
        assert!(matches!(storage_check(&st), (Level::Ok, _)));
        st.short_passes = 1;
        assert!(matches!(storage_check(&st), (Level::Ok, _)));
        st.short_passes = 2;
        let (level, text) = storage_check(&st);
        assert!(matches!(level, Level::Warn), "{text}");
        assert!(text.contains("cannot keep up"), "{text}");
        st.short_passes = 0;
        // A drive so full that compiles are held back comes first.
        st.drive_low = Some("a drive builds write to has 9 GB free".into());
        let (level, text) = storage_check(&st);
        assert!(matches!(level, Level::Warn), "{text}");
        assert!(text.contains("9 GB free. mmrc frees what it can"), "{text}");
        st.drive_low = None;
        // The storage folder: within its budget once the store is down to its cap, else a
        // warning.
        let gib = 1u64 << 30;
        let mut u = crate::protocol::FolderUsage {
            budget: 100 * gib,
            store: 60 * gib,
            store_cap: Some(20 * gib),
            pools: 30 * gib,
            build: 40 * gib,
            ..Default::default()
        };
        st.usage = Some(u);
        assert!(matches!(storage_check(&st), (Level::Ok, _)));
        u.auto = true;
        u.share = 70;
        u.drive = 140 * gib;
        st.usage = Some(u);
        let (level, text) = storage_check(&st);
        assert!(matches!(level, Level::Ok), "{text}");
        assert!(
            text.ends_with(", folder budget 100 GiB (70% of drive)"),
            "{text}"
        );
        u.build = 60 * gib;
        st.usage = Some(u);
        let (level, text) = storage_check(&st);
        assert!(matches!(level, Level::Warn), "{text}");
        assert!(text.contains("over its budget"), "{text}");
        assert!(text.contains("(70% of drive)"), "{text}");
        assert!(text.ends_with(", or raise storage_share"), "{text}");
        u.drive = 1000 * gib;
        st.usage = Some(u);
        let (_, text) = storage_check(&st);
        assert!(text.contains("(70% of drive, 15% kept free)"), "{text}");
        assert!(!text.contains("storage_share"), "{text}");
        st.usage = None;
        st.tidy = false;
        let (level, text) = storage_check(&st);
        assert!(matches!(level, Level::Warn), "{text}");
        assert!(text.contains("tidy = false"), "{text}");
    }
}
