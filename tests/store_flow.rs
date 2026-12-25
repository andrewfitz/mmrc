//! The store index, per-volume stores, `clean` over every store, and `evict_now`.

use crate::common;

use common::harness::{BIN, scrub, text};
use common::inproc::{Harness, PATIENCE, cfg};
use mmrc::config::{Config, Paths};
use mmrc::daemon::server::Options;
use mmrc::daemon::stores::Stores;
use mmrc::depinfo::DepInfo;
use mmrc::store::{Entry, OutputRef, Store};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

/// Fill `s` with `n` stored compiles of about 4 KB each (with manifests).
fn fill(s: &Store, n: u8) {
    let tmp = tempfile::tempdir().unwrap();
    for i in 0..n {
        let src = tmp.path().join(format!("b{i}"));
        std::fs::write(&src, vec![i; 4000]).unwrap();
        let d = s.put_blob(&src).unwrap();
        let manifest = DepInfo {
            files: vec![format!("/w/src/f{i}.rs").into()],
            env: vec![],
        };
        let e = Entry {
            outputs: vec![OutputRef {
                path: "/w/t/out".into(),
                digest: d,
                exec: false,
                size: 4000,
            }],
            stdout: vec![],
            stderr: vec![],
            manifest: manifest.clone(),
            dir_bound: false,
            compile_ms: 1,
            prekey: Some([i; 32]),
            unit: None,
            remote: false,
        };
        s.put(&[i; 32], &e).unwrap();
        s.add_manifest(&[i; 32], &manifest).unwrap();
    }
}

/// Whether dir `p` is private to this user: mode 0700 on Unix; on Windows, no other account
/// may write into it.
fn private(p: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(p).unwrap().permissions().mode() & 0o777 == 0o700
    }
    #[cfg(windows)]
    {
        mmrc::sys::fs::others_can_write(p).unwrap().is_none()
    }
}

/// Stores for a state dir under `root`, seeing `root` as device 1 and `root/vol2` as device 2.
fn two_devices(
    root: &Path,
    mut cfg: Config,
    tweak: impl FnOnce(&mut Options),
) -> (Stores, Options) {
    let dir = root.join("state");
    let paths = Paths {
        socket: dir.join("d.sock"),
        config_file: root.join("no-config.toml"),
        dir,
    };
    common::inproc::isolate(&mut cfg, &paths);
    let mut opts = Options::for_paths(&paths);
    tweak(&mut opts);
    let stores = Stores::new(&opts, Arc::new(cfg))
        .with_devices(vec![(root.to_path_buf(), 1), (root.join("vol2"), 2)]);
    (stores, opts)
}

/// Once the index is built, an eviction pass reads no entry file.
#[test]
fn eviction_uses_index_not_walk() {
    let mut root = PathBuf::new();
    let h = Harness::start(cfg(4), |o| {
        fill(&Store::open(&o.store_root, u64::MAX).unwrap(), 10);
        root = o.store_root.clone();
    });
    let store = h.state.stores.store_at(&root).unwrap();
    // The first pass waits for the walk, which reads every entry.
    h.state.stores.evict_now(&store);
    assert!(store.indexed());
    let reads = store.entry_reads();
    assert!(reads >= 10, "the walk read {reads} entries");
    let before = store.size_bytes();
    h.state.opts.hooks.set_cap_bytes(15_000);
    h.state.stores.evict_now(&store);
    let after = store.size_bytes();
    assert!(after <= 15_000 && after > 0, "{before} -> {after}");
    assert_eq!(store.bytes(), after, "the index's total");
    assert_eq!(store.entry_reads(), reads, "the pass read entry files");
}

/// A target dir on another device uses the default store unless configured otherwise, and
/// no store appears on its volume.
#[test]
fn no_per_volume_store_by_default() {
    let td = tempfile::tempdir().unwrap();
    let (stores, opts) = two_devices(td.path(), cfg(4), |_| {});
    let t = td.path().join("vol2/target");
    std::fs::create_dir_all(&t).unwrap();
    assert_eq!(stores.store_root(Some(&t)), opts.store_root);
    let s = stores.store_for(Some(&t)).unwrap();
    assert_eq!(s.root(), opts.store_root);
    assert!(!td.path().join("vol2/.mmrc-store").exists());
    // On the default store's own device, the default store too.
    let same = td.path().join("target");
    assert_eq!(stores.store_root(Some(&same)), opts.store_root);
}

