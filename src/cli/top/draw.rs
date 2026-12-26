//! Drawing `mmrc top`. Top to bottom: the farm's totals with the data's freshness, the machine
//! table, the problems, the selected machine's jobs (or its detail, log or doctor report), a
//! message line and the keys; `?` lays the help over it. Every line is fitted to the width
//! ([`super::fit`]): columns have widths set by the terminal's width alone (they never move
//! with what the rows hold) and drop by priority as it narrows, names are cut with `…`,
//! nothing wraps by itself. Colour only adds to a symbol or a word (never the sole carrier of
//! a meaning), uses the eight basic colours (readable on light and dark backgrounds) and goes
//! with `NO_COLOR`.

use super::fit::{self, Col, Names, Table, clean, cut, line, spans_width, wrap};
use super::{App, Pane, Sort, Tone};
use crate::farm::book::{Link, Row};
use crate::farm::view::{lifetime_text, net_of, ping_text};
use crate::farm::{JobEnd, JobRow, Switch, ago, arch_text, archs_text, bytes, cache};
use crate::net::iface::{Iface, IfaceKind};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph};

/// Below this size only a note to enlarge the window is drawn.
pub const MIN_W: u16 = 24;
pub const MIN_H: u16 = 5;
/// The CPU bar's width.
const BAR: usize = 12;
/// The data is called stale when the last view is this old (seconds).
const STALE_SECS: u64 = 5;

const DIM: Style = Style::new().add_modifier(Modifier::DIM);
const BOLD: Style = Style::new().add_modifier(Modifier::BOLD);
const REV: Style = Style::new().add_modifier(Modifier::REVERSED);

/// Colours, or none (`NO_COLOR`).
#[derive(Clone, Copy)]
pub(super) struct Pal(pub bool);

impl Pal {
    fn fg(self, c: Color) -> Style {
        if self.0 {
            Style::new().fg(c)
        } else {
            Style::new()
        }
    }
    fn fg_opt(self, c: Option<Color>) -> Style {
        c.map_or(Style::new(), |c| self.fg(c))
    }
}

fn dash() -> Span<'static> {
    Span::styled("—", DIM)
}

/// A machine's health, as its symbol, colour and word show it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Health {
    /// Up, all on, no problem.
    Ok,
    /// Serving or sending switched off (an operator's choice, not a fault).
    Off,
    /// Up with a problem.
    Problem,
    /// Its last summary is old (`lost 12s`): the figures are stale.
    Stale,
    /// A configured peer still starting.
    Pending,
    /// An older mmrc (or protocol) than the farm's newest.
    Outdated,
    /// A newer mmrc than this machine's: this machine is the one to upgrade.
    Newer,
    Upgrading,
    /// An upgrade failed.
    Failed,
    /// A configured peer with no session (unreachable, refused, not set up).
    Offline,
}

impl Health {
    pub fn of(r: &Row) -> Health {
        let st = r.state.as_str();
        let has = |c: &str| r.summary.problems.iter().any(|p| p.code == c);
        if st.starts_with("upgrading") {
            Health::Upgrading
        } else if st.starts_with("upgrade failed") {
            Health::Failed
        } else if r.link == Link::Stub {
            if has("new_protocol") {
                Health::Newer
            } else if has("old_protocol") || has("other_build") {
                Health::Outdated
            } else if st == "starting" || st.starts_with("connecting") {
                Health::Pending
            } else {
                Health::Offline
            }
        } else if st.starts_with("lost") {
            Health::Stale
        } else if !r.summary.problems.iter().all(|p| p.is_notice()) {
            if (r.summary.problems.iter()).all(|p| p.code == "version" || p.is_notice()) {
                Health::Outdated
            } else {
                Health::Problem
            }
        } else if !r.summary.serve.on || !r.summary.send.on {
            Health::Off
        } else {
            Health::Ok
        }
    }

    pub fn symbol(self) -> &'static str {
        match self {
            Health::Ok => "●",
            Health::Off => "◐",
            Health::Problem => "▲",
            Health::Stale | Health::Pending => "◌",
            Health::Outdated | Health::Newer => "↑",
            Health::Upgrading => "↻",
            Health::Failed | Health::Offline => "✕",
        }
    }

    fn color(self) -> Option<Color> {
        match self {
            Health::Ok => Some(Color::Green),
            Health::Off | Health::Pending => None,
            Health::Problem | Health::Stale | Health::Outdated | Health::Newer => {
                Some(Color::Yellow)
            }
            Health::Upgrading => Some(Color::Cyan),
            Health::Failed | Health::Offline => Some(Color::Red),
        }
    }

    pub fn word(self) -> &'static str {
        match self {
            Health::Ok => "ok",
            Health::Off => "serve or send off",
            Health::Problem => "problem",
            Health::Stale => "stale",
            Health::Pending => "starting",
            Health::Outdated => "older mmrc",
            Health::Newer => "newer mmrc",
            Health::Upgrading => "upgrading",
            Health::Failed => "upgrade failed",
            Health::Offline => "offline",
        }
    }
}

/// A problem's weight: these stop the farm working on that machine.
fn severe(code: &str) -> bool {
    matches!(
        code,
        "unreachable"
            | "storage_missing"
            | "storage_hung"
            | "config"
            | "disk_low"
            | "old_protocol"
            | "other_build"
    )
}

/// A load level's colour: `warn` and over yellow, `bad` and over red.
fn level(p: u8, warn: u8, bad: u8) -> Option<Color> {
    if p >= bad {
        Some(Color::Red)
    } else if p >= warn {
        Some(Color::Yellow)
    } else {
        None
    }
}

/// A rule with a title, and at its right end what is shown of how much: `─ Machines 4 ─── 1–9 of 30 ─`.
fn section(title: Vec<Span<'static>>, right: Option<String>, w: usize) -> Line<'static> {
    let right = right.map_or(String::new(), |r| format!(" {r} ─"));
    let room = w.saturating_sub(fit::width(&right));
    let mut s = vec![Span::styled("─ ", DIM)];
    s.extend(title);
    s.push(Span::raw(" "));
    let mut s = fit::fit(s, room);
    let rest = room.saturating_sub(spans_width(&s));
    s.push(Span::styled("─".repeat(rest), DIM));
    s.push(Span::styled(right, DIM));
    line(s, w)
}

/// `1–9 of 30`, when lines `top`.. of `all` don't all fit in `page`.
fn range(top: usize, page: usize, all: usize) -> Option<String> {
    (all > page).then(|| format!("{}–{} of {all}", top + 1, (top + page).min(all)))
}

/// Eight-level sparkline of `v` (`None`: a gap).
pub fn sparkline(v: &[Option<u32>], max: u32) -> String {
    const BARS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
    v.iter()
        .map(|x| match x {
            None => ' ',
            Some(x) => {
                let i = (u64::from(*x) * 7 / u64::from(max.max(1))).min(7) as usize;
                BARS[i]
            }
        })
        .collect()
}

/// Other programs keep over half of the machine's CPU: why compiles there are slow. (A CPU that
/// is full of compiles is as it should be.)
fn others_heavy(s: &crate::farm::Summary) -> bool {
    matches!((s.cpu, s.cpu_mmrc), (Some(all), Some(m)) if all.saturating_sub(m) >= 50)
}

/// The CPU bar: mmrc's share `█`, the rest of the busy CPU `▒` (yellow when it is `heavy`; `▓`
/// when the split is not known), idle `·`.
fn cpu_bar(mmrc: Option<u8>, all: Option<u8>, heavy: bool, pal: Pal) -> Vec<Span<'static>> {
    let Some(all) = all else {
        return vec![dash()];
    };
    let all = all.min(100);
    let busy = (usize::from(all) * BAR).div_ceil(100).min(BAR);
    let mut out = Vec::new();
    match mmrc {
        Some(m) => {
            let mine = (usize::from(m.min(all)) * BAR).div_ceil(100).min(busy);
            let rest = pal.fg_opt(heavy.then_some(Color::Yellow));
            out.push(Span::styled("█".repeat(mine), pal.fg(Color::Green)));
            out.push(Span::styled("▒".repeat(busy - mine), rest));
        }
        None => out.push(Span::raw("▓".repeat(busy))),
    }
    out.push(Span::styled("·".repeat(BAR - busy), DIM));
    out
}

/// The machine table's columns, in drawing order: what the machine is, how busy it is and what
/// waits there, then what it has.
const MCOLS: [Col; 17] = [
    Col::elastic("MACHINE", 0, 10, 20, true),
    Col::elastic("STATE", 1, 8, 18, false),
    Col::fixed("ARCH", false, 5, 14),
    Col::fixed("SLOTS", true, 2, 8),
    Col::fixed("QUEUED", true, 3, 7),
    Col::fixed("CPU", true, 4, 4),
    Col::fixed("█mmrc ▒other", false, 11, BAR),
    Col::fixed("GPU", true, 9, 4),
    Col::fixed("MEM", true, 7, 4),
    Col::fixed("HIT", true, 10, 4),
    Col::fixed("DEV", false, 6, 5),
    Col::fixed("NET", false, 12, 11),
    Col::fixed("LINK", false, 13, 7),
    Col::fixed("PING", true, 8, 6),
    Col::fixed("DISK", true, 14, 5),
    Col::fixed("CACHE", true, 15, 5),
    Col::fixed("VER", false, 16, 8),
];
/// Where the sort's mark goes, and the columns that say nothing of a machine alone.
const COL_NAME: usize = 0;
const COL_QUEUED: usize = 4;
const COL_CPU: usize = 5;
const COL_STATE: usize = 1;
const COL_NET: usize = 11;
const COL_LINK: usize = 12;
const COL_PING: usize = 13;
/// How wide the machine's name and state grow, if one is that long and there is room.
const MWIDE: usize = 26;
/// The state's width while all fit in it (`up`, `up (vpn)`), so it seldom changes.
const STATE_SHORT: usize = 8;
/// A round trip this long (µs) is told in yellow: compiles sent there wait for it many times.
const PING_SLOW: u64 = 200_000;
/// The gutter before a machine row: selection mark, health symbol.
const GUTTER: usize = 4;

/// A machine's `dev` mode in a word: `fast`, `fast*` with settings of its own, `off`.
fn dev_word(mode: &str) -> &'static str {
    match mode {
        "fast" => "fast",
        m if m.starts_with("fast ") => "fast*",
        _ => "off",
    }
}

