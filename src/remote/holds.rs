//! What this machine knows of the blobs a peer holds: the inputs of its jobs, what was sent or
//! pushed to it, its jobs' outputs. A job's inputs outside that set are predicted to be
//! lacking there and go right behind the job ([`crate::remote::proto::JobSpec::ahead`]), while
//! the predictions have lately named mostly blobs the peer did lack. Also the version of each
//! path the peer got last (an output it made, an input or a blob sent there): earlier versions
//! either side can send a new one against.

use crate::Digest;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Most digests remembered per peer; the oldest go first.
pub const HOLDS_MAX: usize = 1 << 17;

/// Most paths remembered per peer; those that got no new version for longest go first.
pub const MADE_MAX: usize = 1 << 14;

/// Of the bytes predicted lacking lately, the share the peer must have lacked for jobs to
/// send them ahead.
pub const TRUST_MIN: f64 = 0.6;

/// How much of the earlier record each new job's outcome keeps.
const DECAY: f64 = 0.8;

/// Sending what lies at a peer unread by any job, of what was sent ahead lately, may have taken
/// this long, beyond as long as sending what jobs there read took. On a fast link that is more
/// than a build makes; on a slow one little goes until jobs there read it.
const UNREAD_FREE: Duration = Duration::from_secs(3);

/// How fast what was sent ahead lately is forgotten.
const AHEAD_HALF_LIFE: Duration = Duration::from_secs(600);

/// Most plaintext bytes a job sends ahead of the peer's `Need`.
pub const AHEAD_MAX: u64 = 8 << 20;

#[derive(Default)]
struct Inner {
    set: HashSet<Digest>,
    order: VecDeque<Digest>,
    /// Bytes predicted lacking, and of them the bytes the peer did lack, decayed per job.
    predicted: f64,
    lacked: f64,
    /// The version of each path the peer got last, with that version's number, and the paths
    /// by it: a path compiled again and again stays, whatever else goes there in between.
    made: HashMap<String, (Digest, u64)>,
    made_order: BTreeMap<u64, String>,
    versions: u64,
    /// Blobs sent ahead of any job that no job there read yet, with their sizes and the seconds
    /// sending them took, and the bytes sent so and read so far.
    unread: HashMap<Digest, (u64, f64)>,
    sent_ahead: u64,
    read_ahead: u64,
    /// The seconds sending took for those not read, and for those read, each halved every
    /// [`AHEAD_HALF_LIFE`], as of then.
    wasted: f64,
    used: f64,
    weighed: Option<Instant>,
}

impl Inner {
    /// Let `wasted` and `used` age until `now`.
    fn weigh(&mut self, now: Instant) {
        let over = (self.weighed).map_or(Duration::ZERO, |t| now.saturating_duration_since(t));
        let left = 0.5f64.powf(over.as_secs_f64() / AHEAD_HALF_LIFE.as_secs_f64());
        self.wasted *= left;
        self.used *= left;
        self.weighed = Some(now);
    }
}

/// The blobs one peer is known to hold, and how well the rest predicted what it lacked.
#[derive(Default)]
pub struct Holds(Mutex<Inner>);

impl std::fmt::Debug for Holds {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Holds")
    }
}

impl Holds {
    fn inner(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.0.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Whether the peer is known to hold `d`.
    pub fn has(&self, d: &Digest) -> bool {
        self.inner().set.contains(d)
    }

    /// The peer holds each of `ds` now.
    pub fn add<'a>(&self, ds: impl IntoIterator<Item = &'a Digest>) {
        let mut g = self.inner();
        for d in ds {
            if g.set.insert(*d) {
                g.order.push_back(*d);
            }
        }
        while g.order.len() > HOLDS_MAX {
            if let Some(old) = g.order.pop_front() {
                g.set.remove(&old);
                g.unread.remove(&old);
            }
        }
    }

    /// Blob `d` of `size` bytes went there ahead of any job, which took `took`.
    pub fn went_ahead(&self, d: Digest, size: u64, took: Duration, now: Instant) {
        self.add([&d]);
        let mut g = self.inner();
        g.weigh(now);
        let took = took.as_secs_f64();
        if g.unread.insert(d, (size, took)).is_none() {
            g.sent_ahead += size;
            g.wasted += took;
        }
    }

