//! The `rustc` of the agent-scale tests: a program that logs or marks each compile, does what
//! the test asked of it, and runs the real rustc. Compiled on its own with the real `rustc`
//! ([`super::program`]); what it does is in `<its path>.conf`, one `key<TAB>value` a line.
//!
//! Every shim: `real` (the real rustc), `dir` (the state dir, whose jobserver makes a run
//! managed), `gate` ([`gate`]), and `step`s in order: `<when><TAB><op>[<TAB><argument>]`.
//! `when` is `*`, `name=<crate>`, `n=<compile number>` or `once=<dir>` (the first to make that
//! dir). The ops are in [`Shim::step`].
//!
//! With `log`: each compile waits at the gate unless the file `go` is there, with a file named
//! by its pid in the dir `at` meanwhile; an unmanaged one then sleeps 2 s; the line
//! `<crate> managed|unmanaged <start ms> <end ms>` goes to `log`.
//!
//! With `marker`: once the file `<marker>/armed` is there, each compile of `core_lib` takes the
//! next number and says `<pid> <parent pid> managed|unmanaged` in `<marker>/<number>.pid`; from
//! number 1 on, `MMRC_TEST_PERTURB_RMETA` changes what it compiles.

use std::ffi::OsString;
use std::io::Write;
use std::process::{exit, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis()
}

fn spin(secs: f64) {
    let end = Instant::now() + Duration::from_secs_f64(secs);
    while Instant::now() < end {
        std::hint::spin_loop();
    }
}

/// Become `program`: it takes this process over on Unix; on Windows it runs, and this process
/// exits with its code.
fn become_(program: &str, args: &[OsString]) -> ! {
    let mut c = Command::new(program);
    c.args(args);
    #[cfg(unix)]
    panic!(
        "exec {program}: {}",
        std::os::unix::process::CommandExt::exec(&mut c)
    );
    #[cfg(windows)]
    exit(c.status().unwrap().code().unwrap_or(1));
}

/// SIGTERM came.
static TERM: AtomicBool = AtomicBool::new(false);

#[cfg(unix)]
mod sys {
    use std::io::Read;

    extern "C" fn on_term(_: i32) {
        super::TERM.store(true, std::sync::atomic::Ordering::SeqCst);
    }

    extern "C" {
        fn signal(sig: i32, handler: usize) -> usize;
    }

    pub fn catch_term() {
        unsafe { signal(15, on_term as extern "C" fn(i32) as usize) };
    }

    pub fn parent() -> u32 {
        std::os::unix::process::parent_id()
    }

    /// Wait until the FIFO `gate` has a writer.
    pub fn pass(gate: &str) {
        drop(std::fs::File::open(gate).unwrap());
    }

    /// Take one byte from the FIFO `gate`.
    pub fn take(gate: &str) {
        std::fs::File::open(gate)
            .unwrap()
            .read_exact(&mut [0])
            .unwrap();
    }

    /// The FIFO in cargo's jobserver flags `flags` is one of `dir`'s.
    pub fn managed(flags: &str, dir: &str) -> bool {
        flags.contains(&format!("fifo:{dir}/jobserver"))
    }

    /// Take `n` tokens of the jobserver in `flags`, never put back.
    pub fn take_tokens(flags: &str, n: usize) {
        let path = flags
            .rsplit("fifo:")
            .next()
            .unwrap()
            .split(' ')
            .next()
            .unwrap();
        let mut f = std::fs::File::options()
            .read(true)
            .write(true)
            .open(path)
            .unwrap();
        f.read_exact(&mut vec![0; n]).unwrap();
        std::mem::forget(f);
    }
}

#[cfg(windows)]
mod sys {
    type Handle = *mut std::ffi::c_void;

    #[repr(C)]
    struct Basic {
        status: usize,
        peb: usize,
        affinity: usize,
        priority: usize,
        pid: usize,
        parent: usize,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn OpenSemaphoreW(access: u32, inherit: i32, name: *const u16) -> Handle;
        fn WaitForSingleObject(h: Handle, ms: u32) -> u32;
        fn ReleaseSemaphore(h: Handle, n: i32, before: *mut i32) -> i32;
        fn GetCurrentProcess() -> Handle;
    }

    #[link(name = "ntdll", kind = "raw-dylib")]
    extern "system" {
        fn NtQueryInformationProcess(
            h: Handle,
            class: i32,
            out: *mut Basic,
            len: u32,
            got: *mut u32,
        ) -> i32;
    }

    const INFINITE: u32 = u32::MAX;

    pub fn catch_term() {}

    pub fn parent() -> u32 {
        let mut b: Basic = unsafe { std::mem::zeroed() };
        let len = std::mem::size_of::<Basic>() as u32;
        let me = unsafe { GetCurrentProcess() };
        let rc = unsafe { NtQueryInformationProcess(me, 0, &mut b, len, std::ptr::null_mut()) };
        assert_eq!(rc, 0, "the parent's pid");
        b.parent as u32
    }

