//! Whether the drive with the storage answers. A drive can hang instead of going away: a network
//! mount whose server is gone, a disk that fails, macOS holding every open until someone answers
//! its permission dialog. Each file operation there then never returns, so one thread asks
//! again and again, and requests only read what it found: while it waits for an answer, the storage
//! counts as missing ([`crate::daemon::stores::Stores::storage_missing`]) and compiles run uncached
//! at once.

use crate::daemon::hooks::{HookPoint, Hooks};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, Weak};
use std::time::{Duration, Instant};

/// How often the drive is asked.
const EVERY: Duration = Duration::from_secs(5);
/// A question that was interrupted is asked again after this long.
const AGAIN: Duration = Duration::from_millis(500);
/// A drive that has not answered for this long hangs (one that spins up, or is busy, answers
/// sooner). The daemon's first requests wait as long for the first answer.
pub const HUNG_AFTER: Duration = Duration::from_secs(10);

#[derive(Debug, Default)]
struct Asked {
    /// When the question now open was asked.
    since: Option<Instant>,
    /// The first question has been answered.
    answered: bool,
}

/// The drive that holds `dir`, asked by a thread of its own ([`DriveWatch::start`]).
#[derive(Debug)]
pub struct DriveWatch {
    dir: PathBuf,
    /// See [`HUNG_AFTER`].
    after: Duration,
    hooks: Hooks,
    asked: Mutex<Asked>,
    first: Condvar,
}

impl DriveWatch {
    pub fn new(dir: PathBuf, after: Duration, hooks: Hooks) -> Arc<DriveWatch> {
        Arc::new(DriveWatch {
            dir,
            after,
            hooks,
            asked: Mutex::default(),
            first: Condvar::new(),
        })
    }

    /// Whether `p` is on this drive, by its spelling alone (touches no drive).
    pub fn covers(&self, p: &Path) -> bool {
        p.starts_with(&self.dir)
    }

    fn lock(&self) -> MutexGuard<'_, Asked> {
        self.asked.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Ask from now on, until the daemon is gone. Without the thread, the drive counts as
    /// answering.
    pub fn start(self: &Arc<Self>) {
        let weak = Arc::downgrade(self);
        self.lock().since = Some(Instant::now());
        let spawned = std::thread::Builder::new()
            .name("mmrc-drive".into())
            .stack_size(256 * 1024)
            .spawn(move || ask_forever(&weak));
        if let Err(e) = spawned {
            *self.lock() = Asked {
                answered: true,
                ..Asked::default()
            };
            tracing::warn!("a storage drive that hangs will go unnoticed: {e}");
        }
    }

    /// How long the drive has not answered, if it hangs. Touches no drive.
    pub fn hung(&self) -> Option<Duration> {
        let mut g = self.lock();
        let waited = g.since?.elapsed();
        if !g.answered {
            let left = self.after.saturating_sub(waited);
            g = (self.first)
                .wait_timeout_while(g, left, |a| !a.answered)
                .unwrap_or_else(|p| p.into_inner())
                .0;
        }
        let waited = g.since?.elapsed();
        (waited >= self.after).then_some(waited)
    }
}

/// The drives the janitor visits, so that one that hangs holds up its work on no other: the
/// storage's, watched all along, and every other mounted one from its first question to the end
/// of the round ([`Drives::rest`]), so that a drive nobody uses can go to sleep.
#[derive(Debug)]
pub struct Drives {
    after: Duration,
    hooks: Hooks,
    storage: OnceLock<Arc<DriveWatch>>,
    /// The others' watches, by mount point.
    others: Mutex<HashMap<PathBuf, Arc<DriveWatch>>>,
}

impl Drives {
    pub fn new(after: Duration, hooks: Hooks) -> Arc<Drives> {
        Arc::new(Drives {
            after,
            hooks,
            storage: OnceLock::new(),
            others: Mutex::default(),
        })
    }

    /// Ask `w` about the storage's drive (the first call wins).
    pub fn set_storage(&self, w: Arc<DriveWatch>) {
        let _ = self.storage.set(w);
    }

