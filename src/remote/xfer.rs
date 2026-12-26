//! Blob transfer between machines: per-frame zstd compression, the level each transfer uses,
//! the sender's pipeline and the receiver's checks.
//!
//! A blob moves as frames of at most [`BLOB_CHUNK`] plaintext bytes, each encoded on its own
//! ([`Enc`]): raw, or one zstd frame whose content size is the plaintext's. Consecutive whole
//! blobs of at most [`SMALL_BLOB`] bytes travel together in one [`Frame::Blobs`] frame. The
//! sender picks a level by [`choose_level`]; the receiver decodes any of them, within the
//! bounds [`decode`] checks.

use crate::Digest;
use crate::hashcache::hex;
use crate::remote::proto::{BLOB_CHUNK, Enc};
use crate::store::{BlobReader, BlobWriter, Store};
use std::cell::RefCell;
use std::collections::{HashSet, VecDeque};
use std::io::{self, Read};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex, OnceLock};

/// Blobs of at most this many bytes are sent whole, several to a frame.
pub const SMALL_BLOB: u64 = 256 << 10;

/// A compressed frame is sent only if it is at least this share smaller than its plaintext.
pub const MIN_SAVING: f64 = 0.03;

/// The largest window (as a power of two) a received zstd frame may need.
pub const WINDOW_LOG_MAX: u32 = 23;

/// The levels used for live transfers, cheapest first.
pub const LEVELS: [i8; 4] = [1, 3, 6, 9];

/// The highest level a transfer may ask for.
pub const LEVEL_MAX: i8 = 9;

/// Most compression threads a session uses.
pub const THREADS_MAX: u8 = 4;

/// What a blob's bytes look like, for the rates [`choose_level`] assumes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Profile {
    /// Archives, metadata, objects, executables, libraries, and anything unknown.
    Binary,
    /// Sources, dep-info files and other UTF-8 text.
    Text,
}

/// The profile of a blob whose first bytes are `head`: an archive, rustc metadata, Mach-O,
/// ELF or PE is binary; valid UTF-8 (a cut last character allowed) is text; anything else
/// binary.
pub fn profile_of(head: &[u8]) -> Profile {
    const MAGICS: [&[u8]; 9] = [
        b"!<arch>",
        b"rust",
        &[0xcf, 0xfa, 0xed, 0xfe],
        &[0xce, 0xfa, 0xed, 0xfe],
        &[0xca, 0xfe, 0xba, 0xbe],
        &[0xfe, 0xed, 0xfa, 0xcf],
        b"\x7fELF",
        b"MZ",
        b"\0asm",
    ];
    if MAGICS.iter().any(|m| head.starts_with(m)) {
        return Profile::Binary;
    }
    let text = match std::str::from_utf8(head) {
        Ok(_) => true,
        Err(e) => e.error_len().is_none() && head.len() - e.valid_up_to() < 4,
    };
    if text && !head.contains(&0) {
        Profile::Text
    } else {
        Profile::Binary
    }
}

/// One profile's measured rates: the ratio and compression speed (MB/s of input, one core)
/// at each of [`LEVELS`], and the decompression speed.
struct Rates {
    ratio: [f64; 4],
    compress: [f64; 4],
    decompress: f64,
}

const BINARY: Rates = Rates {
    ratio: [4.2, 4.6, 4.9, 5.0],
    compress: [720.0, 540.0, 170.0, 110.0],
    decompress: 1500.0,
};

const TEXT: Rates = Rates {
    ratio: [8.0, 8.6, 9.8, 10.3],
    compress: [850.0, 800.0, 220.0, 120.0],
    decompress: 2000.0,
};

fn rates(p: Profile) -> &'static Rates {
    match p {
        Profile::Binary => &BINARY,
        Profile::Text => &TEXT,
    }
}

/// What a transfer's level is chosen from.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Policy {
    /// The wire's bandwidth, bytes per second.
    pub bandwidth: f64,
    /// Cores the sender can spare (at least 1).
    pub sender_cores: u32,
    /// Cores the receiver can spare (at least 1).
    pub receiver_cores: u32,
    /// Either end is on a metered link.
    pub metered: bool,
}

/// The effective rate, plaintext bytes per second, of sending at `level` (0: raw) under `p`:
/// the slowest of compressing, the wire carrying the compressed bytes, and decompressing.
pub fn effective_rate(p: &Policy, profile: Profile, level: i8) -> f64 {
    rate_on(p, profile, level, sender_threads(p))
}

fn sender_threads(p: &Policy) -> f64 {
    f64::from(p.sender_cores.clamp(1, u32::from(THREADS_MAX)))
}

/// [`effective_rate`] with `nc` threads compressing.
fn rate_on(p: &Policy, profile: Profile, level: i8, nc: f64) -> f64 {
    let b = p.bandwidth.max(1.0);
    let Some(i) = LEVELS.iter().position(|l| *l == level) else {
        return b;
    };
    let r = rates(profile);
    let nd = f64::from(p.receiver_cores.clamp(1, u32::from(THREADS_MAX)));
    (nc * r.compress[i] * 1e6)
        .min(r.ratio[i] * b)
        .min(nd * r.decompress * 1e6)
}

/// The level (0: raw, else one of [`LEVELS`]) that moves a blob of `profile` fastest under
/// `p`; of two within 5% of each other, the lower. Metered: the highest level at most 10%
/// slower than the fastest.
pub fn choose_level(p: &Policy, profile: Profile) -> i8 {
    level_on(p, profile, sender_threads(p))
}

/// [`choose_level`] for a transfer this process sends ([`send`]): its frames are compressed on
/// the one [`Pool`], so it has at most its share of that pool's threads, less than one of them
/// when more transfers than threads compress now.
pub fn choose_level_here(p: &Policy, profile: Profile) -> i8 {
    let sharing = SHARING.load(Ordering::Relaxed);
    level_sharing(p, profile, pool_threads(), sharing)
}

/// [`choose_level`] with `threads` compressing for `transfers` at once.
fn level_sharing(p: &Policy, profile: Profile, threads: usize, transfers: usize) -> i8 {
    let share = threads as f64 / transfers.max(1) as f64;
    level_on(p, profile, sender_threads(p).min(share))
}

fn level_on(p: &Policy, profile: Profile, nc: f64) -> i8 {
    let all = std::iter::once(0).chain(LEVELS);
    let rate = |l: i8| rate_on(p, profile, l, nc);
    let best = all.clone().map(rate).fold(0.0, f64::max);
    if p.metered {
        return all.filter(|l| rate(*l) >= 0.9 * best).max().unwrap_or(0);
    }
    all.filter(|l| rate(*l) >= best / 1.05).min().unwrap_or(0)
}

/// The wire's bandwidth, bytes per second, assumed for a route nothing was measured on.
pub fn prior(route: crate::remote::transport::Route) -> f64 {
    use crate::remote::transport::Route;
    match route {
        Route::Direct => 1.5e9,
        Route::Local => 110e6,
        Route::Vpn => 30e6,
        Route::Routed => 5e6,
    }
}

/// The plaintext bytes of `data` encoded as `enc`.
pub fn plain_len(enc: Enc, data: &[u8]) -> u64 {
    match enc {
        Enc::Raw => data.len() as u64,
        Enc::Zstd { raw } | Enc::Delta { raw, .. } => u64::from(raw),
        Enc::Ref { len, .. } => u64::from(len),
    }
}

/// Most bytes of its base an [`Enc::Delta`] frame is compressed against.
pub const DELTA_PREFIX_MAX: u64 = 16 << 20;

/// How far before a chunk's place in its base that chunk's prefix starts.
const DELTA_BEFORE: u64 = 4 << 20;

/// The largest window (as a power of two) an [`Enc::Delta`] frame may need: its prefix and
/// its chunk.
pub const DELTA_WINDOW_LOG: u32 = 25;

/// `plain` compressed at `level` against `prefix`, as one zstd frame whose window covers
/// both; `None` if that fails or saves less than [`MIN_SAVING`].
pub fn encode_delta(level: i8, plain: &[u8], prefix: &[u8]) -> Option<Vec<u8>> {
    use zstd::zstd_safe::{CCtx, CParameter};
    let mut c = CCtx::try_create()?;
    c.set_parameter(CParameter::CompressionLevel(i32::from(
        level.clamp(1, LEVEL_MAX),
    )))
    .ok()?;
    c.set_parameter(CParameter::WindowLog(DELTA_WINDOW_LOG))
        .ok()?;
    c.set_parameter(CParameter::ContentSizeFlag(true)).ok()?;
    c.set_parameter(CParameter::EnableLongDistanceMatching(true))
        .ok()?;
    c.ref_prefix(prefix).ok()?;
    let mut out = Vec::with_capacity(zstd::zstd_safe::compress_bound(plain.len()));
    c.compress2(&mut out, plain).ok()?;
    (out.len() as f64 <= plain.len() as f64 * (1.0 - MIN_SAVING)).then_some(out)
}

/// The `raw` plaintext bytes of `data`, a zstd frame compressed against `prefix`
/// ([`encode_delta`]), within the bounds [`decode`] checks but a window of up to
/// 2^[`DELTA_WINDOW_LOG`].
pub fn decode_delta(data: &[u8], raw: u32, prefix: &[u8]) -> io::Result<Vec<u8>> {
    use zstd::zstd_safe::{DCtx, DParameter};
    if raw as usize > BLOB_CHUNK || prefix.len() as u64 > DELTA_PREFIX_MAX {
        return Err(invalid(format!(
            "a delta frame of {raw} bytes on a {}-byte prefix",
            prefix.len()
        )));
    }
    check_header(data, u64::from(raw), DELTA_WINDOW_LOG)?;
    let mut d =
        DCtx::try_create().ok_or_else(|| io::Error::other("no zstd decompression context"))?;
    let zerr = |e| invalid(format!("a delta frame that does not decode: {e}"));
    d.set_parameter(DParameter::WindowLogMax(DELTA_WINDOW_LOG))
        .map_err(zerr)?;
    d.ref_prefix(prefix).map_err(zerr)?;
    let mut out = Vec::with_capacity(raw as usize);
    d.decompress(&mut out, data).map_err(zerr)?;
    if out.len() != raw as usize {
        return Err(invalid(format!(
            "a delta frame of {} bytes said to be {raw}",
            out.len()
        )));
    }
    Ok(out)
}

