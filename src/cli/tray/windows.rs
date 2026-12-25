//! The tray icon on Windows: a notification-area icon and its menu (tray-icon, with muda) on
//! this thread, which runs a message loop and looks at new figures and clicks every [`TICK`].
//! The menu is a popup this thread runs while it is open, so it changes only between opens:
//! in place when its entries keep their kinds, else built again. The icon is white on a dark
//! taskbar and black on a light one.

use super::model::{self, Glyph, Program, Snapshot};
use super::{Desk, Entry, Menu};
use crate::cli::menubar::chips;
use crate::config::Paths;
use crate::service;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use tray_icon::menu::{
    CheckMenuItem, Icon as MenuIcon, IsMenuItem, Menu as NativeMenu, MenuEvent, MenuId, MenuItem,
    PredefinedMenuItem, Submenu,
};
use tray_icon::{Icon, TrayIcon, TrayIconBuilder, TrayIconEvent};

/// How often, in ms, the message loop takes new figures; a click wakes it.
const TICK: u32 = 1000;

/// The longest tooltip the notification area shows, in UTF-16 units less its terminator.
const TOOLTIP_MAX: usize = 127;

/// Run the tray icon until it is quit.
pub(super) fn run(paths: Paths) -> anyhow::Result<i32> {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, MSG, MsgWaitForMultipleObjects, PM_REMOVE, PeekMessageW, QS_ALLINPUT,
        TranslateMessage, WM_QUIT,
    };
    detach_from_own_console();
    let (snap_tx, snap_rx) = mpsc::sync_channel::<Snapshot>(1);
    let (wake_tx, wake_rx) = mpsc::channel::<()>();
    let open = Arc::new(AtomicBool::new(false));
    {
        let socket = paths.socket.clone();
        let open = open.clone();
        std::thread::Builder::new()
            .name("mmrc-tray-poll".into())
            .spawn(move || super::poll(&socket, &snap_tx, &wake_rx, &open))?;
    }
    let mut ui = Ui::new(&paths, wake_tx, open, &snap_rx)?;
    loop {
        // SAFETY: waits on no handles, for any input to this thread or the timeout.
        unsafe { MsgWaitForMultipleObjects(0, std::ptr::null(), 0, TICK, QS_ALLINPUT) };
        // SAFETY: an all-zero MSG is valid; PeekMessageW fills it.
        let mut msg: MSG = unsafe { std::mem::zeroed() };
        // SAFETY: takes this thread's messages, for any window.
        while unsafe { PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) } != 0 {
            if msg.message == WM_QUIT {
                return Ok(0);
            }
            // SAFETY: a message just taken from this thread's queue.
            unsafe {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        let again = (crate::cli::menubar::RERUN.lock())
            .unwrap_or_else(|p| p.into_inner())
            .is_some();
        if ui.tick(&snap_rx) || again {
            return Ok(0);
        }
    }
}

/// Close the console window Windows opened for this process when it has one of its own (it
/// was started at login, not from a terminal): a tray icon shows no window.
fn detach_from_own_console() {
    use windows_sys::Win32::System::Console::{FreeConsole, GetConsoleProcessList};
    let mut pids = [0u32; 2];
    // SAFETY: `pids` holds the 2 entries given.
    let n = unsafe { GetConsoleProcessList(pids.as_mut_ptr(), pids.len() as u32) };
    if n == 1 {
        // SAFETY: detaches this process from its console, which then closes.
        unsafe { FreeConsole() };
    }
}

/// Whether the taskbar is light (`SystemUsesLightTheme`).
fn light_taskbar() -> bool {
    use crate::sys::winreg;
    winreg::get_dword(
        winreg::Hive::User,
        r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize",
        "SystemUsesLightTheme",
    )
    .ok()
    .flatten()
    .is_some_and(|v| v != 0)
}

/// The icon for `glyph`, in the taskbar's contrasting shade.
fn icon_for(glyph: Glyph, light: bool) -> anyhow::Result<Icon> {
    let rgb = if light { [0; 3] } else { [255; 3] };
    Ok(Icon::from_rgba(
        super::tinted(glyph, rgb, false),
        super::icon::SIZE,
        super::icon::SIZE,
    )?)
}

/// `text` as a menu item shows it: `&` marks an access key, so it is doubled.
fn label(text: &str) -> String {
    text.replace('&', "&&")
}

/// `text` cut to what the notification area shows.
fn tooltip(text: &str) -> String {
    let mut out = String::new();
    let mut units = 0;
    for c in text.chars() {
        units += c.len_utf16();
        if units > TOOLTIP_MAX {
            break;
        }
        out.push(c);
    }
    out
}

/// One native item of the menu.
enum Native {
    Text(MenuItem),
    Choice(MenuItem),
    Check(CheckMenuItem),
    Sub(Submenu, Vec<Native>),
    Separator(PredefinedMenuItem),
}

/// A machine's chiplets as a menu icon.
fn chips_icon(c: &model::Chips) -> Option<MenuIcon> {
    let side = chips::SQUARE;
    MenuIcon::from_rgba(chips::square(c, &super::CHIP_COLORS), side, side).ok()
}

