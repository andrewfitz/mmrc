//! What the user chose for this machine and for single directories, in a file of the state dir:
//! how workspace crates build ([`crate::incremental`]), how fast development builds are
//! ([`crate::dev`]). A build's own variable wins, then the deepest directory that holds the
//! build, then the machine, then the config, then the default. Never kept in a repository.

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

/// What is chosen, and how it is named to the user.
pub trait Choice:
    Clone + Default + PartialEq + std::fmt::Debug + std::fmt::Display + Serialize + DeserializeOwned
{
    /// The choices' file in the state dir.
    const FILE: &'static str;
    /// The variable of a build that overrides every choice.
    const ENV: &'static str;
    /// The command that shows and sets it (`mmrc <NAME>`), and the config's key where it has one.
    const NAME: &'static str;

    /// The choice `s` names; `Err` says what is wrong with it.
    fn parse(s: &str) -> Result<Self, String>;

    /// What it does, in a sentence.
    fn explain(&self) -> String;

    /// What `mmrc <NAME>` shows below the choices, from state dir `dir`: whole lines.
    fn more(_dir: &std::path::Path) -> String {
        String::new()
    }
}

/// The mode chosen for the builds under `dir`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct DirChoice<M> {
    pub dir: PathBuf,
    pub mode: M,
}

/// Every choice of this machine: what [`Choice::FILE`] holds.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(bound = "M: Choice")]
pub struct Choices<M> {
    #[serde(default)]
    pub machine: Option<M>,
    #[serde(default = "Vec::new")]
    pub dirs: Vec<DirChoice<M>>,
    /// The machine's choice before the one it has: what a switch goes back to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<M>,
}

/// Where a build's mode came from.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    /// The build's variable ([`Choice::ENV`]).
    Env,
    /// The choice for this directory.
    Dir(PathBuf),
    /// This machine's choice.
    Machine,
    /// The config.
    Config,
    /// Nothing chose: the default.
    Default,
}

impl Source {
    /// In a few words: `the choice for /work/app`, `the default`.
    pub fn describe<M: Choice>(&self) -> String {
        match self {
            Source::Env => format!("{} of this build", M::ENV),
            Source::Dir(d) => format!("the choice for {}", d.display()),
            Source::Machine => "this machine's choice".into(),
            Source::Config => format!("the config's `{}`", M::NAME),
            Source::Default => "the default".into(),
        }
    }
}

impl<M> Default for Choices<M> {
    fn default() -> Self {
        Choices {
            machine: None,
            dirs: Vec::new(),
            before: None,
        }
    }
}

impl<M: Choice> Choices<M> {
    /// The choices kept at `path`: none if there is no file; `Err` with why if it can't be
    /// read.
    pub fn load(path: &Path) -> Result<Choices<M>, String> {
        match std::fs::read(path) {
            Ok(b) => serde_json::from_slice(&b).map_err(|e| format!("{}: {e}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Choices::default()),
            Err(e) => Err(format!("{}: {e}", path.display())),
        }
    }

    /// Write the choices to `path` (aside, then renamed into place).
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        let text = serde_json::to_vec_pretty(self).map_err(std::io::Error::other)?;
        crate::daemon::ingest::write_atomic(path, &text, 0o644)
    }

    /// Choose `mode` for `dir` (`None`: this machine).
    pub fn set(&mut self, dir: Option<&Path>, mode: M) {
        match dir {
            None => {
                if self.machine.as_ref() != Some(&mode) {
                    self.before = self.machine.replace(mode);
                }
            }
            Some(dir) => {
                self.dirs.retain(|d| d.dir != dir);
                self.dirs.push(DirChoice {
                    dir: dir.to_path_buf(),
                    mode,
                });
                self.dirs.sort_by(|a, b| a.dir.cmp(&b.dir));
            }
        }
    }

    /// Remove the choice for `dir` (`None`: this machine's): whether there was one.
    pub fn remove(&mut self, dir: Option<&Path>) -> bool {
        match dir {
            None => self.machine.take().is_some(),
            Some(dir) => {
                let before = self.dirs.len();
                self.dirs.retain(|d| d.dir != dir);
                self.dirs.len() != before
            }
        }
    }

    /// The choice of the deepest directory that holds one of `dirs` (canonical), with that
    /// directory.
    pub fn for_dirs(&self, dirs: &[PathBuf]) -> Option<&DirChoice<M>> {
        self.dirs
            .iter()
            .filter(|d| dirs.iter().any(|p| p.starts_with(&d.dir)))
            .max_by_key(|d| d.dir.components().count())
    }

    /// The mode of a build with `env_mode` (its [`Choice::ENV`]) in `dirs`, `config` the
    /// config's, and where it came from.
    pub fn resolve(
        &self,
        env_mode: Option<&str>,
        dirs: &[PathBuf],
        config: Option<M>,
    ) -> (M, Source) {
        if let Some(m) = env_mode.and_then(|s| M::parse(s).ok()) {
            return (m, Source::Env);
        }
        if let Some(d) = self.for_dirs(dirs) {
            return (d.mode.clone(), Source::Dir(d.dir.clone()));
        }
        if let Some(m) = self.machine.clone() {
            return (m, Source::Machine);
        }
        match config {
            Some(m) => (m, Source::Config),
            None => (M::default(), Source::Default),
        }
    }
}

/// The choices as the daemon follows them: read again when the file changes.
#[derive(Debug)]
pub struct Live<M> {
    path: PathBuf,
    /// The file's stamp when last read, and what it held.
    seen: Mutex<(Option<Stamp>, Choices<M>)>,
}

/// A file's modification time and length.
type Stamp = (SystemTime, u64);

impl<M: Choice> Live<M> {
    /// The choices kept in state dir `dir`.
    pub fn open(dir: &Path) -> Live<M> {
        Live {
            path: dir.join(M::FILE),
            seen: Mutex::new((None, Choices::default())),
        }
    }

    /// The choices now: the file is read again when its time or length changed. One that
    /// can't be read counts as no choice.
    pub fn book(&self) -> Choices<M> {
        let stamp = std::fs::metadata(&self.path)
            .ok()
            .and_then(|m| Some((m.modified().ok()?, m.len())));
        let mut seen = self.seen.lock().unwrap_or_else(|p| p.into_inner());
        if seen.0 != stamp {
            let book = match Choices::load(&self.path) {
                Ok(b) => b,
                Err(e) => {
                    crate::log::limited(M::FILE, |n| {
                        tracing::warn!("{} choices: {e}{}", M::NAME, crate::log::more(n))
                    });
                    Choices::default()
                }
            };
            *seen = (stamp, book);
        }
        seen.1.clone()
    }
}
