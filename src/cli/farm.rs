//! `mmrc farm status [--json]`, `mmrc farm <action> <machine> [args] [--yes]`, the farm's
//! membership (`invite`, `join`, `members`, `remove`, `restore`, `add`, `token`, `network`,
//! `networks`, `ack`, `pin`) and
//! `mmrc metrics`: everything `mmrc top` shows or does, as
//! commands and JSON (agent-first). Without a terminal an action refuses to run without
//! `--yes`; the agent guide says agents run none unless the user asks.

use crate::config;
use crate::farm::book::FarmView;
use crate::farm::{Action, FarmControl, FarmControlReply};
use crate::protocol::{Control, ControlReply};
use std::io::{BufRead, IsTerminal, Write};
use std::time::{Duration, Instant};

/// How long a farm query may take: a request over a session waits up to
/// [`crate::farm::serve::REQUEST_TIMEOUT`].
const FARM_TIMEOUT: Duration = Duration::from_secs(200);
/// How long `farm upgrade` follows an upgrade (a `cargo install` from source takes minutes).
const UPGRADE_WAIT: Duration = Duration::from_secs(3600);

pub(super) const USAGE: &str = "\
usage: mmrc farm <command> [...]

Looking (changes nothing):
  mmrc farm status [--json]               every machine once: state, arch, slots, version,
                                          toolchains
  mmrc farm details <machine> [--json]    its jobs, builds, use by machine today, sessions
  mmrc farm log <machine> [--lines N]     the end of its daemon log (50 lines)
  mmrc farm doctor <machine>              its doctor report
  mmrc farm members [--json]              the farm's machines, their roles, how each joined
  mmrc farm networks [--json]             the networks this machine has seen, and which are
                                          private
  mmrc farm tokens [--json]               the farm's join tokens

Acting on a machine (asks first; without a terminal, only with --yes):
  mmrc farm serve <machine> on|off [--yes]  take compiles from other machines, or not (its
                                          running ones finish)
  mmrc farm send <machine> on|off [--yes]   send its compiles to other machines, or not
  mmrc farm dev <machine>|all fast [<setting>=<value>...]|on|off [--yes]  its development builds
                                          in the fast mode (on: with the settings it last
                                          had), or as cargo asks (`mmrc dev`)
  mmrc farm cancel <machine> <job-id> [--yes]  end a job it serves for another machine (ids in
                                          `details`); that machine compiles it itself
  mmrc farm slots <machine> [--cores N] [--serve-slots N] [--yes]  edit its config, reload
  mmrc farm peer <machine> <peer> on|off [--yes]  let it use that peer, or not
  mmrc farm reload|tidy|clear-cache|restart|upgrade <machine> [--yes]  reload its config, run
                                          a tidy pass, empty its cache, restart its daemon,
                                          or bring it to this machine's mmrc
  mmrc farm install <machine> [<name>...] [--yes]  install the tools it is missing there, or
                                          those named (ffmpeg, cmake, ...)
  mmrc farm install <machine> <name>... --skip [--yes]  it goes without them: never offered again

Membership (an admin's):
  mmrc farm invite                        a one-use join code, open 10 minutes
  mmrc farm join <code> [--at <host:port>]  join with a code (--at: where the inviting
                                          machine is, when it is not on this network)
  mmrc farm join --token <token> [--at <host:port>]  join with a token
  mmrc farm join [--farm <id>]            join the farm of this private network, as a worker
  mmrc farm token create [--ephemeral] [--expires 30d]  a token for CI and other machines
  mmrc farm token revoke <id> [--yes]     end a token
  mmrc farm network private|not-private [--id <id>]  mark the network this machine is on
  mmrc farm ack                           accept the machines that joined on a private network
  mmrc farm remove|restore <machine> [--yes]  take a machine out of the farm, or back in
  mmrc farm leave [--yes]                 take this machine out of it (any machine may)
  mmrc farm add <host:port>               a member's address, given by hand
  mmrc farm pin set|off                   a PIN another member must prove before this machine
                                          serves it (asked for, or a line on stdin)
  mmrc farm pin enter <machine>           prove that machine's PIN

<machine> is a name from `mmrc farm status` (`local` is this machine).";

/// Ask this machine's daemon `c`.
pub(super) fn ask(c: FarmControl, timeout: Duration) -> anyhow::Result<FarmControlReply> {
    let socket = config::paths().socket;
    match super::control_within(&socket, Control::Farm(c), timeout) {
        Ok(ControlReply::Farm(r)) => Ok(r),
        Ok(other) => anyhow::bail!("unexpected answer: {other:?}"),
        Err(e) if super::no_daemon(&e) => {
            anyhow::bail!("no daemon is running here (start it: mmrc daemon, or mmrc setup)")
        }
        Err(e) => Err(super::unanswered(&socket, e)),
    }
}

/// The farm view now.
pub(super) fn view() -> anyhow::Result<FarmView> {
    match ask(FarmControl::View, super::CONTROL_TIMEOUT)? {
        FarmControlReply::View(v) => Ok(*v),
        other => anyhow::bail!("unexpected answer: {other:?}"),
    }
}

fn on_off(w: &str) -> Option<bool> {
    match w {
        "on" => Some(true),
        "off" => Some(false),
        _ => None,
    }
}

/// A parsed `farm` command line.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Cmd {
    Status {
        json: bool,
    },
    Details {
        machine: String,
        json: bool,
    },
    Log {
        machine: String,
        lines: u32,
    },
    Doctor {
        machine: String,
    },
    Act {
        machine: String,
        action: Action,
        yes: bool,
    },
    Upgrade {
        machine: String,
        yes: bool,
    },
    Members {
        json: bool,
    },
    Invite,
    Join {
        code: Option<String>,
        token: Option<String>,
        at: Vec<String>,
    },
    /// Join the farm nearby that offers to take this machine.
    JoinNearby {
        farm: Option<String>,
    },
    Network {
        private: bool,
        id: Option<String>,
    },
    Networks {
        json: bool,
    },
    Ack,
    /// Set this machine's PIN (read from the terminal, or stdin), or switch it off.
    PinSet,
    PinOff,
    PinEnter {
        machine: String,
    },
    Remove {
        machine: String,
        yes: bool,
    },
    Leave {
        yes: bool,
    },
    Restore {
        machine: String,
        yes: bool,
    },
    Add {
        at: String,
    },
    TokenCreate {
        ephemeral: bool,
        expires_secs: Option<u64>,
    },
    TokenRevoke {
        id: String,
        yes: bool,
    },
    Tokens {
        json: bool,
    },
    /// `--help` or `-h` anywhere.
    Help,
}

