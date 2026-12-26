//! Sets `BUILD_IDENTITY`, this build's identity: `$MMRC_BUILD` if set, else
//! `git describe --always --dirty --abbrev=12 --long` in a git checkout, else (or if git fails) the
//! package version. Sets `BUILD_TARGET_TRIPLE`, the target triple the binary is built for.
//! Sets `BUILD_WIRE`, a hash of every source file that defines what goes over a socket or to
//! disk (serde derives and big-endian codecs), comments and test modules left out. Sets
//! `BUILD_TIME`, seconds since the epoch: `$MMRC_BUILD_TIME` if set, else the commit's time
//! in a clean git checkout, else (a published package) when its version was released
//! (`Cargo.toml`'s `package.metadata.released`: every machine that compiles it says the same),
//! else the time of this build. None is named `MMRC_*`: mmrc never
//! ships its own variables to a peer, so a compile of mmrc itself could not run there.

use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    // The target this binary is built for: the host triple it runs on (what
    // `std::env::consts` can't spell, such as musl, armv7 gnueabihf, i686 or riscv64gc).
    let target = std::env::var("TARGET").expect("set by cargo");
    println!("cargo:rustc-env=BUILD_TARGET_TRIPLE={target}");
    delay_frameworks();
    let dir = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").expect("set by cargo"));
    println!("cargo:rerun-if-changed={}", dir.join("src").display());
    println!("cargo:rustc-env=BUILD_WIRE={:016x}", wire(&dir.join("src")));
    println!("cargo:rerun-if-env-changed=MMRC_BUILD_TIME");
    let time = std::env::var("MMRC_BUILD_TIME")
        .ok()
        .and_then(|t| t.trim().parse::<u64>().ok())
        .or_else(|| commit_time(&dir))
        .or_else(|| released(&dir))
        .unwrap_or_else(now);
    println!("cargo:rustc-env=BUILD_TIME={time}");
    // An explicit identity wins: `mmrc setup --source` builds a `git archive` tree (no
    // `.git`) on a peer, and passes the build it was archived from.
    println!("cargo:rerun-if-env-changed=MMRC_BUILD");
    if let Some(b) = std::env::var("MMRC_BUILD").ok().filter(|b| !b.is_empty()) {
        println!("cargo:rustc-env=BUILD_IDENTITY={b}");
        return;
    }
    let version = std::env::var("CARGO_PKG_VERSION").expect("set by cargo");
    let build = if dir.join(".git").exists() {
        watch_git(&dir);
        // `--long`: `<tag>-0-g<hash>` at a tag too, never the bare tag (setup reads the commit
        // from it).
        git(
            &dir,
            &["describe", "--always", "--dirty", "--abbrev=12", "--long"],
        )
        .unwrap_or(version)
    } else {
        version
    };
    println!("cargo:rustc-env=BUILD_IDENTITY={build}");
}

/// On macOS, have the system's frameworks load when they are first used, not as the program
/// starts: cargo starts `mmrc` once per crate, and the wrapper uses none of them. A role that
/// asks for their classes loads them in `main`. Only where the linker knows how.
fn delay_frameworks() {
    let var = |k: &str| std::env::var(k).unwrap_or_default();
    println!("cargo:rerun-if-env-changed=RUSTC_LINKER");
    if !cfg!(target_os = "macos")
        || var("CARGO_CFG_TARGET_OS") != "macos"
        || var("CARGO_ENCODED_RUSTFLAGS").contains("fuse-ld")
    {
        return;
    }
    let args: Vec<String> = [
        "AppKit",
        "Foundation",
        "CoreFoundation",
        "IOKit",
        "Network",
        "Security",
    ]
    .iter()
    .map(|f| format!("-Wl,-delay_framework,{f}"))
    .collect();
    let Some(out) = std::env::var_os("OUT_DIR").map(PathBuf::from) else {
        return;
    };
    let source = out.join("empty.c");
    let linker = Some(var("RUSTC_LINKER")).filter(|l| !l.is_empty());
    let knows = std::fs::write(&source, "int main(void) { return 0; }\n").is_ok()
        && Command::new(linker.as_deref().unwrap_or("cc"))
            .arg(&source)
            .arg("-o")
            .arg(out.join("empty"))
            .args(&args)
            .output()
            .is_ok_and(|o| o.status.success());
    if knows {
        for a in args {
            println!("cargo:rustc-link-arg-bin=mmrc={a}");
        }
    }
}

