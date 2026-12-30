//! A remote job end to end: the client's `prepare`/`run` against an in-process peer daemon
//! reached over a farm `Link`. The peer finds this machine's rustc through
//! `local_toolchains`, so fingerprints match.

use crate::common;

use common::equiv::{assert_equivalent, assert_same_streams};
use common::loopback::{CLIENT_HOST, PeerWorld, link_via, link_with};
use mmrc::args::{Parsed, RustcArgs};
use mmrc::config::Config;
use mmrc::daemon::hooks::HookPoint;
use mmrc::daemon::ingest::Unit;
use mmrc::daemon::server::Options;
use mmrc::daemon::state::State;
use mmrc::daemon::stats::FallbackReason;
use mmrc::hashcache::{HashCache, hex};
use mmrc::key::{Roots, wrapper_remaps};
use mmrc::protocol::is_artifact_line;
use mmrc::remote::holds::Holds;
use mmrc::remote::job_client::{
    NotEligible, Phases, Prepared, Redial, RemoteResult, RemoteSink, choose_ahead, eligible,
    note_bases, note_earlier, prepare, prove_inputs, run, run_held, run_resumable,
};
use mmrc::remote::linkid::LinkIdentity;
use mmrc::remote::proto::{
    BLOB_CHUNK, Enc, JobSpec, PEER_MAX_FRAME, PeerMsg, PeerReply, Purpose, Refusal, RemoteOutput,
    Wire,
};
use mmrc::remote::transport::{Link, LinkState, PullError, Session, pull};
use mmrc::store::{PARTIAL_STEP, Store};
use mmrc::test_util::netem::Proxy;
use mmrc::toolchain::{TargetCfg, Toolchain, ToolchainCache, is_commit_hash};
use std::env::consts::{DLL_EXTENSION, DLL_PREFIX};
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

/// Upper bound on anything whose timing the test does not assert.
const PATIENCE: Duration = Duration::from_secs(300);
/// A hook's bounded wait (the test fails if it runs out).
const HOOK_WAIT: Duration = Duration::from_secs(60);
const DEP_RS: &str = "pub fn dep_value() -> u32 { 41 }\npub struct Wrap<T>(pub T);\n";
/// Uses `dep`, instantiates std generics (std paths in its debuginfo) and warns.
const LIB_RS: &str = "pub fn answer() -> u32 { dep::dep_value() + 1 }\n\
                      pub fn make<T: Default>() -> dep::Wrap<T> { dep::Wrap(T::default()) }\n\
                      #[derive(Debug, Clone)]\npub struct S { pub x: u32 }\n\
                      pub fn many() -> Vec<S> { let mut v = Vec::new(); v.push(S { x: 1 }); v }\n\
                      fn unused_helper() {}\n";
/// An error whose note points into std (a std span).
const STD_SPAN_RS: &str = "pub fn bad(v: &mut Vec<u32>) { v.push(\"x\"); }\n";
const MAIN_RS: &str = "fn main() { println!(\"{}\", dep::dep_value()); }\n";
/// A lib whose constant takes rustc many seconds to evaluate.
const SLOW_RS: &str = "#![allow(long_running_const_eval)]\n\
                       pub const N: u64 = { let mut i = 0u64; let mut x = 0u64; \
                       while i < 20_000_000 { x = x.wrapping_add(i ^ (x >> 3)); i += 1; } x };\n";

/// `spec` with its outputs pulled, not pushed: for tests that pull by hand.
fn unpushed(spec: &JobSpec) -> JobSpec {
    JobSpec {
        push: false,
        ..spec.clone()
    }
}

fn s(p: &Path) -> String {
    p.to_str().unwrap().to_string()
}

/// `p` canonicalized, in the form mmrc writes paths (Windows: no `\\?\` prefix).
fn canon(p: impl AsRef<Path>) -> PathBuf {
    mmrc::sys::fs::simplified(&p.as_ref().canonicalize().unwrap())
}

/// On Windows `SystemRoot` and `ProgramData`, which rustc finds `link.exe` by; elsewhere
/// nothing.
fn system_env() -> Vec<(String, String)> {
    ["SystemRoot", "ProgramData"]
        .into_iter()
        .filter(|_| cfg!(windows))
        .filter_map(|k| Some((k.to_string(), std::env::var(k).ok()?)))
        .collect()
}

