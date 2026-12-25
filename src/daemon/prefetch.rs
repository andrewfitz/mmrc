//! Sending inputs ahead: as units compile here, their rmeta (as soon as rustc wrote it) and,
//! once they finish, their rlib (for a peer that links units of the build) go to the peers
//! already working in the same build, so a job sent there next finds them in the peer's
//! store. Only to peers that take jobs now, over ways that are neither metered nor degraded, one
//! push at a time per peer over one session that stays open while pushes follow, and only while
//! no job's inputs wait for the same uplink; what waited [`WAITS_MOST`] is dropped: a job that
//! needs it by then brings it. The peer is offered the blobs and takes only those it lacks.

use crate::Digest;
use crate::key::Roots;
use crate::remote::peers::{Ahead, PeerHandle};
use crate::store::{Entry, Store};
use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

/// A peer counts as working in a build for this long after its last job of it.
pub const WORKING_FOR: Duration = Duration::from_secs(600);

/// A peer waits this long beyond its silence limit for the next offer of a push.
pub const YIELD_MOST: Duration = Duration::from_secs(30);

/// What waits to be sent ahead is dropped after this long: the units that read it were placed by
/// then, or wait for something else.
pub const WAITS_MOST: Duration = Duration::from_secs(60);

/// How often a peer that takes no job now is looked at again while something waits for it.
const LOOK: Duration = Duration::from_millis(500);

/// Most blobs handed to one push, so that what waits behind them is looked at again.
const PUSH_BLOBS: usize = 64;

/// A peer's push session stays open this long after its last push, for the next.
pub const PUSH_LINGER: Duration = Duration::from_secs(10);

/// Blobs to push to one peer, from `store` or from files.
struct Batch {
    /// The build they are of, and when they were queued ([`stale`]).
    build: Build,
    queued: Instant,
    store: Arc<Store>,
    blobs: Vec<Ahead>,
}

/// One peer working in a build.
struct Working {
    peer: PeerHandle,
    /// A unit of the build that links went there.
    links: bool,
    last: Instant,
}

/// A build: its cargo's pid and when that process started (`None` once it is gone). A peer
/// counts for [`WORKING_FOR`], and the OS may give the pid to another cargo by then.
type Build = (u32, Option<u64>);

fn build_of(cargo_pid: u32) -> Build {
    let started = crate::daemon::procwatch::start_time(cargo_pid as crate::sys::Pid);
    (cargo_pid, started)
}

/// Whether a batch of `build` that waited `waited` for its turn is not worth sending any more:
/// it waited [`WAITS_MOST`], or its build is over.
fn stale(build: Build, waited: Duration) -> bool {
    waited >= WAITS_MOST || (build.0 != 0 && (build.1.is_none() || build_of(build.0) != build))
}

/// The peers working in each build (named by its cargo's pid), and the queue of each peer's
/// pusher: one thread per peer, while it has pushes to make.
#[derive(Default)]
pub struct Prefetch {
    builds: Mutex<HashMap<Build, Vec<Working>>>,
    pushing: Arc<Queues>,
}

/// Each peer's pusher's queue, by the peer's host.
type Queues = Mutex<HashMap<String, mpsc::Sender<Batch>>>;

impl std::fmt::Debug for Prefetch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Prefetch")
    }
}

/// Whether a unit with `args` sent to a peer makes it worth sending that peer the build's
/// rlibs: it links an executable or a test. A build script or a proc macro links only its own
/// few build dependencies.
pub fn links_for_ahead(args: &crate::args::RustcArgs) -> bool {
    args.links_executable()
        && !args.is_build_script()
        && !args
            .crate_types
            .contains(&crate::args::CrateType::ProcMacro)
}

/// Whether other units of a build read the outputs of one with `args`: not a test's, nor a
/// program's.
pub fn feeds_others(args: &crate::args::RustcArgs) -> bool {
    use crate::args::CrateType;
    !args.test && (args.crate_types.iter()).any(|t| !matches!(t, CrateType::Bin))
}