    fn others(&self) -> MutexGuard<'_, HashMap<PathBuf, Arc<DriveWatch>>> {
        self.others.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Whether the drive `p` is on hangs, told by its spelling: a link on the way to another
    /// drive is not seen. The first question about a drive waits for its answer, as long as
    /// one may take.
    pub fn hung(&self, p: &Path) -> bool {
        let watch = {
            let mut others = self.others();
            let known = (others.iter())
                .filter(|(m, _)| p.starts_with(m))
                .max_by_key(|(m, _)| m.as_os_str().len())
                .map(|(m, w)| (m.clone(), w.clone()));
            let mount = mount_of(p);
            // The storage's, unless another drive is mounted inside its folder there.
            if let Some(w) = self.storage.get().filter(|w| w.covers(p)) {
                let inside = |m: &Path| m != w.dir && m.starts_with(&w.dir);
                let other = mount.as_deref().is_some_and(inside)
                    || known.as_ref().is_some_and(|(m, _)| inside(m));
                if !other {
                    drop(others);
                    return w.hung().is_some();
                }
            }
            match (mount, known) {
                // Not that of a drive another one is mounted on.
                (m, Some((at, w))) if m.as_ref().is_none_or(|m| at.starts_with(m)) => w,
                (Some(m), _) => {
                    let w = DriveWatch::new(m.clone(), self.after, self.hooks.clone());
                    w.start();
                    others.insert(m, w.clone());
                    w
                }
                (None, _) => return false,
            }
        };
        watch.hung().is_some()
    }

    /// Stop asking every drive but the storage's and those that hang.
    pub fn rest(&self) {
        let watches: Vec<_> = (self.others().iter())
            .map(|(m, w)| (m.clone(), w.clone()))
            .collect();
        for (m, w) in watches {
            if w.hung().is_none() {
                self.others().remove(&m);
            }
        }
    }

    /// Take `w`'s dir for a mount point it watches.
    #[cfg(all(test, feature = "test-hooks"))]
    pub fn watch(&self, w: Arc<DriveWatch>) {
        self.others().insert(w.dir.clone(), w);
    }
}

/// The mount point `p` is under by its spelling, `/` aside (the system's own drive), from the
/// kernel's table: touches no drive.
#[cfg(unix)]
fn mount_of(p: &Path) -> Option<PathBuf> {
    (crate::sys::fs::mount_points().into_iter())
        .filter(|m| m != Path::new("/") && p.starts_with(m))
        .max_by_key(|m| m.as_os_str().len())
}

/// The drive letter or share `p` is under.
#[cfg(windows)]
fn mount_of(p: &Path) -> Option<PathBuf> {
    use std::path::Component;
    let mut parts = p.components();
    match (parts.next(), parts.next()) {
        (Some(drive @ Component::Prefix(_)), Some(root @ Component::RootDir)) => {
            Some([drive, root].iter().collect())
        }
        _ => None,
    }
}

/// Whether `r` is an answer of the drive. An error is one too, but not "interrupted": macOS ends
/// an open it held for a permission dialog so after a while, and the next one hangs again.
fn answers<T>(r: &std::io::Result<T>) -> bool {
    !matches!(r, Err(e) if e.kind() == std::io::ErrorKind::Interrupted)
}

/// Ask `weak`'s drive every [`EVERY`] until nothing else holds it. A question that hangs holds
/// no more than its dir and the hooks.
fn ask_forever(weak: &Weak<DriveWatch>) {
    loop {
        let Some(w) = weak.upgrade() else { return };
        w.lock().since.get_or_insert_with(Instant::now);
        let (dir, hooks) = (w.dir.clone(), w.hooks.clone());
        drop(w);
        hooks.fire(HookPoint::DriveAsked);
        let first = std::fs::read_dir(&dir).and_then(|mut d| d.next().transpose());
        if !answers(&first) {
            // Still the same question.
            std::thread::sleep(AGAIN);
            continue;
        }
        let Some(w) = weak.upgrade() else { return };
        {
            let mut g = w.lock();
            let waited = g.since.take().map(|s| s.elapsed()).unwrap_or_default();
            if waited >= w.after {
                tracing::warn!(
                    "the drive of {} answers again after {} s",
                    dir.display(),
                    waited.as_secs()
                );
            }
            g.answered = true;
            w.first.notify_all();
        }
        let every = EVERY.min(w.after);
        drop(w);
        std::thread::sleep(every);
    }
}

/// What to do about a drive that hangs, for the user.
pub fn hint() -> &'static str {
    if cfg!(target_os = "macos") {
        "answer any open macOS dialog about files on a drive, another app's too: mmrc may be \
         waiting behind it. Otherwise reconnect the drive"
    } else {
        "check the drive or its mount"
    }
}

#[cfg(all(test, feature = "test-hooks"))]
mod tests {
    use super::*;
    use std::sync::mpsc;

    /// Every outcome but "interrupted" is an answer.
    #[test]
    fn an_interrupted_question_is_no_answer() {
        let e = |k: std::io::ErrorKind| Err::<(), _>(std::io::Error::from(k));
        assert!(!answers(&e(std::io::ErrorKind::Interrupted)));
        assert!(answers(&e(std::io::ErrorKind::PermissionDenied)));
        assert!(answers(&e(std::io::ErrorKind::NotFound)));
        assert!(answers(&Ok(())));
    }

