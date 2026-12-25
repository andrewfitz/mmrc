//! Members that joined with an ephemeral token leave the farm once they have gone unseen for
//! [`UNSEEN_MAX`] of the time an admin was awake and connected to the farm. Each machine counts,
//! per ephemeral member, the time it went unseen: only between two sweeps of this daemon that
//! are at most [`COUNTED_MAX`] apart (a machine asleep or stopped counts nothing), and only
//! while this machine has a session with at least one other member (one cut off from the farm
//! can't tell). A member is seen when this machine has a session with it, or when a member it
//! has a session with relays that member's summary (that member has a session with it). An
//! admin removes the ones unseen that long.

use crate::daemon::state::State;
use crate::farm::members::Body;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

/// How long an ephemeral member may go unseen.
pub const UNSEEN_MAX: Duration = Duration::from_secs(24 * 3600);
/// How much longer before an admin removes one that another admin let in: that one goes first,
/// so a member is removed once, not by every admin.
const OTHERS_AFTER: Duration = Duration::from_secs(3600);
/// How often the sweep runs.
const SWEEP_EVERY: Duration = Duration::from_secs(10 * 60);
/// The most time one sweep counts: a longer gap is time this daemon was not running.
pub const COUNTED_MAX: Duration = Duration::from_secs(2 * 10 * 60);

/// What a sweep does to the unseen times and the farm.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Sweep {
    /// Unseen times to write (key hex → seconds).
    pub unseen: BTreeMap<String, u64>,
    /// Unseen times to forget (seen now, or no longer ephemeral members).
    pub forget: Vec<String>,
    /// Members to remove (key hex).
    pub remove: Vec<String>,
}

/// The time a sweep counts after `since` since the last one.
pub fn counted(since: Duration) -> Duration {
    since.min(COUNTED_MAX)
}

/// The sweep that counts `counted` over the ephemeral members `ephemeral` (key hex), of which
/// `seen` are seen now, unseen so far for `unseen`; `connected`: this machine has a session with
/// another member; `admin`: this machine may remove members, first those it let in (`mine`).
#[allow(clippy::too_many_arguments)]
pub fn plan(
    counted: Duration,
    connected: bool,
    ephemeral: &BTreeSet<String>,
    seen: &BTreeSet<String>,
    unseen: &BTreeMap<String, u64>,
    admin: bool,
    mine: &BTreeSet<String>,
) -> Sweep {
    let mut s = Sweep::default();
    for k in unseen.keys() {
        if !ephemeral.contains(k) || seen.contains(k) {
            s.forget.push(k.clone());
        }
    }
    if !connected {
        return s;
    }
    for k in ephemeral.iter().filter(|k| !seen.contains(*k)) {
        let total = unseen
            .get(k)
            .copied()
            .unwrap_or(0)
            .saturating_add(counted.as_secs());
        s.unseen.insert(k.clone(), total);
        let wait = if mine.contains(k) {
            Duration::ZERO
        } else {
            OTHERS_AFTER
        };
        if admin && total >= (UNSEEN_MAX + wait).as_secs() {
            s.remove.push(k.clone());
        }
    }
    s
}

fn hex(k: &crate::net::identity::PublicKey) -> String {
    k.iter().map(|b| format!("{b:02x}")).collect()
}

/// One sweep of this machine's farm now, counting `counted` of unseen time.
pub fn sweep(state: &State, counted: Duration) {
    let m = &state.membership;
    let view = m.view();
    let ephemeral: BTreeSet<String> = view
        .members
        .values()
        .filter(|x| x.ephemeral && x.key != m.key())
        .map(|x| hex(&x.key))
        .collect();
    let sessions = state.peers.sessions();
    let names: BTreeSet<String> = sessions.iter().map(|h| h.host().to_string()).collect();
    let seen: BTreeSet<String> = view
        .members
        .values()
        .filter(|x| {
            m.name_of(&x.key).is_some_and(|n| names.contains(&n))
                || state.farm.sighted(&crate::net::identity::node_of(&x.key))
        })
        .map(|x| hex(&x.key))
        .collect();
    let local = m.local();
    let s = plan(
        counted,
        !sessions.is_empty(),
        &ephemeral,
        &seen,
        &local.unseen,
        view.is_admin(&m.key()),
        &(view.admitted_by(&m.key()).iter()).map(hex).collect(),
    );
    if !s.unseen.is_empty() || !s.forget.is_empty() {
        m.set_local(|l| {
            for k in &s.forget {
                l.unseen.remove(k);
            }
            l.unseen.extend(s.unseen.clone());
        });
    }
    for k in &s.remove {
        let Some(key) = crate::farm::membership::Membership::parse_key(k) else {
            continue;
        };
        let label = view
            .members
            .get(&key)
            .map(|x| x.label())
            .unwrap_or_default();
        match m.add(Body::Remove { key }) {
            Ok(_) => tracing::info!(
                "farm: removed {label}: an ephemeral member unseen for {} h",
                UNSEEN_MAX.as_secs() / 3600
            ),
            Err(e) => tracing::warn!("farm: removing ephemeral member {label}: {e}"),
        }
    }
}

