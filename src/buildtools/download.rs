//! The build tools that come without a password ([`PINS`]): official prebuilt programs, each of
//! one version, from one address, taken only if its SHA-256 is the one written here. They go into
//! mmrc's own folder (`<state dir>/tools/<name>-<version>`), whole or not at all, and are put on
//! the `PATH` of the commands mmrc runs for other machines ([`dirs`]).

use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};

/// A prebuilt tool for one platform.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Pin {
    name: String,
    version: String,
    url: String,
    sha256: String,
    /// Where its program is in the archive.
    program: String,
}

/// A platform a tool is there for: how its host triple begins and ends, the address, the
/// SHA-256, and the program in the archive.
type For = (
    &'static str,
    &'static str,
    &'static str,
    &'static str,
    &'static str,
);

const MAC: (&str, &str) = ("aarch64-apple-darwin", "");
const X86: (&str, &str) = ("x86_64-", "-linux-gnu");
const ARM: (&str, &str) = ("aarch64-", "-linux-gnu");
const WINDOWS: (&str, &str) = ("x86_64-pc-windows-", "");

/// By tool: its version, and what it is for each platform.
///
/// CMake is the last 3.x: the C code in older crates says a `cmake_minimum_required` that 4.x
/// refuses. NASM's own site has builds for Windows and Intel Macs only, and pkg-config's has
/// none: those come from conda-forge and from the pkgconf project's Python packages, which
/// publish the SHA-256 of files that never change.
const PINS: [(&str, &str, [For; 4]); 5] = [
    (
        "cmake",
        "3.31.12",
        [
            (
                MAC.0,
                MAC.1,
                "https://github.com/Kitware/CMake/releases/download/v3.31.12/cmake-3.31.12-macos-universal.tar.gz",
                "799af7fd545db9bf1b9cfe72f8095880e727a2d4e0df0e3dffc3bc7b95c2d3b0",
                "cmake-3.31.12-macos-universal/CMake.app/Contents/bin/cmake",
            ),
            (
                X86.0,
                X86.1,
                "https://github.com/Kitware/CMake/releases/download/v3.31.12/cmake-3.31.12-linux-x86_64.tar.gz",
                "0dc2e9a6860f06bf10bd8fadc03e35d9eeb4df46e33763a7e480e987758f385c",
                "cmake-3.31.12-linux-x86_64/bin/cmake",
            ),
            (
                ARM.0,
                ARM.1,
                "https://github.com/Kitware/CMake/releases/download/v3.31.12/cmake-3.31.12-linux-aarch64.tar.gz",
                "83f8fd91d2038a56556e1400390fcfe42f79602940c494f6c6f1cdae7f9e7f40",
                "cmake-3.31.12-linux-aarch64/bin/cmake",
            ),
            (
                WINDOWS.0,
                WINDOWS.1,
                "https://github.com/Kitware/CMake/releases/download/v3.31.12/cmake-3.31.12-windows-x86_64.zip",
                "0c4baa40f28b3f8225eb3fdf6946c987b4fe901403b4eaf2fbbd9378100aaa0c",
                "cmake-3.31.12-windows-x86_64/bin/cmake.exe",
            ),
        ],
    ),
    (
        super::PKG_CONFIG,
        "3.0.7",
        [
            (
                MAC.0,
                MAC.1,
                "https://files.pythonhosted.org/packages/bf/67/fcd20a9e78fd6bba952e982a86e98e0240a95a216143eab389cbef045d43/pkgconf-3.0.7.post0-py3-none-macosx_11_0_arm64.whl",
                "47cbf6889d84297b9a4e1741ae016daa4e198f3ec8bab7ce74554cc50b77cce4",
                "pkgconf/.bin/pkgconf",
            ),
            (
                X86.0,
                X86.1,
                "https://files.pythonhosted.org/packages/6c/eb/4a4fe6c178d4447f3a3189b5fb740a76dc7ef8846a57886270315f22f7ee/pkgconf-3.0.7.post0-py3-none-manylinux2014_x86_64.manylinux_2_17_x86_64.manylinux_2_28_x86_64.whl",
                "bd3ee4b5294a888d58462324cb83b7c0bc7150cc15b64b36aaf983e4b0ab90d5",
                "pkgconf/.bin/pkgconf",
            ),
            (
                ARM.0,
                ARM.1,
                "https://files.pythonhosted.org/packages/42/b9/6c5293a5c65de1152db827cffaaede42a001c5913927e1ef2e8e8aae139f/pkgconf-3.0.7.post0-py3-none-manylinux2014_aarch64.manylinux_2_17_aarch64.manylinux_2_28_aarch64.whl",
                "4ece8d4e650ee172ddadff762ad31a590a4d91a070806aee09eb92a89e67f559",
                "pkgconf/.bin/pkgconf",
            ),
            (
                WINDOWS.0,
                WINDOWS.1,
                "https://files.pythonhosted.org/packages/e2/53/37ee781984b17e16c9b09726c438a327b242721166213411623814b89ddf/pkgconf-3.0.7.post0-py3-none-win_amd64.whl",
                "e7906bb5ec1d0d074e397466075a8545f1c50cb11710768644f222ba8acebc7f",
                "pkgconf/.bin/pkgconf.exe",
            ),
        ],
    ),
    (
        "nasm",
        "2.16.03",
        [
            (
                MAC.0,
                MAC.1,
                "https://conda.anaconda.org/conda-forge/osx-arm64/nasm-2.16.03-h99b78c6_1.conda",
                "a1d8b8f6be3ccf94d8f29920a61fa83e4a94da84e8f0bdec4a5937092d56e59d",
                "bin/nasm",
            ),
            (
                X86.0,
                X86.1,
                "https://conda.anaconda.org/conda-forge/linux-64/nasm-2.16.03-h4bc722e_1.conda",
                "d01bfa655ad08d33dc5830a5166c7b664143df24fab59d41df15f076c58000b6",
                "bin/nasm",
            ),
            (
                ARM.0,
                ARM.1,
                "https://conda.anaconda.org/conda-forge/linux-aarch64/nasm-2.16.03-h68df207_1.conda",
                "af354688ee0ab41bd6d538b5c12fc392825da0e9549d5b4256ec13704b177bbd",
                "bin/nasm",
            ),
            (
                WINDOWS.0,
                WINDOWS.1,
                "https://www.nasm.us/pub/nasm/releasebuilds/2.16.03/win64/nasm-2.16.03-win64.zip",
                "3ee4782247bcb874378d02f7eab4e294a84d3d15f3f6ee2de2f47a46aa7226e6",
                "nasm-2.16.03/nasm.exe",
            ),
        ],
    ),
    (
        "protoc",
        "35.1",
        [
            (
                MAC.0,
                MAC.1,
                "https://github.com/protocolbuffers/protobuf/releases/download/v35.1/protoc-35.1-osx-aarch_64.zip",
                "193289af0470c6a1aada357d4fba0bbf8d78bfaac8b5e42ca30af2ef75583de2",
                "bin/protoc",
            ),
            (
                X86.0,
                X86.1,
                "https://github.com/protocolbuffers/protobuf/releases/download/v35.1/protoc-35.1-linux-x86_64.zip",
                "6930ebf62bd4ea607b98fff052596c6ee564b9835b4ce172c75a3f53ae9d91b7",
                "bin/protoc",
            ),
            (
                ARM.0,
                ARM.1,
                "https://github.com/protocolbuffers/protobuf/releases/download/v35.1/protoc-35.1-linux-aarch_64.zip",
                "01bf9d08808c7f96678b63f4bd8efa559bb4f83d5a7a270d5edaf507f9d5d9cf",
                "bin/protoc",
            ),
            (
                WINDOWS.0,
                WINDOWS.1,
                "https://github.com/protocolbuffers/protobuf/releases/download/v35.1/protoc-35.1-win64.zip",
                "5d3ff218d7d91eea95f7569bcb5a98f3030f8996d44151279d9772edcff76082",
                "bin/protoc.exe",
            ),
        ],
    ),
    (
        "ninja",
        "1.13.2",
        [
            (
                MAC.0,
                MAC.1,
                "https://github.com/ninja-build/ninja/releases/download/v1.13.2/ninja-mac.zip",
                "c99048673aa765960a99cf10c6ddb9f1fad506099ff0a0e137ad8960a88f321b",
                "ninja",
            ),
            (
                X86.0,
                X86.1,
                "https://github.com/ninja-build/ninja/releases/download/v1.13.2/ninja-linux.zip",
                "5749cbc4e668273514150a80e387a957f933c6ed3f5f11e03fb30955e2bbead6",
                "ninja",
            ),
            (
                ARM.0,
                ARM.1,
                "https://github.com/ninja-build/ninja/releases/download/v1.13.2/ninja-linux-aarch64.zip",
                "fd2cacc8050a7f12a16a2e48f9e06fca5c14fc4c2bee2babb67b58be17a607fc",
                "ninja",
            ),
            (
                WINDOWS.0,
                WINDOWS.1,
                "https://github.com/ninja-build/ninja/releases/download/v1.13.2/ninja-win.zip",
                "07fc8261b42b20e71d1720b39068c2e14ffcee6396b76fb7a795fb460b78dc65",
                "ninja.exe",
            ),
        ],
    ),
];