    /// A drive that spins up as the daemon starts holds the first requests up; it does not
    /// count as hung, however long it takes within the limit.
    #[test]
    fn a_first_answer_within_the_limit_is_waited_for() {
        let td = tempfile::tempdir().unwrap();
        let hooks = Hooks::default();
        hooks.on(
            HookPoint::DriveAsked,
            Arc::new(|| std::thread::sleep(Duration::from_secs(4))),
        );
        let w = DriveWatch::new(td.path().to_path_buf(), Duration::from_secs(60), hooks);
        w.start();
        assert_eq!(w.hung(), None);
        assert!(w.lock().answered);
    }

    /// Each drive is told apart by the mount point a path is under; one that answers is watched
    /// for a round only, one that hangs until it answers.
    #[test]
    fn drives_are_watched_apart() {
        let td = tempfile::tempdir().unwrap();
        let (sick, well) = (td.path().join("sick"), td.path().join("well"));
        for d in [&sick, &well] {
            std::fs::create_dir(d).unwrap();
        }
        let hooks = Hooks::default();
        let (go, gate) = mpsc::channel::<()>();
        let gate = Mutex::new(gate);
        hooks.on(
            HookPoint::DriveAsked,
            Arc::new(move || {
                let _ = gate.lock().unwrap().recv();
            }),
        );
        let drives = Drives::new(Duration::from_secs(60), Hooks::default());
        for (dir, after, hooks) in [
            (&sick, Duration::from_millis(100), hooks),
            (&well, Duration::from_secs(60), Hooks::default()),
        ] {
            let w = DriveWatch::new(dir.clone(), after, hooks);
            w.start();
            drives.watch(w);
        }
        assert!(drives.hung(&sick.join("a/b")));
        assert!(!drives.hung(&well.join("a")));
        assert!(!drives.hung(Path::new("/")));
        drives.rest();
        assert_eq!(drives.others().keys().collect::<Vec<_>>(), [&sick]);
        drop(go);
        let t = Instant::now();
        while drives.hung(&sick) {
            assert!(t.elapsed() < Duration::from_secs(20), "hung for ever");
            std::thread::sleep(Duration::from_millis(5));
        }
        drives.rest();
        assert!(!drives.others().contains_key(&sick));
    }

    /// A drive mounted inside the storage folder is not the storage's: it may hang while that one
    /// answers, and the other way round.
    #[test]
    fn a_drive_mounted_in_the_storage_folder_is_its_own() {
        let td = tempfile::tempdir().unwrap();
        let inner = td.path().join("inner");
        std::fs::create_dir(&inner).unwrap();
        let (go, gate) = mpsc::channel::<()>();
        let gate = Arc::new(Mutex::new(gate));
        for sick_inner in [true, false] {
            let gate = gate.clone();
            let hangs = Hooks::default();
            hangs.on(
                HookPoint::DriveAsked,
                Arc::new(move || {
                    let _ = gate.lock().unwrap().recv();
                }),
            );
            let watch = |dir: &Path, sick: bool| {
                let (after, hooks) = match sick {
                    true => (Duration::from_millis(100), hangs.clone()),
                    false => (Duration::from_secs(60), Hooks::default()),
                };
                let w = DriveWatch::new(dir.to_path_buf(), after, hooks);
                w.start();
                w
            };
            let drives = Drives::new(Duration::from_secs(60), Hooks::default());
            drives.set_storage(watch(td.path(), !sick_inner));
            drives.watch(watch(&inner, sick_inner));
            assert_eq!(drives.hung(&inner.join("a/b")), sick_inner);
            assert_eq!(drives.hung(&td.path().join("a")), !sick_inner);
        }
        drop(go);
    }

    /// A drive that stops answering is noticed and, once it answers, forgiven; one that never
    /// answered holds the first request up no longer than the limit.
    #[test]
    fn a_drive_that_hangs_is_noticed_until_it_answers() {
        let td = tempfile::tempdir().unwrap();
        let hooks = Hooks::default();
        let (go, gate) = mpsc::channel::<()>();
        let gate = Mutex::new(gate);
        hooks.on(
            HookPoint::DriveAsked,
            Arc::new(move || {
                let _ = gate.lock().unwrap().recv();
            }),
        );
        let after = Duration::from_millis(200);
        let w = DriveWatch::new(td.path().to_path_buf(), after, hooks);
        assert_eq!(w.hung(), None, "not asked yet");
        w.start();
        let t = Instant::now();
        assert!(w.hung().is_some());
        assert!(t.elapsed() < Duration::from_secs(5));
        let until = |hung: bool| {
            let t = Instant::now();
            while w.hung().is_some() != hung {
                assert!(
                    t.elapsed() < Duration::from_secs(20),
                    "hung stays {}",
                    !hung
                );
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        go.send(()).unwrap();
        until(false);
        // The next question hangs again.
        until(true);
        // Every later one is answered.
        drop(go);
        until(false);
    }
}
