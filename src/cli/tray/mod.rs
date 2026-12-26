//! `mmrc menubar` on Windows and Linux: a tray icon (Windows' notification area; on Linux a
//! StatusNotifierItem, which KDE, GNOME's AppIndicator extension and most panels show) that
//! shows the menu bar item's content ([`model::content`]) as a plain native menu: the same
//! entries and commands, with each row's drawing as characters (`▮▮▮▪▪▯▯▯`), or as an icon
//! where the menu has one.
//!
//! [`Menu`] is what both share: the newest snapshot, the notice of the last command, the
//! content as last shown, and what a click does; [`entries`] turns content into native menu
//! entries. While the menu is open its entries keep their places
//! ([`model::Content::while_open`]): on Windows the menu is a popup this thread runs until it
//! closes, so nothing changes under it; on Linux, where the panel shows the menu, from its
//! about-to-show until a click or [`OPEN_HOLD`].
#![cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]

#[cfg(target_os = "linux")]
mod linux;
#[cfg(windows)]
mod windows;

use super::menubar::{icon, model};
#[cfg(not(target_os = "macos"))]
use crate::config::Paths;
use model::{Command, Content, Glyph, Item, Local, Snapshot};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// How often the daemon is asked while the menu may be open (just after a click on the icon).
pub(super) const OPEN_EVERY: Duration = Duration::from_secs(2);
/// How often the daemon is asked otherwise.
pub(super) const CLOSED_EVERY: Duration = Duration::from_secs(15);
/// How long the notice of a command's result stays.
const NOTICE_FOR: Duration = Duration::from_secs(60);
/// On Linux, how long after its about-to-show the menu counts as open, unless clicked before:
/// longer than anyone reads it. Nothing says that it closed, and a panel may ask only once, as
/// it starts, so it does not count as open for good.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(super) const OPEN_HOLD: Duration = Duration::from_secs(300);

/// Run the tray icon until it is quit. `lock` (the menu bar item's single-instance lock) is
/// held meanwhile, and the process id is in [`crate::service::MENUBAR_PID`].
#[cfg(not(target_os = "macos"))]
pub(super) fn run(paths: Paths, lock: std::fs::File) -> anyhow::Result<i32> {
    let pid_file = paths
        .dir
        .join(crate::service::MENUBAR_DIR)
        .join(crate::service::MENUBAR_PID);
    let _ = std::fs::write(&pid_file, format!("{}\n", std::process::id()));
    #[cfg(windows)]
    let r = windows::run(paths);
    #[cfg(target_os = "linux")]
    let r = linux::run(paths);
    #[cfg(not(any(windows, target_os = "linux")))]
    let r = {
        let _ = paths;
        Err(anyhow::anyhow!("no tray icon on this system"))
    };
    let _ = std::fs::remove_file(pid_file);
    drop(lock);
    #[cfg(windows)]
    if let Some(again) = (super::menubar::RERUN.lock())
        .unwrap_or_else(|p| p.into_inner())
        .take()
    {
        again.detach()?;
    }
    r
}

/// The polling thread: a snapshot sent now, then after [`OPEN_EVERY`] or [`CLOSED_EVERY`]
/// (as `open` says), or at once when woken; until the receiver is gone. It waits while none
/// is taken (a question open for hours leaves no pile of them). Each snapshot's new
/// alerts are claimed and shown.
#[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
pub(super) fn poll(
    socket: &Path,
    tx: &mpsc::SyncSender<Snapshot>,
    wake: &mpsc::Receiver<()>,
    open: &AtomicBool,
) {
    let mut seen = None;
    let mut steady = super::menubar::Steady::default();
    loop {
        let (s, late) = steady.settle(super::menubar::snapshot(
            socket,
            super::menubar::FETCH_TIMEOUT,
        ));
        for (title, body) in super::menubar::claim_alerts(socket, &s, &mut seen) {
            if let Err(e) = crate::sys::notify(&title, &body) {
                eprintln!("mmrc menubar: notification: {e}");
            }
        }
        if tx.send(s).is_err() {
            return;
        }
        let every = if open.swap(false, Ordering::Relaxed) || late {
            OPEN_EVERY
        } else {
            CLOSED_EVERY
        };
        match wake.recv_timeout(every) {
            Ok(()) => while wake.try_recv().is_ok() {},
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
        }
    }
}

/// What a tray does on the desktop for a command: the platform's half of [`Menu::clicked`].
pub(super) trait Desk {
    /// Run `program args` in a new terminal window.
    fn terminal(&self, program: model::Program, args: &[String]) -> Result<(), String>;
    /// Open `path` in a text editor.
    fn open_text(&self, path: &Path) -> Result<(), String>;
    /// Ask `question` (with `detail`) before going ahead: the answer; `Err`: no way to ask.
    fn confirm(&self, question: &str, detail: &str) -> Result<bool, String>;
    /// Start the tray at login, or not.
    fn set_login(&self, on: bool) -> Result<(), String>;
    /// Whether the tray starts at login.
    fn login(&self) -> bool;
    /// Whether a service can start or restart the daemon on `socket`.
    fn service(&self, socket: &Path) -> bool;
}

