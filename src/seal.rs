//! The sealed format of an encrypted store's files: XChaCha20-Poly1305 in the STREAM
//! construction (big-endian 32-bit counter, last-chunk flag), in chunks of [`CHUNK`] bytes.
//!
//! A sealed file is a header of [`HEADER`] bytes ([`MAGIC`], the key's id, a random 19-byte
//! nonce prefix), then each full chunk of the plaintext followed by its 16-byte tag, then the
//! last chunk (the remaining 0 to `CHUNK - 1` bytes, possibly none) and its tag. Every chunk's
//! associated data is the file's [`Kind`]; the last chunk's is the kind and the digest the file
//! is named for. A file cut short (at a chunk boundary or not), extended, changed, or moved to
//! another name or kind fails to open. The sealed length follows from the plaintext's
//! ([`sealed_len`], [`plain_len`]), so a store reads plaintext sizes from file sizes.

use crate::Digest;
use chacha20poly1305::aead::stream::{DecryptorBE32, NewStream, StreamBE32, StreamPrimitive};
use chacha20poly1305::{KeyInit, XChaCha20Poly1305};
use std::io::{self, Read, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

/// Plaintext bytes per chunk.
pub const CHUNK: usize = 1 << 20;
/// Bytes of a chunk's tag.
const TAG: usize = 16;
/// First bytes of every sealed file.
pub const MAGIC: [u8; 8] = *b"mmrcseal";
/// Bytes of a key id.
const KEY_ID: usize = 8;
/// Bytes of the nonce prefix (the 24-byte XChaCha nonce less STREAM's 5).
const NONCE_PREFIX: usize = 19;
/// Bytes before the first chunk.
pub const HEADER: usize = MAGIC.len() + KEY_ID + NONCE_PREFIX;

/// What a sealed file holds: its chunks are bound to it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    Blob = 1,
    Entry = 2,
    Manifest = 3,
}

/// A cache key: 32 secret bytes and the XChaCha20-Poly1305 cipher made from them.
#[derive(Clone)]
pub struct SealKey {
    aead: XChaCha20Poly1305,
    id: [u8; KEY_ID],
}

impl std::fmt::Debug for SealKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "SealKey({})", crate::net::identity::hex(&self.id))
    }
}

impl SealKey {
    /// The key of these 32 bytes.
    pub fn from_bytes(secret: &[u8; 32]) -> SealKey {
        let derived = blake3::derive_key("mmrc cache key id", secret);
        let mut id = [0u8; KEY_ID];
        id.copy_from_slice(&derived[..KEY_ID]);
        SealKey {
            aead: XChaCha20Poly1305::new(secret.into()),
            id,
        }
    }

    /// 32 fresh random bytes for a key.
    pub fn generate() -> [u8; 32] {
        let mut secret = [0u8; 32];
        getrandom::getrandom(&mut secret).expect("the OS random source");
        secret
    }

    /// The key's id, written in every file it seals (not secret).
    pub fn id(&self) -> [u8; KEY_ID] {
        self.id
    }
}

/// Bytes of the sealed file of `plain` bytes of plaintext.
pub fn sealed_len(plain: u64) -> u64 {
    HEADER as u64 + plain + TAG as u64 * (plain / CHUNK as u64 + 1)
}

/// Bytes of plaintext in a sealed file of `sealed` bytes; `None` for a length no sealed file
/// has.
pub fn plain_len(sealed: u64) -> Option<u64> {
    let body = sealed.checked_sub(HEADER as u64)?;
    let step = (CHUNK + TAG) as u64;
    let rem = (body % step).checked_sub(TAG as u64)?;
    Some(body / step * CHUNK as u64 + rem)
}

/// The associated data of a last chunk: the kind and the name.
fn last_aad(kind: Kind, name: &Digest) -> [u8; 33] {
    let mut aad = [0u8; 33];
    aad[0] = kind as u8;
    aad[1..].copy_from_slice(name);
    aad
}

fn sealing_failed() -> io::Error {
    io::Error::other("sealing failed")
}

/// A file sealed by another key (the key was replaced): it can never be opened.
#[derive(Debug)]
pub struct OtherKey;

impl std::fmt::Display for OtherKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("sealed by another key")
    }
}

