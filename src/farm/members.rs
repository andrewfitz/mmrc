//! Who is in the farm: a set of signed records, gossiped between members and merged by union.
//!
//! Every record names its farm (the BLAKE3 of the founder's key), its author, the records its
//! author knew when signing it (`parents`: the heads of its set then), and what it says. The
//! state of the farm is the replay of all records in one deterministic order (parents first,
//! ties by record hash), so every member that holds the same records computes the same farm,
//! whatever order they arrived in. A record applies only if its author is in the farm at that
//! point of the replay, and is an admin for the records only admins may sign. Any admin may
//! remove any other machine, the founder included (a lost founder must be removable); the
//! founder is the first admin and names the farm, nothing more. No machine removes itself.
//!
//! Removing a machine also voids every record of it signed beside the removal (neither an
//! ancestor of the removal nor after it), all but its names: a removed machine can't sign
//! itself back in from an old fork. Records it signed before (that the remover had seen)
//! stay; `admitted_by` lists the machines it brought in, so the remover can remove them too.
//! Records it signs after the removal count only once it is a member again (put back, or
//! joined anew).
//!
//! When admins remove each other side by side, the removals of the one that has been an admin
//! longest count and the others' are void ([`Records::view`]). A record's hash never decides
//! this: its signer can try contents until the hash suits it.
//!
//! Timestamps in records are for display only; no rule depends on two clocks agreeing.

use crate::net::identity::{Identity, PublicKey, fingerprint, is_code, long_code, node_of, verify};
use serde::{Deserialize, Serialize};
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap, HashMap, HashSet};

/// A record's hash.
pub type Hash = [u8; 32];
/// A farm's id: the BLAKE3 of its founder's key.
pub type FarmId = [u8; 32];

/// The farm id of a founder.
pub fn farm_id_of(founder: &PublicKey) -> FarmId {
    *blake3::hash(founder).as_bytes()
}

/// What a member may do.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Role {
    /// Serves and sends work, and manages the farm: adds and removes members, marks networks,
    /// issues invites and tokens, upgrades and acts on other machines.
    Admin,
    /// Serves and sends work.
    Worker,
}

/// How a member joined.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub enum How {
    /// By a join code.
    Code,
    /// At setup, on a network the farm marked private.
    PrivateNetwork(String),
    /// With a token (its id).
    Token([u8; 16]),
    /// Put back by an admin (`mmrc farm restore`).
    Restored,
}

/// What a record says.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub enum Body {
    /// The farm begins: its author is its first admin, with no power the other admins lack.
    /// Exactly one per farm (the one whose author's key hashes to the farm id).
    Founder,
    /// `key` is a member with `role`.
    Member {
        key: PublicKey,
        role: Role,
        how: How,
    },
    /// `key` is no longer a member.
    Remove { key: PublicKey },
    /// The author left the farm (it joined another).
    Left,
    /// The author's display name.
    Name { name: String },
    /// Network `id` is (or is not) private.
    Network { id: String, private: bool },
    /// A join token: its id, the BLAKE3 of its secret, whether its members are ephemeral, and
    /// when it expires (seconds since the epoch, by the author's clock; display and a soft
    /// limit only).
    Token {
        id: [u8; 16],
        hash: [u8; 32],
        ephemeral: bool,
        expires: Option<u64>,
    },
    /// Token `id` no longer admits anyone.
    TokenRevoke { id: [u8; 16] },
}

impl Body {
    /// Whether only an admin may sign it.
    fn admin_only(&self) -> bool {
        matches!(
            self,
            Body::Member { .. }
                | Body::Remove { .. }
                | Body::Network { .. }
                | Body::Token { .. }
                | Body::TokenRevoke { .. }
        )
    }
}

/// The signed part of a record.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Unsigned {
    pub farm: FarmId,
    pub author: PublicKey,
    pub parents: Vec<Hash>,
    /// Seconds since the epoch on the author's clock (display only).
    pub at: u64,
    pub body: Body,
}

/// A record.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Record {
    pub unsigned: Unsigned,
    pub sig: Vec<u8>,
}

impl Record {
    /// `body` signed by `me` for `farm`, after `parents`.
    pub fn sign(me: &Identity, farm: FarmId, parents: Vec<Hash>, body: Body) -> Record {
        let unsigned = Unsigned {
            farm,
            author: me.public(),
            parents,
            at: now_secs(),
            body,
        };
        let h = hash_unsigned(&unsigned);
        Record {
            unsigned,
            sig: me.sign(&h).to_vec(),
        }
    }

    /// Its hash (of the signed part).
    pub fn hash(&self) -> Hash {
        hash_unsigned(&self.unsigned)
    }

    /// Whether its signature is its author's.
    pub fn verified(&self) -> bool {
        let Ok(sig) = <[u8; 64]>::try_from(self.sig.as_slice()) else {
            return false;
        };
        verify(&self.unsigned.author, &self.hash(), &sig)
    }
}

fn hash_unsigned(u: &Unsigned) -> Hash {
    let bytes = postcard::to_stdvec(u).expect("a record serializes");
    *blake3::hash(&bytes).as_bytes()
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// One member as the replay leaves it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Member {
    pub key: PublicKey,
    pub role: Role,
    pub how: Option<How>,
    /// Who admitted it (`None`: the founder).
    pub admitted_by: Option<PublicKey>,
    /// When (the admitting record's time, display only).
    pub since: u64,
    /// Its own latest name, if it set one.
    pub name: Option<String>,
    /// It joined with an ephemeral token.
    pub ephemeral: bool,
}

impl Member {
    /// `name (fp)`, or `fp` alone.
    pub fn label(&self) -> String {
        match &self.name {
            Some(n) => format!("{n} ({})", fingerprint(&self.key)),
            None => fingerprint(&self.key),
        }
    }
}

/// A token as the replay leaves it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Token {
    pub id: [u8; 16],
    pub hash: [u8; 32],
    pub ephemeral: bool,
    pub expires: Option<u64>,
    pub by: PublicKey,
}

/// A machine removed from the farm.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Removed {
    /// Who removed it.
    pub by: PublicKey,
    /// The member it was then.
    pub was: Member,
}

/// The farm as its records say.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct View {
    /// Members, by key.
    pub members: BTreeMap<PublicKey, Member>,
    /// Machines removed (and not put back), by key.
    pub removed: BTreeMap<PublicKey, Removed>,
    /// Names of machines no longer in the farm (for the list `farm status` shows).
    pub names: HashMap<PublicKey, String>,
    /// Networks decided: id → private.
    pub networks: BTreeMap<String, bool>,
    /// Who decided each network last.
    pub network_by: BTreeMap<String, PublicKey>,
    /// Live tokens, by id.
    pub tokens: BTreeMap<[u8; 16], Token>,
    /// Every key that was a member at some point of the replay (the founder included).
    pub ever: BTreeSet<PublicKey>,
    /// Every key that was an admin at some point of the replay (the founder included).
    pub ever_admin: BTreeSet<PublicKey>,
}

impl View {
    pub fn is_member(&self, k: &PublicKey) -> bool {
        self.members.contains_key(k)
    }

    pub fn is_admin(&self, k: &PublicKey) -> bool {
        self.members.get(k).is_some_and(|m| m.role == Role::Admin)
    }

    /// Why `key` can't join without an admin's word (a token, a private network): it was removed
    /// from the farm. Not so of a short-lived machine: those are removed for having been away.
    pub fn kept_out(&self, key: &PublicKey) -> Option<String> {
        let r = self.removed.get(key).filter(|r| !r.was.ephemeral)?;
        let code = fingerprint(&r.was.key);
        Some(format!(
            "this machine was removed from the farm: an admin of it puts it back with mmrc farm \
             restore {code}, or invites it anew"
        ))
    }

    /// The members `key` admitted.
    pub fn admitted_by(&self, key: &PublicKey) -> Vec<PublicKey> {
        self.members
            .values()
            .filter(|m| m.admitted_by.as_ref() == Some(key))
            .map(|m| m.key)
            .collect()
    }

    /// The member called `name` (its own name, case-insensitive) or whose key's code `name` is
    /// (its fingerprint, or more digits of it), also as shown together (`runner (ab12cd)`); an
    /// error naming the choices when it is ambiguous or unknown.
    pub fn find(&self, name: &str) -> Result<&Member, String> {
        let code = super::book::code_in(name).to_ascii_lowercase();
        let by_code: Vec<&Member> = (self.members.values())
            .filter(|m| is_code(&node_of(&m.key), &code))
            .collect();
        if let [m] = by_code.as_slice() {
            return Ok(m);
        }
        let by_name: Vec<&Member> = self
            .members
            .values()
            .filter(|m| {
                m.name
                    .as_deref()
                    .is_some_and(|n| crate::placement::same_name(n, name))
            })
            .collect();
        match (by_name.as_slice(), by_code.as_slice()) {
            ([m], _) => Ok(m),
            ([], []) => Err(format!("no member is called {name}")),
            ([], many) | (many, _) => Err(format!(
                "{} members are called {name}: {}; use the code in brackets",
                many.len(),
                choices(many)
            )),
        }
    }
}

