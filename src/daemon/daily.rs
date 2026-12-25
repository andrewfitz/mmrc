//! Per-day counters: the daemon's monotonic totals
//! sampled into local-time day buckets, the last [`DAYS_KEPT`] days kept in
//! `<state dir>/daily.json`. "Today" and "this week" are sums of buckets; a sample only adds
//! what grew since the last one, so samples may come at any pace.

use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// `<state dir>/<DAILY_FILE>`.
pub const DAILY_FILE: &str = "daily.json";

/// Days kept (a week, and today).
pub const DAYS_KEPT: usize = 8;

/// What is counted per day. As a total (what [`Daily::sample`] takes) `day` is unused.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Counts {
    /// Days since the epoch, local time.
    pub day: i64,
    pub requests: u64,
    pub hits: u64,
    /// CPU time cache hits saved (as `Stats::cpu_ms_saved`).
    pub hit_ms_saved: u64,
    /// Local compile time units compiled on peers would have taken here.
    pub remote_ms_saved: u64,
    pub remote_compiles: u64,
    /// Remote compiles that ended in a local one.
    pub remote_fallbacks: u64,
    /// Compiles wrappers ran without the daemon (through the fallback cap).
    pub wrapper_fallbacks: u64,
    /// Bytes restores copied where a clone was not possible.
    pub copied_bytes: u64,
    /// Jobs served to peers, and their compile time.
    pub served_jobs: u64,
    pub served_ms: u64,
}

impl Counts {
    /// Every field, as an array (in declaration order, `day` left out).
    fn fields(&mut self) -> [&mut u64; 10] {
        [
            &mut self.requests,
            &mut self.hits,
            &mut self.hit_ms_saved,
            &mut self.remote_ms_saved,
            &mut self.remote_compiles,
            &mut self.remote_fallbacks,
            &mut self.wrapper_fallbacks,
            &mut self.copied_bytes,
            &mut self.served_jobs,
            &mut self.served_ms,
        ]
    }

    /// `self += other`, field by field.
    fn add(&mut self, mut other: Counts) {
        for (a, b) in self.fields().into_iter().zip(other.fields()) {
            *a = a.saturating_add(*b);
        }
    }

    /// What grew from `last` to `self`, field by field. A total below `last` grew by nothing:
    /// within a process the counters only go up, so a lower one is a snapshot taken before
    /// the last sample and sampled after it (samplers race). A restarted daemon
    /// starts from no `last` ([`Daily::open`]).
    fn since(mut self, mut last: Counts) -> Counts {
        for (a, b) in self.fields().into_iter().zip(last.fields()) {
            *a = a.saturating_sub(*b);
        }
        self
    }

    /// The larger of `self` and `other`, field by field.
    fn max(mut self, mut other: Counts) -> Counts {
        for (a, b) in self.fields().into_iter().zip(other.fields()) {
            *a = (*a).max(*b);
        }
        self
    }

