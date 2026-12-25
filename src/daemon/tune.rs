//! Placement's estimates, measured against what happened and corrected by it. For each kind of
//! estimate ([`Estimate`]), every unit whose outcome is known adds its predicted and actual
//! time to two moving sums, and an estimate of a time here is scaled by the ratio of the sums
//! from then on (within [`FACTOR_MAX`] either way, 1 before anything was measured): placement
//! adds and compares seconds, so the estimates should be right in total, and many waits near
//! zero must not make every long one look short. The error
//! left after the correction is kept too, for `status` and `mmrc top`. The corrections are
//! kept in `<state dir>/`[`FILE`] across restarts.

use crate::protocol::Accuracy;
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

/// `<state dir>/<FILE>`: the corrections and the bytes prior.
pub const FILE: &str = "estimates";

/// [`FILE`]'s kind ([`crate::daemon::keep`]).
const KIND: crate::daemon::keep::Kind = crate::daemon::keep::Kind {
    tag: 3,
    format: 1,
    max_age: Duration::from_secs(30 * 86_400),
};

/// What placement estimates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Estimate {
    /// A unit's compile here, from its class's history.
    Compile,
    /// A unit's wait in the local queue for a slot.
    QueueWait,
    /// A remote job's cost beyond its compile there: the round trips, its bytes both ways.
    LinkCost,
    /// A remote job's whole time, from sending it to its outputs here.
    PeerFinish,
}

impl Estimate {
    pub const ALL: [Estimate; 4] = [
        Estimate::Compile,
        Estimate::QueueWait,
        Estimate::LinkCost,
        Estimate::PeerFinish,
    ];

    /// Whether its errors correct it. A job's time on a peer is made of parts measured each on
    /// their own, per peer and link ([`crate::remote::estimate`]): one factor on the whole would
    /// scale the compile for an error in the bytes, and one peer for another's.
    fn corrects(self) -> bool {
        matches!(self, Estimate::Compile | Estimate::QueueWait)
    }

    /// Its name in `status`.
    pub fn as_str(self) -> &'static str {
        match self {
            Estimate::Compile => "compile",
            Estimate::QueueWait => "wait",
            Estimate::LinkCost => "link",
            Estimate::PeerFinish => "peer",
        }
    }
}

/// A correction scales an estimate by at most this factor either way.
pub const FACTOR_MAX: f64 = 4.0;

/// The weight of the newest sample in the moving error, and what the sums lose at each.
const WEIGHT: f64 = 0.1;

/// Added to both sides of a ratio, so that short times don't swing it.
const FLOOR: Duration = Duration::from_millis(50);

/// Seconds added to both of a [`Track`]'s sums, so that a few short times don't swing the
/// correction.
const SUM_FLOOR: f64 = 1.0;

/// What a [`Track`] read from [`FILE`] starts its predicted sum with, seconds: its next samples
/// soon outweigh it.
const SUM_KEPT: f64 = 10.0;

#[derive(Clone, Copy, Debug, Default)]
struct Track {
    /// Decayed sums of the actual times and of the uncorrected estimates, seconds.
    actual: f64,
    predicted: f64,
    /// Moving mean of |ln(actual / corrected prediction)|.
    error: f64,
    samples: u64,
}

impl Track {
    fn factor(&self) -> f64 {
        let ratio = (self.actual + SUM_FLOOR) / (self.predicted + SUM_FLOOR);
        ratio.clamp(1.0 / FACTOR_MAX, FACTOR_MAX)
    }
}

/// The bytes a remote job of a class with no history is taken to move, kept within these.
pub const BYTES_PRIOR_MIN: u64 = 64 << 10;
pub const BYTES_PRIOR_MAX: u64 = 64 << 20;

/// The corrections of each [`Estimate`], and the bytes a remote job moves lately.
#[derive(Debug)]
pub struct Tuning {
    tracks: Mutex<[Track; 4]>,
    bytes_prior: AtomicU64,
    /// Changed since [`FILE`] was written.
    dirty: AtomicBool,
}

impl Default for Tuning {
    fn default() -> Tuning {
        Tuning {
            tracks: Mutex::default(),
            bytes_prior: AtomicU64::new(crate::daemon::speculate::BYTES_PRIOR),
            dirty: AtomicBool::new(false),
        }
    }
}

/// What [`FILE`] holds: (ln of the factor, error, samples) of each [`Estimate`], and the bytes
/// prior.
type Kept = ([(f64, f64, u64); 4], u64);

