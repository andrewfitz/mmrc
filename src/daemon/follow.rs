//! A request that follows an identical in-flight compile: verified against the leader's view,
//! then given the leader's outputs (or told to run rustc itself).
//!
//! When its leader goes away or is demoted, the follower joins again: the first
//! to do so leads a new flight (boosted: it waited already), the others follow that one. A
//! follower already given the old leader's rmeta stays with the new flight only if its rmeta
//! is the same, byte for byte; otherwise it reruns. Reruns take a slot of the machine's pool
//! and its jobserver.
//!
//! When the leader compiles other sources than the follower's (one was edited meanwhile, say),
//! a follower given nothing yet asks again for the unit as it is now: one leads its compile,
//! the others follow, and it is stored.

use crate::Digest;
use crate::daemon::flight::{Event, Flight, Next, Outcome, Role};
use crate::daemon::handle::Handler;
use crate::daemon::ingest::{
    self, Unit, any_changed_since, clone_over, dep_info_path, extern_changed_since,
    resolve_manifest, restore_entry_except, rewrite, rmeta_path,
};
use crate::daemon::lead::Succession;
use crate::daemon::procwatch::StallCause;
use crate::key::{self, Roots};
use crate::protocol::{ServerMsg, is_artifact_line};
use crate::store::{self, Occurrence, Store};
use crate::sys::fs::OsStrExt;
use std::collections::HashSet;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;

/// What a follower keeps from one flight to the next when it joins again.
#[derive(Debug, Default)]
struct Carry {
    /// Artifact notifications relayed to the wrapper already (as this request's paths): never
    /// sent twice.
    printed: HashSet<(PathBuf, String)>,
    /// The digest of the rmeta this request was given (by an earlier flight, or this one).
    rmeta: Option<Digest>,
    /// How many of the flights it followed ended with their rustc crashed.
    crashes: u32,
}

/// A follower joins again after this many crashed flights ([`Outcome::Crashed`]); after one
/// more it reruns rustc itself: one re-elected leader tells a crash of one process from a
/// unit whose every compile crashes (an ICE), whose followers then each wait about twice the
/// compile, not once per follower ahead of them.
const CRASH_REJOINS: u32 = 1;

/// How often a follower asks again because its leader compiles other sources; then it reruns rustc itself, so a source
/// edited over and over doesn't keep a build waiting.
const REKEYS: u32 = 3;

/// How a follower's view of the unit compares with its leader's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum View {
    Same,
    /// An input changed since the leader started, or the full key differs.
    Other,
    /// The leader's view isn't known.
    Unknown,
}

/// What a follower has from the flight it follows now.
#[derive(Debug, Default)]
struct Seen {
    /// The leader's output so far (but the relayed rmeta notification), for the end.
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    /// This request's rmeta is this flight's.
    committed: bool,
}

/// How following one flight ended.
enum Followed {
    /// Answered (or the wrapper is gone).
    Done,
    /// The flight was abandoned (`None`) or its leader demoted (why): join again.
    Rejoin(Option<StallCause>),
    /// The leader compiles other sources: ask again for the unit as it is now.
    Rekey,
}

