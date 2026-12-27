//! Agent-scale tests: hundreds of
//! wrappers against an isolated process daemon (its own `MMRC_DIR`, also its `HOME`),
//! through a `RUSTC` shim (`common/scale_shim.rs`) that logs
//! `<crate> managed|unmanaged <start_ms> <end_ms>` for every compile. A run is managed iff
//! `CARGO_MAKEFLAGS` names a jobserver of the daemon's (its FIFO; on Windows its semaphore); an
//! unmanaged one sleeps 2 s first, so unmanaged runs that could overlap do. Every test asserts
//! the most unmanaged runs at once. Every process a test starts is killed when it ends, pass or
//! fail.

mod common;

use common::harness::*;
use common::procs::{pause, paused, resume};
use mmrc::sys::Pid;
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

/// The shares of the machine the running tests hold ([`Share`]), of [`shares`].
static TAKEN: Mutex<usize> = Mutex::new(0);
static GIVEN_BACK: Condvar = Condvar::new();

/// How many [`heavy`] tests run at once: one per four cores, each building a dozen things.
fn shares() -> usize {
    let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
    (cores / 4).max(1)
}

/// Shares of the machine, given back when dropped.
struct Share(usize);

impl Share {
    fn take(n: usize) -> Share {
        let taken = TAKEN.lock().unwrap_or_else(PoisonError::into_inner);
        let mut taken = (GIVEN_BACK.wait_while(taken, |t| *t + n > shares()))
            .unwrap_or_else(PoisonError::into_inner);
        *taken += n;
        Share(n)
    }
}

impl Drop for Share {
    fn drop(&mut self) {
        *TAKEN.lock().unwrap_or_else(PoisonError::into_inner) -= self.0;
        GIVEN_BACK.notify_all();
    }
}

/// For a test that runs dozens of processes: beside a few of its kind.
fn heavy() -> Share {
    Share::take(1)
}

/// For a test that starts hundreds of processes: no other test that holds a share runs beside it.
fn alone() -> Share {
    Share::take(shares())
}

/// A gate shims wait at until the test lets them through, blocked in the system, using no CPU:
/// a FIFO on Unix, a named semaphore on Windows.
struct Gate {
    /// What the shims find it by: its path, or its semaphore's name.
    name: String,
    #[cfg(unix)]
    held: Option<std::fs::File>,
    #[cfg(windows)]
    semaphore: mmrc::sys::windows::Handle,
}

#[cfg(unix)]
impl Gate {
    fn new(path: &Path) -> Gate {
        make_go(path);
        Gate {
            name: path.to_str().unwrap().to_string(),
            held: None,
        }
    }

    /// Every shim passes from now on (one that takes a count waits for [`Gate::feed`]).
    fn open(&mut self) {
        if self.held.is_none() {
            // Read-write: never blocks, and counts as the writer the waiting readers need.
            self.held = Some(open_go(Path::new(&self.name)));
        }
    }

    /// Let `n` shims that each take a count go on.
    fn feed(&mut self, n: usize) {
        use std::io::Write;
        self.open();
        let f = self.held.as_mut().unwrap();
        f.write_all(&vec![b'+'; n]).unwrap();
    }
}

#[cfg(windows)]
impl Gate {
    fn new(path: &Path) -> Gate {
        use windows_sys::Win32::System::Threading::CreateSemaphoreW;
        let id = blake3::hash(path.to_str().unwrap().as_bytes()).to_hex();
        let name = format!("Local\\mmrc-test-gate-{}", &id[..32]);
        let w: Vec<u16> = name.encode_utf16().chain([0]).collect();
        // SAFETY: a NUL-terminated name; a new handle, or null.
        let h = unsafe { CreateSemaphoreW(std::ptr::null(), 0, i32::MAX, w.as_ptr()) };
        Gate {
            name,
            semaphore: mmrc::sys::windows::Handle::check(h).unwrap(),
        }
    }

    /// Every shim passes from now on (each puts its count back).
    fn open(&mut self) {
        self.feed(1);
    }

    /// Let `n` shims that each take a count go on.
    fn feed(&mut self, n: usize) {
        use windows_sys::Win32::System::Threading::ReleaseSemaphore;
        // SAFETY: a semaphore handle we own.
        let ok = unsafe { ReleaseSemaphore(self.semaphore.0, n as i32, std::ptr::null_mut()) };
        assert_ne!(ok, 0, "{}", std::io::Error::last_os_error());
    }
}

/// The compiled shim at `to`, which it finds its orders beside: `conf`, and the test's `steps`
/// (`<when> <op> [<argument>]`, see `common/scale_shim.rs`).
fn place_shim(to: &Path, conf: &[(&str, String)], steps: &[String]) {
    if !to.exists() {
        common::program::place(include_str!("common/scale_shim.rs"), to);
    }
    let mut text: String = conf.iter().map(|(k, v)| format!("{k}\t{v}\n")).collect();
    for s in steps {
        text.push_str(&format!("step\t{s}\n"));
    }
    let mut at = to.as_os_str().to_owned();
    at.push(".conf");
    std::fs::write(at, text).unwrap();
}

/// A shim's step: when `when` holds, do `op` with `arg`.
fn step(when: &str, op: &str, arg: impl std::fmt::Display) -> String {
    format!("{when}\t{op}\t{arg}")
}

/// `dir` made, canonical (without `\\?\` on Windows), as the shims see their paths.
fn plain(dir: &Path) -> PathBuf {
    mmrc::sys::fs::simplified(&dir.canonicalize().unwrap())
}

/// An isolated mmrc (its own `MMRC_DIR`, also `HOME`), a shim rustc logging each
/// compile, and a gate the shim waits at until the test opens it.
struct Bench {
    _tmp: common::scratch::Scratch,
    root: PathBuf,
    dir: PathBuf,
    shim: PathBuf,
    log: PathBuf,
    gate: Gate,
    go: PathBuf,
    at_gate: PathBuf,
}

impl Bench {
    /// `cores` compile slots; the gate starts closed if `gated`.
    fn new(cores: u32, gated: bool) -> Bench {
        let tmp = common::scratch::Scratch::new("rfa");
        let root = plain(tmp.path());
        let dir = root.join("rf");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("config.toml"), format!("cores = {cores}\n")).unwrap();
        for d in ["crates", "out", "logs", "at-gate", "shim"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        // A service is installed (a dry-run file in `HOME`, nothing loaded): as with launchd's
        // KeepAlive, a daemon is expected even between one's exit and the next one's start.
        // Windows has no such service manager: wrappers ask for a daemon there
        // ([`Bench::on_demand`]).
        let service = if cfg!(target_os = "macos") {
            Some("Library/LaunchAgents/dev.mmrc.daemon.plist")
        } else if cfg!(windows) {
            None
        } else {
            Some(".config/systemd/user/mmrc.service")
        };
        if let Some(service) = service.map(|s| dir.join(s)) {
            std::fs::create_dir_all(service.parent().unwrap()).unwrap();
            std::fs::write(&service, b"").unwrap();
        }
        let gate = Gate::new(&root.join("gate.fifo"));
        let go = root.join("go");
        let mut b = Bench {
            _tmp: tmp,
            shim: root.join("shim").join(mmrc::sys::fs::exe_name("rustc")),
            log: root.join("shim.log"),
            at_gate: root.join("at-gate"),
            root,
            dir,
            gate,
            go,
        };
        b.write_shim();
        if !gated {
            b.open_gate();
        }
        b
    }

    fn write_shim(&self) {
        self.write_shim_with(&[]);
    }

    /// The shim, doing `steps` before the gate.
    fn write_shim_with(&self, steps: &[String]) {
        let of = |p: &Path| p.to_str().unwrap().to_string();
        place_shim(
            &self.shim,
            &[
                ("real", of(&real_rustc())),
                ("dir", of(&self.dir)),
                ("gate", self.gate.name.clone()),
                ("log", of(&self.log)),
                ("go", of(&self.go)),
                ("at", of(&self.at_gate)),
            ],
            steps,
        );
    }

    /// Let every shim at the gate (and every later one) through.
    fn open_gate(&mut self) {
        std::fs::write(&self.go, b"").unwrap();
        self.gate.open();
    }

    /// Shims waiting at the gate now.
    fn at_gate(&self) -> usize {
        // Each has a file named by its pid, which one killed there leaves (a wrapper runs its
        // rustc again when the daemon doesn't watch it).
        (std::fs::read_dir(&self.at_gate).unwrap().flatten())
            .filter_map(|e| e.file_name().to_str()?.parse().ok())
            .filter(|&p| mmrc::daemon::procwatch::start_time(p).is_some())
            .count()
    }

    /// A daemon restarted on exit (like launchd's KeepAlive) running `bin`, with `cores` from
    /// `<dir>/config.toml` and `env`.
    fn supervised(&self, bin: &Path, env: &[(&str, &str)]) -> Supervised {
        let config = self.dir.join("config.toml").display().to_string();
        let mut all = vec![("MMRC_CONFIG", config.as_str())];
        all.extend_from_slice(env);
        let d = Supervised::start(bin, &self.dir, &all);
        // Listening once it has written its pid (a daemon of another protocol answers no
        // `status`).
        let pid_file = self.dir.join("daemon.pid");
        wait_for("the daemon", || {
            let pid = std::fs::read_to_string(&pid_file).unwrap_or_default();
            d.pid().is_some_and(|p| pid.trim() == p.to_string())
        });
        d
    }

    /// What a wrapper needs in its environment for a daemon that has gone to come back: nothing
    /// on Unix, whose service manager starts it again; on Windows a (stand-in) Task Scheduler
    /// for the wrapper to ask.
    fn on_demand(&self) -> Vec<(&'static str, String)> {
        if cfg!(unix) {
            return Vec::new();
        }
        let of = |p: PathBuf| p.to_str().unwrap().to_string();
        vec![
            ("MMRC_AUTOSTART", "1".into()),
            ("MMRC_TEST_LAUNCHCTL", of(fake_launchctl(&self.root))),
            ("MMRC_CONFIG", of(self.dir.join("config.toml"))),
        ]
    }

    /// The daemon's counters (`mmrc stats`).
    fn stats(&self) -> serde_json::Value {
        live_stats(&self.dir)
    }

    /// The wrapper events so far (`<dir>/wrapper-events`).
    fn tally(&self) -> mmrc::wrapper::events::WrapperTally {
        mmrc::wrapper::events::tally(&self.dir, std::time::UNIX_EPOCH)
    }

    /// Compiles that went through the cap for `reason`.
    fn fallbacks(&self, reason: &str) -> u64 {
        self.tally().reasons.get(reason).copied().unwrap_or(0)
    }

    /// Start wrapper `i`: `mmrc <shim> ...` compiling its own one-file crate `c<i>`.
    fn wrapper(&self, i: usize, env: &[(&str, &str)]) -> mmrc::spawn::LongChild {
        use mmrc::spawn::{Io, spawn_long_lived};
        let spec = self.wrapper_spec(i, env);
        let err = std::fs::File::create(self.root.join("logs").join(format!("c{i}.err"))).unwrap();
        let o = err.try_clone().unwrap();
        spawn_long_lived(
            &spec,
            [Io::Null, Io::Fd(o.into()), Io::Fd(err.into())],
            &[],
            false,
        )
        .unwrap()
    }

    /// What [`Bench::wrapper`] runs for wrapper `i`.
    fn wrapper_spec(&self, i: usize, env: &[(&str, &str)]) -> mmrc::spawn::Spec {
        use mmrc::spawn::Spec;
        let name = format!("c{i}");
        let src = self.root.join("crates").join(format!("{name}.rs"));
        if !src.exists() {
            std::fs::write(&src, format!("pub fn f{i}() -> u32 {{ {i} }}\n")).unwrap();
        }
        let out = self.root.join("out").join(&name);
        std::fs::create_dir_all(&out).unwrap();
        let mut whole = scrubbed_env();
        set_env(&mut whole, "MMRC_DIR", &self.dir);
        set_env(&mut whole, "HOME", &self.dir);
        set_env(&mut whole, "MMRC_AUTOSTART", "0");
        for (k, v) in env {
            set_env(&mut whole, k, v);
        }
        let args: Vec<String> = [
            self.shim.to_str().unwrap(),
            "--crate-name",
            &name,
            "--edition=2021",
            "--crate-type",
            "lib",
            "--emit=dep-info,metadata,link",
            src.to_str().unwrap(),
            "--out-dir",
            out.to_str().unwrap(),
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        Spec {
            program: PathBuf::from(BIN),
            args: args.into_iter().map(Into::into).collect(),
            env: whole,
            cwd: Some(self.root.join("crates")),
        }
    }

    /// A stand-in for one cargo: a program (`common/fake_cargo.rs`) that starts each wrapper
    /// [`FakeCargo::start`] asks for as its own child (so the wrappers' parent, their
    /// `cargo_pid`, is this program).
    fn cargo(&self) -> FakeCargo {
        use mmrc::spawn::{Io, Spec, spawn_long_lived};
        let program = self
            .root
            .join("shim")
            .join(mmrc::sys::fs::exe_name("fake-cargo"));
        if !program.exists() {
            common::program::place(include_str!("common/fake_cargo.rs"), &program);
        }
        let spec = Spec {
            program,
            args: Vec::new(),
            env: self.wrapper_spec(0, &[]).env,
            cwd: Some(self.root.join("crates")),
        };
        let child = spawn_long_lived(&spec, [Io::Pipe, Io::Pipe, Io::Inherit], &[], false).unwrap();
        FakeCargo {
            child,
            pids: Vec::new(),
        }
    }

    /// The shim's log: (crate, managed, start ms, end ms) per compile.
    fn runs(&self) -> Vec<(String, bool, u64, u64)> {
        std::fs::read_to_string(&self.log)
            .unwrap_or_default()
            .lines()
            .map(|l| {
                let w: Vec<&str> = l.split_whitespace().collect();
                (
                    w[0].to_string(),
                    w[1] == "managed",
                    w[2].parse().unwrap(),
                    w[3].parse().unwrap(),
                )
            })
            .collect()
    }

    /// The most unmanaged compiles running at once, from the log's start and end times.
    fn max_unmanaged(&self) -> usize {
        let mut ev: Vec<(u64, i32)> = Vec::new();
        for (_, managed, s, e) in self.runs() {
            if !managed {
                ev.push((s, 1));
                ev.push((e, -1));
            }
        }
        // Ends before starts at the same instant.
        ev.sort();
        let (mut now, mut max) = (0i32, 0i32);
        for (_, d) in ev {
            now += d;
            max = max.max(now);
        }
        max as usize
    }

    /// Start a wrapper compiling crate `x`: every such wrapper compiles the same unit. Its
    /// stdout goes to `logs/x<tag>.err`, its stderr there too or into `err`.
    fn unit_x(&self, tag: &str, err: Option<std::fs::File>) -> mmrc::spawn::LongChild {
        use mmrc::spawn::{Io, spawn_long_lived};
        let mut spec = self.wrapper_spec(1, &[]);
        let src = self.root.join("crates/x.rs");
        // Written once: rewritten for each wrapper, an earlier request could hash it truncated
        // (its key is the source's content) and lead a flight of its own (seen under load).
        let body = "pub fn x() -> u32 { 1 }\n";
        if std::fs::read_to_string(&src).ok().as_deref() != Some(body) {
            std::fs::write(&src, body).unwrap();
        }
        let out = self.root.join("out/x");
        std::fs::create_dir_all(&out).unwrap();
        for a in spec.args.iter_mut() {
            let s = a.to_string_lossy().into_owned();
            *a = if s == "c1" {
                "x".into()
            } else if Path::new(&s).ends_with("crates/c1.rs") {
                src.clone().into()
            } else if Path::new(&s).ends_with("out/c1") {
                out.clone().into()
            } else {
                s.into()
            };
        }
        let log =
            std::fs::File::create(self.root.join("logs").join(format!("x{tag}.err"))).unwrap();
        let o = log.try_clone().unwrap();
        let e = err.unwrap_or(log);
        spawn_long_lived(
            &spec,
            [Io::Null, Io::Fd(o.into()), Io::Fd(e.into())],
            &[],
            false,
        )
        .unwrap()
    }

    /// Store entries under this mmrc's directory, in every store.
    fn store_entries(&self) -> usize {
        fn count(p: &Path, under: bool) -> usize {
            let Ok(rd) = std::fs::read_dir(p) else {
                return 0;
            };
            rd.flatten()
                .map(|e| {
                    let entries = under || e.file_name() == "entries";
                    match e.file_type() {
                        Ok(t) if t.is_dir() => count(&e.path(), entries),
                        Ok(_) if under => 1,
                        _ => 0,
                    }
                })
                .sum()
        }
        count(&self.dir, false)
    }

    fn stderr_of(&self, i: usize) -> String {
        std::fs::read_to_string(self.root.join("logs").join(format!("c{i}.err")))
            .unwrap_or_default()
    }
}

/// Every process a test started under the Bench's root (wrappers, shims and their sleeps,
/// fake cargos: each names the root in its argv) is killed when the Bench goes, pass or fail.
impl Drop for Bench {
    fn drop(&mut self) {
        common::procs::kill_matching(self.root.to_str().unwrap());
    }
}

/// See [`Bench::cargo`].
struct FakeCargo {
    child: mmrc::spawn::LongChild,
    /// The wrappers started, in order.
    pids: Vec<Pid>,
}

impl FakeCargo {
    /// Start wrapper `i` of `b` as this cargo's child; its pid.
    fn start(&mut self, b: &Bench, i: usize) -> Pid {
        self.start_with(b, i, &[])
    }

