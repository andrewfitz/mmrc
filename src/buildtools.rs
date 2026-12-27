//! The build tools and system libraries that a project's build needs and cargo does not bring
//! ([`ITEMS`]): what of them a machine has, what a machine of the farm lacks that this one has,
//! and how it gets there. A command that fails elsewhere and not here mostly fails for one of
//! these, and nobody should have to find out which.
//!
//! Each machine says in its summary what it has ([`Tools`]), so they are compared as soon as a
//! machine joins. A tool that comes as a download ([`download`]) a machine with `auto_install` on
//! gets by itself, once another of its platform has it. The rest is one notice on the machine's
//! row ([`notices`]); its answer is one [`crate::farm::Action::Tools`], which names things from
//! the list and nothing else: how each is installed is decided by the machine it is installed on.

use crate::daemon::state::State;
use crate::extras::{Extra, Step};
use crate::farm::book::{Link, Row};
use crate::farm::{Action, Problem};
use crate::offload::Notes;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

pub mod download;

pub const PKG_CONFIG: &str = "pkg-config";

/// The code of the notice on a machine's row ([`Problem::code`]).
pub const MISSING: &str = "missing_tools";

/// How a thing is found.
#[derive(Clone, Copy, Debug)]
enum Look {
    /// One of these programs is on the `PATH`.
    Program(&'static [&'static str]),
    /// pkg-config knows all of these.
    Library(&'static [&'static str]),
    /// libclang, which bindgen loads.
    Clang,
}

/// One thing a build may need.
#[derive(Debug)]
pub struct Item {
    pub name: &'static str,
    look: Look,
    /// The words (lower case) an error names it by, besides its name.
    words: &'static [&'static str],
    /// Named as soon as a machine lacks it, needed so far or not. The others mostly come along
    /// with something else, and are only named once a command failed for want of them.
    loud: bool,
    /// Its packages, by package manager. None for one: it has no such package, or needs none.
    packages: &'static [(&'static str, &'static [&'static str])],
}

const fn library(
    name: &'static str,
    pc: &'static [&'static str],
    words: &'static [&'static str],
    loud: bool,
    packages: &'static [(&'static str, &'static [&'static str])],
) -> Item {
    Item {
        name,
        look: Look::Library(pc),
        words,
        loud,
        packages,
    }
}

const fn program(
    name: &'static str,
    programs: &'static [&'static str],
    words: &'static [&'static str],
    packages: &'static [(&'static str, &'static [&'static str])],
) -> Item {
    Item {
        name,
        look: Look::Program(programs),
        words,
        loud: true,
        packages,
    }
}