/// The blobs of `entry` worth sending ahead to a peer: its rmeta outputs, and its rlib ones
/// when the peer `links`.
pub fn ahead_of(entry: &Entry, links: bool) -> Vec<(Digest, u64)> {
    let mut v: Vec<(Digest, u64)> = Vec::new();
    for o in &entry.outputs {
        let wanted = o.path.ends_with(".rmeta") || (links && o.path.ends_with(".rlib"));
        if wanted && !v.iter().any(|(d, _)| *d == o.digest) {
            v.push((o.digest, o.size));
        }
    }
    v
}

impl Prefetch {
    /// A job of build `build` went to `peer`; `links`: the unit links.
    pub fn working(&self, build: u32, peer: &PeerHandle, links: bool) {
        let build = build_of(build);
        let mut g = self.builds.lock().unwrap_or_else(|p| p.into_inner());
        let now = Instant::now();
        for list in g.values_mut() {
            list.retain(|w| now.duration_since(w.last) < WORKING_FOR);
        }
        g.retain(|_, list| !list.is_empty());
        let list = g.entry(build).or_default();
        match list.iter_mut().find(|w| w.peer.host() == peer.host()) {
            Some(w) => {
                w.last = now;
                w.links |= links;
            }
            None => list.push(Working {
                peer: peer.clone(),
                links,
                last: now,
            }),
        }
    }

    /// The peers working in build `build` now, each with whether it links units of it.
    fn working_in(&self, build: Build) -> Vec<(PeerHandle, bool)> {
        let g = self.builds.lock().unwrap_or_else(|p| p.into_inner());
        let now = Instant::now();
        (g.get(&build).into_iter().flatten())
            .filter(|w| now.duration_since(w.last) < WORKING_FOR)
            .map(|w| (w.peer.clone(), w.links))
            .collect()
    }

    /// A unit of build `build` compiling here wrote its rmeta at `rmeta` (rustc's artifact
    /// line): push it to the peers working in the build ([`Ahead::File`], hashed as it goes).
    pub fn rmeta_written(&self, build: u32, store: &Arc<Store>, rmeta: &Path) {
        let build = build_of(build);
        for (peer, _) in self.working_in(build) {
            if peer.speculation_allowed() {
                let rmeta = Ahead::File(rmeta.to_path_buf());
                self.push(&peer, build, store, vec![rmeta]);
            }
        }
    }

    /// A unit of build `build` finished here, stored in `store` under `key` (its output paths
    /// under `roots`): push its blobs to the peers working in the build.
    pub fn finished(&self, build: u32, store: &Arc<Store>, key: &Digest, roots: &Roots) {
        let build = build_of(build);
        let peers = self.working_in(build);
        if peers.is_empty() {
            return;
        }
        let Some(entry) = store.get(key) else {
            return;
        };
        for (peer, links) in peers {
            let blobs = ahead_of(&entry, links);
            if blobs.is_empty() || !peer.speculation_allowed() {
                continue;
            }
            let path = |d: &Digest| {
                let o = entry.outputs.iter().find(|o| o.digest == *d)?;
                Some(roots.resolve(&o.path)?.to_str()?.to_string())
            };
            let blobs = (blobs.into_iter()).map(|(d, size)| Ahead::Blob(d, size, path(&d)));
            self.push(&peer, build, store, blobs.collect());
        }
    }

