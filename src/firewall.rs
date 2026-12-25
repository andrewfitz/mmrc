//! The inbound firewall rules that let members reach the daemon on Windows, where Windows
//! Defender Firewall blocks every inbound connection no rule allows, and asks the user about
//! each new program that listens unless a rule names it. [`RULE_NAME`] allows TCP into the farm
//! port; [`DAEMON_RULE_NAME`] allows the daemon's program
//! ([`crate::service::windows::daemon_program`]), whatever it listens on (the farm port, mDNS),
//! so Windows never asks. Adding or removing them takes an administrator, so it runs elevated
//! (one prompt) unless this process already is. Read through PowerShell's `NetSecurity`
//! cmdlets, whose values are the same in every language. Elsewhere no rule is needed.
//!
//! `MMRC_TEST_FIREWALL=<file>` (`test-hooks` only) stands in for the firewall on any system:
//! the file holds the farm rule's port, `<file>.daemon` the daemon rule's program, and no file
//! is no rule.

use crate::sys::powershell::quote;
use std::io;
use std::path::{Path, PathBuf};

/// The farm port's rule's name (its `-Name`, unique in the firewall), also its display name.
pub const RULE_NAME: &str = "mmrc-farm";

/// The daemon's program's rule's name, also its display name.
pub const DAEMON_RULE_NAME: &str = "mmrc-daemon";

/// The farm port's rule and the program the daemon's rule allows (`None`: no such rule, or it
/// is off or blocks).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rules {
    pub farm: Rule,
    pub daemon: Option<PathBuf>,
}

impl Rules {
    /// Whether members reach the daemon running `program` on `port`, and Windows asks nothing
    /// when it listens: the farm rule lets them in and the daemon's rule names `program`.
    pub fn cover(&self, port: u16, program: &Path) -> bool {
        match &self.farm {
            Rule::NotNeeded => true,
            farm => {
                farm.lets_in(port)
                    && self
                        .daemon
                        .as_deref()
                        .is_some_and(|d| same_program(d, program))
            }
        }
    }

    /// Whether either rule is there.
    pub fn any(&self) -> bool {
        !matches!(self.farm, Rule::NotNeeded | Rule::Missing) || self.daemon.is_some()
    }
}

/// Whether two program paths name one file, as Windows compares them (case aside).
fn same_program(a: &Path, b: &Path) -> bool {
    a.to_string_lossy()
        .eq_ignore_ascii_case(&b.to_string_lossy())
}

/// What the firewall has for the farm port.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Rule {
    /// This system needs no rule.
    NotNeeded,
    /// No rule of ours.
    Missing,
    /// Our rule, enabled and allowing inbound TCP into these ports.
    Allows(Vec<u16>),
    /// Our rule, but disabled or not allowing.
    Off,
}

impl Rule {
    /// Whether it lets members reach port `port`.
    pub fn lets_in(&self, port: u16) -> bool {
        match self {
            Rule::NotNeeded => true,
            Rule::Allows(ports) => ports.contains(&port),
            Rule::Missing | Rule::Off => false,
        }
    }
}

/// The `test-hooks` stand-in's file, when set.
fn test_file() -> Option<std::path::PathBuf> {
    #[cfg(feature = "test-hooks")]
    if let Some(f) = std::env::var_os("MMRC_TEST_FIREWALL") {
        return Some(f.into());
    }
    None
}

/// The farm port's rule as the firewall has it now.
pub fn rule() -> io::Result<Rule> {
    rules().map(|r| r.farm)
}

/// `<file>.daemon` of the test stand-in's `file`.
fn test_daemon_file(f: &Path) -> PathBuf {
    let mut p = f.as_os_str().to_owned();
    p.push(".daemon");
    PathBuf::from(p)
}

/// Both rules as the firewall has them now.
pub fn rules() -> io::Result<Rules> {
    if let Some(f) = test_file() {
        let read = |p: &Path| match std::fs::read_to_string(p) {
            Ok(t) => Ok(Some(t.trim().to_string())),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        };
        let farm = match read(&f)? {
            Some(t) => Rule::Allows(t.parse().into_iter().collect()),
            None => Rule::Missing,
        };
        let daemon = read(&test_daemon_file(&f))?.map(PathBuf::from);
        return Ok(Rules { farm, daemon });
    }
    if !cfg!(windows) {
        return Ok(Rules {
            farm: Rule::NotNeeded,
            daemon: None,
        });
    }
    let script = format!(
        "$r = Get-NetFirewallRule -Name '{RULE_NAME}' -ErrorAction SilentlyContinue; \
         if ($r) {{ \"$($r.Enabled) $($r.Action) $($r.Direction)\"; \
         ($r | Get-NetFirewallPortFilter).LocalPort }}; \
         $d = Get-NetFirewallRule -Name '{DAEMON_RULE_NAME}' -ErrorAction SilentlyContinue; \
         if ($d) {{ 'daemon'; \"$($d.Enabled) $($d.Action) $($d.Direction)\"; \
         [int[]][char[]][string]($d | Get-NetFirewallApplicationFilter).Program -join ' ' }}"
    );
    let out = powershell(&script, false)?;
    Ok(parse_rules(&out))
}

