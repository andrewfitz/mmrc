//! The machine-wide jobserver: a FIFO of tokens shared by every rustc the daemon
//! lets run, so their codegen threads together stay within the machine's parallelism.

#[cfg(unix)]
use crate::sys::fs::{FileTypeExt, OpenOptionsExt, OsStrExt, PermissionsExt};
#[cfg(unix)]
use std::ffi::CString;
#[cfg(unix)]
use std::fs::File;
use std::io;
#[cfg(unix)]
use std::io::{Read, Write};
#[cfg(unix)]
use std::os::fd::{AsRawFd, RawFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

#[cfg(windows)]
#[path = "jobserver_windows.rs"]
mod windows;
#[cfg(windows)]
pub use windows::{Fifo, exists, free, gone, keep, private};

/// Whether the jobserver `auth` names still exists: a `fifo:<path>`'s FIFO is there (any other
/// form is assumed to be).
#[cfg(unix)]
pub fn exists(auth: &str) -> bool {
    auth.strip_prefix("fifo:")
        .is_none_or(|p| Path::new(p).exists())
}

/// Whether the jobserver `auth` names has gone.
#[cfg(unix)]
pub fn gone(auth: &str) -> bool {
    !exists(auth)
}

/// The tokens now in the jobserver `auth` names (`fifo:<path>`), none taken; 0 if it can't be
/// read or has another form.
#[cfg(unix)]
pub fn free(auth: &str) -> usize {
    let Some(path) = auth.strip_prefix("fifo:") else {
        return 0;
    };
    // Without blocking: opening a FIFO nobody writes to would wait.
    let Ok(fifo) = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
    else {
        return 0;
    };
    let mut n: libc::c_int = 0;
    // SAFETY: an open descriptor; FIONREAD writes one int.
    let ok = unsafe { libc::ioctl(fifo.as_raw_fd(), libc::FIONREAD, &mut n) } == 0;
    if ok {
        usize::try_from(n).unwrap_or(0)
    } else {
        0
    }
}

/// A FIFO holding token bytes. Its owner keeps it open (read-write) for as long as it lives, so
/// the pipe buffer, and the tokens in it, persist while no rustc has it open.
#[cfg(unix)]
#[derive(Debug)]
pub struct Fifo {
    path: PathBuf,
    fifo: File,
}

#[cfg(unix)]
impl Fifo {
    /// Make the FIFO at `path` (replacing whatever stale file is there), mode 0600, holding
    /// `tokens` tokens.
    pub fn create(path: &Path, tokens: usize) -> io::Result<Fifo> {
        let text = path.to_str().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "jobserver path is not UTF-8")
        })?;
        // rustc splits MAKEFLAGS on whitespace; such a path could not be passed to it.
        if text.chars().any(char::is_whitespace) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "jobserver path contains whitespace",
            ));
        }
        remove_if_present(path)?;
        let c = CString::new(path.as_os_str().as_bytes())
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        // SAFETY: mkfifo on a NUL-terminated path.
        if unsafe { libc::mkfifo(c.as_ptr(), 0o600) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // The umask may have narrowed the mode.
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
        // Read-write: opening never blocks waiting for a peer, and the FIFO always has a reader
        // and a writer, so writes never fail and reads never see EOF.
        let fifo = File::options()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC | libc::O_NOFOLLOW)
            .open(path)?;
        if !fifo.metadata()?.file_type().is_fifo() {
            return Err(io::Error::other("jobserver path is not a FIFO"));
        }
        (&fifo).write_all(&vec![b'+'; tokens])?;
        Ok(Fifo {
            path: path.to_path_buf(),
            fifo,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The `--jobserver-auth=` value rustc is given: `fifo:<path>`.
    pub fn auth(&self) -> String {
        format!("fifo:{}", self.path.display())
    }

    /// Tokens in the FIFO right now (taken without blocking and put back).
    pub fn available(&self) -> io::Result<usize> {
        let mut f = &self.fifo;
        let (mut n, mut buf) = (0, [0u8; 4096]);
        let res = loop {
            match f.read(&mut buf) {
                // Cannot happen while we hold a write end; stop rather than spin.
                Ok(0) => break Ok(()),
                Ok(k) => n += k,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break Ok(()),
                Err(e) => break Err(e),
            }
        };
        f.write_all(&vec![b'+'; n])?;
        res.map(|()| n)
    }

    /// Take one token without blocking: false if there is none.
    fn take(&self) -> bool {
        let mut b = [0u8; 1];
        loop {
            match (&self.fifo).read(&mut b) {
                Ok(1) => return true,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                _ => return false,
            }
        }
    }

    /// Put one token back.
    fn give(&self) {
        self.give_n(1);
    }

    /// Put `n` tokens in.
    fn give_n(&self, n: usize) {
        // The pipe buffer holds far more than any token count: this cannot block or fail.
        let _ = (&self.fifo).write_all(&vec![b'+'; n]);
    }

    /// Take every token in it now, without blocking; how many.
    fn drain(&self) -> usize {
        let (mut n, mut buf) = (0, [0u8; 4096]);
        loop {
            match (&self.fifo).read(&mut buf) {
                Ok(0) => return n,
                Ok(k) => n += k,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => return n,
            }
        }
    }
}

/// Whether rustc can be handed a FIFO path in `dir`: UTF-8, no whitespace (rustc splits
/// MAKEFLAGS on whitespace).
#[cfg(unix)]
fn passable(dir: &Path) -> bool {
    dir.to_str()
        .is_some_and(|t| !t.chars().any(char::is_whitespace))
}

/// Where private FIFO dirs may go: `$TMPDIR`, then `/tmp`.
fn private_bases() -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = std::env::var_os("TMPDIR")
        .map(PathBuf::from)
        .into_iter()
        .collect();
    v.push(PathBuf::from("/tmp"));
    v
}

