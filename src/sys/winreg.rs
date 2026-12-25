//! Registry values of the current user and the machine, as text.

use super::windows::wide;
use std::io;
use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
use windows_sys::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, KEY_WRITE, REG_EXPAND_SZ,
    REG_OPTION_NON_VOLATILE, REG_SZ, RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegOpenKeyExW,
    RegQueryValueExW, RegSetValueExW,
};

/// The hive a key is in.
#[derive(Clone, Copy, Debug)]
pub enum Hive {
    /// `HKEY_CURRENT_USER`.
    User,
    /// `HKEY_LOCAL_MACHINE` (read only here).
    Machine,
}

impl Hive {
    fn key(self) -> HKEY {
        match self {
            Hive::User => HKEY_CURRENT_USER,
            Hive::Machine => HKEY_LOCAL_MACHINE,
        }
    }
}

/// An open key, closed when dropped.
struct Key(HKEY);

impl Drop for Key {
    fn drop(&mut self) {
        // SAFETY: a key we opened, closed once.
        unsafe { RegCloseKey(self.0) };
    }
}

fn err(rc: u32) -> io::Error {
    io::Error::from_raw_os_error(rc as i32)
}

fn open(hive: Hive, path: &str, write: bool) -> io::Result<Option<Key>> {
    let w = wide(path);
    let mut k: HKEY = std::ptr::null_mut();
    // SAFETY: a NUL-terminated path; `k` receives a key we then own.
    let rc = unsafe {
        if write {
            RegCreateKeyExW(
                hive.key(),
                w.as_ptr(),
                0,
                std::ptr::null(),
                REG_OPTION_NON_VOLATILE,
                KEY_READ | KEY_WRITE,
                std::ptr::null(),
                &mut k,
                std::ptr::null_mut(),
            )
        } else {
            RegOpenKeyExW(hive.key(), w.as_ptr(), 0, KEY_READ, &mut k)
        }
    };
    match rc {
        ERROR_SUCCESS => Ok(Some(Key(k))),
        ERROR_FILE_NOT_FOUND => Ok(None),
        rc => Err(err(rc)),
    }
}

/// A string value (`REG_SZ` or `REG_EXPAND_SZ`, its variables not expanded): its text and
/// whether it expands. `None` if the key or value is not there.
pub fn get(hive: Hive, path: &str, name: &str) -> io::Result<Option<(String, bool)>> {
    let Some(k) = open(hive, path, false)? else {
        return Ok(None);
    };
    let n = wide(name);
    let mut kind = 0u32;
    let mut len = 0u32;
    // SAFETY: a size query: no data pointer.
    let rc = unsafe {
        RegQueryValueExW(
            k.0,
            n.as_ptr(),
            std::ptr::null(),
            &mut kind,
            std::ptr::null_mut(),
            &mut len,
        )
    };
    match rc {
        ERROR_SUCCESS => {}
        ERROR_FILE_NOT_FOUND => return Ok(None),
        rc => return Err(err(rc)),
    }
    if kind != REG_SZ && kind != REG_EXPAND_SZ {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{path}\\{name} is not text"),
        ));
    }
    let mut buf = vec![0u16; (len as usize).div_ceil(2) + 1];
    let mut len = (buf.len() * 2) as u32;
    // SAFETY: `buf` holds `len` bytes.
    let rc = unsafe {
        RegQueryValueExW(
            k.0,
            n.as_ptr(),
            std::ptr::null(),
            &mut kind,
            buf.as_mut_ptr().cast(),
            &mut len,
        )
    };
    if rc != ERROR_SUCCESS {
        return Err(err(rc));
    }
    buf.truncate(len as usize / 2);
    while buf.last() == Some(&0) {
        buf.pop();
    }
    Ok(Some((
        String::from_utf16_lossy(&buf),
        kind == REG_EXPAND_SZ,
    )))
}