/// ln((`a` + [`FLOOR`]) / (`b` + [`FLOOR`])).
fn log_ratio(a: Duration, b: Duration) -> f64 {
    ((a + FLOOR).as_secs_f64() / (b + FLOOR).as_secs_f64()).ln()
}

impl Tuning {
    /// The corrections [`FILE`] at `path` holds; the defaults if it is missing, unreadable,
    /// stale or out of bounds.
    pub fn open(path: &Path) -> Tuning {
        let t = Tuning::default();
        let Some((tracks, bytes)) = crate::daemon::keep::load::<Kept>(path, KIND) else {
            return t;
        };
        let sane = |b: f64, e: f64| b.is_finite() && e.is_finite() && e >= 0.0;
        if !tracks.iter().all(|&(b, e, _)| sane(b, e)) {
            return t;
        }
        {
            let mut g = t.lock();
            for (slot, &(bias, error, samples)) in g.iter_mut().zip(&tracks) {
                let factor = bias.clamp(-FACTOR_MAX.ln(), FACTOR_MAX.ln()).exp();
                *slot = Track {
                    actual: factor * (SUM_KEPT + SUM_FLOOR) - SUM_FLOOR,
                    predicted: SUM_KEPT,
                    error,
                    samples,
                };
            }
        }
        t.bytes_prior.store(
            bytes.clamp(BYTES_PRIOR_MIN, BYTES_PRIOR_MAX),
            Ordering::Relaxed,
        );
        t
    }