thread_local! {
    static COMPRESSOR: RefCell<Option<(i8, zstd::bulk::Compressor<'static>)>> =
        const { RefCell::new(None) };
    static DECOMPRESSOR: RefCell<Option<zstd::bulk::Decompressor<'static>>> =
        const { RefCell::new(None) };
}

/// `plain` encoded at `level` (0: raw): a zstd frame if that is at least [`MIN_SAVING`]
/// smaller, else `plain` itself. Each thread keeps its compressor.
pub fn encode(level: i8, plain: Vec<u8>) -> (Enc, Vec<u8>) {
    if level <= 0 || plain.is_empty() || plain.len() > u32::MAX as usize {
        return (Enc::Raw, plain);
    }
    let level = level.min(LEVEL_MAX);
    let out = COMPRESSOR.with(|c| -> io::Result<Vec<u8>> {
        let mut c = c.borrow_mut();
        match &mut *c {
            Some((l, _)) if *l == level => {}
            Some((l, z)) => {
                z.set_compression_level(i32::from(level))?;
                *l = level;
            }
            None => *c = Some((level, zstd::bulk::Compressor::new(i32::from(level))?)),
        }
        let (_, z) = c.as_mut().expect("set above");
        let mut out = Vec::with_capacity(zstd::zstd_safe::compress_bound(plain.len()));
        z.compress_to_buffer(&plain, &mut out)?;
        Ok(out)
    });
    match out {
        Ok(z) if (z.len() as f64) <= plain.len() as f64 * (1.0 - MIN_SAVING) => (
            Enc::Zstd {
                raw: plain.len() as u32,
            },
            z,
        ),
        _ => (Enc::Raw, plain),
    }
}

fn invalid(what: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what)
}

/// The plaintext of `data` encoded as `enc`, at most `max` bytes. A zstd frame is decoded only
/// if its plaintext length is at most `max`, its header names exactly that length, its window
/// is at most 2^[`WINDOW_LOG_MAX`], and it decodes to exactly that many bytes; anything else is
/// `InvalidData`.
pub fn decode(enc: Enc, data: Vec<u8>, max: u64) -> io::Result<Vec<u8>> {
    let raw = match enc {
        Enc::Raw if data.len() as u64 <= max => return Ok(data),
        Enc::Raw => return Err(invalid(format!("a frame of {} bytes", data.len()))),
        Enc::Zstd { raw } => u64::from(raw),
        Enc::Ref { .. } | Enc::Delta { .. } => {
            return Err(invalid(
                "a frame that needs a base, where none can be".into(),
            ));
        }
    };
    if raw > max {
        return Err(invalid(format!("a frame of {raw} bytes")));
    }
    check_header(&data, raw, WINDOW_LOG_MAX)?;
    let mut out = Vec::with_capacity(raw as usize);
    DECOMPRESSOR.with(|d| -> io::Result<()> {
        let mut d = d.borrow_mut();
        if d.is_none() {
            let mut z = zstd::bulk::Decompressor::new()?;
            z.set_parameter(zstd::zstd_safe::DParameter::WindowLogMax(WINDOW_LOG_MAX))?;
            *d = Some(z);
        }
        let z = d.as_mut().expect("set above");
        z.decompress_to_buffer(&data, &mut out)
            .map(|_| ())
            .map_err(|e| invalid(format!("a compressed frame that does not decode: {e}")))
    })?;
    if out.len() as u64 != raw {
        return Err(invalid(format!(
            "a compressed frame of {} bytes said to be {raw}",
            out.len()
        )));
    }
    Ok(out)
}

/// Whether the zstd frame `data` states its plaintext size as `raw` and needs a window of at
/// most 2^`window_log`.
fn check_header(data: &[u8], raw: u64, window_log: u32) -> io::Result<()> {
    match zstd::zstd_safe::get_frame_content_size(data) {
        Ok(Some(n)) if n == raw => {}
        Ok(Some(n)) => {
            return Err(invalid(format!(
                "a compressed frame of {n} bytes said to be {raw}"
            )));
        }
        _ => return Err(invalid("a compressed frame of no stated size".into())),
    }
    match window_size(data) {
        Some(w) if w <= 1 << window_log => Ok(()),
        Some(w) => Err(invalid(format!(
            "a compressed frame needing a {w}-byte window"
        ))),
        None => Err(invalid("a compressed frame of no readable header".into())),
    }
}

/// The window a zstd frame starting `data` needs, from its header: its content size for a
/// single-segment frame, else its window descriptor's size.
fn window_size(data: &[u8]) -> Option<u64> {
    const MAGIC: [u8; 4] = [0x28, 0xb5, 0x2f, 0xfd];
    if data.get(..4)? != MAGIC {
        return None;
    }
    let descriptor = *data.get(4)?;
    let single = descriptor & 0x20 != 0;
    if single {
        return zstd::zstd_safe::get_frame_content_size(data).ok().flatten();
    }
    let w = *data.get(5)?;
    let log = 10 + u64::from(w >> 3);
    let base = 1u64 << log;
    Some(base + base / 8 * u64::from(w & 7))
}

/// The threads that compress frames for every session of this process.
struct Pool {
    jobs: Mutex<mpsc::Sender<Box<dyn FnOnce() + Send>>>,
}

/// Threads in the pool: a quarter of the cores, at least 2.
fn pool_threads() -> usize {
    let cores = std::thread::available_parallelism().map_or(4, |n| n.get());
    (cores / 4).max(2)
}

fn pool() -> &'static Pool {
    static POOL: OnceLock<Pool> = OnceLock::new();
    POOL.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<Box<dyn FnOnce() + Send>>();
        let rx = Arc::new(Mutex::new(rx));
        for i in 0..pool_threads() {
            let rx = rx.clone();
            let _ = std::thread::Builder::new()
                .name(format!("mmrc-zstd-{i}"))
                .spawn(move || {
                    loop {
                        let job = rx.lock().unwrap_or_else(|p| p.into_inner()).recv();
                        match job {
                            Ok(job) => job(),
                            Err(_) => return,
                        }
                    }
                });
        }
        Pool {
            jobs: Mutex::new(tx),
        }
    })
}

/// The transfers that compress now ([`send`]s that do not wait for their wire or a turn on it).
static SHARING: AtomicUsize = AtomicUsize::new(0);

/// Counts its [`send`] in [`SHARING`].
struct Sharing;

impl Sharing {
    fn new() -> Sharing {
        SHARING.fetch_add(1, Ordering::Relaxed);
        Sharing
    }

    /// Run `f`, which waits for the wire, not counted.
    fn aside<T>(f: impl FnOnce() -> T) -> T {
        struct Back;
        impl Drop for Back {
            fn drop(&mut self) {
                SHARING.fetch_add(1, Ordering::Relaxed);
            }
        }
        SHARING.fetch_sub(1, Ordering::Relaxed);
        let _back = Back;
        f()
    }
}

impl Drop for Sharing {
    fn drop(&mut self) {
        SHARING.fetch_sub(1, Ordering::Relaxed);
    }
}

/// The bytes the frames on the pool may hold (their plaintext and what they are compressed
/// against), every transfer's together. A transfer waits for room before a frame goes to the
/// pool, first come first served. A frame gives its bytes back as soon as it is compressed,
/// never only once it is sent: a transfer that waits for its wire, or a turn on it, holds
/// nothing another one waits for, and the pool's threads wait for nobody.
struct Room {
    most: u64,
    state: Mutex<InRoom>,
    more: Condvar,
}

#[derive(Default)]
struct InRoom {
    held: u64,
    /// The most that was held at once.
    peak: u64,
    /// The number the next to come gets, and the number of the one let in next.
    came: u64,
    next: u64,
}

/// A frame's bytes in a [`Room`], until it is dropped.
struct Taken<'a> {
    room: &'a Room,
    bytes: u64,
}

impl Room {
    fn new(most: u64) -> Room {
        Room {
            most,
            state: Mutex::default(),
            more: Condvar::new(),
        }
    }

    /// Wait for room for `bytes`; a frame larger than the room goes alone.
    fn take(&self, bytes: u64) -> Taken<'_> {
        let mut g = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let me = g.came;
        g.came += 1;
        while g.next != me || (g.held > 0 && g.held + bytes > self.most) {
            g = self.more.wait(g).unwrap_or_else(|p| p.into_inner());
        }
        g.next += 1;
        g.held += bytes;
        g.peak = g.peak.max(g.held);
        drop(g);
        self.more.notify_all();
        Taken { room: self, bytes }
    }
}

impl Drop for Taken<'_> {
    fn drop(&mut self) {
        let mut g = self.room.state.lock().unwrap_or_else(|p| p.into_inner());
        g.held -= self.bytes;
        drop(g);
        self.room.more.notify_all();
    }
}

/// The pool's [`Room`]: for each thread the largest frame it can be at (a chunk and its
/// prefix), and one more waiting.
fn room() -> &'static Room {
    static ROOM: OnceLock<Room> = OnceLock::new();
    ROOM.get_or_init(|| {
        Room::new(2 * pool_threads() as u64 * (BLOB_CHUNK as u64 + DELTA_PREFIX_MAX))
    })
}

