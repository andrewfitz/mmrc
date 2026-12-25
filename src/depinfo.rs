//! rustc's dep-info (`.d`) files, parsed into rules, `# env-dep:` lines and other lines, and
//! written back with rustc's own escaping, so that paths in them are rewritten structurally
//! (never as text).
//!
//! rustc 1.100 (`compiler/rustc_interface/src/passes.rs`, `write_out_deps`) writes, for each
//! output, `<output>: <deps>` and a blank line (the output as `Path::display` shows it, not
//! escaped; the deps escaped and joined by spaces); then a phony rule `<dep>:` per dep; then,
//! if any env vars were read, a blank line and `# env-dep:NAME[=VALUE]` lines (escaped); then,
//! under `-Z checksum-hash-algorithm`, `# checksum:` comments. Its escaping functions:
//!
//! ```text
//! fn escape_dep_filename(filename: &str) -> String {
//!     // Apparently clang and gcc *only* escape spaces:
//!     // https://llvm.org/klaus/clang/commit/9d50634cfc268ecc9a7250226dd5ca0e945240d4
//!     filename.replace(' ', "\\ ")
//! }
//!
//! // Makefile comments only need escaping newlines and `\`.
//! // The result can be unescaped by anything that can unescape `escape_default` and friends.
//! fn escape_dep_env(symbol: Symbol) -> String {
//!     let s = symbol.as_str();
//!     let mut escaped = String::with_capacity(s.len());
//!     for c in s.chars() {
//!         match c {
//!             '\n' => escaped.push_str(r"\n"),
//!             '\r' => escaped.push_str(r"\r"),
//!             '\\' => escaped.push_str(r"\\"),
//!             _ => escaped.push(c),
//!         }
//!     }
//!     escaped
//! }
//! ```
//!
//! The tests run the real rustc, so a change in its format or escaping fails them.

use crate::sys::fs::{OsStrExt, OsStringExt};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// Files and environment variables a compile read, as recorded by rustc's dep-info output.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DepInfo {
    pub files: Vec<PathBuf>,
    pub env: Vec<(String, Option<String>)>,
}

/// A make rule: an output's (`target: deps`, `deps` not empty), or a phony one for a dependency
/// (`target:`, `deps` empty).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rule {
    pub target: PathBuf,
    pub deps: Vec<PathBuf>,
}

/// One line of a `.d` file (without its newline).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Line {
    Rule(Rule),
    /// `# env-dep:NAME[=VALUE]`, unescaped.
    EnvDep(String, Option<String>),
    /// A blank line or another comment, verbatim.
    Other(Vec<u8>),
}

/// A parsed `.d` file: [`write_dep_file`] gives back the bytes it was parsed from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DepFile {
    pub lines: Vec<Line>,
}

/// A `.d` file not in rustc's format.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DepParseError {
    /// 1-based.
    pub line: usize,
    pub what: &'static str,
}

impl std::fmt::Display for DepParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "dep-info line {}: {}", self.line, self.what)
    }
}

impl std::error::Error for DepParseError {}

/// Parse a `.d` file as rustc writes it, inverting its escaping: in a dependency, `\ ` is a
/// space and an unescaped space separates dependencies; an output's rule target is everything
/// before the first `: `; `# env-dep:` names and values undo `\n`, `\r` and `\\`.
///
/// rustc escapes nothing but spaces, so `a\ b` is the dependency `a b`, or a dependency `a\`
/// followed by `b`. rustc also writes a phony rule per dependency, one per line,
/// which can't be misread: a phony rule for a dependency ending in `\` that no output rule
/// names means it was read as part of the next one, and the file is refused.
pub fn parse_dep_file(bytes: &[u8]) -> Result<DepFile, DepParseError> {
    let mut lines = Vec::new();
    if bytes.is_empty() {
        return Ok(DepFile { lines });
    }
    let Some(body) = bytes.strip_suffix(b"\n") else {
        return Err(DepParseError {
            line: bytes.split(|&c| c == b'\n').count(),
            what: "no newline at the end",
        });
    };
    for (i, l) in body.split(|&c| c == b'\n').enumerate() {
        lines.push(parse_line(l).map_err(|what| DepParseError { line: i + 1, what })?);
    }
    let rules = lines.iter().enumerate().filter_map(|(i, l)| match l {
        Line::Rule(r) => Some((i, r)),
        _ => None,
    });
    let named: HashSet<&Path> = rules
        .clone()
        .flat_map(|(_, r)| r.deps.iter().map(PathBuf::as_path))
        .collect();
    let absorbed = rules.clone().find(|(_, r)| {
        r.deps.is_empty()
            && r.target.as_os_str().as_bytes().ends_with(b"\\")
            && !named.contains(&*r.target)
    });
    if let Some((i, _)) = absorbed {
        return Err(DepParseError {
            line: i + 1,
            what: "a dependency ending in `\\` read as part of the next one",
        });
    }
    Ok(DepFile { lines })
}

