//! The machine's kinds of cores and its power mode: what it advertises to the farm, how many
//! peers' jobs it takes, and the priority they run at.
//!
//! - Core kinds: macOS's performance levels (`hw.perflevelN.name` and `.logicalcpu`, fastest
//!   first); Linux's hybrid PMUs (`/sys/devices/cpu_core` and `cpu_atom`), else the CPUs
//!   grouped by `cpu_capacity`; Windows' efficiency classes of its cores; else one kind of
//!   every CPU.
//! - Low power: macOS's Low Power Mode (`NSProcessInfo`);
//!   Linux's platform profile `low-power` or power-profiles-daemon's `power-saver`; Windows'
//!   battery (energy) saver or the "Power saver" plan.
//!
//! In low power mode peers' jobs run at background priority (on macOS: the efficiency cores
//! only) and the machine takes as many as its slowest kind of core has, at most.

use serde::{Deserialize, Serialize};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// One kind of core: its name (`Performance`, `Efficiency`, `Super`; empty when the machine
/// has one kind) and how many logical CPUs are of it.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct CoreKind {
    pub name: String,
    pub cpus: u32,
}

/// The core kinds as one line: `6 Super + 12 Performance`, or `18` with one kind.
pub fn kinds_text(kinds: &[CoreKind]) -> String {
    match kinds {
        [] => String::new(),
        [one] if one.name.is_empty() => one.cpus.to_string(),
        _ => kinds
            .iter()
            .map(|k| format!("{} {}", k.cpus, k.name))
            .collect::<Vec<_>>()
            .join(" + "),
    }
}

/// How often the power mode is looked at again.
const POWER_EVERY: Duration = Duration::from_secs(30);

static KINDS: std::sync::OnceLock<Vec<CoreKind>> = std::sync::OnceLock::new();
static LOW: Mutex<Option<(bool, Instant)>> = Mutex::new(None);

/// This machine's core kinds, fastest first (read once).
pub fn core_kinds() -> Vec<CoreKind> {
    KINDS.get_or_init(read_kinds).clone()
}

/// Whether the machine is in a low power mode now (looked at once per 30 s).
pub fn low_power() -> bool {
    #[cfg(feature = "test-hooks")]
    if let Some(v) = std::env::var_os("MMRC_TEST_LOW_POWER") {
        return v == "1";
    }
    let mut g = LOW.lock().unwrap_or_else(|p| p.into_inner());
    if let Some((v, at)) = *g
        && at.elapsed() < POWER_EVERY
    {
        return v;
    }
    let v = read_low_power();
    *g = Some((v, Instant::now()));
    v
}

/// Peers' jobs this machine takes at most in low power mode out of `slots`: its slowest kind's
/// CPUs (a machine of one kind: half), at least 1.
pub fn low_power_slots(slots: u32, kinds: &[CoreKind]) -> u32 {
    let cap = match kinds {
        [_, .., last] => last.cpus,
        _ => slots / 2,
    };
    slots.min(cap).max(1)
}

/// Linux's platform profile (`/sys/firmware/acpi/platform_profile`) or power-profiles-daemon's
/// state file says the machine saves power.
pub fn linux_low_power(profile: Option<&str>, ppd_state: Option<&str>) -> bool {
    profile.is_some_and(|p| p.trim() == "low-power")
        || ppd_state.is_some_and(|s| s.lines().any(|l| l.trim() == "Profile=power-saver"))
}

/// A Linux CPU list (`0-7,16-19`) as its count.
pub fn cpu_list_len(s: &str) -> u32 {
    s.trim()
        .split(',')
        .filter(|p| !p.is_empty())
        .map(|p| match p.split_once('-') {
            Some((a, b)) => match (a.parse::<u32>(), b.parse::<u32>()) {
                (Ok(a), Ok(b)) if b >= a => b - a + 1,
                _ => 0,
            },
            None => u32::from(p.parse::<u32>().is_ok()),
        })
        .sum()
}