/// The tray's state: the newest snapshot, the last command's notice, the content as last
/// shown, and the results of commands still coming in.
pub(super) struct Menu {
    socket: PathBuf,
    snapshot: Option<Snapshot>,
    notice: Option<(String, bool, Instant)>,
    shown: Option<Content>,
    done_tx: mpsc::Sender<(String, bool)>,
    done_rx: mpsc::Receiver<(String, bool)>,
    /// Wakes the polling thread.
    wake: mpsc::Sender<()>,
}

impl Menu {
    pub(super) fn new(socket: PathBuf, wake: mpsc::Sender<()>) -> Menu {
        let (done_tx, done_rx) = mpsc::channel();
        Menu {
            socket,
            snapshot: None,
            notice: None,
            shown: None,
            done_tx,
            done_rx,
            wake,
        }
    }

    fn local(&self, desk: &dyn Desk) -> Local {
        Local {
            login: desk.login(),
            service: desk.service(&self.socket),
            version: env!("CARGO_PKG_VERSION").into(),
            notice: self.notice.as_ref().map(|(t, ok, _)| (t.clone(), *ok)),
            home: Some(crate::fsutil::home_dir()),
        }
    }

    /// Wait for the first snapshot from `snaps`, so the icon and menu first show the daemon's
    /// state and not a stand-in that changes at once.
    pub(super) fn wait_first(&mut self, snaps: &mpsc::Receiver<Snapshot>) -> anyhow::Result<()> {
        let s = snaps
            .recv()
            .map_err(|_| anyhow::anyhow!("the thread asking the daemon ended"))?;
        self.snapshot = Some(s);
        Ok(())
    }

    /// Take the newest snapshot from `snaps` and the results of commands, and let an old
    /// notice go: whether what the menu shows may have changed.
    pub(super) fn take(&mut self, snaps: &mpsc::Receiver<Snapshot>) -> bool {
        let mut changed = false;
        if let Some(s) = snaps.try_iter().last() {
            self.snapshot = Some(s);
            changed = true;
        }
        while let Ok((text, ok)) = self.done_rx.try_recv() {
            self.notice = Some((text, ok, Instant::now()));
            changed = true;
            let _ = self.wake.send(());
        }
        if self
            .notice
            .as_ref()
            .is_some_and(|(_, _, at)| at.elapsed() >= NOTICE_FOR)
        {
            self.notice = None;
            changed = true;
        }
        changed
    }

    /// The content to show now; while the menu is `open`, in the places of what it shows
    /// ([`Content::while_open`]). It is what [`Menu::clicked`] reads.
    pub(super) fn content(&mut self, desk: &dyn Desk, open: bool) -> Content {
        let asking = Snapshot {
            status: Err(model::Down::NotAnswering),
            view: None,
        };
        let s = self.snapshot.as_ref().unwrap_or(&asking);
        let fresh = model::content(s, &self.local(desk));
        let c = match &self.shown {
            Some(shown) if open => fresh.while_open(shown),
            _ => fresh,
        };
        self.shown = Some(c.clone());
        c
    }

    /// Carry out the command of item `at` of the content shown: whether it was Quit.
    pub(super) fn clicked(&mut self, desk: &dyn Desk, at: usize) -> bool {
        let item = (self.shown.as_ref()).and_then(|c| c.flat().get(at).map(|i| (*i).clone()));
        let Some(Item::Command(cmd)) = item else {
            return false;
        };
        if !cmd.enabled || cmd.command.is_none() {
            return false;
        }
        let failed = match &cmd.command {
            Command::Quit => return true,
            Command::Login(on) => desk
                .set_login(*on)
                .err()
                .map(|e| format!("Open at Login: {e}")),
            Command::Terminal { program, args } => desk
                .terminal(*program, args)
                .err()
                .map(|e| format!("Could not open a terminal: {e}")),
            Command::Open(path) if !path.exists() => {
                self.notice = Some((super::menubar::no_config(path), true, Instant::now()));
                None
            }
            Command::Open(path) => desk
                .open_text(path)
                .err()
                .map(|e| format!("Could not open {}: {e}", path.display())),
            Command::Upgrade { machines, to } => {
                let (question, detail) = model::upgrade_question(machines, to);
                match desk.confirm(&question, &detail) {
                    Ok(true) => {
                        self.in_background(cmd.command.clone());
                        None
                    }
                    Ok(false) => None,
                    Err(e) => Some(e),
                }
            }
            Command::Act { .. }
            | Command::Restart
            | Command::Place(_)
            | Command::Network { .. }
            | Command::Ack => {
                self.in_background(cmd.command.clone());
                None
            }
        };
        if let Some(text) = failed {
            self.notice = Some((text, false, Instant::now()));
        }
        false
    }

    /// Run daemon command `command` on a thread of its own: the notice says it is under way,
    /// then what came of it.
    fn in_background(&mut self, command: Command) {
        if let Some(t) = command.doing() {
            self.notice = Some((t, true, Instant::now()));
        }
        let tx = self.done_tx.clone();
        let wake = self.wake.clone();
        let socket = self.socket.clone();
        let _ = std::thread::Builder::new()
            .name("mmrc-tray-act".into())
            .spawn(move || {
                let r = super::menubar::perform(&socket, &command);
                let _ = match r {
                    Ok(t) => tx.send((sentence(&command.done(&t)), true)),
                    Err(e) => tx.send((sentence(&e), false)),
                };
                let _ = wake.send(());
            });
    }
}

