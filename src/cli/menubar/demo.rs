//! Snapshots of a made-up farm in each state the menu bar item shows: the model's tests use
//! them, and a test-hooks build shows one instead of asking the daemon
//! (`MMRC_TEST_MENUBAR_DEMO=<name>`).

use super::model::{Down, Snapshot};
use crate::daemon::daily::{Counts, local_day};
use crate::farm::book::{FarmView, Link, Point, Row};
use crate::farm::{Problem, Summary};
use crate::placement::live::{Cause, Report, RuleView, WaitView};
use crate::placement::rule::{Choice, Pick, Rule, Scope};
use crate::protocol::{FarmNote, Status};

/// The names [`snapshot`] knows.
#[cfg(test)]
pub const NAMES: [&str; 16] = [
    "idle",
    "local",
    "farm",
    "five",
    "problem",
    "down",
    "restart",
    "upgrade",
    "upgrade-me",
    "solo",
    "many",
    "busy",
    "rule",
    "waiting",
    "folder",
    "nearby",
];

/// A daemon's status with nothing running: 18 slots.
pub fn status() -> Status {
    Status {
        pid: 7,
        build: "1.1.0".into(),
        protocol: crate::protocol::PROTOCOL_VERSION,
        started_by: crate::protocol::StartedBy::Foreground,
        config_file: "/etc/mmrc/config.toml".into(),
        config_error: None,
        slots_total: 18,
        slots_in_use: 0,
        waiting: 0,
        flights: Vec::new(),
        stores: Vec::new(),
        store_bytes: 0,
        pool_bytes: None,
        peers: Vec::new(),
        queue: Vec::new(),
        slots_follow_rustc: true,
        swap_used: 0,
        swap_total: 0,
        wrapper_drift: None,
        started_by_service: true,
        maintenance: Vec::new(),
        plain_copy_mounts: Vec::new(),
        last_unknown_flag: None,
        slots_stopped: 0,
        slots_outside: 0,
        builds: Vec::new(),
        storage: Default::default(),
        jobserver_off: None,
        liveness_off: false,
        placement: None,
        farm_problems: Vec::new(),
        farm_notes: Vec::new(),
        vpns: Vec::new(),
        estimates: Vec::new(),
        rules: Default::default(),
        bound_crates: Vec::new(),
        shared_targets: Vec::new(),
        days: Vec::new(),
        build_scripts: Default::default(),
    }
}

/// A machine's summary: `slots` in all, `in_use` busy, mmrc 1.1.0.
pub fn summary(host: &str, slots: u32, in_use: u32) -> Summary {
    Summary {
        host: host.into(),
        version: "1.1.0".into(),
        build: "1.1.0".into(),
        host_triple: "aarch64-apple-darwin".into(),
        slots_total: slots,
        slots_in_use: in_use,
        hit_percent: Some(86),
        hits: 86,
        requests: 100,
        ..Summary::default()
    }
}

/// A row of machine `name`, with ten minutes of history up to its slots in use now.
pub fn row(name: &str, link: Link, summary: Summary) -> Row {
    let mut out = plain_row(name, link, summary);
    settle(&mut out);
    out
}

/// Make `r`'s load and history those of a machine with its slots.
fn settle(r: &mut Row) {
    let s = &mut r.summary;
    let share = |n: u32| (n * 100).checked_div(s.slots_total).unwrap_or(0) as u8;
    let busy = share(s.slots_in_use);
    s.cpu = Some((busy + 6).min(100));
    s.cpu_mmrc = Some(busy);
    s.mem_total = Some(64 << 30);
    s.mem_used = Some((14 + u64::from(busy) / 3) << 30);
    s.disk_free = s.disk_free.or(Some(410 << 30));
    if s.core_kinds.is_empty() {
        s.core_kinds = vec![crate::power::CoreKind {
            name: String::new(),
            cpus: s.slots_total,
        }];
    }
    r.history = (0..60u32)
        .map(|i| {
            // A build that came and went, then what runs now.
            let wave = [0, 2, 5, 8, 9, 10, 10, 8, 4, 1, 0, 0][(i / 3) as usize % 12];
            let slots = if i < 40 {
                s.slots_total * wave / 12
            } else {
                s.slots_in_use * (i - 39).min(6) / 6
            };
            Point {
                cpu: Some((slots * 100).checked_div(s.slots_total).unwrap_or(0) as u8),
                slots,
                queue: 0,
                hit: Some(86),
            }
        })
        .collect();
}

