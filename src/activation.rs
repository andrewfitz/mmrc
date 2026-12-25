//! `~/.mmrc/bin`: the links through which plain cargo reaches
//! mmrc without a `mmrc cargo` prefix. `mmrc-rustdoc` (cargo's `build.rustdoc`)
//! and `cargo` (the shim, first on `PATH`) both run the mmrc binary, which tells them apart by
//! the name it was run as.
//!
//! On macOS and Linux a link is a symlink to mmrc, and the login profile's block puts the dir
//! first on `PATH`. On Windows a link is a hard link to mmrc (a copy where the volumes differ),
//! `<name>.exe`, renewed whenever mmrc is replaced ([`renew_links`]); and the dir goes first
//! on the user's `PATH` in the registry, which cmd, PowerShell, ssh sessions and apps started
//! from the desktop all read.

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};

/// The shim's name in [`bin_dir`].
pub const CARGO_LINK: &str = "cargo";

/// `mmrc` itself in [`bin_dir`], so the command is on the PATH the block sets up.
pub const MMRC_LINK: &str = "mmrc";

/// `$HOME/.mmrc/bin`: where setup puts the links (and a peer's mmrc).
pub fn bin_dir() -> PathBuf {
    bin_dir_with(&|k| std::env::var_os(k))
}

/// [`bin_dir`] with the environment read through `getenv`.
pub fn bin_dir_with(getenv: &dyn Fn(&str) -> Option<std::ffi::OsString>) -> PathBuf {
    getenv("HOME")
        .filter(|h| !h.is_empty())
        .map_or_else(|| PathBuf::from("/"), PathBuf::from)
        .join(".mmrc")
        .join("bin")
}

/// Link `name`'s path in dir `dir` ([`bin_dir`], or the rustc link's dir): `<dir>/<name>`,
/// `<name>.exe` on Windows.
pub fn link_in(dir: &Path, name: &str) -> PathBuf {
    dir.join(crate::sys::fs::exe_name(name))
}

/// Whether `link` runs `target` already: a symlink to it; on Windows a hard link to it or a
/// copy of it ([`crate::sys::fs::same_program`]).
pub fn link_is(link: &Path, target: &Path) -> bool {
    if cfg!(windows) {
        return std::fs::symlink_metadata(link).is_ok_and(|m| m.is_file())
            && crate::sys::fs::same_program(link, target);
    }
    std::fs::read_link(link).is_ok_and(|t| t == target)
}

/// Whether `link` (`~/.mmrc/bin/mmrc`) already runs `mmrc`: a link to it, any path that
/// resolves to the same file (`mmrc` may be named by that very path), or a real binary there
/// (a peer's `cargo install --root ~/.mmrc`), which is never replaced by a link.
pub fn command_is(link: &Path, mmrc: &Path) -> bool {
    if link_is(link, mmrc) {
        return true;
    }
    if cfg!(windows) {
        return link == mmrc;
    }
    if std::fs::symlink_metadata(link).is_ok_and(|m| !m.file_type().is_symlink()) {
        return true;
    }
    matches!(
        (link.canonicalize(), mmrc.canonicalize()),
        (Ok(a), Ok(b)) if a == b
    )
}

