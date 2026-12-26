//! `mmrc install`: what mmrc works better with and this machine lacks ([`crate::extras`]), shown
//! with one question, then installed.

use crate::config::Config;
use crate::extras::{self, Extra, NAMES};
use std::io::{BufRead, IsTerminal, Write};

/// `mmrc install`'s arguments.
#[derive(Debug, Default, PartialEq, Eq)]
struct Args {
    /// Only these (none: all).
    names: Vec<String>,
    yes: bool,
    dry_run: bool,
    /// Set `auto_install`.
    auto: Option<bool>,
    /// Go without `names` from now on.
    skip: bool,
}

fn parse(args: &[String]) -> Result<Args, String> {
    let mut out = Args::default();
    for a in args {
        match a.as_str() {
            "-y" | "--yes" => out.yes = true,
            "--dry-run" => out.dry_run = true,
            "--auto" => out.auto = Some(true),
            "--no-auto" => out.auto = Some(false),
            "--skip" => out.skip = true,
            n if NAMES.contains(&n) => out.names.push(n.into()),
            // As their subcommands and packages are called.
            "nextest" | "zigbuild" | "xwin" => out.names.push(format!("cargo-{a}")),
            "zig" => out.names.push(extras::ZIGBUILD.into()),
            n if crate::buildtools::item(n).is_some() => out.names.push(n.into()),
            _ => {
                return Err(format!(
                    "{a:?} is nothing it installs: {}, {}",
                    NAMES.join(", "),
                    crate::buildtools::all_names()
                ));
            }
        }
    }
    if out.skip && (out.names.is_empty() || out.auto.is_some() || out.yes) {
        return Err("--skip takes the names of what to go without, and nothing else".into());
    }
    if out.auto == Some(false) && (out.yes || !out.names.is_empty()) {
        return Err("--no-auto installs nothing: give it alone".into());
    }
    Ok(out)
}

/// `mmrc install [name…] [--yes] [--dry-run] [--auto|--no-auto]`.
pub(super) fn main(args: &[String]) -> anyhow::Result<i32> {
    let args = match parse(args) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("mmrc install: {e}\n{}", super::usage_of("install"));
            return Ok(2);
        }
    };
    if args.auto == Some(false) {
        set_auto(false, args.dry_run)?;
        return Ok(0);
    }
    if args.skip {
        let skip = args.names;
        edit_config(
            args.dry_run,
            &format!("skip_tools has {}", skip.join(", ")),
            |t| with_skipped(t, &skip),
        )?;
        return Ok(0);
    }
    let (tools, no_way) = crate::buildtools::to_install(&args.names);
    let missing: Vec<Extra> = if args.names.is_empty() {
        extras::wanted(&Config::load_or_last_good(&crate::config::paths()).0)
    } else {
        (extras::missing().into_iter())
            .filter(|e| args.names.iter().any(|n| n == e.name))
            .chain(tools)
            .collect()
    };
    if !no_way.is_empty() {
        let host = crate::remote::server::host_triple();
        let how = crate::buildtools::by_hand(&no_way, &host, "");
        eprintln!("mmrc install: nothing here installs them: {how}");
        if missing.is_empty() {
            return Ok(1);
        }
    }
    if missing.is_empty() {
        println!("mmrc install: nothing is missing");
    } else {
        print!("{}", list(&missing));
        if args.dry_run {
            println!("Nothing is installed (--dry-run).");
        } else if !args.yes && !agreed()? {
            return Ok(1);
        }
    }
    if args.auto == Some(true) {
        set_auto(true, args.dry_run)?;
    }
    if args.dry_run {
        return Ok(0);
    }
    let mut failed = i32::from(!no_way.is_empty());
    for e in &missing {
        println!("{}:", e.name);
        match extras::install(e, true, &|step| println!("  {step}")) {
            Ok(()) => println!("  installed"),
            Err(why) => {
                failed = 1;
                eprintln!("mmrc install: {}: {why}", e.name);
            }
        }
    }
    Ok(failed)
}

