//! Compile time saved: the compile time this machine did not spend, by request.
//!
//! - A cache hit saves the compile that made its result, at this machine's speed, less the
//!   time it took to fetch and restore it ([`hit`]). A result stored here keeps its compile
//!   time in this machine's terms: a compile on a peer is stored at its time here, one fetched
//!   from a peer's store is scaled by that peer's speed as it is stored.
//! - A follower saves the compile its leader ran for it, less the time it waited ([`follower`]).
//! - A compile on a peer saves the compile it would have taken here, less this machine's time
//!   on it: sending its inputs, receiving its outputs, and waiting beyond that compile
//!   ([`remote`]).
//!
//! Each request counts once, never below zero; a fallback or a failed compile saves nothing.
//! Today's figure and the total since this state dir's first saving are kept in
//! `<state dir>/saved.json` ([`Saved`]). Each save adds what this daemon counted since its
//! last save to what the file holds then, under `<state dir>/saved.lock`: a draining daemon
//! and the next one on the state dir both add to it. The per-day counters
//! ([`crate::daemon::daily`]) count the same savings by day; what they held when the file
//! was first written is counted in it once ([`Saved::seed`]), so the total, today's figure
//! and the start date include the days they kept from before the file.

use crate::daemon::daily::Counts;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

/// `<state dir>/<FILE>`.
pub const FILE: &str = "saved.json";
/// `<state dir>/<LOCK>`: held while [`FILE`] is read and rewritten.
pub const LOCK: &str = "saved.lock";
/// The prefix of [`FILE`]'s temp files.
pub const TMP_PREFIX: &str = "saved.tmp-";
/// The prefix of an unreadable [`FILE`] moved aside (`saved.json.bad-<secs since the epoch>`).
pub const BAD_PREFIX: &str = "saved.json.bad-";

fn ms(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

/// A cache hit: `compile_ms`, the compile that made it on this machine's terms, less `spent`
/// fetching and restoring it.
pub fn hit(compile_ms: u64, spent: Duration) -> u64 {
    compile_ms.saturating_sub(ms(spent))
}

/// A follower: `compile_ms`, its leader's compile on this machine's terms, less `waited`.
pub fn follower(compile_ms: u64, waited: Duration) -> u64 {
    compile_ms.saturating_sub(ms(waited))
}

/// A compile on a peer: `local`, what it would have taken here, less `sending` and
/// `receiving`, and less what its whole time `elapsed` took beyond `local`.
pub fn remote(local: Duration, sending: Duration, receiving: Duration, elapsed: Duration) -> u64 {
    let beyond = elapsed.saturating_sub(local);
    ms(local
        .saturating_sub(sending)
        .saturating_sub(receiving)
        .saturating_sub(beyond))
}

/// `there`, a compile's time on a machine whose compiles take `speed` times this one's, on
/// this machine's terms.
pub fn here(there_ms: u64, speed: f64) -> u64 {
    if speed.is_finite() && speed > 0.0 {
        (there_ms as f64 / speed).round() as u64
    } else {
        there_ms
    }
}

/// What [`FILE`] holds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct Kept {
    /// When the first saving was counted, seconds since the epoch (0: none yet).
    since: u64,
    /// Every saving since, ms.
    total_ms: u64,
    /// The local day `today_ms` is of (days since the epoch).
    day: i64,
    today_ms: u64,
    /// The per-day counters' savings are counted in ([`Kept::seeded_with`]).
    seeded: bool,
}

/// The earliest start date kept (2026-01-01 00:00 UTC): a saving at an earlier time was made
/// under a clock set back, and counts without moving the start.
const SINCE_FLOOR: u64 = 1_767_225_600;

impl Kept {
    /// `k` with `ms` more saved on day `day`, at `now`. A saving on the day before the kept
    /// one (counted before midnight, saved after it) adds to the total only; one on any
    /// other day starts that day's figure, so a day kept under a clock set ahead is left
    /// behind by the next saving.
    fn add(mut self, day: i64, now: u64, ms: u64) -> Kept {
        if ms == 0 {
            return self;
        }
        if now >= SINCE_FLOOR && (self.since == 0 || now < self.since) {
            self.since = now;
        }
        if self.day != day {
            if day.saturating_add(1) == self.day {
                self.total_ms = self.total_ms.saturating_add(ms);
                return self;
            }
            self.day = day;
            self.today_ms = 0;
        }
        self.today_ms = self.today_ms.saturating_add(ms);
        self.total_ms = self.total_ms.saturating_add(ms);
        self
    }