/// `30d`, `12h`, `90m`, `45s` or plain seconds, in seconds.
fn duration_secs(w: &str) -> Option<u64> {
    let (n, unit) = match w.find(|c: char| !c.is_ascii_digit()) {
        Some(i) => (&w[..i], &w[i..]),
        None => (w, "s"),
    };
    let n: u64 = n.parse().ok()?;
    let k = match unit {
        "s" => 1,
        "m" => 60,
        "h" => 3600,
        "d" => 86_400,
        _ => return None,
    };
    n.checked_mul(k).filter(|&s| s > 0)
}

/// Parse `farm`'s arguments, strictly: an unknown flag, a flag the command does
/// not take, or a word too many is an error naming it.
pub(super) fn parse(args: &[String]) -> Result<Cmd, String> {
    if args.iter().any(|a| a == "--help" || a == "-h") {
        return Ok(Cmd::Help);
    }
    let usage = |why: String| format!("mmrc farm: {why}\n{USAGE}");
    let mut words: Vec<&str> = Vec::new();
    let mut flags: Vec<&str> = Vec::new();
    let mut numbers: std::collections::HashMap<&str, u32> = std::collections::HashMap::new();
    let mut values: std::collections::HashMap<&str, Vec<String>> = std::collections::HashMap::new();
    let mut it = args.iter().map(String::as_str);
    while let Some(a) = it.next() {
        match a {
            "--yes" | "-y" => flags.push("--yes"),
            "--json" => flags.push("--json"),
            "--skip" => flags.push("--skip"),
            "--ephemeral" => flags.push("--ephemeral"),
            "--at" | "--token" | "--expires" | "--farm" | "--id" => {
                let v = it
                    .next()
                    .filter(|v| !v.starts_with("--"))
                    .ok_or_else(|| usage(format!("{a} needs a value")))?;
                flags.push(a);
                values.entry(a).or_default().push(v.to_string());
            }
            "--lines" | "--cores" | "--serve-slots" => {
                let n = it
                    .next()
                    .and_then(|v| v.parse().ok())
                    .ok_or_else(|| usage(format!("{a} needs a number")))?;
                flags.push(a);
                numbers.insert(a, n);
            }
            f if f.starts_with('-') && f.len() > 1 => {
                return Err(usage(format!("unknown flag {f}")));
            }
            w => words.push(w),
        }
    }
    let Some((&cmd, rest)) = words.split_first() else {
        return Err(USAGE.to_string());
    };
    // Which flags each command takes.
    let takes: &[&str] = match cmd {
        "status" | "details" | "members" | "tokens" | "networks" => &["--json"],
        "join" => &["--at", "--token", "--farm"],
        "network" => &["--id"],
        "token" => &["--ephemeral", "--expires", "--yes"],
        "invite" | "add" | "ack" | "pin" => &[],
        "log" => &["--lines"],
        "doctor" => &[],
        "slots" => &["--yes", "--cores", "--serve-slots"],
        "install" => &["--yes", "--skip"],
        _ => &["--yes"],
    };
    if let Some(f) = flags.iter().find(|f| !takes.contains(f)) {
        return Err(usage(format!("{cmd} does not take {f}")));
    }
    let skip = flags.contains(&"--skip");
    let yes = flags.contains(&"--yes");
    let json = flags.contains(&"--json");
    let bad = |what: &str| usage(format!("{cmd}: {what}"));
    let on_off_of = |w: &str| on_off(w).ok_or_else(|| bad(&format!("{w:?} is not on or off")));
    let m = |s: &&str| s.to_string();
    let act = |machine: &&str, action: Action| {
        Ok(Cmd::Act {
            machine: m(machine),
            action,
            yes,
        })
    };
    match (cmd, rest) {
        ("status", []) => Ok(Cmd::Status { json }),
        ("details", [machine]) => Ok(Cmd::Details {
            machine: m(machine),
            json,
        }),
        ("log", [machine]) => Ok(Cmd::Log {
            machine: m(machine),
            lines: numbers.get("--lines").copied().unwrap_or(50),
        }),
        ("doctor", [machine]) => Ok(Cmd::Doctor {
            machine: m(machine),
        }),
        ("serve", [machine, w]) => act(machine, Action::Serve(on_off_of(w)?)),
        ("send", [machine, w]) => act(machine, Action::Send(on_off_of(w)?)),
        ("dev", [machine, mode @ ..]) if !mode.is_empty() => {
            let mode = match mode {
                ["on"] => "on".to_string(),
                m => <crate::dev::Mode as crate::choices::Choice>::parse(&m.join(" "))
                    .map_err(|e| bad(&e))?
                    .to_string(),
            };
            act(machine, Action::Dev(mode))
        }
        ("cancel", [machine, id]) => act(
            machine,
            Action::Cancel(
                id.trim_start_matches('#')
                    .parse()
                    .map_err(|_| bad(&format!("{id:?} is not a job id")))?,
            ),
        ),
        ("slots", [machine]) => {
            let cores = numbers.get("--cores").copied();
            let serve_slots = numbers.get("--serve-slots").copied();
            if cores.is_none() && serve_slots.is_none() {
                return Err(bad("give --cores N and/or --serve-slots N"));
            }
            act(machine, Action::Slots { cores, serve_slots })
        }
        ("peer", [machine, host, w]) => act(
            machine,
            Action::Peer {
                host: host.to_string(),
                enabled: on_off_of(w)?,
            },
        ),
        ("reload", [machine]) => act(machine, Action::Reload),
        ("tidy", [machine]) => act(machine, Action::Tidy),
        ("install", [_]) if skip => Err(bad("--skip takes the names of what to go without")),
        ("install", [machine]) => act(machine, Action::Install),
        ("install", [machine, names @ ..]) => {
            if let Some(n) = names.iter().find(|n| crate::buildtools::item(n).is_none()) {
                let all = crate::buildtools::all_names();
                return Err(bad(&format!("{n:?} is nothing it installs there: {all}")));
            }
            let names = names.iter().map(|n| n.to_string()).collect();
            act(
                machine,
                Action::Tools {
                    names,
                    without: skip,
                },
            )
        }
        ("clear-cache", [machine]) => act(machine, Action::ClearCache),
        ("restart", [machine]) => act(machine, Action::Restart),
        ("upgrade", [machine]) => Ok(Cmd::Upgrade {
            machine: m(machine),
            yes,
        }),
        ("members", []) => Ok(Cmd::Members { json }),
        ("tokens", []) => Ok(Cmd::Tokens { json }),
        ("invite", []) => Ok(Cmd::Invite),
        ("networks", []) => Ok(Cmd::Networks { json }),
        ("ack", []) => Ok(Cmd::Ack),
        ("pin", ["set"]) => Ok(Cmd::PinSet),
        ("pin", ["off"]) => Ok(Cmd::PinOff),
        ("pin", ["enter", machine]) => Ok(Cmd::PinEnter {
            machine: m(machine),
        }),
        ("network", [w]) => Ok(Cmd::Network {
            private: match *w {
                "private" => true,
                "not-private" => false,
                _ => return Err(bad(&format!("{w:?} is not private or not-private"))),
            },
            id: values.get("--id").and_then(|v| v.last().cloned()),
        }),
        ("join", words) => {
            let token = values.get("--token").and_then(|v| v.last().cloned());
            let at = values.get("--at").cloned().unwrap_or_default();
            let farm = values.get("--farm").and_then(|v| v.last().cloned());
            if farm.is_some() && (token.is_some() || !words.is_empty() || !at.is_empty()) {
                return Err(bad(
                    "--farm joins a farm nearby: it takes no code, token or --at",
                ));
            }
            match (words, token) {
                ([], None) if at.is_empty() => Ok(Cmd::JoinNearby { farm }),
                ([code], None) => Ok(Cmd::Join {
                    code: Some(code.to_string()),
                    token: None,
                    at,
                }),
                ([], Some(t)) => Ok(Cmd::Join {
                    code: None,
                    token: Some(t),
                    at,
                }),
                _ => Err(bad("give a join code, or --token <token>")),
            }
        }
        ("remove", [machine]) => Ok(Cmd::Remove {
            machine: m(machine),
            yes,
        }),
        ("leave", []) => Ok(Cmd::Leave { yes }),
        ("restore", [machine]) => Ok(Cmd::Restore {
            machine: m(machine),
            yes,
        }),
        ("add", [at]) => Ok(Cmd::Add { at: at.to_string() }),
        ("token", ["create"]) => {
            if flags.contains(&"--yes") {
                return Err(bad("create does not take --yes"));
            }
            let expires_secs = match values.get("--expires").and_then(|v| v.last()) {
                Some(w) => Some(
                    duration_secs(w)
                        .ok_or_else(|| bad(&format!("{w:?} is not a duration (30d, 12h, 90m)")))?,
                ),
                None => None,
            };
            Ok(Cmd::TokenCreate {
                ephemeral: flags.contains(&"--ephemeral"),
                expires_secs,
            })
        }
        ("token", ["revoke", id]) => {
            if flags
                .iter()
                .any(|f| *f == "--ephemeral" || *f == "--expires")
            {
                return Err(bad("revoke takes only --yes"));
            }
            Ok(Cmd::TokenRevoke {
                id: id.to_string(),
                yes,
            })
        }
        (
            "status" | "details" | "log" | "doctor" | "serve" | "send" | "dev" | "cancel" | "slots"
            | "peer" | "install" | "reload" | "tidy" | "clear-cache" | "restart" | "upgrade"
            | "members" | "tokens" | "invite" | "remove" | "leave" | "restore" | "add" | "token"
            | "network" | "networks" | "ack" | "pin",
            _,
        ) => Err(bad("wrong number of words")),
        _ => Err(usage(format!("unknown command {cmd}"))),
    }
}

