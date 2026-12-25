//! Configuration and filesystem locations.

use serde::{Deserialize, Serialize};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The state dir a [`Config`] was loaded for: its default pool root is
/// `<that dir>/pools`, not the process's own [`paths`] (an in-process test daemon reloading a
/// config without `pool_root` never reaches the developer's pools). Equal to any other: two
/// configs compare by their keys.
#[derive(Debug, Clone, Default)]
pub struct LoadedFor(Option<PathBuf>);

impl PartialEq for LoadedFor {
    fn eq(&self, _: &LoadedFor) -> bool {
        true
    }
}

impl Eq for LoadedFor {}

/// The user's config file. Every key is optional; a key it does not know is an error.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// Cores mmrc schedules on: compile slots and the jobserver's tokens (default: the
    /// available parallelism).
    pub cores: Option<usize>,
    /// The store's budget in GiB (unset: sized from its volume, see [`auto_cache_bytes`]).
    pub cache_size_gb: Option<u64>,
    pub local_only: Vec<String>,
    pub env_extra: Vec<String>,
    /// The one folder (or drive) for all of mmrc's storage on this machine: the store,
    /// the target-dir pools and peers' scratch dirs go in a folder of mmrc's own in it
    /// (`<storage>/mmrc`, which `mmrc setup --storage` makes and marks), and an
    /// opted-in build dir (`mmrc setup --build-dir`). Absolute, or `~/`. Unset: the state
    /// dir. A folder that is missing (a drive unplugged) is never created: compiles run uncached
    /// until it is back.
    /// `pool_root` and `[[store]]` still win for what they name. Read at daemon start: restart
    /// the daemon to apply a change (`mmrc setup --storage` moves the data and restarts).
    #[serde(deserialize_with = "absolute_dir")]
    pub storage: Option<PathBuf>,
    /// The most of its drive the storage folder takes, in percent (default 50; 5 to 95): its
    /// store, pools and build dirs together stay within this share, and always leave 15% of
    /// the drive free ([`crate::daemon::budget::auto_budget`]). Followed on reload.
    #[serde(deserialize_with = "storage_share")]
    pub storage_share: Option<u64>,
    /// Root of the target-dir pools (default `<storage>/pools`, else `<dir>/pools`): absolute,
    /// or a leading `~/` for the home dir ([`abs_path`]).
    #[serde(deserialize_with = "abs_path_opt")]
    pub pool_root: Option<PathBuf>,
    /// The state dir this config was loaded for ([`Config::load`]), where its defaults that
    /// live in the state dir go. Not a key: never read, written or compared.
    /// (Public only so `Config { .., ..Config::default() }` works outside the crate.)
    #[serde(skip)]
    pub loaded_for: LoadedFor,
    /// Slots per checkout (default 8).
    pub pool_size: Option<usize>,
    /// Most bytes all pools may take, in GiB (unset: sized from the pool root's volume, see
    /// [`auto_pool_bytes`]).
    pub pool_max_gb: Option<u64>,
    /// Days a pool slot may go unused before it is reclaimed (default 7; at least 1).
    #[serde(deserialize_with = "at_least_one_day")]
    pub pool_idle_days: Option<u64>,
    /// A store per volume for target dirs on other devices (default: off, one store).
    pub per_volume_stores: Option<bool>,
    /// Encrypt the store on disk with a key in this machine's secret store (default: off).
    /// Switching converts the store in the background.
    pub encrypt_cache: Option<bool>,
    /// Store the runs of registry and git packages' build scripts and restore them instead of
    /// running them again (default: on).
    pub cache_build_scripts: Option<bool>,
    /// Minutes between jobserver epochs (default 10): each epoch is a fresh FIFO with the full
    /// token count, so tokens lost to killed rustcs come back (at most a week:
    /// [`MAX_EPOCH_MINUTES`]). Read at daemon start: restart the daemon to apply a change.
    #[serde(deserialize_with = "epoch_minutes")]
    pub jobserver_epoch_minutes: Option<u64>,
    /// Most files the daemon's hash memo remembers (default 1,000,000). Read at daemon start:
    /// restart the daemon to apply a change.
    pub hash_cache_entries: Option<usize>,
    /// Free-space floor for a store's volume (default 10 GiB): below it the store is evicted
    /// down and new compiles are not stored.
    pub min_free_bytes: Option<u64>,
    /// Accept jobs from peers (default: on).
    pub serve_peers: Option<bool>,
    /// Most remote jobs this machine runs for peers at once (default: available parallelism
    /// minus two, at least one).
    pub serve_slots: Option<u32>,
    /// The developer dir (`DEVELOPER_DIR`) this machine links with as a peer (default: the
    /// selected Xcode or Command Line Tools): absolute, or a leading `~/` for the home dir.
    #[serde(deserialize_with = "abs_path_opt")]
    pub developer_dir: Option<PathBuf>,
    /// `[[store]]`: the store for target dirs on the volume mounted at `mount` lives at `root`.
    pub store: Vec<StoreOverride>,
    /// The TCP port the farm's connections arrive on (default 47811; if it is taken, a free
    /// port). Read at daemon start: restart the daemon to apply a change.
    pub farm_port: Option<u16>,
    /// Install the exact rustup toolchain a member's compiles need when it asks (default:
    /// on). Never a Homebrew toolchain, never a default changed.
    pub accept_toolchain_installs: Option<bool>,
    /// Install the tools mmrc works better with (`mmrc install` lists them) without asking: one
    /// a command needs before it runs, the rest in the background. Never what needs root
    /// (default: off; `mmrc setup` offers it).
    pub auto_install: Option<bool>,
    /// Tools this machine goes without, by `mmrc install`'s names: never offered nor installed
    /// unless named.
    pub skip_tools: Vec<String>,
    /// Run members' cargo commands for this machine's platform here (default: on).
    pub accept_commands: Option<bool>,
    /// Extra environment variable names sent to a peer, beyond the built-in allowlist. Not in
    /// the key (`env_extra` keys a variable).
    pub remote_env_allow: Vec<String>,
    /// Largest ship set, in MiB, of a unit that may run remotely, and of the inputs a peer's
    /// unit may ship here (default 2048).
    pub remote_max_ship_mb: Option<u64>,
    /// The daemon's log level, as a `tracing` filter (default `info`; `MMRC_LOG` wins).
    /// Followed on reload.
    pub log: Option<String>,
    /// Swap-outs, in pages per second over the last 10 s, above which admission treats memory
    /// as under pressure (default 256). On Linux in pages of 16 KiB, and the lower of the rates
    /// at which they go out and come back: idle memory going out is no pressure.
    pub swapout_warn_pages_per_s: Option<u64>,
    /// MiB of memory no compile is admitted into (default: 12.5% of the RAM, or of the
    /// cgroup's limit, at most 4096). Followed on reload.
    pub memory_reserve_mb: Option<u64>,
    /// Reclaim idle target dirs the daemon built when their disk runs low (default: on).
    pub janitor: Option<bool>,
    /// Tidy on the daily pass, without disk pressure: target dirs of removed worktrees and long
    /// idle ones, superseded units, toolchains mmrc installed, capped logs (default: on). Off,
    /// only the pressure behaviour remains.
    pub tidy: Option<bool>,
    /// Days a superseded unit is kept unused before the tidy pass prunes it (default 7; at
    /// least 1).
    #[serde(deserialize_with = "at_least_one_day")]
    pub tidy_unit_days: Option<u64>,
    /// Idle days after which a target dir whose worktree is gone is reclaimed (default 1; at
    /// least 1).
    #[serde(deserialize_with = "at_least_one_day")]
    pub gone_idle_days: Option<u64>,
    /// Idle days after which any target dir is reclaimed (default 30; at least 1).
    #[serde(deserialize_with = "at_least_one_day")]
    pub stale_idle_days: Option<u64>,
    /// `[cargo]`: what plain `cargo` (the shim) does.
    pub cargo: CargoConfig,
    /// What blocked builds say on stderr (default `auto`): `off` prints
    /// nothing (`MMRC_NOTICES=0` does the same per process).
    pub notices: Option<Notices>,
    /// Labels `mmrc top` groups and filters machines by (`["ci", "desk"]`).
    pub labels: Option<Vec<String>>,
    /// Let machines with a session to this one act on it from `mmrc top` / `mmrc
    /// farm` (default: on). `false`: view-only from elsewhere (a shared team build box).
    pub remote_admin: Option<bool>,
    /// How many compiles this machine runs itself at once for units a chosen peer could take:
    /// `"all"` (default), a count, or 0 (`MMRC_LOCAL_COMPILES` sets it per build).
    pub local_compiles: Option<crate::placement::LocalCompiles>,
    /// The peers this machine's compiles may go to: member names as `mmrc top` shows them,
    /// or labels (default, or an empty list: every peer; `MMRC_SEND_TO` sets it per
    /// build).
    pub send_to: Option<Vec<String>>,
    /// Whether this machine's links to peers count as metered, their bytes costing money:
    /// `"auto"` (default) asks the OS per connection, `"yes"` or `"no"` decide
    /// (`MMRC_METERED` wins).
    pub metered: Option<Metered>,
    /// Milliseconds of placement time each MB shipped over a metered link costs (default
    /// 500; 0: none).
    pub metered_cost_ms: Option<u64>,
    /// How workspace crates build when no other choice applies ([`crate::incremental`]):
    /// `"off"` (default) or `"cache-first"`.
    pub incremental: Option<crate::incremental::Mode>,
    /// In the `cache-first` mode, a workspace unit the daemon sees for the first time and the
    /// cache misses compiles without incremental and is stored; its later misses compile
    /// incrementally ([`crate::daemon::cold`]). Off by default.
    pub incremental_populate: Option<bool>,
}

/// `metered = "auto" | "yes" | "no"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Metered {
    Auto,
    Yes,
    No,
}

/// `notices = "auto" | "off"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Notices {
    /// Notices while a build is blocked (the first after 5 s, then every 30 s at most).
    Auto,
    Off,
}

/// Most minutes `jobserver_epoch_minutes` may say: a week (a longer epoch only keeps tokens lost
/// to killed rustcs away longer).
pub const MAX_EPOCH_MINUTES: u64 = 7 * 24 * 60;

