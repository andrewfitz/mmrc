//! Content-addressed store: blobs plus entry and manifest metadata.
//!
//! Layout under the root: `blobs/ab/<hex>`, `entries/ab/<hex>`, `manifests/ab/<hex>`, `tmp/`.
//! Every write goes to `tmp/` and is linked or renamed into place. Entry and manifest files are
//! a format byte followed by postcard.
//!
//! Encrypted at rest (the daemon's [`Sealing`] switch on), the store writes the same files
//! sealed ([`crate::seal`]) into a second tree, `sealed/{blobs,entries,manifests}/ab/<hex>`,
//! named by the same digests (of the plaintext). Reads look in both trees, the sealed one only
//! with the key; the index, size checks and eviction count plaintext sizes. A sealed blob is
//! never cloned or linked out of the store: restores decrypt it into place.
//! [`Store::convert_tick`] moves files across, one at a time, to the tree the switch says.
//!
//! Each open store keeps an [`Index`] of its files, built by one walk when the store opens and
//! kept current by every put, get and eviction, so eviction never walks the store or parses an
//! entry. It is saved in the root now and then and as the daemon ends ([`saved`]): the next walk
//! then lists the files, and reads only those that are new or changed.

use crate::Digest;
use crate::depinfo::DepInfo;
use crate::hashcache::hex;
use crate::seal::{self, Kind, SealKey, Sealing};
use object::macho::{MachHeader32, MachHeader64};
use object::read::archive::ArchiveFile;
use object::read::macho::{MachHeader, Nlist};
use object::{Endianness, FileKind, ReadCache, ReadRef};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::{self, Read};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime};

mod clear;
mod current;
mod saved;

pub use clear::{Cleared, clean_root, remove_aside};
pub use current::wait_superseded;
pub use saved::INDEX_FILE;

/// Maximum candidate manifests kept per pre-key.
const MAX_MANIFESTS: usize = 8;

/// First byte of every entry file; postcard of [`Entry`] follows. Any other first byte reads as
/// a miss.
pub const ENTRY_FORMAT: u8 = 1;

/// First byte of every manifest file; postcard of the `Vec<DepInfo>` follows.
const MANIFEST_FORMAT: u8 = 1;

/// Metadata for one cached compile.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub outputs: Vec<OutputRef>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub manifest: DepInfo,
    pub dir_bound: bool,
    /// Wall time of the compile that made it on this machine's terms, ms
    /// ([`crate::daemon::saved`]).
    pub compile_ms: u64,
    /// Pre-key whose manifest leads to this entry: eviction keeps a manifest while one of its
    /// entries is left, and a hit keeps the manifest as recent as the entry.
    pub prekey: Option<Digest>,
    /// Which cargo unit this compile was (package, target, profile, features), for `doctor`'s
    /// feature variants. `None` when unknown.
    pub unit: Option<UnitInfo>,
    /// The compile ran on a peer.
    pub remote: bool,
}

/// One stored output of an entry.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutputRef {
    /// Output path, with the root placeholders.
    pub path: String,
    /// Its blob.
    pub digest: Digest,
    /// The executable bit.
    pub exec: bool,
    /// The blob's size in bytes: [`Store::get`] misses on a blob of another size.
    pub size: u64,
}

/// The cargo unit an entry was compiled for.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnitInfo {
    pub package: String,
    pub version: String,
    pub target: String,
    pub crate_types: Vec<String>,
    pub profile: String,
    pub features: Vec<String>,
}

/// Where a path occurs in a file (see [`classify`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Occurrence {
    /// Nowhere.
    None,
    /// Only inside `N_OSO` strings: a Mach-O binary's debug map, naming the object files that
    /// hold its debuginfo.
    DebugMapOnly,
    /// Somewhere else: the file depends on the path.
    Bound,
}

/// One entry file in the [`Index`].
#[derive(Debug)]
struct IndexedEntry {
    size: u64,
    /// Which file it was read from or written to ([`stamp_of`]).
    stamp: u64,
    /// Last use: the file's mtime at the walk, then the time of each put and hit.
    atime: SystemTime,
    /// Its outputs' blobs (none for a file that doesn't parse).
    blobs: Box<[Digest]>,
    prekey: Option<Digest>,
    /// Sealed, and indexed while there was no key to read it: its blobs are not known.
    locked: bool,
    /// Hit since it was put: in the protected segment, which eviction takes from only once
    /// the probation segment (entries put and not hit since) is gone.
    protected: bool,
    /// What it is a build of ([`thing_of`]).
    thing: Option<u64>,
}

/// One manifest file in the [`Index`].
#[derive(Debug)]
struct IndexedManifest {
    size: u64,
    atime: SystemTime,
}

/// What eviction needs to know about a store, kept in memory: each entry's size, last use,
/// blobs and pre-key, each manifest's size and last use, each blob's size and the bytes of it
/// no other file shares, and how many entries use each blob.
#[derive(Debug, Default)]
struct Index {
    /// Bumped by each rebuild (and when the store closes): a walk of an older generation stops.
    generation: u64,
    /// The walk of this generation finished.
    built: bool,
    entries: HashMap<Digest, IndexedEntry>,
    manifests: HashMap<Digest, IndexedManifest>,
    /// Blob files and their sizes, in digest order (the scrubber's).
    blobs: BTreeMap<Digest, u64>,
    /// Entries using each blob (an entry using it twice counts twice); absent means none.
    refs: HashMap<Digest, u32>,
    /// The entries of each pre-key; absent means none.
    by_prekey: HashMap<Digest, HashSet<Digest>>,
    /// Holds on blobs by [`PendingGuard`]s; absent means none. Kept across rebuilds.
    pending: HashMap<Digest, u32>,
    /// When each blob that no entry uses was last let go of by the [`PendingGuard`]s that held
    /// it (a peer's job input or output), or its mtime at the walk: it is kept for the next job
    /// a while ([`UNUSED_FOR`]). One absent here goes with the next eviction pass.
    released: HashMap<Digest, SystemTime>,
    /// Bytes of every indexed file (plaintext bytes, for sealed files).
    total: u64,
    /// The bytes of each blob no other file shares (a clone in a target dir, a hard link),
    /// where fewer than its size; absent means all of them.
    charges: HashMap<Digest, u64>,
    /// The bytes of blobs other files share: of each blob, its size less its charge.
    shared: u64,
    /// Entries indexed locked ([`IndexedEntry::locked`]): while there are any, no blob counts
    /// as unused.
    locked: usize,
    /// While a walk runs: what was removed since it began, whose files it may have listed before.
    gone: Option<HashSet<Digest>>,
    /// Changes to what [`Store::save_index`] saves since the last save.
    changes: u64,
    /// Which entries are current for which checkout.
    current: current::Current,
}

impl IndexedEntry {
    /// Entry `e`, of `size` bytes, used now.
    fn of(e: &Entry, size: u64) -> IndexedEntry {
        IndexedEntry {
            size,
            stamp: 0,
            atime: SystemTime::now(),
            blobs: e.outputs.iter().map(|o| o.digest).collect(),
            prekey: e.prekey,
            locked: false,
            protected: false,
            thing: thing_of(e),
        }
    }
}

impl Index {
    /// Index entry `key`, replacing what was indexed for it.
    fn insert_entry(&mut self, key: Digest, it: IndexedEntry) {
        self.forget_entry(&key);
        self.changes += 1;
        for d in &it.blobs {
            *self.refs.entry(*d).or_default() += 1;
            self.released.remove(d);
        }
        if let Some(pk) = it.prekey {
            self.by_prekey.entry(pk).or_default().insert(key);
        }
        self.total += it.size;
        self.locked += usize::from(it.locked);
        self.current.indexed(key, it.thing);
        self.entries.insert(key, it);
    }

    /// Forget entry `key`, whose file was removed. A blob it leaves unused stays until an
    /// eviction pass.
    fn remove_entry(&mut self, key: &Digest) -> Option<IndexedEntry> {
        self.note_gone(key);
        self.forget_entry(key)
    }

    fn forget_entry(&mut self, key: &Digest) -> Option<IndexedEntry> {
        let it = self.entries.remove(key)?;
        self.changes += 1;
        for d in &it.blobs {
            if let Some(n) = self.refs.get_mut(d) {
                *n -= 1;
                if *n == 0 {
                    self.refs.remove(d);
                }
            }
        }
        if let Some(pk) = it.prekey
            && let Some(keys) = self.by_prekey.get_mut(&pk)
        {
            keys.remove(key);
            if keys.is_empty() {
                self.by_prekey.remove(&pk);
            }
        }
        self.total = self.total.saturating_sub(it.size);
        self.locked -= usize::from(it.locked);
        self.current.removed(key, it.thing);
        Some(it)
    }

    /// The file named `d` was removed: a walk under way leaves it out.
    fn note_gone(&mut self, d: &Digest) {
        if let Some(gone) = &mut self.gone {
            gone.insert(*d);
        }
    }

    fn insert_manifest(&mut self, prekey: Digest, m: IndexedManifest) {
        self.total += m.size;
        if let Some(old) = self.manifests.insert(prekey, m) {
            self.total = self.total.saturating_sub(old.size);
        }
    }

    fn remove_manifest(&mut self, prekey: &Digest) -> Option<IndexedManifest> {
        self.note_gone(prekey);
        let m = self.manifests.remove(prekey)?;
        self.total = self.total.saturating_sub(m.size);
        Some(m)
    }

    /// Index blob `d` as `size` bytes, all of them its own.
    fn set_blob(&mut self, d: Digest, size: u64) {
        self.uncharge(&d);
        self.changes += 1;
        self.total += size;
        if let Some(old) = self.blobs.insert(d, size) {
            self.total = self.total.saturating_sub(old);
        }
    }

    fn remove_blob(&mut self, d: &Digest) {
        self.note_gone(d);
        self.uncharge(d);
        self.released.remove(d);
        if let Some(size) = self.blobs.remove(d) {
            self.changes += 1;
            self.total = self.total.saturating_sub(size);
        }
    }

    /// Blob `d` has `private` bytes no other file shares (at most its size).
    fn charge(&mut self, d: &Digest, private: u64) {
        let Some(&size) = self.blobs.get(d) else {
            return;
        };
        self.uncharge(d);
        if private < size {
            self.charges.insert(*d, private);
            self.shared += size - private;
        }
    }

    /// Forget blob `d`'s charge: all of it is its own.
    fn uncharge(&mut self, d: &Digest) {
        if let Some(old) = self.charges.remove(d) {
            let size = self.blobs.get(d).copied().unwrap_or(old);
            self.shared = self.shared.saturating_sub(size.saturating_sub(old));
        }
    }

    /// The bytes of blob `d` no other file shares (0 if not indexed).
    fn charge_of(&self, d: &Digest) -> u64 {
        let size = self.blobs.get(d).copied().unwrap_or(0);
        self.charges.get(d).copied().unwrap_or(size)
    }

    /// The bytes the store is charged: [`Index::total`] less the bytes of blobs other files
    /// share.
    fn charged(&self) -> u64 {
        self.total.saturating_sub(self.shared)
    }

    /// The blobs deleting entry `k` would delete (those no other entry uses and no ingest
    /// holds), with their sizes and charges.
    fn own_blobs(&self, k: &Digest) -> Vec<(Digest, u64, u64)> {
        let Some(it) = self.entries.get(k) else {
            return Vec::new();
        };
        let mut own: Vec<(Digest, u64, u64)> = Vec::new();
        for d in it.blobs.iter() {
            let uses = it.blobs.iter().filter(|x| *x == d).count() as u32;
            let sole = self.refs.get(d).is_some_and(|&n| n == uses);
            if sole
                && self.locked == 0
                && !self.pending.contains_key(d)
                && !own.iter().any(|(x, _, _)| x == d)
                && let Some(&size) = self.blobs.get(d)
            {
                own.push((*d, size, self.charge_of(d)));
            }
        }
        own
    }

    /// Move the least recently used protected entries back to probation until the protected
    /// ones hold at most `share` bytes (an entry's own file and its blobs' charges).
    fn demote(&mut self, share: u64) {
        let mut protected: Vec<(SystemTime, Digest, u64)> = (self.entries.iter())
            .filter(|(_, it)| it.protected)
            .map(|(k, it)| {
                let blobs: u64 = it.blobs.iter().map(|d| self.charge_of(d)).sum();
                (it.atime, *k, it.size + blobs)
            })
            .collect();
        let mut held: u64 = protected.iter().map(|p| p.2).sum();
        protected.sort_by_key(|p| (p.0, p.1));
        for (_, k, bytes) in protected {
            if held <= share {
                break;
            }
            if let Some(it) = self.entries.get_mut(&k) {
                it.protected = false;
            }
            held -= bytes;
        }
    }

    /// Deleting entry `k` would free almost nothing: the blobs it alone uses are less than
    /// [`KEEP_SHARED_PERCENT`] its own, the rest of their blocks shared with other files.
    fn frees_nothing(&self, k: &Digest) -> bool {
        let own = self.own_blobs(k);
        let size: u64 = own.iter().map(|b| b.1).sum();
        let charge: u64 = own.iter().map(|b| b.2).sum();
        size > 0 && charge < size / 100 * KEEP_SHARED_PERCENT
    }

    /// No entry uses blob `d` and no ingest holds it (and no entry is locked, whose blobs
    /// are not known).
    fn unused(&self, d: &Digest) -> bool {
        self.locked == 0 && !self.refs.contains_key(d) && !self.pending.contains_key(d)
    }

    /// Blob `d` was last used at `when`: noted if no entry uses it.
    fn release(&mut self, d: &Digest, when: SystemTime) {
        if self.unused(d) && self.blobs.contains_key(d) {
            self.released.insert(*d, when);
        }
    }

    /// When the unused blob `d` was last used, if that is less than [`UNUSED_FOR`] ago.
    fn used_lately(&self, d: &Digest) -> Option<SystemTime> {
        (self.released.get(d).copied()).filter(|t| t.elapsed().map_or(true, |e| e < UNUSED_FOR))
    }

    /// Forget every file, for a rebuild (holds stay, and what is current for each checkout).
    fn clear(&mut self) {
        self.built = false;
        self.gone = Some(HashSet::new());
        self.entries.clear();
        self.manifests.clear();
        self.blobs.clear();
        self.refs.clear();
        self.by_prekey.clear();
        self.released.clear();
        self.total = 0;
        self.charges.clear();
        self.shared = 0;
        self.locked = 0;
        self.current.clear();
    }
}

/// The index and what waits on it, shared with the thread that walks the store.
struct Shared {
    index: Mutex<Index>,
    /// Notified when a walk finishes.
    built: Condvar,
    /// Entry files read (by the walk and by lookups), for tests.
    #[cfg(feature = "test-hooks")]
    entry_reads: AtomicU64,
    /// Reads of the walk still to fail as if out of file descriptors.
    #[cfg(test)]
    short: AtomicU64,
}

impl Shared {
    fn index(&self) -> MutexGuard<'_, Index> {
        self.index.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn read_entry_file(&self, p: &Path) -> io::Result<Vec<u8>> {
        #[cfg(feature = "test-hooks")]
        self.entry_reads.fetch_add(1, Ordering::Relaxed);
        #[cfg(test)]
        self.fail_short()?;
        fs::read(p)
    }

    /// The dir `d` as the walk lists it.
    fn list_dir(&self, d: &Path) -> io::Result<fs::ReadDir> {
        #[cfg(test)]
        self.fail_short()?;
        fs::read_dir(d)
    }

    /// Tests: out of file descriptors for the next [`Shared::short`] reads.
    #[cfg(test)]
    fn fail_short(&self) -> io::Result<()> {
        let mut left = self.short.load(Ordering::Relaxed);
        while left > 0 {
            let less = left - 1;
            match (self.short).compare_exchange(left, less, Ordering::Relaxed, Ordering::Relaxed) {
                Ok(_) => return Err(io::Error::from_raw_os_error(libc::EMFILE)),
                Err(now) => left = now,
            }
        }
        Ok(())
    }
}

/// The on-disk store. Safe to share between threads.
pub struct Store {
    root: PathBuf,
    /// The blobs a power cut may have torn.
    unsure: Option<Unsure>,
    /// The cap; the daemon sets it from the config in force before each check.
    cap_bytes: AtomicU64,
    /// See [`Store::set_cap_waits`].
    cap_waits: AtomicBool,
    manifest_lock: Mutex<()>,
    /// One per shard dir of blobs ([`Store::blob_lock`]).
    blob_locks: [Mutex<()>; 256],
    shared: Arc<Shared>,
    /// An eviction pass is running (at most one per store).
    evicting: Mutex<bool>,
    /// When the pass running (or the last) began, and until when the store rests after it
    /// ([`Store::resting`]).
    pass_times: Mutex<(Option<Instant>, Option<Instant>)>,
    /// When the blobs' unshared bytes were last measured ([`Store::refresh_charges`]).
    measured: Mutex<Option<Instant>>,
    /// Blobs measured since the store was opened (`test-hooks`).
    #[cfg(any(test, feature = "test-hooks"))]
    measures: AtomicU64,
    /// Notified when a pass ends.
    eviction_done: Condvar,
    /// When the index was last saved (or read back at the open), and whether sealed; held while
    /// it is saved.
    index_saved: Arc<Mutex<Option<(Instant, bool)>>>,
    /// See [`Store::check_an_entry`].
    checks: Mutex<Checks>,
    /// Held by [`Store::catch_up`].
    catching_up: Mutex<()>,
    /// Bytes given up to the free-space floor since the volume last had the floor free.
    floor_cut: AtomicU64,
    /// The volume is in emergency: nothing new is stored.
    emergency: AtomicBool,
    /// While an eviction pass measures a batch: the private bytes (see [`private_bytes`]) of
    /// the files deleted, and whether one was unknown.
    tally: Mutex<Option<(u64, bool)>>,
    /// Bytes restores copied where a clone was not possible.
    plain_copied: AtomicU64,
    /// The encryption switch and key, shared with the daemon's other stores.
    sealing: Arc<Sealing>,
    /// The sealed tree may hold files: it was there at open, or something was sealed since.
    /// While not, reads never look in it.
    sealed_seen: AtomicBool,
    /// Where [`Store::convert_tick`] is.
    convert: Mutex<Convert>,
    /// The [`Sealing::epoch`] of the last round of [`Store::convert_tick`] that found nothing
    /// to move ([`NOT_CONVERTED`]: none yet).
    converted_for: AtomicU64,
    /// A file was put in the tree the switch is not for since [`Store::convert_tick`] last
    /// looked: its write began before the switch changed.
    stray: AtomicBool,
    /// When the store was opened.
    opened: Instant,
    /// Bytes this store wrote and hashed itself (`test-hooks`): [`Store::bytes_moved`].
    #[cfg(any(test, feature = "test-hooks"))]
    moved: (AtomicU64, AtomicU64),
}

/// [`Store::check_an_entry`]'s place: the entries left of its round, and when that began.
#[derive(Debug, Default)]
struct Checks {
    left: Vec<Digest>,
    began: Option<Instant>,
}

/// A round of [`Store::check_an_entry`] begins at most this often.
const CHECK_ROUND: Duration = Duration::from_secs(24 * 60 * 60);

/// [`Store::convert_tick`]'s place: the next shard dir to look in, and whether the round
/// found anything to move so far.
#[derive(Debug, Default)]
struct Convert {
    /// Index into the shard dirs, [`CONVERT_KINDS`] × 256.
    next: usize,
    /// Something was moved (or could not be) since the round began.
    found: bool,
    /// Something was moved, or found gone, since the round began.
    moved: bool,
    /// The [`Sealing::epoch`] the last step ran for.
    epoch: u64,
    /// The last round moved nothing it found: the next begins then, or once the switch or the
    /// key changes ([`Sealing::epoch`]).
    rest_until: Option<(Instant, u64)>,
}

/// After a round of [`Store::convert_tick`] that could move nothing it found.
const CONVERT_REST: Duration = Duration::from_secs(600);

/// With the switch off, how long after a store is opened its locked entries
/// ([`IndexedEntry::locked`]) are kept from eviction: the key is asked for within a second or
/// so of the start, and again each [`seal::KEY_RETRY`].
const LOCKED_KEPT: Duration = Duration::from_secs(180);

/// The kinds of file [`Store::convert_tick`] moves, in its order.
const CONVERT_KINDS: [Kind; 3] = [Kind::Blob, Kind::Entry, Kind::Manifest];

/// [`Store::converted_for`] before any round finished.
const NOT_CONVERTED: u64 = u64::MAX;

/// The store can't seal or open a file: there is no cache key.
#[derive(Debug)]
pub struct KeyUnavailable;

impl std::fmt::Display for KeyUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the cache key is unavailable: encrypted files can't be written or read")
    }
}

impl std::error::Error for KeyUnavailable {}

/// [`KeyUnavailable`] as an error of `kind`.
fn key_unavailable(kind: io::ErrorKind) -> io::Error {
    io::Error::new(kind, KeyUnavailable)
}

/// Whether `e` is a store's [`KeyUnavailable`].
pub fn is_key_unavailable(e: &io::Error) -> bool {
    e.get_ref().is_some_and(|i| i.is::<KeyUnavailable>())
}

/// The store root's dir of sealed files, laid out as the root's plain ones.
pub const SEALED: &str = "sealed";

/// The parts of a store tree (plain, or under [`SEALED`]) that hold its files.
pub const TREE_PARTS: [&str; 3] = ["blobs", "entries", "manifests"];

fn part_of(kind: Kind) -> &'static str {
    match kind {
        Kind::Blob => "blobs",
        Kind::Entry => "entries",
        Kind::Manifest => "manifests",
    }
}

/// The file of `kind` named `d` in the store at `root`: in its sealed tree or its plain one.
fn file_path(root: &Path, sealed: bool, kind: Kind, d: &Digest) -> PathBuf {
    let h = hex(d);
    if sealed {
        shard(&root.join(SEALED), part_of(kind), &h, "")
    } else {
        shard(root, part_of(kind), &h, "")
    }
}

/// The trees reads look in, in order (`true`: the sealed one).
const PLAIN_ONLY: &[bool] = &[false];
const PLAIN_FIRST: &[bool] = &[false, true];
const SEALED_FIRST: &[bool] = &[true, false];

/// What [`Store::read_meta`] read: the plaintext and the file it came from.
struct Meta {
    bytes: Vec<u8>,
    path: PathBuf,
}

/// A blob being read ([`Store::open_blob`]): its file, or the plaintext of its sealed file.
pub enum BlobReader {
    Plain(fs::File),
    Sealed(Box<seal::Opener<fs::File>>),
}

impl std::fmt::Debug for BlobReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BlobReader::Plain(_) => f.write_str("BlobReader::Plain"),
            BlobReader::Sealed(_) => f.write_str("BlobReader::Sealed"),
        }
    }
}

impl Read for BlobReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            BlobReader::Plain(f) => f.read(buf),
            BlobReader::Sealed(o) => o.read(buf),
        }
    }

    fn read_to_end(&mut self, buf: &mut Vec<u8>) -> io::Result<usize> {
        match self {
            // Knows the file's length: read in one go.
            BlobReader::Plain(f) => f.read_to_end(buf),
            BlobReader::Sealed(o) => o.read_to_end(buf),
        }
    }
}

impl BlobReader {
    /// Pass over the next `n` plaintext bytes.
    pub fn skip(&mut self, n: u64) -> io::Result<()> {
        use std::io::Seek;
        match self {
            BlobReader::Plain(f) => {
                f.seek(io::SeekFrom::Current(
                    i64::try_from(n).map_err(io::Error::other)?,
                ))?;
            }
            BlobReader::Sealed(o) => {
                io::copy(&mut o.take(n), &mut io::sink())?;
            }
        }
        Ok(())
    }

    /// The blob's file, when its bytes are its plaintext.
    pub fn plain_file(&mut self) -> Option<&mut fs::File> {
        match self {
            BlobReader::Plain(f) => Some(f),
            BlobReader::Sealed(_) => None,
        }
    }
}

impl std::fmt::Debug for Store {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Store")
            .field("root", &self.root)
            .field("cap_bytes", &self.cap_bytes())
            .finish_non_exhaustive()
    }
}

/// Holds blobs against eviction (see [`Store::pending`]); dropping it releases them.
#[derive(Debug)]
pub struct PendingGuard<'a> {
    store: &'a Store,
    blobs: Vec<Digest>,
}

impl PendingGuard<'_> {
    /// [`Store::put_blob`], holding the blob from before it is in place.
    pub fn put_blob(&mut self, src: &Path) -> io::Result<Digest> {
        self.put_blob_with_progress(src, &|| {})
    }

    /// [`Store::put_blob_with_progress`], holding the blob from before it is in place.
    pub fn put_blob_with_progress(
        &mut self,
        src: &Path,
        progress: &dyn Fn(),
    ) -> io::Result<Digest> {
        self.store
            .put_blob_held(src, progress, Some(&mut self.blobs))
    }

    /// Hold `blobs` too, until the guard drops: a remote job's outputs, from before they are
    /// checked for and pulled until their entry is stored.
    pub fn hold(&mut self, blobs: &[Digest]) {
        let mut ix = self.store.index();
        for d in blobs {
            *ix.pending.entry(*d).or_default() += 1;
        }
        self.blobs.extend_from_slice(blobs);
    }
}

impl Drop for PendingGuard<'_> {
    fn drop(&mut self) {
        let mut ix = self.store.index();
        let now = SystemTime::now();
        for d in &self.blobs {
            if let Some(n) = ix.pending.get_mut(d) {
                *n -= 1;
                if *n == 0 {
                    ix.pending.remove(d);
                    ix.release(d, now);
                }
            }
        }
    }
}

/// How far under its cap an eviction pass takes a store: 5%, so writes go on a while before
/// the next pass.
const CAP_SLACK_PERCENT: u64 = 5;

/// A blob no entry uses is kept this long after its last use, while there is room for it: the
/// inputs and outputs of the jobs a machine compiles for its peers, which the next jobs name
/// again and would have to be sent again.
const UNUSED_FOR: Duration = Duration::from_secs(24 * 60 * 60);

/// An eviction pass trusts the blobs' unshared bytes as last measured this long, unless they
/// say the store owes something.
const MEASURE_EVERY: Duration = Duration::from_secs(30 * 60);

/// The fewest blobs a thread of [`Store::refresh_charges`] is started for.
const PART_LEAST: usize = 1000;

/// After an eviction pass the store rests this many times as long as it took, before it is
/// evicted again for the free-space floor ([`Store::resting`]).
const EVICT_REST: u32 = 20;

/// How long an eviction pass had a store's index locked since it last let others at it. Files are
/// deleted under that lock, so on a busy drive a pass that took it again at once would keep
/// every lookup and write of the machine waiting: it rests as long as it held it.
#[derive(Default)]
struct Turns(Duration);

impl Turns {
    /// Held this long before a rest: a shorter sleep takes longer than asked.
    const TURN: Duration = Duration::from_millis(1);

    fn held(&mut self, t: Duration) {
        self.0 += t;
    }

    fn rest(&mut self) {
        if self.0 >= Self::TURN {
            std::thread::sleep(std::mem::take(&mut self.0));
        }
    }

    /// [`Turns::rest`], then `f`, which locks the index.
    fn hold(&mut self, f: impl FnOnce()) {
        self.rest();
        let began = Instant::now();
        f();
        self.held(began.elapsed());
    }
}

/// What an eviction pass takes a store with cap `cap` down to: the cap less the slack.
fn below_cap(cap: u64) -> u64 {
    cap - cap / 100 * CAP_SLACK_PERCENT
}

/// What a store may hold: its cap, or less when its volume has less than `min_free` free, by
/// the shortfall (a store can only make room by shrinking).
pub fn eviction_limit(cap: u64, total: u64, free: Option<u64>, min_free: u64) -> u64 {
    let short = free.map_or(0, |f| min_free.saturating_sub(f));
    cap.min(total.saturating_sub(short))
}

/// Size in bytes of the volume holding `p`.
// The field widths differ between platforms.
#[allow(clippy::unnecessary_cast)]
pub fn volume_bytes(p: &Path) -> Option<u64> {
    crate::sys::fs::volume_space(p).map(|(total, _)| total)
}

/// Bytes available to unprivileged users on the volume holding `p`.
// The field widths differ between platforms.
#[allow(clippy::unnecessary_cast)]
pub fn free_bytes(p: &Path) -> Option<u64> {
    crate::sys::fs::volume_space(p).map(|(_, avail)| avail)
}

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Names [`Store::write_tmp`] and its kin try before giving up (each taken one is passed over).
const TMP_TRIES: usize = 8;

/// `<pid>-<nonce>-`: what this process's store temp names start with, the nonce 64 random bits
/// read once (from `/dev/urandom`, else a hash of the time and pid). [`Store::clean_tmp`] leaves
/// these alone: they may be writes in progress.
fn tmp_prefix() -> &'static str {
    static PREFIX: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    PREFIX.get_or_init(|| {
        let mut b = [0u8; 8];
        let read = fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut b));
        if read.is_err() {
            let mut h = blake3::Hasher::new();
            h.update(&std::process::id().to_le_bytes());
            let now = SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap_or_default();
            h.update(&now.as_nanos().to_le_bytes());
            b.copy_from_slice(&h.finalize().as_bytes()[..8]);
        }
        format!("{}-{:016x}-", std::process::id(), u64::from_le_bytes(b))
    })
}

fn shard(root: &Path, kind: &str, h: &str, suffix: &str) -> PathBuf {
    root.join(kind).join(&h[..2]).join(format!("{h}{suffix}"))
}

/// The digest a store file is named for.
fn file_key(p: &Path) -> Option<Digest> {
    parse_hex(p.file_name()?.to_str()?)
}

fn mtime(m: &fs::Metadata) -> SystemTime {
    m.modified().unwrap_or(SystemTime::UNIX_EPOCH)
}

/// Tells a file from another put in its place under the same name, however much alike and
/// whatever the clock says: its inode. 0 on Windows, where only its times tell.
fn stamp_of(m: &fs::Metadata) -> u64 {
    use crate::sys::fs::MetadataExt;
    m.ino()
}

fn encode_entry(e: &Entry) -> io::Result<Vec<u8>> {
    postcard::to_extend(e, vec![ENTRY_FORMAT]).map_err(io::Error::other)
}

/// An entry file's contents, or `None` for any other format or a corrupt file.
fn decode_entry(bytes: &[u8]) -> Option<Entry> {
    match bytes.split_first() {
        Some((&ENTRY_FORMAT, rest)) => postcard::from_bytes(rest).ok(),
        _ => None,
    }
}

/// What `read` returns, tried again while the system is short of file descriptors or memory
/// ([`crate::sys::passing`]) and generation `generation` lasts: skipping an entry then would
/// make its blobs look unused, and the next eviction pass delete them.
fn patiently<T>(
    shared: &Shared,
    generation: u64,
    mut read: impl FnMut() -> io::Result<T>,
) -> io::Result<T> {
    loop {
        match read() {
            Err(e) if crate::sys::passing(&e) && shared.index().generation == generation => {
                std::thread::sleep(Duration::from_millis(50));
            }
            r => return r,
        }
    }
}

/// Walk the store at `root` into the index, as generation `generation`, with what the index saved
/// there says of the files that are as they were. `saved_at` is set if it was good.
fn build(
    root: &Path,
    shared: &Shared,
    generation: u64,
    key: Option<&SealKey>,
    saved_at: &Mutex<Option<(Instant, bool)>>,
) {
    let began = Instant::now();
    let mut known = saved::load(root, key);
    if let Some(k) = &mut known {
        *lock(saved_at) = Some((Instant::now(), k.sealed));
        let mut ix = shared.index();
        for (path, c) in k.checkouts.drain(..) {
            ix.current.restore(path, c);
        }
    }
    let reads = walk(root, shared, generation, key, Walk::Build(known.as_ref()));
    if let Some(reads) = reads {
        let ix = shared.index();
        tracing::info!(
            "store {}: {} entries and {} blobs indexed in {} ms ({}, {reads} files read)",
            root.display(),
            ix.entries.len(),
            ix.blobs.len(),
            began.elapsed().as_millis(),
            match known {
                Some(_) => "from the saved index",
                None => "without a saved index",
            }
        );
    }
}

/// What a walk makes of the store.
#[derive(Clone, Copy)]
enum Walk<'a> {
    /// The index anew, taking what a saved one knows of a file from there.
    Build(Option<&'a saved::Known>),
    /// What another process wrote since the store was indexed. Every file listed is noted.
    CatchUp(&'a Mutex<Vec<Digest>>),
}

/// Walk the store at `root` into the index, as generation `generation`: its plain tree, then
/// its sealed one (entries opened with `key`; without one they are indexed locked, their blobs
/// unknown). What the index already has is newer than the walk (written since it started)
/// and stays, unread, as does the first of two files of one name; but catching up, an entry or
/// manifest is taken again if its file is another or was used later than the index knows. A
/// file removed since it was listed is left out. Stops early once the generation is over: then
/// `None`, else how many files' contents or measures were read.
fn walk(
    root: &Path,
    shared: &Shared,
    generation: u64,
    key: Option<&SealKey>,
    walk: Walk<'_>,
) -> Option<u64> {
    let (known, seen) = match walk {
        Walk::Build(known) => (known, None),
        Walk::CatchUp(seen) => (None, Some(seen)),
    };
    let reads = AtomicU64::new(0);
    for sealed in [false, true] {
        let base = if sealed {
            root.join(SEALED)
        } else {
            root.to_path_buf()
        };
        if sealed && !base.is_dir() {
            break;
        }
        // Plaintext bytes of a file of `len` bytes in this tree.
        let size = |len: u64| {
            if sealed {
                seal::plain_len(len).unwrap_or(len)
            } else {
                len
            }
        };
        let part = |kind: Kind| Part {
            shared,
            generation,
            dir: base.join(part_of(kind)),
            seen,
        };
        // As indexed when it was looked at (`None`: it was not).
        let entry_seen = |ix: &Index, d: &Digest| ix.entries.get(d).map(|it| (it.atime, it.stamp));
        part(Kind::Entry).index(
            &|ix, d| {
                let was = entry_seen(ix, d);
                (was.is_none() || seen.is_some()).then_some(was)
            },
            &|p, key_d, was| {
                let md = fs::metadata(p).ok()?;
                if was.is_some_and(|(at, stamp)| stamp == stamp_of(&md) && mtime(&md) <= at) {
                    return None;
                }
                if let Some(it) = known.and_then(|k| k.entry(&key_d, size(md.len()), &md)) {
                    return Some(Learned::known((was, it)));
                }
                reads.fetch_add(1, Ordering::Relaxed);
                let locked = sealed && key.is_none();
                let entry = if locked {
                    None
                } else {
                    let bytes = patiently(shared, generation, || shared.read_entry_file(p)).ok();
                    let bytes = match (sealed, key) {
                        (true, Some(k)) => {
                            bytes.and_then(|b| seal::open_bytes(k, Kind::Entry, &key_d, &b).ok())
                        }
                        _ => bytes,
                    };
                    bytes.and_then(|b| decode_entry(&b))
                };
                Some(Learned::new((
                    was,
                    IndexedEntry {
                        size: size(md.len()),
                        stamp: stamp_of(&md),
                        atime: mtime(&md),
                        protected: hit_since_put(&md),
                        blobs: entry
                            .as_ref()
                            .map(|e| e.outputs.iter().map(|o| o.digest).collect())
                            .unwrap_or_default(),
                        thing: entry.as_ref().and_then(thing_of),
                        prekey: entry.and_then(|e| e.prekey),
                        locked,
                    },
                )))
            },
            &|ix, d, (was, it)| {
                // Used or replaced here meanwhile: that is newer.
                if entry_seen(ix, &d) == was {
                    ix.insert_entry(d, it);
                }
            },
        )?;
        part(Kind::Manifest).index(
            &|ix, d| {
                let was = ix.manifests.get(d).map(|m| m.atime);
                (was.is_none() || seen.is_some()).then_some(())
            },
            &|p, _, ()| {
                let md = fs::metadata(p).ok()?;
                Some(Learned::known(IndexedManifest {
                    size: size(md.len()),
                    atime: mtime(&md),
                }))
            },
            &|ix, d, m| {
                if ix.manifests.get(&d).is_none_or(|had| had.atime < m.atime) {
                    ix.insert_manifest(d, m);
                }
            },
        )?;
        part(Kind::Blob).index(
            // Whether an entry uses it: the entries are indexed by now.
            &|ix, d| (!ix.blobs.contains_key(d)).then(|| ix.refs.contains_key(d)),
            &|p, d, used| {
                let was = known.and_then(|k| k.blob(&d));
                // A blob's size never changes, and when it was last used matters only while no
                // entry uses it.
                if used && let Some(b) = was {
                    let private = b.private.filter(|_| !sealed);
                    return Some(Learned::known((b.size, None, private)));
                }
                let md = fs::metadata(p).ok()?;
                let when = mtime(&md);
                if let Some(b) = was {
                    let when = b.released.map_or(when, |t| t.max(when));
                    let private = b.private.filter(|_| !sealed);
                    return Some(Learned::known((size(md.len()), Some(when), private)));
                }
                reads.fetch_add(1, Ordering::Relaxed);
                let private = (!sealed).then(|| private_bytes_of(p, &md)).flatten();
                Some(Learned::new((size(md.len()), Some(when), private)))
            },
            &|ix, d, (len, when, private)| {
                if ix.blobs.contains_key(&d) {
                    return;
                }
                ix.set_blob(d, len);
                if let Some(when) = when {
                    ix.release(&d, when);
                }
                if let Some(private) = private {
                    ix.charge(&d, private);
                }
            },
        )?;
    }
    let mut ix = shared.index();
    if ix.generation != generation {
        return None;
    }
    if seen.is_none() {
        ix.gone = None;
        ix.built = true;
        shared.built.notify_all();
    }
    Some(reads.into_inner())
}

/// How many files a walk takes the index lock for at once: while requests ask for it all the
/// time, each time costs the walk a wait.
const INDEX_BATCH: usize = 256;

/// What a walk learned of a file, and whether the saved index says the same already.
struct Learned<T> {
    what: T,
    known: bool,
}

impl<T> Learned<T> {
    fn new(what: T) -> Self {
        Learned { what, known: false }
    }

    fn known(what: T) -> Self {
        Learned { what, known: true }
    }
}

/// Reads the file at a path, of a digest, for what the index lacks of it.
type Reader<'a, L, T> = dyn Fn(&Path, Digest, L) -> Option<Learned<T>> + Sync + 'a;

/// `blobs/`, `entries/` or `manifests/` of a tree, being walked.
struct Part<'a> {
    shared: &'a Shared,
    generation: u64,
    dir: PathBuf,
    /// Where to note every file listed.
    seen: Option<&'a Mutex<Vec<Digest>>>,
}