/// All that is compared, and all a machine may be asked to install.
pub const ITEMS: &[Item] = &[
    program(
        "cmake",
        &["cmake"],
        &[],
        &[
            ("brew", &["cmake"]),
            ("apt-get", &["cmake"]),
            ("dnf", &["cmake"]),
            ("zypper", &["cmake"]),
            ("pacman", &["cmake"]),
            ("apk", &["cmake"]),
        ],
    ),
    program(
        PKG_CONFIG,
        &[PKG_CONFIG, "pkgconf"],
        &["pkgconf"],
        &[
            ("brew", &["pkgconf"]),
            ("apt-get", &["pkg-config"]),
            ("dnf", &["pkgconf-pkg-config"]),
            ("zypper", &["pkg-config"]),
            ("pacman", &["pkgconf"]),
            ("apk", &["pkgconf"]),
        ],
    ),
    program(
        "nasm",
        &["nasm"],
        &[],
        &[
            ("brew", &["nasm"]),
            ("apt-get", &["nasm"]),
            ("dnf", &["nasm"]),
            ("zypper", &["nasm"]),
            ("pacman", &["nasm"]),
            ("apk", &["nasm"]),
        ],
    ),
    program(
        "protoc",
        &["protoc"],
        &[],
        &[
            ("brew", &["protobuf"]),
            ("apt-get", &["protobuf-compiler"]),
            ("dnf", &["protobuf-compiler"]),
            ("zypper", &["protobuf-devel"]),
            ("pacman", &["protobuf"]),
            ("apk", &["protoc"]),
        ],
    ),
    program(
        "ninja",
        &["ninja", "ninja-build"],
        &[],
        &[
            ("brew", &["ninja"]),
            ("apt-get", &["ninja-build"]),
            ("dnf", &["ninja-build"]),
            ("zypper", &["ninja"]),
            ("pacman", &["ninja"]),
            ("apk", &["samurai"]),
        ],
    ),
    Item {
        loud: false,
        ..program(
            "yasm",
            &["yasm"],
            &[],
            &[
                ("brew", &["yasm"]),
                ("apt-get", &["yasm"]),
                ("dnf", &["yasm"]),
                ("zypper", &["yasm"]),
                ("pacman", &["yasm"]),
                ("apk", &["yasm"]),
            ],
        )
    },
    Item {
        loud: false,
        ..program(
            "autotools",
            &["autoreconf"],
            &["autoreconf", "autoconf", "automake", "libtoolize"],
            &[
                ("brew", &["autoconf", "automake", "libtool"]),
                ("apt-get", &["autoconf", "automake", "libtool"]),
                ("dnf", &["autoconf", "automake", "libtool"]),
                ("zypper", &["autoconf", "automake", "libtool"]),
                ("pacman", &["autoconf", "automake", "libtool"]),
                ("apk", &["autoconf", "automake", "libtool"]),
            ],
        )
    },
    library(
        "ffmpeg",
        &["libavcodec", "libavformat", "libavutil"],
        &[
            "avcodec",
            "avformat",
            "avutil",
            "avfilter",
            "avdevice",
            "swscale",
            "swresample",
            "ffprobe",
        ],
        true,
        &[
            ("brew", &["ffmpeg"]),
            (
                "apt-get",
                &[
                    "ffmpeg",
                    "libavcodec-dev",
                    "libavformat-dev",
                    "libavutil-dev",
                    "libavfilter-dev",
                    "libavdevice-dev",
                    "libswscale-dev",
                    "libswresample-dev",
                ],
            ),
            ("dnf", &["ffmpeg-free", "ffmpeg-free-devel"]),
            ("pacman", &["ffmpeg"]),
            ("apk", &["ffmpeg", "ffmpeg-dev"]),
            ("winget", &["Gyan.FFmpeg"]),
        ],
    ),
    library(
        "openssl",
        &["openssl"],
        &["ssl", "crypto"],
        true,
        &[
            ("brew", &["openssl@3"]),
            ("apt-get", &["libssl-dev"]),
            ("dnf", &["openssl-devel"]),
            ("zypper", &["libopenssl-devel"]),
            ("pacman", &["openssl"]),
            ("apk", &["openssl-dev"]),
        ],
    ),
    Item {
        name: "libclang",
        look: Look::Clang,
        words: &["clang"],
        loud: true,
        packages: &[
            ("apt-get", &["libclang-dev"]),
            ("dnf", &["clang-devel"]),
            ("zypper", &["clang-devel"]),
            ("pacman", &["clang"]),
            ("apk", &["clang-dev"]),
            ("winget", &["LLVM.LLVM"]),
        ],
    },
    library(
        "opencv",
        &["opencv4"],
        &["opencv4", "opencv_core"],
        true,
        &[
            ("brew", &["opencv"]),
            ("apt-get", &["libopencv-dev"]),
            ("dnf", &["opencv-devel"]),
            ("pacman", &["opencv"]),
            ("apk", &["opencv-dev"]),
        ],
    ),
    library(
        "gstreamer",
        &["gstreamer-1.0", "gstreamer-base-1.0"],
        &["gstreamer-1.0", "gstreamer-base-1.0"],
        true,
        &[
            ("brew", &["gstreamer"]),
            (
                "apt-get",
                &["libgstreamer1.0-dev", "libgstreamer-plugins-base1.0-dev"],
            ),
            (
                "dnf",
                &["gstreamer1-devel", "gstreamer1-plugins-base-devel"],
            ),
            ("pacman", &["gstreamer", "gst-plugins-base"]),
            ("apk", &["gstreamer-dev", "gst-plugins-base-dev"]),
        ],
    ),
    library(
        "gtk3",
        &["gtk+-3.0"],
        &["gtk+-3.0", "gdk-3.0"],
        true,
        &[
            ("brew", &["gtk+3"]),
            ("apt-get", &["libgtk-3-dev"]),
            ("dnf", &["gtk3-devel"]),
            ("zypper", &["gtk3-devel"]),
            ("pacman", &["gtk3"]),
            ("apk", &["gtk+3.0-dev"]),
        ],
    ),
    library(
        "gtk4",
        &["gtk4"],
        &["gtk4"],
        true,
        &[
            ("brew", &["gtk4"]),
            ("apt-get", &["libgtk-4-dev"]),
            ("dnf", &["gtk4-devel"]),
            ("zypper", &["gtk4-devel"]),
            ("pacman", &["gtk4"]),
            ("apk", &["gtk4.0-dev"]),
        ],
    ),
    library(
        "webkit2gtk",
        &["webkit2gtk-4.1"],
        &["webkit2gtk-4.1", "javascriptcoregtk-4.1"],
        true,
        &[
            ("apt-get", &["libwebkit2gtk-4.1-dev"]),
            ("dnf", &["webkit2gtk4.1-devel"]),
            ("pacman", &["webkit2gtk-4.1"]),
        ],
    ),
    library(
        "libpq",
        &["libpq"],
        &["pq", "pg_config"],
        true,
        &[
            ("apt-get", &["libpq-dev"]),
            ("dnf", &["libpq-devel"]),
            ("zypper", &["postgresql-devel"]),
            ("pacman", &["postgresql-libs"]),
            ("apk", &["libpq-dev"]),
        ],
    ),
    library(
        "sqlite",
        &["sqlite3"],
        &["sqlite3"],
        false,
        &[
            ("apt-get", &["libsqlite3-dev"]),
            ("dnf", &["sqlite-devel"]),
            ("zypper", &["sqlite3-devel"]),
            ("pacman", &["sqlite"]),
            ("apk", &["sqlite-dev"]),
        ],
    ),
    library(
        "alsa",
        &["alsa"],
        &["asound"],
        false,
        &[
            ("apt-get", &["libasound2-dev"]),
            ("dnf", &["alsa-lib-devel"]),
            ("zypper", &["alsa-devel"]),
            ("pacman", &["alsa-lib"]),
            ("apk", &["alsa-lib-dev"]),
        ],
    ),
    library(
        "udev",
        &["libudev"],
        &["libudev"],
        false,
        &[
            ("apt-get", &["libudev-dev"]),
            ("dnf", &["systemd-devel"]),
            ("zypper", &["systemd-devel"]),
            ("pacman", &["systemd-libs"]),
            ("apk", &["eudev-dev"]),
        ],
    ),
    library(
        "dbus",
        &["dbus-1"],
        &["dbus-1"],
        false,
        &[
            ("brew", &["dbus"]),
            ("apt-get", &["libdbus-1-dev"]),
            ("dnf", &["dbus-devel"]),
            ("zypper", &["dbus-1-devel"]),
            ("pacman", &["dbus"]),
            ("apk", &["dbus-dev"]),
        ],
    ),
    library(
        "fontconfig",
        &["fontconfig"],
        &[],
        false,
        &[
            ("brew", &["fontconfig"]),
            ("apt-get", &["libfontconfig1-dev"]),
            ("dnf", &["fontconfig-devel"]),
            ("zypper", &["fontconfig-devel"]),
            ("pacman", &["fontconfig"]),
            ("apk", &["fontconfig-dev"]),
        ],
    ),
    library(
        "dav1d",
        &["dav1d"],
        &[],
        false,
        &[
            ("brew", &["dav1d"]),
            ("apt-get", &["libdav1d-dev"]),
            ("dnf", &["libdav1d-devel"]),
            ("pacman", &["dav1d"]),
            ("apk", &["dav1d-dev"]),
        ],
    ),
    library(
        "opus",
        &["opus"],
        &[],
        false,
        &[
            ("brew", &["opus"]),
            ("apt-get", &["libopus-dev"]),
            ("dnf", &["opus-devel"]),
            ("zypper", &["libopus-devel"]),
            ("pacman", &["opus"]),
            ("apk", &["opus-dev"]),
        ],
    ),
    library(
        "libvpx",
        &["vpx"],
        &["vpx"],
        false,
        &[
            ("brew", &["libvpx"]),
            ("apt-get", &["libvpx-dev"]),
            ("dnf", &["libvpx-devel"]),
            ("zypper", &["libvpx-devel"]),
            ("pacman", &["libvpx"]),
            ("apk", &["libvpx-dev"]),
        ],
    ),
    library(
        "sdl2",
        &["sdl2"],
        &["sdl2"],
        false,
        &[
            ("brew", &["sdl2"]),
            ("apt-get", &["libsdl2-dev"]),
            ("dnf", &["SDL2-devel"]),
            ("pacman", &["sdl2"]),
            ("apk", &["sdl2-dev"]),
        ],
    ),
    library(
        "libusb",
        &["libusb-1.0"],
        &["libusb-1.0", "usb-1.0"],
        false,
        &[
            ("brew", &["libusb"]),
            ("apt-get", &["libusb-1.0-0-dev"]),
            ("dnf", &["libusb1-devel"]),
            ("zypper", &["libusb-1_0-devel"]),
            ("pacman", &["libusb"]),
            ("apk", &["libusb-dev"]),
        ],
    ),
];