/// `plain` encoded at `level` on the pool; the result comes on the returned channel.
fn encode_on_pool(level: i8, plain: Vec<u8>) -> mpsc::Receiver<(Enc, Vec<u8>)> {
    let (tx, rx) = mpsc::sync_channel(1);
    // A raw frame is passed on as it is: the pool holds it no longer than the transfer does.
    let taken = (level > 0).then(|| room().take(plain.len() as u64));
    let job = Box::new(move || {
        let out = encode(level, plain);
        drop(taken);
        let _ = tx.send(out);
    });
    let jobs = pool().jobs.lock().unwrap_or_else(|p| p.into_inner());
    if let Err(mpsc::SendError(job)) = jobs.send(job) {
        job();
    }
    rx
}

/// `plain` encoded on the pool against `prefix` (blob `base`'s bytes from `at`): an
/// [`Enc::Delta`] frame if that saves, else as [`encode`] at `level` makes it. `taken` is the
/// room both have on the pool, from before the prefix was read.
fn encode_delta_on_pool(
    level: i8,
    plain: Vec<u8>,
    base: Digest,
    at: u64,
    prefix: Vec<u8>,
    taken: Taken<'static>,
) -> mpsc::Receiver<(Enc, Vec<u8>)> {
    let (tx, rx) = mpsc::sync_channel(1);
    let job = Box::new(move || {
        let out = match encode_delta(level, &plain, &prefix) {
            Some(z) => (
                Enc::Delta {
                    base,
                    at,
                    len: prefix.len() as u32,
                    raw: plain.len() as u32,
                },
                z,
            ),
            None => encode(level, plain),
        };
        drop(prefix);
        drop(taken);
        let _ = tx.send(out);
    });
    let jobs = pool().jobs.lock().unwrap_or_else(|p| p.into_inner());
    if let Err(mpsc::SendError(job)) = jobs.send(job) {
        job();
    }
    rx
}

/// One frame of blob data, as either side sends it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Frame {
    /// Blob `digest`'s plaintext from `offset`, encoded as `enc`; `last` ends the blob.
    Blob {
        digest: Digest,
        offset: u64,
        enc: Enc,
        data: Vec<u8>,
        last: bool,
    },
    /// Whole blobs, each a digest and its length, their plaintexts one after another, encoded
    /// as `enc`.
    Blobs {
        enc: Enc,
        items: Vec<(Digest, u32)>,
        data: Vec<u8>,
    },
    /// The sender lacks blob `digest`.
    Missing(Digest),
}

impl Frame {
    /// The plaintext bytes it carries.
    pub fn plain_len(&self) -> u64 {
        match self {
            Frame::Blob { enc, data, .. } => plain_len(*enc, data),
            Frame::Blobs { items, .. } => items.iter().map(|(_, n)| u64::from(*n)).sum(),
            Frame::Missing(_) => 0,
        }
    }
}

/// Bytes a sender moved: plaintext, and encoded data as framed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Moved {
    pub plain: u64,
    pub wire: u64,
}

/// Why sending blobs stopped.
#[derive(Debug)]
pub enum SendError {
    /// Handing a frame on failed.
    Emit(io::Error),
    /// Reading blob `0` failed.
    Read(Digest, io::Error),
    /// Blob `0` no longer hashes to its digest (it was being verified): its last frame was not
    /// sent.
    Changed(Digest),
}

impl std::fmt::Display for SendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SendError::Emit(e) => write!(f, "{e}"),
            SendError::Read(d, e) => write!(f, "reading blob {}: {e}", hex(d)),
            SendError::Changed(d) => write!(f, "blob {} changed", hex(d)),
        }
    }
}

impl From<SendError> for io::Error {
    fn from(e: SendError) -> io::Error {
        match e {
            SendError::Emit(e) => e,
            other => io::Error::other(other.to_string()),
        }
    }
}

/// How a sender encodes: the level for each profile (0: raw), the most frames it encodes at
/// once, and what it knows of the blobs the receiver holds.
pub struct Encoding<'a> {
    pub level: &'a dyn Fn(Profile) -> i8,
    pub threads: usize,
    pub bases: Option<&'a dyn Bases>,
}

impl Encoding<'_> {
    /// Every frame raw.
    pub fn raw() -> Encoding<'static> {
        Encoding {
            level: &|_| 0,
            threads: 1,
            bases: None,
        }
    }
}

/// A range of a blob being sent that is a range of a blob the receiver holds: it goes as
/// [`Enc::Ref`] frames.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Span {
    pub at: u64,
    pub len: u64,
    pub base: Digest,
    pub base_at: u64,
}

/// An earlier version of a blob being sent, which the receiver holds, of `len` bytes: the
/// blob's other frames are compressed against it ([`Enc::Delta`]). `moves` maps ranges of the
/// blob to where they lie in it, each (offset here, offset there, length), in order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Delta {
    pub base: Digest,
    pub len: u64,
    pub moves: Vec<(u64, u64, u64)>,
}

impl Delta {
    /// Where a chunk at `at` is compressed against: a range of the base (its offset and
    /// length) of at most [`DELTA_PREFIX_MAX`] bytes from [`DELTA_BEFORE`] before the chunk's
    /// place there.
    pub fn prefix_for(&self, at: u64) -> (u64, u64) {
        let there = (self.moves.iter())
            .find(|(here, _, n)| at >= *here && at < here + n)
            .map_or(at, |(here, there, _)| there + (at - here));
        let most = DELTA_PREFIX_MAX.min(self.len);
        let start = there
            .saturating_sub(DELTA_BEFORE)
            .min(self.len.saturating_sub(most));
        (start, most.min(self.len - start))
    }
}

/// `plain` (a blob's bytes from `at`, at most [`BLOB_CHUNK`]) encoded at `level` against
/// `base` (an earlier version the receiver holds: its digest and bytes): an [`Enc::Delta`]
/// frame if that saves, else as [`encode`] makes it.
pub fn encode_against(
    level: i8,
    plain: Vec<u8>,
    at: u64,
    base: Option<(Digest, &[u8])>,
) -> (Enc, Vec<u8>) {
    if level > 0
        && plain.len() <= BLOB_CHUNK
        && let Some((d, b)) = base.filter(|(_, b)| !b.is_empty())
    {
        let whole = Delta {
            base: d,
            len: b.len() as u64,
            moves: Vec::new(),
        };
        let (start, len) = whole.prefix_for(at);
        let prefix = &b[start as usize..(start + len) as usize];
        if let Some(frame) = encode_delta(level, &plain, prefix) {
            let enc = Enc::Delta {
                base: d,
                at: start,
                len: len as u32,
                raw: plain.len() as u32,
            };
            return (enc, frame);
        }
    }
    encode(level, plain)
}

/// Reads `len` bytes of a blob the receiver holds (by digest) from offset `at`.
pub type ReadBase<'a> = &'a dyn Fn(&Digest, u64, u64) -> io::Result<Vec<u8>>;

/// The plaintext of frame `data` as [`decode`] gives it (at most `max` bytes), or of an
/// [`Enc::Delta`] frame against the range of its base that `base` reads.
pub fn decode_against(
    enc: Enc,
    data: Vec<u8>,
    max: u64,
    base: ReadBase<'_>,
) -> io::Result<Vec<u8>> {
    match enc {
        Enc::Delta {
            base: d,
            at,
            len,
            raw,
        } if u64::from(raw) <= max && u64::from(len) <= DELTA_PREFIX_MAX => {
            let prefix = base(&d, at, u64::from(len))?;
            if prefix.len() as u64 != u64::from(len) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("base blob {} has no {len} bytes at {at}", hex(&d)),
                ));
            }
            decode_delta(&data, raw, &prefix)
        }
        _ => decode(enc, data, max),
    }
}

/// How one blob of a list goes beyond plain frames: its [`Span`]s, in order and apart, and an
/// earlier version to send the rest against.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Plan {
    pub spans: Vec<Span>,
    pub delta: Option<Delta>,
}

/// What a sender knows of the blobs a receiver holds.
pub trait Bases {
    /// The plan for the `i`th blob of the list being sent, at `level` (0: raw).
    fn plan(&self, i: usize, level: i8) -> Plan;
    /// `len` bytes of blob `d` from `at`.
    fn read(&self, d: &Digest, at: u64, len: u64) -> io::Result<Vec<u8>>;
}

/// A frame on its way: encoded already, or on the pool.
enum Pending {
    Ready(Frame),
    Blob {
        digest: Digest,
        offset: u64,
        last: bool,
        rx: mpsc::Receiver<(Enc, Vec<u8>)>,
        /// The first frame of its blob: the rest go raw if it went raw.
        first: bool,
    },
    Blobs {
        items: Vec<(Digest, u32)>,
        rx: mpsc::Receiver<(Enc, Vec<u8>)>,
    },
}

/// The sender's in-order queue of frames: at most `threads` encoding at once.
struct Pipe<'e> {
    queue: VecDeque<Pending>,
    threads: usize,
    emit: &'e mut dyn FnMut(Frame) -> io::Result<()>,
    moved: Moved,
    /// The blob whose first frame went raw.
    raw_blob: Option<Digest>,
}

