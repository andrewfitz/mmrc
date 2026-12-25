//! A local code-signing identity for macOS. macOS asks before a
//! login service reads an external drive, and remembers the answer for the program's signing
//! identity. A `cargo install` build carries only an ad-hoc signature, unique to that binary,
//! so every upgrade would be a new program and ask again, with the daemon blocked until
//! someone clicks Allow at that Mac. Instead each Mac gets its own self-signed certificate,
//! in a keychain of mmrc's own (`~/.mmrc/signing`, never on the user's keychain list), and
//! the service binary is signed with it: every build then has the same identity
//! (`identifier "dev.mmrc" and certificate leaf = H"…"`), and one Allow lasts.
//!
//! Made by `mmrc service install` (so by setup and by a peer upgrade's refresh); the daemon,
//! started by launchd from a binary not yet signed (after `cargo install`), signs it and runs
//! the signed one before it opens anything. Elsewhere than macOS nothing here runs.

use anyhow::{Context, bail};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// The signing identifier every signed mmrc carries.
pub const IDENTIFIER: &str = "dev.mmrc";

/// The certificate's name (no host or user name: it is the same on every Mac).
const COMMON_NAME: &str = "mmrc local code signing";

const KEYCHAIN: &str = "mmrc.keychain-db";
const PASSWORD: &str = "password";
const IDENTITY: &str = "identity";
const LOCK: &str = "lock";
/// The `HOME` codesign is given where it looks for an identity in the listed keychains only.
const HOME: &str = "home";
/// What codesign says there: macOS 26, then macOS 15.
const NOT_LISTED: [&str; 2] = [
    "no identity found",
    "The specified item could not be found in the keychain",
];

/// The tools, by absolute path: the system's, never one a `PATH` puts first.
const OPENSSL: &str = "/usr/bin/openssl";
const SECURITY: &str = "/usr/bin/security";
const CODESIGN: &str = "/usr/bin/codesign";

/// mmrc's signing identity in `dir`.
pub struct Signer {
    dir: PathBuf,
}

/// `program args`, its stdout; an error with its stderr if it fails.
fn run(program: &str, args: &[&str]) -> anyhow::Result<String> {
    run_at(program, args, None)
}

/// [`run`], with `home` as its `HOME` if given.
fn run_at(program: &str, args: &[&str], home: Option<&Path>) -> anyhow::Result<String> {
    let mut c = Command::new(program);
    if let Some(home) = home {
        c.env("HOME", home);
    }
    let o = c
        .args(args)
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("running {program}"))?;
    if !o.status.success() {
        bail!(
            "{program} {} failed ({}): {}",
            args.first().unwrap_or(&""),
            o.status,
            String::from_utf8_lossy(&o.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&o.stdout).into_owned())
}

/// The SHA-1 of the first code-signing identity `security find-identity` lists, valid or not
/// (a self-signed one is "not trusted", which codesign and macOS's privacy checks accept).
fn first_identity(listing: &str) -> Option<String> {
    listing.lines().find_map(|l| {
        let l = l.trim();
        let (n, rest) = l.split_once(") ")?;
        n.parse::<u32>().ok()?;
        let hash = rest.split_whitespace().next()?;
        (hash.len() == 40 && hash.chars().all(|c| c.is_ascii_hexdigit()))
            .then(|| hash.to_ascii_uppercase())
    })
}

/// Whether `requirement` (`codesign -d -r-`'s output) names identity `hash` and mmrc's
/// identifier.
fn requirement_is(requirement: &str, hash: &str) -> bool {
    let r = requirement.to_ascii_lowercase();
    r.contains(&format!("identifier \"{IDENTIFIER}\""))
        && r.contains(&format!(
            "certificate leaf = h\"{}\"",
            hash.to_ascii_lowercase()
        ))
}

impl Signer {
    /// `~/.mmrc/signing`.
    pub fn here() -> Signer {
        Signer::at(crate::fsutil::home_dir().join(".mmrc/signing"))
    }

    pub fn at(dir: PathBuf) -> Signer {
        Signer { dir }
    }

    fn keychain(&self) -> PathBuf {
        self.dir.join(KEYCHAIN)
    }

    fn keychain_arg(&self) -> String {
        self.keychain().display().to_string()
    }

    /// Serializes the identity's making and every signing (setup and a daemon at once).
    fn lock(&self) -> anyhow::Result<std::fs::File> {
        let f = crate::pool::open_lock(&self.dir.join(LOCK))
            .with_context(|| format!("opening {}", self.dir.join(LOCK).display()))?;
        if !crate::pool::flock(&f, crate::sys::LOCK_EX) {
            bail!("locking {}", self.dir.join(LOCK).display());
        }
        Ok(f)
    }