impl Part<'_> {
    /// Index its files, its shard dirs on several threads. `look`, under the index lock, says
    /// what to `read` a file for (without the lock), or that it needs not be; `insert` takes what
    /// was read, unless the file was removed meanwhile. `None` once the generation is over.
    fn index<L, T>(
        &self,
        look: &(dyn Fn(&Index, &Digest) -> Option<L> + Sync),
        read: &Reader<'_, L, T>,
        insert: &(dyn Fn(&mut Index, Digest, T) + Sync),
    ) -> Option<()> {
        let list = |d: &Path| patiently(self.shared, self.generation, || self.shared.list_dir(d));
        let shards: Vec<(u8, PathBuf)> = (list(&self.dir).into_iter().flatten().flatten())
            .filter_map(|e| {
                let name = e.file_name();
                let name = name.to_str().filter(|n| shard_name(n))?;
                Some((u8::from_str_radix(name, 16).ok()?, e.path()))
            })
            .collect();
        in_parallel(&shards, &|(first, dir)| {
            // Only the names are read here: a look at each file is what takes long.
            let names: Vec<Digest> = (list(dir).into_iter().flatten().flatten())
                .filter_map(|e| parse_hex(e.file_name().to_str()?))
                .filter(|d| d[0] == *first)
                .collect();
            if let Some(seen) = self.seen {
                lock(seen).extend_from_slice(&names);
            }
            for batch in names.chunks(INDEX_BATCH) {
                let todo: Vec<(Digest, L)> = {
                    let ix = self.shared.index();
                    if ix.generation != self.generation {
                        return;
                    }
                    (batch.iter())
                        .filter_map(|d| Some((*d, look(&ix, d)?)))
                        .collect()
                };
                let read: Vec<(Digest, Learned<T>)> = (todo.into_iter())
                    .filter_map(|(d, l)| Some((d, read(&dir.join(hex(&d)), d, l)?)))
                    .collect();
                let mut ix = self.shared.index();
                if ix.generation != self.generation {
                    return;
                }
                for (d, r) in read {
                    // Files are removed, and others of their name put in place, only with the
                    // index told of it.
                    if ix.gone.as_ref().is_some_and(|g| g.contains(&d)) {
                        continue;
                    }
                    let changes = ix.changes;
                    insert(&mut ix, d, r.what);
                    if r.known {
                        ix.changes = changes;
                    }
                }
            }
        });
        (self.shared.index().generation == self.generation).then_some(())
    }
}

/// Run `f` on each of `items`, on up to six threads and half the cores: a store has a million
/// files.
fn in_parallel<T: Sync>(items: &[T], f: &(dyn Fn(&T) + Sync)) {
    let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
    let threads = (cores / 2).clamp(1, 6).min(items.len());
    let next = std::sync::atomic::AtomicUsize::new(0);
    let work = || {
        while let Some(item) = items.get(next.fetch_add(1, Ordering::Relaxed)) {
            f(item);
        }
    };
    std::thread::scope(|s| {
        for _ in 1..threads {
            // One that can't be started: the others do its part.
            let _ = std::thread::Builder::new().spawn_scoped(s, work);
        }
        work();
    });
}

/// Make sure of shard dir `dir`, also while the store is emptied ([`Store::set_aside`]): the dir
/// above it is another one from one moment to the next, so that one just found there may be gone
/// when it is looked at.
fn make_shard_dir(dir: &Path) -> io::Result<()> {
    let mut tries = 0;
    loop {
        match fs::create_dir_all(dir) {
            Err(e) if tries < 100 && e.kind() == io::ErrorKind::AlreadyExists => tries += 1,
            r => return r,
        }
    }
}

/// Create `dir` (and missing parents) private to the user, mode 0700, or make an existing one
/// private.
pub fn make_private_dir(dir: &Path) -> io::Result<()> {
    use crate::sys::fs::PermissionsExt;
    crate::sys::fs::create_private(dir)?;
    #[cfg(windows)]
    if crate::sys::fs::others_can_write(dir)?.is_some() {
        let _ = crate::sys::fs::make_private(dir);
    }
    let mode = fs::metadata(dir)?.permissions().mode();
    if mode & 0o077 != 0 {
        crate::sys::fs::set_mode(dir, mode & 0o700)?;
    }
    Ok(())
}

/// What entry `e` is a build of: the same for two builds of one unit from other sources or other
/// dependencies, and another for each package version, profile, feature set, target, toolchain and
/// set of flags, all of which are in the hash cargo names a unit's files with. `None` for a
/// compile whose outputs carry no such hash.
fn thing_of(e: &Entry) -> Option<u64> {
    let hashed = |p: &str| {
        (p.rsplit(['/', '\\']).take(4))
            .flat_map(|part| part.split(['-', '.']))
            .any(|w| w.len() == 16 && w.bytes().all(|b| b.is_ascii_hexdigit()))
    };
    // How many object files a crate is split into, and their names, change with its source.
    let mut paths: Vec<&str> = (e.outputs.iter())
        .map(|o| o.path.as_str())
        .filter(|p| !p.ends_with(".o") && !p.ends_with(".dwo"))
        .collect();
    if !paths.iter().any(|p| hashed(p)) {
        return None;
    }
    paths.sort_unstable();
    let h = blake3::hash(paths.join("\n").as_bytes());
    Some(u64::from_le_bytes(h.as_bytes()[..8].try_into().ok()?))
}

/// What one eviction step removes.
#[derive(Clone, Copy)]
enum Victim {
    Entry(Digest),
    /// A manifest, with every entry it leads to.
    Manifest(Digest),
    /// A blob no entry uses.
    Unused(Digest),
}

/// The dirs of a store root.
pub const STORE_PARTS: [&str; 4] = ["blobs", "entries", "manifests", "tmp"];

/// `<root>/<STORE_MARKER>`: mmrc made `root` a store ([`crate::fsutil::write_dir_marker`]).
/// `mmrc uninstall --purge` empties only marked roots: a configured
/// root may hold the user's own `tmp/` or `entries/`.
pub const STORE_MARKER: &str = ".mmrc-store";

/// Mark `root` a store, unless it is already: a root [`Store::open`] created, and the default
/// store at its place in the state dir (new or not).
pub fn mark_store(root: &Path) -> io::Result<()> {
    if crate::fsutil::dir_marker_matches(root, STORE_MARKER) {
        return Ok(());
    }
    crate::fsutil::write_dir_marker(
        root,
        STORE_MARKER,
        "a mmrc store: mmrc uninstall --purge may empty it",
    )
}

/// Whether `root`'s [`STORE_MARKER`] names this very dir by its inode but another device: the
/// volume was mounted again (its device number changes). A copied marker
/// sits in a dir with another inode.
fn remounted_marker(root: &Path) -> bool {
    let (Ok(m), Ok((dev, ino)), Ok(text)) = (
        fs::symlink_metadata(root),
        crate::fsutil::dir_identity(root),
        fs::read_to_string(root.join(STORE_MARKER)),
    ) else {
        return false;
    };
    let field = |k: &str| {
        text.lines()
            .find_map(|l| l.strip_prefix(k))
            .and_then(|v| v.trim().parse::<u64>().ok())
    };
    m.is_dir() && field("ino=") == Some(ino) && field("dev=").is_some_and(|d| d != dev)
}

/// `<root>/boot`: the boot of the system the store was last opened in, and its [`Unsure`]
/// blobs' times.
pub(crate) const BOOT_FILE: &str = "boot";

/// Blobs written this long before a store's last write, in an earlier boot, are [`Unsure`].
const UNSURE_FOR: Duration = Duration::from_secs(300);

/// Boots whose last blobs a store keeps [`Unsure`]; the oldest go first.
const UNSURE_KEPT: usize = 64;

/// Nothing the store writes is flushed: a power cut can leave a blob of the right size without
/// its bytes. So the blobs last written or changed shortly before the store was first opened in
/// another boot are hashed before they are first restored, in that boot and in later ones (a
/// blob nobody asked for is still as it was).
#[derive(Debug)]
struct Unsure {
    /// The times of those blobs: from [`UNSURE_FOR`] before a boot's last write to the next
    /// boot's open, the latest first.
    windows: Vec<(SystemTime, SystemTime)>,
    /// Those hashed since.
    good: Mutex<HashSet<Digest>>,
}

impl Unsure {
    /// The blobs of the store at `root`, opened now, to hash first: read from [`BOOT_FILE`],
    /// which is written for the next open in this `boot`. Without one that can be read, a store
    /// that holds blobs may be from an earlier boot. `None` for a new store, and for one last
    /// opened in this boot with none left unsure.
    fn at_open(root: &Path, boot: Option<&str>) -> Option<Unsure> {
        let boot = boot?;
        let secs = |t: SystemTime| {
            t.duration_since(SystemTime::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs())
        };
        let at = |s: &str| {
            SystemTime::UNIX_EPOCH.checked_add(Duration::from_secs(s.parse::<u64>().ok()?))
        };
        let file = root.join(BOOT_FILE);
        // One a power cut left empty tells of an earlier boot too.
        let text = (fs::read(&file).ok()).map(|b| String::from_utf8_lossy(&b).into_owned());
        let mut words = text.as_deref().unwrap_or_default().split_whitespace();
        let last = words.next();
        let times: Vec<_> = words.map(at).collect();
        let mut windows: Vec<_> = (times.as_chunks::<2>().0.iter())
            .filter_map(|&[a, b]| a.zip(b))
            .collect();
        if last != Some(boot) {
            let holds_blobs =
                || fs::read_dir(root.join("blobs")).is_ok_and(|mut shards| shards.next().is_some());
            // Every write goes through `tmp`, whose time is so that of the last one.
            let wrote = (text.is_some() || holds_blobs())
                .then(|| fs::metadata(root.join("tmp")).ok())
                .flatten();
            if let Some(wrote) = wrote.map(|m| mtime(&m))
                && let Some(since) = wrote.checked_sub(UNSURE_FOR)
            {
                // The clock may be behind the one those blobs were written by.
                windows.insert(0, (since, wrote.max(SystemTime::now())));
            }
            windows.truncate(UNSURE_KEPT);
            let mut line = boot.to_string();
            for (a, b) in &windows {
                line.push_str(&format!(" {} {}", secs(*a), secs(*b) + 1));
            }
            if let Err(e) = fs::write(&file, line) {
                tracing::debug!("writing {}: {e}", file.display());
            }
        }
        (!windows.is_empty()).then(|| Unsure {
            windows,
            good: Mutex::default(),
        })
    }

    /// Whether a blob written or changed at `t` is one of them.
    fn covers(&self, t: SystemTime) -> bool {
        (self.windows.iter()).any(|(since, until)| (*since..=*until).contains(&t))
    }
}

/// The drive of the store at `root` was unplugged and is back: that tears blobs as a power cut
/// does, so the store's next open takes it for one last opened in an earlier boot ([`Unsure`]).
pub(crate) fn drive_was_away(root: &Path) {
    let file = root.join(BOOT_FILE);
    let Ok(text) = fs::read_to_string(&file) else {
        return;
    };
    let windows = text.split_once(' ').map_or("", |(_, w)| w);
    if let Err(e) = fs::write(&file, format!("away {windows}")) {
        tracing::debug!("writing {}: {e}", file.display());
    }
}

/// Names a store root holds besides its [`STORE_PARTS`]: its marker, the boot it was opened in,
/// the default store's list of other roots, the scrubber's cursor, its saved index, and Finder's
/// `.DS_Store`.
const STORE_FILES: [&str; 6] = [
    STORE_MARKER,
    BOOT_FILE,
    crate::daemon::stores::OTHER_ROOTS,
    SCRUB_CURSOR,
    INDEX_FILE,
    ".DS_Store",
];

/// A 2-hex shard dir of `blobs/`, `entries/` or `manifests/`.
fn shard_name(n: &str) -> bool {
    n.len() == 2 && n.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// A name [`Store::tmp_path`] gives (`<pid>-<n>`, or `<pid>-<nonce>-<n>`), a partial blob's
/// ([`Store::partial_path`]), or that of a blob set aside ([`Store::replace_blob`]).
fn tmp_name(n: &str) -> bool {
    let n = (n.strip_prefix(PARTIAL_PLAIN))
        .or_else(|| n.strip_prefix(PARTIAL_SEALED))
        .or_else(|| n.strip_prefix(ASIDE))
        .unwrap_or(n);
    !n.is_empty()
        && n.bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f' | b'-'))
}

/// First part of the name, in `<root>/tmp`, of a blob file moved out of its new one's way.
const ASIDE: &str = "old-";
/// First part of the name of a plain partial blob in `<root>/tmp`.
const PARTIAL_PLAIN: &str = "partial-";
/// First part of the name of a sealed partial blob in `<root>/tmp`.
const PARTIAL_SEALED: &str = "sealed-";
/// A partial blob is kept, and resumed, in whole steps of this many plaintext bytes.
pub const PARTIAL_STEP: u64 = 4 << 20;
/// Most bytes of partial blobs a store keeps (and at most a twentieth of its cap).
pub const PARTIAL_MAX: u64 = 2 << 30;

/// Whether mmrc may treat `root` as a store: open it (making it private, creating its parts,
/// sweeping its `tmp/`) or `mmrc clean` it. `Err` says why not. Yes if it is not there, is
/// empty, carries this dir's [`STORE_MARKER`] (or one from before a remount), or holds nothing
/// but a store's own files: its parts as real dirs, shard dirs in them, temp names in `tmp/`
/// (a store from before markers). Anything else holds the user's files: a `[[store]]` root set
/// to a shared volume or a project (uninstall's rule). Reads `root` and its parts' names,
/// nothing deeper.
pub fn check_store_root(root: &Path) -> Result<(), String> {
    let rd = match fs::read_dir(root) {
        Ok(rd) => rd,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.to_string()),
    };
    if crate::fsutil::dir_marker_matches(root, STORE_MARKER) || remounted_marker(root) {
        return Ok(());
    }
    let foreign = |what: String| {
        Err(format!(
            "{what}: not a mmrc store (no {STORE_MARKER} marker, and it holds other \
             files); give the store a dir of its own, such as <volume>/.mmrc-store"
        ))
    };
    for e in rd {
        let e = e.map_err(|e| e.to_string())?;
        let name = e.file_name();
        let name = name.to_string_lossy();
        // `.probe-<pid>`: a writability probe ([`writable_dir`]) a crash left.
        if STORE_FILES.contains(&&*name) || name.starts_with(".probe-") {
            continue;
        }
        if !STORE_PARTS.contains(&&*name) && name != SEALED {
            return foreign(format!("it holds {name}"));
        }
        // Not following links: a part that is a symlink leads to someone else's files.
        if !e.file_type().is_ok_and(|t| t.is_dir()) {
            return foreign(format!("its {name} is not a dir"));
        }
        let fits: fn(&str) -> bool = match &*name {
            "tmp" => tmp_name,
            SEALED => |n| TREE_PARTS.contains(&n),
            _ => shard_name,
        };
        for c in fs::read_dir(e.path()).map_err(|e| e.to_string())? {
            let c = c.map_err(|e| e.to_string())?;
            let (cn, cp) = (c.file_name(), c.path());
            let cn = cn.to_string_lossy();
            if !fits(&cn) && cn != ".DS_Store" {
                return foreign(format!("it holds {name}/{cn}"));
            }
            if name != SEALED || cn == ".DS_Store" {
                continue;
            }
            if !c.file_type().is_ok_and(|t| t.is_dir()) {
                return foreign(format!("its {name}/{cn} is not a dir"));
            }
            for g in fs::read_dir(&cp).map_err(|e| e.to_string())? {
                let g = g.map_err(|e| e.to_string())?.file_name();
                let g = g.to_string_lossy();
                if !shard_name(&g) && g != ".DS_Store" {
                    return foreign(format!("it holds {name}/{cn}/{g}"));
                }
            }
        }
    }
    Ok(())
}

/// [`Store::open`] refused a root: [`check_store_root`] says it holds the user's files.
#[derive(Debug)]
pub struct NotAStore(pub String);

impl std::fmt::Display for NotAStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for NotAStore {}

/// Whether `e` is [`Store::open`]'s refusal of a root that is not a store.
pub fn is_not_a_store(e: &io::Error) -> bool {
    e.get_ref().is_some_and(|i| i.is::<NotAStore>())
}

/// Call `f` with every entry of the store at `root`, reading each entry file once, without
/// opening the store (nothing is created, cleaned or indexed: doctor's read). An entry that
/// doesn't parse or is gone meanwhile is skipped, as are sealed ones (no key here). A store without an
/// `entries` dir has none; one whose `entries` dir can't be read is an error.
pub fn read_entries(root: &Path, f: &mut dyn FnMut(&Digest, &Entry)) -> io::Result<()> {
    let dir = root.join("entries");
    match fs::read_dir(&dir) {
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    }
    for p in list_files(&dir) {
        let Some(key) = file_key(&p) else {
            continue;
        };
        if let Some(e) = fs::read(&p).ok().and_then(|b| decode_entry(&b)) {
            f(&key, &e);
        }
    }
    Ok(())
}

impl Store {
    /// Open (creating, private to the user, and marked [`STORE_MARKER`]) the store at `root`,
    /// and start walking it into its index in the background. A root that is there must be one
    /// [`check_store_root`] accepts (an empty dir made before it was configured, a store from
    /// before markers; a marker from before a remount), and is marked; any other is refused
    /// with [`NotAStore`] and left as it was.
    pub fn open(root: &Path, cap_bytes: u64) -> io::Result<Store> {
        Self::open_sealed(root, cap_bytes, false, Sealing::off())
    }

    /// [`Store::open`] for mmrc's own default store in its state dir: never refused.
    pub fn open_trusted(root: &Path, cap_bytes: u64) -> io::Result<Store> {
        Self::open_sealed(root, cap_bytes, true, Sealing::off())
    }

    /// [`Store::open`] (or, `trusted`, [`Store::open_trusted`]), encrypted at rest as
    /// `sealing` says.
    pub fn open_sealed(
        root: &Path,
        cap_bytes: u64,
        trusted: bool,
        sealing: Arc<Sealing>,
    ) -> io::Result<Store> {
        if !trusted && let Err(why) = check_store_root(root) {
            return Err(io::Error::other(NotAStore(format!(
                "{}: {why}",
                root.display()
            ))));
        }
        make_private_dir(root)?;
        for d in STORE_PARTS {
            fs::create_dir_all(root.join(d))?;
        }
        if let Err(e) = mark_store(root) {
            tracing::warn!("marking store {}: {e}", root.display());
        }
        let unsure = Unsure::at_open(root, crate::sys::boot_id().as_deref());
        let store = Store {
            unsure,
            root: root.to_path_buf(),
            cap_bytes: AtomicU64::new(cap_bytes),
            cap_waits: AtomicBool::new(false),
            manifest_lock: Mutex::new(()),
            blob_locks: [const { Mutex::new(()) }; 256],
            shared: Arc::new(Shared {
                index: Mutex::new(Index {
                    gone: Some(HashSet::new()),
                    ..Index::default()
                }),
                built: Condvar::new(),
                #[cfg(feature = "test-hooks")]
                entry_reads: AtomicU64::new(0),
                #[cfg(test)]
                short: AtomicU64::new(0),
            }),
            evicting: Mutex::new(false),
            pass_times: Mutex::new((None, None)),
            measured: Mutex::new(None),
            #[cfg(any(test, feature = "test-hooks"))]
            measures: AtomicU64::new(0),
            eviction_done: Condvar::new(),
            index_saved: Arc::default(),
            checks: Mutex::default(),
            catching_up: Mutex::new(()),
            floor_cut: AtomicU64::new(0),
            emergency: AtomicBool::new(false),
            tally: Mutex::new(None),
            plain_copied: AtomicU64::new(0),
            sealed_seen: AtomicBool::new(root.join(SEALED).is_dir()),
            sealing,
            convert: Mutex::new(Convert::default()),
            converted_for: AtomicU64::new(NOT_CONVERTED),
            stray: AtomicBool::new(false),
            opened: Instant::now(),
            #[cfg(any(test, feature = "test-hooks"))]
            moved: (AtomicU64::new(0), AtomicU64::new(0)),
        };
        // A crashed daemon's half-written files.
        if let Err(e) = store.clean_tmp(TMP_MAX_AGE) {
            tracing::warn!("cleaning {}: {e}", root.join("tmp").display());
        }
        let (r, shared) = (store.root.clone(), store.shared.clone());
        let key = store.read_key();
        let saved = store.index_saved.clone();
        let spawned = std::thread::Builder::new()
            .name("mmrc-index".into())
            .spawn(move || {
                build(&r, &shared, 0, key.as_deref(), &saved);
                clear::remove_left_aside(&r);
            });
        if spawned.is_err() {
            store.build(0);
        }
        Ok(store)
    }

    /// The store's dirs are there: its drive is not unplugged, and nobody emptied its root (see
    /// [`crate::sys::fs::dir_not_gone`]).
    pub(crate) fn present(&self) -> bool {
        crate::sys::fs::dir_not_gone(&self.root.join("tmp"))
    }

    /// The encryption switch and key this store follows.
    pub fn sealing(&self) -> &Arc<Sealing> {
        &self.sealing
    }

    /// The store may hold sealed files (its sealed tree is there).
    pub fn holds_sealed(&self) -> bool {
        self.sealed_seen()
    }

    /// The sealed tree may hold files.
    fn sealed_seen(&self) -> bool {
        self.sealed_seen.load(Ordering::Relaxed)
    }

    /// The key to open sealed files with, if the sealed tree may hold any.
    fn read_key(&self) -> Option<Arc<SealKey>> {
        self.sealed_seen().then(|| self.sealing.key()).flatten()
    }