/// `link` made a link to `target` (its dir created): a symlink; on Windows a hard link, or a
/// copy where that can't be made. A new link is put in place by a rename, so a cargo that runs
/// it meanwhile finds the old one or the new one, never none. Anything at `link` that is not a
/// link to a mmrc (on Windows: not a mmrc binary) is left alone (an error).
pub fn ensure_link(link: &Path, target: &Path) -> io::Result<()> {
    if link_is(link, target) {
        return Ok(());
    }
    match std::fs::symlink_metadata(link) {
        Ok(m) if cfg!(windows) && (!m.is_file() || !crate::sys::fs::is_mmrc_binary(link)) => {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("{} exists and is not mmrc", link.display()),
            ));
        }
        Ok(m) if !cfg!(windows) && !m.file_type().is_symlink() => {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("{} exists and is not a link", link.display()),
            ));
        }
        _ => {}
    }
    let dir = link.parent().unwrap_or(Path::new("/"));
    std::fs::create_dir_all(dir)?;
    let name = link
        .file_name()
        .map_or_else(|| "link".into(), |n| n.to_string_lossy().into_owned());
    let tmp = dir.join(format!(".{name}.mmrc-tmp-{}", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    let made = if cfg!(windows) {
        std::fs::hard_link(target, &tmp).or_else(|_| std::fs::copy(target, &tmp).map(drop))
    } else {
        crate::sys::fs::symlink(target, &tmp)
    };
    let res = made.and_then(|()| put_in_place(&tmp, link));
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

/// The name prefix of a replaced link moved aside while it ran (Windows): `.<name>.mmrc-old-`.
const OLD: &str = ".mmrc-old-";

/// Rename `tmp` over `link`. On Windows a program that runs can't be replaced or deleted, only
/// renamed: such a `link` is moved aside first, and removed once nothing runs it (here, or by
/// a later call).
fn put_in_place(tmp: &Path, link: &Path) -> io::Result<()> {
    match std::fs::rename(tmp, link) {
        Ok(()) => {}
        Err(e) if cfg!(windows) && link.exists() => {
            let aside = old_name(link);
            std::fs::rename(link, &aside).map_err(|_| e)?;
            if let Err(e) = std::fs::rename(tmp, link) {
                let _ = std::fs::rename(&aside, link);
                return Err(e);
            }
        }
        Err(e) => return Err(e),
    }
    if cfg!(windows) {
        remove_old(link);
    }
    Ok(())
}

/// A free name beside `link` for it to be moved aside to.
fn old_name(link: &Path) -> PathBuf {
    let dir = link.parent().unwrap_or(Path::new("."));
    let name = link.file_name().unwrap_or_default().to_string_lossy();
    (0u32..)
        .map(|n| dir.join(format!(".{name}{OLD}{}-{n}", std::process::id())))
        .find(|p| std::fs::symlink_metadata(p).is_err())
        .unwrap_or_else(|| dir.join(format!(".{name}{OLD}")))
}

/// Remove what was moved aside from `link` ([`put_in_place`]) and no longer runs.
fn remove_old(link: &Path) {
    let dir = link.parent().unwrap_or(Path::new("."));
    let prefix = format!(
        ".{}{OLD}",
        link.file_name().unwrap_or_default().to_string_lossy()
    );
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        if e.file_name().to_string_lossy().starts_with(&prefix) {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

/// `link` removed if it is a link to a mmrc binary (any install; on Windows any mmrc binary,
/// moved aside if it runs): true if it was.
pub fn remove_link(link: &Path) -> io::Result<bool> {
    if cfg!(windows) {
        if !std::fs::symlink_metadata(link).is_ok_and(|m| m.is_file())
            || !crate::sys::fs::is_mmrc_binary(link)
        {
            return Ok(false);
        }
        remove_old(link);
        return match std::fs::remove_file(link) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(_) => std::fs::rename(link, old_name(link)).map(|()| true),
        };
    }
    let Ok(t) = std::fs::read_link(link) else {
        return Ok(false);
    };
    if t.file_name().is_none_or(|n| n != "mmrc") {
        return Ok(false);
    }
    match std::fs::remove_file(link) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// Whether `link` is a link to a mmrc binary: a symlink to a file named `mmrc`; on Windows
/// a mmrc binary ([`crate::sys::fs::is_mmrc_binary`]).
pub fn is_mmrc_link(link: &Path) -> bool {
    if cfg!(windows) {
        return std::fs::symlink_metadata(link).is_ok_and(|m| m.is_file())
            && crate::sys::fs::is_mmrc_binary(link);
    }
    std::fs::read_link(link).is_ok_and(|t| t.file_name().is_some_and(|n| n == "mmrc"))
}

/// The links of this machine's setup: the cargo shim, `mmrc-rustdoc` and `mmrc` in
/// [`bin_dir`], and the rustc link `build.rustc` names.
pub fn links() -> Vec<PathBuf> {
    let bin = bin_dir();
    vec![
        link_in(&bin, CARGO_LINK),
        link_in(&bin, crate::cli::rustdoc::RUSTDOC_LINK),
        link_in(&bin, MMRC_LINK),
        crate::rustc_entry::link_path(),
    ]
}

/// Windows: each of [`links`] that is there, a mmrc binary, and not `mmrc` (the binary now
/// installed) made a link to `mmrc` again: a hard link keeps the binary it was made to after
/// `cargo install` replaces it. The links renewed. Elsewhere nothing: a symlink follows the
/// install.
pub fn renew_links(mmrc: &Path) -> Vec<PathBuf> {
    if !cfg!(windows) {
        return Vec::new();
    }
    links()
        .into_iter()
        .filter(|l| {
            l != mmrc
                && std::fs::symlink_metadata(l).is_ok_and(|m| m.is_file())
                && !link_is(l, mmrc)
                && crate::sys::fs::is_mmrc_binary(l)
                && ensure_link(l, mmrc).is_ok()
        })
        .collect()
}

/// This user's login shell: `$SHELL`, else the password database's (a container, a machine set
/// up by cloud-init and a service have no `SHELL`); empty if neither names one.
pub fn login_shell() -> String {
    shell_or(std::env::var("SHELL").ok(), crate::sys::passwd_shell)
}

fn shell_or(named: Option<String>, passwd: impl Fn() -> Option<PathBuf>) -> String {
    (named.filter(|s| !s.is_empty()))
        .or_else(|| passwd().map(|p| p.display().to_string()))
        .unwrap_or_default()
}

/// The first line of the login-profile block.
pub const BLOCK_START: &str = "# >>> mmrc >>>";
/// Its last line.
pub const BLOCK_END: &str = "# <<< mmrc <<<";

/// fish's file: a `conf.d` snippet of its own. fish sources `conf.d` in name order, and
/// rustup's `rustup.fish` puts `~/.cargo/bin` first: ours is named to come after it.
const FISH_NAME: &str = "zz-mmrc.fish";

/// The block's line for fish: [`bin_dir`] moved to the front of `PATH` (no duplicate in a
/// nested fish); a fish older than 3.2, without `fish_add_path`, prepends it.
const FISH_LINE: &str = "if type -q fish_add_path; fish_add_path --path --move $HOME/.mmrc/bin; \
                         else; set -gx PATH $HOME/.mmrc/bin $PATH; end";

/// The block that puts [`bin_dir`] first on `PATH` (fish: in fish's syntax).
pub fn block(fish: bool) -> String {
    block_of(if fish { FISH_LINE } else { SH_LINE })
}

fn block_of(line: &str) -> String {
    format!("{BLOCK_START}\n{line}\n{BLOCK_END}\n")
}

/// The block for the profile at `path`, in the syntax of the shell that reads it.
fn block_in(path: &Path) -> String {
    match path.extension() {
        Some(e) if e == "nu" => block_of(NU_LINE),
        _ => block(is_fish(path)),
    }
}

/// The block's line for nushell: `PATH` may be a list there or still a string.
const NU_LINE: &str = "$env.PATH = ($env.PATH | split row (char esep) \
                       | prepend ($env.HOME | path join \".mmrc/bin\") | uniq)";

/// The line that puts [`bin_dir`] first on `PATH`, to add by hand to a profile of `shell`.
pub fn line_for(shell: &str) -> &'static str {
    match Path::new(shell).file_name().and_then(|n| n.to_str()) {
        Some("fish") => FISH_LINE,
        Some("nu") => NU_LINE,
        Some("csh" | "tcsh") => "setenv PATH \"$HOME/.mmrc/bin:$PATH\"",
        Some("xonsh") => "$PATH.insert(0, $HOME + \"/.mmrc/bin\")",
        Some("elvish") => "set paths = [~/.mmrc/bin $@paths]",
        _ => SH_LINE,
    }
}

/// The block's line for the other shells: nothing where [`bin_dir`] is first already, so
/// neither a second file with the block nor a nested shell adds it again.
const SH_LINE: &str = "case \"$PATH:\" in \"$HOME/.mmrc/bin:\"*) ;; \
                       *) export PATH=\"$HOME/.mmrc/bin:$PATH\" ;; esac";

/// The line blocks written by earlier versions hold.
const OLD_SH_LINE: &str = "export PATH=\"$HOME/.mmrc/bin:$PATH\"";

/// An absolute, non-empty path from variable `k` of `getenv`.
fn abs_var(getenv: &dyn Fn(&str) -> Option<OsString>, k: &str) -> Option<PathBuf> {
    getenv(k).map(PathBuf::from).filter(|p| p.is_absolute())
}

/// fish's `conf.d` dir: under `$XDG_CONFIG_HOME` when that is set (fish reads its config
/// there), else under `~/.config`.
fn fish_conf_d(home: &Path, getenv: &dyn Fn(&str) -> Option<OsString>) -> PathBuf {
    abs_var(getenv, "XDG_CONFIG_HOME")
        .unwrap_or_else(|| home.join(".config"))
        .join("fish/conf.d")
}

/// nushell's `config.nu`: under `$XDG_CONFIG_HOME` when that is set, else in the system's
/// config dir. Every interactive nu and every login nu reads it (its `autoload` dirs only an
/// interactive one).
pub(crate) fn nu_config(home: &Path, getenv: &dyn Fn(&str) -> Option<OsString>) -> PathBuf {
    let dir = if cfg!(target_os = "macos") {
        "Library/Application Support"
    } else {
        ".config"
    };
    abs_var(getenv, "XDG_CONFIG_HOME")
        .unwrap_or_else(|| home.join(dir))
        .join("nushell/config.nu")
}

/// Whether the profile at `path` is a fish file (the block in fish's syntax; the file is
/// mmrc's own).
fn is_fish(path: &Path) -> bool {
    path.extension().is_some_and(|e| e == "fish")
}

/// The login profile the block goes in for `shell` (`$SHELL`): fish's `conf.d` file; nushell's
/// `config.nu`; zsh's
/// `$ZDOTDIR/.zprofile` when `ZDOTDIR` is set (zsh reads its files there); else the one
/// setup's PATH step edits (zsh `~/.zprofile`, bash the login file it reads, sh
/// `~/.profile`). Another shell: none.
pub fn profile_for(shell: &str, home: &Path) -> Option<PathBuf> {
    profile_for_with(shell, home, &|k| std::env::var_os(k))
}

/// [`profile_for`] with the environment read through `getenv`.
pub fn profile_for_with(
    shell: &str,
    home: &Path,
    getenv: &dyn Fn(&str) -> Option<OsString>,
) -> Option<PathBuf> {
    if Path::new(shell).file_name()? == "fish" {
        return Some(fish_conf_d(home, getenv).join(FISH_NAME));
    }
    crate::setup::login_profile(shell, home, getenv, &|p| p.exists())
}

/// The files, besides the login profile, that shells read when they are not login shells (the
/// commands coding agents and their harnesses run: `zsh -c`, `bash -i`, a fish): zsh's
/// `.zshenv` (every zsh reads it; in `$ZDOTDIR` when set, and `~/.zshenv` too when it is there:
/// a zsh started without `ZDOTDIR` reads that one alone, as when it is the file that sets it),
/// bash's `~/.bashrc` (interactive bash), fish's `conf.d` snippet (every fish), and nushell's
/// `config.nu`. Each for the login shell `shell`, and for
/// any other of these shells this user has configured (its file or config dir exists).
pub fn env_files_for(shell: &str, home: &Path) -> Vec<PathBuf> {
    env_files_for_with(shell, home, &|k| std::env::var_os(k), &|p| p.exists())
}

/// [`env_files_for`] with the environment read through `getenv` and files told by `exists`.
pub fn env_files_for_with(
    shell: &str,
    home: &Path,
    getenv: &dyn Fn(&str) -> Option<OsString>,
    exists: &dyn Fn(&Path) -> bool,
) -> Vec<PathBuf> {
    let name = Path::new(shell)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("");
    let mut v = Vec::new();
    let zdot = abs_var(getenv, "ZDOTDIR").unwrap_or_else(|| home.to_path_buf());
    let zshenv = zdot.join(".zshenv");
    if name == "zsh" || exists(&zshenv) || exists(&zdot.join(".zshrc")) {
        v.push(zshenv.clone());
    }
    let first = home.join(".zshenv");
    if first != zshenv && exists(&first) {
        v.push(first);
    }
    let bashrc = home.join(".bashrc");
    if name == "bash" || exists(&bashrc) {
        v.push(bashrc);
    }
    let conf_d = fish_conf_d(home, getenv);
    if name != "fish" && conf_d.parent().is_some_and(exists) {
        v.push(conf_d.join(FISH_NAME));
    }
    let nu = nu_config(home, getenv);
    if name != "nu" && nu.parent().is_some_and(exists) {
        v.push(nu);
    }
    v
}

/// Every file a block may be in (uninstall looks in each).
pub fn block_files(home: &Path) -> Vec<PathBuf> {
    block_files_with(home, &|k| std::env::var_os(k))
}

/// [`block_files`] with the environment read through `getenv`.
pub fn block_files_with(home: &Path, getenv: &dyn Fn(&str) -> Option<OsString>) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = [
        ".zprofile",
        ".zshenv",
        ".bashrc",
        ".bash_profile",
        ".bash_login",
        ".profile",
    ]
    .iter()
    .map(|f| home.join(f))
    .collect();
    if let Some(z) = abs_var(getenv, "ZDOTDIR") {
        v.push(z.join(".zprofile"));
        v.push(z.join(".zshenv"));
    }
    for d in [home.join(".config/fish/conf.d"), fish_conf_d(home, getenv)] {
        v.push(d.join(FISH_NAME));
    }
    v.push(nu_config(home, getenv));
    v.push(nu_config(home, &|_| None));
    let mut seen = std::collections::BTreeSet::new();
    v.retain(|p| seen.insert(p.clone()));
    v
}

/// Whether `text` holds the block.
pub fn has_block(text: &str) -> bool {
    text.lines().any(|l| l.trim() == BLOCK_START)
}

/// Whether the login profile of `shell` under `home` ([`profile_for`]) and every file its
/// other shells read ([`env_files_for`]) hold the block; `false` when `shell` has no profile
/// setup knows.
pub fn blocks_in_place(shell: &str, home: &Path) -> bool {
    let has = |p: &Path| std::fs::read_to_string(p).is_ok_and(|t| has_block(&t));
    profile_for(shell, home).as_deref().is_some_and(has)
        && env_files_for(shell, home).iter().all(|f| has(f))
}

/// Whether `mmrc setup` would change what plain cargo runs for login shell `shell`: the cargo
/// link in `bin` (`~/.mmrc/bin`) is not to `mmrc`, or a profile setup can edit lacks the
/// block ([`blocks_in_place`]); on Windows, `bin` is not first on the user's `PATH`.
pub fn shim_pending(bin: &Path, mmrc: &Path, shell: &str) -> bool {
    if !link_is(&link_in(bin, CARGO_LINK), mmrc) {
        return true;
    }
    if cfg!(windows) {
        return !user_path_first(bin);
    }
    let home = bin
        .parent()
        .and_then(Path::parent)
        .unwrap_or(Path::new("/"));
    profile_for(shell, home).is_some() && !blocks_in_place(shell, home)
}

/// The block appended to the profile at `path` unless it is there: `Ok(None)` if it was, else
/// the backup of the file as it was (none if there was no file).
pub fn add_block(path: &Path) -> io::Result<Option<Option<PathBuf>>> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => Some(t),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(e),
    };
    if text.as_deref().is_some_and(has_block) {
        return Ok(None);
    }
    let backup = match &text {
        Some(t) => Some(crate::cargo_config::backup(path, t)?),
        None => None,
    };
    let mut new = text.unwrap_or_default();
    if !new.is_empty() && !new.ends_with('\n') {
        new.push('\n');
    }
    new.push_str(&block_in(path));
    crate::cargo_config::replace(path, &new)?;
    Ok(Some(backup))
}