/// A machine's state as its row says it; `linked`: LINK shows, so it need not name the link.
fn state_word(r: &Row, names: &Names, linked: bool) -> String {
    let word = names.text(&r.state);
    if linked
        && let Some(l) = &r.route
        && let Some(short) = word.strip_suffix(&format!(" ({})", clean(l)))
    {
        return short.to_string();
    }
    word
}

/// What a row says after its state in low power mode.
const LOW_POWER: &str = " · low power";

/// The machine columns `cols` laid out in `room`: the name and the state as wide as the longest
/// one of `rows` needs, and whether LINK shows.
fn machine_layout(
    mut cols: Vec<Col>,
    rows: &[&Row],
    names: &Names,
    room: usize,
    sep: usize,
    link: Option<usize>,
    mine: Option<&Iface>,
) -> (Table, bool) {
    let name = rows.iter().map(|r| fit::width(&names.row(r))).max();
    let name = name.unwrap_or(0).max(fit::width(cols[COL_NAME].head));
    let state = |linked: bool| {
        let of = |r: &&Row| {
            let low = r.summary.low_power && r.link != Link::Stub;
            fit::width(&state_word(r, names, linked)) + if low { fit::width(LOW_POWER) } else { 0 }
        };
        rows.iter().map(of).max().unwrap_or(0).max(STATE_SHORT)
    };
    let most = [cols[COL_NAME].max, cols[COL_STATE].max];
    // The text columns no wider than what they say, either.
    for (head, of) in [
        (
            "ARCH",
            &(|r: &Row| arch_text(&r.summary.host_triple)) as &dyn Fn(&Row) -> String,
        ),
        ("NET", &|r| {
            net_of(r, mine).map_or_else(String::new, |i| i.short())
        }),
        ("VER", &|r| format!("{} ↑", clean(&r.summary.version))),
    ] {
        if let Some(c) = cols.iter_mut().find(|c| c.head == head) {
            let need = rows.iter().map(|r| fit::width(&of(r))).max();
            c.max = need.unwrap_or(0).max(fit::width(head)).min(c.max);
        }
    }
    let mut lay = |linked: bool| {
        let state = state(linked);
        cols[COL_NAME].max = name.min(most[0]);
        cols[COL_STATE].max = state.min(most[1]);
        let mut t = Table::new(&cols, room, sep, 4);
        t.widen(
            room,
            &[(COL_NAME, name.min(MWIDE)), (COL_STATE, state.min(MWIDE))],
        );
        t
    };
    let shows = |t: &Table| link.is_some_and(|i| t.shows(i));
    let t = lay(link.is_some());
    if link.is_none() || shows(&t) {
        return (t, link.is_some());
    }
    // Without LINK the state names it, which takes more room: LINK shows no more then.
    (lay(false), false)
}

/// A machine row's cells, in [`MCOLS`] order; `mine`: this machine's interface; `linked`: LINK
/// shows, so the state need not name the link.
fn machine_cells(
    r: &Row,
    names: &Names,
    pal: Pal,
    mine: Option<&Iface>,
    linked: bool,
) -> Vec<Vec<Span<'static>>> {
    let me = r.link == Link::Me;
    let s = &r.summary;
    let h = Health::of(r);
    let stub = r.link == Link::Stub;
    let name_style = if me { BOLD } else { Style::new() };
    let pct = |p: Option<u8>, c: Option<Color>| match p {
        Some(p) => vec![Span::styled(format!("{p}%"), pal.fg_opt(c))],
        None => vec![dash()],
    };
    let has = |c: &str| s.problems.iter().any(|p| p.code == c);
    let figure =
        |show: bool, f: &dyn Fn() -> Vec<Span<'static>>| if show { f() } else { vec![dash()] };
    let mem = match (s.mem_used, s.mem_total) {
        (Some(u), Some(t)) if t > 0 => {
            let p = u8::try_from(u.saturating_mul(100) / t).unwrap_or(100);
            let c = level(p, 80, 92).or(has("swap").then_some(Color::Yellow));
            pct(Some(p), c)
        }
        _ => vec![dash()],
    };
    let arch = arch_text(&s.host_triple);
    let ver = if s.version.is_empty() {
        vec![dash()]
    } else if has("version") {
        vec![
            Span::raw(clean(&s.version)),
            Span::styled(" ↑", pal.fg(Color::Yellow)),
        ]
    } else {
        vec![Span::raw(clean(&s.version))]
    };
    let word = state_word(r, names, linked);
    // A colour only where something is to be looked at.
    let plain = word == "up" || word.starts_with("up (");
    let c = h.color().filter(|_| !plain);
    let mut state = vec![Span::styled(word, pal.fg_opt(c))];
    if s.low_power && !stub {
        state.push(Span::styled(LOW_POWER, DIM));
    }
    let net = match net_of(r, mine) {
        Some(i) if i.kind == IfaceKind::WiFi => {
            vec![Span::styled(i.short(), pal.fg(Color::Yellow))]
        }
        Some(i) => vec![Span::raw(i.short())],
        None => vec![dash()],
    };
    let heavy = others_heavy(s);
    vec![
        vec![Span::styled(names.row(r), name_style)],
        state,
        if arch == "—" {
            vec![dash()]
        } else {
            vec![Span::raw(arch)]
        },
        figure(!stub, &|| {
            let text = s.slots_text();
            let st = if s.slots_in_use == 0 {
                DIM
            } else {
                Style::new()
            };
            vec![Span::styled(text, st)]
        }),
        figure(!stub, &|| {
            let st = if s.queued == 0 { DIM } else { BOLD };
            vec![Span::styled(s.queued.to_string(), st)]
        }),
        figure(!stub, &|| pct(s.cpu, heavy.then_some(Color::Yellow))),
        if stub {
            vec![Span::raw("")]
        } else {
            cpu_bar(s.cpu_mmrc, s.cpu, heavy, pal)
        },
        figure(!stub, &|| pct(s.gpu, None)),
        figure(!stub, &|| mem.clone()),
        figure(!stub, &|| pct(s.hit_percent, None)),
        figure(!s.dev.is_empty(), &|| match dev_word(&s.dev) {
            "off" => vec![Span::styled("off", DIM)],
            w => vec![Span::styled(w, pal.fg(Color::Green))],
        }),
        net,
        match &r.route {
            Some(l) => vec![Span::raw(clean(l))],
            None => vec![dash()],
        },
        match r.rtt_us {
            Some(us) => {
                let slow = (us >= PING_SLOW).then_some(Color::Yellow);
                vec![Span::styled(ping_text(us), pal.fg_opt(slow))]
            }
            None => vec![dash()],
        },
        match s.disk_free {
            Some(d) => {
                let st = if has("disk_low") {
                    pal.fg(Color::Red)
                } else {
                    Style::new()
                };
                vec![Span::styled(bytes(d), st)]
            }
            None => vec![dash()],
        },
        figure(!stub, &|| vec![Span::raw(cache(s))]),
        ver,
    ]
}

/// The machine table: its title, its header, its lines (group titles and notes included), which
/// line is the selected row and the machine ([`super::row_key`]) on each.
struct MachineTable {
    title: Vec<Span<'static>>,
    header: Option<Line<'static>>,
    body: Vec<Line<'static>>,
    /// `None`: a group title (kept with the row under it) or a note.
    keys: Vec<Option<String>>,
    selected: Option<usize>,
}

fn machine_table(app: &App, names: &Names, pal: Pal, w: usize) -> MachineTable {
    let mut title = vec![Span::styled("Machines", BOLD)];
    let Some(v) = &app.view else {
        let note = |t: &str| line(vec![Span::styled(format!("    {t}"), DIM)], w);
        let body = match &app.error {
            Some(e) => {
                let mut b = vec![line(
                    vec![Span::styled(
                        "  ✕ No answer from this machine's mmrc daemon",
                        pal.fg(Color::Red).add_modifier(Modifier::BOLD),
                    )],
                    w,
                )];
                for l in wrap(&clean(e), w.saturating_sub(4)) {
                    b.push(line(vec![Span::raw(format!("    {l}"))], w));
                }
                b.push(Line::raw(""));
                b.push(note(
                    "Builds still work: they run as plain cargo until it answers.",
                ));
                b.push(note(if app.refused {
                    "Asked again every 10 seconds."
                } else {
                    "Asked again every second."
                }));
                b
            }
            None => vec![line(
                vec![Span::styled("  connecting to the mmrc daemon…", DIM)],
                w,
            )],
        };
        let n = body.len();
        return MachineTable {
            title: vec![Span::styled("This machine", BOLD)],
            header: None,
            body,
            keys: vec![None; n],
            selected: None,
        };
    };
    let rows = app.rows();
    let total = v.rows.len();
    title.push(Span::styled(format!(" {total}"), DIM));
    if !app.filter.is_empty() {
        title.push(Span::styled(
            format!(" · filter “{}”: {} shown", clean(&app.filter), rows.len()),
            DIM,
        ));
    }
    if app.sort != Sort::Name {
        title.push(Span::styled(format!(" · by {}", app.sort.word()), DIM));
    }
    if app.group {
        title.push(Span::styled(" · grouped by label", DIM));
    }
    // A machine alone has no link, and nothing to be picked among.
    let alone = total == 1;
    let kept = |i: usize| !(alone && [COL_NET, COL_LINK, COL_PING].contains(&i));
    let sep = if w >= 100 { 2 } else { 1 };
    let mut cols = MCOLS;
    let sorted = match app.sort {
        Sort::Name => Some((COL_NAME, "MACHINE▾")),
        Sort::Cpu => Some((COL_CPU, "CPU▾")),
        Sort::Queue => Some((COL_QUEUED, "QUEUED▾")),
        Sort::Problems => None,
    };
    if let Some((i, h)) = sorted.filter(|_| !alone) {
        cols[i].head = h;
    }
    let cols: Vec<Col> = (cols.into_iter().enumerate())
        .filter(|(i, _)| kept(*i))
        .map(|(_, c)| c)
        .collect();
    let room = w.saturating_sub(GUTTER);
    let mine = crate::farm::view::my_net(v);
    let link = (!alone).then_some(COL_LINK);
    let (table, linked) = machine_layout(cols, &rows, names, room, sep, link, mine);
    let cells: Vec<Vec<Vec<Span<'static>>>> = rows
        .iter()
        .map(|r| {
            (machine_cells(r, names, pal, mine, linked)
                .into_iter()
                .enumerate())
            .filter(|(i, _)| kept(*i))
            .map(|(_, c)| c)
            .collect()
        })
        .collect();
    let mut header = vec![Span::raw(" ".repeat(GUTTER.min(w)))];
    header.extend(table.header(DIM));
    let header = (!rows.is_empty()).then(|| line(header, w));
    let sel = app.selected_row().map(super::row_key);
    let stale_data = app.error.is_some();
    let mut body: Vec<Line<'static>> = Vec::new();
    let mut keys: Vec<Option<String>> = Vec::new();
    let mut selected = None;
    let mut group: Option<String> = None;
    for (r, c) in rows.iter().zip(cells) {
        if app.group {
            let g = r.summary.labels.first().cloned().unwrap_or_default();
            if group.as_ref() != Some(&g) {
                let n = rows
                    .iter()
                    .filter(|x| x.summary.labels.first().cloned().unwrap_or_default() == g)
                    .count();
                let t = if g.is_empty() {
                    "no label".to_string()
                } else {
                    clean(&g)
                };
                body.push(line(
                    vec![
                        Span::styled(format!("  ▸ {t}"), BOLD),
                        Span::styled(format!(" {n}"), DIM),
                    ],
                    w,
                ));
                keys.push(None);
                group = Some(g);
            }
        }
        let h = Health::of(r);
        let key = super::row_key(r);
        let is_sel = sel.as_deref() == Some(key.as_str());
        let marked = is_sel && !alone;
        let mut spans = vec![
            Span::styled(if marked { "▶ " } else { "  " }, BOLD),
            Span::styled(h.symbol(), pal.fg_opt(h.color())),
            Span::raw(" "),
        ];
        let mut cells = table.row(c);
        // The name alone is in reverse: the figures keep their colours.
        let mut left = table.widths[COL_NAME].unwrap_or(0);
        for s in &mut cells {
            if !marked || left == 0 {
                break;
            }
            left = left.saturating_sub(s.width());
            s.style = s.style.add_modifier(Modifier::REVERSED | Modifier::BOLD);
        }
        spans.extend(cells);
        let mut spans = fit::fit(spans, w);
        if stale_data || matches!(r.link, Link::Via(_)) || h == Health::Stale {
            for s in &mut spans {
                s.style = s.style.add_modifier(Modifier::DIM);
            }
        }
        if is_sel {
            selected = Some(body.len());
        }
        body.push(Line::from(spans));
        keys.push(Some(key));
    }
    if rows.is_empty() && !app.filter.is_empty() {
        body.push(line(
            vec![Span::styled(
                format!(
                    "  No machine matches “{}”. Esc clears the filter.",
                    clean(&app.filter)
                ),
                DIM,
            )],
            w,
        ));
        keys.push(None);
    } else if alone && app.filter.is_empty() {
        body.push(line(
            vec![
                Span::styled("    Add another machine to share the work: ", DIM),
                Span::styled("mmrc farm invite", BOLD),
            ],
            w,
        ));
        keys.push(None);
    }
    MachineTable {
        title,
        header,
        body,
        keys,
        selected,
    }
}

