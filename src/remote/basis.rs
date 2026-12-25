//! What of a blob a receiver holds already, worked out by the sender from its own copies:
//! ranges that are ranges of blobs the receiver holds ([`Span`]s: an rlib's metadata member
//! that is the rmeta the receiver has, an archive member unchanged since the version the
//! receiver has), and that earlier version, to send the rest against ([`Delta`]).
//!
//! A blob a client only names is, to the peer, one it lacks: the client's job reads it, and goes
//! against it either way, only once the client proved it holds it ([`Prover`]) or sent it. A
//! proof is keyed by both machines' node ids, and only a machine with the blob's bytes can
//! give it.

use crate::Digest;
use crate::mark::Mark;
use crate::remote::archive::{self, Member};
use crate::remote::proto::NodeId;
use crate::remote::xfer::{Bases, Delta, Plan, Span};
use crate::store::Store;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Archives of more members than this are sent without member [`Span`]s.
const MEMBERS_MAX: usize = 4096;

/// How far into an rlib's metadata member its rmeta is looked for.
const RMETA_WITHIN: u64 = 64 << 10;

/// The bytes of an rmeta's start that find it in a metadata member.
const NEEDLE: usize = 64;

/// The first bytes of every rmeta.
const RMETA_MAGIC: &[u8] = b"rust";

/// Held rmetas by their first [`NEEDLE`] bytes: each one's digest and size.
type Rmetas = HashMap<[u8; NEEDLE], Vec<(Digest, u64)>>;

/// The held rmetas that start with given bytes, each a digest and size.
pub type Held<'a> = &'a dyn Fn(&[u8; NEEDLE]) -> Vec<(Digest, u64)>;

/// What proves to another machine that this one holds a blob ([`Prover`]).
pub type Proof = [u8; 16];

/// The proofs machine `prover` gives machine `holder` of the blobs it holds: each blob's
/// [`Mark`], which only its bytes give, hashed by BLAKE3 keyed by both node ids.
pub struct Prover([u8; 32]);

impl Prover {
    pub fn new(prover: &NodeId, holder: &NodeId) -> Prover {
        let ids = [*prover, *holder].concat();
        Prover(blake3::derive_key("mmrc 2026-12 blob proof", &ids))
    }

    /// The proof of the blob whose mark is `m`.
    pub fn proof(&self, m: &Mark) -> Proof {
        let mut p = Proof::default();
        p.copy_from_slice(&blake3::keyed_hash(&self.0, m).as_bytes()[..16]);
        p
    }
}

/// Most threads that read blobs for their marks at once ([`marks_of`]).
const MARK_THREADS: usize = 8;

/// The marks of the blobs `ds`: those remembered ([`crate::mark::known`]), and of the rest, read
/// through `open` on a few threads, those whose bytes are the blob's.
pub fn marks_of<R: Read>(
    ds: &[Digest],
    open: &(dyn Fn(&Digest) -> io::Result<R> + Sync),
) -> HashMap<Digest, Mark> {
    let mut found = HashMap::with_capacity(ds.len());
    let mut unknown: Vec<Digest> = Vec::new();
    for d in ds {
        match crate::mark::known(d) {
            Some(m) => drop(found.insert(*d, m)),
            None => unknown.push(*d),
        }
    }
    unknown.sort_unstable();
    unknown.dedup();
    let next = AtomicUsize::new(0);
    let work = || {
        let mut got = Vec::new();
        while let Some(d) = unknown.get(next.fetch_add(1, Ordering::Relaxed)) {
            let mut h = blake3::Hasher::new();
            let read = open(d).and_then(|mut r| crate::store::hash_into(&mut r, &mut h, None));
            let (got_d, m) = crate::mark::both(h.finalize_xof());
            if read.is_ok() && got_d == *d {
                got.push((*d, m));
            }
        }
        got
    };
    let threads = std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .min(MARK_THREADS)
        .min(unknown.len());
    std::thread::scope(|s| {
        let others: Vec<_> = (1..threads).map(|_| s.spawn(work)).collect();
        found.extend(work());
        for o in others {
            found.extend(o.join().unwrap_or_default());
        }
    });
    found
}

