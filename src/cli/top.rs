//! `mmrc top`: the farm monitor's terminal UI, and `mmrc top
//! --json` (one JSON snapshot per second, NDJSON). Layout ([`draw`]): the farm's totals and
//! how it is, the machine table (sortable, `/` filter, grouped by label), the
//! problems as they are now, the selected machine's jobs (oldest first, an ended one for a few
//! seconds with its outcome) or its detail, log or doctor report, a line for messages and the
//! keys that work now; `?` shows the help. It fits any terminal size (columns drop by priority,
//! names are cut with `…`), honours `NO_COLOR`, pauses with `p`, and reconnects by itself when
//! its daemon restarts.

mod draw;
mod fit;

use super::farm::{ask, view};
use crate::farm::book::{FarmView, Link, Row};
use crate::farm::{Action, Details, FarmControl, FarmControlReply};
use ratatui::Frame;
use ratatui::crossterm::event::{
    self, Event, KeyCode, KeyEventKind, KeyModifiers, MouseButton, MouseEventKind,
};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How often the view is fetched.
const REFRESH: Duration = Duration::from_secs(1);
/// How long the screen may take to show what came: it wakes this often, a key at once.
const TICK: Duration = Duration::from_millis(250);
/// How often the daemon is asked while it refuses this mmrc (another version).
const REFUSED_EVERY: Duration = Duration::from_secs(10);
/// How long a message stays (a failure's longer), unless a question waits.
const MESSAGE_FOR: Duration = Duration::from_secs(10);
const FAILURE_FOR: Duration = Duration::from_secs(30);
/// How often the machines change places when sorted by a figure that never stands still.
const RESORT: Duration = Duration::from_secs(10);

/// The table's order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sort {
    Name,
    Cpu,
    Queue,
    Problems,
}

impl Sort {
    fn next(self) -> Sort {
        match self {
            Sort::Name => Sort::Cpu,
            Sort::Cpu => Sort::Queue,
            Sort::Queue => Sort::Problems,
            Sort::Problems => Sort::Name,
        }
    }
    fn word(self) -> &'static str {
        match self {
            Sort::Name => "name",
            Sort::Cpu => "cpu",
            Sort::Queue => "queued",
            Sort::Problems => "problems",
        }
    }
}

/// What the lower pane shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Pane {
    /// The selected machine's jobs and builds.
    Jobs,
    /// Its detail: state, switches, figures, history, version and toolchain matrix.
    Detail,
    /// A text (its log, its doctor report) with a title.
    Text(String, Vec<String>),
}

/// An action waiting for `y`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Pending {
    Act(String, Action),
    Upgrade(String),
}

/// What the UI asks the daemon for, off the UI thread.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Request {
    Act(String, Action),
    Upgrade(String),
    Log(String),
    Doctor(String),
}

/// Whether machine `r`'s development builds are fast ones ([`crate::dev`]); `None`: it doesn't say.
fn fast(r: &Row) -> Option<bool> {
    let dev = &r.summary.dev;
    (!dev.is_empty()).then(|| dev.starts_with("fast"))
}

fn switch_fast(on: bool) -> Action {
    Action::Dev(if on { "on" } else { "off" }.into())
}

impl Request {
    /// Which requests it waits behind: the machine it is about, and whether it only fetches a
    /// text.
    fn lane(&self) -> (String, bool) {
        match self {
            Request::Act(m, _) | Request::Upgrade(m) => (m.clone(), false),
            Request::Log(m) | Request::Doctor(m) => (m.clone(), true),
        }
    }
}

/// What the message line says: news, something done, something that failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tone {
    Info,
    Good,
    Bad,
}

/// The UI's state.
pub struct App {
    pub view: Option<FarmView>,
    pub error: Option<String>,
    /// The daemon refuses this mmrc (another version): asked again more rarely.
    pub refused: bool,
    /// When the last view came (the header's freshness).
    pub last_ok: Option<Instant>,
    /// The selected machine's [`row_key`] (its node id: names are for display);
    /// empty until one is picked (the first row then).
    pub selected: String,
    pub sort: Sort,
    pub filter: String,
    pub typing: bool,
    pub group: bool,
    pub details: Option<(String, Details)>,
    /// The machine whose details could not be had the last time, and why.
    pub no_details: Option<(String, String)>,
    pub pane: Pane,
    pub message: String,
    pub tone: Tone,
    /// The requests not answered yet, with the message each was sent under.
    pub asked: Vec<(Request, String)>,
    pub confirm: Option<Pending>,
    pub color: bool,
    pub quit: bool,
    /// Ctrl-Z: give the terminal back and stop.
    pub suspend: bool,
    /// The screen is frozen (`p`): new views wait.
    pub paused: bool,
    /// The help is shown (`?`): its second page or the first, scrolled this many lines.
    pub help: bool,
    pub help_words: bool,
    pub help_scroll: usize,
    /// A text pane's long lines wrap (`w`) rather than being cut.
    pub wrap: bool,
    /// The job `c` cancels, picked with Tab; `None`: the first cancellable one.
    pub job: Option<u64>,
    /// How many lines above its end a text pane shows (past its top: its top).
    pub text_scroll: usize,
    /// The detail pane's first line shown.
    pub detail_scroll: usize,
    /// The first line shown of the builds and jobs.
    pub jobs_scroll: usize,
    /// The order of the machines when sorted by CPU or queue ([`row_key`]s), and since when: it
    /// is kept for [`RESORT`], so rows do not change places with every report.
    order: Vec<String>,
    order_at: Option<Instant>,
    /// The wheel moved the machine table: the selected row may be off screen until a key.
    table_free: bool,
    /// As the last draw had them: the first table line drawn (the selected row
    /// stays on screen), the table's rows on screen, the text pane's height and line count,
    /// how far the help, the detail pane and the jobs scroll, that pane's lines on screen, the
    /// screen's lines the table takes, and the machine ([`row_key`]) on each of them.
    table_at: Cell<(u16, u16)>,
    table_keys: RefCell<Vec<Option<String>>>,
    table_max: Cell<usize>,
    table_top: Cell<usize>,
    table_page: Cell<usize>,
    text_page: Cell<usize>,
    text_total: Cell<usize>,
    help_max: Cell<usize>,
    detail_max: Cell<usize>,
    jobs_max: Cell<usize>,
    jobs_page: Cell<usize>,
}

/// A row's identity in the UI: its node id (hex), or its name when the node is not known (a
/// stub of a peer never heard).
pub fn row_key(r: &Row) -> String {
    if r.summary.node == [0; 16] {
        format!("name:{}", r.name)
    } else {
        r.summary.node.iter().map(|b| format!("{b:02x}")).collect()
    }
}

impl App {
    pub fn new(color: bool) -> App {
        App {
            view: None,
            error: None,
            refused: false,
            last_ok: None,
            selected: String::new(),
            sort: Sort::Name,
            filter: String::new(),
            typing: false,
            group: false,
            details: None,
            no_details: None,
            pane: Pane::Jobs,
            message: String::new(),
            tone: Tone::Info,
            asked: Vec::new(),
            confirm: None,
            color,
            quit: false,
            suspend: false,
            paused: false,
            help: false,
            help_words: false,
            help_scroll: 0,
            wrap: false,
            job: None,
            text_scroll: 0,
            detail_scroll: 0,
            jobs_scroll: 0,
            order: Vec::new(),
            order_at: None,
            table_free: false,
            table_at: Cell::new((0, 0)),
            table_keys: RefCell::new(Vec::new()),
            table_max: Cell::new(0),
            table_top: Cell::new(0),
            table_page: Cell::new(10),
            text_page: Cell::new(10),
            text_total: Cell::new(0),
            help_max: Cell::new(usize::MAX),
            detail_max: Cell::new(usize::MAX),
            jobs_max: Cell::new(0),
            jobs_page: Cell::new(1),
        }
    }

    /// The details of `machine` came: kept back while paused, but for a machine selected since.
    pub fn got_details(&mut self, machine: String, d: Details) {
        let shown = |m: &str| self.selected_name().is_some_and(|s| s == m);
        let held = self.details.as_ref().is_some_and(|(m, _)| shown(m));
        if !self.paused || (!held && shown(&machine)) {
            self.no_details.take_if(|(m, _)| *m == machine);
            self.details = Some((machine, d));
        }
    }

    /// The details of `machine` could not be had, for `why`: the ones held are of a moment gone,
    /// so they go. Kept back while paused, and while this machine's daemon does not answer (the
    /// last figures stay then, and the header says so). `unasked`: that daemon is what did not
    /// answer, just after it gave a view: once is no reason to drop them (it may restart).
    pub fn no_details(&mut self, machine: String, why: String, unasked: bool) {
        if self.paused || self.error.is_some() {
            return;
        }
        let again = (self.no_details.as_ref()).is_some_and(|(m, _)| *m == machine);
        if !unasked || again {
            self.details.take_if(|(m, _)| *m == machine);
        }
        self.no_details = Some((machine, why));
    }

    /// The details held of row `r`, while it has a session (a stub's are of one gone).
    fn details_of(&self, r: &Row) -> Option<&Details> {
        self.details
            .as_ref()
            .filter(|(m, _)| *m == r.name && r.link != Link::Stub)
            .map(|(_, d)| d)
    }

    /// A new view came (kept back while paused).
    pub fn got_view(&mut self, v: anyhow::Result<FarmView>) {
        if self.paused {
            return;
        }
        match v {
            Ok(v) => {
                self.view = Some(v);
                self.error = None;
                self.last_ok = Some(Instant::now());
                if self.order_at.is_none_or(|t| t.elapsed() >= RESORT) {
                    self.resort();
                }
            }
            Err(e) => {
                self.refused = crate::reexec::refused_by(&e).is_some();
                self.error = Some(format!("{e:#}"));
            }
        }
    }

    /// Take the machines' order from their figures now ([`App::order`]).
    fn resort(&mut self) {
        self.order.clear();
        self.order = (self.ordered(false).into_iter()).map(row_key).collect();
        self.order_at = Some(Instant::now());
    }

    /// Seconds since the last view came.
    fn data_age(&self) -> Option<u64> {
        self.last_ok.map(|t| t.elapsed().as_secs())
    }

    /// The rows shown, in order: filtered (name, state, label, arch), sorted, grouped.
    pub fn rows(&self) -> Vec<&Row> {
        self.ordered(true)
    }

    /// Every row in the table's order, `filtered` by the filter or not.
    pub fn ordered(&self, filtered: bool) -> Vec<&Row> {
        let Some(v) = &self.view else {
            return Vec::new();
        };
        let f = if filtered {
            self.filter.to_lowercase()
        } else {
            String::new()
        };
        let names = fit::Names::new(Some(v));
        let mut rows: Vec<&Row> = v
            .rows
            .iter()
            .filter(|r| {
                f.is_empty()
                    || r.name.to_lowercase().contains(&f)
                    || names.row(r).to_lowercase().contains(&f)
                    || r.state.to_lowercase().contains(&f)
                    || r.summary
                        .labels
                        .iter()
                        .any(|l| l.to_lowercase().contains(&f))
                    || crate::farm::arch_text(&r.summary.host_triple)
                        .to_lowercase()
                        .contains(&f)
            })
            .collect();
        let name = |r: &Row| names.row(r).to_lowercase();
        // The most first; the order kept, if one is ([`App::resort`]), a newcomer after it.
        let most = |r: &Row| {
            let figure = match self.sort {
                Sort::Cpu => u64::from(r.summary.cpu.unwrap_or(0)),
                _ => u64::from(r.summary.queued),
            };
            let at = (!self.order.is_empty())
                .then(|| self.order.iter().position(|k| *k == row_key(r)))
                .flatten();
            (at.unwrap_or(self.order.len()), u64::MAX - figure, name(r))
        };
        match self.sort {
            Sort::Name => rows.sort_by_cached_key(|r| name(r)),
            Sort::Cpu | Sort::Queue => rows.sort_by_cached_key(|r| most(r)),
            Sort::Problems => rows.sort_by_cached_key(|r| {
                let n = r.summary.problems.iter().filter(|p| !p.is_notice()).count();
                (usize::MAX - n, name(r))
            }),
        }
        // This machine first, always.
        rows.sort_by_key(|r| r.link != Link::Me);
        if self.group {
            rows.sort_by_key(|r| r.summary.labels.first().cloned().unwrap_or_default());
        }
        rows
    }

    /// The selected row: the one picked, if it is still shown (never another
    /// machine in its place); the first row before anything was picked.
    fn selected_row(&self) -> Option<&Row> {
        let rows = self.rows();
        if self.selected.is_empty() {
            return rows.first().copied();
        }
        rows.iter().find(|r| row_key(r) == self.selected).copied()
    }

    /// The selected machine's name (as the view and the daemon know it).
    pub fn selected_name(&self) -> Option<String> {
        self.selected_row().map(|r| r.name.clone())
    }

    /// A row's name as shown ([`fit::Names`]).
    fn shown(&self, r: &Row) -> String {
        fit::Names::new(self.view.as_ref()).row(r)
    }

    /// Select the row named `name` (if shown).
    #[cfg(test)]
    pub fn select_name(&mut self, name: &str) {
        if let Some(k) = self
            .rows()
            .iter()
            .find(|r| r.name == name)
            .map(|r| row_key(r))
        {
            self.selected = k;
            self.job = None;
        }
    }

    /// Select the machine with `key`.
    fn select(&mut self, key: String) {
        self.table_free = false;
        if key != self.selected {
            self.detail_scroll = 0;
            self.jobs_scroll = 0;
        }
        self.selected = key;
        self.job = None;
    }

    /// Move the selection `d` rows (clamped to the table).
    fn move_by(&mut self, d: isize) {
        let rows = self.rows();
        if rows.is_empty() {
            return;
        }
        let to = match self.selected_row().map(row_key) {
            Some(k) => {
                let at = rows.iter().position(|r| row_key(r) == k).unwrap_or(0) as isize;
                at.saturating_add(d).clamp(0, rows.len() as isize - 1) as usize
            }
            // The selected machine is gone: start again from the top.
            None => 0,
        };
        let key = row_key(rows[to]);
        self.select(key);
    }

    /// A click on screen line `y`: a machine's row selects it; the selected one's opens its
    /// detail or goes back to its jobs. Whether it did anything.
    fn click(&mut self, y: u16) -> bool {
        if self.help || self.typing || self.confirm.is_some() {
            return false;
        }
        let (from, _) = self.table_at.get();
        let at = y.checked_sub(from).map(usize::from);
        let key = at.and_then(|i| self.table_keys.borrow().get(i).cloned().flatten());
        let Some(key) = key else {
            return false;
        };
        let again = self.selected_row().map(row_key).as_ref() == Some(&key);
        self.select(key);
        self.pane = if again && self.pane == Pane::Jobs {
            Pane::Detail
        } else if again || matches!(self.pane, Pane::Text(..)) {
            Pane::Jobs
        } else {
            self.pane.clone()
        };
        true
    }

    /// The wheel turned on screen line `y`: over a machine table longer than its room it scrolls
    /// the table, else what is under it.
    fn wheel_at(&mut self, y: u16, by: isize) {
        let (from, lines) = self.table_at.get();
        let max = self.table_max.get();
        if self.help || max == 0 || !(from..from + lines).contains(&y) {
            return self.wheel(by);
        }
        let top = self.table_top.get().min(max);
        self.table_top.set(top.saturating_add_signed(by).min(max));
        self.table_free = true;
    }

    /// Scroll what is under the machines (the help, a text, the detail, the builds and jobs)
    /// `by` lines, down if positive: the wheel, which never moves the selection.
    fn wheel(&mut self, by: isize) {
        let to = |at: usize, max: usize| at.min(max).saturating_add_signed(by).min(max);
        if self.help {
            self.help_scroll = to(self.help_scroll, self.help_max.get());
            return;
        }
        match self.pane {
            // Counted from its end.
            Pane::Text(..) => {
                let max = (self.text_total.get()).saturating_sub(self.text_page.get().max(1));
                let at = self.text_scroll.min(max);
                self.text_scroll = at.saturating_add_signed(-by).min(max);
            }
            Pane::Detail => self.detail_scroll = to(self.detail_scroll, self.detail_max.get()),
            Pane::Jobs => self.jobs_scroll = to(self.jobs_scroll, self.jobs_max.get()),
        }
    }

    /// The selected row, or `None` with the message saying to pick one.
    fn picked(&mut self) -> Option<Row> {
        match self.selected_row() {
            Some(r) => Some(r.clone()),
            None if self.filter.is_empty() => {
                self.message = "the selected machine is gone: select one (↑↓)".into();
                None
            }
            None => {
                self.message = "the filter hides the selected machine: select one (↑↓)".into();
                None
            }
        }
    }

    /// The build this machine's daemon would push (its own, which may differ from this CLI's
    /// after a reinstall).
    fn daemon_build(&self) -> String {
        self.view
            .as_ref()
            .and_then(|v| v.rows.iter().find(|r| r.link == Link::Me))
            .map(|r| r.summary.build.clone())
            .filter(|b| !b.is_empty())
            .unwrap_or_else(|| crate::build().to_string())
    }

    /// The cancellable jobs of the selected machine, as its details list them.
    fn cancellable(&self) -> Vec<crate::farm::JobRow> {
        self.selected_row()
            .and_then(|r| self.details_of(r))
            .map(|d| d.jobs.iter().filter(|j| j.cancellable).cloned().collect())
            .unwrap_or_default()
    }