/// The header: title, how the farm is, its totals (as many as fit, by importance), and what is
/// wrong with the figures themselves, if anything.
fn header(app: &App, names: &Names, pal: Pal, w: usize) -> Line<'static> {
    let mut left = vec![Span::styled(" mmrc top", BOLD)];
    if let Some(v) = &app.view
        && !v.me.is_empty()
    {
        left.push(Span::styled(format!(" · {}", names.machine(&v.me)), BOLD));
    }
    let age = app.data_age();
    let age_text = |a: Option<u64>| a.map(ago).unwrap_or_default();
    let bold = |c: Color| pal.fg(c).add_modifier(Modifier::BOLD);
    let mut fresh = false;
    let right: Vec<Span<'static>> = if app.paused {
        vec![
            Span::styled(" PAUSED ", REV.add_modifier(Modifier::BOLD)),
            Span::styled(
                age.map_or(" ".into(), |a| format!(" data {} old ", ago(a))),
                DIM,
            ),
        ]
    } else if app.error.is_some() {
        let mut r = vec![Span::styled("✕ daemon not answering", bold(Color::Red))];
        if app.view.is_some() {
            r.push(Span::styled(format!(" · data {} old", age_text(age)), DIM));
        }
        r.push(Span::raw(" "));
        r
    } else if app.view.is_none() {
        vec![Span::styled("… connecting ", DIM)]
    } else if age.is_some_and(|a| a >= STALE_SECS) {
        vec![Span::styled(
            format!("◌ data {} old ", age_text(age)),
            pal.fg(Color::Yellow),
        )]
    } else {
        fresh = true;
        Vec::new()
    };
    // The totals, by importance; drawn in their own order. The rule comes after what is wrong,
    // cut to the room left (at least this much of it).
    const RULE_MIN: usize = 16;
    let mut rule_at = None;
    let mut chips: Vec<(u8, Vec<Span<'static>>)> = Vec::new();
    if let Some(v) = &app.view {
        let t = crate::farm::view::totals(v);
        // A value takes `w` columns at least, so what follows stays where it is as it changes.
        let chip = |label: &str, value: String, w: usize| {
            let gap = w.saturating_sub(fit::width(&value));
            vec![
                Span::styled(format!("{label} "), DIM),
                Span::styled(value, BOLD),
                Span::raw(" ".repeat(gap)),
            ]
        };
        let count = |h: Health| v.rows.iter().filter(|r| Health::of(r) == h).count();
        let offline = count(Health::Offline);
        // A machine that is offline is a problem of those that need it: said once.
        let said = crate::farm::book::unreachable(v.rows.iter().flat_map(|r| &r.summary.problems))
            .min(offline);
        let problems = t.problems.saturating_sub(said);
        let wrong = [
            (offline, "✕", "offline", Color::Red),
            (count(Health::Failed), "✕", "upgrade failed", Color::Red),
            (count(Health::Stale), "◌", "lost", Color::Yellow),
            (
                problems,
                "▲",
                if problems == 1 { "problem" } else { "problems" },
                Color::Yellow,
            ),
        ];
        for (n, sym, word, c) in wrong {
            if n > 0 {
                chips.push((0, vec![Span::styled(format!("{sym} {n} {word}"), bold(c))]));
            }
        }
        if chips.is_empty() && fresh {
            chips.push((0, vec![Span::styled("● ok", bold(Color::Green))]));
        }
        let me = v.rows.iter().find(|r| r.link == Link::Me);
        if let Some(p) = me.and_then(|r| r.summary.placement.as_ref()) {
            rule_at = Some(chips.len());
            chips.push((
                0,
                vec![Span::styled(
                    format!("rule {}", crate::cli::farm_printable(p)),
                    bold(Color::Yellow),
                )],
            ));
        }
        let queued: u32 = v.rows.iter().map(|r| r.summary.queued).sum();
        let digits = t.slots_total.to_string().len();
        chips.push((
            1,
            chip(
                "slots",
                format!("{}/{}", t.slots_in_use, t.slots_total),
                2 * digits + 1,
            ),
        ));
        chips.push((2, chip("queued", queued.to_string(), 2)));
        chips.push((3, chip("builds", t.builds.to_string(), 2)));
        chips.push((
            4,
            chip(
                "cache hits",
                t.hit_percent.map_or("—".into(), |h| format!("{h}%")),
                0,
            ),
        ));
        chips.push((
            5,
            vec![
                Span::styled("saved ", DIM),
                Span::styled(lifetime_text(t.saved_today_secs), BOLD),
                Span::styled(" today · ", DIM),
                Span::styled(lifetime_text(t.saved_total_secs), BOLD),
                Span::styled(" in all", DIM),
            ],
        ));
    }
    let room = w.saturating_sub(spans_width(&left) + spans_width(&right) + 2);
    let mut order: Vec<usize> = (0..chips.len()).collect();
    order.sort_by_key(|&i| (chips[i].0, Some(i) == rule_at));
    let mut keep = vec![false; chips.len()];
    let mut used = 0;
    for i in order {
        let mut cw = spans_width(&chips[i].1) + 3;
        let free = room.saturating_sub(used);
        if cw > free && Some(i) == rule_at && free >= RULE_MIN + 3 {
            chips[i].1 = fit::fit(std::mem::take(&mut chips[i].1), free - 3);
            cw = free;
        }
        if cw > free {
            continue;
        }
        used += cw;
        keep[i] = true;
    }
    let mut spans = left;
    for (i, (_, c)) in chips.into_iter().enumerate() {
        if keep[i] {
            spans.push(Span::raw("   "));
            spans.extend(c);
        }
    }
    let gap = w.saturating_sub(spans_width(&spans) + spans_width(&right));
    if gap == 0 && spans_width(&spans) + spans_width(&right) > w {
        // Not even the title and the state fit: the state wins.
        return line(right, w);
    }
    spans.push(Span::raw(" ".repeat(gap)));
    spans.extend(right);
    line(spans, w)
}

/// The width of a build's and a job's ARCH.
const ARCH: usize = 14;

/// [`archs_text`] in its column: the first platform cut before how many more there are.
fn archs(targets: &[String]) -> String {
    let all = clean(&archs_text(targets));
    match all.rsplit_once(" +") {
        Some((first, more)) => format!(
            "{} +{more}",
            cut(first, ARCH.saturating_sub(2 + more.len()))
        ),
        None => all,
    }
}

/// The builds' columns.
const BCOLS: [Col; 8] = [
    Col::elastic("BUILD", 0, 16, 26, true),
    Col::fixed("DIR", false, 7, 8),
    Col::fixed("ARCH", false, 2, ARCH),
    Col::fixed("PROGRESS", false, 1, 24),
    Col::fixed("RUNNING", true, 4, 7),
    Col::fixed("REMOTE", true, 6, 6),
    Col::fixed("QUEUED", true, 5, 6),
    Col::fixed("TIME", true, 3, 6),
];
const COL_DIR: usize = 1;
const COL_REMOTE: usize = 5;
/// The jobs' columns.
const JCOLS: [Col; 6] = [
    Col::elastic("CRATE", 0, 14, 28, false),
    Col::elastic("STATE", 1, 8, 20, false),
    Col::elastic("FROM", 2, 8, 26, true),
    Col::fixed("TIME", true, 3, 6),
    Col::fixed("ARCH", false, 4, ARCH),
    Col::fixed("JOB", true, 5, 7),
];
/// How wide a crate, a state and an origin grow where there is room.
const JWIDE: [(usize, usize); 3] = [(1, 24), (0, 36), (2, 32)];