/// `text` as a sentence: its first letter a capital, no trailing newline.
fn sentence(text: &str) -> String {
    let t = text.trim();
    let mut c = t.chars();
    match c.next() {
        Some(f) => f.to_uppercase().chain(c).collect(),
        None => String::new(),
    }
}

/// One entry of a native menu.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Entry {
    /// A line of text, not a command.
    Text(String),
    /// A command: item `at` of the content, counted depth first ([`Content::flat`]).
    Choice {
        title: String,
        enabled: bool,
        /// A checkmark item: whether it is checked.
        checked: Option<bool>,
        at: usize,
    },
    /// A submenu and its entries.
    Submenu {
        title: String,
        /// For a machine: its slots to draw as an icon where the menu can, and the title to
        /// show beside it, without the drawing as characters.
        icon: Option<(model::Chips, String)>,
        enabled: bool,
        entries: Vec<Entry>,
    },
    Separator,
}

impl Entry {
    /// Whether `self` can be shown by the native item that shows `other` (a text, a plain
    /// command, a checkmark command, a submenu of entries of the same kinds, or a
    /// separator alike).
    pub(super) fn same_kind(&self, other: &Entry) -> bool {
        match (self, other) {
            (Entry::Text(_), Entry::Text(_)) | (Entry::Separator, Entry::Separator) => true,
            (Entry::Choice { checked: a, .. }, Entry::Choice { checked: b, .. }) => {
                a.is_some() == b.is_some()
            }
            (Entry::Submenu { entries: a, .. }, Entry::Submenu { entries: b, .. }) => {
                same_kinds(a, b)
            }
            _ => false,
        }
    }
}

/// Whether native menu entries `a` can be updated in place to show `b`.
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
pub(super) fn same_kinds(a: &[Entry], b: &[Entry]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x.same_kind(y))
}

/// How a line under another is set in.
const INDENT: &str = "      ";

/// The widest a line of a submenu's text is, in characters: longer text wraps.
const WRAP: usize = 64;

/// `text` in lines of at most [`WRAP`] characters, broken at spaces.
fn wrap(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut line = String::new();
    for w in text.split_whitespace() {
        if !line.is_empty() && line.chars().count() + 1 + w.chars().count() > WRAP {
            out.push(std::mem::take(&mut line));
        }
        if !line.is_empty() {
            line.push(' ');
        }
        line.push_str(w);
    }
    if !line.is_empty() {
        out.push(line);
    }
    out
}

/// A symbol's character before a line of text: only for what is out of the ordinary, as a
/// plain menu has no column for symbols.
fn mark(m: Option<model::Mark>) -> &'static str {
    match m {
        Some(model::Mark::Warn) => "⚠ ",
        Some(model::Mark::Info) => "ⓘ ",
        Some(model::Mark::Upgrade) => "⬆ ",
        Some(model::Mark::Waiting) => "⧖ ",
        _ => "",
    }
}

/// `items` as native entries, numbered from `*at` depth first; no separator first or twice.
fn entries_of(items: &[Item], at: &mut usize) -> Vec<Entry> {
    let mut out: Vec<Entry> = Vec::new();
    for item in items {
        let here = *at;
        *at += 1;
        match item {
            Item::Header { title, detail, .. } => {
                out.push(Entry::Text(title.clone()));
                if !detail.is_empty() {
                    out.push(Entry::Text(format!("{INDENT}{detail}")));
                }
            }
            Item::Notice { text, ok } => {
                let m = if *ok { "✓" } else { "⚠" };
                out.push(Entry::Text(format!("{m} {text}")));
            }
            Item::Info(t) | Item::Section(t) => out.push(Entry::Text(t.clone())),
            Item::Fact { .. } => out.extend(item.lines().into_iter().map(Entry::Text)),
            Item::Message { tone, text, hint } => {
                let first = match tone {
                    model::Tone::Warn => "⚠ ",
                    model::Tone::Upgrade => "⬆ ",
                    model::Tone::Waiting => "⧖ ",
                    model::Tone::Info => "",
                };
                for (i, l) in wrap(text).into_iter().enumerate() {
                    let lead = if i == 0 { first } else { "" };
                    out.push(Entry::Text(format!("{lead}{l}")));
                }
                for l in hint.iter().flat_map(|h| wrap(h)) {
                    out.push(Entry::Text(format!("{INDENT}{l}")));
                }
            }
            Item::Command(cmd) => out.push(Entry::Choice {
                title: if cmd.is_under() {
                    format!("{INDENT}{}", cmd.plain_title())
                } else {
                    format!("{}{}", mark(cmd.mark), cmd.plain_title())
                },
                enabled: cmd.enabled,
                checked: cmd.checked,
                at: here,
            }),
            Item::Submenu(sub) => {
                let entries = entries_of(&sub.items, at);
                let check = if sub.checked == Some(true) {
                    "✓ "
                } else {
                    ""
                };
                let lead = format!("{check}{}", mark(sub.mark));
                let chips = sub.row.as_ref().and_then(|r| r.chips);
                out.push(Entry::Submenu {
                    title: format!("{lead}{}", sub.plain_title()),
                    icon: chips.map(|c| (c, format!("{lead}{}", sub.undrawn_title()))),
                    enabled: sub.enabled,
                    entries,
                });
            }
            Item::Separator => {
                if !matches!(out.last(), None | Some(Entry::Separator)) {
                    out.push(Entry::Separator);
                }
            }
        }
    }
    if matches!(out.last(), Some(Entry::Separator)) {
        out.pop();
    }
    out
}

