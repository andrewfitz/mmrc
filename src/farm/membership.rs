//! This machine's farm: its identity, the farm's records (`<state dir>/farm.json`), and the
//! preferences it keeps about other members (`<state dir>/farm-local.json`: addresses,
//! `send` switches, the farm tag secret). Both files are 0600.

use crate::farm::Summary;
use crate::farm::members::{
    self, Body, Caps, FarmId, Hash, Member, Merged, Record, Records, Role, View,
};
use crate::farm::secret::FarmSecret;
use crate::net::identity::{Identity, PublicKey, fingerprint, hex, replace_private, unhex};
use crate::net::tls::{Admit, Intent};
use crate::net::vpn::Endpoints;
use crate::remote::proto::NodeId;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

/// The farm's records.
pub const FARM_FILE: &str = "farm.json";
/// What this machine keeps about the other members.
pub const LOCAL_FILE: &str = "farm-local.json";
/// The format of both files.
const FORMAT: u32 = 1;
/// Addresses kept per member.
const ADDRESSES_KEPT: usize = 4;
/// How far past the held tag secret's epoch an offered one may be.
const SECRET_LEAP: u64 = 1 << 20;

#[derive(Serialize, Deserialize)]
struct FarmFile {
    format: u32,
    records: Records,
}

/// What this machine keeps about other members, by key (hex).
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default)]
pub struct Local {
    pub format: u32,
    /// Addresses each member was last reached at, best first.
    pub addresses: BTreeMap<String, Vec<SocketAddr>>,
    /// Addresses given by `mmrc farm add` (any member may answer there).
    pub extra: Vec<SocketAddr>,
    /// Members no compile work goes to (watch only).
    pub send_off: BTreeSet<String>,
    /// Members this machine never connects to.
    pub disabled: BTreeSet<String>,
    /// Private-network joins acknowledged (member keys, hex).
    pub acked: BTreeSet<String>,
    /// Members that proved this machine's PIN (keys, hex).
    pub pin_allowed: BTreeSet<String>,
    /// The farm tag secret.
    pub secret: Option<FarmSecret>,
    /// Networks this machine has been on (ids).
    pub networks_seen: BTreeSet<String>,
    /// Per network id, the members this machine reached over it (keys, hex).
    pub seen_on: BTreeMap<String, BTreeSet<String>>,
    /// The secrets of the tokens this machine made: id (hex) → secret (hex).
    pub tokens: BTreeMap<String, String>,
    /// How long each ephemeral member has gone unseen while this machine was awake and
    /// connected (key hex → seconds; [`crate::farm::ephemeral`]).
    pub unseen: BTreeMap<String, u64>,
    /// Where each member said it may be reached over a VPN, by key (hex).
    pub vpn: BTreeMap<String, Reach>,
    /// Where each member said its direct listeners may be reached, by key (hex).
    pub direct: BTreeMap<String, Vec<SocketAddr>>,
    /// Link-local addresses each member proved itself at over a direct link, by key (hex).
    pub direct_heard: BTreeMap<String, Vec<SocketAddr>>,
}

/// Where a member said it may be reached over a VPN.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default)]
pub struct Reach {
    /// Its VPN addresses, at its farm port.
    pub addrs: Vec<SocketAddr>,
    /// Its VPN name (Tailscale MagicDNS, NetBird) and its farm port.
    pub name: Option<(String, u16)>,
}

/// Whether `name` is a DNS name: labels of letters, digits and hyphens, at most 253 bytes.
fn dns_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 253
        && name.split('.').all(|l| {
            !l.is_empty()
                && l.len() <= 63
                && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

/// A member to keep a link to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PeerSpec {
    /// Its name (unique among the members: else `name (fp)`).
    pub host: String,
    pub key: PublicKey,
    /// Compile work may go to it.
    pub send: bool,
}

/// Told of the records this machine signed just now (none: another change).
type Listener = Box<dyn Fn(&[Record]) + Send + Sync>;

struct Inner {
    records: Records,
    view: View,
    local: Local,
    /// The records' digest ([`Records::digest`]), kept with them.
    digest: [u8; 32],
    /// The records' hashes, kept with them.
    hashes: Arc<HashSet<Hash>>,
    /// The digest of the records last saved.
    saved: std::cell::Cell<Option<[u8; 32]>>,
    /// Why the last save failed.
    unsaved: std::cell::RefCell<Option<String>>,
}

impl Inner {
    fn new(records: Records, view: View, local: Local) -> Inner {
        let mut g = Inner {
            records,
            view,
            local,
            digest: [0; 32],
            hashes: Arc::default(),
            saved: Default::default(),
            unsaved: Default::default(),
        };
        g.rehash();
        g
    }

    /// The digest and hashes of the records as they are now.
    fn rehash(&mut self) {
        let hashes: HashSet<Hash> = self.records.hashes();
        let mut sorted: Vec<&Hash> = hashes.iter().collect();
        sorted.sort();
        let mut h = blake3::Hasher::new();
        for x in sorted {
            h.update(x);
        }
        self.digest = *h.finalize().as_bytes();
        self.hashes = Arc::new(hashes);
    }
}

/// This machine's farm.
pub struct Membership {
    me: Identity,
    /// This machine's name.
    name: String,
    /// Where it is kept (`None`: kept in memory only, `unsaved` says why).
    dir: Option<PathBuf>,
    unsaved: Option<String>,
    inner: Mutex<Inner>,
    listeners: Mutex<Vec<Listener>>,
    /// Records past the caps were refused and said so.
    cap_logged: AtomicBool,
    /// Another daemon keeps the files now ([`Membership::hand_over`]).
    handed_over: AtomicBool,
}

impl std::fmt::Debug for Membership {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Membership")
            .field("me", &fingerprint(&self.me.public()))
            .finish()
    }
}

/// The name of a machine with host name `host`: its first label (`None`: it has none).
pub fn name_of_host(host: &str) -> Option<String> {
    let first = host.split('.').next().unwrap_or("").trim();
    (!first.is_empty()).then(|| first.to_string())
}

/// This machine's name: its host name's first label, else its fingerprint.
pub fn own_name(me: &Identity) -> String {
    name_of_host(&crate::remote::discovery::own_host()).unwrap_or_else(|| fingerprint(&me.public()))
}

