//! No drive is filled by builds: one that runs low gets space early, and takes ever fewer
//! compiles at once.
//!
//! Every compile writes to the drive of its target dir, wherever it ran, and each stored result
//! to the store's. Many builds at once write faster than anything is tidied by a timer, so the
//! drives builds write to are looked at every [`EVERY`]:
//! 1. with less than 10% free ([`budget::short_of_reserve`]) the janitor frees space there at
//!    once, and again every [`CLEAN_EVERY`] while anything is built;
//! 2. with less free than all the machine's slots may need ([`budget::compiles_on`]) only as
//!    many compiles as there is room for run there at once, down to one
//!    ([`crate::daemon::slots::LowDrive`]); the janitor drops what takes it long for what frees
//!    whole dirs.
//!
//! No build fails or stops for it: one compile always goes on.

use crate::daemon::budget;
use crate::daemon::slots::LowDrive;
use crate::daemon::state::State;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

/// How often the drives are looked at while something is built or a drive runs low.
const EVERY: Duration = Duration::from_secs(2);
/// And else.
const QUIET: Duration = Duration::from_secs(10);
/// A drive that stays short is cleaned up this often.
const CLEAN_EVERY: Duration = Duration::from_secs(60);
/// And the janitor drops what else it does for that this often.
const PRESS_EVERY: Duration = Duration::from_secs(300);
/// But no sooner than this while no budget pass has ended since: on a slow drive one takes
/// longer than [`PRESS_EVERY`], and would never end.
const PRESS_UNENDED: Duration = Duration::from_secs(1800);

/// Whether the janitor is to drop what it does again, `ago` after it last did, budget passes
/// having ended since (`ended`) or not.
fn press_again(ago: Duration, ended: bool) -> bool {
    ago >= if ended { PRESS_EVERY } else { PRESS_UNENDED }
}

/// What to do about a drive that runs low, for the user.
pub const FIX: &str = "mmrc frees what it can. Delete what you do not need on that drive, or \
                       build fewer things at once";

/// What a low drive does to builds, for the user.
pub fn said(low: &LowDrive) -> String {
    format!(
        "a drive builds write to has {} free: only {} at once there until it has more",
        crate::farm::bytes(low.free),
        match low.compiles {
            0 | 1 => "1 compile runs".to_string(),
            n => format!("{n} compiles run"),
        }
    )
}

/// The drives as last looked at.
#[derive(Debug, Default)]
pub struct Room {
    cleaned: Option<Instant>,
    /// And the budget passes that had ended by then.
    pressed: Option<(Instant, u64)>,
    budgeted: Option<Instant>,
    /// The fewest compiles at once at the last look.
    least: Option<u32>,
    /// The requests served at the last clean-up.
    requests: u64,
}

impl Room {
    /// Look at the drives builds write to now, hold compiles back and have the janitor free
    /// space as they need. How long until the next look.
    pub fn look(&mut self, st: &State) -> Duration {
        let hooks = &st.opts.hooks;
        let mut free: HashMap<u64, (u64, u64)> = HashMap::new();
        let mut dev_of = |p: &Path| -> Option<u64> {
            // A drive that hangs answers nothing, and nothing compiles there.
            if st.janitor.hung(p) {
                return None;
            }
            // Not there yet: where it will be.
            let at = p.ancestors().find(|a| a.exists())?;
            let dev = crate::sys::fs::device(at).ok()?;
            if let std::collections::hash_map::Entry::Vacant(e) = free.entry(dev) {
                let space = crate::store::volume_bytes(at).zip(
                    hooks
                        .free_bytes(at)
                        .unwrap_or_else(|| crate::store::free_bytes(at)),
                );
                e.insert(space?);
            }
            Some(dev)
        };
        dev_of(&st.opts.store_root);
        let peers_dir = dev_of(&st.opts.scratch_root);
        let dirs: HashMap<PathBuf, u64> = (st.admission.target_dirs().into_iter())
            .filter(|d| !d.as_os_str().is_empty())
            .filter_map(|d| {
                let dev = dev_of(&d)?;
                Some((d, dev))
            })
            .collect();
        let builds = !dirs.is_empty() || st.admission.summary().builds > 0;
        let cores = st.admission.summary().cores;
        let mut low: Vec<LowDrive> = (free.iter())
            .filter_map(|(&dev, &(volume, free))| {
                let compiles = budget::compiles_on(volume, free, cores)?;
                Some(LowDrive {
                    dev,
                    free,
                    compiles,
                })
            })
            .collect();
        low.sort_by_key(|l| l.dev);
        let short = (free.values()).any(|&(v, f)| budget::short_of_reserve(v, f).is_some());
        self.tell(&low);
        let least = low.iter().map(|l| l.compiles).min();
        st.admission.set_low_drives(low, dirs, peers_dir);
        self.clean(st, short, builds, least);
        if !builds {
            st.janitor.rest_drives();
        }
        self.least = least;
        if builds || least.is_some() {
            EVERY
        } else {
            QUIET
        }
    }

