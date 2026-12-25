//! Whose state dir it is. A state dir copied to another machine (a cloned home, a migration, a
//! backup restored elsewhere) brings the first one's `identity.key` along: two machines with one
//! key are one member of the farm to all others, which would see it jump between addresses, and
//! to each other they are "itself". So the machine is noted beside the key, and a daemon that
//! starts on another one puts the identity and the farm aside: this machine gets its own, and
//! joins the farm as any machine does. Back on the first machine (a state dir on a drive that
//! moves), what was put aside for it is taken up again.
//!
//! It decides that only where it is sure ([`Machine::is`]); else the dir stays as it is.

use crate::net::identity::{IDENTITY_FILE, hex, sync_dir, write_private};
use std::io;
use std::path::{Path, PathBuf};

/// The machine a state dir belongs to: a digest of its id and one of its host name.
pub const MACHINE_FILE: &str = "identity.machine";

/// What of a state dir belongs to one machine.
const OWNED: [&str; 4] = [
    IDENTITY_FILE,
    crate::farm::membership::FARM_FILE,
    crate::farm::membership::LOCAL_FILE,
    crate::farm::pin::PIN_FILE,
];

/// Between a file's name and the machine it was put aside for.
const ASIDE: &str = ".of-";

/// A machine, by digests: the file goes along when the dir is copied, so it holds no name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Machine {
    id: String,
    host: String,
    /// The id is the hardware's (macOS): no reinstall or reset changes it.
    hardware: bool,
}

impl Machine {
    /// This machine; `None` where nothing tells it from another for good (a container, whose id
    /// may be new at every start, or a system without an id).
    pub fn this() -> Option<Machine> {
        if crate::sys::in_container() {
            return None;
        }
        let id = crate::sys::machine_id()?;
        Some(Machine::of(
            &id,
            &crate::sys::hostname(),
            cfg!(target_os = "macos"),
        ))
    }

    fn of(id: &str, host: &str, hardware: bool) -> Machine {
        let digest = |what: &str, s: &str| {
            let d = blake3::derive_key(&format!("mmrc 2026-12 state dir {what}"), s.as_bytes());
            hex(&d[..8])
        };
        Machine {
            id: digest("machine", id),
            host: digest("host", host),
            hardware,
        }
    }

    /// Whether the machine noted as `id` and `host` is this one. An id that is not the
    /// hardware's may be made anew on the same machine (a system that starts from an image, a
    /// reset `/etc/machine-id`), so there another host name must say so too.
    fn is(&self, id: &str, host: &str) -> bool {
        id == self.id || (!self.hardware && host == self.host)
    }
}

/// Make state dir `dir` this machine's own ([`Machine::this`]) before its identity is read: if it
/// is another machine's, what belongs to that one is put aside. A dir on a network drive is left
/// as it is: the machines that share it would take it from each other at every start. A failure
/// leaves the dir as it is and is logged.
pub fn claim(dir: &Path) {
    let Some(me) = Machine::this() else { return };
    if crate::sys::fs::on_network(dir) {
        return;
    }
    if let Err(e) = claim_for(dir, &me) {
        tracing::warn!("noting whose state dir {} is: {e}", dir.display());
    }
}

/// [`claim`] for machine `me`. Whether the dir was another's.
fn claim_for(dir: &Path, me: &Machine) -> io::Result<bool> {
    let file = dir.join(MACHINE_FILE);
    let noted = match std::fs::read_to_string(&file) {
        Ok(t) => t,
        Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e),
    };
    let mut words = noted.split_whitespace();
    let was = words.next().zip(words.next()).filter(|(id, _)| {
        // It names files.
        id.len() == 16 && id.bytes().all(|b| b.is_ascii_hexdigit())
    });
    let now = format!("{} {}\n", me.id, me.host);
    let theirs = was.filter(|(id, host)| !me.is(id, host)).map(|(id, _)| id);
    if noted != now {
        crate::config::create_state_dir(dir)?;
        // On disk before anything moves: a full disk stops it here.
        let next = file.with_extension(format!("tmp.{}", std::process::id()));
        let _ = std::fs::remove_file(&next);
        write_private(&next, &now)?;
        if let Some(theirs) = theirs {
            // The key last: until it is moved, the dir is still theirs.
            for f in OWNED.iter().rev() {
                put(&dir.join(f), &aside(dir, f, theirs))?;
            }
        }
        std::fs::rename(&next, &file)?;
        sync_dir(dir);
    }
    // The note says so by now: the next start goes on where this one is cut short.
    for f in OWNED {
        let own = dir.join(f);
        if !own.exists() {
            put(&aside(dir, f, &me.id), &own)?;
        }
    }
    if let Some(theirs) = theirs {
        tracing::warn!(
            "{} came from another machine: its identity and farm are kept as *{ASIDE}{theirs}; \
             this machine has its own",
            dir.display()
        );
    }
    Ok(theirs.is_some())
}

/// Where `dir`'s file `name` is put aside for the machine noted as `id`.
fn aside(dir: &Path, name: &str, id: &str) -> PathBuf {
    dir.join(format!("{name}{ASIDE}{id}"))
}

/// Rename `from`, if there is one, to `to`.
fn put(from: &Path, to: &Path) -> io::Result<()> {
    match std::fs::rename(from, to) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        r => r,
    }
}

