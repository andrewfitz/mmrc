//! A stand-in for the real cargo behind mmrc's cargo shim. It appends one line per call to
//! `$FAKE_LOG`: `<argv> | PATH=<PATH> | REAL=<MMRC_REAL_CARGO> | TARGET=<target dir> |
//! CH=<CARGO_HOME> | CHR=<MMRC_CARGO_HOME_REAL> | FILES=<the limit of open files> |
//! PPID=<parent pid, "-" on Windows>`; answers `-V`, `locate-project` and `metadata --no-deps` like cargo; and exits 0. Its version is
//! `$FAKE_CARGO_VERSION` (`none`: it can't say), else the `version` file beside it, else
//! 1.100.0; as `+old`, or under `$FAKE_OLD_DIR`, 1.62.0, which takes no `--config`.

use std::io::Write;
use std::process::exit;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let var = |k: &str| std::env::var(k).unwrap_or_else(|_| "unset".into());
    #[cfg(unix)]
    let ppid = std::os::unix::process::parent_id().to_string();
    #[cfg(windows)]
    let ppid = "-";
    let files = std::process::Command::new("/bin/sh")
        .args(["-c", "ulimit -Sn"])
        .output()
        .map_or("-".into(), |o| {
            String::from_utf8_lossy(&o.stdout).trim().to_string()
        });
    // The slot, as mmrc names it: on the command line, else (an old cargo) in the environment.
    let target = args
        .iter()
        .find_map(|a| a.strip_prefix("build.target-dir="))
        .map_or_else(
            || var("CARGO_TARGET_DIR"),
            |v| v[1..v.len() - 1].to_string(),
        );
    let line = format!(
        "{} | PATH={} | REAL={} | TARGET={} | CH={} | CHR={} | FILES={files} | PPID={ppid}\n",
        args.join(" "),
        var("PATH"),
        var("MMRC_REAL_CARGO"),
        target,
        var("CARGO_HOME"),
        var("MMRC_CARGO_HOME_REAL"),
    );
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(std::env::var_os("FAKE_LOG").unwrap())
        .and_then(|mut f| f.write_all(line.as_bytes()))
        .unwrap();
    let cwd = std::env::current_dir().unwrap();
    let beside = std::env::current_exe().unwrap().with_file_name("version");
    let old_dir = std::env::var_os("FAKE_OLD_DIR").is_some_and(|d| cwd.starts_with(d));
    let version = if old_dir || args.first().is_some_and(|a| a == "+old") {
        "1.62.0".to_string()
    } else {
        std::env::var("FAKE_CARGO_VERSION")
            .or_else(|_| std::fs::read_to_string(beside))
            .unwrap_or_else(|_| "1.100.0".into())
    };
    if args.iter().any(|a| a == "-V") {
        if version == "none" {
            exit(1);
        }
        println!("cargo {version} (fake)");
        return;
    }
    if version == "1.62.0" && args.iter().any(|a| a.starts_with("--config")) {
        eprintln!("error: unexpected argument '--config' found");
        exit(1);
    }
    match args.iter().find(|a| !a.starts_with('+')).map(String::as_str) {
        Some("locate-project") => {
            let manifest = cwd.join("Cargo.toml");
            if !manifest.is_file() {
                exit(101);
            }
            println!("{}", manifest.display());
        }
        Some("metadata") if args.iter().any(|a| a == "--no-deps") => {
            let manifest = args.iter().position(|a| a == "--manifest-path");
            let root = manifest
                .and_then(|i| std::path::Path::new(args.get(i + 1)?).parent())
                .unwrap_or(&cwd);
            let target = std::env::var_os("FAKE_TARGET")
                .map_or_else(|| root.join("target"), std::path::PathBuf::from);
            let target = target.display().to_string().replace('\\', "\\\\");
            println!("{{\"target_directory\":\"{target}\"}}");
        }
        _ => {}
    }
}