    /// An action on the selected machine, if it may be acted on from here; else why not.
    fn act(&mut self, make: impl FnOnce(&Row) -> Option<Action>, confirm: bool) -> Option<Request> {
        let r = self.picked()?;
        let n = self.shown(&r);
        let names = fit::Names::new(self.view.as_ref());
        if r.link == Link::Stub {
            self.message = format!(
                "{n} is not connected ({}): only an upgrade (u) works",
                names.text(&r.state)
            );
            return None;
        }
        if !r.manageable || matches!(r.link, Link::Via(_) | Link::Client) {
            self.message = match &r.link {
                Link::Via(via) => {
                    format!("{n} is relayed by {}: view-only", names.machine(via))
                }
                Link::Client => {
                    format!(
                        "{n} links to this machine, not this one to it: view-only (mmrc farm \
                         peer local {} on links to it)",
                        crate::farm::book::code_in(&r.name)
                    )
                }
                _ => format!("{n} is view-only (remote_admin = false)"),
            };
            return None;
        }
        let a = make(&r)?;
        if confirm || matches!(a, Action::Serve(false) | Action::Send(false)) {
            self.message = format!("{} on {n}? [y/N]", a.describe());
            self.confirm = Some(Pending::Act(r.name, a));
            return None;
        }
        self.message = format!("{} on {n}…", a.describe());
        Some(Request::Act(r.name, a))
    }

    /// Handle a key; a request to send to the daemon, if any.
    pub fn key(&mut self, code: KeyCode, mods: KeyModifiers) -> Option<Request> {
        let before = self.message.clone();
        let r = self.key_inner(code, mods);
        if self.message != before {
            self.tone = Tone::Info;
        }
        if let Some(r) = &r {
            self.asked.push((r.clone(), self.message.clone()));
        }
        r
    }

    /// The message shown has had its time: a request still under way shows instead, if any.
    /// Whether the line changed.
    fn message_done(&mut self) -> bool {
        let next = self
            .asked
            .last()
            .map(|(_, m)| m.clone())
            .unwrap_or_default();
        self.tone = Tone::Info;
        let changed = next != self.message;
        self.message = next;
        changed
    }

    fn key_inner(&mut self, code: KeyCode, mods: KeyModifiers) -> Option<Request> {
        // Ctrl-C quits whatever is under way: typing a filter or a question.
        if mods.contains(KeyModifiers::CONTROL) && code == KeyCode::Char('c') {
            self.quit = true;
            return None;
        }
        // Ctrl-Z suspends it as any program of the shell's (no such thing on Windows).
        if cfg!(unix) && mods.contains(KeyModifiers::CONTROL) && code == KeyCode::Char('z') {
            self.suspend = true;
            return None;
        }
        if self.typing {
            match code {
                KeyCode::Enter => self.typing = false,
                KeyCode::Esc => {
                    self.typing = false;
                    self.filter.clear();
                }
                KeyCode::Backspace => {
                    self.filter.pop();
                }
                KeyCode::Char(c) if !mods.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) => {
                    self.filter.push(c)
                }
                _ => {}
            }
            return None;
        }
        // A key with Ctrl, Alt or Cmd held does nothing (Ctrl-S is not s).
        if mods.intersects(
            KeyModifiers::CONTROL
                | KeyModifiers::ALT
                | KeyModifiers::SUPER
                | KeyModifiers::HYPER
                | KeyModifiers::META,
        ) {
            return None;
        }
        if let Some(p) = self.confirm.take() {
            if matches!(code, KeyCode::Char('y' | 'Y')) {
                let names = fit::Names::new(self.view.as_ref());
                return Some(match p {
                    Pending::Act(m, a) => {
                        self.message = format!("{} on {}…", a.describe(), names.machine(&m));
                        Request::Act(m, a)
                    }
                    Pending::Upgrade(m) => {
                        self.message = format!("upgrading {}…", names.machine(&m));
                        Request::Upgrade(m)
                    }
                });
            }
            self.message = "cancelled".into();
            return None;
        }
        // The help: scrolls, and any of its closing keys close it.
        if self.help {
            let max = self.help_max.get();
            match code {
                KeyCode::Down | KeyCode::Char('j') => {
                    self.help_scroll = (self.help_scroll + 1).min(max)
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    self.help_scroll = self.help_scroll.saturating_sub(1)
                }
                KeyCode::Tab | KeyCode::Left | KeyCode::Right => {
                    self.help_words = !self.help_words;
                    self.help_scroll = 0;
                }
                KeyCode::PageDown => self.help_scroll = (self.help_scroll + 10).min(max),
                KeyCode::PageUp => self.help_scroll = self.help_scroll.saturating_sub(10),
                KeyCode::Esc
                | KeyCode::Enter
                | KeyCode::Char('?')
                | KeyCode::Char('q')
                | KeyCode::F(1) => self.help = false,
                _ => {}
            }
            return None;
        }
        // A text pane scrolls: j/k and the arrows a line, PgUp/PgDn a page.
        if let Pane::Text(..) = &self.pane {
            let page = self.text_page.get().max(1);
            let max = self.text_total.get().saturating_sub(page);
            let by = match code {
                KeyCode::Up | KeyCode::Char('k') => Some(1isize),
                KeyCode::Down | KeyCode::Char('j') => Some(-1),
                KeyCode::PageUp => Some(page as isize),
                KeyCode::PageDown => Some(-(page as isize)),
                KeyCode::Home => Some(isize::MAX / 2),
                KeyCode::End => Some(-(isize::MAX / 2)),
                _ => None,
            };
            if let Some(by) = by {
                let to = (self.text_scroll.min(max) as isize).saturating_add(by);
                self.text_scroll = to.clamp(0, max as isize) as usize;
                return None;
            }
            if code == KeyCode::Char('w') {
                self.wrap = !self.wrap;
                // At its top it stays there.
                self.text_scroll = if self.text_scroll >= max.max(1) {
                    usize::MAX
                } else {
                    0
                };
                return None;
            }
        }
        // The detail pane pages with PgUp/PgDn (the arrows still move the selection), within
        // its lines.
        if self.pane == Pane::Detail {
            // A line of the page before stays in sight.
            let page = self.jobs_page.get().saturating_sub(1).max(1) as isize;
            match code {
                KeyCode::PageDown => {
                    self.wheel(page);
                    return None;
                }
                KeyCode::PageUp => {
                    self.wheel(-page);
                    return None;
                }
                _ => {}
            }
        }
        // So do the builds and jobs, where they don't fit.
        if self.pane == Pane::Jobs && self.jobs_max.get() > 0 {
            // The columns' header and a line of the page before stay in sight.
            let page = self.jobs_page.get().saturating_sub(2).max(1) as isize;
            match code {
                KeyCode::PageDown => {
                    self.wheel(page);
                    return None;
                }
                KeyCode::PageUp => {
                    self.wheel(-page);
                    return None;
                }
                _ => {}
            }
        }
        match code {
            KeyCode::Char('q') => self.quit = true,
            KeyCode::Char('?') | KeyCode::F(1) => {
                self.help = true;
                self.help_words = false;
                self.help_scroll = 0;
            }
            KeyCode::Char('p') | KeyCode::Char(' ') => {
                self.paused = !self.paused;
                self.message = if self.paused {
                    "paused: the screen stays as it is (p resumes)".into()
                } else {
                    "resumed".into()
                };
            }
            // Esc goes back a step; it never quits.
            KeyCode::Esc => {
                if self.pane != Pane::Jobs {
                    self.pane = Pane::Jobs;
                } else if !self.filter.is_empty() {
                    self.filter.clear();
                } else {
                    self.message.clear();
                }
            }
            KeyCode::Down | KeyCode::Char('j') => self.move_by(1),
            KeyCode::Up | KeyCode::Char('k') => self.move_by(-1),
            KeyCode::PageDown => self.move_by(self.table_page.get().max(1) as isize),
            KeyCode::PageUp => self.move_by(-(self.table_page.get().max(1) as isize)),
            KeyCode::Home => self.move_by(isize::MIN / 2),
            KeyCode::End => self.move_by(isize::MAX / 2),
            KeyCode::Enter => {
                self.pane = if self.pane == Pane::Detail {
                    Pane::Jobs
                } else {
                    Pane::Detail
                }
            }
            KeyCode::Right => self.pane = Pane::Detail,
            KeyCode::Left => self.pane = Pane::Jobs,
            KeyCode::Char('/') => {
                self.typing = true;
                self.filter.clear();
            }
            KeyCode::Char('o') => {
                self.sort = self.sort.next();
                self.resort();
                self.message = format!("sorted by {}", self.sort.word());
            }
            KeyCode::Char('g') => {
                self.group = !self.group;
                self.message = if self.group {
                    "grouped by label".into()
                } else {
                    "not grouped".into()
                };
            }
            KeyCode::Char('s') => {
                return self.act(|r| Some(Action::Serve(!r.summary.serve.on)), false);
            }
            KeyCode::Char('x') => {
                return self.act(|r| Some(Action::Send(!r.summary.send.on)), false);
            }
            KeyCode::Char('f') => {
                let r = self.picked()?;
                let Some(on) = fast(&r).or((!r.manageable).then_some(false)) else {
                    self.message = format!("{}: its mmrc has no fast mode yet", self.shown(&r));
                    return None;
                };
                return self.act(|_| Some(switch_fast(!on)), false);
            }
            // Every machine: on unless all are.
            KeyCode::Char('F') => {
                let rows = self.view.as_ref()?.rows.iter();
                let all = (rows.filter(|r| r.manageable).filter_map(fast)).all(|on| on);
                let a = switch_fast(!all);
                self.message = format!("{} on every machine? [y/N]", a.describe());
                self.confirm = Some(Pending::Act(crate::farm::serve::EVERY.into(), a));
            }
            KeyCode::Char('t') => return self.act(|_| Some(Action::Tidy), false),
            KeyCode::Char('r') => return self.act(|_| Some(Action::Reload), false),
            KeyCode::Char('i') => {
                // The selected machine's notice, else the first there is: the question names it.
                let has = |r: &&Row| crate::buildtools::answer(r).is_some();
                let own = self.selected_row().filter(has).map(row_key);
                let first = || self.view.as_ref()?.rows.iter().find(has).map(row_key);
                let Some(key) = own.or_else(first) else {
                    self.message = "no machine is missing something mmrc can install".into();
                    return None;
                };
                self.select(key);
                return self.act(crate::buildtools::answer, true);
            }
            KeyCode::Char('R') => return self.act(|_| Some(Action::Restart), true),
            KeyCode::Char('C') => return self.act(|_| Some(Action::ClearCache), true),
            KeyCode::Tab => {
                // The next cancellable job.
                let jobs = self.cancellable();
                let at = jobs.iter().position(|j| Some(j.id) == self.job);
                let next = match at {
                    Some(i) => jobs.get(i + 1).or(jobs.first()),
                    None => jobs.first(),
                };
                let names = fit::Names::new(self.view.as_ref());
                match next {
                    Some(j) => {
                        self.job = Some(j.id);
                        self.message = format!(
                            "job #{} {} from {} (c cancels it)",
                            j.id,
                            j.krate,
                            names.origin(&j.origin)
                        );
                    }
                    None => {
                        self.message = "no job to pick (only jobs served for other machines)".into()
                    }
                }
            }
            KeyCode::Char('c') => {
                let r = self.picked()?;
                let name = self.shown(&r);
                let jobs = self.cancellable();
                let names = fit::Names::new(self.view.as_ref());
                let job = jobs
                    .iter()
                    .find(|j| Some(j.id) == self.job)
                    .or(jobs.first())
                    .map(|j| (j.id, j.krate.clone(), names.origin(&j.origin)));
                let Some((id, krate, origin)) = job else {
                    self.message =
                        format!("{name}: no job to cancel (only jobs served for other machines)");
                    return None;
                };
                let r = self.act(|_| Some(Action::Cancel(id)), true);
                if self.confirm.is_some() {
                    self.message =
                        format!("cancel {krate} from {origin} on {name}? [y/N] (Tab: another job)");
                }
                return r;
            }
            KeyCode::Char('u') => {
                let r = self.picked()?;
                let n = self.shown(&r);
                let newer = r.summary.problems.iter().any(|p| p.code == "new_protocol");
                if !r.manageable || r.link != Link::Peer && r.link != Link::Stub {
                    let names = fit::Names::new(self.view.as_ref());
                    self.message = match &r.link {
                        Link::Me => {
                            "this machine: cargo install --locked mmrc (its daemon restarts on it)"
                                .into()
                        }
                        Link::Via(via) => {
                            format!("{n} is relayed by {}: view-only", names.machine(via))
                        }
                        Link::Stub if newer => {
                            format!("{n} runs a newer mmrc: upgrade this machine instead")
                        }
                        Link::Peer | Link::Stub => {
                            format!("{n} is view-only (remote_admin = false)")
                        }
                        Link::Client => {
                            format!("{n}: upgrade it there (cargo install --locked mmrc)")
                        }
                    };
                    return None;
                }
                self.message = format!("upgrade mmrc on {n} to {}? [y/N]", self.daemon_build());
                self.confirm = Some(Pending::Upgrade(r.name));
            }
            KeyCode::Char('l') => {
                let r = self.picked()?;
                self.message = format!("{}: fetching its log…", self.shown(&r));
                return Some(Request::Log(r.name));
            }
            KeyCode::Char('d') => {
                let r = self.picked()?;
                self.message = format!("{}: running doctor…", self.shown(&r));
                return Some(Request::Doctor(r.name));
            }
            _ => {}
        }
        None
    }

    /// A reply came for `req`. With a question waiting, a reply shown in the lower pane leaves
    /// the question on screen; one shown in the message line takes its place and cancels it,
    /// so `y` only ever answers the question shown.
    pub fn answered(&mut self, req: &Request, r: anyhow::Result<FarmControlReply>) {
        if let Some(i) = self.asked.iter().position(|(q, _)| q == req) {
            self.asked.remove(i);
        }
        let question = self
            .confirm
            .is_some()
            .then(|| (self.message.clone(), self.tone));
        match r {
            Err(e) => {
                self.message = format!("{e:#}");
                self.tone = Tone::Bad;
            }
            Ok(FarmControlReply::Done(t)) => {
                self.message = t;
                self.tone = Tone::Good;
            }
            Ok(FarmControlReply::Refused(e)) => {
                self.message = format!("not done: {e}");
                self.tone = Tone::Bad;
            }
            Ok(FarmControlReply::Log(lines)) => {
                let m = match req {
                    Request::Log(m) => m.as_str(),
                    _ => "",
                };
                self.show_text(m, "log", lines);
                self.wrap = false;
            }
            Ok(FarmControlReply::Doctor(t)) => {
                let m = match req {
                    Request::Doctor(m) => m.as_str(),
                    _ => "",
                };
                self.show_text(m, "doctor", t.lines().map(String::from).collect());
                // A report reads best wrapped, and from its top.
                self.wrap = true;
                self.text_scroll = usize::MAX;
            }
            Ok(other) => {
                self.message = format!("unexpected answer: {other:?}");
                self.tone = Tone::Bad;
            }
        }
        if let Some((q, tone)) = question {
            if self.message.is_empty() {
                self.message = q;
                self.tone = tone;
            } else {
                self.confirm = None;
                self.message.push_str(" (question cancelled)");
            }
        }
    }

    /// Show `lines` (machine `m`'s `what`) in the lower pane, at their end, where a log's news
    /// is.
    fn show_text(&mut self, m: &str, what: &str, lines: Vec<String>) {
        let names = fit::Names::new(self.view.as_ref());
        self.message = String::new();
        self.text_scroll = 0;
        self.text_total.set(lines.len());
        self.pane = Pane::Text(format!("{} · {what}", names.machine(m)), lines);
    }

    /// Draw the UI into `f`.
    pub fn draw(&self, f: &mut Frame) {
        draw::draw(self, f)
    }
}

/// `mmrc top [--json]`.
pub(super) fn main(args: &[String]) -> anyhow::Result<i32> {
    match args {
        [] => tui(),
        [j] if j == "--json" => json_stream(),
        _ => {
            eprintln!("usage: mmrc top [--json]");
            Ok(2)
        }
    }
}

/// One JSON snapshot per second on stdout until it closes.
fn json_stream() -> anyhow::Result<i32> {
    use std::io::Write;
    let mut out = std::io::stdout().lock();
    loop {
        let v = view();
        let refused = v.as_ref().err().and_then(crate::reexec::refused_by);
        if let Some(h) = &refused
            && let Some(e) = crate::reexec::run_installed(h, crate::protocol::Channel::Local)
        {
            eprintln!("mmrc top: running the installed mmrc again failed: {e}");
        }
        let line = match v {
            Ok(v) => crate::farm::view::view_json(&v).to_string(),
            Err(e) => serde_json::json!({ "error": format!("{e:#}") }).to_string(),
        };
        if writeln!(out, "{line}").and_then(|()| out.flush()).is_err() {
            return Ok(0);
        }
        std::thread::sleep(if refused.is_some() {
            REFUSED_EVERY
        } else {
            REFRESH
        });
    }
}

/// What the refresher brings.
enum Update {
    View(anyhow::Result<FarmView>),
    Details(String, Details),
    /// A machine's details could not be had, and why; whether it is the daemon here that did not
    /// answer.
    NoDetails(String, String, bool),
    Answer(Request, anyhow::Result<FarmControlReply>),
}

/// Lines a turn of the wheel scrolls.
const WHEEL: isize = 3;

/// What an input event does: whether the screen is drawn again now, and a request to send.
fn on_event(app: &mut App, ev: Event) -> (bool, Option<Request>) {
    match ev {
        Event::Key(k) if k.kind == KeyEventKind::Press => (true, app.key(k.code, k.modifiers)),
        // Drawn again at once at the new size (a draw resizes the buffers).
        Event::Resize(..) => (true, None),
        Event::Mouse(m) => {
            let by = match m.kind {
                MouseEventKind::ScrollDown => WHEEL,
                MouseEventKind::ScrollUp => -WHEEL,
                MouseEventKind::Down(MouseButton::Left) => return (app.click(m.row), None),
                _ => return (false, None),
            };
            app.wheel_at(m.row, by);
            (true, None)
        }
        // Pasted text is no keys.
        Event::Paste(_) => (false, None),
        _ => (false, None),
    }
}