/// Whether an action on `machine` may go ahead: `--yes`, or asked on a terminal (
/// stdin and stderr both, the question on stderr, so a redirected stdout never hides it).
fn consent(what: &str, machine: &str, yes: bool) -> Result<bool, String> {
    let terminal = std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
    consent_with(
        what,
        machine,
        yes,
        terminal,
        &mut std::io::stdin().lock(),
        &mut std::io::stderr(),
    )
}

fn consent_with(
    what: &str,
    machine: &str,
    yes: bool,
    terminal: bool,
    input: &mut dyn BufRead,
    out: &mut dyn Write,
) -> Result<bool, String> {
    if yes {
        return Ok(true);
    }
    if !terminal {
        return Err(format!(
            "{what} on {machine}: not a terminal, so nothing is asked: add --yes to do it"
        ));
    }
    let _ = write!(out, "{what} on {machine}? [y/N] ");
    let _ = out.flush();
    let mut line = String::new();
    let _ = input.read_line(&mut line);
    let answer = line.trim().to_ascii_lowercase();
    Ok(answer == "y" || answer == "yes")
}

/// Text from other machines, safe for a terminal: control characters (escape
/// sequences a machine's name, label, log or problem may carry) become `?`; lines stay.
pub(super) fn printable(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_control() && c != '\n' && c != '\t' {
                '?'
            } else {
                c
            }
        })
        .collect()
}

/// Print a reply; its exit code. Everything from other machines goes through [`printable`].
fn print_reply(r: FarmControlReply) -> i32 {
    match r {
        FarmControlReply::Done(t) => {
            println!("{}", printable(&t));
            0
        }
        FarmControlReply::Refused(e) => {
            eprintln!("mmrc farm: {}", printable(&e));
            1
        }
        FarmControlReply::Log(lines) => {
            for l in lines {
                println!("{}", printable(&l));
            }
            0
        }
        FarmControlReply::Doctor(t) => {
            print!("{}", printable(&t));
            0
        }
        FarmControlReply::Details(d) => {
            print!("{}", printable(&details_text(&d)));
            0
        }
        FarmControlReply::View(v) => {
            print!("{}", printable(&crate::farm::view::render_status(&v)));
            0
        }
        FarmControlReply::Members(rows) => {
            print!("{}", printable(&crate::farm::manage::members_text(&rows)));
            0
        }
        FarmControlReply::Tokens(rows) => {
            print!("{}", printable(&tokens_text(&rows)));
            0
        }
        FarmControlReply::Networks(rows) => {
            print!("{}", printable(&networks_text(&rows)));
            0
        }
        FarmControlReply::Offers(offers) => {
            print!("{}", printable(&offers_text(&offers)));
            0
        }
    }
}

