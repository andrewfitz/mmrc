//! The tray icon on Linux: a StatusNotifierItem on the session bus (ksni), which KDE, GNOME
//! with the AppIndicator extension, and most other panels show. The item holds the shared
//! [`Menu`]; this thread hands it new snapshots and command results, and the panel asks for
//! its menu, built from the content as shown. Opening the menu shows the newest content; from
//! then until a click or [`super::OPEN_HOLD`] its entries keep their places. The icon is white
//! with a dark ring, which reads on a panel of either shade. It shows once the first snapshot
//! is in; started before the panel (at login), it waits up to [`HOST_WAIT`] for a tray host.

use super::model::{Content, Program, Snapshot};
use super::{Desk, Entry, Menu};
use crate::config::Paths;
use crate::service;
use ksni::blocking::TrayMethods;
use ksni::menu::{CheckmarkItem, StandardItem, SubMenu};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// How often this thread looks whether the tray is gone or quit; new figures and command
/// results wake it.
const TICK: Duration = Duration::from_secs(1);

/// How long the icon waits for a tray host to show it, when none has yet: started at login,
/// it may run before the panel does.
const HOST_WAIT: Duration = Duration::from_secs(120);

/// What a desktop needs to show the icon.
const NEEDS_HOST: &str = "the desktop shows StatusNotifierItems only with a tray host (KDE, or \
                          GNOME's AppIndicator extension)";

