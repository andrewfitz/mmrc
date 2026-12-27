//! `mmrc uninstall [--yes] [--ask-each] [--dry-run] [--purge]`: undo what
//! `mmrc setup` did on this machine: the plan is shown, then asked about once.
//!
//! 1. The cargo config: setup's keys taken out, the values before put back from setup's record
//!    (sccache comes back); the file exactly as it was if nobody edited it since.
//! 2. The service, and the on-demand daemon's launchd job; the menu bar item's login job
//!    (macOS).
//! 3. The boot-time kernel limits (`/Library/LaunchDaemons/dev.mmrc.sysctl.plist`, sudo).
//! 4. The cargo shim: its PATH block in the login profile and `~/.mmrc/bin/cargo`; then
//!    `~/.mmrc/bin/mmrc-rustdoc`, once the cargo config no longer names it.
//! 5. Setup's pointer in the agents' instruction files, when exactly setup's. Setup's PATH line
//!    (rustup's rustc first) is listed as an optional removal, by hand.
//! 6. With `--purge` only: the state dir (the store, pools, logs) and the other store roots.
//!
//! A file setup added lines to is put back as setup's record says it was
//! ([`crate::setup::changes`]). What is left (rustup's and Homebrew's steps, the config file,
//! the backups) is named at the end. Peers are left alone. Run again, it asks nothing: there is
//! nothing left to undo.

use crate::cargo_config as cc;
use crate::config::{self, Config, Paths};
use crate::setup::changes::Changes;
use crate::store;
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};

/// `mmrc uninstall`.
#[derive(clap::Parser, Clone, Debug, Default, PartialEq, Eq)]
#[command(
    name = "mmrc uninstall",
    about = "Undo mmrc setup on this machine (shows the plan and asks first)",
    after_help = "Takes out setup's keys in $CARGO_HOME/config.toml, the cargo shim and its \
                  PATH block, the service, the menu bar item or tray icon's start at login, \
                  the boot-time kernel limits (macOS), the firewall rules (Windows), and the \
                  pointer in coding agents' instruction files. Peers are left alone."
)]
pub struct Args {
    /// Undo everything without asking.
    #[arg(short = 'y', long)]
    pub yes: bool,
    /// Ask before each change instead of once.
    #[arg(long, conflicts_with_all = ["yes", "dry_run"])]
    pub ask_each: bool,
    /// Print what would be undone and change nothing.
    #[arg(long)]
    pub dry_run: bool,
    /// Also delete the state dir (the cache, pools, logs) and the other store roots.
    #[arg(long)]
    pub purge: bool,
}

/// `mmrc uninstall <args>`: exit 0 when nothing of setup's is left that was asked about
/// (or a dry run), 1 when something was declined or failed.
pub fn main(args: &[String]) -> i32 {
    use clap::Parser;
    let mut args = match Args::try_parse_from(
        std::iter::once("mmrc uninstall".to_string()).chain(args.iter().cloned()),
    ) {
        Ok(a) => a,
        Err(e) => {
            let _ = e.print();
            return if e.use_stderr() { 2 } else { 0 };
        }
    };
    if let Some(why) = crate::setup::under_sudo() {
        eprintln!("mmrc uninstall: {why}");
        return 1;
    }
    let mut input: Box<dyn BufRead> = Box::new(io::BufReader::new(io::stdin()));
    // The default, as setup's: plan quietly, show the plan, ask once, then undo it all.
    if !args.yes && !args.dry_run && !args.ask_each {
        let plan = Args {
            dry_run: true,
            ..args.clone()
        };
        let mut u = Uninstall::new(plan, Box::new(io::empty()));
        u.planning = true;
        u.run();
        let would: Vec<String> = (u.summary.iter())
            .filter_map(|l| match l.strip_prefix("would: ") {
                Some(w) => Some(w.to_string()),
                None => l
                    .contains(": would ")
                    .then(|| l.replacen(": would ", ": ", 1)),
            })
            .collect();
        if would.is_empty() {
            // What can't be read, if anything, is in the summary of the run below.
            if !u.failed {
                println!("mmrc uninstall: nothing of mmrc's to undo");
            }
        } else {
            println!("mmrc uninstall will:");
            for l in would {
                println!("  {l}");
            }
            print!("Go ahead? [Y/n] ");
            let _ = io::stdout().flush();
            let mut line = String::new();
            let go = match input.read_line(&mut line) {
                Ok(0) | Err(_) => false,
                Ok(_) => matches!(line.trim().to_ascii_lowercase().as_str(), "" | "y" | "yes"),
            };
            if !go {
                println!("mmrc uninstall: nothing changed");
                return 1;
            }
        }
        args.yes = true;
    }
    let mut u = Uninstall::new(args, input);
    u.run();
    println!("\nmmrc uninstall summary:");
    for l in &u.summary {
        println!("  {l}");
    }
    if u.failed { 1 } else { 0 }
}

/// What to do with one item.
enum Go {
    Run,
    Declined,
    /// `--dry-run`: shown, not done.
    Planned,
}

struct Uninstall {
    args: Args,
    paths: Paths,
    input: Box<dyn BufRead>,
    /// Something was declined or failed: exit 1.
    failed: bool,
    summary: Vec<String>,
    /// Setup's record of the files it added lines to and the steps it ran.
    changes: Changes,
    /// The plan before the one question ([`main`]): nothing is printed.
    planning: bool,
}

impl Uninstall {
    fn new(args: Args, input: Box<dyn BufRead>) -> Uninstall {
        Uninstall {
            paths: config::paths(),
            input,
            failed: false,
            summary: Vec::new(),
            changes: Changes::load(!args.dry_run),
            planning: false,
            args,
        }
    }

    fn run(&mut self) {
        if self.args.dry_run && !self.planning {
            println!("mmrc uninstall --dry-run: planning only. Nothing is changed");
        }
        self.cargo_config();
        self.service();
        self.linger();
        self.menubar();
        if cfg!(target_os = "macos") {
            self.kernel_limits();
        }
        self.path_block();
        self.firewall();
        let home = crate::fsutil::home_dir();
        self.agent_pointer(&home);
        self.path_line(&home);
        self.state();
        // A cargo build already running still runs the wrapper, which may ask for
        // a daemon on demand (and make the state dir again).
        if self.summary.iter().any(|l| {
            l == "service: removed" || l.starts_with("state: ") && l != "state: nothing to delete"
        }) {
            self.line(
                "note: cargo builds started before this still run mmrc until they end, and \
                 may start its daemon (and make its state dir) again: run mmrc uninstall \
                 again once they are done",
            );
        }
        self.what_stays(&home);
    }

    /// Systemd's lingering, if setup turned it on: turned off again.
    fn linger(&mut self) {
        if !self.changes.linger {
            return;
        }
        match self.go("turn off lingering, which let the daemon run while you are logged out?") {
            Go::Run => match crate::service::set_linger(false) {
                Ok(()) => {
                    self.changes.linger = false;
                    Changes::note(|c| c.linger = false);
                    self.line("lingering: turned off");
                }
                Err(e) => self.failed(&format!("lingering: {e:#}")),
            },
            Go::Declined => self.kept("lingering"),
            Go::Planned => {}
        }
    }

    /// Names what an uninstall leaves: the steps setup and `mmrc install` ran (other work may
    /// need them now), the config file and the backups. Once nothing of setup's is left to
    /// undo, its record and its empty dirs go (not on a dry run).
    fn what_stays(&mut self, home: &Path) {
        let steps: Vec<String> = (self.changes.steps())
            .map(|s| format!("left: {}, which mmrc ran. To undo it: {}", s.did, s.undo))
            .collect();
        for s in steps {
            self.line(&s);
        }
        let config = self.paths.config_file.clone();
        if config.exists() {
            self.line(&format!(
                "left: {} (mmrc's settings): delete it yourself",
                config.display()
            ));
        }
        let mut edited = vec![cc::config_path(&cc::cargo_home(&|k| std::env::var_os(k)))];
        edited.extend(crate::activation::block_files(home));
        edited.extend(crate::setup::agent_instruction_files(home));
        let mut backups: Vec<PathBuf> = edited.iter().flat_map(|f| backups_of(f)).collect();
        backups.sort();
        backups.dedup();
        if !backups.is_empty() {
            let names: String = (backups.iter())
                .map(|b| format!("\n    {}", b.display()))
                .collect();
            self.line(&format!(
                "left: the backups made before each change. Delete them once all is well:{names}"
            ));
        }
        if self.failed || self.args.dry_run {
            return;
        }
        Changes::forget();
        // Each only if empty: what else is there is not this command's.
        let bin = crate::activation::bin_dir();
        let _ = std::fs::remove_dir(&bin);
        let _ = std::fs::remove_dir(crate::setup::records_dir());
        if let Some(dir) = bin.parent() {
            let _ = std::fs::remove_dir(dir);
        }
    }