impl Handler<'_> {
    /// A follower reruns rustc itself, uncached, under a slot of the machine's pool and its
    /// jobserver; `flight` raises its ticket, as a follower has waited already.
    fn rerun(&mut self, flight: &Flight) -> anyhow::Result<Followed> {
        self.conn.wait_on(None);
        if !self.conn.drainable(false) {
            // Handed back by a drain: the wrapper resubmits.
            return Ok(Followed::Done);
        }
        self.state
            .stats
            .follower_reruns
            .fetch_add(1, Ordering::Relaxed);
        tracing::debug!(krate = %self.admit.krate, "follower: reruns uncached");
        self.run_without_cache(Some(flight))?;
        Ok(Followed::Done)
    }

    /// Does the leader's manifest give the same full key from this request's view (its own
    /// target dir, checkout and environment) as from the leader's?
    ///
    /// [`View::Other`] also if any input the leader's rustc read (its manifest files, the crate
    /// root, its externs) changed at or after the leader started: the leader's key was computed
    /// from the current contents, which rustc may not have seen.
    fn verify(&self, unit: &Unit, flight: &Flight) -> View {
        let Some(v) = flight.leader_view() else {
            return View::Unknown;
        };
        let lr = flight.leader_roots();
        let my = &unit.roots;
        let mut leader_inputs = resolve_manifest(&v.manifest, lr);
        leader_inputs.extend(unit.args.input.iter().map(|p| move_path(p, my, lr)));
        let leader_externs: Vec<PathBuf> = (unit.args.externs.iter())
            .filter_map(|e| e.path.as_ref())
            .map(|p| move_path(p, my, lr))
            .collect();
        let changed = (leader_inputs.iter())
            .find(|f| any_changed_since(std::slice::from_ref(f), &v.started))
            .or_else(|| (leader_externs.iter()).find(|f| extern_changed_since(f, &v.started)));
        if let Some(f) = changed {
            tracing::debug!(input = ?f, "follower: an input changed since the leader started");
            return View::Other;
        }
        let same = key::full_key(&unit.prekey, &v.manifest, &unit.env, &self.state.hc, my)
            .is_ok_and(|k| k == v.key);
        if !same {
            tracing::debug!(target_dir = ?my.target, "follower: its full key differs");
            return View::Other;
        }
        View::Same
    }

    /// The leader's result is not this request's (`view`): ask again for the unit as it is now
    /// ([`Followed::Rekey`]), unless an earlier flight's rmeta or output was relayed, or it asked
    /// [`REKEYS`] times; else rerun.
    fn not_ours(&mut self, flight: &Flight, view: View, carry: &Carry) -> anyhow::Result<Followed> {
        let given = carry.rmeta.is_some() || !carry.printed.is_empty();
        if view != View::Other || given || self.admit.rekeyed >= REKEYS {
            return self.rerun(flight);
        }
        self.admit.rekeyed += 1;
        Ok(Followed::Rekey)
    }

    /// Ask again for `unit`, whose sources aren't those the leader of `flight` compiles: a stored
    /// result, or the compile of the sources as they are now, led or followed.
    fn rekey(
        &mut self,
        unit: &Unit,
        flight: Arc<Flight>,
        store: &Arc<Store>,
    ) -> anyhow::Result<()> {
        self.conn.wait_on(None);
        if !self.conn.drainable(false) {
            // Handed back by a drain (the wrapper resubmits), or gone.
            return Ok(());
        }
        let Some(prekey) = self.prekey_now(unit) else {
            return self.rerun(&flight).map(drop);
        };
        (self.state.stats.follower_rekeys).fetch_add(1, Ordering::Relaxed);
        tracing::debug!(krate = %self.admit.krate, "follower: other sources; asks again");
        self.admit.left = Some(flight);
        let unit = Unit {
            prekey,
            ..unit.clone()
        };
        self.find_or_join(&unit, store, None)
    }

    /// Give this request the leader's rmeta. False if it can't be used here.
    fn take_rmeta(&self, unit: &Unit, flight: &Flight, leader_rmeta: &Path) -> bool {
        let Some(dst) = rmeta_path(&unit.args) else {
            return false;
        };
        if dst == leader_rmeta {
            return true;
        }
        let lr = flight.leader_roots();
        if *lr != unit.roots && ingest::scan(leader_rmeta, &ingest::needles(lr)) != Occurrence::None
        {
            // Embeds the leader's target dir or checkout: not this request's rmeta, and the
            // next requests of other roots don't follow such a compile.
            (self.state.class_notes).roots_bound(&unit.prekey, std::time::SystemTime::now());
            return false;
        }
        clone_over(leader_rmeta, &dst).is_ok()
    }

    /// Follow `flight`, the flight of `key`; if it is abandoned or demoted, join `key` again:
    /// lead its next flight (compiling into `store`), or follow that one. While it waits
    /// on a leader, notices say so.
    pub(super) fn follow(
        &mut self,
        unit: &Unit,
        flight: &Arc<Flight>,
        key: Digest,
        store: &Arc<Store>,
    ) -> anyhow::Result<()> {
        let r = self.follow_leader(unit, flight, key, store);
        self.conn.wait_on(None);
        r
    }

    fn follow_leader(
        &mut self,
        unit: &Unit,
        flight: &Arc<Flight>,
        key: Digest,
        store: &Arc<Store>,
    ) -> anyhow::Result<()> {
        let st = self.state;
        if self.conn.draining() {
            self.conn.give_back();
            return Ok(());
        }
        self.conn.send(&ServerMsg::Follow)?;
        st.stats.follows.fetch_add(1, Ordering::Relaxed);
        tracing::debug!(target_dir = ?unit.roots.target, "follower: follows");
        // Until it relays something, a drain hands this follower back.
        if !self.conn.drainable(true) {
            return Ok(());
        }
        // The time its leaders were queued while it followed them: its own queue time.
        let mut queued = self.admit.queued;
        let mut carry = Carry::default();
        let mut flight = flight.clone();
        loop {
            let clock = flight.leader_queued_for();
            let followed = self.follow_flight(unit, &flight, &mut carry)?;
            queued += flight.leader_queued_for().saturating_sub(clock);
            let after = match followed {
                Followed::Done => return Ok(()),
                Followed::Rejoin(why) => why,
                Followed::Rekey => {
                    self.admit.queued = queued;
                    return self.rekey(unit, flight, store);
                }
            };
            if self.conn.dead() {
                return Ok(());
            }
            let role = st.flights.join(key, unit.roots.clone());
            tracing::debug!(
                target_dir = ?unit.roots.target,
                leads = matches!(role, Role::Leader(_)),
                ?after,
                "follower: joined again"
            );
            match role {
                Role::Leader(lease) => {
                    // Leading, it must finish: a drain no longer hands it back. Gone, it is
                    // no re-election.
                    if !self.conn.drainable(false) {
                        return Ok(());
                    }
                    // It no longer follows the old leader: `status` and its notices say what it
                    // waits on from here (a slot, an owner), not that flight.
                    self.conn.wait_on(None);
                    st.stats.reelections.fetch_add(1, Ordering::Relaxed);
                    st.flights.reelected(&key, after);
                    // The new leader: it waited already, so its ticket goes first.
                    lease.flight().reelected();
                    let succession = Succession {
                        queued,
                        // Output relayed: compiled here, where the wrapper drops the artifact
                        // lines it printed.
                        relayed: !carry.printed.is_empty() || carry.rmeta.is_some(),
                    };
                    // Coordinated across machines again, unless output was relayed.
                    return self.coordinate(unit, store, lease, succession);
                }
                Role::Follower(next) => {
                    if self.goes_first() {
                        next.prefer();
                    }
                    flight = next;
                }
            }
        }
    }

    /// Follow one flight to its end.
    fn follow_flight(
        &mut self,
        unit: &Unit,
        flight: &Arc<Flight>,
        carry: &mut Carry,
    ) -> anyhow::Result<Followed> {
        let st = self.state;
        let (from, to) = (flight.leader_roots(), &unit.roots);
        let cwd = &unit.args.cwd;
        let mut cursor = flight.subscribe();
        // Everything but the forwarded rmeta notification waits for the outcome.
        let mut seen = Seen::default();
        // Waiting on the cursor has no poll interval: heartbeats keep the wrapper alive, and a
        // dead wrapper wakes it.
        let woken = flight.clone();
        self.conn.on_dead(Some(Arc::new(move || woken.wake())));
        self.conn.wait_on(Some(following(flight)));
        // Under admitted work's grant, a leader queued for a slot may wait on
        // the very token that work holds: never waited behind.
        let borrowed = self.admit.borrowed;
        let queued_ahead = || borrowed && flight.leader_is_queued();
        loop {
            self.conn.waiting(true);
            let next = cursor.wait(st.opts.stall, &|| self.conn.dead() || queued_ahead());
            self.conn.waiting(false);
            if next == Next::GaveUp {
                st.opts
                    .hooks
                    .fire(crate::daemon::hooks::HookPoint::FollowerGaveUp);
            }
            if self.conn.dead() {
                return Ok(Followed::Done);
            }
            let ev = match next {
                Next::Event(ev) => ev,
                // Its wrapper is not gone (just above, and a dead connection stays dead), so
                // it gave up as a borrowed follower of a queued leader. Not asked again: that
                // leader may have been admitted since, and this request must still be answered.
                Next::GaveUp => {
                    tracing::debug!(krate = %self.admit.krate, "borrowed follower: leader queued");
                    return self.rerun(flight);
                }
                Next::Stuck(code) => {
                    // The leader's handler is stuck after rustc exited (hung volume in ingest
                    // or the store): don't wait on it forever.
                    crate::log::limited("leader_stuck", |n| {
                        tracing::warn!(
                            "leader stuck after rustc exited; follower moves on{}",
                            crate::log::more(n)
                        )
                    });
                    if seen.committed && code == 0 && self.copy_from_leader(unit, flight) {
                        let compile_ms = flight.leader_compile_ms();
                        return self.deliver(unit, flight, 0, &seen, compile_ms);
                    }
                    return self.rerun(flight);
                }
            };
            match ev {
                // From here the cursor also watches the leader's progress.
                Event::LeaderExited(_) => {}
                // The leader's `.d` is in: a follower whose key differs compiles now.
                Event::Viewed => {
                    if seen.committed {
                        continue;
                    }
                    let view = self.verify(unit, flight);
                    if view != View::Same {
                        tracing::debug!(
                            target_dir = ?unit.roots.target,
                            "follower: its key differs from the leader's .d"
                        );
                        return self.not_ours(flight, view, carry);
                    }
                }
                Event::Stdout(b) => seen.stdout.extend_from_slice(&b),
                Event::Stderr(line) => {
                    let rmeta_line =
                        is_artifact_line(&line).is_some_and(|(_, emit)| emit == "metadata");
                    if seen.committed && rmeta_line {
                        // Relaying now: a drain lets this follower finish, and cargo goes on.
                        if !self.conn.drainable(false) {
                            return Ok(Followed::Done);
                        }
                        self.conn.wait_on(None);
                        let line = rewrite(&line, from, to);
                        // Relayed for an earlier flight already: the same artifact, not again.
                        let new = is_artifact_line(&line)
                            .is_none_or(|(p, e)| carry.printed.insert((cwd.join(p), e)));
                        if new {
                            self.conn.send(&ServerMsg::Stderr(line))?;
                        }
                    } else {
                        seen.stderr.extend_from_slice(&line);
                    }
                }
                Event::Rmeta(path) => {
                    let view = self.verify(unit, flight);
                    // This request's rustc could not write that one again, should the leader be
                    // lost: it comes with the rest, once the leader is done.
                    if view == View::Same
                        && flight.srcs() != Some(crate::key::srcs_of(&unit.args.argv))
                    {
                        continue;
                    }
                    // Hashed once per flight, by the first follower here.
                    let digest = flight.commit_rmeta(&path);
                    let ok = view == View::Same
                        && digest.is_some()
                        && match carry.rmeta {
                            // Given an earlier flight's rmeta: ours only if it is the same.
                            Some(mine) => digest == Some(mine),
                            None => self.take_rmeta(unit, flight, &path),
                        };
                    tracing::debug!(
                        target_dir = ?unit.roots.target,
                        ?view,
                        hashed = digest.is_some(),
                        ok,
                        "follower: the leader's rmeta"
                    );
                    if !ok {
                        return self.not_ours(flight, view, carry);
                    }
                    // From here on only an abandoned or demoted leader makes us move.
                    seen.committed = true;
                    carry.rmeta = digest;
                }
                Event::Finished(outcome) => {
                    tracing::debug!(target_dir = ?unit.roots.target, ?outcome, "follower: flight finished");
                    return self.finish_follow(unit, flight, outcome, carry, &seen);
                }
            }
        }
    }

    /// The flight ended with `outcome`: deliver it, rerun, or join again.
    fn finish_follow(
        &mut self,
        unit: &Unit,
        flight: &Flight,
        outcome: Outcome,
        carry: &mut Carry,
        seen: &Seen,
    ) -> anyhow::Result<Followed> {
        let committed = seen.committed;
        let given = carry.rmeta.filter(|_| committed);
        let (code, compile_ms) = match outcome {
            // Its leader went away or was demoted: join again.
            Outcome::Abandoned => return Ok(Followed::Rejoin(None)),
            // Its rustc crashed: join again once (it may have been that process alone), then
            // rerun rather than wait on one crashing leader after another.
            Outcome::Crashed { code } => {
                carry.crashes += 1;
                tracing::debug!(
                    krate = %self.admit.krate,
                    code,
                    crashes = carry.crashes,
                    "follower: the leader's rustc crashed"
                );
                if carry.crashes > CRASH_REJOINS {
                    return self.rerun(flight);
                }
                return Ok(Followed::Rejoin(None));
            }
            Outcome::Stalled(why) => return Ok(Followed::Rejoin(Some(why))),
            // Holding an earlier flight's rmeta, which this one never matched.
            _ if carry.rmeta.is_some() && !committed => return self.rerun(flight),
            // A stand-in for a peer that compiled and stored it.
            Outcome::Held { node } => return self.held(unit, flight, node),
            Outcome::Unstored { edited: true } if !committed => {
                return self.not_ours(flight, View::Other, carry);
            }
            Outcome::Unstored { .. } => {
                // Committed: our rmeta came from this compile, so its own outputs are the only
                // consistent ones (cargo rebuilds later if a source changed after the start).
                if !committed || !self.copy_from_leader(unit, flight) {
                    return self.rerun(flight);
                }
                (0, flight.leader_compile_ms())
            }
            Outcome::Failed { code } => {
                if let Some(r) = self.verify_uncommitted(unit, flight, carry, committed) {
                    return r;
                }
                (code, 0)
            }
            Outcome::Success { entry_key } => {
                if let Some(r) = self.verify_uncommitted(unit, flight, carry, committed) {
                    return r;
                }
                let Some(compile_ms) = self.restore_from_leader(unit, flight, &entry_key, given)
                else {
                    return self.rerun(flight);
                };
                (0, compile_ms)
            }
        };
        self.deliver(unit, flight, code, seen, compile_ms)
    }

    /// What becomes of a follower not `committed` whose view differs from the leader's at the
    /// end; `None`: the outcome is its own.
    fn verify_uncommitted(
        &mut self,
        unit: &Unit,
        flight: &Flight,
        carry: &Carry,
        committed: bool,
    ) -> Option<anyhow::Result<Followed>> {
        let view = if committed {
            View::Same
        } else {
            self.verify(unit, flight)
        };
        (view != View::Same).then(|| self.not_ours(flight, view, carry))
    }

    /// The flight was a stand-in for a requester on peer `node` that compiled the unit and
    /// stored it there: fetch it from that peer into this request's store, then restore it
    /// and deliver it like a hit (artifact lines relayed before are dropped by the wrapper's
    /// `Printed` set). A miss, or the peer gone, reruns here.
    fn held(
        &mut self,
        unit: &Unit,
        flight: &Flight,
        node: crate::remote::proto::NodeId,
    ) -> anyhow::Result<Followed> {
        let st = self.state;
        let Ok(store) = st.stores.store_for(unit.roots.target.as_deref()) else {
            return self.rerun(flight);
        };
        let peer = (st.stores.store_has_room(&store))
            .then(|| st.peers.connected().into_iter().find(|h| h.node() == node))
            .flatten();
        let fetched = peer.and_then(|peer| {
            self.conn.waiting(true);
            let r = crate::remote::peers::fetch(
                &peer,
                unit,
                &st.hc,
                &store,
                // Waited for all along, and compiling it here waits for a slot first.
                &|_, _| true,
            );
            self.conn.waiting(false);
            st.stores.after_store_write(&store);
            r.ok().flatten()
        });
        let Some((_, entry)) = fetched else {
            return self.rerun(flight);
        };
        if !self.conn.drainable(false) {
            // Handed back by a drain: the wrapper resubmits.
            return Ok(Followed::Done);
        }
        self.conn.wait_on(None);
        if !self.restore_and_replay(unit, &store, &entry, true)? {
            return self.rerun(flight);
        }
        Ok(Followed::Done)
    }

    /// Send the leader's buffered output (as this target dir and checkout see it) and
    /// `Done{code}`. A success saves `compile_ms`, its leader's compile on this machine's
    /// terms, less this request's wait ([`crate::daemon::saved::follower`]); a request handed
    /// back by a drain saves nothing here (the daemon it resubmits to counts it).
    fn deliver(
        &mut self,
        unit: &Unit,
        flight: &Flight,
        code: i32,
        seen: &Seen,
        compile_ms: u64,
    ) -> anyhow::Result<Followed> {
        if !self.conn.drainable(false) {
            // Handed back by a drain: the wrapper resubmits.
            return Ok(Followed::Done);
        }
        if code == 0 {
            let st = self.state;
            let saved = crate::daemon::saved::follower(compile_ms, self.since.elapsed());
            st.stats.cpu_ms_saved.fetch_add(saved, Ordering::Relaxed);
            st.saved.add(saved);
        }
        let (from, to) = (flight.leader_roots(), &unit.roots);
        self.conn
            .send_text(&rewrite(&seen.stdout, from, to), ServerMsg::Stdout)?;
        self.conn
            .send_text(&rewrite(&seen.stderr, from, to), ServerMsg::Stderr)?;
        self.conn.ended(if code == 0 {
            crate::farm::JobEnd::Shared
        } else {
            crate::farm::JobEnd::Failed
        });
        self.conn.send_final(&ServerMsg::Done { code })?;
        Ok(Followed::Done)
    }

    /// Restore the leader's stored entry for this request, keeping the rmeta it was already
    /// `given` (its digest), which must be the entry's: another compile of the unit may have
    /// been stored under the key since, and its other outputs don't fit this one's rmeta. Its
    /// compile time (ms, on this machine's terms), or `None` if it is unusable here.
    fn restore_from_leader(
        &self,
        unit: &Unit,
        flight: &Flight,
        entry_key: &crate::Digest,
        given: Option<Digest>,
    ) -> Option<u64> {
        let st = self.state;
        let view = flight.leader_view()?;
        let store = match st.stores.store_at(&view.store_root) {
            Ok(s) => s,
            Err(e) => {
                crate::log::limited("store_open", |n| {
                    tracing::error!("opening the leader's store: {e}{}", crate::log::more(n))
                });
                st.stats.store_errors.fetch_add(1, Ordering::Relaxed);
                return None;
            }
        };
        let entry = store.get(entry_key)?;
        if entry.dir_bound && *flight.leader_roots() != unit.roots {
            return None;
        }
        if given.is_some_and(|d| !entry.outputs.iter().any(|o| o.digest == d)) {
            tracing::debug!(krate = %self.admit.krate, "follower: another compile's result");
            return None;
        }
        if self.conn.dead() {
            return None;
        }
        let keep = given.and_then(|_| rmeta_path(&unit.args));
        let progress = || self.conn.progress();
        let restored = restore_entry_except(
            st,
            &store,
            &entry,
            &unit.args,
            &unit.roots,
            keep.as_deref(),
            &progress,
        );
        match restored {
            Ok(()) => {
                st.opts
                    .hooks
                    .fire(crate::daemon::hooks::HookPoint::FollowerRestored);
                Some(entry.compile_ms)
            }
            Err(e) => {
                crate::log::limited("restore", |n| {
                    tracing::warn!("restore for follower failed: {e:#}{}", crate::log::more(n))
                });
                None
            }
        }
    }
}