/// The networks as text.
fn networks_text(rows: &[crate::farm::nearby::NetworkRow]) -> String {
    if rows.is_empty() {
        return "this machine is on no network with a gateway, and the farm decided none\n".into();
    }
    let mut t = String::new();
    for r in rows {
        let here = match (&r.here, &r.subnet) {
            (Some(h), Some(s)) => format!("{h} {s}"),
            _ => "not here".to_string(),
        };
        let now = if r.private_now {
            " (counts as private here now)"
        } else {
            ""
        };
        t.push_str(&format!("{}  {here}  {}{now}\n", r.id, r.state));
    }
    t
}

/// The farms nearby that offer to take this machine, as text.
fn offers_text(offers: &[crate::farm::nearby::Offer]) -> String {
    if offers.is_empty() {
        return format!("{}\n", crate::farm::nearby::NO_OFFER);
    }
    offers
        .iter()
        .map(|o| {
            format!(
                "{} (farm {}): mmrc farm join --farm {}\n",
                o.line(),
                o.farm,
                o.farm
            )
        })
        .collect()
}

/// A line read without echo from the terminal (the prompt on stderr), or from stdin when it
/// is not a terminal.
fn read_secret(prompt: &str) -> anyhow::Result<String> {
    let stdin = std::io::stdin();
    let mut line = String::new();
    if !stdin.is_terminal() {
        stdin.lock().read_line(&mut line)?;
        return Ok(line.trim().to_string());
    }
    eprint!("{prompt}");
    let _ = std::io::stderr().flush();
    let res = crate::sys::without_echo(|| stdin.lock().read_line(&mut line));
    eprintln!();
    res?;
    Ok(line.trim().to_string())
}

/// Join the farm nearby: with `farm` named, at once; else the one offering, after a yes on a
/// terminal.
fn join_nearby(farm: Option<String>) -> anyhow::Result<i32> {
    if farm.is_some() {
        return Ok(print_reply(ask(
            FarmControl::JoinNearby { farm },
            FARM_TIMEOUT,
        )?));
    }
    let offers = match ask(FarmControl::Offers, FARM_TIMEOUT)? {
        FarmControlReply::Offers(o) => o,
        other => return Ok(print_reply(other)),
    };
    let terminal = std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
    match offers.as_slice() {
        [o] if terminal => {
            eprint!("{}", printable(&o.question()));
            let _ = std::io::stderr().flush();
            let mut line = String::new();
            let _ = std::io::stdin().lock().read_line(&mut line);
            if !crate::farm::nearby::Offer::accepted(&line) {
                eprintln!("mmrc farm: not joined");
                return Ok(1);
            }
            Ok(print_reply(ask(
                FarmControl::JoinNearby {
                    farm: Some(o.farm.clone()),
                },
                FARM_TIMEOUT,
            )?))
        }
        [] => {
            eprintln!("mmrc farm: {}", crate::farm::nearby::NO_OFFER);
            Ok(1)
        }
        _ => {
            print!("{}", printable(&offers_text(&offers)));
            Ok(2)
        }
    }
}

