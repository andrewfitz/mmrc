//! The one test that touches a real host: a remote compile on a real farm member over the
//! farm's TLS, checked byte for byte against a local one, and a real `cargo build` that sends
//! work there.
//!
//! Ignored unless asked for. Run it with
//!
//! ```sh
//! MMRC_TEST_PEER=<host:port> MMRC_TEST_PEER_NAME=<its member name> \
//! MMRC_TEST_PEER_DIR=<its state dir> MMRC_TEST_MEMBER_DIR=<this member's state dir> \
//!     cargo test --features test-hooks --test remote remote_real:: -- --ignored
//! ```
//!
//! The test's daemons act as this machine, whose state dir is `MMRC_TEST_MEMBER_DIR` (its
//! identity and farm records are copied, never changed), and by its own name: a daemon signs
//! its name as it starts, and the farm takes over what a member signs. The peer has one link
//! with it, so this machine's own daemon is without that peer while the test runs. Run it from a clean checkout of the
//! commit that both the peer and that member have installed (or with `MMRC_BUILD_TIME` set to
//! that commit's time, `git show -s --format=%ct`): a farm upgrades the older of two
//! builds, and a build with uncommitted changes counts as newer than any installed one, so the
//! test's own build would go to the peer. The peer is set up beforehand (the
//! service running, this machine's exact toolchain installed); the test never installs or
//! changes anything there. The peer side is the real installed service, so the test uses a
//! fixture copy of its own, with every source made unique to this run, and never cleans the
//! peer's store.
//!
//! The same flow runs in every suite against a loopback peer (a daemon on this machine), so a
//! real-host run tests the host, not the flow.

use crate::common;