/// A `REG_DWORD` value; `None` if the key or value is not there or is not one.
pub fn get_dword(hive: Hive, path: &str, name: &str) -> io::Result<Option<u32>> {
    use windows_sys::Win32::System::Registry::REG_DWORD;
    let Some(k) = open(hive, path, false)? else {
        return Ok(None);
    };
    let n = wide(name);
    let mut kind = 0u32;
    let mut v = 0u32;
    let mut len = 4u32;
    // SAFETY: `v` holds the 4 bytes `len` says.
    let rc = unsafe {
        RegQueryValueExW(
            k.0,
            n.as_ptr(),
            std::ptr::null(),
            &mut kind,
            (&mut v as *mut u32).cast(),
            &mut len,
        )
    };
    match rc {
        ERROR_SUCCESS if kind == REG_DWORD && len == 4 => Ok(Some(v)),
        ERROR_SUCCESS | ERROR_FILE_NOT_FOUND | 234 => Ok(None),
        rc => Err(err(rc)),
    }
}

/// Set a string value of the user's (`REG_EXPAND_SZ` if `expands`), the key made if need be.
pub fn set(path: &str, name: &str, value: &str, expands: bool) -> io::Result<()> {
    let k = open(Hive::User, path, true)?.ok_or_else(|| err(ERROR_FILE_NOT_FOUND))?;
    let n = wide(name);
    let v = wide(value);
    let kind = if expands { REG_EXPAND_SZ } else { REG_SZ };
    // SAFETY: `v` holds the value and its NUL, `v.len() * 2` bytes.
    let rc = unsafe {
        RegSetValueExW(
            k.0,
            n.as_ptr(),
            0,
            kind,
            v.as_ptr().cast(),
            (v.len() * 2) as u32,
        )
    };
    if rc != ERROR_SUCCESS {
        return Err(err(rc));
    }
    Ok(())
}

/// Delete a value of the user's: whether it was there.
pub fn delete(path: &str, name: &str) -> io::Result<bool> {
    let Some(k) = open(Hive::User, path, true)? else {
        return Ok(false);
    };
    let n = wide(name);
    // SAFETY: a NUL-terminated name.
    match unsafe { RegDeleteValueW(k.0, n.as_ptr()) } {
        ERROR_SUCCESS => Ok(true),
        ERROR_FILE_NOT_FOUND => Ok(false),
        rc => Err(err(rc)),
    }
}

/// Tell running programs (Explorer above all, which starts the rest) that the user's
/// environment changed, so what they start next gets it.
pub fn environment_changed() {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        HWND_BROADCAST, SMTO_ABORTIFHUNG, SendMessageTimeoutW, WM_SETTINGCHANGE,
    };
    let what = wide("Environment");
    let mut result = 0usize;
    // SAFETY: a broadcast with a NUL-terminated string; waits at most 5 s per window.
    unsafe {
        SendMessageTimeoutW(
            HWND_BROADCAST,
            WM_SETTINGCHANGE,
            0,
            what.as_ptr() as isize,
            SMTO_ABORTIFHUNG,
            5000,
            &mut result,
        )
    };
}

/// `%NAME%` references in `s` replaced by this process's variables of those names (an unknown
/// one left as it is).
pub fn expand(s: &str) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some(i) = rest.find('%') {
        out.push_str(&rest[..i]);
        let after = &rest[i + 1..];
        match after.find('%') {
            Some(j) if j > 0 => match std::env::var(&after[..j]) {
                Ok(v) => {
                    out.push_str(&v);
                    rest = &after[j + 1..];
                }
                Err(_) => {
                    out.push('%');
                    rest = after;
                }
            },
            _ => {
                out.push('%');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn variables_expanded() {
        let home = std::env::var("USERPROFILE").unwrap();
        assert_eq!(
            expand(r"%USERPROFILE%\.cargo\bin"),
            format!(r"{home}\.cargo\bin")
        );
        assert_eq!(expand("100%"), "100%");
        assert_eq!(expand("%NO_SUCH_MMRC_VAR%x"), "%NO_SUCH_MMRC_VAR%x");
    }

    #[test]
    fn machine_path_read() {
        let (p, _) = get(
            Hive::Machine,
            r"SYSTEM\CurrentControlSet\Control\Session Manager\Environment",
            "Path",
        )
        .unwrap()
        .unwrap();
        assert!(p.to_lowercase().contains("system32"), "{p}");
    }
}
