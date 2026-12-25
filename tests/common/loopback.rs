//! Loopback peers: a second (third, ...) daemon on this machine, each with its own `HOME` and
//! `MMRC_DIR`, in one farm with the client, reached over the farm's TLS on 127.0.0.1. A
//! peer written by a test (a fake daemon on a Unix socket) is reached through a relay: a TLS
//! listener with an identity of its own that bridges each connection to that socket. Tests
//! never touch a real host.

use super::harness::{
    BIN, DAEMON_PATIENCE, kill_if_unreaped, scrub, scrubbed_env, set_env, spawn_logged,
};
use super::inproc::InProcess;
use super::scratch::Scratch;
use mmrc::config::{Config, Paths};
use mmrc::daemon::server::{Daemon, Options};
use mmrc::daemon::state::State;
use mmrc::farm::members::{Body, How, Role};
use mmrc::farm::membership::Membership;
use mmrc::net::identity::{Identity, PublicKey, node_of};
use mmrc::net::tls::{self, Admit};
use mmrc::remote::proto::NodeId;
use mmrc::remote::transport::{Link, LinkOpts, LinkTarget};
use mmrc::spawn::{LongChild, Spec};
use mmrc::sys::net::{UnixListener, UnixStream};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The name every loopback peer goes by (no real host names in tests).
pub const PEER_HOST: &str = "peer";
/// The client daemon's name.
pub const CLIENT_HOST: &str = "client";

/// A temp dir holding loopback peers (`<root>/<name>/{home,state}`) and the client's state dir
/// (`<root>/client`). Dropping it stops every peer's daemon, and kills each daemon
/// [`PeerWorld::start_daemon`] started that is still running then (a test that failed); the
/// daemons run in this process have ended before its dir goes.
pub struct PeerWorld {
    /// The daemons run in this process.
    in_process: Mutex<Vec<InProcess>>,
    pub root: Scratch,
    peers: Mutex<Vec<PathBuf>>,
    /// The pids of the daemons [`PeerWorld::start_daemon`] started.
    daemons: Mutex<Vec<mmrc::sys::Pid>>,
}

impl Default for PeerWorld {
    fn default() -> Self {
        Self::new()
    }
}

impl PeerWorld {
    pub fn new() -> PeerWorld {
        PeerWorld {
            in_process: Mutex::new(Vec::new()),
            root: Scratch::new("rfp"),
            peers: Mutex::new(Vec::new()),
            daemons: Mutex::new(Vec::new()),
        }
    }

    /// The client daemon's state dir.
    pub fn client_dir(&self) -> PathBuf {
        self.root.path().join("client")
    }

    /// The client daemon's options: its state dir, its name, and a farm listener on a free
    /// port.
    pub fn client_options(&self) -> Options {
        let dir = self.client_dir();
        let paths = Paths {
            socket: dir.join("daemon.sock"),
            config_file: dir.join("none.toml"),
            dir,
        };
        let mut o = Options::for_paths(&paths);
        o.test_mem = Some(plenty_of_memory());
        o.farm_port = Some(0);
        o.hooks.set_host(CLIENT_HOST);
        o
    }

    /// A peer named `name`, a member of the client's farm, with `config_toml` as its
    /// `~/.config/mmrc/config.toml` (a free farm port unless it names one, and no toolchain
    /// installs for others unless it says so: a test never installs a real toolchain). Returns
    /// its dir `p` (`p/home` is its `HOME`, `p/state` its `MMRC_DIR`).
    pub fn peer(&self, name: &str, config_toml: &str) -> PathBuf {
        let p = self.loner(name, config_toml);
        self.pair(&p);
        p
    }

