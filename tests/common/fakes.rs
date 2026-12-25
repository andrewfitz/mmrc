//! Fake `brew`, `rustup`, `cargo install` and login shell for setup tests: tests never run the
//! real ones, and never edit a real profile. Each machine of a test (this one, a peer) gets its
//! own `Fakes` dir; every fake appends its argv to `<dir>/calls.log`.
//!
//! - `brew list --versions <f>` prints `<f> <v>` from `<dir>/brew-<f>` (exit 1 without it);
//!   `brew info --json=v2 <f>` prints the stable version from `<dir>/brew-<f>-available`;
//!   `brew install|upgrade rust` makes the available version the installed one and links
//!   `$HOMEBREW_PREFIX/opt/rust` to the local sysroot; `brew install rustup` creates
//!   `$HOMEBREW_PREFIX/opt/rustup/bin/{rustup, rustc}` (keg-only: nothing in `bin`);
//!   `brew update` only logs. `brew uses --installed <f>` prints `<dir>/brew-<f>-uses`;
//!   `brew uninstall <f>` refuses (exit 1) while that lists a formula or `<f>` is not
//!   installed, else forgets it and removes `$HOMEBREW_PREFIX/bin/rustc` and `opt/<f>` (never
//!   the keg itself, which installs link); `brew link --force <f>` links each
//!   `$HOMEBREW_PREFIX/opt/<f>/bin/*` into `$HOMEBREW_PREFIX/bin`, refusing (exit 1) one that
//!   is there already.
//! - `rustup toolchain install <t> ...` links `$RUSTUP_HOME/toolchains/<t>[-<host>]` (`<t>` as
//!   it is when it names a host already) to `<dir>/toolchain-<t>` when there is one, else to
//!   the local sysroot; `toolchain list` lists that dir, marking the default; `rustup default`
//!   prints the default (or exits 1), `rustup default <t>` sets it (`$RUSTUP_HOME/fake-default`).
//!   `rustup target add [--toolchain <t>] <target>...` links each
//!   `$RUSTUP_HOME/toolchains/<t>[-<host>]/lib/rustlib/<target>` to `<dir>/targets/<target>`
//!   (exit 1 without it), first waiting for `<dir>/target-add.go` while
//!   `<dir>/target-add.hold` exists (it writes `<dir>/target-add.started` then).
//!   The fake `rustup` is not on `PATH`: a machine has rustup once [`Fakes::install_rustup`]
//!   (or `brew install rustup`) put it somewhere.
//! - The `rustc` proxy execs `$RUSTUP_HOME/toolchains/<default>/bin/rustc`.
//! - `cargo install ... --root R` copies the mmrc binary to `R/bin/mmrc`.
//! - The login shell (`<dir>/sh`): with `-lc`, it sources only `$HOME/.profile`, then runs the
//!   command; otherwise it is `/bin/sh` (it is first on `PATH` as `sh`).
//! - `sysctl -n <k>...` prints each value from `<dir>/sysctl.d/<k>` (exit 1 if one is unset);
//!   `sysctl -w <k>=<v>...` sets each, unless `<dir>/sysctl.d/<k>.refuse` lists `<v>` (then it
//!   says "Invalid argument" and exits 1). Setup finds it through `MMRC_TEST_SYSCTL`.
//! - `sudo <argv>` (`MMRC_TEST_SUDO`; also first on `PATH`, shadowing the real one): with
//!   `<dir>/sudo.deny`, fails as for a user not in sudoers; otherwise runs
//!   `/usr/sbin/sysctl` as the fake `sysctl`; `/usr/bin/install ... <src> <dst>` copies `<src>`
//!   to `<dir>/installed/<file name of dst>`; `/bin/rm -f <dst>` removes that copy;
//!   `/bin/launchctl ...` only logs (`bootstrap` fails with `<dir>/launchctl.bootstrap-fail`).
//!   Anything else exits 1.

use super::loopback::write_script;
use std::path::{Path, PathBuf};
use std::process::Command;

/// One machine's fakes: `brew`, `cargo` and the login shell `sh` in `dir`; `rustup` and its
/// `rustc` proxy in `dir/libexec`. Its `PATH` is [`Fakes::path`]: `dir`, then the system's
/// `/usr/bin` and `/bin` without the Rust, Homebrew and mmrc tools a machine may have there.
pub struct Fakes {
    pub dir: PathBuf,
}