impl Pipe<'_> {
    fn encoding(&self) -> usize {
        (self.queue.iter())
            .filter(|p| !matches!(p, Pending::Ready(_)))
            .count()
    }

    fn push(&mut self, p: Pending) -> Result<(), SendError> {
        self.queue.push_back(p);
        while self.encoding() > self.threads.max(1) || self.queue.len() > self.threads + 2 {
            self.pop()?;
        }
        Ok(())
    }

    /// Wait for the encoding of the frame pushed last, if it is a blob's first: a blob whose
    /// first frame stays raw sends the rest raw.
    fn settle_first(&mut self) -> Result<(), SendError> {
        let Some(Pending::Blob {
            digest,
            offset,
            last,
            first: true,
            ..
        }) = self.queue.back()
        else {
            return Ok(());
        };
        let (digest, offset, last) = (*digest, *offset, *last);
        let Some(Pending::Blob { rx, .. }) = self.queue.pop_back() else {
            unreachable!("matched above");
        };
        let (enc, data) = rx
            .recv()
            .map_err(|_| SendError::Emit(io::Error::other("a compression thread failed")))?;
        if enc == Enc::Raw && !last {
            self.raw_blob = Some(digest);
        }
        self.queue.push_back(Pending::Ready(Frame::Blob {
            digest,
            offset,
            enc,
            data,
            last,
        }));
        Ok(())
    }

    /// Emit the first frame, waiting for its encoding.
    fn pop(&mut self) -> Result<(), SendError> {
        let Some(p) = self.queue.pop_front() else {
            return Ok(());
        };
        let gone = || SendError::Emit(io::Error::other("a compression thread failed"));
        let frame = match p {
            Pending::Ready(f) => f,
            Pending::Blob {
                digest,
                offset,
                last,
                rx,
                first,
            } => {
                let (enc, data) = rx.recv().map_err(|_| gone())?;
                if first && enc == Enc::Raw && !last {
                    self.raw_blob = Some(digest);
                }
                Frame::Blob {
                    digest,
                    offset,
                    enc,
                    data,
                    last,
                }
            }
            Pending::Blobs { items, rx } => {
                let (enc, data) = rx.recv().map_err(|_| gone())?;
                Frame::Blobs { enc, items, data }
            }
        };
        self.count(&frame);
        Sharing::aside(|| (self.emit)(frame)).map_err(SendError::Emit)
    }

    fn count(&mut self, f: &Frame) {
        match f {
            Frame::Blob { enc, data, .. } | Frame::Blobs { enc, data, .. } => {
                self.moved.plain += plain_len(*enc, data);
                self.moved.wire += data.len() as u64;
            }
            Frame::Missing(_) => {}
        }
    }

    fn finish(&mut self) -> Result<(), SendError> {
        while !self.queue.is_empty() {
            self.pop()?;
        }
        Ok(())
    }
}

/// Up to `n` bytes from `r` (fewer only at its end).
fn read_up_to(r: &mut dyn Read, n: u64) -> io::Result<Vec<u8>> {
    let mut buf = Vec::with_capacity(n.min(BLOB_CHUNK as u64) as usize);
    r.take(n).read_to_end(&mut buf)?;
    Ok(buf)
}

/// Send `list` (each a digest and the plaintext offset to send it from) through `emit`, in
/// order: each blob `open` gives a reader for, from its offset, as [`Frame::Blob`] frames of
/// at most [`BLOB_CHUNK`] plaintext bytes; consecutive ones sent whole of at most
/// [`SMALL_BLOB`] bytes together as [`Frame::Blobs`] frames of at most [`BLOB_CHUNK`]; one
/// `open` gives none for as [`Frame::Missing`]. A reader reads the blob from its start. With
/// `verify`, every byte read is hashed and a blob that does not hash to its digest fails
/// `Changed` before its last frame goes. Frames are encoded as `enc` says, at most
/// `enc.threads` at once on the shared pool, and emitted in order.
pub fn send<'r>(
    list: &[(Digest, u64)],
    open: &mut dyn FnMut(usize) -> io::Result<Option<Box<dyn Read + 'r>>>,
    verify: bool,
    enc: &Encoding<'_>,
    emit: &mut dyn FnMut(Frame) -> io::Result<()>,
) -> Result<Moved, SendError> {
    let _sharing = Sharing::new();
    let mut pipe = Pipe {
        queue: VecDeque::new(),
        threads: enc.threads.max(1),
        emit,
        moved: Moved::default(),
        raw_blob: None,
    };
    let mut batch: Vec<(Digest, u32)> = Vec::new();
    let mut batch_data: Vec<u8> = Vec::new();
    let flush = |pipe: &mut Pipe<'_>, batch: &mut Vec<(Digest, u32)>, data: &mut Vec<u8>| {
        let items = std::mem::take(batch);
        let data = std::mem::take(data);
        match items.as_slice() {
            [] => Ok(()),
            [(d, _)] => {
                let level = (enc.level)(profile_of(&data));
                pipe.push(Pending::Blob {
                    digest: *d,
                    offset: 0,
                    last: true,
                    rx: encode_on_pool(level, data),
                    first: true,
                })
            }
            _ => {
                let level = (enc.level)(profile_of(&data));
                pipe.push(Pending::Blobs {
                    items,
                    rx: encode_on_pool(level, data),
                })
            }
        }
    };
    for (i, (d, from)) in list.iter().enumerate() {
        let plan = |level| (enc.bases).map(|b| b.plan(i, level)).unwrap_or_default();
        let mut r = match open(i).map_err(|e| SendError::Read(*d, e))? {
            Some(r) => r,
            None => {
                flush(&mut pipe, &mut batch, &mut batch_data)?;
                pipe.push(Pending::Ready(Frame::Missing(*d)))?;
                continue;
            }
        };
        let mut h = verify.then(blake3::Hasher::new);
        let read_err = |e| SendError::Read(*d, e);
        if *from == 0 {
            let head = read_up_to(&mut r, SMALL_BLOB + 1).map_err(read_err)?;
            if head.len() as u64 <= SMALL_BLOB {
                if let Some(h) = &mut h
                    && h.update(&head).finalize().as_bytes() != d
                {
                    return Err(SendError::Changed(*d));
                }
                if batch_data.len() + head.len() > BLOB_CHUNK {
                    flush(&mut pipe, &mut batch, &mut batch_data)?;
                }
                batch.push((*d, head.len() as u32));
                batch_data.extend_from_slice(&head);
                continue;
            }
            flush(&mut pipe, &mut batch, &mut batch_data)?;
            let plan = plan((enc.level)(profile_of(&head)));
            let mut r = io::Cursor::new(head).chain(r);
            send_one(&mut pipe, d, 0, &mut r, h, enc, &plan)?;
        } else {
            flush(&mut pipe, &mut batch, &mut batch_data)?;
            let prefix = match &mut h {
                Some(h) => io::copy(&mut (&mut r).take(*from), h),
                None => io::copy(&mut (&mut r).take(*from), &mut io::sink()),
            }
            .map_err(read_err)?;
            if prefix != *from {
                return Err(SendError::Changed(*d));
            }
            send_one(
                &mut pipe,
                d,
                *from,
                &mut r,
                h,
                enc,
                &plan((enc.level)(Profile::Binary)),
            )?;
        }
    }
    flush(&mut pipe, &mut batch, &mut batch_data)?;
    pipe.finish()?;
    Ok(pipe.moved)
}

/// Send blob `d` from plaintext offset `from`, read from `r`, as frames of at most
/// [`BLOB_CHUNK`] bytes into `pipe`: the ranges of `plan`'s spans as [`Enc::Ref`] frames, the
/// rest encoded, against `plan`'s delta when it has one. `h`, if given, has hashed the bytes
/// before `from`.
fn send_one(
    pipe: &mut Pipe<'_>,
    d: &Digest,
    from: u64,
    r: &mut dyn Read,
    mut h: Option<blake3::Hasher>,
    enc: &Encoding<'_>,
    plan: &Plan,
) -> Result<(), SendError> {
    let read_err = |e| SendError::Read(*d, e);
    // The most bytes from `at` that go as one frame, and the span they lie in, if any.
    let piece = |at: u64| -> (u64, Option<&Span>) {
        let chunk = BLOB_CHUNK as u64;
        for s in &plan.spans {
            if at < s.at {
                return ((s.at - at).min(chunk), None);
            }
            if at < s.at + s.len {
                return ((s.at + s.len - at).min(chunk), Some(s));
            }
        }
        (chunk, None)
    };
    let mut offset = from;
    let (mut want, mut span) = piece(offset);
    let mut chunk = read_up_to(r, want).map_err(read_err)?;
    let mut level = None;
    let mut first = true;
    loop {
        let len = chunk.len() as u64;
        let (next_want, next_span) = piece(offset + len);
        let next = if len == want {
            read_up_to(r, next_want).map_err(read_err)?
        } else {
            Vec::new()
        };
        let last = next.is_empty();
        if let Some(h) = &mut h {
            h.update(&chunk);
            if last && h.finalize().as_bytes() != d {
                return Err(SendError::Changed(*d));
            }
        }
        match span {
            Some(s) => pipe.push(Pending::Ready(Frame::Blob {
                digest: *d,
                offset,
                enc: Enc::Ref {
                    base: s.base,
                    at: s.base_at + (offset - s.at),
                    len: len as u32,
                },
                data: Vec::new(),
                last,
            }))?,
            None => {
                let l = *level.get_or_insert_with(|| (enc.level)(profile_of(&chunk)));
                // Against a base, each frame is tried whatever the first one gave.
                let l = if pipe.raw_blob == Some(*d) && plan.delta.is_none() {
                    0
                } else {
                    l
                };
                let rx = match (&plan.delta, enc.bases) {
                    (Some(delta), Some(bases)) if l > 0 && !chunk.is_empty() => {
                        let (at, n) = delta.prefix_for(offset);
                        let taken = room().take(len + n);
                        match bases.read(&delta.base, at, n) {
                            Ok(prefix) => {
                                encode_delta_on_pool(l, chunk, delta.base, at, prefix, taken)
                            }
                            Err(_) => {
                                // Given back first: it takes its own.
                                drop(taken);
                                encode_on_pool(l, chunk)
                            }
                        }
                    }
                    _ => encode_on_pool(l, chunk),
                };
                pipe.push(Pending::Blob {
                    digest: *d,
                    offset,
                    last,
                    rx,
                    first,
                })?;
                if first && !last && l > 0 {
                    pipe.settle_first()?;
                }
                first = false;
            }
        }
        if last {
            if pipe.raw_blob == Some(*d) {
                pipe.raw_blob = None;
            }
            return Ok(());
        }
        offset += len;
        chunk = next;
        (want, span) = (next_want, next_span);
    }
}

