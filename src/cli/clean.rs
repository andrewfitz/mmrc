//! `mmrc clean`, and the `recount` it asks a running daemon for.

use super::{control_within, human_bytes};
use crate::daemon::stores;
use crate::{config, pool, store};
use anyhow::Context;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// `recount` walks every open store again.
const RECOUNT_TIMEOUT: Duration = Duration::from_secs(300);

/// The parts of a store that `clean` empties, and the same under its sealed tree (the
/// directory skeleton stays, so a running daemon keeps working).
const STORE_PARTS: [&str; 3] = ["blobs", "entries", "manifests"];

/// Whether `name`, in a part of a store, is one the store gives: a 2-hex shard dir, or a
/// `<64 hex>` / `<64 hex>.json` file.
fn store_name(name: &str, is_dir: bool) -> bool {
    let hex = |s: &str, n: usize| s.len() == n && s.bytes().all(|b| b.is_ascii_hexdigit());
    if is_dir {
        return hex(name, 2);
    }
    hex(name.strip_suffix(".json").unwrap_or(name), 64)
}

/// Delete `p` (one of a store's own names); the bytes freed. Not following links.
fn remove_store_path(p: &Path, is_dir: bool) -> io::Result<u64> {
    let size = if is_dir {
        crate::fsutil::dir_size(p)
    } else {
        std::fs::symlink_metadata(p).map_or(0, |m| m.len())
    };
    let res = if is_dir {
        std::fs::remove_dir_all(p)
    } else {
        std::fs::remove_file(p)
    };
    match res {
        Ok(()) => Ok(size),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(0),
        Err(e) => Err(e),
    }
}

/// Empty one store root; returns the bytes freed. Only what the store names its files is
/// deleted (shard dirs and digest-named files), and a part that is not a real dir (a symlink)
/// is not looked into.
pub(crate) fn clean_store(root: &Path) -> anyhow::Result<u64> {
    let mut freed = 0;
    // Not following links: a sealed tree that is a symlink is not looked into.
    let real_dir = |p: &Path| std::fs::symlink_metadata(p).is_ok_and(|m| m.is_dir());
    let sealed = (STORE_PARTS.iter())
        .filter(|_| real_dir(&root.join(store::SEALED)))
        .map(|p| Path::new(store::SEALED).join(p));
    for part in STORE_PARTS.iter().map(PathBuf::from).chain(sealed) {
        let d = root.join(&part);
        if !std::fs::symlink_metadata(&d).is_ok_and(|m| m.is_dir()) {
            continue;
        }
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in rd.flatten() {
            // `file_type` does not follow links: a symlink is removed, never its target.
            let is_dir = e.file_type().is_ok_and(|t| t.is_dir());
            if !store_name(&e.file_name().to_string_lossy(), is_dir) {
                continue;
            }
            let p = e.path();
            freed += remove_store_path(&p, is_dir)
                .with_context(|| format!("removing {}", p.display()))?;
        }
    }
    Ok(freed)
}

/// Empty every store root ([`stores::all_roots`], and `roots` given on the command line), and
/// reclaim the pools of deleted checkouts. A root that is not a store is refused and the others
/// are still cleaned; the exit status is then 1.
pub(super) fn clean(roots: &[String]) -> anyhow::Result<i32> {
    let cfg = config::Config::load_or_last_good(&config::paths()).0;
    let mut all = stores::all_roots(&cfg);
    for r in roots.iter().map(PathBuf::from) {
        if !all.contains(&r) {
            all.push(r);
        }
    }
    let default = config::paths().dir.join("store");
    let mut failed = false;
    for (root, res) in clean_roots_in(&all, &default) {
        match res {
            Ok(freed) => println!(
                "mmrc: cleaned {}: freed {}",
                root.display(),
                human_bytes(freed)
            ),
            Err(why) => {
                failed = true;
                eprintln!("mmrc: not cleaning {}: {why}", root.display());
            }
        }
    }
    let pools = pool::reclaim_stale(&cfg.pool_root_dir());
    if pools.pools > 0 || pools.leased > 0 {
        println!(
            "mmrc: reclaimed {} pools of deleted checkouts: freed {}{}",
            pools.pools,
            human_bytes(pools.freed),
            if pools.leased > 0 {
                format!(" ({} leased slots kept)", pools.leased)
            } else {
                String::new()
            }
        );
    }
    // A running daemon keeps an index of each store it has open: have it rebuild them, also
    // after a root failed part-way (its index would count files gone). No
    // daemon is fine (it walks each store when it opens it).
    let recount = control_within(
        &config::paths().socket,
        crate::protocol::Control::Recount,
        RECOUNT_TIMEOUT,
    );
    if let Some(why) = recount_problem(recount) {
        failed = true;
        eprintln!(
            "mmrc: the running daemon did not count the stores again ({why}): restart it \
             (`mmrc stop`; the next build starts it) so its cache figures are right"
        );
    }
    Ok(if failed { 1 } else { 0 })
}

/// What went wrong with the daemon's `Recount`, if anything: no daemon running is fine.
fn recount_problem(r: io::Result<crate::protocol::ControlReply>) -> Option<String> {
    match r {
        Ok(crate::protocol::ControlReply::Done) => None,
        Ok(other) => Some(format!("it answered {other:?}")),
        Err(e) if super::no_daemon(&e) => None,
        Err(e) => Some(e.to_string()),
    }
}

/// [`clean_roots_in`] with no root trusted unmarked (tests).
#[cfg(test)]
fn clean_roots(all: &[PathBuf]) -> Vec<(PathBuf, Result<u64, String>)> {
    clean_roots_in(all, Path::new(""))
}

