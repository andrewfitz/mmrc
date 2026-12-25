//! What the menu is drawn with (macOS): its fonts, its SF Symbols, the small drawings of its
//! rows ([`graphic_image`]) and its items' attributed titles. Every color is one of the
//! system's that follows the menu's appearance, and every drawing is made when shown, so it is
//! right in light and dark and sharp at any scale.

use super::model::{Graphic, Health, Mark, Row};
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, Bool};
use objc2::{AllocAnyThread, Message, msg_send};
use objc2_app_kit::{
    NSAttributedStringAttachmentConveniences, NSAttributedStringNSStringDrawing, NSBezierPath,
    NSColor, NSColorSpace, NSCompositingOperation, NSFont, NSFontAttributeName,
    NSFontWeightRegular, NSForegroundColorAttributeName, NSImage, NSImageSymbolConfiguration,
    NSImageSymbolScale, NSMutableParagraphStyle, NSParagraphStyleAttributeName,
    NSRectFillUsingOperation, NSTextAlignment, NSTextAttachment, NSTextTab,
};
use objc2_foundation::{
    NSArray, NSAttributedString, NSCopying, NSDictionary, NSMutableAttributedString, NSPoint,
    NSRect, NSSize, NSString,
};

/// The size of the canvas each symbol is drawn on, centered, so every title starts at one
/// place; and the symbols' point size.
const MARK_W: f64 = 20.0;
const MARK_H: f64 = 16.0;
const MARK_POINTS: f64 = 13.0;

/// The table's columns, from where an item's title starts: where the drawings start, and where
/// the figures end; and the least room between two columns.
const GRAPHIC_AT: f64 = 152.0;
pub const VALUE_AT: f64 = 316.0;
pub const COLUMN_GAP: f64 = 10.0;

/// The size of a drawing.
pub const GRAPHIC_W: f64 = 64.0;
pub const GRAPHIC_H: f64 = 14.0;

/// The height of a bar, and the clear space between its two parts.
const BAR_H: f64 = 6.0;
const BAR_GAP: f64 = 1.5;
/// The clear space between columns, where there is room for it.
const COLUMN_SPACE: f64 = 2.0;

pub fn ns(s: &str) -> Retained<NSString> {
    NSString::from_str(s)
}

/// Whether the user turned the accessibility setting `$name` of `NSWorkspace` on.
macro_rules! asked_for {
    ($name:ident) => {{
        // SAFETY: NSWorkspace's shared instance answers this setting (macOS 10.10).
        unsafe {
            let ws: *mut AnyObject = msg_send![objc2::class!(NSWorkspace), sharedWorkspace];
            !ws.is_null() && msg_send![ws, $name]
        }
    }};
}

/// Differentiate Without Color: things are told apart by more than color.
fn without_color() -> bool {
    asked_for!(accessibilityDisplayShouldDifferentiateWithoutColor)
}

/// Increase Contrast.
fn more_contrast() -> bool {
    asked_for!(accessibilityDisplayShouldIncreaseContrast)
}

/// The color of this machine's work: the accent color, or system blue when the accent is
/// Graphite (grey, which other machines' work is drawn in).
fn mine_color(accent: &NSColor) -> Retained<NSColor> {
    let grey = accent
        .colorUsingColorSpace(&NSColorSpace::sRGBColorSpace())
        .is_none_or(|c| c.saturationComponent() < 0.15);
    if grey {
        NSColor::systemBlueColor()
    } else {
        accent.copy()
    }
}

/// The colors of a drawing: this machine's part, the others' part, and what is empty.
struct Inks {
    mine: Retained<NSColor>,
    others: Retained<NSColor>,
    empty: Retained<NSColor>,
}