    /// Queue `blobs` of `build` for `peer`'s pusher, starting it if it is not running.
    fn push(&self, peer: &PeerHandle, build: Build, store: &Arc<Store>, mut blobs: Vec<Ahead>) {
        // Its rmeta went as it was written.
        let holds = peer.holds();
        blobs.retain(|b| !matches!(b, Ahead::Blob(d, ..) if holds.has(d)));
        if blobs.is_empty() {
            return;
        }
        let mut g = self.pushing.lock().unwrap_or_else(|p| p.into_inner());
        let mut batch = Batch {
            build,
            queued: Instant::now(),
            store: store.clone(),
            blobs,
        };
        if let Some(tx) = g.get(peer.host()) {
            match tx.send(batch) {
                Ok(()) => return,
                Err(mpsc::SendError(b)) => batch = b,
            }
        }
        let (tx, rx) = mpsc::channel();
        let _ = tx.send(batch);
        let (me, queues) = (peer.clone(), self.pushing.clone());
        let started = std::thread::Builder::new()
            .name("mmrc-push".into())
            .spawn(move || pusher(&me, &rx, &queues));
        if started.is_ok() {
            g.insert(peer.host().to_string(), tx);
        }
    }
}

/// Take the next push out of `waiting` (not empty): the blobs of the first batch and of those
/// behind it from the same store, about [`PUSH_BLOBS`], files first: an rlib goes against the
/// rmeta that went before it.
fn next_push(waiting: &mut VecDeque<Batch>) -> (Arc<Store>, Vec<Ahead>) {
    let store = waiting[0].store.clone();
    let mut blobs: Vec<Ahead> = Vec::new();
    while blobs.len() < PUSH_BLOBS
        && (waiting.front()).is_some_and(|b| Arc::ptr_eq(&b.store, &store))
        && let Some(b) = waiting.pop_front()
    {
        blobs.extend(b.blobs);
    }
    blobs.sort_by_key(|b| matches!(b, Ahead::Blob(..)));
    (store, blobs)
}