    fn password(&self) -> anyhow::Result<String> {
        let p = std::fs::read_to_string(self.dir.join(PASSWORD))?;
        Ok(p.trim().to_string())
    }

    /// The identity's hash, if it is made (its keychain and record are there).
    pub fn identity(&self) -> Option<String> {
        if !self.keychain().is_file() {
            return None;
        }
        let h = std::fs::read_to_string(self.dir.join(IDENTITY)).ok()?;
        let h = h.trim();
        (h.len() == 40).then(|| h.to_string())
    }

    /// The identity's hash, made first if it is not there yet.
    pub fn ensure(&self) -> anyhow::Result<String> {
        use crate::sys::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&self.dir)
            .with_context(|| format!("creating {}", self.dir.display()))?;
        let _l = self.lock()?;
        if let Some(h) = self.identity() {
            return Ok(h);
        }
        // A half-made one from an interrupted run goes first.
        let kc = self.keychain_arg();
        let _ = std::fs::remove_file(self.keychain());
        let mut pw = [0u8; 24];
        std::fs::File::open("/dev/urandom")
            .and_then(|mut f| std::io::Read::read_exact(&mut f, &mut pw))
            .context("reading /dev/urandom")?;
        let pw: String = pw.iter().map(|b| format!("{b:02x}")).collect();
        let pw_file = self.dir.join(PASSWORD);
        std::fs::write(&pw_file, &pw)?;
        crate::sys::fs::set_mode(&pw_file, 0o600)?;

