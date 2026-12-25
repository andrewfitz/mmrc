//! Content hashing with a stat-keyed memo.

use crate::Digest;

/// BLAKE3 of a byte slice.
pub fn hash_bytes(b: &[u8]) -> Digest {
    *blake3::hash(b).as_bytes()
}

/// Lowercase hex encoding of a digest.
pub fn hex(d: &Digest) -> String {
    d.iter().map(|b| format!("{b:02x}")).collect()
}

use crate::sys::fs::MetadataExt;
use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

/// What tells that a file is as it was: its size, times and file number.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stamp {
    pub(crate) size: u64,
    pub(crate) mtime_ns: i128,
    pub(crate) ino: u64,
    pub(crate) ctime_ns: i128,
}

impl Stamp {
    /// The stamp in a file's metadata `m` and its `st`, read together.
    pub(crate) fn of(m: &std::fs::Metadata, st: &crate::sys::fs::Stat) -> Stamp {
        Stamp {
            size: m.len(),
            mtime_ns: m.mtime() as i128 * 1_000_000_000 + m.mtime_nsec() as i128,
            ino: st.ino,
            ctime_ns: st.ctime_ns,
        }
    }

    /// The stamp of `p` now.
    pub(crate) fn of_path(p: &Path) -> std::io::Result<Stamp> {
        let m = std::fs::metadata(p)?;
        let st = crate::sys::fs::stat_of(p, &m)?;
        Ok(Stamp::of(&m, &st))
    }

    /// The file may still be rewritten without this stamp changing: its ctime is within one
    /// timestamp tick of now (`now_ns`, since the epoch), or ahead of it. Inode times come from
    /// a coarse clock on many systems (one jiffy, at most 10 ms, on Linux before multigrain
    /// timestamps), and from whole seconds on some filesystems (ext4 with small inodes, HFS+,
    /// FAT): a same-size write in the tick of the last one leaves size, mtime, inode and ctime
    /// as they were. ctime can't be set back, so once it is a tick in the past every later
    /// write changes it.
    fn racy(&self, now_ns: i128) -> bool {
        const TICK_NS: i128 = 50_000_000;
        const WHOLE_SECONDS_NS: i128 = 2_000_000_000;
        // No sub-second part: a filesystem that keeps whole seconds (or one chance in 10^9).
        let tick = if self.ctime_ns % 1_000_000_000 == 0 {
            WHOLE_SECONDS_NS
        } else {
            TICK_NS
        };
        now_ns - self.ctime_ns < tick
    }
}

/// Now, in nanoseconds since the epoch (0 before it).
fn now_ns() -> i128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as i128)
}

/// Default bound on memoized paths (about 250 B each).
pub const DEFAULT_CAP: usize = 1_000_000;

/// Thread-safe file hash memo keyed on (size, mtime, inode, ctime).
///
/// A digest is memoized when the stamp is unchanged across the read and the file's ctime is a
/// timestamp tick in the past (see `Stamp::racy`): a file changed just now is hashed again on
/// its next lookup. At most `cap` paths
/// are kept: past it, the least recently used tenth goes. A path found missing is dropped.
#[derive(Debug)]
pub struct HashCache {
    map: Mutex<Memo>,
    cap: usize,
    #[cfg(test)]
    pub(crate) opens: std::sync::atomic::AtomicUsize,
}

#[derive(Debug, Default)]
struct Memo {
    /// Path → (stamp, digest, last use).
    entries: HashMap<PathBuf, (Stamp, Digest, u64)>,
    /// Use counter (the LRU clock).
    tick: u64,
}

impl Memo {
    fn touch(&mut self) -> u64 {
        self.tick += 1;
        self.tick
    }

    fn insert(&mut self, p: &Path, stamp: Stamp, d: Digest, cap: usize) {
        let t = self.touch();
        self.entries.insert(p.to_path_buf(), (stamp, d, t));
        if self.entries.len() > cap {
            // Keep the most recently used 90% of the cap (amortizes the sort).
            let keep = cap - cap / 10;
            let mut ticks: Vec<u64> = self.entries.values().map(|e| e.2).collect();
            let drop_n = ticks.len() - keep;
            let (_, &mut cut, _) = ticks.select_nth_unstable(drop_n - 1);
            self.entries.retain(|_, e| e.2 > cut);
        }
    }
}

