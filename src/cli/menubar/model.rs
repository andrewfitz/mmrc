//! What the menu bar item shows, on every platform: its icon's [`Glyph`], its tooltip, and its
//! menu as a list of [`Item`]s, from one [`Snapshot`] of the daemon's status and farm view.
//! Each item has plain lines ([`Item::lines`]), so a plain native menu can show the list as
//! it is; a richer one draws the same items with more care.
//!
//! Everything is from this machine's point of view: a bar's accent part is this machine's work
//! and its grey part other machines' work, and the header is about the builds here.
//!
//! Top to bottom: a header (what goes on, in two lines); what is wrong or waits, each with the
//! command that fixes it right under it; one row per build here (how far it is, when it is
//! done, or what it waits for); one row per machine with how busy it is; what mmrc saved, the
//! cache hits and the disk it uses; then the commands. Those rows ([`Row`]) are one table: a
//! symbol, a name, a small drawing ([`Graphic`]), a figure; each opens a submenu with more
//! about it ([`Item::Fact`]) and the commands for it. Rarely used commands are under More.

pub use super::chips::{Chips, Palette as ChipPalette};
use crate::daemon::daily::Counts;
use crate::farm::book::{FarmView, Link, Row as FarmRow};
use crate::farm::view::{is_up, lifetime_text, totals};
use crate::farm::{Action, Problem};
use crate::placement::control::{PlacementControl, Until};
use crate::placement::live::Report;
use crate::placement::rule::{Choice, Rule, Scope};
use crate::protocol::{BuildStatus, FarmNote, Status};
use std::path::{Path, PathBuf};

/// The most machine rows the menu lists; the rest go in a submenu.
pub const MACHINES_SHOWN: usize = 6;

/// The most build rows the menu lists; the rest go in a submenu, at most [`BUILDS_KEPT`].
pub const BUILDS_SHOWN: usize = 5;
pub const BUILDS_KEPT: usize = 25;

/// The most problems the menu lists; more are gathered in one submenu.
pub const PROBLEMS_SHOWN: usize = 2;

/// The most farm notes the menu lists.
pub const NOTES_SHOWN: usize = 2;

/// The longest a line from the daemon (a problem, its fix) may be, in characters.
pub const LINE_CHARS: usize = 160;

/// The longest a one-line title may be, in characters.
pub const TITLE_CHARS: usize = 44;

/// The longest a machine's or folder's name may be, in characters.
const NAME_CHARS: usize = 40;

/// The most crate names a build's submenu lists.
const CRATES_SHOWN: usize = 3;

/// The days the charts show: a week with today.
pub const DAYS_SHOWN: usize = 7;

/// Problem codes whose fix is an update: listed under the update, not as problems.
const UPGRADE_CODES: [&str; 4] = ["version", "old_protocol", "other_build", "new_protocol"];

/// The daemon's answers at one moment.
#[derive(Clone, Debug, PartialEq)]
pub struct Snapshot {
    /// Its status (what `mmrc status --json` prints); `Err`: why there is none.
    pub status: Result<Status, Down>,
    /// Its farm view (what `mmrc farm status --json` prints); `None`: it gave none.
    pub view: Option<FarmView>,
}

/// Why no daemon status came.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Down {
    /// No daemon listens on the socket.
    NotRunning,
    /// A daemon of another protocol or build answered.
    OtherVersion,
    /// A daemon listens but gave no answer in time, or an odd one.
    NotAnswering,
}

impl Down {
    /// Short, as a command's error says it: `not running`, `not answering`, ...
    pub fn text(&self) -> &'static str {
        match self {
            Down::NotRunning => "not running",
            Down::OtherVersion => "another version: restart it",
            Down::NotAnswering => "not answering",
        }
    }
}

/// What the menu bar item knows besides the daemon's answers.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Local {
    /// It starts at login.
    pub login: bool,
    /// A service can start or restart the daemon it asks.
    pub service: bool,
    /// This binary's version.
    pub version: String,
    /// What came of the last command: its text and whether it went well.
    pub notice: Option<(String, bool)>,
    /// The home directory, which folder paths are shown under (`~/...`).
    pub home: Option<PathBuf>,
}

/// The icon's attention mark, in the corner of the activity it shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Badge {
    None,
    /// A problem is listed.
    Problem,
    /// Units wait for a machine a placement rule chose.
    Waiting,
    /// Machines of the farm run different versions of mmrc.
    Upgrade,
    /// A placement rule is in force.
    Rule,
}

/// How busy this machine is, as the icon shows it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Load {
    Idle,
    /// It compiles on at most half of its cores.
    Some,
    /// It compiles on more, or compiles wait.
    Full,
}

/// What the icon shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Glyph {
    /// No daemon answers (or another version does).
    Down,
    /// The daemon answers: how busy this machine is, whether another machine of the farm
    /// compiles, and a badge.
    Up {
        here: Load,
        farm: bool,
        badge: Badge,
    },
}

impl Glyph {
    /// Every glyph there is.
    #[cfg(any(test, feature = "test-hooks"))]
    pub fn all() -> Vec<Glyph> {
        let mut v = vec![Glyph::Down];
        for badge in [
            Badge::None,
            Badge::Problem,
            Badge::Waiting,
            Badge::Upgrade,
            Badge::Rule,
        ] {
            for here in [Load::Idle, Load::Some, Load::Full] {
                for farm in [false, true] {
                    v.push(Glyph::Up { here, farm, badge });
                }
            }
        }
        v
    }

    /// A name for files and logs: `down`, `idle`, `here-farm-problem`, ...
    #[cfg(feature = "test-hooks")]
    pub fn name(self) -> String {
        match self {
            Glyph::Down => "down".into(),
            Glyph::Up { here, farm, badge } => {
                let mut parts = Vec::new();
                match here {
                    Load::Idle => {}
                    Load::Some => parts.push("some"),
                    Load::Full => parts.push("here"),
                }
                if farm {
                    parts.push("farm");
                }
                if parts.is_empty() {
                    parts.push("idle");
                }
                match badge {
                    Badge::None => {}
                    Badge::Problem => parts.push("problem"),
                    Badge::Waiting => parts.push("waiting"),
                    Badge::Upgrade => parts.push("upgrade"),
                    Badge::Rule => parts.push("rule"),
                }
                parts.join("-")
            }
        }
    }
}

/// How mmrc is, as the header's symbol shows it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Health {
    Healthy,
    /// Builds run here, and nothing is wrong.
    Building,
    /// This many problems are listed.
    Problems(usize),
    /// Units wait for a machine a rule chose; nothing is wrong.
    Waiting,
    /// Machines run different versions; nothing else is wrong.
    Upgrade,
    /// No daemon runs.
    Down,
    /// A daemon of another version runs; builds still go through it.
    Restart,
}

impl Health {
    /// One or two words, for the tooltip and the accessibility label.
    pub fn word(self) -> String {
        match self {
            Health::Healthy | Health::Building => "all is well".into(),
            Health::Problems(1) => "1 problem".into(),
            Health::Problems(n) => format!("{n} problems"),
            Health::Waiting => "compiles waiting".into(),
            Health::Upgrade => "update available".into(),
            Health::Down => "not running".into(),
            Health::Restart => "needs a restart".into(),
        }
    }
}

/// What a machine is doing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Doing {
    /// It compiles this machine's work (this machine's own row: its own builds).
    Building,
    /// It compiles only other machines' work.
    Busy,
    Idle,
    /// It takes no work from other machines (its serve switch is off).
    Paused,
    /// A placement rule keeps it free: it takes no work from others.
    Held,
    /// This machine's units wait for a machine a rule chose.
    Waiting,
    /// Its mmrc is being updated.
    Upgrading,
    /// It does not report: lost, down or refused.
    Offline,
}

/// The small drawing of a row or a fact, in one column of the menu.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Graphic {
    /// A bar filled from the left, in thousandths of its length: `mine` in the accent color,
    /// then `others` (and what runs outside mmrc) in grey; the rest is empty.
    Meter { mine: u16, others: u16 },
    /// A column per value, oldest first, each as high as its share of `top`; with `last`, the
    /// last one (today) stands out.
    Columns {
        values: Vec<u64>,
        top: u64,
        last: bool,
    },
}

impl Graphic {
    /// `mine` and `others` of `total` as a bar.
    pub fn meter(mine: u64, others: u64, total: u64) -> Graphic {
        let part = |n: u64| -> u16 {
            let p = (u128::from(n) * 1000)
                .checked_div(u128::from(total))
                .unwrap_or(0);
            // Something is never drawn as nothing.
            u16::try_from(p.min(1000))
                .unwrap_or(1000)
                .max(u16::from(n > 0 && total > 0) * 10)
        };
        let mine = part(mine);
        Graphic::Meter {
            mine,
            others: part(others).min(1000 - mine),
        }
    }

    /// The drawing as characters: `▮▮▮▪▪▯▯▯`, `▁▃▅▂█`.
    pub fn text(&self) -> String {
        match self {
            Graphic::Meter { mine, others } => {
                const CELLS: u32 = 8;
                super::chips::text(&Chips {
                    mine: (u32::from(*mine) * CELLS).div_ceil(1000),
                    others: ((u32::from(*mine) + u32::from(*others)) * CELLS).div_ceil(1000)
                        - (u32::from(*mine) * CELLS).div_ceil(1000),
                    outside: 0,
                    total: CELLS,
                })
            }
            Graphic::Columns { values, top, .. } => {
                const STEPS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
                const MOST: usize = 12;
                let each = values.len().div_ceil(MOST).max(1);
                values
                    .chunks(each)
                    .map(|c| {
                        let v = c.iter().copied().max().unwrap_or(0).min(*top);
                        STEPS[(u128::from(v) * 7).div_ceil(u128::from((*top).max(1))) as usize]
                    })
                    .collect()
            }
        }
    }
}

/// What a row of the menu's table is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Build,
    Machine,
    /// The time saved.
    Saved,
    /// The cache hits.
    Hits,
    Disk,
}

/// A row of the menu's table; the submenu it is part of ([`Sub`]) has its name, its symbol
/// and what it opens.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    pub kind: Kind,
    /// What it is about: a machine's name in the farm (`local`: this one), a build's dir and
    /// command. An open menu keeps the row on it.
    pub id: String,
    /// More of its name, in secondary text: a build's command, or what it waits for.
    pub note: Option<String>,
    pub graphic: Option<Graphic>,
    /// The figure at its end: `71% · 2 min left`, `12 of 18`, `offline`.
    pub value: String,
    /// Shown fainter: a machine that is offline, a build that has nothing to compile now.
    pub dim: bool,
    /// A machine's slots (none while it is offline or updating).
    pub chips: Option<Chips>,
    /// What a machine does.
    pub doing: Option<Doing>,
}

/// A message's weight, as its symbol and color show it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tone {
    /// Something is wrong.
    Warn,
    /// Worth knowing; nothing is wrong.
    Info,
    /// An update is available.
    Upgrade,
    /// Compiles wait.
    Waiting,
}

/// The symbol before an entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mark {
    /// A problem.
    Warn,
    /// A note.
    Info,
    /// An update is available.
    Upgrade,
    /// Compiles wait.
    Waiting,
    /// A build; one that goes first.
    Build,
    First,
    /// A machine, by its system.
    Mac,
    Linux,
    Windows,
    /// A machine out of the ordinary.
    Paused,
    Held,
    Upgrading,
    Offline,
    /// The figures of this machine.
    Saved,
    Hits,
    Disk,
    /// Commands.
    Place,
    Top,
    Doctor,
    Pause,
    Resume,
    Slots,
    Clean,
    Restart,
    Start,
    Config,
    Add,
    More,
    Quit,
    /// No symbol, but its space: the entry belongs to the one above it.
    Under,
}

impl Mark {
    #[cfg(test)]
    pub const ALL: [Mark; 30] = [
        Mark::Warn,
        Mark::Info,
        Mark::Upgrade,
        Mark::Waiting,
        Mark::Build,
        Mark::First,
        Mark::Mac,
        Mark::Linux,
        Mark::Windows,
        Mark::Paused,
        Mark::Held,
        Mark::Upgrading,
        Mark::Offline,
        Mark::Saved,
        Mark::Hits,
        Mark::Disk,
        Mark::Place,
        Mark::Top,
        Mark::Doctor,
        Mark::Pause,
        Mark::Resume,
        Mark::Slots,
        Mark::Clean,
        Mark::Restart,
        Mark::Start,
        Mark::Config,
        Mark::Add,
        Mark::More,
        Mark::Quit,
        Mark::Under,
    ];
}

/// The program a Terminal command runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Program {
    /// This mmrc binary.
    Mmrc,
    /// `cargo`, as the login shell finds it.
    Cargo,
}

/// What a command does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Command {
    /// Run `program args` in a new Terminal window (a console on other platforms).
    Terminal { program: Program, args: Vec<String> },
    /// Ask the daemon for `action` on `machine` (`local`: this one).
    Act { machine: String, action: Action },
    /// Update these machines to this machine's mmrc, `to`, after asking.
    Upgrade { machines: Vec<String>, to: String },
    /// Ask the daemon for these placement changes, in order (none: nothing to do).
    Place(Vec<PlacementControl>),
    /// Ask the daemon to mark network `id` private, or not private.
    Network { id: String, private: bool },
    /// Ask the daemon to accept the machines that joined on a private network.
    Ack,
    /// Open the file in the default text editor.
    Open(PathBuf),
    /// Restart the daemon (or start it through its service).
    Restart,
    /// Start at login, or not.
    Login(bool),
    /// Quit the menu bar item.
    Quit,
}

impl Command {
    /// `mmrc <args>` in Terminal.
    pub fn mmrc(args: &[&str]) -> Command {
        Command::Terminal {
            program: Program::Mmrc,
            args: args.iter().map(|a| a.to_string()).collect(),
        }
    }

    /// Whether a click on it does nothing (a checked line that shows what is in force).
    pub fn is_none(&self) -> bool {
        matches!(self, Command::Place(list) if list.is_empty())
    }

    /// What the notice says while it runs: `Cleaning up the cache on node-s…`; `None` for one
    /// that says nothing (opening a window, quitting).
    pub fn doing(&self) -> Option<String> {
        match self {
            Command::Act { machine, action } => {
                let on = on(machine);
                Some(match action {
                    Action::Tidy => format!("Cleaning up the cache{on}…"),
                    Action::Serve(true) => format!("Resuming work from other machines{on}…"),
                    Action::Serve(false) => format!("Pausing work from other machines{on}…"),
                    Action::Send(true) => format!("Turning sending back on{on}…"),
                    Action::Slots { cores: Some(n), .. } => {
                        format!("Setting {}{on}…", at_once(*n))
                    }
                    Action::Restart => format!("Restarting mmrc{on}…"),
                    a => format!("{}{on}…", capital(&a.describe())),
                })
            }
            Command::Upgrade { machines, to } => {
                Some(format!("Upgrading {} to {to}…", names(machines, "machine")))
            }
            Command::Place(list) => match list.as_slice() {
                [] => None,
                [PlacementControl::Release] => Some("Compiling what waits here…".into()),
                [PlacementControl::First { .. }] => Some("Changing which builds go first…".into()),
                _ => Some("Changing where compiles go…".into()),
            },
            Command::Network { private: true, .. } => Some("Marking the network private…".into()),
            Command::Network { private: false, .. } => {
                Some("Marking the network not private…".into())
            }
            Command::Ack => Some("Accepting the joins…".into()),
            Command::Restart => Some("Restarting mmrc…".into()),
            _ => None,
        }
    }

    /// What the notice says once it went well, in plain words where the daemon's answer `said`
    /// is written for its log.
    pub fn done(&self, said: &str) -> String {
        let Command::Act { machine, action } = self else {
            return said.to_string();
        };
        let on = on(machine);
        match action {
            Action::Tidy => format!("Cleaning up the cache{on} in the background"),
            // Any other answer names what still keeps it from serving.
            Action::Serve(true) if said == "serving peers' jobs" => {
                format!("Work from other machines is on again{on}")
            }
            Action::Serve(false) => {
                format!("No new work from other machines{on}; what runs there finishes")
            }
            Action::Slots { cores: Some(n), .. } => format!("{} from now on{on}", at_once(*n)),
            _ => said.to_string(),
        }
    }
}

/// ` on node-s`; nothing for this machine.
fn on(machine: &str) -> String {
    if machine == "local" {
        String::new()
    } else {
        format!(" on {machine}")
    }
}

/// `9 compiles at once`.
fn at_once(n: u32) -> String {
    format!("{} at once", count(n as usize, "compile"))
}

/// A command's menu item.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cmd {
    pub title: String,
    pub command: Command,
    pub mark: Option<Mark>,
    pub enabled: bool,
    /// A checkmark item: whether it is checked.
    pub checked: Option<bool>,
    /// Its key with the command key (`t`: ⌘T; `\r`: ⌘↩).
    pub key: Option<char>,
    /// A word or two in a column of its own at the right, in secondary text: a machine's
    /// state (`busy`).
    pub detail: Option<String>,
    pub tooltip: Option<String>,
    /// What a screen reader says for it, when its title alone says too little.
    pub label: Option<String>,
}

impl Cmd {
    fn new(title: impl Into<String>, command: Command) -> Cmd {
        Cmd {
            title: title.into(),
            command,
            mark: None,
            enabled: true,
            checked: None,
            key: None,
            detail: None,
            tooltip: None,
            label: None,
        }
    }

    fn key(mut self, k: char) -> Cmd {
        self.key = Some(k);
        self
    }

    fn mark(mut self, m: Mark) -> Cmd {
        self.mark = Some(m);
        self
    }

    /// It belongs to the message above it: what fixes it.
    fn under(self) -> Cmd {
        self.mark(Mark::Under)
    }

    /// Whether it is set in, under the entry above it.
    pub fn is_under(&self) -> bool {
        self.mark == Some(Mark::Under)
    }

    fn tip(mut self, t: impl Into<String>) -> Cmd {
        self.tooltip = Some(t.into());
        self
    }

    fn enabled(mut self, on: bool) -> Cmd {
        self.enabled = on;
        self
    }

    fn checked(mut self, on: bool) -> Cmd {
        self.checked = Some(on);
        self
    }

    fn detail(mut self, d: impl Into<String>) -> Cmd {
        self.detail = Some(d.into());
        self
    }

    fn label(mut self, l: impl Into<String>) -> Cmd {
        self.label = Some(l.into());
        self
    }

    /// Its title with its detail, for a menu with no column for it: `node-s · busy`.
    pub fn plain_title(&self) -> String {
        match &self.detail {
            Some(d) => format!("{} · {d}", self.title),
            None => self.title.clone(),
        }
    }
}

/// A submenu's item.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sub {
    pub title: String,
    pub mark: Option<Mark>,
    pub items: Vec<Item>,
    pub enabled: bool,
    /// A checkmark item (a choice among others, its choices one level down): whether it is
    /// checked.
    pub checked: Option<bool>,
    /// What is in force, in a column of its own at the right, in secondary text.
    pub detail: Option<String>,
    /// A row of the menu's table: a build, a machine, a figure.
    pub row: Option<Row>,
    pub tooltip: Option<String>,
    /// What a screen reader says for it, when its title alone says too little.
    pub label: Option<String>,
}

impl Sub {
    fn new(title: impl Into<String>, mark: Option<Mark>, items: Vec<Item>) -> Sub {
        Sub {
            title: title.into(),
            mark,
            items,
            enabled: true,
            checked: None,
            detail: None,
            row: None,
            tooltip: None,
            label: None,
        }
    }

    /// Its row, if it is one of `kind`.
    pub fn row_of(&self, kind: Kind) -> Option<&Row> {
        self.row.as_ref().filter(|r| r.kind == kind)
    }

    /// Its title with all it shows beside it, for a menu of plain text:
    /// `node-s  ▮▮▮▪▯▯▯▯  6 of 14`, `Compile On · node-s only`.
    pub fn plain_title(&self) -> String {
        self.text(true)
    }

    /// [`Sub::plain_title`] without its drawing, for a menu that shows an icon in its place.
    pub fn undrawn_title(&self) -> String {
        self.text(false)
    }

