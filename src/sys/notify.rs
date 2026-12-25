//! A desktop notification: Notification Center on macOS (`osascript`), a D-Bus notification
//! on Linux (`notify-send`, else `gdbus`), a toast on Windows (PowerShell). Best effort: the
//! error says why none was shown. A test-hooks build never shows one: it appends
//! `title\tbody` to the file `MMRC_TEST_NOTIFY_LOG` names, if any.

// A test-hooks build shows none, and each system uses its own of the programs below.
#![allow(dead_code)]

use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// The program name notifications show.
const APP: &str = "mmrc";

/// Show `title` with `body`.
pub fn notify(title: &str, body: &str) -> Result<(), String> {
    #[cfg(feature = "test-hooks")]
    {
        use std::io::Write;
        let Some(log) = std::env::var_os("MMRC_TEST_NOTIFY_LOG") else {
            return Ok(());
        };
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(log)
            .map_err(|e| e.to_string())?;
        writeln!(f, "{}\t{}", one_line(title), one_line(body)).map_err(|e| e.to_string())
    }
    #[cfg(not(feature = "test-hooks"))]
    show(&one_line(title), &one_line(body))
}

/// `s` on one line, at most 240 characters.
fn one_line(s: &str) -> String {
    let flat: String = s
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(240)
        .collect();
    flat.trim().to_string()
}

/// How long a notification program gets.
const LIMIT: Duration = Duration::from_secs(10);

/// Run `c` quietly, for at most `limit`: whether it succeeded.
fn run(c: &mut Command, limit: Duration) -> Result<(), String> {
    let mut child = c
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| e.to_string())?;
    // Read apart: a process it left behind may keep the pipe open.
    let (tx, said) = std::sync::mpsc::channel();
    if let Some(mut err) = child.stderr.take() {
        std::thread::spawn(move || {
            let mut b = Vec::new();
            let _ = std::io::Read::read_to_end(&mut err, &mut b);
            let _ = tx.send(b);
        });
    }
    let until = Instant::now() + limit;
    loop {
        match child.try_wait().map_err(|e| e.to_string())? {
            Some(st) if st.success() => return Ok(()),
            Some(st) => {
                let said = said
                    .recv_timeout(Duration::from_secs(1))
                    .unwrap_or_default();
                let said = String::from_utf8_lossy(&said).trim().to_string();
                return Err(if said.is_empty() {
                    st.to_string()
                } else {
                    said
                });
            }
            None if Instant::now() < until => std::thread::sleep(Duration::from_millis(20)),
            None => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("no answer within {limit:?}"));
            }
        }
    }
}