/// `peer`'s pusher: push the batches from `rx` over one session, until none came for
/// [`PUSH_LINGER`]; then leave `queues` and end the session.
fn pusher(peer: &PeerHandle, rx: &mpsc::Receiver<Batch>, queues: &Queues) {
    let mut session = None;
    let mut waiting: VecDeque<Batch> = VecDeque::new();
    loop {
        if waiting.is_empty() {
            match rx.recv_timeout(PUSH_LINGER) {
                Ok(b) => waiting.push_back(b),
                Err(_) => {
                    let mut g = queues.lock().unwrap_or_else(|p| p.into_inner());
                    match rx.try_recv() {
                        Ok(b) => waiting.push_back(b),
                        Err(_) => {
                            g.remove(peer.host());
                            break;
                        }
                    }
                }
            }
        }
        waiting.extend(rx.try_iter());
        waiting.retain(|b| !stale(b.build, b.queued.elapsed()));
        if waiting.is_empty() {
            continue;
        }
        if peer.live_slots() == 0 {
            std::thread::sleep(LOOK);
            continue;
        }
        let most = WAITS_MOST.saturating_sub(waiting[0].queued.elapsed());
        let (store, blobs) = next_push(&mut waiting);
        // A session kept open from an earlier push that fails is replaced once.
        let reused = session.is_some();
        let mut res = peer.push_on(&mut session, &blobs, &store, most);
        if res.is_err() && reused {
            res = peer.push_on(&mut session, &blobs, &store, most);
        }
        match res {
            Ok(n) => {
                let (sent, read) = peer.holds().ahead_used();
                tracing::debug!(
                    "sent {n} bytes ahead to {}; jobs there read {read} of {sent} so far",
                    peer.host()
                );
            }
            Err(e) => tracing::debug!("sending ahead to {}: {e}", peer.host()),
        }
    }
    peer.end_push(session);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::depinfo::DepInfo;
    use crate::store::OutputRef;
    use std::path::Path;

    fn out(path: &str, d: u8, size: u64) -> OutputRef {
        OutputRef {
            path: path.into(),
            digest: [d; 32],
            exec: false,
            size,
        }
    }

    /// The rmeta goes ahead; the rlib only to a peer that links units of the build.
    #[test]
    fn rmeta_ahead_rlib_only_where_it_links() {
        let entry = Entry {
            outputs: vec![
                out("@MMRC_TARGET@/debug/deps/libx-1.rmeta", 1, 10),
                out("@MMRC_TARGET@/debug/deps/libx-1.rlib", 2, 20),
                out("@MMRC_TARGET@/debug/deps/x-1.d", 3, 5),
            ],
            stdout: vec![],
            stderr: vec![],
            manifest: DepInfo::default(),
            dir_bound: false,
            compile_ms: 1,
            prekey: None,
            unit: None,
            remote: false,
        };
        assert_eq!(ahead_of(&entry, false), vec![([1; 32], 10)]);
        assert_eq!(ahead_of(&entry, true), vec![([1; 32], 10), ([2; 32], 20)]);
    }

    /// What waits to be sent is dropped once its build is over, or once it waited too long.
    #[test]
    fn what_waits_for_an_ended_build_is_dropped() {
        let running = build_of(std::process::id());
        assert!(!stale(running, Duration::ZERO));
        assert!(stale(running, WAITS_MOST));
        let other = (running.0, running.1.map(|start| start + 1));
        assert!(stale(other, Duration::ZERO), "its pid is another's now");
        assert!(stale((running.0, None), Duration::ZERO), "gone when queued");
        assert!(!stale((0, None), Duration::ZERO), "a build not known");
    }

    /// One push takes what waits from one store, the files before the blobs.
    #[test]
    fn a_push_takes_what_waits_from_one_store() {
        let td = tempfile::tempdir().unwrap();
        let store = |n: &str| Arc::new(Store::open(&td.path().join(n), u64::MAX).unwrap());
        let (a, b) = (store("a"), store("b"));
        let batch = |store: &Arc<Store>, blobs: Vec<Ahead>| Batch {
            build: (0, None),
            queued: Instant::now(),
            store: store.clone(),
            blobs,
        };
        let blob = |n: u8| Ahead::Blob([n; 32], 1, None);
        let file = |n: &str| Ahead::File(n.into());
        let mut waiting = VecDeque::from([
            batch(&a, vec![blob(1)]),
            batch(&a, vec![file("x")]),
            batch(&b, vec![blob(2)]),
            batch(&a, vec![blob(3)]),
        ]);
        let (from, blobs) = next_push(&mut waiting);
        assert!(Arc::ptr_eq(&from, &a));
        assert_eq!(blobs, vec![file("x"), blob(1)]);
        let (from, blobs) = next_push(&mut waiting);
        assert!(Arc::ptr_eq(&from, &b));
        assert_eq!(blobs, vec![blob(2)]);
        assert_eq!(waiting.len(), 1);
        let many: Vec<Ahead> = (0..100).map(blob).collect();
        waiting.push_back(batch(&a, many));
        waiting.push_back(batch(&a, vec![blob(200)]));
        assert_eq!(next_push(&mut waiting).1.len(), 101);
        assert_eq!(waiting.len(), 1, "enough for one push");
    }

    /// A build script or proc macro sent to a peer does not make the build's rlibs go there; a
    /// bin or a test does, and a lib does not.
    #[test]
    fn build_scripts_do_not_pull_rlibs_ahead() {
        let a = |v: &[&str]| match crate::args::parse(&crate::test_util::os(v), Path::new("/w")) {
            crate::args::Parsed::Args(a) => a,
            other => panic!("{other:?}"),
        };
        let link = ["--emit=dep-info,link"];
        let with = |name: &str, ty: &str| {
            a(&[
                &["src/x.rs", "--crate-name", name, "--crate-type", ty][..],
                &link,
            ]
            .concat())
        };
        assert!(!links_for_ahead(&with("build_script_build", "bin")));
        assert!(links_for_ahead(&with("app", "bin")));
        assert!(!links_for_ahead(&with("derive", "proc-macro")));
        assert!(!links_for_ahead(&with("lib", "lib")));
        assert!(feeds_others(&with("lib", "lib")));
        assert!(feeds_others(&with("derive", "proc-macro")));
        assert!(!feeds_others(&with("app", "bin")));
        assert!(links_for_ahead(&a(&[
            "src/x.rs",
            "--crate-name",
            "t",
            "--test"
        ])));
    }
}