/// A blob to receive: its digest, its plaintext size, and the offset it is sent from (what the
/// receiver has of it already).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Want {
    pub digest: Digest,
    pub size: u64,
    pub from: u64,
}

/// Receives the blobs of a list, in order, into a store: each frame is checked against the
/// blob it must belong to, decoded, and written; each blob is verified as it ends.
pub struct Incoming<'s> {
    store: &'s Store,
    list: Vec<Want>,
    next: usize,
    /// The blob being received: its writer and the plaintext offset reached.
    cur: Option<(BlobWriter<'s>, u64)>,
    /// The base blob read last for an [`Enc::Ref`] or [`Enc::Delta`] frame, and its offset.
    base: Option<(Digest, BlobReader, u64)>,
    /// The only blobs frames may go against, when set ([`Incoming::against`]), and the blob
    /// whose frames are being dropped.
    allowed: Option<HashSet<Digest>>,
    dropping: Option<Digest>,
    /// The machine that sends the blobs on its own ([`Incoming::sent_by`]).
    sender: Option<[u8; 16]>,
    /// The blobs dropped: they came against a blob not allowed, or one the store lacks.
    pub dropped: Vec<Digest>,
    /// Plaintext bytes received.
    pub plain: u64,
    /// Encoded bytes received.
    pub wire: u64,
}

impl<'s> Incoming<'s> {
    pub fn new(store: &'s Store, list: Vec<Want>) -> Incoming<'s> {
        Incoming {
            store,
            list,
            next: 0,
            cur: None,
            base: None,
            allowed: None,
            dropping: None,
            sender: None,
            dropped: Vec::new(),
            plain: 0,
            wire: 0,
        }
    }

    /// Frames go against `allowed` only, and the blobs received: a blob with a frame against
    /// another blob, or against one the store lacks, is dropped whole (its frames read and
    /// let go) and named in [`Incoming::dropped`].
    pub fn against(mut self, allowed: HashSet<Digest>) -> Self {
        self.allowed = Some(allowed);
        self
    }

    /// The blobs are `sender`'s, sent on its own rather than pulled here: one that breaks off
    /// is kept as its partial ([`Store::blob_writer_from`]).
    pub fn sent_by(mut self, sender: [u8; 16]) -> Self {
        self.sender = Some(sender);
        self
    }

    /// The blobs frames may go against now ([`Incoming::against`]): those allowed and those
    /// received.
    pub fn into_allowed(self) -> HashSet<Digest> {
        self.allowed.unwrap_or_default()
    }

    /// Whether a frame against `base` is let go ([`Incoming::against`]).
    fn refused(&self, base: &Digest) -> bool {
        self.allowed
            .as_ref()
            .is_some_and(|a| !a.contains(base) || !self.store.has_blob(base))
    }

    /// Blob `d` is in the store now.
    fn got(&mut self, d: Digest) {
        if let Some(a) = &mut self.allowed {
            a.insert(d);
        }
    }

    /// Every blob was received (or skipped).
    pub fn done(&self) -> bool {
        self.next >= self.list.len()
    }

    /// The blob expected next.
    pub fn expected(&self) -> Option<&Want> {
        self.list.get(self.next)
    }

    /// The blob expected next is not coming ([`Frame::Missing`]): its part received so far
    /// goes. `InvalidData` if it is not the one expected.
    pub fn skip(&mut self, d: &Digest) -> io::Result<()> {
        match self.expected() {
            Some(w) if w.digest == *d => {
                self.cur = None;
                self.dropping = None;
                self.next += 1;
                Ok(())
            }
            Some(w) => Err(invalid(format!(
                "expected blob {}, got {}'s absence",
                hex(&w.digest),
                hex(d)
            ))),
            None => Err(invalid(format!("blob {} was not asked for", hex(d)))),
        }
    }

    /// Take frame `f`. Returns the blobs it completed, each verified and stored. A frame that
    /// is not the next one expected, a blob longer or shorter than its size, a frame that does
    /// not decode within its bounds, or a blob that fails its digest is `InvalidData`; a batch
    /// stores the blobs of it that pass before that error.
    pub fn take(&mut self, f: Frame) -> io::Result<Vec<Digest>> {
        match f {
            Frame::Blob {
                digest,
                offset,
                enc,
                data,
                last,
            } => self.blob(digest, offset, enc, data, last),
            Frame::Blobs { enc, items, data } => self.blobs(enc, items, data),
            Frame::Missing(d) => self.skip(&d).map(|()| Vec::new()),
        }
    }

    fn blob(
        &mut self,
        digest: Digest,
        offset: u64,
        enc: Enc,
        data: Vec<u8>,
        last: bool,
    ) -> io::Result<Vec<Digest>> {
        let w = *self
            .expected()
            .ok_or_else(|| invalid(format!("blob {} was not asked for", hex(&digest))))?;
        if w.digest != digest {
            return Err(invalid(format!(
                "expected blob {}, got blob {}",
                hex(&w.digest),
                hex(&digest)
            )));
        }
        // Such frames could follow one another without end.
        if !last && plain_len(enc, &data) == 0 {
            return Err(invalid(format!(
                "blob {} came as an empty frame that does not end it",
                hex(&digest)
            )));
        }
        let against = match enc {
            Enc::Ref { base, .. } | Enc::Delta { base, .. } => Some(base),
            _ => None,
        };
        if self.dropping != Some(digest) && against.is_some_and(|b| self.refused(&b)) {
            self.cur = None;
            self.dropping = Some(digest);
            self.dropped.push(digest);
        }
        if self.dropping == Some(digest) {
            self.wire += data.len() as u64;
            if last {
                self.dropping = None;
                self.next += 1;
            }
            return Ok(Vec::new());
        }
        if self.cur.is_none() {
            self.cur = Some((
                (self.store).blob_writer_from(w.digest, w.size, w.from, self.sender)?,
                w.from,
            ));
        }
        let at = self.cur.as_ref().expect("set above").1;
        if offset != at {
            return Err(invalid(format!(
                "blob {} came at offset {offset}, not {at}",
                hex(&digest)
            )));
        }
        let left = w.size.saturating_sub(at);
        self.wire += data.len() as u64;
        let max = left.min(BLOB_CHUNK as u64);
        let plain = match enc {
            Enc::Ref { base, at, len } if data.is_empty() && u64::from(len) <= max => {
                Self::read_base(self.store, &mut self.base, &base, at, u64::from(len))?
            }
            Enc::Delta { base, at, len, raw }
                if u64::from(raw) <= max && u64::from(len) <= DELTA_PREFIX_MAX =>
            {
                let prefix =
                    Self::read_base(self.store, &mut self.base, &base, at, u64::from(len))?;
                decode_delta(&data, raw, &prefix)?
            }
            Enc::Ref { .. } | Enc::Delta { .. } => {
                return Err(invalid(format!(
                    "blob {} came as a frame past its bounds",
                    hex(&digest)
                )));
            }
            _ => decode(enc, data, max)?,
        };
        let (writer, at) = self.cur.as_mut().expect("set above");
        *at += plain.len() as u64;
        if last && *at != w.size {
            return Err(invalid(format!(
                "blob {} is not its {} bytes",
                hex(&digest),
                w.size
            )));
        }
        writer.write(&plain)?;
        self.plain += plain.len() as u64;
        if !last {
            return Ok(Vec::new());
        }
        let (writer, _) = self.cur.take().expect("set above");
        self.next += 1;
        writer.finish()?;
        self.got(digest);
        Ok(vec![digest])
    }

    /// `len` bytes of blob `d` of the store from `at`, through `cache` (the base read last,
    /// read on from where it stopped when it can be). A base the store lacks, or one too
    /// short, is `InvalidData`.
    fn read_base(
        store: &Store,
        cache: &mut Option<(Digest, BlobReader, u64)>,
        d: &Digest,
        at: u64,
        len: u64,
    ) -> io::Result<Vec<u8>> {
        let lacks = |e: io::Error| invalid(format!("base blob {}: {e}", hex(d)));
        let reuse = matches!(cache, Some((c, _, pos)) if c == d && *pos <= at);
        if !reuse {
            *cache = Some((*d, store.open_blob(d).map_err(lacks)?, 0));
        }
        let (_, r, pos) = cache.as_mut().expect("set above");
        r.skip(at - *pos).map_err(lacks)?;
        *pos = at;
        let mut out = Vec::with_capacity(len as usize);
        (&mut *r).take(len).read_to_end(&mut out).map_err(lacks)?;
        *pos += out.len() as u64;
        if out.len() as u64 != len {
            return Err(invalid(format!(
                "base blob {} has no {len} bytes at {at}",
                hex(d)
            )));
        }
        Ok(out)
    }

    fn blobs(
        &mut self,
        enc: Enc,
        items: Vec<(Digest, u32)>,
        data: Vec<u8>,
    ) -> io::Result<Vec<Digest>> {
        if self.cur.is_some() || self.dropping.is_some() {
            return Err(invalid("a batch of blobs inside a blob".into()));
        }
        if items.is_empty() {
            return Err(invalid("a batch of no blobs".into()));
        }
        let wants = self
            .list
            .get(self.next..self.next + items.len())
            .unwrap_or(&[]);
        if wants.len() != items.len()
            || (wants.iter().zip(&items))
                .any(|(w, (d, n))| w.digest != *d || w.from != 0 || w.size != u64::from(*n))
        {
            return Err(invalid(
                "a batch of blobs that are not the ones asked for next".into(),
            ));
        }
        let total: u64 = items.iter().map(|(_, n)| u64::from(*n)).sum();
        if total > BLOB_CHUNK as u64 || plain_len(enc, &data) != total {
            return Err(invalid(format!(
                "a batch of blobs whose lengths add up to {total}, not its {} bytes",
                plain_len(enc, &data)
            )));
        }
        self.wire += data.len() as u64;
        let plain = decode(enc, data, total)?;
        if plain.len() as u64 != total {
            return Err(invalid("a batch of blobs cut short".into()));
        }
        self.plain += total;
        self.next += items.len();
        let mut done = Vec::with_capacity(items.len());
        let mut bad = None;
        let mut at = 0usize;
        for (d, n) in &items {
            let bytes = &plain[at..at + *n as usize];
            at += *n as usize;
            let stored = self
                .store
                .blob_writer(*d)
                .and_then(|mut w| w.write(bytes).and_then(|()| w.finish()));
            match stored {
                Ok(()) => done.push(*d),
                Err(e) if e.kind() == io::ErrorKind::InvalidData => {
                    bad.get_or_insert(e);
                }
                Err(e) => return Err(e),
            }
        }
        for d in &done {
            self.got(*d);
        }
        match bad {
            Some(e) => Err(e),
            None => Ok(done),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy(mb_s: f64, cores: u32, metered: bool) -> Policy {
        Policy {
            bandwidth: mb_s * 1e6,
            sender_cores: cores,
            receiver_cores: 1,
            metered,
        }
    }

    #[test]
    fn levels_follow_the_threshold_table() {
        let l = |mb, cores, metered| choose_level(&policy(mb, cores, metered), Profile::Binary);
        assert_eq!(l(5000.0, 1, false), 0);
        assert_eq!(l(800.0, 1, false), 0);
        assert_eq!(l(600.0, 1, false), 1);
        assert_eq!(l(140.0, 1, false), 1);
        assert_eq!(l(120.0, 1, false), 3);
        assert_eq!(l(40.0, 1, false), 3);
        assert_eq!(l(30.0, 1, false), 6);
        assert_eq!(l(2.0, 1, false), 6);
        assert_eq!(l(2.0, 1, true), 9);
        assert_eq!(l(20.0, 1, true), 9);
        // Four cores sending, one receiving: raw past the decoder's 1.5 GB/s, level 3 to
        // about 340 MB/s, 6 to about 138.
        assert_eq!(l(1600.0, 4, false), 0);
        assert_eq!(l(1300.0, 4, false), 1);
        assert_eq!(l(200.0, 4, false), 3);
        assert_eq!(l(100.0, 4, false), 6);
        // Text compresses better: level 6 from higher rates.
        let t = |mb| choose_level(&policy(mb, 1, false), Profile::Text);
        assert_eq!(t(20.0), 6);
        assert_eq!(t(5000.0), 0);
    }

    #[test]
    fn profiles_by_first_bytes() {
        assert_eq!(profile_of(b"!<arch>\n"), Profile::Binary);
        assert_eq!(profile_of(b"rust\0\0\0\x09"), Profile::Binary);
        assert_eq!(profile_of(&[0xcf, 0xfa, 0xed, 0xfe, 1]), Profile::Binary);
        assert_eq!(profile_of(b"\x7fELF\x02"), Profile::Binary);
        assert_eq!(profile_of(b"MZ\x90\0"), Profile::Binary);
        assert_eq!(profile_of(b"fn main() {}\n"), Profile::Text);
        assert_eq!(profile_of("/t/x.d: src/é.rs".as_bytes()), Profile::Text);
        // A multi-byte character cut at the end is still text.
        assert_eq!(profile_of(&"aé".as_bytes()[..2]), Profile::Text);
        assert_eq!(profile_of(&[0xff, 0xfe, 0, 1]), Profile::Binary);
    }

    fn compressible(n: usize) -> Vec<u8> {
        (0..n).map(|i| (i % 251) as u8 ^ (i / 4096) as u8).collect()
    }

    fn random(n: usize) -> Vec<u8> {
        let mut v = vec![0u8; n];
        getrandom::getrandom(&mut v).unwrap();
        v
    }

    #[test]
    fn frames_round_trip_raw_and_compressed() {
        for level in [0, 1, 3, 6, 9] {
            let plain = compressible(1 << 20);
            let (enc, data) = encode(level, plain.clone());
            if level == 0 {
                assert_eq!(enc, Enc::Raw);
            } else {
                assert_eq!(enc, Enc::Zstd { raw: 1 << 20 });
                assert!(data.len() < plain.len() / 4, "{level}: {}", data.len());
            }
            assert_eq!(decode(enc, data, 1 << 20).unwrap(), plain);
        }
    }

    #[test]
    fn incompressible_frames_stay_raw() {
        let plain = random(1 << 20);
        let (enc, data) = encode(3, plain.clone());
        assert_eq!(enc, Enc::Raw);
        assert_eq!(data, plain);
        // Saving under 3%: raw.
        let mut mostly = random(1 << 20);
        mostly[..20 << 10].fill(0);
        assert_eq!(encode(3, mostly).0, Enc::Raw);
    }

    #[test]
    fn frames_past_their_bounds_are_refused() {
        let plain = compressible(1 << 20);
        let (enc, data) = encode(3, plain);
        // More than the blob has left.
        let e = decode(enc, data.clone(), (1 << 20) - 1).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData);
        // A stated size that is not the frame's.
        let e = decode(Enc::Zstd { raw: (1 << 20) - 1 }, data.clone(), 1 << 21).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData, "{e}");
        // Cut short.
        let e = decode(enc, data[..data.len() - 9].to_vec(), 1 << 20).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData, "{e}");
        // A raw frame larger than allowed.
        assert!(decode(Enc::Raw, vec![0; 10], 9).is_err());
    }