/// What is missing, as shown before the question.
fn list(missing: &[Extra]) -> String {
    let mut out = "Missing here:\n".to_string();
    for e in missing {
        out.push_str(&format!("  {:<15} {}\n", e.name, e.what));
        for s in &e.steps {
            out.push_str(&format!("  {:<15} > {}\n", "", s.text()));
        }
    }
    out
}

/// The one question. Not a terminal: nothing is asked, nor done.
fn agreed() -> anyhow::Result<bool> {
    if !(std::io::stdin().is_terminal() && std::io::stdout().is_terminal()) {
        eprintln!("mmrc install: not a terminal, so nothing is asked: add --yes to install them");
        return Ok(false);
    }
    print!("Install them? [Y/n] ");
    std::io::stdout().flush()?;
    let mut line = String::new();
    let read = std::io::stdin().lock().read_line(&mut line)?;
    let line = line.trim().to_ascii_lowercase();
    let yes = read > 0 && matches!(line.as_str(), "" | "y" | "yes");
    if !yes {
        println!("mmrc install: nothing installed");
    }
    Ok(yes)
}

/// Write `auto_install = on` in the config.
fn set_auto(on: bool, dry_run: bool) -> anyhow::Result<()> {
    let what = format!("auto_install is {}", if on { "on" } else { "off" });
    edit_config(dry_run, &what, |t| with_auto(t, on))
}

/// Put `edit` of the config file's text in its place, saying `what` it says then; the daemon
/// reads it itself.
fn edit_config(
    dry_run: bool,
    what: &str,
    edit: impl Fn(&str) -> Result<String, String>,
) -> anyhow::Result<()> {
    let file = crate::config::paths().config_file;
    if dry_run {
        println!("would write to {}: {what}", file.display());
        return Ok(());
    }
    let text = match std::fs::read_to_string(&file) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => anyhow::bail!("{}: {e}", file.display()),
    };
    let new = edit(&text).map_err(|e| anyhow::anyhow!("{}: {e}", file.display()))?;
    if new != text {
        crate::cargo_config::replace(&file, &new)?;
    }
    println!("{what} ({})", file.display());
    Ok(())
}

/// Config `text` with `names` among its `skip_tools`, the rest as it was.
fn with_skipped(text: &str, names: &[String]) -> Result<String, String> {
    let had = toml::from_str::<Config>(text).map_err(|e| e.to_string())?;
    let mut all = had.skip_tools;
    all.extend(names.iter().cloned());
    all.sort();
    all.dedup();
    let list: toml_edit::Array = all.iter().map(String::as_str).collect();
    let mut doc: toml_edit::DocumentMut =
        (text.parse()).map_err(|e: toml_edit::TomlError| e.to_string())?;
    if let Some(v) = doc.get_mut("skip_tools").and_then(|i| i.as_value_mut()) {
        let decor = v.decor().clone();
        *v = list.into();
        *v.decor_mut() = decor;
        return Ok(doc.to_string());
    }
    Ok(crate::setup::with_top_key("skip_tools", list, text))
}

/// Config `text` with `auto_install = on`, the rest as it was.
fn with_auto(text: &str, on: bool) -> Result<String, String> {
    toml::from_str::<Config>(text).map_err(|e| e.to_string())?;
    let mut doc: toml_edit::DocumentMut =
        (text.parse()).map_err(|e: toml_edit::TomlError| e.to_string())?;
    match doc.get_mut("auto_install").and_then(|i| i.as_value_mut()) {
        Some(v) => {
            let decor = v.decor().clone();
            *v = on.into();
            *v.decor_mut() = decor;
            Ok(doc.to_string())
        }
        None => Ok(crate::setup::with_top_key("auto_install", on, text)),
    }
}

