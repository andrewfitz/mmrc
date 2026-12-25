//! setup's kernel limits: the macOS sysctls it offers to raise, the
//! record of what the raises came to, and the boot plist that keeps them.

use super::{Go, LOCAL, Setup, record_file};
use crate::config;
use crate::spawn;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// The macOS kernel limits setup offers to raise, as `sysctl -n` reads them.
#[derive(Debug, PartialEq, Eq)]
pub struct SysctlFacts {
    pub somaxconn: u32,
    pub maxproc: u32,
    pub maxprocperuid: u32,
}

/// One raise.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SysctlFix {
    /// `kern.ipc.somaxconn`: macOS clamps every listen backlog to it, and refuses connects at
    /// once when the backlog is full.
    Somaxconn(u32),
    /// `kern.maxproc`: processes machine-wide.
    Maxproc(u32),
    /// `kern.maxprocperuid`: processes per user, the first hard limit agents hit.
    Maxprocperuid(u32),
}

impl SysctlFix {
    pub fn key(&self) -> &'static str {
        match self {
            SysctlFix::Somaxconn(_) => "kern.ipc.somaxconn",
            SysctlFix::Maxproc(_) => "kern.maxproc",
            SysctlFix::Maxprocperuid(_) => "kern.maxprocperuid",
        }
    }

    pub fn value(&self) -> u32 {
        match *self {
            SysctlFix::Somaxconn(v) | SysctlFix::Maxproc(v) | SysctlFix::Maxprocperuid(v) => v,
        }
    }

    /// `<key>=<value>`, as `sysctl -w` takes it.
    pub fn arg(&self) -> String {
        format!("{}={}", self.key(), self.value())
    }
}

/// The `kern.ipc.somaxconn` setup offers.
pub const SOMAXCONN: u32 = 1024;

impl SysctlFix {
    /// The raise of `key` to `v`; `None` for a key setup does not raise.
    pub fn of(key: &str, v: u32) -> Option<SysctlFix> {
        Some(match key {
            "kern.ipc.somaxconn" => SysctlFix::Somaxconn(v),
            "kern.maxproc" => SysctlFix::Maxproc(v),
            "kern.maxprocperuid" => SysctlFix::Maxprocperuid(v),
            _ => return None,
        })
    }

    /// Boot order: `kern.maxproc` before the `kern.maxprocperuid` it bounds.
    fn order(&self) -> u8 {
        match self {
            SysctlFix::Somaxconn(_) => 0,
            SysctlFix::Maxproc(_) => 1,
            SysctlFix::Maxprocperuid(_) => 2,
        }
    }
}

/// `<config dir>/<SYSCTL_RECORD>` ([`record_file`]): what setup's raises came to,
/// so a rerun asks only for what is new and the boot plist keeps every raise that took.
pub const SYSCTL_RECORD: &str = "sysctl-record.toml";

/// The record of setup's kernel limit raises.
#[derive(Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SysctlRecord {
    /// The values in the boot plist setup installed, by key.
    #[serde(default)]
    pub boot: std::collections::BTreeMap<String, u32>,
    /// Raises the kernel refused, by key: not offered again while the key is at `cap`.
    #[serde(default)]
    pub refused: std::collections::BTreeMap<String, SysctlRefusal>,
    /// Raises that took while their boot plist could not be installed, by key: offered again
    /// at the same value (to keep), never raised from.
    #[serde(default)]
    pub live: std::collections::BTreeMap<String, u32>,
}

/// A raise the kernel refused.
#[derive(Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SysctlRefusal {
    /// The last value tried.
    pub tried: u32,
    /// The value the kernel kept (its cap, until the boot-time value changes).
    pub cap: u32,
}

impl SysctlRecord {
    /// The record at `file` (none, or unreadable: empty, so everything is offered; an
    /// unparsable one is set aside with `set_aside`).
    pub fn load(file: &Path, set_aside: bool) -> SysctlRecord {
        crate::cargo_config::load_or_set_aside(file, set_aside).unwrap_or_default()
    }

