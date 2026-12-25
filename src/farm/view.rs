//! The farm view as text (`mmrc farm status`; `mmrc top` draws its own, `cli::top`), JSON
//! (`--json`, `top --json`: agent-first) and Prometheus metrics (`mmrc metrics`, for
//! node_exporter's textfile collector). Every figure a platform can't give shows `—`.

use super::book::{FarmView, Link, Row};
use super::{Summary, ago, arch_text, bytes, cache};
use serde_json::{Value, json};

/// The dash for a figure that is not known.
pub const NONE: &str = "—";

/// The farm's totals (the one-line summary).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Totals {
    pub machines: usize,
    pub slots_in_use: u32,
    pub slots_total: u32,
    pub builds: u32,
    pub hit_percent: Option<u8>,
    /// Compile time saved today, seconds, as each machine last sampled its split.
    pub saved_secs: u64,
    /// Compile time saved today and in all, seconds, as of each machine's summary.
    pub saved_today_secs: u64,
    pub saved_total_secs: u64,
    pub problems: usize,
}

/// The totals of `v`'s rows (a stub counts as a machine and by its problems only).
pub fn totals(v: &FarmView) -> Totals {
    let mut t = Totals {
        machines: v.rows.len(),
        ..Totals::default()
    };
    let (mut hits, mut requests) = (0, 0);
    for r in &v.rows {
        let s = &r.summary;
        t.slots_in_use += s.slots_in_use;
        t.slots_total += s.slots_total;
        t.builds += s.builds;
        t.saved_secs += s.saved_hits_secs + s.saved_remote_secs;
        t.saved_today_secs += s.saved_today_secs;
        t.saved_total_secs += s.saved_total_secs;
        t.problems += (s.problems.iter())
            .filter(|p| p.code != super::book::UNREACHABLE && !p.is_notice())
            .count();
        hits += s.hits.min(s.requests);
        requests += s.requests;
    }
    // One machine that is off is one problem, however many machines say so.
    t.problems += super::book::unreachable(v.rows.iter().flat_map(|r| &r.summary.problems));
    t.hit_percent = (hits * 100)
        .checked_div(requests)
        .and_then(|p| u8::try_from(p).ok());
    t
}

/// The one-line farm summary.
pub fn headline(v: &FarmView) -> String {
    let t = totals(v);
    let mut s = format!(
        "mmrc top   {} machine{}  {}/{} slots  {} build{}  hit {}  {}",
        t.machines,
        if t.machines == 1 { "" } else { "s" },
        t.slots_in_use,
        t.slots_total,
        t.builds,
        if t.builds == 1 { "" } else { "s" },
        t.hit_percent
            .map_or_else(|| NONE.to_string(), |h| format!("{h}%")),
        saved_text(t.saved_today_secs, t.saved_total_secs),
    );
    if t.problems > 0 {
        s.push_str(&format!("  ⚠ {}", t.problems));
    }
    s
}

/// Whether machine `r` reports: not lost, down or refused.
pub fn is_up(r: &Row) -> bool {
    r.link != Link::Stub && !r.state.starts_with("lost")
}

/// `1h12m`, `4m`, `<1m` (under a minute, not none), `0m` (none).
pub fn ago_hm(secs: u64) -> String {
    match secs {
        0 => "0m".into(),
        1..60 => "<1m".into(),
        3600.. => format!("{}h{:02}m", secs / 3600, (secs % 3600) / 60),
        _ => format!("{}m", secs / 60),
    }
}

/// A lifetime's saving in its largest natural unit: `<1m`, `52m`, `6h 10m`, `1 day`,
/// `239 days` (`0m`: none).
pub fn lifetime_text(secs: u64) -> String {
    match secs {
        0 => "0m".into(),
        1..60 => "<1m".into(),
        s if s < 3600 => format!("{}m", s / 60),
        s if s < 86_400 => format!("{}h {}m", s / 3600, (s % 3600) / 60),
        s if s < 2 * 86_400 => "1 day".into(),
        s => format!("{} days", s / 86_400),
    }
}

