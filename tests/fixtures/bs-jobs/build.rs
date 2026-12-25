//! A minimal jobserver client, written out by hand so the fixture has no dependencies. It reads
//! `CARGO_MAKEFLAGS` (`--jobserver-auth=R,W`, `--jobserver-fds=R,W` or `--jobserver-auth=fifo:P`;
//! on Windows `--jobserver-auth=<semaphore>`), runs [`JOBS`] children that each sleep 1 s with
//! at most one per token held (the implicit one plus one taken from the jobserver each), and
//! writes the largest number that ran at once to `$OUT_DIR/peak` (and `$OUT_DIR/peak.rs`).
use std::process::{Child, Command};
use std::time::Duration;
use std::{env, fs, path::Path, thread};

// Six jobs on a 4-token pool run in two waves, each 1 s long: enough to show the pool
// bounds them.
const JOBS: usize = 6;

/// The jobserver `CARGO_MAKEFLAGS` names, as `--jobserver-auth` or `--jobserver-fds` has it.
fn auth() -> Option<String> {
    let flags = env::var("CARGO_MAKEFLAGS").ok()?;
    let mut auth = None;
    for tok in flags.split_ascii_whitespace() {
        if let Some(v) = tok.strip_prefix("--jobserver-auth=") {
            auth = Some(v.to_string());
        } else if let Some(v) = tok.strip_prefix("--jobserver-fds=") {
            auth.get_or_insert(v.to_string());
        }
    }
    auth
}

#[cfg(unix)]
mod jobserver {
    use std::fs::{File, OpenOptions};
    use std::io::{Read, Write};
    use std::os::fd::{AsRawFd, FromRawFd};

    /// The jobserver's read and write ends.
    pub struct Jobserver(File, File);

    #[repr(C)]
    struct PollFd {
        fd: i32,
        events: i16,
        revents: i16,
    }

    extern "C" {
        fn poll(fds: *mut PollFd, n: u32, timeout_ms: i32) -> i32;
    }

    impl Jobserver {
        pub fn open(auth: &str) -> Option<Jobserver> {
            if let Some(path) = auth.strip_prefix("fifo:") {
                let f = OpenOptions::new().read(true).write(true).open(path).ok()?;
                let w = f.try_clone().ok()?;
                return Some(Jobserver(f, w));
            }
            let (r, w) = auth.split_once(',')?;
            let (r, w): (i32, i32) = (r.parse().ok()?, w.parse().ok()?);
            // SAFETY: the fds were inherited for this purpose; they are only read and written.
            unsafe { Some(Jobserver(File::from_raw_fd(r), File::from_raw_fd(w))) }
        }

        /// One byte from the jobserver if one comes within 10 ms. `poll` leaves the shared file
        /// description blocking (others read it too); a byte taken by someone else between the
        /// poll and the read only delays us until a token is free again.
        pub fn try_token(&mut self) -> Option<u8> {
            let mut p = PollFd {
                fd: self.0.as_raw_fd(),
                events: 1, // POLLIN
                revents: 0,
            };
            // SAFETY: one valid pollfd.
            if unsafe { poll(&mut p, 1, 10) } != 1 {
                return None;
            }
            let mut b = [0u8; 1];
            loop {
                match self.0.read(&mut b) {
                    Ok(1) => return Some(b[0]),
                    Ok(_) => return None,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => return None,
                }
            }
        }

        pub fn give(&mut self, token: u8) {
            let _ = self.1.write_all(&[token]);
        }
    }
}

#[cfg(windows)]
mod jobserver {
    use std::ffi::c_void;

    /// The jobserver's semaphore.
    pub struct Jobserver(*mut c_void);

    #[link(name = "kernel32")]
    extern "system" {
        fn OpenSemaphoreA(access: u32, inherit: i32, name: *const u8) -> *mut c_void;
        fn WaitForSingleObject(handle: *mut c_void, ms: u32) -> u32;
        fn ReleaseSemaphore(handle: *mut c_void, n: i32, before: *mut i32) -> i32;
    }

    impl Jobserver {
        pub fn open(auth: &str) -> Option<Jobserver> {
            const SYNCHRONIZE_AND_MODIFY: u32 = 0x0010_0002;
            let name = format!("{auth}\0");
            // SAFETY: a NUL-terminated name.
            let h = unsafe { OpenSemaphoreA(SYNCHRONIZE_AND_MODIFY, 0, name.as_ptr()) };
            (!h.is_null()).then_some(Jobserver(h))
        }

        /// One token from the jobserver if one comes within 10 ms.
        pub fn try_token(&mut self) -> Option<u8> {
            // SAFETY: a semaphore handle open for the process's life.
            (unsafe { WaitForSingleObject(self.0, 10) } == 0).then_some(b'+')
        }

        pub fn give(&mut self, _token: u8) {
            // SAFETY: as above.
            unsafe { ReleaseSemaphore(self.0, 1, std::ptr::null_mut()) };
        }
    }
}

fn main() {
    if env::args().nth(1).as_deref() == Some("job") {
        thread::sleep(Duration::from_secs(1));
        return;
    }
    println!("cargo:rerun-if-changed=build.rs");
    // Records the jobserver cargo passed, in `OUT_DIR/makeflags`.
    let _ = fs::write(
        Path::new(&env::var("OUT_DIR").unwrap()).join("makeflags"),
        env::var("CARGO_MAKEFLAGS").unwrap_or_default(),
    );
    // Whether cargo's DYLD_FALLBACK_LIBRARY_PATH reached the script (macOS strips DYLD_*
    // when a protected binary such as /bin/sh is exec'd), in `OUT_DIR/dyld`.
    let _ = fs::write(
        Path::new(&env::var("OUT_DIR").unwrap()).join("dyld"),
        env::var("DYLD_FALLBACK_LIBRARY_PATH").unwrap_or_else(|_| "(unset)".into()),
    );
    let out = env::var("OUT_DIR").unwrap();
    let mut js = auth().and_then(|a| jobserver::Jobserver::open(&a));
    // (child, the jobserver byte it holds; None: the implicit token)
    let mut running: Vec<(Child, Option<u8>)> = Vec::new();
    let mut implicit_free = true;
    let mut pending = JOBS;
    let mut peak = 0;
    while pending > 0 || !running.is_empty() {
        running.retain_mut(|(c, tok)| {
            if c.try_wait().unwrap().is_none() {
                return true;
            }
            match tok {
                Some(b) => {
                    js.as_mut().unwrap().give(*b);
                }
                None => implicit_free = true,
            }
            false
        });
        if pending > 0 {
            let token = if implicit_free {
                implicit_free = false;
                Some(None)
            } else {
                js.as_mut().and_then(|js| js.try_token()).map(Some)
            };
            if let Some(token) = token {
                let c = Command::new(env::current_exe().unwrap())
                    .arg("job")
                    .spawn()
                    .unwrap();
                running.push((c, token));
                pending -= 1;
                peak = peak.max(running.len());
                continue;
            }
            if js.is_some() {
                continue; // the poll waited
            }
        }
        thread::sleep(Duration::from_millis(10));
    }
    fs::write(Path::new(&out).join("peak"), format!("{peak}\n")).unwrap();
    fs::write(
        Path::new(&out).join("peak.rs"),
        format!("pub const PEAK: usize = {peak};\n"),
    )
    .unwrap();
}
