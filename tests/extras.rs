//! The tools mmrc installs (`mmrc install`, `auto_install`), end to end with a cargo that puts a
//! script in place of the crate, and a zig from a file.
#![cfg(unix)]

use crate::common;

use common::harness::*;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

struct At {
    _tmp: tempfile::TempDir,
    root: PathBuf,
}

impl At {
    fn new(config: &str) -> At {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        for d in ["state", "ch"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        write_config_in(&root.join("state"), config);
        common::program::script(&root.join("cargo"), INSTALLS);
        At { _tmp: tmp, root }
    }

    fn state(&self) -> PathBuf {
        self.root.join("state")
    }

    fn env(&self, missing: &str) -> Vec<(&'static str, std::ffi::OsString)> {
        vec![
            ("CARGO_HOME", self.root.join("ch").into()),
            ("MMRC_TEST_CARGO", self.root.join("cargo").into()),
            ("MMRC_TEST_EXTRAS", missing.into()),
            ("RUSTFLAGS", "--cfg theirs".into()),
            ("MMRC_AUTOSTART", "0".into()),
        ]
    }

    /// `mmrc <args>` where `missing` are missing until installed.
    fn mmrc(&self, missing: &str, args: &[&str]) -> Command {
        let mut c = rf(&self.state(), args);
        c.envs(self.env(missing));
        c
    }

    /// The `cargo install`s run, one line each.
    fn installs(&self) -> Vec<String> {
        let log = std::fs::read_to_string(self.root.join("ch/installs")).unwrap_or_default();
        log.lines().map(String::from).collect()
    }

    fn config(&self) -> String {
        std::fs::read_to_string(config_in(&self.state())).unwrap()
    }
}

/// A cargo whose `install --locked --root R C` puts a program there that says its arguments;
/// `cargo-xwin` fails to build.
const INSTALLS: &str = "#!/bin/sh
echo \"$5 flags=$RUSTFLAGS\" >> \"$4/installs\"
if [ \"$5\" = cargo-xwin ]; then
  echo 'error: could not compile `x`' >&2
  echo 'more' >&2
  exit 101
fi
mkdir -p \"$4/bin\"
printf '#!/bin/sh\\necho \"ran $*\"\\n' > \"$4/bin/$5\"
chmod +x \"$4/bin/$5\"
";

fn said(c: &mut Command) -> (Option<i32>, String, String) {
    let o = run(c, "mmrc");
    (o.status.code(), text(&o.stdout), text(&o.stderr))
}

/// Shown, and installed only once the user says so; then nothing is missing.
#[test]
fn what_is_missing_is_shown_then_installed() {
    let a = At::new("cores = 2\n");
    let missing = "cargo-nextest,cargo-xwin";
    let (code, out, _) = said(&mut a.mmrc(missing, &["install", "--dry-run", "--auto"]));
    assert_eq!(code, Some(0), "{out}");
    assert!(
        out.contains("> cargo install --locked cargo-nextest"),
        "{out}"
    );
    let (code, _, err) = said(&mut a.mmrc(missing, &["install"]));
    assert_eq!(code, Some(1));
    assert!(err.contains("add --yes"), "{err}");
    assert_eq!(a.installs(), Vec::<String>::new());
    assert_eq!(a.config(), "cores = 2\n");

    let (code, out, _) = said(&mut a.mmrc(missing, &["install", "nextest", "--yes"]));
    assert_eq!(code, Some(0), "{out}");
    assert_eq!(
        a.installs(),
        ["cargo-nextest flags="],
        "not the build's flags"
    );
    let (code, out, _) = said(&mut a.mmrc(missing, &["install", "nextest"]));
    assert_eq!(
        (code, out.as_str()),
        (Some(0), "mmrc install: nothing is missing\n")
    );

    // One that fails says why, and `--auto` holds for the next.
    let (code, _, err) = said(&mut a.mmrc(missing, &["install", "--yes", "--auto"]));
    assert_eq!(code, Some(1));
    assert!(err.contains("could not compile `x`"), "{err}");
    assert_eq!(a.config(), "auto_install = true\ncores = 2\n");
    let (_, out, _) = said(&mut a.mmrc("cargo-nextest", &["uninstall", "--dry-run"]));
    assert!(out.contains("cargo uninstall cargo-nextest"), "{out}");
}

/// A command whose program is missing: with `auto_install` it is installed and the command runs;
/// without, one line says how to get it. An install that failed is not tried at each command.
#[test]
fn a_command_gets_the_program_it_needs() {
    let a = At::new("");
    let (_, _, err) = said(&mut a.mmrc("cargo-nextest", &["cargo", "nextest", "list"]));
    assert!(
        err.contains("`mmrc install cargo-nextest` adds it"),
        "{err}"
    );
    assert_eq!(a.installs(), Vec::<String>::new());

    let a = At::new("auto_install = true\n");
    let (code, out, err) = said(&mut a.mmrc("cargo-nextest", &["cargo", "nextest", "list"]));
    assert_eq!(
        (code, out.as_str()),
        (Some(0), "ran nextest list\n"),
        "{err}"
    );
    assert!(
        err.contains("installing cargo-nextest, which this needs"),
        "{err}"
    );
    for _ in 0..2 {
        let (_, _, err) = said(&mut a.mmrc("cargo-xwin", &["cargo", "xwin", "build"]));
        assert!(err.contains("could not compile `x`"), "{err}");
    }
    assert_eq!(a.installs().len(), 2, "{:?}", a.installs());
}

/// Where only cargo's own dir has cargo (a service's or a plain ssh's `PATH`), what `mmrc cargo`
/// runs finds cargo and rustc: the cross tools look for them on `PATH`.
#[test]
fn a_bare_path_gets_cargos_dir() {
    let a = At::new("");
    let bin = a.root.join("ch/bin");
    std::fs::create_dir_all(&bin).unwrap();
    common::program::script(&bin.join("cargo"), "#!/bin/sh\necho \"path $PATH\"\n");
    let path = |path: &str| {
        let mut c = a.mmrc("", &["cargo", "tree"]);
        c.env("PATH", path);
        said(&mut c).1
    };
    let bare = path("/usr/bin:/bin");
    assert!(bare.contains(&format!("/bin:{}", bin.display())), "{bare}");
    let there = path(&format!("{}:/usr/bin:/bin", bin.display()));
    assert_eq!(there.matches(&*bin.to_string_lossy()).count(), 1, "{there}");
}

/// The daemon installs what is missing once `auto_install` is on, also when it is turned on while
/// it runs; what failed does not keep the rest from coming.
#[test]
fn the_daemon_installs_in_the_background() {
    let a = At::new("cores = 2\nmin_free_bytes = 0\nfarm_port = 0\n");
    let dir = a.state();
    let env = a.env("cargo-nextest,cargo-xwin");
    let env: Vec<_> = env.iter().map(|(k, v)| (*k, v.as_os_str())).collect();
    let mut d = start_daemon_with(Path::new(BIN), &dir, &dir.join("daemon.sock"), &dir, &env);
    let (code, ..) = said(&mut a.mmrc("", &["install", "--auto"]));
    assert_eq!(code, Some(0));
    let deadline = Instant::now() + Duration::from_secs(120);
    while a.installs().len() < 2 || !a.root.join("ch/bin/cargo-nextest").exists() {
        assert!(
            Instant::now() < deadline,
            "never: {:?}\n{}",
            a.installs(),
            d.log()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = run(&mut rf(&dir, &["stop"]), "mmrc stop");
    if let Some(c) = &mut d.child {
        let _ = c.wait();
    }
}

/// Zig comes whole and only if it is the one it should be.
#[test]
fn zig_is_checked_before_it_is_used() {
    let a = At::new("");
    let from = a.root.join("zig-some-1");
    std::fs::create_dir_all(from.join("lib")).unwrap();
    std::fs::write(from.join("zig"), "zig").unwrap();
    let archive = a.root.join("zig-some-1.tar.gz");
    ok(
        Command::new("tar")
            .arg("-C")
            .arg(&a.root)
            .arg("-czf")
            .arg(&archive)
            .arg("zig-some-1"),
        "tar",
    );
    let sha = sha256_hex(&std::fs::read(&archive).unwrap());
    let install = |sha: &str| {
        let mut c = a.mmrc("zig,python-zig,ziglang", &["install", "zig", "--yes"]);
        c.env(
            "MMRC_TEST_ZIG",
            format!("file://{} {sha}", archive.display()),
        );
        said(&mut c)
    };
    let there = || -> Vec<String> {
        (std::fs::read_dir(a.state().join("tools"))
            .unwrap()
            .flatten())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("zig"))
        .collect()
    };
    let (code, _, err) = install(&"0".repeat(64));
    assert_eq!(code, Some(1));
    assert!(err.contains("is not the zig it should be"), "{err}");
    assert_eq!(there(), Vec::<String>::new());
    let (code, out, err) = install(&sha);
    assert_eq!(code, Some(0), "{out}\n{err}");
    let got = there();
    assert_eq!(got.len(), 1, "{got:?}");
    assert!(a.state().join("tools").join(&got[0]).join("lib").is_dir());
}