use common::equiv::assert_equivalent;
use common::harness::{
    KillOnDrop, World, cargo, ok, rf, run, start_daemon_with, status_json, text,
};
use common::loopback::{CLIENT_HOST, PeerWorld};
use mmrc::args::{Parsed, RustcArgs};
use mmrc::config::Paths;
use mmrc::daemon::ingest::{Unit, normalize_manifest, read_abs_manifest};
use mmrc::daemon::server::Options;
use mmrc::farm::membership::{Membership, name_of_host};
use mmrc::hashcache::HashCache;
use mmrc::key::{Roots, wrapper_remaps};
use mmrc::net::identity::{PublicKey, node_of};
use mmrc::remote::job_client::{RemoteResult, RemoteSink, prepare, run as run_job};
use mmrc::remote::proto::{PeerMsg, PeerReply, Purpose};
use mmrc::remote::transport::{Link, LinkOpts, LinkTarget, Session};
use mmrc::store::Store;
use mmrc::toolchain::{Toolchain, ToolchainCache, is_commit_hash};
use std::ffi::{OsStr, OsString};
use std::io;
use std::net::{SocketAddr, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::AtomicU16;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// The gate: the test's `ignore` reason, and its panic when run without a peer.
const GATE: &str = "set MMRC_TEST_PEER";
const PATIENCE: Duration = Duration::from_secs(300);

/// The peer the flow runs against, and how this machine reaches it.
struct Peer {
    /// Its member name.
    name: String,
    /// Where its farm listener answers.
    address: SocketAddr,
    /// Its state dir (on its machine).
    dir: PathBuf,
    /// A member's state dir whose identity and farm records the test's daemons take.
    member: PathBuf,
    /// The member's name, which a daemon with its identity signs as it starts.
    me: String,
    /// Lines added to the client daemon's config.
    client_toml: &'static str,
}

/// The files that make a state dir a member.
const MEMBER_FILES: [&str; 2] = ["identity.key", "farm.json"];

impl Peer {
    /// The real peer, from the environment only (no host or key names in this file).
    fn from_env() -> Peer {
        let need = |k: &str| {
            std::env::var(k)
                .ok()
                .filter(|v| !v.is_empty())
                .unwrap_or_else(|| panic!("{GATE} (and {k})"))
        };
        let at = need("MMRC_TEST_PEER");
        let address = at
            .to_socket_addrs()
            .unwrap_or_else(|e| panic!("MMRC_TEST_PEER {at}: {e}"))
            .next()
            .unwrap_or_else(|| panic!("MMRC_TEST_PEER {at}: no address"));
        let dir = PathBuf::from(need("MMRC_TEST_PEER_DIR"));
        assert!(dir.is_absolute(), "MMRC_TEST_PEER_DIR must be absolute");
        Peer {
            name: need("MMRC_TEST_PEER_NAME"),
            address,
            dir,
            member: PathBuf::from(need("MMRC_TEST_MEMBER_DIR")),
            me: name_of_host(&mmrc::remote::discovery::own_host()).expect("a host name"),
            client_toml: "",
        }
    }

    /// The loopback peer in `p` of `w` (started, paired with `w`'s client). Its client keeps
    /// no free-space floor (the temp volume may have less than the default free).
    fn loopback(w: &PeerWorld, p: &Path) -> Peer {
        let dir = p.join("state");
        Peer {
            name: p.file_name().unwrap().to_str().unwrap().to_string(),
            address: PeerWorld::address(&dir),
            dir,
            member: w.client_dir(),
            me: CLIENT_HOST.to_string(),
            client_toml: "min_free_bytes = 0\n",
        }
    }

    /// Make `dir` act as the member: its identity and farm records, and where the peer is.
    /// Returns the peer's key.
    fn seed(&self, dir: &Path) -> PublicKey {
        std::fs::create_dir_all(dir).unwrap();
        for f in MEMBER_FILES {
            std::fs::copy(self.member.join(f), dir.join(f))
                .unwrap_or_else(|e| panic!("{} in {}: {e}", f, self.member.display()));
        }
        let m = Membership::open(dir, Some(&self.me)).unwrap();
        let key = m
            .view()
            .find(&self.name)
            .unwrap_or_else(|e| panic!("{}: {e}", self.name))
            .key;
        m.heard(&key, &[self.address]);
        key
    }

    /// The peer's state dir, as given and, when it is on this machine, canonical: no remote
    /// output may name it, or its scratch.
    fn needles(&self) -> Vec<Vec<u8>> {
        let mut v = vec![s(&self.dir).into_bytes()];
        if let Ok(c) = self.dir.canonicalize() {
            let c = s(&c).into_bytes();
            if !v.contains(&c) {
                v.push(c);
            }
        }
        v
    }

    /// The client daemon's config: one local core, a farm listener on a free port.
    fn client_config(&self) -> String {
        format!("cores = 1\nfarm_port = 0\n{}", self.client_toml)
    }

    /// The client daemon's environment beyond the harness's: its config and its name.
    fn daemon_env<'a>(&'a self, config: &'a Path) -> Vec<(&'static str, &'a OsStr)> {
        vec![
            ("MMRC_CONFIG", config.as_os_str()),
            ("MMRC_TEST_HOST", OsStr::new(&self.me)),
        ]
    }
}

fn s(p: &Path) -> String {
    p.to_str().unwrap().to_string()
}

/// The real rustc of the toolchain `rustc` on `PATH` runs.
fn real_rustc() -> PathBuf {
    let out = Command::new("rustc")
        .args(["--print", "sysroot"])
        .output()
        .unwrap();
    assert!(out.status.success(), "rustc --print sysroot");
    let sysroot = PathBuf::from(String::from_utf8(out.stdout).unwrap().trim());
    std::fs::canonicalize(sysroot.join("bin").join(mmrc::sys::fs::exe_name("rustc"))).unwrap()
}

/// Append a comment naming this run to every Rust source under `dir`, so no unit of this run
/// is in the peer's store from an earlier one.
fn make_unique(dir: &Path, run: &str) {
    for e in std::fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        if p.is_dir() {
            make_unique(&p, run);
        } else if p.extension() == Some(OsStr::new("rs")) {
            let mut t = std::fs::read_to_string(&p).unwrap();
            t.push_str(&format!("\n// remote_real run {run}\n"));
            std::fs::write(&p, t).unwrap();
        }
    }
}

