//! Which builds of each unit a store keeps: those that are current somewhere. A checkout's
//! current build of a unit ([`super::thing_of`]) is the one it last stored or was given
//! ([`Store::claim`]). Once it has another, the one before goes, unless another checkout's current
//! build is still that one. So there is one copy for all checkouts at the same state, and one more
//! for each that is at another. Which result a compile gets is not decided here: only ever one
//! whose key matches.
//!
//! A build nobody claimed (stored by a daemon that was killed before it saved its index, or by one
//! handing over) goes once there is a newer one of its unit.

use super::*;

/// A checkout, and its current build of each unit.
#[derive(Debug)]
pub(super) struct Checkout {
    /// The device it was on when first seen: with that drive away, it is not gone.
    pub(super) dev: Option<u64>,
    pub(super) used: SystemTime,
    pub(super) units: HashMap<u64, Digest>,
}

/// Part of the [`Index`]. The checkouts' claims are kept across rebuilds.
#[derive(Debug, Default)]
pub(super) struct Current {
    pub(super) checkouts: HashMap<PathBuf, Checkout>,
    /// How many checkouts each entry is current for; absent means none.
    claims: HashMap<Digest, u32>,
    /// The indexed entries of each unit.
    builds: HashMap<u64, HashSet<Digest>>,
    /// Units that may have a build to let go.
    look_at: HashSet<u64>,
}

impl Current {
    pub(super) fn indexed(&mut self, key: Digest, thing: Option<u64>) {
        if let Some(t) = thing {
            self.builds.entry(t).or_default().insert(key);
        }
    }

    pub(super) fn removed(&mut self, key: &Digest, thing: Option<u64>) {
        if let Some(t) = thing
            && let Some(b) = self.builds.get_mut(&t)
        {
            b.remove(key);
            if b.is_empty() {
                self.builds.remove(&t);
            }
        }
    }

    /// Every entry is forgotten, for a rebuild.
    pub(super) fn clear(&mut self) {
        self.builds.clear();
    }

    pub(super) fn claimed(&self, key: &Digest) -> bool {
        self.claims.contains_key(key)
    }

    fn let_go(&mut self, key: &Digest) {
        if let Some(n) = self.claims.get_mut(key) {
            *n -= 1;
            if *n == 0 {
                self.claims.remove(key);
            }
        }
    }

    /// Forget checkout `path`. Returns what was current for no other.
    fn forget(&mut self, path: &Path) -> Vec<Digest> {
        let Some(c) = self.checkouts.remove(path) else {
            return Vec::new();
        };
        let mut left = Vec::new();
        for k in c.units.into_values() {
            self.let_go(&k);
            if !self.claimed(&k) {
                left.push(k);
            }
        }
        left
    }

    /// Take a saved claim: what was claimed since the open is newer.
    pub(super) fn restore(&mut self, path: PathBuf, saved: Checkout) {
        let c = self.checkouts.entry(path).or_insert_with(|| Checkout {
            dev: saved.dev,
            used: saved.used,
            units: HashMap::new(),
        });
        for (t, k) in saved.units {
            if let std::collections::hash_map::Entry::Vacant(v) = c.units.entry(t) {
                v.insert(k);
                *self.claims.entry(k).or_default() += 1;
            }
        }
    }
}

impl Index {
    /// The builds of unit `t` to let go: current for no checkout, and not the newest.
    fn superseded(&self, t: u64) -> Vec<Digest> {
        let Some(keys) = self.current.builds.get(&t).filter(|b| b.len() > 1) else {
            return Vec::new();
        };
        let when = |k: &Digest| self.entries.get(k).map(|it| (it.atime, *k));
        let newest = keys.iter().filter_map(when).max().map(|n| n.1);
        (keys.iter().copied())
            .filter(|k| !self.current.claimed(k) && Some(*k) != newest)
            .collect()
    }
}