/// `jobserver_epoch_minutes`: at most [`MAX_EPOCH_MINUTES`].
fn epoch_minutes<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<u64>, D::Error> {
    let minutes = u64::deserialize(d)?;
    if minutes > MAX_EPOCH_MINUTES {
        return Err(serde::de::Error::custom(format!(
            "{minutes} minutes: must be at most {MAX_EPOCH_MINUTES} (a week)"
        )));
    }
    Ok(Some(minutes))
}

/// A path key (`pool_root`, `developer_dir`, `[[store]] mount`/`root`):
/// absolute, or starting with `~/` (expanded to the home dir when the file loads,
/// [`Config::load`]). A relative path is an error: each process would resolve it against its
/// own cwd (the daemon's is `/`), so the CLI and the daemon would use different paths.
fn abs_path<'de, D: serde::Deserializer<'de>>(d: D) -> Result<PathBuf, D::Error> {
    let p = PathBuf::deserialize(d)?;
    let home_relative = p.starts_with("~") && p.components().count() > 1;
    if !(p.is_absolute() || home_relative) {
        return Err(serde::de::Error::custom(format!(
            "`{}`: must be absolute or start with `~/`",
            p.display()
        )));
    }
    Ok(p)
}

/// [`abs_path`] for an optional key.
fn abs_path_opt<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<PathBuf>, D::Error> {
    abs_path(d).map(Some)
}

/// `storage_share`: a percentage from [`crate::daemon::budget::SHARE_MIN_PERCENT`] to
/// [`crate::daemon::budget::SHARE_MAX_PERCENT`].
fn storage_share<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<u64>, D::Error> {
    use crate::daemon::budget::{SHARE_MAX_PERCENT, SHARE_MIN_PERCENT};
    let pct = u64::deserialize(d)?;
    if !(SHARE_MIN_PERCENT..=SHARE_MAX_PERCENT).contains(&pct) {
        return Err(serde::de::Error::custom(format!(
            "{pct}%: must be from {SHARE_MIN_PERCENT} to {SHARE_MAX_PERCENT}"
        )));
    }
    Ok(Some(pct))
}

/// A number of days of at least 1: a smaller one would tidy away what is in daily use.
fn at_least_one_day<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<u64>, D::Error> {
    let days = u64::deserialize(d)?;
    if days < 1 {
        return Err(serde::de::Error::custom(format!(
            "{days} days: must be at least 1"
        )));
    }
    Ok(Some(days))
}

/// An absolute path, or one starting `~/`: a daemon runs in `/`, so a relative one would
/// name a different folder for it than for the user.
fn absolute_dir<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<PathBuf>, D::Error> {
    let p = PathBuf::deserialize(d)?;
    if !p.is_absolute() && !p.starts_with("~") {
        return Err(serde::de::Error::custom(format!(
            "{}: must be absolute (or start with ~/)",
            p.display()
        )));
    }
    Ok(Some(p))
}

/// `[cargo]`: the `cargo` shim.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CargoConfig {
    /// Plain `cargo` builds in the target-dir pool, with the `CARGO_HOME` overlay, as
    /// `mmrc cargo` does (default: off; plain `cargo` keeps cargo's own target dir).
    pub pool: Option<bool>,
    /// Plain `cargo check`, `clippy`, `test`, `bench`, `run` and `nextest run` build in a free
    /// pool slot, also where a target dir is configured, while another cargo holds the
    /// checkout's build or target dir, instead of waiting for it (default: on).
    pub when_busy: Option<bool>,
}

/// A `[[store]]` entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StoreOverride {
    #[serde(deserialize_with = "abs_path")]
    pub mount: PathBuf,
    #[serde(deserialize_with = "abs_path")]
    pub root: PathBuf,
}

/// The last config file that loaded, kept in the state dir: the daemon falls back to it when
/// the file is broken.
pub const LAST_GOOD: &str = "config.last-good.toml";

/// A config file that could not be used.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfigError {
    pub path: PathBuf,
    /// `<line>:<col>: <what>` for a file that doesn't parse; `cannot read: <why>` otherwise.
    pub message: String,
}

impl std::fmt::Display for ConfigError {
    /// `<path>:<line>:<col>: <what>`, or `<path>: cannot read: <why>`.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let sep = if has_position(&self.message) {
            ":"
        } else {
            ": "
        };
        write!(f, "{}{sep}{}", self.path.display(), self.message)
    }
}

/// Whether `message` starts with the `<line>:<col>: ` that [`parse`] puts first: any
/// other message, one starting with a digit included, is set apart from the path by `: `.
fn has_position(message: &str) -> bool {
    fn digits(s: &str) -> Option<&str> {
        let n = s.bytes().take_while(u8::is_ascii_digit).count();
        (n > 0).then(|| &s[n..])
    }
    digits(message)
        .and_then(|r| r.strip_prefix(':'))
        .and_then(digits)
        .is_some_and(|r| r.starts_with(": "))
}

impl std::error::Error for ConfigError {}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Paths {
    pub dir: PathBuf,
    pub socket: PathBuf,
    pub config_file: PathBuf,
}

/// Reads one environment variable.
type Getenv<'a> = &'a dyn Fn(&str) -> Option<OsString>;

/// This user's home: `HOME` if set and not empty, else the password database's (as
/// [`crate::fsutil::home_dir`]), else `/`: never a shared dir like `/tmp`, where
/// a state dir could be another user's.
fn home_with(getenv: Getenv) -> PathBuf {
    nonempty_with(getenv, "HOME")
        .or_else(crate::fsutil::passwd_home)
        .unwrap_or_else(|| PathBuf::from("/"))
}

fn nonempty_with(getenv: Getenv, name: &str) -> Option<PathBuf> {
    getenv(name).filter(|v| !v.is_empty()).map(PathBuf::from)
}

/// The base dir `name` sets. A relative one is ignored, as the XDG specification says: it would
/// name another dir from each current dir.
fn xdg_with(getenv: Getenv, name: &str) -> Option<PathBuf> {
    nonempty_with(getenv, name).filter(|p| p.is_absolute())
}

/// `p` with a leading `~/` replaced by `home`, and a bare `~` as `home`; any other path as is.
pub fn expand_home(p: &Path, home: &Path) -> PathBuf {
    match p.strip_prefix("~") {
        Ok(rest) if rest.as_os_str().is_empty() => home.to_path_buf(),
        Ok(rest) => home.join(rest),
        Err(_) => p.to_path_buf(),
    }
}

pub fn paths() -> Paths {
    paths_with(&|k| std::env::var_os(k))
}

/// [`paths`] with the environment read through `getenv`.
pub fn paths_with(getenv: &dyn Fn(&str) -> Option<OsString>) -> Paths {
    let home = home_with(getenv);
    let dir = nonempty_with(getenv, "MMRC_DIR").unwrap_or_else(|| {
        if cfg!(windows) {
            nonempty_with(getenv, "LOCALAPPDATA")
                .unwrap_or_else(|| home.join("AppData").join("Local"))
                .join("mmrc")
        } else if cfg!(target_os = "macos") {
            home.join("Library/Caches/mmrc")
        } else {
            xdg_with(getenv, "XDG_CACHE_HOME")
                .unwrap_or_else(|| home.join(".cache"))
                .join("mmrc")
        }
    });
    let socket = nonempty_with(getenv, "MMRC_SOCKET").unwrap_or_else(|| dir.join("daemon.sock"));
    Paths {
        dir,
        socket,
        config_file: config_path(getenv),
    }
}

/// The config file: `MMRC_CONFIG`, else `$XDG_CONFIG_HOME/mmrc/config.toml` on Linux,
/// `%APPDATA%\mmrc\config.toml` on Windows, else `~/.config/mmrc/config.toml`.
pub fn config_path(getenv: &dyn Fn(&str) -> Option<OsString>) -> PathBuf {
    if let Some(p) = nonempty_with(getenv, "MMRC_CONFIG") {
        return p;
    }
    if cfg!(windows) {
        return nonempty_with(getenv, "APPDATA")
            .unwrap_or_else(|| home_with(getenv).join("AppData").join("Roaming"))
            .join("mmrc")
            .join("config.toml");
    }
    let xdg = if cfg!(target_os = "linux") {
        xdg_with(getenv, "XDG_CONFIG_HOME")
    } else {
        None
    };
    xdg.unwrap_or_else(|| home_with(getenv).join(".config"))
        .join("mmrc/config.toml")
}

/// `<state dir>/<STATE_MARKER>`: written when mmrc creates the state dir, so
/// `mmrc uninstall --purge` deletes only a `MMRC_DIR` that mmrc made.
pub const STATE_MARKER: &str = ".mmrc-state";

/// Create the state dir (and missing parents) private to the user, mode 0700,
/// marked [`STATE_MARKER`]. An existing dir keeps its mode and gets no marker, but must be
/// this user's and not writable by others ([`check_own_dir`]): its socket, store and slots are
/// trusted.
pub fn create_state_dir(dir: &Path) -> std::io::Result<()> {
    if dir.is_dir() {
        return check_own_dir(dir);
    }
    make_state_dir(dir)
}

/// [`create_state_dir`] for a `dir` that was not there: its parents recursively, then `dir`
/// itself alone, so a dir that appeared meanwhile (made by another user, say, in a shared
/// parent) is found and checked like any existing one ([`check_own_dir`]), never taken as
/// made here.
fn make_state_dir(dir: &Path) -> std::io::Result<()> {
    use crate::sys::fs::DirBuilderExt;
    if let Some(parent) = dir.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)?;
    }
    match std::fs::DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && dir.is_dir() => {
            return check_own_dir(dir);
        }
        Err(e) => return Err(e),
    }
    #[cfg(windows)]
    crate::sys::fs::make_private(dir)?;
    crate::fsutil::write_dir_marker(
        dir,
        STATE_MARKER,
        "mmrc created this dir: mmrc uninstall --purge may delete it",
    )
}

