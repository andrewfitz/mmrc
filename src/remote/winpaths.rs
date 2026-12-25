//! A client's paths in a Windows peer's job scratch dir. A Windows client's path on drive `C:`
//! sits at `<scratch>\C\...`, and the peer's output names it again as `C:\...`. A Unix
//! client's `/a/b` sits at `<scratch>/a/b`; each of its source files gets the client's exact
//! name by a remap of its own ([`unix_names`]), and the output names it again as `/a/b`, with
//! `/` between components ([`back_to_unix`]).

/// Where client path `p` (absolute) is in the scratch dir `scratch`: `<scratch>\<drive
/// letter><rest>` for a drive path (`C:\w` → `<scratch>\C\w`), else `<scratch><p>`.
pub fn scratched(scratch: &str, p: &str) -> String {
    match p.as_bytes() {
        [d, b':', ..] if d.is_ascii_alphabetic() => {
            format!("{scratch}\\{}{}", char::from(*d), &p[2..])
        }
        _ => format!("{scratch}{p}"),
    }
}

/// Characters that continue a path: a root right after one is the tail of a longer path.
fn continues_path(c: char) -> bool {
    c.is_alphanumeric()
        || matches!(
            c,
            '.' | '_' | '-' | '~' | '+' | '%' | '@' | '/' | '\\' | ':'
        )
}

/// `s` with every whole-path occurrence of a `from` of `pairs` replaced by its `to`: one not
/// right after a path character, followed by `\`, `/`, `=`, a space or the end. The longest
/// `from` that matches wins.
pub fn prefix(s: &str, pairs: &[(String, String)]) -> String {
    let mut sorted: Vec<&(String, String)> = pairs.iter().filter(|(f, _)| !f.is_empty()).collect();
    sorted.sort_by_key(|(f, _)| std::cmp::Reverse(f.len()));
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    let mut prev: Option<char> = None;
    'scan: while i < s.len() {
        if !prev.is_some_and(continues_path) {
            for (from, to) in &sorted {
                let rest = &s[i..];
                if rest.starts_with(from.as_str())
                    && matches!(
                        rest[from.len()..].chars().next(),
                        None | Some('\\' | '/' | '=' | ' ')
                    )
                {
                    out.push_str(to);
                    i += from.len();
                    prev = from.chars().last();
                    continue 'scan;
                }
            }
        }
        let c = s[i..].chars().next().unwrap_or_default();
        out.push(c);
        i += c.len_utf8();
        prev = Some(c);
    }
    out
}

