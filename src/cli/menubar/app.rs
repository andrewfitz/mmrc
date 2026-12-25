//! The menu bar item itself (macOS): an `NSStatusItem` with its `NSMenu` on the main thread,
//! in an accessory app (no Dock icon), kept up to date by a thread that asks the daemon every
//! [`OPEN_EVERY`] while the menu is open and every [`CLOSED_EVERY`] while it is closed. That
//! thread also claims the daemon's new alerts and shows them as notifications.
//!
//! The model's items become menu entries. Every entry that can be chosen is an ordinary menu
//! item, so it keeps the system's highlight, keyboard use and VoiceOver: a command is a symbol
//! and a title, and a row of the table ([`model::Row`]) an attributed title with tab stops
//! ([`draw::row_title`]). While an item is highlighted, the parts of its title that have colors
//! of their own take the highlight's. Entries to read only (the header, a problem's text, the
//! figures in a submenu) are views, in full contrast, each one accessibility element with a
//! label in words.
//!
//! Just before the menu opens it takes the newest snapshot, waiting at most [`FRESH_WAIT`].
//! While it is open no entry comes, goes or moves ([`model::Content::while_open`]); each part is
//! set only when it changed (setting a title, image or tooltip again lays an open menu out
//! again), and figures use digits of one width in fixed columns, so nothing moves as they
//! change. A closed menu is left as it is, so all a poll costs then is the icon. The status item first shows once the
//! first snapshot is in, so its first icon and menu are final.

use super::draw::{
    self, GRAPHIC_H, GRAPHIC_W, boxed, detail_title, figure_font, graphic_image, health_symbol,
    mark_symbol, menu_font, ns, small_font, symbol,
};
use super::icon;
use super::model::{self, Command, Content, Glyph, Health, Item, Local, Mark, Snapshot, Tone};
use crate::config::Paths;
use crate::service;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{
    AllocAnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, Message, define_class,
    msg_send, sel,
};
use objc2_app_kit::{
    NSAccessibility, NSAccessibilityStaticTextRole, NSAlert, NSAlertFirstButtonReturn,
    NSApplication, NSApplicationActivationPolicy, NSAutoresizingMaskOptions, NSBitmapImageRep,
    NSColor, NSControlStateValueOff, NSControlStateValueOn, NSDeviceRGBColorSpace, NSFont,
    NSFontWeightSemibold, NSImage, NSImageScaling, NSImageView, NSLineBreakMode, NSMenu,
    NSMenuDelegate, NSMenuItem, NSStatusBar, NSStatusItem, NSTextAlignment, NSTextField, NSView,
};
use objc2_foundation::{
    NSAttributedString, NSDate, NSPoint, NSRect, NSRunLoop, NSRunLoopCommonModes, NSSize, NSTimer,
};
use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::ptr::NonNull;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// How often the daemon is asked while the menu is open.
const OPEN_EVERY: Duration = Duration::from_secs(2);
/// How often the daemon is asked while the menu is closed.
const CLOSED_EVERY: Duration = Duration::from_secs(3);
/// How often, in seconds, the main thread takes new figures and results while the menu is open
/// or a command runs; and otherwise, give or take [`IDLE_SLACK`], so an idle item seldom wakes
/// the machine. A click or the menu opening is taken at once.
const TICK: f64 = 0.25;
const IDLE_TICK: f64 = 1.5;
const IDLE_SLACK: f64 = 0.5;
/// How long the notice of a command's result stays.
const NOTICE_FOR: Duration = Duration::from_secs(60);

/// The longest the menu waits, as it opens, for the daemon's newest figures: after that it
/// shows the last ones, and the newest a moment later.
const FRESH_WAIT: Duration = Duration::from_millis(80);

/// The menu's least width, and its views', in points: what AppKit makes a table row with its
/// submenu arrow.
const WIDTH: f64 = draw::VALUE_AT + 107.0;
/// A submenu's width when it holds figures or wrapping text.
const SUB_WIDTH: f64 = 350.0;
/// Where a view's symbol is centered and its text field starts, to line up with the items'
/// symbols and titles.
const COLUMN: f64 = 24.5;
const TEXT: f64 = 40.0;
/// Where the text of a submenu's figures starts, and their drawings.
const FACT_TEXT: f64 = 14.0;
const FACT_GRAPHIC_AT: f64 = 126.0;
/// Where a command's detail column ends in a submenu, from where its title starts; and the
/// least width of a submenu that has one.
const DETAIL_AT: f64 = 220.0;
const DETAIL_MENU: f64 = 280.0;
/// The clear space at a view's right end.
const RIGHT: f64 = 16.0;
/// The NSStatusItem length that makes a square item.
const SQUARE: f64 = -2.0;

/// What the menu tells the main thread.
enum Event {
    /// The item with this tag was clicked.
    Clicked(isize),
    Opened,
    Closed,
}

/// An item's attributed title, and the same in the highlight's text color.
type Titles = (
    Retained<NSMenuItem>,
    Retained<NSAttributedString>,
    Retained<NSAttributedString>,
);

/// The menu's target and delegate's state.
struct TargetIvars {
    events: RefCell<Vec<Event>>,
    /// The titles of the items whose title has colors of its own, by item.
    titles: RefCell<HashMap<usize, Titles>>,
    /// The item highlighted now, if it has such a title.
    lit: RefCell<Option<Retained<NSMenuItem>>>,
    /// The timer that ticks.
    timer: Retained<NSTimer>,
    /// Brings the menu up to date just before it opens.
    freshen: RefCell<Option<Box<dyn Fn()>>>,
}

