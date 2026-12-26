//! Emptying a store: at once by its daemon, while compiles go on using it ([`Store::set_aside`]),
//! or file by file by another process ([`clean_root`]).
//!
//! Neither removes a dir compiles write into: a shard dir removed file by file is never empty for
//! long, and one that is gone fails the write that was about to put its file there.

use super::*;

/// What clearing stores deleted so far, counted as it goes.
#[derive(Debug, Default)]
pub struct Cleared {
    freed: AtomicU64,
    failed: AtomicU64,
    /// The first failure.
    why: Mutex<Option<String>>,
}

impl Cleared {
    /// Bytes of the files deleted.
    pub fn freed(&self) -> u64 {
        self.freed.load(Ordering::Relaxed)
    }

    /// What could not be deleted, if anything: how much, and the first reason.
    pub fn failures(&self) -> Option<String> {
        let why = lock(&self.why).clone()?;
        Some(match self.failed.load(Ordering::Relaxed) {
            0 | 1 => format!("could not delete {why}"),
            n => format!("could not delete {n} files, the first {why}"),
        })
    }

    /// `what` could not be deleted.
    pub fn fail(&self, what: &Path, e: &io::Error) {
        self.failed.fetch_add(1, Ordering::Relaxed);
        lock(&self.why).get_or_insert_with(|| format!("{}: {e}", what.display()));
    }