/// [`rules`] from what its script prints: for the farm rule `<Enabled> <Action> <Direction>`,
/// then each local port on a line; then for the daemon's, `daemon`, the same first line and its
/// program as the numbers of its UTF-16 units (PowerShell prints text in a code page that may
/// not have its letters). Nothing for a rule that is not there.
pub fn parse_rules(text: &str) -> Rules {
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let (farm, daemon) = match lines.iter().position(|l| *l == "daemon") {
        Some(i) => (&lines[..i], &lines[i + 1..]),
        None => (&lines[..], &[][..]),
    };
    let allows = |head: &str| head.split_whitespace().eq(["True", "Allow", "Inbound"]);
    let farm = match farm.split_first() {
        None => Rule::Missing,
        Some((head, _)) if !allows(head) => Rule::Off,
        Some((_, rest)) => Rule::Allows(
            rest.iter()
                .flat_map(|l| l.split([',', ' ']))
                .filter_map(|p| p.trim().parse().ok())
                .collect(),
        ),
    };
    let daemon = match daemon {
        [head, program, ..] if allows(head) => {
            let units: Result<Vec<u16>, _> = program.split(' ').map(str::parse).collect();
            (units.ok()).map(|u| PathBuf::from(String::from_utf16_lossy(&u)))
        }
        _ => None,
    };
    Rules { farm, daemon }
}

/// The PowerShell lines an administrator runs to add the rules for `port` and the daemon's
/// `program` by hand.
pub fn manual(port: u16, program: &Path) -> String {
    format!(
        "New-NetFirewallRule -Name {RULE_NAME} -DisplayName {RULE_NAME} -Direction Inbound \
         -Protocol TCP -LocalPort {port} -Action Allow; New-NetFirewallRule -Name \
         {DAEMON_RULE_NAME} -DisplayName {DAEMON_RULE_NAME} -Direction Inbound -Program \
         {} -Action Allow",
        quote(&program.to_string_lossy())
    )
}

/// Make the rules allow inbound TCP into `port` and anything inbound to the daemon's `program`
/// (replacing ours if there are any): elevated, with Windows' administrator prompt, unless this
/// process runs elevated.
pub fn allow(port: u16, program: &Path) -> io::Result<()> {
    if let Some(f) = test_file() {
        std::fs::write(test_daemon_file(&f), program.to_string_lossy().as_bytes())?;
        return std::fs::write(f, port.to_string());
    }
    if !cfg!(windows) {
        return Ok(());
    }
    let program = quote(&program.to_string_lossy());
    let script = format!(
        "Remove-NetFirewallRule -Name '{RULE_NAME}' -ErrorAction SilentlyContinue; \
         Remove-NetFirewallRule -Name '{DAEMON_RULE_NAME}' -ErrorAction SilentlyContinue; \
         New-NetFirewallRule -Name '{RULE_NAME}' -DisplayName '{RULE_NAME}' \
         -Description 'mmrc: members of the farm connect to this port' -Direction Inbound \
         -Protocol TCP -LocalPort {port} -Action Allow -Profile Any | Out-Null; \
         New-NetFirewallRule -Name '{DAEMON_RULE_NAME}' -DisplayName '{DAEMON_RULE_NAME}' \
         -Description 'mmrc: the daemon receives what members and mDNS send it' \
         -Direction Inbound -Program {program} -Action Allow -Profile Any | Out-Null"
    );
    powershell(&script, true).map(drop)
}

/// Remove the rules, elevated as [`allow`] is: whether there was one.
pub fn remove() -> io::Result<bool> {
    if let Some(f) = test_file() {
        let _ = std::fs::remove_file(test_daemon_file(&f));
        return match std::fs::remove_file(f) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        };
    }
    if !cfg!(windows) || !rules()?.any() {
        return Ok(false);
    }
    let script = format!(
        "Remove-NetFirewallRule -Name '{RULE_NAME}' -ErrorAction SilentlyContinue; \
         Remove-NetFirewallRule -Name '{DAEMON_RULE_NAME}' -ErrorAction SilentlyContinue"
    );
    powershell(&script, true).map(|_| true)
}

