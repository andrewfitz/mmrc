//! The upgrade exchange: on the farm port, after TLS and the identity proof (intent
//! `Upgrade`, admin members only), an admin asks a machine to upgrade itself to the admin's
//! mmrc ([`crate::farm::upgrade::upgrade`], run by the machine itself).
//!
//! The framing never changes, so machines of any two versions can always upgrade:
//! a frame is a big-endian `u32` length and that many bytes (at most [`FRAME_MAX`]). A
//! message is one frame of UTF-8 text: a verb line, then `key=value` lines. A payload is a run
//! of frames ended by an empty one. Unknown verbs and keys are ignored.
//!
//! - client: `upgrade` (`build`, `version`, `protocol`, `published`, `uname`, `major`);
//! - machine: `progress` (`text`) and `alive`, any number; `need` (`what`: `binary` or
//!   `source`), answered with `data` and the payload, or `error` (`text`); then `done` or
//!   `error` (`text`).
//!
//! A machine that can decode zstd says `enc=zstd` in its `need`, and, holding part of a
//! payload from an exchange that broke, `digest` (of the payload's plaintext) and `offset`
//! (the bytes of it it holds). A client that packs its payloads answers `data` with
//! `enc=zstd`, `raw` (the plaintext's bytes), `digest`, `size` (the packed bytes) and
//! `offset` (where the payload it sends starts: the one asked for if `digest` is the same,
//! else 0), then sends the packed bytes from there: zstd frames of the plaintext. A `data`
//! without `enc` is the plaintext, whole.

use crate::Digest;
use crate::daemon::state::State;
use crate::farm::upgrade::{Env, LoginEnv, Runner, Target, run_here, spec_of};
use crate::hashcache::hex;
use crate::net::identity::{Identity, PublicKey};
use crate::net::tls::{self, Intent, ServerStream};
use crate::remote::proto::{Purpose, Refusal};
use crate::remote::transport::{ConnectError, Link};
use std::fs::File;
use std::io::{self, Read, Seek, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// Largest frame.
pub const FRAME_MAX: usize = 1 << 20;
/// Largest payload.
const PAYLOAD_MAX: u64 = 2 << 30;
/// A payload's frames.
const CHUNK: usize = 256 << 10;
/// The machine sends `alive` this often while a step runs.
const ALIVE_EVERY: Duration = Duration::from_secs(15);
/// Either side gives the exchange up once no byte has moved either way for this long, however
/// long a payload takes while its bytes move ([`Paced`]).
const STALL_MAX: Duration = Duration::from_secs(120);
/// The socket timeout of each read, and of each write outside Windows; a [`Paced`] stream
/// tries again after it.
const TICK: Duration = Duration::from_secs(5);

/// The write timeout of an exchange socket with read timeout `tick` and stall limit `stall`:
/// `tick`, except on Windows, where a send that timed out may have sent some of its bytes
/// without saying how many, so a write there times out only at `stall` and is not tried again.
fn write_tick(tick: Duration, stall: Duration) -> Duration {
    if cfg!(windows) { stall } else { tick }
}
/// Connecting and proving identities.
const CONNECT_TIME: Duration = Duration::from_secs(30);
/// The dir of the state dir holding packed payloads and partial ones.
const PACKS: &str = "upgrade";
/// The zstd level of a packed payload.
const PACK_LEVEL: i32 = 19;
/// Plaintext bytes of each zstd frame of a packed payload (frames are packed in parallel; a
/// power of two, the frames' window).
const PACK_PIECE: usize = 4 << 20;
/// Most threads packing a payload.
const PACK_THREADS: usize = 4;
/// Largest window (log2 bytes) a packed payload's frames may need to decode.
const PACK_WINDOW_LOG: u32 = 23;
/// A packed payload unused for this long is removed; a partial one this old is not resumed.
const PACK_MAX_AGE: Duration = Duration::from_secs(3600);

/// One message: a verb and its fields.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Msg {
    pub verb: String,
    pub fields: Vec<(String, String)>,
}

impl Msg {
    pub fn new(verb: &str) -> Msg {
        Msg {
            verb: verb.to_string(),
            fields: Vec::new(),
        }
    }

    /// With `key` = `value` (line breaks in `value` become spaces).
    pub fn with(mut self, key: &str, value: impl std::fmt::Display) -> Msg {
        let v = value.to_string().replace(['\n', '\r'], " ");
        self.fields.push((key.to_string(), v));
        self
    }

    /// The first value of `key`.
    pub fn get(&self, key: &str) -> Option<&str> {
        self.fields
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }

    fn encode(&self) -> Vec<u8> {
        let mut t = self.verb.clone();
        for (k, v) in &self.fields {
            t.push('\n');
            t.push_str(k);
            t.push('=');
            t.push_str(v);
        }
        t.into_bytes()
    }

    fn decode(b: &[u8]) -> io::Result<Msg> {
        let bad = |why: &str| io::Error::new(io::ErrorKind::InvalidData, why.to_string());
        let t = std::str::from_utf8(b).map_err(|_| bad("a message is not UTF-8"))?;
        let mut lines = t.lines();
        let verb = lines.next().unwrap_or("").trim();
        if verb.is_empty() {
            return Err(bad("a message has no verb"));
        }
        let mut m = Msg::new(verb);
        for l in lines {
            let (k, v) = l.split_once('=').ok_or_else(|| bad("a field has no ="))?;
            m.fields.push((k.to_string(), v.to_string()));
        }
        Ok(m)
    }
}

/// Write one frame.
pub fn write_frame(w: &mut impl Write, body: &[u8]) -> io::Result<()> {
    if body.len() > FRAME_MAX {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "frame too large",
        ));
    }
    w.write_all(&(body.len() as u32).to_be_bytes())?;
    w.write_all(body)?;
    w.flush()
}

/// Read one frame, refusing one over [`FRAME_MAX`].
pub fn read_frame(r: &mut impl Read) -> io::Result<Vec<u8>> {
    let mut len = [0u8; 4];
    r.read_exact(&mut len)?;
    let len = u32::from_be_bytes(len) as usize;
    if len > FRAME_MAX {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "frame too large",
        ));
    }
    let mut body = vec![0u8; len];
    r.read_exact(&mut body)?;
    Ok(body)
}

pub fn send(w: &mut impl Write, m: &Msg) -> io::Result<()> {
    write_frame(w, &m.encode())
}

pub fn recv(r: &mut impl Read) -> io::Result<Msg> {
    Msg::decode(&read_frame(r)?)
}

/// A stream of the exchange whose socket times each read and write out after a tick: one that
/// timed out is tried again until no byte has moved either way for `stall`. It counts the
/// bytes it moved.
pub struct Paced<S> {
    pub inner: S,
    stall: Duration,
    moved_at: Instant,
    pub sent: u64,
    pub received: u64,
}

impl<S> Paced<S> {
    pub fn new(inner: S, stall: Duration) -> Paced<S> {
        Paced {
            inner,
            stall,
            moved_at: Instant::now(),
            sent: 0,
            received: 0,
        }
    }

    /// Whether `e`, a timed-out write, is tried again: as [`Paced::again`], never on Windows
    /// ([`write_tick`]).
    fn again_write(&self, e: &io::Error) -> bool {
        !cfg!(windows) && self.again(e)
    }

    /// Whether `e`, a timed-out read or write, is tried again: bytes moved within `stall`.
    fn again(&self, e: &io::Error) -> bool {
        matches!(
            e.kind(),
            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted
        ) && self.moved_at.elapsed() < self.stall
    }

    fn stalled(&self, e: io::Error) -> io::Error {
        if matches!(
            e.kind(),
            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
        ) {
            io::Error::new(
                io::ErrorKind::TimedOut,
                format!("no byte moved for {} s", self.stall.as_secs()),
            )
        } else {
            e
        }
    }

    /// The bytes it moved, as told in an error.
    pub fn moved(&self) -> String {
        format!("{} sent, {} received", mb(self.sent), mb(self.received))
    }
}