/// The next reply that is not a `Load` or a heartbeat.
fn next_reply(sess: &mut Session) -> PeerReply {
    loop {
        match sess.recv(PATIENCE).unwrap() {
            PeerReply::Load(_) | PeerReply::Heartbeat => {}
            r => return r,
        }
    }
}

/// What a remote job streams (kept only to satisfy the sink; the outputs are compared).
#[derive(Default)]
struct Sink;

impl RemoteSink for Sink {
    fn rmeta(&mut self, _: &Path, _: &[u8], _: &[u8]) -> io::Result<()> {
        Ok(())
    }
    fn output_line(&mut self, _: bool, _: Vec<u8>) {}
    fn progress(&mut self) {}
}

/// One rustc invocation as cargo made it: argv (without the rustc), cwd and environment.
struct Recorded {
    args: Vec<String>,
    cwd: PathBuf,
    env: Vec<(String, String)>,
}

/// The recording `RUSTC_WRAPPER` as a program, for Windows: the compile of `core_lib` writes
/// its arguments and environment (each ending in a NUL) and its dir to `$REC`.
#[cfg(windows)]
const RECORD_SOURCE: &str = r#"
use std::io::Write;
fn main() {
    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    let text: Vec<String> = args.iter().map(|a| a.to_string_lossy().into_owned()).collect();
    let core = text.windows(2).any(|w| w[0] == "--crate-name" && w[1] == "core_lib");
    let (program, rest) = if core {
        let rec = std::path::PathBuf::from(std::env::var_os("REC").unwrap());
        let mut a = Vec::new();
        for t in &text[1..] {
            a.extend_from_slice(t.as_bytes());
            a.push(0);
        }
        std::fs::write(rec.join("args"), a).unwrap();
        let mut e = Vec::new();
        for (k, v) in std::env::vars_os() {
            write!(e, "{}={}\0", k.to_string_lossy(), v.to_string_lossy()).unwrap();
        }
        std::fs::write(rec.join("env"), e).unwrap();
        let cwd = std::env::current_dir().unwrap();
        std::fs::write(rec.join("cwd"), format!("{}\n", cwd.display())).unwrap();
        (std::ffi::OsString::from("rustc"), &args[1..])
    } else {
        (args[0].clone(), &args[1..])
    };
    let st = std::process::Command::new(program).args(rest).status().unwrap();
    std::process::exit(st.code().unwrap_or(1));
}
"#;

/// Build `core_lib` with plain cargo through a recording `RUSTC_WRAPPER`, so its dependencies
/// are in `target` and its own invocation is known.
fn record_core_lib(ws: &Path, target: &Path, rec: &Path) -> Recorded {
    std::fs::create_dir_all(rec).unwrap();
    #[cfg(unix)]
    let wrapper = rec.join("record.sh");
    #[cfg(unix)]
    {
        std::fs::write(
            &wrapper,
            "#!/bin/sh\n\
             case \" $* \" in *' --crate-name core_lib '*)\n\
               shift; for a in \"$@\"; do printf '%s\\0' \"$a\"; done > \"$REC/args\"\n\
               env -0 > \"$REC/env\"; pwd > \"$REC/cwd\"; exec rustc \"$@\";;\n\
             esac\n\
             exec \"$@\"\n",
        )
        .unwrap();
        mmrc::sys::fs::set_mode(&wrapper, 0o755).unwrap();
    }
    #[cfg(windows)]
    let wrapper = rec.join("record.exe");
    #[cfg(windows)]
    common::program::place(RECORD_SOURCE, &wrapper);
    let mut c = common::harness::plain_cargo(ws, target, &["build", "-p", "core_lib"]);
    c.env("RUSTC_WRAPPER", &wrapper).env("REC", rec);
    ok(&mut c, "cargo build -p core_lib (recording)");
    let split = |b: Vec<u8>| -> Vec<String> {
        b.split(|&c| c == 0)
            .filter(|x| !x.is_empty())
            .map(|x| String::from_utf8(x.to_vec()).unwrap())
            .collect()
    };
    let args = split(std::fs::read(rec.join("args")).unwrap());
    let env = split(std::fs::read(rec.join("env")).unwrap())
        .into_iter()
        .filter_map(|kv| {
            let (k, v) = kv.split_once('=')?;
            (k.starts_with("CARGO") || k == "OUT_DIR" || k == "PATH" || k == "HOME")
                .then(|| (k.to_string(), v.to_string()))
        })
        .collect();
    let cwd = PathBuf::from(
        std::fs::read_to_string(rec.join("cwd"))
            .unwrap()
            .trim()
            .to_string(),
    );
    Recorded { args, cwd, env }
}