/// Run PowerShell `script` and return what it printed; `elevated`: as an administrator, through
/// Windows' prompt when this process is not one already.
#[cfg(windows)]
fn powershell(script: &str, elevated: bool) -> io::Result<String> {
    let run = |args: Vec<String>| -> io::Result<String> {
        let spec = crate::spawn::Spec {
            program: crate::sys::powershell::program(),
            args: args.into_iter().map(Into::into).collect(),
            env: std::env::vars_os().collect(),
            cwd: None,
        };
        let o = crate::spawn::output(&spec)?;
        if !o.status.success() {
            let err = String::from_utf8_lossy(&o.stderr).trim().to_string();
            return Err(io::Error::other(if err.is_empty() {
                format!("PowerShell exited with {}", o.status)
            } else {
                err
            }));
        }
        Ok(String::from_utf8_lossy(&o.stdout).into_owned())
    };
    let base = ["-NoProfile", "-NonInteractive", "-Command"].map(String::from);
    // Any error not silenced stops the script with exit code 1; one that runs to its end
    // exits 0, an error silenced with `-ErrorAction SilentlyContinue` included.
    let script = format!("$ErrorActionPreference = 'Stop'; {script}; exit 0");
    if !elevated || crate::sys::acl::elevated_admin() {
        return run(base.into_iter().chain([script]).collect());
    }
    // The elevated PowerShell's exit code comes back through Start-Process.
    let inner = quote(&script);
    let exe = quote(&crate::sys::powershell::program().to_string_lossy());
    let outer = format!(
        "$ErrorActionPreference = 'Stop'; \
         $p = Start-Process {exe} -Verb RunAs -Wait -PassThru -WindowStyle Hidden \
         -ArgumentList '-NoProfile','-NonInteractive','-Command',{inner}; exit $p.ExitCode"
    );
    run(base.into_iter().chain([outer]).collect())
        .map_err(|e| io::Error::other(format!("as an administrator: {e}")))
}

#[cfg(not(windows))]
fn powershell(_: &str, _: bool) -> io::Result<String> {
    Err(io::ErrorKind::Unsupported.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A program's path as the script prints it.
    fn printed(path: &str) -> String {
        let units: Vec<String> = path.encode_utf16().map(|u| u.to_string()).collect();
        units.join(" ")
    }

    /// The path of a user whose name no code page may have, or that has a quote in it.
    #[test]
    fn any_letters_in_the_programs_path() {
        let path = "C:\\Users\\Jos\u{e9} \u{142}\u{1f600}\\mmrc-daemon.exe";
        let rules = parse_rules(&format!(
            "True Allow Inbound\r\n47811\r\ndaemon\r\nTrue Allow Inbound\r\n{}\r\n",
            printed(path)
        ));
        assert!(rules.cover(47811, Path::new(path)), "{rules:?}");
        let garbled = parse_rules("daemon\nTrue Allow Inbound\nC:\\Users\\Jos?\\m.exe\n");
        assert_eq!(garbled.daemon, None);
        assert!(manual(1, Path::new("C:\\O'Brien\\m.exe")).contains("'C:\\O''Brien\\m.exe'"));
    }

    #[test]
    fn rules_read_from_powershell() {
        let farm = |t: &str| parse_rules(t).farm;
        assert_eq!(farm(""), Rule::Missing);
        assert_eq!(
            farm("True Allow Inbound\r\n47811\r\n"),
            Rule::Allows(vec![47811])
        );
        assert_eq!(farm("False Allow Inbound\n47811\n"), Rule::Off);
        assert_eq!(farm("True Block Inbound\n47811\n"), Rule::Off);
        assert!(farm("True Allow Inbound\n47811\n").lets_in(47811));
        assert!(!farm("True Allow Inbound\n5000\n").lets_in(47811));
        assert!(Rule::NotNeeded.lets_in(1));
        let program = Path::new(r"C:\Users\a b\AppData\Local\mmrc\bin\mmrc-daemon.exe");
        let both = parse_rules(&format!(
            "True Allow Inbound\r\n47811\r\ndaemon\r\nTrue Allow Inbound\r\n{}\r\n",
            printed(&program.to_string_lossy())
        ));
        assert_eq!(both.daemon.as_deref(), Some(program));
        assert!(both.cover(47811, program));
        let upper = PathBuf::from(program.to_string_lossy().to_uppercase());
        assert!(
            both.cover(47811, &upper),
            "Windows paths compare without case"
        );
        assert!(!both.cover(5000, program));
        assert!(!both.cover(47811, Path::new(r"C:\other\mmrc-daemon.exe")));
        let daemon_only = parse_rules(&format!(
            "daemon\nTrue Allow Inbound\n{}\n",
            printed(r"C:\m.exe")
        ));
        assert_eq!(daemon_only.farm, Rule::Missing);
        assert!(daemon_only.any() && !daemon_only.cover(47811, Path::new(r"C:\m.exe")));
        let off = parse_rules(&format!(
            "True Allow Inbound\n47811\ndaemon\nFalse Allow Inbound\n{}",
            printed(r"C:\m.exe")
        ));
        assert_eq!(off.daemon, None);
        assert!(!off.cover(47811, Path::new(r"C:\m.exe")));
        assert!(!parse_rules("").any());
        let none = Rules {
            farm: Rule::NotNeeded,
            daemon: None,
        };
        assert!(none.cover(1, program) && !none.any());
    }
}
