//! The fallback cap: however many wrappers can't use the daemon, at most
//! `cap` compiles run outside its admission at once, machine-wide, with no daemon involved.
//!
//! A compile outside admission first `flock`s one of `cap` files `<dir>/fallback/slot-<n>`. The
//! descriptor is left inheritable, so the exec'd rustc (and its linker) hold the lock, and the
//! kernel frees the slot when the last of them exits, `kill -9` included.

use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// `<dir>/fallback/{cap, slot-<n>}`.
pub const FALLBACK_DIR: &str = "fallback";
/// After this long waiting for a slot, `notice` is told.
pub const CAP_NOTICE_AFTER: Duration = Duration::from_secs(5);

/// One held fallback slot: an `flock`ed file whose descriptor survives `exec`.
#[derive(Debug)]
pub struct FallbackSlot {
    /// The locked slot file, open while the slot is held.
    _file: File,
    /// The slot's number.
    n: usize,
    /// The descriptor (Unix) or handle (Windows) number children inherit it at.
    raw: u64,
}

impl FallbackSlot {
    /// [`SLOT_ENV`]'s value for work run holding this slot.
    pub fn env_value(&self) -> String {
        format!("{}:{}", self.n, self.raw)
    }

    /// The slot file's descriptor number.
    #[cfg(test)]
    fn fd(&self) -> u64 {
        self.raw
    }
}

/// The cap: `<dir>/fallback/cap` (the daemon's `cores`), else the CPU count.
pub fn cap(dir: &Path) -> usize {
    std::fs::read_to_string(dir.join(FALLBACK_DIR).join("cap"))
        .ok()
        .and_then(|t| t.trim().parse::<usize>().ok())
        .filter(|&n| n > 0)
        .unwrap_or_else(|| std::thread::available_parallelism().map_or(1, |n| n.get()))
}

/// Write the cap file (the daemon, at start and on every reload). Written aside and renamed,
/// so a wrapper never reads half of it.
pub fn write_cap(dir: &Path, cores: usize) -> io::Result<()> {
    let fb = dir.join(FALLBACK_DIR);
    std::fs::create_dir_all(&fb)?;
    let tmp = fb.join(format!(".cap.{}", std::process::id()));
    std::fs::write(&tmp, format!("{}\n", cores.max(1)))?;
    std::fs::rename(&tmp, fb.join("cap")).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

fn slot_path(dir: &Path, n: usize) -> PathBuf {
    dir.join(FALLBACK_DIR).join(format!("slot-{n}"))
}

fn open_slot(dir: &Path, n: usize) -> io::Result<File> {
    let open = || {
        File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(slot_path(dir, n))
    };
    open().or_else(|_| {
        crate::config::create_state_dir(dir)?;
        std::fs::create_dir_all(dir.join(FALLBACK_DIR))?;
        open()
    })
}

/// `flock(LOCK_EX | extra)`, retried on EINTR. False if `LOCK_NB` and it is held.
fn lock(f: &File, extra: libc::c_int) -> io::Result<bool> {
    loop {
        let Err(e) = crate::sys::flock(f, crate::sys::LOCK_EX | extra) else {
            return Ok(true);
        };
        match e.kind() {
            io::ErrorKind::Interrupted => continue,
            io::ErrorKind::WouldBlock => return Ok(false),
            _ => return Err(e),
        }
    }
}

/// Make slot `n` inheritable, so it passes to the rustc we exec (and its children).
fn inheritable(f: File, n: usize) -> io::Result<FallbackSlot> {
    let raw = crate::sys::inheritable(&f)?;
    Ok(FallbackSlot { _file: f, n, raw })
}

/// Longest wait for a slot. After it the work runs uncapped, as plain cargo would run it: the
/// cap must never hang a build (a slot can stay held for long, e.g. by a test binary, or a
/// daemon a build script started that inherited it).
pub const CAP_MAX_WAIT: Duration = Duration::from_secs(600);

/// `MMRC_FALLBACK_SLOT=<n>:<fd>`: the work runs holding fallback slot `n` at descriptor
/// `fd` (set by [`super::admit::run`] for capped work). A compile or admission under it that
/// falls back to the cap shares that slot instead of taking another: its capped
/// ancestor (a test binary running a nested cargo, a build script driving one) waits for it,
/// so a second slot could deadlock the cap, as [`super::admit::GRANT_ENV`] prevents for
/// admitted work.
pub const SLOT_ENV: &str = "MMRC_FALLBACK_SLOT";

/// While memory is short, one in this many slots is taken (at least one): work the daemon would
/// hold back must not take the memory its compiles wait for.
const SHORT_SHARE: usize = 8;
/// The longest wait for one of those: then any slot will do, as with memory to spare.
const SHORT_MAX_WAIT: Duration = Duration::from_secs(1800);

/// What a wait for a slot is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaitsFor {
    /// Every slot is held.
    Slot,
    /// Memory is short, and the few slots there are then are held.
    Memory,
}