    /// Like [`PeerWorld::peer`], in no farm with the client.
    pub fn loner(&self, name: &str, config_toml: &str) -> PathBuf {
        let p = self.root.path().join(name);
        std::fs::create_dir_all(p.join("state")).unwrap();
        let mut text = config_toml.to_string();
        if !text.contains("accept_toolchain_installs") {
            text = format!("accept_toolchain_installs = false\n{text}");
        }
        if !text.contains("farm_port") {
            text = format!("farm_port = 0\n{text}");
        }
        super::harness::write_config_in(&p.join("home"), &text);
        self.peers.lock().unwrap().push(p.clone());
        p
    }

    /// Make the machines with state dirs `dirs` (named as given) one farm before any of their
    /// daemons starts: the first founds it (or keeps the farm it has), the others are its
    /// admins, and every one holds every record.
    pub fn one_farm(dirs: &[(&Path, &str)]) {
        let ms: Vec<Membership> = dirs
            .iter()
            .map(|(d, n)| {
                std::fs::create_dir_all(d).unwrap();
                Membership::open(d, Some(n)).unwrap()
            })
            .collect();
        for m in &ms[1..] {
            if !ms[0].view().is_member(&m.key()) {
                ms[0]
                    .add(Body::Member {
                        key: m.key(),
                        role: Role::Admin,
                        how: How::Code,
                    })
                    .unwrap();
            }
        }
        for m in &ms[1..] {
            if m.farm_id() != ms[0].farm_id() {
                m.adopt(ms[0].records(), ms[0].secret()).unwrap();
            }
            ms[0].merge(&m.records().records);
        }
        let all = ms[0].records();
        for m in &ms[1..] {
            m.merge(&all.records);
        }
    }

    /// The client and peer `p` in one farm (before either daemon starts; [`PeerWorld::peer`]
    /// does it).
    pub fn pair(&self, p: &Path) {
        let name = p.file_name().unwrap().to_str().unwrap().to_string();
        Self::one_farm(&[(&self.client_dir(), CLIENT_HOST), (&p.join("state"), &name)]);
    }

    /// The key of the machine with state dir `dir`.
    pub fn key_of(dir: &Path) -> PublicKey {
        Identity::load_or_create(dir).unwrap().public()
    }

