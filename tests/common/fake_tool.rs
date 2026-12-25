//! The Windows stand-in for setup's fake `rustup`, `rustc` proxy and `cargo` (see
//! `common::fakes`): one program, compiled by the tests, that acts as the tool its own file name
//! names. It reads `fake.conf` beside itself: `dir=` (its machine's fakes dir, where
//! `calls.log` is), `sysroot=` (the toolchain installs link), `bin=` (what `cargo install`
//! copies) and `host=`. A link is a directory junction.

use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

struct Conf {
    dir: PathBuf,
    sysroot: PathBuf,
    bin: PathBuf,
    host: String,
}

fn conf(exe: &Path) -> Conf {
    let text = std::fs::read_to_string(exe.with_file_name("fake.conf")).expect("fake.conf");
    let get = |k: &str| {
        text.lines()
            .find_map(|l| l.strip_prefix(k)?.strip_prefix('='))
            .unwrap_or_default()
            .to_string()
    };
    Conf {
        dir: get("dir").into(),
        sysroot: get("sysroot").into(),
        bin: get("bin").into(),
        host: get("host"),
    }
}

fn log(c: &Conf, tool: &str, args: &[String]) {
    use std::io::Write;
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(c.dir.join("calls.log"))
        .unwrap();
    writeln!(f, "{tool} {}", args.join(" ")).unwrap();
}

/// `$RUSTUP_HOME`, else `<home>\.rustup`.
fn rustup_home() -> PathBuf {
    if let Some(r) = std::env::var_os("RUSTUP_HOME").filter(|v| !v.is_empty()) {
        return r.into();
    }
    let home = std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .or_else(|| std::env::var_os("USERPROFILE"))
        .unwrap_or_default();
    PathBuf::from(home).join(".rustup")
}

/// `p` with `\` separators only: `cmd` takes a `/` for a switch.
fn backslashed(p: &Path) -> PathBuf {
    PathBuf::from(p.to_string_lossy().replace('/', "\\"))
}

/// A junction at `link` to dir `target`.
fn junction(target: &Path, link: &Path) -> bool {
    let cmd = std::env::var_os("SystemRoot")
        .map(|r| PathBuf::from(r).join("System32").join("cmd.exe"))
        .unwrap_or_else(|| "cmd.exe".into());
    Command::new(cmd)
        .args(["/d", "/c", "mklink", "/J"])
        .arg(backslashed(link))
        .arg(backslashed(target))
        .stdout(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn full(c: &Conf, t: &str) -> String {
    let named = ["-apple-darwin", "-linux-gnu", "-linux-musl", "-windows-msvc", "-windows-gnu"];
    if named.iter().any(|s| t.ends_with(s)) {
        t.to_string()
    } else {
        format!("{t}-{}", c.host)
    }
}

fn default_of(r: &Path) -> Option<String> {
    std::fs::read_to_string(r.join("fake-default"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn rustup(c: &Conf, args: &[String]) -> u8 {
    log(c, "rustup", args);
    let r = rustup_home();
    let a: Vec<&str> = args.iter().map(String::as_str).collect();
    match a.as_slice() {
        ["--version", ..] => println!("rustup 1.28.2 (fake)"),
        ["toolchain", "install", t, ..] => {
            let t = full(c, t);
            let mine = c.dir.join(format!("toolchain-{t}"));
            let src = if mine.exists() { mine } else { c.sysroot.clone() };
            let dst = r.join("toolchains").join(&t);
            std::fs::create_dir_all(r.join("toolchains")).unwrap();
            if !dst.exists() && !junction(&src, &dst) {
                return 1;
            }
        }
        ["toolchain", "list", ..] => {
            let d = default_of(&r);
            let mut names: Vec<String> = std::fs::read_dir(r.join("toolchains"))
                .into_iter()
                .flatten()
                .flatten()
                .filter(|e| e.path().exists())
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            if names.is_empty() {
                println!("no installed toolchains");
            }
            for t in names {
                if Some(&t) == d.as_ref() {
                    println!("{t} (default)");
                } else {
                    println!("{t}");
                }
            }
        }
        ["target", "add", rest @ ..] => {
            let mut tc = default_of(&r).unwrap_or_default();
            let mut targets = Vec::new();
            let mut it = rest.iter();
            while let Some(x) = it.next() {
                if *x == "--toolchain" {
                    tc = it.next().map(|s| s.to_string()).unwrap_or_default();
                } else {
                    targets.push(*x);
                }
            }
            let t = full(c, &tc);
            if c.dir.join("target-add.hold").exists() {
                std::fs::write(c.dir.join("target-add.started"), "").unwrap();
                while !c.dir.join("target-add.go").exists() {
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
            }
            for x in targets {
                let std_dir = c.dir.join("targets").join(x);
                if !std_dir.is_dir() {
                    eprintln!("error: no std for {x}");
                    return 1;
                }
                let lib = r.join("toolchains").join(&t).join("lib").join("rustlib");
                std::fs::create_dir_all(&lib).unwrap();
                let dst = lib.join(x);
                let _ = std::fs::remove_dir(&dst);
                if !junction(&std_dir, &dst) {
                    return 1;
                }
            }
        }
        ["default"] => match default_of(&r) {
            Some(d) => println!("{d} (default)"),
            None => {
                eprintln!("error: no default toolchain configured");
                return 1;
            }
        },
        ["default", t, ..] => {
            std::fs::create_dir_all(&r).unwrap();
            std::fs::write(r.join("fake-default"), format!("{}\n", full(c, t))).unwrap();
        }
        _ => return 1,
    }
    0
}

fn rustc(args: &[String]) -> u8 {
    let r = rustup_home();
    let Some(d) = default_of(&r) else {
        eprintln!("rustc proxy: no default toolchain");
        return 1;
    };
    let real = r.join("toolchains").join(d).join("bin").join("rustc.exe");
    match Command::new(real).args(args).status() {
        Ok(s) => s.code().unwrap_or(1) as u8,
        Err(e) => {
            eprintln!("rustc proxy: {e}");
            1
        }
    }
}

fn cargo(c: &Conf, args: &[String]) -> u8 {
    log(c, "cargo", args);
    if args.first().map(String::as_str) != Some("install") {
        return 1;
    }
    let Some(root) = args
        .windows(2)
        .find(|w| w[0] == "--root")
        .map(|w| PathBuf::from(&w[1]))
    else {
        return 1;
    };
    let bin = root.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    match std::fs::copy(&c.bin, bin.join("mmrc.exe")) {
        Ok(_) => 0,
        Err(_) => 1,
    }
}

fn main() -> ExitCode {
    let exe = std::env::current_exe().unwrap();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let name = exe
        .file_stem()
        .unwrap()
        .to_string_lossy()
        .to_ascii_lowercase();
    let c = conf(&exe);
    let code = match name.as_str() {
        "rustup" => rustup(&c, &args),
        "rustc" => rustc(&args),
        "cargo" => cargo(&c, &args),
        other => {
            eprintln!("fake tool: unknown name {other}");
            1
        }
    };
    ExitCode::from(code)
}
