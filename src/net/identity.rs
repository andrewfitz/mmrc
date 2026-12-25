//! A machine's identity: a long-lived ed25519 key pair, kept in the state dir as `identity.key`
//! (32 secret bytes as hex, 0600). Its node id is derived from the public key, so no other
//! machine can claim it. `mmrc uninstall --purge` deletes it; a reinstall is a new machine.

use crate::remote::proto::NodeId;
use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use std::io;
use std::path::Path;

/// The identity file in the state dir.
pub const IDENTITY_FILE: &str = "identity.key";

/// A public key.
pub type PublicKey = [u8; 32];

/// This machine's key pair.
#[derive(Clone)]
pub struct Identity {
    key: SigningKey,
}

impl std::fmt::Debug for Identity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Identity({})", fingerprint(&self.public()))
    }
}

impl Identity {
    /// A fresh random identity.
    pub fn generate() -> Identity {
        let mut secret = [0u8; 32];
        getrandom::getrandom(&mut secret).expect("the OS random source");
        Identity {
            key: SigningKey::from_bytes(&secret),
        }
    }

    /// The identity in state dir `dir`, made on first use. Two processes racing to make it
    /// end with the same one: it is written to a private temp file and linked into place, and
    /// `dir` is synced so the link outlasts a power loss.
    pub fn load_or_create(dir: &Path) -> io::Result<Identity> {
        let path = dir.join(IDENTITY_FILE);
        if let Some(id) = read(&path)? {
            return Ok(id);
        }
        crate::config::create_state_dir(dir)?;
        let fresh = Identity::generate();
        // A name of its own: in a container every start has the same process id, and one that
        // was cut short leaves its file.
        let mut own = [0u8; 8];
        getrandom::getrandom(&mut own).expect("the OS random source");
        let tmp = dir.join(format!("{IDENTITY_FILE}.tmp-{}", hex(&own)));
        write_private(&tmp, &format!("{}\n", hex(&fresh.key.to_bytes())))?;
        let linked = put_new(&tmp, &path, |a, b| std::fs::hard_link(a, b));
        let _ = std::fs::remove_file(&tmp);
        match linked {
            Ok(()) => {
                sync_dir(dir);
                Ok(fresh)
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => read(&path)?.ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "identity.key is damaged")
            }),
            Err(e) => Err(e),
        }
    }

    /// The public key.
    pub fn public(&self) -> PublicKey {
        self.key.verifying_key().to_bytes()
    }

    /// The node id of the public key.
    pub fn node(&self) -> NodeId {
        node_of(&self.public())
    }

    /// `msg` signed.
    pub fn sign(&self, msg: &[u8]) -> [u8; 64] {
        self.key.sign(msg).to_bytes()
    }
}

/// Put `tmp` at `path` by `link`, unless a file is there. Where the filesystem has no hard links,
/// by a rename.
fn put_new(
    tmp: &Path,
    path: &Path,
    link: impl Fn(&Path, &Path) -> io::Result<()>,
) -> io::Result<()> {
    match link(tmp, path) {
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => {
            if path.symlink_metadata().is_ok() {
                return Err(io::ErrorKind::AlreadyExists.into());
            }
            std::fs::rename(tmp, path)
        }
        r => r,
    }
}

/// Whether `sig` is `key`'s signature of `msg`.
pub fn verify(key: &PublicKey, msg: &[u8], sig: &[u8; 64]) -> bool {
    let Ok(k) = VerifyingKey::from_bytes(key) else {
        return false;
    };
    k.verify(msg, &Signature::from_bytes(sig)).is_ok()
}

/// The node id of `key`: the first 16 bytes of its BLAKE3.
pub fn node_of(key: &PublicKey) -> NodeId {
    let mut id = [0u8; 16];
    id.copy_from_slice(&blake3::hash(key).as_bytes()[..16]);
    id
}

/// The short fingerprint people see next to a machine's name: 6 hex digits of the key's
/// BLAKE3.
pub fn fingerprint(key: &PublicKey) -> String {
    hex(&blake3::hash(key).as_bytes()[..3])
}

/// The code to compare `key` by: 16 hex digits, the first 6 its [`fingerprint`]. Another key with
/// the same fingerprint is made in minutes; one with the same 16 digits is not.
pub fn long_code(key: &PublicKey) -> String {
    hex(&node_of(key)[..8])
}