    /// Log when compiles begin and end to be held back.
    fn tell(&self, low: &[LowDrive]) {
        let worst = low.iter().min_by_key(|l| (l.compiles, l.free));
        match (worst, self.least) {
            (Some(l), None) => {
                crate::log::limited("drive_low", |n| {
                    tracing::warn!("{}{}", said(l), crate::log::more(n))
                });
            }
            (None, Some(_)) => {
                tracing::info!("the drives builds write to have room again: compiles as usual");
            }
            _ => {}
        }
    }

    /// Have the janitor free space while a drive is `short`: at once when it becomes so, then
    /// again and again while something builds; before all else it does while `least` compiles
    /// at once are all there is room for.
    fn clean(&mut self, st: &State, short: bool, builds: bool, least: Option<u32>) {
        if !short {
            self.cleaned = None;
            self.pressed = None;
            self.budgeted = None;
            return;
        }
        let requests = st.stats.requests.load(Ordering::Relaxed);
        let since = |t: Option<Instant>, d: Duration| t.is_none_or(|t| t.elapsed() >= d);
        let first = self.cleaned.is_none();
        let passes = st.stats.budget_passes.load(Ordering::Relaxed);
        // On an idle machine nothing changes that the last clean-up could not free, but for
        // what grows old.
        let every = match builds || requests != self.requests {
            true => CLEAN_EVERY,
            false => 10 * CLEAN_EVERY,
        };
        let press = least.is_some()
            && builds
            && (self.least.is_none()
                || least == Some(1) && self.least > Some(1)
                || (self.pressed).is_none_or(|(t, n)| press_again(t.elapsed(), passes != n)));
        if press {
            self.pressed = Some((Instant::now(), passes));
        } else if !first && !since(self.cleaned, every) {
            return;
        }
        self.cleaned = Some(Instant::now());
        self.requests = requests;
        st.janitor.trigger(press);
        // What takes measuring, or reading every unit's record, goes on beside that.
        if since(self.budgeted, PRESS_EVERY) {
            self.budgeted = Some(Instant::now());
            st.janitor.budget();
        }
    }
}

/// Look at the drives for as long as the daemon runs.
pub fn watch(st: &Arc<State>) -> std::io::Result<()> {
    let st = st.clone();
    (std::thread::Builder::new().name("mmrc-drives".into()))
        .spawn(move || {
            let mut room = Room::default();
            loop {
                std::thread::sleep(room.look(&st));
            }
        })
        .map(drop)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A budget pass that takes longer than the time between two presses comes to its end.
    #[test]
    fn a_long_budget_pass_is_let_end() {
        assert!(!press_again(PRESS_EVERY - EVERY, true));
        assert!(press_again(PRESS_EVERY, true));
        assert!(!press_again(PRESS_UNENDED - EVERY, false));
        assert!(press_again(PRESS_UNENDED, false));
    }
}