    fn save(&self, file: &Path) -> Result<(), String> {
        let name = file
            .file_name()
            .map_or_else(|| SYSCTL_RECORD.into(), |n| n.to_string_lossy());
        let tmp = file.with_file_name(format!(".{name}.{}", std::process::id()));
        let text = toml::to_string(self).map_err(|e| e.to_string())?;
        file.parent()
            .map_or(Ok(()), std::fs::create_dir_all)
            .and_then(|()| std::fs::write(&tmp, text))
            .and_then(|()| std::fs::rename(&tmp, file))
            .map_err(|e| format!("{}: {e}", file.display()))
    }

    /// Whether the kernel refused a raise of `key` while it was at `now`.
    fn refused_at(&self, key: &str, now: u32) -> bool {
        self.refused.get(key).is_some_and(|r| r.cap == now)
    }

    /// The boot values with `took` merged in (a later raise of a key wins), in boot order.
    pub fn merged(&self, took: &[SysctlFix]) -> Vec<SysctlFix> {
        let mut all: Vec<SysctlFix> = self
            .boot
            .iter()
            .filter_map(|(k, v)| SysctlFix::of(k, *v))
            .filter(|f| !took.iter().any(|t| t.key() == f.key()))
            .chain(took.iter().copied())
            .collect();
        all.sort_by_key(SysctlFix::order);
        all
    }
}

/// The raises for `f`: `somaxconn` to [`SOMAXCONN`] if below; `maxproc` to twice its value
/// (setup retries lower if the kernel refuses: [`maxproc_retry`]); `maxprocperuid` to 90% of
/// that `maxproc` (of the current one if `maxproc` is not raised), if higher than now. Per
/// `rec`: `maxproc` is not doubled again once setup raised it, and a key the kernel refused is
/// not offered while it is still at the value the kernel kept.
pub fn sysctl_plan(f: &SysctlFacts, rec: &SysctlRecord) -> Vec<SysctlFix> {
    let mut v = Vec::new();
    if f.somaxconn < SOMAXCONN && !rec.refused_at("kern.ipc.somaxconn", f.somaxconn) {
        v.push(SysctlFix::Somaxconn(SOMAXCONN));
    }
    let raised = rec
        .boot
        .get("kern.maxproc")
        .is_some_and(|&b| f.maxproc >= b);
    // Raised by setup since the last boot, but not kept across reboots: offered
    // again as it is, never doubled from.
    let live = !raised
        && rec
            .live
            .get("kern.maxproc")
            .is_some_and(|&l| f.maxproc >= l);
    let mut base = f.maxproc;
    let maxproc = f.maxproc.saturating_mul(2);
    if live {
        v.push(SysctlFix::Maxproc(f.maxproc));
    } else if maxproc > f.maxproc && !raised && !rec.refused_at("kern.maxproc", f.maxproc) {
        v.push(SysctlFix::Maxproc(maxproc));
        base = maxproc;
    }
    let per_uid = per_uid_share(base);
    if per_uid > f.maxprocperuid && !rec.refused_at("kern.maxprocperuid", f.maxprocperuid) {
        v.push(SysctlFix::Maxprocperuid(per_uid));
    }
    v
}

/// 90% of `maxproc`: the per-user share of a raised `kern.maxproc`.
pub fn per_uid_share(maxproc: u32) -> u32 {
    (u64::from(maxproc) * 9 / 10) as u32
}

/// The `kern.maxproc` setup tries when the kernel refused twice `current`: `current` + 25%.
pub fn maxproc_retry(current: u32) -> u32 {
    current.saturating_add(current / 4)
}