/// A job's time: under way, whole seconds (`42s`, `4m12s`); ended, tenths under ten seconds
/// (`<0.1s`, `0.4s`, `3.2s`).
fn job_time(j: &JobRow) -> String {
    let ms = j.elapsed_ms;
    match ms {
        _ if j.ended.is_none() => ago(ms / 1000),
        0..100 => "<0.1s".into(),
        100..10_000 => format!("{}.{}s", ms / 1000, (ms % 1000) / 100),
        _ => ago(ms / 1000),
    }
}

/// `r` has free slots while its units (`d`) wait for memory: `15/32 slots, waiting for memory`.
fn held_by_memory(r: &Row, d: &crate::farm::Details) -> Option<String> {
    let s = &r.summary;
    let waits = |j: &JobRow| j.ended.is_none() && j.state_here() == crate::farm::WAITS_FOR_MEMORY;
    (s.slots_in_use < s.slots_total && d.jobs.iter().any(waits)).then(|| {
        format!(
            "{}/{} slots, {}",
            s.slots_in_use,
            s.slots_total,
            crate::farm::WAITS_FOR_MEMORY
        )
    })
}

/// Why units of `d` waiting here are not on a peer, the most common first: `22 other platform,
/// 3 no room`.
fn not_sent(d: &crate::farm::Details) -> Option<String> {
    let mut n: Vec<(&str, usize)> = Vec::new();
    for why in d.jobs.iter().filter_map(JobRow::not_sent) {
        match n.iter_mut().find(|(w, _)| *w == why) {
            Some((_, c)) => *c += 1,
            None => n.push((why, 1)),
        }
    }
    n.sort_by_key(|(w, c)| (std::cmp::Reverse(*c), *w));
    let all: Vec<String> = n.iter().map(|(w, c)| format!("{c} {}", clean(w))).collect();
    (!all.is_empty()).then(|| all.join(", "))
}

/// A job's state cell, in the pane of machine `r`: under way, its word (dim in the queue,
/// yellow for memory and `outside mmrc`; why it is not on a peer is in the detail pane); ended,
/// a mark and its outcome (`✓ done`, `✓ cache hit`, `↩ fell back`, `✕ failed`, `· cancelled`).
fn job_state(j: &JobRow, r: &Row, names: &Names, pal: Pal) -> Vec<Span<'static>> {
    let Some(e) = &j.ended else {
        let here = j.state_here();
        // To wait for a slot is how a full machine works; the others are to be looked at.
        let st = if here == crate::farm::WAITS_FOR_MEMORY || here == crate::farm::book::OUTSIDE {
            pal.fg(Color::Yellow)
        } else if j.waits_here() {
            DIM
        } else {
            Style::new()
        };
        let word = match here.split_once(' ') {
            Some(("following", o)) => format!("following {}", origin_at(o, r, names)),
            _ => names.text(here),
        };
        return vec![Span::styled(word, st)];
    };
    let (mark, c) = match (&e.end, e.end.ok()) {
        (JobEnd::FellBack, _) => ("↩", pal.fg(Color::Yellow)),
        (_, Some(true)) => ("✓", pal.fg(Color::Green)),
        (_, Some(false)) => ("✕", pal.fg(Color::Red)),
        (_, None) => ("·", DIM),
    };
    let word = names.text(&j.state);
    if e.end.ok() == Some(false) {
        vec![Span::styled(
            format!("{mark} {word}"),
            c.add_modifier(Modifier::BOLD),
        )]
    } else {
        vec![Span::styled(mark, c), Span::raw(format!(" {word}"))]
    }
}

/// How long a build still takes, going by the share of its units seen and the time they took:
/// in steps, so it holds still. `None` before that says anything.
pub(super) fn time_left(percent: u8, elapsed_ms: u64) -> Option<String> {
    const STEPS: [u64; 9] = [1, 2, 3, 5, 10, 15, 20, 30, 45];
    let p = u64::from(percent.min(100));
    if p < 5 || elapsed_ms < 5000 {
        return None;
    }
    // The last units are the large ones: no figure for them.
    if p >= 95 {
        return Some("nearly".into());
    }
    let secs = (elapsed_ms / 1000).saturating_mul(100 - p) / p;
    if secs < 45 {
        return Some("<1m left".into());
    }
    let minutes = secs.div_ceil(60);
    let step = STEPS.into_iter().find(|s| *s >= minutes);
    Some(match step {
        Some(m) => format!("~{m}m left"),
        None => format!("~{}h left", minutes.div_ceil(60)),
    })
}

/// A build's progress: `██████░░ ~71%  ~2m left`, or `12 done` with no estimate; `waits for
/// another cargo` while that one builds in its dir.
fn progress(b: &crate::farm::BuildRow, pal: Pal) -> Vec<Span<'static>> {
    const CELLS: usize = 8;
    if b.waits {
        return vec![Span::styled(
            "waits for another cargo",
            pal.fg(Color::Yellow),
        )];
    }
    match b.percent {
        Some(p) => {
            let p = p.min(100);
            let full = (usize::from(p) * CELLS + 50) / 100;
            let left = time_left(p, b.elapsed_ms).map_or(String::new(), |t| format!("  {t}"));
            vec![
                Span::styled("█".repeat(full), pal.fg(Color::Green)),
                Span::styled("░".repeat(CELLS - full), DIM),
                Span::raw(format!(" ~{p}%")),
                Span::styled(left, DIM),
            ]
        }
        None => vec![Span::raw(format!("{} done", b.done))],
    }
}

/// An origin as machine `r`'s own pane names it: its folders alone, another machine's with
/// that machine.
fn origin_at(o: &str, r: &Row, names: &Names) -> String {
    match o.split_once(':') {
        Some((m, folder)) if names.machine(m) == names.row(r) && !folder.is_empty() => {
            clean(folder)
        }
        _ => names.origin(o),
    }
}

/// What the selected machine's links did, the busiest first, then the jobs it took today: as
/// much as fits. `None` when there is nothing to say.
fn links_line(app: &App, names: &Names, w: usize) -> Option<Line<'static>> {
    let d = app.details_of(app.selected_row()?)?;
    let mut links: Vec<_> = (d.network.iter())
        .filter(|n| n.bytes_sent + n.bytes_received > 0)
        .collect();
    links.sort_by_key(|n| std::cmp::Reverse(n.bytes_sent + n.bytes_received));
    let mut parts: Vec<String> = Vec::new();
    for n in links {
        let mut t = format!("↔ {}: ", names.machine(&n.machine));
        if n.compiles + n.fallbacks > 0 {
            t.push_str(&format!("{} compiled there, ", n.compiles));
        }
        if n.fallbacks > 0 {
            t.push_str(&format!("{} fell back, ", n.fallbacks));
        }
        t.push_str(&format!(
            "sent {}, received {}",
            bytes(n.bytes_sent),
            bytes(n.bytes_received)
        ));
        parts.push(t);
    }
    let took: u64 = d.usage.iter().map(|u| u.jobs_received).sum();
    if took > 0 {
        parts.push(format!("took {took} jobs from others today"));
    }
    let mut text = String::new();
    for p in parts {
        let more = if text.is_empty() {
            format!(" {p}")
        } else {
            format!(" │ {p}")
        };
        if !text.is_empty() && fit::width(&text) + fit::width(&more) > w {
            continue;
        }
        text.push_str(&more);
    }
    (!text.is_empty()).then(|| line(vec![Span::styled(text, DIM)], w))
}

/// The jobs' pane's title: the machine, how many builds, what their compiles do and what holds
/// those that wait. The least important goes first where it does not fit (`room`).
fn jobs_title(app: &App, r: &Row, names: &Names, pal: Pal, room: usize) -> Vec<Span<'static>> {
    let mut parts: Vec<(u8, Span<'static>)> = vec![(0, Span::styled(names.row(r), BOLD))];
    let Some(d) = app.details_of(r) else {
        parts.push((0, Span::styled(" · jobs", DIM)));
        return parts.into_iter().map(|(_, s)| s).collect();
    };
    let s = &r.summary;
    if !d.builds.is_empty() {
        let sum = |f: fn(&crate::farm::BuildRow) -> u32| d.builds.iter().map(f).sum::<u32>();
        let (running, remote, queued) = (sum(|b| b.running), sum(|b| b.remote), sum(|b| b.queued));
        let n = d.builds.len();
        let plural = if n == 1 { "" } else { "s" };
        parts.push((2, Span::styled(format!(" · {n} build{plural}"), DIM)));
        let away = if alone(app) {
            String::new()
        } else {
            format!(", {remote} remote")
        };
        parts.push((
            1,
            Span::raw(format!(" · {running} running{away}, {queued} queued")),
        ));
    }
    let served = (d.jobs.iter())
        .filter(|j| j.ended.is_none() && j.state == "served")
        .count();
    if served > 0 {
        parts.push((3, Span::styled(format!(" · {served} for others"), DIM)));
    }
    if let Some(why) = held_by_memory(r, d) {
        parts.push((0, Span::styled(" · ", DIM)));
        parts.push((0, Span::styled(why, pal.fg(Color::Yellow))));
    } else if s.queued > 0 && s.slots_total > 0 && s.slots_in_use >= s.slots_total {
        let all = format!(" · all {} slots busy", s.slots_total);
        parts.push((4, Span::styled(all, DIM)));
    }
    while parts.iter().map(|(_, s)| s.width()).sum::<usize>() > room {
        let Some(least) = parts.iter().map(|(p, _)| *p).max().filter(|p| *p > 0) else {
            break;
        };
        parts.retain(|(p, _)| *p != least);
    }
    parts.into_iter().map(|(_, s)| s).collect()
}

/// This machine is the only one.
fn alone(app: &App) -> bool {
    app.view.as_ref().is_some_and(|v| v.rows.len() == 1)
}

/// The lines of the selected machine's builds and jobs, and which of them are column headers.
#[derive(Default)]
struct JobLines {
    lines: Vec<Line<'static>>,
    heads: Vec<usize>,
}

impl JobLines {
    fn head(&mut self, t: &Table, w: usize) {
        let mut hd = vec![Span::raw("  ")];
        hd.extend(t.header(DIM));
        self.heads.push(self.lines.len());
        self.lines.push(line(hd, w));
    }