fn parse_line(l: &[u8]) -> Result<Line, &'static str> {
    if let Some(rest) = l.strip_prefix(b"# env-dep:") {
        let rest = std::str::from_utf8(rest).map_err(|_| "env-dep line not UTF-8")?;
        let (k, v) = match rest.split_once('=') {
            Some((k, v)) => (k, Some(v)),
            None => (rest, None),
        };
        return Ok(Line::EnvDep(
            unescape_env(k)?,
            v.map(unescape_env).transpose()?,
        ));
    }
    if l.is_empty() || l.starts_with(b"# ") {
        return Ok(Line::Other(l.to_vec()));
    }
    if let Some(at) = l.windows(2).position(|w| w == b": ") {
        if at == 0 {
            return Err("rule without a target");
        }
        return Ok(Line::Rule(Rule {
            target: path(l[..at].to_vec()),
            deps: split_deps(&l[at + 2..])?,
        }));
    }
    if let Some(dep) = l.strip_suffix(b":") {
        let mut deps = split_deps(dep)?;
        if deps.len() != 1 {
            return Err("unescaped space in a phony rule's target");
        }
        return Ok(Line::Rule(Rule {
            target: deps.remove(0),
            deps: vec![],
        }));
    }
    Err("neither a rule nor a comment")
}

/// Dependencies separated by single unescaped spaces, `\ ` unescaped.
fn split_deps(b: &[u8]) -> Result<Vec<PathBuf>, &'static str> {
    let mut out = Vec::new();
    let mut cur = Vec::new();
    let mut i = 0;
    loop {
        match b.get(i) {
            Some(b'\\') if b.get(i + 1) == Some(&b' ') => {
                cur.push(b' ');
                i += 2;
            }
            None | Some(b' ') => {
                if cur.is_empty() {
                    return Err("empty dependency");
                }
                out.push(path(std::mem::take(&mut cur)));
                if i >= b.len() {
                    return Ok(out);
                }
                i += 1;
            }
            Some(&c) => {
                cur.push(c);
                i += 1;
            }
        }
    }
}

/// Undo [`escape_dep_env`].
fn unescape_env(s: &str) -> Result<String, &'static str> {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        out.push(match chars.next() {
            Some('n') => '\n',
            Some('r') => '\r',
            Some('\\') => '\\',
            _ => return Err("unknown escape in an env-dep line"),
        });
    }
    Ok(out)
}

/// rustc's `escape_dep_filename`.
fn escape_dep_filename(out: &mut Vec<u8>, p: &Path) {
    escape_dep_bytes(out, bytes(p));
}

/// rustc's `escape_dep_filename`, on bytes: `b` appended to `out`, each space as `\ `.
pub(crate) fn escape_dep_bytes(out: &mut Vec<u8>, b: &[u8]) {
    for &c in b {
        if c == b' ' {
            out.push(b'\\');
        }
        out.push(c);
    }
}

/// rustc's `escape_dep_env`.
fn escape_dep_env(out: &mut Vec<u8>, s: &str) {
    for c in s.chars() {
        match c {
            '\n' => out.extend_from_slice(br"\n"),
            '\r' => out.extend_from_slice(br"\r"),
            '\\' => out.extend_from_slice(br"\\"),
            _ => out.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes()),
        }
    }
}

