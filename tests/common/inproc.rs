//! An in-process daemon on a temp socket, driven by scripted fake wrappers over `UnixStream`
//! (moved out of `tests/daemon_flow.rs`): the harness, the fake wrapper client and the helpers
//! that build cargo-shaped requests and run the real `rustc` from PATH as a leader would.
//!
//! Target dirs are shaped like cargo 1.100's: `<t>/.rustc_info.json` and per-unit out dirs at
//! `<t>/debug/build/<pkg>/<16hex>/out`.

use super::scratch::Scratch;
use mmrc::config::{Config, Paths};
use mmrc::daemon::janitor::Janitor;
use mmrc::daemon::server::{Daemon, Options};
use mmrc::daemon::state::{End, State};
use mmrc::daemon::stats::StatsSnapshot;
use mmrc::protocol::{
    Channel, ClientMsg, Control, ControlReply, HelloReply, Request, ServerMsg, Status,
    client_hello, control, is_artifact_line, read_frame, write_frame,
};
use mmrc::sys::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Generous: the machine running these tests may be heavily loaded.
pub const PATIENCE: Duration = Duration::from_secs(300);
pub const OUT_HASH: &str = "0123456789abcdef";

pub const LIB_RS: &str = r#"include!(concat!(env!("OUT_DIR"), "/gen.rs"));
pub fn flag() -> &'static str { option_env!("RF_TEST_FLAG").unwrap_or("none") }
pub fn answer() -> u32 { GEN + 1 }
fn unused_helper() {}
"#;
pub const GEN_RS: &str = "pub const GEN: u32 = 41;\n";
pub const BROKEN_RS: &str = "pub fn answer() -> u32 { \"not a number\" }\n";

/// A daemon run in this process: dropped, it ends, and the drop returns once nothing of it is
/// left (its state, its janitor), so its dirs hold no open file and nothing writes them again.
pub struct InProcess {
    state: Weak<State>,
    janitor: Weak<Janitor>,
    serving: Option<JoinHandle<std::io::Result<()>>>,
}

impl InProcess {
    /// `daemon`, which the test holds.
    pub fn of(daemon: &Daemon) -> InProcess {
        InProcess {
            state: Arc::downgrade(daemon.state()),
            janitor: Arc::downgrade(&daemon.state().janitor),
            serving: None,
        }
    }

    /// Serve `listener` with `daemon` on a thread of its own.
    pub fn serve(daemon: Daemon, listener: UnixListener) -> InProcess {
        let mut p = InProcess::of(&daemon);
        p.serving = Some(std::thread::spawn(move || daemon.serve(listener)));
        p
    }
}

