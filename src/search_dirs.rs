//! The dirs the environment tells C compilers, linkers and `pkg-config` to look in (`CPATH`,
//! `LIBRARY_PATH`, `-I` and `-L` in `CFLAGS`, `PKG_CONFIG_PATH`, ...), and an identity of what
//! each holds. A build script compiles in what it finds there and says nothing of it, so the
//! script's key has it: the variable's text alone stays the same when a library there is
//! upgraded.
//!
//! A small dir is identified by its files' contents, so machines and checkouts that hold the same
//! share; a large one (all of a package manager's headers) by their names, sizes and times.

use crate::hashcache::HashCache;
use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// What a search looks at in a dir.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Kind {
    /// Everything under it: headers are named by paths below it.
    Tree,
    /// The files in it: libraries and `.pc` files.
    Files,
}

/// Lists of dirs whose headers are found.
const HEADER_LISTS: [&str; 8] = [
    "CPATH",
    "C_INCLUDE_PATH",
    "CPLUS_INCLUDE_PATH",
    "OBJC_INCLUDE_PATH",
    "INCLUDE",
    "CMAKE_INCLUDE_PATH",
    // A framework is a dir, its headers and library below it.
    "CMAKE_FRAMEWORK_PATH",
    // One dir: its headers and libraries.
    "WASI_SYSROOT",
];
/// Lists of dirs whose files are found.
const FILE_LISTS: [&str; 4] = ["LIBRARY_PATH", "LIB", "CMAKE_LIBRARY_PATH", "LIBCLANG_PATH"];
/// Where the libraries and `.pc` files of a prefix in `CMAKE_PREFIX_PATH` are.
const PREFIX_FILES: [&str; 5] = [
    "lib",
    "lib/pkgconfig",
    "lib64",
    "lib64/pkgconfig",
    "share/pkgconfig",
];
/// The same, each also with a suffix or prefix for a target (as the `pkg-config` crate reads
/// them).
const PC_LISTS: [&str; 2] = ["PKG_CONFIG_PATH", "PKG_CONFIG_LIBDIR"];
/// Prefixes of variables that hold a compiler's or linker's arguments, besides the `*FLAGS` of
/// [`crate::scripts::tool_var`].
const FLAG_PREFIXES: [&str; 3] = ["BINDGEN_EXTRA_CLANG_ARGS", "NIX_CFLAGS", "NIX_LDFLAGS"];
/// Options that name a dir of headers or frameworks, joined or as the next argument.
const HEADER_FLAGS: [&str; 7] = [
    "-I",
    "-isystem",
    "-iquote",
    "-idirafter",
    "/I",
    "-F",
    "-iframework",
];
/// The same for libraries.
const FILE_FLAGS: [&str; 1] = ["-L"];

/// Most files looked at in one dir: past it the run is not kept.
const MAX_FILES: usize = 100_000;
/// Up to so many files and bytes a dir is identified by contents.
const SMALL_FILES: usize = 512;
const SMALL_BYTES: u64 = 32 << 20;

/// Dirs that never change under one name: the name says what they hold.
const BY_NAME: [&str; 2] = ["/nix/store/", "/gnu/store/"];

/// The dirs `env` names for searches, `cwd` before relative ones; each once.
pub fn named(env: &[(String, String)], cwd: &Path) -> Vec<(Kind, PathBuf)> {
    let mut out: Vec<(Kind, PathBuf)> = Vec::new();
    let mut add = |kind: Kind, dir: &Path| {
        let dir = cwd.join(dir);
        if dir
            .to_str()
            .is_some_and(|d| BY_NAME.iter().any(|s| d.starts_with(s)))
        {
            return;
        }
        if !out.contains(&(kind, dir.clone())) {
            out.push((kind, dir));
        }
    };
    let mut vars: Vec<&(String, String)> = env.iter().filter(|(_, v)| !v.is_empty()).collect();
    vars.sort();
    for (k, v) in vars {
        let k = k.as_str();
        let pc = PC_LISTS.iter().any(|p| {
            let bare = (k.strip_prefix("HOST_")).or_else(|| k.strip_prefix("TARGET_"));
            (bare.unwrap_or(k).strip_prefix(p)).is_some_and(|r| r.is_empty() || r.starts_with('_'))
        });
        let list = if HEADER_LISTS.contains(&k) {
            Some(Kind::Tree)
        } else if FILE_LISTS.contains(&k) || pc {
            Some(Kind::Files)
        } else {
            None
        };
        // An empty element is the current dir: the script's own package.
        let dirs = || std::env::split_paths(v).filter(|d| !d.as_os_str().is_empty());
        if let Some(kind) = list {
            dirs().for_each(|d| add(kind, &d));
        } else if k == "CMAKE_PREFIX_PATH" {
            for d in dirs() {
                add(Kind::Tree, &d.join("include"));
                for f in PREFIX_FILES {
                    add(Kind::Files, &d.join(f));
                }
            }
        } else if (crate::scripts::tool_var(k) && k.contains("FLAGS"))
            || FLAG_PREFIXES.iter().any(|p| k.starts_with(p))
        {
            flags(v, &mut add);
        }
    }
    out
}

