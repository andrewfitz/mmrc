//! What `mmrc setup` set up on this machine, brought up to date by a newer mmrc on its own:
//! the first time the service's daemon runs a new build ([`on_new_build`]), so a machine
//! upgraded by the farm or by `cargo install` needs no `mmrc setup` run by hand.
//!
//! Only what an earlier setup set up and the user agreed to, and never a question:
//! - cargo's config file, if setup's record has it: mmrc's wrapper and `build.rustc` follow
//!   this binary, keys this setup writes that the earlier one did not are added
//!   (`build.rustc`, the include), and a `build.jobs` setup wrote is taken out, as is
//!   `build.rustc` where rustc is not rustup's ([`cc::rustc_plan`]). A
//!   key setup wrote that the user took out since stays out; another tool's value
//!   (a conflict) stays. An include an earlier setup wrote as tables, on which a cargo before
//!   1.93 fails, is put right even without a record. The file is backed up and the record kept,
//!   as setup does.
//! - the links of the cargo shim, if the shim is set up: missing ones made, mmrc's own
//!   moved to this binary; the rustc link `build.rustc` names.
//! - an earlier agent pointer in an agent's instructions file, exactly as an earlier version
//!   wrote it ([`super::earlier_pointer`]), replaced by the current one
//!   ([`super::with_pointer_updated`]), after a backup.

use crate::activation as act;
use crate::cargo_config::{self as cc, Edit};
use std::path::{Path, PathBuf};

/// Where setup's pieces are on this machine.
pub(crate) struct Place {
    /// The home dir, under which the agents' instruction files are.
    pub home: PathBuf,
    pub cargo_home: PathBuf,
    /// Setup's record of the cargo config files it wrote ([`cc::RECORD_FILE`]).
    pub record: PathBuf,
    /// The daemon's [`cc::JOBS_FILE`].
    pub jobs_file: PathBuf,
    /// This mmrc, the binary the service runs.
    pub mmrc: PathBuf,
    /// The cargo shim's dir ([`act::bin_dir`]).
    pub bin_dir: PathBuf,
    /// The rustc link `build.rustc` names ([`crate::rustc_entry::link_path`]).
    pub rustc_link: PathBuf,
    /// Whether cargo's rustc is rustup's, as [`cc::rustc_plan`] takes it.
    pub rustup: Option<bool>,
}

/// Whether the rustc cargo runs here is rustup's, as far as a daemon sees it, whose `PATH` is
/// not the user's: `None` if both rustup's toolchains and another rustc are there, or neither.
fn rustup_here() -> Option<bool> {
    let getenv = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty());
    let rustup_home = getenv("RUSTUP_HOME")
        .map_or_else(|| crate::fsutil::home_dir().join(".rustup"), PathBuf::from);
    let installed = super::candidates(&super::brew_prefixes(), &rustup_home);
    let toolchains = rustup_home.join("toolchains");
    let rustups = installed.iter().any(|(r, _)| r.starts_with(&toolchains));
    let others = installed.iter().any(|(r, _)| !r.starts_with(&toolchains))
        || crate::rustc_entry::from_rustup(&|k| getenv(k)) == Some(false);
    (rustups != others).then_some(rustups)
}

impl Place {
    /// This machine's, for the binary `mmrc` and the daemon's state dir `state_dir`.
    pub(crate) fn here(mmrc: PathBuf, state_dir: &Path) -> Place {
        Place {
            home: crate::fsutil::home_dir(),
            cargo_home: cc::cargo_home(&|k| std::env::var_os(k)),
            record: super::record_file(cc::RECORD_FILE),
            jobs_file: state_dir.join(cc::JOBS_FILE),
            mmrc,
            bin_dir: act::bin_dir(),
            rustc_link: crate::rustc_entry::link_path(),
            rustup: rustup_here(),
        }
    }
}

/// `<state dir>/<STAMP>`: the build that last brought setup's pieces up to date.
pub(crate) const STAMP: &str = "setup-build";