    /// `path`, which setup's lines were just taken out of, as setup's record says it was: gone
    /// if setup created it and nothing else is in it, and with no newline setup put before its
    /// lines (`last`: they were the end of the file, so that newline is now).
    fn as_it_was(&mut self, path: &Path, last: bool) -> io::Result<()> {
        let Some(was) = self.changes.was(path) else {
            return Ok(());
        };
        let Ok(text) = std::fs::read_to_string(path) else {
            return Ok(()); // Removed with the lines.
        };
        if was.created && text.is_empty() {
            return std::fs::remove_file(path);
        }
        match text.strip_suffix(was.joined.as_str()) {
            Some(rest) if last && !was.joined.is_empty() => cc::replace(path, rest),
            _ => Ok(()),
        }
    }

    /// Setup's pointer in the agents' instruction files: taken out when the lines are
    /// exactly setup's, written behind any symlink (a dotfiles checkout); an edited pointer is
    /// the user's, named and left.
    fn agent_pointer(&mut self, home: &Path) {
        let mut any = false;
        for md in crate::setup::agent_instruction_files(home) {
            let Ok(text) = std::fs::read_to_string(&md) else {
                continue;
            };
            let joined = self.changes.was(&md).map(|w| w.joined.clone());
            let Some(rest) = crate::setup::without_agent_pointer(&text, joined.as_deref()) else {
                if text.contains(crate::setup::AGENT_POINTER_MARK) {
                    any = true;
                    self.line(&format!(
                        "agent instructions: {} mentions mmrc in lines setup did not write \
                         as they are now: left for you to edit",
                        md.display()
                    ));
                }
                continue;
            };
            any = true;
            let shown = md.display().to_string();
            let q = format!(
                "remove the mmrc lines setup added to {shown} (agents would be told builds \
                 go through mmrc)?"
            );
            match self.go(&q) {
                Go::Run => match cc::replace(&md, &rest) {
                    Ok(()) => self.line(&format!("agent instructions: removed from {shown}")),
                    Err(e) => self.failed(&format!("agent instructions: {shown}: {e}")),
                },
                Go::Declined => self.kept(&format!("agent instructions: {shown}")),
                Go::Planned => {}
            }
        }
        if !any {
            self.line("agent instructions: nothing of mmrc's");
        }
    }

    /// Setup's marked PATH line (rustup's proxies before Homebrew's rustc): listed as an
    /// optional removal, never taken out or asked. It is about which rustc new shells find, not
    /// about mmrc, and taking it out can leave them with another rustc or none.
    fn path_line(&mut self, home: &Path) {
        for f in crate::activation::block_files(home) {
            let Some((_, lines)) = std::fs::read_to_string(&f)
                .ok()
                .and_then(|t| crate::setup::without_path_lines(&t))
            else {
                continue;
            };
            self.line(&format!(
                "left (optional): setup's PATH line in {} puts rustup's rustc first. Remove it by \
                 hand if you want another rustc in new shells: {}",
                f.display(),
                lines.join(", ")
            ));
        }
    }

    /// The cargo config files setup wrote ([`cc::plan_undo`]).
    fn cargo_config(&mut self) {
        let record = crate::setup::record_file(cc::RECORD_FILE);
        let home = cc::cargo_home(&|k| std::env::var_os(k));
        let undos = match cc::plan_undo(&record, &home, !self.args.dry_run) {
            Ok(u) => u,
            Err(e) => return self.failed(&format!("cargo config: {e}")),
        };
        if undos.is_empty() {
            self.line("cargo config: nothing of mmrc's");
        }
        for u in undos {
            let shown = u.path.display().to_string();
            for k in &u.kept {
                if !self.planning {
                    println!("  {shown}: {k} was changed since mmrc setup: left as it is");
                }
            }
            let q = match &u.change {
                cc::UndoChange::Exact(None) => {
                    format!("remove {shown} (mmrc setup created it)?")
                }
                cc::UndoChange::Exact(Some(_)) => format!(
                    "put {shown} back as it was before mmrc setup?\n  {}",
                    u.lines.join("\n  ")
                ),
                cc::UndoChange::Keys(_) => format!(
                    "take mmrc's settings out of {shown}?\n  {}",
                    u.lines.join("\n  ")
                ),
            };
            match self.go(&q) {
                Go::Run => match cc::undo(&u, &record) {
                    Ok(backup) => {
                        let b =
                            backup.map_or(String::new(), |b| format!(" (backup {})", b.display()));
                        self.line(&format!("cargo config: restored {shown}{b}"));
                    }
                    Err(e) => self.failed(&format!("cargo config: {shown}: {e}")),
                },
                Go::Declined => self.kept(&format!("cargo config: {shown}")),
                Go::Planned => {}
            }
        }
    }

    /// The service, the on-demand daemon's job, and a daemon still running without either (on
    /// Linux the on-demand daemon is a transient systemd unit, with no file to find).
    fn service(&mut self) {
        let service = crate::service::installed() || crate::service::left_registered();
        let plist = crate::service::ondemand_definition(&self.paths);
        let ondemand = plist.exists();
        let dir = self.paths.dir.clone();
        let running = || !crate::service::daemon_lock_free(&dir);
        if !service && !ondemand && !running() {
            self.line("service: none installed");
            return;
        }
        let q = if service || ondemand {
            format!(
                "remove the mmrc service ({}) and stop its daemon?",
                if service {
                    crate::service::service_file()
                } else {
                    plist
                }
                .display()
            )
        } else {
            format!(
                "stop the mmrc daemon running on {}?",
                self.paths.socket.display()
            )
        };
        match self.go(&q) {
            Go::Run => {
                let mut ok = true;
                if service {
                    ok = crate::service::main(&["uninstall".to_string()]) == 0;
                }
                if let Err(e) = crate::service::uninstall_ondemand(&self.paths) {
                    println!("  on-demand daemon: {e:#}");
                    ok = false;
                }
                // One no service manager stops (asked for on Linux, started by hand): told to.
                if ok
                    && running()
                    && let Err(e) =
                        crate::service::stop_autostarted(&self.paths, crate::service::SETTLE)
                {
                    println!("  daemon: {e:#}");
                    ok = false;
                }
                if ok {
                    self.line("service: removed");
                } else {
                    self.failed("service: removing it failed (see above)");
                }
            }
            Go::Declined => self.kept("service"),
            Go::Planned => {}
        }
    }

    /// The menu bar item's login job (macOS): unloaded, which quits the item, and its plist
    /// removed.
    fn menubar(&mut self) {
        let file = crate::service::menubar_file();
        if !crate::service::menubar_login() {
            if cfg!(target_os = "macos") {
                self.line("menu bar: not started at login");
            } else if !self.args.dry_run {
                // Not started at login: one may still run, started by hand.
                let _ = crate::service::uninstall_menubar(&self.paths);
            }
            return;
        }
        let q = format!(
            "remove the mmrc menu bar item's login entry ({}) and quit it?",
            file.display()
        );
        match self.go(&q) {
            Go::Run => match crate::service::uninstall_menubar(&self.paths) {
                Ok(_) => self.line("menu bar: removed"),
                Err(e) => self.failed(&format!("menu bar: {e:#}")),
            },
            Go::Declined => self.kept(&format!("menu bar: {}", file.display())),
            Go::Planned => {}
        }
    }

    /// The farm port's and the daemon's firewall rules ([`crate::firewall`], Windows): removed
    /// with one administrator prompt.
    fn firewall(&mut self) {
        use crate::firewall as fw;
        match fw::rules() {
            Ok(rules) if !rules.any() => {}
            Ok(_) => {
                let names = format!("{} and {}", fw::RULE_NAME, fw::DAEMON_RULE_NAME);
                let q =
                    format!("remove firewall rules {names} (Windows asks for an administrator)?");
                match self.go(&q) {
                    Go::Run => match fw::remove() {
                        Ok(_) => self.line("firewall: rules removed"),
                        Err(e) => self.failed(&format!("firewall: {e}")),
                    },
                    Go::Declined => self.kept(&format!("firewall: rules {names}")),
                    Go::Planned => {}
                }
            }
            Err(e) => self.failed(&format!("firewall: its rules cannot be read: {e}")),
        }
    }