/// With `per_volume_stores`, or a `[[store]]` naming the volume, the target dir gets a store
/// on its volume, private to the user (an existing one is made private when it opens).
#[test]
fn per_volume_store_when_configured_is_0700() {
    let td = tempfile::tempdir().unwrap();
    let per_volume = Config {
        per_volume_stores: Some(true),
        ..cfg(4)
    };
    let (stores, opts) = two_devices(td.path(), per_volume, |_| {});
    let t = td.path().join("vol2/target");
    std::fs::create_dir_all(&t).unwrap();
    let want = td.path().join("vol2/.mmrc-store");
    assert_eq!(stores.store_root(Some(&t)), want);
    assert!(private(&want));
    let s = stores.store_for(Some(&t)).unwrap();
    assert_eq!(s.root(), want);
    assert!(private(&want));
    assert_ne!(opts.store_root, want);

    // `[[store]]` names the volume; its root already exists, readable by others.
    let td = tempfile::tempdir().unwrap();
    let rf = td.path().join("vol2/rf");
    std::fs::create_dir_all(&rf).unwrap();
    mmrc::sys::fs::set_mode(&rf, 0o755).unwrap();
    let mount = td.path().join("vol2");
    let (stores, _) = two_devices(td.path(), cfg(4), |o| {
        o.store_overrides = vec![(mount, rf.clone())];
    });
    let t = td.path().join("vol2/target");
    std::fs::create_dir_all(&t).unwrap();
    assert_eq!(stores.store_for(Some(&t)).unwrap().root(), rf);
    assert!(private(&rf), "tightened on open");
    assert!(!td.path().join("vol2/.mmrc-store").exists());
}

/// `mmrc clean` lists and empties every store: the default, a `[[store]]` root and a
/// per-volume store a daemon opened.
#[test]
fn clean_lists_every_store() {
    let td = tempfile::tempdir().unwrap();
    let per_volume = Config {
        per_volume_stores: Some(true),
        ..cfg(4)
    };
    let (stores, opts) = two_devices(td.path(), per_volume, |_| {});
    let t = td.path().join("vol2/target");
    std::fs::create_dir_all(&t).unwrap();
    let opened = stores.store_for(Some(&t)).unwrap();
    fill(&opened, 2);
    fill(&stores.store_for(None).unwrap(), 2);
    let configured = td.path().join("conf-store");
    fill(&Store::open(&configured, u64::MAX).unwrap(), 2);
    let config_file = td.path().join("config.toml");
    let mount = td.path().join("conf-mount");
    std::fs::write(
        &config_file,
        format!("[[store]]\nmount = {mount:?}\nroot = {configured:?}\n"),
    )
    .unwrap();
    let dir = td.path().join("state");
    let mut clean = Command::new(BIN);
    scrub(&mut clean);
    let o = clean
        .args(["clean"])
        .env("MMRC_DIR", &dir)
        .env("MMRC_SOCKET", dir.join("none.sock"))
        .env("MMRC_CONFIG", &config_file)
        .env("HOME", td.path())
        .current_dir(td.path())
        .output()
        .unwrap();
    let out = text(&o.stdout);
    assert!(o.status.success(), "{out}{}", text(&o.stderr));
    let roots = [
        opts.store_root.clone(),
        configured,
        opened.root().to_path_buf(),
    ];
    for root in &roots {
        assert!(
            out.contains(&format!("mmrc: cleaned {}:", root.display())),
            "{} not listed:\n{out}",
            root.display()
        );
        assert_eq!(
            Store::open(root, u64::MAX).unwrap().size_bytes(),
            0,
            "{} not emptied",
            root.display()
        );
    }
}

/// `clean` empties the `[[store]]` roots of the config it reads, so a test that runs
/// it must point `MMRC_CONFIG` at its own config; then a store named by the config under
/// `HOME` (standing for the developer's) survives.
#[test]
fn clean_reads_only_the_config_it_is_given() {
    let td = tempfile::tempdir().unwrap();
    let home = td.path().join("home");
    let sentinel = td.path().join("developers-store");
    fill(&Store::open(&sentinel, u64::MAX).unwrap(), 1);
    let home_config = mmrc::config::config_path(&|k| (k == "HOME").then(|| home.clone().into()));
    std::fs::create_dir_all(home_config.parent().unwrap()).unwrap();
    let mount = td.path().join("dev-mount");
    std::fs::write(
        &home_config,
        format!("[[store]]\nmount = {mount:?}\nroot = {sentinel:?}\n"),
    )
    .unwrap();
    let empty = td.path().join("empty.toml");
    std::fs::write(&empty, "").unwrap();
    let clean = |config: Option<&Path>| {
        let dir = td.path().join("state");
        let mut c = Command::new(BIN);
        scrub(&mut c);
        c.arg("clean")
            .env("MMRC_DIR", &dir)
            .env("MMRC_SOCKET", dir.join("none.sock"))
            .env("HOME", &home)
            .current_dir(td.path());
        if let Some(config) = config {
            c.env("MMRC_CONFIG", config);
        }
        let o = c.output().unwrap();
        assert!(o.status.success(), "{}", text(&o.stderr));
        Store::open(&sentinel, u64::MAX).unwrap().size_bytes()
    };
    assert!(
        clean(Some(&empty)) > 0,
        "a store of another config was emptied"
    );
    assert_eq!(clean(None), 0, "the config under HOME names the store");
}

