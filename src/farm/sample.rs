//! What a machine's summary samples from the OS: CPU busy per core
//! (macOS `host_processor_info`, Linux `/proc/stat`, Windows `NtQuerySystemInformation`), mmrc's share of it (the CPU time each
//! process of the wrappers' trees and the daemon's own, which holds the served jobs' rustcs,
//! used: `procwatch::tree_cpus`, macOS `proc_pidinfo`, Linux `/proc/<pid>/stat`), memory and swap
//! (`daemon::memory`), and free disk on the storage volume. Each figure is `None` where the
//! platform can't say.

use std::collections::HashMap;
use std::time::Instant;

/// One core's CPU ticks: busy and total since boot.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Ticks {
    pub busy: u64,
    pub total: u64,
}

/// Every core's ticks now (`None`: this platform can't say).
pub fn core_ticks() -> Option<Vec<Ticks>> {
    sys::core_ticks()
}

/// `/proc/stat`'s per-core lines (`cpuN user nice system idle iowait irq softirq steal …`):
/// idle and iowait are not busy.
pub fn parse_proc_stat(text: &str) -> Vec<Ticks> {
    text.lines()
        .filter(|l| l.starts_with("cpu") && l.as_bytes().get(3).is_some_and(u8::is_ascii_digit))
        .map(|l| {
            let v: Vec<u64> = l
                .split_whitespace()
                .skip(1)
                .filter_map(|f| f.parse().ok())
                .collect();
            let total: u64 = v.iter().take(8).sum();
            let idle = v.get(3).copied().unwrap_or(0) + v.get(4).copied().unwrap_or(0);
            Ticks {
                busy: total.saturating_sub(idle),
                total,
            }
        })
        .collect()
}

/// Per-core busy % between two readings (a core that went away or came is left out).
pub fn percents(before: &[Ticks], now: &[Ticks]) -> Vec<u8> {
    before
        .iter()
        .zip(now)
        .map(|(a, b)| {
            let total = b.total.saturating_sub(a.total);
            let busy = b.busy.saturating_sub(a.busy);
            (busy.min(total) * 100 + total / 2)
                .checked_div(total)
                .map_or(0, |p| u8::try_from(p).unwrap_or(100))
        })
        .collect()
}

/// The CPU sampler: the last reading of the cores, and of the CPU time of each process in the
/// tracked trees, to take differences over a load period.
#[derive(Default)]
pub struct Cpu {
    cores: Option<(Vec<Ticks>, Instant)>,
    procs: HashMap<u32, u64>,
    at: Option<Instant>,
}

/// One CPU sample: total %, per-core %, mmrc's share of the whole machine %.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CpuSample {
    pub total: Option<u8>,
    pub cores: Option<Vec<u8>>,
    pub mmrc: Option<u8>,
}

impl Cpu {
    /// Sample now: the cores, and the trees of `pids` (mmrc's: the daemon and its
    /// wrappers). The first sample has no difference to take: `None`s.
    pub fn sample(&mut self, pids: &[u32]) -> CpuSample {
        let mut seen = std::collections::HashSet::new();
        let roots: Vec<crate::sys::Pid> = (pids.iter())
            .filter(|&&pid| pid != 0 && seen.insert(pid))
            .filter_map(|&pid| crate::sys::Pid::try_from(pid).ok())
            .collect();
        let trees: Vec<_> = (crate::daemon::procwatch::trees_cpus(&roots).into_iter())
            .filter(|t| !t.is_empty())
            .collect();
        self.sample_from(Instant::now(), core_ticks(), &trees)
    }