    /// The boot-time kernel limits setup installed (macOS, with sudo). The values raised now
    /// stay until the next restart.
    fn kernel_limits(&mut self) {
        let plist = crate::service::SYSCTL_PLIST;
        let rec = crate::setup::SysctlRecord::load(
            &crate::setup::record_file(crate::setup::SYSCTL_RECORD),
            !self.args.dry_run,
        );
        // Test builds look only at the record: a test never reads the machine's /Library.
        #[cfg(not(feature = "test-hooks"))]
        let installed = !rec.boot.is_empty() || Path::new(plist).exists();
        #[cfg(feature = "test-hooks")]
        let installed = !rec.boot.is_empty();
        if !installed {
            self.forget_sysctl();
            self.line("kernel limits: no boot-time raise installed");
            return;
        }
        let Some(sudo) = crate::setup::sudo_program() else {
            self.line("kernel limits: not checked (no sudo)");
            return;
        };
        let q = format!(
            "remove the boot-time kernel limits ({plist}) with sudo (the values raised now stay \
             until the next restart)?"
        );
        match self.go(&q) {
            Go::Run => {
                let _ = crate::setup::run_sudo(
                    &sudo,
                    &[
                        "/bin/launchctl",
                        "bootout",
                        &format!("system/{}", crate::service::SYSCTL_LABEL),
                    ],
                );
                match crate::setup::run_sudo(&sudo, &["/bin/rm", "-f", plist]) {
                    Ok(()) => {
                        self.forget_sysctl();
                        self.line(&format!("kernel limits: removed {plist}"));
                    }
                    Err(e) => self.failed(&format!("kernel limits: {e}")),
                }
            }
            Go::Declined => self.kept(&format!("kernel limits: {plist}")),
            Go::Planned => {}
        }
    }

    /// Setup's record of the kernel limits: removed with the boot plist (refusals included:
    /// a later setup offers everything again).
    fn forget_sysctl(&mut self) {
        if self.args.dry_run {
            return;
        }
        let _ = std::fs::remove_file(crate::setup::record_file(crate::setup::SYSCTL_RECORD));
    }

    /// The cargo shim: the PATH block in every login profile
    /// that has it (Windows: the dir on the user's `PATH`) and the `~/.mmrc/bin/cargo` link,
    /// one question; then the
    /// `mmrc-rustdoc` link, once no cargo config names it, and the `mmrc` link once nothing
    /// runs through it.
    fn path_block(&mut self) {
        use crate::activation as act;
        let bin = act::bin_dir();
        let home = bin
            .parent()
            .and_then(Path::parent)
            .unwrap_or(Path::new("/"))
            .to_path_buf();
        let files: Vec<PathBuf> = act::block_files(&home)
            .into_iter()
            // As bytes: one that is not UTF-8 is named, not passed over.
            .filter(|f| {
                std::fs::read(f).is_ok_and(|b| act::has_block(&String::from_utf8_lossy(&b)))
            })
            .collect();
        let shim = act::link_in(&bin, act::CARGO_LINK);
        let shim_ours = act::is_mmrc_link(&shim);
        let on_path = act::on_user_path(&bin);
        if files.is_empty() && !shim_ours && !on_path {
            self.line("plain cargo: no shim or PATH block");
        } else {
            let mut what: Vec<String> = files
                .iter()
                .map(|f| format!("the PATH block in {}", f.display()))
                .collect();
            if on_path {
                what.push(format!("{} on your user PATH", bin.display()));
            }
            if shim_ours {
                what.push(shim.display().to_string());
            }
            let q = format!("remove mmrc's cargo shim ({})?", what.join(", "));
            match self.go(&q) {
                Go::Run => {
                    for f in &files {
                        let last = std::fs::read_to_string(f)
                            .is_ok_and(|t| t.trim_end().ends_with(act::BLOCK_END));
                        match act::remove_block(f) {
                            Ok(act::Removal::Removed(b)) => {
                                self.line(&format!(
                                    "plain cargo: PATH block removed from {} (backup {})",
                                    f.display(),
                                    b.display()
                                ));
                                if let Err(e) = self.as_it_was(f, last) {
                                    self.failed(&format!("plain cargo: {}: {e}", f.display()));
                                }
                            }
                            Ok(act::Removal::NotThere) => {}
                            Ok(act::Removal::Unclosed(lines)) => {
                                let lines: String =
                                    lines.iter().map(|l| format!("\n    {l}")).collect();
                                eprintln!(
                                    "mmrc uninstall: {}: the PATH block has no end marker \
                                     ({}), so the file is left as it is. Remove these lines by \
                                     hand:{lines}",
                                    f.display(),
                                    act::BLOCK_END
                                );
                                self.kept(&format!(
                                    "plain cargo: the PATH block in {} (no end marker, remove \
                                     by hand:{lines})",
                                    f.display()
                                ));
                            }
                            Err(e) => self.failed(&format!(
                                "plain cargo: {}: {e}; take out the lines from `{}` to `{}` by \
                                 hand",
                                f.display(),
                                act::BLOCK_START,
                                act::BLOCK_END
                            )),
                        }
                    }
                    if on_path {
                        match act::take_off_user_path(&bin) {
                            Ok(_) => self.line(&format!(
                                "plain cargo: {} taken off your user PATH",
                                bin.display()
                            )),
                            Err(e) => self.failed(&format!("plain cargo: user PATH: {e}")),
                        }
                    }
                    if let Err(e) = act::remove_link(&shim) {
                        self.failed(&format!("plain cargo: {}: {e}", shim.display()));
                    }
                }
                Go::Declined => self.kept("plain cargo: the cargo shim"),
                Go::Planned => {}
            }
        }
        // `build.rustdoc` names it while the cargo config keeps mmrc's settings.
        let rustdoc = act::link_in(&bin, crate::cli::rustdoc::RUSTDOC_LINK);
        let named = cc::configured_rustdoc(&cc::cargo_home(&|k| std::env::var_os(k)))
            .is_some_and(|r| r == rustdoc);
        if !named && !self.args.dry_run && std::fs::symlink_metadata(&rustdoc).is_ok() {
            match act::remove_link(&rustdoc) {
                Ok(true) => self.line(&format!("rustdoc: removed {}", rustdoc.display())),
                Ok(false) => {}
                Err(e) => self.failed(&format!("rustdoc: {}: {e}", rustdoc.display())),
            }
        }
        // The rustc link `build.rustc` names, once the cargo config no longer names it. A real
        // binary there is not a link and is never removed.
        let rustc = crate::rustc_entry::link_path();
        let named = cc::configured_rustc(&cc::cargo_home(&|k| std::env::var_os(k)))
            .is_some_and(|r| r == rustc);
        if !named && std::fs::symlink_metadata(&rustc).is_ok() {
            if self.args.dry_run {
                self.line(&format!("rustc link: would remove {}", rustc.display()));
            } else {
                match act::remove_link(&rustc) {
                    Ok(true) => {
                        self.line(&format!("rustc link: removed {}", rustc.display()));
                        let _ = std::fs::remove_dir(rustc.parent().unwrap_or(Path::new("/")));
                    }
                    Ok(false) => {}
                    Err(e) => self.failed(&format!("rustc link: {}: {e}", rustc.display())),
                }
            }
        } else if named && self.args.dry_run {
            self.line(&format!(
                "rustc link: would remove {} with mmrc's cargo settings",
                rustc.display()
            ));
        } else if named {
            self.line(&format!(
                "rustc link: left {} (cargo's build.rustc still names it)",
                rustc.display()
            ));
        }
        // The `mmrc` command link, once neither the service nor cargo runs mmrc through it. A
        // real binary there (a peer's install) is not a link and is never removed.
        let command = act::link_in(&bin, act::MMRC_LINK);
        // On Windows a link is a hard link or a copy: the binary itself is told by its path.
        let the_binary = cfg!(windows)
            && crate::service::program()
                .and_then(std::fs::canonicalize)
                .is_ok_and(|p| std::fs::canonicalize(&command).is_ok_and(|c| c == p));
        let in_use = the_binary
            || crate::service::installed()
            || cc::configured_wrapper(&cc::cargo_home(&|k| std::env::var_os(k)))
                .is_some_and(|w| w == command);
        if !in_use && !self.args.dry_run && std::fs::symlink_metadata(&command).is_ok() {
            match act::remove_link(&command) {
                Ok(true) => self.line(&format!("mmrc command: removed {}", command.display())),
                Ok(false) => {}
                Err(e) => self.failed(&format!("mmrc command: {}: {e}", command.display())),
            }
        }
    }