define_class!(
    /// The menu items' target (`clicked:`) and the menus' delegate: queues what happens for
    /// the next tick, and draws a highlighted item's colored title in the highlight's color.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "MmrcMenuTarget"]
    #[ivars = TargetIvars]
    struct Target;

    impl Target {
        #[unsafe(method(clicked:))]
        fn clicked(&self, sender: &NSMenuItem) {
            self.ivars()
                .events
                .borrow_mut()
                .push(Event::Clicked(sender.tag()));
            tick_in(&self.ivars().timer, 0.0, 0.0);
        }
    }

    unsafe impl NSObjectProtocol for Target {}

    unsafe impl NSMenuDelegate for Target {
        #[unsafe(method(menuNeedsUpdate:))]
        fn menu_needs_update(&self, menu: &NSMenu) {
            // SAFETY: asked of a menu AppKit hands its delegate, on the main thread.
            if unsafe { menu.supermenu() }.is_none()
                && let Some(f) = &*self.ivars().freshen.borrow()
            {
                f();
            }
        }

        #[unsafe(method(menuWillOpen:))]
        fn menu_will_open(&self, menu: &NSMenu) {
            // SAFETY: asked of a menu AppKit hands its delegate, on the main thread.
            if unsafe { menu.supermenu() }.is_none() {
                self.ivars().events.borrow_mut().push(Event::Opened);
                tick_in(&self.ivars().timer, 0.0, 0.0);
            }
        }

        #[unsafe(method(menuDidClose:))]
        fn menu_did_close(&self, menu: &NSMenu) {
            // SAFETY: asked of a menu AppKit hands its delegate, on the main thread.
            if unsafe { menu.supermenu() }.is_none() {
                self.ivars().events.borrow_mut().push(Event::Closed);
            }
        }

        #[unsafe(method(menu:willHighlightItem:))]
        fn menu_will_highlight(&self, _menu: &NSMenu, item: Option<&NSMenuItem>) {
            let titles = self.ivars().titles.borrow();
            if let Some(old) = self.ivars().lit.borrow_mut().take()
                && let Some((_, normal, _)) = titles.get(&(Retained::as_ptr(&old) as usize))
            {
                old.setAttributedTitle(Some(normal));
            }
            if let Some(item) = item
                && let Some((kept, _, lit)) = titles.get(&(item as *const NSMenuItem as usize))
            {
                item.setAttributedTitle(Some(lit));
                *self.ivars().lit.borrow_mut() = Some(kept.clone());
            }
        }
    }
);

/// Have `timer` fire next in `secs`, or up to `slack` later.
fn tick_in(timer: &NSTimer, secs: f64, slack: f64) {
    timer.setFireDate(&NSDate::dateWithTimeIntervalSinceNow(secs));
    timer.setTolerance(slack);
}

impl Target {
    fn new(mtm: MainThreadMarker, timer: Retained<NSTimer>) -> Retained<Target> {
        let this = Target::alloc(mtm).set_ivars(TargetIvars {
            events: RefCell::new(Vec::new()),
            titles: RefCell::new(HashMap::new()),
            lit: RefCell::new(None),
            timer,
            freshen: RefCell::new(None),
        });
        // SAFETY: NSObject's `init` on a freshly allocated object with its ivars set.
        unsafe { msg_send![super(this), init] }
    }

    fn take(&self) -> Vec<Event> {
        std::mem::take(&mut *self.ivars().events.borrow_mut())
    }

    /// Give `item` the attributed title `normal`, and `lit` while it is highlighted.
    fn set_title(
        &self,
        item: &NSMenuItem,
        normal: Retained<NSAttributedString>,
        lit: Retained<NSAttributedString>,
    ) {
        let lit_now = self
            .ivars()
            .lit
            .borrow()
            .as_ref()
            .is_some_and(|l| std::ptr::eq(&**l, item));
        item.setAttributedTitle(Some(if lit_now { &lit } else { &normal }));
        self.ivars().titles.borrow_mut().insert(
            item as *const NSMenuItem as usize,
            (item.retain(), normal, lit),
        );
    }

    /// Forget every item's titles: the menu is made anew.
    fn forget_titles(&self) {
        self.ivars().titles.borrow_mut().clear();
        *self.ivars().lit.borrow_mut() = None;
    }
}

/// Run the menu bar item until it is quit. `lock` ([`super::single_instance`]) is held
/// meanwhile.
pub(super) fn run(paths: Paths, lock: std::fs::File) -> anyhow::Result<i32> {
    let mtm = MainThreadMarker::new()
        .ok_or_else(|| anyhow::anyhow!("the menu bar item must run on the main thread"))?;
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
    #[cfg(feature = "test-hooks")]
    hooks::appearance(&app);

    let (snap_tx, snap_rx) = mpsc::sync_channel::<Snapshot>(1);
    let (wake_tx, wake_rx) = mpsc::channel::<()>();
    let open = Arc::new(AtomicBool::new(false));
    {
        let socket = paths.socket.clone();
        let open = open.clone();
        std::thread::Builder::new()
            .name("mmrc-menubar-poll".into())
            .spawn(move || poll(&socket, &snap_tx, &wake_rx, &open))?;
    }

    // The status item is made on the first tick with a snapshot, inside the app's run loop.
    let ui: Rc<RefCell<Option<Ui>>> = Rc::new(RefCell::new(None));
    let snap_rx = Rc::new(snap_rx);
    let block = block2::RcBlock::new(move |timer: NonNull<NSTimer>| {
        // SAFETY: the run loop hands the block its live timer.
        let timer = unsafe { timer.as_ref() };
        // Held: a tick runs a modal loop (an alert), in which this timer fires again.
        let Ok(mut slot) = ui.try_borrow_mut() else {
            return;
        };
        if slot.is_none() {
            // The status item shows once the first snapshot is in, so its first icon and
            // menu are the daemon's state and not a stand-in that changes at once.
            let Some(first) = snap_rx.try_iter().last() else {
                return;
            };
            let made = Ui::new(
                mtm,
                &paths,
                wake_tx.clone(),
                open.clone(),
                first,
                timer.retain(),
            );
            let (ui, snaps) = (Rc::downgrade(&ui), snap_rx.clone());
            *made.target.ivars().freshen.borrow_mut() = Some(Box::new(move || {
                // Held during a tick, which shows the newest itself.
                if let Some(ui) = ui.upgrade()
                    && let Ok(mut slot) = ui.try_borrow_mut()
                    && let Some(ui) = slot.as_mut()
                {
                    ui.freshen(&snaps);
                }
            }));
            *slot = Some(made);
        }
        #[cfg(feature = "test-hooks")]
        let mut pop = None;
        if let Some(ui) = slot.as_mut() {
            ui.tick(&snap_rx);
            if ui.busy() {
                tick_in(timer, TICK, 0.0);
            } else {
                tick_in(timer, IDLE_TICK, IDLE_SLACK);
            }
            #[cfg(feature = "test-hooks")]
            {
                pop = ui.pop_now();
            }
        }
        drop(slot);
        #[cfg(feature = "test-hooks")]
        if let Some((menu, status)) = pop {
            hooks::pop_up_later(mtm, menu, status);
        }
    });
    // SAFETY: the timer is added to the main run loop only, so its block runs on this
    // thread; common modes include the menu's event tracking, so it fires while the menu
    // is open.
    unsafe {
        let timer = NSTimer::timerWithTimeInterval_repeats_block(TICK, true, &block);
        NSRunLoop::mainRunLoop().addTimer_forMode(&timer, NSRunLoopCommonModes);
    }
    app.run();
    drop(lock);
    Ok(0)
}