/// `c`'s items as native menu entries, top to bottom: figures and messages as lines of text
/// (a warning or a failed command marked `⚠`, a hint set in under it), a command as a choice,
/// a submenu as a native one, a row of the table with its drawing as characters; no separator
/// first or twice.
pub(super) fn entries(c: &Content) -> Vec<Entry> {
    entries_of(&c.items, &mut 0)
}

/// The chiplets' colors on a menu of a light background.
#[cfg_attr(not(windows), allow(dead_code))]
pub(super) const CHIP_COLORS: model::ChipPalette = model::ChipPalette {
    mine: [0, 103, 192, 255],
    others: [118, 118, 118, 255],
    idle: [210, 210, 210, 255],
};

/// The icon for `glyph` in color `rgb` ([`icon::rgba`]'s shape and shading), with a
/// one-pixel `halo` of the opposite shade around it when asked, so it reads on a panel of
/// either shade.
#[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
pub(super) fn tinted(glyph: Glyph, rgb: [u8; 3], halo: bool) -> Vec<u8> {
    let shape = icon::rgba(glyph);
    let n = icon::SIZE as i64;
    let alpha = |x: i64, y: i64| -> u8 {
        if (0..n).contains(&x) && (0..n).contains(&y) {
            shape[((y * n + x) * 4 + 3) as usize]
        } else {
            0
        }
    };
    let dark = rgb.iter().map(|&c| u32::from(c)).sum::<u32>() < 384;
    let back = if dark { [255u8; 3] } else { [0u8; 3] };
    let mut out = Vec::with_capacity(shape.len());
    for y in 0..n {
        for x in 0..n {
            let a = f32::from(alpha(x, y)) / 255.0;
            let h = if halo {
                let mut m = 0u8;
                for (dx, dy) in [
                    (-1, 0),
                    (1, 0),
                    (0, -1),
                    (0, 1),
                    (-1, -1),
                    (1, 1),
                    (-1, 1),
                    (1, -1),
                ] {
                    m = m.max(alpha(x + dx, y + dy));
                }
                f32::from(m) / 255.0 * 0.6
            } else {
                0.0
            };
            // The shape over its halo.
            let out_a = a + h * (1.0 - a);
            let mix = |f: u8, b: u8| -> u8 {
                if out_a <= 0.0 {
                    return 0;
                }
                ((f32::from(f) * a + f32::from(b) * h * (1.0 - a)) / out_a).round() as u8
            };
            out.extend_from_slice(&[
                mix(rgb[0], back[0]),
                mix(rgb[1], back[1]),
                mix(rgb[2], back[2]),
                (out_a * 255.0).round() as u8,
            ]);
        }
    }
    out
}

/// The variable naming the program a console window runs ([`console_args`]).
#[cfg_attr(not(windows), allow(dead_code))]
pub(super) const CONSOLE_PROGRAM_ENV: &str = "MMRC_CONSOLE_PROGRAM";

/// The arguments of the `cmd.exe` that runs a program with `args` in a console window of its
/// own and stays open (Windows): `/k "title <title>& "%MMRC_CONSOLE_PROGRAM%" <args>"`, the
/// program's path in [`CONSOLE_PROGRAM_ENV`]. That cmd strips the outer quotes and expands the
/// variable once, inside quotes, so no character of the path is read as an operator or a
/// variable. Each argument with a space or an operator is quoted; one with a `"` or a `%`,
/// which quotes don't hold, is refused. The title keeps letters, digits, spaces, `-` and `.`
/// only.
#[cfg_attr(not(windows), allow(dead_code))]
pub(super) fn console_args(args: &[String]) -> Result<String, String> {
    if let Some(a) = (args.iter()).find(|a| a.contains(['"', '%']) || a.contains(char::is_control))
    {
        return Err(format!("{a:?} can't be passed to a console window"));
    }
    let quote = |a: &str| {
        if a.is_empty() || a.contains([' ', '\t', '&', '|', '<', '>', '^', '(', ')']) {
            format!("\"{a}\"")
        } else {
            a.to_string()
        }
    };
    let title: String = format!("mmrc {}", args.join(" "))
        .chars()
        .filter(|c| c.is_alphanumeric() || matches!(c, ' ' | '-' | '.'))
        .collect();
    let mut line = format!("title {}& \"%{CONSOLE_PROGRAM_ENV}%\"", title.trim());
    for a in args {
        line.push(' ');
        line.push_str(&quote(a));
    }
    Ok(format!("/k \"{line}\""))
}