/// `PermissionDenied` unless existing dir `dir` (followed if a symlink) belongs to this user
/// ([`crate::sys::fs::is_mine`]) and no other user can write to it
/// ([`crate::sys::fs::others_can_write`]: on Unix not world-writable, and group-writable only
/// for a group private to this user; on Windows no other account in its access list).
fn check_own_dir(dir: &Path) -> std::io::Result<()> {
    let real = dir.canonicalize()?;
    let why = if !crate::sys::fs::is_mine(&real) {
        format!(
            "it belongs to {}, not this user ({})",
            crate::sys::fs::owner_text(&real),
            crate::sys::user_text()
        )
    } else if let Some(who) = crate::sys::fs::others_can_write(&real)? {
        who
    } else {
        return Ok(());
    };
    Err(std::io::Error::new(
        std::io::ErrorKind::PermissionDenied,
        format!("state dir {}: {why}", dir.display()),
    ))
}

/// `bytes` in whole GiB for `mmrc config` ([`Config::effective`]): to the nearest, and at
/// least 1 for a non-zero budget, so a small one is never shown (and, saved, kept) as 0.
fn gib_shown(bytes: u64) -> u64 {
    if bytes == 0 {
        return 0;
    }
    (bytes / GIB + u64::from(bytes % GIB >= GIB / 2)).max(1)
}

/// The text of the config file at `path` (empty if there is none), or why it can't be read.
fn read_text(path: &Path) -> Result<String, ConfigError> {
    match std::fs::read_to_string(path) {
        Ok(t) => Ok(t),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(ConfigError {
            path: path.to_path_buf(),
            message: format!("cannot read: {e}"),
        }),
    }
}

/// `text` (the file at `path`) parsed strictly; the error carries TOML's line and column.
fn parse(path: &Path, text: &str) -> Result<Config, ConfigError> {
    toml::from_str(text).map_err(|e| {
        let what = e.message().trim_end();
        let message = match e.span() {
            Some(span) => {
                let before = &text[..span.start.min(text.len())];
                let line = before.matches('\n').count() + 1;
                let col = before.rsplit('\n').next().map_or(0, |l| l.chars().count()) + 1;
                format!("{line}:{col}: {what}")
            }
            None => what.to_string(),
        };
        ConfigError {
            path: path.to_path_buf(),
            message,
        }
    })
}

