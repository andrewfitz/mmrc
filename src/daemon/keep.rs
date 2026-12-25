//! Small state files the daemon keeps across restarts in its state dir: each one a header (a
//! magic, the file's kind, its format, when it was written, the body's length and a checksum
//! of the body) and a postcard body.
//!
//! A write goes to a temp file beside the target and is renamed over it, so a reader sees the
//! old file or the new one, never a part. A file that is missing, of another kind or format,
//! cut short, whose checksum fails, or that was written longer ago than the reader accepts (or
//! in the future) reads as nothing: the state starts empty.

use serde::Serialize;
use serde::de::DeserializeOwned;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// The first bytes of every such file.
const MAGIC: &[u8; 4] = b"mmrk";
/// Magic, kind, format, written (u64), length (u32), checksum (16 bytes).
const HEADER: usize = 4 + 1 + 1 + 8 + 4 + 16;

/// What a file holds: its kind byte and its format.
#[derive(Clone, Copy, Debug)]
pub struct Kind {
    pub tag: u8,
    pub format: u8,
    /// A file written longer ago than this is ignored.
    pub max_age: Duration,
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn checksum(body: &[u8]) -> [u8; 16] {
    let h = blake3::hash(body);
    let mut out = [0u8; 16];
    out.copy_from_slice(&h.as_bytes()[..16]);
    out
}

/// `value` as a file of `kind`'s, written now.
pub fn encode<T: Serialize>(kind: Kind, value: &T) -> Option<Vec<u8>> {
    let body = postcard::to_stdvec(value).ok()?;
    let len = u32::try_from(body.len()).ok()?;
    let mut out = Vec::with_capacity(HEADER + body.len());
    out.extend_from_slice(MAGIC);
    out.push(kind.tag);
    out.push(kind.format);
    out.extend_from_slice(&now_secs().to_le_bytes());
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(&checksum(&body));
    out.extend_from_slice(&body);
    Some(out)
}

/// What `bytes` hold as a file of `kind`'s, read at `now` (seconds since the epoch); `None`
/// for anything else (see the module).
pub fn decode<T: DeserializeOwned>(kind: Kind, bytes: &[u8], now: u64) -> Option<T> {
    if bytes.len() < HEADER || &bytes[..4] != MAGIC {
        return None;
    }
    if bytes[4] != kind.tag || bytes[5] != kind.format {
        return None;
    }
    let written = u64::from_le_bytes(bytes[6..14].try_into().ok()?);
    let len = u32::from_le_bytes(bytes[14..18].try_into().ok()?) as usize;
    let body = &bytes[HEADER..];
    if body.len() != len || bytes[18..34] != checksum(body) {
        return None;
    }
    // A minute of clock skew is allowed into the future.
    if written > now.saturating_add(60) || now.saturating_sub(written) > kind.max_age.as_secs() {
        return None;
    }
    postcard::from_bytes(body).ok()
}

/// Write `value` to `path` as a file of `kind`'s: to a temp file beside it, then renamed.
pub fn save<T: Serialize>(path: &Path, kind: Kind, value: &T) -> std::io::Result<()> {
    let bytes = encode(kind, value)
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidData, "not encodable"))?;
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let tmp = path.with_file_name(format!(".{name}.{}.tmp", std::process::id()));
    if let Err(e) = std::fs::write(&tmp, &bytes).and_then(|()| std::fs::rename(&tmp, path)) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

/// What the file at `path` holds as a file of `kind`'s; `None` for anything else.
pub fn load<T: DeserializeOwned>(path: &Path, kind: Kind) -> Option<T> {
    let bytes = std::fs::read(path).ok()?;
    let v = decode(kind, &bytes, now_secs());
    if v.is_none() {
        tracing::debug!("{}: unreadable or stale, ignored", path.display());
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    const K: Kind = Kind {
        tag: 9,
        format: 1,
        max_age: Duration::from_secs(3600),
    };

    #[test]
    fn a_file_reads_back_what_was_saved() {
        let td = tempfile::tempdir().unwrap();
        let p = td.path().join("f");
        save(&p, K, &vec![(1u32, "a".to_string())]).unwrap();
        let got: Vec<(u32, String)> = load(&p, K).unwrap();
        assert_eq!(got, [(1, "a".to_string())]);
        // No temp file left.
        assert_eq!(std::fs::read_dir(td.path()).unwrap().count(), 1);
    }

    #[test]
    fn corrupt_short_foreign_and_stale_files_read_as_nothing() {
        let good = encode(K, &7u64).unwrap();
        let now = now_secs();
        assert_eq!(decode::<u64>(K, &good, now), Some(7));
        // A flipped body byte fails the checksum.
        let mut bad = good.clone();
        *bad.last_mut().unwrap() ^= 1;
        assert_eq!(decode::<u64>(K, &bad, now), None);
        // Cut short.
        assert_eq!(decode::<u64>(K, &good[..good.len() - 1], now), None);
        assert_eq!(decode::<u64>(K, &good[..10], now), None);
        // Another kind or format.
        let other = Kind { tag: 8, ..K };
        assert_eq!(decode::<u64>(other, &good, now), None);
        let newer = Kind { format: 2, ..K };
        assert_eq!(decode::<u64>(newer, &good, now), None);
        // Too old, or from the future.
        assert_eq!(decode::<u64>(K, &good, now + 3601), None);
        assert_eq!(decode::<u64>(K, &good, now.saturating_sub(120)), None);
        // Garbage.
        assert_eq!(decode::<u64>(K, b"hello world, not a kept file", now), None);
    }
}