/// The prebuilt `name` for a machine of host `host`, if there is one.
fn pin_for(name: &str, host: &str) -> Option<Pin> {
    let (_, version, all) = PINS.iter().find(|(n, ..)| *n == name)?;
    let (.., url, sha256, program) =
        (all.iter()).find(|(start, end, ..)| host.starts_with(start) && host.ends_with(end))?;
    Some(Pin {
        name: name.into(),
        version: version.to_string(),
        url: url.to_string(),
        sha256: sha256.to_string(),
        program: program.to_string(),
    })
}

/// The prebuilt `name` for this machine. A test names its own (`MMRC_TEST_TOOL`: the name, the
/// address, the SHA-256 and the program), and has no other.
fn pin(name: &str) -> Option<Pin> {
    #[cfg(feature = "test-hooks")]
    {
        let set = std::env::var("MMRC_TEST_TOOL").ok()?;
        let words: Vec<&str> = set.split_whitespace().collect();
        let [n, url, sha256, program] = words[..] else {
            return None;
        };
        (n == name).then(|| Pin {
            name: n.into(),
            version: "0".into(),
            url: url.into(),
            sha256: sha256.into(),
            program: program.into(),
        })
    }
    #[cfg(not(feature = "test-hooks"))]
    pin_for(name, &crate::remote::server::host_triple())
}

