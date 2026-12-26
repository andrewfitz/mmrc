//! `mmrc setup --storage <dir>` and `--build-dir`.

use super::{Go, LOCAL, Setup, record_file, step};
use crate::config::{self, Config};
use crate::protocol::Control;
use crate::storage::{self, Places, StoreMove};
use std::io::{self, BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// How long setup waits for the daemon to exit before it moves its storage.
const STOP_WAIT: Duration = Duration::from_secs(60);

/// Where `cfg` keeps things.
fn places(cfg: &Config) -> Places {
    Places {
        store: cfg.store_root(),
        pools: cfg.pool_root_dir(),
        scratch: cfg.scratch_root(),
        folder: cfg.storage_dir(),
    }
}

/// The folder a user typed, as setup takes it: `~/` expanded, absolute. A storage folder
/// mmrc made (`<x>/mmrc`, as `status` shows it) stands for the folder it is in.
fn chosen_folder(typed: &Path, home: &Path) -> Option<PathBuf> {
    let p = std::path::absolute(config::expand_home(typed, home)).ok()?;
    if p.file_name().is_some_and(|n| n == storage::STORAGE_SUBDIR) && storage::is_ours(&p) {
        return p.parent().map(Path::to_path_buf);
    }
    Some(p)
}

/// Whether moving `from` to `to` moves anything (places resolved alike are one place).
fn moves(from: &Places, to: &Places) -> bool {
    let differ = |a: &Path, b: &Path| storage::resolved(a) != storage::resolved(b);
    differ(&from.store, &to.store)
        || differ(&from.pools, &to.pools)
        || differ(&from.scratch, &to.scratch)
}

/// Set top-level `key` to `value` in the config file at `path` (absent: created), keeping
/// everything else as it was; behind a symlink, keeping the file's mode.
pub(super) fn set_config_key(path: &Path, key: &str, value: toml_edit::Value) -> io::Result<()> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e),
    };
    let mut doc = text
        .parse::<toml_edit::DocumentMut>()
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    match doc.get_mut(key).and_then(toml_edit::Item::as_value_mut) {
        Some(old) => {
            let decor = old.decor().clone();
            *old = value;
            *old.decor_mut() = decor;
        }
        None => {
            // At the top: before any table, so it is no table's key.
            doc.insert(key, toml_edit::Item::Value(value));
            if let Some(mut k) = doc.key_mut(key) {
                k.leaf_decor_mut().set_prefix("");
            }
        }
    }
    crate::cargo_config::replace(path, &doc.to_string())
}

impl Setup {
    /// The config file, parsed and loaded for this state dir (`None`: refused).
    fn loaded_config(&mut self) -> Option<Config> {
        match self.config() {
            Ok(c) => Some(c.for_state_dir(&self.paths.dir)),
            Err(e) => {
                self.refuse(LOCAL, &format!("storage: {e}"));
                None
            }
        }
    }

    /// A folder typed at a terminal, for the storage question (`None`: keep, or no terminal).
    fn storage_answer(&mut self, now: &Path) -> Option<PathBuf> {
        if self.args.yes || self.args.dry_run || !io::stdin().is_terminal() {
            return None;
        }
        print!(
            "mmrc keeps its store, target-dir pools and scratch in {}.\nTo keep them on \
             another folder or drive (a big or fast one), type its path (mmrc makes a \
             `{}` folder in it); press enter to keep: ",
            now.display(),
            storage::STORAGE_SUBDIR
        );
        let _ = io::stdout().flush();
        let mut line = String::new();
        self.input.read_line(&mut line).ok()?;
        let t = line.trim();
        (!t.is_empty()).then(|| PathBuf::from(t))
    }