    /// The state dir and the other store roots: kept unless `--purge`.
    fn state(&mut self) {
        let dir = self.paths.dir.clone();
        if !self.args.purge {
            if dir.exists() {
                self.line(&format!(
                    "kept {} (the store and state): mmrc uninstall --purge deletes it",
                    dir.display()
                ));
            }
            return;
        }
        // A dry run plans the service's removal above: the purge is planned after it.
        if crate::service::installed() && !self.args.dry_run {
            return self.failed(&format!(
                "not deleting {}: the service still runs from it",
                dir.display()
            ));
        }
        let cfg = self.config();
        let roots: Vec<PathBuf> = crate::daemon::stores::all_roots(&cfg)
            .into_iter()
            .filter(|r| !r.starts_with(&dir) && r.exists())
            .collect();
        let pools = cfg.pool_root_dir();
        if !dir.exists() && roots.is_empty() {
            self.line("state: nothing to delete");
            return;
        }
        let mut what = vec![format!("{} (mmrc's files in it)", dir.display())];
        what.extend(
            roots
                .iter()
                .map(|r| format!("{} (the store in it)", r.display())),
        );
        let q = format!(
            "delete the store, pools and state (every cached compile)?\n  {}",
            what.join("\n  ")
        );
        match self.go(&q) {
            Go::Run => {
                if let Err(e) =
                    crate::service::stop_autostarted(&self.paths, crate::service::SETTLE)
                {
                    return self.failed(&format!("state: {e:#}"));
                }
                // HOME unset still guards the password database's home.
                let home = crate::fsutil::home_dir();
                let default_dir = config::paths_with(&|k| {
                    (k != "MMRC_DIR").then(|| std::env::var_os(k)).flatten()
                })
                .dir;
                let mut ok = true;
                let mut partly = false;
                let mut report = |what: &Path, r: Result<Purged, (PathBuf, String)>| match r {
                    Ok(Purged::Removed) => println!("  deleted {}", what.display()),
                    Ok(Purged::Kept(left)) => {
                        partly = true;
                        println!(
                            "  deleted mmrc's files in {}. Kept it for what else is there: {}",
                            what.display(),
                            left.join(", ")
                        );
                    }
                    Err((at, e)) => {
                        eprintln!("mmrc uninstall: not deleting {}: {e}", at.display());
                        ok = false;
                    }
                };
                for r in &roots {
                    report(r, purge_store(r, &home, false));
                }
                report(&dir, purge_state(&dir, &home, dir == default_dir));
                // The cache key where the Keychain holds it (a key file went with the state dir).
                match crate::cachekey::delete(&dir) {
                    Ok(true) => println!("  deleted the cache key"),
                    Ok(false) => {}
                    Err(e) => {
                        eprintln!(
                            "mmrc uninstall: not deleting the cache key ({e}): delete the \
                             Keychain item \"{}\" yourself",
                            crate::cachekey::KEYCHAIN_SERVICE
                        );
                        ok = false;
                    }
                }
                // This Mac's signing identity (`signing`): its own keychain file, on no list.
                let signing = home.join(".mmrc/signing");
                if signing.is_dir() {
                    match std::fs::remove_dir_all(&signing) {
                        Ok(()) => println!("  deleted {}", signing.display()),
                        Err(e) => {
                            eprintln!("mmrc uninstall: not deleting {}: {e}", signing.display());
                            ok = false;
                        }
                    }
                }
                if !ok {
                    self.failed("state: not all deleted (see above)");
                } else if partly {
                    self.line("state: mmrc's files deleted. Dirs with other files kept");
                } else {
                    self.line("state: deleted");
                }
                let storage = cfg.storage_dir().filter(|s| s.exists());
                if let Some(s) = &storage {
                    // The storage folder is the user's choosing: never deleted whole.
                    self.line(&format!(
                        "kept {} (storage in the config: pools, build dirs, scratch): delete it \
                         yourself",
                        s.display()
                    ));
                }
                if !pools.starts_with(&dir)
                    && storage.as_ref().is_none_or(|s| !pools.starts_with(s))
                    && pools.exists()
                {
                    // `pool_root` names a dir of the user's choosing: never deleted whole.
                    self.line(&format!(
                        "kept {} (pool_root in the config): delete it yourself",
                        pools.display()
                    ));
                }
            }
            Go::Declined => self.kept(&format!("state: {}", dir.display())),
            Go::Planned => {}
        }
    }

    /// The config file, parsed (read only); unusable: the defaults.
    fn config(&self) -> Config {
        std::fs::read_to_string(&self.paths.config_file)
            .ok()
            .and_then(|t| toml::from_str::<Config>(&t).ok())
            .unwrap_or_default()
            .for_state_dir(&self.paths.dir)
    }

    // ---- output ----

    /// Whether to undo one item: `--dry-run` only shows it; otherwise it is asked.
    fn go(&mut self, q: &str) -> Go {
        if self.args.dry_run {
            if !self.planning {
                println!("  would ask: {q}");
            }
            let first = q.lines().next().unwrap_or(q).trim_end_matches('?');
            self.line(&format!("would: {first}"));
            return Go::Planned;
        }
        if self.args.yes {
            println!("{q} [y/N] y (--yes)");
            return Go::Run;
        }
        print!("{q} [y/N] ");
        let _ = io::stdout().flush();
        let mut line = String::new();
        let yes = match self.input.read_line(&mut line) {
            Ok(0) | Err(_) => false,
            Ok(_) => matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes"),
        };
        if line.is_empty() {
            println!();
        }
        if yes { Go::Run } else { Go::Declined }
    }

    fn line(&mut self, what: &str) {
        self.summary.push(what.to_string());
    }

    /// Declined: left in place; exit 1.
    fn kept(&mut self, what: &str) {
        self.failed = true;
        self.line(&format!("kept: {what}"));
    }

    fn failed(&mut self, what: &str) {
        if !self.planning {
            eprintln!("mmrc uninstall: {what}");
        }
        self.failed = true;
        self.line(&format!("failed: {what}"));
    }
}

/// The backups made of `path` before a change to it ([`cc::backup`]: `<name>.mmrc-<time>`).
fn backups_of(path: &Path) -> Vec<PathBuf> {
    let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else {
        return Vec::new();
    };
    let start = format!("{}.mmrc-", name.to_string_lossy());
    let digit = |c: char| c.is_ascii_digit();
    (std::fs::read_dir(dir).into_iter().flatten().flatten())
        .filter(|e| {
            (e.file_name().to_string_lossy().strip_prefix(&start))
                .is_some_and(|time| time.starts_with(digit))
        })
        .map(|e| e.path())
        .collect()
}

// ---- --purge: only mmrc's own files ----

/// What one purged dir came to.
#[derive(Debug, PartialEq, Eq)]
enum Purged {
    /// Gone (or it was not there).
    Removed,
    /// Mmrc's files gone; the dir stays for these other names in it.
    Kept(Vec<String>),
}

/// Whether `name` in a store root is the store's own ([`store::STORE_PARTS`],
/// `stores::OTHER_ROOTS`, [`store::STORE_MARKER`]): nothing else in a store root is deleted.
pub fn store_owned(name: &str) -> bool {
    store::STORE_PARTS.contains(&name)
        || name == store::SEALED
        || name == crate::daemon::stores::OTHER_ROOTS
        || name == store::STORE_MARKER
        || name == store::SCRUB_CURSOR
        || name == store::INDEX_FILE
        || name == store::BOOT_FILE
}