    /// A job there reads `ds`.
    pub fn job_reads<'a>(&self, ds: impl IntoIterator<Item = &'a Digest>, now: Instant) {
        let mut g = self.inner();
        g.weigh(now);
        for d in ds {
            if let Some((size, took)) = g.unread.remove(d) {
                g.read_ahead += size;
                g.wasted = (g.wasted - took).max(0.0);
                g.used += took;
            }
        }
    }

    /// Whether more may go there ahead of any job: jobs there read about half of what went
    /// lately, by the time it took, or little went ([`UNREAD_FREE`]).
    pub fn ahead_pays(&self, now: Instant) -> bool {
        let mut g = self.inner();
        g.weigh(now);
        g.wasted <= UNREAD_FREE.as_secs_f64() + g.used
    }

    /// Plaintext bytes sent ahead of any job, and of them those a job there read.
    pub fn ahead_used(&self) -> (u64, u64) {
        let g = self.inner();
        (g.sent_ahead, g.read_ahead)
    }

    /// The peer got blob `d` as the file at client path `path`: an output it made there, or
    /// an input or a blob sent to it.
    pub fn version(&self, path: &str, d: Digest) {
        let mut g = self.inner();
        g.versions += 1;
        let n = g.versions;
        if let Some((_, before)) = g.made.insert(path.to_string(), (d, n)) {
            g.made_order.remove(&before);
        }
        g.made_order.insert(n, path.to_string());
        while g.made_order.len() > MADE_MAX {
            if let Some((_, old)) = g.made_order.pop_first() {
                g.made.remove(&old);
            }
        }
    }

    /// The version of client path `path` the peer got last ([`Holds::version`]).
    pub fn version_at(&self, path: &str) -> Option<Digest> {
        self.inner().made.get(path).map(|(d, _)| *d)
    }

    /// A job predicted `predicted` plaintext bytes of its inputs lacking there, of which the
    /// peer lacked `lacked`.
    pub fn learn(&self, predicted: u64, lacked: u64) {
        if predicted == 0 {
            return;
        }
        let mut g = self.inner();
        g.predicted = g.predicted * DECAY + predicted as f64;
        g.lacked = g.lacked * DECAY + lacked.min(predicted) as f64;
    }

    /// Of the bytes predicted lacking lately, the share the peer did lack (all of them, before
    /// any prediction).
    pub fn lacked_share(&self) -> f64 {
        let g = self.inner();
        if g.predicted > 0.0 {
            g.lacked / g.predicted
        } else {
            1.0
        }
    }

    /// Whether jobs send what they predict lacking ahead: the predictions so far named
    /// mostly blobs the peer lacked ([`TRUST_MIN`]). None were made yet: no.
    pub fn trusted(&self) -> bool {
        let g = self.inner();
        g.predicted > 0.0 && g.lacked >= g.predicted * TRUST_MIN
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trust_follows_what_the_peer_lacked() {
        let h = Holds::default();
        assert!(!h.trusted(), "nothing learned yet");
        h.learn(1000, 1000);
        assert!(h.trusted());
        // Predictions that name blobs the peer had lose the trust, and good ones win it back.
        for _ in 0..3 {
            h.learn(1000, 0);
        }
        assert!(!h.trusted());
        for _ in 0..6 {
            h.learn(1000, 1000);
        }
        assert!(h.trusted());
    }

    /// Sending ahead stops once what lies there unread took longer than the free time, goes on
    /// while jobs read half of the rest, and is tried again once the record is old. What went
    /// fast never stops it, however much it is.
    #[test]
    fn sending_ahead_stops_while_no_job_reads_it() {
        let h = Holds::default();
        let t0 = Instant::now();
        let took = UNREAD_FREE / 2;
        assert!(h.ahead_pays(t0));
        for i in 0..4u8 {
            h.went_ahead([i; 32], 500, took, t0);
        }
        assert!(!h.ahead_pays(t0), "4 halves of the free time unread");
        h.job_reads([&[0; 32], &[9; 32]], t0);
        assert!(h.ahead_pays(t0), "3 unread, 1 read");
        h.job_reads([&[0; 32]], t0);
        for i in 10..14u8 {
            h.went_ahead([i; 32], 500, took, t0);
        }
        assert_eq!(h.ahead_used(), (4000, 500), "read counts once");
        assert!(!h.ahead_pays(t0), "7 unread, 1 read");
        assert!(h.ahead_pays(t0 + AHEAD_HALF_LIFE * 2));

        let h = Holds::default();
        for i in 0..100u8 {
            h.went_ahead([i; 32], 1 << 30, Duration::from_millis(10), t0);
        }
        assert!(h.ahead_pays(t0));
    }

    #[test]
    fn oldest_digests_go_past_the_cap() {
        let h = Holds::default();
        let ds: Vec<Digest> = (0..HOLDS_MAX as u32 + 2)
            .map(|i| {
                let mut d = [0u8; 32];
                d[..4].copy_from_slice(&i.to_le_bytes());
                d
            })
            .collect();
        h.add(&ds);
        assert!(!h.has(&ds[0]) && !h.has(&ds[1]));
        assert!(h.has(&ds[2]) && h.has(ds.last().unwrap()));
    }

    #[test]
    fn the_last_version_of_a_path_is_kept() {
        let h = Holds::default();
        h.version("a", [1; 32]);
        h.version("a", [2; 32]);
        assert_eq!(h.version_at("a"), Some([2; 32]));
        for i in 0..MADE_MAX {
            h.version(&format!("p{i}"), [3; 32]);
        }
        assert_eq!(h.version_at("a"), None, "the oldest path went");
        assert_eq!(h.version_at(&format!("p{}", MADE_MAX - 1)), Some([3; 32]));
    }

    #[test]
    fn a_path_that_gets_new_versions_outlives_those_that_do_not() {
        let h = Holds::default();
        h.version("hot", [1; 32]);
        h.version("cold", [1; 32]);
        for i in 0..MADE_MAX - 2 {
            h.version(&format!("p{i}"), [3; 32]);
        }
        h.version("hot", [2; 32]);
        h.version("one more", [3; 32]);
        assert_eq!(h.version_at("cold"), None);
        assert_eq!(h.version_at("hot"), Some([2; 32]));
        let g = h.inner();
        assert_eq!((g.made.len(), g.made_order.len()), (MADE_MAX, MADE_MAX));
    }
}