/// The live tokens as text.
fn tokens_text(rows: &[crate::farm::manage::TokenRow]) -> String {
    if rows.is_empty() {
        return "no live tokens\n".into();
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let mut t = String::new();
    for r in rows {
        let left = match r.expires {
            None => "no expiry".to_string(),
            Some(e) if e <= now => "expired".to_string(),
            Some(e) => format!(
                "expires in {}",
                super::status::ago((e - now).saturating_mul(1000), 0)
            ),
        };
        let eph = if r.ephemeral { ", ephemeral" } else { "" };
        t.push_str(&format!(
            "{}  made on {}  {left}{eph}\n",
            r.id.chars().take(8).collect::<String>(),
            r.by
        ));
    }
    t
}

/// Ask for `c` after consent to `what` on `machine`; its exit code.
fn confirmed(what: &str, machine: &str, yes: bool, c: FarmControl) -> anyhow::Result<i32> {
    match consent(what, machine, yes) {
        Err(e) => {
            eprintln!("mmrc farm: {e}");
            Ok(2)
        }
        Ok(false) => {
            eprintln!("mmrc farm: not done");
            Ok(1)
        }
        Ok(true) => Ok(print_reply(ask(c, FARM_TIMEOUT)?)),
    }
}

/// `machine` with its name when it was given by its fingerprint or its key, for a question.
fn named(machine: &str) -> String {
    match ask(FarmControl::Members, super::CONTROL_TIMEOUT) {
        Ok(FarmControlReply::Members(rows)) => (rows.iter())
            .find(|r| (r.fingerprint == machine || r.key == machine) && r.name != machine)
            .map_or_else(
                || machine.to_string(),
                |r| format!("{} ({machine})", printable(&r.name)),
            ),
        _ => machine.to_string(),
    }
}

/// A machine's details as text.
pub(super) fn details_text(d: &crate::farm::Details) -> String {
    let mut out = String::new();
    out.push_str("jobs:\n");
    if d.jobs.is_empty() {
        out.push_str("  none\n");
    }
    for j in &d.jobs {
        let id = if j.cancellable {
            format!("#{} ", j.id)
        } else {
            String::new()
        };
        let ended = j.ended.as_ref().map_or(String::new(), |e| {
            format!("  (ended {} ago)", crate::farm::ago(e.ago_ms / 1000))
        });
        out.push_str(&format!(
            "  {id}{}  {}  {}  {}  {}{ended}\n",
            j.krate,
            j.origin,
            crate::farm::arch_text(&j.target),
            j.state,
            crate::farm::ago(j.elapsed_ms / 1000)
        ));
    }
    if !d.builds.is_empty() {
        out.push_str("builds:\n");
        for b in &d.builds {
            let what: String = [&b.command, &b.dir]
                .into_iter()
                .filter(|w| !w.is_empty())
                .map(|w| format!("  {w}"))
                .collect();
            out.push_str(&format!(
                "  {}{what}  {}  {}\n",
                b.origin,
                crate::farm::archs_text(&b.targets),
                build_progress(b)
            ));
        }
    }
    if !d.usage.is_empty() {
        out.push_str("usage today (by machine):\n");
        for u in &d.usage {
            out.push_str(&format!(
                "  {}  received {} jobs ({} busy)  sent {} jobs  {} out / {} in\n",
                u.machine,
                u.jobs_received,
                crate::farm::ago(u.busy_ms / 1000),
                u.jobs_sent,
                crate::farm::bytes(u.bytes_sent),
                crate::farm::bytes(u.bytes_received)
            ));
        }
    }
    if !d.network.is_empty() {
        out.push_str("peers:\n");
        for n in &d.network {
            out.push_str(&format!(
                "  {}  {}  load {}  drops {}  compiles {}  fallbacks {}  {}\n",
                n.machine,
                n.state,
                n.load_age_ms
                    .map_or_else(|| "unknown".to_string(), |ms| format!("{ms}ms ago")),
                n.session_drops,
                n.compiles,
                n.fallbacks,
                net_bytes(n)
            ));
        }
    }
    out
}

/// A peer's bytes: `sent 12 MB (60 MB plain)  received 3 MB  zstd 3`.
pub(super) fn net_bytes(n: &crate::farm::NetRow) -> String {
    let side = |wire: u64, plain: u64| {
        if plain == 0 || plain == wire {
            crate::farm::bytes(wire)
        } else {
            format!(
                "{} ({} plain)",
                crate::farm::bytes(wire),
                crate::farm::bytes(plain)
            )
        }
    };
    let level = match n.level {
        None => String::new(),
        Some(0) => "  raw".to_string(),
        Some(l) => format!("  zstd {l}"),
    };
    format!(
        "sent {}  received {}{level}",
        side(n.bytes_sent, n.plain_sent),
        side(n.bytes_received, n.plain_received)
    )
}

/// A build's progress: `~71% ▓▓▓▓▓▓▓░░░  running 18  remote 6`, or counts without a %.
pub(super) fn build_progress(b: &crate::farm::BuildRow) -> String {
    if b.waits {
        return format!(
            "waits for another cargo's build dir  {}",
            crate::farm::ago(b.elapsed_ms / 1000)
        );
    }
    let mut s = match b.percent {
        Some(p) => {
            let full = usize::from(p / 10);
            format!(
                "~{p}% {}{}",
                "▓".repeat(full),
                "░".repeat(10usize.saturating_sub(full))
            )
        }
        None => format!("{} done", b.done),
    };
    s.push_str(&format!("  running {}", b.running));
    if b.remote > 0 {
        s.push_str(&format!("  remote {}", b.remote));
    }
    if b.queued > 0 {
        s.push_str(&format!("  queued {}", b.queued));
    }
    s.push_str(&format!("  {}", crate::farm::ago(b.elapsed_ms / 1000)));
    s
}

/// `mmrc farm ...`.
pub(super) fn main(args: &[String]) -> anyhow::Result<i32> {
    let cmd = match parse(args) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{e}");
            return Ok(2);
        }
    };
    let declined = || {
        eprintln!("mmrc farm: not done");
        Ok(1)
    };
    match cmd {
        Cmd::Help => {
            println!("{USAGE}");
            Ok(0)
        }
        Cmd::Status { json } => {
            let v = view()?;
            if json {
                println!("{}", crate::farm::view::view_json(&v));
            } else {
                let mut t = crate::farm::view::render_status(&v);
                for r in &v.rows {
                    t.push_str(&format!("  {}\n", crate::farm::view::matrix_line(r)));
                }
                print!("{}", printable(&t));
            }
            Ok(0)
        }
        Cmd::Details { machine, json } => {
            let r = ask(FarmControl::Details { machine }, FARM_TIMEOUT)?;
            match (json, r) {
                (true, FarmControlReply::Details(d)) => {
                    println!("{}", serde_json::to_string(&*d)?);
                    Ok(0)
                }
                (_, r) => Ok(print_reply(r)),
            }
        }
        Cmd::Log { machine, lines } => Ok(print_reply(ask(
            FarmControl::Log { machine, lines },
            FARM_TIMEOUT,
        )?)),
        Cmd::Doctor { machine } => Ok(print_reply(ask(
            FarmControl::Doctor { machine },
            FARM_TIMEOUT,
        )?)),
        Cmd::Act {
            machine,
            action,
            yes,
        } => match consent(&action.describe(), &machine, yes) {
            Err(e) => {
                eprintln!("mmrc farm: {e}");
                Ok(2)
            }
            Ok(false) => declined(),
            Ok(true) => Ok(print_reply(ask(
                FarmControl::Act {
                    machine,
                    action,
                    from: crate::farm::asker(if yes {
                        "mmrc farm --yes"
                    } else {
                        "mmrc farm, confirmed at its prompt"
                    }),
                },
                FARM_TIMEOUT,
            )?)),
        },
        Cmd::Upgrade { machine, yes } => {
            let farm = view().ok();
            // Its name as its row shows it, whichever of its names was given.
            let machine = (farm.as_ref())
                .and_then(|v| v.find(&machine).ok())
                .map_or(machine, |r| r.name.clone());
            // The build the daemon pushes is its own: asked of it.
            let build = farm
                .and_then(|v| v.find("local").ok().map(|r| r.summary.build.clone()))
                .filter(|b| !b.is_empty())
                .unwrap_or_else(|| crate::build().to_string());
            match consent(&format!("upgrade mmrc to {build}"), &machine, yes) {
                Err(e) => {
                    eprintln!("mmrc farm: {e}");
                    return Ok(2);
                }
                Ok(false) => return declined(),
                Ok(true) => {}
            }
            let r = ask(
                FarmControl::Upgrade {
                    machine: machine.clone(),
                },
                FARM_TIMEOUT,
            )?;
            if !matches!(r, FarmControlReply::Done(_)) {
                return Ok(print_reply(r));
            }
            print_reply(r);
            Ok(follow_upgrade(
                &machine,
                &mut view,
                UPGRADE_WAIT,
                Duration::from_millis(500),
                &mut std::io::stdout(),
                &mut std::io::stderr(),
            ))
        }
        Cmd::Members { json } => match ask(FarmControl::Members, super::CONTROL_TIMEOUT)? {
            FarmControlReply::Members(rows) if json => {
                println!("{}", serde_json::to_string(&rows)?);
                Ok(0)
            }
            r => Ok(print_reply(r)),
        },
        Cmd::Tokens { json } => match ask(FarmControl::Tokens, super::CONTROL_TIMEOUT)? {
            FarmControlReply::Tokens(rows) if json => {
                println!("{}", serde_json::to_string(&rows)?);
                Ok(0)
            }
            r => Ok(print_reply(r)),
        },
        Cmd::Invite => Ok(print_reply(ask(
            FarmControl::Invite,
            super::CONTROL_TIMEOUT,
        )?)),
        Cmd::Join { code, token, at } => {
            let c = match (code, token) {
                (Some(code), _) => FarmControl::Join { code, at },
                (None, Some(token)) => FarmControl::JoinToken { token, at },
                (None, None) => unreachable!("parse gives one"),
            };
            Ok(print_reply(ask(c, FARM_TIMEOUT)?))
        }
        Cmd::JoinNearby { farm } => join_nearby(farm),
        Cmd::Network { private, id } => Ok(print_reply(ask(
            FarmControl::Network { private, id },
            super::CONTROL_TIMEOUT,
        )?)),
        Cmd::Networks { json } => match ask(FarmControl::Networks, super::CONTROL_TIMEOUT)? {
            FarmControlReply::Networks(rows) if json => {
                println!("{}", serde_json::to_string(&rows)?);
                Ok(0)
            }
            r => Ok(print_reply(r)),
        },
        Cmd::Ack => Ok(print_reply(ask(FarmControl::Ack, super::CONTROL_TIMEOUT)?)),
        Cmd::PinSet => {
            let pin = read_secret("new PIN (6 or more digits): ")?;
            if let Some(why) = crate::farm::pin::invalid(&pin) {
                eprintln!("mmrc farm: {why}");
                return Ok(1);
            }
            // Typed blind, so typed twice; a script's is as it is.
            if std::io::stdin().is_terminal() && read_secret("again: ")?.trim() != pin.trim() {
                eprintln!("mmrc farm: the two PINs differ: nothing changed");
                return Ok(1);
            }
            Ok(print_reply(ask(
                FarmControl::Pin { pin: Some(pin) },
                super::CONTROL_TIMEOUT,
            )?))
        }
        Cmd::PinOff => Ok(print_reply(ask(
            FarmControl::Pin { pin: None },
            super::CONTROL_TIMEOUT,
        )?)),
        Cmd::PinEnter { machine } => {
            let pin = read_secret(&format!("{machine}'s PIN: "))?;
            // That machine counts every wrong one, and locks this one out after a few.
            if let Some(why) = crate::farm::pin::invalid(&pin) {
                eprintln!("mmrc farm: {why}: nothing sent");
                return Ok(1);
            }
            Ok(print_reply(ask(
                FarmControl::PinEnter { machine, pin },
                FARM_TIMEOUT,
            )?))
        }
        Cmd::Remove { machine, yes } => confirmed(
            "remove from the farm",
            &named(&machine),
            yes,
            FarmControl::Remove {
                machine: machine.clone(),
            },
        ),
        Cmd::Leave { yes } => confirmed("leave the farm", "this machine", yes, FarmControl::Leave),
        Cmd::Restore { machine, yes } => confirmed(
            "put back in the farm",
            &machine,
            yes,
            FarmControl::Restore {
                machine: machine.clone(),
            },
        ),
        Cmd::Add { at } => Ok(print_reply(ask(
            FarmControl::AddAddress { at },
            super::CONTROL_TIMEOUT,
        )?)),
        Cmd::TokenCreate {
            ephemeral,
            expires_secs,
        } => Ok(print_reply(ask(
            FarmControl::TokenCreate {
                ephemeral,
                expires_secs,
            },
            super::CONTROL_TIMEOUT,
        )?)),
        Cmd::TokenRevoke { id, yes } => confirmed(
            "revoke",
            &format!("token {id}"),
            yes,
            FarmControl::TokenRevoke { id: id.clone() },
        ),
    }
}