    /// [`Cpu::sample`] from readings taken at `now`: the cores' ticks, and each tree's
    /// processes with their CPU time (ns), its root first.
    fn sample_from(
        &mut self,
        now: Instant,
        ticks: Option<Vec<Ticks>>,
        trees: &[Vec<(u32, u64)>],
    ) -> CpuSample {
        let mut out = CpuSample::default();
        if let (Some(t), Some((before, _))) = (&ticks, &self.cores) {
            let per = percents(before, t);
            if !per.is_empty() {
                let sum: u32 = per.iter().map(|&p| u32::from(p)).sum();
                let n = u32::try_from(per.len()).unwrap_or(u32::MAX);
                out.total = u8::try_from((sum + n / 2) / n).ok();
                out.cores = Some(per);
            }
        }
        if let Some(t) = ticks {
            self.cores = Some((t, now));
        }
        // Each process's growth: one that exited since loses only its last part,
        // where a tree's sum would drop by all it ever used and hide its siblings' share. A
        // pid first seen counts from 0 (it started within the period, mostly); one seen again
        // with less CPU is another process under a reused pid.
        let mut seen = HashMap::new();
        let mut used_ns: u64 = 0;
        for &(pid, cpu) in trees.iter().flatten() {
            if seen.insert(pid, cpu).is_some() {
                continue;
            }
            let before = self.procs.get(&pid).copied().unwrap_or(0);
            used_ns = used_ns.saturating_add(cpu.checked_sub(before).unwrap_or(cpu));
        }
        // The cores the total averages (a container's quota or an affinity mask
        // would make the share's base differ), else the parallelism this process has.
        let ncpu = match &self.cores {
            Some((t, _)) if !t.is_empty() => t.len() as u64,
            _ => std::thread::available_parallelism().map_or(1, |n| n.get()) as u64,
        };
        if let Some(at) = self.at {
            let wall = u64::try_from(now.duration_since(at).as_nanos()).unwrap_or(u64::MAX);
            let capacity = wall.saturating_mul(ncpu);
            if capacity > 0 {
                let pct = (u128::from(used_ns) * 100 / u128::from(capacity)).min(100);
                out.mmrc = u8::try_from(pct).ok();
            }
        }
        self.procs = seen;
        self.at = Some(now);
        out
    }
}

/// The rustup targets installed for each rustup toolchain under `rustup_home`, merged and
/// sorted (`lib/rustlib/<triple>/lib`); `None` without a rustup home. Only directory listings:
/// no process.
pub fn rustup_targets(rustup_home: &std::path::Path) -> Option<Vec<String>> {
    let rd = std::fs::read_dir(rustup_home.join("toolchains")).ok()?;
    let mut out: Vec<String> = Vec::new();
    for tc in rd.flatten() {
        let Ok(libs) = std::fs::read_dir(tc.path().join("lib/rustlib")) else {
            continue;
        };
        for l in libs.flatten() {
            let name = l.file_name().to_string_lossy().into_owned();
            if name.contains('-') && l.path().join("lib").is_dir() && !out.contains(&name) {
                out.push(name);
            }
        }
    }
    out.sort();
    Some(out)
}

#[cfg(target_os = "linux")]
mod sys {
    use super::Ticks;

    pub fn core_ticks() -> Option<Vec<Ticks>> {
        let text = std::fs::read_to_string("/proc/stat").ok()?;
        let v = super::parse_proc_stat(&text);
        (!v.is_empty()).then_some(v)
    }
}

#[cfg(target_os = "macos")]
mod sys {
    use super::Ticks;

    pub fn core_ticks() -> Option<Vec<Ticks>> {
        let mut count: libc::natural_t = 0;
        let mut info: libc::processor_info_array_t = std::ptr::null_mut();
        let mut info_count: libc::mach_msg_type_number_t = 0;
        // SAFETY: host_processor_info allocates `info` (`info_count` integers) in this task;
        // it is read within that length and deallocated below.
        unsafe {
            #[allow(deprecated)]
            let host = libc::mach_host_self();
            let r = libc::host_processor_info(
                host,
                libc::PROCESSOR_CPU_LOAD_INFO,
                &mut count,
                &mut info,
                &mut info_count,
            );
            if r != libc::KERN_SUCCESS || info.is_null() {
                return None;
            }
            let states = libc::CPU_STATE_MAX as usize;
            let n = (count as usize).min(info_count as usize / states.max(1));
            let words = std::slice::from_raw_parts(info, n * states);
            let v = words
                .chunks_exact(states)
                .map(|c| {
                    let t = |i: libc::c_int| u64::from(c[i as usize] as u32);
                    let busy = t(libc::CPU_STATE_USER)
                        + t(libc::CPU_STATE_SYSTEM)
                        + t(libc::CPU_STATE_NICE);
                    Ticks {
                        busy,
                        total: busy + t(libc::CPU_STATE_IDLE),
                    }
                })
                .collect();
            #[allow(deprecated)]
            let task = libc::mach_task_self();
            libc::vm_deallocate(
                task,
                info as libc::vm_address_t,
                (info_count as usize * std::mem::size_of::<libc::integer_t>()) as libc::vm_size_t,
            );
            Some(v)
        }
    }
}

#[cfg(windows)]
mod sys {
    use super::Ticks;

