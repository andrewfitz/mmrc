//! `mmrc incremental` ([`crate::incremental`]) and `mmrc dev` ([`crate::dev`]): how builds go
//! here and per directory. Each shows the mode for the current directory, sets one (`mmrc
//! <name> <mode> [--dir <path>]`) and removes one (`mmrc <name> default`). What follows them
//! reads the choices again when they change.

use crate::choices::{Choice, Choices, Source};
use crate::placement::rule;
use std::path::{Path, PathBuf};

/// What the command was asked.
#[derive(Debug, PartialEq, Eq)]
enum Ask<M> {
    Show {
        json: bool,
    },
    /// Choose a mode for this directory (`None`: this machine).
    Set {
        dir: Option<PathBuf>,
        mode: M,
    },
    /// Remove the choice for this directory (`None`: this machine's), or every choice.
    Default {
        dir: Option<PathBuf>,
        all: bool,
    },
}

/// `mmrc <name> <rest>`, `cwd` the current directory. The words that are no option are the mode.
fn parse<M: Choice>(rest: &[String], cwd: &Path) -> Result<Ask<M>, String> {
    let (mut json, mut all) = (false, false);
    let mut dir: Option<PathBuf> = None;
    let mut words: Vec<&str> = Vec::new();
    let mut it = rest.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--json" => json = true,
            "--all" => all = true,
            "--dir" => {
                let v = it.next().ok_or("--dir needs a value")?;
                dir = Some(rule::canonical(Path::new(v), cwd));
            }
            f if f.starts_with('-') => return Err(format!("unknown option {f}")),
            v => words.push(v),
        }
    }
    match words.as_slice() {
        [] if dir.is_none() && !all => Ok(Ask::Show { json }),
        [] => Err("--dir and --all go with a mode or `default`".into()),
        _ if json => Err("--json goes alone".into()),
        ["default"] if all && dir.is_some() => Err("give --dir <path> or --all".into()),
        ["default"] => Ok(Ask::Default { dir, all }),
        _ if all => Err("--all goes with `default`".into()),
        words => Ok(Ask::Set {
            dir,
            mode: M::parse(&words.join(" "))?,
        }),
    }
}

/// `mmrc <name> <rest>`; `config`: the config's mode, for a choice that has one.
pub(super) fn main<M: Choice>(
    rest: &[String],
    config: fn(&crate::config::Config) -> Option<M>,
) -> anyhow::Result<i32> {
    let name = M::NAME;
    let cwd = std::env::current_dir().unwrap_or_default();
    let ask = match parse::<M>(rest, &cwd) {
        Ok(a) => a,
        Err(e) => {
            return super::usage_error(&format!("mmrc {name}: {e}\n{}", super::usage_of(name)));
        }
    };
    let paths = crate::config::paths();
    let file = paths.dir.join(M::FILE);
    let mut book = match Choices::<M>::load(&file) {
        Ok(b) => b,
        Err(e) if matches!(ask, Ask::Show { .. }) => {
            eprintln!("mmrc {name}: the choices cannot be read ({e}): none is in force");
            Choices::default()
        }
        Err(e) => anyhow::bail!("the choices cannot be read ({e}). Fix or remove that file"),
    };
    match ask {
        Ask::Show { json } => {
            let config = config(&crate::config::Config::load_or_last_good(&paths).0);
            let env = std::env::var(M::ENV).ok();
            if let Some(Err(e)) = env.as_deref().map(M::parse) {
                eprintln!("mmrc {name}: {} is ignored: {e}", M::ENV);
            }
            let here = [rule::canonical(&cwd, &cwd)];
            let (mode, source) = book.resolve(env.as_deref(), &here, config.clone());
            if json {
                let v = serde_json::json!({
                    "mode": mode,
                    "source": source,
                    "choices": book,
                    "config": config,
                });
                println!("{}", serde_json::to_string_pretty(&v)?);
            } else {
                print!(
                    "{}{}",
                    show(&book, mode, &source, config),
                    M::more(&paths.dir)
                );
            }
            Ok(0)
        }
        Ask::Set { dir, mode } => {
            book.set(dir.as_deref(), mode.clone());
            save(&paths, &book)?;
            let what = match &dir {
                Some(d) => format!("builds under {}", d.display()),
                None => "this machine's builds".into(),
            };
            println!("{mode} for {what}: {}.", mode.explain());
            Ok(0)
        }
        Ask::Default { dir, all } => {
            let had = if all {
                let had = book != Choices::default();
                book = Choices::default();
                had
            } else {
                book.remove(dir.as_deref())
            };
            if had {
                save(&paths, &book)?;
            }
            let what = match (&dir, all) {
                (_, true) => "every choice".to_string(),
                (Some(d), _) => format!("the choice for {}", d.display()),
                (None, _) => "this machine's choice".into(),
            };
            match had {
                true => println!("removed {what}"),
                false => println!("nothing to remove: {what} was not set"),
            }
            Ok(0)
        }
    }
}