/// Whether this machine is so short of memory that the daemon would admit next to nothing.
fn memory_is_short() -> bool {
    use crate::daemon::memory;
    // The unit tests' slots don't depend on what else runs.
    !cfg!(test)
        && memory::sample().is_ok_and(|m| {
            m.pressure >= memory::Pressure::Warn || m.available < memory::reserve(m.physical)
        })
}

/// Take a slot: the slot this process inherited from capped work ([`SLOT_ENV`]),
/// else the first of the `cap` slots to free ([`crate::pool::lock_first_free`]: a scan from a
/// random one, then a wait on whichever frees first). While memory is short only a few of them
/// ([`SHORT_SHARE`]), for up to [`SHORT_MAX_WAIT`]. `notice(waited, for)` is called once if a
/// wait reaches [`CAP_NOTICE_AFTER`]. `Ok(None)` after [`CAP_MAX_WAIT`]: run uncapped. `Err`
/// only if no slot file can be used at all (no usable state dir).
pub fn take(dir: &Path, notice: &dyn Fn(Duration, WaitsFor)) -> io::Result<Option<FallbackSlot>> {
    take_with(
        dir,
        notice,
        std::env::var_os(SLOT_ENV).as_deref(),
        CAP_MAX_WAIT,
        &memory_is_short,
    )
}

/// [`take`] with [`SLOT_ENV`]'s value `inherited`, the wait bounded by `give_up` and `short`
/// telling whether memory is.
fn take_with(
    dir: &Path,
    notice: &dyn Fn(Duration, WaitsFor),
    inherited: Option<&std::ffi::OsStr>,
    give_up: Duration,
    short: &dyn Fn() -> bool,
) -> io::Result<Option<FallbackSlot>> {
    // Nothing is written in a dir another user can plant a link in.
    crate::config::create_state_dir(dir)?;
    if let Some(slot) = inherited.and_then(|v| inherited_slot(dir, v)) {
        return Ok(Some(slot));
    }
    let n = cap(dir);
    if let Some((i, f)) = take_while_short(dir, n, notice, short) {
        return inheritable(f, i).map(Some);
    }
    let full = dir.join(FALLBACK_DIR).join(FULL);
    let give_up = if is_full(&full) {
        Duration::ZERO
    } else {
        give_up
    };
    let got = crate::pool::lock_first_free(
        n,
        random(n as u64) as usize,
        &|i| open_slot(dir, i),
        CAP_NOTICE_AFTER,
        &mut |waited| notice(waited, WaitsFor::Slot),
        Some(give_up),
    )?;
    match got {
        crate::pool::Wait::Got(i, f) => {
            let _ = std::fs::remove_file(&full);
            inheritable(f, i).map(Some)
        }
        crate::pool::Wait::GaveUp => {
            if !give_up.is_zero() {
                let _ = std::fs::write(&full, "");
            }
            Ok(None)
        }
    }
}