/// `n` bytes in MB, to a tenth.
fn mb(n: u64) -> String {
    format!("{:.1} MB", n as f64 / 1e6)
}

impl<S: Read> Read for Paced<S> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            match self.inner.read(buf) {
                Ok(n) => {
                    if n > 0 {
                        self.moved_at = Instant::now();
                        self.received += n as u64;
                    }
                    return Ok(n);
                }
                Err(e) if self.again(&e) => {}
                Err(e) => return Err(self.stalled(e)),
            }
        }
    }
}

impl<S: Write> Write for Paced<S> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        loop {
            match self.inner.write(buf) {
                Ok(n) => {
                    if n > 0 {
                        self.moved_at = Instant::now();
                        self.sent += n as u64;
                    }
                    return Ok(n);
                }
                Err(e) if self.again_write(&e) => {}
                Err(e) => return Err(self.stalled(e)),
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        loop {
            match self.inner.flush() {
                Ok(()) => return Ok(()),
                Err(e) if self.again_write(&e) => {}
                Err(e) => return Err(self.stalled(e)),
            }
        }
    }
}

/// Send `f` from its start as a payload.
fn send_payload(w: &mut impl Write, f: &mut File) -> io::Result<()> {
    send_payload_from(w, f, 0)
}

/// Send `f` from byte `from` as a payload.
fn send_payload_from(w: &mut impl Write, f: &mut File, from: u64) -> io::Result<()> {
    f.seek(io::SeekFrom::Start(from))?;
    let mut buf = vec![0u8; CHUNK];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            return write_frame(w, &[]);
        }
        write_frame(w, &buf[..n])?;
    }
}

/// Read a payload into `out`, refusing one over [`PAYLOAD_MAX`]; then `out` is at its start.
fn recv_payload(r: &mut impl Read, out: &mut File) -> io::Result<()> {
    recv_payload_after(r, out, 0)
}

/// Read a payload onto the end of `out`, which holds `have` bytes before it, refusing a whole
/// over [`PAYLOAD_MAX`]; then `out` is at its start.
fn recv_payload_after(r: &mut impl Read, out: &mut File, have: u64) -> io::Result<()> {
    out.seek(io::SeekFrom::End(0))?;
    let mut total = have;
    loop {
        let b = read_frame(r)?;
        if b.is_empty() {
            out.flush()?;
            return out.rewind();
        }
        total += b.len() as u64;
        if total > PAYLOAD_MAX {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "payload too large",
            ));
        }
        out.write_all(&b)?;
    }
}

/// A new file in `dir` no other upgrade uses, already unlinked (it lives while open).
fn scratch_file(dir: &Path, what: &str) -> Result<File, String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let path = dir.join(format!(
        "upgrade-{what}.{}",
        crate::setup::upgrade::temp_name()
    ));
    let f = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    let _ = std::fs::remove_file(&path);
    Ok(f)
}

/// A payload packed to send: zstd frames of a file's plaintext.
#[derive(Debug)]
struct Packed {
    file: File,
    /// Packed bytes.
    len: u64,
    /// Plaintext bytes.
    raw: u64,
    /// BLAKE3 of the plaintext.
    digest: Digest,
}

/// `f` packed: kept in `dir` as `<digest>.zst`, made there when it is not yet (in frames of
/// [`PACK_PIECE`], compressed on up to [`PACK_THREADS`] threads at [`PACK_LEVEL`]). Packs in
/// `dir` unused for [`PACK_MAX_AGE`] are removed.
fn pack(f: &mut File, dir: &Path) -> io::Result<Packed> {
    f.rewind()?;
    let mut h = blake3::Hasher::new();
    h.update_reader(&mut *f)?;
    let digest = *h.finalize().as_bytes();
    let raw = f.metadata()?.len();
    if raw > PAYLOAD_MAX {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "payload too large",
        ));
    }
    std::fs::create_dir_all(dir)?;
    let path = dir.join(format!("{}.zst", hex(&digest)));
    prune_packs(dir, &path);
    if let Ok(file) = File::open(&path) {
        let _ = crate::sys::fs::touch(&path);
        let len = file.metadata()?.len();
        return Ok(Packed {
            file,
            len,
            raw,
            digest,
        });
    }
    let tmp = dir.join(format!(
        "{}.zst.{}",
        hex(&digest),
        crate::setup::upgrade::temp_name()
    ));
    let made = pack_into(f, &tmp).and_then(|()| std::fs::rename(&tmp, &path));
    if let Err(e) = made {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    let file = File::open(&path)?;
    let len = file.metadata()?.len();
    Ok(Packed {
        file,
        len,
        raw,
        digest,
    })
}

/// Write `f`'s plaintext to a new file `to` as zstd frames of [`PACK_PIECE`] bytes each.
fn pack_into(f: &mut File, to: &Path) -> io::Result<()> {
    use std::sync::mpsc;
    f.rewind()?;
    let mut out = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(to)?;
    let threads = std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .clamp(1, PACK_THREADS);
    let source = Mutex::new((f, 0usize));
    let (tx, rx) = mpsc::channel::<(usize, io::Result<Vec<u8>>)>();
    std::thread::scope(|sc| {
        for _ in 0..threads {
            let (source, tx) = (&source, tx.clone());
            sc.spawn(move || {
                let mut z = match zstd::bulk::Compressor::new(PACK_LEVEL) {
                    Ok(z) => z,
                    Err(e) => {
                        let _ = tx.send((usize::MAX, Err(e)));
                        return;
                    }
                };
                let _ = z.set_parameter(zstd::zstd_safe::CParameter::WindowLog(
                    PACK_PIECE.trailing_zeros(),
                ));
                loop {
                    let (n, piece) = {
                        let mut g = lock(source);
                        let mut piece = vec![0u8; PACK_PIECE];
                        let got = match read_up_to(&mut *g.0, &mut piece) {
                            Ok(got) => got,
                            Err(e) => {
                                let _ = tx.send((g.1, Err(e)));
                                return;
                            }
                        };
                        if got == 0 {
                            return;
                        }
                        piece.truncate(got);
                        g.1 += 1;
                        (g.1 - 1, piece)
                    };
                    if tx.send((n, z.compress(&piece))).is_err() {
                        return;
                    }
                }
            });
        }
        drop(tx);
        let mut done: std::collections::BTreeMap<usize, Vec<u8>> = Default::default();
        let mut next = 0;
        for (n, frame) in rx {
            done.insert(n, frame?);
            while let Some(frame) = done.remove(&next) {
                out.write_all(&frame)?;
                next += 1;
            }
        }
        if !done.is_empty() {
            return Err(io::Error::other("a packed frame went missing"));
        }
        out.flush()
    })
}

/// Fill `buf` from `r` as far as it goes; the bytes read (fewer only at the end).
fn read_up_to(r: &mut impl Read, buf: &mut [u8]) -> io::Result<usize> {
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

/// Remove what upgrades left in state dir `dir` unused for [`PACK_MAX_AGE`]: packs, and the
/// parts of transfers nobody resumed.
pub(crate) fn prune(dir: &Path) {
    prune_packs(&dir.join(PACKS), Path::new(""));
}

/// Remove packs (and unfinished ones) and partial payloads in `dir` older than
/// [`PACK_MAX_AGE`], but `keep`.
fn prune_packs(dir: &Path, keep: &Path) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        let p = e.path();
        let old = (e.metadata().ok())
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age > PACK_MAX_AGE);
        let name = e.file_name().to_string_lossy().into_owned();
        if p != keep && old && (name.contains(".zst") || name.ends_with(".part")) {
            let _ = std::fs::remove_file(&p);
        }
    }
}