/// The item called `name`.
pub fn item(name: &str) -> Option<&'static Item> {
    ITEMS.iter().find(|i| i.name == name)
}

// ---- What a machine has ----

/// What a machine says of [`ITEMS`] in its summary.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct Tools {
    /// Those its commands find.
    pub have: Vec<String>,
    /// Those its user goes without (`skip_tools`).
    pub skip: Vec<String>,
    /// Its package manager.
    pub manager: Option<String>,
    /// Those it installs now.
    pub coming: Vec<String>,
    /// The last install of each that failed: what, and why.
    pub failed: Vec<(String, String)>,
}

impl Tools {
    pub fn has(&self, name: &str) -> bool {
        self.have.iter().any(|h| h == name)
    }

    /// Whether `name` is neither there nor gone without.
    fn wants(&self, name: &str) -> bool {
        !self.has(name) && !self.skip.iter().any(|s| s == name)
    }
}

/// The names of what is on the machine of `mine` and not on that of `theirs`.
pub fn lacking(mine: &Tools, theirs: &Tools) -> Vec<&'static str> {
    (ITEMS.iter())
        .map(|i| i.name)
        .filter(|n| mine.has(n) && theirs.wants(n))
        .collect()
}

/// Where this system keeps its libraries' `.pc` files.
pub fn pc_dirs() -> Vec<PathBuf> {
    if cfg!(windows) {
        return Vec::new();
    }
    let mut out: Vec<PathBuf> = Vec::new();
    let mut add = |d: PathBuf| {
        if !out.contains(&d) {
            out.push(d);
        }
    };
    if cfg!(target_os = "macos") {
        let brew = std::env::var_os("HOMEBREW_PREFIX").filter(|p| !p.is_empty());
        let prefixes = ["/opt/homebrew", "/usr/local"].map(PathBuf::from);
        for p in brew.into_iter().map(PathBuf::from).chain(prefixes) {
            add(p.join("lib/pkgconfig"));
            add(p.join("share/pkgconfig"));
        }
        return out;
    }
    let multi = format!("lib/{}-linux-gnu/pkgconfig", std::env::consts::ARCH);
    for prefix in ["/usr/local", "/usr"] {
        for d in [
            multi.as_str(),
            "lib64/pkgconfig",
            "lib/pkgconfig",
            "share/pkgconfig",
        ] {
            add(Path::new(prefix).join(d));
        }
    }
    out
}

/// Whether libclang is where bindgen looks for it, `path` the dirs of the `PATH`.
fn has_clang(path: &[PathBuf]) -> bool {
    let set = std::env::var_os("LIBCLANG_PATH").map(PathBuf::from);
    if cfg!(target_os = "macos") {
        // Comes with the linker every Rust program needs.
        let tools = [
            "/Library/Developer/CommandLineTools/usr/lib",
            "/Applications/Xcode.app/Contents/Developer/Toolchains/XcodeDefault.xctoolchain/usr/lib",
        ];
        let tools = tools.iter().map(PathBuf::from).chain(set);
        return { tools }.any(|d| d.join("libclang.dylib").is_file());
    }
    if cfg!(windows) {
        let bins = [r"C:\Program Files\LLVM\bin"].map(PathBuf::from);
        let mut bins = bins.iter().chain(path).chain(&set);
        return bins.any(|d| d.join("libclang.dll").is_file());
    }
    let arch = std::env::consts::ARCH;
    let mut dirs: Vec<PathBuf> = vec![
        "/usr/lib64".into(),
        "/usr/lib".into(),
        "/usr/local/lib".into(),
        format!("/usr/lib/{arch}-linux-gnu").into(),
    ];
    dirs.extend(set);
    for e in std::fs::read_dir("/usr/lib")
        .into_iter()
        .flatten()
        .flatten()
    {
        if e.file_name().to_string_lossy().starts_with("llvm") {
            dirs.push(e.path().join("lib"));
        }
    }
    dirs.iter().any(|d| {
        let files = std::fs::read_dir(d).into_iter().flatten().flatten();
        { files }.any(|f| {
            let n = f.file_name();
            let n = n.to_string_lossy();
            n.starts_with("libclang.so") || (n.starts_with("libclang-") && n.contains(".so"))
        })
    })
}

/// Whether `i` is here, for a command with the dirs `path` on its `PATH` and mmrc's own after.
fn is_here(i: &Item, path: &[PathBuf], pc: &[PathBuf]) -> bool {
    if download::installed(i.name) {
        return true;
    }
    match i.look {
        Look::Program(names) => (names.iter())
            .map(|n| crate::sys::fs::exe_name(n))
            .any(|n| path.iter().any(|d| d.join(&n).is_file())),
        // Windows has no place for `.pc` files: what is there is the program.
        Look::Library(_) if cfg!(windows) => {
            let exe = crate::sys::fs::exe_name(i.name);
            path.iter().any(|d| d.join(&exe).is_file())
        }
        Look::Library(names) => (names.iter())
            .map(|n| format!("{n}.pc"))
            .all(|n| pc.iter().any(|d| d.join(&n).is_file())),
        Look::Clang => has_clang(path),
    }
}

/// The names of what is here for a command with `path` as its `PATH`. A test says what is (the
/// file `MMRC_TEST_TOOLS`, a name a line), or nothing at all.
fn found(path: &std::ffi::OsStr) -> Option<Vec<String>> {
    #[cfg(feature = "test-hooks")]
    {
        let _ = (path, is_here);
        let set = std::fs::read_to_string(std::env::var_os("MMRC_TEST_TOOLS")?).ok()?;
        let here = |i: &&Item| set.lines().any(|l| l == i.name) || download::installed(i.name);
        Some((ITEMS.iter().filter(here)).map(|i| i.name.into()).collect())
    }
    #[cfg(not(feature = "test-hooks"))]
    {
        let path: Vec<PathBuf> = std::env::split_paths(path).chain(winget_links()).collect();
        let mut pc = Vec::new();
        for var in ["PKG_CONFIG_PATH", "PKG_CONFIG_LIBDIR"] {
            if let Some(v) = std::env::var_os(var) {
                pc.extend(std::env::split_paths(&v));
            }
        }
        pc.extend(pc_dirs());
        let here = ITEMS.iter().filter(|i| is_here(i, &path, &pc));
        Some(here.map(|i| i.name.to_string()).collect())
    }
}