    fn semaphore(name: &str) -> Handle {
        let w: Vec<u16> = name.encode_utf16().chain([0]).collect();
        // SYNCHRONIZE | SEMAPHORE_MODIFY_STATE
        let h = unsafe { OpenSemaphoreW(0x0010_0002, 0, w.as_ptr()) };
        assert!(!h.is_null(), "{name}: {}", std::io::Error::last_os_error());
        h
    }

    /// Wait until the semaphore `gate` can be had, and put it back.
    pub fn pass(gate: &str) {
        let h = semaphore(gate);
        unsafe {
            WaitForSingleObject(h, INFINITE);
            ReleaseSemaphore(h, 1, std::ptr::null_mut());
        }
    }

    /// Take one count of the semaphore `gate`.
    pub fn take(gate: &str) {
        unsafe { WaitForSingleObject(semaphore(gate), INFINITE) };
    }

    fn auth(flags: &str) -> Option<&str> {
        flags
            .rsplit("--jobserver-auth=")
            .next()
            .filter(|a| a.len() < flags.len())?
            .split(' ')
            .next()
    }

    /// The semaphore in cargo's jobserver flags `flags` is named by one of `dir`'s
    /// `jobserver*` files.
    pub fn managed(flags: &str, dir: &str) -> bool {
        let Some(auth) = auth(flags) else {
            return false;
        };
        std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .any(|e| {
                e.file_name().to_string_lossy().starts_with("jobserver")
                    && std::fs::read_to_string(e.path()).is_ok_and(|n| n.trim() == auth)
            })
    }

    /// Take `n` tokens of the jobserver in `flags`, never put back.
    pub fn take_tokens(flags: &str, n: usize) {
        let h = semaphore(auth(flags).expect("a jobserver"));
        for _ in 0..n {
            unsafe { WaitForSingleObject(h, INFINITE) };
        }
    }
}

struct Shim {
    conf: Vec<(String, String)>,
    args: Vec<OsString>,
    name: String,
    /// The compile's number (`marker`).
    n: usize,
    /// The exit code of the last `run`.
    code: i32,
    /// Where a SIGTERM is noted (`term`).
    term: Option<String>,
    /// `noise` was asked for.
    noise: bool,
}

impl Shim {
    fn get(&self, key: &str) -> Option<&str> {
        self.conf
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }

    fn real(&self) -> &str {
        self.get("real").expect("real")
    }

    fn gate(&self) -> &str {
        self.get("gate").expect("gate")
    }

    fn managed(&self) -> bool {
        let flags = std::env::var("CARGO_MAKEFLAGS").unwrap_or_default();
        sys::managed(&flags, self.get("dir").expect("dir"))
    }

    fn run(&self, args: &[OsString]) -> i32 {
        Command::new(self.real())
            .args(args)
            .status()
            .unwrap()
            .code()
            .unwrap_or(1)
    }

    /// Sleep `d`; a SIGTERM meanwhile, if `term` asked for it, is noted and ends the process.
    fn sleep(&self, d: Duration) {
        let end = Instant::now() + d;
        while Instant::now() < end {
            std::thread::sleep(Duration::from_millis(10).min(end - Instant::now()));
            if let (true, Some(to)) = (TERM.load(Ordering::SeqCst), &self.term) {
                std::fs::write(to, "TERM\n").unwrap();
                exit(143);
            }
        }
    }

    fn steps(&mut self) {
        let steps: Vec<String> = (self.conf.iter())
            .filter(|(k, _)| k == "step")
            .map(|(_, v)| v.clone())
            .collect();
        for s in steps {
            let mut f = s.splitn(3, '\t');
            let (when, op, arg) = (f.next().unwrap(), f.next().unwrap(), f.next().unwrap_or(""));
            let holds = when == "*"
                || when.strip_prefix("name=").is_some_and(|n| n == self.name)
                || when
                    .strip_prefix("n=")
                    .is_some_and(|n| n == self.n.to_string())
                || when
                    .strip_prefix("once=")
                    .is_some_and(|d| std::fs::create_dir(d).is_ok());
            if holds {
                self.step(op, arg);
            }
        }
    }