/// A daemon that takes the connection but never counts the stores again fails `clean`, and
/// says how to fix it.
#[test]
fn clean_fails_when_the_daemon_does_not_recount() {
    let td = tempfile::tempdir().unwrap();
    let dir = td.path().join("state");
    std::fs::create_dir_all(&dir).unwrap();
    let config_file = td.path().join("config.toml");
    std::fs::write(&config_file, "").unwrap();
    let socket = dir.join("d.sock");
    let listener = mmrc::sys::net::UnixListener::bind(&socket).unwrap();
    std::thread::spawn(move || {
        for c in listener.incoming() {
            drop(c);
        }
    });
    let mut c = Command::new(BIN);
    scrub(&mut c);
    let o = c
        .arg("clean")
        .env("MMRC_DIR", &dir)
        .env("MMRC_SOCKET", &socket)
        .env("MMRC_CONFIG", &config_file)
        .env("HOME", td.path())
        .current_dir(td.path())
        .output()
        .unwrap();
    let err = text(&o.stderr);
    assert_eq!(o.status.code(), Some(1), "{}{err}", text(&o.stdout));
    assert!(err.contains("did not count the stores again"), "{err}");
    assert!(err.contains("mmrc stop"), "{err}");
}

/// `evict_now` waits for a running pass on a condvar and returns once its own pass is done.
#[test]
fn evict_now_returns_when_pass_done() {
    let mut root = PathBuf::new();
    let h = Harness::start(cfg(4), |o| {
        fill(&Store::open(&o.store_root, u64::MAX).unwrap(), 10);
        root = o.store_root.clone();
    });
    let store = h.state.stores.store_at(&root).unwrap();
    h.state.opts.hooks.set_cap_bytes(15_000);
    let (tx, rx) = std::sync::mpsc::channel();
    let state = h.state.clone();
    let s = store.clone();
    std::thread::spawn(move || {
        // A pass of its own is running (or just ran): evict_now waits for it, then runs one.
        state.stores.evict_in_background(&s);
        state.stores.evict_now(&s);
        let _ = tx.send(s.size_bytes());
    });
    let left = rx.recv_timeout(PATIENCE).expect("evict_now never returned");
    assert!(left <= 15_000 && left > 0, "{left}");
}

/// The storage folder is missing (its drive unplugged): compiles pass through
/// uncached, counted as `storage_missing`; status says so; nothing creates the folder. Once it
/// is back, compiles are cached again.
#[test]
fn missing_storage_folder_runs_uncached_and_is_never_created() {
    use common::inproc::{lead, unit};
    let drive = tempfile::tempdir().unwrap();
    let storage = mmrc::storage::owned_in(drive.path());
    let mut c = cfg(4);
    c.storage = Some(drive.path().to_path_buf());
    let h = Harness::start(c.clone(), |o| {
        o.store_root = storage.join("store");
        o.scratch_root = storage.join("scratch");
        o.storage = Some(storage.clone());
    });
    let t = h.target("t");
    let mut client = h.connect(unit(&h, &t));
    assert_eq!(client.recv_decision(), client.run_local(false));
    drop(client);
    let st = h.status();
    assert_eq!(st.storage.folder.as_deref(), Some(storage.as_path()));
    assert!(st.storage.folder_missing);
    let stats = serde_json::to_value(h.stats()).unwrap();
    assert_eq!(stats["passthrough_reasons"]["storage_missing"], 1);
    assert!(!storage.exists(), "the storage folder was created");
    // Back: cached again. (Made as `mmrc setup --storage` makes it, an unmarked folder
    // would still count as missing.)
    std::fs::create_dir_all(&storage).unwrap();
    assert!(h.status().storage.folder_missing);
    mmrc::storage::mark_ready(&storage).unwrap();
    let req = unit(&h, &t);
    let mut client = h.connect(req.clone());
    lead(&mut client, &req);
    assert!(!h.status().storage.folder_missing);
    assert!(storage.join("store/blobs").is_dir());
}

