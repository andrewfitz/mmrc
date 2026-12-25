//! Paths in LLVM bitcode, as patterns a search for bytes finds. A bitstream packs the
//! characters of a string constant one after another, least significant bit first, from
//! whatever bit it is at: eight bits each (LLVM's abbreviation for byte arrays), seven (for
//! ASCII ending in a zero), or two chunks of six (a record without an abbreviation: arrays in a
//! function's own constants, section names, module assembly). The six-bit alphabet LLVM also
//! has lacks `/` and `\`, so no path is written in it. Metadata strings and symbol names are
//! whole bytes, which the plain path finds.
//!
//! So a path shows as one of a few bit strings at one of eight offsets in a byte, and the whole
//! bytes in between are the same wherever it is: those are the patterns. A few bits at either
//! end are left out, so a pattern can only find too much.

use crate::args::RustcArgs;

/// `paths`, the bytes to look for in the outputs of a compile with `args`, and if those are
/// bitcode ([`RustcArgs::bitcode_only`]) each path's packed forms too.
pub fn with_packed(args: &RustcArgs, mut paths: Vec<Vec<u8>>) -> Vec<Vec<u8>> {
    if args.bitcode_only() {
        let packed: Vec<Vec<u8>> = paths.iter().flat_map(|p| packed(p)).collect();
        paths.extend(packed);
    }
    paths
}

/// The bytes every packed form of `path` has at every bit offset, but its plain bytes.
fn packed(path: &[u8]) -> Vec<Vec<u8>> {
    let fixed = |width: u32| {
        let mut bits = Vec::new();
        for c in path {
            push(&mut bits, u32::from(*c), width);
        }
        bits
    };
    let mut chunks = Vec::new();
    for c in path {
        let mut v = u32::from(*c);
        while v >= 32 {
            push(&mut chunks, (v & 31) | 32, 6);
            v >>= 5;
        }
        push(&mut chunks, v, 6);
    }
    let mut out = Vec::new();
    let ascii = path.is_ascii();
    for (bits, from) in [(fixed(8), 1), (fixed(7), 0), (chunks, 0)]
        .into_iter()
        .enumerate()
        .filter(|(i, _)| *i != 1 || ascii)
        .map(|(_, f)| f)
    {
        for offset in from..8 {
            let whole = whole_bytes(&bits, offset);
            // Too short to tell anything: one that every file has.
            out.push(if whole.is_empty() { vec![0] } else { whole });
        }
    }
    out
}

/// Append the low `width` bits of `v`, the least significant first.
fn push(bits: &mut Vec<bool>, v: u32, width: u32) {
    bits.extend((0..width).map(|i| v >> i & 1 == 1));
}