/// The digest of records with digest `records` and tag secret `secret`.
pub fn sync_digest(records: &[u8; 32], secret: Option<&FarmSecret>) -> [u8; 32] {
    let mut h = blake3::Hasher::new();
    h.update(b"mmrc farm sync v1\0");
    h.update(records);
    h.update(&secret.map_or([0; 32], FarmSecret::digest));
    *h.finalize().as_bytes()
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> io::Result<Option<T>> {
    match std::fs::read(path) {
        Ok(b) => serde_json::from_slice(&b)
            .map(Some)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// A file's format, whatever else is in it.
#[derive(Deserialize)]
struct Format {
    format: u32,
}

fn at(path: &Path, e: &io::Error) -> io::Error {
    io::Error::new(e.kind(), format!("{}: {e}", path.display()))
}

fn newer_format(path: &Path, format: u32) -> io::Error {
    io::Error::other(format!(
        "{} is of format {format}, which this mmrc does not read (a newer one wrote it)",
        path.display()
    ))
}

/// Move `path`, which does not parse (`e`), to a name of its own, saying what follows.
fn set_aside(path: &Path, e: &io::Error, so: &str) {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let aside = (1u32..)
        .map(|n| match n {
            1 => path.with_file_name(format!("{name}.unreadable")),
            n => path.with_file_name(format!("{name}.unreadable.{n}")),
        })
        .find(|p| !p.exists())
        .unwrap_or_else(|| path.to_path_buf());
    tracing::warn!(
        "{} cannot be read ({e}): moved to {}. {so}",
        path.display(),
        aside.display()
    );
    let _ = std::fs::rename(path, &aside);
}

/// `a` with an IPv4-mapped IPv6 address as the IPv4 address it is.
pub fn canonical(a: SocketAddr) -> SocketAddr {
    match a.ip() {
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => SocketAddr::new(IpAddr::V4(v4), a.port()),
            None => a,
        },
        IpAddr::V4(_) => a,
    }
}

/// Whether `a` is worth remembering as a member's address: not loopback-only from elsewhere,
/// not an IPv6 link-local address (its scope is this machine's interface).
fn keepable(a: &SocketAddr) -> bool {
    match a.ip() {
        IpAddr::V6(v6) => (v6.segments()[0] & 0xffc0) != 0xfe80,
        IpAddr::V4(_) => true,
    }
}

impl Membership {
    /// Open the farm in `dir` (creating the identity and a one-member farm named `name` as
    /// needed). A file that holds no farm (cut short, damaged) is moved aside and a new farm
    /// founded; one that can't be read now, or is a newer mmrc's, is an error and stays.
    pub fn open(dir: &Path, name: Option<&str>) -> io::Result<Membership> {
        crate::net::machine::claim(dir);
        let me = Identity::load_or_create(dir)?;
        let name = name.map_or_else(|| own_name(&me), str::to_string);
        let farm_file = dir.join(FARM_FILE);
        let records = match read_json::<FarmFile>(&farm_file) {
            Ok(Some(f)) if f.format == FORMAT => Some(f.records),
            Ok(None) => None,
            // Not this mmrc's to replace: a newer one wrote it, or it can't be read now.
            Ok(Some(f)) => return Err(newer_format(&farm_file, f.format)),
            Err(e) if e.kind() == io::ErrorKind::InvalidData => {
                if let Ok(Some(f)) = read_json::<Format>(&farm_file)
                    && f.format > FORMAT
                {
                    return Err(newer_format(&farm_file, f.format));
                }
                set_aside(&farm_file, &e, "this machine starts a farm of its own");
                None
            }
            Err(e) => return Err(at(&farm_file, &e)),
        };
        let local_file = dir.join(LOCAL_FILE);
        let local = match read_json::<Local>(&local_file) {
            // Saving it here would drop what this mmrc does not know of it.
            Ok(Some(l)) if l.format > FORMAT => return Err(newer_format(&local_file, l.format)),
            Ok(l) => l.unwrap_or_default(),
            Err(e) if e.kind() == io::ErrorKind::InvalidData => {
                if let Ok(Some(f)) = read_json::<Format>(&local_file)
                    && f.format > FORMAT
                {
                    return Err(newer_format(&local_file, f.format));
                }
                set_aside(
                    &local_file,
                    &e,
                    "the switches of its peers, its tokens' secrets and the PINs proved here \
                     start over",
                );
                Local::default()
            }
            Err(e) => return Err(at(&local_file, &e)),
        };
        let mut records = records.unwrap_or_else(|| Records::found(&me, &name));
        let mut view = records.view();
        if !view.is_member(&me.public()) {
            tracing::warn!(
                "{} is a farm without this machine: it starts a farm of its own",
                farm_file.display()
            );
            records = Records::found(&me, &name);
            view = records.view();
        }
        let m = Membership {
            me,
            name: name.clone(),
            dir: Some(dir.to_path_buf()),
            unsaved: None,
            inner: Mutex::new(Inner::new(records, view, local)),
            listeners: Mutex::new(Vec::new()),
            cap_logged: AtomicBool::new(false),
            handed_over: AtomicBool::new(false),
        };
        {
            let mut g = m.lock();
            let mine = g
                .view
                .members
                .get(&m.me.public())
                .and_then(|x| x.name.clone());
            if mine.as_deref() != Some(m.name.as_str()) {
                g.records.add_own(
                    &m.me,
                    Body::Name {
                        name: m.name.clone(),
                    },
                );
                g.view = g.records.view();
                g.rehash();
            }
            forget_gone(&mut g);
            m.fix_secret(&mut g, false);
            m.save(&g)?;
        }
        Ok(m)
    }

    /// [`Membership::open`], else a farm of this machine alone, kept in memory only, under a
    /// key made for this run (doctor says why).
    pub fn open_or_alone(dir: &Path, name: Option<&str>) -> Membership {
        match Membership::open(dir, name) {
            Ok(m) => m,
            Err(e) => {
                let why = format!("the farm in {} cannot be opened: {e}", dir.display());
                tracing::error!("{why}. This machine has no peers until it can");
                let me = Identity::generate();
                let name = name.map_or_else(|| own_name(&me), str::to_string);
                let records = Records::found(&me, &name);
                let view = records.view();
                let m = Membership {
                    me,
                    name,
                    dir: None,
                    unsaved: Some(why),
                    inner: Mutex::new(Inner::new(records, view, Local::default())),
                    listeners: Mutex::new(Vec::new()),
                    cap_logged: AtomicBool::new(false),
                    handed_over: AtomicBool::new(false),
                };
                m.fix_secret(&mut m.lock(), false);
                m
            }
        }
    }

    /// The farm of other machines that a copied state dir brought along, put aside
    /// ([`crate::net::machine`]), while this machine is in none with others.
    pub fn copied_from(&self) -> Option<PathBuf> {
        let dir = self.dir.as_deref()?;
        if self.lock().view.members.len() > 1 {
            return None;
        }
        (crate::net::machine::farms_aside(dir).into_iter()).find(|p| {
            read_json::<FarmFile>(p)
                .ok()
                .flatten()
                .is_some_and(|f| f.format == FORMAT && f.records.view().members.len() > 1)
        })
    }

    /// Why the farm is kept in memory only.
    pub fn unsaved(&self) -> Option<&str> {
        self.unsaved.as_deref()
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Write the farm's files no more: the daemon that follows this one keeps them from here on,
    /// and what this one still hears while it drains must not replace what that one signs.
    pub fn hand_over(&self) {
        // Under the farm's lock: no write is under way when this returns.
        let _g = self.lock();
        self.handed_over.store(true, Ordering::Relaxed);
    }

    /// No daemon follows this one after all ([`Membership::hand_over`]): write the files again,
    /// what changed meanwhile now.
    pub fn take_back(&self) {
        let g = self.lock();
        self.handed_over.store(false, Ordering::Relaxed);
        self.save_logged(&g);
    }

    fn save(&self, g: &Inner) -> io::Result<()> {
        let Some(dir) = &self.dir else {
            return Ok(());
        };
        if self.handed_over.load(Ordering::Relaxed) {
            return Ok(());
        }
        if g.saved.get() != Some(g.digest) {
            let f = FarmFile {
                format: FORMAT,
                records: g.records.clone(),
            };
            replace_private(
                &dir.join(FARM_FILE),
                &serde_json::to_string(&f).map_err(io::Error::other)?,
            )?;
            g.saved.set(Some(g.digest));
        }
        let mut local = g.local.clone();
        local.format = FORMAT;
        replace_private(
            &dir.join(LOCAL_FILE),
            &serde_json::to_string_pretty(&local).map_err(io::Error::other)?,
        )
    }

    fn save_logged(&self, g: &Inner) {
        let res = self.save(g);
        if let Err(e) = &res {
            let dir = self.dir.as_deref().unwrap_or(Path::new("?"));
            tracing::warn!("saving the farm in {}: {e}", dir.display());
        }
        *g.unsaved.borrow_mut() = res.err().map(|e| e.to_string());
    }

    /// Why the last change could not be saved, if it could not: it is lost when the daemon
    /// restarts, unless another member has it.
    pub fn save_error(&self) -> Option<String> {
        self.lock().unsaved.borrow().clone()
    }

    /// Call `f` after every change of the members or their preferences.
    pub fn on_change(&self, f: Listener) {
        self.listeners
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(f);
    }

    fn changed(&self, signed: &[Record]) {
        let ls = self.listeners.lock().unwrap_or_else(|p| p.into_inner());
        for l in ls.iter() {
            l(signed);
        }
    }

    /// This machine's name.
    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn identity(&self) -> &Identity {
        &self.me
    }

    pub fn key(&self) -> PublicKey {
        self.me.public()
    }

    pub fn node(&self) -> NodeId {
        self.me.node()
    }

    pub fn farm_id(&self) -> FarmId {
        self.lock().records.farm
    }

    /// Whether `records` are of the farm this machine is in ([`Records::same_farm`]).
    pub fn in_farm(&self, records: &Records) -> bool {
        self.lock().records.same_farm(records)
    }

    pub fn view(&self) -> View {
        self.lock().view.clone()
    }

    pub fn is_member(&self, key: &PublicKey) -> bool {
        self.lock().view.is_member(key)
    }

    pub fn records(&self) -> Records {
        self.lock().records.clone()
    }

    pub fn local(&self) -> Local {
        self.lock().local.clone()
    }

    /// The sums of this machine's records' groups ([`members::sums`]).
    pub fn sums(&self) -> Vec<u64> {
        let hashes = self.lock().hashes.clone();
        members::sums(&hashes)
    }

    /// For each group whose sum in `theirs` differs from this machine's: its records here.
    pub fn unlike(&self, theirs: &[u64]) -> Vec<(u8, Vec<u64>)> {
        let hashes = self.lock().hashes.clone();
        let mine = members::sums(&hashes);
        let mut out: Vec<(u8, Vec<u64>)> = (0u8..=255)
            .filter(|g| mine.get(usize::from(*g)) != theirs.get(usize::from(*g)))
            .map(|g| (g, Vec::new()))
            .collect();
        for h in hashes.iter() {
            if let Ok(i) = out.binary_search_by_key(&h[0], |(g, _)| *g) {
                out[i].1.push(members::short(h));
            }
        }
        out
    }

    /// Of the groups `theirs` lists, the records another machine holding what they say lacks,
    /// and the ones it has that this machine lacks.
    pub fn trade(&self, theirs: &[(u8, Vec<u64>)]) -> (Vec<Record>, Vec<u64>) {
        let groups: HashSet<u8> = theirs.iter().map(|(g, _)| *g).collect();
        let has: HashSet<u64> = theirs.iter().flat_map(|(_, v)| v.iter().copied()).collect();
        let g = self.lock();
        let mine: HashSet<u64> = g.hashes.iter().map(members::short).collect();
        let give = (g.records.records.iter())
            .filter(|r| {
                let h = r.hash();
                groups.contains(&h[0]) && !has.contains(&members::short(&h))
            })
            .cloned()
            .collect();
        (give, has.difference(&mine).copied().collect())
    }

    /// The records `want` names.
    pub fn wanted(&self, want: &[u64]) -> Vec<Record> {
        if want.is_empty() {
            return Vec::new();
        }
        let want: HashSet<u64> = want.iter().copied().collect();
        (self.lock().records.records.iter())
            .filter(|r| want.contains(&members::short(&r.hash())))
            .cloned()
            .collect()
    }

    /// What two members compare to see whether they hold the same records and secret.
    pub fn digest(&self) -> [u8; 32] {
        let g = self.lock();
        sync_digest(&g.digest, g.local.secret.as_ref())
    }

    /// The farm tag secret this machine holds for its farm.
    pub fn secret(&self) -> Option<FarmSecret> {
        let g = self.lock();
        g.local.secret.clone().filter(|s| s.farm == g.records.farm)
    }

    /// The farm tag secret, for the member with node `node` (`None` for anyone else).
    pub fn secret_for(&self, node: &NodeId) -> Option<FarmSecret> {
        let key = self.key_of_node(node)?;
        if !self.lock().view.is_member(&key) {
            return None;
        }
        self.secret()
    }

    /// Take `s` if it is valid for this farm and beats the one held. Returns whether it was
    /// taken.
    pub fn offer_secret(&self, s: &FarmSecret) -> bool {
        let mut g = self.lock();
        if !s.valid(&g.records.farm, &g.view) {
            return false;
        }
        if let Some(held) = &g.local.secret
            && held.valid(&g.records.farm, &g.view)
            && (!s.beats(held) || s.epoch > held.epoch.saturating_add(SECRET_LEAP))
        {
            return false;
        }
        g.local.secret = Some(s.clone());
        self.save_logged(&g);
        drop(g);
        self.changed(&[]);
        true
    }

    /// Make a new secret at the next epoch (an admin only). Returns whether it did.
    pub fn rotate_secret(&self) -> bool {
        let mut g = self.lock();
        if !self.fix_secret(&mut g, true) {
            return false;
        }
        self.save_logged(&g);
        drop(g);
        self.changed(&[]);
        true
    }

    /// Make the held secret one of this farm's, signed by a current admin: an admin makes a new
    /// one when it has none, the one it has is not valid, or `rotate`. Returns whether it made
    /// one.
    fn fix_secret(&self, g: &mut Inner, rotate: bool) -> bool {
        if !g.view.is_admin(&self.me.public()) {
            return false;
        }
        let held = g.local.secret.as_ref().filter(|s| s.farm == g.records.farm);
        if !rotate && held.is_some_and(|s| s.valid(&g.records.farm, &g.view)) {
            return false;
        }
        let epoch = held.map_or(1, |s| s.epoch.saturating_add(1));
        g.local.secret = Some(FarmSecret::make(&self.me, g.records.farm, epoch));
        true
    }

    /// Note that this machine is on network `id` now.
    pub fn on_network(&self, id: &str) {
        if self.lock().local.networks_seen.contains(id) {
            return;
        }
        self.set_local(|l| {
            l.networks_seen.insert(id.to_string());
        });
    }

    /// Note that member `key` was reached over network `id`.
    pub fn reached_on(&self, key: &PublicKey, id: &str) {
        let k = hex(key);
        if self
            .lock()
            .local
            .seen_on
            .get(id)
            .is_some_and(|s| s.contains(&k))
        {
            return;
        }
        self.set_local(|l| {
            l.seen_on.entry(id.to_string()).or_default().insert(k);
        });
    }

    /// Whether another key has a valid member record (this machine is not alone).
    pub fn has_others(&self) -> bool {
        let me = self.key();
        self.lock().view.members.keys().any(|k| *k != me)
    }

    /// This machine's role.
    pub fn my_role(&self) -> Role {
        let me = self.key();
        self.lock()
            .view
            .members
            .get(&me)
            .map_or(Role::Worker, |m| m.role)
    }

    /// Merge records a member sent. Returns whether the farm changed. A farm that no longer
    /// has this machine (it was removed) is left: this machine founds a farm of its own.
    pub fn merge(&self, theirs: &[Record]) -> bool {
        self.merge_counted(theirs).0
    }

    /// [`Membership::merge`], also saying what was merged and refused. The signatures are
    /// checked before the farm is locked ([`members::screen`]).
    pub fn merge_counted(&self, theirs: &[Record]) -> (bool, Merged) {
        let (farm, held) = {
            let g = self.lock();
            (g.records.farm, g.hashes.clone())
        };
        let screened = members::screen(farm, &held, theirs);
        let mut g = self.lock();
        if g.records.farm != farm {
            return (false, screened.merged);
        }
        let merged = {
            let Inner {
                records, hashes, ..
            } = &mut *g;
            records.merge_screened(screened, hashes, Caps::FARM)
        };
        (self.merged(g, merged), merged)
    }

    /// The rest of a merge that did `merged`, under `g`: whether the farm changed.
    fn merged(&self, mut g: MutexGuard<'_, Inner>, merged: Merged) -> bool {
        if merged.refused > 0 && !self.cap_logged.swap(true, Ordering::Relaxed) {
            tracing::warn!(
                "the farm's records: refused {} sent by a member (signed by a key never in the \
                 farm, or past the most the farm takes); said once",
                merged.refused
            );
        }
        if merged.added == 0 {
            return false;
        }
        let view = g.records.view();
        let changed = view != g.view;
        // The admin of a removal changes the secret as it signs it ([`Membership::add`]). A
        // machine that left on its own word signed that itself: one admin, the first, does.
        let left =
            (g.view.members.keys()).any(|k| !view.is_member(k) && !view.removed.contains_key(k));
        let first = view.members.values().find(|m| m.role == Role::Admin);
        let rotate = left && first.is_some_and(|m| m.key == self.me.public());
        g.view = view;
        g.rehash();
        forget_gone(&mut g);
        if !g.view.is_member(&self.me.public()) {
            tracing::warn!("this machine was removed from its farm: it starts a farm of its own");
            self.found_own(&mut g);
        }
        let made = self.fix_secret(&mut g, rotate);
        self.save_logged(&g);
        drop(g);
        if changed || made {
            self.changed(&[]);
        }
        changed
    }

    /// A farm of this machine alone, in place of the one it was in.
    fn found_own(&self, g: &mut Inner) {
        g.records = Records::found(&self.me, &self.name);
        g.view = g.records.view();
        g.rehash();
        g.local.secret = None;
        g.local.tokens.clear();
        forget_gone(g);
    }

    /// Drop the farm this machine left for one of its own.
    pub fn start_over(&self) {
        let mut g = self.lock();
        self.found_own(&mut g);
        self.fix_secret(&mut g, false);
        self.save_logged(&g);
        drop(g);
        self.changed(&[]);
    }

    /// Sign and add `body` as this machine. Admin-only bodies need this machine to be an
    /// admin.
    pub fn add(&self, body: Body) -> Result<Record, String> {
        let mut g = self.lock();
        let admin_only = !matches!(body, Body::Founder | Body::Left | Body::Name { .. });
        if admin_only && !g.view.is_admin(&self.me.public()) {
            return Err("only an admin of the farm can do that".into());
        }
        let admin = g.view.ever_admin.contains(&self.me.public());
        if let Some(why) = g.records.over_cap(&self.me.public(), admin, &body) {
            return Err(why);
        }
        let rotate = matches!(body, Body::Remove { .. });
        let held = g.records.records.len();
        let r = g.records.add_own(&self.me, body);
        g.view = g.records.view();
        g.rehash();
        forget_gone(&mut g);
        self.fix_secret(&mut g, rotate);
        self.save_logged(&g);
        // With the joins of a farm of many heads before it.
        let signed = g.records.records[held..].to_vec();
        drop(g);
        self.changed(&signed);
        Ok(r)
    }

    /// Leave this farm for `records` (another farm this machine was admitted to), with its
    /// tag secret `secret`: the old farm's records are dropped. `Err` if `records` don't have
    /// this machine, or are not one farm's records each signed by its author
    /// ([`Records::whole`]). Joining the farm it is in already drops nothing: the records it
    /// holds stay beside them.
    pub fn adopt(&self, mut records: Records, secret: Option<FarmSecret>) -> Result<(), String> {
        records.whole()?;
        let mut view = records.view();
        if !view.is_member(&self.me.public()) {
            return Err("the farm's records do not include this machine".into());
        }
        let mut g = self.lock();
        let same = g.records.same_farm(&records);
        if same {
            let mut both = records.clone();
            both.merge(&g.records.records);
            let of_both = both.view();
            if of_both.is_member(&self.me.public()) {
                (records, view) = (both, of_both);
            }
        }
        g.records = records;
        g.view = view;
        g.rehash();
        let mine = g
            .view
            .members
            .get(&self.me.public())
            .and_then(|m| m.name.clone());
        if mine.as_deref() != Some(self.name.as_str()) {
            g.records.add_own(
                &self.me,
                Body::Name {
                    name: self.name.clone(),
                },
            );
            g.view = g.records.view();
            g.rehash();
        }
        g.local.secret = secret.filter(|s| s.valid(&g.records.farm, &g.view));
        if !same {
            g.local.pin_allowed.clear();
            g.local.tokens.clear();
            g.local.acked.clear();
        }
        self.fix_secret(&mut g, false);
        self.save_logged(&g);
        drop(g);
        self.changed(&[]);
        Ok(())
    }

    /// The members to keep links to: every member but this machine and those disabled here.
    pub fn peers(&self) -> Vec<PeerSpec> {
        let me = self.key();
        let g = self.lock();
        let names: Vec<String> = g
            .view
            .members
            .values()
            .filter_map(|m| m.name.clone())
            .collect();
        g.view
            .members
            .values()
            .filter(|m| m.key != me && !g.local.disabled.contains(&hex(&m.key)))
            .map(|m| PeerSpec {
                host: display_name(m, &names),
                key: m.key,
                send: !g.local.send_off.contains(&hex(&m.key)),
            })
            .collect()
    }

    /// The name this machine shows for member `key`.
    pub fn name_of(&self, key: &PublicKey) -> Option<String> {
        let g = self.lock();
        let names: Vec<String> = g
            .view
            .members
            .values()
            .filter_map(|m| m.name.clone())
            .collect();
        g.view.members.get(key).map(|m| display_name(m, &names))
    }

    /// The member whose node id is `node`.
    pub fn key_of_node(&self, node: &NodeId) -> Option<PublicKey> {
        self.lock()
            .view
            .members
            .keys()
            .find(|k| crate::net::identity::node_of(k) == *node)
            .copied()
    }

    /// Of the summaries member `from` relays, those of the farm's other members, each node
    /// once (its first).
    pub fn member_relays(&self, from: &NodeId, relayed: Vec<Summary>) -> Vec<Summary> {
        let members: HashSet<NodeId> = (self.lock().view.members.keys())
            .map(crate::net::identity::node_of)
            .collect();
        let mut seen: HashSet<NodeId> = HashSet::new();
        relayed
            .into_iter()
            .filter(|s| s.node != *from && members.contains(&s.node) && seen.insert(s.node))
            .collect()
    }

    /// Where `key` may be reached, best first: where it was reached before, then the addresses
    /// given by hand, then its VPN addresses.
    pub fn addresses_of(&self, key: &PublicKey) -> Vec<SocketAddr> {
        let g = self.lock();
        let k = hex(key);
        let mut out: Vec<SocketAddr> = g.local.addresses.get(&k).cloned().unwrap_or_default();
        let vpn = g.local.vpn.get(&k).map(|r| &r.addrs[..]).unwrap_or(&[]);
        for a in g.local.extra.iter().chain(vpn) {
            if !out.contains(a) {
                out.push(*a);
            }
        }
        out
    }

    /// Where `key` said it may be reached over a VPN.
    pub fn vpn_of(&self, key: &PublicKey) -> Reach {
        self.lock()
            .local
            .vpn
            .get(&hex(key))
            .cloned()
            .unwrap_or_default()
    }

    /// Member `key` says it may be reached over a VPN at `e`, on farm port `port`: its
    /// VPN addresses ([`crate::net::vpn::dialable`]) and its name are kept until it
    /// says otherwise (it saying nothing keeps what it said before). Returns whether that
    /// changed what is kept.
    pub fn told(&self, key: &PublicKey, e: &Endpoints, port: u16) -> bool {
        if port == 0 || e.is_empty() || *key == self.me.public() {
            return false;
        }
        let mut addrs: Vec<SocketAddr> = Vec::new();
        for a in &e.addrs {
            let a = canonical(SocketAddr::new(*a, port));
            if keepable(&a)
                && crate::net::vpn::dialable(a.ip())
                && !addrs.contains(&a)
                && addrs.len() < ADDRESSES_KEPT
            {
                addrs.push(a);
            }
        }
        let reach = Reach {
            addrs,
            name: e
                .name
                .as_deref()
                .map(|n| n.trim_end_matches('.').to_ascii_lowercase())
                .filter(|n| dns_name(n))
                .map(|n| (n, port)),
        };
        let mut g = self.lock();
        if !g.view.is_member(key) {
            return false;
        }
        let k = hex(key);
        if g.local.vpn.get(&k) == Some(&reach) {
            return false;
        }
        g.local.vpn.insert(k, reach);
        self.save_logged(&g);
        true
    }

    /// Where `key` said its direct listeners may be reached.
    pub fn direct_of(&self, key: &PublicKey) -> Vec<SocketAddr> {
        self.lock()
            .local
            .direct
            .get(&hex(key))
            .cloned()
            .unwrap_or_default()
    }

    /// Member `key` says its direct listeners may be reached at `addrs` (none: it has no
    /// direct link now). Link-local addresses are kept from here, without the scope they came
    /// with (the other machine's interface). Returns whether that changed what is kept.
    pub fn told_direct(&self, key: &PublicKey, addrs: &[SocketAddr]) -> bool {
        if *key == self.me.public() {
            return false;
        }
        let mut list: Vec<SocketAddr> = Vec::new();
        for a in addrs {
            let a = match canonical(*a) {
                SocketAddr::V6(v6) => SocketAddr::new(IpAddr::V6(*v6.ip()), v6.port()),
                v4 => v4,
            };
            if !list.contains(&a) && list.len() < ADDRESSES_KEPT * 2 {
                list.push(a);
            }
        }
        let mut g = self.lock();
        if !g.view.is_member(key) {
            return false;
        }
        let k = hex(key);
        let kept = g.local.direct.get(&k).map_or(&[][..], |v| &v[..]);
        if kept == &list[..] {
            return false;
        }
        if list.is_empty() {
            g.local.direct.remove(&k);
        } else {
            g.local.direct.insert(k, list);
        }
        self.save_logged(&g);
        true
    }

    /// Member `key` proved itself at link-local address `addr`, over a direct link: kept,
    /// without its scope, apart from the addresses it told ([`Membership::told_direct`]), the
    /// last [`ADDRESSES_KEPT`] of them. Returns whether it was new.
    pub fn heard_direct(&self, key: &PublicKey, addr: SocketAddr) -> bool {
        let addr = match canonical(addr) {
            SocketAddr::V6(v6) => SocketAddr::new(IpAddr::V6(*v6.ip()), v6.port()),
            v4 => v4,
        };
        let mut g = self.lock();
        if *key == self.me.public() || !g.view.is_member(key) {
            return false;
        }
        let list = g.local.direct_heard.entry(hex(key)).or_default();
        if list.contains(&addr) {
            return false;
        }
        list.push(addr);
        let n = list.len();
        if n > ADDRESSES_KEPT {
            list.drain(..n - ADDRESSES_KEPT);
        }
        self.save_logged(&g);
        true
    }

    /// The link-local addresses `key` proved itself at over a direct link
    /// ([`Membership::heard_direct`]).
    pub fn direct_heard_of(&self, key: &PublicKey) -> Vec<SocketAddr> {
        self.lock()
            .local
            .direct_heard
            .get(&hex(key))
            .cloned()
            .unwrap_or_default()
    }

    /// `key` answered at `addr`: it goes first in its addresses.
    pub fn reached(&self, key: &PublicKey, addr: SocketAddr) {
        let addr = canonical(addr);
        if !keepable(&addr) {
            return;
        }
        let mut g = self.lock();
        let list = g.local.addresses.entry(hex(key)).or_default();
        if list.first() == Some(&addr) {
            return;
        }
        list.retain(|a| *a != addr);
        list.insert(0, addr);
        list.truncate(ADDRESSES_KEPT);
        self.save_logged(&g);
    }

    /// Addresses heard for `key` (an announcement): kept after those already known.
    pub fn heard(&self, key: &PublicKey, addrs: &[SocketAddr]) -> bool {
        let mut g = self.lock();
        let list = g.local.addresses.entry(hex(key)).or_default();
        let mut added = false;
        for a in addrs.iter().map(|a| canonical(*a)).filter(keepable) {
            if !list.contains(&a) {
                list.push(a);
                added = true;
            }
        }
        if added {
            let n = list.len();
            if n > ADDRESSES_KEPT * 2 {
                list.drain(ADDRESSES_KEPT..n - ADDRESSES_KEPT);
            }
            self.save_logged(&g);
        }
        added
    }

    /// `mmrc farm add <host:port>`: an address any member may answer at.
    pub fn add_address(&self, addr: SocketAddr) {
        let mut g = self.lock();
        if !g.local.extra.contains(&addr) {
            g.local.extra.push(addr);
            self.save_logged(&g);
            drop(g);
            self.changed(&[]);
        }
    }

    /// Keep the secret of token `id` (made here).
    pub fn keep_token(&self, id: &[u8; 16], secret: &[u8; 32]) {
        self.set_local(|l| {
            l.tokens.insert(hex(id), hex(secret));
        });
    }

    /// Forget the secret of token `id`.
    pub fn forget_token(&self, id: &[u8; 16]) {
        self.set_local(|l| {
            l.tokens.remove(&hex(id));
        });
    }

    /// The secret of token `id`, if this machine made it.
    pub fn token_secret(&self, id: &[u8; 16]) -> Option<[u8; 32]> {
        let g = self.lock();
        unhex(g.local.tokens.get(&hex(id))?)?.try_into().ok()
    }

    /// Edit this machine's preferences, then save, and tell the listeners of a change to which
    /// members are linked to, or where.
    pub fn set_local(&self, f: impl FnOnce(&mut Local)) {
        let mut g = self.lock();
        let before = g.local.clone();
        f(&mut g.local);
        if g.local == before {
            return;
        }
        self.save_logged(&g);
        let of_links = |l: &Local| {
            let l = (&l.disabled, &l.send_off, &l.extra, &l.addresses);
            (l.0.clone(), l.1.clone(), l.2.clone(), l.3.clone())
        };
        let links = of_links(&before) != of_links(&g.local);
        drop(g);
        if links {
            self.changed(&[]);
        }
    }

    /// The decision on a proven client: peer sessions and the PIN exchange for members, the
    /// upgrade exchange for admins; joins and questions for anyone (each checks for itself).
    pub fn admit(&self, key: &PublicKey, intent: Intent) -> Admit {
        let g = self.lock();
        let member = g.view.is_member(key) && *key != self.me.public();
        match intent {
            Intent::Peer | Intent::Pin if member => Admit::Yes,
            Intent::Upgrade if member && g.view.is_admin(key) => Admit::Yes,
            Intent::Upgrade if member => {
                Admit::No("only an admin of the farm can upgrade it".into())
            }
            Intent::Join | Intent::Token | Intent::PrivateJoin | Intent::Ask => Admit::Yes,
            _ if g.view.removed.contains_key(key) => Admit::No(
                "your machine was removed from this farm (mmrc farm leave starts one of its \
                 own)"
                    .into(),
            ),
            _ => Admit::No("this machine is not in your farm".into()),
        }
    }

    /// Members in the order `farm status` lists them.
    pub fn members(&self) -> Vec<Member> {
        self.lock().view.members.values().cloned().collect()
    }

    /// The key whose hex is `s`.
    pub fn parse_key(s: &str) -> Option<PublicKey> {
        unhex(s).and_then(|b| b.try_into().ok())
    }
}

/// Forget what is kept about machines no longer members: one let in again proves the PIN
/// again, its join is shown again, and its switches and addresses start over.
fn forget_gone(g: &mut Inner) {
    let Inner { view, local: l, .. } = g;
    let member = |k: &str| Membership::parse_key(k).is_some_and(|k| view.is_member(&k));
    for keys in [
        &mut l.pin_allowed,
        &mut l.acked,
        &mut l.disabled,
        &mut l.send_off,
    ] {
        keys.retain(|k| member(k));
    }
    for seen in l.seen_on.values_mut() {
        seen.retain(|k| member(k));
    }
    l.addresses.retain(|k, _| member(k));
    l.vpn.retain(|k, _| member(k));
    l.direct.retain(|k, _| member(k));
    l.direct_heard.retain(|k, _| member(k));
    l.unseen.retain(|k, _| member(k));
}

/// `m`'s name: unique among `names` (case-insensitive) as it is, else with its fingerprint.
fn display_name(m: &Member, names: &[String]) -> String {
    match &m.name {
        Some(n)
            if names
                .iter()
                .filter(|x| crate::placement::same_name(x, n))
                .count()
                == 1 =>
        {
            n.clone()
        }
        _ => m.label(),
    }
}

/// A shared membership.
pub type Shared = Arc<Membership>;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::farm::members::How;

    /// A farm file that can't be read just now, or is a newer mmrc's, stays where it is and no
    /// other farm is founded over it; a damaged one is kept under a name of its own.
    #[cfg(unix)]
    #[test]
    fn a_farm_file_is_replaced_only_when_it_holds_no_farm() {
        use std::os::unix::fs::PermissionsExt;
        let td = tempfile::tempdir().unwrap();
        let farm = Membership::open(td.path(), Some("a")).unwrap().farm_id();
        for file in [FARM_FILE, LOCAL_FILE] {
            let p = td.path().join(file);
            let mode = |m| std::fs::set_permissions(&p, std::fs::Permissions::from_mode(m));
            mode(0o000).unwrap();
            // Root reads anything.
            if std::fs::read(&p).is_err() {
                let e = Membership::open(td.path(), Some("a")).unwrap_err();
                assert!(e.to_string().contains(file), "{e}");
                assert!(
                    Membership::open_or_alone(td.path(), None)
                        .unsaved()
                        .is_some()
                );
            }
            mode(0o600).unwrap();
        }
        let m = Membership::open(td.path(), Some("a")).unwrap();
        assert_eq!(m.farm_id(), farm);
        drop(m);
        let p = td.path().join(FARM_FILE);
        let good = std::fs::read(&p).unwrap();
        let newer = "{\"format\": 9, \"farms\": []}";
        std::fs::write(&p, newer).unwrap();
        let e = Membership::open(td.path(), Some("a")).unwrap_err();
        assert!(e.to_string().contains("format 9"), "{e}");
        assert_eq!(std::fs::read_to_string(&p).unwrap(), newer);
        for (n, aside) in ["farm.json.unreadable", "farm.json.unreadable.2"]
            .iter()
            .enumerate()
        {
            let cut = &good[..good.len() / 2 - n];
            std::fs::write(&p, cut).unwrap();
            Membership::open(td.path(), Some("a")).unwrap();
            assert_eq!(std::fs::read(td.path().join(aside)).unwrap(), cut);
        }
    }

    /// What a newer mmrc keeps about the other members is not saved over without the parts
    /// this one does not know, whether or not the rest of it parses here.
    #[test]
    fn a_newer_local_file_stays_as_it_is() {
        let td = tempfile::tempdir().unwrap();
        drop(Membership::open(td.path(), Some("a")).unwrap());
        let p = td.path().join(LOCAL_FILE);
        for newer in [
            "{\"format\": 2, \"disabled\": [], \"later\": {\"a\": 1}}",
            "{\"format\": 2, \"disabled\": {\"a\": \"why\"}}",
        ] {
            std::fs::write(&p, newer).unwrap();
            let e = Membership::open(td.path(), Some("a")).unwrap_err();
            assert!(e.to_string().contains(LOCAL_FILE), "{e}");
            assert!(e.to_string().contains("format 2"), "{e}");
            let alone = Membership::open_or_alone(td.path(), None);
            assert!(alone.unsaved().is_some());
            alone.set_local(|l| {
                l.disabled.insert("b".into());
            });
            assert_eq!(std::fs::read_to_string(&p).unwrap(), newer);
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_fresh_machine_founds_its_own_farm_and_keeps_it() {
        let td = tempfile::tempdir().unwrap();
        let m = Membership::open(td.path(), Some("alpha")).unwrap();
        assert!(!m.has_others());
        assert_eq!(m.my_role(), Role::Admin);
        let farm = m.farm_id();
        drop(m);
        let again = Membership::open(td.path(), Some("alpha")).unwrap();
        assert_eq!(again.farm_id(), farm);
        assert_eq!(
            again.records().records.len(),
            2,
            "founder and name, nothing more"
        );
        let mode = std::fs::metadata(td.path().join(FARM_FILE)).unwrap();
        use crate::sys::fs::PermissionsExt;
        assert_eq!(mode.permissions().mode() & 0o777, 0o600);
    }

    #[test]
    fn members_become_peers_with_their_names_and_switches() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let ma = Membership::open(a.path(), Some("alpha")).unwrap();
        let mb = Membership::open(b.path(), Some("beta")).unwrap();
        ma.add(Body::Member {
            key: mb.key(),
            role: Role::Worker,
            how: How::Code,
        })
        .unwrap();
        mb.adopt(ma.records(), ma.secret()).unwrap();
        assert!(ma.merge(&mb.records().records));
        let peers = ma.peers();
        assert_eq!(peers.len(), 1);
        assert_eq!(peers[0].host, "beta");
        assert!(peers[0].send);
        ma.set_local(|l| {
            l.send_off.insert(hex(&mb.key()));
        });
        assert!(!ma.peers()[0].send);
        assert_eq!(mb.farm_id(), ma.farm_id());
        assert_eq!(mb.my_role(), Role::Worker);
        assert!(matches!(ma.admit(&mb.key(), Intent::Peer), Admit::Yes));
        assert!(matches!(ma.admit(&mb.key(), Intent::Upgrade), Admit::No(_)));
        let stranger = Identity::generate();
        assert!(matches!(
            ma.admit(&stranger.public(), Intent::Peer),
            Admit::No(_)
        ));
        assert!(
            mb.add(Body::Network {
                id: "x".into(),
                private: true
            })
            .is_err()
        );
    }

    #[test]
    fn a_removed_machine_starts_a_farm_of_its_own() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let ma = Membership::open(a.path(), Some("alpha")).unwrap();
        let mb = Membership::open(b.path(), Some("beta")).unwrap();
        ma.add(Body::Member {
            key: mb.key(),
            role: Role::Worker,
            how: How::Code,
        })
        .unwrap();
        mb.adopt(ma.records(), ma.secret()).unwrap();
        ma.add(Body::Remove { key: mb.key() }).unwrap();
        mb.merge(&ma.records().records);
        assert_ne!(mb.farm_id(), ma.farm_id());
        assert!(!mb.has_others());
    }

    /// Two machines of one farm: `alpha` (its founder) and `beta` (a worker), each holding
    /// the farm's records and tag secret.
    fn pair(a: &Path, b: &Path) -> (Membership, Membership) {
        let ma = Membership::open(a, Some("alpha")).unwrap();
        let mb = Membership::open(b, Some("beta")).unwrap();
        ma.add(Body::Member {
            key: mb.key(),
            role: Role::Worker,
            how: How::Code,
        })
        .unwrap();
        mb.adopt(ma.records(), ma.secret()).unwrap();
        ma.merge(&mb.records().records);
        (ma, mb)
    }

    /// A machine removed while it was off is told so when it calls, and what to do.
    #[test]
    fn a_removed_machine_that_calls_is_told() {
        let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (ma, mb) = pair(a.path(), b.path());
        ma.add(Body::Remove { key: mb.key() }).unwrap();
        for intent in [Intent::Peer, Intent::Upgrade] {
            match ma.admit(&mb.key(), intent) {
                Admit::No(why) => assert!(why.contains("mmrc farm leave"), "{why}"),
                _ => panic!("a removed machine is let in"),
            }
        }
        match ma.admit(&[9; 32], Intent::Peer) {
            Admit::No(why) => assert!(!why.contains("removed"), "{why}"),
            _ => panic!("a stranger is let in"),
        }
    }

    /// Two machines that hold different records name only the groups that differ, and trade just
    /// what each lacks.
    #[test]
    fn members_trade_only_the_records_that_differ() {
        let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (ma, mb) = pair(a.path(), b.path());
        for i in 0..40 {
            let name = format!("alpha{i}");
            ma.add(Body::Name { name }).unwrap();
        }
        mb.merge(&ma.records().records);
        assert_eq!(ma.sums(), mb.sums());
        assert!(mb.unlike(&ma.sums()).is_empty());
        let one = ma.add(Body::Name { name: "a".into() }).unwrap();
        let two = mb.add(Body::Name { name: "b".into() }).unwrap();
        let unlike = mb.unlike(&ma.sums());
        assert!((1..=2).contains(&unlike.len()), "{}", unlike.len());
        let (give, want) = ma.trade(&unlike);
        assert_eq!(give, std::slice::from_ref(&one));
        assert_eq!(mb.wanted(&want), std::slice::from_ref(&two));
        mb.merge(&give);
        ma.merge(&mb.wanted(&want));
        assert_eq!(ma.sums(), mb.sums());
        // Sums that make no sense: everything differs.
        assert_eq!(ma.unlike(&[]).len(), 256);
    }

    /// A change only this machine cares about leaves the farm's records file alone and is no
    /// reason to look at the peers again; nothing is kept of a machine that is gone.
    #[test]
    fn local_changes_stay_local_and_go_with_the_machine() {
        let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (ma, mb) = pair(a.path(), b.path());
        let k = hex(&mb.key());
        let told = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let n = told.clone();
        ma.on_change(Box::new(move |_| {
            n.fetch_add(1, Ordering::Relaxed);
        }));
        let farm = a.path().join(FARM_FILE);
        std::fs::remove_file(&farm).unwrap();
        ma.heard(&mb.key(), &["10.0.0.9:47811".parse().unwrap()]);
        ma.reached_on(&mb.key(), "n1");
        ma.told_direct(&mb.key(), &["10.0.0.9:47811".parse().unwrap()]);
        ma.set_local(|l| {
            l.unseen.insert(k.clone(), 60);
        });
        assert!(!farm.exists(), "the records did not change");
        assert_eq!(told.load(Ordering::Relaxed), 0);
        ma.set_local(|l| {
            l.disabled.insert(k.clone());
            l.send_off.insert(k.clone());
        });
        assert_eq!(told.load(Ordering::Relaxed), 1);
        let kept = || std::fs::read_to_string(a.path().join(LOCAL_FILE)).unwrap();
        assert!(kept().contains(&k));
        ma.add(Body::Remove { key: mb.key() }).unwrap();
        assert!(farm.exists());
        assert!(!kept().contains(&k), "{}", kept());
    }

    /// A change that could not be written is known to whoever asked for it.
    #[test]
    fn a_failed_save_is_told() {
        let td = tempfile::tempdir().unwrap();
        let dir = td.path().join("state");
        std::fs::create_dir(&dir).unwrap();
        let m = Membership::open(&dir, Some("a")).unwrap();
        assert_eq!(m.save_error(), None);
        std::fs::remove_dir_all(&dir).unwrap();
        m.add(Body::Name { name: "b".into() }).unwrap();
        assert!(m.save_error().is_some());
        std::fs::create_dir(&dir).unwrap();
        m.add(Body::Name { name: "c".into() }).unwrap();
        assert_eq!(m.save_error(), None);
    }

    #[test]
    fn a_machine_removed_and_let_in_again_proves_the_pin_again() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let (ma, mb) = pair(a.path(), b.path());
        let k = hex(&mb.key());
        ma.set_local(|l| {
            l.pin_allowed.insert(k.clone());
            l.acked.insert(k.clone());
        });
        ma.add(Body::Remove { key: mb.key() }).unwrap();
        ma.add(Body::Member {
            key: mb.key(),
            role: Role::Worker,
            how: How::PrivateNetwork("n1".into()),
        })
        .unwrap();
        assert!(ma.view().is_member(&mb.key()));
        let local = ma.local();
        assert!(
            !local.pin_allowed.contains(&k),
            "its PIN proof went with it"
        );
        assert!(!local.acked.contains(&k), "its new join is shown again");
        // Also when the removal arrives from another admin.
        let c = tempfile::tempdir().unwrap();
        let d = tempfile::tempdir().unwrap();
        let (mc, md) = pair(c.path(), d.path());
        let kd = hex(&md.key());
        let e = tempfile::tempdir().unwrap();
        let me = Membership::open(e.path(), Some("echo")).unwrap();
        mc.add(Body::Member {
            key: me.key(),
            role: Role::Admin,
            how: How::Code,
        })
        .unwrap();
        me.adopt(mc.records(), mc.secret()).unwrap();
        me.set_local(|l| {
            l.pin_allowed.insert(kd.clone());
        });
        mc.add(Body::Remove { key: md.key() }).unwrap();
        me.merge(&mc.records().records);
        assert!(!me.local().pin_allowed.contains(&kd));
    }

    /// A machine that left holds the tag secret still: one admin makes a new one, once.
    #[test]
    fn the_tag_secret_changes_when_a_machine_leaves() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let (ma, mb) = pair(a.path(), b.path());
        let c = tempfile::tempdir().unwrap();
        let mc = Membership::open(c.path(), Some("gamma")).unwrap();
        for key in [mb.key(), mc.key()] {
            ma.add(Body::Member {
                key,
                role: Role::Admin,
                how: How::Code,
            })
            .unwrap();
        }
        mb.merge(&ma.records().records);
        mc.adopt(ma.records(), ma.secret()).unwrap();
        let before = ma.secret().unwrap();
        mc.add(Body::Left).unwrap();
        for m in [&ma, &mb] {
            m.merge(&mc.records().records);
            assert!(!m.view().is_member(&mc.key()));
        }
        let changed = |m: &Membership| m.secret().unwrap() != before;
        assert!(changed(&ma) != changed(&mb), "one of the two admins");
        let (first, other) = if changed(&ma) { (&ma, &mb) } else { (&mb, &ma) };
        let next = first.secret().unwrap();
        assert!(other.offer_secret(&next));
        // Records heard again change it no more.
        assert!(!first.merge(&mc.records().records));
        other.add(Body::Name { name: "new".into() }).unwrap();
        first.merge(&other.records().records);
        assert_eq!(first.secret(), Some(next));
    }

    #[test]
    fn a_removed_admins_tag_secret_gives_way_to_the_next() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let (ma, mb) = pair(a.path(), b.path());
        let rogue = Identity::generate();
        ma.add(Body::Member {
            key: rogue.public(),
            role: Role::Admin,
            how: How::Code,
        })
        .unwrap();
        mb.merge(&ma.records().records);
        // A secret far ahead of the one held is refused.
        let far = FarmSecret::make(&rogue, ma.farm_id(), u64::MAX);
        assert!(!mb.offer_secret(&far));
        assert!(!ma.offer_secret(&far));
        // Held anyway (taken when it joined through that admin): the admin's removal moves on.
        ma.set_local(|l| l.secret = Some(far.clone()));
        mb.set_local(|l| l.secret = Some(far.clone()));
        ma.add(Body::Remove {
            key: rogue.public(),
        })
        .unwrap();
        let next = ma.secret().unwrap();
        assert_ne!(next.key, far.key);
        mb.merge(&ma.records().records);
        assert!(mb.offer_secret(&next), "the held secret is no longer valid");
        assert_eq!(mb.secret(), Some(next));
    }

    /// A batch of records is checked before the farm is locked: while thousands of a
    /// stranger's signatures are checked, the farm answers at once.
    #[test]
    fn signatures_are_checked_outside_the_lock() {
        let a = tempfile::tempdir().unwrap();
        let m = std::sync::Arc::new(Membership::open(a.path(), Some("alpha")).unwrap());
        let stranger = Identity::generate();
        let farm = m.farm_id();
        let heads = m.records().heads();
        let batch: Vec<Record> = (0..20_000)
            .map(|i| {
                Record::sign(
                    &stranger,
                    farm,
                    heads.clone(),
                    Body::Name {
                        name: format!("s{i}"),
                    },
                )
            })
            .collect();
        let started = std::time::Instant::now();
        let merging = {
            let m = m.clone();
            std::thread::spawn(move || m.merge_counted(&batch).1)
        };
        let mut slowest = std::time::Duration::ZERO;
        while !merging.is_finished() {
            let t = std::time::Instant::now();
            let _ = m.view();
            slowest = slowest.max(t.elapsed());
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        let took = started.elapsed();
        let merged = merging.join().unwrap();
        assert_eq!((merged.added, merged.refused), (0, 20_000));
        assert!(
            slowest * 4 < took,
            "the farm was held {slowest:?} of a merge of {took:?}"
        );
    }

    /// A daemon that handed over leaves the farm's files to the next one: what it hears later
    /// does not undo what that one signed.
    #[test]
    fn a_daemon_that_handed_over_writes_no_farm_file() {
        let dir = tempfile::tempdir().unwrap();
        let old = Membership::open(dir.path(), Some("alpha")).unwrap();
        let member = |key| Body::Member {
            key,
            role: Role::Worker,
            how: How::Code,
        };
        let (a, b) = (Identity::generate(), Identity::generate());
        old.add(member(a.public())).unwrap();
        old.hand_over();
        let next = Membership::open(dir.path(), Some("alpha")).unwrap();
        next.add(Body::Remove { key: a.public() }).unwrap();
        next.keep_token(&[3; 16], &[4; 32]);
        old.add(member(b.public())).unwrap();
        let kept = Membership::open(dir.path(), Some("alpha")).unwrap();
        assert_eq!(kept.records(), next.records());
        assert_eq!(kept.local().tokens.len(), 1);
    }

    /// A machine that joins the farm it is in already keeps what it signed and nobody else has
    /// yet.
    #[test]
    fn joining_ones_own_farm_again_loses_no_record() {
        let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let ma = Membership::open(a.path(), Some("alpha")).unwrap();
        let mb = Membership::open(b.path(), Some("beta")).unwrap();
        let gone = Identity::generate().public();
        for (key, role) in [(mb.key(), Role::Admin), (gone, Role::Worker)] {
            let how = How::Code;
            ma.add(Body::Member { key, role, how }).unwrap();
        }
        mb.adopt(ma.records(), ma.secret()).unwrap();
        mb.add(Body::Remove { key: gone }).unwrap();
        mb.keep_token(&[3; 16], &[4; 32]);
        assert!(ma.is_member(&gone));
        mb.adopt(ma.records(), ma.secret()).unwrap();
        assert!(!mb.is_member(&gone), "its removal stays");
        assert_eq!(mb.local().tokens.len(), 1, "its tokens' secrets stay");
        ma.merge(&mb.records().records);
        assert_eq!(ma.view(), mb.view());
    }

    /// A farm is adopted only whole: one farm's records, each signed by its author, with the
    /// founder its id names.
    #[test]
    fn only_whole_farms_are_adopted() {
        let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let ma = Membership::open(a.path(), Some("alpha")).unwrap();
        let mb = Membership::open(b.path(), Some("beta")).unwrap();
        ma.add(Body::Member {
            key: mb.key(),
            role: Role::Worker,
            how: How::Code,
        })
        .unwrap();
        let theirs = ma.records();
        let before = mb.farm_id();
        let mut forged = theirs.clone();
        forged.records[1].unsigned.at += 1;
        let mut foreign = theirs.clone();
        foreign.records.push(mb.records().records[0].clone());
        let mut founderless = theirs.clone();
        founderless
            .records
            .retain(|r| r.unsigned.body != Body::Founder);
        let mut renamed = theirs.clone();
        renamed.farm = mb.farm_id();
        for (bad, why) in [
            (forged, "not signed"),
            (foreign, "more than one farm"),
            (founderless, "no founder"),
            (renamed, "more than one farm"),
        ] {
            let e = mb.adopt(bad, None).unwrap_err();
            assert!(e.contains(why), "{why}: {e}");
            assert_eq!(mb.farm_id(), before);
        }
        mb.adopt(theirs, ma.secret()).unwrap();
        assert_eq!(mb.farm_id(), ma.farm_id());
    }

    /// Every `Load` carries the digest: it is kept with the records, not hashed from all of
    /// them each time, and follows every change.
    #[test]
    fn the_digest_is_kept_with_the_records() {
        let a = tempfile::tempdir().unwrap();
        let m = Membership::open(a.path(), Some("alpha")).unwrap();
        let mut many = m.records();
        for i in 0..1500 {
            many.add_own(
                m.identity(),
                Body::Network {
                    id: format!("n{i}"),
                    private: false,
                },
            );
        }
        assert!(m.merge(&many.records));
        let want = sync_digest(&m.records().digest(), m.secret().as_ref());
        let t = std::time::Instant::now();
        for _ in 0..1000 {
            assert_eq!(m.digest(), want);
        }
        assert!(
            t.elapsed() < std::time::Duration::from_millis(500),
            "{:?} for 1000 digests",
            t.elapsed()
        );
        let b = tempfile::tempdir().unwrap();
        let mb = Membership::open(b.path(), Some("beta")).unwrap();
        m.add(Body::Member {
            key: mb.key(),
            role: Role::Worker,
            how: How::Code,
        })
        .unwrap();
        mb.adopt(m.records(), m.secret()).unwrap();
        m.merge(&mb.records().records);
        mb.merge(&m.records().records);
        assert_eq!(m.digest(), mb.digest());
        assert_eq!(
            m.digest(),
            sync_digest(&m.records().digest(), m.secret().as_ref())
        );
    }

    #[test]
    fn addresses_put_the_last_good_first_and_skip_link_local() {
        let a = tempfile::tempdir().unwrap();
        let m = Membership::open(a.path(), Some("alpha")).unwrap();
        let k = Identity::generate().public();
        let x: SocketAddr = "10.0.0.2:47811".parse().unwrap();
        let y: SocketAddr = "10.0.0.3:47811".parse().unwrap();
        let ll: SocketAddr = "[fe80::1]:47811".parse().unwrap();
        m.heard(&k, &[x, y, ll]);
        assert_eq!(m.addresses_of(&k), vec![x, y]);
        m.reached(&k, y);
        assert_eq!(m.addresses_of(&k), vec![y, x]);
    }

    #[test]
    fn link_local_from_other_sources_is_still_dropped() {
        let a = tempfile::tempdir().unwrap();
        let m = Membership::open(a.path(), Some("alpha")).unwrap();
        let k = Identity::generate().public();
        let at = |s: &str| -> SocketAddr { s.parse().unwrap() };
        let ll = at("[fe80::2%7]:50001");
        m.heard(&k, &[ll]);
        m.reached(&k, ll);
        let e = Endpoints {
            addrs: vec!["fe80::2".parse().unwrap()],
            name: None,
        };
        m.add(Body::Member {
            key: k,
            role: Role::Worker,
            how: How::Code,
        })
        .unwrap();
        m.told(&k, &e, 47811);
        assert!(m.addresses_of(&k).is_empty());
        assert!(m.direct_of(&k).is_empty());
        // From its direct list: kept, the scope dropped (it is the other machine's).
        let v4 = at("169.254.7.8:50001");
        assert!(m.told_direct(&k, &[ll, v4]));
        assert!(!m.told_direct(&k, &[ll, v4]), "unchanged");
        assert_eq!(m.direct_of(&k), vec![at("[fe80::2]:50001"), v4]);
        assert!(m.addresses_of(&k).is_empty());
        // Saying none (the cable gone) forgets them.
        assert!(m.told_direct(&k, &[]));
        assert!(m.direct_of(&k).is_empty());
        // Not a member: nothing kept.
        let stranger = Identity::generate().public();
        assert!(!m.told_direct(&stranger, &[ll]));
        assert!(m.direct_of(&stranger).is_empty());
    }

    /// Where a member proved itself over a direct link (its farm port) is kept apart from the
    /// direct listeners it tells, and stays when it tells none.
    #[test]
    fn a_member_heard_over_a_direct_link_stays_when_it_tells_no_listener() {
        let a = tempfile::tempdir().unwrap();
        let m = Membership::open(a.path(), Some("alpha")).unwrap();
        let k = Identity::generate().public();
        m.add(Body::Member {
            key: k,
            role: Role::Worker,
            how: How::Code,
        })
        .unwrap();
        let at = |s: &str| -> SocketAddr { s.parse().unwrap() };
        assert!(m.heard_direct(&k, at("169.254.7.8:47811")));
        assert!(m.heard_direct(&k, at("[fe80::2%7]:47811")));
        assert!(m.told_direct(&k, &[at("[fe80::2]:50001")]));
        assert!(!m.told_direct(&k, &[at("[fe80::2]:50001")]));
        m.told_direct(&k, &[]);
        assert!(!m.heard_direct(&k, at("169.254.7.8:47811")), "still kept");
        assert_eq!(
            m.direct_heard_of(&k),
            vec![at("169.254.7.8:47811"), at("[fe80::2]:47811")]
        );
        assert!(m.direct_of(&k).is_empty());
        for i in 0..10u16 {
            m.heard_direct(&k, SocketAddr::from(([169, 254, 0, 1], 1000 + i)));
        }
        let kept = m.direct_heard_of(&k);
        assert_eq!(kept.len(), ADDRESSES_KEPT);
        assert_eq!(kept.last(), Some(&at("169.254.0.1:1009")));
    }

    #[test]
    fn relays_are_kept_for_other_members_once_each() {
        use crate::net::identity::node_of;
        let a = tempfile::tempdir().unwrap();
        let m = Membership::open(a.path(), Some("alpha")).unwrap();
        let (b, c) = (Identity::generate().public(), Identity::generate().public());
        for key in [b, c] {
            m.add(Body::Member {
                key,
                role: Role::Worker,
                how: How::Code,
            })
            .unwrap();
        }
        let s = |node: NodeId, host: &str| Summary {
            node,
            host: host.into(),
            ..Summary::default()
        };
        let relayed = vec![
            s(node_of(&b), "b itself"),
            s([9; 16], "stranger"),
            s(node_of(&c), "c"),
            s(node_of(&c), "c again"),
            s(m.node(), "alpha"),
        ];
        let kept: Vec<String> = (m.member_relays(&node_of(&b), relayed).into_iter())
            .map(|s| s.host)
            .collect();
        assert_eq!(kept, ["c", "alpha"]);
    }

    #[test]
    fn members_tell_where_they_are_on_the_vpn() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let ma = Membership::open(a.path(), Some("alpha")).unwrap();
        let mb = Membership::open(b.path(), Some("beta")).unwrap();
        let ip = |s: &str| -> IpAddr { s.parse().unwrap() };
        let at = |s: &str| -> SocketAddr { s.parse().unwrap() };
        let e = Endpoints {
            addrs: vec![ip("100.64.0.7"), ip("fd7a:115c:a1e0::7")],
            name: Some("Beta.Example.ts.net.".into()),
        };
        // Not a member yet: nothing kept.
        assert!(!ma.told(&mb.key(), &e, 47811));
        ma.add(Body::Member {
            key: mb.key(),
            role: Role::Worker,
            how: How::Code,
        })
        .unwrap();
        assert!(!ma.told(&mb.key(), &e, 0), "no farm port");
        assert!(ma.told(&mb.key(), &e, 47811));
        assert!(!ma.told(&mb.key(), &e, 47811), "unchanged");
        let r = ma.vpn_of(&mb.key());
        assert_eq!(
            r.addrs,
            vec![at("100.64.0.7:47811"), at("[fd7a:115c:a1e0::7]:47811")]
        );
        assert_eq!(r.name, Some(("beta.example.ts.net".into(), 47811)));
        // Dialed after the addresses it was reached at.
        let lan = at("192.168.1.7:47811");
        ma.heard(&mb.key(), &[lan]);
        assert_eq!(
            ma.addresses_of(&mb.key()),
            vec![lan, at("100.64.0.7:47811"), at("[fd7a:115c:a1e0::7]:47811")]
        );
        // Any VPN's addresses are kept; those no one machine is dialed at are dropped.
        let off = Endpoints {
            addrs: vec![
                ip("fe80::1"),
                ip("100.64.0.7"),
                ip("224.0.0.1"),
                ip("0.0.0.0"),
                ip("10.147.17.9"),
                ip("169.254.1.1"),
            ],
            name: None,
        };
        assert!(ma.told(&mb.key(), &off, 47811));
        assert_eq!(
            ma.vpn_of(&mb.key()).addrs,
            vec![at("100.64.0.7:47811"), at("10.147.17.9:47811")]
        );
        // Saying nothing keeps what it said; a name that is not a DNS name is dropped.
        assert!(!ma.told(&mb.key(), &Endpoints::default(), 47811));
        let odd = Endpoints {
            addrs: vec![ip("100.64.0.8")],
            name: Some("bad name; rm".into()),
        };
        assert!(ma.told(&mb.key(), &odd, 47811));
        assert_eq!(ma.vpn_of(&mb.key()).name, None);
        // Kept across a restart.
        drop(ma);
        let again = Membership::open(a.path(), Some("alpha")).unwrap();
        assert_eq!(again.vpn_of(&mb.key()).addrs, vec![at("100.64.0.8:47811")]);
        // This machine is not told about itself.
        assert!(!again.told(&again.key(), &e, 47811));
    }
}