/// Mmrc's own names in its state dir, from the constants that name them where they exist
/// (a name not here is left by `--purge`, and the dir with it; the e2e test
/// `purge_knows_every_name_a_run_leaves` fails when a task adds one and not here).
const STATE_OWNED: &[&str] = &[
    config::STATE_MARKER,
    config::LAST_GOOD,
    crate::wrapper::events::EVENTS_DIR,
    crate::wrapper::events::NOTICES_DIR,
    crate::wrapper::fallback::FALLBACK_DIR,
    crate::wrapper::connect::START_LOCK,
    crate::owndir::CLAIMS_FILE,
    crate::wrapper::connect::UNREACHABLE_FILE,
    crate::daemon::server::DAEMON_LOCK,
    crate::daemon::server::PID_FILE,
    crate::daemon::server::START_ATTEMPT_FILE,
    crate::daemon::server::DRAIN_UNTIL_FILE,
    crate::service::STAMP,
    crate::setup::refresh::STAMP,
    crate::service::DRY_LOADED,
    crate::service::ONDEMAND_DIR,
    crate::service::DAEMON_LOG,
    crate::service::MENUBAR_DIR,
    crate::daemon::janitor::TARGETS_FILE,
    crate::daemon::janitor::TRASH_FILE,
    crate::daemon::janitor::JANITOR_LOG,
    crate::daemon::janitor::JANITOR_LOCK,
    crate::daemon::janitor::WAITED_FILE,
    crate::daemon::janitor::WAITED_LOCK,
    crate::daemon::janitor::INSTALLED_TOOLCHAINS,
    crate::daemon::janitor::TOOLCHAIN_USES,
    crate::daemon::tidy::UNITS_FILE,
    crate::daemon::lead::COMPILE_TIMES_FILE,
    crate::daemon::lead::CLASS_NOTES_FILE,
    crate::cargo_config::JOBS_FILE,
    <crate::incremental::Mode as crate::choices::Choice>::FILE,
    <crate::dev::Mode as crate::choices::Choice>::FILE,
    // `JANITOR_LOG` rotated by a tidy pass once over its cap.
    "janitor.jsonl.1",
    // `DAEMON_LOG` rotated at start once over its limit (`log::rotate_service_log`).
    "daemon.log.1",
    // Named by literals in their modules.
    "store",
    "pools",
    "logs",
    "stamps",
    "scratch",
    "rustc-info",
    "daemon.sock",
    "stats.json",
    "rss-history",
    "fetch.lock",
    "rustup.lock",
    crate::extras::TOOLS_DIR,
    "jobserver.fifo",
    crate::fetch::OVERLAY_DIR,
    crate::fetch::OVERLAY_GC_UNRECORDED,
    crate::fetch::FETCH_FAILED_DIR,
    crate::cli::cargo::KNOWN_DIR,
    crate::fetch::USAGE_PENDING,
    crate::notice::OFF_MARKER,
    crate::placement::rule::FILE,
    "placement-seen.json",
    crate::storage::MIGRATION_LOCK,
    crate::storage::PENDING_FILE,
    // The old store renamed aside by a storage move, then removed; a store being copied here.
    "store.removing",
    "store.migrating",
    crate::daemon::daily::DAILY_FILE,
    crate::daemon::saved::FILE,
    crate::daemon::saved::LOCK,
    crate::farm::progress::FILE,
    crate::farm::switches::FILE,
    crate::net::identity::IDENTITY_FILE,
    crate::net::machine::MACHINE_FILE,
    crate::cachekey::CACHE_KEY_FILE,
    crate::farm::pin::PIN_FILE,
    crate::farm::membership::FARM_FILE,
    crate::farm::membership::LOCAL_FILE,
    crate::daemon::listen::PORT_FILE,
    crate::daemon::listen::DIRECT_PORTS_FILE,
    // What a restart keeps (`daemon::keep`).
    crate::daemon::cold::SEEN_FILE,
    crate::daemon::janitor::PRUNED_FILE,
    crate::daemon::tune::FILE,
    crate::remote::peers::READY_FILE,
    crate::daemon::handle::TARGET_USERS_FILE,
    crate::daemon::handle::SCRIPT_RUNS_FILE,
    crate::daemon::levels::FILE,
    crate::dev::RAISED_FILE,
    // Windows: the copies of mmrc the service's daemon runs from, and the service's files.
    "bin",
    "service",
];

/// Prefixes of mmrc's temporary and rotated files in its state dir.
const STATE_OWNED_PREFIXES: &[&str] = &[
    "jobserver-",
    // `FARM_FILE` and `LOCAL_FILE` moved aside when they can't be read (`.unreadable`, then
    // `.unreadable.<n>`).
    "farm.json.unreadable",
    "farm-local.json.unreadable",
    "identity.key.tmp-",
    "cache.key.tmp-",
    // `identity::replace_private`'s temp files.
    "identity.tmp.",
    "farm.tmp.",
    "farm-local.tmp.",
    "pin.tmp.",
    "rss-history.",
    "compile-times.",
    ".doctor-",
    ".config.last-good.toml.",
    ".sysctl.plist.",
    "targets.tmp-",
    "trash.tmp-",
    "units.tmp-",
    "installed-toolchains.tmp-",
    "toolchain-uses.tmp-",
    "daily.tmp-",
    crate::daemon::saved::TMP_PREFIX,
    crate::daemon::saved::BAD_PREFIX,
    // `ingest::write_atomic`'s sibling temp files, and a farm upgrade's source list and tar.
    "progress.json.mmrc-",
    "switches.json.mmrc-",
    "incremental.json.mmrc-",
    "placement.json.mmrc-",
    "placement-seen.json.mmrc-",
    "cargo-jobs.toml.mmrc-",
    "upgrade-src-",
    // `daemon::keep`'s temp files, and a restart handoff's files (`handoff.<pid>`).
    ".compile-times.",
    ".class-notes.",
    ".incremental-seen.",
    ".pruned.",
    ".estimates.",
    ".peer-toolchains.",
    ".target-users.",
    ".script-runs.",
    ".level-history.",
    ".dev-raised.json.",
    ".stats.json.",
    ".start.attempt.",
    ".daemon.unreachable.",
    "handoff.",
    // `cargo_config::replace`'s temp file of the pending storage move.
    ".storage-move.toml.mmrc-tmp-",
];

/// Whether `name` in the state dir is mmrc's own.
pub fn state_owned(name: &str) -> bool {
    STATE_OWNED.contains(&name)
        || STATE_OWNED_PREFIXES.iter().any(|p| name.starts_with(p))
        || crate::net::machine::is_aside(name)
}

/// Why `p` is never purged, if it is not: `/`, `$HOME` or a dir above it, a mount point, or
/// a symlink (never followed).
fn never_purged(p: &Path, home: &Path) -> Option<String> {
    let m = match std::fs::symlink_metadata(p) {
        Ok(m) => m,
        Err(_) => return None, // Not there: nothing to delete.
    };
    if m.file_type().is_symlink() {
        return Some("it is a symlink".into());
    }
    if !m.is_dir() {
        return Some("it is not a directory".into());
    }
    let real = std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let home = std::fs::canonicalize(home).unwrap_or_else(|_| home.to_path_buf());
    if real.parent().is_none() {
        return Some("it is /".into());
    }
    if home.starts_with(&real) {
        return Some(format!("it is $HOME or holds it ({})", home.display()));
    }
    let parent_dev = real.parent().and_then(|d| crate::sys::fs::device(d).ok());
    if parent_dev.is_none() || parent_dev != crate::sys::fs::device(&real).ok() {
        return Some("it is a mount point".into());
    }
    None
}

/// `p` gone, without following a symlink: a symlink itself is removed, a dir with its contents
/// (`remove_dir_all` removes links in it, never what they point at). One with a read-only dir in
/// it (a copy a build made, in a pool) is made writable and removed again.
fn remove_entry(p: &Path) -> io::Result<()> {
    let res = match std::fs::symlink_metadata(p) {
        Ok(m) if m.is_dir() => std::fs::remove_dir_all(p).or_else(|e| {
            if e.kind() != io::ErrorKind::PermissionDenied {
                return Err(e);
            }
            make_writable(p);
            std::fs::remove_dir_all(p)
        }),
        Ok(_) => std::fs::remove_file(p),
        Err(e) => Err(e),
    };
    match res {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        r => r,
    }
}

/// Give the owner write and search permission on dir `p` and every dir under it, following no
/// link; on Windows, where some drives refuse to delete them, read-only files lose that
/// attribute. Errors are left to the delete that follows.
fn make_writable(p: &Path) {
    let mut todo = vec![p.to_path_buf()];
    while let Some(d) = todo.pop() {
        let _ = crate::sys::fs::set_mode(&d, 0o700);
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            match e.file_type() {
                Ok(t) if t.is_dir() => todo.push(e.path()),
                Ok(t) if cfg!(windows) && t.is_file() => {
                    let _ = crate::sys::fs::set_mode(&e.path(), 0o600);
                }
                _ => {}
            }
        }
    }
}

/// `dir` removed if empty; else the names left in it.
fn remove_if_empty(dir: &Path) -> io::Result<Purged> {
    match std::fs::remove_dir(dir) {
        Ok(()) => Ok(Purged::Removed),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Purged::Removed),
        Err(e) if e.kind() == io::ErrorKind::DirectoryNotEmpty => {
            let mut left: Vec<String> = std::fs::read_dir(dir)?
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect();
            left.sort();
            Ok(Purged::Kept(left))
        }
        Err(e) => Err(e),
    }
}