    /// The `page` lines from `top` on; the first is always the header of the columns under it.
    fn shown(self, top: usize, page: usize) -> Vec<Line<'static>> {
        let over = (self.heads.iter().rev().find(|h| **h <= top)).map(|h| self.lines[*h].clone());
        let mut out: Vec<Line<'static>> = self.lines.into_iter().skip(top).take(page).collect();
        if let (Some(first), Some(head)) = (out.first_mut(), over) {
            *first = head;
        }
        out
    }
}

/// The selected machine's builds and jobs.
fn jobs_lines(app: &App, r: &Row, names: &Names, pal: Pal, w: usize) -> JobLines {
    let mut out = JobLines::default();
    let Some(d) = app.details_of(r) else {
        let t = if matches!(r.link, Link::Via(_) | Link::Client) {
            "  its jobs show only on machines linked to it".to_string()
        } else if r.link == Link::Stub {
            "  not connected: no jobs to show".to_string()
        } else {
            match app.no_details.as_ref().filter(|(m, _)| *m == r.name) {
                Some((_, why)) => format!("  no jobs to show: {}", names.text(why)),
                None => "  loading…".to_string(),
            }
        };
        out.lines.push(line(vec![Span::styled(t, DIM)], w));
        return out;
    };
    if d.builds.is_empty() && d.jobs.is_empty() {
        out.lines.push(line(
            vec![Span::styled("  idle: no builds, no jobs", DIM)],
            w,
        ));
        return out;
    }
    let avail = w.saturating_sub(2);
    let sep = if w >= 100 { 2 } else { 1 };
    let num = |n: u32| {
        if n == 0 {
            Span::styled("0", DIM)
        } else {
            Span::raw(n.to_string())
        }
    };
    if !d.builds.is_empty() {
        let kept = |i: usize| !(alone(app) && i == COL_REMOTE);
        let cols: Vec<Col> = (BCOLS.into_iter().enumerate())
            .filter(|(i, _)| kept(*i))
            .map(|(_, c)| c)
            .collect();
        let mut t = Table::new(&cols, avail, sep, 7);
        t.widen(avail, &[(0, 32)]);
        out.head(&t, w);
        for (i, b) in d.builds.iter().enumerate() {
            // One checkout's builds stand together under its name, told apart by their dir.
            let again = i > 0 && d.builds[i - 1].origin == b.origin;
            let origin = if !again {
                Span::raw(origin_at(&b.origin, r, names))
            } else if t.shows(COL_DIR) {
                Span::raw("")
            } else {
                Span::styled(format!("  {}", clean(&b.dir)), DIM)
            };
            let num = |n: u32| if b.waits { Span::raw("") } else { num(n) };
            let cells = vec![
                vec![origin],
                vec![Span::styled(clean(&b.dir), DIM)],
                vec![Span::raw(archs(&b.targets))],
                progress(b, pal),
                vec![num(b.running)],
                vec![num(b.remote)],
                vec![num(b.queued)],
                vec![Span::raw(ago(b.elapsed_ms / 1000))],
            ];
            let cells = (cells.into_iter().enumerate())
                .filter(|(i, _)| kept(*i))
                .map(|(_, c)| c)
                .collect();
            let mut s = vec![Span::raw("  ")];
            s.extend(t.row(cells));
            out.lines.push(line(s, w));
        }
    }
    if !d.jobs.is_empty() {
        let picked = app
            .job
            .filter(|id| d.jobs.iter().any(|j| j.id == *id && j.cancellable));
        let mut t = Table::new(&JCOLS, avail, sep, 3);
        t.widen(avail, &JWIDE);
        out.head(&t, w);
        for j in &d.jobs {
            let is = j.cancellable && Some(j.id) == picked;
            let mut s = vec![Span::styled(if is { "▶ " } else { "  " }, BOLD)];
            s.extend(t.row(vec![
                vec![Span::raw(clean(&j.krate))],
                job_state(j, r, names, pal),
                vec![Span::raw(origin_at(&j.origin, r, names))],
                vec![Span::raw(job_time(j))],
                vec![Span::raw(clean(&arch_text(&j.target)))],
                if j.cancellable {
                    vec![Span::raw(format!("#{}", j.id))]
                } else {
                    vec![Span::raw("")]
                },
            ]));
            let mut s = fit::fit(s, w);
            // An ended job is dimmed while it stays (a failure keeps its colour).
            let faded = j.ended.as_ref().is_some_and(|e| e.end.ok() != Some(false));
            for x in &mut s {
                if is {
                    x.style = x.style.add_modifier(Modifier::REVERSED);
                }
                if faded {
                    x.style = x.style.add_modifier(Modifier::DIM);
                }
            }
            out.lines.push(Line::from(s));
        }
    }
    out
}

/// A switch as the detail shows it: `off (set by node-s 3m10s ago)`.
fn switch_words(sw: &Switch, names: &Names) -> String {
    if sw.held {
        return crate::farm::view::switch_text(sw);
    }
    let on = if sw.on { "on" } else { "off" };
    match (&sw.by, sw.ago_secs) {
        (Some(by), Some(a)) => format!("{on} (set by {} {} ago)", names.machine(by), ago(a)),
        (Some(by), None) => format!("{on} (set by {})", names.machine(by)),
        _ => on.to_string(),
    }
}

/// Labelled lines, `w` wide: `  memory      18G of 32G`, a long value wrapped.
struct Labelled {
    out: Vec<Line<'static>>,
    w: usize,
}

impl Labelled {
    const LABEL: usize = 13;

    fn new(w: usize) -> Labelled {
        Labelled { out: vec![], w }
    }

    /// The room a value has on a line.
    fn room(&self) -> usize {
        self.w.saturating_sub(Self::LABEL + 2).max(8)
    }

    fn add(&mut self, label: &str, value: Vec<Span<'static>>) {
        let label = Span::styled(
            format!(
                "  {:<width$}",
                cut(label, Self::LABEL - 1),
                width = Self::LABEL
            ),
            DIM,
        );
        if spans_width(&value) <= self.room() || value.len() != 1 {
            let mut l = vec![label];
            l.extend(value);
            self.out.push(line(l, self.w));
            return;
        }
        let st = value[0].style;
        for (i, part) in wrap(&value[0].content, self.room()).into_iter().enumerate() {
            let lead = if i == 0 {
                label.clone()
            } else {
                Span::raw(" ".repeat(Self::LABEL + 2))
            };
            self.out
                .push(line(vec![lead, Span::styled(part, st)], self.w));
        }
    }

    fn text(&mut self, label: &str, value: String) {
        self.add(label, vec![Span::raw(value)]);
    }
}

/// From this width on the detail has two columns.
const TWO_COLUMNS: usize = 150;

/// The detail pane: how the machine does now, then what it is and has, one labelled line each;
/// side by side where there is room.
fn detail_lines(
    r: &Row,
    names: &Names,
    pal: Pal,
    w: usize,
    mine: Option<&Iface>,
    d: Option<&crate::farm::Details>,
) -> Vec<Line<'static>> {
    if w < TWO_COLUMNS {
        let mut out = detail_now(r, names, pal, w, d);
        out.push(Line::raw(""));
        out.extend(detail_has(r, names, w, mine, d));
        return out;
    }
    let half = w / 2;
    let left = detail_now(r, names, pal, half - 2, d);
    let right = detail_has(r, names, w - half, mine, d);
    let n = left.len().max(right.len());
    let mut right = right.into_iter();
    let mut left = left.into_iter();
    (0..n)
        .map(|_| {
            let l = left.next().unwrap_or_default().spans;
            let mut s = fit::pad(l, half, false);
            s.extend(right.next().unwrap_or_default().spans);
            Line::from(s)
        })
        .collect()
}

/// How the machine does now, its problems first; `d`: its jobs, once they came.
fn detail_now(
    r: &Row,
    names: &Names,
    pal: Pal,
    w: usize,
    d: Option<&crate::farm::Details>,
) -> Vec<Line<'static>> {
    let s = &r.summary;
    let h = Health::of(r);
    let mut kv = Labelled::new(w);
    let room = kv.room();
    let mut state = vec![Span::styled(
        format!("{} {}", h.symbol(), h.word()),
        pal.fg_opt(h.color()),
    )];
    let st = names.text(&r.state);
    if st != h.word() && !st.is_empty() {
        state.push(Span::raw(format!(" · {st}")));
    }
    // A machine that reports does so every second or so: only a silence is news.
    if let Some(a) = r.age_ms.map(|a| a / 1000).filter(|a| *a >= STALE_SECS) {
        state.push(Span::raw(format!(" · last heard {} ago", ago(a))));
    }
    kv.add("state", state);
    for p in &s.problems {
        let (sym, c) = mark(p);
        kv.add(
            if p.is_notice() { "note" } else { "problem" },
            vec![Span::styled(
                format!("{sym} {}", names.text(&p.text)),
                pal.fg_opt(c),
            )],
        );
        kv.text("", format!("→ {}", clean(&p.fix)));
    }
    if r.link == Link::Stub {
        return kv.out;
    }
    let mut slots = format!("{} of {} busy", s.slots_in_use, s.slots_total);
    if s.slots_stopped > 0 {
        slots.push_str(&format!(" ({} stopped)", s.slots_stopped));
    }
    match s.moving_files() {
        0 => {}
        1 => slots.push_str(" · 1 job moving its files"),
        n => slots.push_str(&format!(" · {n} jobs moving their files")),
    }
    if d.is_some_and(|d| held_by_memory(r, d).is_some()) {
        slots.push_str(&format!(" · {}", crate::farm::WAITS_FOR_MEMORY));
    }
    if s.outside_jobs > 0 || s.slots_outside > 0 {
        slots.push_str(&format!(
            " · {} compile{} outside mmrc, taking {}",
            s.outside_jobs,
            if s.outside_jobs == 1 { "" } else { "s" },
            s.slots_outside
        ));
    }
    slots.push_str(&format!(
        " · {} queued · {} of its own jobs, {} for others · {} build{}",
        s.queued,
        s.local_jobs,
        s.served_jobs,
        s.builds,
        if s.builds == 1 { "" } else { "s" }
    ));
    kv.text("slots", slots);
    if let Some(why) = d.and_then(not_sent) {
        kv.text("not sent", why);
    }
    let cpu = match (s.cpu, s.cpu_mmrc) {
        (Some(a), Some(m)) => format!(
            "{a}% busy: mmrc {m}%, other programs {}%",
            a.saturating_sub(m)
        ),
        (Some(a), None) => format!("{a}% busy"),
        _ => "—".into(),
    };
    let heavy = others_heavy(s).then_some(Color::Yellow);
    kv.add("cpu", vec![Span::styled(cpu, pal.fg_opt(heavy))]);
    if let Some(g) = s.gpu {
        kv.text("gpu", format!("{g}% busy, all programs"));
    }
    if let Some(c) = &s.cpu_cores {
        let v: Vec<Option<u32>> = c.iter().map(|&p| Some(u32::from(p))).collect();
        kv.text(
            &format!("cores ({})", c.len()),
            cut(&sparkline(&v, 100), room),
        );
    }
    let mem = match (s.mem_used, s.mem_total) {
        (Some(u), Some(t)) if t > 0 => {
            format!(
                "{} of {} ({}%)",
                bytes(u),
                bytes(t),
                u.saturating_mul(100) / t
            )
        }
        _ => "—".into(),
    };
    let swap = match (s.swap_used, s.swap_total) {
        (Some(u), Some(t)) => format!(" · swap {} of {}", bytes(u), bytes(t)),
        _ => String::new(),
    };
    kv.text("memory", format!("{mem}{swap}"));
    if !r.history.is_empty() {
        let every = crate::farm::book::HISTORY_EVERY.as_secs();
        let span = |n: usize| format!("  last {}m", (n as u64 * every).div_ceil(60));
        let n = r.history.len().min(room.saturating_sub(10).max(1));
        let hist = &r.history[r.history.len() - n..];
        let max = |v: &[Option<u32>]| v.iter().flatten().copied().max().unwrap_or(1);
        let cpu: Vec<Option<u32>> = hist.iter().map(|p| p.cpu.map(u32::from)).collect();
        let sl: Vec<Option<u32>> = hist.iter().map(|p| Some(p.slots)).collect();
        let q: Vec<Option<u32>> = hist.iter().map(|p| Some(p.queue)).collect();
        let sl_max = max(&sl).max(s.slots_total);
        for (label, v, top) in [
            ("cpu trend", &cpu, 100),
            ("slots trend", &sl, sl_max),
            ("queue trend", &q, max(&q)),
        ] {
            kv.add(
                label,
                vec![
                    Span::raw(sparkline(v, top)),
                    Span::styled(span(hist.len()), DIM),
                ],
            );
        }
    }
    kv.out
}

