//! A unit under a placement rule that keeps this machine free ([`crate::placement::Rules::wait`])
//! waits for a machine the rule chose, rather than compile here. A unit that can't leave
//! this machine compiles here at once and is counted. While it waits the build is told at
//! once why (once per cause), the user is alerted once per cause per rule, and the unit goes
//! the moment a chosen machine can take it, compiles here once released
//! (`mmrc send release`), or is placed again when the rules change.

use super::{Placement, Route, Taken};
use crate::daemon::flight::Flight;
use crate::daemon::handle::Handler;
use crate::daemon::ingest::Unit;
use crate::daemon::slots::Gone;
use crate::notice::WaitState;
use crate::placement::live::Cause;
use crate::protocol::ServerMsg;
use crate::remote::job_client;
use crate::remote::peers::{PeerHandle, Reservation, ToolchainState, Want};
use std::io;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// What came of a wait for a chosen machine.
pub(in crate::daemon) enum Waited {
    /// Placed: on a chosen machine, or nowhere (the wrapper went away).
    Placed(Placement),
    /// It compiles here: released, or it can't leave this machine.
    Here,
    /// The rules changed: place it again under the new ones.
    Again,
}

impl Handler<'_> {
    /// Why `unit` can't leave this machine, if it can't.
    fn stays_here(&self, unit: &Unit) -> Option<&'static str> {
        if let Err(why) = job_client::eligible(unit, &unit.tc) {
            return Some(why.0);
        }
        let st = self.state;
        let store = st.stores.store_for(unit.roots.target.as_deref()).ok()?;
        if !st.stores.store_has_room(&store) {
            return Some("the cache has no room for its result");
        }
        if self.kept_local(unit, &store).is_some() {
            return Some("its output names this machine's paths");
        }
        None
    }

    /// Why `unit` can never go to the chosen machines connected now, if so: a final link they
    /// would make differently, a proc macro for machines that can't run it.
    fn never_leaves(&self, unit: &Unit, route: Option<&Route>) -> Option<&'static str> {
        let st = self.state;
        let chosen = |h: &PeerHandle, _: &Want| self.chosen(h);
        match route {
            Some(r) if r.link.is_some() && !self.could_go(r) => st
                .peers
                .could_take(&r.wants, None, &chosen)
                .then_some("the chosen machines would link it differently"),
            None if !unit.args.test
                && unit.args.crate_types == [crate::args::CrateType::ProcMacro]
                && st.peers.connected().iter().any(|h| self.chosen(h)) =>
            {
                Some("a proc macro the chosen machines cannot run")
            }
            _ => None,
        }
    }

    /// Why `unit` can't go to a chosen machine now (`route`: where it may go, if anywhere).
    fn wait_cause(&self, route: Option<&Route>) -> Cause {
        let st = self.state;
        if self.admit.rules.send_to.as_ref().is_none_or(Vec::is_empty) {
            return Cause::Gone;
        }
        if !st.peers.sending() {
            return Cause::SendOff;
        }
        let chosen: Vec<PeerHandle> = (st.peers.connected().into_iter())
            .filter(|h| self.chosen(h))
            .collect();
        if chosen.is_empty() {
            let refused = st.peers.refused().into_iter().any(|(host, _)| {
                let names = self.peer_names(&host);
                self.admit.rules.chooses(&names)
            });
            return if refused {
                Cause::Refused
            } else {
                Cause::Offline
            };
        }
        let Some(route) = route else {
            return Cause::CantCross;
        };
        let wanted: Vec<(&PeerHandle, Want)> = chosen
            .iter()
            .filter_map(|h| h.want(&route.wants).map(|w| (h, w)))
            .collect();
        let state = |s: fn(&ToolchainState) -> bool| {
            wanted
                .iter()
                .any(|(h, w)| h.want_state(w).as_ref().is_some_and(s))
        };
        if self.could_go(route) {
            if state(|s| matches!(s, ToolchainState::Syncing)) {
                Cause::Toolchain { syncing: true }
            } else {
                Cause::Busy
            }
        } else if state(|s| matches!(s, ToolchainState::Unavailable(_))) {
            Cause::Toolchain { syncing: false }
        } else {
            Cause::CantCross
        }
    }

    /// Tell the build and the user that units wait for `machines` because of `cause`: the
    /// build once per cause, the user once per cause per rule.
    fn tell_wait(&self, machines: &str, cause: &Cause) {
        let st = self.state;
        if !cause.alerts() {
            return;
        }
        if let Some(rule) = self.admit.rules.rule {
            st.placement.alert_waiting(rule, machines, cause);
        }
        let what = format!("rule_wait_{cause:?}");
        if st.cfg().notices_on() && st.first_telling(self.admit.build.cargo_pid, &what) {
            let text = format!(
                "compiles wait for {machines}, which {}, as a placement rule says: {}; `mmrc \
                 send release` compiles the waiting units here, `mmrc send auto` turns the \
                 rule off (a folder's rule: with `--dir <path>`)",
                cause.said_of(machines),
                cause.fix()
            );
            self.conn.tell(WaitState::Placement { text }, 0);
        }
    }

    /// Place `unit` (a flight's leader) under a rule that keeps this machine free: on a
    /// chosen machine, waiting for one as long as it takes.
    pub(super) fn wait_for_chosen(&self, unit: &Unit) -> io::Result<Waited> {
        let st = self.state;
        // Both from before the rules and releases are looked at below: one that comes from then
        // on is seen.
        let (released, generation) = (st.placement.released(), self.admit.rules_at);
        if st.placement.generation() != generation {
            return Ok(Waited::Again);
        }
        if let Some(why) = self.stays_here(unit) {
            tracing::debug!("{}: stays here under the rule: {why}", self.admit.krate);
            st.placement.stayed(why);
            return Ok(Waited::Here);
        }
        let take = |route: &Option<Route>| -> Option<(PeerHandle, Reservation, Want)> {
            let route = route.as_ref()?;
            self.ask_toolchains(&route.wants);
            self.pick_peer(route, false)
        };
        let route = self.route(unit).ok();
        if let Some((h, r, want)) = take(&route) {
            return Ok(Waited::Placed(Placement::Remote(h, r, want)));
        }
        if let Some(why) = self.never_leaves(unit, route.as_ref()) {
            tracing::debug!("{}: stays here under the rule: {why}", self.admit.krate);
            st.placement.stayed(why);
            return Ok(Waited::Here);
        }
        if st.placement.build_released(self.admit.build.cargo_pid) {
            return Ok(Waited::Here);
        }
        if self.conn.draining() {
            self.conn.give_back();
            return Ok(Waited::Placed(Placement::Gone));
        }
        let machines = match self.admit.rules.send_to.as_deref() {
            Some([]) | None => "the chosen machines".to_string(),
            Some(list) => list.join(", "),
        };
        let adm = &st.admission;
        let build = &self.admit.build;
        let ticket = adm.parked_ticket(self.admit.predicted, false);
        let waker = ticket.waker();
        let on_dead = waker.clone();
        self.conn.on_dead(Some(Arc::new(move || on_dead.wake())));
        self.conn.send(&ServerMsg::Queued)?;
        self.conn.waiting(true);
        let dir = (unit.roots.src.clone())
            .or_else(|| unit.roots.target.clone())
            .unwrap_or_default();
        let id = st.placement.wait_start(
            &self.admit.krate,
            &dir,
            self.admit.rules.rule,
            &machines,
            build.cargo_pid,
            waker.clone(),
        );
        let shown = Arc::new(Mutex::new(WaitState::RuleWait {
            machines: machines.clone(),
            why: String::new(),
        }));
        let s = shown.clone();
        self.conn.wait_on(Some(Arc::new(move || {
            Some(s.lock().unwrap_or_else(|e| e.into_inner()).clone())
        })));
        let got: Mutex<Option<Waited>> = Mutex::new(None);
        let last: Mutex<Option<Cause>> = Mutex::new(None);
        let give_up = || {
            if self.conn.dead() || adm.cargo_dead(build.cargo_pid) {
                return true;
            }
            let found = if st.placement.released() != released {
                Some(Waited::Here)
            } else if st.placement.generation() != generation {
                Some(Waited::Again)
            } else {
                let route = self.route(unit).ok();
                match take(&route) {
                    Some((h, r, want)) => Some(Waited::Placed(Placement::Remote(h, r, want))),
                    None => match self.never_leaves(unit, route.as_ref()) {
                        Some(why) => {
                            st.placement.stayed(why);
                            Some(Waited::Here)
                        }
                        None => {
                            let cause = self.wait_cause(route.as_ref());
                            let mut l = last.lock().unwrap_or_else(|e| e.into_inner());
                            if l.as_ref() != Some(&cause) {
                                st.placement.wait_cause(id, &cause);
                                *shown.lock().unwrap_or_else(|e| e.into_inner()) =
                                    WaitState::RuleWait {
                                        machines: machines.clone(),
                                        why: if cause.alerts() {
                                            cause.said_of_it(&machines)
                                        } else {
                                            String::new()
                                        },
                                    };
                                self.tell_wait(&machines, &cause);
                                *l = Some(cause);
                            }
                            None
                        }
                    },
                }
            };
            if let Some(f) = found {
                *got.lock().unwrap_or_else(|e| e.into_inner()) = Some(f);
                return true;
            }
            st.opts.hooks.count("capacity_wait");
            st.peers.on_capacity(waker.clone());
            false
        };
        let r = if self.conn.drainable(true) {
            ticket.wait_until(&give_up, None)
        } else {
            Err(Gone::GaveUp)
        };
        st.placement.wait_end(id);
        self.conn.on_dead(None);
        self.conn.wait_on(None);
        self.conn.waiting(false);
        let alive = self.conn.drainable(false) && !self.conn.dead();
        let got = got.into_inner().unwrap_or_else(|e| e.into_inner());
        Ok(match (r, got) {
            (_, Some(w)) if alive => w,
            _ => {
                if alive && adm.cargo_dead(build.cargo_pid) {
                    self.cargo_gone();
                }
                Waited::Placed(Placement::Gone)
            }
        })
    }

    /// Under a rule that keeps this machine free: where `unit` (leader of `flight`, queued
    /// `queued` already) goes, waiting for a chosen machine; here at once if it can't leave
    /// this machine or once released. `None` with no such rule.
    pub(super) fn under_rule(
        &self,
        unit: &Unit,
        flight: &Arc<Flight>,
        queued: Duration,
    ) -> io::Result<Option<Placement>> {
        if !self.admit.rules.wait {
            return Ok(None);
        }
        Ok(Some(match self.wait_for_chosen(unit)? {
            Waited::Placed(p) => p,
            Waited::Again => Placement::Again,
            Waited::Here => {
                match self.slot_or::<()>(Some(flight), self.critical(), None, Some(queued))? {
                    Taken::Slot(g) => Placement::Local(g),
                    Taken::Alt((), _) | Taken::Gone => Placement::Gone,
                }
            }
        }))
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::daemon::conn::Conn;
    use crate::daemon::server::Options;
    use crate::daemon::state::State;
    use crate::placement::rule::{Choice, Scope};
    use crate::sys::net::UnixStream;
    use std::path::PathBuf;

    /// Rules that changed after the request read them, before it began to wait for a chosen
    /// machine: the unit is placed again under the new ones, not left waiting under the old.
    #[test]
    fn a_rule_change_before_the_wait_places_again() {
        let td = tempfile::tempdir().unwrap();
        let paths = crate::test_util::state_paths(td.path());
        std::fs::create_dir_all(&paths.dir).unwrap();
        let opts = Options::for_paths(&paths);
        let st = State::new(&paths, crate::config::Config::default(), opts);
        let (ours, _theirs) = UnixStream::pair().unwrap();
        let reader = ours.try_clone().unwrap();
        let hour = Duration::from_secs(3600);
        let conn = Conn::new(ours, reader, hour, hour).unwrap();
        let mut h = Handler::new(&st, conn, None);
        h.admit.rules_at = st.placement.generation();
        let argv = crate::test_util::os(&["--crate-name", "x", "--crate-type", "lib", "x.rs"]);
        let args = crate::args::parse(&argv, td.path()).unwrap();
        let roots = crate::key::Roots::of(&args, &[]);
        let unit = Unit {
            args,
            tools: vec![PathBuf::from("rustc")],
            env: Vec::new(),
            roots,
            prekey: [0; 32],
            tc: Arc::new(crate::toolchain::Toolchain {
                fingerprint: [1; 32],
                cross_base: [0; 32],
                link_tools: [0; 32],
                host: "aarch64-apple-darwin".into(),
                release: "1.100.1".into(),
                commit: "c".into(),
                sysroot: PathBuf::from("/sysroot"),
            }),
        };
        let _ =
            (st.placement).change(|b, now| b.set(&Scope::Machine, Choice::Here, None, false, now));
        assert!(matches!(h.wait_for_chosen(&unit).unwrap(), Waited::Again));
    }
}