/// `dir`: a link to each program in `/usr/bin` and `/bin` (the first of a name), except the
/// Rust tools (`rust*`, `cargo*`), `brew` and `mmrc*` a system may have there (a distribution's
/// `rustup` package puts `rustup`, `rustc` and `cargo` in `/usr/bin`).
fn system_tools(dir: &Path) {
    std::fs::create_dir_all(dir).unwrap();
    for sys in ["/usr/bin", "/bin"] {
        for e in std::fs::read_dir(sys).into_iter().flatten().flatten() {
            let name = e.file_name();
            let n = name.to_string_lossy();
            if n.starts_with("rust")
                || n.starts_with("cargo")
                || n.starts_with("mmrc")
                || n == "brew"
            {
                continue;
            }
            let link = dir.join(&name);
            if std::fs::symlink_metadata(&link).is_err() {
                std::os::unix::fs::symlink(e.path(), link).unwrap();
            }
        }
    }
}

/// `p` as one single-quoted shell word.
fn sq(p: &Path) -> String {
    format!("'{}'", p.display().to_string().replace('\'', r"'\''"))
}

impl Fakes {
    /// Fakes in `root` whose installs all link `local_sysroot` (a clone of a real sysroot) and
    /// whose `cargo install` copies `bin`.
    pub fn new(root: &Path, local_sysroot: &Path, bin: &Path) -> Fakes {
        let dir = root.to_path_buf();
        std::fs::create_dir_all(dir.join("libexec")).unwrap();
        let out = Command::new(local_sysroot.join("bin/rustc"))
            .arg("-vV")
            .output()
            .unwrap();
        let vv = String::from_utf8(out.stdout).unwrap();
        let host = vv
            .lines()
            .find_map(|l| l.strip_prefix("host: "))
            .unwrap_or_else(|| panic!("no host in {vv}"))
            .to_string();
        let (d, s, b) = (sq(&dir), sq(local_sysroot), sq(bin));
        let log = |name: &str| format!("printf '%s %s\\n' {name} \"$*\" >> {d}/calls.log");

        write_script(
            &dir.join("brew"),
            &format!(
                r#"#!/bin/sh
{log}
D={d}
case "$1" in
list)
  f=$3
  [ "$2" = --versions ] && [ -f "$D/brew-$f" ] || exit 1
  echo "$f $(cat "$D/brew-$f")" ;;
info)
  f=$3
  [ -f "$D/brew-$f-available" ] || exit 1
  printf '{{"formulae":[{{"versions":{{"stable":"%s"}}}}]}}\n' "$(cat "$D/brew-$f-available")" ;;
install|upgrade)
  case "$2" in
  rust)
    cp "$D/brew-rust-available" "$D/brew-rust" || exit 1
    mkdir -p "$HOMEBREW_PREFIX/opt" && ln -sfn {s} "$HOMEBREW_PREFIX/opt/rust" ;;
  rustup)
    mkdir -p "$HOMEBREW_PREFIX/opt/rustup/bin" &&
      ln -sf "$D/libexec/rustup" "$HOMEBREW_PREFIX/opt/rustup/bin/rustup" &&
      ln -sf "$D/libexec/rustc" "$HOMEBREW_PREFIX/opt/rustup/bin/rustc" ;;
  *) exit 1 ;;
  esac ;;
update) ;;
uses)
  f=$3
  [ "$2" = --installed ] || exit 1
  [ ! -f "$D/brew-$f-uses" ] || cat "$D/brew-$f-uses" ;;
uninstall)
  f=$2
  [ -f "$D/brew-$f" ] || {{ echo "Error: No such keg: $f" >&2; exit 1; }}
  if [ -s "$D/brew-$f-uses" ]; then
    echo "Error: Refusing to uninstall $f because it is required by $(cat "$D/brew-$f-uses")" >&2
    exit 1
  fi
  rm -f "$D/brew-$f" "$HOMEBREW_PREFIX/bin/rustc" "$HOMEBREW_PREFIX/opt/$f" ;;
link)
  [ "$2" = --force ] || exit 1
  f=$3
  mkdir -p "$HOMEBREW_PREFIX/bin" || exit 1
  for p in "$HOMEBREW_PREFIX/opt/$f/bin/"*; do
    t="$HOMEBREW_PREFIX/bin/${{p##*/}}"
    if [ -e "$t" ] || [ -L "$t" ]; then
      echo "Error: Could not symlink bin/${{p##*/}}: target exists" >&2; exit 1
    fi
    ln -s "$p" "$t" || exit 1
  done ;;