/// One of the few of the `n` slots taken while memory is short; `None` once it isn't, or none of
/// them was free for [`SHORT_MAX_WAIT`].
fn take_while_short(
    dir: &Path,
    n: usize,
    notice: &dyn Fn(Duration, WaitsFor),
    short: &dyn Fn() -> bool,
) -> Option<(usize, File)> {
    let few = (n / SHORT_SHARE).max(1);
    let started = std::time::Instant::now();
    let mut told = false;
    while short() {
        for i in 0..few {
            let f = open_slot(dir, i).ok()?;
            if lock(&f, crate::sys::LOCK_NB).ok()? {
                return Some((i, f));
            }
        }
        let waited = started.elapsed();
        if waited >= SHORT_MAX_WAIT {
            break;
        }
        if waited >= CAP_NOTICE_AFTER && !std::mem::replace(&mut told, true) {
            notice(waited, WaitsFor::Memory);
        }
        // Not all at once: each look reads the machine's memory.
        std::thread::sleep(Duration::from_millis(500 + random(1000)));
    }
    None
}

/// `<dir>/fallback/full`: written when a wait for a slot ended in vain, removed when one is
/// taken.
const FULL: &str = "full";
/// How long a wait in vain counts for the compiles after it: they look for a free slot, but
/// don't wait. The slots are held by something that stays (a server that capped work started).
const FULL_FOR: Duration = Duration::from_secs(3600);

/// Whether [`FULL`] was written at `path` within [`FULL_FOR`].
fn is_full(path: &Path) -> bool {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok())
        .is_some_and(|age| age < FULL_FOR)
}

/// The slot named by [`SLOT_ENV`] value `v` (`<n>:<fd>`), if `fd` is open on `dir`'s slot `n`
/// and its lock is held ([`still_held`]): a copy of the descriptor. `None` for anything else (a
/// stale or foreign value, a slot of another state dir).
fn inherited_slot(dir: &Path, v: &std::ffi::OsStr) -> Option<FallbackSlot> {
    let (n, fd) = v.to_str()?.split_once(':')?;
    let (n, raw): (usize, u64) = (n.parse().ok()?, fd.parse().ok()?);
    // A copy, so nothing here closes the original. It passes on, as the original does.
    let file = crate::sys::dup_raw(raw)?;
    let held = crate::sys::fs::file_id_of(&file).ok()?;
    let slot = crate::sys::fs::file_id(&slot_path(dir, n)).ok()?;
    if held != slot || !still_held(dir, n, &file)? {
        return None;
    }
    let raw = crate::sys::inheritable(&file).ok()?;
    Some(FallbackSlot {
        _file: file,
        n,
        raw,
    })
}

/// Whether slot `n` of `dir`, open as the inherited `file`, is still locked by its holder. On
/// Unix an exclusive `flock` through `file` succeeds: the descriptor shares its holder's open
/// file. On Windows a lock belongs to the process that took it, the capped work's wrapper,
/// which runs that work as its child: a new handle's exclusive lock on the slot is refused.
fn still_held(dir: &Path, n: usize, file: &File) -> Option<bool> {
    #[cfg(unix)]
    {
        let _ = (dir, n);
        lock(file, crate::sys::LOCK_NB).ok()
    }
    #[cfg(windows)]
    {
        let _ = file;
        let fresh = open_slot(dir, n).ok()?;
        Some(!lock(&fresh, crate::sys::LOCK_NB).ok()?)
    }
}

