//! A farm upgrade's steps as the upgraded machine runs them, on this OS: its real mmrc is
//! asked, a copy is placed, checked and swapped in, a source tar is unpacked by the real
//! `tar`, and the result answers. Only `cargo` is stood in for (never a real `cargo install`).

use crate::common;

use mmrc::farm::upgrade::{Env, LoginEnv, Runner, Target, platform, run_here, upgrade};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// The stand-in for `cargo`: never run, only named.
const CARGO: &str = "stand-in-cargo";

/// A machine upgrading itself: every step but `cargo` is real, with its state under `home`.
/// `admin` is the platform the admin reports.
struct Here {
    admin: (String, u32),
    home: PathBuf,
    mmrc: PathBuf,
    source: PathBuf,
    steps: Mutex<Vec<String>>,
}

impl Here {
    fn new(home: &Path, admin: (String, u32)) -> Here {
        mmrc::set_build(mmrc::build_info!());
        Here {
            admin,
            home: home.to_path_buf(),
            mmrc: PathBuf::from(env!("CARGO_BIN_EXE_mmrc")),
            source: home.join("source.tar"),
            steps: Mutex::new(Vec::new()),
        }
    }

    /// This machine's state, all under `home`.
    fn isolated(&self) -> Vec<(String, String)> {
        let h = |p: &str| self.home.join(p).display().to_string();
        vec![
            ("HOME".into(), h("")),
            ("CARGO_HOME".into(), h(".cargo")),
            ("MMRC_DIR".into(), h("state")),
            ("MMRC_CONFIG".into(), h("config.toml")),
            ("APPDATA".into(), h("roaming")),
            ("LOCALAPPDATA".into(), h("local")),
            ("XDG_CONFIG_HOME".into(), h("config")),
            ("XDG_CACHE_HOME".into(), h("cache")),
        ]
    }

    fn steps(&self) -> Vec<String> {
        self.steps.lock().unwrap().clone()
    }

    /// What the stand-in `cargo install --path DIR --root ROOT` does: checks the unpacked
    /// source is there, then installs this build's mmrc into ROOT.
    fn cargo(&self, words: &[&str], env: &Env) -> Result<String, String> {
        let after = |flag: &str| {
            let i = words.iter().position(|w| *w == flag).unwrap();
            PathBuf::from(words[i + 1])
        };
        let dir = after("--path");
        let marker = std::fs::read_to_string(dir.join("src").join("marker.txt"))
            .map_err(|e| format!("unpacked source: {e}"))?;
        assert_eq!(marker, "this build's source");
        assert!(
            env.iter()
                .any(|(k, v)| k == "MMRC_BUILD" && v == mmrc::build()),
            "{env:?}"
        );
        let bin = after("--root")
            .join("bin")
            .join(format!("mmrc{}", std::env::consts::EXE_SUFFIX));
        let fresh = bin.with_extension("installing");
        std::fs::copy(&self.mmrc, &fresh).map_err(|e| e.to_string())?;
        std::fs::rename(&fresh, &bin).map_err(|e| e.to_string())?;
        Ok(String::new())
    }
}

impl Runner for Here {
    fn facts(&self, t: Option<&Target>) -> Result<(String, u32), String> {
        Ok(match t {
            None => self.admin.clone(),
            Some(_) => platform(),
        })
    }
    fn login_env(&self, _: &Target) -> Result<LoginEnv, String> {
        Ok(LoginEnv {
            cargo: Some(CARGO.into()),
            ..LoginEnv::default()
        })
    }
    fn run(
        &self,
        _: &Target,
        what: &str,
        words: &[&str],
        env: &Env,
        input: Option<File>,
    ) -> Result<String, String> {
        self.steps.lock().unwrap().push(what.to_string());
        if words[0] == CARGO {
            return self.cargo(words, env);
        }
        let mut all = self.isolated();
        all.extend(env.iter().cloned());
        let said = run_here(what, words, &all, input)?;
        // One of this build would be left as it is.
        Ok(match what {
            "asking its mmrc version" => said.replace(mmrc::build(), "an-older-build"),
            _ => said,
        })
    }
    fn service(&self, _: &Target) -> Result<String, String> {
        Ok(String::new())
    }
    fn own_binary(&self) -> Result<File, String> {
        File::open(&self.mmrc).map_err(|e| e.to_string())
    }
    fn source_tar(&self) -> Result<File, String> {
        File::open(&self.source).map_err(|e| e.to_string())
    }
    fn refresh(&self, _: &Target, _: &Env) -> Result<(), String> {
        self.steps.lock().unwrap().push("refresh".into());
        Ok(())
    }
}

