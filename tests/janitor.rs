//! The target-dir janitor, eviction that measures what it frees, emergency
//! mode, and the blob scrubber, against daemons the tests start (`MMRC_TEST_FREE_BYTES`
//! names a file holding the free space every volume reports) building copies of
//! `tests/fixtures/ws` with real cargo. Every target dir, checkout and state dir is in a temp
//! dir.

use crate::common;

use common::harness::*;
use mmrc::daemon::janitor::{TargetRecord, janitor_free};
use mmrc::daemon::server::JANITOR_FREE;
use mmrc::protocol::{Control, ControlReply, control};
use mmrc::store::volume_bytes;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const GIB: u64 = 1 << 30;

/// A daemon whose volumes report the free space in `free` (a file), and a checkout.
struct Rig {
    d: Daemon,
    free: PathBuf,
    ws: PathBuf,
    /// Dropped last: the daemon has ended when its dir goes.
    w: World,
}

impl Rig {
    /// Free space reported as plenty, then `extra` in the daemon's environment; `config` is
    /// its config file's text.
    fn start(config: &str, extra: &[(&str, &str)]) -> Rig {
        let w = World::new();
        let dir = w.rf_dir("rf");
        let free = w.root.join("free-bytes");
        std::fs::write(&free, (1u64 << 50).to_string()).unwrap();
        let config_file = w.root.join("config.toml");
        std::fs::write(&config_file, config).unwrap();
        let mut env: Vec<(&str, &OsStr)> = vec![
            ("MMRC_TEST_FREE_BYTES", free.as_os_str()),
            ("MMRC_CONFIG", config_file.as_os_str()),
        ];
        env.extend(extra.iter().map(|(k, v)| (*k, OsStr::new(*v))));
        let d = start_daemon_with(Path::new(BIN), &dir, &dir.join("daemon.sock"), &dir, &env);
        let ws = w.checkout("ws");
        Rig { w, d, free, ws }
    }

    /// Stop the daemon, say the target dir `t` was last used two hours ago (its record and its
    /// dirs' times), and start another with `extra` in its environment.
    fn restart_with_unused(&mut self, t: &Path, extra: &[(&str, &str)]) {
        self.d.stop();
        let dir = self.d.dir.clone();
        // The daemon's file: a format byte, whether it was saved at exit, the records.
        let file = dir.join("targets");
        let b = std::fs::read(&file).unwrap();
        let (clean, mut records): (bool, Vec<TargetRecord>) =
            postcard::from_bytes(&b[1..]).unwrap();
        assert!(clean);
        let r = records.iter_mut().find(|r| r.dir == t).expect("a record");
        r.last_used -= Duration::from_secs(7200);
        age_tree(t, Duration::from_secs(7200));
        std::fs::write(
            &file,
            postcard::to_extend(&(clean, records), vec![b[0]]).unwrap(),
        )
        .unwrap();
        let config = self.w.root.join("config.toml");
        let mut env: Vec<(&str, &OsStr)> = vec![
            ("MMRC_TEST_FREE_BYTES", self.free.as_os_str()),
            ("MMRC_CONFIG", config.as_os_str()),
        ];
        env.extend(extra.iter().map(|(k, v)| (*k, OsStr::new(*v))));
        self.d = start_daemon_with(Path::new(BIN), &dir, &dir.join("daemon.sock"), &dir, &env);
    }

    fn set_free(&self, bytes: u64) {
        std::fs::write(&self.free, bytes.to_string()).unwrap();
    }

    /// The janitor's threshold on the test volume.
    fn janitor_free(&self) -> u64 {
        janitor_free(JANITOR_FREE, volume_bytes(&self.w.root))
    }

    /// `cargo build -p app` in `ws` into `target`, through the daemon.
    fn build_in(&self, ws: &Path, target: &Path) {
        ok(
            &mut cargo(ws, target, &self.d.dir, &["build", "-p", "app"]),
            "build",
        );
    }

    fn build(&self, target: &Path) {
        self.build_in(&self.ws, target);
    }