/// The variables a terminal's command passes on, so the command it runs reaches this daemon.
const PASSED: [&str; 3] = ["MMRC_DIR", "MMRC_SOCKET", "MMRC_CONFIG"];

/// `s` quoted for `sh`.
fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// A `sh` script that runs `exe args` with [`PASSED`] as `getenv` has them, then waits for
/// Enter, so its output stays on screen.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(super) fn script_text(
    exe: &Path,
    args: &[String],
    getenv: &dyn Fn(&str) -> Option<OsString>,
) -> String {
    let mut s = String::from("#!/bin/sh\n");
    for k in PASSED {
        if let Some(v) = getenv(k).filter(|v| !v.is_empty()) {
            s.push_str(&format!("export {k}={}\n", sh_quote(&v.to_string_lossy())));
        }
    }
    let mut run = sh_quote(&exe.display().to_string());
    for a in args {
        run.push(' ');
        run.push_str(&sh_quote(a));
    }
    s.push_str(&format!(
        "{run}\nprintf '\\n[press Enter to close] '\nread _\n"
    ));
    s
}

/// The terminal that runs a command on Linux, from `$TERMINAL` or the first of the usual ones
/// on `path`, and the arguments that come before the command.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(super) fn terminal(
    terminal_env: Option<&str>,
    path: &std::ffi::OsStr,
) -> Option<(PathBuf, Vec<&'static str>)> {
    const KNOWN: [(&str, &[&str]); 9] = [
        ("x-terminal-emulator", &["-e"]),
        ("gnome-terminal", &["--"]),
        ("konsole", &["-e"]),
        ("xfce4-terminal", &["-x"]),
        ("kgx", &["--"]),
        ("kitty", &[]),
        ("alacritty", &["-e"]),
        ("foot", &[]),
        ("xterm", &["-e"]),
    ];
    let find = |name: &str| -> Option<PathBuf> {
        if name.contains('/') {
            return crate::sys::fs::is_executable(Path::new(name)).then(|| PathBuf::from(name));
        }
        std::env::split_paths(path)
            .map(|d| d.join(name))
            .find(|p| crate::sys::fs::is_executable(p))
    };
    if let Some(t) = terminal_env.filter(|t| !t.trim().is_empty())
        && let Some(p) = find(t.trim())
    {
        let base = p.file_name().map(|n| n.to_string_lossy().into_owned());
        let args = KNOWN
            .iter()
            .find(|(n, _)| Some(*n) == base.as_deref())
            .map_or(&["-e"][..], |(_, a)| *a);
        return Some((p, args.to_vec()));
    }
    KNOWN
        .iter()
        .find_map(|(n, a)| find(n).map(|p| (p, a.to_vec())))
}

#[cfg(test)]
mod tests {
    use super::super::menubar::demo;
    use super::*;
    use std::cell::RefCell;

    /// The characters of `line` that `cmd.exe` reads outside quotes.
    fn unquoted(line: &str) -> String {
        let mut quoted = false;
        line.chars()
            .filter(|&c| {
                if c == '"' {
                    quoted = !quoted;
                    return false;
                }
                !quoted
            })
            .collect()
    }

    /// The console's command line names the program by a variable cmd expands inside quotes,
    /// so a path with `&`, `^`, `|` or `%` runs as one program; arguments with operators are
    /// quoted.
    #[test]
    fn console_command_quotes_the_program() {
        let args = vec!["farm".to_string(), "invite".to_string(), "a&b".to_string()];
        let raw = console_args(&args).unwrap();
        let line = raw
            .strip_prefix("/k \"")
            .and_then(|l| l.strip_suffix('"'))
            .unwrap();
        assert_eq!(
            line,
            "title mmrc farm invite ab& \"%MMRC_CONSOLE_PROGRAM%\" farm invite \"a&b\""
        );
        assert_eq!(unquoted(line), "title mmrc farm invite ab&  farm invite ");
        assert_eq!(
            console_args(&["doctor".to_string()]).unwrap(),
            "/k \"title mmrc doctor& \"%MMRC_CONSOLE_PROGRAM%\" doctor\""
        );
        for bad in ["a\"&calc&\"", "%COMSPEC%", "a\nb"] {
            let args = ["farm", "remove", bad].map(String::from);
            assert!(console_args(&args).is_err(), "{bad:?}");
        }
    }

    /// A desk that records what it was asked to do.
    #[derive(Default)]
    struct Fake {
        did: RefCell<Vec<String>>,
        answer: Option<bool>,
    }

    impl Desk for Fake {
        fn terminal(&self, program: model::Program, args: &[String]) -> Result<(), String> {
            let line = format!("terminal {program:?} {}", args.join(" "));
            self.did.borrow_mut().push(line);
            Ok(())
        }
        fn open_text(&self, path: &Path) -> Result<(), String> {
            let line = format!("open {}", path.display());
            self.did.borrow_mut().push(line);
            Err("no editor".into())
        }
        fn confirm(&self, question: &str, _detail: &str) -> Result<bool, String> {
            self.did.borrow_mut().push(format!("ask {question}"));
            self.answer.ok_or_else(|| "no way to ask".to_string())
        }
        fn set_login(&self, on: bool) -> Result<(), String> {
            self.did.borrow_mut().push(format!("login {on}"));
            Ok(())
        }
        fn login(&self) -> bool {
            false
        }
        fn service(&self, _socket: &Path) -> bool {
            true
        }
    }