/// Rerun when what `git describe --dirty` reports can change: the commit
/// (HEAD, the branch it names, which a commit, reset or pull moves without touching HEAD,
/// packed refs and HEAD's reflog), and whether the tree is dirty (the index, and the sources
/// this package builds from). Only existing paths are named: cargo reruns every time for a
/// missing one.
fn watch_git(dir: &Path) {
    // A worktree's `.git` is a file naming its own git dir (HEAD, index, its reflog); branches
    // live in the common dir. Both are printed relative to `dir`, or absolute.
    let Some(git_dir) = git(dir, &["rev-parse", "--git-dir"]).map(|d| dir.join(d)) else {
        return;
    };
    let common = git(dir, &["rev-parse", "--git-common-dir"])
        .map_or_else(|| git_dir.clone(), |d| dir.join(d));
    let mut watched = vec![
        git_dir.join("HEAD"),
        git_dir.join("index"),
        git_dir.join("logs/HEAD"),
        common.join("packed-refs"),
        // The reftable ref format keeps every ref here.
        common.join("reftable"),
        dir.join("src"),
        dir.join("Cargo.toml"),
        dir.join("Cargo.lock"),
    ];
    if let Some(branch) = git(dir, &["symbolic-ref", "-q", "HEAD"]) {
        watched.push(common.join(branch));
    }
    for p in watched.iter().filter(|p| p.exists()) {
        println!("cargo:rerun-if-changed={}", p.display());
    }
}

/// The commit's time, in a git checkout without uncommitted changes.
fn commit_time(dir: &Path) -> Option<u64> {
    if !dir.join(".git").exists() {
        return None;
    }
    let dirty = git(dir, &["status", "--porcelain", "--untracked-files=no"]).is_some();
    if dirty {
        return None;
    }
    git(dir, &["log", "-1", "--format=%ct"])?.parse().ok()
}

/// When the version of the package at `dir` was released, for one with no git checkout.
fn released(dir: &Path) -> Option<u64> {
    if dir.join(".git").exists() {
        return None;
    }
    println!(
        "cargo:rerun-if-changed={}",
        dir.join("Cargo.toml").display()
    );
    let version = std::env::var("CARGO_PKG_VERSION").ok()?;
    let toml = std::fs::read_to_string(dir.join("Cargo.toml")).ok()?;
    let at = toml.split_once("[package.metadata.released]")?.1;
    let (name, time) = at.trim_start().lines().next()?.split_once('=')?;
    (name.trim().trim_matches('"') == version).then(|| time.trim().parse().ok())?
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// FNV-1a over the wire-defining files under `src`, in path order: each file's path (with `/`
/// between its parts on every OS) and its lines, without comment lines and from its test module
/// (`#[cfg(test)]` or `#[cfg(all(test, unix))]`) on.
fn wire(src: &Path) -> u64 {
    let mut files = Vec::new();
    rust_files(src, &mut files);
    files.sort();
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mut eat = |b: &[u8]| {
        for &x in b {
            h ^= u64::from(x);
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
    };
    for f in files {
        let Ok(text) = std::fs::read_to_string(&f) else {
            continue;
        };
        let wire = ["Serialize", "Deserialize", "to_be_bytes", "from_be_bytes"];
        if !wire.iter().any(|w| text.contains(w)) {
            continue;
        }
        let rel: Vec<String> = (f.strip_prefix(src).unwrap_or(&f).components())
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect();
        eat(rel.join("/").as_bytes());
        let mut lines = text.lines().map(str::trim).peekable();
        while let Some(l) = lines.next() {
            let test_cfg = l == "#[cfg(test)]" || l == "#[cfg(all(test, unix))]";
            if test_cfg && lines.peek().is_some_and(|n| n.starts_with("mod tests")) {
                break;
            }
            if l.is_empty() || l.starts_with("//") {
                continue;
            }
            eat(l.as_bytes());
            eat(b"\n");
        }
    }
    h
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            rust_files(&p, out);
        } else if p.extension().is_some_and(|x| x == "rs") {
            out.push(p);
        }
    }
}

/// `git <args>` in `dir`: its trimmed stdout, if it succeeded and printed something.
fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .ok()
        .filter(|o| o.status.success())?;
    let s = String::from_utf8(out.stdout).ok()?.trim().to_string();
    (!s.is_empty()).then_some(s)
}