fn plain_row(name: &str, link: Link, summary: Summary) -> Row {
    Row {
        name: name.into(),
        link,
        route: None,
        rtt_us: None,
        state: "up".into(),
        manageable: true,
        age_ms: Some(0),
        summary,
        history: Vec::new(),
        costs: None,
    }
}

/// A problem of `code`.
pub fn problem(code: &str, text: &str, fix: &str) -> Problem {
    Problem {
        code: code.into(),
        text: text.into(),
        fix: fix.into(),
    }
}

/// This machine (`studio`, 18 slots) and two peers (`node-s` and `node-t`, 16 each), all idle,
/// 44 minutes saved today and 239 days since 2026-03-12.
pub fn farm() -> FarmView {
    let mut me = summary("studio", 18, 0);
    me.saved_hits_secs = 30 * 60;
    me.saved_today_secs = 30 * 60;
    me.saved_total_secs = 200 * 86_400;
    me.saved_since = 1_773_273_600;
    let mut s = summary("node-s", 16, 0);
    s.saved_remote_secs = 14 * 60;
    s.saved_today_secs = 14 * 60;
    s.saved_total_secs = 39 * 86_400 + 5 * 3600;
    s.saved_since = 1_775_000_000;
    s.host_triple = "x86_64-unknown-linux-gnu".into();
    FarmView {
        me: "studio".into(),
        rows: vec![
            row("studio", Link::Me, me),
            row("node-s", Link::Peer, s),
            row("node-t", Link::Peer, summary("node-t", 16, 0)),
        ],
    }
}

/// A build here compiling `crates`, with `queued` more queued.
fn build(crates: &[&str], queued: usize) -> crate::protocol::BuildStatus {
    crate::protocol::BuildStatus {
        dir: "/work/app".into(),
        target_dir: "/work/app/target".into(),
        command: "build --release".into(),
        done: 142,
        percent: Some(58),
        elapsed_ms: 74_000,
        running: crates.iter().map(|c| c.to_string()).collect(),
        queued: (0..queued).map(|i| format!("dep{i}")).collect(),
        oldest_wait_secs: 12,
        ..Default::default()
    }
}

/// The build of `/work/<name>` by `command`, at `percent` after `secs`.
fn at(
    b: crate::protocol::BuildStatus,
    name: &str,
    command: &str,
    percent: Option<u8>,
    secs: u64,
) -> crate::protocol::BuildStatus {
    crate::protocol::BuildStatus {
        dir: format!("/work/{name}").into(),
        target_dir: format!("/work/{name}/target").into(),
        command: command.into(),
        percent,
        done: percent.map_or(34, |p| u32::from(p) * 4),
        elapsed_ms: secs * 1000,
        ..b
    }
}

/// A week of work up to `now`: the cache's hits, and the time they and other machines saved.
fn week(now: u64) -> Vec<Counts> {
    [
        (900, 720, 41),
        (1240, 1010, 63),
        (0, 0, 0),
        (310, 190, 12),
        (1890, 1660, 96),
        (1520, 1390, 78),
        (870, 748, 30),
    ]
    .iter()
    .enumerate()
    .filter(|(_, d)| d.0 > 0)
    .map(|(i, &(requests, hits, minutes))| Counts {
        day: local_day(now) - 6 + i as i64,
        requests,
        hits,
        hit_ms_saved: minutes * 45_000,
        remote_ms_saved: minutes * 15_000,
        remote_compiles: requests / 9,
        served_jobs: requests / 12,
        ..Counts::default()
    })
    .collect()
}