/// `many` to choose from, each with a code that is its own: its fingerprint, or where two have
/// the same (one was made so), the longer one.
fn choices(many: &[&Member]) -> String {
    let codes: BTreeSet<String> = many.iter().map(|m| fingerprint(&m.key)).collect();
    let label = |m: &&Member| match &m.name {
        Some(n) if codes.len() < many.len() => format!("{n} ({})", long_code(&m.key)),
        None if codes.len() < many.len() => long_code(&m.key),
        _ => m.label(),
    };
    many.iter().map(label).collect::<Vec<_>>().join(", ")
}

/// The digest of `records`: their hashes, sorted and without repeats.
pub fn digest_of(records: &[Record]) -> Hash {
    let mut hs: Vec<Hash> = records.iter().map(Record::hash).collect();
    hs.sort();
    hs.dedup();
    let mut h = blake3::Hasher::new();
    for x in &hs {
        h.update(x);
    }
    *h.finalize().as_bytes()
}

/// A record's hash, shortened: what machines name records by when they compare what they hold.
/// Two that share it are told apart by the farm's digest, and then all records are sent.
pub fn short(h: &Hash) -> u64 {
    u64::from_le_bytes(h[8..16].try_into().expect("8 bytes"))
}

/// A sum per group of `hashes`, a group being those with one first byte: two machines whose
/// sums of a group agree hold the same records in it.
pub fn sums(hashes: &HashSet<Hash>) -> Vec<u64> {
    let mut sorted: Vec<&Hash> = hashes.iter().collect();
    sorted.sort();
    let mut groups: Vec<blake3::Hasher> = vec![blake3::Hasher::new(); 256];
    for h in sorted {
        groups[usize::from(h[0])].update(h);
    }
    (groups.iter())
        .map(|g| short(g.finalize().as_bytes()))
        .collect()
}

/// The most records of one signer a farm holds: years of joins on a busy CI farm for the admin
/// that makes its tokens.
pub const SIGNER_MAX: usize = 16384;
/// The most records a farm holds of a signer that never was its admin (its names, its
/// leaving): years of renames, and a bound on what one compromised worker can add, far below
/// [`TOTAL_BYTES_MAX`].
pub const WORKER_MAX: usize = 256;
/// The most records one batch from a member may hold: a larger one is refused unread.
pub const BATCH_MAX: usize = TOTAL_MAX + SIGNER_MAX;
/// Bad signatures in one batch from a member before the rest of it is refused unread.
pub const FORGED_MAX: usize = 16;
/// The most records a farm holds (a removal is taken past it, so a machine can always be
/// removed).
pub const TOTAL_MAX: usize = 65536;
/// The most bytes one record takes, encoded: room for a name, a network id and many parents.
pub const RECORD_MAX: usize = 1024;
/// The most parents a record names, well within [`RECORD_MAX`]: more heads than this are joined
/// by records of their own first ([`Records::add_own`]).
pub const PARENTS_MAX: usize = 16;
/// The most bytes a farm's records take, encoded (a removal is taken past it): twice this fits
/// a peer frame.
pub const TOTAL_BYTES_MAX: usize = 12 << 20;

/// The most records a farm holds, per signer (an admin's, a worker's) and in all, and the most
/// bytes they take.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Caps {
    pub signer: usize,
    pub worker: usize,
    pub total: usize,
    pub bytes: usize,
}

impl Caps {
    /// A farm's caps: [`SIGNER_MAX`], [`WORKER_MAX`], [`TOTAL_MAX`] and [`TOTAL_BYTES_MAX`].
    pub const FARM: Caps = Caps {
        signer: SIGNER_MAX,
        worker: WORKER_MAX,
        total: TOTAL_MAX,
        bytes: TOTAL_BYTES_MAX,
    };

    /// The most records of a signer that was (`admin`) or never was an admin.
    fn of(&self, admin: bool) -> usize {
        if admin { self.signer } else { self.worker }
    }
}

/// The bytes `r` takes, encoded.
pub fn encoded_len(r: &Record) -> usize {
    postcard::to_stdvec(r).map_or(usize::MAX, |b| b.len())
}

/// What [`Records::merge_counted`] did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Merged {
    /// Records added.
    pub added: usize,
    /// Records refused: by a key no admin ever let in, over [`RECORD_MAX`] bytes, past
    /// [`SIGNER_MAX`] ([`WORKER_MAX`] for a signer never an admin), [`TOTAL_MAX`] or
    /// [`TOTAL_BYTES_MAX`], an admin's record by a signer never an admin, or left unread
    /// ([`BATCH_MAX`], [`FORGED_MAX`]).
    pub refused: usize,
    /// Records whose signature is not their author's (counted in `refused` too).
    pub forged: usize,
}

/// The records of a batch from a member worth merging, as [`screen`] found them.
#[derive(Debug, Default)]
pub struct Screened {
    /// Of the farm, not held then, signed by their authors: with their hashes.
    pub fresh: Vec<(Hash, Record)>,
    /// What was refused already.
    pub merged: Merged,
}

/// Screen `theirs`, a batch from a member, for a farm `farm` holding the records whose hashes
/// are `held`: each record of the farm, not held, signed by its author (a founder only the
/// farm's own), once. The signatures are checked here, apart from any lock. A batch of more
/// than [`BATCH_MAX`] records is refused unread, and the rest of one after [`FORGED_MAX`] bad
/// signatures.
pub fn screen(farm: FarmId, held: &HashSet<Hash>, theirs: &[Record]) -> Screened {
    let mut out = Screened::default();
    if theirs.len() > BATCH_MAX {
        out.merged.refused = theirs.len();
        return out;
    }
    let mut seen: HashSet<Hash> = HashSet::new();
    for (i, r) in theirs.iter().enumerate() {
        if r.unsigned.farm != farm {
            continue;
        }
        if r.unsigned.body == Body::Founder && farm_id_of(&r.unsigned.author) != farm {
            continue;
        }
        let h = r.hash();
        if held.contains(&h) || seen.contains(&h) {
            continue;
        }
        if !r.verified() {
            out.merged.forged += 1;
            out.merged.refused += 1;
            if out.merged.forged >= FORGED_MAX {
                out.merged.refused += theirs.len() - i - 1;
                break;
            }
            continue;
        }
        seen.insert(h);
        out.fresh.push((h, r.clone()));
    }
    out
}

/// Who `records` say is a member, and who an admin: by the word of the founder, of the admins it
/// let in, and so on, also where a removal has undone that word since. More records never say it
/// of fewer keys, so whichever order records come in, machines take the same ones.
fn let_in<'a>(
    records: impl Iterator<Item = &'a Record>,
) -> (HashSet<PublicKey>, HashSet<PublicKey>) {
    let mut by: HashMap<PublicKey, Vec<(PublicKey, Role)>> = HashMap::new();
    let mut admins: HashSet<PublicKey> = HashSet::new();
    for r in records {
        match &r.unsigned.body {
            Body::Founder => {
                admins.insert(r.unsigned.author);
            }
            Body::Member { key, role, .. } => {
                (by.entry(r.unsigned.author).or_default()).push((*key, *role));
            }
            _ => {}
        }
    }
    let mut members = admins.clone();
    let mut todo: Vec<PublicKey> = admins.iter().copied().collect();
    while let Some(k) = todo.pop() {
        for (x, role) in by.remove(&k).unwrap_or_default() {
            members.insert(x);
            if role == Role::Admin && admins.insert(x) {
                todo.push(x);
            }
        }
    }
    (members, admins)
}

/// A farm's records.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct Records {
    pub farm: FarmId,
    pub records: Vec<Record>,
}

impl Records {
    /// A new farm founded by `me`, named `name`.
    pub fn found(me: &Identity, name: &str) -> Records {
        let farm = farm_id_of(&me.public());
        let founder = Record::sign(me, farm, Vec::new(), Body::Founder);
        let mut r = Records {
            farm,
            records: vec![founder],
        };
        r.add_own(me, Body::Name { name: name.into() });
        r
    }

    /// The hashes no record names as a parent (what a new record follows). A record that can't be
    /// ordered, as what it follows is not held, counts for nothing here: one signed after it
    /// could not be ordered either, and its signer can name parents that never were.
    pub fn heads(&self) -> Vec<Hash> {
        let g = Graph::of(&self.records);
        let mut followed = vec![false; g.nodes.len()];
        for &p in g.parents.iter().flatten() {
            followed[p] = true;
        }
        let mut heads: Vec<Hash> = (g.nodes.iter().zip(&followed))
            .filter(|(_, f)| !**f)
            .map(|(r, _)| r.hash())
            .collect();
        heads.sort();
        heads
    }

    /// Whether `other` is of the same farm, begun by the same record: a founder that is on its
    /// own again begins another farm under the same id.
    pub fn same_farm(&self, other: &Records) -> bool {
        let begun = |r: &Records| -> HashSet<Hash> {
            (r.records.iter())
                .filter(|r| r.unsigned.body == Body::Founder)
                .map(Record::hash)
                .collect()
        };
        self.farm == other.farm && !begun(self).is_disjoint(&begun(other))
    }