/// Answer `need` with `f`: packed from the offset asked for when the machine decodes zstd
/// and `packed` is there, else the plaintext whole.
fn answer(w: &mut impl Write, need: &Msg, f: &mut File, packed: Option<Packed>) -> io::Result<()> {
    let packed = packed.filter(|_| need.get("enc") == Some("zstd"));
    let Some(mut p) = packed else {
        send(w, &Msg::new("data"))?;
        return send_payload(w, f);
    };
    let digest = hex(&p.digest);
    let asked = (need.get("offset"))
        .and_then(|o| o.trim().parse::<u64>().ok())
        .unwrap_or(0);
    let from = if need.get("digest") == Some(digest.as_str()) && asked <= p.len {
        asked
    } else {
        0
    };
    let m = Msg::new("data")
        .with("enc", "zstd")
        .with("raw", p.raw)
        .with("digest", &digest)
        .with("size", p.len)
        .with("offset", from);
    send(w, &m)?;
    send_payload_from(w, &mut p.file, from)
}

/// The partial payload of `what` held in `dir`: its digest, bytes and path. Partials of
/// `what` too old to resume are removed.
fn held_part(dir: &Path, what: &str) -> Option<(String, u64, PathBuf)> {
    let first = format!("{what}-");
    let mut best: Option<(std::time::SystemTime, String, u64, PathBuf)> = None;
    for e in std::fs::read_dir(dir).ok()?.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let Some(digest) = (name.strip_prefix(&first)).and_then(|n| n.strip_suffix(".part")) else {
            continue;
        };
        let Some(md) = e.metadata().ok().filter(|m| m.is_file()) else {
            continue;
        };
        let at = md.modified().unwrap_or(std::time::UNIX_EPOCH);
        if at.elapsed().unwrap_or_default() > PACK_MAX_AGE {
            let _ = std::fs::remove_file(e.path());
            continue;
        }
        if best.as_ref().is_none_or(|b| at > b.0) {
            best = Some((at, digest.to_string(), md.len(), e.path()));
        }
    }
    best.map(|(_, d, n, p)| (d, n, p))
}

/// The plaintext of the packed payload in `part` (`raw` bytes, BLAKE3 `digest` in hex),
/// written to `out`; then `out` is at its start. A frame needing a window over
/// [`PACK_WINDOW_LOG`], more or fewer bytes than `raw`, or another digest is `InvalidData`.
fn unpack(part: &mut File, raw: u64, digest: &str, out: &mut File) -> io::Result<()> {
    let bad = |why: String| io::Error::new(io::ErrorKind::InvalidData, why);
    if raw > PAYLOAD_MAX {
        return Err(bad("payload too large".into()));
    }
    part.rewind()?;
    let mut dec = zstd::stream::read::Decoder::new(&mut *part)?;
    dec.window_log_max(PACK_WINDOW_LOG)?;
    let mut h = blake3::Hasher::new();
    let mut buf = vec![0u8; 1 << 20];
    let mut n = 0u64;
    loop {
        let k = dec.read(&mut buf)?;
        if k == 0 {
            break;
        }
        n += k as u64;
        if n > raw {
            return Err(bad(format!("the payload is over its {raw} bytes")));
        }
        h.update(&buf[..k]);
        out.write_all(&buf[..k])?;
    }
    if n != raw {
        return Err(bad(format!("the payload is {n} bytes, not {raw}")));
    }
    let got = hex(h.finalize().as_bytes());
    if got != digest {
        return Err(bad(format!("the payload's digest is {got}, not {digest}")));
    }
    out.flush()?;
    out.rewind()
}

/// Ask the admin at the other end of `s` for `what` and receive it into `out`: packed, and
/// from the part of it held in `parts` when there is one there. A packed payload is kept in
/// `parts` while it arrives (so an exchange that breaks leaves it to resume), and goes once
/// unpacked; one that does not unpack to its digest goes too.
fn fetch_on<S: Read + Write>(
    s: &mut Paced<S>,
    what: &str,
    parts: &Path,
    out: &mut File,
) -> Result<(), String> {
    let before = s.received;
    let lost = |e: io::Error, s: &Paced<S>| {
        format!(
            "{LOST}{e} ({} of the {what} received)",
            mb(s.received - before)
        )
    };
    let held = held_part(parts, what);
    let mut need = Msg::new("need").with("what", what).with("enc", "zstd");
    if let Some((digest, have, _)) = &held {
        need = need.with("digest", digest).with("offset", have);
    }
    send(s, &need).map_err(|e| lost(e, s))?;
    let m = recv(s).map_err(|e| lost(e, s))?;
    match m.verb.as_str() {
        "data" => {}
        "error" => return Err(m.get("text").unwrap_or("not sent").to_string()),
        other => return Err(format!("the admin answered {other:?}")),
    }
    if m.get("enc") != Some("zstd") {
        return recv_payload(s, out).map_err(|e| lost(e, s));
    }
    let number = |k: &str| {
        (m.get(k).and_then(|v| v.trim().parse::<u64>().ok()))
            .ok_or_else(|| format!("the admin's data has no {k}"))
    };
    let (raw, offset) = (number("raw")?, number("offset")?);
    let digest = m.get("digest").unwrap_or("").trim().to_string();
    if digest.len() != 64 || !digest.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("the admin's data has no digest".to_string());
    }
    std::fs::create_dir_all(parts).map_err(|e| format!("{}: {e}", parts.display()))?;
    let path = parts.join(format!("{what}-{digest}.part"));
    let resumes = held
        .as_ref()
        .is_some_and(|(d, have, _)| *d == digest && *have == offset && offset > 0);
    if let Some((_, _, p)) = held.as_ref().filter(|(_, _, p)| *p != path || !resumes) {
        let _ = std::fs::remove_file(p);
    }
    if !resumes && offset != 0 {
        return Err(format!("the admin sent the {what} from {offset}, not 0"));
    }
    let mut part = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(!resumes)
        .open(&path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    recv_payload_after(s, &mut part, offset).map_err(|e| lost(e, s))?;
    let res = unpack(&mut part, raw, &digest, out);
    drop(part);
    let _ = std::fs::remove_file(&path);
    res.map_err(|e| format!("the {what} received: {e}"))
}

// ---- the admin's side ----

/// What the admin tells the machine: its mmrc, and its OS and CPU.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ask {
    pub build: String,
    pub version: String,
    pub protocol: u32,
    /// The admin's build time ([`crate::build_time`]; 0: it didn't say).
    pub time: u64,
    pub published: bool,
    pub uname: String,
    pub major: u32,
}

impl Ask {
    /// This machine's, at peer protocol `protocol`.
    pub fn here(protocol: u32) -> Result<Ask, String> {
        let (uname, major) = local_facts()?;
        Ok(Ask {
            build: crate::build().to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            protocol,
            time: crate::build_time(),
            published: crate::setup::PUBLISHED,
            uname,
            major,
        })
    }

    fn msg(&self) -> Msg {
        Msg::new("upgrade")
            .with("build", &self.build)
            .with("version", &self.version)
            .with("protocol", self.protocol)
            .with("time", self.time)
            .with("published", u8::from(self.published))
            .with("uname", &self.uname)
            .with("major", self.major)
    }

    fn from_msg(m: &Msg) -> Result<Ask, String> {
        let field = |k: &str| {
            m.get(k)
                .filter(|v| !v.trim().is_empty())
                .map(|v| v.trim().to_string())
                .ok_or_else(|| format!("the request has no {k}"))
        };
        let number = |k: &str| {
            field(k)?
                .parse::<u32>()
                .map_err(|_| format!("the request's {k} is not a number"))
        };
        Ok(Ask {
            build: field("build")?,
            version: field("version")?,
            protocol: number("protocol")?,
            time: m
                .get("time")
                .and_then(|t| t.trim().parse().ok())
                .unwrap_or(0),
            published: m.get("published") == Some("1"),
            uname: field("uname")?,
            major: number("major").unwrap_or(0),
        })
    }
}

/// This machine's OS and CPU, and its macOS major ([`crate::farm::upgrade::platform`]).
fn local_facts() -> Result<(String, u32), String> {
    Ok(crate::farm::upgrade::platform())
}