    /// One eviction pass over every open store (as `mmrc clean` asks for one), and so one
    /// janitor pass after it; returns once they are done.
    fn evict(&self) {
        let reply = control(&self.d.socket(), Control::Recount, DAEMON_PATIENCE).unwrap();
        assert!(matches!(reply, ControlReply::Done), "{reply:?}");
    }

    fn stat(&self, name: &str) -> u64 {
        n(&self.d.stats(), name)
    }

    /// The daemon's output and its log files.
    fn log(&self) -> String {
        let mut all = self.d.log();
        for e in std::fs::read_dir(self.d.dir.join("logs"))
            .into_iter()
            .flatten()
            .flatten()
        {
            all.push_str(&std::fs::read_to_string(e.path()).unwrap_or_default());
        }
        all
    }

    /// The janitor's events, one JSON object per line.
    fn events(&self) -> Vec<serde_json::Value> {
        let text = match std::fs::read_to_string(self.d.dir.join("janitor.jsonl")) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            r => r.unwrap(),
        };
        text.lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }
}

/// Hold an exclusive lock on `p` (`flock`, `LockFileEx`), as a building cargo does.
fn hold(p: &Path) -> std::fs::File {
    let f = std::fs::File::options().read(true).open(p).unwrap();
    mmrc::sys::flock(&f, mmrc::sys::LOCK_EX).unwrap();
    f
}

/// The app binary a build of the fixture leaves in `target`.
fn app_in(target: &Path) -> PathBuf {
    target.join("debug").join(mmrc::sys::fs::exe_name("app"))
}

#[test]
fn janitor_reclaims_idle_unlocked_target() {
    let r = Rig::start("", &[("MMRC_TEST_TARGET_IDLE_MS", "1000")]);
    let (a, b) = (r.w.target("a"), r.w.target("b"));
    r.build(&a);
    r.build(&b);
    std::thread::sleep(Duration::from_secs(2));
    r.set_free(r.janitor_free() - GIB);
    r.evict();
    assert!(!a.exists(), "idle target dir a survived\n{}", r.log());
    assert!(!b.exists(), "idle target dir b survived\n{}", r.log());
    assert_eq!(r.stat("janitor_reclaimed_dirs"), 2);
    assert!(r.stat("janitor_reclaimed_bytes") > 0);
    let events = r.events();
    assert_eq!(events.len(), 2, "{events:?}");
    for e in &events {
        assert_eq!(e["why"], "idle", "{e}");
        assert!(e["bytes"].as_u64().unwrap() > 0, "{e}");
    }
    assert!(
        r.ws.join("Cargo.toml").is_file(),
        "the checkout was touched"
    );
    // The trash goes in the background; nothing else under the targets' parent.
    let parent = a.parent().unwrap();
    let deadline = Instant::now() + DAEMON_PATIENCE;
    while std::fs::read_dir(parent).unwrap().next().is_some() {
        assert!(Instant::now() < deadline, "trash never deleted");
        std::thread::sleep(Duration::from_millis(50));
    }
    // A target dir reclaimed is simply built again.
    r.build(&a);
    assert_eq!(run_bin(&a, "app"), APP_OUTPUT_V1);
}

#[test]
fn janitor_skips_target_with_held_cargo_lock() {
    let r = Rig::start("", &[("MMRC_TEST_TARGET_IDLE_MS", "1000")]);
    let (a, b) = (r.w.target("a"), r.w.target("b"));
    r.build(&a);
    r.build(&b);
    std::thread::sleep(Duration::from_secs(2));
    let held = hold(&a.join("debug/.cargo-lock"));
    r.set_free(r.janitor_free() - GIB);
    r.evict();
    assert!(app_in(&a).is_file(), "a locked target dir was touched");
    assert!(!b.exists(), "the unlocked one survived\n{}", r.log());
    assert_eq!(r.stat("janitor_reclaimed_dirs"), 1);
    // Unlocked, not just closed: a child another test thread forks now holds it open too.
    mmrc::sys::flock(&held, mmrc::sys::LOCK_UN).unwrap();
    drop(held);
    r.evict();
    assert!(!a.exists(), "reclaimed once released");
    assert_eq!(r.stat("janitor_reclaimed_dirs"), 2);
}