/// The polling thread: a [`Snapshot`] sent now, then after [`OPEN_EVERY`] or [`CLOSED_EVERY`]
/// (as `open` says), or at once when woken; until the main thread is gone. It waits while the
/// main thread takes none (a question open for hours leaves no pile of them). Each snapshot's
/// new alerts are claimed and shown.
fn poll(
    socket: &Path,
    tx: &mpsc::SyncSender<Snapshot>,
    wake: &mpsc::Receiver<()>,
    open: &AtomicBool,
) {
    let mut seen = None;
    let mut steady = super::Steady::default();
    loop {
        let (s, late) = steady.settle(super::snapshot(socket, super::FETCH_TIMEOUT));
        for (title, body) in super::claim_alerts(socket, &s, &mut seen) {
            if let Err(e) = crate::sys::notify(&title, &body) {
                eprintln!("mmrc menubar: notification: {e}");
            }
        }
        if tx.send(s).is_err() {
            return;
        }
        let every = if open.load(Ordering::Relaxed) || late {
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

/// The template image of `glyph`: [`icon::rgba`] at 2x, 18 points square.
fn glyph_image(glyph: Glyph) -> Option<Retained<NSImage>> {
    let px = icon::SIZE as isize;
    let pixels = icon::rgba(glyph);
    // SAFETY: no planes given, so the rep allocates its own buffer of `px * px` RGBA pixels
    // (8 bits a sample, 4 samples, `px * 4` bytes a row), which is filled below.
    let rep = unsafe {
        NSBitmapImageRep::initWithBitmapDataPlanes_pixelsWide_pixelsHigh_bitsPerSample_samplesPerPixel_hasAlpha_isPlanar_colorSpaceName_bytesPerRow_bitsPerPixel(
            NSBitmapImageRep::alloc(),
            std::ptr::null_mut(),
            px,
            px,
            8,
            4,
            true,
            false,
            NSDeviceRGBColorSpace,
            px * 4,
            32,
        )
    }?;
    let data = rep.bitmapData();
    if data.is_null() {
        return None;
    }
    // SAFETY: `data` is the rep's buffer of exactly `pixels.len()` bytes (above).
    unsafe { std::ptr::copy_nonoverlapping(pixels.as_ptr(), data, pixels.len()) };
    let points = NSSize::new(icon::SIZE as f64 / 2.0, icon::SIZE as f64 / 2.0);
    rep.setSize(points);
    let image = NSImage::initWithSize(NSImage::alloc(), points);
    image.addRepresentation(&rep);
    image.setTemplate(true);
    Some(image)
}

/// A view frame `w` by `h` at `x` and `top` (from the top) in a parent `parent_h` high.
fn rect(x: f64, top: f64, w: f64, h: f64, parent_h: f64) -> NSRect {
    NSRect::new(NSPoint::new(x, parent_h - top - h), NSSize::new(w, h))
}

/// A one-line label in `font`.
fn label(mtm: MainThreadMarker, font: &NSFont) -> Retained<NSTextField> {
    let l = NSTextField::labelWithString(&ns(""), mtm);
    l.setFont(Some(font));
    l.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);
    l.setMaximumNumberOfLines(1);
    l
}

/// A label that wraps, `width` wide, holding `text`: it and its height.
fn wrapping(
    mtm: MainThreadMarker,
    font: &NSFont,
    text: &str,
    width: f64,
) -> (Retained<NSTextField>, f64) {
    let l = NSTextField::wrappingLabelWithString(&ns(text), mtm);
    l.setFont(Some(font));
    l.setPreferredMaxLayoutWidth(width);
    l.setMaximumNumberOfLines(4);
    let h = l.sizeThatFits(NSSize::new(width, 1000.0)).height.ceil();
    (l, h)
}

/// A row drawn with views, and the parts that change.
struct Row {
    root: Retained<NSView>,
    symbol: Option<Retained<NSImageView>>,
    title: Option<Retained<NSTextField>>,
    detail: Option<Retained<NSTextField>>,
    /// A figure's drawing.
    graphic: Option<Retained<NSImageView>>,
}

impl Row {
    fn new(mtm: MainThreadMarker, w: f64, h: f64) -> Row {
        let root = NSView::initWithFrame(NSView::alloc(mtm), rect(0.0, 0.0, w, h, h));
        root.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable);
        Row {
            root,
            symbol: None,
            title: None,
            detail: None,
            graphic: None,
        }
    }

    /// Make the row one accessibility element (static text, its label set in [`update`]), its
    /// parts none.
    fn seal(&self) {
        self.root.setAccessibilityElement(true);
        // SAFETY: an accessibility role constant AppKit exports.
        self.root
            .setAccessibilityRole(Some(unsafe { NSAccessibilityStaticTextRole }));
        for v in self.root.subviews().iter() {
            v.setAccessibilityElement(false);
        }
    }

    fn height(&self) -> f64 {
        self.root.frame().size.height
    }

    /// Add the symbol, `size` points, centered at `mid` points from the top.
    fn add_symbol(&mut self, mtm: MainThreadMarker, size: f64, mid: f64) {
        let v = NSImageView::initWithFrame(
            NSImageView::alloc(mtm),
            rect(
                COLUMN - size / 2.0,
                mid - size / 2.0,
                size,
                size,
                self.height(),
            ),
        );
        v.setImageScaling(NSImageScaling::ScaleProportionallyUpOrDown);
        v.setAutoresizingMask(NSAutoresizingMaskOptions::ViewMinYMargin);
        self.root.addSubview(&v);
        self.symbol = Some(v);
    }

    /// Add a text field at `x`, `top`, `w` wide (to the right edge: stretching), `h` high.
    fn add_text(&mut self, field: &NSTextField, x: f64, top: f64, w: f64, h: f64) {
        field.setFrame(rect(x, top, w, h, self.height()));
        field.setAutoresizingMask(
            NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewMinYMargin,
        );
        self.root.addSubview(field);
    }

    /// Show this symbol.
    fn set_symbol(&self, (image, color): draw::Symbol) {
        if let Some(v) = &self.symbol {
            v.setImage(image.as_deref());
            v.setContentTintColor(color.as_deref());
        }
    }

    fn set(field: &Option<Retained<NSTextField>>, text: &str) {
        if let Some(f) = field
            && f.stringValue().to_string() != text
        {
            f.setStringValue(&ns(text));
        }
    }
}

/// An entry of the menu: its item, its row if drawn with views, its submenu and the
/// submenu's entries.
struct Entry {
    item: Retained<NSMenuItem>,
    row: Option<Row>,
    sub: Option<(Retained<NSMenu>, Vec<Entry>)>,
    /// In the main menu, not in a submenu.
    main: bool,
}

/// A new menu, its items enabled as set.
fn new_menu(mtm: MainThreadMarker) -> Retained<NSMenu> {
    let menu = NSMenu::new(mtm);
    menu.setAutoenablesItems(false);
    menu
}

/// The status item, its menu, and what they show now.
struct Ui {
    mtm: MainThreadMarker,
    /// The status item; none in a test-hooks build that only pops its menu up.
    status: Option<Retained<NSStatusItem>>,
    menu: Retained<NSMenu>,
    target: Retained<Target>,
    entries: Vec<Entry>,
    shown: Option<Content>,
    glyph: Option<Glyph>,
    tooltip: String,
    snapshot: Option<Snapshot>,
    notice: Option<(String, bool, Instant)>,
    socket: PathBuf,
    /// `<state dir>/menubar`: the Terminal scripts.
    dir: PathBuf,
    /// Wakes the polling thread.
    wake: mpsc::Sender<()>,
    /// The menu is open (read by the polling thread).
    open: Arc<AtomicBool>,
    /// What came of commands run in the background: their text, and whether they went well.
    done_tx: mpsc::Sender<(String, bool)>,
    done_rx: mpsc::Receiver<(String, bool)>,
    /// How many commands run in the background.
    running: usize,
    #[cfg(feature = "test-hooks")]
    popped: bool,
    /// When the first snapshot was shown.
    #[cfg(feature = "test-hooks")]
    first: Option<Instant>,
}

impl Ui {
    fn new(
        mtm: MainThreadMarker,
        paths: &Paths,
        wake: mpsc::Sender<()>,
        open: Arc<AtomicBool>,
        first: Snapshot,
        timer: Retained<NSTimer>,
    ) -> Ui {
        #[cfg(feature = "test-hooks")]
        let item = std::env::var_os("MMRC_TEST_MENUBAR_POPUP").is_none();
        #[cfg(not(feature = "test-hooks"))]
        let item = true;
        let status = item.then(|| NSStatusBar::systemStatusBar().statusItemWithLength(SQUARE));
        let menu = new_menu(mtm);
        menu.setMinimumWidth(WIDTH);
        let target = Target::new(mtm, timer);
        let (done_tx, done_rx) = mpsc::channel();
        menu.setDelegate(Some(ProtocolObject::from_ref(&*target)));
        if let Some(s) = &status {
            s.setMenu(Some(&menu));
        }
        let mut ui = Ui {
            mtm,
            status,
            menu,
            target,
            entries: Vec::new(),
            shown: None,
            glyph: None,
            tooltip: String::new(),
            snapshot: None,
            notice: None,
            socket: paths.socket.clone(),
            dir: paths.dir.join(service::MENUBAR_DIR),
            wake,
            open,
            done_tx,
            done_rx,
            running: 0,
            #[cfg(feature = "test-hooks")]
            popped: false,
            #[cfg(feature = "test-hooks")]
            first: None,
        };
        let c = model::content(&first, &ui.local());
        ui.snapshot = Some(first);
        ui.render(&c);
        ui.render_menu(&c);
        ui
    }

    fn local(&self) -> Local {
        // A test-hooks build may be told a service runs (`MMRC_TEST_MENUBAR_SERVICE=1`).
        #[cfg(feature = "test-hooks")]
        let told = std::env::var_os("MMRC_TEST_MENUBAR_SERVICE").is_some_and(|v| v == "1");
        #[cfg(not(feature = "test-hooks"))]
        let told = false;
        Local {
            login: service::menubar_login(),
            service: told || service::serves(&self.socket),
            version: env!("CARGO_PKG_VERSION").into(),
            notice: self.notice.as_ref().map(|(t, ok, _)| (t.clone(), *ok)),
            home: Some(crate::fsutil::home_dir()),
        }
    }

    /// Whether something is to be shown soon: the menu is open, or a command runs.
    fn busy(&self) -> bool {
        self.open.load(Ordering::Relaxed) || self.running > 0
    }

    /// Take the newest snapshot, the results of commands, the menu's events; show what
    /// changed.
    fn tick(&mut self, snaps: &mpsc::Receiver<Snapshot>) {
        let mut changed = false;
        if let Some(s) = snaps.try_iter().last() {
            self.snapshot = Some(s);
            changed = true;
        }
        while let Ok((text, ok)) = self.done_rx.try_recv() {
            self.notice = Some((text, ok, Instant::now()));
            self.running = self.running.saturating_sub(1);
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
        for e in self.target.take() {
            match e {
                Event::Opened => {
                    self.open.store(true, Ordering::Relaxed);
                    let _ = self.wake.send(());
                }
                Event::Closed => {
                    self.open.store(false, Ordering::Relaxed);
                    changed = true;
                }
                Event::Clicked(tag) => {
                    self.clicked(tag);
                    changed = true;
                }
            }
        }
        if changed && let Some(s) = &self.snapshot {
            let c = model::content(s, &self.local());
            self.render(&c);
        }
    }

    /// Bring the menu up to date just before it opens: with the newest snapshot, asked for now,
    /// if it comes within [`FRESH_WAIT`].
    fn freshen(&mut self, snaps: &mpsc::Receiver<Snapshot>) {
        if self.open.load(Ordering::Relaxed) {
            return;
        }
        let last = snaps.try_iter().last();
        let _ = self.wake.send(());
        if let Some(s) = snaps.recv_timeout(FRESH_WAIT).ok().or(last) {
            self.snapshot = Some(s);
        }
        if let Some(s) = &self.snapshot {
            let c = model::content(s, &self.local());
            self.render(&c);
            self.render_menu(&c);
        }
    }

    /// The menu and status item to pop open for a screenshot, once the first snapshot is
    /// shown.
    #[cfg(feature = "test-hooks")]
    /// First, `MMRC_TEST_MENUBAR_CLICK=<title>` clicks the command of that title (in the
    /// menu or a submenu, as a click does); the menu pops open `MMRC_TEST_MENUBAR_POPUP_AFTER`
    /// ms later. `MMRC_TEST_MENUBAR_SUBMENU=<title>` pops the submenu whose title starts so
    /// instead.
    fn pop_now(&mut self) -> Option<(Retained<NSMenu>, Option<Retained<NSStatusItem>>)> {
        if self.snapshot.is_none() || self.popped {
            return None;
        }
        let first = match self.first {
            Some(t) => t,
            None => {
                if let Ok(title) = std::env::var("MMRC_TEST_MENUBAR_CLICK") {
                    let at = self.shown.as_ref().and_then(|c| {
                        c.flat()
                            .iter()
                            .position(|i| matches!(i, Item::Command(cmd) if cmd.title == title))
                    });
                    match at {
                        Some(i) => self.clicked(i as isize),
                        None => eprintln!("mmrc menubar: no item {title:?} to click"),
                    }
                }
                *self.first.insert(Instant::now())
            }
        };
        let after = std::env::var("MMRC_TEST_MENUBAR_POPUP_AFTER")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        if first.elapsed() < Duration::from_millis(after) {
            return None;
        }
        self.popped = true;
        let menu = match std::env::var("MMRC_TEST_MENUBAR_SUBMENU") {
            Ok(title) => match hooks::find_sub(&self.entries, &title) {
                Some(m) => m,
                None => {
                    eprintln!("mmrc menubar: no submenu {title:?}");
                    return None;
                }
            },
            Err(_) => self.menu.clone(),
        };
        Some((menu, self.status.clone()))
    }

    /// Show the icon of `c`, if it changed, and while the menu is open its new figures: its
    /// entries stay as they are then ([`Content::while_open`]). A closed menu is left as it is:
    /// it is brought up to date as it opens ([`Ui::freshen`]).
    fn render(&mut self, c: &Content) {
        if let Some(button) = self.status.as_ref().and_then(|s| s.button(self.mtm)) {
            if self.glyph != Some(c.glyph) {
                button.setImage(glyph_image(c.glyph).as_deref());
                self.glyph = Some(c.glyph);
            }
            if self.tooltip != c.tooltip {
                button.setToolTip(Some(&ns(&c.tooltip)));
                button.setAccessibilityLabel(Some(&ns(&c.tooltip)));
                self.tooltip.clone_from(&c.tooltip);
            }
        }
        if self.open.load(Ordering::Relaxed)
            && let Some(shown) = &self.shown
        {
            let c = c.while_open(shown);
            self.render_menu(&c);
        }
    }

    /// Show the menu of `c`: its entries in place if they keep their shape, else new ones.
    fn render_menu(&mut self, c: &Content) {
        if self.shown.as_ref() == Some(c) {
            return;
        }
        match self.shown.as_ref().filter(|s| s.same_shape(c)) {
            Some(shown) => update_all(&self.target, &self.entries, &c.items, &shown.items, &mut 0),
            None => {
                self.menu.removeAllItems();
                self.target.forget_titles();
                self.entries = self.entries_of(&c.items, &mut 0, true);
                for e in &self.entries {
                    self.menu.addItem(&e.item);
                }
            }
        }
        self.shown = Some(c.clone());
    }

    /// New entries for `items`, tagged from `*tag` depth first, in the menu (`main`) or a
    /// submenu.
    fn entries_of(&self, items: &[Item], tag: &mut usize, main: bool) -> Vec<Entry> {
        items
            .iter()
            .map(|item| {
                let here = *tag;
                *tag += 1;
                self.entry(item, here, tag, main)
            })
            .collect()
    }

    /// A new entry for `item`, tagged `here`; a submenu's items tagged from `*tag`.
    fn entry(&self, item: &Item, here: usize, tag: &mut usize, main: bool) -> Entry {
        let mtm = self.mtm;
        let plain = |title: &str| {
            let i = NSMenuItem::new(mtm);
            i.setTitle(&ns(title));
            i
        };
        let bare = |item: Retained<NSMenuItem>| Entry {
            item,
            row: None,
            sub: None,
            main,
        };
        let e = match item {
            Item::Separator => bare(NSMenuItem::separatorItem(mtm)),
            Item::Info(t) => {
                let i = plain(t);
                i.setEnabled(false);
                bare(i)
            }
            Item::Section(t) => {
                // SAFETY: `respondsToSelector:` asks whether this AppKit has the method (macOS 14).
                let headers: bool = unsafe {
                    msg_send![objc2::class!(NSMenuItem), respondsToSelector: sel!(sectionHeaderWithTitle:)]
                };
                if headers {
                    bare(NSMenuItem::sectionHeaderWithTitle(&ns(t), mtm))
                } else {
                    let i = plain(t);
                    i.setEnabled(false);
                    bare(i)
                }
            }
            Item::Command(cmd) => {
                let i = plain(&cmd.title);
                // SAFETY: the target outlives the menu (both are the Ui's), and `clicked:`
                // takes the sending item.
                unsafe {
                    i.setTarget(Some(&*(Retained::as_ptr(&self.target) as *const AnyObject)));
                    i.setAction(Some(sel!(clicked:)));
                }
                if let Some(k) = cmd.key {
                    i.setKeyEquivalent(&ns(&k.to_string()));
                }
                bare(i)
            }
            Item::Submenu(s) => {
                let i = plain(&s.title);
                let menu = new_menu(mtm);
                menu.setDelegate(Some(ProtocolObject::from_ref(&*self.target)));
                let any = |f: fn(&Item) -> bool| s.items.iter().any(f);
                if any(|x| matches!(x, Item::Message { .. } | Item::Fact { .. })) {
                    menu.setMinimumWidth(SUB_WIDTH);
                } else if any(|x| match x {
                    Item::Command(c) => c.detail.is_some(),
                    Item::Submenu(s) => s.detail.is_some(),
                    _ => false,
                }) {
                    menu.setMinimumWidth(DETAIL_MENU);
                }
                let children = self.entries_of(&s.items, tag, false);
                for c in &children {
                    menu.addItem(&c.item);
                }
                i.setSubmenu(Some(&menu));
                Entry {
                    item: i,
                    row: None,
                    sub: Some((menu, children)),
                    main,
                }
            }
            _ => {
                let row = self.row(item, if main { WIDTH } else { SUB_WIDTH });
                row.seal();
                let i = NSMenuItem::new(mtm);
                i.setView(Some(&row.root));
                Entry {
                    item: i,
                    row: Some(row),
                    sub: None,
                    main,
                }
            }
        };
        update(&self.target, &e, item, None, here);
        e
    }

    /// The views of a row for `item` (a header, notice, message or figure) in a menu `width`
    /// wide.
    fn row(&self, item: &Item, width: f64) -> Row {
        let mtm = self.mtm;
        let text_w = width - TEXT - RIGHT;
        match item {
            Item::Header { .. } => {
                let mut r = Row::new(mtm, width, 42.0);
                r.add_symbol(mtm, 24.0, 21.0);
                // SAFETY: a font weight constant AppKit exports.
                let bold = unsafe { NSFontWeightSemibold };
                let t = label(mtm, &NSFont::systemFontOfSize_weight(13.0, bold));
                r.add_text(&t, TEXT, 4.0, text_w, 17.0);
                let d = label(mtm, &figure_font());
                d.setTextColor(Some(&NSColor::secondaryLabelColor()));
                r.add_text(&d, TEXT, 21.0, text_w, 15.0);
                r.title = Some(t);
                r.detail = Some(d);
                r
            }
            Item::Fact {
                label: name,
                graphic,
                ..
            } => {
                let h = 20.0;
                let mut r = Row::new(mtm, width, h);
                let mut from = FACT_GRAPHIC_AT;
                if graphic.is_some() {
                    let at = rect(from, (h - GRAPHIC_H) / 2.0, GRAPHIC_W, GRAPHIC_H, h);
                    let v = NSImageView::initWithFrame(NSImageView::alloc(mtm), at);
                    v.setImageScaling(NSImageScaling::ScaleNone);
                    r.root.addSubview(&v);
                    r.graphic = Some(v);
                    from += GRAPHIC_W + draw::COLUMN_GAP;
                }
                let l = label(mtm, &figure_font());
                l.setTextColor(Some(&NSColor::secondaryLabelColor()));
                let v = label(mtm, &figure_font());
                v.setAlignment(NSTextAlignment::Right);
                l.setStringValue(&ns(name));
                let room = match graphic {
                    Some(_) => FACT_GRAPHIC_AT,
                    // As long as it is: the value starts after it.
                    None => FACT_TEXT + l.sizeThatFits(NSSize::new(width, h)).width.ceil(),
                };
                l.setFrame(rect(FACT_TEXT, 2.5, room - FACT_TEXT, 15.0, h));
                r.root.addSubview(&l);
                if graphic.is_none() {
                    from = room + draw::COLUMN_GAP;
                }
                r.add_text(&v, from, 2.5, width - RIGHT - from, 15.0);
                r.title = Some(l);
                r.detail = Some(v);
                r
            }
            Item::Message { text, hint, .. } => text_row(mtm, text, hint.as_deref(), width),
            Item::Notice { text, .. } => text_row(mtm, text, None, width),
            _ => text_row(mtm, "", None, width),
        }
    }

    /// Carry out the command of the item tagged `tag` (its place in [`Content::flat`]).
    fn clicked(&mut self, tag: isize) {
        let Some(Item::Command(cmd)) = self
            .shown
            .as_ref()
            .and_then(|c| c.flat().get(tag as usize).map(|i| (*i).clone()))
        else {
            return;
        };
        if !cmd.enabled || cmd.command.is_none() {
            return;
        }
        match &cmd.command {
            Command::Quit => std::process::exit(0),
            Command::Login(on) => {
                if let Err(e) = service::set_menubar_login(*on, false) {
                    self.notice = Some((format!("Open at Login: {e:#}"), false, Instant::now()));
                }
            }
            Command::Terminal { program, args } => self.in_terminal(*program, args),
            Command::Open(path) if !path.exists() => {
                self.notice = Some((super::no_config(path), true, Instant::now()));
            }
            Command::Open(path) => open_text(path),
            Command::Upgrade { machines, to } => {
                if confirm_upgrade(self.mtm, machines, to) {
                    self.in_background(cmd.command.clone());
                }
            }
            Command::Act { .. }
            | Command::Restart
            | Command::Place(_)
            | Command::Network { .. }
            | Command::Ack => self.in_background(cmd.command.clone()),
        }
    }

    /// Run daemon command `command` on a thread of its own: the notice says it is under way,
    /// then what came of it.
    fn in_background(&mut self, command: Command) {
        if let Some(t) = command.doing() {
            self.notice = Some((t, true, Instant::now()));
        }
        let tx = self.done_tx.clone();
        let socket = self.socket.clone();
        let started = std::thread::Builder::new()
            .name("mmrc-menubar-act".into())
            .spawn(move || {
                let r = super::perform(&socket, &command);
                let _ = match r {
                    Ok(t) => tx.send((sentence(&command.done(&t)), true)),
                    Err(e) => tx.send((sentence(&e), false)),
                };
            });
        self.running += usize::from(started.is_ok());
    }

    /// `program args` in a new Terminal window.
    fn in_terminal(&mut self, program: model::Program, args: &[String]) {
        let exe = match program {
            model::Program::Mmrc => service::program(),
            model::Program::Cargo => Ok(PathBuf::from("cargo")),
        };
        let name = super::script_name(args);
        let script = exe.and_then(|exe| {
            super::terminal_script(&self.dir, &name, &exe, args, &|k| std::env::var_os(k))
        });
        match script {
            Ok(s) => open_with(&["-a", "Terminal"], &s),
            Err(e) => {
                self.notice = Some((
                    format!("Could not open Terminal: {e}"),
                    false,
                    Instant::now(),
                ))
            }
        }
    }
}

/// A row of a symbol and wrapping text, with an optional hint under it in secondary text, in
/// a menu `width` wide.
fn text_row(mtm: MainThreadMarker, text: &str, hint: Option<&str>, width: f64) -> Row {
    let text_w = width - TEXT - RIGHT;
    let (t, th) = wrapping(mtm, &menu_font(), text, text_w);
    let hint = hint.map(|h| {
        let (d, dh) = wrapping(mtm, &small_font(), h, text_w);
        d.setTextColor(Some(&NSColor::secondaryLabelColor()));
        (d, dh)
    });
    let pad = 3.0;
    let h = pad + th + hint.as_ref().map_or(0.0, |(_, dh)| 2.0 + dh) + pad;
    let mut r = Row::new(mtm, width, h);
    r.add_symbol(mtm, 14.0, pad + 8.5);
    r.add_text(&t, TEXT, pad, text_w, th);
    r.title = Some(t);
    if let Some((d, dh)) = hint {
        r.add_text(&d, TEXT, pad + th + 2.0, text_w, dh);
        r.detail = Some(d);
    }
    r
}

/// Show `items` in `entries`, of the same shapes, tagged from `*tag` depth first; `old` is
/// what they show now, item for item.
fn update_all(target: &Target, entries: &[Entry], items: &[Item], old: &[Item], tag: &mut usize) {
    for ((e, item), was) in entries.iter().zip(items).zip(old) {
        let here = *tag;
        *tag += 1;
        update(target, e, item, Some(was), here);
        if let (Some((_, children)), Item::Submenu(s), Item::Submenu(w)) = (&e.sub, item, was) {
            update_all(target, children, &s.items, &w.items, tag);
        }
    }
}

/// Whether a part `part` reads of an item differs between `old` (none: a new entry) and `new`.
fn differs<T: PartialEq, F: Fn(&Item) -> Option<T>>(
    old: Option<&Item>,
    new: &Item,
    part: F,
) -> bool {
    old.is_none_or(|o| part(o) != part(new))
}

/// Have the image of `i` always show: macOS 27 hides menu items' images unless asked, and the
/// table's say what a row is about and what is wrong.
fn show_image(i: &NSMenuItem) {
    const VISIBLE: isize = 1;
    // SAFETY: `respondsToSelector:` asks whether this AppKit has the property (macOS 27), an
    // NSInteger.
    unsafe {
        let has: bool = msg_send![i, respondsToSelector: sel!(setPreferredImageVisibility:)];
        if has {
            let () = msg_send![i, setPreferredImageVisibility: VISIBLE];
        }
    }
}

/// `on` as a menu item's state.
fn state(on: bool) -> isize {
    if on {
        NSControlStateValueOn
    } else {
        NSControlStateValueOff
    }
}

/// Show `item` in `entry`, tagged `tag`, where it showed `old` (none: a new entry); `target`
/// keeps the titles drawn with colors of their own. Only the parts that changed are set:
/// setting a title, image or tooltip again makes AppKit lay an open menu out again.
fn update(target: &Target, entry: &Entry, item: &Item, old: Option<&Item>, tag: usize) {
    let i = &entry.item;
    if i.tag() != tag as isize {
        i.setTag(tag as isize);
    }
    if old == Some(item) {
        return;
    }
    let title_is = |t: &str| {
        if i.title().to_string() != t {
            i.setTitle(&ns(t));
        }
    };
    // A drawn title hides the plain one, which typing a name in the menu looks through.
    let detailed = |title: &str, detail: &str, at: f64| {
        title_is(title);
        let made = |lit| detail_title(title, detail, at, lit);
        target.set_title(i, made(false), made(true));
    };
    let marked = |m: Option<Mark>| {
        i.setImage(m.map(|m| boxed(mark_symbol(m))).as_deref());
        if m.is_some() {
            show_image(i);
        }
    };
    match (item, &entry.row) {
        (Item::Command(cmd), _) => {
            let part = |f: fn(&model::Cmd) -> String| {
                differs(old, item, |x: &Item| match x {
                    Item::Command(c) => Some(f(c)),
                    _ => None,
                })
            };
            if part(|c| format!("{:?} {}", c.detail, c.title)) {
                match &cmd.detail {
                    Some(d) => detailed(&cmd.title, d, DETAIL_AT),
                    None => title_is(&cmd.title),
                }
            }
            if part(|c| format!("{:?}", c.mark)) {
                marked(cmd.mark);
            }
            if part(|c| c.enabled.to_string()) {
                i.setEnabled(cmd.enabled);
            }
            if let Some(on) = cmd.checked
                && part(|c| format!("{:?}", c.checked))
            {
                i.setState(state(on));
            }
            if part(|c| format!("{:?}", c.tooltip)) {
                i.setToolTip(cmd.tooltip.as_deref().map(ns).as_deref());
            }
            if let Some(l) = &cmd.label
                && part(|c| format!("{:?}", c.label))
            {
                i.setAccessibilityLabel(Some(&ns(l)));
            }
        }
        (Item::Info(t), _) | (Item::Section(t), _) => title_is(t),
        (Item::Submenu(s), _) => {
            let part = |f: fn(&model::Sub) -> String| {
                differs(old, item, |x: &Item| match x {
                    Item::Submenu(s) => Some(f(s)),
                    _ => None,
                })
            };
            if part(|s| format!("{} {:?} {:?}", s.title, s.detail, s.row)) {
                match (&s.row, &s.detail) {
                    (Some(r), _) => {
                        title_is(&s.title);
                        let made = |lit| draw::row_title(&s.title, r, lit);
                        target.set_title(i, made(false), made(true));
                    }
                    // In the main menu, where the table's figures end.
                    (None, Some(d)) if entry.main => detailed(&s.title, d, draw::VALUE_AT),
                    (None, Some(d)) => detailed(&s.title, d, DETAIL_AT),
                    (None, None) => title_is(&s.title),
                }
            }
            if part(|s| format!("{:?}", s.mark)) {
                marked(s.mark);
            }
            if part(|s| s.enabled.to_string()) {
                i.setEnabled(s.enabled);
            }
            if let Some(on) = s.checked
                && part(|s| format!("{:?}", s.checked))
            {
                i.setState(state(on));
            }
            if part(|s| format!("{:?}", s.tooltip)) {
                i.setToolTip(s.tooltip.as_deref().map(ns).as_deref());
            }
            if let Some(l) = &s.label
                && part(|s| format!("{:?}", s.label))
            {
                i.setAccessibilityLabel(Some(&ns(l)));
            }
        }
        (
            Item::Header {
                health,
                title,
                detail,
                tooltip,
            },
            Some(r),
        ) => {
            let header = |f: fn(&Health, &Option<String>) -> String| {
                differs(old, item, |x: &Item| match x {
                    Item::Header {
                        health, tooltip, ..
                    } => Some(f(health, tooltip)),
                    _ => None,
                })
            };
            if header(|h, _| format!("{h:?}")) {
                r.set_symbol(health_symbol(*health));
            }
            Row::set(&r.title, title);
            Row::set(&r.detail, detail);
            if header(|_, t| format!("{t:?}")) {
                r.root.setToolTip(tooltip.as_deref().map(ns).as_deref());
            }
            let mut words = vec![sentence(&health.word()), title.clone()];
            words.extend(Some(detail.clone()).filter(|d| !d.is_empty()));
            words.extend(tooltip.clone());
            r.root.setAccessibilityLabel(Some(&ns(&words.join(". "))));
        }
        (
            Item::Fact {
                label,
                graphic,
                value,
            },
            Some(r),
        ) => {
            Row::set(&r.title, label);
            Row::set(&r.detail, value);
            if let (Some(v), Some(g)) = (&r.graphic, graphic)
                && differs(old, item, |x: &Item| match x {
                    Item::Fact { graphic, .. } => graphic.clone(),
                    _ => None,
                })
            {
                v.setImage(Some(&graphic_image(g, false, None)));
            }
            // Whole, where the column cuts it.
            r.root.setToolTip(Some(&ns(value)));
            r.root
                .setAccessibilityLabel(Some(&ns(&format!("{label}: {value}"))));
        }
        (Item::Message { tone, .. }, Some(r)) => {
            r.set_symbol(mark_symbol(match tone {
                Tone::Warn => Mark::Warn,
                Tone::Info => Mark::Info,
                Tone::Upgrade => Mark::Upgrade,
                Tone::Waiting => Mark::Waiting,
            }));
            r.root
                .setAccessibilityLabel(Some(&ns(&item.lines().join(". "))));
        }
        (Item::Notice { text, ok }, Some(r)) => {
            r.set_symbol(if *ok {
                (
                    symbol("checkmark.circle", "checkmark.circle", "done"),
                    Some(NSColor::systemGreenColor()),
                )
            } else {
                (
                    symbol("xmark.circle", "xmark.circle", "failed"),
                    Some(NSColor::systemRedColor()),
                )
            });
            Row::set(&r.title, text);
            r.root.setAccessibilityLabel(Some(&ns(text)));
        }
        _ => {}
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

/// Ask before upgrading `machines` to `to`: whether to go ahead.
fn confirm_upgrade(mtm: MainThreadMarker, machines: &[String], to: &str) -> bool {
    let app = NSApplication::sharedApplication(mtm);
    #[allow(deprecated)]
    app.activateIgnoringOtherApps(true);
    let alert = NSAlert::new(mtm);
    let (question, detail) = model::upgrade_question(machines, to);
    alert.setMessageText(&ns(&question));
    alert.setInformativeText(&ns(&detail));
    alert.addButtonWithTitle(&ns("Upgrade"));
    alert.addButtonWithTitle(&ns("Cancel"));
    alert.runModal() == NSAlertFirstButtonReturn
}

/// `open <args> <path>` on a thread of its own.
fn open_with(args: &[&str], path: &Path) {
    let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
    let path = path.to_path_buf();
    let _ = std::thread::Builder::new()
        .name("mmrc-menubar-open".into())
        .spawn(move || {
            let o = std::process::Command::new("/usr/bin/open")
                .args(&args)
                .arg(&path)
                .output();
            match o {
                Ok(o) if o.status.success() => {}
                Ok(o) => eprintln!(
                    "mmrc menubar: open {}: {}",
                    path.display(),
                    String::from_utf8_lossy(&o.stderr).trim()
                ),
                Err(e) => eprintln!("mmrc menubar: open: {e}"),
            }
        });
}

/// Open `path` in the default text editor.
fn open_text(path: &Path) {
    open_with(&["-t"], path);
}

/// What a test-hooks build does for screenshots: an appearance of its own, and the menu
/// popped open on the display named `Backstage`.
#[cfg(feature = "test-hooks")]
mod hooks {
    use super::*;
    use objc2_app_kit::{
        NSAppearance, NSAppearanceNameAqua, NSAppearanceNameDarkAqua, NSBackingStoreType, NSScreen,
        NSWindow, NSWindowStyleMask,
    };

    /// `MMRC_TEST_MENUBAR_APPEARANCE=light|dark`: the app's appearance.
    pub fn appearance(app: &NSApplication) {
        // SAFETY: appearance name constants AppKit exports.
        let name = match std::env::var("MMRC_TEST_MENUBAR_APPEARANCE").as_deref() {
            Ok("dark") => unsafe { NSAppearanceNameDarkAqua },
            Ok("light") => unsafe { NSAppearanceNameAqua },
            _ => return,
        };
        app.setAppearance(NSAppearance::appearanceNamed(name).as_deref());
    }

    /// [`pop_up`] from a timer of its own, so the ticks' timer keeps firing while the menu is
    /// open.
    pub fn pop_up_later(
        mtm: MainThreadMarker,
        menu: Retained<NSMenu>,
        status: Option<Retained<NSStatusItem>>,
    ) {
        let block =
            block2::RcBlock::new(move |_: NonNull<NSTimer>| pop_up(mtm, &menu, status.as_deref()));
        // SAFETY: added to the main run loop only, so the block runs on this thread.
        unsafe {
            let timer = NSTimer::timerWithTimeInterval_repeats_block(0.0, false, &block);
            NSRunLoop::mainRunLoop().addTimer_forMode(&timer, NSRunLoopCommonModes);
        }
    }

    /// The submenu among `entries` (then theirs) whose title starts with `title`.
    pub fn find_sub(entries: &[Entry], title: &str) -> Option<Retained<NSMenu>> {
        let subs = || entries.iter().filter_map(|e| Some((e, e.sub.as_ref()?)));
        subs()
            .find(|(e, _)| e.item.title().to_string().starts_with(title))
            .map(|(_, (menu, _))| menu.clone())
            .or_else(|| subs().find_map(|(_, (_, children))| find_sub(children, title)))
    }

    /// The size of [`backdrop`], in points: room for the menu and a submenu.
    const BACKDROP: NSSize = NSSize::new(1150.0, 900.0);

    /// A window at the top left of `screen` in a desktop's color for the appearance (light or
    /// dark), kept open, so the menu's translucent material has something behind it as on a
    /// desktop.
    fn backdrop(mtm: MainThreadMarker, screen: NSRect) {
        let frame = NSRect::new(
            NSPoint::new(
                screen.origin.x,
                screen.origin.y + screen.size.height - BACKDROP.height,
            ),
            BACKDROP,
        );
        let dark = matches!(
            std::env::var("MMRC_TEST_MENUBAR_APPEARANCE").as_deref(),
            Ok("dark")
        );
        let color = if dark {
            NSColor::colorWithSRGBRed_green_blue_alpha(0.11, 0.12, 0.15, 1.0)
        } else {
            NSColor::colorWithSRGBRed_green_blue_alpha(0.86, 0.89, 0.93, 1.0)
        };
        // SAFETY: a borderless window on the main thread; it is never closed, so it is never
        // released while AppKit uses it.
        let window = unsafe {
            let w = NSWindow::initWithContentRect_styleMask_backing_defer_screen(
                NSWindow::alloc(mtm),
                frame,
                NSWindowStyleMask::Borderless,
                NSBackingStoreType::Buffered,
                false,
                None,
            );
            w.setReleasedWhenClosed(false);
            w
        };
        window.setFrame_display(frame, true);
        window.setBackgroundColor(Some(&color));
        window.setIgnoresMouseEvents(true);
        window.orderFrontRegardless();
        std::mem::forget(window);
    }

    /// `MMRC_TEST_MENUBAR_POPUP=x,y`: pop `menu` open at that point (from the top left) of the
    /// display named `Backstage`; never on another display.
    pub fn pop_up(mtm: MainThreadMarker, menu: &NSMenu, status: Option<&NSStatusItem>) {
        let Ok(at) = std::env::var("MMRC_TEST_MENUBAR_POPUP") else {
            return;
        };
        let mut it = at
            .split(',')
            .map(|v| v.trim().parse::<f64>().unwrap_or(0.0));
        let (x, y) = (it.next().unwrap_or(0.0), it.next().unwrap_or(0.0));
        let screen = NSScreen::screens(mtm)
            .iter()
            .find(|s| s.localizedName().to_string().contains("Backstage"));
        let Some(screen) = screen else {
            eprintln!("mmrc menubar: no Backstage display: not popping the menu up");
            return;
        };
        let f = screen.frame();
        backdrop(mtm, f);
        let at = NSPoint::new(f.origin.x + x, f.origin.y + f.size.height - y);
        if let Some(s) = status {
            s.setMenu(None);
        }
        menu.popUpMenuPositioningItem_atLocation_inView(None, at, None);
        if let Some(s) = status {
            s.setMenu(Some(menu));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A new entry sets every part; an entry shown again sets only the parts that changed.
    #[test]
    fn only_changed_parts_are_set_again() {
        let header = |title: &str, health: Health| Item::Header {
            health,
            title: title.into(),
            detail: "Idle".into(),
            tooltip: None,
        };
        let health = |x: &Item| match x {
            Item::Header { health, .. } => Some(format!("{health:?}")),
            _ => None,
        };
        let a = header("All is well", Health::Healthy);
        let b = header("Building on node-s", Health::Healthy);
        let c = header("1 problem needs attention", Health::Problems(1));
        assert!(differs(None, &a, health));
        assert!(!differs(Some(&a), &b, health));
        assert!(differs(Some(&b), &c, health));
    }
}
