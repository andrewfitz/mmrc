//! What of the sources defines what goes over a socket or to disk, as a hash (`build.rs` sets it
//! as `BUILD_WIRE`; [`crate::WIRE`]). Shared by the build script and the tests, so it uses `std`
//! only.
//!
//! Two builds with other hashes can't work together until one is upgraded, so only what they
//! send each other counts: the modules in [`WHOLE`], and elsewhere the items that name a serde
//! trait or a big-endian codec (types with their attributes, impls, functions). A change of
//! what a machine does with a message, the message being the same, takes a new
//! `PEER_PROTOCOL`.

use std::path::{Path, PathBuf};

/// The modules that are the protocols: every line of them counts.
const WHOLE: [&str; 2] = ["protocol.rs", "remote/proto.rs"];

/// What an item that defines a message or a stored file names.
const NAMES: [&str; 4] = ["Serialize", "Deserialize", "to_be_bytes", "from_be_bytes"];

/// FNV-1a over what counts of each file under `src`, in path order, after the file's path (with
/// `/` between its parts on every OS).
pub fn wire(src: &Path) -> u64 {
    let mut files = Vec::new();
    rust_files(src, &mut files);
    files.sort();
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mut eat = |b: &[u8]| {
        for &x in b {
            h ^= u64::from(x);
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
    };
    for f in files {
        let Ok(text) = std::fs::read_to_string(&f) else {
            continue;
        };
        let rel: Vec<String> = (f.strip_prefix(src).unwrap_or(&f).components())
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect();
        let rel = rel.join("/");
        let counted = counted(&text, WHOLE.contains(&rel.as_str()));
        if counted.is_empty() {
            continue;
        }
        eat(rel.as_bytes());
        for l in counted {
            eat(l.as_bytes());
            eat(b"\n");
        }
    }
    h
}

/// The lines of `text` that count, trimmed: all of them if `whole`, else those of the items that
/// name one of [`NAMES`]. Without blank lines, comment lines and what follows from the test module
/// (`#[cfg(test)]` or `#[cfg(all(test, unix))]`) on.
pub fn counted(text: &str, whole: bool) -> Vec<&str> {
    let mut code = Vec::new();
    let mut lines = text.lines().peekable();
    while let Some(l) = lines.next() {
        let t = l.trim();
        let test_cfg = t == "#[cfg(test)]" || t == "#[cfg(all(test, unix))]";
        if test_cfg && (lines.peek()).is_some_and(|n| n.trim().starts_with("mod tests")) {
            break;
        }
        if !t.is_empty() && !t.starts_with("//") {
            code.push(l);
        }
    }
    let mut out = Vec::new();
    if whole {
        out.extend(code.into_iter().map(str::trim));
    } else {
        items(&code, &mut out);
    }
    out
}

/// Add the lines of the items of `code` that name one of [`NAMES`]. Items are told apart as
/// rustfmt lays them out: one begins at the indentation of the first and ends at the line there
/// that closes it. Of an inherent impl or a module only the items in it that count.
fn items<'a>(code: &[&'a str], out: &mut Vec<&'a str>) {
    let Some(first) = code.first() else {
        return;
    };
    let indent = |l: &str| l.len() - l.trim_start().len();
    let at = indent(first);
    let mut rest = code;
    while !rest.is_empty() {
        let end = (rest.iter())
            .position(|l| indent(l) <= at && (l.ends_with('}') || l.ends_with(';')))
            .map_or(rest.len(), |i| i + 1);
        let (item, after) = rest.split_at(end);
        rest = after;
        if !item.iter().any(|l| NAMES.iter().any(|n| l.contains(n))) {
            continue;
        }
        let head = (item.iter())
            .position(|l| indent(l) <= at && !l.trim_start().starts_with(['#', ')', ']']))
            .unwrap_or(0);
        let words = item[head].trim_start();
        let words = words.strip_prefix("pub ").unwrap_or(words);
        if words.starts_with("use ") {
            continue;
        }
        let group = words.starts_with("mod ")
            || (words.starts_with("impl") && !NAMES.iter().any(|n| words.contains(n)));
        if group && item.len() > head + 2 {
            items(&item[head + 1..item.len() - 1], out);
        } else {
            out.extend(item.iter().map(|l| l.trim()));
        }
    }
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            rust_files(&p, out);
        } else if p.extension().is_some_and(|x| x == "rs") {
            out.push(p);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FILE: &str = r#"
use serde::{Deserialize, Serialize};

/// A message.
#[derive(Clone, Serialize, Deserialize)]
#[serde(
    default
)]
pub struct Load {
    /// Slots.
    pub slots: u32,
}

pub struct Kept {
    pub since: u64,
}

impl Kept {
    pub fn plain(&self) -> u64 {
        self.since + 1
    }

    fn frame(&self) -> [u8; 8] {
        self.since.to_be_bytes()
    }
}

impl Serialize for Kept {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_u64(self.since)
    }
}

pub fn plain() -> u32 {
    1
}

#[cfg(test)]
mod tests {
    use super::*;
}
"#;

    /// Of a file the types that are sent, the impls that say how and the functions that frame
    /// count; code that only stands beside them doesn't.
    #[test]
    fn only_what_is_sent_counts() {
        let base = counted(FILE, false);
        let is = |from: &str, to: &str| {
            assert!(FILE.contains(from), "{from}");
            counted(&FILE.replace(from, to), false) == counted(FILE, false)
        };
        assert!(base.contains(&"pub slots: u32,"), "{base:?}");
        assert!(is("self.since + 1", "self.since + 2"));
        assert!(is("pub since: u64", "pub since: u64,\n    more: u8"));
        assert!(is("    1\n", "    2\n"));
        assert!(is("/// Slots.", "/// Slots now."));
        assert!(is("use super::*;", "use super::super::*;"));
        assert!(!is("slots: u32", "slots: u64"));
        assert!(!is("    default\n", "    deny_unknown_fields\n"));
        assert!(!is(
            "since.to_be_bytes()",
            "since.swap_bytes().to_be_bytes()"
        ));
        assert!(!is("serialize_u64(self.since)", "serialize_u64(0)"));
        assert_eq!(counted("fn a() {}\n// b\n", true), ["fn a() {}"]);
    }

    /// Every type of this crate that derives a serde trait counts, with all its lines.
    #[test]
    fn every_serde_type_counts() {
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = Vec::new();
        rust_files(&src, &mut files);
        let (mut derives, mut n) = (0, 0);
        for f in files {
            let text = std::fs::read_to_string(&f).unwrap();
            let derive = |l: &&str| {
                l.contains("derive(") && (l.contains("Serialize") || l.contains("Deserialize"))
            };
            derives += counted(&text, true).iter().filter(|l| derive(l)).count();
            n += counted(&text, false).iter().filter(|l| derive(l)).count();
        }
        assert_eq!(n, derives);
        assert!(n > 50, "{n}");
        assert_eq!(wire(&src), crate::wire());
    }
}