/// Write `d` exactly as rustc would ([`escape_dep_filename`], [`escape_dep_env`]).
pub fn write_dep_file(d: &DepFile) -> Vec<u8> {
    let mut out = Vec::new();
    for line in &d.lines {
        match line {
            Line::Rule(Rule { target, deps }) if deps.is_empty() => {
                escape_dep_filename(&mut out, target);
                out.push(b':');
            }
            Line::Rule(Rule { target, deps }) => {
                out.extend_from_slice(bytes(target));
                out.extend_from_slice(b": ");
                for (i, dep) in deps.iter().enumerate() {
                    if i > 0 {
                        out.push(b' ');
                    }
                    escape_dep_filename(&mut out, dep);
                }
            }
            Line::EnvDep(k, v) => {
                out.extend_from_slice(b"# env-dep:");
                escape_dep_env(&mut out, k);
                if let Some(v) = v {
                    out.push(b'=');
                    escape_dep_env(&mut out, v);
                }
            }
            Line::Other(b) => out.extend_from_slice(b),
        }
        out.push(b'\n');
    }
    out
}

impl DepFile {
    /// Replace every rule target and dependency `p` by `f(p)` (`# env-dep:` values and other
    /// lines are left alone).
    pub fn map_paths(&mut self, f: &mut dyn FnMut(&Path) -> PathBuf) {
        for line in &mut self.lines {
            if let Line::Rule(r) = line {
                r.target = f(&r.target);
                for d in &mut r.deps {
                    *d = f(d);
                }
            }
        }
    }

    /// The files (every rule's dependencies, deduped, first seen first) and env vars it lists.
    pub fn info(&self) -> DepInfo {
        let mut info = DepInfo::default();
        let mut seen = std::collections::HashSet::new();
        for line in &self.lines {
            match line {
                Line::Rule(r) => {
                    for d in &r.deps {
                        if seen.insert(d) {
                            info.files.push(d.clone());
                        }
                    }
                }
                Line::EnvDep(k, v) => {
                    let item = (k.clone(), v.clone());
                    if !info.env.contains(&item) {
                        info.env.push(item);
                    }
                }
                Line::Other(_) => {}
            }
        }
        info
    }
}

/// True if `p` reads back unchanged from a `.d` wherever rustc writes a path (an output's rule
/// target, one dependency among several, a phony rule's target), has no `\` followed by a
/// space (rustc writes that as `\\ `, which make reads as a backslash and a separator), and
/// is UTF-8: rustc writes paths lossily (`Path::display`, `FileName::to_string`), so another
/// path never appears byte for byte in a `.d`. A dependency ending in `\` is
/// ambiguous before another one ([`parse_dep_file`] refuses it); such a root doesn't round-trip
/// either.
pub fn round_trips(p: &Path) -> bool {
    if p.to_str().is_none() || bytes(p).windows(2).any(|w| w == b"\\ ") {
        return false;
    }
    let d = DepFile {
        lines: vec![
            Line::Rule(Rule {
                target: p.into(),
                deps: vec![p.into(), p.into()],
            }),
            Line::Rule(Rule {
                target: p.into(),
                deps: vec![],
            }),
        ],
    };
    parse_dep_file(&write_dep_file(&d)).is_ok_and(|back| back == d)
}

fn path(b: Vec<u8>) -> PathBuf {
    PathBuf::from(OsString::from_vec(b))
}