    /// Delete the file `p`, or the dir with all in it (nothing the store makes). Links are not
    /// followed.
    fn delete(&self, p: &Path, is_dir: bool) {
        let (size, res) = if is_dir {
            (crate::fsutil::dir_size(p), fs::remove_dir_all(p))
        } else {
            let size = fs::symlink_metadata(p).map_or(0, |m| m.len());
            (size, crate::sys::fs::remove_file(p))
        };
        match res {
            Ok(()) => drop(self.freed.fetch_add(size, Ordering::Relaxed)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => self.fail(p, &e),
        }
    }

    /// Delete everything in `dir`, not `dir` itself.
    fn empty(&self, dir: &Path) {
        match fs::read_dir(dir) {
            Ok(rd) => {
                for e in rd.flatten() {
                    self.delete(&e.path(), e.file_type().is_ok_and(|t| t.is_dir()));
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => self.fail(dir, &e),
        }
    }
}

/// `p` is a dir, not a link to one.
fn real_dir(p: &Path) -> bool {
    fs::symlink_metadata(p).is_ok_and(|m| m.is_dir())
}

/// The trees of the store at `root` that are there, and their parts: entries before the blobs
/// they use.
fn parts(root: &Path) -> Vec<(bool, Kind, PathBuf)> {
    let mut out = Vec::new();
    for sealed in [false, true] {
        let base = if sealed {
            root.join(SEALED)
        } else {
            root.to_path_buf()
        };
        // A sealed tree that is a link is not looked into.
        if real_dir(&base) {
            for kind in [Kind::Entry, Kind::Manifest, Kind::Blob] {
                let dir = base.join(part_of(kind));
                if real_dir(&dir) {
                    out.push((sealed, kind, dir));
                }
            }
        }
    }
    out
}

/// Whether `name` is one the store gives a file: `<64 hex>`, or `<64 hex>.json`.
fn file_name(name: &str) -> bool {
    parse_hex(name.strip_suffix(".json").unwrap_or(name)).is_some()
}

/// Delete the files of the store at `root` one by one, whoever else uses it: what is written
/// meanwhile may stay. Only what the store names its files is deleted (what is in shard dirs, and
/// files named for a digest), the dirs stay, and a part that is not a real dir (a link) is not
/// looked into.
pub fn clean_root(root: &Path, cleared: &Cleared) {
    for (_, _, dir) in parts(root) {
        let shards: Vec<PathBuf> = match fs::read_dir(&dir) {
            Ok(rd) => (rd.flatten())
                .filter_map(|e| {
                    let name = e.file_name();
                    let name = name.to_string_lossy();
                    let is_dir = e.file_type().is_ok_and(|t| t.is_dir());
                    if !is_dir && file_name(&name) {
                        cleared.delete(&e.path(), false);
                    }
                    (is_dir && shard_name(&name)).then(|| e.path())
                })
                .collect(),
            Err(e) => {
                cleared.fail(&dir, &e);
                continue;
            }
        };
        in_parallel(&shards, &|d| cleared.empty(d));
    }
}

/// Delete `dir`, where [`Store::set_aside`] put a store's files. One that can't be deleted whole
/// is tried again when the store is next opened.
pub fn remove_aside(dir: &Path, cleared: &Cleared) {
    let list = |d: &Path| fs::read_dir(d).into_iter().flatten().flatten();
    let shards: Vec<(PathBuf, bool)> = list(dir)
        .flat_map(|part| list(&part.path()))
        .map(|e| (e.path(), e.file_type().is_ok_and(|t| t.is_dir())))
        .collect();
    in_parallel(&shards, &|(p, is_dir)| {
        if *is_dir {
            cleared.empty(p);
            let _ = fs::remove_dir(p);
        } else {
            cleared.delete(p, false);
        }
    });
    let _ = fs::remove_dir_all(dir);
}

/// Delete what an earlier process set aside in the store at `root` and did not live to delete.
pub(super) fn remove_left_aside(root: &Path) {
    let mine = format!("{ASIDE}{}", tmp_prefix());
    for e in fs::read_dir(root.join("tmp"))
        .into_iter()
        .flatten()
        .flatten()
    {
        let name = e.file_name();
        let name = name.to_string_lossy();
        if name.starts_with(ASIDE) && !name.starts_with(&mine) && real_dir(&e.path()) {
            remove_aside(&e.path(), &Cleared::default());
        }
    }
}

impl Store {
    /// Empty the store at once, whatever goes on in it: its files are moved aside, to a dir in
    /// `tmp/` that the caller deletes ([`remove_aside`]), and new ones are written where they were.
    /// Blobs held for a store or a job under way ([`Store::pending`]) stay. A hit that was about to
    /// restore a blob compiles instead, as after an eviction. An error leaves the store as it was
    /// (Windows, with one of its files open): then [`Store::clear_each`].
    pub fn set_aside(&self) -> io::Result<PathBuf> {
        let name = self.tmp_path();
        let name = name.file_name().unwrap_or_default().to_string_lossy();
        let aside = self.root.join("tmp").join(format!("{ASIDE}{name}"));
        let parts = parts(&self.root);
        // Three dirs of each part: where it is, where it goes, and the empty one that takes its
        // place, with its shard dirs, as a write may have seen its own there already.
        let places: Vec<(bool, Kind, [PathBuf; 3])> = (parts.into_iter())
            .map(|(sealed, kind, dir)| {
                let name = format!("{}{}", if sealed { "sealed-" } else { "" }, part_of(kind));
                let new = aside.join(format!("new-{name}"));
                (sealed, kind, [dir, aside.join(name), new])
            })
            .collect();
        let made = (|| {
            make_private_dir(&aside)?;
            for (_, _, [_, _, new]) in &places {
                for i in 0..256 {
                    fs::create_dir_all(new.join(format!("{i:02x}")))?;
                }
            }
            self.swap(&places)
        })();
        if let Err(e) = made {
            let _ = fs::remove_dir_all(&aside);
            return Err(e);
        }
        // What the store did not make stays where it was.
        for (_, _, [dir, old, _]) in &places {
            for e in fs::read_dir(old).into_iter().flatten().flatten() {
                let name = e.file_name();
                let n = name.to_string_lossy();
                if !shard_name(&n) && !file_name(&n) {
                    let _ = fs::rename(e.path(), dir.join(&name));
                }
            }
        }
        Ok(aside)
    }

    /// The part of [`Store::set_aside`] under every lock: a few renames.
    fn swap(&self, places: &[(bool, Kind, [PathBuf; 3])]) -> io::Result<()> {
        // Blobs are put in place under their own lock, the rest under the index's.
        let _blobs: Vec<_> = self.blob_locks.iter().map(lock).collect();
        let mut ix = self.index();
        for (i, (_, _, [dir, old, new])) in places.iter().enumerate() {
            // A write makes sure of its shard dir before it asks for a lock, and may have made the
            // dir anew in between: it is empty, and the new one has that shard dir too.
            let put_new = || {
                let mut tries = 0;
                while let Err(e) = fs::rename(new, dir) {
                    tries += 1;
                    if tries > 100 {
                        return Err(e);
                    }
                    let _ = fs::rename(dir, old.with_extension(format!("empty-{tries}")));
                }
                Ok(())
            };
            let moved = fs::rename(dir, old)
                .and_then(|()| put_new().inspect_err(|_| drop(fs::rename(old, dir))));
            if let Err(e) = moved {
                for (_, _, [dir, old, new]) in &places[..i] {
                    let _ = fs::rename(dir, new).and_then(|()| fs::rename(old, dir));
                }
                return Err(e);
            }
        }
        let shard_of = |dir: &Path, d: &Digest| {
            let h = hex(d);
            dir.join(&h[..2]).join(h)
        };
        let mut kept = Vec::new();
        for d in ix.pending.keys() {
            for (sealed, _, [dir, old, _]) in places.iter().filter(|p| p.1 == Kind::Blob) {
                let to = shard_of(dir, d);
                if fs::rename(shard_of(old, d), &to).is_ok()
                    && let Ok(m) = fs::metadata(&to)
                {
                    let len = m.len();
                    kept.push((
                        *d,
                        if *sealed {
                            seal::plain_len(len).unwrap_or(len)
                        } else {
                            len
                        },
                    ));
                }
            }
        }
        // A walk under way ends; the index is whole as it is.
        ix.generation += 1;
        let changes = ix.changes + (ix.entries.len() + ix.blobs.len()) as u64;
        ix.clear();
        for (d, len) in kept {
            ix.set_blob(d, len);
        }
        ix.changes = changes.max(1);
        ix.gone = None;
        ix.built = true;
        self.shared.built.notify_all();
        Ok(())
    }

    /// Empty the store one file at a time, as an eviction does (once it is indexed): the way where
    /// its dirs can't be moved.
    pub fn clear_each(&self, cleared: &Cleared) {
        let (entries, manifests) = {
            let ix = self.indexed_index();
            let entries: Vec<Digest> = ix.entries.keys().copied().collect();
            (entries, ix.manifests.keys().copied().collect::<Vec<_>>())
        };
        let mut turns = Turns::default();
        let mut each = |kind: Kind, d: &Digest| {
            turns.hold(|| {
                let mut ix = self.index();
                let (freed, left) = match kind {
                    Kind::Entry => (self.drop_entry(&mut ix, d), ix.entries.contains_key(d)),
                    Kind::Manifest => {
                        (self.drop_manifest(&mut ix, d), ix.manifests.contains_key(d))
                    }
                    Kind::Blob if !ix.unused(d) => (0, false),
                    Kind::Blob => (self.drop_blob(&mut ix, d), ix.blobs.contains_key(d)),
                };
                cleared.freed.fetch_add(freed, Ordering::Relaxed);
                if left {
                    let p = file_path(&self.root, false, kind, d);
                    cleared.fail(&p, &io::Error::other("it is in use"));
                }
            });
        };
        entries.iter().for_each(|d| each(Kind::Entry, d));
        manifests.iter().for_each(|d| each(Kind::Manifest, d));
        let blobs: Vec<Digest> = self.index().blobs.keys().copied().collect();
        blobs.iter().for_each(|d| each(Kind::Blob, d));
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// Stores a compile's result as an ingest does: one output, holding its blob until the entry
    /// is there.
    fn put(s: &Store, dir: &Path, name: &str) -> io::Result<Digest> {
        let src = dir.join(name);
        fs::write(&src, name.repeat(100))?;
        let mut held = s.pending(&[]);
        let digest = held.put_blob(&src)?;
        let e = Entry {
            outputs: vec![OutputRef {
                path: "o".into(),
                digest,
                exec: false,
                size: name.len() as u64 * 100,
            }],
            stdout: Vec::new(),
            stderr: Vec::new(),
            manifest: DepInfo::default(),
            dir_bound: false,
            compile_ms: 0,
            prekey: Some(digest),
            unit: None,
            remote: false,
        };
        s.add_manifest(&digest, &DepInfo::default())?;
        s.put(&digest, &e)?;
        Ok(digest)
    }

    /// Ends the threads that go on until this is set, also when the test fails.
    struct Stop<'a>(&'a AtomicBool);

    impl Drop for Stop<'_> {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Relaxed);
        }
    }

    /// `clear` several times over while compiles store results: none of them fails, and with
    /// `holds` a blob a job holds stays.
    fn clear_under_way(holds: bool, clear: impl Fn(&Store, &Cleared)) {
        let td = tempfile::tempdir().unwrap();
        let s = Store::open(&td.path().join("s"), u64::MAX).unwrap();
        s.wait_indexed();
        for n in 0..300 {
            put(&s, td.path(), &format!("before-{n}")).unwrap();
        }
        let src = td.path().join("input");
        fs::write(&src, "input").unwrap();
        let mut held = s.pending(&[]);
        let input = held.put_blob(&src).unwrap();
        let before = s.size_bytes();
        let cleared = Cleared::default();
        let stop = AtomicBool::new(false);
        std::thread::scope(|sc| {
            for t in 0..4 {
                let (s, stop, dir) = (&s, &stop, td.path());
                sc.spawn(move || {
                    let mut n = 0;
                    while !stop.load(Ordering::Relaxed) {
                        put(s, dir, &format!("w{t}-{}", n % 40)).unwrap();
                        n += 1;
                    }
                });
            }
            let stop = Stop(&stop);
            for _ in 0..10 {
                clear(&s, &cleared);
                assert!(!holds || s.has_blob(&input), "held by a job");
            }
            drop(stop);
        });
        assert_eq!(cleared.failures(), None);
        assert!(cleared.freed() >= before - 5, "{}", cleared.freed());
        clear(&s, &cleared);
        assert_eq!(s.size_bytes(), if holds { 5 } else { 0 });
        if holds {
            assert_eq!(s.bytes(), 5, "the index knows");
        }
        drop(held);
        let d = put(&s, td.path(), "after").unwrap();
        assert!(s.get(&d).is_some());
        assert_eq!(fs::read_dir(s.root().join("tmp")).unwrap().count(), 0);
    }

    #[test]
    fn a_store_is_set_aside_under_way() {
        clear_under_way(true, |s, c| remove_aside(&s.set_aside().unwrap(), c));
    }

    #[test]
    fn a_store_is_cleared_file_by_file_under_way() {
        clear_under_way(true, Store::clear_each);
    }

    #[test]
    fn a_root_is_cleaned_under_way() {
        clear_under_way(false, |s, c| clean_root(s.root(), c));
    }

    /// One file that can't be deleted holds up none of the others, and is told of.
    #[test]
    fn a_file_that_stays_holds_up_nothing() {
        use crate::sys::fs::PermissionsExt;
        let td = tempfile::tempdir().unwrap();
        let s = Store::open(&td.path().join("s"), u64::MAX).unwrap();
        let all: Vec<Digest> = (0..20)
            .map(|n| put(&s, td.path(), &format!("f{n}")).unwrap())
            .collect();
        let file = file_path(s.root(), false, Kind::Blob, &all[0]);
        let shard = file.parent().unwrap();
        fs::set_permissions(shard, fs::Permissions::from_mode(0o500)).unwrap();
        let cleared = Cleared::default();
        clean_root(s.root(), &cleared);
        fs::set_permissions(shard, fs::Permissions::from_mode(0o700)).unwrap();
        let why = cleared.failures().expect("one stayed");
        assert!(why.contains(&*shard.to_string_lossy()), "{why}");
        assert!(cleared.freed() > 0);
        let left = all.iter().filter(|d| s.has_blob(d)).count();
        assert_eq!(left, all.iter().filter(|d| d[0] == all[0][0]).count());
    }

    /// What a daemon set aside and did not live to delete goes when the store is next opened; a
    /// file of the user's among the store's dirs stays where it was.
    #[test]
    fn what_was_left_aside_goes() {
        let td = tempfile::tempdir().unwrap();
        let root = td.path().join("s");
        let s = Store::open(&root, u64::MAX).unwrap();
        put(&s, td.path(), "a").unwrap();
        fs::write(root.join("blobs/notes.txt"), "mine").unwrap();
        let aside = s.set_aside().unwrap();
        assert!(root.join("blobs/notes.txt").is_file());
        assert_eq!(s.size_bytes(), 4, "only that");
        // As by another process.
        let theirs = root.join("tmp/old-1-0123456789abcdef-0");
        fs::rename(&aside, &theirs).unwrap();
        drop(s);
        let _s = Store::open(&root, u64::MAX).unwrap();
        let until = Instant::now() + Duration::from_secs(20);
        while theirs.exists() {
            assert!(Instant::now() < until, "never deleted");
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}