    /// Where the daemon with state dir `dir` takes farm connections (waits for its listener).
    pub fn address(dir: &Path) -> SocketAddr {
        let file = dir.join("farm-port");
        let deadline = Instant::now() + DAEMON_PATIENCE;
        loop {
            if let Ok(t) = std::fs::read_to_string(&file)
                && let Ok(port) = t.trim().parse::<u16>()
            {
                return SocketAddr::from(([127, 0, 0, 1], port));
            }
            assert!(
                Instant::now() < deadline,
                "{} never listened",
                dir.display()
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Tell the machine with state dir `dir` (its daemon not running) that `key` is at `at`.
    pub fn introduce(dir: &Path, key: &PublicKey, at: SocketAddr) {
        let m = Membership::open(dir, None).unwrap();
        m.heard(key, &[at]);
    }

    /// Tell running daemon `st` that `key` is at `at`, and retry its links now.
    pub fn introduce_live(st: &State, key: &PublicKey, at: SocketAddr) {
        st.membership.heard(key, &[at]);
        st.peers.nudge();
    }

    /// Tell running daemon `st` where peer `p`'s daemon listens.
    pub fn introduce_peer(st: &State, p: &Path) {
        let dir = p.join("state");
        Self::introduce_live(st, &Self::key_of(&dir), Self::address(&dir));
    }

    /// Tell the client (its daemon not running) where started peer `p`'s daemon listens.
    pub fn meet(&self, p: &Path) {
        let dir = p.join("state");
        Self::introduce(&self.client_dir(), &Self::key_of(&dir), Self::address(&dir));
    }

    /// The client's node id (its key's).
    pub fn client_node(&self) -> NodeId {
        node_of(&Self::key_of(&self.client_dir()))
    }

    /// A link from the client (no daemon of its own) to started peer `p`, paired with it
    /// before `p` started. Hellos on it name [`PeerWorld::client_node`].
    pub fn link(&self, p: &Path) -> Arc<Link> {
        link_from(&self.client_dir(), CLIENT_HOST, &p.join("state"))
    }

    /// A peer `name` the test serves itself on Unix socket `socket`: a member of the client's
    /// farm (before the client starts), reached through a relay that bridges each proven
    /// connection to `socket` (its port in the state dir's `farm-port`, as a daemon's). Returns
    /// its state dir.
    pub fn relayed(&self, name: &str, socket: &Path) -> PathBuf {
        let dir = self.root.path().join(name).join("state");
        Self::one_farm(&[(&self.client_dir(), CLIENT_HOST), (&dir, name)]);
        let at = relay(&dir, socket.to_path_buf());
        std::fs::write(dir.join("farm-port"), at.port().to_string()).unwrap();
        Self::introduce(&self.client_dir(), &Self::key_of(&dir), at);
        dir
    }

    /// Run `BIN daemon` as peer `p` (its `HOME` and `MMRC_DIR`, its name, plus `env`, e.g. the
    /// `MMRC_TEST_*` hooks) and wait until it listens. Output goes to
    /// `p/state/test-daemon.log`. Spawned through [`spawn_logged`].
    pub fn start_daemon(&self, p: &Path, env: &[(&str, &str)]) -> LongChild {
        let log = std::fs::File::create(p.join("state/test-daemon.log")).unwrap();
        let mut vars = scrubbed_env();
        set_env(&mut vars, "HOME", p.join("home"));
        // Its own too: its rustup is looked for there.
        set_env(&mut vars, "CARGO_HOME", p.join("home/.cargo"));
        set_env(&mut vars, "MMRC_DIR", p.join("state"));
        set_env(&mut vars, "MMRC_TEST_SERVICE_DRY_RUN", "1");
        set_env(
            &mut vars,
            "MMRC_TEST_HOST",
            p.file_name().unwrap().to_str().unwrap(),
        );
        for (k, v) in env {
            set_env(&mut vars, k, v);
        }
        let spec = Spec {
            program: BIN.into(),
            args: vec!["daemon".into()],
            env: vars,
            cwd: Some(p.join("home")),
        };
        let mut child = spawn_logged(&spec, log, &[]);
        self.daemons.lock().unwrap().push(child.pid);
        let socket = p.join("state/daemon.sock");
        let deadline = Instant::now() + DAEMON_PATIENCE;
        while UnixStream::connect(&socket).is_err() {
            if let Some(st) = child.try_wait().unwrap() {
                let log = std::fs::read_to_string(p.join("state/test-daemon.log"));
                panic!(
                    "peer daemon exited early ({st}): {}",
                    log.unwrap_or_default()
                );
            }
            assert!(Instant::now() < deadline, "peer daemon never came up");
            std::thread::sleep(Duration::from_millis(20));
        }
        child
    }

    /// Peer `p`'s daemon in this process, listening on `p/state/daemon.sock` and a free farm
    /// port, for tests that need `Options` hooks.
    pub fn start_in_process(
        &self,
        p: &Path,
        mut cfg: Config,
        tweak: impl FnOnce(&mut Options),
    ) -> Arc<State> {
        let dir = p.join("state");
        let paths = Paths {
            socket: dir.join("daemon.sock"),
            config_file: super::harness::config_in(&p.join("home")),
            dir,
        };
        crate::common::inproc::isolate(&mut cfg, &paths);
        if cfg.accept_toolchain_installs.is_none() {
            cfg.accept_toolchain_installs = Some(false);
        }
        let mut opts = Options::for_paths(&paths);
        opts.test_mem = Some(plenty_of_memory());
        opts.farm_port = Some(0);
        opts.hooks
            .set_host(p.file_name().unwrap().to_str().unwrap());
        tweak(&mut opts);
        let daemon = Daemon::new(&paths, cfg, opts);
        let state = daemon.state().clone();
        let listener = UnixListener::bind(&paths.socket).unwrap();
        self.serve(daemon, listener);
        state
    }

    /// Serve `listener` with `daemon`, whose dirs are in this world, on a thread of its own.
    pub fn serve(&self, daemon: Daemon, listener: UnixListener) {
        let p = InProcess::serve(daemon, listener);
        self.in_process.lock().unwrap().push(p);
    }

    /// `daemon`, whose dirs are in this world, which the test holds.
    pub fn hold(&self, daemon: Daemon) -> Daemon {
        let p = InProcess::of(&daemon);
        self.in_process.lock().unwrap().push(p);
        daemon
    }
}

/// A link from the machine with state dir `from` (named `name`, no daemon of its own) to the
/// started daemon with state dir `to`, in one farm with it.
pub fn link_from(from: &Path, name: &str, to: &Path) -> Arc<Link> {
    link_via(from, name, to, PeerWorld::address(to))
}

/// [`link_from`], the daemon reached at `at` (a proxy to it).
pub fn link_via(from: &Path, name: &str, to: &Path, at: SocketAddr) -> Arc<Link> {
    link_with(from, name, to, at, |_| {})
}

/// [`link_via`], its options `tweak`ed.
pub fn link_with(
    from: &Path,
    name: &str,
    to: &Path,
    at: SocketAddr,
    tweak: impl FnOnce(&mut Options),
) -> Arc<Link> {
    let key = PeerWorld::key_of(to);
    let m = Membership::open(from, Some(name)).unwrap();
    m.heard(&key, &[at]);
    let target = m.name_of(&key).expect("in one farm");
    let me = m.identity().clone();
    let paths = Paths {
        socket: from.join("daemon.sock"),
        config_file: from.join("none.toml"),
        dir: from.to_path_buf(),
    };
    let mut opts = Options::for_paths(&paths);
    tweak(&mut opts);
    let opts = LinkOpts::from_options(&opts, Arc::new(AtomicU16::new(0)));
    Link::start(LinkTarget { key, name: target }, me, Arc::new(m), opts)
}

/// A relay for the machine with state dir `dir`: a TLS listener on 127.0.0.1 proving that
/// machine's key, which bridges each proven connection to `socket`. Runs until the process
/// ends. Returns its address.
pub fn relay(dir: &Path, socket: PathBuf) -> SocketAddr {
    let me = Identity::load_or_create(dir).unwrap();
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let at = l.local_addr().unwrap();
    std::thread::spawn(move || {
        for tcp in l.incoming() {
            let Ok(tcp) = tcp else { continue };
            let me = me.clone();
            let socket = socket.clone();
            std::thread::spawn(move || {
                let admit = |_: &PublicKey, _| Admit::Yes;
                let Ok((mut s, _, _)) = tls::accept(tcp, &me, Duration::from_secs(5), &admit)
                else {
                    return;
                };
                let _ = s.sock.set_read_timeout(None);
                let _ = s.sock.set_write_timeout(None);
                // Connections that close before sending anything (link probes) never reach
                // `socket`.
                let mut first = vec![0u8; 4096];
                let n = match std::io::Read::read(&mut s, &mut first) {
                    Ok(0) | Err(_) => return,
                    Ok(n) => n,
                };
                first.truncate(n);
                let Ok(unix) = UnixStream::connect(&socket) else {
                    return;
                };
                let tls::ServerStream { conn, sock, .. } = s;
                let _ = mmrc::net::bridge::spawn_to(
                    rustls::Connection::Server(conn),
                    sock,
                    unix,
                    first,
                );
            });
        }
    });
    at
}

/// A TCP proxy on 127.0.0.1 to `to` that can be cut: while cut, it closes every connection,
/// open or new. Runs until the process ends.
pub struct Proxy {
    pub at: SocketAddr,
    cut: Arc<AtomicBool>,
    open: Arc<Mutex<Vec<TcpStream>>>,
    refused: Arc<AtomicU64>,
}

impl Proxy {
    pub fn start(to: SocketAddr) -> Proxy {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let at = l.local_addr().unwrap();
        let cut = Arc::new(AtomicBool::new(false));
        let open = Arc::new(Mutex::new(Vec::<TcpStream>::new()));
        let refused = Arc::new(AtomicU64::new(0));
        let (c, o, r) = (cut.clone(), open.clone(), refused.clone());
        std::thread::spawn(move || {
            for a in l.incoming() {
                let Ok(a) = a else { continue };
                if c.load(Ordering::SeqCst) {
                    r.fetch_add(1, Ordering::SeqCst);
                    continue;
                }
                let Ok(b) = TcpStream::connect(to) else {
                    continue;
                };
                {
                    let mut o = o.lock().unwrap();
                    o.push(a.try_clone().unwrap());
                    o.push(b.try_clone().unwrap());
                }
                let (a2, b2) = (a.try_clone().unwrap(), b.try_clone().unwrap());
                std::thread::spawn(move || pipe(a, b2));
                std::thread::spawn(move || pipe(b, a2));
            }
        });
        Proxy {
            at,
            cut,
            open,
            refused,
        }
    }

    /// A proxy that starts cut.
    pub fn start_cut(to: SocketAddr) -> Proxy {
        let p = Proxy::start(to);
        p.cut();
        p
    }

    /// The connections closed while cut.
    pub fn refused(&self) -> u64 {
        self.refused.load(Ordering::SeqCst)
    }

    /// Close every open connection and every new one until [`Proxy::mend`].
    pub fn cut(&self) {
        self.cut.store(true, Ordering::SeqCst);
        for s in self.open.lock().unwrap().drain(..) {
            let _ = s.shutdown(Shutdown::Both);
        }
    }

    pub fn mend(&self) {
        self.cut.store(false, Ordering::SeqCst);
    }
}

/// A free TCP port on 127.0.0.1 (free when asked; a daemon given it binds it a moment later).
pub fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// Keep the machine with state dir `dir` (its daemon not running) from linking to `key`: it
/// still serves it.
pub fn disable(dir: &Path, key: &PublicKey) {
    let m = Membership::open(dir, None).unwrap();
    let id: String = key.iter().map(|b| format!("{b:02x}")).collect();
    m.set_local(|l| {
        l.disabled.insert(id);
    });
}

/// Copy `from` to `to` until `from` ends, then end `to`'s writes.
fn pipe(mut from: TcpStream, mut to: TcpStream) {
    let _ = std::io::copy(&mut from, &mut to);
    let _ = to.shutdown(Shutdown::Write);
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

impl Drop for PeerWorld {
    fn drop(&mut self) {
        // Every daemon is ended before any is waited for: each holds the others' links.
        let mut served = std::mem::take(&mut *lock(&self.in_process));
        for d in &mut served {
            d.stop();
        }
        for p in lock(&self.peers).iter() {
            let mut c = Command::new(BIN);
            scrub(&mut c);
            let _ = c
                .arg("stop")
                .env("HOME", p.join("home"))
                .env("MMRC_DIR", p.join("state"))
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        // One that did not stop (a test that failed may have left it stopped by SIGSTOP).
        for &pid in lock(&self.daemons).iter() {
            kill_if_unreaped(pid);
        }
    }
}

/// Write an executable script.
#[cfg(unix)]
pub fn write_script(path: &Path, text: &str) {
    use std::os::unix::fs::PermissionsExt;
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, text).unwrap();
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::rename(&tmp, path).unwrap();
    super::program::settled(path);
}

/// 1 TiB free, normal pressure: in-process daemons admit by tokens alone, whatever this machine
/// has free (memory tests inject their own).
pub fn plenty_of_memory() -> mmrc::daemon::memory::MemSample {
    mmrc::daemon::memory::MemSample {
        available: 1 << 40,
        physical: 1 << 40,
        pressure: mmrc::daemon::memory::Pressure::Normal,
    }
}
