//! What links programs for another platform on this machine: the tools that are here, or the one
//! [`crate::extras`] adds.

use crate::extras::{XWIN, ZIGBUILD};
use crate::platforms::runs_natively;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

/// How cargo builds for a target of another platform here.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Tool {
    /// Cargo alone does: the toolchain or the system's own linker knows the target.
    Cargo,
    /// Cargo with this linker, a C compiler for the target.
    Linker(String),
    /// This program in cargo's place, which brings the target's linker and C library
    /// (`cargo-zigbuild`, `cargo-xwin`).
    Instead(&'static str),
    /// Nothing here does; this one of [`crate::extras::NAMES`] would.
    Lacks(&'static str),
    /// Nothing here does: what would, in words.
    Missing(String),
}

/// What Debian's `gcc-multilib` and Arch's `lib32-glibc` bring to link 32-bit programs.
const LIBS_32: &str = "/usr/lib32/crt1.o";

/// The [`Tool`] for `target` on a machine of host `host`, where `has` says whether a program is
/// on `PATH`: a C compiler for that target before a tool that brings its own.
pub fn tool(target: &str, host: &str, has: &dyn Fn(&str) -> bool) -> Tool {
    let apple = |t: &str| t.contains("-apple-");
    if runs_natively(host, target) || apple(target) && apple(host) {
        return Tool::Cargo;
    }
    let zig = || has("cargo-zigbuild") && (has("zig") || has("python-zig") || has("ziglang"));
    if target.ends_with("-windows-msvc") {
        return if has("cargo-xwin") {
            Tool::Instead(XWIN)
        } else if host.ends_with("-windows-msvc") {
            // Visual Studio's tools for the other CPU: rustc finds them.
            Tool::Cargo
        } else {
            Tool::Lacks(XWIN)
        };
    }
    if target.contains("-windows-gnu") {
        return if has(&mingw(target)) {
            Tool::Cargo
        } else if zig() {
            Tool::Instead(ZIGBUILD)
        } else {
            Tool::Lacks(ZIGBUILD)
        };
    }
    if !target.contains("-linux-") {
        return Tool::Missing(format!(
            "a linker for it: `[target.{target}] linker = \"…\"` in .cargo/config.toml"
        ));
    }
    // The system's own compiler, where its 32-bit libraries are installed.
    let x86 =
        (target.starts_with("i686-") || target.starts_with("i586-")) && target.ends_with("-gnu");
    if x86 && host.starts_with("x86_64-") && host.contains("-linux-") && has(LIBS_32) {
        return Tool::Cargo;
    }
    let compilers = compilers(target, host);
    if let Some(cc) = compilers.iter().find(|c| has(c)) {
        return Tool::Linker(cc.clone());
    }
    if zig() {
        Tool::Instead(ZIGBUILD)
    } else {
        Tool::Lacks(ZIGBUILD)
    }
}

/// The C compiler rustc itself looks for to link for Windows GNU target `target`.
fn mingw(target: &str) -> String {
    let arch = target.split('-').next().unwrap_or_default();
    let cc = if target.ends_with("llvm") {
        "clang"
    } else {
        "gcc"
    };
    format!("{arch}-w64-mingw32-{cc}")
}

/// The `PATH` for a cargo that builds for `target` with `tool`: with the dir of its compiler
/// last where [`find`] has that in a dir not on `PATH`, as rustc looks there alone.
pub fn path_for(tool: &Tool, target: &str) -> Option<OsString> {
    let cc = match tool {
        Tool::Linker(l) => l.clone(),
        Tool::Cargo if target.contains("-windows-gnu") => mingw(target),
        _ => return None,
    };
    let path = std::env::var_os("PATH").unwrap_or_default();
    with_dir_of(&find(&cc)?, &path)
}

/// `path` with the dir of `program` last; `None`: it is on it already.
fn with_dir_of(program: &Path, path: &OsStr) -> Option<OsString> {
    let dir = program.parent()?;
    let mut dirs: Vec<PathBuf> = std::env::split_paths(path).collect();
    if dirs.iter().any(|d| d == dir) {
        return None;
    }
    dirs.push(dir.to_path_buf());
    std::env::join_paths(dirs).ok()
}

/// The names a C compiler for Linux target `target` goes by: Debian's, and those that spell the
/// triple out.
fn compilers(target: &str, host: &str) -> Vec<String> {
    let mut parts = target.splitn(4, '-');
    let (arch, _, _, env) = (parts.next(), parts.next(), parts.next(), parts.next());
    let (Some(arch), Some(env)) = (arch, env) else {
        return Vec::new();
    };
    let gnu = match arch {
        a if a.starts_with("riscv64") => "riscv64",
        a if a.starts_with("arm") || a.starts_with("thumb") => "arm",
        "i586" => "i686",
        a => a,
    };
    let mut out = vec![
        format!("{gnu}-linux-{env}-gcc"),
        format!("{gnu}-unknown-linux-{env}-gcc"),
    ];
    if arch != gnu {
        out.push(format!("{arch}-linux-{env}-gcc"));
        out.push(format!("{arch}-unknown-linux-{env}-gcc"));
    }
    let same_cpu = host.split('-').next() == Some(arch) && host.contains("-linux-");
    if env == "musl" && same_cpu {
        out.push("musl-gcc".into());
    }
    out
}

/// Whether program `p` is on this machine ([`find`]).
pub fn is_here(p: &str) -> bool {
    find(p).is_some()
}

/// Where program `p` is: a path, or a name on `PATH` (or among cargo's own programs).
pub fn find(p: &str) -> Option<PathBuf> {
    all(p).into_iter().next()
}

/// Where the newest of the programs named `p` is: an old `cargo-zigbuild` can be before a new one
/// on `PATH`, and does not know the linker flags of a new Rust.
pub fn find_newest(p: &str) -> Option<PathBuf> {
    let mut found = all(p);
    if found.len() > 1 {
        // Of two alike the first on `PATH`.
        found.sort_by_key(|f| std::cmp::Reverse(version(f)));
    }
    found.into_iter().next()
}

/// The numbers `program --version` prints first, `1.20.3` as `[1, 20, 3]`.
fn version(program: &Path) -> Vec<u32> {
    let out = std::process::Command::new(program)
        .arg("--version")
        .stdin(std::process::Stdio::null())
        .output();
    let text = out.map(|o| String::from_utf8_lossy(&o.stdout).into_owned());
    numbers(&text.unwrap_or_default())
}

fn numbers(text: &str) -> Vec<u32> {
    (text.split_whitespace())
        .find(|w| w.starts_with(|c: char| c.is_ascii_digit()))
        .map(|w| w.split('.').map_while(|n| n.parse().ok()).collect())
        .unwrap_or_default()
}

/// Homebrew's programs: a service's `PATH` may not have them.
fn brews() -> Option<[PathBuf; 2]> {
    // A test sees only what its `PATH` has.
    (cfg!(target_os = "macos") && !cfg!(feature = "test-hooks"))
        .then(|| ["/opt/homebrew/bin", "/usr/local/bin"].map(PathBuf::from))
}

/// Every program [`find`] could mean, the one it takes first.
fn all(p: &str) -> Vec<PathBuf> {
    let at = Path::new(p);
    if at.components().count() > 1 {
        return Vec::from_iter(at.is_file().then(|| at.to_path_buf()));
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    let exe = crate::sys::fs::exe_name(p);
    // Cargo finds its subcommands there whatever the `PATH`.
    let installed = crate::fetch::real_cargo_home(&crate::fetch::env).join("bin");
    let mut seen = std::collections::HashSet::new();
    std::env::split_paths(&path)
        .chain(p.starts_with("cargo-").then_some(installed))
        .chain((p == "zig").then(crate::extras::zig_dir))
        .chain(brews().into_iter().flatten())
        .flat_map(|d| [d.join(p), d.join(&exe)])
        .filter(|f| f.is_file() && f.canonicalize().is_ok_and(|real| seen.insert(real)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAC: &str = "aarch64-apple-darwin";
    const LINUX: &str = "x86_64-unknown-linux-gnu";
    const ARM_LINUX: &str = "aarch64-unknown-linux-gnu";
    const MUSL: &str = "x86_64-unknown-linux-musl";
    const WINDOWS: &str = "x86_64-pc-windows-msvc";
    const MINGW: &str = "x86_64-pc-windows-gnu";

    fn with(target: &str, host: &str, have: &[&str]) -> Tool {
        tool(target, host, &|p| have.contains(&p))
    }

    #[test]
    fn a_compiler_for_the_target_goes_before_one_that_brings_its_own() {
        let zig = ["cargo-zigbuild", "zig"];
        let instead = Tool::Instead("cargo-zigbuild");
        assert_eq!(with(LINUX, MAC, &zig), instead);
        assert_eq!(with(ARM_LINUX, LINUX, &zig), instead);
        assert_eq!(with(LINUX, "aarch64-unknown-linux-gnu", &zig), instead);
        let gcc = "aarch64-linux-gnu-gcc";
        let both = ["cargo-zigbuild", "zig", gcc];
        assert_eq!(with(ARM_LINUX, LINUX, &both), Tool::Linker(gcc.into()));
        let brew = "x86_64-unknown-linux-gnu-gcc";
        assert_eq!(with(LINUX, MAC, &[brew]), Tool::Linker(brew.into()));
        assert_eq!(
            with(
                "riscv64gc-unknown-linux-gnu",
                LINUX,
                &["riscv64-linux-gnu-gcc"]
            ),
            Tool::Linker("riscv64-linux-gnu-gcc".into())
        );
        assert_eq!(
            with(
                "armv7-unknown-linux-gnueabihf",
                LINUX,
                &["arm-linux-gnueabihf-gcc"]
            ),
            Tool::Linker("arm-linux-gnueabihf-gcc".into())
        );
        assert_eq!(
            with(WINDOWS, MAC, &["cargo-xwin"]),
            Tool::Instead("cargo-xwin")
        );
        assert_eq!(with(MINGW, MAC, &["x86_64-w64-mingw32-gcc"]), Tool::Cargo);
        assert_eq!(with(MINGW, LINUX, &zig), instead);
    }

    /// A compiler in a dir not on `PATH` is on the one cargo gets, after the rest.
    #[test]
    fn a_compiler_off_the_path_is_put_on_it() {
        let path = std::env::join_paths(["bin", "tools"]).unwrap();
        let more = std::env::join_paths(["bin", "tools", "brew"]).unwrap();
        let cc = |dir: &str| Path::new(dir).join("cc");
        assert_eq!(with_dir_of(&cc("brew"), &path), Some(more));
        assert_eq!(with_dir_of(&cc("tools"), &path), None);
        assert_eq!(path_for(&Tool::Instead(ZIGBUILD), LINUX), None);
    }

    #[test]
    fn versions_compare_by_number() {
        assert_eq!(numbers("cargo-zigbuild 0.25.1\n"), [0, 25, 1]);
        assert!(numbers("cargo-zigbuild 0.25.1") > numbers("cargo-zigbuild 0.9.4"));
        assert!(numbers("no version").is_empty());
    }

    #[test]
    fn what_the_system_builds_for_needs_nothing() {
        assert_eq!(with("x86_64-apple-darwin", MAC, &[]), Tool::Cargo);
        assert_eq!(with("aarch64-apple-ios", MAC, &[]), Tool::Cargo);
        assert_eq!(with(MUSL, LINUX, &[]), Tool::Cargo);
        let i686 = "i686-unknown-linux-gnu";
        assert_eq!(with(i686, LINUX, &[LIBS_32]), Tool::Cargo);
        let i586 = "i586-unknown-linux-gnu";
        assert_eq!(with(i586, LINUX, &[LIBS_32]), Tool::Cargo);
        assert_eq!(with(i686, LINUX, &[]), Tool::Lacks(ZIGBUILD));
        assert_eq!(with(i686, ARM_LINUX, &[LIBS_32]), Tool::Lacks(ZIGBUILD));
        assert_eq!(with("aarch64-pc-windows-msvc", WINDOWS, &[]), Tool::Cargo);
    }

    /// Whatever the pair, what is missing says a way to get it.
    #[test]
    fn what_is_missing_is_named() {
        let hosts = [MAC, LINUX, ARM_LINUX, WINDOWS, "x86_64-apple-darwin"];
        let targets = [
            LINUX,
            ARM_LINUX,
            MUSL,
            WINDOWS,
            MINGW,
            "x86_64-unknown-freebsd",
            "armv7-unknown-linux-gnueabihf",
        ];
        for host in hosts {
            for t in targets {
                match with(t, host, &[]) {
                    Tool::Missing(how) => assert!(how.contains('`'), "{host} {t}: {how}"),
                    Tool::Lacks(n) => assert!(crate::extras::NAMES.contains(&n), "{n}"),
                    Tool::Cargo => {}
                    other => panic!("{host} {t}: {other:?}"),
                }
            }
        }
        for host in [MAC, LINUX, WINDOWS] {
            assert_eq!(with(ARM_LINUX, host, &[]), Tool::Lacks(ZIGBUILD));
        }
        assert_eq!(with(WINDOWS, MAC, &[]), Tool::Lacks(XWIN));
    }
}
