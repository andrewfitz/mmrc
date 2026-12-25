//! Wrapper tests: the built `mmrc` binary used as a rustc wrapper, against no daemon or a
//! scripted fake daemon on a temporary Unix socket.

use crate::common;

use mmrc::protocol::{ClientMsg, Request, ServerMsg, read_frame, server_hello, write_frame};
use mmrc::spawn::{Io, spawn_long_lived};
use mmrc::sys::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_mmrc");
/// Generous: the machine running these tests may be heavily loaded.
const PATIENCE: Duration = Duration::from_secs(180);

struct Fixture {
    dir: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::Builder::new().prefix("rfw").tempdir().unwrap();
        std::fs::write(
            dir.path().join("lib.rs"),
            "pub fn answer() -> u32 { 42 }\nfn unused() {}\n",
        )
        .unwrap();
        std::fs::create_dir(dir.path().join("out")).unwrap();
        Fixture { dir }
    }

    fn path(&self) -> &Path {
        self.dir.path()
    }

    fn socket(&self) -> PathBuf {
        self.path().join("d.sock")
    }

    fn rlib(&self) -> PathBuf {
        self.path().join("out/libdemo.rlib")
    }

    /// rustc arguments (after the tool) compiling `lib.rs` into `out/`.
    fn compile_args(&self) -> Vec<String> {
        [
            "--crate-name",
            "demo",
            "--edition=2021",
            "--crate-type",
            "lib",
            "--emit=dep-info,metadata,link",
            "--error-format=json",
            "--json=artifacts",
            "lib.rs",
            "--out-dir",
            "out",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect()
    }

    /// A shell script usable as a fake rustc.
    #[cfg(unix)]
    fn script(&self, name: &str, body: &str) -> PathBuf {
        let p = self.path().join(name);
        std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
        mmrc::sys::fs::set_mode(&p, 0o755).unwrap();
        p
    }

    fn wrapper(&self, argv: &[String]) -> Command {
        let mut c = Command::new(BIN);
        // Nothing from the outer environment that places state (`MMRC_CONFIG`,
        // `XDG_CONFIG_HOME`, ...): only this fixture's.
        common::harness::scrub(&mut c);
        c.args(argv)
            .current_dir(self.path())
            .env("MMRC_SOCKET", self.socket())
            .env("MMRC_DIR", self.path().join("state"))
            .env("MMRC_AUTOSTART", "0")
            // No service is installed in the test `HOME`: a daemon is expected only while
            // `daemon.lock` is held (never the developer's real service).
            .env("HOME", self.home())
            // The prefix's CARGO_HOME element, pinned ([`cargo_home_remap`]).
            .env("CARGO_HOME", self.cargo_home())
            .env_remove("MMRC_CARGO_HOME_REAL")
            .env_remove("MMRC_DISABLE")
            .stdin(Stdio::null());
        c
    }

    /// The wrapper's `CARGO_HOME` (never created).
    fn cargo_home(&self) -> PathBuf {
        self.home().join(".cargo")
    }

    /// The test `HOME`: no service installed and no config, unless a test puts them there.
    fn home(&self) -> PathBuf {
        let h = self.path().join("home");
        std::fs::create_dir_all(&h).unwrap();
        h
    }

    /// `mmrc <args>` against this fixture's state dir, socket and `HOME`.
    fn rf(&self, args: &[&str]) -> Command {
        let mut c = Command::new(BIN);
        common::harness::scrub(&mut c);
        c.args(args)
            .env("MMRC_SOCKET", self.socket())
            .env("MMRC_DIR", self.path().join("state"))
            .env("HOME", self.home())
            .env_remove("XDG_CONFIG_HOME")
            .stdin(Stdio::null());
        c
    }

    /// [`Fixture::wrapper`] that may ask for a daemon (autostart on, the fake `launchctl`, the
    /// test `HOME`, nothing from the outer environment's `MMRC_*`).
    fn autostart_wrapper(&self, argv: &[String]) -> Command {
        let mut c = self.rf(&[]);
        c.args(argv).current_dir(self.path()).env(
            "MMRC_TEST_LAUNCHCTL",
            common::harness::fake_launchctl(self.path()),
        );
        c
    }

    /// `mmrc stats` as JSON.
    fn stats(&self) -> serde_json::Value {
        let o = self.rf(&["stats"]).output().unwrap();
        assert_ok(&o);
        serde_json::from_slice(&o.stdout).unwrap()
    }
}

/// Whether a process holds `<state>/daemon.lock` (a daemon runs for the state dir): our own
/// non-blocking exclusive `flock` on it fails. No tool needed (`lsof` is not on every system).
fn lock_held(state: &Path) -> bool {
    common::harness::daemon_lock_held(state)
}

/// The pid of the daemon holding `<state>/daemon.lock`: the daemon writes `daemon.pid` once it
/// holds the lock, so with the lock held the file names it. `None` if the lock is free.
fn lock_holder(state: &Path) -> Option<u32> {
    let pid = std::fs::read_to_string(state.join("daemon.pid")).ok()?;
    let pid: u32 = pid.trim().parse().ok()?;
    lock_held(state).then_some(pid)
}

/// A shell function `children <pid>` printing the pids of `<pid>`'s children, one per line:
/// with `pgrep` where there is one, else from Linux's `/proc` (shell builtins only, so it
/// forks nothing itself), else [`NO_CHILDREN_TOOL`].
#[cfg(unix)]
const CHILDREN_SH: &str = "children() { \
    if command -v pgrep >/dev/null 2>&1; then pgrep -P \"$1\"; \
    elif [ -r \"/proc/$1/task/$1/children\" ]; then \
    k=; read -r k < \"/proc/$1/task/$1/children\"; [ -z \"$k\" ] || echo \"$k\"; \
    else echo 'neither pgrep nor /proc'; fi; }";

/// What [`CHILDREN_SH`] prints when it has no way to list children.
#[cfg(unix)]
const NO_CHILDREN_TOOL: &str = "neither pgrep nor /proc\n";

/// Stops (then kills) the daemon of a fixture's state dir when dropped, so a failing test
/// leaves no daemon behind. Never panics (it may run while a test is already panicking).
struct Reaper<'a>(&'a Fixture);

impl Drop for Reaper<'_> {
    fn drop(&mut self) {
        let _ = self.0.rf(&["stop"]).output();
        if let Some(pid) = lock_holder(&self.0.path().join("state"))
            && pid > 1
            && pid != std::process::id()
        {
            // The daemon that holds this test's own lock file.
            common::harness::kill_pid(pid as mmrc::sys::Pid);
        }
    }
}

fn with_tool(tool: &str, args: Vec<String>) -> Vec<String> {
    let mut v = vec![tool.to_string()];
    v.extend(args);
    v
}

/// The sysroot source remaps the wrapper prepends for `tool`: one per
/// `mmrc::key::SYSROOT_SRCS` dir its sysroot has, in order, if `-vV` names a commit hash.
fn sysroot_remaps(tool: &str) -> Vec<String> {
    let Some(hash) = Command::new(tool)
        .arg("-vV")
        .output()
        .ok()
        .and_then(|vv| mmrc::toolchain::commit_hash(&String::from_utf8_lossy(&vv.stdout)))
    else {
        return Vec::new();
    };
    let Ok(sr) = Command::new(tool).args(["--print", "sysroot"]).output() else {
        return Vec::new();
    };
    let sysroot = PathBuf::from(String::from_utf8_lossy(&sr.stdout).trim());
    mmrc::key::SYSROOT_SRCS
        .iter()
        .filter(|src| sysroot.join(src.dir).is_dir())
        .map(|src| {
            format!(
                "--remap-path-prefix={}={}{hash}",
                sysroot.join(src.dir).display(),
                src.to
            )
        })
        .collect()
}

/// The checkout remap for a compile with a relative crate root run in `f`'s dir (rustc's cwd,
/// as the wrapper sees it: symlinks resolved).
fn src_remap(f: &Fixture) -> String {
    format!(
        "--remap-path-prefix={}=/mmrc-src",
        canonical(f.path()).display()
    )
}

/// `p` canonicalized, in the form the wrapper writes paths (Windows: no `\\?\` prefix).
fn canonical(p: &Path) -> PathBuf {
    mmrc::sys::fs::simplified(&p.canonicalize().unwrap())
}

/// The wrapper's `CARGO_HOME` remapped to itself.
fn cargo_home_remap(f: &Fixture) -> String {
    let h = f.cargo_home();
    format!("--remap-path-prefix={}={}", h.display(), h.display())
}

/// `args` as the wrapper passes them on for `tool` in `f`'s dir: the sysroot source remaps,
/// the `CARGO_HOME` remap, the checkout remap and `more` remaps first, then `args`.
fn remapped(f: &Fixture, tool: &str, args: Vec<String>, more: &[String]) -> Vec<String> {
    let mut v = sysroot_remaps(tool);
    v.push(cargo_home_remap(f));
    v.push(src_remap(f));
    v.extend(more.iter().cloned());
    v.extend(args);
    v
}

/// Bind a fake daemon on `socket`; the handler gets the first accepted connection, after its
/// hello was accepted. Waits for a connection at most `PATIENCE` so a broken wrapper cannot hang
/// the test forever.
fn fake_daemon<T: Send + 'static>(
    socket: &Path,
    handler: impl FnOnce(UnixStream) -> T + Send + 'static,
) -> JoinHandle<T> {
    let listener = UnixListener::bind(socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    std::thread::spawn(move || {
        let deadline = Instant::now() + PATIENCE;
        let stream = loop {
            match listener.accept() {
                Ok((s, _)) => break s,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(Instant::now() < deadline, "wrapper never connected");
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(e) => panic!("accept: {e}"),
            }
        };
        stream.set_nonblocking(false).unwrap();
        stream.set_read_timeout(Some(PATIENCE)).unwrap();
        let mut stream = stream;
        let _ = server_hello(&mut stream);
        handler(stream)
    })
}

/// A listener that records whether anything connected (and closes any connection at once).
fn tripwire(socket: &Path) -> (Arc<AtomicBool>, Arc<AtomicBool>) {
    let listener = UnixListener::bind(socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    let hit = Arc::new(AtomicBool::new(false));
    let stop = Arc::new(AtomicBool::new(false));
    let (h, s) = (hit.clone(), stop.clone());
    std::thread::spawn(move || {
        while !s.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok(_) => h.store(true, Ordering::SeqCst),
                Err(_) => std::thread::sleep(Duration::from_millis(5)),
            }
        }
    });
    (hit, stop)
}

/// Answer `m` as a daemon does: each `Started` with `Watching(true)`
/// (followed).
fn answer(s: &mut UnixStream, m: &ClientMsg) {
    if let ClientMsg::Started { .. } = m {
        let _ = write_frame(s, &ServerMsg::Watching(true));
    }
}

/// Read the wrapper's frames until it hangs up, each answered ([`answer`]).
fn drain(s: &mut UnixStream) {
    while let Ok(m) = read_frame::<_, ClientMsg>(s) {
        answer(s, &m);
    }
}

fn read_request(s: &mut UnixStream) -> Request {
    match read_frame::<_, ClientMsg>(s).unwrap() {
        ClientMsg::Request(r) => r,
        other => panic!("expected Request, got {other:?}"),
    }
}

