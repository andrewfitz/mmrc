//! Files in work: each is removed, or put in place, without the index lock, which every lookup and
//! write of the machine needs. On a busy drive one deletion takes seconds; only who wants that very
//! file waits for it.

use super::*;

/// The files in work ([`InWork`]), part of the [`Index`].
#[derive(Debug, Default)]
pub(super) struct Works {
    files: HashSet<(Kind, Digest)>,
    /// Threads that wait for one of them, or for all.
    waiting: usize,
    /// The store's dirs are about to be moved: no more until that is done.
    held_off: bool,
}

impl Works {
    /// Whether the file of `kind` named `d` is in work.
    pub(super) fn has(&self, kind: Kind, d: &Digest) -> bool {
        self.files.contains(&(kind, *d))
    }
}

/// The file of `kind` named `d` is this one's to change until it is dropped, or
/// [`InWork::done`]. Whoever has one takes no lock but the index's, and waits for no other file.
#[must_use]
pub(super) struct InWork<'a> {
    shared: &'a Shared,
    file: (Kind, Digest),
}

impl InWork<'_> {
    /// The file is as it is to be: tell the index in `f`.
    pub(super) fn done<R>(self, f: impl FnOnce(&mut Index) -> R) -> R {
        let mut ix = self.shared.index();
        let r = f(&mut ix);
        self.end(&mut ix);
        // It ended here.
        std::mem::forget(self);
        r
    }

    fn end(&self, ix: &mut Index) {
        ix.works.files.remove(&self.file);
        if ix.works.waiting > 0 {
            self.shared.worked.notify_all();
        }
    }
}

impl Drop for InWork<'_> {
    fn drop(&mut self) {
        self.end(&mut self.shared.index());
    }
}

impl Shared {
    /// The index, once `free` says so of what is in work.
    fn index_when(&self, free: impl Fn(&Works) -> bool) -> MutexGuard<'_, Index> {
        let mut ix = self.index();
        while !free(&ix.works) {
            ix.works.waiting += 1;
            ix = self.worked.wait(ix).unwrap_or_else(|p| p.into_inner());
            ix.works.waiting -= 1;
        }
        ix
    }
}