/// Why `dir`, which holds a `name` marker that is not its own, is refused: `None` when
/// there is no marker at all.
fn unmarked(dir: &Path, name: &str) -> Option<String> {
    std::fs::symlink_metadata(dir.join(name)).ok()?;
    Some(format!(
        "its {name} marker names another dir (copied there, restored from a backup, or the \
         volume was mounted again since): delete what you want of it yourself"
    ))
}

/// Whether `root` is a store mmrc made: its [`store::STORE_MARKER`] written for this very
/// dir, or a per-volume root of M1 (a dir of that name, `store::per_volume_root`).
fn marked_store(root: &Path) -> bool {
    crate::fsutil::dir_marker_matches(root, store::STORE_MARKER)
        || root.file_name().is_some_and(|n| n == store::STORE_MARKER)
}

/// The store at `root`: only if mmrc made it a store (`trusted`: the state dir's own,
/// already checked), its own entries deleted ([`store_owned`]), then `root` if that left it
/// empty. `Err`: the dir refused, and why.
fn purge_store(root: &Path, home: &Path, trusted: bool) -> Result<Purged, (PathBuf, String)> {
    let refuse = |why: String| Err((root.to_path_buf(), why));
    if let Some(why) = never_purged(root, home) {
        return refuse(why);
    }
    if !root.exists() {
        return Ok(Purged::Removed);
    }
    if !trusted && !marked_store(root) {
        return refuse(unmarked(root, store::STORE_MARKER).unwrap_or_else(|| {
            format!(
                "no {} marker: mmrc never made it a store (a [[store]] root of the config); \
                 delete its store yourself if it holds one",
                store::STORE_MARKER
            )
        }));
    }
    for name in store::STORE_PARTS
        .iter()
        .copied()
        .chain([store::SEALED, crate::daemon::stores::OTHER_ROOTS])
    {
        if let Err(e) = remove_entry(&root.join(name)) {
            return refuse(format!("{name}: {e}"));
        }
    }
    // The store's own files; a dir of such a name is the user's.
    for name in [store::BOOT_FILE, store::SCRUB_CURSOR, store::INDEX_FILE] {
        let file = root.join(name);
        if file.is_file()
            && let Err(e) = remove_entry(&file)
        {
            return refuse(format!("{name}: {e}"));
        }
    }
    let left: Vec<String> = match std::fs::read_dir(root) {
        Ok(rd) => rd
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n != store::STORE_MARKER)
            .collect(),
        Err(e) => return refuse(e.to_string()),
    };
    if !left.is_empty() {
        let mut left = left;
        left.sort();
        return Ok(Purged::Kept(left));
    }
    if let Err(e) = remove_entry(&root.join(store::STORE_MARKER)) {
        return refuse(e.to_string());
    }
    remove_if_empty(root).map_err(|e| (root.to_path_buf(), e.to_string()))
}