/// Whether tool `name` comes as a download for this machine.
pub fn comes(name: &str) -> bool {
    pin(name).is_some()
}

/// Whether tool `name` comes as a download for a machine of host `host`.
pub fn comes_for(name: &str, host: &str) -> bool {
    pin_for(name, host).is_some()
}

/// What installing `name` does, in words.
pub fn text(name: &str) -> String {
    match pin(name) {
        Some(p) => {
            let from = p.url.split('/').nth(2).unwrap_or_default();
            format!(
                "download {name} {} from {from} into mmrc's folder",
                p.version
            )
        }
        None => format!("download {name} into mmrc's folder"),
    }
}

impl Pin {
    fn dir(&self) -> PathBuf {
        crate::extras::tools().join(format!("{}-{}", self.name, self.version))
    }

    /// The dir its program is found in.
    fn bin(&self) -> PathBuf {
        if self.name == super::PKG_CONFIG {
            return self.dir().join("bin");
        }
        let at = self.dir().join(&self.program);
        at.parent().map_or_else(|| self.dir(), Path::to_path_buf)
    }
}

/// The dirs of the tools mmrc installed here (and winget's), for the end of a `PATH`: what the
/// user installed goes first.
pub fn dirs() -> Vec<PathBuf> {
    (PINS.iter())
        .filter_map(|(name, ..)| Some(pin(name)?.bin()))
        .filter(|d| d.is_dir())
        .chain(super::winget_links())
        .collect()
}

/// Whether mmrc installed its own `name` here.
pub fn installed(name: &str) -> bool {
    pin(name).is_some_and(|p| p.bin().join(crate::sys::fs::exe_name(name)).is_file())
}

/// Download `name`, check it and put it in place. The caller holds the lock of its install.
pub fn install(name: &str) -> Result<(), String> {
    let pin = pin(name).ok_or_else(|| format!("no prebuilt {name} for this machine"))?;
    let tools = crate::extras::tools();
    let unfinished = format!("{name}.new.");
    // What installs that were killed left.
    for e in std::fs::read_dir(&tools).into_iter().flatten().flatten() {
        if e.file_name().to_string_lossy().starts_with(&unfinished) {
            let _ = std::fs::remove_dir_all(e.path());
        }
    }
    let new = tools.join(format!("{unfinished}{}", std::process::id()));
    let got = put(&pin, &new);
    let _ = std::fs::remove_dir_all(&new);
    got
}