    /// The storage folder, from `--storage`, or asked at a terminal when none is
    /// configured. mmrc keeps its things in a folder of its own in it (`<folder>/mmrc`, made and
    /// marked here; one there that mmrc did not make is refused). The folder, or its parent,
    /// must exist, and must not be under a mount point with nothing mounted (a drive not mounted
    /// is refused, nothing made). Asked, then the move is recorded as pending
    /// ([`storage::PENDING_FILE`]), `storage` is set in the config, the daemon is stopped (its
    /// service starts it again on the next build) and what the old place holds is moved
    /// ([`storage::migrate`]) under the migration lock. A move that did not finish (the daemon
    /// did not stop, a copy failed, setup was killed, pools in use) is finished by the next run;
    /// until its store is in place the new folder is not ready, and compiles run uncached.
    pub(super) fn local_storage(&mut self) {
        let Some(cfg) = self.loaded_config() else {
            return;
        };
        let mut pending = match storage::pending(&self.paths.dir) {
            Ok(p) => p,
            Err(e) => return self.refuse(LOCAL, &format!("storage: {e}")),
        };
        // A setup that ended between recording a move and naming its folder in the config leaves
        // the places in force recorded: nothing of theirs is to be moved.
        let now = places(&cfg);
        pending.retain(|p| moves(p, &now));
        let home = crate::fsutil::home_dir();
        let typed = match self.args.storage.clone() {
            Some(d) => Some(d),
            None if cfg.storage.is_none() && pending.is_empty() => {
                let base = cfg.store_root();
                let base = base.parent().unwrap_or(&base).to_path_buf();
                self.storage_answer(&base)
            }
            None => None,
        };
        let chosen = match typed {
            Some(t) => match chosen_folder(&t, &home) {
                Some(c) => c,
                None => {
                    return self.refuse(LOCAL, &format!("storage: {}: not a path", t.display()));
                }
            },
            None => {
                let (Some(owned), Some(chosen)) = (cfg.storage_dir(), cfg.storage_choice()) else {
                    return;
                };
                if storage::is_ready(&owned) && pending.is_empty() {
                    return self.line(LOCAL, &format!("storage: {}", owned.display()));
                }
                if !storage::is_ours(&owned) && !chosen.is_dir() {
                    return self.todo(
                        LOCAL,
                        &format!(
                            "storage: {} is missing; plug its drive in (compiles run uncached \
                             meanwhile)",
                            owned.display()
                        ),
                    );
                }
                // A move to finish, or a folder the config names that setup never made.
                chosen
            }
        };
        // The config is text: a name that is not would be written as another folder's.
        let Some(chosen_text) = chosen.to_str().map(String::from) else {
            return self.refuse(
                LOCAL,
                &format!(
                    "storage: {}: its name is not UTF-8, which the config needs: pick another \
                     folder",
                    chosen.display()
                ),
            );
        };
        let owned = storage::owned_in(&chosen);
        let parent = chosen.parent().unwrap_or(&chosen);
        if !chosen.is_dir() && !parent.is_dir() {
            return self.refuse(
                LOCAL,
                &format!(
                    "storage: {} is missing (a drive not mounted?): mount it, or pick another \
                     folder",
                    parent.display()
                ),
            );
        }
        if let Some(m) = storage::unmounted_mount_point(&chosen) {
            return self.refuse(
                LOCAL,
                &format!(
                    "storage: nothing is mounted on {} (a drive not mounted?): mount it, or pick \
                     another folder",
                    m.display()
                ),
            );
        }
        if owned.exists() && !storage::is_ours(&owned) {
            return self.refuse(
                LOCAL,
                &format!(
                    "storage: {} is there already and mmrc did not make it: move it away, or \
                     pick another folder",
                    owned.display()
                ),
            );
        }
        let new_cfg = Config {
            storage: Some(chosen.clone()),
            ..cfg.clone()
        };
        let (from, to) = (places(&cfg), places(&new_cfg));
        // The folder in force already, perhaps by another spelling: the config stays.
        let same_place = cfg
            .storage_dir()
            .is_some_and(|d| storage::resolved(&d) == storage::resolved(&owned));
        let mut all = pending;
        if !same_place && moves(&from, &to) && !all.contains(&from) {
            all.push(from.clone());
        }
        if all.is_empty() && storage::is_ready(&owned) {
            return self.line(LOCAL, "storage: up to date");
        }
        let state_dir = self.paths.dir.clone();
        for f in all.iter().chain([&to]) {
            if let Some(why) = storage::overlap(f, &to, &[&state_dir]) {
                return self.refuse(LOCAL, &format!("storage: {why}: pick another folder"));
            }
        }
        let q = if !same_place {
            format!(
                "keep mmrc's storage in {} (store, target-dir pools, scratch), moving what is \
                 in {}?",
                owned.display(),
                from.folder
                    .clone()
                    .unwrap_or_else(|| state_dir.clone())
                    .display()
            )
        } else if all.is_empty() {
            format!("make mmrc's storage folder {}?", owned.display())
        } else {
            format!("finish moving mmrc's storage into {}?", owned.display())
        };
        match self.go(LOCAL, &q) {
            Go::Run => {}
            Go::Declined => return self.line(LOCAL, "storage: not changed"),
            Go::Planned => return,
        }
        if let Err(e) = make_folder(&chosen).and_then(|()| storage::make_owned(&owned)) {
            return self.refuse(LOCAL, &format!("storage: {e}"));
        }
        // Held from before the config names the new place: a daemon that starts with it
        // waits until the move is over.
        let lock = match storage::migration_lock(&state_dir) {
            Ok(l) => l,
            Err(e) => return self.refuse(LOCAL, &format!("storage: locking: {e}")),
        };
        if !same_place {
            if let Err(e) = storage::set_pending(&state_dir, &all) {
                return self.refuse(LOCAL, &format!("storage: recording the move: {e}"));
            }
            let value = toml_edit::Value::from(chosen_text);
            if let Err(e) = set_config_key(&self.paths.config_file, "storage", value) {
                return self.refuse(
                    LOCAL,
                    &format!("storage: writing {}: {e}", self.paths.config_file.display()),
                );
            }
        }
        self.finish_move(all, &to, &owned);
        drop(lock);
    }