/// What mmrc keeps on a 2 TiB drive.
fn storage() -> crate::protocol::StorageStatus {
    const GIB: u64 = 1 << 30;
    crate::protocol::StorageStatus {
        cache_bytes: 118 * GIB,
        cache_counting: false,
        cache_budget: 300 * GIB,
        auto: true,
        free_bytes: Some(1130 * GIB),
        week_bytes: 46 * GIB,
        tidy: true,
        usage: Some(crate::protocol::FolderUsage {
            budget: 400 * GIB,
            auto: true,
            share: 20,
            drive: 2048 * GIB,
            store: 118 * GIB,
            pools: 64 * GIB,
            build: 21 * GIB,
            workspaces: 9,
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// A configured peer with `running` of this machine's units on it.
fn peer(host: &str, running: u32) -> crate::protocol::PeerStatus {
    crate::protocol::PeerStatus {
        host: host.into(),
        state: "connected".into(),
        running,
        ..Default::default()
    }
}

/// The farm's other machines as the rules know them.
fn members() -> Vec<Pick> {
    vec![
        Pick {
            id: "a1".into(),
            name: "node-s".into(),
        },
        Pick {
            id: "b2".into(),
            name: "node-t".into(),
        },
    ]
}

/// A rule of `scope` for node-s alone (this machine left out), ending in an hour.
fn node_s_only(scope: Scope) -> RuleView {
    RuleView {
        scope,
        rule: Rule {
            choice: Choice::Selected {
                machines: vec![members()[0].clone()],
                here: false,
            },
            until: Some(1_797_789_600),
            keep_serving: false,
            set_at: 1_797_789_600 - 7200,
            id: 3,
        },
        what: "node-s only".into(),
        gone: Vec::new(),
        until_text: Some(crate::farm::view::clock(1_797_789_600)),
    }
}

/// The rules' report with no rule, the farm's members and two recent workspaces.
fn report() -> Report {
    Report {
        members: members(),
        workspaces: vec!["/work/app".into(), "/work/site".into()],
        now: 1_797_789_600 - 3600,
        ..Report::default()
    }
}

fn up(status: Status, view: FarmView) -> Snapshot {
    Snapshot {
        status: Ok(status),
        view: Some(view),
    }
}

/// The snapshot called `name` ([`NAMES`]).
pub fn snapshot(name: &str) -> Option<Snapshot> {
    let mut s = made(name)?;
    // Loads and histories that fit what each machine was given to do.
    for r in s.view.iter_mut().flat_map(|v| &mut v.rows) {
        settle(r);
    }
    Some(s)
}

fn made(name: &str) -> Option<Snapshot> {
    let mut st = status();
    st.rules = report();
    st.days = week(st.rules.now);
    st.storage = storage();
    let mut v = farm();
    Some(match name {
        "idle" => up(st, v),
        "local" => {
            st.slots_in_use = 6;
            st.waiting = 4;
            st.builds = vec![build(
                &["serde_derive", "syn", "tokio", "hyper", "regex", "clap"],
                4,
            )];
            v.rows[0].summary.slots_in_use = 6;
            v.rows[0].summary.local_jobs = 6;
            up(st, v)
        }
        "farm" => {
            st.slots_in_use = 12;
            st.builds = vec![build(&["tokio", "hyper"], 0)];
            st.builds[0].remote = (0..8)
                .map(|i| (format!("crate{i}"), "node-s".into()))
                .collect();
            let site = build(&["axum", "tower", "sqlx-core", "site"], 3);
            let docs = build(&["markdown", "docs", "search", "theme"], 0);
            st.builds
                .push(at(site, "site", "test --workspace", Some(23), 41));
            st.builds.push(at(docs, "docs", "clippy", None, 12));
            st.waiting = 3;
            st.peers = vec![peer("node-s", 8), peer("node-t", 0)];
            v.rows[0].summary.slots_in_use = 12;
            v.rows[0].summary.local_jobs = 10;
            v.rows[0].summary.served_jobs = 2;
            v.rows[1].summary.slots_in_use = 14;
            v.rows[1].summary.served_jobs = 14;
            v.rows[2].summary.slots_in_use = 3;
            v.rows[2].summary.local_jobs = 1;
            v.rows[2].summary.served_jobs = 2;
            v.rows[2].summary.builds = 1;
            up(st, v)
        }
        "five" => {
            st.slots_in_use = 9;
            let crates = [
                "polars-core",
                "arrow2",
                "serde",
                "syn",
                "regex",
                "rayon",
                "chrono",
                "ring",
                "zstd",
            ];
            st.builds = vec![build(&crates, 0)];
            v.rows[0].summary.slots_in_use = 9;
            v.rows[0].summary.local_jobs = 9;
            v.rows[1].summary.slots_in_use = 6;
            v.rows[1].summary.served_jobs = 6;
            v.rows[2].state = "lost 4m".into();
            let mut laptop = summary("laptop", 10, 0);
            laptop.version = "1.0.9".into();
            let mut laptop = row("laptop", Link::Peer, laptop);
            laptop.state = "upgrading to 1.1.0".into();
            v.rows.push(laptop);
            let mut ci = summary("ci-01", 32, 0);
            ci.host_triple = "x86_64-unknown-linux-gnu".into();
            ci.serve.on = false;
            v.rows.push(row("ci-01", Link::Peer, ci));
            up(st, v)
        }
        "rule" => {
            st.rules.machine = Some(node_s_only(Scope::Machine));
            st.rules.serving_held = true;
            st.rules.serving_until = Some(1_797_789_600);
            st.builds = vec![build(&[], 0)];
            st.builds[0].remote = (0..9)
                .map(|i| (format!("crate{i}"), "node-s".into()))
                .collect();
            st.peers = vec![peer("node-s", 9)];
            v.rows[1].summary.slots_in_use = 9;
            v.rows[1].summary.served_jobs = 9;
            up(st, v)
        }
        "waiting" => {
            st.rules.machine = Some(node_s_only(Scope::Machine));
            st.rules.serving_held = true;
            st.rules.serving_until = Some(1_797_789_600);
            st.rules.waiting = (0..6)
                .map(|i| WaitView {
                    krate: format!("crate{i}"),
                    dir: "/work/app".into(),
                    rule: None,
                    machines: "node-s".into(),
                    cause: Cause::Offline,
                    secs: 40,
                })
                .collect();
            st.builds = vec![build(&[], 0)];
            st.builds[0].waiting = (0..6)
                .map(|i| (format!("crate{i}"), "node-s".into()))
                .collect();
            v.rows[1].state = "lost 1m".into();
            up(st, v)
        }
        "folder" => {
            st.rules.dirs = vec![node_s_only(Scope::Dir("/work/app".into()))];
            up(st, v)
        }
        "problem" => {
            v.rows[1].summary.slots_in_use = 12;
            v.rows[1].summary.local_jobs = 12;
            v.rows[1].summary.builds = 1;
            v.rows[1].summary.disk_free = Some((12 << 30) / 10);
            v.rows[1].summary.problems.push(problem(
                "disk_low",
                "1.2G free on the storage drive",
                "free space, or lower cache_size_gb (mmrc clean empties the cache)",
            ));
            v.rows[2].state = "lost 2m10s".into();
            up(st, v)
        }
        "down" => Snapshot {
            status: Err(Down::NotRunning),
            view: None,
        },
        "restart" => Snapshot {
            status: Err(Down::OtherVersion),
            view: None,
        },
        "upgrade" => {
            v.rows[2].summary.version = "1.0.9".into();
            v.rows[2].summary.problems.push(problem(
                "version",
                "mmrc 1.0.9, newest 1.1.0",
                "mmrc farm upgrade node-t",
            ));
            up(st, v)
        }
        "upgrade-me" => {
            v.rows[0].summary.version = "1.0.9".into();
            v.rows[0].summary.problems.push(problem(
                "version",
                "mmrc 1.0.9, newest 1.1.0",
                "upgrade mmrc on this machine (cargo install --locked mmrc)",
            ));
            up(st, v)
        }
        "solo" => {
            v.rows.truncate(1);
            up(st, v)
        }
        "many" => {
            st.slots_in_use = 18;
            v.rows[0].summary.slots_in_use = 18;
            v.rows[0].summary.served_jobs = 18;
            for i in 1..=10 {
                let name = format!("ci-{i:02}");
                let mut s = summary(&name, 32, (i * 3) % 33);
                s.host_triple = "x86_64-unknown-linux-gnu".into();
                s.local_jobs = s.slots_in_use;
                s.builds = u32::from(i % 3 == 0);
                v.rows.push(row(&name, Link::Peer, s));
            }
            v.rows[0].summary.problems.push(problem(
                "storage_missing",
                "the storage folder …/mmrc is missing",
                "plug its drive back in",
            ));
            v.rows[0].summary.problems.push(problem(
                "fallbacks",
                "3 compiles ran without the daemon in the last 10 minutes",
                "mmrc doctor says why",
            ));
            v.rows[4].summary.problems.push(problem(
                "swap",
                "memory is short: fewer compiles start there",
                "fewer cores or serve_slots (mmrc farm slots)",
            ));
            v.rows[5].manageable = false;
            v.rows[5].summary.disk_free = Some((41 << 30) / 10);
            v.rows[5].summary.problems.push(problem(
                "disk_low",
                "4.1G free on the storage drive",
                "free space, or lower cache_size_gb (mmrc clean empties the cache)",
            ));
            st.config_error = Some("line 3: expected a number".into());
            v.rows[0].summary.problems.push(problem(
                "config",
                "line 3: expected a number",
                "fix the config file",
            ));
            st.farm_notes.push(FarmNote::PrivateJoin {
                member: "3f2a9c".into(),
                label: "ci-11 (3f2a9c)".into(),
                network: "3f2a9c41d2e0".into(),
            });
            up(st, v)
        }
        "busy" => {
            st.slots_in_use = 18;
            st.waiting = 41;
            v.rows[0].summary.slots_in_use = 18;
            v.rows[0].summary.local_jobs = 18;
            for i in 1..=8 {
                let name = format!("ci-{i:02}");
                let mut s = summary(&name, 32, (i * 5) % 33);
                s.host_triple = "x86_64-unknown-linux-gnu".into();
                s.served_jobs = s.slots_in_use;
                st.peers.push(peer(&name, s.slots_in_use / 2));
                v.rows.push(row(&name, Link::Peer, s));
            }
            v.rows[2].summary.host_triple = "x86_64-pc-windows-msvc".into();
            for i in 0..30u32 {
                let mut b = match i {
                    // Two wait for the first, which compiles the same.
                    3 | 4 => {
                        let mut b = build(&[], 0);
                        b.following = vec![("polars-core".into(), "/work/app-0".into())];
                        b
                    }
                    n if n > 12 => build(&[], 2),
                    0..=5 => build(&["polars-core", "arrow2", "datafusion"], 3),
                    _ => build(&["polars-core"], 1),
                };
                if i % 4 == 0 && i < 12 {
                    b.remote = (0..v.rows.len())
                        .skip(3)
                        .flat_map(|m| (0..3).map(move |c| (m, c)))
                        .map(|(m, c)| (format!("crate{c}"), v.rows[m].name.clone()))
                        .collect();
                }
                let commands = ["build --release", "test --workspace", "clippy", "check"];
                let command = commands[i as usize % 4];
                let percent = (i % 5 != 2).then_some((94 - i * 3) as u8);
                let b = at(
                    b,
                    &format!("app-{i}"),
                    command,
                    percent,
                    (320 - i * 9).into(),
                );
                st.builds.push(b);
            }
            st.rules.first = Some((
                crate::placement::rule::First {
                    dir: "/work/app-7".into(),
                    until: None,
                },
                None,
            ));
            up(st, v)
        }
        "nearby" => {
            v.rows.truncate(1);
            st.farm_notes = vec![
                FarmNote::NewNetwork {
                    id: "0a1b2c3d4e5f".into(),
                    label: "enp0s1 (gateway c2:c7:…)".into(),
                    machines: 2,
                },
                FarmNote::OtherFarm { machines: 2 },
            ];
            up(st, v)
        }
        _ => return None,
    })
}