/// Counts the times a store had a build to let go, and wakes who waits for that
/// ([`wait_superseded`]).
static SUPERSEDED: (Mutex<u64>, Condvar) = (Mutex::new(0), Condvar::new());

/// Wait until a store of this process has a build to let go ([`Store::drop_superseded`]) that it
/// had not when this last returned (`seen`: 0 at first).
pub fn wait_superseded(seen: &mut u64) {
    let mut n = lock(&SUPERSEDED.0);
    while *n == *seen {
        n = SUPERSEDED.1.wait(n).unwrap_or_else(|p| p.into_inner());
    }
    *seen = *n;
}

impl Store {
    /// Entry `e`, stored or found under `key`, is now `checkout`'s current build of its unit. The
    /// one it had before is deleted in the background ([`Store::drop_superseded`]) unless another
    /// checkout has it. Nothing for an entry whose unit is not known.
    pub fn claim(&self, key: &Digest, e: &Entry, checkout: &Path) {
        let Some(thing) = thing_of(e) else {
            return;
        };
        // Read outside the lock: a sick drive must not hold up other requests.
        let known = (self.index().current.checkouts).contains_key(checkout);
        let dev = (!known)
            .then(|| crate::sys::fs::device(checkout).ok())
            .flatten();
        let wake = {
            let mut ix = self.index();
            let ix = &mut *ix;
            let cur = &mut ix.current;
            let now = SystemTime::now();
            if !cur.checkouts.contains_key(checkout) {
                let new = Checkout {
                    dev,
                    used: now,
                    units: HashMap::new(),
                };
                cur.checkouts.insert(checkout.to_path_buf(), new);
            }
            let Some(c) = cur.checkouts.get_mut(checkout) else {
                return;
            };
            c.used = now;
            let before = c.units.insert(thing, *key);
            if before != Some(*key) {
                ix.changes += 1;
                *cur.claims.entry(*key).or_default() += 1;
                if let Some(b) = before {
                    cur.let_go(&b);
                }
            }
            let others = cur.builds.get(&thing).is_some_and(|b| {
                b.len() > 1 && b.iter().any(|k| k != key && !cur.claims.contains_key(k))
            });
            others && cur.look_at.insert(thing)
        };
        if wake {
            *lock(&SUPERSEDED.0) += 1;
            SUPERSEDED.1.notify_all();
        }
    }

    /// Delete the builds that are current for no checkout and of which there is a newer one, of
    /// the units claimed since the last call. Nothing while the store is being indexed: they wait.
    /// Lookups get their turn between any two ([`Turns`]). Returns how many went, and their bytes.
    pub fn drop_superseded(&self) -> (u64, u64) {
        let units = {
            let mut ix = self.index();
            if !ix.built {
                return (0, 0);
            }
            std::mem::take(&mut ix.current.look_at)
        };
        let mut turns = Turns::default();
        let (mut n, mut freed) = (0, 0);
        for t in units {
            let mut old = Vec::new();
            turns.hold(|| old = self.index().superseded(t));
            for k in old {
                turns.hold(|| {
                    let mut old = false;
                    // Unless it was claimed or used since.
                    let gone = self.drop_entry(&k, |ix| {
                        old = ix.superseded(t).contains(&k);
                        old
                    });
                    freed += gone.freed;
                    n += u64::from(old && !gone.stayed);
                });
            }
        }
        (n, freed)
    }