    /// Write the corrections to `path` if they changed since they were last written.
    pub fn save(&self, path: &Path) {
        if !self.dirty.swap(false, Ordering::Relaxed) {
            return;
        }
        let tracks = {
            let g = self.lock();
            [0, 1, 2, 3].map(|i| (g[i].factor().ln(), g[i].error, g[i].samples))
        };
        let kept: Kept = (tracks, self.bytes_prior());
        if let Err(e) = crate::daemon::keep::save(path, KIND, &kept) {
            self.dirty.store(true, Ordering::Relaxed);
            tracing::debug!("writing {}: {e}", path.display());
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, [Track; 4]> {
        self.tracks.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// What `raw`, an uncorrected estimate of kind `e`, becomes with its correction.
    pub fn correct(&self, e: Estimate, raw: Duration) -> Duration {
        raw.mul_f64(self.factor(e))
    }

    /// [`Tuning::correct`] of an estimate that may be missing.
    pub fn corrected(&self, e: Estimate, raw: Option<Duration>) -> Option<Duration> {
        raw.map(|r| self.correct(e, r))
    }

    /// The factor estimates of kind `e` are scaled by now.
    pub fn factor(&self, e: Estimate) -> f64 {
        if e.corrects() {
            self.lock()[e as usize].factor()
        } else {
            1.0
        }
    }

    /// An estimate of kind `e` was `raw` before its correction, and it took `actual`.
    pub fn observe(&self, e: Estimate, raw: Duration, actual: Duration) {
        let corrected = self.correct(e, raw);
        let mut g = self.lock();
        let t = &mut g[e as usize];
        let off = log_ratio(actual, corrected).abs();
        t.actual += actual.as_secs_f64() - t.actual * WEIGHT;
        t.predicted += raw.as_secs_f64() - t.predicted * WEIGHT;
        if t.samples == 0 {
            t.error = off;
        } else {
            t.error += (off - t.error) * WEIGHT;
        }
        t.samples += 1;
        self.dirty.store(true, Ordering::Relaxed);
    }

    /// The plaintext bytes a remote job of a class with no history is taken to move: a moving
    /// average of what remote jobs moved (an eighth weight for the newest), within
    /// [`BYTES_PRIOR_MIN`] and [`BYTES_PRIOR_MAX`]; [`crate::daemon::speculate::BYTES_PRIOR`]
    /// before any.
    pub fn bytes_prior(&self) -> u64 {
        self.bytes_prior.load(Ordering::Relaxed)
    }

    /// A remote job moved `bytes` of plaintext both ways.
    pub fn observe_bytes(&self, bytes: u64) {
        let old = self.bytes_prior.load(Ordering::Relaxed);
        let new = (old.saturating_mul(7).saturating_add(bytes)) / 8;
        (self.bytes_prior).store(
            new.clamp(BYTES_PRIOR_MIN, BYTES_PRIOR_MAX),
            Ordering::Relaxed,
        );
        self.dirty.store(true, Ordering::Relaxed);
    }

    /// Each kind measured so far: how far off its corrected estimates were lately, and its
    /// correction.
    pub fn report(&self) -> Vec<Accuracy> {
        let g = self.lock();
        Estimate::ALL
            .iter()
            .filter(|e| g[**e as usize].samples > 0)
            .map(|e| {
                let t = &g[*e as usize];
                Accuracy {
                    estimate: e.as_str().to_string(),
                    samples: t.samples,
                    off_percent: ((t.error.exp() - 1.0) * 100.0).round().min(9999.0) as u32,
                    factor: if e.corrects() {
                        (t.factor() * 100.0).round() / 100.0
                    } else {
                        1.0
                    },
                }
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(n: f64) -> Duration {
        Duration::from_secs_f64(n)
    }

    /// An estimate that keeps coming out at half of what happens is corrected toward twice
    /// itself, and the error left shrinks; the correction stays within its bound.
    #[test]
    fn a_biased_estimate_is_corrected_from_its_errors() {
        let t = Tuning::default();
        assert_eq!(
            t.correct(Estimate::QueueWait, s(4.0)),
            s(4.0),
            "seeded at 1"
        );
        assert!(t.report().is_empty());
        for _ in 0..60 {
            t.observe(Estimate::QueueWait, s(5.0), s(10.0));
        }
        let f = t.factor(Estimate::QueueWait);
        assert!((1.9..=2.0).contains(&f), "{f}");
        let r = t.report();
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].estimate, "wait");
        assert_eq!(r[0].samples, 60);
        assert!(r[0].off_percent < 10, "{r:?}");
        assert_eq!(t.factor(Estimate::Compile), 1.0, "each kind its own");
        for _ in 0..200 {
            t.observe(Estimate::Compile, s(0.1), s(100.0));
            t.observe(Estimate::PeerFinish, s(0.1), s(100.0));
        }
        assert_eq!(t.factor(Estimate::Compile), FACTOR_MAX);
        assert_eq!(
            t.correct(Estimate::PeerFinish, s(3.0)),
            s(3.0),
            "a peer's time is corrected part by part"
        );
    }

    /// The bytes a job of an unknown class is taken to move start at the old constant and
    /// follow what jobs move, within their bounds.
    #[test]
    fn the_bytes_prior_follows_the_jobs() {
        let t = Tuning::default();
        assert_eq!(t.bytes_prior(), crate::daemon::speculate::BYTES_PRIOR);
        for _ in 0..100 {
            t.observe_bytes(1 << 20);
        }
        assert!(
            t.bytes_prior().abs_diff(1 << 20) < 64 << 10,
            "{}",
            t.bytes_prior()
        );
        for _ in 0..100 {
            t.observe_bytes(0);
        }
        assert_eq!(t.bytes_prior(), BYTES_PRIOR_MIN);
        for _ in 0..100 {
            t.observe_bytes(1 << 40);
        }
        assert_eq!(t.bytes_prior(), BYTES_PRIOR_MAX);
    }

    /// The corrections outlast a restart; a corrupt file leaves them at 1.
    #[test]
    fn corrections_outlast_a_restart() {
        let td = tempfile::tempdir().unwrap();
        let path = td.path().join(FILE);
        let t = Tuning::open(&path);
        assert_eq!(t.factor(Estimate::QueueWait), 1.0);
        for _ in 0..60 {
            t.observe(Estimate::QueueWait, s(5.0), s(10.0));
        }
        t.observe_bytes(1 << 30);
        t.save(&path);
        let again = Tuning::open(&path);
        let off = again.factor(Estimate::QueueWait) - t.factor(Estimate::QueueWait);
        assert!(off.abs() < 1e-9, "{off}");
        assert_eq!(again.report()[0].samples, 60);
        assert_eq!(again.bytes_prior(), t.bytes_prior());
        std::fs::write(&path, b"garbage").unwrap();
        assert_eq!(Tuning::open(&path).factor(Estimate::QueueWait), 1.0);
    }

    /// Waits near zero among long ones: the correction makes the estimates right in total, not
    /// a quarter of what the long ones take.
    #[test]
    fn waits_near_zero_do_not_shrink_the_long_ones() {
        let t = Tuning::default();
        for i in 0..200 {
            let took = if i % 2 == 0 { s(0.001) } else { s(20.0) };
            t.observe(Estimate::QueueWait, s(10.0), took);
        }
        let f = t.factor(Estimate::QueueWait);
        assert!((0.8..=1.2).contains(&f), "{f}");
    }

    /// Short times barely move the correction.
    #[test]
    fn short_times_barely_count() {
        let t = Tuning::default();
        for _ in 0..50 {
            t.observe(
                Estimate::Compile,
                Duration::from_millis(1),
                Duration::from_millis(5),
            );
        }
        assert!(t.factor(Estimate::Compile) < 1.1);
    }
}