/// Give the terminal back and stop, with the rest of the shell's job, as Ctrl-Z does to any
/// program; once continued, take it again.
#[cfg(unix)]
fn suspend(terminal: &mut ratatui::DefaultTerminal) -> anyhow::Result<()> {
    use ratatui::crossterm::{event as ev, execute, terminal as t};
    terminal.show_cursor()?;
    execute!(
        std::io::stdout(),
        ev::DisableBracketedPaste,
        ev::DisableMouseCapture
    )?;
    ratatui::try_restore()?;
    // SAFETY: a signal to this process's own group.
    unsafe { libc::kill(0, libc::SIGTSTP) };
    // It may take effect on another thread, a moment after the call returns.
    std::thread::sleep(Duration::from_millis(50));
    t::enable_raw_mode()?;
    execute!(
        std::io::stdout(),
        t::EnterAlternateScreen,
        ev::EnableBracketedPaste,
        ev::EnableMouseCapture
    )?;
    // A new one draws the whole screen (`clear` would first ask the terminal where its cursor
    // is, and fail on one slow to answer).
    *terminal = ratatui::Terminal::new(ratatui::backend::CrosstermBackend::new(std::io::stdout()))?;
    Ok(())
}

/// A signal that ends top gives the terminal back first.
#[cfg(unix)]
mod signals {
    use std::os::fd::{AsRawFd, IntoRawFd, RawFd};
    use std::sync::OnceLock;

    const ENDING: [libc::c_int; 3] = [libc::SIGTERM, libc::SIGHUP, libc::SIGINT];

    /// The terminal and its modes before top changed them.
    static BEFORE: OnceLock<(RawFd, libc::termios)> = OnceLock::new();

    /// The signals are caught while it lives.
    pub struct Restore;

    impl Restore {
        /// Taken before the terminal is changed: stdin's, else (stdin piped) `/dev/tty`, as
        /// crossterm picks the one whose modes it changes. Without either nothing is caught.
        pub fn new() -> Option<Restore> {
            // SAFETY: an all-zero termios is valid; tcgetattr fills it.
            let mut t: libc::termios = unsafe { std::mem::zeroed() };
            // SAFETY: writes the termios given.
            let fd = if unsafe { libc::tcgetattr(libc::STDIN_FILENO, &mut t) } == 0 {
                libc::STDIN_FILENO
            } else {
                let tty = std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open("/dev/tty")
                    .ok()?;
                // SAFETY: as above, of the open file.
                if unsafe { libc::tcgetattr(tty.as_raw_fd(), &mut t) } != 0 {
                    return None;
                }
                // Open as long as this process: the handler uses it.
                tty.into_raw_fd()
            };
            let _ = BEFORE.set((fd, t));
            let f: extern "C" fn(libc::c_int) = give_back;
            for s in ENDING {
                // SAFETY: the handler only makes async-signal-safe calls.
                unsafe { libc::signal(s, f as libc::sighandler_t) };
            }
            Some(Restore)
        }
    }

    impl Drop for Restore {
        fn drop(&mut self) {
            for s in ENDING {
                // SAFETY: back to the default action.
                unsafe { libc::signal(s, libc::SIG_DFL) };
            }
        }
    }

    /// Bracketed paste and the mouse off, the screen before top, the cursor, the modes; then end by `s`.
    extern "C" fn give_back(s: libc::c_int) {
        const LEAVE: &[u8] = b"\x1b[?1006l\x1b[?1015l\x1b[?1003l\x1b[?1002l\x1b[?1000l\x1b[?2004l\x1b[?1049l\x1b[?25h";
        // SAFETY: write, tcsetattr, signal and raise are async-signal-safe; the bytes and the
        // termios are static.
        unsafe {
            libc::write(libc::STDOUT_FILENO, LEAVE.as_ptr().cast(), LEAVE.len());
            if let Some((fd, t)) = BEFORE.get() {
                libc::tcsetattr(*fd, libc::TCSANOW, t);
            }
            libc::signal(s, libc::SIG_DFL);
            libc::raise(s);
        }
    }
}

fn tui() -> anyhow::Result<i32> {
    use std::io::IsTerminal;
    if !std::io::stdout().is_terminal() {
        eprintln!("mmrc top: not a terminal (use mmrc top --json or mmrc farm status)");
        return Ok(2);
    }
    let color = std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty());
    let mut app = App::new(color);
    let (tx, rx) = mpsc::channel::<Update>();
    // What the refresher is to ask for: the selected machine, and whether the screen is paused.
    let wanted: Arc<Mutex<(Option<String>, bool)>> = Arc::new(Mutex::new((None, false)));
    let (wake, woken) = mpsc::channel::<()>();
    // The refresher: the view every second, the selected machine's details with it, and at once
    // when that changes. Paused, it asks only for a machine selected since.
    {
        let tx = tx.clone();
        let wanted = wanted.clone();
        std::thread::spawn(move || {
            let mut had: Option<String> = None;
            loop {
                let want = || wanted.lock().unwrap_or_else(|p| p.into_inner()).clone();
                if !want().1 {
                    let v = view();
                    let refused = v
                        .as_ref()
                        .is_err_and(|e| crate::reexec::refused_by(e).is_some());
                    if tx.send(Update::View(v)).is_err() {
                        return;
                    }
                    if refused {
                        std::thread::sleep(REFUSED_EVERY);
                        continue;
                    }
                }
                let (name, paused) = want();
                let new = name != had;
                had = name.clone();
                if let Some(m) = name.filter(|_| new || !paused) {
                    let c = FarmControl::Details { machine: m.clone() };
                    let u = match ask(c, Duration::from_secs(5)) {
                        Ok(FarmControlReply::Details(d)) => Update::Details(m, *d),
                        Ok(FarmControlReply::Refused(why)) => Update::NoDetails(m, why, false),
                        Ok(_) => Update::NoDetails(m, "unexpected answer".into(), false),
                        Err(e) => Update::NoDetails(m, format!("{e:#}"), true),
                    };
                    if tx.send(u).is_err() {
                        return;
                    }
                }
                if let Err(mpsc::RecvTimeoutError::Disconnected) = woken.recv_timeout(REFRESH) {
                    return;
                }
                // A held arrow key asks once, for the machine it stopped at.
                while woken.try_recv().is_ok() {}
            }
        });
    }
    // Requests, off the UI thread: a machine's actions one at a time, in order, and its texts
    // apart from them, so nothing waits behind a log or a machine that is slow to answer.
    let asker = move |req_rx: mpsc::Receiver<Request>| {
        let tx = tx.clone();
        std::thread::spawn(move || {
            for r in req_rx {
                let c = match r.clone() {
                    Request::Act(machine, action) => FarmControl::Act {
                        machine,
                        action,
                        from: crate::farm::asker("mmrc top"),
                    },
                    Request::Upgrade(machine) => FarmControl::Upgrade { machine },
                    Request::Log(machine) => FarmControl::Log {
                        machine,
                        lines: 200,
                    },
                    Request::Doctor(machine) => FarmControl::Doctor { machine },
                };
                let a = ask(c, Duration::from_secs(200));
                if tx.send(Update::Answer(r, a)).is_err() {
                    return;
                }
            }
        });
    };
    let mut askers: HashMap<(String, bool), mpsc::Sender<Request>> = HashMap::new();
    // A panic gives the terminal back: ratatui's hook the screen and its modes, this one what
    // is turned on below.
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = ratatui::crossterm::execute!(
            std::io::stdout(),
            ratatui::crossterm::event::DisableBracketedPaste,
            ratatui::crossterm::event::DisableMouseCapture
        );
        hook(info);
    }));
    #[cfg(unix)]
    let _signals = signals::Restore::new();
    let mut terminal = ratatui::try_init()?;
    let _ = ratatui::crossterm::execute!(
        std::io::stdout(),
        ratatui::crossterm::event::EnableBracketedPaste,
        ratatui::crossterm::event::EnableMouseCapture
    );
    // This process run again as the installed mmrc, once the terminal is restored.
    let mut rerun: Option<crate::reexec::Rerun> = None;
    let res = (|| -> anyhow::Result<()> {
        let mut last_draw = Instant::now() - REFRESH;
        let mut dirty = true;
        // The message shown and since when (it goes after a while, unless a question waits).
        let mut said = (String::new(), Instant::now());
        // The refusing daemon's build that running the installed mmrc again was tried for.
        let mut tried = None;
        while !app.quit {
            while let Ok(u) = rx.try_recv() {
                dirty = true;
                match u {
                    Update::View(v) => {
                        if let Some(h) = v.as_ref().err().and_then(crate::reexec::refused_by)
                            && tried.replace(h.build.clone()).as_ref() != Some(&h.build)
                        {
                            rerun = crate::reexec::rerun(&h, crate::protocol::Channel::Local);
                            if rerun.is_some() {
                                return Ok(());
                            }
                        }
                        app.got_view(v);
                    }
                    Update::Details(m, d) => app.got_details(m, d),
                    Update::NoDetails(m, why, unasked) => app.no_details(m, why, unasked),
                    Update::Answer(r, a) => app.answered(&r, a),
                }
            }
            if app.message != said.0 {
                said = (app.message.clone(), Instant::now());
            } else if !app.message.is_empty() && app.confirm.is_none() {
                let keep = if app.tone == Tone::Bad {
                    FAILURE_FOR
                } else {
                    MESSAGE_FOR
                };
                if said.1.elapsed() >= keep {
                    dirty |= app.message_done();
                    said = (app.message.clone(), Instant::now());
                }
            }
            {
                let now = (app.selected_name(), app.paused);
                let mut w = wanted.lock().unwrap_or_else(|p| p.into_inner());
                if *w != now {
                    *w = now;
                    let _ = wake.send(());
                }
            }
            if dirty || last_draw.elapsed() >= REFRESH {
                terminal.draw(|f| app.draw(f))?;
                last_draw = Instant::now();
                dirty = false;
            }
            #[cfg(unix)]
            if std::mem::take(&mut app.suspend) {
                suspend(&mut terminal)?;
                last_draw = Instant::now() - REFRESH;
                continue;
            }
            if event::poll(TICK)? {
                let (redraw, req) = on_event(&mut app, event::read()?);
                dirty |= redraw;
                if let Some(r) = req {
                    let to = askers.entry(r.lane()).or_insert_with(|| {
                        let (tx, rx) = mpsc::channel();
                        asker(rx);
                        tx
                    });
                    let _ = to.send(r);
                }
            }
        }
        Ok(())
    })();
    let _ = ratatui::crossterm::execute!(
        std::io::stdout(),
        ratatui::crossterm::event::DisableBracketedPaste,
        ratatui::crossterm::event::DisableMouseCapture
    );
    ratatui::restore();
    if let Some(r) = rerun {
        let e = r.exec();
        eprintln!("mmrc top: running the installed mmrc again failed: {e}");
        return Ok(1);
    }
    res.map(|()| 0)
}

#[cfg(test)]
mod tests {
    use super::draw::{Health, sparkline};
    use super::*;
    use crate::farm::{BuildRow, JobRow, Problem, Summary, Switch};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::buffer::Buffer;
    use ratatui::style::{Color, Modifier};

    fn buffer(app: &App, w: u16, h: u16) -> Buffer {
        let mut t = Terminal::new(TestBackend::new(w, h)).unwrap();
        t.draw(|f| app.draw(f)).unwrap();
        t.backend().buffer().clone()
    }

    /// The buffer as text (a wide character's second cell skipped).
    fn text_of(b: &Buffer) -> String {
        let mut out = String::new();
        for y in 0..b.area.height {
            let mut line = String::new();
            let mut skip = 0;
            for x in 0..b.area.width {
                if skip > 0 {
                    skip -= 1;
                    continue;
                }
                let sym = b[(x, y)].symbol();
                skip = fit::width(sym).saturating_sub(1);
                line.push_str(sym);
            }
            out.push_str(line.trim_end());
            out.push('\n');
        }
        out
    }

    fn screen(app: &App, w: u16, h: u16) -> String {
        text_of(&buffer(app, w, h))
    }