/// The storage's drive hangs (a dead mount, a macOS permission dialog nobody answered): compiles
/// run uncached at once instead of waiting on it, status answers and says why, and once
/// the drive answers, compiles are cached again.
#[test]
fn a_storage_drive_that_hangs_holds_up_no_compile() {
    use common::inproc::{lead, unit};
    use mmrc::daemon::hooks::HookPoint;
    let drive = tempfile::tempdir().unwrap();
    let storage = mmrc::storage::owned_in(drive.path());
    std::fs::create_dir_all(&storage).unwrap();
    mmrc::storage::mark_ready(&storage).unwrap();
    let mut c = cfg(4);
    c.storage = Some(drive.path().to_path_buf());
    let (answer, asked) = std::sync::mpsc::channel::<()>();
    let asked = std::sync::Mutex::new(asked);
    let h = Harness::start(c, |o| {
        o.store_root = storage.join("store");
        o.scratch_root = storage.join("scratch");
        o.storage = Some(storage.clone());
        o.drive_hung_after = std::time::Duration::from_secs(1);
        o.hooks.on(
            HookPoint::DriveAsked,
            Arc::new(move || {
                let _ = asked.lock().unwrap().recv();
            }),
        );
    });
    let t = h.target("t");
    let mut client = h.connect(unit(&h, &t));
    assert_eq!(client.recv_decision(), client.run_local(false));
    drop(client);
    let st = h.status();
    assert!(st.storage.drive_hung_secs.is_some(), "{:?}", st.storage);
    assert_eq!(st.storage.free_bytes, None);
    let stats = serde_json::to_value(h.stats()).unwrap();
    assert_eq!(stats["passthrough_reasons"]["storage_missing"], 1);
    assert!(!storage.join("store").exists(), "the store was opened");
    drop(answer);
    let t0 = std::time::Instant::now();
    while h.status().storage.drive_hung_secs.is_some() {
        assert!(t0.elapsed() < PATIENCE, "the drive still counts as hung");
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let req = unit(&h, &t);
    let mut client = h.connect(req.clone());
    lead(&mut client, &req);
    assert!(storage.join("store/blobs").is_dir());
}

/// Stores a compile with an 8 MiB rlib, a 2 MiB rmeta and a 4 KiB dep-info in `s`, then
/// times `hits` lookups each restoring the three outputs into a target dir under `dir`.
/// Returns the mean time per hit.
fn time_hits(s: &Store, dir: &Path, hits: u32) -> std::time::Duration {
    let sizes: [usize; 3] = [8 << 20, 2 << 20, 4 << 10];
    let mut outputs = Vec::new();
    for (i, n) in sizes.iter().enumerate() {
        let src = dir.join(format!("out{i}"));
        let bytes: Vec<u8> = (0..*n).map(|j| (j.wrapping_mul(31) ^ i) as u8).collect();
        std::fs::write(&src, &bytes).unwrap();
        outputs.push(OutputRef {
            path: format!("/t/out{i}"),
            digest: s.put_blob(&src).unwrap(),
            exec: false,
            size: *n as u64,
        });
    }
    let key = [7u8; 32];
    let e = Entry {
        outputs,
        stdout: vec![],
        stderr: vec![],
        manifest: DepInfo {
            files: vec![],
            env: vec![],
        },
        dir_bound: false,
        compile_ms: 1,
        prekey: None,
        unit: None,
        remote: false,
    };
    s.put(&key, &e).unwrap();
    let target = dir.join("target");
    std::fs::create_dir_all(&target).unwrap();
    let hit = || {
        let e = s.get(&key).expect("a hit");
        for (i, o) in e.outputs.iter().enumerate() {
            s.restore_blob(&o.digest, &target.join(format!("out{i}")), false)
                .unwrap();
        }
    };
    hit();
    let start = std::time::Instant::now();
    for _ in 0..hits {
        hit();
    }
    start.elapsed() / hits
}

/// Timing, not a check: the cost of one cache hit. Run with
/// `cargo test --release --features test-hooks --test local store_flow::hit_cost -- --ignored --nocapture`.
#[test]
#[ignore]
fn hit_cost() {
    let td = tempfile::tempdir().unwrap();
    let s = Store::open(&td.path().join("store"), u64::MAX).unwrap();
    let per_hit = time_hits(&s, td.path(), 200);
    println!("plain store: {per_hit:?} per hit (10.0 MiB restored)");
    let td = tempfile::tempdir().unwrap();
    let key = mmrc::seal::SealKey::from_bytes(&[1; 32]);
    let sealing = mmrc::seal::Sealing::with_key(true, Some(key));
    let s = Store::open_sealed(&td.path().join("store"), u64::MAX, false, sealing).unwrap();
    let per_hit = time_hits(&s, td.path(), 50);
    println!("sealed store: {per_hit:?} per hit (10.0 MiB decrypted)");
}