    /// Sign `body` as `me` after the current heads, and add it. Returns the record. More than
    /// [`PARENTS_MAX`] heads (machines that joined at once each signed their name) are first
    /// joined, that many at a time, by records saying `me`'s name again.
    pub fn add_own(&mut self, me: &Identity, body: Body) -> Record {
        let mut heads = self.heads();
        if heads.len() > PARENTS_MAX {
            let key = me.public();
            let name = match &body {
                Body::Name { name } => name.clone(),
                _ => self.last_name(&key).unwrap_or_else(|| fingerprint(&key)),
            };
            while heads.len() > PARENTS_MAX {
                let rest = heads.split_off(PARENTS_MAX);
                let join = Record::sign(me, self.farm, heads, Body::Name { name: name.clone() });
                heads = rest;
                heads.push(join.hash());
                self.records.push(join);
            }
        }
        let r = Record::sign(me, self.farm, heads, body);
        self.records.push(r.clone());
        r
    }

    /// The name `key` last signed, of the records held.
    fn last_name(&self, key: &PublicKey) -> Option<String> {
        self.records
            .iter()
            .rev()
            .find_map(|r| match &r.unsigned.body {
                Body::Name { name } if r.unsigned.author == *key => Some(name.clone()),
                _ => None,
            })
    }

    /// The digest of the set (gossip compares these before sending records).
    pub fn digest(&self) -> Hash {
        digest_of(&self.records)
    }

    /// Merge `theirs` in: records of this farm, verified, not already held. Returns how many
    /// were added.
    pub fn merge(&mut self, theirs: &[Record]) -> usize {
        self.merge_counted(theirs).added
    }

    /// [`Records::merge`], also counting the records refused: those signed by a key no admin
    /// ever let in (with them merged), those over [`RECORD_MAX`] bytes, and those past
    /// [`SIGNER_MAX`] for their signer, or [`TOTAL_MAX`] or [`TOTAL_BYTES_MAX`] in all.
    pub fn merge_counted(&mut self, theirs: &[Record]) -> Merged {
        self.merge_within(theirs, Caps::FARM)
    }

    /// `Ok` if these are one farm's records, each signed by its author, and the farm's founder
    /// is among them, its key the farm's id; else what is wrong.
    pub fn whole(&self) -> Result<(), String> {
        let mut founder = false;
        for r in &self.records {
            if r.unsigned.farm != self.farm {
                return Err("the records sent are of more than one farm".into());
            }
            if !r.verified() {
                return Err("a record sent is not signed by its author".into());
            }
            if r.unsigned.body == Body::Founder {
                if farm_id_of(&r.unsigned.author) != self.farm {
                    return Err("the records sent name a founder that is not the farm's".into());
                }
                founder = true;
            }
        }
        if !founder {
            return Err("the records sent have no founder".into());
        }
        Ok(())
    }

    /// The hashes of the records held.
    pub fn hashes(&self) -> HashSet<Hash> {
        self.records.iter().map(Record::hash).collect()
    }

    /// [`Records::merge_counted`] within `caps`.
    pub fn merge_within(&mut self, theirs: &[Record], caps: Caps) -> Merged {
        let held = self.hashes();
        let screened = screen(self.farm, &held, theirs);
        self.merge_screened(screened, &held, caps)
    }

    /// Merge what [`screen`] found, this farm holding the records whose hashes are `held`,
    /// within `caps`. A record is refused if no admin ever let its author in (with it merged:
    /// also one whose admission a removal undid, as machines that held its records before that
    /// signed theirs after them), if it is over [`RECORD_MAX`] bytes, if its author never was an
    /// admin and it is an admin's record or its author holds [`Caps::worker`] records, if its
    /// author holds [`Caps::signer`], or if the farm holds [`Caps::total`] records or
    /// [`Caps::bytes`] (an admin's removal is taken past both). What a record of an admin of the
    /// farm follows is taken past the caps too: without it that record could not be ordered.
    pub fn merge_screened(
        &mut self,
        screened: Screened,
        held: &HashSet<Hash>,
        caps: Caps,
    ) -> Merged {
        let mut out = screened.merged;
        let fresh: Vec<(Hash, Record)> = (screened.fresh.into_iter())
            .filter(|(h, _)| !held.contains(h))
            .collect();
        if fresh.is_empty() {
            return out;
        }
        let (members, admins) = let_in(self.records.iter().chain(fresh.iter().map(|(_, r)| r)));
        let mut signed: HashMap<PublicKey, usize> = HashMap::new();
        for r in &self.records {
            *signed.entry(r.unsigned.author).or_default() += 1;
        }
        let mut bytes: usize = self.records.iter().map(encoded_len).sum();
        // Refused for a cap alone.
        let mut past: HashMap<Hash, Record> = HashMap::new();
        for (h, r) in fresh {
            let a = r.unsigned.author;
            let admin = admins.contains(&a);
            let len = encoded_len(&r);
            if !members.contains(&a) || len > RECORD_MAX || (!admin && r.unsigned.body.admin_only())
            {
                out.refused += 1;
                continue;
            }
            let n = signed.entry(a).or_default();
            let removal = admin && matches!(r.unsigned.body, Body::Remove { .. });
            let total_full = !removal
                && (self.records.len() >= caps.total || bytes.saturating_add(len) > caps.bytes);
            if *n >= caps.of(admin) || total_full {
                past.insert(h, r);
                continue;
            }
            *n += 1;
            bytes = bytes.saturating_add(len);
            self.records.push(r);
            out.added += 1;
        }
        if !past.is_empty() {
            let view = self.view();
            let follows: HashMap<Hash, Vec<Hash>> = (self.records.iter())
                .map(|r| (r.hash(), r.unsigned.parents.clone()))
                .collect();
            let mut todo: Vec<Hash> = (self.records.iter())
                .filter(|r| view.is_admin(&r.unsigned.author))
                .flat_map(|r| r.unsigned.parents.iter().copied())
                .collect();
            let mut seen: HashSet<Hash> = HashSet::new();
            while let Some(h) = todo.pop() {
                if !seen.insert(h) {
                    continue;
                }
                if let Some(r) = past.remove(&h) {
                    todo.extend(r.unsigned.parents.iter().copied());
                    self.records.push(r);
                    out.added += 1;
                } else if let Some(ps) = follows.get(&h) {
                    todo.extend(ps.iter().copied());
                }
            }
            out.refused += past.len();
        }
        // A record whose parent isn't held yet is kept: it applies once the parent arrives.
        out
    }

    /// Why `author` (`admin`: it is or was an admin) may not sign `body` now: the record would
    /// be over [`RECORD_MAX`] bytes, or the farm holds [`SIGNER_MAX`] of its records
    /// ([`WORKER_MAX`] if it never was an admin), or [`TOTAL_MAX`] or [`TOTAL_BYTES_MAX`] in
    /// all.
    pub fn over_cap(&self, author: &PublicKey, admin: bool, body: &Body) -> Option<String> {
        self.over(author, admin, body, Caps::FARM)
    }

    /// [`Records::over_cap`] within `caps`.
    pub fn over(&self, author: &PublicKey, admin: bool, body: &Body, caps: Caps) -> Option<String> {
        let mine = self
            .records
            .iter()
            .filter(|r| r.unsigned.author == *author)
            .count();
        let mut heads = self.heads();
        // The records that join the heads past what one record names go first.
        let joins = (heads.len().saturating_sub(PARENTS_MAX)).div_ceil(PARENTS_MAX - 1);
        heads.truncate(PARENTS_MAX);
        if mine + joins >= caps.of(admin) {
            return Some(format!(
                "the farm holds {mine} records signed by this machine, the most it takes from one \
                 machine"
            ));
        }
        let removal = admin && matches!(body, Body::Remove { .. });
        if self.records.len() + joins >= caps.total && !removal {
            return Some(format!(
                "the farm holds {} records, the most it takes: only removals are taken now",
                self.records.len()
            ));
        }
        // The record as it would be signed, its signature 64 bytes and their length.
        let len = postcard::to_stdvec(&Unsigned {
            farm: self.farm,
            author: *author,
            parents: heads,
            at: now_secs(),
            body: body.clone(),
        })
        .map_or(usize::MAX, |b| b.len().saturating_add(65));
        if len > RECORD_MAX {
            return Some(format!(
                "that record would take {len} bytes, over the {RECORD_MAX} a farm takes: use a \
                 shorter name"
            ));
        }
        let bytes: usize = self.records.iter().map(encoded_len).sum();
        if bytes.saturating_add(len) > caps.bytes && !removal {
            return Some(format!(
                "the farm's records take {bytes} bytes, the most it takes: only removals are \
                 taken now"
            ));
        }
        None
    }

    /// The farm as these records say ([`Records`] module docs).
    ///
    /// Which removals count is settled first, in rounds. Each round replays the records with
    /// the removals settled so far, and collects the others an admin signed. One is *contested*
    /// by another that would undo it: one removing its author, or an admin its author's
    /// admission rests on, which had not seen what it undoes. The uncontested ones are settled.
    /// If all are contested (admins removing each other), those of the admin that has been one
    /// longest are. A settled removal counts whatever comes later, and voids the removed
    /// machine's records signed beside it.
    pub fn view(&self) -> View {
        let g = Graph::of(&self.records);
        let mut void = vec![false; g.nodes.len()];
        let mut settled = vec![false; g.nodes.len()];
        loop {
            let (view, open, seat_of) = g.replay(&void, &settled);
            if open.is_empty() {
                return view;
            }
            let now = g.settle(&view, &open, &seat_of);
            for x in &now {
                settled[*x] = true;
            }
            g.each_side(&now, |x, bit, before, after| {
                let Some(key) = g.removes(x) else { return };
                for &r in g.by_author.get(&key).into_iter().flatten() {
                    // A name gives no power, and is shown for a removed machine too.
                    let name = matches!(g.nodes[r].unsigned.body, Body::Name { .. });
                    if !name && (before[r] | after[r]) & bit == 0 {
                        void[r] = true;
                    }
                }
            });
        }
    }
}