fn parse(args: &[String], cwd: &Path) -> RustcArgs {
    let os: Vec<OsString> = args.iter().map(OsString::from).collect();
    match mmrc::args::parse(&os, cwd) {
        Parsed::Args(a) => a,
        other => panic!("unsupported command line: {other:?}"),
    }
}

/// `args` with the remaps the wrapper puts first (rust-src, rustc-src) and last (src, target).
fn with_wrapper_remaps(
    tc: &Toolchain,
    args: &[String],
    cwd: &Path,
    env: &[(String, String)],
) -> Vec<String> {
    let parsed = parse(args, cwd);
    let roots = Roots::of(&parsed, env);
    let hash = Some(tc.commit.as_str()).filter(|h| is_commit_hash(h));
    let mut v: Vec<String> = wrapper_remaps(&parsed, &roots, Some(&tc.sysroot), hash)
        .into_iter()
        .map(|(from, to)| format!("--remap-path-prefix={}={to}", s(&from)))
        .collect();
    v.extend(args.iter().cloned());
    v
}

/// A one-crate workspace `name` under `root`, its source unique to this run (as the fixture's).
fn solo(root: &Path, name: &str) -> PathBuf {
    let ws = root.join(name);
    std::fs::create_dir_all(ws.join("src")).unwrap();
    std::fs::write(
        ws.join("Cargo.toml"),
        format!(
            "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\npublish = \
             false\n\n[lib]\ndoctest = false\n\n[workspace]\n\n[profile.dev]\nincremental = \
             false\n"
        ),
    )
    .unwrap();
    std::fs::write(
        ws.join("src/lib.rs"),
        format!(
            "pub fn {name}() -> u32 {{ 7 }}\n// remote_real run {}\n",
            run_id()
        ),
    )
    .unwrap();
    ws
}

/// This run's id: the process and the time it started.
fn run_id() -> &'static str {
    static ID: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    ID.get_or_init(|| {
        let t = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        format!("{}-{}", std::process::id(), t.as_nanos())
    })
}

/// `core_lib`'s outputs in `deps` (`libcore_lib-*.{rlib,rmeta}`, `core_lib-*.d`), moved to `to`.
fn move_core_lib(deps: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    let mut moved = 0;
    for e in std::fs::read_dir(deps).unwrap() {
        let p = e.unwrap().path();
        let name = p.file_name().unwrap().to_string_lossy().into_owned();
        if name.starts_with("libcore_lib-") || name.starts_with("core_lib-") {
            std::fs::rename(&p, to.join(&name)).unwrap();
            moved += 1;
        }
    }
    assert!(moved > 0, "no core_lib outputs in {}", deps.display());
}

