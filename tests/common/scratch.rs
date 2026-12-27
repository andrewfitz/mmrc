//! A test's own temp dir.

use std::path::Path;
use std::time::{Duration, Instant};

/// A temp dir removed when it is dropped, retried while something still holds a file in it: on
/// Windows a program's file stays a moment after its process has exited. The drop panics if it
/// can't be removed: what the test started has not ended.
#[derive(Debug)]
pub struct Scratch(tempfile::TempDir);

impl Scratch {
    /// A new one, named `<prefix>-<pid>-` and some random letters (short: sockets go below it).
    /// The first one a process makes removes those of test processes that are gone.
    pub fn new(prefix: &str) -> Scratch {
        static SWEPT: std::sync::Once = std::sync::Once::new();
        SWEPT.call_once(|| {
            std::thread::spawn(|| sweep(&std::env::temp_dir()));
        });
        let prefix = format!("{prefix}-{}-", std::process::id());
        let mut b = tempfile::Builder::new();
        b.prefix(&prefix).rand_bytes(LETTERS);
        Scratch(b.tempdir_in(temp_dir()).unwrap())
    }

    pub fn path(&self) -> &Path {
        self.0.path()
    }
}

/// The system's temp dir by its real path: macOS names it through a link, Windows sometimes by
/// a short (8.3) name, and the tests compare paths with those a program tells.
pub fn temp_dir() -> std::path::PathBuf {
    let dir = std::env::temp_dir();
    mmrc::sys::fs::simplified(&dir.canonicalize().unwrap_or(dir))
}

const LETTERS: usize = 3;

/// Remove the dirs in `tmp` that a test process made and no longer runs to remove: one that was
/// killed leaves them.
pub fn sweep(tmp: &Path) {
    for e in std::fs::read_dir(tmp).into_iter().flatten().flatten() {
        let gone = (e.file_name().to_str().and_then(owner)).is_some_and(|p| !mmrc::sys::alive(p));
        if gone {
            let _ = std::fs::remove_dir_all(e.path());
        }
    }
}

/// The process that made the [`Scratch`] named `name`; `None` if it is not one's name.
fn owner(name: &str) -> Option<mmrc::sys::Pid> {
    let [prefix, pid, letters] = name.split('-').collect::<Vec<_>>()[..] else {
        return None;
    };
    let pid = pid.parse().ok().filter(|p| *p > 0)?;
    (prefix.len() == 3 && prefix.starts_with("rf") && letters.len() == LETTERS).then_some(pid)
}

impl Drop for Scratch {
    fn drop(&mut self) {
        // From the first failure on: on a busy machine one pass alone can take this long.
        let mut until = None;
        while let Err(e) = std::fs::remove_dir_all(self.path())
            && self.path().exists()
        {
            let until = *until.get_or_insert_with(|| Instant::now() + Duration::from_secs(20));
            if Instant::now() >= until {
                let dir = self.path().display().to_string();
                let running = super::procs::matching(&dir);
                let left = format!("{dir} cannot be removed: {e}; running: {running:#?}");
                if std::thread::panicking() {
                    eprintln!("{left}");
                    return;
                }
                panic!("{left}");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}