    /// The line holding `needle`.
    fn line_with<'a>(s: &'a str, needle: &str) -> &'a str {
        s.lines()
            .find(|l| l.contains(needle))
            .unwrap_or_else(|| panic!("no line with {needle:?}:\n{s}"))
    }

    fn app() -> App {
        let mut a = App::new(false);
        a.view = Some(crate::farm::view::sample_view());
        a.last_ok = Some(Instant::now());
        a.details = Some((
            "node-m".into(),
            Details {
                builds: vec![BuildRow {
                    origin: "node-m:core".into(),
                    running: 18,
                    remote: 6,
                    percent: Some(71),
                    elapsed_ms: 252_000,
                    ..Default::default()
                }],
                jobs: vec![JobRow {
                    target: String::new(),
                    krate: "syn".into(),
                    origin: "node-l:api".into(),
                    runs_on: "node-m".into(),
                    state: "served".into(),
                    elapsed_ms: 3000,
                    id: 7,
                    cancellable: true,
                    ended: None,
                }],
                ..Default::default()
            },
        ));
        a
    }

    fn summary(node: u8, host: &str, triple: &str) -> Summary {
        Summary {
            node: [node; 16],
            host: host.into(),
            version: "1.0.0".into(),
            build: "1.0.0".into(),
            host_triple: triple.into(),
            remote_admin: true,
            ..Summary::default()
        }
    }

    fn row(name: &str, link: Link, state: &str, summary: Summary) -> Row {
        Row {
            name: name.into(),
            route: None,
            rtt_us: None,
            manageable: matches!(link, Link::Me | Link::Peer),
            link,
            state: state.into(),
            age_ms: Some(400),
            summary,
            history: vec![],
            costs: None,
        }
    }

    /// Three machines: this laptop (ok), a busy x86_64 Linux peer, an arm64 Linux peer that
    /// went offline; this machine runs a build and serves two jobs.
    fn three() -> App {
        let mut me = summary(1, "dev-laptop.local", "aarch64-apple-darwin");
        me.cpu = Some(34);
        me.cpu_mmrc = Some(22);
        me.cpu_cores = Some(vec![40, 35, 20, 61, 12, 30, 44, 28]);
        me.mem_used = Some(18 << 30);
        me.mem_total = Some(32 << 30);
        me.disk_free = Some(212 << 30);
        me.slots_total = 10;
        me.slots_in_use = 6;
        me.cache_bytes = 41 << 30;
        me.hit_percent = Some(91);
        me.saved_hits_secs = 2400;
        me.saved_remote_secs = 1500;
        me.saved_today_secs = 3900;
        me.saved_total_secs = 6 * 3600 + 600;
        me.saved_since = 1_700_000_000;
        me.builds = 1;
        me.local_jobs = 4;
        me.served_jobs = 2;
        me.uptime_secs = 3 * 86_400 + 4 * 3600;
        me.labels = vec!["desk".into()];
        me.toolchains = vec!["1.92.0 rustup".into()];
        let mut x86 = summary(2, "build-x86", "x86_64-unknown-linux-gnu");
        x86.cpu = Some(93);
        x86.cpu_mmrc = Some(81);
        x86.mem_used = Some(52 << 30);
        x86.mem_total = Some(128 << 30);
        x86.disk_free = Some(1_700_000_000_000);
        x86.slots_total = 32;
        x86.slots_in_use = 32;
        x86.queued = 5;
        x86.cache_bytes = 310 << 30;
        x86.hit_percent = Some(64);
        x86.served_jobs = 30;
        x86.saved_remote_secs = 900;
        x86.labels = vec!["ci".into()];
        let mut arm = Summary {
            host: "arm-runner".into(),
            version: "1.0.0".into(),
            ..Summary::default()
        };
        arm.node = [3; 16];
        let mut me_row = row("dev-laptop.local", Link::Me, "up", me);
        me_row.summary.problems.push(Problem {
            code: "unreachable".into(),
            text: "peer arm-runner: unreachable: ssh: connect to host arm-runner port 22: \
                   Connection refused"
                .into(),
            fix: "check that arm-runner is on and reachable: ssh arm-runner".into(),
        });
        let mut a = App::new(false);
        a.view = Some(FarmView {
            me: "dev-laptop.local".into(),
            rows: vec![
                me_row,
                row("build-x86", Link::Peer, "up", x86),
                row(
                    "arm-runner",
                    Link::Stub,
                    "lost 3m12s: unreachable: Connection refused",
                    arm,
                ),
            ],
        });
        a.last_ok = Some(Instant::now());
        a.details = Some((
            "dev-laptop.local".into(),
            Details {
                builds: vec![BuildRow {
                    origin: "dev-laptop.local:webapp".into(),
                    done: 212,
                    running: 6,
                    remote: 9,
                    queued: 3,
                    percent: Some(64),
                    elapsed_ms: 98_000,
                    ..Default::default()
                }],
                jobs: vec![
                    JobRow {
                        target: String::new(),
                        krate: "serde_derive".into(),
                        origin: "build-x86:service".into(),
                        runs_on: "dev-laptop".into(),
                        state: "served".into(),
                        elapsed_ms: 4000,
                        id: 12,
                        cancellable: true,
                        ended: None,
                    },
                    JobRow {
                        target: String::new(),
                        krate: "tokio".into(),
                        origin: "Dev-Laptop.local:webapp".into(),
                        runs_on: "build-x86".into(),
                        state: "remote build-x86".into(),
                        elapsed_ms: 11_000,
                        id: 0,
                        cancellable: false,
                        ended: None,
                    },
                ],
                ..Default::default()
            },
        ));
        a
    }

    /// A farm of `n` peers named `m00`.., each with its own node.
    fn big(n: usize) -> App {
        let mut v = crate::farm::view::sample_view();
        let me = v.rows[0].clone();
        v.rows = vec![me];
        for i in 0..n {
            let mut r = v.rows[0].clone();
            r.name = format!("m{i:02}");
            r.link = Link::Peer;
            r.summary.node = [i as u8 + 10; 16];
            r.summary.labels = vec![if i % 2 == 0 { "even" } else { "odd" }.into()];
            v.rows.push(r);
        }
        let mut a = App::new(false);
        a.view = Some(v);
        a.last_ok = Some(Instant::now());
        a
    }

    /// Long names of every kind: hosts, a state, crates, origins, a problem.
    fn long_names() -> App {
        let mut a = three();
        if let Some(v) = a.view.as_mut() {
            v.rows[1].name = "build-server-in-the-basement-rack-07-x86".into();
            v.rows[1].state =
                "serve+send off and a very long state that never fits a column".into();
            v.rows[1].summary.labels = vec!["a-really-long-label-name-for-grouping".into()];
            let mut twin = v.rows[1].clone();
            twin.name = "build-server-in-the-basement-rack-08-x86".into();
            twin.summary.node = [9; 16];
            v.rows.push(twin);
        }
        if let Some((_, d)) = a.details.as_mut() {
            d.jobs[0].krate = "a-crate-with-an-extremely-long-name-indeed-yes".into();
            d.jobs[0].origin =
                "build-server-in-the-basement-rack-07-x86:a-checkout-folder-name".into();
        }
        a
    }

    /// Every state the screen has: (name, app).
    fn states() -> Vec<(&'static str, App)> {
        let mut no_daemon = App::new(false);
        no_daemon.error =
            Some("no daemon is running here (start it: mmrc daemon, or mmrc setup)".into());
        let mut no_peers = app();
        if let Some(v) = no_peers.view.as_mut() {
            v.rows.truncate(1);
        }
        let mut lost = three();
        lost.error = Some("daemon not answering".into());
        lost.last_ok = Instant::now().checked_sub(Duration::from_secs(12));
        let mut help = three();
        help.help = true;
        let mut log = three();
        log.answered(
            &Request::Log("dev-laptop.local".into()),
            Ok(FarmControlReply::Log(
                (1..=60)
                    .map(|i| {
                        format!(
                            "2026-12-18T10:00:{i:02} INFO a log line {i} {}",
                            "x".repeat(i)
                        )
                    })
                    .collect(),
            )),
        );
        let mut detail = three();
        detail.pane = Pane::Detail;
        let mut prompt = three();
        prompt.select_name("build-x86");
        prompt.key(KeyCode::Char('R'), KeyModifiers::NONE);
        let mut grouped = big(50);
        grouped.group = true;
        grouped.select_name("m33");
        let mut ended = with_ended();
        if let Some(v) = ended.view.as_mut() {
            use crate::net::iface::{Iface, IfaceKind};
            v.rows[0].summary.net = Some(Iface {
                name: "en7".into(),
                kind: IfaceKind::Ethernet,
                mbps: Some(10_000),
            });
            v.rows[1].summary.net = Some(Iface {
                name: "wlan0".into(),
                kind: IfaceKind::WiFi,
                mbps: None,
            });
            v.rows[1].summary.low_power = true;
        }
        vec![
            ("connecting", App::new(false)),
            ("no daemon", no_daemon),
            ("no peers", no_peers),
            ("sample", app()),
            ("three", three()),
            ("long names", long_names()),
            ("daemon lost", lost),
            ("help", help),
            ("log", log),
            ("detail", detail),
            ("prompt", prompt),
            ("50 grouped", grouped),
            ("ended jobs", ended),
        ]
    }

    const SIZES: [(u16, u16); 14] = [
        (1, 1),
        (10, 3),
        (23, 4),
        (24, 5),
        (30, 8),
        (40, 10),
        (60, 15),
        (60, 30),
        (80, 15),
        (80, 24),
        (100, 30),
        (120, 15),
        (120, 40),
        (200, 50),
    ];

    /// Every state draws at every size (tiny ones included) without a panic; from the
    /// smallest usable size up, the header and the bottom line are drawn and nothing is left
    /// half cut (a cut ends in `…`).
    #[test]
    fn every_state_draws_at_every_size() {
        for (name, a) in states() {
            for (w, h) in SIZES {
                let s = screen(&a, w, h);
                assert_eq!(s.lines().count(), usize::from(h), "{name} {w}x{h}");
                if w < draw::MIN_W || h < draw::MIN_H {
                    assert!(s.contains("mmrc") || w < 8, "{name} {w}x{h}:\n{s}");
                    continue;
                }
                let lines: Vec<&str> = s.lines().collect();
                assert!(!lines[0].is_empty(), "{name} {w}x{h}: header\n{s}");
                assert!(
                    !lines[usize::from(h) - 1].is_empty(),
                    "{name} {w}x{h}: bottom line\n{s}"
                );
            }
        }
    }

    /// The wide screen: header with totals, the table with every column, the jobs with
    /// progress, the problems with their fix, the keys.
    #[test]
    fn wide_screen_snapshot() {
        let s = screen(&app(), 200, 24);
        let lines: Vec<&str> = s.lines().collect();
        assert!(lines[0].starts_with(" mmrc top · node-m"), "{s}");
        for chip in [
            "▲ 1 problem",
            "slots 30/42",
            "queued 0",
            "builds 3",
            "cache hits 87%",
            "saved 3h 36m today · 240 days in all",
        ] {
            assert!(lines[0].contains(chip), "{chip}: {s}");
        }
        assert!(!lines[0].contains('●'), "not ok with a problem: {s}");
        assert!(lines[1].starts_with("─ Machines 4 ─"), "{s}");
        for col in [
            "MACHINE▾",
            "STATE",
            "LINK",
            "ARCH",
            "CPU",
            "█mmrc ▒other",
            "GPU",
            "PING",
            "SLOTS",
            "QUEUED",
            "HIT",
            "MEM",
            "DEV",
            "DISK",
            "CACHE",
            "VER",
        ] {
            assert!(lines[2].contains(col), "{col}: {s}");
        }
        assert!(lines[3].starts_with("▶ ● node-m"), "{s}");
        assert!(
            lines[3].contains("arm64 macOS") && lines[3].contains("53%"),
            "{s}"
        );
        assert!(lines[3].contains("█████▒▒·····"), "mmrc 41% of 53%: {s}");
        assert!(
            lines[4].starts_with("  ↑ ci-03"),
            "by name after this machine: {s}"
        );
        assert!(line_with(&s, "◐ node-s").contains("x86_64 Linux"), "{s}");
        assert!(line_with(&s, "◐ node-s").contains(" direct "), "{s}");
        assert!(line_with(&s, "◐ node-s").contains(" 3.1 ms "), "{s}");
        // The name and the state take what the longest of them needs.
        assert!(lines[2].contains("  MACHINE▾  STATE       ARCH"), "{s}");
        assert!(line_with(&s, "● node-l").contains("via node-s"), "{s}");
        let title = "─ node-m · 1 build · 18 running, 6 remote, 0 queued · 1 for others ─";
        assert!(s.contains(title), "{s}");
        let b = line_with(&s, "  core ");
        assert!(b.contains("██████░░ ~71%  ~2m left"), "{s}");
        assert!(line_with(&s, "syn").contains("node-l:api"), "{s}");
        assert!(line_with(&s, "syn").ends_with("#7"), "{s}");
        assert!(s.contains("─ Problems 1 ─"), "{s}");
        let p = line_with(&s, "protocol 1 vs 2");
        assert!(
            p.contains("✕ ci-03") && p.contains("→ mmrc farm upgrade ci-03"),
            "{s}"
        );
        let keys = lines[23];
        assert!(keys.starts_with(" ? help  ↑↓ select"), "{s}");
        assert!(keys.contains("q quit"), "{s}");
    }

    /// Columns drop by priority as the terminal narrows: the name, state, CPU and slots stay
    /// longest; arch goes before them; disk and cache first.
    #[test]
    fn columns_drop_as_the_terminal_narrows() {
        let a = three();
        let head = |w: u16| {
            let s = screen(&a, w, 30);
            line_with(&s, "MACHINE").to_string()
        };
        let all = head(200);
        for c in [
            "ARCH", "CPU", "SLOTS", "QUEUED", "HIT", "MEM", "DISK", "CACHE", "VER",
        ] {
            assert!(all.contains(c), "{c}: {all}");
        }
        let h80 = head(80);
        for c in ["STATE", "ARCH", "CPU", "SLOTS", "QUEUED"] {
            assert!(h80.contains(c), "{c} at 80: {h80}");
        }
        assert!(!h80.contains("CACHE"), "{h80}");
        let h60 = head(60);
        for c in ["STATE", "CPU", "SLOTS"] {
            assert!(h60.contains(c), "{c} at 60: {h60}");
        }
        assert!(!h60.contains("DISK"), "{h60}");
        let h30 = head(30);
        assert!(h30.contains("MACHINE"), "{h30}");
        assert!(!h30.contains("SLOTS"), "{h30}");
    }

    /// Right-aligned figures: the numbers of a column end in the same place.
    #[test]
    fn figures_are_right_aligned() {
        let s = screen(&three(), 120, 30);
        let head = line_with(&s, "MACHINE");
        let at = head[..head.find("SLOTS").unwrap()].chars().count() + "SLOTS".len();
        for name in ["▲ dev-laptop", "● build-x86"] {
            let l = line_with(&s, name);
            let c: Vec<char> = l.chars().collect();
            assert!(c[at - 1].is_ascii_digit(), "{name}: {l}\n{head}");
            assert_eq!(c[at], ' ', "{name}: {l}\n{head}");
        }
    }

    /// One name per machine: `.local` goes everywhere top names it (rows, origins, states,
    /// problems, who set a switch, messages), and a host name in another case is the same
    /// machine; requests still carry the view's name.
    #[test]
    fn a_machine_has_one_name_everywhere() {
        let mut a = three();
        if let Some(v) = a.view.as_mut() {
            v.rows[1].summary.serve = Switch {
                on: false,
                by: Some("Dev-Laptop.local".into()),
                ago_secs: Some(60),
                held: false,
                until: None,
            };
            v.rows[1].state = "serve off".into();
        }
        for (w, h) in [(200, 40), (80, 24)] {
            let s = screen(&a, w, h);
            assert!(!s.contains(".local"), "{w}x{h}:\n{s}");
            assert!(s.contains("dev-laptop"), "{s}");
            assert!(!s.contains("Dev-Laptop"), "{s}");
        }
        // In a machine's own pane its folders stand alone, another machine's with its name.
        let s = screen(&a, 200, 40);
        assert!(s.contains("  webapp ") && s.contains(" build-x86:service "));
        assert!(!s.contains("dev-laptop:"), "{s}");
        a.select_name("build-x86");
        a.pane = Pane::Detail;
        let s = screen(&a, 200, 50);
        assert!(s.contains("serve off (set by dev-laptop 1m00s ago)"), "{s}");
        a.select_name("dev-laptop.local");
        assert_eq!(
            a.key(KeyCode::Char('t'), KeyModifiers::NONE),
            Some(Request::Act("dev-laptop.local".into(), Action::Tidy))
        );
        assert_eq!(a.message, "tidy now on dev-laptop…");
        // Two machines that differ only by `.local` keep their full names.
        if let Some(v) = a.view.as_mut() {
            v.rows[1].name = "dev-laptop".into();
        }
        let s = screen(&a, 200, 40);
        assert!(s.contains("dev-laptop.local"), "{s}");
    }

    /// Long names, states, crates and origins are cut with `…` (names in the middle, so
    /// `…-07-x86` and `…-08-x86` stay apart), at every width.
    #[test]
    fn long_names_are_cut_cleanly() {
        let a = long_names();
        for w in [60u16, 80, 120] {
            let s = screen(&a, w, 30);
            assert!(s.contains('…'), "{w}:\n{s}");
            assert!(s.contains("07-x86"), "{w}:\n{s}");
            assert!(s.contains("08-x86"), "{w}:\n{s}");
        }
        let s = screen(&a, 200, 40);
        assert!(s.contains("serve+send off and a very…"), "{s}");
        assert!(s.contains("a-crate-with-an-extremely-long-name…"), "{s}");
    }

    /// Wide characters count two columns: a row with them still lines up.
    #[test]
    fn wide_characters_keep_the_columns() {
        let mut a = three();
        if let Some(v) = a.view.as_mut() {
            v.rows[1].name = "ビルドサーバー".into();
        }
        let s = screen(&a, 120, 30);
        let head = line_with(&s, "MACHINE");
        let row = line_with(&s, "ビルド");
        let col = |l: &str, n: &str| fit::width(&l[..l.find(n).unwrap()]);
        assert_eq!(col(head, "STATE"), col(row, "up"), "{s}");
    }

    /// NO_COLOR: no colour in any cell, in every state (emphasis may stay); with colour, the
    /// health symbols carry theirs.
    #[test]
    fn no_color_draws_no_colour() {
        for (name, a) in states() {
            let b = buffer(&a, 120, 30);
            for c in b.content() {
                assert_eq!(c.fg, Color::Reset, "{name}: {c:?}");
                assert_eq!(c.bg, Color::Reset, "{name}: {c:?}");
            }
        }
        let mut a = three();
        a.color = true;
        let b = buffer(&a, 120, 30);
        let s = text_of(&b);
        let fg_of = |needle: &str, sym: &str| {
            let y = s.lines().position(|l| l.contains(needle)).unwrap() as u16;
            (0..b.area.width)
                .map(|x| &b[(x, y)])
                .find(|c| c.symbol() == sym)
                .unwrap()
                .fg
        };
        assert_eq!(fg_of("▲ dev-laptop", "▲"), Color::Yellow);
        assert_eq!(fg_of("build-x86", "●"), Color::Green);
        assert_eq!(fg_of("arm-runner", "✕"), Color::Red);
    }

    /// Health shows by symbol and word as well as colour.
    #[test]
    fn health_has_a_symbol_and_a_word() {
        let v = three().view.unwrap();
        let h: Vec<Health> = v.rows.iter().map(Health::of).collect();
        assert_eq!(h, [Health::Problem, Health::Ok, Health::Offline]);
        let s = crate::farm::view::sample_view();
        let h: Vec<Health> = s.rows.iter().map(Health::of).collect();
        assert_eq!(h, [Health::Ok, Health::Off, Health::Ok, Health::Outdated]);
        let mut newer = s.rows[3].clone();
        newer.summary.problems[0].code = "new_protocol".into();
        assert_eq!(Health::of(&newer).word(), "newer mmrc");
        let mut a = three();
        a.select_name("arm-runner");
        a.pane = Pane::Detail;
        let s = screen(&a, 100, 30);
        assert!(s.contains("✕ offline · lost 3m12s"), "{s}");
    }

    /// No daemon: the table says so with the error and that it retries; the header too.
    #[test]
    fn no_daemon_says_so() {
        let (_, a) = states().into_iter().nth(1).unwrap();
        let s = screen(&a, 80, 20);
        assert!(
            s.lines()
                .next()
                .unwrap()
                .ends_with("✕ daemon not answering"),
            "{s}"
        );
        assert!(
            s.contains("No answer from this machine's mmrc daemon"),
            "{s}"
        );
        assert!(s.contains("start it: mmrc daemon"), "{s}");
        assert!(s.contains("Asked again every second"), "{s}");
        assert!(s.contains("run as plain cargo"), "{s}");
        assert!(screen(&App::new(false), 80, 20).contains("connecting to the mmrc daemon"));
    }

    /// The daemon went away after a view: its last figures stay, dimmed, and the header says
    /// how old they are.
    #[test]
    fn a_lost_daemon_keeps_the_last_view_dimmed() {
        let (_, a) = states().into_iter().nth(6).unwrap();
        let b = buffer(&a, 100, 30);
        let s = text_of(&b);
        assert!(
            s.lines()
                .next()
                .unwrap()
                .contains("✕ daemon not answering · data 12s old"),
            "{s}"
        );
        let y = s.lines().position(|l| l.contains("build-x86")).unwrap() as u16;
        assert!(b[(4, y)].modifier.contains(Modifier::DIM), "{s}");
    }

    /// Old data says it is stale; a paused screen says so and keeps its view.
    #[test]
    fn stale_and_paused_are_shown() {
        let mut a = three();
        a.last_ok = Instant::now().checked_sub(Duration::from_secs(30));
        assert!(
            screen(&a, 100, 20)
                .lines()
                .next()
                .unwrap()
                .ends_with("◌ data 30s old")
        );
        let mut a = three();
        a.key(KeyCode::Char('p'), KeyModifiers::NONE);
        assert!(a.paused);
        a.got_view(Ok(crate::farm::view::sample_view()));
        assert_eq!(
            a.view.as_ref().unwrap().me,
            "dev-laptop.local",
            "kept while paused"
        );
        let s = screen(&a, 100, 20);
        assert!(s.lines().next().unwrap().contains(" PAUSED "), "{s}");
        assert!(line_with(&s, "paused:").contains("p resumes"), "{s}");
        a.key(KeyCode::Char('p'), KeyModifiers::NONE);
        a.got_view(Ok(crate::farm::view::sample_view()));
        assert_eq!(a.view.as_ref().unwrap().me, "node-m");
    }

    /// No other machines yet: the table says how to add one; a filter that matches nothing
    /// says how to clear it.
    #[test]
    fn empty_states_say_what_to_do() {
        let (_, a) = states().into_iter().nth(2).unwrap();
        let s = screen(&a, 80, 20);
        assert!(
            s.contains("Add another machine to share the work: mmrc farm invite"),
            "{s}"
        );
        let mut a = three();
        a.key(KeyCode::Char('/'), KeyModifiers::NONE);
        for c in "zzz".chars() {
            a.key(KeyCode::Char(c), KeyModifiers::NONE);
        }
        let s = screen(&a, 80, 20);
        assert!(s.contains("No machine matches “zzz”"), "{s}");
        assert!(line_with(&s, "zzz▏").starts_with(" filter "), "{s}");
        assert!(!s.contains("MACHINE"), "no header over no rows: {s}");
        a.key(KeyCode::Esc, KeyModifiers::NONE);
        assert!(a.filter.is_empty() && !a.typing);
    }

    /// `?` shows the help over the screen; it scrolls, and Esc, `?` or `q` close it (not
    /// quit).
    #[test]
    fn help_opens_and_closes() {
        let mut a = three();
        a.key(KeyCode::Char('?'), KeyModifiers::NONE);
        assert!(a.help);
        let s = screen(&a, 100, 40);
        assert!(s.contains("Help 1/2 · keys"), "{s}");
        assert!(s.contains("offline or failed"), "{s}");
        let s = screen(&a, 60, 15);
        assert!(s.contains("Help"), "{s}");
        a.key(KeyCode::Char('j'), KeyModifiers::NONE);
        assert_eq!(a.help_scroll, 1);
        assert_eq!(
            a.key(KeyCode::Char('s'), KeyModifiers::NONE),
            None,
            "keys wait"
        );
        a.key(KeyCode::Char('q'), KeyModifiers::NONE);
        assert!(!a.help && !a.quit);
        // Two pages, each whole on a screen of 80×24, no line cut; it opens on the keys.
        a.key(KeyCode::Char('?'), KeyModifiers::NONE);
        let keys = screen(&a, 80, 24);
        a.key(KeyCode::Right, KeyModifiers::NONE);
        let words = screen(&a, 80, 24);
        assert!(keys.contains("restart its daemon*"), "{keys}");
        assert!(
            words.contains("Help 2/2") && words.contains("fell back"),
            "{words}"
        );
        for s in [keys, words] {
            assert!(!s.contains('…') && !s.contains("↑↓ scroll ·"), "{s}");
        }
        a.key(KeyCode::Esc, KeyModifiers::NONE);
        a.key(KeyCode::Char('?'), KeyModifiers::NONE);
        a.key(KeyCode::Esc, KeyModifiers::NONE);
        assert!(!a.help);
    }

    /// Esc goes back a step and never quits.
    #[test]
    fn escape_never_quits() {
        let mut a = three();
        a.key(KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(a.pane, Pane::Detail);
        for _ in 0..3 {
            a.key(KeyCode::Esc, KeyModifiers::NONE);
        }
        assert_eq!(a.pane, Pane::Jobs);
        assert!(!a.quit);
        a.key(KeyCode::Right, KeyModifiers::NONE);
        assert_eq!(a.pane, Pane::Detail);
        a.key(KeyCode::Left, KeyModifiers::NONE);
        assert_eq!(a.pane, Pane::Jobs);
    }

    /// Answers show as done (`✓`) or failed (`✕`); a question shows as one.
    #[test]
    fn messages_show_their_tone() {
        let mut a = three();
        a.answered(
            &Request::Act("build-x86".into(), Action::Tidy),
            Ok(FarmControlReply::Done("tidied 2.1G".into())),
        );
        assert_eq!(a.tone, Tone::Good);
        assert!(screen(&a, 80, 20).contains(" ✓ tidied 2.1G"));
        a.answered(
            &Request::Act("build-x86".into(), Action::Tidy),
            Ok(FarmControlReply::Refused("busy".into())),
        );
        assert!(screen(&a, 80, 20).contains(" ✕ not done: busy"));
        let (_, p) = states().into_iter().nth(10).unwrap();
        let s = screen(&p, 80, 20);
        assert!(s.contains(" ?  restart daemon on build-x86? [y/N]"), "{s}");
        assert!(s.lines().last().unwrap().contains("y do it"), "{s}");
    }

    /// The problems pane shows what is wrong now: a problem comes with the view that has it
    /// and goes with the first view without it. No key hides one (`P` does nothing), and a
    /// filter hides no machine's problem.
    #[test]
    fn problems_follow_the_state() {
        let mut a = three();
        let v = a.view.clone().unwrap();
        assert!(screen(&a, 120, 40).contains("─ Problems 1"));
        assert_eq!(a.key(KeyCode::Char('P'), KeyModifiers::NONE), None);
        assert!(
            screen(&a, 120, 40).contains("─ Problems 1"),
            "P hides nothing"
        );
        let mut worse = v.clone();
        worse.rows[1].summary.problems.push(Problem {
            code: "disk_low".into(),
            text: "9.0G free on the storage drive".into(),
            fix: "free space, or lower cache_size_gb".into(),
        });
        a.got_view(Ok(worse));
        let s = screen(&a, 120, 40);
        assert!(s.contains("─ Problems 2"), "{s}");
        let disk = line_with(&s, "9.0G free");
        assert!(disk.contains("✕ build-x86"), "{s}");
        assert!(disk.contains("→ free space"), "the fix beside it: {s}");
        // The machine that is offline is a problem said once.
        let head = s.lines().next().unwrap();
        assert!(head.contains("✕ 1 offline   ▲ 1 problem "), "{s}");
        // A filter that leaves the machine out still shows its problem.
        a.key(KeyCode::Char('/'), KeyModifiers::NONE);
        for c in "laptop".chars() {
            a.key(KeyCode::Char(c), KeyModifiers::NONE);
        }
        a.key(KeyCode::Enter, KeyModifiers::NONE);
        assert!(screen(&a, 120, 40).contains("9.0G free"));
        a.key(KeyCode::Esc, KeyModifiers::NONE);
        // Fixed on that machine: gone with the next view; all fixed: the pane goes.
        a.got_view(Ok(v.clone()));
        let s = screen(&a, 120, 40);
        assert!(
            !s.contains("9.0G free") && s.contains("─ Problems 1"),
            "{s}"
        );
        let mut fixed = v;
        fixed.rows[0].summary.problems.clear();
        a.got_view(Ok(fixed));
        let s = screen(&a, 120, 40);
        assert!(!s.contains("Problems") && !s.contains("problem"), "{s}");
    }

    /// The jobs of `three()`'s laptop with three that ended a moment ago (done in 3.4 s, failed
    /// after 21 s, a cache hit), oldest first as the daemon sends them.
    fn with_ended() -> App {
        let mut a = three();
        if let Some((_, d)) = a.details.as_mut() {
            let ended = |krate: &str, end: crate::farm::JobEnd, took: u64, ago: u64| JobRow {
                target: String::new(),
                krate: krate.into(),
                origin: "dev-laptop.local:webapp".into(),
                runs_on: "dev-laptop".into(),
                state: end.word(),
                elapsed_ms: took,
                ended: Some(crate::farm::Ended { end, ago_ms: ago }),
                ..JobRow::default()
            };
            d.jobs
                .insert(0, ended("syn", crate::farm::JobEnd::Done, 3400, 1200));
            d.jobs
                .insert(1, ended("ring", crate::farm::JobEnd::Failed, 21_000, 300));
            d.jobs
                .push(ended("libc", crate::farm::JobEnd::Hit, 40, 100));
            crate::farm::book::sort_jobs(&mut d.jobs);
        }
        a
    }

    /// An ended job stays listed with its outcome and how long it took (tenths under ten
    /// seconds), dimmed but for a failure; the title counts what is under way.
    #[test]
    fn ended_jobs_stay_with_their_outcome_and_time() {
        let a = with_ended();
        let s = screen(&a, 120, 40);
        let syn = line_with(&s, "syn ");
        assert!(syn.contains("✓ done") && syn.contains("3.4s"), "{s}");
        let ring = line_with(&s, "ring");
        assert!(ring.contains("✕ failed") && ring.contains("21s"), "{s}");
        assert!(line_with(&s, "libc").contains("✓ cache hit"), "{s}");
        assert!(line_with(&s, "libc").contains("<0.1s"), "{s}");
        assert!(
            s.contains("─ dev-laptop · 1 build · 6 running, 9 remote, 3 queued · 1 for others ─"),
            "{s}"
        );
        let b = buffer(&a, 120, 40);
        let y = |n: &str| s.lines().position(|l| l.contains(n)).unwrap() as u16;
        assert!(b[(3, y("syn "))].modifier.contains(Modifier::DIM), "{s}");
        assert!(!b[(3, y("ring"))].modifier.contains(Modifier::DIM), "{s}");
        // Ended jobs can't be picked to cancel.
        let mut a = a;
        a.key(KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(a.job, Some(12));
    }

    /// A second later the same jobs keep their lines (oldest first), the ended one too, and a
    /// new job comes in at the bottom.
    #[test]
    fn jobs_keep_their_place_across_refreshes() {
        let mut a = with_ended();
        let order = |a: &App| -> Vec<String> {
            let s = screen(a, 120, 40);
            let from = s.lines().position(|l| l.contains("CRATE")).unwrap();
            s.lines()
                .skip(from + 1)
                .take_while(|l| l.starts_with("  ") || l.starts_with("▶ "))
                .map(|l| l.split_whitespace().next().unwrap_or("").to_string())
                .collect()
        };
        let before = order(&a);
        assert_eq!(before, ["ring", "tokio", "syn", "serde_derive", "libc"]);
        if let Some((_, d)) = a.details.as_mut() {
            for j in &mut d.jobs {
                match &mut j.ended {
                    Some(e) => e.ago_ms += 1000,
                    None => j.elapsed_ms += 1000,
                }
            }
            d.jobs.push(JobRow {
                target: String::new(),
                krate: "zstd".into(),
                origin: "build-x86:service".into(),
                state: "served".into(),
                id: 13,
                cancellable: true,
                ..JobRow::default()
            });
            crate::farm::book::sort_jobs(&mut d.jobs);
        }
        let mut after = before.clone();
        after.push("zstd".into());
        assert_eq!(order(&a), after);
    }

    /// The builds' and jobs' column widths come from the terminal's width alone: their headers
    /// stand in the same places whatever the rows hold (short names, long ones, no jobs). The
    /// machines' name and state are as wide as the longest of them needs.
    #[test]
    fn job_column_widths_never_follow_the_rows() {
        let heads = |a: &App, needle: &str| line_with(&screen(a, 160, 40), needle).to_string();
        let short = three();
        let long = long_names();
        let state_at = |a: &App| heads(a, "MACHINE").find("STATE").unwrap();
        assert!(state_at(&short) < state_at(&long));
        assert_eq!(heads(&short, "CRATE"), heads(&long, "CRATE"));
        assert_eq!(heads(&short, "BUILD"), heads(&long, "BUILD"));
        let mut tiny = three();
        if let Some(v) = tiny.view.as_mut() {
            for (r, n) in v.rows.iter_mut().skip(1).zip(["b", "c"]) {
                r.name = n.into();
                r.state = "up".into();
            }
        }
        if let Some((_, d)) = tiny.details.as_mut() {
            d.jobs.truncate(1);
            d.jobs[0].krate = "x".into();
        }
        assert!(state_at(&tiny) <= state_at(&short));
        assert_eq!(heads(&short, "CRATE"), heads(&tiny, "CRATE"));
        // The crate column is wide enough for most names whole.
        let s = screen(&short, 120, 40);
        let h = line_with(&s, "CRATE");
        assert!(
            h.find("FROM").unwrap() - h.find("CRATE").unwrap() >= 24,
            "{s}"
        );
    }

    /// The wheel scrolls the builds and jobs, to their last line and no further, and leaves the
    /// selected machine; what the links moved stands above the keys all the while.
    #[test]
    fn the_wheel_scrolls_the_jobs() {
        use ratatui::crossterm::event::MouseEvent;
        let mut a = app();
        let d = &mut a.details.as_mut().unwrap().1;
        d.jobs = (0..200)
            .map(|i| JobRow {
                target: String::new(),
                id: i,
                krate: format!("crate{i:03}"),
                state: "queued".into(),
                ..Default::default()
            })
            .collect();
        d.network = vec![crate::farm::NetRow {
            machine: "client".into(),
            bytes_sent: 23 << 10,
            bytes_received: 121 << 20,
            plain_received: 606 << 20,
            ..Default::default()
        }];
        let turn = |a: &mut App, kind| {
            let ev = MouseEvent {
                kind,
                column: 1,
                row: 1,
                modifiers: KeyModifiers::NONE,
            };
            on_event(a, Event::Mouse(ev)).0
        };
        let bar = |s: &str| {
            let l: Vec<&str> = s.lines().collect();
            assert!(
                l[l.len() - 2].contains("↔ client: sent 23K, received 121M"),
                "{s}"
            );
        };
        let first = screen(&a, 120, 40);
        let selected = a.selected_name();
        assert!(
            first.contains("crate000") && !first.contains("crate199"),
            "{first}"
        );
        bar(&first);
        assert!(turn(&mut a, MouseEventKind::ScrollDown));
        assert_eq!(a.jobs_scroll, WHEEL as usize);
        for _ in 0..200 {
            turn(&mut a, MouseEventKind::ScrollDown);
        }
        let end = screen(&a, 120, 40);
        assert!(
            end.contains("crate199") && !end.contains("crate000"),
            "{end}"
        );
        bar(&end);
        assert_eq!(a.selected_name(), selected);
        turn(&mut a, MouseEventKind::ScrollUp);
        assert!(!screen(&a, 120, 40).contains("crate199"));
        a.key(KeyCode::PageUp, KeyModifiers::NONE);
        assert_eq!(a.selected_name(), selected);
        assert!(!turn(&mut a, MouseEventKind::Moved), "no redraw");
    }

    /// Several builds of one checkout: each says its build dir, not its command (`mmrc farm
    /// details` has it), the checkout is named once, and a cargo that waits for another's dir says so.
    #[test]
    fn builds_of_one_checkout_are_told_apart() {
        let mut a = app();
        let b = |command: &str, dir: &str, waits| BuildRow {
            origin: "node-m:core".into(),
            command: command.into(),
            dir: dir.into(),
            waits,
            running: 3,
            ..Default::default()
        };
        a.details.as_mut().unwrap().1.builds = vec![
            b("test -p core --lib", "slot-3", false),
            b("test -p io", "slot-4", true),
            b("build --release", "target", false),
        ];
        for w in [80, 120, 200] {
            let s = screen(&a, w, 30);
            assert_eq!(s.matches("  core ").count(), 1, "{w}: {s}");
            assert!(s.contains("slot-4"), "{w}: {s}");
            assert!(!s.contains("COMMAND") && !s.contains("test -p"), "{w}: {s}");
        }
        let s = screen(&a, 120, 30);
        assert!(line_with(&s, "slot-3").contains("  core "), "{s}");
        assert!(
            line_with(&s, "slot-4").contains("waits for another cargo"),
            "{s}"
        );
    }

    /// Each build says the platform it is for, at every width; each job its own where there is
    /// room.
    #[test]
    fn builds_and_jobs_say_their_platform() {
        let mut a = app();
        let d = &mut a.details.as_mut().unwrap().1;
        let host = d.builds[0].clone();
        let one = |dir: &str, targets: &[&str]| BuildRow {
            dir: dir.into(),
            targets: targets.iter().map(|t| t.to_string()).collect(),
            ..host.clone()
        };
        d.builds = vec![
            one("here", &["aarch64-apple-darwin"]),
            one("linux", &["x86_64-unknown-linux-gnu"]),
            one(
                "both",
                &["x86_64-pc-windows-msvc", "wasm32-unknown-unknown"],
            ),
        ];
        d.jobs[0].target = "aarch64-unknown-linux-musl".into();
        for w in [80, 120, 200] {
            let s = screen(&a, w, 30);
            let head = s.lines().find(|l| l.contains("PROGRESS")).unwrap();
            assert!(
                head.contains("ARCH") && head.contains("RUNNING"),
                "{w}: {s}"
            );
            assert!(s.contains("x86_64 Linux"), "{w}: {s}");
        }
        let s = screen(&a, 200, 30);
        assert!(line_with(&s, " here ").contains("arm64 macOS"), "{s}");
        assert!(line_with(&s, " both ").contains("x86_64 Win… +1"), "{s}");
        assert!(line_with(&s, "syn").contains("arm64 Linux"), "{s}");
    }

    /// A long placement rule is cut; it never pushes what is wrong off the header.
    #[test]
    fn a_long_rule_never_hides_the_problems() {
        let mut a = app();
        let v = a.view.as_mut().unwrap();
        v.rows[0].summary.placement = Some(
            "no compiles while Example Studio or Another Long App Name runs (serve off)".into(),
        );
        for w in [80, 120, 160] {
            let s = screen(&a, w, 30);
            let head = s.lines().next().unwrap();
            assert!(head.contains("▲ 1 problem"), "{w}: {head}");
            assert!(head.contains("rule no compiles"), "{w}: {head}");
        }
    }

    /// The usual architectures and job numbers stand whole in their columns.
    #[test]
    fn arch_and_job_numbers_are_not_cut() {
        let mut a = three();
        a.view.as_mut().unwrap().rows[1].summary.host_triple = "aarch64-pc-windows-msvc".into();
        a.details.as_mut().unwrap().1.jobs[0].id = 123_456;
        let s = screen(&a, 200, 40);
        assert!(s.contains("arm64 Windows"), "{s}");
        assert!(s.contains("#123456"), "{s}");
    }

    /// NET shows this machine's interface on its row and, on the others, the link from here
    /// as its slower end: Wi-Fi when either end is.
    #[test]
    fn net_shows_the_slower_end() {
        use crate::net::iface::{Iface, IfaceKind};
        let nic = |kind, mbps| {
            Some(Iface {
                name: "en0".into(),
                kind,
                mbps,
            })
        };
        let mut a = three();
        if let Some(v) = a.view.as_mut() {
            v.rows[0].summary.net = nic(IfaceKind::Ethernet, Some(10_000));
            v.rows[1].summary.net = nic(IfaceKind::WiFi, None);
        }
        let s = screen(&a, 200, 30);
        assert!(line_with(&s, "MACHINE").contains("NET"), "{s}");
        assert!(line_with(&s, "▲ dev-laptop").contains("10 GbE"), "{s}");
        assert!(line_with(&s, "● build-x86").contains("Wi-Fi"), "{s}");
        // This machine on Wi-Fi: every link from it is Wi-Fi.
        if let Some(v) = a.view.as_mut() {
            v.rows[0].summary.net = nic(IfaceKind::WiFi, None);
            v.rows[1].summary.net = nic(IfaceKind::Ethernet, Some(2500));
        }
        let s = screen(&a, 200, 30);
        assert!(line_with(&s, "● build-x86").contains("Wi-Fi"), "{s}");
        assert!(!line_with(&s, "● build-x86").contains("2.5 GbE"), "{s}");
        a.select_name("build-x86");
        a.pane = Pane::Detail;
        let s = screen(&a, 200, 50);
        assert!(
            s.contains("Ethernet, 2.5 Gb/s (en0) · the link from here: Wi-Fi (this machine's end)"),
            "{s}"
        );
    }

    /// While memory holds the queue, each waiting unit's row says so, not why it is not on a
    /// peer (that is in the detail pane), and the jobs' title says once why slots are free. With
    /// all slots busy the rows show the places in the queue. An older daemon's text shows too.
    #[test]
    fn units_waiting_for_memory_say_so() {
        let mut a = app();
        let waits = |krate: &str, state: &str| JobRow {
            krate: krate.into(),
            origin: "node-m:core".into(),
            runs_on: "node-m".into(),
            state: state.into(),
            ..Default::default()
        };
        let slots = |a: &mut App, used: u32| {
            for r in &mut a.view.as_mut().unwrap().rows {
                (r.summary.slots_in_use, r.summary.slots_total) = (used, 32);
            }
        };
        slots(&mut a, 15);
        a.details.as_mut().unwrap().1.jobs = vec![
            waits("syn", "waiting for memory; not sent: other platform"),
            waits("quote", "waiting for memory; not sent: other platform"),
            waits("serde", "waiting for memory; not sent: no room"),
        ];
        let s = screen(&a, 120, 40);
        for k in ["syn", "quote", "serde"] {
            assert!(line_with(&s, k).contains("waiting for memory"), "{s}");
        }
        let title = line_with(&s, "─ node-m ·");
        assert!(title.contains("15/32 slots, waiting for memory"), "{s}");
        assert!(
            !s.contains("other platform") && !s.contains("not sent"),
            "{s}"
        );
        assert!(line_with(&screen(&a, 80, 40), "─ node-m ·").contains("waiting for memory"));
        a.pane = Pane::Detail;
        let s = screen(&a, 120, 60);
        assert!(
            line_with(&s, "15 of 32 busy").contains("waiting for memory"),
            "{s}"
        );
        assert!(
            line_with(&s, "not sent").contains("2 other platform, 1 no room"),
            "{s}"
        );

        a.pane = Pane::Jobs;
        slots(&mut a, 32);
        a.details.as_mut().unwrap().1.jobs = vec![
            waits("syn", "queued 1 of 2; not sent: other platform"),
            waits("quote", "queued: other platform"),
        ];
        let s = screen(&a, 120, 40);
        assert!(line_with(&s, "syn").contains("queued 1 of 2"), "{s}");
        assert!(line_with(&s, "quote").contains("queued"), "{s}");
        assert!(
            !s.contains("other platform") && !s.contains("for memory"),
            "{s}"
        );
    }

    /// The detail pane: state, link, problems, switches, figures, version matrix.
    #[test]
    fn detail_lists_the_machine() {
        let mut a = three();
        a.pane = Pane::Detail;
        let s = screen(&a, 120, 60);
        assert!(s.contains("─ dev-laptop · detail"), "{s}");
        for t in [
            "▲ problem",
            "this machine",
            "✕ peer arm-runner: unreachable",
            "34% busy: mmrc 22%, other programs 12%",
            "18G of 32G (56%)",
            "6 of 10 busy",
            "hit 91% today",
            "arm64 macOS · aarch64-apple-darwin",
            "1.92.0 rustup",
            "cores (8)",
        ] {
            assert!(s.contains(t), "{t}:\n{s}");
        }
        // Short: it pages.
        let s = screen(&a, 80, 15);
        assert!(line_with(&s, "· detail").contains(" 1–"), "{s}");
        a.key(KeyCode::PageDown, KeyModifiers::NONE);
        assert!(a.detail_scroll > 1);
        // Paging down past the end stops there: one PgUp moves the view at once.
        for _ in 0..40 {
            a.key(KeyCode::PageDown, KeyModifiers::NONE);
        }
        let end = screen(&a, 80, 15);
        a.key(KeyCode::PageUp, KeyModifiers::NONE);
        let up = screen(&a, 80, 15);
        assert_ne!(line_with(&end, "· detail"), line_with(&up, "· detail"));
    }

    /// A reply that comes while a question waits never leaves the question armed behind
    /// other text: a reply for the pane keeps the question shown, a one-line one cancels it.
    #[test]
    fn a_reply_never_hides_a_waiting_question() {
        let mut a = app();
        a.select_name("node-s");
        assert_eq!(
            a.key(KeyCode::Char('l'), KeyModifiers::NONE),
            Some(Request::Log("node-s".into()))
        );
        a.key(KeyCode::Char('R'), KeyModifiers::NONE);
        assert!(a.confirm.is_some());
        let question = a.message.clone();
        a.answered(
            &Request::Log("node-s".into()),
            Ok(FarmControlReply::Log(vec!["a line".into()])),
        );
        assert!(matches!(a.pane, Pane::Text(..)));
        assert_eq!(a.message, question);
        assert!(a.confirm.is_some());
        a.answered(
            &Request::Log("node-s".into()),
            Ok(FarmControlReply::Done("done there".into())),
        );
        assert!(a.confirm.is_none());
        assert!(a.message.starts_with("done there"), "{}", a.message);
        assert!(a.message.contains("cancelled"), "{}", a.message);
        assert_eq!(a.key(KeyCode::Char('y'), KeyModifiers::NONE), None);
    }

    /// A peer's detail says what a job there costs this machine, as it learned it, and the
    /// saved time by where it came from.
    #[test]
    fn detail_shows_what_a_job_there_costs() {
        let mut a = three();
        if let Some(v) = a.view.as_mut() {
            v.rows[1].costs = Some(crate::protocol::PeerCosts {
                fixed_ms: Some(600),
                bandwidth: Some(52_000_000),
                speed_permille: Some(1220),
            });
        }
        a.select_name("build-x86");
        a.pane = Pane::Detail;
        let s = screen(&a, 200, 50);
        assert!(
            line_with(&s, "jobs there").contains(
                "a job costs 0.60 s + its bytes at 52 MB/s, compiles at 1.22× this machine's time"
            ),
            "{s}"
        );
        a.select_name("dev-laptop.local");
        let s = screen(&a, 200, 50);
        assert!(!s.contains("jobs there"), "{s}");
        assert!(
            s.contains(&format!(
                "today 1h 5m (cache hits 40m, compiled on peers 25m) · 6h 10m in all since {}",
                crate::daemon::saved::date(1_700_000_000).unwrap()
            )),
            "{s}"
        );
    }

    /// `f` switches the fast mode of the machine picked, `F` of all, on unless all have it; the
    /// column shows each one's.
    #[test]
    fn fast_mode_is_switched_there_or_everywhere() {
        let mut a = three();
        let v = a.view.as_mut().unwrap();
        v.rows[0].summary.dev = "fast opt-level=1".into();
        v.rows[1].summary.dev = "off".into();
        let s = screen(&a, 200, 40);
        assert!(line_with(&s, "● build-x86").contains(" off "), "{s}");
        assert!(line_with(&s, "▲ dev-laptop").contains(" fast* "), "{s}");
        a.select_name("build-x86");
        let act = |m: &str, on: &str| Some(Request::Act(m.into(), Action::Dev(on.into())));
        assert_eq!(
            a.key(KeyCode::Char('f'), KeyModifiers::NONE),
            act("build-x86", "on")
        );
        assert_eq!(a.key(KeyCode::Char('F'), KeyModifiers::NONE), None);
        assert!(
            a.message.contains("on every machine? [y/N]"),
            "{}",
            a.message
        );
        assert_eq!(
            a.key(KeyCode::Char('y'), KeyModifiers::NONE),
            act("all", "on")
        );
        a.view.as_mut().unwrap().rows[1].summary.dev = "fast".into();
        assert_eq!(
            a.key(KeyCode::Char('f'), KeyModifiers::NONE),
            act("build-x86", "off")
        );
        a.key(KeyCode::Char('F'), KeyModifiers::NONE);
        assert_eq!(
            a.key(KeyCode::Char('y'), KeyModifiers::NONE),
            act("all", "off")
        );
        // One that doesn't say.
        a.view.as_mut().unwrap().rows[1].summary.dev = String::new();
        assert_eq!(a.key(KeyCode::Char('f'), KeyModifiers::NONE), None);
        assert!(a.message.contains("no fast mode yet"), "{}", a.message);
    }

    /// Relayed rows are view-only, upgrade included; actions on a peer go out; the
    /// destructive ones ask first.
    #[test]
    fn keys_act_only_where_allowed() {
        let mut a = app();
        a.select_name("node-l");
        assert_eq!(a.key(KeyCode::Char('s'), KeyModifiers::NONE), None);
        assert!(
            a.message.contains("relayed by node-s: view-only"),
            "{}",
            a.message
        );
        assert_eq!(a.key(KeyCode::Char('u'), KeyModifiers::NONE), None);
        assert!(a.confirm.is_none());
        a.select_name("node-s");
        assert_eq!(
            a.key(KeyCode::Char('s'), KeyModifiers::NONE),
            Some(Request::Act("node-s".into(), Action::Serve(true))),
            "serve is off there: s turns it on"
        );
        assert_eq!(a.key(KeyCode::Char('R'), KeyModifiers::NONE), None);
        assert!(a.message.contains("restart daemon on node-s? [y/N]"));
        assert_eq!(
            a.key(KeyCode::Char('y'), KeyModifiers::NONE),
            Some(Request::Act("node-s".into(), Action::Restart))
        );
        assert_eq!(a.key(KeyCode::Char('u'), KeyModifiers::NONE), None);
        assert_eq!(
            a.key(KeyCode::Char('y'), KeyModifiers::NONE),
            Some(Request::Upgrade("node-s".into()))
        );
        a.select_name("node-m");
        assert_eq!(a.key(KeyCode::Char('c'), KeyModifiers::NONE), None);
        assert!(
            a.message.contains("cancel syn from node-l:api"),
            "{}",
            a.message
        );
        assert_eq!(
            a.key(KeyCode::Char('y'), KeyModifiers::NONE),
            Some(Request::Act("node-m".into(), Action::Cancel(7)))
        );
        assert_eq!(a.key(KeyCode::Char('C'), KeyModifiers::NONE), None);
        assert_eq!(a.key(KeyCode::Char('n'), KeyModifiers::NONE), None);
        assert_eq!(a.message, "cancelled");
    }

    /// Turning serve or send off asks first; a key with Ctrl, Alt or Cmd held and pasted
    /// text do nothing.
    #[test]
    fn switches_off_ask_and_stray_keys_do_nothing() {
        let mut a = app();
        a.select_name("node-m");
        for m in [
            KeyModifiers::CONTROL,
            KeyModifiers::ALT,
            KeyModifiers::SUPER,
            KeyModifiers::META,
        ] {
            for c in ['s', 'x', 't', 'r', 'R', 'C', 'u'] {
                assert_eq!(a.key(KeyCode::Char(c), m), None, "{m:?}-{c}");
                assert!(a.confirm.is_none(), "{m:?}-{c}");
            }
        }
        assert_eq!(on_event(&mut a, Event::Paste("sxy".into())), (false, None));
        assert!(a.confirm.is_none());
        assert_eq!(a.key(KeyCode::Char('s'), KeyModifiers::NONE), None);
        assert!(
            a.message.contains("serve off on node-m? [y/N]"),
            "{}",
            a.message
        );
        assert_eq!(a.key(KeyCode::Char('n'), KeyModifiers::NONE), None);
        assert_eq!(a.message, "cancelled");
        assert_eq!(a.key(KeyCode::Char('x'), KeyModifiers::NONE), None);
        assert!(
            a.message.contains("send off on node-m? [y/N]"),
            "{}",
            a.message
        );
        assert_eq!(
            a.key(KeyCode::Char('y'), KeyModifiers::NONE),
            Some(Request::Act("node-m".into(), Action::Send(false)))
        );
    }

    #[test]
    fn filter_sort_and_select() {
        let mut a = app();
        a.key(KeyCode::Char('/'), KeyModifiers::NONE);
        for c in "linux".chars() {
            a.key(KeyCode::Char(c), KeyModifiers::NONE);
        }
        a.key(KeyCode::Enter, KeyModifiers::NONE);
        let names: Vec<_> = a.rows().iter().map(|r| r.name.clone()).collect();
        assert_eq!(names, ["node-l", "node-s"]);
        assert!(screen(&a, 100, 20).contains("filter “linux”: 2 shown"));
        a.key(KeyCode::Esc, KeyModifiers::NONE);
        assert_eq!(a.rows().len(), 4);
        assert!(!a.quit);
        a.key(KeyCode::Down, KeyModifiers::NONE);
        assert_eq!(a.selected_name().as_deref(), Some("ci-03"));
        a.key(KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(a.pane, Pane::Detail);
        let s = screen(&a, 120, 16);
        assert!(s.contains("─ ci-03 · detail"), "{s}");
        a.key(KeyCode::Char('o'), KeyModifiers::NONE);
        assert_eq!(a.sort, Sort::Cpu);
        let s = screen(&a, 120, 16);
        assert!(s.contains("Machines 4 · by cpu"), "{s}");
        assert!(line_with(&s, "MACHINE").contains("CPU▾"), "{s}");
        a.key(KeyCode::End, KeyModifiers::NONE);
        assert_eq!(
            a.selected_name().as_deref(),
            a.rows().last().map(|r| r.name.as_str())
        );
        a.key(KeyCode::Home, KeyModifiers::NONE);
        assert_eq!(a.selected_name().as_deref(), Some("node-m"));
        a.key(KeyCode::Char('q'), KeyModifiers::NONE);
        assert!(a.quit);
    }

    /// 50 machines in a 24-line terminal: the table scrolls to keep the selected
    /// row on screen (and says which rows it shows); grouped, the titles count too.
    #[test]
    fn table_scrolls_to_the_selected_row() {
        let mut a = big(50);
        a.select_name("m40");
        let s = screen(&a, 120, 24);
        let line = line_with(&s, "▶ ● m40");
        assert!(line.contains("arm64 macOS"), "{s}");
        assert!(s.contains(" of 51 ─"), "{s}");
        for _ in 0..30 {
            a.key(KeyCode::Char('k'), KeyModifiers::NONE);
        }
        let s = screen(&a, 120, 24);
        assert!(s.contains("▶ ● m10"), "{s}");
        a.key(KeyCode::Char('g'), KeyModifiers::NONE);
        a.select_name("m49");
        let s = screen(&a, 120, 24);
        assert!(s.contains("▶ ● m49"), "grouped: {s}");
        a.select_name("m01");
        let s = screen(&a, 120, 24);
        assert!(s.contains("▶ ● m01"), "grouped: {s}");
        assert!(s.contains("▸ odd 25"), "its group title shows with it: {s}");
        let keys = s.lines().last().unwrap();
        assert!(keys.starts_with(" ? help"), "the key line stays: {s}");
        a.key(KeyCode::PageUp, KeyModifiers::NONE);
        assert_ne!(a.selected_name().as_deref(), Some("m49"));
    }

    /// Rows are told apart by node, not name: with two rows of one name, j moves
    /// past them and only one is highlighted.
    #[test]
    fn same_names_never_trap_the_selection() {
        let mut a = big(3);
        if let Some(v) = a.view.as_mut() {
            v.rows[1].name = "ubuntu".into();
            v.rows[2].name = "ubuntu".into();
        }
        // Sorted: this machine, m02, then the two `ubuntu`s.
        a.key(KeyCode::Char('j'), KeyModifiers::NONE);
        a.key(KeyCode::Char('j'), KeyModifiers::NONE);
        let first = a.selected.clone();
        assert_eq!(a.selected_name().as_deref(), Some("ubuntu"));
        a.key(KeyCode::Char('j'), KeyModifiers::NONE);
        assert_eq!(a.selected_name().as_deref(), Some("ubuntu"));
        assert_ne!(a.selected, first, "moved on to the other ubuntu");
        let b = buffer(&a, 120, 16);
        let marked: Vec<u16> = (0..16).filter(|&y| b[(0, y)].symbol() == "▶").collect();
        assert_eq!(marked.len(), 1, "one row highlighted");
        assert!(b[(4, marked[0])].modifier.contains(Modifier::REVERSED));
    }

    /// A log shows its end first and scrolls back with PgUp; `w` wraps it.
    #[test]
    fn text_pane_shows_the_end_and_scrolls() {
        let mut a = app();
        let lines: Vec<String> = (1..=200).map(|i| format!("log line {i}")).collect();
        a.answered(
            &Request::Log("node-m".into()),
            Ok(FarmControlReply::Log(lines)),
        );
        let s = screen(&a, 120, 24);
        assert!(s.contains("log line 200"), "{s}");
        assert!(!s.contains("log line 1\n"), "{s}");
        assert!(s.contains("─ node-m · log ─"), "{s}");
        assert!(s.contains("of 200"), "{s}");
        assert!(!s.contains("Problems"), "{s}");
        a.key(KeyCode::PageUp, KeyModifiers::NONE);
        let s = screen(&a, 120, 24);
        assert!(!s.contains("log line 200"), "{s}");
        a.key(KeyCode::Home, KeyModifiers::NONE);
        let s = screen(&a, 120, 24);
        assert!(s.contains("log line 1\n"), "{s}");
        a.key(KeyCode::End, KeyModifiers::NONE);
        assert!(screen(&a, 120, 24).contains("log line 200"));
        // A long line is cut, or wrapped with `w`.
        a.answered(
            &Request::Log("node-m".into()),
            Ok(FarmControlReply::Log(vec![format!(
                "start {} end",
                "x".repeat(100)
            )])),
        );
        let s = screen(&a, 60, 20);
        assert!(
            s.contains("start xxx") && s.contains('…') && !s.contains(" end"),
            "{s}"
        );
        a.key(KeyCode::Char('w'), KeyModifiers::NONE);
        let s = screen(&a, 60, 20);
        assert!(!line_with(&s, "x end").contains('…'), "{s}");
        a.key(KeyCode::Esc, KeyModifiers::NONE);
        assert_eq!(a.pane, Pane::Jobs);
    }

    /// Paused, another machine's jobs still load when it is selected; then they stand still.
    #[test]
    fn a_machine_selected_while_paused_shows_its_jobs() {
        let mut a = app();
        a.key(KeyCode::Char('p'), KeyModifiers::NONE);
        let jobs = |krate: &str| Details {
            jobs: vec![JobRow {
                target: String::new(),
                krate: krate.into(),
                ..a.details.as_ref().unwrap().1.jobs[0].clone()
            }],
            ..Default::default()
        };
        let (first, second, own) = (jobs("first"), jobs("second"), jobs("own"));
        a.got_details("node-m".into(), own);
        assert!(!screen(&a, 120, 30).contains("own"), "frozen");
        a.select_name("node-s");
        a.got_details("node-s".into(), first);
        let s = screen(&a, 120, 30);
        assert!(s.contains("first") && !s.contains("loading"), "{s}");
        a.got_details("node-s".into(), second);
        assert!(screen(&a, 120, 30).contains("first"), "frozen");
    }

    /// A machine whose jobs can't be had shows why, not the jobs of when it last answered; they
    /// stay while this machine's own daemon is what does not answer.
    #[test]
    fn a_machine_that_stops_answering_shows_no_old_jobs() {
        let mut a = app();
        assert!(screen(&a, 120, 30).contains("syn"));
        a.no_details("node-m".into(), "node-m: lost 12s".into(), false);
        let s = screen(&a, 120, 30);
        assert!(!s.contains("syn") && !s.contains("loading"), "{s}");
        assert!(s.contains("no jobs to show: node-m: lost 12s"), "{s}");
        a.key(KeyCode::Char('c'), KeyModifiers::NONE);
        assert!(a.confirm.is_none(), "nothing left to cancel");
        a.got_details("node-m".into(), app().details.unwrap().1);
        assert!(screen(&a, 120, 30).contains("syn"));
        // Its session gone for good: a stub, whatever is held of it.
        if let Some(v) = a.view.as_mut() {
            v.rows[0].link = Link::Stub;
        }
        a.select_name("node-m");
        let s = screen(&a, 120, 30);
        assert!(!s.contains("syn") && s.contains("not connected"), "{s}");
        // This machine's daemon is what does not answer: the last figures stay.
        let mut a = app();
        a.got_view(Err(anyhow::anyhow!("no daemon is running here")));
        a.no_details("node-m".into(), "no daemon is running here".into(), true);
        assert!(screen(&a, 120, 30).contains("syn"));
        // It answered the view before and not this (it restarts): they stay, until it does not
        // answer again.
        let mut a = app();
        let gone = |a: &mut App| a.no_details("node-m".into(), "it is gone".into(), true);
        gone(&mut a);
        assert!(screen(&a, 120, 30).contains("syn"));
        a.got_details("node-m".into(), app().details.unwrap().1);
        gone(&mut a);
        assert!(screen(&a, 120, 30).contains("syn"), "one after an answer");
        gone(&mut a);
        let s = screen(&a, 120, 30);
        assert!(!s.contains("syn"), "{s}");
        assert!(s.contains("no jobs to show: it is gone"), "{s}");
    }

    /// A switch a placement rule holds says so and until when; a build's targets with a long
    /// tail from another machine draw.
    #[test]
    fn a_held_switch_and_odd_targets_show() {
        let mut a = app();
        if let Some(v) = a.view.as_mut() {
            let s = &mut v.rows[0].summary.serve;
            s.on = false;
            s.held = true;
            s.by = Some("a placement rule".into());
        }
        if let Some((_, d)) = a.details.as_mut() {
            d.builds[0].targets = vec!["x +a-very-long-tail-of-a-target".into()];
        }
        screen(&a, 120, 30);
        a.pane = Pane::Detail;
        let s = screen(&a, 160, 40);
        assert!(
            s.contains("serve off (a placement rule, until changed)"),
            "{s}"
        );
    }

    /// A machine the filter hides is not called gone.
    #[test]
    fn a_filtered_out_selection_is_said_to_be_hidden() {
        let mut a = app();
        a.select_name("node-s");
        a.filter = "node-m".into();
        assert_eq!(a.key(KeyCode::Char('s'), KeyModifiers::NONE), None);
        assert!(a.message.contains("filter hides"), "{}", a.message);
    }

    /// A request under way keeps its message until its answer comes, whatever is said between.
    #[test]
    fn a_request_shows_until_it_is_answered() {
        let mut a = app();
        let r = a.key(KeyCode::Char('d'), KeyModifiers::NONE).unwrap();
        let asked = a.message.clone();
        assert!(asked.contains("running doctor…"), "{asked}");
        a.key(KeyCode::Char('o'), KeyModifiers::NONE);
        assert!(a.message.contains("sorted by"), "{}", a.message);
        assert!(a.message_done());
        assert_eq!(a.message, asked);
        assert!(!a.message_done(), "it stays");
        a.answered(&r, Ok(FarmControlReply::Refused("busy".into())));
        assert_eq!(a.message, "not done: busy");
        assert!(a.message_done());
        assert_eq!(a.message, "");
        // A log is fetched apart from the actions, which keep their order.
        let act = |on| Request::Act("node-m".into(), Action::Serve(on));
        assert_eq!(act(true).lane(), act(false).lane());
        assert_ne!(act(true).lane(), Request::Log("node-m".into()).lane());
    }

    /// A doctor report opens at its top, where the FAIL lines are; a log at its end.
    #[test]
    fn a_doctor_report_opens_at_its_top() {
        let mut a = app();
        let text: Vec<String> = (1..=100).map(|i| format!("check {i}.")).collect();
        a.answered(
            &Request::Doctor("node-m".into()),
            Ok(FarmControlReply::Doctor(text.join("\n"))),
        );
        let s = screen(&a, 120, 24);
        assert!(s.contains("check 1.") && !s.contains("check 100."), "{s}");
        a.key(KeyCode::Down, KeyModifiers::NONE);
        let s = screen(&a, 120, 24);
        assert!(!s.contains("check 1.") && s.contains("check 2."), "{s}");
        a.key(KeyCode::End, KeyModifiers::NONE);
        assert!(screen(&a, 120, 24).contains("check 100."));
    }

    /// Tab picks which job c cancels, marked in the list.
    #[test]
    fn tab_picks_the_job_to_cancel() {
        let mut a = app();
        if let Some((_, d)) = a.details.as_mut() {
            let mut j = d.jobs[0].clone();
            j.id = 9;
            j.krate = "big".into();
            j.origin = "ci:big".into();
            d.jobs.push(j);
        }
        a.key(KeyCode::Tab, KeyModifiers::NONE);
        a.key(KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(a.job, Some(9));
        let s = screen(&a, 120, 24);
        assert!(line_with(&s, "big").starts_with("▶ big"), "{s}");
        a.key(KeyCode::Char('c'), KeyModifiers::NONE);
        assert!(
            a.message.contains("cancel big from ci:big"),
            "{}",
            a.message
        );
        assert_eq!(
            a.key(KeyCode::Char('y'), KeyModifiers::NONE),
            Some(Request::Act("node-m".into(), Action::Cancel(9)))
        );
    }

    /// Ctrl-C quits while a filter is typed or a question waits.
    #[test]
    fn ctrl_c_always_quits() {
        let mut a = app();
        a.key(KeyCode::Char('/'), KeyModifiers::NONE);
        a.key(KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert!(a.quit);
        assert_eq!(a.filter, "", "no 'c' typed");
        let mut a = app();
        a.select_name("node-s");
        a.key(KeyCode::Char('R'), KeyModifiers::NONE);
        assert!(a.confirm.is_some());
        assert_eq!(a.key(KeyCode::Char('c'), KeyModifiers::CONTROL), None);
        assert!(a.quit);
    }

    /// A resize draws again at once.
    #[test]
    fn resize_redraws_at_once() {
        let mut a = app();
        assert_eq!(on_event(&mut a, Event::Resize(80, 20)), (true, None));
        assert_eq!(on_event(&mut a, Event::FocusGained), (false, None));
    }

    /// When the selected machine goes, nothing else is acted on in its place.
    #[test]
    fn a_gone_selection_never_falls_back_to_this_machine() {
        let mut a = app();
        a.select_name("node-s");
        if let Some(v) = a.view.as_mut() {
            v.rows.retain(|r| r.name != "node-s");
        }
        assert_eq!(a.key(KeyCode::Char('s'), KeyModifiers::NONE), None);
        assert!(a.message.contains("gone"), "{}", a.message);
        let s = screen(&a, 120, 16);
        assert!(!s.contains('▶'), "nothing highlighted: {s}");
        a.key(KeyCode::Char('j'), KeyModifiers::NONE);
        assert_eq!(a.selected_name().as_deref(), Some("node-m"));
    }

    /// A stub takes no action but the upgrade; a newer one not even that.
    #[test]
    fn stubs_take_only_an_upgrade() {
        let mut a = app();
        if let Some(v) = a.view.as_mut() {
            v.rows[3].manageable = true;
        }
        a.select_name("ci-03");
        assert_eq!(a.key(KeyCode::Char('s'), KeyModifiers::NONE), None);
        assert!(a.message.contains("only an upgrade"), "{}", a.message);
        a.key(KeyCode::Char('u'), KeyModifiers::NONE);
        assert_eq!(a.confirm, Some(Pending::Upgrade("ci-03".into())));
        a.key(KeyCode::Char('n'), KeyModifiers::NONE);
        if let Some(v) = a.view.as_mut() {
            v.rows[3].manageable = false;
            v.rows[3].summary.problems[0].code = "new_protocol".into();
        }
        a.key(KeyCode::Char('u'), KeyModifiers::NONE);
        assert!(a.confirm.is_none());
        assert!(a.message.contains("newer"), "{}", a.message);
    }

    #[test]
    fn sparkline_levels() {
        assert_eq!(
            sparkline(&[Some(0), Some(50), Some(100), None], 100),
            "▁▄█ "
        );
    }

    #[test]
    fn details_text_lists_jobs_with_cancel_ids() {
        let t = super::super::farm::details_text(&app().details.unwrap().1);
        assert!(t.contains("  #7 syn  node-l:api  —  served  3s"), "{t}");
    }

    /// The first two seconds, on 80×24 with twenty builds on three machines: how the farm is, how
    /// busy, what waits and why, how far each build is; the own machine's name is not repeated.
    #[test]
    fn a_busy_farm_says_the_essentials_on_a_small_screen() {
        let s = screen(&fleet(), 80, 24);
        let head = s.lines().next().unwrap();
        for t in ["▲ 1 problem", "slots 48/58", "queued 19", "builds 20"] {
            assert!(head.contains(t), "{t}: {s}");
        }
        let title = line_with(&s, "─ dev-laptop ·");
        assert!(title.contains("queued") && title.contains(" of "), "{s}");
        assert!(line_with(&s, "PROGRESS").contains("QUEUED"), "{s}");
        assert!(line_with(&s, "█░░░░░░░ ~11%").contains("webapp"), "{s}");
        assert!(!s.contains("dev-laptop:"), "{s}");
        // Its slots are full: that is why.
        assert!(
            screen(&fleet(), 140, 40).contains("· all 10 slots busy ─"),
            "{s}"
        );
    }

    /// A machine alone: nothing about links, peers or picking a machine.
    #[test]
    fn a_machine_alone_shows_nothing_of_a_farm() {
        let a = alone();
        for (w, h) in [(80, 24), (140, 40), (220, 50)] {
            let s = screen(&a, w, h);
            assert!(s.lines().next().unwrap().contains("   ● ok   "), "{s}");
            for t in [
                "LINK",
                "NET",
                "REMOTE",
                "remote",
                "▶",
                "↑↓ select",
                "serve off",
                "▾",
            ] {
                assert!(!s.contains(t), "{t} at {w}: {s}");
            }
            assert!(
                s.contains("6 running, 3 queued · 6/10 slots, waiting for memory"),
                "{s}"
            );
            assert!(s.contains("~64%  ~1m left"), "{s}");
        }
    }

    /// The time left stands in steps, not a figure a second; none before it means anything.
    #[test]
    fn the_time_left_is_a_guess_in_steps() {
        let left = |p, secs: u64| draw::time_left(p, secs.saturating_mul(1000));
        assert_eq!(left(2, 60), None);
        assert_eq!(left(50, 3), None);
        assert_eq!(left(50, 30).as_deref(), Some("<1m left"));
        assert_eq!(left(50, 100).as_deref(), Some("~2m left"));
        assert_eq!(left(50, 119).as_deref(), Some("~2m left"));
        assert_eq!(left(30, 200).as_deref(), Some("~10m left"));
        assert_eq!(left(10, 1800).as_deref(), Some("~5h left"));
        assert_eq!(left(10, 400).as_deref(), Some("~1h left"));
        assert_eq!(left(97, 600).as_deref(), Some("nearly"));
        assert_eq!(left(100, u64::MAX).as_deref(), Some("nearly"));
    }

    /// Scrolled, the jobs keep the header of their columns on the first line.
    #[test]
    fn a_scrolled_list_keeps_its_header() {
        let mut a = fleet();
        screen(&a, 120, 30);
        let first = |s: &str| {
            let at = s
                .lines()
                .position(|l| l.starts_with("─ dev-laptop"))
                .unwrap();
            s.lines().nth(at + 1).unwrap().to_string()
        };
        assert!(first(&screen(&a, 120, 30)).contains("BUILD"));
        a.wheel(5);
        assert!(first(&screen(&a, 120, 30)).contains("BUILD"));
        a.wheel(1000);
        let s = screen(&a, 120, 30);
        assert!(first(&s).contains("CRATE"), "{s}");
        // Its last job is on the last line of the pane.
        let last = s.lines().nth(27).unwrap();
        assert!(last.contains("12s"), "{s}");
    }

    /// Sorted by a figure that never stands still, the machines keep their places for a while.
    #[test]
    fn a_sorted_table_holds_still() {
        let mut a = big(3);
        a.key(KeyCode::Char('o'), KeyModifiers::NONE);
        assert_eq!(a.sort, Sort::Cpu);
        let names = |a: &App| -> Vec<String> { a.rows().iter().map(|r| r.name.clone()).collect() };
        let before = names(&a);
        let mut v = a.view.clone().unwrap();
        v.rows[3].summary.cpu = Some(99);
        a.got_view(Ok(v.clone()));
        assert_eq!(names(&a), before, "the next report moves nothing");
        a.order_at = Instant::now().checked_sub(RESORT);
        a.got_view(Ok(v));
        assert_eq!(names(&a)[1], "m02", "a while later it does");
        // A machine that is new comes last until then.
        let mut v = a.view.clone().unwrap();
        let mut new = v.rows[1].clone();
        new.name = "a-new-one".into();
        new.summary.node = [77; 16];
        new.summary.cpu = Some(100);
        v.rows.insert(0, new);
        a.got_view(Ok(v));
        assert_eq!(names(&a).last().unwrap(), "a-new-one");
    }

    fn mouse(a: &mut App, kind: MouseEventKind, row: u16) -> bool {
        let ev = ratatui::crossterm::event::MouseEvent {
            kind,
            column: 6,
            row,
            modifiers: KeyModifiers::NONE,
        };
        on_event(a, Event::Mouse(ev)).0
    }

    /// A click selects the machine under it, a second one opens its detail and closes it;
    /// elsewhere it does nothing, and nothing at all while a question waits.
    #[test]
    fn a_click_selects_a_machine() {
        let click = MouseEventKind::Down(MouseButton::Left);
        let mut a = three();
        let s = screen(&a, 120, 30);
        let y = s.lines().position(|l| l.contains("● build-x86")).unwrap() as u16;
        assert!(!mouse(&mut a, click, 0));
        assert!(!mouse(&mut a, click, y + 20));
        assert!(mouse(&mut a, click, y));
        assert_eq!(a.selected_name().as_deref(), Some("build-x86"));
        assert_eq!(a.pane, Pane::Jobs);
        mouse(&mut a, click, y);
        assert_eq!(a.pane, Pane::Detail);
        mouse(&mut a, click, y);
        assert_eq!(a.pane, Pane::Jobs);
        a.key(KeyCode::Char('R'), KeyModifiers::NONE);
        assert!(!mouse(&mut a, click, y - 1));
        assert!(a.confirm.is_some());
    }

    /// The wheel over a machine table that does not fit scrolls it, whatever is selected; a key
    /// brings the selected machine back.
    #[test]
    fn the_wheel_scrolls_a_long_machine_table() {
        let mut a = big(50);
        assert!(screen(&a, 120, 24).contains("m02"));
        for _ in 0..30 {
            mouse(&mut a, MouseEventKind::ScrollDown, 4);
        }
        let s = screen(&a, 120, 24);
        assert!(s.contains("m49") && !s.contains("▶"), "{s}");
        a.key(KeyCode::Down, KeyModifiers::NONE);
        assert!(screen(&a, 120, 24).contains("▶ ● m00"));
    }

    /// Compiles outside mmrc are worth knowing, but nothing is wrong: no problem is counted or
    /// marked, and the machine's detail has the note.
    #[test]
    fn compiles_outside_mmrc_are_a_note() {
        let mut a = three();
        for r in &mut a.view.as_mut().unwrap().rows {
            r.summary.problems.clear();
        }
        let v = a.view.as_mut().unwrap();
        v.rows[0].summary.problems.push(Problem {
            code: "outside_mmrc".into(),
            text: "1 rustc process ran outside mmrc in /w".into(),
            fix: "never clear RUSTC_WRAPPER".into(),
        });
        let name = v.rows[0].name.clone();
        assert_eq!(Health::of(&v.rows[0]), Health::Ok);
        assert_eq!(crate::farm::view::totals(v).problems, 0);
        assert!(!crate::farm::view::render_status(v).contains('⚠'));
        let s = screen(&a, 120, 40);
        assert!(!s.contains("Problems") && !s.contains("problem"), "{s}");
        a.select_name(&name);
        a.pane = Pane::Detail;
        let s = screen(&a, 120, 50);
        assert!(s.contains("· 1 rustc process ran outside mmrc"), "{s}");
        assert!(!s.contains('▲'), "{s}");
    }

    /// What a machine is missing waits for a yes: it is shown though it is no problem, and `i`
    /// asks once, naming the machine, whichever is selected.
    #[test]
    fn what_a_machine_is_missing_is_offered() {
        let mut a = three();
        for r in &mut a.view.as_mut().unwrap().rows {
            r.summary.problems.clear();
        }
        assert_eq!(a.key(KeyCode::Char('i'), KeyModifiers::NONE), None);
        assert!(a.message.contains("no machine is missing"), "{}", a.message);
        let v = a.view.as_mut().unwrap();
        let r = (v.rows.iter_mut())
            .find(|r| r.link == Link::Peer && r.manageable)
            .unwrap();
        let name = r.name.clone();
        r.summary.problems.push(Problem {
            code: crate::buildtools::MISSING.into(),
            text: "missing ffmpeg: 26 commands stay here".into(),
            fix: format!("mmrc farm install {name} ffmpeg"),
        });
        assert_eq!(crate::farm::view::totals(v).problems, 0);
        let s = screen(&a, 120, 40);
        assert!(s.contains("─ Missing 1"), "{s}");
        assert!(
            s.contains("missing ffmpeg: 26 commands stay here  → Install? Press i"),
            "{s}"
        );
        assert!(!s.contains("Problems") && !s.contains('▲'), "{s}");
        assert_eq!(a.key(KeyCode::Char('i'), KeyModifiers::NONE), None);
        assert!(a.message.starts_with("install ffmpeg on "), "{}", a.message);
        let yes = a.key(KeyCode::Char('y'), KeyModifiers::NONE);
        let names = vec!["ffmpeg".to_string()];
        let without = false;
        assert_eq!(
            yes,
            Some(Request::Act(name, Action::Tools { names, without }))
        );
    }

    /// A problem and its fix are never cut: a fix cut short is no fix. One machine that several
    /// can't reach is one problem.
    #[test]
    fn a_problem_is_told_whole_and_once() {
        let mut a = three();
        let v = a.view.as_mut().unwrap();
        let away = v.rows[0].summary.problems[0].clone();
        v.rows[1].summary.problems.push(away);
        v.rows[1].summary.problems.push(Problem {
            code: "unmanaged".into(),
            text: "1 rustc process ran outside mmrc in …/webapp (run by `zsh`); 2 more in 2 \\
                   other folders"
                .into(),
            fix: "never clear RUSTC_WRAPPER or set RUSTC for cargo (MMRC_DISABLE=1 is the one \\
                  way to bypass mmrc); LASTWORD"
                .into(),
        });
        for (w, h) in [(80, 30), (120, 30), (200, 40)] {
            let s = screen(&a, w, h);
            assert!(s.contains("Problems 2 ─"), "{w}: {s}");
            assert_eq!(s.matches("peer arm-runner").count(), 1, "{w}: {s}");
            assert!(s.contains("LASTWORD"), "{w}: {s}");
        }
        // The selected machine's stand in its detail, the others' above it.
        a.select_name("build-x86");
        a.pane = Pane::Detail;
        let s = screen(&a, 120, 50);
        assert!(s.contains("─ Problems 1 on other machines ─"), "{s}");
        assert_eq!(s.matches("LASTWORD").count(), 1, "{s}");
    }

    /// The key line has the keys that do something now.
    #[test]
    fn the_keys_shown_are_the_ones_that_work() {
        let mut a = app();
        let keys = |a: &App| screen(a, 160, 30).lines().last().unwrap().to_string();
        assert!(keys(&a).contains("Tab pick a job") && !keys(&a).contains("c cancel it"));
        assert!(keys(&a).contains("s serve off"), "{}", keys(&a));
        a.key(KeyCode::Tab, KeyModifiers::NONE);
        assert!(keys(&a).contains("c cancel it"));
        a.select_name("node-s");
        assert!(!keys(&a).contains("Tab") && !keys(&a).contains("u upgrade"));
        assert!(keys(&a).contains("s serve on"), "{}", keys(&a));
        a.view.as_mut().unwrap().rows[3].manageable = true;
        a.select_name("ci-03");
        assert!(keys(&a).contains("u upgrade"), "{}", keys(&a));
    }

    /// A build under way: its units done, running here, on peers and queued.
    fn build(origin: &str, dir: &str, n: [u32; 4], percent: Option<u8>, secs: u64) -> BuildRow {
        let [done, running, remote, queued] = n;
        BuildRow {
            origin: origin.into(),
            dir: dir.into(),
            targets: vec!["aarch64-apple-darwin".into()],
            done,
            running,
            remote,
            queued,
            percent,
            elapsed_ms: secs * 1000,
            ..Default::default()
        }
    }

    /// A job under way, in `state`.
    fn job(krate: &str, origin: &str, state: &str, secs: u64) -> JobRow {
        JobRow {
            krate: krate.into(),
            origin: origin.into(),
            state: state.into(),
            target: "aarch64-apple-darwin".into(),
            elapsed_ms: secs * 1000,
            ..Default::default()
        }
    }

    /// One laptop with no other machine, and one build.
    fn alone() -> App {
        let mut a = three();
        let v = a.view.as_mut().unwrap();
        v.rows.truncate(1);
        v.rows[0].summary.problems.clear();
        v.rows[0].summary.served_jobs = 0;
        v.rows[0].summary.slots_in_use = 6;
        v.rows[0].summary.queued = 3;
        let o = "dev-laptop.local:webapp";
        let (_, d) = a.details.as_mut().unwrap();
        d.builds = vec![build(o, "target", [212, 6, 0, 3], Some(64), 98)];
        d.jobs = vec![
            job("tokio", o, "running", 11),
            job("hyper", o, "running", 9),
            job("rustls", o, "running", 7),
            job("axum", o, "running", 4),
            job("sqlx-core", o, "running", 4),
            job("tower-http", o, "running", 2),
            job("webapp-core", o, "waiting for memory", 2),
            job("webapp-db", o, "waiting for memory", 2),
            job("webapp-api", o, "waiting for memory", 1),
        ];
        a
    }

    /// Three mixed machines, all busy, with twenty builds on this one.
    fn fleet() -> App {
        use crate::net::iface::{Iface, IfaceKind};
        let mut a = three();
        let v = a.view.as_mut().unwrap();
        let nic = |mbps| {
            Some(Iface {
                name: "en0".into(),
                kind: IfaceKind::Ethernet,
                mbps: Some(mbps),
            })
        };
        let hist = |slots: u32, queue: u32| {
            (0..40u32)
                .map(|i| crate::farm::book::Point {
                    cpu: Some(70 + (i * 7 % 30) as u8),
                    slots: slots - i % 3,
                    queue: i * queue / 40,
                    hit: Some(78),
                })
                .collect::<Vec<_>>()
        };
        v.rows[0].history = hist(10, 14);
        let me = &mut v.rows[0].summary;
        me.problems.clear();
        (me.cpu, me.cpu_mmrc) = (Some(100), Some(71));
        (me.slots_in_use, me.queued, me.builds) = (10, 14, 20);
        me.net = nic(10_000);
        (me.hits, me.requests) = (9_100, 10_000);
        me.estimates = Some("compile within 1.9x (scaled by 0.92, n 1776)".into());
        v.rows[1].route = Some("local".into());
        v.rows[1].state = "up (local)".into();
        v.rows[1].history = hist(32, 5);
        let x86 = &mut v.rows[1].summary;
        x86.net = nic(2500);
        let mut mini = x86.clone();
        x86.problems.push(Problem {
            code: "memory".into(),
            text: "memory is short: fewer compiles start there".into(),
            fix: "fewer cores or serve_slots (mmrc farm slots)".into(),
        });
        mini.node = [4; 16];
        mini.host = "mac-mini".into();
        mini.host_triple = "aarch64-apple-darwin".into();
        (mini.cpu, mini.cpu_mmrc) = (Some(99), Some(8));
        (mini.slots_in_use, mini.slots_total, mini.queued) = (6, 16, 0);
        v.rows[2] = Row {
            route: Some("vpn".into()),
            ..row("mac-mini", Link::Peer, "up (vpn)", mini)
        };
        let folders = [
            "webapp",
            "api",
            "ingest",
            "billing-service",
            "search-index-rewrite",
            "agent-07",
            "agent-08",
            "agent-09",
            "agent-10",
            "docs",
        ];
        let crates = [
            "serde",
            "tokio",
            "hyper",
            "syn",
            "ring",
            "rustls",
            "axum",
            "sqlx-core",
            "regex",
            "clap_builder",
        ];
        let (_, d) = a.details.as_mut().unwrap();
        d.builds = (0..20u32)
            .map(|i| {
                let o = format!("dev-laptop.local:{}", folders[i as usize / 2]);
                let dir = if i % 2 == 0 { "target" } else { "slot-1" };
                let n = [i * 23 + 5, u32::from(i % 4 == 0), i % 5 / 2, i % 3 % 2 * 2];
                let percent = (i % 3 == 0).then_some((i * 4 + 11) as u8);
                let mut b = build(&o, dir, n, percent, 400 - u64::from(i) * 17);
                if i % 5 == 0 {
                    b.targets = vec!["x86_64-unknown-linux-gnu".into()];
                }
                b.waits = i == 7;
                b
            })
            .collect();
        d.jobs = (0..40u64)
            .map(|i| {
                let o = format!("dev-laptop.local:{}", folders[i as usize % 10]);
                let k = crates[(i as usize * 3) % 10];
                let secs = 90 - i * 2;
                match i % 8 {
                    0 => job(k, &o, "running", secs),
                    1 => job(k, &o, "following dev-laptop.local:api", secs),
                    2 => job(k, &o, "remote build-x86", secs),
                    3 => job(k, &o, "remote mac-mini", secs),
                    4 => JobRow {
                        id: 40 + i,
                        cancellable: true,
                        ..job(k, "build-x86:service", "served", secs)
                    },
                    5 => JobRow {
                        elapsed_ms: 40,
                        ended: Some(crate::farm::Ended {
                            end: crate::farm::JobEnd::Hit,
                            ago_ms: secs * 1000,
                        }),
                        ..job(k, &o, &crate::farm::JobEnd::Hit.word(), 0)
                    },
                    _ => {
                        let st = format!("queued {} of 14; not sent: other platform", i / 4 + 1);
                        job(k, &o, &st, secs)
                    }
                }
            })
            .collect();
        d.network = vec![
            crate::farm::NetRow {
                machine: "build-x86".into(),
                state: "connected".into(),
                bytes_sent: 4 << 30,
                plain_sent: 9 << 30,
                bytes_received: 2 << 30,
                plain_received: 10 << 30,
                level: Some(6),
                compiles: 687,
                fallbacks: 2,
                ..Default::default()
            },
            crate::farm::NetRow {
                machine: "mac-mini".into(),
                state: "connected".into(),
                bytes_sent: 29 << 20,
                bytes_received: 15 << 20,
                level: Some(3),
                compiles: 15,
                ..Default::default()
            },
        ];
        d.usage = vec![crate::farm::UsageRow {
            machine: "build-x86".into(),
            jobs_received: 73,
            ..Default::default()
        }];
        a
    }

    /// The screen of the manual's picture: three machines, one of them off, and two builds.
    fn picture() -> App {
        use crate::net::iface::{Iface, IfaceKind};
        let mut a = with_ended();
        let v = a.view.as_mut().unwrap();
        for (i, mbps) in [(0, 10_000), (1, 2500)] {
            let s = &mut v.rows[i].summary;
            s.net = Some(Iface {
                name: "en0".into(),
                kind: IfaceKind::Ethernet,
                mbps: Some(mbps),
            });
            (s.hits, s.requests) = (77, 100);
        }
        v.rows[0].summary.queued = 4;
        v.rows[0].summary.slots_in_use = 10;
        v.rows[0].summary.builds = 2;
        v.rows[1].route = Some("local".into());
        v.rows[1].rtt_us = Some(1_400);
        (v.rows[0].summary.gpu, v.rows[1].summary.gpu) = (Some(12), Some(3));
        let p = &mut v.rows[0].summary.problems[0];
        p.text =
            "peer arm-runner: unreachable: arm-runner does not answer: connection refused".into();
        p.fix = "check that arm-runner is on and its mmrc is running: mmrc farm status".into();
        let (_, d) = a.details.as_mut().unwrap();
        d.builds = vec![
            build(
                "dev-laptop.local:docs-site",
                "target",
                [31, 3, 2, 1],
                None,
                21,
            ),
            build(
                "dev-laptop.local:webapp",
                "target",
                [212, 6, 9, 3],
                Some(64),
                98,
            ),
        ];
        d.builds[0].targets = vec!["x86_64-unknown-linux-gnu".into()];
        let o = "dev-laptop.local:webapp";
        d.jobs.retain(|j| j.krate != "ring");
        d.jobs.push(job("axum", o, "running", 9));
        d.jobs.push(job("sqlx-core", o, "queued 1 of 4", 3));
        for j in &mut d.jobs {
            j.target = "aarch64-apple-darwin".into();
        }
        crate::farm::book::sort_jobs(&mut d.jobs);
        d.network = vec![crate::farm::NetRow {
            machine: "build-x86".into(),
            bytes_sent: 212 << 20,
            bytes_received: 96 << 20,
            compiles: 187,
            ..Default::default()
        }];
        a
    }

    /// The buffer with its colours and emphasis, as a terminal is sent it.
    fn ansi_of(b: &Buffer) -> String {
        let mut out = String::new();
        for y in 0..b.area.height {
            let mut skip = 0;
            for x in 0..b.area.width {
                if skip > 0 {
                    skip -= 1;
                    continue;
                }
                let c = &b[(x, y)];
                skip = fit::width(c.symbol()).saturating_sub(1);
                out.push_str("\u{1b}[0");
                for (m, n) in [
                    (Modifier::BOLD, ";1"),
                    (Modifier::DIM, ";2"),
                    (Modifier::REVERSED, ";7"),
                ] {
                    if c.modifier.contains(m) {
                        out.push_str(n);
                    }
                }
                out.push_str(match c.fg {
                    Color::Red => ";31",
                    Color::Green => ";32",
                    Color::Yellow => ";33",
                    Color::Cyan => ";36",
                    _ => "",
                });
                out.push('m');
                out.push_str(c.symbol());
            }
            out.push_str("\u{1b}[0m\n");
        }
        out
    }

    /// Prints the screens to look at: `cargo test --features test-hooks --lib
    /// cli::top::tests::show -- --ignored --nocapture`; with `MMRC_TOP_SHOW=<dir>` they go
    /// there in colour, a file each.
    #[test]
    #[ignore]
    fn show() {
        let dir = std::env::var_os("MMRC_TOP_SHOW").map(std::path::PathBuf::from);
        let mut all = states();
        all.push(("alone", alone()));
        all.push(("fleet", fleet()));
        all.push(("picture", picture()));
        for (name, mut a) in all {
            a.color = true;
            for (w, h) in [
                (60, 15),
                (80, 24),
                (110, 24),
                (132, 22),
                (100, 30),
                (140, 40),
                (220, 50),
            ] {
                match &dir {
                    Some(d) => {
                        let f = format!("{}-{w}x{h}.ansi", name.replace(' ', "-"));
                        std::fs::write(d.join(f), ansi_of(&buffer(&a, w, h))).unwrap();
                    }
                    None => print!("=== {name} {w}x{h}\n{}", screen(&a, w, h)),
                }
            }
        }
    }
}