fn assert_ok(out: &Output) {
    assert!(
        out.status.success(),
        "status {:?}\nstdout: {}\nstderr: {}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn disabled_env_execs_rustc() {
    let f = Fixture::new();
    let (connected, stop) = tripwire(&f.socket());
    let out = f
        .wrapper(&with_tool("rustc", f.compile_args()))
        .env("MMRC_DISABLE", "1")
        .output()
        .unwrap();
    stop.store(true, Ordering::SeqCst);
    assert_ok(&out);
    assert!(f.rlib().exists());
    assert!(
        !connected.load(Ordering::SeqCst),
        "disabled wrapper contacted the daemon"
    );
}

#[test]
fn no_daemon_runs_rustc() {
    let f = Fixture::new();
    // No listener on the socket path at all.
    let out = f
        .wrapper(&with_tool("rustc", f.compile_args()))
        .output()
        .unwrap();
    assert_ok(&out);
    assert!(f.rlib().exists());
    // Same diagnostics as plain rustc, after mmrc's own unmanaged-mode notice.
    let plain = Command::new("rustc")
        .env("MMRC_DISABLE", "1")
        .args(f.compile_args())
        .current_dir(f.path())
        .output()
        .unwrap();
    assert_eq!(without_notices(&out.stderr), plain.stderr);
    assert_eq!(out.stdout, plain.stdout);
}

/// A build script compiled without a daemon gets its trampoline all the same, so that it runs
/// under the fallback cap.
#[test]
fn no_daemon_build_script_gets_its_trampoline() {
    let f = Fixture::new();
    std::fs::write(
        f.path().join("build.rs"),
        "fn main() { println!(\"ran\"); }\n",
    )
    .unwrap();
    let args = [
        "--crate-name",
        "build_script_build",
        "--edition=2021",
        "--crate-type",
        "bin",
        "--emit=dep-info,link",
        "build.rs",
        "--out-dir",
        "out",
    ];
    let args = args.iter().map(|s| s.to_string()).collect();
    let out = f.wrapper(&with_tool("rustc", args)).output().unwrap();
    assert_ok(&out);
    let script = (f.path().join("out")).join(mmrc::sys::fs::exe_name("build_script_build"));
    assert!(
        mmrc::trampoline::installed_by(&script).is_some(),
        "no trampoline at {}",
        script.display()
    );
    assert_eq!(tally(&f).fallbacks, 1, "{:?}", tally(&f));
}

/// `stderr` without mmrc's own lines (`mmrc: ...`).
fn without_notices(stderr: &[u8]) -> Vec<u8> {
    stderr
        .split_inclusive(|&b| b == b'\n')
        .filter(|l| !l.starts_with(b"mmrc: "))
        .flatten()
        .copied()
        .collect()
}

#[test]
fn stale_socket_file_runs_rustc() {
    let f = Fixture::new();
    // A socket file nobody listens on any more.
    common::harness::stale_socket(&f.socket());
    assert!(f.socket().exists());
    let out = f
        .wrapper(&with_tool("rustc", f.compile_args()))
        .output()
        .unwrap();
    assert_ok(&out);
    assert!(f.rlib().exists());
}

#[test]
fn version_query_passthrough() {
    let f = Fixture::new();
    let (connected, stop) = tripwire(&f.socket());
    for q in [
        &["-vV"][..],
        &["--version"],
        &["--print", "sysroot"],
        &["--print=cfg"],
    ] {
        let argv: Vec<String> = q.iter().map(|s| s.to_string()).collect();
        let out = f
            .wrapper(&with_tool("rustc", argv.clone()))
            .output()
            .unwrap();
        let plain = Command::new("rustc").args(&argv).output().unwrap();
        assert_ok(&out);
        assert_eq!(out.stdout, plain.stdout, "query {q:?}");
        assert_eq!(out.stderr, plain.stderr, "query {q:?}");
    }
    stop.store(true, Ordering::SeqCst);
    assert!(
        !connected.load(Ordering::SeqCst),
        "version query contacted the daemon"
    );
}

#[test]
fn run_local_cache_streams_frames_and_waits_for_ack() {
    let f = Fixture::new();
    // The daemon holds the ack until the test has seen the wrapper still running after `Exit`
    // (no sleep tuned to the machine).
    let (exited_tx, exited_rx) = std::sync::mpsc::channel::<()>();
    let (ack_tx, ack_rx) = std::sync::mpsc::channel::<()>();
    let daemon = fake_daemon(&f.socket(), move |mut s| {
        let req = read_request(&mut s);
        write_frame(
            &mut s,
            &ServerMsg::RunLocal {
                cache: true,
                jobserver: None,
            },
        )
        .unwrap();
        let mut stderr: Vec<u8> = Vec::new();
        let mut stdout: Vec<u8> = Vec::new();
        // `Started` with rustc's pid comes first, before any output.
        let started_pid = match read_frame::<_, ClientMsg>(&mut s).unwrap() {
            ClientMsg::Started { pid, .. } => pid,
            other => panic!("expected Started first, got {other:?}"),
        };
        write_frame(&mut s, &ServerMsg::Watching(true)).unwrap();
        let exit = loop {
            match read_frame::<_, ClientMsg>(&mut s).unwrap() {
                ClientMsg::Stderr(b) => stderr.extend(b),
                ClientMsg::Stdout(b) => stdout.extend(b),
                ClientMsg::Exit { code, max_rss } => break (code, max_rss),
                other => panic!("unexpected {other:?}"),
            }
        };
        exited_tx.send(()).unwrap();
        ack_rx.recv().unwrap();
        write_frame(&mut s, &ServerMsg::IngestAck).unwrap();
        (req, stderr, stdout, exit, started_pid)
    });
    let mut child = f
        .wrapper(&with_tool("rustc", f.compile_args()))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    exited_rx.recv().unwrap();
    let waiting = child.try_wait().unwrap().is_none();
    ack_tx.send(()).unwrap();
    let wrapper_pid = child.id();
    let out = child.wait_with_output().unwrap();
    let (req, stderr, stdout, (code, max_rss), rustc_pid) = daemon.join().unwrap();
    assert_ok(&out);
    assert!(
        rustc_pid > 1 && rustc_pid != wrapper_pid,
        "rustc's pid: {rustc_pid}"
    );
    assert_eq!(req.cargo_pid, std::process::id(), "the wrapper's parent");
    // `wait4`'s peak RSS, in bytes: a real rustc takes more than 10 MiB.
    assert!(max_rss > 10 << 20, "max_rss {max_rss}");
    assert!(waiting, "wrapper exited before IngestAck");
    assert!(f.rlib().exists());
    assert_eq!(req.tools, vec!["rustc".to_string()]);
    assert_eq!(req.args, remapped(&f, "rustc", f.compile_args(), &[]));
    assert_eq!(
        Path::new(&req.cwd).canonicalize().unwrap(),
        f.path().canonicalize().unwrap()
    );
    assert!(req.env.iter().any(|(k, _)| k == "MMRC_AUTOSTART"));
    assert!(!stderr.is_empty(), "no Stderr frames were sent");
    assert!(
        String::from_utf8_lossy(&stderr).contains("\"artifact\""),
        "artifact notifications missing from frames"
    );
    assert_eq!(
        stderr, out.stderr,
        "frames differ from what the wrapper printed"
    );
    assert_eq!(stdout, out.stdout);
    assert_eq!(code, 0);
}

// Unix only: its fake rustc is a shell script.
#[cfg(unix)]
#[test]
fn run_local_tees_stdout_stderr_and_exit_code() {
    let f = Fixture::new();
    let tool = f.script(
        "fakerustc",
        "printf 'out1\\n'; printf 'err1\\nerr2' >&2; exit 3",
    );
    let daemon = fake_daemon(&f.socket(), |mut s| {
        read_request(&mut s);
        write_frame(
            &mut s,
            &ServerMsg::RunLocal {
                cache: true,
                jobserver: None,
            },
        )
        .unwrap();
        let mut frames = Vec::new();
        loop {
            let m = read_frame::<_, ClientMsg>(&mut s).unwrap();
            answer(&mut s, &m);
            let done = matches!(m, ClientMsg::Exit { .. });
            frames.push(m);
            if done {
                break;
            }
        }
        write_frame(&mut s, &ServerMsg::IngestAck).unwrap();
        frames
    });
    let out = f
        .wrapper(&with_tool(tool.to_str().unwrap(), vec!["x.rs".into()]))
        .output()
        .unwrap();
    let frames = daemon.join().unwrap();
    assert_eq!(out.status.code(), Some(3));
    assert_eq!(out.stdout, b"out1\n");
    assert_eq!(out.stderr, b"err1\nerr2");
    let mut so: Vec<u8> = Vec::new();
    let mut se: Vec<u8> = Vec::new();
    for m in &frames {
        match m {
            ClientMsg::Stdout(b) => so.extend(b),
            ClientMsg::Stderr(b) => se.extend(b),
            _ => {}
        }
    }
    assert_eq!(so, b"out1\n");
    assert_eq!(se, b"err1\nerr2");
    assert!(matches!(
        frames.last(),
        Some(ClientMsg::Exit { code: 3, .. })
    ));
}

#[test]
fn hit_replays_and_exits_with_code() {
    let f = Fixture::new();
    let daemon = fake_daemon(&f.socket(), |mut s| {
        read_request(&mut s);
        write_frame(&mut s, &ServerMsg::Queued).unwrap();
        write_frame(&mut s, &ServerMsg::Hit).unwrap();
        write_frame(&mut s, &ServerMsg::Stderr(b"warning: x\n".to_vec())).unwrap();
        write_frame(&mut s, &ServerMsg::Done { code: 0 }).unwrap();
    });
    let out = f
        .wrapper(&with_tool("rustc", f.compile_args()))
        .output()
        .unwrap();
    daemon.join().unwrap();
    assert_ok(&out);
    assert_eq!(out.stderr, b"warning: x\n");
    assert!(out.stdout.is_empty());
    assert!(!f.rlib().exists(), "rustc ran despite a hit");
}

#[test]
fn follow_relays_both_streams_and_failure_code() {
    let f = Fixture::new();
    let daemon = fake_daemon(&f.socket(), |mut s| {
        read_request(&mut s);
        write_frame(&mut s, &ServerMsg::Follow).unwrap();
        write_frame(&mut s, &ServerMsg::Stdout(b"o".to_vec())).unwrap();
        write_frame(&mut s, &ServerMsg::Stderr(b"error: a\n".to_vec())).unwrap();
        write_frame(&mut s, &ServerMsg::Stderr(vec![0xff, b'\n'])).unwrap();
        write_frame(&mut s, &ServerMsg::Done { code: 101 }).unwrap();
    });
    let out = f
        .wrapper(&with_tool("rustc", f.compile_args()))
        .output()
        .unwrap();
    daemon.join().unwrap();
    assert_eq!(out.status.code(), Some(101));
    assert_eq!(out.stdout, b"o");
    assert_eq!(out.stderr, b"error: a\n\xff\n");
    assert!(!f.rlib().exists());
}

#[test]
fn daemon_closes_before_reply_falls_back_to_rustc() {
    let f = Fixture::new();
    let daemon = fake_daemon(&f.socket(), |mut s| {
        read_request(&mut s);
        drop(s);
    });
    let out = f
        .wrapper(&with_tool("rustc", f.compile_args()))
        .output()
        .unwrap();
    daemon.join().unwrap();
    assert_ok(&out);
    assert!(f.rlib().exists());
}

#[test]
fn busy_falls_back_to_rustc() {
    let f = Fixture::new();
    let daemon = fake_daemon(&f.socket(), |mut s| {
        read_request(&mut s);
        write_frame(&mut s, &ServerMsg::Busy("shutting down".into())).unwrap();
    });
    let out = f
        .wrapper(&with_tool("rustc", f.compile_args()))
        .output()
        .unwrap();
    daemon.join().unwrap();
    assert_ok(&out);
    assert!(f.rlib().exists());
}

/// A rustc the wrapper runs as its child (here `RunLocal { cache: true }`) and a signal kills:
/// the wrapper dies of the same signal, as cargo would see plain rustc die.
// Unix only: a rustc killed by a signal, which Windows has not.
#[cfg(unix)]
#[test]
fn signal_killed_rustc_kills_the_wrapper_alike() {
    use std::os::unix::process::ExitStatusExt;
    let f = Fixture::new();
    let tool = f.script("killself", "kill -9 $$");
    let daemon = fake_daemon(&f.socket(), |mut s| {
        read_request(&mut s);
        write_frame(
            &mut s,
            &ServerMsg::RunLocal {
                cache: true,
                jobserver: None,
            },
        )
        .unwrap();
        while let Ok(m) = read_frame::<_, ClientMsg>(&mut s) {
            answer(&mut s, &m);
            if let ClientMsg::Exit { .. } = m {
                let _ = write_frame(&mut s, &ServerMsg::IngestAck);
            }
        }
    });
    let out = f
        .wrapper(&with_tool(tool.to_str().unwrap(), vec!["x.rs".into()]))
        .output()
        .unwrap();
    daemon.join().unwrap();
    assert_eq!(out.status.signal(), Some(9), "{out:?}");
}

/// Under `RunLocal{cache: false}` the wrapper becomes rustc: the daemon hears
/// `Started` with the wrapper's own pid, and a signal that kills rustc ends the process cargo
/// started, as with plain rustc.
// Unix only: a rustc killed by a signal, which Windows has not.
#[cfg(unix)]
#[test]
fn uncached_run_execs_rustc() {
    use std::os::unix::process::ExitStatusExt;
    let f = Fixture::new();
    let tool = f.script("killself", "kill -9 $$");
    let started = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = started.clone();
    let daemon = fake_daemon(&f.socket(), move |mut s| {
        read_request(&mut s);
        write_frame(
            &mut s,
            &ServerMsg::RunLocal {
                cache: false,
                jobserver: None,
            },
        )
        .unwrap();
        while let Ok(m) = read_frame::<_, ClientMsg>(&mut s) {
            if let ClientMsg::Started { pid, .. } = m {
                seen.lock().unwrap().push(pid);
                // The daemon says it watches the pid, so the wrapper may exec.
                write_frame(&mut s, &ServerMsg::Watching(true)).unwrap();
            }
        }
    });
    let child = f
        .wrapper(&with_tool(tool.to_str().unwrap(), vec!["x.rs".into()]))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let pid = child.id();
    let out = child.wait_with_output().unwrap();
    daemon.join().unwrap();
    assert_eq!(out.status.signal(), Some(9), "{out:?}");
    assert_eq!(*started.lock().unwrap(), [pid]);
}

/// When the daemon is not watching the pid (`Watching(false)`), the wrapper stays rustc's
/// parent rather than exec; a signal that kills rustc then kills the wrapper too.
// Unix only: a rustc killed by a signal, which Windows has not.
#[cfg(unix)]
#[test]
fn uncached_run_unwatched_stays_parent() {
    use std::os::unix::process::ExitStatusExt;
    let f = Fixture::new();
    let tool = f.script("killself", "kill -9 $$");
    let started = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = started.clone();
    let daemon = fake_daemon(&f.socket(), move |mut s| {
        read_request(&mut s);
        write_frame(
            &mut s,
            &ServerMsg::RunLocal {
                cache: false,
                jobserver: None,
            },
        )
        .unwrap();
        while let Ok(m) = read_frame::<_, ClientMsg>(&mut s) {
            if let ClientMsg::Started { pid, .. } = m {
                seen.lock().unwrap().push(pid);
                write_frame(&mut s, &ServerMsg::Watching(false)).unwrap();
            }
        }
    });
    let child = f
        .wrapper(&with_tool(tool.to_str().unwrap(), vec!["x.rs".into()]))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let pid = child.id();
    let out = child.wait_with_output().unwrap();
    daemon.join().unwrap();
    assert_eq!(out.status.signal(), Some(9), "{out:?}");
    // `Started` named the wrapper (asking to exec), then the rustc it ran as its child.
    let started = started.lock().unwrap();
    assert_eq!(started.first(), Some(&pid), "{started:?}");
    assert!(started.len() == 2 && started[1] != pid, "{started:?}");
}

// Unix only: its fake clippy-driver is a shell script.
#[cfg(unix)]
#[test]
fn clippy_driver_sends_both_tools() {
    let f = Fixture::new();
    // A fake clippy-driver that just runs the rustc it is given.
    let dir = f.path().join("bin");
    std::fs::create_dir(&dir).unwrap();
    let driver = dir.join("clippy-driver");
    std::fs::write(&driver, "#!/bin/sh\nshift\nexec rustc \"$@\"\n").unwrap();
    mmrc::sys::fs::set_mode(&driver, 0o755).unwrap();
    let daemon = fake_daemon(&f.socket(), |mut s| {
        let req = read_request(&mut s);
        write_frame(
            &mut s,
            &ServerMsg::RunLocal {
                cache: false,
                jobserver: None,
            },
        )
        .unwrap();
        drain(&mut s);
        req
    });
    let mut argv = vec![driver.to_str().unwrap().to_string(), "rustc".to_string()];
    argv.extend(f.compile_args());
    let out = f.wrapper(&argv).output().unwrap();
    let req = daemon.join().unwrap();
    assert_ok(&out);
    assert!(f.rlib().exists());
    assert_eq!(
        req.tools,
        vec![driver.to_str().unwrap().to_string(), "rustc".to_string()]
    );
    // The rust-src remap comes from the rustc, not the driver.
    assert_eq!(req.args, remapped(&f, "rustc", f.compile_args(), &[]));
}

#[test]
fn silent_daemon_after_accept_falls_back() {
    let f = Fixture::new();
    let daemon = fake_daemon(&f.socket(), |mut s| {
        read_request(&mut s);
        // Never reply; hold the connection open until the wrapper gives up and closes it
        // (or 20 s pass, so an unfixed wrapper cannot hang the test).
        hang_until_closed(s)
    });
    let out = f
        .wrapper(&with_tool("rustc", f.compile_args()))
        .env("MMRC_DAEMON_TIMEOUT_MS", "300")
        .output()
        .unwrap();
    let waited = daemon.join().unwrap();
    assert_ok(&out);
    assert!(f.rlib().exists());
    assert!(
        waited < HANG_LIMIT / 2,
        "wrapper waited {waited:?} on a silent daemon"
    );
}

// Unix only: its fake rustc is a shell script.
#[cfg(unix)]
#[test]
fn heartbeats_keep_wrapper_waiting() {
    let f = Fixture::new();
    // Counts compiles only: the wrapper's own `-vV` / `--print sysroot` probes are not
    // the compile.
    let tool = f.script(
        "countrustc",
        "case \"$1\" in -vV|--print) ;; *) echo ran >> runs.txt;; esac; exec rustc \"$@\"",
    );
    let daemon = fake_daemon(&f.socket(), |mut s| {
        read_request(&mut s);
        write_frame(&mut s, &ServerMsg::Queued).unwrap();
        // 2.5 s of 50 ms heartbeats, well past the 1.5 s timeout.
        for _ in 0..50 {
            std::thread::sleep(Duration::from_millis(50));
            write_frame(&mut s, &ServerMsg::Heartbeat).unwrap();
        }
        // Still connected: the wrapper did not fall back.
        write_frame(
            &mut s,
            &ServerMsg::RunLocal {
                cache: false,
                jobserver: None,
            },
        )
        .unwrap();
        drain(&mut s);
    });
    let out = f
        .wrapper(&with_tool(tool.to_str().unwrap(), f.compile_args()))
        .env("MMRC_DAEMON_TIMEOUT_MS", "1500")
        .output()
        .unwrap();
    daemon.join().unwrap();
    assert_ok(&out);
    assert!(f.rlib().exists());
    assert_eq!(
        std::fs::read_to_string(f.path().join("runs.txt")).unwrap(),
        "ran\n",
        "rustc must run exactly once"
    );
}

#[test]
fn silent_daemon_mid_follow_falls_back() {
    let f = Fixture::new();
    let daemon = fake_daemon(&f.socket(), |mut s| {
        read_request(&mut s);
        write_frame(&mut s, &ServerMsg::Follow).unwrap();
        write_frame(&mut s, &ServerMsg::Heartbeat).unwrap();
        hang_until_closed(s)
    });
    let out = f
        .wrapper(&with_tool("rustc", f.compile_args()))
        .env("MMRC_DAEMON_TIMEOUT_MS", "300")
        .output()
        .unwrap();
    let waited = daemon.join().unwrap();
    assert_ok(&out);
    assert!(f.rlib().exists());
    assert!(
        waited < HANG_LIMIT / 2,
        "wrapper waited {waited:?} on a silent daemon"
    );
}

/// How long a silent fake daemon holds a connection before giving up on the wrapper.
const HANG_LIMIT: Duration = Duration::from_secs(20);

/// Send nothing; return how long it took the wrapper to close the connection.
fn hang_until_closed(mut s: UnixStream) -> Duration {
    let start = Instant::now();
    s.set_read_timeout(Some(HANG_LIMIT)).unwrap();
    drain(&mut s);
    start.elapsed()
}

/// The `--json=artifacts` line rustc prints for `out/libdemo.<ext>` in this fixture (rustc
/// prints the path as given, relative to the cwd).
fn artifact_line(path: &str, emit: &str) -> Vec<u8> {
    let path = path.replace('\\', "\\\\");
    format!("{{\"artifact\":\"{path}\",\"emit\":\"{emit}\"}}\n").into_bytes()
}

fn count(haystack: &[u8], needle: &str) -> usize {
    String::from_utf8_lossy(haystack).matches(needle).count()
}

#[test]
fn follow_artifact_then_rerun_prints_artifact_once() {
    let f = Fixture::new();
    // The daemon may send the rewritten path in absolute form; it must still match rustc's.
    let abs = canonical(f.path()).join("out/libdemo.rmeta");
    let line = artifact_line(abs.to_str().unwrap(), "metadata");
    let daemon = fake_daemon(&f.socket(), move |mut s| {
        read_request(&mut s);
        write_frame(&mut s, &ServerMsg::Follow).unwrap();
        write_frame(&mut s, &ServerMsg::Stderr(line)).unwrap();
        write_frame(
            &mut s,
            &ServerMsg::RunLocal {
                cache: false,
                jobserver: None,
            },
        )
        .unwrap();
        drain(&mut s);
    });
    let out = f
        .wrapper(&with_tool("rustc", f.compile_args()))
        .output()
        .unwrap();
    daemon.join().unwrap();
    assert_ok(&out);
    assert!(f.rlib().exists());
    assert_eq!(
        count(&out.stderr, "libdemo.rmeta\""),
        1,
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(count(&out.stderr, "libdemo.rlib\""), 1);
    assert_eq!(count(&out.stderr, "demo.d\""), 1);
    // The dead_code warning is not an artifact line and is still printed.
    let warnings = String::from_utf8_lossy(&out.stderr)
        .lines()
        .filter(|l| l.contains("never used"))
        .count();
    assert_eq!(warnings, 1);
}

/// A follower re-elected leader is told `RunLocal { cache: true }` after relaying the
/// rmeta notification: it compiles, prints that artifact line once, and still sends every line
/// (the rmeta's too) to the daemon, which stores them.
#[test]
fn follow_then_run_local_leader_prints_artifact_once_and_sends_all() {
    let f = Fixture::new();
    let abs = canonical(f.path()).join("out/libdemo.rmeta");
    let line = artifact_line(abs.to_str().unwrap(), "metadata");
    let daemon = fake_daemon(&f.socket(), move |mut s| {
        read_request(&mut s);
        write_frame(&mut s, &ServerMsg::Follow).unwrap();
        write_frame(&mut s, &ServerMsg::Stderr(line)).unwrap();
        write_frame(
            &mut s,
            &ServerMsg::RunLocal {
                cache: true,
                jobserver: None,
            },
        )
        .unwrap();
        let mut got = Vec::new();
        while let Ok(m) = read_frame::<_, ClientMsg>(&mut s) {
            answer(&mut s, &m);
            let exit = matches!(m, ClientMsg::Exit { .. });
            got.push(m);
            if exit {
                write_frame(&mut s, &ServerMsg::IngestAck).unwrap();
            }
        }
        got
    });
    let out = f
        .wrapper(&with_tool("rustc", f.compile_args()))
        .output()
        .unwrap();
    let got = daemon.join().unwrap();
    assert_ok(&out);
    assert!(f.rlib().exists());
    assert_eq!(
        count(&out.stderr, "libdemo.rmeta\""),
        1,
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(count(&out.stderr, "libdemo.rlib\""), 1);
    let sent: Vec<u8> = got
        .iter()
        .filter_map(|m| match m {
            ClientMsg::Stderr(l) => Some(l.clone()),
            _ => None,
        })
        .flatten()
        .collect();
    assert_eq!(count(&sent, "libdemo.rmeta\""), 1, "the daemon gets it");
    assert_eq!(count(&sent, "libdemo.rlib\""), 1);
    assert!(
        matches!(got.first(), Some(ClientMsg::Started { .. })),
        "{got:?}"
    );
    assert!(
        matches!(got.last(), Some(ClientMsg::Exit { code: 0, .. })),
        "{got:?}"
    );
}

/// A follower's rerun is `RunLocal { cache: false, jobserver }` after `Follow`:
/// its rustc draws on the daemon's jobserver, not cargo's.
// Unix only: the jobserver is a FIFO (a semaphore on Windows).
#[cfg(unix)]
#[test]
fn follow_then_rerun_points_rustc_at_daemon_jobserver() {
    let td = tempfile::Builder::new().prefix("rfj").tempdir().unwrap();
    let path = td.path().join("jobserver.fifo");
    let c = std::ffi::CString::new(path.to_str().unwrap()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
    let fifo = format!("fifo:{}", path.display());
    let f = Fixture::new();
    let tool = makeflags_rustc(&f);
    let reply = ServerMsg::RunLocal {
        cache: false,
        jobserver: Some(fifo.clone()),
    };
    let daemon = fake_daemon(&f.socket(), move |mut s| {
        read_request(&mut s);
        write_frame(&mut s, &ServerMsg::Follow).unwrap();
        write_frame(&mut s, &ServerMsg::Heartbeat).unwrap();
        write_frame(&mut s, &reply).unwrap();
        drain(&mut s);
    });
    let out = f
        .wrapper(&with_tool(tool.to_str().unwrap(), f.compile_args()))
        .env("CARGO_MAKEFLAGS", "-j18 --jobserver-auth=3,4")
        .env("MAKEFLAGS", "-j --jobserver-fds=5,6 --jobserver-auth=5,6")
        .env_remove("MFLAGS")
        .output()
        .unwrap();
    daemon.join().unwrap();
    assert_ok(&out);
    assert_eq!(
        std::fs::read_to_string(f.path().join("makeflags.txt")).unwrap(),
        format!("-j18 --jobserver-auth={fifo}|-j --jobserver-auth={fifo}|unset\n")
    );
}

#[test]
fn follow_artifact_then_daemon_dies_prints_artifact_once() {
    let f = Fixture::new();
    let line = artifact_line("out/libdemo.rmeta", "metadata");
    let daemon = fake_daemon(&f.socket(), move |mut s| {
        read_request(&mut s);
        write_frame(&mut s, &ServerMsg::Follow).unwrap();
        write_frame(&mut s, &ServerMsg::Stderr(line)).unwrap();
        drop(s);
    });
    let out = f
        .wrapper(&with_tool("rustc", f.compile_args()))
        .output()
        .unwrap();
    daemon.join().unwrap();
    assert_ok(&out);
    assert!(f.rlib().exists());
    assert_eq!(
        count(&out.stderr, "libdemo.rmeta\""),
        1,
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(count(&out.stderr, "libdemo.rlib\""), 1);
}

/// `Remote` is relayed as `Follow` is: the peer's output, then `Done`.
#[test]
fn remote_relays_output_and_code() {
    let f = Fixture::new();
    let daemon = fake_daemon(&f.socket(), move |mut s| {
        read_request(&mut s);
        let remote = ServerMsg::Remote {
            host: "peer.local".into(),
        };
        write_frame(&mut s, &remote).unwrap();
        write_frame(&mut s, &ServerMsg::Heartbeat).unwrap();
        write_frame(&mut s, &ServerMsg::Stdout(b"from the peer\n".to_vec())).unwrap();
        write_frame(&mut s, &ServerMsg::Stderr(b"warning: remote\n".to_vec())).unwrap();
        write_frame(&mut s, &ServerMsg::Done { code: 0 }).unwrap();
        drain(&mut s);
    });
    let out = f
        .wrapper(&with_tool("rustc", f.compile_args()))
        .output()
        .unwrap();
    daemon.join().unwrap();
    assert_ok(&out);
    assert_eq!(out.stdout, b"from the peer\n");
    assert_eq!(out.stderr, b"warning: remote\n");
    assert!(!f.rlib().exists(), "rustc never ran here");
}

/// A remote job that failed after its rmeta's artifact line was relayed ends in `RunLocal{cache:
/// true}`: the wrapper runs rustc with the daemon caching it, and the artifact line is printed
/// once. It is still sent to the daemon, whose stored entry keeps it.
#[test]
fn remote_artifact_then_run_local_prints_artifact_once() {
    let f = Fixture::new();
    let line = artifact_line("out/libdemo.rmeta", "metadata");
    let daemon = fake_daemon(&f.socket(), move |mut s| {
        read_request(&mut s);
        let remote = ServerMsg::Remote {
            host: "peer.local".into(),
        };
        write_frame(&mut s, &remote).unwrap();
        write_frame(&mut s, &ServerMsg::Stderr(line)).unwrap();
        write_frame(&mut s, &ServerMsg::Queued).unwrap();
        let run = ServerMsg::RunLocal {
            cache: true,
            jobserver: None,
        };
        write_frame(&mut s, &run).unwrap();
        let mut frames: Vec<u8> = Vec::new();
        let code = loop {
            match read_frame::<_, ClientMsg>(&mut s).unwrap() {
                m @ ClientMsg::Started { .. } => answer(&mut s, &m),
                ClientMsg::Stdout(_) => {}
                ClientMsg::Stderr(b) => frames.extend(b),
                ClientMsg::Exit { code, .. } => break code,
                other => panic!("unexpected {other:?}"),
            }
        };
        write_frame(&mut s, &ServerMsg::IngestAck).unwrap();
        (frames, code)
    });
    let out = f
        .wrapper(&with_tool("rustc", f.compile_args()))
        .output()
        .unwrap();
    let (frames, code) = daemon.join().unwrap();
    assert_ok(&out);
    assert_eq!(code, 0);
    assert!(f.rlib().exists());
    assert_eq!(
        count(&out.stderr, "libdemo.rmeta\""),
        1,
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(count(&out.stderr, "libdemo.rlib\""), 1);
    assert_eq!(count(&frames, "libdemo.rmeta\""), 1, "sent for the entry");
    assert_eq!(count(&frames, "libdemo.rlib\""), 1, "the rest is cached");
}

/// Cargo panics on an artifact notification it sees twice, so the wrapper prints
/// each at most once per invocation, whatever the daemon relays. Here a committed follower
/// (the rmeta line relayed) is re-elected and its compile placed on a peer, which relays the
/// rmeta line again (in another spelling, beside a warning and the rlib line).
#[test]
fn relayed_artifact_line_repeated_is_printed_once() {
    let f = Fixture::new();
    let abs = canonical(f.path()).join("out/libdemo.rmeta");
    let rmeta = artifact_line("out/libdemo.rmeta", "metadata");
    let mut again = b"warning: from the peer\n".to_vec();
    again.extend(artifact_line(abs.to_str().unwrap(), "metadata"));
    again.extend(artifact_line("out/libdemo.rlib", "link"));
    let daemon = fake_daemon(&f.socket(), move |mut s| {
        read_request(&mut s);
        write_frame(&mut s, &ServerMsg::Follow).unwrap();
        write_frame(&mut s, &ServerMsg::Stderr(rmeta.clone())).unwrap();
        let remote = ServerMsg::Remote {
            host: "peer.local".into(),
        };
        write_frame(&mut s, &remote).unwrap();
        write_frame(&mut s, &ServerMsg::Stderr(rmeta)).unwrap();
        write_frame(&mut s, &ServerMsg::Stderr(again)).unwrap();
        write_frame(&mut s, &ServerMsg::Done { code: 0 }).unwrap();
        drain(&mut s);
    });
    let out = f
        .wrapper(&with_tool("rustc", f.compile_args()))
        .output()
        .unwrap();
    daemon.join().unwrap();
    assert_ok(&out);
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(count(&out.stderr, "libdemo.rmeta\""), 1, "{err}");
    assert_eq!(count(&out.stderr, "libdemo.rlib\""), 1, "{err}");
    assert_eq!(count(&out.stderr, "warning: from the peer\n"), 1, "{err}");
}

/// The local side: a rustc run here (`RunLocal`) whose stderr repeats an
/// artifact line prints it once; the daemon still gets every line.
// Unix only: its fake rustc is a shell script.
#[cfg(unix)]
#[test]
fn run_local_repeated_artifact_line_is_printed_once() {
    let f = Fixture::new();
    let line = String::from_utf8(artifact_line("out/libdemo.rmeta", "metadata")).unwrap();
    let rustc = f.script(
        "duprustc",
        &format!("printf '%s' '{line}' >&2; printf '%s' '{line}' >&2; echo 'warning: w' >&2"),
    );
    let daemon = fake_daemon(&f.socket(), move |mut s| {
        read_request(&mut s);
        let run = ServerMsg::RunLocal {
            cache: true,
            jobserver: None,
        };
        write_frame(&mut s, &run).unwrap();
        let mut frames: Vec<u8> = Vec::new();
        loop {
            match read_frame::<_, ClientMsg>(&mut s).unwrap() {
                m @ ClientMsg::Started { .. } => answer(&mut s, &m),
                ClientMsg::Stdout(_) => {}
                ClientMsg::Stderr(b) => frames.extend(b),
                ClientMsg::Exit { .. } => break,
                other => panic!("unexpected {other:?}"),
            }
        }
        write_frame(&mut s, &ServerMsg::IngestAck).unwrap();
        frames
    });
    let mut argv = vec![rustc.to_str().unwrap().to_string()];
    argv.extend(f.compile_args());
    let out = f.wrapper(&argv).output().unwrap();
    let frames = daemon.join().unwrap();
    assert_ok(&out);
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(count(&out.stderr, "libdemo.rmeta\""), 1, "{err}");
    assert_eq!(count(&out.stderr, "warning: w\n"), 1, "{err}");
    assert_eq!(
        count(&frames, "libdemo.rmeta\""),
        2,
        "the daemon gets every line"
    );
}

/// A fake target dir (cargo 1.100 layout) with a build-script out dir; returns (target, out).
fn target_layout(f: &Fixture) -> (PathBuf, PathBuf) {
    let t = f.path().join("t");
    let out = t.join("debug/build/foo/0123456789abcdef/out");
    std::fs::create_dir_all(&out).unwrap();
    std::fs::write(t.join(".rustc_info.json"), "{}").unwrap();
    (t, out)
}

fn target_args(out: &Path) -> Vec<String> {
    [
        "--crate-name",
        "demo",
        "--edition=2021",
        "--crate-type",
        "lib",
        "lib.rs",
        "--out-dir",
        out.to_str().unwrap(),
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}

fn remap_for(t: &Path) -> String {
    format!("--remap-path-prefix={}=/mmrc-target", t.display())
}

/// A fake rustc that records its argv, one per line, in `argv.txt`.
#[cfg(unix)]
fn recording_rustc(f: &Fixture) -> PathBuf {
    f.script(
        "recrustc",
        "for a in \"$@\"; do printf '%s\\n' \"$a\"; done > argv.txt",
    )
}

#[cfg(unix)]
fn recorded_argv(f: &Fixture) -> Vec<String> {
    std::fs::read_to_string(f.path().join("argv.txt"))
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect()
}

#[test]
fn remap_appended_for_target_dir() {
    let f = Fixture::new();
    let (t, out_dir) = target_layout(&f);
    let daemon = fake_daemon(&f.socket(), |mut s| {
        let req = read_request(&mut s);
        write_frame(
            &mut s,
            &ServerMsg::RunLocal {
                cache: false,
                jobserver: None,
            },
        )
        .unwrap();
        drain(&mut s);
        req
    });
    let out = f
        .wrapper(&with_tool("rustc", target_args(&out_dir)))
        .output()
        .unwrap();
    let req = daemon.join().unwrap();
    assert_ok(&out);
    assert!(out_dir.join("libdemo.rlib").exists());
    let expected = remapped(&f, "rustc", target_args(&out_dir), &[remap_for(&t)]);
    assert_eq!(req.args, expected);
}

// Unix only: its fake rustc is a shell script.
#[cfg(unix)]
#[test]
fn remap_appended_on_exec_fallback() {
    let f = Fixture::new();
    let (t, out_dir) = target_layout(&f);
    let tool = recording_rustc(&f);
    let out = f
        .wrapper(&with_tool(tool.to_str().unwrap(), target_args(&out_dir)))
        .output()
        .unwrap();
    assert_ok(&out);
    // The recording rustc names no commit hash: no rust-src remap.
    let mut expected = vec![cargo_home_remap(&f), src_remap(&f), remap_for(&t)];
    expected.extend(target_args(&out_dir));
    assert_eq!(recorded_argv(&f), expected);
}

// Unix only: its fake rustc is a shell script.
#[cfg(unix)]
#[test]
fn no_remap_when_disabled() {
    let f = Fixture::new();
    let (_t, out_dir) = target_layout(&f);
    let tool = recording_rustc(&f);
    let out = f
        .wrapper(&with_tool(tool.to_str().unwrap(), target_args(&out_dir)))
        .env("MMRC_DISABLE", "1")
        .output()
        .unwrap();
    assert_ok(&out);
    assert_eq!(recorded_argv(&f), target_args(&out_dir));
}

// Unix only: its fake rustc is a shell script.
#[cfg(unix)]
#[test]
fn no_target_remap_without_target_dir() {
    let f = Fixture::new();
    let tool = recording_rustc(&f);
    let out = f
        .wrapper(&with_tool(tool.to_str().unwrap(), f.compile_args()))
        .output()
        .unwrap();
    assert_ok(&out);
    // Only the checkout remap: the crate root is relative.
    let mut expected = vec![cargo_home_remap(&f), src_remap(&f)];
    expected.extend(f.compile_args());
    assert_eq!(recorded_argv(&f), expected);
}

/// A fake rustc recording the jobserver variables it sees (`unset` when absent).
/// A fake rustc of release 1.75.0 (one that reads a `fifo:` jobserver) that writes the
/// jobserver variables it sees.
#[cfg(unix)]
fn makeflags_rustc(f: &Fixture) -> PathBuf {
    makeflags_rustc_of(f, "1.75.0")
}

/// [`makeflags_rustc`] of `release` (`rustc -vV` says so; `--print` fails).
#[cfg(unix)]
fn makeflags_rustc_of(f: &Fixture, release: &str) -> PathBuf {
    f.script(
        "envrustc",
        &format!(
            "case \"$1\" in -vV) printf 'rustc {release}\\ncommit-hash: abc\\nhost: x\\n\
             release: {release}\\n'; exit;; --print) exit 1;; esac\n{}",
            r#"printf '%s|%s|%s\n' "${CARGO_MAKEFLAGS-unset}" "${MAKEFLAGS-unset}" "${MFLAGS-unset}" > makeflags.txt"#
        ),
    )
}

/// The wrapper compiling with the fake rustc under cargo-style jobserver variables, against a
/// fake daemon answering `reply` (then draining until the wrapper hangs up). Returns what the
/// fake rustc saw.
#[cfg(unix)]
fn makeflags_seen(reply: ServerMsg) -> String {
    makeflags_seen_by("1.75.0", reply)
}

/// [`makeflags_seen`] by a rustc of `release`.
#[cfg(unix)]
fn makeflags_seen_by(release: &str, reply: ServerMsg) -> String {
    let f = Fixture::new();
    let tool = makeflags_rustc_of(&f, release);
    let daemon = fake_daemon(&f.socket(), move |mut s| {
        read_request(&mut s);
        write_frame(&mut s, &reply).unwrap();
        while let Ok(m) = read_frame::<_, ClientMsg>(&mut s) {
            answer(&mut s, &m);
            if matches!(m, ClientMsg::Exit { .. }) {
                // A caching wrapper waits for this; others have hung up already.
                let _ = write_frame(&mut s, &ServerMsg::IngestAck);
            }
        }
    });
    let out = f
        .wrapper(&with_tool(tool.to_str().unwrap(), f.compile_args()))
        .env("CARGO_MAKEFLAGS", "-j18 --jobserver-auth=3,4")
        .env("MAKEFLAGS", "-j --jobserver-fds=5,6 --jobserver-auth=5,6")
        .env_remove("MFLAGS")
        .output()
        .unwrap();
    daemon.join().unwrap();
    assert_ok(&out);
    std::fs::read_to_string(f.path().join("makeflags.txt")).unwrap()
}

#[cfg(unix)]
const CARGO_FLAGS: &str =
    "-j18 --jobserver-auth=3,4|-j --jobserver-fds=5,6 --jobserver-auth=5,6|unset\n";

// Unix only: the jobserver is a FIFO (a semaphore on Windows).
#[cfg(unix)]
#[test]
fn run_local_points_rustc_at_daemon_jobserver() {
    let td = tempfile::Builder::new().prefix("rfj").tempdir().unwrap();
    let path = td.path().join("jobserver.fifo");
    let c = std::ffi::CString::new(path.to_str().unwrap()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
    let fifo = format!("fifo:{}", path.display());
    let expect = format!("-j18 --jobserver-auth={fifo}|-j --jobserver-auth={fifo}|unset\n");
    for cache in [false, true] {
        let reply = ServerMsg::RunLocal {
            cache,
            jobserver: Some(fifo.clone()),
        };
        assert_eq!(makeflags_seen(reply), expect, "cache: {cache}");
    }
    // A FIFO that is gone (its daemon restarted and the grace passed) is never handed to
    // rustc ("failed to connect to jobserver"): the compile runs through the fallback cap,
    // on cargo's jobserver.
    let reply = ServerMsg::RunLocal {
        cache: true,
        jobserver: Some("fifo:/rf/gone/jobserver.fifo".into()),
    };
    assert_eq!(makeflags_seen(reply), CARGO_FLAGS);
}

/// A rustc older than 1.69 can't read a `fifo:` jobserver (it would drop cargo's and make
/// its own): it keeps cargo's.
// Unix only: the jobserver is a FIFO (a semaphore on Windows).
#[cfg(unix)]
#[test]
fn older_rustc_keeps_cargos_jobserver() {
    let td = tempfile::Builder::new().prefix("rfj").tempdir().unwrap();
    let path = td.path().join("jobserver.fifo");
    let c = std::ffi::CString::new(path.to_str().unwrap()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
    for cache in [false, true] {
        let reply = ServerMsg::RunLocal {
            cache,
            jobserver: Some(format!("fifo:{}", path.display())),
        };
        assert_eq!(
            makeflags_seen_by("1.68.2", reply),
            CARGO_FLAGS,
            "cache: {cache}"
        );
    }
}

// Unix only: its fake rustc is a shell script.
#[cfg(unix)]
#[test]
fn without_daemon_jobserver_makeflags_untouched() {
    // No jobserver from the daemon, and the plain-rustc fallback: rustc keeps cargo's
    // jobserver.
    for reply in [
        ServerMsg::RunLocal {
            cache: false,
            jobserver: None,
        },
        ServerMsg::Busy("no".into()),
    ] {
        assert_eq!(makeflags_seen(reply.clone()), CARGO_FLAGS, "{reply:?}");
    }
}

/// On macOS a proc-macro dylib built through the wrapper has an `@rpath` install
/// name, not its output path (which would bind it to its target dir).
#[cfg(target_os = "macos")]
#[test]
fn proc_macro_dylib_gets_rpath_install_name() {
    let f = Fixture::new();
    std::fs::write(
        f.path().join("pm.rs"),
        "use proc_macro::TokenStream;\n\
         #[proc_macro]\npub fn id(t: TokenStream) -> TokenStream { t }\n",
    )
    .unwrap();
    let args: Vec<String> = [
        "--crate-name",
        "pm",
        "--edition=2021",
        "--crate-type",
        "proc-macro",
        "--extern",
        "proc_macro",
        "--emit=dep-info,link",
        "-C",
        "extra-filename=-0123",
        "pm.rs",
        "--out-dir",
        "out",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    // No daemon: the plain-rustc fallback gets the arg too.
    let out = f.wrapper(&with_tool("rustc", args)).output().unwrap();
    assert_ok(&out);
    let dylib = f.path().join("out/libpm-0123.dylib");
    let o = Command::new("otool")
        .arg("-D")
        .arg(&dylib)
        .output()
        .unwrap();
    assert!(o.status.success());
    let text = String::from_utf8_lossy(&o.stdout);
    assert_eq!(
        text.lines().last(),
        Some("@rpath/libpm-0123.dylib"),
        "otool -D: {text}"
    );
}

/// The wrapper events of a fixture (`<state>/wrapper-events`), all of them.
fn tally(f: &Fixture) -> mmrc::wrapper::events::WrapperTally {
    mmrc::wrapper::events::tally(&f.path().join("state"), std::time::UNIX_EPOCH)
}

/// How many compiles went through the cap for `reason` (a `stats.json` key).
fn fallbacks(f: &Fixture, reason: &str) -> u64 {
    tally(f).reasons.get(reason).copied().unwrap_or(0)
}

/// A refused connection while `daemon.lock` is held means a daemon is restarting
/// (or busy): the wrapper waits for it rather than asking for another, and once the reconnect
/// budget is spent runs the compile through the cap (`ReconnectBudget`).
#[test]
fn lock_held_waits_not_spawns() {
    let f = Fixture::new();
    let state = f.path().join("state");
    std::fs::create_dir_all(&state).unwrap();
    let lock = std::fs::File::create(state.join("daemon.lock")).unwrap();
    assert_eq!(
        mmrc::sys::flock_rc(&lock, mmrc::sys::LOCK_EX | mmrc::sys::LOCK_NB),
        0
    );
    // A socket file nobody listens on: connecting is refused.
    common::harness::stale_socket(&f.socket());
    let started = Instant::now();
    let out = f
        .autostart_wrapper(&with_tool("rustc", f.compile_args()))
        .env("MMRC_TEST_RECONNECT_BUDGET_MS", "1500")
        .output()
        .unwrap();
    assert_ok(&out);
    assert!(f.rlib().exists());
    assert!(
        started.elapsed() >= Duration::from_millis(1500),
        "did not wait for the restarting daemon"
    );
    assert_eq!(
        common::harness::launchctl_calls(f.path()),
        Vec::<String>::new()
    );
    assert_eq!(fallbacks(&f, "reconnect_budget"), 1, "{:?}", tally(&f));
    drop(lock);
}

/// A daemon of another protocol answers the hello with its own: the wrapper sends no request
/// and, the daemon being newer (an older wrapper can't be served), runs the compile through
/// the cap at once.
#[test]
fn hello_mismatch_runs_plain_rustc() {
    let f = Fixture::new();
    let daemon = mismatched_daemon(&f.socket(), 1);
    let out = f
        .wrapper(&with_tool("rustc", f.compile_args()))
        .output()
        .unwrap();
    assert_ok(&out);
    assert!(f.rlib().exists());
    let (theirs, no_frame) = daemon.join().unwrap();
    assert_eq!(
        theirs,
        mmrc::protocol::Hello::ours(mmrc::protocol::Channel::Local)
    );
    assert!(no_frame, "the wrapper sent a frame after a refused hello");
    assert_eq!(fallbacks(&f, "version_mismatch"), 1, "{:?}", tally(&f));
}

/// A fake daemon on `socket` answering one hello with protocol `ours + delta`, then hanging
/// up. Returns the wrapper's hello and whether nothing followed it.
fn mismatched_daemon(socket: &Path, delta: u32) -> JoinHandle<(mmrc::protocol::Hello, bool)> {
    use mmrc::protocol::{Channel, Hello, read_hello, write_hello_reply};
    let listener = UnixListener::bind(socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    std::thread::spawn(move || {
        let deadline = Instant::now() + PATIENCE;
        let mut s = loop {
            match listener.accept() {
                Ok((s, _)) => break s,
                Err(_) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(5)),
                Err(e) => panic!("wrapper never connected: {e}"),
            }
        };
        s.set_nonblocking(false).unwrap();
        s.set_read_timeout(Some(PATIENCE)).unwrap();
        let theirs = read_hello(&mut s).unwrap();
        let ours = Hello {
            channel: Channel::Local,
            protocol: theirs.protocol + delta,
            build: "newer".into(),
            wire: 0,
            time: 0,
        };
        write_hello_reply(&mut s, false, &ours).unwrap();
        // Nothing follows the refused hello.
        (theirs, read_frame::<_, ClientMsg>(&mut s).is_err())
    })
}

/// A connection that went silent while the daemon still answers a
/// probe (`Pong` on a fresh connection) is this request's problem only. It runs through the
/// cap (`SilentConnection`), is not resubmitted, and the next compile goes to the daemon.
#[test]
fn silent_connection_of_live_daemon_caps_only_that_compile() {
    use mmrc::protocol::{Control, ControlReply};
    let f = Fixture::new();
    let listener = UnixListener::bind(f.socket()).unwrap();
    let daemon = std::thread::spawn(move || {
        // 1: the request, never answered (held until the wrapper hangs up).
        let (mut s, _) = listener.accept().unwrap();
        server_hello(&mut s).unwrap();
        read_request(&mut s);
        let held = std::thread::spawn(move || hang_until_closed(s));
        // 2: the probe.
        let (mut s, _) = listener.accept().unwrap();
        server_hello(&mut s).unwrap();
        let ping = read_frame::<_, ClientMsg>(&mut s).unwrap();
        assert!(
            matches!(ping, ClientMsg::Control(Control::Ping)),
            "{ping:?}"
        );
        write_frame(&mut s, &ServerMsg::Control(ControlReply::Pong)).unwrap();
        held.join().unwrap();
        // 3: the next compile's request, run here.
        let (mut s, _) = listener.accept().unwrap();
        server_hello(&mut s).unwrap();
        read_request(&mut s);
        write_frame(
            &mut s,
            &ServerMsg::RunLocal {
                cache: false,
                jobserver: None,
            },
        )
        .unwrap();
        drain(&mut s);
    });
    let out = f
        .wrapper(&with_tool("rustc", f.compile_args()))
        .env("MMRC_DAEMON_TIMEOUT_MS", "300")
        .output()
        .unwrap();
    assert_ok(&out);
    assert!(f.rlib().exists());
    assert_eq!(fallbacks(&f, "silent_connection"), 1, "{:?}", tally(&f));
    std::fs::remove_file(f.rlib()).unwrap();
    let out = f
        .wrapper(&with_tool("rustc", f.compile_args()))
        .output()
        .unwrap();
    assert_ok(&out);
    daemon.join().unwrap();
    assert!(f.rlib().exists());
    assert_eq!(tally(&f).fallbacks, 1, "the second compile was managed");
}

/// With no daemon, the wrapper asks the service manager (here the fake
/// `launchctl`) for one, and its own request reaches it: the very first compile is managed.
#[test]
fn autostart_serves_first_request() {
    let f = Fixture::new();
    let _reaper = Reaper(&f);
    let out = f
        .autostart_wrapper(&with_tool("rustc", f.compile_args()))
        .output()
        .unwrap();
    assert_ok(&out);
    assert!(f.rlib().exists());
    let stats = f.stats();
    assert_eq!(stats["requests"], 1, "{stats}");
    assert_eq!(stats["local_cached"], 1, "{stats}");
    let calls = common::harness::launchctl_calls(f.path());
    assert_eq!(asks(&calls), 1, "{calls:?}");
    #[cfg(windows)]
    assert!(
        calls[0].starts_with(&format!(
            "/Create /TN {} /XML ",
            mmrc::service::windows::ondemand_task(&f.socket())
        )),
        "{calls:?}"
    );
    #[cfg(unix)]
    if cfg!(target_os = "macos") {
        let plist = f.path().join("state/launchd/mmrc.ondemand.plist");
        assert_eq!(
            calls[0],
            format!(
                "bootstrap gui/{} {}",
                unsafe { libc::getuid() },
                plist.display()
            )
        );
    } else {
        assert!(
            calls[0].starts_with(&format!(
                "--user --unit {} --collect ",
                mmrc::service::ondemand_unit(&f.socket())
            )),
            "{calls:?}"
        );
    }
}

/// 20 wrappers at once with no daemon ask for exactly one (`start.lock` serializes
/// the starters; the rest find it listening), and every request reaches it.
#[test]
fn concurrent_wrappers_start_one_daemon() {
    const N: usize = 20;
    let f = Fixture::new();
    let _reaper = Reaper(&f);
    let src = std::fs::read(f.path().join("lib.rs")).unwrap();
    let children: Vec<_> = (0..N)
        .map(|i| {
            let ws = f.path().join(format!("w{i}"));
            std::fs::create_dir_all(ws.join("out")).unwrap();
            std::fs::write(ws.join("lib.rs"), &src).unwrap();
            f.autostart_wrapper(&with_tool("rustc", f.compile_args()))
                .current_dir(&ws)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap()
        })
        .collect();
    for c in children {
        assert_ok(&c.wait_with_output().unwrap());
    }
    for i in 0..N {
        assert!(f.path().join(format!("w{i}/out/libdemo.rlib")).exists());
    }
    // One daemon holds the lock, and it is the one answering.
    let holder = lock_holder(&f.path().join("state"));
    let status = f.rf(&["status", "--json"]).output().unwrap();
    assert_ok(&status);
    let status: serde_json::Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(holder, status["pid"].as_u64().map(|p| p as u32), "{status}");
    let stats = f.stats();
    assert_eq!(stats["requests"], N as u64, "{stats}");
    let calls = common::harness::launchctl_calls(f.path());
    assert_eq!(asks(&calls), 1, "{calls:?}");
}

/// How many of a fake service manager's `calls` asked it to start a daemon: every call but
/// `launchctl print` on Unix; a task's `/Create` on Windows (its `/Run` follows).
fn asks(calls: &[String]) -> usize {
    if cfg!(windows) {
        calls.iter().filter(|c| c.starts_with("/Create ")).count()
    } else {
        calls.iter().filter(|c| !c.starts_with("print ")).count()
    }
}

/// With a service installed, its manager owns (and restarts) the daemon: a wrapper
/// that finds no socket waits for it, never asks for another, and once the reconnect budget is
/// spent runs the compile through the cap (`ReconnectBudget`).
#[test]
fn service_installed_waits_not_spawns() {
    let f = Fixture::new();
    let _reaper = Reaper(&f);
    let o = f
        .rf(&["service", "install"])
        .env("MMRC_TEST_SERVICE_DRY_RUN", "1")
        .output()
        .unwrap();
    assert_ok(&o);
    let file = if cfg!(windows) {
        f.home().join("AppData/Local/mmrc/service/daemon.xml")
    } else if cfg!(target_os = "macos") {
        f.home().join("Library/LaunchAgents/dev.mmrc.daemon.plist")
    } else {
        f.home().join(".config/systemd/user/mmrc.service")
    };
    assert!(file.exists(), "{}", String::from_utf8_lossy(&o.stdout));
    let out = f
        .autostart_wrapper(&with_tool("rustc", f.compile_args()))
        .env("MMRC_TEST_RECONNECT_BUDGET_MS", "1500")
        .output()
        .unwrap();
    assert_ok(&out);
    assert!(f.rlib().exists());
    assert!(!f.socket().exists(), "a socket appeared");
    assert!(
        !lock_held(&f.path().join("state")),
        "a daemon holds daemon.lock"
    );
    assert_eq!(common::harness::launchctl_calls(f.path()), service_runs(1));
    assert_eq!(fallbacks(&f, service_gone()), 1, "{:?}", tally(&f));
}

/// The service manager's calls of `n` wrappers that found no daemon of an installed service.
/// Task Scheduler restarts nothing: on Windows each runs the service's task.
fn service_runs(n: usize) -> Vec<String> {
    if cfg!(windows) {
        vec![format!("/Run /TN {}", mmrc::service::windows::TASK); n]
    } else {
        Vec::new()
    }
}

/// The fallback of a wrapper whose installed service's daemon never came: waited for
/// (`reconnect_budget`), or on Windows asked for by running its task (`start_failed`).
fn service_gone() -> &'static str {
    if cfg!(windows) {
        "start_failed"
    } else {
        "reconnect_budget"
    }
}

/// `mmrc service install` (test dry run) in the fixture's `HOME`, for its socket.
fn install_service(f: &Fixture) {
    let o = f
        .rf(&["service", "install"])
        .env("MMRC_TEST_SERVICE_DRY_RUN", "1")
        .output()
        .unwrap();
    assert_ok(&o);
}

/// The installed service serves its own socket only. A wrapper pointed at another state
/// dir and socket expects no daemon from it: with nothing there, it gives up at once
/// (`NoDaemon`, autostart off), not after a reconnect budget.
#[test]
fn service_for_another_socket_is_not_waited_for() {
    let f = Fixture::new();
    install_service(&f);
    let other = f.path().join("other");
    let started = Instant::now();
    let out = f
        .rf(&[])
        .args(with_tool("rustc", f.compile_args()))
        .current_dir(f.path())
        .env("MMRC_DIR", &other)
        .env("MMRC_SOCKET", other.join("d.sock"))
        .env("MMRC_AUTOSTART", "0")
        .env("MMRC_TEST_RECONNECT_BUDGET_MS", "20000")
        .output()
        .unwrap();
    let took = started.elapsed();
    assert_ok(&out);
    assert!(f.rlib().exists());
    assert!(took < Duration::from_secs(15), "waited {took:?}");
    let t = mmrc::wrapper::events::tally(&other, std::time::UNIX_EPOCH);
    assert_eq!(
        t.reasons.get("no_daemon").copied(),
        Some(1),
        "{:?}",
        t.reasons
    );
}

/// An installed service whose daemon does not come back costs one reconnect budget per
/// window, not one per compile: the wrapper that spent it says so in the state dir, and the
/// compiles after it try once and run through the cap at once.
#[test]
fn unanswering_service_costs_one_budget() {
    let f = Fixture::new();
    install_service(&f);
    let compile = |budget_ms: &str| {
        let started = Instant::now();
        let out = f
            .autostart_wrapper(&with_tool("rustc", f.compile_args()))
            .env("MMRC_TEST_RECONNECT_BUDGET_MS", budget_ms)
            .output()
            .unwrap();
        assert_ok(&out);
        started.elapsed()
    };
    let first = compile("1500");
    assert!(first >= Duration::from_millis(1500), "{first:?}");
    let second = compile("20000");
    assert!(second < Duration::from_secs(10), "waited {second:?}");
    assert_eq!(fallbacks(&f, service_gone()), 2, "{:?}", tally(&f));
    assert_eq!(common::harness::launchctl_calls(f.path()), service_runs(1));
}

/// A `service install` that fails before its service is loaded leaves no definition
/// behind (wrappers would wait for a daemon nobody starts). Here a daemon on the socket can't
/// be told to stop: it answers nothing.
#[test]
fn failed_service_install_leaves_no_definition() {
    let f = Fixture::new();
    let listener = UnixListener::bind(f.socket()).unwrap();
    std::thread::spawn(move || {
        for s in listener.incoming() {
            drop(s);
        }
    });
    let o = f
        .rf(&["service", "install"])
        .env("MMRC_TEST_SERVICE_DRY_RUN", "1")
        .output()
        .unwrap();
    assert_eq!(
        o.status.code(),
        Some(1),
        "{}",
        String::from_utf8_lossy(&o.stderr)
    );
    let file = if cfg!(target_os = "macos") {
        f.home().join("Library/LaunchAgents/dev.mmrc.daemon.plist")
    } else {
        f.home().join(".config/systemd/user/mmrc.service")
    };
    assert!(!file.exists(), "{}", String::from_utf8_lossy(&o.stdout));
    assert!(!f.path().join("state/service.stamp").exists());
}

/// The wrapper never starts a daemon itself. With the service manager failing, the
/// compile succeeds through the cap (`StartFailed`), and while it runs the wrapper (now
/// rustc) has no child: no daemon was spawned from it.
// Unix only: its fake rustc is a shell script.
#[cfg(unix)]
#[test]
fn wrapper_never_spawns_daemon() {
    let f = Fixture::new();
    let _reaper = Reaper(&f);
    std::fs::write(f.path().join("launchctl.fail"), b"").unwrap();
    let tool = f.script(
        "childless-rustc",
        &format!(
            "case \"$1\" in -vV|-V|--version|--print*) exec rustc \"$@\";; esac\n\
             {CHILDREN_SH}\n\
             children $$ > children.txt\n\
             exec rustc \"$@\""
        ),
    );
    let out = f
        .autostart_wrapper(&with_tool(tool.to_str().unwrap(), f.compile_args()))
        .output()
        .unwrap();
    assert_ok(&out);
    assert!(f.rlib().exists());
    assert_eq!(common::harness::launchctl_calls(f.path()).len(), 1);
    assert_eq!(fallbacks(&f, "start_failed"), 1, "{:?}", tally(&f));
    let children = std::fs::read_to_string(f.path().join("children.txt")).unwrap();
    if children == NO_CHILDREN_TOOL {
        eprintln!("skipped the no-children check: this system has neither pgrep nor /proc");
    } else {
        assert_eq!(children, "", "the wrapper has children besides rustc");
    }
    assert!(
        !lock_held(&f.path().join("state")),
        "a daemon holds daemon.lock"
    );
    assert!(!f.socket().exists());
}

/// A probe of a source on stdin (a build script asking what rustc supports) runs plain
/// rustc: no fallback, no event, no notice.
#[test]
fn stdin_probe_runs_rustc_unnoticed() {
    let f = Fixture::new();
    let mut args: Vec<String> = f.compile_args();
    let i = args.iter().position(|a| a == "lib.rs").unwrap();
    args[i] = "-".into();
    let mut child = f
        .wrapper(&with_tool("rustc", args))
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    {
        use std::io::Write;
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(b"pub fn probe() {}\n").unwrap();
    }
    let out = child.wait_with_output().unwrap();
    assert_ok(&out);
    assert!(f.rlib().exists());
    assert!(
        !String::from_utf8_lossy(&out.stderr).contains("mmrc:"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(tally(&f).fallbacks, 0, "{:?}", tally(&f));
}

/// Compiles the daemon never saw are counted all the same: one fallback each for
/// `NoRequest`, `VersionMismatch` and `JobserverGone` show in the next daemon's stats.
#[test]
fn wrapper_events_counted_in_stats() {
    let f = Fixture::new();
    // NoRequest: an environment the request can't carry (not UTF-8; no daemon is asked).
    let out = f
        .wrapper(&with_tool("rustc", f.compile_args()))
        .env("RF_NOT_UTF8", not_utf8())
        .output()
        .unwrap();
    assert_ok(&out);
    // VersionMismatch: a newer daemon.
    let daemon = mismatched_daemon(&f.socket(), 1);
    assert_ok(
        &f.wrapper(&with_tool("rustc", f.compile_args()))
            .output()
            .unwrap(),
    );
    daemon.join().unwrap();
    std::fs::remove_file(f.socket()).unwrap();
    // JobserverGone: `RunLocal` naming a FIFO that is gone.
    let daemon = fake_daemon(&f.socket(), |mut s| {
        read_request(&mut s);
        let reply = ServerMsg::RunLocal {
            cache: true,
            jobserver: Some("fifo:/rf/gone/jobserver.fifo".into()),
        };
        write_frame(&mut s, &reply).unwrap();
        drain(&mut s);
    });
    assert_ok(
        &f.wrapper(&with_tool("rustc", f.compile_args()))
            .output()
            .unwrap(),
    );
    daemon.join().unwrap();
    std::fs::remove_file(f.socket()).unwrap();

    let state = f.path().join("state");
    let _d = common::harness::start_daemon_from(Path::new(BIN), &state, &f.socket(), &f.home());
    let stats = f.stats();
    // On Windows a jobserver the wrapper can't open leaves cargo's in place: no fallback.
    let gone = u64::from(cfg!(unix));
    assert_eq!(
        stats["wrapper_fallbacks"],
        1 + gone,
        "no_request counts by reason only: {stats}"
    );
    for (reason, n) in stats["wrapper_fallback_reasons"].as_object().unwrap() {
        let want = match reason.as_str() {
            "no_request" | "version_mismatch" => 1,
            "jobserver_gone" => gone,
            _ => 0,
        };
        assert_eq!(n.as_u64(), Some(want), "{reason}: {stats}");
    }
    assert_eq!(
        stats["wrapper_fallback_reasons"].as_object().unwrap().len(),
        10,
        "{stats}"
    );
}

/// A build with no daemon (and none to be had) is told once, not once per compile,
/// that it runs unmanaged.
#[test]
fn unmanaged_notice_once_per_cargo() {
    let f = Fixture::new();
    std::fs::write(f.path().join("launchctl.fail"), b"").unwrap();
    let ws = f.path().join("ws");
    for (name, dep) in [("one", None), ("two", Some("one")), ("three", Some("two"))] {
        let dir = ws.join(name);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        let deps = dep.map_or(String::new(), |d| {
            format!("{d} = {{ path = \"../{d}\" }}\n")
        });
        std::fs::write(
            dir.join("Cargo.toml"),
            format!(
                "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
                 [dependencies]\n{deps}"
            ),
        )
        .unwrap();
        let body = dep.map_or("pub fn f() -> u32 { 1 }\n".to_string(), |d| {
            format!("pub fn f() -> u32 {{ {d}::f() + 1 }}\n")
        });
        std::fs::write(dir.join("src/lib.rs"), body).unwrap();
    }
    std::fs::write(
        ws.join("Cargo.toml"),
        "[workspace]\nmembers = [\"one\", \"two\", \"three\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    let mut c = Command::new("cargo");
    common::harness::scrub(&mut c);
    let out = c
        .args(["build", "--offline", "-p", "three"])
        .current_dir(&ws)
        .env("RUSTC_WRAPPER", BIN)
        .env("CARGO_TARGET_DIR", f.path().join("target"))
        .env("MMRC_SOCKET", f.socket())
        .env("MMRC_DIR", f.path().join("state"))
        .env(
            "MMRC_TEST_LAUNCHCTL",
            common::harness::fake_launchctl(f.path()),
        )
        .env("HOME", f.home())
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_ok(&out);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let ours: Vec<&str> = stderr.lines().filter(|l| l.starts_with("mmrc: ")).collect();
    assert_eq!(ours.len(), 1, "{stderr}");
    assert!(ours[0].contains("unmanaged mode"), "{stderr}");
    assert!(tally(&f).fallbacks >= 3, "{:?}", tally(&f));
}

/// Upgrade path: a daemon of another protocol refuses the hello, so it
/// cannot be told to stop; `mmrc stop` signals the pid in `daemon.pid` (its holder of
/// `daemon.lock`) instead.
#[test]
fn stop_stops_a_daemon_that_refuses_the_hello() {
    use std::io::BufRead;
    let f = Fixture::new();
    // A long-lived test fake: through the helper; killed if the test
    // fails while it runs.
    let mut fake = common::harness::KillOnDrop(
        spawn_long_lived(
            &common::harness::spec_of(
                Command::new(std::env::current_exe().unwrap())
                    .args([
                        "--exact",
                        &common::test_path(module_path!(), "fake_daemon_of_another_protocol"),
                        "--ignored",
                        "--nocapture",
                    ])
                    .env(FAKE_DAEMON_ENV, f.path()),
            ),
            [Io::Null, Io::Pipe, Io::Null],
            &[],
            false,
        )
        .unwrap(),
    );
    let mut lines = std::io::BufReader::new(fake.stdout.take().unwrap()).lines();
    assert!(
        // With one test thread libtest prints the test's name on that line first.
        lines.any(|l| l.is_ok_and(|l| l.ends_with("ready"))),
        "the fake daemon did not start"
    );
    let status = f.rf(&["status"]).output().unwrap();
    assert!(!status.status.success(), "status talked to the fake daemon");

    let o = f.rf(&["stop"]).output().unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    let st = loop {
        if let Some(st) = fake.try_wait().unwrap() {
            break Some(st);
        }
        if Instant::now() > deadline {
            let _ = fake.kill();
            let _ = fake.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_ok(&o);
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(st.and_then(|s| s.signal()), Some(libc::SIGTERM));
    }
    // Windows: ended by `TerminateProcess`, exit code 1.
    #[cfg(windows)]
    assert_eq!(st.and_then(|s| s.code()), Some(1));
}

/// An environment value that is not UTF-8: a lone `\xff` byte on Unix, a lone surrogate on
/// Windows.
fn not_utf8() -> std::ffi::OsString {
    #[cfg(unix)]
    {
        <std::ffi::OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(b"\xff").to_owned()
    }
    #[cfg(windows)]
    {
        <std::ffi::OsString as std::os::windows::ffi::OsStringExt>::from_wide(&[0xd800])
    }
}

const FAKE_DAEMON_ENV: &str = "MMRC_WRAPPER_TEST_FAKE_DAEMON";

/// Not a test: run by [`stop_stops_a_daemon_that_refuses_the_hello`] as a separate process (a
/// daemon of protocol 99 on the fixture's socket, holding `daemon.lock`, its pid in
/// `daemon.pid`). Does nothing when run any other way.
#[test]
#[ignore = "helper process for stop_stops_a_daemon_that_refuses_the_hello"]
fn fake_daemon_of_another_protocol() {
    use mmrc::protocol::{Channel, Hello, read_hello, write_hello_reply};
    let Some(dir) = std::env::var_os(FAKE_DAEMON_ENV).map(PathBuf::from) else {
        return;
    };
    let state = dir.join("state");
    std::fs::create_dir_all(&state).unwrap();
    let lock = std::fs::File::create(state.join("daemon.lock")).unwrap();
    assert_eq!(
        mmrc::sys::flock_rc(&lock, mmrc::sys::LOCK_EX | mmrc::sys::LOCK_NB),
        0
    );
    std::fs::write(
        state.join("daemon.pid"),
        format!("{}\n", std::process::id()),
    )
    .unwrap();
    let listener = UnixListener::bind(dir.join("d.sock")).unwrap();
    println!("ready");
    for conn in listener.incoming() {
        let Ok(mut s) = conn else { continue };
        let Ok(theirs) = read_hello(&mut s) else {
            continue;
        };
        let ours = Hello {
            channel: Channel::Local,
            protocol: theirs.protocol + 99,
            build: "b99".into(),
            wire: 0,
            time: 0,
        };
        let _ = write_hello_reply(&mut s, false, &ours);
    }
    drop(lock);
}

/// A fake daemon on a socket: every connection it accepts (no hello read yet) goes to the
/// handler, with its 1-based number, one after another, until this is dropped.
struct Serving {
    stop: Arc<AtomicBool>,
    conns: Arc<std::sync::atomic::AtomicUsize>,
    thread: Option<JoinHandle<()>>,
}

impl Serving {
    fn new(socket: &Path, handler: impl Fn(UnixStream, usize) + Send + 'static) -> Self {
        let listener = UnixListener::bind(socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let conns = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (s, c) = (stop.clone(), conns.clone());
        let thread = std::thread::spawn(move || {
            while !s.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let n = c.fetch_add(1, Ordering::SeqCst) + 1;
                        stream.set_nonblocking(false).unwrap();
                        stream.set_read_timeout(Some(PATIENCE)).unwrap();
                        handler(stream, n);
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(5)),
                }
            }
        });
        Serving {
            stop,
            conns,
            thread: Some(thread),
        }
    }

    fn conns(&self) -> usize {
        self.conns.load(Ordering::SeqCst)
    }
}

impl Drop for Serving {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// A daemon that answers every request with one frame and then hangs up (a handler
/// that dies after `Follow`, a frame this wrapper can't read, a crash loop) is resubmitted to a
/// bounded number of times, with backoff, and then the compile runs through the cap
/// (`ReconnectBudget`), never forever. (This fake gives out after 50 connections, so a
/// wrapper without the bound ends too, through `NoDaemon`.)
#[test]
fn resubmits_bounded_when_daemon_hangs_up_after_a_frame() {
    const GIVE_OUT: usize = 50;
    let f = Fixture::new();
    let daemon = Serving::new(&f.socket(), |mut s, n| {
        if n > GIVE_OUT {
            return;
        }
        let _ = server_hello(&mut s);
        let _ = read_frame::<_, ClientMsg>(&mut s);
        let frame = if n % 2 == 0 {
            ServerMsg::Follow
        } else {
            ServerMsg::Queued
        };
        let _ = write_frame(&mut s, &frame);
    });
    let started = Instant::now();
    let out = f
        .wrapper(&with_tool("rustc", f.compile_args()))
        .output()
        .unwrap();
    let took = started.elapsed();
    assert_ok(&out);
    assert!(f.rlib().exists());
    let conns = daemon.conns();
    drop(daemon);
    assert!(conns <= 10, "{conns} connections");
    assert_eq!(fallbacks(&f, "reconnect_budget"), 1, "{:?}", tally(&f));
    assert!(took < Duration::from_secs(60), "{took:?}");
}

/// A service manager that takes the request but whose daemon never comes up costs a
/// `-j18` build about one reconnect budget, not one per compile: one start attempt per window,
/// which its waiters wait on together, and then every compile runs through the cap
/// (`StartFailed`).
#[test]
fn never_starting_daemon_costs_one_budget() {
    const N: usize = 18;
    const BUDGET: Duration = Duration::from_secs(3);
    let f = Fixture::new();
    let _reaper = Reaper(&f);
    std::fs::write(f.path().join("launchctl.noop"), b"").unwrap();
    let src = std::fs::read(f.path().join("lib.rs")).unwrap();
    let started = Instant::now();
    let children: Vec<_> = (0..N)
        .map(|i| {
            let ws = f.path().join(format!("w{i}"));
            std::fs::create_dir_all(ws.join("out")).unwrap();
            std::fs::write(ws.join("lib.rs"), &src).unwrap();
            f.autostart_wrapper(&with_tool("rustc", f.compile_args()))
                .current_dir(&ws)
                .env(
                    "MMRC_TEST_RECONNECT_BUDGET_MS",
                    BUDGET.as_millis().to_string(),
                )
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap()
        })
        .collect();
    for c in children {
        assert_ok(&c.wait_with_output().unwrap());
    }
    let took = started.elapsed();
    for i in 0..N {
        assert!(f.path().join(format!("w{i}/out/libdemo.rlib")).exists());
    }
    // One after another, the starters would take at least N budgets.
    assert!(took < BUDGET * 6, "{took:?}");
    let calls = common::harness::launchctl_calls(f.path());
    assert_eq!(asks(&calls), 1, "{calls:?}");
    assert_eq!(fallbacks(&f, "start_failed"), N as u64, "{:?}", tally(&f));
}

/// On macOS a refused connect is also a full backlog. On the socket of a loaded
/// on-demand launchd job (its daemon starting) it is no stale socket: the wrapper never removes
/// it (launchd would not create it again) and asks for nothing; it waits, then runs the compile
/// through the cap.
// Unix only: launchd and systemd on-demand jobs.
#[cfg(unix)]
#[test]
fn launchd_owned_socket_never_unlinked() {
    if !cfg!(target_os = "macos") {
        return;
    }
    let f = Fixture::new();
    let _reaper = Reaper(&f);
    std::fs::write(f.path().join("launchctl.loaded"), b"").unwrap();
    // Nobody accepts: connecting is refused, as on a full backlog.
    common::harness::stale_socket(&f.socket());
    let out = f
        .autostart_wrapper(&with_tool("rustc", f.compile_args()))
        .env("MMRC_TEST_RECONNECT_BUDGET_MS", "1500")
        .output()
        .unwrap();
    assert_ok(&out);
    assert!(f.rlib().exists());
    assert!(f.socket().exists(), "the launchd job's socket was removed");
    assert_eq!(
        common::harness::launchctl_calls(f.path()),
        [format!(
            "print gui/{}/{}",
            unsafe { libc::getuid() },
            mmrc::service::ondemand_label(&f.socket())
        )]
    );
    assert_eq!(fallbacks(&f, "start_failed"), 1, "{:?}", tally(&f));
}

/// The on-demand job is loaded but its socket path is gone (removed behind
/// launchd's back): `bootstrap` says 37 (already loaded) and launchd would never create the path
/// again. The wrapper boots the job out and bootstraps it again, and the compile reaches the
/// daemon that starts.
// Unix only: launchd and systemd on-demand jobs.
#[cfg(unix)]
#[test]
fn loaded_ondemand_job_without_socket_is_repaired() {
    if !cfg!(target_os = "macos") {
        return;
    }
    let f = Fixture::new();
    let _reaper = Reaper(&f);
    std::fs::write(f.path().join("launchctl.loaded"), b"").unwrap();
    assert!(!f.socket().exists());
    let out = f
        .autostart_wrapper(&with_tool("rustc", f.compile_args()))
        .env("MMRC_TEST_RECONNECT_BUDGET_MS", "20000")
        .output()
        .unwrap();
    assert_ok(&out);
    assert!(f.rlib().exists());
    let uid = unsafe { libc::getuid() };
    let calls = common::harness::launchctl_calls(f.path());
    let plist = f.path().join("state/launchd/mmrc.ondemand.plist");
    let bootstrap = format!("bootstrap gui/{uid} {}", plist.display());
    assert_eq!(
        calls,
        [
            bootstrap.clone(),
            format!(
                "bootout gui/{uid}/{}",
                mmrc::service::ondemand_label(&f.socket())
            ),
            bootstrap
        ],
        "{calls:?}"
    );
    assert_eq!(tally(&f).fallbacks, 0, "{:?}", tally(&f));
}

/// With no GUI login session (an ssh-only one), launchd has no
/// `gui/<uid>` domain; the on-demand job goes to the `user/<uid>` domain, and the compile is
/// managed.
// Unix only: launchd and systemd on-demand jobs.
#[cfg(unix)]
#[test]
fn ondemand_job_without_gui_session_uses_user_domain() {
    if !cfg!(target_os = "macos") {
        return;
    }
    let f = Fixture::new();
    let _reaper = Reaper(&f);
    std::fs::write(f.path().join("launchctl.no-gui"), b"").unwrap();
    let out = f
        .autostart_wrapper(&with_tool("rustc", f.compile_args()))
        .env("MMRC_TEST_RECONNECT_BUDGET_MS", "20000")
        .output()
        .unwrap();
    assert_ok(&out);
    assert!(f.rlib().exists());
    let uid = unsafe { libc::getuid() };
    let calls = common::harness::launchctl_calls(f.path());
    let plist = f.path().join("state/launchd/mmrc.ondemand.plist");
    assert!(
        calls.contains(&format!("bootstrap user/{uid} {}", plist.display())),
        "{calls:?}"
    );
    assert!(
        !calls.iter().any(|c| c.starts_with("bootstrap gui/")),
        "{calls:?}"
    );
    assert_eq!(tally(&f).fallbacks, 0, "{:?}", tally(&f));
}

/// Only `launchctl print`'s 113 means "not loaded". Any other failure (112: no
/// such domain) is unknown: the socket file stays (launchd may own it), nothing is asked for,
/// and the compile runs through the cap.
// Unix only: launchd and systemd on-demand jobs.
#[cfg(unix)]
#[test]
fn launchctl_print_failure_is_unknown_not_unloaded() {
    if !cfg!(target_os = "macos") {
        return;
    }
    let f = Fixture::new();
    let _reaper = Reaper(&f);
    std::fs::write(f.path().join("launchctl.print-code"), b"112").unwrap();
    // A socket file nobody listens on.
    common::harness::stale_socket(&f.socket());
    let out = f
        .autostart_wrapper(&with_tool("rustc", f.compile_args()))
        .env("MMRC_TEST_RECONNECT_BUDGET_MS", "1500")
        .output()
        .unwrap();
    assert_ok(&out);
    assert!(f.rlib().exists());
    assert!(f.socket().exists(), "the socket file was removed");
    let uid = unsafe { libc::getuid() };
    assert_eq!(
        common::harness::launchctl_calls(f.path()),
        [format!(
            "print gui/{uid}/{}",
            mmrc::service::ondemand_label(&f.socket())
        )]
    );
    assert_eq!(fallbacks(&f, "start_failed"), 1, "{:?}", tally(&f));
}

/// A daemon of an older protocol (an upgrade draining it) is waited for at most 30 s
/// (`OLDER_WAIT`; shortened here to 1.5 s through `MMRC_TEST_OLDER_WAIT_MS`), then the
/// compile runs through the cap (`VersionMismatch`): a stale old daemon must not cost every
/// compile the whole reconnect budget.
#[test]
fn older_daemon_waited_for_at_most_10s() {
    use mmrc::protocol::{Channel, Hello, read_hello, write_hello_reply};
    let f = Fixture::new();
    let state = f.path().join("state");
    std::fs::create_dir_all(&state).unwrap();
    // The old daemon holds `daemon.lock`: it is expected.
    let lock = std::fs::File::create(state.join("daemon.lock")).unwrap();
    assert_eq!(
        mmrc::sys::flock_rc(&lock, mmrc::sys::LOCK_EX | mmrc::sys::LOCK_NB),
        0
    );
    let daemon = Serving::new(&f.socket(), |mut s, _| {
        let Ok(theirs) = read_hello(&mut s) else {
            return;
        };
        let ours = Hello {
            channel: Channel::Local,
            protocol: theirs.protocol - 1,
            build: "older".into(),
            wire: 0,
            time: 0,
        };
        let _ = write_hello_reply(&mut s, false, &ours);
    });
    let started = Instant::now();
    let out = f
        .wrapper(&with_tool("rustc", f.compile_args()))
        .env("MMRC_TEST_RECONNECT_BUDGET_MS", "25000")
        .env("MMRC_TEST_OLDER_WAIT_MS", "1500")
        .output()
        .unwrap();
    let took = started.elapsed();
    drop(daemon);
    drop(lock);
    assert_ok(&out);
    assert!(f.rlib().exists());
    // Waited out the older daemon, then gave up on it well within the 25 s budget.
    assert!(took >= Duration::from_millis(1500), "{took:?}");
    assert!(took < Duration::from_secs(15), "{took:?}");
    assert_eq!(fallbacks(&f, "version_mismatch"), 1, "{:?}", tally(&f));
}