/// Of `claims` (each a blob and the proof machine `prover` gave of it), the blobs `store` has
/// whose proof holds: those `prover` holds too. To this machine, `holder`, the rest are blobs
/// `prover` named and no more.
pub fn proven(
    store: &Store,
    prover: &NodeId,
    holder: &NodeId,
    claims: impl IntoIterator<Item = (Digest, Proof)>,
) -> HashSet<Digest> {
    let claims: Vec<(Digest, Proof)> = (claims.into_iter())
        .filter(|(d, _)| store.has_blob(d))
        .collect();
    let ds: Vec<Digest> = claims.iter().map(|(d, _)| *d).collect();
    let marks = marks_of(&ds, &|d| store.open_blob(d));
    let by = Prover::new(prover, holder);
    (claims.into_iter())
        .filter(|(d, p)| marks.get(d).is_some_and(|m| by.proof(m) == *p))
        .map(|(d, _)| d)
        .collect()
}

/// Bases for sending `list` (each a digest and the offset it goes from) out of `stores`, to a
/// receiver that holds the blobs `held`, the blobs of `list` sent whole before each one, and
/// the second of each pair of `earlier` (an earlier version of the first).
pub struct StoreBases<'a> {
    stores: Vec<&'a Store>,
    list: &'a [(Digest, u64)],
    earlier: &'a [(Digest, Digest)],
    /// The files the blobs of `list` are read from, when not from `stores`.
    files: Option<&'a [PathBuf]>,
    /// The blobs of `list` that are sent, if not all of them ([`StoreBases::only`]).
    only: Option<&'a HashSet<Digest>>,
    /// The rmetas the receiver holds, by their first bytes, and how many blobs of `list` have been looked at.
    rmetas: RefCell<(Rmetas, usize)>,
}

impl<'a> StoreBases<'a> {
    pub fn new(
        stores: Vec<&'a Store>,
        list: &'a [(Digest, u64)],
        held: &'a [Digest],
        earlier: &'a [(Digest, Digest)],
    ) -> Self {
        let b = StoreBases {
            stores,
            list,
            earlier,
            files: None,
            only: None,
            rmetas: RefCell::default(),
        };
        for d in held {
            b.index(d, b.open(d));
        }
        b
    }

    /// Bases for sending `list` read from `files` (one per blob of `list`), to a receiver as
    /// for [`StoreBases::new`]: the bases are read from `stores`.
    pub fn from_files(
        stores: Vec<&'a Store>,
        list: &'a [(Digest, u64)],
        files: &'a [PathBuf],
        held: &'a [Digest],
        earlier: &'a [(Digest, Digest)],
    ) -> Self {
        let mut b = StoreBases::new(stores, list, held, earlier);
        b.files = Some(files);
        b
    }

    /// The receiver also holds the rmetas `held`, each in the file here it is paired with. One
    /// whose file changed since names bytes that match no digest: it is not gone against.
    pub fn holding_files(self, held: &[(Digest, PathBuf)]) -> Self {
        for (d, f) in held {
            self.index(d, File::open(f).ok());
        }
        self
    }

    /// Only the blobs of `list` in `only` are sent: the others go as missing.
    pub fn only(mut self, only: &'a HashSet<Digest>) -> Self {
        self.only = Some(only);
        self
    }

    fn open(&self, d: &Digest) -> Option<File> {
        let s = self.stores.iter().find(|s| s.has_blob(d))?;
        let mut r = s.open_blob(d).ok()?;
        r.plain_file()?.try_clone().ok()
    }

    /// The `i`th blob of the list being sent.
    fn open_sent(&self, i: usize) -> Option<File> {
        if (self.only).is_some_and(|o| self.list.get(i).is_none_or(|(d, _)| !o.contains(d))) {
            return None;
        }
        match self.files {
            Some(files) => File::open(files.get(i)?).ok(),
            None => self.open(&self.list.get(i)?.0),
        }
    }