/// `s` as an AppleScript string literal.
fn applescript(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

/// `s` as a PowerShell single-quoted string, its XML special characters escaped.
fn powershell_xml(s: &str) -> String {
    let xml = s
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;");
    super::powershell::quote(&xml)
}

/// Show `title` with `body` by the first of this system's programs that can.
fn show(title: &str, body: &str) -> Result<(), String> {
    let mut last = Ok(());
    for mut c in commands(title, body) {
        last = run(&mut c, LIMIT);
        if last.is_ok() {
            break;
        }
    }
    last
}

/// The programs that show a notification here, in the order they are tried.
fn commands(title: &str, body: &str) -> Vec<Command> {
    if cfg!(target_os = "macos") {
        vec![osascript(title, body)]
    } else if cfg!(windows) {
        vec![powershell(title, body)]
    } else {
        vec![notify_send(title, body), gdbus(title, body)]
    }
}

fn osascript(title: &str, body: &str) -> Command {
    let script = format!(
        "display notification {} with title {} subtitle {}",
        applescript(body),
        applescript(APP),
        applescript(title)
    );
    let mut c = Command::new("/usr/bin/osascript");
    c.args(["-e", &script]);
    c
}

fn notify_send(title: &str, body: &str) -> Command {
    let mut c = Command::new("notify-send");
    // `--`: a text may start with a dash.
    c.args(["-a", APP, "--", title, body]);
    c
}

fn gdbus(title: &str, body: &str) -> Command {
    let mut c = Command::new("gdbus");
    c.args([
        "call",
        "--session",
        "--dest",
        "org.freedesktop.Notifications",
        "--object-path",
        "/org/freedesktop/Notifications",
        "--method",
        "org.freedesktop.Notifications.Notify",
        APP,
        "0",
        "",
        title,
        body,
        "[]",
        "{}",
        "-1",
    ]);
    c
}

fn powershell(title: &str, body: &str) -> Command {
    // A toast through Windows PowerShell's own app id: an unpackaged program has none.
    let script = format!(
        "$t=[Windows.UI.Notifications.ToastNotificationManager,Windows.UI.Notifications,\
         ContentType=WindowsRuntime];\
         $x=[Windows.Data.Xml.Dom.XmlDocument,Windows.Data.Xml.Dom.XmlDocument,\
         ContentType=WindowsRuntime]::new();\
         $x.LoadXml('<toast><visual><binding template=\"ToastGeneric\"><text>'+{}+\
         '</text><text>'+{}+'</text></binding></visual></toast>');\
         $t::CreateToastNotifier('{{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}}\\\
         WindowsPowerShell\\v1.0\\powershell.exe').Show(\
         [Windows.UI.Notifications.ToastNotification]::new($x))",
        powershell_xml(&format!("{APP}: {title}")),
        powershell_xml(body)
    );
    let mut c = Command::new(super::powershell::program());
    c.args(["-NoProfile", "-NonInteractive", "-Command", &script]);
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        std::os::windows::process::CommandExt::creation_flags(&mut c, CREATE_NO_WINDOW);
    }
    c
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `c`'s program and arguments.
    fn line(c: &Command) -> Vec<&str> {
        std::iter::once(c.get_program())
            .chain(c.get_args())
            .map(|a| a.to_str().unwrap())
            .collect()
    }

    #[test]
    fn each_system_is_given_the_texts_quoted() {
        let (t, b) = ("a \"b\"", "-it's <c>");
        assert_eq!(
            line(&osascript(t, b)),
            [
                "/usr/bin/osascript",
                "-e",
                r#"display notification "-it's <c>" with title "mmrc" subtitle "a \"b\"""#,
            ]
        );
        assert_eq!(
            line(&notify_send(t, b)),
            ["notify-send", "-a", "mmrc", "--", t, b]
        );
        let g = gdbus(t, b);
        assert_eq!(line(&g)[9..], ["mmrc", "0", "", t, b, "[]", "{}", "-1"]);
        let p = powershell(t, b);
        let p = line(&p);
        assert_eq!(
            p[..4],
            [
                super::super::powershell::program().to_str().unwrap(),
                "-NoProfile",
                "-NonInteractive",
                "-Command"
            ]
        );
        assert!(
            p[4].contains("<text>'+'mmrc: a &quot;b&quot;'+'</text>"),
            "{}",
            p[4]
        );
        assert!(
            p[4].contains("<text>'+'-it''s &lt;c&gt;'+'</text>"),
            "{}",
            p[4]
        );
    }

    /// A program that never returns is ended, also when what it started keeps its stderr.
    #[cfg(unix)]
    #[test]
    fn a_program_that_hangs_is_ended() {
        let sh = |s: &str, limit| run(Command::new("/bin/sh").args(["-c", s]), limit);
        let t = Instant::now();
        let e = sh("exec sleep 60", Duration::from_millis(200)).unwrap_err();
        assert!(e.contains("no answer"), "{e}");
        let e = sh("sleep 60 & echo no >&2; exit 3", LIMIT).unwrap_err();
        assert!(e.contains('3'), "{e}");
        assert!(t.elapsed() < Duration::from_secs(30), "{:?}", t.elapsed());
        assert_eq!(sh("echo no >&2; exit 3", LIMIT).unwrap_err(), "no");
        assert_eq!(sh("true", LIMIT), Ok(()));
    }

    #[test]
    fn text_is_quoted_for_each_shell() {
        assert_eq!(applescript(r#"a "b" \c"#), r#""a \"b\" \\c""#);
        assert_eq!(powershell_xml("it's <a> & b"), "'it''s &lt;a&gt; &amp; b'");
        // A curly quote ends a string in PowerShell too.
        assert_eq!(
            powershell_xml("x\u{2019});calc;#"),
            "'x\u{2019}\u{2019});calc;#'"
        );
        assert_eq!(one_line("a\nb\t c "), "a b  c");
    }
}