impl Inks {
    /// The accent color (`accent`, else the system's) and label colors; on the highlight
    /// (`lit`), shades of its text color.
    fn new(lit: bool, accent: Option<&NSColor>) -> Inks {
        if lit {
            let on = NSColor::selectedMenuItemTextColor();
            return Inks {
                others: on.colorWithAlphaComponent(0.6),
                empty: on.colorWithAlphaComponent(0.25),
                mine: on,
            };
        }
        let system = NSColor::controlAccentColor();
        Inks {
            mine: mine_color(accent.unwrap_or(&system)),
            others: NSColor::secondaryLabelColor(),
            empty: NSColor::quaternaryLabelColor(),
        }
    }
}

/// A `w` by `h` box at `x`, `y` with corners of radius `radius`, at most half its sides.
fn rounded(x: f64, y: f64, w: f64, h: f64, radius: f64) -> Retained<NSBezierPath> {
    let r = radius.min(w / 2.0).min(h / 2.0);
    NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(
        NSRect::new(NSPoint::new(x, y), NSSize::new(w, h)),
        r,
        r,
    )
}

/// Draw a bar of `mine` and `others` thousandths. Its two parts are told apart without color
/// too: by a gap between them, and with `outline` the others' part is one.
fn draw_meter(mine: u16, others: u16, inks: &Inks, outline: bool, border: bool) {
    let y = (GRAPHIC_H - BAR_H) / 2.0;
    let part = |n: u16| f64::from(n.min(1000)) / 1000.0 * GRAPHIC_W;
    inks.empty.setFill();
    rounded(0.0, y, GRAPHIC_W, BAR_H, BAR_H).fill();
    // The least a part shows as is a dot.
    let a = if mine > 0 { part(mine).max(BAR_H) } else { 0.0 };
    if others > 0 {
        let from = if a > 0.0 { a + BAR_GAP } else { 0.0 };
        let to = (part(mine) + part(others)).max(from + BAR_H).min(GRAPHIC_W);
        let from = from.min(to - BAR_H);
        if outline {
            inks.others.setStroke();
            rounded(from + 0.5, y + 0.5, to - from - 1.0, BAR_H - 1.0, BAR_H).stroke();
        } else {
            inks.others.setFill();
            rounded(from, y, to - from, BAR_H, BAR_H).fill();
        }
    }
    if a > 0.0 {
        inks.mine.setFill();
        rounded(0.0, y, a, BAR_H, BAR_H).fill();
    }
    if border {
        inks.others.setStroke();
        rounded(0.5, y + 0.5, GRAPHIC_W - 1.0, BAR_H - 1.0, BAR_H).stroke();
    }
}

/// Draw a column per value, each as high as its share of `top`; with `last`, the last one
/// stands out.
fn draw_columns(values: &[u64], top: u64, last: bool, inks: &Inks) {
    let n = values.len().max(1) as f64;
    let spaced = GRAPHIC_W / n > 2.0 * COLUMN_SPACE;
    let space = if spaced { COLUMN_SPACE } else { 0.0 };
    let w = (GRAPHIC_W + space) / n - space;
    for (i, v) in values.iter().enumerate() {
        let share = (*v as f64 / top.max(1) as f64).min(1.0);
        let h = (share * GRAPHIC_H).max(1.0);
        match (*v, last && i + 1 == values.len()) {
            (0, _) => inks.empty.setFill(),
            (_, true) => inks.mine.setFill(),
            (_, false) => inks.others.setFill(),
        }
        let radius = if spaced { 1.5 } else { 0.0 };
        rounded(i as f64 * (w + space), 0.0, w, h, radius).fill();
    }
}

/// `g` as an image, [`GRAPHIC_W`] by [`GRAPHIC_H`] points; `lit`: on the highlight; `accent`:
/// the accent color, if not the system's.
pub fn graphic_image(
    g: &Graphic,
    lit: bool,
    accent: Option<Retained<NSColor>>,
) -> Retained<NSImage> {
    let g = g.clone();
    let draw = block2::RcBlock::new(move |_: NSRect| -> Bool {
        let inks = Inks::new(lit, accent.as_deref());
        match &g {
            Graphic::Meter { mine, others } => {
                draw_meter(*mine, *others, &inks, without_color(), more_contrast());
            }
            Graphic::Columns { values, top, last } => draw_columns(values, *top, *last, &inks),
        }
        Bool::YES
    });
    let size = NSSize::new(GRAPHIC_W, GRAPHIC_H);
    NSImage::imageWithSize_flipped_drawingHandler(size, false, &draw)
}