/// Ask the machine at the other end of `s` to upgrade itself as `ask` says; `progress` is told
/// each step. `Ok`: what it did.
pub fn ask_on<S: Read + Write>(
    s: &mut S,
    ask: &Ask,
    scratch: &Path,
    progress: &dyn Fn(&str),
) -> Result<String, String> {
    let packs = scratch.join(PACKS);
    let lost = |e: io::Error| format!("{LOST}{e}");
    send(s, &ask.msg()).map_err(lost)?;
    loop {
        let m = recv(s).map_err(lost)?;
        match m.verb.as_str() {
            "progress" => progress(m.get("text").unwrap_or("")),
            "need" => {
                let what = m.get("what").unwrap_or("");
                let file = match what {
                    "binary" => own_binary(),
                    "source" => match crate::build_checkout() {
                        Some(dir) => crate::setup::upgrade::source_tar_of(dir, &ask.build, scratch),
                        None => Err("this mmrc does not know the checkout it was built from: \
                                     no source to send. On that machine run cargo install \
                                     --locked mmrc"
                            .to_string()),
                    },
                    other => Err(format!("this mmrc has no {other:?} to send")),
                };
                match file {
                    Ok(mut f) => {
                        let packed = (m.get("enc") == Some("zstd"))
                            .then(|| pack(&mut f, &packs))
                            .and_then(|p| {
                                p.map_err(|e| tracing::debug!("upgrade: packing the {what}: {e}"))
                                    .ok()
                            });
                        answer(s, &m, &mut f, packed).map_err(lost)?;
                    }
                    Err(e) => send(s, &Msg::new("error").with("text", e)).map_err(lost)?,
                }
            }
            "done" => return Ok(m.get("text").unwrap_or("upgraded").to_string()),
            "error" => return Err(m.get("text").unwrap_or("refused").to_string()),
            _ => {}
        }
    }
}

/// The path of the binary this daemon stands for: the one it runs, or on Windows, where it runs
/// from a copy, the installed one the copy was made from ([`crate::service::daemon_exe`]).
fn daemon_binary() -> String {
    crate::service::daemon_exe()
        .map(|e| crate::sys::fs::simplified(&e.canonicalize().unwrap_or(e)))
        .map_or_else(|_| String::new(), |e| e.display().to_string())
}

/// This daemon's binary: on Linux the one it runs, also once another took its place; elsewhere
/// as it is on disk.
fn own_binary() -> Result<File, String> {
    if cfg!(target_os = "linux") {
        return File::open("/proc/self/exe").map_err(|e| format!("this mmrc: {e}"));
    }
    let exe = std::env::current_exe().map_err(|e| format!("this mmrc: {e}"))?;
    let exe = exe.canonicalize().unwrap_or(exe);
    File::open(&exe).map_err(|e| format!("{}: {e}", exe.display()))
}

/// [`ask_on`] over `s`, a connection to `name` at `at`, paced ([`Paced`]). A connection
/// lost is told with the link and the bytes it moved.
fn ask_over(
    s: tls::ClientStream,
    name: &str,
    at: SocketAddr,
    ask: &Ask,
    scratch: &Path,
    progress: &dyn Fn(&str),
) -> Result<String, String> {
    s.sock
        .set_read_timeout(Some(TICK))
        .and_then(|()| s.sock.set_write_timeout(Some(write_tick(TICK, STALL_MAX))))
        .map_err(|e| e.to_string())?;
    let mut p = Paced::new(s, STALL_MAX);
    let res = ask_on(&mut p, ask, scratch, progress);
    let res = res.map_err(|e| lost_over(&e, name, at, &p.moved()));
    let s = &mut p.inner;
    s.conn.send_close_notify();
    let _ = s.conn.complete_io(&mut s.sock);
    res
}

/// How [`ask_on`] begins the error of a connection lost.
const LOST: &str = "the upgrade exchange: ";

/// Error `e` of [`ask_on`]: a connection lost is told with `name`, the address `at` it was
/// reached at and what it moved; the machine's own errors as they are.
fn lost_over(e: &str, name: &str, at: SocketAddr, moved: &str) -> String {
    match e.strip_prefix(LOST) {
        Some(why) => {
            format!("{LOST_WITH}{name} over {at} was lost ({moved}): {why}")
        }
        None => e.to_string(),
    }
}

/// How the error of a lost connection begins once told ([`lost_over`]).
const LOST_WITH: &str = "the upgrade exchange with ";

/// Whether [`upgrade_member`]'s error `e` says the connection was lost: the machine may be going
/// on with its upgrade.
pub(super) fn exchange_lost(e: &str) -> bool {
    e.starts_with(LOST_WITH)
}

/// The error of a lost connection.
#[cfg(test)]
pub(super) fn a_lost_exchange() -> String {
    let at = SocketAddr::from(([100, 64, 0, 7], 47811));
    lost_over(&format!("{LOST}Broken pipe"), "box", at, "")
}

/// Ask member `key` (`name`), at `addrs`, as `me`, to upgrade itself to this mmrc (peer
/// protocol `protocol`). `Ok`: what it did.
pub fn upgrade_member(
    me: &Identity,
    key: &PublicKey,
    name: &str,
    addrs: &[SocketAddr],
    protocol: u32,
    scratch: &Path,
    progress: &dyn Fn(&str),
) -> Result<String, String> {
    if addrs.is_empty() {
        return Err(format!("{name}: no address known yet"));
    }
    let ask = Ask::here(protocol)?;
    let mut last = String::new();
    // A refusal comes before any proof: an address the member left may be another farm's machine
    // now, which refuses too, so the others are still asked.
    let mut refused: Option<String> = None;
    for &a in addrs {
        match tls::connect(a, me, Intent::Upgrade, CONNECT_TIME) {
            Ok((s, k)) if k == *key => return ask_over(s, name, a, &ask, scratch, progress),
            Ok(_) => last = format!("{a} is another machine now"),
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
                refused = Some(format!("{name}: {e}"));
            }
            Err(e) => last = format!("{a}: {e}"),
        }
    }
    Err(refused.unwrap_or_else(|| format!("{name} did not answer: {last}")))
}

/// The daemon's upgrader ([`crate::remote::peers::Upgrader`]): the member at the other end
/// of `link`, which speaks an older peer protocol, upgrades itself to this mmrc. An upgrade
/// another machine asked for is waited for ([`super::serve::upgraded`]).
pub fn over_link(link: &Link, _peer: u32) -> Result<(), String> {
    let name = &link.target().name;
    // The build its daemon runs, as its hello says.
    let runs = || match link.connect(Purpose::Probe, link.node(), CONNECT_TIME) {
        Ok((s, _)) => s.theirs().map(|h| h.build.clone()),
        Err(ConnectError::Refused(Refusal::Protocol { build, .. })) => Some(build),
        Err(_) => None,
    };
    let back = |wait: Duration| {
        let until = Instant::now() + wait;
        loop {
            if runs().as_deref() == Some(crate::build()) {
                return true;
            }
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            std::thread::sleep(left.min(LOOK_EVERY));
        }
    };
    super::serve::upgraded(
        &mut || ask_link(link, name),
        &back,
        &|| tracing::debug!("peer {name}: an upgrade asked for before is under way"),
        super::serve::UNDER_WAY_WAIT,
    )
    .map(|done| tracing::info!("peer {name}: {done}"))
}

/// How often [`over_link`] looks which build a machine being upgraded runs.
const LOOK_EVERY: Duration = Duration::from_secs(5);

/// Ask `name`, at the other end of `link`, to upgrade itself to this mmrc. `Ok`: what it did.
fn ask_link(link: &Link, name: &str) -> Result<String, String> {
    let d = link
        .dial(Intent::Upgrade, CONNECT_TIME)
        .map_err(|e| e.to_string())?;
    let ask = Ask::here(crate::remote::proto::PEER_PROTOCOL)?;
    let scratch = crate::config::paths().dir;
    ask_over(d.stream, name, d.at, &ask, &scratch, &|step| {
        tracing::debug!("peer {name}: upgrading: {step}")
    })
}

// ---- the machine's side ----

/// How the refusal of a machine whose upgrade is under way ends.
const UNDER_WAY: &str = "is being upgraded already";