    /// Move each of `all` into `to` (in storage folder `owned`): what finishes is taken off the
    /// pending list; once every store is in place, `owned` is marked ready.
    fn finish_move(&mut self, all: Vec<Places>, to: &Places, owned: &Path) {
        let uncached = if storage::is_ready(owned) {
            ""
        } else {
            " (compiles run uncached meanwhile)"
        };
        for f in all.iter().filter_map(|f| f.folder.as_deref()) {
            self.switch_build_dir(f, owned);
        }
        if !all.is_empty() && !self.stop_daemon() {
            return self.todo(
                LOCAL,
                &format!(
                    "storage: recorded, but the daemon did not stop: run `mmrc stop` while no \
                     build runs, then rerun mmrc setup to finish the move{uncached}"
                ),
            );
        }
        if !all.is_empty() {
            step(LOCAL, "moving storage");
        }
        let mut left = Vec::new();
        let mut failed = false;
        for from in all {
            if failed {
                left.push(from);
                continue;
            }
            if let Some(f) = from.folder.as_deref().filter(|f| !storage::is_ours(f)) {
                self.line(
                    LOCAL,
                    &format!(
                        "storage: the previous storage folder {} is missing (its drive \
                         unplugged?): nothing was moved from it; delete it yourself once you no \
                         longer need what it holds",
                        f.display()
                    ),
                );
                continue;
            }
            match storage::migrate(&from, to, &mut |l| println!("  [{LOCAL}] {l}")) {
                Ok(m) => {
                    let store = match m.store {
                        StoreMove::Nothing => "nothing to move".to_string(),
                        StoreMove::Renamed => "store moved".to_string(),
                        StoreMove::Copied(b) => {
                            format!("store copied ({}) and verified", crate::notice::gib(b))
                        }
                        // `mmrc clean` would empty the store in use too.
                        StoreMove::LeftOld(p) => format!(
                            "a store was there already and is the one in use; the old one is \
                             left at {}: delete that folder yourself once you no longer need it",
                            p.display()
                        ),
                    };
                    self.line(LOCAL, &format!("storage: {} ({store})", owned.display()));
                    if m.pools_busy.is_empty() {
                        if let Some(f) = &from.folder {
                            self.retire_folder(f);
                        }
                    } else {
                        self.line(
                            LOCAL,
                            &format!(
                                "storage: {} pools in use left in {}: rerun mmrc setup when \
                                 their builds end",
                                m.pools_busy.len(),
                                from.pools.display()
                            ),
                        );
                        left.push(from);
                    }
                }
                Err(e) => {
                    failed = true;
                    self.refuse(
                        LOCAL,
                        &format!(
                            "storage: moving to {}: {e}; rerun mmrc setup to finish the \
                             move{uncached}",
                            owned.display()
                        ),
                    );
                    left.push(from);
                }
            }
        }
        if let Err(e) = storage::set_pending(&self.paths.dir, &left) {
            self.todo(LOCAL, &format!("storage: recording the move: {e}"));
        }
        if !failed && let Err(e) = storage::mark_ready(owned) {
            self.refuse(LOCAL, &format!("storage: {}: {e}", owned.display()));
        }
    }

