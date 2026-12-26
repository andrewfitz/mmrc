//! The critical path of builds, learned. Each request names its unit and the units it is built
//! from; when its build's cargo exits, every unit's tail is worked out (its class's compile
//! time here plus the longest tail of the units built from it) and kept per class. While a
//! build runs, the units asked for and not yet done are its pending ones; a unit's slack is the
//! longest pending tail less its own (how much it could be delayed before it would be the one
//! the build waits for).

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::daemon::memory::UnitClass;
use crate::daemon::tidy::UnitId;

/// Builds followed at once at most (the oldest is dropped beyond).
const MAX_BUILDS: usize = 64;

/// Units followed per build at most (more are not added).
const MAX_UNITS: usize = 20_000;

/// A unit with less slack than this, or than a tenth of the longest pending tail, is on its
/// build's critical path.
pub const CRITICAL_SLACK: Duration = Duration::from_secs(5);

/// The builds running, by build id.
#[derive(Debug, Default)]
pub struct Critical {
    builds: Mutex<HashMap<u64, Build>>,
}

#[derive(Debug)]
struct Build {
    /// When its first request came.
    began: Instant,
    nodes: HashMap<UnitId, Node>,
    /// The units asked for and not done, with their tails.
    pending: HashMap<UnitId, Duration>,
}

#[derive(Debug)]
struct Node {
    class: UnitClass,
    inputs: Vec<UnitId>,
}

impl Critical {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<u64, Build>> {
        self.builds.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Unit `id` (class `class`, built from `inputs`) of build `build` was asked for `now`;
    /// with its class's tail known it is pending until [`Critical::done`]. True for a build not
    /// followed before.
    pub fn seen(
        &self,
        build: u64,
        id: UnitId,
        class: UnitClass,
        inputs: Vec<UnitId>,
        tail: Option<Duration>,
        now: Instant,
    ) -> bool {
        let mut g = self.lock();
        let new = !g.contains_key(&build);
        if new && g.len() >= MAX_BUILDS {
            let oldest = g.iter().min_by_key(|(_, b)| b.began).map(|(k, _)| *k);
            if let Some(k) = oldest {
                g.remove(&k);
            }
        }
        let b = g.entry(build).or_insert_with(|| Build {
            began: now,
            nodes: HashMap::new(),
            pending: HashMap::new(),
        });
        if b.nodes.len() < MAX_UNITS || b.nodes.contains_key(&id) {
            if let Some(t) = tail {
                b.pending.insert(id.clone(), t);
            }
            b.nodes.insert(id, Node { class, inputs });
        }
        new
    }

    /// Unit `id` of build `build` is done (compiled, hit, or given up).
    pub fn done(&self, build: u64, id: &UnitId) {
        if let Some(b) = self.lock().get_mut(&build) {
            b.pending.remove(id);
        }
    }

    /// The slack of a unit of build `build` whose tail is `tail`: the longest pending tail less
    /// `tail`; `None` for a build not followed.
    pub fn slack(&self, build: u64, tail: Duration) -> Option<Duration> {
        let g = self.lock();
        let longest = g.get(&build)?.pending.values().max().copied()?;
        Some(longest.saturating_sub(tail))
    }

    /// The pending unit of build `build` with the longest tail: its crate and tail.
    pub fn longest(&self, build: u64) -> Option<(String, Duration)> {
        let g = self.lock();
        let b = g.get(&build)?;
        let (id, t) = b.pending.iter().max_by_key(|(_, t)| **t)?;
        Some((b.nodes.get(id)?.class.krate.clone(), *t))
    }

    /// Whether a unit with slack `slack` and tail `tail` is on its build's critical path: its
    /// slack is under [`CRITICAL_SLACK`] or under a tenth of the longest pending tail.
    pub fn is_critical(slack: Duration, tail: Duration) -> bool {
        slack < CRITICAL_SLACK.max((tail + slack) / 10)
    }