/// `saved today 44m · lifetime 239 days`.
pub fn saved_text(today_secs: u64, total_secs: u64) -> String {
    format!(
        "saved today {} · lifetime {}",
        ago_hm(today_secs),
        lifetime_text(total_secs)
    )
}

/// The table's columns.
pub const COLUMNS: [&str; 13] = [
    "MACHINE",
    "STATE",
    "ARCH",
    "NET",
    "PING",
    "CPU mmrc/other",
    "GPU",
    "SLOTS",
    "QUEUE",
    "MEM",
    "DISK",
    "CACHE",
    "VER",
];

fn opt<T>(v: Option<T>, f: impl FnOnce(T) -> String) -> String {
    v.map_or_else(|| NONE.to_string(), f)
}

/// The viewer's own network interface in `v`.
pub fn my_net(v: &FarmView) -> Option<&crate::net::iface::Iface> {
    v.rows
        .iter()
        .find(|r| r.link == Link::Me)
        .and_then(|r| r.summary.net.as_ref())
}

/// What NET shows for a row: the viewer's own interface on its row, else the link from the
/// viewer (`mine`) to it, as its slower end (`None` when either end is not known).
pub fn net_of<'a>(
    r: &'a Row,
    mine: Option<&'a crate::net::iface::Iface>,
) -> Option<&'a crate::net::iface::Iface> {
    if r.link == Link::Me {
        r.summary.net.as_ref()
    } else {
        crate::net::iface::link(mine, r.summary.net.as_ref())
    }
}

/// A round trip of `us` µs: `0.4 ms`, `3.1 ms`, `46 ms`, `1.2 s`.
pub fn ping_text(us: u64) -> String {
    match us {
        0..9_950 => format!("{:.1} ms", us as f64 / 1e3),
        9_950..999_500 => format!("{:.0} ms", us as f64 / 1e3),
        _ => format!("{:.1} s", us as f64 / 1e6),
    }
}

/// A row's cells, in [`COLUMNS`] order; `mine`: the viewer's interface ([`my_net`]).
pub fn cells(r: &Row, mine: Option<&crate::net::iface::Iface>) -> Vec<String> {
    let s = &r.summary;
    let stub = r.link == Link::Stub;
    let cpu = if stub {
        NONE.to_string()
    } else {
        match (s.cpu_mmrc, s.cpu) {
            (Some(rf), Some(all)) => format!("{rf:>3}%/{:>2}%", all.saturating_sub(rf)),
            (None, Some(all)) => format!("  {NONE}/{all:>2}%"),
            _ => NONE.to_string(),
        }
    };
    let slots = if stub {
        NONE.to_string()
    } else {
        format!("{}/{}", s.slots_in_use, s.slots_total)
    };
    let mem = match (s.mem_used, s.mem_total) {
        (Some(u), Some(t)) if t > 0 => format!("{}%", u * 100 / t),
        _ => NONE.to_string(),
    };
    let mut ver = if s.version.is_empty() {
        NONE.to_string()
    } else {
        s.version.clone()
    };
    if !s.problems.iter().all(|p| p.is_notice()) {
        ver.push_str(" ⚠");
    }
    vec![
        r.name.clone(),
        r.state.clone(),
        arch_text(&s.host_triple),
        opt(net_of(r, mine), |i| i.short()),
        opt(r.rtt_us, ping_text),
        cpu,
        opt(s.gpu, |p| format!("{p}%")),
        slots,
        if stub {
            NONE.to_string()
        } else {
            s.queued.to_string()
        },
        mem,
        opt(s.disk_free, bytes),
        if stub { NONE.to_string() } else { cache(s) },
        ver,
    ]
}