    fn text(&self, drawn: bool) -> String {
        let mut out = self.title.clone();
        if let Some(r) = &self.row {
            if let Some(n) = &r.note {
                out.push_str(&format!("  {n}"));
            }
            if let Some(g) = r.graphic.as_ref().filter(|_| drawn) {
                out.push_str(&format!("  {}", g.text()));
            }
            out.push_str(&format!("  {}", r.value));
        }
        if let Some(d) = &self.detail {
            out.push_str(&format!(" · {d}"));
        }
        out
    }
}

/// One entry of the menu, top to bottom.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Item {
    /// The first entry: what goes on, in two lines.
    Header {
        health: Health,
        title: String,
        detail: String,
        tooltip: Option<String>,
    },
    /// What came of the last command.
    Notice {
        text: String,
        ok: bool,
    },
    /// Text that may wrap (a problem), with a hint under it.
    Message {
        tone: Tone,
        text: String,
        hint: Option<String>,
    },
    /// A figure in a submenu: what it is, a small drawing, its value.
    Fact {
        label: String,
        graphic: Option<Graphic>,
        value: String,
    },
    /// A line of text.
    Info(String),
    /// The heading of a section: `Machines`.
    Section(String),
    Command(Cmd),
    Submenu(Sub),
    Separator,
}

impl Item {
    fn fact(label: impl Into<String>, value: impl Into<String>) -> Item {
        Item::Fact {
            label: label.into(),
            graphic: None,
            value: value.into(),
        }
    }

    fn drawn(label: impl Into<String>, graphic: Graphic, value: impl Into<String>) -> Item {
        Item::Fact {
            label: label.into(),
            graphic: Some(graphic),
            value: value.into(),
        }
    }

    /// The entry as plain lines of text (none for a separator; a submenu's title only).
    pub fn lines(&self) -> Vec<String> {
        match self {
            Item::Header { title, detail, .. } => std::iter::once(title.clone())
                .chain(Some(detail.clone()).filter(|d| !d.is_empty()))
                .collect(),
            Item::Notice { text, .. } | Item::Info(text) | Item::Section(text) => {
                vec![text.clone()]
            }
            Item::Message { text, hint, .. } => {
                std::iter::once(text.clone()).chain(hint.clone()).collect()
            }
            Item::Fact {
                label,
                graphic,
                value,
            } => {
                let drawn = graphic.as_ref().map(Graphic::text);
                let parts: Vec<&str> = [drawn.as_deref(), Some(value.as_str())]
                    .into_iter()
                    .flatten()
                    .collect();
                vec![format!("{label}:  {}", parts.join("  "))]
            }
            Item::Command(c) => vec![c.plain_title()],
            Item::Submenu(s) => vec![s.plain_title()],
            Item::Separator => Vec::new(),
        }
    }

    /// How the entry is made, without what it says: a menu shows another item of the same
    /// shape in the same native entry.
    pub fn shape(&self) -> String {
        match self {
            Item::Header { .. } => "header".into(),
            // As high as their text.
            Item::Notice { text, ok } => format!("notice {ok} {text}"),
            Item::Message { tone, text, hint } => format!("message {tone:?} {text} {hint:?}"),
            Item::Fact { graphic, .. } => format!("fact {}", graphic.is_some()),
            Item::Info(_) => "info".into(),
            Item::Section(_) => "section".into(),
            Item::Command(c) => format!(
                "command {} {:?} {} {}",
                c.is_under(),
                c.key,
                c.checked.is_some(),
                c.detail.is_some()
            ),
            Item::Submenu(s) => {
                let inner: Vec<String> = s.items.iter().map(Item::shape).collect();
                format!(
                    "submenu {:?} {} {} [{}]",
                    s.row.as_ref().map(|r| r.kind),
                    s.checked.is_some(),
                    s.detail.is_some(),
                    inner.join("; ")
                )
            }
            Item::Separator => "separator".into(),
        }
    }

    /// What the entry is about: an open menu keeps each entry on what it is about.
    fn about(&self) -> String {
        match self {
            Item::Header { .. } | Item::Separator => String::new(),
            Item::Notice { text, .. } | Item::Message { text, .. } => text.clone(),
            Item::Fact { label: t, .. } | Item::Info(t) | Item::Section(t) => t.clone(),
            Item::Command(c) => format!("{:?}", c.command),
            Item::Submenu(s) => match &s.row {
                Some(r) => format!("{:?} {}", r.kind, r.id),
                // Every new network has the same title: which one is in its commands.
                None => match s.items.iter().find_map(Item::network) {
                    Some(id) => format!("{} {id}", s.title),
                    None => s.title.clone(),
                },
            },
        }
    }

    /// The network the command marks, if it is one that does.
    fn network(&self) -> Option<&str> {
        match self {
            Item::Command(Cmd {
                command: Command::Network { id, .. },
                ..
            }) => Some(id),
            _ => None,
        }
    }

    /// Whether it is the row of a build; with `over`, of one that had nothing to compile when
    /// an open menu last looked.
    fn is_build(&self, over: bool) -> bool {
        matches!(self, Item::Submenu(s)
            if s.row_of(Kind::Build).is_some_and(|r| !over || r.value == OVER))
    }

    /// The build's row `self` once the build has no compile left: its place stays, its figures
    /// go.
    fn over(&self) -> Item {
        let mut out = self.clone();
        if let Item::Submenu(s) = &mut out
            && let Some(r) = &mut s.row
        {
            r.value = OVER.into();
            r.graphic = None;
            r.dim = true;
            s.label = Some(format!("{}, {OVER}", s.title));
        }
        out
    }
}

/// A build's figure in an open menu once it compiles nothing.
const OVER: &str = "no compiles now";

/// Everything the menu bar item shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Content {
    pub glyph: Glyph,
    /// The icon's tooltip and accessibility label.
    pub tooltip: String,
    pub items: Vec<Item>,
}

/// `items` and every item of their submenus, depth first: a submenu, then its items.
fn flatten<'a>(items: &'a [Item], out: &mut Vec<&'a Item>) {
    for i in items {
        out.push(i);
        if let Item::Submenu(s) = i {
            flatten(&s.items, out);
        }
    }
}

impl Content {
    /// Whether the menus of `self` and `other` have entries of the same shapes
    /// ([`Item::shape`]).
    pub fn same_shape(&self, other: &Content) -> bool {
        self.items.len() == other.items.len()
            && self
                .items
                .iter()
                .zip(&other.items)
                .all(|(a, b)| a.shape() == b.shape())
    }

    /// Every item, submenus' too, depth first: an item's place here is the number a menu
    /// entry carries back on a click.
    pub fn flat(&self) -> Vec<&Item> {
        let mut out = Vec::new();
        flatten(&self.items, &mut out);
        out
    }

    /// `self` as shown in an open menu that shows `shown`: `shown`'s entries in their places,
    /// each with the newest of what it is about, so nothing comes, goes or moves under the
    /// pointer. A build that compiles nothing now says so; from the next look on, a build that
    /// came meanwhile takes its row.
    pub fn while_open(&self, shown: &Content) -> Content {
        Content {
            glyph: self.glyph,
            tooltip: self.tooltip.clone(),
            items: in_place(&self.items, &shown.items),
        }
    }
}

/// `fresh` in the places of `shown` ([`Content::while_open`]).
fn in_place(fresh: &[Item], shown: &[Item]) -> Vec<Item> {
    let mut used = vec![false; fresh.len()];
    let mut take = |fits: &dyn Fn(&Item) -> bool| {
        let at = (0..fresh.len()).find(|&i| !used[i] && fits(&fresh[i]))?;
        used[at] = true;
        Some(fresh[at].clone())
    };
    let mut items: Vec<Option<Item>> = (shown.iter())
        .map(|old| {
            let (shape, about) = (old.shape(), old.about());
            let mut new = take(&|i| i.about() == about && i.shape() == shape);
            // The builds of a submenu keep their places in it too.
            if let (Some(Item::Submenu(new)), Item::Submenu(old)) = (&mut new, old)
                && old.items.iter().any(|i| i.is_build(false))
            {
                new.items = in_place(&new.items, &old.items);
            }
            new
        })
        .collect();
    for (new, old) in items.iter_mut().zip(shown) {
        if new.is_none() && old.is_build(true) {
            let shape = old.shape();
            *new = take(&|i| i.is_build(false) && i.shape() == shape);
        }
    }
    (items.into_iter().zip(shown))
        .map(|(new, old)| match new {
            Some(new) => new,
            None if old.is_build(false) => old.over(),
            None => old.clone(),
        })
        .collect()
}

/// What this machine is called in the menu.
pub fn this_machine() -> &'static str {
    crate::placement::this_machine()
}

/// Whether `c` can't be shown as it is: a control character, or one that turns the direction
/// of the text around it (a name from another machine could hide what follows it).
fn odd(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

/// `s` with odd characters ([`odd`]) as spaces, trimmed.
fn clean(s: &str) -> String {
    s.chars()
        .map(|c| if odd(c) { ' ' } else { c })
        .collect::<String>()
        .trim()
        .to_string()
}

/// `s` with control characters as spaces, at most `n` characters (cut at a word, with `…`).
fn cut(s: &str, n: usize) -> String {
    let clean = clean(s);
    if clean.chars().count() <= n {
        return clean;
    }
    let mut out = clip(&clean, n - 1);
    out.push('…');
    out
}

/// `s` (clean) cut to at most `n` characters at a word, with no mark of the cut.
fn clip(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        return s.to_string();
    }
    let mut out: String = s.chars().take(n).collect();
    if let Some(sp) = out.rfind(' ')
        && sp > n / 2
    {
        out.truncate(sp);
    }
    out.truncate(out.trim_end_matches([' ', ',', ';', ':', '(']).len());
    out
}

/// `s` with control characters as spaces, at most [`LINE_CHARS`] characters (cut with `…`).
pub fn short(s: &str) -> String {
    cut(s, LINE_CHARS)
}

/// `s` with its first letter a capital, unless it starts with a command (`mmrc`, `cargo`).
fn capital(s: &str) -> String {
    if ["mmrc", "cargo"]
        .iter()
        .any(|c| s.split_whitespace().next() == Some(c))
    {
        return s.to_string();
    }
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().chain(c).collect(),
        None => String::new(),
    }
}

/// `s` with its first letter in lower case.
fn lower_first(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_lowercase().chain(c).collect(),
        None => String::new(),
    }
}

/// `node-s`, `node-s and node-t`, `3 machines` (`noun` for a count).
fn names(list: &[String], noun: &str) -> String {
    match list {
        [] => format!("no {noun}s"),
        [a] => a.clone(),
        [a, b] => format!("{a} and {b}"),
        _ => format!("{} {noun}s", list.len()),
    }
}

/// `1 unit`, `3 units`.
fn count(n: usize, noun: &str) -> String {
    if n == 1 {
        format!("1 {noun}")
    } else {
        format!("{n} {noun}s")
    }
}

/// A machine's or folder's name as the menu shows it: its end tells `build-eu-01` from
/// `build-eu-02`, so a long one is cut in the middle.
fn named(s: &str) -> String {
    let all: Vec<char> = clean(s).chars().collect();
    if all.len() <= NAME_CHARS {
        return all.into_iter().collect();
    }
    let half = (NAME_CHARS - 1) / 2;
    let (a, b) = (&all[..half], &all[all.len() - half..]);
    format!("{}…{}", String::from_iter(a), String::from_iter(b))
}

/// `240 GiB`, `1.6 TiB`, `820 MiB`: short, for a column.
fn size(bytes: u64) -> String {
    let units = [(40, "TiB"), (30, "GiB"), (20, "MiB")];
    let (shift, unit) = (units.into_iter())
        .find(|(s, _)| bytes >= 1 << s)
        .unwrap_or((20, "MiB"));
    let v = bytes as f64 / (1u64 << shift) as f64;
    if v >= 9.95 {
        format!("{v:.0} {unit}")
    } else {
        format!("{v:.1} {unit}")
    }
}

/// `12,345`.
fn thousands(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// How long: `45 s`, `3 min`, `1h 5m`.
fn span_text(secs: u64) -> String {
    match secs {
        0..60 => format!("{secs} s"),
        60..3600 => format!("{} min", secs / 60),
        _ => format!("{}h {}m", secs / 3600, secs % 3600 / 60),
    }
}

/// What is asked before `machines` are updated to this machine's mmrc, `to`, and what that does.
pub fn upgrade_question(machines: &[String], to: &str) -> (String, String) {
    let mine = lower_first(this_machine());
    let does = match machines {
        [one] => format!("{one} gets {mine}'s mmrc and restarts its daemon."),
        list => format!(
            "{} get {mine}'s mmrc and restart their daemons.",
            list.join(", ")
        ),
    };
    (
        format!("Upgrade {} to mmrc {to}?", names(machines, "machine")),
        format!("{does} Builds running there reconnect and carry on."),
    )
}

/// `dir` under `home` as `~/...`.
fn folder(dir: &Path, home: Option<&Path>) -> String {
    clean(&match home.and_then(|h| dir.strip_prefix(h).ok()) {
        Some(rest) if rest.as_os_str().is_empty() => "~".into(),
        Some(rest) => format!("~/{}", rest.display()),
        None => dir.display().to_string(),
    })
}

/// Short names for `dirs`: each one's last part (`mmrc`), with its parent where two would
/// read the same (`work/app`, `old/app`).
fn leaf_names(dirs: &[PathBuf]) -> Vec<String> {
    let leaf = |d: &Path| {
        d.file_name()
            .map_or_else(|| d.display().to_string(), |n| n.to_string_lossy().into())
    };
    let two = |d: &Path| match d.parent().and_then(|p| p.file_name()) {
        Some(p) => format!("{}/{}", p.to_string_lossy(), leaf(d)),
        None => leaf(d),
    };
    dirs.iter()
        .map(|d| {
            let clash = dirs
                .iter()
                .filter(|o| *o != d && leaf(o) == leaf(d))
                .count()
                > 0;
            if clash { two(d) } else { leaf(d) }
        })
        .collect()
}

/// The farm's rows; this machine's alone, from `st`, when the daemon gave no view.
fn rows_of(s: &Snapshot, st: &Status, version: &str) -> Vec<FarmRow> {
    match &s.view {
        Some(v) if v.rows.iter().any(|r| r.link == Link::Me) => v.rows.clone(),
        _ => {
            let mut problems = Vec::new();
            if let Some(e) = &st.config_error {
                problems.push(Problem {
                    code: "config".into(),
                    text: e.clone(),
                    fix: "fix the config file".into(),
                });
            }
            vec![FarmRow {
                name: "local".into(),
                link: Link::Me,
                route: None,
                rtt_us: None,
                state: "up".into(),
                manageable: true,
                age_ms: None,
                summary: crate::farm::Summary {
                    version: version.into(),
                    problems,
                    ..Default::default()
                },
                history: Vec::new(),
                costs: None,
            }]
        }
    }
}

/// Whether the machine of row `r` (another than this one) compiles now.
fn busy(r: &FarmRow) -> bool {
    let s = &r.summary;
    is_up(r) && (s.slots_in_use > 0 || s.queued > 0)
}

/// How many of this machine's units are at the machine called `name` now, as this machine's
/// daemon, which sent them there, counts them: those that compile, and those whose files are
/// still on their way.
fn mine_on(st: &Status, name: &str) -> u32 {
    let reserved = st
        .peers
        .iter()
        .filter(|p| p.host == name)
        .map(|p| p.running)
        .max()
        .unwrap_or(0);
    let listed = st
        .builds
        .iter()
        .flat_map(|b| &b.remote)
        .filter(|(_, peer)| peer == name)
        .count() as u32;
    reserved.max(listed)
}

/// A problem, with the row it is on (`None`: the farm's own).
struct Found<'a> {
    row: Option<&'a FarmRow>,
    problem: Problem,
}

/// What the menu bar item shows for `s`.
pub fn content(s: &Snapshot, local: &Local) -> Content {
    match &s.status {
        Ok(st) => up(s, st, local),
        Err(down) => down_content(down, local),
    }
}

/// The last entries: the rarely used commands (`rare`, then start at login and the version)
/// one level down, and quit.
fn footer(version: &str, local: &Local, rare: Vec<Item>) -> Vec<Item> {
    let mut more = rare;
    more.push(Item::Command(
        Cmd::new("Open at Login", Command::Login(!local.login)).checked(local.login),
    ));
    more.push(Item::Separator);
    more.push(Item::Info(format!("mmrc {version}")));
    vec![
        Item::Submenu(Sub::new("More", Some(Mark::More), more)),
        Item::Separator,
        Item::Command(
            Cmd::new("Quit mmrc Menu", Command::Quit)
                .mark(Mark::Quit)
                .key('q')
                .tip("Builds keep going through mmrc; only this menu closes."),
        ),
    ]
}

fn doctor() -> Cmd {
    Cmd::new("Run mmrc doctor…", Command::mmrc(&["doctor"]))
        .mark(Mark::Doctor)
        .key('d')
        .tip("Checks everything, with a fix for each problem.")
}

fn notice(local: &Local) -> Option<Item> {
    local.notice.as_ref().map(|(t, ok)| Item::Notice {
        text: cut(t, LINE_CHARS),
        ok: *ok,
    })
}

/// `Set Up mmrc…`, which runs `mmrc setup` in Terminal.
fn set_up() -> Cmd {
    Cmd::new("Set Up mmrc…", Command::mmrc(&["setup"]))
        .tip("Runs mmrc setup in Terminal: it shows its plan and asks first.")
}

fn down_content(down: &Down, local: &Local) -> Content {
    let (health, title, detail) = match down {
        Down::OtherVersion => (
            Health::Restart,
            "mmrc needs a restart",
            "Another version of the daemon is running",
        ),
        Down::NotAnswering => (
            Health::Down,
            "mmrc is not answering",
            "Builds carry on without it",
        ),
        Down::NotRunning => (
            Health::Down,
            "mmrc is not running",
            "Builds run as plain cargo until it starts",
        ),
    };
    let mut items = vec![Item::Header {
        health,
        title: title.into(),
        detail: detail.into(),
        tooltip: None,
    }];
    items.extend(notice(local));
    items.push(Item::Separator);
    let start = match down {
        _ if !local.service => set_up().mark(Mark::Start),
        Down::NotRunning => Cmd::new("Start mmrc", Command::Restart).mark(Mark::Start),
        _ => Cmd::new("Restart mmrc", Command::Restart)
            .mark(Mark::Restart)
            .tip("Builds in progress reconnect and carry on."),
    };
    items.push(Item::Command(start.key('r')));
    items.push(Item::Command(doctor()));
    items.extend(footer(&local.version, local, Vec::new()));
    Content {
        glyph: Glyph::Down,
        tooltip: format!("mmrc: {}", health.word()),
        items,
    }
}
/// The fix of a problem `code` on row `r` (`None`: the farm's own), as an item; `None`: no fix
/// is a click away (doctor says more).
fn fix(code: &str, r: Option<&FarmRow>, st: &Status) -> Option<Cmd> {
    let open_config = || {
        Cmd::new(
            "Open the Config File",
            Command::Open(st.config_file.clone()),
        )
    };
    if code == "farm_port" {
        return Some(open_config());
    }
    let r = r?;
    let me = r.link == Link::Me;
    let reach = me || (r.link == Link::Peer && r.manageable);
    let (machine, on) = if me {
        ("local".to_string(), String::new())
    } else {
        (r.name.clone(), format!(" on {}", named(&r.name)))
    };
    let act = |title: String, action: Action| {
        Cmd::new(
            title,
            Command::Act {
                machine: machine.clone(),
                action,
            },
        )
    };
    match code {
        "disk_low" if reach => Some(act(format!("Clean Up Cache{on}"), Action::Tidy)),
        "swap" if reach && r.summary.serve.on => Some(
            act(
                format!("Pause Work from Other Machines{on}"),
                Action::Serve(false),
            )
            .tip("What runs there finishes; no more comes."),
        ),
        crate::buildtools::MISSING if reach => {
            let action = crate::buildtools::answer(r)?;
            Some(act(format!("{}{on}", capital(&action.describe())), action))
        }
        "config" if me => Some(open_config()),
        "wrapper_drift" if me => Some(
            Cmd::new("Run mmrc setup…", Command::mmrc(&["setup"]))
                .tip("Runs mmrc setup in Terminal: it shows its plan and asks first."),
        ),
        "cross_drive" if me => Some(
            Cmd::new(
                "Build on the Storage Drive…",
                Command::mmrc(&["setup", "--build-dir"]),
            )
            .tip("Runs mmrc setup --build-dir in Terminal: it shows its plan and asks first."),
        ),
        _ => None,
    }
}