    /// Adds blob `d` (its bytes in `file`) to the held rmetas when it is one.
    fn index(&self, d: &Digest, file: Option<File>) {
        let Some(mut f) = file else { return };
        let mut needle = [0u8; NEEDLE];
        let Ok(size) = f.metadata().map(|m| m.len()) else {
            return;
        };
        if f.read_exact(&mut needle).is_ok() && needle.starts_with(RMETA_MAGIC) {
            let mut r = self.rmetas.borrow_mut();
            let at = r.0.entry(needle).or_default();
            if !at.iter().any(|(x, _)| x == d) {
                at.push((*d, size));
            }
        }
    }
}

impl Bases for StoreBases<'_> {
    fn plan(&self, i: usize, level: i8) -> Plan {
        let Some(&(d, _)) = self.list.get(i) else {
            return Plan::default();
        };
        let done = self.rmetas.borrow().1;
        for (j, (x, from)) in self.list.iter().enumerate().take(i).skip(done) {
            if *from == 0 {
                self.index(x, self.open_sent(j));
            }
        }
        self.rmetas.borrow_mut().1 = done.max(i);
        let earlier = (level > 0)
            .then(|| self.earlier.iter().find(|(b, e)| *b == d && *e != d))
            .flatten()
            .and_then(|(_, e)| Some((*e, self.open(e)?)));
        let Some(file) = self.open_sent(i) else {
            return Plan::default();
        };
        let rmetas = self.rmetas.borrow();
        let held = |n: &[u8; NEEDLE]| -> Vec<(Digest, u64)> {
            let all = rmetas.0.get(n).map(Vec::as_slice).unwrap_or_default();
            all.iter().filter(|(x, _)| *x != d).copied().collect()
        };
        plan_for(file, &held, earlier).unwrap_or_default()
    }

    fn read(&self, d: &Digest, at: u64, len: u64) -> io::Result<Vec<u8>> {
        let s = (self.stores.iter())
            .find(|s| s.has_blob(d))
            .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
        let mut r = s.open_blob(d)?;
        r.skip(at)?;
        let mut out = Vec::with_capacity(len as usize);
        r.take(len).read_to_end(&mut out)?;
        Ok(out)
    }
}

/// The plan for the blob in `file`: its members that are `earlier`'s unchanged (same name,
/// same bytes), its metadata member's rmeta when `held` names it, and `earlier` to send the
/// rest against, mapped member by member.
pub fn plan_for(
    mut file: File,
    held: Held<'_>,
    earlier: Option<(Digest, File)>,
) -> io::Result<Plan> {
    let len = file.metadata()?.len();
    let delta = |len: u64, moves| {
        earlier.as_ref().map(|(e, _)| Delta {
            base: *e,
            len,
            moves,
        })
    };
    let members = match archive::members(&mut file, len) {
        Ok(m) if m.len() <= MEMBERS_MAX => m,
        _ => {
            let base_len = match &earlier {
                Some((_, f)) => f.metadata()?.len(),
                None => 0,
            };
            return Ok(Plan {
                spans: Vec::new(),
                delta: delta(base_len, Vec::new()),
            });
        }
    };
    let mut old: Vec<Member> = Vec::new();
    let mut old_len = 0;
    let mut old_file = None;
    if let Some((_, f)) = &earlier {
        let mut f = f.try_clone()?;
        old_len = f.metadata()?.len();
        if let Ok(m) = archive::members(&mut f, old_len)
            && m.len() <= MEMBERS_MAX
        {
            old = m;
        }
        old_file = Some(f);
    }
    let mut spans = Vec::new();
    let mut moves = Vec::new();
    for m in &members {
        let same = old.iter().find(|o| o.name == m.name);
        if let (Some(o), Some(of), Some((e, _))) = (same, old_file.as_mut(), &earlier) {
            moves.push((m.offset, o.offset, m.size));
            if o.size == m.size
                && m.size > 0
                && hash_range(&mut file, m.offset, m.size)? == hash_range(of, o.offset, o.size)?
            {
                spans.push(Span {
                    at: m.offset,
                    len: m.size,
                    base: *e,
                    base_at: o.offset,
                });
                continue;
            }
        }
        if m.name.ends_with(".rmeta")
            && let Some(s) = rmeta_within(&mut file, m, held)?
        {
            spans.push(s);
        }
    }
    spans.sort_by_key(|s| s.at);
    Ok(Plan {
        spans,
        delta: delta(old_len, moves),
    })
}