/// Tell `add` the dirs the arguments in `v` name.
fn flags(v: &str, add: &mut dyn FnMut(Kind, &Path)) {
    let words = words(v);
    let mut words = words.iter();
    while let Some(w) = words.next() {
        let of = |flags: &[&str]| {
            // The longest first: `-iframework` is no `-i`.
            (flags.iter().filter_map(|f| w.strip_prefix(f))).min_by_key(|rest| rest.len())
        };
        let (kind, rest) = match (of(&FILE_FLAGS), of(&HEADER_FLAGS)) {
            (Some(rest), _) => (Kind::Files, rest),
            (_, Some(rest)) => (Kind::Tree, rest),
            _ => continue,
        };
        let dir = match rest.is_empty() {
            true => words.next().map(String::as_str),
            false => Some(rest),
        };
        if let Some(d) = dir.filter(|d| !d.is_empty()) {
            add(kind, Path::new(d));
        }
    }
}

/// `v` split at white space outside quotes, the quotes dropped.
fn words(v: &str) -> Vec<String> {
    let mut out = Vec::new();
    let (mut word, mut quote) = (None::<String>, None);
    for c in v.chars() {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => word.get_or_insert_default().push(c),
            None if c == '"' || c == '\'' => {
                quote = Some(c);
                word.get_or_insert_default();
            }
            None if c.is_whitespace() => out.extend(word.take()),
            None => word.get_or_insert_default().push(c),
        }
    }
    out.extend(word);
    out
}

/// One file found in a dir.
struct Found {
    path: PathBuf,
    len: u64,
    mtime: i128,
}

/// The dirs a search of a large dir went through, each with its mtime before it was read.
pub type Walked = Vec<(PathBuf, Option<SystemTime>)>;

fn changed(dir: &Path) -> Option<SystemTime> {
    std::fs::metadata(dir).and_then(|m| m.modified()).ok()
}

/// Whether no file was put in, taken out of or renamed over in any of `walked` since. One
/// written in place is not seen.
pub fn unchanged(walked: &Walked) -> bool {
    walked.iter().all(|(d, at)| changed(d) == *at)
}

