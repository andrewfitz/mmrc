//! The machine's cache key, which seals an encrypted store: 32 random bytes the daemon makes on
//! first use and keeps in the OS secret store. On macOS that is the login Keychain (a generic
//! password, service [`KEYCHAIN_SERVICE`], account the state dir), read with user interaction
//! off: a locked Keychain, or one that would ask whether this binary may read the item, is
//! [`KeyError::Locked`], never a prompt. Elsewhere it is the file [`CACHE_KEY_FILE`] in the state
//! dir (the secret as hex, 0600). Builds with test hooks always use the file, never the
//! Keychain.

use crate::seal::{KeyStore, SealKey};
use std::io;
use std::path::{Path, PathBuf};

/// The key's file in the state dir, where the file is the secret store.
pub const CACHE_KEY_FILE: &str = "cache.key";

/// The Keychain service of the key's item.
pub const KEYCHAIN_SERVICE: &str = "mmrc cache key";

/// Why there is no key.
#[derive(Debug)]
pub enum KeyError {
    /// None was ever made (or it was deleted), and none was to be made.
    Missing,
    /// The secret store holds one but won't give it now (locked, or this binary not allowed).
    Locked(String),
    /// It is there but not a key.
    Damaged(String),
    /// The secret store failed.
    Io(io::Error),
}

impl std::fmt::Display for KeyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            KeyError::Missing => f.write_str("the cache key is missing"),
            KeyError::Locked(why) => write!(f, "the cache key cannot be read now ({why})"),
            KeyError::Damaged(why) => write!(f, "the cache key is damaged ({why})"),
            KeyError::Io(e) => write!(f, "the cache key's store failed ({e})"),
        }
    }
}

/// A daemon's key store: its state dir (the file, or the Keychain item's account), and its
/// test hooks.
pub struct KeySource {
    dir: PathBuf,
    hooks: crate::daemon::hooks::Hooks,
}

impl KeySource {
    pub fn new(dir: &Path, hooks: crate::daemon::hooks::Hooks) -> KeySource {
        KeySource {
            dir: dir.to_path_buf(),
            hooks,
        }
    }
}

impl KeyStore for KeySource {
    fn load(&self, create: bool) -> Result<SealKey, KeyError> {
        if self.hooks.cache_key_locked() {
            return Err(KeyError::Locked("test hook".into()));
        }
        load_or_create(&self.dir, create)
    }
}

/// The key of state dir `dir`, made (and stored) first if there is none and `create`.
pub fn load_or_create(dir: &Path, create: bool) -> Result<SealKey, KeyError> {
    let secret = match backend::read(dir)? {
        Some(s) => s,
        None if !create => return Err(KeyError::Missing),
        None => backend::create(dir, &SealKey::generate())?,
    };
    Ok(SealKey::from_bytes(&secret))
}

/// Delete the key of state dir `dir` from the secret store (`mmrc uninstall --purge`): true if
/// one was deleted. The file, where it is the store, goes with the state dir.
pub fn delete(dir: &Path) -> io::Result<bool> {
    backend::delete(dir)
}

/// 32 bytes from lowercase or uppercase hex `text` (surrounding space ignored).
fn parse_secret(text: &str) -> Result<[u8; 32], KeyError> {
    crate::net::identity::unhex(text.trim())
        .and_then(|b| <[u8; 32]>::try_from(b).ok())
        .ok_or_else(|| KeyError::Damaged("not 32 bytes of hex".into()))
}

/// The key as a file in the state dir.
#[cfg_attr(
    all(target_os = "macos", not(any(test, feature = "test-hooks"))),
    allow(dead_code)
)]
mod file {
    use super::*;

    pub fn read(dir: &Path) -> Result<Option<[u8; 32]>, KeyError> {
        match std::fs::read_to_string(dir.join(CACHE_KEY_FILE)) {
            Ok(t) => parse_secret(&t).map(Some),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
                Err(KeyError::Locked(e.to_string()))
            }
            Err(e) => Err(KeyError::Io(e)),
        }
    }

    /// Store `fresh` unless a key is there: two daemons racing end with the same key (written
    /// to a private temp file, linked into place).
    pub fn create(dir: &Path, fresh: &[u8; 32]) -> Result<[u8; 32], KeyError> {
        crate::config::create_state_dir(dir).map_err(KeyError::Io)?;
        let path = dir.join(CACHE_KEY_FILE);
        let tmp = dir.join(format!("{CACHE_KEY_FILE}.tmp-{}", std::process::id()));
        let _ = std::fs::remove_file(&tmp);
        let text = format!("{}\n", crate::net::identity::hex(fresh));
        crate::net::identity::write_private(&tmp, &text).map_err(KeyError::Io)?;
        let linked = std::fs::hard_link(&tmp, &path);
        let _ = std::fs::remove_file(&tmp);
        match linked {
            Ok(()) => Ok(*fresh),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                read(dir)?.ok_or(KeyError::Missing)
            }
            Err(e) => Err(KeyError::Io(e)),
        }
    }

    pub fn delete(dir: &Path) -> io::Result<bool> {
        match std::fs::remove_file(dir.join(CACHE_KEY_FILE)) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }
}

#[cfg(not(all(target_os = "macos", not(any(test, feature = "test-hooks")))))]
use file as backend;

#[cfg(all(target_os = "macos", not(any(test, feature = "test-hooks"))))]
use keychain as backend;

/// The key as a generic password in the login Keychain, through the Security framework.
#[cfg(all(target_os = "macos", not(any(test, feature = "test-hooks"))))]
mod keychain {
    use super::*;
    use std::ffi::c_void;