/// The package managers known, the one a system has first: its program, the words that install
/// packages, and whether it needs root.
const MANAGERS: [(&str, &[&str], bool); 7] = [
    ("brew", &["install"], false),
    ("apt-get", &["install", "-y"], true),
    ("dnf", &["install", "-y"], true),
    ("zypper", &["--non-interactive", "install"], true),
    ("pacman", &["-S", "--needed", "--noconfirm"], true),
    ("apk", &["add"], true),
    (
        "winget",
        &[
            "install",
            "--exact",
            "--silent",
            "--accept-package-agreements",
            "--accept-source-agreements",
            "--id",
        ],
        false,
    ),
];

/// Where winget puts the programs it installs: a daemon that runs since before the first has it
/// not on its `PATH`.
pub fn winget_links() -> Option<PathBuf> {
    let local = std::env::var_os("LOCALAPPDATA").filter(|_| cfg!(windows))?;
    Some(Path::new(&local).join(r"Microsoft\WinGet\Links")).filter(|d| d.is_dir())
}

/// Where Homebrew puts its program: a service's `PATH` has none of them.
#[cfg(not(feature = "test-hooks"))]
const BREWS: [&str; 2] = ["/opt/homebrew/bin/brew", "/usr/local/bin/brew"];

/// The program of package manager `name` here.
pub fn manager_program(name: &str) -> Option<PathBuf> {
    #[cfg(feature = "test-hooks")]
    {
        // A test's own stands for whichever it is named after.
        let own = PathBuf::from(std::env::var_os("MMRC_TEST_MANAGER")?);
        (own.file_name()? == name).then_some(own)
    }
    #[cfg(not(feature = "test-hooks"))]
    {
        let named = match name {
            // On Linux it is a second one, whose libraries the system's tools don't find.
            "brew" => cfg!(target_os = "macos"),
            "winget" => cfg!(windows),
            _ => cfg!(target_os = "linux"),
        };
        if !named {
            return None;
        }
        let path = std::env::var_os("PATH").unwrap_or_default();
        (std::env::split_paths(&path))
            .map(|d| d.join(crate::sys::fs::exe_name(name)))
            .chain(
                BREWS
                    .map(PathBuf::from)
                    .into_iter()
                    .filter(|_| name == "brew"),
            )
            .find(|p| p.is_file())
    }
}

/// This machine's package manager.
fn manager() -> Option<&'static str> {
    (MANAGERS.iter().map(|(m, ..)| *m)).find(|m| manager_program(m).is_some())
}

/// How `i` is installed where `manager` is the package manager: a download needs none.
fn steps(i: &Item, manager: Option<&str>) -> Option<Vec<Step>> {
    if download::comes(i.name) {
        return Some(vec![Step::Tool(i.name)]);
    }
    let (m, install, root) = MANAGERS.iter().find(|(m, ..)| Some(*m) == manager)?;
    let (_, packages) = i.packages.iter().find(|(p, _)| p == m)?;
    let words = [&[*m], *install, *packages].concat();
    Some(vec![if *root {
        Step::Root(words)
    } else {
        Step::User(words)
    }])
}

/// Those of `names` that are not here, each with how it is installed; and the names of those
/// this machine has no way to install.
pub fn to_install(names: &[String]) -> (Vec<Extra>, Vec<&'static str>) {
    let path = std::env::var_os("PATH").unwrap_or_default();
    split(names, &found(&path).unwrap_or_default(), manager())
}

fn split(
    names: &[String],
    have: &[String],
    manager: Option<&str>,
) -> (Vec<Extra>, Vec<&'static str>) {
    let (mut out, mut none) = (Vec::new(), Vec::new());
    for i in ITEMS.iter().filter(|i| names.iter().any(|n| n == i.name)) {
        if have.iter().any(|h| h == i.name) {
            continue;
        }
        match steps(i, manager) {
            Some(steps) => out.push(Extra {
                name: i.name,
                what: "is needed by the build of a project",
                steps,
            }),
            None => none.push(i.name),
        }
    }
    (out, none)
}

/// What to do on machine `on` of host `host` to have `names`, which nothing there can install.
pub fn by_hand(names: &[&str], host: &str, on: &str) -> String {
    let all = list(names);
    let brew = |n: &&str| item(n).is_some_and(|i| i.packages.iter().any(|(m, _)| *m == "brew"));
    if host.contains("-apple-") && names.iter().all(brew) {
        return format!("install Homebrew{on} (https://brew.sh), and mmrc can add {all} with it");
    }
    format!("install {all}{on} by hand")
}

/// `a`, `a and b`, `a, b and c`.
fn list(names: &[&str]) -> String {
    match names {
        [] => String::new(),
        [one] => one.to_string(),
        [first @ .., last] => format!("{} and {last}", first.join(", ")),
    }
}

// ---- What an error says is missing ----

/// How the tools of a build say that something is not there.
const NOT_THERE: [&str; 19] = [
    "not found",
    "no such file",
    "not installed",
    "installed?",
    "have nasm installed",
    "needs to be installed",
    "need to install",
    "could not find",
    "could not find",
    "cannot find",
    "cannot find",
    "could not be found",
    "unable to find",
    "failed to find",
    "could not run",
    "unable to run",
    "failed to execute",
    "not recognized",
    "cannot open input file",
];

/// The names of what `output`, of a command that failed, says is not there.
pub fn named(output: &str) -> Vec<&'static str> {
    let mut out = BTreeSet::new();
    for line in output.lines() {
        let line = line.to_lowercase();
        if !NOT_THERE.iter().any(|w| line.contains(w)) {
            continue;
        }
        for (at, i) in ITEMS.iter().enumerate() {
            if [i.name].iter().chain(i.words).any(|w| has_word(&line, w)) {
                out.insert(at);
            }
        }
    }
    out.into_iter().map(|at| ITEMS[at].name).collect()
}

/// Whether `line` has `word` as a word of its own, or as the library `libword` or `-lword`.
fn has_word(line: &str, word: &str) -> bool {
    let part = |c: char| c.is_ascii_alphanumeric() || c == '_';
    line.match_indices(word).any(|(at, _)| {
        let (before, after) = (&line[..at], &line[at + word.len()..]);
        let apart = |s: &str| !s.ends_with(part);
        let starts = apart(before)
            || before.ends_with("-l")
            || before.strip_suffix("lib").is_some_and(apart);
        starts && !after.starts_with(part)
    })
}