/// `/Library/LaunchDaemons/dev.mmrc.sysctl.plist` for `fixes`: at every boot
/// (`RunAtLoad`), `/usr/sbin/sysctl -w <key>=<value>...` in the order given.
pub fn sysctl_plist(fixes: &[SysctlFix]) -> String {
    let mut args = String::new();
    for a in ["/usr/sbin/sysctl".to_string(), "-w".to_string()]
        .into_iter()
        .chain(fixes.iter().map(SysctlFix::arg))
    {
        args.push_str(&format!("        <string>{a}</string>\n"));
    }
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{label}</string>
    <key>ProgramArguments</key>
    <array>
{args}    </array>
    <key>RunAtLoad</key>
    <true/>
</dict>
</plist>
"#,
        label = crate::service::SYSCTL_LABEL,
    )
}

/// How installing the boot-time kernel limits failed.
enum BootPlist {
    /// Not in place: nothing runs at boot.
    NotInstalled(String),
    /// Installed, but loading it now failed: it runs at the next boot.
    NotLoaded(String),
}

impl Setup {
    /// The optional sysctl offer (macOS): read the three limits, offer
    /// [`sysctl_plan`] (nothing already raised or refused: [`SysctlRecord`]), and on yes raise them
    /// with sudo, now and at every boot. Never required: declined or failed, setup goes on and
    /// prints the commands.
    pub(super) fn kernel_limits(&mut self) {
        let (Some(sysctl), Some(sudo)) = (sysctl_program(), sudo_program()) else {
            self.line(LOCAL, "kernel limits: not checked (no sysctl)");
            return;
        };
        let facts = match read_sysctl_facts(&sysctl) {
            Ok(f) => f,
            Err(e) => {
                self.line(LOCAL, &format!("kernel limits: cannot read them: {e}"));
                return;
            }
        };
        let rec = record_file(SYSCTL_RECORD);
        let plan = sysctl_plan(&facts, &SysctlRecord::load(&rec, !self.args.dry_run));
        if plan.is_empty() {
            self.line(
                LOCAL,
                &format!(
                    "kernel limits: kern.ipc.somaxconn={} kern.maxproc={} \
                     kern.maxprocperuid={}",
                    facts.somaxconn, facts.maxproc, facts.maxprocperuid
                ),
            );
            return;
        }
        let list: Vec<String> = plan.iter().map(SysctlFix::arg).collect();
        let q = format!(
            "raise kernel limits with sudo, now and at every boot ({})? {} (now \
             kern.ipc.somaxconn={} kern.maxproc={} kern.maxprocperuid={}; optional: mmrc \
             works without)",
            crate::service::SYSCTL_PLIST,
            list.join(" "),
            facts.somaxconn,
            facts.maxproc,
            facts.maxprocperuid
        );
        match self.go(LOCAL, &q) {
            Go::Run => self.raise_limits(&sysctl, &sudo, &facts, &plan),
            Go::Declined => self.not_raised(&plan, "optional"),
            Go::Planned => {}
        }
    }

    /// The commands of `plan`, to run by hand, and that nothing was raised (`why`).
    fn not_raised(&mut self, plan: &[SysctlFix], why: &str) {
        println!("  [{LOCAL}] to raise them yourself:");
        for f in plan {
            println!("    sudo /usr/sbin/sysctl -w {}", f.arg());
        }
        self.line(LOCAL, &format!("kernel limits: not raised ({why})"));
    }

