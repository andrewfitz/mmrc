//! Actions on a machine, done by its own daemon: the same code on macOS and
//! Linux. Config changes go through a backed-up edit of the config file and a reload
//! (`cores` and `serve_slots` reload without a restart). Every action is logged on
//! this machine with the machine that issued it.

use super::Action;
use super::switches::Which;
use crate::daemon::state::State;
use std::path::{Path, PathBuf};

/// What the serve switch turned on comes to: the config or a placement rule may still hold
/// serving off.
fn serving_now(state: &State) -> String {
    let held = if !state.cfg().serve_peers() {
        "the config's serve_peers = false still keeps it off (remove that line)".to_string()
    } else if let Some(until) = state.placement.holds_serving() {
        format!(
            "a placement rule keeps this machine free{} (mmrc send auto ends it)",
            until.map_or_else(String::new, |t| format!(" until {}", super::view::clock(t)))
        )
    } else {
        return "serving peers' jobs".into();
    };
    format!("the serve switch is on, but {held}")
}

/// Choose `mode` for this machine's development builds.
fn dev(state: &State, mode: &str) -> Result<String, String> {
    use crate::choices::Choice;
    let file = state.paths.dir.join(crate::dev::Mode::FILE);
    let mut book = crate::dev::Book::load(&file)?;
    let mode = match mode {
        "on" => book.fast(),
        m => crate::dev::Mode::parse(m)?,
    };
    let said = mode.explain();
    book.set(None, mode);
    book.save(&file)
        .map_err(|e| format!("saving the choice: {e}"))?;
    Ok(match book.dirs.len() {
        0 => said,
        n => format!("{said} ({n} directories there keep their own choice)"),
    })
}

/// Do `action` here, issued by machine `by` from `from` there (the command or UI and its
/// pid). `Ok`: what happened; `Err`: why not.
pub fn apply(state: &State, action: &Action, by: &str, from: &str) -> Result<String, String> {
    tracing::info!("farm: {by} asked for {} ({from})", action.describe());
    let farm = &state.farm;
    let res = match action {
        Action::Serve(on) => farm
            .switches
            .set(Which::Serve, *on, by)
            .map(|()| {
                if *on {
                    serving_now(state)
                } else {
                    "serve off: the jobs running finish, no new ones (persists)".to_string()
                }
            })
            .map_err(|e| format!("saving the switch: {e}")),
        Action::Send(on) => farm
            .switches
            .set(Which::Send, *on, by)
            .map(|()| {
                state.peers.wake_waiting();
                if *on {
                    "sending work to peers".to_string()
                } else {
                    "send off: this machine's work stays here (persists)".to_string()
                }
            })
            .map_err(|e| format!("saving the switch: {e}")),
        Action::Cancel(id) => {
            if farm.cancel(*id) {
                Ok(format!(
                    "cancelled job {id}: the machine it came from compiles it itself"
                ))
            } else {
                Err(format!(
                    "no job {id} here (only jobs served for other machines can be cancelled. A \
                     compile of a build running here never is)"
                ))
            }
        }
        Action::Slots { cores, serve_slots } => {
            if cores.is_none() && serve_slots.is_none() {
                return Err("slots: give cores and/or serve_slots".into());
            }
            if *cores == Some(0) || *serve_slots == Some(0) {
                return Err("slots: at least 1".into());
            }
            edit_config(&state.paths.config_file, |doc| {
                if let Some(c) = cores {
                    set_top(doc, "cores", i64::from(*c));
                }
                if let Some(s) = serve_slots {
                    set_top(doc, "serve_slots", i64::from(*s));
                }
                Ok(())
            })
            .and_then(|b| reloaded(state, b))
            .map(|t| format!("{}: {t}", action.describe()))
        }
        Action::Peer { host, enabled } => {
            let key = state.membership.view().find(host)?.key;
            let hex = crate::net::identity::hex(&key);
            state.membership.set_local(|l| {
                if *enabled {
                    l.disabled.remove(&hex);
                } else {
                    l.disabled.insert(hex);
                }
            });
            Ok(action.describe())
        }
        Action::Dev(mode) => dev(state, mode),
        Action::Reload => match crate::daemon::control::reload(state) {
            None => Ok("config reloaded".into()),
            Some(e) => Err(format!("config not reloaded: {e}")),
        },
        Action::Tidy => {
            state.janitor.tidy();
            Ok("tidy pass started".into())
        }
        Action::Install => {
            let (own, rest): (Vec<_>, Vec<_>) = (crate::extras::missing().into_iter())
                .filter(|e| !state.cfg().skip_tools.iter().any(|s| s == e.name))
                .partition(|e| e.by_itself());
            if !own.is_empty() {
                crate::daemon::server::install_extras(state, true);
            }
            Ok(installing(&own, &rest))
        }
        Action::Tools { names, without } => crate::buildtools::asked(state, names, *without),
        Action::ClearCache => clear_cache(state),
        Action::Restart => {
            // The daemon starts the one that takes over itself, whatever started it; one
            // inside another program has no binary of its own to start.
            use crate::protocol::StartedBy;
            let by = state.started_by.get().copied();
            let ends = state.ends.lock().unwrap_or_else(|p| p.into_inner()).clone();
            match (by.unwrap_or(StartedBy::InProcess), ends) {
                (StartedBy::InProcess, _) => {
                    Err("this daemon runs inside another program: restart it there".into())
                }
                (_, Some(tx)) => {
                    // Answered first.
                    let _ = std::thread::Builder::new()
                        .name("mmrc-farm-restart".into())
                        .spawn(move || {
                            std::thread::sleep(std::time::Duration::from_millis(300));
                            let _ = tx.send(crate::daemon::state::End::Handoff);
                        });
                    Ok(
                        "restarting: a new daemon takes over, and this one ends once its \
                        compiles do"
                            .into(),
                    )
                }
                (_, None) => Err("this daemon is not serving".into()),
            }
        }
    };
    match &res {
        Ok(t) => tracing::info!("farm: {} by {by} ({from}): {t}", action.describe()),
        Err(e) => tracing::warn!("farm: {} by {by} ({from}) not done: {e}", action.describe()),
    }
    res
}