impl Handler<'_> {
    /// Copy the leader's outputs (expected outputs and debug objects, as stamped when its rustc
    /// exited) from its target dir, keeping the rmeta we already have. False, with nothing
    /// changed here, if an output is missing, embeds the leader's roots, or was rewritten
    /// since rustc exited (the leader's cargo may have moved on and rebuilt it) — before or
    /// during the copy — or if the leader's rmeta no longer matches ours byte for byte.
    fn copy_from_leader(&self, unit: &Unit, flight: &Flight) -> bool {
        // A long copy is legitimate work: keep the wrapper from falling back to its own rustc
        // while we are still writing its outputs.
        self.conn.waiting(true);
        let ok = self.copy_from_leader_inner(unit, flight);
        self.conn.waiting(false);
        ok
    }

    fn copy_from_leader_inner(&self, unit: &Unit, flight: &Flight) -> bool {
        let Some(stamps) = flight.leader_outputs() else {
            return false;
        };
        let lr = flight.leader_roots();
        let my = &unit.roots;
        let paths: Vec<PathBuf> = stamps.iter().map(|(p, _)| p.clone()).collect();
        let unchanged = || ingest::fingerprint(&paths) == stamps;
        if stamps.iter().any(|(_, st)| st.is_none()) || !unchanged() {
            return false;
        }
        let keep = rmeta_path(&unit.args);
        if let Some(k) = &keep {
            let src = move_path(k, my, lr);
            if src != *k
                && !matches!((std::fs::read(&src), std::fs::read(k)), (Ok(a), Ok(b)) if a == b)
            {
                return false;
            }
        }
        let dep_info = dep_info_path(&unit.args);
        let needles = if lr == my {
            Vec::new()
        } else {
            ingest::output_needles(&unit.args, lr)
        };
        // Stage everything under temp names; nothing lands unless the leader's outputs were
        // still unchanged after the copy.
        let mut staged: Vec<(PathBuf, PathBuf)> = Vec::new();
        let discard = |staged: &[(PathBuf, PathBuf)]| {
            for (tmp, _) in staged {
                let _ = std::fs::remove_file(tmp);
            }
        };
        for src in &paths {
            let dst = move_path(src, lr, my);
            if dst == *src || Some(&dst) == keep.as_ref() {
                continue;
            }
            let tmp = ingest::sibling_tmp(&dst);
            let ok = dst
                .parent()
                .is_none_or(|p| std::fs::create_dir_all(p).is_ok())
                && if Some(&dst) == dep_info.as_ref() {
                    std::fs::read(src)
                        .and_then(|text| ingest::rewrite_dep_info(&text, lr, my))
                        .and_then(|text| std::fs::write(&tmp, text))
                        .is_ok()
                } else {
                    // Same policy as ingest: debug-map references and link side files are
                    // fine, anything else naming the leader's target dir or checkout is not.
                    (needles.is_empty()
                        || crate::outputs::is_link_side_file(&unit.args, &dst)
                        || ingest::scan(src, &needles) != Occurrence::Bound)
                        && store::clone_file(src, &tmp).is_ok()
                };
            if !ok {
                let _ = std::fs::remove_file(&tmp);
                discard(&staged);
                return false;
            }
            staged.push((tmp, dst));
        }
        if !unchanged() {
            discard(&staged);
            return false;
        }
        for (i, (tmp, dst)) in staged.iter().enumerate() {
            if crate::sys::fs::rename(tmp, dst).is_err() {
                discard(&staged[i..]);
                return false;
            }
        }
        true
    }
}