    /// A menu for the demo snapshot `name`, its daemon socket missing.
    fn menu(d: &Path, name: &str) -> (Menu, mpsc::Sender<Snapshot>, mpsc::Receiver<Snapshot>) {
        let (wake, _) = mpsc::channel();
        let mut m = Menu::new(d.join("none.sock"), wake);
        let (tx, rx) = mpsc::channel();
        tx.send(demo::snapshot(name).unwrap()).unwrap();
        assert!(m.take(&rx));
        (m, tx, rx)
    }

    /// Where the item of command `f` is in `c`, depth first.
    fn find(c: &Content, f: impl Fn(&model::Cmd) -> bool) -> usize {
        c.flat()
            .iter()
            .position(|i| matches!(i, Item::Command(cmd) if f(cmd)))
            .unwrap_or_else(|| panic!("no such command in {c:#?}"))
    }

    /// The text of entries, a submenu's after its title set in by `>`.
    fn shown(entries: &[Entry], depth: usize, out: &mut Vec<String>) {
        let lead = ">".repeat(depth);
        for e in entries {
            match e {
                Entry::Text(t) | Entry::Choice { title: t, .. } => {
                    out.push(format!("{lead}{}", t.trim()))
                }
                Entry::Submenu { title, entries, .. } => {
                    out.push(format!("{lead}{title}"));
                    shown(entries, depth + 1, out);
                }
                Entry::Separator => out.push(format!("{lead}-")),
            }
        }
    }

    /// What `shown` should give for `items`.
    fn want(items: &[Item], depth: usize, out: &mut Vec<String>) {
        let lead = ">".repeat(depth);
        let start = out.len();
        for i in items {
            let lines: Vec<String> = match i {
                Item::Separator => vec!["-".to_string()],
                Item::Message { tone, text, hint } => {
                    let mut l = super::wrap(text);
                    match tone {
                        model::Tone::Warn => l[0] = format!("⚠ {}", l[0]),
                        model::Tone::Upgrade => l[0] = format!("⬆ {}", l[0]),
                        model::Tone::Waiting => l[0] = format!("⧖ {}", l[0]),
                        model::Tone::Info => {}
                    }
                    l.extend(hint.iter().flat_map(|h| super::wrap(h)));
                    l
                }
                Item::Command(c) if !c.is_under() => {
                    vec![format!("{}{}", super::mark(c.mark), c.plain_title())]
                }
                Item::Notice { text, ok } => {
                    vec![format!("{} {text}", if *ok { "✓" } else { "⚠" })]
                }
                Item::Submenu(s) => {
                    let check = if s.checked == Some(true) { "✓ " } else { "" };
                    let title = s.plain_title();
                    out.push(format!("{lead}{check}{}{title}", super::mark(s.mark)));
                    want(&s.items, depth + 1, out);
                    continue;
                }
                i => i.lines().into_iter().filter(|l| !l.is_empty()).collect(),
            };
            for l in lines {
                let sep = format!("{lead}-");
                if l == "-" && (out.len() == start || out.last() == Some(&sep)) {
                    continue;
                }
                out.push(format!("{lead}{}", l.trim()));
            }
        }
        if out.len() > start && out.last() == Some(&format!("{lead}-")) {
            out.pop();
        }
    }