/// A number below `n` (`n` > 0), not cryptographic: spreads wrappers over slots and backoffs.
pub(crate) fn random(n: u64) -> u64 {
    use std::cell::Cell;
    thread_local! {
        static STATE: Cell<u64> = const { Cell::new(0) };
    }
    STATE.with(|s| {
        let mut x = s.get();
        if x == 0 {
            let t = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos() as u64);
            x = t ^ (u64::from(std::process::id()) << 32) ^ 0x9E37_79B9_7F4A_7C15;
        }
        // xorshift64*.
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        s.set(x);
        x.wrapping_mul(0x2545_F491_4F6C_DD1D) % n.max(1)
    })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use std::time::Instant;

    #[test]
    fn cap_file_overrides_cpu_count() {
        let d = tempfile::tempdir().unwrap();
        let cpus = std::thread::available_parallelism().unwrap().get();
        assert_eq!(cap(d.path()), cpus);
        write_cap(d.path(), 3).unwrap();
        assert_eq!(cap(d.path()), 3);
        std::fs::write(d.path().join("fallback/cap"), "junk").unwrap();
        assert_eq!(cap(d.path()), cpus);
        write_cap(d.path(), 0).unwrap();
        assert_eq!(cap(d.path()), 1, "never zero");
    }

    /// A slot's descriptor survives exec: FD_CLOEXEC is clear.
    #[test]
    fn slot_inherited_across_exec() {
        let d = tempfile::tempdir().unwrap();
        write_cap(d.path(), 1).unwrap();
        let s = take(d.path(), &|_, _| {}).unwrap().unwrap();
        let flags = unsafe { libc::fcntl(s.fd() as i32, libc::F_GETFD) };
        assert_eq!(flags & libc::FD_CLOEXEC, 0);
    }

    const CHILD_ENV: &str = "MMRC_FALLBACK_TEST_DIR";

    /// The kernel frees a slot whose holder was killed: a child process takes the only slot,
    /// is SIGKILLed, and our `take` then succeeds without blocking.
    #[test]
    fn slot_released_on_kill9() {
        let d = tempfile::tempdir().unwrap();
        write_cap(d.path(), 1).unwrap();
        let ready = d.path().join("ready");
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "wrapper::fallback::tests::hold_a_slot_child",
                "--ignored",
                "--nocapture",
            ])
            .env(CHILD_ENV, d.path())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(120);
        while !ready.exists() {
            assert!(Instant::now() < deadline, "the child never took the slot");
            assert!(child.try_wait().unwrap().is_none(), "the child exited");
            std::thread::sleep(Duration::from_millis(10));
        }
        // Held by the child: a non-blocking try fails.
        let f = open_slot(d.path(), 0).unwrap();
        assert!(
            !lock(&f, crate::sys::LOCK_NB).unwrap(),
            "the child holds it"
        );
        child.kill().unwrap();
        child.wait().unwrap();
        let started = Instant::now();
        let notices = Mutex::new(0);
        let _s = take(d.path(), &|_, _| *notices.lock().unwrap() += 1)
            .unwrap()
            .unwrap();
        assert!(started.elapsed() < CAP_NOTICE_AFTER, "it blocked");
        assert_eq!(*notices.lock().unwrap(), 0);
    }

    /// Not a test: run by [`slot_released_on_kill9`] as a child process. Takes the slot, says
    /// so, and holds it until killed.
    #[test]
    #[ignore = "run by slot_released_on_kill9"]
    fn hold_a_slot_child() {
        let Some(dir) = std::env::var_os(CHILD_ENV).map(PathBuf::from) else {
            return;
        };
        let _s = take(&dir, &|_, _| {}).unwrap().unwrap();
        std::fs::write(dir.join("ready"), b"").unwrap();
        std::thread::sleep(Duration::from_secs(600));
    }

    /// With every slot held, `take` blocks until one is released, telling `notice` once after
    /// 5 s.
    #[test]
    fn take_blocks_when_all_held() {
        let d = tempfile::tempdir().unwrap();
        write_cap(d.path(), 2).unwrap();
        let a = take(d.path(), &|_, _| {}).unwrap().unwrap();
        let b = take(d.path(), &|_, _| {}).unwrap().unwrap();
        let seen: Arc<Mutex<Vec<Duration>>> = Arc::default();
        let dir = d.path().to_path_buf();
        let s2 = seen.clone();
        let started = Instant::now();
        let t = std::thread::spawn(move || {
            take(&dir, &|w, _| s2.lock().unwrap().push(w))
                .unwrap()
                .unwrap();
            started.elapsed()
        });
        // Released only once the notice came (no sleep tuned to the machine).
        let deadline = Instant::now() + Duration::from_secs(120);
        while seen.lock().unwrap().is_empty() {
            assert!(Instant::now() < deadline, "no notice");
            assert!(!t.is_finished(), "took a slot while both were held");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!t.is_finished(), "took a slot while both were held");
        drop((a, b));
        let took = t.join().unwrap();
        assert!(took >= CAP_NOTICE_AFTER, "{took:?}");
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1, "{seen:?}");
        assert!(seen[0] >= CAP_NOTICE_AFTER, "{seen:?}");
    }

    /// With every slot held, a waiter takes whichever slot frees, not only the one it
    /// blocks on.
    #[test]
    fn waiter_takes_whichever_slot_frees() {
        let d = tempfile::tempdir().unwrap();
        write_cap(d.path(), 4).unwrap();
        let mut held: Vec<FallbackSlot> = (0..4)
            .map(|_| take(d.path(), &|_, _| {}).unwrap().unwrap())
            .collect();
        for free in 0..4 {
            let dir = d.path().to_path_buf();
            let t = std::thread::spawn(move || {
                take_with(&dir, &|_, _| {}, None, Duration::from_secs(120), &|| false)
                    .unwrap()
                    .unwrap()
            });
            std::thread::sleep(Duration::from_millis(50));
            let at = held.iter().position(|s| s.n == free).unwrap();
            drop(held.remove(at));
            let started = Instant::now();
            let got = t.join().unwrap();
            assert_eq!(got.n, free);
            assert!(started.elapsed() < Duration::from_secs(30), "{free}");
            held.push(got);
        }
    }

    /// While memory is short only a few slots are taken, however many are free, and a wait for
    /// one never ends uncapped; with memory again, any slot will do.
    #[test]
    fn few_slots_while_memory_is_short() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let d = tempfile::tempdir().unwrap();
        write_cap(d.path(), 16).unwrap();
        let short = AtomicBool::new(true);
        let take_now = || {
            let bound = Duration::from_millis(50);
            take_with(d.path(), &|_, _| {}, None, bound, &|| {
                short.load(Ordering::SeqCst)
            })
            .unwrap()
        };
        let held = [take_now().unwrap(), take_now().unwrap()];
        assert_eq!([held[0].n, held[1].n], [0, 1]);
        std::thread::scope(|s| {
            let third = s.spawn(|| (take_now(), Instant::now()));
            std::thread::sleep(Duration::from_millis(400));
            let freed = Instant::now();
            short.store(false, Ordering::SeqCst);
            let (got, at) = third.join().unwrap();
            assert!(at >= freed, "it waited while memory was short");
            assert!(got.is_some_and(|s| s.n > 1), "a free slot");
        });
    }

    /// A wait for a slot is bounded: after it the work runs uncapped (`None`).
    #[test]
    fn take_gives_up_after_its_bound() {
        let d = tempfile::tempdir().unwrap();
        write_cap(d.path(), 1).unwrap();
        let _held = take(d.path(), &|_, _| {}).unwrap().unwrap();
        let started = Instant::now();
        let got = take_with(
            d.path(),
            &|_, _| {},
            None,
            Duration::from_millis(300),
            &|| false,
        )
        .unwrap();
        assert!(got.is_none());
        assert!(started.elapsed() >= Duration::from_millis(300));
    }

    /// Slots that something holds for good cost one wait, not one per compile; the first slot
    /// to free puts the cap back.
    #[test]
    fn slots_held_for_good_cost_one_wait() {
        let d = tempfile::tempdir().unwrap();
        write_cap(d.path(), 1).unwrap();
        let held = take(d.path(), &|_, _| {}).unwrap().unwrap();
        let take_for = |ms| {
            take_with(
                d.path(),
                &|_, _| {},
                None,
                Duration::from_millis(ms),
                &|| false,
            )
            .unwrap()
        };
        assert!(take_for(50).is_none());
        let started = Instant::now();
        assert!(take_for(60_000).is_none());
        assert!(started.elapsed() < Duration::from_secs(30), "waited again");
        drop(held);
        // A program another test starts just now may hold the slot's file until its exec.
        let started = Instant::now();
        let held = loop {
            if let Some(slot) = take_for(60_000) {
                break slot;
            }
            assert!(started.elapsed() < Duration::from_secs(30), "a free slot");
            std::thread::sleep(Duration::from_millis(10));
        };
        // Capped again: the next one waits.
        let started = Instant::now();
        assert!(take_for(300).is_none());
        assert!(started.elapsed() >= Duration::from_millis(300));
        drop(held);
    }

    /// Work under a capped ancestor (`MMRC_FALLBACK_SLOT`) shares its slot: with the
    /// only slot held by that ancestor it does not wait. A value naming no held slot of this
    /// state dir is ignored.
    #[test]
    fn nested_work_shares_the_inherited_slot() {
        let d = tempfile::tempdir().unwrap();
        write_cap(d.path(), 1).unwrap();
        let ancestor = take(d.path(), &|_, _| {}).unwrap().unwrap();
        let v = ancestor.env_value();
        let started = Instant::now();
        let nested = take_with(
            d.path(),
            &|_, _| {},
            Some(std::ffi::OsStr::new(&v)),
            Duration::from_secs(60),
            &|| true,
        )
        .unwrap()
        .expect("shares the slot");
        assert!(started.elapsed() < CAP_NOTICE_AFTER);
        assert_eq!(nested.n, 0);
        // Its descriptor passes on too.
        let flags = unsafe { libc::fcntl(nested.fd() as i32, libc::F_GETFD) };
        assert_eq!(flags & libc::FD_CLOEXEC, 0);
        // Still held when the nested copy goes.
        drop(nested);
        let f = open_slot(d.path(), 0).unwrap();
        assert!(!lock(&f, crate::sys::LOCK_NB).unwrap());
        // Not a slot of this dir, a closed descriptor, junk: a slot is waited for as usual.
        let other = tempfile::tempdir().unwrap();
        write_cap(other.path(), 1).unwrap();
        let foreign = take(other.path(), &|_, _| {}).unwrap().unwrap();
        for v in [foreign.env_value(), "0:987654".into(), "junk".into()] {
            let got = take_with(
                d.path(),
                &|_, _| {},
                Some(std::ffi::OsStr::new(&v)),
                Duration::from_millis(100),
                &|| false,
            )
            .unwrap();
            assert!(got.is_none(), "{v}");
        }
    }

    #[test]
    fn random_stays_below_bound() {
        for n in 1..50 {
            assert!(random(n) < n);
        }
        let draws: std::collections::HashSet<u64> = (0..200).map(|_| random(8)).collect();
        assert!(draws.len() > 1, "{draws:?}");
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;
    use std::time::Instant;

    const CHILD_DIR: &str = "MMRC_FALLBACK_TEST_DIR";
    const CHILD_OUT: &str = "MMRC_FALLBACK_TEST_OUT";

    /// Capped work's child shares its slot: with the only slot held here, a child given
    /// [`SLOT_ENV`] takes that slot at once; without it, it would wait.
    #[test]
    fn inherited_slot_shared_by_a_child() {
        let d = tempfile::tempdir().unwrap();
        write_cap(d.path(), 1).unwrap();
        let s = take(d.path(), &|_, _| {}).unwrap().unwrap();
        let out = d.path().join("child-took");
        let o = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "wrapper::fallback::windows_tests::take_inherited_child",
                "--ignored",
                "--nocapture",
            ])
            .env(CHILD_DIR, d.path())
            .env(CHILD_OUT, &out)
            .env(SLOT_ENV, s.env_value())
            .output()
            .unwrap();
        assert!(o.status.success(), "{o:?}");
        assert_eq!(std::fs::read_to_string(&out).unwrap(), "inherited 0");
        // A value naming a slot no one holds is stale: not taken as held.
        drop(s);
        let v = std::ffi::OsString::from("0:4");
        assert!(inherited_slot(d.path(), &v).is_none());
    }

    #[test]
    #[ignore = "run by inherited_slot_shared_by_a_child"]
    fn take_inherited_child() {
        let (Some(dir), Some(out)) = (std::env::var_os(CHILD_DIR), std::env::var_os(CHILD_OUT))
        else {
            return;
        };
        let started = Instant::now();
        let inherited = std::env::var_os(SLOT_ENV);
        let got = take_with(
            Path::new(&dir),
            &|_, _| {},
            inherited.as_deref(),
            Duration::from_secs(5),
            &|| false,
        )
        .unwrap();
        let text = match got {
            Some(s) if started.elapsed() < Duration::from_secs(3) => format!("inherited {}", s.n),
            Some(_) => "waited".to_string(),
            None => "gave up".to_string(),
        };
        std::fs::write(out, text).unwrap();
    }
}