fn bytes(p: &Path) -> &[u8] {
    p.as_os_str().as_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    /// Run the real rustc in `dir` on `src/lib.rs` (with `env`), writing `<out>/x.d`; its bytes.
    fn rustc_dep_info(dir: &Path, out: &Path, env: &[(&str, &str)]) -> Vec<u8> {
        std::fs::create_dir_all(out).unwrap();
        let o = Command::new("rustc")
            .env("MMRC_DISABLE", "1")
            .args(["--crate-name", "x", "--crate-type", "lib", "--edition=2021"])
            .arg("src/lib.rs")
            .args(["--emit=dep-info,metadata", "--out-dir"])
            .arg(out)
            .envs(env.iter().copied())
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        std::fs::read(out.join("x.d")).unwrap()
    }

    fn roundtrip(b: &[u8]) -> DepFile {
        let d = parse_dep_file(b).unwrap();
        assert_eq!(
            write_dep_file(&d),
            b,
            "{d:?}\n{}",
            String::from_utf8_lossy(b)
        );
        d
    }

    /// Paths with a space, `#` and `$` (rustc's own output), and a non-UTF-8 byte (rustc's
    /// format; APFS can't name such a file): parse then write is the identity, and the parsed
    /// paths are the real ones.
    #[cfg(unix)]
    #[test]
    fn rustc_escaping_roundtrip() {
        let td = tempfile::tempdir().unwrap();
        let w = td.path().join("my #ws$1");
        let out = td.path().join("my target/$x#");
        std::fs::create_dir_all(w.join("src/sub dir")).unwrap();
        std::fs::write(
            w.join("src/lib.rs"),
            "#[path = \"sub dir/a b#$.rs\"] mod m;\n\
             pub const D: &str = include_str!(\"d a$#.txt\");\n",
        )
        .unwrap();
        std::fs::write(w.join("src/sub dir/a b#$.rs"), "").unwrap();
        std::fs::write(w.join("src/d a$#.txt"), "").unwrap();
        let b = rustc_dep_info(&w, &out, &[]);
        let d = roundtrip(&b);
        let mut files = d.info().files;
        files.sort();
        let mut deps = vec![
            PathBuf::from("src/lib.rs"),
            PathBuf::from("src/sub dir/a b#$.rs"),
            PathBuf::from("src/d a$#.txt"),
        ];
        deps.sort();
        assert_eq!(files, deps, "{}", String::from_utf8_lossy(&b));
        let Line::Rule(first) = &d.lines[0] else {
            panic!("{d:?}")
        };
        assert_eq!(first.target, out.join("x.d"));
        for dep in &deps {
            let phony = Line::Rule(Rule {
                target: dep.clone(),
                deps: vec![],
            });
            assert!(d.lines.contains(&phony), "{d:?}");
        }

        let raw = b"/t/\xff x/x.d: src/lib.rs /a\xfe/b\\ c.rs\n\nsrc/lib.rs:\n/a\xfe/b\\ c.rs:\n";
        let d = roundtrip(raw);
        assert_eq!(
            d.lines[0],
            Line::Rule(Rule {
                target: path(b"/t/\xff x/x.d".to_vec()),
                deps: vec!["src/lib.rs".into(), path(b"/a\xfe/b c.rs".to_vec())],
            })
        );
        assert_eq!(
            d.lines[3],
            Line::Rule(Rule {
                target: path(b"/a\xfe/b c.rs".to_vec()),
                deps: vec![],
            })
        );
        // A backslash not before a space is literal.
        let d = roundtrip(b"o: a\\\\\\ b c\\d\n");
        assert_eq!(
            d.lines[0],
            Line::Rule(Rule {
                target: "o".into(),
                deps: vec!["a\\\\ b".into(), "c\\d".into()]
            })
        );
    }

    #[test]
    fn env_dep_values_escaped_like_rustc() {
        let td = tempfile::tempdir().unwrap();
        let w = td.path().join("ws");
        std::fs::create_dir_all(w.join("src")).unwrap();
        std::fs::write(
            w.join("src/lib.rs"),
            "pub const A: &str = env!(\"RF_DEP_A\");\n\
             pub const B: Option<&str> = option_env!(\"RF_DEP_UNSET\");\n",
        )
        .unwrap();
        let value = "a\nb\\c\rd = e #$ f";
        let b = rustc_dep_info(&w, &td.path().join("out"), &[("RF_DEP_A", value)]);
        let text = String::from_utf8_lossy(&b);
        assert!(
            text.contains("\n# env-dep:RF_DEP_A=a\\nb\\\\c\\rd = e #$ f\n"),
            "{text}"
        );
        assert!(text.ends_with("\n# env-dep:RF_DEP_UNSET\n"), "{text}");
        let d = roundtrip(&b);
        assert_eq!(
            d.info().env,
            vec![
                ("RF_DEP_A".into(), Some(value.into())),
                ("RF_DEP_UNSET".into(), None)
            ]
        );
        // Escapes rustc never writes are not its format.
        assert!(parse_dep_file(b"# env-dep:A=x\\ty\n").is_err());
        assert!(parse_dep_file(b"# env-dep:A=x\\\n").is_err());
    }

    #[test]
    fn map_paths_touches_paths_only() {
        let b = b"/t/o.d: /t/a\\ b.rs src/c.rs\n\n/t/a\\ b.rs:\nsrc/c.rs:\n\n\
                  # env-dep:OUT_DIR=/t/out\n# checksum:x file_len:1 /t/a\\ b.rs\n";
        let mut d = roundtrip(b);
        d.map_paths(&mut |p| {
            let s = p.to_str().unwrap();
            PathBuf::from(
                s.strip_prefix("/t")
                    .map_or(s.to_string(), |r| format!("/u v{r}")),
            )
        });
        assert_eq!(
            String::from_utf8(write_dep_file(&d)).unwrap(),
            "/u v/o.d: /u\\ v/a\\ b.rs src/c.rs\n\n/u\\ v/a\\ b.rs:\nsrc/c.rs:\n\n\
             # env-dep:OUT_DIR=/t/out\n# checksum:x file_len:1 /t/a\\ b.rs\n"
        );
    }

    #[test]
    fn not_rustc_format_is_an_error() {
        for bad in [
            b"o: a".as_slice(),  // no final newline
            b"o: a  b\n",        // empty dependency
            b"o: \n",            // output rule without dependencies
            b"a b:\n",           // unescaped space in a phony target
            b"just text\n",      // neither rule nor comment
            b": a\n",            // no target
            b"# env-dep:\xff\n", // not UTF-8
        ] {
            let e = parse_dep_file(bad);
            assert!(e.is_err(), "{}: {e:?}", String::from_utf8_lossy(bad));
        }
        assert_eq!(parse_dep_file(b"").unwrap(), DepFile { lines: vec![] });
    }

    #[test]
    fn depinfo_multiple_rules_union() {
        let d = roundtrip(b"a.rlib: x.rs y.rs\na.rmeta: y.rs z.rs\n# env-dep:E=a=b\n");
        assert_eq!(
            d.info(),
            DepInfo {
                files: vec!["x.rs".into(), "y.rs".into(), "z.rs".into()],
                env: vec![("E".into(), Some("a=b".into()))],
            }
        );
    }

    #[cfg(unix)]
    #[test]
    fn paths_that_cannot_round_trip() {
        for ok in ["/w/my target", "/w/#x$y", "/w/a\\b", "/w/a:b"] {
            assert!(round_trips(Path::new(ok)), "{ok}");
        }
        for bad in ["/w/a\\ b", "/w/a\\", "/w/a: b", "/w/a\nb", ""] {
            assert!(!round_trips(Path::new(bad)), "{bad:?}");
        }
        // Rustc writes paths lossily (`Path::display`, `FileName::to_string`), so
        // a non-UTF-8 root never appears byte for byte in a `.d`.
        let non_utf8 = path(b"/w/\xff target".to_vec());
        assert!(!round_trips(&non_utf8));
    }

    /// Rustc escapes only spaces, so a dependency ending in `\` before another
    /// (`a\` and `b`) is written `a\ b`, as the single dependency `a b` is. The phony rules
    /// rustc writes for each dependency (`a\:` and `b:`) tell the two apart: a `.d` whose rules
    /// disagree with its phony rules is refused rather than read as naming `a b`.
    #[test]
    fn trailing_backslash_dependency_refused() {
        let rule = |target: &str, deps: &[&str]| {
            Line::Rule(Rule {
                target: target.into(),
                deps: deps.iter().map(PathBuf::from).collect(),
            })
        };
        let file = |deps: &[&str]| {
            let mut lines = vec![rule("o.d", deps), Line::Other(vec![])];
            lines.extend(deps.iter().map(|d| rule(d, &[])));
            write_dep_file(&DepFile { lines })
        };
        let two = file(&["/w/a\\", "/w/b"]);
        assert_eq!(two, b"o.d: /w/a\\ /w/b\n\n/w/a\\:\n/w/b:\n");
        let e = parse_dep_file(&two).unwrap_err();
        assert_eq!(e.line, 3, "{e}");
        assert!(parse_dep_file(&file(&["/w/a\\", "/w/b\\"])).is_err());
        // One dependency with a space, and one ending in `\` last, still read.
        roundtrip(&file(&["/w/a /b"]));
        roundtrip(&file(&["/w/c", "/w/a\\"]));
    }
}