    /// Raise `plan` with `sudo`: each value with `sysctl -w`, read back; a refused
    /// `kern.maxproc` is retried once at [`maxproc_retry`]; `kern.maxprocperuid` follows the
    /// `kern.maxproc` that took. Then what took, with every earlier raise, goes into the boot
    /// plist, loaded into the system domain. (The values first: a plist naming a value the
    /// kernel refuses would fail at every boot.) What the kernel refused is recorded with the
    /// value it kept, and not offered again until that value changes.
    fn raise_limits(
        &mut self,
        sysctl: &Path,
        sudo: &Path,
        facts: &SysctlFacts,
        plan: &[SysctlFix],
    ) {
        let rec_file = record_file(SYSCTL_RECORD);
        let mut rec = SysctlRecord::load(&rec_file, true);
        let mut took: Vec<SysctlFix> = Vec::new();
        let mut refused: Vec<String> = Vec::new();
        let mut kernel_refused: Vec<(SysctlFix, u32)> = Vec::new();
        // sudo itself refused (not an administrator, no password): asked once, not per limit.
        let mut denied = false;
        let mut set = |fix: SysctlFix, took: &mut Vec<SysctlFix>| -> bool {
            if denied {
                return false;
            }
            let r = sudo_sysctl(sudo, sysctl, fix);
            if let Some(e) = &r.err {
                println!("  [{LOCAL}] {e}");
            }
            let ok = r.now == Some(fix.value());
            denied = !ok && r.err.is_some() && !r.by_kernel;
            if ok {
                took.push(fix);
            } else {
                refused.push(fix.arg());
                if let (true, Some(now)) = (r.by_kernel, r.now) {
                    kernel_refused.push((fix, now));
                }
            }
            ok
        };
        let mut maxproc = facts.maxproc;
        for fix in plan {
            match *fix {
                SysctlFix::Somaxconn(_) => {
                    set(*fix, &mut took);
                }
                SysctlFix::Maxproc(_) => {
                    if set(*fix, &mut took) {
                        maxproc = fix.value();
                    } else {
                        let retry = maxproc_retry(facts.maxproc);
                        if retry > facts.maxproc && set(SysctlFix::Maxproc(retry), &mut took) {
                            maxproc = retry;
                        }
                    }
                }
                SysctlFix::Maxprocperuid(_) => {
                    let v = per_uid_share(maxproc);
                    if v > facts.maxprocperuid {
                        set(SysctlFix::Maxprocperuid(v), &mut took);
                    }
                }
            }
        }
        if denied && took.is_empty() {
            return self.not_raised(plan, "sudo refused; optional: mmrc works without");
        }
        for f in &took {
            rec.refused.remove(f.key());
        }
        for (f, cap) in kernel_refused {
            if took.iter().any(|t| t.key() == f.key()) {
                continue; // The +25% retry took after the 2x was refused.
            }
            // The last refusal of a key stands (the +25% retry after the 2x).
            rec.refused.insert(
                f.key().to_string(),
                SysctlRefusal {
                    tried: f.value(),
                    cap,
                },
            );
        }
        let mut installed = Ok(());
        if !took.is_empty() {
            let boot = rec.merged(&took);
            installed = self.install_sysctl_plist(sudo, &boot);
            // In /Library/LaunchDaemons, the plist runs at every boot, loaded now or not.
            //
            if installed.as_ref().is_ok() || matches!(installed, Err(BootPlist::NotLoaded(_))) {
                rec.boot = boot
                    .iter()
                    .map(|f| (f.key().to_string(), f.value()))
                    .collect();
                rec.live.clear();
            } else {
                for f in &took {
                    rec.live.insert(f.key().to_string(), f.value());
                }
            }
        }
        if let Err(e) = rec.save(&rec_file) {
            println!("  [{LOCAL}] recording the kernel limits: {e}");
        }
        let now = read_sysctl_facts(sysctl).map_or_else(
            |e| format!("cannot read them back: {e}"),
            |f| {
                format!(
                    "kern.ipc.somaxconn={} kern.maxproc={} kern.maxprocperuid={}",
                    f.somaxconn, f.maxproc, f.maxprocperuid
                )
            },
        );
        let mut line = format!("kernel limits: {now}");
        if !refused.is_empty() {
            line.push_str(&format!(" (refused: {})", refused.join(" ")));
        }
        match installed {
            Ok(()) => {}
            Err(BootPlist::NotInstalled(e)) => {
                println!("  [{LOCAL}] {e}");
                line.push_str(" (not kept across reboots: the boot plist failed, see above)");
            }
            Err(BootPlist::NotLoaded(e)) => {
                println!("  [{LOCAL}] {e}");
                line.push_str(&format!(
                    " (kept across reboots: {} is installed and runs at the next boot; loading \
                     it now failed, see above)",
                    crate::service::SYSCTL_PLIST
                ));
            }
        }
        println!("  [{LOCAL}] {line}");
        self.line(LOCAL, &line);
    }