/// The state dir `dir`: only if mmrc created it ([`config::STATE_MARKER`], written for
/// this very dir; the default location is mmrc's by its name), then its store and
/// mmrc's own names in it, then `dir` if that left it empty.
fn purge_state(dir: &Path, home: &Path, is_default: bool) -> Result<Purged, (PathBuf, String)> {
    let refuse = |why: String| Err((dir.to_path_buf(), why));
    if let Some(why) = never_purged(dir, home) {
        return refuse(why);
    }
    if !dir.exists() {
        return Ok(Purged::Removed);
    }
    if !is_default && !crate::fsutil::dir_marker_matches(dir, config::STATE_MARKER) {
        return refuse(unmarked(dir, config::STATE_MARKER).unwrap_or_else(|| {
            format!(
                "mmrc did not create it (no {} marker for this dir): delete what you want of \
                 it yourself",
                config::STATE_MARKER
            )
        }));
    }
    // Its store is mmrc's by its place; what else is in it keeps it (and the state dir):
    // dealt with here, so the names below never take it whole.
    let store_left = match purge_store(&dir.join("store"), home, true)? {
        Purged::Kept(left) => left,
        Purged::Removed => Vec::new(),
    };
    let entries = match std::fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(e) => return refuse(e.to_string()),
    };
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if state_owned(&name)
            && name != config::STATE_MARKER
            && name != "store"
            && let Err(err) = remove_entry(&e.path())
        {
            return Err((e.path(), err.to_string()));
        }
    }
    let mut left: Vec<String> = match std::fs::read_dir(dir) {
        Ok(rd) => rd
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n != config::STATE_MARKER)
            .collect(),
        Err(e) => return refuse(e.to_string()),
    };
    if !left.is_empty() {
        // What kept the store, named inside it.
        if left.iter().any(|n| n == "store") && !store_left.is_empty() {
            left.retain(|n| n != "store");
            left.extend(store_left.iter().map(|n| format!("store/{n}")));
        }
        left.sort();
        return Ok(Purged::Kept(left));
    }
    if let Err(e) = remove_entry(&dir.join(config::STATE_MARKER)) {
        return refuse(e.to_string());
    }
    remove_if_empty(dir).map_err(|e| (dir.to_path_buf(), e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A store root at `root`, made by mmrc (marked), with an entry of each kind.
    fn store_at(root: &Path) {
        for d in ["blobs/ab", "entries", "manifests", "tmp", "sealed/blobs/cd"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        std::fs::write(root.join("blobs/ab/abcdef"), "x").unwrap();
        std::fs::write(root.join("sealed/blobs/cd/cdef01"), "y").unwrap();
        std::fs::write(root.join("other-roots"), "/v\n").unwrap();
        store::mark_store(root).unwrap();
    }

    fn why(r: Result<Purged, (PathBuf, String)>) -> String {
        r.unwrap_err().1
    }

    /// A store root that also holds the user's files: the store goes, the files and the
    /// root stay. A root of only the store goes.
    #[cfg(unix)]
    #[test]
    fn purge_store_keeps_other_files_and_the_root() {
        let td = tempfile::tempdir().unwrap();
        let home = td.path().join("home");
        std::fs::create_dir(&home).unwrap();
        let shared = td.path().join("data");
        store_at(&shared);
        std::fs::write(shared.join("my-notes.txt"), "mine").unwrap();
        assert_eq!(
            purge_store(&shared, &home, false),
            Ok(Purged::Kept(vec!["my-notes.txt".into()]))
        );
        assert_eq!(
            std::fs::read_to_string(shared.join("my-notes.txt")).unwrap(),
            "mine"
        );
        for d in store::STORE_PARTS.iter().chain(&[store::SEALED]) {
            assert!(!shared.join(d).exists(), "{d}");
        }
        let own = td.path().join("store");
        store_at(&own);
        assert_eq!(purge_store(&own, &home, false), Ok(Purged::Removed));
        assert!(!own.exists());
    }

    /// A configured root mmrc never made a store (no marker, or a marker copied
    /// from another dir) is refused, and nothing in it is touched.
    #[cfg(unix)]
    #[test]
    fn purge_store_refuses_an_unmarked_root() {
        let td = tempfile::tempdir().unwrap();
        let home = td.path().join("home");
        std::fs::create_dir(&home).unwrap();
        let projects = td.path().join("projects");
        for d in ["tmp", "entries"] {
            std::fs::create_dir_all(projects.join(d)).unwrap();
            std::fs::write(projects.join(d).join("mine.txt"), "mine").unwrap();
        }
        let e = why(purge_store(&projects, &home, false));
        assert!(e.contains("no .mmrc-store marker"), "{e}");
        let real = td.path().join("real");
        store_at(&real);
        std::fs::copy(
            real.join(store::STORE_MARKER),
            projects.join(store::STORE_MARKER),
        )
        .unwrap();
        assert!(why(purge_store(&projects, &home, false)).contains("marker"));
        for d in ["tmp", "entries"] {
            assert!(projects.join(d).join("mine.txt").is_file(), "{d}");
        }
    }

    /// `$HOME`, a dir above it, `/`, a mount point and a symlinked root are refused.
    #[cfg(unix)]
    #[test]
    fn purge_refuses_home_root_mount_points_and_symlinks() {
        let td = tempfile::tempdir().unwrap();
        let home = td.path().join("home");
        store_at(&home);
        let e = why(purge_store(&home, &home, false));
        assert!(e.contains("$HOME"), "{e}");
        assert!(home.join("blobs").exists());
        assert!(why(purge_store(td.path(), &home, true)).contains("$HOME"));
        assert!(purge_state(td.path(), &home, true).is_err());
        assert!(never_purged(Path::new("/"), &home).is_some());
        assert_eq!(
            never_purged(Path::new("/dev"), &home).as_deref(),
            Some("it is a mount point")
        );
        let real = td.path().join("real");
        store_at(&real);
        let link = td.path().join("link");
        crate::sys::fs::symlink(&real, &link).unwrap();
        assert!(why(purge_store(&link, &home, false)).contains("symlink"));
        assert!(real.join("blobs/ab/abcdef").exists());
    }

    /// Symlinks inside a store, to dirs and files outside it, are removed, never followed.
    #[cfg(unix)]
    #[test]
    fn purge_does_not_follow_symlinks_in_a_store() {
        let td = tempfile::tempdir().unwrap();
        let home = td.path().join("home");
        std::fs::create_dir(&home).unwrap();
        let outside = td.path().join("outside");
        std::fs::create_dir_all(outside.join("sub")).unwrap();
        std::fs::write(outside.join("sub/keep.txt"), "keep").unwrap();
        std::fs::write(outside.join("file.txt"), "keep").unwrap();
        let root = td.path().join("store");
        store_at(&root);
        crate::sys::fs::symlink(outside.join("sub"), root.join("blobs/ab/dirlink")).unwrap();
        crate::sys::fs::symlink(outside.join("file.txt"), root.join("entries/f")).unwrap();
        std::fs::remove_dir_all(root.join("tmp")).unwrap();
        crate::sys::fs::symlink(&outside, root.join("tmp")).unwrap();
        assert_eq!(purge_store(&root, &home, false), Ok(Purged::Removed));
        assert_eq!(
            std::fs::read_to_string(outside.join("sub/keep.txt")).unwrap(),
            "keep"
        );
        assert_eq!(
            std::fs::read_to_string(outside.join("file.txt")).unwrap(),
            "keep"
        );
    }

    /// An overlay in `cargo-home/` and a slot's
    /// `slot-<i>.cargo-home` link point into the real `CARGO_HOME`; purging removes the links,
    /// never what they point at, and leaves nothing of mmrc's.
    #[cfg(unix)]
    #[test]
    fn purge_never_follows_cargo_home_links() {
        let td = tempfile::tempdir().unwrap();
        let home = td.path().join("home");
        std::fs::create_dir(&home).unwrap();
        let real = td.path().join("real-cargo-home");
        let pkg = real.join("registry/src/idx/serde-1.0.0");
        std::fs::create_dir_all(&pkg).unwrap();
        std::fs::create_dir_all(real.join("registry/index/idx")).unwrap();
        std::fs::write(pkg.join(".cargo-ok"), "{\"v\":1}").unwrap();
        std::fs::write(real.join("registry/index/idx/config.json"), "{}").unwrap();
        std::fs::write(real.join("config.toml"), "").unwrap();
        let ours = td.path().join("ours");
        config::create_state_dir(&ours).unwrap();
        let ov = ours.join(crate::fetch::OVERLAY_DIR).join("1-2-0");
        std::fs::create_dir_all(ov.join("registry/src/idx")).unwrap();
        let link = |target: &Path, at: &Path| crate::sys::fs::symlink(target, at).unwrap();
        link(&real.join("registry/index"), &ov.join("registry/index"));
        link(&real.join("config.toml"), &ov.join("config.toml"));
        link(&pkg, &ov.join("registry/src/idx/serde-1.0.0"));
        std::fs::create_dir_all(ours.join("pools/ck/slot-0")).unwrap();
        link(&real, &ours.join("pools/ck/slot-0.cargo-home"));
        std::fs::write(ours.join(crate::fetch::OVERLAY_GC_UNRECORDED), "1\n").unwrap();
        assert_eq!(purge_state(&ours, &home, false), Ok(Purged::Removed));
        assert!(!ours.exists());
        assert_eq!(
            std::fs::read_to_string(pkg.join(".cargo-ok")).unwrap(),
            "{\"v\":1}"
        );
        assert!(real.join("registry/index/idx/config.json").exists());
        assert!(real.join("config.toml").exists());
    }

    /// A state dir mmrc did not create (or with a copied marker) is refused;
    /// one it did loses mmrc's names only, and goes when nothing else is left. A symlinked
    /// `store` in it is named as the refused path.
    #[cfg(unix)]
    #[test]
    fn purge_state_only_with_the_marker_and_only_mmrcs_names() {
        let td = tempfile::tempdir().unwrap();
        let home = td.path().join("home");
        std::fs::create_dir(&home).unwrap();
        let theirs = td.path().join("theirs");
        std::fs::create_dir(&theirs).unwrap();
        std::fs::write(theirs.join("daemon.log"), "").unwrap();
        let e = why(purge_state(&theirs, &home, false));
        assert!(e.contains("mmrc did not create it"), "{e}");
        assert!(theirs.join("daemon.log").exists());

        let ours = td.path().join("ours");
        config::create_state_dir(&ours).unwrap();
        std::fs::copy(
            ours.join(config::STATE_MARKER),
            theirs.join(config::STATE_MARKER),
        )
        .unwrap();
        // Said as it is, a marker that names another dir.
        assert!(why(purge_state(&theirs, &home, false)).contains("marker names another dir"));
        assert!(theirs.join("daemon.log").exists());

        // The state dir's own store needs no marker of its own.
        for d in ["blobs/ab", "entries", "manifests", "tmp"] {
            std::fs::create_dir_all(ours.join("store").join(d)).unwrap();
        }
        std::fs::create_dir_all(ours.join("pools/x")).unwrap();
        std::fs::write(ours.join("daemon.log"), "").unwrap();
        std::fs::write(ours.join("jobserver-3.fifo"), "").unwrap();
        std::fs::write(ours.join("my-notes.txt"), "mine").unwrap();
        assert_eq!(
            purge_state(&ours, &home, false),
            Ok(Purged::Kept(vec!["my-notes.txt".into()]))
        );
        assert!(!ours.join("store").exists() && !ours.join("pools").exists());
        assert!(crate::fsutil::dir_marker_matches(
            &ours,
            config::STATE_MARKER
        ));
        std::fs::remove_file(ours.join("my-notes.txt")).unwrap();
        assert_eq!(purge_state(&ours, &home, false), Ok(Purged::Removed));
        assert!(!ours.exists());

        let linked = td.path().join("linked");
        config::create_state_dir(&linked).unwrap();
        crate::sys::fs::symlink(&home, linked.join("store")).unwrap();
        let (at, e) = purge_state(&linked, &home, false).unwrap_err();
        assert_eq!(at, linked.join("store"));
        assert!(e.contains("symlink"), "{e}");
    }

    /// What a storage move leaves in the state dir (the pending move, its temp
    /// file, an old store renamed aside) is mmrc's, so a purge takes it.
    #[test]
    fn storage_move_files_are_state_owned() {
        assert!(state_owned(crate::storage::PENDING_FILE));
        assert!(state_owned(".storage-move.toml.mmrc-tmp-123"));
        assert!(state_owned("store.removing"));
    }

    /// A store a daemon opened and scrubbed, with the state dir around it, goes whole; so does a
    /// configured root.
    #[test]
    fn purge_takes_a_store_a_daemon_used() {
        let td = tempfile::tempdir().unwrap();
        let home = td.path().join("home");
        std::fs::create_dir(&home).unwrap();
        let ours = td.path().join("ours");
        config::create_state_dir(&ours).unwrap();
        let root = td.path().join("root");
        for r in [&ours.join("store"), &root] {
            let s = store::Store::open(r, 1 << 20).unwrap();
            s.save_scrub_cursor(&store::ScrubCursor::default()).unwrap();
            // Its walk of the store is over.
            s.bytes();
            assert!(r.join(store::SCRUB_CURSOR).is_file());
            if crate::sys::boot_id().is_some() {
                assert!(r.join(store::BOOT_FILE).is_file());
            }
        }
        assert_eq!(purge_state(&ours, &home, false), Ok(Purged::Removed));
        assert_eq!(purge_store(&root, &home, false), Ok(Purged::Removed));
        assert!(!ours.exists() && !root.exists());
    }

    /// A pool that holds a read-only dir (a copy a build script made) goes too.
    #[cfg(unix)]
    #[test]
    fn purge_takes_a_read_only_dir_in_a_pool() {
        use crate::sys::fs::PermissionsExt;
        let td = tempfile::tempdir().unwrap();
        let home = td.path().join("home");
        std::fs::create_dir(&home).unwrap();
        let ours = td.path().join("ours");
        config::create_state_dir(&ours).unwrap();
        let ro = ours.join("pools/ck/slot-0/debug/build/x/out/src");
        std::fs::create_dir_all(&ro).unwrap();
        std::fs::write(ro.join("a.c"), "").unwrap();
        std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o555)).unwrap();
        assert_eq!(purge_state(&ours, &home, false), Ok(Purged::Removed));
        assert!(!ours.exists());
    }

    /// The state files of settings a user turned on (notices off, a placement rule) and a farm
    /// set aside for the second time are mmrc's, so a purge takes them.
    #[test]
    fn files_of_settings_are_state_owned() {
        let td = tempfile::tempdir().unwrap();
        let ours = td.path().join("ours");
        config::create_state_dir(&ours).unwrap();
        crate::notice::set_marker(&ours, false);
        crate::placement::rule::Book::default()
            .save(&ours.join(crate::placement::rule::FILE))
            .unwrap();
        for n in [
            "placement-seen.json",
            "farm.json.unreadable.2",
            "farm-local.json.unreadable",
            "store.migrating",
            ".stats.json.123",
            "placement.json.mmrc-1-0",
        ] {
            std::fs::write(ours.join(n), "").unwrap();
        }
        assert_eq!(
            purge_state(&ours, &td.path().join("h"), false),
            Ok(Purged::Removed)
        );
    }

    /// The daemon's stamp of the build that last brought setup's pieces up to date goes with a
    /// purge, else it keeps the state dir.
    #[cfg(unix)]
    #[test]
    fn the_refresh_stamp_is_state_owned() {
        let td = tempfile::tempdir().unwrap();
        let ours = td.path().join("ours");
        config::create_state_dir(&ours).unwrap();
        crate::setup::refresh::on_new_build(&ours, "b", || crate::setup::refresh::Place {
            home: td.path().join("h"),
            cargo_home: td.path().join("h/.cargo"),
            record: td.path().join("r.toml"),
            jobs_file: td.path().join("j.toml"),
            mmrc: td.path().join("mmrc"),
            bin_dir: td.path().join("h/.mmrc/bin"),
            rustc_link: td.path().join("h/.mmrc/libexec/rustc"),
            rustup: None,
        });
        assert_eq!(
            purge_state(&ours, &td.path().join("h"), false),
            Ok(Purged::Removed)
        );
    }

    /// What a fetch leaves in the state dir (failed fetches remembered, overlay usage left
    /// for later) is mmrc's, so a purge takes it.
    #[test]
    fn fetch_files_are_state_owned() {
        assert!(state_owned(crate::fetch::FETCH_FAILED_DIR));
        assert!(state_owned(crate::fetch::USAGE_PENDING));
    }

    /// The user's own files in the state dir's store keep the store and the
    /// state dir, and are said to: the state dir's names never take them with the store.
    #[cfg(unix)]
    #[test]
    fn purge_state_keeps_the_users_files_in_its_store() {
        let td = tempfile::tempdir().unwrap();
        let home = td.path().join("home");
        std::fs::create_dir(&home).unwrap();
        let ours = td.path().join("ours");
        config::create_state_dir(&ours).unwrap();
        store_at(&ours.join("store"));
        std::fs::write(ours.join("store/my-notes.txt"), "mine").unwrap();
        std::fs::write(ours.join("daemon.log"), "").unwrap();
        assert_eq!(
            purge_state(&ours, &home, false),
            Ok(Purged::Kept(vec!["store/my-notes.txt".into()]))
        );
        assert_eq!(
            std::fs::read_to_string(ours.join("store/my-notes.txt")).unwrap(),
            "mine"
        );
        assert!(!ours.join("daemon.log").exists());
        for d in store::STORE_PARTS {
            assert!(!ours.join("store").join(d).exists(), "{d}");
        }
    }

    /// A marker that is not the dir's own is named as such; no marker
    /// says there is none.
    #[cfg(unix)]
    #[test]
    fn refusal_names_a_foreign_marker() {
        let td = tempfile::tempdir().unwrap();
        let home = td.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let a = td.path().join("a");
        let b = td.path().join("b");
        store_at(&a);
        std::fs::create_dir_all(&b).unwrap();
        let e = why(purge_store(&b, &home, false));
        assert!(e.starts_with("no .mmrc-store marker"), "{e}");
        std::fs::copy(a.join(store::STORE_MARKER), b.join(store::STORE_MARKER)).unwrap();
        let e = why(purge_store(&b, &home, false));
        assert!(e.contains("marker names another dir"), "{e}");
        std::fs::copy(a.join(store::STORE_MARKER), b.join(config::STATE_MARKER)).unwrap();
        let e = why(purge_state(&b, &home, false));
        assert!(e.contains("marker names another dir"), "{e}");
    }

    fn uninstall(td: &Path, args: Args, input: &'static str) -> Uninstall {
        Uninstall {
            args,
            paths: Paths {
                dir: td.join("state"),
                socket: td.join("d.sock"),
                config_file: td.join("none.toml"),
            },
            input: Box::new(io::Cursor::new(input)),
            failed: false,
            summary: Vec::new(),
            changes: Changes::default(),
            planning: false,
        }
    }

    /// Setup's agent pointer is taken out (behind a dotfiles link, mode kept); setup's
    /// PATH line is only listed, never removed and no failure; nothing is asked a second time.
    #[cfg(unix)]
    #[test]
    fn pointer_removed_and_path_line_optional() {
        use crate::sys::fs::PermissionsExt;
        let td = tempfile::tempdir().unwrap();
        let home = td.path().join("home");
        let dotfile = td.path().join("dotfiles/AGENTS.md");
        std::fs::create_dir_all(dotfile.parent().unwrap()).unwrap();
        let mine = "# rules\n";
        std::fs::write(&dotfile, format!("{mine}\n{}", crate::setup::AGENT_POINTER)).unwrap();
        std::fs::set_permissions(&dotfile, std::fs::Permissions::from_mode(0o600)).unwrap();
        let md = home.join(".codex/AGENTS.md");
        std::fs::create_dir_all(md.parent().unwrap()).unwrap();
        crate::sys::fs::symlink(&dotfile, &md).unwrap();
        let profile = home.join(".zprofile");
        let line = "export PATH=\"/home/alice/.cargo/bin:$PATH\"  # mmrc setup: rustup's \
                    proxies before Homebrew's rustc";
        std::fs::write(&profile, format!("export A=1\n{line}\n")).unwrap();
        assert!(
            crate::setup::without_path_lines(&std::fs::read_to_string(&profile).unwrap()).is_some()
        );

        let yes = Args {
            yes: true,
            ..Args::default()
        };
        let mut u = uninstall(td.path(), yes, "");
        u.agent_pointer(&home);
        u.path_line(&home);
        assert!(!u.failed, "{:?}", u.summary);
        assert_eq!(std::fs::read_to_string(&dotfile).unwrap(), mine);
        assert!(md.is_symlink());
        let mode = std::fs::metadata(&dotfile).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert!(
            std::fs::read_to_string(&profile).unwrap().contains(line),
            "the PATH line is only listed"
        );
        assert!(
            u.summary.iter().any(|l| l.starts_with("left (optional)")),
            "{:?}",
            u.summary
        );

        let mut u = uninstall(td.path(), Args::default(), "");
        u.agent_pointer(&home);
        u.path_line(&home);
        assert!(!u.failed, "{:?}", u.summary);
        assert_eq!(
            u.summary[0], "agent instructions: nothing of mmrc's",
            "{:?}",
            u.summary
        );
    }

    /// A daemon running with no service and no on-demand plist (on Linux the on-demand
    /// daemon is a transient systemd unit, with no file) is not "none installed": uninstall
    /// offers to stop it.
    #[cfg(unix)]
    #[test]
    fn running_daemon_without_a_service_is_offered_to_stop() {
        if crate::service::installed() {
            return;
        }
        let td = tempfile::tempdir().unwrap();
        let paths = Paths {
            dir: td.path().to_path_buf(),
            socket: td.path().join("d.sock"),
            config_file: td.path().join("none.toml"),
        };
        let mut u = Uninstall {
            args: Args {
                dry_run: true,
                ..Args::default()
            },
            paths,
            input: Box::new(io::empty()),
            failed: false,
            summary: Vec::new(),
            changes: Changes::default(),
            planning: false,
        };
        u.service();
        assert_eq!(u.summary, ["service: none installed"]);
        let lock =
            std::fs::File::create(td.path().join(crate::daemon::server::DAEMON_LOCK)).unwrap();
        // SAFETY: flock on a descriptor we own.
        assert_eq!(
            crate::sys::flock_rc(&lock, crate::sys::LOCK_EX | crate::sys::LOCK_NB),
            0
        );
        u.summary.clear();
        u.service();
        assert_eq!(u.summary.len(), 1, "{:?}", u.summary);
        assert!(
            u.summary[0].starts_with("would: stop the mmrc daemon"),
            "{:?}",
            u.summary
        );
    }
}