        let work = self.dir.join(format!("make-{}", std::process::id()));
        std::fs::create_dir_all(&work)?;
        let made = (|| -> anyhow::Result<String> {
            let cnf = work.join("req.cnf");
            std::fs::write(
                &cnf,
                format!(
                    "[req]\ndistinguished_name=dn\nprompt=no\nx509_extensions=ext\n[dn]\n\
                     CN={COMMON_NAME}\n[ext]\nkeyUsage=critical,digitalSignature\n\
                     extendedKeyUsage=critical,codeSigning\nbasicConstraints=critical,CA:false\n"
                ),
            )?;
            let s = |p: &Path| p.display().to_string();
            let (key, cert, p12) = (
                work.join("key.pem"),
                work.join("cert.pem"),
                work.join("id.p12"),
            );
            run(
                OPENSSL,
                &[
                    "req",
                    "-x509",
                    "-newkey",
                    "rsa:2048",
                    "-nodes",
                    "-keyout",
                    &s(&key),
                    "-out",
                    &s(&cert),
                    "-days",
                    "36500",
                    "-config",
                    &s(&cnf),
                ],
            )?;
            let pass = format!("pass:{pw}");
            run(
                OPENSSL,
                &[
                    "pkcs12",
                    "-export",
                    "-inkey",
                    &s(&key),
                    "-in",
                    &s(&cert),
                    "-out",
                    &s(&p12),
                    "-passout",
                    &pass,
                ],
            )?;
            // A keychain of its own by path: never added to the user's search list.
            run(SECURITY, &["create-keychain", "-p", &pw, &kc])?;
            // No lock after a timeout or on sleep: the daemon signs unattended.
            run(SECURITY, &["set-keychain-settings", &kc])?;
            run(SECURITY, &["unlock-keychain", "-p", &pw, &kc])?;
            run(
                SECURITY,
                &["import", &s(&p12), "-k", &kc, "-P", &pw, "-T", CODESIGN],
            )?;
            // codesign may use the key without a dialog.
            run(
                SECURITY,
                &[
                    "set-key-partition-list",
                    "-S",
                    "apple-tool:,apple:",
                    "-s",
                    "-k",
                    &pw,
                    &kc,
                ],
            )?;
            let listing = run(SECURITY, &["find-identity", "-p", "codesigning", &kc])?;
            first_identity(&listing).context("the new identity is not listed")
        })();
        let _ = std::fs::remove_dir_all(&work);
        let hash = match made {
            Ok(h) => h,
            Err(e) => {
                let _ = std::fs::remove_file(self.keychain());
                return Err(e);
            }
        };
        std::fs::write(self.dir.join(IDENTITY), format!("{hash}\n"))?;
        Ok(hash)
    }

    /// A `HOME` of mmrc's own whose keychain list names the identity's keychain. Up to macOS 26
    /// codesign finds an identity only in a listed keychain, whatever `--keychain` says; the
    /// list is kept in a file under `HOME`, so the user's own stays as it is.
    fn listed_home(&self) -> anyhow::Result<PathBuf> {
        let home = self.dir.join(HOME);
        // Not there, `security` would have nowhere to keep it.
        std::fs::create_dir_all(home.join("Library/Preferences"))
            .with_context(|| format!("creating {}", home.display()))?;
        let kc = self.keychain_arg();
        let list = ["list-keychains", "-d", "user", "-s", &kc];
        run_at(SECURITY, &list, Some(&home))?;
        Ok(home)
    }

    /// Whether `bin` is signed with identity `hash` already.
    pub fn signed_with(bin: &Path, hash: &str) -> bool {
        Command::new(CODESIGN)
            .args(["-d", "-r-"])
            .arg(bin)
            .stdin(Stdio::null())
            .output()
            .is_ok_and(|o| {
                let t = format!(
                    "{}{}",
                    String::from_utf8_lossy(&o.stdout),
                    String::from_utf8_lossy(&o.stderr)
                );
                o.status.success() && requirement_is(&t, hash)
            })
    }

    /// `bin` (its real file, not a link to it) signed with identity `hash`: whether it was
    /// signed now (false: it was already). Signed in a copy beside it, put in place by a
    /// rename, so whoever runs it meanwhile runs the old one or the new one, whole.
    pub fn sign(&self, bin: &Path, hash: &str) -> anyhow::Result<bool> {
        use crate::sys::fs::PermissionsExt;
        let bin = bin
            .canonicalize()
            .with_context(|| format!("finding {}", bin.display()))?;
        if Signer::signed_with(&bin, hash) {
            return Ok(false);
        }
        let _l = self.lock()?;
        if Signer::signed_with(&bin, hash) {
            return Ok(false);
        }
        let name = bin
            .file_name()
            .map_or_else(|| "mmrc".into(), |n| n.to_string_lossy().into_owned());
        let tmp = bin.with_file_name(format!(".{name}.mmrc-sign-{}", std::process::id()));
        let _ = std::fs::remove_file(&tmp);
        let done = (|| -> anyhow::Result<()> {
            let was = stamp(&bin)?;
            std::fs::copy(&bin, &tmp)?;
            let mode = std::fs::metadata(&bin)?.permissions().mode();
            crate::sys::fs::set_mode(&tmp, mode)?;
            let kc = self.keychain_arg();
            run(SECURITY, &["unlock-keychain", "-p", &self.password()?, &kc])?;
            let t = tmp.display().to_string();
            let args = [
                "-f",
                "-s",
                hash,
                "--keychain",
                &kc,
                "-i",
                IDENTIFIER,
                "--timestamp=none",
                &t,
            ];
            match run(CODESIGN, &args) {
                Err(e) if NOT_LISTED.iter().any(|m| e.to_string().contains(m)) => {
                    run_at(CODESIGN, &args, Some(&self.listed_home()?))?
                }
                signed => signed?,
            };
            run(CODESIGN, &["-v", &t])?;
            put_over(&tmp, &bin, was)
        })();
        if done.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        done.map(|()| true)
            .with_context(|| format!("signing {}", bin.display()))
    }
}

/// Which file `bin` is and as of when: its inode, size and time of change.
fn stamp(bin: &Path) -> std::io::Result<(u64, u64, i64, i64)> {
    use crate::sys::fs::MetadataExt;
    let m = std::fs::metadata(bin)?;
    Ok((m.ino(), m.len(), m.mtime(), m.mtime_nsec()))
}

/// Put `signed`, a copy of `bin` as it `was`, in its place; an error if another was installed
/// there meanwhile (it is signed when the daemon next starts).
fn put_over(signed: &Path, bin: &Path, was: (u64, u64, i64, i64)) -> anyhow::Result<()> {
    anyhow::ensure!(stamp(bin)? == was, "another was installed meanwhile");
    std::fs::rename(signed, bin)?;
    Ok(())
}