/// The problems of every row, or with `notices` what is only worth knowing
/// ([`Problem::is_notice`]), one line each: `machine: text — fix`.
pub fn problem_lines(v: &FarmView, notices: bool) -> Vec<String> {
    v.rows
        .iter()
        .flat_map(|r| {
            r.summary
                .problems
                .iter()
                .filter(move |p| p.is_notice() == notices)
                .map(move |p| format!("{}: {} — {}", r.name, p.text, p.fix))
        })
        .collect()
}

/// A state longer than this is cut in the table and told whole below it.
const STATE_WIDTH: usize = 28;

/// `state` as the table shows it.
fn short_state(state: &str) -> String {
    if state.chars().count() <= STATE_WIDTH {
        return state.to_string();
    }
    let cut: String = state.chars().take(STATE_WIDTH - 1).collect();
    format!("{}…", cut.trim_end_matches([' ', ':']))
}

/// `mmrc farm status`: the headline, the table, the problems.
pub fn render_status(v: &FarmView) -> String {
    let mine = my_net(v);
    let mut rows: Vec<Vec<String>> = v.rows.iter().map(|r| cells(r, mine)).collect();
    let mut long = Vec::new();
    for (r, cells) in v.rows.iter().zip(&mut rows) {
        let short = short_state(&r.state);
        if short != r.state {
            long.push(format!("{}: {}", r.name, r.state));
            cells[1] = short;
        }
    }
    // The columns text takes on a terminal, where some characters take two.
    let width = |c: &str| ratatui::text::Span::raw(c).width();
    let mut widths: Vec<usize> = COLUMNS.iter().map(|c| width(c)).collect();
    for r in &rows {
        for (i, c) in r.iter().enumerate() {
            widths[i] = widths[i].max(width(c));
        }
    }
    let line = |cells: Vec<String>| {
        let mut l = String::new();
        for (i, c) in cells.iter().enumerate() {
            l.push_str(c);
            if i + 1 < cells.len() {
                l.push_str(&" ".repeat(widths[i] - width(c) + 2));
            }
        }
        l.trim_end().to_string()
    };
    let mut out = vec![headline(v)];
    out.push(line(COLUMNS.iter().map(|c| c.to_string()).collect()));
    out.extend(rows.into_iter().map(line));
    for (title, notices) in [("problems:", false), ("notes:", true)] {
        let mut lines = problem_lines(v, notices);
        if !notices {
            lines.splice(0..0, std::mem::take(&mut long));
        }
        if !lines.is_empty() {
            out.push(title.into());
            out.extend(lines.into_iter().map(|p| format!("  {p}")));
        }
    }
    out.join("\n") + "\n"
}

fn hex16(n: &[u8; 16]) -> String {
    n.iter().map(|b| format!("{b:02x}")).collect()
}

/// A summary as JSON: the node in hex, the ARCH text beside the triple.
pub fn summary_json(s: &Summary) -> Value {
    let mut v = serde_json::to_value(s).unwrap_or(Value::Null);
    if let Some(o) = v.as_object_mut() {
        o.insert("node".into(), json!(hex16(&s.node)));
        o.insert("arch".into(), json!(arch_text(&s.host_triple)));
    }
    v
}

fn link_word(l: &Link) -> (&'static str, Option<String>) {
    match l {
        Link::Me => ("me", None),
        Link::Peer => ("peer", None),
        Link::Client => ("client", None),
        Link::Via(m) => ("relayed", Some(m.clone())),
        Link::Stub => ("stub", None),
    }
}