    /// The boot plist for `fixes`: written in the state dir, installed root-owned with sudo, and
    /// loaded into the system domain.
    fn install_sysctl_plist(&mut self, sudo: &Path, fixes: &[SysctlFix]) -> Result<(), BootPlist> {
        let plist = crate::service::SYSCTL_PLIST;
        config::create_state_dir(&self.paths.dir)
            .map_err(|e| BootPlist::NotInstalled(e.to_string()))?;
        let tmp = self
            .paths
            .dir
            .join(format!(".sysctl.plist.{}", std::process::id()));
        std::fs::write(&tmp, sysctl_plist(fixes))
            .map_err(|e| BootPlist::NotInstalled(format!("writing {}: {e}", tmp.display())))?;
        let tmp_s = tmp.display().to_string();
        let res = run_sudo(
            sudo,
            &[
                "/usr/bin/install",
                "-m",
                "644",
                "-o",
                "root",
                "-g",
                "wheel",
                &tmp_s,
                plist,
            ],
        )
        .map_err(BootPlist::NotInstalled)
        .and_then(|()| {
            // A reload: the earlier job, if any, goes first (fails harmlessly if none).
            let _ = run_sudo(
                sudo,
                &[
                    "/bin/launchctl",
                    "bootout",
                    &format!("system/{}", crate::service::SYSCTL_LABEL),
                ],
            );
            run_sudo(sudo, &["/bin/launchctl", "bootstrap", "system", plist])
                .map_err(BootPlist::NotLoaded)
        });
        let _ = std::fs::remove_file(&tmp);
        res
    }
}

/// `sysctl`: `/usr/sbin/sysctl`. Test builds run only the fake `MMRC_TEST_SYSCTL` names, so
/// a test never reads or raises the machine's own limits (unset: none).
pub(crate) fn sysctl_program() -> Option<PathBuf> {
    #[cfg(feature = "test-hooks")]
    let p = std::env::var_os("MMRC_TEST_SYSCTL")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    #[cfg(not(feature = "test-hooks"))]
    let p = Some(PathBuf::from("/usr/sbin/sysctl"));
    p
}

/// `sudo`: `/usr/bin/sudo`; in test builds only the fake `MMRC_TEST_SUDO` names (unset:
/// none): a test never runs the real sudo.
pub(crate) fn sudo_program() -> Option<PathBuf> {
    #[cfg(feature = "test-hooks")]
    let p = std::env::var_os("MMRC_TEST_SUDO")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    #[cfg(not(feature = "test-hooks"))]
    let p = Some(PathBuf::from("/usr/bin/sudo"));
    p
}

/// `sysctl -n <keys>`, one value each.
pub(crate) fn read_sysctl(sysctl: &Path, keys: &[&str]) -> Result<Vec<u32>, String> {
    let spec = spawn::Spec {
        program: sysctl.to_path_buf(),
        args: std::iter::once("-n")
            .chain(keys.iter().copied())
            .map(OsString::from)
            .collect(),
        env: std::env::vars_os().collect(),
        cwd: None,
    };
    let out = spawn::output(&spec).map_err(|e| format!("{}: {e}", sysctl.display()))?;
    let text = String::from_utf8_lossy(&out.stdout);
    let vals: Vec<u32> = text.lines().filter_map(|l| l.trim().parse().ok()).collect();
    if !out.status.success() || vals.len() != keys.len() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(format!(
            "sysctl -n {}: {}",
            keys.join(" "),
            err.lines().last().unwrap_or("no value")
        ));
    }
    Ok(vals)
}