/// The span of member `m` of `file` that is a held rmeta (by `held`, as for [`plan_for`]):
/// found by its first bytes near the member's start and checked against its digest.
fn rmeta_within(file: &mut File, m: &Member, held: Held<'_>) -> io::Result<Option<Span>> {
    let look = m.size.min(RMETA_WITHIN + NEEDLE as u64);
    let mut head = vec![0u8; look as usize];
    file.seek(SeekFrom::Start(m.offset))?;
    file.read_exact(&mut head)?;
    for pos in memchr::memmem::find_iter(&head, RMETA_MAGIC) {
        let Some(needle) = head.get(pos..pos + NEEDLE) else {
            break;
        };
        let needle: &[u8; NEEDLE] = needle.try_into().expect("NEEDLE bytes");
        for (h, size) in held(needle) {
            let at = m.offset + pos as u64;
            if pos as u64 + size <= m.size && hash_range(file, at, size)? == h {
                return Ok(Some(Span {
                    at,
                    len: size,
                    base: h,
                    base_at: 0,
                }));
            }
        }
    }
    Ok(None)
}

/// The BLAKE3 digest of `len` bytes of `f` from `at`.
fn hash_range(f: &mut File, at: u64, len: u64) -> io::Result<Digest> {
    f.seek(SeekFrom::Start(at))?;
    let mut h = blake3::Hasher::new();
    let n = io::copy(&mut Read::take(&mut *f, len), &mut h)?;
    if n != len {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok(*h.finalize().as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn random(n: usize) -> Vec<u8> {
        let mut v = vec![0u8; n];
        getrandom::getrandom(&mut v).unwrap();
        v
    }

    fn digest(b: &[u8]) -> Digest {
        *blake3::hash(b).as_bytes()
    }

    /// A GNU archive of `members` (short names), each at an even offset.
    fn archive(members: &[(&str, &[u8])]) -> Vec<u8> {
        let mut a = b"!<arch>\n".to_vec();
        for (name, data) in members {
            let h = format!(
                "{:<16}{:<12}{:<6}{:<6}{:<8}{:<10}`\n",
                format!("{name}/"),
                0,
                0,
                0,
                644,
                data.len()
            );
            a.extend(h.as_bytes());
            a.extend(data.iter());
            if a.len() % 2 == 1 {
                a.push(b'\n');
            }
        }
        a
    }

    fn file(dir: &Path, b: &[u8]) -> File {
        let p = dir.join(crate::hashcache::hex(&digest(b)));
        std::fs::write(&p, b).unwrap();
        File::open(p).unwrap()
    }

    /// The held rmetas `rs`, as [`plan_for`] takes them.
    fn held(rs: &[&[u8]]) -> impl Fn(&[u8; NEEDLE]) -> Vec<(Digest, u64)> {
        let rs: Vec<Vec<u8>> = rs.iter().map(|r| r.to_vec()).collect();
        move |n| {
            (rs.iter())
                .filter(|r| r.starts_with(n))
                .map(|r| (digest(r), r.len() as u64))
                .collect()
        }
    }

    /// A proof needs the blob's bytes and is keyed by both machines, one way: a holder takes
    /// only the proofs of blobs it has that hold, whether the marks are remembered or read.
    #[test]
    fn proofs_need_the_bytes_and_both_machines() {
        let td = tempfile::tempdir().unwrap();
        let store = Store::open(&td.path().join("s"), u64::MAX).unwrap();
        let (a, b) = (random(300 << 10), random(1000));
        for x in [&a, &b] {
            let mut w = store.blob_writer(digest(x)).unwrap();
            w.write(x).unwrap();
            w.finish().unwrap();
        }
        let (me, them) = ([1; 16], [2; 16]);
        let mark = |x: &[u8]| {
            let ds = [digest(x)];
            marks_of(&ds, &|_| Ok(io::Cursor::new(x.to_vec())))[&ds[0]]
        };
        let p = |prover, holder, x: &[u8]| Prover::new(prover, holder).proof(&mark(x));
        let pa = p(&me, &them, &a);
        assert_ne!(pa[..], digest(&a)[..16], "not the digest");
        assert_ne!(pa, p(&them, &me, &a), "one way");
        assert_ne!(pa, p(&me, &[3; 16], &a), "to one machine");
        let missing = random(10);
        let other = marks_of(&[digest(&missing)], &|_| Ok(io::Cursor::new(b.clone())));
        assert!(other.is_empty(), "other bytes prove nothing");
        // What the digest alone gives.
        let named = Prover::new(&me, &them).proof(&digest(&b));
        let claims = [
            (digest(&a), pa),
            (digest(&b), named),
            (digest(&missing), p(&me, &them, &missing)),
        ];
        for _ in 0..2 {
            assert_eq!(
                proven(&store, &me, &them, claims),
                HashSet::from([digest(&a)])
            );
            assert!(proven(&store, &me, &[3; 16], claims).is_empty());
            crate::mark::forget_all();
        }
    }

    /// An rlib whose metadata member wraps an rmeta the receiver holds, and whose other
    /// members are its earlier version's, one unchanged and one not: the rmeta and the
    /// unchanged member go as spans, and the rest is mapped member by member against the
    /// earlier version.
    #[test]
    fn rmeta_and_unchanged_members_are_spans() {
        let td = tempfile::tempdir().unwrap();
        let rmeta = [b"rust\0\0\0\x09".to_vec(), random(200 << 10)].concat();
        let old_rmeta = [b"rust\0\0\0\x09".to_vec(), random(200 << 10)].concat();
        let wrap = |r: &[u8]| [b"rust".to_vec(), random(300), r.to_vec(), random(51)].concat();
        let (a, b_old, b_new) = (random(100 << 10), random(50 << 10), random(50 << 10));
        let old = archive(&[
            ("lib.rmeta", &wrap(&old_rmeta)),
            ("a.o", &a),
            ("b.o", &b_old),
        ]);
        let new = archive(&[("lib.rmeta", &wrap(&rmeta)), ("a.o", &a), ("b.o", &b_new)]);
        let members =
            |b: &[u8]| archive::members(&mut io::Cursor::new(b.to_vec()), b.len() as u64).unwrap();
        let (om, nm) = (members(&old), members(&new));
        let plan = plan_for(
            file(td.path(), &new),
            &held(&[&old_rmeta, &rmeta]),
            Some((digest(&old), file(td.path(), &old))),
        )
        .unwrap();
        assert_eq!(
            plan.spans,
            vec![
                Span {
                    at: nm[0].offset + 304,
                    len: rmeta.len() as u64,
                    base: digest(&rmeta),
                    base_at: 0,
                },
                Span {
                    at: nm[1].offset,
                    len: a.len() as u64,
                    base: digest(&old),
                    base_at: om[1].offset,
                },
            ]
        );
        let delta = plan.delta.unwrap();
        assert_eq!(delta.base, digest(&old));
        assert_eq!(delta.len, old.len() as u64);
        assert_eq!(delta.moves.len(), 3);
        assert_eq!(delta.moves[2], (nm[2].offset, om[2].offset, nm[2].size));

        // No earlier version and no rmeta held: nothing.
        let plan = plan_for(file(td.path(), &new), &held(&[]), None).unwrap();
        assert_eq!(plan, Plan::default());
        // An rmeta held that the member does not hold: no span.
        let plan = plan_for(file(td.path(), &new), &held(&[&old_rmeta]), None).unwrap();
        assert!(plan.spans.is_empty());
    }
}