fn put(pin: &Pin, new: &Path) -> Result<(), String> {
    let text = |e: io::Error| format!("{}: {e}", new.display());
    let files = new.join("files");
    std::fs::create_dir_all(&files).map_err(text)?;
    let archive = crate::extras::download(&pin.url, &pin.sha256, new, &pin.name)?;
    if pin.url.ends_with(".tar.gz") {
        crate::extras::untar(&archive, &files)?;
    } else {
        unzip(&archive, &files).map_err(|e| format!("{}: {e}", pin.url))?;
    }
    // A conda package: its files are in an archive of their own.
    if pin.url.ends_with(".conda") {
        let inner = files.join(format!(
            "pkg-{}.tar.zst",
            pin.url
                .rsplit('/')
                .next()
                .unwrap_or_default()
                .trim_end_matches(".conda")
        ));
        let tar = new.join("inner.tar");
        let from = std::fs::File::open(&inner).map_err(text)?;
        let mut to = std::fs::File::create(&tar).map_err(text)?;
        zstd::stream::copy_decode(from, &mut to).map_err(text)?;
        drop(to);
        std::fs::remove_file(&inner).map_err(text)?;
        crate::extras::untar(&tar, &files)?;
    }
    let program = files.join(&pin.program);
    if !program.is_file() {
        return Err(format!("{} has no {}", pin.url, pin.program));
    }
    make_executable(&program).map_err(text)?;
    if pin.name == super::PKG_CONFIG {
        pkg_config(&files, &pin.program).map_err(text)?;
    }
    let at = pin.dir();
    let _ = std::fs::remove_dir_all(&at);
    std::fs::rename(&files, &at).map_err(text)
}

fn make_executable(f: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(f, std::fs::Permissions::from_mode(0o755))
    }
    #[cfg(not(unix))]
    {
        let _ = f;
        Ok(())
    }
}

/// `bin/pkg-config` in `files`, whose pkgconf is at `program`. That one was built to look for
/// libraries where none are, so on Unix a script tells it where this system has them, unless the
/// caller says so itself. On Windows there is no such place: the caller always does.
fn pkg_config(files: &Path, program: &str) -> io::Result<()> {
    let bin = files.join("bin");
    std::fs::create_dir_all(&bin)?;
    if cfg!(windows) {
        std::fs::copy(files.join(program), bin.join("pkg-config.exe"))?;
        return Ok(());
    }
    let at = bin.join("pkg-config");
    std::fs::write(&at, wrapper(program, &super::pc_dirs()))?;
    make_executable(&at)
}

/// The script that runs the pkgconf at `program` (from the dir above the script's own), which
/// looks in `dirs`.
fn wrapper(program: &str, dirs: &[PathBuf]) -> String {
    let dirs: Vec<_> = dirs.iter().map(|d| d.to_string_lossy()).collect();
    format!(
        "#!/bin/sh\n\
         # mmrc's pkg-config: pkgconf, told where this system keeps its libraries.\n\
         : \"${{PKG_CONFIG_LIBDIR={}}}\"\n\
         : \"${{PKG_CONFIG_SYSTEM_INCLUDE_PATH=/usr/include}}\"\n\
         : \"${{PKG_CONFIG_SYSTEM_LIBRARY_PATH=/usr/lib:/lib:/usr/lib64:/lib64}}\"\n\
         export PKG_CONFIG_LIBDIR PKG_CONFIG_SYSTEM_INCLUDE_PATH PKG_CONFIG_SYSTEM_LIBRARY_PATH\n\
         exec \"${{0%/*}}/../{program}\" \"$@\"\n",
        dirs.join(":")
    )
}

// ---- Zip ----

/// The most a tool may unpack to.
const UNPACKED_MAX: u64 = 1 << 30;