    /// `self` with every saving in `more` added.
    fn merge(self, more: &[(i64, u64, u64)]) -> Kept {
        more.iter()
            .fold(self, |k, &(day, now, ms)| k.add(day, now, ms))
    }

    /// The savings per-day counters `days` hold (each day's cache hits and compiles on peers),
    /// as figures on local day `today`: their total, today's, and the start of their first
    /// day with a saving.
    fn from_days(days: &[Counts], today: i64) -> Kept {
        let mut k = Kept::default();
        for c in days {
            let ms = c.hit_ms_saved.saturating_add(c.remote_ms_saved);
            if ms == 0 {
                continue;
            }
            k.total_ms = k.total_ms.saturating_add(ms);
            if c.day == today {
                k.day = today;
                k.today_ms = k.today_ms.saturating_add(ms);
            }
            let start = day_start(c.day);
            if start >= SINCE_FLOOR && (k.since == 0 || start < k.since) {
                k.since = start;
            }
        }
        k
    }

    /// `self` with `seed`, the per-day counters' savings ([`Kept::from_days`]), counted once:
    /// those counters count every saving this file does, and the days before it, so the larger
    /// of each figure is the whole; the earlier start is the start.
    fn seeded_with(mut self, seed: &Kept) -> Kept {
        if self.seeded {
            return self;
        }
        self.seeded = true;
        self.total_ms = self.total_ms.max(seed.total_ms);
        if seed.since != 0 && (self.since == 0 || seed.since < self.since) {
            self.since = seed.since;
        }
        if seed.today_ms > 0 {
            if seed.day == self.day {
                self.today_ms = self.today_ms.max(seed.today_ms);
            } else if seed.day > self.day {
                self.day = seed.day;
                self.today_ms = seed.today_ms;
            }
        }
        self
    }
}

/// The start of today, local time, seconds since the epoch.
pub fn today_start() -> u64 {
    day_start(super::daily::local_day_now())
}

/// The start of local day `day` (days since the epoch), seconds since the epoch.
fn day_start(day: i64) -> u64 {
    let midnight = day.saturating_mul(86_400);
    let mut start = midnight;
    // The offset at the day's start, which a change of offset that day may move: twice.
    for _ in 0..2 {
        let off = crate::sys::local_time(start).map_or(0, |t| t.offset);
        start = midnight - off;
    }
    u64::try_from(start).unwrap_or(0)
}

#[derive(Debug, Default)]
struct Inner {
    /// The file as last read or written.
    base: Kept,
    /// Savings since (day, when, ms), merged per day.
    unsaved: Vec<(i64, u64, u64)>,
    /// Those a save is adding to the file now.
    writing: Vec<(i64, u64, u64)>,
    /// The per-day counters' savings, until a save counts them in the file ([`Saved::seed`]).
    seed: Option<Kept>,
}

/// Today's saving and the total since the first, kept across restarts.
#[derive(Debug)]
pub struct Saved {
    path: PathBuf,
    inner: Mutex<Inner>,
    /// One save at a time.
    saving: Mutex<()>,
}

/// The local date of `secs` (since the epoch), `2026-03-04`; `None` for 0 or a time the OS
/// can't convert.
pub fn date(secs: u64) -> Option<String> {
    if secs == 0 {
        return None;
    }
    let t = crate::sys::local_time(i64::try_from(secs).ok()?)?;
    Some(format!("{:04}-{:02}-{:02}", t.year, t.month, t.day))
}

/// What [`Saved`] holds now.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Figures {
    /// Saved today (local time), ms.
    pub today_ms: u64,
    /// Saved since `since`, ms.
    pub total_ms: u64,
    /// When the first saving was counted, seconds since the epoch (0: none yet).
    pub since: u64,
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// What [`FILE`] holds, as read.
enum Read {
    Kept(Kept),
    /// Missing or empty.
    None,
    /// There, but not what [`Saved`] writes.
    Unreadable,
}