/// A removed worktree's target dir goes ("worktree gone") once idle (d): while it was used
/// recently it stays, gone checkout or not.
#[test]
fn janitor_reclaims_removed_worktree_target() {
    let idle = [("MMRC_TEST_TARGET_IDLE_MS", "3600000")];
    let mut r = Rig::start("", &idle);
    git(&r.ws, &["init", "-q"]);
    git(&r.ws, &["add", "-A"]);
    git(&r.ws, &["commit", "-q", "-m", "fixture"]);
    let wt = r.w.root.join("wt");
    git(&r.ws, &["worktree", "add", "-q", wt.to_str().unwrap()]);
    // The target dir is outside the worktree, so removing the worktree leaves it.
    let (tw, tmain) = (r.w.target("wt"), r.w.target("main"));
    r.build_in(&wt, &tw);
    git(
        &r.ws,
        &["worktree", "remove", "--force", wt.to_str().unwrap()],
    );
    assert!(!wt.exists());
    assert!(app_in(&tw).is_file());
    r.set_free(r.janitor_free() - GIB);
    r.evict();
    assert!(
        app_in(&tw).is_file(),
        "a recently used target dir went with its worktree"
    );
    assert!(r.events().is_empty());
    r.restart_with_unused(&tw, &idle);
    // Used just now: kept. (The build also opens the store in the new daemon: passes run over
    // open stores.)
    r.build(&tmain);
    r.evict();
    assert!(
        !tw.exists(),
        "the removed worktree's target dir survived\n{}",
        r.log()
    );
    assert!(
        app_in(&tmain).is_file(),
        "a live checkout's target dir went"
    );
    let events = r.events();
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0]["why"], "worktree gone");
    assert_eq!(events[0]["dir"], tw.to_str().unwrap());
}

#[test]
fn janitor_never_touches_unseen_dirs() {
    let r = Rig::start("", &[("MMRC_TEST_TARGET_IDLE_MS", "1000")]);
    let (a, unseen) = (r.w.target("a"), r.w.target("unseen"));
    r.build(&a);
    ok(
        &mut plain_cargo(&r.ws, &unseen, &["build", "-p", "app"]),
        "plain build",
    );
    std::thread::sleep(Duration::from_secs(2));
    r.set_free(r.janitor_free() - GIB);
    r.evict();
    r.evict();
    assert!(!a.exists(), "the seen target dir survived\n{}", r.log());
    assert_eq!(run_bin(&unseen, "app"), APP_OUTPUT_V1);
    assert_eq!(r.stat("janitor_reclaimed_dirs"), 1);
}

#[test]
fn janitor_idle_without_pressure() {
    let r = Rig::start("", &[("MMRC_TEST_TARGET_IDLE_MS", "1000")]);
    let a = r.w.target("a");
    r.build(&a);
    std::thread::sleep(Duration::from_secs(2));
    r.set_free(r.janitor_free() + GIB);
    r.evict();
    assert!(app_in(&a).is_file(), "reclaimed without pressure");
    assert_eq!(r.stat("janitor_reclaimed_dirs"), 0);
    assert!(r.events().is_empty());
}

/// Every blob shares its blocks with a file in a live target dir (put by
/// clone), so deleting store data frees nothing. Short of the free-space floor, a pass charges
/// each blob what it does not share and keeps every entry: none would free anything.
#[cfg(target_os = "macos")]
#[test]
fn eviction_keeps_entries_whose_deletes_free_nothing() {
    let (stopped, left, live) = deletes_free_nothing_pass();
    assert_eq!(live, SHARED_ENTRIES, "the live target dir was touched");
    assert_eq!(stopped, 0, "eviction_stopped_shared");
    assert_eq!(left, SHARED_ENTRIES, "entries left");
}

/// Entries in [`deletes_free_nothing_pass`]'s store.
#[cfg(target_os = "macos")]
const SHARED_ENTRIES: usize = 80;

