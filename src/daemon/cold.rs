//! The `cache-first` mode's population setting (`incremental_populate`): a workspace unit this
//! daemon has not seen yet in its incremental dir ("cold") compiles without incremental and is
//! stored, like any cached unit, so other worktrees and machines find it. Once seen (compiled
//! cold, or found in the cache), its misses compile incrementally; the first of them makes
//! rustc's incremental state, which rustc only reuses for the same output paths.
//!
//! What is seen is kept in `<state dir>/`[`SEEN_FILE`] (each unit as a digest of its id),
//! written with the counters when it changed, so a restarted daemon knows it too.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// `<state dir>/<SEEN_FILE>`: the units seen.
pub const SEEN_FILE: &str = "incremental-seen";

/// The seen units' file kind ([`crate::daemon::keep`]).
const SEEN_KIND: crate::daemon::keep::Kind = crate::daemon::keep::Kind {
    tag: 2,
    format: 1,
    max_age: Duration::from_secs(7 * 86_400),
};

/// The setting's environment variable: `1` turns population on for a build, `0` off.
pub const ENV: &str = "MMRC_INCREMENTAL_POPULATE";

/// Units remembered, at most; past it the set starts over.
const MAX_SEEN: usize = 1 << 16;

/// One unit in one incremental dir: the dir, its crate name, crate types, `--test`, and
/// `-C metadata` values.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct UnitId {
    dir: PathBuf,
    krate: String,
    kinds: Vec<String>,
    test: bool,
    metadata: Vec<String>,
}

impl UnitId {
    /// Its digest: what [`Seen`] keeps.
    fn digest(&self) -> [u8; 16] {
        let mut h = blake3::Hasher::new();
        let mut field = |b: &[u8]| {
            h.update(&(b.len() as u64).to_le_bytes());
            h.update(b);
        };
        field(self.dir.as_os_str().as_encoded_bytes());
        field(self.krate.as_bytes());
        for k in &self.kinds {
            field(k.as_bytes());
        }
        field(&[u8::from(self.test)]);
        for m in &self.metadata {
            field(m.as_bytes());
        }
        let mut out = [0u8; 16];
        out.copy_from_slice(&h.finalize().as_bytes()[..16]);
        out
    }
}

/// The units this daemon has seen, and since its last restart those an earlier daemon saw
/// ([`Seen::open`]).
#[derive(Debug, Default)]
pub struct Seen {
    set: Mutex<HashSet<[u8; 16]>>,
    /// Changed since it was last written.
    dirty: AtomicBool,
}

impl Seen {
    /// The units [`SEEN_FILE`] at `path` holds (none if it is missing, unreadable or stale).
    pub fn open(path: &Path) -> Seen {
        let ids: Vec<[u8; 16]> = crate::daemon::keep::load(path, SEEN_KIND).unwrap_or_default();
        Seen {
            set: Mutex::new(ids.into_iter().take(MAX_SEEN).collect()),
            dirty: AtomicBool::new(false),
        }
    }

    /// Mark `id` seen: whether it was not seen before.
    pub fn first(&self, id: &UnitId) -> bool {
        let d = id.digest();
        let mut g = self.set.lock().unwrap_or_else(|e| e.into_inner());
        if g.len() >= MAX_SEEN && !g.contains(&d) {
            g.clear();
        }
        let new = g.insert(d);
        if new {
            self.dirty.store(true, Ordering::Relaxed);
        }
        new
    }

    /// Write the set to `path` if it changed since it was last written.
    pub fn save(&self, path: &Path) {
        if !self.dirty.swap(false, Ordering::Relaxed) {
            return;
        }
        let ids: Vec<[u8; 16]> = {
            let g = self.set.lock().unwrap_or_else(|e| e.into_inner());
            g.iter().copied().collect()
        };
        if let Err(e) = crate::daemon::keep::save(path, SEEN_KIND, &ids) {
            self.dirty.store(true, Ordering::Relaxed);
            tracing::debug!("writing {}: {e}", path.display());
        }
    }
}