    /// The trees reads look in, in order (`true`: the sealed one): the sealed one first while
    /// the switch is on; plain only while the sealed tree holds nothing.
    fn trees(&self) -> &'static [bool] {
        if self.sealing.on() {
            SEALED_FIRST
        } else if self.sealed_seen() {
            PLAIN_FIRST
        } else {
            PLAIN_ONLY
        }
    }

    /// The key a write seals with: `None` to write plain (the switch off). With the switch on
    /// and no key, [`KeyUnavailable`]: nothing is stored.
    fn write_key(&self) -> io::Result<Option<Arc<SealKey>>> {
        if !self.sealing.on() {
            return Ok(None);
        }
        let key = (self.sealing.key()).ok_or_else(|| key_unavailable(io::ErrorKind::Other))?;
        self.sealed_seen.store(true, Ordering::Relaxed);
        Ok(Some(key))
    }

    /// Whether files may be left in the tree the switch is not for: no round of
    /// [`Store::convert_tick`] has found nothing to move since the switch or the key changed.
    pub fn converting(&self) -> bool {
        self.converted_for.load(Ordering::Relaxed) != self.sealing.epoch()
    }

    /// A file was just put in place in the sealed tree (`sealed`) or the plain one, under the
    /// index lock. Its write may have begun before the switch changed (a long copy, a peer's
    /// transfer): in the wrong tree, it is [`Store::convert_tick`]'s to move.
    fn placed(&self, sealed: bool) {
        if sealed {
            self.sealed_seen.store(true, Ordering::Relaxed);
        }
        if sealed != self.sealing.on() {
            self.stray.store(true, Ordering::Relaxed);
        }
    }

    /// Move up to about `budget` bytes (of plaintext) of files into the tree the switch says:
    /// sealing plain files while it is on, opening sealed ones while it is off, a shard dir at
    /// a time (blobs, then entries, then manifests). Each file moves atomically: the new one
    /// is linked into place and the old one removed under the index lock, keeping its mtime
    /// (its last use); reads find one or the other meanwhile. A file that doesn't hash to its
    /// name, or doesn't open, is corrupt and removed. Nothing moves without the key. Once a
    /// round over every shard finds nothing to move, nothing is done until the switch or the
    /// key changes, or a write begun before that puts its file in the other tree
    /// ([`Store::placed`]); switched off, the emptied sealed tree is removed then. Returns the
    /// bytes moved.
    pub fn convert_tick(&self, budget: u64) -> io::Result<u64> {
        let epoch = self.sealing.epoch();
        let stray = self.stray.swap(false, Ordering::Relaxed);
        if stray {
            self.converted_for.store(NOT_CONVERTED, Ordering::Relaxed);
        } else if self.converted_for.load(Ordering::Relaxed) == epoch {
            return Ok(0);
        }
        let to_sealed = self.sealing.on();
        let done = || self.converted_for.store(epoch, Ordering::Relaxed);
        let Some(key) = self.sealing.key() else {
            done();
            return Ok(0);
        };
        if !to_sealed && !self.root.join(SEALED).is_dir() {
            done();
            return Ok(0);
        }
        if to_sealed {
            self.sealed_seen.store(true, Ordering::Relaxed);
        }
        let mut c = lock(&self.convert);
        if (c.rest_until).is_some_and(|(t, at)| at == epoch && Instant::now() < t) {
            return Ok(0);
        }
        c.rest_until = None;
        // The shards this round went over already are to be looked at again: one more round.
        if (stray || c.epoch != epoch) && c.next != 0 {
            c.found = true;
            c.moved = true;
        }
        c.epoch = epoch;
        let dirs = CONVERT_KINDS.len() * 256;
        let mut moved = 0u64;
        let mut seen = 0;
        while moved < budget && seen < dirs {
            seen += 1;
            let kind = CONVERT_KINDS[c.next / 256 % CONVERT_KINDS.len()];
            let base = if to_sealed {
                self.root.clone()
            } else {
                self.root.join(SEALED)
            };
            let dir = base
                .join(part_of(kind))
                .join(format!("{:02x}", c.next % 256));
            for p in list_files(&dir) {
                let Some(d) = file_key(&p) else {
                    continue;
                };
                c.found = true;
                match self.move_file(kind, &d, to_sealed, &key) {
                    Ok(n) => {
                        moved += n;
                        c.moved = true;
                    }
                    Err(e) => crate::log::limited("store_convert", |n| {
                        tracing::warn!("moving {}: {e}{}", p.display(), crate::log::more(n))
                    }),
                }
                if moved >= budget {
                    return Ok(moved);
                }
            }
            c.next = (c.next + 1) % dirs;
            if c.next == 0 {
                if !c.found {
                    done();
                    if !to_sealed {
                        self.prune_sealed_tree();
                    }
                    return Ok(moved);
                }
                c.found = false;
                if !std::mem::take(&mut c.moved) {
                    c.rest_until = Some((Instant::now() + CONVERT_REST, epoch));
                    return Ok(moved);
                }
            }
        }
        Ok(moved)
    }

    /// Remove the sealed tree's empty dirs, and the tree if it is left empty (then reads stop
    /// looking in it). Only while the switch is off.
    fn prune_sealed_tree(&self) {
        let tree = self.root.join(SEALED);
        for part in TREE_PARTS {
            let dir = tree.join(part);
            for e in fs::read_dir(&dir).into_iter().flatten().flatten() {
                let _ = fs::remove_dir(e.path());
            }
            let _ = fs::remove_dir(&dir);
        }
        if !self.sealing.on() && fs::remove_dir(&tree).is_ok() {
            self.sealed_seen.store(false, Ordering::Relaxed);
        }
    }

    /// Move the file of `kind` named `d` into the sealed tree (`to_sealed`) or the plain one,
    /// with `key` (see [`Store::convert_tick`]). Returns its plaintext bytes (0 if it was gone
    /// or corrupt).
    fn move_file(&self, kind: Kind, d: &Digest, to_sealed: bool, key: &SealKey) -> io::Result<u64> {
        let from = file_path(&self.root, !to_sealed, kind, d);
        let to = file_path(&self.root, to_sealed, kind, d);
        let mut f = match fs::File::open(&from) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(0),
            Err(e) => return Err(e),
        };
        let md = f.metadata()?;
        let seen = seen_file(&f);
        let keep_mtime = |tmp: &Path| {
            fs::File::options()
                .write(true)
                .open(tmp)
                .and_then(|t| t.set_modified(mtime(&md)))
        };
        if kind == Kind::Blob {
            let made = if to_sealed {
                self.seal_to_tmp(key, f, &|| {})
            } else {
                seal::Opener::new(key, kind, d, f).and_then(|o| self.plain_to_tmp(o))
            };
            let (tmp, got, len) = match made {
                Ok(m) => m,
                Err(e) if e.kind() == io::ErrorKind::InvalidData => {
                    if self.drop_corrupt(d, &from, seen) {
                        tracing::error!(
                            "blob {} is corrupt ({e}): removed with its entries",
                            hex(d)
                        );
                    }
                    return Ok(0);
                }
                Err(e) => return Err(e),
            };
            let res = if got != *d {
                if self.drop_corrupt(d, &from, seen) {
                    tracing::error!("blob {} is corrupt: removed with its entries", hex(d));
                }
                Ok(0)
            } else {
                keep_mtime(&tmp)
                    .and_then(|()| self.install_blob(&tmp, d, len, to_sealed).map(|_| len))
            };
            let _ = crate::sys::fs::remove_file(&tmp);
            return res;
        }
        let _g = (kind == Kind::Manifest)
            .then(|| self.manifest_lock.lock().unwrap_or_else(|p| p.into_inner()));
        let mut raw = Vec::new();
        f.read_to_end(&mut raw)?;
        let (out, len) = if to_sealed {
            (seal::seal_bytes(key, kind, d, &raw)?, raw.len())
        } else {
            match seal::open_bytes(key, kind, d, &raw) {
                Ok(plain) => {
                    let n = plain.len();
                    (plain, n)
                }
                Err(e) if e.kind() == io::ErrorKind::InvalidData => {
                    let mut ix = self.index();
                    let _ = crate::sys::fs::remove_file(&from);
                    if !to.exists() {
                        match kind {
                            Kind::Entry => drop(ix.remove_entry(d)),
                            _ => drop(ix.remove_manifest(d)),
                        }
                    }
                    return Ok(0);
                }
                Err(e) => return Err(e),
            }
        };
        let tmp = self.write_tmp(&out)?;
        let res = (|| {
            keep_mtime(&tmp)?;
            if let Some(p) = to.parent() {
                make_shard_dir(p)?;
            }
            #[cfg(test)]
            if let Some(f) = BEFORE_MOVE.with(|h| h.take()) {
                f();
            }
            let _ix = self.index();
            // Evicted or dropped since it was read: it does not come back.
            if !from.exists() {
                return Ok(0);
            }
            // One written since (in the switch's tree) is newer: it stays.
            match hard_link(&tmp, &to) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists || to.exists() => {}
                // A filesystem without hard links.
                Err(_) => crate::sys::fs::rename(&tmp, &to)?,
            }
            let _ = crate::sys::fs::remove_file(&from);
            Ok(len as u64)
        })();
        let _ = crate::sys::fs::remove_file(&tmp);
        res
    }

    /// The plaintext `from` reads as a blob, into a new file in `<root>/tmp`, hashed as it
    /// goes. Returns the file, the digest and the length.
    fn plain_to_tmp(&self, from: impl Read) -> io::Result<(PathBuf, Digest, u64)> {
        let (tmp, to) = self.new_tmp_file()?;
        match copy_hashed(from, to, &|| {}) {
            Ok((d, len)) => Ok((tmp, d, len)),
            Err(e) => {
                let _ = crate::sys::fs::remove_file(&tmp);
                Err(e)
            }
        }
    }

    /// Entries indexed without a key to read them ([`IndexedEntry::locked`]).
    pub fn locked_entries(&self) -> usize {
        self.index().locked
    }

    /// Entries are indexed locked though there is a key now (it came after their walk began):
    /// a [`Store::recount`] reads them.
    pub fn can_unlock(&self) -> bool {
        self.locked_entries() > 0 && self.read_key().is_some()
    }

    /// Whether eviction keeps the locked entries, whose key is there now ([`Store::can_unlock`])
    /// or may come back. With the switch on nothing is stored without the key, so nothing needs
    /// their room but a volume in emergency. With it off, new files do, once the key had its
    /// time to come ([`LOCKED_KEPT`]).
    fn keeps_locked(&self) -> bool {
        self.read_key().is_some()
            || !self.emergency() && (self.sealing.on() || self.opened.elapsed() < LOCKED_KEPT)
    }

    /// Delete the entries indexed locked. Returns bytes freed.
    fn drop_locked(&self) -> u64 {
        let keys: Vec<Digest> = (self.index().entries.iter())
            .filter(|(_, it)| it.locked)
            .map(|(k, _)| *k)
            .collect();
        let mut freed = 0;
        for k in keys {
            let mut ix = self.index();
            if ix.entries.get(&k).is_some_and(|it| it.locked) {
                freed += self.drop_entry(&mut ix, &k);
            }
        }
        freed
    }

    /// The plaintext of the file of `kind` named `d`, from the first tree that has it
    /// ([`Store::trees`]), and its path. `NotFound` if none has it; for a sealed file without a
    /// key, [`KeyUnavailable`] (`NotFound` too: a miss); `InvalidData` for one that doesn't
    /// open (damaged, or another key's).
    fn read_meta(&self, kind: Kind, d: &Digest) -> io::Result<Meta> {
        for &sealed in self.trees() {
            let path = file_path(&self.root, sealed, kind, d);
            let raw = if kind == Kind::Entry {
                self.shared.read_entry_file(&path)
            } else {
                fs::read(&path)
            };
            let raw = match raw {
                Ok(b) => b,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            };
            let bytes = if sealed {
                let key =
                    (self.sealing.key()).ok_or_else(|| key_unavailable(io::ErrorKind::NotFound))?;
                seal::open_bytes(&key, kind, d, &raw)?
            } else {
                raw
            };
            return Ok(Meta { bytes, path });
        }
        Err(io::ErrorKind::NotFound.into())
    }

    /// Whether a file of `kind` named `d` is in either tree.
    fn meta_exists(&self, kind: Kind, d: &Digest) -> bool {
        (self.trees().iter()).any(|&sealed| file_path(&self.root, sealed, kind, d).exists())
    }

    /// Refresh the mtime of the file of `kind` named `d`, in the first tree that has it.
    fn touch_meta(&self, kind: Kind, d: &Digest) {
        for &sealed in self.trees() {
            let p = file_path(&self.root, sealed, kind, d);
            if crate::sys::fs::touch(&p).is_ok() {
                return;
            }
        }
    }

    /// Write `plain`, the contents of the file of `kind` named `d`, into the tree the switch
    /// says (sealed there), removing its copy in the other tree; `update` runs with the rename,
    /// under the index lock, and is told the new file's [`stamp_of`].
    fn write_meta(
        &self,
        kind: Kind,
        d: &Digest,
        plain: &[u8],
        update: impl FnOnce(&mut Index, u64),
    ) -> io::Result<()> {
        let key = self.write_key()?;
        let sealed;
        let bytes = match &key {
            Some(k) => {
                sealed = seal::seal_bytes(k, kind, d, plain)?;
                &sealed[..]
            }
            None => plain,
        };
        let dst = file_path(&self.root, key.is_some(), kind, d);
        let other = (self.sealed_seen()).then(|| file_path(&self.root, key.is_none(), kind, d));
        self.write_atomic(&dst, bytes, |ix, stamp| {
            self.placed(key.is_some());
            if let Some(o) = other {
                let _ = crate::sys::fs::remove_file(o);
            }
            update(ix, stamp)
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn cap_bytes(&self) -> u64 {
        self.cap_bytes.load(Ordering::Relaxed)
    }

    /// Change the cap (the config changed); the next check and eviction pass use it.
    pub fn set_cap_bytes(&self, cap: u64) {
        self.cap_bytes.store(cap, Ordering::Relaxed);
    }

    fn index(&self) -> MutexGuard<'_, Index> {
        self.shared.index()
    }

    /// The index, once the walk has finished.
    fn indexed_index(&self) -> MutexGuard<'_, Index> {
        let mut ix = self.index();
        while !ix.built {
            ix = self
                .shared
                .built
                .wait(ix)
                .unwrap_or_else(|p| p.into_inner());
        }
        ix
    }

    /// Wait until the walk of the store has finished ([`Store::indexed`]).
    pub fn wait_indexed(&self) {
        drop(self.indexed_index());
    }

    /// True once the walk of the store (at open, or by [`Store::recount`]) has finished.
    pub fn indexed(&self) -> bool {
        self.index().built
    }

    /// Forget the index, for a walk of the generation returned.
    fn start_over(&self) -> u64 {
        let mut ix = self.index();
        ix.generation += 1;
        ix.clear();
        ix.generation
    }

    /// Rebuild the index by reading every file of the store again (after files changed behind its
    /// back, as `mmrc clean` does), whatever the saved index says. Returns once the walk is done.
    pub fn recount(&self) {
        let generation = self.start_over();
        let key = self.read_key();
        walk(
            &self.root,
            &self.shared,
            generation,
            key.as_deref(),
            Walk::Build(None),
        );
    }

    /// Rebuild the index now that there is a key for the entries indexed locked
    /// ([`Store::can_unlock`]), from the saved one if that is good. Returns once that is done.
    pub fn unlock(&self) {
        self.build(self.start_over());
    }

    fn build(&self, generation: u64) {
        let key = self.read_key();
        build(
            &self.root,
            &self.shared,
            generation,
            key.as_deref(),
            &self.index_saved,
        );
    }

    /// Take into the index what another process did to the store since it was walked (a daemon
    /// handing over, as it drains): files it wrote or replaced, uses of its own, and files it
    /// removed. One more walk, which reads only files that are new or changed. Returns once it is
    /// done.
    pub fn catch_up(&self) {
        let _one = lock(&self.catching_up);
        let generation = {
            let mut ix = self.indexed_index();
            ix.gone = Some(HashSet::new());
            ix.generation
        };
        let seen = Mutex::default();
        let key = self.read_key();
        let done = walk(
            &self.root,
            &self.shared,
            generation,
            key.as_deref(),
            Walk::CatchUp(&seen),
        );
        if done.is_none() {
            return;
        }
        let mut seen = seen.into_inner().unwrap_or_else(|p| p.into_inner());
        seen.sort_unstable();
        self.forget_missing(&seen);
        let mut ix = self.index();
        if ix.generation == generation {
            ix.gone = None;
        }
    }

    /// Forget the files that are not among those just listed, `seen` (sorted), nor there now:
    /// what they held is counted no longer.
    fn forget_missing(&self, seen: &[Digest]) {
        let mut missing: Vec<(Kind, Digest)> = {
            let ix = self.index();
            (ix.entries.keys().map(|d| (Kind::Entry, *d)))
                .chain(ix.manifests.keys().map(|d| (Kind::Manifest, *d)))
                .chain(ix.blobs.keys().map(|d| (Kind::Blob, *d)))
                .collect()
        };
        missing.retain(|(_, d)| seen.binary_search(d).is_err());
        let no_file = |p: PathBuf| {
            fs::symlink_metadata(p).is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
        };
        for part in missing.chunks(INDEX_BATCH) {
            let mut ix = self.index();
            // Its drive was unplugged: the files are gone with it, and may be back.
            if !self.present() {
                return;
            }
            for (kind, d) in part {
                if ![false, true]
                    .map(|t| file_path(&self.root, t, *kind, d))
                    .map(no_file)
                    .iter()
                    .all(|gone| *gone)
                {
                    continue;
                }
                match kind {
                    Kind::Entry => drop(ix.remove_entry(d)),
                    Kind::Manifest => drop(ix.remove_manifest(d)),
                    Kind::Blob => ix.remove_blob(d),
                }
            }
        }
    }

    /// Read one entry's file again, the next of a round over all of them that begins once a day:
    /// were the index wrong about the blobs it uses, those would be deleted under it, or never.
    /// Asked every second, a round of a large store takes the day. Each round but the first after
    /// the open begins with [`Store::catch_up`]: a file nobody told this process of would never
    /// be deleted.
    pub fn check_an_entry(&self) {
        let next = {
            let mut c = lock(&self.checks);
            if c.left.is_empty() {
                if (c.began).is_some_and(|t| t.elapsed() < CHECK_ROUND) {
                    return;
                }
                if c.began.is_some() {
                    self.catch_up();
                }
                let ix = self.index();
                if !ix.built {
                    return;
                }
                c.left = ix.entries.keys().copied().collect();
                c.began = Some(Instant::now());
            }
            c.left.pop()
        };
        if let Some(k) = next
            && self.check_entry(&k)
        {
            tracing::warn!("entry {} was indexed with other blobs: corrected", hex(&k));
        }
    }

    /// Index entry `k` as its file says, if that is not what is indexed. True if it was not.
    fn check_entry(&self, k: &Digest) -> bool {
        let indexed =
            |ix: &Index| (ix.entries.get(k).filter(|it| !it.locked)).map(|it| (it.atime, it.stamp));
        let Some(was) = indexed(&self.index()) else {
            return false;
        };
        // Its metadata first: were the file replaced in between, the index would keep a stamp
        // that is not the new file's, which is read again.
        let path = self.found(k);
        let (Ok(md), Ok(m)) = (fs::metadata(&path), self.read_meta(Kind::Entry, k)) else {
            return false;
        };
        let Some(e) = decode_entry(&m.bytes).filter(|_| m.path == path) else {
            return false;
        };
        let mut it = IndexedEntry::of(&e, m.bytes.len() as u64);
        it.stamp = stamp_of(&md);
        it.atime = mtime(&md).max(was.0);
        let mut ix = self.index();
        // Used, replaced or deleted meanwhile: looked at in the next round.
        if indexed(&ix) != Some(was) {
            return false;
        }
        let Some(old) = ix.entries.get_mut(k) else {
            return false;
        };
        if old.blobs == it.blobs && old.prekey == it.prekey {
            old.stamp = it.stamp;
            return false;
        }
        it.protected = old.protected;
        ix.insert_entry(*k, it);
        true
    }

    /// Entry files read so far, by the walk and by lookups.
    #[cfg(feature = "test-hooks")]
    pub fn entry_reads(&self) -> u64 {
        self.shared.entry_reads.load(Ordering::Relaxed)
    }

    /// Bytes of blobs, entries and manifests, from the index (complete once [`Store::indexed`]).
    pub fn bytes(&self) -> u64 {
        self.index().total
    }

    /// The bytes the cap counts: [`Store::bytes`] less those of blobs whose blocks other files
    /// share (clones in target dirs), as last measured ([`Store::refresh_charges`]).
    pub fn charged(&self) -> u64 {
        self.index().charged()
    }

    /// Measure again the bytes of each blob no other file shares. A blob's clone in a target
    /// dir shares its blocks until either goes; a sealed blob shares none.
    pub fn refresh_charges(&self) {
        *lock(&self.measured) = Some(Instant::now());
        let blobs: Vec<Digest> = self.index().blobs.keys().copied().collect();
        // A store has a million of them: on several threads.
        let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
        let threads = (cores / 2).clamp(1, 6);
        let part = blobs.len().div_ceil(threads).max(PART_LEAST);
        std::thread::scope(|s| {
            let mut parts = blobs.chunks(part);
            let mine = parts.next().unwrap_or_default();
            for p in parts {
                let more = std::thread::Builder::new();
                // One that can't be started: this thread does its part.
                if more.spawn_scoped(s, || self.measure_charges(p)).is_err() {
                    self.measure_charges(p);
                }
            }
            self.measure_charges(mine);
        });
    }

    /// Whether the blobs' charges were last measured at least `ago` ago, or never.
    pub fn measured_before(&self, ago: Duration) -> bool {
        lock(&self.measured).is_none_or(|t| t.elapsed() >= ago)
    }

    fn measure_charges(&self, blobs: &[Digest]) {
        for d in blobs {
            let p = file_path(&self.root, false, Kind::Blob, d);
            let private = fs::symlink_metadata(&p)
                .ok()
                .and_then(|m| private_bytes_of(&p, &m));
            #[cfg(any(test, feature = "test-hooks"))]
            self.measures.fetch_add(1, Ordering::Relaxed);
            let mut ix = self.index();
            match private {
                Some(n) => ix.charge(d, n),
                None => ix.uncharge(d),
            }
        }
    }

    /// Whether a pass held to `limit` must measure the blobs again to tell what is owed: the
    /// whole store is past the limit, and either what was last measured is too, or that was
    /// over [`MEASURE_EVERY`] ago (a deleted target dir leaves its blobs' blocks the store's
    /// alone).
    fn measure_due(&self, limit: &impl Fn(u64) -> u64) -> bool {
        let (total, charged) = {
            let ix = self.index();
            (ix.total, ix.charged())
        };
        limit(total) < total
            && (limit(charged) < charged
                || lock(&self.measured).is_none_or(|t| t.elapsed() >= MEASURE_EVERY))
    }

    /// The cap in force is not known yet (`on`: the storage folder's budget is still being
    /// measured), or is again: until then no pass holds the store to one, only to the
    /// free-space floor.
    pub fn set_cap_waits(&self, on: bool) {
        self.cap_waits.store(on, Ordering::Relaxed);
    }

    /// What an eviction pass takes the store down to for its cap, as it is now.
    fn cap_target(&self) -> u64 {
        if self.cap_waits.load(Ordering::Relaxed) {
            return u64::MAX;
        }
        below_cap(self.cap_bytes())
    }

    /// True once the charged bytes are past the cap.
    pub fn over_cap(&self) -> bool {
        !self.cap_waits.load(Ordering::Relaxed) && self.charged() > self.cap_bytes()
    }

    /// Claim the store's single eviction pass; `false` if one is running. Release with
    /// [`Store::end_eviction`].
    pub fn begin_eviction(&self) -> bool {
        let mut running = self.evicting.lock().unwrap_or_else(|p| p.into_inner());
        if *running {
            return false;
        }
        *running = true;
        lock(&self.pass_times).0 = Some(Instant::now());
        true
    }

    /// Claim the store's single eviction pass, waiting for a running one to end first.
    pub fn begin_eviction_wait(&self) {
        let mut running = self.evicting.lock().unwrap_or_else(|p| p.into_inner());
        while *running {
            running = self
                .eviction_done
                .wait(running)
                .unwrap_or_else(|p| p.into_inner());
        }
        *running = true;
        lock(&self.pass_times).0 = Some(Instant::now());
    }

    pub fn end_eviction(&self) {
        {
            let mut t = lock(&self.pass_times);
            t.1 =
                t.0.map(|began| Instant::now() + began.elapsed() * EVICT_REST);
        }
        *self.evicting.lock().unwrap_or_else(|p| p.into_inner()) = false;
        self.eviction_done.notify_all();
    }

    /// An eviction pass runs.
    pub fn evicting(&self) -> bool {
        *self.evicting.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// The last eviction pass ended a short while ago for the time it took ([`EVICT_REST`]):
    /// a volume that stays short of its floor asks for one every few seconds, and a large
    /// store takes seconds to go over.
    pub fn resting(&self) -> bool {
        lock(&self.pass_times).1.is_some_and(|t| Instant::now() < t)
    }

    /// The volume has the free-space floor again: a later shortfall is a new one, owed in full.
    pub fn floor_met(&self) {
        self.floor_cut.store(0, Ordering::Relaxed);
    }

    /// One eviction pass for the cap and the free-space floor, given the volume's free bytes
    /// read as the pass starts: down to the cap less [`CAP_SLACK_PERCENT`], or further for the
    /// floor. The store gives up a shortfall once: bytes it already cut for
    /// the floor since the volume last had it free count as freed. Deleting blobs that share
    /// blocks with clones in target dirs frees little, so cutting the whole shortfall again on
    /// every pass would drain the store and still not reach the floor. A shortfall that grows
    /// is cut by the growth. Returns bytes freed.
    pub fn evict_for(&self, free: Option<u64>, min_free: u64) -> io::Result<u64> {
        self.evict_for_measured(free, min_free, &mut |_| true)
    }

    /// [`Store::evict_for`], calling `measure` after each batch of [`EVICT_BATCH`] deleted
    /// entries with what the batch deleted ([`Batch`]); it returns false to stop deleting for
    /// this pass (deletes whose blocks clones still share free nothing).
    pub fn evict_for_measured(
        &self,
        free: Option<u64>,
        min_free: u64,
        measure: &mut dyn FnMut(Batch) -> bool,
    ) -> io::Result<u64> {
        if free.is_none_or(|f| f >= min_free) {
            self.floor_met();
        }
        let cut = self.floor_cut.load(Ordering::Relaxed);
        let owed = free.map_or(0, |f| min_free.saturating_sub(f.saturating_add(cut)));
        // The cap is read each time: a pass waits for the index first, and a large store takes
        // minutes to cut, while the storage folder's budget may lift it.
        let free = free.map(|f| f.saturating_add(cut));
        let freed = self.evict_to_measured(
            |total| eviction_limit(self.cap_target(), total, free, min_free),
            measure,
        )?;
        if owed > 0 {
            self.floor_cut.fetch_add(freed.min(owed), Ordering::Relaxed);
        }
        Ok(freed)
    }

    /// Set or clear emergency (the daemon decides from free space on the store's volume).
    /// While set, the daemon stores nothing new; restores go on. True if it changed.
    pub fn set_emergency(&self, on: bool) -> bool {
        self.emergency.swap(on, Ordering::Relaxed) != on
    }

    /// See [`Store::set_emergency`].
    pub fn emergency(&self) -> bool {
        self.emergency.load(Ordering::Relaxed)
    }

    /// The scrubber's cursor saved in `<root>/scrub.cursor` (from the start if there is none).
    pub fn load_scrub_cursor(&self) -> ScrubCursor {
        let text = fs::read_to_string(self.root.join(SCRUB_CURSOR)).unwrap_or_default();
        ScrubCursor {
            after: parse_hex(text.trim()),
        }
    }

    /// Save the scrubber's cursor to `<root>/scrub.cursor` (written aside, renamed into place).
    pub fn save_scrub_cursor(&self, c: &ScrubCursor) -> io::Result<()> {
        let text = c.after.as_ref().map(hex).unwrap_or_default();
        let tmp = self.write_tmp(text.as_bytes())?;
        let res = crate::sys::fs::rename(&tmp, &self.root.join(SCRUB_CURSOR));
        if res.is_err() {
            let _ = crate::sys::fs::remove_file(&tmp);
        }
        res
    }

    /// Remove files in `<root>/tmp` last modified more than `older` ago: what a daemon that
    /// crashed mid-write left (every write there finishes or is removed within the request).
    /// Run when the store opens and by every eviction pass (a crashed daemon's are not left
    /// until the next start). Returns how many went. Only plain files directly in `tmp/` are
    /// considered, and not this process's own; a `tmp` that is not a real dir (a symlink) is not
    /// looked into. A clone into `tmp/` is dated when it is made ([`clone_tmp`]).
    pub fn clean_tmp(&self, older: Duration) -> io::Result<u32> {
        let Some(cutoff) = SystemTime::now().checked_sub(older) else {
            return Ok(0);
        };
        let dir = self.root.join("tmp");
        if !fs::symlink_metadata(&dir)?.is_dir() {
            return Err(io::Error::other("not a dir"));
        }
        let mine = tmp_prefix();
        let mut removed = 0;
        for e in fs::read_dir(&dir)?.flatten() {
            if e.file_name().to_string_lossy().starts_with(mine) {
                continue;
            }
            // Not following links: only regular files in `tmp/` itself.
            let Ok(md) = e.path().symlink_metadata() else {
                continue;
            };
            if md.is_file() && mtime(&md) < cutoff && crate::sys::fs::remove_file(e.path()).is_ok()
            {
                removed += 1;
            }
        }
        Ok(removed)
    }

    /// One step of the scrubber: re-hash blobs in digest order from `cursor` until about
    /// `budget_bytes` are read (a blob is read whole, so a step may read one blob past it). A
    /// blob whose bytes don't hash to its name, or that can't be read (an I/O error, not one
    /// that says the system is short of something), is removed along with every entry naming
    /// it. A sealed blob is opened as it is hashed (one that doesn't open, or is another key's,
    /// is corrupt), and passed over without a key. At the last blob the cursor goes back to the
    /// start (`wrapped`).
    ///
    /// Only the blobs the step plans to read are taken from the index, under its lock, by their
    /// indexed sizes (not every digest, sorted, each second).
    pub fn scrub_step(
        &self,
        budget_bytes: u64,
        cursor: &mut ScrubCursor,
    ) -> io::Result<ScrubReport> {
        use std::ops::Bound::{Excluded, Unbounded};
        let (todo, last) = {
            let ix = self.indexed_index();
            let from = cursor.after.map_or(Unbounded, Excluded);
            let mut blobs = ix.blobs.range((from, Unbounded)).peekable();
            let (mut todo, mut planned) = (Vec::new(), 0u64);
            while planned < budget_bytes
                && let Some((d, len)) = blobs.next()
            {
                todo.push(*d);
                planned = planned.saturating_add(*len);
            }
            (todo, blobs.peek().is_none())
        };
        let mut r = ScrubReport::default();
        for d in &todo {
            if r.bytes >= budget_bytes {
                return Ok(r);
            }
            cursor.after = Some(*d);
            let Some((p, before, sealed)) = self.blob_file(d) else {
                continue; // Evicted meanwhile.
            };
            let seen = seen_of(&p, &before);
            let hashed = if sealed {
                let Some(key) = self.sealing.key() else {
                    continue;
                };
                fs::File::open(&p)
                    .and_then(|f| seal::Opener::new(&key, Kind::Blob, d, f))
                    .and_then(|o| hash_reader(o, &|| {}))
            } else {
                hash_file(&p, &|| {})
            };
            let good = match hashed {
                Ok(got) => got == *d,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) if crate::sys::passing(&e) || kept_from_us(&e) => return Err(e),
                Err(e) => {
                    tracing::warn!("reading blob {}: {e}", hex(d));
                    false
                }
            };
            r.blobs += 1;
            r.bytes += if sealed {
                seal::plain_len(before.len()).unwrap_or(before.len())
            } else {
                before.len()
            };
            if !good && self.drop_corrupt(d, &p, seen) {
                tracing::error!("blob {} is corrupt: removed with its entries", hex(d));
                r.corrupt += 1;
            }
        }
        if last {
            *cursor = ScrubCursor::default();
            r.wrapped = true;
        }
        Ok(r)
    }

    /// The file of blob `d`: its path, metadata, and whether it is sealed. The plain one if
    /// there is one.
    fn blob_file(&self, d: &Digest) -> Option<(PathBuf, fs::Metadata, bool)> {
        let trees = if self.sealed_seen() {
            PLAIN_FIRST
        } else {
            PLAIN_ONLY
        };
        trees.iter().find_map(|&sealed| {
            let p = file_path(&self.root, sealed, Kind::Blob, d);
            fs::metadata(&p).ok().map(|m| (p, m, sealed))
        })
    }

    /// Remove blob `d`, found corrupt while it was the file `hashed` at `p` (unless it was
    /// replaced since), and every entry naming it. True if it was removed.
    fn drop_corrupt(&self, d: &Digest, p: &Path, hashed: Seen) -> bool {
        let _one = self.blob_lock(d);
        let mut ix = self.index();
        let same = hashed.is_some() && seen_path(p) == hashed;
        if !same {
            return false;
        }
        let keys: Vec<Digest> = (ix.entries.iter())
            .filter(|(_, it)| it.blobs.contains(d))
            .map(|(k, _)| *k)
            .collect();
        for k in keys {
            self.drop_entry(&mut ix, &k);
        }
        // Gone with its last entry, unless an ingest holds it: it goes all the same.
        if p.exists() {
            if crate::sys::fs::remove_file(p).is_err() {
                return false;
            }
            if self.blob_file(d).is_none() {
                ix.remove_blob(d);
            }
        }
        true
    }

    /// A new name in `<root>/tmp`: `<pid>-<nonce>-<n>`, the nonce random per process, so two
    /// daemons sharing a store (one per host, on a network volume) can't pick the same name even
    /// with the same pid. Files are still created only where none is.
    fn tmp_path(&self) -> PathBuf {
        let n = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        self.root.join("tmp").join(format!("{}{n}", tmp_prefix()))
    }

    /// Write `bytes` to a new file in `<root>/tmp`, created only where none is (`O_EXCL`; a
    /// name taken is passed over for the next). Returns its path.
    fn write_tmp(&self, bytes: &[u8]) -> io::Result<PathBuf> {
        use std::io::Write;
        let (tmp, mut f) = self.new_tmp_file()?;
        if let Err(e) = f.write_all(bytes) {
            let _ = crate::sys::fs::remove_file(&tmp);
            return Err(e);
        }
        Ok(tmp)
    }

    /// A new file in `<root>/tmp`, created only where none is (`O_EXCL`; a name taken is
    /// passed over for the next), open for writing.
    fn new_tmp_file(&self) -> io::Result<(PathBuf, fs::File)> {
        let mut last = None;
        for _ in 0..TMP_TRIES {
            let tmp = self.tmp_path();
            match fs::File::options().write(true).create_new(true).open(&tmp) {
                Ok(f) => return Ok((tmp, f)),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => last = Some(e),
                Err(e) => return Err(e),
            }
        }
        Err(last.unwrap_or_else(|| io::Error::from(io::ErrorKind::AlreadyExists)))
    }

    /// Seal what `from` reads as a blob into a new file in `<root>/tmp`, hashing it as it
    /// goes, calling `progress` every 64 MiB. Returns the file, the plaintext's digest (the
    /// name the file is bound to) and its length.
    fn seal_to_tmp(
        &self,
        key: &SealKey,
        mut from: impl Read,
        progress: &dyn Fn(),
    ) -> io::Result<(PathBuf, Digest, u64)> {
        let (tmp, f) = self.new_tmp_file()?;
        let res = (|| {
            let mut sealer = seal::Sealer::new(key, Kind::Blob, f)?;
            let mut h = blake3::Hasher::new();
            let mut buf = vec![0u8; seal::CHUNK];
            let mut since = 0u64;
            loop {
                let n = match from.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => n,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(e),
                };
                h.update(&buf[..n]);
                sealer.write(&buf[..n])?;
                since += n as u64;
                if since >= PROGRESS_EVERY {
                    progress();
                    since = 0;
                }
            }
            let d = crate::mark::digest(&h);
            let (_, len) = sealer.finish(&d)?;
            Ok((d, len))
        })();
        match res {
            Ok((d, len)) => Ok((tmp, d, len)),
            Err(e) => {
                let _ = crate::sys::fs::remove_file(&tmp);
                Err(e)
            }
        }
    }

    /// Open sealed blob `d` (at `src`) into a new file `dst`, calling `progress` every 64 MiB.
    /// Without a key, [`KeyUnavailable`] (`NotFound`). A blob that doesn't open is corrupt:
    /// removed with its entries, and `InvalidData`.
    fn open_sealed_to(
        &self,
        d: &Digest,
        src: &Path,
        dst: &Path,
        progress: &dyn Fn(),
    ) -> io::Result<()> {
        let key = (self.sealing.key()).ok_or_else(|| key_unavailable(io::ErrorKind::NotFound))?;
        let f = fs::File::open(src)?;
        let seen = seen_file(&f);
        let res = seal::Opener::new(&key, Kind::Blob, d, f).and_then(|o| {
            let to = fs::File::options()
                .write(true)
                .create(true)
                .truncate(true)
                .open(dst)?;
            copy_plain(o, to, progress)
        });
        if let Err(e) = &res
            && e.kind() == io::ErrorKind::InvalidData
            && self.drop_corrupt(d, src, seen)
        {
            tracing::error!("blob {} is corrupt ({e}): removed with its entries", hex(d));
        }
        res
    }

    fn blob_path(&self, d: &Digest) -> PathBuf {
        shard(&self.root, "blobs", &hex(d), "")
    }

    /// Tests: every blob no entry uses was last used long ago ([`UNUSED_FOR`]).
    #[cfg(any(test, feature = "test-hooks"))]
    #[doc(hidden)]
    pub fn forget_uses_for_tests(&self) {
        self.index().released.clear();
    }

    /// Tests: the file of blob `d`, to damage it (the sealed one where there is no plain one).
    #[cfg(any(test, feature = "test-hooks"))]
    #[doc(hidden)]
    pub fn blob_file_for_tests(&self, d: &Digest) -> PathBuf {
        self.blob_file(d)
            .map_or_else(|| self.blob_path(d), |(p, _, _)| p)
    }

    /// Tests: the file of `kind` named `d` in the sealed tree or the plain one.
    #[cfg(any(test, feature = "test-hooks"))]
    #[doc(hidden)]
    pub fn file_for_tests(&self, sealed: bool, kind: Kind, d: &Digest) -> PathBuf {
        file_path(&self.root, sealed, kind, d)
    }

    fn entry_path(&self, k: &Digest) -> PathBuf {
        file_path(&self.root, false, Kind::Entry, k)
    }

    #[cfg(test)]
    fn manifest_path(&self, k: &Digest) -> PathBuf {
        file_path(&self.root, false, Kind::Manifest, k)
    }

    /// Atomically write `bytes` to `dst` via `tmp/`; the rename and `update` happen together
    /// under the index lock. `update` is told the new file's [`stamp_of`].
    fn write_atomic(
        &self,
        dst: &Path,
        bytes: &[u8],
        update: impl FnOnce(&mut Index, u64),
    ) -> io::Result<()> {
        let tmp = self.write_tmp(bytes)?;
        let res = (|| {
            let stamp = stamp_of(&fs::metadata(&tmp)?);
            if let Some(p) = dst.parent() {
                make_shard_dir(p)?;
            }
            let mut ix = self.index();
            crate::sys::fs::rename(&tmp, dst)?;
            update(&mut ix, stamp);
            Ok(())
        })();
        if res.is_err() {
            let _ = crate::sys::fs::remove_file(&tmp);
        }
        res
    }

    /// Hold `blobs` against eviction until the guard drops: an ingest holds the blobs it stores
    /// until it has stored the entry that uses them. The guard's own `put_blob` holds each blob
    /// it stores.
    pub fn pending(&self, blobs: &[Digest]) -> PendingGuard<'_> {
        let mut ix = self.index();
        for d in blobs {
            *ix.pending.entry(*d).or_default() += 1;
        }
        PendingGuard {
            store: self,
            blobs: blobs.to_vec(),
        }
    }

    /// Clone `src` into the store and return its digest. The clone is hashed, never the live
    /// file. A blob already stored is kept, its mtime set to now.
    pub fn put_blob(&self, src: &Path) -> io::Result<Digest> {
        self.put_blob_with_progress(src, &|| {})
    }

    /// [`Store::put_blob`], calling `progress` at least every 64 MiB hashed.
    pub fn put_blob_with_progress(&self, src: &Path, progress: &dyn Fn()) -> io::Result<Digest> {
        self.put_blob_held(src, progress, None)
    }

    /// [`Store::put_blob_with_progress`], adding the blob to `held` (and holding it) before it
    /// is put in place.
    fn put_blob_held(
        &self,
        src: &Path,
        progress: &dyn Fn(),
        held: Option<&mut Vec<Digest>>,
    ) -> io::Result<Digest> {
        let hold = |d: Digest| {
            if let Some(held) = held {
                *self.index().pending.entry(d).or_default() += 1;
                held.push(d);
            }
        };
        if let Some(key) = self.write_key()? {
            return self.put_sealed_blob(&key, src, progress, hold);
        }
        // A plain copy hashed what it wrote (not read a third time). A clone is hashed from
        // `src`, whose pages are likely in memory, if `src` is the same file afterwards.
        let before = file_stamp(src);
        let (tmp, copied) = self.clone_to_tmp(src, progress)?;
        let len = before.map_or(0, |b| b.1);
        let res = copied
            .map_or_else(
                || {
                    let d = hash_file(src, progress)?;
                    self.moved(0, len);
                    if before.is_some() && file_stamp(src) == before {
                        Ok(d)
                    } else {
                        self.moved(0, len);
                        hash_file(&tmp, progress)
                    }
                },
                |d| {
                    self.moved(len, len);
                    Ok(d)
                },
            )
            .and_then(|d| {
                hold(d);
                let len = fs::metadata(&tmp)?.len();
                self.install_blob(&tmp, &d, len, false).map(|_| d)
            });
        // Linked into place (or renamed, or failed): the temp name goes either way.
        let _ = crate::sys::fs::remove_file(&tmp);
        if let Ok(d) = &res
            && copied.is_none()
        {
            let p = file_path(&self.root, false, Kind::Blob, d);
            if let Some(private) = private_bytes(&p) {
                self.index().charge(d, private);
            }
        }
        res
    }

    /// [`Store::put_blob_held`] sealed with `key`: what is sealed is read from a clone of
    /// `src` (a snapshot sharing its blocks: no new plaintext on the disk), or from `src`
    /// itself where there are no clones, and hashed as it is sealed.
    fn put_sealed_blob(
        &self,
        key: &SealKey,
        src: &Path,
        progress: &dyn Fn(),
        hold: impl FnOnce(Digest),
    ) -> io::Result<Digest> {
        let snapshot = (0..TMP_TRIES).find_map(|_| {
            let tmp = self.tmp_path();
            if tmp.symlink_metadata().is_ok() {
                return None;
            }
            clone_tmp(src, &tmp).ok().map(|()| tmp)
        });
        let res = fs::File::open(snapshot.as_deref().unwrap_or(src))
            .and_then(|f| self.seal_to_tmp(key, f, progress))
            .and_then(|(tmp, d, len)| {
                hold(d);
                let installed = self.install_blob(&tmp, &d, len, true);
                let _ = crate::sys::fs::remove_file(&tmp);
                installed.map(|_| d)
            });
        if let Some(s) = snapshot {
            let _ = crate::sys::fs::remove_file(s);
        }
        res
    }

    /// Clone (or copy) `src` to a new file in `<root>/tmp`, never onto a file already there (a
    /// name taken is passed over for the next). Returns its path and, for a plain copy, the
    /// digest of what it copied.
    fn clone_to_tmp(
        &self,
        src: &Path,
        progress: &dyn Fn(),
    ) -> io::Result<(PathBuf, Option<Digest>)> {
        let mut last = None;
        for _ in 0..TMP_TRIES {
            let tmp = self.tmp_path();
            // Linux's clone opens its target truncating: pass over a name already there.
            if tmp.symlink_metadata().is_ok() {
                last = Some(io::Error::from(io::ErrorKind::AlreadyExists));
                continue;
            }
            match clone_tmp(src, &tmp) {
                Ok(()) => return Ok((tmp, None)),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                    last = Some(e);
                    continue;
                }
                // No source: a plain copy can't do better.
                Err(e) if e.kind() == io::ErrorKind::NotFound && !src.exists() => return Err(e),
                Err(_) => {}
            }
            match copy_new(src, &tmp, PROGRESS_EVERY, progress) {
                Ok((d, _, _)) => return Ok((tmp, Some(d))),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => last = Some(e),
                Err(e) => {
                    let _ = crate::sys::fs::remove_file(&tmp);
                    return Err(e);
                }
            }
        }
        Err(last.unwrap_or_else(|| io::Error::from(io::ErrorKind::AlreadyExists)))
    }

    /// Rename `tmp` over the blob file `dst`. Windows refuses that while `dst` is loaded (a proc
    /// macro's library in a rustc that got a hard link to it) or kept mapped by the OS, but lets
    /// it be renamed: it goes to the temp dir then, and is removed there once it can be
    /// ([`Store::clean_tmp`]).
    fn replace_blob(&self, tmp: &Path, dst: &Path) -> io::Result<()> {
        #[cfg(windows)]
        match fs::rename(tmp, dst) {
            Err(e) if crate::sys::windows::held_open(&e) => {
                let new = self.tmp_path();
                let name = new.file_name().unwrap_or_default().to_string_lossy();
                // Not named as this process's own, which a cleanup leaves.
                let aside = new.with_file_name(format!("{ASIDE}{name}"));
                if fs::rename(dst, &aside).is_ok() {
                    let placed = crate::sys::fs::rename(tmp, dst);
                    if placed.is_err() {
                        let _ = fs::rename(&aside, dst);
                    }
                    let _ = crate::sys::fs::remove_file(&aside);
                    return placed;
                }
            }
            r => return r,
        }
        crate::sys::fs::rename(tmp, dst)
    }

    /// Put the finished file `tmp` (`len` bytes of plaintext with digest `d`, sealed if
    /// `sealed`) in place as blob `d` in that tree, under the index lock, and remove the blob's
    /// file in the other tree. A hard link (or, where there are none, a rename) creates the
    /// blob only where none is, so of concurrent installs exactly one returns true and adds
    /// `len` to the total. A file already there is replaced by `tmp`, whose bytes are the
    /// blob's (a file of the right size may have gone bad in place), and its mtime set to now;
    /// only one of the wrong size (a truncated file) counts as created. The caller removes `tmp`.
    ///
    /// Blobs are read-only (0444): a hard link to one (a peer's job view) can't be
    /// written through.
    fn install_blob(&self, tmp: &Path, d: &Digest, len: u64, sealed: bool) -> io::Result<bool> {
        let dst = file_path(&self.root, sealed, Kind::Blob, d);
        let file_len = if sealed { seal::sealed_len(len) } else { len };
        if let Some(p) = dst.parent() {
            make_shard_dir(p)?;
        }
        crate::sys::fs::set_mode(tmp, BLOB_MODE)?;
        // Not under the index lock: on a busy drive each of these takes long, and every lookup
        // and write of the machine would wait for it. Held, no eviction takes the blob
        // meanwhile; its own lock keeps out another install of it, and [`Store::drop_corrupt`].
        let _held = self.pending(&[*d]);
        let _one = self.blob_lock(d);
        let created = match hard_link(tmp, &dst) {
            Ok(()) => true,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists || dst.exists() => {
                let sized = fs::metadata(&dst).is_ok_and(|m| m.len() == file_len);
                if cfg!(windows) {
                    let _ = crate::sys::fs::set_mode(&dst, 0o644);
                }
                self.replace_blob(tmp, &dst)?;
                touch(&dst);
                !sized
            }
            Err(_) => {
                crate::sys::fs::rename(tmp, &dst)?;
                true
            }
        };
        self.placed(sealed);
        if self.sealed_seen() {
            let _ = crate::sys::fs::remove_file(file_path(&self.root, !sealed, Kind::Blob, d));
        }
        let mut ix = self.index();
        if created || !ix.blobs.contains_key(d) {
            ix.set_blob(*d, len);
        }
        Ok(created)
    }

    /// The lock of blob `d`'s files (shared with the blobs of its shard dir), taken before the
    /// index's, never while holding it.
    fn blob_lock(&self, d: &Digest) -> MutexGuard<'_, ()> {
        lock(&self.blob_locks[usize::from(d[0])])
    }

    /// Put blob `d` at `dst`, a new path that is only ever read (a remote job's view of an
    /// input): a clone of the blob (0755 if `executable`); else, if `link_ok` and the blob is
    /// read-only (as the store installs them, [`BLOB_MODE`]), a hard link to it (nothing can
    /// write through it, and it outlives the blob's eviction); else a verified copy
    /// ([`Store::restore_blob_with_progress`]), calling `progress` as it goes. With
    /// `prefer_link` (code the job loads, where the OS checks each new file it loads,
    /// [`crate::sys::fs::CHECKS_NEW_CODE`]) the hard link comes first, for an `executable` one
    /// too (cargo's dylibs all are; loading one takes no execute permission): a blob loaded
    /// before is not checked again.
    ///
    /// A non-executable view file's mode is not set: it is the blob's (0444) for a macOS clone or
    /// a hard link, the new file's default (0644 under the usual umask) for a Linux `FICLONE`, and
    /// 0644 for a copy. A reader needs no more. A sealed blob is opened into `dst`, never
    /// cloned or linked.
    pub fn view_blob(
        &self,
        d: &Digest,
        dst: &Path,
        executable: bool,
        link_ok: bool,
        prefer_link: bool,
        progress: &dyn Fn(),
    ) -> io::Result<()> {
        use crate::sys::fs::PermissionsExt;
        let src = self.blob_path(d);
        self.vouch(d, &src)?;
        let read_only = || fs::metadata(&src).is_ok_and(|m| m.permissions().mode() & 0o222 == 0);
        if prefer_link && link_ok && read_only() && fs::hard_link(&src, dst).is_ok() {
            return Ok(());
        }
        match clone_raw(&src, dst) {
            Ok(()) if executable => {
                return crate::sys::fs::set_mode(dst, 0o755);
            }
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound && !src.exists() => {
                if self.sealed_seen() {
                    return self.restore_blob_with_progress(d, dst, executable, progress);
                }
                return Err(e);
            }
            Err(_) => {}
        }
        if link_ok && read_only() && fs::hard_link(&src, dst).is_ok() {
            return Ok(());
        }
        self.restore_blob_with_progress(d, dst, executable, progress)
    }

    /// Blob `d`, about to be cloned or linked from its plain file `src`, holds its bytes: hashed
    /// if it is one a power cut may have torn ([`Unsure`]). A corrupt one is removed with its
    /// entries, and is `InvalidData`.
    fn vouch(&self, d: &Digest, src: &Path) -> io::Result<()> {
        let Some(u) = &self.unsure else {
            return Ok(());
        };
        let Ok(md) = fs::metadata(src) else {
            return Ok(());
        };
        let changed = crate::sys::fs::stat_of(src, &md)
            .ok()
            .and_then(|st| u64::try_from(st.ctime_ns).ok())
            .map(|ns| SystemTime::UNIX_EPOCH + Duration::from_nanos(ns));
        // A copy of the store, or a hard link of the blob made or removed, sets `changed` anew
        // and leaves the time it was written.
        let unsure = changed.is_some_and(|t| u.covers(t)) || u.covers(mtime(&md));
        if !unsure || lock(&u.good).contains(d) {
            return Ok(());
        }
        let seen = seen_path(src);
        self.moved(0, md.len());
        if hash_file(src, &|| {})? == *d {
            lock(&u.good).insert(*d);
            return Ok(());
        }
        if self.drop_corrupt(d, src, seen) {
            tracing::error!(
                "blob {} is corrupt (written just before the system stopped): removed with its \
                 entries",
                hex(d)
            );
        }
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("blob {} is corrupt", hex(d)),
        ))
    }

    /// Bytes restores from this store copied to another drive, where a clone was not possible,
    /// since it was opened (copies on the store's own drive, a filesystem without clones, are
    /// not counted: no setting changes them).
    pub fn plain_copied_bytes(&self) -> u64 {
        self.plain_copied.load(Ordering::Relaxed)
    }

    /// The bytes this store has written (received blobs, plain copies) and hashed since it was
    /// opened (`test-hooks`).
    #[cfg(any(test, feature = "test-hooks"))]
    pub fn bytes_moved(&self) -> (u64, u64) {
        (
            self.moved.0.load(Ordering::Relaxed),
            self.moved.1.load(Ordering::Relaxed),
        )
    }

    /// Count `written` and `hashed` bytes in [`Store::bytes_moved`] (`test-hooks`; else
    /// nothing).
    fn moved(&self, written: u64, hashed: u64) {
        #[cfg(any(test, feature = "test-hooks"))]
        {
            self.moved.0.fetch_add(written, Ordering::Relaxed);
            self.moved.1.fetch_add(hashed, Ordering::Relaxed);
        }
        #[cfg(not(feature = "test-hooks"))]
        let _ = (written, hashed);
    }

    /// Count `n` more bytes copied instead of cloned (tests).
    #[cfg(test)]
    pub(crate) fn add_plain_copied(&self, n: u64) {
        self.plain_copied.fetch_add(n, Ordering::Relaxed);
    }

    /// Materialize blob `d` at `dst` (clone, set mode and mtime, rename over).
    pub fn restore_blob(&self, d: &Digest, dst: &Path, executable: bool) -> io::Result<()> {
        self.restore_blob_with_progress(d, dst, executable, &|| {})
    }

    /// [`Store::restore_blob`], calling `progress` at least every 64 MiB of a plain copy. A
    /// plain copy (no clones across devices) is hashed as it is made and fails with
    /// `InvalidData` if it isn't blob `d`. A sealed blob (no plain one) is opened into place.
    pub fn restore_blob_with_progress(
        &self,
        d: &Digest,
        dst: &Path,
        executable: bool,
        progress: &dyn Fn(),
    ) -> io::Result<()> {
        let mut name = dst.as_os_str().to_owned();
        let n = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        name.push(format!(".mmrc-tmp-{}-{n}", std::process::id()));
        let tmp = PathBuf::from(name);
        let src = self.blob_path(d);
        let res = (|| {
            self.vouch(d, &src)?;
            let cloned = clone_raw(&src, &tmp).or_else(|e| {
                if e.kind() != io::ErrorKind::AlreadyExists {
                    return Err(e);
                }
                // Left by a daemon that had this pid.
                crate::sys::fs::remove_file(&tmp)?;
                clone_raw(&src, &tmp)
            });
            match cloned {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound && !src.exists() => {
                    if !self.sealed_seen() {
                        return Err(e);
                    }
                    let sealed = file_path(&self.root, true, Kind::Blob, d);
                    self.open_sealed_to(d, &sealed, &tmp, progress)?;
                }
                Err(_) => {
                    let _ = crate::sys::fs::remove_file(&tmp);
                    let (got, copied, seen) =
                        copy_with_progress(&src, &tmp, PROGRESS_EVERY, progress)?;
                    self.moved(copied.len(), copied.len());
                    if across_devices(&src, dst) {
                        self.plain_copied.fetch_add(copied.len(), Ordering::Relaxed);
                    }
                    if got != *d {
                        // A lookup would keep finding it, and a recompile keep it (its size
                        // is right), so it goes with its entries.
                        if self.drop_corrupt(d, &src, seen) {
                            tracing::error!("blob {} is corrupt: removed with its entries", hex(d));
                        }
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!(
                                "blob {} is corrupt: its bytes hash to {}",
                                hex(d),
                                hex(&got)
                            ),
                        ));
                    }
                }
            }
            let mode = if executable { 0o755 } else { 0o644 };
            crate::sys::fs::set_mode(&tmp, mode)?;
            crate::sys::fs::touch(&tmp)?;
            crate::sys::fs::rename(&tmp, dst)
        })();
        if res.is_err() {
            let _ = crate::sys::fs::remove_file(&tmp);
        }
        res
    }

    /// Look up an entry, refreshing its access time. An entry that doesn't parse (or, sealed,
    /// doesn't open), or one of whose blobs is missing or has the wrong size, yields `None` and
    /// is deleted. Its blobs are checked again under the index lock first (blobs are installed
    /// and moved between trees under it), and its file is deleted only if it still holds what
    /// was read (a put may have replaced it). One whose file is gone is forgotten; one that
    /// can't be read for another reason (out of file descriptors, no key for a sealed one, ...)
    /// is a miss and stays, as do the references to its blobs. A conversion cut short leaves a
    /// file of the entry in both trees: once a bad one is deleted, the other is looked up.
    pub fn get(&self, key: &Digest) -> Option<Entry> {
        let mut other_left = false;
        if let Some(e) = self.get_first(key, &mut other_left) {
            return Some(e);
        }
        if !other_left {
            return None;
        }
        let e = self.get_first(key, &mut false)?;
        // What was indexed is the deleted file's: its blobs may be unknown.
        let mut it = IndexedEntry::of(&e, encode_entry(&e).map_or(0, |b| b.len() as u64));
        it.protected = true;
        let mut ix = self.index();
        if self.meta_exists(Kind::Entry, key) {
            ix.insert_entry(*key, it);
        }
        Some(e)
    }

    /// [`Store::get`] from the first tree that has a file of entry `key`. `other_left`: that
    /// file was deleted, and the other tree has one too.
    fn get_first(&self, key: &Digest, other_left: &mut bool) -> Option<Entry> {
        let (read, path) = match self.read_meta(Kind::Entry, key) {
            Ok(m) => (Some(m.bytes), m.path),
            Err(e) if e.kind() == io::ErrorKind::NotFound && !is_key_unavailable(&e) => {
                let mut ix = self.index();
                // Unless a put renamed it into place since (renames happen under the lock).
                if !self.meta_exists(Kind::Entry, key) {
                    ix.remove_entry(key);
                }
                return None;
            }
            Err(e) if e.kind() == io::ErrorKind::InvalidData => (None, self.found(key)),
            Err(_) => return None,
        };
        let intact = |e: &Entry| (e.outputs.iter()).all(|o| self.blob_sized(&o.digest, o.size));
        let decoded = read.as_deref().and_then(decode_entry);
        let found = match decoded {
            Some(e) if intact(&e) => Some(e),
            other => {
                #[cfg(test)]
                if let Some(f) = BEFORE_GET_RECHECK.with(|h| h.take()) {
                    f();
                }
                let mut ix = self.index();
                match other.filter(|e| intact(e)) {
                    Some(e) => Some(e),
                    None => {
                        let same = match (self.read_meta(Kind::Entry, key), &read) {
                            (Ok(m), Some(bytes)) => m.path == path && m.bytes == *bytes,
                            (Err(e), None) => {
                                e.kind() == io::ErrorKind::InvalidData && self.found(key) == path
                            }
                            _ => false,
                        };
                        let removed = same && crate::sys::fs::remove_file(&path).is_ok();
                        if !self.meta_exists(Kind::Entry, key) {
                            ix.remove_entry(key);
                        } else {
                            *other_left = removed;
                        }
                        None
                    }
                }
            }
        };
        match found {
            Some(e) => {
                let now = SystemTime::now();
                touch(&path);
                // The manifest that led here is in use too (eviction is LRU over both).
                if let Some(pk) = &e.prekey {
                    self.touch_meta(Kind::Manifest, pk);
                }
                let mut ix = self.index();
                if let Some(it) = ix.entries.get_mut(key) {
                    it.atime = now;
                    it.protected = true;
                    ix.changes += 1;
                }
                if let Some(pk) = &e.prekey
                    && let Some(m) = ix.manifests.get_mut(pk)
                {
                    m.atime = now;
                }
                Some(e)
            }
            None => None,
        }
    }

    /// The first file of entry `key` in the trees reads look in (the plain path if none).
    fn found(&self, key: &Digest) -> PathBuf {
        (self.trees().iter())
            .map(|&sealed| file_path(&self.root, sealed, Kind::Entry, key))
            .find(|p| p.exists())
            .unwrap_or_else(|| self.entry_path(key))
    }

    /// Blob `d` is in a tree reads look in with plaintext size `size` (sealed: with a key).
    fn blob_sized(&self, d: &Digest, size: u64) -> bool {
        self.trees().iter().any(|&sealed| {
            let want = if sealed {
                if self.sealing.key().is_none() {
                    return false;
                }
                seal::sealed_len(size)
            } else {
                size
            };
            fs::metadata(file_path(&self.root, sealed, Kind::Blob, d))
                .is_ok_and(|m| m.is_file() && m.len() == want)
        })
    }

    pub fn put(&self, key: &Digest, e: &Entry) -> io::Result<()> {
        let bytes = encode_entry(e)?;
        let mut it = IndexedEntry::of(e, bytes.len() as u64);
        self.write_meta(Kind::Entry, key, &bytes, |ix, stamp| {
            it.stamp = stamp;
            ix.insert_entry(*key, it)
        })
    }

    /// Call `f` with every entry in the index (once the walk has finished), reading each entry
    /// file once. An entry that doesn't parse (or can't be opened) is skipped. Unlike
    /// [`Store::get`] it neither refreshes access times nor removes anything.
    pub fn for_each_entry(&self, f: &mut dyn FnMut(&Digest, &Entry)) {
        let keys: Vec<Digest> = {
            let ix = self.indexed_index();
            ix.entries.keys().copied().collect()
        };
        for k in keys {
            let Ok(m) = self.read_meta(Kind::Entry, &k) else {
                continue;
            };
            if let Some(e) = decode_entry(&m.bytes) {
                f(&k, &e);
            }
        }
    }

    /// Candidate manifests for a pre-key, newest first (at most 8). None when there is no
    /// manifest file; a file that can't be read or decoded is logged and counts as none (a
    /// lookup then misses, which is always safe).
    pub fn manifests(&self, prekey: &Digest) -> Vec<DepInfo> {
        let m = match self.read_meta(Kind::Manifest, prekey) {
            Ok(m) => m,
            Err(e) if is_key_unavailable(&e) => return Vec::new(),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Vec::new(),
            Err(e) => {
                tracing::warn!("reading manifest {}: {e}", hex(prekey));
                return Vec::new();
            }
        };
        let list = match m.bytes.split_first() {
            Some((&MANIFEST_FORMAT, rest)) => postcard::from_bytes(rest).ok(),
            _ => None,
        };
        list.unwrap_or_else(|| {
            tracing::warn!(
                "manifest {} is not in this build's format",
                m.path.display()
            );
            Vec::new()
        })
    }

    pub fn add_manifest(&self, prekey: &Digest, m: &DepInfo) -> io::Result<()> {
        let _g = self.manifest_lock.lock().unwrap_or_else(|p| p.into_inner());
        let mut list = self.manifests(prekey);
        list.retain(|x| x != m);
        list.insert(0, m.clone());
        list.truncate(MAX_MANIFESTS);
        let bytes = postcard::to_extend(&list, vec![MANIFEST_FORMAT]).map_err(io::Error::other)?;
        let it = IndexedManifest {
            size: bytes.len() as u64,
            atime: SystemTime::now(),
        };
        self.write_meta(Kind::Manifest, prekey, &bytes, |ix, _| {
            ix.insert_manifest(*prekey, it)
        })
    }

    /// True if a file for blob `d` is in the store. Its size is not checked: where the size is
    /// known, ask [`Store::has_blob_sized`].
    pub fn has_blob(&self, d: &Digest) -> bool {
        (self.trees().iter()).any(|&sealed| file_path(&self.root, sealed, Kind::Blob, d).is_file())
    }

    /// True if blob `d` is in the store with its size, `size` (plaintext bytes; a sealed one
    /// only with a key to open it). The store doesn't fsync, so after a crash a blob can be
    /// there cut short; one that is counts as missing, and pulling it ([`Store::blob_writer`])
    /// replaces it.
    pub fn has_blob_sized(&self, d: &Digest, size: u64) -> bool {
        self.blob_sized(d, size)
    }

    /// Start receiving blob `expected` in chunks (from a peer). The bytes go to a file in
    /// `<root>/tmp`, sealed as they come while the switch is on; [`BlobWriter::finish`] stores
    /// it only if its digest is `expected`. With the switch on and no key, [`KeyUnavailable`].
    pub fn blob_writer(&self, expected: Digest) -> io::Result<BlobWriter<'_>> {
        let key = self.write_key()?;
        let (tmp, file) = self.new_tmp_file()?;
        let out = match key {
            None => BlobOut::Plain(file),
            Some(k) => match seal::Sealer::new(&k, Kind::Blob, file) {
                Ok(s) => BlobOut::Sealed(Box::new(s)),
                Err(e) => {
                    let _ = crate::sys::fs::remove_file(&tmp);
                    return Err(e);
                }
            },
        };
        Ok(BlobWriter {
            store: self,
            expected,
            size: None,
            sender: None,
            done: false,
            tmp,
            out: Some(out),
            hasher: blake3::Hasher::new(),
            written: 0,
        })
    }

    /// [`Store::blob_writer`] for blob `expected` of `size` bytes, to be received from
    /// plaintext offset `from`: what the store holds of it already ([`Store::partial_len`]).
    /// From `from` on, the partial blob is taken: its prefix is re-read (and opened, when
    /// sealed) to go on hashing, and the writer appends after it. A partial that is gone,
    /// shorter than `from`, or that doesn't open is `InvalidData`, and is removed. Dropped
    /// unfinished after at least [`PARTIAL_STEP`] bytes, the writer keeps what it wrote as
    /// the blob's partial. `sender` is the machine that sends it on its own (a peer's input or
    /// push; `None`: a blob asked for here): each has partials of its own.
    pub fn blob_writer_from(
        &self,
        expected: Digest,
        size: u64,
        from: u64,
        sender: Option<[u8; 16]>,
    ) -> io::Result<BlobWriter<'_>> {
        if from == 0 {
            let mut w = self.blob_writer(expected)?;
            w.size = Some(size);
            w.sender = sender;
            return Ok(w);
        }
        let key = self.write_key()?;
        let partial = self.partial_path(&expected, size, key.is_some(), sender);
        let tmp = self.tmp_path();
        let gone = |what: String| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("partial blob {}: {what}", hex(&expected)),
            )
        };
        if !from.is_multiple_of(PARTIAL_STEP) || from >= size {
            return Err(gone(format!("no resuming at {from} of {size} bytes")));
        }
        crate::sys::fs::rename(&partial, &tmp).map_err(|e| gone(e.to_string()))?;
        let resumed = self.reopen_partial(&tmp, key.as_deref(), from);
        if resumed.is_err() {
            let _ = crate::sys::fs::remove_file(&tmp);
        }
        let (out, hasher) = resumed.map_err(|e| gone(e.to_string()))?;
        Ok(BlobWriter {
            store: self,
            expected,
            size: Some(size),
            sender,
            done: false,
            tmp,
            out: Some(out),
            hasher,
            written: from,
        })
    }

    /// Open the partial blob at `tmp` to append after its first `from` plaintext bytes
    /// (sealed with `key`, if given): the file is cut there, and the hasher holds what of the
    /// prefix [`BlobWriter`] hashes as it writes.
    fn reopen_partial(
        &self,
        tmp: &Path,
        key: Option<&SealKey>,
        from: u64,
    ) -> io::Result<(BlobOut, blake3::Hasher)> {
        use std::io::Seek;
        let mut file = fs::File::options().read(true).write(true).open(tmp)?;
        let have = file.metadata()?.len();
        let mut hasher = blake3::Hasher::new();
        let Some(key) = key else {
            if have < from {
                return Err(io::Error::other(format!("{have} bytes, not {from}")));
            }
            file.set_len(from)?;
            let head = from.min(PARALLEL_MIN);
            let mut buf = vec![0u8; 1 << 20];
            let mut left = head;
            while left > 0 {
                let n = usize::try_from(left).unwrap_or(usize::MAX).min(buf.len());
                file.read_exact(&mut buf[..n])?;
                hasher.update(&buf[..n]);
                left -= n as u64;
            }
            self.moved(0, head);
            file.seek(io::SeekFrom::End(0))?;
            return Ok((BlobOut::Plain(file), hasher));
        };
        let chunks = from / seal::CHUNK as u64;
        let sealed = seal::sealed_len(from) - seal::sealed_len(0) + seal::HEADER as u64;
        if have < sealed {
            return Err(io::Error::other(format!("{have} bytes, not {sealed}")));
        }
        file.set_len(sealed)?;
        file.seek(io::SeekFrom::Start(0))?;
        let sealer = seal::Sealer::resume(key, Kind::Blob, file, chunks, &mut |b| {
            hasher.update(b);
        })?;
        self.moved(from, from);
        Ok((BlobOut::Sealed(Box::new(sealer)), hasher))
    }

    /// Where the partial blob `d` of `size` bytes from `sender` is kept, plain or `sealed`.
    fn partial_path(
        &self,
        d: &Digest,
        size: u64,
        sealed: bool,
        sender: Option<[u8; 16]>,
    ) -> PathBuf {
        let first = if sealed {
            PARTIAL_SEALED
        } else {
            PARTIAL_PLAIN
        };
        let by = sender.map_or_else(String::new, |n| {
            format!("-{}", crate::net::identity::hex(&n))
        });
        (self.root.join("tmp")).join(format!("{first}{}-{size}{by}", hex(d)))
    }

    /// The plaintext bytes of blob `d` (of `size` bytes) the store holds from a transfer by
    /// `sender` ([`Store::blob_writer_from`]) that broke: where receiving it again starts. Counted in whole [`PARTIAL_STEP`]s short
    /// of the whole blob, from a partial in the form writes take now (sealed or plain) no
    /// older than [`TMP_MAX_AGE`]; 0 for none.
    pub fn partial_len(&self, d: &Digest, size: u64, sender: Option<[u8; 16]>) -> u64 {
        let sealed = self.sealing.on();
        let Ok(md) = fs::symlink_metadata(self.partial_path(d, size, sealed, sender)) else {
            return 0;
        };
        let fresh = SystemTime::now()
            .checked_sub(TMP_MAX_AGE)
            .is_none_or(|cutoff| mtime(&md) >= cutoff);
        if !md.is_file() || !fresh || size == 0 {
            return 0;
        }
        let plain = if sealed {
            let step = (seal::CHUNK + 16) as u64;
            md.len().saturating_sub(seal::HEADER as u64) / step * seal::CHUNK as u64
        } else {
            md.len()
        };
        let most = (size - 1) / PARTIAL_STEP * PARTIAL_STEP;
        (plain / PARTIAL_STEP * PARTIAL_STEP).min(most)
    }

    /// Remove the oldest partial blobs while they hold more than [`PARTIAL_MAX`] bytes, or a
    /// twentieth of the cap.
    fn trim_partials(&self) {
        let most = PARTIAL_MAX.min(self.cap_bytes() / 20);
        let Ok(dir) = fs::read_dir(self.root.join("tmp")) else {
            return;
        };
        let mut all: Vec<(SystemTime, u64, PathBuf)> = dir
            .flatten()
            .filter(|e| {
                let n = e.file_name();
                let n = n.to_string_lossy();
                n.starts_with(PARTIAL_PLAIN) || n.starts_with(PARTIAL_SEALED)
            })
            .filter_map(|e| {
                let md = e.path().symlink_metadata().ok()?;
                md.is_file().then(|| (mtime(&md), md.len(), e.path()))
            })
            .collect();
        all.sort();
        let mut total: u64 = all.iter().map(|(_, n, _)| n).sum();
        for (_, n, p) in all {
            if total <= most {
                break;
            }
            if crate::sys::fs::remove_file(&p).is_ok() {
                total -= n;
            }
        }
    }

    /// Where blob `d`'s plain file is, if the store has one.
    pub fn plain_blob(&self, d: &Digest) -> Option<PathBuf> {
        let p = self.blob_path(d);
        p.is_file().then_some(p)
    }

    /// Open blob `d` for reading its plaintext (to send it to a peer): its file, or its sealed
    /// one opened. A sealed one without a key is [`KeyUnavailable`] (`NotFound`).
    pub fn open_blob(&self, d: &Digest) -> io::Result<BlobReader> {
        for &sealed in self.trees() {
            let f = match fs::File::open(file_path(&self.root, sealed, Kind::Blob, d)) {
                Ok(f) => f,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            };
            if !sealed {
                return Ok(BlobReader::Plain(f));
            }
            let key =
                (self.sealing.key()).ok_or_else(|| key_unavailable(io::ErrorKind::NotFound))?;
            return Ok(BlobReader::Sealed(Box::new(seal::Opener::new(
                &key,
                Kind::Blob,
                d,
                f,
            )?)));
        }
        Err(io::ErrorKind::NotFound.into())
    }

    /// The plaintext of blob `d`, a small one: `InvalidData` if its file holds other bytes.
    pub fn read_blob(&self, d: &Digest) -> io::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        self.open_blob(d)?.read_to_end(&mut bytes)?;
        if crate::hashcache::hash_bytes(&bytes) != *d {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(bytes)
    }

    /// [`Store::evict_to`] the cap.
    pub fn evict_to_cap(&self) -> io::Result<u64> {
        self.evict_to(|_| self.cap_bytes())
    }

    /// One eviction pass, from the index (waiting for it to be built first, then measuring the
    /// blobs' charges again: [`Store::refresh_charges`]). Deletes, whatever
    /// the total, manifests no entry is left for and blobs no entry uses, no ingest holds
    /// ([`Store::pending`]) and no job used lately ([`UNUSED_FOR`]), unless entries are indexed
    /// locked (their blobs and manifests are not known). Past the limit with entries locked, it
    /// deletes nothing while those are kept
    /// ([`Store::keeps_locked`]: deleting entries would free none of the blobs), and else the
    /// locked ones first, whose blobs then count as unused.
    /// Then deletes, least recently used first, entries, manifests (a
    /// manifest is used whenever one of its entries is) and the other unused blobs until it has
    /// cut `total − limit(total)` from the charged bytes ([`Store::charged`]), the total as the pass read
    /// it: bytes written meanwhile are the next pass's, never taken out of older items
    /// (comparing the live total with the limit read earlier deleted entries of a store far
    /// below its cap while writes went on). Deleting a manifest deletes the entries it leads
    /// to; deleting the last entry of a manifest deletes the manifest; deleting an entry
    /// deletes the blobs it leaves unused. An entry whose own blobs other files share (less
    /// than [`KEEP_SHARED_PERCENT`] of them unshared) is kept, and so is a manifest leading
    /// to one: deleting it would free almost nothing. Each deletion takes the index
    /// lock on its own, so lookups and writes go on meanwhile. Returns bytes freed.
    pub fn evict_to(&self, limit: impl Fn(u64) -> u64) -> io::Result<u64> {
        self.evict_to_measured(limit, &mut |_| true)
    }

    /// [`Store::evict_to`], with `measure` called after each [`EVICT_BATCH`] entries (see
    /// [`Store::evict_for_measured`]).
    fn evict_to_measured(
        &self,
        limit: impl Fn(u64) -> u64,
        measure: &mut dyn FnMut(Batch) -> bool,
    ) -> io::Result<u64> {
        let mut freed = 0u64;
        drop(self.indexed_index());
        if self.measure_due(&limit) {
            self.refresh_charges();
        }
        let (locked, charged) = {
            let ix = self.indexed_index();
            (ix.locked > 0, ix.charged())
        };
        if locked && limit(charged) < charged {
            if self.keeps_locked() {
                return Ok(0);
            }
            freed += self.drop_locked();
            if self.locked_entries() > 0 {
                return Ok(freed);
            }
        }
        let (orphan_manifests, orphan_blobs) = {
            let ix = self.indexed_index();
            // With entries locked, which manifests they lead from is not known.
            let manifests: Vec<Digest> = (ix.manifests.keys())
                .filter(|pk| ix.locked == 0 && !ix.by_prekey.contains_key(*pk))
                .copied()
                .collect();
            let blobs: Vec<Digest> = (ix.blobs.keys())
                .filter(|d| ix.unused(d) && ix.used_lately(d).is_none())
                .copied()
                .collect();
            (manifests, blobs)
        };
        let mut turns = Turns::default();
        for pk in orphan_manifests {
            turns.hold(|| {
                let mut ix = self.index();
                if ix.locked == 0 && !ix.by_prekey.contains_key(&pk) {
                    freed += self.drop_manifest(&mut ix, &pk);
                }
            });
        }
        for d in orphan_blobs {
            turns.hold(|| {
                let mut ix = self.index();
                if ix.unused(&d) && ix.used_lately(&d).is_none() {
                    freed += self.drop_blob(&mut ix, &d);
                }
            });
        }
        let total = self.charged();
        let owed = total.saturating_sub(limit(total));
        let mut cut = 0u64;
        // Probation first, then protected, each least recently used first. A manifest is in
        // the protected segment while one of its entries is.
        let mut order: Vec<(bool, SystemTime, Victim)> = {
            let mut ix = self.index();
            ix.demote(total.saturating_sub(owed) / 100 * PROTECTED_PERCENT);
            let ix = &*ix;
            let protected = |k: &Digest| ix.entries.get(k).is_some_and(|it| it.protected);
            let entries =
                (ix.entries.iter()).map(|(k, it)| (it.protected, it.atime, Victim::Entry(*k)));
            let manifests = (ix.manifests.iter()).map(|(pk, m)| {
                let held = (ix.by_prekey.get(pk)).is_some_and(|ks| ks.iter().any(protected));
                (held, m.atime, Victim::Manifest(*pk))
            });
            let unused = (ix.released.iter())
                .filter(|(d, _)| ix.unused(d))
                .map(|(d, when)| (false, *when, Victim::Unused(*d)));
            entries.chain(manifests).chain(unused).collect()
        };
        order.sort_by_key(|(held, when, _)| (*held, *when));
        // Entries deleted, and bytes cut, since the last measurement.
        let (mut batch, mut batch_cut) = (0usize, 0u64);
        *lock(&self.tally) = Some((0, false));
        // `cut` is what left the indexed total `owed` was read from, files already gone
        // included (`mmrc clean` before its recount, a manual delete):
        // counting only bytes freed made live entries pay for them. What is returned, and
        // measured, is the bytes freed: a floor pass that ends short (gone files free no
        // space) is owed the rest by the next, which reads free space again.
        let mut real = 0u64;
        for (_, when, victim) in order {
            if cut >= owed {
                break;
            }
            turns.rest();
            let before = real;
            let began = Instant::now();
            let mut ix = self.index();
            let indexed = ix.charged();
            // Skip what was used (or replaced, or deleted) since the order was taken, and what
            // would free almost nothing: an entry whose blobs other files share, and a
            // manifest that would take one.
            match victim {
                Victim::Entry(k) => {
                    if ix.entries.get(&k).is_some_and(|it| it.atime == when)
                        && !ix.frees_nothing(&k)
                    {
                        real += self.drop_entry(&mut ix, &k);
                        batch += 1;
                    }
                }
                Victim::Manifest(pk) => {
                    let kept = (ix.by_prekey.get(&pk))
                        .is_some_and(|ks| ks.iter().any(|k| ix.frees_nothing(k)));
                    if ix.manifests.get(&pk).is_some_and(|m| m.atime == when) && !kept {
                        real += self.drop_manifest(&mut ix, &pk);
                        let keys: Vec<Digest> = (ix.by_prekey.get(&pk))
                            .map(|ks| ks.iter().copied().collect())
                            .unwrap_or_default();
                        for k in keys {
                            real += self.drop_entry(&mut ix, &k);
                            batch += 1;
                        }
                    }
                }
                Victim::Unused(d) => {
                    if ix.unused(&d) && ix.released.get(&d) == Some(&when) {
                        real += self.drop_blob(&mut ix, &d);
                        batch += 1;
                    }
                }
            }
            cut += indexed.saturating_sub(ix.charged());
            let now = ix.charged();
            drop(ix);
            turns.held(began.elapsed());
            batch_cut += real - before;
            // The cap was lifted meanwhile: what is left of the order stays.
            if limit(now) >= now {
                break;
            }
            if batch >= EVICT_BATCH {
                let (private, unknown) = lock(&self.tally).replace((0, false)).unwrap_or_default();
                let go_on = measure(Batch {
                    bytes: batch_cut,
                    private: (!unknown).then_some(private),
                });
                (batch, batch_cut) = (0, 0);
                if !go_on {
                    break;
                }
            }
        }
        *lock(&self.tally) = None;
        Ok(freed + real)
    }

    /// Delete `path` (`size` bytes as indexed): the bytes freed, or `None` if it is still there.
    /// While an eviction pass measures, its private bytes are tallied first (a file that is not
    /// there adds nothing).
    fn delete(&self, path: &Path, size: u64) -> Option<u64> {
        if let Some((private, unknown)) = lock(&self.tally).as_mut() {
            match fs::symlink_metadata(path) {
                Ok(m) => match private_bytes_of(path, &m) {
                    Some(p) => *private += p,
                    None => *unknown = true,
                },
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(_) => *unknown = true,
            }
        }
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

    /// Delete entry `k`, the blobs it leaves unused, and its manifest if it was the last
    /// entry of it. Returns bytes freed.
    fn drop_entry(&self, ix: &mut Index, k: &Digest) -> u64 {
        let Some(it) = ix.entries.get(k) else {
            return 0;
        };
        let Some(mut freed) = self.delete_file(Kind::Entry, k, it.size) else {
            return 0;
        };
        let Some(it) = ix.remove_entry(k) else {
            return freed;
        };
        for d in it.blobs.iter() {
            if ix.blobs.contains_key(d) && ix.unused(d) {
                freed += self.drop_blob(ix, d);
            }
        }
        if let Some(pk) = it.prekey
            && !ix.by_prekey.contains_key(&pk)
        {
            freed += self.drop_manifest(ix, &pk);
        }
        freed
    }

    /// Delete manifest `pk` (not its entries). Returns bytes freed.
    fn drop_manifest(&self, ix: &mut Index, pk: &Digest) -> u64 {
        let Some(m) = ix.manifests.get(pk) else {
            return 0;
        };
        let Some(freed) = self.delete_file(Kind::Manifest, pk, m.size) else {
            return 0;
        };
        ix.remove_manifest(pk);
        freed
    }

    /// Delete blob `d`. Returns bytes freed.
    fn drop_blob(&self, ix: &mut Index, d: &Digest) -> u64 {
        let size = ix.blobs.get(d).copied().unwrap_or(0);
        let Some(freed) = self.delete_file(Kind::Blob, d, size) else {
            return 0;
        };
        ix.remove_blob(d);
        freed
    }

    /// Total bytes of blobs, entries and manifests, by walking the store (plaintext bytes,
    /// for sealed files).
    pub fn size_bytes(&self) -> u64 {
        let plain: u64 = (TREE_PARTS.iter())
            .flat_map(|d| list_files(&self.root.join(d)))
            .filter_map(|p| fs::metadata(p).ok())
            .map(|m| m.len())
            .sum();
        let sealed: u64 = (TREE_PARTS.iter())
            .flat_map(|d| list_files(&self.root.join(SEALED).join(d)))
            .filter_map(|p| fs::metadata(p).ok())
            .map(|m| seal::plain_len(m.len()).unwrap_or(m.len()))
            .sum();
        plain + sealed
    }
}