/// View errors in a row after which `farm upgrade` stops following (5 s at its pace).
const FOLLOW_ERRORS: u32 = 10;

/// Print an upgrade's progress (its row's state, from `view` every `every`) until it ends, for
/// at most `wait`; its exit code. A daemon that stops answering, or an upgrade that is no
/// longer under way though it never ended (its daemon restarted), ends it at once.
fn follow_upgrade(
    machine: &str,
    view: &mut dyn FnMut() -> anyhow::Result<FarmView>,
    wait: Duration,
    every: Duration,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let start = Instant::now();
    let mut last = String::new();
    let mut errors = 0;
    let mut missing = 0;
    while start.elapsed() < wait {
        std::thread::sleep(every);
        let v = match view() {
            Ok(v) => {
                errors = 0;
                v
            }
            Err(e) => {
                errors += 1;
                if errors >= FOLLOW_ERRORS {
                    let _ = writeln!(
                        err,
                        "mmrc farm: the daemon stopped answering ({e:#}). See mmrc farm \
                         status"
                    );
                    return 1;
                }
                continue;
            }
        };
        let Some(r) = v.rows.iter().find(|r| r.name == machine) else {
            missing += 1;
            if missing >= FOLLOW_ERRORS {
                let _ = writeln!(
                    err,
                    "mmrc farm: {machine} is not shown here, so its upgrade cannot be followed: \
                     see mmrc farm status"
                );
                return 1;
            }
            continue;
        };
        if r.state != last {
            let _ = writeln!(out, "{machine}: {}", printable(&r.state));
            last = r.state.clone();
        }
        if r.state.starts_with("upgraded") {
            return 0;
        }
        if r.state.starts_with("upgrade failed") {
            return 1;
        }
        if !r.state.starts_with("upgrading") {
            let _ = writeln!(
                err,
                "mmrc farm: the upgrade of {machine} is no longer under way (its daemon \
                 restarted?): see mmrc farm status"
            );
            return 1;
        }
    }
    let _ = writeln!(
        err,
        "mmrc farm: still upgrading {machine}. See mmrc farm status"
    );
    1
}