// ---- The notice ----

/// `mmrc farm install <machine> <names>`, as the notice says it.
fn command(machine: &str, names: &[&str]) -> String {
    let machine = crate::farm::book::code_in(machine);
    format!("mmrc farm install {machine} {}", names.join(" "))
}

/// Put on each machine of `rows` that takes this one's commands the one notice on what it lacks:
/// what commands (`notes`) stayed here for, else what this machine has and it has not.
pub fn notices(notes: &dyn Fn() -> Notes, rows: &mut [Row]) {
    let Some(me) = rows.iter().find(|r| r.link == Link::Me) else {
        return;
    };
    let (host, Some(mine)) = (me.summary.host_triple.clone(), me.summary.tools.clone()) else {
        return;
    };
    let mut read = None;
    for r in rows.iter_mut().filter(|r| r.link == Link::Peer) {
        let Some(theirs) = r.summary.tools.as_deref() else {
            continue;
        };
        if r.summary.host_triple != host {
            continue;
        }
        let notes = read.get_or_insert_with(notes);
        if let Some(p) = notice(r, &host, &mine, theirs, notes) {
            r.summary.problems.push(p);
        }
    }
}

fn notice(r: &Row, host: &str, mine: &Tools, theirs: &Tools, notes: &Notes) -> Option<Problem> {
    let (needed, commands) = notes.lacks_on(&r.name, &|n| item(n).is_some() && theirs.wants(n));
    let names: Vec<&str> = if needed.is_empty() {
        let loud = |n: &&str| item(n).is_some_and(|i| i.loud);
        lacking(mine, theirs).into_iter().filter(loud).collect()
    } else {
        needed.iter().map(String::as_str).collect()
    };
    if names.is_empty() {
        return None;
    }
    let stay = match commands {
        0 if names.len() == 1 => "commands that need it stay here".to_string(),
        0 => "commands that need them stay here".to_string(),
        1 => "1 command stays here".to_string(),
        n => format!("{n} commands stay here"),
    };
    let mut text = format!("missing {}: {stay}", list(&names));
    let coming = |n: &&str| theirs.coming.iter().any(|c| c == n);
    let left: Vec<&str> = names.iter().copied().filter(|n| !coming(n)).collect();
    if left.is_empty() {
        return Some(Problem {
            code: MISSING.into(),
            text: format!("installing {}", list(&names)),
            fix: "nothing to do: this goes once it is there".into(),
        });
    }
    let failed = (theirs.failed.iter()).find(|(n, _)| left.iter().any(|l| l == n));
    if let Some((n, why)) = failed {
        // Another machine's words, for a terminal.
        let why: String = why.chars().filter(|c| !c.is_control()).take(200).collect();
        text.push_str(&format!(" ({n} could not be installed: {why})"));
    }
    let manager = theirs.manager.as_deref();
    let (can, cannot): (Vec<&str>, Vec<&str>) = left.into_iter().partition(|n| {
        let has = |i: &Item| i.packages.iter().any(|(m, _)| Some(*m) == manager);
        download::comes_for(n, host) || item(n).is_some_and(has)
    });
    let on = format!(" on {}", r.name);
    // A password is typed where it is asked.
    let there = !r.manageable || failed.is_some_and(|(_, why)| why.contains(PASSWORD));
    let mut fix = Vec::new();
    if !can.is_empty() && there {
        fix.push(format!("run `mmrc install {}`{on}", can.join(" ")));
    } else if !can.is_empty() {
        fix.push(command(&r.name, &can));
    }
    if !cannot.is_empty() {
        fix.push(by_hand(&cannot, host, &on));
    }
    Some(Problem {
        code: MISSING.into(),
        text,
        // `offered` reads the part before the semicolon, in other versions too.
        fix: fix.join("; "),
    })
}

/// What an install that needs a password says of it.
const PASSWORD: &str = "needs a password";

/// Notice `p` of machine `name` as a sentence: `node-s is missing ffmpeg: 3 commands stay here`.
pub fn sentence(name: &str, p: &Problem) -> String {
    format!("{name} is {}", p.text)
}

/// The names a click or a key may have installed for notice `p`; none when it takes something
/// else.
pub fn offered(p: &Problem) -> Vec<String> {
    let first = p.fix.split(';').next().unwrap_or_default();
    if p.code != MISSING || !first.starts_with("mmrc farm install ") {
        return Vec::new();
    }
    (first.split_whitespace().skip(4))
        .filter(|w| item(w).is_some())
        .map(String::from)
        .collect()
}

/// The yes to the notice on row `r`, if it takes one.
pub fn answer(r: &Row) -> Option<Action> {
    let names = (r.summary.problems.iter())
        .map(offered)
        .find(|n| !n.is_empty())?;
    Some(Action::Tools {
        names,
        without: false,
    })
}

// ---- The daemon ----

/// How often what is here is looked at: it takes a few file lookups.
const LOOK_EVERY: Duration = match cfg!(feature = "test-hooks") {
    true => Duration::from_millis(300),
    false => Duration::from_secs(20),
};

/// How often the login shell is asked for its `PATH`: a profile can take seconds.
const PATH_EVERY: Duration = Duration::from_secs(1800);

/// How long an install that failed is told of.
const FAILED_TOLD: Duration = Duration::from_secs(24 * 3600);

/// The daemon's part: what this machine has, and what it was asked to install.
#[derive(Debug, Default)]
pub struct Here {
    now: Mutex<Now>,
    asked: Condvar,
}

#[derive(Debug, Default)]
struct Now {
    have: Option<Vec<String>>,
    manager: Option<String>,
    path: Option<(std::ffi::OsString, Instant)>,
    /// What a member asked for, whose user said yes.
    asked: Vec<String>,
    coming: Vec<String>,
    failed: Vec<(String, String, Instant)>,
}

impl Here {
    fn lock(&self) -> MutexGuard<'_, Now> {
        self.now.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// What this machine's summary says; `None` until it looked.
    pub fn report(&self, skip: &[String]) -> Option<Box<Tools>> {
        let g = self.lock();
        let mut coming = g.coming.clone();
        coming.extend(g.asked.iter().filter(|a| !g.coming.contains(a)).cloned());
        Some(Box::new(Tools {
            have: g.have.clone()?,
            skip: (skip.iter().filter(|s| item(s).is_some()))
                .cloned()
                .collect(),
            manager: g.manager.clone(),
            coming,
            failed: (g.failed.iter())
                .filter(|(.., at)| at.elapsed() < FAILED_TOLD)
                .map(|(n, why, _)| (n.clone(), crate::farm::scrub(why)))
                .collect(),
        }))
    }

