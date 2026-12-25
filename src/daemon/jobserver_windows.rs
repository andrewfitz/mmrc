//! The jobserver's token store on Windows: a named semaphore, the form the `jobserver` crate
//! (and so rustc and cargo) opens there by `--jobserver-auth=<name>`. A file at the epoch's
//! path holds the name, so the epoch has a path to remove as on Unix. The semaphore lives in
//! the global namespace, so builds in every session of the user (a console, a remote desktop,
//! ssh) open the same one; its access list lets in only this user and SYSTEM.

use crate::sys::windows::{Handle, wide};
use std::io;
use std::path::{Path, PathBuf};
use windows_sys::Win32::Foundation::{
    ERROR_ALREADY_EXISTS, ERROR_FILE_NOT_FOUND, GetLastError, HANDLE, WAIT_OBJECT_0,
};
use windows_sys::Win32::System::Threading::{
    CreateSemaphoreW, OpenSemaphoreW, ReleaseSemaphore, SEMAPHORE_MODIFY_STATE,
    SYNCHRONIZATION_SYNCHRONIZE, WaitForSingleObject,
};

/// The prefix of every semaphore name the daemon makes.
pub const NAME_PREFIX: &str = "Global\\mmrc-js-";

/// Most tokens a semaphore holds.
const MAX_TOKENS: i32 = i32::MAX;

/// A semaphore holding tokens, named after its path.
#[derive(Debug)]
pub struct Fifo {
    path: PathBuf,
    name: String,
    sem: Handle,
}

/// The semaphore name of the epoch at `path`.
fn name_of(path: &Path) -> String {
    let digest = blake3::hash(path.as_os_str().as_encoded_bytes()).to_hex();
    format!("{NAME_PREFIX}{}", &digest.as_str()[..32])
}

/// Make the semaphore `name` holding `tokens` tokens. It is there while a handle to it is open.
fn make(name: &str, tokens: usize) -> io::Result<Handle> {
    match create(name, tokens)? {
        (sem, false) => Ok(sem),
        (_, true) => Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("jobserver semaphore {name} exists already"),
        )),
    }
}

/// The semaphore `name`, made holding `tokens` tokens unless it is there already (true).
fn create(name: &str, tokens: usize) -> io::Result<(Handle, bool)> {
    let initial = i32::try_from(tokens).unwrap_or(MAX_TOKENS);
    let w = wide(name);
    let private = crate::sys::acl::private_attributes()?;
    // SAFETY: a NUL-terminated name and attributes whose descriptor outlives the call;
    // returns a new handle or null.
    let raw = unsafe { CreateSemaphoreW(&private.attrs, initial, MAX_TOKENS, w.as_ptr()) };
    // SAFETY: read right after the call that set it.
    let existed = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
    Ok((Handle::check(raw)?, existed))
}

/// Keep the semaphore the file at `path` names there while the handle is held: one made anew,
/// holding no token, if it has gone with the daemon that made it. A rustc given that name runs
/// on its implicit token; one that finds no such semaphore fails.
pub fn keep(path: &Path) -> Option<Handle> {
    let name = std::fs::read_to_string(path).ok()?;
    if !name.starts_with(NAME_PREFIX) {
        return None;
    }
    create(&name, 0).ok().map(|(sem, _)| sem)
}

/// A semaphore of this process's own holding `tokens` tokens: its name (an auth) and handle.
pub fn private(tokens: usize) -> io::Result<(String, Handle)> {
    use std::sync::atomic::{AtomicU32, Ordering};
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let name = format!("{NAME_PREFIX}own-{}-{n}", std::process::id());
    let sem = make(&name, tokens)?;
    Ok((name, sem))
}