/// What the machine has and is; `mine`: this machine's interface.
fn detail_has(
    r: &Row,
    names: &Names,
    w: usize,
    mine: Option<&Iface>,
    d: Option<&crate::farm::Details>,
) -> Vec<Line<'static>> {
    let s = &r.summary;
    let stub = r.link == Link::Stub;
    let mut kv = Labelled::new(w);
    let list = |v: &[String]| {
        if v.is_empty() {
            "—".to_string()
        } else {
            clean(&v.join(", "))
        }
    };
    if !stub {
        let mut cache = cache(s);
        if let Some(b) = s.cache_budget {
            cache.push_str(&format!(" of {}", bytes(b)));
        }
        if s.cache_counting {
            cache.push_str(" · still counting it");
        }
        if let Some(hp) = s.hit_percent {
            cache.push_str(&format!(" · hit {hp}% today"));
        }
        kv.text("cache", cache);
        let mut saved = format!(
            "today {} (cache hits {}, compiled on peers {}) · {} in all",
            lifetime_text(s.saved_today_secs),
            lifetime_text(s.saved_hits_secs),
            lifetime_text(s.saved_remote_secs),
            lifetime_text(s.saved_total_secs)
        );
        if let Some(d) = crate::daemon::saved::date(s.saved_since) {
            saved.push_str(&format!(" since {d}"));
        }
        kv.text("saved", saved);
        if let Some(u) = &s.storage {
            let held = u
                .store_cap
                .map_or(String::new(), |c| format!(" (held to {})", bytes(c)));
            kv.text(
                "storage",
                format!(
                    "{} of {} ({}) · store {}{held} · pools {} · build {} in {} workspaces",
                    bytes(u.total()),
                    bytes(u.budget),
                    if u.auto { "auto" } else { "set" },
                    bytes(u.store),
                    bytes(u.pools),
                    bytes(u.build),
                    u.workspaces
                ),
            );
        }
    }
    kv.text("disk free", s.disk_free.map_or("—".into(), bytes));
    let link = match &r.link {
        Link::Me => "this machine".to_string(),
        Link::Peer if r.manageable => "a peer: you can act on it".to_string(),
        Link::Peer => "a peer, view only (its remote_admin is off)".to_string(),
        Link::Client => "connects to this machine: view only".to_string(),
        Link::Via(v) => format!("relayed by {}: view only", names.machine(v)),
        Link::Stub => "a configured peer, not connected: only an upgrade works".to_string(),
    };
    kv.text("link", link);
    if let Some(n) = &s.net {
        let mut t = n.long();
        if r.link != Link::Me
            && let Some(l) = net_of(r, mine)
        {
            t.push_str(&format!(" · the link from here: {}", l.short()));
            if l.short() != n.short() {
                t.push_str(" (this machine's end)");
            }
        }
        kv.text("network", clean(&t));
    }
    if let Some(us) = r.rtt_us {
        kv.text("ping", format!("{} there and back", ping_text(us)));
    }
    if let Some(c) = r.costs.as_ref().and_then(super::super::status::costs_text) {
        kv.text("jobs there", c);
    }
    let links = d.map_or(&[][..], |d| &d.network);
    let moved = |n: &&crate::farm::NetRow| n.bytes_sent + n.bytes_received > 0;
    for (i, n) in links.iter().filter(moved).enumerate() {
        kv.text(
            if i == 0 { "moved" } else { "" },
            format!(
                "↔ {}: {}",
                names.machine(&n.machine),
                crate::cli::farm::net_bytes(n)
            ),
        );
    }
    if !stub {
        kv.text(
            "switches",
            format!(
                "serve {} · send {} · remote admin {}",
                switch_words(&s.serve, names),
                switch_words(&s.send, names),
                if s.remote_admin { "on" } else { "off" }
            ),
        );
        if !s.dev.is_empty() {
            kv.text("dev builds", clean(&s.dev));
        }
        if !s.core_kinds.is_empty() || s.low_power {
            let mut cores = clean(&crate::power::kinds_text(&s.core_kinds));
            if s.low_power {
                cores.push_str(" · low power: peers' jobs on its slowest cores");
            }
            kv.text("cores", cores);
        }
        if let Some(e) = &s.estimates {
            kv.text("estimates", crate::cli::farm_printable(e));
        }
    }
    let mut ver = if s.version.is_empty() {
        "—".to_string()
    } else {
        clean(&s.version)
    };
    if !s.build.is_empty() && s.build != s.version {
        ver.push_str(&format!(" (build {})", clean(&s.build)));
    }
    if !stub {
        ver.push_str(&format!(" · running for {}", ago(s.uptime_secs)));
    }
    kv.text("mmrc", ver);
    if !s.host_triple.is_empty() {
        kv.text(
            "platform",
            format!("{} · {}", arch_text(&s.host_triple), clean(&s.host_triple)),
        );
    }
    if !stub {
        kv.text("toolchains", list(&s.toolchains));
        kv.text(
            "targets",
            s.rustup_targets.as_ref().map_or("—".into(), |t| list(t)),
        );
        kv.text("labels", list(&s.labels));
    }
    kv.out
}

/// A problem's symbol and colour: `✕` stops that machine's work, `▲` warns, `·` is only worth
/// knowing.
fn mark(p: &crate::farm::Problem) -> (&'static str, Option<Color>) {
    if p.is_notice() {
        ("·", None)
    } else if severe(&p.code) {
        ("✕", Some(Color::Red))
    } else {
        ("▲", Some(Color::Yellow))
    }
}

/// Whether `p` is the notice on what a machine is missing ([`crate::buildtools`]).
fn asks(p: &crate::farm::Problem) -> bool {
    p.code == crate::buildtools::MISSING
}

/// The problems of `rows` as they are now, those that stop a machine's work first, else in the
/// table's order: the machine, the problem and its fix on one line when they fit, else both
/// wrapped, the fix on lines of its own. A machine that several can't reach is said once.
fn problem_lines(rows: &[&Row], names: &Names, pal: Pal, w: usize) -> Vec<Vec<Line<'static>>> {
    let mut all: Vec<(String, &crate::farm::Problem)> = Vec::new();
    let mut away: Vec<&str> = Vec::new();
    for r in rows {
        // What is only worth knowing is in the machine's detail, but for what waits for a yes.
        let shown = |p: &&crate::farm::Problem| !p.is_notice() || asks(p);
        for p in r.summary.problems.iter().filter(shown) {
            if p.code == crate::farm::book::UNREACHABLE
                && let Some((peer, _)) = p.text.split_once(": ")
                && peer.starts_with("peer ")
            {
                if away.contains(&peer) {
                    continue;
                }
                away.push(peer);
            }
            all.push((names.row(r), p));
        }
    }
    all.sort_by_key(|(_, p)| (p.is_notice(), !severe(&p.code)));
    let mw = 20.min(w / 5);
    let lead = 4 + mw + 1;
    let tw = w.saturating_sub(lead).max(8);
    let mut out = Vec::new();
    for (m, p) in all {
        let (sym, col) = mark(p);
        let text = names.text(&p.text);
        let fix = match crate::buildtools::offered(p).is_empty() {
            true => clean(&p.fix),
            false => "Install? Press i".to_string(),
        };
        let mut first = vec![
            Span::raw("  "),
            Span::styled(sym, pal.fg_opt(col)),
            Span::raw(" "),
        ];
        first.extend(fit::pad(vec![Span::raw(fit::cut_mid(&m, mw))], mw, false));
        first.push(Span::raw(" "));
        if fit::width(&text) + 4 + fit::width(&fix) <= tw {
            first.push(Span::raw(text));
            first.push(Span::styled("  → ", DIM));
            first.push(Span::raw(fix));
            out.push(vec![line(first, w)]);
            continue;
        }
        let mut lines = Vec::new();
        let gap = " ".repeat(lead.min(w));
        for (i, t) in wrap(&text, tw).into_iter().enumerate() {
            let mut s = if i == 0 {
                std::mem::take(&mut first)
            } else {
                vec![Span::raw(gap.clone())]
            };
            s.push(Span::raw(t));
            lines.push(line(s, w));
        }
        for (i, t) in wrap(&fix, tw - 2).into_iter().enumerate() {
            let arrow = if i == 0 { "→ " } else { "  " };
            lines.push(line(
                vec![
                    Span::raw(gap.clone()),
                    Span::styled(arrow, DIM),
                    Span::raw(t),
                ],
                w,
            ));
        }
        out.push(lines);
    }
    out
}