/// One eviction pass over a store whose blobs all share blocks with a live target dir:
/// `eviction_stopped_shared`, entries left, and files left in the target dir.
#[cfg(target_os = "macos")]
fn deletes_free_nothing_pass() -> (u64, usize, usize) {
    use common::inproc::Harness;
    use mmrc::depinfo::DepInfo;
    use mmrc::store::{Entry, OutputRef};
    use std::sync::Arc;
    const FLOOR: u64 = 1 << 50;
    let mut c = common::inproc::cfg(4);
    c.min_free_bytes = Some(FLOOR);
    let h = Harness::start(c, |o| {
        // Short of the floor by 1 GiB.
        o.hooks.set_free_bytes(Arc::new(move |_| Some(FLOOR - GIB)));
    });
    let store = h.state.stores.store_for(None).unwrap();
    // The pass started at open is over (the store was empty).
    h.state.stores.evict_now(&store);
    let live = h.target("live").join("debug/deps");
    for i in 0..SHARED_ENTRIES {
        let out = live.join(format!("lib{i}.rlib"));
        let mut body = vec![(i % 251) as u8; 2 << 20];
        body[..8].copy_from_slice(&(i as u64).to_le_bytes());
        std::fs::write(&out, body).unwrap();
        let d = store.put_blob(&out).unwrap();
        let e = Entry {
            outputs: vec![OutputRef {
                path: format!("@MMRC_TARGET@/debug/deps/lib{i}.rlib"),
                digest: d,
                exec: false,
                size: 2 << 20,
            }],
            stdout: vec![],
            stderr: vec![],
            manifest: DepInfo::default(),
            dir_bound: false,
            compile_ms: 0,
            prekey: None,
            unit: None,
            remote: false,
        };
        store.put(&[i as u8; 32], &e).unwrap();
    }
    h.state.stores.evict_now(&store);
    let mut left = 0;
    store.for_each_entry(&mut |_, _| left += 1);
    let files = std::fs::read_dir(&live).unwrap().count();
    (h.stat("eviction_stopped_shared"), left, files)
}

/// The floor: a refused put reads free space again only after `floor_recheck` (here an hour,
/// passed by the hook), then caching resumes with no eviction pass needed. Reading it on every
/// put would store the second unit at once.
#[test]
fn cache_turns_back_on_after_pressure() {
    use common::inproc::*;
    use mmrc::protocol::ServerMsg;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};
    let free = Arc::new(AtomicU64::new(5 * GIB));
    let probe = free.clone();
    let config = mmrc::config::Config {
        min_free_bytes: Some(10 * GIB),
        ..cfg(4)
    };
    let h = Harness::start(config, |o| {
        o.hooks
            .set_free_bytes(Arc::new(move |_| Some(probe.load(Ordering::SeqCst))));
        o.floor_recheck = Duration::from_secs(3600);
    });
    let leads = |t: &Path| {
        let req = unit(&h, t);
        let mut c = h.connect(req.clone());
        lead(&mut c, &req);
    };
    // 5 GiB: under the floor, over the emergency line.
    leads(&h.target("tA"));
    assert_eq!(h.stat("store_no_room"), 1, "stored under the floor");
    free.store(50 * GIB, Ordering::SeqCst);
    leads(&h.target("tB"));
    assert_eq!(
        h.stat("store_no_room"),
        2,
        "free space read again within floor_recheck"
    );
    h.state
        .opts
        .hooks
        .set_refusal_age(Duration::from_secs(3600));
    leads(&h.target("tC"));
    assert_eq!(
        h.stat("store_no_room"),
        2,
        "still refused after floor_recheck"
    );
    let mut c = h.connect(unit(&h, &h.target("tD")));
    assert_eq!(c.recv_decision(), ServerMsg::Hit);
    assert_eq!(h.stat("emergency_entered"), 0);
}