/// [`refresh`] once per build: unless `state_dir`'s stamp names `build` already. What it did
/// is logged; the stamp is written after, unless something failed: the next start tries again.
pub(crate) fn on_new_build(state_dir: &Path, build: &str, place: impl FnOnce() -> Place) {
    let stamp = state_dir.join(STAMP);
    if std::fs::read_to_string(&stamp).is_ok_and(|s| s.trim() == build) {
        return;
    }
    let done = refresh(&place());
    for l in &done.lines {
        tracing::info!("setup's pieces, for build {build}: {l}");
    }
    if done.failed {
        return;
    }
    if let Err(e) = std::fs::write(&stamp, format!("{build}\n")) {
        tracing::warn!("writing {}: {e}", stamp.display());
    }
}

/// How often the service's daemon looks for its installed binary, and how many times in a row
/// it must be missing to be uninstalled rather than being replaced: a minute.
const LOOK_EVERY: std::time::Duration = std::time::Duration::from_secs(15);
const GONE_LOOKS: u32 = 4;

/// Waits until the binary at `p` was uninstalled (`cargo uninstall mmrc` before `mmrc
/// uninstall`), then takes setup's settings out of cargo's config ([`release_cargo`]), as every
/// compile would fail, a `cargo install mmrc` included. Returns once it has. Run on a thread of
/// its own by the service's daemon, which outlives its binary.
pub(crate) fn watch_uninstalled(p: &Place) {
    let mut gone = 0;
    while gone < GONE_LOOKS {
        std::thread::sleep(LOOK_EVERY);
        gone = if uninstalled(p) { gone + 1 } else { 0 };
    }
    let lines = release_cargo(p);
    if lines.is_empty() {
        return;
    }
    for l in &lines {
        tracing::warn!("{} is gone: {l}", p.mmrc.display());
    }
    let body = "Its settings were taken out of cargo's config, so cargo builds without it. \
                Installed it again? Run mmrc setup.";
    if let Err(e) = crate::sys::notify("mmrc was uninstalled", body) {
        tracing::info!("no notification: {e}");
    }
}

/// Whether the binary at `p` is gone and cargo's config still names a mmrc that is not there.
/// With its dir gone too (a link's: the dir it points into) it is on a volume not mounted:
/// nothing was uninstalled.
fn uninstalled(p: &Place) -> bool {
    let missing = |f: &Path| {
        let dir = f.parent().unwrap_or(f);
        let file = std::fs::read_link(f).map_or_else(|_| f.to_path_buf(), |to| dir.join(to));
        std::fs::metadata(f).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
            && file.parent().is_some_and(Path::is_dir)
    };
    missing(&p.mmrc)
        && cc::configured_wrapper(&p.cargo_home)
            .is_some_and(|w| crate::sys::fs::is_program_named(&w, "mmrc") && missing(&w))
}

/// Setup's keys taken out of the cargo config files it wrote, the values before put back
/// ([`cc::plan_undo`]): what was done, a line each.
fn release_cargo(p: &Place) -> Vec<String> {
    let undos = match cc::plan_undo(&p.record, &p.cargo_home, true) {
        Ok(u) => u,
        Err(e) => return vec![format!("cargo config: {e}")],
    };
    (undos.iter())
        .map(|u| match cc::undo(u, &p.record) {
            Ok(_) => format!("cargo config {}: {}", u.path.display(), u.lines.join(", ")),
            Err(e) => format!("cargo config {}: {e}", u.path.display()),
        })
        .collect()
}

/// What [`refresh`] did.
#[derive(Debug, Default)]
pub(crate) struct Done {
    /// What changed, and what could not be, a line each.
    lines: Vec<String>,
    /// Something could not be changed.
    failed: bool,
}

impl Done {
    fn push(&mut self, line: String) {
        self.lines.push(line);
    }

    fn fail(&mut self, line: String) {
        self.lines.push(line);
        self.failed = true;
    }
}