    #[link(name = "Security", kind = "framework")]
    unsafe extern "C" {
        fn SecKeychainSetUserInteractionAllowed(state: u8) -> i32;
        fn SecKeychainFindGenericPassword(
            keychain_or_array: *const c_void,
            service_len: u32,
            service: *const u8,
            account_len: u32,
            account: *const u8,
            password_len: *mut u32,
            password: *mut *mut c_void,
            item: *mut *mut c_void,
        ) -> i32;
        fn SecKeychainAddGenericPassword(
            keychain: *const c_void,
            service_len: u32,
            service: *const u8,
            account_len: u32,
            account: *const u8,
            password_len: u32,
            password: *const c_void,
            item: *mut *mut c_void,
        ) -> i32;
        fn SecKeychainItemFreeContent(attrs: *mut c_void, data: *mut c_void) -> i32;
        fn SecKeychainItemDelete(item: *mut c_void) -> i32;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFRelease(cf: *const c_void);
    }

    const ERR_ITEM_NOT_FOUND: i32 = -25300;
    const ERR_DUPLICATE_ITEM: i32 = -25299;

    /// The item's account: the state dir, so each state dir has its own key.
    fn account(dir: &Path) -> String {
        dir.display().to_string()
    }

    fn no_interaction() {
        // SAFETY: a process-wide flag; no pointers.
        unsafe {
            SecKeychainSetUserInteractionAllowed(0);
        }
    }

    fn status(code: i32) -> String {
        format!("Keychain status {code}")
    }

    pub fn read(dir: &Path) -> Result<Option<[u8; 32]>, KeyError> {
        no_interaction();
        let acct = account(dir);
        let (mut len, mut data) = (0u32, std::ptr::null_mut());
        // SAFETY: the lengths match the buffers; the item ref is not requested; the data is
        // freed below with the function the framework names for it.
        let code = unsafe {
            SecKeychainFindGenericPassword(
                std::ptr::null(),
                KEYCHAIN_SERVICE.len() as u32,
                KEYCHAIN_SERVICE.as_ptr(),
                acct.len() as u32,
                acct.as_ptr(),
                &mut len,
                &mut data,
                std::ptr::null_mut(),
            )
        };
        match code {
            0 => {}
            ERR_ITEM_NOT_FOUND => return Ok(None),
            c => return Err(KeyError::Locked(status(c))),
        }
        // SAFETY: the framework returned `len` bytes at `data`.
        let bytes = unsafe { std::slice::from_raw_parts(data as *const u8, len as usize) }.to_vec();
        // SAFETY: `data` came from SecKeychainFindGenericPassword.
        unsafe {
            SecKeychainItemFreeContent(std::ptr::null_mut(), data);
        }
        parse_secret(&String::from_utf8_lossy(&bytes)).map(Some)
    }

    pub fn create(dir: &Path, fresh: &[u8; 32]) -> Result<[u8; 32], KeyError> {
        no_interaction();
        let acct = account(dir);
        let text = crate::net::identity::hex(fresh);
        // SAFETY: the lengths match the buffers; the item ref is not requested.
        let code = unsafe {
            SecKeychainAddGenericPassword(
                std::ptr::null(),
                KEYCHAIN_SERVICE.len() as u32,
                KEYCHAIN_SERVICE.as_ptr(),
                acct.len() as u32,
                acct.as_ptr(),
                text.len() as u32,
                text.as_ptr() as *const c_void,
                std::ptr::null_mut(),
            )
        };
        match code {
            0 => Ok(*fresh),
            ERR_DUPLICATE_ITEM => read(dir)?.ok_or(KeyError::Missing),
            c => Err(KeyError::Locked(status(c))),
        }
    }

    pub fn delete(dir: &Path) -> io::Result<bool> {
        no_interaction();
        let acct = account(dir);
        let mut item = std::ptr::null_mut();
        // SAFETY: as in `read`, asking for the item ref instead of the data.
        let code = unsafe {
            SecKeychainFindGenericPassword(
                std::ptr::null(),
                KEYCHAIN_SERVICE.len() as u32,
                KEYCHAIN_SERVICE.as_ptr(),
                acct.len() as u32,
                acct.as_ptr(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut item,
            )
        };
        match code {
            0 => {}
            ERR_ITEM_NOT_FOUND => return Ok(false),
            c => return Err(io::Error::other(status(c))),
        }
        // SAFETY: `item` is the ref the framework returned; released once.
        let code = unsafe {
            let c = SecKeychainItemDelete(item);
            CFRelease(item);
            c
        };
        if code == 0 {
            Ok(true)
        } else {
            Err(io::Error::other(status(code)))
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// Made once, read back the same; not made when not asked to; a damaged file is an error.
    #[test]
    fn file_key_made_once() {
        let d = tempfile::tempdir().unwrap();
        assert!(matches!(
            load_or_create(d.path(), false),
            Err(KeyError::Missing)
        ));
        let a = load_or_create(d.path(), true).unwrap();
        let b = load_or_create(d.path(), false).unwrap();
        assert_eq!(a.id(), b.id());
        use crate::sys::fs::PermissionsExt;
        let mode = std::fs::metadata(d.path().join(CACHE_KEY_FILE))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        assert!(delete(d.path()).unwrap());
        assert!(!delete(d.path()).unwrap());
        std::fs::write(d.path().join(CACHE_KEY_FILE), "zz\n").unwrap();
        assert!(matches!(
            load_or_create(d.path(), true),
            Err(KeyError::Damaged(_))
        ));
    }
}