/// The view as JSON (`farm status --json`, each line of `top --json`).
pub fn view_json(v: &FarmView) -> Value {
    let t = totals(v);
    let machines: Vec<Value> = v
        .rows
        .iter()
        .map(|r| {
            let (relation, via) = link_word(&r.link);
            json!({
                "name": r.name,
                "relation": relation,
                "link": r.route,
                "rtt_us": r.rtt_us,
                "via": via,
                "state": r.state,
                "manageable": r.manageable,
                "age_ms": r.age_ms,
                "summary": summary_json(&r.summary),
                "history": r.history,
            })
        })
        .collect();
    json!({
        "me": v.me,
        "totals": {
            "machines": t.machines,
            "slots_in_use": t.slots_in_use,
            "slots_total": t.slots_total,
            "builds": t.builds,
            "hit_percent": t.hit_percent,
            "saved_secs_today": t.saved_today_secs,
            "saved_secs_lifetime": t.saved_total_secs,
            "problems": t.problems,
        },
        "machines": machines,
    })
}

/// A Prometheus label value, escaped; other control characters (a peer's own text) become `?`.
fn label(v: &str) -> String {
    v.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
        .chars()
        .map(|c| if c.is_control() { '?' } else { c })
        .collect()
}

/// The view as Prometheus text (`mmrc metrics`): one series per machine and figure; a
/// figure a machine can't give is left out.
pub fn metrics(v: &FarmView) -> String {
    let mut out = String::new();
    let mut family = |name: &str, help: &str, rows: Vec<(String, u64)>| {
        if rows.is_empty() {
            return;
        }
        out.push_str(&format!("# HELP {name} {help}\n# TYPE {name} gauge\n"));
        for (labels, value) in rows {
            out.push_str(&format!("{name}{{{labels}}} {value}\n"));
        }
    };
    let m = |r: &Row| format!("machine=\"{}\"", label(&r.name));
    let each = |f: &dyn Fn(&Summary) -> Option<u64>| -> Vec<(String, u64)> {
        v.rows
            .iter()
            .filter(|r| r.link != Link::Stub)
            .filter_map(|r| f(&r.summary).map(|x| (m(r), x)))
            .collect()
    };
    // Labels that change only when the machine does (no state text such as
    // `lost 12s`, which would make a new series every scrape).
    family(
        "mmrc_machine_info",
        "A machine of the farm (1), with its arch, host triple, version and how it is known.",
        v.rows
            .iter()
            .map(|r| {
                (
                    format!(
                        "{},arch=\"{}\",triple=\"{}\",version=\"{}\",link=\"{}\"",
                        m(r),
                        label(&arch_text(&r.summary.host_triple)),
                        label(&r.summary.host_triple),
                        label(&r.summary.version),
                        link_word(&r.link).0,
                    ),
                    1,
                )
            })
            .collect(),
    );
    family(
        "mmrc_up",
        "The machine reports (1), or is lost, down or refused (0).",
        v.rows.iter().map(|r| (m(r), u64::from(is_up(r)))).collect(),
    );
    family(
        "mmrc_report_age_seconds",
        "Seconds since the machine's last summary came (direct reports only).",
        v.rows
            .iter()
            .filter_map(|r| r.age_ms.map(|a| (m(r), a / 1000)))
            .collect(),
    );
    type Figure<'a> = (&'a str, &'a str, &'a dyn Fn(&Summary) -> Option<u64>);
    let figures: [Figure; 17] = [
        ("mmrc_cpu_percent", "CPU busy, % of the machine.", &|s| {
            s.cpu.map(u64::from)
        }),
        (
            "mmrc_cpu_mmrc_percent",
            "CPU used by mmrc's compiles, % of the machine.",
            &|s| s.cpu_mmrc.map(u64::from),
        ),
        ("mmrc_gpu_percent", "GPU busy, %.", &|s| {
            s.gpu.map(u64::from)
        }),
        ("mmrc_memory_used_bytes", "Memory in use.", &|s| s.mem_used),
        ("mmrc_memory_total_bytes", "Memory.", &|s| s.mem_total),
        ("mmrc_swap_used_bytes", "Swap in use.", &|s| s.swap_used),
        ("mmrc_swap_total_bytes", "Swap.", &|s| s.swap_total),
        (
            "mmrc_disk_free_bytes",
            "Free bytes on the storage drive.",
            &|s| s.disk_free,
        ),
        ("mmrc_slots_total", "Compile slots.", &|s| {
            Some(u64::from(s.slots_total))
        }),
        ("mmrc_slots_in_use", "Compile slots in use.", &|s| {
            Some(u64::from(s.slots_in_use))
        }),
        ("mmrc_queue", "Compiles waiting for a slot.", &|s| {
            Some(u64::from(s.queued))
        }),
        (
            "mmrc_served_jobs",
            "Jobs running for other machines.",
            &|s| Some(u64::from(s.served_jobs)),
        ),
        ("mmrc_cache_bytes", "Bytes in the cache.", &|s| {
            Some(s.cache_bytes)
        }),
        ("mmrc_hit_percent", "Cache hit rate today, %.", &|s| {
            s.hit_percent.map(u64::from)
        }),
        (
            "mmrc_saved_seconds_today",
            "Compile time saved today (cache hits, followers and remote compiles).",
            &|s| Some(s.saved_today_secs),
        ),
        (
            "mmrc_saved_seconds_lifetime",
            "Compile time saved since the first saving.",
            &|s| Some(s.saved_total_secs),
        ),
        (
            "mmrc_serving",
            "Serving peers' jobs (1) or not (0).",
            &|s| Some(u64::from(s.serve.on)),
        ),
    ];
    for (name, help, f) in figures {
        family(name, help, each(f));
    }
    family(
        "mmrc_problems",
        "Problems the cheap checks found.",
        v.rows
            .iter()
            .map(|r| {
                let all = r.summary.problems.iter();
                (m(r), all.filter(|p| !p.is_notice()).count() as u64)
            })
            .collect(),
    );
    out
}

