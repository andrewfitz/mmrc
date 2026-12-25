//! Long-lived children get only their stdio and the descriptors named for them. Unix only:
//! Windows children are handed no descriptors.
#![cfg(unix)]

use mmrc::spawn::{Io, LongChild, Spec, spawn_long_lived};
use std::collections::BTreeSet;
use std::io::Read;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

fn spec(program: &str, args: &[&str]) -> Spec {
    Spec {
        program: PathBuf::from(program),
        args: args.iter().map(Into::into).collect(),
        env: std::env::vars_os().collect(),
        cwd: None,
    }
}

/// A long-lived child spawned while other threads run
/// `Command::output` never holds one of their pipes, so no `output()` waits for it to exit.
/// With `Command::spawn` in place of the helper, a `/bin/sleep 30` inherits the write end of
/// another thread's output pipe and that `output()` blocks until the sleep exits. That takes
/// std's race (`pipe`, then close-on-exec): this test catches such a regression only some of
/// the time (measured here: about 3 spawns in 1000 land in the window). The window itself is held
/// open on purpose in [`pipe_open_at_spawn_never_reaches_the_child`], which always catches it.
#[test]
fn output_never_blocks_on_long_lived_spawn() {
    const THREADS: usize = 8;
    let go = Arc::new(Barrier::new(THREADS + 1));
    // The spawns are spread over the run: one per 16 `output()`s done (800 / 16 = 50).
    let (tick, ticks) = std::sync::mpsc::channel::<()>();
    let spawner = {
        let go = go.clone();
        std::thread::spawn(move || {
            go.wait();
            let sleep = spec("/bin/sleep", &["30"]);
            (0..50)
                .map(|_| {
                    // Ends early only if every worker has gone (panicked).
                    let _ = ticks.recv();
                    spawn_long_lived(&sleep, [Io::Null, Io::Null, Io::Null], &[], false)
                })
                .collect::<Vec<_>>()
        })
    };
    let workers: Vec<_> = (0..THREADS)
        .map(|_| {
            let (go, tick) = (go.clone(), tick.clone());
            std::thread::spawn(move || {
                go.wait();
                let mut worst = Duration::ZERO;
                for i in 0..100 {
                    if i % 16 == 0 {
                        let _ = tick.send(());
                    }
                    let t = Instant::now();
                    let out = Command::new("/bin/sh")
                        .args(["-c", "echo x"])
                        .output()
                        .unwrap();
                    worst = worst.max(t.elapsed());
                    assert_eq!(out.stdout, b"x\n");
                }
                worst
            })
        })
        .collect();
    drop(tick);
    let worst: Vec<_> = workers.into_iter().map(|w| w.join()).collect();
    let mut sleeps: Vec<LongChild> = spawner
        .join()
        .unwrap()
        .into_iter()
        .map(|s| s.expect("spawning /bin/sleep"))
        .collect();
    for s in &mut sleeps {
        s.kill().unwrap();
        s.wait().unwrap();
    }
    for w in worst {
        let w = w.expect("a worker panicked");
        assert!(w < Duration::from_secs(5), "an output() took {w:?}");
    }
}

/// The child's descriptors are its stdio and the `keep` targets, nothing else:
/// none of the 25 the parent holds without close-on-exec, low ones (from 3 up) and high ones
/// (≥ 100), reaches it.
#[test]
fn long_lived_child_gets_only_named_fds() {
    let devnull = std::fs::File::open("/dev/null").unwrap();
    let held: Vec<OwnedFd> = [(3, 5), (100, 20)]
        .into_iter()
        .flat_map(|(floor, count)| std::iter::repeat_n(floor, count))
        .map(|floor| {
            // SAFETY: F_DUPFD returns a new descriptor (without close-on-exec) that we own.
            let fd = unsafe { libc::fcntl(devnull.as_raw_fd(), libc::F_DUPFD, floor) };
            assert!(fd >= floor, "{}", std::io::Error::last_os_error());
            unsafe { OwnedFd::from_raw_fd(fd) }
        })
        .collect();
    let mut fds = [0; 2];
    // SAFETY: pipe writes two descriptors, which we then own.
    assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
    let (r, _w) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
    let mut child = spawn_long_lived(
        &spec("/bin/sh", &["-c", OPEN_FDS]),
        [Io::Null, Io::Pipe, Io::Inherit],
        &[(r.as_raw_fd(), 5)],
        false,
    )
    .unwrap();
    let mut listing = String::new();
    child
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut listing)
        .unwrap();
    assert!(child.wait().unwrap().success());
    let got: BTreeSet<i32> = listing
        .split_whitespace()
        .map(|w| w.parse().unwrap())
        .collect();
    assert_eq!(
        got,
        BTreeSet::from([0, 1, 2, 5]),
        "the child's open descriptors"
    );
    drop(held);
}

/// A shell script printing its open descriptors below 1024, one per line. It opens nothing
/// itself (`[` is built in, and stats `/dev/fd/<n>`), unlike `ls /dev/fd`, which lists the
/// descriptors it opens to read the directory.
const OPEN_FDS: &str =
    "n=0; while [ $n -lt 1024 ]; do [ -e /dev/fd/$n ] && echo $n; n=$((n + 1)); done";

/// Deterministically: the state std's `Command::output` is in for a
/// moment on macOS, a fresh pipe whose write end is not yet close-on-exec, held open while a
/// long-lived child is spawned. The child must not get that write end: once the parent closes
/// its own, the reader sees end of file at once rather than when the child exits.
#[test]
fn pipe_open_at_spawn_never_reaches_the_child() {
    let mut fds = [0; 2];
    // SAFETY: pipe writes two descriptors (without close-on-exec), which we then own.
    assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
    let (r, w) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
    let mut sleep = spawn_long_lived(
        &spec("/bin/sleep", &["30"]),
        [Io::Null, Io::Null, Io::Null],
        &[],
        false,
    )
    .unwrap();
    drop(w);
    let (done, got) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut rest = Vec::new();
        let _ = std::fs::File::from(r).read_to_end(&mut rest);
        let _ = done.send(());
    });
    let eof = got.recv_timeout(Duration::from_secs(10)).is_ok();
    sleep.kill().unwrap();
    sleep.wait().unwrap();
    assert!(
        eof,
        "the long-lived child holds the write end of the parent's pipe"
    );
}