/// For the daemon launchd starts: if this Mac has an identity and the running binary is not
/// signed with it, sign the binary and return it, to be run in this process's place before it
/// opens anything (the running image keeps its old signature). `None`: nothing to do.
pub fn sign_running_binary() -> Option<PathBuf> {
    let signer = Signer::here();
    let hash = signer.identity()?;
    let exe = std::env::current_exe().ok()?.canonicalize().ok()?;
    if Signer::signed_with(&exe, &hash) {
        return None;
    }
    let program = crate::service::program().ok();
    let stamped = program
        .as_deref()
        .is_some_and(crate::service::stamp_matches);
    match signer.sign(&exe, &hash) {
        Ok(true) => {
            // The service was installed from this binary: still is, signed.
            if stamped && let Some(p) = &program {
                crate::service::write_stamp(p);
            }
            Some(exe)
        }
        Ok(false) => None,
        Err(e) => {
            tracing::warn!("could not sign {}: {e:#}", exe.display());
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_listing_and_requirement_parse() {
        let listing = "Policy: Code Signing\n  Matching identities\n  1) \
                       070DE24AA4781AD403E520B267EFF2148F157459 \"mmrc local code signing\" \
                       (CSSMERR_TP_NOT_TRUSTED)\n     1 identities found\n";
        let h = first_identity(listing).unwrap();
        assert_eq!(h, "070DE24AA4781AD403E520B267EFF2148F157459");
        assert_eq!(first_identity("     0 valid identities found\n"), None);
        let req = "designated => identifier \"dev.mmrc\" and certificate leaf = \
                   H\"070de24aa4781ad403e520b267eff2148f157459\"\n";
        assert!(requirement_is(req, &h));
        assert!(!requirement_is(&req.replace("dev.mmrc", "other"), &h));
        assert!(!requirement_is(req, &"0".repeat(40)));
    }

    /// A binary installed while the one before it is being signed stays.
    #[cfg(unix)]
    #[test]
    fn a_binary_installed_meanwhile_stays() {
        let d = tempfile::tempdir().unwrap();
        let (bin, new, signed) = (
            d.path().join("bin"),
            d.path().join("new"),
            d.path().join("signed"),
        );
        std::fs::write(&bin, "old").unwrap();
        let was = stamp(&bin).unwrap();
        std::fs::write(&new, "new").unwrap();
        std::fs::rename(&new, &bin).unwrap();
        std::fs::write(&signed, "old, signed").unwrap();
        assert!(put_over(&signed, &bin, was).is_err());
        assert_eq!(std::fs::read_to_string(&bin).unwrap(), "new");
        put_over(&signed, &bin, stamp(&bin).unwrap()).unwrap();
        assert_eq!(std::fs::read_to_string(&bin).unwrap(), "old, signed");
    }

    /// The real tools, on a copy of this test program (built as mmrc is; one of the system's own
    /// may not run once another signs it): an identity made in a directory of its
    /// own (no keychain list touched), the copy signed with it once, then left alone; the
    /// signed copy runs. A second identity's hash differs, so it would sign again.
    #[cfg(target_os = "macos")]
    #[test]
    fn signs_a_binary_with_a_local_identity() {
        let d = tempfile::tempdir().unwrap();
        let list = || run(SECURITY, &["list-keychains", "-d", "user"]).unwrap();
        let listed = list();
        let s = Signer::at(d.path().join("signing"));
        assert_eq!(s.identity(), None);
        let h = s.ensure().unwrap();
        assert_eq!(s.identity().as_deref(), Some(h.as_str()));
        assert_eq!(s.ensure().unwrap(), h, "made once");
        let bin = d.path().join("program");
        let me = std::env::current_exe().unwrap();
        std::fs::copy(&me, &bin).unwrap();
        assert!(!Signer::signed_with(&bin, &h));
        assert!(s.sign(&bin, &h).unwrap());
        assert!(Signer::signed_with(&bin, &h));
        assert!(!s.sign(&bin, &h).unwrap(), "already signed");
        assert_eq!(list(), listed, "the user's list stays as it is");
        let ran = Command::new(&bin).args(["--list", "no such test"]).output();
        let ran = ran.unwrap();
        assert!(ran.status.success(), "{ran:?}");
        // A link is followed: the file it names is signed, the link stays a link.
        let other = d.path().join("program2");
        std::fs::copy(&me, &other).unwrap();
        let link = d.path().join("link");
        crate::sys::fs::symlink(&other, &link).unwrap();
        assert!(s.sign(&link, &h).unwrap());
        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(Signer::signed_with(&other, &h));
        let leftovers: Vec<_> = std::fs::read_dir(d.path())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().contains("mmrc-sign"))
            .collect();
        assert!(leftovers.is_empty());
        let s2 = Signer::at(d.path().join("signing2"));
        assert_ne!(s2.ensure().unwrap(), h);
    }
}