impl Drop for Store {
    fn drop(&mut self) {
        // Ends a walk still running.
        self.index().generation += 1;
    }
}

/// A blob arriving in chunks (see [`Store::blob_writer`]). Dropped without
/// [`BlobWriter::finish`], it leaves nothing behind, or, for a blob of known size with at
/// least [`PARTIAL_STEP`] bytes written, its partial ([`Store::blob_writer_from`]).
#[derive(Debug)]
pub struct BlobWriter<'a> {
    store: &'a Store,
    expected: Digest,
    /// The blob's size, when known.
    size: Option<u64>,
    /// The machine that sends it on its own, if one does ([`Store::blob_writer_from`]).
    sender: Option<[u8; 16]>,
    /// [`BlobWriter::finish`] ran.
    done: bool,
    tmp: PathBuf,
    /// `None` once finishing.
    out: Option<BlobOut>,
    /// Plain: the first [`PARALLEL_MIN`] bytes, hashed as they are written; the rest is hashed
    /// on several threads once written. Sealed: every byte, as it is written.
    hasher: blake3::Hasher,
    written: u64,
}

/// Where a [`BlobWriter`] writes: its temp file, or a sealer onto it.
#[derive(Debug)]
enum BlobOut {
    Plain(fs::File),
    Sealed(Box<seal::Sealer<fs::File>>),
}

impl BlobWriter<'_> {
    /// Append the next chunk.
    pub fn write(&mut self, chunk: &[u8]) -> io::Result<()> {
        use std::io::Write;
        let sealed = match &mut self.out {
            Some(BlobOut::Plain(f)) => {
                f.write_all(chunk)?;
                false
            }
            Some(BlobOut::Sealed(s)) => {
                s.write(chunk)?;
                true
            }
            None => return Err(io::Error::other("blob already finished")),
        };
        let room = if sealed {
            usize::MAX
        } else {
            usize::try_from(PARALLEL_MIN.saturating_sub(self.written)).unwrap_or(usize::MAX)
        };
        let head = &chunk[..room.min(chunk.len())];
        self.hasher.update(head);
        self.written += chunk.len() as u64;
        self.store.moved(chunk.len() as u64, head.len() as u64);
        Ok(())
    }

    /// Store the blob if its digest is the expected one; otherwise `InvalidData` and nothing is
    /// stored.
    pub fn finish(mut self) -> io::Result<()> {
        use blake3::hazmat::HasherExt;
        self.done = true;
        let sealed = matches!(self.out, Some(BlobOut::Sealed(_)));
        let got = if sealed || self.written <= PARALLEL_MIN {
            crate::mark::digest(&self.hasher)
        } else {
            let head = self.hasher.finalize_non_root();
            self.store.moved(0, self.written - PARALLEL_MIN);
            hash_file_after(&self.tmp, PARALLEL_MIN, &head)?
        };
        if got != self.expected {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "blob digest mismatch: expected {}, got {}",
                    hex(&self.expected),
                    hex(&got)
                ),
            ));
        }
        let (len, sealed) = match self.out.take() {
            Some(BlobOut::Plain(f)) => (f.metadata()?.len(), false),
            Some(BlobOut::Sealed(s)) => (s.finish(&self.expected)?.1, true),
            None => return Err(io::Error::other("blob already finished")),
        };
        self.store
            .install_blob(&self.tmp, &self.expected, len, sealed)?;
        Ok(())
    }
}

impl Drop for BlobWriter<'_> {
    fn drop(&mut self) {
        let keep = match (self.done, self.size, self.out.take()) {
            (false, Some(size), Some(out)) if self.written >= PARTIAL_STEP => {
                let sealed = matches!(out, BlobOut::Sealed(_));
                drop(out);
                Some((self.store).partial_path(&self.expected, size, sealed, self.sender))
            }
            _ => None,
        };
        if let Some(partial) = keep
            && crate::sys::fs::rename(&self.tmp, &partial).is_ok()
        {
            self.store.trim_partials();
            return;
        }
        // The temp name goes whether or not `finish` linked it into place.
        let _ = crate::sys::fs::remove_file(&self.tmp);
    }
}

/// The mode of every blob: read-only, so nothing writes one in place.
pub const BLOB_MODE: u32 = 0o444;

/// `<root>/tmp` files older than this are a crashed daemon's: removed at open.
pub const TMP_MAX_AGE: Duration = Duration::from_secs(3600);

/// The scrubber's cursor file in a store.
pub const SCRUB_CURSOR: &str = "scrub.cursor";

/// Entries an eviction pass deletes between two measurements.
pub const EVICT_BATCH: usize = 64;

/// Eviction holds the protected segment (entries hit since they were put) to this share of
/// what it leaves, in percent, moving its least recently used entries back to probation.
pub const PROTECTED_PERCENT: u64 = 80;

/// An entry file modified this long after it was made was hit since it was put (a hit sets
/// its modification time): the walk at open counts it protected.
pub const HIT_AFTER: Duration = Duration::from_secs(60);

/// Whether an entry file (metadata `m`) was hit since it was put: modified [`HIT_AFTER`] or
/// more after it was made. `false` where the file system keeps no birth time.
fn hit_since_put(m: &fs::Metadata) -> bool {
    m.created()
        .is_ok_and(|born| mtime(m).duration_since(born).is_ok_and(|d| d >= HIT_AFTER))
}

/// Eviction keeps an entry whose own blobs have less than this share of their bytes, in
/// percent, unshared: deleting it would free almost nothing.
pub const KEEP_SHARED_PERCENT: u64 = 10;

/// What a batch of an eviction pass deleted: `bytes` by the index's count, of which `private`
/// were not shared with any other file (clones in target dirs, hard links): what deleting them
/// really freed, whatever else writes to the volume meanwhile. `None` where that can't be told.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Batch {
    pub bytes: u64,
    pub private: Option<u64>,
}

/// The bytes deleting `p` would free: those of its blocks no other file shares (APFS's
/// `ATTR_CMNEXT_PRIVATESIZE`; 0 for a file with other hard links). `None` if unknown.
pub fn private_bytes(p: &Path) -> Option<u64> {
    private_bytes_of(p, &fs::symlink_metadata(p).ok()?)
}

/// [`private_bytes`] of `p`, its metadata `m` read already.
pub fn private_bytes_of(p: &Path, m: &fs::Metadata) -> Option<u64> {
    if !m.is_file() {
        return None;
    }
    if crate::sys::fs::stat_of(p, m).ok()?.nlink > 1 {
        return Some(0);
    }
    unshared_bytes_of(p, m)
}

/// The bytes of file `p` (metadata `m`) whose blocks no clone shares, whatever its hard links:
/// APFS's `ATTR_CMNEXT_PRIVATESIZE`. `None` if unknown.
#[cfg(target_os = "macos")]
pub fn unshared_bytes_of(p: &Path, m: &fs::Metadata) -> Option<u64> {
    use crate::sys::fs::OsStrExt;
    const ATTR_CMN_RETURNED_ATTRS: u32 = 0x8000_0000;
    const ATTR_CMNEXT_PRIVATESIZE: u32 = 0x0000_0008;
    const FSOPT_NOFOLLOW: u32 = 0x1;
    const FSOPT_ATTR_CMN_EXTENDED: u32 = 0x20;
    #[repr(C, packed(4))]
    struct Reply {
        len: u32,
        returned: [u32; 5],
        private: i64,
    }
    if !m.is_file() {
        return None;
    }
    let c = std::ffi::CString::new(p.as_os_str().as_bytes()).ok()?;
    let mut req = libc::attrlist {
        bitmapcount: libc::ATTR_BIT_MAP_COUNT,
        reserved: 0,
        commonattr: ATTR_CMN_RETURNED_ATTRS,
        volattr: 0,
        dirattr: 0,
        fileattr: 0,
        forkattr: ATTR_CMNEXT_PRIVATESIZE,
    };
    // SAFETY: all-zero is a valid Reply.
    let mut reply: Reply = unsafe { std::mem::zeroed() };
    // SAFETY: the path is NUL-terminated; getattrlist writes at most size_of::<Reply>() bytes.
    let rc = unsafe {
        libc::getattrlist(
            c.as_ptr(),
            (&mut req as *mut libc::attrlist).cast(),
            (&mut reply as *mut Reply).cast(),
            std::mem::size_of::<Reply>(),
            FSOPT_NOFOLLOW | FSOPT_ATTR_CMN_EXTENDED,
        )
    };
    let returned = reply.returned;
    if rc != 0 || returned[4] & ATTR_CMNEXT_PRIVATESIZE == 0 {
        return None;
    }
    u64::try_from(reply.private).ok()
}

/// [`unshared_bytes_of`] on Linux: the bytes of its extents no reflink shares, on a file
/// system that has them ([`crate::sys::fs::unshared_bytes`]).
#[cfg(target_os = "linux")]
pub fn unshared_bytes_of(p: &Path, m: &fs::Metadata) -> Option<u64> {
    if !m.is_file() {
        return None;
    }
    crate::sys::fs::unshared_bytes(p, m)
}

/// [`unshared_bytes_of`] on Windows: the bytes of its clusters no ReFS block clone shares
/// ([`crate::sys::fs::unshared_bytes`]).
#[cfg(windows)]
pub fn unshared_bytes_of(p: &Path, m: &fs::Metadata) -> Option<u64> {
    if !m.is_file() {
        return None;
    }
    let st = crate::sys::fs::stat_of(p, m).ok()?;
    crate::sys::fs::unshared_bytes(p, st.dev)
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// Where the scrubber is in a store: blobs after `after`, in digest order (from the first when
/// `None`). Kept in `<root>/scrub.cursor`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ScrubCursor {
    pub after: Option<Digest>,
}

/// What one [`Store::scrub_step`] did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ScrubReport {
    /// Blobs re-hashed, and their bytes.
    pub blobs: u32,
    pub bytes: u64,
    /// Blobs whose bytes didn't match their name (removed, with their entries).
    pub corrupt: u32,
    /// The step reached the last blob: the next starts a new pass.
    pub wrapped: bool,
}

/// Refresh a file's mtime (the store's access time). Best effort; the owner needs no write
/// permission.
fn touch(p: &Path) {
    let _ = crate::sys::fs::touch(p);
}

/// A digest from its lowercase hex spelling.
fn parse_hex(s: &str) -> Option<Digest> {
    if s.len() != 64 {
        return None;
    }
    let mut d = [0u8; 32];
    for (i, b) in d.iter_mut().enumerate() {
        *b = u8::from_str_radix(s.get(2 * i..2 * i + 2)?, 16).ok()?;
    }
    Some(d)
}

fn list_files(dir: &Path) -> Vec<PathBuf> {
    list_files_by(dir, &|d| fs::read_dir(d))
}

/// Every file under `dir`, its dirs listed with `list`; one that can't be is passed over.
fn list_files_by(dir: &Path, list: &dyn Fn(&Path) -> io::Result<fs::ReadDir>) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(rd) = list(dir) else {
        return out;
    };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            out.extend(list_files_by(&p, list));
        } else {
            out.push(p);
        }
    }
    out
}

/// Whether `e` says macOS keeps this program from the file's drive or folder (its permission
/// dialog was denied: `EPERM`; the file's own mode gives `EACCES`). Nothing is wrong with the
/// file.
fn kept_from_us(e: &io::Error) -> bool {
    const EPERM: i32 = 1;
    cfg!(target_os = "macos") && e.raw_os_error() == Some(EPERM)
}

/// A file's (inode, size, mtime, ctime), `None` if it can't be stat'ed: a rewrite changes it.
fn file_stamp(p: &Path) -> Option<(u64, u64, i64, i64, i128)> {
    use crate::sys::fs::MetadataExt;
    let m = fs::metadata(p).ok()?;
    let st = crate::sys::fs::stat_of(p, &m).ok()?;
    Some((st.ino, m.len(), m.mtime(), m.mtime_nsec(), st.ctime_ns))
}

/// Long reads report progress this often.
const PROGRESS_EVERY: u64 = 64 << 20;

/// Files at least this long are hashed and scanned on several threads.
#[cfg(not(test))]
const PARALLEL_MIN: u64 = 32 << 20;
#[cfg(test)]
const PARALLEL_MIN: u64 = 64 << 10;
/// Most threads one file's hash or scan uses.
const PARALLEL_MAX: usize = 8;

/// Whether a file of `len` bytes is hashed on several threads.
pub fn hashed_in_parallel(len: u64) -> bool {
    threads_for(len) > 1
}

/// The digest of file `p`'s bytes, on several threads for a large file.
pub fn hash_path(p: &Path) -> io::Result<Digest> {
    hash_file(p, &|| {})
}

/// How many threads a hash or scan of `len` bytes uses: one below [`PARALLEL_MIN`], else up
/// to the cores (at most [`PARALLEL_MAX`]), each with at least half of `PARALLEL_MIN`.
fn threads_for(len: u64) -> usize {
    if len < PARALLEL_MIN {
        return 1;
    }
    let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
    let by_size = usize::try_from(len / (PARALLEL_MIN / 2)).unwrap_or(usize::MAX);
    cores.min(PARALLEL_MAX).min(by_size).max(1)
}

