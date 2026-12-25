//! The members of an `ar` archive (an rlib), as rustc writes them: the BSD variant (long
//! names as `#1/<len>` before the data) and the GNU one (long names in a `//` table, names
//! ending in `/`). Only names, offsets and sizes are read; the symbol tables are skipped.

use std::io::{self, Read, Seek, SeekFrom};

const MAGIC: &[u8; 8] = b"!<arch>\n";
const HEADER: u64 = 60;

/// One member: its name, and where its data is in the archive.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Member {
    pub name: String,
    pub offset: u64,
    pub size: u64,
}

/// The members of the archive `r` (of `len` bytes), in order. Not an archive, or a header
/// that runs past the end, is `InvalidData`.
pub fn members<R: Read + Seek>(r: &mut R, len: u64) -> io::Result<Vec<Member>> {
    first_members(r, len, usize::MAX)
}

/// [`members`], at most the first `most` (an rlib's metadata is its first).
pub fn first_members<R: Read + Seek>(r: &mut R, len: u64, most: usize) -> io::Result<Vec<Member>> {
    let bad = |what: &str| io::Error::new(io::ErrorKind::InvalidData, what.to_string());
    let mut magic = [0u8; 8];
    r.seek(SeekFrom::Start(0))?;
    r.read_exact(&mut magic)?;
    if &magic != MAGIC {
        return Err(bad("not an ar archive"));
    }
    let mut at = MAGIC.len() as u64;
    let mut names: Vec<u8> = Vec::new();
    let mut out = Vec::new();
    while out.len() < most && at + HEADER <= len {
        let mut h = [0u8; HEADER as usize];
        r.seek(SeekFrom::Start(at))?;
        r.read_exact(&mut h)?;
        if &h[58..60] != b"`\n" {
            return Err(bad("an ar member header"));
        }
        let field = |b: &[u8]| String::from_utf8_lossy(b).trim_end().to_string();
        let size: u64 = field(&h[48..58])
            .parse()
            .map_err(|_| bad("an ar member size"))?;
        let data = at + HEADER;
        if data.checked_add(size).is_none_or(|end| end > len) {
            return Err(bad("an ar member past the end"));
        }
        let raw = field(&h[0..16]);
        let (name, offset, len_in) = if let Some(n) = raw.strip_prefix("#1/") {
            let n: u64 = n.parse().map_err(|_| bad("a BSD ar name length"))?;
            if n > size {
                return Err(bad("a BSD ar name past its member"));
            }
            let mut b = vec![0u8; n as usize];
            r.read_exact(&mut b)?;
            let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
            (
                String::from_utf8_lossy(&b[..end]).into_owned(),
                data + n,
                size - n,
            )
        } else if raw == "//" {
            names = vec![0u8; size as usize];
            r.read_exact(&mut names)?;
            (String::new(), data, size)
        } else if let Some(i) = raw.strip_prefix('/').and_then(|i| i.parse::<usize>().ok()) {
            let rest = names.get(i..).ok_or_else(|| bad("a GNU ar name offset"))?;
            let end = rest
                .iter()
                .position(|&c| c == b'\n' || c == 0)
                .unwrap_or(rest.len());
            let name = String::from_utf8_lossy(&rest[..end]);
            (name.trim_end_matches('/').to_string(), data, size)
        } else {
            (raw.trim_end_matches('/').to_string(), data, size)
        };
        let table = name.is_empty()
            || name.starts_with("__.SYMDEF")
            || raw == "/"
            || raw == "/SYM64/"
            || raw == "//";
        if !table {
            out.push(Member {
                name,
                offset,
                size: len_in,
            });
        }
        at = data + size;
        at += at % 2;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header(name: &str, size: usize) -> Vec<u8> {
        let mut h = format!("{name:<16}{:<12}{:<6}{:<6}{:<8}{size:<10}", 0, 0, 0, 644).into_bytes();
        h.extend_from_slice(b"`\n");
        assert_eq!(h.len(), 60);
        h
    }

    fn pad(a: &mut Vec<u8>) {
        if a.len() % 2 == 1 {
            a.push(b'\n');
        }
    }

    /// A BSD archive (a symbol table, then long names before their data) and a GNU one (a
    /// symbol table, a long-name table, short and long names): each member's bytes are found
    /// at its offset.
    #[test]
    fn bsd_and_gnu_members() {
        let long = "crate-0123456789abcdef.crate.6f1c2d3e4b5a6978-cgu.0.rcgu.o";
        let (one, two) = (b"first member".to_vec(), b"second, odd".to_vec());

        let mut bsd = MAGIC.to_vec();
        bsd.extend(header("#1/20", 20 + 4));
        bsd.extend(b"__.SYMDEF SORTED\0\0\0\0");
        bsd.extend(b"syms");
        for (name, data) in [("lib.rmeta", &one), (long, &two)] {
            let mut n = name.as_bytes().to_vec();
            n.resize(n.len().div_ceil(8) * 8, 0);
            bsd.extend(header(&format!("#1/{}", n.len()), n.len() + data.len()));
            bsd.extend(&n);
            bsd.extend(data.iter());
            pad(&mut bsd);
        }

        let mut gnu = MAGIC.to_vec();
        gnu.extend(header("/", 4));
        gnu.extend(b"syms");
        let table = format!("{long}/\n");
        gnu.extend(header("//", table.len()));
        gnu.extend(table.as_bytes());
        pad(&mut gnu);
        gnu.extend(header("lib.rmeta/", one.len()));
        gnu.extend(&one);
        pad(&mut gnu);
        gnu.extend(header("/0", two.len()));
        gnu.extend(&two);
        pad(&mut gnu);

        for a in [bsd, gnu] {
            let m = members(&mut io::Cursor::new(&a), a.len() as u64).unwrap();
            let names: Vec<&str> = m.iter().map(|m| m.name.as_str()).collect();
            assert_eq!(names, ["lib.rmeta", long]);
            for (m, data) in m.iter().zip([&one, &two]) {
                let at = m.offset as usize;
                assert_eq!(&a[at..at + m.size as usize], &data[..], "{}", m.name);
            }
        }
        assert!(members(&mut io::Cursor::new(b"not ar"), 6).is_err());
        let mut cut = MAGIC.to_vec();
        cut.extend(header("x.o/", 100));
        cut.extend(b"short");
        assert!(members(&mut io::Cursor::new(&cut), cut.len() as u64).is_err());
    }
}