/// A stand-in's leader, its peer's name unknown here: what notices call where it runs.
const ANOTHER_MACHINE: &str = "another machine";

/// What a follower's notices say: the leader's checkout (else its target dir; none
/// for a stand-in) and its rustc's CPU time so far. Holds the flight weakly; never blocks.
fn following(flight: &Arc<Flight>) -> crate::daemon::conn::WaitFn {
    let roots = flight.leader_roots();
    let leader_dir = roots
        .src
        .clone()
        .or_else(|| roots.target.clone())
        .unwrap_or_default();
    let flight = Arc::downgrade(flight);
    Arc::new(move || {
        let flight = flight.upgrade()?;
        // Leader liveness's last sample; a remote leader's rustc isn't sampled here.
        let p = flight.progress();
        // Its rustc exited (ingest follows): no longer watched, so no stall nor take-over to
        // tell, whatever was sampled last.
        let stalled = (!flight.leader_has_exited())
            .then(|| p.stalled_at(std::time::Instant::now()))
            .flatten();
        // A stop is always demoted; unmoved CPU is not once its unit's compiles kept stalling:
        // then no take-over is promised.
        let kept = !p.stopped && flight.no_cpu_stall_kept();
        // A remote leader: its peer. A stand-in's peer whose name isn't known here
        // yet (no welcome from it on our own session) is still not this machine.
        let leader_peer = flight
            .leader_peer()
            .or_else(|| flight.is_stand_in().then(|| ANOTHER_MACHINE.to_string()));
        Some(crate::notice::WaitState::Following {
            leader_dir: leader_dir.clone(),
            leader_peer,
            leader_cpu_secs: p.cpu_secs(),
            no_progress_secs: stalled.map(|(s, _)| s),
            demoted_in_secs: stalled.filter(|_| !kept).map(|(_, d)| d),
        })
    })
}

