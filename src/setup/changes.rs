//! What setup changed on this machine besides cargo's config, which has a record of its own
//! ([`crate::cargo_config::RECORD_FILE`]): how each file it added lines to was, so
//! `mmrc uninstall` puts it back exactly, and the steps an uninstall leaves (Homebrew's,
//! rustup's, cargo's and the system's package manager's), so it can name them with the commands
//! that undo them.

use std::io;
use std::path::{Path, PathBuf};

/// `<records dir>/<FILE>` ([`super::records_dir`]).
const FILE: &str = "setup-changes.toml";

/// The record.
#[derive(Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Changes {
    /// Setup turned on systemd's lingering for this user.
    #[serde(default)]
    pub linger: bool,
    #[serde(default)]
    file: Vec<FileWas>,
    #[serde(default)]
    step: Vec<Step>,
}

/// A file setup added lines to, as it was.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct FileWas {
    path: PathBuf,
    /// It was not there.
    pub created: bool,
    /// What setup put between its text and setup's lines, as it did not end in a newline or a
    /// blank line.
    pub joined: String,
}

/// A step setup ran that uninstall does not undo.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Step {
    /// What it ran or did.
    pub did: String,
    /// The command (or the words) that undo it.
    pub undo: String,
}

fn file() -> PathBuf {
    super::record_file(FILE)
}

impl Changes {
    /// The record of this machine (none: empty). One that can't be parsed is set aside only
    /// with `set_aside` (not on a dry run).
    pub(crate) fn load(set_aside: bool) -> Changes {
        crate::cargo_config::load_or_set_aside(&file(), set_aside).unwrap_or_default()
    }

    /// Change the record with `f`. Best effort: without it an uninstall is less exact, and
    /// names less.
    pub(crate) fn note(f: impl FnOnce(&mut Changes)) {
        let mut c = Changes::load(true);
        f(&mut c);
        if let Err(e) = c.save() {
            tracing::warn!("recording what setup changed: {e}");
        }
    }

    fn save(&self) -> io::Result<()> {
        let text = toml::to_string(self).map_err(io::Error::other)?;
        crate::cargo_config::replace(&file(), &text)
    }

    /// `path` held `text` (`None`: no such file) before setup added its lines after `joined`.
    pub(crate) fn file_was(&mut self, path: &Path, text: Option<&str>, joined: &str) {
        self.file.retain(|f| f.path != path);
        self.file.push(FileWas {
            path: path.to_path_buf(),
            created: text.is_none(),
            joined: joined.to_string(),
        });
    }

    /// How `path` was before setup's lines, if setup recorded it.
    pub(crate) fn was(&self, path: &Path) -> Option<&FileWas> {
        self.file.iter().find(|f| f.path == path)
    }

    /// Setup ran `argv`; `default` is rustup's default toolchain before. Kept if uninstall
    /// should name it ([`undo_of`]).
    pub(crate) fn ran(&mut self, argv: &[String], default: Option<&str>) {
        if let Some(undo) = undo_of(argv, default) {
            self.did(&format!("`{}`", argv.join(" ")), &format!("`{undo}`"));
        }
    }

    /// Setup did `did`, which `undo` undoes.
    pub(crate) fn did(&mut self, did: &str, undo: &str) {
        let step = Step {
            did: did.to_string(),
            undo: undo.to_string(),
        };
        self.step.retain(|s| *s != step);
        self.step.push(step);
    }

    /// The steps, the last first: the order to undo them in.
    pub(crate) fn steps(&self) -> impl Iterator<Item = &Step> {
        self.step.iter().rev()
    }

    /// The record removed: an uninstall is done with it.
    pub(crate) fn forget() {
        let _ = std::fs::remove_file(file());
    }
}

/// The command that undoes `argv`, a change setup made with rustup or Homebrew; `default` was
/// rustup's default toolchain before it. `None`: nothing to undo.
fn undo_of(argv: &[String], default: Option<&str>) -> Option<String> {
    let a: Vec<&str> = argv.iter().map(String::as_str).collect();
    match a.as_slice() {
        ["brew", "install", f] => Some(format!("brew uninstall {f}")),
        ["brew", "uninstall", f] => Some(format!("brew install {f}")),
        ["brew", "link", "--force", f] => Some(format!("brew unlink {f}")),
        ["rustup", "toolchain", "install", t, ..] => {
            Some(format!("rustup toolchain uninstall {t}"))
        }
        ["rustup", "default", _] => default.map(|d| format!("rustup default {d}")),
        ["rustup", "target", "add", "--toolchain", t, targets @ ..] => Some(format!(
            "rustup target remove --toolchain {t} {}",
            targets.join(" ")
        )),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_step_has_the_command_that_undoes_it() {
        let undo = |s: &str, d: Option<&str>| {
            let argv: Vec<String> = s.split(' ').map(String::from).collect();
            undo_of(&argv, d)
        };
        for (did, want) in [
            ("brew install rustup", "brew uninstall rustup"),
            ("brew uninstall rust", "brew install rust"),
            ("brew link --force rustup", "brew unlink rustup"),
            (
                "rustup toolchain install 1.95.0 --profile minimal",
                "rustup toolchain uninstall 1.95.0",
            ),
            (
                "rustup target add --toolchain stable a b",
                "rustup target remove --toolchain stable a b",
            ),
        ] {
            assert_eq!(undo(did, None).as_deref(), Some(want));
        }
        assert_eq!(
            undo("rustup default 1.95.0", Some("nightly")).as_deref(),
            Some("rustup default nightly")
        );
        assert_eq!(undo("rustup default 1.95.0", None), None, "there was none");
        assert_eq!(undo("brew update", None), None);
    }

    /// The last step is undone first, and a file recorded again is as it was the last time.
    #[test]
    fn steps_come_back_last_first() {
        let mut c = Changes::default();
        c.did("a", "undo a");
        c.did("b", "undo b");
        c.did("a", "undo a");
        let undo: Vec<&str> = c.steps().map(|s| s.undo.as_str()).collect();
        assert_eq!(undo, ["undo a", "undo b"]);
        let p = Path::new("/x/profile");
        c.file_was(p, None, "");
        c.file_was(p, Some("x"), "\n");
        let was = c.was(p).unwrap();
        assert!(!was.created && was.joined == "\n");
        assert!(c.was(Path::new("/y")).is_none());
        let text = toml::to_string(&c).unwrap();
        assert_eq!(toml::from_str::<Changes>(&text).unwrap(), c);
    }
}