/// A row's version and toolchain matrix line: version, triple, toolchains, rustup
/// targets.
pub fn matrix_line(r: &Row) -> String {
    let s = &r.summary;
    format!(
        "{}  {}  {}  toolchains: {}  targets: {}",
        r.name,
        if s.version.is_empty() {
            NONE
        } else {
            &s.version
        },
        if s.host_triple.is_empty() {
            NONE
        } else {
            &s.host_triple
        },
        if s.toolchains.is_empty() {
            NONE.to_string()
        } else {
            s.toolchains.join(", ")
        },
        s.rustup_targets
            .as_ref()
            .map_or_else(|| NONE.to_string(), |t| t.join(", "))
    )
}

/// A switch as top shows it: `off (set by node-m 3m10s ago)`.
pub fn switch_text(sw: &super::Switch) -> String {
    if sw.held {
        return match sw.until {
            Some(t) => format!("off (a placement rule, until {})", clock(t)),
            None => "off (a placement rule, until changed)".into(),
        };
    }
    let on = if sw.on { "on" } else { "off" };
    match (&sw.by, sw.ago_secs) {
        (Some(by), Some(a)) => format!("{on} (set by {by} {} ago)", ago(a)),
        (Some(by), None) => format!("{on} ({by})"),
        _ => on.to_string(),
    }
}

/// Unix seconds `t` in this machine's local time: `16:40`, `tomorrow 06:00`.
pub fn clock(t: u64) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    crate::placement::rule::when(t, now, &crate::placement::rule::offset_at)
}

