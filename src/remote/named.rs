//! The files a source names itself: what an `include_str!`, `include_bytes!`, `include!` or
//! `#[path = "…"]` with a literal reads, or the dir it reads from, where a macro gives the rest
//! (`include_str!(concat!("../data/", $file))`). A unit with no manifest yet (or one whose
//! source changed since) says so nowhere else, and one outside its package dir would be missing
//! on a peer.

use crate::Digest;
use crate::hashcache::HashCache;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

/// What a source names.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Named {
    /// Appended to `CARGO_MANIFEST_DIR` (`concat!(env!("CARGO_MANIFEST_DIR"), "/…")`); else
    /// from the source's own dir.
    in_package: bool,
    /// Only the dir is known: any file in it may be read.
    dir: bool,
    path: String,
}

/// Sources remembered at most (beyond, the memory of them starts over).
const KEPT: usize = 100_000;

/// The files `source` names, and the dirs (true) it reads files of, each as rustc spells it
/// (joined to the source's dir, or to `package`, its `CARGO_MANIFEST_DIR`), whether or not they
/// exist. The source is read once per content.
pub fn named_by(source: &Path, package: Option<&Path>, hc: &HashCache) -> Vec<(PathBuf, bool)> {
    type Seen = HashMap<Digest, Arc<[Named]>>;
    static SEEN: OnceLock<Mutex<Seen>> = OnceLock::new();
    let Ok(digest) = hc.hash_file(source) else {
        return Vec::new();
    };
    let seen = || {
        let seen = SEEN.get_or_init(Mutex::default);
        seen.lock().unwrap_or_else(|p| p.into_inner())
    };
    let known = seen().get(&digest).cloned();
    let named = match known {
        Some(n) => n,
        None => {
            let Ok(text) = std::fs::read(source) else {
                return Vec::new();
            };
            let named: Arc<[Named]> = names_in(&String::from_utf8_lossy(&text)).into();
            // Of the content that was hashed: a source written since is looked at again.
            if *blake3::hash(&text).as_bytes() == digest {
                let mut seen = seen();
                if seen.len() >= KEPT {
                    seen.clear();
                }
                seen.insert(digest, named.clone());
            }
            named
        }
    };
    (named.iter())
        .filter_map(|n| {
            if !n.in_package {
                return Some((source.parent()?.join(&n.path), n.dir));
            }
            let mut p = package?.as_os_str().to_owned();
            p.push(&n.path);
            Some((PathBuf::from(p), n.dir))
        })
        .collect()
}

/// What `text` names. Text alone is looked at: one in a comment or behind a `cfg` counts too.
fn names_in(text: &str) -> Vec<Named> {
    let mut out: Vec<Named> = Vec::new();
    let mut add = |n: Named| {
        if !out.contains(&n) {
            out.push(n);
        }
    };
    for (at, word) in text.match_indices("include") {
        let rest = &text[at + word.len()..];
        let rest = (rest.strip_prefix("_str"))
            .or_else(|| rest.strip_prefix("_bytes"))
            .unwrap_or(rest);
        let Some(rest) = rest.trim_start().strip_prefix('!') else {
            continue;
        };
        let Some(arg) = rest.trim_start().strip_prefix(['(', '[', '{']) else {
            continue;
        };
        if let Some((path, _)) = literal(arg) {
            add(Named {
                in_package: false,
                dir: false,
                path,
            });
        } else if let Some(n) = joined(arg) {
            add(n);
        }
    }
    for (at, word) in text.match_indices("path") {
        let whole_word = !text[..at].ends_with(|c: char| c.is_alphanumeric() || c == '_');
        let value = text[at + word.len()..].trim_start().strip_prefix('=');
        if whole_word
            && let Some((path, _)) = value.and_then(literal)
            && path.ends_with(".rs")
        {
            add(Named {
                in_package: false,
                dir: false,
                path,
            });
        }
    }
    out
}

/// The string literal `text` starts with (after space), and what follows it. `None` for one with
/// an escape other than `\\`.
fn literal(text: &str) -> Option<(String, &str)> {
    let text = text.trim_start();
    if let Some(raw) = text.strip_prefix('r') {
        let hashes = raw.len() - raw.trim_start_matches('#').len();
        let body = raw[hashes..].strip_prefix('"')?;
        let (file, rest) = body.split_once(&format!("\"{}", "#".repeat(hashes)))?;
        return Some((file.to_string(), rest));
    }
    let body = text.strip_prefix('"')?;
    let mut file = String::new();
    let mut chars = body.char_indices();
    while let Some((at, c)) = chars.next() {
        match c {
            '"' => return Some((file, &body[at + 1..])),
            '\\' if chars.next()?.1 == '\\' => file.push('\\'),
            '\\' => return None,
            c => file.push(c),
        }
    }
    None
}

