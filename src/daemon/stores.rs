//! The stores a daemon has open, and their eviction. Target dirs on the default store's device
//! use it; one on another device gets a store of its own only when `[[store]]` names its volume
//! or `per_volume_stores` is on.

use crate::config::{self, Config};
use crate::daemon::budget;
use crate::daemon::drive::DriveWatch;
use crate::daemon::hooks::Hooks;
use crate::daemon::janitor::{self, Janitor};
use crate::daemon::server::Options;
use crate::daemon::stats::Stats;
use crate::seal::Sealing;
use crate::store::{self, Store};
use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, MutexGuard, RwLock};
use std::time::{Duration, Instant};

/// Free bytes on the volume holding `root`: from the hooks if they say, else `statvfs`.
fn read_free(hooks: &Hooks, root: &Path) -> Option<u64> {
    hooks
        .free_bytes(root)
        .unwrap_or_else(|| store::free_bytes(root))
}

/// The stores a daemon has open, by root, and the store root chosen for each target dir.
#[derive(Debug)]
pub struct Stores {
    /// Open stores by root, opened lazily.
    stores: Mutex<HashMap<PathBuf, Arc<Store>>>,
    /// Roots of open stores found gone (a drive unplugged): once back, each is opened again, as
    /// after a power cut ([`store::drive_was_away`]).
    away: Mutex<HashSet<PathBuf>>,
    /// Store root chosen for each target dir seen lately, at most [`ROOTS_KEPT`] (choosing one
    /// probes the filesystem).
    roots: Mutex<HashMap<PathBuf, PathBuf>>,
    /// The default store (target dirs on its device, or without a store of their own).
    default_root: PathBuf,
    /// The storage folder (`Options::storage`): no store under it opens while it is missing.
    storage: Option<PathBuf>,
    /// The drive of the storage folder (of the default store without one).
    drive: Arc<DriveWatch>,
    /// The drives of the other stores' roots, by root ([`Stores::hung`]), at most [`WATCHES`],
    /// and how long one may take to answer.
    others: Mutex<HashMap<PathBuf, Arc<DriveWatch>>>,
    hung_after: Duration,
    /// What [`Stores::room`] last said while the drive answered.
    last_room: std::sync::atomic::AtomicU64,
    /// (mount point, store root) overrides for other devices: the config's `[[store]]`
    /// (followed on reload), then [`Stores::extra_overrides`].
    overrides: RwLock<Vec<(PathBuf, PathBuf)>>,
    /// Overrides `Options` gave that the config did not list (tests): kept across reloads.
    extra_overrides: Vec<(PathBuf, PathBuf)>,
    /// Devices and mount points as tests inject them ([`Stores::with_devices`]).
    #[cfg(feature = "test-hooks")]
    devices: Option<Vec<(PathBuf, u64)>>,
    /// Test overrides of the store cap and of free space.
    hooks: Hooks,
    /// Background eviction is held off ([`Stores::hold_eviction`]), and since when.
    eviction_held: std::sync::atomic::AtomicBool,
    /// Held by the pass over the pools.
    pools_pass: Mutex<()>,
    held_since: Mutex<Option<Instant>>,
    /// When the upkeep last had a store cut back to its cap ([`Stores::index_tick`]).
    cut_back: Mutex<Option<Instant>>,
    /// The config in force (its cap and free-space floor are read at each check), kept equal
    /// to the daemon's by `State::set_config`.
    cfg: RwLock<Arc<Config>>,
    /// Disk hygiene: counters, thresholds and the janitor an eviction pass hands over to.
    hygiene: Hygiene,
    /// When a put was last refused for free space, by store root: until `floor_recheck` has
    /// passed, puts are refused without reading it again.
    refused: Mutex<HashMap<PathBuf, Instant>>,
    /// Mount points of target dirs on a device with no store (restores there are plain
    /// copies), at most [`PLAIN_COPY_KEPT`], for doctor.
    plain_copy: Mutex<Vec<PathBuf>>,
    /// Each store's budget sized from its volume (`cache_size_gb` unset), by root:
    /// computed at open and again after a reload.
    auto_caps: Mutex<HashMap<PathBuf, u64>>,
    /// The cap the storage folder's budget holds the stores in it to (`None`: their own).
    budget_cap: Mutex<Option<u64>>,
    /// [`Stores::set_budget_cap`] was called: until then see [`Stores::awaits_budget`].
    budget_told: std::sync::atomic::AtomicBool,
    /// Held while a store is opened ([`Stores::store_at`]).
    opening: Mutex<()>,
    #[cfg(test)]
    opens: std::sync::atomic::AtomicU64,
    /// Bytes stores that were opened again (their dir gone) had copied instead of cloning, so
    /// [`Stores::copied_bytes`] never goes down.
    copied_retired: std::sync::atomic::AtomicU64,
    /// Encryption at rest: the `encrypt_cache` switch and the cache key, shared by every store.
    sealing: Arc<Sealing>,
}

/// The stores in the storage folder, as a budget pass reads them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FolderStores {
    /// Their bytes ([`Store::bytes`]).
    pub bytes: u64,
    /// The bytes their caps count ([`Store::charged`]): those of blobs whose blocks target
    /// dirs share left out.
    pub charged: u64,
    /// The default store's own cap ([`Stores::own_cap`]).
    pub own: u64,
    /// The most the folder's budget may lift their cap to: their own cap when it is set
    /// (`cache_size_gb`), not sized from the volume.
    pub ceiling: Option<u64>,
}

impl FolderStores {
    /// The bytes of their blobs whose blocks target dirs share.
    pub fn shared(&self) -> u64 {
        self.bytes.saturating_sub(self.charged)
    }
}

/// Plain-copy mount points [`Stores`] keeps.
const PLAIN_COPY_KEPT: usize = 16;

/// Store roots besides the default whose drives [`Stores`] watches, each by a thread; one past
/// them counts as answering.
const WATCHES: usize = 16;

/// Target dirs whose store root [`Stores`] remembers; past this the memo starts over (each
/// target dir then chooses again, once).
const ROOTS_KEPT: usize = 4096;

/// What an eviction pass needs besides the store (cloned onto its thread).
#[derive(Clone, Debug)]
struct Hygiene {
    hooks: Hooks,
    stats: Arc<Stats>,
    /// None for stores without a daemon (tests).
    janitor: Option<Arc<Janitor>>,
    emergency_free: u64,
    janitor_free: u64,
    floor_recheck: Duration,
    /// Where emergencies are reported (the daemon's maintenance events; set once it exists).
    maintenance: Arc<janitor::Maintenance>,
}

/// On a nearly full drive, what the stores' blobs share is measured again this often.
const REMEASURE_EVERY: Duration = Duration::from_secs(3 * 60);

impl Stores {
    /// The stores for `opts` (default root, overrides, hooks) and `cfg` (cap, free-space
    /// floor).
    pub fn new(opts: &Options, cfg: Arc<Config>) -> Stores {
        let sealing = Sealing::with_key(cfg.encrypt_cache(), None);
        Stores {
            stores: Mutex::new(HashMap::new()),
            away: Mutex::default(),
            roots: Mutex::new(HashMap::new()),
            default_root: opts.store_root.clone(),
            storage: opts.storage.clone(),
            drive: DriveWatch::new(
                opts.storage.as_ref().unwrap_or(&opts.store_root).clone(),
                opts.drive_hung_after,
                opts.hooks.clone(),
            ),
            others: Mutex::new(HashMap::new()),
            hung_after: opts.drive_hung_after,
            last_room: std::sync::atomic::AtomicU64::new(0),
            overrides: RwLock::new(opts.store_overrides.clone()),
            extra_overrides: {
                let listed = cfg.store_overrides();
                (opts.store_overrides.iter())
                    .filter(|o| !listed.contains(o))
                    .cloned()
                    .collect()
            },
            #[cfg(feature = "test-hooks")]
            devices: None,
            hooks: opts.hooks.clone(),
            eviction_held: std::sync::atomic::AtomicBool::new(false),
            pools_pass: Mutex::new(()),
            held_since: Mutex::default(),
            cut_back: Mutex::default(),
            cfg: RwLock::new(cfg),
            hygiene: Hygiene {
                hooks: opts.hooks.clone(),
                stats: Arc::default(),
                janitor: None,
                emergency_free: opts.emergency_free,
                janitor_free: opts.janitor_free,
                floor_recheck: opts.floor_recheck,
                maintenance: Arc::default(),
            },
            refused: Mutex::new(HashMap::new()),
            plain_copy: Mutex::new(Vec::new()),
            auto_caps: Mutex::new(HashMap::new()),
            budget_cap: Mutex::new(None),
            budget_told: std::sync::atomic::AtomicBool::new(false),
            opening: Mutex::new(()),
            #[cfg(test)]
            opens: std::sync::atomic::AtomicU64::new(0),
            copied_retired: std::sync::atomic::AtomicU64::new(0),
            sealing,
        }
    }

    /// These stores, encrypted at rest as `sealing` says (its switch follows the config).
    pub fn with_sealing(mut self, sealing: Arc<Sealing>) -> Stores {
        self.sealing = sealing;
        self
    }

    /// The encryption switch and key the stores follow.
    pub fn sealing(&self) -> &Arc<Sealing> {
        &self.sealing
    }

    /// One second of upkeep. A store whose drive is unplugged is noted, and left alone. Then
    /// encryption at rest: without a key that is wanted (the switch on, or a store holding sealed
    /// files), ask for it again (at most every [`crate::seal::KEY_RETRY`]); with it, stores that
    /// indexed sealed entries without it walk again. Then each store moves up to
    /// `budget` bytes into the tree the switch says ([`Store::convert_tick`]).
    pub fn seal_tick(&self, budget: u64) {
        let mut stores = self.open_stores();
        stores.retain(|s| {
            if self.hung(s.root()).is_some() {
                return false;
            }
            let there = s.present();
            if !there {
                self.lock_away().insert(s.root().to_path_buf());
            }
            there
        });
        let wanted = self.sealing.on() || stores.iter().any(|s| s.holds_sealed());
        if wanted {
            self.sealing.refresh(false);
        }
        // Not only as the key arrives: a walk begun without it may get to the sealed entries
        // after that.
        for s in stores.iter().filter(|s| s.can_unlock()) {
            s.unlock();
        }
        for s in &stores {
            if let Err(e) = s.convert_tick(budget) {
                tracing::warn!("converting {}: {e}", s.root().display());
            }
        }
    }

    /// These stores, counting in `janitor`'s stats and handing over to it after each eviction
    /// pass and when free space runs low.
    pub fn with_janitor(mut self, janitor: Arc<Janitor>) -> Stores {
        self.hygiene.stats = janitor.stats().clone();
        janitor.set_drive(self.drive.clone());
        self.hygiene.janitor = Some(janitor);
        self
    }