/// The farm files in `dir` put aside for other machines.
pub fn farms_aside(dir: &Path) -> Vec<PathBuf> {
    let start = format!("{}{ASIDE}", crate::farm::membership::FARM_FILE);
    let Ok(list) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    (list.flatten())
        .filter(|e| {
            e.file_name()
                .to_str()
                .is_some_and(|n| n.starts_with(&start))
        })
        .map(|e| e.path())
        .collect()
}

/// Whether `name` is a file put aside.
pub fn is_aside(name: &str) -> bool {
    OWNED.iter().any(|f| {
        name.strip_prefix(f)
            .is_some_and(|rest| rest.starts_with(ASIDE))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::identity::Identity;

    fn key(dir: &Path) -> [u8; 32] {
        Identity::load_or_create(dir).unwrap().public()
    }

    /// The copy gets an identity and a farm of its own, the first machine keeps its own, and
    /// each has its own again if one dir goes back and forth.
    #[test]
    fn a_copied_state_dir_becomes_this_machines_own() {
        let td = tempfile::tempdir().unwrap();
        let dir = td.path();
        let a = Machine::of("uuid-a", "laptop", true);
        let b = Machine::of("uuid-b", "laptop", true);
        assert!(!claim_for(dir, &a).unwrap(), "nobody's");
        let of_a = key(dir);
        std::fs::write(dir.join("farm.json"), "a's farm").unwrap();
        std::fs::write(dir.join("config.toml"), "x").unwrap();
        assert!(!claim_for(dir, &a).unwrap());
        assert_eq!(key(dir), of_a);

        assert!(claim_for(dir, &b).unwrap());
        assert!(!dir.join("farm.json").exists());
        assert!(
            dir.join("config.toml").exists(),
            "only what is one machine's"
        );
        assert_eq!(farms_aside(dir).len(), 1);
        let of_b = key(dir);
        assert_ne!(of_a, of_b);
        assert!(!claim_for(dir, &b).unwrap());
        assert_eq!(key(dir), of_b);

        assert!(claim_for(dir, &a).unwrap());
        assert_eq!(key(dir), of_a);
        assert_eq!(
            std::fs::read_to_string(dir.join("farm.json")).unwrap(),
            "a's farm"
        );
        assert!(claim_for(dir, &b).unwrap());
        assert_eq!(key(dir), of_b);
        let names = std::fs::read_dir(dir).unwrap().flatten();
        for n in names.map(|e| e.file_name().into_string().unwrap()) {
            assert!(
                crate::uninstall::state_owned(&n) || n == "config.toml",
                "uninstall leaves {n}"
            );
        }
    }

    /// Where the note can't be written nothing moves, and a start cut short after it is gone on
    /// with: no machine loses its identity or takes the other's.
    #[test]
    fn a_start_cut_short_loses_no_identity() {
        let td = tempfile::tempdir().unwrap();
        let dir = td.path();
        let a = Machine::of("uuid-a", "laptop", true);
        let b = Machine::of("uuid-b", "laptop", true);
        claim_for(dir, &a).unwrap();
        let of_a = key(dir);
        claim_for(dir, &b).unwrap();
        let of_b = key(dir);
        claim_for(dir, &a).unwrap();

        // A dir where the note's new text goes: it can't be written.
        let tmp = dir.join(format!("identity.tmp.{}", std::process::id()));
        std::fs::create_dir(&tmp).unwrap();
        assert!(claim_for(dir, &b).is_err());
        assert_eq!(key(dir), of_a);
        std::fs::remove_dir(&tmp).unwrap();

        // Cut short with the first machine's put aside and the note written.
        put(&dir.join(IDENTITY_FILE), &aside(dir, IDENTITY_FILE, &a.id)).unwrap();
        std::fs::write(dir.join(MACHINE_FILE), format!("{} {}\n", b.id, b.host)).unwrap();
        assert!(!claim_for(dir, &b).unwrap());
        assert_eq!(key(dir), of_b);
        assert!(claim_for(dir, &a).unwrap());
        assert_eq!(key(dir), of_a);
    }

    /// An identity from before the machine was noted stays, and so does one whose machine got a
    /// new id, or a new name, but not both.
    #[test]
    fn the_same_machine_keeps_its_identity() {
        let td = tempfile::tempdir().unwrap();
        let dir = td.path();
        let was = key(dir);
        let m = |id: &str, host: &str| Machine::of(id, host, false);
        for me in [
            m("1", "box"),
            m("2", "box"),
            m("2", "renamed"),
            m("3", "renamed"),
        ] {
            assert!(!claim_for(dir, &me).unwrap(), "{me:?}");
            assert_eq!(key(dir), was);
        }
        // A damaged note says nothing.
        std::fs::write(dir.join(MACHINE_FILE), "../../x y\n").unwrap();
        assert!(!claim_for(dir, &m("9", "other")).unwrap());
        assert_eq!(key(dir), was);
        assert!(claim_for(dir, &m("8", "third")).unwrap());
        assert_ne!(key(dir), was);
    }

    /// The note holds no name.
    #[test]
    fn the_note_is_of_digests() {
        let td = tempfile::tempdir().unwrap();
        claim_for(td.path(), &Machine::of("some-id", "some-host", false)).unwrap();
        let note = std::fs::read_to_string(td.path().join(MACHINE_FILE)).unwrap();
        assert!(!note.contains("some"), "{note}");
        // This machine is told the same way each time.
        assert_eq!(Machine::this(), Machine::this());
        #[cfg(target_os = "macos")]
        assert!(Machine::this().is_some());
        assert!(!crate::sys::fs::on_network(td.path()));
    }
}