impl std::error::Error for OtherKey {}

/// Whether `e` says a file was sealed by another key.
pub fn is_other_key(e: &io::Error) -> bool {
    e.get_ref().is_some_and(|i| i.is::<OtherKey>())
}

fn damaged(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("sealed file {what}"))
}

/// Writes plaintext sealed to `out`, a chunk at a time: [`Sealer::write`] the plaintext, then
/// [`Sealer::finish`] with the digest the file is named for.
pub struct Sealer<W: Write> {
    out: W,
    enc: StreamBE32<XChaCha20Poly1305>,
    /// The STREAM counter of the next chunk.
    pos: u32,
    kind: Kind,
    /// The chunk being filled (room for its tag too).
    buf: Vec<u8>,
    plain: u64,
}

impl<W: Write> std::fmt::Debug for Sealer<W> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Sealer")
            .field("kind", &self.kind)
            .field("plain", &self.plain)
            .finish_non_exhaustive()
    }
}

impl<W: Write> Sealer<W> {
    /// Start a sealed file of `kind` on `out`: writes the header.
    pub fn new(key: &SealKey, kind: Kind, mut out: W) -> io::Result<Sealer<W>> {
        let mut nonce = [0u8; NONCE_PREFIX];
        getrandom::getrandom(&mut nonce).map_err(|e| io::Error::other(e.to_string()))?;
        out.write_all(&MAGIC)?;
        out.write_all(&key.id)?;
        out.write_all(&nonce)?;
        Ok(Sealer {
            out,
            enc: StreamBE32::from_aead(key.aead.clone(), (&nonce).into()),
            pos: 0,
            kind,
            buf: Vec::with_capacity(CHUNK + TAG),
            plain: 0,
        })
    }

    /// Go on sealing a file of `kind` cut short after `chunks` full chunks: reads its header
    /// and those chunks from `file`, checking each and passing its plaintext to `each`, and
    /// leaves `file` after them for the next chunk. The file gets a fresh nonce, its chunks
    /// sealed again in place: what comes next may differ from what was cut off, and two
    /// plaintexts must never share a nonce. A file of another key, damaged, or shorter
    /// than that is an error.
    pub fn resume(
        key: &SealKey,
        kind: Kind,
        mut file: W,
        chunks: u64,
        each: &mut dyn FnMut(&[u8]),
    ) -> io::Result<Sealer<W>>
    where
        W: Read + io::Seek,
    {
        let mut header = [0u8; HEADER];
        if read_full(&mut file, &mut header)? < HEADER {
            return Err(damaged("cut short"));
        }
        if header[..MAGIC.len()] != MAGIC {
            return Err(damaged("of an unknown format"));
        }
        if header[MAGIC.len()..MAGIC.len() + KEY_ID] != key.id {
            return Err(io::Error::new(io::ErrorKind::InvalidData, OtherKey));
        }
        let nonce: [u8; NONCE_PREFIX] = header[MAGIC.len() + KEY_ID..].try_into().unwrap();
        let old = StreamBE32::from_aead(key.aead.clone(), (&nonce).into());
        let mut fresh = [0u8; NONCE_PREFIX];
        getrandom::getrandom(&mut fresh).map_err(|e| io::Error::other(e.to_string()))?;
        let enc = StreamBE32::from_aead(key.aead.clone(), (&fresh).into());
        file.seek(io::SeekFrom::Start((MAGIC.len() + KEY_ID) as u64))?;
        file.write_all(&fresh)?;
        let chunks = u32::try_from(chunks).map_err(|_| damaged("too long"))?;
        let mut buf = Vec::with_capacity(CHUNK + TAG);
        for pos in 0..chunks {
            buf.resize(CHUNK + TAG, 0);
            if read_full(&mut file, &mut buf)? < CHUNK + TAG {
                return Err(damaged("cut short"));
            }
            old.decrypt_in_place(pos, false, &[kind as u8], &mut buf)
                .map_err(|_| damaged("damaged"))?;
            each(&buf);
            enc.encrypt_in_place(pos, false, &[kind as u8], &mut buf)
                .map_err(|_| sealing_failed())?;
            file.seek(io::SeekFrom::Current(-((CHUNK + TAG) as i64)))?;
            file.write_all(&buf)?;
        }
        buf.clear();
        Ok(Sealer {
            out: file,
            enc,
            pos: chunks,
            kind,
            buf,
            plain: u64::from(chunks) * CHUNK as u64,
        })
    }