/// Reads `f` from `pos` to `end` with `read_at`: a range of a file shared between threads.
struct RangeReader<'f> {
    f: &'f fs::File,
    pos: u64,
    end: u64,
}

impl Read for RangeReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let want = usize::try_from(self.end - self.pos)
            .unwrap_or(usize::MAX)
            .min(buf.len());
        if want == 0 {
            return Ok(0);
        }
        let n = crate::sys::fs::read_at(self.f, &mut buf[..want], self.pos)?;
        if n == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        self.pos += n as u64;
        Ok(n)
    }
}

/// Feed `r` to `h` to its end, calling `progress` (if any) every [`PROGRESS_EVERY`] bytes.
pub(crate) fn hash_into(
    r: &mut dyn Read,
    h: &mut blake3::Hasher,
    progress: Option<&dyn Fn()>,
) -> io::Result<()> {
    let mut buf = vec![0u8; 1 << 20];
    let mut since = 0u64;
    loop {
        let n = match r.read(&mut buf) {
            Ok(0) => return Ok(()),
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        h.update(&buf[..n]);
        since += n as u64;
        if since >= PROGRESS_EVERY {
            if let Some(p) = progress {
                p();
            }
            since = 0;
        }
    }
}

/// The chaining value of the BLAKE3 subtree of `f` at `off`, `len` bytes, split `depth` more
/// times into halves hashed on threads of their own. `progress` is called on this thread.
fn subtree(
    f: &fs::File,
    off: u64,
    len: u64,
    depth: u32,
    progress: Option<&dyn Fn()>,
) -> io::Result<blake3::hazmat::ChainingValue> {
    use blake3::hazmat::{HasherExt, Mode, left_subtree_len, merge_subtrees_non_root};
    if depth == 0 || len <= 2 * blake3::CHUNK_LEN as u64 {
        let mut h = blake3::Hasher::new();
        h.set_input_offset(off);
        let end = off + len;
        hash_into(&mut RangeReader { f, pos: off, end }, &mut h, progress)?;
        return Ok(h.finalize_non_root());
    }
    let left = left_subtree_len(len);
    std::thread::scope(|s| {
        let right = s.spawn(|| subtree(f, off + left, len - left, depth - 1, None));
        let l = subtree(f, off, left, depth - 1, progress);
        let r = right
            .join()
            .unwrap_or_else(|_| Err(io::Error::other("a hashing thread panicked")));
        Ok(merge_subtrees_non_root(&l?, &r?, Mode::Hash))
    })
}

/// The BLAKE3 hash of the file at `p`, longer than `known` bytes (a power of two times
/// [`blake3::CHUNK_LEN`]), whose first `known` bytes hash to chaining value `head`: the rest is
/// hashed in subtrees on several threads.
fn hash_file_after(
    p: &Path,
    known: u64,
    head: &blake3::hazmat::ChainingValue,
) -> io::Result<Digest> {
    use blake3::hazmat::{Mode, left_subtree_len, merge_subtrees_root_xof};
    let f = fs::File::open(p)?;
    let len = f.metadata()?.len();
    if len <= known {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{} is {len} bytes, not past {known}", p.display()),
        ));
    }
    let depth = threads_for(len).max(2).ilog2();
    let left = left_subtree_len(len);
    let root = std::thread::scope(|s| {
        let right = s.spawn(|| subtree(&f, left, len - left, depth - 1, None));
        let l = subtree_after(&f, left, depth - 1, known, head);
        let r = right
            .join()
            .unwrap_or_else(|_| Err(io::Error::other("a hashing thread panicked")));
        io::Result::Ok(merge_subtrees_root_xof(&l?, &r?, Mode::Hash))
    })?;
    Ok(crate::mark::digest_of(root))
}

/// The chaining value of the BLAKE3 subtree of `f` at offset 0, `len` bytes, whose first
/// `known` bytes hash to chaining value `head`; the rest in subtrees split `depth` more times
/// into halves hashed on threads of their own.
fn subtree_after(
    f: &fs::File,
    len: u64,
    depth: u32,
    known: u64,
    head: &blake3::hazmat::ChainingValue,
) -> io::Result<blake3::hazmat::ChainingValue> {
    use blake3::hazmat::{Mode, left_subtree_len, merge_subtrees_non_root};
    if len <= known {
        return Ok(*head);
    }
    let left = left_subtree_len(len);
    let below = depth.saturating_sub(1);
    std::thread::scope(|s| {
        let right = s.spawn(|| subtree(f, left, len - left, below, None));
        let l = subtree_after(f, left, below, known, head);
        let r = right
            .join()
            .unwrap_or_else(|_| Err(io::Error::other("a hashing thread panicked")));
        Ok(merge_subtrees_non_root(&l?, &r?, Mode::Hash))
    })
}

/// The BLAKE3 hash of the file at `p`; a long one ([`threads_for`]) in subtrees hashed on
/// several threads. `progress` is called at least every 64 MiB this thread hashes.
fn hash_file(p: &Path, progress: &dyn Fn()) -> io::Result<Digest> {
    use blake3::hazmat::{Mode, left_subtree_len, merge_subtrees_root_xof};
    let f = fs::File::open(p)?;
    let len = f.metadata()?.len();
    let threads = threads_for(len);
    if threads > 1 {
        let depth = threads.ilog2();
        let left = left_subtree_len(len);
        let root = std::thread::scope(|s| {
            let right = s.spawn(|| subtree(&f, left, len - left, depth - 1, None));
            let l = subtree(&f, 0, left, depth - 1, Some(progress));
            let r = right
                .join()
                .unwrap_or_else(|_| Err(io::Error::other("a hashing thread panicked")));
            io::Result::Ok(merge_subtrees_root_xof(&l?, &r?, Mode::Hash))
        })?;
        return Ok(crate::mark::digest_of(root));
    }
    hash_reader(f, progress)
}

/// The digest of what `f` reads, calling `progress` every 64 MiB.
fn hash_reader(mut f: impl Read, progress: &dyn Fn()) -> io::Result<Digest> {
    let mut h = blake3::Hasher::new();
    let mut buf = vec![0u8; 1 << 20];
    let mut since = 0u64;
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
        since += n as u64;
        if since >= PROGRESS_EVERY {
            progress();
            since = 0;
        }
    }
    Ok(crate::mark::digest(&h))
}