/// Unpack zip archive `from` into dir `to`. GNU tar reads none, and a small Linux has no `unzip`.
/// Only what the tools' archives use: files stored or deflated, no encryption, no zip64.
fn unzip(from: &Path, to: &Path) -> io::Result<()> {
    let bad = |why: &str| io::Error::new(io::ErrorKind::InvalidData, why.to_string());
    let all = std::fs::read(from)?;
    let short = |at: usize| -> io::Result<usize> {
        let b = all.get(at..at + 2).ok_or_else(|| bad("a zip cut short"))?;
        Ok(usize::from(u16::from_le_bytes([b[0], b[1]])))
    };
    let long = |at: usize| -> io::Result<usize> {
        let b = all.get(at..at + 4).ok_or_else(|| bad("a zip cut short"))?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize)
    };
    // Its list of files is at the end, found by the record after it (22 bytes and a comment).
    let end = (all.len().saturating_sub(22 + 0xffff)..=all.len().saturating_sub(22))
        .rev()
        .find(|at| all[*at..].starts_with(b"PK\x05\x06"))
        .ok_or_else(|| bad("not a zip"))?;
    let (files, mut at) = (short(end + 10)?, long(end + 16)?);
    let mut left = UNPACKED_MAX;
    for _ in 0..files {
        if !all.get(at..).is_some_and(|b| b.starts_with(b"PK\x01\x02")) {
            return Err(bad("a zip with a broken list"));
        }
        let (method, packed) = (short(at + 10)?, long(at + 20)?);
        let (name, extra, comment) = (short(at + 28)?, short(at + 30)?, short(at + 32)?);
        let (mode, local) = (long(at + 38)? >> 16, long(at + 42)?);
        let path = (all.get(at + 46..at + 46 + name)).ok_or_else(|| bad("a zip cut short"))?;
        let path = std::str::from_utf8(path).map_err(|_| bad("a name that is not UTF-8"))?;
        at += 46 + name + extra + comment;
        let out = to.join(path);
        let inside = (Path::new(path).components()).all(|c| matches!(c, Component::Normal(_)));
        // A link says a path in its content: none of the tools need one.
        if !inside || mode & 0o170_000 == 0o120_000 {
            return Err(bad("a zip with a path that leads out of it"));
        }
        if path.ends_with('/') {
            std::fs::create_dir_all(&out)?;
            continue;
        }
        let data = local + 30 + short(local + 26)? + short(local + 28)?;
        let data = (all.get(data..data + packed)).ok_or_else(|| bad("a zip cut short"))?;
        if let Some(d) = out.parent() {
            std::fs::create_dir_all(d)?;
        }
        let mut file = std::fs::File::create(&out)?;
        let read: &mut dyn Read = match method {
            0 => &mut { data },
            8 => &mut flate2::read::DeflateDecoder::new(data),
            _ => return Err(bad("a zip packed in a way mmrc does not read")),
        };
        let wrote = io::copy(&mut read.take(left + 1), &mut file)?;
        left = (left.checked_sub(wrote)).ok_or_else(|| bad("a zip that is far too large"))?;
        file.flush()?;
        if mode & 0o111 != 0 {
            make_executable(&out)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each platform mmrc says it supports has all five, each from an address of its own over
    /// https, with a whole SHA-256.
    #[test]
    fn every_tool_is_pinned_for_every_platform() {
        let hosts = [
            "aarch64-apple-darwin",
            "x86_64-unknown-linux-gnu",
            "aarch64-unknown-linux-gnu",
            "x86_64-pc-windows-msvc",
        ];
        let mut seen = std::collections::HashSet::new();
        for (name, ..) in PINS {
            for h in hosts {
                let p = pin_for(name, h).unwrap_or_else(|| panic!("{name} on {h}"));
                assert!(p.url.starts_with("https://"), "{}", p.url);
                let hex = p.sha256.bytes().all(|b| b.is_ascii_hexdigit());
                assert!(hex && p.sha256.len() == 64, "{name} on {h}");
                assert!(seen.insert(p.sha256), "{name} on {h}: another one's");
                assert_eq!(p.program.ends_with(".exe"), h.contains("windows"));
            }
            // Built against glibc, or for the other CPU.
            for h in ["x86_64-unknown-linux-musl", "x86_64-apple-darwin"] {
                assert_eq!(pin_for(name, h), None);
            }
        }
        assert_eq!(pin_for("ffmpeg", hosts[0]), None);
    }

    /// A zip of `files` (name, mode, content), deflated if `packed`.
    fn zip(files: &[(&str, u32, &[u8])], packed: bool) -> Vec<u8> {
        let (mut out, mut list) = (Vec::new(), Vec::new());
        for (name, mode, content) in files {
            let data = if packed {
                let mut e =
                    flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::fast());
                e.write_all(content).unwrap();
                e.finish().unwrap()
            } else {
                content.to_vec()
            };
            let at = out.len() as u32;
            let method: u16 = if packed { 8 } else { 0 };
            let mut both = Vec::new();
            both.extend(method.to_le_bytes());
            both.extend([0; 8]);
            both.extend((data.len() as u32).to_le_bytes());
            both.extend((content.len() as u32).to_le_bytes());
            both.extend((name.len() as u16).to_le_bytes());
            both.extend(0u16.to_le_bytes());
            out.extend(b"PK\x03\x04\x14\0\0\0");
            out.extend(&both);
            out.extend(name.as_bytes());
            out.extend(data);
            list.extend(b"PK\x01\x02\x14\x03\x14\0\0\0");
            list.extend(&both);
            list.extend([0; 6]);
            list.extend((mode << 16).to_le_bytes());
            list.extend(at.to_le_bytes());
            list.extend(name.as_bytes());
        }
        let at = out.len() as u32;
        out.extend(&list);
        out.extend(b"PK\x05\x06\0\0\0\0");
        out.extend((files.len() as u16).to_le_bytes());
        out.extend((files.len() as u16).to_le_bytes());
        out.extend((list.len() as u32).to_le_bytes());
        out.extend(at.to_le_bytes());
        out.extend(0u16.to_le_bytes());
        out
    }

    #[test]
    fn a_zip_is_unpacked_whole_and_stays_in_its_dir() {
        let td = tempfile::tempdir().unwrap();
        let from = td.path().join("a.zip");
        for packed in [false, true] {
            let to = td.path().join(format!("out-{packed}"));
            std::fs::create_dir(&to).unwrap();
            let long = b"abc".repeat(5000);
            let files: [(&str, u32, &[u8]); 3] = [
                ("d/", 0o040_755, b""),
                ("d/run", 0o100_755, &long),
                ("text", 0o100_644, b"t"),
            ];
            std::fs::write(&from, zip(&files, packed)).unwrap();
            unzip(&from, &to).unwrap();
            assert_eq!(std::fs::read(to.join("d/run")).unwrap(), long);
            assert_eq!(std::fs::read(to.join("text")).unwrap(), b"t");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = |p: &str| to.join(p).metadata().unwrap().permissions().mode();
                assert_eq!((mode("d/run") & 0o111, mode("text") & 0o111), (0o111, 0));
            }
        }
        let to = td.path().join("bad");
        std::fs::create_dir(&to).unwrap();
        for (name, mode) in [("../x", 0o100_644), ("/tmp/x", 0o100_644), ("l", 0o120_777)] {
            std::fs::write(&from, zip(&[(name, mode, b"/etc")], false)).unwrap();
            assert!(unzip(&from, &to).is_err(), "{name}");
        }
        for cut in [0, 10, 40] {
            let whole = zip(&[("a", 0o100_644, b"some text")], true);
            std::fs::write(&from, &whole[cut.min(whole.len())..whole.len() - 1]).unwrap();
            assert!(unzip(&from, &to).is_err(), "{cut}");
        }
        assert!(!td.path().join("x").exists());
    }

    /// The script finds its pkgconf beside it, and the caller's own places go first.
    #[cfg(unix)]
    #[test]
    fn pkg_config_looks_where_the_system_has_its_libraries() {
        let td = tempfile::tempdir().unwrap();
        let program = "pkgconf/.bin/pkgconf";
        let at = td.path().join(program);
        std::fs::create_dir_all(at.parent().unwrap()).unwrap();
        std::fs::write(&at, "#!/bin/sh\necho \"$PKG_CONFIG_LIBDIR $*\"\n").unwrap();
        make_executable(&at).unwrap();
        pkg_config(td.path(), program).unwrap();
        let run = |libdir: Option<&str>| {
            let mut c = std::process::Command::new(td.path().join("bin/pkg-config"));
            c.args(["--libs", "a b"]).env_remove("PKG_CONFIG_LIBDIR");
            if let Some(d) = libdir {
                c.env("PKG_CONFIG_LIBDIR", d);
            }
            String::from_utf8(c.output().unwrap().stdout).unwrap()
        };
        let own = run(None);
        assert!(own.contains("/usr/local/lib/pkgconfig"), "{own}");
        assert!(own.ends_with(" --libs a b\n"), "{own}");
        assert_eq!(run(Some("/only")), "/only --libs a b\n");
        assert_eq!(run(Some("")), " --libs a b\n", "none at all");
    }
}