/// Whether [`upgrade_member`]'s error `e` says an upgrade of the machine is under way.
pub(super) fn under_way(e: &str) -> bool {
    e.ends_with(UNDER_WAY)
}

/// Whether one is under way here ([`builds_us`]).
static UPGRADING: AtomicBool = AtomicBool::new(false);

struct Upgrading;

impl Upgrading {
    fn now() -> Upgrading {
        UPGRADING.store(true, Ordering::Relaxed);
        Upgrading
    }
}

impl Drop for Upgrading {
    fn drop(&mut self) {
        UPGRADING.store(false, Ordering::Relaxed);
    }
}

/// Whether cargo `pid` is this daemon's own, building its next mmrc. Its compiles go before the
/// others here: until it is done no other machine of the farm can work with this one.
pub fn builds_us(pid: u32) -> bool {
    UPGRADING.load(Ordering::Relaxed)
        && crate::daemon::procwatch::parent_and_start(pid as crate::sys::Pid)
            .is_some_and(|(parent, _)| parent == crate::sys::pid())
}

/// Serve an upgrade request from admin `key` (admitted as one), from `from`, arrived as
/// `arrival` says.
pub fn serve(
    state: &State,
    s: ServerStream,
    key: PublicKey,
    from: SocketAddr,
    arrival: crate::daemon::listen::Arrival,
) {
    let who = state
        .membership
        .view()
        .members
        .get(&key)
        .map_or_else(|| from.to_string(), |m| m.label());
    if let Err(e) = serve_on(state, s, &key, &who, arrival) {
        tracing::warn!("farm: upgrade asked by {who}: {e}");
    }
}

/// `text` for the admin's machine, without this one's paths and user name.
fn said(verb: &str, text: &str) -> Msg {
    Msg::new(verb).with("text", crate::farm::scrub(text))
}

/// Why `key` may not have this machine upgraded, if it is no admin (any more): it is admitted
/// as one, and may be removed while it still sends.
fn no_admin(state: &State, key: &PublicKey) -> Option<String> {
    (!state.membership.view().is_admin(key))
        .then(|| "only an admin of the farm can upgrade it".into())
}

/// What the admin asks for; `None` if it left without asking (a dial it gave up).
fn asked(r: &mut impl Read) -> io::Result<Option<Msg>> {
    match recv(r) {
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => Ok(None),
        m => m.map(Some),
    }
}

fn serve_on(
    state: &State,
    s: ServerStream,
    key: &PublicKey,
    who: &str,
    arrival: crate::daemon::listen::Arrival,
) -> io::Result<()> {
    s.sock.set_read_timeout(Some(TICK))?;
    s.sock
        .set_write_timeout(Some(write_tick(TICK, STALL_MAX)))?;
    let mut s = Paced::new(s, STALL_MAX);
    let refuse = |s: &mut Paced<ServerStream>, why: String| {
        tracing::warn!("farm: upgrade asked by {who} refused: {why}");
        send(s, &said("error", &why))
    };
    let Some(m) = asked(&mut s)? else {
        tracing::debug!("farm: {who} left before it asked for an upgrade");
        return Ok(());
    };
    if let Some(why) = no_admin(state, key) {
        return refuse(&mut s, why);
    }
    if !crate::farm::pin::allowed(state, key, arrival) {
        return refuse(&mut s, crate::farm::pin::needed(state));
    }
    if m.verb != "upgrade" {
        return refuse(
            &mut s,
            format!("{:?} is not a request this machine knows", m.verb),
        );
    }
    let ask = match Ask::from_msg(&m) {
        Ok(a) => a,
        Err(e) => return refuse(&mut s, e),
    };
    let me = crate::farm::host_name(&state.opts.hooks);
    if let Some(why) = home_elsewhere(state) {
        return refuse(&mut s, why);
    }
    let Ok(_busy) = state.farm.upgrading.try_lock() else {
        // Every admin asks again until it is done.
        crate::log::limited_for("upgrade_under_way", who, |n| {
            tracing::info!(
                "farm: upgrade asked by {who} too, while one is under way{}",
                crate::log::more(n)
            )
        });
        return send(&mut s, &said("error", &format!("{me} {UNDER_WAY}")));
    };
    let _upgrading = Upgrading::now();
    tracing::info!("farm: upgrade to {} asked by {who}", ask.build);
    let conv = Mutex::new(s);
    let (stop, stopped) = std::sync::mpsc::channel::<()>();
    let res = std::thread::scope(|sc| {
        let alive = &conv;
        sc.spawn(move || {
            while let Err(std::sync::mpsc::RecvTimeoutError::Timeout) =
                stopped.recv_timeout(ALIVE_EVERY)
            {
                if send(&mut *lock(alive), &Msg::new("alive")).is_err() {
                    return;
                }
            }
        });
        let local = Local {
            state,
            admin: key,
            ask: &ask,
            conv: &conv,
            scratch: state.paths.dir.clone(),
        };
        let hooked = state.opts.hooks.upgrade_runner();
        let runner: &dyn Runner = match &hooked {
            Some(r) => r.as_ref(),
            None => &local,
        };
        let res = crate::farm::upgrade::upgrade(
            runner,
            &Target {
                host: me.clone(),
                bin: runner.bin().unwrap_or_else(daemon_binary),
                work: state.paths.dir.clone(),
            },
            &ask.build,
            &ask.version,
            ask.protocol,
            ask.time,
            ask.published,
            &|step| {
                let _ = send(&mut *lock(&conv), &said("progress", step));
            },
        );
        drop(stop);
        res
    });
    let mut s = conv.into_inner().unwrap_or_else(|p| p.into_inner());
    match &res {
        Ok(t) => tracing::info!("farm: {t} (asked by {who})"),
        Err(e) => tracing::warn!("farm: upgrade asked by {who} failed: {e}"),
    }
    let upgraded = res.is_ok();
    let end = match res {
        Ok(t) => said("done", &t),
        Err(e) => said("error", &e),
    };
    let sent = send(&mut s, &end);
    let s = &mut s.inner;
    s.conn.send_close_notify();
    let _ = s.conn.complete_io(&mut s.sock);
    // The new binary takes over: this daemon starts it itself, as a machine without the service
    // has nothing else that would. Not one that is the build asked for: its binary did not change.
    let same = crate::farm::upgrade::same_build(&ask.build, crate::build())
        && (state.opts.hooks.peer_protocol()).is_none_or(|p| p == ask.protocol);
    if upgraded && !same && state.opts.hooks.upgrade_runner().is_none() {
        tracing::info!("farm: upgraded: handing over to the new mmrc");
        state.end(crate::daemon::state::End::Handoff);
    }
    sent
}

/// Under the test hooks, a daemon whose state dir or binary is outside `$HOME` (one inside a
/// test process, or one run from the build's own target dir) never runs the real steps.
fn home_elsewhere(state: &State) -> Option<String> {
    if !cfg!(feature = "test-hooks") || state.opts.hooks.upgrade_runner().is_some() {
        return None;
    }
    let home = PathBuf::from(std::env::var_os("HOME")?);
    let real = home.canonicalize().unwrap_or_else(|_| home.clone());
    let inside = |p: &Path| p.starts_with(&home) || p.starts_with(&real);
    let bin = PathBuf::from(daemon_binary());
    (!inside(&state.paths.dir) || !inside(&bin)).then(|| {
        "this test daemon's state dir or binary is outside $HOME: not upgraded".to_string()
    })
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// The upgrade's steps, run on this machine; the admin's binary and source come over `conv`.
struct Local<'a> {
    state: &'a State,
    admin: &'a PublicKey,
    ask: &'a Ask,
    conv: &'a Mutex<Paced<ServerStream>>,
    scratch: PathBuf,
}

impl Local<'_> {
    /// The admin's `what` (`binary` or `source`), in a scratch file ([`fetch_on`]).
    fn fetch(&self, what: &str) -> Result<File, String> {
        let mut out = scratch_file(&self.scratch, what)?;
        let mut s = lock(self.conv);
        fetch_on(&mut s, what, &self.scratch.join(PACKS), &mut out)?;
        Ok(out)
    }
}