/// The real rustc: its sysroot's `bin/rustc`, canonical (not a rustup proxy).
fn real_rustc() -> PathBuf {
    let out = Command::new("rustc")
        .args(["--print", "sysroot"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let sysroot = PathBuf::from(String::from_utf8(out.stdout).unwrap().trim());
    canon(sysroot.join(format!("bin/rustc{}", std::env::consts::EXE_SUFFIX)))
}

/// A peer daemon in this process, a forward to it, and a client: a checkout `ws` (a lib `foo`
/// and a bin, both using `dep`), a target dir `t` with `dep` compiled into it, a store and the
/// toolchain.
struct Rig {
    /// The peer's dir (`state/` is its state dir).
    p: PathBuf,
    peer: Arc<State>,
    fwd: Arc<Link>,
    ws: PathBuf,
    t: PathBuf,
    store: Store,
    hc: HashCache,
    rustc: PathBuf,
    tc: Arc<Toolchain>,
    /// Dropped last: it waits until nothing holds the peer.
    pw: PeerWorld,
}

/// A link dropped but not stopped keeps its idle sessions until its supervisor's next look, up to
/// a minute later, and the peer waits for them to end.
impl Drop for Rig {
    fn drop(&mut self) {
        self.fwd.stop();
    }
}

impl Rig {
    fn new() -> Rig {
        Rig::with(Config::default(), |_| {})
    }

    /// The peer's config is `cfg` with `min_free_bytes = 0` unless `cfg` sets it: the default
    /// 10 GiB floor would refuse every job `Busy` on a temp volume with less free, whatever the
    /// test is about. Tests of the floor inject free space by hook.
    fn with(cfg: Config, tweak: impl FnOnce(&mut Options)) -> Rig {
        Rig::build(cfg, tweak, false).0
    }

    /// A rig whose link reaches the peer only through a [`Proxy`].
    fn proxied(tweak: impl FnOnce(&mut Options)) -> (Rig, Proxy) {
        let (r, p) = Rig::build(Config::default(), tweak, true);
        (r, p.unwrap())
    }

    fn build(
        mut cfg: Config,
        tweak: impl FnOnce(&mut Options),
        proxied: bool,
    ) -> (Rig, Option<Proxy>) {
        cfg.min_free_bytes = cfg.min_free_bytes.or(Some(0));
        let pw = PeerWorld::new();
        let p = pw.peer("peer-a", "");
        pw.pair(&p);
        let peer = pw.start_in_process(&p, cfg, tweak);
        let proxy = proxied.then(|| Proxy::start(PeerWorld::address(&p.join("state"))));
        let fwd = match &proxy {
            Some(x) => link_via(&pw.client_dir(), CLIENT_HOST, &p.join("state"), x.addr()),
            None => pw.link(&p),
        };
        let root = canon(pw.root.path()).join("client");
        let (ws, t) = (root.join("ws"), root.join("t"));
        for d in [ws.join("src"), ws.join("dep/src"), t.join("debug/deps")] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::write(t.join(".rustc_info.json"), "{}").unwrap();
        std::fs::write(ws.join("dep/src/lib.rs"), DEP_RS).unwrap();
        std::fs::write(ws.join("src/lib.rs"), LIB_RS).unwrap();
        std::fs::write(ws.join("src/main.rs"), MAIN_RS).unwrap();
        let store = Store::open(&root.join("store"), u64::MAX).unwrap();
        let rustc = real_rustc();
        let home = std::env::home_dir().unwrap();
        let tc = ToolchainCache::new()
            .get(
                std::slice::from_ref(&rustc),
                &[("HOME".into(), s(&home))],
                &home,
            )
            .unwrap();
        let rig = Rig {
            pw,
            p,
            peer,
            fwd,
            ws,
            t,
            store,
            hc: HashCache::new(),
            rustc,
            tc,
        };
        let out = rig.compile(&rig.dep_args());
        assert!(out.status.success(), "dep: {}", text(&out.stderr));
        (rig, proxy)
    }

    fn deps(&self) -> PathBuf {
        self.t.join("debug/deps")
    }

    /// The wrapper's request for `body`: the out dir and its `-L dependency=`, after the
    /// wrapper's exact remap prefix.
    fn args(&self, body: &[&str]) -> Vec<String> {
        let deps = s(&self.deps());
        let mut v: Vec<String> = body.iter().map(|a| a.to_string()).collect();
        v.extend([
            "--out-dir".to_string(),
            deps.clone(),
            "-L".to_string(),
            format!("dependency={deps}"),
        ]);
        with_prefix(&self.tc, v, &self.ws, &self.env())
    }

    fn dep_args(&self) -> Vec<String> {
        self.args(&[
            "--crate-name",
            "dep",
            "--edition=2021",
            "dep/src/lib.rs",
            "--crate-type",
            "lib",
            "--emit=dep-info,metadata,link",
            "-C",
            "embed-bitcode=no",
            "-C",
            "debuginfo=2",
            "-C",
            "metadata=d1",
            "-C",
            "extra-filename=-d1",
        ])
    }

    /// cargo's arguments for the lib `foo`, which uses `dep` through its rmeta.
    fn lib_args(&self) -> Vec<String> {
        let ext = format!("dep={}", s(&self.deps().join("libdep-d1.rmeta")));
        self.args(&[
            "--crate-name",
            "foo",
            "--edition=2021",
            "src/lib.rs",
            "--error-format=json",
            "--json=diagnostic-rendered-ansi,artifacts,future-incompat",
            "--crate-type",
            "lib",
            "--emit=dep-info,metadata,link",
            "-C",
            "embed-bitcode=no",
            "-C",
            "debuginfo=2",
            "-C",
            "metadata=abc",
            "-C",
            "extra-filename=-abc",
            "--extern",
            &ext,
        ])
    }

    /// cargo's arguments for the bin `app` (unpacked debuginfo; packed on Windows, its only
    /// stable kind), which links `dep`'s rlib.
    fn bin_args(&self) -> Vec<String> {
        let ext = format!("dep={}", s(&self.deps().join("libdep-d1.rlib")));
        let split = match cfg!(windows) {
            true => "split-debuginfo=packed",
            false => "split-debuginfo=unpacked",
        };
        self.args(&[
            "--crate-name",
            "app",
            "--edition=2021",
            "src/main.rs",
            "--error-format=json",
            "--json=diagnostic-rendered-ansi,artifacts,future-incompat",
            "--crate-type",
            "bin",
            "--emit=dep-info,link",
            "-C",
            "debuginfo=2",
            "-C",
            split,
            "-C",
            "metadata=b1",
            "-C",
            "extra-filename=-b1",
            "--extern",
            &ext,
        ])
    }

    /// The wrapper's environment: cargo's variables, and `PATH` (and on Windows
    /// [`system_env`]) for the linker.
    fn env(&self) -> Vec<(String, String)> {
        let mut env = vec![
            ("CARGO_MANIFEST_DIR".into(), s(&self.ws)),
            ("CARGO_PKG_NAME".into(), "foo".into()),
            ("CARGO_CRATE_NAME".into(), "foo".into()),
            ("PATH".into(), std::env::var("PATH").unwrap()),
        ];
        env.extend(system_env());
        env
    }

    fn compile(&self, args: &[String]) -> Output {
        Command::new(&self.rustc)
            .args(args)
            .current_dir(&self.ws)
            .env_clear()
            .envs(self.env())
            .output()
            .unwrap()
    }

    fn unit(&self, args: &[String]) -> Unit {
        let mut parsed = parse(args, &self.ws);
        // As the daemon fills it in before a unit exists.
        parsed.target_cfg = Some(
            ToolchainCache::new()
                .target_cfg(&self.tc, &self.tc.host, &[], Path::new("/"))
                .unwrap(),
        );
        let env = self.env();
        let roots = Roots::of(&parsed, &env);
        Unit {
            args: parsed,
            tools: vec![self.rustc.clone()],
            env,
            roots,
            prekey: [0; 32],
            tc: self.tc.clone(),
        }
    }

    /// The job for `args`, its inputs proved held to the rig's peer.
    fn prepare(&self, args: &[String], link: Option<&LinkIdentity>) -> Prepared {
        let (unit, tc, hc) = (self.unit(args), &self.tc, &self.hc);
        let mut p = prepare(&unit, None, tc, hc, link, &[], u64::MAX).unwrap();
        prove_inputs(&mut p, &self.pw.client_node(), &self.peer.node);
        p
    }

    fn session(&self) -> Session {
        self.fwd
            .connect(Purpose::Job, self.pw.client_node(), PATIENCE)
            .unwrap_or_else(|e| panic!("job session: {e}"))
            .0
    }

    fn run(&self, p: &Prepared, sink: &mut Sink) -> RemoteResult {
        run(&mut self.session(), p, &self.store, PATIENCE, sink)
    }

    /// Put each output in place, as the leader would.
    fn restore(&self, outputs: &[RemoteOutput]) {
        for o in outputs {
            self.store
                .restore_blob(&o.digest, Path::new(&o.path), o.executable)
                .unwrap();
        }
    }

    fn state_dir(&self) -> PathBuf {
        self.p.join("state")
    }

    /// The peer's state dir as given and canonical: no remote output may name it (its scratch
    /// dirs are inside).
    fn needles(&self) -> Vec<Vec<u8>> {
        let d = self.state_dir();
        let mut v = vec![s(&d).into_bytes()];
        let c = s(&canon(&d)).into_bytes();
        if !v.contains(&c) {
            v.push(c);
        }
        v
    }

    fn scratch_root(&self) -> PathBuf {
        self.state_dir().join("scratch")
    }
}

/// `args` parsed as run in `cwd`.
fn parse(args: &[String], cwd: &Path) -> RustcArgs {
    let os: Vec<OsString> = args.iter().map(OsString::from).collect();
    match mmrc::args::parse(&os, cwd) {
        Parsed::Args(a) => a,
        other => panic!("unsupported command line: {other:?}"),
    }
}

/// `args` run in `cwd` with `env` as the wrapper sends them: its exact remap prefix
/// ([`mmrc::key::wrapper_remaps`], for `tc`) first.
fn with_prefix(
    tc: &Toolchain,
    args: Vec<String>,
    cwd: &Path,
    env: &[(String, String)],
) -> Vec<String> {
    let parsed = parse(&args, cwd);
    let roots = Roots::of(&parsed, env);
    let hash = Some(tc.commit.as_str()).filter(|h| is_commit_hash(h));
    let mut v: Vec<String> = wrapper_remaps(&parsed, &roots, Some(&tc.sysroot), hash)
        .into_iter()
        .map(|(from, to)| format!("--remap-path-prefix={}={to}", s(&from)))
        .collect();
    v.extend(args);
    v
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

/// Records what a remote job streams.
#[derive(Default)]
struct Sink {
    rmetas: Vec<(PathBuf, Vec<u8>, Vec<u8>)>,
    lines: Vec<(bool, Vec<u8>)>,
    on_rmeta: Option<Box<dyn FnMut()>>,
}

impl RemoteSink for Sink {
    fn rmeta(&mut self, path: &Path, dep_info: &[u8], data: &[u8]) -> io::Result<()> {
        self.rmetas
            .push((path.to_path_buf(), dep_info.to_vec(), data.to_vec()));
        if let Some(f) = &mut self.on_rmeta {
            f();
        }
        Ok(())
    }

    fn output_line(&mut self, stdout: bool, bytes: Vec<u8>) {
        self.lines.push((stdout, bytes));
    }

    fn progress(&mut self) {}
}

fn outputs(r: RemoteResult) -> Vec<RemoteOutput> {
    match r {
        RemoteResult::Success { outputs } => outputs,
        other => panic!("expected success, got {other:?}"),
    }
}

/// Move the `foo` outputs out of the target's deps dir into `to`.
fn move_foo(deps: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for name in ["libfoo-abc.rlib", "libfoo-abc.rmeta", "foo-abc.d"] {
        std::fs::rename(deps.join(name), to.join(name)).unwrap();
    }
}

#[test]
fn remote_compile_equivalent_to_local() {
    let r = Rig::new();
    let args = r.lib_args();
    let rust_src = r.tc.sysroot.join("lib/rustlib/src/rust");
    assert_eq!(
        args[0].starts_with(&format!("--remap-path-prefix={}=", s(&rust_src))),
        rust_src.is_dir(),
        "the rust-src remap leads when there is rust-src"
    );
    let out = r.compile(&args);
    assert!(out.status.success(), "local: {}", text(&out.stderr));
    assert!(
        contains(&out.stderr, b"unused_helper"),
        "a warning to compare"
    );
    let local = r.t.join("local");
    move_foo(&r.deps(), &local);

    let p = r.prepare(&args, None);
    let mut sink = Sink::default();
    r.restore(&outputs(r.run(&p, &mut sink)));
    let remote = r.t.join("remote");
    move_foo(&r.deps(), &remote);

    assert_eq!(sink.rmetas.len(), 1, "the rmeta streamed");
    assert_eq!(sink.rmetas[0].0, r.deps().join("libfoo-abc.rmeta"));
    assert_eq!(
        sink.rmetas[0].2,
        std::fs::read(remote.join("libfoo-abc.rmeta")).unwrap()
    );
    assert_equivalent(&remote, &local, &r.deps(), &r.needles());
    assert_same_streams(&sink.lines, &out.stdout, &out.stderr);
}

/// A peer whose toolchain has other std sources than the client's writes another crate hash than
/// the client would: its rmeta comes with the rest, not ahead of it.
#[test]
fn an_rmeta_of_other_std_sources_comes_with_the_rest() {
    let r = Rig::new();
    let args = r.lib_args();
    let mut p = r.prepare(&args, None);
    // They differ in rustc's own sources, not in std's: the peer looks for a toolchain that has
    // what the client's has, and a machine may hold one release both with and without std's.
    let rust_src = r.tc.sysroot.join("lib/rustlib/src/rust");
    let rustc_src = r.tc.sysroot.join("lib/rustlib/rustc-src/rust");
    let at = usize::from(rust_src.is_dir());
    if rustc_src.is_dir() {
        p.spec.args.remove(at);
    } else {
        let hash = "a".repeat(40);
        let remap = format!("--remap-path-prefix={}=/rustc-dev/{hash}", s(&rustc_src));
        p.spec.args.insert(at, remap);
    }
    let mut sink = Sink::default();
    r.restore(&outputs(r.run(&p, &mut sink)));
    assert_eq!(sink.rmetas.len(), 0, "sent ahead");
    for name in ["libfoo-abc.rlib", "libfoo-abc.rmeta", "foo-abc.d"] {
        assert!(r.deps().join(name).is_file(), "{name}");
    }
}

/// A job whose inputs and outputs move at each level (raw, zstd 1, 3, 6, 9) gives the same
/// outputs, byte for byte, and the same streamed rmeta; above raw the outputs cross in fewer
/// bytes than their plaintext.
#[test]
fn every_wire_level_gives_identical_outputs() {
    let r = Rig::new();
    let mut seen: Option<Vec<(String, [u8; 32])>> = None;
    for level in [0i8, 1, 3, 6, 9] {
        let mut p = r.prepare(&r.lib_args(), None);
        p.level = Some(level);
        p.spec.wire = Wire { level, threads: 2 };
        let store = Store::open(&r.t.join(format!("store-{level}")), u64::MAX).unwrap();
        let mut sink = Sink::default();
        let mut session = r.session();
        let mut phases = mmrc::remote::job_client::Phases::default();
        let res = mmrc::remote::job_client::run_held(
            &mut session,
            &p,
            &store,
            &mut store.pending(&[]),
            PATIENCE,
            &mut sink,
            &mut phases,
        );
        let outs = outputs(res);
        let mut got: Vec<(String, [u8; 32])> =
            outs.iter().map(|o| (o.path.clone(), o.digest)).collect();
        got.sort();
        for o in &outs {
            let mut b = Vec::new();
            io::Read::read_to_end(&mut store.open_blob(&o.digest).unwrap(), &mut b).unwrap();
            assert_eq!(*blake3::hash(&b).as_bytes(), o.digest, "level {level}");
        }
        assert_eq!(sink.rmetas.len(), 1, "level {level}: the rmeta streamed");
        if let Some(prev) = &seen {
            assert_eq!(&got, prev, "level {level}");
        }
        seen = Some(got);
        assert_eq!(phases.level, level);
        if level > 0 {
            assert!(
                phases.received < phases.received_plain,
                "level {level}: {} wire bytes for {} plain",
                phases.received,
                phases.received_plain
            );
        }
    }
}

/// A rustc that is done in a fraction of a second has its exit seen by the client in a
/// fraction of a second: the peer's watch of the job's CPU time ends with rustc.
#[test]
fn a_quick_remote_compile_ends_when_rustc_does() {
    let r = Rig::new();
    let args = r.args(&[
        "--crate-name",
        "quick",
        "--edition=2021",
        "dep/src/lib.rs",
        "--crate-type",
        "lib",
        "--emit=dep-info,metadata",
        "-C",
        "metadata=q1",
        "-C",
        "extra-filename=-q1",
    ]);
    let mut fastest = Duration::MAX;
    for _ in 0..3 {
        let p = r.prepare(&args, None);
        let mut phases = mmrc::remote::job_client::Phases::default();
        let res = mmrc::remote::job_client::run_held(
            &mut r.session(),
            &p,
            &r.store,
            &mut r.store.pending(&[]),
            PATIENCE,
            &mut Sink::default(),
            &mut phases,
        );
        outputs(res);
        fastest = fastest.min(phases.compile);
    }
    assert!(
        fastest < Duration::from_millis(900),
        "the quickest of three took {fastest:?} from Ready to Exit"
    );
}

/// A lib with unpacked debuginfo: on macOS its loose objects are members of its rlib, so
/// the client cuts them from the rlib instead of receiving them, and they equal a local
/// compile's byte for byte.
// Unix only: `-Csplit-debuginfo=unpacked` is unstable on Windows.
#[cfg(unix)]
#[test]
fn loose_objects_in_the_rlib_are_cut_from_it() {
    let r = Rig::new();
    let mut args = r.lib_args();
    args.extend(["-C".to_string(), "split-debuginfo=unpacked".to_string()]);
    let out = r.compile(&args);
    assert!(out.status.success(), "local: {}", text(&out.stderr));
    let local = r.t.join("local");
    std::fs::create_dir_all(&local).unwrap();
    for e in std::fs::read_dir(r.deps()).unwrap().flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if name.starts_with("foo-abc") || name.starts_with("libfoo-abc") {
            std::fs::rename(e.path(), local.join(&name)).unwrap();
        }
    }
    let p = r.prepare(&args, None);
    let mut phases = mmrc::remote::job_client::Phases::default();
    let res = mmrc::remote::job_client::run_held(
        &mut r.session(),
        &p,
        &r.store,
        &mut r.store.pending(&[]),
        PATIENCE,
        &mut Sink::default(),
        &mut phases,
    );
    let outs = outputs(res);
    let objects: Vec<&RemoteOutput> = outs.iter().filter(|o| o.path.ends_with(".o")).collect();
    if cfg!(target_os = "macos") {
        assert!(!objects.is_empty(), "no loose objects: {outs:?}");
    }
    let total: u64 = outs.iter().map(|o| o.size).sum();
    let cut: u64 = objects.iter().map(|o| o.size).sum();
    for o in &objects {
        assert!(o.within.is_some(), "{} is not in the rlib", o.path);
    }
    assert!(
        phases.received_plain + cut <= total,
        "received {} of {total} bytes, {cut} of them cut from the rlib",
        phases.received_plain
    );
    r.restore(&outs);
    for o in &outs {
        let name = Path::new(&o.path).file_name().unwrap();
        assert!(
            std::fs::read(&o.path).unwrap() == std::fs::read(local.join(name)).unwrap(),
            "{} differs from local",
            o.path
        );
    }
}

/// A linking job whose input (a 40 MiB rlib) and output (the bin holding its bytes) are each
/// cut halfway through the proxy: the peer keeps the input's part and the client the
/// output's, and each next attempt moves only the rest (on Windows the bin, linked again to
/// other bytes, comes whole); the bin runs and prints what a local one does.
#[test]
fn transfers_cut_halfway_resume_on_the_next_attempt() {
    const BIG: usize = 40 << 20;
    let link = mmrc::remote::platform::current()
        .link_identity(&[])
        .unwrap();
    let peer_link = link.clone();
    let (r, proxy) = Rig::proxied(move |o| {
        o.hooks.set_link_identity(peer_link);
    });
    let mut big = vec![0u8; BIG];
    getrandom::getrandom(&mut big).unwrap();
    let sum: u64 = big.iter().map(|b| u64::from(*b)).sum();
    // Not in the package, whose files may all be sent with the bin.
    let file = r.deps().join("big.bin");
    std::fs::write(&file, &big).unwrap();
    std::fs::write(
        r.ws.join("dep/src/lib.rs"),
        format!("{DEP_RS}pub static BIG: &[u8] = include_bytes!({file:?});\n"),
    )
    .unwrap();
    std::fs::write(
        r.ws.join("src/main.rs"),
        "fn main() { println!(\"{}\", dep::BIG.iter().map(|b| *b as u64).sum::<u64>()); }\n",
    )
    .unwrap();
    let out = r.compile(&r.dep_args());
    assert!(out.status.success(), "dep: {}", text(&out.stderr));
    let p = r.prepare(&r.bin_args(), Some(&link));
    let rlib = s(&r.deps().join("libdep-d1.rlib"));
    let input = p.spec.inputs.iter().find(|i| i.path == rlib).unwrap();
    let (rlib_digest, rlib_size) = (input.digest, input.size);
    assert!(rlib_size >= BIG as u64);
    let peer_store = r.peer.stores.store_at(&r.peer.opts.store_root).unwrap();
    let client = Some(r.pw.client_node());

    proxy.up(|pl| pl.cut_after = Some(rlib_size / 2));
    let cut = r.run(&p, &mut Sink::default());
    assert!(matches!(cut, RemoteResult::Failed(..)), "{cut:?}");
    let deadline = Instant::now() + HOOK_WAIT;
    let have = loop {
        let have = peer_store.partial_len(&rlib_digest, rlib_size, client);
        if have > 0 || Instant::now() > deadline {
            break have;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(
        have >= rlib_size / 2 - 4 * PARTIAL_STEP,
        "{have} of {rlib_size}"
    );

    let (up0, down0) = proxy.moved();
    proxy.down(|pl| pl.cut_after = Some(30 << 20));
    let cut = r.run(&p, &mut Sink::default());
    assert!(matches!(cut, RemoteResult::Failed(..)), "{cut:?}");
    let (up1, down1) = proxy.moved();
    assert!(
        up1 - up0 <= rlib_size - have + (2 << 20),
        "resent {} of the input's {rlib_size} after {have}",
        up1 - up0
    );
    assert!(up1 <= rlib_size * 115 / 100, "{up1} up in all");
    assert_eq!(peer_store.partial_len(&rlib_digest, rlib_size, client), 0);
    assert!(peer_store.has_blob_sized(&rlib_digest, rlib_size));
    assert!(down1 - down0 >= 30 << 20, "{} down: {cut:?}", down1 - down0);

    let outs = outputs(r.run(&p, &mut Sink::default()));
    let (_, down2) = proxy.moved();
    let app = format!("app-b1{}", std::env::consts::EXE_SUFFIX);
    let bin = outs.iter().find(|o| o.path.ends_with(&app)).unwrap();
    assert!(bin.size >= BIG as u64);
    if cfg!(windows) {
        // The peer links the bin again to other bytes (the MSVC linker stamps each link):
        // nothing of the cut pull is of it, and it comes whole.
        assert!(down2 - down1 <= bin.size * 115 / 100);
    } else {
        // What was on its way when the link was cut (the sockets' buffers: up to 10 MiB on a
        // busy machine) is pulled again, no more.
        let kept = (30 - 14) << 20;
        assert!(
            down2 - down1 <= bin.size - kept + (2 << 20),
            "pulled {} of the bin's {} again",
            down2 - down1,
            bin.size
        );
    }
    r.restore(&outs);
    let ran = Command::new(r.deps().join(&app)).output().unwrap();
    assert_eq!(text(&ran.stdout).trim(), sum.to_string());
    assert_eq!(r.store.partial_len(&bin.digest, bin.size, None), 0);
}

/// [`run_resumable`] of `p` on `r` over `session`, new sessions dialled through `r`'s link;
/// `hedge` asked before each wait. Returns the result and the sessions opened after the first.
fn resumable(
    r: &Rig,
    session: &mut Session,
    p: &Prepared,
    silence: Duration,
    give_up: Option<Instant>,
    hedge: &mut dyn FnMut() -> bool,
    sink: &mut Sink,
) -> (RemoteResult, u32, bool) {
    let (fwd, node) = (r.fwd.clone(), r.pw.client_node());
    let mut dial = || {
        (fwd.connect(Purpose::Job, node, Duration::from_secs(5)))
            .map(|s| s.0)
            .map_err(|e| io::Error::other(e.to_string()))
    };
    let mut redial = Redial {
        dial: &mut dial,
        give_up,
        hedge,
        redialed: 0,
        carried: (0, 0),
        lost: false,
    };
    let mut phases = mmrc::remote::job_client::Phases::default();
    let res = run_resumable(
        session,
        p,
        &r.store,
        &mut r.store.pending(&[]),
        silence,
        sink,
        &mut phases,
        &mut redial,
    );
    (res, redial.redialed, redial.lost)
}

/// A job whose session is cut once its rmeta streamed goes on over a new session: the peer
/// answers the reattach with what the client lacks, its rustc ran once, and the outputs
/// arrive whole.
#[test]
fn a_job_cut_while_it_runs_is_taken_up_again() {
    let (r, proxy) = Rig::proxied(|_| {});
    let proxy = Arc::new(proxy);
    let mut p = r.prepare(&r.lib_args(), None);
    p.spec.job = [9; 16];
    let mut sink = Sink::default();
    let cutter = proxy.clone();
    sink.on_rmeta = Some(Box::new(move || cutter.cut_all()));
    let mut session = r.session();
    let (res, redialed, lost) = resumable(
        &r,
        &mut session,
        &p,
        PATIENCE,
        None,
        &mut || false,
        &mut sink,
    );
    let outs = outputs(res);
    assert!(redialed >= 1 && !lost, "{redialed} {lost}");
    assert_eq!(r.peer.stats.served_jobs.load(Ordering::Relaxed), 1);
    assert_eq!(sink.rmetas.len(), 1, "the rmeta once");
    for o in &outs {
        assert!(r.store.has_blob_sized(&o.digest, o.size), "{}", o.path);
    }
}

/// A session that ended is dialled again before the job is given up for a slot that is free
/// here, or for its time: the peer has the work, and answers at once.
#[test]
fn a_job_cut_while_it_runs_is_not_given_up_for_a_free_slot_at_once() {
    let (r, proxy) = Rig::proxied(|_| {});
    let mut p = r.prepare(&r.lib_args(), None);
    p.spec.job = [10; 16];
    let mut sink = Sink {
        on_rmeta: Some(Box::new(move || proxy.cut_all())),
        ..Sink::default()
    };
    let (res, redialed, lost) = resumable(
        &r,
        &mut r.session(),
        &p,
        PATIENCE,
        None,
        &mut || true,
        &mut sink,
    );
    outputs(res);
    assert!(redialed == 1 && !lost, "{redialed} {lost}");
    assert_eq!(r.peer.stats.served_jobs.load(Ordering::Relaxed), 1);
}

/// A client busy with its own disk says nothing for a while between a job's results and the
/// pull of its outputs: the peer still has them for it.
#[test]
fn a_client_slow_to_take_a_jobs_outputs_gets_them() {
    // One that can be taken up again, and one that can't.
    for job in [[0; 16], [12; 16]] {
        let r = Rig::with(Config::default(), |o| {
            o.remote_silence = Duration::from_secs(1);
            o.detach_grace = Duration::from_millis(100);
        });
        let mut p = r.prepare(&r.lib_args(), None);
        p.spec = unpushed(&p.spec);
        p.spec.job = job;
        // The rmeta comes last before the outputs.
        let mut sink = Sink {
            on_rmeta: Some(Box::new(|| std::thread::sleep(Duration::from_secs(5)))),
            ..Sink::default()
        };
        for o in outputs(r.run(&p, &mut sink)) {
            assert!(r.store.has_blob_sized(&o.digest, o.size), "{}", o.path);
        }
    }
}

/// A job the peer can't go on with after `Ready` (its scratch dir is gone, so its rustc can't
/// start) is told to the client at once: on its own session, and on the next one when that
/// one broke before it could be told.
#[test]
fn a_job_that_fails_on_the_peer_is_told_at_once() {
    let (r, proxy) = Rig::proxied(|_| {});
    let proxy = Arc::new(proxy);
    for (n, cut) in [(1u8, false), (2, true)] {
        let (scratch, cutter) = (r.scratch_root(), proxy.clone());
        r.peer.opts.hooks.on(
            HookPoint::JobRunning,
            Arc::new(move || {
                if cut {
                    cutter.cut_all();
                }
                for d in std::fs::read_dir(&scratch).unwrap() {
                    std::fs::remove_dir_all(d.unwrap().path()).unwrap();
                }
            }),
        );
        let mut p = r.prepare(&r.lib_args(), None);
        p.spec.job = [n; 16];
        let mut session = r.session();
        let began = Instant::now();
        let (res, redialed, lost) = resumable(
            &r,
            &mut session,
            &p,
            Duration::from_secs(20),
            None,
            &mut || false,
            &mut Sink::default(),
        );
        let took = began.elapsed();
        assert!(
            matches!(&res, RemoteResult::Failed(FallbackReason::Refuse, why) if why.contains("rustc")),
            "cut {cut}: {res:?}"
        );
        assert!(
            !lost && (redialed > 0) == cut,
            "cut {cut}: {redialed} {lost}"
        );
        assert!(took < Duration::from_secs(15), "cut {cut}: {took:?}");
    }
}

/// A failed compile whose answer was lost on a way that went silent is told again to the
/// client that comes back for it, not compiled a second time.
#[test]
fn a_failed_jobs_answer_lost_on_the_way_is_told_again() {
    let (r, proxy) = Rig::proxied(|_| {});
    let proxy = Arc::new(proxy);
    std::fs::write(r.ws.join("src/lib.rs"), "pub fn f() -> u32 { \"no\" }\n").unwrap();
    let mut p = r.prepare(&r.lib_args(), None);
    p.spec.job = [3; 16];
    let dead = proxy.clone();
    r.peer.opts.hooks.on(
        HookPoint::JobRustcDone,
        Arc::new(move || dead.both(|pl| pl.blackhole = true)),
    );
    let mut session = r.session();
    let (res, redialed, lost) = resumable(
        &r,
        &mut session,
        &p,
        Duration::from_secs(4),
        None,
        &mut || {
            // The way answers again, without the connection that died on it.
            proxy.cut_all();
            proxy.both(|pl| pl.blackhole = false);
            false
        },
        &mut Sink::default(),
    );
    assert!(
        matches!(res, RemoteResult::Failed(FallbackReason::Exit, _)),
        "{res:?}"
    );
    assert!(redialed >= 1 && !lost, "{redialed} {lost}");
    assert_eq!(r.peer.stats.served_jobs.load(Ordering::Relaxed), 1);
}

/// A job sent again over another way while its first session, on a way that went silent as its
/// inputs went, still counts as receiving them: it takes the inputs over at once.
#[test]
fn a_job_sent_again_does_not_wait_for_its_dead_session() {
    let linker = mmrc::remote::platform::current()
        .link_identity(&[])
        .unwrap();
    let peer_linker = linker.clone();
    let (r, proxy) = Rig::proxied(move |o| {
        o.hooks.set_link_identity(peer_linker);
        // How long it takes the peer to learn that the first session is dead.
        o.remote_silence = Duration::from_secs(120);
    });
    let proxy = Arc::new(proxy);
    let other = Proxy::start(PeerWorld::address(&r.state_dir()));
    let link = link_via(
        &r.pw.client_dir(),
        CLIENT_HOST,
        &r.state_dir(),
        other.addr(),
    );
    let mut big = vec![0u8; 24 << 20];
    getrandom::getrandom(&mut big).unwrap();
    // Not in the package, whose files may all be sent with the bin.
    let file = r.deps().join("big.bin");
    std::fs::write(&file, &big).unwrap();
    std::fs::write(
        r.ws.join("dep/src/lib.rs"),
        format!("{DEP_RS}pub static BIG: &[u8] = include_bytes!({file:?});\n"),
    )
    .unwrap();
    std::fs::write(
        r.ws.join("src/main.rs"),
        "fn main() { println!(\"{}\", dep::BIG.len()); }\n",
    )
    .unwrap();
    let out = r.compile(&r.dep_args());
    assert!(out.status.success(), "dep: {}", text(&out.stderr));
    let mut p = r.prepare(&r.bin_args(), Some(&linker));
    p.spec.job = [4; 16];
    let node = r.pw.client_node();
    // Its writes fail after this long without progress.
    let (mut session, _) = (r.fwd)
        .connect(Purpose::Job, node, Duration::from_secs(10))
        .unwrap();
    // A slow way, so the inputs are on it when it goes silent.
    proxy.up(|pl| pl.rate = Some(16e6));
    let (from, dead) = (proxy.moved().0, proxy.clone());
    let deadline = Instant::now() + HOOK_WAIT;
    let silent = std::thread::spawn(move || {
        while dead.moved().0 < from + (4 << 20) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        dead.both(|pl| pl.blackhole = true);
    });
    let began = Instant::now();
    let mut dial = || {
        (link.connect(Purpose::Job, node, PATIENCE))
            .map(|s| s.0)
            .map_err(|e| io::Error::other(e.to_string()))
    };
    let mut redial = Redial {
        dial: &mut dial,
        give_up: None,
        hedge: &mut || false,
        redialed: 0,
        carried: (0, 0),
        lost: false,
    };
    let res = run_resumable(
        &mut session,
        &p,
        &r.store,
        &mut r.store.pending(&[]),
        Duration::from_secs(5),
        &mut Sink::default(),
        &mut Phases::default(),
        &mut redial,
    );
    let took = began.elapsed();
    silent.join().unwrap();
    assert_eq!(redial.redialed, 1);
    eprintln!("{} after {took:?}", res.word());
    outputs(res);
    assert!(took < Duration::from_secs(90), "{took:?}");
}

/// An offer whose sizes add up past what a u64 holds is one past the most a client may ship:
/// nothing of it is asked for, which is not the answer to blobs that are there already.
#[test]
fn an_offer_of_absurd_sizes_is_not_asked_for() {
    let r = Rig::new();
    let (mut s, _) = (r.fwd)
        .connect(Purpose::Push, r.pw.client_node(), PATIENCE)
        .unwrap();
    s.send(&PeerMsg::Offer {
        list: vec![([1; 32], u64::MAX), ([2; 32], 2)],
        proofs: Vec::new(),
    })
    .unwrap();
    let reply = loop {
        match s.recv(PATIENCE).unwrap() {
            PeerReply::Heartbeat => {}
            other => break other,
        }
    };
    assert_eq!(reply, PeerReply::Refuse(Refusal::Busy));
}

/// Job sessions opened ahead: once a job asked for one, the link opens sessions for the next
/// jobs, and through a 100 ms round trip the next job's session is there at once and runs it.
/// Idle sessions cut by the path leave the job that takes one to go on over a new session.
#[test]
fn job_sessions_opened_ahead_are_taken_at_once() {
    let (r, proxy) = Rig::proxied(|_| {});
    proxy.both(|q| q.delay = Duration::from_millis(50));
    let node = r.pw.client_node();
    let ready = |n: usize, at: &str| {
        let deadline = Instant::now() + PATIENCE;
        while r.fwd.warm_sessions() < n {
            assert!(Instant::now() < deadline, "never {n} sessions ahead {at}");
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    let t = Instant::now();
    drop(r.fwd.connect_job(node, PATIENCE).unwrap());
    let cold = t.elapsed();
    ready(1, "after the first");
    let t = Instant::now();
    let mut session = r.fwd.connect_job(node, PATIENCE).unwrap();
    let warm = t.elapsed();
    assert!(
        cold >= Duration::from_millis(300) && warm * 3 < cold,
        "a new session took {cold:?}, one opened ahead {warm:?}"
    );
    let p = r.prepare(&r.lib_args(), None);
    outputs(r_run(&r, &mut session, &p));

    // The next job asks again: sessions are opened ahead for the ones after it.
    drop(r.fwd.connect_job(node, PATIENCE).unwrap());
    // All of them: a dial the cut breaks says the peer is down, which is another matter.
    ready(mmrc::remote::transport::WARM_JOB_SESSIONS, "after a job");
    proxy.cut_all();
    let mut p = r.prepare(&r.lib_args(), None);
    p.spec.job = [8; 16];
    let mut session = r.fwd.connect_job(node, PATIENCE).unwrap();
    let (res, redialed, lost) = resumable(
        &r,
        &mut session,
        &p,
        PATIENCE,
        None,
        &mut || false,
        &mut Sink::default(),
    );
    outputs(res);
    assert!(redialed >= 1 && !lost, "{redialed} {lost}");
}

/// Job sessions opened ahead go when the machine wakes or its network changes: they may be
/// dead, and a job that takes a dead one waits out its silence.
#[test]
fn job_sessions_ahead_go_when_the_network_changes() {
    let (r, proxy) = Rig::proxied(|_| {});
    proxy.both(|q| q.delay = Duration::from_millis(50));
    drop(r.fwd.connect_job(r.pw.client_node(), PATIENCE).unwrap());
    let deadline = Instant::now() + PATIENCE;
    while r.fwd.warm_sessions() < 2 {
        assert!(Instant::now() < deadline, "never opened ahead");
        std::thread::sleep(Duration::from_millis(20));
    }
    r.fwd.network_changed();
    assert_eq!(r.fwd.warm_sessions(), 0);
}

/// The link keeps as many job sessions ready as jobs were in flight at once: five held, five
/// more are opened. Through a 100 ms round trip they are kept alive past
/// [`WARM_IDLE`], and one taken then runs a job.
#[test]
fn job_sessions_ahead_match_the_jobs_in_flight_and_stay_alive() {
    use mmrc::remote::transport::{KEEP_EVERY, WARM_IDLE};
    let (r, proxy) = Rig::proxied(|_| {});
    proxy.both(|q| q.delay = Duration::from_millis(50));
    let node = r.pw.client_node();
    let held: Vec<Session> = (0..5)
        .map(|_| r.fwd.connect_job(node, PATIENCE).unwrap())
        .collect();
    let deadline = Instant::now() + PATIENCE;
    while r.fwd.warm_sessions() < 5 {
        assert!(Instant::now() < deadline, "{} ready", r.fwd.warm_sessions());
        std::thread::sleep(Duration::from_millis(20));
    }
    drop(held);
    std::thread::sleep(WARM_IDLE + KEEP_EVERY);
    assert!(r.fwd.warm_sessions() >= 5, "{} kept", r.fwd.warm_sessions());
    // One opened now would take at least three round trips of 4 s.
    proxy.both(|q| q.delay = Duration::from_secs(2));
    let t = Instant::now();
    let mut session = r.fwd.connect_job(node, PATIENCE).unwrap();
    let took = t.elapsed();
    proxy.both(|q| q.delay = Duration::from_millis(50));
    assert!(took < Duration::from_secs(8), "{took:?}");
    let p = r.prepare(&r.lib_args(), None);
    outputs(r_run(&r, &mut session, &p));
}

/// A slow link opens job sessions before any job asks, and closes them when none does; a fast
/// link and a metered one open none. A job that finds one being dialed takes it as it opens.
#[test]
fn a_slow_link_opens_job_sessions_before_a_job_asks() {
    use mmrc::remote::paths::PathKind;
    use mmrc::remote::transport::{AHEAD_FOR, WARM_IDLE};
    let (r, proxy) = Rig::proxied(|_| {});
    let node = r.pw.client_node();
    let deadline = Instant::now() + PATIENCE;
    let wait = |what: &str, f: &dyn Fn() -> bool| {
        while !f() {
            assert!(Instant::now() < deadline, "never: {what}");
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    let up = |metered: bool| {
        let (dir, at) = (r.pw.client_dir(), proxy.addr());
        let l = link_with(&dir, CLIENT_HOST, &r.state_dir(), at, |o| {
            o.hooks.set_path_kind(at, PathKind::Routed, metered);
        });
        wait("the link up", &|| l.state() == LinkState::Up);
        l
    };
    // On a busy machine a dial over a fast link may be slow too.
    let fast = loop {
        let l = up(false);
        if !l.slow() {
            break l;
        }
        assert!(Instant::now() < deadline, "every dial slow");
    };
    fast.open_ahead(node, 3, AHEAD_FOR, PATIENCE);

    proxy.both(|q| q.delay = Duration::from_millis(150));
    let metered = up(true);
    let before = proxy.open();
    metered.open_ahead(node, 3, AHEAD_FOR, PATIENCE);
    let t = Instant::now();
    while t.elapsed() < Duration::from_secs(1) {
        assert!(proxy.open() <= before, "dialed over a metered way");
        std::thread::sleep(Duration::from_millis(5));
    }

    // One of its own takes at least three round trips, 900 ms. Tried again, for a busy machine.
    let mut waits = Vec::new();
    while waits
        .last()
        .is_none_or(|w| *w >= Duration::from_millis(850))
    {
        assert!(waits.len() < 10, "waited {waits:?}");
        let slow = up(false);
        assert_eq!(slow.warm_sessions(), 0);
        slow.open_ahead(node, 1, AHEAD_FOR, PATIENCE);
        // The later, the more of its dial is done, however slow the machine is.
        std::thread::sleep(Duration::from_millis(450 + 50 * waits.len() as u64));
        let t = Instant::now();
        drop(slow.connect_job(node, PATIENCE).unwrap());
        waits.push(t.elapsed());
        slow.stop();
    }

    let unused = up(false);
    unused.open_ahead(node, 3, Duration::from_secs(3), PATIENCE);
    wait("three ready", &|| unused.warm_sessions() == 3);
    let t = Instant::now();
    wait("closed", &|| unused.warm_sessions() == 0);
    assert!(t.elapsed() < WARM_IDLE, "closed after {:?}", t.elapsed());
    assert_eq!((fast.warm_sessions(), metered.warm_sessions()), (0, 0));
    for l in [fast, metered, unused] {
        l.stop();
    }
}

/// A member that refuses the sessions opened ahead of the jobs (it runs another version since)
/// is not dialed for them again and again: each dial would be refused too.
#[test]
fn a_refused_session_ahead_is_not_dialed_again() {
    let (r, proxy) = Rig::proxied(|_| {});
    let node = r.pw.client_node();
    let deadline = Instant::now() + PATIENCE;
    let wait = |what: &str, f: &dyn Fn() -> bool| {
        while !f() {
            assert!(Instant::now() < deadline, "never: {what}");
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    proxy.both(|q| q.delay = Duration::from_millis(150));
    drop(r.fwd.connect_job(node, PATIENCE).unwrap());
    wait("two ready", &|| r.fwd.warm_sessions() == 2);
    assert!(r.fwd.slow());
    // Known to be slow by now: these are kept ready.
    r.fwd
        .open_ahead(node, 2, mmrc::remote::transport::AHEAD_FOR, PATIENCE);
    r.peer.opts.hooks.set_peer_protocol(99);
    r.fwd.drop_ahead();
    let refused = || r.peer.stats.snapshot().version_mismatch;
    wait("a refusal", &|| refused() > 0);
    // Those dialed with it.
    std::thread::sleep(Duration::from_secs(2));
    let n = refused();
    std::thread::sleep(Duration::from_secs(8));
    assert_eq!(refused(), n, "dialed again");
}

/// Run `p` over `session` against `r`'s store.
fn r_run(r: &Rig, session: &mut Session, p: &Prepared) -> RemoteResult {
    run(session, p, &r.store, PATIENCE, &mut Sink::default())
}

/// A speculative job on a peer with one serve slot gives the slot up to a job that is not: its
/// rustc is killed and the client told `Preempted`, and the other job compiles. A second
/// speculative job finds the slot taken and is refused `Busy`.
#[test]
fn a_speculative_job_gives_its_slot_up_to_one_that_is_not() {
    let cfg = Config {
        cores: Some(4),
        serve_slots: Some(1),
        ..Config::default()
    };
    let r = Rig::with(cfg, |_| {});
    std::fs::write(r.ws.join("src/slow.rs"), SLOW_RS).unwrap();
    let slow_args = r.args(&[
        "--crate-name",
        "slow",
        "--edition=2021",
        "src/slow.rs",
        "--crate-type",
        "lib",
        "--emit=dep-info,metadata,link",
        "-C",
        "metadata=s1",
        "-C",
        "extra-filename=-s1",
    ]);
    let mut slow = r.prepare(&slow_args, None);
    slow.spec.speculative = true;
    std::thread::scope(|sc| {
        let first = sc.spawn(|| {
            let began = Instant::now();
            (r.run(&slow, &mut Sink::default()), began.elapsed())
        });
        let deadline = Instant::now() + PATIENCE;
        while r.peer.admission.remote_available() > 0 {
            assert!(
                Instant::now() < deadline,
                "the speculative job never started"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        std::thread::sleep(Duration::from_millis(500));
        match r.run(&slow, &mut Sink::default()) {
            RemoteResult::Busy => {}
            other => panic!("a second speculative job: {other:?}"),
        }
        let p = r.prepare(&r.lib_args(), None);
        let outs = outputs(r.run(&p, &mut Sink::default()));
        assert!(!outs.is_empty());
        let (res, took) = first.join().unwrap();
        match res {
            RemoteResult::Failed(FallbackReason::Refuse, t) => {
                assert!(t.contains("needed the slot"), "{t}")
            }
            other => panic!("the speculative job: {other:?}"),
        }
        assert!(took < Duration::from_secs(30), "{took:?}");
    });
    assert_eq!(r.peer.stats.served_preempted.load(Ordering::Relaxed), 1);
    assert_eq!(r.peer.stats.served_jobs.load(Ordering::Relaxed), 1);
}

/// With the path dead and new sessions refused, the job is given up after its tries, by its
/// deadline; a hedge that says so gives it up at the first break.
#[test]
fn a_dead_path_gives_the_job_up_by_its_deadline() {
    let (r, proxy) = Rig::proxied(|_| {});
    let mut p = r.prepare(&r.lib_args(), None);
    p.spec.job = [5; 16];
    for hedged in [false, true] {
        let mut session = (0..50)
            .find_map(|_| {
                let s = r.fwd.connect(Purpose::Job, r.pw.client_node(), PATIENCE);
                s.map_err(|_| std::thread::sleep(Duration::from_millis(100)))
                    .ok()
            })
            .expect("a job session")
            .0;
        proxy.both(|pl| pl.blackhole = true);
        proxy.refuse(true);
        let began = Instant::now();
        let give_up = began + Duration::from_secs(if hedged { 120 } else { 4 });
        let (res, redialed, lost) = resumable(
            &r,
            &mut session,
            &p,
            Duration::from_secs(1),
            Some(give_up),
            &mut || hedged,
            &mut Sink::default(),
        );
        let took = began.elapsed();
        assert!(matches!(res, RemoteResult::Failed(..)), "{res:?}");
        assert!(lost && redialed == 0, "{redialed} {lost}");
        assert!(took < Duration::from_secs(60), "{took:?}");
        proxy.cut_all();
        proxy.both(|pl| pl.blackhole = false);
        proxy.refuse(false);
        p.spec.job[0] += 1;
    }
}

/// An rmeta too large for one peer frame streams in parts, and equals a local compile's.
#[test]
fn rmeta_over_a_frame_streams_in_parts() {
    let r = Rig::new();
    std::fs::create_dir_all(r.ws.join("big")).unwrap();
    std::fs::write(r.ws.join("big/big.bin"), vec![0u8; 10 << 20]).unwrap();
    std::fs::write(
        r.ws.join("big/lib.rs"),
        "pub const BIG: &[u8] = include_bytes!(\"big.bin\");\n",
    )
    .unwrap();
    let args = r.args(&[
        "--crate-name",
        "big",
        "--edition=2021",
        "big/lib.rs",
        "--error-format=json",
        "--json=diagnostic-rendered-ansi,artifacts,future-incompat",
        "--crate-type",
        "lib",
        "--emit=dep-info,metadata",
        "-C",
        "metadata=g1",
        "-C",
        "extra-filename=-g1",
    ]);
    let out = r.compile(&args);
    assert!(out.status.success(), "local: {}", text(&out.stderr));
    let rmeta = r.deps().join("libbig-g1.rmeta");
    let local = std::fs::read(&rmeta).unwrap();
    assert!(
        local.len() > PEER_MAX_FRAME,
        "an rmeta of {} bytes fits a frame",
        local.len()
    );
    std::fs::remove_file(&rmeta).unwrap();

    let p = r.prepare(&args, None);
    let mut sink = Sink::default();
    r.restore(&outputs(r.run(&p, &mut sink)));
    assert_eq!(sink.rmetas.len(), 1, "streamed in parts");
    assert!(
        sink.rmetas[0].2 == local,
        "the streamed rmeta differs from local"
    );
    assert!(
        std::fs::read(&rmeta).unwrap() == local,
        "differs from local"
    );
}

/// A target dir spelled another way in the request (`//t/./debug/deps`): the roots
/// are lexical, the wrapper prefix names them so, and the peer maps scratch back to the
/// request's spelling: output, `.d` and streams equal a local compile's.
#[test]
fn target_dir_spelled_otherwise_equivalent_to_local() {
    let r = Rig::new();
    let deps = s(&r.deps());
    let spelled = format!("{}//t/./debug/deps", s(r.t.parent().unwrap()));
    let body: Vec<String> = r
        .lib_args()
        .into_iter()
        .filter(|a| !a.starts_with("--remap-path-prefix="))
        .map(|a| a.replace(&deps, &spelled))
        .collect();
    assert!(body.iter().any(|a| a.contains("//t/./debug/deps")));
    let args = with_prefix(&r.tc, body, &r.ws, &r.env());
    let u = r.unit(&args);
    assert_eq!(u.roots.target.as_deref(), Some(r.t.as_path()));
    assert!(u.roots.spellings().next().is_some(), "{:?}", u.roots);
    let out = r.compile(&args);
    assert!(out.status.success(), "local: {}", text(&out.stderr));
    let local = r.t.join("local");
    move_foo(&r.deps(), &local);

    let p = r.prepare(&args, None);
    let mut sink = Sink::default();
    r.restore(&outputs(r.run(&p, &mut sink)));
    let remote = r.t.join("remote");
    move_foo(&r.deps(), &remote);
    assert_equivalent(&remote, &local, &r.deps(), &r.needles());
    assert_same_streams(&sink.lines, &out.stdout, &out.stderr);
}

/// The edit-and-rebuild loop. `foo` was built locally, so its previous outputs sit in
/// its `-L dependency=` dir; the rebuild after an edit compiles on the peer (they are not
/// shipped, and the view's read-only files never stand where rustc writes) and its outputs
/// equal a local compile of the edit.
#[test]
fn remote_rebuild_of_a_built_lib_equivalent_to_local() {
    let r = Rig::new();
    let args = r.lib_args();
    let out = r.compile(&args);
    assert!(out.status.success(), "first build: {}", text(&out.stderr));
    std::fs::write(
        r.ws.join("src/lib.rs"),
        format!("{LIB_RS}pub fn more() -> u32 {{ 7 }}\n"),
    )
    .unwrap();

    let p = r.prepare(&args, None);
    let own = r.deps().join("libfoo-abc.rmeta");
    assert!(own.is_file(), "the previous build's rmeta is there");
    assert!(
        !p.spec.inputs.iter().any(|i| Path::new(&i.path) == own),
        "the unit's own rmeta is an output, not shipped"
    );
    let mut sink = Sink::default();
    let res = r.run(&p, &mut sink);
    let msgs: Vec<String> = sink.lines.iter().map(|(_, l)| text(l)).collect();
    let outs = match res {
        RemoteResult::Success { outputs } => outputs,
        other => panic!("expected a remote success, got {other:?}; streamed: {msgs:?}"),
    };
    r.restore(&outs);
    let remote = r.t.join("remote");
    move_foo(&r.deps(), &remote);

    let out = r.compile(&args);
    assert!(out.status.success(), "local rebuild: {}", text(&out.stderr));
    let local = r.t.join("local");
    move_foo(&r.deps(), &local);

    assert_equivalent(&remote, &local, &r.deps(), &r.needles());
    assert_same_streams(&sink.lines, &out.stdout, &out.stderr);
}

/// A proc-macro (a dylib: its name needs the target's cfg, on the peer too) rebuilt after
/// a local build left its own dylib in the deps dir.
/// - Eligibility: on macOS a proc macro without an install name is not remote-eligible (its
///   install name, `LC_ID_DYLIB`, is then its absolute path, so a peer's would name the scratch
///   dir); with the wrapper's `@rpath` one, and on Linux, it runs remotely and its outputs
///   equal a local compile's, byte for byte.
/// - The peer knows the dylib is an output, whatever the client decided: the job sent by hand
///   (on macOS without an install name, prepared as if for another platform, past
///   eligibility) ends in a verdict naming the dylib: on macOS the scan's discard.
#[test]
fn proc_macro_rebuild_outputs_known_on_peer() {
    let link = mmrc::remote::platform::current()
        .link_identity(&[])
        .unwrap();
    let peer_link = link.clone();
    let r = Rig::with(Config::default(), move |o| {
        o.hooks.set_link_identity(peer_link);
    });
    std::fs::create_dir_all(r.ws.join("pm/src")).unwrap();
    let pm_rs = "use proc_macro::TokenStream;\n\
                 #[proc_macro]\n\
                 pub fn seven(_: TokenStream) -> TokenStream { \"7\".parse().unwrap() }\n";
    std::fs::write(r.ws.join("pm/src/lib.rs"), pm_rs).unwrap();
    let args = r.args(&[
        "--crate-name",
        "pm",
        "--edition=2021",
        "pm/src/lib.rs",
        "--crate-type",
        "proc-macro",
        "--emit=dep-info,link",
        "-C",
        "prefer-dynamic",
        "-C",
        "embed-bitcode=no",
        "-C",
        "metadata=p1",
        "-C",
        "extra-filename=-p1",
        "--extern",
        "proc_macro",
    ]);
    let out = r.compile(&args);
    assert!(out.status.success(), "first build: {}", text(&out.stderr));
    let own = r.deps().join(format!("{DLL_PREFIX}pm-p1.{DLL_EXTENSION}"));
    assert!(own.is_file());
    std::fs::write(
        r.ws.join("pm/src/lib.rs"),
        format!("{pm_rs}#[proc_macro]\npub fn eight(_: TokenStream) -> TokenStream {{ \"8\".parse().unwrap() }}\n"),
    )
    .unwrap();

    let unit = r.unit(&args);
    let prep = |u: &Unit| prepare(u, None, &r.tc, &r.hc, Some(&link), &[], u64::MAX);
    if cfg!(target_os = "macos") {
        assert_eq!(
            prep(&unit).unwrap_err(),
            NotEligible("a dynamic library on a macOS peer")
        );
        // Past eligibility: the unit as if its target (so the peer) were Linux.
        let mut u = unit.clone();
        u.args.target_cfg = Some(Arc::new(
            TargetCfg::parse("target_os=\"linux\"\ntarget_family=\"unix\"\n").unwrap(),
        ));
        let p = prep(&u).unwrap();
        match peer_verdict(&mut r.session(), &p, &r.store) {
            Err(discarded) => assert!(discarded.contains(&s(&own)), "{discarded}"),
            Ok(outs) => panic!("expected the dylib's scan hit, got outputs {outs:?}"),
        }
    }
    // The install name the wrapper gives an Apple proc macro.
    let mut args = args;
    if cfg!(target_os = "macos") {
        args.extend(["-C", "link-arg=-Wl,-install_name,@rpath/libpm-p1.dylib"].map(String::from));
    }
    let unit = r.unit(&args);
    let p = prep(&unit).unwrap();
    assert!(p.spec.links);
    assert!(
        !p.spec.inputs.iter().any(|i| Path::new(&i.path) == own),
        "its own dylib is an output, not shipped"
    );
    let outs = peer_verdict(&mut r.session(), &p, &r.store).unwrap();
    assert!(
        outs.iter().any(|o| Path::new(&o.path) == own),
        "the peer names the dylib: {outs:?}"
    );
    let mut sink = Sink::default();
    let outs = outputs(r.run(&p, &mut sink));
    r.restore(&outs);
    let names = [
        format!("{DLL_PREFIX}pm-p1.{DLL_EXTENSION}"),
        "pm-p1.d".to_string(),
    ];
    let take = |to: &Path| {
        std::fs::create_dir_all(to).unwrap();
        for n in &names {
            std::fs::rename(r.deps().join(n), to.join(n)).unwrap();
        }
    };
    let remote = r.t.join("remote");
    take(&remote);
    let out = r.compile(&args);
    assert!(out.status.success(), "local rebuild: {}", text(&out.stderr));
    let local = r.t.join("local");
    take(&local);
    assert_equivalent(&remote, &local, &r.deps(), &r.needles());
    assert_same_streams(&sink.lines, &out.stdout, &out.stderr);
}

/// A build script's compile (a host executable, with cargo's flags for one: no debuginfo,
/// stripped of it) runs on a peer of this host and writes what it writes here, byte for byte.
#[test]
fn build_script_compile_equivalent_to_local() {
    let link = mmrc::remote::platform::current()
        .link_identity(&[])
        .unwrap();
    let peer_link = link.clone();
    let r = Rig::with(Config::default(), move |o| {
        o.hooks.set_link_identity(peer_link);
    });
    std::fs::create_dir_all(r.ws.join("bs")).unwrap();
    std::fs::write(
        r.ws.join("bs/build.rs"),
        "fn main() {\n    println!(\"cargo:rustc-env=SEEN={}\", std::env::var(\"OUT_DIR\").unwrap_or_default());\n}\n",
    )
    .unwrap();
    let args = r.args(&[
        "--crate-name",
        "build_script_build",
        "--edition=2021",
        "bs/build.rs",
        "--crate-type",
        "bin",
        "--emit=dep-info,link",
        "-C",
        "embed-bitcode=no",
        "-C",
        "strip=debuginfo",
        "-C",
        "metadata=b1",
        "-C",
        "extra-filename=-b1",
    ]);
    let unit = r.unit(&args);
    let p = prepare(&unit, None, &r.tc, &r.hc, Some(&link), &[], u64::MAX).unwrap();
    assert!(p.spec.links);
    let mut sink = Sink::default();
    let outs = outputs(r.run(&p, &mut sink));
    r.restore(&outs);
    let mut names = vec![
        format!("build_script_build-b1{}", std::env::consts::EXE_SUFFIX),
        "build_script_build-b1.d".to_string(),
    ];
    if cfg!(windows) {
        names.push("build_script_build-b1.pdb".to_string());
    }
    let take = |to: &Path| {
        std::fs::create_dir_all(to).unwrap();
        for n in &names {
            std::fs::rename(r.deps().join(n), to.join(n)).unwrap();
        }
    };
    let remote = r.t.join("remote");
    take(&remote);
    let out = r.compile(&args);
    assert!(out.status.success(), "local: {}", text(&out.stderr));
    let local = r.t.join("local");
    take(&local);
    assert_equivalent(&remote, &local, &r.deps(), &r.needles());
    assert_same_streams(&sink.lines, &out.stdout, &out.stderr);
}

/// A dependency of a dependency whose rlib holds a stub for its metadata (`-Z
/// embed-metadata=no`, as cargo's `-Z no-embed-metadata` gives) goes to the peer with its rmeta:
/// a bin links there. An rlib with its metadata goes alone.
#[test]
fn an_rlib_without_its_metadata_goes_with_its_rmeta() {
    let link = mmrc::remote::platform::current()
        .link_identity(&[])
        .unwrap();
    let peer_link = link.clone();
    let r = Rig::with(Config::default(), move |o| {
        o.hooks.set_link_identity(peer_link);
    });
    let mut stub = r.dep_args();
    stub.extend(["-Z".into(), "embed-metadata=no".into()]);
    let mut c = Command::new(&r.rustc);
    c.args(&stub).current_dir(&r.ws).env_clear().envs(r.env());
    let o = c.env("RUSTC_BOOTSTRAP", "1").output().unwrap();
    assert!(o.status.success(), "{}", text(&o.stderr));
    let o = r.compile(&r.lib_args());
    assert!(o.status.success(), "{}", text(&o.stderr));
    std::fs::create_dir_all(r.ws.join("two")).unwrap();
    std::fs::write(r.ws.join("two/main.rs"), "use foo as _;\nfn main() {}\n").unwrap();
    let ext = format!("foo={}", s(&r.deps().join("libfoo-abc.rlib")));
    let args = r.args(&[
        "--crate-name",
        "two",
        "--edition=2021",
        "two/main.rs",
        "--crate-type",
        "bin",
        "--emit=dep-info,link",
        "-C",
        "metadata=t1",
        "-C",
        "extra-filename=-t1",
        "--extern",
        &ext,
    ]);
    let p = r.prepare(&args, Some(&link));
    let ships = |n: &str| p.spec.inputs.iter().any(|i| i.path.ends_with(n));
    outputs(r.run(&p, &mut Sink::default()));
    assert!(ships("libdep-d1.rlib") && ships("libdep-d1.rmeta"));
    assert!(ships("libfoo-abc.rlib") && !ships("libfoo-abc.rmeta"));
}

/// A peer's `Success` that lacks an expected output is a failure, built locally. The
/// peer here really answers so: the job it gets emits no `link` (no rlib), while the client
/// expects the unit's rlib.
#[test]
fn success_missing_an_output_falls_back() {
    let r = Rig::new();
    let mut p = r.prepare(&r.lib_args(), None);
    let rlib = r.deps().join("libfoo-abc.rlib");
    assert!(p.expected.contains(&rlib));
    for a in &mut p.spec.args {
        if a == "--emit=dep-info,metadata,link" {
            *a = "--emit=dep-info,metadata".to_string();
        }
    }
    let outs = peer_verdict(&mut r.session(), &p, &r.store).unwrap();
    assert!(!outs.is_empty(), "the peer succeeded");
    assert!(!outs.iter().any(|o| Path::new(&o.path) == rlib), "{outs:?}");
    match r.run(&p, &mut Sink::default()) {
        RemoteResult::Failed(FallbackReason::Scan, msg) => {
            assert!(msg.contains(&s(&rlib)), "{msg}")
        }
        other => panic!("expected a fallback, got {other:?}"),
    }
}

/// Run `p` over `session` by hand, past any client check: the peer's outputs (pulled into
/// `store`), or the text of its discard.
fn peer_verdict(
    session: &mut Session,
    p: &Prepared,
    store: &Store,
) -> Result<Vec<RemoteOutput>, String> {
    session.send(&PeerMsg::Job(unpushed(&p.spec))).unwrap();
    loop {
        match session.recv(PATIENCE).unwrap() {
            PeerReply::Need(list) => {
                let list = digests(list);
                for d in &list {
                    send_file(session, *d, &p.sources[d]);
                }
            }
            PeerReply::Outputs(outs) => {
                let ds: Vec<([u8; 32], u64)> = outs.iter().map(|o| (o.digest, o.size)).collect();
                pull(session, &ds, store, PATIENCE, Wire::default())
                    .unwrap_or_else(|e| panic!("pull: {e:?}"));
                session.send(&PeerMsg::Done).unwrap();
                return Ok(outs);
            }
            PeerReply::Discarded(m) => return Err(m),
            PeerReply::Refuse(why) => panic!("refused: {why:?}"),
            _ => {}
        }
    }
}

#[test]
fn remote_dep_info_and_artifact_lines_name_client_paths() {
    let r = Rig::new();
    let p = r.prepare(&r.lib_args(), None);
    let mut sink = Sink::default();
    let outs = outputs(r.run(&p, &mut sink));
    let scratch = s(&canon(r.scratch_root())).into_bytes();
    let target = s(&r.t).into_bytes();

    let d = outs.iter().find(|o| o.path.ends_with(".d")).expect("a .d");
    assert_eq!(d.path, s(&r.deps().join("foo-abc.d")));
    let mut blob = Vec::new();
    io::Read::read_to_end(&mut r.store.open_blob(&d.digest).unwrap(), &mut blob).unwrap();
    assert!(contains(&blob, &target), "{}", text(&blob));
    assert!(!contains(&blob, &scratch), "{}", text(&blob));
    assert!(!contains(&blob, b"/scratch/"), "{}", text(&blob));
    assert_eq!(sink.rmetas[0].1, blob, "the streamed .d is the stored one");

    let artifacts: Vec<PathBuf> = sink
        .lines
        .iter()
        .filter_map(|(_, l)| is_artifact_line(l))
        .map(|(p, _)| p)
        .collect();
    assert_eq!(
        artifacts,
        [
            r.deps().join("foo-abc.d"),
            r.deps().join("libfoo-abc.rmeta"),
            r.deps().join("libfoo-abc.rlib"),
        ]
    );
    for (_, l) in &sink.lines {
        assert!(!contains(l, &scratch), "{}", text(l));
    }
}

/// The rmeta streams while the peer is still busy: its `BeforeJobOutput` hook waits for the
/// sink to have it.
#[test]
fn rmeta_streamed_before_exit() {
    let (tx, rx) = mpsc::channel::<()>();
    let rx = Mutex::new(rx);
    let timed_out = Arc::new(AtomicBool::new(false));
    let flag = timed_out.clone();
    let r = Rig::with(Config::default(), move |o| {
        o.hooks.on(
            HookPoint::BeforeJobOutput,
            Arc::new(move || {
                if rx.lock().unwrap().recv_timeout(HOOK_WAIT).is_err() {
                    flag.store(true, Ordering::SeqCst);
                }
            }),
        );
    });
    let events = Arc::new(Mutex::new(Vec::new()));
    let ev = events.clone();
    let mut sink = Sink {
        on_rmeta: Some(Box::new(move || {
            ev.lock().unwrap().push("rmeta");
            let _ = tx.send(());
        })),
        ..Sink::default()
    };
    let p = r.prepare(&r.lib_args(), None);
    let res = r.run(&p, &mut sink);
    events.lock().unwrap().push("returned");
    outputs(res);
    assert!(
        !timed_out.load(Ordering::SeqCst),
        "the hook waited {HOOK_WAIT:?} for the rmeta"
    );
    assert_eq!(*events.lock().unwrap(), ["rmeta", "returned"]);
}

/// A crate that bakes `CARGO_MANIFEST_DIR` would carry the scratch dir; its
/// rmeta never streams and the result is discarded.
#[test]
fn manifest_dir_baked_rmeta_not_streamed_and_discarded() {
    let r = Rig::new();
    std::fs::write(
        r.ws.join("src/lib.rs"),
        "pub const DIR: &str = env!(\"CARGO_MANIFEST_DIR\");\n",
    )
    .unwrap();
    let p = r.prepare(&r.lib_args(), None);
    let mut sink = Sink::default();
    match r.run(&p, &mut sink) {
        RemoteResult::Failed(FallbackReason::Scan, msg) => {
            assert!(msg.contains("scratch"), "{msg}")
        }
        other => panic!("expected a scan failure, got {other:?}"),
    }
    assert!(sink.rmetas.is_empty(), "no rmeta streamed");
}

/// `env!("CARGO_MANIFEST_DIR")` in a fn body lands in the rlib's code and the crate's hash,
/// not in the rmeta's bytes: the rmeta alone would pass the scan yet differ from a local
/// compile's, so it does not stream, and the result is discarded.
#[test]
fn manifest_dir_in_fn_body_rmeta_not_streamed() {
    let r = Rig::new();
    std::fs::write(
        r.ws.join("src/lib.rs"),
        "pub fn dir() -> &'static str { env!(\"CARGO_MANIFEST_DIR\") }\n",
    )
    .unwrap();
    let p = r.prepare(&r.lib_args(), None);
    let mut sink = Sink::default();
    match r.run(&p, &mut sink) {
        RemoteResult::Failed(FallbackReason::Scan, msg) => {
            assert!(msg.contains("libfoo-abc.rlib"), "{msg}")
        }
        other => panic!("expected a scan failure, got {other:?}"),
    }
    assert!(sink.rmetas.is_empty(), "no rmeta streamed");
}

/// The rmeta streams at rustc's metadata artifact line: the client has it while the peer's
/// rustc still runs (the peer waits after rustc's output ends until the client has it).
#[test]
fn rmeta_streams_while_rustc_runs() {
    let (tx, rx) = mpsc::channel::<()>();
    let rx = Mutex::new(rx);
    let timed_out = Arc::new(AtomicBool::new(false));
    let flag = timed_out.clone();
    let r = Rig::with(Config::default(), move |o| {
        o.hooks.on(
            HookPoint::JobRustcDone,
            Arc::new(move || {
                if rx.lock().unwrap().recv_timeout(HOOK_WAIT).is_err() {
                    flag.store(true, Ordering::SeqCst);
                }
            }),
        );
    });
    let mut sink = Sink {
        on_rmeta: Some(Box::new(move || {
            let _ = tx.send(());
        })),
        ..Sink::default()
    };
    let p = r.prepare(&r.lib_args(), None);
    outputs(r.run(&p, &mut sink));
    assert!(
        !timed_out.load(Ordering::SeqCst),
        "the rmeta came only after rustc's output ended"
    );
    assert_eq!(sink.rmetas.len(), 1);
}

/// A served job takes no memory the peer counts on top of what its rustc holds: once that has
/// exited, the whole headroom is there again though the job still holds its slot.
#[test]
fn a_served_jobs_memory_goes_with_its_rustc() {
    let state: Arc<std::sync::OnceLock<std::sync::Weak<State>>> = Arc::default();
    let seen = Arc::new(Mutex::new(None));
    let (st, s2) = (state.clone(), seen.clone());
    let r = Rig::with(Config::default(), move |o| {
        o.hooks.on(
            HookPoint::JobRustcDone,
            Arc::new(move || {
                let adm = &st.get().unwrap().upgrade().unwrap().admission;
                *s2.lock().unwrap() = Some((adm.summary().remote_in_use, adm.mem_headroom()));
            }),
        );
    });
    state.set(Arc::downgrade(&r.peer)).unwrap();
    let p = r.prepare(&r.lib_args(), None);
    outputs(r.run(&p, &mut Sink::default()));
    let idle = r.peer.admission.mem_headroom();
    assert_eq!(*seen.lock().unwrap(), Some((1, idle)));
}

/// A remap the wrapper did not add makes the unit run locally.
#[test]
fn user_remap_runs_locally() {
    let r = Rig::new();
    let mut args = r.lib_args();
    args.push(format!(
        "--remap-path-prefix={}=/mine",
        s(&r.ws.join("src"))
    ));
    let u = r.unit(&args);
    assert_eq!(
        eligible(&u, &r.tc).unwrap_err(),
        NotEligible("a --remap-path-prefix of the user's")
    );
    let err = prepare(&u, None, &r.tc, &r.hc, None, &[], u64::MAX).unwrap_err();
    assert_eq!(err, NotEligible("a --remap-path-prefix of the user's"));
}

/// The arguments cargo gives a registry-style crate `reg` whose package dir is `pkg` (crate
/// root absolute, the package dir as rustc's cwd), with `env` and the wrapper's prefix.
fn registry_args(r: &Rig, pkg: &Path, env: &[(String, String)]) -> Vec<String> {
    let deps = s(&r.deps());
    let args: Vec<String> = [
        "--crate-name",
        "reg",
        "--edition=2021",
        &s(&pkg.join("src/lib.rs")),
        "--error-format=json",
        "--json=diagnostic-rendered-ansi,artifacts,future-incompat",
        "--crate-type",
        "lib",
        "--emit=dep-info,metadata,link",
        "-C",
        "embed-bitcode=no",
        "-C",
        "debuginfo=2",
        "-C",
        "metadata=r1",
        "-C",
        "extra-filename=-r1",
        "--out-dir",
        &deps,
        "-L",
        &format!("dependency={deps}"),
    ]
    .map(String::from)
    .to_vec();
    with_prefix(&r.tc, args, pkg, env)
}

/// A registry-style package `reg-1.0.0` under `home` (a `CARGO_HOME`, or any dir), with a
/// warning to compare and a `file!()` of its root.
fn registry_package(home: &Path) -> PathBuf {
    // Part by part: cargo names it with the system's own separator only.
    let pkg = [
        "registry",
        "src",
        "index.crates.io-1949cf8c6b5b557f",
        "reg-1.0.0",
    ]
    .iter()
    .fold(home.to_path_buf(), |p, part| p.join(part));
    std::fs::create_dir_all(pkg.join("src")).unwrap();
    std::fs::write(
        pkg.join("src/lib.rs"),
        format!("{DEP_RS}pub const F: &str = file!();\nfn unused_reg() {{}}\n"),
    )
    .unwrap();
    pkg
}

/// The environment cargo gives `reg` (in package dir `pkg`) with `CARGO_HOME` = `home`.
fn registry_env(r: &Rig, pkg: &Path, home: &Path) -> Vec<(String, String)> {
    vec![
        ("CARGO_MANIFEST_DIR".to_string(), s(pkg)),
        ("CARGO_PKG_NAME".into(), "reg".into()),
        ("CARGO_HOME".into(), s(home)),
        ("PATH".into(), r.env()[3].1.clone()),
    ]
    .into_iter()
    .chain(system_env())
    .collect()
}

/// A registry crate (crate root under `CARGO_HOME`, its package dir as cwd). The
/// wrapper's prefix remaps `CARGO_HOME` to itself, so rustc marks its paths remapped here as on
/// the peer (which maps its scratch dir back to them): the remote output, `.d` and streams
/// equal a local compile's.
#[test]
fn registry_crate_under_cargo_home_equivalent_to_local() {
    package_equivalent_to_local("cargo-home");
}

/// So is a package outside the workspace and `CARGO_HOME` (a path dependency, a vendored
/// crate), whose dir the prefix remaps to itself.
#[test]
fn package_outside_the_workspace_equivalent_to_local() {
    package_equivalent_to_local("elsewhere");
}

/// One in a git checkout, whose paths are all kept.
#[test]
fn package_of_another_checkout_equivalent_to_local() {
    package_equivalent_to_local("repo/crates/a");
}

/// The package under `at` in the test's root, `CARGO_HOME` being `cargo-home` there.
fn package_equivalent_to_local(at: &str) {
    let r = Rig::new();
    let root = canon(r.pw.root.path());
    let home = root.join("cargo-home");
    std::fs::create_dir_all(root.join("repo/.git")).unwrap();
    // Part by part, as in [`registry_package`].
    let pkg = registry_package(&at.split('/').fold(root.clone(), |p, part| p.join(part)));
    let env = registry_env(&r, &pkg, &home);
    let args = registry_args(&r, &pkg, &env);
    let repo = root.join("repo");
    let kept = match at {
        "cargo-home" => &home,
        _ if at.starts_with("repo/") => &repo,
        _ => &pkg,
    };
    let elem = format!("--remap-path-prefix={}={}", s(kept), s(kept));
    assert!(args.contains(&elem), "its paths stay as they are: {args:?}");
    let parsed = parse(&args, &pkg);
    let roots = Roots::of(&parsed, &env);
    assert_eq!(roots.src, None, "an absolute crate root has no checkout");
    let unit = Unit {
        args: parsed,
        tools: vec![r.rustc.clone()],
        env: env.clone(),
        roots,
        prekey: [0; 32],
        tc: r.tc.clone(),
    };
    assert_eq!(eligible(&unit, &r.tc), Ok(()));

    let out = Command::new(&r.rustc)
        .args(&args)
        .current_dir(&pkg)
        .env_clear()
        .envs(env.iter().cloned())
        .output()
        .unwrap();
    assert!(out.status.success(), "local: {}", text(&out.stderr));
    assert!(contains(&out.stderr, b"unused_reg"), "a warning to compare");
    let names = ["libreg-r1.rlib", "libreg-r1.rmeta", "reg-r1.d"];
    let take = |to: &Path| {
        std::fs::create_dir_all(to).unwrap();
        for n in names {
            std::fs::rename(r.deps().join(n), to.join(n)).unwrap();
        }
    };
    let local = r.t.join("local-reg");
    take(&local);
    let has = |f: &str, b: &[u8]| contains(&std::fs::read(local.join(f)).unwrap(), b);
    assert!(has("libreg-r1.rlib", s(&pkg).as_bytes()), "named as itself");

    let p = prepare(&unit, None, &r.tc, &r.hc, None, &[], u64::MAX).unwrap();
    let mut sink = Sink::default();
    r.restore(&outputs(r.run(&p, &mut sink)));
    let remote = r.t.join("remote-reg");
    take(&remote);
    assert_equivalent(&remote, &local, &r.deps(), &r.needles());
    assert_same_streams(&sink.lines, &out.stdout, &out.stderr);
}

/// A crate root outside `CARGO_HOME`, the checkout, the target dir and rustc's own dir stays
/// local: the wrapper does not remap its paths.
#[test]
fn crate_root_outside_its_dir_runs_locally() {
    let r = Rig::new();
    let root = canon(r.pw.root.path());
    let pkg = registry_package(&root.join("elsewhere"));
    let env = registry_env(&r, &pkg, &root.join("cargo-home"));
    let cwd = root.join("another");
    let args = registry_args(&r, &pkg, &env);
    let prefix = args.iter().take_while(|a| a.starts_with("--remap")).count();
    let args = with_prefix(&r.tc, args[prefix..].to_vec(), &cwd, &env);
    let parsed = parse(&args, &cwd);
    let roots = Roots::of(&parsed, &env);
    let u = Unit {
        args: parsed,
        tools: vec![r.rustc.clone()],
        env,
        roots,
        prekey: [0; 32],
        tc: r.tc.clone(),
    };
    let want = NotEligible("sources outside its checkout or package dir");
    assert_eq!(eligible(&u, &r.tc).unwrap_err(), want);
}

/// A diagnostic pointing into std renders the same on the peer as here,
/// byte for byte, stdout and stderr.
#[test]
fn std_span_diagnostic_equivalent_to_local() {
    let r = Rig::new();
    std::fs::write(r.ws.join("src/lib.rs"), STD_SPAN_RS).unwrap();
    let args = r.lib_args();
    let out = r.compile(&args);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stderr));
    if r.tc.sysroot.join("lib/rustlib/src/rust").is_dir() {
        let rustc = format!("/rustc/{}/library/", r.tc.commit);
        assert!(contains(&out.stderr, rustc.as_bytes()), "a std span");
    }
    let p = r.prepare(&args, None);
    let mut sink = Sink::default();
    match r.run(&p, &mut sink) {
        RemoteResult::Failed(FallbackReason::Exit, _) => {}
        other => panic!("expected Exit, got {other:?}"),
    }
    assert_same_streams(&sink.lines, &out.stdout, &out.stderr);
}

/// The peer's toolchain is a copy of this one at another path
/// (a rustup dir); output, `.d`, stdout and stderr equal a local compile's, and none names
/// the peer's sysroot.
// Unix only: the toolchain is copied by `cp` (clones or hard links).
#[cfg(unix)]
#[test]
fn peer_sysroot_elsewhere_equivalent_to_local() {
    let r = Rig::new();
    let sysroot = r.tc.sysroot.canonicalize().unwrap();
    let (_copy, rustup) = copy_toolchain(&sysroot, &r.tc.host, &hex(&r.tc.fingerprint));
    let copy_rustc = rustup.join(format!("toolchains/x-{}/bin/rustc", r.tc.host));
    let home = std::env::home_dir().unwrap();
    let copy_tc = ToolchainCache::new()
        .get(&[copy_rustc], &[("HOME".into(), s(&home))], &home)
        .unwrap();
    assert_ne!(copy_tc.sysroot, r.tc.sysroot);
    assert_eq!(
        copy_tc.fingerprint, r.tc.fingerprint,
        "the copy is the same toolchain"
    );
    let p2 = r.pw.peer("elsewhere", "min_free_bytes = 0\n");
    let empty_brew = r.pw.root.path().join("elsewhere-brew");
    std::fs::create_dir_all(&empty_brew).unwrap();
    r.pw.pair(&p2);
    let _daemon = Killed(r.pw.start_daemon(
        &p2,
        &[
            ("HOMEBREW_PREFIX", empty_brew.to_str().unwrap()),
            ("RUSTUP_HOME", rustup.to_str().unwrap()),
        ],
    ));
    let fwd = r.pw.link(&p2);
    let session = || {
        fwd.connect(Purpose::Job, r.pw.client_node(), PATIENCE)
            .unwrap()
            .0
    };
    let mut needles = vec![s(&rustup).into_bytes(), s(&p2.join("state")).into_bytes()];
    let canon = s(&p2.join("state").canonicalize().unwrap()).into_bytes();
    needles.push(canon);

    // A lib: every output and both streams.
    let args = r.lib_args();
    let out = r.compile(&args);
    assert!(out.status.success(), "local: {}", text(&out.stderr));
    let local = r.t.join("local");
    move_foo(&r.deps(), &local);
    let p = r.prepare(&args, None);
    let mut sink = Sink::default();
    r.restore(&outputs(run(
        &mut session(),
        &p,
        &r.store,
        PATIENCE,
        &mut sink,
    )));
    let remote = r.t.join("remote");
    move_foo(&r.deps(), &remote);
    assert_equivalent(&remote, &local, &r.deps(), &needles);
    assert_same_streams(&sink.lines, &out.stdout, &out.stderr);

    // A diagnostic with a std span.
    std::fs::write(r.ws.join("src/lib.rs"), STD_SPAN_RS).unwrap();
    let out = r.compile(&args);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stderr));
    let p = r.prepare(&args, None);
    let mut sink = Sink::default();
    match run(&mut session(), &p, &r.store, PATIENCE, &mut sink) {
        RemoteResult::Failed(FallbackReason::Exit, _) => {}
        other => panic!("expected Exit, got {other:?}"),
    }
    assert_same_streams(&sink.lines, &out.stdout, &out.stderr);
}

/// A copy of the toolchain at `sysroot` (its `bin` and `lib`, all a compile reads) as rustup
/// toolchain `<copy>/rustup/toolchains/x-<host>`: (its dir, the rustup home). Made from
/// [`shared_toolchain`] under cargo's temp dir for tests (never the system temp dir, which may
/// be a small tmpfs): a clone on macOS, hard links on Linux (most of its file systems cannot
/// clone, and a sysroot is hundreds of MB), so each run copies nothing.
#[cfg(unix)]
fn copy_toolchain(sysroot: &Path, host: &str, fp: &str) -> (tempfile::TempDir, PathBuf) {
    let shared = shared_toolchain(sysroot, fp);
    let dir = tempfile::Builder::new()
        .prefix("mmrc-t7-tc")
        .tempdir_in(env!("CARGO_TARGET_TMPDIR"))
        .unwrap();
    let rustup = dir.path().canonicalize().unwrap().join("rustup");
    let dst = rustup.join(format!("toolchains/x-{host}"));
    std::fs::create_dir_all(dst.parent().unwrap()).unwrap();
    common::harness::link_dir(&shared, &dst);
    // Finder metadata macOS may have left in the kept copy since: not the real toolchain's.
    remove_named(&dst, ".DS_Store");
    (dir, rustup)
}

/// Remove every file named `name` under `dir`.
#[cfg(unix)]
fn remove_named(dir: &Path, name: &str) {
    for e in std::fs::read_dir(dir).unwrap() {
        let e = e.unwrap();
        let t = e.file_type().unwrap();
        if t.is_dir() {
            remove_named(&e.path(), name);
        } else if e.file_name() == name {
            std::fs::remove_file(e.path()).unwrap();
        }
    }
}

/// One copy of the toolchain at `sysroot` (fingerprint `fp`), its `bin` and `lib` with
/// symlinks followed (a toolchain may link out of its dir: Homebrew's `rust-objcopy`), made
/// once under cargo's temp dir for tests and kept for later runs.
#[cfg(unix)]
fn shared_toolchain(sysroot: &Path, fp: &str) -> PathBuf {
    let base = PathBuf::from(env!("CARGO_TARGET_TMPDIR"));
    let dir = base.join(format!("mmrc-job-sysroot-{fp}"));
    if dir.join("bin/rustc").is_file() {
        return dir;
    }
    let tmp = base.join(format!("mmrc-job-sysroot-tmp-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    for sub in ["bin", "lib"] {
        let to = tmp.join(sub);
        let cp = |clone: bool| {
            let mut cp = Command::new("cp");
            cp.args(["-R", "-L"]);
            if clone {
                cp.arg(if cfg!(target_os = "macos") {
                    "-c"
                } else {
                    "--reflink=auto"
                });
            }
            let ok = cp
                .arg(sysroot.join(sub))
                .arg(&to)
                .status()
                .unwrap()
                .success();
            if !ok {
                let _ = std::fs::remove_dir_all(&to);
            }
            ok
        };
        assert!(cp(true) || cp(false), "copying the toolchain's {sub}");
    }
    // Another test process may have made it meanwhile: theirs stays.
    if std::fs::rename(&tmp, &dir).is_err() {
        let _ = std::fs::remove_dir_all(&tmp);
    }
    dir
}

/// Kills the child on drop.
#[cfg(unix)]
struct Killed(mmrc::spawn::LongChild);

#[cfg(unix)]
impl Drop for Killed {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Run `p` over `session` by hand: answer `Need` from `p.sources`, read up to `Outputs`, call
/// `between`, pull every output into `store` and send `Done`. Returns the blobs every `Need`
/// asked for and the outputs.
fn by_hand(
    session: &mut Session,
    p: &Prepared,
    store: &Store,
    between: impl FnOnce(),
) -> (Vec<[u8; 32]>, Vec<RemoteOutput>) {
    session.send(&PeerMsg::Job(unpushed(&p.spec))).unwrap();
    by_hand_sent(session, p, store, between)
}

/// [`by_hand`] for a job already sent.
fn by_hand_sent(
    session: &mut Session,
    p: &Prepared,
    store: &Store,
    between: impl FnOnce(),
) -> (Vec<[u8; 32]>, Vec<RemoteOutput>) {
    let mut needed = Vec::new();
    loop {
        match session.recv(PATIENCE).unwrap() {
            PeerReply::Need(list) => {
                let list = digests(list);
                for d in &list {
                    send_file(session, *d, &p.sources[d]);
                }
                needed.extend(list);
            }
            PeerReply::Exit { code } => assert_eq!(code, 0),
            PeerReply::Outputs(outs) => {
                between();
                let ds: Vec<([u8; 32], u64)> = outs.iter().map(|o| (o.digest, o.size)).collect();
                pull(session, &ds, store, PATIENCE, Wire::default())
                    .unwrap_or_else(|e| panic!("pull: {e:?}"));
                session.send(&PeerMsg::Done).unwrap();
                return (needed, outs);
            }
            PeerReply::Discarded(m) => panic!("discarded: {m}"),
            PeerReply::Refuse(why) => panic!("refused: {why:?}"),
            _ => {}
        }
    }
}

/// A clippy unit's fingerprint is over `[clippy-driver, rustc]`; the peer finds that
/// tool set and runs clippy.
#[test]
fn clippy_unit_runs_on_peer() {
    let r = Rig::new();
    let clippy = r.rustc.with_file_name("clippy-driver");
    if !clippy.is_file() {
        mmrc::test_util::skip(&format!("no clippy-driver next to {}", r.rustc.display()));
        return;
    }
    let tools = vec![clippy, r.rustc.clone()];
    let home = std::env::home_dir().unwrap();
    let tc = ToolchainCache::new()
        .get(&tools, &[("HOME".into(), s(&home))], &home)
        .unwrap();
    assert_ne!(tc.fingerprint, r.tc.fingerprint);
    let mut u = r.unit(&r.lib_args());
    u.tools = tools;
    let p = prepare(&u, None, &tc, &r.hc, None, &[], u64::MAX).unwrap();
    assert!(p.spec.clippy);
    outputs(r.run(&p, &mut Sink::default()));
    let served = r.peer.stats.served_toolchains.lock().unwrap().clone();
    assert!(
        served.contains_key(&hex(&tc.fingerprint)[..12]),
        "{served:?}"
    );
}

/// A workspace member's clippy reads the workspace root's `clippy.toml` (above
/// its `CARGO_MANIFEST_DIR`, so the walk of that dir doesn't find it). The job ships it, so the
/// peer's clippy fails the unit as this machine's does, never passing it under a key that
/// hashed the config.
#[test]
fn clippy_reads_the_workspace_config_on_peer() {
    let r = Rig::new();
    let clippy = r.rustc.with_file_name("clippy-driver");
    if !clippy.is_file() {
        mmrc::test_util::skip(&format!("no clippy-driver next to {}", r.rustc.display()));
        return;
    }
    let src = "pub fn home() -> Option<String> { std::env::var(\"HOME\").ok() }\n";
    std::fs::write(r.ws.join("src/lib.rs"), src).unwrap();
    let conf = r.ws.join("clippy.toml");
    std::fs::write(&conf, "disallowed-methods = [\"std::env::var\"]\n").unwrap();
    let tools = vec![clippy, r.rustc.clone()];
    let home = std::env::home_dir().unwrap();
    let tc = ToolchainCache::new()
        .get(&tools, &[("HOME".into(), s(&home))], &home)
        .unwrap();
    let mut args = r.lib_args();
    args.extend(["-D".to_string(), "clippy::disallowed-methods".to_string()]);
    let mut u = r.unit(&args);
    u.tools = tools.clone();
    // The member's own dir: the config lies above it.
    let member = r.ws.join("src");
    for (k, v) in &mut u.env {
        if k == "CARGO_MANIFEST_DIR" {
            *v = s(&member);
        }
    }
    let here = Command::new(&tools[0])
        .arg(&r.rustc)
        .args(&args)
        .current_dir(&r.ws)
        .env_clear()
        .envs(u.env.clone())
        .output()
        .unwrap();
    assert!(!here.status.success(), "the config's lint fails it here");
    let p = prepare(&u, None, &tc, &r.hc, None, &[], u64::MAX).unwrap();
    assert!(p.spec.inputs.iter().any(|i| i.path == s(&conf)), "shipped");
    match r.run(&p, &mut Sink::default()) {
        RemoteResult::Failed(FallbackReason::Exit, _) => {}
        other => panic!("the peer's clippy must fail it too: {other:?}"),
    }
}

/// A peer's input blob cut short (a crash before the store's data reached the disk) counts as
/// missing: the peer asks for it again and compiles the real input, never the stub.
#[test]
fn truncated_input_blob_is_pulled_again() {
    let r = Rig::new();
    let p = r.prepare(&r.lib_args(), None);
    outputs(r.run(&p, &mut Sink::default()));
    let root = s(&r.ws.join("src/lib.rs"));
    let lib_rs = p
        .spec
        .inputs
        .iter()
        .find(|i| i.path == root)
        .unwrap()
        .digest;
    let peer_store = r.peer.stores.store_at(&r.peer.opts.store_root).unwrap();
    let blob = peer_store.blob_file_for_tests(&lib_rs);
    let full = std::fs::metadata(&blob).unwrap().len();
    mmrc::sys::fs::set_mode(&blob, 0o644).unwrap();
    std::fs::OpenOptions::new()
        .write(true)
        .open(&blob)
        .unwrap()
        .set_len(full / 2)
        .unwrap();
    assert!(peer_store.has_blob(&lib_rs), "there, cut short");
    let again = outputs(r.run(&p, &mut Sink::default()));
    assert!(!again.is_empty());
    assert_eq!(
        std::fs::metadata(&blob).unwrap().len(),
        full,
        "pulled again whole"
    );
}

/// Inputs the client predicts the peer lacks go right behind the job: the peer answers `Had`
/// for those it held already, and its first `Need` asks for nothing. Predictions that named
/// blobs the peer held lose the trust, and the next job sends nothing ahead. A job refused
/// after its blobs were sent ahead still gets the refusal.
#[test]
fn inputs_go_ahead_of_need() {
    let r = Rig::new();
    let holds = Arc::new(Holds::default());
    holds.learn(1, 1);
    let mut p = r.prepare(&r.lib_args(), None);
    choose_ahead(&mut p, holds.clone(), &|_| false);
    let distinct: std::collections::HashSet<_> = p.spec.inputs.iter().map(|i| i.digest).collect();
    assert_eq!(p.spec.ahead.len(), distinct.len(), "every input goes ahead");

    let mut session = r.session();
    session.send(&PeerMsg::Job(unpushed(&p.spec))).unwrap();
    for d in &p.spec.ahead {
        send_file(&mut session, *d, &p.sources[d]);
    }
    let had = loop {
        match session.recv(PATIENCE).unwrap() {
            PeerReply::Heartbeat | PeerReply::Load(_) => {}
            r => break r,
        }
    };
    assert_eq!(had, PeerReply::Had(vec![]));
    let (needed, outs) = by_hand_sent(&mut session, &p, &r.store, || {});
    assert!(needed.is_empty(), "nothing left to need: {needed:?}");
    assert!(!outs.is_empty());

    // The peer has them all now: sent ahead again, they were had, and the trust goes.
    let mut p = r.prepare(&r.lib_args(), None);
    choose_ahead(&mut p, holds.clone(), &|_| false);
    assert!(!p.spec.ahead.is_empty());
    outputs(r.run(&p, &mut Sink::default()));
    assert!(!holds.trusted(), "the peer had what was predicted lacking");
    assert!(
        distinct.iter().all(|d| holds.has(d)),
        "its inputs are known held"
    );
    let mut p = r.prepare(&r.lib_args(), None);
    choose_ahead(&mut p, holds.clone(), &|_| false);
    assert!(p.spec.ahead.is_empty() && p.predicted.is_empty());

    // Refused for a toolchain it lacks, after the blobs ahead: the refusal comes.
    let mut p = r.prepare(&r.lib_args(), None);
    p.spec.toolchain = [9; 32];
    p.spec.ahead = distinct.iter().copied().collect();
    let mut session = r.session();
    session.send(&PeerMsg::Job(p.spec.clone())).unwrap();
    for d in &p.spec.ahead {
        send_file(&mut session, *d, &p.sources[d]);
    }
    loop {
        match session.recv(PATIENCE).unwrap() {
            PeerReply::Refuse(_) => break,
            PeerReply::Heartbeat | PeerReply::Load(_) => {}
            other => panic!("not refused: {other:?}"),
        }
    }
}

/// The first `Need` of a job sent as `spec` on a session of its own, then cancelled.
fn first_need(r: &Rig, spec: &JobSpec) -> Vec<([u8; 32], u64)> {
    let mut session = r.session();
    session.send(&PeerMsg::Job(spec.clone())).unwrap();
    loop {
        match session.recv(PATIENCE).unwrap() {
            PeerReply::Need(list) => {
                session.send(&PeerMsg::Cancel).unwrap();
                return list;
            }
            PeerReply::Heartbeat => {}
            other => panic!("{other:?}"),
        }
    }
}

/// An input the client only names, with no proof or one that does not hold, is asked for as if
/// the peer lacked it: its answer is the one it gave before it held any, and the job is not
/// compiled without the bytes. The client's proof, or its bytes sent, are taken.
#[test]
fn inputs_only_named_are_asked_for_as_if_lacked() {
    let r = Rig::new();
    let p = r.prepare(&r.lib_args(), None);
    let mut unproved = p.spec.clone();
    for i in &mut unproved.inputs {
        i.proof = Default::default();
    }
    let lacking = first_need(&r, &unproved);
    let distinct: std::collections::HashSet<_> = p.spec.inputs.iter().map(|i| i.digest).collect();
    assert_eq!(lacking.len(), distinct.len(), "the peer holds none");
    assert_eq!(first_need(&r, &p.spec), lacking, "proved, but not there");

    let peer_store = r.peer.stores.store_at(&r.peer.opts.store_root).unwrap();
    let mut held = peer_store.pending(&[]);
    for f in p.sources.values() {
        held.put_blob(f).unwrap();
    }
    assert_eq!(first_need(&r, &p.spec), vec![], "proved and there");
    let (me, peer) = (r.pw.client_node(), r.peer.node);
    // The proofs of others' machines, and what the digest alone gives.
    let mut to_another = r.prepare(&r.lib_args(), None);
    prove_inputs(&mut to_another, &me, &[3; 16]);
    let mut from_another = r.prepare(&r.lib_args(), None);
    prove_inputs(&mut from_another, &[3; 16], &peer);
    let mut from_digest = p.spec.clone();
    for i in &mut from_digest.inputs {
        i.proof = mmrc::remote::basis::Prover::new(&me, &peer).proof(&i.digest);
    }
    for spec in [
        &unproved,
        &to_another.spec,
        &from_another.spec,
        &from_digest,
    ] {
        assert_eq!(first_need(&r, spec), lacking);
    }
    // One of them unproved: that one alone.
    let mut one = p.spec.clone();
    let lib = s(&r.ws.join("src/lib.rs"));
    let i = one.inputs.iter_mut().find(|i| i.path == lib).unwrap();
    i.proof[0] ^= 1;
    let lib = i.digest;
    assert_eq!(first_need(&r, &one), vec![(lib, 0)]);

    // Sent, they are taken, and the job runs.
    let mut p = p;
    p.spec = unproved;
    let (needed, outs) = by_hand(&mut r.session(), &p, &r.store, || {});
    assert_eq!(needed.len(), lacking.len());
    assert!(!outs.is_empty());
}

/// A blob sent ahead that the peer holds, but that came against a blob the client only names,
/// is not named in `Had`: it did not come, and is asked for as if the peer lacked it.
#[test]
fn a_blob_ahead_that_did_not_come_is_not_had() {
    let r = Rig::new();
    let mut p = r.prepare(&r.lib_args(), None);
    let peer_store = r.peer.stores.store_at(&r.peer.opts.store_root).unwrap();
    let mut held = peer_store.pending(&[]);
    for f in p.sources.values() {
        held.put_blob(f).unwrap();
    }
    let lib = s(&r.ws.join("src/lib.rs"));
    let i = (p.spec.inputs.iter_mut()).find(|i| i.path == lib).unwrap();
    i.proof = Default::default();
    let (d, size) = (i.digest, i.size);
    p.spec.ahead = vec![d];
    let mut session = r.session();
    session.send(&PeerMsg::Job(unpushed(&p.spec))).unwrap();
    // The blob as a range of itself: right, if the peer looked.
    session
        .send(&PeerMsg::Blob {
            digest: d,
            offset: 0,
            enc: Enc::Ref {
                base: d,
                at: 0,
                len: size as u32,
            },
            data: vec![],
            last: true,
        })
        .unwrap();
    let mut had = None;
    loop {
        match session.recv(PATIENCE).unwrap() {
            PeerReply::Had(list) => had = Some(list),
            PeerReply::Need(list) => {
                assert_eq!(had, Some(vec![]));
                assert_eq!(list, vec![(d, 0)]);
                break;
            }
            PeerReply::Heartbeat => {}
            other => panic!("{other:?}"),
        }
    }
}

/// An offered blob the client only names is asked for as if the peer lacked it, and so is one
/// another machine sent part of; proved held, or this machine's own part, it is not.
#[test]
fn offers_only_named_are_asked_for_as_if_lacked() {
    let r = Rig::new();
    let peer_store = r.peer.stores.store_at(&r.peer.opts.store_root).unwrap();
    let mut data = vec![0u8; 2 * PARTIAL_STEP as usize + 5];
    getrandom::getrandom(&mut data).unwrap();
    let file = r.t.join("offered");
    std::fs::write(&file, &data).unwrap();
    let mut held = peer_store.pending(&[]);
    let (whole, n) = (held.put_blob(&file).unwrap(), data.len() as u64);
    data[0] ^= 1;
    let cut = *blake3::hash(&data).as_bytes();
    let (me, peer) = (r.pw.client_node(), r.peer.node);
    let part = |from| {
        let mut w = (peer_store.blob_writer_from(cut, n, 0, Some(from))).unwrap();
        w.write(&data[..PARTIAL_STEP as usize]).unwrap();
    };
    part([3; 16]);
    let mark = mmrc::remote::basis::marks_of(&[whole], &|_| std::fs::File::open(&file))[&whole];
    let proof = mmrc::remote::basis::Prover::new(&me, &peer).proof(&mark);
    let offer = |list: Vec<([u8; 32], u64)>, proofs: Vec<([u8; 32], [u8; 16])>| {
        let ask = || PeerMsg::Offer {
            list: list.clone(),
            proofs: proofs.clone(),
        };
        let mut s = r.fwd.connect(Purpose::Push, me, PATIENCE).unwrap().0;
        s.send(&ask()).unwrap();
        let deadline = Instant::now() + PATIENCE;
        loop {
            match s.recv(PATIENCE).unwrap() {
                // The session before is not seen to have ended yet: it would bring them.
                PeerReply::Need(list) if list.is_empty() && Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(20));
                    s.send(&ask()).unwrap();
                }
                PeerReply::Need(mut list) => {
                    list.sort_unstable();
                    return list;
                }
                PeerReply::Heartbeat => {}
                other => panic!("{other:?}"),
            }
        }
    };
    let mut both = vec![(whole, 0), (cut, 0)];
    both.sort_unstable();
    let list = vec![(whole, n), (cut, n)];
    assert_eq!(offer(list.clone(), vec![]), both);
    assert_eq!(offer(list.clone(), vec![(whole, [0; 16])]), both);
    assert_eq!(offer(list.clone(), vec![(whole, proof)]), vec![(cut, 0)]);
    part(me);
    assert_eq!(offer(list, vec![(whole, proof)]), vec![(cut, PARTIAL_STEP)]);
}

/// A job session's pulls get the job's outputs only: another blob the peer holds is missing.
#[test]
fn a_jobs_pulls_get_its_outputs_only() {
    let r = Rig::new();
    let p = r.prepare(&r.lib_args(), None);
    let peer_store = r.peer.stores.store_at(&r.peer.opts.store_root).unwrap();
    let mut held = peer_store.pending(&[]);
    let secret = r.t.join("other");
    std::fs::write(&secret, "another client's source").unwrap();
    let d = held.put_blob(&secret).unwrap();
    let mut session = r.session();
    session.send(&PeerMsg::Job(unpushed(&p.spec))).unwrap();
    let outs = loop {
        match session.recv(PATIENCE).unwrap() {
            PeerReply::Need(list) => {
                for d in digests(list) {
                    send_file(&mut session, d, &p.sources[&d]);
                }
            }
            PeerReply::Outputs(outs) => break outs,
            PeerReply::Discarded(m) => panic!("discarded: {m}"),
            PeerReply::Refuse(why) => panic!("refused: {why:?}"),
            _ => {}
        }
    };
    let wire = Wire::default();
    match pull(&mut session, &[(d, 23)], &r.store, PATIENCE, wire) {
        Err(PullError::Missing(x)) => assert_eq!(x, d),
        other => panic!("{other:?}"),
    }
    let all: Vec<([u8; 32], u64)> = outs.iter().map(|o| (o.digest, o.size)).collect();
    pull(&mut session, &all, &r.store, PATIENCE, wire).unwrap();
    session.send(&PeerMsg::Done).unwrap();
}

/// `foo`'s source with `n` functions besides `answer`, which adds `k`: large enough that its
/// rlib goes in chunks of its own.
fn big_lib(n: usize, k: u32) -> String {
    let mut src = format!("pub fn answer() -> u32 {{ dep::dep_value() + {k} }}\n");
    for i in 0..n {
        src.push_str(&format!(
            "pub fn f{i}(x: u64) -> u64 {{ x.wrapping_mul({i}).rotate_left({}) ^ {i} }}\n",
            i % 63 + 1
        ));
    }
    src
}

/// Run `p` with its rmeta streamed: its outputs, and the bytes its outputs took on the wire
/// beyond the rmeta.
fn run_counted(r: &Rig, p: &Prepared) -> (Vec<RemoteOutput>, u64) {
    let (outs, phases) = run_phases(r, p);
    (outs, phases.pulled)
}

/// Run `p`: its outputs, and where its time and bytes went.
fn run_phases(r: &Rig, p: &Prepared) -> (Vec<RemoteOutput>, Phases) {
    let mut phases = Phases::default();
    let res = run_held(
        &mut r.session(),
        p,
        &r.store,
        &mut r.store.pending(&[]),
        PATIENCE,
        &mut Sink::default(),
        &mut phases,
    );
    (outputs(res), phases)
}

/// Name the earlier versions of `p`'s outputs the client holds, and prove them and the bases
/// of its inputs to the rig's peer.
fn name_bases(r: &Rig, p: &mut Prepared) {
    note_earlier(p, &r.store, &|f| {
        Ok(*blake3::hash(&std::fs::read(f)?).as_bytes())
    });
    let hash = |f: &Path| r.hc.hash_file(f);
    note_bases(p, &r.store, &r.pw.client_node(), &r.peer.node, &hash);
}

/// What `b` takes compressed at level 3, chunk by chunk.
fn compressed(b: &[u8]) -> u64 {
    (b.chunks(BLOB_CHUNK))
        .map(|c| mmrc::remote::xfer::encode(3, c.to_vec()).1.len() as u64)
        .sum()
}

/// An rlib's metadata member is the rmeta the client holds: it does not cross again. An
/// edited lib's outputs come against the earlier version the client names and proves held, the
/// one the peer made (its rlib gone from the disk, as cargo removes it before a compile),
/// pulled from a kept job: its rlib crosses in a small part of its bytes, and the outputs are a
/// local compile's. Named with a wrong proof, the earlier version is not gone against: the
/// rlib comes whole. Taken up again on a new session, a kept job's pulls go against it too.
#[test]
fn outputs_come_without_what_the_client_holds() {
    let r = Rig::new();
    let args = r.lib_args();
    let lib = r.ws.join("src/lib.rs");
    std::fs::write(&lib, big_lib(3000, 2)).unwrap();
    let out = r.compile(&args);
    assert!(out.status.success(), "local: {}", text(&out.stderr));
    let local = r.t.join("local");
    move_foo(&r.deps(), &local);
    let rlib = std::fs::metadata(local.join("libfoo-abc.rlib"))
        .unwrap()
        .len();
    let rmeta = std::fs::metadata(local.join("libfoo-abc.rmeta"))
        .unwrap()
        .len();
    assert!(rlib > 1 << 20, "an rlib of {rlib} bytes");

    // Raw, the rlib crosses without its rmeta.
    std::fs::write(&lib, big_lib(3000, 1)).unwrap();
    let holds = Arc::new(Holds::default());
    let mut p = r.prepare(&args, None);
    choose_ahead(&mut p, holds.clone(), &|_| false);
    let (outs, moved) = run_counted(&r, &p);
    r.restore(&outs);
    assert!(
        moved < rlib - rmeta / 2,
        "{moved} bytes for an rlib of {rlib}"
    );

    // Edited, against the rlib the peer made, pulled.
    let old_rlib = r.deps().join("libfoo-abc.rlib");
    let old = *blake3::hash(&std::fs::read(&old_rlib).unwrap()).as_bytes();
    std::fs::remove_file(&old_rlib).unwrap();
    std::fs::write(&lib, big_lib(3000, 2)).unwrap();
    let mut p = r.prepare(&args, None);
    p.spec.wire.level = 3;
    p.spec.push = false;
    p.spec.job = [7; 16];
    choose_ahead(&mut p, holds.clone(), &|_| false);
    name_bases(&r, &mut p);
    assert!(
        p.spec.earlier.contains(&(s(&old_rlib), old)),
        "the rlib named: {:?}",
        p.spec.earlier
    );
    assert!(p.spec.proofs.iter().any(|(d, _)| *d == old), "and proved");
    let (outs, moved) = run_counted(&r, &p);
    // What the rlib takes compressed on its own at that level.
    let alone = compressed(&std::fs::read(local.join("libfoo-abc.rlib")).unwrap());
    assert!(
        moved < alone / 4,
        "{moved} bytes for an rlib of {rlib}, {alone} compressed"
    );
    r.restore(&outs);
    let remote = r.t.join("remote");
    move_foo(&r.deps(), &remote);
    assert_equivalent(&remote, &local, &r.deps(), &r.needles());

    // The earlier version named with a wrong proof: the rlib comes whole, compressed.
    std::fs::rename(
        remote.join("libfoo-abc.rlib"),
        r.deps().join("libfoo-abc.rlib"),
    )
    .unwrap();
    let now = r.deps().join("libfoo-abc.rlib");
    let held = *blake3::hash(&std::fs::read(&now).unwrap()).as_bytes();
    std::fs::remove_file(&now).unwrap();
    std::fs::write(&lib, big_lib(3000, 3)).unwrap();
    let mut p = r.prepare(&args, None);
    p.spec.wire.level = 3;
    p.spec.push = false;
    p.spec.job = [8; 16];
    choose_ahead(&mut p, holds.clone(), &|_| false);
    name_bases(&r, &mut p);
    assert!(p.spec.earlier.contains(&(s(&now), held)));
    for (_, proof) in &mut p.spec.proofs {
        proof[0] ^= 1;
    }
    let (outs, moved) = run_counted(&r, &p);
    assert!(
        moved > alone / 2,
        "{moved} bytes for an rlib of {rlib}, {alone} compressed"
    );
    r.restore(&outs);

    // Taken up on a new session after `Outputs`, the kept job's rlib is pulled against the
    // earlier version too.
    let now_digest = *blake3::hash(&std::fs::read(&now).unwrap()).as_bytes();
    std::fs::remove_file(&now).unwrap();
    std::fs::write(&lib, big_lib(3000, 4)).unwrap();
    let mut p = r.prepare(&args, None);
    p.spec.wire.level = 3;
    p.spec.push = false;
    p.spec.job = [9; 16];
    choose_ahead(&mut p, holds.clone(), &|_| false);
    name_bases(&r, &mut p);
    assert!(p.spec.earlier.contains(&(s(&now), now_digest)));
    let mut session = r.session();
    session.send(&PeerMsg::Job(p.spec.clone())).unwrap();
    for d in &p.spec.ahead {
        send_file(&mut session, *d, &p.sources[d]);
    }
    loop {
        match session.recv(PATIENCE).unwrap() {
            PeerReply::Need(list) => {
                for d in digests(list) {
                    send_file(&mut session, d, &p.sources[&d]);
                }
            }
            PeerReply::Outputs(_) => break,
            PeerReply::Discarded(m) => panic!("discarded: {m}"),
            PeerReply::Refuse(why) => panic!("refused: {why:?}"),
            _ => {}
        }
    }
    drop(session);
    let mut session = r.session();
    session
        .send(&PeerMsg::Reattach {
            job: p.spec.job,
            stdout_from: 0,
            stderr_from: 0,
        })
        .unwrap();
    let outs = loop {
        match session.recv(PATIENCE).unwrap() {
            PeerReply::Outputs(o) => break o,
            PeerReply::Refuse(why) => panic!("refused: {why:?}"),
            _ => {}
        }
    };
    let wire = Wire {
        level: 3,
        ..Wire::default()
    };
    let rmeta_out = (outs.iter()).find(|o| o.path.ends_with(".rmeta")).unwrap();
    let rlib_out = (outs.iter()).find(|o| o.path.ends_with(".rlib")).unwrap();
    pull(
        &mut session,
        &[(rmeta_out.digest, rmeta_out.size)],
        &r.store,
        PATIENCE,
        wire,
    )
    .unwrap();
    let before = session.bytes().1;
    pull(
        &mut session,
        &[(rlib_out.digest, rlib_out.size)],
        &r.store,
        PATIENCE,
        wire,
    )
    .unwrap();
    let moved = session.bytes().1 - before;
    session.send(&PeerMsg::Done).unwrap();
    assert!(
        moved < alone / 4,
        "{moved} bytes for an rlib of {rlib} pulled after a reattach, {alone} compressed"
    );
}

/// An input the peer holds an earlier version of (the dep's rmeta, sent with the last job,
/// whose bytes the client's store holds) goes against that version, ahead of `Need` and
/// proved: a small part of its bytes cross. Proved wrong, the peer drops it, asks for it
/// again, and it comes whole: the job still runs.
#[test]
fn inputs_go_against_what_the_peer_holds() {
    let r = Rig::new();
    let dep_src = r.ws.join("dep/src/lib.rs");
    let big_dep = |k: u32| {
        let mut src = format!("{DEP_RS}pub fn edited() -> u32 {{ {k} }}\n");
        for i in 0..3000 {
            src.push_str(&format!(
                "pub fn g{i}(x: u64) -> u64 {{ x.wrapping_mul({i}).rotate_left({}) ^ {i} }}\n",
                i % 63 + 1
            ));
        }
        src
    };
    let rmeta = r.deps().join("libdep-d1.rmeta");
    let build_dep = |k| {
        std::fs::write(&dep_src, big_dep(k)).unwrap();
        let out = r.compile(&r.dep_args());
        assert!(out.status.success(), "dep: {}", text(&out.stderr));
        let mut held = r.store.pending(&[]);
        held.put_blob(&rmeta).unwrap()
    };
    let v1 = build_dep(1);
    let size = std::fs::metadata(&rmeta).unwrap().len();
    assert!(size >= 256 << 10, "an rmeta of {size} bytes");
    let holds = Arc::new(Holds::default());
    let mut p = r.prepare(&r.lib_args(), None);
    choose_ahead(&mut p, holds.clone(), &|_| false);
    outputs(r.run(&p, &mut Sink::default()));
    assert!(holds.has(&v1));

    let v2 = build_dep(2);
    let alone = compressed(&std::fs::read(&rmeta).unwrap());
    holds.learn(1, 1);
    let mut p = r.prepare(&r.lib_args(), None);
    p.level = Some(3);
    choose_ahead(&mut p, holds.clone(), &|_| false);
    assert!(p.spec.ahead.contains(&v2), "the new rmeta goes ahead");
    name_bases(&r, &mut p);
    assert_eq!(p.bases, vec![(v2, v1)]);
    let (_, phases) = run_phases(&r, &p);
    assert!(
        phases.shipped < alone / 4,
        "{} bytes shipped for an rmeta of {size}, {alone} compressed",
        phases.shipped
    );

    let v3 = build_dep(3);
    let alone = compressed(&std::fs::read(&rmeta).unwrap());
    holds.learn(1, 1);
    let mut p = r.prepare(&r.lib_args(), None);
    p.level = Some(3);
    choose_ahead(&mut p, holds.clone(), &|_| false);
    name_bases(&r, &mut p);
    assert_eq!(p.bases, vec![(v3, v2)]);
    for (_, proof) in &mut p.spec.proofs {
        proof[0] ^= 1;
    }
    let (_, phases) = run_phases(&r, &p);
    assert!(
        phases.shipped > alone / 2,
        "{} bytes shipped for an rmeta of {size}, {alone} compressed",
        phases.shipped
    );
    let peer_store = r.peer.stores.store_at(&r.peer.opts.store_root).unwrap();
    assert!(peer_store.has_blob(&v3));
}

/// An rlib whose rmeta the peer holds goes without it also when the rmeta is only a file here,
/// in no store. When that file changes between being named and the rlib being sent, the rlib
/// goes whole and arrives right.
#[test]
fn an_rlib_goes_without_an_rmeta_that_is_only_a_file() {
    let r = Rig::new();
    let (rmeta, rlib) = (
        r.deps().join("libdep-d1.rmeta"),
        r.deps().join("libdep-d1.rlib"),
    );
    let digest = |f: &Path| *blake3::hash(&std::fs::read(f).unwrap()).as_bytes();
    let len = |f: &Path| std::fs::metadata(f).unwrap().len();
    let through_rlib: Vec<String> = (r.lib_args().into_iter())
        .map(|a| match a.starts_with("dep=") {
            true => format!("dep={}", s(&rlib)),
            false => a,
        })
        .collect();
    let peer_store = r.peer.stores.store_at(&r.peer.opts.store_root).unwrap();
    let holds = Arc::new(Holds::default());
    for (k, changed) in [(1, false), (2, true)] {
        let src = format!("{DEP_RS}{}", big_lib(3000, k).split_once('\n').unwrap().1);
        let src = format!("{src}pub fn edited() -> u32 {{ {k} }}\n");
        std::fs::write(r.ws.join("dep/src/lib.rs"), src).unwrap();
        let out = r.compile(&r.dep_args());
        assert!(out.status.success(), "dep: {}", text(&out.stderr));
        // The peer gets the rmeta as an input.
        let mut p = r.prepare(&r.lib_args(), None);
        choose_ahead(&mut p, holds.clone(), &|_| false);
        outputs(r.run(&p, &mut Sink::default()));
        let held = digest(&rmeta);
        assert!(holds.has(&held));
        assert!(!r.store.has_blob(&held), "only a file here");

        let (sent, size, part) = (digest(&rlib), len(&rlib), len(&rmeta));
        assert!(part >= 256 << 10, "an rmeta of {part} bytes");
        let mut p = r.prepare(&through_rlib, None);
        choose_ahead(&mut p, holds.clone(), &|_| false);
        name_bases(&r, &mut p);
        assert_eq!(p.held_files, vec![(held, rmeta.clone())]);
        if changed {
            let short = std::fs::read(&rmeta).unwrap()[..1000].to_vec();
            std::fs::write(&rmeta, short).unwrap();
        }
        let (_, phases) = run_phases(&r, &p);
        assert_eq!(
            phases.shipped < size - part / 2,
            !changed,
            "{} bytes shipped for an rlib of {size} with an rmeta of {part}",
            phases.shipped
        );
        assert!(peer_store.has_blob_sized(&sent, size));
    }
}

/// A job's output blobs are held until the client pulls them: an orphan sweep (the
/// pass a store runs when it opens) between the job's end and the pull loses nothing.
#[test]
fn outputs_survive_a_sweep_before_pull() {
    let r = Rig::new();
    let p = r.prepare(&r.lib_args(), None);
    let peer_store = r.peer.stores.store_at(&r.peer.opts.store_root).unwrap();
    let lib_rs = p
        .spec
        .inputs
        .iter()
        .find(|i| i.path.ends_with("src/lib.rs"))
        .unwrap()
        .digest;
    let (_, outs) = by_hand(&mut r.session(), &p, &r.store, || {
        peer_store.forget_uses_for_tests();
        r.peer.stores.evict_now(&peer_store);
        assert!(
            !peer_store.has_blob(&lib_rs),
            "the sweep ran: inputs are not held"
        );
    });
    for o in &outs {
        assert!(r.store.has_blob(&o.digest), "{} pulled", o.path);
    }
}

/// The files under `dir`, recursively.
fn walk(dir: &Path) -> Vec<PathBuf> {
    let mut v = Vec::new();
    let Ok(rd) = std::fs::read_dir(dir) else {
        return v;
    };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            v.extend(walk(&p));
        } else {
            v.push(p);
        }
    }
    v
}

/// Dependency-dir files are store blobs. A second job against the
/// unchanged dir ships nothing; each job reads its own view of the dir (in its scratch dir,
/// nothing kept outside the store); a changed file is the only one shipped.
#[test]
fn dependency_blobs_reused_across_jobs() {
    let scratch: Arc<Mutex<Option<PathBuf>>> = Arc::default();
    let seen: Arc<Mutex<Vec<Vec<PathBuf>>>> = Arc::default();
    let (sc, sn) = (scratch.clone(), seen.clone());
    let r = Rig::with(Config::default(), move |o| {
        o.hooks.on(
            HookPoint::BeforeJobOutput,
            Arc::new(move || {
                let root = sc.lock().unwrap().clone().unwrap();
                sn.lock().unwrap().push(walk(&root));
            }),
        );
    });
    *scratch.lock().unwrap() = Some(r.scratch_root());
    // The rmeta's path below its root (and on Windows its drive), as the scratch dir holds it.
    let rmeta: PathBuf = (r.deps().join("libdep-d1.rmeta").components())
        .filter(|c| matches!(c, std::path::Component::Normal(_)))
        .collect();
    let viewed = |files: &[PathBuf]| files.iter().any(|f| f.ends_with(&rmeta));

    // Job 1 ships the dir.
    let p = r.prepare(&r.lib_args(), None);
    let (needed, _) = by_hand(&mut r.session(), &p, &r.store, || {});
    assert!(!needed.is_empty());

    // Job 2, the dir unchanged: zero bytes shipped.
    let p = r.prepare(&r.lib_args(), None);
    let (needed, _) = by_hand(&mut r.session(), &p, &r.store, || {});
    assert!(needed.is_empty(), "{needed:?}");
    let seen_now = seen.lock().unwrap().clone();
    assert_eq!(seen_now.len(), 2);
    for files in &seen_now {
        assert!(viewed(files), "each job's view has the rmeta: {files:?}");
    }
    assert!(
        !r.state_dir().join("mirror").exists(),
        "nothing outside the store"
    );

    // The dependency changes: only it (and its changed source, walked) is shipped.
    std::fs::write(
        r.ws.join("dep/src/lib.rs"),
        format!("{DEP_RS}pub fn more() {{}}\n"),
    )
    .unwrap();
    let out = r.compile(&r.dep_args());
    assert!(out.status.success(), "dep: {}", text(&out.stderr));
    let p = r.prepare(&r.lib_args(), None);
    let (mut needed, _) = by_hand(&mut r.session(), &p, &r.store, || {});
    let new = std::fs::read(r.deps().join("libdep-d1.rmeta")).unwrap();
    let dep_rs = std::fs::read(r.ws.join("dep/src/lib.rs")).unwrap();
    let mut want = [
        *blake3::hash(&new).as_bytes(),
        *blake3::hash(&dep_rs).as_bytes(),
    ];
    needed.sort_unstable();
    want.sort_unstable();
    assert_eq!(
        needed, want,
        "only the changed rmeta (and the changed source walked)"
    );
}

/// A job's view is its own: an eviction pass while the job waits for its token (its
/// view made, its input blobs no longer held) deletes those blobs, and the job still compiles.
#[test]
fn eviction_during_a_job_keeps_its_view() {
    let (parked_tx, parked_rx) = mpsc::channel::<()>();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let parked_tx = Mutex::new(parked_tx);
    let release_rx = Mutex::new(release_rx);
    let cfg = Config {
        cores: Some(4),
        serve_slots: Some(1),
        min_free_bytes: Some(0),
        ..Config::default()
    };
    let r = Rig::with(cfg, move |o| {
        o.hooks.on(
            HookPoint::BeforeJobOutput,
            Arc::new(move || {
                parked_tx.lock().unwrap().send(()).unwrap();
                let _ = release_rx.lock().unwrap().recv_timeout(HOOK_WAIT);
            }),
        );
    });
    let p = r.prepare(&r.lib_args(), None);
    let dep = p
        .spec
        .inputs
        .iter()
        .find(|i| i.path.ends_with("libdep-d1.rmeta"))
        .unwrap()
        .digest;
    let peer_store = r.peer.stores.store_at(&r.peer.opts.store_root).unwrap();
    std::thread::scope(|scope| {
        let first = scope.spawn(|| r.run(&p, &mut Sink::default()));
        parked_rx.recv_timeout(PATIENCE).unwrap();
        let second = scope.spawn(|| r.run(&p, &mut Sink::default()));
        let deadline = Instant::now() + PATIENCE;
        while r.peer.admission.waiting() == 0 {
            assert!(Instant::now() < deadline, "the second job never queued");
            std::thread::sleep(Duration::from_millis(5));
        }
        peer_store.forget_uses_for_tests();
        r.peer.stores.evict_now(&peer_store);
        assert!(
            !peer_store.has_blob(&dep),
            "the eviction deleted the job's input blob"
        );
        release_tx.send(()).unwrap();
        outputs(first.join().unwrap());
        parked_rx.recv_timeout(PATIENCE).unwrap();
        release_tx.send(()).unwrap();
        outputs(second.join().unwrap());
    });
}

/// A queued job whose client goes away leaves the queue at once: its view (scratch
/// dir) is removed and it stops waiting while the job ahead of it still holds the token.
#[test]
fn queued_job_of_a_gone_client_leaves_the_queue() {
    let (parked_tx, parked_rx) = mpsc::channel::<()>();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let parked_tx = Mutex::new(parked_tx);
    let release_rx = Mutex::new(release_rx);
    let cfg = Config {
        cores: Some(4),
        serve_slots: Some(1),
        min_free_bytes: Some(0),
        ..Config::default()
    };
    let r = Rig::with(cfg, move |o| {
        o.peer_heartbeat = Duration::from_millis(50);
        o.hooks.on(
            HookPoint::BeforeJobOutput,
            Arc::new(move || {
                parked_tx.lock().unwrap().send(()).unwrap();
                let _ = release_rx.lock().unwrap().recv_timeout(HOOK_WAIT);
            }),
        );
    });
    let p = r.prepare(&r.lib_args(), None);
    let scratch_dirs = || std::fs::read_dir(r.scratch_root()).map_or(0, |d| d.count());
    std::thread::scope(|scope| {
        let first = scope.spawn(|| r.run(&p, &mut Sink::default()));
        parked_rx.recv_timeout(PATIENCE).unwrap();

        // The second job, by hand: its inputs shipped, then queued for the token.
        let mut second = r.session();
        second.send(&PeerMsg::Job(unpushed(&p.spec))).unwrap();
        let list = loop {
            match second.recv(PATIENCE).unwrap() {
                PeerReply::Heartbeat => {}
                PeerReply::Need(list) => break digests(list),
                other => panic!("expected Need, got {other:?}"),
            }
        };
        for d in &list {
            send_file(&mut second, *d, &p.sources[d]);
        }
        let deadline = Instant::now() + PATIENCE;
        while r.peer.admission.waiting() == 0 {
            assert!(Instant::now() < deadline, "the second job never queued");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(scratch_dirs(), 2, "both views exist");

        // Its client goes away while the first job still holds the token.
        drop(second);
        let deadline = Instant::now() + Duration::from_secs(10);
        while r.peer.admission.waiting() != 0 || scratch_dirs() != 1 {
            assert!(
                Instant::now() < deadline,
                "still queued: waiting {}, {} scratch dirs",
                r.peer.admission.waiting(),
                scratch_dirs()
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            r.peer.admission.summary().remote_in_use,
            1,
            "the first still runs"
        );

        release_tx.send(()).unwrap();
        outputs(first.join().unwrap());
    });
    wait_scratch_gone(&r);
}

/// A job whose inputs are sent and that then only waits in the peer's queue (heartbeats
/// alone) is taken back after two silence limits: `Busy`, and it leaves the peer's queue.
#[test]
fn a_job_queued_on_the_peer_too_long_is_taken_back() {
    let (parked_tx, parked_rx) = mpsc::channel::<()>();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let parked_tx = Mutex::new(parked_tx);
    let release_rx = Mutex::new(release_rx);
    let cfg = Config {
        cores: Some(4),
        serve_slots: Some(1),
        min_free_bytes: Some(0),
        ..Config::default()
    };
    let r = Rig::with(cfg, move |o| {
        o.peer_heartbeat = Duration::from_millis(50);
        o.hooks.on(
            HookPoint::BeforeJobOutput,
            Arc::new(move || {
                parked_tx.lock().unwrap().send(()).unwrap();
                let _ = release_rx.lock().unwrap().recv_timeout(HOOK_WAIT);
            }),
        );
    });
    let p = r.prepare(&r.lib_args(), None);
    std::thread::scope(|scope| {
        let first = scope.spawn(|| r.run(&p, &mut Sink::default()));
        parked_rx.recv_timeout(PATIENCE).unwrap();
        let (done_tx, done_rx) = mpsc::channel();
        let started = Instant::now();
        let (r, p) = (&r, &p);
        scope.spawn(move || {
            let silence = Duration::from_secs(1);
            let res = run(&mut r.session(), p, &r.store, silence, &mut Sink::default());
            done_tx.send(res).unwrap();
        });
        let res = done_rx.recv_timeout(Duration::from_secs(30));
        let took = started.elapsed();
        // Before the slot frees: a job still queued then would run.
        let deadline = Instant::now() + Duration::from_secs(10);
        while r.peer.admission.waiting() != 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        let queued = r.peer.admission.waiting();
        release_tx.send(()).unwrap();
        let res = res.expect("the queued job was never taken back");
        assert!(matches!(res, RemoteResult::Busy), "{res:?}");
        assert!(took >= Duration::from_secs(2), "{took:?}");
        assert_eq!(queued, 0, "still in the peer's queue");
        outputs(first.join().unwrap());
    });
}

/// A remote rustc that stops (here a proc macro that sleeps) gets no more heartbeats once it
/// made no progress for `stall`: its client falls back on the silence, and the peer ends it.
#[test]
fn a_remote_rustc_that_stops_falls_back_and_is_ended() {
    let r = Rig::with(Config::default(), |o| {
        o.peer_heartbeat = Duration::from_millis(50);
        o.stall = Duration::from_secs(1);
        o.remote_silence = Duration::from_secs(1);
    });
    std::fs::create_dir_all(r.ws.join("nap/src")).unwrap();
    std::fs::write(
        r.ws.join("nap/src/lib.rs"),
        "use proc_macro::TokenStream;\n\
         #[proc_macro]\n\
         pub fn nap(_: TokenStream) -> TokenStream {\n\
             std::thread::sleep(std::time::Duration::from_secs(600));\n\
             \"1\".parse().unwrap()\n\
         }\n",
    )
    .unwrap();
    let pm = r.args(&[
        "--crate-name",
        "nap",
        "--edition=2021",
        "nap/src/lib.rs",
        "--crate-type",
        "proc-macro",
        "--emit=dep-info,link",
        "-C",
        "prefer-dynamic",
        "-C",
        "embed-bitcode=no",
        "-C",
        "metadata=n1",
        "-C",
        "extra-filename=-n1",
        "--extern",
        "proc_macro",
    ]);
    let out = r.compile(&pm);
    assert!(out.status.success(), "nap: {}", text(&out.stderr));
    std::fs::create_dir_all(r.ws.join("napper/src")).unwrap();
    std::fs::write(
        r.ws.join("napper/src/lib.rs"),
        "pub fn one() -> u32 { nap::nap!() }\n",
    )
    .unwrap();
    let nap = format!(
        "nap={}",
        s(&r.deps().join(format!("{DLL_PREFIX}nap-n1.{DLL_EXTENSION}")))
    );
    let args = r.args(&[
        "--crate-name",
        "napper",
        "--edition=2021",
        "napper/src/lib.rs",
        "--crate-type",
        "lib",
        "--emit=dep-info,metadata,link",
        "-C",
        "embed-bitcode=no",
        "-C",
        "metadata=m1",
        "-C",
        "extra-filename=-m1",
        "--extern",
        &nap,
    ]);
    let p = r.prepare(&args, None);
    let (done_tx, done_rx) = mpsc::channel();
    let started = Instant::now();
    std::thread::scope(|scope| {
        let (r, p) = (&r, &p);
        scope.spawn(move || {
            let silence = Duration::from_secs(1);
            let res = run(&mut r.session(), p, &r.store, silence, &mut Sink::default());
            let _ = done_tx.send(res);
        });
        let res = done_rx
            .recv_timeout(Duration::from_secs(60))
            .expect("the stopped remote rustc was waited for");
        assert!(
            matches!(res, RemoteResult::Failed(FallbackReason::Silence, _)),
            "{res:?}"
        );
        assert!(started.elapsed() < Duration::from_secs(30));
    });
    // The peer ends the stopped rustc: the job's view goes.
    wait_scratch_gone(&r);
}

/// Wait (within [`PATIENCE`]) until the peer's scratch root is empty: a job's view goes when
/// its session ends, after the client has its outputs.
fn wait_scratch_gone(r: &Rig) {
    let deadline = Instant::now() + PATIENCE;
    loop {
        let left: Vec<_> = std::fs::read_dir(r.scratch_root())
            .map(|d| d.map(|e| e.unwrap().path()).collect())
            .unwrap_or_default();
        if left.is_empty() {
            return;
        }
        assert!(Instant::now() < deadline, "scratch left: {left:?}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// When a peer needs more than `remote_max_ship_mb` shipped, the job is not run and its unit
/// stays local for a while (not a transfer failure); the target dir's other units still go. So
/// too when the peer refuses it as over its own limit, before it says what it needs.
#[test]
fn over_max_ship_keeps_only_its_unit_here() {
    let r = Rig::new();
    let u = r.unit(&r.lib_args());
    let p = prepare(&u, None, &r.tc, &r.hc, None, &[], 1).unwrap();
    match r.run(&p, &mut Sink::default()) {
        RemoteResult::LocalOnly => {}
        other => panic!("expected LocalOnly, got {other:?}"),
    }
    assert_eq!(r.peer.stats.served_jobs.load(Ordering::Relaxed), 0);
    assert_eq!(
        eligible(&u, &r.tc).unwrap_err(),
        NotEligible("its inputs are over remote_max_ship_mb")
    );
    let renamed = |name: &str| -> Vec<String> {
        (r.lib_args().into_iter())
            .map(|a| if a == "foo" { name.to_string() } else { a })
            .collect()
    };
    assert_eq!(eligible(&r.unit(&renamed("small")), &r.tc), Ok(()));

    let cfg = Config {
        remote_max_ship_mb: Some(1),
        ..Config::default()
    };
    let r = Rig::with(cfg, |_| {});
    let u = r.unit(&r.lib_args());
    let mut p = r.prepare(&r.lib_args(), None);
    p.max_ship = 1 << 20;
    for i in p.spec.inputs.iter_mut().take(1) {
        i.size = 2 << 20;
    }
    choose_ahead(&mut p, Default::default(), &|_| false);
    match r.run(&p, &mut Sink::default()) {
        RemoteResult::LocalOnly => {}
        other => panic!("expected LocalOnly, got {other:?}"),
    }
    assert!(eligible(&u, &r.tc).is_err());
}

/// No lock is shared between a client's jobs: several at once, each shipping new
/// rmetas into the same dependency dir, all compile at the same time.
/// Two jobs that need the same input blob at once: the second is not asked for a blob
/// the first is receiving; it waits for it, and both compile.
#[test]
fn concurrent_jobs_ship_a_shared_input_once() {
    let cfg = Config {
        cores: Some(8),
        serve_slots: Some(2),
        min_free_bytes: Some(0),
        ..Config::default()
    };
    let r = Rig::with(cfg, |_| {});
    let body = vec![7u8; 1 << 20];
    std::fs::write(r.deps().join("libshared-x.rmeta"), &body).unwrap();
    let shared = *blake3::hash(&body).as_bytes();
    let p = r.prepare(&r.lib_args(), None);
    let need = |session: &mut Session| loop {
        match session.recv(PATIENCE).unwrap() {
            PeerReply::Need(list) => break digests(list),
            PeerReply::Heartbeat => {}
            other => panic!("{other:?}"),
        }
    };
    let mut first = r.session();
    first.send(&PeerMsg::Job(unpushed(&p.spec))).unwrap();
    let first_need = need(&mut first);
    assert!(first_need.contains(&shared), "{first_need:?}");
    // The first job's blobs are not sent yet: the second asks for none of them.
    let mut second = r.session();
    second.send(&PeerMsg::Job(unpushed(&p.spec))).unwrap();
    let second_need = need(&mut second);
    assert!(
        second_need.iter().all(|d| !first_need.contains(d)),
        "{second_need:?}"
    );
    for d in &second_need {
        send_file(&mut second, *d, &p.sources[d]);
    }
    std::thread::scope(|scope| {
        let later = scope.spawn(|| by_hand_sent(&mut second, &p, &r.store, || {}));
        for d in &first_need {
            send_file(&mut first, *d, &p.sources[d]);
        }
        let (more, outs) = by_hand_sent(&mut first, &p, &r.store, || {});
        assert!(more.is_empty() && !outs.is_empty(), "{more:?}");
        let (more, outs) = later.join().unwrap();
        assert!(more.is_empty(), "the first job's blobs: {more:?}");
        assert!(!outs.is_empty());
    });
}

#[test]
fn concurrent_jobs_from_one_client_overlap() {
    const N: usize = 4;
    let inside = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let most = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let views = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let scratch: Arc<Mutex<Option<PathBuf>>> = Arc::default();
    let (i2, m2, v2, sc) = (inside.clone(), most.clone(), views.clone(), scratch.clone());
    let cfg = Config {
        cores: Some(8),
        serve_slots: Some(N as u32),
        min_free_bytes: Some(0),
        ..Config::default()
    };
    let r = Rig::with(cfg, move |o| {
        o.hooks.on(
            HookPoint::BeforeJobOutput,
            Arc::new(move || {
                let now = i2.fetch_add(1, Ordering::SeqCst) + 1;
                m2.fetch_max(now, Ordering::SeqCst);
                // Wait (bounded) for the others to be here too.
                let deadline = Instant::now() + HOOK_WAIT;
                while m2.load(Ordering::SeqCst) < N && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(5));
                }
                // Every job's view exists at once.
                let root = sc.lock().unwrap().clone().unwrap();
                let n = std::fs::read_dir(root).map_or(0, |d| d.count());
                v2.fetch_max(n, Ordering::SeqCst);
                i2.fetch_sub(1, Ordering::SeqCst);
            }),
        );
    });
    *scratch.lock().unwrap() = Some(r.scratch_root());
    let jobs: Vec<Prepared> = (0..N)
        .map(|i| {
            std::fs::write(
                r.deps().join(format!("libnew{i}-x.rmeta")),
                format!("new rmeta {i}"),
            )
            .unwrap();
            r.prepare(&r.lib_args(), None)
        })
        .collect();
    // Job i's inputs hold new rmetas 0..=i, so which job ships a shared one depends on timing:
    // together they ship every new rmeta.
    let mut shipped: Vec<[u8; 32]> = Vec::new();
    std::thread::scope(|scope| {
        let handles: Vec<_> = jobs
            .iter()
            .map(|p| scope.spawn(|| by_hand(&mut r.session(), p, &r.store, || {})))
            .collect();
        for h in handles {
            shipped.extend(h.join().unwrap().0);
        }
    });
    for i in 0..N {
        let d = *blake3::hash(format!("new rmeta {i}").as_bytes()).as_bytes();
        assert!(shipped.contains(&d), "new rmeta {i} shipped");
    }
    assert_eq!(most.load(Ordering::SeqCst), N, "every job compiled at once");
    assert_eq!(views.load(Ordering::SeqCst), N, "every job's view at once");
}

#[test]
fn input_changed_after_prepare_fails() {
    let r = Rig::new();
    let p = r.prepare(&r.lib_args(), None);
    std::fs::write(
        r.ws.join("src/lib.rs"),
        format!("{LIB_RS}pub fn more() {{}}\n"),
    )
    .unwrap();
    match r.run(&p, &mut Sink::default()) {
        RemoteResult::Failed(FallbackReason::Changed, msg) => {
            assert!(msg.contains("src/lib.rs"), "{msg}")
        }
        other => panic!("expected Changed, got {other:?}"),
    }
}

#[test]
fn unknown_toolchain_refused() {
    let r = Rig::new();
    let mut p = r.prepare(&r.lib_args(), None);
    p.spec.toolchain = [9; 32];
    match r.run(&p, &mut Sink::default()) {
        RemoteResult::Failed(FallbackReason::Toolchain, _) => {}
        other => panic!("expected Toolchain, got {other:?}"),
    }

    // A peer that has no toolchains at all.
    let bare = r.pw.peer("bare", "min_free_bytes = 0\n");
    let empty_brew = r.pw.root.path().join("empty-brew");
    let empty_rustup = r.pw.root.path().join("empty-rustup");
    std::fs::create_dir_all(&empty_brew).unwrap();
    std::fs::create_dir_all(&empty_rustup).unwrap();
    r.pw.pair(&bare);
    let mut daemon = r.pw.start_daemon(
        &bare,
        &[
            ("HOMEBREW_PREFIX", empty_brew.to_str().unwrap()),
            ("RUSTUP_HOME", empty_rustup.to_str().unwrap()),
        ],
    );
    let fwd = r.pw.link(&bare);
    let mut session = fwd
        .connect(Purpose::Job, r.pw.client_node(), PATIENCE)
        .unwrap()
        .0;
    let p = r.prepare(&r.lib_args(), None);
    let res = run(&mut session, &p, &r.store, PATIENCE, &mut Sink::default());
    let _ = daemon.kill();
    let _ = daemon.wait();
    match res {
        RemoteResult::Failed(FallbackReason::Toolchain, _) => {}
        other => panic!("expected Toolchain, got {other:?}"),
    }
}

/// A `Job` that reaches a peer with compiles of its own queued is refused `Busy` (not a
/// fallback: the client builds it locally); so is one for a peer whose store takes nothing new.
///
#[test]
fn job_refused_busy_with_local_queue_or_full_store() {
    use mmrc::daemon::slots::Kind;
    let cfg = Config {
        cores: Some(2),
        serve_slots: Some(2),
        min_free_bytes: Some(0),
        ..Config::default()
    };
    let plenty = Some(1u64 << 40);
    let free = Arc::new(Mutex::new(plenty));
    let f = free.clone();
    let r = Rig::with(cfg, move |o| {
        o.hooks
            .set_free_bytes(Arc::new(move |_| *f.lock().unwrap()));
        // Free space is read again this long after a refusal: short, so the test does not
        // sleep the default 10 s.
        o.floor_recheck = Duration::from_millis(100);
    });
    let p = r.prepare(&r.lib_args(), None);
    let held: Vec<_> = (0..2)
        .map(|_| r.peer.admission.try_acquire(Kind::Local).unwrap())
        .collect();
    let queued = r.peer.admission.ticket(Kind::Local);
    match r.run(&p, &mut Sink::default()) {
        RemoteResult::Busy => {}
        other => panic!("expected Busy, got {other:?}"),
    }
    drop((queued, held));
    // A store in emergency.
    *free.lock().unwrap() = Some(1);
    match r.run(&p, &mut Sink::default()) {
        RemoteResult::Busy => {}
        other => panic!("expected Busy, got {other:?}"),
    }
    // Room again: the job runs.
    *free.lock().unwrap() = plenty;
    std::thread::sleep(r.peer.opts.floor_recheck);
    match r.run(&p, &mut Sink::default()) {
        RemoteResult::Success { .. } => {}
        other => panic!("expected Success, got {other:?}"),
    }
    assert_eq!(r.peer.stats.served_jobs.load(Ordering::Relaxed), 1);
    // The farm's usage counts the job taken, not the two refused.
    let received: u64 = r
        .peer
        .farm
        .details(&r.peer)
        .usage
        .iter()
        .map(|u| u.jobs_received)
        .sum();
    assert_eq!(received, 1);
}

/// The digests of a `Need`.
fn digests(list: Vec<([u8; 32], u64)>) -> Vec<[u8; 32]> {
    list.into_iter().map(|(d, _)| d).collect()
}

/// Send the blob `d` from `path` raw (what `run` does, by hand).
fn send_file(session: &mut Session, d: [u8; 32], path: &Path) {
    let data = std::fs::read(path).unwrap();
    let mut offset = 0;
    loop {
        let end = (offset + BLOB_CHUNK).min(data.len());
        let last = end == data.len();
        session
            .send(&PeerMsg::Blob {
                digest: d,
                offset: offset as u64,
                enc: Enc::Raw,
                data: data[offset..end].to_vec(),
                last,
            })
            .unwrap();
        if last {
            return;
        }
        offset = end;
    }
}

/// A peer takes each input blob at exactly its listed size: a chunk past it ends the job's
/// session at once, and none of it is stored.
#[test]
fn an_input_longer_than_listed_ends_the_job() {
    let r = Rig::new();
    let p = r.prepare(&r.lib_args(), None);
    let mut session = r.session();
    session.send(&PeerMsg::Job(unpushed(&p.spec))).unwrap();
    let d = loop {
        match session.recv(PATIENCE).unwrap() {
            PeerReply::Need(list) => break list[0].0,
            PeerReply::Heartbeat => {}
            other => panic!("before Need: {other:?}"),
        }
    };
    let size = (p.spec.inputs.iter()).find(|i| i.digest == d).unwrap().size;
    let began = Instant::now();
    session
        .send(&PeerMsg::Blob {
            digest: d,
            offset: 0,
            enc: Enc::Raw,
            data: vec![0; size as usize + 1],
            last: false,
        })
        .unwrap();
    loop {
        match session.recv(PATIENCE) {
            Ok(PeerReply::Heartbeat) => {}
            Ok(other) => panic!("after a chunk past the blob's size: {other:?}"),
            Err(_) => break,
        }
    }
    assert!(
        began.elapsed() < r.peer.opts.remote_silence / 2,
        "ended after {:?}",
        began.elapsed()
    );
    let peer_store = r.peer.stores.store_at(&r.peer.opts.store_root).unwrap();
    assert!(!peer_store.has_blob(&d));
}

/// A job whose missing inputs come to more than the peer's own `remote_max_ship_mb` is refused
/// `Busy` there before any is shipped, whatever the client's limit.
#[test]
fn a_job_shipping_more_than_the_peer_takes_is_refused_busy() {
    let cfg = Config {
        remote_max_ship_mb: Some(1),
        ..Config::default()
    };
    let r = Rig::with(cfg, |_| {});
    let mut p = r.prepare(&r.lib_args(), None);
    let d = p.spec.inputs[0].digest;
    for i in p.spec.inputs.iter_mut().filter(|i| i.digest == d) {
        i.size = 2 << 20;
    }
    match r.run(&p, &mut Sink::default()) {
        RemoteResult::Busy => {}
        other => panic!("expected Busy, got {other:?}"),
    }
    let peer_store = r.peer.stores.store_at(&r.peer.opts.store_root).unwrap();
    assert!(!peer_store.has_blob(&d));
}

/// Through the share: with `serve_slots = 1` a second job is admitted (its `Ready`
/// sent) only once the first is done, though cores are free.
#[test]
fn serve_slots_cap_remote_jobs() {
    let (parked_tx, parked_rx) = mpsc::channel::<()>();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let parked_tx = Mutex::new(parked_tx);
    let release_rx = Mutex::new(release_rx);
    let cfg = Config {
        cores: Some(4),
        serve_slots: Some(1),
        ..Config::default()
    };
    // Each job's queueing for its token, as an event (no polling).
    let (queued_tx, queued_rx) = mpsc::channel::<()>();
    let queued_tx = Mutex::new(queued_tx);
    let r = Rig::with(cfg, move |o| {
        o.hooks.on(
            HookPoint::BeforeJobOutput,
            Arc::new(move || {
                parked_tx.lock().unwrap().send(()).unwrap();
                release_rx.lock().unwrap().recv_timeout(HOOK_WAIT).unwrap();
            }),
        );
        o.hooks.on(
            HookPoint::JobQueued,
            Arc::new(move || {
                let _ = queued_tx.lock().unwrap().send(());
            }),
        );
    });
    let p = r.prepare(&r.lib_args(), None);
    let events = Arc::new(Mutex::new(Vec::<&str>::new()));
    std::thread::scope(|scope| {
        let first = scope.spawn(|| r.run(&p, &mut Sink::default()));
        queued_rx.recv_timeout(PATIENCE).unwrap();
        parked_rx.recv_timeout(PATIENCE).unwrap();
        assert_eq!(r.peer.admission.summary().remote_in_use, 1);

        // The second job, by hand, to see its Ready.
        let ev = events.clone();
        let (p2, mut session) = (&p, r.session());
        let second = scope.spawn(move || {
            session.send(&PeerMsg::Job(unpushed(&p2.spec))).unwrap();
            loop {
                match session.recv(PATIENCE).unwrap() {
                    PeerReply::Need(list) => {
                        let list = digests(list);
                        for d in list {
                            send_file(&mut session, d, &p2.sources[&d]);
                        }
                    }
                    PeerReply::Ready { .. } => break,
                    PeerReply::Heartbeat => {}
                    other => panic!("before Ready: {other:?}"),
                }
            }
            ev.lock().unwrap().push("second ready");
            loop {
                match session.recv(PATIENCE).unwrap() {
                    PeerReply::Outputs(_) => break,
                    PeerReply::Exit { code } => assert_eq!(code, 0),
                    _ => {}
                }
            }
            session.send(&PeerMsg::Done).unwrap();
        });

        // Once the second job queues for its token, finish the first.
        queued_rx
            .recv_timeout(PATIENCE)
            .expect("the second job never queued");
        assert_eq!(r.peer.admission.waiting(), 1, "it waits for the token");
        events.lock().unwrap().push("first released");
        release_tx.send(()).unwrap();
        outputs(first.join().unwrap());

        parked_rx.recv_timeout(PATIENCE).unwrap();
        assert_eq!(r.peer.admission.summary().remote_in_use, 1);
        release_tx.send(()).unwrap();
        second.join().unwrap();
    });
    assert_eq!(*events.lock().unwrap(), ["first released", "second ready"]);
}

/// A linking unit for a peer whose link identity differs is refused there (on every OS).
#[test]
fn linking_job_refused_when_link_differs() {
    let r = Rig::new();
    let other = LinkIdentity {
        cc: "clang-0".into(),
        ld: "ld-0".into(),
        sdk_version: "0.0".into(),
        os_build: "X".into(),
    };
    let p = r.prepare(&r.bin_args(), Some(&other));
    assert!(p.spec.links);
    match r.run(&p, &mut Sink::default()) {
        RemoteResult::Failed(FallbackReason::Refuse, msg) => {
            assert!(msg.contains("clang-0"), "{msg}")
        }
        other => panic!("expected Refuse, got {other:?}"),
    }
    assert_eq!(r.peer.stats.served_link_jobs.load(Ordering::Relaxed), 0);
}

/// Replaces grepping the log: the peer counts each job under its toolchain.
#[test]
fn job_counted_per_toolchain() {
    let r = Rig::new();
    let p = r.prepare(&r.lib_args(), None);
    outputs(r.run(&p, &mut Sink::default()));
    let served = r.peer.stats.served_toolchains.lock().unwrap().clone();
    let key = hex(&r.tc.fingerprint)[..12].to_string();
    assert_eq!(served.into_iter().collect::<Vec<_>>(), [(key, 1)]);
    assert_eq!(r.peer.stats.served_jobs.load(Ordering::Relaxed), 1);
}

#[test]
fn compile_error_is_failed_exit_1() {
    let r = Rig::new();
    std::fs::write(
        r.ws.join("src/lib.rs"),
        "pub fn answer() -> u32 { \"not a number\" }\n",
    )
    .unwrap();
    let p = r.prepare(&r.lib_args(), None);
    let mut sink = Sink::default();
    match r.run(&p, &mut sink) {
        RemoteResult::Failed(FallbackReason::Exit, msg) => {
            assert!(msg.ends_with("exited with 1"), "{msg}")
        }
        other => panic!("expected Exit, got {other:?}"),
    }
    assert!(sink.rmetas.is_empty());
}

/// A bin with unpacked debuginfo linked on the peer: its debug map names the object files at
/// the client's paths (`-oso_prefix`), never the scratch dir.
#[cfg(target_os = "macos")]
#[test]
fn oso_prefix_strips_scratch_from_debug_map() {
    let link = mmrc::remote::platform::current()
        .link_identity(&[])
        .unwrap();
    let peer_link = link.clone();
    let r = Rig::with(Config::default(), move |o| {
        o.hooks.set_link_identity(peer_link);
    });
    let p = r.prepare(&r.bin_args(), Some(&link));
    assert!(p.spec.links);
    let outs = outputs(r.run(&p, &mut Sink::default()));
    r.restore(&outs);
    assert!(
        outs.iter().any(|o| o.path.ends_with(".o")),
        "the debug objects come back: {outs:?}"
    );
    let bin = r.deps().join("app-b1");
    let nm = Command::new("nm").arg("-pa").arg(&bin).output().unwrap();
    assert!(nm.status.success(), "{}", text(&nm.stderr));
    let osos: Vec<String> = text(&nm.stdout)
        .lines()
        .filter(|l| l.contains(" OSO "))
        .map(|l| l.split(" OSO ").nth(1).unwrap().trim().to_string())
        .collect();
    let target = s(&r.t);
    assert!(
        osos.iter().any(|o| o.starts_with(&format!("{target}/"))),
        "{osos:?}"
    );
    for o in &osos {
        assert!(!o.contains("/scratch/"), "{o}");
        assert!(!o.contains(&s(&r.state_dir())), "{o}");
    }
    assert_eq!(r.peer.stats.served_link_jobs.load(Ordering::Relaxed), 1);
}

#[test]
fn scratch_removed_after_job() {
    let r = Rig::new();
    let p = r.prepare(&r.lib_args(), None);
    outputs(r.run(&p, &mut Sink::default()));
    assert!(r.scratch_root().is_dir());
    wait_scratch_gone(&r);
}

/// A bin whose dependency's rlib records `-l dylib=dfoo` (a `-sys` crate's build script's
/// `rustc-link-lib`), found in a search dir outside the target dir and checkout, links on the
/// peer and runs: the library ships, though the bin's own command line names only its dir.
// Unix only: the library is built by `cc`.
#[cfg(unix)]
#[test]
fn dependency_dylib_in_an_outside_dir_links_on_the_peer() {
    let link = mmrc::remote::platform::current()
        .link_identity(&[])
        .unwrap();
    let peer_link = link.clone();
    let r = Rig::with(Config::default(), move |o| {
        o.hooks.set_link_identity(peer_link);
    });
    let ext = r.ws.parent().unwrap().join("ext/lib");
    std::fs::create_dir_all(&ext).unwrap();
    let c_src = ext.parent().unwrap().join("dfoo.c");
    std::fs::write(&c_src, "int dfoo_value(void) { return 41; }\n").unwrap();
    let dylib = ext.join(if cfg!(target_os = "macos") {
        "libdfoo.dylib"
    } else {
        "libdfoo.so"
    });
    let mut cc = Command::new("cc");
    if cfg!(target_os = "macos") {
        cc.arg("-dynamiclib").arg("-install_name").arg(&dylib);
    } else {
        cc.args(["-shared", "-fPIC"]);
    }
    let built = cc.arg("-o").arg(&dylib).arg(&c_src).output().unwrap();
    assert!(built.status.success(), "{}", text(&built.stderr));
    let nat = format!("native={}", s(&ext));
    std::fs::create_dir_all(r.ws.join("sys/src")).unwrap();
    std::fs::write(
        r.ws.join("sys/src/lib.rs"),
        "extern \"C\" { pub fn dfoo_value() -> i32; }\n",
    )
    .unwrap();
    let sys = r.args(&[
        "--crate-name",
        "sys",
        "--edition=2021",
        "sys/src/lib.rs",
        "--crate-type",
        "lib",
        "--emit=dep-info,metadata,link",
        "-C",
        "metadata=s1",
        "-C",
        "extra-filename=-s1",
        "-L",
        &nat,
        "-l",
        "dylib=dfoo",
    ]);
    let out = r.compile(&sys);
    assert!(out.status.success(), "sys: {}", text(&out.stderr));
    std::fs::write(
        r.ws.join("src/main.rs"),
        "fn main() { println!(\"{}\", unsafe { sys::dfoo_value() }); }\n",
    )
    .unwrap();
    let ext_sys = format!("sys={}", s(&r.deps().join("libsys-s1.rlib")));
    let bin = r.args(&[
        "--crate-name",
        "app",
        "--edition=2021",
        "src/main.rs",
        "--crate-type",
        "bin",
        "--emit=dep-info,link",
        "-C",
        "metadata=b1",
        "-C",
        "extra-filename=-b1",
        "--extern",
        &ext_sys,
        "-L",
        &nat,
    ]);
    let p = r.prepare(&bin, Some(&link));
    let outs = outputs(r.run(&p, &mut Sink::default()));
    r.restore(&outs);
    let ran = Command::new(r.deps().join("app-b1"))
        .env("LD_LIBRARY_PATH", &ext)
        .output()
        .unwrap();
    assert!(ran.status.success(), "{}", text(&ran.stderr));
    assert_eq!(text(&ran.stdout), "41\n");
}

/// A bin whose link args name a search dir outside the target dir and checkout, joined to `-L`,
/// links on the peer against the client's library there, byte for byte as here.
// Unix only: the library is built by `cc` and `ar`.
#[cfg(unix)]
#[test]
fn a_dir_joined_to_a_link_arg_is_the_clients_on_the_peer() {
    let link = mmrc::remote::platform::current()
        .link_identity(&[])
        .unwrap();
    let peer_link = link.clone();
    let r = Rig::with(Config::default(), move |o| {
        o.hooks.set_link_identity(peer_link);
    });
    let ext = r.ws.parent().unwrap().join("ext/lib");
    std::fs::create_dir_all(&ext).unwrap();
    let (src, obj) = (ext.with_file_name("a.c"), ext.with_file_name("a.o"));
    std::fs::write(&src, "int joined_value(void) { return 43; }\n").unwrap();
    let ok = |c: &mut Command| {
        let out = c.output().unwrap();
        assert!(out.status.success(), "{}", text(&out.stderr));
        out
    };
    ok(Command::new("cc").arg("-c").arg("-o").arg(&obj).arg(&src));
    ok(Command::new("ar")
        .arg("rcs")
        .arg(ext.join("libjoined.a"))
        .arg(&obj));
    std::fs::write(
        r.ws.join("src/main.rs"),
        "extern \"C\" { fn joined_value() -> i32; }\n\
         fn main() { println!(\"{}\", unsafe { joined_value() }); }\n",
    )
    .unwrap();
    for dir in [
        format!("link-arg=-L{}", s(&ext)),
        format!("link-arg=-Wl,-L{}", s(&ext)),
    ] {
        let bin = r.args(&[
            "--crate-name",
            "app",
            "--edition=2021",
            "src/main.rs",
            "--crate-type",
            "bin",
            "--emit=dep-info,link",
            "-C",
            "metadata=b1",
            "-C",
            "extra-filename=-b1",
            "-C",
            &dir,
            "-C",
            "link-arg=-ljoined",
        ]);
        let app = r.deps().join("app-b1");
        let out = r.compile(&bin);
        assert!(out.status.success(), "{dir}: {}", text(&out.stderr));
        let here = std::fs::read(&app).unwrap();
        std::fs::remove_file(&app).unwrap();
        let p = r.prepare(&bin, Some(&link));
        r.restore(&outputs(r.run(&p, &mut Sink::default())));
        assert_eq!(text(&ok(&mut Command::new(&app)).stdout), "43\n", "{dir}");
        assert!(std::fs::read(&app).unwrap() == here, "{dir}: other bytes");
    }
}

/// What proving a job's inputs costs each side: 300 inputs of 4 KiB to 4 MiB, with the marks of
/// their bytes unknown (each read once) and known.
#[cfg(unix)]
#[test]
#[ignore = "a measurement: run alone, in release"]
fn measure_input_proofs() {
    use mmrc::remote::basis::{Prover, marks_of, proven};
    let cpu = || {
        // SAFETY: getrusage fills the struct it is given.
        let mut u: libc::rusage = unsafe { std::mem::zeroed() };
        unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut u) };
        let tv = |t: libc::timeval| Duration::new(t.tv_sec as u64, t.tv_usec as u32 * 1000);
        tv(u.ru_utime) + tv(u.ru_stime)
    };
    let td = tempfile::tempdir().unwrap();
    let store = Store::open(&td.path().join("s"), u64::MAX).unwrap();
    let mut held = store.pending(&[]);
    let mut total = 0;
    let files: std::collections::HashMap<[u8; 32], PathBuf> = (0..300u64)
        .map(|i| {
            let mut b = vec![0u8; 4096 << (i % 11)];
            (blake3::Hasher::new()
                .update(&i.to_le_bytes())
                .finalize_xof())
            .fill(&mut b);
            total += b.len();
            let f = td.path().join(i.to_string());
            std::fs::write(&f, &b).unwrap();
            (held.put_blob(&f).unwrap(), f)
        })
        .collect();
    let ds: Vec<[u8; 32]> = files.keys().copied().collect();
    println!("{} inputs, {total} bytes", ds.len());
    let (me, peer) = ([1; 16], [2; 16]);
    let prove = || {
        let marks = marks_of(&ds, &|d| std::fs::File::open(&files[d]));
        let by = Prover::new(&me, &peer);
        let claims: Vec<_> = marks.iter().map(|(d, m)| (*d, by.proof(m))).collect();
        claims
    };
    for _ in 0..5 {
        let claims = prove();
        assert_eq!(claims.len(), ds.len());
        let time = |what: &str, f: &dyn Fn()| {
            for state in ["cold", "warm"] {
                if state == "cold" {
                    mmrc::mark::forget_all();
                }
                let (t, c) = (Instant::now(), cpu());
                f();
                println!(
                    "{what} {state}: {:?} wall, {:?} cpu",
                    t.elapsed(),
                    cpu() - c
                );
            }
        };
        time("client", &|| drop(prove()));
        time("peer", &|| {
            assert_eq!(proven(&store, &me, &peer, claims.clone()).len(), ds.len());
        });
        // What the peer did for each input before: a look in the store.
        time("peer, look only", &|| {
            assert!(ds.iter().all(|d| store.has_blob(d)));
        });
    }
}
