//! A client of a jobserver mmrc made, as a build script's children are: a FIFO on Unix, a
//! named semaphore on Windows.

pub struct Tokens {
    #[cfg(unix)]
    fifo: std::fs::File,
    #[cfg(windows)]
    semaphore: mmrc::sys::windows::Handle,
}

#[cfg(unix)]
impl Tokens {
    /// The jobserver `auth` names.
    pub fn open(auth: &str) -> Tokens {
        use std::os::unix::fs::OpenOptionsExt;
        let fifo = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(auth.strip_prefix("fifo:").expect("a FIFO"))
            .unwrap();
        Tokens { fifo }
    }

    /// Take one token, if one is there.
    pub fn take(&mut self) -> bool {
        use std::io::Read;
        match self.fifo.read(&mut [0u8]) {
            Ok(n) => n == 1,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => false,
            Err(e) => panic!("{e}"),
        }
    }

    /// Put one token back.
    pub fn give(&mut self) {
        use std::io::Write;
        self.fifo.write_all(b"+").unwrap();
    }
}

#[cfg(windows)]
impl Tokens {
    /// The jobserver `auth` names.
    pub fn open(auth: &str) -> Tokens {
        use windows_sys::Win32::System::Threading::{
            OpenSemaphoreW, SEMAPHORE_MODIFY_STATE, SYNCHRONIZATION_SYNCHRONIZE,
        };
        let name: Vec<u16> = auth.encode_utf16().chain([0]).collect();
        let access = SYNCHRONIZATION_SYNCHRONIZE | SEMAPHORE_MODIFY_STATE;
        // SAFETY: a NUL-terminated name; a new handle, or null.
        let h = unsafe { OpenSemaphoreW(access, 0, name.as_ptr()) };
        Tokens {
            semaphore: mmrc::sys::windows::Handle::check(h).unwrap(),
        }
    }

    /// Take one token, if one is there.
    pub fn take(&mut self) -> bool {
        use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
        use windows_sys::Win32::System::Threading::WaitForSingleObject;
        // SAFETY: a semaphore handle we own; a zero wait never blocks.
        unsafe { WaitForSingleObject(self.semaphore.0, 0) == WAIT_OBJECT_0 }
    }

    /// Put one token back.
    pub fn give(&mut self) {
        use windows_sys::Win32::System::Threading::ReleaseSemaphore;
        // SAFETY: a semaphore handle we own.
        let ok = unsafe { ReleaseSemaphore(self.semaphore.0, 1, std::ptr::null_mut()) };
        assert_ne!(ok, 0, "{}", std::io::Error::last_os_error());
    }
}
