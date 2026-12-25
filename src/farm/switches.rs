//! The operator's switches: serve and send, each on or off with the
//! machine that set it and when, kept in `<state dir>/switches.json` so they persist across
//! restarts. Last write wins, visibly (its "set by").

use super::Switch;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

/// The file in the state dir.
pub const FILE: &str = "switches.json";

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
struct Kept {
    on: bool,
    by: String,
    /// Unix seconds (this machine's clock; only durations leave it).
    at: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
struct File {
    serve: Option<Kept>,
    send: Option<Kept>,
}

/// Which switch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Which {
    Serve,
    Send,
}

/// The switches of one daemon.
#[derive(Debug)]
pub struct Switches {
    path: PathBuf,
    file: Mutex<File>,
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

impl Switches {
    /// The switches kept in state dir `dir` (all on when there is no file, or it is unreadable).
    pub fn open(dir: &Path) -> Switches {
        let path = dir.join(FILE);
        let file = std::fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        Switches {
            path,
            file: Mutex::new(file),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, File> {
        self.file.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Whether `which` is on.
    pub fn on(&self, which: Which) -> bool {
        self.get(which).on
    }

    /// `which` as the summary shows it.
    pub fn get(&self, which: Which) -> Switch {
        let f = self.lock();
        let k = match which {
            Which::Serve => &f.serve,
            Which::Send => &f.send,
        };
        match k {
            Some(k) => Switch {
                on: k.on,
                by: Some(k.by.clone()),
                ago_secs: Some(now_secs().saturating_sub(k.at)),
                held: false,
                until: None,
            },
            None => Switch::default(),
        }
    }

    /// Set `which` to `on`, by machine `by`, and save. Logged on this machine.
    pub fn set(&self, which: Which, on: bool, by: &str) -> std::io::Result<()> {
        let mut f = self.lock();
        let k = Some(Kept {
            on,
            by: by.to_string(),
            at: now_secs(),
        });
        match which {
            Which::Serve => f.serve = k,
            Which::Send => f.send = k,
        }
        let text = serde_json::to_vec_pretty(&*f).map_err(std::io::Error::other)?;
        crate::daemon::ingest::write_atomic(&self.path, &text, 0o644)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn switches_persist_with_who_set_them() {
        let td = tempfile::tempdir().unwrap();
        let s = Switches::open(td.path());
        assert!(s.on(Which::Serve));
        assert_eq!(s.get(Which::Send), Switch::default());
        s.set(Which::Serve, false, "node-m").unwrap();
        let again = Switches::open(td.path());
        assert!(!again.on(Which::Serve));
        let g = again.get(Which::Serve);
        assert_eq!(g.by.as_deref(), Some("node-m"));
        assert!(g.ago_secs.is_some_and(|a| a < 5));
        assert!(again.on(Which::Send));
    }
}
