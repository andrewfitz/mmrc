//! The files a source names itself: what an `include_str!`, `include_bytes!`, `include!` or
//! `#[path = "…"]` with a literal reads, or the dir it reads from, where a macro gives the rest
//! (`include_str!(concat!("../data/", $file))`), also after a variable a build script or cargo's
//! `[env]` sets (`concat!(env!("DATA_DIR"), $file)`). A unit with no manifest yet (or one whose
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
    /// Appended to this variable's value (`concat!(env!("CARGO_MANIFEST_DIR"), "/…")`); else
    /// from the source's own dir.
    var: Option<String>,
    /// Only the dir is known: any file in it may be read.
    dir: bool,
    path: String,
}

/// Sources remembered at most (beyond, the memory of them starts over).
const KEPT: usize = 100_000;

/// What a source says of what it reads.
#[derive(Debug)]
struct Said {
    files: Vec<Named>,
    /// The names in `mod name;`.
    modules: Vec<String>,
    /// The variables of `env!("X")` and `option_env!("X")`.
    vars: Vec<String>,
}

/// What `source` says, read once per content.
fn said(source: &Path, hc: &HashCache) -> Option<Arc<Said>> {
    static SEEN: OnceLock<Mutex<HashMap<Digest, Arc<Said>>>> = OnceLock::new();
    let digest = hc.hash_file(source).ok()?;
    let seen = || {
        let seen = SEEN.get_or_init(Mutex::default);
        seen.lock().unwrap_or_else(|p| p.into_inner())
    };
    let known = seen().get(&digest).cloned();
    if known.is_some() {
        return known;
    }
    let bytes = std::fs::read(source).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    let said = Arc::new(Said {
        files: names_in(&text),
        modules: modules_in(&text),
        vars: vars_in(&text),
    });
    // Of the content that was hashed: a source written since is looked at again.
    if *blake3::hash(&bytes).as_bytes() == digest {
        let mut seen = seen();
        if seen.len() >= KEPT {
            seen.clear();
        }
        seen.insert(digest, said.clone());
    }
    Some(said)
}

/// The files `source` names, and the dirs (true) it reads files of, each as rustc spells it
/// (joined to the source's dir, or to the value `var` gives of a variable), whether or not they
/// exist.
pub fn named_by<'a>(
    source: &Path,
    var: &dyn Fn(&str) -> Option<&'a str>,
    hc: &HashCache,
) -> Vec<(PathBuf, bool)> {
    let Some(said) = said(source, hc) else {
        return Vec::new();
    };
    (said.files.iter())
        .filter_map(|n| {
            let beside = source.parent()?;
            let Some(name) = &n.var else {
                return Some((beside.join(&n.path), n.dir));
            };
            let value = var(name).filter(|v| !v.is_empty())?;
            Some((beside.join(format!("{value}{}", n.path)), n.dir))
        })
        .collect()
}

/// The variables `source` has rustc read (`env!("X")`, `option_env!("X")`).
pub fn vars_of(source: &Path, hc: &HashCache) -> Vec<String> {
    said(source, hc).map_or_else(Vec::new, |s| s.vars.clone())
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
                var: None,
                dir: false,
                path,
            });
        } else if let Some(n) = joined(arg) {
            add(n);
        }
    }
    let mut by_macro = false;
    for (at, word) in text.match_indices("path") {
        let whole_word = !text[..at].ends_with(|c: char| c.is_alphanumeric() || c == '_');
        let value = text[at + word.len()..].trim_start().strip_prefix('=');
        by_macro |= whole_word && value.is_some_and(|v| v.trim_start().starts_with('$'));
        if whole_word
            && let Some((path, _)) = value.and_then(literal)
            && path.ends_with(".rs")
        {
            add(Named {
                var: None,
                dir: false,
                path,
            });
        }
    }
    // `#[path = $path] mod $name;`: the macro is given the files (`"../../a/tests/mod.rs"`).
    if by_macro {
        let quotes = text.match_indices('"').map(|(at, _)| at);
        for (path, _) in quotes.filter_map(|at| literal(&text[at..])) {
            if path.ends_with(".rs") && !path.contains(['\n', '"']) {
                add(Named {
                    var: None,
                    dir: false,
                    path,
                });
            }
        }
    }
    out
}

