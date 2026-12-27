//! The per-user service on Windows: a Task Scheduler task in this user's own task folder,
//! started at logon, which needs no administrator rights. Task Scheduler is also the service
//! manager a wrapper asks for a daemon on demand: a process it starts is outside cargo's job
//! object, which ends every process of a build when cargo exits.
//!
//! A task carries no environment, so the daemon's ([`super::daemon_env`]) goes in a file the
//! task names: `mmrc daemon --env-file <file>`.
//!
//! Windows can't replace a running program's file, so the daemon runs from a copy of mmrc in
//! the state dir ([`running_copy`]): `cargo install` can replace the installed one while the
//! daemon runs. The task's process starts the copy and exits; a daemon is stopped through its
//! socket.

use crate::config;
use anyhow::Context;
use std::path::{Path, PathBuf};

/// The service's task.
pub const TASK: &str = "\\mmrc\\daemon";
/// The task prefix of a daemon a wrapper asked for without a service: [`ondemand_task`] adds
/// the socket's tag.
pub const ONDEMAND_TASK: &str = "\\mmrc\\ondemand";
/// The option `mmrc daemon` reads its environment from ([`read_env_file`]).
pub const ENV_FILE_ARG: &str = "--env-file";
/// Set to `1` in the service task's environment: its daemon is the service's.
pub const SERVICE_TASK_ENV: &str = "MMRC_SERVICE_TASK";
/// The installed binary a daemon running from a copy ([`running_copy`]) was copied from.
pub const INSTALLED_EXE_ENV: &str = "MMRC_INSTALLED_EXE";

/// Where the service's files are: `<home>\AppData\Local\mmrc\service`.
pub fn service_dir() -> PathBuf {
    crate::fsutil::home_dir().join("AppData\\Local\\mmrc\\service")
}

/// The service's task definition as written (its UTF-8 copy; the task itself is in Task
/// Scheduler).
pub fn service_file() -> PathBuf {
    service_dir().join("daemon.xml")
}

/// The environment file the service's daemon reads.
fn service_env_file() -> PathBuf {
    service_dir().join("daemon.env")
}

/// The on-demand task of `socket`: one per socket, as on launchd.
pub fn ondemand_task(socket: &Path) -> String {
    format!("{ONDEMAND_TASK}-{}", super::socket_tag(socket))
}

/// The on-demand task's definition for `paths`: `<dir>\<ONDEMAND_DIR>\daemon.xml`.
pub fn ondemand_definition(paths: &config::Paths) -> PathBuf {
    ondemand_file(paths, "daemon.xml")
}

/// `<dir>\<ONDEMAND_DIR>\<file>` of the on-demand daemon of `paths`.
fn ondemand_file(paths: &config::Paths, file: &str) -> PathBuf {
    paths.dir.join(super::ONDEMAND_DIR).join(file)
}

/// The account the task runs as: this user's SID (on Windows), else `DOMAIN\user` from the
/// environment.
fn user_id() -> Option<String> {
    #[cfg(windows)]
    if let Some(sid) = crate::sys::windows::own_sid_text() {
        return Some(sid);
    }
    let user = std::env::var("USERNAME").ok().filter(|u| !u.is_empty())?;
    Some(match std::env::var("USERDOMAIN") {
        Ok(d) if !d.is_empty() => format!("{d}\\{user}"),
        _ => user,
    })
}

/// A command-line argument quoted for `CommandLineToArgvW`.
fn quote(arg: &str) -> String {
    if !arg.is_empty() && !arg.contains([' ', '\t', '"']) {
        return arg.to_string();
    }
    let mut out = String::from("\"");
    let mut slashes = 0;
    for c in arg.chars() {
        match c {
            '\\' => slashes += 1,
            '"' => {
                out.push_str(&"\\".repeat(slashes * 2 + 1));
                out.push('"');
                slashes = 0;
                continue;
            }
            _ => {}
        }
        if c != '\\' {
            out.push_str(&"\\".repeat(slashes));
            slashes = 0;
            out.push(c);
        }
    }
    out.push_str(&"\\".repeat(slashes * 2));
    out.push('"');
    out
}