/// CPUs grouped by capacity, largest first, named by rank (`Performance`, `Efficiency`; more
/// than two: `Level 1`…).
pub fn kinds_by_capacity(capacities: &[u32]) -> Vec<CoreKind> {
    let mut levels: Vec<(u32, u32)> = Vec::new();
    for &c in capacities {
        match levels.iter_mut().find(|(cap, _)| *cap == c) {
            Some((_, n)) => *n += 1,
            None => levels.push((c, 1)),
        }
    }
    levels.sort_by_key(|l| std::cmp::Reverse(l.0));
    let named = |i: usize| match (levels.len(), i) {
        (2, 0) => "Performance".to_string(),
        (2, _) => "Efficiency".to_string(),
        (_, i) => format!("Level {}", i + 1),
    };
    match levels.len() {
        0 => Vec::new(),
        1 => vec![CoreKind {
            name: String::new(),
            cpus: levels[0].1,
        }],
        _ => levels
            .iter()
            .enumerate()
            .map(|(i, &(_, n))| CoreKind {
                name: named(i),
                cpus: n,
            })
            .collect(),
    }
}

fn one_kind() -> Vec<CoreKind> {
    let n = std::thread::available_parallelism().map_or(1, |n| n.get());
    vec![CoreKind {
        name: String::new(),
        cpus: u32::try_from(n).unwrap_or(u32::MAX),
    }]
}