/// What the `concat!(…)` that `text` starts with names: its literals as one, after an
/// `env!("CARGO_MANIFEST_DIR")` if it starts with that. Where something else follows them (a
/// macro's `$file`), the dir they name so far; `None` where they name none.
fn joined(text: &str) -> Option<Named> {
    fn inside<'a>(text: &'a str, name: &str) -> Option<&'a str> {
        let rest = text.trim_start().strip_prefix(name)?.trim_start();
        let rest = rest.strip_prefix('!')?.trim_start();
        rest.strip_prefix(['(', '[', '{'])
    }
    let mut rest = inside(text, "concat")?;
    let env = inside(rest, "env");
    if let Some(env) = env {
        let (var, after) = literal(env)?;
        if var != "CARGO_MANIFEST_DIR" {
            return None;
        }
        rest = after.trim_start().strip_prefix([')', ']', '}'])?;
    }
    let mut path = String::new();
    let dir = loop {
        rest = rest.trim_start();
        rest = rest.strip_prefix(',').unwrap_or(rest).trim_start();
        if rest.starts_with([')', ']', '}']) {
            break false;
        }
        let Some((part, after)) = literal(rest) else {
            break true;
        };
        path.push_str(&part);
        rest = after;
    };
    if dir {
        path.truncate(path.rfind('/')?);
    }
    (!path.is_empty()).then_some(Named {
        in_package: env.is_some(),
        dir,
        path,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn named(in_package: bool, dir: bool, path: &str) -> Named {
        Named {
            in_package,
            dir,
            path: path.into(),
        }
    }

    #[test]
    fn literal_includes_and_paths_are_found() {
        let beside = |f: &str| named(false, false, f);
        let of = |t: &str| names_in(t);
        assert_eq!(
            of(r#"const A: &str = include_str!("../../v/a.json");"#),
            [beside("../../v/a.json")]
        );
        assert_eq!(of(r#"include_bytes! [ "b.bin" ]"#), [beside("b.bin")]);
        assert_eq!(of("include!(\n    \"c.in\",\n)"), [beside("c.in")]);
        assert_eq!(of(r###"include_str!(r#"d"e"#)"###), [beside("d\"e")]);
        assert_eq!(of(r#"include_str!("..\\f.txt")"#), [beside("..\\f.txt")]);
        assert_eq!(of(r#"#[path = "../g.rs"] mod g;"#), [beside("../g.rs")]);
        assert_eq!(
            of(r#"#[cfg_attr(unix, path = "h.rs")] mod h;"#),
            [beside("h.rs")]
        );
        assert_eq!(
            of(r#"include_str!(concat!("../v/", "i.txt"))"#),
            [beside("../v/i.txt")]
        );
        assert_eq!(
            of(r#"include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../", "i.txt",))"#),
            [named(true, false, "/../i.txt")]
        );
        for none in [
            r#"include_str!(concat!(env!("OUT_DIR"), "/x"))"#,
            r#"include_str!(concat!(env!("CARGO_MANIFEST_DIR"), NAME))"#,
            r#"include_str!(concat!("name", $rest))"#,
            r#"include_str!(concat!("/", $rest))"#,
            r#"include_str!("a\u{62}")"#,
            r#"include_str!("open"#,
            "include_str!(concat!(",
            "include_str!(FILE)",
            "include",
            r#"let path = "/etc/hosts";"#,
            r#"my_path = "x.rs""#,
            "path",
            "é include é path = é",
        ] {
            assert_eq!(of(none), [], "{none}");
        }
    }

    /// Where a macro gives the file's name, its dir is known.
    #[test]
    fn a_macros_file_names_its_dir() {
        assert_eq!(
            names_in(r#"($f:expr) => { include_str!(concat!("../../v/in/", $f)) }"#),
            [named(false, true, "../../v/in")]
        );
        assert_eq!(
            names_in(r#"include_bytes!(concat!("../v/pre-", $n, ".json"))"#),
            [named(false, true, "../v")]
        );
        assert_eq!(
            names_in(r#"include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../v/", $f))"#),
            [named(true, true, "/../v")]
        );
    }

    /// Joined as rustc joins them, and read anew when the source changes.
    #[test]
    fn names_are_joined_to_the_source_and_the_package() {
        let td = tempfile::tempdir().unwrap();
        let source = td.path().join("lib.rs");
        let hc = HashCache::new();
        let named = |text: &str| {
            std::fs::write(&source, text).unwrap();
            named_by(&source, Some(Path::new("/w/p")), &hc)
        };
        let both =
            r#"include_str!("../a"); include!(concat!(env!("CARGO_MANIFEST_DIR"), "/../b"))"#;
        assert_eq!(
            named(both),
            [
                (td.path().join("../a"), false),
                (PathBuf::from("/w/p/../b"), false)
            ]
        );
        assert!(named("fn f() {}").is_empty());
        assert!(named_by(&td.path().join("none.rs"), None, &hc).is_empty());
    }
}