    /// The share of `requests` that were hits, in percent (`None` without requests).
    pub fn hit_percent(&self) -> Option<u8> {
        (self.requests > 0).then(|| (self.hits.min(self.requests) * 100 / self.requests) as u8)
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Saved {
    days: VecDeque<Counts>,
}

#[derive(Debug, Default)]
struct Inner {
    days: VecDeque<Counts>,
    /// The highest totals sampled so far, field by field (none yet: the first sample counts
    /// from zero, as the daemon's counters start at zero).
    last: Option<Counts>,
    dirty: bool,
}

/// The day buckets (see the module doc).
#[derive(Debug)]
pub struct Daily {
    path: PathBuf,
    inner: Mutex<Inner>,
}

impl Daily {
    /// The buckets saved at `path` (none if missing or unreadable).
    pub fn open(path: &Path) -> Daily {
        let days = std::fs::read(path)
            .ok()
            .and_then(|b| serde_json::from_slice::<Saved>(&b).ok())
            .map(|s| s.days)
            .unwrap_or_default();
        Daily {
            path: path.to_path_buf(),
            inner: Mutex::new(Inner {
                days,
                ..Inner::default()
            }),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Add what grew in `totals` since the last sample to day `day`'s bucket.
    pub fn sample(&self, day: i64, totals: Counts) {
        let mut i = self.lock();
        let (grew, last) = match i.last {
            Some(last) => (totals.since(last), totals.max(last)),
            None => (totals.since(Counts::default()), totals),
        };
        i.last = Some(last);
        if grew
            == (Counts {
                day: grew.day,
                ..Counts::default()
            })
        {
            return;
        }
        match i.days.back_mut() {
            Some(b) if b.day == day => b.add(grew),
            _ => {
                let mut b = Counts {
                    day,
                    ..Counts::default()
                };
                b.add(grew);
                i.days.push_back(b);
            }
        }
        while i.days.len() > DAYS_KEPT {
            i.days.pop_front();
        }
        i.dirty = true;
    }

    /// Every day's counts kept, oldest first.
    pub fn days(&self) -> Vec<Counts> {
        self.lock().days.iter().copied().collect()
    }

    /// Day `day`'s counts.
    pub fn today(&self, day: i64) -> Counts {
        self.sum(day, 1)
    }

    /// The counts of the 7 days ending with day `day`.
    pub fn week(&self, day: i64) -> Counts {
        self.sum(day, 7)
    }

    fn sum(&self, day: i64, days: i64) -> Counts {
        let mut out = Counts {
            day,
            ..Counts::default()
        };
        for b in self
            .lock()
            .days
            .iter()
            .filter(|b| b.day <= day && b.day > day - days)
        {
            out.add(*b);
        }
        out
    }

    /// Write the buckets if they changed (aside, renamed into place). Best effort.
    pub fn save(&self) {
        let days = {
            let mut i = self.lock();
            if !i.dirty {
                return;
            }
            i.dirty = false;
            i.days.clone()
        };
        let tmp = self
            .path
            .with_extension(format!("tmp-{}", std::process::id()));
        let res = serde_json::to_vec(&Saved { days })
            .map_err(std::io::Error::other)
            .and_then(|b| std::fs::write(&tmp, b))
            .and_then(|()| std::fs::rename(&tmp, &self.path));
        if let Err(e) = res {
            let _ = std::fs::remove_file(&tmp);
            self.lock().dirty = true;
            tracing::warn!("saving {}: {e}", self.path.display());
        }
    }
}

/// Today, as days since the epoch in local time.
pub fn local_day_now() -> i64 {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    local_day(now)
}

/// The local-time day of `unix_secs`, as days since the epoch.
pub fn local_day(unix_secs: u64) -> i64 {
    let off = crate::sys::local_time(unix_secs as i64).map_or(0, |t| t.offset);
    (unix_secs as i64 + off).div_euclid(86_400)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn totals(requests: u64, hits: u64, copied: u64) -> Counts {
        Counts {
            requests,
            hits,
            copied_bytes: copied,
            ..Counts::default()
        }
    }

    /// Samples add only what grew, into the day they are taken on; today and the week sum
    /// buckets; a restarted daemon counts from zero again; at most [`DAYS_KEPT`] days.
    #[test]
    fn samples_fill_day_buckets() {
        let td = tempfile::tempdir().unwrap();
        let d = Daily::open(&td.path().join(DAILY_FILE));
        d.sample(100, totals(10, 5, 1000));
        d.sample(100, totals(14, 8, 1000));
        assert_eq!(d.today(100).requests, 14);
        assert_eq!(d.today(100).hit_percent(), Some(57));
        d.sample(101, totals(20, 8, 3000));
        assert_eq!(d.today(101).requests, 6);
        assert_eq!(d.today(101).copied_bytes, 2000);
        assert_eq!(d.week(101).copied_bytes, 3000);
        // A restarted daemon's counters start at zero again: its buckets are read back, and
        // its first sample counts from zero.
        d.save();
        let d = Daily::open(&td.path().join(DAILY_FILE));
        d.sample(101, totals(2, 2, 0));
        assert_eq!(d.today(101).requests, 8);
        // Out of the week.
        assert_eq!(d.week(107).requests, 8);
        assert_eq!(d.week(108).requests, 0);
        for day in 102..120 {
            d.sample(day, totals(3 + day as u64, 2, 0));
        }
        assert!(d.lock().days.len() <= DAYS_KEPT);
        // Saved and read back.
        d.save();
        let again = Daily::open(&td.path().join(DAILY_FILE));
        assert_eq!(again.today(119), d.today(119));
        assert_eq!(Counts::default().hit_percent(), None);
    }

    /// Samplers race (a snapshot taken earlier is sampled after a newer one), and
    /// a total may go down within a process: neither adds the whole total again.
    #[test]
    fn an_older_total_sampled_late_adds_nothing() {
        let td = tempfile::tempdir().unwrap();
        let d = Daily::open(&td.path().join(DAILY_FILE));
        d.sample(100, totals(1000, 500, 1 << 30));
        d.sample(100, totals(1010, 505, 1 << 30));
        // The stats thread's older snapshot, sampled last.
        d.sample(100, totals(1005, 502, (1 << 30) - 10));
        assert_eq!(d.today(100).requests, 1010);
        assert_eq!(d.today(100).hits, 505);
        assert_eq!(d.today(100).copied_bytes, 1 << 30);
        // Growth past the highest total seen counts once.
        d.sample(100, totals(1020, 505, 1 << 30));
        assert_eq!(d.today(100).requests, 1020);
    }

    /// Local days roll at local midnight, not UTC's: two instants a minute apart either side of
    /// a local midnight are on consecutive days.
    #[test]
    fn local_day_rolls_at_local_midnight() {
        let t = 1_800_000_000u64;
        let d = local_day(t);
        let mut s = t;
        while local_day(s) == d {
            s += 60;
        }
        assert_eq!(local_day(s), d + 1);
        assert_eq!(local_day(s - 60), d);
    }
}