    /// The old storage folder `old`, everything moved out of it: its build dir's cargo config
    /// goes once nothing includes it, then the folder if nothing else is left (what is, said).
    fn retire_folder(&mut self, old: &Path) {
        let file = old.join(storage::BUILD_DIR_FILE);
        let cargo = crate::cargo_config::config_path(&crate::cargo_config::cargo_home(&|k| {
            std::env::var_os(k)
        }));
        if file.exists() && crate::cargo_config::includes(&cargo, &file).is_ok_and(|i| !i) {
            let _ = std::fs::remove_file(&file);
        }
        match storage::retire(old) {
            Ok(left) if left.is_empty() => {}
            Ok(left) => self.line(
                LOCAL,
                &format!(
                    "storage: the old storage folder {} still holds {} (cargo's build files \
                     from before the move, say): delete it yourself when no build uses it",
                    old.display(),
                    left.join(", ")
                ),
            ),
            Err(e) => self.line(LOCAL, &format!("storage: tidying {}: {e}", old.display())),
        }
    }

    /// An include of the old storage folder `old`'s build dir file in
    /// `$CARGO_HOME/config.toml` is switched to the one in `new` (written there), recorded, so
    /// cargo's intermediates follow the storage and uninstall still takes it out.
    fn switch_build_dir(&mut self, old: &Path, new: &Path) {
        use crate::cargo_config::{self as cc, Edit};
        let path = cc::config_path(&cc::cargo_home(&|k| std::env::var_os(k)));
        let (old_file, new_file) = (
            old.join(storage::BUILD_DIR_FILE),
            new.join(storage::BUILD_DIR_FILE),
        );
        let plan = match cc::include_switch_plan(&path, &old_file, &new_file) {
            Ok(p) => p,
            Err(e) => {
                return self.todo(
                    LOCAL,
                    &format!("build dir: fix {} first: {e}", path.display()),
                );
            }
        };
        if plan == Edit::Present {
            return;
        }
        if let Err(e) = storage::build_dir_file(new) {
            return self.todo(LOCAL, &format!("build dir: {}: {e}", new_file.display()));
        }
        let record = record_file(cc::RECORD_FILE);
        match cc::apply_recorded(&path, &[&plan], &record) {
            Ok((_, Ok(()))) => self.line(
                LOCAL,
                &format!(
                    "build dir: moved to {}/build (included from {})",
                    new.display(),
                    path.display()
                ),
            ),
            Ok((_, Err(e))) => self.todo(
                LOCAL,
                &format!("recording what was written in {}: {e}", record.display()),
            ),
            Err(e) => self.todo(
                LOCAL,
                &format!("build dir: writing {}: {e}", path.display()),
            ),
        }
    }

    /// Stop the local daemon and wait until it has let go of its lock: true if none runs now.
    fn stop_daemon(&mut self) -> bool {
        match crate::cli::control(&self.paths.socket, Control::Shutdown) {
            Ok(_) => {}
            Err(e) if crate::cli::no_daemon(&e) => {}
            Err(e) => println!("  [{LOCAL}] stopping the daemon: {e}"),
        }
        crate::daemon::server::wait_daemon_lock_free(&self.paths.dir, STOP_WAIT)
    }