impl Store {
    /// The index, once none of `blobs` is being deleted: held from here on, they stay.
    pub(super) fn index_with(&self, blobs: &[Digest]) -> MutexGuard<'_, Index> {
        (self.shared)
            .index_when(|w| w.files.is_empty() || !blobs.iter().any(|d| w.has(Kind::Blob, d)))
    }

    /// Take the file of `kind` named `d` in work, once nobody else has it, if `wanted` still says
    /// so then.
    pub(super) fn work_on_if(
        &self,
        kind: Kind,
        d: &Digest,
        wanted: impl FnOnce(&Index) -> bool,
    ) -> Option<InWork<'_>> {
        let ix = (self.shared).index_when(|w| !w.held_off && !w.has(kind, d));
        wanted(&ix).then(|| self.begin(ix, kind, d))
    }

    /// [`Store::work_on_if`], whatever the index says.
    pub(super) fn work_on(&self, kind: Kind, d: &Digest) -> InWork<'_> {
        let ix = (self.shared).index_when(|w| !w.held_off && !w.has(kind, d));
        self.begin(ix, kind, d)
    }

    fn begin(&self, mut ix: MutexGuard<'_, Index>, kind: Kind, d: &Digest) -> InWork<'_> {
        ix.works.files.insert((kind, *d));
        InWork {
            shared: &self.shared,
            file: (kind, *d),
        }
    }

    /// Run `f` with the index locked and no file in work.
    pub(super) fn with_none_in_work<R>(&self, f: impl FnOnce(&mut Index) -> R) -> R {
        // One at a time.
        let mut ix = self.shared.index_when(|w| !w.held_off);
        ix.works.held_off = true;
        drop(ix);
        let mut ix = self.shared.index_when(|w| w.files.is_empty());
        let r = f(&mut ix);
        ix.works.held_off = false;
        self.shared.worked.notify_all();
        r
    }

    /// Delete `path` (`size` bytes as indexed): the bytes freed, or `None` if it is still there.
    /// While an eviction pass measures, its private bytes are tallied first (a file that is not
    /// there adds nothing).
    fn delete(&self, path: &Path, size: u64) -> Option<u64> {
        if lock(&self.tally).is_some() {
            let private = match fs::symlink_metadata(path) {
                Ok(m) => private_bytes_of(path, &m),
                Err(e) if e.kind() == io::ErrorKind::NotFound => Some(0),
                Err(_) => None,
            };
            if let Some((sum, unknown)) = lock(&self.tally).as_mut() {
                match private {
                    Some(p) => *sum += p,
                    None => *unknown = true,
                }
            }
        }
        #[cfg(test)]
        std::thread::sleep(Duration::from_millis(self.slow.load(Ordering::Relaxed)));
        match crate::sys::fs::remove_file(path) {
            Ok(()) => Some(size),
            // With the store itself gone (its drive unplugged) the file may be back with it.
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                self.root.join("tmp").is_dir().then_some(0)
            }
            Err(_) => None,
        }
    }

    /// [`Store::delete`] the file of `kind` named `d` in both trees (the sealed one once it may
    /// hold files).
    fn delete_file(&self, kind: Kind, d: &Digest, size: u64) -> Option<u64> {
        let plain = self.delete(&file_path(&self.root, false, kind, d), size)?;
        if !self.sealed_seen() {
            return Some(plain);
        }
        let sealed = self.delete(&file_path(&self.root, true, kind, d), size)?;
        Some(plain.max(sealed))
    }

    /// Delete entry `k` if `wanted` says so (asked with the index locked, once nobody else has the
    /// entry in work), the blobs it leaves unused, and its manifest if it was the last entry of
    /// it.
    pub(super) fn drop_entry(&self, k: &Digest, wanted: impl FnOnce(&Index) -> bool) -> Dropped {
        let mut size = 0;
        let work = self.work_on_if(Kind::Entry, k, |ix| {
            size = ix.entries.get(k).map_or(0, |it| it.size);
            ix.entries.contains_key(k) && wanted(ix)
        });
        let Some(work) = work else {
            return Dropped::default();
        };
        let Some(freed) = self.delete_file(Kind::Entry, k, size) else {
            return Dropped::STAYED;
        };
        let (mut out, blobs, manifest) = work.done(|ix| {
            let before = ix.charged();
            let it = ix.remove_entry(k);
            let out = Dropped::of(freed, before, ix);
            let Some(it) = it else {
                return (out, Vec::new(), None);
            };
            let mut blobs: Vec<Digest> = Vec::new();
            for d in it.blobs.iter() {
                if ix.blobs.contains_key(d) && ix.unused(d) && !blobs.contains(d) {
                    blobs.push(*d);
                }
            }
            let manifest = it.prekey.filter(|pk| !ix.by_prekey.contains_key(pk));
            (out, blobs, manifest)
        });
        for d in &blobs {
            out += self.drop_blob(d, |ix| ix.unused(d));
        }
        if let Some(pk) = manifest {
            out += self.drop_manifest(&pk, |ix| !ix.by_prekey.contains_key(&pk));
        }
        out
    }

    /// Delete manifest `pk` (not its entries) if `wanted` says so (as in [`Store::drop_entry`]).
    pub(super) fn drop_manifest(
        &self,
        pk: &Digest,
        wanted: impl FnOnce(&Index) -> bool,
    ) -> Dropped {
        let mut size = 0;
        let work = self.work_on_if(Kind::Manifest, pk, |ix| {
            size = ix.manifests.get(pk).map_or(0, |m| m.size);
            ix.manifests.contains_key(pk) && wanted(ix)
        });
        let Some(work) = work else {
            return Dropped::default();
        };
        let Some(freed) = self.delete_file(Kind::Manifest, pk, size) else {
            return Dropped::STAYED;
        };
        work.done(|ix| {
            let before = ix.charged();
            ix.remove_manifest(pk);
            Dropped::of(freed, before, ix)
        })
    }

    /// Delete blob `d` if `wanted` says so (as in [`Store::drop_entry`]).
    pub(super) fn drop_blob(&self, d: &Digest, wanted: impl FnOnce(&Index) -> bool) -> Dropped {
        let mut size = 0;
        let work = self.work_on_if(Kind::Blob, d, |ix| {
            size = ix.blobs.get(d).copied().unwrap_or(0);
            ix.blobs.contains_key(d) && wanted(ix)
        });
        let Some(work) = work else {
            return Dropped::default();
        };
        let Some(freed) = self.delete_file(Kind::Blob, d, size) else {
            return Dropped::STAYED;
        };
        work.done(|ix| {
            let before = ix.charged();
            ix.remove_blob(d);
            Dropped::of(freed, before, ix)
        })
    }
}

/// What a deletion made of the store.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Dropped {
    /// Bytes of the files deleted.
    pub(super) freed: u64,
    /// What left the bytes the store is charged ([`Index::charged`]), files already gone included.
    pub(super) cut: u64,
    /// The file asked for could not be deleted.
    pub(super) stayed: bool,
}

impl Dropped {
    const STAYED: Dropped = Dropped {
        freed: 0,
        cut: 0,
        stayed: true,
    };