/// One dir `to` with every dependency `args` (core_lib's invocation) names: the files in its
/// `-L dependency=` dirs and in each `--extern` file's dir (rlibs beside the rmetas named),
/// none of core_lib's own. The equivalence check's dependents take their dependencies from one
/// dir, where cargo may keep each unit's outputs in a dir of its own.
fn gather_deps(args: &[String], to: &Path) -> PathBuf {
    std::fs::create_dir_all(to).unwrap();
    let mut dirs: Vec<PathBuf> = Vec::new();
    let mut prev = "";
    for a in args {
        let a = a.as_str();
        let dep_dir = match prev {
            "-L" => a.strip_prefix("dependency="),
            _ => a.strip_prefix("-Ldependency="),
        };
        if let Some(d) = dep_dir {
            dirs.push(PathBuf::from(d));
        }
        let ext = match prev {
            "--extern" => Some(a),
            _ => a.strip_prefix("--extern="),
        };
        if let Some(file) = ext
            .and_then(|e| e.split_once('='))
            .map(|(_, f)| Path::new(f))
        {
            dirs.push(file.parent().unwrap().to_path_buf());
        }
        prev = a;
    }
    for d in dirs {
        for e in std::fs::read_dir(&d).unwrap() {
            let e = e.unwrap();
            let name = e.file_name().to_string_lossy().into_owned();
            let dst = to.join(&name);
            let own = name.starts_with("libcore_lib-") || name.starts_with("core_lib-");
            if own || !e.file_type().unwrap().is_file() || dst.exists() {
                continue;
            }
            if std::fs::hard_link(e.path(), &dst).is_err() {
                std::fs::copy(e.path(), &dst).unwrap();
            }
        }
    }
    to.to_path_buf()
}

/// For a failure report: every file of `local` that differs in `remote`, with its first
/// differing offset. Printed only; the equivalence assertion itself is never relaxed.
fn print_differences(remote: &Path, local: &Path) {
    for e in std::fs::read_dir(local).unwrap() {
        let f = e.unwrap().path();
        let r = remote.join(f.file_name().unwrap());
        let (a, b) = (
            std::fs::read(&f).unwrap(),
            std::fs::read(&r).unwrap_or_default(),
        );
        if a != b {
            let at = a
                .iter()
                .zip(&b)
                .position(|(x, y)| x != y)
                .unwrap_or(a.len().min(b.len()));
            eprintln!(
                "differs: {} (local {} bytes, remote {} bytes), first at offset {at:#x}",
                f.file_name().unwrap().to_string_lossy(),
                a.len(),
                b.len()
            );
        }
    }
}

#[test]
#[ignore = "set MMRC_TEST_PEER"]
fn real_peer_compiles_and_matches_local() {
    compiles_and_matches_local(&Peer::from_env());
}

/// [`real_peer_compiles_and_matches_local`]'s flow against a loopback peer.
#[test]
fn loopback_peer_compiles_and_matches_local() {
    let pw = PeerWorld::new();
    let p = pw.peer("peer-a", "cores = 4\nmin_free_bytes = 0\n");
    pw.pair(&p);
    let _peer = KillOnDrop(pw.start_daemon(&p, &[]));
    compiles_and_matches_local(&Peer::loopback(&pw, &p));
}