    /// With `--build-dir` (or asked at a terminal), cargo keeps every
    /// workspace's intermediates on the storage drive: `<storage>/cargo-build-dir.toml` is
    /// written and included optionally, through [`crate::cargo_config::INCLUDE_FILE`], from
    /// `$CARGO_HOME/config.toml` (recorded, so uninstall takes it out).
    pub(super) fn local_build_dir(&mut self) {
        use crate::cargo_config::{self as cc, Edit};
        let Some(cfg) = self.loaded_config() else {
            return;
        };
        let path = cc::config_path(&cc::cargo_home(&|k| std::env::var_os(k)));
        // A dry run of `--storage X --build-dir` plans on the folder it would make.
        let planned = self
            .args
            .storage
            .as_deref()
            .filter(|_| self.args.dry_run)
            .and_then(|t| chosen_folder(t, &crate::fsutil::home_dir()))
            .map(|c| storage::owned_in(&c));
        let Some(storage) = planned.clone().or_else(|| cfg.storage_dir()) else {
            if self.args.build_dir {
                self.refuse(
                    LOCAL,
                    "build dir: needs a storage folder (mmrc setup --storage <dir> \
                     --build-dir)",
                );
            }
            return;
        };
        let file = storage.join(storage::BUILD_DIR_FILE);
        let plan = match cc::include_plan(&path, &file) {
            Ok(p) => p,
            Err(e) => {
                return self.refuse(
                    LOCAL,
                    &format!("build dir: fix {} first: {e}", path.display()),
                );
            }
        };
        let text_ok =
            std::fs::read_to_string(&file).is_ok_and(|t| t == storage::build_dir_text(&storage));
        // Included in an earlier setup's way still (its move was declined): opted in all the same.
        let opted_in = plan == Edit::Present
            || (!self.args.build_dir && cc::includes(&path, &file).unwrap_or(false));
        if opted_in && text_ok {
            self.line(LOCAL, "build dir: up to date");
            return self.build_dir_overridden(&path);
        }
        if !self.args.build_dir && plan != Edit::Present {
            let ask = !self.args.yes && !self.args.dry_run && io::stdin().is_terminal();
            if !ask
                || self.answer(&format!(
                    "keep cargo's intermediate files of every workspace on {} too (final \
                     binaries stay in ./target)?",
                    storage.display()
                )) != Some(true)
            {
                return;
            }
        }
        if planned.is_none() && !storage::is_ours(&storage) {
            return self.todo(
                LOCAL,
                &format!(
                    "build dir: {} is missing: plug its drive in",
                    storage.display()
                ),
            );
        }
        if self.args.dry_run {
            let _ = self.go(
                LOCAL,
                &format!("include {} from {}?", file.display(), path.display()),
            );
            return self.build_dir_overridden(&path);
        }
        if let Err(e) = storage::build_dir_file(&storage) {
            return self.refuse(LOCAL, &format!("build dir: {}: {e}", file.display()));
        }
        if plan == Edit::Present {
            self.line(LOCAL, &format!("build dir: {} rewritten", file.display()));
            return self.build_dir_overridden(&path);
        }
        let record = record_file(cc::RECORD_FILE);
        match cc::apply_recorded(&path, &[&plan], &record) {
            Ok((backup, recorded)) => {
                let b = backup.map_or(String::new(), |b| format!(" (backup {})", b.display()));
                self.line(
                    LOCAL,
                    &format!(
                        "build dir: {}/build, included from {}{b}",
                        storage.display(),
                        path.display()
                    ),
                );
                if let Err(e) = recorded {
                    self.todo(
                        LOCAL,
                        &format!("recording what was written in {}: {e}", record.display()),
                    );
                }
                self.build_dir_overridden(&path);
            }
            Err(e) => self.refuse(
                LOCAL,
                &format!("build dir: writing {}: {e}", path.display()),
            ),
        }
    }
}

impl Setup {
    /// What wins over the included build dir file, said as a to-do: a
    /// `build.build-dir` in the including file `path` itself, or `CARGO_BUILD_BUILD_DIR` here.
    fn build_dir_overridden(&mut self, path: &Path) {
        if let Some(v) = crate::cargo_config::own_build_dir(path) {
            self.todo(
                LOCAL,
                &format!(
                    "build dir: {} sets build.build-dir = {v:?} itself, which wins over the \
                     included file: take it out there for the storage folder's build dir to \
                     apply",
                    path.display()
                ),
            );
        }
        if let Some(v) = std::env::var_os("CARGO_BUILD_BUILD_DIR").filter(|v| !v.is_empty()) {
            self.todo(
                LOCAL,
                &format!(
                    "build dir: CARGO_BUILD_BUILD_DIR={} is set, which wins over the included \
                     file: unset it for the storage folder's build dir to apply",
                    Path::new(&v).display()
                ),
            );
        }
    }
}

/// Make `dir` (its parent exists), private to the user: mode 0700.
fn make_folder(dir: &Path) -> io::Result<()> {
    use crate::sys::fs::DirBuilderExt;
    if dir.is_dir() {
        return Ok(());
    }
    std::fs::DirBuilder::new().mode(0o700).create(dir)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// `storage` is set at the top of the config, before any table; a second set replaces
    /// it in place; comments and other keys stay.
    #[test]
    fn storage_key_set_at_the_top() {
        let td = tempfile::tempdir().unwrap();
        let p = td.path().join("c.toml");
        std::fs::write(&p, "# mine\ncores = 4\n").unwrap();
        set_config_key(&p, "storage", "/mnt/a".into()).unwrap();
        let t = std::fs::read_to_string(&p).unwrap();
        let c: Config = toml::from_str(&t).unwrap();
        assert_eq!(c.storage.as_deref(), Some(Path::new("/mnt/a")));
        assert!(t.starts_with("# mine\n"), "{t}");
        set_config_key(&p, "storage", "/mnt/b".into()).unwrap();
        let t = std::fs::read_to_string(&p).unwrap();
        assert_eq!(t.matches("storage").count(), 1, "{t}");
        assert!(t.contains("storage = \"/mnt/b\""), "{t}");
    }
}