/// A problem's one-line title: what is wrong, short, and on which machine.
fn headline(f: &Found) -> String {
    let what = match f.problem.code.as_str() {
        "disk_low" => "Disk low".to_string(),
        "swap" => "Memory is short".to_string(),
        "config" => "Config file error".to_string(),
        "wrapper_drift" => "cargo runs another mmrc".to_string(),
        "cross_drive" => "Target dir on another drive".to_string(),
        "storage_missing" => "Storage folder missing".to_string(),
        "storage_hung" => "Storage drive hangs".to_string(),
        "unreachable" => "Can't be reached".to_string(),
        "toolchain" | "local_toolchain" => "Toolchain problem".to_string(),
        "fallbacks" => "Compiles ran without mmrc".to_string(),
        "outside_mmrc" => "Compiles ran outside mmrc".to_string(),
        crate::buildtools::MISSING => {
            let what = f.problem.text.split(':').next().unwrap_or_default();
            capital(&clip(&clean(what), TITLE_CHARS - 12))
        }
        "farm_port" => "Farm port can't be opened".to_string(),
        "farm_unreadable" => "Farm can't be read".to_string(),
        "farm_copied" => "Copied from another machine".to_string(),
        _ => {
            let first = f.problem.text.split([';', ':', '(']).next().unwrap_or("");
            capital(&clip(&clean(first), TITLE_CHARS - 12))
        }
    };
    match f.row {
        Some(r) if r.link != Link::Me => {
            format!("{}: {}", named(&r.name), lower_first(&what))
        }
        _ => what,
    }
}

/// A size as the daemon writes it (`1.2G`) as `status` does (`1.2 GiB`).
fn spaced_size(word: &str) -> Option<String> {
    let unit = match word.chars().last()? {
        'T' => "TiB",
        'G' => "GiB",
        'M' => "MiB",
        _ => return None,
    };
    let n = &word[..word.len() - 1];
    n.parse::<f64>().ok().map(|_| format!("{n} {unit}"))
}

/// A problem's detail and hint, in plain words; the daemon's own where there is no better.
fn problem_text(f: &Found) -> (String, Option<String>) {
    match (f.problem.code.as_str(), f.row) {
        ("disk_low", Some(r)) => {
            let free = (r.summary.disk_free)
                .map(size)
                .or_else(|| spaced_size(f.problem.text.split_whitespace().next().unwrap_or("")));
            let text = match free {
                Some(free) => format!("{free} free on its storage drive"),
                None => "Little space is free on its storage drive".to_string(),
            };
            let floor = crate::daemon::server::EMERGENCY_FREE >> 30;
            (
                text,
                Some(format!("The cache stops growing below {floor} GiB.")),
            )
        }
        ("swap", _) => ("Fewer compiles start until it has room again".into(), None),
        ("farm_port", _) => (
            "No other machine can reach this one".into(),
            Some("Set farm_port in the config file to a free port.".into()),
        ),
        ("farm_unreadable", _) => (
            "This machine is alone until its farm can be read".into(),
            Some("Make it readable, then restart mmrc.".into()),
        ),
        ("farm_copied", _) => (
            "This machine has its own identity now, and no farm yet".into(),
            Some("Join the farm with a new invite.".into()),
        ),
        ("local_toolchain", _) => (
            capital(&short(&f.problem.text)),
            Some("Building with rustup's toolchain lets others share the work.".into()),
        ),
        ("wrapper_drift", _) => (
            capital(&short(&f.problem.text)),
            Some("Setup points cargo at this mmrc again.".into()),
        ),
        ("cross_drive", _) => (
            capital(&short(&f.problem.text)),
            Some("Build dirs on the storage drive restore by cloning.".into()),
        ),
        (crate::buildtools::MISSING, Some(r)) => (
            capital(&short(
                &crate::buildtools::sentence(&r.name, &f.problem).replace('`', ""),
            )),
            match crate::buildtools::offered(&f.problem).is_empty() {
                // What is to be done by hand.
                true => Some(capital(&short(&f.problem.fix.replace('`', "")))),
                false => Some("Install?".into()),
            },
        ),
        // No hint: the command under it does what the daemon's fix for these says.
        ("fallbacks" | "toolchain" | "unreachable" | "outside_mmrc" | "config", _) => {
            (capital(&short(&f.problem.text)), None)
        }
        _ => (
            capital(&short(&f.problem.text)),
            Some(capital(&short(&f.problem.fix))).filter(|h| !h.is_empty() && !is_command(h)),
        ),
    }
}

/// Whether hint `h` is a command line (`mmrc doctor`, `cargo install …`), not words.
fn is_command(h: &str) -> bool {
    ["mmrc", "cargo"]
        .iter()
        .any(|c| h.split_whitespace().next() == Some(c))
}

/// The command under a problem: its one-click fix, else where its details are.
fn problem_fix(f: &Found, st: &Status) -> Cmd {
    let ask_there = f.row.filter(|r| r.link == Link::Peer && r.manageable);
    fix(&f.problem.code, f.row, st)
        .unwrap_or_else(|| match ask_there {
            Some(r) => Cmd::new(
                format!("Details from {}…", named(&r.name)),
                Command::mmrc(&["farm", "doctor", &r.name]),
            )
            .tip("Runs mmrc doctor on that machine and prints what it says in Terminal."),
            None => Cmd::new("Details in mmrc doctor…", Command::mmrc(&["doctor"])),
        })
        .under()
}

/// A problem: what is wrong and on which machine, its detail under it, then the command that
/// fixes it.
fn problem_items(f: &Found, st: &Status) -> Vec<Item> {
    let (text, hint) = problem_text(f);
    let text = text.trim_end_matches('.').to_string();
    vec![
        Item::Message {
            tone: Tone::Warn,
            text: headline(f),
            hint: Some(match hint {
                // Two sentences, or a line without a full stop.
                Some(h) => format!("{text}. {}.", h.trim_end_matches('.')),
                None => text,
            }),
        },
        Item::Command(problem_fix(f, st)),
    ]
}

/// A note as its submenu: a one-line title, never cut mid-word or with `…`; its detail in
/// plain words; its one-click answers. `joins`: the machines waiting to be accepted.
fn note_menu(n: &FarmNote, joins: usize) -> Sub {
    let (title, text, hint, cmds) = match n {
        FarmNote::NewNetwork { id, machines, .. } => {
            let mark = |private: bool| Command::Network {
                id: id.clone(),
                private,
            };
            (
                "mmrc machines on a new network".to_string(),
                format!(
                    "{} on this network. Is it private?",
                    count(*machines, "mmrc machine")
                ),
                Some("On a private network, new machines join without a code."),
                vec![
                    Cmd::new("Mark Network Private", mark(true))
                        .tip("Machines set up on this network may join this farm without a code."),
                    Cmd::new("Not Private", mark(false))
                        .tip("Joining from this network still takes a code."),
                ],
            )
        }
        FarmNote::OtherFarm { machines } => (
            format!(
                "{} of another farm nearby",
                count(*machines, "mmrc machine")
            ),
            "Join their farm to share compiles and the cache.".to_string(),
            None,
            vec![
                Cmd::new("Join That Farm…", Command::mmrc(&["farm", "join"]))
                    .tip("Runs mmrc farm join in Terminal: it names the farm and asks first."),
            ],
        ),
        FarmNote::PrivateJoin { member, label, .. } => {
            let who = clean(label.strip_suffix(&format!(" ({member})")).unwrap_or(label));
            let who = named(&who);
            let title = format!("{who} joined the farm");
            let accept = if joins > 1 {
                format!("Accept All {joins} Machines")
            } else {
                format!("Accept {who}")
            };
            (
                if title.chars().count() <= TITLE_CHARS {
                    title
                } else {
                    "A machine joined the farm".into()
                },
                "It joined on a private network, without a code.".to_string(),
                Some("Accept it, or remove it from the farm."),
                vec![
                    Cmd::new(accept, Command::Ack)
                        .tip("Accepts every machine that joined on a private network."),
                    Cmd::new(
                        format!("Remove {who}…"),
                        Command::mmrc(&["farm", "remove", member]),
                    )
                    .tip("Runs mmrc farm remove in Terminal: it asks first."),
                ],
            )
        }
    };
    let mut items = vec![
        Item::Message {
            tone: Tone::Info,
            text: text.clone(),
            hint: hint.map(str::to_string),
        },
        Item::Separator,
    ];
    items.extend(cmds.into_iter().map(Item::Command));
    let mut sub = Sub::new(title, Some(Mark::Info), items);
    sub.tooltip = Some(text);
    sub
}

/// What is only worth knowing ([`crate::farm::Problem::is_notice`]), as a note.
fn notice_menu(f: &Found, st: &Status) -> Sub {
    let (text, hint) = problem_text(f);
    let mut sub = Sub::new(
        headline(f),
        Some(Mark::Info),
        vec![
            Item::Message {
                tone: Tone::Info,
                text: text.clone(),
                hint,
            },
            Item::Separator,
            Item::Command(problem_fix(f, st)),
        ],
    );
    let names = crate::buildtools::offered(&f.problem);
    if let Some(r) = f.row.filter(|r| r.manageable && !names.is_empty()) {
        let action = Action::Tools {
            names,
            without: true,
        };
        let machine = r.name.clone();
        let no = Cmd::new("Don't Offer Again", Command::Act { machine, action })
            .tip("That machine goes without: commands that need it stay here.");
        sub.items.push(Item::Command(no));
    }
    sub.tooltip = Some(text);
    sub
}

/// The symbol of a machine of host triple `host` that does nothing out of the ordinary.
fn machine_mark(host: &str) -> Mark {
    if host.contains("windows") {
        Mark::Windows
    } else if host.contains("apple") {
        Mark::Mac
    } else {
        Mark::Linux
    }
}

/// `n` in all, or `—` when not known.
fn or_dash<T>(v: Option<T>, f: impl FnOnce(T) -> String) -> String {
    v.map_or_else(|| crate::farm::view::NONE.to_string(), f)
}

/// The row of machine `r` with its submenu: more about it, and what can be done to it.
/// `report`: this machine's placement; `my_version`: this machine's mmrc.
fn machine(r: &FarmRow, st: &Status, report: &Report, warn: bool, my_version: &str) -> Sub {
    let is_me = r.link == Link::Me;
    let s = &r.summary;
    // The slots in use are what the machine itself says, as in `mmrc top`: a unit whose files are
    // still being sent takes none.
    let sent = if is_me { 0 } else { mine_on(st, &r.name) };
    let (mine, others, total) = if is_me {
        let in_use = st.slots_in_use.saturating_sub(st.slots_outside);
        let others = s.served_jobs.min(in_use);
        (in_use - others, others, st.slots_total)
    } else {
        let in_use = (s.slots_in_use.min(s.slots_total)).saturating_sub(s.slots_outside);
        let mine = sent.min(in_use);
        (mine, in_use - mine, s.slots_total)
    };
    let sending = sent.saturating_sub(mine);
    let outside = if is_me {
        st.slots_outside
    } else {
        s.slots_outside
    };
    let chips = Chips {
        mine,
        others,
        outside,
        total,
    };
    let (held, until) = if is_me {
        (report.serving_held, report.serving_until)
    } else {
        (s.serve.held, s.serve.until)
    };
    let used = format!("{} of {total}", chips.in_use());
    let (doing, value, mark) = if r.state.starts_with("upgrading") {
        (Doing::Upgrading, "upgrading…".into(), Mark::Upgrading)
    } else if r.state.starts_with("upgrade failed") {
        (Doing::Offline, "upgrade failed".into(), Mark::Warn)
    } else if !is_me && !is_up(r) {
        (Doing::Offline, "offline".into(), Mark::Offline)
    } else {
        let kept = if !s.serve.on && !is_me {
            Some((Doing::Paused, "paused", Mark::Paused))
        } else if held {
            Some((Doing::Held, "kept free", Mark::Held))
        } else {
            None
        };
        let plain = machine_mark(&s.host_triple);
        let mark = kept.map_or(plain, |k| k.2);
        if mine > 0 {
            (Doing::Building, used, mark)
        } else if others > 0 || outside > 0 {
            (Doing::Busy, used, mark)
        } else if is_me && !report.waiting.is_empty() {
            (Doing::Waiting, "waiting".into(), Mark::Waiting)
        } else if sending > 0 {
            (Doing::Idle, "sending".into(), mark)
        } else if let Some((d, word, mark)) = kept {
            (d, word.into(), mark)
        } else {
            (Doing::Idle, "idle".into(), plain)
        }
    };
    let shown = !matches!(doing, Doing::Offline | Doing::Upgrading) && total > 0;
    let name = if is_me {
        this_machine().to_string()
    } else {
        named(&r.name)
    };
    let id = if is_me {
        "local".to_string()
    } else {
        r.name.clone()
    };

    // More about it.
    let mut items = Vec::new();
    let me = lower_first(this_machine());
    items.push(Item::fact(
        "Compiling",
        match (mine, others) {
            (0, 0) if sending > 0 => format!("{sending} on their way there"),
            (0, 0) if outside > 0 => {
                format!("outside mmrc, on {}", count(outside as usize, "core"))
            }
            (0, 0) => "nothing".into(),
            (m, 0) if is_me => format!("{m} of its own"),
            (0, o) => format!("{o} for other machines"),
            (m, o) if is_me => format!("{m} of its own, {o} for others"),
            (m, 0) => format!("{m} for {me}"),
            (m, o) => format!("{m} for {me}, {o} for others"),
        },
    ));
    items.push(Item::fact(
        "Waiting for a core",
        match if is_me { st.waiting } else { s.queued } {
            0 => "none".into(),
            n => n.to_string(),
        },
    ));
    let slots: Vec<u64> = r.history.iter().map(|p| u64::from(p.slots)).collect();
    let busiest = slots.iter().copied().max().unwrap_or(0);
    let avg = (slots.iter().sum::<u64>() * 100)
        .checked_div(u64::from(total) * slots.len() as u64)
        .filter(|_| total > 0);
    items.push(Item::drawn(
        "Last 10 minutes",
        Graphic::Columns {
            values: slots,
            top: u64::from(total).max(busiest).max(1),
            last: false,
        },
        or_dash(avg, |a| format!("{}% busy", a.min(100))),
    ));
    let ours = s.cpu_mmrc.unwrap_or(0).min(s.cpu.unwrap_or(0));
    items.push(Item::drawn(
        "CPU",
        Graphic::meter(ours.into(), (s.cpu.unwrap_or(0) - ours).into(), 100),
        or_dash(s.cpu, |c| format!("{c}%")),
    ));
    if let Some(g) = s.gpu {
        items.push(Item::drawn(
            "GPU",
            Graphic::meter(0, g.into(), 100),
            format!("{g}%"),
        ));
    }
    let mem = s.mem_used.zip(s.mem_total);
    items.push(Item::drawn(
        "Memory",
        Graphic::meter(0, mem.map_or(0, |m| m.0), mem.map_or(0, |m| m.1)),
        or_dash(mem, |(u, t)| {
            format!("{:.0} of {}", u as f64 / (1u64 << 30) as f64, size(t))
        }),
    ));
    items.push(Item::fact("Disk free", or_dash(s.disk_free, size)));
    let mut about = Vec::new();
    if !s.host_triple.is_empty() {
        about.push(clean(&crate::farm::arch_text(&s.host_triple)));
    }
    if !s.version.is_empty() {
        about.push(format!("mmrc {}", clean(&s.version)));
    }
    about.extend(match r.route.as_deref() {
        Some("direct") => Some("cable".to_string()),
        Some("local") => Some("local network".into()),
        Some("vpn") => Some("VPN".into()),
        _ => None,
    });
    items.push(Item::fact("System", about.join(", ")));
    if held {
        items.push(Item::Info(match until {
            Some(t) => format!("Kept free by a rule until {}", crate::farm::view::clock(t)),
            None => "Kept free by a rule".into(),
        }));
    }
    items.push(Item::Separator);
    items.extend(manage(r, &id, st, report, my_version));

    let words = match doing {
        Doing::Building | Doing::Busy | Doing::Idle => chips.description(),
        _ if shown && chips.in_use() > 0 => format!("{value}, {}", chips.description()),
        _ => value.clone(),
    };
    let warned = if warn { ", a problem" } else { "" };
    let mut sub = Sub::new(
        name.clone(),
        Some(if warn { Mark::Warn } else { mark }),
        items,
    );
    sub.label = Some(format!("{name}: {words}{warned}"));
    sub.tooltip = (is_me && r.name != "local")
        .then(|| named(&r.name))
        .or_else(|| {
            // Why it is out of the ordinary, in the daemon's words.
            matches!(doing, Doing::Offline | Doing::Upgrading).then(|| short(&r.state))
        });
    sub.row = Some(Row {
        kind: Kind::Machine,
        id,
        note: None,
        graphic: shown
            .then(|| Graphic::meter(mine.into(), (others + outside).into(), total.into())),
        value,
        dim: doing == Doing::Offline,
        chips: shown.then_some(chips),
        doing: Some(doing),
    });
    sub
}

/// The commands for machine `r`, which an action names `id`.
fn manage(r: &FarmRow, id: &str, st: &Status, report: &Report, my_version: &str) -> Vec<Item> {
    let is_me = r.link == Link::Me;
    let s = &r.summary;
    let act = |title: &str, mark: Mark, action: Action| {
        Cmd::new(
            title,
            Command::Act {
                machine: id.to_string(),
                action,
            },
        )
        .mark(mark)
    };
    if !is_me && !(r.link == Link::Peer && r.manageable) {
        return vec![Item::Info(format!(
            "{} can't be managed from here",
            named(&r.name)
        ))];
    }
    if !is_me && !is_up(r) {
        return vec![Item::Command(
            Cmd::new("Why It Is Offline…", Command::mmrc(&["doctor"]))
                .mark(Mark::Doctor)
                .tip("Runs mmrc doctor in Terminal, which looks at the way to each machine."),
        )];
    }
    let mut items = Vec::new();
    if !is_me || !report.members.is_empty() {
        items.push(Item::Command(if is_me {
            serve_command(r, report)
        } else if s.serve.on {
            act(PAUSE, Mark::Pause, Action::Serve(false))
                .tip("What runs there for others finishes; no more comes. Its own builds go on.")
        } else {
            act(RESUME, Mark::Resume, Action::Serve(true))
                .tip("Other machines may send their compiles there again.")
        }));
    }
    items.extend(slots_menu(r, id, st).map(Item::Submenu));
    items.push(Item::Command(
        act("Clean Up Cache", Mark::Clean, Action::Tidy)
            .tip("Removes what no build needs any more. Builds go on."),
    ));
    items.push(Item::Command(if is_me {
        Cmd::new("Restart mmrc", Command::Restart)
            .mark(Mark::Restart)
            .tip("Builds in progress reconnect and carry on.")
    } else {
        act("Restart mmrc", Mark::Restart, Action::Restart)
            .tip("Builds in progress there reconnect and carry on.")
    }));
    let older =
        !s.version.is_empty() && crate::farm::upgrade::compare(&s.version, my_version).is_lt();
    if !is_me && older {
        items.push(Item::Command(upgrade_command(
            std::slice::from_ref(&r.name),
            my_version,
        )));
    }
    items
}

const PAUSE: &str = "Pause Work from Other Machines";
const RESUME: &str = "Resume Work from Other Machines";

/// Pause or resume the work this machine (its row: `r`) does for others; a placement rule that
/// keeps it free stays, but lets it.
fn serve_command(r: &FarmRow, report: &Report) -> Cmd {
    let held_by = (report.machine.as_ref()).filter(|v| report.serving_held && !v.rule.keep_serving);
    if let Some(v) = held_by {
        let (m, h) = picks_of(&v.rule);
        return Cmd::new(RESUME, set(Scope::Machine, m, h, until_of(&v.rule), true))
            .mark(Mark::Resume)
            .tip("Other machines may send their compiles here again; the rule stays.");
    }
    let on = r.summary.serve.on;
    let (title, mark, tip) = if on {
        (
            PAUSE,
            Mark::Pause,
            "Other machines' compiles stop coming here; this machine's still go out.",
        )
    } else {
        (
            RESUME,
            Mark::Resume,
            "Other machines may send their compiles here again.",
        )
    };
    Cmd::new(
        title,
        Command::Act {
            machine: "local".into(),
            action: Action::Serve(!on),
        },
    )
    .mark(mark)
    .tip(tip)
}