    /// Forget the checkouts that built nothing for `idle`, and those that built nothing for
    /// `gone_after` and are deleted (`gone`, given each one's path, device and last use), and
    /// delete what was current only for them, with any build no checkout claimed for `idle` and all
    /// [`Store::drop_superseded`] deletes, over the whole store. Returns how many entries went, and
    /// their bytes.
    pub fn drop_unclaimed(
        &self,
        idle: Duration,
        gone_after: Duration,
        gone: &dyn Fn(&Path, Option<u64>, SystemTime) -> bool,
    ) -> (u64, u64) {
        let past = |when: SystemTime, d: Duration| when.elapsed().is_ok_and(|e| e >= d);
        let seen: Vec<(PathBuf, Option<u64>, SystemTime)> = {
            let ix = self.index();
            if !ix.built {
                return (0, 0);
            }
            (ix.current.checkouts.iter())
                .map(|(p, c)| (p.clone(), c.dev, c.used))
                .collect()
        };
        let out: Vec<_> = (seen.into_iter())
            .filter(|(p, dev, used)| {
                past(*used, idle) || past(*used, gone_after) && gone(p, *dev, *used)
            })
            .collect();
        let left: Vec<(Digest, SystemTime)> = {
            let mut ix = self.index();
            let ix = &mut *ix;
            let mut left = Vec::new();
            for (p, _, used) in out {
                // Unless it built since.
                if ix.current.checkouts.get(&p).is_some_and(|c| c.used == used) {
                    left.extend(ix.current.forget(&p));
                    ix.changes += 1;
                }
            }
            // Claims of what was evicted or deleted.
            for c in ix.current.checkouts.values_mut() {
                c.units.retain(|_, k| ix.entries.contains_key(k));
            }
            (ix.current.claims).retain(|k, _| ix.entries.contains_key(k));
            left.extend(
                (ix.entries.iter())
                    .filter(|(k, it)| {
                        it.thing.is_some() && !ix.current.claimed(k) && past(it.atime, idle)
                    })
                    .map(|(k, _)| *k),
            );
            let many = ix.current.builds.iter().filter(|(_, b)| b.len() > 1);
            ix.current.look_at.extend(many.map(|(t, _)| *t));
            (left.into_iter())
                .filter_map(|k| Some((k, ix.entries.get(&k)?.atime)))
                .collect()
        };
        let mut turns = Turns::default();
        let (mut n, mut freed) = (0, 0);
        for (k, when) in left {
            turns.hold(|| {
                let mut old = false;
                // Unless it was claimed or used since.
                let gone = self.drop_entry(&k, |ix| {
                    let same = ix.entries.get(&k).is_some_and(|it| it.atime == when);
                    old = same && !ix.current.claimed(&k);
                    old
                });
                freed += gone.freed;
                n += u64::from(old && !gone.stayed);
            });
        }
        let more = self.drop_superseded();
        (n + more.0, freed + more.1)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    const HOUR: Duration = Duration::from_secs(3600);

    fn open(root: &Path) -> Store {
        let s = Store::open(root, u64::MAX).unwrap();
        s.wait_indexed();
        s
    }

    /// The key of build `v` of unit `unit`.
    fn key(unit: u8, v: u8) -> Digest {
        let mut k = [unit; 32];
        k[1] = v;
        k
    }

    fn entry_of(d: Digest, unit: u8, len: usize) -> Entry {
        Entry {
            outputs: vec![OutputRef {
                path: format!("@T@/debug/deps/libu-00000000000000{unit:02x}.rlib"),
                digest: d,
                exec: false,
                size: len as u64,
            }],
            stdout: Vec::new(),
            stderr: Vec::new(),
            manifest: DepInfo::default(),
            dir_bound: false,
            compile_ms: 0,
            prekey: Some(key(unit, 0xff)),
            unit: None,
            remote: false,
        }
    }

    /// Checkout `at` builds unit `unit` at version `v`, as a compile does. True if it was a hit.
    fn build(s: &Store, at: &Path, unit: u8, v: u8) -> bool {
        // Each use later than the last.
        std::thread::sleep(Duration::from_millis(2));
        let k = key(unit, v);
        if let Some(e) = s.get(&k) {
            assert_eq!(s.read_blob(&e.outputs[0].digest).unwrap()[..2], [unit, v]);
            s.claim(&k, &e, at);
            return true;
        }
        let src = s.root().parent().unwrap().join("output");
        let mut bytes = vec![0; 1000];
        bytes[..2].copy_from_slice(&[unit, v]);
        fs::write(&src, bytes).unwrap();
        let e = entry_of(s.put_blob(&src).unwrap(), unit, 1000);
        s.put(&k, &e).unwrap();
        s.claim(&k, &e, at);
        false
    }

    fn counts(s: &Store) -> (usize, usize) {
        let files = |part: &str| list_files(&s.root.join(part)).len();
        assert_eq!(s.index().entries.len(), files("entries"));
        assert_eq!(s.index().blobs.len(), files("blobs"));
        (files("entries"), files("blobs"))
    }

    fn checkouts<const N: usize>(td: &Path) -> [PathBuf; N] {
        std::array::from_fn(|i| {
            let p = td.join(format!("checkout-{i}"));
            fs::create_dir_all(&p).unwrap();
            p
        })
    }

    /// Several checkouts edit and build in turn: of each unit there is one copy for each state a
    /// checkout is at, never an older one, and going back and forth between checkouts at different
    /// states hits.
    #[test]
    fn older_builds_go_as_newer_ones_come() {
        let td = tempfile::tempdir().unwrap();
        let s = open(&td.path().join("store"));
        let [a, b, c] = checkouts(td.path());
        const UNITS: u8 = 5;
        for v in 1..=20 {
            for at in [&a, &b, &c] {
                for u in 0..UNITS {
                    // The first unit is built by each checkout in its own version.
                    let own = if u == 0 {
                        [&a, &b, &c].iter().position(|x| *x == at)
                    } else {
                        None
                    };
                    build(&s, at, u, v + own.map_or(0, |i| 50 * (i as u8 + 1)));
                }
            }
            s.drop_superseded();
            assert_eq!(counts(&s), (UNITS as usize + 2, UNITS as usize + 2));
        }
        // a stays at 20, b and c go on: a's builds stay for as long as they are its own.
        for v in 21..=25 {
            for at in [&b, &c] {
                assert_eq!(build(&s, at, 1, v), at == &c);
            }
            assert!(build(&s, &a, 1, 20), "switching back hits");
            s.drop_superseded();
            assert_eq!(counts(&s), (UNITS as usize + 3, UNITS as usize + 3));
        }
        assert!(build(&s, &a, 1, 25));
        assert_eq!(s.drop_superseded().0, 1);
        assert!(s.get(&key(1, 20)).is_none());
    }

    /// The blob of a build let go stays while another entry uses it, or a compile holds it.
    #[test]
    fn a_shared_blob_outlives_a_superseded_build() {
        let td = tempfile::tempdir().unwrap();
        let s = open(&td.path().join("store"));
        let [a] = checkouts(td.path());
        build(&s, &a, 1, 1);
        let e = s.get(&key(1, 1)).unwrap();
        let d = e.outputs[0].digest;
        s.put(&key(2, 1), &entry_of(d, 2, 1000)).unwrap();
        build(&s, &a, 1, 2);
        assert_eq!(s.drop_superseded().0, 1);
        assert!(s.has_blob(&d) && s.get(&key(2, 1)).is_some());
        let held = s.pending(&[s.get(&key(1, 2)).unwrap().outputs[0].digest]);
        build(&s, &a, 1, 3);
        assert_eq!(s.drop_superseded().0, 1);
        assert_eq!(counts(&s), (2, 3));
        drop(held);
    }

    /// What was claimed survives a restart, from the saved index; without one, the newest build of
    /// each unit stays, and those before it go.
    #[test]
    fn claims_are_saved() {
        let td = tempfile::tempdir().unwrap();
        let root = td.path().join("store");
        let [a, b] = checkouts(td.path());
        let never = |_: &Path, _: Option<u64>, _: SystemTime| false;
        {
            let s = open(&root);
            build(&s, &a, 1, 1);
            build(&s, &b, 1, 2);
            build(&s, &b, 2, 1);
            assert!(s.save_index(|| true).unwrap());
            // After the save, as by a daemon that is killed then.
            build(&s, &b, 2, 2);
        }
        {
            let s = open(&root);
            assert_eq!(s.drop_unclaimed(HOUR, HOUR, &never).0, 0);
            assert_eq!(counts(&s), (4, 4));
            // Its next build of the unit lets go of both.
            build(&s, &b, 2, 3);
            assert_eq!(s.drop_superseded().0, 2);
            assert!(build(&s, &a, 1, 1) && build(&s, &b, 1, 2));
            assert_eq!(s.drop_superseded().0, 0);
        }
        fs::remove_file(root.join(INDEX_FILE)).unwrap();
        let s = open(&root);
        assert_eq!(s.drop_unclaimed(HOUR, HOUR, &never).0, 1);
        assert!(build(&s, &a, 1, 2) && build(&s, &a, 2, 3));
        assert_eq!(counts(&s), (2, 2));
    }

    /// The builds of a deleted checkout go, and so do those of one idle for long, but not what
    /// another checkout is at too.
    #[test]
    fn a_deleted_checkouts_builds_go() {
        let td = tempfile::tempdir().unwrap();
        let s = open(&td.path().join("store"));
        let [a, b] = checkouts(td.path());
        for u in 1..=3 {
            build(&s, &a, u, 1);
            build(&s, &b, u, if u == 1 { 1 } else { 2 });
        }
        let gone = |p: &Path, dev: Option<u64>, _: SystemTime| {
            assert!(dev.is_some());
            !p.exists()
        };
        fs::remove_dir_all(&b).unwrap();
        assert_eq!(s.drop_unclaimed(HOUR, HOUR, &gone).0, 0, "just used");
        assert_eq!(s.drop_unclaimed(HOUR, Duration::ZERO, &gone).0, 2);
        assert!((1..=3).all(|u| build(&s, &a, u, 1)));
        assert_eq!(counts(&s), (3, 3));
        assert_eq!(s.drop_unclaimed(Duration::ZERO, HOUR, &gone).0, 3);
        assert_eq!(counts(&s), (0, 0));
        assert!(s.index().current.checkouts.is_empty());
    }

    /// Checkouts build while the old builds are deleted: nobody is given a wrong or broken build,
    /// and at the end there is one of each unit for each.
    #[test]
    fn builds_go_on_while_older_ones_go() {
        let td = tempfile::tempdir().unwrap();
        let s = open(&td.path().join("store"));
        let places: [PathBuf; 4] = checkouts(td.path());
        let done = AtomicBool::new(false);
        std::thread::scope(|sc| {
            let deleting = sc.spawn(|| {
                while !done.load(Ordering::Relaxed) {
                    s.drop_superseded();
                }
            });
            let builders: Vec<_> = (places.iter().enumerate())
                .map(|(i, at)| {
                    let s = &s;
                    sc.spawn(move || {
                        for v in 1..=40 {
                            let (k, src) = (key(1, v), at.join("output"));
                            let mut bytes = vec![0; 1000];
                            bytes[..2].copy_from_slice(&[1, v]);
                            fs::write(&src, bytes).unwrap();
                            let e = s.get(&k).unwrap_or_else(|| {
                                let mut held = s.pending(&[]);
                                let e = entry_of(held.put_blob(&src).unwrap(), 1, 1000);
                                s.put(&k, &e).unwrap();
                                e
                            });
                            s.claim(&k, &e, at);
                            // Deleted between the put and the claim (another checkout was
                            // ahead), it is compiled again; never another build's.
                            if let Ok(b) = s.read_blob(&e.outputs[0].digest) {
                                assert_eq!(b[..2], [1, v], "checkout {i}");
                            }
                        }
                    })
                })
                .collect();
            for b in builders {
                b.join().unwrap();
            }
            done.store(true, Ordering::Relaxed);
            deleting.join().unwrap();
        });
        s.drop_superseded();
        assert_eq!(s.index().entries.len(), 1);
        assert!(s.get(&key(1, 40)).is_some());
        s.evict_for(None, 0).unwrap();
    }
}