impl Runner for Local<'_> {
    fn facts(&self, t: Option<&Target>) -> Result<(String, u32), String> {
        match t {
            None => Ok((self.ask.uname.clone(), self.ask.major)),
            Some(_) => local_facts(),
        }
    }

    /// Setup's login environment; without a cargo there, `~/.cargo/bin/cargo` if it is
    /// there.
    fn login_env(&self, _t: &Target) -> Result<LoginEnv, String> {
        let mut env = crate::setup::login_env()?;
        if env.cargo.is_none() {
            let c = (crate::fsutil::cargos_home(|k| std::env::var_os(k)))
                .unwrap_or_else(crate::fsutil::home_dir)
                .join(".cargo")
                .join("bin")
                .join(crate::sys::fs::exe_name("cargo"));
            if crate::sys::fs::is_executable(&c) {
                env.cargo = Some(c.display().to_string());
            }
        }
        Ok(env)
    }

    fn run(
        &self,
        _t: &Target,
        what: &str,
        words: &[&str],
        env: &Env,
        input: Option<File>,
    ) -> Result<String, String> {
        // Before each step: what the admin sends comes at its own pace.
        if let Some(why) = no_admin(self.state, self.admin) {
            return Err(why);
        }
        run_here(what, words, env, input)
    }

    fn service(&self, _t: &Target) -> Result<String, String> {
        let f = crate::service::service_file();
        match std::fs::read_to_string(&f) {
            Ok(t) => Ok(t),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(String::new()),
            Err(e) => Err(format!("{}: {e}", f.display())),
        }
    }

    fn own_binary(&self) -> Result<File, String> {
        self.fetch("binary")
    }

    fn source_tar(&self) -> Result<File, String> {
        self.fetch("source")
    }

    /// Started apart from this daemon and not waited for: a service restart ends this daemon
    /// and what it started.
    fn refresh(&self, t: &Target, env: &Env) -> Result<(), String> {
        let words = [t.bin.as_str(), "service", "refresh"];
        let log = crate::config::paths().dir.join(crate::service::DAEMON_LOG);
        let out = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log)
            .map_err(|e| format!("{}: {e}", log.display()))?;
        let err = out.try_clone().map_err(|e| e.to_string())?;
        let spec = spec_of(&words, env);
        if cfg!(target_os = "linux") && Path::new("/run/systemd/system").exists() {
            let set: Vec<String> = env
                .iter()
                .map(|(k, v)| format!("--setenv={k}={v}"))
                .collect();
            let mut w = vec!["systemd-run", "--user", "--collect", "--quiet"];
            w.extend(set.iter().map(String::as_str));
            w.push("--");
            w.extend_from_slice(&words);
            if run_here("systemd-run mmrc service refresh", &w, &[], None).is_ok() {
                return Ok(());
            }
        }
        let child = crate::spawn::spawn_long_lived(
            &spec,
            [
                crate::spawn::Io::Null,
                crate::spawn::Io::Fd(out.into()),
                crate::spawn::Io::Fd(err.into()),
            ],
            &[],
            true,
        )
        .map_err(|e| format!("mmrc service refresh: {e}"))?;
        std::thread::Builder::new()
            .name("mmrc-upgrade-refresh".into())
            .spawn(move || {
                let mut child = child;
                let _ = child.wait();
            })
            .map_err(|e| format!("mmrc service refresh: {e}"))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_keep_verbs_and_fields() {
        let m = Msg::new("progress").with("text", "a\nb=c");
        let back = Msg::decode(&m.encode()).unwrap();
        assert_eq!(back.verb, "progress");
        assert_eq!(back.get("text"), Some("a b=c"));
        assert!(Msg::decode(b"").is_err());
        assert!(Msg::decode(b"verb\nnoequals").is_err());
        assert!(Msg::decode(&[0xff]).is_err());
    }

    /// A program this process started is its upgrade's while one is under way, no other is.
    #[test]
    #[cfg(unix)]
    fn an_upgrades_cargo_is_known() {
        let mut child = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .unwrap();
        assert!(!builds_us(child.id()));
        let under_way = Upgrading::now();
        assert!(builds_us(child.id()));
        assert!(!builds_us(1));
        drop(under_way);
        assert!(!builds_us(child.id()));
        let _ = child.kill();
        let _ = child.wait();
    }

    /// The framing, byte for byte: it never changes.
    #[test]
    fn the_framing_is_frozen() {
        let mut out = Vec::new();
        send(&mut out, &Msg::new("need").with("what", "binary")).unwrap();
        assert_eq!(out, b"\0\0\0\x10need\nwhat=binary");
        let mut big = Vec::new();
        assert!(write_frame(&mut big, &vec![0; FRAME_MAX + 1]).is_err());
        let mut r: &[u8] = &[0xff, 0xff, 0xff, 0xff];
        assert!(read_frame(&mut r).is_err());
    }

    fn an_ask() -> Ask {
        Ask {
            build: "v1.1.0".into(),
            version: "1.1.0".into(),
            protocol: 9,
            time: 1_700_000_000,
            published: true,
            uname: "Darwin arm64".into(),
            major: 15,
        }
    }

    /// This machine in a farm with admin `boss`, and `boss`'s upgrade connection to it.
    fn asked_by(dir: &Path, boss: &Identity) -> (State, tls::ClientStream, ServerStream) {
        use crate::farm::members::{Body, How, Role};
        let paths = crate::config::Paths {
            dir: dir.join("state"),
            socket: dir.join("state/d.sock"),
            config_file: dir.join("none.toml"),
        };
        let opts = crate::daemon::server::Options::for_paths(&paths);
        let st = State::new(&paths, crate::config::Config::default(), opts);
        let (key, role, how) = (boss.public(), Role::Admin, How::Code);
        st.membership.add(Body::Member { key, role, how }).unwrap();
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let at = l.local_addr().unwrap();
        let t = Duration::from_secs(30);
        let (client, server) = std::thread::scope(|s| {
            let c = s.spawn(|| tls::connect(at, boss, Intent::Upgrade, t).unwrap().0);
            let (tcp, _) = l.accept().unwrap();
            let admit = |k: &PublicKey, i| st.membership.admit(k, i);
            let (server, ..) = tls::accept(tcp, st.membership.identity(), t, &admit).unwrap();
            (c.join().unwrap(), server)
        });
        (st, client, server)
    }

    fn remove(st: &State, key: PublicKey) {
        let gone = crate::farm::members::Body::Remove { key };
        st.membership.add(gone).unwrap();
    }

    /// A member's old address may be another farm's machine now, which refuses: the member is
    /// asked at its next one all the same.
    #[test]
    fn a_strangers_refusal_leaves_the_members_other_addresses() {
        let (me, member) = (Identity::generate(), Identity::generate());
        let l = [0; 2].map(|_| std::net::TcpListener::bind("127.0.0.1:0").unwrap());
        let at = [0, 1].map(|i: usize| l[i].local_addr().unwrap());
        let reached = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|s| {
            s.spawn(|| {
                let (tcp, _) = l[0].accept().unwrap();
                let no = |_: &PublicKey, _| tls::Admit::No("not a member".into());
                let t = Duration::from_secs(30);
                assert!(tls::accept(tcp, &Identity::generate(), t, &no).is_err());
            });
            s.spawn(|| {
                let (tcp, _) = l[1].accept().unwrap();
                let any = |_: &PublicKey, _| tls::Admit::Yes;
                let t = Duration::from_secs(30);
                // The test's own connection, if the member was never asked, proves nothing.
                let asked = tls::accept(tcp, &member, t, &any).is_ok();
                reached.store(asked, std::sync::atomic::Ordering::SeqCst);
            });
            let td = tempfile::tempdir().unwrap();
            let quiet = |_: &str| {};
            let key = member.public();
            // The member proves itself and goes: that exchange is lost.
            let res = upgrade_member(&me, &key, "box", &at, 1, td.path(), &quiet);
            drop(std::net::TcpStream::connect(at[1]));
            assert!(res.is_err(), "{res:?}");
        });
        assert!(reached.into_inner());
    }

    /// An admin that opened the exchange and is removed before it asks gets no upgrade.
    #[test]
    fn an_admin_removed_before_it_asks_is_refused() {
        let td = tempfile::tempdir().unwrap();
        let boss = Identity::generate();
        let (st, mut client, server) = asked_by(td.path(), &boss);
        remove(&st, boss.public());
        send(&mut client, &an_ask().msg()).unwrap();
        let _ = serve_on(&st, server, &boss.public(), "boss", Default::default());
        let m = recv(&mut client).unwrap();
        assert_eq!(m.verb, "error");
        assert!(m.get("text").unwrap().contains("only an admin"), "{m:?}");
    }

    /// One removed while it sends has no further step run, least of all its own binary.
    #[cfg(unix)]
    #[test]
    fn an_admin_removed_while_it_sends_has_nothing_more_run() {
        let td = tempfile::tempdir().unwrap();
        let boss = Identity::generate();
        let (st, _client, server) = asked_by(td.path(), &boss);
        let (ask, key) = (an_ask(), boss.public());
        let conv = Mutex::new(Paced::new(server, STALL_MAX));
        let local = Local {
            state: &st,
            admin: &key,
            ask: &ask,
            conv: &conv,
            scratch: td.path().into(),
        };
        let t = Target {
            host: "box".into(),
            bin: String::new(),
            work: td.path().into(),
        };
        let step = || local.run(&t, "a step", &["/bin/sh", "-c", "echo ran"], &[], None);
        assert_eq!(step().unwrap(), "ran\n");
        remove(&st, key);
        assert!(step().unwrap_err().contains("only an admin"));
    }

    #[test]
    fn requests_round_trip_and_need_their_fields() {
        let a = an_ask();
        assert_eq!(Ask::from_msg(&a.msg()).unwrap(), a);
        let mut m = a.msg();
        m.fields.retain(|(k, _)| k != "build");
        assert!(Ask::from_msg(&m).unwrap_err().contains("build"));
    }

    /// An admin that leaves before it asks for anything is no failed upgrade; a request that
    /// makes no sense is.
    #[test]
    fn leaving_before_asking_is_no_failure() {
        assert!(asked(&mut io::empty()).unwrap().is_none());
        let mut wire = Vec::new();
        send(&mut wire, &Msg::new("upgrade")).unwrap();
        assert_eq!(asked(&mut &wire[..]).unwrap().unwrap().verb, "upgrade");
        let mut wire = Vec::new();
        write_frame(&mut wire, &[0xff]).unwrap();
        assert!(asked(&mut &wire[..]).is_err());
    }

    #[test]
    fn payloads_arrive_whole() {
        let dir = tempfile::tempdir().unwrap();
        let mut src = scratch_file(dir.path(), "src").unwrap();
        let body: Vec<u8> = (0..(CHUNK * 2 + 17)).map(|i| (i % 251) as u8).collect();
        src.write_all(&body).unwrap();
        let mut wire = Vec::new();
        send_payload(&mut wire, &mut src).unwrap();
        let mut out = scratch_file(dir.path(), "out").unwrap();
        recv_payload(&mut wire.as_slice(), &mut out).unwrap();
        let mut got = Vec::new();
        out.read_to_end(&mut got).unwrap();
        assert_eq!(got, body);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    /// A loopback connection whose bytes from the first end to the second pass through a
    /// thread forwarding 64 KiB at a time, each after `delay(bytes forwarded so far)`
    /// (`None`: it stops forwarding and holds the connection open). Both ends time each read
    /// and write out after `tick`.
    fn throttled(
        tick: Duration,
        delay: impl Fn(u64) -> Option<Duration> + Send + 'static,
    ) -> (std::net::TcpStream, std::net::TcpStream) {
        use std::net::{TcpListener, TcpStream};
        let pair = || {
            let l = TcpListener::bind("127.0.0.1:0").unwrap();
            let a = TcpStream::connect(l.local_addr().unwrap()).unwrap();
            let (b, _) = l.accept().unwrap();
            (a, b)
        };
        let (sender, mut pipe_in) = pair();
        let (mut pipe_out, receiver) = pair();
        std::thread::spawn(move || {
            let mut buf = vec![0u8; 64 << 10];
            let mut moved = 0u64;
            loop {
                let Some(d) = delay(moved) else {
                    std::thread::sleep(Duration::from_secs(3600));
                    return;
                };
                std::thread::sleep(d);
                let n = match pipe_in.read(&mut buf) {
                    Ok(0) | Err(_) => return,
                    Ok(n) => n,
                };
                if pipe_out.write_all(&buf[..n]).is_err() {
                    return;
                }
                moved += n as u64;
            }
        });
        for s in [&sender, &receiver] {
            s.set_read_timeout(Some(tick)).unwrap();
            s.set_write_timeout(Some(tick)).unwrap();
        }
        (sender, receiver)
    }

    /// A payload sent over `pipe` paced with stall limit `stall`: what arrived, or the
    /// receiver's error.
    fn over_pipe(
        (sender, receiver): (std::net::TcpStream, std::net::TcpStream),
        stall: Duration,
        size: usize,
    ) -> io::Result<Vec<u8>> {
        for s in [&sender, &receiver] {
            let tick = s.write_timeout().unwrap().unwrap();
            s.set_write_timeout(Some(write_tick(tick, stall))).unwrap();
        }
        let dir = tempfile::tempdir().unwrap();
        let mut src = scratch_file(dir.path(), "src").unwrap();
        let body: Vec<u8> = (0..size).map(|i| (i % 251) as u8).collect();
        src.write_all(&body).unwrap();
        let sending = std::thread::spawn(move || {
            let mut p = Paced::new(sender, stall);
            let _ = send_payload(&mut p, &mut src);
            // Held open until the receiver is done.
            std::thread::sleep(stall * 2);
        });
        let mut out = scratch_file(dir.path(), "out").unwrap();
        let mut p = Paced::new(receiver, stall);
        let res = recv_payload(&mut p, &mut out).map(|()| {
            let mut got = Vec::new();
            out.read_to_end(&mut got).unwrap();
            assert_eq!(got, body);
            got
        });
        drop(sending);
        res
    }

    /// A connected pair of loopback sockets.
    fn tcp_pair() -> (std::net::TcpStream, std::net::TcpStream) {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let a = std::net::TcpStream::connect(l.local_addr().unwrap()).unwrap();
        let (b, _) = l.accept().unwrap();
        (a, b)
    }

    /// Writes to a socket until `left` bytes are written, then shuts it down.
    struct Cut<'a> {
        s: &'a std::net::TcpStream,
        left: u64,
    }

    impl Write for Cut<'_> {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if self.left == 0 {
                let _ = self.s.shutdown(std::net::Shutdown::Both);
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            let n = (self.s).write(&buf[..buf.len().min(self.left as usize)])?;
            self.left -= n as u64;
            Ok(n)
        }

        fn flush(&mut self) -> io::Result<()> {
            (self.s).flush()
        }
    }

    /// The admin's side of one `need` on `s`: `payload` answered packed (into `packs`) when
    /// the machine decodes zstd (and `pack` is set), cut after `cut` bytes. Returns the
    /// `need` and the `data` sent.
    fn admin(
        s: std::net::TcpStream,
        payload: PathBuf,
        packs: PathBuf,
        pack_it: bool,
        cut: u64,
    ) -> std::thread::JoinHandle<Msg> {
        std::thread::spawn(move || {
            let mut r = &s;
            let need = recv(&mut r).unwrap();
            let mut f = File::open(&payload).unwrap();
            let packed =
                (pack_it && need.get("enc") == Some("zstd")).then(|| pack(&mut f, &packs).unwrap());
            let _ = answer(&mut Cut { s: &s, left: cut }, &need, &mut f, packed);
            // Held open until the machine is done.
            let _ = recv(&mut r);
            need
        })
    }

    /// Text-like bytes that pack well, of `n` bytes.
    fn payload(n: usize) -> Vec<u8> {
        let words = [
            "fn ", "let ", "mut ", "impl ", "self", "u64", "->", "{\n", "}\n", " = ",
        ];
        let mut out = Vec::with_capacity(n + 8);
        let mut x = 7u64;
        while out.len() < n {
            x = x
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            out.extend_from_slice(words[(x >> 60) as usize % words.len()].as_bytes());
            out.extend_from_slice(format!("{}", (x >> 40) % 1000).as_bytes());
        }
        out.truncate(n);
        out
    }

    /// The machine's side of one fetch of `payload` against [`admin`]: what it got.
    fn machine(dir: &Path, body: &[u8], pack_it: bool, cut: u64) -> (Result<Vec<u8>, String>, Msg) {
        let src = dir.join("payload");
        std::fs::write(&src, body).unwrap();
        let (a, b) = tcp_pair();
        let other = admin(b, src, dir.join("admin"), pack_it, cut);
        let mut out = scratch_file(dir, "out").unwrap();
        let mut p = Paced::new(a, Duration::from_secs(5));
        let res = fetch_on(&mut p, "binary", &dir.join("parts"), &mut out).map(|()| {
            let mut got = Vec::new();
            out.read_to_end(&mut got).unwrap();
            got
        });
        let _ = p.inner.shutdown(std::net::Shutdown::Both);
        (res, other.join().unwrap())
    }

    /// A packed payload cut at 30% is kept, and the next fetch asks for the rest from there,
    /// gets it, and unpacks it to the plaintext; the part is gone after.
    #[test]
    fn a_packed_payload_resumes_where_it_was_cut() {
        let dir = tempfile::tempdir().unwrap();
        let body = payload(12 << 20);
        let (first, _) = machine(dir.path(), &body, true, u64::MAX);
        assert!(first.unwrap() == body);
        let packed: u64 = std::fs::read_dir(dir.path().join("admin"))
            .unwrap()
            .map(|e| e.unwrap().metadata().unwrap().len())
            .sum();
        assert!(packed < body.len() as u64 / 2, "packed to {packed}");
        let at = packed * 3 / 10;
        let (cut, need) = machine(dir.path(), &body, true, at);
        assert!(cut.is_err());
        assert_eq!(need.get("offset"), None);
        let (_, have, _) = held_part(&dir.path().join("parts"), "binary").unwrap();
        assert!(have > 0 && have < packed, "{have} of {packed}");
        let (again, need) = machine(dir.path(), &body, true, u64::MAX);
        assert!(again.unwrap() == body);
        assert_eq!(need.get("offset"), Some(have.to_string().as_str()));
        assert_eq!(need.get("digest").map(str::len), Some(64));
        assert!(held_part(&dir.path().join("parts"), "binary").is_none());
    }

    /// A part whose bytes are not the payload's fails its digest and goes; an admin that
    /// does not pack sends the plaintext.
    #[test]
    fn a_bad_part_goes_and_an_admin_that_does_not_pack_sends_plaintext() {
        let dir = tempfile::tempdir().unwrap();
        let body = payload(6 << 20);
        let (cut, _) = machine(dir.path(), &body, true, 600 << 10);
        assert!(cut.is_err());
        let (_, have, part) = held_part(&dir.path().join("parts"), "binary").unwrap();
        let mut bytes = std::fs::read(&part).unwrap();
        bytes[(have / 2) as usize] ^= 0x55;
        std::fs::write(&part, &bytes).unwrap();
        let (bad, _) = machine(dir.path(), &body, true, u64::MAX);
        assert!(bad.is_err());
        assert!(held_part(&dir.path().join("parts"), "binary").is_none());
        let (plain, need) = machine(dir.path(), &body, false, u64::MAX);
        assert!(plain.unwrap() == body);
        assert_eq!(need.get("enc"), Some("zstd"));
    }

    /// The part of a transfer nobody resumed goes once it is old, without another fetch; one
    /// that may still grow stays.
    #[test]
    fn an_abandoned_part_goes_once_old() {
        let td = tempfile::tempdir().unwrap();
        let packs = td.path().join(PACKS);
        std::fs::create_dir_all(&packs).unwrap();
        let file = |name: &str, age: Duration| {
            let p = packs.join(name);
            let f = File::create(&p).unwrap();
            f.set_modified(std::time::SystemTime::now() - age).unwrap();
            p
        };
        let old = file("binary-aa.part", PACK_MAX_AGE * 2);
        let other = file("notes", PACK_MAX_AGE * 2);
        let new = file("source-bb.part", Duration::ZERO);
        prune(td.path());
        assert!(!old.exists());
        assert!(new.exists() && other.exists());
    }

    /// A machine that does not say it decodes gets the plaintext whole.
    #[test]
    fn a_machine_that_does_not_decode_gets_plaintext() {
        let dir = tempfile::tempdir().unwrap();
        let body = payload(1 << 20);
        let mut f = File::create(dir.path().join("p")).unwrap();
        f.write_all(&body).unwrap();
        let mut f = File::open(dir.path().join("p")).unwrap();
        let packed = pack(&mut f, &dir.path().join("admin")).unwrap();
        let mut wire = Vec::new();
        answer(
            &mut wire,
            &Msg::new("need").with("what", "binary"),
            &mut f,
            Some(packed),
        )
        .unwrap();
        let mut r = wire.as_slice();
        let m = recv(&mut r).unwrap();
        assert_eq!(m, Msg::new("data"));
        let mut out = scratch_file(dir.path(), "out").unwrap();
        recv_payload(&mut r, &mut out).unwrap();
        let mut got = Vec::new();
        out.read_to_end(&mut got).unwrap();
        assert!(got == body);
    }

    /// Over a slow link that pauses for many socket timeouts at a time, a payload arrives
    /// whole while its bytes keep moving.
    #[test]
    fn payloads_cross_a_slow_link_that_pauses() {
        let tick = Duration::from_millis(100);
        let pipe = throttled(tick, |moved| {
            Some(if (1 << 20..1 << 20 | 64 << 10).contains(&moved) {
                Duration::from_millis(800)
            } else {
                Duration::from_millis(2)
            })
        });
        let got = over_pipe(pipe, Duration::from_secs(5), 2 << 20).unwrap();
        assert_eq!(got.len(), 2 << 20);
    }

    /// A link on which nothing moves any more ends the transfer once its stall limit is over,
    /// saying so.
    #[test]
    fn a_link_that_stops_ends_after_the_stall_limit() {
        let tick = Duration::from_millis(100);
        let pipe = throttled(tick, |moved| (moved < 1 << 20).then_some(Duration::ZERO));
        let started = Instant::now();
        let e = over_pipe(pipe, Duration::from_secs(1), 4 << 20).unwrap_err();
        let took = started.elapsed();
        assert_eq!(e.kind(), io::ErrorKind::TimedOut, "{e}");
        assert!(e.to_string().contains("no byte moved for 1 s"), "{e}");
        assert!(took >= Duration::from_secs(1), "{took:?}");
        assert!(took < Duration::from_secs(10), "{took:?}");
    }

    /// A lost connection is told with the machine, the address it was reached at and what
    /// moved; the machine's own error as it said it.
    #[test]
    fn a_lost_exchange_names_its_link() {
        let at: SocketAddr = "100.64.0.7:47811".parse().unwrap();
        let e = lost_over(
            &format!("{LOST}Broken pipe (os error 32)"),
            "box",
            at,
            "12.0 MB sent, 0.0 MB received",
        );
        assert_eq!(
            e,
            "the upgrade exchange with box over 100.64.0.7:47811 was lost (12.0 MB sent, 0.0 MB \
             received): Broken pipe (os error 32)"
        );
        assert_eq!(lost_over("no cargo there", "box", at, ""), "no cargo there");
    }
}
