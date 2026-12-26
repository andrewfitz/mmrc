//! Where a cargo command for another platform runs (`cargo test --target <triple>`): on a
//! machine of the farm that is that platform, else on one that runs its programs emulated, else
//! here, cross-compiled. Pure logic; [`crate::cli::cargo`] asks it and carries the answer out.

use serde::{Deserialize, Serialize};
use std::ffi::{OsStr, OsString};

/// What a cargo command does with what it builds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Work {
    /// It links programs or libraries for the target.
    Builds,
    /// It runs them too.
    Runs,
    /// It only checks the source. Its build scripts compile C for the target all the same, which
    /// a machine of that platform has a compiler for.
    Checks,
}

/// What `subcommand` does with the target's programs; `None` for one that stays here: it writes
/// nothing a program runs, nor does it end with what it says (`doc`).
/// `no_run`: it was given `--no-run`.
pub fn work(subcommand: &str, no_run: bool) -> Option<Work> {
    match subcommand {
        "build" | "b" => Some(Work::Builds),
        "test" | "t" | "bench" | "nextest" if no_run => Some(Work::Builds),
        "test" | "t" | "bench" | "nextest" | "run" | "r" => Some(Work::Runs),
        "check" | "c" | "clippy" => Some(Work::Checks),
        _ => None,
    }
}

/// The targets cargo's arguments name (`--target X`, `--target=X`), those after a `--` apart,
/// which are the program's own.
pub fn targets_in(args: &[OsString]) -> Vec<String> {
    let mut out = Vec::new();
    let mut it = args.iter().take_while(|a| *a != OsStr::new("--"));
    while let Some(a) = it.next() {
        // One that is no text names no target.
        let Some(a) = a.to_str() else { continue };
        let value = match a.strip_prefix("--target") {
            Some("") => it.next().and_then(|v| v.to_str()),
            Some(v) => v.strip_prefix('='),
            None => None,
        };
        out.extend(value.filter(|v| !v.is_empty()).map(str::to_string));
    }
    out
}

/// A machine of the farm, as far as this choice goes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Machine {
    pub name: String,
    /// Its host triple.
    pub host: String,
    /// The other hosts whose programs it runs, emulated.
    pub runs: Vec<String>,
    /// It is connected and takes whole commands of other machines.
    pub takes: bool,
    /// Why it is away for a short while only: `is being upgraded`.
    #[serde(default)]
    pub coming: Option<String>,
    /// Compiles waiting there for a slot, and its slots.
    pub queued: u32,
    pub slots: u32,
}

impl Machine {
    /// It gets no command, and none waits for it.
    pub fn rule_out(&mut self) {
        self.takes = false;
        self.coming = None;
    }
}

/// What it takes to build for a target.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// A desktop or server system, which a machine of a farm may be.
    System,
    /// An Apple device or its simulator: built on any Mac, and only there.
    AppleDevice,
    /// Built on any machine alike, by what comes with Rust or a kit the user set up: WebAssembly,
    /// bare metal, UEFI, Android and the rest.
    Anywhere,
}

/// The [`Kind`] of target `t`: a triple, or the path of a target file.
pub fn kind(t: &str) -> Kind {
    let has = |w: &str| t.split('-').any(|p| p.starts_with(w));
    if t.ends_with(".json") || has("android") {
        Kind::Anywhere
    } else if has("ios") || has("tvos") || has("watchos") || has("visionos") {
        Kind::AppleDevice
    } else if t.contains("-linux-") || has("darwin") || has("windows") || has("freebsd") {
        Kind::System
    } else {
        Kind::Anywhere
    }
}

/// Where a command runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Place {
    /// Here, as cargo does it: this machine runs the target's programs itself, or no machine
    /// would do better.
    Here,
    /// On the machine of this name, of the target's own platform.
    Native(String),
    /// On the machine of this name, which runs the target's programs emulated.
    Emulated(String),
    /// Here, cross-compiled; what it builds doesn't run here.
    Cross,
    /// Only a Mac builds for it, and there is none.
    NeedsMac,
}