    /// Seal `data`, the next plaintext bytes.
    pub fn write(&mut self, mut data: &[u8]) -> io::Result<()> {
        while !data.is_empty() {
            let n = (CHUNK - self.buf.len()).min(data.len());
            self.buf.extend_from_slice(&data[..n]);
            data = &data[n..];
            self.plain += n as u64;
            // A full chunk is never the last one: the last holds less than a chunk.
            if self.buf.len() == CHUNK {
                self.enc
                    .encrypt_in_place(self.pos, false, &[self.kind as u8], &mut self.buf)
                    .map_err(|_| sealing_failed())?;
                self.pos = self.pos.checked_add(1).ok_or_else(sealing_failed)?;
                self.out.write_all(&self.buf)?;
                self.buf.clear();
            }
        }
        Ok(())
    }

    /// Seal the last chunk, bound to `name`. Returns the writer and the plaintext's length.
    pub fn finish(mut self, name: &Digest) -> io::Result<(W, u64)> {
        let aad = last_aad(self.kind, name);
        self.enc
            .encrypt_in_place(self.pos, true, &aad, &mut self.buf)
            .map_err(|_| sealing_failed())?;
        self.out.write_all(&self.buf)?;
        Ok((self.out, self.plain))
    }
}

/// Reads the plaintext of a sealed file: each chunk is checked before any of its bytes are
/// returned; a bad one is an `InvalidData` error.
pub struct Opener<R: Read> {
    inp: R,
    /// `None` once the last chunk is read.
    dec: Option<DecryptorBE32<XChaCha20Poly1305>>,
    kind: Kind,
    name: Digest,
    buf: Vec<u8>,
    pos: usize,
}

impl<R: Read> Opener<R> {
    /// Open the sealed file of `kind` named `name` on `inp`: reads the header. A file of
    /// another key is an error that [`is_other_key`] tells.
    pub fn new(key: &SealKey, kind: Kind, name: &Digest, mut inp: R) -> io::Result<Opener<R>> {
        let mut header = [0u8; HEADER];
        if read_full(&mut inp, &mut header)? < HEADER {
            return Err(damaged("cut short"));
        }
        if header[..MAGIC.len()] != MAGIC {
            return Err(damaged("of an unknown format"));
        }
        if header[MAGIC.len()..MAGIC.len() + KEY_ID] != key.id {
            return Err(io::Error::new(io::ErrorKind::InvalidData, OtherKey));
        }
        let nonce: [u8; NONCE_PREFIX] = header[MAGIC.len() + KEY_ID..].try_into().unwrap();
        Ok(Opener {
            inp,
            dec: Some(DecryptorBE32::from_aead(key.aead.clone(), (&nonce).into())),
            kind,
            name: *name,
            buf: Vec::with_capacity(CHUNK + TAG),
            pos: 0,
        })
    }

    /// Read and check the next chunk into `buf`.
    fn next_chunk(&mut self) -> io::Result<()> {
        self.buf.resize(CHUNK + TAG, 0);
        self.pos = 0;
        let n = read_full(&mut self.inp, &mut self.buf)?;
        self.buf.truncate(n);
        let Some(dec) = self.dec.as_mut() else {
            return Ok(());
        };
        // A full-size chunk is never the last one.
        if n == CHUNK + TAG {
            return dec
                .decrypt_next_in_place(&[self.kind as u8], &mut self.buf)
                .map_err(|_| damaged("damaged"));
        }
        let dec = self.dec.take().expect("checked above");
        let aad = last_aad(self.kind, &self.name);
        dec.decrypt_last_in_place(&aad, &mut self.buf)
            .map_err(|_| damaged("damaged or cut short"))?;
        let mut more = [0u8; 1];
        if self.inp.read(&mut more)? != 0 {
            return Err(damaged("too long"));
        }
        Ok(())
    }
}

