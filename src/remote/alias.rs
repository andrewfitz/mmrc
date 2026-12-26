//! A program that keeps a path of its machine as text (`env!("CARGO_MANIFEST_DIR")`, by which a
//! test finds its data), compiled on a peer: there the variable has two values. A macro, or an
//! `include_str!`, that looks for files by it needs the peer's; the text in the program must be
//! the client's. So the peer compiles a copy of the source in which each such `env!` outside an
//! include names another variable, one letter for one letter, that holds the client's path. No
//! byte of the source moves: lines, columns and spans stay what they are.
//!
//! Only for a program: a library's exported macros may hold the `env!`, and would take the other
//! name with them into the crates that use it.

/// The variable that stands in for `name`: as long, and its own for each. `None` for a name too
/// short to have one nobody uses.
pub fn alias(name: &str) -> Option<String> {
    if name.len() < 6 || !name.is_ascii() {
        return None;
    }
    let mut letters = blake3::Hasher::new_derive_key("mmrc variable alias")
        .update(name.as_bytes())
        .finalize_xof();
    let mut b = vec![0u8; name.len() - 2];
    letters.fill(&mut b);
    let rest: String = b.iter().map(|b| char::from(b'A' + b % 26)).collect();
    Some(format!("M_{rest}"))
}

/// The names in `env` that hold a path under one of `roots` and have an [`alias`].
pub fn names(env: &[(String, String)], holds: &dyn Fn(&str) -> bool) -> Vec<String> {
    (env.iter())
        .filter(|(k, v)| holds(v) && alias(k).is_some_and(|a| env.iter().all(|(k, _)| *k != a)))
        .map(|(k, _)| k.clone())
        .collect()
}

fn word(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// `text[at..]` past white space.
fn skip(text: &[u8], mut at: usize) -> usize {
    while text.get(at).is_some_and(u8::is_ascii_whitespace) {
        at += 1;
    }
    at
}

/// Past the bracket that closes the one at `at`; the text's end if none does. Brackets in a
/// string don't count; those in a comment do, which at worst leaves an `env!` as it is.
fn past(text: &[u8], at: usize) -> usize {
    let (mut depth, mut i) = (0usize, at);
    while i < text.len() {
        match text[i] {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return i + 1;
                }
            }
            b'"' => {
                i += 1;
                while i < text.len() && text[i] != b'"' {
                    i += 1 + usize::from(text[i] == b'\\');
                }
            }
            _ => {}
        }
        i += 1;
    }
    text.len()
}

/// The macro called at `at`, where a word of `text` begins: its name, and where its bracket is.
fn called(text: &[u8], at: usize) -> Option<(&[u8], usize)> {
    let mut end = at;
    while text.get(end).copied().is_some_and(word) {
        end += 1;
    }
    let bang = skip(text, end);
    let open = skip(text, bang + 1);
    (text.get(bang) == Some(&b'!') && matches!(text.get(open), Some(b'(' | b'[' | b'{')))
        .then(|| (&text[at..end], open))
}

/// `source` with the [`alias`] of each of `names` where it reads that variable as text:
/// `env!("NAME")` and `option_env!("NAME")`, but not in the arguments of a macro that includes
/// files (`include_str!`, `include_dir!`, ...). `None` if it does so nowhere.
pub fn rewritten(source: &[u8], names: &[String]) -> Option<Vec<u8>> {
    memchr::memmem::find(source, b"env")?;
    let mut out: Option<Vec<u8>> = None;
    let mut i = 0;
    while i < source.len() {
        if !word(source[i]) {
            i += 1;
            continue;
        }
        let Some((name, open)) = called(source, i) else {
            while source.get(i).copied().is_some_and(word) {
                i += 1;
            }
            continue;
        };
        if name.starts_with(b"include") {
            i = past(source, open);
            continue;
        }
        i = open + 1;
        if name != b"env" && name != b"option_env" {
            continue;
        }
        let quote = skip(source, open + 1);
        let named = (names.iter()).find(|n| {
            let rest = source.get(quote..).and_then(|r| r.strip_prefix(b"\""));
            let rest = rest.and_then(|r| r.strip_prefix(n.as_bytes()));
            rest.is_some_and(|r| r.starts_with(b"\""))
        });
        if let Some(n) = named
            && let Some(a) = alias(n)
        {
            let out = out.get_or_insert_with(|| source.to_vec());
            out[quote + 1..quote + 1 + n.len()].copy_from_slice(a.as_bytes());
        }
    }
    out
}

/// Whether what `a` compiles can have its path variables under an [`alias`]: a program, a test, or
/// another crate no Rust crate uses.
pub fn takes(a: &crate::args::RustcArgs) -> bool {
    use crate::args::CrateType::{Dylib, Lib, Rlib};
    a.test || !(a.crate_types.iter()).any(|t| matches!(t, Lib | Rlib | Dylib))
}