/// Every request records its target dir: an incremental (uncached) compile, and
/// a registry crate's (an absolute crate root: no checkout).
#[test]
fn every_request_records_its_target_dir() {
    use common::inproc::*;
    let h = Harness::default();
    let (ti, tr) = (h.target("tInc"), h.target("tReg"));
    let mut args = lib_args(&ti, "bar");
    args.push("-C".into());
    args.push(format!("incremental={}", s(&ti.join("debug/incremental"))));
    let mut c = h.connect(request(&h.ws, args, env_for(&ti)));
    assert_eq!(c.recv_decision(), c.run_local(false));
    drop(c);
    let args: Vec<String> = lib_args(&tr, "dep")
        .into_iter()
        .map(|a| {
            if a == "src/lib.rs" {
                s(&h.ws.join("src/lib.rs"))
            } else {
                a
            }
        })
        .collect();
    let mut c = h.connect(request(&h.ws, args, env_for(&tr)));
    let _ = c.recv_decision();
    drop(c);
    // A command line mmrc can't parse (an unknown flag), from its --out-dir.
    let tu = h.target("tUnknown");
    let mut args = lib_args(&tu, "foo");
    args.push("--new-flag=v".into());
    let mut c = h.connect(request(&h.ws, args, env_for(&tu)));
    let _ = c.recv_decision();
    drop(c);
    let dirs: Vec<PathBuf> = h.state.targets.list().into_iter().map(|r| r.dir).collect();
    assert!(
        dirs.contains(&ti),
        "incremental compile not recorded: {dirs:?}"
    );
    assert!(dirs.contains(&tr), "registry crate not recorded: {dirs:?}");
    assert!(
        dirs.contains(&tu),
        "unparsed request not recorded: {dirs:?}"
    );
}

/// Under the floor, writers that eat the space as fast as eviction frees it don't
/// stop eviction. Its deletes free their bytes (no blob shares blocks), and it goes on until
/// it has cut what it owed.
#[test]
fn eviction_goes_on_while_a_writer_eats_the_space() {
    use common::inproc::*;
    use mmrc::depinfo::DepInfo;
    use mmrc::store::{Entry, OutputRef};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    const FLOOR: u64 = 1 << 50;
    const ENTRIES: usize = 200;
    let eaten = Arc::new(AtomicU64::new(0));
    let probe = eaten.clone();
    let mut c = cfg(4);
    c.min_free_bytes = Some(FLOOR);
    let h = Harness::start(c, |o| {
        // A GiB short of the floor, less whatever the writer has written.
        o.hooks.set_free_bytes(Arc::new(move |_| {
            Some((FLOOR - GIB).saturating_sub(probe.load(Ordering::SeqCst)))
        }));
    });
    let store = h.state.stores.store_for(None).unwrap();
    h.state.stores.evict_now(&store);
    let src = tempfile::tempdir().unwrap();
    for i in 0..ENTRIES {
        let f = src.path().join(format!("o{i}"));
        let mut body = vec![(i % 251) as u8; 64 << 10];
        body[..8].copy_from_slice(&(i as u64).to_le_bytes());
        std::fs::write(&f, body).unwrap();
        let d = store.put_blob(&f).unwrap();
        // The blob alone holds its blocks.
        std::fs::remove_file(&f).unwrap();
        let e = Entry {
            outputs: vec![OutputRef {
                path: format!("@MMRC_TARGET@/debug/deps/o{i}"),
                digest: d,
                exec: false,
                size: 64 << 10,
            }],
            stdout: vec![],
            stderr: vec![],
            manifest: DepInfo::default(),
            dir_bound: false,
            compile_ms: 0,
            prekey: None,
            unit: None,
            remote: false,
        };
        store.put(&[i as u8; 32], &e).unwrap();
    }
    let stop = Arc::new(AtomicBool::new(false));
    let writer = {
        let (eaten, stop) = (eaten.clone(), stop.clone());
        std::thread::spawn(move || {
            while !stop.load(Ordering::SeqCst) {
                eaten.fetch_add(64 << 20, Ordering::SeqCst);
                std::thread::sleep(Duration::from_micros(50));
            }
        })
    };
    h.state.stores.evict_now(&store);
    stop.store(true, Ordering::SeqCst);
    writer.join().unwrap();
    assert_eq!(
        h.stat("eviction_stopped_shared"),
        0,
        "stopped for the writer"
    );
    let mut left = 0;
    store.for_each_entry(&mut |_, _| left += 1);
    assert_eq!(left, 0, "eviction stopped with {left} entries owed");
}