/// A symbol and its color (`None`: its text's).
pub type Symbol = (Option<Retained<NSImage>>, Option<Retained<NSColor>>);

/// The SF Symbol `name` (or `fallback`, for older systems), described as `what`.
pub fn symbol(name: &str, fallback: &str, what: &str) -> Option<Retained<NSImage>> {
    let named = |n: &str| {
        NSImage::imageWithSystemSymbolName_accessibilityDescription(&ns(n), Some(&ns(what)))
    };
    named(name).or_else(|| named(fallback))
}

/// `s` for a menu item, centered on a canvas all symbols share: a template image, which the
/// menu draws in its text's color, unless it has a color of its own.
pub fn boxed((image, color): Symbol) -> Retained<NSImage> {
    let template = color.is_none();
    let config = NSImageSymbolConfiguration::configurationWithPointSize_weight_scale(
        MARK_POINTS,
        // SAFETY: a font weight constant AppKit exports.
        unsafe { NSFontWeightRegular },
        NSImageSymbolScale::Medium,
    );
    let image = image.map(|i| i.imageWithSymbolConfiguration(&config).unwrap_or(i));
    let what = image.as_ref().and_then(|i| i.accessibilityDescription());
    let draw = block2::RcBlock::new(move |_: NSRect| -> Bool {
        if let Some(i) = &image {
            let s = i.size();
            let fit = (MARK_W / s.width.max(1.0))
                .min(MARK_H / s.height.max(1.0))
                .min(1.0);
            let (w, h) = (s.width * fit, s.height * fit);
            let r = NSRect::new(
                NSPoint::new((MARK_W - w) / 2.0, (MARK_H - h) / 2.0),
                NSSize::new(w, h),
            );
            i.drawInRect(r);
            if let Some(c) = &color {
                c.set();
                NSRectFillUsingOperation(r, NSCompositingOperation::SourceAtop);
            }
        }
        Bool::YES
    });
    let size = NSSize::new(MARK_W, MARK_H);
    let out = NSImage::imageWithSize_flipped_drawingHandler(size, false, &draw);
    out.setTemplate(template);
    out.setAccessibilityDescription(what.as_deref());
    out
}

pub fn menu_font() -> Retained<NSFont> {
    NSFont::menuFontOfSize(0.0)
}

pub fn small_font() -> Retained<NSFont> {
    NSFont::systemFontOfSize(NSFont::smallSystemFontSize())
}

/// The small system font with digits of one width.
pub fn figure_font() -> Retained<NSFont> {
    // SAFETY: a font weight constant AppKit exports.
    let regular = unsafe { NSFontWeightRegular };
    NSFont::monospacedDigitSystemFontOfSize_weight(NSFont::smallSystemFontSize(), regular)
}