*) exit 1 ;;
esac
"#,
                log = log("brew"),
            ),
        );

        write_script(
            &dir.join("libexec/rustup"),
            &format!(
                r#"#!/bin/sh
{log}
D={d}
R=${{RUSTUP_HOME:-$HOME/.rustup}}
H='{host}'
full() {{ case $1 in *-apple-darwin|*-linux-gnu|*-linux-musl|*-windows-msvc|*-windows-gnu) echo "$1" ;; *) echo "$1-$H" ;; esac; }}
case "$1" in
--version) echo "rustup 1.28.2 (fake)" ;;
toolchain)
  case "$2" in
  install)
    t=$(full "$3")
    src={s}
    [ ! -e "$D/toolchain-$t" ] || src="$D/toolchain-$t"
    mkdir -p "$R/toolchains" && {{ [ -e "$R/toolchains/$t" ] || ln -s "$src" "$R/toolchains/$t"; }} ;;
  list)
    d=$(cat "$R/fake-default" 2>/dev/null)
    n=0
    for p in "$R"/toolchains/*; do
      [ -e "$p" ] || continue
      n=1
      t=${{p##*/}}
      if [ "$t" = "$d" ]; then echo "$t (default)"; else echo "$t"; fi
    done
    [ $n = 1 ] || echo "no installed toolchains" ;;
  *) exit 1 ;;
  esac ;;
target)
  [ "$2" = add ] || exit 1
  shift 2
  tc=$(cat "$R/fake-default" 2>/dev/null)
  ts=
  while [ $# -gt 0 ]; do
    case $1 in
    --toolchain) tc=$2; shift ;;
    *) ts="$ts $1" ;;
    esac
    shift
  done
  t=$(full "$tc")
  if [ -e "$D/target-add.hold" ]; then
    : > "$D/target-add.started"
    while [ ! -e "$D/target-add.go" ]; do sleep 0.05; done
  fi
  for x in $ts; do
    [ -d "$D/targets/$x" ] || {{ echo "error: no std for $x" >&2; exit 1; }}
    mkdir -p "$R/toolchains/$t/lib/rustlib" && ln -sfn "$D/targets/$x" "$R/toolchains/$t/lib/rustlib/$x" || exit 1
  done ;;
default)
  if [ -n "$2" ]; then
    mkdir -p "$R" && full "$2" > "$R/fake-default"
  else
    d=$(cat "$R/fake-default" 2>/dev/null)
    [ -n "$d" ] || {{ echo "error: no default toolchain configured" >&2; exit 1; }}
    echo "$d (default)"
  fi ;;
*) exit 1 ;;
esac
"#,
                log = log("rustup"),
            ),
        );

        write_script(
            &dir.join("libexec/rustc"),
            r#"#!/bin/sh
R=${RUSTUP_HOME:-$HOME/.rustup}
d=$(cat "$R/fake-default" 2>/dev/null) || { echo "rustc proxy: no default toolchain" >&2; exit 1; }
exec "$R/toolchains/$d/bin/rustc" "$@"
"#,
        );

        write_script(
            &dir.join("cargo"),
            &format!(
                r#"#!/bin/sh
{log}
[ "$1" = install ] || exit 1
root=
while [ $# -gt 0 ]; do
  if [ "$1" = --root ]; then root=$2; shift; fi
  shift
done
[ -n "$root" ] || exit 1
mkdir -p "$root/bin" && cp {b} "$root/bin/mmrc"
"#,
                log = log("cargo"),
            ),
        );

        write_script(
            &dir.join("sysctl"),
            &format!(
                r#"#!/bin/sh
{log}
S={d}/sysctl.d
case "$1" in
-n)
  shift
  for k in "$@"; do
    [ -f "$S/$k" ] || {{ echo "sysctl: unknown oid '$k'" >&2; exit 1; }}
    cat "$S/$k"
  done ;;
-w)
  shift
  rc=0
  for kv in "$@"; do
    k=${{kv%%=*}}; v=${{kv#*=}}
    if [ -f "$S/$k.refuse" ] && grep -qx "$v" "$S/$k.refuse"; then
      echo "sysctl: $kv: Invalid argument" >&2; rc=1; continue
    fi
    old=$(cat "$S/$k" 2>/dev/null)
    mkdir -p "$S" && echo "$v" > "$S/$k"
    echo "$k: $old -> $v"
  done
  exit $rc ;;
*) exit 1 ;;
esac
"#,
                log = log("sysctl"),
            ),
        );

        write_script(
            &dir.join("sudo"),
            &format!(
                r#"#!/bin/sh
{log}
D={d}
if [ -f "$D/sudo.deny" ]; then
  echo "$(id -un) is not in the sudoers file." >&2; exit 1
fi
case "$1" in
/usr/sbin/sysctl) shift; exec "$D/sysctl" "$@" ;;
/usr/bin/install)
  for a in "$@"; do src=$dst; dst=$a; done
  mkdir -p "$D/installed" && cp "$src" "$D/installed/${{dst##*/}}" ;;