/// A submenu's title: beside an icon, the one without the drawing it shows.
fn sub_title<'a>(title: &'a str, icon: &'a Option<(model::Chips, String)>) -> &'a str {
    icon.as_ref().map_or(title, |(_, short)| short)
}

impl Native {
    fn new(e: &Entry) -> Native {
        match e {
            Entry::Text(t) => Native::Text(MenuItem::new(label(t), false, None)),
            Entry::Choice {
                title,
                enabled,
                checked: Some(on),
                ..
            } => Native::Check(CheckMenuItem::new(label(title), *enabled, *on, None)),
            Entry::Choice { title, enabled, .. } => {
                Native::Choice(MenuItem::new(label(title), *enabled, None))
            }
            Entry::Submenu {
                title,
                icon,
                enabled,
                entries,
            } => {
                let sub = Submenu::new(label(sub_title(title, icon)), *enabled);
                if let Some((chips, _)) = icon {
                    sub.set_icon(chips_icon(chips));
                }
                let natives: Vec<Native> = entries.iter().map(Native::new).collect();
                for n in &natives {
                    if let Err(e) = sub.append(n.item()) {
                        eprintln!("mmrc menubar: menu: {e}");
                    }
                }
                Native::Sub(sub, natives)
            }
            Entry::Separator => Native::Separator(PredefinedMenuItem::separator()),
        }
    }

    fn item(&self) -> &dyn IsMenuItem {
        match self {
            Native::Text(i) | Native::Choice(i) => i,
            Native::Check(i) => i,
            Native::Sub(i, _) => i,
            Native::Separator(i) => i,
        }
    }

    fn id(&self) -> &MenuId {
        match self {
            Native::Text(i) | Native::Choice(i) => i.id(),
            Native::Check(i) => i.id(),
            Native::Sub(i, _) => i.id(),
            Native::Separator(i) => i.id(),
        }
    }

    /// Show `e`, an entry of the kind this item was made for.
    fn update(&self, e: &Entry) {
        match (self, e) {
            (Native::Text(i), Entry::Text(t)) => {
                if i.text() != label(t) {
                    i.set_text(label(t));
                }
            }
            (Native::Choice(i), Entry::Choice { title, enabled, .. }) => {
                if i.text() != label(title) {
                    i.set_text(label(title));
                }
                i.set_enabled(*enabled);
            }
            (
                Native::Check(i),
                Entry::Choice {
                    title,
                    enabled,
                    checked,
                    ..
                },
            ) => {
                if i.text() != label(title) {
                    i.set_text(label(title));
                }
                i.set_enabled(*enabled);
                i.set_checked(checked.unwrap_or(false));
            }
            (
                Native::Sub(i, natives),
                Entry::Submenu {
                    title,
                    icon,
                    enabled,
                    entries,
                },
            ) => {
                let title = label(sub_title(title, icon));
                if i.text() != title {
                    i.set_text(title);
                }
                i.set_icon(icon.as_ref().and_then(|(c, _)| chips_icon(c)));
                i.set_enabled(*enabled);
                for (n, e) in natives.iter().zip(entries) {
                    n.update(e);
                }
            }
            _ => {}
        }
    }
}

/// The content item of the command whose native item has `id`, among `natives` showing
/// `entries` and their submenus.
fn clicked_at(natives: &[Native], entries: &[Entry], id: &MenuId) -> Option<usize> {
    natives.iter().zip(entries).find_map(|(n, e)| match (n, e) {
        (_, Entry::Choice { at, .. }) if n.id() == id => Some(*at),
        (Native::Sub(_, ns), Entry::Submenu { entries, .. }) => clicked_at(ns, entries, id),
        _ => None,
    })
}

/// What a click on Windows does: a console window, Notepad, a message box, the Run value.
struct WinDesk;

impl Desk for WinDesk {
    fn terminal(&self, program: Program, args: &[String]) -> Result<(), String> {
        use std::os::windows::process::CommandExt;
        use windows_sys::Win32::System::Threading::CREATE_NEW_CONSOLE;
        let exe = match program {
            Program::Mmrc => service::program()
                .map_err(|e| e.to_string())?
                .display()
                .to_string(),
            Program::Cargo => "cargo".to_string(),
        };
        // A console window of its own that stays open (`/k`) after the command ends.
        std::process::Command::new("cmd.exe")
            .raw_arg(super::console_args(args)?)
            .env(super::CONSOLE_PROGRAM_ENV, exe)
            .creation_flags(CREATE_NEW_CONSOLE)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map(drop)
            .map_err(|e| e.to_string())
    }

    fn open_text(&self, path: &Path) -> Result<(), String> {
        std::process::Command::new("notepad.exe")
            .arg(path)
            .spawn()
            .map(drop)
            .map_err(|e| e.to_string())
    }