/// Where the FIFOs of state dir `dir` go: `dir` itself if rustc can be handed a
/// path in it, else `<base>/mmrc-<uid>/<digest of dir>` under the first of `bases` that is
/// absolute and passable and where `mmrc-<uid>` is (or is made) a real directory this user
/// owns, mode 0700. One per state dir, so a daemon removing an earlier one's FIFOs never
/// touches another state dir's.
#[cfg(unix)]
fn fifo_dir(dir: &Path, bases: &[PathBuf]) -> io::Result<PathBuf> {
    if passable(dir) {
        return Ok(dir.to_path_buf());
    }
    // SAFETY: geteuid cannot fail.
    let uid = unsafe { libc::geteuid() };
    let digest = blake3::hash(dir.as_os_str().as_bytes()).to_hex();
    let mut why = Vec::new();
    for base in bases {
        if !base.is_absolute() || !passable(base) {
            continue;
        }
        let own = base.join(format!("mmrc-{uid}"));
        match private(&own, uid) {
            Ok(()) => {
                let d = own.join(&digest.as_str()[..16]);
                tracing::info!(
                    "the state dir's path cannot be passed to rustc (whitespace or not UTF-8): \
                     jobserver FIFOs in {}",
                    d.display()
                );
                return Ok(d);
            }
            Err(e) => why.push(format!("{}: {e}", own.display())),
        }
    }
    Err(io::Error::other(format!(
        "the state dir's path has whitespace or is not UTF-8, and no private dir could be \
         had ({})",
        why.join("; ")
    )))
}

/// Where the token files of state dir `dir` go: `dir` (rustc is handed a semaphore name, not
/// a path).
#[cfg(windows)]
fn fifo_dir(dir: &Path, _bases: &[PathBuf]) -> io::Result<PathBuf> {
    Ok(dir.to_path_buf())
}