#[cfg(target_os = "macos")]
fn sysctl_u32(name: &str) -> Option<u32> {
    let c = std::ffi::CString::new(name).ok()?;
    let mut v: u32 = 0;
    let mut len = std::mem::size_of::<u32>();
    // SAFETY: `v` and `len` describe a u32 buffer the call fills; no new value is set.
    let rc = unsafe {
        libc::sysctlbyname(
            c.as_ptr(),
            (&raw mut v).cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    (rc == 0 && len == std::mem::size_of::<u32>()).then_some(v)
}

#[cfg(target_os = "macos")]
fn sysctl_string(name: &str) -> Option<String> {
    let c = std::ffi::CString::new(name).ok()?;
    let mut buf = [0u8; 64];
    let mut len = buf.len();
    // SAFETY: `buf` and `len` describe a byte buffer the call fills; no new value is set.
    let rc = unsafe {
        libc::sysctlbyname(
            c.as_ptr(),
            buf.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 {
        return None;
    }
    let s = &buf[..len.min(buf.len())];
    let s = s.split(|&b| b == 0).next().unwrap_or_default();
    Some(String::from_utf8_lossy(s).into_owned())
}

#[cfg(target_os = "macos")]
fn read_kinds() -> Vec<CoreKind> {
    let levels = sysctl_u32("hw.nperflevels").unwrap_or(0);
    let kinds: Vec<CoreKind> = (0..levels)
        .filter_map(|i| {
            let cpus = sysctl_u32(&format!("hw.perflevel{i}.logicalcpu"))?;
            let name = sysctl_string(&format!("hw.perflevel{i}.name")).unwrap_or_default();
            Some(CoreKind { name, cpus })
        })
        .collect();
    match kinds.as_slice() {
        [] => one_kind(),
        [one] => vec![CoreKind {
            name: String::new(),
            cpus: one.cpus,
        }],
        _ => kinds,
    }
}

#[cfg(target_os = "linux")]
fn read_kinds() -> Vec<CoreKind> {
    let read = |p: &str| std::fs::read_to_string(p).ok();
    if let (Some(p), Some(e)) = (
        read("/sys/devices/cpu_core/cpus"),
        read("/sys/devices/cpu_atom/cpus"),
    ) {
        return vec![
            CoreKind {
                name: "Performance".into(),
                cpus: cpu_list_len(&p),
            },
            CoreKind {
                name: "Efficiency".into(),
                cpus: cpu_list_len(&e),
            },
        ];
    }
    let mut caps = Vec::new();
    for i in 0.. {
        match read(&format!("/sys/devices/system/cpu/cpu{i}/cpu_capacity")) {
            Some(c) => caps.extend(c.trim().parse::<u32>().ok()),
            None => break,
        }
    }
    let kinds = kinds_by_capacity(&caps);
    if kinds.is_empty() { one_kind() } else { kinds }
}

#[cfg(windows)]
fn read_kinds() -> Vec<CoreKind> {
    let classes: Vec<u32> = crate::sys::windows::efficiency_classes()
        .into_iter()
        .map(u32::from)
        .collect();
    let kinds = kinds_by_capacity(&classes);
    if kinds.is_empty() { one_kind() } else { kinds }
}

#[cfg(target_os = "macos")]
fn read_low_power() -> bool {
    objc2_foundation::NSProcessInfo::processInfo().isLowPowerModeEnabled()
}

#[cfg(target_os = "linux")]
fn read_low_power() -> bool {
    let read = |p: &str| std::fs::read_to_string(p).ok();
    linux_low_power(
        read("/sys/firmware/acpi/platform_profile").as_deref(),
        read("/var/lib/power-profiles-daemon/state.ini").as_deref(),
    )
}

#[cfg(windows)]
fn read_low_power() -> bool {
    crate::sys::windows::power_saving()
}

/// The priority a peer's job runs at here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JobPriority {
    /// Work someone waits on: the default priority, every kind of core.
    Waited,
    /// Low power mode (macOS: background QoS, the efficiency cores only; Linux: nice 10;
    /// Windows: below-normal priority).
    Background,
}

/// The priority peers' jobs run at now.
pub fn job_priority() -> JobPriority {
    if low_power() {
        JobPriority::Background
    } else {
        JobPriority::Waited
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The system tells this process what `pmset -g` prints.
    #[cfg(target_os = "macos")]
    #[test]
    fn low_power_mode_is_what_pmset_says() {
        let o = (std::process::Command::new("/usr/bin/pmset").arg("-g"))
            .output()
            .unwrap();
        let on = String::from_utf8_lossy(&o.stdout).lines().any(|l| {
            let mut w = l.split_whitespace();
            matches!(
                (w.next(), w.next()),
                (Some("lowpowermode" | "powermode"), Some("1"))
            )
        });
        let began = Instant::now();
        assert_eq!(read_low_power(), on);
        println!("read in {:?}", began.elapsed());
    }

    #[test]
    fn linux_power_profiles() {
        assert!(linux_low_power(Some("low-power\n"), None));
        assert!(!linux_low_power(Some("balanced\n"), None));
        assert!(linux_low_power(
            None,
            Some("[State]\nProfile=power-saver\n")
        ));
        assert!(!linux_low_power(
            None,
            Some("[State]\nProfile=performance\n")
        ));
    }

    #[test]
    fn cpu_lists_and_capacities() {
        assert_eq!(cpu_list_len("0-7,16-19\n"), 12);
        assert_eq!(cpu_list_len("3"), 1);
        assert_eq!(cpu_list_len(""), 0);
        let k = kinds_by_capacity(&[1024, 1024, 512, 512, 512, 1024]);
        assert_eq!(kinds_text(&k), "3 Performance + 3 Efficiency");
        assert_eq!(kinds_text(&kinds_by_capacity(&[1024; 8])), "8");
    }

    /// In low power mode a machine takes as many peers' jobs as its slowest kind has CPUs.
    #[test]
    fn low_power_takes_the_slowest_kind() {
        let k = |p: u32, e: u32| {
            vec![
                CoreKind {
                    name: "Performance".into(),
                    cpus: p,
                },
                CoreKind {
                    name: "Efficiency".into(),
                    cpus: e,
                },
            ]
        };
        assert_eq!(low_power_slots(14, &k(12, 4)), 4);
        assert_eq!(low_power_slots(2, &k(12, 4)), 2);
        let one = [CoreKind {
            name: String::new(),
            cpus: 8,
        }];
        assert_eq!(low_power_slots(6, &one), 3);
        assert_eq!(low_power_slots(1, &one), 1);
    }

    /// Windows' cores, by efficiency class, cover every logical CPU of this process's group.
    #[cfg(windows)]
    #[test]
    fn windows_core_kinds_cover_the_cpus() {
        let classes = crate::sys::windows::efficiency_classes();
        let n = std::thread::available_parallelism().unwrap().get();
        assert!(classes.len() >= n, "{} classes, {n} CPUs", classes.len());
        let total: u32 = read_kinds().iter().map(|k| k.cpus).sum();
        assert_eq!(total as usize, classes.len());
        let _ = read_low_power();
    }
}