/bin/launchctl)
  if [ "$2" = bootstrap ] && [ -f "$D/launchctl.bootstrap-fail" ]; then
    echo "Bootstrap failed: 5: Input/output error" >&2; exit 5
  fi ;;
/bin/rm)
  for a in "$@"; do dst=$a; done
  rm -f "$D/installed/${{dst##*/}}" ;;
*) echo "fake sudo: refusing $*" >&2; exit 1 ;;
esac
"#,
                log = log("sudo"),
            ),
        );

        write_script(
            &dir.join("sh"),
            r#"#!/bin/sh
# As a login shell (-l, -lc) it reads only $HOME/.profile; otherwise (it is first on PATH as
# `sh`) it is /bin/sh.
case $1 in
-l|-lc) if [ -f "$HOME/.profile" ]; then . "$HOME/.profile"; fi ;;
esac
case $1 in
-lc) shift; exec /bin/sh -c "$@" ;;
-l) shift; exec /bin/sh "$@" ;;
esac
exec /bin/sh "$@"
"#,
        );
        system_tools(&dir.join("system"));
        Fakes { dir }
    }

    /// The `PATH` of this machine: the fakes, then [`system_tools`].
    pub fn path(&self) -> String {
        format!(
            "{}:{}",
            self.dir.display(),
            self.dir.join("system").display()
        )
    }

    /// Every call logged so far, as `<tool> <args>`.
    pub fn calls(&self) -> Vec<String> {
        std::fs::read_to_string(self.dir.join("calls.log"))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    /// What `brew` says of `formula`: installed (`None`: not) and available versions.
    pub fn set_brew(&self, formula: &str, installed: Option<&str>, available: &str) {
        let f = self.dir.join(format!("brew-{formula}"));
        match installed {
            Some(v) => std::fs::write(&f, v).unwrap(),
            None => {
                let _ = std::fs::remove_file(&f);
            }
        }
        std::fs::write(
            self.dir.join(format!("brew-{formula}-available")),
            available,
        )
        .unwrap();
    }

    /// What `brew uses --installed <formula>` lists: these formulae.
    pub fn set_brew_uses(&self, formula: &str, users: &[&str]) {
        let mut text = users.join("\n");
        text.push('\n');
        std::fs::write(self.dir.join(format!("brew-{formula}-uses")), text).unwrap();
    }

    /// `<home>/.cargo/bin/{rustup, rustc}`: the fake rustup and a proxy.
    pub fn install_rustup(&self, home: &Path) {
        let bin = home.join(".cargo/bin");
        std::fs::create_dir_all(&bin).unwrap();
        for tool in ["rustup", "rustc"] {
            std::os::unix::fs::symlink(self.dir.join("libexec").join(tool), bin.join(tool))
                .unwrap();
        }
    }

    /// The fake `sysctl` reports `k` = `v`.
    pub fn set_sysctl(&self, k: &str, v: u32) {
        let d = self.dir.join("sysctl.d");
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join(k), format!("{v}\n")).unwrap();
    }

    /// The fake `sysctl -w` refuses `k` = `v`.
    pub fn refuse_sysctl(&self, k: &str, v: u32) {
        let d = self.dir.join("sysctl.d");
        std::fs::create_dir_all(&d).unwrap();
        let f = d.join(format!("{k}.refuse"));
        let mut text = std::fs::read_to_string(&f).unwrap_or_default();
        text.push_str(&format!("{v}\n"));
        std::fs::write(f, text).unwrap();
    }

    /// The fake `sudo` fails as for a user not in sudoers (`true`), or runs commands again.
    pub fn deny_sudo(&self, deny: bool) {
        let f = self.dir.join("sudo.deny");
        if deny {
            std::fs::write(f, "").unwrap();
        } else {
            let _ = std::fs::remove_file(f);
        }
    }

    /// The fake `sysctl -w` takes every value of `k` again.
    pub fn allow_sysctl(&self, k: &str) {
        let _ = std::fs::remove_file(self.dir.join("sysctl.d").join(format!("{k}.refuse")));
    }

    /// What the fake `sysctl` holds for `k`.
    pub fn sysctl(&self, k: &str) -> Option<u32> {
        std::fs::read_to_string(self.dir.join("sysctl.d").join(k))
            .ok()
            .and_then(|v| v.trim().parse().ok())
    }

    /// What the fake `sudo` installed as `name` (`/usr/bin/install ... <dst>`).
    pub fn installed(&self, name: &str) -> Option<String> {
        std::fs::read_to_string(self.dir.join("installed").join(name)).ok()
    }

    /// `<dir>/sh`: with `-lc`, sources `$HOME/.profile`, then runs the command.
    pub fn login_shell(&self) -> PathBuf {
        self.dir.join("sh")
    }
}