    /// Every item of the content is in the native menu, in order, submenus as submenus:
    /// each figure's line, each row of the table with its drawing, each command as a choice that
    /// points back at its item, a warning marked, a fix set in; no separator first or twice.
    #[test]
    fn entries_show_every_item() {
        let d = tempfile::tempdir().unwrap();
        let fake = Fake::default();
        for name in demo::NAMES {
            let (mut m, _tx, _rx) = menu(d.path(), name);
            let c = m.content(&fake, false);
            let e = entries(&c);
            let (mut got, mut wanted) = (Vec::new(), Vec::new());
            shown(&e, 0, &mut got);
            want(&c.items, 0, &mut wanted);
            assert_eq!(got, wanted, "{name}");
            fn check(entries: &[Entry], flat: &[&Item], name: &str) {
                for en in entries {
                    match en {
                        Entry::Choice { title, at, .. } => {
                            let Item::Command(cmd) = flat[*at] else {
                                panic!("{title} points at {:?}", flat[*at]);
                            };
                            assert!(title.ends_with(&cmd.plain_title()), "{name}: {title}");
                        }
                        Entry::Submenu { entries, .. } => check(entries, flat, name),
                        _ => {}
                    }
                }
            }
            check(&e, &c.flat(), name);
        }
        let (mut m, _tx, _rx) = menu(d.path(), "farm");
        let e = entries(&m.content(&fake, false));
        let title = |start: &str| {
            (e.iter().find_map(|e| match e {
                Entry::Submenu { title, icon, .. } if title.starts_with(start) => {
                    Some((title.clone(), icon.clone()))
                }
                _ => None,
            }))
            .unwrap_or_else(|| panic!("no {start} in {e:#?}"))
        };
        assert_eq!(
            title("Time saved today").0,
            "Time saved today  ▄▆▁▂█▇▄  30m"
        );
        let (drawn, icon) = title("node-s");
        assert_eq!(drawn, "node-s  ▮▮▮▮▪▪▪▯  14 of 16");
        let (chips, short) = icon.expect("its slots");
        assert_eq!((chips.mine, chips.others, chips.total), (8, 6, 16));
        assert_eq!(short, "node-s  14 of 16");
        let (mut m, _tx, _rx) = menu(d.path(), "problem");
        let e = entries(&m.content(&fake, false));
        let at = (e.iter())
            .position(|e| matches!(e, Entry::Text(t) if t == "⚠ node-s: disk low"))
            .unwrap_or_else(|| panic!("{e:#?}"));
        assert!(
            e[at..]
                .iter()
                .any(|e| matches!(e, Entry::Choice { title, .. }
                if title.starts_with(INDENT) && title.trim() == "Clean Up Cache on node-s")),
            "its fix is right under it: {e:#?}"
        );
        let (mut m, _tx, _rx) = menu(d.path(), "waiting");
        let e = entries(&m.content(&fake, false));
        assert!(
            e.iter().any(|e| matches!(e, Entry::Choice { title, .. }
                if title.starts_with(INDENT) && title.trim() == "Compile Them Here")),
            "{e:#?}"
        );
    }

    /// A note is a submenu of its short title: its detail a row of words, its hint a row set
    /// in, then its answers as choices; a click marks the network through the daemon or opens
    /// a terminal to join.
    #[test]
    fn notes_show_their_detail_and_answers_in_their_submenu() {
        let d = tempfile::tempdir().unwrap();
        let fake = Fake::default();
        let (mut m, _tx, rx) = menu(d.path(), "nearby");
        let c = m.content(&fake, false);
        let mut got = Vec::new();
        shown(&entries(&c), 0, &mut got);
        let at = got
            .iter()
            .position(|l| l == "ⓘ mmrc machines on a new network")
            .unwrap_or_else(|| panic!("{got:#?}"));
        assert_eq!(
            got[at..at + 9],
            [
                "ⓘ mmrc machines on a new network",
                ">2 mmrc machines on this network. Is it private?",
                ">On a private network, new machines join without a code.",
                ">-",
                ">Mark Network Private",
                ">Not Private",
                "ⓘ 2 mmrc machines of another farm nearby",
                ">Join their farm to share compiles and the cache.",
                ">-",
            ]
        );
        assert_eq!(got[at + 9], ">Join That Farm…");
        let join = find(&c, |cmd| cmd.title == "Join That Farm…");
        assert!(!m.clicked(&fake, join));
        assert_eq!(*fake.did.borrow(), ["terminal Mmrc farm join"]);
        let mark = find(&c, |cmd| cmd.title == "Mark Network Private");
        assert!(!m.clicked(&fake, mark));
        assert_eq!(
            m.notice.as_ref().map(|n| n.0.as_str()),
            Some("Marking the network private…")
        );
        let deadline = Instant::now() + Duration::from_secs(10);
        while m.notice.as_ref().is_some_and(|(_, ok, _)| *ok) {
            assert!(Instant::now() < deadline, "no result");
            std::thread::sleep(Duration::from_millis(20));
            m.take(&rx);
        }
        assert_eq!(
            m.notice.as_ref().map(|n| n.0.as_str()),
            Some("The daemon is not running")
        );
    }

    /// While the menu is open a new snapshot changes figures in place but no entry comes, goes
    /// or moves; once it closes the new shape shows.
    #[test]
    fn open_menu_keeps_its_entries() {
        let d = tempfile::tempdir().unwrap();
        let fake = Fake::default();
        let (mut m, tx, rx) = menu(d.path(), "idle");
        let idle = m.content(&fake, false);
        tx.send(demo::snapshot("problem").unwrap()).unwrap();
        assert!(m.take(&rx));
        let open = m.content(&fake, true);
        assert!(open.same_shape(&idle));
        assert!(same_kinds(&entries(&open), &entries(&idle)));
        let closed = m.content(&fake, false);
        assert!(!closed.same_shape(&idle));
        let want = model::content(&demo::snapshot("problem").unwrap(), &m.local(&fake));
        assert_eq!(closed, want);
    }

