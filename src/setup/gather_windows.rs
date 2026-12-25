//! What setup's fact-gathering script ([`super::GATHER`]) prints, found on Windows without a
//! shell: Windows has no login shell, so the tools are looked for on this process's `PATH`
//! (what a new terminal gets from the user's and the machine's environment), then in cargo's
//! bin dir (`%CARGO_HOME%\bin`, else `%USERPROFILE%\.cargo\bin`).

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// `name` on `path` (a `PATH` value), as `name.exe`.
fn on_path(path: &std::ffi::OsStr, name: &str) -> Option<PathBuf> {
    std::env::split_paths(path)
        .filter(|d| d.is_absolute())
        .map(|d| d.join(crate::sys::fs::exe_name(name)))
        .find(|p| p.is_file())
}

/// Whether `dir` holds rustup's proxies: its `rustc.exe` is the same program as its
/// `rustup.exe` (a hard link, else a copy).
fn is_proxy_dir(dir: &Path) -> bool {
    let (rustc, rustup) = (dir.join("rustc.exe"), dir.join("rustup.exe"));
    match (
        crate::sys::fs::file_id(&rustc),
        crate::sys::fs::file_id(&rustup),
    ) {
        (Ok(a), Ok(b)) if a == b => true,
        (Ok(_), Ok(_)) => matches!(
            (std::fs::read(&rustc), std::fs::read(&rustup)),
            (Ok(a), Ok(b)) if a == b
        ),
        _ => false,
    }
}

/// `program args`' stdout, empty if it can't be run.
fn output(program: &Path, args: &[&str], env: &[(&str, &Path)]) -> String {
    let mut c = Command::new(program);
    c.args(args).stdin(Stdio::null()).stderr(Stdio::null());
    for (k, v) in env {
        c.env(k, v);
    }
    c.output()
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default()
}

/// The `@@<key>` sections [`super::parse_gathered`] reads, for `probe` (`paths`, `rustup` or
/// `toolchain:<name>`) on a host of triple `triple`.
pub fn gather(probe: &str, triple: &str) -> String {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let home = (crate::fsutil::cargos_home(|k| std::env::var_os(k)))
        .unwrap_or_else(crate::fsutil::home_dir);
    let rustup_home = std::env::var_os("RUSTUP_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    let toolchains_home = rustup_home
        .clone()
        .unwrap_or_else(|| home.join(".rustup"))
        .join("toolchains");
    // Then cargo's bin dir, where rustup puts its proxies, for a PATH without it.
    let cargo_bin = std::env::var_os("CARGO_HOME")
        .filter(|v| !v.is_empty())
        .map_or_else(|| home.join(".cargo"), PathBuf::from)
        .join("bin");
    let find = |name: &str| {
        on_path(&path, name).or_else(|| {
            let p = cargo_bin.join(crate::sys::fs::exe_name(name));
            p.is_file().then_some(p)
        })
    };
    let rustc = find("rustc");
    let rustup = find("rustup");
    let cargo = find("cargo");
    let mmrc = on_path(&path, "mmrc");
    let proxy = rustup
        .as_deref()
        .and_then(Path::parent)
        .filter(|d| is_proxy_dir(d))
        .map(Path::to_path_buf);
    let mut out = String::new();
    let mut put = |k: &str, v: &str| {
        out.push_str(&format!("@@{k}\n"));
        if !v.is_empty() {
            out.push_str(v);
            if !v.ends_with('\n') {
                out.push('\n');
            }
        }
    };
    let shown = |p: &Option<PathBuf>| {
        p.as_deref()
            .map_or(String::new(), |p| p.display().to_string())
    };
    if (probe == "rustup" || probe.starts_with("toolchain:"))
        && let Some(r) = rustup.as_deref()
    {
        let env: Vec<(&str, &Path)> = rustup_home
            .as_deref()
            .map(|h| ("RUSTUP_HOME", h))
            .into_iter()
            .collect();
        put("toolchains", &output(r, &["toolchain", "list"], &env));
        let default = output(r, &["default"], &env);
        put("default", &default);
        let name = default.split_whitespace().next().unwrap_or("").to_string();
        if !name.is_empty() {
            let rustc = toolchains_home.join(&name).join("bin").join("rustc.exe");
            put("default_release", &output(&rustc, &["-V"], &[]));
        }
        if let Some(t) = probe.strip_prefix("toolchain:") {
            for n in [t.to_string(), format!("{t}-{triple}")] {
                let f = toolchains_home.join(n).join("lib/rustlib/components");
                if let Ok(text) = std::fs::read_to_string(&f) {
                    put("components", &text);
                    break;
                }
            }
        }
    }
    put("profiles", "");
    put("home", &home.display().to_string());
    put("shell", "");
    put("login", "read");
    put("rustc", &shown(&rustc));
    put("rustup", &shown(&rustup));
    put("proxy_dir", &shown(&proxy));
    put("cargo", &shown(&cargo));
    put("brew", "");
    put("mmrc", &shown(&mmrc));
    put(
        "rustup_home",
        &rustup_home
            .as_deref()
            .map_or(String::new(), |h| h.display().to_string()),
    );
    put("brew_prefix", "");
    out
}