/// How many compiles machine `r` runs at once: every core, or fewer to leave room for other
/// work. `None`: how many cores it has is not known.
fn slots_menu(r: &FarmRow, id: &str, st: &Status) -> Option<Sub> {
    let s = &r.summary;
    let kinds: u32 = s.core_kinds.iter().map(|k| k.cpus).sum();
    let cores = match (kinds, &s.cpu_cores) {
        (0, Some(c)) => u32::try_from(c.len()).unwrap_or(0),
        (n, _) => n,
    };
    if cores < 2 {
        return None;
    }
    let now = if r.link == Link::Me {
        st.slots_total
    } else {
        s.slots_total
    };
    let now = now.max(1);
    let mut choices = vec![
        (cores, "every core"),
        ((cores * 3).div_ceil(4), "three quarters"),
        (cores.div_ceil(2), "half"),
        (cores.div_ceil(4), "a quarter"),
    ];
    choices.dedup_by_key(|c| c.0);
    if !choices.iter().any(|c| c.0 == now) {
        choices.push((now, "as set"));
        choices.sort_by_key(|c| std::cmp::Reverse(c.0));
    }
    let items = choices
        .into_iter()
        .map(|(n, what)| {
            Item::Command(
                Cmd::new(
                    n.to_string(),
                    Command::Act {
                        machine: id.to_string(),
                        action: Action::Slots {
                            cores: Some(n),
                            serve_slots: None,
                        },
                    },
                )
                .checked(n == now)
                .detail(what)
                .label(format!("{}, {what}", at_once(n))),
            )
        })
        .collect();
    let mut sub = Sub::new("Compiles at Once", Some(Mark::Slots), items);
    sub.detail = Some(now.to_string());
    sub.tooltip = Some("Fewer leave more of the machine for other work.".into());
    Some(sub)
}

/// The header's title: which machines compile this machine's work.
fn activity(machines: &[Sub], report: &Report) -> String {
    let building: Vec<&Sub> = machines
        .iter()
        .filter(|m| {
            m.row
                .as_ref()
                .is_some_and(|r| r.doing == Some(Doing::Building))
        })
        .collect();
    match building.as_slice() {
        [] if !report.waiting.is_empty() => {
            format!("Waiting for {}", named(&report.waiting[0].machines))
        }
        [] => "Idle".into(),
        [m] => format!("Building on {}", m.title),
        list => format!("Building on {} machines", list.len()),
    }
}

/// Whether compiles wait here for memory: some are queued beside free slots.
fn short_of_memory(st: &Status) -> bool {
    st.slots_in_use < st.slots_total
        && (st.queue.iter()).any(|q| q.state == crate::daemon::state::WAITING_ON_MEMORY)
}

/// The header's second line: how much compiles and waits here; else that nothing does, and
/// whom this machine or the farm helps.
fn compiling(st: &Status, machines: &[Sub], rows: &[FarmRow]) -> String {
    let running: usize = (st.builds.iter())
        .map(|b| b.running.len() + b.remote.len())
        .sum();
    if !st.builds.is_empty() {
        let mut parts = vec![count(st.builds.len(), "build")];
        if running > 0 {
            parts.push(format!("{running} compiling"));
        }
        if st.waiting > 0 {
            parts.push(if short_of_memory(st) {
                format!("{} {}", st.waiting, crate::farm::WAITS_FOR_MEMORY)
            } else {
                format!("{} queued", st.waiting)
            });
        }
        return parts.join(" · ");
    }
    // The other machines whose own builds run.
    let helped = rows
        .iter()
        .filter(|r| r.link != Link::Me && is_up(r))
        .filter(|r| r.summary.builds > 0 || r.summary.local_jobs > 0)
        .count();
    let serving = machines
        .iter()
        .filter_map(|m| m.row.as_ref())
        .filter(|r| r.id == "local" && r.doing == Some(Doing::Busy))
        .any(|r| r.chips.is_some_and(|c| c.others > 0));
    match (serving, helped) {
        (true, 0) => "Compiling for other machines".into(),
        (true, n) => format!("Compiling for {}", count(n, "other machine")),
        (false, 0) => "No builds here now".into(),
        (false, 1) => "No builds here; another machine builds".into(),
        (false, n) => format!("No builds here; {n} other machines build"),
    }
}

/// When build `b` is done, about, from how far it is and how long it took so far: `40 s left`,
/// `2 min left`, `finishing`; `None` while that says too little.
fn left(b: &BuildStatus) -> Option<String> {
    /// Before this much of it, or this long, its pace says nothing.
    const FROM_PERCENT: u64 = 10;
    const FROM_MS: u64 = 5000;
    let p = u64::from(b.percent?);
    if p >= 97 {
        return Some("finishing".into());
    }
    if p < FROM_PERCENT || b.elapsed_ms < FROM_MS {
        return None;
    }
    let secs = b.elapsed_ms * (100 - p) / p / 1000;
    Some(match secs {
        0..10 => "seconds left".into(),
        10..=50 => format!("{} s left", secs.div_ceil(10) * 10),
        _ => format!("{} left", span_text(secs.next_multiple_of(60))),
    })
}

/// The crates `all` in a few words: `tokio, hyper, serde +7`; `None`: none.
fn crates(all: &[&String]) -> Option<String> {
    let mut seen: Vec<&String> = Vec::new();
    for c in all {
        if !seen.contains(c) {
            seen.push(c);
        }
    }
    if seen.is_empty() {
        return None;
    }
    let mut s = (seen.iter().take(CRATES_SHOWN))
        .map(|c| named(c))
        .collect::<Vec<_>>()
        .join(", ");
    if seen.len() > CRATES_SHOWN {
        s.push_str(&format!(" +{}", seen.len() - CRATES_SHOWN));
    }
    Some(s)
}

/// What build `b` waits for, the most of its units first: how many, and what for
/// (`a free core`, `memory`, `node-s, which is offline`, `the same compile in site`).
fn waits(b: &BuildStatus, st: &Status) -> Vec<(usize, String)> {
    let memory = (b.queued.iter())
        .filter(|c| {
            (st.queue.iter())
                .any(|q| q.krate == **c && q.state == crate::daemon::state::WAITING_ON_MEMORY)
        })
        .count();
    let mut out = vec![
        (b.queued.len() - memory, "a free core".to_string()),
        (memory, "memory".to_string()),
    ];
    let mut add = |what: String| match out.iter_mut().find(|(_, w)| *w == what) {
        Some(o) => o.0 += 1,
        None => out.push((1, what)),
    };
    for (_, dir) in &b.following {
        let of = if *dir == b.dir {
            "another build".to_string()
        } else {
            named(&leaf_names(std::slice::from_ref(dir)).remove(0))
        };
        add(format!("the same compile in {of}"));
    }
    for (krate, machines) in &b.waiting {
        let why = (st.rules.waiting.iter())
            .find(|w| w.krate == *krate && w.dir == b.dir)
            .filter(|w| w.cause.alerts())
            .map(|w| format!(", which {}", w.cause.said_of(&w.machines)));
        add(format!("{}{}", named(machines), why.unwrap_or_default()));
    }
    out.retain(|w| w.0 > 0);
    out.sort_by_key(|w| std::cmp::Reverse(w.0));
    out
}

/// Whether the builds of `dir` go first here.
fn goes_first(dir: &Path, report: &Report) -> bool {
    (report.first.as_ref()).is_some_and(|(f, _)| dir.starts_with(&f.dir))
}

/// The row of build `b`, called `name`, with its submenu: more about it, and what can be done
/// for it.
fn build(b: &BuildStatus, name: &str, st: &Status, local: &Local) -> Sub {
    let report = &st.rules;
    let active = b.running.len() + b.remote.len();
    let waits = waits(b, st);
    let first = goes_first(&b.dir, report);
    let path = folder(&b.dir, local.home.as_deref());
    let command = clean(&b.command);
    let stuck = (active == 0).then(|| waits.first()).flatten();

    let mark = if stuck.is_some() {
        Mark::Waiting
    } else if first {
        Mark::First
    } else {
        Mark::Build
    };
    let value = match (b.percent, left(b)) {
        _ if stuck.is_some() => "waiting".into(),
        (Some(p), Some(l)) => format!("{p}% · {l}"),
        (Some(p), None) => format!("{p}%"),
        (None, _) if b.done > 0 => format!("{} done", thousands(b.done.into())),
        _ => "started".into(),
    };
    let note = match stuck {
        Some((_, what)) => Some(format!("for {what}")),
        None => Some(command.clone()).filter(|c| !c.is_empty()),
    };

    let mut items = vec![Item::Section(if command.is_empty() {
        path.clone()
    } else {
        format!("{path}: {command}")
    })];
    let waiting: usize = waits.iter().map(|w| w.0).sum();
    // The units its last runs had, about.
    let of = (b.percent.filter(|p| *p > 0)).map(|p| {
        let seen = u64::from(b.done) + (active + waiting) as u64;
        seen * 100 / u64::from(p)
    });
    items.push(Item::fact(
        "Units done",
        match of {
            Some(of) if of > u64::from(b.done) => {
                format!("{} of about {}", thousands(b.done.into()), thousands(of))
            }
            _ => thousands(b.done.into()),
        },
    ));
    items.push(Item::fact(
        "Building for",
        if b.elapsed_ms == 0 {
            crate::farm::view::NONE.into()
        } else {
            span_text(b.elapsed_ms / 1000)
        },
    ));
    let none = || "nothing".to_string();
    items.push(Item::fact(
        "Compiling here",
        crates(&b.running.iter().collect::<Vec<_>>()).unwrap_or_else(none),
    ));
    let mut there: Vec<(String, usize)> = Vec::new();
    for (_, m) in &b.remote {
        match there.iter_mut().find(|t| t.0 == *m) {
            Some(t) => t.1 += 1,
            None => there.push((m.clone(), 1)),
        }
    }
    there.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let there: Vec<String> = (there.iter())
        .map(|(m, n)| format!("{n} on {}", named(m)))
        .collect();
    items.push(Item::fact(
        "On other machines",
        if there.is_empty() {
            none()
        } else {
            there.join(", ")
        },
    ));
    items.push(Item::fact(
        "Waiting",
        if waits.is_empty() {
            none()
        } else {
            let each: Vec<String> = waits
                .iter()
                .take(2)
                .map(|(n, w)| format!("{n} for {w}"))
                .collect();
            each.join(", ")
        },
    ));
    items.push(Item::Separator);
    items.push(Item::Command(
        Cmd::new(
            if first {
                "Stop Building This First"
            } else {
                "Build This First"
            },
            Command::Place(vec![PlacementControl::First {
                dir: (!first).then(|| b.dir.clone()),
                until: Until::Changed,
            }]),
        )
        .mark(Mark::First)
        .tip("Its compiles take three of every four cores that free up here, until you stop it."),
    ));
    if !report.members.is_empty() {
        items.push(Item::Submenu(folder_menu("Compile On", &b.dir, report)));
    }

    let mut sub = Sub::new(name, Some(mark), items);
    let said = note.as_ref().map(|n| format!(" {n}")).unwrap_or_default();
    sub.label = Some(match stuck {
        Some(_) => format!("{name}: waiting{said}"),
        None => format!("{name}{said}: {value}"),
    });
    sub.tooltip = Some(path);
    sub.row = Some(Row {
        kind: Kind::Build,
        // Checkouts may share a target dir, one building after the other.
        id: format!(
            "{} {} {}",
            b.target_dir.display(),
            b.dir.display(),
            b.command
        ),
        note,
        graphic: (b.percent.filter(|_| stuck.is_none())).map(|p| Graphic::meter(p.into(), 0, 100)),
        value,
        dim: false,
        chips: None,
        doing: None,
    });
    sub
}

/// The rows of the builds here: the folder that goes first, then those that compile, the
/// longest under way first, then those that only wait; past [`BUILDS_SHOWN`] in a submenu.
fn build_rows(st: &Status, local: &Local) -> Vec<Item> {
    let mut builds: Vec<&BuildStatus> = st.builds.iter().collect();
    builds.sort_by_key(|b| {
        (
            !goes_first(&b.dir, &st.rules),
            b.running.is_empty() && b.remote.is_empty(),
            std::cmp::Reverse(b.elapsed_ms),
        )
    });
    let dirs: Vec<PathBuf> = builds.iter().map(|b| b.dir.clone()).collect();
    let names = leaf_names(&dirs);
    let mut rows: Vec<Item> = (builds.iter().zip(&names))
        .take(BUILDS_KEPT)
        .map(|(b, n)| Item::Submenu(build(b, &named(n), st, local)))
        .collect();
    let kept = rows.len();
    // One more row takes no more room than the line that hides it.
    if builds.len() > BUILDS_SHOWN + 1 {
        let mut rest = rows.split_off(BUILDS_SHOWN);
        if builds.len() > kept {
            rest.push(Item::Separator);
            rest.push(Item::Command(
                Cmd::new(
                    format!("{} in mmrc top…", count(builds.len() - kept, "More Build")),
                    Command::mmrc(&["top"]),
                )
                .mark(Mark::Top),
            ));
        }
        rows.push(Item::Submenu(Sub::new(
            count(builds.len() - BUILDS_SHOWN, "More Build"),
            Some(Mark::More),
            rest,
        )));
    }
    rows
}

/// The last [`DAYS_SHOWN`] days' counts, oldest first, today last; a day with no work is empty.
fn last_days(st: &Status, today_saved: Option<u64>) -> Vec<Counts> {
    let today = match st.rules.now {
        0 => st.days.last().map_or(0, |d| d.day),
        now => crate::daemon::daily::local_day(now),
    };
    let mut days: Vec<Counts> = (0..DAYS_SHOWN as i64)
        .rev()
        .map(|ago| {
            let day = today - ago;
            (st.days.iter().find(|d| d.day == day)).map_or(
                Counts {
                    day,
                    ..Counts::default()
                },
                |d| *d,
            )
        })
        .collect();
    // As the header of `mmrc status` counts it, a moment newer.
    if let (Some(secs), Some(t)) = (today_saved, days.last_mut()) {
        t.hit_ms_saved = (secs * 1000).saturating_sub(t.remote_ms_saved);
    }
    days
}

/// `Today`, `Yesterday`, `Tuesday`: the day `ago` days before `today` (days since the epoch).
fn day_name(today: i64, ago: usize) -> &'static str {
    const NAMES: [&str; 7] = [
        "Thursday",
        "Friday",
        "Saturday",
        "Sunday",
        "Monday",
        "Tuesday",
        "Wednesday",
    ];
    match ago {
        0 => "Today",
        1 => "Yesterday",
        // The epoch was a Thursday.
        n => NAMES[(today - n as i64).rem_euclid(7) as usize],
    }
}

fn saved_secs(c: &Counts) -> u64 {
    c.hit_ms_saved
        .saturating_add(c.remote_ms_saved)
        .div_ceil(1000)
}

/// The rows of what this machine gained: the time saved and the cache hits today, each with
/// its week, and the disk mmrc uses.
fn gains(s: &Snapshot, st: &Status, me: Option<&FarmRow>, farm: bool) -> Vec<Item> {
    let sum = me.map(|r| &r.summary);
    let days = last_days(st, sum.map(|s| s.saved_today_secs));
    let today = days.last().copied().unwrap_or_default();
    let all: Vec<u64> = days.iter().map(saved_secs).collect();
    let top = all.iter().copied().max().unwrap_or(0).max(1);
    let week: u64 = all.iter().sum();
    let row = |kind, title: &str, mark, graphic, value: String, items| {
        let mut sub = Sub::new(title, Some(mark), items);
        sub.label = Some(format!("{title}: {value}"));
        sub.row = Some(Row {
            kind,
            id: String::new(),
            note: None,
            graphic,
            value,
            dim: false,
            chips: None,
            doing: None,
        });
        Item::Submenu(sub)
    };

    let newest = || days.iter().rev().enumerate();
    let mut saved: Vec<Item> = newest()
        .map(|(ago, c)| {
            let v = saved_secs(c);
            Item::drawn(
                day_name(today.day, ago),
                Graphic::meter(v, 0, top),
                lifetime_text(v),
            )
        })
        .collect();
    saved.push(Item::Separator);
    saved.push(Item::fact("Last 7 days", lifetime_text(week)));
    if let Some(m) = sum.filter(|s| s.saved_total_secs > 0) {
        saved.push(Item::fact(
            match crate::daemon::saved::date(m.saved_since) {
                Some(d) => format!("Since {d}"),
                None => "In all".into(),
            },
            lifetime_text(m.saved_total_secs),
        ));
    }
    if let Some(t) = s.view.as_ref().filter(|_| farm).map(totals) {
        saved.push(Item::fact(
            "All machines today",
            lifetime_text(t.saved_today_secs),
        ));
        saved.push(Item::fact(
            "All machines in all",
            lifetime_text(t.saved_total_secs),
        ));
    }

    let rate = |c: &Counts| or_dash(c.hit_percent(), |p| format!("{p}%"));
    let mut hits: Vec<Item> = newest()
        .map(|(ago, c)| {
            Item::drawn(
                day_name(today.day, ago),
                Graphic::meter(c.hits.min(c.requests), 0, c.requests),
                match c.requests {
                    0 => "no builds".into(),
                    n => format!("{} of {}", rate(c), thousands(n)),
                },
            )
        })
        .collect();
    if farm {
        hits.push(Item::Separator);
        hits.push(Item::fact(
            "Sent to other machines today",
            thousands(today.remote_compiles),
        ));
        hits.push(Item::fact(
            "Compiled for others today",
            thousands(today.served_jobs),
        ));
    }

    let d = &st.storage;
    let pools = d.usage.map_or(st.pool_bytes.unwrap_or(0), |u| u.pools);
    let dirs = d.usage.map_or(0, |u| u.build);
    let cache = d.usage.map_or(d.cache_bytes, |u| u.store);
    let used = cache + pools + dirs;
    let drive = d.usage.map_or(0, |u| u.drive);
    let limit = d.usage.map_or(d.cache_budget, |u| u.budget);
    let mut disk = vec![
        Item::fact("Compiled results", size(cache)),
        Item::fact("Build folders", size(pools + dirs)),
    ];
    if limit > 0 {
        disk.push(Item::drawn(
            "Used of its limit",
            Graphic::meter(used, 0, limit),
            format!("{} of {}", size(used), size(limit)),
        ));
    }
    disk.push(Item::fact("Free on the drive", or_dash(d.free_bytes, size)));
    disk.push(Item::fact("Cleaned up this week", size(d.week_bytes)));
    disk.push(Item::Separator);
    disk.push(Item::Command(
        Cmd::new(
            "Clean Up Now",
            Command::Act {
                machine: "local".into(),
                action: Action::Tidy,
            },
        )
        .mark(Mark::Clean)
        .tip("Removes what no build needs any more. mmrc also does this by itself every day."),
    ));

    vec![
        row(
            Kind::Saved,
            "Time saved today",
            Mark::Saved,
            Some(Graphic::Columns {
                values: all.clone(),
                top,
                last: true,
            }),
            lifetime_text(saved_secs(&today)),
            saved,
        ),
        row(
            Kind::Hits,
            "From the cache today",
            Mark::Hits,
            Some(Graphic::meter(
                today.hits.min(today.requests),
                0,
                today.requests,
            )),
            rate(&today),
            hits,
        ),
        row(
            Kind::Disk,
            "Disk used",
            Mark::Disk,
            Some(if drive > 0 {
                let free = d.free_bytes.unwrap_or(0).min(drive);
                Graphic::meter(used, (drive - free).saturating_sub(used), drive)
            } else {
                Graphic::meter(used, 0, limit)
            }),
            size(used),
            disk,
        ),
    ]
}

/// The choice of `r` as `Set`'s arguments: member ids, and whether this machine is in.
fn picks_of(r: &Rule) -> (Vec<String>, bool) {
    match &r.choice {
        Choice::Here => (Vec::new(), true),
        Choice::Selected { machines, here } => {
            (machines.iter().map(|p| p.id.clone()).collect(), *here)
        }
    }
}

/// `r`'s end as `Set`'s: when it is changed, or at its time.
fn until_of(r: &Rule) -> Until {
    match r.until {
        Some(t) => Until::Unix(t),
        None => Until::Changed,
    }
}