/// Keep `text` as `<dir>/config.last-good.toml`, mode 0600 (written aside, renamed into place).
/// Best effort; a failure is logged, since a later broken file then falls back to an
/// older last good config, or the defaults.
fn save_last_good(dir: &Path, text: &str) {
    use crate::sys::fs::OpenOptionsExt;
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    if let Err(e) = create_state_dir(dir) {
        tracing::warn!(
            "config: cannot keep the last good config in {}: {e}",
            dir.display()
        );
        return;
    }
    let tmp = dir.join(format!(
        ".{LAST_GOOD}.{}.{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let written = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .and_then(|mut f| f.write_all(text.as_bytes()))
        .and_then(|()| std::fs::rename(&tmp, dir.join(LAST_GOOD)));
    if let Err(e) = written {
        tracing::warn!(
            "config: cannot keep the last good config as {}: {e}",
            dir.join(LAST_GOOD).display()
        );
        let _ = std::fs::remove_file(&tmp);
    }
}

impl Config {
    /// The user config (`paths.config_file`): the defaults if there is none. An error for a
    /// file that can't be read or doesn't parse, or has a key it does not know. Reads
    /// only (the CLI's load); the daemon's is [`Config::load_and_keep`].
    pub fn load(paths: &Paths) -> Result<Config, ConfigError> {
        Self::load_text(paths).map(|(cfg, _)| cfg)
    }

    /// [`Config::load`], keeping a successful load as `<dir>/config.last-good.toml`: the
    /// daemon's load, at start and on reload.
    pub fn load_and_keep(paths: &Paths) -> Result<Config, ConfigError> {
        let (cfg, text) = Self::load_text(paths)?;
        save_last_good(&paths.dir, &text);
        Ok(cfg)
    }

    /// [`Config::load`] and the text it parsed.
    fn load_text(paths: &Paths) -> Result<(Config, String), ConfigError> {
        let text = read_text(&paths.config_file)?;
        let cfg = parse(&paths.config_file, &text)?;
        Ok((cfg.for_state_dir(&paths.dir), text))
    }

    /// This config, as loaded for state dir `dir` ([`LoadedFor`]), with a leading `~/` in its
    /// path keys expanded to this user's home: every reader of a loaded config, the daemon's
    /// peer paths that read `developer_dir` itself included, sees the same absolute paths.
    pub(crate) fn for_state_dir(mut self, dir: &Path) -> Config {
        self.loaded_for = LoadedFor(Some(dir.to_path_buf()));
        self.expand_homes(&crate::fsutil::home_dir())
    }

    /// This config with a leading `~/` in each path key expanded to `home` ([`abs_path`]).
    fn expand_homes(mut self, home: &Path) -> Config {
        let expand = |p: &mut PathBuf| *p = expand_home(p, home);
        self.pool_root.iter_mut().for_each(expand);
        self.developer_dir.iter_mut().for_each(expand);
        for s in &mut self.store {
            expand(&mut s.mount);
            expand(&mut s.root);
        }
        self
    }

    /// [`Config::load`]; if that fails, the last good config (the defaults if there is none
    /// or it no longer parses) with the error.
    pub fn load_or_last_good(paths: &Paths) -> (Config, Option<ConfigError>) {
        Self::or_last_good(paths, Config::load(paths))
    }

    /// [`Config::load_or_last_good`] as the daemon starts: a successful load is kept
    /// ([`Config::load_and_keep`]).
    pub fn load_and_keep_or_last_good(paths: &Paths) -> (Config, Option<ConfigError>) {
        Self::or_last_good(paths, Config::load_and_keep(paths))
    }

    /// `loaded`, else the last good config with the error.
    fn or_last_good(
        paths: &Paths,
        loaded: Result<Config, ConfigError>,
    ) -> (Config, Option<ConfigError>) {
        match loaded {
            Ok(c) => (c, None),
            Err(e) => {
                let saved = paths.dir.join(LAST_GOOD);
                let last = std::fs::read_to_string(&saved)
                    .ok()
                    .and_then(|t| parse(&saved, &t).ok())
                    .unwrap_or_default();
                (last.for_state_dir(&paths.dir), Some(e))
            }
        }
    }

    /// Cores to schedule on: configured value (min 1), else the available parallelism.
    pub fn cores(&self) -> usize {
        match self.cores {
            Some(n) => n.max(1),
            None => std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(1),
        }
    }

    /// One store per volume (default false: target dirs on other devices use the default
    /// store).
    pub fn per_volume_stores(&self) -> bool {
        self.per_volume_stores.unwrap_or(false)
    }

    /// Whether the store is encrypted on disk (`encrypt_cache`, default off).
    pub fn encrypt_cache(&self) -> bool {
        self.encrypt_cache.unwrap_or(false)
    }

    /// Whether build-script runs are stored and restored (`cache_build_scripts`, default on).
    pub fn cache_build_scripts(&self) -> bool {
        self.cache_build_scripts.unwrap_or(true)
    }

    /// Most bytes all pools may take: `pool_max_gb`, else sized from the pool root's volume
    /// ([`auto_pool_bytes`]; 200 GiB if its size can't be read).
    pub fn pool_max_bytes(&self) -> u64 {
        self.pool_max_bytes_for(volume_of(&self.pool_root_dir()))
    }

    /// [`Config::pool_max_bytes`] for a pool root on a volume of `volume` bytes.
    pub fn pool_max_bytes_for(&self, volume: Option<u64>) -> u64 {
        match (self.pool_max_gb, volume) {
            (Some(gb), _) => gb.saturating_mul(GIB),
            (None, Some(v)) => auto_pool_bytes(v),
            (None, None) => POOL_MAX_GB * GIB,
        }
    }

    /// How long a pool slot may go unused (`pool_idle_days`, default 7).
    pub fn pool_idle(&self) -> Duration {
        Duration::from_secs(
            self.pool_idle_days
                .unwrap_or(POOL_IDLE_DAYS)
                .saturating_mul(24 * 3600),
        )
    }

    /// Extra environment variable names a peer may be sent.
    pub fn remote_env_allow(&self) -> &[String] {
        &self.remote_env_allow
    }

    /// The configured log level.
    pub fn log_level(&self) -> Option<&str> {
        self.log.as_deref()
    }

    /// The state dir this config was loaded for, if it was loaded for one.
    pub fn loaded_for_dir(&self) -> Option<&Path> {
        self.loaded_for.0.as_deref()
    }

    /// Pool root directory: `pool_root`, else `pools` in the storage folder, else in the state
    /// dir this config was loaded for (the process's own when it was not loaded for one).
    pub fn pool_root_dir(&self) -> PathBuf {
        self.pool_root
            .clone()
            .unwrap_or_else(|| self.storage_base().join("pools"))
    }

    /// The state dir this config was loaded for (the process's own when it was not loaded for
    /// one).
    fn state_dir(&self) -> PathBuf {
        self.loaded_for.0.clone().unwrap_or_else(|| paths().dir)
    }

    /// Where the store, pools and scratch go: the storage folder, else the state dir.
    fn storage_base(&self) -> PathBuf {
        self.storage_dir().unwrap_or_else(|| self.state_dir())
    }

    /// The storage folder mmrc keeps its things in: the folder of its own
    /// ([`crate::storage::STORAGE_SUBDIR`]) in the configured one ([`Config::storage_choice`]),
    /// never the configured folder's own children.
    pub fn storage_dir(&self) -> Option<PathBuf> {
        self.storage_dir_in(&crate::fsutil::home_dir())
    }

    /// [`Config::storage_dir`] with a leading `~/` expanded to `home`.
    pub fn storage_dir_in(&self, home: &Path) -> Option<PathBuf> {
        self.storage_choice_in(home)
            .map(|c| crate::storage::owned_in(&c))
    }

    /// The configured `storage` folder (the one the user chose), a leading `~/` expanded to
    /// this user's home.
    pub fn storage_choice(&self) -> Option<PathBuf> {
        self.storage_choice_in(&crate::fsutil::home_dir())
    }

    /// [`Config::storage_choice`] with a leading `~/` expanded to `home`.
    pub fn storage_choice_in(&self, home: &Path) -> Option<PathBuf> {
        self.storage.as_deref().map(|p| expand_home(p, home))
    }

    /// The default store's root: `<storage>/store`, else `<state dir>/store`.
    pub fn store_root(&self) -> PathBuf {
        self.storage_base().join("store")
    }

    /// Where peers' jobs get their scratch dirs: on the store's volume, so a job's view of its
    /// inputs is cloned from the store (`<storage>/scratch`, else `<state dir>/scratch`).
    pub fn scratch_root(&self) -> PathBuf {
        self.storage_base().join("scratch")
    }

    /// Where an opted-in global build dir puts each workspace's intermediates
    /// (`<storage>/build`): only with a storage folder.
    pub fn build_root(&self) -> Option<PathBuf> {
        self.storage_dir().map(|s| s.join("build"))
    }

    /// The storage folder, if one is configured and is not ready now
    /// ([`crate::storage::is_ready`]: a drive unplugged, an unmounted mount point, a folder
    /// removed, a move `mmrc setup` has not finished): nothing may create it, and compiles
    /// run uncached.
    pub fn storage_missing(&self) -> Option<PathBuf> {
        self.storage_dir().filter(|s| !crate::storage::is_ready(s))
    }

    /// Slots per checkout (min 1, default 8).
    pub fn pool_slots(&self) -> usize {
        self.pool_size.unwrap_or(8).max(1)
    }

    /// Accept jobs from peers (default true).
    pub fn serve_peers(&self) -> bool {
        self.serve_peers.unwrap_or(true)
    }

    /// The machine's labels (`labels`; none by default).
    pub fn labels(&self) -> &[String] {
        self.labels.as_deref().unwrap_or_default()
    }

    /// Whether other machines may act on this one (`remote_admin`, default on).
    pub fn remote_admin(&self) -> bool {
        self.remote_admin.unwrap_or(true)
    }

    /// The farm's TCP port (`farm_port`, default [`FARM_PORT`]).
    pub fn farm_port(&self) -> u16 {
        self.farm_port.unwrap_or(FARM_PORT)
    }

    /// Whether members' toolchain installs are accepted (default on).
    pub fn accept_toolchain_installs(&self) -> bool {
        self.accept_toolchain_installs.unwrap_or(true)
    }

    /// Whether members' cargo commands run here (default on; never with `serve_peers` off).
    pub fn accept_commands(&self) -> bool {
        self.accept_commands.unwrap_or(true) && self.serve_peers()
    }

    /// `local_compiles` (default `all`).
    pub fn local_compiles(&self) -> crate::placement::LocalCompiles {
        self.local_compiles.unwrap_or_default()
    }

    /// `send_to` (`None`: every peer).
    pub fn send_to(&self) -> Option<&[String]> {
        self.send_to.as_deref()
    }

    /// Most remote jobs served at once: configured value (min 1), else
    /// `max(1, available_parallelism - 2)`, leaving this machine's own work two cores; never
    /// more than [`Config::cores`], the tokens every compile here takes one of.
    pub fn serve_slots(&self) -> u32 {
        let cores = u32::try_from(self.cores()).unwrap_or(u32::MAX).max(1);
        let slots = match self.serve_slots {
            Some(n) => n.max(1),
            None => cores_minus_two(
                std::thread::available_parallelism()
                    .map(|n| n.get())
                    .unwrap_or(1),
            ),
        };
        slots.min(cores)
    }

    /// The configured developer dir, a leading `~/` expanded to this user's home.
    pub fn developer_dir(&self) -> Option<PathBuf> {
        self.developer_dir_in(&crate::fsutil::home_dir())
    }

    /// [`Config::developer_dir`] with a leading `~/` expanded to `home`.
    pub fn developer_dir_in(&self, home: &Path) -> Option<PathBuf> {
        self.developer_dir.as_deref().map(|p| expand_home(p, home))
    }

    /// `(mount point, store root)` pairs from `[[store]]`, in config order.
    pub fn store_overrides(&self) -> Vec<(PathBuf, PathBuf)> {
        self.store
            .iter()
            .map(|s| (s.mount.clone(), s.root.clone()))
            .collect()
    }

    /// Whether plain `cargo` (the shim) uses the target-dir pool (`[cargo] pool`, default off).
    pub fn cargo_pool(&self) -> bool {
        self.cargo.pool.unwrap_or(false)
    }

    /// Whether plain `cargo` (the shim) builds in a free pool slot while another cargo holds
    /// the checkout's build dir (`[cargo] when_busy`, default on).
    pub fn cargo_when_busy(&self) -> bool {
        self.cargo.when_busy.unwrap_or(true)
    }

    /// Reclaim idle target dirs under disk pressure (default true).
    pub fn janitor(&self) -> bool {
        self.janitor.unwrap_or(true)
    }

    /// Whether blocked builds get notices (`notices`, default `auto`).
    pub fn notices_on(&self) -> bool {
        self.notices != Some(Notices::Off)
    }

    /// Tidy without disk pressure (default true).
    pub fn tidy(&self) -> bool {
        self.tidy.unwrap_or(true)
    }

    /// `tidy_unit_days`, if set.
    pub fn tidy_unit_keep(&self) -> Option<Duration> {
        self.tidy_unit_days.map(days)
    }

    /// `gone_idle_days`, if set.
    pub fn gone_idle(&self) -> Option<Duration> {
        self.gone_idle_days.map(days)
    }

    /// `stale_idle_days`, if set.
    pub fn stale_idle(&self) -> Option<Duration> {
        self.stale_idle_days.map(days)
    }

    /// See [`Config::swapout_warn_pages_per_s`] (default 256).
    pub fn swapout_warn(&self) -> u64 {
        self.swapout_warn_pages_per_s
            .unwrap_or(SWAPOUT_WARN_PAGES_PER_S)
    }

    /// Largest ship set of a remote unit in bytes (default 2048 MiB).
    pub fn remote_max_ship_bytes(&self) -> u64 {
        self.remote_max_ship_mb
            .unwrap_or(REMOTE_MAX_SHIP_MB)
            .saturating_mul(1 << 20)
    }

    /// Time between jobserver epochs (default 10 minutes, at least one, at most
    /// [`MAX_EPOCH_MINUTES`]).
    pub fn jobserver_epoch(&self) -> Duration {
        let minutes = (self.jobserver_epoch_minutes.unwrap_or(10)).clamp(1, MAX_EPOCH_MINUTES);
        Duration::from_secs(minutes * 60)
    }

    /// [`Config::memory_reserve_mb`] in bytes; `None`: computed from the RAM
    /// ([`crate::daemon::memory::reserve`]).
    pub fn memory_reserve(&self) -> Option<u64> {
        self.memory_reserve_mb.map(|mb| mb.saturating_mul(1 << 20))
    }

    /// Bound on the daemon's hash memo (default [`crate::hashcache::DEFAULT_CAP`]).
    pub fn hash_cache_cap(&self) -> usize {
        self.hash_cache_entries
            .unwrap_or(crate::hashcache::DEFAULT_CAP)
    }

    /// Free-space floor for store volumes in bytes (default 10 GiB).
    pub fn min_free(&self) -> u64 {
        self.min_free_bytes.unwrap_or(10 << 30)
    }

    /// Store size cap in bytes when its volume's size is not known: `cache_size_gb`, else
    /// 50 GiB. Stores use [`Config::cache_cap_bytes_for`].
    pub fn cache_cap_bytes(&self) -> u64 {
        self.cache_cap_bytes_for(None)
    }

    /// The budget of a store on a volume of `volume` bytes: `cache_size_gb` if set, else sized
    /// from the volume ([`auto_cache_bytes`]; 50 GiB if its size is unknown).
    pub fn cache_cap_bytes_for(&self, volume: Option<u64>) -> u64 {
        match (self.cache_size_gb, volume) {
            (Some(gb), _) => gb.saturating_mul(GIB),
            (None, Some(v)) => auto_cache_bytes(v),
            (None, None) => CACHE_SIZE_GB * GIB,
        }
    }

    /// The storage folder's share of its drive in percent: `storage_share`, else
    /// [`crate::daemon::budget::SHARE_PERCENT`]; within the bounds the key takes.
    pub fn storage_share(&self) -> u64 {
        use crate::daemon::budget::{SHARE_MAX_PERCENT, SHARE_MIN_PERCENT, SHARE_PERCENT};
        (self.storage_share.unwrap_or(SHARE_PERCENT)).clamp(SHARE_MIN_PERCENT, SHARE_MAX_PERCENT)
    }

    /// Whether the store budget is sized from the disk (`cache_size_gb` unset).
    pub fn cache_size_auto(&self) -> bool {
        self.cache_size_gb.is_none()
    }

    /// Whether the pools' budget is sized from the disk (`pool_max_gb` unset).
    pub fn pool_max_auto(&self) -> bool {
        self.pool_max_gb.is_none()
    }

    /// The config in force with every default filled in (what `mmrc config` shows), the
    /// store's budget sized for a store at `store_root` and the pools' for their root.
    /// A budget sized from the disk is shown in whole GiB, to the nearest and at least 1
    /// ([`gib_shown`]): saved as a file, it is that fixed budget, close to the one in force;
    /// leaving the key unset keeps it sized from the disk.
    /// `developer_dir` and `log` stay unset when not configured (the selected developer dir;
    /// `info`).
    pub fn effective(&self, store_root: &Path) -> Config {
        Config {
            cores: Some(self.cores()),
            cache_size_gb: Some(gib_shown(self.cache_cap_bytes_for(volume_of(store_root)))),
            storage: self.storage_choice(),
            storage_share: Some(self.storage_share()),
            pool_root: Some(self.pool_root_dir()),
            pool_size: Some(self.pool_slots()),
            pool_max_gb: Some(gib_shown(self.pool_max_bytes())),
            pool_idle_days: Some(self.pool_idle_days.unwrap_or(POOL_IDLE_DAYS)),
            per_volume_stores: Some(self.per_volume_stores()),
            encrypt_cache: Some(self.encrypt_cache()),
            cache_build_scripts: Some(self.cache_build_scripts()),
            jobserver_epoch_minutes: Some(self.jobserver_epoch().as_secs() / 60),
            hash_cache_entries: Some(self.hash_cache_cap()),
            min_free_bytes: Some(self.min_free()),
            serve_peers: Some(self.serve_peers()),
            serve_slots: Some(self.serve_slots()),
            developer_dir: self.developer_dir(),
            farm_port: Some(self.farm_port()),
            accept_toolchain_installs: Some(self.accept_toolchain_installs()),
            auto_install: Some(self.auto_install.unwrap_or(false)),
            skip_tools: self.skip_tools.clone(),
            accept_commands: Some(self.accept_commands()),
            janitor: Some(self.janitor()),
            notices: Some(self.notices.unwrap_or(Notices::Auto)),
            tidy: Some(self.tidy()),
            tidy_unit_days: Some(self.tidy_unit_days.unwrap_or(TIDY_UNIT_DAYS)),
            gone_idle_days: Some(self.gone_idle_days.unwrap_or(GONE_IDLE_DAYS)),
            stale_idle_days: Some(self.stale_idle_days.unwrap_or(STALE_IDLE_DAYS)),
            remote_max_ship_mb: Some(self.remote_max_ship_mb.unwrap_or(REMOTE_MAX_SHIP_MB)),
            swapout_warn_pages_per_s: Some(self.swapout_warn()),
            cargo: CargoConfig {
                pool: Some(self.cargo_pool()),
                when_busy: Some(self.cargo_when_busy()),
            },
            labels: Some(self.labels().to_vec()),
            remote_admin: Some(self.remote_admin()),
            local_compiles: Some(self.local_compiles()),
            incremental: Some(self.incremental.unwrap_or_default()),
            incremental_populate: Some(self.incremental_populate.unwrap_or(false)),
            memory_reserve_mb: self.memory_reserve_mb.or_else(|| {
                let ram = crate::daemon::memory::inputs().ok()?.physical;
                Some(crate::daemon::memory::reserve(ram) >> 20)
            }),
            metered: Some(self.metered.unwrap_or(Metered::Auto)),
            metered_cost_ms: Some(
                self.metered_cost_ms
                    .unwrap_or(crate::remote::metered::COST_MS_PER_MB),
            ),
            send_to: Some(self.send_to().unwrap_or_default().to_vec()),
            ..self.clone()
        }
    }
}

/// The farm's TCP port by default.
pub const FARM_PORT: u16 = 47811;

/// Defaults of the settings whose accessors don't say them in bytes or durations.
const CACHE_SIZE_GB: u64 = 50;
const POOL_MAX_GB: u64 = 200;
/// What `mmrc config` shows for the tidy keys left unset (the daemon's `Options` hold the
/// same defaults: `server::UNIT_KEEP`, `GONE_IDLE`, `STALE_IDLE`).
const TIDY_UNIT_DAYS: u64 = 7;
const GONE_IDLE_DAYS: u64 = 1;
const STALE_IDLE_DAYS: u64 = 30;

const GIB: u64 = 1 << 30;

fn days(n: u64) -> Duration {
    Duration::from_secs(n.saturating_mul(86_400))
}

/// The store budget on a volume of `volume` bytes when `cache_size_gb` is unset:
/// `min(max(10% of the volume, 50 GiB), 25% of the volume)`.
pub fn auto_cache_bytes(volume: u64) -> u64 {
    (volume / 10).max(50 * GIB).min(volume / 4)
}

/// The pools' budget on a volume of `volume` bytes when `pool_max_gb` is unset:
/// `min(20% of the volume, 200 GiB)`.
pub fn auto_pool_bytes(volume: u64) -> u64 {
    (volume / 5).min(200 * GIB)
}

/// The size of the volume holding `p`, or its nearest existing ancestor (a store or pool root
/// not made yet).
pub fn volume_of(p: &Path) -> Option<u64> {
    p.ancestors().find_map(crate::store::volume_bytes)
}
const POOL_IDLE_DAYS: u64 = 7;
const REMOTE_MAX_SHIP_MB: u64 = 2048;
const SWAPOUT_WARN_PAGES_PER_S: u64 = crate::daemon::memory::SWAPOUT_WARN;

/// `cores` minus two, at least one.
fn cores_minus_two(cores: usize) -> u32 {
    u32::try_from(cores.saturating_sub(2).max(1)).unwrap_or(u32::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::abs;

    /// A config loaded for some [`Paths`] puts its default pool
    /// root in that state dir, never the process's own (a test's in-process daemon reloading a
    /// config without `pool_root` must not reach the developer's pools).
    #[test]
    fn default_pool_root_follows_the_loaded_paths() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("c.toml");
        let paths = paths_for(d.path(), &p);
        std::fs::write(&p, "cores = 3\n").unwrap();
        let cfg = Config::load(&paths).unwrap();
        assert_eq!(cfg.pool_root_dir(), paths.dir.join("pools"));
        // The last good config, after a bad edit, too.
        std::fs::write(&p, "bogus = 1\n").unwrap();
        let (cfg, e) = Config::load_or_last_good(&paths);
        assert!(e.is_some());
        assert_eq!(cfg.pool_root_dir(), paths.dir.join("pools"));
        // A configured root wins.
        std::fs::write(&p, format!("pool_root = \"{}\"\n", abs("/x/pools"))).unwrap();
        assert_eq!(
            Config::load(&paths).unwrap().pool_root_dir(),
            Path::new(&abs("/x/pools"))
        );
    }

    /// `local_compiles` and `send_to`: unset, every compile may run here and go to any peer.
    #[test]
    fn placement_keys_parse() {
        use crate::placement::LocalCompiles;
        let d = Config::default();
        assert_eq!(d.local_compiles(), LocalCompiles::All);
        assert_eq!(d.send_to(), None);
        let c: Config = toml::from_str(
            "local_compiles = 0
send_to = [\"office-mac\", \"desk\"]\n",
        )
        .unwrap();
        assert_eq!(c.local_compiles(), LocalCompiles::AtMost(0));
        assert_eq!(
            c.send_to(),
            Some(&["office-mac".to_string(), "desk".to_string()][..])
        );
        let c: Config = toml::from_str("local_compiles = \"all\"\n").unwrap();
        assert_eq!(c.local_compiles(), LocalCompiles::All);
        assert!(toml::from_str::<Config>("local_compiles = \"half\"\n").is_err());
    }

    #[test]
    fn farm_keys_parse() {
        let c: Config = toml::from_str(
            "labels = [\"ci\", \"desk\"]\nremote_admin = false\nfarm_port = 5000\n\
             accept_toolchain_installs = false\n",
        )
        .unwrap();
        assert_eq!(c.labels(), ["ci", "desk"]);
        assert!(!c.remote_admin());
        assert_eq!(c.farm_port(), 5000);
        assert!(!c.accept_toolchain_installs());
        let d = Config::default();
        assert!(d.labels().is_empty());
        assert!(d.remote_admin());
        assert_eq!(d.farm_port(), FARM_PORT);
        assert!(d.accept_toolchain_installs());
        let e = d.effective(Path::new("/"));
        assert_eq!(e.remote_admin, Some(true));
        assert_eq!(e.labels, Some(vec![]));
        assert_eq!(e.farm_port, Some(FARM_PORT));
        assert_eq!(e.accept_toolchain_installs, Some(true));
        assert!(
            toml::from_str::<Config>("[[remote]]\nhost = \"a\"\n").is_err(),
            "[[remote]] is no key"
        );
    }

    #[test]
    fn storage_moves_store_pools_and_scratch() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("c.toml");
        let paths = paths_for(d.path(), &p);
        std::fs::write(&p, "cores = 3\n").unwrap();
        let cfg = Config::load(&paths).unwrap();
        assert_eq!(cfg.storage_dir(), None);
        assert_eq!(cfg.store_root(), paths.dir.join("store"));
        assert_eq!(cfg.pool_root_dir(), paths.dir.join("pools"));
        assert_eq!(cfg.scratch_root(), paths.dir.join("scratch"));
        assert_eq!(cfg.storage_missing(), None);
        let chosen = d.path().join("ext");
        let s = chosen.join("mmrc");
        std::fs::write(
            &p,
            format!("storage = {:?}\n", chosen.display().to_string()),
        )
        .unwrap();
        let cfg = Config::load(&paths).unwrap();
        // In a folder of mmrc's own in the chosen one.
        assert_eq!(cfg.storage_choice(), Some(chosen.clone()));
        assert_eq!(cfg.storage_dir(), Some(s.clone()));
        assert_eq!(cfg.store_root(), s.join("store"));
        assert_eq!(cfg.pool_root_dir(), s.join("pools"));
        assert_eq!(cfg.scratch_root(), s.join("scratch"));
        assert_eq!(cfg.build_root(), Some(s.join("build")));
        // Not there (a drive unplugged): said, and nothing makes it.
        assert_eq!(cfg.storage_missing(), Some(s.clone()));
        assert!(!chosen.exists());
        // A folder of that name mmrc did not make (or the chosen folder alone: an
        // unmounted mount point) is missing too; one setup made, and whose move is over, is not.
        std::fs::create_dir_all(&s).unwrap();
        assert_eq!(cfg.storage_missing(), Some(s.clone()));
        std::fs::remove_dir(&s).unwrap();
        crate::storage::make_owned(&s).unwrap();
        assert_eq!(cfg.storage_missing(), Some(s.clone()));
        crate::storage::mark_ready(&s).unwrap();
        assert_eq!(cfg.storage_missing(), None);
        // `pool_root` still wins.
        std::fs::write(
            &p,
            format!(
                "storage = {:?}\npool_root = \"{}\"\n",
                chosen.display().to_string(),
                abs("/x/pools")
            ),
        )
        .unwrap();
        let cfg = Config::load(&paths).unwrap();
        assert_eq!(cfg.pool_root_dir(), Path::new(&abs("/x/pools")));
        assert_eq!(cfg.store_root(), s.join("store"));
        // `~/` is the home dir; shown in force by `mmrc config`.
        let cfg = Config {
            storage: Some(PathBuf::from("~/rf")),
            ..Config::default()
        };
        assert_eq!(
            cfg.storage_dir_in(Path::new("/home/alice")),
            Some(PathBuf::from("/home/alice/rf/mmrc"))
        );
        // `mmrc config` shows the key as set: the chosen folder.
        let shown = Config {
            storage: Some(chosen.clone()),
            ..Config::default()
        }
        .effective(&s.join("store"));
        assert_eq!(shown.storage, Some(chosen));
    }

    /// A relative `storage` is refused (a daemon runs in `/`): the config does not load.
    #[test]
    fn relative_storage_is_an_error() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("c.toml");
        std::fs::write(&p, "storage = \"rf\"\n").unwrap();
        let e = Config::load(&paths_for(d.path(), &p)).unwrap_err();
        assert!(e.message.contains("absolute"), "{e}");
    }

    fn load_from(p: &Path) -> Config {
        parse(p, &read_text(p).unwrap()).unwrap()
    }

    /// Paths with the config at `file` and the state dir `<d>/state`.
    fn paths_for(d: &Path, file: &Path) -> Paths {
        Paths {
            dir: d.join("state"),
            socket: d.join("d.sock"),
            config_file: file.to_path_buf(),
        }
    }

    /// A key the config does not know is an error naming it, with its line.
    #[test]
    fn unknown_key_is_an_error_with_line() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("c.toml");
        std::fs::write(&p, "cores = 3\nslotz = 4\n").unwrap();
        let e = Config::load(&paths_for(d.path(), &p)).unwrap_err();
        assert!(e.message.contains("slotz"), "{e}");
        assert!(e.message.starts_with("2:1: "), "{e}");
        assert_eq!(
            e.to_string(),
            format!("{}:{}", p.display(), e.message),
            "<path>:<line>:<col>: <message>"
        );
    }

    #[test]
    fn unknown_key_is_an_error() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("c.toml");
        std::fs::write(&p, "cores = 4\n\nfarm_prot = 1\n").unwrap();
        let e = Config::load(&paths_for(d.path(), &p)).unwrap_err();
        assert!(e.message.contains("farm_prot"), "{e}");
        assert!(e.message.starts_with("3:"), "{e}");
        let m = abs("/m");
        let text = format!("[[store]]\nmount = \"{m}\"\nroot = \"{m}/r\"\nsize = 1\n");
        std::fs::write(&p, text).unwrap();
        let e = Config::load(&paths_for(d.path(), &p)).unwrap_err();
        assert!(e.message.contains("size"), "{e}");
    }

    /// The `:` without a space is for a `<line>:<col>: ` position only, never for a
    /// message that merely starts with a digit.
    #[test]
    fn config_error_display_separates_message_without_position() {
        let e = |m: &str| ConfigError {
            path: "/c.toml".into(),
            message: m.into(),
        };
        assert_eq!(
            e("3:7: expected `=`").to_string(),
            "/c.toml:3:7: expected `=`"
        );
        assert_eq!(
            e("2 keys are wrong").to_string(),
            "/c.toml: 2 keys are wrong"
        );
        assert_eq!(
            e("1.5 is no integer").to_string(),
            "/c.toml: 1.5 is no integer"
        );
        assert_eq!(
            e("cannot read: denied").to_string(),
            "/c.toml: cannot read: denied"
        );
    }

    /// A last good config the daemon cannot keep is logged, not dropped silently.
    #[test]
    fn last_good_that_cannot_be_kept_is_logged() {
        #[derive(Clone, Default)]
        struct Buf(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for Buf {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(b);
                Ok(b.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("c.toml");
        std::fs::write(&p, "cores = 3\n").unwrap();
        // The state dir's parent is a file: the dir cannot be made.
        std::fs::write(d.path().join("file"), "").unwrap();
        let paths = Paths {
            dir: d.path().join("file/state"),
            socket: d.path().join("d.sock"),
            config_file: p.clone(),
        };
        let buf = Buf::default();
        let w = buf.clone();
        let sub = tracing_subscriber::fmt()
            .with_writer(move || w.clone())
            .with_env_filter(tracing_subscriber::EnvFilter::new("info"))
            .finish();
        let loaded = tracing::subscriber::with_default(sub, || Config::load_and_keep(&paths));
        assert_eq!(loaded.unwrap().cores, Some(3));
        let logged = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
        assert!(
            logged.contains("cannot keep the last good config"),
            "{logged:?}"
        );
    }

    /// A CLI load (`mmrc cargo`, `config`, `doctor`) reads only: no state dir is
    /// created and no last-good copy written.
    #[test]
    fn cli_load_writes_nothing() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("c.toml");
        let paths = Paths {
            dir: d.path().join("state"),
            socket: d.path().join("d.sock"),
            config_file: p.clone(),
        };
        std::fs::write(&p, "cores = 3\n").unwrap();
        assert_eq!(Config::load(&paths).unwrap().cores, Some(3));
        assert_eq!(Config::load_or_last_good(&paths).0.cores, Some(3));
        assert!(!paths.dir.exists(), "state dir created by a CLI load");
    }

    /// A good load is kept as the last good config (0600); a bad file then falls back to it,
    /// with the error.
    #[test]
    fn last_good_used_on_error() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("c.toml");
        let paths = paths_for(d.path(), &p);
        std::fs::write(&p, "cores = 3\n").unwrap();
        let good = Config::load_and_keep(&paths).unwrap();
        assert_eq!(good.cores, Some(3));
        let saved = paths.dir.join(LAST_GOOD);
        assert_eq!(std::fs::read_to_string(&saved).unwrap(), "cores = 3\n");
        #[cfg(unix)]
        {
            use crate::sys::fs::PermissionsExt;
            let mode = std::fs::metadata(&saved).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        std::fs::write(&p, "cores = 5\nbogus = 1\n").unwrap();
        let (c, e) = Config::load_or_last_good(&paths);
        assert_eq!(c, good);
        let e = e.expect("the error");
        assert!(e.message.contains("bogus"), "{e}");
        // The bad file did not replace the last good one.
        assert_eq!(std::fs::read_to_string(&saved).unwrap(), "cores = 3\n");
        // Without a last good config: the defaults, with the error.
        std::fs::remove_file(&saved).unwrap();
        let (c, e) = Config::load_or_last_good(&paths);
        assert_eq!(c, Config::default());
        assert!(e.is_some());
    }

    /// The effective config fills in every default, and its TOML (what `mmrc config`
    /// prints) is a config file that loads back to it.
    #[test]
    fn effective_config_is_a_loadable_file() {
        let c = Config {
            local_only: vec!["a".into()],
            store: vec![StoreOverride {
                mount: abs("/m").into(),
                root: abs("/m/rf").into(),
            }],
            ..Config::default()
        };
        // A store whose volume can't be read: the fixed default.
        let e = c.effective(Path::new(""));
        let shown = toml::Table::try_from(&e).unwrap();
        for key in [
            "memory_reserve_mb",
            "metered",
            "metered_cost_ms",
            "incremental_populate",
            "send_to",
        ] {
            assert!(shown.contains_key(key), "{key} is not shown");
        }
        // (Windows may take an empty path for the current drive.)
        if cfg!(unix) {
            assert_eq!(e.cache_size_gb, Some(50));
        }
        assert_eq!(e.pool_size, Some(8));
        assert_eq!(e.jobserver_epoch_minutes, Some(10));
        assert_eq!(e.cores, Some(c.cores()));
        assert_eq!(e.effective(Path::new("")), e);
        let text = toml::to_string(&e).unwrap();
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("c.toml");
        std::fs::write(&p, &text).unwrap();
        assert_eq!(load_from(&p), e, "{text}");
    }

    /// Linux follows `XDG_CONFIG_HOME`; `MMRC_CONFIG` wins over it.
    #[cfg(target_os = "linux")]
    #[test]
    fn xdg_config_home_on_linux() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |k: &str| {
                pairs
                    .iter()
                    .find(|(n, _)| *n == k)
                    .map(|(_, v)| OsString::from(v))
            }
        };
        let xdg = env(&[("HOME", "/h"), ("XDG_CONFIG_HOME", "/xdg")]);
        assert_eq!(config_path(&xdg), Path::new("/xdg/mmrc/config.toml"));
        assert_eq!(
            paths_with(&xdg).config_file,
            Path::new("/xdg/mmrc/config.toml")
        );
        let empty = env(&[("HOME", "/h"), ("XDG_CONFIG_HOME", "")]);
        assert_eq!(
            config_path(&empty),
            Path::new("/h/.config/mmrc/config.toml")
        );
        let relative = env(&[
            ("HOME", "/h"),
            ("XDG_CONFIG_HOME", "~/.config"),
            ("XDG_CACHE_HOME", "cache"),
        ]);
        assert_eq!(
            config_path(&relative),
            Path::new("/h/.config/mmrc/config.toml")
        );
        assert_eq!(paths_with(&relative).dir, Path::new("/h/.cache/mmrc"));
        let both = env(&[
            ("HOME", "/h"),
            ("XDG_CONFIG_HOME", "/xdg"),
            ("MMRC_CONFIG", "/x/c.toml"),
        ]);
        assert_eq!(config_path(&both), Path::new("/x/c.toml"));
    }

    #[cfg(unix)]
    #[test]
    fn state_dir_created_private_existing_left_alone() {
        use crate::sys::fs::PermissionsExt;
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let d = tempfile::tempdir().unwrap();
        let fresh = d.path().join("a/b/mmrc");
        create_state_dir(&fresh).unwrap();
        assert_eq!(mode(&fresh), 0o700);
        assert!(crate::fsutil::dir_marker_matches(&fresh, STATE_MARKER));
        create_state_dir(&fresh).unwrap(); // idempotent
        let existing = d.path().join("shared");
        std::fs::create_dir(&existing).unwrap();
        std::fs::set_permissions(&existing, std::fs::Permissions::from_mode(0o755)).unwrap();
        create_state_dir(&existing).unwrap();
        assert_eq!(mode(&existing), 0o755);
        assert!(!existing.join(STATE_MARKER).exists(), "not mmrc's");
    }

    /// An existing state dir another user could write to (world-writable here) is
    /// refused, not used.
    #[cfg(unix)]
    #[test]
    fn state_dir_refused_when_others_can_write() {
        use crate::sys::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let open = d.path().join("open");
        std::fs::create_dir(&open).unwrap();
        std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o777)).unwrap();
        let e = create_state_dir(&open).unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::PermissionDenied, "{e}");
        // Sticky and world-writable (a /tmp of its own) is still refused.
        std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o1777)).unwrap();
        assert!(create_state_dir(&open).is_err());
    }

    /// Without HOME (unset or empty), paths come from the password database's home,
    /// never the shared /tmp or a path relative to the cwd.
    #[test]
    fn no_home_env_uses_password_database() {
        for home in [None, Some("")] {
            let env = |k: &str| match k {
                "HOME" => home.map(OsString::from),
                _ => None,
            };
            let p = paths_with(&env);
            assert!(p.dir.is_absolute(), "{}", p.dir.display());
            assert!(!p.dir.starts_with("/tmp"), "{}", p.dir.display());
            assert!(p.config_file.is_absolute(), "{}", p.config_file.display());
        }
    }

    #[test]
    fn config_missing_file_defaults() {
        let c = load_from(std::path::Path::new("/nonexistent/mmrc/config.toml"));
        assert_eq!(c.cores, None);
        assert!(c.local_only.is_empty());
        assert!(c.cores() >= 1);
        assert_eq!(c.cache_cap_bytes(), 50 * 1024 * 1024 * 1024);
        assert_eq!(c.min_free(), 10 * 1024 * 1024 * 1024);
    }

    #[test]
    fn config_parses_and_bad_file_defaults() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("c.toml");
        std::fs::write(&p, "cores = 3\ncache_size_gb = 2\nlocal_only = [\"a\"]\n").unwrap();
        let c = load_from(&p);
        assert_eq!(c.cores(), 3);
        assert_eq!(c.cache_cap_bytes(), 2 << 30);
        assert_eq!(c.local_only, vec!["a".to_string()]);
        std::fs::write(&p, "min_free_bytes = 1000\n").unwrap();
        assert_eq!(load_from(&p).min_free(), 1000);
        // A file that doesn't parse is an error naming it, at its line and column; with no
        // last good config, the daemon and CLI run on the defaults meanwhile.
        std::fs::write(&p, "cores = [[[").unwrap();
        let paths = Paths {
            dir: d.path().join("state"),
            socket: d.path().join("d.sock"),
            config_file: p.clone(),
        };
        let e = Config::load(&paths).unwrap_err();
        assert_eq!(e.path, p);
        assert!(
            e.to_string().starts_with(&format!("{}:1:", p.display())),
            "{e}"
        );
        let (c, err) = Config::load_or_last_good(&paths);
        assert_eq!(c, Config::default());
        assert_eq!(err, Some(e));
        // No file: the defaults, and no error.
        std::fs::remove_file(&p).unwrap();
        assert_eq!(Config::load_or_last_good(&paths), (Config::default(), None));
    }

    #[test]
    fn config_parses_serve_peers_and_developer_dir() {
        assert_eq!(Config::default().serve_peers, None);
        assert_eq!(Config::default().developer_dir, None);
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("c.toml");
        let dev = abs("/Applications/Xcode.app/Contents/Developer");
        let text = format!("serve_peers = false\ndeveloper_dir = \"{dev}\"\n");
        std::fs::write(&p, text).unwrap();
        let c = load_from(&p);
        assert_eq!(c.serve_peers, Some(false));
        assert_eq!(c.developer_dir.as_deref(), Some(Path::new(&dev)));
    }

    #[test]
    fn swapout_warn_default_and_configured() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("c.toml");
        assert_eq!(Config::default().swapout_warn(), 256);
        std::fs::write(&p, "swapout_warn_pages_per_s = 1000\n").unwrap();
        assert_eq!(load_from(&p).swapout_warn(), 1000);
    }

    /// The memory reserve is computed from the RAM unless `memory_reserve_mb` sets it.
    #[test]
    fn memory_reserve_default_and_configured() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("c.toml");
        assert_eq!(Config::default().memory_reserve(), None);
        std::fs::write(&p, "memory_reserve_mb = 512\n").unwrap();
        let c = load_from(&p);
        assert_eq!(c.memory_reserve(), Some(512 << 20));
        assert_eq!(c.effective(Path::new("")).memory_reserve_mb, Some(512));
        std::fs::write(&p, "memory_reserve_mb = 0\n").unwrap();
        assert_eq!(load_from(&p).memory_reserve(), Some(0));
    }

    #[test]
    fn jobserver_epoch_default_and_configured() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("c.toml");
        assert_eq!(Config::default().jobserver_epoch().as_secs(), 600);
        std::fs::write(&p, "jobserver_epoch_minutes = 2\n").unwrap();
        assert_eq!(load_from(&p).jobserver_epoch().as_secs(), 120);
    }

    /// `cores` defaults to the available parallelism, configured at least one.
    #[test]
    fn cores_default_and_configured() {
        let parallelism = std::thread::available_parallelism().unwrap().get();
        assert_eq!(Config::default().cores(), parallelism);
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("c.toml");
        std::fs::write(&p, "cores = 5\n").unwrap();
        assert_eq!(load_from(&p).cores(), 5);
        std::fs::write(&p, "cores = 0\n").unwrap();
        assert_eq!(load_from(&p).cores(), 1, "at least one");
    }

    /// The keys group R adds and their defaults.
    #[test]
    fn remediation_keys_default_and_parse() {
        let c = Config::default();
        assert!(!c.per_volume_stores());
        assert!(!c.encrypt_cache());
        // Sized from the pool root's volume.
        assert_eq!(
            c.pool_max_bytes(),
            auto_pool_bytes(volume_of(&c.pool_root_dir()).unwrap())
        );
        assert_eq!(c.pool_idle(), Duration::from_secs(7 * 24 * 3600));
        assert!(c.remote_env_allow().is_empty());
        assert_eq!(c.log_level(), None);
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("c.toml");
        std::fs::write(
            &p,
            "per_volume_stores = true\npool_max_gb = 3\npool_idle_days = 2\n\
             encrypt_cache = true\nremote_env_allow = [\"MY_VAR\"]\nlog = \"debug\"\n",
        )
        .unwrap();
        let c = load_from(&p);
        assert!(c.per_volume_stores());
        assert!(c.encrypt_cache());
        assert_eq!(c.pool_max_bytes(), 3 << 30);
        assert_eq!(c.pool_idle(), Duration::from_secs(2 * 24 * 3600));
        assert_eq!(c.remote_env_allow(), ["MY_VAR".to_string()]);
        assert_eq!(c.log_level(), Some("debug"));
    }

    /// A peer offers all but two of its cores to remote clients, at least one.
    #[test]
    fn serve_slots_default_cores_minus_two() {
        let parallelism = std::thread::available_parallelism().unwrap().get();
        assert_eq!(Config::default().serve_slots, None);
        assert_eq!(
            Config::default().serve_slots() as usize,
            parallelism.saturating_sub(2).max(1)
        );
        assert_eq!(cores_minus_two(1), 1);
        assert_eq!(cores_minus_two(2), 1);
        assert_eq!(cores_minus_two(3), 1);
        assert_eq!(cores_minus_two(16), 14);
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("c.toml");
        std::fs::write(&p, "cores = 8\nserve_slots = 6\n").unwrap();
        assert_eq!(load_from(&p).serve_slots(), 6);
        std::fs::write(&p, "cores = 4\nserve_slots = 6\n").unwrap();
        assert_eq!(load_from(&p).serve_slots(), 4, "at most `cores`");
        std::fs::write(&p, "cores = 1\n").unwrap();
        assert_eq!(load_from(&p).serve_slots(), 1, "the default too");
        std::fs::write(&p, "serve_slots = 0\n").unwrap();
        assert_eq!(load_from(&p).serve_slots(), 1, "at least one");
    }

    #[test]
    fn mmrc_config_env_overrides_path() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |k: &str| {
                pairs
                    .iter()
                    .find(|(n, _)| *n == k)
                    .map(|(_, v)| OsString::from(v))
            }
        };
        let default = Path::new(if cfg!(windows) {
            "/h/AppData/Roaming/mmrc/config.toml"
        } else {
            "/h/.config/mmrc/config.toml"
        });
        let set = paths_with(&env(&[("HOME", "/h"), ("MMRC_CONFIG", "/x/c.toml")]));
        assert_eq!(set.config_file, Path::new("/x/c.toml"));
        let empty = paths_with(&env(&[("HOME", "/h"), ("MMRC_CONFIG", "")]));
        assert_eq!(empty.config_file, default);
        let unset = paths_with(&env(&[("HOME", "/h")]));
        assert_eq!(unset.config_file, default);
        // The other locations read the same environment.
        let dirs = paths_with(&env(&[
            ("HOME", "/h"),
            ("MMRC_DIR", "/rf"),
            ("MMRC_SOCKET", "/s.sock"),
        ]));
        assert_eq!(dirs.dir, Path::new("/rf"));
        assert_eq!(dirs.socket, Path::new("/s.sock"));
        assert_eq!(unset.socket, unset.dir.join("daemon.sock"));
        if cfg!(target_os = "macos") {
            assert_eq!(unset.dir, Path::new("/h/Library/Caches/mmrc"));
        }
    }

    #[test]
    fn serve_peers_defaults_true() {
        assert!(Config::default().serve_peers());
        let off = Config {
            serve_peers: Some(false),
            ..Config::default()
        };
        assert!(!off.serve_peers());
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("c.toml");
        std::fs::write(&p, "serve_peers = true\n").unwrap();
        assert!(load_from(&p).serve_peers());
    }

    #[test]
    fn m2_settings_default_and_parse() {
        let c = Config::default();
        assert_eq!(c.remote_max_ship_bytes(), 2048 << 20);
        assert_eq!(c.developer_dir(), None);
        assert!(c.store_overrides().is_empty());
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("c.toml");
        std::fs::write(
            &p,
            "remote_max_ship_mb = 3\n\
             developer_dir = \"~/Xcode.app/Contents/Developer\"\n",
        )
        .unwrap();
        let c = load_from(&p);
        assert_eq!(c.remote_max_ship_bytes(), 3 << 20);
        assert_eq!(
            c.developer_dir_in(Path::new("/h")),
            Some(PathBuf::from("/h/Xcode.app/Contents/Developer"))
        );
        // Only a leading `~/` expands.
        assert_eq!(
            expand_home(Path::new("/a/~/b"), Path::new("/h")),
            Path::new("/a/~/b")
        );
        assert_eq!(
            expand_home(Path::new("~user/x"), Path::new("/h")),
            Path::new("~user/x")
        );
        assert_eq!(
            expand_home(Path::new("~/x"), Path::new("/h")),
            Path::new("/h/x")
        );
        // A bare `~` is the home dir: `storage = "~"` is not a relative path.
        assert_eq!(
            expand_home(Path::new("~"), Path::new("/h")),
            Path::new("/h")
        );
        let c: Config = toml::from_str("storage = \"~\"\n").unwrap();
        assert_eq!(
            c.storage_choice_in(Path::new("/h")),
            Some(PathBuf::from("/h"))
        );
    }

    /// Unset budgets are sized from the disk; a set value wins.
    #[test]
    fn sizes_from_disk() {
        let gib = |n: u64| n << 30;
        let cache = |volume: u64| Config::default().cache_cap_bytes_for(Some(volume)) >> 30;
        assert_eq!(cache(gib(128)), 32);
        assert_eq!(cache(gib(256)), 50);
        assert_eq!(cache(gib(1024)), 102);
        let set = Config {
            cache_size_gb: Some(7),
            ..Config::default()
        };
        assert_eq!(set.cache_cap_bytes_for(Some(gib(1024))), gib(7));
        assert!(!set.cache_size_auto());
        assert!(Config::default().cache_size_auto());
        let pool = |volume: u64| Config::default().pool_max_bytes_for(Some(volume)) >> 30;
        assert_eq!(pool(gib(512)), 102);
        assert_eq!(pool(gib(2048)), 200);
        let set = Config {
            pool_max_gb: Some(3),
            ..Config::default()
        };
        assert_eq!(set.pool_max_bytes_for(Some(gib(2048))), gib(3));
        // An unknown volume: the old fixed defaults.
        assert_eq!(Config::default().cache_cap_bytes_for(None), gib(50));
        assert_eq!(Config::default().pool_max_bytes_for(None), gib(200));
    }

    /// The tidy keys are strict and optional; `tidy` defaults on.
    #[test]
    fn tidy_keys() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("c.toml");
        std::fs::write(
            &p,
            "tidy = false\ntidy_unit_days = 3\ngone_idle_days = 2\nstale_idle_days = 9\n",
        )
        .unwrap();
        let c = load_from(&p);
        assert!(!c.tidy());
        assert_eq!(c.tidy_unit_keep(), Some(Duration::from_secs(3 * 86_400)));
        assert_eq!(c.gone_idle(), Some(Duration::from_secs(2 * 86_400)));
        assert_eq!(c.stale_idle(), Some(Duration::from_secs(9 * 86_400)));
        let c = Config::default();
        assert!(c.tidy());
        assert_eq!(c.tidy_unit_keep(), None);
        std::fs::write(&p, "tidy_days = 3\n").unwrap();
        assert!(Config::load(&paths_for(d.path(), &p)).is_err());
    }

    /// Day settings below 1 are rejected, with the key's line and a clear reason.
    #[test]
    fn day_settings_at_least_one() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("c.toml");
        for key in ["tidy_unit_days", "gone_idle_days", "stale_idle_days"] {
            std::fs::write(&p, format!("tidy = true\n{key} = 0\n")).unwrap();
            let e = Config::load(&paths_for(d.path(), &p)).unwrap_err();
            assert!(
                e.message.starts_with("2:") && e.message.contains("0 days: must be at least 1"),
                "{key}: {}",
                e.message
            );
            std::fs::write(&p, format!("{key} = 1\n")).unwrap();
            assert!(Config::load(&paths_for(d.path(), &p)).is_ok(), "{key} = 1");
        }
    }

    /// A path key must be absolute or start with `~/`; a relative one (resolved
    /// against each process's cwd, the daemon's being `/`) is an error with its line, and a
    /// leading `~/` is expanded when the file loads, so the CLI and the daemon agree.
    #[test]
    fn path_keys_absolute_or_home_relative() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("c.toml");
        let paths = paths_for(d.path(), &p);
        let home = crate::fsutil::home_dir();
        for (text, line) in [
            ("cores = 1\npool_root = \"pools\"\n", "2:"),
            ("pool_root = \"~\"\n", "1:"),
            ("developer_dir = \"Xcode.app/Contents/Developer\"\n", "1:"),
            (
                &format!("[[store]]\nmount = \"{}\"\nroot = \"rf\"\n", abs("/m")),
                "3:",
            ),
            ("[[store]]\nmount = \"m\"\nroot = \"/m/rf\"\n", "2:"),
        ] {
            std::fs::write(&p, text).unwrap();
            let e = Config::load(&paths).expect_err(text);
            assert!(
                e.message.starts_with(line) && e.message.contains("absolute"),
                "{text}: {e}"
            );
        }
        std::fs::write(
            &p,
            "pool_root = \"~/p\"\ndeveloper_dir = \"~/Xcode.app/Contents/Developer\"\n\
             [[store]]\nmount = \"~/m\"\nroot = \"~/m/rf\"\n",
        )
        .unwrap();
        for c in [
            Config::load(&paths).unwrap(),
            Config::load_or_last_good(&paths).0,
        ] {
            assert_eq!(c.pool_root_dir(), home.join("p"));
            // The field itself, which the peer daemon reads, is expanded too.
            assert_eq!(
                c.developer_dir.as_deref(),
                Some(home.join("Xcode.app/Contents/Developer").as_path())
            );
            assert_eq!(
                c.store_overrides(),
                vec![(home.join("m"), home.join("m/rf"))]
            );
        }
    }

    /// Group-write is trusted only for a group private to this user (named after it,
    /// with no other members); macOS's shared `staff` group is not one.
    #[cfg(unix)]
    #[test]
    fn state_dir_refused_when_a_shared_group_can_write() {
        use crate::sys::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join("grp");
        std::fs::create_dir(&dir).unwrap();
        // SAFETY: getegid cannot fail.
        let egid = unsafe { libc::getegid() };
        let c = std::ffi::CString::new(dir.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: `c` is a valid C string; a uid of -1 leaves the owner as is.
        assert_eq!(unsafe { libc::chown(c.as_ptr(), u32::MAX, egid) }, 0);
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o770)).unwrap();
        let private = crate::sys::own_private_group(egid);
        assert_eq!(
            create_state_dir(&dir).is_ok(),
            private,
            "private group: {private}"
        );
        if cfg!(target_os = "macos") {
            assert!(
                !crate::sys::own_private_group(20),
                "staff is every user's group"
            );
        }
    }

    /// A state dir that appears between the existence test and the create (another
    /// user's, or one others can write to) is checked like any existing one, not used.
    #[cfg(unix)]
    #[test]
    fn state_dir_appearing_late_is_checked() {
        use crate::sys::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let open = d.path().join("late");
        std::fs::create_dir(&open).unwrap();
        std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o777)).unwrap();
        let e = make_state_dir(&open).unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::PermissionDenied, "{e}");
        assert!(!open.join(STATE_MARKER).exists());
    }

    /// `mmrc config` never shows a non-zero auto budget as 0 (which, saved, would be
    /// a zero budget): auto budgets are shown to the nearest GiB, at least 1.
    #[test]
    fn effective_never_shows_a_zero_budget() {
        assert_eq!(gib_shown(3 << 30 >> 2), 1, "0.75 GiB");
        assert_eq!(gib_shown(0), 0);
        assert_eq!(gib_shown((3 << 30) / 5), 1, "0.6 GiB");
        assert_eq!(gib_shown((5 << 30) / 2), 3, "2.5 GiB rounds to nearest");
        assert_eq!(gib_shown((99 << 30) + (1 << 29) - 1), 99);
        assert_eq!(gib_shown(u64::MAX), u64::MAX / GIB + 1);
        // A small volume: the store's budget, as shown, is not 0.
        let d = tempfile::tempdir().unwrap();
        let shown = Config::default().effective(d.path());
        assert!(shown.cache_size_gb.unwrap() >= 1);
        assert!(shown.pool_max_gb.unwrap() >= 1);
    }

    /// `pool_idle_days = 0` (which would reclaim every unleased slot on each pass) is an
    /// error like the tidy day keys; `jobserver_epoch_minutes` is bounded and never overflows.
    #[test]
    fn numeric_keys_bounded() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("c.toml");
        let paths = paths_for(d.path(), &p);
        std::fs::write(&p, "cores = 1\npool_idle_days = 0\n").unwrap();
        let e = Config::load(&paths).unwrap_err();
        assert!(
            e.message.starts_with("2:") && e.message.contains("must be at least 1"),
            "{e}"
        );
        std::fs::write(&p, "jobserver_epoch_minutes = 999999999999999999\n").unwrap();
        let e = Config::load(&paths).unwrap_err();
        assert!(
            e.message.starts_with("1:") && e.message.contains("at most"),
            "{e}"
        );
        std::fs::write(&p, "jobserver_epoch_minutes = 10080\n").unwrap();
        assert_eq!(
            Config::load(&paths).unwrap().jobserver_epoch(),
            Duration::from_secs(10080 * 60)
        );
        // Built in code (not loaded): clamped, not overflowed.
        let huge = Config {
            jobserver_epoch_minutes: Some(u64::MAX),
            ..Config::default()
        };
        assert_eq!(huge.jobserver_epoch(), Duration::from_secs(10080 * 60));
        assert_eq!(
            huge.effective(Path::new("")).jobserver_epoch_minutes,
            Some(10080)
        );
    }

    /// `storage_share` is a percentage from 5 to 95 (50 unset); one outside is an error with
    /// its line.
    #[test]
    fn storage_share_is_a_bounded_percentage() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("c.toml");
        let paths = paths_for(d.path(), &p);
        assert_eq!(Config::default().storage_share(), 50);
        assert_eq!(
            Config::default().effective(Path::new("")).storage_share,
            Some(50)
        );
        for ok in [5, 70, 95] {
            std::fs::write(&p, format!("storage_share = {ok}\n")).unwrap();
            let c = Config::load(&paths).unwrap();
            assert_eq!(c.storage_share(), ok);
            assert_eq!(c.effective(Path::new("")).storage_share, Some(ok));
        }
        for bad in [0, 4, 96, 100] {
            std::fs::write(&p, format!("cores = 1\nstorage_share = {bad}\n")).unwrap();
            let e = Config::load(&paths).unwrap_err();
            assert!(
                e.message.starts_with("2:") && e.message.contains("must be from 5 to 95"),
                "{bad}: {e}"
            );
        }
        // Built in code (not loaded): held within the bounds.
        let c = Config {
            storage_share: Some(200),
            ..Config::default()
        };
        assert_eq!(c.storage_share(), 95);
    }
}