    fn step(&mut self, op: &str, arg: &str) {
        let secs = || arg.parse::<f64>().unwrap();
        match op {
            // Wait until the test opens the gate; take one of the counts it feeds it.
            "gate" => sys::pass(self.gate()),
            "take" => sys::take(self.gate()),
            // Make a file; write the time in ms to it.
            "touch" => drop(std::fs::File::create(arg).unwrap()),
            "now" => std::fs::write(arg, now_ms().to_string()).unwrap(),
            // Note a SIGTERM in a file (Unix; a process ended on Windows is told nothing).
            "term" => {
                self.term = Some(arg.to_string());
                sys::catch_term();
            }
            "sleep" => self.sleep(Duration::from_secs_f64(secs())),
            "spin" => spin(secs()),
            // A child of this process busy that long.
            "spin-child" => {
                let me = std::env::current_exe().unwrap();
                assert!(Command::new(me)
                    .args(["--spin", arg])
                    .status()
                    .unwrap()
                    .success());
            }
            // Leave a child writing more than 1 MB to stderr when the compile (`log`) is done.
            "noise" => self.noise = true,
            "tokens" => {
                let flags = std::env::var("CARGO_MAKEFLAGS").unwrap();
                sys::take_tokens(&flags, arg.parse().unwrap());
            }
            // The real rustc: writing only the dep-info; the whole compile, going on after it;
            // as this process.
            "dep-info" => {
                let only = |a: &OsString| match a.to_string_lossy().starts_with("--emit=") {
                    true => "--emit=dep-info".into(),
                    false => a.clone(),
                };
                let args: Vec<OsString> = self.args.iter().map(only).collect();
                assert_eq!(self.run(&args), 0);
            }
            "run" => self.code = self.run(&self.args),
            "real" => become_(self.real(), &self.args),
            "exit" => exit(if arg.is_empty() {
                self.code
            } else {
                arg.parse().unwrap()
            }),
            _ => panic!("no step {op}"),
        }
    }

    /// One compile of a bench (`log`).
    fn bench(mut self, log: String) -> ! {
        self.steps();
        if !std::path::Path::new(self.get("go").expect("go")).exists() {
            let at = std::path::Path::new(self.get("at").expect("at"))
                .join(std::process::id().to_string());
            std::fs::write(&at, "").unwrap();
            sys::pass(self.gate());
            std::fs::remove_file(&at).unwrap();
        }
        let start = now_ms();
        let managed = self.managed();
        if !managed {
            std::thread::sleep(Duration::from_secs(2));
        }
        let code = self.run(&self.args);
        let how = if managed { "managed" } else { "unmanaged" };
        let line = format!("{} {how} {start} {}\n", self.name, now_ms());
        let mut f = std::fs::File::options()
            .create(true)
            .append(true)
            .open(log)
            .unwrap();
        f.write_all(line.as_bytes()).unwrap();
        if self.noise {
            let me = std::env::current_exe().unwrap();
            Command::new(me)
                .arg("--noise")
                .stdin(Stdio::null())
                .spawn()
                .unwrap();
        }
        exit(code)
    }

    /// One compile of a fleet (`marker`).
    fn fleet(mut self, marker: String) -> ! {
        let marker = std::path::Path::new(&marker);
        if self.name != "core_lib" || !marker.join("armed").exists() {
            become_(self.real(), &self.args);
        }
        while std::fs::create_dir(marker.join(format!("{}.d", self.n))).is_err() {
            self.n += 1;
        }
        let how = if self.managed() {
            "managed"
        } else {
            "unmanaged"
        };
        let (tmp, pid) = (
            marker.join(format!("{}.tmp", self.n)),
            marker.join(format!("{}.pid", self.n)),
        );
        std::fs::write(
            &tmp,
            format!("{} {} {how}\n", std::process::id(), sys::parent()),
        )
        .unwrap();
        std::fs::rename(&tmp, &pid).unwrap();
        if self.n >= 1 && std::env::var_os("MMRC_TEST_PERTURB_RMETA").is_some_and(|v| !v.is_empty())
        {
            self.args
                .extend(["-C".into(), "metadata=mmrc-perturbed".into()]);
        }
        self.steps();
        become_(self.real(), &self.args)
    }
}

fn main() {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let text: Vec<String> = args
        .iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    match text.first().map(String::as_str) {
        Some("--spin") => return spin(text[1].parse().unwrap()),
        Some("--noise") => {
            let mut err = std::io::stderr();
            for _ in 0..20_000 {
                if err
                    .write_all(b"filler for a pipe nobody reads, over sixty bytes a line of it\n")
                    .is_err()
                {
                    return;
                }
            }
            return;
        }
        _ => {}
    }
    let mut conf = std::env::current_exe().unwrap().into_os_string();
    conf.push(".conf");
    let conf = std::fs::read_to_string(&conf)
        .unwrap_or_else(|e| panic!("{}: {e}", conf.to_string_lossy()))
        .lines()
        .filter_map(|l| l.split_once('\t'))
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    let name = (text.iter().position(|a| a == "--crate-name"))
        .and_then(|i| text.get(i + 1).cloned())
        .unwrap_or_else(|| "-".into());
    let s = Shim {
        conf,
        args,
        name,
        n: 0,
        code: 0,
        term: None,
        noise: false,
    };
    let asks =
        |a: &String| matches!(a.as_str(), "-vV" | "-V" | "--version") || a.starts_with("--print");
    if text.iter().any(asks) {
        become_(s.real(), &s.args);
    }
    let get = |k: &str| s.get(k).map(str::to_string);
    match (get("log"), get("marker")) {
        (Some(log), _) => s.bench(log),
        (_, Some(marker)) => s.fleet(marker),
        _ => panic!("neither log nor marker in the conf"),
    }
}