/// `text` without the block (from [`BLOCK_START`] to [`BLOCK_END`]), if it has one.
/// `Err`: a block's end marker is missing (removing to the end of the file would take the
/// user's lines too); the lines of the block that are there, to be removed by hand.
pub fn without_block(text: &str) -> Option<Result<String, Vec<String>>> {
    if !has_block(text) {
        return None;
    }
    let ours = [SH_LINE, OLD_SH_LINE, FISH_LINE, NU_LINE];
    let mut out = String::new();
    let mut inside: Option<Vec<String>> = None;
    for l in text.split_inclusive('\n') {
        match (l.trim(), &mut inside) {
            // A second block before the first one's end: what is between may be the user's.
            (BLOCK_START, Some(seen)) => return Some(Err(std::mem::take(seen))),
            (BLOCK_START, None) => inside = Some(vec![l.trim_end_matches('\n').to_string()]),
            (BLOCK_END, Some(_)) => inside = None,
            (_, None) => out.push_str(l),
            (t, Some(seen)) => {
                if ours.contains(&t) && seen.len() == 1 {
                    seen.push(l.trim_end_matches('\n').to_string());
                }
            }
        }
    }
    Some(inside.map_or(Ok(out), Err))
}

/// What [`remove_block`] did.
#[derive(Debug, PartialEq, Eq)]
pub enum Removal {
    /// No block there.
    NotThere,
    /// Removed, after this backup.
    Removed(PathBuf),
    /// The end marker is missing: the file is left as it is; these lines are to be removed by
    /// hand.
    Unclosed(Vec<String>),
}

