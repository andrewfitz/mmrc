//! A store's index, saved in its root ([`INDEX_FILE`]): the next daemon need not open and measure
//! every file of the store again, which takes minutes for a large one.
//!
//! What is saved is only what a listing of the store's dirs does not tell: which blobs each entry
//! uses, and the blobs' sizes. Which files there are, and when each entry and manifest was last
//! used, a walk always reads from the drive ([`super::walk`]), so files added, used or deleted
//! since the save (by this daemon, one that drains, or another machine) count as they are now.
//! An entry is taken from here only while its file is the one that was read ([`Known::entry`]).
//! A file cut short, damaged, or of another format is passed over: everything is read again.

use super::current::Checkout;
use super::*;

/// The saved index, in a store's root.
pub const INDEX_FILE: &str = "index";

/// First bytes of [`INDEX_FILE`]. The last is its format: another for every change to [`Saved`],
/// or to what [`super::thing_of`] gives.
const MAGIC: [u8; 8] = *b"mmrcidx\x02";

/// After [`MAGIC`]: the BLAKE3 hash of the rest follows, then the postcard of a [`Saved`].
const PLAIN: u8 = 0;
/// After [`MAGIC`]: the postcard of a [`Saved`] follows, sealed ([`crate::seal`]). In a store that
/// holds sealed files, which entry uses which blobs is told to nobody without the key.
const SEALED_BODY: u8 = 1;

/// The name a sealed index is bound to: no manifest's.
fn sealed_name() -> Digest {
    *blake3::hash(b"mmrc store index").as_bytes()
}

/// Blobs or entries read from the index at once while saving: lookups and writes wait for no more.
const SAVE_BATCH: usize = 1000;

/// An entry file is still the one that was indexed if it was modified at most this long after its
/// last known use: a hit notes the time, then sets the file's.
const TOUCH_SLACK: Duration = Duration::from_secs(2);

/// The index is saved again once one in this many of its files changed,
const SAVE_SHARE: u64 = 20;
/// or anything did and it was last saved this long ago;
const SAVE_EVERY: Duration = Duration::from_secs(3600);
/// but not sooner than this after the last save, or the last that failed.
const SAVE_LEAST: Duration = Duration::from_secs(300);

/// [`INDEX_FILE`]'s contents. Blobs are named by their place in `blobs`, then `strays`.
#[derive(Default, Serialize, Deserialize)]
struct Saved {
    /// Every blob and its size, in digest order.
    blobs: Vec<(Digest, u64)>,
    /// Blobs entries use that were not indexed.
    strays: Vec<Digest>,
    /// [`Index::charges`].
    charges: Vec<(u32, u64)>,
    /// [`Index::released`], in nanoseconds since 1970.
    released: Vec<(u32, u64)>,
    entries: Vec<SavedEntry>,
    checkouts: Vec<SavedCheckout>,
}

/// See [`super::current::Checkout`]. Its builds are named by their place in [`Saved::entries`].
#[derive(Serialize, Deserialize)]
struct SavedCheckout {
    path: String,
    dev: Option<u64>,
    /// Nanoseconds since 1970.
    used: u64,
    builds: Vec<u32>,
}

/// See [`IndexedEntry`].
#[derive(Serialize, Deserialize)]
struct SavedEntry {
    key: Digest,
    stamp: u64,
    /// Nanoseconds since 1970.
    atime: u64,
    blobs: Vec<u32>,
    prekey: Option<Digest>,
    protected: bool,
    thing: Option<u64>,
}

/// What a saved index knows of one blob.
#[derive(Clone, Copy, Default)]
pub(super) struct KnownBlob {
    pub(super) size: u64,
    /// The bytes of it no other file shared, where fewer than its size.
    pub(super) private: Option<u64>,
    /// When it was last let go of, if no entry used it.
    pub(super) released: Option<SystemTime>,
}

/// A saved index, read back.
pub(super) struct Known {
    entries: HashMap<Digest, IndexedEntry>,
    blobs: HashMap<Digest, KnownBlob>,
    /// What was current for each checkout.
    pub(super) checkouts: Vec<(PathBuf, Checkout)>,
    /// It was sealed.
    pub(super) sealed: bool,
}