    /// Build `build` ended: it is no longer followed, and its units' tails are given by class,
    /// from `time` (a class's compile time here; unknown counts as none).
    pub fn ended(
        &self,
        build: u64,
        time: &dyn Fn(&UnitClass) -> Option<Duration>,
    ) -> Vec<(UnitClass, Duration)> {
        let Some(b) = self.lock().remove(&build) else {
            return Vec::new();
        };
        let t = tails(&b.nodes, time);
        if tracing::enabled!(tracing::Level::DEBUG) {
            let edges: usize = (b.nodes.values())
                .map(|n| n.inputs.iter().filter(|i| b.nodes.contains_key(*i)).count())
                .sum();
            let mut top: Vec<_> = t.iter().map(|(c, d)| (*d, c.krate.as_str())).collect();
            top.sort_unstable_by(|a, b| b.cmp(a));
            top.truncate(20);
            tracing::debug!(
                "build {build} ended: {} units, {edges} inputs among them; longest tails {top:?}",
                b.nodes.len()
            );
        }
        t
    }
}

/// Every unit's tail in `nodes`: its compile time plus the longest tail of the units built
/// from it. A class seen in several units gets its longest tail.
fn tails(
    nodes: &HashMap<UnitId, Node>,
    time: &dyn Fn(&UnitClass) -> Option<Duration>,
) -> Vec<(UnitClass, Duration)> {
    let mut users: HashMap<&UnitId, Vec<&UnitId>> = HashMap::new();
    for (id, n) in nodes {
        for i in &n.inputs {
            if nodes.contains_key(i) && i != id {
                users.entry(i).or_default().push(id);
            }
        }
    }
    // Iterative post-order over the users graph; a unit on a cycle (none in a real build)
    // counts its own time only.
    let mut tail: HashMap<&UnitId, Duration> = HashMap::new();
    let mut on_stack: std::collections::HashSet<&UnitId> = Default::default();
    for root in nodes.keys() {
        if tail.contains_key(root) {
            continue;
        }
        let mut stack = vec![(root, false)];
        while let Some((id, expanded)) = stack.pop() {
            if tail.contains_key(id) {
                continue;
            }
            let next = users.get(id).map(Vec::as_slice).unwrap_or_default();
            if !expanded {
                on_stack.insert(id);
                stack.push((id, true));
                for u in next {
                    if !tail.contains_key(u) && !on_stack.contains(u) {
                        stack.push((u, false));
                    }
                }
                continue;
            }
            on_stack.remove(id);
            let own = time(&nodes[id].class).unwrap_or_default();
            let after = next
                .iter()
                .filter_map(|u| tail.get(u))
                .max()
                .copied()
                .unwrap_or_default();
            tail.insert(id, own + after);
        }
    }
    let mut by_class: HashMap<UnitClass, Duration> = HashMap::new();
    for (id, t) in tail {
        let e = by_class.entry(nodes[id].class.clone()).or_default();
        *e = (*e).max(t);
    }
    by_class.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use std::sync::Arc;

    fn id(n: &str) -> UnitId {
        UnitId {
            profile_dir: Arc::from(Path::new("/t/debug")),
            name: n.into(),
            hash: "0".into(),
        }
    }

    fn class(n: &str) -> UnitClass {
        UnitClass {
            krate: n.into(),
            crate_types: vec!["lib".into()],
            profile: "opt=0,debug=0".into(),
            ..Default::default()
        }
    }

    fn s(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    /// a feeds b and c; b feeds d. a's tail is its time plus the longer of b+d and c.
    #[test]
    fn a_tail_is_the_longest_chain_after_it() {
        let c = Critical::default();
        let now = Instant::now();
        for (n, inputs) in [
            ("a", vec![]),
            ("b", vec!["a"]),
            ("c", vec!["a"]),
            ("d", vec!["b"]),
        ] {
            let inputs = inputs.into_iter().map(id).collect();
            c.seen(1, id(n), class(n), inputs, None, now);
        }
        let time = |k: &UnitClass| {
            Some(match k.krate.as_str() {
                "a" => s(2),
                "b" => s(3),
                "c" => s(10),
                _ => s(4),
            })
        };
        let t: HashMap<String, Duration> = c
            .ended(1, &time)
            .into_iter()
            .map(|(k, d)| (k.krate, d))
            .collect();
        assert_eq!(t["d"], s(4));
        assert_eq!(t["b"], s(7));
        assert_eq!(t["c"], s(10));
        assert_eq!(t["a"], s(12));
        assert!(c.ended(1, &time).is_empty(), "no longer followed");
    }

    /// b feeds a and c, and c feeds a too: b's tail goes the longer way, over c, whichever unit
    /// the walk starts from (the maps' order differs from run to run).
    #[test]
    fn a_tail_goes_the_longer_of_two_ways_to_one_unit() {
        for _ in 0..50 {
            let c = Critical::default();
            let now = Instant::now();
            c.seen(1, id("b"), class("b"), vec![], None, now);
            c.seen(1, id("c"), class("c"), vec![id("b")], None, now);
            c.seen(1, id("a"), class("a"), vec![id("b"), id("c")], None, now);
            let t: HashMap<String, Duration> = (c.ended(1, &|_| Some(s(1))).into_iter())
                .map(|(k, d)| (k.krate, d))
                .collect();
            assert_eq!((t["a"], t["c"], t["b"]), (s(1), s(2), s(3)));
        }
    }

    /// A unit's slack is the longest pending tail less its own; a done unit no longer counts.
    #[test]
    fn slack_is_the_longest_pending_tail_less_the_units() {
        let c = Critical::default();
        let now = Instant::now();
        assert!(c.seen(7, id("a"), class("a"), vec![], Some(s(100)), now));
        assert!(!c.seen(7, id("b"), class("b"), vec![], Some(s(10)), now));
        assert_eq!(c.slack(7, s(100)), Some(s(0)));
        assert_eq!(c.slack(7, s(10)), Some(s(90)));
        c.done(7, &id("a"));
        assert_eq!(c.slack(7, s(10)), Some(s(0)));
        assert_eq!(c.slack(8, s(1)), None);
        assert!(Critical::is_critical(s(4), s(10)));
        assert!(Critical::is_critical(s(9), s(91)), "under a tenth of 100 s");
        assert!(!Critical::is_critical(s(90), s(10)));
    }

    /// A cycle (no real build has one) ends the walk instead of looping.
    #[test]
    fn a_cycle_ends() {
        let c = Critical::default();
        let now = Instant::now();
        c.seen(1, id("a"), class("a"), vec![id("b")], None, now);
        c.seen(1, id("b"), class("b"), vec![id("a")], None, now);
        let t = c.ended(1, &|_| Some(s(1)));
        assert_eq!(t.len(), 2);
    }
}