    /// These stores, seeing `devices` (directory, device number) instead of the filesystem's:
    /// a path is on the device of the longest of these directories it is in, whose directory
    /// is its mount point.
    #[cfg(feature = "test-hooks")]
    pub fn with_devices(mut self, devices: Vec<(PathBuf, u64)>) -> Stores {
        self.devices = Some(devices);
        self
    }

    /// The injected device (and mount point) of `p`, if devices are injected.
    #[cfg(feature = "test-hooks")]
    fn injected(&self, p: &Path) -> Option<Option<(u64, PathBuf)>> {
        let devices = self.devices.as_ref()?;
        Some(
            devices
                .iter()
                .filter(|(dir, _)| p.starts_with(dir))
                .max_by_key(|(dir, _)| dir.as_os_str().len())
                .map(|(dir, dev)| (*dev, dir.clone())),
        )
    }

    fn device(&self, p: &Path) -> Option<u64> {
        #[cfg(feature = "test-hooks")]
        if let Some(d) = self.injected(p) {
            return d.map(|(dev, _)| dev);
        }
        store::device_of(p)
    }

    fn mount_point(&self, p: &Path) -> Option<PathBuf> {
        #[cfg(feature = "test-hooks")]
        if let Some(d) = self.injected(p) {
            return d.map(|(_, dir)| dir);
        }
        store::mount_point(p)
    }

    /// Follow a new config (called by `State::set_config`). Target dirs choose their store
    /// again, under its `[[store]]` and `per_volume_stores`; the janitor follows its `janitor`.
    pub(crate) fn set_config(&self, cfg: Arc<Config>) {
        if let Some(j) = &self.hygiene.janitor {
            j.set_config(&cfg);
        }
        self.sealing.set_on(cfg.encrypt_cache());
        let mut overrides = cfg.store_overrides();
        for o in &self.extra_overrides {
            if !overrides.contains(o) {
                overrides.push(o.clone());
            }
        }
        *self.overrides.write().unwrap_or_else(|p| p.into_inner()) = overrides;
        *self.cfg.write().unwrap_or_else(|p| p.into_inner()) = cfg;
        self.lock_roots().clear();
        self.lock_plain_copy().clear();
        self.auto_caps
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear();
    }

    fn lock_plain_copy(&self) -> MutexGuard<'_, Vec<PathBuf>> {
        self.plain_copy.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Mount points of recent target dirs on a device with no store: restores there are
    /// plain copies.
    pub fn plain_copy_mounts(&self) -> Vec<PathBuf> {
        self.lock_plain_copy().clone()
    }

    /// The plain-copy mount point (see [`Stores::plain_copy_mounts`]) holding target dir `t`,
    /// if one does: the longest.
    pub fn plain_copy_mount_of(&self, t: &Path) -> Option<PathBuf> {
        self.lock_plain_copy()
            .iter()
            .filter(|m| t.starts_with(m))
            .max_by_key(|m| m.as_os_str().len())
            .cloned()
    }

    fn cfg(&self) -> Arc<Config> {
        self.cfg.read().unwrap_or_else(|p| p.into_inner()).clone()
    }

    /// Root of the store for a target dir (see [`store::choose_store_root`]). No target dir →
    /// default. Choosing probes the filesystem, which can hang on a sick volume: never under
    /// the lock. A root whose drive hangs ([`Stores::hung`]) is told without a probe of it:
    /// [`Stores::store_at`] then refuses it.
    pub fn store_root(&self, target: Option<&Path>) -> PathBuf {
        let Some(t) = target else {
            return self.default_root.clone();
        };
        let memo = self.lock_roots().get(t).cloned();
        if let Some(root) = memo {
            // A vanished root (volume replaced, store deleted) is chosen afresh, and its
            // store reopened (recreating it) rather than reused.
            if self.hung(&root).is_some() || crate::sys::fs::dir_not_gone(&root) {
                return root;
            }
            // What it copied stays counted, under the lock as there.
            let mut stores = self.lock_stores();
            if let Some(old) = stores.remove(&root) {
                self.lock_away().insert(root.clone());
                self.copied_retired
                    .fetch_add(old.plain_copied_bytes(), Ordering::Relaxed);
            }
        }
        let overrides = self
            .overrides
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        // By spelling: asking which device `t` is on may hang as well.
        let listed = (overrides.iter())
            .filter(|(mount, _)| t.starts_with(mount))
            .max_by_key(|(mount, _)| mount.as_os_str().len());
        if let Some((_, root)) = listed
            && self.hung(root).is_some()
        {
            return root.clone();
        }
        let root = store::choose_store_root(
            t,
            &self.default_root,
            &overrides,
            self.cfg().per_volume_stores(),
            &|p| self.device(p),
            &|p| self.mount_point(p),
        );
        if root == self.default_root {
            self.note_plain_copy(t);
        }
        let mut roots = self.lock_roots();
        // A memo, not a record of every target dir the daemon has seen.
        if roots.len() >= ROOTS_KEPT && !roots.contains_key(t) {
            roots.clear();
        }
        roots.insert(t.to_path_buf(), root.clone());
        root
    }

    /// `t` uses the default store: if it is on another device, record its mount point.
    /// Probes the filesystem, like the choice it follows: never under a lock.
    fn note_plain_copy(&self, t: &Path) {
        let dev = self.device(t);
        if dev.is_none() || dev == self.device(&self.default_root) {
            return;
        }
        let Some(mp) = self.mount_point(t) else {
            return;
        };
        let mut v = self.lock_plain_copy();
        if !v.contains(&mp) {
            if v.len() >= PLAIN_COPY_KEPT {
                v.remove(0);
            }
            v.push(mp);
        }
    }

    fn lock_roots(&self) -> MutexGuard<'_, HashMap<PathBuf, PathBuf>> {
        self.roots.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn lock_stores(&self) -> MutexGuard<'_, HashMap<PathBuf, Arc<Store>>> {
        self.stores.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Taken last where [`Stores::lock_stores`] is held too.
    fn lock_away(&self) -> MutexGuard<'_, HashSet<PathBuf>> {
        self.away.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// The storage folder, if one is configured and not ready now ([`crate::storage::is_ready`]:
    /// a drive unplugged, a move not finished), or whose drive hangs ([`Stores::drive_hung`];
    /// without a storage folder, the default store then): no store under it opens, and nothing
    /// creates it.
    pub fn storage_missing(&self) -> Option<&Path> {
        if self.drive_hung().is_some() {
            return Some(self.storage.as_deref().unwrap_or(&self.default_root));
        }
        let ready = crate::storage::is_ready;
        // Asked once more: a read that fails once does not make the folder missing. Not when the
        // drive held that read until it was found to hang: the next one would be held as long.
        (self.storage.as_deref())
            .filter(|s| !ready(s) && (self.drive_hung().is_some() || !ready(s)))
    }

    /// How long the storage's drive has not answered, if it hangs: nothing on it may be touched
    /// then, or the thread that does hangs too.
    pub fn drive_hung(&self) -> Option<Duration> {
        self.drive.hung()
    }

    /// What to say of the storage's drive if it hangs.
    pub(crate) fn drive_hangs(&self) -> Option<String> {
        let t = self.drive_hung()?;
        let dir = self.storage.as_deref().unwrap_or(&self.default_root);
        Some(unanswered(dir, t).to_string())
    }

    /// How long the drive of store root `root` has not answered, if it hangs. The first
    /// question about a root starts the watch of its drive, on a thread of its own, and waits at
    /// most [`crate::daemon::drive::HUNG_AFTER`]: nothing here touches the drive itself.
    pub(crate) fn hung(&self, root: &Path) -> Option<Duration> {
        if self.drive.covers(root) {
            return self.drive_hung();
        }
        let watch = {
            let mut others = self.others.lock().unwrap_or_else(|p| p.into_inner());
            match others.get(root) {
                Some(w) => w.clone(),
                None if others.len() >= WATCHES => return None,
                None => {
                    let hooks = self.hooks.clone();
                    let w = DriveWatch::new(root.to_path_buf(), self.hung_after, hooks);
                    w.start();
                    others.insert(root.to_path_buf(), w.clone());
                    w
                }
            }
        };
        watch.hung()
    }

    pub fn drive(&self) -> &Arc<DriveWatch> {
        &self.drive
    }