impl Known {
    /// Entry `key`, whose file is `size` bytes of plaintext and has metadata `md` now, if that is
    /// still the file that was indexed: a store of another result under the same key, by any
    /// daemon, puts a new file there. Used as lately as its file says.
    pub(super) fn entry(&self, key: &Digest, size: u64, md: &fs::Metadata) -> Option<IndexedEntry> {
        let it = self.entries.get(key)?;
        let when = mtime(md);
        let same = it.stamp == stamp_of(md) && when <= it.atime + TOUCH_SLACK;
        same.then(|| IndexedEntry {
            size,
            stamp: it.stamp,
            atime: when.max(it.atime.min(SystemTime::now())),
            blobs: it.blobs.clone(),
            prekey: it.prekey,
            locked: false,
            protected: it.protected || hit_since_put(md),
            thing: it.thing,
        })
    }

    pub(super) fn blob(&self, d: &Digest) -> Option<KnownBlob> {
        self.blobs.get(d).copied()
    }
}

fn nanos(t: SystemTime) -> u64 {
    t.duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX))
}

fn from_nanos(n: u64) -> Option<SystemTime> {
    SystemTime::UNIX_EPOCH.checked_add(Duration::from_nanos(n))
}

/// The index saved in the store at `root` (sealed: opened with `key`), if there is one that is
/// whole and in this build's format.
pub(super) fn load(root: &Path, key: Option<&SealKey>) -> Option<Known> {
    let file = root.join(INDEX_FILE);
    let bytes = match fs::read(&file) {
        Ok(b) => b,
        Err(e) => {
            if e.kind() != io::ErrorKind::NotFound {
                tracing::warn!("reading {}: {e}", file.display());
            }
            return None;
        }
    };
    let known = parse(&bytes, key);
    if let Err(why) = &known {
        tracing::info!("{}: {why}: reading every file instead", file.display());
    }
    known.ok()
}

fn parse(bytes: &[u8], key: Option<&SealKey>) -> Result<Known, &'static str> {
    let rest = (bytes.strip_prefix(&MAGIC)).ok_or("not in this build's format")?;
    let opened;
    let body = match rest.split_first() {
        Some((&PLAIN, rest)) => {
            let (hash, body) = rest.split_at_checked(32).ok_or("cut short")?;
            if blake3::hash(body).as_bytes() != hash {
                return Err("damaged");
            }
            body
        }
        Some((&SEALED_BODY, rest)) => {
            let key = key.ok_or("sealed, and there is no key yet")?;
            opened = seal::open_bytes(key, Kind::Manifest, &sealed_name(), rest)
                .map_err(|_| "damaged, or sealed with another key")?;
            &opened
        }
        _ => return Err("not in this build's format"),
    };
    let s: Saved = postcard::from_bytes(body).map_err(|_| "damaged")?;
    known_of(s, rest.first() == Some(&SEALED_BODY)).ok_or("damaged")
}

/// `None` if `s` names a blob it does not have.
fn known_of(s: Saved, sealed: bool) -> Option<Known> {
    let mut blobs: Vec<KnownBlob> = (s.blobs.iter())
        .map(|&(_, size)| KnownBlob {
            size,
            ..KnownBlob::default()
        })
        .collect();
    for (i, private) in s.charges {
        blobs.get_mut(i as usize)?.private = Some(private);
    }
    for (i, when) in s.released {
        blobs.get_mut(i as usize)?.released = from_nanos(when);
    }
    let named = |i: u32| {
        let i = i as usize;
        match s.blobs.get(i) {
            Some((d, _)) => Some(*d),
            None => s.strays.get(i - s.blobs.len()).copied(),
        }
    };
    let checkouts = (s.checkouts.into_iter())
        .map(|c| {
            let mut units = HashMap::new();
            for i in c.builds {
                let e = s.entries.get(i as usize)?;
                units.insert(e.thing?, e.key);
            }
            let used = from_nanos(c.used)?;
            let dev = c.dev;
            Some((PathBuf::from(c.path), Checkout { dev, used, units }))
        })
        .collect::<Option<_>>()?;
    let entries = (s.entries.into_iter())
        .map(|e| {
            let it = IndexedEntry {
                size: 0,
                stamp: e.stamp,
                atime: from_nanos(e.atime)?,
                blobs: e.blobs.into_iter().map(named).collect::<Option<_>>()?,
                prekey: e.prekey,
                locked: false,
                protected: e.protected,
                thing: e.thing,
            };
            Some((e.key, it))
        })
        .collect::<Option<_>>()?;
    let blobs = (s.blobs.iter().map(|b| b.0)).zip(blobs).collect();
    Some(Known {
        entries,
        blobs,
        checkouts,
        sealed,
    })
}