/// Write `book` to the state dir, made there as the daemon makes it (this user's alone, and
/// marked for `mmrc uninstall --purge`) when it is not there yet.
fn save<M: Choice>(paths: &crate::config::Paths, book: &Choices<M>) -> std::io::Result<()> {
    crate::config::create_state_dir(&paths.dir)?;
    book.save(&paths.dir.join(M::FILE))
}

/// What the bare command prints: the mode here and why, then every choice.
fn show<M: Choice>(book: &Choices<M>, mode: M, source: &Source, config: Option<M>) -> String {
    let mut out = format!(
        "here: {mode} ({})\n  {}\n",
        source.describe::<M>(),
        mode.explain()
    );
    out.push_str(&format!(
        "this machine: {}\n",
        match (&book.machine, config) {
            (Some(m), _) => m.to_string(),
            (None, Some(m)) => format!("{m} (config)"),
            (None, None) => format!("{} (default)", M::default()),
        }
    ));
    for d in &book.dirs {
        out.push_str(&format!("{}: {}\n", d.dir.display(), d.mode));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::incremental::{Book, Mode};

    fn p(args: &[&str]) -> Result<Ask<Mode>, String> {
        let rest: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        parse(&rest, Path::new("/nonexistent-cwd"))
    }

    #[test]
    fn parses_shows_sets_and_removes() {
        assert_eq!(p(&[]), Ok(Ask::Show { json: false }));
        assert_eq!(p(&["--json"]), Ok(Ask::Show { json: true }));
        assert_eq!(
            p(&["cache-first"]),
            Ok(Ask::Set {
                dir: None,
                mode: Mode::CacheFirst
            })
        );
        assert_eq!(
            p(&["off", "--dir", "sub"]),
            Ok(Ask::Set {
                dir: Some("/nonexistent-cwd/sub".into()),
                mode: Mode::Off
            })
        );
        assert_eq!(
            p(&["default", "--all"]),
            Ok(Ask::Default {
                dir: None,
                all: true
            })
        );
        assert_eq!(
            p(&["default"]),
            Ok(Ask::Default {
                dir: None,
                all: false
            })
        );
        for bad in [
            &["on"][..],
            &["cache-first", "--all"],
            &["default", "--all", "--dir", "x"],
            &["--dir", "x"],
            &["off", "--json"],
            &["off", "extra"],
            &["--fast"],
        ] {
            assert!(p(bad).is_err(), "{bad:?}");
        }
    }

    /// A choice made before any daemon ran makes the state dir as the daemon does.
    #[test]
    fn a_first_choice_makes_the_state_dir() {
        let d = tempfile::tempdir().unwrap();
        let paths = crate::test_util::paths_in(&d.path().join("state"), "d.sock");
        let mut b = Book::default();
        b.set(None, Mode::CacheFirst);
        save(&paths, &b).unwrap();
        assert_eq!(Book::load(&paths.dir.join(Mode::FILE)), Ok(b));
        assert!(paths.dir.join(crate::config::STATE_MARKER).exists());
    }

    #[test]
    fn shows_the_mode_here_and_every_choice() {
        let mut b = Book::default();
        b.set(Some(Path::new("/work/app")), Mode::CacheFirst);
        let s = show(&b, Mode::CacheFirst, &Source::Dir("/work/app".into()), None);
        assert_eq!(
            s,
            format!(
                "here: cache-first (the choice for /work/app)\n  {}\nthis machine: off \
                 (default)\n/work/app: cache-first\n",
                Mode::CacheFirst.explain()
            )
        );
        let s = show(
            &Book::default(),
            Mode::CacheFirst,
            &Source::Config,
            Some(Mode::CacheFirst),
        );
        assert!(s.contains("this machine: cache-first (config)"), "{s}");
    }
}