/// The files the `mod name;` of `source` may be in, whether or not they exist: beside it where it
/// is a `mod.rs`, a crate root or read by a `#[path]`, else in the dir of its own name.
pub fn modules_of(source: &Path, hc: &HashCache) -> Vec<PathBuf> {
    let Some(said) = said(source, hc) else {
        return Vec::new();
    };
    let beside = source.parent().unwrap_or(Path::new(""));
    let dirs = [beside.to_path_buf(), source.with_extension("")];
    (said.modules.iter())
        .flat_map(|name| {
            (dirs.iter())
                .flat_map(move |d| [d.join(format!("{name}.rs")), d.join(name).join("mod.rs")])
        })
        .collect()
}

/// The names `text` gives in `mod name;`. As text: one in a comment counts too.
fn modules_in(text: &str) -> Vec<String> {
    (text.match_indices("mod "))
        .filter(|(at, _)| !text[..*at].ends_with(|c: char| c.is_alphanumeric() || c == '_'))
        .filter_map(|(at, word)| {
            let (name, _) = text[at + word.len()..].split_once(';')?;
            let name = name.trim();
            let plain = name.strip_prefix("r#").unwrap_or(name);
            let is = !plain.is_empty() && plain.chars().all(|c| c.is_alphanumeric() || c == '_');
            is.then(|| plain.to_string())
        })
        .collect()
}