/// A set of records in replay order: parents first, ties by hash. A record whose parents aren't
/// all held can't be ordered yet and is left out. Records are named by their place in it.
struct Graph<'a> {
    nodes: Vec<&'a Record>,
    /// The parents of each.
    parents: Vec<Vec<usize>>,
    /// The records each key signed.
    by_author: HashMap<PublicKey, Vec<usize>>,
}

impl<'a> Graph<'a> {
    fn of(records: &'a [Record]) -> Graph<'a> {
        let mut by: Vec<(Hash, &Record)> = records.iter().map(|r| (r.hash(), r)).collect();
        by.sort_unstable_by_key(|(h, _)| *h);
        by.dedup_by_key(|(h, _)| *h);
        let at: HashMap<Hash, usize> = by.iter().enumerate().map(|(i, (h, _))| (*h, i)).collect();
        // By place in hash order: how many parents are yet to come, and the children.
        let mut waiting: Vec<usize> = vec![0; by.len()];
        let mut children: Vec<Vec<usize>> = vec![Vec::new(); by.len()];
        let mut ready: BinaryHeap<Reverse<usize>> = BinaryHeap::new();
        for (i, (_, r)) in by.iter().enumerate() {
            let ps = &r.unsigned.parents;
            waiting[i] = ps.len();
            for p in ps {
                // A parent not held is waited for, for good.
                if let Some(p) = at.get(p) {
                    children[*p].push(i);
                }
            }
            if ps.is_empty() {
                ready.push(Reverse(i));
            }
        }
        let mut g = Graph {
            nodes: Vec::with_capacity(by.len()),
            parents: Vec::with_capacity(by.len()),
            by_author: HashMap::new(),
        };
        let mut place: Vec<usize> = vec![0; by.len()];
        while let Some(Reverse(i)) = ready.pop() {
            let r = by[i].1;
            place[i] = g.nodes.len();
            g.by_author
                .entry(r.unsigned.author)
                .or_default()
                .push(g.nodes.len());
            g.parents
                .push((r.unsigned.parents.iter()).map(|p| place[at[p]]).collect());
            g.nodes.push(r);
            for &c in &children[i] {
                waiting[c] -= 1;
                if waiting[c] == 0 {
                    ready.push(Reverse(c));
                }
            }
        }
        g
    }

    /// The key record `x` removes.
    fn removes(&self, x: usize) -> Option<PublicKey> {
        match self.nodes[x].unsigned.body {
            Body::Remove { key } => Some(key),
            _ => None,
        }
    }

    /// For each of `of`, `f(x, bit, before, after)`: record `r` is an ancestor of `x`, or `x`
    /// itself, if `before[r]` has `bit`, and after it, or itself, if `after[r]` has. Two passes
    /// over the records for every 64 of `of`.
    fn each_side(&self, of: &[usize], mut f: impl FnMut(usize, u64, &[u64], &[u64])) {
        for some in of.chunks(64) {
            let mut before = vec![0u64; self.nodes.len()];
            for (i, &x) in some.iter().enumerate() {
                before[x] |= 1 << i;
            }
            let mut after = before.clone();
            for n in (0..self.nodes.len()).rev() {
                let m = before[n];
                if m != 0 {
                    for &p in &self.parents[n] {
                        before[p] |= m;
                    }
                }
            }
            for n in 0..self.nodes.len() {
                for &p in &self.parents[n] {
                    after[n] |= after[p];
                }
            }
            for (i, &x) in some.iter().enumerate() {
                f(x, 1 << i, &before, &after);
            }
        }
    }

    /// Of the removals `open` ([`Records::view`]), those that count now. `seat_of`: the record
    /// that made each record's author an admin.
    fn settle(&self, view: &View, open: &[usize], seat_of: &[Option<usize>]) -> Vec<usize> {
        // Only the removal of an admin can undo another removal.
        let undoing: Vec<usize> = (open.iter().copied())
            .filter(|x| {
                self.removes(*x)
                    .is_some_and(|k| view.ever_admin.contains(&k))
            })
            .collect();
        if undoing.is_empty() {
            return open.to_vec();
        }
        let targets: HashSet<PublicKey> = undoing.iter().filter_map(|x| self.removes(*x)).collect();
        // What each open removal rests on, by signer: itself, the record that made its author
        // an admin, the one that made that one's author an admin, and so on.
        let mut rests: HashMap<PublicKey, Vec<(usize, usize)>> = HashMap::new();
        for &x in open {
            let mut r = x;
            loop {
                let a = self.nodes[r].unsigned.author;
                if targets.contains(&a) {
                    rests.entry(a).or_default().push((r, x));
                }
                match seat_of[r] {
                    Some(s) if s < r => r = s,
                    _ => break,
                }
            }
        }
        let author = |x: usize| self.nodes[x].unsigned.author;
        let mut contested: HashSet<usize> = HashSet::new();
        // By author: the authors whose removals contest its own.
        let mut by: BTreeMap<PublicKey, BTreeSet<PublicKey>> = BTreeMap::new();
        self.each_side(&undoing, |y, bit, before, _| {
            let Some(key) = self.removes(y) else { return };
            for &(r, x) in rests.get(&key).into_iter().flatten() {
                if x != y && before[r] & bit == 0 {
                    contested.insert(x);
                    by.entry(author(x)).or_default().insert(author(y));
                }
            }
        });
        let free: Vec<usize> = (open.iter().copied())
            .filter(|x| !contested.contains(x))
            .collect();
        if !free.is_empty() {
            return free;
        }
        // Everyone that contests an author, directly or through others: the smallest such set
        // is contested by no one outside it, and its longest-standing admin prevails.
        let since = |k: &PublicKey| {
            (open.iter())
                .filter(|x| author(**x) == *k)
                .filter_map(|x| seat_of[*x])
                .min()
        };
        let group = (by.keys())
            .map(|k| {
                let mut all: BTreeSet<PublicKey> = BTreeSet::new();
                let mut todo = vec![*k];
                while let Some(k) = todo.pop() {
                    for y in by.get(&k).into_iter().flatten() {
                        if all.insert(*y) {
                            todo.push(*y);
                        }
                    }
                }
                all
            })
            .min_by_key(|all| (all.len(), all.iter().filter_map(since).min()));
        let first = group.and_then(|all| all.into_iter().min_by_key(|k| since(k)));
        (open.iter().copied())
            .filter(|x| Some(author(*x)) == first)
            .collect()
    }

    /// Replay all records but `void`, with only the `settled` removals taking effect. Returns
    /// the view, the other removals signed by an admin of a key that is or was a member, and
    /// for each record that counted, the one that made its author an admin.
    fn replay(&self, void: &[bool], settled: &[bool]) -> (View, Vec<usize>, Vec<Option<usize>>) {
        let mut v = View::default();
        let mut open = Vec::new();
        let mut seat_of: Vec<Option<usize>> = vec![None; self.nodes.len()];
        // The record that made each admin one.
        let mut seats: HashMap<PublicKey, usize> = HashMap::new();
        let mut names: HashMap<PublicKey, String> = HashMap::new();
        let mut ephemeral_tokens: HashSet<[u8; 16]> = HashSet::new();
        for (i, r) in self.nodes.iter().enumerate() {
            let a = r.unsigned.author;
            if settled[i] {
                if let Some(key) = self.removes(i)
                    && let Some(was) = v.members.remove(&key)
                {
                    v.removed.insert(key, Removed { by: a, was });
                    seats.remove(&key);
                }
                continue;
            }
            if void[i] {
                continue;
            }
            if let Body::Founder = r.unsigned.body {
                // The farm id is the hash of its key ([`screen`], [`Records::whole`]).
                if farm_id_of(&a) == r.unsigned.farm && v.members.is_empty() && v.removed.is_empty()
                {
                    seats.insert(a, i);
                    v.ever.insert(a);
                    v.ever_admin.insert(a);
                    v.members.insert(
                        a,
                        Member {
                            key: a,
                            role: Role::Admin,
                            how: None,
                            admitted_by: None,
                            since: r.unsigned.at,
                            name: None,
                            ephemeral: false,
                        },
                    );
                }
                continue;
            }
            if !v.is_member(&a) || (r.unsigned.body.admin_only() && !v.is_admin(&a)) {
                continue;
            }
            seat_of[i] = seats.get(&a).copied();
            match &r.unsigned.body {
                Body::Founder => {}
                Body::Member { key, role, how } => {
                    if let How::Token(id) = how
                        && !v.tokens.contains_key(id)
                    {
                        continue;
                    }
                    let ephemeral = matches!(how, How::Token(id) if ephemeral_tokens.contains(id));
                    v.removed.remove(key);
                    v.ever.insert(*key);
                    // An admin stays one until it is removed or leaves: a record admitting it
                    // again as a worker would undo what it signs beside it.
                    let role = if v.is_admin(key) { Role::Admin } else { *role };
                    if role == Role::Admin {
                        v.ever_admin.insert(*key);
                        seats.entry(*key).or_insert(i);
                    }
                    v.members.insert(
                        *key,
                        Member {
                            key: *key,
                            role,
                            how: Some(how.clone()),
                            admitted_by: Some(a),
                            since: r.unsigned.at,
                            name: names.get(key).cloned(),
                            ephemeral,
                        },
                    );
                }
                // Counted of a machine that left or was removed too: its leaving, signed beside
                // the removal, must not keep what else it signed there.
                Body::Remove { key } => {
                    if *key != a && v.ever.contains(key) {
                        open.push(i);
                    }
                }
                Body::Left => {
                    v.members.remove(&a);
                    seats.remove(&a);
                }
                Body::Name { name } => {
                    let name: String = name.chars().filter(|c| !c.is_control()).take(64).collect();
                    names.insert(a, name.clone());
                    if let Some(m) = v.members.get_mut(&a) {
                        m.name = Some(name);
                    }
                }
                Body::Network { id, private } => {
                    v.networks.insert(id.clone(), *private);
                    v.network_by.insert(id.clone(), a);
                }
                Body::Token {
                    id,
                    hash,
                    ephemeral,
                    expires,
                } => {
                    if *ephemeral {
                        ephemeral_tokens.insert(*id);
                    }
                    v.tokens.insert(
                        *id,
                        Token {
                            id: *id,
                            hash: *hash,
                            ephemeral: *ephemeral,
                            expires: *expires,
                            by: a,
                        },
                    );
                }
                Body::TokenRevoke { id } => {
                    v.tokens.remove(id);
                }
            }
        }
        v.names = names;
        (v, open, seat_of)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Farm {
        recs: Records,
    }

    impl Farm {
        fn new(founder: &Identity) -> Farm {
            Farm {
                recs: Records::found(founder, "founder"),
            }
        }

        fn add(&mut self, by: &Identity, key: &Identity, role: Role) -> Record {
            self.recs.add_own(
                by,
                Body::Member {
                    key: key.public(),
                    role,
                    how: How::Code,
                },
            )
        }

        fn remove(&mut self, by: &Identity, key: &Identity) -> Record {
            self.recs.add_own(by, Body::Remove { key: key.public() })
        }

        fn view(&self) -> View {
            self.recs.view()
        }
    }

    fn ids(n: usize) -> Vec<Identity> {
        (0..n).map(|_| Identity::generate()).collect()
    }

    #[test]
    fn founder_admits_and_roles_limit_what_counts() {
        let [f, a, w, x] = <[Identity; 4]>::try_from(ids(4)).unwrap();
        let mut farm = Farm::new(&f);
        farm.add(&f, &a, Role::Admin);
        farm.add(&f, &w, Role::Worker);
        // A worker's admission doesn't count.
        farm.add(&w, &x, Role::Worker);
        let v = farm.view();
        assert!(v.is_admin(&f.public()) && v.is_admin(&a.public()));
        assert!(v.is_member(&w.public()) && !v.is_admin(&w.public()));
        assert!(!v.is_member(&x.public()));
        // An admin's does.
        farm.add(&a, &x, Role::Worker);
        assert!(farm.view().is_member(&x.public()));
        assert_eq!(farm.view().admitted_by(&a.public()), vec![x.public()]);
    }

    #[test]
    fn any_order_gives_the_same_farm() {
        let [f, a, b, c] = <[Identity; 4]>::try_from(ids(4)).unwrap();
        let mut farm = Farm::new(&f);
        farm.add(&f, &a, Role::Admin);
        farm.add(&a, &b, Role::Admin);
        farm.add(&b, &c, Role::Worker);
        farm.remove(&a, &b);
        let want = farm.view();
        let mut recs = farm.recs.records.clone();
        for shuffle in 0..10 {
            let n = recs.len();
            recs.rotate_left(shuffle % n);
            recs.reverse();
            let mut r = Records {
                farm: farm.recs.farm,
                records: Vec::new(),
            };
            r.merge(&recs);
            assert_eq!(r.view(), want, "shuffle {shuffle}");
        }
        assert!(!want.is_member(&b.public()));
        // c was admitted by b before b's removal: it stays, and is listed for the remover.
        assert!(want.is_member(&c.public()));
    }

    #[test]
    fn a_removed_machine_cant_sign_itself_back_from_an_old_fork() {
        let [f, a, evil] = <[Identity; 3]>::try_from(ids(3)).unwrap();
        let mut farm = Farm::new(&f);
        farm.add(&f, &a, Role::Admin);
        // a's view before its removal: it forks from here later.
        let fork_point = farm.recs.clone();
        farm.remove(&f, &a);
        // a signs a member record from the old heads (not seen by f's removal).
        let mut old = fork_point;
        let sneaky = old.add_own(
            &a,
            Body::Member {
                key: evil.public(),
                role: Role::Admin,
                how: How::Code,
            },
        );
        farm.recs.merge(&[sneaky]);
        let v = farm.view();
        assert!(!v.is_member(&a.public()));
        assert!(!v.is_member(&evil.public()));
    }

    #[test]
    fn a_machine_put_back_after_its_removal_signs_records_that_count() {
        let [f, a, c, d] = <[Identity; 4]>::try_from(ids(4)).unwrap();
        let mut farm = Farm::new(&f);
        farm.add(&f, &a, Role::Admin);
        farm.remove(&f, &a);
        assert!(!farm.view().is_member(&a.public()));
        farm.recs.add_own(
            &f,
            Body::Member {
                key: a.public(),
                role: Role::Admin,
                how: How::Restored,
            },
        );
        assert!(farm.view().is_admin(&a.public()));
        // Signed after it was put back (its removal among the parents): they count.
        farm.add(&a, &c, Role::Worker);
        farm.recs.add_own(
            &a,
            Body::Name {
                name: "back".into(),
            },
        );
        let v = farm.view();
        assert!(v.is_member(&c.public()), "its admission counts");
        assert_eq!(v.members[&a.public()].name.as_deref(), Some("back"));
        // Removed again: what it signed after it was put back and before this removal stays.
        farm.remove(&f, &a);
        farm.add(&f, &d, Role::Worker);
        let v = farm.view();
        assert!(!v.is_member(&a.public()));
        assert!(v.is_member(&c.public()) && v.is_member(&d.public()));
    }

    #[test]
    fn any_admin_removes_the_founder_and_a_worker_does_not() {
        let [f, a, w] = <[Identity; 3]>::try_from(ids(3)).unwrap();
        let mut farm = Farm::new(&f);
        farm.add(&f, &a, Role::Admin);
        farm.add(&f, &w, Role::Worker);
        farm.remove(&w, &f);
        assert!(
            farm.view().is_member(&f.public()),
            "a worker removes no one"
        );
        farm.remove(&a, &f);
        let v = farm.view();
        assert!(!v.is_member(&f.public()));
        assert_eq!(v.removed.get(&f.public()).map(|r| r.by), Some(a.public()));
        // Its records signed after its removal don't count; the remover can put it back.
        farm.add(&f, &w, Role::Admin);
        assert!(!farm.view().is_admin(&w.public()));
        farm.recs.add_own(
            &a,
            Body::Member {
                key: f.public(),
                role: Role::Admin,
                how: How::Restored,
            },
        );
        assert!(farm.view().is_admin(&f.public()));
    }

    #[test]
    fn mutual_removal_settles_the_same_everywhere_and_can_be_undone() {
        let [f, a, b] = <[Identity; 3]>::try_from(ids(3)).unwrap();
        let mut farm = Farm::new(&f);
        farm.add(&f, &a, Role::Admin);
        farm.add(&f, &b, Role::Admin);
        let base = farm.recs.clone();
        let mut ra = base.clone();
        let rm_b = ra.add_own(&a, Body::Remove { key: b.public() });
        let mut rb = base.clone();
        let rm_a = rb.add_own(&b, Body::Remove { key: a.public() });
        ra.merge(std::slice::from_ref(&rm_a));
        rb.merge(std::slice::from_ref(&rm_b));
        let (va, vb) = (ra.view(), rb.view());
        assert_eq!(va, vb);
        // The one that has been an admin longest stays.
        assert!(va.is_member(&a.public()) && !va.is_member(&b.public()));
        // The founder puts the other back.
        ra.add_own(
            &f,
            Body::Member {
                key: b.public(),
                role: Role::Admin,
                how: How::Restored,
            },
        );
        assert!(ra.view().is_member(&b.public()));
    }

    /// `body` signed by `by` after `base`'s heads, its time tried until its hash comes before
    /// `than`'s (or, not `first`, after it).
    fn ground(by: &Identity, base: &Records, body: &Body, than: &Record, first: bool) -> Record {
        (0..)
            .map(|at| {
                let unsigned = Unsigned {
                    farm: base.farm,
                    author: by.public(),
                    parents: base.heads(),
                    at,
                    body: body.clone(),
                };
                let sig = by.sign(&hash_unsigned(&unsigned)).to_vec();
                Record { unsigned, sig }
            })
            .find(|r| (r.hash() < than.hash()) == first)
            .unwrap()
    }

    /// An admin that is removed can't undo it from a fork, whatever it signs there and however
    /// its records sort: a removal of its remover, its own leaving, its remover made a worker,
    /// or a removal by a second key it admits there.
    #[test]
    fn a_removed_admin_cant_undo_its_removal() {
        let [f, a, evil, second] = <[Identity; 4]>::try_from(ids(4)).unwrap();
        let mut farm = Farm::new(&f);
        farm.add(&f, &a, Role::Admin);
        farm.add(&f, &evil, Role::Admin);
        let admit = |key: &Identity, role| Body::Member {
            key: key.public(),
            role,
            how: How::Code,
        };
        for remover in [&f, &a] {
            let base = farm.recs.clone();
            let mut told = base.clone();
            let removal = told.add_own(remover, Body::Remove { key: evil.public() });
            let rm = Body::Remove {
                key: remover.public(),
            };
            for first in [true, false] {
                let with = |bodies: &[(&Identity, Body)]| {
                    let mut fork = base.clone();
                    for (by, b) in bodies {
                        let r = ground(by, &fork, b, &removal, first);
                        fork.records.push(r);
                    }
                    fork.records
                };
                let forks = [
                    with(&[(&evil, rm.clone())]),
                    with(&[(&evil, admit(&second, Role::Admin)), (&evil, Body::Left)]),
                    with(&[(&evil, admit(remover, Role::Worker))]),
                    with(&[(&evil, admit(&second, Role::Admin)), (&second, rm.clone())]),
                ];
                for (i, theirs) in forks.iter().enumerate() {
                    let mut one = told.clone();
                    one.merge(theirs);
                    let mut other = base.clone();
                    other.merge(theirs);
                    other.merge(std::slice::from_ref(&removal));
                    let v = one.view();
                    assert_eq!(v, other.view(), "fork {i}");
                    assert!(v.is_admin(&remover.public()), "fork {i}, first {first}");
                    assert!(!v.is_member(&evil.public()), "fork {i}, first {first}");
                    assert!(!v.is_member(&second.public()), "fork {i}, first {first}");
                    // The remover goes on managing the farm.
                    one.add_own(remover, admit(&second, Role::Worker));
                    assert!(one.view().is_member(&second.public()));
                }
            }
        }
    }

    /// Three admins removing each other in a ring: the longest-standing one's removal counts,
    /// so the one it removed removes no one, and the third removal, not undone, counts too.
    #[test]
    fn a_ring_of_removals_settles_the_same_everywhere() {
        let [f, a, b, c] = <[Identity; 4]>::try_from(ids(4)).unwrap();
        let mut farm = Farm::new(&f);
        for x in [&a, &b, &c] {
            farm.add(&f, x, Role::Admin);
        }
        let rm = |by: &Identity, key: &Identity| {
            (farm.recs.clone()).add_own(by, Body::Remove { key: key.public() })
        };
        let ring = [rm(&a, &b), rm(&b, &c), rm(&c, &a)];
        for order in [[0, 1, 2], [2, 1, 0], [1, 2, 0]] {
            let mut r = farm.recs.clone();
            for i in order {
                r.merge(std::slice::from_ref(&ring[i]));
            }
            let v = r.view();
            let is = |x: &Identity| v.is_member(&x.public());
            assert_eq!((is(&a), is(&b), is(&c)), (false, false, true));
        }
    }

    /// Records signed by the first released record format replay to the farm they always did:
    /// machines let in by code and token, removed by one admin or two at once, put back,
    /// leaving, and admins replaced (`testdata/records.txt`: one a line, encoded, in hex).
    #[test]
    fn records_signed_before_replay_to_the_same_farm() {
        let records: Vec<Record> = include_str!("testdata/records.txt")
            .lines()
            .map(|l| postcard::from_bytes(&crate::net::identity::unhex(l).unwrap()).unwrap())
            .collect();
        let mut r = Records {
            farm: records[0].unsigned.farm,
            records: Vec::new(),
        };
        assert_eq!(r.merge(&records), records.len());
        assert!(records.iter().all(Record::verified));
        let v = r.view();
        let mut got: Vec<String> = Vec::new();
        for m in v.members.values() {
            let name = m.name.as_deref().unwrap_or("-");
            let fp = fingerprint(&m.key);
            got.push(format!("{fp} {:?} {name} {}", m.role, m.ephemeral));
        }
        got.extend(
            v.removed
                .keys()
                .map(|k| format!("{} removed", fingerprint(k))),
        );
        got.extend(v.networks.iter().map(|(id, p)| format!("{id} {p}")));
        let want = [
            "54f844 Worker - false",
            "0eb6d1 Worker - true",
            "4a80ba Worker - false",
            "97b876 Worker - false",
            "3210d6 Worker - false",
            "242d4a Admin a29 false",
            "90820c Worker - true",
            "15016d Admin a42 false",
            "ab7e3c Worker - false",
            "7e9531 Admin founder false",
            "70f4ec removed",
            "175898 removed",
            "1c62ad removed",
            "34210f removed",
            "111710 removed",
            "d5b917 removed",
            "160163 removed",
            "n0 true",
            "n1 false",
        ];
        assert_eq!(got, want);
    }

    /// Machines that join at once each sign their name beside the others: however many heads
    /// that leaves, the farm goes on taking records, and every machine agrees on it.
    #[test]
    fn many_heads_leave_the_farm_open() {
        let f = Identity::generate();
        let runners = ids(60);
        let mut farm = Farm::new(&f);
        for r in &runners {
            farm.add(&f, r, Role::Worker);
        }
        let base = farm.recs.clone();
        for (i, r) in runners.iter().enumerate() {
            let name = Body::Name {
                name: format!("runner-{i}"),
            };
            farm.recs.merge(&[(base.clone()).add_own(r, name)]);
        }
        assert_eq!(farm.recs.heads().len(), 60);
        let x = Identity::generate();
        let id = [3; 16];
        for body in [
            Body::Remove {
                key: runners[0].public(),
            },
            Body::Token {
                id,
                hash: [1; 32],
                ephemeral: false,
                expires: None,
            },
            Body::Member {
                key: x.public(),
                role: Role::Worker,
                how: How::Token(id),
            },
        ] {
            assert_eq!(farm.recs.over_cap(&f.public(), true, &body), None);
            farm.recs.add_own(&f, body);
        }
        assert_eq!(farm.recs.heads().len(), 1);
        assert!(
            farm.recs
                .records
                .iter()
                .all(|r| encoded_len(r) <= RECORD_MAX)
        );
        let v = farm.view();
        assert!(v.is_member(&x.public()) && !v.is_member(&runners[0].public()));
        assert_eq!(v.members[&f.public()].name.as_deref(), Some("founder"));
        assert_eq!(v.names[&runners[0].public()], "runner-0");
        let mut other = base;
        assert_eq!(other.merge_counted(&farm.recs.records).refused, 0);
        assert_eq!(other.view(), v);
        // A newcomer that finds many heads signs its name after all of them.
        let mut many = farm.recs.clone();
        for r in &runners[1..40] {
            let name = Body::Name { name: "n".into() };
            many.merge(&[(farm.recs.clone()).add_own(r, name)]);
        }
        many.add_own(
            &x,
            Body::Name {
                name: "late".into(),
            },
        );
        assert_eq!(many.heads().len(), 1);
        assert_eq!(
            many.view().members[&x.public()].name.as_deref(),
            Some("late")
        );
    }

    /// A worker that signs a record after one that never was stops nothing: that record is never
    /// ordered, what others sign does not follow it, and the worker can be removed.
    #[test]
    fn a_made_up_parent_freezes_nothing() {
        let [f, w, x] = <[Identity; 3]>::try_from(ids(3)).unwrap();
        let mut farm = Farm::new(&f);
        farm.add(&f, &w, Role::Worker);
        let mut parents = farm.recs.heads();
        parents.push([9; 32]);
        let name = Body::Name { name: "w".into() };
        let odd = Record::sign(&w, farm.recs.farm, parents, name);
        assert_eq!(farm.recs.merge(std::slice::from_ref(&odd)), 1);
        assert!(!farm.recs.heads().contains(&odd.hash()));
        farm.add(&f, &x, Role::Worker);
        farm.remove(&f, &w);
        let v = farm.view();
        assert!(v.is_member(&x.public()) && !v.is_member(&w.public()));
    }

    /// A machine an admin let in beside that admin's removal is in no farm, but the machines that
    /// had heard of it signed theirs after its records: one that hears of the removal first takes
    /// them too, and agrees with the others.
    #[test]
    fn records_after_one_of_an_undone_member_still_count() {
        let [f, gone, late, m, z] = <[Identity; 5]>::try_from(ids(5)).unwrap();
        let mut farm = Farm::new(&f);
        for x in [&gone, &m, &z] {
            farm.add(&f, x, Role::Admin);
        }
        let mut told = farm.recs.clone();
        let removal = told.add_own(&f, Body::Remove { key: gone.public() });
        farm.add(&gone, &late, Role::Admin);
        let network = Body::Network {
            id: "n".into(),
            private: true,
        };
        farm.recs.add_own(&late, network);
        farm.recs.merge(std::slice::from_ref(&removal));
        farm.remove(&m, &z);
        assert_eq!(told.merge_counted(&farm.recs.records).refused, 0);
        let v = told.view();
        assert_eq!(v, farm.view());
        assert!(!v.is_member(&z.public()) && !v.is_member(&late.public()));
        assert!(v.networks.is_empty());
        assert_eq!(told.digest(), farm.recs.digest());
    }

    /// A worker that gives two machines other records, as many as each takes, does not part
    /// them: what an admin signed after some of them is ordered everywhere.
    #[test]
    fn what_an_admins_record_follows_is_taken_past_the_caps() {
        let [f, a, w] = <[Identity; 3]>::try_from(ids(3)).unwrap();
        let mut farm = Farm::new(&f);
        farm.add(&f, &a, Role::Admin);
        farm.add(&f, &w, Role::Worker);
        let caps = Caps {
            worker: 3,
            ..Caps::FARM
        };
        let given = |tag: &str| {
            let mut r = farm.recs.clone();
            for i in 0..5 {
                let name = format!("{tag}{i}");
                r.add_own(&w, Body::Name { name });
            }
            r.records
        };
        let (mut one, mut two) = (farm.recs.clone(), farm.recs.clone());
        assert_eq!(one.merge_within(&given("x"), caps).added, 3);
        assert_eq!(two.merge_within(&given("y"), caps).added, 3);
        one.add_own(&a, Body::Remove { key: w.public() });
        assert_eq!(two.merge_within(&one.records, caps).added, 4);
        assert!(!two.view().is_member(&w.public()));
        // A worker's own later record takes nothing past them.
        let mut own = farm.recs.clone();
        let mut theirs = given("z");
        theirs.reverse();
        assert_eq!(own.merge_within(&theirs, caps).added, 3);
    }

    /// A founder on its own again begins another farm, under the id of the first.
    #[test]
    fn a_founders_next_farm_is_another() {
        let f = Identity::generate();
        let one = Farm::new(&f).recs;
        let mut next = Records {
            farm: one.farm,
            records: Vec::new(),
        };
        let mut founder = one.records[0].unsigned.clone();
        founder.at += 60;
        let sig = f.sign(&hash_unsigned(&founder)).to_vec();
        next.records.push(Record {
            unsigned: founder,
            sig,
        });
        assert!(one.same_farm(&one.clone()) && !one.same_farm(&next));
    }

    #[test]
    fn forged_and_foreign_records_are_dropped() {
        let [f, g, x] = <[Identity; 3]>::try_from(ids(3)).unwrap();
        let mut farm = Farm::new(&f);
        // Another farm's records.
        let other = Farm::new(&g);
        assert_eq!(farm.recs.merge(&other.recs.records), 0);
        // A tampered record.
        let mut r = Record::sign(
            &f,
            farm.recs.farm,
            farm.recs.heads(),
            Body::Member {
                key: x.public(),
                role: Role::Admin,
                how: How::Code,
            },
        );
        r.unsigned.body = Body::Member {
            key: g.public(),
            role: Role::Admin,
            how: How::Code,
        };
        assert_eq!(farm.recs.merge(&[r]), 0);
        // A second founder (self-signed by another key) for this farm id.
        let fake = Record::sign(&g, farm.recs.farm, Vec::new(), Body::Founder);
        assert_eq!(farm.recs.merge(&[fake]), 0);
        assert_eq!(farm.view().members.len(), 1);
    }

    /// A worker can't fill the farm: past [`WORKER_MAX`] of its records nothing more of it is
    /// taken, its removals and other admin records are refused (never past the total caps),
    /// and the farm still takes an admin's records.
    #[test]
    fn a_worker_cant_fill_the_farm() {
        const { assert!(WORKER_MAX * RECORD_MAX * 16 <= TOTAL_BYTES_MAX) };
        let [f, w, x] = <[Identity; 3]>::try_from(ids(3)).unwrap();
        let mut farm = Farm::new(&f);
        farm.add(&f, &w, Role::Worker);
        let mut theirs = farm.recs.clone();
        for i in 0..WORKER_MAX + 40 {
            theirs.add_own(
                &w,
                Body::Name {
                    name: format!("{i}{}", "w".repeat(800)),
                },
            );
        }
        let m = farm.recs.merge_counted(&theirs.records);
        assert_eq!((m.added, m.refused), (WORKER_MAX, 40));
        let from_w = |r: &Records| {
            (r.records.iter())
                .filter(|r| r.unsigned.author == w.public())
                .count()
        };
        assert_eq!(from_w(&farm.recs), WORKER_MAX);
        // Its own next record is refused before it is signed; an admin's is not.
        let why = farm
            .recs
            .over_cap(&w.public(), false, &Body::Name { name: "n".into() })
            .unwrap();
        assert!(why.contains("records signed by this machine"), "{why}");
        let join = Body::Member {
            key: x.public(),
            role: Role::Worker,
            how: How::Code,
        };
        assert!(farm.recs.over_cap(&f.public(), true, &join).is_none());
        // Its removals and admin records, from a farm at its total caps: refused.
        let mut full = farm.recs.clone();
        let caps = Caps {
            total: full.records.len(),
            ..Caps::FARM
        };
        let bodies = [
            Body::Remove { key: f.public() },
            Body::Remove { key: x.public() },
            Body::Network {
                id: "n".into(),
                private: true,
            },
            join.clone(),
        ];
        let worker_held = {
            let mut r = farm.recs.clone();
            r.records.retain(|r| r.unsigned.author != w.public());
            r
        };
        for body in bodies {
            let mut r = worker_held.clone();
            let rec = Record::sign(&w, r.farm, r.heads(), body.clone());
            let m = r.merge_within(std::slice::from_ref(&rec), Caps::FARM);
            assert_eq!((m.added, m.refused), (0, 1), "{body:?}");
            assert_eq!(full.merge_within(&[rec], caps).added, 0, "{body:?}");
        }
        // An admin's removal is still taken past them.
        let rm = Record::sign(
            &f,
            full.farm,
            full.heads(),
            Body::Remove { key: w.public() },
        );
        assert_eq!(full.merge_within(&[rm], caps).added, 1);
    }

    /// A batch from a member is screened before it is merged: records of the farm, not held,
    /// signed by their authors; a batch past [`BATCH_MAX`] is refused unread, and the rest of
    /// one after [`FORGED_MAX`] bad signatures.
    #[test]
    fn batches_are_screened_and_bounded() {
        let [f, x] = <[Identity; 2]>::try_from(ids(2)).unwrap();
        let farm = Farm::new(&f);
        let held = farm.recs.hashes();
        let good = Record::sign(&f, farm.recs.farm, farm.recs.heads(), Body::Left);
        let mut forged = Record::sign(&x, farm.recs.farm, Vec::new(), Body::Left);
        forged.unsigned.author = f.public();
        let mut batch = farm.recs.records.clone();
        batch.extend([good.clone(), good.clone(), forged.clone()]);
        let s = screen(farm.recs.farm, &held, &batch);
        assert_eq!(s.fresh.len(), 1, "held and repeated records are left out");
        assert_eq!(s.fresh[0].1, good);
        assert_eq!((s.merged.refused, s.merged.forged), (1, 1));
        let mut batch = vec![forged.clone(); FORGED_MAX];
        for (i, r) in batch.iter_mut().enumerate() {
            r.unsigned.at = i as u64;
        }
        batch.push(good.clone());
        batch.push(good.clone());
        let s = screen(farm.recs.farm, &held, &batch);
        assert!(s.fresh.is_empty());
        assert_eq!(
            (s.merged.refused, s.merged.forged),
            (FORGED_MAX + 2, FORGED_MAX)
        );
        let s = screen(farm.recs.farm, &held, &vec![good; BATCH_MAX + 1]);
        assert!(s.fresh.is_empty());
        assert_eq!((s.merged.refused, s.merged.forged), (BATCH_MAX + 1, 0));
    }

    /// A member that made its key to have another's fingerprint, and took its name, can still be
    /// named, to be removed: by more digits of its code, which the error says.
    #[test]
    fn members_with_the_same_code_are_told_apart() {
        let key = |i: u32| {
            let mut k = [0u8; 32];
            k[..4].copy_from_slice(&i.to_le_bytes());
            k
        };
        let mut seen = HashMap::new();
        let (a, b) = (0u32..)
            .find_map(|i| Some((key(seen.insert(fingerprint(&key(i)), i)?), key(i))))
            .unwrap();
        let mut v = View::default();
        for k in [a, b] {
            let m = Member {
                key: k,
                role: Role::Worker,
                how: None,
                admitted_by: None,
                since: 0,
                name: Some("desk".into()),
                ephemeral: false,
            };
            v.members.insert(k, m);
        }
        for said in ["desk", &fingerprint(&a)] {
            let e = v.find(said).unwrap_err();
            assert!(e.contains("2 members are called"), "{e}");
            assert!(
                e.contains(&long_code(&a)) && e.contains(&long_code(&b)),
                "{e}"
            );
        }
        assert_eq!(v.find(&long_code(&a)).unwrap().key, a);
        assert_eq!(v.find(&long_code(&b)).unwrap().key, b);
    }

    #[test]
    fn names_tokens_networks_and_leaving() {
        let [f, a, t] = <[Identity; 3]>::try_from(ids(3)).unwrap();
        let mut farm = Farm::new(&f);
        farm.add(&f, &a, Role::Worker);
        farm.recs.add_own(
            &a,
            Body::Name {
                name: "desk".into(),
            },
        );
        // Only a machine names itself: f can't rename a.
        let fake_name = Record::sign(
            &f,
            farm.recs.farm,
            farm.recs.heads(),
            Body::Name { name: "x".into() },
        );
        farm.recs.merge(&[fake_name]);
        assert_eq!(
            farm.view().members[&a.public()].name.as_deref(),
            Some("desk")
        );
        assert_eq!(farm.view().members[&f.public()].name.as_deref(), Some("x"));
        assert_eq!(farm.view().find("DESK").unwrap().key, a.public());
        // Networks: admins only.
        farm.recs.add_own(
            &a,
            Body::Network {
                id: "n1".into(),
                private: true,
            },
        );
        assert!(farm.view().networks.is_empty());
        farm.recs.add_own(
            &f,
            Body::Network {
                id: "n1".into(),
                private: true,
            },
        );
        assert_eq!(farm.view().networks.get("n1"), Some(&true));
        // Tokens: a member by a revoked token is not admitted afterwards.
        let id = [7u8; 16];
        farm.recs.add_own(
            &f,
            Body::Token {
                id,
                hash: [1; 32],
                ephemeral: true,
                expires: None,
            },
        );
        farm.recs.add_own(&f, Body::TokenRevoke { id });
        farm.recs.add_own(
            &f,
            Body::Member {
                key: t.public(),
                role: Role::Worker,
                how: How::Token(id),
            },
        );
        assert!(!farm.view().is_member(&t.public()));
        // Leaving.
        farm.recs.add_own(&a, Body::Left);
        assert!(!farm.view().is_member(&a.public()));
    }

    #[test]
    fn a_record_sent_twice_in_one_batch_is_kept_once() {
        let [f, a] = <[Identity; 2]>::try_from(ids(2)).unwrap();
        let farm = Farm::new(&f);
        let r = Record::sign(
            &f,
            farm.recs.farm,
            farm.recs.heads(),
            Body::Member {
                key: a.public(),
                role: Role::Worker,
                how: How::Code,
            },
        );
        let mut mine = farm.recs.clone();
        let before = mine.records.len();
        assert_eq!(mine.merge(&[r.clone(), r.clone(), r]), 1);
        assert_eq!(mine.records.len(), before + 1);
    }

    fn name(by: &Identity, recs: &mut Records, n: usize) {
        for i in 0..n {
            recs.add_own(
                by,
                Body::Name {
                    name: format!("n{i}"),
                },
            );
        }
    }

    /// A record over [`RECORD_MAX`] bytes is refused, and its signer is told before signing;
    /// past [`TOTAL_BYTES_MAX`] (here a smaller cap) only removals are taken.
    #[test]
    fn records_over_their_byte_caps_are_refused() {
        let [f, a] = <[Identity; 2]>::try_from(ids(2)).unwrap();
        let mut farm = Farm::new(&f);
        farm.add(&f, &a, Role::Admin);
        let long = Body::Name {
            name: "n".repeat(RECORD_MAX),
        };
        let why = farm.recs.over_cap(&a.public(), true, &long).unwrap();
        assert!(why.contains("shorter name"), "{why}");
        assert!(
            farm.recs
                .over_cap(&a.public(), true, &Body::Name { name: "a".into() })
                .is_none()
        );
        let huge = Record::sign(&a, farm.recs.farm, farm.recs.heads(), long);
        let mut r = farm.recs.clone();
        assert_eq!(
            r.merge_counted(&[huge]),
            Merged {
                added: 0,
                refused: 1,
                forged: 0
            }
        );
        // Bytes in all: the farm as it is, then one more name is past the cap.
        let held: usize = farm.recs.records.iter().map(encoded_len).sum();
        let caps = Caps {
            bytes: held + 10,
            ..Caps::FARM
        };
        let more = Record::sign(
            &a,
            farm.recs.farm,
            farm.recs.heads(),
            Body::Name {
                name: "more".into(),
            },
        );
        let mut r = farm.recs.clone();
        assert_eq!(r.merge_within(&[more], caps).refused, 1);
        let why = farm
            .recs
            .over(&a.public(), true, &Body::Name { name: "b".into() }, caps)
            .unwrap();
        assert!(why.contains("only removals"), "{why}");
        let rm = Record::sign(
            &a,
            farm.recs.farm,
            farm.recs.heads(),
            Body::Remove { key: f.public() },
        );
        assert_eq!(r.merge_within(&[rm], caps).added, 1);
    }

    #[test]
    fn records_past_the_caps_or_by_strangers_are_refused() {
        let [f, a, x] = <[Identity; 3]>::try_from(ids(3)).unwrap();
        let mut farm = Farm::new(&f);
        farm.add(&f, &a, Role::Admin);
        name(&a, &mut farm.recs, 6);
        // A key never in the farm signs a record of it: refused.
        let stray = Record::sign(
            &x,
            farm.recs.farm,
            farm.recs.heads(),
            Body::Name {
                name: "stray".into(),
            },
        );
        let mut all = farm.recs.records.clone();
        all.push(stray);
        let empty = || Records {
            farm: farm.recs.farm,
            records: Vec::new(),
        };
        let mut r = empty();
        let m = r.merge_within(
            &all,
            Caps {
                signer: 100,
                total: 100,
                bytes: TOTAL_BYTES_MAX,
                ..Caps::FARM
            },
        );
        assert_eq!((m.added, m.refused), (9, 1));
        // Per signer: a's six names, four taken (the founder's three records are within).
        let mut r = empty();
        let m = r.merge_within(
            &farm.recs.records,
            Caps {
                signer: 4,
                total: 100,
                bytes: TOTAL_BYTES_MAX,
                ..Caps::FARM
            },
        );
        assert_eq!((m.added, m.refused), (7, 2));
        // In all: five taken, then a removal still is.
        let mut r = empty();
        let caps = Caps {
            signer: 100,
            total: 5,
            bytes: TOTAL_BYTES_MAX,
            ..Caps::FARM
        };
        assert_eq!(r.merge_within(&farm.recs.records, caps).added, 5);
        let rm = farm.remove(&f, &a);
        assert_eq!(r.merge_within(&[rm], caps).added, 1);
        // The signer is told why it can't sign more.
        let why = farm
            .recs
            .over(
                &a.public(),
                true,
                &Body::Name { name: "z".into() },
                Caps {
                    signer: 6,
                    total: 100,
                    bytes: TOTAL_BYTES_MAX,
                    ..Caps::FARM
                },
            )
            .unwrap();
        assert!(why.contains("6 records signed by this machine"), "{why}");
        let why = farm
            .recs
            .over(
                &f.public(),
                true,
                &Body::Name { name: "z".into() },
                Caps {
                    signer: 100,
                    total: 10,
                    bytes: TOTAL_BYTES_MAX,
                    ..Caps::FARM
                },
            )
            .unwrap();
        assert!(why.contains("only removals"), "{why}");
        assert!(
            farm.recs
                .over(
                    &f.public(),
                    true,
                    &Body::Remove { key: x.public() },
                    Caps {
                        signer: 100,
                        total: 10,
                        bytes: TOTAL_BYTES_MAX,
                        ..Caps::FARM
                    }
                )
                .is_none()
        );
    }

    /// Why no record is compacted: a record a later one replaces comes back into effect when a
    /// removal arrives later that voids the later one; and every record is a parent hash its
    /// descendants were signed over, so without it they can't be ordered. Replay without the
    /// replaced record gives another farm.
    #[test]
    fn a_replaced_record_can_come_back_into_effect() {
        let [f, a] = <[Identity; 2]>::try_from(ids(2)).unwrap();
        let mut farm = Farm::new(&f);
        farm.add(&f, &a, Role::Admin);
        let older = farm.recs.add_own(
            &f,
            Body::Network {
                id: "n1".into(),
                private: true,
            },
        );
        // a sees the older marking, not the newer one, and removes f.
        let mut seen_by_a = farm.recs.clone();
        let rm = seen_by_a.add_own(&a, Body::Remove { key: f.public() });
        farm.recs.add_own(
            &f,
            Body::Network {
                id: "n1".into(),
                private: false,
            },
        );
        assert_eq!(farm.view().networks.get("n1"), Some(&false));
        let without_older = |recs: &Records| Records {
            farm: recs.farm,
            records: recs
                .records
                .iter()
                .filter(|r| r.hash() != older.hash())
                .cloned()
                .collect(),
        };
        // Until the removal arrives, dropping the older marking changes nothing in effect but
        // leaves the newer one unordered.
        assert_eq!(without_older(&farm.recs).view().networks.get("n1"), None);
        farm.recs.merge(&[rm]);
        let v = farm.view();
        assert!(!v.is_member(&f.public()));
        assert_eq!(
            v.networks.get("n1"),
            Some(&true),
            "the older marking is back"
        );
        assert_ne!(without_older(&farm.recs).view(), v);
    }

    #[test]
    fn digest_ignores_order() {
        let [f, a] = <[Identity; 2]>::try_from(ids(2)).unwrap();
        let mut farm = Farm::new(&f);
        farm.add(&f, &a, Role::Worker);
        let mut other = farm.recs.clone();
        other.records.reverse();
        assert_eq!(farm.recs.digest(), other.digest());
    }
}