/// Make `own` a directory of user `uid` only (mode 0700), or check that it is one: a symlink,
/// or anyone else's, is refused.
#[cfg(unix)]
fn private(own: &Path, uid: crate::sys::Uid) -> io::Result<()> {
    use crate::sys::fs::{DirBuilderExt, MetadataExt};
    match std::fs::DirBuilder::new().mode(0o700).create(own) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    let m = std::fs::symlink_metadata(own)?;
    if !m.file_type().is_dir() {
        return Err(io::Error::other("not a directory"));
    }
    if m.uid() != uid {
        return Err(io::Error::other(format!("owned by uid {}", m.uid())));
    }
    if m.mode() & 0o077 != 0 {
        std::fs::set_permissions(own, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn remove_if_present(path: &Path) -> io::Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

/// One generation of the jobserver: a FIFO and the runs handed it.
#[derive(Debug)]
struct Epoch {
    fifo: Fifo,
    /// Runs handed this FIFO and not yet over (changed under the jobserver's lock).
    sessions: usize,
    /// Of those, the ones holding an implicit token taken from it ([`Session::take`]).
    held: usize,
    /// Retired: the most codegen tokens its rustcs may still hold (taken from its FIFO before
    /// it retired, when what was left in it was taken out). Shrinks as its runs end.
    out: usize,
}

impl Epoch {
    fn new(fifo: Fifo) -> Epoch {
        Epoch {
            fifo,
            sessions: 0,
            held: 0,
            out: 0,
        }
    }
}

/// The machine-wide jobserver: a FIFO of tokens for every rustc the daemon lets run, rotated in
/// epochs. Tokens a killed rustc held are lost to its FIFO for good, and tokens an orphaned rustc
/// returns late would inflate it, and under continuous load there is never a moment to recount.
/// So when a rustc dies (`rotate_now`), every `rotate_every`, and whenever the FIFO is found
/// short (or over) once its last run has ended, new runs get a fresh FIFO
/// (`<dir>/jobserver-<tag>-<epoch>.fifo`, `epoch_path`); an old FIFO is unlinked and closed when
/// its last run ends.
///
/// Accounting across epochs. A new FIFO is filled with `tokens − held_in_retired`, the
/// implicit tokens runs of retired epochs still hold; each of those goes into the current FIFO
/// when its run ends. What was left in the FIFO that retires is taken out, so its rustcs keep
/// only the codegen tokens they hold (`out`). If those, over every retired epoch, add up to
/// more than `tokens`, the new FIFO is that much shorter until they come back. So the current
/// epoch and the implicit tokens make at most `tokens` threads, the retired epochs' codegen at
/// most `tokens` more: threads stay ≤ 2 × `tokens` however many epochs overlap.
#[derive(Debug)]
pub struct Jobserver {
    dir: PathBuf,
    /// Names this jobserver's FIFOs (see [`epoch_path`]).
    tag: String,
    /// Tokens a new epoch starts with (changed by [`Jobserver::set_tokens`]).
    tokens: AtomicUsize,
    rotate_every: Duration,
    inner: Mutex<Inner>,
    /// Removes earlier daemons' FIFOs once their grace is over (joined only by tests).
    #[cfg_attr(not(test), allow(dead_code))]
    reaper: Mutex<Option<std::thread::JoinHandle<()>>>,
}

#[derive(Debug)]
struct Inner {
    current: Arc<Mutex<Epoch>>,
    /// Earlier epochs some run still uses.
    retired: Vec<Arc<Mutex<Epoch>>>,
    /// Tokens put into the current epoch (its fill, and implicit tokens of retired runs since):
    /// in its FIFO, or held by its runs as implicit or codegen tokens.
    world: usize,
    /// Number of the next epoch.
    next: u64,
    since: Instant,
}

/// A token store to wait on ([`Session::waitable`]).
#[cfg(unix)]
pub type Waitable = RawFd;
/// A token store to wait on ([`Session::waitable`]).
#[cfg(windows)]
pub type Waitable = windows_sys::Win32::Foundation::HANDLE;

/// One run that may draw on its epoch's FIFO, until dropped. Admission holds one per admitted
/// compile, from which it took that compile's implicit token.
#[derive(Debug)]
pub struct Session {
    js: Arc<Jobserver>,
    epoch: Arc<Mutex<Epoch>>,
    auth: String,
    /// It holds an implicit token taken from its FIFO.
    holds: AtomicBool,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

impl Jobserver {
    /// A jobserver in `dir` with `tokens` tokens per epoch, rotated every `rotate_every`.
    /// FIFOs of earlier daemons in `dir` are removed `grace` after: a wrapper an
    /// earlier daemon admitted may still be handing its FIFO to rustc, and a rustc whose FIFO
    /// is gone fails ("failed to connect to jobserver"). Ours are named by a tag unique to
    /// this instance (`instance_tag`), so they never collide with theirs, even when an
    /// earlier daemon had our pid.
    pub fn create(
        dir: &Path,
        tokens: usize,
        rotate_every: Duration,
        grace: Duration,
    ) -> io::Result<Jobserver> {
        let mut stale = Vec::new();
        if let Ok(rd) = std::fs::read_dir(dir) {
            for e in rd.flatten() {
                let name = e.file_name();
                let name = name.to_string_lossy();
                let ours = name == "jobserver.fifo"
                    || name.starts_with("jobserver-") && name.ends_with(".fifo");
                if ours {
                    stale.push(e.path());
                }
            }
        }
        let tag = instance_tag();
        let first = Fifo::create(&epoch_path(dir, &tag, 0), tokens)?;
        let reaper = if stale.is_empty() {
            None
        } else if grace.is_zero() {
            for p in &stale {
                remove_if_present(p)?;
            }
            None
        } else {
            // A Windows semaphore goes with the last handle to it, the daemon that made it
            // killed or not: held here until the grace is over.
            #[cfg(windows)]
            let held: Vec<_> = stale.iter().filter_map(|p| keep(p)).collect();
            // A one-shot timer, not a poll. If no thread can be had, they stay until the next
            // daemon's grace ends: harmless.
            std::thread::Builder::new()
                .name("mmrc-fifo-grace".into())
                .spawn(move || {
                    std::thread::sleep(grace);
                    #[cfg(windows)]
                    drop(held);
                    for p in &stale {
                        let _ = remove_if_present(p);
                    }
                })
                .ok()
        };
        Ok(Jobserver {
            dir: dir.to_path_buf(),
            tag,
            tokens: AtomicUsize::new(tokens),
            rotate_every,
            inner: Mutex::new(Inner {
                current: Arc::new(Mutex::new(Epoch::new(first))),
                retired: Vec::new(),
                world: tokens,
                next: 1,
                since: Instant::now(),
            }),
            reaper: Mutex::new(reaper),
        })
    }

    /// The daemon's jobserver in state dir `dir` (or, if rustc could not be given a path in
    /// it, in a private dir: [`fifo_dir`]); `Err(why)` (logged) if `tokens` is 0 or it cannot
    /// be made. Never fatal: compiles then use cargo's jobserver, and status says
    /// so. Earlier daemons' FIFOs go `grace` after.
    pub fn start(
        dir: &Path,
        tokens: usize,
        rotate_every: Duration,
        grace: Duration,
    ) -> Result<Arc<Jobserver>, String> {
        Jobserver::start_with(dir, tokens, rotate_every, grace, &private_bases())
    }

    /// [`Jobserver::start`], a private dir going under the first usable of `bases`.
    fn start_with(
        dir: &Path,
        tokens: usize,
        rotate_every: Duration,
        grace: Duration,
        bases: &[PathBuf],
    ) -> Result<Arc<Jobserver>, String> {
        if tokens == 0 {
            return Err("no tokens".to_string());
        }
        let made = fifo_dir(dir, bases).and_then(|d| {
            std::fs::create_dir_all(&d)?;
            Jobserver::create(&d, tokens, rotate_every, grace)
        });
        made.map(Arc::new).map_err(|e| {
            // Rate-limited: the daemon tries again while it has none (`State::retry_jobserver`).
            crate::log::limited("jobserver_off", |n| {
                tracing::error!(
                    "jobserver disabled ({}): {e}{}",
                    dir.display(),
                    crate::log::more(n)
                )
            });
            e.to_string()
        })
    }

    /// Wait until earlier daemons' FIFOs are removed (tests).
    #[cfg(test)]
    fn reaped(&self) {
        if let Some(h) = lock(&self.reaper).take() {
            let _ = h.join();
        }
    }

    /// The FIFO new runs get now.
    pub fn path(&self) -> PathBuf {
        lock(&lock(&self.inner).current).fifo.path().to_path_buf()
    }

    /// The `--jobserver-auth=` value new runs get now.
    pub fn auth(&self) -> String {
        lock(&lock(&self.inner).current).fifo.auth()
    }

    pub fn tokens(&self) -> usize {
        self.tokens.load(Ordering::Relaxed)
    }

    /// Change the token count: new runs get a fresh FIFO with `tokens` tokens at once. Tokens
    /// held from the old epoch are dropped when returned, so none is revoked.
    pub fn set_tokens(&self, tokens: usize) {
        let mut g = lock(&self.inner);
        if self.tokens.swap(tokens, Ordering::Relaxed) != tokens {
            self.rotate(&mut g);
        }
    }

    /// Admit a run, handed the current epoch's FIFO (rotating first if the epoch is due); it
    /// lasts until the [`Session`] is dropped.
    pub fn session(self: &Arc<Self>) -> Session {
        let mut g = lock(&self.inner);
        if g.since.elapsed() >= self.rotate_every {
            self.rotate(&mut g);
        }
        let epoch = g.current.clone();
        let mut e = lock(&epoch);
        e.sessions += 1;
        let auth = e.fifo.auth();
        drop(e);
        Session {
            js: self.clone(),
            epoch,
            auth,
            holds: AtomicBool::new(false),
        }
    }

    /// Start a new epoch now (a rustc died, maybe holding codegen tokens), whatever the
    /// timer says. The timer stays as a backstop.
    pub fn rotate_now(&self) {
        let mut g = lock(&self.inner);
        self.rotate(&mut g);
    }

    /// Tokens in the current FIFO now: what new compiles and codegen threads can take.
    pub fn available(&self) -> usize {
        let g = lock(&self.inner);
        let e = lock(&g.current);
        e.fifo.available().unwrap_or(0)
    }

    /// Runs currently holding a [`Session`], in every epoch.
    pub fn sessions(&self) -> usize {
        let g = lock(&self.inner);
        std::iter::once(&g.current)
            .chain(&g.retired)
            .map(|e| lock(e).sessions)
            .sum()
    }

    /// FIFOs of earlier epochs still in use.
    pub fn retired(&self) -> usize {
        lock(&self.inner).retired.len()
    }

    /// Start a new epoch with a fresh FIFO; the old one is unlinked now if no run uses it, else
    /// when its last run ends. On failure the current epoch stays (logged), refitted to the
    /// token count ([`Jobserver::refit`]), with what a killed rustc took put back once no run
    /// uses it.
    fn rotate(&self, g: &mut Inner) {
        let path = epoch_path(&self.dir, &self.tag, g.next);
        let fifo = match Fifo::create(&path, 0) {
            Ok(f) => f,
            Err(e) => {
                tracing::warn!("new jobserver epoch ({}): {e}", path.display());
                // Try again after another full period rather than on every session.
                g.since = Instant::now();
                let (unused, there) = {
                    let e = lock(&g.current);
                    (e.sessions == 0, e.fifo.available())
                };
                // With no run left, what its FIFO lacks is lost: a killed rustc took it.
                if let (true, Ok(there)) = (unused, there) {
                    g.world = there;
                }
                self.refit(g);
                return;
            }
        };
        g.next += 1;
        g.since = Instant::now();
        let old = std::mem::replace(&mut g.current, Arc::new(Mutex::new(Epoch::new(fifo))));
        {
            let mut o = lock(&old);
            // Its rustcs keep only the codegen tokens they hold: the rest of the world it had
            // (beyond its runs' implicit tokens) is out of its FIFO now, or lost.
            let left = o.fifo.drain();
            o.out = g.world.saturating_sub(o.held).saturating_sub(left);
        }
        let in_use = lock(&old).sessions > 0;
        if in_use {
            g.retired.push(old);
        } else {
            let _ = remove_if_present(lock(&old).fifo.path());
        }
        g.world = 0;
        self.top_up(g);
    }

    /// What the current epoch should hold (see [`Jobserver`]): `tokens` less the implicit
    /// tokens retired runs hold, and less what retired codegen holds beyond `tokens`.
    fn target(&self, g: &Inner) -> usize {
        let (mut held, mut out) = (0, 0);
        for r in &g.retired {
            let r = lock(r);
            held += r.held;
            out += r.out;
        }
        let tokens = self.tokens();
        tokens
            .saturating_sub(held)
            .saturating_sub(out.saturating_sub(tokens))
    }

    /// Bring the current epoch to its [`Jobserver::target`] in place: tokens beyond it are taken
    /// out of its FIFO, as many as are in it now (those its runs hold stay theirs), and what it
    /// lacks is put in.
    fn refit(&self, g: &mut Inner) {
        let over = g.world.saturating_sub(self.target(g));
        if over == 0 {
            return self.top_up(g);
        }
        let e = lock(&g.current);
        let mut taken = 0;
        while taken < over && e.fifo.take() {
            taken += 1;
        }
        drop(e);
        g.world -= taken;
    }

    /// Put into the current FIFO what it lacks of its [`Jobserver::target`].
    fn top_up(&self, g: &mut Inner) {
        let n = self.target(g).saturating_sub(g.world);
        if n > 0 {
            lock(&g.current).fifo.give_n(n);
            g.world += n;
        }
    }
}

/// `<dir>/jobserver-<tag>-<epoch>.fifo` (see [`instance_tag`]).
fn epoch_path(dir: &Path, tag: &str, n: u64) -> PathBuf {
    dir.join(format!("jobserver-{tag}-{n}.fifo"))
}

/// A token store of one piece of admitted work's own, beside the jobserver's FIFO: the work
/// and its children take tokens from it and put them back; the daemon puts tokens in (lends
/// them) and takes idle ones out. Removed when dropped.
#[derive(Debug)]
pub struct Loan {
    fifo: Fifo,
}

impl Jobserver {
    /// A loan named for `id` (`<dir>/jobserver-<tag>-loan-<id>.fifo`, so a later daemon
    /// removes it as an earlier one's FIFO) holding `tokens` tokens.
    pub fn loan(&self, id: u64, tokens: usize) -> io::Result<Loan> {
        let path = self
            .dir
            .join(format!("jobserver-{}-loan-{id}.fifo", self.tag));
        match Fifo::create(&path, tokens) {
            Ok(fifo) => Ok(Loan { fifo }),
            Err(e) => {
                // Made but not opened (no descriptor left): no later loan has this name, so
                // nothing else would remove it.
                let _ = remove_if_present(&path);
                Err(e)
            }
        }
    }
}

impl Loan {
    /// The `--jobserver-auth=` value naming it: `fifo:<path>` on Unix, the semaphore's name on
    /// Windows.
    pub fn auth(&self) -> String {
        self.fifo.auth()
    }

    /// Put one token in.
    pub fn lend(&self) {
        self.fifo.give();
    }

    /// Take one idle token out without blocking: false if there is none.
    pub fn reclaim(&self) -> bool {
        self.fifo.take()
    }

    /// Tokens in it now, taken by none.
    pub fn idle(&self) -> usize {
        self.fifo.available().unwrap_or(0)
    }
}

impl Drop for Loan {
    fn drop(&mut self) {
        let _ = remove_if_present(self.fifo.path());
    }
}

/// `<pid>-<nanos>-<id>`: unique to one jobserver. The pid and the wall-clock nanoseconds
/// at its creation tell it from an earlier daemon's, also one that had the same pid (else
/// its leftover FIFO, reaped after the grace, would take ours with it); `id` numbers the
/// jobservers of this process (tests run several).
fn instance_tag() -> String {
    let id = INSTANCES.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    format!("{}-{nanos:x}-{id}", std::process::id())
}

/// Jobservers made by this process so far.
static INSTANCES: AtomicU64 = AtomicU64::new(0);

impl Session {
    /// What to wait on for a token of this run (open while the session lives): its FIFO's
    /// descriptor on Unix, its semaphore on Windows.
    pub fn waitable(&self) -> Waitable {
        #[cfg(unix)]
        {
            self.as_raw_fd()
        }
        #[cfg(windows)]
        {
            lock(&self.epoch).fifo.handle()
        }
    }

    /// The `--jobserver-auth=` value for this run: its epoch's FIFO.
    pub fn auth(&self) -> &str {
        &self.auth
    }

    /// Take one token from this run's FIFO without blocking, as its implicit token: false if
    /// there is none. One per session.
    pub fn take(&self) -> bool {
        let mut e = lock(&self.epoch);
        if self.holds.load(Ordering::Relaxed) || !e.fifo.take() {
            return false;
        }
        e.held += 1;
        self.holds.store(true, Ordering::Relaxed);
        true
    }

    /// Its run died or stopped, maybe holding codegen tokens of its FIFO: start a new epoch
    /// if its epoch is the current one; true if it was. A retired epoch's FIFO feeds no new run,
    /// and its tokens out are settled when its last run ends, so one rotation covers every
    /// rustc of an epoch (not one per rustc a cargo's death kills).
    pub fn rotate_if_current(&self) -> bool {
        let mut g = lock(&self.js.inner);
        if !Arc::ptr_eq(&self.epoch, &g.current) {
            return false;
        }
        self.js.rotate(&mut g);
        true
    }

    /// [`Session::take`], only while its epoch is the current one: a session taken before a
    /// rotation must not admit a run on a retired FIFO's token (one a codegen thread gave back
    /// late).
    pub fn take_if_current(&self) -> bool {
        let g = lock(&self.js.inner);
        Arc::ptr_eq(&self.epoch, &g.current) && self.take()
    }

    /// Return the token taken with [`Session::take`] (a no-op if it holds none). A token of an
    /// epoch since retired goes into the current FIFO, which was made without it.
    pub fn give_back(&self) {
        let mut g = lock(&self.js.inner);
        self.give_back_locked(&mut g);
    }

    fn give_back_locked(&self, g: &mut Inner) {
        if !self.holds.swap(false, Ordering::Relaxed) {
            return;
        }
        let current = Arc::ptr_eq(&self.epoch, &g.current);
        let mut e = lock(&self.epoch);
        e.held = e.held.saturating_sub(1);
        if current {
            e.fifo.give();
        } else {
            drop(e);
            self.js.top_up(g);
        }
    }
}

/// This run's FIFO, to wait for a token on (it stays open while the session lives).
#[cfg(unix)]
impl AsRawFd for Session {
    fn as_raw_fd(&self) -> RawFd {
        lock(&self.epoch).fifo.fifo.as_raw_fd()
    }
}

impl Drop for Session {
    /// The last run of a retired epoch unlinks its FIFO (closed once the epoch is dropped). The
    /// last run of the current epoch checks its count: any shortfall (tokens a killed rustc
    /// took) or excess (tokens returned late) starts a new epoch.
    fn drop(&mut self) {
        let mut g = lock(&self.js.inner);
        self.give_back_locked(&mut g);
        let current = Arc::ptr_eq(&self.epoch, &g.current);
        let mut e = lock(&self.epoch);
        e.sessions = e.sessions.saturating_sub(1);
        if !current {
            // Its rustc is done: codegen tokens it gave back no longer count as out.
            let back = e.fifo.drain();
            e.out = e.out.saturating_sub(back);
            if e.sessions == 0 {
                let _ = remove_if_present(e.fifo.path());
                drop(e);
                g.retired.retain(|r| !Arc::ptr_eq(r, &self.epoch));
            } else {
                drop(e);
            }
            self.js.top_up(&mut g);
            return;
        }
        if e.sessions == 0 && e.fifo.available().ok() != Some(g.world) {
            drop(e);
            self.js.rotate(&mut g);
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// A non-blocking reader and writer of the FIFO, as another process would open it.
    fn open(path: &Path) -> File {
        File::options()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(path)
            .unwrap()
    }

    /// Take every token in the FIFO without blocking.
    fn drain(f: &mut File) -> usize {
        let mut n = 0;
        let mut b = [0u8; 64];
        loop {
            match f.read(&mut b) {
                Ok(k) => {
                    assert!(b[..k].iter().all(|&c| c == b'+'));
                    n += k;
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return n,
                Err(e) => panic!("read: {e}"),
            }
        }
    }

    #[test]
    fn fifo_holds_configured_tokens() {
        let td = tempfile::tempdir().unwrap();
        let path = td.path().join("jobserver-0.fifo");
        // A stale file from an earlier daemon is replaced.
        std::fs::write(&path, b"stale").unwrap();
        let js = Fifo::create(&path, 3).unwrap();
        assert_eq!(js.auth(), format!("fifo:{}", path.display()));
        let meta = std::fs::symlink_metadata(&path).unwrap();
        assert!(meta.file_type().is_fifo());
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        assert_eq!(js.available().unwrap(), 3);

        let mut r = File::options()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&path)
            .unwrap();
        let mut b = [0u8; 1];
        for _ in 0..3 {
            assert_eq!(r.read(&mut b).unwrap(), 1);
            assert_eq!(b[0], b'+');
        }
        // The N+1th read would block: there are exactly N tokens.
        let e = r.read(&mut b).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::WouldBlock);
    }

    fn jobserver(tokens: usize, every: Duration) -> (tempfile::TempDir, Arc<Jobserver>) {
        let td = tempfile::tempdir().unwrap();
        let js = Arc::new(Jobserver::create(td.path(), tokens, every, Duration::ZERO).unwrap());
        (td, js)
    }

    fn path_of(s: &Session) -> PathBuf {
        PathBuf::from(s.auth().strip_prefix("fifo:").unwrap())
    }

    /// Under continuous load (never idle), tokens a killed rustc took in one epoch don't
    /// reduce the next, and the old FIFO goes when its last run ends.
    #[test]
    fn epochs_rotate_under_load_and_old_fifo_goes_with_last_run() {
        let every = Duration::from_millis(200);
        let (td, js) = jobserver(4, every);
        let a = js.session();
        let old = path_of(&a);
        assert_eq!(old, epoch_path(td.path(), &js.tag, 0));
        // A rustc of `a` takes 3 tokens and is killed holding them.
        open(&old).read_exact(&mut [0u8; 3]).unwrap();
        std::thread::sleep(every + Duration::from_millis(50));
        let b = js.session();
        let new = path_of(&b);
        assert_ne!(new, old, "a new epoch for new runs");
        assert_eq!(js.path(), new);
        assert_eq!(drain(&mut open(&new)), 4, "the new epoch has every token");
        open(&new).write_all(b"++++").unwrap();
        assert!(old.exists(), "still in use by a");
        assert_eq!((js.sessions(), js.retired()), (2, 1));
        drop(a);
        assert!(!old.exists(), "unlinked with its last run");
        assert_eq!((js.sessions(), js.retired()), (1, 0));
        // Within the period, new runs share the current epoch.
        let c = js.session();
        assert_eq!(path_of(&c), new);
        drop((b, c));
        assert_eq!(js.sessions(), 0);
        assert_eq!(js.path(), new, "full count when idle: no rotation");
    }

    /// The last run of the current epoch leaving it short (or over) starts a new epoch; the old
    /// idle-refill could overfill when an orphaned rustc returned tokens late.
    #[test]
    fn idle_epoch_with_wrong_count_is_replaced() {
        let (_td, js) = jobserver(4, Duration::from_secs(3600));
        let a = js.session();
        let first = path_of(&a);
        let mut orphan = open(&first);
        orphan.read_exact(&mut [0u8; 2]).unwrap();
        drop(a);
        let second = js.path();
        assert_ne!(second, first, "short: rotated");
        assert!(!first.exists());
        assert_eq!(drain(&mut open(&second)), 4);
        open(&second).write_all(b"++++").unwrap();
        // The orphan returns its tokens late: into the dead FIFO, not the live one.
        orphan.write_all(b"++").unwrap();
        assert_eq!(drain(&mut open(&second)), 4);
        open(&second).write_all(b"++++").unwrap();
        // Extra tokens in the live FIFO (returned late by a run of this epoch) also rotate.
        let b = js.session();
        open(&second).write_all(b"+++").unwrap();
        drop(b);
        let third = js.path();
        assert_ne!(third, second);
        assert_eq!(drain(&mut open(&third)), 4);
        // An exact count at idle keeps the epoch.
        open(&third).write_all(b"++++").unwrap();
        drop(js.session());
        assert_eq!(js.path(), third);
    }

    /// A rotation leaves out the implicit tokens runs of retired epochs hold;
    /// each comes back to the current FIFO as its run ends, never more than `tokens` in all.
    #[test]
    fn rotation_bounds_threads_at_twice_cores() {
        let (_td, js) = jobserver(4, Duration::from_secs(3600));
        let runs: Vec<Session> = (0..3).map(|_| js.session()).collect();
        for r in &runs {
            assert!(r.take(), "an implicit token");
        }
        let old = path_of(&runs[0]);
        js.rotate_now();
        let new = js.path();
        assert_ne!(new, old);
        assert_eq!(js.available(), 1, "4 less the 3 implicit tokens still held");
        assert_eq!(
            tokens_in(&old),
            0,
            "what was left in the old FIFO was taken out"
        );
        for (i, r) in runs.into_iter().enumerate() {
            r.give_back();
            drop(r);
            assert_eq!(js.available(), 2 + i, "each run's end adds 1");
        }
        assert!(!old.exists());
        assert_eq!(js.retired(), 0);
        // Never more: an idle exact count keeps the epoch.
        drop(js.session());
        assert_eq!((js.path(), js.available()), (new, 4));
    }

    /// Codegen tokens held in retired epochs beyond `tokens` shorten the current FIFO until
    /// they come back: at most 2 × `tokens` threads however many epochs overlap.
    #[test]
    fn overlapping_epochs_never_exceed_twice_tokens() {
        let (_td, js) = jobserver(4, Duration::from_secs(3600));
        // Epoch 0: run A, its rustc holding 3 codegen tokens.
        let a = js.session();
        assert!(a.take());
        let mut a_rustc = open(&path_of(&a));
        a_rustc.read_exact(&mut [0u8; 3]).unwrap();
        js.rotate_now();
        // Epoch 1: 4 − 1 (A's implicit token); run B takes one, its rustc 2 more.
        assert_eq!(js.available(), 3);
        let b = js.session();
        assert!(b.take());
        let mut b_rustc = open(&path_of(&b));
        b_rustc.read_exact(&mut [0u8; 2]).unwrap();
        js.rotate_now();
        // Retired codegen: 3 + 2 = 5 > 4. Epoch 2: 4 − 2 implicit − 1 over.
        assert_eq!(js.available(), 1);
        // Threads: A 1 + 3, B 1 + 2, and 1 more from the current FIFO = 8 = 2 × 4.
        // A's rustc gives its codegen tokens back and A ends: everything of A is back.
        a_rustc.write_all(b"+++").unwrap();
        a.give_back();
        drop(a);
        assert_eq!(
            js.available(),
            3,
            "A's implicit token, and the excess its codegen held"
        );
        b_rustc.write_all(b"++").unwrap();
        b.give_back();
        drop(b);
        assert_eq!(js.available(), 4);
        assert_eq!(js.retired(), 0);
    }

    fn tokens_in(path: &Path) -> usize {
        let mut f = open(path);
        let n = drain(&mut f);
        f.write_all(&vec![b'+'; n]).unwrap();
        n
    }

    /// A state dir whose path has whitespace (rustc splits MAKEFLAGS on it) still
    /// gets the machine jobserver: its FIFOs go to a private dir with a usable path.
    #[test]
    fn spaced_state_dir_still_gets_a_jobserver() {
        let td = tempfile::tempdir().unwrap();
        let spaced = td.path().join("My Drive");
        std::fs::create_dir(&spaced).unwrap();
        let js = Jobserver::start(&spaced, 2, Duration::from_secs(3600), Duration::ZERO)
            .into_iter()
            .next()
            .expect("a jobserver despite the space");
        let fifo = js.path();
        let text = fifo.to_str().unwrap();
        assert!(!text.chars().any(char::is_whitespace), "{text}");
        assert!(
            std::fs::symlink_metadata(&fifo)
                .unwrap()
                .file_type()
                .is_fifo()
        );
        let own = fifo.parent().unwrap().to_path_buf();
        drop(js);
        let _ = std::fs::remove_dir_all(&own);
    }

    /// The private FIFO dir: one per state dir under `mmrc-<uid>` (0700), made or
    /// tightened; a symlink there is refused and the next base used.
    #[test]
    fn private_fifo_dir_per_state_dir() {
        let td = tempfile::tempdir().unwrap();
        let base = td.path().join("base");
        std::fs::create_dir(&base).unwrap();
        let (a, b) = (td.path().join("a b"), td.path().join("c d"));
        let da = fifo_dir(&a, std::slice::from_ref(&base)).unwrap();
        let db = fifo_dir(&b, std::slice::from_ref(&base)).unwrap();
        assert_ne!(da, db);
        assert_eq!(da, fifo_dir(&a, std::slice::from_ref(&base)).unwrap());
        // SAFETY: geteuid cannot fail.
        let own = base.join(format!("mmrc-{}", unsafe { libc::geteuid() }));
        assert_eq!(da.parent(), Some(own.as_path()));
        let mode = |p: &Path| std::fs::symlink_metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&own), 0o700);
        std::fs::set_permissions(&own, std::fs::Permissions::from_mode(0o755)).unwrap();
        fifo_dir(&a, std::slice::from_ref(&base)).unwrap();
        assert_eq!(mode(&own), 0o700, "tightened");
        // A path rustc can take is used as it is.
        assert_eq!(fifo_dir(td.path(), &[]).unwrap(), td.path());
        // A symlink planted where the private dir goes: the next base.
        let trap = td.path().join("trap");
        std::fs::create_dir(&trap).unwrap();
        let elsewhere = td.path().join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        let link = trap.join(own.file_name().unwrap());
        crate::sys::fs::symlink(&elsewhere, &link).unwrap();
        let d = fifo_dir(&a, &[trap.clone(), base.clone()]).unwrap();
        assert!(d.starts_with(&base), "{}", d.display());
        assert!(fifo_dir(&a, &[trap]).is_err());
        // The jobserver made there works.
        let js = Jobserver::start_with(&a, 2, Duration::from_secs(3600), Duration::ZERO, &[base])
            .unwrap();
        assert!(js.path().starts_with(&da));
        assert_eq!(js.available(), 2);
    }

    #[test]
    fn start_disabled_by_zero_tokens_or_unusable_dir() {
        let td = tempfile::tempdir().unwrap();
        let hour = Duration::from_secs(3600);
        let now = Duration::ZERO;
        assert!(Jobserver::start(td.path(), 0, hour, now).is_err());
        // Auth values are split on whitespace: such a path cannot be passed to rustc, and
        // with no usable private dir either, there is no jobserver.
        let spaced = td.path().join("a b");
        std::fs::create_dir(&spaced).unwrap();
        let none = [PathBuf::from("relative"), spaced.clone()];
        let why = Jobserver::start_with(&spaced, 2, hour, now, &none).unwrap_err();
        assert!(why.contains("whitespace"), "{why}");
        // A directory where no FIFO can be made: the daemon runs without a jobserver.
        let blocked = td.path().join("blocked");
        std::fs::create_dir_all(&blocked).unwrap();
        std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o500)).unwrap();
        assert!(Jobserver::start(&blocked, 2, hour, now).is_err());
        std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o700)).unwrap();
        // The dir is created if missing; with no grace, stale FIFOs of an earlier daemon go
        // at once.
        let dir = td.path().join("new");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("jobserver.fifo"), b"").unwrap();
        std::fs::write(dir.join("jobserver-7.fifo"), b"").unwrap();
        let js = Jobserver::start(&dir, 2, hour, now).unwrap();
        assert_eq!(js.tokens(), 2);
        assert_eq!(js.path(), epoch_path(&dir, &js.tag, 0));
        assert!(!dir.join("jobserver.fifo").exists());
        assert!(!dir.join("jobserver-7.fifo").exists());
        let js = Jobserver::start(&td.path().join("fresh/sub"), 2, hour, now).unwrap();
        assert_eq!(js.tokens(), 2);
    }

    /// A new token count whose fresh FIFO can't be made (its dir is read-only) is applied to
    /// the current FIFO: new runs never get the old width.
    #[test]
    fn token_count_applies_when_no_new_fifo_can_be_made() {
        let td = tempfile::tempdir().unwrap();
        let dir = td.path().join("js");
        std::fs::create_dir_all(&dir).unwrap();
        let hour = Duration::from_secs(3600);
        let js = Arc::new(Jobserver::create(&dir, 8, hour, Duration::ZERO).unwrap());
        let held = js.session();
        assert!(held.take());
        let before = js.path();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o500)).unwrap();
        js.set_tokens(2);
        let (shrunk, path) = (js.available(), js.path());
        js.set_tokens(4);
        let grown = js.available();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(path, before, "no new epoch");
        assert_eq!(js.tokens(), 4);
        assert_eq!(shrunk, 1, "2 tokens, one held by a run");
        assert_eq!(grown, 3, "4 tokens, one held by a run");
        drop(held);
        assert_eq!(js.available(), 4);
    }

    /// Tokens a killed rustc took come back once no run uses the FIFO, also where no fresh one
    /// can be made.
    #[test]
    fn lost_tokens_come_back_when_no_new_fifo_can_be_made() {
        let td = tempfile::tempdir().unwrap();
        let dir = td.path().join("js");
        std::fs::create_dir_all(&dir).unwrap();
        let hour = Duration::from_secs(3600);
        let js = Arc::new(Jobserver::create(&dir, 4, hour, Duration::ZERO).unwrap());
        let held = js.session();
        assert!(held.take());
        let before = js.path();
        assert_eq!(drain(&mut open(&before)), 3, "taken, and never given back");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o500)).unwrap();
        js.rotate_now();
        let while_it_runs = js.available();
        drop(held);
        let (after, path) = (js.available(), js.path());
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(path, before, "no new epoch");
        assert_eq!(while_it_runs, 0, "its run may still hold them");
        assert_eq!(after, 4);
    }

    /// A loan that can't be finished (here more tokens than a pipe holds) leaves no FIFO behind.
    #[test]
    fn a_loan_that_fails_leaves_no_fifo() {
        let (td, js) = jobserver(2, Duration::from_secs(3600));
        js.loan(1, 4 << 20).unwrap_err();
        let left: Vec<_> = std::fs::read_dir(td.path()).unwrap().flatten().collect();
        assert_eq!(left.len(), 1, "only the jobserver's: {left:?}");
    }

    /// A restarted daemon leaves the FIFOs of earlier daemons in place for its grace (a
    /// wrapper admitted by the old daemon may still hand one to rustc), then removes them; its
    /// own FIFO never has an earlier daemon's name.
    #[test]
    fn earlier_daemons_fifos_kept_for_grace() {
        let td = tempfile::tempdir().unwrap();
        let earlier = td.path().join("jobserver-1-0.fifo");
        let older = td.path().join("jobserver-0.fifo");
        Fifo::create(&earlier, 2).unwrap();
        std::fs::write(&older, b"").unwrap();
        let grace = Duration::from_millis(300);
        let start = Instant::now();
        let js = Jobserver::create(td.path(), 2, Duration::from_secs(3600), grace).unwrap();
        assert!(earlier.exists() && older.exists(), "kept during the grace");
        assert_ne!(js.path(), earlier);
        assert_ne!(js.path(), older);
        js.reaped();
        assert!(start.elapsed() >= grace);
        assert!(!earlier.exists() && !older.exists(), "removed after it");
        assert!(js.path().exists(), "ours stays");
    }

    /// An earlier daemon that had our pid (pids are reused) left FIFOs under the names
    /// a pid-and-counter scheme would give ours. The grace reaper must not unlink our live
    /// FIFOs, at the first epoch or after rotations.
    #[test]
    fn same_pid_leftovers_never_take_our_fifos() {
        let td = tempfile::tempdir().unwrap();
        let pid = std::process::id();
        // Every name this process's next jobservers could get under `<pid>-<id>-<epoch>`
        // (tests in parallel make more of them meanwhile, hence the wide range).
        let first = INSTANCES.load(Ordering::Relaxed);
        for id in first..first + 1000 {
            for n in 0..3 {
                let p = td.path().join(format!("jobserver-{pid}-{id}-{n}.fifo"));
                std::fs::write(p, b"").unwrap();
            }
        }
        let grace = Duration::from_millis(200);
        let js = Jobserver::create(td.path(), 2, Duration::from_secs(3600), grace).unwrap();
        let js = Arc::new(js);
        let old = js.session();
        let epoch0 = js.path();
        js.rotate_now();
        let epoch1 = js.path();
        js.reaped();
        assert!(epoch1.exists(), "the current FIFO survives the reaper");
        assert!(epoch0.exists(), "a retired FIFO in use survives the reaper");
        drop(old);
        assert!(!epoch0.exists(), "a retired FIFO goes with its last run");
        let left: Vec<_> = std::fs::read_dir(td.path()).unwrap().flatten().collect();
        assert_eq!(left.len(), 1, "the leftovers are reaped: {left:?}");
    }
}