/// Bring setup's pieces at `p` up to date (see the module doc).
pub(crate) fn refresh(p: &Place) -> Done {
    let mut out = Done::default();
    // A binary in a target dir is never what cargo is pointed at (`cargo clean` deletes it).
    if super::build_output_dir(&p.mmrc).is_none() {
        cargo_config(p, &mut out);
    }
    links(p, &mut out);
    agent_pointers(p, &mut out);
    out
}

/// The cargo config part of [`refresh`].
fn cargo_config(p: &Place, out: &mut Done) {
    let path = cc::config_path(&p.cargo_home);
    let shown = path.display();
    let recorded_keys = match cc::recorded_keys(&p.record, &path) {
        Ok(k) => k,
        Err(e) => return out.fail(format!("cargo config: reading setup's record: {e}")),
    };
    // Without a record (lost with a state dir, say) only an include of mmrc's is put right.
    let set_up = recorded_keys.is_some();
    let keys = recorded_keys.unwrap_or_default();
    let planned = cc::plan(&path, &p.mmrc, &p.record, &p.jobs_file)
        .and_then(|plan| Ok((plan, cc::rustc_plan(&path, &p.rustc_link, p.rustup)?)));
    let (plan, rustc) = match planned {
        Ok(x) => x,
        Err(e) => return out.fail(format!("cargo config: reading {shown}: {e}")),
    };
    let recorded = |key: &str| keys.iter().any(|k| k == key);
    let wanted = |e: &Edit| match e {
        // An earlier setup's form of it stops an older cargo, and a file it names that is not
        // there stops a newer one: always put right.
        Edit::Include { named, .. } => *named || (set_up && !recorded(cc::INCLUDE)),
        _ if !set_up => false,
        Edit::Remove { .. } => true,
        // A mmrc's wrapper or rustc link follows this binary; any other key setup writes is
        // added only if it never wrote it (else the user took it out).
        Edit::Set { key, from, .. } => {
            !recorded(key) || (from.is_some() && (*key == cc::WRAPPER || *key == cc::RUSTC))
        }
        Edit::Present | Edit::Conflict { .. } => false,
    };
    let mut chosen: Vec<&Edit> = plan
        .edits()
        .into_iter()
        .chain([&rustc])
        .filter(|e| wanted(e))
        .collect();
    // The rustc link is made before the config names it; one the config names already is put
    // right.
    let names_link = set_up
        && matches!(rustc, Edit::Present)
        && cc::configured_rustc(&p.cargo_home).is_some()
        && cc::foreign_rustc(&path).is_none();
    if (chosen.iter().any(|e| std::ptr::eq(*e, &rustc)) || names_link)
        && !act::link_is(&p.rustc_link, &p.mmrc)
    {
        match act::ensure_link(&p.rustc_link, &p.mmrc) {
            Ok(()) => out.push(format!(
                "linked {} -> {}",
                p.rustc_link.display(),
                p.mmrc.display()
            )),
            Err(e) => {
                out.fail(format!("linking {}: {e}", p.rustc_link.display()));
                chosen.retain(|e| !std::ptr::eq(*e, &rustc));
            }
        }
    }
    if chosen.is_empty() {
        return;
    }
    let lines: Vec<String> = chosen.iter().map(|e| super::edit_line(e)).collect();
    let applied = if set_up {
        cc::apply_recorded(&path, &chosen, &p.record)
    } else {
        cc::apply(&path, &chosen).map(|backup| (backup, Ok(())))
    };
    match applied {
        Ok((backup, recorded)) => {
            let b = backup.map_or(String::new(), |b| format!(" (backup {})", b.display()));
            out.push(format!("cargo config {shown}: {}{b}", lines.join(", ")));
            if let Err(e) = recorded {
                out.fail(format!("cargo config: writing setup's record: {e}"));
            }
        }
        Err(e) => out.fail(format!("cargo config: writing {shown}: {e}")),
    }
}