/// The rule of `scope` that picks `machines` (ids) and `here`, ending as `until`.
fn set(scope: Scope, machines: Vec<String>, here: bool, until: Until, keep: bool) -> Command {
    Command::Place(vec![PlacementControl::Set {
        scope,
        machines,
        here,
        until,
        keep_serving: keep,
    }])
}

/// The durations a rule can be set for: `For 1 Hour`, ..., `Until I Change It`.
fn durations() -> Vec<(String, Until)> {
    let tomorrow = crate::placement::rule::TOMORROW_HOUR;
    vec![
        ("For 1 Hour".into(), Until::For(3600)),
        ("For 2 Hours".into(), Until::For(7200)),
        (
            format!("Until Tomorrow, {tomorrow:02}:00"),
            Until::At("tomorrow".into()),
        ),
        ("Until I Change It".into(), Until::Changed),
    ]
}

/// A preset as a submenu of durations, each setting `machines` and `here` for that long.
fn preset(title: &str, machines: &[String], here: bool, on: bool, tip: &str) -> Sub {
    let items = durations()
        .into_iter()
        .map(|(t, u)| {
            Item::Command(Cmd::new(
                t,
                set(Scope::Machine, machines.to_vec(), here, u, false),
            ))
        })
        .collect();
    let mut sub = Sub::new(title, None, items);
    sub.checked = Some(on);
    sub.tooltip = Some(tip.into());
    sub
}

/// The ids of the farm's other machines, sorted.
fn everyone(report: &Report) -> Vec<String> {
    let mut ids: Vec<String> = report.members.iter().map(|p| p.id.clone()).collect();
    ids.sort();
    ids
}

/// Whether `a` and `b` hold the same ids.
fn same_set(a: &[String], b: &[String]) -> bool {
    let (mut a, mut b) = (a.to_vec(), b.to_vec());
    a.sort();
    a.dedup();
    b.sort();
    b.dedup();
    a == b
}

/// The Compile On submenu, with what is in force beside it: Automatic; Keep This Mac Free and
/// Only This Mac, each with its durations; the Machines checklist, always showing where
/// compiles may go; how long the rule lasts; For One Folder; and, while this machine is kept
/// free, that it takes no work from others.
fn compile_on(report: &Report, rows: &[FarmRow], local: &Local) -> Sub {
    let mac = this_machine();
    let rule = report.machine.as_ref().map(|v| &v.rule);
    let all = everyone(report);
    // Where compiles may go now: the ticks.
    let (ticked, here_ticked) = match rule {
        Some(r) => picks_of(r),
        None if report.send_off => (Vec::new(), true),
        None => (all.clone(), true),
    };
    let automatic = rule.is_none() && !report.send_off;
    let only_here = ticked.is_empty() && here_ticked && !automatic;
    let keep_free = !all.is_empty() && !here_ticked && same_set(&ticked, &all);
    let keep = rule.is_some_and(|r| r.keep_serving);
    let until = rule.map_or(Until::Changed, until_of);

    let mut items = vec![
        Item::Command(
            Cmd::new(
                "Automatic",
                Command::Place(vec![PlacementControl::Auto {
                    scope: Some(Scope::Machine),
                }]),
            )
            .checked(automatic)
            .tip(format!(
                "Each unit goes wherever it finishes soonest, {} first.",
                lower_first(mac)
            )),
        ),
        Item::Submenu(preset(
            &format!("Keep {mac} Free"),
            &all,
            false,
            keep_free,
            &format!(
                "Every other machine compiles; nothing compiles on {} and it takes no work \
                 from others.",
                lower_first(mac)
            ),
        )),
        Item::Submenu(preset(
            &format!("Only {mac}"),
            &[],
            true,
            only_here,
            "Nothing is sent to other machines.",
        )),
        Item::Separator,
        Item::Section("Machines".into()),
    ];
    if all.is_empty()
        && let Some(Item::Submenu(s)) = items.get_mut(1)
    {
        s.enabled = false;
    }

    // Ticking or unticking a machine: the rule that leaves the rest as they are; every machine
    // ticked is Automatic; none, not allowed.
    let choose = |machines: Vec<String>, here: bool| -> Option<Command> {
        if machines.is_empty() && !here {
            None
        } else if here && same_set(&machines, &all) {
            Some(Command::Place(vec![PlacementControl::Auto {
                scope: Some(Scope::Machine),
            }]))
        } else {
            Some(set(Scope::Machine, machines, here, until.clone(), keep))
        }
    };
    let mut picks: Vec<(String, String, bool)> = report
        .members
        .iter()
        .map(|p| (p.id.clone(), p.name.clone(), false))
        .collect();
    if let Some(r) = rule {
        for p in r.machines() {
            if !picks.iter().any(|(id, _, _)| *id == p.id) {
                picks.push((p.id.clone(), p.name.clone(), true));
            }
        }
    }
    let last = |cmd: Option<Command>| match cmd {
        Some(c) => (c, true),
        None => (Command::Place(Vec::new()), false),
    };
    for (id, name, gone) in &picks {
        let on = ticked.contains(id);
        let mut next = ticked.clone();
        if on {
            next.retain(|x| x != id);
        } else {
            next.push(id.clone());
        }
        let state = if *gone {
            "gone"
        } else {
            match rows.iter().find(|r| &r.name == name) {
                Some(r) if !is_up(r) => "offline",
                Some(r) if busy(r) => "busy",
                Some(_) => "ready",
                None => "offline",
            }
        };
        let (command, enabled) = last(choose(next, here_ticked));
        let name = named(name);
        let mut c = Cmd::new(name.clone(), command)
            .checked(on)
            .detail(state)
            .label(format!("{name}, {state}"))
            .enabled(enabled);
        if !enabled {
            c = c.tip("Compiles need at least one machine.");
        }
        items.push(Item::Command(c));
    }
    let (command, enabled) = last(choose(ticked.clone(), !here_ticked));
    let mut c = Cmd::new(mac, command).checked(here_ticked).enabled(enabled);
    if !enabled {
        c = c.tip("Compiles need at least one machine.");
    }
    items.push(Item::Command(c));
    items.push(Item::Separator);

    // How long the rule in force lasts, from now.
    if let Some(v) = &report.machine {
        let (m, h) = picks_of(&v.rule);
        let mut timing = Vec::new();
        if let (Some(t), Some(end)) = (&v.until_text, v.rule.until) {
            timing.push(Item::Command(
                Cmd::new(format!("Until {t}"), Command::Place(Vec::new())).checked(true),
            ));
            timing.push(Item::Separator);
            timing.push(Item::Command(
                Cmd::new(
                    "One Hour More",
                    set(Scope::Machine, m.clone(), h, Until::Unix(end + 3600), keep),
                )
                .checked(false),
            ));
        }
        for (t, u) in durations() {
            let current = v.rule.until.is_none() && u == Until::Changed;
            timing.push(Item::Command(
                Cmd::new(t, set(Scope::Machine, m.clone(), h, u, keep)).checked(current),
            ));
        }
        items.push(Item::Submenu(Sub::new("How Long", None, timing)));
    }
    items.push(Item::Submenu(one_folder(report, local)));

    if report.serving_held {
        items.push(Item::Separator);
        items.push(Item::Info(match report.serving_until {
            Some(t) => format!(
                "{mac} takes no work from others until {}",
                crate::farm::view::clock(t)
            ),
            None => format!("{mac} takes no work from others"),
        }));
    }
    let mut sub = Sub::new("Compile On", Some(Mark::Place), items);
    sub.detail = Some(in_force(report).unwrap_or_else(|| "automatic".into()));
    sub.tooltip = Some(format!(
        "Choose which machines compile {}'s builds.",
        lower_first(mac)
    ));
    sub
}

/// Where the builds of folder `dir` compile, titled `title`: the machine's own rule or
/// Automatic, or a rule for that folder alone; what is in force is checked and named beside
/// the title.
fn folder_menu(title: &str, dir: &Path, report: &Report) -> Sub {
    let mac = this_machine();
    let has = (report.dirs.iter()).find(|d| d.scope == Scope::Dir(dir.to_path_buf()));
    let rule = has.map(|d| picks_of(&d.rule));
    let all = everyone(report);
    let scope = || Scope::Dir(dir.to_path_buf());
    let default = match &report.machine {
        Some(v) => format!("As Every Build ({})", v.what),
        None => "Automatic".into(),
    };
    let mut items = vec![
        Item::Command(
            Cmd::new(
                default,
                Command::Place(vec![PlacementControl::Auto {
                    scope: Some(scope()),
                }]),
            )
            .checked(has.is_none()),
        ),
        Item::Separator,
    ];
    let mut choice = |title: String, machines: Vec<String>, here: bool| {
        let on = (rule.as_ref()).is_some_and(|(m, h)| *h == here && same_set(m, &machines));
        items.push(Item::Command(
            Cmd::new(title, set(scope(), machines, here, Until::Changed, false)).checked(on),
        ));
    };
    if all.len() > 1 {
        choice(format!("Keep {mac} Free"), all, false);
    }
    choice(format!("Only {mac}"), Vec::new(), true);
    for p in &report.members {
        choice(
            format!("Only {}", named(&p.name)),
            vec![p.id.clone()],
            false,
        );
    }
    let mut sub = Sub::new(title, Some(Mark::Place), items);
    sub.detail = Some(match (has, &report.machine) {
        (Some(d), _) => rule_text(d),
        (None, Some(_)) => "as every build".into(),
        (None, None) => "automatic".into(),
    });
    sub
}

/// The For One Folder submenu: each folder built lately with where its builds compile.
fn one_folder(report: &Report, local: &Local) -> Sub {
    let mut folders: Vec<PathBuf> = report.workspaces.clone();
    for d in &report.dirs {
        if let Scope::Dir(p) = &d.scope
            && !folders.contains(p)
        {
            folders.push(p.clone());
        }
    }
    let leaves = leaf_names(&folders);
    let mut items: Vec<Item> = (folders.iter().zip(&leaves))
        .map(|(f, name)| {
            let mut sub = folder_menu(&named(name), f, report);
            let path = folder(f, local.home.as_deref());
            let state = sub.detail.clone().unwrap_or_default();
            sub.mark = None;
            sub.tooltip = Some(path.clone());
            sub.label = Some(format!("{path}, {state}"));
            Item::Submenu(sub)
        })
        .collect();
    if folders.is_empty() {
        items.push(Item::Info("No recent builds".into()));
    }
    if report.dirs.len() >= 2 {
        items.push(Item::Separator);
        let all = report
            .dirs
            .iter()
            .map(|d| PlacementControl::Auto {
                scope: Some(d.scope.clone()),
            })
            .collect();
        items.push(Item::Command(Cmd::new(
            "Remove Folder Rules",
            Command::Place(all),
        )));
    }
    Sub::new("For One Folder", None, items)
}

/// A rule in a few words: `node-s only until 13:00`.
fn rule_text(v: &crate::placement::live::RuleView) -> String {
    match &v.until_text {
        Some(t) => format!("{} until {t}", v.what),
        None => v.what.clone(),
    }
}

/// Where compiles go now, in a few words, when a rule or a switch says so: beside Compile On,
/// and in the icon's tooltip.
fn in_force(report: &Report) -> Option<String> {
    if let Some(v) = &report.machine {
        return Some(rule_text(v));
    }
    match report.dirs.as_slice() {
        [] if report.send_off => Some(format!("only {}", lower_first(this_machine()))),
        [] => None,
        [d] => {
            let Scope::Dir(p) = &d.scope else {
                return None;
            };
            let leaf = leaf_names(std::slice::from_ref(p)).remove(0);
            Some(format!("{}: {}", named(&leaf), rule_text(d)))
        }
        list => Some(format!("rules for {}", count(list.len(), "folder"))),
    }
}

/// What waits for a machine a rule chose, and the two ways out: compile it here once, or end
/// the rule.
fn waiting_items(report: &Report) -> Vec<Item> {
    let Some(first) = report.waiting.first() else {
        return Vec::new();
    };
    let why = (report.waiting.iter())
        .find(|w| w.cause.alerts())
        .unwrap_or(first);
    let n = report.waiting.len();
    let rules = usize::from(report.machine.is_some()) + report.dirs.len();
    vec![
        Item::Message {
            tone: Tone::Waiting,
            text: format!(
                "{} {} for {}",
                count(n, "compile"),
                if n == 1 { "waits" } else { "wait" },
                named(&why.machines)
            ),
            hint: Some(format!(
                "Your rule sends {} there, and {} {}.",
                if n == 1 { "it" } else { "them" },
                named(&why.machines),
                why.cause.said_of(&why.machines)
            )),
        },
        Item::Command(
            Cmd::new(
                format!("Compile {} Here", if n == 1 { "It" } else { "Them" }),
                Command::Place(vec![PlacementControl::Release]),
            )
            .key('\r')
            .under()
            .tip("Just this once; the rule stays."),
        ),
        Item::Command(
            Cmd::new(
                if rules > 1 {
                    "Turn Rules Off"
                } else {
                    "Turn Rule Off"
                },
                Command::Place(vec![PlacementControl::Auto { scope: None }]),
            )
            .under(),
        ),
    ]
}

fn up(s: &Snapshot, st: &Status, local: &Local) -> Content {
    let rows = rows_of(s, st, &local.version);
    let report = &st.rules;
    let me = rows.iter().find(|r| r.link == Link::Me);
    let my_version = me
        .map(|r| r.summary.version.clone())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| local.version.clone());
    let farm = rows.iter().any(|r| r.link != Link::Me) || !st.peers.is_empty();

    // Problems, and the updates among them.
    let mut found: Vec<Found> = st
        .farm_problems
        .iter()
        .map(|p| Found {
            row: None,
            problem: p.clone(),
        })
        .collect();
    for r in &rows {
        for p in &r.summary.problems {
            // On this machine's row too.
            if r.link == Link::Me && st.farm_problems.iter().any(|q| q.code == p.code) {
                continue;
            }
            found.push(Found {
                row: Some(r),
                problem: p.clone(),
            });
        }
    }
    let mut seen = std::collections::HashSet::new();
    found.retain(|f| seen.insert((f.row.map(|r| r.name.clone()), f.problem.text.clone())));
    let (notices, found): (Vec<Found>, Vec<Found>) =
        (found.into_iter()).partition(|f| f.problem.is_notice());
    let (upgrades, problems): (Vec<Found>, Vec<Found>) = found
        .into_iter()
        .partition(|f| UPGRADE_CODES.contains(&f.problem.code.as_str()));
    let upgrade_me = upgrades
        .iter()
        .any(|f| f.problem.code == "new_protocol" || f.row.is_some_and(|r| r.link == Link::Me));
    let mut targets: Vec<String> = Vec::new();
    let mut elsewhere: Vec<String> = Vec::new();
    for f in &upgrades {
        let Some(r) = f.row else { continue };
        if r.link == Link::Me || f.problem.code == "new_protocol" {
            continue;
        }
        let list = if matches!(r.link, Link::Peer | Link::Stub) && r.manageable {
            &mut targets
        } else {
            &mut elsewhere
        };
        if !list.contains(&r.name) {
            list.push(r.name.clone());
        }
    }
    let upgrading = upgrade_me || !targets.is_empty() || !elsewhere.is_empty();
    let waiting = !report.waiting.is_empty();
    let health = if !problems.is_empty() {
        Health::Problems(problems.len())
    } else if waiting {
        Health::Waiting
    } else if upgrading {
        Health::Upgrade
    } else if !st.builds.is_empty() {
        Health::Building
    } else {
        Health::Healthy
    };

    // Machines and activity.
    let mut machines: Vec<Sub> = rows
        .iter()
        .map(|r| {
            let warn = problems
                .iter()
                .any(|f| f.row.is_some_and(|x| x.name == r.name));
            machine(r, st, report, warn, &my_version)
        })
        .collect();
    let id = |m: &Sub| m.row.as_ref().map(|r| r.id.clone()).unwrap_or_default();
    machines.sort_by_key(|m| (id(m) != "local", id(m)));
    let title = activity(&machines, report);
    let chips = |m: &Sub| m.row.as_ref().and_then(|r| r.chips).unwrap_or_default();
    let in_use: u32 = machines.iter().map(|m| chips(m).in_use()).sum();
    let total: u32 = machines.iter().map(|m| chips(m).total).sum();
    let cores = format!("{in_use} of {total} cores busy");

    let mut items = vec![Item::Header {
        health,
        title: title.clone(),
        detail: compiling(st, &machines, &rows),
        tooltip: Some(if farm {
            format!("{cores} in the farm")
        } else {
            cores
        }),
    }];
    items.extend(notice(local));

    // What waits for someone: compiles held by a rule, problems, updates and notes, each with
    // its commands under it.
    let mut attention = waiting_items(report);
    // One more problem takes no more room than the line that hides it.
    let listed = if problems.len() > PROBLEMS_SHOWN + 1 {
        PROBLEMS_SHOWN
    } else {
        problems.len()
    };
    for f in &problems[..listed] {
        attention.extend(problem_items(f, st));
    }
    if problems.len() > listed {
        let mut rest: Vec<Item> = Vec::new();
        for f in &problems[listed..] {
            if !rest.is_empty() {
                rest.push(Item::Separator);
            }
            rest.extend(problem_items(f, st));
        }
        attention.push(Item::Submenu(Sub::new(
            format!("{} More Problems", problems.len() - listed),
            Some(Mark::Warn),
            rest,
        )));
    }
    if upgrading {
        attention.extend(upgrade_items(
            &rows,
            upgrade_me,
            &targets,
            &elsewhere,
            &my_version,
        ));
    }
    let joins = (st.farm_notes.iter())
        .filter(|n| matches!(n, FarmNote::PrivateJoin { .. }))
        .count();
    for n in st.farm_notes.iter().take(NOTES_SHOWN) {
        attention.push(Item::Submenu(note_menu(n, joins)));
    }
    for f in notices.iter().take(NOTES_SHOWN) {
        attention.push(Item::Submenu(notice_menu(f, st)));
    }
    if !attention.is_empty() {
        items.push(Item::Separator);
        items.extend(attention);
    }

    // The builds here.
    let builds = build_rows(st, local);
    if !builds.is_empty() {
        items.push(Item::Separator);
        items.push(Item::Section(if builds.len() == 1 {
            "Build".into()
        } else {
            "Builds".into()
        }));
        items.extend(builds);
    }

    // The machines: this one, then the busiest of the others, in name order.
    items.push(Item::Separator);
    if farm {
        items.push(Item::Section("Machines".into()));
    }
    let hidden = if machines.len() > MACHINES_SHOWN + 1 {
        let mut by_use: Vec<(bool, u32, String)> = (machines.iter())
            .filter(|m| id(m) != "local")
            .map(|m| (m.mark != Some(Mark::Warn), chips(m).in_use(), id(m)))
            .collect();
        by_use.sort_by(|a, b| {
            (a.0, std::cmp::Reverse(a.1), &a.2).cmp(&(b.0, std::cmp::Reverse(b.1), &b.2))
        });
        by_use.truncate(MACHINES_SHOWN - 1);
        let (shown, rest): (Vec<Sub>, Vec<Sub>) = (machines.into_iter())
            .partition(|m| id(m) == "local" || by_use.iter().any(|b| b.2 == id(m)));
        machines = shown;
        rest
    } else {
        Vec::new()
    };
    items.extend(machines.into_iter().map(Item::Submenu));
    if !hidden.is_empty() {
        items.push(Item::Submenu(Sub::new(
            count(hidden.len(), "More Machine"),
            Some(Mark::More),
            hidden.into_iter().map(Item::Submenu).collect(),
        )));
    }

    // What this machine gained.
    items.push(Item::Separator);
    items.extend(gains(s, st, me, farm));

    // Commands.
    items.push(Item::Separator);
    if farm {
        items.push(Item::Submenu(compile_on(report, &rows, local)));
    }
    if let Some((f, _)) = &report.first {
        let name = named(&leaf_names(std::slice::from_ref(&f.dir)).remove(0));
        items.push(Item::Command(
            Cmd::new(
                format!("Stop Building {name} First"),
                Command::Place(vec![PlacementControl::First {
                    dir: None,
                    until: Until::Changed,
                }]),
            )
            .mark(Mark::First)
            .tip(format!(
                "Builds in {} take three of every four cores that free up here now.",
                folder(&f.dir, local.home.as_deref())
            )),
        ));
    }
    if farm
        && s.view.is_some()
        && let Some(r) = me
    {
        items.push(Item::Command(serve_command(r, report).key('p')));
    }
    items.push(Item::Command(
        Cmd::new("Open mmrc top…", Command::mmrc(&["top"]))
            .mark(Mark::Top)
            .key('t')
            .tip("Every machine and every job, live, in Terminal."),
    ));
    let rare = vec![
        Item::Command(doctor()),
        Item::Command(
            Cmd::new("Add a Machine…", Command::mmrc(&["farm", "invite"]))
                .mark(Mark::Add)
                .tip("Runs mmrc farm invite in Terminal: it prints a code to join with."),
        ),
        Item::Command(
            Cmd::new(
                "Open the Config File",
                Command::Open(st.config_file.clone()),
            )
            .mark(Mark::Config),
        ),
        Item::Command(
            Cmd::new("Restart mmrc", Command::Restart)
                .mark(Mark::Restart)
                .key('r')
                .tip("Builds in progress reconnect and carry on."),
        ),
        Item::Separator,
    ];
    items.extend(footer(&my_version, local, rare));

    let rule = in_force(report);
    let badge = match health {
        Health::Problems(_) => Badge::Problem,
        Health::Waiting => Badge::Waiting,
        Health::Upgrade => Badge::Upgrade,
        _ if rule.is_some() => Badge::Rule,
        _ => Badge::None,
    };
    let here = if st.waiting > 0 || st.slots_in_use * 2 > st.slots_total {
        Load::Full
    } else if st.slots_in_use > 0 || !st.builds.is_empty() {
        Load::Some
    } else {
        Load::Idle
    };
    let farm_busy = rows.iter().any(|r| r.link != Link::Me && busy(r));
    let mut tooltip = format!("mmrc: {}, {}", health.word(), lower_first(&title));
    if let Some(r) = &rule {
        tooltip.push_str(&format!("; compiling on {r}"));
    }
    Content {
        glyph: Glyph::Up {
            here,
            farm: farm_busy,
            badge,
        },
        tooltip,
        items,
    }
}

