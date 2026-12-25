//! The dir a checkout's cargo builds in without the pool: its own `target`, or the target dir a
//! config or variable names. One cargo builds there at a time, and every other waits for its
//! lock. [`OwnDir::claim`] says whether a run would wait there, and keeps the dir for the run
//! if it would not.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The state dir's file of claims, a line each: `<pid> <its start time> <unix time> <lock>`.
/// Read and rewritten under its own lock.
pub const CLAIMS_FILE: &str = "own-dirs";

/// How long a claim stands for a cargo that has not taken its lock yet (it reads the manifests
/// first, which takes a while on a busy machine). From then on the lock alone tells.
const CLAIM_FOR: Duration = Duration::from_secs(60);

/// A dir cargo builds in, by the lock files a cargo building there holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OwnDir {
    pub(crate) locks: Vec<PathBuf>,
}

impl OwnDir {
    /// Whether another process holds one of its locks now.
    fn held(&self) -> bool {
        self.locks.iter().any(|l| crate::pool::held(l))
    }

    /// Take the dir for the cargo this process runs (or becomes), unless another cargo builds
    /// there or was just sent there: false then. Runs started at the same instant see one
    /// another's claims, so one of them gets the dir. Without a usable state dir only the locks
    /// tell.
    pub(crate) fn claim(&self, state_dir: &Path) -> bool {
        if self.held() {
            return false;
        }
        self.claim_as(state_dir, std::process::id())
            .unwrap_or_else(|| !self.held())
    }

    fn claim_as(&self, state_dir: &Path, pid: u32) -> Option<bool> {
        crate::config::create_state_dir(state_dir).ok()?;
        let mut f = File::options()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(state_dir.join(CLAIMS_FILE))
            .ok()?;
        if !crate::pool::flock(&f, crate::sys::LOCK_EX) {
            return None;
        }
        let mut text = String::new();
        f.read_to_string(&mut text).ok()?;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?
            .as_secs();
        let names: Vec<String> = self.locks.iter().map(|l| name(l)).collect();
        // This process's own earlier claims go: it builds in one dir.
        let mine = format!("{pid} ");
        let standing: Vec<&str> = text
            .lines()
            .filter(|l| !l.starts_with(&mine) && stands(l, now))
            .collect();
        let theirs = |l: &&str| {
            l.rsplit(' ')
                .next()
                .is_some_and(|n| names.iter().any(|m| m == n))
        };
        if standing.iter().any(theirs) || self.held() {
            return Some(false);
        }
        let start = start_time(pid)?;
        let mut out = String::new();
        for l in standing {
            out.push_str(l);
            out.push('\n');
        }
        for n in &names {
            out.push_str(&format!("{pid} {start} {now} {n}\n"));
        }
        f.seek(SeekFrom::Start(0)).ok()?;
        f.set_len(0).ok()?;
        f.write_all(out.as_bytes()).ok()?;
        Some(true)
    }
}

/// Whether claim `line` still counts at unix time `now`: younger than [`CLAIM_FOR`], by a
/// process that runs.
fn stands(line: &str, now: u64) -> bool {
    let mut w = line.split(' ').map(str::parse::<u64>);
    let (Some(Ok(pid)), Some(Ok(start)), Some(Ok(at))) = (w.next(), w.next(), w.next()) else {
        return false;
    };
    now >= at
        && now - at < CLAIM_FOR.as_secs()
        && u32::try_from(pid).is_ok_and(|p| start_time(p) == Some(start))
}

fn start_time(pid: u32) -> Option<u64> {
    crate::daemon::procwatch::start_time(pid as crate::sys::Pid)
}

/// What a claim calls the lock file at `path`.
fn name(path: &Path) -> String {
    let hash = blake3::hash(path.as_os_str().as_encoded_bytes());
    hash.to_hex()[..24].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn own(dir: &Path) -> OwnDir {
        OwnDir {
            locks: vec![dir.join("debug/.cargo-build-lock")],
        }
    }

    /// One claims a free dir; another process does not get it until the first has gone or its
    /// claim is old. Other dirs are not concerned.
    #[test]
    fn a_dir_is_claimed_once() {
        let d = tempfile::tempdir().unwrap();
        let state = d.path().join("state");
        let (a, b) = (own(&d.path().join("a")), own(&d.path().join("b")));
        let mut other = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "owndir::tests::wait_child", "--ignored"])
            .env("MMRC_OWNDIR_TEST", "1")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        assert_eq!(a.claim_as(&state, other.id()), Some(true));
        assert!(!a.claim(&state));
        assert!(b.claim(&state));
        assert!(b.claim(&state), "ours already");
        // Too old: its cargo holds the lock by now, or never will.
        let file = state.join(CLAIMS_FILE);
        let text = std::fs::read_to_string(&file).unwrap();
        let old: String = text
            .lines()
            .map(|l| {
                let w: Vec<&str> = l.split(' ').collect();
                let at = w[2].parse::<u64>().unwrap() - CLAIM_FOR.as_secs();
                format!("{} {} {at} {}\n", w[0], w[1], w[3])
            })
            .collect();
        std::fs::write(&file, old).unwrap();
        assert!(a.claim(&state));
        // Held by a cargo, whoever claims.
        let c = own(&d.path().join("c"));
        std::fs::create_dir_all(d.path().join("c/debug")).unwrap();
        let lock = File::create(&c.locks[0]).unwrap();
        crate::sys::flock(&lock, crate::sys::LOCK_EX).unwrap();
        assert!(!c.claim(&state));
        drop(lock);
        assert_eq!(c.claim_as(&state, other.id()), Some(true));
        assert!(!c.claim(&state));
        drop(other.stdin.take());
        other.wait().unwrap();
        assert!(c.claim(&state), "the one that claimed it has gone");
    }

    /// The other process of [`a_dir_is_claimed_once`]: runs until its stdin closes.
    #[test]
    #[ignore = "run by a_dir_is_claimed_once"]
    fn wait_child() {
        if std::env::var_os("MMRC_OWNDIR_TEST").is_some() {
            let _ = std::io::stdin().read(&mut [0]);
        }
    }
}