/// Run the tray icon until it is quit.
pub(super) fn run(paths: Paths) -> anyhow::Result<i32> {
    let (snap_tx, snap_rx) = mpsc::sync_channel::<Snapshot>(1);
    let (wake_tx, wake_rx) = mpsc::channel::<()>();
    let (quit_tx, quit_rx) = mpsc::channel::<()>();
    let open = Arc::new(AtomicBool::new(false));
    {
        let socket = paths.socket.clone();
        let open = open.clone();
        std::thread::Builder::new()
            .name("mmrc-tray-poll".into())
            .spawn(move || super::poll(&socket, &snap_tx, &wake_rx, &open))?;
    }
    let desk = LinuxDesk {
        dir: paths.dir.join(service::MENUBAR_DIR),
    };
    let mut model = Menu::new(paths.socket.clone(), wake_tx.clone());
    model.wait_first(&snap_rx)?;
    let content = model.content(&desk, false);
    let hosted = Arc::new(AtomicBool::new(true));
    let tray = Item {
        model,
        content,
        desk,
        open_until: None,
        quit: quit_tx,
        open,
        wake: wake_tx,
        hosted: hosted.clone(),
    };
    // No tray host yet is no failure: the item registers once one starts.
    let handle = tray
        .assume_sni_available(true)
        .spawn()
        .map_err(|e| anyhow::anyhow!("no tray here ({e}): {NEEDS_HOST}"))?;
    let started = Instant::now();
    let mut shown = hosted.load(Ordering::Relaxed);
    if !shown {
        eprintln!(
            "mmrc menubar: no tray host yet: waiting up to {} s for one; {NEEDS_HOST}",
            HOST_WAIT.as_secs()
        );
    }
    loop {
        if quit_rx.try_recv().is_ok() || handle.is_closed() {
            break;
        }
        shown |= hosted.load(Ordering::Relaxed);
        if !shown && started.elapsed() >= HOST_WAIT {
            handle.shutdown().wait();
            anyhow::bail!("no tray here (no tray host came): {NEEDS_HOST}");
        }
        // A new snapshot (a command's result wakes the polling thread, so one follows) is
        // taken inside the item, which shows the content again.
        match snap_rx.recv_timeout(TICK) {
            Ok(s) => {
                let (tx, rx) = mpsc::channel();
                let _ = tx.send(s);
                for s in snap_rx.try_iter() {
                    let _ = tx.send(s);
                }
                if handle.update(move |t: &mut Item| t.refresh(&rx)).is_none() {
                    break;
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    handle.shutdown().wait();
    Ok(0)
}

/// What a click on Linux does: the desktop's terminal, `xdg-open`, a zenity or kdialog
/// question, the XDG autostart entry.
struct LinuxDesk {
    /// `<state dir>/menubar`: the terminal scripts.
    dir: PathBuf,
}

impl Desk for LinuxDesk {
    fn terminal(&self, program: Program, args: &[String]) -> Result<(), String> {
        let path = std::env::var_os("PATH").unwrap_or_default();
        let (term, targs) = super::terminal(std::env::var("TERMINAL").ok().as_deref(), &path)
            .ok_or("no terminal found (set TERMINAL)")?;
        let exe = match program {
            Program::Mmrc => service::program().map_err(|e| e.to_string())?,
            Program::Cargo => PathBuf::from("cargo"),
        };
        let name = crate::cli::menubar::script_name(args);
        let script = (|| -> std::io::Result<PathBuf> {
            std::fs::create_dir_all(&self.dir)?;
            let p = self.dir.join(format!("{name}.sh"));
            std::fs::write(&p, super::script_text(&exe, args, &|k| std::env::var_os(k)))?;
            crate::sys::fs::set_mode(&p, 0o700)?;
            Ok(p)
        })()
        .map_err(|e| e.to_string())?;
        spawn_reaped(std::process::Command::new(&term).args(targs).arg(&script))
            .map_err(|e| format!("{}: {e}", term.display()))
    }

    fn open_text(&self, path: &Path) -> Result<(), String> {
        spawn_reaped(std::process::Command::new("xdg-open").arg(path))
            .map_err(|e| format!("xdg-open: {e}"))
    }

    fn confirm(&self, question: &str, detail: &str) -> Result<bool, String> {
        let text = format!("{question}\n\n{detail}");
        let asked = std::process::Command::new("zenity")
            .args(["--question", "--title=mmrc", "--text"])
            .arg(&text)
            .status()
            .or_else(|_| {
                std::process::Command::new("kdialog")
                    .args(["--title", "mmrc", "--yesno"])
                    .arg(&text)
                    .status()
            });
        match asked {
            Ok(st) => Ok(st.success()),
            Err(_) => Err(
                "No zenity or kdialog to ask with: run mmrc farm upgrade <machine> instead".into(),
            ),
        }
    }

    fn set_login(&self, on: bool) -> Result<(), String> {
        service::set_menubar_login(on, false).map_err(|e| format!("{e:#}"))
    }

    fn login(&self) -> bool {
        service::menubar_login()
    }

    fn service(&self, socket: &Path) -> bool {
        service::serves(socket)
    }
}

/// Spawn `c` with no stdio and reap it on a thread of its own: a terminal that forks a server
/// ends at once.
fn spawn_reaped(c: &mut std::process::Command) -> std::io::Result<()> {
    let mut child = c
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()?;
    let _ = std::thread::Builder::new()
        .name("mmrc-tray-reap".into())
        .spawn(move || child.wait());
    Ok(())
}

/// The StatusNotifierItem: the shared menu state and the content as shown.
struct Item {
    model: Menu,
    content: Content,
    desk: LinuxDesk,
    /// The menu counts as open until then (its about-to-show, plus [`super::OPEN_HOLD`]).
    open_until: Option<Instant>,
    /// Tells the main thread to quit.
    quit: mpsc::Sender<()>,
    /// The menu was just opened (read by the polling thread).
    open: Arc<AtomicBool>,
    /// Wakes the polling thread.
    wake: mpsc::Sender<()>,
    /// A tray host shows the item now (the StatusNotifierWatcher is there).
    hosted: Arc<AtomicBool>,
}

impl Item {
    fn is_open(&self) -> bool {
        self.open_until.is_some_and(|t| Instant::now() < t)
    }

    /// Take what `snaps` holds and the results of commands; show the content again if it may
    /// have changed.
    fn refresh(&mut self, snaps: &mpsc::Receiver<Snapshot>) {
        if self.model.take(snaps) {
            self.content = self.model.content(&self.desk, self.is_open());
        }
    }

    /// Carry out the command of content item `at`.
    fn clicked(&mut self, at: usize) {
        self.open_until = None;
        if self.model.clicked(&self.desk, at) {
            let _ = self.quit.send(());
            // Its snapshot wakes the main thread.
            let _ = self.wake.send(());
            return;
        }
        self.content = self.model.content(&self.desk, false);
    }
}

impl ksni::Tray for Item {
    const MENU_ON_ACTIVATE: bool = true;

    fn id(&self) -> String {
        "mmrc".into()
    }

    fn title(&self) -> String {
        "mmrc".into()
    }

    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        let rgba = super::tinted(self.content.glyph, [255, 255, 255], true);
        // ARGB, in network byte order.
        let data = rgba
            .chunks(4)
            .flat_map(|p| [p[3], p[0], p[1], p[2]])
            .collect();
        vec![ksni::Icon {
            width: super::icon::SIZE as i32,
            height: super::icon::SIZE as i32,
            data,
        }]
    }

    fn tool_tip(&self) -> ksni::ToolTip {
        ksni::ToolTip {
            title: self.content.tooltip.clone(),
            ..Default::default()
        }
    }

    fn watcher_online(&self) {
        self.hosted.store(true, Ordering::Relaxed);
    }

    fn watcher_offline(&self, _reason: ksni::OfflineReason) -> bool {
        self.hosted.store(false, Ordering::Relaxed);
        true
    }

    fn menu_about_to_show(&mut self) {
        // The newest content, in its own shape; it then stays in place while open.
        self.content = self.model.content(&self.desk, false);
        self.open_until = Some(Instant::now() + super::OPEN_HOLD);
        self.open.store(true, Ordering::Relaxed);
        let _ = self.wake.send(());
    }

    fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
        native(super::entries(&self.content))
    }
}

/// Native entries for `entries`: lines of text disabled, commands and submenus as they are
/// (a row's drawing is in its title, as characters).
fn native(entries: Vec<Entry>) -> Vec<ksni::MenuItem<Item>> {
    // An underscore marks an access key: doubled to show as one.
    let label = |t: &str| t.replace('_', "__");
    entries
        .into_iter()
        .map(|e| match e {
            Entry::Text(t) => StandardItem {
                label: label(&t),
                enabled: false,
                ..Default::default()
            }
            .into(),
            Entry::Choice {
                title,
                enabled,
                checked: Some(on),
                at,
            } => CheckmarkItem {
                label: label(&title),
                enabled,
                checked: on,
                activate: Box::new(move |t: &mut Item| t.clicked(at)),
                ..Default::default()
            }
            .into(),
            Entry::Choice {
                title, enabled, at, ..
            } => StandardItem {
                label: label(&title),
                enabled,
                activate: Box::new(move |t: &mut Item| t.clicked(at)),
                ..Default::default()
            }
            .into(),
            Entry::Submenu {
                title,
                enabled,
                entries,
                ..
            } => SubMenu {
                label: label(&title),
                enabled,
                submenu: native(entries),
                ..Default::default()
            }
            .into(),
            Entry::Separator => ksni::MenuItem::Separator,
        })
        .collect()
}