fn read_sysctl_facts(sysctl: &Path) -> Result<SysctlFacts, String> {
    let v = read_sysctl(
        sysctl,
        &["kern.ipc.somaxconn", "kern.maxproc", "kern.maxprocperuid"],
    )?;
    Ok(SysctlFacts {
        somaxconn: v[0],
        maxproc: v[1],
        maxprocperuid: v[2],
    })
}

/// `sudo <args>` (its password prompt goes to the terminal). `Err`: what failed, and the last
/// line of its stderr.
fn sudo_run(sudo: &Path, args: &[&str]) -> Result<(), (String, String)> {
    let spec = spawn::Spec {
        program: sudo.to_path_buf(),
        args: args.iter().map(OsString::from).collect(),
        env: std::env::vars_os().collect(),
        cwd: None,
    };
    let out = spawn::output(&spec).map_err(|e| (format!("sudo: {e}"), format!("sudo: {e}")))?;
    if out.status.success() {
        return Ok(());
    }
    let err = String::from_utf8_lossy(&out.stderr);
    let last = err.lines().last().unwrap_or("").trim();
    Err((
        format!("sudo {} failed ({}): {last}", args.join(" "), out.status),
        last.to_string(),
    ))
}

/// [`sudo_run`], with only what failed.
pub(crate) fn run_sudo(sudo: &Path, args: &[&str]) -> Result<(), String> {
    sudo_run(sudo, args).map_err(|(e, _)| e)
}

/// What `sudo sysctl -w` of one raise came to.
struct SysctlSet {
    /// The value read back after it.
    now: Option<u32>,
    /// Not taken because of the kernel: sudo ran it and the value read back differs, or
    /// `sysctl` itself said why (`sysctl: ...`). Anything else is sudo's (not in sudoers, no
    /// password): not recorded, asked again next run.
    by_kernel: bool,
    /// What failed, if anything did.
    err: Option<String>,
}