/// The links part of [`refresh`]: with the cargo shim set up (its link is mmrc's), each of the
/// shim's links that is missing is made, and each that is mmrc's but not this binary's is
/// moved to it. Anything else there is left alone.
fn links(p: &Place, out: &mut Done) {
    let shim = act::link_in(&p.bin_dir, act::CARGO_LINK);
    if !act::is_mmrc_link(&shim) {
        return;
    }
    for name in [
        act::CARGO_LINK,
        crate::cli::rustdoc::RUSTDOC_LINK,
        act::MMRC_LINK,
    ] {
        let l = act::link_in(&p.bin_dir, name);
        let missing = std::fs::symlink_metadata(&l).is_err();
        let stale = act::is_mmrc_link(&l) && !act::command_is(&l, &p.mmrc);
        if !(missing || stale) {
            continue;
        }
        match act::ensure_link(&l, &p.mmrc) {
            Ok(()) => out.push(format!("linked {} -> {}", l.display(), p.mmrc.display())),
            Err(e) => out.fail(format!("linking {}: {e}", l.display())),
        }
    }
}

/// The agent pointer part of [`refresh`].
fn agent_pointers(p: &Place, out: &mut Done) {
    for md in super::agent_instruction_files(&p.home) {
        let Ok(text) = std::fs::read_to_string(&md) else {
            continue;
        };
        let Some((updated, old)) = super::with_pointer_updated(&text) else {
            continue;
        };
        if !super::earlier_pointer(&old) {
            continue;
        }
        let written = cc::backup(&md, &text).and_then(|b| {
            cc::replace(&md, &updated)
                .map(|()| b.clone())
                .inspect_err(|_| {
                    // Not one more backup of an unchanged file at each try.
                    if std::fs::read_to_string(&md).is_ok_and(|now| now == text) {
                        let _ = std::fs::remove_file(&b);
                    }
                })
        });
        match written {
            Ok(b) => out.push(format!(
                "agent instructions: pointer updated in {} (backup {})",
                md.display(),
                b.display()
            )),
            Err(e) => out.fail(format!(
                "agent instructions: updating {}: {e}",
                md.display()
            )),
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// A machine an earlier setup set up (a wrapper at another path, a `build.jobs` of its
    /// own, no `build.rustc`, no `mmrc-rustdoc` link, an earlier agent pointer) is brought up
    /// to date once, without touching the user's own settings, lines or files.
    #[test]
    fn refresh_brings_an_earlier_setup_up_to_date() {
        let d = tempfile::tempdir().unwrap();
        let home = d.path().join("home");
        let old = d.path().join("old/mmrc");
        let new = d.path().join("new/mmrc");
        for b in [&old, &new] {
            std::fs::create_dir_all(b.parent().unwrap()).unwrap();
            std::fs::write(b, "").unwrap();
        }
        let p = Place {
            home: home.clone(),
            cargo_home: home.join(".cargo"),
            record: d.path().join("records").join(cc::RECORD_FILE),
            jobs_file: d.path().join("state").join(cc::JOBS_FILE),
            mmrc: new.clone(),
            bin_dir: home.join(".mmrc/bin"),
            rustc_link: home.join(".mmrc/libexec/rustc"),
            rustup: Some(true),
        };
        // The earlier setup: its writes, recorded.
        let config = p.cargo_home.join("config.toml");
        std::fs::create_dir_all(&p.cargo_home).unwrap();
        std::fs::write(&config, "[net]\ngit-fetch-with-cli = true\n").unwrap();
        let set = |key: &'static str, to: &str| Edit::Set {
            key,
            from: None,
            to: to.into(),
        };
        let earlier = [
            set(cc::WRAPPER, &old.display().to_string()),
            set(cc::INCREMENTAL, "false"),
            set(cc::JOBS, "9"),
        ];
        let (_, recorded) =
            cc::apply_recorded(&config, &earlier.iter().collect::<Vec<_>>(), &p.record).unwrap();
        recorded.unwrap();
        // The user took incremental out since.
        let text = std::fs::read_to_string(&config).unwrap();
        std::fs::write(&config, text.replace("incremental = false\n", "")).unwrap();
        std::fs::create_dir_all(&p.bin_dir).unwrap();
        std::os::unix::fs::symlink(&old, p.bin_dir.join("cargo")).unwrap();
        std::os::unix::fs::symlink("/elsewhere/mine", p.bin_dir.join("mmrc")).unwrap();
        let md = home.join(".claude/CLAUDE.md");
        std::fs::create_dir_all(md.parent().unwrap()).unwrap();
        let pointer = "## mmrc\nRust builds on this machine go through mmrc, a shared compile \
                       cache; `mmrc:` lines in cargo output say what a build waits on and what \
                       to do.\nRun `mmrc agents` once for the rules (don't cancel waiting builds \
                       or `cargo clean` around it), and `mmrc status --here` to check a build.\n";
        std::fs::write(&md, format!("# mine\n\n{pointer}- my rule\n")).unwrap();
        // A second name of the file as it is: a write in place would change it too.
        let md_was = home.join("md-was");
        std::fs::hard_link(&md, &md_was).unwrap();
        // Edited since: the user's own words now.
        let own = home.join(".codex/AGENTS.md");
        std::fs::create_dir_all(own.parent().unwrap()).unwrap();
        let edited = format!("{pointer}Ask me before a release build.\n");
        std::fs::write(&own, &edited).unwrap();

        let lines = refresh(&p).lines;
        let t: toml::Table = toml::from_str(&std::fs::read_to_string(&config).unwrap()).unwrap();
        let build = &t["build"];
        assert_eq!(
            build["rustc-wrapper"].as_str(),
            Some(&*new.display().to_string())
        );
        assert_eq!(
            build["rustc"].as_str(),
            Some(&*p.rustc_link.display().to_string())
        );
        assert!(build.get("jobs").is_none(), "{t}");
        assert!(
            t.get("profile")
                .and_then(|p| p.get("dev"))
                .and_then(|d| d.get("incremental"))
                .is_none(),
            "the user's removal stays: {t}"
        );
        assert_eq!(t["net"]["git-fetch-with-cli"].as_bool(), Some(true));
        assert_eq!(t["include"][0].as_str(), cc::include_file(&config).to_str());
        assert!(cc::includes(&config, &p.jobs_file).unwrap());
        assert_eq!(std::fs::read_link(&p.rustc_link).unwrap(), new);
        assert_eq!(std::fs::read_link(p.bin_dir.join("cargo")).unwrap(), new);
        assert_eq!(
            std::fs::read_link(p.bin_dir.join("mmrc-rustdoc")).unwrap(),
            new
        );
        assert_eq!(
            std::fs::read_link(p.bin_dir.join("mmrc")).unwrap(),
            Path::new("/elsewhere/mine"),
            "not mmrc's: left alone"
        );
        let after = std::fs::read_to_string(&md).unwrap();
        assert_eq!(
            after,
            format!("# mine\n\n{}- my rule\n", super::super::AGENT_POINTER)
        );
        assert!(lines.iter().any(|l| l.contains("backup")), "{lines:?}");
        assert_eq!(
            std::fs::read_to_string(&md_was).unwrap(),
            format!("# mine\n\n{pointer}- my rule\n"),
            "replaced whole, never emptied first"
        );
        assert_eq!(std::fs::read_to_string(&own).unwrap(), edited);

        // Up to date: a second run changes nothing.
        let before = std::fs::read_to_string(&config).unwrap();
        assert_eq!(refresh(&p).lines, Vec::<String>::new());
        assert_eq!(std::fs::read_to_string(&config).unwrap(), before);

        // The table a later setup wrote, on which a cargo before 1.93 fails: replaced, though
        // setup wrote an include before, and even with its record gone. Taken out by the user,
        // it stays out.
        let ours = t["include"][0].to_string();
        let line = before.lines().find(|l| l.starts_with("include")).unwrap();
        let without = before.replace(&format!("{line}\n"), "");
        for lost in [false, true] {
            if lost {
                std::fs::remove_file(&p.record).unwrap();
            }
            std::fs::write(&config, &without).unwrap();
            assert_eq!(refresh(&p).lines, Vec::<String>::new());
            assert_eq!(std::fs::read_to_string(&config).unwrap(), without);
            let table = format!(
                "{{ path = \"{}\", optional = true }}",
                p.jobs_file.display()
            );
            std::fs::write(&config, before.replace(&ours, &table)).unwrap();
            std::fs::remove_file(cc::include_file(&config)).unwrap();
            let lines = refresh(&p).lines;
            assert_eq!(lines.len(), 1, "{lines:?}");
            assert_eq!(std::fs::read_to_string(&config).unwrap(), before);
            assert!(cc::includes(&config, &p.jobs_file).unwrap());
            assert_eq!(p.record.exists(), !lost);
        }
    }

    /// A machine setup never set up is left as it is: a cargo config of the user's own, no
    /// shim, no pointer.
    #[test]
    fn refresh_leaves_what_setup_never_did() {
        let d = tempfile::tempdir().unwrap();
        let home = d.path().join("home");
        let mmrc = d.path().join("new/mmrc");
        std::fs::create_dir_all(mmrc.parent().unwrap()).unwrap();
        std::fs::write(&mmrc, "").unwrap();
        let p = Place {
            home: home.clone(),
            cargo_home: home.join(".cargo"),
            record: d.path().join("records").join(cc::RECORD_FILE),
            jobs_file: d.path().join("state").join(cc::JOBS_FILE),
            mmrc,
            bin_dir: home.join(".mmrc/bin"),
            rustc_link: home.join(".mmrc/libexec/rustc"),
            rustup: Some(true),
        };
        let config = p.cargo_home.join("config.toml");
        std::fs::create_dir_all(&p.cargo_home).unwrap();
        let mine = "[build]\njobs = 4\nrustc-wrapper = \"/x/mmrc\"\n";
        std::fs::write(&config, mine).unwrap();
        let md = home.join(".claude/CLAUDE.md");
        std::fs::create_dir_all(md.parent().unwrap()).unwrap();
        std::fs::write(&md, "# mine\n").unwrap();
        assert_eq!(refresh(&p).lines, Vec::<String>::new());
        assert_eq!(std::fs::read_to_string(&config).unwrap(), mine);
        assert!(!p.bin_dir.exists());
        assert!(!p.rustc_link.exists());
        assert_eq!(std::fs::read_to_string(&md).unwrap(), "# mine\n");
    }

    /// With mmrc's binary uninstalled, cargo's config is as it was before setup, so builds run
    /// again. A binary that is there, a volume that is not mounted, or a config that names
    /// another mmrc change nothing.
    #[test]
    fn an_uninstalled_binary_leaves_cargos_config() {
        let d = tempfile::tempdir().unwrap();
        let home = d.path().join("home");
        let mmrc = d.path().join("bin/mmrc");
        std::fs::create_dir_all(mmrc.parent().unwrap()).unwrap();
        std::fs::write(&mmrc, "").unwrap();
        let p = Place {
            home: home.clone(),
            cargo_home: home.join(".cargo"),
            record: d.path().join("records").join(cc::RECORD_FILE),
            jobs_file: d.path().join("state").join(cc::JOBS_FILE),
            mmrc: mmrc.clone(),
            bin_dir: home.join(".mmrc/bin"),
            rustc_link: home.join(".mmrc/libexec/rustc"),
            rustup: Some(true),
        };
        let config = p.cargo_home.join("config.toml");
        std::fs::create_dir_all(&p.cargo_home).unwrap();
        let mine = "[build]\nrustc-wrapper = \"sccache\"\n";
        std::fs::write(&config, mine).unwrap();
        let set = |key: &'static str, to: &str| Edit::Set {
            key,
            from: None,
            to: to.into(),
        };
        let edits = [
            set(cc::WRAPPER, &mmrc.display().to_string()),
            set(cc::INCREMENTAL, "false"),
        ];
        let (_, recorded) =
            cc::apply_recorded(&config, &edits.iter().collect::<Vec<_>>(), &p.record).unwrap();
        recorded.unwrap();
        assert!(!uninstalled(&p), "it is there");
        std::fs::rename(d.path().join("bin"), d.path().join("away")).unwrap();
        assert!(!uninstalled(&p), "its dir is gone too");
        std::os::unix::fs::symlink("/no-such-volume/bin/mmrc", d.path().join("link")).unwrap();
        std::fs::create_dir(d.path().join("bin")).unwrap();
        std::fs::rename(d.path().join("link"), &mmrc).unwrap();
        assert!(!uninstalled(&p), "a link into a volume that is gone");
        std::fs::remove_file(&mmrc).unwrap();
        std::fs::remove_dir(d.path().join("bin")).unwrap();
        std::fs::rename(d.path().join("away"), d.path().join("bin")).unwrap();
        std::fs::remove_file(&mmrc).unwrap();
        assert!(uninstalled(&p));
        let other = d.path().join("other/mmrc");
        std::fs::create_dir_all(other.parent().unwrap()).unwrap();
        std::fs::write(&other, "").unwrap();
        let ours = std::fs::read_to_string(&config).unwrap();
        let theirs = ours.replace(&mmrc.display().to_string(), &other.display().to_string());
        std::fs::write(&config, theirs).unwrap();
        assert!(!uninstalled(&p), "cargo runs another mmrc");
        std::fs::write(&config, ours).unwrap();

        assert_eq!(release_cargo(&p).len(), 1);
        assert_eq!(std::fs::read_to_string(&config).unwrap(), mine);
        assert!(!uninstalled(&p));
        assert_eq!(release_cargo(&p), Vec::<String>::new());
    }

    /// The stamp: once per build.
    #[test]
    fn once_per_build() {
        let d = tempfile::tempdir().unwrap();
        let mut runs = 0;
        let place = || Place {
            home: d.path().join("h"),
            cargo_home: d.path().join("h/.cargo"),
            record: d.path().join("r.toml"),
            jobs_file: d.path().join("j.toml"),
            mmrc: d.path().join("mmrc"),
            bin_dir: d.path().join("h/.mmrc/bin"),
            rustc_link: d.path().join("h/.mmrc/libexec/rustc"),
            rustup: None,
        };
        for build in ["b1", "b1", "b2"] {
            on_new_build(d.path(), build, || {
                runs += 1;
                place()
            });
        }
        assert_eq!(runs, 2);
    }

    /// A link that could not be made is tried again at the next start of the same build.
    #[test]
    fn a_failed_refresh_is_tried_again() {
        let d = tempfile::tempdir().unwrap();
        let mmrc = d.path().join("new/mmrc");
        let old = d.path().join("old/mmrc");
        for m in [&mmrc, &old] {
            std::fs::create_dir_all(m.parent().unwrap()).unwrap();
            std::fs::write(m, "").unwrap();
        }
        let bin_dir = d.path().join("h/.mmrc/bin");
        let shim = act::link_in(&bin_dir, act::CARGO_LINK);
        act::ensure_link(&shim, &old).unwrap();
        let start = || {
            on_new_build(d.path(), "b", || Place {
                home: d.path().join("h"),
                cargo_home: d.path().join("h/.cargo"),
                record: d.path().join("r.toml"),
                jobs_file: d.path().join("j.toml"),
                mmrc: mmrc.clone(),
                bin_dir: bin_dir.clone(),
                rustc_link: d.path().join("h/.mmrc/libexec/rustc"),
                rustup: None,
            })
        };
        // A dir where the link is made before it is moved into place: making it fails.
        let name = shim.file_name().unwrap().to_string_lossy().into_owned();
        let block = bin_dir.join(format!(".{name}.mmrc-tmp-{}", std::process::id()));
        std::fs::create_dir(&block).unwrap();
        start();
        assert!(act::link_is(&shim, &old));
        assert!(!d.path().join(STAMP).exists(), "recorded as done");
        std::fs::remove_dir(&block).unwrap();
        start();
        assert!(act::link_is(&shim, &mmrc), "not tried again");
        assert!(d.path().join(STAMP).exists());
    }
}