/// A home with an older mmrc installed in its `.cargo/bin`, and a source tar made by the
/// real `tar`.
fn machine(admin: (String, u32)) -> (tempfile::TempDir, Here, Target) {
    let td = tempfile::tempdir().unwrap();
    let here = Here::new(td.path(), admin);
    let bin_dir = td.path().join(".cargo").join("bin");
    std::fs::create_dir_all(&bin_dir).unwrap();
    let bin = bin_dir.join(format!("mmrc{}", std::env::consts::EXE_SUFFIX));
    common::program::copy_program(&here.mmrc, &bin);
    let tree = td.path().join("tree");
    std::fs::create_dir_all(tree.join("src")).unwrap();
    std::fs::write(tree.join("src").join("marker.txt"), "this build's source").unwrap();
    let st = std::process::Command::new("tar")
        .arg("-c")
        .arg("-f")
        .arg(&here.source)
        .arg("-C")
        .arg(&tree)
        .arg("src")
        .status()
        .unwrap();
    assert!(st.success());
    let t = Target {
        host: "member".into(),
        bin: bin.display().to_string(),
        work: td.path().join("state"),
    };
    (td, here, t)
}

fn run(here: &Here, t: &Target) -> Result<String, String> {
    upgrade(
        here,
        t,
        mmrc::build(),
        env!("CARGO_PKG_VERSION"),
        mmrc::remote::proto::PEER_PROTOCOL,
        mmrc::build_time(),
        false,
        &|_| {},
    )
}

/// An admin of this machine's platform: the binary is copied beside the member's, checked,
/// and swapped in; nothing is left beside it.
#[test]
fn an_admin_of_the_same_platform_copies_its_binary() {
    let (_td, here, t) = machine(platform());
    let done = run(&here, &t).unwrap();
    assert!(done.contains("copying"), "{done}");
    let bin = Path::new(&t.bin);
    assert_eq!(
        std::fs::read(bin).unwrap(),
        std::fs::read(&here.mmrc).unwrap()
    );
    let left: Vec<String> = std::fs::read_dir(bin.parent().unwrap())
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("mmrc.new.") || n.starts_with("mmrc.old."))
        .collect();
    assert!(left.is_empty(), "{left:?}");
    let steps = here.steps();
    assert!(
        steps.iter().any(|s| s == "the copy's --version"),
        "{steps:?}"
    );
    assert_eq!(steps.last().unwrap(), "refresh");
}

/// An admin on each other platform (a Mac upgrading a Windows member, a Windows admin
/// upgrading a Mac, either with Linux): its source is unpacked here by the real `tar` and
/// built, the build's mmrc answers, and the unpacked tree is removed.
#[test]
fn an_admin_of_another_platform_sends_its_source() {
    for admin in ["Darwin arm64", "Windows aarch64", "Linux x86_64"] {
        if admin == platform().0 {
            continue;
        }
        let (_td, here, t) = machine((admin.to_string(), 0));
        let done = run(&here, &t).unwrap_or_else(|e| panic!("from {admin}: {e}"));
        assert!(done.contains("source"), "{done}");
        let steps = here.steps();
        assert!(
            steps.iter().any(|s| s == "unpacking this mmrc's source"),
            "{steps:?}"
        );
        assert_eq!(steps.last().unwrap(), "refresh");
        let unpacked: Vec<_> = std::fs::read_dir(&t.work)
            .map(|d| d.flatten().map(|e| e.file_name()).collect())
            .unwrap_or_default();
        assert!(
            !unpacked
                .iter()
                .any(|n| n.to_string_lossy().starts_with("src.")),
            "{unpacked:?}"
        );
    }
}