/// What the search of `kind` in `dir` finds, as an identity: "absent" if there is no such dir.
/// With it the dirs gone through, `None` for a small dir, which is quick to look at again.
/// An error if it holds too much to look at, or a file can't be read.
pub fn identity(kind: Kind, dir: &Path, hc: &HashCache) -> io::Result<(String, Option<Walked>)> {
    if !dir.is_dir() {
        return Ok(("absent".into(), None));
    }
    let mut files = BTreeMap::new();
    let mut walked = Walked::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        walked.push((d.clone(), changed(&d)));
        let list = match std::fs::read_dir(&d) {
            Ok(l) => l,
            // Nor can a compiler look there.
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => continue,
            Err(e) => return Err(e),
        };
        for e in list {
            let e = e?;
            let path = e.path();
            // A link that leads nowhere finds nothing.
            let Ok(m) = std::fs::metadata(&path) else {
                continue;
            };
            if m.is_dir() {
                let round = || crate::scripts::links_above(&path, dir).unwrap_or(true);
                if kind == Kind::Tree && !(e.file_type()?.is_symlink() && round()) {
                    stack.push(path);
                }
                continue;
            }
            // Never opened: a pipe would hold the reader.
            if !m.is_file() {
                continue;
            }
            let name = path.strip_prefix(dir).unwrap_or(&path);
            let name = name.as_os_str().as_encoded_bytes().to_vec();
            let mtime = (m.modified().ok())
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_nanos() as i128);
            let len = m.len();
            files.insert(name, Found { path, len, mtime });
            if files.len() > MAX_FILES {
                return Err(io::Error::other(format!(
                    "{}: too many files",
                    dir.display()
                )));
            }
        }
    }
    let small =
        files.len() <= SMALL_FILES && files.values().map(|f| f.len).sum::<u64>() <= SMALL_BYTES;
    let mut h = blake3::Hasher::new_derive_key(match small {
        true => "mmrc 2026-12 search dir contents",
        false => "mmrc 2026-12 search dir listing",
    });
    for (name, f) in &files {
        h.update(&(name.len() as u64).to_le_bytes());
        h.update(name);
        if small {
            h.update(&hc.hash_file(&f.path)?);
        } else {
            h.update(&f.len.to_le_bytes());
            h.update(&f.mtime.to_le_bytes());
        }
    }
    Ok((
        h.finalize().to_hex().to_string(),
        (!small).then_some(walked),
    ))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn env(v: &[(&str, &str)]) -> Vec<(String, String)> {
        (v.iter())
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn the_variables_that_name_dirs() {
        let of = |v: &[(&str, &str)]| -> Vec<(Kind, String)> {
            (named(&env(v), Path::new("/w")).into_iter())
                .map(|(k, p)| (k, p.to_str().unwrap().to_string()))
                .collect()
        };
        let tree = |s: &str| (Kind::Tree, s.to_string());
        let files = |s: &str| (Kind::Files, s.to_string());
        assert_eq!(of(&[("PATH", "/bin"), ("HOME", "/h"), ("CC", "clang")]), []);
        assert_eq!(
            of(&[("CPATH", "/a::inc"), ("LIBRARY_PATH", "/l")]),
            [tree("/a"), tree("/w/inc"), files("/l")]
        );
        for k in [
            "PKG_CONFIG_PATH",
            "PKG_CONFIG_PATH_aarch64_apple_darwin",
            "HOST_PKG_CONFIG_PATH",
            "PKG_CONFIG_LIBDIR",
        ] {
            assert_eq!(of(&[(k, "/p:/p")]), [files("/p")], "{k}");
        }
        assert_eq!(of(&[("PKG_CONFIG_ALLOW_CROSS", "1")]), []);
        for k in ["CFLAGS", "CXXFLAGS_x86_64-unknown-linux-gnu", "HOST_CFLAGS"] {
            assert_eq!(
                of(&[(k, "-O2 -I/a -I '/b c' -isystem/d -L/l -F /f -DX=\"-I/no\"")]),
                [
                    tree("/a"),
                    tree("/b c"),
                    tree("/d"),
                    files("/l"),
                    tree("/f")
                ],
                "{k}"
            );
        }
        assert_eq!(
            of(&[("BINDGEN_EXTRA_CLANG_ARGS", "-I/a -isysroot /sdk")]),
            [tree("/a")]
        );
        assert_eq!(
            of(&[("NIX_CFLAGS_COMPILE", "-isystem /nix/store/x-zlib/include")]),
            [],
            "its name says what it holds"
        );
        assert_eq!(
            of(&[("CMAKE_PREFIX_PATH", "/p")]),
            [
                tree("/p/include"),
                files("/p/lib"),
                files("/p/lib/pkgconfig"),
                files("/p/lib64"),
                files("/p/lib64/pkgconfig"),
                files("/p/share/pkgconfig")
            ]
        );
        assert_eq!(
            of(&[
                ("CMAKE_FRAMEWORK_PATH", "/f"),
                ("CMAKE_INCLUDE_PATH", "/i"),
                ("CMAKE_LIBRARY_PATH", "/l")
            ]),
            [tree("/f"), tree("/i"), files("/l")]
        );
    }

    /// A dir's identity follows what the search would find in it: contents while it is small,
    /// sizes and times when it is large; below a dir of libraries nothing counts.
    #[test]
    fn an_identity_follows_what_is_found() {
        let td = tempfile::tempdir().unwrap();
        let hc = HashCache::new();
        let id = |k: Kind, d: &str| identity(k, &td.path().join(d), &hc).unwrap().0;
        let write = |p: &str, b: &str| {
            let p = td.path().join(p);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            // Renamed over, as package managers do.
            std::fs::write(p.with_extension("new"), b).unwrap();
            std::fs::rename(p.with_extension("new"), p).unwrap();
        };
        assert_eq!(id(Kind::Tree, "a"), "absent");
        write("a/ssl/ssl.h", "1");
        write("b/ssl/ssl.h", "1");
        let one = id(Kind::Tree, "a");
        assert_eq!(one, id(Kind::Tree, "b"), "the same in another place");
        let flat = id(Kind::Files, "a");
        write("a/ssl/ssl.h", "2");
        assert_ne!(one, id(Kind::Tree, "a"));
        assert_eq!(flat, id(Kind::Files, "a"));
        write("a/libz.a", "z");
        assert_ne!(flat, id(Kind::Files, "a"));

        // A link round is walked once; one that leads nowhere is nothing.
        let before = id(Kind::Tree, "a");
        std::os::unix::fs::symlink("..", td.path().join("a/ssl/up")).unwrap();
        std::os::unix::fs::symlink("gone", td.path().join("a/ssl/gone")).unwrap();
        assert_eq!(before, id(Kind::Tree, "a"));
        // Through a link to a dir elsewhere, as Homebrew has every package.
        std::os::unix::fs::symlink("../b/ssl", td.path().join("a/linked")).unwrap();
        let linked = id(Kind::Tree, "a");
        assert_ne!(before, linked);
        write("b/ssl/ssl.h", "3");
        assert_ne!(linked, id(Kind::Tree, "a"));

        for i in 0..=SMALL_FILES {
            write(&format!("big/{i}.h"), "x");
        }
        let big = id(Kind::Tree, "big");
        assert_eq!(big, id(Kind::Tree, "big"));
        write("big/7.h", "xy");
        assert_ne!(big, id(Kind::Tree, "big"));
    }
}
