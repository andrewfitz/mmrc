//! The machine-wide FIFO jobserver against the real toolchain: rustc from PATH must accept
//! `--jobserver-auth=fifo:<path>`. Unix only: the jobserver is a FIFO.
#![cfg(unix)]

use mmrc::daemon::jobserver::{Fifo, Jobserver};
use mmrc::daemon::slots::{Admission, Kind};
use mmrc::wrapper::rewrite_makeflags;
use std::fs::File;
use std::io::{self, Read};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::time::Duration;

/// Enough code that 16 codegen units have work for several threads.
const LIB_RS: &str = r#"
pub fn a(x: u64) -> u64 { (0..x).map(|i| i.wrapping_mul(i)).sum() }
pub fn b(v: &[String]) -> Vec<String> { v.iter().map(|s| s.to_uppercase()).collect() }
pub fn c(n: usize) -> std::collections::HashMap<usize, String> { (0..n).map(|i| (i, i.to_string())).collect() }
pub fn d(s: &str) -> Option<u32> { s.split(',').map(|p| p.trim().parse::<u32>().ok()).sum() }
pub fn e(v: &mut Vec<i64>) { v.sort_unstable(); v.dedup(); }
pub fn f(x: f64) -> String { format!("{x:.3} {:?}", x.sqrt()) }
"#;

/// Tokens in the FIFO right now (taken without blocking, then put back).
fn tokens_in(path: &Path) -> usize {
    use std::io::Write;
    let mut f = File::options()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
        .unwrap();
    let mut n = 0;
    let mut b = [0u8; 256];
    loop {
        match f.read(&mut b) {
            Ok(k) => n += k,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
            Err(e) => panic!("read: {e}"),
        }
    }
    f.write_all(&vec![b'+'; n]).unwrap();
    n
}

/// rustc on `lib.rs` in `dir` with `-C codegen-units=16` and only `CARGO_MAKEFLAGS` set among
/// the jobserver variables.
fn rustc(dir: &Path, cargo_makeflags: &str) -> Output {
    Command::new("rustc")
        .env("MMRC_DISABLE", "1")
        .args([
            "--crate-name",
            "jsdemo",
            "--crate-type",
            "lib",
            "--edition=2021",
            "-C",
            "codegen-units=16",
            "-C",
            "opt-level=1",
            "lib.rs",
            "--out-dir",
        ])
        .arg(dir.join("out"))
        .current_dir(dir)
        .env("CARGO_MAKEFLAGS", cargo_makeflags)
        .env_remove("MAKEFLAGS")
        .env_remove("MFLAGS")
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

/// Rustc accepts the rewritten flags and compiles without a jobserver warning, and every
/// token it drew is back in the FIFO afterwards.
#[test]
fn rustc_accepts_fifo_jobserver() {
    let td = tempfile::tempdir().unwrap();
    std::fs::write(td.path().join("lib.rs"), LIB_RS).unwrap();
    let fifo = td.path().join("jobserver.fifo");
    let js = Fifo::create(&fifo, 4).unwrap();

    let flags = rewrite_makeflags("-j18 --jobserver-fds=3,4 --jobserver-auth=3,4", &js.auth());
    let out = rustc(td.path(), &flags);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "rustc failed: {stderr}");
    assert!(
        !stderr.contains("jobserver"),
        "rustc complained about the jobserver: {stderr}"
    );
    assert!(td.path().join("out/libjsdemo.rlib").exists());
    assert_eq!(tokens_in(&fifo), 4, "rustc returned every token");

    // Control: rustc does read the flag (a FIFO that is not there draws a warning), so the
    // absence of a warning above means it connected.
    let missing = format!("fifo:{}", td.path().join("missing.fifo").display());
    let out = rustc(td.path(), &rewrite_makeflags("-j", &missing));
    assert!(out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("jobserver"),
        "expected a jobserver warning for a missing FIFO"
    );
}

/// A FIFO with no token left (its epoch ended, or its rustc was stopped and runs again) holds no
/// rustc up: it goes on, one codegen thread at a time, on the token every process has of its own.
#[test]
fn rustc_ends_without_a_token_in_its_fifo() {
    let td = tempfile::tempdir().unwrap();
    std::fs::write(td.path().join("lib.rs"), LIB_RS).unwrap();
    let js = Jobserver::start(td.path(), 4, Duration::from_secs(3600), Duration::ZERO).unwrap();
    let session = js.session();
    assert!(session.take());
    // As for a stopped rustc: its token given back, a new epoch, none to take when it goes on.
    session.give_back();
    assert!(session.rotate_if_current());
    assert!(!session.take());
    let flags = rewrite_makeflags("-j", session.auth());
    let dir = td.path().to_path_buf();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || tx.send(rustc(&dir, &flags)));
    let out = rx
        .recv_timeout(Duration::from_secs(120))
        .expect("rustc waits for a token for ever");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "rustc failed: {stderr}");
    assert!(
        !stderr.contains("jobserver"),
        "it did not use the FIFO: {stderr}"
    );
    assert!(td.path().join("out/libjsdemo.rlib").exists());
}

/// One token pool. An admitted compile's implicit token is one of the FIFO's `cores`
/// tokens, so its rustc's codegen threads can take only the rest.
#[test]
fn implicit_tokens_come_from_the_pool() {
    let td = tempfile::tempdir().unwrap();
    let js = Jobserver::start(td.path(), 2, Duration::from_secs(3600), Duration::ZERO).unwrap();
    let admission = Admission::new(2, 2, Some(js.clone()));
    let compile = admission.acquire(Kind::Local);
    assert_eq!(
        compile.jobserver_auth(),
        Some(format!("fifo:{}", js.path().display()))
    );
    assert_eq!(
        tokens_in(&js.path()),
        1,
        "one token left for codegen threads"
    );
    drop(compile);
    assert_eq!(tokens_in(&js.path()), 2, "the implicit token is back");
}