/// `p` (under roots `from`) as the same path under roots `to`.
fn move_path(p: &Path, from: &Roots, to: &Roots) -> PathBuf {
    let moved = rewrite(p.as_os_str().as_bytes(), from, to);
    PathBuf::from(OsStr::from_bytes(&moved))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::flight::{Flights, LeaderProgress};
    use crate::daemon::procwatch::StallCause;
    use crate::notice::WaitState;
    use std::time::{Duration, Instant};

    /// The leader's flight of `key` in `flights`.
    fn lead(flights: &Flights, key: Digest) -> crate::daemon::flight::FlightLease {
        match flights.join(key, crate::key::Roots::default()) {
            Role::Leader(l) => l,
            Role::Follower(_) => panic!("expected a leader"),
        }
    }

    /// (no progress, take-over in) as a follower's notice says it.
    fn said(flight: &Arc<Flight>) -> (Option<u32>, Option<u32>) {
        match following(flight)() {
            Some(WaitState::Following {
                no_progress_secs,
                demoted_in_secs,
                ..
            }) => (no_progress_secs, demoted_in_secs),
            other => panic!("{other:?}"),
        }
    }

    /// A no-CPU stall that will not be demoted (its unit was re-elected
    /// `REELECT_MAX` times after one) promises no take-over, never "in 0 s" forever; a stop
    /// always is demoted, and says when.
    #[test]
    fn stalled_leader_notice_promises_take_over_only_when_due() {
        let flights = Flights::new();
        let key = [9u8; 32];
        let stalled = |stopped: bool| {
            let now = Instant::now();
            LeaderProgress {
                cpu_ns: 0,
                stalled_since: Some(now - Duration::from_secs(40)),
                demoted_at: Some(now + Duration::from_secs(80)),
                stopped,
            }
        };
        let l = lead(&flights, key);
        l.flight().set_progress(stalled(false));
        let (np, d) = said(l.flight());
        assert_eq!(np, Some(40));
        assert!(d.is_some_and(|d| (79..=80).contains(&d)), "{d:?}");
        for _ in 0..crate::daemon::flight::REELECT_MAX {
            flights.reelected(&key, Some(StallCause::NoCpu));
        }
        assert_eq!(said(l.flight()), (Some(40), None), "kept leading");
        l.flight().set_progress(stalled(true));
        let (_, d) = said(l.flight());
        assert!(d.is_some(), "a stop is demoted whatever the count");
        drop(l);
    }

    /// A local follower of a peer's stand-in flight (joined with no roots,
    /// its peer's host not known yet) is never told the compile runs on this machine, nor
    /// names an empty leader dir.
    #[test]
    fn stand_in_notice_names_no_dir_and_not_this_machine() {
        let flights = Flights::new();
        let l = lead(&flights, [7u8; 32]);
        l.flight().set_stand_in(None);
        let state = following(l.flight())().unwrap();
        let line = crate::notice::render(&crate::notice::Notice {
            krate: "x".into(),
            waited_secs: 5,
            state,
            closing: false,
        });
        assert_eq!(
            line,
            "mmrc: x: waiting 5 s for an identical compile on another machine. Nothing to do. \
             This build continues with the shared result. Do not cancel it"
        );
        // Its host known: named.
        l.flight().set_stand_in(Some("build-box"));
        match following(l.flight())() {
            Some(WaitState::Following { leader_peer, .. }) => {
                assert_eq!(leader_peer.as_deref(), Some("build-box"))
            }
            other => panic!("{other:?}"),
        }
        drop(l);
    }

    /// Once the leader's rustc exited (its `Exit`; ingest follows), its watch is over and
    /// nothing demotes it: a stall seen before is no longer told, nor a take-over.
    #[test]
    fn exited_leader_notice_tells_no_stall() {
        let flights = Flights::new();
        let l = lead(&flights, [8u8; 32]);
        let now = Instant::now();
        l.flight().set_progress(LeaderProgress {
            cpu_ns: 0,
            stalled_since: Some(now - Duration::from_secs(40)),
            demoted_at: Some(now + Duration::from_secs(80)),
            stopped: false,
        });
        assert_eq!(said(l.flight()).0, Some(40));
        l.flight().leader_exited(0);
        assert_eq!(said(l.flight()), (None, None));
        drop(l);
    }
}