    /// Look at what is here now.
    fn look(&self) {
        let known = self.lock().path.clone();
        let path = match known.filter(|(_, at)| at.elapsed() < PATH_EVERY) {
            Some(p) => p,
            None => (login_path(), Instant::now()),
        };
        let (have, manager) = (found(&path.0), manager().map(String::from));
        let mut g = self.lock();
        g.path = Some(path);
        (g.have, g.manager) = (have, manager);
        let have = g.have.clone().unwrap_or_default();
        g.failed.retain(|(n, ..)| !have.contains(n));
    }

    /// Those of `names` that are not here, as [`to_install`] has them, by the last look.
    fn left(&self, names: &[String]) -> (Vec<Extra>, Vec<&'static str>) {
        match self.lock().have.clone() {
            Some(have) => split(names, &have, manager()),
            None => to_install(names),
        }
    }

    /// Install `all` one after another; a member's user `agreed` to them, else nobody was asked.
    fn install(&self, all: Vec<Extra>, agreed: bool) {
        self.lock().coming = all.iter().map(|e| e.name.to_string()).collect();
        for e in &all {
            tracing::info!("installing {}, which builds of this farm use", e.name);
            let say = |step: &str| tracing::info!("{step}");
            let done = match agreed {
                true => crate::extras::install_unseen(e, &say),
                false => crate::extras::install(e, false, &say),
            };
            let mut g = self.lock();
            g.coming.retain(|c| c != e.name);
            g.failed.retain(|(n, ..)| n != e.name);
            match done {
                Ok(()) => tracing::info!("installed {}", e.name),
                Err(why) => {
                    tracing::warn!("{} not installed: {why}", e.name);
                    let why = why.lines().next().unwrap_or_default();
                    let why: String = why.chars().take(200).collect();
                    g.failed.push((e.name.into(), why, Instant::now()));
                }
            }
            // The commands kept off this machine may come now.
            g.path = None;
            drop(g);
            self.look();
        }
    }
}

fn login_path() -> std::ffi::OsString {
    #[cfg(not(feature = "test-hooks"))]
    if let Some((_, p)) = (crate::setup::login_shell_env().into_iter()).find(|(k, _)| k == "PATH") {
        return p.into();
    }
    std::env::var_os("PATH").unwrap_or_default()
}

/// Look, and install what was asked for or comes by itself, for as long as the daemon runs.
pub fn keep(state: &State) {
    let here = &state.tools;
    loop {
        here.look();
        let asked = std::mem::take(&mut here.lock().asked);
        if !asked.is_empty() {
            here.install(here.left(&asked).0, true);
            continue;
        }
        if state.cfg().auto_install == Some(true) {
            let names = by_itself(state);
            if !names.is_empty() {
                here.install(here.left(&names).0, false);
            }
        }
        let g = here.lock();
        if g.asked.is_empty() {
            drop((here.asked.wait_timeout(g, LOOK_EVERY)).unwrap_or_else(|p| p.into_inner()));
        }
    }
}

/// The downloads this machine lacks and another of its platform has.
fn by_itself(state: &State) -> Vec<String> {
    let Some(mine) = state.tools.report(&state.cfg().skip_tools) else {
        return Vec::new();
    };
    if !(ITEMS.iter()).any(|i| mine.wants(i.name) && download::comes(i.name)) {
        return Vec::new();
    }
    let view = state.farm.view(state);
    let host = (view.rows.iter()).find(|r| r.link == Link::Me);
    let Some(host) = host.map(|r| r.summary.host_triple.clone()) else {
        return Vec::new();
    };
    let others: Vec<&Tools> = (view.rows.iter())
        .filter(|r| r.link != Link::Me && r.summary.host_triple == host)
        .filter_map(|r| r.summary.tools.as_deref())
        .collect();
    (ITEMS.iter().map(|i| i.name))
        .filter(|n| others.iter().any(|o| o.has(n)) && mine.wants(n) && download::comes(n))
        .filter(|n| crate::extras::failed_lately(n).is_none())
        .map(String::from)
        .collect()
}

/// [`Action::Tools`] on this machine: have `names` installed, or go `without` them from now on.
/// They are names and nothing else: one that is not on the list is refused.
pub fn asked(state: &State, names: &[String], without: bool) -> Result<String, String> {
    if names.is_empty() || names.len() > ITEMS.len() {
        return Err("name what to install".into());
    }
    if let Some(n) = names.iter().find(|n| item(n).is_none()) {
        let n: String = n.chars().take(40).collect();
        return Err(format!(
            "{n:?} is nothing this machine's mmrc installs: {}",
            all_names()
        ));
    }
    if without {
        crate::farm::actions::edit_config(&state.paths.config_file, |doc| {
            let mut all: BTreeSet<String> = state.cfg().skip_tools.iter().cloned().collect();
            all.extend(names.iter().cloned());
            let all: toml_edit::Array = all.iter().map(String::as_str).collect();
            crate::farm::actions::set_top(doc, "skip_tools", all);
            Ok(())
        })?;
        return match crate::daemon::control::reload(state) {
            None => Ok(format!(
                "goes without {}: never offered again",
                names.join(", ")
            )),
            Some(e) => Err(format!("config edited, but the reload failed: {e}")),
        };
    }
    let (can, cannot) = state.tools.left(names);
    let host = crate::remote::server::host_triple();
    if can.is_empty() {
        return match cannot.as_slice() {
            [] => Ok("nothing of that is missing".into()),
            none => Err(by_hand(none, &host, " there")),
        };
    }
    let mut g = state.tools.lock();
    for e in &can {
        if !g.asked.iter().chain(&g.coming).any(|n| n == e.name) {
            g.asked.push(e.name.into());
        }
        g.failed.retain(|(n, ..)| n != e.name);
    }
    drop(g);
    state.tools.asked.notify_all();
    let names: Vec<&str> = can.iter().map(|e| e.name).collect();
    let mut out = format!(
        "installing {}: the notice goes once it is there",
        list(&names)
    );
    if !cannot.is_empty() {
        out.push_str(&format!(". {}", by_hand(&cannot, &host, " there")));
    }
    Ok(out)
}

/// Every name, for a message.
pub fn all_names() -> String {
    let names: Vec<&str> = ITEMS.iter().map(|i| i.name).collect();
    names.join(", ")
}

