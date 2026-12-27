//! How workspace crates build: `off` (cargo's dev profile without incremental, every unit
//! cached), or `cache-first`: a workspace unit is looked up in the cache first and used on a
//! hit; on a miss it compiles here with incremental on (`-C incremental=<profile
//! dir>/incremental`, which mmrc adds) and its result is not stored. Cargo's profile keeps
//! `incremental = false` either way, so a unit's key is the same in both modes.
//!
//! The mode comes from, first to last: the build's `MMRC_INCREMENTAL`, the choice for the
//! deepest directory that holds the build (`mmrc incremental <mode> --dir <path>`), this
//! machine's choice (`mmrc incremental <mode>`), the config's `incremental`, the default.
//! The choices are kept in the state dir ([`crate::choices`]); never in a repository.

use crate::choices::Choice;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::path::{Path, PathBuf};

/// How workspace crates build.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Mode {
    /// Without incremental: every unit is cached and shared.
    #[default]
    Off,
    /// The cache first; on a miss an incremental compile here, not stored.
    CacheFirst,
}

impl Mode {
    pub fn as_str(self) -> &'static str {
        match self {
            Mode::Off => "off",
            Mode::CacheFirst => "cache-first",
        }
    }
}

impl Choice for Mode {
    const FILE: &'static str = "incremental.json";
    const ENV: &'static str = "MMRC_INCREMENTAL";
    const NAME: &'static str = "incremental";

    /// `off` or `cache-first`.
    fn parse(s: &str) -> Result<Mode, String> {
        match s.trim() {
            "off" => Ok(Mode::Off),
            "cache-first" => Ok(Mode::CacheFirst),
            _ => Err(format!("{s:?}: give cache-first, off or default")),
        }
    }

    fn explain(&self) -> String {
        match self {
            Mode::Off => {
                "workspace crates build without incremental and every unit is cached and shared"
            }
            Mode::CacheFirst => {
                "each workspace unit is looked up in the cache first. A miss compiles here with \
                 incremental on (fast edits) and is not stored"
            }
        }
        .into()
    }
}

impl fmt::Display for Mode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// This machine's choices.
pub type Book = crate::choices::Choices<Mode>;

/// Where a compile writing to `out_dir` (lexical, absolute) in target dir `target` keeps its
/// incremental state, as cargo would: `<profile dir>/incremental`, the profile dir being
/// `<target>/<profile>` or `<target>/<triple>/<profile>`, whichever is followed by a `deps`,
/// `build` or `examples` dir on the way to `out_dir`. `None` for an output dir outside that
/// layout.
pub fn dir_for(out_dir: &Path, target: &Path) -> Option<PathBuf> {
    let rel: Vec<_> = out_dir.strip_prefix(target).ok()?.components().collect();
    let kind = |c: &std::path::Component<'_>| {
        matches!(c.as_os_str().to_str(), Some("deps" | "build" | "examples"))
    };
    let at = (1..=2).find(|&i| rel.get(i).is_some_and(kind))?;
    let mut dir = target.to_path_buf();
    dir.extend(&rel[..at]);
    Some(dir.join("incremental"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::choices::{Live, Source};

    const FILE: &str = Mode::FILE;

    #[test]
    fn modes_parse_and_print() {
        assert_eq!(Mode::parse("cache-first"), Ok(Mode::CacheFirst));
        assert_eq!(Mode::parse("off"), Ok(Mode::Off));
        assert!(Mode::parse("on").is_err());
        assert_eq!(Mode::CacheFirst.to_string(), "cache-first");
        let c: crate::config::Config = toml::from_str("incremental = \"cache-first\"\n").unwrap();
        assert_eq!(c.incremental, Some(Mode::CacheFirst));
        assert!(toml::from_str::<crate::config::Config>("incremental = true\n").is_err());
    }

    #[test]
    fn the_build_then_the_deepest_dir_then_the_machine_then_the_config() {
        let mut b = Book::default();
        let here = [PathBuf::from("/work/app/sub")];
        assert_eq!(b.resolve(None, &here, None), (Mode::Off, Source::Default));
        assert_eq!(
            b.resolve(None, &here, Some(Mode::CacheFirst)),
            (Mode::CacheFirst, Source::Config)
        );
        b.set(None, Mode::CacheFirst);
        assert_eq!(
            b.resolve(None, &here, Some(Mode::Off)),
            (Mode::CacheFirst, Source::Machine)
        );
        b.set(Some(Path::new("/work")), Mode::Off);
        b.set(Some(Path::new("/work/app")), Mode::CacheFirst);
        b.set(Some(Path::new("/work/other")), Mode::Off);
        assert_eq!(
            b.resolve(None, &here, None),
            (Mode::CacheFirst, Source::Dir("/work/app".into()))
        );
        assert_eq!(
            b.resolve(None, &[PathBuf::from("/work/x")], None),
            (Mode::Off, Source::Dir("/work".into()))
        );
        assert_eq!(
            b.resolve(Some("off"), &here, None),
            (Mode::Off, Source::Env)
        );
        // A value the build gives that means nothing is no choice.
        assert_eq!(
            b.resolve(Some("fast"), &here, None).1,
            Source::Dir("/work/app".into())
        );
        assert!(b.remove(Some(Path::new("/work/app"))));
        assert!(!b.remove(Some(Path::new("/work/app"))));
        assert_eq!(
            b.resolve(None, &here, None),
            (Mode::Off, Source::Dir("/work".into()))
        );
        assert!(b.remove(None));
        assert_eq!(b.machine, None);
    }

    #[test]
    fn the_file_is_read_again_when_it_changes() {
        let d = tempfile::tempdir().unwrap();
        let live = Live::<Mode>::open(d.path());
        assert_eq!(live.book(), Book::default());
        let mut b = Book::default();
        b.set(Some(Path::new("/w")), Mode::CacheFirst);
        b.save(&d.path().join(FILE)).unwrap();
        assert_eq!(live.book(), b);
        b.set(None, Mode::Off);
        b.save(&d.path().join(FILE)).unwrap();
        assert_eq!(live.book(), b);
        std::fs::write(d.path().join(FILE), "not json").unwrap();
        assert_eq!(live.book(), Book::default());
    }

    #[test]
    fn incremental_dirs_follow_cargo_layouts() {
        let t = Path::new("/t");
        let dir = |o: &str| dir_for(Path::new(o), t);
        // The classic layout.
        assert_eq!(dir("/t/debug/deps"), Some("/t/debug/incremental".into()));
        assert_eq!(
            dir("/t/debug/build/app-0123"),
            Some("/t/debug/incremental".into())
        );
        assert_eq!(
            dir("/t/debug/examples"),
            Some("/t/debug/incremental".into())
        );
        // A cross target's.
        assert_eq!(
            dir("/t/aarch64-apple-darwin/debug/deps"),
            Some("/t/aarch64-apple-darwin/debug/incremental".into())
        );
        // Cargo 1.100's build-dir layout.
        assert_eq!(
            dir("/t/debug/build/app/9ea4f621a986ace1/out"),
            Some("/t/debug/incremental".into())
        );
        // Outside the layout.
        assert_eq!(dir("/t/debug"), None);
        assert_eq!(dir("/t"), None);
        assert_eq!(dir("/elsewhere/deps"), None);
        assert_eq!(dir("/t/deps"), None);
        // A package named like a layout dir.
        assert_eq!(
            dir("/t/debug/build/deps/9ea4f621a986ace1/out"),
            Some("/t/debug/incremental".into())
        );
    }
}