impl InProcess {
    /// End it: it serves no more, and its links to other daemons close. What other daemons
    /// opened to it holds it until they end.
    pub fn stop(&mut self) {
        let until = Instant::now() + Duration::from_secs(60);
        if let Some(t) = self.serving.take() {
            // Asked again until it ends: `serve` takes the word only once it runs.
            while !t.is_finished() && Instant::now() < until {
                if let Some(st) = self.state.upgrade() {
                    st.peers.stop_all();
                    let ends = st.ends.lock().unwrap_or_else(|p| p.into_inner()).clone();
                    if let Some(tx) = ends {
                        let _ = tx.send(End::Shutdown);
                    }
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        if let Some(st) = self.state.upgrade() {
            st.peers.stop_all();
            st.stores.stop_janitor();
        }
    }
}

impl Drop for InProcess {
    fn drop(&mut self) {
        self.stop();
        let until = Instant::now() + Duration::from_secs(60);
        while (self.state.strong_count() > 0 || self.janitor.strong_count() > 0)
            && Instant::now() < until
        {
            std::thread::sleep(Duration::from_millis(2));
        }
        let left = (self.state.strong_count(), self.janitor.strong_count());
        if left != (0, 0) && !std::thread::panicking() {
            panic!("an in-process daemon never ended: {left:?} of its state and janitor are held");
        }
    }
}

/// Dropped in this order: the test's hold on the state, the daemon, its dir.
pub struct Harness {
    pub state: Arc<State>,
    pub ws: PathBuf,
    _daemon: InProcess,
    pub tmp: Scratch,
}

impl Harness {
    pub fn start(cfg: Config, tweak: impl FnOnce(&mut Options)) -> Harness {
        Harness::start_seeded(cfg, |_| {}, tweak)
    }

    /// [`Harness::start`], `seed` given the state dir before the daemon starts (to put a farm
    /// membership there).
    pub fn start_seeded(
        mut cfg: Config,
        seed: impl FnOnce(&Path),
        tweak: impl FnOnce(&mut Options),
    ) -> Harness {
        let tmp = Scratch::new("rfd");
        let dir = tmp.path().join("state");
        std::fs::create_dir_all(&dir).unwrap();
        seed(&dir);
        let paths = Paths {
            socket: dir.join("d.sock"),
            config_file: tmp.path().join("no-config.toml"),
            dir,
        };
        isolate(&mut cfg, &paths);
        // Whatever this machine's volume has free: the default floor empties the store below it.
        cfg.min_free_bytes = cfg.min_free_bytes.or(Some(0));
        let mut opts = Options::for_paths(&paths);
        // Plenty of memory, whatever this machine has free now: admission by tokens alone
        // (memory tests set their own).
        opts.test_mem = Some(mmrc::daemon::memory::MemSample {
            available: 1 << 40,
            physical: 1 << 40,
            pressure: mmrc::daemon::memory::Pressure::Normal,
        });
        tweak(&mut opts);
        let daemon = Daemon::new(&paths, cfg, opts);
        let state = daemon.state().clone();
        let listener = UnixListener::bind(&paths.socket).unwrap();
        let _daemon = InProcess::serve(daemon, listener);
        // Canonical, as the wrapper's cwd (from getcwd) is: the checkout remap must match
        // rustc's own view of its working dir. On Windows without the `\\?\` prefix, as
        // `current_dir` gives it.
        let ws = mmrc::sys::fs::simplified(&tmp.path().canonicalize().unwrap()).join("ws");
        std::fs::create_dir_all(ws.join("src")).unwrap();
        std::fs::write(ws.join("src/lib.rs"), LIB_RS).unwrap();
        Harness {
            state,
            ws,
            _daemon,
            tmp,
        }
    }

    #[allow(clippy::should_implement_trait)]
    pub fn default() -> Harness {
        Harness::start(cfg(4), |_| {})
    }

    /// A cargo-1.100-shaped target dir with the unit's generated `gen.rs`.
    pub fn target(&self, name: &str) -> PathBuf {
        let t = self.tmp.path().join(name);
        std::fs::create_dir_all(t.join("debug/deps")).unwrap();
        std::fs::write(t.join(".rustc_info.json"), "{}").unwrap();
        let out = out_dir(&t);
        std::fs::create_dir_all(&out).unwrap();
        std::fs::write(out.join("gen.rs"), GEN_RS).unwrap();
        t
    }

    pub fn connect(&self, req: Request) -> Client {
        let mut s = dial(&self.state.paths.socket);
        write_frame(&mut s, &ClientMsg::Request(req)).unwrap();
        Client {
            s,
            state: self.state.clone(),
        }
    }

    /// `c` sent to the daemon, as the CLI sends it.
    pub fn control(&self, c: Control) -> ControlReply {
        control(&self.state.paths.socket, c, PATIENCE).unwrap()
    }

    /// The daemon's `status`.
    pub fn status(&self) -> Status {
        match self.control(Control::Status) {
            ControlReply::Status(s) => *s,
            other => panic!("expected Status, got {other:?}"),
        }
    }

    /// The daemon's `stats`.
    pub fn stats(&self) -> StatsSnapshot {
        match self.control(Control::Stats) {
            ControlReply::Stats(s) => *s,
            other => panic!("expected Stats, got {other:?}"),
        }
    }

    /// Counter `name`, read through the snapshot as `stats --json` shows it.
    pub fn stat(&self, name: &str) -> u64 {
        serde_json::to_value(self.state.stats.snapshot()).unwrap()[name]
            .as_u64()
            .unwrap()
    }
}

/// Keep an in-process daemon of `paths` inside its temp dir: it runs in the test process,
/// whose environment is the developer's, so anything the `Config` leaves to the environment
/// would be the developer's real state. The pool root defaults to `<state>/pools` (else
/// `config::paths()`, the developer's pools, which its janitor would size and evict); then
/// panic if any of its paths lies outside the test's temp roots.
pub fn isolate(cfg: &mut Config, paths: &Paths) {
    use crate::common::harness::assert_in_temp;
    if cfg.pool_root.is_none() {
        cfg.pool_root = Some(paths.dir.join("pools"));
    }
    for p in [&paths.dir, &paths.socket, &paths.config_file] {
        assert_in_temp(p);
    }
    assert_in_temp(&cfg.pool_root_dir());
    for (_, root) in cfg.store_overrides() {
        assert_in_temp(&root);
    }
}

/// `slots` compile slots (`cores`; the jobserver's FIFO holds the same `cores` tokens).
pub fn cfg(slots: usize) -> Config {
    Config {
        cores: Some(slots),
        ..Config::default()
    }
}

/// A connection to the daemon on `socket` that has said the local hello and been accepted.
pub fn dial(socket: &Path) -> UnixStream {
    let mut s = UnixStream::connect(socket).unwrap();
    s.set_read_timeout(Some(PATIENCE)).unwrap();
    assert_eq!(
        client_hello(&mut s, Channel::Local).unwrap(),
        HelloReply::Accept
    );
    s
}

pub fn out_dir(t: &Path) -> PathBuf {
    t.join("debug/build/foo").join(OUT_HASH).join("out")
}

pub fn s(p: &Path) -> String {
    p.to_str().unwrap().to_string()
}

/// rustc arguments as cargo passes them for a lib unit, plus the wrapper's target remap.
pub fn lib_args(t: &Path, crate_name: &str) -> Vec<String> {
    let deps = t.join("debug/deps");
    let mut v: Vec<String> = [
        "--crate-name",
        crate_name,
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
        "--out-dir",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    v.push(s(&deps));
    v.push("-L".into());
    v.push(format!("dependency={}", s(&deps)));
    v.push(format!("--remap-path-prefix={}=/mmrc-target", s(t)));
    v
}

/// The wrapper's environment for a unit in target dir `t`: ours as [`super::harness::scrub`]
/// leaves it for a subprocess (no `MMRC_*`, `CARGO*` or `RUSTC*` from the developer's shell or
/// an outer pooled `cargo test`, the test `HOME` and `CARGO_HOME`), so a request means the same
/// however the suite was started. Jobserver variables are dropped: the fake leader runs rustc
/// without the build's jobserver fds.
pub fn env_for(t: &Path) -> Vec<(String, String)> {
    let mut env: Vec<(String, String)> = super::harness::scrubbed_env()
        .into_iter()
        .map(|(k, v)| {
            (
                k.to_string_lossy().into_owned(),
                v.to_string_lossy().into_owned(),
            )
        })
        .filter(|(k, _)| !matches!(k.as_str(), "RF_TEST_FLAG" | "OUT_DIR"))
        .collect();
    env.push(("OUT_DIR".into(), s(&out_dir(t))));
    env
}

/// The PATH rustc's sysroot and commit hash, as the wrapper finds them.
fn path_rustc() -> &'static (Option<PathBuf>, Option<String>) {
    static INFO: std::sync::OnceLock<(Option<PathBuf>, Option<String>)> =
        std::sync::OnceLock::new();
    INFO.get_or_init(|| {
        let out = |a: &[&str]| {
            Command::new("rustc")
                .args(a)
                .output()
                .ok()
                .filter(|o| o.status.success())
                .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        };
        let sysroot = out(&["--print", "sysroot"]).map(|s| PathBuf::from(s.trim()));
        let hash = out(&["-vV"]).and_then(|v| mmrc::toolchain::commit_hash(&v));
        (sysroot, hash)
    })
}

/// The wrapper's request for `args` run in checkout `ws`: like the wrapper, its full remap
/// prefix ([`mmrc::key::wrapper_remaps`]) first. A trailing target remap (as
/// [`lib_args`] adds) is dropped: the prefix has it.
pub fn request(ws: &Path, mut args: Vec<String>, env: Vec<(String, String)>) -> Request {
    if args.last().is_some_and(|a| a.ends_with("=/mmrc-target")) {
        args.pop();
    }
    let os: Vec<std::ffi::OsString> = args.iter().map(Into::into).collect();
    if let mmrc::args::Parsed::Args(parsed) = mmrc::args::parse(&os, ws) {
        let (sysroot, hash) = path_rustc();
        let roots = mmrc::key::Roots::of(&parsed, &env);
        let prefix =
            mmrc::key::wrapper_remaps(&parsed, &roots, sysroot.as_deref(), hash.as_deref())
                .into_iter()
                .map(|(from, to)| format!("--remap-path-prefix={}={to}", s(&from)));
        args.splice(0..0, prefix);
    }
    Request {
        tools: vec!["rustc".into()],
        args,
        cwd: s(ws),
        env,
        // A live cargo: this test process (requests' builds differ by target dir).
        cargo_pid: std::process::id(),
    }
}

pub fn unit(h: &Harness, t: &Path) -> Request {
    request(&h.ws, lib_args(t, "foo"), env_for(t))
}

pub fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

pub struct Client {
    pub s: UnixStream,
    /// The daemon's state, for what its decisions carry.
    pub state: Arc<State>,
}

/// What a fake wrapper saw while relaying a hit or follow.
#[derive(Debug, Default)]
pub struct Relay {
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub end: Option<ServerMsg>,
    pub heartbeats: usize,
}

impl Client {
    /// The `RunLocal` decision this daemon sends: with its jobserver's current FIFO (Windows:
    /// semaphore).
    pub fn run_local(&self, cache: bool) -> ServerMsg {
        ServerMsg::RunLocal {
            cache,
            jobserver: self.state.jobserver().map(|js| js.auth()),
        }
    }

    /// The next frame, notices aside (a request blocked past the cadence's first notice
    /// gets them; they say nothing about the decision). A compile's codegen loan of this
    /// daemon's jobserver reads as its current FIFO ([`Client::run_local`]): what is compared
    /// is that rustc draws on the machine's tokens.
    pub fn recv(&mut self) -> ServerMsg {
        loop {
            match read_frame(&mut self.s).expect("daemon frame") {
                ServerMsg::Notice(_) => continue,
                ServerMsg::RunLocal { cache, jobserver } => {
                    return ServerMsg::RunLocal {
                        cache,
                        jobserver: self.as_fifo(jobserver),
                    };
                }
                ServerMsg::RunIncremental { dir, jobserver } => {
                    return ServerMsg::RunIncremental {
                        dir,
                        jobserver: self.as_fifo(jobserver),
                    };
                }
                m => return m,
            }
        }
    }

    /// `auth`, or this daemon's FIFO if `auth` names a loan beside it
    /// (`jobserver-<tag>-loan-<slot>.fifo`; on Windows the semaphore whose name that file
    /// holds).
    fn as_fifo(&self, auth: Option<String>) -> Option<String> {
        let fifo = self.state.jobserver().map(|js| js.path())?;
        #[cfg(windows)]
        if let (Some(a), Some(dir)) = (auth.as_deref(), fifo.parent()) {
            let loan = std::fs::read_dir(dir)
                .into_iter()
                .flatten()
                .flatten()
                .any(|e| {
                    e.file_name().to_string_lossy().contains("-loan-")
                        && std::fs::read_to_string(e.path()).is_ok_and(|n| n.trim() == a)
                });
            if loan {
                return self.state.jobserver().map(|js| js.auth());
            }
        }
        let loan = auth
            .as_deref()
            .and_then(|a| a.strip_prefix("fifo:"))
            .map(Path::new);
        let beside = loan.is_some_and(|l| {
            l.parent() == fifo.parent()
                && l.file_name()
                    .is_some_and(|n| n.to_string_lossy().contains("-loan-"))
        });
        if beside {
            Some(format!("fifo:{}", fifo.display()))
        } else {
            auth
        }
    }

    /// Next frame that is not a heartbeat, `Queued` or `Watching` (the answer to each
    /// `Started`).
    pub fn recv_decision(&mut self) -> ServerMsg {
        loop {
            match self.recv() {
                ServerMsg::Heartbeat | ServerMsg::Queued | ServerMsg::Watching(_) => continue,
                m => return m,
            }
        }
    }

    pub fn send(&mut self, m: &ClientMsg) {
        write_frame(&mut self.s, m).unwrap();
    }

    /// Relay frames until `Done` or `RunLocal` (a re-elected leader or a rerun).
    pub fn relay(&mut self) -> Relay {
        let mut r = Relay::default();
        // Heartbeats keep every read short: bound the whole relay so a regression fails
        // instead of hanging.
        let deadline = Instant::now() + PATIENCE;
        loop {
            assert!(Instant::now() < deadline, "relay never ended: {r:?}");
            match self.recv() {
                ServerMsg::Stdout(b) => r.stdout.extend(b),
                ServerMsg::Stderr(b) => r.stderr.extend(b),
                ServerMsg::Heartbeat => r.heartbeats += 1,
                // `Follow`, `Hit`: a follower asked again.
                ServerMsg::Queued | ServerMsg::Follow | ServerMsg::Hit => {}
                m @ (ServerMsg::Done { .. } | ServerMsg::RunLocal { .. }) => {
                    r.end = Some(m);
                    return r;
                }
                m => panic!("unexpected frame while relaying: {m:?}"),
            }
        }
    }
}

/// rustc's captured output for one compile.
pub struct Compiled {
    pub stdout: Vec<u8>,
    pub stderr_lines: Vec<Vec<u8>>,
    pub code: i32,
}

/// Run rustc for `req` exactly as the wrapper does (request env, cwd), capturing output.
pub fn compile(req: &Request) -> Compiled {
    let out = Command::new(&req.tools[0])
        .args(&req.args)
        .current_dir(&req.cwd)
        .env_clear()
        .envs(req.env.iter().map(|(k, v)| (k, v)))
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let stderr_lines = out
        .stderr
        .split_inclusive(|&c| c == b'\n')
        .map(<[u8]>::to_vec)
        .collect();
    Compiled {
        stdout: out.stdout,
        stderr_lines,
        code: out.status.code().unwrap(),
    }
}

impl Compiled {
    pub fn stderr(&self) -> Vec<u8> {
        self.stderr_lines.concat()
    }

    /// Index just past the metadata artifact line.
    pub fn after_rmeta(&self) -> usize {
        self.stderr_lines
            .iter()
            .position(|l| is_artifact_line(l).is_some_and(|(_, e)| e == "metadata"))
            .expect("metadata artifact line")
            + 1
    }

    pub fn send_lines(&self, c: &mut Client, range: std::ops::Range<usize>) {
        for l in &self.stderr_lines[range] {
            c.send(&ClientMsg::Stderr(l.clone()));
        }
    }

    /// Send the rest of the output and `Exit`, then wait for `IngestAck`.
    pub fn finish(&self, c: &mut Client, from: usize) {
        if !self.stdout.is_empty() {
            c.send(&ClientMsg::Stdout(self.stdout.clone()));
        }
        self.send_lines(c, from..self.stderr_lines.len());
        c.send(&ClientMsg::Exit {
            code: self.code,
            max_rss: 0,
        });
        assert_eq!(c.recv_decision(), ServerMsg::IngestAck);
    }
}

/// Act as the leader's wrapper: expect `RunLocal{cache:true}`, compile, stream, exit, await ack.
pub fn lead(c: &mut Client, req: &Request) -> Compiled {
    assert_eq!(c.recv_decision(), c.run_local(true));
    let out = compile(req);
    out.finish(c, 0);
    out
}

pub fn rlib(t: &Path) -> PathBuf {
    t.join("debug/deps/libfoo-abc.rlib")
}

pub fn rmeta(t: &Path) -> PathBuf {
    t.join("debug/deps/libfoo-abc.rmeta")
}

pub fn dep_info(t: &Path) -> PathBuf {
    t.join("debug/deps/foo-abc.d")
}

pub fn count(hay: &[u8], needle: &str) -> usize {
    hay.windows(needle.len())
        .filter(|w| *w == needle.as_bytes())
        .count()
}

pub fn artifacts(stderr: &[u8]) -> Vec<(PathBuf, String)> {
    stderr
        .split_inclusive(|&c| c == b'\n')
        .filter_map(is_artifact_line)
        .collect()
}