/// What an unseen install says when the system wants a password for `e`.
pub fn wants_password(name: &str) -> String {
    format!("it {PASSWORD}: run `mmrc install {name}` on that machine")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::farm::Summary;
    use crate::offload::{Kind, Known, Outcome, There};

    const MAC: &str = "aarch64-apple-darwin";
    const LINUX: &str = "x86_64-unknown-linux-gnu";

    fn tools(have: &[&str], manager: Option<&str>) -> Tools {
        Tools {
            have: have.iter().map(|n| n.to_string()).collect(),
            manager: manager.map(String::from),
            ..Tools::default()
        }
    }

    fn row(name: &str, link: Link, host: &str, t: Tools) -> Row {
        Row {
            name: name.into(),
            manageable: link == Link::Peer,
            link,
            route: None,
            rtt_us: None,
            state: "up".into(),
            age_ms: None,
            summary: Summary {
                host_triple: host.into(),
                tools: Some(Box::new(t)),
                ..Summary::default()
            },
            history: Vec::new(),
            costs: None,
        }
    }

    /// The notes of `n` commands that failed on `mini` for want of `lacks`.
    fn failed(dir: &Path, n: usize, lacks: &[&str]) -> Notes {
        for i in 0..n {
            let args = ["test".into(), format!("t{i}").into()];
            let k = Known::of(Path::new("/r"), Kind::Tests, Path::new(""), &args);
            let there = There {
                machine: "mini",
                lacks,
                sure: true,
            };
            Notes::note(dir, &k, Outcome::OnlyThere, there, "it failed");
        }
        Notes::load(dir)
    }

    /// The one notice on `mini`, which has `theirs`: its text and what to do.
    fn on_mini(theirs: Tools, host: &str, notes: &Notes) -> Option<(String, String)> {
        let all: Vec<&str> = ITEMS.iter().map(|i| i.name).collect();
        let mut rows = [
            row("here", Link::Me, host, tools(&all, None)),
            row("mini", Link::Peer, host, theirs),
        ];
        notices(&|| notes.clone(), &mut rows);
        assert!(rows[0].summary.problems.is_empty());
        let p = &rows[1].summary.problems;
        assert!(p.len() < 2, "one notice: {p:?}");
        assert!(p.iter().all(|p| p.is_notice()));
        p.first().map(|p| (sentence("mini", p), p.fix.clone()))
    }

    #[test]
    fn every_name_is_one_thing_with_a_way_to_get_it() {
        let names: BTreeSet<&str> = ITEMS.iter().map(|i| i.name).collect();
        assert_eq!(names.len(), ITEMS.len());
        for i in ITEMS {
            assert!(!i.packages.is_empty(), "{}", i.name);
            for (m, packages) in i.packages {
                assert!(MANAGERS.iter().any(|(n, ..)| n == m), "{}: {m}", i.name);
                assert!(!packages.is_empty());
                // Handed to a program as they are.
                let plain = |p: &&str| !p.starts_with('-') && !p.contains(char::is_whitespace);
                assert!(packages.iter().all(plain), "{}", i.name);
            }
            assert!(i.words.iter().all(|w| *w == w.to_lowercase()));
        }
    }

    /// What the crates that look for them print.
    #[test]
    fn an_error_says_what_is_missing() {
        for (output, want) in [
            (
                "The system library `libavcodec` required by crate `ffmpeg-sys-next` was not found.",
                &["ffmpeg"][..],
            ),
            (
                "Package libavutil was not found in the pkg-config search path.",
                &["pkg-config", "ffmpeg"],
            ),
            (
                "The pkg-config command could not be found.",
                &["pkg-config"],
            ),
            (
                "failed to execute command: No such file or directory (os error 2)\n\
                 is `cmake` not installed?",
                &["cmake"],
            ),
            (
                "Could not find `protoc`. If `protoc` is installed, try setting the `PROTOC` \
                 environment variable",
                &["protoc"],
            ),
            (
                "NASM build failed. Make sure you have nasm installed or disable the \"asm\" \
                 feature.",
                &["nasm"],
            ),
            (
                "CMake was unable to find a build program corresponding to \"Ninja\".",
                &["cmake", "ninja"],
            ),
            ("ld: library 'avformat' not found", &["ffmpeg"]),
            ("/usr/bin/ld: cannot find -lssl: No such file", &["openssl"]),
            (
                "fatal error: 'libavcodec/avcodec.h' file not found",
                &["ffmpeg"],
            ),
            (
                "Unable to find libclang: \"couldn't find any valid shared libraries\"",
                &["libclang"],
            ),
            ("sh: ffprobe: command not found", &["ffmpeg"]),
            // Only what is said not to be there, and only as a word.
            ("   Compiling cmake v0.1.54", &[]),
            ("error: file recmaker not found", &[]),
            ("thread 'x' panicked: assertion failed", &[]),
        ] {
            assert_eq!(named(output), want, "{output}");
        }
    }

    #[test]
    fn a_machine_lacks_what_this_one_has() {
        let mine = tools(&["cmake", "ffmpeg", "opus"], None);
        let mut theirs = tools(&["cmake", "nasm"], None);
        assert_eq!(lacking(&mine, &theirs), ["ffmpeg", "opus"]);
        theirs.skip.push("ffmpeg".into());
        assert_eq!(lacking(&mine, &theirs), ["opus"]);
    }

    /// The case it is made for: a Mac without Homebrew that lacks most of it.
    #[test]
    fn a_mac_without_homebrew_gets_one_notice_that_says_what_to_do() {
        let none = Notes::default();
        let mut have: Vec<&str> = ITEMS.iter().map(|i| i.name).collect();
        have.retain(|n| !["cmake", "pkg-config", "nasm", "protoc", "ffmpeg", "opus"].contains(n));
        let (text, fix) = on_mini(tools(&have, None), MAC, &none).unwrap();
        assert_eq!(
            text,
            "mini is missing cmake, pkg-config, nasm, protoc and ffmpeg: commands that need \
             them stay here"
        );
        assert_eq!(
            fix,
            "mmrc farm install mini cmake pkg-config nasm protoc; install Homebrew on mini \
             (https://brew.sh), and mmrc can add ffmpeg with it"
        );
        // Its tools came by themselves; commands need ffmpeg.
        let td = tempfile::tempdir().unwrap();
        let notes = failed(td.path(), 26, &["ffmpeg"]);
        have.extend(["cmake", "pkg-config", "nasm", "protoc"]);
        let (text, fix) = on_mini(tools(&have, None), MAC, &notes).unwrap();
        assert_eq!(text, "mini is missing ffmpeg: 26 commands stay here");
        assert!(fix.starts_with("install Homebrew on mini"), "{fix}");
        // Homebrew is there: a yes is enough.
        let mut brew = tools(&have, Some("brew"));
        let (_, fix) = on_mini(brew.clone(), MAC, &notes).unwrap();
        assert_eq!(fix, "mmrc farm install mini ffmpeg");
        brew.coming.push("ffmpeg".into());
        let (text, _) = on_mini(brew.clone(), MAC, &notes).unwrap();
        assert_eq!(text, "mini is installing ffmpeg");
        // It is there, or gone without: nothing more is said.
        have.push("ffmpeg");
        assert_eq!(on_mini(tools(&have, None), MAC, &notes), None);
        brew.coming.clear();
        brew.skip.push("ffmpeg".into());
        assert_eq!(on_mini(brew, MAC, &notes), None);
    }

    #[test]
    fn a_password_is_asked_for_only_where_the_system_does() {
        let td = tempfile::tempdir().unwrap();
        let notes = failed(td.path(), 1, &["ffmpeg"]);
        let mut apt = tools(&["cmake"], Some("apt-get"));
        let (text, fix) = on_mini(apt.clone(), LINUX, &notes).unwrap();
        assert_eq!(text, "mini is missing ffmpeg: 1 command stays here");
        assert_eq!(fix, "mmrc farm install mini ffmpeg");
        apt.failed.push(("ffmpeg".into(), wants_password("ffmpeg")));
        let (text, fix) = on_mini(apt, LINUX, &notes).unwrap();
        assert!(text.contains("could not be installed: it needs a password"));
        assert_eq!(fix, "run `mmrc install ffmpeg` on mini");
        // Nothing to install it with.
        let (_, fix) = on_mini(tools(&[], None), LINUX, &notes).unwrap();
        assert_eq!(fix, "install ffmpeg on mini by hand");
    }

    /// No word from a machine that doesn't say what it has, nor of one of another platform.
    #[test]
    fn only_machines_that_take_the_commands_are_compared() {
        let load = || -> Notes { panic!("nothing to look up") };
        let mut old = row("old", Link::Peer, MAC, Tools::default());
        old.summary.tools = None;
        let me = row("here", Link::Me, MAC, tools(&["cmake"], None));
        let mut rows = [
            me,
            old,
            row("linux", Link::Peer, LINUX, Tools::default()),
            row("client", Link::Client, MAC, Tools::default()),
        ];
        notices(&load, &mut rows);
        assert!(rows.iter().all(|r| r.summary.problems.is_empty()));
        // Nor before this machine looked.
        rows[0].summary.tools = None;
        rows[2].summary.host_triple = MAC.into();
        notices(&load, &mut rows);
        assert!(rows.iter().all(|r| r.summary.problems.is_empty()));
    }

    #[test]
    fn a_yes_names_what_is_offered_and_nothing_else() {
        let p = |fix: &str| Problem {
            code: MISSING.into(),
            text: "missing cmake: 1 command stays here".into(),
            fix: fix.into(),
        };
        assert_eq!(
            offered(&p(
                "mmrc farm install mini cmake nasm; install ffmpeg on mini by hand"
            )),
            ["cmake", "nasm"]
        );
        assert!(offered(&p("install Homebrew on mini, and mmrc can add ffmpeg")).is_empty());
        assert!(offered(&p("run `mmrc install ffmpeg` on mini")).is_empty());
        let mut r = row("mini", Link::Peer, MAC, Tools::default());
        assert_eq!(answer(&r), None);
        r.summary.problems.push(p("mmrc farm install mini cmake"));
        assert_eq!(
            answer(&r),
            Some(Action::Tools {
                names: vec!["cmake".into()],
                without: false
            })
        );
    }

    #[test]
    fn libraries_come_from_the_systems_own_manager() {
        let names = |n: &[&str]| n.iter().map(|n| n.to_string()).collect::<Vec<_>>();
        let of = |n: &[&str], have: &[&str], m: Option<&str>| -> (Vec<String>, Vec<&str>) {
            let (can, none) = split(&names(n), &names(have), m);
            let can = can.iter().flat_map(|e| e.steps.iter().map(Step::text));
            (can.collect(), none)
        };
        let brew = (vec!["brew install ffmpeg".to_string()], vec![]);
        assert_eq!(of(&["ffmpeg"], &[], Some("brew")), brew);
        assert_eq!(
            of(&["openssl", "opus"], &["opus"], Some("apt-get")).0,
            ["sudo apt-get install -y libssl-dev"]
        );
        assert_eq!(of(&["ffmpeg"], &[], None), (vec![], vec!["ffmpeg"]));
        assert_eq!(of(&["alsa"], &[], Some("brew")).1, ["alsa"]);
        assert_eq!(of(&["rm -rf"], &[], Some("brew")), (vec![], vec![]));
    }
    /// A member names things of the list; anything else it says is refused, and nothing is run.
    #[test]
    fn a_member_can_only_name_what_is_on_the_list() {
        let td = tempfile::tempdir().unwrap();
        let paths = crate::config::Paths {
            dir: td.path().join("state"),
            socket: td.path().join("state/d.sock"),
            config_file: td.path().join("config.toml"),
        };
        let opts = crate::daemon::server::Options::for_paths(&paths);
        let state = State::new(&paths, crate::config::Config::default(), opts);
        for bad in [
            "https://example.com/cmake.tar.gz",
            "/tmp/cmake",
            "cmake; id",
            "--help",
            "",
        ] {
            let names = ["cmake".to_string(), bad.to_string()];
            let why = asked(&state, &names, false).unwrap_err();
            assert!(
                why.contains("is nothing this machine's mmrc installs"),
                "{why}"
            );
            assert!(asked(&state, &names, true).is_err());
        }
        assert!(asked(&state, &[], false).is_err());
        assert!(asked(&state, &vec!["cmake".to_string(); ITEMS.len() + 1], false).is_err());
        assert!(state.tools.lock().asked.is_empty());
        assert!(!paths.config_file.exists());
        // To go without one is a line of the config.
        std::fs::write(&paths.config_file, "cores = 2\n").unwrap();
        asked(&state, &["ffmpeg".to_string()], true).unwrap();
        let text = std::fs::read_to_string(&paths.config_file).unwrap();
        assert!(text.contains("skip_tools = [\"ffmpeg\"]"), "{text}");
    }
}