/// Attributes of a title's text: its font, its color (`None`: the menu's own), and tab stops
/// (where, and whether text ends there rather than starts).
fn attrs(
    font: &NSFont,
    color: Option<&NSColor>,
    tabs: &[(f64, bool)],
) -> Retained<NSDictionary<NSString, AnyObject>> {
    // SAFETY: attribute keys AppKit exports.
    let (f, c, p) = unsafe {
        (
            NSFontAttributeName,
            NSForegroundColorAttributeName,
            NSParagraphStyleAttributeName,
        )
    };
    let mut keys = vec![f];
    let mut values: Vec<Retained<AnyObject>> =
        vec![Retained::into_super(Retained::into_super(font.retain()))];
    if let Some(color) = color {
        keys.push(c);
        values.push(Retained::into_super(Retained::into_super(color.copy())));
    }
    if !tabs.is_empty() {
        let stops: Vec<Retained<NSTextTab>> = (tabs.iter())
            .map(|&(at, ends)| {
                let side = if ends {
                    NSTextAlignment::Right
                } else {
                    NSTextAlignment::Left
                };
                // SAFETY: an empty options dictionary.
                unsafe {
                    NSTextTab::initWithTextAlignment_location_options(
                        NSTextTab::alloc(),
                        side,
                        at,
                        &NSDictionary::new(),
                    )
                }
            })
            .collect();
        let style = NSMutableParagraphStyle::new();
        style.setTabStops(Some(&NSArray::from_retained_slice(&stops)));
        keys.push(p);
        values.push(Retained::into_super(Retained::into_super(
            Retained::into_super(style),
        )));
    }
    let refs: Vec<&AnyObject> = values.iter().map(|v| &**v).collect();
    NSDictionary::from_slices(&keys, &refs)
}

/// `text` with attributes `a`.
fn styled(text: &str, a: &NSDictionary<NSString, AnyObject>) -> Retained<NSAttributedString> {
    // SAFETY: the attributes are a font, a color and a paragraph style.
    unsafe {
        NSAttributedString::initWithString_attributes(
            NSAttributedString::alloc(),
            &ns(text),
            Some(a),
        )
    }
}

/// How wide `text` is in `font`.
fn width_of(text: &str, font: &NSFont) -> f64 {
    styled(text, &attrs(font, None, &[])).size().width
}

/// `text` cut to `room` points in `font`, with `…`: in the middle (`build-eu-01` and
/// `build-eu-02` differ at the end) or at its end. Empty where not even a few letters fit.
fn fit(text: &str, font: &NSFont, room: f64, middle: bool) -> String {
    if width_of(text, font) <= room {
        return text.to_string();
    }
    let chars: Vec<char> = text.chars().collect();
    let cut = |n: usize| -> String {
        let (head, tail) = if middle {
            (n.div_ceil(2), n / 2)
        } else {
            (n, 0)
        };
        let head: String = chars[..head].iter().collect();
        let tail: String = chars[chars.len() - tail..].iter().collect();
        format!("{}…{tail}", head.trim_end())
    };
    // The most letters that fit.
    let (mut low, mut high) = (0, chars.len());
    while low < high {
        let n = (low + high).div_ceil(2);
        if width_of(&cut(n), font) <= room {
            low = n;
        } else {
            high = n - 1;
        }
    }
    if low < 3 { String::new() } else { cut(low) }
}

/// The title of row `r` of the table: its name and note, its drawing, its figure, each in its
/// column; in the highlight's text color when `lit`.
pub fn row_title(name: &str, r: &Row, lit: bool) -> Retained<NSAttributedString> {
    let on = lit.then(NSColor::selectedMenuItemTextColor);
    let secondary = on.clone().unwrap_or_else(NSColor::secondaryLabelColor);
    let color = if r.dim { Some(&secondary) } else { on.as_ref() };
    let tabs: &[(f64, bool)] = match r.graphic {
        Some(_) => &[(GRAPHIC_AT, false), (VALUE_AT, true)],
        None => &[(VALUE_AT, true)],
    };
    let (font, small) = (menu_font(), figure_font());
    let end = match r.graphic {
        Some(_) => GRAPHIC_AT,
        None => VALUE_AT - width_of(&r.value, &small),
    } - COLUMN_GAP;
    // The note gives way first, down to a word or two.
    let least = if r.note.is_some() { end * 0.35 } else { 0.0 };
    let name = fit(name, &font, end - least, true);
    let out = NSMutableAttributedString::new();
    let a = attrs(&font, color.map(|c| &**c), tabs);
    out.appendAttributedString(&styled(&name, &a));
    let a = attrs(&small, Some(&secondary), tabs);
    if let Some(n) = &r.note {
        const SPACE: &str = "  ";
        let room = end - width_of(&name, &font) - width_of(SPACE, &small);
        let n = fit(n, &small, room, false);
        if !n.is_empty() {
            out.appendAttributedString(&styled(&format!("{SPACE}{n}"), &a));
        }
    }
    if let Some(g) = &r.graphic {
        out.appendAttributedString(&styled("\t", &a));
        let attachment = NSTextAttachment::new();
        attachment.setImage(Some(&graphic_image(g, lit, None)));
        attachment.setBounds(NSRect::new(
            NSPoint::new(0.0, (font.capHeight() - GRAPHIC_H) / 2.0),
            NSSize::new(GRAPHIC_W, GRAPHIC_H),
        ));
        out.appendAttributedString(&NSAttributedString::attributedStringWithAttachment(
            &attachment,
        ));
    }
    out.appendAttributedString(&styled(&format!("\t{}", r.value), &a));
    Retained::into_super(out)
}