    pub fn core_ticks() -> Option<Vec<Ticks>> {
        let v: Vec<Ticks> = crate::sys::core_times()?
            .into_iter()
            .map(|(busy, total)| Ticks { busy, total })
            .collect();
        (!v.is_empty()).then_some(v)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// Linux's `/proc/stat`: per-core lines only, idle and iowait not busy.
    #[test]
    fn proc_stat_parses_per_core() {
        let text = "cpu  10 0 10 80 0 0 0 0 0 0\n\
                    cpu0 5 0 5 40 0 0 0 0 0 0\n\
                    cpu1 30 0 10 50 10 0 0 0 0 0\n\
                    intr 1 2 3\n";
        let v = parse_proc_stat(text);
        assert_eq!(
            v,
            [
                Ticks {
                    busy: 10,
                    total: 50
                },
                Ticks {
                    busy: 40,
                    total: 100
                }
            ]
        );
        let later = [
            Ticks {
                busy: 60,
                total: 100,
            },
            Ticks {
                busy: 40,
                total: 200,
            },
        ];
        assert_eq!(percents(&v, &later), [100, 0]);
    }

    /// Both platforms say: the second sample has per-core figures and a share.
    #[test]
    fn cpu_sample_on_this_os() {
        let mut c = Cpu::default();
        let first = c.sample(&[std::process::id()]);
        assert_eq!(first.total, None);
        std::thread::sleep(std::time::Duration::from_millis(30));
        let s = c.sample(&[std::process::id()]);
        let cores = s.cores.expect("per-core CPU on macOS and Linux");
        assert!(!cores.is_empty());
        assert!(cores.iter().all(|&p| p <= 100));
        assert!(s.total.is_some_and(|t| t <= 100));
        assert!(s.mmrc.is_some_and(|t| t <= 100));
    }

    fn cores(n: usize, busy: u64, total: u64) -> Option<Vec<Ticks>> {
        Some(vec![Ticks { busy, total }; n])
    }

    /// The share counts each process's growth. A child that exits between two
    /// samples loses only its last part; the CPU its siblings used still counts (a tree's sum
    /// would drop and read as nothing). A pid seen again with less CPU is a new process.
    #[test]
    fn a_child_exiting_between_samples_keeps_its_siblings_share() {
        let mut c = Cpu::default();
        let t0 = Instant::now();
        let s = 1_000_000_000u64;
        // The daemon (10) with two served rustcs.
        c.sample_from(t0, cores(2, 0, 0), &[vec![(10, 0), (11, s), (12, 2 * s)]]);
        // A second on: 12 exited, 11 used half a second.
        let out = c.sample_from(
            t0 + Duration::from_secs(1),
            cores(2, 100, 100),
            &[vec![(10, 0), (11, s + s / 2)]],
        );
        assert_eq!(out.total, Some(100));
        assert_eq!(out.mmrc, Some(25), "half a second of two cores' second");
        // Pid 12 again, a new process with less CPU: all of it counts.
        let out = c.sample_from(
            t0 + Duration::from_secs(2),
            cores(2, 200, 200),
            &[vec![(10, 0), (11, s + s / 2), (12, s)]],
        );
        assert_eq!(out.mmrc, Some(50));
    }

    /// The share and the total use the same cores (the ticks' count), not the
    /// process's available parallelism (a container's quota, an affinity mask).
    #[test]
    fn share_and_total_count_the_same_cores() {
        let mut c = Cpu::default();
        let t0 = Instant::now();
        let s = 1_000_000_000u64;
        c.sample_from(t0, cores(4, 0, 0), &[vec![(10, 0)]]);
        let out = c.sample_from(
            t0 + Duration::from_secs(1),
            cores(4, 100, 100),
            &[vec![(10, 2 * s)]],
        );
        assert_eq!(out.total, Some(100));
        assert_eq!(out.mmrc, Some(50), "two of four cores' second");
    }

    #[test]
    fn rustup_targets_listed_from_rustlib() {
        let td = tempfile::tempdir().unwrap();
        for (tc, t) in [
            ("stable-aarch64-apple-darwin", "aarch64-apple-darwin"),
            ("stable-aarch64-apple-darwin", "x86_64-unknown-linux-gnu"),
            ("nightly-aarch64-apple-darwin", "aarch64-apple-darwin"),
        ] {
            std::fs::create_dir_all(
                td.path()
                    .join("toolchains")
                    .join(tc)
                    .join("lib/rustlib")
                    .join(t)
                    .join("lib"),
            )
            .unwrap();
        }
        std::fs::create_dir_all(td.path().join("toolchains/x/lib/rustlib/etc")).unwrap();
        assert_eq!(
            rustup_targets(td.path()).unwrap(),
            ["aarch64-apple-darwin", "x86_64-unknown-linux-gnu"]
        );
        assert_eq!(rustup_targets(&td.path().join("none")), None);
    }
}