/// Whether a machine of host `host` runs programs of target `t` with nothing added: the same CPU
/// and system. Another C library does too where it is linked in (musl on a glibc machine), and so
/// do Windows's two toolchains, and 32-bit x86 programs on 64-bit Windows.
pub fn runs_natively(host: &str, t: &str) -> bool {
    if host == t {
        return true;
    }
    if let (Some(h), Some(t)) = (
        host.split_once("-pc-windows-"),
        t.split_once("-pc-windows-"),
    ) {
        return h.0 == t.0 || (h.0 == "x86_64" && t.0 == "i686");
    }
    t.strip_suffix("-musl")
        .is_some_and(|p| host.strip_suffix("-gnu") == Some(p))
}

/// Where a command for `target` runs, asked for on a machine of host `here` that runs the hosts
/// `runs` emulated: its own platform before an emulated one, and of several machines alike the
/// one with the shortest queue for its size, the largest of those with none. `own_runner`: the user's config says how the
/// target's programs run here, which then stands.
pub fn place(
    target: &str,
    here: &str,
    runs: &[String],
    own_runner: bool,
    farm: &[Machine],
) -> Place {
    if own_runner || runs_natively(here, target) {
        return Place::Here;
    }
    let load = |m: &&Machine| (u64::from(m.queued) * 1000) / u64::from(m.slots.max(1));
    let best = |fits: &dyn Fn(&Machine) -> bool| {
        (farm.iter().filter(|m| m.takes && fits(m)))
            .min_by_key(|m| (load(m), std::cmp::Reverse(m.slots), m.name.clone()))
            .map(|m| m.name.clone())
    };
    let mac = |host: &str| host.ends_with("-apple-darwin");
    match kind(target) {
        Kind::System => {}
        Kind::Anywhere => return Place::Here,
        Kind::AppleDevice if mac(here) => return Place::Here,
        Kind::AppleDevice => {
            return best(&|m| mac(&m.host)).map_or(Place::NeedsMac, Place::Native);
        }
    }
    if let Some(m) = best(&|m| runs_natively(&m.host, target)) {
        return Place::Native(m);
    }
    let emulates = |runs: &[String]| runs.iter().any(|r| runs_natively(r, target));
    if emulates(runs) {
        return Place::Here;
    }
    match best(&|m| emulates(&m.runs)) {
        Some(m) => Place::Emulated(m),
        None if !mac(target) || mac(here) => Place::Cross,
        // Any Mac builds for either of its CPUs.
        None => best(&|m| mac(&m.host)).map_or(Place::NeedsMac, Place::Native),
    }
}

/// The machine to wait for rather than have the command at `place`: one that is away for a short
/// while only and runs what else would not run, or builds what else would not be built, or only
/// with a cross linker, whose every link stays here.
pub fn awaited<'a>(
    place: &Place,
    target: &str,
    work: Work,
    farm: &'a [Machine],
) -> Option<&'a Machine> {
    let fits = |m: &Machine| match place {
        Place::Cross if work == Work::Runs => {
            runs_natively(&m.host, target) || m.runs.iter().any(|r| runs_natively(r, target))
        }
        Place::Cross => runs_natively(&m.host, target),
        Place::NeedsMac => m.host.ends_with("-apple-darwin"),
        _ => false,
    };
    farm.iter().find(|m| m.coming.is_some() && fits(m))
}