/// `mmrc doctor`'s lines on what machines of the farm are missing that commands of this one need:
/// the one notice of each, with its answer.
pub(super) fn farm_lines(socket: &std::path::Path) -> Vec<String> {
    use crate::farm::{FarmControl, FarmControlReply};
    use crate::protocol::{Control, ControlReply};
    let Ok(ControlReply::Farm(FarmControlReply::View(v))) =
        super::control(socket, Control::Farm(FarmControl::View))
    else {
        return Vec::new();
    };
    let of = |r: &crate::farm::book::Row| -> Vec<String> {
        (r.summary.problems.iter())
            .filter(|p| p.code == crate::buildtools::MISSING)
            .map(|p| {
                let ask = match crate::buildtools::offered(p).is_empty() {
                    true => "",
                    false => "Install? ",
                };
                let said = crate::buildtools::sentence(&r.name, p);
                format!("{said}. {ask}{}", p.fix)
            })
            .collect()
    };
    v.rows.iter().flat_map(of).collect()
}

/// `mmrc doctor`'s line on them.
pub(super) fn doctor_line(cfg: &Config) -> String {
    let missing = extras::wanted(cfg);
    if missing.is_empty() {
        return "nothing is missing".into();
    }
    let names = |own: bool| -> Vec<&str> {
        (missing.iter())
            .filter(|e| e.by_itself() == own)
            .map(|e| e.name)
            .collect()
    };
    let all = [names(true), names(false)].concat().join(", ");
    if cfg.auto_install != Some(true) {
        return format!("missing {all}: `mmrc install` adds them");
    }
    match (names(true).join(", "), names(false).join(", ")) {
        (own, rest) if rest.is_empty() => format!("missing {own}: installed in the background"),
        (own, rest) if own.is_empty() => format!("missing {rest}: `mmrc install` adds them"),
        (own, rest) => {
            format!("missing {own}: installed in the background; {rest}: `mmrc install` adds them")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(a: &str) -> Result<Args, String> {
        parse(&(a.split_whitespace().map(String::from)).collect::<Vec<_>>())
    }

    #[test]
    fn names_and_flags() {
        let a = args("nextest cargo-xwin zig -y").unwrap();
        assert_eq!(a.names, ["cargo-nextest", "cargo-xwin", "cargo-zigbuild"]);
        assert!(a.yes && !a.dry_run && a.auto.is_none());
        assert_eq!(args("--auto").unwrap().auto, Some(true));
        assert!(args("rustc").unwrap_err().contains("cargo-nextest"));
        assert!(args("--no-auto qemu").is_err());
        assert!(args("--skip qemu").unwrap().skip);
        assert!(args("--skip").is_err());
    }

    #[test]
    fn auto_install_is_one_line_of_the_config() {
        let text = "# mine\ncores = 4 # few\n\n[cargo]\npool = true\n";
        let on = with_auto(text, true).unwrap();
        assert_eq!(on, format!("auto_install = true\n{text}"));
        let off = with_auto(&on, false).unwrap();
        assert_eq!(off, format!("auto_install = false\n{text}"));
        assert_eq!(with_auto(&off, false).unwrap(), off);
        assert!(with_auto("cores = [", true).is_err());
    }

    #[test]
    fn what_to_go_without_adds_up() {
        let skip = |t: &str, n: &str| with_skipped(t, &[n.to_string()]).unwrap();
        let one = skip("cores = 4\n", "sqlite3");
        assert_eq!(one, "skip_tools = [\"sqlite3\"]\ncores = 4\n");
        let two = skip(&one, "qemu");
        assert_eq!(two, "skip_tools = [\"qemu\", \"sqlite3\"]\ncores = 4\n");
        assert_eq!(skip(&two, "qemu"), two);
    }

    #[test]
    fn the_list_says_what_for_and_how() {
        let e = Extra {
            name: "cargo-xwin",
            what: "builds for Windows",
            steps: vec![extras::Step::Crate("cargo-xwin")],
        };
        assert_eq!(
            list(&[e]),
            "Missing here:\n  cargo-xwin      builds for Windows\n                  \
             > cargo install --locked cargo-xwin\n"
        );
    }
}