/// [`FILE`] at `path`; an error if it may hold something that can't be read now.
fn read_file(path: &Path) -> std::io::Result<Read> {
    Ok(match std::fs::read(path) {
        Ok(b) if b.is_empty() => Read::None,
        Ok(b) => serde_json::from_slice::<Kept>(&b).map_or(Read::Unreadable, Read::Kept),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Read::None,
        Err(e) => return Err(e),
    })
}

/// What [`FILE`] at `path` holds (nothing if missing or unreadable).
fn read(path: &Path) -> Kept {
    match read_file(path) {
        Ok(Read::Kept(k)) => k,
        Ok(Read::None | Read::Unreadable) | Err(_) => Kept::default(),
    }
}

impl Saved {
    /// The figures kept in `dir`, the state dir (none if missing or unreadable).
    pub fn open(dir: &Path) -> Saved {
        let path = dir.join(FILE);
        Saved {
            inner: Mutex::new(Inner {
                base: read(&path),
                ..Inner::default()
            }),
            saving: Mutex::new(()),
            path,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Count the savings the per-day counters `days` held when this daemon started (local day
    /// `today` then) in the file, once per state dir: its total, today's figure and start date
    /// become at least theirs ([`Kept::seeded_with`]) at the next save, which writes even with
    /// nothing new saved. The figures include them at once.
    pub fn seed(&self, days: &[Counts], today: i64) {
        let seed = Kept::from_days(days, today);
        let mut i = self.lock();
        i.base = i.base.seeded_with(&seed);
        i.seed = Some(seed);
    }

    /// Count `ms` saved now.
    pub fn add(&self, ms: u64) {
        self.add_on(crate::daemon::daily::local_day_now(), now_secs(), ms);
    }

    /// Count `ms` saved on local day `day`, at `now` (seconds since the epoch).
    pub fn add_on(&self, day: i64, now: u64, ms: u64) {
        if ms == 0 {
            return;
        }
        let mut i = self.lock();
        match i.unsaved.last_mut() {
            Some(last) if last.0 == day => {
                last.1 = last.1.min(now);
                last.2 = last.2.saturating_add(ms);
            }
            _ => i.unsaved.push((day, now, ms)),
        }
    }

    /// The figures now.
    pub fn figures(&self) -> Figures {
        self.figures_on(crate::daemon::daily::local_day_now())
    }

    /// The figures on local day `day`.
    pub fn figures_on(&self, day: i64) -> Figures {
        let k = {
            let i = self.lock();
            i.base.merge(&i.writing).merge(&i.unsaved)
        };
        Figures {
            today_ms: if k.day == day { k.today_ms } else { 0 },
            total_ms: k.total_ms,
            since: k.since,
        }
    }

    /// Add the savings counted since the last save to the file's (written aside, renamed into
    /// place, under [`LOCK`]). Best effort: what fails to save is tried again next time.
    pub fn save(&self) {
        let _one = self.saving.lock().unwrap_or_else(|p| p.into_inner());
        let (writing, seed) = {
            let mut i = self.lock();
            i.writing = std::mem::take(&mut i.unsaved);
            (i.writing.clone(), i.seed)
        };
        if writing.is_empty() && seed.is_none() {
            return;
        }
        match self.write(&writing, seed.as_ref()) {
            Ok(k) => {
                let mut i = self.lock();
                i.base = k;
                i.writing.clear();
                i.seed = None;
            }
            Err(e) => {
                let mut i = self.lock();
                let later = std::mem::take(&mut i.unsaved);
                i.unsaved = std::mem::take(&mut i.writing);
                i.unsaved.extend(later);
                drop(i);
                tracing::warn!("saving {}: {e}", self.path.display());
            }
        }
    }

    /// The file's figures with `seed` counted in (if they are not yet) and `unsaved` added,
    /// written to a synced temp file renamed into place (the directory synced after). An
    /// file that is not what this writes is moved aside to `<BAD_PREFIX><secs>` first, and the
    /// figures start again from nothing; one that can't be read is left alone (an error).
    fn write(&self, unsaved: &[(i64, u64, u64)], seed: Option<&Kept>) -> std::io::Result<Kept> {
        use std::io::Write;
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(self.path.with_file_name(LOCK))?;
        crate::sys::flock(&lock, crate::sys::LOCK_EX)?;
        let k = match read_file(&self.path)? {
            Read::Kept(k) => k,
            Read::None => Kept::default(),
            Read::Unreadable => {
                let aside = self
                    .path
                    .with_file_name(format!("{BAD_PREFIX}{}", now_secs()));
                std::fs::rename(&self.path, &aside)?;
                tracing::warn!(
                    "{} was unreadable: moved to {}; the time saved counts from zero again",
                    self.path.display(),
                    aside.display()
                );
                Kept::default()
            }
        };
        let k = seed.map_or(k, |s| k.seeded_with(s)).merge(unsaved);
        let tmp = self
            .path
            .with_file_name(format!("{TMP_PREFIX}{}", std::process::id()));
        let res = serde_json::to_vec(&k)
            .map_err(std::io::Error::other)
            .and_then(|b| {
                let mut f = std::fs::File::create(&tmp)?;
                f.write_all(&b)?;
                f.sync_all()
            })
            .and_then(|()| std::fs::rename(&tmp, &self.path));
        if res.is_err() {
            let _ = std::fs::remove_file(&tmp);
        } else if let Some(dir) = self.path.parent() {
            crate::net::identity::sync_dir(dir);
        }
        res.map(|()| k)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: Duration = Duration::from_secs(1);
    /// A time (seconds since the epoch) savings are made at.
    const T0: u64 = 1_800_000_000;

    /// A hit saves its compile less its fetch and restore; never below zero.
    #[test]
    fn hit_saves_the_compile_less_its_restore() {
        assert_eq!(hit(10_000, Duration::from_millis(250)), 9_750);
        assert_eq!(hit(100, S), 0);
    }

    /// A follower saves its leader's compile less its wait.
    #[test]
    fn follower_saves_the_compile_less_its_wait() {
        assert_eq!(follower(10_000, 4 * S), 6_000);
        assert_eq!(follower(10_000, 12 * S), 0);
    }

    /// A remote compile saves the local compile less the sending, the receiving and the
    /// wait beyond the local compile.
    #[test]
    fn remote_saves_the_local_compile_less_this_machines_time() {
        let ms = Duration::from_millis;
        // Done sooner than here: only the transfers count against it.
        assert_eq!(remote(10 * S, ms(300), ms(200), 6 * S), 9_500);
        // Done 2 s later than here would have: those 2 s count against it too.
        assert_eq!(remote(10 * S, ms(300), ms(200), 12 * S), 7_500);
        // Slower than here by more than the compile: nothing.
        assert_eq!(remote(5 * S, S, S, 20 * S), 0);
    }

    /// A time there is scaled by the machine's speed to this machine's terms.
    #[test]
    fn times_there_are_scaled_by_speed() {
        assert_eq!(here(10_000, 2.0), 5_000);
        assert_eq!(here(10_000, 0.5), 20_000);
        assert_eq!(here(10_000, 0.0), 10_000);
        assert_eq!(here(10_000, f64::NAN), 10_000);
    }

    /// Today's figure starts over each day; the total and its start date stay, across a
    /// restart (saved, then opened again).
    #[test]
    fn figures_kept_across_days_and_restarts() {
        let d = tempfile::tempdir().unwrap();
        let s = Saved::open(d.path());
        assert_eq!(s.figures_on(100), Figures::default());
        s.add_on(100, T0, 0);
        assert_eq!(s.figures_on(100).since, 0, "nothing saved: no start yet");
        s.add_on(100, T0, 5_000);
        s.add_on(100, T0 + 1_000, 1_000);
        assert_eq!(
            s.figures_on(100),
            Figures {
                today_ms: 6_000,
                total_ms: 6_000,
                since: T0
            }
        );
        s.save();
        drop(s);
        let s = Saved::open(d.path());
        assert_eq!(s.figures_on(100).total_ms, 6_000);
        assert_eq!(s.figures_on(101).today_ms, 0, "a new day");
        s.add_on(101, T0 + 90_000, 2_000);
        assert_eq!(
            s.figures_on(101),
            Figures {
                today_ms: 2_000,
                total_ms: 8_000,
                since: T0
            }
        );
        s.save();
        let again = Saved::open(d.path());
        assert_eq!(again.figures_on(101), s.figures_on(101));
        let names: Vec<_> = std::fs::read_dir(d.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert!(
            names.iter().all(|n| n == FILE || n == LOCK),
            "no temp file left: {names:?}"
        );
    }

    /// An unreadable file is moved aside, not overwritten, and the figures start again; an
    /// empty one (a write cut short) reads as none.
    #[test]
    fn unreadable_file_moved_aside_not_overwritten() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join(FILE), b"{\"since\":17").unwrap();
        let s = Saved::open(d.path());
        assert_eq!(s.figures_on(100), Figures::default());
        s.add_on(100, T0, 1_000);
        s.save();
        let bad: Vec<_> = std::fs::read_dir(d.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|n| n.starts_with(BAD_PREFIX))
            .collect();
        assert_eq!(bad.len(), 1, "{bad:?}");
        assert_eq!(
            std::fs::read(d.path().join(&bad[0])).unwrap(),
            b"{\"since\":17"
        );
        assert_eq!(Saved::open(d.path()).figures_on(100).total_ms, 1_000);

        std::fs::write(d.path().join(FILE), b"").unwrap();
        let s = Saved::open(d.path());
        s.add_on(100, T0, 2_000);
        s.save();
        assert_eq!(Saved::open(d.path()).figures_on(100).total_ms, 2_000);
        let bad = std::fs::read_dir(d.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|n| n.starts_with(BAD_PREFIX))
            .count();
        assert_eq!(bad, 1, "an empty file is not kept");
    }

    /// A file that is there and can't be read is left as it is; what was saved is written once
    /// it can be.
    #[cfg(unix)]
    #[test]
    fn a_file_that_cannot_be_read_is_not_replaced() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let file = d.path().join(FILE);
        let s = Saved::open(d.path());
        s.add_on(100, T0, 5_000);
        s.save();
        let mode = |m| std::fs::set_permissions(&file, PermissionsExt::from_mode(m)).unwrap();
        mode(0o000);
        if std::fs::read(&file).is_ok() {
            // Root reads it all the same.
            return;
        }
        let s = Saved::open(d.path());
        s.add_on(100, T0, 1_000);
        s.save();
        mode(0o600);
        assert_eq!(Saved::open(d.path()).figures_on(100).total_ms, 5_000);
        s.save();
        assert_eq!(Saved::open(d.path()).figures_on(100).total_ms, 6_000);
    }

    /// Savings being written count in the figures meanwhile.
    #[test]
    fn figures_do_not_dip_while_they_are_saved() {
        let d = tempfile::tempdir().unwrap();
        let s = std::sync::Arc::new(Saved::open(d.path()));
        s.add_on(100, T0, 5_000);
        // Another daemon holds the lock: the save waits.
        let lock = std::fs::File::create(d.path().join(LOCK)).unwrap();
        crate::sys::flock(&lock, crate::sys::LOCK_EX).unwrap();
        let saving = {
            let s = s.clone();
            std::thread::spawn(move || s.save())
        };
        for _ in 0..50 {
            assert_eq!(s.figures_on(100).total_ms, 5_000);
            std::thread::sleep(Duration::from_millis(10));
        }
        s.add_on(100, T0, 1_000);
        assert_eq!(s.figures_on(100).total_ms, 6_000);
        crate::sys::flock(&lock, crate::sys::LOCK_UN).unwrap();
        saving.join().unwrap();
        assert_eq!(s.figures_on(100).total_ms, 6_000);
        s.save();
        assert_eq!(Saved::open(d.path()).figures_on(100).total_ms, 6_000);
    }

    /// A draining daemon and the next one on the state dir both add to the file, in either
    /// order of saving; neither overwrites the other's.
    #[test]
    fn two_daemons_on_a_state_dir_both_add() {
        let d = tempfile::tempdir().unwrap();
        let old = Saved::open(d.path());
        old.add_on(100, T0, 4_000);
        old.save();
        let new = Saved::open(d.path());
        old.add_on(100, T0 + 500, 1_000);
        new.add_on(100, T0 + 600, 2_000);
        new.save();
        old.save();
        let k = Saved::open(d.path()).figures_on(100);
        assert_eq!((k.today_ms, k.total_ms, k.since), (7_000, 7_000, T0));
        assert_eq!(new.figures_on(100).total_ms, 6_000, "until it saves again");
        new.add_on(100, T0 + 700, 1);
        new.save();
        assert_eq!(new.figures_on(100).total_ms, 7_001);
    }

    /// A saving under a clock set ahead leaves today's figure only until the next saving under
    /// the right clock; one under a clock set back never moves the start date before
    /// [`SINCE_FLOOR`]. A saving counted the day before the kept one adds to the total only.
    #[test]
    fn a_wrong_clock_leaves_no_lasting_mark() {
        let k = Kept::default().add(100, T0, 1_000);
        // Set ahead by a month.
        let ahead = k.add(130, T0 + 30 * 86_400, 500);
        let back = ahead.add(100, T0 + 60, 2_000);
        assert_eq!(
            (back.day, back.today_ms, back.total_ms),
            (100, 2_000, 3_500)
        );
        // A daemon's saving from before midnight, saved after it.
        let next = back.add(101, T0 + 86_400, 10).add(100, T0 + 86_390, 7);
        assert_eq!((next.day, next.today_ms, next.total_ms), (101, 10, 3_517));
        // Set back to 1970.
        let k = Kept::default().add(0, 600, 1_000);
        assert_eq!(
            (k.since, k.total_ms),
            (0, 1_000),
            "no start from a clock set back"
        );
        let k = k.add(100, T0, 1_000).add(0, 900, 1_000);
        assert_eq!((k.since, k.total_ms), (T0, 3_000));
    }

    fn counts(day: i64, hit: u64, remote: u64) -> Counts {
        Counts {
            day,
            hit_ms_saved: hit,
            remote_ms_saved: remote,
            ..Counts::default()
        }
    }

    /// Savings the per-day counters held before the file are counted in it once: its total,
    /// today's figure and its start (the first day with a saving), written at the next save
    /// even with nothing new. A later daemon, its counters holding the same days, adds them
    /// no more.
    #[test]
    fn per_day_savings_before_the_file_counted_once() {
        let d = tempfile::tempdir().unwrap();
        let today = crate::daemon::daily::local_day(T0);
        let days = [
            counts(today - 3, 0, 0),
            counts(today - 2, 4_000, 1_000),
            counts(today, 2_000, 500),
        ];
        let s = Saved::open(d.path());
        s.seed(&days, today);
        let f = s.figures_on(today);
        assert_eq!((f.today_ms, f.total_ms), (2_500, 7_500), "{f:?}");
        assert_eq!(crate::daemon::daily::local_day(f.since), today - 2, "{f:?}");
        s.save();
        assert_eq!(Saved::open(d.path()).figures_on(today), f, "written");
        let later = Saved::open(d.path());
        later.seed(
            &[counts(today - 2, 4_000, 1_000), counts(today, 3_000, 500)],
            today,
        );
        later.add_on(today, T0, 100);
        later.save();
        let f = Saved::open(d.path()).figures_on(today);
        assert_eq!((f.today_ms, f.total_ms), (2_600, 7_600), "{f:?}");
    }

    /// A file that has not counted the per-day counters in yet: they hold every saving it
    /// holds and the days before, so the larger figures are kept, not their sum, and the
    /// earlier start.
    #[test]
    fn unseeded_file_takes_the_larger_figures() {
        let d = tempfile::tempdir().unwrap();
        let today = crate::daemon::daily::local_day(T0);
        let old = Saved::open(d.path());
        old.add_on(today, T0, 1_000);
        old.save();
        let s = Saved::open(d.path());
        s.seed(
            &[counts(today - 1, 5_000, 0), counts(today, 2_000, 1_000)],
            today,
        );
        s.save();
        let f = Saved::open(d.path()).figures_on(today);
        assert_eq!((f.today_ms, f.total_ms), (3_000, 8_000), "{f:?}");
        assert_eq!(crate::daemon::daily::local_day(f.since), today - 1, "{f:?}");
        // Nothing before the file: as it was.
        let d = tempfile::tempdir().unwrap();
        let s = Saved::open(d.path());
        s.seed(&[], today);
        s.add_on(today, T0, 1_000);
        s.save();
        let f = Saved::open(d.path()).figures_on(today);
        assert_eq!((f.today_ms, f.total_ms, f.since), (1_000, 1_000, T0));
    }

    /// A day's start is on that local day, and the day before ends just before it.
    #[test]
    fn day_start_is_local_midnight() {
        let today = crate::daemon::daily::local_day(T0);
        let s = day_start(today);
        assert_eq!(crate::daemon::daily::local_day(s), today);
        assert_eq!(crate::daemon::daily::local_day(s - 1), today - 1);
    }
}