/// The block taken out of the profile at `path`, after a backup. fish's file, left empty, is
/// removed. A block without its end marker leaves the file untouched.
pub fn remove_block(path: &Path) -> io::Result<Removal> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Removal::NotThere),
        Err(e) => return Err(e),
    };
    let rest = match without_block(&text) {
        None => return Ok(Removal::NotThere),
        Some(Err(lines)) => return Ok(Removal::Unclosed(lines)),
        Some(Ok(rest)) => rest,
    };
    let backup = crate::cargo_config::backup(path, &text)?;
    if is_fish(path) && rest.trim().is_empty() {
        std::fs::remove_file(path)?;
    } else {
        crate::cargo_config::replace(path, &rest)?;
    }
    Ok(Removal::Removed(backup))
}

/// Whether `path` (a `PATH` entry, as found) is [`bin_dir`].
pub fn is_bin_dir(entry: &Path, bin: &Path) -> bool {
    entry == bin
        || (entry.canonicalize().ok()).is_some_and(|e| bin.canonicalize().is_ok_and(|b| b == e))
}

/// Whether `PATH` entry `e` names dir `dir`: the same path, its case, a trailing separator and
/// `/` or `\` aside on Windows.
fn same_entry(e: &str, dir: &Path) -> bool {
    let norm = |s: &str| {
        let s = s.trim().trim_end_matches(['/', '\\']);
        if cfg!(windows) {
            s.replace('/', "\\").to_lowercase()
        } else {
            s.to_string()
        }
    };
    !e.trim().is_empty() && norm(e) == norm(&dir.to_string_lossy())
}