/// The task definition: run `exe daemon --env-file <env_file>` as this user, interactively
/// (no stored password), at logon when `at_logon`, never stopped for running long or on battery,
/// one instance at a time, at normal priority (5; a task's default, 7, is below it, behind the
/// test binaries and programs of the builds that wait for the daemon).
pub fn task_xml(exe: &Path, env_file: &Path, at_logon: bool) -> String {
    let x = super::xml_escape;
    let user = user_id();
    let trigger = match (&user, at_logon) {
        (Some(u), true) => format!(
            "  <Triggers>\n    <LogonTrigger>\n      <Enabled>true</Enabled>\n      \
             <UserId>{}</UserId>\n    </LogonTrigger>\n  </Triggers>\n",
            x(u)
        ),
        (None, true) => "  <Triggers>\n    <LogonTrigger>\n      <Enabled>true</Enabled>\n    \
                         </LogonTrigger>\n  </Triggers>\n"
            .to_string(),
        (_, false) => String::new(),
    };
    let principal_user = user.as_ref().map_or(String::new(), |u| {
        format!("      <UserId>{}</UserId>\n", x(u))
    });
    let args = format!(
        "daemon {ENV_FILE_ARG} {}",
        quote(&env_file.display().to_string())
    );
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-16\"?>\n\
         <Task version=\"1.2\" xmlns=\"http://schemas.microsoft.com/windows/2004/02/mit/task\">\n\
         \x20 <RegistrationInfo>\n\
         \x20   <Description>mmrc daemon: the shared Rust compile cache</Description>\n\
         \x20 </RegistrationInfo>\n\
         {trigger}\
         \x20 <Principals>\n\
         \x20   <Principal id=\"Author\">\n\
         {principal_user}\
         \x20     <LogonType>InteractiveToken</LogonType>\n\
         \x20     <RunLevel>LeastPrivilege</RunLevel>\n\
         \x20   </Principal>\n\
         \x20 </Principals>\n\
         \x20 <Settings>\n\
         \x20   <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>\n\
         \x20   <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>\n\
         \x20   <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>\n\
         \x20   <AllowHardTerminate>true</AllowHardTerminate>\n\
         \x20   <StartWhenAvailable>true</StartWhenAvailable>\n\
         \x20   <RunOnlyIfNetworkAvailable>false</RunOnlyIfNetworkAvailable>\n\
         \x20   <IdleSettings>\n\
         \x20     <StopOnIdleEnd>false</StopOnIdleEnd>\n\
         \x20     <RestartOnIdle>false</RestartOnIdle>\n\
         \x20   </IdleSettings>\n\
         \x20   <AllowStartOnDemand>true</AllowStartOnDemand>\n\
         \x20   <Enabled>true</Enabled>\n\
         \x20   <Hidden>false</Hidden>\n\
         \x20   <RunOnlyIfIdle>false</RunOnlyIfIdle>\n\
         \x20   <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>\n\
         \x20   <Priority>5</Priority>\n\
         \x20 </Settings>\n\
         \x20 <Actions Context=\"Author\">\n\
         \x20   <Exec>\n\
         \x20     <Command>{}</Command>\n\
         \x20     <Arguments>{}</Arguments>\n\
         \x20   </Exec>\n\
         \x20 </Actions>\n\
         </Task>\n",
        x(&exe.display().to_string()),
        x(&args),
    )
}

/// The `<Command>` of a definition [`task_xml`] wrote.
pub fn task_program(text: &str) -> Option<PathBuf> {
    let v = text.split("<Command>").nth(1)?.split("</Command>").next()?;
    Some(PathBuf::from(super::xml_unescape(v)))
}

/// The `<Arguments>` of a definition [`task_xml`] wrote, split as `CommandLineToArgvW` would
/// (quotes and backslashes).
pub fn task_args(text: &str) -> Vec<String> {
    let Some(v) = text
        .split("<Arguments>")
        .nth(1)
        .and_then(|t| t.split("</Arguments>").next())
    else {
        return Vec::new();
    };
    split_args(&super::xml_unescape(v))
}