/// The bytes that `bits` fill whole when the first of them is bit `offset` of a byte.
fn whole_bytes(bits: &[bool], offset: usize) -> Vec<u8> {
    let skip = (8 - offset) % 8;
    bits.get(skip..)
        .unwrap_or_default()
        .as_chunks::<8>()
        .0
        .iter()
        .map(|b| (0..8).fold(0, |v, i| v | u8::from(b[i]) << i))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{Occurrence, classify};
    use std::path::Path;

    /// `text` in a bitstream at bit `offset`, by `width` bits a character.
    fn stream(text: &[u8], width: u32, offset: usize) -> Vec<u8> {
        let mut bits = vec![true; offset];
        for c in text {
            push(&mut bits, u32::from(*c), width);
        }
        bits.resize(bits.len().next_multiple_of(8), true);
        whole_bytes(&bits, 0)
    }

    #[test]
    fn a_path_is_found_at_every_bit() {
        let path = b"/w/some checkout/target";
        let patterns = packed(path);
        assert_eq!(patterns.len(), 7 + 8 + 8);
        let text = [&b"in "[..], path, b"/debug"].concat();
        for width in [7, 8] {
            for offset in 0..8 {
                let hay = stream(&text, width, offset);
                let found = |p: &[u8]| hay.windows(p.len()).any(|w| w == p);
                assert!(
                    found(path) || patterns.iter().any(|p| found(p)),
                    "{width} bits at {offset}"
                );
                let other = stream(b"in /w/some checkouts/target/debug", width, offset);
                assert!(
                    !(patterns.iter()).any(|p| other.windows(p.len()).any(|w| w == &p[..])),
                    "{width} bits at {offset}"
                );
            }
        }
        // Not ASCII: never in seven bits.
        assert_eq!(packed("/w/é".as_bytes()).len(), 7 + 8);
    }

    /// What this rustc writes: a path baked into bitcode as a string, inside a longer one, as a
    /// C string, as an array a function builds, a section's contents and assembly is found in
    /// each, and in a compile without it nothing is.
    #[test]
    fn paths_in_real_bitcode_are_found() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().canonicalize().unwrap();
        let path = "/w/checkout-7f3a/target dir";
        let len = path.len();
        let sources = [
            (
                "str",
                format!("#[inline(never)] pub fn f() -> &'static str {{ {path:?} }}"),
            ),
            (
                "inside",
                format!("pub static S: &str = \"x{path}/debug/build/a-0123/out\";"),
            ),
            (
                "cstr",
                format!("#[inline(never)] pub fn f() -> &'static core::ffi::CStr {{ c{path:?} }}"),
            ),
            (
                "array",
                format!(
                    "#[inline(never)] pub fn f(o: &mut [u8; {len}]) {{ let a = *b{path:?}; \
                     *o = core::hint::black_box(a); }}"
                ),
            ),
            (
                "static",
                format!("#[used] pub static A: [u8; {len}] = *b{path:?};"),
            ),
            (
                "format",
                format!(
                    "#[inline(never)] pub fn f(n: u32) -> String {{ format!(\"{path}/{{n}}\") }}"
                ),
            ),
            (
                "asm",
                format!("core::arch::global_asm!(\".ascii \\\"{path}\\\"\");"),
            ),
            ("plain", "pub fn f() -> &'static str { \"/w\" }".into()),
        ];
        for (name, text) in sources {
            for opt in ["0", "3"] {
                let src = dir.join(format!("{name}.rs"));
                std::fs::write(&src, format!("{text}\n")).unwrap();
                let out = dir.join(format!("lib{name}{opt}.rlib"));
                let argv: Vec<std::ffi::OsString> = [
                    "--crate-type=rlib",
                    "--edition=2021",
                    "-Clinker-plugin-lto",
                    &format!("-Copt-level={opt}"),
                    "--crate-name",
                    name,
                    "-o",
                    out.to_str().unwrap(),
                    src.to_str().unwrap(),
                ]
                .iter()
                .map(Into::into)
                .collect();
                let o = std::process::Command::new("rustc")
                    .args(&argv)
                    .env_remove("RUSTC_WRAPPER")
                    .output()
                    .unwrap();
                assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
                // The bitcode alone: the metadata beside it holds some of these whole.
                let bitcode = dir.join(format!("{name}{opt}.bc"));
                std::fs::write(&bitcode, members(&out)).unwrap();
                let args = crate::args::parse(&argv, &dir).unwrap();
                let needles = with_packed(&args, vec![path.as_bytes().to_vec()]);
                assert_eq!(needles.len(), 1 + 7 + 8 + 8);
                let want = match name {
                    "plain" => Occurrence::None,
                    _ => Occurrence::Bound,
                };
                assert_eq!(
                    classify(&bitcode, &needles).unwrap(),
                    want,
                    "{name} -O{opt}"
                );
            }
        }
    }

    /// The contents of the objects of the rlib at `p`.
    fn members(p: &Path) -> Vec<u8> {
        let data = std::fs::read(p).unwrap();
        let ar = object::read::archive::ArchiveFile::parse(&*data).unwrap();
        let mut out = Vec::new();
        for m in ar.members() {
            let m = m.unwrap();
            if m.name().ends_with(b".o") {
                let body = m.data(&*data).unwrap();
                assert!(
                    body.starts_with(b"BC\xc0\xde") || body.starts_with(b"\xde\xc0\x17\x0b"),
                    "not bitcode"
                );
                out.extend_from_slice(body);
            }
        }
        assert!(!out.is_empty());
        out
    }
}