/// Upgrade `machines` to `to`, this machine's mmrc.
fn upgrade_command(machines: &[String], to: &str) -> Cmd {
    Cmd::new(
        match machines {
            [one] => format!("Upgrade {} to {to}…", named(one)),
            list => format!("Upgrade {} Machines to {to}…", list.len()),
        },
        Command::Upgrade {
            machines: machines.to_vec(),
            to: to.to_string(),
        },
    )
    .mark(Mark::Upgrade)
    .tip("Asks first. Builds running there reconnect and carry on.")
}

/// The updates: one command that does it; for machines this one can't upgrade, who they are
/// and what to run there.
fn upgrade_items(
    rows: &[FarmRow],
    upgrade_me: bool,
    targets: &[String],
    elsewhere: &[String],
    my_version: &str,
) -> Vec<Item> {
    let mac = this_machine();
    let mut items = Vec::new();
    if upgrade_me {
        let newest = rows
            .iter()
            .filter(|r| r.link != Link::Stub && !r.summary.version.is_empty())
            .map(|r| clean(&r.summary.version))
            .max_by(|a, b| crate::farm::upgrade::compare(a, b))
            .filter(|v| crate::farm::upgrade::compare(my_version, v).is_lt());
        items.push(Item::Command(
            Cmd::new(
                match newest {
                    Some(v) => format!("Upgrade {mac} to {v}…"),
                    None => format!("Upgrade {mac}…"),
                },
                Command::Terminal {
                    program: Program::Cargo,
                    args: vec!["install".into(), "--locked".into(), "mmrc".into()],
                },
            )
            .mark(Mark::Upgrade)
            .tip(format!(
                "It runs mmrc {my_version}, and another machine a newer one. Runs cargo install \
                 --locked mmrc in Terminal; the daemon restarts on it."
            )),
        ));
        return items;
    }
    if !targets.is_empty() {
        items.push(Item::Command(upgrade_command(targets, my_version)));
    }
    if !elsewhere.is_empty() {
        let shown: Vec<String> = elsewhere.iter().map(|n| named(n)).collect();
        items.push(Item::Message {
            tone: Tone::Upgrade,
            text: format!(
                "{} {} an older mmrc",
                names(&shown, "machine"),
                if shown.len() == 1 { "runs" } else { "run" }
            ),
            hint: Some("Upgrade it there: cargo install --locked mmrc".into()),
        });
    }
    items
}

#[cfg(test)]
mod tests {
    use super::super::demo;
    use super::*;

    fn local() -> Local {
        Local {
            login: false,
            service: true,
            version: "1.1.0".into(),
            notice: None,
            home: Some(PathBuf::from("/work")),
        }
    }

    fn menu(name: &str) -> Content {
        content(&demo::snapshot(name).unwrap(), &local())
    }

    /// The menu of demo state `name` after `change`.
    fn changed(name: &str, change: impl FnOnce(&mut Status, &mut FarmView)) -> Content {
        let mut s = demo::snapshot(name).unwrap();
        let (Ok(st), Some(v)) = (&mut s.status, &mut s.view) else {
            panic!("{name} is down");
        };
        change(st, v);
        content(&s, &local())
    }

    /// `items` as text, a line an entry, a submenu's entries set in by two spaces: a checked
    /// command `[x]`, an unchecked one `[ ]`, a disabled one `(off)`, a key `⌘k`.
    fn dump(items: &[Item], depth: usize, out: &mut Vec<String>) {
        let pad = "  ".repeat(depth);
        let check = |c: Option<bool>| match c {
            Some(true) => "[x] ",
            Some(false) => "[ ] ",
            None => "",
        };
        for i in items {
            let line = match i {
                Item::Header { title, detail, .. } => format!("# {title} | {detail}"),
                Item::Notice { text, ok } => format!("notice {ok}: {text}"),
                Item::Message { tone, text, hint } => {
                    format!("{tone:?}: {text} / {}", hint.as_deref().unwrap_or("-"))
                }
                Item::Fact { .. } => format!("= {}", i.lines()[0]),
                Item::Info(t) => format!("info: {t}"),
                Item::Section(t) => format!("## {t}"),
                Item::Command(c) => {
                    let ind = if c.is_under() { "  " } else { "" };
                    let off = if c.enabled { "" } else { " (off)" };
                    let key = c.key.map_or(String::new(), |k| format!(" ⌘{k:?}"));
                    format!("{ind}{}{}{key}{off}", check(c.checked), c.plain_title())
                }
                Item::Submenu(s) => {
                    let off = if s.enabled { "" } else { " (off)" };
                    let mark = s.mark.map_or(String::new(), |m| format!("{m:?}: "));
                    let (c, t) = (check(s.checked), s.plain_title());
                    out.push(format!("{pad}{c}{mark}{t} >{off}"));
                    dump(&s.items, depth + 1, out);
                    continue;
                }
                Item::Separator => "---".into(),
            };
            out.push(format!("{pad}{line}"));
        }
    }

    fn text_of(items: &[Item]) -> String {
        let mut out = Vec::new();
        dump(items, 0, &mut out);
        out.join("\n")
    }

    fn text(c: &Content) -> String {
        text_of(&c.items)
    }