/// An item's `title` with `detail` in secondary text, ending at `at`; in the highlight's text
/// color when `lit`.
pub fn detail_title(title: &str, detail: &str, at: f64, lit: bool) -> Retained<NSAttributedString> {
    let on = lit.then(NSColor::selectedMenuItemTextColor);
    let secondary = on.clone().unwrap_or_else(NSColor::secondaryLabelColor);
    let (font, small) = (menu_font(), figure_font());
    let tabs = [(at, true)];
    let room = at - width_of(title, &font) - COLUMN_GAP;
    let detail = fit(detail, &small, room, false);
    let out = NSMutableAttributedString::new();
    out.appendAttributedString(&styled(title, &attrs(&font, on.as_deref(), &tabs)));
    out.appendAttributedString(&styled(
        &format!("\t{detail}"),
        &attrs(&small, Some(&secondary), &tabs),
    ));
    Retained::into_super(out)
}

/// The header's symbol and its color.
pub fn health_symbol(h: Health) -> Symbol {
    let (name, fallback, what, color) = match h {
        Health::Healthy => (
            "checkmark.circle.fill",
            "checkmark.circle",
            "all is well",
            NSColor::systemGreenColor(),
        ),
        Health::Building => (
            "hammer.circle.fill",
            "hammer.fill",
            "building",
            NSColor::systemGreenColor(),
        ),
        Health::Problems(_) | Health::Restart => (
            "exclamationmark.triangle.fill",
            "exclamationmark.triangle",
            "problem",
            NSColor::systemOrangeColor(),
        ),
        Health::Waiting => (
            "hourglass.circle.fill",
            "hourglass",
            "compiles waiting",
            NSColor::systemOrangeColor(),
        ),
        Health::Upgrade => (
            "arrow.up.circle.fill",
            "arrow.up.circle",
            "update",
            NSColor::systemBlueColor(),
        ),
        Health::Down => (
            "xmark.circle.fill",
            "xmark.circle",
            "not running",
            NSColor::systemRedColor(),
        ),
    };
    (symbol(name, fallback, what), Some(color))
}

