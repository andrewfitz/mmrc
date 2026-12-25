//! Windows PowerShell, which reads the firewall's rules and shows notifications on Windows.

/// `s` as a PowerShell single-quoted string: nothing in it is read as code. PowerShell takes
/// the curly quotes for single quotes as well, so each kind is doubled.
pub fn quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for c in s.chars() {
        if matches!(c, '\'' | '\u{2018}' | '\u{2019}' | '\u{201a}' | '\u{201b}') {
            out.push(c);
        }
        out.push(c);
    }
    out.push('\'');
    out
}

/// Its program by its full path in Windows' own dir, so that no other of that name on `PATH`
/// is run, least of all as an administrator.
#[cfg(windows)]
pub fn program() -> std::path::PathBuf {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;
    let mut buf = [0u16; 512];
    // SAFETY: `buf` holds as many units as the call is told; it writes at most that.
    let n = unsafe { GetSystemDirectoryW(buf.as_mut_ptr(), buf.len() as u32) } as usize;
    let dir = match buf.get(..n) {
        Some(b) if n > 0 => std::ffi::OsString::from_wide(b),
        _ => r"C:\Windows\System32".into(),
    };
    std::path::Path::new(&dir).join(r"WindowsPowerShell\v1.0\powershell.exe")
}

/// There is none here to run.
#[cfg(not(windows))]
pub fn program() -> std::path::PathBuf {
    "powershell.exe".into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_quote_powershell_knows_is_doubled() {
        assert_eq!(quote("it's"), "'it''s'");
        assert_eq!(
            quote("a\u{2018}b\u{2019}c\u{201a}d\u{201b}e"),
            "'a\u{2018}\u{2018}b\u{2019}\u{2019}c\u{201a}\u{201a}d\u{201b}\u{201b}e'"
        );
    }

    /// PowerShell gives back what went in, and is there under its full path.
    #[cfg(windows)]
    #[test]
    fn powershell_reads_a_quoted_string_as_it_is() {
        let s = "O'Brien\u{2019}s;exit 3;#\u{2018}";
        let script = format!("exit [int]({}.Length -ne {})", quote(s), s.chars().count());
        let st = std::process::Command::new(program())
            .args(["-NoProfile", "-NonInteractive", "-Command", &script])
            .status()
            .unwrap();
        assert!(st.success());
    }
}