/// The `.d` `text` with the names back that `names` have there. A variable read both ways is
/// listed once.
pub fn restored_dep_info(text: &[u8], names: &[String]) -> Vec<u8> {
    let text = restored(text, names);
    let mut seen = std::collections::HashSet::new();
    (text.split_inclusive(|&b| b == b'\n'))
        .filter(|l| !l.starts_with(b"# env-dep:") || seen.insert(*l))
        .flatten()
        .copied()
        .collect()
}

/// `text` (a message of the compiler's, a `.d`) with the names back that `names` have there.
pub fn restored(text: &[u8], names: &[String]) -> Vec<u8> {
    let mut out = text.to_vec();
    for n in names {
        let Some(a) = alias(n) else { continue };
        let at: Vec<usize> = memchr::memmem::find_iter(&out, a.as_bytes()).collect();
        for i in at {
            out[i..i + n.len()].copy_from_slice(n.as_bytes());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const DIR: &str = "CARGO_MANIFEST_DIR";

    fn told(source: &str) -> Option<String> {
        let names = [DIR.to_string(), "OUT_DIR".to_string()];
        rewritten(source.as_bytes(), &names).map(|b| String::from_utf8(b).unwrap())
    }

    #[test]
    fn an_alias_is_as_long_and_a_variables_name() {
        let a = alias(DIR).unwrap();
        assert_eq!(a.len(), DIR.len());
        assert_eq!(alias(DIR), Some(a.clone()), "the same each time");
        assert!(a.bytes().all(|b| b.is_ascii_uppercase() || b == b'_'));
        assert_ne!(alias("OUT_DIR").unwrap(), "OUT_DIR");
        assert_eq!(alias("DIR"), None);
    }

    #[test]
    fn text_gets_the_alias_and_an_include_does_not() {
        let a = alias(DIR).unwrap();
        let text = |n: &str| {
            format!(
                "const ROOT: &str = env!(\"{n}\");\nlet p = concat!(env! ( \"{n}\" , \"why\"), \
                 \"/x)\");\nlet o = option_env![\"{n}\"];\n"
            )
        };
        assert_eq!(told(&text(DIR)), Some(text(&a)));
        for kept in [
            "include_str!(concat!(env!(\"CARGO_MANIFEST_DIR\"), \"/a.txt\"))",
            "include_bytes ! [concat!(\n env!(\"CARGO_MANIFEST_DIR\"),\n \"/)\")]",
            "include!(concat!(env!(\"OUT_DIR\"), \"/gen.rs\"));",
            "include_dir!(env!(\"CARGO_MANIFEST_DIR\"))",
            "env!(\"CARGO_PKG_NAME\")",
            "std::env::var(\"CARGO_MANIFEST_DIR\")",
            "my_env!(\"CARGO_MANIFEST_DIR\")",
            "// env vars",
            "",
        ] {
            assert_eq!(told(kept), None, "{kept}");
        }
        // Both in one file.
        let both = |n: &str| {
            format!(
                "const T: &str = include_str!(concat!(env!(\"{DIR}\"), \"/\\\")\"));\n\
                 fn d() -> &'static str {{ env!(\"{n}\") }}"
            )
        };
        assert_eq!(told(&both(DIR)), Some(both(&a)));
        // An unclosed include, and an `env!` at the very end.
        assert_eq!(told("include_str!(env!(\"OUT_DIR\")"), None);
        assert_eq!(told("env!("), None);
        assert_eq!(told("env!"), None);
    }

    #[test]
    fn messages_get_the_names_back() {
        let a = alias(DIR).unwrap();
        let names = [DIR.to_string()];
        let said = format!("env!(\"{a}\") and {a}");
        assert_eq!(
            restored(said.as_bytes(), &names),
            format!("env!(\"{DIR}\") and {DIR}").as_bytes()
        );
        assert_eq!(restored(b"nothing", &names), b"nothing");
        let d = format!("a: b\n\n# env-dep:{DIR}=/w\n# env-dep:{a}=/w\n# env-dep:X=1\n");
        assert_eq!(
            restored_dep_info(d.as_bytes(), &names),
            format!("a: b\n\n# env-dep:{DIR}=/w\n# env-dep:X=1\n").as_bytes()
        );
    }

    #[test]
    fn variables_with_a_path_of_the_client() {
        let env = [
            ("CARGO_MANIFEST_DIR", "/w/app"),
            ("OUT_DIR", "/t/out"),
            ("DIR", "/w"),
            ("CARGO_PKG_NAME", "app"),
        ]
        .map(|(k, v)| (k.to_string(), v.to_string()));
        assert_eq!(
            names(&env, &|v| v.starts_with('/')),
            [DIR.to_string(), "OUT_DIR".to_string()]
        );
    }
}