/// A mixed farm for tests: a macOS viewer, a Linux peer with serving switched off
/// (no CPU figures from it), one relayed machine, one stub of an older protocol.
#[cfg(any(test, feature = "test-hooks"))]
pub fn sample_view() -> FarmView {
    use super::{Problem, Switch};
    let s = |node: u8, host: &str, triple: &str| Summary {
        node: [node; 16],
        host: host.into(),
        version: "1.0.0".into(),
        host_triple: triple.into(),
        cpu: Some(53),
        cpu_mmrc: Some(41),
        gpu: Some(12),
        cpu_cores: Some(vec![50, 56]),
        mem_used: Some(71 << 30),
        mem_total: Some(100 << 30),
        disk_free: Some(59 << 30),
        slots_total: 14,
        slots_in_use: 10,
        cache_bytes: 38 << 30,
        hit_percent: Some(87),
        hits: 87,
        requests: 100,
        saved_hits_secs: 3600,
        saved_remote_secs: 720,
        saved_today_secs: 4320,
        saved_total_secs: 80 * 86_400,
        saved_since: 1_700_000_000,
        builds: 1,
        ..Summary::default()
    };
    let mut linux = s(2, "node-s", "x86_64-unknown-linux-gnu");
    linux.cpu = None;
    linux.cpu_mmrc = None;
    linux.gpu = None;
    linux.serve = Switch {
        on: false,
        by: Some("node-m".into()),
        ago_secs: Some(180),
        held: false,
        until: None,
    };
    let mut stub = Summary {
        host: "ci-03".into(),
        ..Summary::default()
    };
    stub.problems.push(Problem {
        code: "old_protocol".into(),
        text: "protocol 1 vs 2".into(),
        fix: "mmrc farm upgrade ci-03".into(),
    });
    let row = |name: &str, link: Link, state: &str, summary: Summary| Row {
        name: name.into(),
        route: None,
        rtt_us: None,
        manageable: matches!(link, Link::Me | Link::Peer),
        link,
        state: state.into(),
        age_ms: Some(0),
        summary,
        history: vec![],
        costs: None,
    };
    FarmView {
        me: "node-m".into(),
        rows: vec![
            row(
                "node-m",
                Link::Me,
                "up",
                s(1, "node-m", "aarch64-apple-darwin"),
            ),
            Row {
                route: Some("direct".into()),
                rtt_us: Some(3_100),
                ..row("node-s", Link::Peer, "serve off", linux)
            },
            row(
                "node-l",
                Link::Via("node-s".into()),
                "via node-s",
                s(3, "node-l", "aarch64-unknown-linux-gnu"),
            ),
            row("ci-03", Link::Stub, "older mmrc", stub),
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::farm::Switch;

    /// A machine that is off is one problem of the farm, though every other one says it.
    #[test]
    fn a_machine_that_is_off_counts_once() {
        let says = |texts: &[&str]| {
            let problem = |t: &&str| crate::farm::Problem {
                code: super::super::book::UNREACHABLE.into(),
                text: t.to_string(),
                fix: String::new(),
            };
            let mut r = sample_view().rows[0].clone();
            r.summary.problems = texts.iter().map(problem).collect();
            r
        };
        let count = |rows: Vec<Row>| {
            totals(&FarmView {
                me: "a".into(),
                rows,
            })
            .problems
        };
        let off = "peer laptop: no answer: timed out";
        assert_eq!(count(vec![says(&[off]), says(&[off]), says(&[off])]), 1);
        let two = "2 peers unreachable: laptop, desk";
        assert_eq!(count(vec![says(&[off]), says(&[two])]), 2);
        let many = "9 peers unreachable: a, b, c, …";
        assert_eq!(count(vec![says(&[many]), says(&[off])]), 9);
        assert_eq!(count(vec![says(&[])]), 0);
    }

    /// The farm's hit rate is over every request: an idle machine's 0% does not halve it.
    #[test]
    fn the_farm_hit_rate_weighs_by_requests() {
        let mut v = sample_view();
        v.rows.truncate(2);
        let mut set = |i: usize, hits, requests, percent| {
            let s = &mut v.rows[i].summary;
            (s.hits, s.requests, s.hit_percent) = (hits, requests, percent);
        };
        set(0, 900, 1000, Some(90));
        set(1, 0, 2, Some(0));
        assert_eq!(totals(&v).hit_percent, Some(89));
        for r in &mut v.rows {
            (r.summary.hits, r.summary.requests) = (0, 0);
        }
        assert_eq!(totals(&v).hit_percent, None);
    }

    #[test]
    fn pings_read_in_three_places_at_most() {
        for (us, text) in [
            (420, "0.4 ms"),
            (3_100, "3.1 ms"),
            (9_949, "9.9 ms"),
            (9_950, "10 ms"),
            (46_400, "46 ms"),
            (999_499, "999 ms"),
            (1_240_000, "1.2 s"),
        ] {
            assert_eq!(ping_text(us), text);
        }
    }

    #[test]
    fn status_table_shows_arch_and_dashes() {
        let t = render_status(&sample_view());
        let lines: Vec<&str> = t.lines().collect();
        assert!(
            lines[0].starts_with("mmrc top   4 machines  30/42 slots  3 builds  hit 87%"),
            "{t}"
        );
        assert!(
            lines[0].contains("  saved today 3h36m · lifetime 240 days  "),
            "the farm's sums: {t}"
        );
        assert!(lines[0].ends_with("⚠ 1"), "{t}");
        assert!(lines[1].starts_with("MACHINE"), "{t}");
        assert!(
            lines[2].contains("arm64 macOS") && lines[2].contains(" 41%/12%"),
            "{t}"
        );
        assert!(
            lines[3].contains("x86_64 Linux")
                && lines[3].contains("serve off")
                && lines[3].contains(" 3.1 ms "),
            "{t}"
        );
        assert!(
            lines[3].contains(" — "),
            "no CPU from that machine: a dash: {t}"
        );
        assert!(
            lines[4].contains("via node-s") && lines[4].contains("arm64 Linux"),
            "{t}"
        );
        assert!(lines[5].starts_with("ci-03") && lines[5].contains("older mmrc"));
        assert!(t.contains("problems:\n  ci-03: protocol 1 vs 2"), "{t}");
    }

    /// A machine that can't be reached says why below the table, which keeps its width.
    #[test]
    fn a_long_state_is_told_below_the_status_table() {
        let mut v = sample_view();
        let why = "lost 22s: unreachable: desk does not answer: 10.0.0.9:47811: no route to host";
        v.rows[1].state = why.into();
        let t = render_status(&v);
        let lines: Vec<&str> = t.lines().collect();
        assert!(lines[3].contains("  lost 22s: unreachable: desk…  "), "{t}");
        assert!(lines[2..6].iter().all(|l| l.chars().count() < 130), "{t}");
        assert!(
            t.contains(&format!("problems:\n  {}: {why}\n", v.rows[1].name)),
            "{t}"
        );
    }

    /// A name in characters two columns wide keeps the columns after it in line.
    #[test]
    fn the_status_table_lines_up_after_a_wide_name() {
        let mut v = sample_view();
        v.rows[0].name = "書斎".into();
        v.rows[1].name = "desk".into();
        let t = render_status(&v);
        let lines: Vec<&str> = t.lines().collect();
        assert!(lines[2].starts_with("書斎     up"), "{t}");
        assert!(lines[3].starts_with("desk     serve off"), "{t}");
    }

    #[test]
    fn json_has_hex_nodes_and_arch() {
        let j = view_json(&sample_view());
        let m = &j["machines"][1];
        assert_eq!(m["relation"], "peer");
        assert_eq!(m["link"], "direct");
        assert_eq!(j["machines"][0]["link"], Value::Null);
        assert_eq!(m["summary"]["arch"], "x86_64 Linux");
        assert_eq!(m["summary"]["node"], "02".repeat(16));
        assert_eq!(m["summary"]["cpu"], Value::Null);
        assert_eq!(j["machines"][2]["via"], "node-s");
        assert_eq!(j["totals"]["machines"], 4);
        assert_eq!(j["totals"]["saved_secs_today"], 3 * 4320);
        assert_eq!(j["totals"]["saved_secs_lifetime"], 3 * 80 * 86_400);
        assert_eq!(m["summary"]["saved_since"], 1_700_000_000);
    }

    /// A lifetime's saving reads in its largest natural unit.
    #[test]
    fn lifetime_reads_in_its_largest_unit() {
        assert_eq!(lifetime_text(0), "0m");
        assert_eq!(lifetime_text(14), "<1m");
        assert_eq!(lifetime_text(52 * 60 + 59), "52m");
        assert_eq!(lifetime_text(6 * 3600 + 10 * 60), "6h 10m");
        assert_eq!(lifetime_text(86_399), "23h 59m");
        assert_eq!(lifetime_text(86_400), "1 day");
        assert_eq!(lifetime_text(3 * 86_400 + 5), "3 days");
        assert_eq!(lifetime_text(239 * 86_400), "239 days");
        assert_eq!(
            saved_text(44 * 60, 239 * 86_400),
            "saved today 44m · lifetime 239 days"
        );
        // Something saved today, under a minute: not read as nothing.
        assert_eq!(saved_text(14, 14), "saved today <1m · lifetime <1m");
        assert_eq!(saved_text(0, 3 * 3600), "saved today 0m · lifetime 3h 0m");
        assert_eq!(ago_hm(3600 + 12 * 60), "1h12m");
    }

    #[test]
    fn metrics_are_prometheus_text() {
        let t = metrics(&sample_view());
        assert!(t.contains("# TYPE mmrc_cpu_percent gauge\n"), "{t}");
        assert!(
            t.contains("mmrc_cpu_percent{machine=\"node-m\"} 53\n"),
            "{t}"
        );
        assert!(!t.contains("mmrc_cpu_percent{machine=\"node-s\"}"), "{t}");
        assert!(t.contains("arch=\"x86_64 Linux\""), "{t}");
        assert!(t.contains("mmrc_serving{machine=\"node-s\"} 0\n"), "{t}");
        assert!(t.contains("mmrc_problems{machine=\"ci-03\"} 1\n"), "{t}");
        for l in t.lines().filter(|l| !l.starts_with('#')) {
            let (series, value) = l.rsplit_once(' ').unwrap();
            assert!(value.parse::<u64>().is_ok(), "{l}");
            assert!(series.starts_with("mmrc_") && series.ends_with('}'), "{l}");
        }
    }

    /// The series a machine has do not change with its state text; `mmrc_up`
    /// says whether it reports.
    #[test]
    fn metrics_series_are_stable() {
        let series = |v: &FarmView| -> Vec<String> {
            metrics(v)
                .lines()
                .filter(|l| !l.starts_with('#'))
                .map(|l| l.rsplit_once(' ').unwrap().0.to_string())
                .collect()
        };
        let mut a = sample_view();
        a.rows[1].state = "lost 12s".into();
        let mut b = a.clone();
        b.rows[1].state = "lost 13s".into();
        assert_eq!(series(&a), series(&b));
        let t = metrics(&a);
        assert!(!t.contains("state="), "{t}");
        assert!(t.contains("mmrc_up{machine=\"node-m\"} 1\n"), "{t}");
        assert!(t.contains("mmrc_up{machine=\"node-s\"} 0\n"), "{t}");
        assert!(t.contains("mmrc_up{machine=\"ci-03\"} 0\n"), "{t}");
        assert!(
            t.contains("mmrc_report_age_seconds{machine=\"node-m\"} 0\n"),
            "{t}"
        );
        assert_eq!(label("a\u{1b}]52;c;x\u{7}"), "a?]52;c;x?");
    }

    #[test]
    fn switch_says_who_and_when() {
        assert_eq!(
            switch_text(&Switch {
                on: false,
                by: Some("mac".into()),
                ago_secs: Some(190),
                held: false,
                until: None,
            }),
            "off (set by mac 3m10s ago)"
        );
        assert_eq!(switch_text(&Switch::default()), "on");
    }
}