    /// `freed` bytes deleted, and told the index, which was charged `before`.
    fn of(freed: u64, before: u64, ix: &Index) -> Dropped {
        Dropped {
            freed,
            cut: before.saturating_sub(ix.charged()),
            stayed: false,
        }
    }
}

/// With what the deletion of another file made of it.
impl std::ops::AddAssign for Dropped {
    fn add_assign(&mut self, o: Dropped) {
        self.freed += o.freed;
        self.cut += o.cut;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open(root: &Path) -> Store {
        let s = Store::open(root, u64::MAX).unwrap();
        s.wait_indexed();
        s
    }

    /// An entry of one output, `what`, stored in `s` as `key`.
    fn put(s: &Store, key: u8, what: &str) -> Digest {
        let src = s.root().parent().unwrap().join(format!("src-{key}"));
        fs::write(&src, what).unwrap();
        let mut held = s.pending(&[]);
        let d = held.put_blob(&src).unwrap();
        s.put(&[key; 32], &entry(d, what.len())).unwrap();
        d
    }

    fn entry(digest: Digest, len: usize) -> Entry {
        Entry {
            outputs: vec![OutputRef {
                path: "@T@/debug/deps/libx-0000000000000001.rlib".into(),
                digest,
                exec: false,
                size: len as u64,
            }],
            stdout: Vec::new(),
            stderr: Vec::new(),
            manifest: DepInfo::default(),
            dir_bound: false,
            compile_ms: 0,
            prekey: None,
            unit: None,
            remote: false,
        }
    }

    /// Run `f` while `s` is deleting entry 1 on a drive that takes 600 ms for each file; how long
    /// `f` took.
    fn while_deleting(s: &Store, f: impl FnOnce()) -> Duration {
        s.slow.store(600, Ordering::Relaxed);
        std::thread::scope(|sc| {
            sc.spawn(|| s.drop_entry(&[1; 32], |_| true));
            while !s.index().works.has(Kind::Entry, &[1; 32]) {
                std::thread::yield_now();
            }
            let began = Instant::now();
            f();
            began.elapsed()
        })
    }

    #[test]
    fn a_slow_deletion_holds_up_nobody_else() {
        let td = tempfile::tempdir().unwrap();
        let s = open(&td.path().join("s"));
        let gone = put(&s, 1, "one");
        put(&s, 2, "two");
        let took = while_deleting(&s, || {
            assert!(s.get(&[2; 32]).is_some());
            assert!(s.get(&[9; 32]).is_none());
            put(&s, 3, "three");
            assert!(s.bytes() > 0);
        });
        assert!(took < Duration::from_millis(500), "{took:?}");
        assert!(!s.has_blob(&gone) && s.get(&[1; 32]).is_none());
        assert!(s.get(&[3; 32]).is_some());
    }

    /// A blob is held only once its deletion is over: what holds it then sees that it is gone.
    #[test]
    fn who_holds_a_blob_waits_for_its_deletion() {
        let td = tempfile::tempdir().unwrap();
        let s = open(&td.path().join("s"));
        let d = put(&s, 1, "one");
        while_deleting(&s, || {
            while !s.index().works.has(Kind::Blob, &d) {
                std::thread::yield_now();
            }
            let held = s.pending(&[d]);
            assert!(!s.has_blob(&d));
            drop(held);
        });
        s.slow.store(0, Ordering::Relaxed);
        assert_eq!(put(&s, 1, "one"), d);
        assert!(s.get(&[1; 32]).is_some());
    }

    /// An entry stored again while it is deleted is there afterwards, with its blob.
    #[test]
    fn an_entry_put_during_its_deletion_stays() {
        let td = tempfile::tempdir().unwrap();
        let s = open(&td.path().join("s"));
        put(&s, 1, "one");
        while_deleting(&s, || {
            put(&s, 1, "one");
        });
        assert!(s.get(&[1; 32]).is_some());
        let bytes = s.bytes();
        s.recount();
        assert_eq!(s.bytes(), bytes, "the index is as the files are");
    }

    /// Emptying the store waits for what is in work, and no more begins meanwhile.
    #[test]
    fn a_store_is_emptied_between_works() {
        let td = tempfile::tempdir().unwrap();
        let s = open(&td.path().join("s"));
        put(&s, 1, "one");
        put(&s, 2, "two");
        while_deleting(&s, || drop(s.set_aside().unwrap()));
        assert_eq!((s.bytes(), s.index().works.files.len()), (0, 0));
        s.slow.store(0, Ordering::Relaxed);
        put(&s, 3, "three");
        assert!(s.get(&[3; 32]).is_some());
    }
}