/// After a config edit (`backup`: the copy of the old file): reload, and say so.
fn reloaded(state: &State, backup: Option<PathBuf>) -> Result<String, String> {
    let b = backup.map_or(String::new(), |b| format!(" (backup {})", b.display()));
    match crate::daemon::control::reload(state) {
        None => Ok(format!("config edited and reloaded{b}")),
        Some(e) => Err(format!("config edited{b}, but the reload failed: {e}")),
    }
}

/// What [`Action::Install`] says: `own` it installs, `rest` needs someone at the machine.
fn installing(own: &[crate::extras::Extra], rest: &[crate::extras::Extra]) -> String {
    let names = |v: &[crate::extras::Extra]| -> String {
        v.iter().map(|e| e.name).collect::<Vec<_>>().join(", ")
    };
    let mut out = match own {
        [] => "nothing is missing".to_string(),
        v => format!("installing {} (its log says how it went)", names(v)),
    };
    if !rest.is_empty() {
        if own.is_empty() {
            out = "nothing it can install alone".into();
        }
        out.push_str(&format!(". Run `mmrc install` there for {}", names(rest)));
    }
    out
}

/// [`clear_cache`] answers after this long at the latest, before who asked gives up
/// ([`super::serve::REQUEST_TIMEOUT`]): deleting a large store's files takes minutes.
const CLEAR_ANSWER: std::time::Duration = std::time::Duration::from_secs(150);

/// The part of clearing a cache that is left once its stores are empty.
type Clearing = Box<dyn FnOnce(&crate::store::Cleared) + Send>;

/// Empty every store of this machine, while compiles go on using them: one the daemon has open
/// is empty at once ([`crate::store::Store::set_aside`]), and its old files are deleted then. What
/// can't be deleted holds up nothing else.
fn clear_cache(state: &State) -> Result<String, String> {
    use crate::store;
    let cleared = std::sync::Arc::new(store::Cleared::default());
    let open = state.stores.open_stores();
    let mut work: Vec<Clearing> = Vec::new();
    for root in crate::daemon::stores::all_roots(&state.cfg()) {
        if let Some(t) = state.stores.hung(&root) {
            let e = std::io::Error::other(format!("its drive has not answered for {t:?}"));
            cleared.fail(&root, &e);
            continue;
        }
        match open.iter().find(|s| s.root() == root) {
            None => work.push(Box::new(move |c| store::clean_root(&root, c))),
            Some(s) => match s.set_aside() {
                Ok(aside) => work.push(Box::new(move |c| store::remove_aside(&aside, c))),
                Err(e) => {
                    tracing::info!("clearing {} file by file: {e}", root.display());
                    let s = s.clone();
                    work.push(Box::new(move |c| s.clear_each(c)));
                }
            },
        }
    }
    let (tx, rx) = std::sync::mpsc::channel::<()>();
    let theirs = cleared.clone();
    let delete = move || {
        for w in work {
            w(&theirs);
        }
        tracing::info!("clear cache: freed {}", super::bytes(theirs.freed()));
        drop(tx);
    };
    std::thread::Builder::new()
        .name("mmrc-clear".into())
        .spawn(delete)
        .map_err(|e| format!("starting a thread to delete the files: {e}"))?;
    let over = rx.recv_timeout(CLEAR_ANSWER) != Err(std::sync::mpsc::RecvTimeoutError::Timeout);
    let freed = super::bytes(cleared.freed());
    let mut said = if over {
        format!("cache cleared: freed {freed}")
    } else {
        format!("cache cleared: freed {freed} so far, the rest is still being deleted")
    };
    if let Some(why) = cleared.failures() {
        said = format!("{said}. {why}");
        if cleared.freed() == 0 {
            return Err(said);
        }
    }
    Ok(said)
}

pub fn set_top(doc: &mut toml_edit::DocumentMut, key: &str, v: impl Into<toml_edit::Value>) {
    let v = v.into();
    match doc.get_mut(key).and_then(toml_edit::Item::as_value_mut) {
        Some(old) => {
            let decor = old.decor().clone();
            *old = v;
            *old.decor_mut() = decor;
        }
        None => {
            // At the top, before any table: no table's key.
            doc.insert(key, toml_edit::Item::Value(v));
            if let Some(mut k) = doc.key_mut(key) {
                k.leaf_decor_mut().set_prefix("");
            }
        }
    }
}

