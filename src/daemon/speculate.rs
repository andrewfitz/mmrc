//! Speculative offload: units waiting here for a local token while a peer has free slots go
//! there with no prediction that it pays off for their build. Each keeps its place in the
//! local queue; when that place gets a slot first, the copy there goes on if it is expected
//! to finish first, else it is cancelled ([`crate::daemon::lead`]).
//!
//! Only the waiting units a peer with room could take now count, and only those expected to
//! finish sooner there than here after their wait (or not known yet): the rest can't use a
//! free slot, and a copy that is sure to lose only costs the link and the peer. Those are
//! ranked by how much sooner (the job's fixed cost, its bytes over the link and the peer's
//! speed counted), then by the work waiting on it (its class's tail); as many go as the peers
//! have free slots.

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// Plaintext bytes a unit is taken to send before its class's are known (the seed of
/// [`crate::daemon::tune::Tuning::bytes_prior`]).
pub const BYTES_PRIOR: u64 = 8 << 20;

/// What ranks a waiting unit.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Candidate {
    /// Seconds it is expected to finish sooner on a peer than here, its wait here included;
    /// `None` while its compile here or its time there is not known.
    pub gain: Option<f64>,
    /// The compile time after it on its build's longest chain.
    pub unblocks: Duration,
    /// A peer with room could take it now.
    pub placeable: bool,
}

impl Candidate {
    /// A unit expected to compile `here` here after waiting `wait` for a slot, and to take
    /// `there` on the best peer with room (`None`: not known), with `tail` of work after it;
    /// `placeable` if a peer with room could take it now.
    pub fn new(
        here: Option<Duration>,
        wait: Option<Duration>,
        there: Option<Duration>,
        tail: Option<Duration>,
        placeable: bool,
    ) -> Candidate {
        let gain = match (here, there) {
            (Some(h), Some(t)) => {
                Some((h + wait.unwrap_or_default()).as_secs_f64() - t.as_secs_f64())
            }
            _ => None,
        };
        Candidate {
            gain,
            unblocks: tail.unwrap_or_default(),
            placeable,
        }
    }

    /// Whether it may go at all: a peer could take it now, and it is not expected to finish
    /// later there (any gain with `any`).
    fn eligible(&self, any: bool) -> bool {
        self.placeable && (any || self.gain.is_none_or(|g| g > 0.0))
    }
}

/// The units waiting here that may go to a peer speculatively.
#[derive(Debug, Default)]
pub struct Speculation {
    waiting: Mutex<HashMap<u64, Candidate>>,
    next: AtomicU64,
}

/// A unit's place among the candidates; dropped, it leaves.
#[derive(Debug)]
pub struct Entered<'a> {
    of: &'a Speculation,
    pub id: u64,
}

impl Drop for Entered<'_> {
    fn drop(&mut self) {
        self.of.lock().remove(&self.id);
    }
}

impl Speculation {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<u64, Candidate>> {
        self.waiting.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// A unit starts waiting as `c`.
    pub fn enter(&self, c: Candidate) -> Entered<'_> {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        self.lock().insert(id, c);
        Entered { of: self, id }
    }

    /// Unit `id` looked again: it is `c` now.
    pub fn update(&self, id: u64, c: Candidate) {
        if let Some(old) = self.lock().get_mut(&id) {
            *old = c;
        }
    }

    /// Whether unit `id` may go and ranks among the first `free` of those waiting that may
    /// ([`ranked`]); with `any`, whatever their expected gain.
    pub fn may_go(&self, id: u64, free: usize, any: bool) -> bool {
        let g = self.lock();
        let all: Vec<(u64, Candidate)> = (g.iter())
            .filter(|(_, c)| c.eligible(any))
            .map(|(k, c)| (*k, *c))
            .collect();
        drop(g);
        ranked(&all).iter().take(free).any(|k| *k == id)
    }
}

/// The ids of `all`, best first: the most time saved (one not known yet counts none), then the
/// most work after it, then the first to wait.
pub fn ranked(all: &[(u64, Candidate)]) -> Vec<u64> {
    let mut v = all.to_vec();
    v.sort_by(|(a, x), (b, y)| {
        let (gx, gy) = (x.gain.unwrap_or(0.0), y.gain.unwrap_or(0.0));
        gy.total_cmp(&gx)
            .then(y.unblocks.cmp(&x.unblocks))
            .then(a.cmp(b))
    });
    v.into_iter().map(|(k, _)| k).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(n: u64) -> Option<Duration> {
        Some(Duration::from_secs(n))
    }

    /// The most time saved goes first; equal savings go by the work after them; as many go as
    /// there are free slots. A unit not known yet comes after those that save time.
    #[test]
    fn most_time_saved_then_work_after() {
        let sp = Speculation::default();
        let small = sp.enter(Candidate::new(s(20), s(10), s(25), s(1), true));
        let big = sp.enter(Candidate::new(s(20), s(10), s(12), s(1), true));
        let blocking = sp.enter(Candidate::new(s(20), s(10), s(25), s(30), true));
        let unknown = sp.enter(Candidate::new(None, s(10), None, s(100), true));
        assert!(sp.may_go(big.id, 1, false));
        assert!(!sp.may_go(blocking.id, 1, false));
        assert!(sp.may_go(blocking.id, 2, false));
        assert!(!sp.may_go(small.id, 2, false));
        assert!(sp.may_go(small.id, 3, false));
        assert!(!sp.may_go(unknown.id, 3, false));
        assert!(sp.may_go(unknown.id, 4, false));
        drop(big);
        assert!(sp.may_go(small.id, 2, false), "one left: the rest move up");
        assert!(!sp.may_go(small.id, 0, false));
    }

    /// A unit no peer could take now (a link unit, more memory than any peer has free) holds
    /// no place: the units behind it go. One expected to finish later there goes only when
    /// any may.
    #[test]
    fn units_no_peer_takes_now_and_sure_losers_hold_no_place() {
        let sp = Speculation::default();
        let stuck = sp.enter(Candidate::new(s(60), s(100), s(10), s(50), false));
        let fine = sp.enter(Candidate::new(s(5), s(10), s(8), s(1), true));
        let loser = sp.enter(Candidate::new(s(1), s(1), s(5), s(90), true));
        assert!(!sp.may_go(stuck.id, 2, false));
        assert!(
            sp.may_go(fine.id, 1, false),
            "the unplaceable one ranks first otherwise"
        );
        assert!(!sp.may_go(loser.id, 2, false));
        assert!(sp.may_go(loser.id, 2, true));
        sp.update(stuck.id, Candidate::new(s(60), s(100), s(10), s(50), true));
        assert!(sp.may_go(stuck.id, 1, false), "a peer could take it now");
        assert!(!sp.may_go(fine.id, 1, false));
    }

    /// The gain counts the wait here, the time there (fixed cost, bytes, speed) and nothing
    /// unknown.
    #[test]
    fn gain_is_here_and_wait_less_there() {
        let c = Candidate::new(s(10), s(5), s(12), None, true);
        assert_eq!(c.gain, Some(3.0));
        assert_eq!(
            Candidate::new(s(10), None, s(12), None, true).gain,
            Some(-2.0)
        );
        assert_eq!(Candidate::new(None, s(5), s(12), None, true).gain, None);
        assert_eq!(Candidate::new(s(10), s(5), None, None, true).gain, None);
    }
}
