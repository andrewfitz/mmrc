//! Which machine may compile which units of another, by their hosts: how each writes paths
//! (Windows or Unix), and what a client's unit must be to cross between them.

/// Whether a machine of host `triple` writes Windows paths.
pub fn windows(triple: &str) -> bool {
    triple.contains("-windows")
}

/// How a client's paths fare on a peer, by their hosts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PathFit {
    /// Both write paths alike.
    Same,
    /// A Unix client's job on a Windows peer. rustc hashes a source file's name by the
    /// components its host splits it into, and Windows splits Unix text as Unix does, so such a
    /// job writes what the client would for a unit whose every source path is absolute (each
    /// gets the client's exact name by a remap of its own) and that has no code with debuginfo
    /// (rustc names a debuginfo compile unit with the host's separator).
    UnixOnWindows,
    /// A Windows client's job on a Unix peer: a Windows name (`C:\...`, `\` between
    /// components) is one component on Unix, so it hashes otherwise and no unit of a Windows
    /// machine compiles there as it would at home.
    Never,
}

/// How the paths of a client of host `client` fare on a peer of host `peer`.
pub fn path_fit(client: &str, peer: &str) -> PathFit {
    match (windows(client), windows(peer)) {
        (a, b) if a == b => PathFit::Same,
        (false, true) => PathFit::UnixOnWindows,
        _ => PathFit::Never,
    }
}

/// Why a Windows machine's units never go to a peer of host `peer` (Unix), with the fix.
pub fn never_text(peer: &str) -> String {
    format!(
        "no compile of this machine: rustc hashes a Windows machine's source paths by \
         components a {peer} machine does not split them into, so no output would be the same. \
         A Windows peer (of any architecture) takes them"
    )
}

/// What a Unix machine's units must be to go to a Windows peer, with the fix for the rest.
pub const UNIX_ON_WINDOWS_TEXT: &str = "this machine's dependencies outside the \
     workspace that link nothing and load no proc-macro, without debuginfo code (cargo check \
     and clippy builds, or with [profile.dev.package.\"*\"] debug = false): rustc writes a \
     Windows machine's separator into debuginfo and into the names of workspace members' files";

/// What of this machine's work (host `local`), after "takes", peer `name` (host `peer`, running also the
/// programs of the hosts `runs`) takes, and what stays here and why, with the fix: for
/// `status` and `doctor`.
pub fn crossing_text(local: &str, name: &str, peer: &str, runs: &[String]) -> String {
    if peer == local {
        return "every compile (the same host)".to_string();
    }
    if runs.iter().any(|r| r == local) {
        return format!("every compile: it runs {local} toolchains");
    }
    let plugins = format!(
        "units that load a proc-macro stay here: {}",
        plugin_fix(local, name, peer)
    );
    match path_fit(local, peer) {
        PathFit::Never => never_text(peer),
        PathFit::UnixOnWindows => format!("{UNIX_ON_WINDOWS_TEXT}; {plugins}"),
        PathFit::Same => {
            let mac = local.ends_with("-apple-darwin") && peer.ends_with("-apple-darwin");
            format!(
                "units that load no proc-macro and link nothing, or link with the toolchain's \
                 rust-lld (wasm, UEFI, bare metal){}; {plugins}",
                if mac {
                    ", or link alike (the same Xcode or Command Line Tools)"
                } else {
                    ""
                }
            )
        }
    }
}

/// What makes peer `name` (host `peer`) take the units of a `local` machine that load a
/// proc-macro: rustc records each proc-macro's build, which names its host, so only a machine
/// that runs `local` programs takes them.
pub fn plugin_fix(local: &str, name: &str, peer: &str) -> String {
    let arch = |t: &str| t.split('-').next().unwrap_or_default().to_string();
    let rest = |t: &str| {
        t.split_once('-')
            .map(|(_, r)| r.to_string())
            .unwrap_or_default()
    };
    if local == "x86_64-apple-darwin" && peer == "aarch64-apple-darwin" {
        return format!(
            "install Rosetta 2 on {name} (softwareupdate --install-rosetta) and it takes them"
        );
    }
    if local.ends_with("-linux-gnu") && rest(local) == rest(peer) {
        return format!(
            "register qemu-user for {} programs on {name} (binfmt_misc: the \
             qemu-user-binfmt package) and it takes them",
            arch(local)
        );
    }
    format!(
        "rustc records each proc-macro's build, which names its host, so only a machine that \
         runs {local} programs takes them"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_fits_by_host() {
        let (mac, linux, win, win_arm) = (
            "aarch64-apple-darwin",
            "x86_64-unknown-linux-gnu",
            "x86_64-pc-windows-msvc",
            "aarch64-pc-windows-msvc",
        );
        assert_eq!(path_fit(mac, linux), PathFit::Same);
        assert_eq!(path_fit(linux, mac), PathFit::Same);
        assert_eq!(path_fit(win, win_arm), PathFit::Same);
        assert_eq!(path_fit(mac, win), PathFit::UnixOnWindows);
        assert_eq!(path_fit(linux, win_arm), PathFit::UnixOnWindows);
        assert_eq!(path_fit(win, mac), PathFit::Never);
        assert_eq!(path_fit(win_arm, linux), PathFit::Never);
        assert!(windows("x86_64-pc-windows-gnu"));
        assert!(never_text(linux).contains("A Windows peer"));
    }

    #[test]
    fn crossing_says_what_goes_and_the_fix_for_the_rest() {
        let (mac, mac_x86, linux) = (
            "aarch64-apple-darwin",
            "x86_64-apple-darwin",
            "x86_64-unknown-linux-gnu",
        );
        assert!(crossing_text(mac, "b", mac, &[]).starts_with("every compile"));
        let rosetta = vec![mac_x86.to_string()];
        assert_eq!(
            crossing_text(mac_x86, "b", mac, &rosetta),
            "every compile: it runs x86_64-apple-darwin toolchains"
        );
        let t = crossing_text(mac_x86, "b", mac, &[]);
        assert!(t.contains("softwareupdate --install-rosetta"), "{t}");
        assert!(t.contains("link alike"), "{t}");
        let t = crossing_text("aarch64-unknown-linux-gnu", "b", linux, &[]);
        assert!(t.contains("qemu-user for aarch64 programs on b"), "{t}");
        assert!(!t.contains("link alike"), "{t}");
        let t = crossing_text(mac, "w", "aarch64-pc-windows-msvc", &[]);
        assert!(t.contains("debug = false"), "{t}");
        assert!(
            t.contains("only a machine that runs aarch64-apple-darwin"),
            "{t}"
        );
        let t = crossing_text("x86_64-pc-windows-msvc", "l", linux, &[]);
        assert!(t.starts_with("no compile of this machine"), "{t}");
    }
}