impl<R: Read> Read for Opener<R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        while self.pos == self.buf.len() {
            if self.dec.is_none() {
                return Ok(0);
            }
            self.next_chunk()?;
        }
        let n = out.len().min(self.buf.len() - self.pos);
        out[..n].copy_from_slice(&self.buf[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

/// Fill `buf` from `r` as far as it goes; the bytes read (fewer only at the end).
fn read_full(r: &mut dyn Read, buf: &mut [u8]) -> io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        match r.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(n)
}

/// `plain` sealed whole, as a file of `kind` named `name`.
pub fn seal_bytes(key: &SealKey, kind: Kind, name: &Digest, plain: &[u8]) -> io::Result<Vec<u8>> {
    let mut s = Sealer::new(
        key,
        kind,
        Vec::with_capacity(sealed_len(plain.len() as u64) as usize),
    )?;
    s.write(plain)?;
    Ok(s.finish(name)?.0)
}

/// The plaintext of `sealed`, a whole file of `kind` named `name`.
pub fn open_bytes(key: &SealKey, kind: Kind, name: &Digest, sealed: &[u8]) -> io::Result<Vec<u8>> {
    let mut out = Vec::with_capacity(plain_len(sealed.len() as u64).unwrap_or(0) as usize);
    Opener::new(key, kind, name, sealed)?.read_to_end(&mut out)?;
    Ok(out)
}

/// How often a key that could not be had is tried again.
pub const KEY_RETRY: Duration = Duration::from_secs(60);

/// Where a daemon's cache key comes from: [`crate::cachekey::KeySource`] in a daemon.
pub trait KeyStore: Send + Sync {
    /// The key, made first if `create` and there is none. `Err` says why there is none.
    fn load(&self, create: bool) -> Result<SealKey, crate::cachekey::KeyError>;
}

/// Encryption at rest for a daemon's stores: the `encrypt_cache` switch and the cache key,
/// shared by every store it opens. While the switch is on, stores write sealed files; either
/// way they read both their plain and their sealed files, the sealed ones only with the key.
#[derive(Default)]
pub struct Sealing {
    on: AtomicBool,
    key: RwLock<Option<Arc<SealKey>>>,
    source: Option<Box<dyn KeyStore>>,
    /// Why there is no key, while there is none and one is wanted.
    problem: Mutex<Option<String>>,
    /// When the key store was last asked.
    tried: Mutex<Option<Instant>>,
    /// Bumped whenever the switch or the key changes.
    epoch: AtomicU64,
}

impl std::fmt::Debug for Sealing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Sealing")
            .field("on", &self.on())
            .field("key", &self.key().is_some())
            .finish_non_exhaustive()
    }
}

impl Sealing {
    /// Off, with no key and nowhere to get one (stores without a daemon).
    pub fn off() -> Arc<Sealing> {
        Arc::default()
    }

    /// The switch `on`, with this key and nowhere to get another (tests).
    pub fn with_key(on: bool, key: Option<SealKey>) -> Arc<Sealing> {
        let s = Sealing::default();
        s.set_on(on);
        s.set_key(key);
        Arc::new(s)
    }

    /// The switch `on`, the key from `source` (asked now if `on`, and again by
    /// [`Sealing::refresh`]).
    pub fn from_source(on: bool, source: Box<dyn KeyStore>) -> Arc<Sealing> {
        let s = Sealing {
            source: Some(source),
            ..Sealing::default()
        };
        s.set_on(on);
        Arc::new(s)
    }

    /// Whether stores seal what they write (`encrypt_cache`).
    pub fn on(&self) -> bool {
        self.on.load(Ordering::Relaxed)
    }

    /// Set the switch (a new config). Turned on without a key, the key is asked for at once.
    pub fn set_on(&self, on: bool) {
        let was = self.on.swap(on, Ordering::Relaxed);
        if was != on {
            self.epoch.fetch_add(1, Ordering::Relaxed);
        }
        if on && !was && self.key().is_none() {
            self.refresh(true);
        }
    }

    /// The key, if there is one.
    pub fn key(&self) -> Option<Arc<SealKey>> {
        self.key.read().unwrap_or_else(|p| p.into_inner()).clone()
    }