/// `sudo /usr/sbin/sysctl -w <fix>`, then the value read back.
fn sudo_sysctl(sudo: &Path, sysctl: &Path, fix: SysctlFix) -> SysctlSet {
    let arg = fix.arg();
    let ran = sudo_run(sudo, &["/usr/sbin/sysctl", "-w", &arg]);
    let by_sysctl = match &ran {
        Ok(()) => true,
        Err((_, last)) => last.starts_with("sysctl:"),
    };
    let err = ran.err().map(|(e, _)| e);
    match read_sysctl(sysctl, &[fix.key()]) {
        Ok(v) => SysctlSet {
            now: Some(v[0]),
            by_kernel: by_sysctl && v[0] != fix.value(),
            err,
        },
        Err(e) => SysctlSet {
            now: None,
            by_kernel: false,
            err: Some(err.unwrap_or(e)),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sysctl_plan_raises() {
        let f = SysctlFacts {
            somaxconn: 128,
            maxproc: 16000,
            maxprocperuid: 10666,
        };
        let none = SysctlRecord::default();
        assert_eq!(
            sysctl_plan(&f, &none),
            [
                SysctlFix::Somaxconn(1024),
                SysctlFix::Maxproc(32000),
                SysctlFix::Maxprocperuid(28800)
            ]
        );
        // Maxproc refused at 16000 (both raises): not offered while the kernel keeps
        // 16000, and maxprocperuid follows the 16000; offered again once it changes.
        let mut rec = SysctlRecord::default();
        rec.refused.insert(
            "kern.maxproc".into(),
            SysctlRefusal {
                tried: 20000,
                cap: 16000,
            },
        );
        assert_eq!(
            sysctl_plan(&f, &rec),
            [SysctlFix::Somaxconn(1024), SysctlFix::Maxprocperuid(14400)]
        );
        let later = SysctlFacts {
            somaxconn: 1024,
            maxproc: 16000,
            maxprocperuid: 14400,
        };
        assert_eq!(sysctl_plan(&later, &rec), []);
        let new_os = SysctlFacts {
            maxproc: 18000,
            ..later
        };
        assert_eq!(
            sysctl_plan(&new_os, &rec),
            [SysctlFix::Maxproc(36000), SysctlFix::Maxprocperuid(32400)]
        );
        // Raised once (in the boot plist): never doubled again.
        let mut rec = SysctlRecord::default();
        rec.boot.insert("kern.maxproc".into(), 32000);
        let raised = SysctlFacts {
            somaxconn: 1024,
            maxproc: 32000,
            maxprocperuid: 28800,
        };
        assert_eq!(sysctl_plan(&raised, &rec), []);
        // Raised now but its boot plist failed: offered again at the value that
        // took (to keep), not doubled to 64000; after a reboot (back to 16000), doubled.
        let mut rec = SysctlRecord::default();
        rec.live.insert("kern.maxproc".into(), 32000);
        assert_eq!(sysctl_plan(&raised, &rec), [SysctlFix::Maxproc(32000)]);
        let rebooted = SysctlFacts {
            maxproc: 16000,
            ..raised
        };
        assert_eq!(
            sysctl_plan(&rebooted, &rec),
            [SysctlFix::Maxproc(32000)],
            "the default doubled again"
        );
        // somaxconn already raised; maxprocperuid already above 90% of the new maxproc.
        let f = SysctlFacts {
            somaxconn: 2048,
            maxproc: 1000,
            maxprocperuid: 1900,
        };
        assert_eq!(sysctl_plan(&f, &none), [SysctlFix::Maxproc(2000)]);
        assert_eq!(maxproc_retry(16000), 20000);
        assert_eq!(per_uid_share(20000), 18000);
        assert_eq!(SysctlFix::Maxproc(7).arg(), "kern.maxproc=7");
    }

    #[test]
    fn sysctl_plist_runs_sysctl_at_load() {
        let fixes = [
            SysctlFix::Somaxconn(1024),
            SysctlFix::Maxproc(20000),
            SysctlFix::Maxprocperuid(18000),
        ];
        let text = sysctl_plist(&fixes);
        let job = crate::service::parse_plist(&text);
        assert_eq!(job.label, crate::service::SYSCTL_LABEL);
        assert_eq!(
            job.program,
            [
                "/usr/sbin/sysctl",
                "-w",
                "kern.ipc.somaxconn=1024",
                "kern.maxproc=20000",
                "kern.maxprocperuid=18000"
            ]
        );
        assert!(text.contains("<key>RunAtLoad</key>\n    <true/>"), "{text}");
        assert!(!text.contains("KeepAlive"), "{text}");
        // The boot plist keeps earlier raises; a later one of a key wins; boot order.
        let mut rec = SysctlRecord::default();
        rec.boot.insert("kern.maxprocperuid".into(), 18000);
        rec.boot.insert("kern.maxproc".into(), 20000);
        assert_eq!(
            rec.merged(&[SysctlFix::Somaxconn(1024), SysctlFix::Maxproc(24000)]),
            [
                SysctlFix::Somaxconn(1024),
                SysctlFix::Maxproc(24000),
                SysctlFix::Maxprocperuid(18000)
            ]
        );
        let td = tempfile::tempdir().unwrap();
        let f = td.path().join("conf").join(SYSCTL_RECORD);
        assert_eq!(SysctlRecord::load(&f, true), SysctlRecord::default());
        rec.save(&f).unwrap();
        assert_eq!(SysctlRecord::load(&f, true), rec);
        let moved = f;
        // Unparsable: set aside and empty; on a dry run only empty.
        std::fs::write(&moved, "[[[").unwrap();
        assert_eq!(SysctlRecord::load(&moved, false), SysctlRecord::default());
        assert!(moved.exists());
        assert_eq!(SysctlRecord::load(&moved, true), SysctlRecord::default());
        assert!(!moved.exists());
    }
}