/// Emergency is judged by the store's own volume and only stops store writes:
/// hits still restore (a clone, or a copy onto the target's volume), and a target volume low on
/// space starts no emergency.
#[test]
fn emergency_stops_only_store_writes() {
    use common::inproc::*;
    use mmrc::protocol::ServerMsg;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};
    let (store_free, target_free) = (
        Arc::new(AtomicU64::new(50 * GIB)),
        Arc::new(AtomicU64::new(GIB)),
    );
    let (sf, tf) = (store_free.clone(), target_free.clone());
    // The floor off: only the emergency refuses (and no eviction empties the store).
    let mut c = cfg(4);
    c.min_free_bytes = Some(0);
    let h = Harness::start(c, |o| {
        let root = o.store_root.clone();
        o.hooks.set_free_bytes(Arc::new(move |p| {
            let free = if p.starts_with(&root) { &sf } else { &tf };
            Some(free.load(Ordering::SeqCst))
        }));
        o.floor_recheck = Duration::ZERO;
    });
    let other = |t: &Path| request(&h.ws, lib_args(t, "bar"), env_for(t));
    // The target's volume is short; the store's is not: stored, no emergency.
    let ta = h.target("tA");
    let req = unit(&h, &ta);
    lead(&mut h.connect(req.clone()), &req);
    assert_eq!(
        h.stat("store_no_room"),
        0,
        "refused for the target's volume"
    );
    assert_eq!(h.stat("emergency_entered"), 0);
    // The store's volume is in emergency: nothing new is stored...
    store_free.store(GIB, Ordering::SeqCst);
    let tb = h.target("tB");
    let req = other(&tb);
    lead(&mut h.connect(req.clone()), &req);
    assert_eq!(h.stat("emergency_entered"), 1);
    assert_eq!(h.stat("store_no_room"), 1, "stored in emergency");
    // ...and hits still restore.
    let tc = h.target("tC");
    let mut c = h.connect(unit(&h, &tc));
    assert_eq!(c.recv_decision(), ServerMsg::Hit);
    c.relay();
    assert!(rlib(&tc).is_file(), "the hit restored nothing");
    // It ends at twice the line, and storing resumes.
    store_free.store(50 * GIB, Ordering::SeqCst);
    let td = h.target("tD");
    let req = other(&td);
    lead(&mut h.connect(req.clone()), &req);
    assert_eq!(
        h.stat("store_no_room"),
        1,
        "still refused after the emergency"
    );
    assert_eq!(h.stat("emergency_entered"), 1);
    // `mmrc status` lists both, one line each, naming the store (the maintenance slot).
    let root = h
        .state
        .stores
        .store_for(None)
        .unwrap()
        .root()
        .display()
        .to_string();
    let events: Vec<String> = (h.state.maintenance_events().into_iter())
        .map(|m| m.what)
        .collect();
    assert_eq!(
        events,
        [
            format!("store {root}: emergency, {GIB} bytes free (nothing new is stored)"),
            format!(
                "store {root}: emergency over, {} bytes free (storing again)",
                50 * GIB
            ),
        ],
        "{events:?}"
    );
}

/// A stored blob corrupted in place (same size) is found by the scrubber, its
/// entry goes, and the next build compiles that unit and matches plain cargo.
#[test]
fn scrubbed_corrupt_blob_compiles_and_matches_plain_cargo() {
    let r = Rig::start("", &[("MMRC_TEST_SCRUB_PERIOD_MS", "1")]);
    let (a, b, plain) = (r.w.target("a"), r.w.target("b"), r.w.target("plain"));
    r.build(&a);
    // The biggest blob (the app binary's, or an rlib).
    let blobs = r.d.dir.join("store/blobs");
    let mut all: Vec<PathBuf> = std::fs::read_dir(&blobs)
        .unwrap()
        .flatten()
        .flat_map(|shard| std::fs::read_dir(shard.path()).unwrap().flatten())
        .map(|e| e.path())
        .collect();
    all.sort_by_key(|p| std::fs::metadata(p).unwrap().len());
    let victim = all.pop().unwrap();
    let len = std::fs::metadata(&victim).unwrap().len();
    {
        let mut bytes = std::fs::read(&victim).unwrap();
        let mid = bytes.len() / 2;
        bytes[mid] ^= 0xff;
        mmrc::sys::fs::set_mode(&victim, 0o644).unwrap();
        std::fs::write(&victim, &bytes).unwrap();
        mmrc::sys::fs::set_mode(&victim, 0o444).unwrap();
    }
    assert_eq!(std::fs::metadata(&victim).unwrap().len(), len);
    let deadline = Instant::now() + DAEMON_PATIENCE;
    while r.stat("scrub_corrupt") == 0 {
        assert!(Instant::now() < deadline, "the scrubber never found it");
        std::thread::sleep(Duration::from_millis(200));
    }
    assert_eq!(r.stat("scrub_corrupt"), 1);
    assert!(!victim.exists());
    let before = r.d.stats();
    r.build(&b);
    let after = r.d.stats();
    assert!(
        compiled_delta(&after, &before) >= 1,
        "nothing compiled: {after}"
    );
    ok(
        &mut plain_cargo(&r.ws, &plain, &["build", "-p", "app"]),
        "plain build",
    );
    assert_eq!(run_bin(&b, "app"), run_bin(&plain, "app"));
    assert_eq!(run_bin(&b, "app"), APP_OUTPUT_V1);
}