/// `mmrc metrics`: the farm as Prometheus text.
pub(super) fn metrics(args: &[String]) -> anyhow::Result<i32> {
    match args {
        [] => {}
        [h] if h == "--help" || h == "-h" => {
            println!("usage: mmrc metrics");
            return Ok(0);
        }
        _ => {
            eprintln!("usage: mmrc metrics");
            return Ok(2);
        }
    }
    print!("{}", crate::farm::view::metrics(&view()?));
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> Result<Cmd, String> {
        parse(&s.split_whitespace().map(String::from).collect::<Vec<_>>())
    }

    /// A token's id is shown by its first 8 characters, whatever its length or text.
    #[test]
    fn token_ids_are_shortened_safely() {
        let row = |id: &str| crate::farm::manage::TokenRow {
            id: id.into(),
            ephemeral: false,
            expires: None,
            by: "node-s".into(),
        };
        let t = tokens_text(&[row("0123456789abcdef"), row("abc"), row("abcdefg\u{e9}h")]);
        assert_eq!(
            t,
            "01234567  made on node-s  no expiry\n\
             abc  made on node-s  no expiry\n\
             abcdefg\u{e9}  made on node-s  no expiry\n"
        );
    }

    #[test]
    fn farm_command_lines_parse() {
        assert_eq!(p("status --json"), Ok(Cmd::Status { json: true }));
        assert_eq!(
            p("serve node-s off --yes"),
            Ok(Cmd::Act {
                machine: "node-s".into(),
                action: Action::Serve(false),
                yes: true
            })
        );
        assert_eq!(
            p("dev all fast opt-level=1 --yes"),
            Ok(Cmd::Act {
                machine: "all".into(),
                action: Action::Dev("fast opt-level=1".into()),
                yes: true
            })
        );
        assert_eq!(
            p("dev box on"),
            Ok(Cmd::Act {
                machine: "box".into(),
                action: Action::Dev("on".into()),
                yes: false
            })
        );
        assert!(p("dev all").is_err() && p("dev all faster").is_err());
        assert_eq!(
            p("slots node-s --cores 8"),
            Ok(Cmd::Act {
                machine: "node-s".into(),
                action: Action::Slots {
                    cores: Some(8),
                    serve_slots: None
                },
                yes: false
            })
        );
        assert_eq!(
            p("peer local box off -y"),
            Ok(Cmd::Act {
                machine: "local".into(),
                action: Action::Peer {
                    host: "box".into(),
                    enabled: false
                },
                yes: true
            })
        );
        assert_eq!(
            p("log node-s --lines 10"),
            Ok(Cmd::Log {
                machine: "node-s".into(),
                lines: 10
            })
        );
        assert_eq!(
            p("upgrade ci-03"),
            Ok(Cmd::Upgrade {
                machine: "ci-03".into(),
                yes: false
            })
        );
        assert!(p("serve node-s maybe").is_err());
        assert!(p("cancel node-s x").is_err());
        assert!(p("explode node-s").is_err());
    }

    /// Unknown or misplaced flags, missing slots figures and extra words are
    /// named, before any consent; `--help` is help, never a machine name.
    #[test]
    fn membership_command_lines_parse() {
        assert_eq!(p("invite"), Ok(Cmd::Invite));
        assert_eq!(p("members --json"), Ok(Cmd::Members { json: true }));
        assert_eq!(
            p("join 123456 --at 10.0.0.2:47811 --at box.local"),
            Ok(Cmd::Join {
                code: Some("123456".into()),
                token: None,
                at: vec!["10.0.0.2:47811".into(), "box.local".into()],
            })
        );
        assert_eq!(
            p("join --token mmrc-token-ab"),
            Ok(Cmd::Join {
                code: None,
                token: Some("mmrc-token-ab".into()),
                at: vec![],
            })
        );
        assert_eq!(p("join"), Ok(Cmd::JoinNearby { farm: None }));
        assert_eq!(
            p("join --farm ab12cd"),
            Ok(Cmd::JoinNearby {
                farm: Some("ab12cd".into())
            })
        );
        assert!(
            p("join 123456 --farm ab")
                .unwrap_err()
                .contains("takes no code")
        );
        assert!(p("join --at box").unwrap_err().contains("give a join code"));
        assert_eq!(
            p("join 123456"),
            Ok(Cmd::Join {
                code: Some("123456".into()),
                token: None,
                at: vec![],
            })
        );
        assert_eq!(
            p("network private"),
            Ok(Cmd::Network {
                private: true,
                id: None
            })
        );
        assert_eq!(
            p("network not-private --id 0a1b2c3d4e5f"),
            Ok(Cmd::Network {
                private: false,
                id: Some("0a1b2c3d4e5f".into())
            })
        );
        assert!(
            p("network maybe")
                .unwrap_err()
                .contains("not private or not-private")
        );
        assert_eq!(p("networks --json"), Ok(Cmd::Networks { json: true }));
        assert_eq!(p("ack"), Ok(Cmd::Ack));
        assert_eq!(p("pin set"), Ok(Cmd::PinSet));
        assert_eq!(p("pin off"), Ok(Cmd::PinOff));
        assert_eq!(
            p("pin enter box"),
            Ok(Cmd::PinEnter {
                machine: "box".into()
            })
        );
        assert!(
            p("pin enter")
                .unwrap_err()
                .contains("wrong number of words")
        );
        assert!(
            p("pin set 123456")
                .unwrap_err()
                .contains("wrong number of words")
        );
        assert!(p("ack --yes").unwrap_err().contains("does not take"));
        assert!(
            p("join 1 --token t")
                .unwrap_err()
                .contains("give a join code")
        );
        assert!(p("join 1 --at").unwrap_err().contains("--at needs a value"));
        assert_eq!(
            p("remove box -y"),
            Ok(Cmd::Remove {
                machine: "box".into(),
                yes: true
            })
        );
        assert_eq!(p("leave --yes"), Ok(Cmd::Leave { yes: true }));
        assert!(p("leave box").is_err());
        assert_eq!(
            p("token create --ephemeral --expires 30d"),
            Ok(Cmd::TokenCreate {
                ephemeral: true,
                expires_secs: Some(30 * 86_400),
            })
        );
        assert!(
            p("token create --expires soon")
                .unwrap_err()
                .contains("not a duration")
        );
        assert!(
            p("token create --yes")
                .unwrap_err()
                .contains("does not take --yes")
        );
        assert_eq!(
            p("token revoke ab12cd34 --yes"),
            Ok(Cmd::TokenRevoke {
                id: "ab12cd34".into(),
                yes: true
            })
        );
        assert!(
            p("invite --yes")
                .unwrap_err()
                .contains("does not take --yes")
        );
        assert_eq!(duration_secs("90m"), Some(5400));
        assert_eq!(duration_secs("12h"), Some(43_200));
        assert_eq!(duration_secs("45"), Some(45));
        assert_eq!(duration_secs("0d"), None);
    }

    #[test]
    fn install_takes_names_of_the_list_only() {
        let p = |l: &str| parse(&(l.split(' ').map(String::from)).collect::<Vec<_>>());
        let tools = |without| Action::Tools {
            names: vec!["ffmpeg".into(), "cmake".into()],
            without,
        };
        for (line, want) in [
            ("install node-s --yes", Action::Install),
            ("install node-s ffmpeg cmake --yes", tools(false)),
            ("install node-s ffmpeg cmake --skip --yes", tools(true)),
        ] {
            match p(line) {
                Ok(Cmd::Act {
                    machine, action, ..
                }) => assert_eq!((machine.as_str(), action), ("node-s", want)),
                _ => panic!("{line}"),
            }
        }
        for bad in [
            "install",
            "install node-s https://example.com/x",
            "install node-s --skip",
            "tidy node-s --skip",
        ] {
            assert!(p(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn farm_parse_is_strict() {
        let e = p("slots node-s --core 8 --yes").unwrap_err();
        assert!(e.contains("unknown flag --core"), "{e}");
        let e = p("slots node-s --yes").unwrap_err();
        assert!(e.contains("--cores N and/or --serve-slots N"), "{e}");
        let e = p("log node-s extra").unwrap_err();
        assert!(e.contains("wrong number of words"), "{e}");
        let e = p("status --yes").unwrap_err();
        assert!(e.contains("status does not take --yes"), "{e}");
        let e = p("serve node-s on --lines 3").unwrap_err();
        assert!(e.contains("does not take --lines"), "{e}");
        assert_eq!(p("restart --help"), Ok(Cmd::Help));
        assert_eq!(p("upgrade node-s -h"), Ok(Cmd::Help));
        assert_eq!(
            p("cancel node-s #7 -y"),
            Ok(Cmd::Act {
                machine: "node-s".into(),
                action: Action::Cancel(7),
                yes: true
            })
        );
    }

    /// The question goes to the error stream; without a terminal nothing is
    /// asked; only a yes goes ahead.
    #[test]
    fn consent_asks_on_stderr_only_on_a_terminal() {
        let mut out = Vec::new();
        let e = consent_with(
            "restart",
            "node-s",
            false,
            false,
            &mut &b"y\n"[..],
            &mut out,
        )
        .unwrap_err();
        assert!(e.contains("add --yes"), "{e}");
        assert!(out.is_empty());
        assert_eq!(
            consent_with("restart", "node-s", false, true, &mut &b"n\n"[..], &mut out),
            Ok(false)
        );
        assert_eq!(String::from_utf8(out).unwrap(), "restart on node-s? [y/N] ");
        let mut out = Vec::new();
        assert_eq!(
            consent_with("restart", "node-s", false, true, &mut &b""[..], &mut out),
            Ok(false),
            "end of input: no"
        );
        assert_eq!(
            consent_with("restart", "node-s", false, true, &mut &b"y\n"[..], &mut out),
            Ok(true)
        );
        assert_eq!(
            consent_with(
                "restart",
                "node-s",
                false,
                true,
                &mut &b"Yes\n"[..],
                &mut out
            ),
            Ok(true)
        );
        assert_eq!(
            consent_with("restart", "node-s", true, false, &mut &b""[..], &mut out),
            Ok(true)
        );
    }

    /// Escape sequences from other machines never reach the terminal.
    #[test]
    fn peer_text_is_printable() {
        assert_eq!(
            printable("box\u{1b}]0;owned\u{7}\u{9b}2J\nnext\tcol"),
            "box?]0;owned??2J\nnext\tcol"
        );
    }

    /// Following an upgrade ends when the daemon stops answering, or when the
    /// upgrade is no longer under way without having ended; otherwise at its end.
    #[test]
    fn follow_upgrade_ends_when_the_upgrade_does() {
        let row = |state: &str| {
            let mut v = crate::farm::view::sample_view();
            v.rows[1].state = state.into();
            v
        };
        let run = |seq: Vec<anyhow::Result<FarmView>>| {
            let mut seq = seq.into_iter();
            let mut view = || seq.next().unwrap_or_else(|| Err(anyhow::anyhow!("gone")));
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let code = follow_upgrade(
                "node-s",
                &mut view,
                Duration::from_secs(30),
                Duration::ZERO,
                &mut out,
                &mut err,
            );
            (
                code,
                String::from_utf8(out).unwrap(),
                String::from_utf8(err).unwrap(),
            )
        };
        let (code, out, _) = run(vec![
            Ok(row("upgrading: checking its version")),
            Ok(row("upgraded node-s to b")),
        ]);
        assert_eq!(code, 0, "{out}");
        let (code, _, err) = run(vec![Ok(row("upgrading: copying"))]);
        assert_eq!(code, 1);
        assert!(err.contains("stopped answering"), "{err}");
        let (code, _, err) = run(vec![Ok(row("upgrading: copying")), Ok(row("lost 3s"))]);
        assert_eq!(code, 1);
        assert!(err.contains("no longer under way"), "{err}");
        let gone = || Ok(crate::farm::book::FarmView::default());
        let (code, _, err) = run((0..FOLLOW_ERRORS).map(|_| gone()).collect());
        assert_eq!(code, 1);
        assert!(err.contains("not shown here"), "{err}");
    }

    #[test]
    fn progress_bar_only_with_a_percent() {
        let b = crate::farm::BuildRow {
            origin: "mac:core".into(),
            done: 34,
            running: 6,
            percent: Some(71),
            elapsed_ms: 252_000,
            ..crate::farm::BuildRow::default()
        };
        assert_eq!(build_progress(&b), "~71% ▓▓▓▓▓▓▓░░░  running 6  4m12s");
        let b = crate::farm::BuildRow { percent: None, ..b };
        assert_eq!(build_progress(&b), "34 done  running 6  4m12s");
        let b = crate::farm::BuildRow { waits: true, ..b };
        assert_eq!(
            build_progress(&b),
            "waits for another cargo's build dir  4m12s"
        );
    }
}