/// The variables `text` has rustc read. As text: one in a comment counts too.
fn vars_in(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for (at, word) in text.match_indices("env!") {
        let Some(arg) = (text[at + word.len()..].trim_start()).strip_prefix(['(', '[', '{']) else {
            continue;
        };
        if let Some((name, _)) = literal(arg)
            && !out.contains(&name)
        {
            out.push(name);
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
/// `env!("VAR")` if it starts with that. Where something else follows them (a macro's `$file`),
/// the dir they name so far, or the variable's own; `None` where they name none, or only the
/// package dir or something in `OUT_DIR`, which are sent anyway.
fn joined(text: &str) -> Option<Named> {
    fn inside<'a>(text: &'a str, name: &str) -> Option<&'a str> {
        let rest = text.trim_start().strip_prefix(name)?.trim_start();
        let rest = rest.strip_prefix('!')?.trim_start();
        rest.strip_prefix(['(', '[', '{'])
    }
    let mut rest = inside(text, "concat")?;
    let mut var = None;
    if let Some(env) = inside(rest, "env") {
        let (name, after) = literal(env)?;
        if name == "OUT_DIR" {
            return None;
        }
        rest = after.trim_start().strip_prefix([')', ']', '}'])?;
        var = Some(name);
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
    let own = path.is_empty() && var.as_ref().is_some_and(|v| v != "CARGO_MANIFEST_DIR");
    if dir && !own {
        path.truncate(path.rfind('/')?);
    }
    (own || !path.is_empty()).then_some(Named { var, dir, path })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn named(var: &str, dir: bool, path: &str) -> Named {
        Named {
            var: (!var.is_empty()).then(|| var.into()),
            dir,
            path: path.into(),
        }
    }

    #[test]
    fn literal_includes_and_paths_are_found() {
        let beside = |f: &str| named("", false, f);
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
            [named("CARGO_MANIFEST_DIR", false, "/../i.txt")]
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

    /// Where a macro takes the file of a module, the files it is given are found.
    #[test]
    fn a_macros_module_files_are_found() {
        let rows = r#"macro_rules! rows { ($($n:ident: $p:literal;)*) => { $(#[path = $p] mod $n;)* } }
rows! { dmx: "../../dmx/rows/mod.rs"; osc: "../../osc/rows/mod.rs"; }
const T: &str = "a.txt";"#;
        let beside = |f: &str| named("", false, f);
        assert_eq!(
            names_in(rows),
            [
                beside("../../dmx/rows/mod.rs"),
                beside("../../osc/rows/mod.rs")
            ]
        );
        assert_eq!(
            names_in(r#"const T: &str = "../a.rs"; let path = "b";"#),
            []
        );
    }

    #[test]
    fn modules_are_looked_for_beside_and_below() {
        let text = "mod a;\npub(crate) mod r#b ;\nmod c { mod d; }\nmy_mod e;\nmod $f;\nmod";
        assert_eq!(modules_in(text), ["a", "b", "d"]);
        let (td, hc) = (tempfile::tempdir().unwrap(), HashCache::new());
        let source = td.path().join("x.rs");
        std::fs::write(&source, "mod r#b;").unwrap();
        let at = |f: &str| td.path().join(f);
        assert_eq!(
            modules_of(&source, &hc),
            [at("b.rs"), at("b/mod.rs"), at("x/b.rs"), at("x/b/mod.rs")]
        );
        assert!(modules_of(&at("none.rs"), &hc).is_empty());
    }

    #[test]
    fn the_variables_a_source_reads_are_found() {
        let text = r#"const A: &str = env!("A");
const B: Option<&str> = option_env! { "B" }; const C: &str = env!("A", "why");
std::env::var("NO"); env!($x); my_env("NO")"#;
        assert_eq!(vars_in(text), ["A", "B"]);
    }

    /// Where a macro gives the file's name, its dir is known.
    #[test]
    fn a_macros_file_names_its_dir() {
        for (text, var, dir) in [
            (
                r#"($f:expr) => { include_str!(concat!("../../v/in/", $f)) }"#,
                "",
                "../../v/in",
            ),
            (
                r#"include_bytes!(concat!("../v/pre-", $n, ".json"))"#,
                "",
                "../v",
            ),
            (
                r#"include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../v/", $f))"#,
                "CARGO_MANIFEST_DIR",
                "/../v",
            ),
            (
                r#"include_bytes!(concat!(env!("DATA_DIR"), $path)),"#,
                "DATA_DIR",
                "",
            ),
            (
                r#"include_bytes!(concat!(env!("DATA_DIR"), "/a/", $f, ".bin"))"#,
                "DATA_DIR",
                "/a",
            ),
        ] {
            assert_eq!(names_in(text), [named(var, true, dir)], "{text}");
        }
        assert_eq!(
            names_in(r#"include_bytes!(concat!(env!("DATA_DIR"), "/b.bin"))"#),
            [named("DATA_DIR", false, "/b.bin")]
        );
    }

    /// Joined as rustc joins them, and read anew when the source changes.
    #[test]
    fn names_are_joined_to_the_source_and_the_variable() {
        let td = tempfile::tempdir().unwrap();
        let source = td.path().join("lib.rs");
        let hc = HashCache::new();
        let package = td.path().join("p");
        let package = package.to_str().unwrap();
        let var = |k: &str| match k {
            "CARGO_MANIFEST_DIR" => Some(package),
            "NEAR" => Some("near"),
            "EMPTY" => Some(""),
            _ => None,
        };
        let named = |text: &str| {
            std::fs::write(&source, text).unwrap();
            named_by(&source, &var, &hc)
        };
        let both =
            r#"include_str!("../a"); include!(concat!(env!("CARGO_MANIFEST_DIR"), "/../b"))"#;
        assert_eq!(
            named(both),
            [
                (td.path().join("../a"), false),
                (PathBuf::from(format!("{package}/../b")), false)
            ]
        );
        assert_eq!(
            named(r#"include_str!(concat!(env!("NEAR"), $f))"#),
            [(td.path().join("near"), true)]
        );
        assert!(named(r#"include_str!(concat!(env!("EMPTY"), "/x"))"#).is_empty());
        assert!(named(r#"include_str!(concat!(env!("UNSET"), $f))"#).is_empty());
        assert!(named("fn f() {}").is_empty());
        assert!(named_by(&td.path().join("none.rs"), &var, &hc).is_empty());
    }
}