/// `b` with each `<scratch>\<drive letter>` that starts a path (followed by `\`, `/` or the
/// end) put back as `<drive letter>:`, and any other whole-path `scratch` removed. In JSON
/// text (`\\` for each `\`) the escaped spelling is found and put back too.
pub fn unscratch(b: &[u8], scratch: &[u8]) -> Vec<u8> {
    if scratch.is_empty() {
        return b.to_vec();
    }
    let escaped: Vec<u8> = scratch
        .iter()
        .flat_map(|&c| if c == b'\\' { vec![c, c] } else { vec![c] })
        .collect();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    'scan: while i < b.len() {
        for (needle, sep) in [(scratch, &b"\\"[..]), (escaped.as_slice(), &b"\\\\"[..])] {
            if !b[i..].starts_with(needle) {
                continue;
            }
            let rest = &b[i + needle.len()..];
            if let Some([d, after @ ..]) = rest.strip_prefix(sep)
                && d.is_ascii_alphabetic()
                && matches!(after.first(), None | Some(b'\\' | b'/'))
            {
                out.extend_from_slice(&[*d, b':']);
                i += needle.len() + sep.len() + 1;
                continue 'scan;
            }
            if matches!(rest.first(), None | Some(b'\\' | b'/')) {
                i += needle.len();
                continue 'scan;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    out
}

/// What rustc on a Unix client names absolute path `p` under the client's remaps `remaps`
/// (FROM, TO; rustc applies the last that matches): the last FROM that is a whole-component
/// prefix of `p` gives TO, then the rest of `p` after a `/` (none when TO ends with one);
/// `None` if no remap covers `p`.
pub fn unix_remapped(remaps: &[(&str, &str)], p: &str) -> Option<String> {
    let comps = |s: &str| -> Vec<String> {
        s.split('/')
            .filter(|c| !c.is_empty() && *c != ".")
            .map(str::to_string)
            .collect()
    };
    let have = comps(p);
    for (from, to) in remaps.iter().rev() {
        let want = comps(from);
        if !from.starts_with('/') || want.len() > have.len() || have[..want.len()] != want[..] {
            continue;
        }
        let rest = have[want.len()..].join("/");
        return Some(if rest.is_empty() {
            to.to_string()
        } else if to.ends_with('/') {
            format!("{to}{rest}")
        } else {
            format!("{to}/{rest}")
        });
    }
    None
}

/// For a Unix client's job in the Windows `scratch` dir: for each of `files` (client paths)
/// that the client's `remaps` cover, (where it sits in the job, the name rustc gives it on the
/// client): the remaps that make the peer's rustc write the client's names, whatever
/// separators the peer joins a file's path with.
pub fn unix_names(scratch: &str, files: &[&str], remaps: &[(&str, &str)]) -> Vec<(String, String)> {
    (files.iter())
        .filter_map(|f| Some((format!("{scratch}{f}"), unix_remapped(remaps, f)?)))
        .collect()
}

/// `p` compared as either machine reads it: `\` as `/`, repeated `/` once.
pub fn loose(p: &str) -> String {
    let mut out = String::with_capacity(p.len());
    for c in p.chars().map(|c| if c == '\\' { '/' } else { c }) {
        if !(c == '/' && out.ends_with('/')) {
            out.push(c);
        }
    }
    out
}

/// Characters that end a path in a diagnostic or a `.d`: whitespace, quotes and brackets,
/// `:` (a line number follows) and `,` or `;`.
fn ends_path(b: u8) -> bool {
    b.is_ascii_whitespace() || b"\"'()[]<>,;:|".contains(&b)
}

/// `b` (a Unix client's job output) with each whole-path occurrence of the job's `scratch`
/// dir removed and the rest of that path given `/` between components, so it names the client's
/// paths as the client writes them. In JSON text (`\\` for each `\`) the escaped spelling is
/// found and rewritten too. A `\` before a space stays: the `.d` escapes spaces so.
pub fn back_to_unix(b: &[u8], scratch: &[u8]) -> Vec<u8> {
    rewrite(b, scratch, &|b, i| ends_path(b[i]))
}

/// [`back_to_unix`] of a `.d`: a path there ends at a space (one of its own is escaped) or at
/// the `:` after a target, whatever else it holds (`a (b)`, `c,d`).
pub fn dep_info_to_unix(b: &[u8], scratch: &[u8]) -> Vec<u8> {
    rewrite(b, scratch, &|b, i| {
        let space = |c: Option<&u8>| c.is_none_or(u8::is_ascii_whitespace);
        space(b.get(i)) || (b[i] == b':' && space(b.get(i + 1)))
    })
}

/// [`back_to_unix`], each path ending where `ends` says of the text and a place in it.
fn rewrite(b: &[u8], scratch: &[u8], ends: &dyn Fn(&[u8], usize) -> bool) -> Vec<u8> {
    if scratch.is_empty() {
        return b.to_vec();
    }
    let escaped: Vec<u8> = scratch
        .iter()
        .flat_map(|&c| if c == b'\\' { vec![c, c] } else { vec![c] })
        .collect();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let found = [(escaped.as_slice(), true), (scratch, false)]
            .into_iter()
            .find(|(n, _)| {
                b[i..].starts_with(n)
                    && matches!(b.get(i + n.len()), Some(b'/' | b'\\'))
                    && !i
                        .checked_sub(1)
                        .is_some_and(|j| !ends_path(b[j]) && b[j] != b'=')
            });
        let Some((needle, json)) = found else {
            out.push(b[i]);
            i += 1;
            continue;
        };
        i += needle.len();
        while i < b.len() && !ends(b, i) {
            if b[i] == b'\\' && b.get(i + 1) == Some(&b' ') {
                out.extend_from_slice(b"\\ ");
                i += 2;
            } else if b[i] == b'\\' {
                out.push(b'/');
                i += if json && b.get(i + 1) == Some(&b'\\') {
                    2
                } else {
                    1
                };
            } else {
                out.push(b[i]);
                i += 1;
            }
        }
    }
    out
}

/// `Ok` if every file the peer's `.d` (`dep_info`, as rustc wrote it in the job) lists is one
/// of `named` (where [`unix_names`] put a file), by [`loose`] text: a file rustc read under
/// another spelling got no name of the client's, and would carry the peer's separators.
pub fn names_cover(dep_info: &[u8], named: &[String]) -> Result<(), String> {
    let d = crate::depinfo::parse_dep_file(dep_info).map_err(|e| format!("its .d: {e}"))?;
    let named: std::collections::HashSet<String> = named.iter().map(|n| loose(n)).collect();
    for f in d.info().files {
        let f = f.display().to_string();
        if !named.contains(&loose(&f)) {
            return Err(format!("read {f}, which no remap named as the client does"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drive_paths_sit_under_the_scratch_dir_and_come_back() {
        let s = r"D:\m\scratch\1-1";
        assert_eq!(scratched(s, r"C:\w\src"), r"D:\m\scratch\1-1\C\w\src");
        assert_eq!(scratched(s, r"\x"), r"D:\m\scratch\1-1\x");
        let pairs = vec![
            (r"C:\w".to_string(), scratched(s, r"C:\w")),
            (r"C:\w\t".to_string(), scratched(s, r"C:\w\t")),
        ];
        assert_eq!(
            prefix(r"dependency=C:\w\t\debug\deps", &pairs),
            r"dependency=D:\m\scratch\1-1\C\w\t\debug\deps"
        );
        assert_eq!(prefix(r"C:\w", &pairs), r"D:\m\scratch\1-1\C\w");
        assert_eq!(prefix(r"C:\wx\y", &pairs), r"C:\wx\y");
        assert_eq!(prefix(r"E:\C:\w", &pairs), r"E:\C:\w");
        let text = format!(r"error at {s}\C\w\src\lib.rs:3 and {s}\tmp");
        assert_eq!(
            String::from_utf8(unscratch(text.as_bytes(), s.as_bytes())).unwrap(),
            r"error at C:\w\src\lib.rs:3 and \tmp"
        );
    }

    /// In JSON text (`\\` for each `\`) the scratch dir is found escaped too: a drive path
    /// comes back as the client's, escaped as it was, and any other path loses the dir.
    #[test]
    fn json_escaped_scratch_comes_back() {
        let s = r"C:\s\j";
        let line = r#"{"artifact":"C:\\s\\j\\C\\w\\t\\libfoo.rmeta","emit":"metadata"}"#;
        assert_eq!(
            String::from_utf8(unscratch(line.as_bytes(), s.as_bytes())).unwrap(),
            r#"{"artifact":"C:\\w\\t\\libfoo.rmeta","emit":"metadata"}"#
        );
        let text = r#"["C:\\s\\j\\D\\x", "C:\\s\\j/x", "C:\\s\\j\\tmp\\a", "C:\\s\\jk"]"#;
        assert_eq!(
            String::from_utf8(unscratch(text.as_bytes(), s.as_bytes())).unwrap(),
            r#"["D:\\x", "/x", "\\tmp\\a", "C:\\s\\jk"]"#
        );
    }

    /// A Unix client's files are named as the client's remaps name them, each by a remap of
    /// its own; what the peer writes comes back with `/` between components.
    #[test]
    fn unix_client_paths_on_a_windows_peer() {
        let remaps = [
            ("/home/a/.cargo", "/home/a/.cargo"),
            ("/w", "/mmrc-src"),
            ("/w/t", "/mmrc-target/"),
        ];
        assert_eq!(
            unix_remapped(&remaps, "/home/a/.cargo/registry/src/x/foo/src/lib.rs").as_deref(),
            Some("/home/a/.cargo/registry/src/x/foo/src/lib.rs")
        );
        assert_eq!(
            unix_remapped(&remaps, "/w/src/a.rs").as_deref(),
            Some("/mmrc-src/src/a.rs")
        );
        assert_eq!(
            unix_remapped(&remaps, "/w/t/x.rs").as_deref(),
            Some("/mmrc-target/x.rs")
        );
        assert_eq!(unix_remapped(&remaps, "/w").as_deref(), Some("/mmrc-src"));
        assert_eq!(unix_remapped(&remaps, "/wx/a.rs"), None);
        assert_eq!(unix_remapped(&remaps, "/elsewhere/a.rs"), None);
        let s = r"D:\m\scratch\1-1";
        let named = unix_names(s, &["/w/src/a.rs", "/elsewhere/b.rs"], &remaps);
        assert_eq!(
            named,
            vec![(format!("{s}/w/src/a.rs"), "/mmrc-src/src/a.rs".to_string())]
        );

        // Diagnostics, JSON and a `.d`, as a Windows rustc writes them.
        let text = format!(r"error at {s}/w/src\sub.rs:3:5, see {s}\w\t\x");
        assert_eq!(
            String::from_utf8(back_to_unix(text.as_bytes(), s.as_bytes())).unwrap(),
            "error at /w/src/sub.rs:3:5, see /w/t/x"
        );
        let json = format!(
            r#"{{"artifact":"{}/w/t/debug/deps\\libfoo.rmeta"}}"#,
            s.replace('\\', r"\\")
        );
        assert_eq!(
            String::from_utf8(back_to_unix(json.as_bytes(), s.as_bytes())).unwrap(),
            r#"{"artifact":"/w/t/debug/deps/libfoo.rmeta"}"#
        );
        let d = format!("{s}/w/t/x.rmeta: {s}/w/src\\my\\ file.rs\n");
        assert_eq!(
            String::from_utf8(back_to_unix(d.as_bytes(), s.as_bytes())).unwrap(),
            "/w/t/x.rmeta: /w/src/my\\ file.rs\n"
        );
        // A `.d`'s paths end at a space or the target's `:`, whatever else they hold.
        let d = format!("{s}/w/t/x.rmeta: {s}/w/a\\ (b)\\c,d\\e.rs\n");
        assert_eq!(
            String::from_utf8(dep_info_to_unix(d.as_bytes(), s.as_bytes())).unwrap(),
            "/w/t/x.rmeta: /w/a\\ (b)/c,d/e.rs\n"
        );
        // Not a whole path: a longer name, or inside another path.
        let other = format!(r"{s}x/w and C:\x{s}/w");
        assert_eq!(
            String::from_utf8(back_to_unix(other.as_bytes(), s.as_bytes())).unwrap(),
            other
        );

        let dep = format!("{s}/w/t/x.rmeta: {s}/w/src/lib.rs {s}/w/src\\sub.rs\n");
        let have = vec![format!("{s}/w/src/lib.rs"), format!("{s}/w/src/sub.rs")];
        assert_eq!(names_cover(dep.as_bytes(), &have), Ok(()));
        let err = names_cover(dep.as_bytes(), &have[..1]).unwrap_err();
        assert!(err.contains("sub.rs"), "{err}");
    }
}