/// The line that says why a command for `target` is not on a machine of that platform, and what
/// would change it; `None` when it is.
pub fn notice(place: &Place, target: &str, work: Work, farm: &[Machine]) -> Option<String> {
    let refuses = (farm.iter()).find(|m| !m.takes && runs_natively(&m.host, target));
    let fix = match refuses {
        Some(m) => format!("{} is one but is away or takes no commands", m.name),
        None => "add one: `mmrc farm invite`".to_string(),
    };
    match place {
        Place::Here | Place::Native(_) => None,
        Place::Emulated(m) => Some(format!(
            "no {target} machine in the farm ({fix}): emulated on {m}, slower"
        )),
        Place::NeedsMac => Some(format!(
            "{target} builds only on a Mac, and the farm has none that takes commands: \
             `mmrc farm invite` adds one"
        )),
        Place::Cross => {
            let not_run = match work {
                Work::Builds | Work::Checks => "",
                Work::Runs => "; NOT RUN: nothing here runs its programs",
            };
            Some(format!(
                "no {target} machine in the farm ({fix}): cross-compiled here{not_run}"
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAC: &str = "aarch64-apple-darwin";
    const LINUX: &str = "x86_64-unknown-linux-gnu";
    const ARM_LINUX: &str = "aarch64-unknown-linux-gnu";

    fn machine(name: &str, host: &str, runs: &[&str], queued: u32) -> Machine {
        Machine {
            name: name.into(),
            host: host.into(),
            runs: runs.iter().map(|r| r.to_string()).collect(),
            takes: true,
            coming: None,
            queued,
            slots: 16,
        }
    }

    fn native(name: &str) -> Place {
        Place::Native(name.into())
    }

    #[test]
    fn a_command_goes_to_a_machine_of_its_platform() {
        let farm = [
            machine("mac", MAC, &["x86_64-apple-darwin"], 0),
            machine("busy", LINUX, &[ARM_LINUX], 60),
            machine("box", LINUX, &[], 3),
        ];
        assert_eq!(place(MAC, MAC, &[], false, &farm), Place::Here);
        assert_eq!(place(LINUX, MAC, &[], false, &farm), native("box"));
        assert_eq!(
            place("x86_64-unknown-linux-musl", MAC, &[], false, &farm),
            native("box")
        );
        // The other way: from x86 to arm.
        assert_eq!(place(MAC, LINUX, &[], false, &farm), native("mac"));
        assert_eq!(
            place(ARM_LINUX, MAC, &[], false, &farm),
            Place::Emulated("busy".into()),
            "none is arm64 Linux"
        );
        // Of two with nothing queued, the larger.
        let mut idle = [
            machine("a-small", LINUX, &[], 0),
            machine("big", LINUX, &[], 0),
        ];
        idle[0].slots = 4;
        assert_eq!(place(LINUX, MAC, &[], false, &idle), native("big"));
        assert_eq!(
            place("riscv64gc-unknown-linux-gnu", MAC, &[], false, &farm),
            Place::Cross
        );
    }

    #[test]
    fn a_machine_that_takes_no_commands_is_passed_over_and_named() {
        let mut farm = [machine("box", LINUX, &[], 0)];
        farm[0].takes = false;
        let p = place(LINUX, MAC, &[], false, &farm);
        assert_eq!(p, Place::Cross);
        let line = notice(&p, LINUX, Work::Runs, &farm).unwrap();
        assert!(line.contains("box is one but is away"), "{line}");
        assert!(line.contains("NOT RUN"), "{line}");
        let line = notice(&p, LINUX, Work::Builds, &farm).unwrap();
        assert!(!line.contains("NOT RUN"), "{line}");
        let line = notice(&p, LINUX, Work::Builds, &[]).unwrap();
        assert!(line.contains("mmrc farm invite"), "{line}");
        assert_eq!(notice(&native("box"), LINUX, Work::Runs, &farm), None);
    }

    /// What another machine does best waits for it while it is upgraded, and nothing does for one
    /// that is just off, or that would only emulate a build.
    #[test]
    fn tests_wait_for_a_machine_that_is_coming_back() {
        let mut farm = [
            machine("mac", MAC, &["x86_64-apple-darwin"], 0),
            machine("box", LINUX, &[ARM_LINUX], 0),
        ];
        farm.iter_mut().for_each(|m| m.takes = false);
        let on = |t: &str, here: &str, work, farm: &[Machine]| {
            let p = place(t, here, &[], false, farm);
            awaited(&p, t, work, farm).map(|m| m.name.clone())
        };
        assert_eq!(on(LINUX, MAC, Work::Runs, &farm), None);
        farm.iter_mut()
            .for_each(|m| m.coming = Some("is being upgraded".into()));
        let boxed = Some("box".to_string());
        assert_eq!(on(LINUX, MAC, Work::Runs, &farm), boxed);
        assert_eq!(on(ARM_LINUX, MAC, Work::Runs, &farm), boxed, "emulated");
        assert_eq!(on(LINUX, MAC, Work::Builds, &farm), boxed);
        assert_eq!(on(LINUX, MAC, Work::Checks, &farm), boxed);
        assert_eq!(on(ARM_LINUX, MAC, Work::Builds, &farm), None);
        assert_eq!(on(MAC, MAC, Work::Runs, &farm), None);
        let mac = Some("mac".to_string());
        assert_eq!(on(MAC, LINUX, Work::Builds, &farm), mac);
        let riscv = "riscv64gc-unknown-linux-gnu";
        assert_eq!(on(riscv, MAC, Work::Runs, &farm), None);
    }

    #[test]
    fn a_native_machine_goes_before_emulation_here() {
        let intel = "x86_64-apple-darwin";
        let runs = [intel.to_string()];
        assert_eq!(place(intel, MAC, &runs, false, &[]), Place::Here);
        let farm = [machine("old", intel, &[], 0)];
        assert_eq!(place(intel, MAC, &runs, false, &farm), native("old"));
    }

    /// Every kind of host and target, with a farm of every system, and with none.
    #[test]
    fn every_host_has_an_answer_for_every_target() {
        let intel = "x86_64-apple-darwin";
        let win = "x86_64-pc-windows-msvc";
        let win_arm = "aarch64-pc-windows-msvc";
        let hosts = [MAC, intel, LINUX, ARM_LINUX, win, win_arm];
        let farm: Vec<Machine> = hosts.iter().map(|h| machine(h, h, &[], 0)).collect();
        let others = [
            "x86_64-unknown-linux-musl",
            "x86_64-pc-windows-gnu",
            "i686-pc-windows-msvc",
            "aarch64-apple-ios",
            "aarch64-linux-android",
            "wasm32-unknown-unknown",
            "thumbv7em-none-eabihf",
            "x86_64-unknown-uefi",
            "my-board.json",
        ];
        for here in hosts {
            for t in hosts.iter().chain(&others) {
                let with = place(t, here, &[], false, &farm);
                assert!(
                    matches!(with, Place::Here | Place::Native(_)),
                    "{t} from {here}: {with:?}"
                );
                let alone = place(t, here, &[], false, &[]);
                let on_mac = here.ends_with("-darwin");
                let apple = t.contains("-apple-");
                let want = if runs_natively(here, t) || kind(t) == Kind::Anywhere {
                    Place::Here
                } else if apple && !on_mac {
                    Place::NeedsMac
                } else if kind(t) == Kind::AppleDevice {
                    Place::Here
                } else {
                    Place::Cross
                };
                assert_eq!(alone, want, "{t} from {here}");
                assert_eq!(place(t, here, &[], true, &farm), Place::Here);
            }
        }
        // Either Mac builds for the other's CPU when there is no such machine.
        let mac = [machine("mac", MAC, &[], 0)];
        assert_eq!(place(intel, LINUX, &[], false, &mac), native("mac"));
    }

    #[test]
    fn targets_and_work_of_a_command() {
        let args = |a: &[&str]| a.iter().map(OsString::from).collect::<Vec<_>>();
        assert_eq!(
            targets_in(&args(&[
                "test",
                "--target",
                LINUX,
                "--target=wasm32-wasip1"
            ])),
            [LINUX, "wasm32-wasip1"]
        );
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt;
            let mut odd = args(&["test", "--features", "x", "--target", LINUX]);
            odd[2] = OsString::from_vec(vec![b'x', 0xff]);
            assert_eq!(
                targets_in(&odd),
                [LINUX],
                "past an argument that is no text"
            );
        }
        assert!(targets_in(&args(&["run", "--target-dir", "t", "--", "--target", "x"])).is_empty());
        assert_eq!(work("test", false), Some(Work::Runs));
        assert_eq!(work("test", true), Some(Work::Builds));
        assert_eq!(work("b", false), Some(Work::Builds));
        assert_eq!(work("clippy", false), Some(Work::Checks));
        assert_eq!(work("doc", false), None);
    }
}