    /// The command titled `title` among `items` and their submenus.
    fn cmd_of<'a>(items: &'a [Item], title: &str) -> &'a Cmd {
        let mut all = Vec::new();
        flatten(items, &mut all);
        all.into_iter()
            .find_map(|i| match i {
                Item::Command(x) if x.title == title => Some(x),
                _ => None,
            })
            .unwrap_or_else(|| panic!("no {title:?} in\n{}", text_of(items)))
    }

    /// The command titled `title`, in the menu or a submenu.
    fn cmd<'a>(c: &'a Content, title: &str) -> &'a Cmd {
        cmd_of(&c.items, title)
    }

    /// The command titled `title` in submenu `of` (or below it).
    fn cmd_in<'a>(c: &'a Content, of: &str, title: &str) -> &'a Cmd {
        cmd_of(&sub(c, of).items, title)
    }

    /// The submenu titled `title`, in the menu or else a submenu.
    fn sub<'a>(c: &'a Content, title: &str) -> &'a Sub {
        (c.items.iter().chain(c.flat()))
            .find_map(|i| match i {
                Item::Submenu(s) if s.title == title => Some(s),
                _ => None,
            })
            .unwrap_or_else(|| panic!("no {title:?} in\n{}", text(c)))
    }

    /// The rows of `kind` in the menu itself.
    fn rows(c: &Content, kind: Kind) -> Vec<&Sub> {
        (c.items.iter())
            .filter_map(|i| match i {
                Item::Submenu(s) => s.row_of(kind).map(|_| s),
                _ => None,
            })
            .collect()
    }

    /// The value of figure `label` in submenu `of`.
    fn fact(c: &Content, of: &str, label: &str) -> String {
        (sub(c, of).items.iter())
            .find_map(|i| match i {
                Item::Fact {
                    label: l, value, ..
                } if l == label => Some(value.clone()),
                _ => None,
            })
            .unwrap_or_else(|| panic!("no {label:?} in {of:?} of\n{}", text(c)))
    }

    fn header(c: &Content) -> (Health, String, String) {
        match &c.items[0] {
            Item::Header {
                health,
                title,
                detail,
                ..
            } => (*health, title.clone(), detail.clone()),
            other => panic!("{other:?}"),
        }
    }

    fn badge(c: &Content) -> Option<Badge> {
        match c.glyph {
            Glyph::Up { badge, .. } => Some(badge),
            Glyph::Down => None,
        }
    }

    fn place(c: &Cmd) -> &[PlacementControl] {
        match &c.command {
            Command::Place(list) => list,
            other => panic!("{} does {other:?}", c.title),
        }
    }

    fn set(scope: Scope, machines: &[&str], here: bool, until: Until) -> PlacementControl {
        PlacementControl::Set {
            scope,
            machines: machines.iter().map(|m| m.to_string()).collect(),
            here,
            until,
            keep_serving: false,
        }
    }

    fn auto(scope: Scope) -> PlacementControl {
        PlacementControl::Auto { scope: Some(scope) }
    }

    /// No separator first, last or twice, at any level; no empty submenu.
    fn tidy(items: &[Item], name: &str) {
        assert!(!matches!(items.first(), Some(Item::Separator)), "{name}");
        assert!(!matches!(items.last(), Some(Item::Separator)), "{name}");
        for w in items.windows(2) {
            assert!(
                !matches!(w, [Item::Separator, Item::Separator]),
                "{name}: two separators"
            );
        }
        for i in items {
            if let Item::Submenu(s) = i {
                assert!(!s.items.is_empty(), "{name}: {} is empty", s.title);
                tidy(&s.items, name);
            }
        }
    }

    /// In every state: the header first and quit last; no stray separator; a tooltip that says
    /// the health; a menu that keeps its shape while open and fits a small screen; no key used
    /// twice; no submenu that reads like a command.
    #[test]
    fn every_state_is_in_order() {
        for name in demo::NAMES {
            let c = menu(name);
            assert!(matches!(c.items[0], Item::Header { .. }), "{name}");
            tidy(&c.items, name);
            assert!(
                matches!(c.items.last(), Some(Item::Command(x)) if x.command == Command::Quit
                    && x.key == Some('q')),
                "{name}"
            );
            assert!(c.tooltip.starts_with("mmrc: "), "{name}: {}", c.tooltip);
            assert!(c.items.len() <= 36, "{name}: {} entries", c.items.len());
            assert!(c.same_shape(&c.clone()));
            assert_eq!(c.while_open(&c), c, "{name}");
            let mut keys = std::collections::HashSet::new();
            for i in c.flat() {
                match i {
                    Item::Command(x) => {
                        assert!(!x.title.is_empty(), "{name}");
                        assert!(x.key.is_none_or(|k| keys.insert(k)), "{name}: {}", x.title);
                    }
                    Item::Submenu(s) => assert!(
                        !s.title.ends_with('…'),
                        "{name}: {:?} reads like a command",
                        s.title
                    ),
                    _ => {}
                }
            }
        }
    }

    /// One machine with nothing to do: a short menu with nothing about a farm.
    #[test]
    fn one_idle_machine_has_a_short_menu() {
        let c = menu("solo");
        let top: Vec<String> = c.items.iter().flat_map(Item::lines).collect();
        assert_eq!(
            top,
            [
                "Idle",
                "No builds here now",
                &format!("{}  ▯▯▯▯▯▯▯▯  idle", this_machine()),
                "Time saved today  ▄▆▁▂█▇▄  30m",
                "From the cache today  ▮▮▮▮▮▮▮▯  85%",
                "Disk used  ▮▪▪▪▯▯▯▯  203 GiB",
                "Open mmrc top…",
                "More",
                "Quit mmrc Menu",
            ]
        );
        assert!(!text(&c).contains("ther machine"), "{}", text(&c));
    }

    /// The header is about this machine's builds: the machines that compile for it, how many
    /// builds, compiles and queued ones; without builds, whom this machine or the farm helps.
    #[test]
    fn the_header_is_about_this_machines_work() {
        let me = this_machine();
        let says = |name: &str| header(&menu(name));
        let is = |name: &str, h: Health, title: &str, detail: &str| {
            assert_eq!(says(name), (h, title.into(), detail.into()), "{name}");
        };
        is("idle", Health::Healthy, "Idle", "No builds here now");
        is(
            "local",
            Health::Building,
            &format!("Building on {me}"),
            "1 build · 6 compiling · 4 queued",
        );
        is(
            "farm",
            Health::Building,
            "Building on 2 machines",
            "3 builds · 18 compiling · 3 queued",
        );
        assert_eq!(says("rule").1, "Building on node-s");
        is(
            "problem",
            Health::Problems(1),
            "Idle",
            "No builds here; another machine builds",
        );
        is(
            "many",
            Health::Problems(5),
            "Idle",
            "Compiling for 10 other machines",
        );
        is("waiting", Health::Waiting, "Waiting for node-s", "1 build");
        is(
            "down",
            Health::Down,
            "mmrc is not running",
            "Builds run as plain cargo until it starts",
        );
        assert_eq!(
            menu("farm").tooltip,
            "mmrc: all is well, building on 2 machines"
        );
        // Compiles queued beside free slots wait for memory.
        let c = changed("local", |st, _| {
            st.queue = vec![crate::protocol::QueuedStatus {
                krate: "gen".into(),
                state: crate::daemon::state::WAITING_ON_MEMORY.into(),
            }];
        });
        assert_eq!(header(&c).2, "1 build · 6 compiling · 4 waiting for memory");
    }

    /// A build's row: its folder and command, how far it is and about when it is done; its
    /// submenu has the figures behind that, and what can be done for it.
    #[test]
    fn a_build_says_how_far_it_is() {
        let c = menu("farm");
        let b = rows(&c, Kind::Build);
        let titles: Vec<String> = b.iter().map(|s| s.plain_title()).collect();
        assert_eq!(
            titles,
            [
                "app  build --release  ▮▮▮▮▮▯▯▯  58% · 1 min left".to_string(),
                "site  test --workspace  ▮▮▯▯▯▯▯▯  23% · 3 min left".into(),
                "docs  clippy  34 done".into(),
            ]
        );
        assert_eq!(b[0].tooltip.as_deref(), Some("~/app"));
        assert_eq!(
            b[0].label.as_deref(),
            Some("app build --release: 58% · 1 min left")
        );
        assert_eq!(fact(&c, "app", "Units done"), "142 of about 262");
        assert_eq!(fact(&c, "app", "Building for"), "1 min");
        assert_eq!(fact(&c, "app", "Compiling here"), "tokio, hyper");
        assert_eq!(fact(&c, "app", "On other machines"), "8 on node-s");
        assert_eq!(fact(&c, "site", "Waiting"), "3 for a free core");
        assert_eq!(
            place(cmd_in(&c, "app", "Build This First")),
            [PlacementControl::First {
                dir: Some("/work/app".into()),
                until: Until::Changed
            }]
        );
        assert_eq!(
            place(cmd_in(&c, "app", "Only node-t")),
            [set(
                Scope::Dir("/work/app".into()),
                &["b2"],
                false,
                Until::Changed
            )]
        );
        // Alone, there is nowhere else to compile.
        let solo = changed("local", |st, v| {
            st.rules.members.clear();
            v.rows.truncate(1);
        });
        assert!(!text_of(&sub(&solo, "app").items).contains("Compile On"));
    }

    /// The time left comes from the pace so far, in round figures; none while that is a guess.
    #[test]
    fn the_time_left_is_none_while_it_is_a_guess() {
        let at = |percent, secs: u64| {
            left(&BuildStatus {
                percent,
                elapsed_ms: secs * 1000,
                ..Default::default()
            })
        };
        assert_eq!(at(None, 100), None);
        assert_eq!(at(Some(0), 100), None);
        assert_eq!(at(Some(9), 100), None);
        assert_eq!(at(Some(50), 4), None);
        assert_eq!(at(Some(50), 0), None);
        assert_eq!(at(Some(50), 45).as_deref(), Some("50 s left"));
        assert_eq!(at(Some(50), 61).as_deref(), Some("2 min left"));
        assert_eq!(at(Some(10), 1200).as_deref(), Some("3h 0m left"));
        assert_eq!(at(Some(90), 45).as_deref(), Some("seconds left"));
        assert_eq!(at(Some(98), 1).as_deref(), Some("finishing"));
        assert_eq!(at(Some(200), u64::MAX / 4000).as_deref(), Some("finishing"));
    }

    /// A build none of whose compiles runs says what it waits for: a core, memory, the same
    /// compile of another build, a machine a rule chose.
    #[test]
    fn a_stuck_build_says_what_it_waits_for() {
        let row = |change: &dyn Fn(&mut Status)| {
            let c = changed("local", |st, _| {
                st.builds[0].running.clear();
                st.builds[0].queued.clear();
                change(st);
            });
            let b = rows(&c, Kind::Build)[0].clone();
            assert_eq!(b.mark, Some(Mark::Waiting));
            b.plain_title()
        };
        let queued = |st: &mut Status| st.builds[0].queued = vec!["gen".into(), "gen2".into()];
        assert_eq!(row(&queued), "app  for a free core  waiting");
        assert_eq!(
            row(&|st| {
                queued(st);
                st.queue = (st.builds[0].queued.iter())
                    .map(|k| crate::protocol::QueuedStatus {
                        krate: k.clone(),
                        state: crate::daemon::state::WAITING_ON_MEMORY.into(),
                    })
                    .collect();
            }),
            "app  for memory  waiting"
        );
        assert_eq!(
            row(&|st| st.builds[0].following = vec![("syn".into(), "/work/site".into())]),
            "app  for the same compile in site  waiting"
        );
        assert_eq!(
            row(&|st| {
                st.builds[0].waiting = vec![("syn".into(), "node-s".into())];
                st.rules.waiting = vec![crate::placement::live::WaitView {
                    krate: "syn".into(),
                    dir: "/work/app".into(),
                    rule: None,
                    machines: "node-s".into(),
                    cause: crate::placement::live::Cause::Offline,
                    secs: 40,
                }];
            }),
            "app  for node-s, which is offline  waiting"
        );
    }

    /// Thirty builds and eleven machines: the folder that goes first, then the builds longest
    /// under way; the busiest machines; the rest of each one submenu down, all with their own.
    #[test]
    fn thirty_builds_and_eleven_machines_stay_tidy() {
        let c = menu("busy");
        let b = rows(&c, Kind::Build);
        assert_eq!(b.len(), BUILDS_SHOWN);
        assert_eq!(
            (b[0].title.as_str(), b[0].mark),
            ("app-7", Some(Mark::First))
        );
        assert_eq!(b[1].title, "app-0", "the longest under way");
        let more = sub(&c, "25 More Builds");
        assert_eq!(more.items.len(), BUILDS_KEPT - BUILDS_SHOWN + 2);
        assert_eq!(
            cmd(&c, "5 More Builds in mmrc top…").command,
            Command::mmrc(&["top"])
        );
        assert_eq!(
            place(cmd(&c, "Stop Building app-7 First")),
            [PlacementControl::First {
                dir: None,
                until: Until::Changed
            }]
        );
        let m = rows(&c, Kind::Machine);
        assert_eq!(m.len(), MACHINES_SHOWN);
        assert_eq!(m[0].title, this_machine());
        let shown: Vec<&str> = m[1..].iter().map(|m| m.title.as_str()).collect();
        assert_eq!(shown, ["ci-02", "ci-03", "ci-04", "ci-05", "ci-06"]);
        let rest = &sub(&c, "5 More Machines").items;
        assert_eq!(rest.len(), 5);
        assert!(
            rest.iter()
                .all(|i| matches!(i, Item::Submenu(s) if !s.items.is_empty()))
        );
        // One more than fits shows as itself.
        let six = changed("busy", |st, _| st.builds.truncate(BUILDS_SHOWN + 1));
        assert_eq!(rows(&six, Kind::Build).len(), BUILDS_SHOWN + 1);
    }

    /// A machine's row from this machine's point of view: the accent part of its bar for this
    /// machine's work (here, or sent there), the grey part for others'; this machine first.
    #[test]
    fn machines_show_this_machines_work_in_the_accent() {
        let me = this_machine();
        let mac = lower_first(me);
        let c = menu("farm");
        let m = rows(&c, Kind::Machine);
        let chips = |m: &Sub| {
            let c = m.row.as_ref().unwrap().chips.unwrap();
            (c.mine, c.others, c.total)
        };
        assert_eq!((m[0].title.as_str(), chips(m[0])), (me, (10, 2, 18)));
        assert_eq!(m[0].plain_title(), format!("{me}  ▮▮▮▮▮▪▯▯  12 of 18"));
        assert_eq!(
            m[0].label.as_deref(),
            Some(&*format!(
                "{me}: 12 of 18 cores: 10 for {mac}, 2 for other machines"
            ))
        );
        // node-s compiles 8 of this machine's units and 6 of others'; node-t only its own.
        assert_eq!((m[1].title.as_str(), chips(m[1])), ("node-s", (8, 6, 16)));
        assert_eq!(chips(m[2]), (0, 3, 16));
        assert_eq!(
            fact(&c, "node-s", "Compiling"),
            format!("8 for {mac}, 6 for others")
        );
        assert_eq!([m[0].mark, m[1].mark], [Some(Mark::Mac), Some(Mark::Linux)]);

        let c = menu("five");
        let words: Vec<(&str, &str, Option<Mark>)> = (rows(&c, Kind::Machine).iter())
            .map(|m| (m.title.as_str(), &*m.row.as_ref().unwrap().value, m.mark))
            .collect();
        assert_eq!(
            words,
            [
                (me, "9 of 18", Some(Mark::Mac)),
                ("ci-01", "paused", Some(Mark::Paused)),
                ("laptop", "upgrading…", Some(Mark::Upgrading)),
                ("node-s", "6 of 16", Some(Mark::Linux)),
                ("node-t", "offline", Some(Mark::Offline)),
            ]
        );
        let rule = menu("rule");
        let m = rows(&rule, Kind::Machine);
        assert_eq!(m[0].row.as_ref().unwrap().value, "kept free");
        assert!(text_of(&m[0].items).contains("info: Kept free by a rule until "));
        assert_eq!(
            rows(&menu("problem"), Kind::Machine)[1].mark,
            Some(Mark::Warn)
        );
    }

    /// Compiles outside mmrc fill the bar of a machine as large as it always is, and are nobody's.
    #[test]
    fn compiles_outside_mmrc_keep_a_machine_busy() {
        let c = changed("farm", |_, v| {
            let s = &mut v.rows[2].summary;
            (s.slots_in_use, s.slots_outside, s.served_jobs) = (14, 14, 0);
        });
        let r = sub(&c, "node-t").row.clone().unwrap();
        assert_eq!((r.value.as_str(), r.doing), ("14 of 16", Some(Doing::Busy)));
        let at = r.chips.unwrap();
        assert_eq!((at.mine, at.others, at.outside, at.total), (0, 0, 14, 16));
        assert_eq!(fact(&c, "node-t", "Compiling"), "outside mmrc, on 14 cores");
        assert_eq!(r.graphic.unwrap().text(), "▪▪▪▪▪▪▪▯");
    }

    /// A machine's bar is the slots it says are in use, as `mmrc top` shows them: units whose
    /// files are still on their way there fill none of it.
    #[test]
    fn units_being_sent_fill_no_slots() {
        let row = |in_use: u32| {
            let c = changed("farm", |_, v| v.rows[1].summary.slots_in_use = in_use);
            let r = sub(&c, "node-s").row.clone().unwrap();
            let chips = r.chips.map(|c| (c.mine, c.others));
            (chips, r.value, fact(&c, "node-s", "Compiling"))
        };
        assert_eq!(
            row(3),
            (
                Some((3, 0)),
                "3 of 16".into(),
                format!("3 for {}", lower_first(this_machine()))
            )
        );
        assert_eq!(
            row(0),
            (
                Some((0, 0)),
                "sending".into(),
                "8 on their way there".into()
            )
        );
    }

    /// What can be done to a machine is in its submenu: pause or resume its work for others,
    /// how much it compiles at once, clean up, restart, upgrade; an offline one says why, and
    /// one that takes no orders from here has none.
    #[test]
    fn a_machine_can_be_managed_from_its_row() {
        let c = menu("five");
        let act = |of: &str, title: &str| cmd_in(&c, of, title).command.clone();
        let on = |machine: &str, action: Action| Command::Act {
            machine: machine.into(),
            action,
        };
        assert_eq!(act("node-s", PAUSE), on("node-s", Action::Serve(false)));
        assert_eq!(act("ci-01", RESUME), on("ci-01", Action::Serve(true)));
        assert_eq!(act("node-s", "Clean Up Cache"), on("node-s", Action::Tidy));
        assert_eq!(act("node-s", "Restart mmrc"), on("node-s", Action::Restart));
        assert_eq!(act(this_machine(), "Restart mmrc"), Command::Restart);
        assert_eq!(
            act("node-s", "8"),
            on(
                "node-s",
                Action::Slots {
                    cores: Some(8),
                    serve_slots: None
                }
            )
        );
        let slots = text_of(&sub(&c, "Compiles at Once").items);
        assert_eq!(
            slots,
            "[x] 18 · every core\n[ ] 14 · three quarters\n[ ] 9 · half\n[ ] 5 · a quarter"
        );
        assert_eq!(
            act("node-t", "Why It Is Offline…"),
            Command::mmrc(&["doctor"])
        );
        assert_eq!(
            cmd_in(&menu("upgrade"), "node-t", "Upgrade node-t to 1.1.0…").mark,
            Some(Mark::Upgrade)
        );
        let far = changed("five", |_, v| v.rows[1].manageable = false);
        let items = text_of(&sub(&far, "node-s").items);
        assert!(
            items.ends_with("info: node-s can't be managed from here"),
            "{items}"
        );
    }

    /// The slots choices hold for any count of cores: none twice, the one in force checked.
    #[test]
    fn slots_choices_fit_any_machine() {
        for (cores, now) in [(2, 1), (2, 2), (3, 3), (4, 1), (18, 7), (128, 128), (8, 12)] {
            let c = changed("solo", |st, v| {
                st.slots_total = now;
                v.rows[0].summary.core_kinds = vec![crate::power::CoreKind {
                    name: String::new(),
                    cpus: cores,
                }];
            });
            let s = sub(&c, "Compiles at Once");
            let mut seen = std::collections::HashSet::new();
            let mut checked = Vec::new();
            for i in &s.items {
                let Item::Command(x) = i else { panic!() };
                assert!(seen.insert(x.title.clone()), "{cores}: {} twice", x.title);
                if x.checked == Some(true) {
                    checked.push(x.title.clone());
                }
            }
            assert_eq!(checked, [now.to_string()], "{cores} cores");
        }
        let one = changed("solo", |_, v| {
            v.rows[0].summary.core_kinds.clear();
            v.rows[0].summary.cpu_cores = None;
        });
        assert!(!text(&one).contains("Compiles at Once"), "not known");
    }

    /// The gains: today's figure in the row, the week in a chart and day by day below; a day
    /// with no builds says so; a daemon that has none yet reads as nothing, not as wrong.
    #[test]
    fn gains_have_their_week() {
        let c = menu("farm");
        let saved = sub(&c, "Time saved today");
        let Some(Graphic::Columns { values, last, .. }) = &saved.row.as_ref().unwrap().graphic
        else {
            panic!("{saved:?}");
        };
        assert_eq!((values.len(), *last), (DAYS_SHOWN, true));
        assert_eq!(values[6], 30 * 60, "as mmrc status says it");
        assert_eq!(fact(&c, "Time saved today", "Yesterday"), "1h 18m");
        assert_eq!(fact(&c, "Time saved today", "Last 7 days"), "5h 20m");
        assert_eq!(fact(&c, "Time saved today", "All machines today"), "44m");
        assert_eq!(fact(&c, "From the cache today", "Today"), "85% of 870");
        assert_eq!(fact(&c, "From the cache today", "Wednesday"), "no builds");
        assert_eq!(
            fact(&c, "Disk used", "Used of its limit"),
            "203 GiB of 400 GiB"
        );
        assert_eq!(fact(&c, "Disk used", "Cleaned up this week"), "46 GiB");

        let new = changed("solo", |st, v| {
            st.days.clear();
            st.storage = Default::default();
            v.rows[0].summary.saved_today_secs = 0;
            v.rows[0].summary.saved_total_secs = 0;
        });
        let last: Vec<String> = [Kind::Saved, Kind::Hits, Kind::Disk]
            .into_iter()
            .map(|k| rows(&new, k)[0].row.as_ref().unwrap().value.clone())
            .collect();
        assert_eq!(last, ["0m", "—", "0.0 MiB"]);
        // An older daemon's figures past what fits do no harm.
        changed("solo", |st, v| {
            st.days = vec![
                Counts {
                    day: i64::MAX,
                    hits: u64::MAX,
                    requests: 1,
                    hit_ms_saved: u64::MAX,
                    remote_ms_saved: u64::MAX,
                    ..Default::default()
                };
                30
            ];
            v.rows[0].summary.saved_today_secs = u64::MAX / 2000;
        });
    }

    /// Weekdays are named from their number since the epoch.
    #[test]
    fn days_have_their_names() {
        assert_eq!(day_name(0, 0), "Today");
        assert_eq!(day_name(0, 1), "Yesterday");
        // 2026-12-23 is a Wednesday, 20810 days after the epoch.
        let days: Vec<&str> = (2..8).map(|ago| day_name(20_810, ago)).collect();
        assert_eq!(
            days,
            [
                "Monday",
                "Sunday",
                "Saturday",
                "Friday",
                "Thursday",
                "Wednesday"
            ]
        );
    }

    /// A problem says what is wrong and where, its detail in plain words, and has the one
    /// command that fixes it right under it; the icon is badged.
    #[test]
    fn a_problem_has_its_fix_right_under_it() {
        let c = menu("problem");
        let shown = text(&c);
        assert!(
            shown.contains(
                "Warn: node-s: disk low / 1.2 GiB free on its storage drive. The cache stops \
                 growing below 2 GiB.\n  Clean Up Cache on node-s\n"
            ),
            "{shown}"
        );
        assert_eq!(
            cmd(&c, "Clean Up Cache on node-s").command,
            Command::Act {
                machine: "node-s".into(),
                action: Action::Tidy
            }
        );
        assert_eq!(badge(&c), Some(Badge::Problem));
        assert!(c.tooltip.starts_with("mmrc: 1 problem, "), "{}", c.tooltip);
    }

    /// Five problems: two in the menu, the rest one submenu down, each with its fix; one that
    /// can't be fixed from here points to who can say more.
    #[test]
    fn many_problems_fold_away() {
        let c = menu("many");
        let warnings: Vec<String> = (c.items.iter())
            .filter_map(|i| match i {
                Item::Message { text, .. } => Some(text.clone()),
                Item::Submenu(s) if s.mark == Some(Mark::Warn) && s.row.is_none() => {
                    Some(s.title.clone())
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            warnings,
            [
                "Storage folder missing",
                "Compiles ran without mmrc",
                "3 More Problems"
            ]
        );
        let rest = text_of(&sub(&c, "3 More Problems").items);
        assert_eq!(
            rest,
            "Warn: Config file error / Line 3: expected a number\n\
             \x20 Open the Config File\n\
             ---\n\
             Warn: ci-02: memory is short / Fewer compiles start until it has room again\n\
             \x20 Pause Work from Other Machines on ci-02\n\
             ---\n\
             Warn: ci-03: disk low / 4.1 GiB free on its storage drive. The cache stops growing \
             below 2 GiB.\n\
             \x20 Details in mmrc doctor…"
        );
        let note = sub(&c, "ci-11 joined the farm");
        assert_eq!(note.mark, Some(Mark::Info));
        assert_eq!(cmd_of(&note.items, "Accept ci-11").command, Command::Ack);
        assert_eq!(
            cmd_of(&note.items, "Remove ci-11…").command,
            Command::mmrc(&["farm", "remove", "3f2a9c"])
        );
        // Three fit as they are: the line that hides one takes as much room.
        let three = changed("many", |_, v| {
            for r in &mut v.rows[1..] {
                r.summary.problems.clear();
            }
        });
        assert!(!text(&three).contains("More Problem"), "{}", text(&three));
    }

    /// Compiles outside mmrc are worth knowing, but nothing is wrong: a note, with no warning in
    /// the menu, its header or the icon.
    #[test]
    fn compiles_outside_mmrc_are_a_note() {
        let badge_before = badge(&menu("farm"));
        let c = changed("farm", |_, v| {
            v.rows[0].summary.problems.push(demo::problem(
                "outside_mmrc",
                "2 rustc processes ran outside mmrc in /work/app (run by `cargo build`)",
                "never clear RUSTC_WRAPPER",
            ));
        });
        assert_eq!(badge(&c), badge_before, "no warning on the icon");
        assert_eq!(header(&c).0, Health::Building);
        let warns = |i: &Item| {
            matches!(
                i,
                Item::Message {
                    tone: Tone::Warn,
                    ..
                }
            )
        };
        assert!(!c.items.iter().any(warns));
        let note = (c.items.iter())
            .find_map(|i| match i {
                Item::Submenu(s) if s.title == "Compiles ran outside mmrc" => Some(s),
                _ => None,
            })
            .expect("a note");
        assert_eq!(note.mark, Some(Mark::Info));
    }

    /// What a machine is missing is one note: a yes installs it there, a no is remembered there,
    /// and what mmrc can't install says what to do.
    #[test]
    fn what_a_machine_is_missing_is_one_note_with_its_answer() {
        let note = |fix: &str| {
            let c = changed("farm", |_, v| {
                let r = (v.rows.iter_mut()).find(|r| r.name == "node-s").unwrap();
                (r.summary.problems).push(demo::problem(
                    crate::buildtools::MISSING,
                    "missing ffmpeg: 26 commands stay here",
                    fix,
                ));
            });
            assert_eq!(badge(&c), badge(&menu("farm")), "no warning on the icon");
            let mut notes = c.items.iter().filter_map(|i| match i {
                Item::Submenu(s) if s.title == "node-s: missing ffmpeg" => Some(s.clone()),
                _ => None,
            });
            let one = notes.next().expect("a note");
            assert!(notes.next().is_none(), "one");
            one
        };
        let says = |s: &Sub| match &s.items[0] {
            Item::Message { text, hint, .. } => (text.clone(), hint.clone().unwrap_or_default()),
            i => panic!("{i:?}"),
        };
        let does = |s: &Sub| -> Vec<(String, Command)> {
            (s.items.iter())
                .filter_map(|i| match i {
                    Item::Command(c) => Some((c.title.clone(), c.command.clone())),
                    _ => None,
                })
                .collect()
        };
        let tools = |without| Command::Act {
            machine: "node-s".into(),
            action: Action::Tools {
                names: vec!["ffmpeg".into()],
                without,
            },
        };
        let s = note("mmrc farm install node-s ffmpeg");
        let (text, hint) = says(&s);
        assert_eq!(text, "Node-s is missing ffmpeg: 26 commands stay here");
        assert_eq!(hint, "Install?");
        assert_eq!(
            does(&s),
            [
                ("Install ffmpeg on node-s".to_string(), tools(false)),
                ("Don't Offer Again".into(), tools(true)),
            ]
        );
        let s = note("install Homebrew on node-s (https://brew.sh), and mmrc can add ffmpeg");
        assert!(says(&s).1.starts_with("Install Homebrew on node-s"));
        assert!(
            does(&s)
                .iter()
                .all(|(_, c)| !matches!(c, Command::Act { .. }))
        );
    }

    /// In every state, no problem's or note's words are a command line: the commands under
    /// them run what they would say.
    #[test]
    fn problems_and_notes_say_no_command_lines() {
        for name in demo::NAMES {
            for i in menu(name).flat() {
                if let Item::Message {
                    tone: Tone::Warn | Tone::Info,
                    text,
                    hint,
                } = i
                {
                    for t in std::iter::once(text).chain(hint) {
                        assert!(
                            !is_command(t) && !t.contains('|') && !t.contains('`'),
                            "{name}: {t:?}"
                        );
                    }
                }
            }
        }
        let p = |code: &str, fix: &str| Found {
            row: None,
            problem: Problem {
                code: code.into(),
                text: "it went wrong".into(),
                fix: fix.into(),
            },
        };
        for (code, fix) in [
            ("fallbacks", "mmrc doctor says why"),
            ("toolchain", "mmrc doctor (says why for each machine)"),
            ("unreachable", "mmrc doctor"),
            ("outside_mmrc", "never clear RUSTC_WRAPPER (`mmrc setup` …)"),
            ("wrapper_drift", "mmrc setup"),
            ("cross_drive", "mmrc setup --build-dir, or see mmrc doctor"),
            ("local_toolchain", "run `mmrc setup` on it"),
            ("something_new", "mmrc farm upgrade ci-03"),
        ] {
            let (text, hint) = problem_text(&p(code, fix));
            assert_eq!(text, "It went wrong");
            assert!(
                hint.as_ref()
                    .is_none_or(|h| !["mmrc doctor", "mmrc setup", "mmrc farm", "`"]
                        .iter()
                        .any(|c| h.contains(c))),
                "{code}: {hint:?}"
            );
        }
        assert_eq!(
            problem_text(&p("something_new", "plug its drive back in")).1,
            Some("Plug its drive back in".into())
        );
        assert_eq!(spaced_size("1.2G").as_deref(), Some("1.2 GiB"));
    }

    /// A problem of the farm's own, on this machine's row too, shows once.
    #[test]
    fn a_problem_of_the_farm_shows_once() {
        let c = changed("solo", |st, v| {
            st.farm_problems = vec![demo::problem(
                "farm_port",
                "the farm port can't be opened (address in use): no other machine can reach \
                 this one",
                "set farm_port to a free port",
            )];
            v.rows[0].summary.problems.extend(st.farm_problems.clone());
        });
        let shown = text(&c);
        assert_eq!(shown.matches("Farm port can't be opened").count(), 1);
        assert!(
            shown.contains(
                "Warn: Farm port can't be opened / No other machine can reach this one. Set \
                 farm_port in the config file to a free port.\n  Open the Config File\n"
            ),
            "{shown}"
        );
    }

    /// Each note is one line with a short title; its detail in plain words, a line or two
    /// short, and its answers a click away in its submenu.
    #[test]
    fn notes_are_one_line_with_their_answers_below() {
        let c = menu("nearby");
        let notes: Vec<Item> = (c.items.iter())
            .filter(|i| matches!(i, Item::Submenu(s) if s.mark == Some(Mark::Info)))
            .cloned()
            .collect();
        let all = text_of(&notes);
        assert_eq!(
            all,
            "Info: mmrc machines on a new network >\n\
             \x20 Info: 2 mmrc machines on this network. Is it private? / On a private network, \
             new machines join without a code.\n\
             \x20 ---\n\
             \x20 Mark Network Private\n\
             \x20 Not Private\n\
             Info: 2 mmrc machines of another farm nearby >\n\
             \x20 Info: Join their farm to share compiles and the cache. / -\n\
             \x20 ---\n\
             \x20 Join That Farm…"
        );
        let network = |private| Command::Network {
            id: "0a1b2c3d4e5f".into(),
            private,
        };
        assert_eq!(cmd(&c, "Mark Network Private").command, network(true));
        assert_eq!(cmd(&c, "Not Private").command, network(false));
        assert_eq!(
            cmd(&c, "Join That Farm…").command,
            Command::mmrc(&["farm", "join"])
        );
        assert_eq!(
            network(true).doing().as_deref(),
            Some("Marking the network private…")
        );
        // One machine joined: accepted by name; several: all at once.
        let c = changed("nearby", |st, _| {
            let join = |m: &str| FarmNote::PrivateJoin {
                member: "ab12cd".into(),
                label: format!("{m} (ab12cd)"),
                network: "3f2a9c41d2e0".into(),
            };
            st.farm_notes = vec![join("a-very-long-machine-name-from-the-lab"), join("ci-12")];
        });
        let long = "A machine joined the farm";
        assert_eq!(
            cmd_in(&c, long, "Accept All 2 Machines").command,
            Command::Ack
        );
        assert_eq!(
            cmd_in(&c, long, "Remove a-very-long-machine-name-from-the-lab…").command,
            Command::mmrc(&["farm", "remove", "ab12cd"])
        );
        sub(&c, "ci-12 joined the farm");
    }

    /// A name from another machine can't break the menu: control characters and those that
    /// turn the text around are gone, and a long one keeps its end.
    #[test]
    fn odd_names_do_no_harm() {
        let c = changed("farm", |st, v| {
            v.rows[1].name = "evil\u{1b}[31m\u{202e}exe\n".into();
            v.rows[2].name = format!("{}-eu-01", "x".repeat(300));
            st.builds[0].command = "test\u{7}\u{2066}\u{1b}]0;hi".into();
            st.builds[0].dir = "/work/構築\u{202e}x".into();
        });
        let all = text(&c);
        assert!(!all.replace('\n', "").chars().any(odd), "{all:?}");
        let long = &rows(&c, Kind::Machine)[2].title;
        assert!(long.chars().count() <= NAME_CHARS, "{long}");
        assert!(long.ends_with("-eu-01"), "{long}");
    }

    /// An update is one command that does it, after asking; for a machine this one can't
    /// upgrade, what to run there; for this machine, cargo in Terminal.
    #[test]
    fn an_update_is_one_command() {
        let c = menu("upgrade");
        assert_eq!(header(&c).0, Health::Upgrade);
        let u = (c.items.iter())
            .find_map(|i| match i {
                Item::Command(x) if x.mark == Some(Mark::Upgrade) => Some(x),
                _ => None,
            })
            .unwrap();
        assert_eq!(u.title, "Upgrade node-t to 1.1.0…");
        assert_eq!(
            u.command,
            Command::Upgrade {
                machines: vec!["node-t".into()],
                to: "1.1.0".into()
            }
        );
        assert_eq!(badge(&c), Some(Badge::Upgrade));
        let me = changed("upgrade-me", |_, _| {});
        let up = cmd(&me, &format!("Upgrade {} to 1.1.0…", this_machine()));
        assert!(
            matches!(&up.command, Command::Terminal { program: Program::Cargo, args }
                if args[0] == "install")
        );
        let far = changed("upgrade", |_, v| v.rows[2].manageable = false);
        assert!(
            text(&far).contains(
                "Upgrade: node-t runs an older mmrc / Upgrade it there: cargo install --locked mmrc"
            ),
            "{}",
            text(&far)
        );
    }

    /// Compiles a rule holds back say why, with both ways out right under it: compile them
    /// here (⌘↩), or turn the rule off. A rule in force is beside Compile On and in the icon.
    #[test]
    fn a_rule_and_waiting_compiles_show_with_their_way_out() {
        let until = crate::farm::view::clock(1_797_789_600);
        let c = menu("rule");
        let on = sub(&c, "Compile On");
        assert_eq!(
            on.detail.as_deref(),
            Some(&*format!("node-s only until {until}"))
        );
        assert_eq!(badge(&c), Some(Badge::Rule));
        assert!(
            c.tooltip
                .ends_with(&format!("; compiling on node-s only until {until}")),
            "{}",
            c.tooltip
        );
        // A rule holds the work for others: resuming that keeps the rule.
        assert_eq!(
            place(cmd(&c, RESUME)),
            [PlacementControl::Set {
                scope: Scope::Machine,
                machines: vec!["a1".into()],
                here: false,
                until: Until::Unix(1_797_789_600),
                keep_serving: true,
            }]
        );

        let w = menu("waiting");
        assert_eq!(
            text_of(&w.items[2..5]),
            "Waiting: 6 compiles wait for node-s / Your rule sends them there, and node-s is \
             offline.\n  Compile Them Here ⌘'\\r'\n  Turn Rule Off"
        );
        assert_eq!(
            place(cmd(&w, "Compile Them Here")),
            [PlacementControl::Release]
        );
        assert_eq!(
            place(cmd(&w, "Turn Rule Off")),
            [PlacementControl::Auto { scope: None }]
        );
        assert_eq!(badge(&w), Some(Badge::Waiting));
        assert_eq!(
            sub(&menu("folder"), "Compile On").detail.as_deref(),
            Some(&*format!("app: node-s only until {until}"))
        );
        assert!(!text(&menu("solo")).contains("Compile On"), "no farm");
    }

    /// Compile On: the checked mode; the presets, each a submenu of durations; the Machines
    /// checklist always shows where compiles may go and a click on a name changes just that;
    /// How Long re-times the rule; the note while this machine is kept free.
    #[test]
    fn compile_on_shows_what_is_in_force() {
        let mac = this_machine();
        let free = format!("Keep {mac} Free");
        let only = format!("Only {mac}");
        let idle = menu("idle");
        assert_eq!(
            sub(&idle, "Compile On").detail.as_deref(),
            Some("automatic")
        );
        assert_eq!(cmd(&idle, "Automatic").checked, Some(true));
        assert_eq!(sub(&idle, &free).checked, Some(false));
        assert_eq!(
            place(cmd_in(&idle, &free, "For 2 Hours")),
            [set(Scope::Machine, &["a1", "b2"], false, Until::For(7200))]
        );
        assert_eq!(
            place(cmd_in(&idle, &only, "Until I Change It")),
            [set(Scope::Machine, &[], true, Until::Changed)]
        );
        // Automatic: every machine ticked; unticking one leaves the rest.
        let s = cmd(&idle, "node-s");
        assert_eq!(
            (s.checked, s.detail.as_deref()),
            (Some(true), Some("ready"))
        );
        assert_eq!(s.label.as_deref(), Some("node-s, ready"));
        assert_eq!(
            place(s),
            [set(Scope::Machine, &["b2"], true, Until::Changed)]
        );
        assert_eq!(cmd(&idle, mac).checked, Some(true));
        assert_eq!(
            place(cmd(&idle, mac)),
            [set(Scope::Machine, &["a1", "b2"], false, Until::Changed)]
        );
        assert!(!text(&idle).contains("How Long"), "no rule to time");
        assert!(!text(&idle).contains("takes no work"));

        let rule = menu("rule");
        let ends = Until::Unix(1_797_789_600);
        assert_eq!(cmd(&rule, "Automatic").checked, Some(false));
        assert_eq!(
            sub(&rule, &free).checked,
            Some(false),
            "node-t is not in it"
        );
        let s = cmd(&rule, "node-s");
        assert_eq!((s.checked, s.detail.as_deref()), (Some(true), Some("busy")));
        assert!(!s.enabled, "the last machine ticked stays");
        assert_eq!(cmd(&rule, mac).checked, Some(false));
        assert_eq!(
            place(cmd(&rule, "node-t")),
            [set(Scope::Machine, &["a1", "b2"], false, ends.clone())]
        );
        assert_eq!(
            place(cmd(&rule, mac)),
            [set(Scope::Machine, &["a1"], true, ends)]
        );
        let until = crate::farm::view::clock(1_797_789_600);
        let long = sub(&rule, "How Long");
        assert!(matches!(&long.items[0], Item::Command(x)
            if x.title == format!("Until {until}") && x.checked == Some(true)
                && x.command.is_none()));
        assert_eq!(
            place(cmd_in(&rule, "How Long", "For 1 Hour")),
            [set(Scope::Machine, &["a1"], false, Until::For(3600))]
        );
        assert_eq!(
            place(cmd_in(&rule, "How Long", "One Hour More")),
            [set(
                Scope::Machine,
                &["a1"],
                false,
                Until::Unix(1_797_789_600 + 3600)
            )]
        );
        assert!(
            text(&rule).contains(&format!(
                "info: {mac} takes no work from others until {until}"
            )),
            "{}",
            text(&rule)
        );

        // Keep This Mac Free in force: its preset checked, every other machine ticked.
        let c = changed("rule", |st, _| {
            let v = st.rules.machine.as_mut().unwrap();
            v.rule.choice = Choice::Selected {
                machines: st.rules.members.clone(),
                here: false,
            };
        });
        assert_eq!(sub(&c, &free).checked, Some(true));
        assert_eq!(sub(&c, &only).checked, Some(false));
        assert_eq!(cmd(&c, "node-t").checked, Some(true));
        // Ticking this machine too: every machine, Automatic.
        assert_eq!(place(cmd(&c, mac)), [auto(Scope::Machine)]);
        assert_eq!(
            cmd(&menu("waiting"), "node-s").detail.as_deref(),
            Some("offline")
        );
    }

    /// For One Folder: each folder built lately with where its builds compile beside it, and
    /// the same choices for it alone; two rules can be removed at once.
    #[test]
    fn one_folder_can_compile_elsewhere() {
        let mac = this_machine();
        let idle = menu("idle");
        let app = sub(&idle, "app");
        assert_eq!(app.tooltip.as_deref(), Some("~/app"));
        assert_eq!(app.detail.as_deref(), Some("automatic"));
        let dir = || Scope::Dir("/work/app".into());
        assert_eq!(
            place(cmd_in(&idle, "app", &format!("Keep {mac} Free"))),
            [set(dir(), &["a1", "b2"], false, Until::Changed)]
        );
        assert_eq!(
            place(cmd_in(&idle, "app", "Only node-t")),
            [set(dir(), &["b2"], false, Until::Changed)]
        );
        let rule = menu("rule");
        assert_eq!(sub(&rule, "site").detail.as_deref(), Some("as every build"));
        let folder = menu("folder");
        assert!(
            sub(&folder, "app")
                .detail
                .as_deref()
                .unwrap()
                .starts_with("node-s only")
        );
        assert_eq!(cmd_in(&folder, "app", "Only node-s").checked, Some(true));
        assert_eq!(place(cmd_in(&folder, "app", "Automatic")), [auto(dir())]);
        assert!(!text(&folder).contains("Remove Folder Rules"), "one rule");
        assert_eq!(
            leaf_names(&["/a/app".into(), "/b/app".into(), "/b/site".into()]),
            ["a/app", "b/app", "site"]
        );
    }

    /// Down: start it (through its service), set it up, or restart the other version (set
    /// it up without a service); the notice of a command right under the header.
    #[test]
    fn down_offers_a_way_back() {
        assert_eq!(cmd(&menu("down"), "Start mmrc").command, Command::Restart);
        let unset = Local {
            service: false,
            ..local()
        };
        let c = content(&demo::snapshot("down").unwrap(), &unset);
        assert_eq!(cmd(&c, "Set Up mmrc…").command, Command::mmrc(&["setup"]));
        let r = menu("restart");
        assert_eq!(cmd(&r, "Restart mmrc").key, Some('r'));
        assert!(cmd(&r, "Restart mmrc").enabled);
        assert_eq!(header(&r).0, Health::Restart);
        assert_eq!(r.glyph, Glyph::Down);
        let r = content(&demo::snapshot("restart").unwrap(), &unset);
        assert_eq!(cmd(&r, "Set Up mmrc…").key, Some('r'));
        let said = Local {
            notice: Some(("Tidied 2 GB".into(), true)),
            ..local()
        };
        let c = content(&demo::snapshot("idle").unwrap(), &said);
        assert_eq!(
            c.items[1],
            Item::Notice {
                text: "Tidied 2 GB".into(),
                ok: true
            }
        );
    }

    /// What a command says while it runs and once it is done, in plain words.
    #[test]
    fn commands_say_what_they_did() {
        let act = |machine: &str, action| Command::Act {
            machine: machine.into(),
            action,
        };
        let c = act("node-s", Action::Serve(false));
        assert_eq!(
            c.doing().as_deref(),
            Some("Pausing work from other machines on node-s…")
        );
        assert_eq!(
            c.done("not serving"),
            "No new work from other machines on node-s; what runs there finishes"
        );
        let slots = Action::Slots {
            cores: Some(9),
            serve_slots: None,
        };
        assert_eq!(
            act("local", slots).done("slots set"),
            "9 compiles at once from now on"
        );
        // What still keeps it from serving is said as the daemon says it.
        let c = act("local", Action::Serve(true));
        assert_eq!(c.done("still held by a rule"), "still held by a rule");
        assert_eq!(Command::Ack.done("accepted ci-11"), "accepted ci-11");
    }

    /// The rarely used commands are one submenu down.
    #[test]
    fn rare_commands_are_under_more() {
        assert_eq!(
            text_of(&sub(&menu("idle"), "More").items),
            "Run mmrc doctor… ⌘'d'\nAdd a Machine…\nOpen the Config File\nRestart mmrc ⌘'r'\n---\n\
             [ ] Open at Login\n---\ninfo: mmrc 1.1.0"
        );
    }

    /// While the menu is open its entries stay where they are, each with the newest figures of
    /// what it is about: a build stays on its row while others come and go, says so once it
    /// has nothing to compile, and gives its row to a new one at the next look.
    #[test]
    fn an_open_menu_keeps_its_entries() {
        let idle = menu("idle");
        let problem = menu("problem");
        assert!(!problem.same_shape(&idle));
        let open = problem.while_open(&idle);
        assert!(open.same_shape(&idle));
        assert_eq!(
            sub(&open, "node-s").row.as_ref().unwrap().value,
            "12 of 16",
            "newest figures"
        );

        let farm = menu("farm");
        let titles = |c: &Content| -> Vec<String> {
            (rows(c, Kind::Build).iter())
                .map(|s| format!("{} {}", s.title, s.row.as_ref().unwrap().value))
                .collect()
        };
        assert_eq!(
            titles(&farm),
            [
                "app 58% · 1 min left",
                "site 23% · 3 min left",
                "docs 34 done"
            ]
        );
        // The first build ends, the last one gets ahead, and a new one starts.
        let later = changed("farm", |st, _| {
            st.builds.remove(0);
            st.builds.reverse();
            let mut new = st.builds[1].clone();
            new.dir = "/work/new".into();
            new.target_dir = "/work/new/target".into();
            new.elapsed_ms = 1000;
            st.builds.push(new);
        });
        let open = later.while_open(&farm);
        assert_eq!(
            titles(&open),
            [
                "app no compiles now",
                "site 23% · 3 min left",
                "docs 34 done"
            ]
        );
        assert_eq!(titles(&later.while_open(&open))[0], "new 23%");
        assert_eq!(rows(&later, Kind::Build).len(), 3, "once it is closed");
    }

    /// An open menu never puts one entry in the place of another that reads the same: a build
    /// of another checkout in the same target dir, or another new network. The builds under
    /// More Builds keep their places too.
    #[test]
    fn an_open_menu_tells_apart_entries_that_read_the_same() {
        let first_dirs = |c: &Content| -> Vec<Option<PathBuf>> {
            (rows(c, Kind::Build).iter())
                .flat_map(|s| &s.items)
                .filter_map(|i| match i {
                    Item::Command(c) => match &c.command {
                        Command::Place(l) => match l.as_slice() {
                            [PlacementControl::First { dir, .. }] => Some(dir.clone()),
                            _ => None,
                        },
                        _ => None,
                    },
                    _ => None,
                })
                .collect()
        };
        let of = |dirs: &[&str]| {
            changed("farm", |st, _| {
                let one = st.builds[0].clone();
                st.builds = (dirs.iter())
                    .map(|d| {
                        let mut b = one.clone();
                        b.dir = (*d).into();
                        b
                    })
                    .collect();
            })
        };
        let shown = of(&["/work/a", "/work/b"]);
        assert_eq!(
            first_dirs(&shown),
            [Some("/work/a".into()), Some("/work/b".into())]
        );
        let open = of(&["/work/b"]).while_open(&shown);
        assert_eq!(first_dirs(&open), first_dirs(&shown));

        let networks = |c: &Content| -> Vec<String> {
            (c.flat().into_iter())
                .filter_map(|i| match i {
                    Item::Command(c) => match &c.command {
                        Command::Network { id, private: true } => Some(id.clone()),
                        _ => None,
                    },
                    _ => None,
                })
                .collect()
        };
        let of = |ids: &[&str]| {
            changed("solo", |st, _| {
                st.farm_notes = (ids.iter())
                    .map(|id| FarmNote::NewNetwork {
                        id: (*id).into(),
                        label: "a network".into(),
                        machines: 2,
                    })
                    .collect();
            })
        };
        let shown = of(&["n1", "n2"]);
        assert_eq!(networks(&shown), ["n1", "n2"]);
        assert_eq!(networks(&of(&["n2"]).while_open(&shown)), ["n1", "n2"]);

        let many = |dirs: &[usize]| {
            changed("farm", |st, _| {
                let one = st.builds[0].clone();
                st.builds = (dirs.iter())
                    .map(|d| {
                        let mut b = one.clone();
                        b.dir = format!("/work/{d}").into();
                        b
                    })
                    .collect();
            })
        };
        let more = |c: &Content| -> Vec<String> {
            let more = c.items.iter().find_map(|i| match i {
                Item::Submenu(s) if s.title.ends_with("More Builds") => Some(s),
                _ => None,
            });
            (more.unwrap().items.iter())
                .filter_map(|i| match i {
                    Item::Submenu(s) => Some(s.title.clone()),
                    _ => None,
                })
                .collect()
        };
        let n = BUILDS_SHOWN + 3;
        let mut order: Vec<usize> = (0..n).collect();
        let shown = many(&order);
        assert_eq!(more(&shown).len(), 3);
        order[BUILDS_SHOWN..].reverse();
        let later = many(&order);
        assert_ne!(more(&later), more(&shown));
        assert_eq!(more(&later.while_open(&shown)), more(&shown));
    }

    /// Drawings read as characters where the menu has only text, whatever the figures.
    #[test]
    fn drawings_read_as_characters() {
        let bar = |m, o, t| Graphic::meter(m, o, t).text();
        assert_eq!(bar(0, 0, 0), "▯▯▯▯▯▯▯▯");
        assert_eq!(bar(1, 0, 1000), "▮▯▯▯▯▯▯▯", "something is never nothing");
        assert_eq!(bar(8, 6, 16), "▮▮▮▮▪▪▪▯");
        assert_eq!(bar(9, 9, 10), "▮▮▮▮▮▮▮▮");
        assert_eq!(bar(u64::MAX, u64::MAX, 1), "▮▮▮▮▮▮▮▮");
        let columns = |values: Vec<u64>, top| {
            Graphic::Columns {
                values,
                top,
                last: false,
            }
            .text()
        };
        assert_eq!(columns(vec![0, 5, 10], 10), "▁▅█");
        assert_eq!(columns(Vec::new(), 0), "");
        assert_eq!(columns(vec![3; 60], 10).chars().count(), 12);
        assert_eq!(columns(vec![u64::MAX], 0), "▁");
    }

    /// One machine reads as one, in the question before an update; folders under the home
    /// directory read `~/...`; sizes are short.
    #[test]
    fn words_and_figures_read_well() {
        let (q, d) = upgrade_question(&["node-s".into()], "1.1.0");
        assert_eq!(q, "Upgrade node-s to mmrc 1.1.0?");
        assert!(d.starts_with("node-s gets ") && d.contains("restarts its daemon"));
        let (q, d) = upgrade_question(&["a".into(), "b".into()], "1.1.0");
        assert_eq!(q, "Upgrade a and b to mmrc 1.1.0?");
        assert!(d.starts_with("a, b get ") && d.contains("restart their daemons"));
        let home = Path::new("/home/u");
        assert_eq!(
            folder(Path::new("/home/u/src/app"), Some(home)),
            "~/src/app"
        );
        assert_eq!(folder(home, Some(home)), "~");
        assert_eq!(folder(Path::new("/srv/app"), Some(home)), "/srv/app");
        assert_eq!(size(118 << 30), "118 GiB");
        assert_eq!(size(1700 << 30), "1.7 TiB");
        assert_eq!(thousands(1_234_567), "1,234,567");
        assert_eq!(thousands(12), "12");
        assert_eq!(span_text(3900), "1h 5m");
    }
}