/// A text pane's lines (wrapped or cut to `w`).
pub(super) fn text_rows(text: &[String], w: usize, wrapped: bool) -> Vec<String> {
    let w = w.max(1);
    let mut out = Vec::new();
    for l in text {
        let l = clean(l);
        if wrapped {
            out.extend(wrap(&l, w));
        } else {
            out.push(cut(&l, w));
        }
    }
    out
}

/// One key hint: the key in reverse video, its word after it.
fn hint(k: &str, what: &str) -> Vec<Span<'static>> {
    vec![
        Span::styled(k.to_string(), REV.add_modifier(Modifier::BOLD)),
        Span::raw(format!(" {what}")),
    ]
}

/// The key line: the keys that do something now, as many as fit (by importance), `? help` and
/// `q quit` always.
fn keys_line(app: &App, w: usize) -> Line<'static> {
    // (key, word, importance)
    let keys: Vec<(&str, &str, u8)> = if app.help {
        vec![
            (
                "→",
                if app.help_words {
                    "the keys"
                } else {
                    "what the words mean"
                },
                1,
            ),
            ("Esc", "close help", 0),
        ]
    } else if app.typing {
        vec![
            ("⏎", "keep filter", 0),
            ("Esc", "clear", 0),
            ("⌫", "erase", 1),
        ]
    } else if app.confirm.is_some() {
        vec![("y", "do it", 0), ("any other key", "cancel", 0)]
    } else if matches!(app.pane, Pane::Text(..)) {
        vec![
            ("?", "help", 0),
            ("↑↓", "scroll", 1),
            ("PgUp/PgDn", "page", 2),
            ("Home/End", "start/end", 4),
            ("w", if app.wrap { "cut lines" } else { "wrap lines" }, 3),
            ("Esc", "back", 1),
            ("q", "quit", 0),
        ]
    } else if app.view.is_none() {
        vec![("?", "help", 0), ("q", "quit", 0)]
    } else {
        let r = app.selected_row();
        let many = !alone(app);
        let detail = app.pane == Pane::Detail;
        let old = r.is_some_and(|r| {
            r.manageable && r.link != Link::Me && Health::of(r) == Health::Outdated
        });
        let more = if detail {
            app.detail_max.get()
        } else {
            app.jobs_max.get()
        };
        let sw = |on: bool, off: &'static str, back: &'static str| if on { off } else { back };
        let serve = r.is_none_or(|r| r.summary.serve.on);
        let send = r.is_none_or(|r| r.summary.send.on);
        let mut k = vec![("?", "help", 0)];
        if many {
            k.push(("↑↓", "select", 1));
        }
        k.push(("⏎", if detail { "jobs" } else { "detail" }, 2));
        if more > 0 {
            k.push(("PgDn", "scroll", 4));
        }
        if old {
            k.push(("u", "upgrade", 3));
        }
        if !detail && !app.cancellable().is_empty() {
            k.push(("Tab", "pick a job", 10));
            if app.job.is_some() {
                k.push(("c", "cancel it", 3));
            }
        }
        k.push(("d", "doctor", 5));
        k.push(("l", "log", 6));
        if many {
            k.push(("/", "filter", 8));
            k.push(("o", "sort", 9));
        }
        k.push(("p", if app.paused { "resume" } else { "pause" }, 7));
        if let Some(on) = r.filter(|r| r.manageable).and_then(super::fast) {
            k.push(("f", sw(on, "fast off", "fast on"), 8));
        }
        if many {
            k.push(("s", sw(serve, "serve off", "serve on"), 11));
            k.push(("x", sw(send, "send off", "send on"), 12));
        }
        k.push(("q", "quit", 0));
        k
    };
    let mut order: Vec<usize> = (0..keys.len()).collect();
    order.sort_by_key(|&i| keys[i].2);
    let mut keep = vec![false; keys.len()];
    let mut used = 1;
    for i in order {
        let n = fit::width(keys[i].0) + 1 + fit::width(keys[i].1) + 2;
        if used + n > w {
            break;
        }
        used += n;
        keep[i] = true;
    }
    let mut spans = vec![Span::raw(" ")];
    for (i, (k, what, _)) in keys.iter().enumerate() {
        if keep[i] {
            spans.extend(hint(k, what));
            spans.push(Span::raw("  "));
        }
    }
    line(spans, w)
}

/// The message line: a question waiting for `y`, the filter being typed, or what the last
/// key or request did (`✓` done, `✕` failed).
fn message_line(app: &App, names: &Names, pal: Pal, w: usize) -> Option<Line<'static>> {
    if app.typing {
        let n = app.rows().len();
        return Some(line(
            vec![
                Span::styled(" filter ", REV.add_modifier(Modifier::BOLD)),
                Span::raw(format!(" {}", clean(&app.filter))),
                Span::styled("▏", BOLD),
                Span::styled(format!("  {n} shown · name, state, label or arch"), DIM),
            ],
            w,
        ));
    }
    if app.confirm.is_some() {
        return Some(line(
            vec![
                Span::styled(
                    " ? ",
                    pal.fg(Color::Yellow)
                        .add_modifier(Modifier::REVERSED | Modifier::BOLD),
                ),
                Span::styled(format!(" {}", names.text(&app.message)), BOLD),
            ],
            w,
        ));
    }
    if !app.message.is_empty() {
        let (sym, st) = match app.tone {
            Tone::Good => ("✓ ", pal.fg(Color::Green)),
            Tone::Bad => ("✕ ", pal.fg(Color::Red)),
            Tone::Info => ("", Style::new()),
        };
        return Some(line(
            vec![
                Span::raw(" "),
                Span::styled(sym, st.add_modifier(Modifier::BOLD)),
                Span::styled(names.text(&app.message), st),
            ],
            w,
        ));
    }
    if !app.filter.is_empty() {
        return Some(line(
            vec![Span::styled(
                format!(
                    " filter “{}”: {} shown · / changes it · Esc clears it",
                    clean(&app.filter),
                    app.rows().len()
                ),
                DIM,
            )],
            w,
        ));
    }
    None
}

/// The help's lines: the keys and symbols, or (`words`) what the figures and words mean. Each
/// page fits a screen of 80×24.
fn help_lines(words: bool, pal: Pal) -> Vec<Line<'static>> {
    let head = |t: &str| Line::from(Span::styled(t.to_string(), BOLD));
    let key = |k: &str, what: &str| {
        Line::from(vec![
            Span::styled(
                format!("  {k:<12}"),
                pal.fg(Color::Cyan).add_modifier(Modifier::BOLD),
            ),
            Span::raw(what.to_string()),
        ])
    };
    let syms = |list: &[(Health, &str)]| {
        let mut s = vec![Span::raw(" ")];
        for (h, what) in list {
            s.push(Span::raw(" "));
            s.push(Span::styled(h.symbol(), pal.fg_opt(h.color())));
            s.push(Span::raw(format!(" {what} ")));
        }
        Line::from(s)
    };
    if words {
        return vec![
            key("SLOTS", "compiles at once: busy / all, + jobs moving files"),
            key("QUEUED", "compiles waiting there for a slot or for memory"),
            key(
                "CPU",
                "█ mmrc's compiles  ▒ other programs  ▓ either  · idle",
            ),
            key("", "yellow: other programs keep over half of it busy"),
            key("HIT", "compiles answered from the cache today, of 100"),
            key("DEV", "fast development builds (fast*: with settings)"),
            key(
                "NET  LINK",
                "the slower end's network, and how jobs get there",
            ),
            key("PING", "a round trip there from here, over the last 10 s"),
            key("DISK", "free on the drive its cache is on"),
            key("dim rows", "told by another machine: view only"),
            Line::raw(""),
            key("running", "compiles on this machine"),
            key("remote", "sent to the machine named, which compiles it"),
            key(
                "queued",
                "waits here; ⏎ says why it is not sent (\"not sent\")",
            ),
            key("served", "compiled here for another machine"),
            key(
                "following",
                "waits for another build's compile of the same thing",
            ),
            key("fell back", "sent away, then compiled here after all"),
            key(
                "outside mmrc",
                "a compile no mmrc ran; it takes slots all the same",
            ),
            Line::raw(""),
            key(
                "~64% ~2m left",
                "a guess from the last builds of the same command",
            ),
            key("saved", "compile time the cache and other machines spared,"),
            key("", "less what fetching, sending and waiting took"),
        ];
    }
    vec![
        head("Look"),
        key("↑ ↓  j k", "select a machine (a click does too)"),
        key("⏎  ← →", "its detail, or back to its jobs"),
        key("PgUp PgDn", "scroll what is below it (the wheel does too)"),
        key("/  Esc", "filter the machines, show them all again"),
        key("o  g", "sort, group the machines"),
        key("l  d", "its log, its doctor report"),
        key("p", "pause the screen, or go on"),
        key(
            "q",
            if cfg!(unix) {
                "quit (Ctrl-Z suspends)"
            } else {
                "quit"
            },
        ),
        Line::raw(""),
        head("Act on the selected machine (* asks first)"),
        key("s", "stop* or start taking other machines' jobs"),
        key("x", "stop* or start sending its own jobs out"),
        key("f  F", "fast development builds: there, on every machine*"),
        key(
            "Tab  c",
            "pick a job it runs for another machine, cancel it*",
        ),
        key("t  r", "clean up its storage now, read its config again"),
        key("i", "install what it is missing for your commands*"),
        key(
            "R  C  u",
            "restart its daemon*, clear its cache*, upgrade it*",
        ),
        Line::raw(""),
        syms(&[
            (Health::Ok, "ok"),
            (Health::Problem, "a problem"),
            (Health::Offline, "offline or failed"),
            (Health::Stale, "lost or starting"),
        ]),
        syms(&[
            (Health::Off, "serve or send off"),
            (Health::Outdated, "older or newer mmrc"),
            (Health::Upgrading, "upgrading"),
        ]),
    ]
}