/// Clean each of `all`: the bytes freed, or why it was refused or failed. `default` (the state
/// dir's own store) is cleaned as it is; any other root only if [`store::check_store_root`]
/// accepts it (marked, or nothing but a store's files): a `[[store]]` root or a path given
/// that holds the user's files is refused untouched (uninstall's rule).
fn clean_roots_in(all: &[PathBuf], default: &Path) -> Vec<(PathBuf, Result<u64, String>)> {
    all.iter()
        .map(|root| {
            let res = if root != default
                && let Err(why) = store::check_store_root(root)
            {
                Err(why)
            } else {
                clean_store(root).map_err(|e| format!("{e:#}"))
            };
            (root.clone(), res)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_treats_an_empty_root_as_clean() {
        let d = tempfile::tempdir().unwrap();
        let empty = d.path().join("store");
        std::fs::create_dir(&empty).unwrap();
        assert_eq!(
            clean_roots(std::slice::from_ref(&empty)),
            vec![(empty.clone(), Ok(0))]
        );
        // A non-empty dir that is not a store is still refused.
        let other = d.path().join("home");
        std::fs::create_dir(&other).unwrap();
        std::fs::write(other.join("precious.txt"), b"x").unwrap();
        assert!(clean_roots(std::slice::from_ref(&other))[0].1.is_err());
        assert!(other.join("precious.txt").exists());
        // The state dir's own store is cleaned as it is.
        assert!(
            clean_roots_in(std::slice::from_ref(&other), &other)[0]
                .1
                .is_ok()
        );
        assert!(other.join("precious.txt").exists());
    }

    /// `mmrc clean .` in a project with a `manifests/` dir (deploy
    /// configs) leaves it alone: the project is no store.
    #[test]
    fn clean_leaves_a_project_with_a_manifests_dir_alone() {
        let d = tempfile::tempdir().unwrap();
        let proj = d.path().join("proj");
        std::fs::create_dir_all(proj.join("manifests")).unwrap();
        std::fs::create_dir_all(proj.join("src")).unwrap();
        std::fs::write(proj.join("Cargo.toml"), "[package]").unwrap();
        std::fs::write(proj.join("manifests/deploy.yaml"), "mine").unwrap();
        let res = clean_roots(std::slice::from_ref(&proj));
        let why = res[0].1.as_ref().unwrap_err();
        assert!(why.contains("not a mmrc store"), "{why}");
        assert!(proj.join("manifests/deploy.yaml").exists());
    }

    /// In a store, a part that is a symlink is not followed, and what is not
    /// named as the store names its files stays.
    #[test]
    fn clean_skips_symlinked_parts_and_foreign_names() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("store");
        drop(store::Store::open(&root, 1 << 30).unwrap());
        let elsewhere = d.path().join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        std::fs::write(elsewhere.join("mine.txt"), "mine").unwrap();
        std::fs::remove_dir(root.join("entries")).unwrap();
        crate::sys::fs::symlink(&elsewhere, root.join("entries")).unwrap();
        std::fs::write(root.join("blobs/notes.txt"), "mine").unwrap();
        assert!(clean_roots(std::slice::from_ref(&root))[0].1.is_ok());
        assert!(elsewhere.join("mine.txt").exists());
        assert!(root.join("blobs/notes.txt").exists());
    }

    /// A root refused does not stop the others being cleaned.
    #[test]
    fn clean_cleans_the_other_roots_when_one_is_refused() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("store");
        let s = store::Store::open(&root, 1 << 30).unwrap();
        let f = d.path().join("f");
        std::fs::write(&f, b"hello").unwrap();
        s.put_blob(&f).unwrap();
        let other = d.path().join("home");
        std::fs::create_dir(&other).unwrap();
        std::fs::write(other.join("precious.txt"), b"x").unwrap();
        let res = clean_roots(&[other.clone(), root.clone()]);
        assert!(res[0].1.is_err());
        assert_eq!(res[1], (root.clone(), Ok(5)));
        assert_eq!(s.size_bytes(), 0);
        assert!(other.join("precious.txt").exists());
    }

    #[test]
    fn clean_store_keeps_skeleton() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("store");
        let s = store::Store::open(&root, 1 << 30).unwrap();
        let f = d.path().join("f");
        std::fs::write(&f, b"hello").unwrap();
        s.put_blob(&f).unwrap();
        assert!(s.size_bytes() > 0);
        assert_eq!(clean_store(&root).unwrap(), 5);
        assert_eq!(s.size_bytes(), 0);
        for p in STORE_PARTS {
            assert!(root.join(p).is_dir());
        }
        // Still usable.
        s.put_blob(&f).unwrap();
        assert_eq!(s.size_bytes(), 5);
    }

    /// An encrypted store's sealed files go too; its skeleton stays.
    #[test]
    fn clean_store_empties_the_sealed_tree() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("store");
        let key = crate::seal::SealKey::from_bytes(&[1; 32]);
        let sealing = crate::seal::Sealing::with_key(true, Some(key));
        let s = store::Store::open_sealed(&root, 1 << 30, false, sealing).unwrap();
        let f = d.path().join("f");
        std::fs::write(&f, b"hello").unwrap();
        s.put_blob(&f).unwrap();
        assert_eq!(s.size_bytes(), 5);
        assert_eq!(clean_store(&root).unwrap(), crate::seal::sealed_len(5));
        assert_eq!(s.size_bytes(), 0);
        assert!(root.join(store::SEALED).join("blobs").is_dir());
    }
}