    /// A click carries out its item's command: a terminal, start at login, a daemon command
    /// in the background with its notice and then its result, an upgrade only once
    /// confirmed (no way to ask: the notice says so), quit.
    #[test]
    fn clicks_carry_out_commands() {
        let d = tempfile::tempdir().unwrap();
        let fake = Fake::default();
        let (mut m, _tx, rx) = menu(d.path(), "idle");
        let c = m.content(&fake, false);
        let doctor = find(&c, |cmd| cmd.command == Command::mmrc(&["doctor"]));
        assert!(!m.clicked(&fake, doctor));
        assert!(!m.clicked(&fake, find(&c, |cmd| cmd.title == "Open at Login")));
        assert_eq!(*fake.did.borrow(), ["terminal Mmrc doctor", "login true"]);
        assert!(m.clicked(&fake, find(&c, |cmd| cmd.command == Command::Quit)));
        assert!(!m.clicked(&fake, 0), "the header does nothing");

        let serve = find(&c, |cmd| matches!(cmd.command, Command::Act { .. }));
        assert!(!m.clicked(&fake, serve));
        let c = m.content(&fake, false);
        assert!(
            c.items
                .iter()
                .any(|i| matches!(i, Item::Notice { ok: true, .. })),
            "{c:#?}"
        );
        let deadline = Instant::now() + Duration::from_secs(10);
        while m.notice.as_ref().is_some_and(|(_, ok, _)| *ok) {
            assert!(Instant::now() < deadline, "no result");
            std::thread::sleep(Duration::from_millis(20));
            m.take(&rx);
        }
        let (text, ok, _) = m.notice.clone().unwrap();
        assert!(!ok);
        assert_eq!(text, "The daemon is not running");

        let (mut m, _tx, _rx) = menu(d.path(), "upgrade");
        let c = m.content(&fake, false);
        let up = find(&c, |cmd| matches!(cmd.command, Command::Upgrade { .. }));
        fake.did.borrow_mut().clear();
        assert!(!m.clicked(&fake, up));
        assert!(
            fake.did.borrow()[0].starts_with("ask Upgrade node-t to mmrc "),
            "{:?}",
            fake.did.borrow()
        );
        assert_eq!(
            m.notice.as_ref().map(|n| n.0.as_str()),
            Some("no way to ask")
        );
        let decline = Fake {
            answer: Some(false),
            ..Fake::default()
        };
        m.notice = None;
        assert!(!m.clicked(&decline, up));
        assert!(m.notice.is_none(), "declined: nothing done");
    }

    /// A tray icon is the menu bar item's shape in the color asked, ringed by the opposite
    /// shade when asked; each glyph's differs.
    #[test]
    fn tinted_icons() {
        let idle = Glyph::Up {
            here: model::Load::Idle,
            farm: false,
            badge: model::Badge::None,
        };
        let white = tinted(idle, [255, 255, 255], false);
        let shape = icon::rgba(idle);
        assert_eq!(white.len(), shape.len());
        for (p, s) in white.chunks(4).zip(shape.chunks(4)) {
            assert_eq!(p[3], s[3]);
            if p[3] > 0 {
                assert_eq!(&p[..3], &[255, 255, 255]);
            }
        }
        let ringed = tinted(idle, [255, 255, 255], true);
        let drawn = |img: &[u8]| img.chunks(4).filter(|p| p[3] > 0).count();
        assert!(drawn(&ringed) > drawn(&white));
        assert!(ringed.chunks(4).any(|p| p[3] > 0 && p[..3] == [0, 0, 0]));
        let all: std::collections::HashSet<Vec<u8>> = Glyph::all()
            .into_iter()
            .map(|g| tinted(g, [0, 0, 0], false))
            .collect();
        assert_eq!(all.len(), Glyph::all().len());
    }

    /// The terminal script runs this binary with the command's arguments, passing on the
    /// state dir, socket and config file it was given, quoted, and waits for Enter.
    #[test]
    fn terminal_scripts() {
        let env = |k: &str| match k {
            "MMRC_DIR" => Some(OsString::from("/s/it's here")),
            "MMRC_SOCKET" => Some(OsString::new()),
            _ => None,
        };
        let args = ["farm".to_string(), "upgrade".to_string()];
        let s = script_text(Path::new("/opt/bin/mmrc"), &args, &env);
        assert!(
            s.starts_with(
                "#!/bin/sh\nexport MMRC_DIR='/s/it'\\''s here'\n\
                 '/opt/bin/mmrc' 'farm' 'upgrade'\n"
            ),
            "{s}"
        );
        assert!(s.ends_with("read _\n"), "{s}");
    }

    /// `$TERMINAL` wins when it is there; else the first known terminal on `PATH`, with the
    /// arguments it takes before a command.
    #[cfg(unix)]
    #[test]
    fn terminal_found() {
        let d = tempfile::tempdir().unwrap();
        let put = |name: &str| {
            let p = d.path().join(name);
            std::fs::write(&p, "#!/bin/sh\n").unwrap();
            crate::sys::fs::set_mode(&p, 0o755).unwrap();
        };
        let path = d.path().as_os_str();
        assert_eq!(terminal(None, path), None);
        put("xterm");
        put("gnome-terminal");
        let (t, args) = terminal(None, path).unwrap();
        assert_eq!(t, d.path().join("gnome-terminal"));
        assert_eq!(args, ["--"]);
        let (t, args) = terminal(Some("xterm"), path).unwrap();
        assert_eq!(t, d.path().join("xterm"));
        assert_eq!(args, ["-e"]);
        let (t, _) = terminal(Some("missing-term"), path).unwrap();
        assert_eq!(t, d.path().join("gnome-terminal"));
    }
}