    /// The store at `root`, opening it on first use, or when its directory has vanished since,
    /// back or not (filesystem work outside the lock; a store another thread put in meanwhile
    /// wins). A root under a missing storage folder, or on a drive that hangs, is `NotFound`: it
    /// is never created.
    pub fn store_at(&self, root: &Path) -> io::Result<Arc<Store>> {
        if let Some(s) = self.storage_missing()
            && root.starts_with(s)
        {
            return Err(match self.drive_hung() {
                Some(t) => unanswered(s, t),
                None => io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("the storage folder {} is missing", s.display()),
                ),
            });
        }
        if let Some(t) = self.hung(root) {
            return Err(unanswered(root, t));
        }
        let (cached, away) = {
            let stores = self.lock_stores();
            (stores.get(root).cloned(), self.lock_away().contains(root))
        };
        if let Some(s) = &cached
            && !away
            && s.present()
        {
            return Ok(s.clone());
        }
        // One at a time: each open walks the whole store, and after a restart hundreds of
        // requests come before the first is over.
        let _opening = self.opening.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(s) = self.lock_stores().get(root).cloned()
            && cached.as_ref().is_none_or(|c| !Arc::ptr_eq(c, &s))
            && !self.lock_away().contains(root)
            && s.present()
        {
            return Ok(s);
        }
        if away {
            store::drive_was_away(root);
        }
        #[cfg(test)]
        self.opens.fetch_add(1, Ordering::Relaxed);
        let cap = self.cap(root);
        let trusted = root == self.default_root;
        let opened = Arc::new(Store::open_sealed(
            root,
            cap,
            trusted,
            self.sealing.clone(),
        )?);
        if root == self.default_root
            && let Err(e) = store::mark_store(root)
        {
            tracing::warn!("marking store {}: {e}", root.display());
        }
        let mut stores = self.lock_stores();
        match stores.get(root) {
            Some(s) if cached.as_ref().is_none_or(|c| !Arc::ptr_eq(c, s)) => Ok(s.clone()),
            _ => {
                if let Some(old) = stores.insert(root.to_path_buf(), opened.clone()) {
                    self.copied_retired.fetch_add(
                        old.plain_copied_bytes(),
                        std::sync::atomic::Ordering::Relaxed,
                    );
                }
                self.lock_away().remove(root);
                drop(stores);
                // Never into a default store under a missing storage folder,
                // which recording would create.
                let default_missing = self
                    .storage_missing()
                    .is_some_and(|s| self.default_root.starts_with(s));
                if root != self.default_root && !default_missing {
                    record_root(&self.default_root, root);
                }
                // The first pass (once the index is built) brings a store that grew while no
                // daemon ran back under its cap.
                self.evict_in_background(&opened);
                Ok(opened)
            }
        }
    }

    /// How many times a store was opened.
    #[cfg(test)]
    fn opens(&self) -> u64 {
        self.opens.load(Ordering::Relaxed)
    }

    /// The cap in force of the store at `root`: its own ([`Stores::own_cap`]); for a store in
    /// the storage folder, the folder's budget's ([`Stores::set_budget_cap`]) once a pass has
    /// set one, up to its own only if `cache_size_gb` sets that.
    pub fn cap(&self, root: &Path) -> u64 {
        let own = self.own_cap(root);
        let held = *self.budget_cap.lock().unwrap_or_else(|p| p.into_inner());
        match held {
            Some(c) if self.in_folder(root) && self.own_cap_set() => own.min(c),
            Some(c) if self.in_folder(root) => c,
            _ => own,
        }
    }

    /// What the open stores (and the default one) may hold in all, to be shown beside what they
    /// do ([`Store::bytes`]): their caps, and the bytes of their blobs that target dirs share,
    /// which no cap counts.
    pub fn room(&self) -> u64 {
        if self.drive_hung().is_some() {
            return self.last_room.load(Ordering::Relaxed);
        }
        let stores = self.open_stores();
        let closed = !stores.iter().any(|s| s.root() == self.default_root);
        let room = (stores.iter())
            .map(|s| {
                let shared = s.bytes().saturating_sub(s.charged());
                self.cap(s.root()).saturating_add(shared)
            })
            .chain(closed.then(|| self.cap(&self.default_root)))
            .fold(0, u64::saturating_add);
        self.last_room.store(room, Ordering::Relaxed);
        room
    }

    /// The stores' own cap is set (`cache_size_gb`, or the test hooks'), not sized from the
    /// volume.
    fn own_cap_set(&self) -> bool {
        self.hooks.cap_bytes().is_some() || !self.cfg().cache_size_auto()
    }

    /// Whether the store at `root` is in the storage folder.
    fn in_folder(&self, root: &Path) -> bool {
        self.storage.as_deref().is_some_and(|s| root.starts_with(s))
    }

    /// The open stores in the storage folder.
    fn folder_stores(&self) -> Vec<Arc<Store>> {
        (self.open_stores().into_iter())
            .filter(|s| self.in_folder(s.root()))
            .collect()
    }

    /// True once the walks of the folder's stores are over (the default one opened if none
    /// is): a budget measured before that takes what they hold for next to nothing, and would
    /// have them give up nearly all of it. A store that does not open is not waited for.
    pub fn folder_indexed(&self) -> bool {
        if self.in_folder(&self.default_root)
            && self.folder_stores().is_empty()
            && self.store_at(&self.default_root).is_err()
        {
            return true;
        }
        self.folder_stores().iter().all(|s| s.indexed())
    }

    /// Whether the cap of the store at `root` is the storage folder's budget's, and no pass has
    /// told it yet: its own, sized from the drive, says nothing about what it may hold.
    fn awaits_budget(&self, root: &Path) -> bool {
        !self.budget_told.load(Ordering::Relaxed)
            && self.hygiene.janitor.is_some()
            && self.in_folder(root)
            && !self.own_cap_set()
    }

    /// Hold `store` to its cap in force ([`Stores::cap`]), once that is known.
    fn apply_cap(&self, store: &Store) {
        store.set_cap_bytes(self.cap(store.root()));
        store.set_cap_waits(self.awaits_budget(store.root()));
    }

    /// The bytes of the open stores in the storage folder.
    pub fn folder_store_bytes(&self) -> u64 {
        self.folder_stores().iter().map(|s| s.bytes()).sum()
    }

    /// The stores in the storage folder (the default store opened if it is in the folder and
    /// is not open), their blobs' unshared bytes measured again ([`Store::refresh_charges`]),
    /// the default store's own cap, and the ceiling `cache_size_gb` sets. All 0 without a
    /// folder.
    pub fn folder_usage(&self) -> FolderStores {
        if !self.in_folder(&self.default_root) {
            return FolderStores::default();
        }
        if self.folder_stores().is_empty()
            && let Err(e) = self.store_at(&self.default_root)
        {
            tracing::warn!("opening {}: {e}", self.default_root.display());
        }
        let stores = self.folder_stores();
        for s in &stores {
            s.refresh_charges();
        }
        FolderStores {
            bytes: stores.iter().map(|s| s.bytes()).sum(),
            charged: stores.iter().map(|s| s.charged()).sum(),
            own: self.own_cap(&self.default_root),
            ceiling: self.own_cap_set().then(|| self.own_cap(&self.default_root)),
        }
    }

    /// Delete from every open store the builds no checkout is at any more
    /// ([`Store::drop_superseded`]); `all`: also those of checkouts that built nothing
    /// for so long, or, deleted, for so long ([`Store::drop_unclaimed`]). Not from one still being indexed, or whose drive
    /// hangs, nor right beside another daemon ([`Stores::no_eviction`]). That one may have given
    /// some to a checkout since, which compiles them again then; but it can last for hours, and
    /// what piles up meanwhile fills a drive (seen: 70 GiB in half an hour).
    pub fn drop_superseded(&self, all: Option<(Duration, Duration)>) {
        use crate::daemon::janitor::{CheckoutUse, checkout_gone};
        if self.no_eviction() {
            return;
        }
        let gone = |p: &Path, dev, last_used| {
            let path = p.to_path_buf();
            let c = CheckoutUse {
                path,
                dev,
                last_used,
            };
            !(self.drive.covers(p) && self.drive_hung().is_some()) && checkout_gone(&c)
        };
        for s in self.open_stores() {
            if !s.indexed() || self.hung(s.root()).is_some() {
                continue;
            }
            let (n, bytes) = match all {
                Some((idle, gone_after)) => s.drop_unclaimed(idle, gone_after, &gone),
                None => s.drop_superseded(),
            };
            if n > 0 {
                tracing::debug!("{n} older builds deleted ({bytes} bytes)");
            }
        }
    }

    /// Hold the stores in the storage folder to `cap` (`None`: their own caps); one past it is
    /// evicted in the background.
    pub fn set_budget_cap(&self, cap: Option<u64>) {
        *self.budget_cap.lock().unwrap_or_else(|p| p.into_inner()) = cap;
        self.budget_told.store(true, Ordering::Relaxed);
        for s in self.folder_stores() {
            self.apply_cap(&s);
            if s.over_cap() {
                self.evict_in_background(&s);
            }
        }
    }

    /// Whether the storage folder's drive is nearly full ([`budget::short_of_reserve`]).
    pub fn drive_is_low(&self) -> bool {
        let root = &self.default_root;
        if !self.in_folder(root) || self.hung(root).is_some() || !root.is_dir() {
            return false;
        }
        store::volume_bytes(root)
            .zip(read_free(&self.hooks, root))
            .is_some_and(|(v, f)| budget::short_of_reserve(v, f).is_some())
    }

    /// What the pools' drive is short of [`budget::LOW_PERCENT`] free. In a storage folder too: its
    /// budget leaves what was built lately, and a pool nobody builds in now is soon filled from
    /// the store again.
    fn pools_short(&self) -> u64 {
        let root = self.cfg().pool_root_dir();
        if self.hung(&root).is_some() || !root.is_dir() {
            return 0;
        }
        (store::volume_bytes(&root).zip(read_free(&self.hooks, &root)))
            .map_or(0, |(v, f)| budget::short_of_low(v, f))
    }

    /// Between budget passes, and after a start before the first has measured the folder: once
    /// the storage folder's drive is nearly full ([`budget::short_of_reserve`]), the stores in
    /// the folder are held to what frees the shortfall, until the next pass. Their blobs'
    /// unshared bytes are measured first, so not while a pass over one runs, nor when they are
    /// down to the least already. True if it held them to less.
    pub fn make_room(&self) -> bool {
        let root = &self.default_root;
        if self.hygiene.janitor.is_none()
            || self.no_eviction()
            || !self.in_folder(root)
            || self.hung(root).is_some()
            || !root.is_dir()
        {
            return false;
        }
        let short = || {
            let (volume, free) = (store::volume_bytes(root)?, read_free(&self.hooks, root)?);
            budget::short_of_reserve(volume, free)
        };
        if short().is_none() || !self.folder_indexed() {
            return false;
        }
        let own = self.own_cap(root);
        let held = *self.budget_cap.lock().unwrap_or_else(|p| p.into_inner());
        let stores = self.folder_stores();
        if stores.iter().any(|s| s.evicting()) {
            return false;
        }
        if held.is_some_and(|h| h <= own / budget::STORE_FLOOR_DIVISOR) {
            // Held to the least already; but a target dir deleted since leaves the blobs it
            // shared to the store alone, which then owes them.
            for s in stores.iter().filter(|s| s.measured_before(REMEASURE_EVERY)) {
                s.refresh_charges();
                if s.over_cap() {
                    self.evict_in_background(s);
                }
            }
            return false;
        }
        for s in &stores {
            s.refresh_charges();
        }
        // Measuring takes a while: what is short now.
        let Some(short) = short() else {
            return false;
        };
        let charged = stores.iter().map(|s| s.charged()).sum();
        let cap = budget::cap_making_room(charged, short, own);
        if held.is_some_and(|h| h <= cap) {
            return false;
        }
        tracing::info!(
            "storage: the drive is {short} bytes short of what is kept free: the store is held \
             to {cap} bytes (from {charged})"
        );
        self.set_budget_cap(Some(cap));
        true
    }

    /// The cap of the store at `root` without the storage folder's budget: the hooks', else
    /// `cache_size_gb`, else sized from its volume.
    pub fn own_cap(&self, root: &Path) -> u64 {
        if let Some(c) = self.hooks.cap_bytes() {
            return c;
        }
        let cfg = self.cfg();
        if !cfg.cache_size_auto() {
            return cfg.cache_cap_bytes();
        }
        let memo = |m: &Mutex<HashMap<PathBuf, u64>>| {
            m.lock()
                .unwrap_or_else(|p| p.into_inner())
                .get(root)
                .copied()
        };
        if let Some(c) = memo(&self.auto_caps) {
            return c;
        }
        // Outside the lock: a sick volume must not hold up other stores.
        let c = cfg.cache_cap_bytes_for(config::volume_of(root));
        self.auto_caps
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(root.to_path_buf(), c);
        c
    }

    /// Run an eviction pass over `store` on a thread of its own, unless one is running.
    pub fn evict_in_background(&self, store: &Arc<Store>) {
        if self.no_eviction()
            // Its drive hangs or is unplugged: nothing there can be told or freed.
            || self.hung(store.root()).is_some()
            || !store.root().is_dir()
            || !store.begin_eviction()
        {
            return;
        }
        self.apply_cap(store);
        let (s, floor) = (store.clone(), self.cfg().min_free());
        let h = self.hygiene.clone();
        let spawned = std::thread::Builder::new()
            .name("mmrc-evict".into())
            .spawn(move || h.pass(&s, floor, false));
        if spawned.is_err() {
            store.end_eviction();
        }
    }

    /// Run an eviction pass over `store` on this thread, waiting for one already running to
    /// end first, then the janitor's reclaim pass, also on this thread.
    pub fn evict_now(&self, store: &Store) {
        store.begin_eviction_wait();
        self.apply_cap(store);
        self.hygiene.pass(store, self.cfg().min_free(), true);
    }

    /// Rebuild `store`'s index from its files (`mmrc clean` changed them), then run an
    /// eviction pass.
    pub fn recount(&self, store: &Store) {
        store.recount();
        self.evict_now(store);
    }

    /// True if `store`'s volume has at least the free-space floor and is not in emergency. If
    /// not, the store is evicted (in the background) to make room, and nothing new should be
    /// stored meanwhile. Once refused, free space is read again only after `floor_recheck`
    /// (refused meanwhile), not only at the next eviction pass. A volume short of
    /// `janitor_free` starts the janitor.
    pub fn store_has_room(&self, store: &Arc<Store>) -> bool {
        let root = store.root();
        if self.hung(root).is_some() {
            return false;
        }
        let recheck = self.hygiene.floor_recheck;
        let refused_lately = self
            .lock_refused()
            .get(root)
            .is_some_and(|at| at.elapsed() + self.hooks.refusal_age() < recheck);
        if refused_lately {
            return false;
        }
        let free = read_free(&self.hooks, root);
        self.hygiene.observe(store, free);
        let room = free.is_none_or(|f| f >= self.cfg().min_free()) && !store.emergency();
        if room {
            self.lock_refused().remove(root);
            store.floor_met();
        } else {
            self.lock_refused()
                .insert(root.to_path_buf(), Instant::now());
            if !store.resting() {
                self.evict_in_background(store);
            }
        }
        if let (Some(f), Some(j)) = (free, &self.hygiene.janitor)
            && f < janitor::janitor_free(self.hygiene.janitor_free, store::volume_bytes(root))
        {
            j.trigger(false);
        }
        room
    }

    fn lock_refused(&self) -> MutexGuard<'_, HashMap<PathBuf, Instant>> {
        self.refused.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Report emergencies and reclaimed dirs to `f` (`State::maintenance_event`, for
    /// `mmrc status`).
    pub fn set_maintenance(&self, f: janitor::MaintenanceFn) {
        if let Some(j) = &self.hygiene.janitor {
            j.set_maintenance(f.clone());
        }
        self.hygiene.maintenance.set(f);
    }

    /// Hold background eviction off (`on`), or let it run again: while another daemon serves
    /// the same stores (a handoff), neither evicts.
    /// But not for longer than [`HOLD_MAX`], on a nearly full drive [`HOLD_LOW`] (seen: 75 GiB
    /// free, and 43 after nine minutes of many builds and no eviction): a daemon that ends its jobs for other machines
    /// takes hours, and a drive is full before that. What it wrote last is what goes last.
    pub fn hold_eviction(&self, on: bool) {
        *self.held_since.lock().unwrap_or_else(|p| p.into_inner()) = on.then(Instant::now);
        self.eviction_held.store(on, Ordering::Relaxed);
    }

    /// Whether no store is cut back now ([`Stores::hold_eviction`]).
    fn no_eviction(&self) -> bool {
        if !self.eviction_held.load(Ordering::Relaxed) {
            return false;
        }
        let since = *self.held_since.lock().unwrap_or_else(|p| p.into_inner());
        since.is_none_or(|t| {
            let held = t.elapsed() + self.hooks.refusal_age();
            held < HOLD_LOW || held < HOLD_MAX && !self.drive_is_low()
        })
    }

    /// One second of upkeep of the open stores' indexes: each is saved for the next start once
    /// enough of it changed ([`Store::save_index`]), and one entry of each is checked
    /// ([`Store::check_an_entry`]). One past its cap is cut back, at most every [`CUT_BACK_EVERY`]:
    /// what other machines send for their jobs comes in without [`Stores::after_store_write`],
    /// tens of GiB between two periodic passes.
    pub fn index_tick(&self) {
        for s in self.open_stores() {
            if self.hung(s.root()).is_some() || !s.present() {
                continue;
            }
            s.check_an_entry();
            if s.index_save_due() {
                self.save_index(&s, false);
            }
            if s.indexed() && s.over_cap() && !s.resting() {
                let mut last = self.cut_back.lock().unwrap_or_else(|p| p.into_inner());
                if last.is_none_or(|t| t.elapsed() >= CUT_BACK_EVERY) {
                    *last = Some(Instant::now());
                    drop(last);
                    self.evict_in_background(&s);
                }
            }
        }
    }

    /// Save the indexes of the open stores that changed, as this daemon ends, or
    /// (`handing_over`) before another opens them.
    pub fn save_indexes(&self, handing_over: bool) {
        for s in self.open_stores() {
            if self.hung(s.root()).is_none() && s.present() {
                self.save_index(&s, handing_over);
            }
        }
    }

    /// Save `store`'s index, but, unless `handing_over`, not while another daemon serves the
    /// stores too ([`Stores::hold_eviction`]): this one does not know what that one stored.
    fn save_index(&self, store: &Store, handing_over: bool) {
        if store.emergency() {
            return;
        }
        let began = Instant::now();
        match store.save_index(|| handing_over || !self.eviction_held.load(Ordering::Relaxed)) {
            Ok(true) => tracing::debug!(
                "saved the index of {} in {} ms",
                store.root().display(),
                began.elapsed().as_millis()
            ),
            Ok(false) => {}
            Err(e) => crate::log::limited_for("save_index", &store.root().to_string_lossy(), |n| {
                tracing::warn!(
                    "saving the index of {}: {e}{}",
                    store.root().display(),
                    crate::log::more(n)
                )
            }),
        }
    }

    /// The daemon is draining: its janitor does no more work.
    pub fn stop_janitor(&self) {
        if let Some(j) = &self.hygiene.janitor {
            j.stop();
        }
    }

    /// After a write: evict in the background once the store is past its cap.
    pub fn after_store_write(&self, store: &Arc<Store>) {
        self.apply_cap(store);
        if store.over_cap() {
            self.evict_in_background(store);
        }
    }

    /// The store a request with this target dir reads and writes. A `[[store]]` root that
    /// holds the user's own files is not made a store ([`store::check_store_root`]): its target
    /// dirs use the default store (restores are plain copies), remembered until the config is
    /// reloaded, and the reason is logged.
    pub fn store_for(&self, target: Option<&Path>) -> io::Result<Arc<Store>> {
        let root = self.store_root(target);
        match self.store_at(&root) {
            Err(e) if store::is_not_a_store(&e) && root != self.default_root => {
                crate::log::limited_for("not_a_store", &root.to_string_lossy(), |n| {
                    tracing::warn!("{e}; using the default store{}", crate::log::more(n))
                });
                if let Some(t) = target {
                    self.note_plain_copy(t);
                    self.lock_roots()
                        .insert(t.to_path_buf(), self.default_root.clone());
                }
                self.store_at(&self.default_root)
            }
            r => r,
        }
    }

    /// Bytes restores copied to another drive where a clone was not possible,
    /// since the daemon started: a total that only grows.
    pub fn copied_bytes(&self) -> u64 {
        // Under the lock a store is replaced under: never counted twice, nor not at all.
        let stores = self.lock_stores();
        let open: u64 = stores.values().map(|s| s.plain_copied_bytes()).sum();
        open + self
            .copied_retired
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Every store opened so far.
    pub fn open_stores(&self) -> Vec<Arc<Store>> {
        self.lock_stores().values().cloned().collect()
    }

    /// The periodic eviction pass: every open store (in the background, one pass per store at
    /// a time; a vanished volume only logs), and the target-dir pools.
    pub fn evict(&self) {
        if self.no_eviction() {
            return;
        }
        for s in self.open_stores() {
            self.evict_in_background(&s);
        }
        // Asked by the timer and by the janitor: one pass at a time.
        let _one = match self.pools_pass.try_lock() {
            Ok(g) => g,
            Err(std::sync::TryLockError::WouldBlock) => return,
            Err(std::sync::TryLockError::Poisoned(p)) => p.into_inner(),
        };
        // Nor beside a daemon that handed over to this one and still ends its commands. (With no
        // pools yet there is no place for the lock, nor anything to go over.)
        let theirs = crate::pool::open_lock(&self.cfg().pool_root_dir().join(".pass.lock"));
        if let Ok(f) = &theirs
            && !crate::pool::flock(f, crate::sys::LOCK_EX | crate::sys::LOCK_NB)
        {
            return;
        }
        match crate::pool::evict_pools_short(&self.cfg(), self.pools_short()) {
            Ok(0) => {}
            Ok(n) => tracing::info!("pools: freed {n} bytes"),
            Err(e) => tracing::error!("pool eviction failed: {e}"),
        }
    }
}

/// The drive of `dir` has not answered for `t`: no store there opens.
fn unanswered(dir: &Path, t: Duration) -> io::Error {
    io::Error::new(
        io::ErrorKind::NotFound,
        format!(
            "the drive of {} has not answered for {} s",
            dir.display(),
            t.as_secs()
        ),
    )
}

/// The file in the default store listing the other store roots a daemon has opened, one per
/// line, for `clean`.
pub(crate) const OTHER_ROOTS: &str = "other-roots";

/// Add `root` to the roots recorded in the default store at `default_root`. Best effort.
fn record_root(default_root: &Path, root: &Path) {
    use crate::sys::fs::OsStrExt;
    use std::io::Write;
    let line = root.as_os_str().as_bytes();
    let file = default_root.join(OTHER_ROOTS);
    let known = std::fs::read(&file).unwrap_or_default();
    if line.contains(&b'\n') || known.split(|&b| b == b'\n').any(|l| l == line) {
        return;
    }
    let res = store::make_private_dir(default_root)
        .and_then(|()| store::mark_store(default_root))
        .and_then(|()| {
            let mut f = std::fs::File::options()
                .create(true)
                .append(true)
                .open(&file)?;
            f.write_all(&[line, b"\n"].concat())
        });
    if let Err(e) = res {
        tracing::warn!("recording store {}: {e}", root.display());
    }
}

/// The roots recorded by [`record_root`] in the default store at `default_root`.
fn recorded_roots(default_root: &Path) -> Vec<PathBuf> {
    use crate::sys::fs::OsStrExt;
    let known = std::fs::read(default_root.join(OTHER_ROOTS)).unwrap_or_default();
    known
        .split(|&b| b == b'\n')
        .filter(|l| !l.is_empty())
        .map(|l| PathBuf::from(std::ffi::OsStr::from_bytes(l)))
        .collect()
}

/// Every store root on this machine, for `clean`: the default store, the `[[store]]` roots and
/// the other roots a daemon has opened (per-volume stores). Roots other than the default are
/// listed only if they exist.
pub fn all_roots(cfg: &Config) -> Vec<PathBuf> {
    roots_in(cfg, &cfg.store_root())
}

/// [`all_roots`] with the default store at `default_root`.
fn roots_in(cfg: &Config, default_root: &Path) -> Vec<PathBuf> {
    let mut others: Vec<PathBuf> = cfg.store_overrides().into_iter().map(|(_, r)| r).collect();
    others.extend(recorded_roots(default_root));
    let mut all = vec![default_root.to_path_buf()];
    for r in others {
        if r.is_dir() && !all.contains(&r) {
            all.push(r);
        }
    }
    all
}

/// A batch of deletes of which less than this share (percent) was private frees nothing real:
/// its blobs share blocks with clones in target dirs.
const SHARED_BATCH_PERCENT: u64 = 10;

/// Batches together say so only once they hold this much: the oldest files of a store are
/// mostly small ones, and a few of those say nothing of the rest (seen: a store 40 GiB past its
/// cap, on a drive with 11 GiB free, whose passes all ended after some 100 KB).
const SHARED_TELLS: u64 = 64 << 20;

/// See [`Stores::hold_eviction`].
const HOLD_MAX: Duration = Duration::from_secs(600);
const HOLD_LOW: Duration = Duration::from_secs(30);

/// See [`Stores::index_tick`].
const CUT_BACK_EVERY: Duration = Duration::from_secs(60);

impl Hygiene {
    /// Enter or leave emergency on `store` by `free`, the free space on the store's own volume:
    /// below `emergency_free` it begins (`emergency_entered`, and the janitor at once), at
    /// twice that it ends. Emergency only stops store writes; restores go on.
    fn observe(&self, store: &Store, free: Option<u64>) {
        let Some(free) = free else {
            return;
        };
        if free < self.emergency_free {
            if store.set_emergency(true) {
                self.stats.emergency_entered.fetch_add(1, Ordering::Relaxed);
                let root = store.root().display();
                crate::log::limited_for("emergency", &root.to_string(), |n| {
                    tracing::warn!(
                        "{root} has {free} bytes free: emergency (nothing new is stored){}",
                        crate::log::more(n)
                    )
                });
                self.maintenance(format!(
                    "store {root}: emergency, {free} bytes free (nothing new is stored)"
                ));
                if let Some(j) = &self.janitor {
                    j.trigger(true);
                }
            }
        } else if free >= self.emergency_free.saturating_mul(2) && store.set_emergency(false) {
            let root = store.root().display();
            crate::log::limited_for("emergency_over", &root.to_string(), |n| {
                tracing::info!(
                    "{root} has {free} bytes free: emergency over{}",
                    crate::log::more(n)
                )
            });
            self.maintenance(format!(
                "store {root}: emergency over, {free} bytes free (storing again)"
            ));
        }
    }

    /// Report `what` as a maintenance event, if the daemon listens.
    fn maintenance(&self, what: String) {
        self.maintenance.report(what);
    }

    /// One eviction pass over `store`, claimed by the caller and released here, then the
    /// janitor's: its reclaim pass on this thread if `sync`, else all of it on its worker.
    fn pass(&self, store: &Store, floor: u64, sync: bool) {
        /// Ends the store's pass, also when it panics: the next can run.
        struct Ends<'a>(&'a Store);
        impl Drop for Ends<'_> {
            fn drop(&mut self) {
                self.0.end_eviction();
            }
        }
        let ends = Ends(store);
        // A crashed daemon's half-written files, whose successor started within the hour:
        // they are in no index, so no cap or floor counts them.
        if let Err(e) = store.clean_tmp(store::TMP_MAX_AGE) {
            crate::log::limited_for("clean_tmp", &store.root().to_string_lossy(), |n| {
                tracing::warn!(
                    "cleaning {}: {e}{}",
                    store.root().join("tmp").display(),
                    crate::log::more(n)
                )
            });
        }
        if let Err(e) = self.evict_pass(store, floor) {
            tracing::error!("eviction of {} failed: {e}", store.root().display());
        }
        drop(ends);
        match &self.janitor {
            Some(j) if sync => j.run_now(),
            Some(j) => j.after_eviction(),
            None => {}
        }
    }

    /// One eviction pass over `store`: down to its cap, or further by however much its volume
    /// is short of `floor` bytes free and the store has not already given up (see
    /// [`Store::evict_for`]). Free space is read once, as the pass starts. Short of the floor,
    /// the deletes are measured by their private bytes ([`store::Batch`]), [`SHARED_TELLS`] at a
    /// time: where less than 10% was private they freed nothing (the blocks are shared with
    /// clones in target dirs), and that stops deleting for this pass (`eviction_stopped_shared`); the
    /// janitor, which runs next, makes room instead. What other writers do to free space
    /// meanwhile never stops it.
    fn evict_pass(&self, store: &Store, floor: u64) -> io::Result<u64> {
        let mut free = read_free(&self.hooks, store.root());
        self.observe(store, free);
        if !store.indexed() {
            // The walk of a large store takes minutes: what is free then counts.
            store.wait_indexed();
            free = read_free(&self.hooks, store.root());
            self.observe(store, free);
        }
        if free.is_none_or(|f| f >= floor) {
            return store.evict_for(free, floor);
        }
        let mut all = (0u64, 0u64);
        store.evict_for_measured(free, floor, &mut |b| {
            let Some(private) = b.private else {
                return true;
            };
            all = (all.0 + b.bytes, all.1 + private);
            if all.0 < SHARED_TELLS {
                return true;
            }
            let (bytes, private) = std::mem::take(&mut all);
            if private >= bytes / 100 * SHARED_BATCH_PERCENT {
                return true;
            }
            self.stats
                .eviction_stopped_shared
                .fetch_add(1, Ordering::Relaxed);
            crate::log::limited_for(
                "eviction_stopped_shared",
                &store.root().to_string_lossy(),
                |n| {
                    tracing::info!(
                        "eviction of {}: deleting {bytes} bytes freed {private}: their blocks are \
                     shared with target dirs; stopped{}",
                        store.root().display(),
                        crate::log::more(n)
                    )
                },
            );
            false
        })
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::daemon::state::State;
    use crate::test_util::state_paths as paths;

    #[test]
    fn many_at_once_open_a_store_once() {
        let td = tempfile::tempdir().unwrap();
        let p = paths(td.path());
        let mut opts = Options::for_paths(&p);
        opts.store_root = td.path().join("store");
        let st = State::new(&p, Config::default(), opts);
        let opened: Vec<Arc<Store>> = std::thread::scope(|s| {
            let all: Vec<_> = (0..32)
                .map(|_| s.spawn(|| st.stores.store_for(None).unwrap()))
                .collect();
            all.into_iter().map(|t| t.join().unwrap()).collect()
        });
        assert!(opened.iter().all(|o| Arc::ptr_eq(o, &opened[0])));
        assert_eq!(st.stores.opens(), 1);
    }

    /// What other machines send for their jobs tells nobody that the store is past its cap: the
    /// upkeep sees it.
    #[cfg(feature = "test-hooks")]
    #[test]
    fn the_upkeep_cuts_a_store_back_to_its_cap() {
        let td = tempfile::tempdir().unwrap();
        let p = paths(td.path());
        let mut opts = Options::for_paths(&p);
        opts.store_root = td.path().join("store");
        opts.hooks.set_cap_bytes(100_000);
        let st = State::new(&p, Config::default(), opts);
        let s = st.stores.store_for(None).unwrap();
        s.wait_indexed();
        s.begin_eviction_wait();
        s.end_eviction();
        let src = td.path().join("f");
        for i in 0..40u8 {
            std::fs::write(&src, vec![i; 10_000]).unwrap();
            s.pending(&[]).put_blob(&src).unwrap();
        }
        std::fs::remove_file(&src).unwrap();
        s.refresh_charges();
        assert!(s.over_cap());
        let by = Instant::now() + Duration::from_secs(20);
        while s.over_cap() {
            assert!(Instant::now() < by, "{} bytes left", s.charged());
            st.stores.index_tick();
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// The index is saved by the upkeep, at the end and before a handover, but not while another
    /// daemon serves the store too.
    #[test]
    fn indexes_are_saved_by_the_only_daemon() {
        let td = tempfile::tempdir().unwrap();
        let p = paths(td.path());
        let mut opts = Options::for_paths(&p);
        opts.store_root = td.path().join("store");
        let st = State::new(&p, Config::default(), opts);
        let s = st.stores.store_for(None).unwrap();
        s.wait_indexed();
        let file = s.root().join(store::INDEX_FILE);
        let src = td.path().join("f");
        let saved = |what: &str, save: &dyn Fn()| {
            let _ = std::fs::remove_file(&file);
            std::fs::write(&src, what).unwrap();
            s.put_blob(&src).unwrap();
            save();
            file.exists()
        };
        st.stores.hold_eviction(true);
        assert!(!saved("a", &|| st.stores.index_tick()));
        assert!(!saved("b", &|| st.stores.save_indexes(false)));
        assert!(saved("c", &|| st.stores.save_indexes(true)));
        st.stores.hold_eviction(false);
        assert!(saved("d", &|| st.stores.save_indexes(false)));
        s.set_emergency(true);
        assert!(!saved("e", &|| st.stores.save_indexes(true)));
    }

    #[test]
    fn vanished_store_root_is_chosen_again() {
        let td = tempfile::tempdir().unwrap();
        let p = paths(td.path());
        let mut opts = Options::for_paths(&p);
        opts.store_root = td.path().join("store");
        let st = State::new(&p, Config::default(), opts);
        let t = td.path().join("t");
        std::fs::create_dir_all(&t).unwrap();
        // Same device: the default root, memoized once it exists.
        assert_eq!(st.stores.store_root(Some(&t)), td.path().join("store"));
        st.stores
            .lock_roots()
            .insert(t.clone(), td.path().join("gone-store"));
        assert_eq!(st.stores.store_root(Some(&t)), td.path().join("store"));
        let a = st.stores.store_for(Some(&t)).unwrap();
        let b = st.stores.store_for(Some(&t)).unwrap();
        assert!(Arc::ptr_eq(&a, &b));
        // The store dir is deleted: reopened (and recreated), not reused.
        std::fs::remove_dir_all(td.path().join("store")).unwrap();
        let c = st.stores.store_for(Some(&t)).unwrap();
        assert!(!Arc::ptr_eq(&a, &c));
        assert!(td.path().join("store/blobs").is_dir());
        assert!(Arc::ptr_eq(&c, &st.stores.store_for(Some(&t)).unwrap()));
    }

    /// What the stores may hold counts the blocks target dirs share beside the caps, as what
    /// they hold does.
    #[cfg(target_os = "macos")]
    #[test]
    fn room_counts_what_target_dirs_share() {
        let td = tempfile::tempdir().unwrap();
        let p = paths(td.path());
        let mut opts = Options::for_paths(&p);
        opts.store_root = td.path().join("store");
        let st = State::new(&p, Config::default(), opts);
        let cap = st.stores.cap(&td.path().join("store"));
        assert_eq!(st.stores.room(), cap);
        let out = td.path().join("out");
        std::fs::write(&out, vec![1u8; 1 << 20]).unwrap();
        let s = st.stores.store_for(None).unwrap();
        s.put_blob(&out).unwrap();
        assert_eq!(st.stores.room(), cap + (1 << 20));
        std::fs::remove_file(&out).unwrap();
        s.refresh_charges();
        assert_eq!(st.stores.room(), cap);
    }

    /// A store whose drive was unplugged and is back is opened again, and a blob of it that tore
    /// is not restored; one emptied by hand is made anew.
    #[test]
    fn a_store_back_from_an_unplugged_drive_is_opened_again() {
        use crate::sys::fs::set_mode;
        let td = tempfile::tempdir().unwrap();
        let p = paths(td.path());
        let root = td.path().join("store");
        let mut opts = Options::for_paths(&p);
        opts.store_root = root.clone();
        let st = State::new(&p, Config::default(), opts);
        let a = st.stores.store_for(None).unwrap();
        let out = td.path().join("out");
        std::fs::write(&out, vec![1u8; 5000]).unwrap();
        // The blob is an entry's: the pass after a store opens removes one that is nobody's.
        let held = a.pending(&[*blake3::hash(&[1u8; 5000]).as_bytes()]);
        let d = a.put_blob(&out).unwrap();
        let e = store::Entry {
            outputs: vec![store::OutputRef {
                path: "out".into(),
                digest: d,
                exec: false,
                size: 5000,
            }],
            stdout: Vec::new(),
            stderr: Vec::new(),
            manifest: Default::default(),
            dir_bound: false,
            compile_ms: 0,
            prekey: None,
            unit: None,
            remote: false,
        };
        a.put(&[4; 32], &e).unwrap();
        drop(held);
        st.stores.seal_tick(0);
        assert!(Arc::ptr_eq(&a, &st.stores.store_for(None).unwrap()));
        let shard = std::fs::read_dir(root.join("blobs"))
            .unwrap()
            .flatten()
            .find_map(|e| std::fs::read_dir(e.path()).ok()?.flatten().next())
            .unwrap();
        let blob = shard.path();
        set_mode(&blob, 0o644).unwrap();
        std::fs::write(&blob, vec![0u8; 5000]).unwrap();
        set_mode(&blob, 0o444).unwrap();
        let unplugged = td.path().join("unplugged");
        std::fs::rename(&root, &unplugged).unwrap();
        st.stores.seal_tick(0);
        std::fs::rename(&unplugged, &root).unwrap();
        let b = st.stores.store_for(None).unwrap();
        assert!(!Arc::ptr_eq(&a, &b), "not opened again");
        let e = b.restore_blob(&d, &td.path().join("dst"), false);
        assert_eq!(e.unwrap_err().kind(), io::ErrorKind::InvalidData);
        assert!(Arc::ptr_eq(&b, &st.stores.store_for(None).unwrap()));
        std::fs::rename(&root, &unplugged).unwrap();
        std::fs::create_dir(&root).unwrap();
        let c = st.stores.store_for(None).unwrap();
        assert!(!Arc::ptr_eq(&b, &c), "an emptied store kept");
        c.put_blob(&out).unwrap();
    }

    /// Entries a walk indexed locked after the key arrived are read at the next tick.
    #[test]
    fn entries_locked_after_the_key_came_are_unlocked() {
        use crate::seal::SealKey;
        let td = tempfile::tempdir().unwrap();
        let p = paths(td.path());
        let mut opts = Options::for_paths(&p);
        opts.store_root = td.path().join("store");
        let sealing = Sealing::with_key(true, Some(SealKey::from_bytes(&[3; 32])));
        let stores = Stores::new(&opts, Arc::new(Config::default())).with_sealing(sealing.clone());
        let s = stores.store_for(None).unwrap();
        let e = store::Entry {
            outputs: Vec::new(),
            stdout: Vec::new(),
            stderr: Vec::new(),
            manifest: Default::default(),
            dir_bound: false,
            compile_ms: 0,
            prekey: None,
            unit: None,
            remote: false,
        };
        s.put(&[1; 32], &e).unwrap();
        sealing.set_key(None);
        s.recount();
        assert_eq!(s.locked_entries(), 1);
        // No key store hands it over here, as when it arrived at an earlier tick.
        sealing.set_key(Some(SealKey::from_bytes(&[3; 32])));
        stores.seal_tick(0);
        assert_eq!(s.locked_entries(), 0);
        assert_eq!(s.get(&[1; 32]), Some(e));
    }

    /// A store that can't be read for now is not gone: it stays open as it is.
    #[test]
    fn an_unreadable_store_is_not_opened_again() {
        use crate::sys::fs::set_mode;
        let td = tempfile::tempdir().unwrap();
        let p = paths(td.path());
        let root = td.path().join("store");
        let mut opts = Options::for_paths(&p);
        opts.store_root = root.clone();
        let st = State::new(&p, Config::default(), opts);
        let t = td.path().join("t");
        std::fs::create_dir_all(&t).unwrap();
        let a = st.stores.store_for(Some(&t)).unwrap();
        set_mode(&root, 0o000).unwrap();
        st.stores.seal_tick(0);
        let during = st.stores.store_for(Some(&t));
        set_mode(&root, 0o700).unwrap();
        assert!(Arc::ptr_eq(&a, &during.unwrap()));
        assert!(Arc::ptr_eq(&a, &st.stores.store_for(Some(&t)).unwrap()));
    }

    /// A panic in an eviction pass ends that pass only.
    #[cfg(feature = "test-hooks")]
    #[test]
    fn a_panic_does_not_stop_eviction() {
        let td = tempfile::tempdir().unwrap();
        let p = paths(td.path());
        let mut opts = Options::for_paths(&p);
        opts.store_root = td.path().join("store");
        let st = State::new(&p, Config::default(), opts);
        let s = st.stores.store_for(None).unwrap();
        // The pass the open started ends first.
        s.begin_eviction_wait();
        s.end_eviction();
        st.opts.hooks.set_free_bytes(Arc::new(|_| {
            panic!("a pass that panics (expected by this test)")
        }));
        st.stores.evict_in_background(&s);
        let deadline = Instant::now() + Duration::from_secs(20);
        while !s.begin_eviction() {
            assert!(Instant::now() < deadline, "still taken to be running");
            std::thread::sleep(Duration::from_millis(10));
        }
        s.end_eviction();
    }

    /// A store reopened through a target dir's remembered root (its dir gone) also
    /// keeps what it copied counted.
    #[test]
    fn copied_bytes_survive_a_remembered_root_vanishing() {
        let td = tempfile::tempdir().unwrap();
        let p = paths(td.path());
        let mut opts = Options::for_paths(&p);
        opts.store_root = td.path().join("store");
        let st = State::new(&p, Config::default(), opts);
        let t = td.path().join("t");
        std::fs::create_dir_all(&t).unwrap();
        let a = st.stores.store_for(Some(&t)).unwrap();
        a.add_plain_copied(24);
        assert_eq!(st.stores.copied_bytes(), 24);
        std::fs::remove_dir_all(td.path().join("store")).unwrap();
        let b = st.stores.store_for(Some(&t)).unwrap();
        assert!(!Arc::ptr_eq(&a, &b), "reopened");
        assert_eq!(st.stores.copied_bytes(), 24);
    }

    /// With the storage folder missing (a drive unplugged), no store under it
    /// opens and nothing creates the folder; once it is back, the store opens again. A store
    /// elsewhere (a `[[store]]` root) is not affected.
    #[test]
    fn missing_storage_folder_is_never_created() {
        let td = tempfile::tempdir().unwrap();
        let p = paths(td.path());
        let chosen = td.path().join("drive/rf");
        let storage = chosen.join("mmrc");
        let cfg = Config {
            storage: Some(chosen.clone()),
            ..Config::default()
        }
        .for_state_dir(&p.dir);
        let opts = Options::from_config(&p, &cfg);
        assert_eq!(opts.store_root, storage.join("store"));
        assert_eq!(opts.scratch_root, storage.join("scratch"));
        let st = State::new(&p, cfg, opts);
        let e = st.stores.store_for(None).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::NotFound, "{e}");
        assert!(st.stores.storage_missing().is_some());
        // Nor when another store opens (and would record itself in the default).
        let elsewhere = td.path().join("other-store");
        assert!(st.stores.store_at(&elsewhere).is_ok());
        assert!(!chosen.exists(), "the storage folder was created");
        std::fs::create_dir_all(&chosen).unwrap();
        crate::storage::make_owned(&storage).unwrap();
        crate::storage::mark_ready(&storage).unwrap();
        assert!(st.stores.storage_missing().is_none());
        // Nor is it missing for one read of it that failed.
        crate::storage::UNREADABLE.with(|n| n.set(1));
        assert!(st.stores.storage_missing().is_none());
        assert!(st.stores.store_for(None).is_ok());
        assert!(storage.join("store/blobs").is_dir());
    }

    /// A store in the storage folder takes the cap the folder's budget sets, above its own
    /// cap when it is sized from the volume, at most its own when `cache_size_gb` sets it; a
    /// store outside the folder keeps its own.
    #[test]
    fn budget_cap_goes_above_an_auto_cap() {
        let td = tempfile::tempdir().unwrap();
        let p = paths(td.path());
        let chosen = td.path().join("drive");
        let storage = chosen.join("mmrc");
        std::fs::create_dir_all(&chosen).unwrap();
        crate::storage::make_owned(&storage).unwrap();
        crate::storage::mark_ready(&storage).unwrap();
        let with = |gb: Option<u64>| {
            let cfg = Config {
                storage: Some(chosen.clone()),
                cache_size_gb: gb,
                ..Config::default()
            }
            .for_state_dir(&p.dir);
            let opts = Options::from_config(&p, &cfg);
            State::new(&p, cfg, opts)
        };
        let st = with(None);
        let s = st.stores.store_for(None).unwrap();
        let own = st.stores.own_cap(s.root());
        assert_eq!(st.stores.folder_usage().ceiling, None);
        assert_eq!(st.stores.cap(s.root()), own, "no pass yet");
        st.stores.set_budget_cap(Some(own * 3));
        assert_eq!(st.stores.cap(s.root()), own * 3);
        assert_eq!(s.cap_bytes(), own * 3);
        st.stores.set_budget_cap(Some(own / 2));
        assert_eq!(st.stores.cap(s.root()), own / 2);
        let elsewhere = td.path().join("other-store");
        assert_eq!(st.stores.cap(&elsewhere), st.stores.own_cap(&elsewhere));
        drop(s);
        drop(st);
        let st = with(Some(1));
        let s = st.stores.store_for(None).unwrap();
        assert_eq!(st.stores.folder_usage().ceiling, Some(1 << 30));
        st.stores.set_budget_cap(Some(5 << 30));
        assert_eq!(
            st.stores.cap(s.root()),
            1 << 30,
            "cache_size_gb is a ceiling"
        );
        st.stores.set_budget_cap(Some(1 << 20));
        assert_eq!(st.stores.cap(s.root()), 1 << 20);
    }

    /// After a start, a store in the storage folder is held to no cap until the folder's budget
    /// is measured: its own cap, sized from the drive, is a fraction of what the budget lets it
    /// hold, and a first pass down to it would throw the difference away.
    #[test]
    fn a_store_waits_for_its_folders_budget() {
        let td = tempfile::tempdir().unwrap();
        let p = paths(td.path());
        let chosen = td.path().join("drive");
        let storage = chosen.join("mmrc");
        std::fs::create_dir_all(&chosen).unwrap();
        crate::storage::make_owned(&storage).unwrap();
        crate::storage::mark_ready(&storage).unwrap();
        let cfg = Config {
            storage: Some(chosen.clone()),
            ..Config::default()
        }
        .for_state_dir(&p.dir);
        let opts = Options::from_config(&p, &cfg);
        let st = State::new(&p, cfg, opts);
        // As if the drive were tiny: any entry is past the store's own cap.
        let root = st.opts.store_root.clone();
        (st.stores.auto_caps.lock().unwrap()).insert(root.clone(), 1);
        assert!(!st.stores.awaits_budget(&td.path().join("elsewhere")));
        assert!(st.stores.awaits_budget(&root));
        let s = st.stores.store_for(None).unwrap();
        s.wait_indexed();
        assert!(st.stores.folder_indexed());
        let e = store::Entry {
            outputs: Vec::new(),
            stdout: vec![7; 4000],
            stderr: Vec::new(),
            manifest: Default::default(),
            dir_bound: false,
            compile_ms: 0,
            prekey: None,
            unit: None,
            remote: false,
        };
        s.put(&[7; 32], &e).unwrap();
        let held = s.bytes();
        assert!(held > 1);
        st.stores.after_store_write(&s);
        st.stores.evict_now(&s);
        assert_eq!(s.bytes(), held, "no budget yet");
        st.stores.set_budget_cap(Some(1 << 30));
        st.stores.evict_now(&s);
        assert_eq!(s.bytes(), held, "within the budget");
        // No budget can be told: its own cap holds.
        st.stores.set_budget_cap(None);
        st.stores.evict_now(&s);
        assert_eq!(s.bytes(), 0);
    }

    /// The build a newer one replaced goes though the daemon before this one still runs, which it
    /// may for hours.
    #[cfg(feature = "test-hooks")]
    #[test]
    fn replaced_builds_go_while_an_older_daemon_drains() {
        let td = tempfile::tempdir().unwrap();
        let p = paths(td.path());
        let mut opts = Options::for_paths(&p);
        opts.store_root = td.path().join("store");
        let st = State::new(&p, Config::default(), opts);
        let s = st.stores.store_for(None).unwrap();
        s.wait_indexed();
        st.stores.hold_eviction(true);
        for version in 0..3u8 {
            let out = td.path().join("out");
            std::fs::write(&out, [version; 100]).unwrap();
            let e = store::Entry {
                outputs: vec![store::OutputRef {
                    path: "@T@/debug/deps/libapp-0000000000000001.rlib".into(),
                    digest: s.put_blob(&out).unwrap(),
                    exec: false,
                    size: 100,
                }],
                stdout: Vec::new(),
                stderr: Vec::new(),
                manifest: Default::default(),
                dir_bound: false,
                compile_ms: 0,
                prekey: Some([9; 32]),
                unit: None,
                remote: false,
            };
            s.put(&[version; 32], &e).unwrap();
            s.claim(&[version; 32], &e, td.path());
            std::thread::sleep(Duration::from_millis(2));
        }
        // (Not looked up: that would make it the newest.)
        let all = s.bytes();
        st.stores.drop_superseded(None);
        assert_eq!(s.bytes(), all, "held off right after the handover");
        st.stores.hooks.set_refusal_age(HOLD_MAX);
        st.stores.drop_superseded(None);
        assert!(s.get(&[0; 32]).is_none() && s.get(&[1; 32]).is_none());
        assert!(s.get(&[2; 32]).is_some(), "the newest stays");
    }

    /// A nearly full drive has the store give up entries before any budget pass has measured
    /// the folder; one with enough free does not.
    #[cfg(feature = "test-hooks")]
    #[test]
    fn a_nearly_full_drive_makes_the_store_give_way_at_once() {
        let td = tempfile::tempdir().unwrap();
        let p = paths(td.path());
        let chosen = td.path().join("drive");
        let storage = chosen.join("mmrc");
        std::fs::create_dir_all(&chosen).unwrap();
        crate::storage::make_owned(&storage).unwrap();
        crate::storage::mark_ready(&storage).unwrap();
        let cfg = Config {
            storage: Some(chosen.clone()),
            ..Config::default()
        }
        .for_state_dir(&p.dir);
        let opts = Options::from_config(&p, &cfg);
        let st = State::new(&p, cfg, opts);
        let root = st.opts.store_root.clone();
        (st.stores.auto_caps.lock().unwrap()).insert(root.clone(), 4000);
        let s = st.stores.store_for(None).unwrap();
        s.wait_indexed();
        for i in 0..4u8 {
            let e = store::Entry {
                outputs: Vec::new(),
                stdout: vec![i; 4000],
                stderr: Vec::new(),
                manifest: Default::default(),
                dir_bound: false,
                compile_ms: 0,
                prekey: None,
                unit: None,
                remote: false,
            };
            s.put(&[i; 32], &e).unwrap();
        }
        let held = s.bytes();
        let volume = store::volume_bytes(&root).unwrap();
        st.stores
            .hooks
            .set_free_bytes(Arc::new(move |_| Some(volume / 2)));
        assert!(!st.stores.make_room());
        assert!(st.stores.awaits_budget(&root));
        st.stores
            .hooks
            .set_free_bytes(Arc::new(move |_| Some(volume / 100)));
        // Not while the pass a store starts with still runs.
        let deadline = Instant::now() + Duration::from_secs(30);
        while !st.stores.make_room() {
            assert!(Instant::now() < deadline, "never made room");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(st.stores.cap(&root), 1000, "a quarter of its own");
        // Another daemon serves the store too: held off, but not for long on such a drive.
        st.stores.hold_eviction(true);
        assert!(st.stores.no_eviction());
        st.stores.hooks.set_refusal_age(HOLD_LOW);
        assert!(!st.stores.no_eviction());
        let hooks = &st.stores.hooks;
        hooks.set_free_bytes(Arc::new(move |_| Some(volume / 2)));
        assert!(st.stores.no_eviction(), "room enough to wait");
        hooks.set_free_bytes(Arc::new(move |_| Some(volume / 100)));
        hooks.set_refusal_age(Duration::ZERO);
        st.stores.hold_eviction(false);
        st.stores.evict_now(&s);
        assert!(s.bytes() < held, "{} of {held}", s.bytes());
        assert!(!st.stores.make_room(), "down to the least already");
        assert!(st.stores.drive_is_low());
        st.stores
            .hooks
            .set_free_bytes(Arc::new(move |_| Some(volume / 2)));
        assert!(!st.stores.drive_is_low());
    }

    /// The bytes copied instead of cloned only grow: a store opened again (its
    /// dir gone, a drive plugged back in) keeps what the old one counted.
    #[test]
    fn copied_bytes_survive_a_reopened_store() {
        let td = tempfile::tempdir().unwrap();
        let p = paths(td.path());
        let mut opts = Options::for_paths(&p);
        opts.store_root = td.path().join("store");
        let st = State::new(&p, Config::default(), opts);
        let a = st.stores.store_for(None).unwrap();
        a.add_plain_copied(100);
        assert_eq!(st.stores.copied_bytes(), 100);
        std::fs::remove_dir_all(td.path().join("store")).unwrap();
        let b = st.stores.store_for(None).unwrap();
        assert!(!Arc::ptr_eq(&a, &b));
        assert_eq!(st.stores.copied_bytes(), 100);
        b.add_plain_copied(5);
        assert_eq!(st.stores.copied_bytes(), 105);
    }

    /// The store roots remembered for target dirs stay bounded however many target dirs
    /// the daemon sees.
    #[test]
    fn store_root_memo_is_bounded() {
        let td = tempfile::tempdir().unwrap();
        let p = paths(td.path());
        let mut opts = Options::for_paths(&p);
        opts.store_root = td.path().join("store");
        let stores = Stores::new(&opts, Arc::new(Config::default()));
        for i in 0..=ROOTS_KEPT {
            let t = td.path().join(format!("t{i}"));
            assert_eq!(stores.store_root(Some(&t)), opts.store_root);
            assert!(stores.lock_roots().len() <= ROOTS_KEPT, "after {i}");
        }
        let last = td.path().join(format!("t{ROOTS_KEPT}"));
        assert!(stores.lock_roots().contains_key(&last));
    }

    /// The cap follows a config reload: the next check uses the new one, not the cap the
    /// store was opened with.
    #[test]
    fn store_cap_follows_config_reload() {
        let td = tempfile::tempdir().unwrap();
        let p = paths(td.path());
        let st = State::new(&p, Config::default(), Options::for_paths(&p));
        let s = st.stores.store_for(None).unwrap();
        // The pass the open started is over before anything is stored.
        st.stores.evict_now(&s);
        let src = td.path().join("b");
        std::fs::write(&src, vec![1u8; 4000]).unwrap();
        let d = s.put_blob(&src).unwrap();
        // The blob's own: no clone of it left.
        std::fs::remove_file(&src).unwrap();
        let entry = store::Entry {
            outputs: vec![store::OutputRef {
                path: "o".into(),
                digest: d,
                exec: false,
                size: 4000,
            }],
            stdout: vec![],
            stderr: vec![],
            manifest: Default::default(),
            dir_bound: false,
            compile_ms: 0,
            prekey: None,
            unit: None,
            remote: false,
        };
        s.put(&[1; 32], &entry).unwrap();
        st.stores.evict_now(&s);
        assert!(s.has_blob(&d), "under the default cap");
        let small = Config {
            cache_size_gb: Some(0),
            ..Config::default()
        };
        st.set_config(small, None);
        st.stores.after_store_write(&s);
        assert_eq!(s.cap_bytes(), 0);
        st.stores.evict_now(&s);
        assert!(!s.has_blob(&d), "evicted to the new cap");
        assert_eq!(s.bytes(), 0);
    }

    /// A target dir on a device with no store is restored to by plain copies; its mount
    /// point is recorded once for doctor, and forgotten when a reload gives it a store.
    #[cfg(feature = "test-hooks")]
    #[test]
    fn plain_copy_mounts_recorded_for_devices_without_a_store() {
        let td = tempfile::tempdir().unwrap();
        let p = paths(td.path());
        let mut opts = Options::for_paths(&p);
        opts.store_root = td.path().join("store");
        let ext = td.path().join("ext");
        std::fs::create_dir_all(&ext).unwrap();
        let stores = Stores::new(&opts, Arc::new(Config::default()))
            .with_devices(vec![(td.path().to_path_buf(), 1), (ext.clone(), 2)]);
        let (here, there) = (td.path().join("t"), ext.join("t"));
        assert_eq!(stores.store_root(Some(&here)), opts.store_root);
        assert!(stores.plain_copy_mounts().is_empty());
        assert_eq!(stores.store_root(Some(&there)), opts.store_root);
        assert_eq!(stores.store_root(Some(&ext.join("u"))), opts.store_root);
        assert_eq!(stores.plain_copy_mounts(), std::slice::from_ref(&ext));
        // A target dir's notice names its drive's mount.
        assert_eq!(stores.plain_copy_mount_of(&there), Some(ext.clone()));
        assert_eq!(stores.plain_copy_mount_of(&here), None);
        let per_volume = Config {
            per_volume_stores: Some(true),
            ..Config::default()
        };
        stores.set_config(Arc::new(per_volume));
        assert!(stores.plain_copy_mounts().is_empty());
        assert_eq!(
            stores.store_root(Some(&there)),
            store::per_volume_root(&ext)
        );
        assert!(stores.plain_copy_mounts().is_empty());
    }

    /// A `[[store]]` added (or removed) by a reload is followed at once; overrides given
    /// only in `Options` (tests) stay.
    #[cfg(feature = "test-hooks")]
    #[test]
    fn store_overrides_follow_config_reload() {
        let td = tempfile::tempdir().unwrap();
        let p = paths(td.path());
        let mut opts = Options::for_paths(&p);
        opts.store_root = td.path().join("store");
        let (ext, other) = (td.path().join("ext"), td.path().join("other"));
        let other_root = td.path().join("other-store");
        opts.store_overrides = vec![(other.clone(), other_root.clone())];
        for d in [&ext, &other] {
            std::fs::create_dir_all(d).unwrap();
        }
        let stores = Stores::new(&opts, Arc::new(Config::default())).with_devices(vec![
            (td.path().to_path_buf(), 1),
            (ext.clone(), 2),
            (other.clone(), 3),
        ]);
        let there = ext.join("t");
        assert_eq!(stores.store_root(Some(&there)), opts.store_root);
        let ext_root = td.path().join("ext-store");
        let with_store = Config {
            store: vec![crate::config::StoreOverride {
                mount: ext.clone(),
                root: ext_root.clone(),
            }],
            ..Config::default()
        };
        stores.set_config(Arc::new(with_store));
        assert_eq!(stores.store_root(Some(&there)), ext_root);
        assert!(stores.plain_copy_mounts().is_empty());
        assert_eq!(stores.store_root(Some(&other.join("t"))), other_root);
        // Removed again: the default store.
        stores.set_config(Arc::new(Config::default()));
        assert_eq!(stores.store_root(Some(&there)), opts.store_root);
        assert_eq!(stores.store_root(Some(&other.join("t"))), other_root);
    }

    /// The drive of a `[[store]]` root hangs: its target dirs' requests are refused a store in
    /// a few seconds, an open one too, and nothing evicts there, while the default store
    /// serves; once it answers, so does the store.
    #[cfg(feature = "test-hooks")]
    #[test]
    fn a_hanging_drive_of_another_store_holds_up_nothing() {
        use std::sync::atomic::{AtomicBool, AtomicU64};
        let td = tempfile::tempdir().unwrap();
        let p = paths(td.path());
        let mut opts = Options::for_paths(&p);
        opts.store_root = td.path().join("store");
        opts.drive_hung_after = Duration::from_millis(300);
        let (ext, root) = (td.path().join("ext"), td.path().join("ext-store"));
        std::fs::create_dir_all(&ext).unwrap();
        opts.store_overrides = vec![(ext.clone(), root.clone())];
        let hangs = Arc::new(AtomicBool::new(true));
        let h = hangs.clone();
        opts.hooks.on(
            crate::daemon::hooks::HookPoint::DriveAsked,
            Arc::new(move || {
                while h.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(5));
                }
            }),
        );
        let passes = Arc::new(AtomicU64::new(0));
        let n = passes.clone();
        opts.hooks.set_free_bytes(Arc::new(move |_| {
            n.fetch_add(1, Ordering::Relaxed);
            Some(u64::MAX)
        }));
        // The default store's own watch is not started: it answers.
        let stores = Stores::new(&opts, Arc::new(Config::default()))
            .with_devices(vec![(td.path().to_path_buf(), 1), (ext.clone(), 2)]);
        let t = ext.join("t");
        let until = |hung: bool| {
            let began = Instant::now();
            while stores.hung(&root).is_some() != hung {
                assert!(began.elapsed() < Duration::from_secs(20), "stays {}", !hung);
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        let e = stores.store_for(Some(&t)).unwrap_err();
        assert!(e.to_string().contains("has not answered"), "{e}");
        assert!(!root.exists(), "its drive was touched");
        assert!(stores.store_for(None).is_ok());
        hangs.store(false, Ordering::Relaxed);
        until(false);
        let s = stores.store_for(Some(&t)).unwrap();
        assert_eq!(s.root(), root);
        assert!(stores.store_has_room(&s));
        // The pass its open started ends first.
        s.begin_eviction_wait();
        s.end_eviction();
        hangs.store(true, Ordering::Relaxed);
        until(true);
        assert!(stores.store_for(Some(&t)).is_err(), "the open store");
        let before = passes.load(Ordering::Relaxed);
        assert!(!stores.store_has_room(&s));
        stores.evict_in_background(&s);
        s.begin_eviction_wait();
        s.end_eviction();
        assert_eq!(passes.load(Ordering::Relaxed), before, "a pass ran");
        hangs.store(false, Ordering::Relaxed);
        until(false);
        assert!(Arc::ptr_eq(&s, &stores.store_for(Some(&t)).unwrap()));
        assert_eq!(stores.others.lock().unwrap().len(), 1, "one watch");
    }

    /// Past [`WATCHES`] roots, none gets a watch of its own.
    #[test]
    fn drive_watches_are_bounded() {
        let td = tempfile::tempdir().unwrap();
        let opts = Options::for_paths(&paths(td.path()));
        let stores = Stores::new(&opts, Arc::new(Config::default()));
        for i in 0..WATCHES + 3 {
            stores.hung(&td.path().join(format!("s{i}")));
        }
        assert_eq!(stores.others.lock().unwrap().len(), WATCHES);
    }

    /// A `[[store]]` root holding the user's own files is not made a store:
    /// its target dirs use the default store, and the dir is left as it was.
    #[cfg(feature = "test-hooks")]
    #[test]
    fn a_store_root_holding_the_users_files_is_not_used() {
        use crate::sys::fs::PermissionsExt;
        let td = tempfile::tempdir().unwrap();
        let p = paths(td.path());
        let mut opts = Options::for_paths(&p);
        opts.store_root = td.path().join("store");
        let (ext, data) = (td.path().join("ext"), td.path().join("data"));
        std::fs::create_dir_all(&ext).unwrap();
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(data.join("notes.txt"), "mine").unwrap();
        std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o755)).unwrap();
        let stores = Stores::new(&opts, Arc::new(Config::default()))
            .with_devices(vec![(td.path().to_path_buf(), 1), (ext.clone(), 2)]);
        stores.set_config(Arc::new(Config {
            store: vec![crate::config::StoreOverride {
                mount: ext.clone(),
                root: data.clone(),
            }],
            ..Config::default()
        }));
        let t = ext.join("t");
        for _ in 0..2 {
            let s = stores.store_for(Some(&t)).unwrap();
            assert_eq!(s.root(), opts.store_root);
        }
        assert!(!data.join("blobs").exists());
        let mode = std::fs::metadata(&data).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o755);
    }

    /// An eviction pass removes what a crashed daemon left in the store's
    /// `tmp/` (not only the next daemon's open).
    #[test]
    fn eviction_pass_sweeps_a_crashed_daemons_tmp() {
        let td = tempfile::tempdir().unwrap();
        let p = paths(td.path());
        let st = State::new(&p, Config::default(), Options::for_paths(&p));
        let s = st.stores.store_for(None).unwrap();
        st.stores.evict_now(&s);
        let left = s.root().join("tmp/99999999-1");
        std::fs::write(&left, "crashed").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&left)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - Duration::from_secs(2 * 3600))
            .unwrap();
        st.stores.evict_now(&s);
        assert!(
            !left.exists(),
            "a crashed daemon's tmp file outlived an eviction pass"
        );
    }

    /// `clean`'s roots: the default, `[[store]]` roots and recorded roots, each once and only
    /// if it exists. A store no daemon recorded nor the config names is not looked for (no
    /// scan of `/Volumes`).
    #[test]
    fn roots_in_lists_every_store_once() {
        let td = tempfile::tempdir().unwrap();
        let default = td.path().join("state/store");
        let (configured, opened) = (td.path().join("conf"), td.path().join("v2/.mmrc-store"));
        let unrecorded = td.path().join("v3/.mmrc-store");
        for d in [&configured, &opened, &unrecorded] {
            std::fs::create_dir_all(d).unwrap();
        }
        record_root(&default, &opened);
        record_root(&default, &opened);
        record_root(&default, &configured);
        let cfg: Config = toml::from_str(&format!(
            "[[store]]\nmount = \"/m\"\nroot = {:?}\n[[store]]\nmount = \"/n\"\nroot = \"/missing\"\n",
            configured
        ))
        .unwrap();
        assert_eq!(
            roots_in(&cfg, &default),
            vec![default.clone(), configured, opened]
        );
        assert_eq!(roots_in(&Config::default(), &td.path().join("x")).len(), 1);
    }
}