    /// Replace the key (`None`: forget it).
    pub fn set_key(&self, key: Option<SealKey>) {
        let had = key.is_some();
        *self.key.write().unwrap_or_else(|p| p.into_inner()) = key.map(Arc::new);
        self.epoch.fetch_add(1, Ordering::Relaxed);
        if had {
            *self.problem.lock().unwrap_or_else(|p| p.into_inner()) = None;
        }
    }

    /// A count that changes whenever the switch or the key does.
    pub fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::Relaxed)
    }

    /// Why there is no key, when there is none and one is wanted.
    pub fn problem(&self) -> Option<String> {
        self.problem
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// Without a key, ask the key store for it (creating it while the switch is on), unless it
    /// was asked less than [`KEY_RETRY`] ago and not `now`. True if a key arrived.
    pub fn refresh(&self, now: bool) -> bool {
        let Some(source) = &self.source else {
            return false;
        };
        if self.key().is_some() {
            return false;
        }
        {
            let mut tried = self.tried.lock().unwrap_or_else(|p| p.into_inner());
            if !now && tried.is_some_and(|t| t.elapsed() < KEY_RETRY) {
                return false;
            }
            *tried = Some(Instant::now());
        }
        match source.load(self.on()) {
            Ok(k) => {
                tracing::info!("cache key {} ready", crate::net::identity::hex(&k.id()));
                self.set_key(Some(k));
                true
            }
            Err(e) => {
                let why = e.to_string();
                let mut p = self.problem.lock().unwrap_or_else(|p| p.into_inner());
                if p.as_deref() != Some(&why) {
                    tracing::warn!("cache key: {why}");
                }
                *p = Some(why);
                false
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(b: u8) -> SealKey {
        SealKey::from_bytes(&[b; 32])
    }

    fn data(n: usize) -> Vec<u8> {
        (0..n).map(|i| (i.wrapping_mul(131) >> 3) as u8).collect()
    }

    const NAME: Digest = [9; 32];

    /// Every length round-trips, including none and the chunk boundaries, and the sealed
    /// length is the one `sealed_len` says (and `plain_len` inverts).
    #[test]
    fn round_trip_at_every_boundary() {
        let k = key(1);
        for n in [
            0,
            1,
            100,
            CHUNK - 1,
            CHUNK,
            CHUNK + 1,
            2 * CHUNK,
            2 * CHUNK + 5,
        ] {
            let plain = data(n);
            let sealed = seal_bytes(&k, Kind::Blob, &NAME, &plain).unwrap();
            assert_eq!(sealed.len() as u64, sealed_len(n as u64), "{n}");
            assert_eq!(plain_len(sealed.len() as u64), Some(n as u64), "{n}");
            assert_eq!(open_bytes(&k, Kind::Blob, &NAME, &sealed).unwrap(), plain);
        }
    }

    /// A file cut after two full chunks goes on from there: the chunks read back are the
    /// plaintext's, and the finished file opens to the whole plaintext. Fewer chunks than
    /// asked for, or another key, is refused.
    #[test]
    fn resumes_after_full_chunks() {
        let k = key(1);
        let plain = data(3 * CHUNK + 17);
        let mut s = Sealer::new(&k, Kind::Blob, Vec::new()).unwrap();
        s.write(&plain[..2 * CHUNK + 100]).unwrap();
        let cut = s.out.clone();
        assert_eq!(cut.len(), HEADER + 2 * (CHUNK + TAG));
        let mut seen = Vec::new();
        let mut file = io::Cursor::new(cut.clone());
        let mut s = Sealer::resume(&k, Kind::Blob, &mut file, 2, &mut |b| {
            seen.extend_from_slice(b)
        })
        .unwrap();
        // Under another nonce than the chunks that were cut off.
        assert_ne!(s.out.get_ref()[..HEADER], cut[..HEADER]);
        assert_eq!(seen, plain[..2 * CHUNK]);
        s.write(&plain[2 * CHUNK..]).unwrap();
        s.finish(&NAME).unwrap();
        assert_eq!(
            open_bytes(&k, Kind::Blob, &NAME, file.get_ref()).unwrap(),
            plain
        );
        let mut short = io::Cursor::new(cut.clone());
        assert!(Sealer::resume(&k, Kind::Blob, &mut short, 3, &mut |_| {}).is_err());
        let mut other = io::Cursor::new(cut);
        let e = Sealer::resume(&key(2), Kind::Blob, &mut other, 2, &mut |_| {}).unwrap_err();
        assert!(is_other_key(&e));
    }

    /// Written in pieces that straddle chunks, the file is the same format.
    #[test]
    fn written_in_pieces() {
        let k = key(1);
        let plain = data(3 * CHUNK + 17);
        let mut s = Sealer::new(&k, Kind::Blob, Vec::new()).unwrap();
        for piece in plain.chunks(CHUNK / 3 + 7) {
            s.write(piece).unwrap();
        }
        let (sealed, n) = s.finish(&NAME).unwrap();
        assert_eq!(n, plain.len() as u64);
        assert_eq!(open_bytes(&k, Kind::Blob, &NAME, &sealed).unwrap(), plain);
        // Read back a few bytes at a time.
        let mut o = Opener::new(&k, Kind::Blob, &NAME, &sealed[..]).unwrap();
        let mut back = Vec::new();
        let mut small = [0u8; 4093];
        loop {
            let got = o.read(&mut small).unwrap();
            if got == 0 {
                break;
            }
            back.extend_from_slice(&small[..got]);
        }
        assert_eq!(back, plain);
    }

    /// A flipped bit anywhere (header, a middle chunk, the last tag) fails to open.
    #[test]
    fn tampering_is_detected() {
        let k = key(1);
        let sealed = seal_bytes(&k, Kind::Blob, &NAME, &data(CHUNK + 300)).unwrap();
        for at in [
            HEADER - 1,
            HEADER,
            HEADER + CHUNK / 2,
            HEADER + CHUNK + TAG + 10,
            sealed.len() - 1,
        ] {
            let mut bad = sealed.clone();
            bad[at] ^= 0x10;
            assert!(open_bytes(&k, Kind::Blob, &NAME, &bad).is_err(), "{at}");
        }
        assert!(
            open_bytes(&k, Kind::Blob, &[8; 32], &sealed).is_err(),
            "other name"
        );
        assert!(
            open_bytes(&k, Kind::Entry, &NAME, &sealed).is_err(),
            "other kind"
        );
        let e = open_bytes(&key(2), Kind::Blob, &NAME, &sealed).unwrap_err();
        assert!(is_other_key(&e), "{e}");
        let mut longer = sealed.clone();
        longer.push(0);
        assert!(
            open_bytes(&k, Kind::Blob, &NAME, &longer).is_err(),
            "extended"
        );
    }

    /// A file cut short anywhere fails, at a chunk boundary too (where the last chunk's flag
    /// is what is missing).
    #[test]
    fn truncation_is_detected() {
        let k = key(1);
        for n in [CHUNK, 2 * CHUNK + 9] {
            let sealed = seal_bytes(&k, Kind::Blob, &NAME, &data(n)).unwrap();
            for cut in [
                0,
                HEADER - 1,
                HEADER,
                HEADER + 5,
                HEADER + CHUNK + TAG,
                sealed.len() - TAG,
                sealed.len() - 1,
            ] {
                let r = open_bytes(&k, Kind::Blob, &NAME, &sealed[..cut]);
                assert!(r.is_err(), "{n} cut at {cut}");
            }
        }
    }

    /// An empty plaintext is one empty last chunk: a header and a tag.
    #[test]
    fn empty_file() {
        let k = key(1);
        let sealed = seal_bytes(&k, Kind::Entry, &NAME, b"").unwrap();
        assert_eq!(sealed.len(), HEADER + TAG);
        assert_eq!(open_bytes(&k, Kind::Entry, &NAME, &sealed).unwrap(), b"");
        assert!(open_bytes(&k, Kind::Entry, &NAME, &sealed[..HEADER]).is_err());
    }

    /// Lengths no sealed file has have no plaintext length.
    #[test]
    fn impossible_lengths() {
        assert_eq!(plain_len(0), None);
        assert_eq!(plain_len(HEADER as u64 + 15), None);
        assert_eq!(plain_len((HEADER + CHUNK + TAG + 3) as u64), None);
        assert_eq!(plain_len((HEADER + TAG) as u64), Some(0));
    }
}