impl Default for HashCache {
    fn default() -> Self {
        Self::with_cap(DEFAULT_CAP)
    }
}

impl HashCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// A memo of at most `cap` paths (at least 1).
    pub fn with_cap(cap: usize) -> Self {
        HashCache {
            map: Mutex::new(Memo::default()),
            cap: cap.max(1),
            #[cfg(test)]
            opens: Default::default(),
        }
    }

    /// The stamp `p` is memoized under.
    #[cfg(test)]
    pub(crate) fn memoized(&self, p: &Path) -> Option<Stamp> {
        self.lock().entries.get(p).map(|e| e.0)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Memo> {
        self.map.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Paths memoized.
    pub fn len(&self) -> usize {
        self.lock().entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The stamp of `p`, forgetting it if it no longer exists (deleted target dirs, worktrees).
    fn stat(&self, p: &Path) -> std::io::Result<Stamp> {
        Stamp::of_path(p).inspect_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                self.lock().entries.remove(p);
            }
        })
    }

    /// The memoized digest of `p`, if it was made of a file of stamp `now`.
    fn known(&self, p: &Path, now: &Stamp) -> Option<Digest> {
        let mut m = self.lock();
        let t = m.tick + 1;
        let e = m.entries.get_mut(p).filter(|e| e.0 == *now)?;
        e.2 = t;
        let d = e.1;
        m.tick = t;
        Some(d)
    }

    /// [`Self::hash_file`] of a file whose stamp was just read with its dir's listing
    /// ([`crate::sys::fs::list`]), if it was.
    pub fn hash_listed(&self, p: &Path, stamp: Option<Stamp>) -> std::io::Result<Digest> {
        match stamp.and_then(|s| self.known(p, &s)) {
            Some(d) => Ok(d),
            None => self.hash_file(p),
        }
    }

    /// BLAKE3 of the file contents, memoized when the file did not change while being read. A
    /// large file is hashed on several threads ([`crate::store::hash_path`]).
    pub fn hash_file(&self, p: &Path) -> std::io::Result<Digest> {
        let before = self.stat(p)?;
        if let Some(d) = self.known(p, &before) {
            return Ok(d);
        }
        #[cfg(test)]
        self.opens.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if crate::store::hashed_in_parallel(before.size) {
            let d = crate::store::hash_path(p)?;
            let after = Stamp::of_path(p)?;
            let mut map = self.lock();
            if after == before && !after.racy(now_ns()) {
                map.insert(p, after, d, self.cap);
            } else {
                map.entries.remove(p);
            }
            return Ok(d);
        }
        let mut f = std::fs::File::open(p)?;
        let mut h = blake3::Hasher::new();
        // One byte more than the file has: its end shows in the last read, or the next.
        let room = usize::try_from(before.size).unwrap_or(usize::MAX);
        let mut buf = vec![0u8; room.saturating_add(1).clamp(4096, 256 * 1024)];
        loop {
            let n = f.read(&mut buf)?;
            if n == 0 {
                break;
            }
            h.update(&buf[..n]);
        }
        let d = crate::mark::digest(&h);
        // Re-stat after reading: only memoize if the file did not change underneath us, and
        // can't change now without its stamp changing too.
        let after = Stamp::of(&f.metadata()?, &crate::sys::fs::fstat(&f)?);
        let mut map = self.lock();
        if after == before && !after.racy(now_ns()) {
            map.insert(p, after, d, self.cap);
        } else {
            map.entries.remove(p);
        }
        Ok(d)
    }

    /// Memoize `d` as the digest of `p` under its current stamp (for files the daemon just
    /// restored and so knows the content of). Callers must ensure no concurrent writer is
    /// modifying `p`: a write between the restore and this call would be memoized as `d`, and so
    /// would a same-size one in the same timestamp tick right after (`Stamp::racy`; the unit's
    /// cargo waits on the restore, and only it writes there).
    pub fn record(&self, p: &Path, d: Digest) -> std::io::Result<()> {
        let stamp = self.stat(p)?;
        self.lock().insert(p, stamp, d, self.cap);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::Ordering;

    /// Wait until `p`'s ctime is a timestamp tick in the past.
    fn settle(p: &Path) {
        while Stamp::of_path(p).unwrap().racy(now_ns()) {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    #[test]
    fn rewritten_file_rehashed() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("f");
        let hc = HashCache::new();
        std::fs::write(&p, b"aaaa").unwrap();
        let a = hc.hash_file(&p).unwrap();
        std::fs::write(&p, b"bbbb").unwrap();
        let b = hc.hash_file(&p).unwrap();
        assert_ne!(a, b);
        assert_eq!(b, hash_bytes(b"bbbb"));
    }

    #[test]
    fn recorded_digest_is_used_without_reading() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("f");
        std::fs::write(&p, b"real").unwrap();
        let hc = HashCache::new();
        let fake = [7u8; 32];
        hc.record(&p, fake).unwrap();
        assert_eq!(hc.hash_file(&p).unwrap(), fake);
        assert_eq!(hc.opens.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn unchanged_file_memoized() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("f");
        std::fs::write(&p, b"hello").unwrap();
        settle(&p);
        let hc = HashCache::new();
        let a = hc.hash_file(&p).unwrap();
        let b = hc.hash_file(&p).unwrap();
        assert_eq!(a, b);
        assert_eq!(a, hash_bytes(b"hello"));
        assert_eq!(hc.opens.load(Ordering::SeqCst), 1);
    }

    /// The memo is bounded, keeping the most recently used paths.
    #[test]
    fn cap_enforced_keeping_recently_used() {
        let dir = tempfile::tempdir().unwrap();
        let hc = HashCache::with_cap(10);
        let files: Vec<PathBuf> = (0..100)
            .map(|i| {
                let p = dir.path().join(format!("f{i}"));
                std::fs::write(&p, format!("{i}")).unwrap();
                p
            })
            .collect();
        // Written in order: the last settled, all are.
        settle(&files[99]);
        let file = |i: usize| files[i].clone();
        let keep = file(0);
        hc.hash_file(&keep).unwrap();
        for i in 1..40 {
            hc.hash_file(&file(i)).unwrap();
            assert!(hc.len() <= 10, "{} paths memoized", hc.len());
            // Used all along: never the least recently used.
            hc.hash_file(&keep).unwrap();
        }
        let opens = hc.opens.load(Ordering::SeqCst);
        hc.hash_file(&keep).unwrap();
        assert_eq!(hc.opens.load(Ordering::SeqCst), opens, "still memoized");
        hc.record(&file(99), [1; 32]).unwrap();
        assert!(hc.len() <= 10);
    }

    /// Paths that no longer exist are dropped when encountered.
    #[test]
    fn missing_paths_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let hc = HashCache::new();
        let p = dir.path().join("f");
        std::fs::write(&p, b"x").unwrap();
        settle(&p);
        hc.hash_file(&p).unwrap();
        hc.record(&dir.path().join("other"), [0; 32]).unwrap_err();
        assert_eq!(hc.len(), 1);
        std::fs::remove_file(&p).unwrap();
        assert!(hc.hash_file(&p).is_err());
        assert!(hc.is_empty());
    }

    /// A file changed within a timestamp tick of its hash is not memoized. Where inode times
    /// come from a coarse clock (Linux before multigrain timestamps: one jiffy; whole-second
    /// filesystems), a same-size rewrite in that tick would keep its stamp and the memo would
    /// serve the old digest. Once its ctime has settled it is memoized.
    #[test]
    fn just_changed_file_not_memoized_until_settled() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("f");
        std::fs::write(&p, b"aaaa").unwrap();
        let hc = HashCache::new();
        hc.hash_file(&p).unwrap();
        hc.hash_file(&p).unwrap();
        assert_eq!(hc.opens.load(Ordering::SeqCst), 2, "memoized while racy");
        settle(&p);
        hc.hash_file(&p).unwrap();
        hc.hash_file(&p).unwrap();
        assert_eq!(hc.opens.load(Ordering::SeqCst), 3, "settled: memoized");
    }

    #[test]
    fn hashcache_is_send_sync() {
        fn assert_ss<T: Send + Sync>() {}
        assert_ss::<HashCache>();
    }
}