impl Fifo {
    /// Make the semaphore of `path` holding `tokens` tokens, and the file at `path` naming it
    /// (replacing whatever stale file is there).
    pub fn create(path: &Path, tokens: usize) -> io::Result<Fifo> {
        super::remove_if_present(path)?;
        let name = name_of(path);
        let sem = make(&name, tokens)?;
        std::fs::write(path, &name)?;
        Ok(Fifo {
            path: path.to_path_buf(),
            name,
            sem,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The `--jobserver-auth=` value rustc is given: the semaphore's name.
    pub fn auth(&self) -> String {
        self.name.clone()
    }

    /// The semaphore, to wait on.
    pub fn handle(&self) -> HANDLE {
        self.sem.0
    }

    /// Tokens in the semaphore right now (one taken without blocking and put back, which
    /// reports the count).
    pub fn available(&self) -> io::Result<usize> {
        if !self.take() {
            return Ok(0);
        }
        let mut before = 0i32;
        // SAFETY: a semaphore handle we own.
        if unsafe { ReleaseSemaphore(self.sem.0, 1, &mut before) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(before as usize + 1)
    }

    /// Take one token without blocking: false if there is none.
    pub fn take(&self) -> bool {
        // SAFETY: a semaphore handle we own; a zero wait never blocks.
        unsafe { WaitForSingleObject(self.sem.0, 0) == WAIT_OBJECT_0 }
    }

    /// Put one token back.
    pub fn give(&self) {
        self.give_n(1);
    }

    /// Put `n` tokens in.
    pub fn give_n(&self, n: usize) {
        if n == 0 {
            return;
        }
        let n = i32::try_from(n).unwrap_or(MAX_TOKENS);
        // SAFETY: a semaphore handle we own.
        unsafe { ReleaseSemaphore(self.sem.0, n, std::ptr::null_mut()) };
    }

    /// Take every token in it now, without blocking; how many.
    pub fn drain(&self) -> usize {
        let mut n = 0;
        while self.take() {
            n += 1;
        }
        n
    }
}

/// Open the semaphore `auth` names, as a rustc given it does.
fn open(auth: &str) -> io::Result<Handle> {
    let w = wide(auth);
    // SAFETY: a NUL-terminated name; returns a new handle or null.
    let h = unsafe {
        OpenSemaphoreW(
            SYNCHRONIZATION_SYNCHRONIZE | SEMAPHORE_MODIFY_STATE,
            0,
            w.as_ptr(),
        )
    };
    Handle::check(h)
}

/// Whether the jobserver `auth` names can be opened from here: a semaphore of a daemon of
/// another user, or one that has gone, can't be. Any other form is assumed to be there.
pub fn exists(auth: &str) -> bool {
    !auth.starts_with(NAME_PREFIX) || open(auth).is_ok()
}

/// The tokens now in the jobserver `auth` names; 0 if it can't be opened or has another form.
pub fn free(auth: &str) -> usize {
    if !auth.starts_with(NAME_PREFIX) {
        return 0;
    }
    let Ok(sem) = open(auth) else {
        return 0;
    };
    // SAFETY: a semaphore handle we own; a zero wait never blocks.
    if unsafe { WaitForSingleObject(sem.0, 0) } != WAIT_OBJECT_0 {
        return 0;
    }
    let mut before = 0i32;
    // SAFETY: a semaphore handle we own; the token taken goes back.
    match unsafe { ReleaseSemaphore(sem.0, 1, &mut before) } {
        0 => 0,
        _ => before as usize + 1,
    }
}

/// Whether the jobserver `auth` names has gone: no semaphore has that name any more (one of
/// another user is there, though it can't be opened).
pub fn gone(auth: &str) -> bool {
    auth.starts_with(NAME_PREFIX)
        && open(auth).is_err_and(|e| e.raw_os_error() == Some(ERROR_FILE_NOT_FOUND as i32))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semaphore_counts_tokens() {
        let d = tempfile::tempdir().unwrap();
        let f = Fifo::create(&d.path().join("js"), 3).unwrap();
        assert!(f.auth().starts_with(NAME_PREFIX));
        assert!(exists(&f.auth()));
        assert_eq!(f.available().unwrap(), 3);
        assert!(f.take());
        assert_eq!(f.available().unwrap(), 2);
        f.give_n(2);
        assert_eq!(f.drain(), 4);
        assert!(!f.take());
        assert_eq!(f.available().unwrap(), 0);
        drop(f);
        assert!(!exists(&name_of(&d.path().join("js"))));
    }

    /// The semaphore a file of an earlier daemon names, gone with that daemon, is there again
    /// while it is kept: empty. One still there keeps its tokens.
    #[test]
    fn kept_semaphores_are_there_again() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("js");
        let f = Fifo::create(&path, 2).unwrap();
        let auth = f.auth();
        let kept = keep(&path).unwrap();
        assert_eq!(f.available().unwrap(), 2);
        drop(f);
        assert!(exists(&auth), "kept");
        drop(kept);
        assert!(!exists(&auth) && gone(&auth));
        let kept = keep(&path).unwrap();
        assert!(exists(&auth) && !gone(&auth), "there again");
        // SAFETY: a semaphore handle `kept` keeps open.
        assert_ne!(
            unsafe { WaitForSingleObject(kept.0, 0) },
            WAIT_OBJECT_0,
            "empty"
        );
        std::fs::write(&path, "Global\\another").unwrap();
        assert!(keep(&path).is_none(), "not one of ours");
    }
}