    /// [`FakeCargo::start`] with `env` set for that wrapper.
    fn start_with(&mut self, b: &Bench, i: usize, env: &[(&str, &str)]) -> Pid {
        use std::io::{BufRead, Write};
        let spec = b.wrapper_spec(i, &[]);
        let log = b.root.join("logs").join(format!("c{i}.err"));
        let mut line = vec![log.to_str().unwrap().to_string()];
        line.extend(env.iter().map(|(k, v)| format!("env:{k}={v}")));
        line.push(spec.program.to_str().unwrap().to_string());
        line.extend(spec.args.iter().map(|a| a.to_str().unwrap().to_string()));
        let stdin = self.child.stdin.as_mut().unwrap();
        stdin
            .write_all(format!("{}\n", line.join("\t")).as_bytes())
            .unwrap();
        stdin.flush().unwrap();
        let mut pid = String::new();
        std::io::BufReader::new(self.child.stdout.as_mut().unwrap())
            .read_line(&mut pid)
            .unwrap();
        let pid = pid.trim().parse().unwrap();
        self.pids.push(pid);
        pid
    }
}

/// The real rustc of the toolchain the tests run with.
fn real_rustc() -> PathBuf {
    let o = std::process::Command::new("rustc")
        .args(["--print", "sysroot"])
        .output()
        .unwrap();
    assert!(o.status.success());
    Path::new(String::from_utf8_lossy(&o.stdout).trim())
        .join("bin")
        .join(mmrc::sys::fs::exe_name("rustc"))
}

/// The bench's shim compiles, logs whole millisecond timestamps, and tells a compile on a
/// jobserver of the daemon's from one on another or none; its waits are as long as asked.
#[test]
fn the_shim_tells_managed_compiles() {
    let b = Bench::new(1, false);
    let src = b.root.join("crates/c0.rs");
    std::fs::write(&src, "pub fn f() {}\n").unwrap();
    let compile = |flags: Option<&str>| {
        let mut c = std::process::Command::new(&b.shim);
        c.args(["--crate-name", "c0", "--crate-type", "lib"])
            .args(["--edition", "2021"])
            .arg(&src)
            .arg("--out-dir")
            .arg(b.root.join("out"))
            .env_remove("CARGO_MAKEFLAGS");
        if let Some(f) = flags {
            c.env("CARGO_MAKEFLAGS", f);
        }
        let t = Instant::now();
        let o = c.output().unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        let (_, managed, start, end) = b.runs().last().unwrap().clone();
        assert!(start <= end, "{start} {end}");
        (managed, t.elapsed())
    };
    let (managed, took) = compile(None);
    assert!(!managed && took >= Duration::from_secs(2), "{took:?}");
    let ours = b.dir.join("jobserver-1-1.fifo");
    let ours = if cfg!(windows) {
        std::fs::write(&ours, "Global\\mmrc-js-0").unwrap();
        "Global\\mmrc-js-0".to_string()
    } else {
        format!("fifo:{}", ours.display())
    };
    let other = if cfg!(windows) {
        "__rust_jobserver_semaphore_1".to_string()
    } else {
        format!("fifo:{}", b.root.join("jobserver-1-1.fifo").display())
    };
    let auth = |a: &str| format!("-j --jobserver-fds=3,4 --jobserver-auth={a}");
    assert!(compile(Some(&auth(&ours))).0);
    assert!(!compile(Some(&auth(&other))).0);

    let done = b.root.join("spun");
    b.write_shim_with(&[
        step("name=c0", "sleep", 0.3),
        step("name=c0", "spin-child", 0.3),
        step("name=c0", "touch", done.display()),
        step("name=c1", "exit", 7),
    ]);
    let t = Instant::now();
    compile(Some(&auth(&ours)));
    assert!(done.exists() && t.elapsed() >= Duration::from_millis(600));
}

/// Every wrapper process started; any still running when dropped (a failed test) is killed.
struct Wrappers(Vec<mmrc::spawn::LongChild>);

impl Wrappers {
    /// Wait for all of them (at most `PATIENCE`); their exit codes, in start order.
    #[track_caller]
    fn wait(&mut self) -> Vec<i32> {
        self.wait_within(PATIENCE)
    }