impl Store {
    /// Whether what is saved is to be sealed.
    fn seals_index(&self) -> bool {
        self.sealing.on() || self.sealed_seen()
    }

    /// Whether enough changed since the index was last saved to save it again.
    pub fn index_save_due(&self) -> bool {
        let (changes, files) = {
            let ix = self.index();
            if !ix.built {
                return false;
            }
            (ix.changes, (ix.entries.len() + ix.blobs.len()) as u64)
        };
        match *lock(&self.index_saved) {
            None => changes > 0,
            Some((at, _)) if at.elapsed() < SAVE_LEAST => false,
            Some((at, sealed)) => {
                sealed != self.seals_index()
                    || changes > 0 && (changes >= files / SAVE_SHARE || at.elapsed() >= SAVE_EVERY)
            }
        }
    }

    /// Save the index for the store's next open, if it is built and changed since the last save
    /// and `may` says so (asked once no other save runs). Requests wait for at most a few
    /// thousandths of a second: it is read a part at a time, and what changes meanwhile the next
    /// open sees in the files themselves. True if it was saved.
    pub fn save_index(&self, may: impl Fn() -> bool) -> io::Result<bool> {
        let mut last = lock(&self.index_saved);
        if !may() {
            return Ok(false);
        }
        let key = self.sealing.key();
        let sealed = self.seals_index();
        let same_form = last.is_some_and(|(_, was)| was == sealed);
        if sealed && key.is_none() || same_form && self.index().changes == 0 {
            return Ok(false);
        }
        let Some((changes, s)) = self.index_to_save() else {
            return Ok(false);
        };
        let body = postcard::to_extend(&s, Vec::new()).map_err(io::Error::other)?;
        drop(s);
        let (form, first, body) = match key.filter(|_| sealed) {
            Some(k) => {
                let sealed = seal::seal_bytes(&k, Kind::Manifest, &sealed_name(), &body)?;
                (SEALED_BODY, Vec::new(), sealed)
            }
            None => (PLAIN, blake3::hash(&body).as_bytes().to_vec(), body),
        };
        let (tmp, mut f) = self.new_tmp_file()?;
        let head = [&MAGIC[..], &[form], &first].concat();
        let res = (|| {
            use std::io::Write;
            f.write_all(&head)?;
            f.write_all(&body)?;
            drop(f);
            crate::sys::fs::rename(&tmp, &self.root.join(INDEX_FILE))
        })();
        *last = Some((Instant::now(), sealed));
        if let Err(e) = res {
            let _ = crate::sys::fs::remove_file(&tmp);
            return Err(e);
        }
        let mut ix = self.index();
        ix.changes = ix.changes.saturating_sub(changes);
        Ok(true)
    }