/// A worktree's build dir on the storage drive (`mmrc setup --build-dir`)
/// is a target dir the janitor recorded: once its worktree is gone and it is idle, it is
/// reclaimed when the storage drive runs short, and a live checkout's is kept.
#[test]
fn janitor_reclaims_build_dir_of_removed_worktree_on_the_storage_drive() {
    let w_root = tempfile::tempdir().unwrap();
    let chosen = w_root.path().join("drive");
    std::fs::create_dir_all(&chosen).unwrap();
    // As `mmrc setup --storage` makes it.
    let storage = mmrc::storage::owned_in(&chosen);
    mmrc::storage::make_owned(&storage).unwrap();
    mmrc::storage::mark_ready(&storage).unwrap();
    let r = Rig::start(
        &format!(
            "storage = {}\n",
            toml_edit::Value::from(chosen.display().to_string())
        ),
        &[("MMRC_TEST_TARGET_IDLE_MS", "1000")],
    );
    git(&r.ws, &["init", "-q"]);
    git(&r.ws, &["add", "-A"]);
    git(&r.ws, &["commit", "-q", "-m", "fixture"]);
    let wt = r.w.root.join("wt");
    git(&r.ws, &["worktree", "add", "-q", wt.to_str().unwrap()]);
    let build_dir = |ws: &Path, t: &Path| {
        let mut c = cargo(ws, t, &r.d.dir, &["build", "-p", "app"]);
        c.env(
            "CARGO_BUILD_BUILD_DIR",
            format!("{}/build/{{workspace-path-hash}}", storage.display()),
        );
        ok(&mut c, "build");
    };
    let (tw, tmain) = (r.w.target("wt"), r.w.target("main"));
    build_dir(&wt, &tw);
    let dirs_of = || -> Vec<PathBuf> {
        let mut v = Vec::new();
        for a in std::fs::read_dir(storage.join("build"))
            .into_iter()
            .flatten()
            .flatten()
        {
            for b in std::fs::read_dir(a.path()).into_iter().flatten().flatten() {
                v.push(b.path());
            }
        }
        v.sort();
        v
    };
    let wt_build = dirs_of();
    assert_eq!(wt_build.len(), 1, "{wt_build:?}");
    git(
        &r.ws,
        &["worktree", "remove", "--force", wt.to_str().unwrap()],
    );
    std::thread::sleep(Duration::from_secs(2));
    build_dir(&r.ws, &tmain);
    assert_eq!(dirs_of().len(), 2);
    r.set_free(r.janitor_free() - GIB);
    r.evict();
    assert!(
        !wt_build[0].exists(),
        "the removed worktree's build dir survived\n{}",
        r.log()
    );
    let left = dirs_of();
    assert_eq!(left.len(), 1, "{left:?}\n{}", r.log());
    let events = r.events();
    assert_eq!(events.len(), 1, "{events:?}\n{}", r.log());
    assert_eq!(events[0]["why"], "worktree gone");
    assert_eq!(events[0]["dir"], wt_build[0].to_str().unwrap());
}
