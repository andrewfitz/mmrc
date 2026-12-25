//! The peer sessions a daemon serves at once: at most [`PER_MEMBER`] from one member and
//! [`SESSIONS_MAX`] in all. A session past either cap is refused
//! ([`crate::remote::proto::Refusal::Sessions`]), and the other machine sends the job later or
//! compiles it itself. And the jobs that wait here for a slot, by the machine that sent them
//! ([`Waits`]).

use crate::net::identity::PublicKey;
use crate::remote::proto::{NodeId, Refusal};
use std::collections::HashMap;
use std::sync::Mutex;

/// Sessions served at once for one member: its control session, its jobs (running, waiting for
/// a slot, sending their inputs or bringing their outputs back), the sessions opened ahead for
/// the next ones, its pulls and installs.
pub const PER_MEMBER: usize = 256;
/// Sessions served at once in all.
pub const SESSIONS_MAX: usize = 1024;

#[derive(Debug)]
struct Inner {
    open: HashMap<PublicKey, usize>,
    total: usize,
    per_member: usize,
    max: usize,
}

/// The sessions open now, by member.
#[derive(Debug)]
pub struct Sessions {
    inner: Mutex<Inner>,
}

impl Default for Sessions {
    fn default() -> Sessions {
        Sessions::with_caps(PER_MEMBER, SESSIONS_MAX)
    }
}

/// A session counted until dropped.
#[derive(Debug)]
pub struct Open<'a> {
    of: &'a Sessions,
    key: PublicKey,
}

impl Sessions {
    /// Sessions capped at `per_member` from one member and `max` in all.
    pub fn with_caps(per_member: usize, max: usize) -> Sessions {
        Sessions {
            inner: Mutex::new(Inner {
                open: HashMap::new(),
                total: 0,
                per_member,
                max,
            }),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Count a new session of member `key`, or the refusal when a cap is reached.
    pub fn open(&self, key: &PublicKey) -> Result<Open<'_>, Refusal> {
        let mut g = self.lock();
        let mine = g.open.get(key).copied().unwrap_or(0);
        if mine >= g.per_member {
            return Err(Refusal::Sessions {
                cap: u32::try_from(g.per_member).unwrap_or(u32::MAX),
                per_member: true,
            });
        }
        if g.total >= g.max {
            return Err(Refusal::Sessions {
                cap: u32::try_from(g.max).unwrap_or(u32::MAX),
                per_member: false,
            });
        }
        g.total += 1;
        *g.open.entry(*key).or_default() += 1;
        Ok(Open {
            of: self,
            key: *key,
        })
    }

    /// The sessions open now: from member `key`, and in all.
    pub fn count(&self, key: &PublicKey) -> (usize, usize) {
        let g = self.lock();
        (g.open.get(key).copied().unwrap_or(0), g.total)
    }
}

impl Drop for Open<'_> {
    fn drop(&mut self) {
        let mut g = self.of.lock();
        g.total = g.total.saturating_sub(1);
        if let Some(n) = g.open.get_mut(&self.key) {
            *n -= 1;
            if *n == 0 {
                g.open.remove(&self.key);
            }
        }
    }
}

/// The peers' jobs waiting here for a slot, by the machine that sent them.
#[derive(Debug, Default)]
pub struct Waits(Mutex<HashMap<NodeId, u32>>);

/// A job counted as waiting until dropped.
#[derive(Debug)]
pub struct WaitsHere<'a> {
    of: &'a Waits,
    node: NodeId,
}

impl Waits {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<NodeId, u32>> {
        self.0.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Count a job of `node`.
    pub fn enter(&self, node: NodeId) -> WaitsHere<'_> {
        *self.lock().entry(node).or_default() += 1;
        WaitsHere { of: self, node }
    }

    /// The waiting jobs of machines other than `node`.
    pub fn others(&self, node: &NodeId) -> u32 {
        (self.lock().iter())
            .filter(|(n, _)| *n != node)
            .map(|(_, jobs)| jobs)
            .sum()
    }
}

impl Drop for WaitsHere<'_> {
    fn drop(&mut self) {
        let mut g = self.of.lock();
        if let Some(n) = g.get_mut(&self.node) {
            *n -= 1;
            if *n == 0 {
                g.remove(&self.node);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A machine is told the jobs of the others only; a job counts until it stops waiting.
    #[test]
    fn waits_count_the_other_machines_jobs() {
        let w = Waits::default();
        let (a, b, c) = ([1; 16], [2; 16], [3; 16]);
        let first = w.enter(a);
        let _second = w.enter(a);
        let third = w.enter(b);
        assert_eq!((w.others(&a), w.others(&b), w.others(&c)), (1, 2, 3));
        drop((first, third));
        assert_eq!((w.others(&a), w.others(&b), w.others(&c)), (0, 1, 1));
    }

    /// Each cap refuses past it, saying which; a session that ends makes room.
    #[test]
    fn caps_per_member_and_in_all() {
        let s = Sessions::with_caps(2, 3);
        let (a, b) = ([1; 32], [2; 32]);
        let a1 = s.open(&a).unwrap();
        let _a2 = s.open(&a).unwrap();
        assert_eq!(
            s.open(&a).unwrap_err(),
            Refusal::Sessions {
                cap: 2,
                per_member: true
            }
        );
        let _b1 = s.open(&b).unwrap();
        assert_eq!(
            s.open(&b).unwrap_err(),
            Refusal::Sessions {
                cap: 3,
                per_member: false
            }
        );
        assert_eq!(s.count(&a), (2, 3));
        drop(a1);
        assert_eq!(s.count(&a), (1, 2));
        let _b2 = s.open(&b).unwrap();
        assert_eq!(s.count(&b), (2, 3));
    }
}