/// The symbol of `m`, with a color of its own only for what is out of the ordinary.
pub fn mark_symbol(m: Mark) -> Symbol {
    let orange = || Some(NSColor::systemOrangeColor());
    let blue = || Some(NSColor::systemBlueColor());
    let (name, fallback, what, color) = match m {
        Mark::Warn => (
            "exclamationmark.triangle.fill",
            "exclamationmark.triangle",
            "problem",
            orange(),
        ),
        Mark::Info => ("info.circle", "info.circle", "note", blue()),
        Mark::Upgrade => ("arrow.up.circle.fill", "arrow.up.circle", "update", blue()),
        Mark::Waiting => ("hourglass", "clock", "waiting", orange()),
        Mark::Build => ("hammer", "hammer.fill", "build", None),
        Mark::First => ("arrow.up.to.line", "arrow.up", "goes first", None),
        Mark::Mac => ("desktopcomputer", "display", "Mac", None),
        Mark::Linux => ("server.rack", "desktopcomputer", "Linux", None),
        Mark::Windows => ("pc", "desktopcomputer", "Windows", None),
        Mark::Paused => ("pause.circle", "pause", "paused", orange()),
        Mark::Held => ("minus.circle", "minus", "kept free", orange()),
        Mark::Upgrading => (
            "arrow.triangle.2.circlepath",
            "arrow.clockwise",
            "upgrading",
            blue(),
        ),
        Mark::Offline => ("wifi.slash", "xmark.circle", "offline", None),
        Mark::Saved => ("clock", "timer", "time saved", None),
        Mark::Hits => ("archivebox", "tray.full", "from the cache", None),
        Mark::Disk => ("internaldrive", "externaldrive", "disk", None),
        Mark::Place => ("arrow.triangle.branch", "arrow.right", "compile on", None),
        Mark::Top => ("chart.bar", "list.bullet", "live view", None),
        Mark::Doctor => ("stethoscope", "cross.case", "doctor", None),
        Mark::Pause => ("pause", "pause.fill", "pause", None),
        Mark::Resume | Mark::Start => ("play", "play.fill", "resume", None),
        Mark::Slots => ("cpu", "speedometer", "compiles at once", None),
        Mark::Clean => ("sparkles", "trash", "clean up", None),
        Mark::Restart => ("arrow.clockwise", "arrow.right", "restart", None),
        Mark::Config => ("gearshape", "gear", "settings", None),
        Mark::Add => ("plus", "plus.circle", "add", None),
        Mark::More => ("ellipsis.circle", "ellipsis", "more", None),
        Mark::Quit => ("power", "xmark", "quit", None),
        Mark::Under => return (None, None),
    };
    (symbol(name, fallback, what), color)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::menubar::model::Kind;
    use objc2_app_kit::NSBitmapImageRep;

    /// `g` as AppKit draws it with `accent` as the accent color: the color (unpremultiplied)
    /// and alpha at each point asked for, from the top left.
    fn drawn(g: &Graphic, accent: Retained<NSColor>, at: &[(f64, f64)]) -> Vec<[u8; 4]> {
        let image = graphic_image(g, false, Some(accent));
        assert_eq!(image.size(), NSSize::new(GRAPHIC_W, GRAPHIC_H));
        let tiff = image.TIFFRepresentation().expect("a TIFF");
        let rep = NSBitmapImageRep::imageRepWithData(&tiff).expect("a bitmap");
        assert_eq!((rep.samplesPerPixel(), rep.bitsPerPixel()), (4, 32));
        let (row, h) = (rep.bytesPerRow() as usize, rep.pixelsHigh() as usize);
        // SAFETY: the rep's buffer holds `h` rows of `row` bytes.
        let px = unsafe { std::slice::from_raw_parts(rep.bitmapData(), row * h) };
        let scale = h as f64 / GRAPHIC_H;
        at.iter()
            .map(|&(x, y)| {
                let (x, y) = ((x * scale) as usize, (y * scale) as usize);
                let p = &px[y * row + x * 4..][..4];
                let a = u32::from(p[3]).max(1);
                let [r, g, b] = [0, 1, 2].map(|i| (u32::from(p[i]) * 255 / a).min(255) as u8);
                [r, g, b, p[3]]
            })
            .collect()
    }

    /// A bar has this machine's part in the accent color, the others' in grey, the rest dim;
    /// under the Graphite accent this machine's part is blue.
    #[test]
    fn a_bar_shows_whose_work_it_is() {
        let g = Graphic::meter(1, 1, 4);
        let mid = GRAPHIC_H / 2.0;
        let at = [
            (GRAPHIC_W * 0.125, mid),
            (GRAPHIC_W * 0.4, mid),
            (GRAPHIC_W * 0.75, mid),
            (GRAPHIC_W * 0.75, 0.5),
        ];
        let px = drawn(&g, NSColor::systemRedColor(), &at);
        assert!(px[0][3] > 200 && px[0][0] > px[0][2] + 60, "{:?}", px[0]);
        if !without_color() {
            let spread = px[1][..3].iter().max().unwrap() - px[1][..3].iter().min().unwrap();
            assert!(px[1][3] > 100 && spread < 24, "{:?}", px[1]);
        }
        assert!(px[2][3] > 10 && px[2][3] < 200, "{:?}", px[2]);
        assert!(px[3][3] < 40, "nothing above the bar: {:?}", px[3]);

        let graphite = NSColor::colorWithSRGBRed_green_blue_alpha(0.55, 0.55, 0.57, 1.0);
        let px = drawn(&g, graphite, &at);
        assert!(px[0][2] > px[0][0] + 60, "{:?}", px[0]);
    }

    /// Columns are as high as their share, the last in the accent color; odd data (none, a
    /// value past the top, a top of zero) draws without harm.
    #[test]
    fn columns_are_as_high_as_their_share() {
        let g = Graphic::Columns {
            values: vec![10, 5, 10],
            top: 10,
            last: true,
        };
        let w = GRAPHIC_W / 3.0;
        let at = [(w * 0.5, 2.0), (w * 1.5, 2.0), (w * 2.5, 2.0)];
        let px = drawn(&g, NSColor::systemRedColor(), &at);
        assert!(px[0][3] > 100, "{:?}", px[0]);
        assert!(px[1][3] < 40, "half as high: {:?}", px[1]);
        assert!(px[2][0] > px[2][2] + 60, "today stands out: {:?}", px[2]);
        for (values, top) in [(vec![], 0), (vec![9, 0], 0), (vec![u64::MAX; 200], 1)] {
            let g = Graphic::Columns {
                values,
                top,
                last: false,
            };
            drawn(&g, NSColor::systemRedColor(), &[(1.0, 1.0)]);
        }
    }

    /// A row's name, note, drawing and figure are in columns; what has no room gives way, the
    /// note first, so the figure is always whole.
    #[test]
    fn a_row_gives_its_figure_room() {
        let row = |note: Option<&str>, graphic: bool| Row {
            kind: Kind::Build,
            id: String::new(),
            note: note.map(str::to_string),
            graphic: graphic.then(|| Graphic::meter(1, 0, 2)),
            value: "50% · 2 min left".into(),
            dim: false,
            chips: None,
            doing: None,
        };
        let text = |name: &str, r: &Row| row_title(name, r, false).string().to_string();
        assert_eq!(
            text("site", &row(Some("build"), false)),
            "site  build\t50% · 2 min left"
        );
        assert_eq!(
            text("site", &row(Some("build"), true)),
            "site  build\t\u{fffc}\t50% · 2 min left"
        );
        let long = "a-very-long-machine-name-that-never-ends-eu-01";
        let t = text(long, &row(Some("clippy --all-targets --workspace"), true));
        assert!(t.starts_with("a-very") && t.contains('…'), "{t}");
        assert!(t.ends_with("50% · 2 min left"), "{t}");
        let name = t.split("  ").next().unwrap();
        assert!(name.ends_with("01"), "its end tells it apart: {name}");
        // Wide characters take the room they take.
        let wide = text(&"構築".repeat(20), &row(None, true));
        let name = wide.split('\t').next().unwrap();
        assert!(width_of(name, &menu_font()) <= GRAPHIC_AT, "{wide}");
    }

    /// Every symbol of the menu exists on this system, and all share one canvas.
    #[test]
    fn symbols_line_up() {
        for m in Mark::ALL {
            let s = mark_symbol(m);
            assert!(m == Mark::Under || s.0.is_some(), "{m:?}");
            let i = boxed(s);
            assert_eq!(i.size(), NSSize::new(MARK_W, MARK_H), "{m:?}");
        }
        assert!(health_symbol(Health::Building).0.is_some());
    }
}