/// `value` (a `PATH`, its entries split by `sep`) with `dir` its first entry and in no other
/// place; `None` if it is so already.
pub fn path_with_first(value: &str, dir: &Path, sep: char) -> Option<String> {
    let mut entries: Vec<&str> = value.split(sep).filter(|e| !e.trim().is_empty()).collect();
    if entries.first().is_some_and(|e| same_entry(e, dir))
        && entries.iter().filter(|e| same_entry(e, dir)).count() == 1
    {
        return None;
    }
    entries.retain(|e| !same_entry(e, dir));
    let d = dir.to_string_lossy();
    Some(
        std::iter::once(d.as_ref())
            .chain(entries)
            .collect::<Vec<_>>()
            .join(&sep.to_string()),
    )
}

/// `value` (a `PATH`, its entries split by `sep`) without `dir`; `None` if it has no such
/// entry.
pub fn path_without(value: &str, dir: &Path, sep: char) -> Option<String> {
    let entries: Vec<&str> = value.split(sep).collect();
    if !entries.iter().any(|e| same_entry(e, dir)) {
        return None;
    }
    Some(
        entries
            .into_iter()
            .filter(|e| !same_entry(e, dir) && !e.trim().is_empty())
            .collect::<Vec<_>>()
            .join(&sep.to_string()),
    )
}

/// The registry key of the user's environment (Windows).
pub const USER_ENV_KEY: &str = "Environment";

/// The user's `PATH` as the registry keeps it (Windows: `HKCU\Environment`, `Path`), its
/// variables not expanded, and whether it expands them; `None` if the user has none. Test
/// builds read `MMRC_TEST_USER_PATH`'s file instead, when set. Elsewhere: none.
pub fn user_path() -> std::io::Result<Option<(String, bool)>> {
    #[cfg(feature = "test-hooks")]
    if let Some(f) = std::env::var_os("MMRC_TEST_USER_PATH") {
        return match std::fs::read_to_string(f) {
            Ok(t) => Ok(Some((t, true))),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        };
    }
    #[cfg(windows)]
    {
        use crate::sys::winreg;
        winreg::get(winreg::Hive::User, USER_ENV_KEY, "Path")
    }
    #[cfg(not(windows))]
    {
        Ok(None)
    }
}

/// Set the user's `PATH` ([`user_path`]) and tell running programs (Windows). Elsewhere:
/// `Unsupported`.
pub fn set_user_path(value: &str, expands: bool) -> std::io::Result<()> {
    #[cfg(feature = "test-hooks")]
    if let Some(f) = std::env::var_os("MMRC_TEST_USER_PATH") {
        let _ = expands;
        return std::fs::write(f, value);
    }
    #[cfg(windows)]
    {
        use crate::sys::winreg;
        winreg::set(USER_ENV_KEY, "Path", value, expands)?;
        winreg::environment_changed();
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let _ = (value, expands);
        Err(io::ErrorKind::Unsupported.into())
    }
}

/// Whether the user's `PATH` ([`user_path`]) has `bin` anywhere.
pub fn on_user_path(bin: &Path) -> bool {
    user_path()
        .ok()
        .flatten()
        .is_some_and(|(v, _)| path_without(&v, bin, ';').is_some())
}

/// Whether the user's `PATH` ([`user_path`]) has `bin` first.
pub fn user_path_first(bin: &Path) -> bool {
    user_path()
        .ok()
        .flatten()
        .and_then(|(v, _)| {
            v.split(';')
                .find(|e| !e.trim().is_empty())
                .map(|e| same_entry(e, bin))
        })
        .unwrap_or(false)
}

/// Put `bin` first on the user's `PATH` ([`user_path`]): whether it changed.
pub fn put_first_on_user_path(bin: &Path) -> std::io::Result<bool> {
    let (value, expands) = user_path()?.unwrap_or_else(|| (String::new(), true));
    match path_with_first(&value, bin, ';') {
        Some(v) => set_user_path(&v, expands).map(|()| true),
        None => Ok(false),
    }
}

/// Take `bin` off the user's `PATH` ([`user_path`]): whether it was there.
pub fn take_off_user_path(bin: &Path) -> std::io::Result<bool> {
    let Some((value, expands)) = user_path()? else {
        return Ok(false);
    };
    match path_without(&value, bin, ';') {
        Some(v) => set_user_path(&v, expands).map(|()| true),
        None => Ok(false),
    }
}