    /// [`Wrappers::wait`], at most `limit`.
    #[track_caller]
    fn wait_within(&mut self, limit: Duration) -> Vec<i32> {
        let deadline = Instant::now() + limit;
        let mut codes = Vec::new();
        for c in &mut self.0 {
            loop {
                if let Some(st) = c.try_wait().unwrap() {
                    codes.push(st.code().unwrap_or(-1));
                    break;
                }
                assert!(Instant::now() < deadline, "wrapper {} never exited", c.pid);
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        codes
    }
}

impl Drop for Wrappers {
    fn drop(&mut self) {
        for c in &mut self.0 {
            if c.try_wait().ok().flatten().is_none() {
                resume(c.pid);
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    }
}

/// Wait (at most `DAEMON_PATIENCE`) until `f` holds.
#[track_caller]
fn wait_for(what: &str, f: impl Fn() -> bool) {
    let deadline = Instant::now() + DAEMON_PATIENCE;
    while !f() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Requests queued for a slot (`status`'s `waiting`).
fn waiting(dir: &Path) -> u64 {
    status_json(dir).map_or(0, |s| s["waiting"].as_u64().unwrap_or(0))
}

/// SIGTERM with 200 compiles queued (cores = 2), under a daemon restarted on exit like
/// launchd's KeepAlive (on Windows started again as the wrappers ask for it): the daemon
/// drains: the queued requests are handed back and reach the restarted daemon.
#[test]
fn sigterm_with_200_queued_never_stampedes() {
    let _one = alone();
    let mut b = Bench::new(2, true);
    let daemon = b.supervised(Path::new(BIN), &[]);
    let old = daemon.pid().unwrap();
    if cfg!(windows) {
        daemon.no_restart();
    }
    let on_demand = b.on_demand();
    let env: Vec<(&str, &str)> = on_demand.iter().map(|(k, v)| (*k, &**v)).collect();
    let mut w = Wrappers((0..200).map(|i| b.wrapper(i, &env)).collect());
    wait_for("2 compiling and 190 waiting", || {
        b.at_gate() == 2 && waiting(&b.dir) >= 190
    });
    assert!(daemon.terminate());
    b.open_gate();
    let codes = w.wait();
    let failed: Vec<usize> = (0..codes.len()).filter(|&i| codes[i] != 0).collect();
    assert!(
        failed.is_empty(),
        "{} failed; first: {}",
        failed.len(),
        b.stderr_of(failed[0])
    );
    let runs = b.runs();
    assert_eq!(runs.len(), 200, "one compile each");
    let unmanaged = b.max_unmanaged();
    assert!(
        unmanaged <= 2,
        "{unmanaged} unmanaged at once; {} of 200 unmanaged",
        runs.iter().filter(|r| !r.1).count()
    );
    assert!(
        daemon_pid(&b.dir).is_some_and(|p| p != old),
        "the daemon was not restarted"
    );
    let stats = b.stats();
    assert!(stats["requests"].as_u64().unwrap() >= 150, "{stats}");
    assert!(stats["reconnects"].as_u64().unwrap() >= 150, "{stats}");
    assert!(
        stats["wrapper_fallbacks"].as_u64().unwrap() <= 10,
        "{stats}"
    );
    drop(daemon);
}

/// The daemon stopped (SIGSTOP) past the wrappers' daemon timeout with 300 compiles queued
/// (cores = 2), then resumed. The wrappers that time out probe the daemon, find it
/// unresponsive and reconnect until it answers. The clocks run 4x fast, their ratios kept:
/// heartbeat 1 s (4 s), wrapper timeout 7.5 s (30 s), probe 0.5 s (2 s);
/// the stop, 10 s, still outlasts a wrapper's timeout plus its probe.
#[test]
fn stall_36s_with_300_queued_never_stampedes() {
    let _one = alone();
    let mut b = Bench::new(2, true);
    let daemon = b.supervised(Path::new(BIN), &[("MMRC_TEST_HEARTBEAT_MS", "1000")]);
    let fast = [
        ("MMRC_DAEMON_TIMEOUT_MS", "7500"),
        ("MMRC_TEST_PROBE_MS", "500"),
    ];
    let mut w = Wrappers((0..300).map(|i| b.wrapper(i, &fast)).collect());
    wait_for("2 compiling and 290 waiting", || {
        b.at_gate() == 2 && waiting(&b.dir) >= 290
    });
    assert!(daemon.pause());
    let breaker = b.dir.join("daemon.unresponsive");
    let stopped = Instant::now();
    let mut breaker_seen = false;
    while stopped.elapsed() < Duration::from_secs(10) {
        breaker_seen |= breaker.exists();
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(daemon.resume());
    b.open_gate();
    std::thread::sleep(Duration::from_secs(1));
    w.0.push(b.wrapper(300, &fast));
    let codes = w.wait();
    breaker_seen |= breaker.exists();
    assert!(codes.iter().all(|&c| c == 0), "{codes:?}");
    let runs = b.runs();
    let unmanaged = b.max_unmanaged();
    assert!(
        unmanaged <= 2,
        "{unmanaged} unmanaged at once; {} of 301 unmanaged",
        runs.iter().filter(|r| !r.1).count()
    );
    assert!(!breaker_seen, "a breaker file appeared");
    let late_run = runs
        .iter()
        .find(|r| r.0 == "c300")
        .expect("the late compile ran");
    assert!(
        late_run.1,
        "the compile started after SIGCONT ran unmanaged"
    );
    drop(daemon);
}

/// The supervisor keeps a stopped daemon as its running one: macOS's `waitid` reports a stop
/// under `WEXITED`, and a supervisor that took it for an exit cleared the pid, so SIGCONT was
/// never sent and dropping it waited forever (the stall and SIGSTOP tests hung on that).
#[test]
fn stopped_daemon_stays_supervised() {
    let b = Bench::new(1, false);
    let daemon = b.supervised(Path::new(BIN), &[]);
    let pid = daemon.pid().unwrap();
    assert!(daemon.pause());
    // The supervisor's wait would return at once if it took the stop for an exit.
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(daemon.pid(), Some(pid), "the stopped daemon taken for gone");
    assert!(daemon.resume());
    assert_eq!(daemon.starts(), 1);
    drop(daemon);
}

/// 2000 connects at once. macOS clamps the backlog to `kern.ipc.somaxconn` (128) and
/// refuses the rest at once. `reach` retries a
/// refused connect while a daemon is expected, and the accept thread keeps up.
#[test]
fn burst_2000_connects_all_served() {
    use mmrc::config::Paths;
    use mmrc::protocol::{ClientMsg, Control, ControlReply, ServerMsg, read_frame, write_frame};
    use mmrc::wrapper::{Reach, reach};
    use std::sync::atomic::{AtomicUsize, Ordering};
    let _one = alone();
    let b = Bench::new(2, false);
    let d = start_daemon(&b.dir);
    wait_for("the daemon", || status_json(&b.dir).is_some());
    let paths = Paths {
        dir: b.dir.clone(),
        socket: d.socket(),
        config_file: b.dir.join("config.toml"),
    };
    let served = std::sync::Arc::new(AtomicUsize::new(0));
    let down = std::sync::Arc::new(AtomicUsize::new(0));
    let started = Instant::now();
    let threads: Vec<_> = (0..2000)
        .map(|_| {
            let (paths, served, down) = (paths.clone(), served.clone(), down.clone());
            std::thread::Builder::new()
                .stack_size(256 * 1024)
                .spawn(move || {
                    let mut s = match reach(&paths, Duration::from_secs(60), &|_| {}) {
                        Reach::Connected(s) => s,
                        _ => {
                            down.fetch_add(1, Ordering::SeqCst);
                            return;
                        }
                    };
                    s.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
                    write_frame(&mut s, &ClientMsg::Control(Control::Ping)).unwrap();
                    if matches!(
                        read_frame::<_, ServerMsg>(&mut s),
                        Ok(ServerMsg::Control(ControlReply::Pong))
                    ) {
                        served.fetch_add(1, Ordering::SeqCst);
                    }
                })
                .unwrap()
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }
    assert_eq!(
        (served.load(Ordering::SeqCst), down.load(Ordering::SeqCst)),
        (2000, 0)
    );
    assert!(
        started.elapsed() < Duration::from_secs(60),
        "{:?}",
        started.elapsed()
    );
    // No compile ran: nothing unmanaged.
    assert_eq!(b.max_unmanaged(), 0);
}

/// One request's handler stuck (a test pause) is that request's problem only. The
/// watchdog gives up on it after the stall (2 s here): its wrapper gets `GiveUp(Stalled)` and
/// runs through the cap. 20 other compiles meanwhile are all managed.
#[test]
fn one_stalled_request_never_trips_others() {
    let _one = heavy();
    let b = Bench::new(4, false);
    let daemon = b.supervised(
        Path::new(BIN),
        &[
            ("MMRC_TEST_STALL_MS", "2000"),
            ("MMRC_TEST_PAUSE_CRATE", "c0"),
        ],
    );
    // Warm the daemon first: probing and hashing a cold toolchain alone can take 2 s on a
    // loaded machine (and the watchdog rightly gives up on that request). Once one compile is
    // managed, no step of a request comes near the stall.
    let warm = (100..105)
        .find(|&i| {
            assert_eq!(Wrappers(vec![b.wrapper(i, &[])]).wait(), [0]);
            b.runs().last().is_some_and(|r| r.1)
        })
        .expect("no compile was managed");
    let (runs_before, stalled_before) = (b.runs().len(), b.fallbacks("handler_stalled"));
    let mut w = Wrappers(vec![b.wrapper(0, &[])]);
    w.0.extend((1..=20).map(|i| b.wrapper(i, &[])));
    let codes = w.wait();
    assert!(
        codes.iter().all(|&c| c == 0),
        "{codes:?}: {}",
        b.stderr_of(0)
    );
    let runs = b.runs()[runs_before..].to_vec();
    assert_eq!(runs.len(), 21, "one compile each");
    for r in &runs {
        let i: usize = r.0[1..].parse().unwrap();
        assert_eq!(r.1, i != 0, "{r:?}: {:?}: {}", b.tally(), b.stderr_of(i));
    }
    assert_eq!(
        b.fallbacks("handler_stalled") - stalled_before,
        1,
        "{:?} (warmed up by c{warm})",
        b.tally()
    );
    assert_eq!(b.max_unmanaged(), 1);
    drop(daemon);
}

/// A wrapper stopped (SIGSTOP) while queued, past its own daemon timeout and the daemon's
/// stopped-for, holds at most its own slot: 10 other queued compiles are all managed and all
/// finish meanwhile, and it finishes managed once resumed. It was stopped 40 s against the 30 s
/// timeout and 10 s stopped-for; now the clocks are short and their ratios kept: heartbeat 1 s
/// (4 s), its timeout 6 s, stopped-for 2.5 s, and it stays stopped at least 8 s.
#[test]
fn stopped_wrapper_never_trips_others() {
    let _one = heavy();
    let mut b = Bench::new(2, true);
    let daemon = b.supervised(
        Path::new(BIN),
        &[
            ("MMRC_TEST_HEARTBEAT_MS", "1000"),
            ("MMRC_TEST_STOPPED_FOR_MS", "2500"),
        ],
    );
    let mut w = Wrappers((0..2).map(|i| b.wrapper(i, &[])).collect());
    wait_for("2 compiling", || b.at_gate() == 2);
    let stopped = b.wrapper(2, &[("MMRC_DAEMON_TIMEOUT_MS", "6000")]);
    let stopped_pid = stopped.pid;
    wait_for("1 waiting", || waiting(&b.dir) == 1);
    assert!(pause(stopped_pid));
    let stopped_at = Instant::now();
    let mut others = Wrappers((3..13).map(|i| b.wrapper(i, &[])).collect());
    wait_for("11 waiting", || waiting(&b.dir) == 11);
    let since = Instant::now();
    b.open_gate();
    let codes = others.wait();
    assert!(codes.iter().all(|&c| c == 0), "{codes:?}");
    assert!(
        since.elapsed() < Duration::from_secs(40),
        "the others waited for the stopped wrapper"
    );
    assert_eq!(w.wait(), [0, 0]);
    // Its 8 s are up: it finishes too.
    if let Some(left) = Duration::from_secs(8).checked_sub(stopped_at.elapsed()) {
        std::thread::sleep(left);
    }
    resume(stopped_pid);
    w.0.push(stopped);
    assert_eq!(w.wait(), [0, 0, 0]);
    let runs = b.runs();
    assert_eq!(runs.len(), 13, "one compile each");
    assert!(runs.iter().all(|r| r.1), "{runs:?}");
    assert_eq!(b.max_unmanaged(), 0);
    drop(daemon);
}

/// As many queued wrappers of one build stopped (ctrl-Z) as there are slots: the slots they are
/// admitted to go back to the pool, so other builds compile meanwhile; resumed, they finish.
#[test]
fn stopped_queued_wrappers_never_take_the_pool() {
    let _one = heavy();
    let mut b = Bench::new(2, true);
    let daemon = b.supervised(
        Path::new(BIN),
        &[
            ("MMRC_TEST_LIVENESS_MS", "200"),
            ("MMRC_TEST_STOPPED_FOR_MS", "500"),
        ],
    );
    let mut w = Wrappers((0..2).map(|i| b.wrapper(i, &[])).collect());
    wait_for("2 compiling", || b.at_gate() == 2);
    let stopped: Vec<_> = (2..5).map(|i| b.wrapper(i, &[])).collect();
    wait_for("3 waiting", || waiting(&b.dir) == 3);
    for s in &stopped {
        assert!(pause(s.pid));
    }
    b.open_gate();
    assert_eq!(w.wait(), [0, 0]);
    let mut others = Wrappers((5..8).map(|i| b.wrapper(i, &[])).collect());
    wait_for("the others past the stopped", || b.runs().len() == 5);
    assert_eq!(others.wait(), [0, 0, 0]);
    let runs = b.runs();
    assert_eq!(runs.len(), 5, "the stopped ones ran nothing");
    assert!(runs.iter().all(|r| r.1), "{runs:?}");
    for s in &stopped {
        resume(s.pid);
    }
    w.0.extend(stopped);
    assert!(w.wait().iter().all(|&c| c == 0));
    assert_eq!(b.max_unmanaged(), 0);
    drop(daemon);
}

/// A service is installed but its daemon is dead and stays dead (on Windows, Task Scheduler
/// starts nothing when asked): wrappers wait for it for the
/// reconnect budget (3 s here), then run through the cap: never more than `cap` (2, the
/// daemon's cores) at once.
#[test]
fn dead_daemon_with_service_waits_then_caps() {
    let _one = heavy();
    let b = Bench::new(2, false);
    let daemon = b.supervised(Path::new(BIN), &[]);
    // The daemon wrote the cap: its cores.
    assert_eq!(
        std::fs::read_to_string(b.dir.join("fallback/cap"))
            .unwrap()
            .trim(),
        "2"
    );
    daemon.no_restart();
    assert!(daemon.kill());
    wait_for("the daemon gone", || daemon.pid().is_none());
    let started = Instant::now();
    let on_demand = b.on_demand();
    if cfg!(windows) {
        std::fs::write(b.root.join("launchctl.noop"), b"").unwrap();
    }
    let mut budget = vec![("MMRC_TEST_RECONNECT_BUDGET_MS", "3000")];
    budget.extend(on_demand.iter().map(|(k, v)| (*k, &**v)));
    let mut w = Wrappers((0..8).map(|i| b.wrapper(i, &budget)).collect());
    let codes = w.wait();
    assert!(
        codes.iter().all(|&c| c == 0),
        "{codes:?}: {}",
        b.stderr_of(0)
    );
    assert!(started.elapsed() >= Duration::from_secs(3));
    let runs = b.runs();
    assert_eq!(runs.len(), 8);
    assert!(runs.iter().all(|r| !r.1), "{runs:?}");
    assert_eq!(b.max_unmanaged(), 2, "{runs:?}");
    let reason = if cfg!(windows) {
        "start_failed"
    } else {
        "reconnect_budget"
    };
    assert_eq!(b.fallbacks(reason), 8, "{:?}", b.tally());
    drop(daemon);
}

/// Upgrades: a daemon of an older protocol is being replaced, so the wrapper retries until the
/// current one answers, and the compile is managed. A newer daemon can't serve this wrapper:
/// `VersionMismatch`, at once.
#[test]
fn older_daemon_waits_newer_daemon_caps() {
    use mmrc::protocol::PROTOCOL_VERSION;
    let _one = heavy();
    let b = Bench::new(2, false);
    let older = (PROTOCOL_VERSION - 1).to_string();
    let daemon = b.supervised(Path::new(BIN), &[("MMRC_TEST_PROTOCOL", &older)]);
    let mut w = Wrappers(vec![b.wrapper(0, &[])]);
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(
        w.0[0].try_wait().unwrap(),
        None,
        "did not wait for the newer daemon"
    );
    // The upgrade: the old daemon goes, the current one comes.
    drop(daemon);
    let daemon = b.supervised(Path::new(BIN), &[]);
    assert_eq!(w.wait(), [0]);
    let runs = b.runs();
    assert_eq!(runs.len(), 1);
    assert!(runs[0].1, "the compile ran unmanaged");
    assert_eq!(b.tally().fallbacks, 0, "{:?}", b.tally());
    drop(daemon);

    let newer = (PROTOCOL_VERSION + 1).to_string();
    let daemon = b.supervised(Path::new(BIN), &[("MMRC_TEST_PROTOCOL", &newer)]);
    let started = Instant::now();
    let mut w = Wrappers(vec![b.wrapper(1, &[])]);
    assert_eq!(w.wait(), [0]);
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(b.fallbacks("version_mismatch"), 1, "{:?}", b.tally());
    assert_eq!(b.max_unmanaged(), 1);
    drop(daemon);
}

/// After an upgrade: a wrapper still running the old binary (another wire) is refused, runs
/// the installed mmrc again (the daemon's build) once, and that one is served: the compile is
/// managed, nothing goes through the cap, and the daemon refused one hello.
#[test]
fn old_wrapper_served_by_installed_binary() {
    let _one = heavy();
    let b = Bench::new(2, false);
    let daemon = b.supervised(Path::new(BIN), &[]);
    let mut w = Wrappers(vec![b.wrapper(0, &[("MMRC_TEST_OLD_WIRE", "1")])]);
    assert_eq!(w.wait(), [0]);
    let runs = b.runs();
    assert_eq!(runs.len(), 1);
    assert!(runs[0].1, "the compile ran unmanaged");
    assert_eq!(b.tally().fallbacks, 0, "{:?}", b.tally());
    assert_eq!(n(&b.stats(), "version_mismatch"), 1);
    assert_eq!(n(&b.stats(), "requests"), 1);
    drop(daemon);
}

/// A daemon the installed binary can't talk to either (another protocol): the old wrapper is
/// not run again (no loop); its compile goes through the cap once.
#[test]
fn old_wrapper_not_run_again_for_unfit_daemon() {
    use mmrc::protocol::PROTOCOL_VERSION;
    let _one = heavy();
    let b = Bench::new(2, false);
    let newer = (PROTOCOL_VERSION + 1).to_string();
    let daemon = b.supervised(Path::new(BIN), &[("MMRC_TEST_PROTOCOL", &newer)]);
    let mut w = Wrappers(vec![b.wrapper(0, &[("MMRC_TEST_OLD_WIRE", "1")])]);
    assert_eq!(w.wait(), [0]);
    assert_eq!(b.fallbacks("version_mismatch"), 1, "{:?}", b.tally());
    assert_eq!(b.runs().len(), 1);
    drop(daemon);
}

/// The FIFO of `<dir>/jobserver-<pid>-*.fifo` of daemon `pid`, if there is one.
fn fifo_of(dir: &Path, pid: Pid) -> Option<PathBuf> {
    std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .find(|p| {
            p.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
                n.starts_with(&format!("jobserver-{pid}-")) && n.ends_with(".fifo")
            })
        })
}

/// A wrapper the old daemon admitted (`RunLocal` received, its rustc not started yet)
/// when the daemon restarts. The restarted daemon keeps the old FIFO for its grace: the
/// compile still runs managed. After the grace (500 ms here) the wrapper never hands rustc a
/// FIFO that is gone: it runs through the cap (`JobserverGone`).
#[test]
fn restarted_daemon_keeps_old_fifo_for_grace() {
    let _one = heavy();
    for grace in [None, Some("500")] {
        let b = Bench::new(2, false);
        let env: Vec<(&str, &str)> = grace
            .map(|g| vec![("MMRC_TEST_DRAIN_MAX_MS", g)])
            .unwrap_or_default();
        let daemon = b.supervised(Path::new(BIN), &env);
        let old = daemon.pid().unwrap();
        let park = b.root.join("park");
        let go = b.root.join("park.go");
        make_go(&go);
        let park_env = [("MMRC_TEST_WRAPPER_PARK", park.to_str().unwrap())];
        let mut w = Wrappers(vec![b.wrapper(0, &park_env)]);
        wait_for("the wrapper parked after RunLocal", || park.exists());
        let fifo = fifo_of(&b.dir, old).expect("the old daemon's FIFO");
        // A crash: the old daemon can't drain.
        assert!(daemon.kill());
        wait_for("the restarted daemon", || {
            daemon.pid().is_some_and(|p| p != old) && status_json(&b.dir).is_some()
        });
        if grace.is_some() {
            wait_for("the old FIFO removed", || !fifo.exists());
        } else {
            assert!(fifo.exists(), "the old FIFO went at once");
        }
        // Unpark.
        drop(open_go(&go));
        assert_eq!(w.wait(), [0], "{}", b.stderr_of(0));
        let runs = b.runs();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].1, grace.is_none(), "{grace:?}: {runs:?}");
        assert!(
            !b.stderr_of(0).contains("failed to connect to jobserver"),
            "{}",
            b.stderr_of(0)
        );
        let gone = u64::from(grace.is_some());
        assert_eq!(b.fallbacks("jobserver_gone"), gone, "{:?}", b.tally());
        assert_eq!(b.max_unmanaged(), gone as usize);
        drop(daemon);
    }
}

/// The daemon's binary is replaced with a leader compiling and 5 compiles queued (cores = 2).
/// The old daemon hands over: the new binary serves at once, the old one hands its 5 queued
/// back to it and keeps compiling its leader. The new daemon leaves the slot the old one's
/// leader holds free (one of the 5 runs, 4 wait), and nothing waits for the old one to exit.
/// The process the supervisor started stays (it keeps the service's place; on Windows, where a
/// service has none, it ends with its drain); nothing runs unmanaged and no compile falls back.
#[test]
fn exe_replaced_daemon_hands_over() {
    let _one = heavy();
    let mut b = Bench::new(2, true);
    let bin = b.root.join("bin").join(mmrc::sys::fs::exe_name("mmrc"));
    std::fs::create_dir_all(bin.parent().unwrap()).unwrap();
    common::program::copy_program(Path::new(BIN), &bin);
    let daemon = b.supervised(&bin, &[]);
    let old = daemon.pid().unwrap();
    if cfg!(windows) {
        daemon.no_restart();
    }
    let mut w = Wrappers(vec![b.wrapper(0, &[])]);
    wait_for("the leader compiling", || b.at_gate() == 1);
    // A second compile holds the other slot, so the next 5 queue.
    w.0.push(b.wrapper(1, &[]));
    wait_for("both slots held", || b.at_gate() == 2);
    w.0.extend((2..=6).map(|i| b.wrapper(i, &[])));
    wait_for("5 waiting", || waiting(&b.dir) == 5);

    replace_binary(&bin);
    // The next connection shows the replacement.
    let _ = status_json(&b.dir);
    wait_for("the new daemon", || answers_after(&b.dir, old));
    // The old daemon's two compiles hold both slots: the new one shows them in use and admits
    // none of the 5 (its pool is at least 1, so one may run).
    wait_for("the 5 handed back and queued in the new daemon", || {
        let running = b.at_gate().saturating_sub(2) as u64;
        waiting(&b.dir) + running == 5
    });
    let status = status_json(&b.dir).unwrap_or_default();
    assert_eq!(status["slots_in_use"].as_u64(), Some(2), "{status}");
    assert!(b.at_gate() <= 3, "{}", b.at_gate());
    assert!(!b.dir.join("drain.until").exists(), "no drain announced");
    assert_eq!(
        daemon.pid(),
        Some(old),
        "the supervised process is still there"
    );
    b.open_gate();
    let codes = w.wait();
    assert!(
        codes.iter().all(|&c| c == 0),
        "{codes:?}: {}",
        b.stderr_of(2)
    );
    assert_eq!(daemon.starts(), 1, "the supervisor started nothing more");
    if cfg!(windows) {
        wait_for("the old daemon gone", || daemon.pid().is_none());
    } else {
        assert_eq!(daemon.pid(), Some(old), "the keeper holds its place");
    }
    let runs = b.runs();
    assert_eq!(runs.len(), 7);
    assert!(runs.iter().all(|r| r.1), "{runs:?}");
    assert_eq!(b.max_unmanaged(), 0);
    let stats = b.stats();
    assert_eq!(stats["requests"], 5, "{stats}");
    assert_eq!(stats["reconnects"], 5, "{stats}");
    assert_eq!(stats["wrapper_fallbacks"], 0, "{stats}");
    // The old daemon's drain ends: its file goes, and the new daemon's pool is whole again.
    wait_for("the old daemon's drain over", || {
        !b.dir.join(format!("handoff.{old}")).exists()
    });
    wait_for("the whole pool", || {
        status_json(&b.dir).is_some_and(|s| s["slots_total"] == 2)
    });
    if cfg!(windows) {
        let new = daemon_pid(&b.dir).unwrap();
        mmrc::sys::terminate(new).unwrap();
        wait_for("the new daemon stopped", || !running(new));
        return;
    }
    // A stop sent to the process the supervisor started reaches the new daemon; once it has
    // exited, so does the keeper, and the supervisor starts a daemon again.
    assert!(daemon.terminate());
    second_daemon(&b.dir, &daemon);
    drop(daemon);
}

/// A compile that takes longer than a drain waits, when the daemon's binary is replaced: the old
/// daemon stays until it ends, its slot counted by the new one, and stores what it made.
#[test]
fn a_replaced_daemon_stays_for_a_compile_longer_than_its_drain() {
    let _one = heavy();
    let mut b = Bench::new(2, true);
    let bin = b.root.join("bin").join(mmrc::sys::fs::exe_name("mmrc"));
    std::fs::create_dir_all(bin.parent().unwrap()).unwrap();
    common::program::copy_program(Path::new(BIN), &bin);
    let daemon = b.supervised(&bin, &[("MMRC_TEST_DRAIN_MAX_MS", "200")]);
    let old = daemon.pid().unwrap();
    if cfg!(windows) {
        daemon.no_restart();
    }
    let mut w = Wrappers(vec![b.wrapper(0, &[])]);
    wait_for("the compile running", || b.at_gate() == 1);
    replace_binary(&bin);
    // The next connection shows the replacement.
    let _ = status_json(&b.dir);
    wait_for("the new daemon", || answers_after(&b.dir, old));
    std::thread::sleep(Duration::from_secs(2));
    let holds = b.dir.join(format!("handoff.{old}"));
    let held = std::fs::read_to_string(&holds).unwrap_or_default();
    assert!(held.starts_with("slots 1\n"), "{held:?}");
    let status = status_json(&b.dir).unwrap_or_default();
    assert_eq!(status["slots_in_use"].as_u64(), Some(1), "{status}");
    b.open_gate();
    assert_eq!(w.wait(), [0], "{}", b.stderr_of(0));
    wait_for("the old daemon's drain over", || !holds.exists());
    let runs = b.runs();
    assert_eq!(runs.len(), 1);
    assert!(runs[0].1, "{runs:?}");
    assert_eq!(b.max_unmanaged(), 0);
    if cfg!(windows) {
        let new = daemon_pid(&b.dir).unwrap();
        mmrc::sys::terminate(new).unwrap();
        wait_for("the new daemon stopped", || !running(new));
        return;
    }
    assert!(daemon.terminate());
    second_daemon(&b.dir, &daemon);
    drop(daemon);
}

/// The new daemon dies while the one it took over from, which started it, still drains: that one
/// ends too and does not hold the service's place or the lock, so the supervisor starts a daemon
/// again. (Seen: none for minutes, until an old one had finished a long compile.)
#[cfg(unix)]
#[test]
fn a_new_daemon_that_dies_is_followed_by_another() {
    let _one = heavy();
    let mut b = Bench::new(2, true);
    let bin = b.root.join("bin").join("mmrc");
    std::fs::create_dir_all(bin.parent().unwrap()).unwrap();
    common::program::copy_program(Path::new(BIN), &bin);
    let daemon = b.supervised(&bin, &[("MMRC_TEST_DRAIN_MAX_MS", "200")]);
    let old = daemon.pid().unwrap();
    let mut w = Wrappers(vec![b.wrapper(0, &[])]);
    wait_for("the compile running", || b.at_gate() == 1);
    replace_binary(&bin);
    let _ = status_json(&b.dir);
    wait_for("the new daemon", || answers_after(&b.dir, old));
    let new = daemon_pid(&b.dir).unwrap();
    std::thread::sleep(Duration::from_secs(1));
    assert!(running(old), "it stays for its compile");
    // SAFETY: kill reads no memory.
    assert_eq!(unsafe { libc::kill(new, libc::SIGKILL) }, 0);
    second_daemon(&b.dir, &daemon);
    b.open_gate();
    w.wait();
    drop(daemon);
}

/// A binary that can't start put in the daemon's place: the old daemon drains as on a stop. Its
/// compiles finish where they run, its queued one goes to the next daemon, nothing runs
/// unmanaged, and `daemon.pid`, which the failed one had written, names the old daemon again.
#[cfg(unix)]
#[test]
fn a_new_binary_that_does_not_start_leaves_the_old_daemon_draining() {
    use std::os::unix::fs::PermissionsExt;
    let _one = heavy();
    let mut b = Bench::new(2, true);
    let bin = b.root.join("bin").join("mmrc");
    std::fs::create_dir_all(bin.parent().unwrap()).unwrap();
    common::program::copy_program(Path::new(BIN), &bin);
    let daemon = b.supervised(&bin, &[]);
    let old = daemon.pid().unwrap();
    let mut w = Wrappers((0..2).map(|i| b.wrapper(i, &[])).collect());
    wait_for("both slots held", || b.at_gate() == 2);
    w.0.push(b.wrapper(2, &[]));
    wait_for("one waiting", || waiting(&b.dir) == 1);

    let ran = b.root.join("bad-ran");
    let bad = bin.with_file_name("mmrc.bad");
    let text = format!(
        "#!/bin/sh\necho $$ > \"$MMRC_DIR/daemon.pid\"\ntouch '{}'\nexit 1\n",
        ran.display()
    );
    std::fs::write(&bad, text).unwrap();
    std::fs::set_permissions(&bad, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::rename(&bad, &bin).unwrap();
    // The next connection shows the replacement.
    let _ = status_json(&b.dir);
    wait_for("the bad binary tried", || ran.exists());
    wait_for("the old daemon draining", || {
        b.dir.join("drain.until").exists()
    });
    assert_eq!(daemon.pid(), Some(old), "it drains");
    assert_eq!(daemon_pid(&b.dir), Some(old), "daemon.pid names it");
    // What the supervisor starts next.
    replace_binary(&bin);
    b.open_gate();
    let codes = w.wait();
    assert_eq!(codes, [0, 0, 0], "{}", b.stderr_of(2));
    let runs = b.runs();
    assert_eq!(runs.len(), 3, "{runs:?}");
    assert!(runs.iter().all(|r| r.1), "{runs:?}");
    assert_eq!(b.max_unmanaged(), 0);
    second_daemon(&b.dir, &daemon);
    drop(daemon);
}

/// Put a new copy of mmrc in the place of `bin`, which a daemon runs from: renamed over it on
/// Unix; on Windows, which keeps a running program's file, the old one renamed aside first.
fn replace_binary(bin: &Path) {
    let fresh = bin.with_file_name("mmrc.new");
    common::program::copy_program(Path::new(BIN), &fresh);
    if cfg!(windows) {
        std::fs::rename(bin, bin.with_file_name("mmrc.old")).unwrap();
    }
    std::fs::rename(&fresh, bin).unwrap();
}

/// The pid in `<dir>/daemon.pid`.
fn daemon_pid(dir: &Path) -> Option<Pid> {
    std::fs::read_to_string(dir.join("daemon.pid"))
        .ok()
        .and_then(|t| t.trim().parse().ok())
}

/// Another daemon than `old` answers in `dir`. It names itself in `daemon.pid` before it does:
/// until then what is asked still reaches the old one, with what waits there.
fn answers_after(dir: &Path, old: Pid) -> bool {
    status_json(dir).is_some_and(|s| s["pid"].as_u64() != Some(old as u64))
}

/// Wait until the supervisor's second daemon runs and has written its pid. (That may be one an
/// earlier daemon had: Windows gives a pid out again at once.)
fn second_daemon(dir: &Path, daemon: &Supervised) {
    let state = || (daemon.starts(), daemon.pid(), daemon_pid(dir));
    let deadline = Instant::now() + DAEMON_PATIENCE;
    loop {
        match state() {
            (2, Some(p), Some(q)) if p == q => return,
            s => assert!(
                Instant::now() < deadline,
                "no second daemon: starts, its pid, the pid file's: {s:?}"
            ),
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Whether process `pid` is running (a zombie counts as gone).
fn running(pid: Pid) -> bool {
    if cfg!(windows) {
        return mmrc::sys::alive(pid);
    }
    std::process::Command::new("ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .output()
        .is_ok_and(|o| {
            let stat = String::from_utf8_lossy(&o.stdout);
            let stat = stat.trim();
            !stat.is_empty() && !stat.starts_with('Z')
        })
}

/// A stop sent to the daemon while it hands over (its successor started, not yet accepting)
/// reaches the successor once it accepts: the successor stops too, the chain ends, and the
/// supervisor starts a daemon again. (On Windows, where the old daemon keeps no place for the
/// new one, it would start daemons that find the new one still there and end, any number of
/// them: the next is started here, once both are gone.)
#[test]
fn a_stop_during_the_handoff_reaches_the_new_daemon() {
    let _one = heavy();
    let b = Bench::new(2, false);
    let bin = b.root.join("bin").join(mmrc::sys::fs::exe_name("mmrc"));
    std::fs::create_dir_all(bin.parent().unwrap()).unwrap();
    common::program::copy_program(Path::new(BIN), &bin);
    let gate = b.root.join("ready.go");
    let daemon = b.supervised(&bin, &[("MMRC_TEST_READY_GATE", gate.to_str().unwrap())]);
    let old = daemon.pid().unwrap();
    replace_binary(&bin);
    let _ = status_json(&b.dir);
    wait_for("the new daemon started", || {
        daemon_pid(&b.dir).is_some_and(|p| p != old)
    });
    let new = daemon_pid(&b.dir).unwrap();
    if cfg!(windows) {
        daemon.no_restart();
    }
    assert!(daemon.terminate());
    std::thread::sleep(Duration::from_millis(300));
    std::fs::write(&gate, "").unwrap();
    wait_for("the new daemon stopped", || !running(new));
    if cfg!(windows) {
        wait_for("the old daemon gone", || daemon.pid().is_none());
        let next = b.supervised(&bin, &[]);
        assert_eq!(next.starts(), 1, "no daemon was left holding the lock");
        return;
    }
    second_daemon(&b.dir, &daemon);
    drop(daemon);
}

/// A stop sent to the old daemon while it drains after handing over reaches the new daemon,
/// which stops; the old one goes on draining: its compile finishes managed. Then the chain
/// ends and the supervisor starts a daemon again.
#[test]
fn a_stop_while_the_old_daemon_drains_reaches_the_new_one() {
    let _one = heavy();
    let mut b = Bench::new(2, true);
    let bin = b.root.join("bin").join(mmrc::sys::fs::exe_name("mmrc"));
    std::fs::create_dir_all(bin.parent().unwrap()).unwrap();
    common::program::copy_program(Path::new(BIN), &bin);
    let daemon = b.supervised(&bin, &[]);
    let old = daemon.pid().unwrap();
    let mut w = Wrappers(vec![b.wrapper(0, &[])]);
    wait_for("the compile running", || b.at_gate() == 1);
    replace_binary(&bin);
    let _ = status_json(&b.dir);
    wait_for("the new daemon accepting", || {
        daemon_pid(&b.dir).is_some_and(|p| p != old)
            && status_json(&b.dir).is_some_and(|s| s["pid"] != i64::from(old))
    });
    let new = daemon_pid(&b.dir).unwrap();
    assert!(daemon.terminate());
    wait_for("the new daemon stopped", || !running(new));
    std::thread::sleep(Duration::from_millis(300));
    assert!(running(old), "the old daemon still drains");
    assert_eq!(w.0[0].try_wait().unwrap(), None, "the compile still runs");
    b.open_gate();
    assert_eq!(w.wait(), [0], "{}", b.stderr_of(0));
    let runs = b.runs();
    assert_eq!(runs.len(), 1);
    assert!(runs[0].1, "{runs:?}");
    assert_eq!(b.max_unmanaged(), 0);
    second_daemon(&b.dir, &daemon);
    drop(daemon);
}

/// `mmrc service install` (as `mmrc setup` runs it) straight after the daemon's binary was
/// replaced: its stop is the first connection the daemon sees after the replace, so the daemon
/// also starts handing over. The stop reaches whichever daemon serves next: the install goes
/// through at once and no daemon is left holding the lock.
#[test]
fn service_install_right_after_a_binary_replace() {
    let _one = heavy();
    let b = Bench::new(2, false);
    let bin = b.root.join("bin").join(mmrc::sys::fs::exe_name("mmrc"));
    std::fs::create_dir_all(bin.parent().unwrap()).unwrap();
    common::program::copy_program(Path::new(BIN), &bin);
    let daemon = b.supervised(&bin, &[]);
    daemon.no_restart();
    replace_binary(&bin);
    let mut env = common::harness::scrubbed_env();
    set_env(&mut env, "MMRC_DIR", &b.dir);
    set_env(&mut env, "HOME", &b.dir);
    set_env(&mut env, "CARGO_HOME", b.dir.join(".cargo"));
    set_env(&mut env, "MMRC_CONFIG", b.dir.join("config.toml"));
    set_env(&mut env, "MMRC_TEST_SERVICE_DRY_RUN", "1");
    let started = Instant::now();
    let o = std::process::Command::new(&bin)
        .args(["service", "install"])
        .env_clear()
        .envs(env)
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    let took = started.elapsed();
    let shown = format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    );
    assert!(o.status.success(), "{shown}");
    assert!(took < Duration::from_secs(30), "{took:?}: {shown}");
    assert!(
        !common::harness::daemon_lock_held(&b.dir),
        "a daemon still holds its lock: {shown}"
    );
    wait_for("the supervised daemon gone", || daemon.pid().is_none());
    drop(daemon);
}

/// A unit the old daemon compiles when its binary is replaced is compiled once: a request
/// for it in the new daemon waits for the old daemon's compile and then finds it in the store.
#[test]
fn a_unit_the_old_daemon_compiles_is_not_compiled_again() {
    let _one = heavy();
    let mut b = Bench::new(2, true);
    let bin = b.root.join("bin").join(mmrc::sys::fs::exe_name("mmrc"));
    std::fs::create_dir_all(bin.parent().unwrap()).unwrap();
    common::program::copy_program(Path::new(BIN), &bin);
    let daemon = b.supervised(&bin, &[]);
    let old = daemon.pid().unwrap();
    let mut leader = Wrappers(vec![b.unit_x("L", None)]);
    wait_for("x compiling", || b.at_gate() == 1);
    replace_binary(&bin);
    let _ = status_json(&b.dir);
    wait_for("the new daemon", || answers_after(&b.dir, old));
    let mut again = Wrappers(vec![b.unit_x("2", None)]);
    wait_for(
        "the new daemon's request waiting for the old compile",
        || b.stats()["predecessor_waits"] == 1,
    );
    // Nothing more starts compiling x while the old daemon's compile runs.
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(b.at_gate(), 1);
    b.open_gate();
    assert_eq!(leader.wait(), [0]);
    assert_eq!(again.wait(), [0]);
    let runs = b.runs();
    assert_eq!(runs.len(), 1, "{runs:?}");
    let stats = b.stats();
    assert_eq!(stats["predecessor_waits"], 1, "{stats}");
    assert_eq!(stats["hits"], 1, "{stats}");
    drop(daemon);
}

/// The tokens in the jobserver whose FIFO (Windows: whose semaphore's name file) is `path`
/// right now (taken without blocking and put back).
fn tokens_in(path: &Path) -> usize {
    let auth = if cfg!(windows) {
        std::fs::read_to_string(path).unwrap()
    } else {
        format!("fifo:{}", path.display())
    };
    let mut js = common::tokens::Tokens::open(auth.trim());
    let mut n = 0;
    while js.take() {
        n += 1;
    }
    for _ in 0..n {
        js.give();
    }
    n
}

/// `mmrc status --json`'s (slots_total, slots_in_use).
fn slots(dir: &Path) -> (u64, u64) {
    let s = status_json(dir).expect("status");
    (
        s["slots_total"].as_u64().unwrap(),
        s["slots_in_use"].as_u64().unwrap(),
    )
}

/// A rustc killed holding 2 codegen tokens (cores = 4, one other compile running):
/// the death rotates the jobserver at once: 3 of the 4 are
/// admitted while the other compile still runs, and once everything is done the FIFO holds
/// all 4 tokens again.
#[test]
fn killed_rustc_holding_tokens_recounted() {
    let _one = heavy();
    let mut b = Bench::new(4, true);
    let took = b.root.join("took2");
    let y_end = b.root.join("y-end");
    b.write_shim_with(&[
        step("name=c0", "tokens", 2),
        step("name=c0", "touch", took.display()),
        step("name=c0", "sleep", 1000),
        step("name=c1", "sleep", 10),
        step("name=c1", "touch", y_end.display()),
        step("name=c1", "real", ""),
    ]);
    let daemon = b.supervised(Path::new(BIN), &[]);
    let x = b.wrapper(0, &[]);
    wait_for("X took 2 tokens", || took.exists());
    let mut w = Wrappers(vec![b.wrapper(1, &[])]);
    wait_for("Y running", || slots(&b.dir).1 >= 2 && waiting(&b.dir) == 0);
    // X's rustc only (the shim, asleep): the wrapper lives on.
    let shim = b.shim.to_str().unwrap();
    let x_rustc: Pid = (common::procs::matching(shim).iter())
        .find(|p| p.ppid == x.pid)
        .expect("X's rustc")
        .pid;
    assert!(kill_pid(x_rustc));
    let mut x = Wrappers(vec![x]);
    // The wrapper ends as its rustc did: of its signal, or on Windows with its exit code.
    let _ = x.wait();
    let st = x.0[0].try_wait().unwrap().expect("X's wrapper exited");
    #[cfg(unix)]
    assert_eq!(
        std::os::unix::process::ExitStatusExt::signal(&st),
        Some(libc::SIGKILL),
        "{st:?}"
    );
    #[cfg(windows)]
    assert_eq!(st.code(), Some(1), "{st:?}");
    let since = Instant::now();
    w.0.extend((2..6).map(|i| b.wrapper(i, &[])));
    // All 4 reached the daemon: admitted (at the gate) or queued.
    wait_for("the 4 new compiles placed", || {
        b.at_gate() + waiting(&b.dir) as usize >= 4 && b.at_gate() >= 1
    });
    let admitted = (b.at_gate(), waiting(&b.dir), since.elapsed());
    assert!(
        !y_end.exists(),
        "Y ended before the 4 were placed: {admitted:?}"
    );
    assert_eq!(
        (admitted.0, admitted.1),
        (3, 1),
        "3 of the 4 admitted while Y runs: {admitted:?}"
    );
    assert_eq!(b.stats()["rotations_on_death"], 1, "{}", b.stats());
    b.open_gate();
    let codes = w.wait();
    assert!(codes.iter().all(|&c| c == 0), "{codes:?}");
    wait_for("every slot back", || slots(&b.dir) == (4, 0));
    let fifo = fifo_of(&b.dir, daemon.pid().unwrap()).expect("the current FIFO");
    assert_eq!(tokens_in(&fifo), 4, "every token back");
    drop(daemon);
}

/// `kill -9` of a wrapper alone: the slot stays until the
/// rustc exits: status says 1 of 1 in use until then, and the next compile starts after it.
#[test]
fn killed_wrapper_keeps_slot_until_rustc_exits() {
    let _one = heavy();
    let b = Bench::new(1, false);
    let end = b.root.join("c0-end");
    let started = b.root.join("c0-started");
    b.write_shim_with(&[
        step("name=c0", "touch", started.display()),
        step("name=c0", "sleep", 3),
        step("name=c0", "now", end.display()),
        step("name=c0", "exit", 0),
    ]);
    let daemon = b.supervised(Path::new(BIN), &[]);
    let mut leader = Wrappers(vec![b.wrapper(0, &[])]);
    wait_for("the leader's rustc running", || started.exists());
    let mut next = Wrappers(vec![b.wrapper(1, &[])]);
    wait_for("the next compile queued", || waiting(&b.dir) == 1);
    assert!(kill_pid(leader.0[0].pid));
    let _ = leader.wait();
    loop {
        let now = slots(&b.dir);
        // It may have ended since the daemon was asked, not before.
        if end.exists() {
            break;
        }
        assert_eq!(now, (1, 1), "the slot follows the rustc");
        std::thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(next.wait(), [0], "{}", b.stderr_of(1));
    let shim_end: u64 = std::fs::read_to_string(&end)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let runs = b.runs();
    let c1 = runs.iter().find(|r| r.0 == "c1").expect("c1 ran");
    assert!(
        c1.2 >= shim_end,
        "the next compile started at {} before the killed wrapper's rustc ended at {shim_end}",
        c1.2
    );
    drop(daemon);
}

/// One FIFO across every request let a wide build starve the others. Two cargos
/// (cores = 1, held): A queues 4, then B queues 4. Admission takes turns across builds, least
/// recently admitted first, and a build down to its last request with nothing running goes
/// next: a1, b1, a2, b2, a3, a4, b3, b4 (FIFO was a1..a4, b1..b4).
#[test]
fn round_robin_across_cargos() {
    let _one = heavy();
    let mut b = Bench::new(1, true);
    let daemon = b.supervised(Path::new(BIN), &[]);
    let mut w = Wrappers(vec![b.wrapper(0, &[])]);
    wait_for("the holder at the gate", || b.at_gate() == 1);
    let (mut a, mut bb) = (b.cargo(), b.cargo());
    let mut queued = 0;
    for (cargo, ids) in [(&mut a, 1..5), (&mut bb, 5..9)] {
        for i in ids {
            cargo.start(&b, i);
            queued += 1;
            wait_for("queued", || waiting(&b.dir) == queued);
        }
    }
    b.open_gate();
    for c in [&mut a, &mut bb] {
        drop(c.child.stdin.take());
        let st = c.child.wait().unwrap();
        assert!(st.success(), "{st:?}");
    }
    assert_eq!(w.wait(), [0]);
    let mut runs = b.runs();
    runs.sort_by_key(|r| r.2);
    let order: Vec<&str> = runs.iter().map(|r| r.0.as_str()).collect();
    assert_eq!(
        order,
        ["c0", "c1", "c5", "c2", "c6", "c3", "c4", "c7", "c8"],
        "{runs:?}"
    );
    drop(daemon);
}

/// A dead cargo's queued tickets leave at once, and its running rustc gets SIGTERM
/// (then SIGKILL after the 2 s grace). A fake cargo (cores = 1) runs c0, whose shim traps
/// TERM, and queues 5 more; the cargo is SIGKILLed.
#[test]
fn dead_cargo_tickets_leave_and_rustc_killed() {
    let _one = heavy();
    let b = Bench::new(1, false);
    let started = b.root.join("c0-started");
    let term = b.root.join("c0-term");
    b.write_shim_with(&[
        step("name=c0", "term", term.display()),
        step("name=c0", "touch", started.display()),
        step("name=c0", "sleep", 30),
        step("name=c0", "exit", 0),
    ]);
    let daemon = b.supervised(Path::new(BIN), &[]);
    let mut cargo = b.cargo();
    cargo.start(&b, 0);
    wait_for("c0's rustc running", || started.exists());
    for i in 1..6 {
        cargo.start(&b, i);
    }
    wait_for("5 queued", || waiting(&b.dir) == 5);
    assert!(kill_pid(cargo.child.pid));
    let killed = Instant::now();
    let _ = cargo.child.wait();
    while waiting(&b.dir) != 0 {
        assert!(
            killed.elapsed() < Duration::from_secs(10),
            "the dead cargo's tickets still queued after 10 s"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    // On Windows a process that has no way to be told is ended.
    if cfg!(unix) {
        wait_for("c0's rustc told to stop", || term.exists());
    }
    while slots(&b.dir) != (1, 0) {
        assert!(
            killed.elapsed() < Duration::from_secs(15),
            "the dead cargo's slot still held after the grace + 13 s: {:?}",
            slots(&b.dir)
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(b.stats()["cargo_deaths"], 1, "{}", b.stats());
    for &pid in &cargo.pids {
        wait_for("the dead cargo's wrappers to exit", || {
            !mmrc::sys::alive(pid)
        });
    }
    let ran: Vec<String> = b.runs().into_iter().map(|r| r.0).collect();
    assert!(
        ran.is_empty(),
        "no queued compile ran for a dead cargo: {ran:?}"
    );
    drop(daemon);
}

/// A compile held back by the memory gate is told so. Injected memory: 6 GiB
/// available of 64 GiB (reserve 4 GiB), cores = 4. c0 and c1 run (the progress floor of 2
/// admits them whatever the memory); c2's predicted 1 GiB on top of theirs would cut into the
/// reserve, so it waits, and status says "waiting on memory". Once they end, c2 runs.
#[test]
fn memory_waits_get_notice_state() {
    let _one = heavy();
    let mut b = Bench::new(4, true);
    let daemon = b.supervised(
        Path::new(BIN),
        &[("MMRC_TEST_MEM", "6442450944,68719476736,normal")],
    );
    let mut w = Wrappers(vec![b.wrapper(0, &[]), b.wrapper(1, &[])]);
    wait_for("c0 and c1 at the gate", || b.at_gate() == 2);
    w.0.push(b.wrapper(2, &[]));
    wait_for("c2 queued", || waiting(&b.dir) == 1);
    let s = status_json(&b.dir).expect("status");
    let queue = s["queue"].as_array().expect("a queue").clone();
    assert_eq!(queue.len(), 1, "{s}");
    assert_eq!(queue[0]["krate"], "c2", "{s}");
    assert_eq!(queue[0]["state"], "waiting on memory", "{s}");
    assert!(
        b.stats()["memory_waits"].as_u64().unwrap() >= 1,
        "{}",
        b.stats()
    );
    assert_eq!(b.at_gate(), 2, "c2 held back");
    b.open_gate();
    let codes = w.wait();
    assert_eq!(codes, [0, 0, 0], "{}", b.stderr_of(2));
    drop(daemon);
}

/// The wrapper reports rustc's peak RSS in `Exit`, and the daemon keeps it per
/// unit class in `<dir>/rss-history`, saved when it stops.
#[test]
fn exit_reports_max_rss() {
    let w = World::new();
    let mut d = start_daemon(&w.rf_dir("rf"));
    let ws = w.checkout("ws");
    let t = w.target("a");
    ok(
        &mut cargo(&ws, &t, &d.dir, &["build", "-p", "core_lib"]),
        "build",
    );
    d.stop();
    let h = mmrc::daemon::memory::RssHistory::open(&d.dir.join("rss-history"));
    let core: Vec<_> = h
        .samples()
        .into_iter()
        .filter(|(c, _)| c.krate == "core_lib")
        .collect();
    assert_eq!(core.len(), 1, "{core:?}");
    assert_eq!(core[0].1.len(), 1, "{core:?}");
    assert!(core[0].1[0] > 10 << 20, "{core:?}");
}

/// A connection thread that can't be spawned is answered `Overloaded` (the
/// wrapper compiles through the cap) and counted.
#[test]
fn spawn_failure_answers_overloaded() {
    let _one = heavy();
    let b = Bench::new(1, false);
    let daemon = b.supervised(Path::new(BIN), &[("MMRC_TEST_FAIL_SPAWN", "1")]);
    let mut w = Wrappers(vec![b.wrapper(0, &[])]);
    assert_eq!(w.wait(), [0], "{}", b.stderr_of(0));
    assert_eq!(b.fallbacks("overloaded"), 1, "{:?}", b.tally());
    assert_eq!(b.stats()["spawn_failures"], 1, "{}", b.stats());
    drop(daemon);
}

/// The daemon signals only a process its client could signal
/// itself. Three wrappers of one fake cargo name, as their rustc, an unrelated process leading
/// its own group, the daemon itself, and a pid with no start time (reaped). The cargo is
/// SIGKILLed: past the kill grace, the unrelated process and the daemon live on. None of the
/// three slots was bound: each ends with its wrapper.
#[test]
fn started_pid_of_another_process_never_signalled() {
    let _one = heavy();
    let b = Bench::new(4, true);
    // Codegen loans off: the slots in use are the compiles' own, none lent to their codegen.
    let daemon = b.supervised(Path::new(BIN), &[("MMRC_TEST_SHARED_CODEGEN", "1")]);
    let daemon_pid = daemon.pid().unwrap();
    // Unrelated to the wrappers, and a group leader: a killpg would take it.
    let mut victim = {
        let mut c = common::program::sleep_command();
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut c, 0);
        c.arg("60").spawn().unwrap()
    };
    let reaped = {
        let mut c = common::program::sleep_command().arg("0").spawn().unwrap();
        let pid = c.id();
        c.wait().unwrap();
        pid
    };
    let mut cargo = b.cargo();
    let named = [victim.id(), daemon_pid as u32, reaped];
    for (i, pid) in named.iter().enumerate() {
        cargo.start_with(&b, i, &[("MMRC_TEST_STARTED_PID", &pid.to_string())]);
    }
    wait_for("3 rustc at the gate", || b.at_gate() == 3);
    assert_eq!(slots(&b.dir), (4, 3));
    assert!(kill_pid(cargo.child.pid));
    let _ = cargo.child.wait();
    wait_for("the cargo's death seen", || b.stats()["cargo_deaths"] == 1);
    // Past SIGTERM and the SIGKILL grace (2 s).
    std::thread::sleep(KILL_GRACE_PLUS);
    assert!(
        victim.try_wait().unwrap().is_none(),
        "the unrelated process was signalled"
    );
    assert_eq!(daemon.pid(), Some(daemon_pid), "the daemon was signalled");
    assert_eq!(daemon.starts(), 1);
    assert_eq!(slots(&b.dir), (4, 3), "the wrappers still hold their slots");
    // None was bound: killing the wrappers frees their slots at once (a bound one would be held
    // until its "rustc", the unrelated process, exits).
    for &pid in &cargo.pids {
        assert!(kill_pid(pid));
    }
    wait_for("every slot back", || slots(&b.dir) == (4, 0));
    assert!(victim.try_wait().unwrap().is_none());
    let _ = victim.kill();
    let _ = victim.wait();
    drop(daemon);
}

/// SIGTERM, the kill grace, and a margin.
const KILL_GRACE_PLUS: Duration = Duration::from_secs(4);

/// A daemon whose process watcher can't start says so in status,
/// and slots end with their wrapper (the old behaviour) instead of never: a killed wrapper's
/// slot goes to the next compile while its rustc still runs.
#[test]
fn without_procwatch_slots_end_with_their_wrapper() {
    let _one = heavy();
    let b = Bench::new(1, false);
    let started = b.root.join("c0-started");
    let end = b.root.join("c0-end");
    b.write_shim_with(&[
        step("name=c0", "touch", started.display()),
        step("name=c0", "sleep", 30),
        step("name=c0", "touch", end.display()),
        step("name=c0", "exit", 0),
    ]);
    let daemon = b.supervised(Path::new(BIN), &[("MMRC_TEST_FAIL_PROCWATCH", "1")]);
    let s = status_json(&b.dir).expect("status");
    assert_eq!(s["slots_follow_rustc"], false, "{s}");
    let o = run(&mut rf(&b.dir, &["status"]), "mmrc status");
    let text = String::from_utf8_lossy(&o.stdout);
    assert!(text.contains("no process watcher"), "{text}");
    let mut leader = Wrappers(vec![b.wrapper(0, &[])]);
    wait_for("the leader's rustc running", || started.exists());
    let mut next = Wrappers(vec![b.wrapper(1, &[])]);
    wait_for("the next compile queued", || waiting(&b.dir) == 1);
    assert!(kill_pid(leader.0[0].pid));
    let _ = leader.wait();
    assert_eq!(next.wait(), [0], "{}", b.stderr_of(1));
    assert!(
        !end.exists(),
        "the next compile ran while the killed wrapper's rustc ran"
    );
    drop(daemon);
}

// ---- leader liveness and re-election ----

/// `n` cargo builds of the fixture's `core_lib`, each in a target dir of its own, against one
/// daemon (`MMRC_TEST_LIVENESS_MS=200` plus the test's `env`). The dependencies are in the
/// store already (a first build, then an edit only `core_lib` reads), so each build compiles
/// only `core_lib`: one leads, the rest follow. A `RUSTC` shim records each `core_lib` compile
/// as `<marker>/<n>.pid` ("pid ppid managed|unmanaged", n from 0 in start order), does the
/// test's steps, then runs the real rustc.
struct Fleet {
    ws: PathBuf,
    daemon: Supervised,
    shim: PathBuf,
    marker: PathBuf,
    /// A gate a shim can block at.
    gate: Gate,
    /// Dropped last: the daemon has ended when its dir goes.
    w: World,
}

/// Running cargo builds, each leading a session (so its process group can be killed); any
/// left when dropped are killed, stopped ones too.
struct Builds(Vec<mmrc::spawn::LongChild>);

impl Drop for Builds {
    fn drop(&mut self) {
        for c in &mut self.0 {
            kill_tree(c);
            let _ = c.wait();
        }
    }
}

impl Drop for Fleet {
    fn drop(&mut self) {
        // Shims and rustc run in groups of their own: each names the root in its argv.
        common::procs::kill_matching(self.w.root.to_str().unwrap());
    }
}

impl Fleet {
    fn new(env: &[(&str, &str)], steps: &[String]) -> Fleet {
        let w = World::new();
        let dir = w.rf_dir("rf");
        let ws = w.checkout("ws");
        let marker = w.root.join("marker");
        std::fs::create_dir_all(&marker).unwrap();
        let gate = Gate::new(&w.root.join("gate.fifo"));
        let shim = w.root.join(mmrc::sys::fs::exe_name("rustc-shim"));
        let of = |p: &Path| p.to_str().unwrap().to_string();
        place_shim(
            &shim,
            &[
                ("real", of(&real_rustc())),
                ("dir", of(&dir)),
                ("gate", gate.name.clone()),
                ("marker", of(&marker)),
            ],
            steps,
        );
        // Debug logs from the daemon: printed only by `Fleet::diagnose` on a failure.
        let mut all = vec![
            ("MMRC_TEST_LIVENESS_MS", "200"),
            ("MMRC_LOG", "info,mmrc=debug"),
        ];
        all.extend_from_slice(env);
        let daemon = Supervised::start(Path::new(BIN), &dir, &all);
        wait_for("the daemon", || status_json(&dir).is_some());
        let f = Fleet {
            w,
            ws,
            daemon,
            shim,
            marker,
            gate,
        };
        // Everything but core_lib into the store; then an edit only core_lib reads.
        let mut warm = f.cargo(&f.w.target("warm"));
        let o = run(&mut warm, "warm-up build");
        assert!(o.status.success(), "{}", text(&o.stderr));
        std::fs::write(
            f.ws.join("shared/data.txt"),
            "hello from shared data, edited\n",
        )
        .unwrap();
        std::fs::write(f.marker.join("armed"), b"").unwrap();
        f
    }

    fn dir(&self) -> &Path {
        &self.daemon.dir
    }

    fn cargo(&self, target: &Path) -> std::process::Command {
        let mut c = cargo(&self.ws, target, self.dir(), &["build", "-p", "core_lib"]);
        c.env("RUSTC", &self.shim);
        c
    }

    /// Start builds `0..n` (`env` set for each), each in its own target dir and session.
    fn start(&self, n: usize, env: &[(&str, &str)]) -> Builds {
        Builds((0..n).map(|i| self.spawn_build(i, env)).collect())
    }

    fn spawn_build(&self, i: usize, env: &[(&str, &str)]) -> mmrc::spawn::LongChild {
        use mmrc::spawn::{Io, spawn_long_lived};
        let logs = self.w.root.join("logs");
        std::fs::create_dir_all(&logs).unwrap();
        let mut c = self.cargo(&self.target(i));
        // As in an overlay: the units' keys name the one real home, whatever the build's own.
        c.env("CARGO_HOME", self.cargo_home(i))
            .env("MMRC_CARGO_HOME_REAL", self.dir().join(".cargo"));
        for (k, v) in env {
            c.env(k, v);
        }
        let log = std::fs::File::create(logs.join(format!("b{i}.log"))).unwrap();
        let out = log.try_clone().unwrap();
        spawn_long_lived(
            &spec_of(&c),
            [Io::Null, Io::Fd(out.into()), Io::Fd(log.into())],
            &[],
            true,
        )
        .unwrap()
    }

    /// Build `i`'s own `CARGO_HOME`, so that no build waits for another in cargo's package-cache
    /// locks: a test may hold one in its compile while it waits for the others.
    fn cargo_home(&self, i: usize) -> PathBuf {
        self.w.root.join(format!("cargo-home-b{i}"))
    }

    fn target(&self, i: usize) -> PathBuf {
        self.w.target(&format!("b{i}"))
    }

    fn log(&self, i: usize) -> String {
        std::fs::read_to_string(self.w.root.join(format!("logs/b{i}.log"))).unwrap_or_default()
    }

    /// `core_lib` compile `n`'s shim: (pid, its wrapper's pid, managed), once it started.
    fn compile(&self, n: usize) -> Option<(Pid, Pid, bool)> {
        let s = std::fs::read_to_string(self.marker.join(format!("{n}.pid"))).ok()?;
        let w: Vec<&str> = s.split_whitespace().collect();
        Some((w[0].parse().ok()?, w[1].parse().ok()?, w[2] == "managed"))
    }

    /// Wait for compile `n`'s shim.
    fn await_compile(&self, n: usize) -> (Pid, Pid, bool) {
        wait_for(&format!("core_lib compile {n}"), || {
            self.compile(n).is_some()
        });
        self.compile(n).unwrap()
    }

    /// `core_lib` compiles started so far.
    fn compiles(&self) -> usize {
        (0..).take_while(|&n| self.compile(n).is_some()).count()
    }

    /// Which build compile `n` runs for: the build whose cargo its wrapper descends from
    /// (on Windows, where rustup's proxy waits for the real cargo, not its parent).
    fn build_of(&self, builds: &Builds, n: usize) -> usize {
        let (_, mut pid, _) = self.await_compile(n);
        loop {
            (pid, _) = mmrc::daemon::procwatch::parent_and_start(pid).expect("a build of ours");
            if let Some(i) = builds.0.iter().position(|c| c.pid == pid) {
                return i;
            }
        }
    }

    fn stats(&self) -> serde_json::Value {
        live_stats(self.dir())
    }

    /// `core_lib`'s rlib in build `i`'s target dir.
    fn rlib(&self, i: usize) -> Vec<u8> {
        let t = self.target(i);
        let p = find_file(&t, &|n| {
            n.starts_with("libcore_lib-") && n.ends_with(".rlib")
        })
        .unwrap_or_else(|| panic!("no core_lib rlib in {t:?}"));
        std::fs::read(p).unwrap()
    }

    /// Whether build `i` has a `core_lib` rmeta (a follower given the leader's).
    fn has_rmeta(&self, i: usize) -> bool {
        find_file(&self.target(i), &|n| {
            n.starts_with("libcore_lib-") && n.ends_with(".rmeta")
        })
        .is_some()
    }

    /// What a failed wait shows (for the soak too): `status --json` (slots, stopped, queue,
    /// flights), the counters, every `core_lib` compile with the state of each process of
    /// the test (the leader's too), each build's state and log tail, and the daemon's debug
    /// log (each request's last step: follows, the leader's rmeta, reruns, queueing,
    /// liveness).
    fn diagnose(&self, builds: &mut Builds) -> String {
        fn tail(s: &str, n: usize) -> String {
            let lines: Vec<&str> = s.lines().collect();
            lines[lines.len().saturating_sub(n)..].join("\n")
        }
        let mut d = String::new();
        let status = std::process::Command::new(BIN)
            .args(["status", "--json"])
            .env("MMRC_DIR", self.dir())
            .env("HOME", self.dir())
            .env("MMRC_AUTOSTART", "0")
            .output();
        d.push_str(&format!(
            "=== status --json\n{}\n",
            status.map_or_else(|e| e.to_string(), |o| text(&o.stdout))
        ));
        // As `mmrc stats` answers, saved counters included: a dead daemon is part of what
        // this shows.
        let stats = run(&mut rf(self.dir(), &["stats"]), "mmrc stats");
        d.push_str(&format!(
            "=== stats\n{}{}\n",
            text(&stats.stdout),
            text(&stats.stderr)
        ));
        let compiles: Vec<_> = (0..self.compiles()).map(|n| self.compile(n)).collect();
        d.push_str(&format!(
            "=== core_lib compiles (pid, wrapper, managed)\n{compiles:?}\n"
        ));
        d.push_str(&processes_of(&self.w.root));
        for (i, c) in builds.0.iter_mut().enumerate() {
            let state = match c.try_wait() {
                Ok(Some(st)) => format!("exited {st:?}"),
                Ok(None) => format!("running (pid {})", c.pid),
                Err(e) => e.to_string(),
            };
            d.push_str(&format!(
                "=== build {i}: {state}, core_lib rmeta {}\n{}\n",
                self.has_rmeta(i),
                tail(&self.log(i), 15)
            ));
            if state.starts_with("running") {
                d.push_str(&cargo_state(c.pid));
                d.push_str(&cache_locks(&self.cargo_home(i)));
            }
        }
        d.push_str(&daemon_log(self.dir()));
        d
    }

    /// Wait (at most `DAEMON_PATIENCE`) until `f` holds; else fail with [`Fleet::diagnose`].
    fn wait_or_diagnose(&self, what: &str, builds: &mut Builds, f: impl Fn() -> bool) {
        let deadline = Instant::now() + DAEMON_PATIENCE;
        while !f() {
            if Instant::now() >= deadline {
                panic!("timed out waiting for {what}\n{}", self.diagnose(builds));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

/// For a failed wait: the processes whose arguments name `root`, and whether each is stopped.
fn processes_of(root: &Path) -> String {
    let mut d = String::from("=== processes of this test\n");
    for p in common::procs::matching(root.to_str().unwrap()) {
        let state = if paused(p.pid) { "stopped" } else { "" };
        d.push_str(&format!("{} {} {state} {}\n", p.pid, p.ppid, p.args));
    }
    d
}

/// For a failed wait: the last 150 lines of the daemon's log under state dir `dir` (heartbeats
/// and probes left out).
fn daemon_log(dir: &Path) -> String {
    let mut log = String::new();
    if let Ok(rd) = std::fs::read_dir(dir.join("logs")) {
        let mut files: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
        files.sort();
        for f in files {
            log.push_str(&std::fs::read_to_string(f).unwrap_or_default());
        }
    }
    let skip = ["heartbeat", "probe"];
    let relevant: Vec<&str> = log
        .lines()
        .filter(|l| !skip.iter().any(|s| l.contains(s)))
        .collect();
    format!(
        "=== daemon log (last 150)\n{}\n",
        relevant[relevant.len().saturating_sub(150)..].join("\n")
    )
}

/// For a failed wait of a [`Bench`] test: `status --json`, the counters, the processes of the
/// test, each wrapper's log tail, and the daemon's log.
fn bench_dump(b: &Bench) -> String {
    let status = run(&mut rf(&b.dir, &["status", "--json"]), "mmrc status");
    let mut d = format!(
        "=== status --json\n{}\n=== stats\n{}\n{}",
        text(&status.stdout),
        b.stats(),
        processes_of(&b.root)
    );
    if let Ok(rd) = std::fs::read_dir(b.root.join("logs")) {
        let mut files: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
        files.sort();
        for f in files {
            let s = std::fs::read_to_string(&f).unwrap_or_default();
            let lines: Vec<&str> = s.lines().collect();
            d.push_str(&format!(
                "=== {}\n{}\n",
                f.display(),
                lines[lines.len().saturating_sub(10)..].join("\n")
            ));
        }
    }
    d.push_str(&daemon_log(&b.dir));
    d
}

/// For [`Fleet::diagnose`]: a running cargo's children, the files of its `CARGO_HOME` it has
/// open, and (macOS) where its threads are, from a 1 s `sample`: what it waits on.
fn cargo_state(pid: Pid) -> String {
    let out = |prog: &str, args: &[&str]| {
        std::process::Command::new(prog)
            .args(args)
            .output()
            .map(|o| text(&o.stdout))
            .unwrap_or_default()
    };
    let p = pid.to_string();
    let children: Vec<String> = (common::procs::children(pid).into_iter())
        .map(|c| format!("{c} {}", common::procs::comm(c)))
        .collect();
    let lsof = out("lsof", &["-p", &p]);
    let open: Vec<&str> = lsof
        .lines()
        .filter(|l| l.contains("/cargo-home-b"))
        .collect();
    let mut s = format!(
        "    children: [{}]\n    open in CARGO_HOME:\n      {}\n",
        children.join("; "),
        open.join("\n      ")
    );
    if cfg!(target_os = "macos") {
        let sample = out("sample", &[&p, "1"]);
        let frames: Vec<&str> = sample
            .lines()
            .filter(|l| l.contains("flock") || l.contains("cargo::") || l.contains("wait"))
            .take(30)
            .collect();
        s.push_str(&format!("    sample:\n{}\n", frames.join("\n")));
    }
    s
}

/// For [`Fleet::diagnose`]: whether a shared and an exclusive lock could be taken now on each
/// of cargo's package-cache lock files in `cargo_home` (cargo `flock`s them).
fn cache_locks(cargo_home: &Path) -> String {
    use mmrc::sys::{LOCK_EX, LOCK_NB, LOCK_SH, LOCK_UN, flock};
    let mut s = String::from("=== cargo's package-cache locks\n");
    for name in [".package-cache", ".package-cache-mutate"] {
        let Ok(f) = std::fs::File::open(cargo_home.join(name)) else {
            s.push_str(&format!("{name}: absent\n"));
            continue;
        };
        let mut free = Vec::new();
        for (op, what) in [(LOCK_SH, "shared"), (LOCK_EX, "exclusive")] {
            let ok = flock(&f, op | LOCK_NB).is_ok();
            if ok {
                let _ = flock(&f, LOCK_UN);
            }
            free.push(format!("{what} {}", if ok { "free" } else { "held off" }));
        }
        s.push_str(&format!("{name}: {}\n", free.join(", ")));
    }
    s
}

/// Wait (at most `limit`) for every build but `except` to exit; their codes.
fn exits(builds: &mut Builds, except: Option<usize>, limit: Duration) -> Vec<(usize, i32)> {
    let deadline = Instant::now() + limit;
    let mut codes = Vec::new();
    for (i, c) in builds.0.iter_mut().enumerate() {
        if Some(i) == except {
            continue;
        }
        loop {
            if let Some(st) = c.try_wait().unwrap() {
                codes.push((i, st.code().unwrap_or(-1)));
                break;
            }
            assert!(
                Instant::now() < deadline,
                "build {i} still running after {limit:?} (done: {codes:?})"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    codes
}

/// The counter `name`'s growth from `before` to `after`.
fn grew(after: &serde_json::Value, before: &serde_json::Value, name: &str) -> u64 {
    n(after, name) - n(before, name)
}

/// The first `core_lib` compile waits at the gate (blocked opening it, using no CPU and not
/// stopped) until the test opens it.
fn gate_first() -> [String; 1] {
    [step("n=0", "gate", "")]
}

/// A SIGSTOPped leader is demoted after
/// `stopped_for` (1 s here); its followers elect a new leader among themselves and finish while
/// it is still stopped. Continued, it finishes too, with the same rlib.
#[test]
fn sigstopped_leader_followers_reelect() {
    let _one = heavy();
    let mut f = Fleet::new(
        &[("MMRC_TEST_STOPPED_FOR_MS", "1000")],
        // The leader waits at the gate (blocked, not stopped) until the test opens it.
        &gate_first(),
    );
    let before = f.stats();
    let mut builds = f.start(12, &[]);
    let (leader, _, _) = f.await_compile(0);
    let lb = f.build_of(&builds, 0);
    wait_for("11 followers", || {
        grew(&f.stats(), &before, "follows") == 11
    });
    assert!(pause(leader));
    f.gate.open();
    let codes = exits(&mut builds, Some(lb), Duration::from_secs(30));
    assert!(
        codes.iter().all(|&(_, c)| c == 0),
        "{codes:?}\n{}",
        f.log(codes.iter().find(|(_, c)| *c != 0).map_or(0, |x| x.0))
    );
    assert!(paused(leader), "the leader is still stopped");
    let after = f.stats();
    assert_eq!(grew(&after, &before, "leader_demotions"), 1, "{after}");
    assert_eq!(after["leader_demotion_causes"]["stopped"], 1, "{after}");
    assert_eq!(grew(&after, &before, "reelections"), 1, "{after}");
    assert_eq!(grew(&after, &before, "local_cached"), 2, "{after}");
    assert_eq!(grew(&after, &before, "follower_reruns"), 0, "{after}");
    assert_eq!(f.compiles(), 2);
    resume(leader);
    let codes = exits(&mut builds, None, PATIENCE);
    assert_eq!(codes[lb], (lb, 0), "{}", f.log(lb));
    let want = f.rlib(lb);
    for i in 0..12 {
        assert!(
            f.rlib(i) == want,
            "build {i}'s core_lib rlib differs from the leader's"
        );
    }
    assert_eq!(grew(&f.stats(), &before, "local_cached"), 2);
}

/// With the notices: a follower of a SIGSTOPped leader is told "leader made no
/// progress for N s", counting down to the demotion `stopped_for` (8 s here) brings, while the
/// leader is not yet demoted; then a follower is re-elected and its build succeeds, and
/// continued, the leader's too.
#[test]
fn stopped_leader_follower_told_no_progress() {
    let _one = heavy();
    let mut f = Fleet::new(
        &[
            ("MMRC_TEST_STOPPED_FOR_MS", "8000"),
            ("MMRC_TEST_NOTICE_FIRST_MS", "1000"),
            ("MMRC_TEST_NOTICE_EVERY_MS", "1000"),
        ],
        // The leader waits at the gate (blocked, not stopped) until the test opens it.
        &gate_first(),
    );
    let before = f.stats();
    let mut builds = f.start(2, &[]);
    let (leader, _, _) = f.await_compile(0);
    let lb = f.build_of(&builds, 0);
    let fb = 1 - lb;
    f.wait_or_diagnose("the follower", &mut builds, || {
        grew(&f.stats(), &before, "follows") == 1
    });
    assert!(pause(leader));
    let line = || {
        f.log(fb)
            .lines()
            .find(|l| l.contains("Leader made no progress for"))
            .map(str::to_owned)
    };
    f.wait_or_diagnose("the follower's no-progress notice", &mut builds, || {
        line().is_some()
    });
    let demotions = grew(&f.stats(), &before, "leader_demotions");
    let line = line().unwrap();
    assert_eq!(demotions, 0, "told before the demotion: {line}");
    assert!(
        line.starts_with("mmrc: core_lib: waiting ")
            && line.contains("for an identical compile led by")
            && line.ends_with("Nothing to do"),
        "{line}"
    );
    let left: u32 = if line.contains("takes the compile over now") {
        0
    } else {
        line.split("takes the compile over in ")
            .nth(1)
            .and_then(|r| r.split(' ').next())
            .and_then(|n| n.parse().ok())
            .unwrap_or_else(|| panic!("no countdown: {line}"))
    };
    assert!(
        left <= 8,
        "counted down from stopped_for, not leader_stall: {line}"
    );
    // Demoted after `stopped_for`: the follower compiles it and its build succeeds.
    let codes = exits(&mut builds, Some(lb), PATIENCE);
    assert_eq!(codes, [(fb, 0)], "{}", f.diagnose(&mut builds));
    let after = f.stats();
    assert_eq!(after["leader_demotion_causes"]["stopped"], 1, "{after}");
    resume(leader);
    f.gate.open();
    let codes = exits(&mut builds, None, PATIENCE);
    assert_eq!(codes[lb], (lb, 0), "{}", f.log(lb));
}

/// A leader blocked reading a pipe nobody writes uses no CPU: after `leader_stall`
/// (2 s here) it is demoted, cause `NoCpu`, and its followers re-elect (20 s allowed: well
/// under the 2 min they would wait by default). Released, the blocked build finishes too.
#[test]
fn no_cpu_leader_demoted_after_leader_stall() {
    let _one = heavy();
    let mut f = Fleet::new(
        &[("MMRC_TEST_LEADER_STALL_MS", "2000")],
        &[step("n=0", "take", "")],
    );
    let before = f.stats();
    let mut builds = f.start(12, &[]);
    f.await_compile(0);
    let started = Instant::now();
    let lb = f.build_of(&builds, 0);
    f.await_compile(1);
    let took = started.elapsed();
    assert!(took <= Duration::from_secs(20), "re-elected after {took:?}");
    let codes = exits(&mut builds, Some(lb), PATIENCE);
    assert!(codes.iter().all(|&(_, c)| c == 0), "{codes:?}");
    let after = f.stats();
    assert_eq!(grew(&after, &before, "leader_demotions"), 1, "{after}");
    assert_eq!(after["leader_demotion_causes"]["no_cpu"], 1, "{after}");
    assert_eq!(after["leader_demotion_causes"]["stopped"], 0, "{after}");
    assert_eq!(grew(&after, &before, "reelections"), 1, "{after}");
    // Released: it compiles and its build succeeds.
    f.gate.feed(1);
    let codes = exits(&mut builds, None, PATIENCE);
    assert_eq!(codes[lb], (lb, 0), "{}", f.log(lb));
}

/// A leader busy for 5 s before rustc (leader stall 2 s) is never demoted: one
/// compile serves all.
#[test]
fn busy_leader_never_demoted() {
    let _one = heavy();
    let f = Fleet::new(
        &[("MMRC_TEST_LEADER_STALL_MS", "2000")],
        &[step("n=0", "spin", 5)],
    );
    let before = f.stats();
    let mut builds = f.start(12, &[]);
    let codes = exits(&mut builds, None, PATIENCE);
    assert!(codes.iter().all(|&(_, c)| c == 0), "{codes:?}");
    let after = f.stats();
    assert_eq!(grew(&after, &before, "leader_demotions"), 0, "{after}");
    assert_eq!(grew(&after, &before, "local_cached"), 1, "{after}");
    assert_eq!(f.compiles(), 1);
}

/// The CPU of a leader's children counts (the linker is rustc's child): a shim that
/// waits 5 s on a busy child (leader stall 2 s) is never demoted.
#[test]
fn linker_child_cpu_counts() {
    let _one = heavy();
    let f = Fleet::new(
        &[("MMRC_TEST_LEADER_STALL_MS", "2000")],
        &[step("n=0", "spin-child", 5)],
    );
    let before = f.stats();
    let mut builds = f.start(12, &[]);
    let codes = exits(&mut builds, None, PATIENCE);
    assert!(codes.iter().all(|&(_, c)| c == 0), "{codes:?}");
    let after = f.stats();
    assert_eq!(grew(&after, &before, "leader_demotions"), 0, "{after}");
    assert_eq!(grew(&after, &before, "local_cached"), 1, "{after}");
}

/// When a leader is killed, one follower is elected
/// leader and the other ten follow it: 2 compiles in all, no rerun.
#[test]
fn killed_leader_with_11_followers_reelects_once() {
    let _one = heavy();
    let mut f = Fleet::new(&[], &gate_first());
    let before = f.stats();
    let mut builds = f.start(12, &[]);
    let lb = f.build_of(&builds, 0);
    wait_for("11 followers", || {
        grew(&f.stats(), &before, "follows") == 11
    });
    // The leader's cargo and wrapper (its rustc has a group of its own).
    kill_tree(&mut builds.0[lb]);
    let codes = exits(&mut builds, Some(lb), PATIENCE);
    assert!(codes.iter().all(|&(_, c)| c == 0), "{codes:?}");
    f.gate.open();
    let after = f.stats();
    assert_eq!(grew(&after, &before, "local_cached"), 2, "{after}");
    assert_eq!(grew(&after, &before, "follower_reruns"), 0, "{after}");
    assert_eq!(grew(&after, &before, "reelections"), 1, "{after}");
    assert_eq!(grew(&after, &before, "leader_demotions"), 0, "{after}");
}

/// Committed followers: the leader's rustc finished (its rmeta was given to its two
/// followers) and then the leader is killed before its outcome. One follower is re-elected;
/// the other, holding the old rmeta, follows it. With `perturb`, the new leader's rmeta
/// is of another crate hash: both builds hold an rmeta that can't be written again, and end with
/// that said. Returns the fleet, the counters before, and the builds.
fn committed_followers_after_leader_killed(perturb: bool) -> (Fleet, serde_json::Value, Builds) {
    let f = Fleet::new(
        &[],
        &[
            step("n=0", "run", ""),
            step("n=0", "gate", ""),
            step("n=0", "exit", ""),
        ],
    );
    let before = f.stats();
    let env: &[(&str, &str)] = if perturb {
        &[("MMRC_TEST_PERTURB_RMETA", "1")]
    } else {
        &[]
    };
    let mut builds = f.start(3, env);
    let lb = f.build_of(&builds, 0);
    let followers: Vec<usize> = (0..3).filter(|&i| i != lb).collect();
    f.wait_or_diagnose(
        "both followers given the leader's rmeta",
        &mut builds,
        || followers.iter().all(|&i| f.has_rmeta(i)),
    );
    kill_tree(&mut builds.0[lb]);
    let codes = exits(&mut builds, Some(lb), PATIENCE);
    let as_meant = |&(i, c): &(usize, i32)| match perturb {
        true => c == 101 && f.log(i).contains("Run the build again"),
        false => c == 0,
    };
    assert!(
        codes.iter().all(as_meant),
        "{codes:?}\n{}",
        f.diagnose(&mut builds)
    );
    (f, before, builds)
}

/// The re-elected leader's rmeta is byte-identical to the one the other follower
/// already holds: that follower is delivered the new leader's result, without a rerun.
#[test]
fn committed_follower_delivered_when_rmeta_equal() {
    let _one = heavy();
    let (f, before, mut builds) = committed_followers_after_leader_killed(false);
    let after = f.stats();
    let ok = grew(&after, &before, "reelections") == 1
        && grew(&after, &before, "follower_reruns") == 0
        && f.compiles() == 2;
    assert!(ok, "{after}\n{}", f.diagnose(&mut builds));
}

/// The re-elected leader's rmeta differs (`MMRC_TEST_PERTURB_RMETA`): the
/// follower holding the old one reruns. Its dependents may have been compiled against the old
/// one, so the build ends there; run again, it succeeds.
#[test]
fn committed_follower_reruns_when_rmeta_differs() {
    let _one = heavy();
    let (f, before, _builds) = committed_followers_after_leader_killed(true);
    let after = f.stats();
    assert_eq!(grew(&after, &before, "reelections"), 1, "{after}");
    assert_eq!(grew(&after, &before, "follower_reruns"), 1, "{after}");
    assert_eq!(f.compiles(), 3);
    let mut again = f.start(3, &[("MMRC_TEST_PERTURB_RMETA", "1")]);
    let codes = exits(&mut again, None, PATIENCE);
    assert!(
        codes.iter().all(|&(_, c)| c == 0),
        "{codes:?}\n{}",
        f.diagnose(&mut again)
    );
}

/// A follower's rerun runs on the machine's pool: its rustc sees the daemon's
/// FIFO in `CARGO_MAKEFLAGS` (managed), uncached (`RunLocal { cache: false }`: no
/// `local_cached` for it), never on cargo's jobserver.
#[test]
fn rerun_uses_machine_jobserver() {
    let _one = heavy();
    let (f, before, _builds) = committed_followers_after_leader_killed(true);
    let after = f.stats();
    assert_eq!(grew(&after, &before, "follower_reruns"), 1, "{after}");
    let (_, _, managed) = f.compile(2).expect("the rerun");
    assert!(managed, "the rerun's rustc is on the daemon's jobserver");
    assert_eq!(
        grew(&after, &before, "local_cached"),
        2,
        "the old and the new leader only: {after}"
    );
}

/// The first `core_lib` compile writes its `.d` (a rustc that emits only that, printing its
/// artifact line), then waits at the gate, then compiles.
fn dep_info_then_gate_first() -> [String; 2] {
    [step("n=0", "dep-info", ""), step("n=0", "gate", "")]
}

/// Append `text` to the fleet's `core_lib` crate root.
fn add_to_core_lib(f: &Fleet, text: &str) {
    let lib = f.ws.join("core_lib/src/lib.rs");
    let mut src = std::fs::read_to_string(&lib).unwrap();
    src.push_str(text);
    std::fs::write(&lib, src).unwrap();
}

/// A follower whose full key differs from its leader's (`option_env!` reads a variable its
/// build sets otherwise) compiles as soon as the leader's rustc wrote its `.d`, while that
/// leader is held before its rmeta; both builds succeed.
#[test]
fn follower_of_another_key_compiles_once_the_leaders_dep_info_is_in() {
    let _one = heavy();
    let mut f = Fleet::new(&[], &dep_info_then_gate_first());
    add_to_core_lib(
        &f,
        "pub fn fleet_x() -> Option<&'static str> { option_env!(\"MMRC_FLEET_X\") }\n",
    );
    let before = f.stats();
    let mut builds = Builds(vec![f.spawn_build(0, &[("MMRC_FLEET_X", "a")])]);
    f.await_compile(0);
    builds.0.push(f.spawn_build(1, &[("MMRC_FLEET_X", "b")]));
    f.wait_or_diagnose(
        "the follower compiling while its leader is held",
        &mut builds,
        || f.compile(1).is_some(),
    );
    let mid = f.stats();
    assert_eq!(grew(&mid, &before, "follows"), 1, "{mid}");
    assert_eq!(grew(&mid, &before, "follower_rekeys"), 1, "{mid}");
    f.gate.open();
    let codes = exits(&mut builds, None, PATIENCE);
    assert!(codes.iter().all(|&(_, c)| c == 0), "{codes:?}");
    assert_eq!(f.compiles(), 2);
}

/// A unit whose output names its roots (`env!("CARGO_MANIFEST_DIR")` kept as a string),
/// once seen so, is compiled by each target dir on its own: a second build compiles it while
/// the first one's compile is held, following nothing.
#[test]
fn roots_bound_unit_compiles_per_target_dir_at_once() {
    let _one = heavy();
    let mut f = Fleet::new(&[], &[step("n=1", "gate", "")]);
    add_to_core_lib(
        &f,
        "pub const FLEET_DIR: &str = env!(\"CARGO_MANIFEST_DIR\");\n\
         pub fn fleet_dir() -> &'static str { FLEET_DIR }\n",
    );
    let mut first = f.start(1, &[]);
    let codes = exits(&mut first, None, PATIENCE);
    assert!(codes.iter().all(|&(_, c)| c == 0), "{codes:?}");
    let before = f.stats();
    let mut builds = Builds(vec![f.spawn_build(1, &[])]);
    f.await_compile(1);
    builds.0.push(f.spawn_build(2, &[]));
    f.wait_or_diagnose(
        "the second build compiling while the first is held",
        &mut builds,
        || f.compile(2).is_some(),
    );
    f.gate.open();
    let codes = exits(&mut builds, None, PATIENCE);
    assert!(codes.iter().all(|&(_, c)| c == 0), "{codes:?}");
    let after = f.stats();
    assert_eq!(grew(&after, &before, "follows"), 0, "{after}");
    assert_eq!(grew(&after, &before, "follower_reruns"), 0, "{after}");
    assert_eq!(f.compiles(), 3);
}

/// A re-elected leader has waited already, so its ticket is boosted. cores = 1,
/// held by a parked compile of another unit; an unboosted ticket U queued; the leader of unit
/// x queued with 3 followers. The leader's wrapper is killed: a follower is re-elected, and
/// when the parked compile ends it is admitted before U (before, its followers reran at the
/// back of the queue).
#[test]
fn reelected_leader_is_boosted() {
    let _one = heavy();
    let mut b = Bench::new(1, true);
    let daemon = b.supervised(Path::new(BIN), &[]);
    let mut parked = Wrappers(vec![b.wrapper(0, &[])]);
    wait_for("the parked compile at the gate", || b.at_gate() == 1);
    let mut u = Wrappers(vec![b.wrapper(9, &[])]);
    wait_for("U queued", || waiting(&b.dir) == 1);
    let x = |tag: &str| b.unit_x(tag, None);
    let mut leader = Wrappers(vec![x("L")]);
    wait_for("x's leader queued", || waiting(&b.dir) == 2);
    let mut followers = Wrappers((1..4).map(|i| x(&i.to_string())).collect());
    wait_for("3 followers", || b.stats()["follows"] == 3);
    assert!(kill_pid(leader.0[0].pid));
    let _ = leader.wait();
    wait_for("a follower re-elected and queued", || {
        b.stats()["reelections"] == 1 && waiting(&b.dir) == 2
    });
    b.open_gate();
    assert_eq!(parked.wait(), [0]);
    assert_eq!(followers.wait(), [0, 0, 0]);
    assert_eq!(u.wait(), [0]);
    let mut runs = b.runs();
    runs.sort_by_key(|r| r.2);
    let order: Vec<&str> = runs.iter().map(|r| r.0.as_str()).collect();
    assert_eq!(order, ["c0", "x", "c9"], "{runs:?}");
    assert_eq!(b.stats()["follower_reruns"], 0);
    drop(daemon);
}

/// A pipe's write end as a file.
fn owned(w: std::io::PipeWriter) -> std::fs::File {
    #[cfg(unix)]
    return std::os::fd::OwnedFd::from(w).into();
    #[cfg(windows)]
    return std::os::windows::io::OwnedHandle::from(w).into();
}

/// The leader's rustc exited, but its wrapper, blocked writing to a stderr pipe nobody reads,
/// never sends `Exit`. After `stopped_for` (1 s here) the leader is demoted (cause
/// `no_exit`): a follower is re-elected and the other two follow it. Drained, the old
/// leader's wrapper sends `Exit` late and its store is idempotent: one store entry, and every
/// wrapper succeeds.
#[test]
fn exited_rustc_without_exit_demoted() {
    let _one = heavy();
    let mut b = Bench::new(4, true);
    let first = b.root.join("x-first");
    // The first compile of x leaves a child writing 1.2 MB to its stderr, and exits.
    b.write_shim_with(&[step(&format!("once={}", first.display()), "noise", "")]);
    let daemon = b.supervised(
        Path::new(BIN),
        &[
            ("MMRC_TEST_STOPPED_FOR_MS", "1000"),
            ("MMRC_TEST_LIVENESS_MS", "100"),
            // Debug logs: printed only by `bench_dump` on a failure.
            ("MMRC_LOG", "info,mmrc=debug"),
        ],
    );
    let before = b.stats();
    let (unread, w) = std::io::pipe().unwrap();
    let mut leader = Wrappers(vec![b.unit_x("L", Some(owned(w)))]);
    wait_for("x's leader at the gate", || b.at_gate() == 1);
    let mut followers = Wrappers((1..4).map(|i| b.unit_x(&i.to_string(), None)).collect());
    let deadline = Instant::now() + DAEMON_PATIENCE;
    while grew(&b.stats(), &before, "follows") != 3 {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for 3 followers\n{}",
            bench_dump(&b)
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    b.open_gate();
    assert_eq!(
        followers.wait_within(Duration::from_secs(60)),
        [0, 0, 0],
        "{}",
        b.stderr_of(1)
    );
    let after = b.stats();
    assert_eq!(grew(&after, &before, "leader_demotions"), 1, "{after}");
    assert_eq!(after["leader_demotion_causes"]["no_exit"], 1, "{after}");
    assert_eq!(grew(&after, &before, "reelections"), 1, "{after}");
    assert_eq!(grew(&after, &before, "follower_reruns"), 0, "{after}");
    assert_eq!(b.runs().len(), 2, "{:?}", b.runs());
    assert!(
        leader.0[0].try_wait().unwrap().is_none(),
        "the old leader's wrapper is still blocked"
    );
    assert_eq!(b.store_entries(), 1);
    // Drained: it sends `Exit` and stores the same entry again.
    let drain = std::thread::spawn(move || {
        use std::io::Read;
        let mut sink = Vec::new();
        let _ = { unread }.read_to_end(&mut sink);
    });
    assert_eq!(leader.wait_within(Duration::from_secs(60)), [0]);
    assert_eq!(b.store_entries(), 1);
    drop(daemon);
    drop(b);
    let _ = drain.join();
}

/// As many SIGSTOPped compiles as cores (2) don't block a new admission. Stopped for
/// `stopped_for` (500 ms here), their slots stop counting against the core-token budget and
/// the progress floor; continued, they count again and finish.
#[test]
fn sigstopped_compiles_never_block_admission() {
    let _one = heavy();
    let mut b = Bench::new(2, true);
    b.write_shim_with(&[step("name=c9", "real", "")]);
    let daemon = b.supervised(
        Path::new(BIN),
        &[
            ("MMRC_TEST_STOPPED_FOR_MS", "500"),
            ("MMRC_TEST_LIVENESS_MS", "100"),
        ],
    );
    let mut parked = Wrappers(vec![b.wrapper(0, &[]), b.wrapper(1, &[])]);
    wait_for("both compiles at the gate", || b.at_gate() == 2);
    let shims: Vec<Pid> = std::fs::read_dir(&b.at_gate)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().parse().unwrap())
        .collect();
    for &p in &shims {
        assert!(pause(p));
    }
    let mut new = Wrappers(vec![b.wrapper(9, &[])]);
    assert_eq!(
        new.wait_within(Duration::from_secs(30)),
        [0],
        "{}",
        b.stderr_of(9)
    );
    assert!(shims.iter().all(|&p| paused(p)), "both still stopped");
    // Status shows them apart. (One seen stopped was enough to admit the new one.)
    wait_for("both seen stopped", || {
        status_json(&b.dir).is_some_and(|s| s["slots_stopped"] == 2)
    });
    let s = status_json(&b.dir).expect("status");
    assert!(
        s["slots_in_use"].as_u64() <= s["slots_total"].as_u64(),
        "{s}"
    );
    for &p in &shims {
        resume(p);
    }
    b.open_gate();
    assert_eq!(parked.wait(), [0, 0]);
    drop(daemon);
}

/// A unit whose every compile hangs (each blocked reading a pipe nobody writes: no CPU) is
/// re-elected at most twice in 10 minutes. Leaders 0 and 1 are demoted after `leader_stall`
/// (1 s here); leader 2 is not, and the other builds keep following it. Released, every
/// build succeeds.
#[test]
fn deterministic_hang_reelected_at_most_twice() {
    let _one = heavy();
    let mut f = Fleet::new(
        &[("MMRC_TEST_LEADER_STALL_MS", "1000")],
        &[step("*", "take", "")],
    );
    let before = f.stats();
    let mut builds = f.start(6, &[]);
    // With the daemon's log and every build's state if it never comes (seen once under the
    // full file, not reproduced alone).
    f.wait_or_diagnose("core_lib compile 2", &mut builds, || f.compile(2).is_some());
    // Three stalls and a second: time for a third demotion, which must not come.
    std::thread::sleep(Duration::from_millis(4000));
    let after = f.stats();
    assert_eq!(grew(&after, &before, "leader_demotions"), 2, "{after}");
    assert_eq!(grew(&after, &before, "reelections"), 2, "{after}");
    assert_eq!(f.compiles(), 3);
    assert!(
        builds.0.iter_mut().all(|c| c.try_wait().unwrap().is_none()),
        "every build still waits"
    );
    f.gate.feed(3);
    let codes = exits(&mut builds, None, PATIENCE);
    assert!(codes.iter().all(|&(_, c)| c == 0), "{codes:?}");
    assert_eq!(f.compiles(), 3);
}