    #[test]
    fn a_frame_needing_a_larger_window_is_refused() {
        use zstd::zstd_safe::CParameter;
        let plain = compressible(40 << 20);
        let mut c = zstd::bulk::Compressor::new(3).unwrap();
        c.set_parameter(CParameter::WindowLog(25)).unwrap();
        let data = c.compress(&plain).unwrap();
        let e = decode(Enc::Zstd { raw: 40 << 20 }, data, 40 << 20).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData, "{e}");
    }

    #[test]
    fn a_frame_of_no_stated_size_is_refused() {
        use zstd::zstd_safe::CParameter;
        let plain = compressible(1 << 16);
        let mut c = zstd::bulk::Compressor::new(3).unwrap();
        c.set_parameter(CParameter::ContentSizeFlag(false)).unwrap();
        let data = c.compress(&plain).unwrap();
        assert!(decode(Enc::Zstd { raw: 1 << 16 }, data, 1 << 16).is_err());
    }

    fn store() -> (tempfile::TempDir, Store) {
        let td = tempfile::tempdir().unwrap();
        let s = Store::open(td.path(), u64::MAX).unwrap();
        (td, s)
    }

    fn digest(b: &[u8]) -> Digest {
        *blake3::hash(b).as_bytes()
    }

    /// Send `blobs` at `level` and receive them into a fresh store; returns the frames and
    /// the store.
    fn round_trip(blobs: &[Vec<u8>], level: i8) -> (Vec<Frame>, tempfile::TempDir, Store) {
        let list: Vec<(Digest, u64)> = blobs.iter().map(|b| (digest(b), 0)).collect();
        let mut frames = Vec::new();
        let lv = move |_: Profile| level;
        let enc = Encoding {
            level: &lv,
            threads: 2,
            bases: None,
        };
        let moved = send(
            &list,
            &mut |i| {
                Ok(Some(
                    Box::new(io::Cursor::new(blobs[i].clone())) as Box<dyn Read>
                ))
            },
            true,
            &enc,
            &mut |f| {
                frames.push(f);
                Ok(())
            },
        )
        .unwrap();
        let total: u64 = blobs.iter().map(|b| b.len() as u64).sum();
        assert_eq!(moved.plain, total);
        let (td, s) = store();
        let wants = blobs
            .iter()
            .map(|b| Want {
                digest: digest(b),
                size: b.len() as u64,
                from: 0,
            })
            .collect();
        let mut inc = Incoming::new(&s, wants);
        let mut done = Vec::new();
        for f in frames.clone() {
            done.extend(inc.take(f).unwrap());
        }
        assert!(inc.done());
        assert_eq!(inc.plain, total);
        drop(inc);
        assert_eq!(done.len(), blobs.len());
        for b in blobs {
            assert!(s.has_blob_sized(&digest(b), b.len() as u64));
        }
        (frames, td, s)
    }

    #[test]
    fn small_blobs_go_together_and_large_ones_in_chunks() {
        let blobs = vec![
            b"fn a() {}\n".to_vec(),
            b"fn b() {}\n".to_vec(),
            compressible(9 << 20),
            b"".to_vec(),
            b"x".to_vec(),
        ];
        for level in [0, 3] {
            let (frames, _td, _s) = round_trip(&blobs, level);
            let kinds: Vec<String> = frames
                .iter()
                .map(|f| match f {
                    Frame::Blob { offset, last, .. } => {
                        format!("blob@{offset}{}", if *last { "." } else { "" })
                    }
                    Frame::Blobs { items, .. } => format!("blobs{}", items.len()),
                    Frame::Missing(_) => "missing".into(),
                })
                .collect();
            assert_eq!(
                kinds,
                [
                    "blobs2",
                    "blob@0",
                    "blob@4194304",
                    "blob@8388608.",
                    "blobs2"
                ],
                "{level}"
            );
        }
    }

    #[test]
    fn a_blob_whose_first_frame_stays_raw_goes_raw() {
        let mut big = random(9 << 20);
        big[5 << 20..].fill(7);
        let (frames, _td, _s) = round_trip(&[big], 3);
        for f in &frames {
            let Frame::Blob { enc, .. } = f else { panic!() };
            assert_eq!(*enc, Enc::Raw);
        }
    }

    #[test]
    fn a_changed_blob_sends_no_last_frame() {
        let b = compressible(5 << 20);
        let list = [(digest(b"other"), 0)];
        let mut lasts = 0;
        let r = send(
            &list,
            &mut |_| Ok(Some(Box::new(io::Cursor::new(b.clone())) as Box<dyn Read>)),
            true,
            &Encoding::raw(),
            &mut |f| {
                lasts += matches!(f, Frame::Blob { last: true, .. }) as u32;
                Ok(())
            },
        );
        assert!(matches!(r, Err(SendError::Changed(_))));
        assert_eq!(lasts, 0);
    }

    #[test]
    fn a_batch_that_does_not_add_up_is_refused() {
        let (_td, s) = store();
        let (a, b) = (b"aaaa".to_vec(), b"bbbbbb".to_vec());
        let wants = vec![
            Want {
                digest: digest(&a),
                size: 4,
                from: 0,
            },
            Want {
                digest: digest(&b),
                size: 6,
                from: 0,
            },
        ];
        let mut inc = Incoming::new(&s, wants.clone());
        let e = inc
            .take(Frame::Blobs {
                enc: Enc::Raw,
                items: vec![(digest(&a), 4), (digest(&b), 6)],
                data: b"aaaabbbbb".to_vec(),
            })
            .unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData);
        // Lengths that are not the sizes asked for.
        let mut inc = Incoming::new(&s, wants);
        assert!(
            inc.take(Frame::Blobs {
                enc: Enc::Raw,
                items: vec![(digest(&a), 3), (digest(&b), 7)],
                data: b"aaaabbbbbb".to_vec(),
            })
            .is_err()
        );
    }

    /// A frame that moves nothing on is refused, also while its blob is being dropped: a peer
    /// sending them would hold the transfer for good. An empty blob is one empty frame, its last.
    #[test]
    fn a_frame_that_brings_nothing_is_refused() {
        let (_td, s) = store();
        let want = |b: &[u8]| Want {
            digest: digest(b),
            size: b.len() as u64,
            from: 0,
        };
        let part = |w: Want, enc, last| Frame::Blob {
            digest: w.digest,
            offset: 0,
            enc,
            data: vec![],
            last,
        };
        let refused = |inc: &mut Incoming, f: Frame| {
            let e = inc.take(f).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::InvalidData, "{e}");
        };
        let w = want(b"aaaa");
        let mut inc = Incoming::new(&s, vec![w]);
        let batch = Frame::Blobs {
            enc: Enc::Raw,
            items: vec![],
            data: vec![],
        };
        refused(&mut inc, batch);
        refused(&mut inc, part(w, Enc::Raw, false));

        let of_base = |len| Enc::Ref {
            base: [9; 32],
            at: 0,
            len,
        };
        let mut inc = Incoming::new(&s, vec![w]).against(HashSet::new());
        assert!(inc.take(part(w, of_base(4), false)).unwrap().is_empty());
        assert_eq!(inc.dropped, [w.digest]);
        refused(&mut inc, part(w, of_base(0), false));

        let none = want(b"");
        let mut inc = Incoming::new(&s, vec![none]);
        let got = inc.take(part(none, Enc::Raw, true)).unwrap();
        assert_eq!(got, [none.digest]);
        assert!(inc.done());
    }

    #[test]
    fn a_batch_with_one_wrong_blob_stores_the_others() {
        let (_td, s) = store();
        let (a, b, c) = (b"aaaa".to_vec(), b"bbbb".to_vec(), b"cccc".to_vec());
        let wants: Vec<Want> = [&a, &b, &c]
            .iter()
            .map(|x| Want {
                digest: digest(x),
                size: 4,
                from: 0,
            })
            .collect();
        let mut inc = Incoming::new(&s, wants);
        let e = inc
            .take(Frame::Blobs {
                enc: Enc::Raw,
                items: vec![(digest(&a), 4), (digest(&b), 4), (digest(&c), 4)],
                data: b"aaaaBBBBcccc".to_vec(),
            })
            .unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData);
        assert!(e.to_string().contains(&hex(&digest(&b))), "{e}");
        assert!(s.has_blob_sized(&digest(&a), 4));
        assert!(!s.has_blob(&digest(&b)));
        assert!(s.has_blob_sized(&digest(&c), 4));
    }

    #[test]
    fn a_chunk_past_the_blob_or_out_of_place_is_refused() {
        let (_td, s) = store();
        let b = compressible(100);
        let w = Want {
            digest: digest(&b),
            size: 100,
            from: 0,
        };
        let mut inc = Incoming::new(&s, vec![w]);
        let (enc, data) = encode(3, compressible(200));
        let e = inc
            .take(Frame::Blob {
                digest: w.digest,
                offset: 0,
                enc,
                data,
                last: true,
            })
            .unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData);
        let mut inc = Incoming::new(&s, vec![w]);
        let e = inc
            .take(Frame::Blob {
                digest: w.digest,
                offset: 4,
                enc: Enc::Raw,
                data: b.clone(),
                last: true,
            })
            .unwrap_err();
        assert!(e.to_string().contains("offset"), "{e}");
    }

    /// A chunk compressed against an earlier version of itself takes a few bytes, and only
    /// that version gives it back.
    #[test]
    fn delta_frames_round_trip() {
        let old = random(6 << 20);
        let mut new = old[1 << 20..5 << 20].to_vec();
        new[1000..1010].fill(7);
        let z = encode_delta(3, &new, &old).unwrap();
        assert!(z.len() < 16 << 10, "{} bytes", z.len());
        assert_eq!(decode_delta(&z, new.len() as u32, &old).unwrap(), new);
        let other = decode_delta(&z, new.len() as u32, &random(6 << 20));
        assert!(other.is_err() || other.unwrap() != new);
        assert!(
            decode(
                Enc::Delta {
                    base: [0; 32],
                    at: 0,
                    len: 0,
                    raw: 1
                },
                z,
                1 << 20
            )
            .is_err()
        );
    }

    /// A part encoded against an earlier version goes as a delta frame that decodes against
    /// that version's bytes; raw, or with no earlier version, it goes as before.
    #[test]
    fn parts_go_against_an_earlier_version() {
        let old = random(900 << 10);
        let mut new = old.clone();
        new[500..510].fill(7);
        let d = digest(&old);
        let read = |b: &Digest, at: u64, len: u64| -> io::Result<Vec<u8>> {
            assert_eq!(*b, d);
            Ok(old[at as usize..(at + len) as usize].to_vec())
        };
        let (enc, z) = encode_against(3, new.clone(), 0, Some((d, &old)));
        assert!(
            matches!(enc, Enc::Delta { base, .. } if base == d),
            "{enc:?}"
        );
        assert!(z.len() < 4 << 10, "{} bytes", z.len());
        assert_eq!(
            decode_against(enc, z, BLOB_CHUNK as u64, &read).unwrap(),
            new
        );
        let short = |_: &Digest, _: u64, _: u64| Ok(Vec::new());
        let (enc, z) = encode_against(3, new.clone(), 0, Some((d, &old)));
        assert!(decode_against(enc, z, BLOB_CHUNK as u64, &short).is_err());
        for (level, base) in [(0, Some((d, &old[..]))), (3, None)] {
            let (enc, z) = encode_against(level, new.clone(), 0, base);
            assert!(!matches!(enc, Enc::Delta { .. }));
            assert_eq!(
                decode_against(enc, z, BLOB_CHUNK as u64, &read).unwrap(),
                new
            );
        }
    }

    /// Plans over in-memory blobs.
    struct Mem {
        plan: Plan,
        blobs: Vec<Vec<u8>>,
    }

    impl Bases for Mem {
        fn plan(&self, _: usize, _: i8) -> Plan {
            self.plan.clone()
        }

        fn read(&self, d: &Digest, at: u64, len: u64) -> io::Result<Vec<u8>> {
            let b = (self.blobs.iter())
                .find(|b| digest(b) == *d)
                .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
            Ok(b[at as usize..(at + len) as usize].to_vec())
        }
    }

    fn put(s: &Store, b: &[u8]) {
        let mut w = s.blob_writer(digest(b)).unwrap();
        w.write(b).unwrap();
        w.finish().unwrap();
    }

    /// Send `blob` with `bases` at level 3: its frames.
    fn send_with(blob: &[u8], bases: &Mem) -> Vec<Frame> {
        let mut frames = Vec::new();
        let enc = Encoding {
            level: &|_| 3,
            threads: 2,
            bases: Some(bases),
        };
        send(
            &[(digest(blob), 0)],
            &mut |_| {
                Ok(Some(
                    Box::new(io::Cursor::new(blob.to_vec())) as Box<dyn Read>
                ))
            },
            true,
            &enc,
            &mut |f| {
                frames.push(f);
                Ok(())
            },
        )
        .unwrap();
        frames
    }

    /// However many transfers send against earlier versions at once, what their frames hold on
    /// the pool stays within its room, and all of them end.
    #[test]
    fn transfers_at_once_share_the_pools_room() {
        let old = compressible(20 << 20);
        let mut new = old.clone();
        new[10 << 20..(10 << 20) + 64].fill(1);
        let d = digest(&new);
        let bases = Mem {
            plan: Plan {
                spans: Vec::new(),
                delta: Some(Delta {
                    base: [1; 32],
                    len: old.len() as u64,
                    moves: Vec::new(),
                }),
            },
            blobs: vec![old],
        };
        /// [`Mem`], its one blob by any digest.
        struct One<'a>(&'a Mem);
        impl Bases for One<'_> {
            fn plan(&self, i: usize, level: i8) -> Plan {
                self.0.plan(i, level)
            }
            fn read(&self, _: &Digest, at: u64, len: u64) -> io::Result<Vec<u8>> {
                Ok(self.0.blobs[0][at as usize..(at + len) as usize].to_vec())
            }
        }
        std::thread::scope(|sc| {
            for _ in 0..pool_threads() + 2 {
                sc.spawn(|| {
                    let one = One(&bases);
                    let enc = Encoding {
                        level: &|_| 1,
                        threads: usize::from(THREADS_MAX),
                        bases: Some(&one),
                    };
                    let open = &mut |_| Ok(Some(Box::new(io::Cursor::new(&new[..])) as Box<_>));
                    let moved = send(&[(d, 0)], open, false, &enc, &mut |_| Ok(())).unwrap();
                    assert_eq!(moved.plain, new.len() as u64);
                });
            }
        });
        let g = room().state.lock().unwrap();
        assert!(g.peak <= room().most, "{} of {}", g.peak, room().most);
        assert!(g.peak > room().most / 2, "{}: shared by many", g.peak);
    }

    /// Room is given in the order asked for, and what is larger than all of it goes alone.
    #[test]
    fn room_is_given_in_order_and_to_any_size() {
        let r = Room::new(10);
        let first = r.take(8);
        let order = Mutex::new(Vec::new());
        std::thread::scope(|sc| {
            for (i, bytes) in [(0, 30), (1, 1)] {
                let (r, order) = (&r, &order);
                sc.spawn(move || {
                    let _taken = r.take(bytes);
                    order.lock().unwrap().push(i);
                });
                while r.state.lock().unwrap().came < i + 2 {
                    std::thread::yield_now();
                }
            }
            assert!(order.lock().unwrap().is_empty(), "both wait");
            drop(first);
        });
        assert_eq!(*order.lock().unwrap(), [0, 1]);
        assert_eq!(r.state.lock().unwrap().held, 0);
    }

    /// Transfers that compress at once each count on their share of the pool's threads: a
    /// level one of them alone would gain by is too slow for eight. Those that wait for their
    /// wire take no share.
    #[test]
    fn the_level_follows_the_share_of_the_pool() {
        let p = policy(110.0, 4, false);
        let l = |threads, transfers| level_sharing(&p, Profile::Binary, threads, transfers);
        assert_eq!(l(4, 1), choose_level(&p, Profile::Binary));
        assert_eq!((l(4, 1), l(4, 4), l(4, 8)), (6, 3, 1));
        // A slow or metered wire is what limits them still.
        let slow = policy(5.0, 4, true);
        assert_eq!(level_sharing(&slow, Profile::Binary, 4, 8), 9);

        let all = std::sync::Barrier::new(8);
        std::thread::scope(|sc| {
            for _ in 0..8 {
                sc.spawn(|| {
                    let level = |_| {
                        all.wait();
                        assert!(SHARING.load(Ordering::Relaxed) >= 8);
                        let l = choose_level_here(&p, Profile::Binary);
                        assert!(l <= level_sharing(&p, Profile::Binary, pool_threads(), 8));
                        all.wait();
                        l
                    };
                    let enc = Encoding {
                        level: &level,
                        threads: 1,
                        bases: None,
                    };
                    let b = b"fn main() {}";
                    let open = &mut |_| Ok(Some(Box::new(io::Cursor::new(b)) as Box<_>));
                    send(&[(digest(b), 0)], open, false, &enc, &mut |_| Ok(())).unwrap();
                });
            }
        });
    }

    /// A blob made of a blob the receiver holds and an edited copy of another goes as
    /// references to the first and frames against the second, and is stored whole; without
    /// those bases there, it is refused.
    #[test]
    fn spans_go_as_references_and_the_rest_against_the_base() {
        let held = random(300 << 10);
        let old = random(9 << 20);
        let head = random(100 << 10);
        let mut edited = old.clone();
        edited[5 << 20..(5 << 20) + 64].fill(1);
        let blob = [head.clone(), held.clone(), edited].concat();
        let at = (head.len() + held.len()) as u64;
        let bases = Mem {
            plan: Plan {
                spans: vec![Span {
                    at: head.len() as u64,
                    len: held.len() as u64,
                    base: digest(&held),
                    base_at: 0,
                }],
                delta: Some(Delta {
                    base: digest(&old),
                    len: old.len() as u64,
                    moves: vec![(at, 0, old.len() as u64)],
                }),
            },
            blobs: vec![held.clone(), old.clone()],
        };
        let frames = send_with(&blob, &bases);
        let refs: u64 = (frames.iter())
            .map(|f| match f {
                Frame::Blob {
                    enc: Enc::Ref { len, .. },
                    ..
                } => u64::from(*len),
                _ => 0,
            })
            .sum();
        assert_eq!(refs, held.len() as u64);
        let wire: usize = (frames.iter())
            .map(|f| match f {
                Frame::Blob { data, .. } => data.len(),
                _ => 0,
            })
            .sum();
        assert!(wire < head.len() + (64 << 10), "{wire} bytes");
        let want = || {
            vec![Want {
                digest: digest(&blob),
                size: blob.len() as u64,
                from: 0,
            }]
        };
        let (_td, s) = store();
        put(&s, &held);
        put(&s, &old);
        let mut inc = Incoming::new(&s, want());
        for f in frames.clone() {
            inc.take(f).unwrap();
        }
        assert!(inc.done() && s.has_blob_sized(&digest(&blob), blob.len() as u64));
        assert_eq!(inc.plain, blob.len() as u64);
        // Without the bases: refused at the first frame that needs one.
        let (_td, s) = store();
        let mut inc = Incoming::new(&s, want());
        let e = (frames.into_iter())
            .map(|f| inc.take(f))
            .find_map(Result::err)
            .unwrap();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData, "{e}");
        assert!(!s.has_blob(&digest(&blob)));
    }

    /// Received against the bases allowed: a blob whose frames go against a blob not allowed,
    /// or one the store lacks, is dropped whole and named, and the rest come; a blob received
    /// is allowed for the ones after it.
    #[test]
    fn frames_against_a_blob_not_allowed_are_dropped() {
        let held = random(300 << 10);
        let old = random(9 << 20);
        let head = random(100 << 10);
        let mut edited = old.clone();
        edited[5 << 20..(5 << 20) + 64].fill(1);
        let blob = [head.clone(), held.clone(), edited].concat();
        let at = (head.len() + held.len()) as u64;
        let bases = Mem {
            plan: Plan {
                spans: vec![Span {
                    at: head.len() as u64,
                    len: held.len() as u64,
                    base: digest(&held),
                    base_at: 0,
                }],
                delta: Some(Delta {
                    base: digest(&old),
                    len: old.len() as u64,
                    moves: vec![(at, 0, old.len() as u64)],
                }),
            },
            blobs: vec![held.clone(), old.clone()],
        };
        let frames = send_with(&blob, &bases);
        let after = random(1000);
        let wants = |first: &[u8]| {
            vec![
                Want {
                    digest: digest(first),
                    size: first.len() as u64,
                    from: 0,
                },
                Want {
                    digest: digest(&blob),
                    size: blob.len() as u64,
                    from: 0,
                },
                Want {
                    digest: digest(&after),
                    size: after.len() as u64,
                    from: 0,
                },
            ]
        };
        let plain = |b: &[u8]| Frame::Blob {
            digest: digest(b),
            offset: 0,
            enc: Enc::Raw,
            data: b.to_vec(),
            last: true,
        };
        let take_all = |inc: &mut Incoming<'_>, first: &[u8]| {
            inc.take(plain(first)).unwrap();
            for f in frames.clone() {
                inc.take(f).unwrap();
            }
            inc.take(plain(&after)).unwrap();
            assert!(inc.done());
        };
        let (_td, s) = store();
        put(&s, &held);
        put(&s, &old);
        // `held` allowed, `old` not: the blob is dropped, the next one comes.
        let mut inc = Incoming::new(&s, wants(&head)).against([digest(&held)].into());
        take_all(&mut inc, &head);
        assert_eq!(inc.dropped, vec![digest(&blob)]);
        assert!(!s.has_blob(&digest(&blob)) && s.has_blob(&digest(&after)));
        // Both allowed, `held` by being received first: it comes.
        let (_td, s) = store();
        put(&s, &old);
        let mut inc = Incoming::new(&s, wants(&held)).against([digest(&old)].into());
        take_all(&mut inc, &held);
        assert!(inc.dropped.is_empty());
        assert!(s.has_blob_sized(&digest(&blob), blob.len() as u64));
        // Allowed but not in the store: dropped.
        let (_td, s) = store();
        put(&s, &held);
        let allowed = [digest(&held), digest(&old)].into();
        let mut inc = Incoming::new(&s, wants(&head)).against(allowed);
        take_all(&mut inc, &head);
        assert_eq!(inc.dropped, vec![digest(&blob)]);
    }

    /// A reference past the blob it builds, or past its base, is refused.
    #[test]
    fn references_past_their_bounds_are_refused() {
        let base = random(1000);
        let (_td, s) = store();
        put(&s, &base);
        let want = |size| {
            vec![Want {
                digest: [5; 32],
                size,
                from: 0,
            }]
        };
        let frame = |at, len| Frame::Blob {
            digest: [5; 32],
            offset: 0,
            enc: Enc::Ref {
                base: digest(&base),
                at,
                len,
            },
            data: Vec::new(),
            last: true,
        };
        let e = Incoming::new(&s, want(500))
            .take(frame(0, 600))
            .unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData, "{e}");
        let e = Incoming::new(&s, want(600))
            .take(frame(500, 600))
            .unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData, "{e}");
    }
}