/// The `PATH` a program started from the desktop gets now (Windows): the machine's, then the
/// user's ([`user_path`]), the variables in each expanded if the registry says it has them.
/// `None` elsewhere, or if neither can be read.
pub fn new_session_path() -> Option<std::ffi::OsString> {
    #[cfg(windows)]
    {
        use crate::sys::winreg;
        let machine = winreg::get(
            winreg::Hive::Machine,
            r"SYSTEM\CurrentControlSet\Control\Session Manager\Environment",
            "Path",
        )
        .ok()
        .flatten();
        let user = user_path().ok().flatten();
        if machine.is_none() && user.is_none() {
            return None;
        }
        let joined = [machine, user]
            .into_iter()
            .flatten()
            .map(|(v, expands)| if expands { winreg::expand(&v) } else { v })
            .collect::<Vec<_>>()
            .join(";");
        Some(joined.into())
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// The first `cargo` on `path`, and whether it is in [`bin_dir`] `bin` (the shim).
pub fn cargo_on_path(path: &std::ffi::OsStr, bin: &Path) -> Option<(PathBuf, bool)> {
    std::env::split_paths(path).find_map(|e| {
        let c = e.join(crate::sys::fs::exe_name("cargo"));
        crate::sys::fs::is_executable(&c).then(|| (c, is_bin_dir(&e, bin)))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn block_added_once_and_removed() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join(".zprofile");
        std::fs::write(&p, "# mine\nexport X=1").unwrap();
        let b = add_block(&p).unwrap().expect("added");
        assert_eq!(
            std::fs::read_to_string(b.unwrap()).unwrap(),
            "# mine\nexport X=1"
        );
        let text = std::fs::read_to_string(&p).unwrap();
        assert_eq!(text, format!("# mine\nexport X=1\n{}", block(false)));
        assert_eq!(add_block(&p).unwrap(), None);
        assert!(matches!(remove_block(&p).unwrap(), Removal::Removed(_)));
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "# mine\nexport X=1\n");
        assert_eq!(remove_block(&p).unwrap(), Removal::NotThere);
        // fish: a file of its own, created and removed whole.
        let conf_d = d.path().join(".config/fish/conf.d");
        std::fs::create_dir_all(&conf_d).unwrap();
        let f = conf_d.join(FISH_NAME);
        assert_eq!(add_block(&f).unwrap(), Some(None));
        assert_eq!(
            std::fs::read_to_string(&f).unwrap(),
            format!("# >>> mmrc >>>\n{FISH_LINE}\n# <<< mmrc <<<\n")
        );
        remove_block(&f).unwrap();
        assert!(!f.exists());
    }

    /// The files non-login shells read: the login shell's, and those of the other shells
    /// this user has configured; uninstall looks in each.
    #[cfg(unix)]
    #[test]
    fn env_files_cover_every_configured_shell() {
        let home = Path::new("/h");
        let none = |_: &str| None;
        let z = |k: &str| (k == "ZDOTDIR").then(|| OsString::from("/z"));
        let nothing = |_: &Path| false;
        let p = |v: &[&str]| v.iter().map(PathBuf::from).collect::<Vec<_>>();
        assert_eq!(
            env_files_for_with("/bin/zsh", home, &none, &nothing),
            p(&["/h/.zshenv"])
        );
        assert_eq!(
            env_files_for_with("/bin/zsh", home, &z, &nothing),
            p(&["/z/.zshenv"])
        );
        assert_eq!(
            env_files_for_with("/bin/bash", home, &none, &nothing),
            p(&["/h/.bashrc"])
        );
        assert!(env_files_for_with("/bin/fish", home, &none, &nothing).is_empty());
        // A zsh user who also has bash and fish set up gets all three.
        let all = |f: &Path| {
            ["/h/.bashrc", "/h/.config/fish"]
                .iter()
                .any(|x| f == Path::new(x))
        };
        assert_eq!(
            env_files_for_with("/bin/zsh", home, &none, &all),
            p(&[
                "/h/.zshenv",
                "/h/.bashrc",
                &format!("/h/.config/fish/conf.d/{FISH_NAME}")
            ])
        );
        let files = block_files_with(home, &z);
        for f in ["/h/.zshenv", "/z/.zshenv", "/h/.bashrc"] {
            assert!(files.contains(&PathBuf::from(f)), "{f}: {files:?}");
        }
    }

    /// A block whose end marker is gone is not removed (that would take the rest of the
    /// file with it): the file is left as it is and the lines to remove are named.
    #[test]
    fn unclosed_block_left_alone() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join(".zprofile");
        let text = format!(
            "# mine\n{BLOCK_START}\nexport PATH=\"$HOME/.mmrc/bin:$PATH\"\nexport KEEP=1\n"
        );
        std::fs::write(&p, &text).unwrap();
        assert_eq!(
            remove_block(&p).unwrap(),
            Removal::Unclosed(vec![
                BLOCK_START.to_string(),
                "export PATH=\"$HOME/.mmrc/bin:$PATH\"".to_string(),
            ])
        );
        assert_eq!(std::fs::read_to_string(&p).unwrap(), text);
        assert_eq!(std::fs::read_dir(d.path()).unwrap().count(), 1, "no backup");
    }

    /// A block without its end marker, then a whole one: what is between is the user's, and stays.
    #[test]
    fn lines_between_two_blocks_are_kept() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join(".zprofile");
        let whole = block(false);
        let text = format!("{BLOCK_START}\n{SH_LINE}\nexport KEEP=1\n{whole}");
        std::fs::write(&p, &text).unwrap();
        assert_eq!(
            remove_block(&p).unwrap(),
            Removal::Unclosed(vec![BLOCK_START.to_string(), SH_LINE.to_string()])
        );
        assert_eq!(std::fs::read_to_string(&p).unwrap(), text);
    }

    /// A profile that can't be read as text is an error, not one without a block.
    #[test]
    fn a_profile_that_is_not_text_is_told() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join(".zprofile");
        assert_eq!(remove_block(&p).unwrap(), Removal::NotThere);
        let mut bytes = b"# caf\xe9\n".to_vec();
        bytes.extend(block(false).into_bytes());
        std::fs::write(&p, &bytes).unwrap();
        assert!(remove_block(&p).is_err());
        assert_eq!(std::fs::read(&p).unwrap(), bytes);
    }

    /// Where `SHELL` is not set, the password database names the shell.
    #[test]
    fn the_login_shell_without_shell_set() {
        let passwd = || Some(PathBuf::from("/bin/bash"));
        assert_eq!(shell_or(Some("/bin/zsh".into()), passwd), "/bin/zsh");
        assert_eq!(shell_or(Some(String::new()), passwd), "/bin/bash");
        assert_eq!(shell_or(None, passwd), "/bin/bash");
        assert_eq!(shell_or(None, || None), "");
    }

    /// The block puts the dir first once, however many files and nested shells run it, and
    /// first again where something else went before it.
    #[cfg(unix)]
    #[test]
    fn block_adds_the_dir_once() {
        let twice = format!("{0}{0}printf %s \"$PATH\"", block(false));
        let run = |path: &str| {
            let o = std::process::Command::new("/bin/sh")
                .args(["-c", &twice])
                .env("HOME", "/h")
                .env("PATH", path)
                .output()
                .unwrap();
            String::from_utf8(o.stdout).unwrap()
        };
        let once = run("/usr/bin:/bin");
        assert_eq!(once, "/h/.mmrc/bin:/usr/bin:/bin");
        assert_eq!(run(&once), once, "a nested shell");
        assert_eq!(run("/h/.mmrc/bin"), "/h/.mmrc/bin");
        assert_eq!(
            run("/x:/h/.mmrc/bin"),
            "/h/.mmrc/bin:/x:/h/.mmrc/bin",
            "first again"
        );
    }

    #[test]
    fn profile_by_shell() {
        let h = Path::new("/nonexistent-home");
        let none = |_: &str| None;
        let profile_for = |s: &str, h: &Path| profile_for_with(s, h, &none);
        assert_eq!(profile_for("/bin/zsh", h), Some(h.join(".zprofile")));
        assert_eq!(
            profile_for("/usr/local/bin/fish", h),
            Some(h.join(".config/fish/conf.d").join(FISH_NAME))
        );
        assert_eq!(profile_for("/bin/bash", h), Some(h.join(".bash_profile")));
        assert_eq!(profile_for("/bin/tcsh", h), None);
    }

    /// Fish reads `$XDG_CONFIG_HOME/fish` and zsh `$ZDOTDIR` when they are
    /// set (absolute): the block goes where the shell reads it, and uninstall looks there and
    /// in the default places, under both fish names.
    #[cfg(unix)]
    #[test]
    fn profile_follows_xdg_and_zdotdir() {
        let h = Path::new("/h");
        let env = |k: &str| match k {
            "XDG_CONFIG_HOME" => Some("/xdg".into()),
            "ZDOTDIR" => Some("/h/.zsh".into()),
            _ => None,
        };
        assert_eq!(
            profile_for_with("/usr/bin/fish", h, &env),
            Some(PathBuf::from("/xdg/fish/conf.d").join(FISH_NAME))
        );
        assert_eq!(
            profile_for_with("/bin/zsh", h, &env),
            Some(PathBuf::from("/h/.zsh/.zprofile"))
        );
        // Relative or empty: not used, as the shells do.
        let rel = |k: &str| (k == "XDG_CONFIG_HOME" || k == "ZDOTDIR").then(|| "rel".into());
        assert_eq!(
            profile_for_with("/usr/bin/fish", h, &rel),
            Some(h.join(".config/fish/conf.d").join(FISH_NAME))
        );
        assert_eq!(
            profile_for_with("/bin/zsh", h, &rel),
            Some(h.join(".zprofile"))
        );
        let files = block_files_with(h, &env);
        for f in [
            "/h/.zsh/.zprofile",
            "/xdg/fish/conf.d/zz-mmrc.fish",
            "/h/.config/fish/conf.d/zz-mmrc.fish",
            "/h/.zprofile",
        ] {
            assert!(files.contains(&PathBuf::from(f)), "{f}: {files:?}");
        }
        let plain = block_files_with(h, &|_| None);
        assert_eq!(plain.len(), 8, "{plain:?}");
    }

    /// `~/.zshenv` gets the block too when `$ZDOTDIR` is elsewhere: it may be the file that
    /// sets it, and a zsh started without the variable reads no other. One that is not there is
    /// not made.
    #[cfg(unix)]
    #[test]
    fn zsh_without_zdotdir_finds_the_block() {
        let d = tempfile::tempdir().unwrap();
        let h = d.path();
        let zsh = h.join(".config/zsh");
        std::fs::create_dir_all(&zsh).unwrap();
        let env = |k: &str| (k == "ZDOTDIR").then(|| zsh.clone().into_os_string());
        let files = || env_files_for_with("/bin/zsh", h, &env, &|p| p.exists());
        assert_eq!(files(), [zsh.join(".zshenv")]);
        std::fs::write(h.join(".zshenv"), "export ZDOTDIR=~/.config/zsh\n").unwrap();
        assert_eq!(files(), [zsh.join(".zshenv"), h.join(".zshenv")]);
        assert!(block_files_with(h, &env).contains(&h.join(".zshenv")));
    }

    /// nushell's block is in its own syntax, and comes out whole.
    #[cfg(unix)]
    #[test]
    fn nushell_block_goes_in_and_comes_out() {
        let d = tempfile::tempdir().unwrap();
        let xdg = |k: &str| (k == "XDG_CONFIG_HOME").then(|| d.path().as_os_str().to_owned());
        let f = profile_for_with("/usr/bin/nu", Path::new("/h"), &xdg).unwrap();
        assert_eq!(f, d.path().join("nushell/config.nu"));
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(&f, "$env.config.show_banner = false\n").unwrap();
        add_block(&f).unwrap().unwrap();
        let text = std::fs::read_to_string(&f).unwrap();
        assert!(text.contains(line_for("/usr/bin/nu")) && !text.contains(SH_LINE));
        assert!(matches!(remove_block(&f), Ok(Removal::Removed(_))));
        assert_eq!(
            std::fs::read_to_string(&f).unwrap(),
            "$env.config.show_banner = false\n"
        );
    }

    /// Fish sources `conf.d` snippets in name order, and rustup's own
    /// (`rustup.fish`) puts `~/.cargo/bin` first: mmrc's must come after it, and move
    /// `~/.mmrc/bin` to the front (no duplicate in a nested fish).
    #[test]
    fn fish_snippet_runs_after_rustups() {
        let h = Path::new("/nonexistent-home");
        let f = profile_for_with("/usr/local/bin/fish", h, &|_| None).unwrap();
        let name = f.file_name().unwrap().to_str().unwrap();
        assert!(name > "rustup.fish", "{name} is sourced before rustup.fish");
        assert!(
            f.starts_with(h.join(".config/fish/conf.d")),
            "{}",
            f.display()
        );
        assert!(
            block(true).contains("fish_add_path --path --move"),
            "{}",
            block(true)
        );
    }

    /// The `mmrc` command link: made only where nothing runs this mmrc yet. A real binary
    /// (a peer's `cargo install --root ~/.mmrc`) and a path to the same file count as there;
    /// a dangling or stale link does not.
    #[cfg(unix)]
    #[test]
    fn command_link_only_where_missing_or_stale() {
        let d = tempfile::tempdir().unwrap();
        let mmrc = d.path().join("cargo/bin/mmrc");
        std::fs::create_dir_all(mmrc.parent().unwrap()).unwrap();
        std::fs::write(&mmrc, "bin").unwrap();
        let command = d.path().join("home/.mmrc/bin/mmrc");
        assert!(!command_is(&command, &mmrc), "missing");
        ensure_link(&command, &d.path().join("gone/mmrc")).unwrap();
        assert!(!command_is(&command, &mmrc), "dangling");
        ensure_link(&command, &mmrc).unwrap();
        assert!(command_is(&command, &mmrc));
        // mmrc named by the link itself (the service's stable path): no link to itself.
        assert!(command_is(&command, &command));
        std::fs::remove_file(&command).unwrap();
        std::fs::write(&command, "a peer's mmrc").unwrap();
        assert!(command_is(&command, &mmrc), "a real binary is kept");
        assert!(ensure_link(&command, &mmrc).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn links_made_replaced_and_removed() {
        let d = tempfile::tempdir().unwrap();
        let link = d.path().join("bin/mmrc-rustdoc");
        let a = d.path().join("a/mmrc");
        let b = d.path().join("b/mmrc");
        ensure_link(&link, &a).unwrap();
        assert!(link_is(&link, &a));
        ensure_link(&link, &b).unwrap();
        assert!(link_is(&link, &b));
        assert_eq!(std::fs::read_dir(d.path().join("bin")).unwrap().count(), 1);
        assert!(remove_link(&link).unwrap());
        assert!(!remove_link(&link).unwrap());
        // A file of the user's is neither replaced nor removed.
        std::fs::write(&link, "mine").unwrap();
        assert!(ensure_link(&link, &a).is_err());
        assert!(!remove_link(&link).unwrap());
        // A link to something else is not removed.
        std::fs::remove_file(&link).unwrap();
        crate::sys::fs::symlink("/usr/bin/true", &link).unwrap();
        assert!(!remove_link(&link).unwrap());
    }

    #[test]
    fn bin_dir_under_home() {
        let got = bin_dir_with(&|k| (k == "HOME").then(|| "/h".into()));
        assert_eq!(got, Path::new("/h").join(".mmrc").join("bin"));
    }

    /// The user's PATH gets the bin dir first once, and loses only it again.
    #[test]
    fn user_path_entry_first_once_and_removed() {
        let bin = Path::new("/u/.mmrc/bin");
        assert_eq!(
            path_with_first("/c/bin;/s", bin, ';').as_deref(),
            Some("/u/.mmrc/bin;/c/bin;/s")
        );
        assert_eq!(path_with_first("/u/.mmrc/bin;/c/bin", bin, ';'), None);
        assert_eq!(
            path_with_first("/c/bin;/u/.mmrc/bin/;", bin, ';').as_deref(),
            Some("/u/.mmrc/bin;/c/bin")
        );
        assert_eq!(
            path_with_first("", bin, ';').as_deref(),
            Some("/u/.mmrc/bin")
        );
        assert_eq!(
            path_without("/u/.mmrc/bin;/c/bin;/s", bin, ';').as_deref(),
            Some("/c/bin;/s")
        );
        assert_eq!(path_without("/c/bin;/s", bin, ';'), None);
    }

    /// Windows: the links are hard links to mmrc, renewed after mmrc is replaced, and one
    /// that runs is moved aside rather than left.
    #[cfg(windows)]
    #[test]
    fn windows_links_follow_a_replaced_binary() {
        let d = tempfile::tempdir().unwrap();
        let exe = std::env::current_exe().unwrap();
        let mmrc = d.path().join("inst").join("mmrc.exe");
        std::fs::create_dir_all(mmrc.parent().unwrap()).unwrap();
        std::fs::copy(&exe, &mmrc).unwrap();
        let link = link_in(&d.path().join("bin"), CARGO_LINK);
        assert!(link.to_string_lossy().ends_with("cargo.exe"));
        ensure_link(&link, &mmrc).unwrap();
        assert!(link_is(&link, &mmrc));
        assert!(crate::sys::fs::is_mmrc_binary(&link));
        // `cargo install` puts a new binary in place by a rename.
        let new = d.path().join("inst").join("new.exe");
        std::fs::copy(&exe, &new).unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&new)
            .unwrap()
            .set_len(std::fs::metadata(&exe).unwrap().len() + 1)
            .unwrap();
        std::fs::rename(&new, &mmrc).unwrap();
        assert!(!link_is(&link, &mmrc));
        ensure_link(&link, &mmrc).unwrap();
        assert!(link_is(&link, &mmrc));
        let other = d.path().join("bin").join("other.exe");
        std::fs::write(&other, "not mmrc").unwrap();
        assert!(ensure_link(&other, &mmrc).is_err());
        assert!(!remove_link(&other).unwrap());
        assert!(remove_link(&link).unwrap());
        assert!(!link.exists());
    }
}