    /// The index as [`Saved`], and the changes it counted; `None` while it is not whole (being
    /// built, or with entries whose blobs are not known).
    fn index_to_save(&self) -> Option<(u64, Saved)> {
        use std::ops::Bound::{Excluded, Unbounded};
        let (generation, changes, keys) = {
            let ix = self.index();
            if !ix.built || ix.locked > 0 {
                return None;
            }
            let keys: Vec<Digest> = ix.entries.keys().copied().collect();
            (ix.generation, ix.changes, keys)
        };
        let part = || Some(self.index()).filter(|ix| ix.generation == generation);
        let mut s = Saved::default();
        loop {
            let ix = part()?;
            let from = (s.blobs.last()).map_or(Unbounded, |(d, _)| Excluded(*d));
            let before = s.blobs.len();
            for (d, size) in ix.blobs.range((from, Unbounded)).take(SAVE_BATCH) {
                let i = u32::try_from(s.blobs.len()).ok()?;
                s.blobs.push((*d, *size));
                if let Some(private) = ix.charges.get(d) {
                    s.charges.push((i, *private));
                }
                if let Some(when) = ix.released.get(d) {
                    s.released.push((i, nanos(*when)));
                } else if ix.pending.contains_key(d) {
                    s.released.push((i, nanos(SystemTime::now())));
                }
            }
            if s.blobs.len() == before {
                break;
            }
        }
        for keys in keys.chunks(SAVE_BATCH) {
            let found: Vec<(SavedEntry, Box<[Digest]>)> = {
                let ix = part()?;
                (keys.iter())
                    .filter_map(|k| {
                        let it = ix.entries.get(k).filter(|it| !it.locked)?;
                        // One that could not be read may be read by the next open.
                        if it.blobs.is_empty() && it.prekey.is_none() {
                            return None;
                        }
                        let e = SavedEntry {
                            key: *k,
                            stamp: it.stamp,
                            atime: nanos(it.atime),
                            blobs: Vec::with_capacity(it.blobs.len()),
                            prekey: it.prekey,
                            protected: it.protected,
                            thing: it.thing,
                        };
                        Some((e, it.blobs.clone()))
                    })
                    .collect()
            };
            for (mut e, blobs) in found {
                for d in &blobs {
                    let i = match s.blobs.binary_search_by_key(d, |b| b.0) {
                        Ok(i) => i,
                        Err(_) => {
                            s.strays.push(*d);
                            s.blobs.len() + s.strays.len() - 1
                        }
                    };
                    e.blobs.push(u32::try_from(i).ok()?);
                }
                s.entries.push(e);
            }
        }
        let at: HashMap<Digest, u32> = (0..).zip(&s.entries).map(|(i, e)| (e.key, i)).collect();
        s.checkouts = (part()?.current.checkouts.iter())
            .filter_map(|(p, c)| {
                Some(SavedCheckout {
                    path: p.to_str()?.to_string(),
                    dev: c.dev,
                    used: nanos(c.used),
                    builds: (c.units.values().filter_map(|k| at.get(k).copied())).collect(),
                })
            })
            .collect();
        Some((changes, s))
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    fn open(root: &Path) -> Store {
        let s = Store::open(root, u64::MAX).unwrap();
        s.wait_indexed();
        s
    }

    #[cfg(feature = "test-hooks")]
    fn open_with(root: &Path, on: bool, key: Option<SealKey>) -> Store {
        let s = Store::open_sealed(root, u64::MAX, false, Sealing::with_key(on, key)).unwrap();
        s.wait_indexed();
        s
    }

    /// Blob of `what`, made by `s`.
    fn blob(s: &Store, what: &str) -> Digest {
        let src = s.root().parent().unwrap().join(format!("src-{what}"));
        fs::write(&src, what.repeat(50)).unwrap();
        let d = s.put_blob(&src).unwrap();
        fs::remove_file(&src).unwrap();
        d
    }

    /// Entry `k` of the blobs of `outputs`, and its manifest, put by `s`.
    fn put(s: &Store, k: u8, outputs: &[&str]) {
        let e = Entry {
            outputs: (outputs.iter())
                .map(|o| OutputRef {
                    path: format!("@T@/lib{k}-00000000000000a1.{o}"),
                    digest: blob(s, o),
                    exec: false,
                    size: o.len() as u64 * 50,
                })
                .collect(),
            stdout: Vec::new(),
            stderr: Vec::new(),
            manifest: DepInfo::default(),
            dir_bound: false,
            compile_ms: 0,
            prekey: Some([k ^ 0xff; 32]),
            unit: None,
            remote: false,
        };
        s.put(&[k; 32], &e).unwrap();
        s.add_manifest(&[k ^ 0xff; 32], &DepInfo::default())
            .unwrap();
    }

    /// Each file and what is indexed of it but for its uses, the unused blobs, and the totals.
    type Held = (Vec<(Digest, String)>, BTreeSet<Digest>, u64, u64);

    fn held(s: &Store) -> Held {
        let ix = s.index();
        let mut all = Vec::new();
        for (k, it) in &ix.entries {
            let blobs: Vec<String> = it.blobs.iter().map(hex).collect();
            let more = (it.size, it.stamp, it.thing, it.locked);
            all.push((*k, format!("entry {blobs:?} {:?} {more:?}", it.prekey)));
        }
        for (k, m) in &ix.manifests {
            all.push((*k, format!("manifest {}", m.size)));
        }
        for (d, n) in &ix.blobs {
            let (refs, charge) = (ix.refs.get(d), ix.charges.get(d));
            all.push((*d, format!("blob {n} {refs:?} {charge:?}")));
        }
        all.sort();
        let unused = ix.released.keys().copied().collect();
        (all, unused, ix.total, ix.shared)
    }

    /// The same but for blobs a replaced entry left: when they were last used is known once they
    /// are looked at.
    fn assert_same(a: &Held, b: &Held, what: &str) {
        let only = |a: &Held, b: &Held| {
            let files = a.0.iter().filter(|x| !b.0.contains(x));
            let files: Vec<String> = files.map(|(d, x)| format!("{} {x}", hex(d))).collect();
            let unused: Vec<String> = a.1.difference(&b.1).map(hex).collect();
            format!("{files:#?} unused {unused:?}, {} {} bytes", a.2, a.3)
        };
        let same = a.0 == b.0 && (a.2, a.3) == (b.2, b.3) && a.1.is_subset(&b.1);
        assert!(same, "{what}: {}\nand {}", only(a, b), only(b, a));
    }

    fn times(s: &Store) -> Vec<(Digest, SystemTime)> {
        let ix = s.index();
        let mut all: Vec<_> = (ix.entries.iter().map(|(k, it)| (*k, it.atime)))
            .chain(ix.manifests.iter().map(|(k, m)| (*k, m.atime)))
            .collect();
        all.sort();
        all
    }

    /// `s` knows what reading every file of its store tells, uses included.
    fn assert_true(s: &Store, what: &str) {
        // What a blob shares with other files is measured before a pass that owes anything.
        s.refresh_charges();
        let (known, at) = (held(s), times(s));
        s.recount();
        assert_same(&known, &held(s), what);
        for (a, b) in at.iter().zip(times(s)) {
            assert_eq!(a.0, b.0);
            let off = (a.1.duration_since(b.1)).unwrap_or_else(|e| e.duration());
            assert!(off < Duration::from_secs(1), "{what}: used {off:?} off");
        }
    }

    /// `root`'s file of `kind` named `d` last used `ago`.
    fn used(root: &Path, kind: Kind, d: Digest, ago: Duration) {
        let f = fs::File::open(file_path(root, false, kind, &d)).unwrap();
        f.set_modified(SystemTime::now() - ago).unwrap();
    }

    #[cfg(feature = "test-hooks")]
    fn reads(s: &Store) -> u64 {
        s.entry_reads()
    }

    /// A store opened again reads no file it knows, and knows what a walk of all of them tells.
    #[cfg(feature = "test-hooks")]
    #[test]
    fn a_saved_index_spares_the_walk() {
        let td = tempfile::tempdir().unwrap();
        let root = td.path().join("s");
        let s = open(&root);
        for k in 0..20 {
            put(&s, k, &["shared", &format!("own{k}")]);
        }
        let unused = blob(&s, "unused");
        assert!(s.get(&[3; 32]).is_some());
        s.recount();
        assert!(s.index_save_due());
        assert!(s.save_index(|| true).unwrap());
        assert!(!s.index_save_due());
        assert!(!s.save_index(|| true).unwrap(), "nothing changed");
        drop(s);
        let s = open(&root);
        assert_eq!(reads(&s), 0);
        assert_eq!(s.index().changes, 0, "what was saved is still so");
        assert!(s.index().released.contains_key(&unused));
        assert_true(&s, "opened again");
        assert_eq!(reads(&s), 20);
    }

    /// What was added, replaced, used and deleted after the save, by another process or one that
    /// ended without saving, is as the files say.
    #[cfg(feature = "test-hooks")]
    #[test]
    fn what_changed_since_the_save_is_seen() {
        let td = tempfile::tempdir().unwrap();
        let root = td.path().join("s");
        let day = Duration::from_secs(86_400);
        let s = open(&root);
        for k in 0..10 {
            put(&s, k, &["shared", &format!("own{k}")]);
            used(&root, Kind::Entry, [k; 32], day);
        }
        s.recount();
        assert!(s.save_index(|| true).unwrap());
        // Another process, which saves nothing.
        let other = open(&root);
        put(&other, 1, &["replaced"]);
        // As old as the one it replaces: only the file itself tells.
        used(&root, Kind::Entry, [1; 32], day);
        put(&other, 20, &["new", "shared"]);
        assert!(other.get(&[2; 32]).is_some());
        other.drop_entry(&[3; 32], |_| true);
        drop(other);
        fs::remove_file(file_path(&root, false, Kind::Entry, &[4; 32])).unwrap();

        let again = open(&root);
        // The one replaced, the one used and the new one.
        assert_eq!(reads(&again), 3);
        let unused_for = |s: &Store, k: u8| s.index().entries[&[k; 32]].atime.elapsed().unwrap();
        assert!(unused_for(&again, 2) < day / 2, "just used");
        assert!(unused_for(&again, 5) > day / 2);
        assert_true(&again, "opened again");
        // The one that saved takes the same in.
        s.catch_up();
        assert!(unused_for(&s, 2) < day / 2, "just used");
        assert!(s.index().gone.is_none());
        assert_true(&s, "caught up");
        // No pass takes a blob an entry uses for unused.
        again.evict_to(|n| n).unwrap();
        assert!(again.get(&[1; 32]).is_some() && again.get(&[20; 32]).is_some());
    }

    /// A file that is cut short, damaged, of another format or not an index at all is passed over,
    /// and the next save replaces it.
    #[cfg(feature = "test-hooks")]
    #[test]
    fn a_bad_index_is_passed_over() {
        let td = tempfile::tempdir().unwrap();
        let root = td.path().join("s");
        let s = open(&root);
        for k in 0..5 {
            put(&s, k, &["shared", &format!("own{k}")]);
        }
        assert!(s.save_index(|| true).unwrap());
        drop(s);
        let file = root.join(INDEX_FILE);
        let good = fs::read(&file).unwrap();
        let mut flipped = good.clone();
        flipped[good.len() / 2] ^= 1;
        let mut newer = good.clone();
        newer[7] += 1;
        let half = good[..good.len() / 2].to_vec();
        for bad in [half, flipped, newer, Vec::new(), b"something else".to_vec()] {
            fs::write(&file, &bad).unwrap();
            let s = open(&root);
            assert_eq!(reads(&s), 5, "all read");
            assert_true(&s, "without a saved index");
            assert!(s.index_save_due());
            assert!(s.save_index(|| true).unwrap());
            drop(s);
            assert_eq!(reads(&open(&root)), 0, "good again");
        }
    }

    /// Of an encrypted store the saved index is sealed too; without the key the entries are
    /// locked, and with it they are known from there.
    #[cfg(feature = "test-hooks")]
    #[test]
    fn an_encrypted_stores_index_is_sealed() {
        let td = tempfile::tempdir().unwrap();
        let root = td.path().join("s");
        let key = |b: u8| Some(SealKey::from_bytes(&[b; 32]));
        let s = open_with(&root, true, key(7));
        for k in 0..5 {
            put(&s, k, &["shared", &format!("own{k}")]);
        }
        assert!(s.save_index(|| true).unwrap());
        let file = root.join(INDEX_FILE);
        let raw = fs::read(&file).unwrap();
        assert_eq!(raw[MAGIC.len()], SEALED_BODY);
        assert!(!raw.windows(32).any(|w| w == [3u8; 32]), "an entry's name");
        drop(s);
        let locked = open_with(&root, true, None);
        assert_eq!((locked.locked_entries(), reads(&locked)), (5, 0));
        assert!(!locked.save_index(|| true).unwrap());
        assert_eq!(fs::read(&file).unwrap(), raw, "the good one stays");
        drop(locked);
        let s = open_with(&root, true, key(7));
        assert_eq!((s.locked_entries(), reads(&s)), (0, 0));
        assert_true(&s, "opened again");
        drop(s);
        let other = open_with(&root, true, key(8));
        assert_eq!(reads(&other), 5, "another key: all read");
    }

    /// The key comes after the store was opened: its entries are known from the saved index then.
    #[cfg(feature = "test-hooks")]
    #[test]
    fn a_late_key_reads_no_entry_again() {
        let td = tempfile::tempdir().unwrap();
        let root = td.path().join("s");
        let key = || SealKey::from_bytes(&[7; 32]);
        let s = open_with(&root, true, Some(key()));
        put(&s, 1, &["a", "b"]);
        put(&s, 2, &["a"]);
        assert!(s.save_index(|| true).unwrap());
        drop(s);
        // Read back by a store that has the key, with the entries locked as without it.
        let s = open_with(&root, true, Some(key()));
        let generation = s.start_over();
        walk(&s.root, &s.shared, generation, None, Walk::Build(None)).unwrap();
        assert_eq!(s.locked_entries(), 2);
        assert!(s.can_unlock());
        s.unlock();
        assert_eq!((s.locked_entries(), reads(&s)), (0, 0));
        assert_true(&s, "unlocked");
    }

    /// A blob nobody uses that was let go of just before the save is still taken for just used,
    /// and one put in place again after it as well.
    #[test]
    fn unused_blobs_keep_their_last_use() {
        let td = tempfile::tempdir().unwrap();
        let root = td.path().join("s");
        let s = open(&root);
        let all = ["a", "b", "c"].map(|n| blob(&s, n));
        for d in all {
            used(&root, Kind::Blob, d, Duration::from_secs(3 * 86_400));
        }
        s.recount();
        drop(s.pending(&all[..1]));
        assert!(s.save_index(|| true).unwrap());
        blob(&s, "b");
        drop(s);
        let s = open(&root);
        s.evict_to(|n| n).unwrap();
        assert_eq!(all.map(|d| s.has_blob(&d)), [true, true, false]);
    }

    /// Saved while files come and go, whatever was saved opens as the store is.
    #[test]
    fn an_index_saved_under_way_opens_true() {
        let td = tempfile::tempdir().unwrap();
        let root = td.path().join("s");
        let s = open(&root);
        let stop = AtomicBool::new(false);
        std::thread::scope(|sc| {
            for t in 0..3u8 {
                let (s, stop) = (&s, &stop);
                sc.spawn(move || {
                    let mut n = 0u32;
                    while !stop.load(Ordering::Relaxed) {
                        let k = t * 60 + (n % 50) as u8;
                        put(s, k, &[&format!("both{t}"), &format!("own{t}-{}", n % 70)]);
                        if n.is_multiple_of(3) {
                            s.get(&[k; 32]);
                        }
                        if n.is_multiple_of(7) {
                            s.drop_entry(&[k; 32], |_| true);
                        }
                        n += 1;
                    }
                });
            }
            let until = Instant::now() + Duration::from_secs(2);
            let mut saves = 0;
            while Instant::now() < until {
                saves += u32::from(s.save_index(|| true).unwrap());
            }
            stop.store(true, Ordering::Relaxed);
            assert!(saves > 3, "{saves}");
        });
        let again = open(&root);
        s.refresh_charges();
        again.refresh_charges();
        assert_same(&held(&s), &held(&again), "opened again");
        assert_true(&again, "opened again");
    }

    /// An entry indexed with other blobs than its file names is put right by the round that looks
    /// at each.
    #[test]
    fn a_wrong_entry_is_found_in_time() {
        let td = tempfile::tempdir().unwrap();
        let s = open(&td.path().join("s"));
        for k in 0..4 {
            put(&s, k, &["shared", &format!("own{k}")]);
        }
        {
            let mut ix = s.index();
            let mut it = ix.remove_entry(&[2; 32]).unwrap();
            it.blobs = Box::default();
            ix.insert_entry([2; 32], it);
        }
        for _ in 0..4 {
            s.check_an_entry();
        }
        assert_true(&s, "checked");
        assert!(lock(&s.checks).left.is_empty());
        s.check_an_entry();
        assert!(lock(&s.checks).left.is_empty(), "the next round waits");
    }
}