    fn confirm(&self, question: &str, detail: &str) -> Result<bool, String> {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            IDYES, MB_ICONQUESTION, MB_SETFOREGROUND, MB_TOPMOST, MB_YESNO, MessageBoxW,
        };
        let wide = |s: &str| -> Vec<u16> { s.encode_utf16().chain(Some(0)).collect() };
        let text = wide(&format!("{question}\n\n{detail}"));
        let caption = wide("mmrc");
        // SAFETY: both strings are NUL-terminated UTF-16 that outlive the call.
        let r = unsafe {
            MessageBoxW(
                std::ptr::null_mut(),
                text.as_ptr(),
                caption.as_ptr(),
                MB_YESNO | MB_ICONQUESTION | MB_SETFOREGROUND | MB_TOPMOST,
            )
        };
        Ok(r == IDYES)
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

/// The tray icon, its menu, and what they show now.
struct Ui {
    tray: TrayIcon,
    menu: NativeMenu,
    model: Menu,
    /// The entries shown, and the native item of each.
    shown: Vec<Entry>,
    natives: Vec<Native>,
    glyph: Option<(Glyph, bool)>,
    tooltip: String,
    /// The menu was just opened, or is about to be (read by the polling thread).
    open: Arc<AtomicBool>,
    wake: mpsc::Sender<()>,
}

impl Ui {
    /// The tray icon, shown once the first snapshot from `snaps` is in.
    fn new(
        paths: &Paths,
        wake: mpsc::Sender<()>,
        open: Arc<AtomicBool>,
        snaps: &mpsc::Receiver<Snapshot>,
    ) -> anyhow::Result<Ui> {
        let mut model = Menu::new(paths.socket.clone(), wake.clone());
        model.wait_first(snaps)?;
        let first = model.content(&WinDesk, false);
        let glyph = (first.glyph, light_taskbar());
        let tip = tooltip(&first.tooltip);
        let menu = NativeMenu::new();
        let tray = TrayIconBuilder::new()
            .with_menu(Box::new(menu.clone()))
            .with_menu_on_left_click(true)
            .with_icon(icon_for(glyph.0, glyph.1)?)
            .with_tooltip(&tip)
            .build()?;
        let mut ui = Ui {
            tray,
            menu,
            model,
            shown: Vec::new(),
            natives: Vec::new(),
            glyph: Some(glyph),
            tooltip: tip,
            open,
            wake,
        };
        ui.render();
        Ok(ui)
    }

    /// Take the newest snapshot, the results of commands and the clicks; show what changed:
    /// whether Quit was chosen.
    fn tick(&mut self, snaps: &mpsc::Receiver<Snapshot>) -> bool {
        let mut changed = self.model.take(snaps);
        while let Ok(e) = MenuEvent::receiver().try_recv() {
            if let Some(at) = clicked_at(&self.natives, &self.shown, &e.id) {
                if self.model.clicked(&WinDesk, at) {
                    return true;
                }
                changed = true;
            }
        }
        let mut near = false;
        while let Ok(e) = TrayIconEvent::receiver().try_recv() {
            // The pointer reaches the icon before the click that opens the menu, whose figures
            // stand still while it is open: asked for then, they are new.
            near |= matches!(e, TrayIconEvent::Click { .. } | TrayIconEvent::Enter { .. });
        }
        if near {
            self.open.store(true, Ordering::Relaxed);
            let _ = self.wake.send(());
        }
        if changed {
            self.render();
        }
        false
    }

    /// Show the content now: the icon if its glyph or the taskbar's shade changed, the
    /// tooltip, the entries in place if they keep their kinds, else a new set of items.
    fn render(&mut self) {
        let c = self.model.content(&WinDesk, false);
        let glyph = (c.glyph, light_taskbar());
        if self.glyph != Some(glyph) {
            match icon_for(glyph.0, glyph.1) {
                Ok(i) => {
                    let _ = self.tray.set_icon(Some(i));
                    self.glyph = Some(glyph);
                }
                Err(e) => eprintln!("mmrc menubar: icon: {e:#}"),
            }
        }
        let tip = tooltip(&c.tooltip);
        if self.tooltip != tip {
            let _ = self.tray.set_tooltip(Some(&tip));
            self.tooltip = tip;
        }
        let entries = super::entries(&c);
        if super::same_kinds(&self.shown, &entries) {
            for (n, e) in self.natives.iter().zip(&entries) {
                n.update(e);
            }
        } else {
            for n in &self.natives {
                let _ = self.menu.remove(n.item());
            }
            self.natives = entries.iter().map(Native::new).collect();
            for n in &self.natives {
                if let Err(e) = self.menu.append(n.item()) {
                    eprintln!("mmrc menubar: menu: {e}");
                }
            }
        }
        self.shown = entries;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An `&` shows as itself; a long tooltip is cut to what the notification area shows.
    #[test]
    fn labels_and_tooltips() {
        assert_eq!(label("Tidy & restart"), "Tidy && restart");
        assert_eq!(tooltip("mmrc: healthy"), "mmrc: healthy");
        let long = "é".repeat(200);
        assert_eq!(tooltip(&long).chars().count(), TOOLTIP_MAX);
    }
}