/// A remote compile of `core_lib` on `peer` is byte-identical to a local one, and a real
/// `cargo build` with one local core sends work there.
fn compiles_and_matches_local(peer: &Peer) {
    let w = World::new();
    let ws = w.checkout("ws");
    make_unique(&ws, run_id());
    make_unique(&w.root.join("vendor"), run_id());

    // The link comes up over the farm's TLS, and Welcome names our host triple.
    let client = w.rf_dir("client");
    let paths = Paths {
        dir: client.clone(),
        socket: client.join("daemon.sock"),
        config_file: client.join("config.toml"),
    };
    let rustc = real_rustc();
    // The toolchain as the test's daemon sees it: the harness's HOME, the developer's
    // RUSTUP_HOME (read only).
    let home = common::harness::test_default_home();
    let mut tc_env = vec![("HOME".to_string(), s(&home))];
    if let Some(r) = common::harness::developer_rustup_home() {
        tc_env.push(("RUSTUP_HOME".to_string(), s(&r)));
    }
    let tc = ToolchainCache::new()
        .get(std::slice::from_ref(&rustc), &tc_env, &home)
        .unwrap();
    let key = peer.seed(&client);
    let m = Membership::open(&client, Some(&peer.me)).unwrap();
    let node = node_of(&m.key());
    let me = m.identity().clone();
    let opts = Options::for_paths(&paths);
    let fwd = Link::start(
        LinkTarget {
            key,
            name: peer.name.clone(),
        },
        me,
        Arc::new(m),
        LinkOpts::from_options(&opts, Arc::new(AtomicU16::new(0))),
    );
    let (mut control, welcome) = fwd
        .connect(Purpose::Control, node, PATIENCE)
        .unwrap_or_else(|e| panic!("the link to {} or its Welcome: {e}", peer.name));
    assert_eq!(welcome.host_triple, tc.host, "the peer's host triple");

    // The peer has this machine's exact toolchain (installed by `mmrc setup`, never here).
    control
        .send(&PeerMsg::HasToolchain {
            id: 1,
            fingerprint: tc.fingerprint,
            toolchain: tc.id(),
        })
        .unwrap();
    let answer = next_reply(&mut control);
    assert!(
        matches!(
            answer,
            PeerReply::ToolchainAnswer {
                id: 1,
                have: true,
                ..
            }
        ),
        "{} lacks this toolchain: install it there first ({answer:?})",
        peer.name
    );

    // A remote compile of core_lib is byte-identical to a local one (the check).
    let target = w.target("equiv");
    let rec = record_core_lib(&ws, &target, &w.root.join("rec"));
    // Where cargo had core_lib written (its `--out-dir`: the layout of the target dir is
    // cargo's, and newer cargos keep intermediate artifacts elsewhere than `debug/deps`).
    let deps = parse(&rec.args, &rec.cwd)
        .out_dir
        .expect("core_lib's --out-dir");
    let args = with_wrapper_remaps(&tc, &rec.args, &rec.cwd, &rec.env);
    let out = Command::new(&rustc)
        .args(&args)
        .current_dir(&rec.cwd)
        .env_clear()
        .envs(rec.env.iter().cloned())
        .env("MMRC_DISABLE", "1")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "local core_lib: {}",
        text(&out.stderr)
    );
    let mut parsed = parse(&args, &rec.cwd);
    parsed.target_cfg = Some(
        ToolchainCache::new()
            .target_cfg(&tc, &tc.host, &[], Path::new("/"))
            .unwrap(),
    );
    let roots = Roots::of(&parsed, &rec.env);
    // The manifest of the local compile (its `.d`), as the daemon sends for a unit it compiled
    // before: without it only core_lib's package dir ships, and its `include_str!` of
    // `../../shared/data.txt`, outside the package, would be missing on the peer.
    let manifest = read_abs_manifest(&parsed)
        .unwrap()
        .and_then(|abs| normalize_manifest(&abs, &roots))
        .expect("core_lib's local dep-info");
    assert!(
        manifest
            .files
            .iter()
            .any(|f| f.ends_with("shared/data.txt")),
        "core_lib reads shared/data.txt: {manifest:?}"
    );
    let local_out = w.root.join("out-local");
    move_core_lib(&deps, &local_out);
    let unit = Unit {
        args: parsed,
        tools: vec![rustc.clone()],
        env: rec.env.clone(),
        roots,
        prekey: [0; 32],
        tc: tc.clone(),
    };
    let link = welcome.link.as_ref();
    let p = prepare(
        &unit,
        Some(&manifest),
        &tc,
        &HashCache::new(),
        link,
        &[],
        u64::MAX,
    )
    .unwrap_or_else(|e| panic!("core_lib is not eligible to run remotely: {e:?}"));
    let store = Store::open(&w.root.join("store"), u64::MAX).unwrap();
    // A real peer takes no job while compiles of its own wait there.
    let until = Instant::now() + PATIENCE;
    let (job, outputs) = loop {
        let (mut job, _) = fwd
            .connect(Purpose::Job, node, PATIENCE)
            .unwrap_or_else(|e| panic!("job session: {e}"));
        match run_job(&mut job, &p, &store, PATIENCE, &mut Sink) {
            RemoteResult::Success { outputs } => break (job, outputs),
            RemoteResult::Busy if Instant::now() < until => {
                std::thread::sleep(Duration::from_millis(500));
            }
            other => panic!("the remote compile of core_lib failed: {other:?}"),
        }
    };
    for o in &outputs {
        store
            .restore_blob(&o.digest, Path::new(&o.path), o.executable)
            .unwrap();
    }
    let remote_out = w.root.join("out-remote");
    move_core_lib(&deps, &remote_out);
    print_differences(&remote_out, &local_out);
    let all_deps = gather_deps(&rec.args, &w.root.join("deps"));
    assert_equivalent(&remote_out, &local_out, &all_deps, &peer.needles());
    drop(job);
    drop(control);
    drop(fwd);

    // A real build that may not compile here sends its work to the peer.
    let dir = w.rf_dir("rf");
    peer.seed(&dir);
    let config = dir.join("config.toml");
    std::fs::write(&config, peer.client_config()).unwrap();
    let mut daemon = start_daemon_with(
        Path::new(common::harness::BIN),
        &dir,
        &dir.join("daemon.sock"),
        &dir,
        &peer.daemon_env(&config),
    );
    // The daemon asks the peer about a toolchain only when it places a unit: a build first
    // (`-j1`: its one unit takes the free local slot), then wait for the answer.
    let warm = solo(&w.root, "warm");
    let warm_up = || {
        let mut c = cargo(&warm, &w.target("warm"), &dir, &["build", "-j1"]);
        c.env("MMRC_CONFIG", &config);
        ok(&mut c, "warm-up build");
    };
    warm_up();
    // A farm may have more machines: only the peer under test has an address here.
    let reached = |v: &serde_json::Value| -> serde_json::Value {
        (v["peers"].as_array().into_iter().flatten())
            .find(|p| p["state"] == "connected")
            .cloned()
            .unwrap_or_default()
    };
    let mut again = 0;
    let deadline = Instant::now() + PATIENCE;
    let ready = loop {
        let st = status_json(&dir);
        let toolchain = st
            .as_ref()
            .and_then(|v| reached(v)["toolchain"].as_str().map(String::from));
        if toolchain.as_deref() == Some("ready") {
            break st.unwrap();
        }
        // The peer wasn't connected yet when that unit came: another asks.
        if toolchain.as_deref() == Some("not checked yet") {
            again += 1;
            let src = format!("pub fn warm() -> u32 {{ {again} }}\n");
            std::fs::write(warm.join("src/lib.rs"), src).unwrap();
            warm_up();
        }
        assert!(
            Instant::now() < deadline,
            "the peer never became ready: {st:?}"
        );
        std::thread::sleep(Duration::from_millis(250));
    };
    let mut c = cargo(&ws, &w.target("build"), &dir, &["build", "-p", "app"]);
    c.env("MMRC_CONFIG", &config);
    // Units this small are quicker here than over most links: none may compile here.
    c.env("MMRC_LOCAL_COMPILES", "0");
    ok(&mut c, "cargo build -p app");
    let stats = daemon.stats();
    let st = status_json(&dir).unwrap_or(ready);
    assert!(
        stats["remote_compiles"].as_u64().unwrap_or(0) >= 1,
        "no unit compiled on {}: stats {stats}\nstatus {st}",
        peer.name
    );

    // Link identities that differ keep linking local, and status says so.
    let linking = reached(&st)["linking"].as_str().unwrap_or("").to_string();
    if linking != "same" {
        assert!(linking.starts_with("local: "), "linking: {linking}");
        let o = run(&mut rf(&dir, &["status"]), "mmrc status");
        assert!(
            text(&o.stdout).contains(&format!("linking {linking}")),
            "status names the local linking: {}",
            text(&o.stdout)
        );
    }
    daemon.stop();
}