/// Edit the config file at `path` with `f`, keeping everything else as written: the result must
/// load, the old file is backed up next to it, and the new one replaces it (behind a symlink,
/// keeping its mode). Returns the backup (none for a file that did not exist).
pub fn edit_config(
    path: &Path,
    f: impl FnOnce(&mut toml_edit::DocumentMut) -> Result<(), String>,
) -> Result<Option<PathBuf>, String> {
    // Read, edited and replaced by one at a time, or one of two edits would be lost.
    static EDITING: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _one = EDITING.lock().unwrap_or_else(|p| p.into_inner());
    let old = match std::fs::read_to_string(path) {
        Ok(t) => Some(t),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(format!("reading {}: {e}", path.display())),
    };
    let mut doc = old
        .as_deref()
        .unwrap_or("")
        .parse::<toml_edit::DocumentMut>()
        .map_err(|e| format!("{}: {e}", path.display()))?;
    f(&mut doc)?;
    let new = doc.to_string();
    toml::from_str::<crate::config::Config>(&new)
        .map_err(|e| format!("the edited config would not load: {e}"))?;
    let backup = match &old {
        Some(t) => Some(
            crate::cargo_config::backup(path, t)
                .map_err(|e| format!("backing up {}: {e}", path.display()))?,
        ),
        None => None,
    };
    crate::cargo_config::replace(path, &new)
        .map_err(|e| format!("writing {}: {e}", path.display()))?;
    Ok(backup)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Edits at once all land.
    #[test]
    fn config_edits_at_once_lose_none() {
        let td = tempfile::tempdir().unwrap();
        let p = td.path().join("config.toml");
        std::fs::write(&p, "# mine\n").unwrap();
        let keys = [
            "cores",
            "serve_slots",
            "cache_size_gb",
            "remote_max_ship_mb",
        ];
        std::thread::scope(|s| {
            for k in keys {
                let p = &p;
                s.spawn(move || {
                    edit_config(p, |d| {
                        std::thread::sleep(std::time::Duration::from_millis(20));
                        set_top(d, k, 3);
                        Ok(())
                    })
                    .unwrap();
                });
            }
        });
        let t = std::fs::read_to_string(&p).unwrap();
        for k in keys {
            assert!(t.contains(&format!("{k} = 3")), "{k} is lost: {t}");
        }
    }

    /// Serving switched on while something else keeps it off: the answer says what does and
    /// how to end that.
    #[test]
    fn serve_on_says_what_still_holds_it() {
        let state = |c: crate::config::Config| {
            let td = tempfile::tempdir().unwrap();
            let paths = crate::config::Paths {
                dir: td.path().join("state"),
                socket: td.path().join("state/d.sock"),
                config_file: td.path().join("none.toml"),
            };
            let opts = crate::daemon::server::Options::for_paths(&paths);
            (State::new(&paths, c, opts), td)
        };
        let on = |s: &State| apply(s, &Action::Serve(true), "me", "test").unwrap();
        let (s, _d) = state(crate::config::Config::default());
        assert_eq!(on(&s), "serving peers' jobs");
        let (s, _d) = state(crate::config::Config {
            serve_peers: Some(false),
            ..Default::default()
        });
        assert!(on(&s).contains("serve_peers = false"), "{}", on(&s));
        let (s, _d) = state(crate::config::Config::default());
        let _ = s.placement.change(|b, now| {
            b.machine = Some(crate::placement::rule::Rule {
                choice: crate::placement::rule::Choice::Selected {
                    machines: vec![crate::placement::rule::Pick {
                        id: "x".into(),
                        name: "studio".into(),
                    }],
                    here: false,
                },
                until: None,
                keep_serving: false,
                set_at: now,
                id: 1,
            });
        });
        assert!(on(&s).contains("mmrc send auto"), "{}", on(&s));
    }

    #[test]
    fn config_edits_keep_the_file_and_back_it_up() {
        let td = tempfile::tempdir().unwrap();
        let p = td.path().join("config.toml");
        std::fs::write(&p, "# mine\ncores = 4 # four\n").unwrap();
        let b = edit_config(&p, |d| {
            set_top(d, "cores", 6);
            set_top(d, "serve_slots", 2);
            Ok(())
        })
        .unwrap()
        .unwrap();
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(
            text.starts_with("# mine\ncores = 6 # four\nserve_slots = 2\n"),
            "{text}"
        );
        assert!(std::fs::read_to_string(b).unwrap().contains("cores = 4"));
        let c: crate::config::Config = toml::from_str(&text).unwrap();
        assert_eq!(c.serve_slots, Some(2));
        // An edit that would not load changes nothing.
        assert!(
            edit_config(&p, |d| {
                d.insert("cores", toml_edit::value("many"));
                Ok(())
            })
            .is_err()
        );
        assert_eq!(std::fs::read_to_string(&p).unwrap(), text);
    }
}