/// The help, over the screen.
fn help_overlay(app: &App, pal: Pal, f: &mut Frame, area: Rect) {
    let lines = help_lines(app.help_words, pal);
    // Both pages take the same room, so turning them moves nothing.
    let most = lines.len().max(help_lines(!app.help_words, pal).len());
    let w = area.width.min(72);
    let h = (most as u16 + 2).min(area.height);
    let x = area.x + (area.width - w) / 2;
    let y = area.y + (area.height - h) / 2;
    let r = Rect::new(x, y, w, h);
    f.render_widget(Clear, r);
    let title = if app.help_words {
        " Help 2/2 · what the words mean "
    } else {
        " Help 1/2 · keys "
    };
    let turn = if app.help_words {
        "← the keys"
    } else {
        "→ what the words mean"
    };
    let scroll = if usize::from(h) < lines.len() + 2 {
        " · ↑↓ scroll"
    } else {
        ""
    };
    let block = Block::new()
        .borders(Borders::ALL)
        .border_style(DIM)
        .title(Line::from(Span::styled(
            title,
            BOLD.remove_modifier(Modifier::DIM),
        )))
        .title_bottom(Line::from(format!(" {turn}{scroll} · Esc closes ")));
    let inner = block.inner(r);
    f.render_widget(block, r);
    let page = usize::from(inner.height);
    let max = lines.len().saturating_sub(page);
    let top = app.help_scroll.min(max);
    app.help_max.set(max);
    let iw = usize::from(inner.width);
    let shown: Vec<Line<'static>> = lines
        .into_iter()
        .skip(top)
        .take(page)
        .map(|l| line(l.spans, iw))
        .collect();
    f.render_widget(Paragraph::new(shown), inner);
}

/// Draw `app` into `f`.
pub(super) fn draw(app: &App, f: &mut Frame) {
    let area = f.area();
    app.table_at.set((0, 0));
    app.table_max.set(0);
    app.table_keys.borrow_mut().clear();
    if area.width < MIN_W || area.height < MIN_H {
        let msg = format!(
            "mmrc top: make the window larger ({}×{} at least)",
            MIN_W, MIN_H
        );
        let lines: Vec<Line> = wrap(&msg, usize::from(area.width))
            .into_iter()
            .map(|l| Line::from(cut(&l, usize::from(area.width))))
            .collect();
        f.render_widget(Paragraph::new(lines), area);
        return;
    }
    let w = usize::from(area.width);
    let h = usize::from(area.height);
    let pal = Pal(app.color);
    let names = Names::new(app.view.as_ref());
    let selected = app.selected_row();
    // The bottom: a line for what was said last (else what the selected machine's links did)
    // and the keys; on a short screen one line, where what was said wins.
    let two = h >= 12;
    let bottom_h = if two { 2 } else { 1 };
    let mut y = area.y;
    let put = |f: &mut Frame, y: u16, hgt: usize, lines: Vec<Line<'static>>| {
        let r = Rect::new(area.x, y, area.width, hgt as u16);
        f.render_widget(Paragraph::new(lines), r);
    };
    put(f, y, 1, vec![header(app, &names, pal, w)]);
    y += 1;
    let body_h = h - 1 - bottom_h;
    // The sections, top to bottom: the machines, their problems, the selected machine's
    // jobs (or its detail, or a text). Their heights first.
    let mt = machine_table(app, &names, pal, w);
    let text = matches!(app.pane, Pane::Text(..));
    let detail = app.pane == Pane::Detail && selected.is_some();
    let mine = app.view.as_ref().and_then(crate::farm::view::my_net);
    // Every machine's problems, a filter or not; a text takes the room, and a detail lists its
    // machine's own.
    let problems = if text || app.view.is_none() {
        Vec::new()
    } else {
        let mut rows = app.ordered(false);
        if detail {
            let own = selected.map(super::row_key);
            rows.retain(|r| Some(super::row_key(r)) != own);
        }
        problem_lines(&rows, &names, pal, w)
    };
    let lower = text || selected.is_some();
    let table_want = 1 + usize::from(mt.header.is_some()) + mt.body.len().max(1);
    let prob_lines: usize = problems.iter().map(Vec::len).sum();
    let prob_want = if problems.is_empty() {
        0
    } else {
        1 + prob_lines
    };
    // The table takes what it needs, leaving the panes under it room: a third of the screen
    // under a detail or a text, two fifths under the jobs, however many jobs there are (the
    // table's height moves only with the machines and the problems).
    let table_cap = if !lower {
        body_h.saturating_sub(prob_want.min(4))
    } else if text || detail {
        body_h / 3
    } else {
        body_h.saturating_sub((body_h * 2 / 5).max(3) + prob_want.min(4))
    };
    let table_h = table_want.min(table_cap.max(4)).min(body_h);
    let rem = body_h - table_h;
    // The problems come before the pane under them, which keeps its title and a third of the
    // room.
    let (prob_h, lower_h) = if prob_want == 0 {
        (0, if lower { rem } else { 0 })
    } else if !lower {
        (prob_want.min(rem), 0)
    } else {
        let p = prob_want.min(rem.saturating_sub((rem / 3).max(3)));
        let p = if p >= 2 { p } else { 0 };
        (p, rem - p)
    };
    // The machine table, scrolled to keep the selected row (and its group title) shown, unless
    // the wheel moved it.
    if table_h > 0 {
        let fixed = 1 + usize::from(mt.header.is_some());
        let visible = table_h.saturating_sub(fixed).max(1);
        let mut top = app.table_top.get();
        if let Some(l) = mt.selected.filter(|_| !app.table_free) {
            let title = l > 0 && mt.keys[l - 1].is_none();
            let want = if title { l - 1 } else { l };
            if want < top {
                top = want;
            }
            if l >= top + visible {
                top = l + 1 - visible;
            }
        }
        let max = mt.body.len().saturating_sub(visible);
        top = top.min(max);
        app.table_top.set(top);
        app.table_max.set(max);
        app.table_page.set(visible);
        let right = range(top, visible, mt.body.len());
        let mut lines = vec![section(mt.title, right, w)];
        if table_h > 1 {
            lines.extend(mt.header);
        }
        app.table_at.set((y + fixed as u16, visible as u16));
        *app.table_keys.borrow_mut() = mt.keys.into_iter().skip(top).take(visible).collect();
        lines.extend(mt.body.into_iter().skip(top).take(visible));
        put(f, y, table_h, lines);
        y += table_h as u16;
    }
    // The problems: whole ones, as many as fit (of the first, what fits).
    if prob_h > 0 {
        let n = problems.len();
        let own = selected.map(super::row_key).filter(|_| detail);
        // The notices come last, and are no problems.
        let notes = (app.ordered(false).iter())
            .filter(|r| Some(super::row_key(r)) != own)
            .flat_map(|r| &r.summary.problems)
            .filter(|p| asks(p))
            .count();
        let mut room = prob_h - 1;
        let mut shown: Vec<Line<'static>> = Vec::new();
        let mut count = 0;
        for p in problems {
            if p.len() > room && count > 0 {
                break;
            }
            let take = p.len().min(room);
            room -= take;
            shown.extend(p.into_iter().take(take));
            count += 1;
        }
        let mut t = match n.saturating_sub(notes) {
            0 => vec![
                Span::styled("Missing", Style::new().add_modifier(Modifier::BOLD)),
                Span::styled(format!(" {n}"), DIM),
            ],
            real => vec![
                Span::styled(
                    "Problems",
                    pal.fg(Color::Yellow).add_modifier(Modifier::BOLD),
                ),
                Span::styled(format!(" {real}"), DIM),
            ],
        };
        if detail {
            t.push(Span::styled(" on other machines", DIM));
        }
        let more = (count < n).then(|| format!("{} more: ⏎ on its machine", n - count));
        let mut lines = vec![section(t, more, w)];
        lines.extend(shown);
        put(f, y, prob_h, lines);
        y += prob_h as u16;
    }
    // The lower pane.
    let page = lower_h.saturating_sub(1);
    app.jobs_page.set(page);
    let lines = match (&app.pane, selected) {
        _ if lower_h == 0 => Vec::new(),
        (Pane::Text(title, text), _) => {
            let page = page.max(1);
            let rows = text_rows(text, w.saturating_sub(1), app.wrap);
            app.text_page.set(page);
            app.text_total.set(rows.len());
            let end = rows.len() - app.text_scroll.min(rows.len().saturating_sub(page));
            let start = end.saturating_sub(page);
            let t = vec![Span::styled(names.text(title), BOLD)];
            let mut l = vec![section(t, range(start, page, rows.len()), w)];
            if rows.is_empty() {
                l.push(Line::from(Span::styled("  nothing to show", DIM)));
            }
            l.extend(rows[start..end].iter().map(|s| Line::from(format!(" {s}"))));
            l
        }
        (Pane::Detail, Some(r)) => {
            let content = detail_lines(r, &names, pal, w, mine, app.details_of(r));
            let max = content.len().saturating_sub(page);
            app.detail_max.set(max);
            let top = app.detail_scroll.min(max);
            let t = vec![
                Span::styled(names.row(r), BOLD),
                Span::styled(" · detail", DIM),
            ];
            let mut l = vec![section(t, range(top, page, content.len()), w)];
            l.extend(content.into_iter().skip(top).take(page));
            l
        }
        (Pane::Jobs, Some(r)) => {
            let content = jobs_lines(app, r, &names, pal, w);
            let all = content.lines.len();
            let max = all.saturating_sub(page);
            app.jobs_max.set(max);
            let top = app.jobs_scroll.min(max);
            let right = range(top, page, all);
            let room = w.saturating_sub(right.as_ref().map_or(0, |r| fit::width(r) + 3) + 4);
            let t = jobs_title(app, r, &names, pal, room);
            let mut l = vec![section(t, right, w)];
            l.extend(content.shown(top, page));
            l
        }
        _ => Vec::new(),
    };
    put(f, y, lower_h, lines);
    // Last: the keys say what scrolls.
    let said = message_line(app, &names, pal, w);
    let bottom = if two {
        let said = said.or_else(|| links_line(app, &names, w).filter(|_| !text));
        vec![said.unwrap_or_default(), keys_line(app, w)]
    } else {
        vec![said.unwrap_or_else(|| keys_line(app, w))]
    };
    put(f, area.y + (h - bottom_h) as u16, bottom_h, bottom);
    if app.help {
        help_overlay(app, pal, f, area);
    }
}