/// Whether `code` (lowercase hex) names the machine with node id `node`: its [`fingerprint`], or
/// more digits of the same.
pub fn is_code(node: &NodeId, code: &str) -> bool {
    code.len() >= 6 && hex(node).starts_with(code)
}

/// Lowercase hex.
pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// The bytes of lowercase or uppercase hex `s`.
pub fn unhex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok())
        .collect()
}

fn read(path: &Path) -> io::Result<Option<Identity>> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let bytes = unhex(text.trim())
        .filter(|b| b.len() == 32)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{}: damaged", path.display()),
            )
        })?;
    let mut secret = [0u8; 32];
    secret.copy_from_slice(&bytes);
    Ok(Some(Identity {
        key: SigningKey::from_bytes(&secret),
    }))
}

/// Write `text` to `path` (0600) through a temporary file (`<path>.tmp.<pid>`, or
/// `<stem>.tmp.<pid>` for a path with an extension) and a rename, then sync the directory so
/// the rename outlasts a power loss.
pub fn replace_private(path: &Path, text: &str) -> io::Result<()> {
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    write_private(&tmp, text)?;
    std::fs::rename(&tmp, path)?;
    let dir = path.parent().filter(|d| !d.as_os_str().is_empty());
    sync_dir(dir.unwrap_or(Path::new(".")));
    Ok(())
}

/// Flush directory `dir`'s entries (names linked, renamed or removed in it) to disk. A
/// filesystem that can't sync a directory is left as it is.
pub fn sync_dir(dir: &Path) {
    if let Ok(d) = std::fs::File::open(dir) {
        let _ = d.sync_all();
    }
}

/// `text` in a new file at `path`, readable by its owner only.
pub fn write_private(path: &Path, text: &str) -> io::Result<()> {
    use crate::sys::fs::OpenOptionsExt;
    use std::io::Write;
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    f.write_all(text.as_bytes())?;
    f.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn identity_persists_and_signs() {
        let d = tempfile::tempdir().unwrap();
        let a = Identity::load_or_create(d.path()).unwrap();
        let b = Identity::load_or_create(d.path()).unwrap();
        assert_eq!(a.public(), b.public());
        assert_eq!(a.node(), node_of(&a.public()));
        let sig = a.sign(b"hello");
        assert!(verify(&a.public(), b"hello", &sig));
        assert!(!verify(&a.public(), b"hellO", &sig));
        let other = Identity::generate();
        assert!(!verify(&other.public(), b"hello", &sig));
        use crate::sys::fs::PermissionsExt;
        let mode = std::fs::metadata(d.path().join(IDENTITY_FILE))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        let (short, long) = (fingerprint(&a.public()), long_code(&a.public()));
        assert_eq!((short.len(), long.len()), (6, 16));
        assert!(long.starts_with(&short));
        for (code, names) in [(&short[..], true), (&long[..], true), (&short[..5], false)] {
            assert_eq!(is_code(&a.node(), code), names, "{code}");
        }
        assert!(!is_code(&other.node(), &long));
    }

    /// A file left by a start that was cut short stops no later one, and a filesystem without
    /// hard links holds an identity too, never in place of one that is there.
    #[test]
    fn an_identity_is_kept_after_a_cut_and_without_hard_links() {
        let d = tempfile::tempdir().unwrap();
        let left = format!("{IDENTITY_FILE}.tmp-{}", std::process::id());
        std::fs::write(d.path().join(left), "half").unwrap();
        let a = Identity::load_or_create(d.path()).unwrap();
        assert_eq!(
            Identity::load_or_create(d.path()).unwrap().public(),
            a.public()
        );
        let none = |_: &Path, _: &Path| Err(io::ErrorKind::Unsupported.into());
        let (tmp, path) = (d.path().join("tmp"), d.path().join("new"));
        std::fs::write(&tmp, "one").unwrap();
        put_new(&tmp, &path, none).unwrap();
        std::fs::write(&tmp, "two").unwrap();
        let e = put_new(&tmp, &path, none).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "one");
    }

    #[test]
    fn damaged_identity_is_an_error() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join(IDENTITY_FILE), "zz\n").unwrap();
        assert!(Identity::load_or_create(d.path()).is_err());
    }
}