/// A Windows command line split into arguments.
pub fn split_args(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let (mut quoted, mut any, mut slashes) = (false, false, 0usize);
    for c in line.chars() {
        match c {
            '\\' => {
                slashes += 1;
                continue;
            }
            '"' => {
                cur.push_str(&"\\".repeat(slashes / 2));
                if slashes % 2 == 1 {
                    cur.push('"');
                } else {
                    quoted = !quoted;
                    any = true;
                }
                slashes = 0;
                continue;
            }
            _ => {}
        }
        cur.push_str(&"\\".repeat(slashes));
        slashes = 0;
        if c.is_whitespace() && !quoted {
            if any || !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
            any = false;
        } else {
            cur.push(c);
        }
    }
    cur.push_str(&"\\".repeat(slashes));
    if any || !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// The environment file's text: `KEY=value` lines.
pub fn env_text(env: &[(String, String)]) -> String {
    env.iter().map(|(k, v)| format!("{k}={v}\n")).collect()
}

/// Set this process's environment from `path` ([`env_text`]), and mark it started by the task
/// (`MMRC_AUTOSTART=1`). Must run before any thread exists.
pub fn read_env_file(path: &Path) -> std::io::Result<()> {
    set_env_from(path)?;
    // SAFETY: called first in `mmrc daemon`, before this process starts any thread.
    unsafe { std::env::set_var(super::AUTOSTART_ENV, "1") };
    Ok(())
}

/// Set this process's environment from `path` ([`env_text`]). Must run before any thread
/// exists.
pub fn set_env_from(path: &Path) -> std::io::Result<()> {
    let text = std::fs::read_to_string(path)?;
    // SAFETY: called first in `mmrc daemon` and `mmrc menubar`, before any thread starts.
    unsafe {
        for line in text.lines() {
            if let Some((k, v)) = line.split_once('=')
                && !k.is_empty()
            {
                std::env::set_var(k, v);
            }
        }
    }
    Ok(())
}

/// `def` as a file `schtasks /XML` reads: UTF-16LE with a byte-order mark.
fn utf16(def: &str) -> Vec<u8> {
    let mut b = vec![0xFF, 0xFE];
    for u in def.encode_utf16() {
        b.extend_from_slice(&u.to_le_bytes());
    }
    b
}

/// Run `schtasks` (a fake under the test hooks, [`super::manager`]); `Err` carries its output.
fn schtasks(args: &[&str]) -> anyhow::Result<()> {
    super::run("schtasks", args)
}

/// Register task `name` from `def` (replacing one of that name).
fn register(name: &str, def: &str, at: &Path) -> anyhow::Result<()> {
    let tmp = at.with_extension("utf16.xml");
    std::fs::write(&tmp, utf16(def))?;
    let tmp_s = tmp.display().to_string();
    let r = schtasks(&["/Create", "/TN", name, "/XML", &tmp_s, "/F"]);
    let _ = std::fs::remove_file(&tmp);
    r
}

/// The files of the service's definition: the task definition and its environment.
pub fn definition(exe: &Path) -> anyhow::Result<Vec<(PathBuf, String)>> {
    let mut env = super::daemon_env(&|k| std::env::var_os(k)).map_err(anyhow::Error::msg)?;
    env.push((SERVICE_TASK_ENV.to_string(), "1".to_string()));
    Ok(vec![
        (service_env_file(), env_text(&env)),
        (service_file(), task_xml(exe, &service_env_file(), true)),
    ])
}

/// The socket the installed service's daemon listens on: its environment's `MMRC_SOCKET`, else
/// the state dir's default socket.
pub fn installed_socket() -> Option<PathBuf> {
    let text = std::fs::read_to_string(service_env_file()).ok()?;
    let get = |k: &str| {
        text.lines()
            .find_map(|l| l.strip_prefix(k)?.strip_prefix('='))
            .map(PathBuf::from)
    };
    get("MMRC_SOCKET").or_else(|| get("MMRC_DIR").map(|d| d.join("daemon.sock")))
}

/// Whether Task Scheduler has the service's task.
pub fn loaded() -> bool {
    if super::dry_run() {
        return config::paths().dir.join(super::DRY_LOADED).exists();
    }
    std::process::Command::new(super::manager("schtasks"))
        .args(["/Query", "/TN", TASK])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Whether a daemon answers on `paths`' socket (under the test dry run, always).
pub fn answers(paths: &config::Paths) -> bool {
    super::dry_run() || crate::cli::control(&paths.socket, crate::protocol::Control::Status).is_ok()
}

/// Install (or reinstall) the task and start its daemon now.
pub fn install(exe: &Path) -> anyhow::Result<()> {
    let paths = config::paths();
    let dry = super::dry_run();
    config::create_state_dir(&paths.dir)?;
    let files = definition(exe)?;
    // Only the binary changed under a registered task: no new registration. Its daemon sees
    // the binary replaced, drains and runs the task again on it: one restart.
    let unchanged = files
        .iter()
        .all(|(f, body)| std::fs::read_to_string(f).is_ok_and(|t| t == *body));
    if unchanged && loaded() {
        // Task Scheduler restarts nothing, so the task of a daemon that died is there too. A
        // second daemon ends at the first one's lock.
        if !answers(&paths) {
            schtasks(&["/Run", "/TN", TASK])?;
            println!("mmrc: started the {TASK} task: no daemon answered");
            // Registered all the same: it starts at the next logon.
            if let Err(e) = wait_answering(&paths.socket, super::SETTLE) {
                println!("mmrc: warning: {e:#}");
            }
        }
        std::fs::write(paths.dir.join(super::STAMP), super::binary_stamp(exe))?;
        println!(
            "mmrc: the service's definition is unchanged: not reloaded. Its daemon restarts \
             on {} by itself",
            exe.display()
        );
        return Ok(());
    }
    if !dry {
        // A daemon a wrapper asked for on demand: the service takes over from it.
        let _ = schtasks(&["/Delete", "/TN", &ondemand_task(&paths.socket), "/F"]);
    }
    let loaded = (|| {
        stop_daemon(&paths)?;
        for (file, body) in &files {
            if let Some(parent) = file.parent() {
                std::fs::create_dir_all(parent)
                    .with_context(|| format!("creating {}", parent.display()))?;
            }
            std::fs::write(file, body).with_context(|| format!("writing {}", file.display()))?;
            println!("mmrc: wrote {}", file.display());
            if dry {
                print!("{body}");
            }
        }
        if dry {
            println!("mmrc: dry run: no schtasks");
            std::fs::write(paths.dir.join(super::DRY_LOADED), "")?;
            return anyhow::Ok(());
        }
        let (_, def) = files.last().expect("the task definition");
        register(TASK, def, &service_file())?;
        schtasks(&["/Run", "/TN", TASK])?;
        match wait_answering(&paths.socket, super::SETTLE) {
            Ok(()) => {
                println!("mmrc: registered and started the {TASK} task (Task Scheduler, at logon)")
            }
            // Not run without a desktop session (over ssh), say: it starts at the next logon.
            Err(e) => println!(
                "mmrc: warning: registered the {TASK} task (Task Scheduler, at logon), but {e:#}"
            ),
        }
        anyhow::Ok(())
    })();
    if let Err(e) = loaded {
        let _ = std::fs::remove_file(service_file());
        let _ = std::fs::remove_file(paths.dir.join(super::STAMP));
        // The task an earlier install registered would start a daemon with no environment file:
        // one that can't be removed keeps it.
        if !dry && self::loaded() && schtasks(&["/Delete", "/TN", TASK, "/F"]).is_err() {
            return Err(e.context(admins_task()));
        }
        let _ = std::fs::remove_file(service_env_file());
        return Err(e);
    }
    std::fs::write(paths.dir.join(super::STAMP), super::binary_stamp(exe))?;
    Ok(())
}

/// Stop the daemon on `paths`' socket, if one runs: asked through the socket
/// ([`super::stop_autostarted`]); one that refuses (another build of mmrc) ended by its pid.
fn stop_daemon(paths: &config::Paths) -> anyhow::Result<()> {
    let Err(e) = super::stop_autostarted(paths, super::SETTLE) else {
        return Ok(());
    };
    let Some(pid) = crate::cli::lock_holder_pid(&paths.dir) else {
        return Err(e);
    };
    crate::sys::terminate(pid)?;
    if !crate::daemon::server::wait_daemon_lock_free(&paths.dir, super::SETTLE) {
        anyhow::bail!(
            "the daemon (pid {pid}) still runs after {:?}",
            super::SETTLE
        );
    }
    println!("mmrc: stopped the running daemon (pid {pid})");
    Ok(())
}

/// Wait until a daemon answers on `socket`: the task's process starts it, then exits. An error
/// if none did within `limit`.
fn wait_answering(socket: &Path, limit: std::time::Duration) -> anyhow::Result<()> {
    let started = std::time::Instant::now();
    loop {
        let Err(e) = crate::cli::control(socket, crate::protocol::Control::Status) else {
            return Ok(());
        };
        if started.elapsed() >= limit {
            anyhow::bail!("no daemon answered within {} s: {e}", limit.as_secs());
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

/// Remove the task (ending its daemon) and its files.
pub fn uninstall() -> anyhow::Result<()> {
    let file = service_file();
    if super::dry_run() {
        println!("mmrc: dry run: no schtasks");
    } else {
        let paths = config::paths();
        if super::serves(&paths.socket)
            && let Err(e) = stop_daemon(&paths)
        {
            eprintln!("mmrc: stopping the daemon: {e:#}");
        }
        let _ = schtasks(&["/End", "/TN", TASK]);
        match schtasks(&["/Delete", "/TN", TASK, "/F"]) {
            Ok(()) => println!("mmrc: removed the {TASK} task"),
            // It starts the daemon at the next logon: its files stay with it.
            Err(e) if loaded() => return Err(e.context(admins_task())),
            Err(_) => {}
        }
    }
    let _ = std::fs::remove_file(service_env_file());
    match std::fs::remove_file(&file) {
        Ok(()) => println!("mmrc: removed {}", file.display()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            println!("mmrc: no service installed ({} absent)", file.display());
        }
        Err(e) => return Err(e.into()),
    }
    // Each only if empty: the default state dir is the outer one.
    let dir = service_dir();
    let _ = std::fs::remove_dir(&dir);
    if let Some(outer) = dir.parent() {
        let _ = std::fs::remove_dir(outer);
    }
    Ok(())
}

/// Why Task Scheduler keeps the task, and what to do.
fn admins_task() -> String {
    format!(
        "the {TASK} task cannot be changed from here: one registered from an administrator's \
         terminal takes one to change or remove. Run this again there"
    )
}

/// Start the service's daemon again: the running one stopped through its socket, then the task
/// run.
pub fn restart() -> anyhow::Result<()> {
    if super::dry_run() {
        println!("mmrc: dry run: no schtasks");
        return Ok(());
    }
    let paths = config::paths();
    stop_daemon(&paths)?;
    let _ = schtasks(&["/End", "/TN", TASK]);
    schtasks(&["/Run", "/TN", TASK])?;
    wait_answering(&paths.socket, super::SETTLE)
}

/// The dir of the copies the daemon runs from: `<state dir>\bin`.
fn copies_dir(paths: &config::Paths) -> PathBuf {
    paths.dir.join("bin")
}

/// The file name of the copy the daemon runs from, in [`copies_dir`].
pub const DAEMON_COPY: &str = "mmrc-daemon.exe";

/// The program the daemon of `paths` runs from: `<state dir>\bin\mmrc-daemon.exe`, the same
/// path whichever mmrc it is a copy of, so a firewall rule can name it
/// ([`crate::firewall`]).
pub fn daemon_program(paths: &config::Paths) -> PathBuf {
    let p = copies_dir(paths).join(DAEMON_COPY);
    std::path::absolute(&p).unwrap_or(p)
}

/// The digest of file `p`'s bytes.
fn digest_of(p: &Path) -> std::io::Result<blake3::Hash> {
    Ok(blake3::hash(&std::fs::read(p)?))
}

/// Where the daemon of the task runs from: `None` if this process runs from a copy in
/// [`copies_dir`] already; else [`daemon_program`], a copy of this binary. A copy of another
/// binary there is replaced: removed, or when a daemon still runs from it (Windows lets a
/// running program's file be renamed, not removed) renamed aside to `mmrc-old-<n>.exe`. Old
/// copies no daemon runs from are removed.
pub fn running_copy() -> std::io::Result<Option<PathBuf>> {
    let exe = std::env::current_exe()?;
    let paths = config::paths();
    let dir = copies_dir(&paths);
    let canon = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    if exe.parent().map(canon) == Some(canon(&dir)) {
        return Ok(None);
    }
    let digest = digest_of(&exe)?;
    let copy = daemon_program(&paths);
    std::fs::create_dir_all(&dir)?;
    if digest_of(&copy).ok() != Some(digest) {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        if copy.exists() && std::fs::remove_file(&copy).is_err() {
            let aside = dir.join(format!("mmrc-old-{}-{nanos}.exe", std::process::id()));
            std::fs::rename(&copy, &aside)?;
        }
        let tmp = dir.join(format!("mmrc-{}-{nanos}.tmp", std::process::id()));
        std::fs::copy(&exe, &tmp)?;
        if let Err(e) = std::fs::rename(&tmp, &copy) {
            let _ = std::fs::remove_file(&tmp);
            if digest_of(&copy).ok() != Some(digest) {
                return Err(e);
            }
        }
    }
    for e in std::fs::read_dir(&dir)?.flatten() {
        let p = e.path();
        if p != copy
            && p.file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with("mmrc-"))
        {
            // A copy a daemon runs from can't be removed: it stays.
            let _ = std::fs::remove_file(&p);
        }
    }
    Ok(Some(copy))
}

/// After the service's daemon ended: run the task again if the binary it was copied from has
/// changed since, so the new binary's daemon serves the farm without waiting for a build.
pub fn rerun_if_replaced() {
    if std::env::var_os(SERVICE_TASK_ENV).is_none_or(|v| v != "1") {
        return;
    }
    let Some(installed) = std::env::var_os(INSTALLED_EXE_ENV).filter(|p| !p.is_empty()) else {
        return;
    };
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let (Ok(theirs), Ok(mine)) = (digest_of(Path::new(&installed)), digest_of(&exe)) else {
        return;
    };
    if theirs != mine {
        let _ = schtasks(&["/Run", "/TN", TASK]);
    }
}

/// Run `copy` with this process's arguments, apart from this process (no console, outside its
/// job when the job allows it), and leave it running.
pub fn start_copy(copy: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use windows_sys::Win32::System::Threading::{
            CREATE_BREAKAWAY_FROM_JOB, CREATE_NEW_PROCESS_GROUP, DETACHED_PROCESS,
        };
        let exe = std::env::current_exe()?;
        let installed = crate::sys::fs::simplified(&exe.canonicalize().unwrap_or(exe));
        let spawn = |flags: u32| {
            std::process::Command::new(copy)
                .args(std::env::args_os().skip(1))
                .env(INSTALLED_EXE_ENV, &installed)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .creation_flags(flags)
                .spawn()
        };
        let flags = DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP;
        crate::spawn::std_handles_not_inherited();
        spawn(flags | CREATE_BREAKAWAY_FROM_JOB)
            .or_else(|_| spawn(flags))
            .map(drop)
    }
    #[cfg(not(windows))]
    {
        let _ = copy;
        Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
    }
}

/// Ask Task Scheduler for a daemon on `paths`' socket: the service's task when it serves that
/// socket, else this socket's own on-demand task (registered, without a trigger, then run).
pub fn ask(paths: &config::Paths, exe: &Path, env: &[(String, String)]) -> std::io::Result<()> {
    // A test build asks only the test's fake service manager, never Task Scheduler.
    #[cfg(feature = "test-hooks")]
    if std::env::var_os("MMRC_TEST_LAUNCHCTL").is_none_or(|v| v.is_empty()) {
        return Err(std::io::Error::other(
            "test build without MMRC_TEST_LAUNCHCTL",
        ));
    }
    // What schtasks starts inherits none of our std handles, nor our caller's pipes.
    #[cfg(windows)]
    crate::spawn::std_handles_not_inherited();
    let to_io = |e: anyhow::Error| std::io::Error::other(format!("{e:#}"));
    if super::serves(&paths.socket) && !super::dry_run() {
        return schtasks(&["/Run", "/TN", TASK]).map_err(to_io);
    }
    let env_file = ondemand_file(paths, "daemon.env");
    let def_file = ondemand_definition(paths);
    std::fs::create_dir_all(paths.dir.join(super::ONDEMAND_DIR))?;
    std::fs::write(&env_file, env_text(env))?;
    let def = task_xml(exe, &env_file, false);
    std::fs::write(&def_file, &def)?;
    let name = ondemand_task(&paths.socket);
    register(&name, &def, &def_file).map_err(to_io)?;
    schtasks(&["/Run", "/TN", &name]).map_err(to_io)
}

/// `mmrc uninstall`: the on-demand task of `paths` ended and removed, and its files. `Ok(true)`
/// if its definition was there.
pub fn uninstall_ondemand(paths: &config::Paths) -> anyhow::Result<bool> {
    if super::dry_run() {
        println!("mmrc: dry run: no schtasks");
    } else {
        let name = ondemand_task(&paths.socket);
        let _ = schtasks(&["/End", "/TN", &name]);
        let _ = schtasks(&["/Delete", "/TN", &name, "/F"]);
    }
    let _ = std::fs::remove_file(ondemand_file(paths, "daemon.env"));
    let def = ondemand_definition(paths);
    match std::fs::remove_file(&def) {
        Ok(()) => {
            println!("mmrc: removed {}", def.display());
            Ok(true)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

/// The hidden fake service manager's `schtasks` verbs (test builds): `/Create ... /XML <file>`
/// starts the task's program at once (as launchd starts a job at load), `/Run`, `/End`,
/// `/Delete` and `/Query` succeed. Returns the program and arguments to start, if any.
#[cfg(feature = "test-hooks")]
pub fn fake_schtasks(args: &[String]) -> Option<Result<Vec<String>, String>> {
    let verb = args.first()?.as_str();
    if !verb.starts_with('/') {
        return None;
    }
    if verb != "/Create" {
        return Some(Ok(Vec::new()));
    }
    let xml = args
        .iter()
        .position(|a| a == "/XML")
        .and_then(|i| args.get(i + 1));
    let Some(xml) = xml else {
        return Some(Err("no /XML".into()));
    };
    let bytes = match std::fs::read(xml) {
        Ok(b) => b,
        Err(e) => return Some(Err(format!("{xml}: {e}"))),
    };
    let units: Vec<u16> = bytes
        .get(2..)
        .unwrap_or_default()
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| u16::from_le_bytes(*c))
        .collect();
    let text = String::from_utf16_lossy(&units);
    let Some(program) = task_program(&text) else {
        return Some(Err("no <Command>".into()));
    };
    let mut out = vec![program.display().to_string()];
    out.extend(task_args(&text));
    Some(Ok(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The wait for the task's daemon ends with an error when none came up.
    #[test]
    fn a_daemon_that_never_answers_is_an_error() {
        use crate::protocol::{ControlReply, ServerMsg};
        let d = tempfile::tempdir().unwrap();
        let sock = d.path().join("d.sock");
        let e = wait_answering(&sock, std::time::Duration::from_millis(200)).unwrap_err();
        assert!(e.to_string().contains("no daemon answered"), "{e}");
        let ok = ServerMsg::Control(ControlReply::Done);
        crate::cli::fake::daemon(&sock, Some(ok));
        wait_answering(&sock, std::time::Duration::from_secs(60)).unwrap();
    }

    #[test]
    fn quoting_round_trips() {
        for a in [
            "plain",
            "with space",
            "C:\\dir with space\\",
            "q\"uote",
            "",
            "a\\\\b",
        ] {
            assert_eq!(split_args(&quote(a)), vec![a.to_string()], "{a:?}");
        }
        assert_eq!(
            split_args("daemon --env-file \"C:\\a b\\daemon.env\""),
            ["daemon", "--env-file", "C:\\a b\\daemon.env"]
        );
    }

    #[test]
    fn task_names_its_program_and_environment() {
        let def = task_xml(
            Path::new("C:\\Users\\u\\.cargo\\bin\\mmrc.exe"),
            Path::new("C:\\Users\\u\\AppData\\Local\\mmrc\\service\\daemon.env"),
            true,
        );
        assert!(def.contains("<LogonTrigger>"));
        assert_eq!(
            task_program(&def),
            Some(PathBuf::from("C:\\Users\\u\\.cargo\\bin\\mmrc.exe"))
        );
        assert_eq!(
            task_args(&def),
            [
                "daemon",
                ENV_FILE_ARG,
                "C:\\Users\\u\\AppData\\Local\\mmrc\\service\\daemon.env"
            ]
        );
        let ondemand = task_xml(Path::new("m.exe"), Path::new("e"), false);
        assert!(!ondemand.contains("Trigger"));
        // Builds wait for the daemon: 4 to 6 are the normal priority class, 7 the one below.
        for d in [&def, &ondemand] {
            assert!(d.contains("<Priority>5</Priority>"), "{d}");
        }
    }

    #[test]
    fn env_file_round_trips() {
        let env = vec![
            ("MMRC_DIR".to_string(), "C:\\x y\\mmrc".to_string()),
            ("A".to_string(), "b=c".to_string()),
        ];
        let text = env_text(&env);
        let back: Vec<(String, String)> = text
            .lines()
            .filter_map(|l| l.split_once('='))
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        assert_eq!(back, env);
    }
}