#[cfg(test)]
thread_local! {
    /// Tests: run once by [`Store::get`] on this thread, between its first check of an entry's
    /// blobs and the check under the index lock.
    static BEFORE_GET_RECHECK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
    /// Tests: run once by [`Store::move_file`] on this thread, between its read of an entry or
    /// manifest and the index lock.
    static BEFORE_MOVE: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
    /// Tests: clones fail on this thread, so the plain-copy fallback runs.
    static NO_CLONES: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Tests: a filesystem without hard links, on this thread.
    static NO_LINKS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Tests: every destination is on another device than the store, on this thread.
    static ACROSS_DEVICES: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether a restore from `src` to `dst` goes to another drive (a plain copy on the
/// store's own drive, a filesystem without clones, is no copy between drives).
fn across_devices(src: &Path, dst: &Path) -> bool {
    #[cfg(test)]
    if ACROSS_DEVICES.with(|c| c.get()) {
        return true;
    }
    !same_device(src, dst.parent().unwrap_or(dst))
}

/// [`clone_raw`] to store temp file `tmp`, its mtime then set to now (a clone keeps its
/// source's): [`Store::clean_tmp`], in any daemon sharing the store, dates temp files by it.
fn clone_tmp(src: &Path, tmp: &Path) -> io::Result<()> {
    clone_raw(src, tmp)?;
    touch(tmp);
    Ok(())
}

/// `fs::hard_link`, except on a test thread that turned links off.
fn hard_link(src: &Path, dst: &Path) -> io::Result<()> {
    #[cfg(test)]
    if NO_LINKS.with(|c| c.get()) {
        return Err(io::ErrorKind::Unsupported.into());
    }
    fs::hard_link(src, dst)
}

/// [`crate::fsutil::clone_file_raw`], except on a test thread that turned clones off.
fn clone_raw(src: &Path, dst: &Path) -> io::Result<()> {
    #[cfg(test)]
    if NO_CLONES.with(|c| c.get()) {
        fs::metadata(src)?;
        return Err(io::Error::from(io::ErrorKind::Unsupported));
    }
    crate::fsutil::clone_file_raw(src, dst)
}

/// Copy-on-write clone `src` to a new file `dst` (falling back to a plain copy).
pub fn clone_file(src: &Path, dst: &Path) -> io::Result<()> {
    clone_file_with_progress(src, dst, &|| {})
}

/// [`clone_file`], calling `progress` at least every 64 MiB of a plain copy.
pub fn clone_file_with_progress(src: &Path, dst: &Path, progress: &dyn Fn()) -> io::Result<()> {
    clone_or_copy(src, dst, progress).map(|_| ())
}

/// [`clone_file_with_progress`], returning the digest of what a plain copy copied (`None` for a
/// clone, which reads nothing).
fn clone_or_copy(src: &Path, dst: &Path, progress: &dyn Fn()) -> io::Result<Option<Digest>> {
    match clone_raw(src, dst) {
        Ok(()) => return Ok(None),
        // No source: a plain copy can't do better.
        Err(e) if e.kind() == io::ErrorKind::NotFound && !src.exists() => return Err(e),
        Err(_) => {}
    }
    copy_with_progress(src, dst, PROGRESS_EVERY, progress).map(|(d, _, _)| Some(d))
}

/// Plain copy of `src` to a new file `dst` (mode included), calling `progress` every `every`
/// bytes. Returns the digest of the bytes copied and the metadata of the file they came from.
fn copy_with_progress(
    src: &Path,
    dst: &Path,
    every: u64,
    progress: &dyn Fn(),
) -> io::Result<(Digest, fs::Metadata, Seen)> {
    let from = fs::File::open(src)?;
    copy_into(from, fs::File::create(dst)?, every, progress)
}

/// [`copy_with_progress`] to a file created only where none is (`AlreadyExists` if `dst` is
/// there).
fn copy_new(
    src: &Path,
    dst: &Path,
    every: u64,
    progress: &dyn Fn(),
) -> io::Result<(Digest, fs::Metadata, Seen)> {
    let from = fs::File::open(src)?;
    let to = fs::File::options().write(true).create_new(true).open(dst)?;
    copy_into(from, to, every, progress)
}

/// Copy what `from` reads into `to`, calling `progress` every 64 MiB.
fn copy_plain(from: impl Read, to: fs::File, progress: &dyn Fn()) -> io::Result<()> {
    copy_hashed(from, to, progress).map(|_| ())
}

/// Copy what `from` reads into `to`, calling `progress` every 64 MiB. Returns the digest and
/// length of what was copied.
fn copy_hashed(
    mut from: impl Read,
    mut to: fs::File,
    progress: &dyn Fn(),
) -> io::Result<(Digest, u64)> {
    use std::io::Write;
    let mut h = blake3::Hasher::new();
    let mut buf = vec![0u8; seal::CHUNK];
    let (mut len, mut since) = (0u64, 0u64);
    loop {
        let n = match from.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        to.write_all(&buf[..n])?;
        h.update(&buf[..n]);
        len += n as u64;
        since += n as u64;
        if since >= PROGRESS_EVERY {
            progress();
            since = 0;
        }
    }
    Ok((crate::mark::digest(&h), len))
}

/// Copy `from` into `to` (mode included), as [`copy_with_progress`] says.
fn copy_into(
    mut from: fs::File,
    mut to: fs::File,
    every: u64,
    progress: &dyn Fn(),
) -> io::Result<(Digest, fs::Metadata, Seen)> {
    use std::io::Write;
    let mut h = blake3::Hasher::new();
    let mut buf = vec![0u8; (1 << 20).min(every.max(1) as usize)];
    let mut since = 0u64;
    loop {
        let n = match from.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        to.write_all(&buf[..n])?;
        h.update(&buf[..n]);
        since += n as u64;
        if since >= every {
            progress();
            since = 0;
        }
    }
    let md = from.metadata()?;
    to.set_permissions(md.permissions())?;
    let seen = seen_file(&from);
    Ok((crate::mark::digest(&h), md, seen))
}

/// The file a blob was read from, as [`Store::drop_corrupt`] tells it: its identity and size;
/// `None` if that can't be read.
type Seen = Option<((u64, u64), u64)>;

/// [`Seen`] of the open file `f`.
fn seen_file(f: &fs::File) -> Seen {
    let len = f.metadata().ok()?.len();
    Some((crate::sys::fs::fstat(f).ok()?.id(), len))
}

/// [`Seen`] of the file at `p`, whose metadata `m` was just read.
fn seen_of(p: &Path, m: &fs::Metadata) -> Seen {
    Some((crate::sys::fs::stat_of(p, m).ok()?.id(), m.len()))
}

/// [`Seen`] of the file at `p` now.
fn seen_path(p: &Path) -> Seen {
    seen_of(p, &fs::metadata(p).ok()?)
}

#[cfg(not(test))]
const SCAN_CHUNK: usize = 1 << 20;
#[cfg(test)]
const SCAN_CHUNK: usize = 16;

/// Where any of `needles` (paths, as bytes) occurs in the file at `path`. In a Mach-O file, and
/// in the Mach-O members of an `ar` archive (an rlib), an occurrence inside an `N_OSO` string
/// is a debug-map entry. Anything else binds: ELF has no debug map, and in any other file an
/// occurrence is all the streaming scan can see. Empty and duplicate needles are ignored.
pub fn classify(path: &Path, needles: &[Vec<u8>]) -> io::Result<Occurrence> {
    classify_with_progress(path, needles, &|| {})
}

/// [`classify`], calling `progress` at least every 64 MiB read.
pub fn classify_with_progress(
    path: &Path,
    needles: &[Vec<u8>],
    progress: &dyn Fn(),
) -> io::Result<Occurrence> {
    let f = fs::File::open(path)?;
    let len = f.metadata()?.len();
    let maps = debug_map_ranges(path);
    let threads = threads_for(len);
    if threads <= 1 {
        return scan_chunked(&mut &f, 0, needles, &maps, SCAN_CHUNK, progress);
    }
    // Each thread scans its share and the bytes an occurrence starting there may run into.
    let longest = needles.iter().map(Vec::len).max().unwrap_or(0) as u64;
    let share = len.div_ceil(threads as u64);
    let verdicts = std::thread::scope(|s| {
        let scan = |i: u64, progress: &dyn Fn()| {
            let start = i * share;
            let end = (start + share + longest.saturating_sub(1)).min(len);
            let mut r = RangeReader {
                f: &f,
                pos: start,
                end,
            };
            scan_chunked(&mut r, start, needles, &maps, SCAN_CHUNK, progress)
        };
        let others: Vec<_> = (1..threads as u64)
            .map(|i| s.spawn(move || scan(i, &|| {})))
            .collect();
        let mut all = vec![scan(0, progress)];
        for t in others {
            all.push(
                t.join()
                    .unwrap_or_else(|_| Err(io::Error::other("a scanning thread panicked"))),
            );
        }
        all
    });
    let mut out = Occurrence::None;
    for v in verdicts {
        match v? {
            Occurrence::Bound => return Ok(Occurrence::Bound),
            Occurrence::DebugMapOnly => out = Occurrence::DebugMapOnly,
            Occurrence::None => {}
        }
    }
    Ok(out)
}

/// File offsets of the `N_OSO` strings in the Mach-O file at `path`, or in the Mach-O members
/// of the `ar` archive there, sorted. Empty for anything else, and for what `object` can't
/// parse (whose occurrences then all bind).
fn debug_map_ranges(path: &Path) -> Vec<Range<u64>> {
    let Ok(f) = fs::File::open(path) else {
        return Vec::new();
    };
    let cache = ReadCache::new(f);
    let mut out = Vec::new();
    match FileKind::parse(&cache) {
        Ok(FileKind::Archive) => {
            if let Ok(ar) = ArchiveFile::parse(&cache) {
                for member in ar.members().flatten() {
                    let (offset, size) = member.file_range();
                    let _ = oso_ranges(cache.range(offset, size), offset, &mut out);
                }
            }
        }
        Ok(_) => {
            let _ = oso_ranges(&cache, 0, &mut out);
        }
        Err(_) => {}
    }
    out.sort_by_key(|r| (r.start, r.end));
    out.dedup();
    out
}

/// Push the `N_OSO` string ranges of `data` (at file offset `base`) if it is a Mach-O file.
fn oso_ranges<'d, R: ReadRef<'d>>(
    data: R,
    base: u64,
    out: &mut Vec<Range<u64>>,
) -> object::Result<()> {
    match FileKind::parse(data)? {
        FileKind::MachO64 => macho_oso_ranges::<MachHeader64<Endianness>, R>(data, base, out),
        FileKind::MachO32 => macho_oso_ranges::<MachHeader32<Endianness>, R>(data, base, out),
        _ => Ok(()),
    }
}

fn macho_oso_ranges<'d, Mach: MachHeader<Endian = Endianness>, R: ReadRef<'d>>(
    data: R,
    base: u64,
    out: &mut Vec<Range<u64>>,
) -> object::Result<()> {
    let header = Mach::parse(data, 0)?;
    let endian = header.endian()?;
    let mut commands = header.load_commands(endian, data, 0)?;
    while let Some(command) = commands.next()? {
        let Some(symtab) = command.symtab()? else {
            continue;
        };
        let symbols = symtab.symbols::<Mach, R>(endian, data)?;
        let strings = symbols.strings();
        let stroff = u64::from(symtab.stroff.get(endian));
        for nlist in symbols.iter() {
            if nlist.n_type() != object::macho::N_OSO {
                continue;
            }
            let strx = nlist.n_strx(endian);
            if let Ok(s) = strings.get(strx) {
                let start = base + stroff + u64::from(strx);
                out.push(start..start + s.len() as u64);
            }
        }
    }
    Ok(())
}

/// True if `start..end` lies inside one of `maps` (sorted, no two the same).
fn inside(maps: &[Range<u64>], start: u64, end: u64) -> bool {
    let after = maps.partition_point(|r| r.start <= start);
    maps[..after].iter().rev().any(|r| end <= r.end)
}

/// Stream `f` (the file from offset `base`) for `needles`, `chunk` bytes at a time:
/// [`Occurrence::Bound`] at the first occurrence outside `maps` (file offsets of debug-map
/// strings).
fn scan_chunked(
    f: &mut impl Read,
    base: u64,
    needles: &[Vec<u8>],
    maps: &[Range<u64>],
    chunk: usize,
    progress: &dyn Fn(),
) -> io::Result<Occurrence> {
    let mut ns: Vec<&[u8]> = Vec::new();
    for n in needles {
        if !n.is_empty() && !ns.contains(&n.as_slice()) {
            ns.push(n);
        }
    }
    let Some(longest) = ns.iter().map(|n| n.len()).max() else {
        return Ok(Occurrence::None);
    };
    // A substring search (GB/s) for each, not a compare at every offset; for many (the packed
    // forms of paths in bitcode, [`crate::bitscan`]) one search for all.
    let all = (ns.len() > 12)
        .then(|| aho_corasick::AhoCorasick::new(&ns))
        .transpose()
        .map_err(io::Error::other)?;
    let finders: Vec<memchr::memmem::Finder> = match all {
        Some(_) => Vec::new(),
        None => ns.iter().map(memchr::memmem::Finder::new).collect(),
    };
    let mut found = false;
    // `buf` holds the file from offset `base`: each fill appends a chunk and keeps the last
    // `longest - 1` bytes of the one before, so an occurrence across the boundary is seen.
    // One wholly inside the kept bytes is seen twice, with the same verdict.
    let mut buf: Vec<u8> = Vec::new();
    let mut base = base;
    let mut since = 0u64;
    loop {
        let old = buf.len();
        buf.resize(old + chunk, 0);
        let n = loop {
            match f.read(&mut buf[old..]) {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                r => break r?,
            }
        };
        buf.truncate(old + n);
        since += n as u64;
        if since >= PROGRESS_EVERY {
            progress();
            since = 0;
        }
        let one =
            (finders.iter()).flat_map(|f| f.find_iter(&buf).map(|i| (i, i + f.needle().len())));
        let many = (all.iter())
            .flat_map(|a| a.find_overlapping_iter(&buf))
            .map(|m| (m.start(), m.end()));
        for (start, end) in one.chain(many) {
            if !inside(maps, base + start as u64, base + end as u64) {
                return Ok(Occurrence::Bound);
            }
            found = true;
        }
        if n == 0 {
            break;
        }
        let cut = buf.len().saturating_sub(longest - 1);
        buf.drain(..cut);
        base += cut as u64;
    }
    Ok(if found {
        Occurrence::DebugMapOnly
    } else {
        Occurrence::None
    })
}

/// The device (st_dev) of `p`, or of its nearest existing ancestor if it doesn't exist yet.
pub fn device_of(p: &Path) -> Option<u64> {
    p.ancestors().find_map(|q| crate::sys::fs::device(q).ok())
}

/// True if `a` and `b` are on the same device (st_dev). Missing paths use their nearest existing
/// ancestor; if none exists the answer is false.
pub fn same_device(a: &Path, b: &Path) -> bool {
    match (device_of(a), device_of(b)) {
        (Some(x), Some(y)) => x == y,
        _ => false,
    }
}

/// Mount point of the filesystem containing `p`.
#[cfg(target_os = "macos")]
pub fn mount_point(p: &Path) -> Option<PathBuf> {
    use crate::sys::fs::{OsStrExt, OsStringExt};
    use std::ffi::{CStr, CString};
    let c = CString::new(p.as_os_str().as_bytes()).ok()?;
    // SAFETY: zeroed statfs is a valid out-parameter; c is NUL-terminated.
    let mut st: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statfs(c.as_ptr(), &mut st) } != 0 {
        return None;
    }
    // SAFETY: f_mntonname is a NUL-terminated C string filled by the kernel.
    let name = unsafe { CStr::from_ptr(st.f_mntonname.as_ptr()) };
    Some(PathBuf::from(std::ffi::OsString::from_vec(
        name.to_bytes().to_vec(),
    )))
}

/// Mount point of the filesystem containing `p`: walk up while st_dev is unchanged.
#[cfg(not(target_os = "macos"))]
pub fn mount_point(p: &Path) -> Option<PathBuf> {
    let mut cur = crate::sys::fs::simplified(&p.canonicalize().ok()?);
    let dev = crate::sys::fs::device(&cur).ok()?;
    while let Some(parent) = cur.parent() {
        match crate::sys::fs::device(parent) {
            Ok(d) if d == dev => cur = parent.to_path_buf(),
            _ => break,
        }
    }
    Some(cur)
}

/// The per-volume store of the volume mounted at `mount` (`per_volume_stores`).
pub fn per_volume_root(mount: &Path) -> PathBuf {
    mount.join(".mmrc-store")
}

/// True if `d` is (or can be created as, mode 0700) a writable directory.
fn writable_dir(d: &Path) -> bool {
    if !d.is_dir() && make_private_dir(d).is_err() {
        return false;
    }
    let probe = d.join(format!(".probe-{}", std::process::id()));
    let ok = fs::write(&probe, b"").is_ok();
    let _ = crate::sys::fs::remove_file(&probe);
    ok
}

/// Pick the store root for a target dir, given how to read a path's device and mount point:
/// - the default root when on the same device (so restores are clones);
/// - else the `[[store]]` root of the target dir's mount point, if `overrides` has one;
/// - else, if `per_volume` (`per_volume_stores`), `<mount point>/.mmrc-store` when it is
///   (or can be created as) a writable directory;
/// - else the default root, and restores are plain copies.
pub fn choose_store_root(
    target_dir: &Path,
    default_root: &Path,
    overrides: &[(PathBuf, PathBuf)],
    per_volume: bool,
    device: &dyn Fn(&Path) -> Option<u64>,
    mount: &dyn Fn(&Path) -> Option<PathBuf>,
) -> PathBuf {
    let dev = device(target_dir);
    if dev.is_some() && dev == device(default_root) {
        return default_root.to_path_buf();
    }
    if overrides.is_empty() && !per_volume {
        return default_root.to_path_buf();
    }
    let Some(mp) = mount(target_dir) else {
        return default_root.to_path_buf();
    };
    if let Some((_, root)) = overrides.iter().find(|(m, _)| *m == mp) {
        return root.clone();
    }
    let cand = per_volume_root(&mp);
    if per_volume && writable_dir(&cand) {
        cand
    } else {
        default_root.to_path_buf()
    }
}

/// [`choose_store_root`] on the real filesystem, without per-volume stores.
pub fn store_root_for(
    target_dir: &Path,
    default_root: &Path,
    overrides: &[(PathBuf, PathBuf)],
) -> PathBuf {
    choose_store_root(
        target_dir,
        default_root,
        overrides,
        false,
        &device_of,
        &mount_point,
    )
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;

    /// A blob whose file runs as a program is stored again: the running one gives its place to
    /// the new one, and goes once it has ended.
    #[test]
    fn a_running_blob_is_replaced() {
        let td = tempfile::tempdir().unwrap();
        let s = Store::open(&td.path().join("store"), u64::MAX).unwrap();
        let src = td.path().join("src.exe");
        fs::copy(std::env::var_os("ComSpec").unwrap(), &src).unwrap();
        let d = s.put_blob(&src).unwrap();
        let blob = s.blob_file_for_tests(&d);
        let program = td.path().join("run.exe");
        fs::hard_link(&blob, &program).unwrap();
        // Waits for its input.
        let mut running = std::process::Command::new(&program)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        assert_eq!(s.put_blob(&src).unwrap(), d);
        let id = |p: &Path| crate::sys::fs::file_id(p).unwrap();
        assert_ne!(id(&blob), id(&program), "a file of its own");
        assert!(s.has_blob_sized(&d, fs::metadata(&src).unwrap().len()));
        running.kill().unwrap();
        running.wait().unwrap();
        crate::sys::fs::remove_file(&program).unwrap();
        s.clean_tmp(Duration::ZERO).unwrap();
        assert_eq!(
            fs::read_dir(td.path().join("store/tmp")).unwrap().count(),
            0
        );
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::sys::fs::PermissionsExt;
    use std::time::Duration;

    /// Run `f` with clones failing on this thread (the plain-copy paths).
    fn without_clones<T>(f: impl FnOnce() -> T) -> T {
        NO_CLONES.with(|c| c.set(true));
        let r = f();
        NO_CLONES.with(|c| c.set(false));
        r
    }

    /// `f` on this thread with every path taken to be on another device than the store.
    fn across_devices<T>(f: impl FnOnce() -> T) -> T {
        ACROSS_DEVICES.with(|c| c.set(true));
        let r = f();
        ACROSS_DEVICES.with(|c| c.set(false));
        r
    }

    fn store(cap: u64) -> (tempfile::TempDir, Store) {
        let td = tempfile::tempdir().unwrap();
        let s = Store::open(&td.path().join("s"), cap).unwrap();
        (td, s)
    }

    /// `f` on this thread as on a filesystem without hard links.
    fn without_links<T>(f: impl FnOnce() -> T) -> T {
        NO_LINKS.with(|c| c.set(true));
        let r = f();
        NO_LINKS.with(|c| c.set(false));
        r
    }

    /// `s` holding entry `k` of one output of `len` bytes, nothing sharing its blob's blocks.
    fn put_output(s: &Store, td: &Path, k: u8, len: usize) -> Digest {
        let src = td.join("output");
        fs::write(&src, vec![k; len]).unwrap();
        let d = s.put_blob(&src).unwrap();
        s.put(&[k; 32], &entry(s, vec![("o".into(), d, false)]))
            .unwrap();
        fs::remove_file(&src).unwrap();
        d
    }

    /// An older build of a unit goes; the newest stays, and so do other units, whatever they are
    /// split into, and outputs without cargo's hash.
    #[test]
    fn older_builds_of_a_unit_go() {
        let (td, s) = store(u64::MAX);
        let put = |k: u8, paths: &[&str]| {
            let src = td.path().join("output");
            fs::write(&src, vec![k; 1000]).unwrap();
            let d = s.put_blob(&src).unwrap();
            let outs = paths.iter().map(|p| (p.to_string(), d, false)).collect();
            let e = entry(&s, outs);
            s.put(&[k; 32], &e).unwrap();
            s.claim(&[k; 32], &e, td.path());
            std::thread::sleep(Duration::from_millis(20));
            d
        };
        let (lib, other) = (
            "@T@/debug/deps/libx-00000000000000a1.rlib",
            "@T@/debug/deps/libx-00000000000000a2.rlib",
        );
        let object = "@T@/debug/deps/x-00000000000000a1.x.cgu.0.rcgu.o";
        let old = put(1, &[lib, object]);
        let new = put(2, &[lib]);
        let kept = [put(3, &[other]), put(4, &["o"]), put(5, &["o"])];
        for indexed_again in [false, true] {
            if indexed_again {
                s.recount();
            }
            let (n, bytes) = s.drop_superseded();
            assert_eq!(n, u64::from(!indexed_again));
            assert_eq!(bytes >= 1000, !indexed_again);
            assert!(!s.has_blob(&old) && s.get(&[1; 32]).is_none());
            assert!(s.has_blob(&new));
            assert!(kept.iter().all(|d| s.has_blob(d)));
        }
    }

    /// Out of file descriptors, the walk waits for them: an entry it left out would make its
    /// blobs look unused.
    #[test]
    fn a_walk_short_of_descriptors_leaves_nothing_out() {
        let (td, s) = store(u64::MAX);
        let d = put_output(&s, td.path(), 1, 1000);
        let bytes = s.bytes();
        for short in 1..5 {
            s.shared.short.store(short, Ordering::Relaxed);
            s.recount();
            s.evict_for(None, 0).unwrap();
            assert_eq!(s.bytes(), bytes, "{short} failed reads");
            assert!(s.has_blob(&d), "{short} failed reads");
        }
    }

    /// A pass while the store's drive is unplugged takes nothing out of the index.
    #[test]
    fn eviction_without_the_drive_forgets_nothing() {
        let (td, s) = store(u64::MAX);
        put_output(&s, td.path(), 1, 1000);
        s.recount();
        let bytes = s.bytes();
        let away = td.path().join("away");
        fs::rename(s.root(), &away).unwrap();
        s.evict_to(|_| 0).unwrap();
        fs::rename(&away, s.root()).unwrap();
        assert_eq!(s.bytes(), bytes);
        assert!(s.get(&[1; 32]).is_some());
        // Back, it is evicted as ever.
        s.evict_to(|_| 0).unwrap();
        assert_eq!(s.bytes(), 0);
    }

    /// A pass measures the blobs only when it takes that to tell what is owed.
    #[test]
    fn passes_measure_blobs_only_when_needed() {
        let (td, s) = store(u64::MAX);
        let out = td.path().join("out");
        fs::write(&out, vec![1u8; 1 << 20]).unwrap();
        let d = s.put_blob(&out).unwrap();
        s.put(&[1; 32], &entry(&s, vec![("o".into(), d, false)]))
            .unwrap();
        s.recount();
        let measured = || s.measures.swap(0, Ordering::Relaxed);
        measured();
        s.evict_to(|_| 2 << 20).unwrap();
        assert_eq!(measured(), 0, "under its limit whole");
        if private_bytes(&s.blob_path(&d)).is_none_or(|n| n > 0) {
            // No clones here.
            return;
        }
        s.evict_to(|_| 1 << 19).unwrap();
        assert_eq!(measured(), 1, "never measured");
        s.evict_to(|_| 1 << 19).unwrap();
        assert_eq!(measured(), 0, "under its limit by what was measured lately");
        assert!(s.has_blob(&d));
        fs::remove_file(&out).unwrap();
        *lock(&s.measured) = Instant::now().checked_sub(MEASURE_EVERY);
        s.evict_to(|_| 1 << 19).unwrap();
        assert!(!s.has_blob(&d), "its blocks are the store's alone now");
    }

    /// After a pass the store rests in proportion to what the pass took.
    #[test]
    fn a_store_rests_after_a_pass() {
        let (_td, s) = store(u64::MAX);
        assert!(!s.resting());
        assert!(s.begin_eviction());
        std::thread::sleep(Duration::from_millis(50));
        s.end_eviction();
        assert!(s.resting());
        lock(&s.pass_times).1 = Some(Instant::now());
        assert!(!s.resting());
    }

    /// A blob written shortly before the system stopped whose bytes were lost, its size right,
    /// is not restored: it goes, with its entry. A whole one is hashed once.
    #[test]
    fn blobs_a_power_cut_may_have_torn_are_hashed_first() {
        let (td, s) = store(u64::MAX);
        let (torn, whole) = (
            put_output(&s, td.path(), 1, 5000),
            put_output(&s, td.path(), 2, 5000),
        );
        let root = s.root().to_path_buf();
        let reopen = || Store::open(&root, u64::MAX).unwrap();
        let dst = td.path().join("dst");
        let restore = |s: &Store, d: &Digest| {
            let before = s.bytes_moved().1;
            s.restore_blob(d, &dst, false)?;
            io::Result::Ok(s.bytes_moved().1 - before)
        };
        // The same boot: nothing is unsure.
        assert!(reopen().unsure.is_none());
        let p = s.blob_path(&torn);
        crate::sys::fs::set_mode(&p, 0o644).unwrap();
        fs::write(&p, vec![0u8; 5000]).unwrap();
        crate::sys::fs::set_mode(&p, BLOB_MODE).unwrap();
        fs::write(root.join(BOOT_FILE), "an-earlier-boot").unwrap();
        let s = reopen();
        assert!(s.unsure.is_some());
        while !s.indexed() {
            std::thread::sleep(Duration::from_millis(5));
        }
        let e = restore(&s, &torn).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData);
        assert!(s.get(&[1; 32]).is_none());
        // A copy (no clones on this filesystem) hashes what it copies, every time.
        let first = restore(&s, &whole).unwrap();
        assert!(s.get(&[2; 32]).is_some());
        let later = restore(&s, &whole).unwrap();
        assert_eq!(first, later + 5000, "hashed once");
        // Another daemon in this boot is as careful.
        assert!(reopen().unsure.is_some());
    }

    /// Make blob `d`'s bytes zeros, its size kept.
    fn tear(s: &Store, d: &Digest) {
        let p = s.blob_path(d);
        let len = fs::metadata(&p).unwrap().len();
        crate::sys::fs::set_mode(&p, 0o644).unwrap();
        fs::write(&p, vec![0u8; len as usize]).unwrap();
        crate::sys::fs::set_mode(&p, BLOB_MODE).unwrap();
    }

    /// A torn blob nobody asked for in the boot after the power cut is hashed first in the
    /// boots after that one too.
    #[test]
    fn torn_blobs_stay_unsure_over_later_boots() {
        let (td, s) = store(u64::MAX);
        let torn = put_output(&s, td.path(), 1, 5000);
        let root = s.root().to_path_buf();
        tear(&s, &torn);
        fs::write(root.join(BOOT_FILE), "an-earlier-boot").unwrap();
        drop(s);
        drop(Store::open(&root, u64::MAX).unwrap());
        let text = fs::read_to_string(root.join(BOOT_FILE)).unwrap();
        let (_, windows) = text.split_once(' ').unwrap();
        fs::write(root.join(BOOT_FILE), format!("the-boot-after {windows}")).unwrap();
        // The store was written to long after that blob.
        let tmp = fs::File::open(root.join("tmp")).unwrap();
        tmp.set_modified(SystemTime::now() + Duration::from_secs(3600))
            .unwrap();
        let s = Store::open(&root, u64::MAX).unwrap();
        assert_eq!(s.unsure.as_ref().unwrap().windows.len(), 2);
        let e = s.restore_blob(&torn, &td.path().join("dst"), false);
        assert_eq!(e.unwrap_err().kind(), io::ErrorKind::InvalidData);
    }

    /// A blob is unsure by the time it was written, though its file was changed since (a copy of
    /// the store, a hard link removed).
    #[test]
    fn torn_blobs_are_known_by_when_they_were_written() {
        let (td, s) = store(u64::MAX);
        let torn = put_output(&s, td.path(), 1, 5000);
        tear(&s, &torn);
        let day_ago = SystemTime::now() - Duration::from_secs(86_400);
        fs::File::open(s.blob_path(&torn))
            .unwrap()
            .set_modified(day_ago)
            .unwrap();
        let root = s.root().to_path_buf();
        fs::File::open(root.join("tmp"))
            .unwrap()
            .set_modified(day_ago)
            .unwrap();
        drop(s);
        let secs = |t: SystemTime| t.duration_since(SystemTime::UNIX_EPOCH).unwrap().as_secs();
        let boot = crate::sys::boot_id().unwrap();
        let (a, b) = (secs(day_ago) - 300, secs(day_ago) + 5);
        fs::write(root.join(BOOT_FILE), format!("{boot} {a} {b}")).unwrap();
        let s = Store::open(&root, u64::MAX).unwrap();
        let e = s.restore_blob(&torn, &td.path().join("dst"), false);
        assert_eq!(e.unwrap_err().kind(), io::ErrorKind::InvalidData);
    }

    /// Without a boot file that can be read, a store that holds blobs may be one from an earlier
    /// boot: its last ones are unsure. A new store has none.
    #[test]
    fn torn_blobs_are_unsure_without_a_readable_boot_file() {
        for unreadable in [false, true] {
            let (td, s) = store(u64::MAX);
            assert!(s.unsure.is_none());
            let torn = put_output(&s, td.path(), 1, 5000);
            let root = s.root().to_path_buf();
            tear(&s, &torn);
            drop(s);
            let boot = root.join(BOOT_FILE);
            fs::remove_file(&boot).unwrap();
            if unreadable {
                fs::create_dir(&boot).unwrap();
            }
            let s = Store::open(&root, u64::MAX).unwrap();
            assert!(s.unsure.is_some(), "unreadable: {unreadable}");
            let e = s.restore_blob(&torn, &td.path().join("dst"), false);
            assert_eq!(e.unwrap_err().kind(), io::ErrorKind::InvalidData);
        }
    }

    /// A clock set back since the last write does not make the last blobs sure.
    #[test]
    fn a_clock_behind_leaves_the_last_blobs_unsure() {
        let td = tempfile::tempdir().unwrap();
        fs::create_dir(td.path().join("tmp")).unwrap();
        fs::write(td.path().join(BOOT_FILE), "an-earlier-boot").unwrap();
        let wrote = SystemTime::now() + Duration::from_secs(86_400);
        fs::File::open(td.path().join("tmp"))
            .unwrap()
            .set_modified(wrote)
            .unwrap();
        for _ in 0..2 {
            let u = Unsure::at_open(td.path(), Some("this-boot")).unwrap();
            assert!(u.covers(wrote) && u.covers(wrote - Duration::from_secs(60)));
        }
    }

    /// An entry evicted while a conversion rewrites it does not come back as a file no index
    /// has.
    #[test]
    fn a_conversion_brings_no_evicted_entry_back() {
        let td = tempfile::tempdir().unwrap();
        let sealing = Sealing::with_key(false, Some(test_key()));
        let s = sealed_store(&td, sealing.clone(), u64::MAX);
        s.put(&[1; 32], &entry(&s, vec![])).unwrap();
        sealing.set_on(true);
        let plain = file_path(s.root(), false, Kind::Entry, &[1; 32]);
        BEFORE_MOVE
            .with(|h| *h.borrow_mut() = Some(Box::new(move || fs::remove_file(plain).unwrap())));
        s.convert_tick(u64::MAX).unwrap();
        assert!(sealed_files(&s).is_empty(), "{:?}", sealed_files(&s));
    }

    /// A conversion cut short left an entry in both trees, and the file read first is bad: the
    /// lookup answers from the other, and that one's blobs count as used. A sealed file that
    /// does not open is a miss, and goes.
    #[test]
    fn a_bad_entry_file_does_not_hide_the_one_in_the_other_tree() {
        for sealed_opens in [true, false] {
            let td = tempfile::tempdir().unwrap();
            let sealing = Sealing::with_key(true, Some(test_key()));
            let root = td.path().join("store");
            let open = || Store::open_sealed(&root, u64::MAX, false, sealing.clone()).unwrap();
            let s = open();
            let (src, key) = (td.path().join("output"), [1; 32]);
            fs::write(&src, vec![1; 5000]).unwrap();
            let blob = s.put_blob(&src).unwrap();
            let mut entry = entry(&s, vec![("o".into(), blob, false)]);
            entry.outputs[0].size = 5000;
            s.put(&key, &entry).unwrap();
            let sealed = file_path(&root, true, Kind::Entry, &key);
            let plain = file_path(&root, false, Kind::Entry, &key);
            assert!(sealed.exists() && !plain.exists());
            drop(s);
            sealing.set_on(false);
            fs::create_dir_all(plain.parent().unwrap()).unwrap();
            fs::write(&plain, b"torn").unwrap();
            if !sealed_opens {
                let mut b = fs::read(&sealed).unwrap();
                *b.last_mut().unwrap() ^= 1;
                fs::remove_file(&sealed).unwrap();
                fs::write(&sealed, b).unwrap();
            }
            let s = open();
            while !s.indexed() {
                std::thread::sleep(Duration::from_millis(5));
            }
            assert_eq!(s.get(&key), sealed_opens.then_some(entry));
            assert!(!plain.exists(), "the bad file stays");
            assert_eq!(sealed.exists(), sealed_opens);
            assert_eq!(s.index().refs.contains_key(&blob), sealed_opens);
            assert_eq!(s.index().entries.contains_key(&key), sealed_opens);
        }
    }

    /// On a filesystem without hard links the conversion ends too; one that can move nothing
    /// rests before it tries again.
    #[test]
    fn conversion_ends_without_hard_links() {
        let td = tempfile::tempdir().unwrap();
        let sealing = Sealing::with_key(false, Some(test_key()));
        let s = sealed_store(&td, sealing.clone(), u64::MAX);
        put_compile(&s, td.path(), 1, b"some output");
        sealing.set_on(true);
        without_links(|| {
            for _ in 0..4 {
                s.convert_tick(u64::MAX).unwrap();
            }
        });
        assert!(!s.converting(), "never ends");
        assert!(plain_files(&s).is_empty(), "{:?}", plain_files(&s));
        assert!(s.get(&[1; 32]).is_some());
        // Back to plain, where nothing can be written.
        sealing.set_on(false);
        let tmp = s.root().join("tmp");
        fs::remove_dir_all(&tmp).unwrap();
        for _ in 0..3 {
            s.convert_tick(u64::MAX).unwrap();
        }
        assert!(lock(&s.convert).rest_until.is_some());
        fs::create_dir(&tmp).unwrap();
        // The switch turned again starts over at once.
        sealing.set_on(true);
        s.convert_tick(u64::MAX).unwrap();
        assert!(lock(&s.convert).rest_until.is_none());
    }

    /// Files another process put into the store after its walk are not in its index until it
    /// catches up; then they are, once, and what it had stays.
    #[test]
    fn catching_up_indexes_what_another_process_wrote() {
        let td = tempfile::tempdir().unwrap();
        let root = td.path().join("s");
        let here = Store::open(&root, u64::MAX).unwrap();
        let src = td.path().join("lib.rlib");
        fs::write(&src, vec![7u8; 5000]).unwrap();
        let d = here.put_blob(&src).unwrap();
        here.put(&[1; 32], &entry(&here, vec![("a".into(), d, false)]))
            .unwrap();
        let other = Store::open(&root, u64::MAX).unwrap();
        while !here.indexed() || !other.indexed() {
            std::thread::sleep(Duration::from_millis(5));
        }
        let mine = here.bytes();
        fs::write(&src, vec![8u8; 9000]).unwrap();
        let d2 = other.put_blob(&src).unwrap();
        other
            .put(&[2; 32], &entry(&other, vec![("b".into(), d2, false)]))
            .unwrap();
        assert_eq!(here.bytes(), mine, "not seen yet");
        here.catch_up();
        assert_eq!(here.bytes(), other.bytes());
        assert!(here.bytes() > mine + 9000);
        here.catch_up();
        assert_eq!(here.bytes(), other.bytes(), "nothing counted twice");
        assert!(here.get(&[2; 32]).is_some());
    }

    /// A root made empty before it was configured is marked when opened;
    /// one holding the user's files is not; a marker of this dir with another device
    /// (a remount) is written again, a marker of another dir (a copy) is not.
    #[test]
    fn open_marks_empty_roots_and_heals_remounted_markers() {
        let td = tempfile::tempdir().unwrap();
        let matches = |r: &Path| crate::fsutil::dir_marker_matches(r, STORE_MARKER);
        let empty = td.path().join("empty");
        fs::create_dir(&empty).unwrap();
        Store::open(&empty, 1 << 20).unwrap();
        assert!(matches(&empty), "a pre-created empty root");

        let users = td.path().join("users");
        fs::create_dir(&users).unwrap();
        fs::write(users.join("notes.txt"), "mine").unwrap();
        let Err(e) = Store::open(&users, 1 << 20) else {
            panic!("a root with the user's files was opened");
        };
        assert!(is_not_a_store(&e), "{e}");
        assert!(!matches(&users), "a root with the user's files");

        let m = crate::sys::fs::lstat(&empty).unwrap();
        let remounted = format!("x\ndev={}\nino={}\n", m.dev + 1, m.ino);
        fs::write(empty.join(STORE_MARKER), remounted).unwrap();
        assert!(!matches(&empty));
        Store::open(&empty, 1 << 20).unwrap();
        assert!(matches(&empty), "healed after a remount");

        let copied = format!("x\ndev={}\nino={}\n", m.dev + 1, m.ino + 1);
        fs::write(users.join(STORE_MARKER), copied).unwrap();
        assert!(Store::open(&users, 1 << 20).is_err());
        assert!(!matches(&users), "a copied marker stays a copy");
    }

    /// An entry with these outputs, each blob's size as `s` has it (0 for a missing one).
    fn entry(s: &Store, outs: Vec<(String, Digest, bool)>) -> Entry {
        Entry {
            outputs: outs
                .into_iter()
                .map(|(path, digest, exec)| OutputRef {
                    size: fs::metadata(s.blob_path(&digest)).map_or(0, |m| m.len()),
                    path,
                    digest,
                    exec,
                })
                .collect(),
            stdout: b"out".to_vec(),
            stderr: b"err".to_vec(),
            manifest: DepInfo {
                files: vec!["a.rs".into()],
                env: vec![("X".into(), None)],
            },
            dir_bound: true,
            compile_ms: 0,
            prekey: None,
            unit: None,
            remote: false,
        }
    }

    fn test_key() -> SealKey {
        SealKey::from_bytes(&[3; 32])
    }

    /// A store at `<td>/s` encrypted as `sealing` says.
    fn sealed_store(td: &tempfile::TempDir, sealing: Arc<Sealing>, cap: u64) -> Store {
        Store::open_sealed(&td.path().join("s"), cap, false, sealing).unwrap()
    }

    /// Bytes that look like nothing else: `n` of them, varying with `seed`.
    fn bytes(n: usize, seed: u8) -> Vec<u8> {
        (0..n)
            .map(|i| (i.wrapping_mul(193) as u8) ^ seed ^ (i >> 9) as u8)
            .collect()
    }

    /// Store a compile with one output of `data` under key `[k; 32]` (pre-key `[k + 100; 32]`,
    /// with its manifest). Returns the output's digest.
    fn put_compile(s: &Store, dir: &Path, k: u8, data: &[u8]) -> Digest {
        let src = dir.join(format!("src{k}"));
        fs::write(&src, data).unwrap();
        let d = s.put_blob(&src).unwrap();
        let manifest = DepInfo {
            files: vec![format!("f{k}.rs").into()],
            env: vec![],
        };
        let e = Entry {
            outputs: vec![OutputRef {
                path: format!("out{k}"),
                digest: d,
                exec: false,
                size: data.len() as u64,
            }],
            prekey: Some([k + 100; 32]),
            manifest: manifest.clone(),
            ..entry(s, vec![])
        };
        s.put(&[k; 32], &e).unwrap();
        s.add_manifest(&[k + 100; 32], &manifest).unwrap();
        d
    }

    /// Whether `needle` occurs in `hay`.
    fn contains(hay: &[u8], needle: &[u8]) -> bool {
        hay.windows(needle.len()).any(|w| w == needle)
    }

    /// Every file in the plain tree's parts.
    fn plain_files(s: &Store) -> Vec<PathBuf> {
        TREE_PARTS
            .iter()
            .flat_map(|p| list_files(&s.root().join(p)))
            .collect()
    }

    /// Every file in the sealed tree.
    fn sealed_files(s: &Store) -> Vec<PathBuf> {
        list_files(&s.root().join(SEALED))
    }

    /// With the switch on, blobs, entries and manifests are written sealed only, none of
    /// their plaintext on disk; a hit restores the plaintext; the index, size checks and the
    /// walk count plaintext sizes.
    #[test]
    fn sealed_store_round_trip_in_plaintext_sizes() {
        let td = tempfile::tempdir().unwrap();
        let s = sealed_store(&td, Sealing::with_key(true, Some(test_key())), u64::MAX);
        let data = bytes(seal::CHUNK + 4321, 7);
        let d = put_compile(&s, td.path(), 1, &data);
        assert!(plain_files(&s).is_empty(), "{:?}", plain_files(&s));
        let sealed = sealed_files(&s);
        assert_eq!(sealed.len(), 3, "{sealed:?}");
        for f in &sealed {
            let raw = fs::read(f).unwrap();
            assert!(raw.starts_with(&seal::MAGIC), "{}", f.display());
            assert!(
                !contains(&raw, &data[1000..1064]),
                "plaintext in {}",
                f.display()
            );
            assert!(!contains(&raw, b"f1.rs"), "a path in {}", f.display());
        }
        let blob = s.file_for_tests(true, Kind::Blob, &d);
        assert_eq!(
            fs::metadata(&blob).unwrap().len(),
            seal::sealed_len(data.len() as u64)
        );
        let e = s.get(&[1; 32]).expect("a hit");
        assert_eq!(s.manifests(&[101; 32]).len(), 1);
        assert!(s.has_blob(&d));
        assert!(s.has_blob_sized(&d, data.len() as u64));
        assert!(!s.has_blob_sized(&d, fs::metadata(&blob).unwrap().len()));
        let dst = td.path().join("restored");
        s.restore_blob(&e.outputs[0].digest, &dst, true).unwrap();
        assert_eq!(fs::read(&dst).unwrap(), data);
        assert_eq!(
            fs::metadata(&dst).unwrap().permissions().mode() & 0o777,
            0o755
        );
        let mut sent = Vec::new();
        s.open_blob(&d).unwrap().read_to_end(&mut sent).unwrap();
        assert_eq!(sent, data);
        // Plaintext sizes: the index, a walk, and the files' sum agree.
        let total = s.bytes();
        assert!(total < sealed.iter().map(|p| fs::metadata(p).unwrap().len()).sum());
        assert_eq!(s.size_bytes(), total);
        s.recount();
        assert_eq!(s.bytes(), total);
        assert_eq!(s.locked_entries(), 0);
    }

    /// A sealed blob is never cloned or hard linked out of the store: a restore or a job's
    /// view (links allowed) is a new file holding the plaintext.
    #[test]
    fn sealed_blobs_are_never_cloned_or_linked() {
        let td = tempfile::tempdir().unwrap();
        let s = sealed_store(&td, Sealing::with_key(true, Some(test_key())), u64::MAX);
        let data = bytes(5000, 1);
        let d = put_compile(&s, td.path(), 1, &data);
        let blob = s.file_for_tests(true, Kind::Blob, &d);
        let view = td.path().join("view");
        s.view_blob(&d, &view, false, true, false, &|| {}).unwrap();
        let restored = td.path().join("restored");
        s.restore_blob(&d, &restored, false).unwrap();
        for p in [&view, &restored] {
            assert_eq!(fs::read(p).unwrap(), data, "{}", p.display());
            assert_ne!(
                crate::sys::fs::stat(p).unwrap().ino,
                crate::sys::fs::stat(&blob).unwrap().ino
            );
        }
        assert_eq!(crate::sys::fs::stat(&blob).unwrap().nlink, 1);
    }

    /// Eviction counts plaintext sizes: it brings a sealed store's index under its cap in
    /// plaintext bytes, and deletes the sealed files of what it evicts.
    #[test]
    fn sealed_eviction_uses_plaintext_sizes() {
        let td = tempfile::tempdir().unwrap();
        let s = sealed_store(&td, Sealing::with_key(true, Some(test_key())), u64::MAX);
        for k in 1..=6 {
            put_compile(&s, td.path(), k, &bytes(10_000, k));
            std::thread::sleep(Duration::from_millis(5));
        }
        let per = s.bytes() / 6;
        s.set_cap_bytes(per * 3);
        s.evict_to_cap().unwrap();
        assert!(s.bytes() <= per * 3, "{} > {}", s.bytes(), per * 3);
        assert_eq!(s.size_bytes(), s.bytes());
        assert!(s.get(&[1; 32]).is_none(), "the oldest went");
        assert!(s.get(&[6; 32]).is_some(), "the newest stayed");
        let blobs = list_files(&s.root().join(SEALED).join("blobs")).len();
        assert_eq!(blobs, s.index().blobs.len());
    }

    /// A sealed file damaged or swapped for another is a miss: the entry and the blob go.
    #[test]
    fn damaged_sealed_files_miss_and_go() {
        let td = tempfile::tempdir().unwrap();
        let s = sealed_store(&td, Sealing::with_key(true, Some(test_key())), u64::MAX);
        let a = put_compile(&s, td.path(), 1, &bytes(3000, 1));
        let b = put_compile(&s, td.path(), 2, &bytes(3000, 2));
        // Blob b's file under a's name: same size, other name.
        let (pa, pb) = (
            s.file_for_tests(true, Kind::Blob, &a),
            s.file_for_tests(true, Kind::Blob, &b),
        );
        crate::sys::fs::set_mode(&pa, 0o644).unwrap();
        fs::copy(&pb, &pa).unwrap();
        let dst = td.path().join("out");
        let e = s.restore_blob(&a, &dst, false).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData, "{e}");
        assert!(s.get(&[1; 32]).is_none());
        assert!(!pa.exists(), "the corrupt blob stays");
        // A flipped byte in an entry.
        let pe = s.file_for_tests(true, Kind::Entry, &[2; 32]);
        let mut raw = fs::read(&pe).unwrap();
        let mid = raw.len() / 2;
        raw[mid] ^= 1;
        fs::write(&pe, raw).unwrap();
        assert!(s.get(&[2; 32]).is_none());
        assert!(!pe.exists(), "the damaged entry stays");
    }

    /// The scrubber opens sealed blobs to hash them, and removes one that doesn't open.
    #[test]
    fn scrub_checks_sealed_blobs() {
        let td = tempfile::tempdir().unwrap();
        let s = sealed_store(&td, Sealing::with_key(true, Some(test_key())), u64::MAX);
        let a = put_compile(&s, td.path(), 1, &bytes(3000, 1));
        put_compile(&s, td.path(), 2, &bytes(3000, 2));
        let mut c = ScrubCursor::default();
        let r = s.scrub_step(u64::MAX, &mut c).unwrap();
        assert_eq!((r.blobs, r.corrupt, r.bytes), (2, 0, 6000));
        let pa = s.file_for_tests(true, Kind::Blob, &a);
        crate::sys::fs::set_mode(&pa, 0o644).unwrap();
        let mut raw = fs::read(&pa).unwrap();
        let last = raw.len() - 1;
        raw[last] ^= 1;
        fs::write(&pa, raw).unwrap();
        let r = s.scrub_step(u64::MAX, &mut c).unwrap();
        assert_eq!((r.blobs, r.corrupt), (2, 1));
        assert!(s.get(&[1; 32]).is_none());
        assert!(s.get(&[2; 32]).is_some());
    }

    /// A blob arriving from a peer is sealed as it comes while the switch is on, and only
    /// stored if it hashes to its name.
    #[test]
    fn blob_writer_seals() {
        let td = tempfile::tempdir().unwrap();
        let s = sealed_store(&td, Sealing::with_key(true, Some(test_key())), u64::MAX);
        let data = bytes(2 * seal::CHUNK + 10, 4);
        let d = *blake3::hash(&data).as_bytes();
        let mut w = s.blob_writer(d).unwrap();
        for c in data.chunks(300_000) {
            w.write(c).unwrap();
        }
        w.finish().unwrap();
        assert!(plain_files(&s).is_empty());
        assert!(s.has_blob_sized(&d, data.len() as u64));
        let mut back = Vec::new();
        s.open_blob(&d).unwrap().read_to_end(&mut back).unwrap();
        assert_eq!(back, data);
        let mut w = s.blob_writer([0; 32]).unwrap();
        w.write(b"other").unwrap();
        assert_eq!(w.finish().unwrap_err().kind(), io::ErrorKind::InvalidData);
        assert!(!s.has_blob(&[0; 32]));
        assert!(list_files(&s.root().join("tmp")).is_empty());
    }

    /// Without the key: with the switch on nothing is stored (an error says why), sealed
    /// entries miss and stay, and the walk indexes them locked, keeping every blob from
    /// eviction's sweep. With the key back, they hit again.
    #[test]
    fn missing_key_means_misses_never_loss() {
        let td = tempfile::tempdir().unwrap();
        let sealing = Sealing::with_key(true, Some(test_key()));
        let s = sealed_store(&td, sealing.clone(), u64::MAX);
        let data = bytes(4000, 9);
        put_compile(&s, td.path(), 1, &data);
        drop(s);
        sealing.set_key(None);
        let s = sealed_store(&td, sealing.clone(), u64::MAX);
        s.evict_to_cap().unwrap();
        assert_eq!(s.locked_entries(), 1);
        assert!(s.get(&[1; 32]).is_none());
        assert!(s.manifests(&[101; 32]).is_empty());
        assert_eq!(sealed_files(&s).len(), 3, "nothing was removed");
        let src = td.path().join("new");
        fs::write(&src, b"new").unwrap();
        let e = s.put_blob(&src).unwrap_err();
        assert!(is_key_unavailable(&e), "{e}");
        assert!(is_key_unavailable(&s.blob_writer([1; 32]).unwrap_err()));
        assert!(s.put(&[5; 32], &entry(&s, vec![])).is_err());
        assert!(plain_files(&s).is_empty(), "written plain");
        let dst = td.path().join("out");
        let d = *blake3::hash(&data).as_bytes();
        assert!(!s.has_blob_sized(&d, data.len() as u64));
        assert_eq!(
            s.restore_blob(&d, &dst, false).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        sealing.set_key(Some(test_key()));
        s.recount();
        assert_eq!(s.locked_entries(), 0);
        let e = s.get(&[1; 32]).expect("a hit with the key back");
        s.restore_blob(&e.outputs[0].digest, &dst, false).unwrap();
        assert_eq!(fs::read(&dst).unwrap(), data);
    }

    /// A store over its cap whose key is unavailable (a keychain still locked) loses nothing to
    /// eviction. With the switch off, a key that stays away makes the locked entries go, and
    /// they alone.
    #[test]
    fn eviction_without_the_key_keeps_the_store() {
        let td = tempfile::tempdir().unwrap();
        let sealing = Sealing::with_key(true, Some(test_key()));
        let s = sealed_store(&td, sealing.clone(), u64::MAX);
        for k in 1..=3 {
            put_compile(&s, td.path(), k, &bytes(4000, k));
        }
        drop(s);
        sealing.set_key(None);
        let s = sealed_store(&td, sealing.clone(), 6000);
        assert_eq!(s.evict_to_cap().unwrap(), 0);
        assert_eq!(s.evict_for(Some(0), 1 << 40).unwrap(), 0);
        assert_eq!((s.locked_entries(), sealed_files(&s).len()), (3, 9));
        assert!(!s.can_unlock());
        // The key is back, after the walk that lacked it.
        sealing.set_key(Some(test_key()));
        assert!(s.can_unlock());
        s.recount();
        assert!(!s.can_unlock());
        for k in 1..=3 {
            assert!(s.get(&[k; 32]).is_some(), "{k}");
        }
        drop(s);

        sealing.set_key(None);
        sealing.set_on(false);
        let mut s = sealed_store(&td, sealing.clone(), u64::MAX);
        put_compile(&s, td.path(), 4, &bytes(4000, 4));
        // The blob may be a clone of it.
        fs::remove_file(td.path().join("src4")).unwrap();
        s.set_cap_bytes(6000);
        assert_eq!(s.evict_to_cap().unwrap(), 0);
        assert_eq!(s.locked_entries(), 3);
        s.opened -= LOCKED_KEPT;
        assert!(s.evict_to_cap().unwrap() >= 12_000);
        assert!(sealed_files(&s).is_empty(), "{:?}", sealed_files(&s));
        assert!(s.get(&[4; 32]).is_some(), "a plain entry went with them");
        assert_eq!(s.bytes(), s.size_bytes());
    }

    /// In emergency the locked entries go: the volume needs their room.
    #[test]
    fn an_emergency_takes_locked_entries() {
        let td = tempfile::tempdir().unwrap();
        let sealing = Sealing::with_key(true, Some(test_key()));
        let s = sealed_store(&td, sealing.clone(), u64::MAX);
        put_compile(&s, td.path(), 1, &bytes(4000, 1));
        drop(s);
        sealing.set_key(None);
        let s = sealed_store(&td, sealing, u64::MAX);
        s.set_emergency(true);
        s.evict_for(Some(0), 1 << 40).unwrap();
        assert!(sealed_files(&s).is_empty(), "{:?}", sealed_files(&s));
        assert_eq!(s.bytes(), 0);
    }

    /// A blob whose write began before the switch changed lands in the other tree after the
    /// conversion ended, and is moved all the same, both ways.
    #[test]
    fn a_write_across_the_switch_is_converted() {
        let td = tempfile::tempdir().unwrap();
        let sealing = Sealing::with_key(false, Some(test_key()));
        let s = sealed_store(&td, sealing.clone(), u64::MAX);
        let settle = || {
            for _ in 0..5 {
                s.convert_tick(u64::MAX).unwrap();
            }
            assert!(!s.converting());
        };
        for (on, seed) in [(true, 1), (false, 2)] {
            let data = bytes(5000, seed);
            let d = *blake3::hash(&data).as_bytes();
            let (right, wrong) = (
                file_path(s.root(), on, Kind::Blob, &d),
                file_path(s.root(), !on, Kind::Blob, &d),
            );
            let mut w = s.blob_writer(d).unwrap();
            w.write(&data).unwrap();
            sealing.set_on(on);
            settle();
            w.finish().unwrap();
            assert!(wrong.exists(), "{on}");
            settle();
            assert!(right.exists() && !wrong.exists(), "{on}");
            assert!(s.has_blob_sized(&d, 5000));
        }
        assert!(!s.root().join(SEALED).exists());
    }

    /// Switched on, a plain store is sealed file by file in steps, every compile a hit with
    /// its plaintext between steps; switched off, it goes back the same way, the sealed tree
    /// removed at the end. Last uses (mtimes) survive both ways.
    #[test]
    fn conversion_both_ways_with_reads_meanwhile() {
        use crate::sys::fs::MetadataExt;
        let td = tempfile::tempdir().unwrap();
        let sealing = Sealing::with_key(false, Some(test_key()));
        let s = sealed_store(&td, sealing.clone(), u64::MAX);
        let all: Vec<(u8, Vec<u8>)> = (1..=8)
            .map(|k| (k, bytes(30_000 + k as usize, k)))
            .collect();
        for (k, data) in &all {
            put_compile(&s, td.path(), *k, data);
        }
        // Never read: its last use stays where it was.
        put_compile(&s, td.path(), 9, &bytes(100, 9));
        let old = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
        let e9 = s.entry_path(&[9; 32]);
        fs::File::options()
            .write(true)
            .open(&e9)
            .unwrap()
            .set_modified(old)
            .unwrap();
        let total = s.bytes();
        assert!(sealed_files(&s).is_empty());
        let check = |s: &Store| {
            for (k, data) in &all {
                let e = s.get(&[*k; 32]).unwrap_or_else(|| panic!("{k} missed"));
                let dst = td.path().join(format!("t{k}"));
                s.restore_blob(&e.outputs[0].digest, &dst, false).unwrap();
                assert_eq!(&fs::read(&dst).unwrap(), data);
                assert_eq!(s.manifests(&[k + 100; 32]).len(), 1);
            }
            assert_eq!(s.bytes(), total);
        };
        // Nothing to do while off with nothing sealed.
        assert_eq!(s.convert_tick(u64::MAX).unwrap(), 0);
        assert!(!s.converting());
        sealing.set_on(true);
        assert!(s.converting());
        let mut steps = 0;
        while s.converting() {
            steps += 1;
            assert!(steps < 100, "never done");
            s.convert_tick(40_000).unwrap();
            check(&s);
        }
        assert!(steps > 3, "{steps} steps");
        assert!(plain_files(&s).is_empty(), "{:?}", plain_files(&s));
        assert_eq!(sealed_files(&s).len(), 3 * (all.len() + 1));
        let sealed_e9 = s.file_for_tests(true, Kind::Entry, &[9; 32]);
        assert_eq!(fs::metadata(&sealed_e9).unwrap().mtime(), 1_000_000_000);
        s.recount();
        check(&s);
        sealing.set_on(false);
        let mut steps = 0;
        while s.converting() {
            steps += 1;
            assert!(steps < 100, "never done");
            s.convert_tick(40_000).unwrap();
            check(&s);
        }
        assert!(!s.root().join(SEALED).exists(), "the sealed tree stays");
        assert_eq!(plain_files(&s).len(), 3 * (all.len() + 1));
        assert_eq!(fs::metadata(&e9).unwrap().mtime(), 1_000_000_000);
        for (_, data) in &all {
            let d = *blake3::hash(data).as_bytes();
            let m = fs::metadata(s.blob_path(&d)).unwrap();
            assert_eq!(m.permissions().mode() & 0o777, BLOB_MODE);
        }
        s.recount();
        check(&s);
    }

    /// Off, a store that holds sealed files still reads them (with the key), and writes
    /// plain; a write replaces the file's sealed copy.
    #[test]
    fn off_reads_both_trees_and_writes_plain() {
        let td = tempfile::tempdir().unwrap();
        let sealing = Sealing::with_key(true, Some(test_key()));
        let s = sealed_store(&td, sealing.clone(), u64::MAX);
        let data = bytes(5000, 5);
        put_compile(&s, td.path(), 1, &data);
        sealing.set_on(false);
        assert!(s.get(&[1; 32]).is_some());
        put_compile(&s, td.path(), 2, &bytes(5000, 6));
        assert_eq!(plain_files(&s).len(), 3);
        put_compile(&s, td.path(), 1, &data);
        assert_eq!(plain_files(&s).len(), 6);
        assert!(sealed_files(&s).is_empty(), "{:?}", sealed_files(&s));
        assert!(s.get(&[1; 32]).is_some());
    }

    /// A plain copy reports progress every `every` bytes.
    #[test]
    fn plain_copy_reports_progress() {
        let td = tempfile::tempdir().unwrap();
        let src = td.path().join("src");
        fs::write(&src, vec![7u8; 1000]).unwrap();
        let dst = td.path().join("dst");
        let calls = std::cell::Cell::new(0);
        copy_with_progress(&src, &dst, 100, &|| calls.set(calls.get() + 1)).unwrap();
        assert_eq!(fs::read(&dst).unwrap(), vec![7u8; 1000]);
        assert!(calls.get() >= 9, "{} progress calls", calls.get());
    }

    /// A blob cut short (a crash before its data reached the disk) is not there for its
    /// size, so a pull fetches it again, and the pull replaces it.
    #[test]
    fn cut_short_blob_is_missing_for_its_size_and_a_pull_replaces_it() {
        let (td, s) = store(u64::MAX);
        let data = vec![9u8; 4096];
        let src = td.path().join("src");
        fs::write(&src, &data).unwrap();
        let d = s.put_blob(&src).unwrap();
        let len = data.len() as u64;
        assert!(s.has_blob_sized(&d, len));
        let blob = s.blob_path(&d);
        crate::sys::fs::set_mode(&blob, 0o644).unwrap();
        fs::File::options()
            .write(true)
            .open(&blob)
            .unwrap()
            .set_len(0)
            .unwrap();
        assert!(s.has_blob(&d), "the file is there");
        assert!(!s.has_blob_sized(&d, len), "but not the blob");
        let mut w = s.blob_writer(d).unwrap();
        w.write(&data).unwrap();
        w.finish().unwrap();
        assert!(s.has_blob_sized(&d, len));
        assert_eq!(fs::read(&blob).unwrap(), data);
    }

    /// A blob received in chunks is stored only if its digest is the one promised.
    #[test]
    fn blob_writer_rejects_wrong_digest() {
        let (_td, s) = store(u64::MAX);
        let data = b"hello, peer".to_vec();
        let good = *blake3::hash(&data).as_bytes();
        let wrong = [7u8; 32];

        let mut w = s.blob_writer(wrong).unwrap();
        w.write(&data[..5]).unwrap();
        w.write(&data[5..]).unwrap();
        let e = w.finish().unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData, "{e}");
        assert!(!s.has_blob(&wrong));
        assert!(!s.has_blob(&good));
        assert_eq!(
            fs::read_dir(s.root().join("tmp")).unwrap().count(),
            0,
            "tmp cleaned"
        );

        let mut w = s.blob_writer(good).unwrap();
        w.write(&data[..3]).unwrap();
        w.write(&data[3..]).unwrap();
        w.finish().unwrap();
        assert!(s.has_blob(&good));
        let mut back = vec![];
        s.open_blob(&good).unwrap().read_to_end(&mut back).unwrap();
        assert_eq!(back, data);
        assert_eq!(s.bytes(), data.len() as u64, "counted in the running total");

        // Again: already present, nothing changes.
        let mut w = s.blob_writer(good).unwrap();
        w.write(&data).unwrap();
        w.finish().unwrap();
        assert_eq!(s.bytes(), data.len() as u64);

        // Abandoned half way: nothing stored, tmp cleaned.
        let other = *blake3::hash(b"other").as_bytes();
        let mut w = s.blob_writer(other).unwrap();
        w.write(b"oth").unwrap();
        drop(w);
        assert!(!s.has_blob(&other));
        assert_eq!(fs::read_dir(s.root().join("tmp")).unwrap().count(), 0);
        assert_eq!(
            s.open_blob(&other).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
    }

    /// Receive `data` (named `d`) from `from`, stopping after `upto` bytes (dropping the
    /// writer) or finishing.
    fn receive(
        s: &Store,
        d: Digest,
        data: &[u8],
        from: u64,
        upto: Option<usize>,
    ) -> io::Result<()> {
        let mut w = s.blob_writer_from(d, data.len() as u64, from, None)?;
        let end = upto.unwrap_or(data.len());
        for c in data[from as usize..end].chunks(PARTIAL_STEP as usize) {
            w.write(c)?;
        }
        if upto.is_none() {
            w.finish()?;
        }
        Ok(())
    }

    /// A blob cut short keeps its whole steps as a partial, resumes from them, and is stored
    /// whole and byte-identical, plain and sealed; less than a step leaves nothing.
    #[test]
    fn partial_blob_resumes_plain_and_sealed() {
        for sealed in [false, true] {
            let td = tempfile::tempdir().unwrap();
            let s = if sealed {
                sealed_store(&td, Sealing::with_key(true, Some(test_key())), u64::MAX)
            } else {
                sealed_store(&td, Sealing::off(), u64::MAX)
            };
            let data = bytes(3 * PARTIAL_STEP as usize + 12345, 7);
            let (d, n) = (*blake3::hash(&data).as_bytes(), data.len() as u64);
            receive(&s, d, &data, 0, Some(PARTIAL_STEP as usize - 1)).unwrap();
            assert_eq!(s.partial_len(&d, n, None), 0, "sealed {sealed}");
            assert!(list_files(&s.root().join("tmp")).is_empty());
            receive(&s, d, &data, 0, Some(2 * PARTIAL_STEP as usize + 100)).unwrap();
            assert_eq!(
                s.partial_len(&d, n, None),
                2 * PARTIAL_STEP,
                "sealed {sealed}"
            );
            assert_eq!(s.partial_len(&d, n + 1, None), 0, "another size");
            assert_eq!(s.partial_len(&d, n, Some([1; 16])), 0, "another sender's");
            receive(&s, d, &data, 2 * PARTIAL_STEP, None).unwrap();
            assert_eq!(s.partial_len(&d, n, None), 0);
            assert!(list_files(&s.root().join("tmp")).is_empty());
            let mut back = Vec::new();
            s.open_blob(&d).unwrap().read_to_end(&mut back).unwrap();
            assert!(back == data, "sealed {sealed}");
        }
    }

    /// A partial whose bytes are not the blob's fails the digest at the end and is gone; one
    /// that is not there, or is shorter than asked, is refused and removed.
    #[test]
    fn bad_partial_is_removed() {
        let (_td, s) = store(u64::MAX);
        let data = bytes(2 * PARTIAL_STEP as usize + 10, 3);
        let (d, n) = (*blake3::hash(&data).as_bytes(), data.len() as u64);
        let mut wrong = data.clone();
        wrong[5] ^= 1;
        receive(&s, d, &wrong, 0, Some(PARTIAL_STEP as usize)).unwrap();
        assert_eq!(s.partial_len(&d, n, None), PARTIAL_STEP);
        let e = receive(&s, d, &data, PARTIAL_STEP, None).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData, "{e}");
        assert_eq!(s.partial_len(&d, n, None), 0);
        assert!(list_files(&s.root().join("tmp")).is_empty());
        let e = receive(&s, d, &data, PARTIAL_STEP, None).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData, "{e}");
        receive(&s, d, &data, 0, Some(PARTIAL_STEP as usize)).unwrap();
        let p = s.partial_path(&d, n, false, None);
        (fs::File::options().write(true).open(&p).unwrap())
            .set_len(10)
            .unwrap();
        assert!(receive(&s, d, &data, PARTIAL_STEP, None).is_err());
        assert!(!p.exists());
        receive(&s, d, &data, 0, None).unwrap();
        assert!(s.has_blob_sized(&d, n));
    }

    /// Partials past a twentieth of the cap go oldest first.
    #[test]
    fn partials_are_capped() {
        let (_td, s) = store(50 * PARTIAL_STEP);
        let mut kept = Vec::new();
        for seed in 0..4u8 {
            let data = bytes(PARTIAL_STEP as usize + 1, seed);
            let d = *blake3::hash(&data).as_bytes();
            receive(&s, d, &data, 0, Some(PARTIAL_STEP as usize)).unwrap();
            let p = s.partial_path(&d, data.len() as u64, false, None);
            let at = SystemTime::now() - Duration::from_secs(100 - u64::from(seed));
            (fs::File::options().write(true).open(&p).unwrap())
                .set_modified(at)
                .unwrap();
            kept.push(p);
        }
        let on: Vec<bool> = kept.iter().map(|p| p.exists()).collect();
        assert_eq!(on, [false, false, true, true]);
    }

    #[test]
    fn blob_roundtrip_preserves_bytes_and_exec_bit() {
        let (td, s) = store(u64::MAX);
        let src = td.path().join("src.bin");
        fs::write(&src, b"hello blob").unwrap();
        let d = s.put_blob(&src).unwrap();
        assert_eq!(d, crate::hashcache::hash_bytes(b"hello blob"));
        let dst = td.path().join("dst");
        s.restore_blob(&d, &dst, true).unwrap();
        assert_eq!(fs::read(&dst).unwrap(), b"hello blob");
        assert_eq!(
            fs::metadata(&dst).unwrap().permissions().mode() & 0o777,
            0o755
        );
        s.restore_blob(&d, &dst, false).unwrap();
        assert_eq!(fs::metadata(&dst).unwrap().permissions().mode() & 0o111, 0);
    }

    #[test]
    fn put_hashes_snapshot_not_live_file() {
        let (td, s) = store(u64::MAX);
        let src = td.path().join("live");
        fs::write(&src, b"v1").unwrap();
        let d = s.put_blob(&src).unwrap();
        fs::write(&src, b"v2-changed").unwrap();
        let dst = td.path().join("out");
        s.restore_blob(&d, &dst, false).unwrap();
        assert_eq!(fs::read(&dst).unwrap(), b"v1");
        assert_eq!(d, crate::hashcache::hash_bytes(b"v1"));
    }

    #[test]
    fn entry_roundtrip() {
        let (td, s) = store(u64::MAX);
        let src = td.path().join("f");
        fs::write(&src, b"x").unwrap();
        let d = s.put_blob(&src).unwrap();
        let e = entry(&s, vec![("@OUT@/f".into(), d, false)]);
        let k = [7u8; 32];
        assert!(s.get(&k).is_none());
        s.put(&k, &e).unwrap();
        assert_eq!(s.get(&k), Some(e));
    }

    /// A blob that turns up between `get`'s first check and its check under the index lock
    /// (a conversion moving it between trees) keeps the entry; an entry a put replaced
    /// meanwhile is not deleted.
    #[test]
    fn get_rechecks_before_deleting() {
        let (td, s) = store(u64::MAX);
        let src = td.path().join("b");
        fs::write(&src, b"blob bytes").unwrap();
        let d = s.put_blob(&src).unwrap();
        let k = [5u8; 32];
        let e = entry(&s, vec![("o".into(), d, false)]);
        s.put(&k, &e).unwrap();
        let blob = s.blob_path(&d);
        let aside = td.path().join("aside");
        fs::rename(&blob, &aside).unwrap();
        let back = blob.clone();
        BEFORE_GET_RECHECK
            .with(|h| *h.borrow_mut() = Some(Box::new(move || fs::rename(&aside, &back).unwrap())));
        assert_eq!(
            s.get(&k),
            Some(e.clone()),
            "the blob was there under the lock"
        );
        assert!(s.entry_path(&k).exists());

        // E1 lacks its blob; a put of E2 at the same key lands before the recheck.
        let k2 = [6u8; 32];
        s.put(&k2, &entry(&s, vec![("o".into(), [9u8; 32], false)]))
            .unwrap();
        let path = s.entry_path(&k2);
        let e2 = encode_entry(&e).unwrap();
        BEFORE_GET_RECHECK.with(|h| {
            *h.borrow_mut() = Some(Box::new(move || {
                let tmp = path.with_extension("tmp");
                fs::write(&tmp, e2).unwrap();
                fs::rename(&tmp, &path).unwrap();
            }))
        });
        assert_eq!(s.get(&k2), None);
        assert_eq!(s.get(&k2), Some(e), "the entry put meanwhile stays");
    }

    #[test]
    fn missing_blob_makes_entry_miss() {
        let (_td, s) = store(u64::MAX);
        let k = [1u8; 32];
        s.put(&k, &entry(&s, vec![("o".into(), [9u8; 32], false)]))
            .unwrap();
        assert!(s.get(&k).is_none());
        assert!(!s.entry_path(&k).exists());
        // Not this store's format.
        let k2 = [2u8; 32];
        s.put(&k2, &entry(&s, vec![])).unwrap();
        fs::write(s.entry_path(&k2), b"{not json").unwrap();
        assert!(s.get(&k2).is_none());
        assert!(!s.entry_path(&k2).exists());
    }

    #[test]
    fn manifests_capped_at_8_newest_first() {
        let (_td, s) = store(u64::MAX);
        let k = [3u8; 32];
        for i in 0..12 {
            let m = DepInfo {
                files: vec![format!("f{i}").into()],
                env: vec![],
            };
            s.add_manifest(&k, &m).unwrap();
        }
        let ms = s.manifests(&k);
        assert_eq!(ms.len(), 8);
        assert_eq!(ms[0].files[0], PathBuf::from("f11"));
        assert_eq!(ms[7].files[0], PathBuf::from("f4"));
        assert!(s.manifests(&[4u8; 32]).is_empty());
    }

    #[test]
    fn evict_removes_least_recently_used() {
        // Three 1000-byte blobs and their entries, a little over the cap.
        let (td, s) = store(3100);
        let mut keys = Vec::new();
        for i in 0..3u8 {
            let src = td.path().join(format!("b{i}"));
            fs::write(&src, vec![i; 1000]).unwrap();
            let d = s.put_blob(&src).unwrap();
            fs::remove_file(&src).unwrap();
            let k = [i; 32];
            s.put(&k, &entry(&s, vec![("o".into(), d, false)])).unwrap();
            keys.push(k);
        }
        let old = SystemTime::now() - Duration::from_secs(1000);
        for (i, k) in keys.iter().enumerate() {
            let t = old + Duration::from_secs(i as u64 * 10);
            let f = fs::File::options()
                .write(true)
                .open(s.entry_path(k))
                .unwrap();
            f.set_modified(t).unwrap();
        }
        s.recount();
        // touch the oldest so it becomes the most recent
        assert!(s.get(&keys[0]).is_some());
        let freed = s.evict_to_cap().unwrap();
        assert!(freed >= 1000);
        assert!(s.size_bytes() <= 3100);
        assert!(s.get(&keys[0]).is_some());
        assert!(s.get(&keys[1]).is_none());
        assert!(s.get(&keys[2]).is_some());
    }

    /// Scan `data` for `needles` with debug-map `maps`, 16 bytes at a time.
    fn scan(data: &[u8], needles: &[&[u8]], maps: &[Range<u64>]) -> Occurrence {
        let needles: Vec<Vec<u8>> = needles.iter().map(|n| n.to_vec()).collect();
        scan_chunked(&mut &data[..], 0, &needles, maps, SCAN_CHUNK, &|| {}).unwrap()
    }

    /// Only an occurrence inside a debug-map string is harmless, whatever it ends in.
    #[test]
    fn scan_tells_debug_map_from_bound() {
        let n: &[u8] = b"/tgt/dir";
        let data = b"x\0/tgt/dir/deps/a.o\0y\0/tgt/dir/b.o";
        assert_eq!(scan(b"abc\0def", &[n], &[]), Occurrence::None);
        assert_eq!(scan(data, &[n], &[2..19, 22..34]), Occurrence::DebugMapOnly);
        assert_eq!(scan(data, &[n], &[2..19, 40..50]), Occurrence::Bound);
        assert_eq!(scan(data, &[n], &[]), Occurrence::Bound);
        // An occurrence running past the end of a debug-map string binds.
        assert_eq!(scan(data, &[n], &[2..8, 22..34]), Occurrence::Bound);
        // No suffix rule: a plain file naming `<target>/x.o` is bound.
        let td = tempfile::tempdir().unwrap();
        let p = td.path().join("f");
        fs::write(&p, b"abc\0/tgt/dir/x.o\0").unwrap();
        assert_eq!(classify(&p, &[n.to_vec()]).unwrap(), Occurrence::Bound);
        // Empty and duplicate needles are ignored.
        let needles = vec![Vec::new(), n.to_vec(), n.to_vec()];
        assert_eq!(classify(&p, &needles).unwrap(), Occurrence::Bound);
        assert_eq!(classify(&p, &[Vec::new()]).unwrap(), Occurrence::None);
    }

    #[test]
    fn scan_needle_straddles_chunk_boundary() {
        let n: &[u8] = b"/tgt/dir";
        for pad in 0..40usize {
            let mut data = vec![b'a'; pad];
            data.push(0);
            let at = data.len() as u64;
            data.extend_from_slice(n);
            data.extend_from_slice(b"/x.o");
            let map = at..data.len() as u64;
            assert_eq!(
                scan(&data, &[n], std::slice::from_ref(&map)),
                Occurrence::DebugMapOnly,
                "pad {pad}"
            );
            data.extend_from_slice(b"\0");
            data.extend_from_slice(n);
            data.extend_from_slice(b"/bin\0");
            assert_eq!(scan(&data, &[n], &[map]), Occurrence::Bound, "pad {pad}");
        }
    }

    #[test]
    fn multi_needle_chunk_boundary_and_prefix_needles() {
        let n1: &[u8] = b"/tmp/tgt";
        let n2: &[u8] = b"/private/tmp/tgt";
        let pre: &[u8] = b"/private";
        for pad in 0..40usize {
            let mut data = vec![b'a'; pad];
            data.push(0);
            let mut maps = Vec::new();
            for name in [&b"/x.o"[..], b"/y.o"] {
                let at = data.len() as u64;
                data.extend_from_slice(n1);
                data.extend_from_slice(name);
                maps.push(at..data.len() as u64);
                data.push(0);
            }
            assert_eq!(
                scan(&data, &[n1, n2], &maps),
                Occurrence::DebugMapOnly,
                "pad {pad}"
            );
            data.extend_from_slice(n2);
            data.extend_from_slice(b"/bin\0");
            assert_eq!(
                scan(&data, &[n1, n2], &maps),
                Occurrence::Bound,
                "pad {pad}"
            );
            // A needle that is a prefix of another still sees the longer occurrence.
            assert_eq!(
                scan(&data, &[pre, n1], &maps),
                Occurrence::Bound,
                "pad {pad}"
            );
        }
    }

    #[test]
    fn readonly_store_put_errors_without_panic() {
        let (td, s) = store(u64::MAX);
        let src = td.path().join("f");
        fs::write(&src, b"x").unwrap();
        let root = td.path().join("s");
        for d in ["tmp", "blobs", "entries", "manifests"] {
            fs::set_permissions(root.join(d), fs::Permissions::from_mode(0o555)).unwrap();
        }
        let probe = root.join("tmp").join("probe");
        if fs::write(&probe, b"").is_ok() {
            // running as root: permissions are not enforced
            let _ = fs::remove_file(probe);
            return;
        }
        assert!(s.put_blob(&src).is_err());
        assert!(s.put(&[1u8; 32], &entry(&s, vec![])).is_err());
        assert!(s.add_manifest(&[1u8; 32], &DepInfo::default()).is_err());
        for d in ["tmp", "blobs", "entries", "manifests"] {
            fs::set_permissions(root.join(d), fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    #[test]
    fn concurrent_restores_to_same_dst() {
        let (td, s) = store(u64::MAX);
        let src = td.path().join("f");
        fs::write(&src, b"shared bytes").unwrap();
        let d = s.put_blob(&src).unwrap();
        let dst = td.path().join("dst");
        std::thread::scope(|sc| {
            let hs: Vec<_> = (0..8)
                .map(|_| sc.spawn(|| s.restore_blob(&d, &dst, false)))
                .collect();
            for h in hs {
                h.join().unwrap().unwrap();
            }
        });
        assert_eq!(fs::read(&dst).unwrap(), b"shared bytes");
    }

    #[test]
    fn same_device_uses_default() {
        let td = tempfile::tempdir().unwrap();
        let t = td.path().join("target");
        let d = td.path().join("store");
        fs::create_dir_all(&t).unwrap();
        fs::create_dir_all(&d).unwrap();
        assert!(same_device(&t, &d));
        assert_eq!(store_root_for(&t, &d, &[]), d);
    }

    #[test]
    fn mount_point_of_tempdir_is_ancestor() {
        let td = tempfile::tempdir().unwrap();
        let mp = mount_point(td.path()).unwrap();
        let canon = td.path().canonicalize().unwrap();
        // macOS shows its data volume's folders at the root (firmlinks): `/private/tmp` is
        // `/System/Volumes/Data/private/tmp`.
        let under = canon.starts_with(&mp)
            || cfg!(target_os = "macos") && mp.join(canon.strip_prefix("/").unwrap()).is_dir();
        assert!(under, "{canon:?} not under {mp:?}");
        assert!(same_device(&mp, td.path()));
    }

    #[test]
    fn store_root_for_missing_default_on_same_device() {
        let td = tempfile::tempdir().unwrap();
        let t = td.path().join("target");
        fs::create_dir_all(&t).unwrap();
        let d = td.path().join("not/yet/created");
        assert!(same_device(&t, &d));
        assert_eq!(store_root_for(&t, &d, &[]), d);
    }

    // Force the different-device path with a default root on another device, when available.
    fn other_device_dir(t: &Path) -> Option<PathBuf> {
        ["/dev", "/proc", "/sys"]
            .iter()
            .map(PathBuf::from)
            .find(|p| p.is_dir() && !same_device(t, p))
    }

    #[test]
    fn store_root_for_override_and_fallback() {
        let td = tempfile::tempdir().unwrap();
        let t = td.path().join("target");
        fs::create_dir_all(&t).unwrap();
        let Some(other) = other_device_dir(&t) else {
            return;
        };
        let mp = mount_point(&t).unwrap();
        let ov = td.path().join("override-root");
        assert_eq!(store_root_for(&t, &other, &[(mp.clone(), ov.clone())]), ov);
        // A non-matching override is ignored, and without per-volume stores the default it is.
        let r = store_root_for(&t, &other, &[(PathBuf::from("/nonexistent-mp"), ov)]);
        assert_eq!(r, other);
        assert!(!mp.join(".mmrc-store").exists());
    }

    #[test]
    fn unwritable_dir_is_not_a_store_root() {
        let td = tempfile::tempdir().unwrap();
        let d = td.path().join("ro");
        fs::create_dir(&d).unwrap();
        crate::sys::fs::set_mode(&d, 0o555).unwrap();
        let probe = d.join("p");
        if fs::write(&probe, b"").is_ok() {
            let _ = fs::remove_file(probe);
        } else {
            assert!(!writable_dir(&d));
        }
        crate::sys::fs::set_mode(&d, 0o755).unwrap();
        assert!(writable_dir(&d));
    }

    /// Manifests with no entries left pile up past the cap. They must go, not every live
    /// entry.
    #[test]
    fn orphan_manifests_evicted_not_live_entries() {
        let (td, s) = store(20_000);
        let mut live = Vec::new();
        for i in 0..3u8 {
            let src = td.path().join(format!("b{i}"));
            fs::write(&src, vec![i; 1000]).unwrap();
            let d = s.put_blob(&src).unwrap();
            let k = [i; 32];
            let pk = [50 + i; 32];
            let mut e = entry(&s, vec![("o".into(), d, false)]);
            e.prekey = Some(pk);
            s.put(&k, &e).unwrap();
            s.add_manifest(&pk, &e.manifest).unwrap();
            live.push((k, pk));
        }
        // Manifests of pre-keys whose entries are long gone: well over the cap on their own.
        let big = DepInfo {
            files: (0..200)
                .map(|i| format!("/w/src/file{i}.rs").into())
                .collect(),
            env: vec![],
        };
        let old = SystemTime::now() - Duration::from_secs(1000);
        for i in 0..40u8 {
            let pk = [100u8.wrapping_add(i); 32];
            s.add_manifest(&pk, &big).unwrap();
            let f = fs::File::options()
                .write(true)
                .open(s.manifest_path(&pk))
                .unwrap();
            f.set_modified(old).unwrap();
        }
        assert!(s.size_bytes() > 20_000);
        s.evict_to_cap().unwrap();
        assert!(s.size_bytes() <= 20_000, "{}", s.size_bytes());
        for (k, pk) in &live {
            assert!(s.get(k).is_some(), "live entry evicted for manifest bytes");
            assert_eq!(s.manifests(pk).len(), 1, "a live entry's manifest is kept");
        }
        assert_eq!(s.bytes(), s.size_bytes(), "the pass sets the running total");
    }

    /// Manifests are LRU like entries: an old manifest goes with the entries only it leads to,
    /// and the last entry of a manifest takes the manifest with it.
    #[test]
    fn manifests_evicted_lru_with_their_entries() {
        let (td, s) = store(u64::MAX);
        let blob = |i: u8| {
            let src = td.path().join(format!("b{i}"));
            fs::write(&src, vec![i; 1000]).unwrap();
            let d = s.put_blob(&src).unwrap();
            fs::remove_file(&src).unwrap();
            d
        };
        let put = |k: [u8; 32], pk: [u8; 32], d: Digest| {
            let mut e = entry(&s, vec![("o".into(), d, false)]);
            e.prekey = Some(pk);
            e.manifest.files = vec![format!("{}.rs", k[0]).into()];
            s.put(&k, &e).unwrap();
            s.add_manifest(&pk, &e.manifest).unwrap();
        };
        let set = |p: PathBuf, secs: u64| {
            let t = SystemTime::now() - Duration::from_secs(10_000 - secs);
            fs::File::options()
                .write(true)
                .open(p)
                .unwrap()
                .set_modified(t)
                .unwrap();
        };
        // Pre-key A: one old manifest, two entries used more recently than it.
        let (pa, pb) = ([0xa0; 32], [0xb0; 32]);
        put([1; 32], pa, blob(1));
        put([2; 32], pa, blob(2));
        // Pre-key B: one entry, the oldest item of all, and a newer manifest.
        put([3; 32], pb, blob(3));
        set(s.manifest_path(&pa), 100);
        set(s.entry_path(&[1; 32]), 200);
        set(s.entry_path(&[2; 32]), 300);
        set(s.entry_path(&[3; 32]), 10);
        set(s.manifest_path(&pb), 400);
        s.recount();
        let total = s.size_bytes();
        // Room for all but about one blob: the oldest item (B's entry) goes, and with it B's
        // manifest (its last entry).
        s.evict_to(|_| total - 500).unwrap();
        assert!(s.get(&[3; 32]).is_none());
        assert!(
            !s.manifest_path(&pb).exists(),
            "B's last entry took its manifest"
        );
        assert!(s.manifest_path(&pa).exists());
        // Less room: A's manifest is next and takes both its entries, though they are newer.
        let total = s.size_bytes();
        s.evict_to(|_| total - 500).unwrap();
        assert!(!s.manifest_path(&pa).exists());
        assert!(!s.entry_path(&[1; 32]).exists());
        assert!(!s.entry_path(&[2; 32]).exists());
        assert_eq!(s.size_bytes(), 0);
    }

    #[test]
    fn hit_refreshes_its_manifest() {
        let (td, s) = store(u64::MAX);
        let src = td.path().join("b");
        fs::write(&src, b"x").unwrap();
        let d = s.put_blob(&src).unwrap();
        let pk = [9; 32];
        let mut e = entry(&s, vec![("o".into(), d, false)]);
        e.prekey = Some(pk);
        s.put(&[1; 32], &e).unwrap();
        s.add_manifest(&pk, &e.manifest).unwrap();
        let old = SystemTime::now() - Duration::from_secs(5000);
        fs::File::options()
            .write(true)
            .open(s.manifest_path(&pk))
            .unwrap()
            .set_modified(old)
            .unwrap();
        assert!(s.get(&[1; 32]).is_some());
        let m = fs::metadata(s.manifest_path(&pk))
            .unwrap()
            .modified()
            .unwrap();
        assert!(m > old + Duration::from_secs(4000));
    }

    #[test]
    fn running_total_tracks_writes() {
        let (td, s) = store(10_000);
        assert_eq!(s.bytes(), 0);
        let src = td.path().join("b");
        fs::write(&src, vec![1u8; 4000]).unwrap();
        let d = s.put_blob(&src).unwrap();
        assert_eq!(s.bytes(), 4000);
        s.put_blob(&src).unwrap();
        assert_eq!(s.bytes(), 4000, "a deduplicated blob adds nothing");
        let mut e = entry(&s, vec![("o".into(), d, false)]);
        e.prekey = Some([2; 32]);
        s.put(&[1; 32], &e).unwrap();
        s.add_manifest(&[2; 32], &e.manifest).unwrap();
        assert_eq!(s.bytes(), s.size_bytes());
        assert!(!s.over_cap());
        fs::write(&src, vec![2u8; 7000]).unwrap();
        s.put_blob(&src).unwrap();
        // Charged what no other file shares: the source cloned shares the new blob's blocks.
        fs::remove_file(&src).unwrap();
        s.refresh_charges();
        assert!(s.over_cap());
    }

    /// Pre-deploy fix 2: a pass adjusts the running total by what it found and freed, so
    /// writes made while it runs are not lost from the total.
    #[test]
    fn eviction_pass_keeps_writes_made_during_it() {
        let (td, s) = store(u64::MAX);
        let src = td.path().join("b1");
        fs::write(&src, vec![1u8; 3000]).unwrap();
        let d = s.put_blob(&src).unwrap();
        let mut e = entry(&s, vec![("o".into(), d, false)]);
        e.prekey = Some([2; 32]);
        s.put(&[1; 32], &e).unwrap();
        s.add_manifest(&[2; 32], &e.manifest).unwrap();
        let during = td.path().join("b2");
        fs::write(&during, vec![2u8; 5000]).unwrap();
        // The limit is asked for after the walk: write then, as an ingest would mid-pass.
        s.evict_to(|total| {
            s.put_blob(&during).unwrap();
            total
        })
        .unwrap();
        assert_eq!(
            s.bytes(),
            s.size_bytes(),
            "a write during the pass was lost"
        );
    }

    /// A pass of a store
    /// under its cap deletes nothing, however much is written while it runs. It frees what it
    /// owed when it read the total, not the bytes written meanwhile out of older entries.
    #[test]
    fn eviction_pass_frees_only_what_it_owed() {
        let (td, s) = store(1 << 30);
        let src = td.path().join("b1");
        fs::write(&src, vec![1u8; 3000]).unwrap();
        let d = s.put_blob(&src).unwrap();
        let mut e = entry(&s, vec![("o".into(), d, false)]);
        e.prekey = Some([2; 32]);
        s.put(&[1; 32], &e).unwrap();
        s.add_manifest(&[2; 32], &e.manifest).unwrap();
        let during = td.path().join("b2");
        fs::write(&during, vec![2u8; 5000]).unwrap();
        // A write between the limit being read and the deletions, as an ingest (or a test
        // seeding the store just opened) does while the open-time pass runs.
        let freed = s
            .evict_to(|total| {
                let d2 = s.put_blob(&during).unwrap();
                let e2 = entry(&s, vec![("o".into(), d2, false)]);
                s.put(&[3; 32], &e2).unwrap();
                eviction_limit(s.cap_bytes(), total, None, 0)
            })
            .unwrap();
        assert_eq!(freed, 0, "a store under its cap lost bytes");
        assert!(s.get(&[1; 32]).is_some(), "the older entry was evicted");
        assert_eq!(s.manifests(&[2; 32]), vec![e.manifest.clone()]);
        assert!(s.get(&[3; 32]).is_some());
    }

    /// Set `p`'s mtime to `age` ago.
    fn age(p: &Path, age: Duration) {
        fs::File::options()
            .write(true)
            .open(p)
            .unwrap()
            .set_modified(SystemTime::now() - age)
            .unwrap();
    }

    /// A root holding the user's own files (a `[[store]]` root set to a shared
    /// volume) is not taken over: not made private, nothing created in it, and its `tmp/` is
    /// left alone.
    #[test]
    fn open_leaves_a_root_holding_the_users_files_alone() {
        let td = tempfile::tempdir().unwrap();
        let data = td.path().join("data");
        fs::create_dir_all(data.join("tmp")).unwrap();
        fs::write(data.join("notes.txt"), "mine").unwrap();
        let old = data.join("tmp/scratch.bin");
        fs::write(&old, "mine").unwrap();
        age(&old, Duration::from_secs(2 * 3600));
        crate::sys::fs::set_mode(&data, 0o755).unwrap();
        let _ = Store::open(&data, u64::MAX);
        assert!(old.exists(), "the user's old tmp file was deleted");
        let mode = fs::metadata(&data).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o755, "the user's dir was made private");
        assert!(
            !data.join("blobs").exists(),
            "a store was made in the user's dir"
        );
    }

    /// A store from before markers (nothing in it but a store's own files) is
    /// taken over and marked.
    #[test]
    fn open_takes_over_an_unmarked_store() {
        let td = tempfile::tempdir().unwrap();
        let old = td.path().join("old");
        fs::create_dir_all(old.join("blobs/ab")).unwrap();
        fs::create_dir_all(old.join("entries")).unwrap();
        fs::create_dir_all(old.join("tmp")).unwrap();
        fs::write(old.join("tmp/123-4"), "half").unwrap();
        fs::write(old.join("tmp/old-123-4"), "loaded").unwrap();
        fs::write(old.join(SCRUB_CURSOR), "").unwrap();
        fs::create_dir_all(old.join("sealed/entries/cd")).unwrap();
        Store::open(&old, u64::MAX).unwrap();
        assert!(crate::fsutil::dir_marker_matches(&old, STORE_MARKER));
        // A sealed tree holding anything but its parts and shards is someone else's.
        for odd in ["sealed/notes", "sealed/blobs/notes"] {
            let other = td.path().join(odd.replace('/', "-"));
            fs::create_dir_all(other.join("sealed/blobs")).unwrap();
            fs::write(other.join(odd), "mine").unwrap();
            assert!(check_store_root(&other).is_err(), "{odd}");
        }
    }

    /// A store whose `tmp` is a symlink: the files it leads to are not the
    /// store's, and stay.
    #[test]
    fn clean_tmp_does_not_follow_a_symlinked_tmp() {
        let td = tempfile::tempdir().unwrap();
        let root = td.path().join("s");
        drop(Store::open(&root, u64::MAX).unwrap());
        let elsewhere = td.path().join("scratch");
        fs::create_dir(&elsewhere).unwrap();
        let old = elsewhere.join("old.txt");
        fs::write(&old, "mine").unwrap();
        age(&old, Duration::from_secs(2 * 3600));
        fs::remove_dir(root.join("tmp")).unwrap();
        crate::sys::fs::symlink(&elsewhere, root.join("tmp")).unwrap();
        if let Ok(s) = Store::open(&root, u64::MAX) {
            let _ = s.clean_tmp(Duration::ZERO);
        }
        assert!(old.exists(), "a file behind a symlinked tmp was deleted");
    }

    /// Files gone from under the index (`mmrc clean` before its recount)
    /// cost the pass nothing: what it owed for them is not taken out of live entries.
    #[test]
    fn eviction_does_not_charge_vanished_files_to_live_entries() {
        let (_td, s) = store(u64::MAX);
        for k in 1..=3u8 {
            s.put(&[k; 32], &entry(&s, vec![])).unwrap();
            age(
                &s.entry_path(&[k; 32]),
                Duration::from_secs(4000 - 1000 * k as u64),
            );
        }
        s.recount();
        let one = fs::metadata(s.entry_path(&[1; 32])).unwrap().len();
        fs::remove_file(s.entry_path(&[1; 32])).unwrap();
        let total = s.bytes();
        // Over by one entry: the one already gone.
        s.evict_to(|_| total - one).unwrap();
        assert!(
            s.get(&[2; 32]).is_some(),
            "a live entry paid for a vanished one"
        );
        assert!(s.get(&[3; 32]).is_some());
    }

    /// A store temp file is created only where none is, so a name another
    /// writer has (a second host's daemon with the same pid on a shared volume) is never
    /// truncated or renamed into place.
    #[test]
    fn store_temp_files_never_take_another_writers() {
        let (td, s) = store(u64::MAX);
        let n = TMP_COUNTER.load(Ordering::Relaxed);
        let names: Vec<PathBuf> = (n..n + 2000)
            .map(|i| s.root().join("tmp").join(format!("{}{i}", tmp_prefix())))
            .collect();
        for p in &names {
            fs::write(p, "another writer's").unwrap();
        }
        // Each write passes over the names taken (a few, then gives up: an error, not a file
        // of someone else's).
        let taken = |r: io::Result<()>| {
            assert!(
                r.as_ref()
                    .err()
                    .is_none_or(|e| e.kind() == io::ErrorKind::AlreadyExists),
                "{r:?}"
            )
        };
        taken(s.put(&[1; 32], &entry(&s, vec![])));
        taken(s.add_manifest(&[2; 32], &DepInfo::default()));
        let src = td.path().join("b");
        fs::write(&src, "blob").unwrap();
        taken(s.put_blob(&src).map(|_| ()));
        for p in &names {
            assert_eq!(
                fs::read_to_string(p).unwrap(),
                "another writer's",
                "{}",
                p.display()
            );
        }
        // One name taken is passed over.
        for p in &names {
            fs::remove_file(p).unwrap();
        }
        let n = TMP_COUNTER.load(Ordering::Relaxed);
        let next = s.root().join("tmp").join(format!("{}{n}", tmp_prefix()));
        fs::write(&next, "another writer's").unwrap();
        s.put(&[3; 32], &entry(&s, vec![])).unwrap();
        assert_eq!(fs::read_to_string(&next).unwrap(), "another writer's");
    }

    /// At open, `tmp/` files older than an hour (a crashed daemon's) are removed;
    /// younger ones (a write that may be in progress) stay.
    #[test]
    fn stale_store_tmp_removed_at_open() {
        let td = tempfile::tempdir().unwrap();
        let root = td.path().join("s");
        fs::create_dir_all(root.join("tmp")).unwrap();
        let (old, young) = (root.join("tmp/99999999-1"), root.join("tmp/99999999-2"));
        fs::write(&old, b"crashed").unwrap();
        fs::write(&young, b"in progress").unwrap();
        age(&old, Duration::from_secs(2 * 3600));
        age(&young, Duration::from_secs(600));
        let s = Store::open(&root, u64::MAX).unwrap();
        assert!(!old.exists(), "a 2 h old tmp file survived open");
        assert!(young.exists(), "a 10 min old tmp file was removed");
        assert_eq!(s.clean_tmp(Duration::from_secs(300)).unwrap(), 1);
        assert!(!young.exists());
    }

    /// A store temp file cloned from an old file is dated now: a sweep of `tmp/` by another
    /// daemon sharing the store leaves it while it is in use.
    #[test]
    fn cloned_tmp_is_dated_now() {
        let (td, s) = store(u64::MAX);
        let src = td.path().join("old");
        fs::write(&src, b"an old output").unwrap();
        age(&src, Duration::from_secs(2 * 3600));
        let (tmp, _) = s.clone_to_tmp(&src, &|| {}).unwrap();
        let made = mtime(&fs::metadata(&tmp).unwrap());
        let old = SystemTime::now().duration_since(made).unwrap_or_default();
        assert!(old < Duration::from_secs(600), "{old:?}");
        fs::remove_file(tmp).unwrap();
    }

    /// Flip the first byte of blob `d`, keeping its size.
    fn corrupt_blob(s: &Store, d: &Digest) -> Vec<u8> {
        let p = s.blob_path(d);
        crate::sys::fs::set_mode(&p, 0o644).unwrap();
        let mut b = fs::read(&p).unwrap();
        b[0] ^= 0x20;
        fs::write(&p, &b).unwrap();
        crate::sys::fs::set_mode(&p, BLOB_MODE).unwrap();
        b
    }

    /// A blob corrupted in place, size unchanged, passes the size check
    /// and a clone restore serves it (the documented gap). A scrub step that covers it removes
    /// it and every entry naming it, so the next lookup misses (and the unit compiles).
    #[test]
    fn scrub_detects_same_size_corruption() {
        let (td, s) = store(u64::MAX);
        let put = |name: &str, body: &[u8], key: u8| {
            let src = td.path().join(name);
            fs::write(&src, body).unwrap();
            let d = s.put_blob(&src).unwrap();
            let mut e = entry(&s, vec![("o".into(), d, false)]);
            e.prekey = Some([key + 100; 32]);
            s.put(&[key; 32], &e).unwrap();
            s.add_manifest(&[key + 100; 32], &e.manifest).unwrap();
            d
        };
        let bad = put("a", b"the compiled output of a", 1);
        let good = put("b", b"the compiled output of b", 2);
        let served = corrupt_blob(&s, &bad);
        assert!(
            s.get(&[1; 32]).is_some(),
            "the size check sees nothing wrong"
        );
        let dst = td.path().join("restored");
        if cfg!(target_os = "macos") {
            // A clone restore is not hashed: the corrupt bytes are served.
            s.restore_blob(&bad, &dst, false).unwrap();
            assert_eq!(fs::read(&dst).unwrap(), served);
        }
        let mut cursor = ScrubCursor::default();
        let r = s.scrub_step(u64::MAX, &mut cursor).unwrap();
        assert_eq!(r.corrupt, 1, "{r:?}");
        assert_eq!(r.blobs, 2, "{r:?}");
        assert!(r.wrapped, "{r:?}");
        assert!(
            s.get(&[1; 32]).is_none(),
            "the entry naming it is still there"
        );
        assert!(!s.has_blob(&bad));
        assert!(s.get(&[2; 32]).is_some(), "a healthy entry went");
        assert!(s.has_blob(&good));
        assert_eq!(s.bytes(), s.size_bytes(), "running total");
        // The next pass finds nothing.
        let r = s.scrub_step(u64::MAX, &mut cursor).unwrap();
        assert_eq!((r.blobs, r.corrupt), (1, 0), "{r:?}");
    }

    /// A step reads about its budget (whole blobs), the cursor moves on in digest order
    /// and goes back to the start after the last blob, and it survives a reopen.
    #[test]
    fn scrub_cursor_follows_budget_and_persists() {
        let (td, s) = store(u64::MAX);
        let mut blobs = Vec::new();
        for i in 0..5u8 {
            let src = td.path().join(format!("b{i}"));
            fs::write(&src, vec![i; 1000]).unwrap();
            blobs.push(s.put_blob(&src).unwrap());
        }
        blobs.sort();
        let mut c = ScrubCursor::default();
        let r = s.scrub_step(1500, &mut c).unwrap();
        assert_eq!((r.blobs, r.bytes, r.wrapped), (2, 2000, false), "{r:?}");
        assert_eq!(c.after, Some(blobs[1]));
        s.save_scrub_cursor(&c).unwrap();
        assert_eq!(s.load_scrub_cursor(), c);
        let r = s.scrub_step(1, &mut c).unwrap();
        assert_eq!((r.blobs, r.wrapped), (1, false), "{r:?}");
        assert_eq!(c.after, Some(blobs[2]));
        let r = s.scrub_step(u64::MAX, &mut c).unwrap();
        assert_eq!((r.blobs, r.corrupt, r.wrapped), (2, 0, true), "{r:?}");
        assert_eq!(c, ScrubCursor::default());
        // One blob a step: the step that reads the last one wraps.
        for (i, d) in blobs.iter().enumerate() {
            let r = s.scrub_step(1, &mut c).unwrap();
            assert_eq!((r.blobs, r.wrapped), (1, i == 4), "step {i}: {r:?}");
            if i < 4 {
                assert_eq!(c.after, Some(*d));
            }
        }
        assert_eq!(c, ScrubCursor::default());
        let fresh = Store::open(&td.path().join("other"), u64::MAX).unwrap();
        assert_eq!(fresh.load_scrub_cursor(), ScrubCursor::default());
    }

    /// The private bytes of a file are what deleting it frees: all of a fresh one,
    /// none of one whose blocks a clone shares, none of one with another hard link.
    ///
    /// Each file is synced before it is measured, so the figure is APFS's settled one, not
    /// whatever accounting a busy volume may still have in flight; each check states the
    /// figures it saw, and the clone's is checked as the stop rule uses it (under a tenth).
    #[cfg(target_os = "macos")]
    #[test]
    fn private_bytes_excludes_shared_blocks() {
        const LEN: u64 = 1 << 20;
        let td = tempfile::tempdir().unwrap();
        let (a, b, c) = (
            td.path().join("a"),
            td.path().join("b"),
            td.path().join("c"),
        );
        let sync = |p: &Path| fs::File::open(p).unwrap().sync_all().unwrap();
        fs::write(&a, vec![3u8; LEN as usize]).unwrap();
        sync(&a);
        let alone = private_bytes(&a);
        assert!(
            alone.is_some_and(|n| n >= LEN),
            "a fresh {LEN}-byte file: private {alone:?}"
        );
        crate::fsutil::clone_file_raw(&a, &b).unwrap();
        sync(&a);
        sync(&b);
        let (pa, pb) = (private_bytes(&a), private_bytes(&b));
        assert!(
            pa.is_some_and(|n| n < LEN / 10) && pb.is_some_and(|n| n < LEN / 10),
            "a file and its clone share their blocks: private {pa:?} and {pb:?} of {LEN}"
        );
        fs::hard_link(&b, &c).unwrap();
        assert_eq!(private_bytes(&c), Some(0), "a file with another hard link");
    }

    /// Eviction charges a blob the bytes no other file shares: a blob whose blocks a live
    /// clone (an output in a target dir) shares is kept, whatever the cap, since deleting it
    /// frees nothing; once the clone is gone, the next pass measures it again and it goes.
    #[test]
    fn eviction_keeps_blobs_live_clones_share() {
        let (td, s) = store(0);
        let out = td.path().join("liba.rlib");
        fs::write(&out, vec![5u8; 1 << 20]).unwrap();
        let d = s.put_blob(&out).unwrap();
        let p = s.blob_path(&d);
        let shared = private_bytes(&p).is_some_and(|n| n < (1 << 20) / 10);
        s.put(&[1; 32], &entry(&s, vec![("o".into(), d, false)]))
            .unwrap();
        let own = td.path().join("own.o");
        fs::write(&own, vec![6u8; 1 << 16]).unwrap();
        let o = s.put_blob(&own).unwrap();
        s.put(&[2; 32], &entry(&s, vec![("o".into(), o, false)]))
            .unwrap();
        fs::remove_file(&own).unwrap();
        s.refresh_charges();
        if !shared {
            // No clones here: every blob is the store's alone, and all of it goes.
            s.evict_to_cap().unwrap();
            assert!(s.get(&[1; 32]).is_none());
            return;
        }
        assert!(
            s.charged() < s.bytes() - (1 << 20) * 9 / 10,
            "the clone's blocks charged"
        );
        s.evict_to_cap().unwrap();
        assert!(
            s.get(&[1; 32]).is_some(),
            "a blob a live clone shares was evicted"
        );
        assert!(s.get(&[2; 32]).is_none(), "the store's own blob stayed");
        fs::remove_file(&out).unwrap();
        s.evict_to_cap().unwrap();
        assert!(s.get(&[1; 32]).is_none(), "its own once the clone went");
        assert_eq!((s.bytes(), s.charged()), (0, 0));
    }

    /// Segmented LRU: entries put and never hit (one-off outputs) go before an entry that was
    /// hit, however recently they were put; the walk at open finds hit entries again by their
    /// files' times.
    #[test]
    fn eviction_takes_entries_never_hit_first() {
        let (td, s) = store(u64::MAX);
        let put = |i: u8, len: usize| {
            let src = td.path().join(format!("b{i}"));
            fs::write(&src, vec![i; len]).unwrap();
            let d = s.put_blob(&src).unwrap();
            fs::remove_file(&src).unwrap();
            s.put(&[i; 32], &entry(&s, vec![("o".into(), d, false)]))
                .unwrap();
        };
        put(0, 1000);
        assert!(s.get(&[0; 32]).is_some());
        assert!(s.get(&[0; 32]).is_some());
        for i in 1..=100 {
            put(i, 10_000);
        }
        let total = s.bytes();
        s.evict_to(|_| total / 2).unwrap();
        assert!(s.get(&[0; 32]).is_some(), "the entry hit went");
        assert!(s.get(&[1; 32]).is_none(), "the oldest put went");
        assert!(s.get(&[100; 32]).is_some(), "the newest put went");
        // After a restart: a hit set its file's time well after the file was made.
        let born = fs::metadata(s.entry_path(&[0; 32])).unwrap().created();
        let Ok(born) = born else {
            return;
        };
        fs::File::options()
            .write(true)
            .open(s.entry_path(&[0; 32]))
            .unwrap()
            .set_modified(born + HIT_AFTER + Duration::from_secs(1))
            .unwrap();
        drop(s);
        let s = Store::open(&td.path().join("s"), u64::MAX).unwrap();
        assert!(s.indexed_index().entries[&[0; 32]].protected);
        let total = s.bytes();
        s.evict_to(|_| total / 4).unwrap();
        let ix = s.index();
        assert!(ix.entries.contains_key(&[0; 32]), "the entry hit went");
        assert!(ix.entries.len() < 30, "{}", ix.entries.len());
    }

    /// The protected segment holds at most its share of what a pass leaves: past it, its
    /// least recently used entries go back to probation and are evicted as such.
    #[test]
    fn protected_entries_past_their_share_go_back_to_probation() {
        let (td, s) = store(u64::MAX);
        for i in 0..10u8 {
            let src = td.path().join(format!("b{i}"));
            fs::write(&src, vec![i; 10_000]).unwrap();
            let d = s.put_blob(&src).unwrap();
            fs::remove_file(&src).unwrap();
            s.put(&[i; 32], &entry(&s, vec![("o".into(), d, false)]))
                .unwrap();
            assert!(s.get(&[i; 32]).is_some());
        }
        let total = s.bytes();
        // Room for about half: all are protected, so the oldest hits go.
        s.evict_to(|_| total / 2).unwrap();
        assert!(s.get(&[0; 32]).is_none());
        assert!(s.get(&[9; 32]).is_some());
    }

    /// The charges follow the index: a blob put from a clone is charged what it does not
    /// share, the walk at open measures every blob, and a deleted blob leaves no charge.
    #[test]
    fn charges_follow_the_index() {
        let (td, s) = store(u64::MAX);
        let out = td.path().join("out");
        fs::write(&out, vec![1u8; 1 << 20]).unwrap();
        let d = s.put_blob(&out).unwrap();
        s.put(&[1; 32], &entry(&s, vec![("o".into(), d, false)]))
            .unwrap();
        let p = s.blob_path(&d);
        let Some(private) = private_bytes(&p) else {
            assert_eq!(s.charged(), s.bytes());
            return;
        };
        let expect = s.bytes() - (1 << 20) + private;
        assert_eq!(s.charged(), expect);
        drop(s);
        let s = Store::open(&td.path().join("s"), u64::MAX).unwrap();
        s.for_each_entry(&mut |_, _| {});
        let p = s.blob_path(&d);
        assert_eq!(
            s.charged(),
            s.bytes() - (1 << 20) + private_bytes(&p).unwrap()
        );
        fs::remove_file(&out).unwrap();
        s.refresh_charges();
        assert_eq!(s.charged(), s.bytes());
        s.evict_to(|_| 0).unwrap();
        assert_eq!((s.bytes(), s.charged()), (0, 0));
    }

    /// A pass calls `measure` after each batch of 64 entries with the bytes the
    /// batch deleted, and stops deleting when it returns false.
    #[test]
    fn measured_eviction_stops_after_a_batch() {
        let (td, s) = store(u64::MAX);
        for i in 0..70u8 {
            let src = td.path().join(format!("b{i}"));
            fs::write(&src, vec![i; 1000]).unwrap();
            let d = s.put_blob(&src).unwrap();
            s.put(&[i; 32], &entry(&s, vec![("o".into(), d, false)]))
                .unwrap();
            // The blob may be a clone of it.
            fs::remove_file(&src).unwrap();
        }
        let before = s.size_bytes();
        let mut batches = Vec::new();
        let freed = s
            .evict_for_measured(Some(0), 1 << 40, &mut |b| {
                batches.push(b);
                false
            })
            .unwrap();
        assert_eq!(batches.len(), 1, "{batches:?}");
        assert_eq!(
            batches[0].bytes,
            before - s.size_bytes(),
            "the batch's bytes"
        );
        assert_eq!(freed, batches[0].bytes);
        if cfg!(target_os = "macos") {
            // Nothing shares the blobs' blocks: all of the batch is private.
            let private = batches[0].private.expect("known on APFS");
            assert!(
                private >= batches[0].bytes,
                "{private} < {}",
                batches[0].bytes
            );
        }
        let mut left = 0;
        s.for_each_entry(&mut |_, _| left += 1);
        assert_eq!(left, 70 - EVICT_BATCH, "deleted past the batch");
        // Measured and allowed to go on: everything owed goes.
        s.evict_for_measured(Some(0), 1 << 40, &mut |_| true)
            .unwrap();
        assert_eq!(s.size_bytes(), 0);
    }

    /// Beside a sealed tree, a measured pass still knows the private bytes of the plain files
    /// it deletes: the tree that lacks a file adds nothing to the tally.
    #[cfg(target_os = "macos")]
    #[test]
    fn measured_eviction_knows_private_bytes_beside_a_sealed_tree() {
        let (td, s) = store(u64::MAX);
        for i in 0..70u8 {
            let src = td.path().join(format!("b{i}"));
            fs::write(&src, vec![i; 1000]).unwrap();
            let d = s.put_blob(&src).unwrap();
            s.put(&[i; 32], &entry(&s, vec![("o".into(), d, false)]))
                .unwrap();
            fs::remove_file(&src).unwrap();
        }
        drop(s);
        let root = td.path().join("s");
        fs::create_dir_all(root.join(SEALED)).unwrap();
        let s = Store::open(&root, u64::MAX).unwrap();
        assert!(s.holds_sealed());
        let mut batches = Vec::new();
        s.evict_for_measured(Some(0), 1 << 40, &mut |b| {
            batches.push(b);
            false
        })
        .unwrap();
        assert_eq!(batches.len(), 1, "{batches:?}");
        assert!(batches[0].private.is_some(), "{batches:?}");
    }

    /// A pass takes the cap as it is, not as it was when the pass began: one lifted meanwhile
    /// (the storage folder's budget, measured after a start) keeps what is left; and while the
    /// cap waits for that budget, only the free-space floor takes anything.
    #[test]
    fn a_cap_lifted_during_a_pass_keeps_the_rest() {
        let (td, s) = store(u64::MAX);
        for i in 0..200u8 {
            let src = td.path().join(format!("b{i}"));
            fs::write(&src, vec![i; 1000]).unwrap();
            let d = s.put_blob(&src).unwrap();
            s.put(&[i; 32], &entry(&s, vec![("o".into(), d, false)]))
                .unwrap();
            fs::remove_file(&src).unwrap();
        }
        let all = s.bytes();
        s.set_cap_bytes(1);
        s.set_cap_waits(true);
        assert!(!s.over_cap());
        assert_eq!(s.evict_for(None, 0).unwrap(), 0);
        assert_eq!(s.bytes(), all);
        // Short of the floor, it gives up the shortfall all the same.
        assert!(s.evict_for(Some(0), 1000).unwrap() >= 1000);
        let left = s.bytes();
        assert!(left > all / 2, "{left} of {all}");
        s.floor_met();
        s.set_cap_waits(false);
        assert!(s.over_cap());
        s.evict_for_measured(None, 0, &mut |_| {
            s.set_cap_bytes(u64::MAX);
            true
        })
        .unwrap();
        assert!(s.bytes() < left, "it had begun");
        assert!(s.bytes() > left / 3, "{} of {left}", s.bytes());
    }

    /// Pre-deploy fix 2: a persisting shortfall is cut once; one that grows is cut by the growth.
    #[test]
    fn floor_shortfall_cut_once_then_by_its_growth() {
        let (td, s) = store(u64::MAX);
        for i in 0..20u8 {
            let src = td.path().join(format!("b{i}"));
            fs::write(&src, vec![i; 1000]).unwrap();
            let d = s.put_blob(&src).unwrap();
            s.put(&[i; 32], &entry(&s, vec![("o".into(), d, false)]))
                .unwrap();
            fs::remove_file(&src).unwrap();
        }
        let floor = 1 << 30;
        let size = s.size_bytes();
        // Eviction removes whole entries (blob and entry file): each cut rounds up to one.
        let per = size / 20;
        for _ in 0..10 {
            s.evict_for(Some(floor - 3000), floor).unwrap();
        }
        let after = s.size_bytes();
        assert!(
            (3000..3000 + per).contains(&(size - after)),
            "{size} -> {after}"
        );
        for _ in 0..10 {
            s.evict_for(Some(floor - 6000), floor).unwrap();
        }
        let later = s.size_bytes();
        assert!(
            (6000..6000 + 2 * per).contains(&(size - later)),
            "{size} -> {later}"
        );
    }

    /// A store is over its cap once it holds more than the cap, and a pass takes it under the
    /// cap by the slack: the cap is a ceiling.
    #[test]
    fn eviction_keeps_the_store_under_its_cap() {
        let (td, s) = store(u64::MAX);
        for i in 0..40u8 {
            let src = td.path().join(format!("b{i}"));
            fs::write(&src, vec![i; 1000]).unwrap();
            let d = s.put_blob(&src).unwrap();
            s.put(&[i; 32], &entry(&s, vec![("o".into(), d, false)]))
                .unwrap();
            fs::remove_file(&src).unwrap();
        }
        s.refresh_charges();
        let total = s.bytes();
        let cap = total - total / 50;
        s.set_cap_bytes(cap);
        assert!(s.over_cap(), "{total} past a cap of {cap}");
        s.evict_for(None, 0).unwrap();
        assert!(s.bytes() <= below_cap(cap), "{} of {cap}", s.bytes());
        assert!(!s.over_cap());
    }

    #[test]
    fn eviction_limit_makes_room_for_the_free_space_floor() {
        let gib = 1u64 << 30;
        // Plenty of space: the cap.
        assert_eq!(
            eviction_limit(50 * gib, 60 * gib, Some(100 * gib), 10 * gib),
            50 * gib
        );
        // 4 GiB short of the floor: the store shrinks by that much.
        assert_eq!(
            eviction_limit(50 * gib, 30 * gib, Some(6 * gib), 10 * gib),
            26 * gib
        );
        // More short than the store holds: everything goes.
        assert_eq!(eviction_limit(50 * gib, 3 * gib, Some(0), 10 * gib), 0);
        // Unknown free space: the cap.
        assert_eq!(eviction_limit(50 * gib, 60 * gib, None, 10 * gib), 50 * gib);
        assert!(free_bytes(Path::new("/")).is_some_and(|f| f > 0));
    }

    /// `for_each_entry` reads each indexed entry once, skips files that don't parse,
    /// and changes nothing.
    #[test]
    fn for_each_entry_reads_each_entry_once() {
        let (td, s) = store(u64::MAX);
        // The walk the open started is over (it reads entries too), so the count below is
        // this test's alone.
        drop(s.indexed_index());
        let src = td.path().join("f");
        fs::write(&src, b"x").unwrap();
        let d = s.put_blob(&src).unwrap();
        let e1 = entry(&s, vec![("a".into(), d, false)]);
        let e2 = Entry {
            compile_ms: 7,
            ..e1.clone()
        };
        s.put(&[1u8; 32], &e1).unwrap();
        s.put(&[2u8; 32], &e2).unwrap();
        // A corrupt entry: read, skipped, kept.
        s.put(&[4u8; 32], &e1).unwrap();
        fs::write(s.entry_path(&[4u8; 32]), b"\x01garbage").unwrap();
        s.recount();
        let mtime_before = fs::metadata(s.entry_path(&[1u8; 32]))
            .unwrap()
            .modified()
            .unwrap();
        #[cfg(feature = "test-hooks")]
        let reads = s.entry_reads();
        let mut seen = vec![];
        s.for_each_entry(&mut |k, e| seen.push((*k, e.clone())));
        seen.sort_by_key(|(k, _)| *k);
        assert_eq!(seen, [([1u8; 32], e1), ([2u8; 32], e2)]);
        #[cfg(feature = "test-hooks")]
        assert_eq!(s.entry_reads() - reads, 3, "each entry read once");
        assert!(s.entry_path(&[4u8; 32]).exists());
        assert_eq!(
            fs::metadata(s.entry_path(&[1u8; 32]))
                .unwrap()
                .modified()
                .unwrap(),
            mtime_before
        );
    }

    /// `read_entries` reads the entries of a store it doesn't open, creating
    /// nothing; corrupt files are skipped, a store without entries has none.
    #[test]
    fn read_entries_without_opening() {
        let (td, s) = store(u64::MAX);
        let e = entry(&s, vec![]);
        s.put(&[1u8; 32], &e).unwrap();
        s.put(&[2u8; 32], &e).unwrap();
        fs::write(s.entry_path(&[2u8; 32]), b"\x01garbage").unwrap();
        let mut seen = vec![];
        read_entries(s.root(), &mut |k, e| seen.push((*k, e.clone()))).unwrap();
        assert_eq!(seen, [([1u8; 32], e)]);
        let none = td.path().join("none");
        read_entries(&none, &mut |_, _| panic!("an entry")).unwrap();
        assert!(!none.exists(), "created");
    }

    /// Entries are a format byte and postcard; anything else is a miss.
    #[test]
    fn entry_format_roundtrip_and_other_format_is_miss() {
        let (td, s) = store(u64::MAX);
        let src = td.path().join("f");
        fs::write(&src, b"x").unwrap();
        let d = s.put_blob(&src).unwrap();
        let unit = UnitInfo {
            package: "app".into(),
            version: "1.0.0".into(),
            target: "app".into(),
            crate_types: vec!["bin".into()],
            profile: "dev".into(),
            features: vec!["default".into()],
        };
        let e = Entry {
            unit: Some(unit),
            remote: true,
            prekey: Some([3u8; 32]),
            ..entry(&s, vec![("o".into(), d, false)])
        };
        let k = [7u8; 32];
        s.put(&k, &e).unwrap();
        let bytes = fs::read(s.entry_path(&k)).unwrap();
        assert_eq!(bytes[0], ENTRY_FORMAT);
        assert_eq!(postcard::from_bytes::<Entry>(&bytes[1..]).unwrap(), e);
        assert_eq!(s.get(&k), Some(e.clone()));
        // An entry of another format.
        let k2 = [8u8; 32];
        s.put(&k2, &e).unwrap();
        fs::write(
            s.entry_path(&k2),
            postcard::to_extend(&e, vec![ENTRY_FORMAT + 1]).unwrap(),
        )
        .unwrap();
        assert!(s.get(&k2).is_none());
        assert!(!s.entry_path(&k2).exists(), "a miss removes the entry");
    }

    /// Eviction never deletes a pending blob; once the guard drops, the next
    /// pass does.
    #[test]
    fn pending_blob_survives_eviction() {
        let (td, s) = store(0);
        let src = td.path().join("b");
        fs::write(&src, vec![3u8; 1000]).unwrap();
        let mut held = s.pending(&[]);
        let d = held.put_blob(&src).unwrap();
        s.evict_to_cap().unwrap();
        assert!(s.has_blob(&d), "a pending blob was evicted");
        drop(held);
        s.forget_uses_for_tests();
        s.evict_to_cap().unwrap();
        assert!(!s.has_blob(&d));
        assert_eq!(s.bytes(), 0);
        // A guard over known digests holds them too.
        let d = s.put_blob(&src).unwrap();
        let held = s.pending(&[d]);
        s.evict_to_cap().unwrap();
        assert!(s.has_blob(&d));
        drop(held);
        s.forget_uses_for_tests();
        s.evict_to_cap().unwrap();
        assert!(!s.has_blob(&d));
    }

    /// Blobs only jobs use stay for the next job while the store has room: past its limit the
    /// least recently used go, in turn with the entries, and after [`UNUSED_FOR`] all do. A
    /// store opened again goes by the files' times.
    #[test]
    fn job_blobs_stay_while_there_is_room() {
        let (td, s) = store(u64::MAX);
        let ago = |secs| SystemTime::now() - Duration::from_secs(secs);
        let put = |s: &Store, i: u8| {
            let src = td.path().join(format!("b{i}"));
            fs::write(&src, vec![i; 1000]).unwrap();
            // Its bytes its own, as those of one a peer sent.
            without_clones(|| s.pending(&[]).put_blob(&src).unwrap())
        };
        let [a, b, c] = [1, 2, 3].map(|i| put(&s, i));
        s.evict_to(|t| t).unwrap();
        assert!([a, b, c].iter().all(|d| s.has_blob(d)), "there is room");

        // An entry used after `b` and before `a` and `c`.
        let e = entry(&s, vec![("o".into(), put(&s, 4), false)]);
        s.put(&[1; 32], &e).unwrap();
        {
            let mut ix = s.index();
            ix.released.insert(b, ago(3000));
            ix.entries.get_mut(&[1; 32]).unwrap().atime = ago(2000);
            ix.released.insert(a, ago(1000));
        }
        s.evict_to(|t| t - 1).unwrap();
        assert!(!s.has_blob(&b), "the least recently used goes first");
        assert!(s.has_blob(&a) && s.has_blob(&c) && s.entry_path(&[1; 32]).exists());
        s.evict_to(|t| t - 1).unwrap();
        assert!(!s.entry_path(&[1; 32]).exists(), "then the entry");
        assert!(s.has_blob(&a) && s.has_blob(&c));

        // Used again, it is kept from then on.
        s.index().released.insert(a, SystemTime::now() - UNUSED_FOR);
        s.index().released.insert(c, SystemTime::now() - UNUSED_FOR);
        drop(s.pending(&[c]));
        s.evict_to(|t| t).unwrap();
        assert!(!s.has_blob(&a), "unused for long");
        assert!(s.has_blob(&c));
        assert_eq!(s.bytes(), s.size_bytes(), "running total");

        let d = put(&s, 5);
        (fs::File::open(s.blob_path(&d)).unwrap())
            .set_modified(SystemTime::now() - UNUSED_FOR)
            .unwrap();
        s.recount();
        s.evict_to(|t| t).unwrap();
        assert!(s.has_blob(&c) && !s.has_blob(&d), "by the files' times");
    }

    #[test]
    fn dedupe_touches_blob() {
        let (td, s) = store(u64::MAX);
        let src = td.path().join("b");
        fs::write(&src, b"same bytes").unwrap();
        let d = s.put_blob(&src).unwrap();
        let old = SystemTime::now() - Duration::from_secs(5000);
        fs::File::open(s.blob_path(&d))
            .unwrap()
            .set_modified(old)
            .unwrap();
        assert_eq!(s.put_blob(&src).unwrap(), d);
        let m = fs::metadata(s.blob_path(&d)).unwrap().modified().unwrap();
        assert!(m > old + Duration::from_secs(4000), "dedupe left the mtime");
    }

    /// Blobs are installed read-only, however they arrive (put, received, or a
    /// writable one stored again), and still restore writable and evict.
    #[test]
    fn blobs_are_read_only() {
        use crate::sys::fs::PermissionsExt;
        let (td, s) = store(u64::MAX);
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let src = td.path().join("b");
        fs::write(&src, b"some bytes").unwrap();
        crate::sys::fs::set_mode(&src, 0o755).unwrap();
        let d = s.put_blob(&src).unwrap();
        assert_eq!(mode(&s.blob_path(&d)), 0o444);
        assert!(
            fs::OpenOptions::new()
                .write(true)
                .open(s.blob_path(&d))
                .is_err()
        );

        let want = *blake3::hash(b"received").as_bytes();
        let mut w = s.blob_writer(want).unwrap();
        w.write(b"received").unwrap();
        w.finish().unwrap();
        assert_eq!(mode(&s.blob_path(&want)), 0o444);

        // A blob from before (writable) is made read-only when stored again.
        fs::set_permissions(s.blob_path(&d), fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(s.put_blob(&src).unwrap(), d);
        assert_eq!(mode(&s.blob_path(&d)), 0o444);

        let out = td.path().join("out");
        s.restore_blob(&d, &out, false).unwrap();
        assert_eq!(mode(&out), 0o644);
        fs::write(&out, b"overwritten").unwrap();
        assert_eq!(fs::read(s.blob_path(&d)).unwrap(), b"some bytes");
        s.forget_uses_for_tests();
        s.evict_to(|_| 0).unwrap();
        assert!(
            !s.has_blob(&d) && !s.has_blob(&want),
            "read-only blobs evict"
        );
    }

    /// A view of a blob is a clone; without clones a hard link where `link_ok` (it outlives
    /// the blob's eviction), else a copy; executable ones are 0755; a missing blob is
    /// `NotFound`.
    #[test]
    fn view_blob_clones_links_or_copies() {
        let (td, s) = store(u64::MAX);
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let ino = |p: &Path| crate::sys::fs::stat(p).unwrap().ino;
        let src = td.path().join("b");
        fs::write(&src, b"view me").unwrap();
        let d = s.put_blob(&src).unwrap();
        let blob = s.blob_path(&d);
        let at = |n: &str| td.path().join(n);

        s.view_blob(&d, &at("clone"), true, false, false, &|| {})
            .unwrap();
        assert_eq!(fs::read(at("clone")).unwrap(), b"view me");
        assert_eq!(mode(&at("clone")), 0o755);
        s.view_blob(&d, &at("loaded"), false, true, true, &|| {})
            .unwrap();
        assert_eq!(ino(&at("loaded")), ino(&blob), "hard link first");
        s.view_blob(&d, &at("loaded-x"), true, true, true, &|| {})
            .unwrap();
        assert_eq!(ino(&at("loaded-x")), ino(&blob), "an executable one too");
        s.view_blob(&d, &at("loaded-clone"), false, false, true, &|| {})
            .unwrap();
        assert_ne!(
            ino(&at("loaded-clone")),
            ino(&blob),
            "no link where links aren't ok"
        );
        without_clones(|| {
            s.view_blob(&d, &at("link"), false, true, false, &|| {})
                .unwrap();
            s.view_blob(&d, &at("copy"), false, false, false, &|| {})
                .unwrap();
            s.view_blob(&d, &at("xcopy"), true, false, false, &|| {})
                .unwrap();
        });
        assert_eq!(ino(&at("link")), ino(&blob), "hard link");
        assert_ne!(ino(&at("copy")), ino(&blob), "copy");
        assert_eq!(fs::read(at("copy")).unwrap(), b"view me");
        assert_eq!(mode(&at("xcopy")), 0o755);
        let e = s.view_blob(&[9; 32], &at("none"), false, true, true, &|| {});
        assert_eq!(e.unwrap_err().kind(), io::ErrorKind::NotFound);
        s.forget_uses_for_tests();
        s.evict_to(|_| 0).unwrap();
        assert!(!s.has_blob(&d));
        assert_eq!(fs::read(at("link")).unwrap(), b"view me");
    }

    #[test]
    fn truncated_blob_is_a_miss() {
        let (td, s) = store(u64::MAX);
        let src = td.path().join("b");
        fs::write(&src, vec![5u8; 100]).unwrap();
        let d = s.put_blob(&src).unwrap();
        let k = [1u8; 32];
        s.put(&k, &entry(&s, vec![("o".into(), d, false)])).unwrap();
        assert!(s.get(&k).is_some());
        use crate::sys::fs::PermissionsExt;
        fs::set_permissions(s.blob_path(&d), fs::Permissions::from_mode(0o644)).unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(s.blob_path(&d))
            .unwrap()
            .set_len(40)
            .unwrap();
        assert!(s.get(&k).is_none());
        assert!(!s.entry_path(&k).exists(), "the entry is removed");
    }

    /// A blob gone bad in place, size unchanged, is replaced by the next put of its bytes,
    /// read-only, counted once.
    #[test]
    fn put_again_repairs_a_same_size_corrupt_blob() {
        let (td, s) = store(u64::MAX);
        let src = td.path().join("a");
        fs::write(&src, b"the compiled output").unwrap();
        let d = s.put_blob(&src).unwrap();
        let total = s.bytes();
        corrupt_blob(&s, &d);
        assert_eq!(s.put_blob(&src).unwrap(), d);
        let blob = s.blob_path(&d);
        assert_eq!(fs::read(&blob).unwrap(), b"the compiled output");
        let mode = fs::metadata(&blob).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, BLOB_MODE);
        assert_eq!(s.bytes(), total);
    }

    #[test]
    fn install_blob_counts_once_under_race() {
        let (td, s) = store(u64::MAX);
        let data = vec![9u8; 4321];
        let d = crate::hashcache::hash_bytes(&data);
        let before = s.bytes();
        let created: usize = std::thread::scope(|sc| {
            let hs: Vec<_> = (0..8)
                .map(|i| {
                    let (s, data) = (&s, &data);
                    let tmp = td.path().join(format!("t{i}"));
                    sc.spawn(move || {
                        fs::write(&tmp, data).unwrap();
                        let made = s.install_blob(&tmp, &d, data.len() as u64, false).unwrap();
                        let _ = fs::remove_file(&tmp);
                        usize::from(made)
                    })
                })
                .collect();
            hs.into_iter().map(|h| h.join().unwrap()).sum()
        });
        assert_eq!(created, 1, "exactly one install creates the blob");
        assert_eq!(s.bytes() - before, data.len() as u64);
        assert_eq!(fs::read(s.blob_path(&d)).unwrap(), data);
    }

    /// Blobs are stored, evicted and found corrupt at once: afterwards the index says what is on
    /// the disk, and no blob an ingest held is gone.
    #[test]
    fn installs_race_evictions_and_corrupt_blobs() {
        let (td, s) = store(u64::MAX);
        s.wait_indexed();
        let stop = AtomicBool::new(false);
        std::thread::scope(|sc| {
            let writers: Vec<_> = (0..6u8)
                .map(|w| {
                    let (s, td) = (&s, &td);
                    sc.spawn(move || {
                        for i in 0..60u8 {
                            // Every blob is stored by several threads.
                            let src = td.path().join(format!("w{w}-{i}"));
                            fs::write(&src, vec![i % 20; 3000]).unwrap();
                            let mut held = s.pending(&[]);
                            let d = held.put_blob(&src).unwrap();
                            assert!(s.blob_path(&d).exists(), "gone while held");
                            s.put(
                                &[w * 40 + i % 40; 32],
                                &entry(s, vec![("o".into(), d, false)]),
                            )
                            .unwrap();
                            fs::remove_file(&src).unwrap();
                        }
                    })
                })
                .collect();
            sc.spawn(|| {
                while !stop.load(Ordering::Relaxed) {
                    s.evict_to(|t| t / 2).unwrap();
                    std::thread::sleep(Duration::from_millis(1));
                }
            });
            let ended: Vec<_> = writers.into_iter().map(|h| h.join()).collect();
            stop.store(true, Ordering::Relaxed);
            for e in ended {
                e.unwrap();
            }
        });
        assert_eq!(s.bytes(), s.size_bytes(), "index and disk differ");
        assert!(s.index().pending.is_empty());
        let blobs: Vec<Digest> = s.index().blobs.keys().copied().collect();
        for d in blobs {
            assert!(s.blob_path(&d).exists());
        }
        assert_eq!(fs::read_dir(td.path().join("s/tmp")).unwrap().count(), 0);
    }

    /// Where there are no clones, `put_blob` stores the digest of the bytes it copied (hashed
    /// as they were copied, not read again).
    #[test]
    fn put_blob_by_copy_keeps_the_copy_digest() {
        let (td, s) = store(u64::MAX);
        let src = td.path().join("f");
        let body: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
        fs::write(&src, &body).unwrap();
        let d = without_clones(|| s.put_blob(&src)).unwrap();
        assert_eq!(d, crate::hashcache::hash_bytes(&body));
        assert_eq!(fs::read(s.blob_path(&d)).unwrap(), body);
        assert_eq!(s.bytes(), body.len() as u64);
    }

    /// Files in `dir` whose name starts with `prefix`.
    fn named_like(dir: &Path, prefix: &str) -> Vec<PathBuf> {
        (fs::read_dir(dir).unwrap().flatten())
            .map(|e| e.path())
            .filter(|p| {
                (p.file_name().and_then(|n| n.to_str())).is_some_and(|n| n.starts_with(prefix))
            })
            .collect()
    }

    /// A plain-copy restore checks what it copied against the digest. A healthy blob is
    /// restored; a blob corrupted in place (size kept) fails with `InvalidData`, leaves
    /// nothing at the destination or beside it, and is dropped with every entry naming it,
    /// so the unit compiles and stores a good blob again (not the same corrupt one, which a
    /// size check would keep).
    #[test]
    fn plain_copy_restore_checks_digest() {
        let (td, s) = store(u64::MAX);
        let put = |name: &str, body: &[u8], key: u8| {
            let src = td.path().join(name);
            fs::write(&src, body).unwrap();
            let d = s.put_blob(&src).unwrap();
            s.put(&[key; 32], &entry(&s, vec![("o".into(), d, false)]))
                .unwrap();
            d
        };
        let good = put("a", b"the compiled output of a", 1);
        let bad = put("b", b"the compiled output of b", 2);
        // A second entry naming the corrupt blob.
        s.put(&[3; 32], &entry(&s, vec![("p".into(), bad, true)]))
            .unwrap();
        let out = td.path().join("out");
        fs::create_dir(&out).unwrap();
        let ok = out.join("a");
        assert_eq!(s.plain_copied_bytes(), 0);
        without_clones(|| s.restore_blob(&good, &ok, false)).unwrap();
        assert_eq!(fs::read(&ok).unwrap(), b"the compiled output of a");
        // A copy on the store's own drive (a filesystem without clones) is no
        // copy between drives: not counted.
        assert_eq!(s.plain_copied_bytes(), 0);
        // What restores copied to another drive instead of cloning is counted.
        let other = out.join("a2");
        across_devices(|| without_clones(|| s.restore_blob(&good, &other, false))).unwrap();
        assert_eq!(s.plain_copied_bytes(), 24);
        corrupt_blob(&s, &bad);
        let dst = out.join("b");
        let err = without_clones(|| s.restore_blob(&bad, &dst, false)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{err}");
        assert!(!dst.exists(), "nothing restored");
        assert!(named_like(&out, "b.mmrc-tmp").is_empty(), "no temp left");
        assert!(!s.has_blob(&bad), "the corrupt blob is still stored");
        assert!(s.get(&[2; 32]).is_none() && s.get(&[3; 32]).is_none());
        assert!(s.get(&[1; 32]).is_some(), "a healthy entry went");
        assert_eq!(s.bytes(), s.size_bytes(), "running total");
        // The recompile stores the right bytes under the digest again.
        let again = put("b2", b"the compiled output of b", 2);
        assert_eq!(again, bad);
        without_clones(|| s.restore_blob(&bad, &dst, false)).unwrap();
        assert_eq!(fs::read(&dst).unwrap(), b"the compiled output of b");
    }

    /// An entry file that can't be read for a reason other than being gone (here: no
    /// permission) is a miss but stays indexed, so its blobs keep their references and the
    /// next eviction pass doesn't delete them as unused. One that is gone is forgotten.
    #[test]
    fn unreadable_entry_misses_but_stays_indexed() {
        let (td, s) = store(u64::MAX);
        let src = td.path().join("b");
        fs::write(&src, vec![5u8; 100]).unwrap();
        let d = s.put_blob(&src).unwrap();
        let k = [1u8; 32];
        s.put(&k, &entry(&s, vec![("o".into(), d, false)])).unwrap();
        let total = s.bytes();
        let p = s.entry_path(&k);
        let entry_len = fs::metadata(&p).unwrap().len();
        crate::sys::fs::set_mode(&p, 0o000).unwrap();
        if fs::read(&p).is_ok() {
            // Running as root: permissions don't stop a read.
            return;
        }
        assert!(s.get(&k).is_none());
        assert_eq!(s.bytes(), total, "the entry left the running total");
        s.evict_to(|t| t).unwrap();
        assert!(s.has_blob(&d), "its blob was evicted as unused");
        crate::sys::fs::set_mode(&p, 0o644).unwrap();
        assert!(s.get(&k).is_some(), "readable again: a hit");
        fs::remove_file(&p).unwrap();
        assert!(s.get(&k).is_none());
        assert_eq!(s.bytes(), total - entry_len, "a gone entry stays indexed");
    }

    /// A file macOS keeps from the program is not a bad one; one whose mode forbids reading is.
    #[test]
    fn a_denied_drive_does_not_make_blobs_corrupt() {
        let e = |code| io::Error::from_raw_os_error(code);
        assert_eq!(kept_from_us(&e(libc::EPERM)), cfg!(target_os = "macos"));
        assert!(!kept_from_us(&e(libc::EACCES)));
        assert!(!kept_from_us(&e(libc::EIO)));
    }

    /// A blob the scrubber can't read (an I/O error, here no permission) is treated as
    /// corrupt: removed with its entries, and the step goes on.
    #[test]
    fn scrub_drops_unreadable_blob() {
        let (td, s) = store(u64::MAX);
        let src = td.path().join("b");
        fs::write(&src, b"unreadable").unwrap();
        let d = s.put_blob(&src).unwrap();
        s.put(&[1; 32], &entry(&s, vec![("o".into(), d, false)]))
            .unwrap();
        let p = s.blob_path(&d);
        crate::sys::fs::set_mode(&p, 0o000).unwrap();
        if fs::read(&p).is_ok() {
            // Running as root: permissions don't stop a read.
            return;
        }
        let mut c = ScrubCursor::default();
        let r = s.scrub_step(u64::MAX, &mut c).unwrap();
        assert_eq!((r.corrupt, r.wrapped), (1, true), "{r:?}");
        assert!(!s.has_blob(&d));
        assert!(s.get(&[1; 32]).is_none());
        assert_eq!(s.bytes(), s.size_bytes(), "running total");
    }

    /// Blobs a guard takes hold of after it was made ([`PendingGuard::hold`], a remote job's
    /// outputs before they are pulled) survive eviction until it drops.
    #[test]
    fn held_blob_survives_eviction() {
        let (_td, s) = store(u64::MAX);
        let d = crate::hashcache::hash_bytes(b"pulled");
        let mut held = s.pending(&[]);
        held.hold(&[d]);
        let mut w = s.blob_writer(d).unwrap();
        w.write(b"pulled").unwrap();
        w.finish().unwrap();
        s.evict_to(|_| 0).unwrap();
        assert!(s.has_blob(&d), "a held blob was evicted");
        drop(held);
        s.evict_to(|_| 0).unwrap();
        assert!(!s.has_blob(&d), "released, unused: evicted");
    }

    /// ELF has no debug map, so any occurrence binds, even one that looks like a
    /// debug-map entry.
    #[test]
    fn elf_any_occurrence_binds() {
        use object::write::{Object, StandardSection};
        use object::{Architecture, BinaryFormat, Endianness};
        let td = tempfile::tempdir().unwrap();
        let needle = b"/w/target".to_vec();
        let mut obj = Object::new(BinaryFormat::Elf, Architecture::X86_64, Endianness::Little);
        let sec = obj.section_id(StandardSection::ReadOnlyString);
        obj.append_section_data(sec, b"/w/target/debug/deps/x.o\0", 1);
        let p = td.path().join("x.o");
        fs::write(&p, obj.write().unwrap()).unwrap();
        assert_eq!(
            classify(&p, std::slice::from_ref(&needle)).unwrap(),
            Occurrence::Bound
        );
        let mut clean = Object::new(BinaryFormat::Elf, Architecture::X86_64, Endianness::Little);
        let sec = clean.section_id(StandardSection::ReadOnlyString);
        clean.append_section_data(sec, b"/elsewhere/x.o\0", 1);
        fs::write(&p, clean.write().unwrap()).unwrap();
        assert_eq!(classify(&p, &[needle]).unwrap(), Occurrence::None);
    }

    /// In a Mach-O binary, the `N_OSO` debug map naming the target dir's objects
    /// is harmless; a string constant naming the target dir binds, however it ends. The same
    /// holds for the binary as an `ar` member.
    #[cfg(target_os = "macos")]
    #[test]
    fn classify_oso_vs_string_constant() {
        let td = tempfile::tempdir().unwrap();
        let t = td.path().canonicalize().unwrap().join("target");
        let src = td.path().join("src");
        fs::create_dir_all(&src).unwrap();
        let build = |name: &str, code: &str| {
            let rs = src.join(format!("{name}.rs"));
            fs::write(&rs, code).unwrap();
            let out = t.join(name);
            let st = std::process::Command::new("rustc")
                .env("MMRC_DISABLE", "1")
                .args([
                    "--edition=2021",
                    "-C",
                    "debuginfo=2",
                    "-C",
                    "split-debuginfo=unpacked",
                ])
                .arg(&rs)
                .arg("--out-dir")
                .arg(&out)
                .env("OUT_DIR", &out)
                .current_dir(&src)
                .status()
                .unwrap();
            assert!(st.success());
            out.join(name)
        };
        let needles = vec![t.as_os_str().as_encoded_bytes().to_vec()];
        let plain = build("plain", "fn main() { println!(\"hi\"); }\n");
        assert_eq!(
            classify(&plain, &needles).unwrap(),
            Occurrence::DebugMapOnly
        );
        let baked = build(
            "baked",
            "static P: &str = concat!(env!(\"OUT_DIR\"), \"/x.o\");\n\
             fn main() { println!(\"{}\", std::hint::black_box(P)); }\n",
        );
        assert_eq!(classify(&baked, &needles).unwrap(), Occurrence::Bound);
        // The same binaries as members of an archive (offsets shift by the member's).
        let ar = |member: &Path| {
            let data = fs::read(member).unwrap();
            let header = |name: &str, len: usize| {
                format!("{name:<16}{:<12}{:<6}{:<6}{:<8}{len:<10}`\n", 0, 0, 0, 644).into_bytes()
            };
            let mut a = b"!<arch>\n".to_vec();
            // A first member, so the binary does not start at a fixed offset.
            a.extend(header("pad/", 4));
            a.extend_from_slice(b"abcd");
            a.extend(header("bin.o/", data.len()));
            a.extend_from_slice(&data);
            if data.len() % 2 == 1 {
                a.push(b'\n');
            }
            let p = td.path().join("lib.a");
            fs::write(&p, a).unwrap();
            p
        };
        assert_eq!(
            classify(&ar(&plain), &needles).unwrap(),
            Occurrence::DebugMapOnly
        );
        assert_eq!(classify(&ar(&baked), &needles).unwrap(), Occurrence::Bound);
    }

    /// A long file's hash, taken in subtrees on several threads, is its BLAKE3 hash.
    #[test]
    fn long_files_hash_as_blake3_does() {
        let td = tempfile::tempdir().unwrap();
        let m = PARALLEL_MIN;
        for len in [
            0,
            1,
            1024,
            1025,
            m - 1,
            m,
            m + 1,
            3 * m + 777,
            17 * m / 2,
            40 * m + 3,
        ] {
            let data: Vec<u8> = (0..len)
                .map(|i| (i % 251) as u8 ^ (i >> 13) as u8)
                .collect();
            let p = td.path().join(format!("f{len}"));
            fs::write(&p, &data).unwrap();
            assert_eq!(
                hash_file(&p, &|| {}).unwrap(),
                *blake3::hash(&data).as_bytes(),
                "{len} bytes"
            );
        }
    }

    /// A long file is scanned in shares on several threads: an occurrence across a share's end
    /// is seen, and the verdicts combine.
    #[test]
    fn long_files_scan_in_shares() {
        let td = tempfile::tempdir().unwrap();
        let len = (8 * PARALLEL_MIN) as usize;
        let needle = b"/scratch/job-1".to_vec();
        let threads = threads_for(len as u64);
        assert!(threads > 1);
        let share = len.div_ceil(threads);
        for at in [0, share - 3, share, len - needle.len()] {
            let mut data = vec![b'x'; len];
            data[at..at + needle.len()].copy_from_slice(&needle);
            let p = td.path().join(format!("f{at}"));
            fs::write(&p, &data).unwrap();
            assert_eq!(
                classify(&p, std::slice::from_ref(&needle)).unwrap(),
                Occurrence::Bound,
                "at {at}"
            );
        }
        let p = td.path().join("clean");
        fs::write(&p, vec![b'x'; len]).unwrap();
        assert_eq!(classify(&p, &[needle]).unwrap(), Occurrence::None);
    }

    /// A blob received past the length hashed as it arrives is hashed once written.
    #[test]
    fn a_long_received_blob_is_verified() {
        let td = tempfile::tempdir().unwrap();
        let store = Store::open(td.path(), u64::MAX).unwrap();
        let data: Vec<u8> = (0..3 * PARALLEL_MIN + 5).map(|i| (i % 13) as u8).collect();
        let d = *blake3::hash(&data).as_bytes();
        let mut w = store.blob_writer([1; 32]).unwrap();
        for c in data.chunks(10_000) {
            w.write(c).unwrap();
        }
        assert_eq!(w.finish().unwrap_err().kind(), io::ErrorKind::InvalidData);
        let mut w = store.blob_writer(d).unwrap();
        for c in data.chunks(10_000) {
            w.write(c).unwrap();
        }
        w.finish().unwrap();
        assert!(store.has_blob_sized(&d, data.len() as u64));
    }
    /// A received blob of any length is verified, and each of its bytes is hashed once: the
    /// first [`PARALLEL_MIN`] as they arrive, the rest once written.
    #[test]
    fn a_received_blob_is_hashed_once() {
        let td = tempfile::tempdir().unwrap();
        let store = Store::open(td.path(), u64::MAX).unwrap();
        let m = PARALLEL_MIN;
        for len in [
            0,
            1,
            m - 1,
            m,
            m + 1,
            m + 1024,
            2 * m,
            2 * m + 1,
            3 * m + 5,
            17 * m / 2,
            40 * m + 3,
        ] {
            let data: Vec<u8> = (0..len)
                .map(|i| (i % 251) as u8 ^ (i >> 11) as u8)
                .collect();
            let d = *blake3::hash(&data).as_bytes();
            for step in [7_000, 1 << 20] {
                let (_, hashed) = store.bytes_moved();
                let mut w = store.blob_writer(d).unwrap();
                for c in data.chunks(step) {
                    w.write(c).unwrap();
                }
                w.finish().unwrap_or_else(|e| panic!("{len} bytes: {e}"));
                assert_eq!(
                    store.bytes_moved().1 - hashed,
                    len,
                    "{len} bytes hashed once"
                );
            }
            assert!(store.has_blob_sized(&d, len));
        }
    }
}
