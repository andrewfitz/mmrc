//! Fake `rustup`, `rustc` proxy and `cargo install` for setup tests on Windows, where setup
//! looks for each as `<name>.exe` (on `PATH`, then in cargo's bin dir) and takes a dir as
//! rustup's proxies when its `rustc.exe` and `rustup.exe` are one file. Each is a hard link to
//! one program (`fake_tool.rs`, compiled once per test run with the real `rustc`) that acts as
//! the tool its file name names, as the Unix fakes do (`fakes.rs`); a toolchain install is a
//! directory junction. Every fake appends its argv to `<dir>/calls.log`.
//!
//! Brew, the login shell, `sysctl` and `sudo` have no Windows counterpart: the methods that
//! set them up only write the files the Unix fakes would read.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

/// One machine's fakes: `cargo.exe` in `dir`; `rustup.exe` and its `rustc.exe` proxy in
/// `dir\libexec`. Its `PATH` is [`Fakes::path`]: `dir`, then the Windows system dirs.
pub struct Fakes {
    pub dir: PathBuf,
}

/// The compiled fake, shared by every test of this run.
fn fake_exe() -> &'static Path {
    static EXE: OnceLock<PathBuf> = OnceLock::new();
    EXE.get_or_init(|| super::program::compiled(include_str!("fake_tool.rs")))
}

/// `tool.exe` in `dir`: a hard link to the fake (a copy where none can be made), with the
/// fake's `fake.conf` from `conf_dir` beside it.
fn place(dir: &Path, tool: &str, conf_dir: &Path) {
    std::fs::create_dir_all(dir).unwrap();
    let to = dir.join(format!("{tool}.exe"));
    if std::fs::hard_link(fake_exe(), &to).is_err() {
        std::fs::copy(fake_exe(), &to).unwrap();
    }
    let conf = dir.join("fake.conf");
    if !conf.exists() {
        std::fs::copy(conf_dir.join("fake.conf"), conf).unwrap();
    }
}

/// The Windows dirs every `PATH` here holds: the system's, never a Rust tool.
fn system_path() -> Vec<PathBuf> {
    let root =
        PathBuf::from(std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into()));
    vec![
        root.join("System32"),
        root.clone(),
        root.join("System32\\Wbem"),
        root.join("System32\\WindowsPowerShell\\v1.0"),
    ]
}

impl Fakes {
    /// Fakes in `root` whose installs all link `local_sysroot` (a copy of a real sysroot) and
    /// whose `cargo install` copies `bin`.
    pub fn new(root: &Path, local_sysroot: &Path, bin: &Path) -> Fakes {
        let dir = root.to_path_buf();
        std::fs::create_dir_all(dir.join("libexec")).unwrap();
        let out = Command::new(local_sysroot.join("bin/rustc.exe"))
            .arg("-vV")
            .output()
            .unwrap();
        let vv = String::from_utf8(out.stdout).unwrap();
        let host = vv
            .lines()
            .find_map(|l| l.strip_prefix("host: "))
            .unwrap_or_else(|| panic!("no host in {vv}"))
            .to_string();
        std::fs::write(
            dir.join("fake.conf"),
            format!(
                "dir={}\nsysroot={}\nbin={}\nhost={host}\n",
                dir.display(),
                local_sysroot.display(),
                bin.display()
            ),
        )
        .unwrap();
        place(&dir, "cargo", &dir);
        for tool in ["rustup", "rustc"] {
            place(&dir.join("libexec"), tool, &dir);
        }
        Fakes { dir }
    }

    /// The `PATH` of this machine: the fakes, then the system's dirs.
    pub fn path(&self) -> String {
        std::env::join_paths(std::iter::once(self.dir.clone()).chain(system_path()))
            .unwrap()
            .into_string()
            .unwrap()
    }

    /// Every call logged so far, as `<tool> <args>`.
    pub fn calls(&self) -> Vec<String> {
        std::fs::read_to_string(self.dir.join("calls.log"))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    /// `<home>\.cargo\bin\{rustup, rustc}.exe`: the fake rustup and a proxy.
    pub fn install_rustup(&self, home: &Path) {
        let bin = home.join(".cargo/bin");
        for tool in ["rustup", "rustc"] {
            place(&bin, tool, &self.dir);
        }
    }

    /// What the Unix fake `sysctl` would report for `k`.
    pub fn set_sysctl(&self, k: &str, v: u32) {
        let d = self.dir.join("sysctl.d");
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join(k), format!("{v}\n")).unwrap();
    }

    /// What the Unix fake `sudo` would have installed as `name`: never anything here.
    pub fn installed(&self, name: &str) -> Option<String> {
        std::fs::read_to_string(self.dir.join("installed").join(name)).ok()
    }
}