/// Sweep every [`SWEEP_EVERY`] while the daemon lives.
pub fn start(state: &Arc<State>) {
    let weak: Weak<State> = Arc::downgrade(state);
    let _ = std::thread::Builder::new()
        .name("mmrc-farm-sweep".into())
        .spawn(move || {
            let mut last = Instant::now();
            loop {
                std::thread::sleep(SWEEP_EVERY);
                let now = Instant::now();
                let since = now.duration_since(last);
                last = now;
                let Some(st) = weak.upgrade() else { return };
                sweep(&st, counted(since));
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(v: &[&str]) -> BTreeSet<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    const DAY: u64 = 24 * 3600;

    #[test]
    fn unseen_ephemeral_members_go_after_a_day_of_counted_time() {
        let tick = SWEEP_EVERY;
        let eph = set(&["a", "b", "c", "d"]);
        let unseen: BTreeMap<String, u64> = [
            ("a".to_string(), DAY - tick.as_secs()),
            ("b".to_string(), 10),
            ("c".to_string(), DAY),
            ("gone".to_string(), 1),
        ]
        .into();
        let s = plan(tick, true, &eph, &set(&["c"]), &unseen, true, &eph);
        assert_eq!(
            s.remove,
            ["a"],
            "a day unseen: removed; seen or recent: kept"
        );
        assert_eq!(s.forget, ["c", "gone"], "seen now: its count starts over");
        assert_eq!(s.unseen.get("b"), Some(&(10 + tick.as_secs())));
        assert_eq!(
            s.unseen.get("d"),
            Some(&tick.as_secs()),
            "first sight starts the count"
        );
        // A worker counts but removes no one.
        assert!(
            plan(tick, true, &eph, &set(&[]), &unseen, false, &eph)
                .remove
                .is_empty()
        );
    }

    /// A remover that slept for 3 days does not prune on waking: the gap counts one sweep at
    /// most, and nothing while it has no session with another member.
    #[test]
    fn a_remover_that_slept_for_three_days_prunes_nothing_on_waking() {
        let eph = set(&["a"]);
        let unseen: BTreeMap<String, u64> = [("a".to_string(), DAY / 2)].into();
        let slept = counted(Duration::from_secs(3 * DAY));
        assert_eq!(slept, COUNTED_MAX);
        // Awake, its sessions not up yet: nothing counted.
        let s = plan(slept, false, &eph, &set(&[]), &unseen, true, &eph);
        assert!(s.remove.is_empty() && s.unseen.is_empty());
        // Connected again: the gap counts one sweep at most.
        let s = plan(slept, true, &eph, &set(&[]), &unseen, true, &eph);
        assert!(s.remove.is_empty());
        assert_eq!(s.unseen.get("a"), Some(&(DAY / 2 + COUNTED_MAX.as_secs())));
    }

    /// The admin that let a member in removes it; another only an hour later, if it still is one.
    #[test]
    fn one_admin_removes_an_expired_member() {
        let eph = set(&["a"]);
        let at = |secs| BTreeMap::from([("a".to_string(), secs)]);
        let sweep =
            |unseen, mine| plan(SWEEP_EVERY, true, &eph, &set(&[]), &at(unseen), true, mine).remove;
        assert_eq!(sweep(DAY, &eph), ["a"]);
        let others = set(&[]);
        assert!(sweep(DAY, &others).is_empty());
        assert_eq!(sweep(DAY + 3600, &others), ["a"]);
    }

    /// Only a day of sweeps while connected removes a member: 144 ten-minute sweeps.
    #[test]
    fn a_day_of_connected_sweeps_removes() {
        let eph = set(&["a"]);
        let mut unseen = BTreeMap::new();
        let mut sweeps = 0;
        loop {
            let s = plan(SWEEP_EVERY, true, &eph, &set(&[]), &unseen, true, &eph);
            sweeps += 1;
            if !s.remove.is_empty() {
                break;
            }
            unseen.extend(s.unseen);
        }
        assert_eq!(sweeps, DAY / SWEEP_EVERY.as_secs());
    }
}