/// Unit `a` with its incremental state in `dir`.
pub fn id_of(dir: &Path, a: &crate::args::RustcArgs) -> UnitId {
    UnitId {
        dir: dir.to_path_buf(),
        krate: a.crate_name.clone().unwrap_or_default(),
        kinds: a.crate_types.iter().map(|t| format!("{t:?}")).collect(),
        test: a.test,
        metadata: codegen_values(&a.argv, "metadata"),
    }
}

/// The values of `-C <name>=…` in `argv`, in order.
fn codegen_values(argv: &[String], name: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut it = argv.iter();
    while let Some(a) = it.next() {
        let opt = if a == "-C" || a == "--codegen" {
            it.next().map(String::as_str)
        } else {
            a.strip_prefix("-C")
                .or_else(|| a.strip_prefix("--codegen="))
        };
        if let Some(v) = opt.and_then(|o| o.strip_prefix(name)?.strip_prefix('=')) {
            out.push(v.to_string());
        }
    }
    out
}

/// Whether population is on for a request with environment `env` under `cfg`.
pub fn on(env: &[(String, String)], cfg: &crate::config::Config) -> bool {
    match crate::envutil::lookup(env, ENV) {
        Some(v) => v == "1",
        None => cfg.incremental_populate == Some(true),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(argv: &[&str]) -> crate::args::RustcArgs {
        let v: Vec<std::ffi::OsString> = argv.iter().map(|s| s.into()).collect();
        match crate::args::parse(&v, Path::new("/w")) {
            crate::args::Parsed::Args(a) => a,
            crate::args::Parsed::Unsupported(u) => panic!("{u:?}"),
        }
    }

    #[test]
    fn units_differ_by_their_metadata_kind_and_dir() {
        let lib = parsed(&[
            "--crate-name",
            "a",
            "a.rs",
            "--crate-type",
            "lib",
            "-C",
            "metadata=1",
        ]);
        let test = parsed(&["--crate-name", "a", "a.rs", "--test", "-C", "metadata=2"]);
        let d = Path::new("/i");
        assert_ne!(id_of(d, &lib), id_of(d, &test));
        assert_ne!(id_of(d, &lib), id_of(Path::new("/j"), &lib));
        assert_eq!(id_of(d, &lib), id_of(d, &lib));
        assert_eq!(codegen_values(&lib.argv, "metadata"), ["1"]);
        assert_eq!(
            codegen_values(
                &["-Cmetadata=x".into(), "--codegen=metadata=y".into()],
                "metadata"
            ),
            ["x", "y"]
        );
    }

    #[test]
    fn a_unit_is_cold_once() {
        let seen = Seen::default();
        let a = id_of(
            Path::new("/i"),
            &parsed(&["--crate-name", "a", "a.rs", "-C", "metadata=1"]),
        );
        assert!(seen.first(&a));
        assert!(!seen.first(&a));
    }

    /// The seen units outlast a restart: a daemon that opens the file its predecessor wrote
    /// knows them; a corrupt file is ignored.
    #[test]
    fn seen_units_outlast_a_restart() {
        let td = tempfile::tempdir().unwrap();
        let path = td.path().join(SEEN_FILE);
        let a = id_of(
            Path::new("/i"),
            &parsed(&["--crate-name", "a", "a.rs", "-C", "metadata=1"]),
        );
        let b = id_of(
            Path::new("/i"),
            &parsed(&["--crate-name", "b", "b.rs", "-C", "metadata=1"]),
        );
        let seen = Seen::open(&path);
        assert!(seen.first(&a));
        seen.save(&path);
        let again = Seen::open(&path);
        assert!(!again.first(&a), "seen before the restart");
        assert!(again.first(&b));
        std::fs::write(&path, b"not a seen file").unwrap();
        assert!(Seen::open(&path).first(&a), "a corrupt file is ignored");
    }

    #[test]
    fn the_setting_is_read_from_the_build_then_the_config() {
        let cfg = crate::config::Config {
            incremental_populate: Some(true),
            ..Default::default()
        };
        assert!(on(&[], &cfg));
        assert!(!on(&[(ENV.into(), "0".into())], &cfg));
        assert!(on(&[(ENV.into(), "1".into())], &Default::default()));
        assert!(!on(&[], &Default::default()));
    }
}
