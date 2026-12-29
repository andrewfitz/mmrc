//! Memory for admission: how much this machine has free, how much it
//! keeps in reserve, and how much one compile is predicted to need.
//!
//! The head ticket is admitted only while
//! `available − outstanding − predicted ≥ reserve` (see `slots.rs`).
//!
//! On macOS the kernel's numbers come from `host_statistics64` and sysctls; on Linux from
//! `/proc/meminfo`, bounded by the memory limit of the cgroups the daemon runs in (a container
//! or a systemd slice), with the pressure from PSI (`/proc/pressure/memory`) and the idle memory
//! swap can take counted in ([`Idle`]).

use crate::args::{EmitKind, RustcArgs};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

const GIB: u64 = 1 << 30;
const MIB: u64 = 1 << 20;

/// The kernel's memory pressure (macOS `kern.memorystatus_vm_pressure_level`: 1, 2, 4; on
/// Linux from PSI, see [`psi_level`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Pressure {
    Normal,
    Warn,
    Critical,
}

/// This machine's memory at one moment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemSample {
    /// Bytes a new process could have without swapping anything: on macOS free + file-backed
    /// inactive + purgeable pages, plus what compressing idle memory gives while there is
    /// plenty; on Linux `MemAvailable`, within the cgroup's limit (see [`MemInputs::sample`]),
    /// plus the idle memory swap can take ([`Idle::gives`]).
    pub available: u64,
    /// Bytes of RAM.
    pub physical: u64,
    pub pressure: Pressure,
}

/// The memory a compile may not be admitted into: 12.5% of `physical` (the RAM, or the
/// cgroup's limit), at most 4 GiB. It scales down so that an 8 GiB laptop keeps 1 GiB, not
/// half its RAM, and stops at 4 GiB, which keeps even a large machine responsive.
pub fn reserve(physical: u64) -> u64 {
    (physical / 8).min(4 * GIB)
}

/// What a [`MemSample`] is computed from, as the kernel reports it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MemInputs {
    /// Bytes per page (the page counts below; 1 on Linux, whose counts are bytes).
    pub page: u64,
    /// Free pages (speculative ones included). On Linux: `MemAvailable` (free, plus the page
    /// cache and slab the kernel can reclaim), within the cgroup's limit; the inactive and
    /// file-backed counts are then 0.
    pub free: u64,
    /// Inactive pages, anonymous and file-backed.
    pub inactive: u64,
    /// File-backed pages, active and inactive (`external_page_count`).
    pub file_backed: u64,
    pub purgeable: u64,
    /// Pages the compressor holds (reported, never counted as available).
    pub compressor: u64,
    /// The percent of RAM that is neither wired nor taken by the compressor (macOS
    /// `kern.memorystatus_level`); 0 where there is no such figure.
    pub uncompressed_pct: u32,
    /// Bytes of RAM (on Linux, at most the cgroup's limit).
    pub physical: u64,
    /// `kern.memorystatus_vm_pressure_level` (1 normal, 2 warn, 4 critical); on Linux the same
    /// levels from PSI ([`psi_level`]).
    pub level: u32,
    /// Swap in bytes (`vm.swapusage`; Linux `SwapTotal`, `SwapTotal − SwapFree`): shown by
    /// `status`, never a verdict (macOS keeps swap occupied long after pressure ends).
    pub swap_total: u64,
    pub swap_used: u64,
    /// Pages swapped out since boot (`vm_statistics64.swapouts`; Linux `/proc/vmstat`
    /// `pswpout`, in 16 KiB pages): its rate is the pressure signal ([`MemSampler`]).
    pub swapouts: u64,
    /// Pages that came back from swap since boot (`vm_statistics64.swapins`; Linux `pswpin`, in
    /// 16 KiB pages). Idle memory going out is what swap is for: only pages that go out while
    /// others come back are pressure. (macOS writes them out in bursts, over a GiB in seconds
    /// and then nothing for a minute.)
    pub swapins: Option<u64>,
    /// Linux: the idle memory swap can take.
    pub idle: Option<Idle>,
}

/// The bytes a counted swap page stands for (Apple silicon's page): a rate means the same on
/// machines with smaller ones.
#[cfg(any(all(unix, not(target_os = "macos")), test))]
const SWAP_PAGE: u64 = 16 << 10;

/// The idle memory of a Linux machine with swap. The kernel moves it out only once RAM runs
/// short, so without it programs that sit there for days hold compiles back for good.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Idle {
    /// Anonymous memory the kernel found inactive, in bytes, and all of it.
    pub inactive: u64,
    pub anonymous: u64,
    /// The bytes of it that may go to swap ([`swap_use`]).
    pub room: u64,
    /// Swap is compressed memory (zram, zswap): what goes there still takes about half its size.
    pub in_ram: bool,
    /// The percent of it that counts: less the more tasks stall on memory ([`calm_pct`]).
    pub calm_pct: u32,
}

impl Idle {
    /// The bytes that count as available: half the inactive memory, as "inactive" is the
    /// kernel's guess (what did go out stays out of it, so more follows only as RAM was really
    /// freed), and at most half of what is not `compiles`' (their memory is in use, whatever
    /// list it is on), as far as swap has room.
    ///
    /// Less the more pages come back (`back` a second; none left at `warn`, all up to a quarter
    /// of it): then what went out wasn't idle. In proportion, so there is no step to flap across.
    pub fn gives(&self, compiles: u64, back: f64, warn: u64) -> u64 {
        let others = self.anonymous.saturating_sub(compiles);
        let out = (self.inactive.min(others) / 2).min(self.room);
        let freed = if self.in_ram { out / 2 } else { out };
        let share = fade(back, warn as f64) * f64::from(self.calm_pct) / 100.0;
        (freed as f64 * share) as u64
    }
}

/// 1 up to a quarter of `none_at`, 0 from `none_at` on, in proportion between.
fn fade(v: f64, none_at: f64) -> f64 {
    let all_at = none_at / 4.0;
    if v <= all_at {
        1.0
    } else {
        ((none_at - v) / (none_at - all_at)).max(0.0)
    }
}

impl MemInputs {
    /// The sample, given the swap-out rate (pages/s over the last 10 s) and the rate that
    /// means pressure. `swapping`: pages were swapped out lately ([`SWAPOUT_HOLD`]).
    ///
    /// available = free + file-backed inactive + purgeable pages, plus
    /// [`MemInputs::compressible`]. File-backed inactive pages are at most
    /// `min(inactive, file_backed)`.
    ///
    /// Pressure is the kernel's, raised to `Warn` while pages are being swapped out faster than
    /// `warn_rate` (out and back in, the lower rate of the two). Swap occupancy plays no
    /// part: macOS keeps it at 80–90% long after pressure ends. Nor does macOS's own `Warn`: it
    /// says that much of RAM is compressed, which a machine with many idle programs stays at for
    /// hours with memory to spare (measured on a 48 GiB machine: 10 GiB available, nothing
    /// swapped out, 2 of 16 slots in use). What is available decides there, without the idle
    /// memory ([`MemInputs::compressible`]).
    ///
    /// Elsewhere neither says anything while there is plenty ([`PLENTY_DIVISOR`]): programs that
    /// wait for memory of theirs that went to swap earlier, or that read more files than fit, stall
    /// however much is free, and holding compiles back does not help them (seen: 31 of 62 GiB
    /// available, tasks stalled 12% of the time, 4 of 32 slots in use and 65 compiles waiting).
    pub fn sample(&self, swapout_rate: f64, warn_rate: u64, swapping: bool) -> MemSample {
        let mut pages = self.free + self.inactive.min(self.file_backed) + self.purgeable;
        if !swapping {
            pages += self.compressible();
        }
        let mut pressure = pressure_of_level(self.level);
        // Only macOS has the figure.
        let compressor_says = self.uncompressed_pct > 0;
        if pressure == Pressure::Warn && compressor_says {
            pressure = Pressure::Normal;
        }
        if swapout_rate > warn_rate as f64 {
            pressure = pressure.max(Pressure::Warn);
        }
        let available = pages.saturating_mul(self.page);
        if !compressor_says && available >= self.physical / PLENTY_DIVISOR {
            pressure = Pressure::Normal;
        }
        MemSample {
            available,
            physical: self.physical,
            pressure,
        }
    }

    /// Pages that compressing idle memory would give: half the anonymous inactive ones (the
    /// compressor packs about two into one). macOS keeps the memory of idle programs in RAM
    /// until something wants it, so without them a machine full of idle programs looks full
    /// when it has plenty.
    ///
    /// Only while the kernel says normal, and less of them the less RAM is uncompressed: all at
    /// [`COMPRESS_ALL_PCT`] percent, none at [`COMPRESS_NONE_PCT`], in proportion between (no
    /// step to flap across), and none for [`SWAPOUT_HOLD`] after a page went to swap. What sits
    /// in swap already takes nothing off: it is in no RAM, and macOS leaves the memory of idle
    /// programs there for days (measured on a 64 GiB machine: 21 GiB in swap, nothing going
    /// out, 78 build scripts and tests waiting at 4 of 18 slots with 8 GiB to have).
    fn compressible(&self) -> u64 {
        if pressure_of_level(self.level) != Pressure::Normal {
            return 0;
        }
        let anonymous = self.inactive.saturating_sub(self.file_backed);
        let over = self.uncompressed_pct.saturating_sub(COMPRESS_NONE_PCT);
        let span = COMPRESS_ALL_PCT - COMPRESS_NONE_PCT;
        anonymous / 2 * u64::from(over.min(span)) / u64::from(span)
    }
}

/// With this part of RAM available, not counting idle memory, there is plenty
/// ([`MemInputs::sample`]).
const PLENTY_DIVISOR: u64 = 4;

/// With this percent of RAM uncompressed (or more), all of [`MemInputs::compressible`] counts,
/// and with [`COMPRESS_NONE_PCT`] (or less) none: macOS itself reports pressure a little below
/// that, and swaps well below.
const COMPRESS_ALL_PCT: u32 = 65;
const COMPRESS_NONE_PCT: u32 = 50;

/// This machine's memory now, by the kernel's pressure alone (one look gives no swap-out
/// rate; admission uses a [`MemSampler`]).
pub fn sample() -> io::Result<MemSample> {
    inputs().map(|i| i.sample(0.0, u64::MAX, false))
}

/// Swap-outs per second above which memory is under pressure, by default (config
/// `swapout_warn_pages_per_s`).
pub const SWAPOUT_WARN: u64 = 256;
/// The window the swap-out rate is measured over.
pub const SWAPOUT_WINDOW: Duration = Duration::from_secs(10);
/// Samples of the swap-out counter at least this far apart (a rate over less is noise: pages
/// go out a compressor segment at a time).
const SWAPOUT_STEP: Duration = Duration::from_secs(1);
/// A rate counts (can mean pressure) only over readings at least this far apart: one ~1
/// s step after a quiet spell is too short to judge.
pub const SWAPOUT_MIN_SPAN: Duration = Duration::from_secs(3);
/// How long after the last page went to swap idle memory counts as available again
/// ([`MemInputs::compressible`]).
pub const SWAPOUT_HOLD: Duration = Duration::from_secs(60);
/// How long the rate at which pages came back takes to fade to a third once none do
/// ([`MemSampler::missed`]).
const MISSED_FADE: Duration = Duration::from_secs(60);

type InputsFn = Box<dyn Fn() -> io::Result<MemInputs> + Send + Sync>;
type ClockFn = Box<dyn Fn() -> Instant + Send + Sync>;

/// Samples memory for admission: the kernel's view plus the swap-out rate over the last
/// [`SWAPOUT_WINDOW`], from the counter readings admission takes anyway (each memory check,
/// and the pump's 1 s resample while the head waits on memory). No thread of its own.
pub struct MemSampler {
    /// Swap-outs per second above which memory is under pressure.
    warn: AtomicU64,
    inputs: InputsFn,
    clock: ClockFn,
    /// Of swap-outs, and of pages that came back.
    seen: Mutex<Readings>,
    returned: Mutex<Readings>,
    /// The last [`MemSampler::missed`], and when.
    missed: Mutex<Option<(Instant, f64)>>,
    /// The memory our compiles hold ([`MemSampler::set_compiles`]).
    compiles: AtomicU64,
    /// Swap-outs at the last reading, and when a reading last showed new ones.
    swapped: Mutex<(Option<u64>, Option<Instant>)>,
}

/// (when, pages so far) readings, at least [`SWAPOUT_STEP`] apart, and the last rate.
type Readings = (VecDeque<(Instant, u64)>, f64);

impl std::fmt::Debug for MemSampler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MemSampler")
    }
}

impl MemSampler {
    /// This machine's memory, pressure above `warn` swap-outs per second.
    pub fn new(warn: u64) -> MemSampler {
        MemSampler::with(warn, Box::new(inputs), Box::new(Instant::now))
    }

    /// Readings from `inputs` at times from `clock` (tests).
    pub fn with(warn: u64, inputs: InputsFn, clock: ClockFn) -> MemSampler {
        MemSampler {
            warn: AtomicU64::new(warn),
            inputs,
            clock,
            seen: Mutex::default(),
            returned: Mutex::default(),
            missed: Mutex::default(),
            compiles: AtomicU64::new(0),
            swapped: Mutex::new((None, None)),
        }
    }

    /// A new threshold (config reload).
    pub fn set_warn(&self, warn: u64) {
        self.warn.store(warn, Ordering::Relaxed);
    }

    pub fn sample(&self) -> io::Result<MemSample> {
        let i = (self.inputs)()?;
        let now = (self.clock)();
        let warn = self.warn.load(Ordering::Relaxed);
        let out = rate(&self.seen, now, i.swapouts);
        let back = i.swapins.map(|n| rate(&self.returned, now, n));
        let swapping = self.swapping(now, i.swapouts);
        let mut s = i.sample(back.map_or(out, |b| b.min(out)), warn, swapping);
        if let Some(idle) = &i.idle {
            let compiles = self.compiles.load(Ordering::Relaxed);
            let missed = self.missed(now, back.unwrap_or(0.0), warn as f64);
            s.available += idle.gives(compiles, missed, warn);
        }
        Ok(s)
    }

    /// The rate idle memory is judged by: `back` now, at most `warn`, and what it was before,
    /// fading ([`MISSED_FADE`]). Memory that was missed would only go out and come back again.
    fn missed(&self, now: Instant, back: f64, warn: f64) -> f64 {
        let mut g = self.missed.lock().unwrap_or_else(|p| p.into_inner());
        let before = g.map_or(0.0, |(at, rate)| {
            let since = now.saturating_duration_since(at).as_secs_f64();
            rate * (-since / MISSED_FADE.as_secs_f64()).exp()
        });
        let rate = back.min(warn).max(before);
        *g = Some((now, rate));
        rate
    }

    /// The memory the compiles admitted here hold now, in bytes: not idle, so not to be
    /// swapped out for others ([`Idle::gives`]).
    pub fn set_compiles(&self, bytes: u64) {
        self.compiles.store(bytes, Ordering::Relaxed);
    }

    #[cfg(test)]
    pub fn compiles(&self) -> u64 {
        self.compiles.load(Ordering::Relaxed)
    }

    /// Whether pages were swapped out in the last [`SWAPOUT_HOLD`], as far as the readings
    /// tell (`count` so far, at `now`).
    fn swapping(&self, now: Instant, count: u64) -> bool {
        let mut g = self.swapped.lock().unwrap_or_else(|p| p.into_inner());
        if g.0.replace(count).is_some_and(|before| count > before) {
            g.1 = Some(now);
        }
        g.1.is_some_and(|t| now.saturating_duration_since(t) < SWAPOUT_HOLD)
    }
}

/// Pages per second, from the oldest reading of the last [`SWAPOUT_WINDOW`] to this
/// one (`count` at `now`). Readings come with admission activity, so after a quiet spell
/// the only earlier reading is older: the first rate after it spans the quiet spell, the
/// next ones the window again. Readings closer than 1 s keep the last rate. Over readings
/// spanning less than [`SWAPOUT_MIN_SPAN`] the rate is 0: too short to mean pressure.
fn rate(readings: &Mutex<Readings>, now: Instant, count: u64) -> f64 {
    let mut g = readings.lock().unwrap_or_else(|p| p.into_inner());
    let (seen, last) = &mut *g;
    if seen
        .back()
        .is_some_and(|&(t, _)| now.saturating_duration_since(t) < SWAPOUT_STEP)
    {
        return *last;
    }
    seen.push_back((now, count));
    // The oldest reading in the window is the base; an older one only if it is all there is.
    while seen.len() > 2 && now.saturating_duration_since(seen[0].0) > SWAPOUT_WINDOW {
        seen.pop_front();
    }
    let (t0, c0) = seen[0];
    let secs = now.saturating_duration_since(t0).as_secs_f64();
    *last = if secs >= SWAPOUT_MIN_SPAN.as_secs_f64() {
        count.saturating_sub(c0) as f64 / secs
    } else {
        0.0
    };
    *last
}

/// What the kernel reports now: on macOS `host_statistics64` × the page size, `hw.memsize`,
/// `kern.memorystatus_vm_pressure_level` and `vm.swapusage`; on Linux `/proc/meminfo`
/// (`MemAvailable`, `MemTotal`, swap) bounded by the cgroup's limit, `/proc/vmstat` and PSI;
/// on Windows `GlobalMemoryStatusEx`.
pub fn inputs() -> io::Result<MemInputs> {
    platform_inputs()
}

#[cfg(target_os = "macos")]
fn platform_inputs() -> io::Result<MemInputs> {
    // SAFETY: host_statistics64 fills a vm_statistics64 of `count` natural_t words, which is
    // what the struct holds; mach_host_self names this host.
    let stats = unsafe {
        let mut s: libc::vm_statistics64 = std::mem::zeroed();
        let mut count = libc::HOST_VM_INFO64_COUNT;
        #[allow(deprecated)]
        let host = libc::mach_host_self();
        let r = libc::host_statistics64(
            host,
            libc::HOST_VM_INFO64,
            (&mut s as *mut libc::vm_statistics64).cast(),
            &mut count,
        );
        if r != libc::KERN_SUCCESS {
            return Err(io::Error::other(format!("host_statistics64: {r}")));
        }
        s
    };
    // SAFETY: sysconf has no preconditions.
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    let page = u64::try_from(page).map_err(|_| io::Error::last_os_error())?;
    let swap: libc::xsw_usage = sysctl_int("vm.swapusage").unwrap_or(libc::xsw_usage {
        xsu_total: 0,
        xsu_avail: 0,
        xsu_used: 0,
        xsu_pagesize: 0,
        xsu_encrypted: 0,
    });
    Ok(MemInputs {
        page,
        free: u64::from(stats.free_count),
        inactive: u64::from(stats.inactive_count),
        file_backed: u64::from(stats.external_page_count),
        purgeable: u64::from(stats.purgeable_count),
        compressor: u64::from(stats.compressor_page_count),
        uncompressed_pct: sysctl_int("kern.memorystatus_level").unwrap_or(0),
        physical: sysctl_int("hw.memsize")?,
        level: sysctl_int("kern.memorystatus_vm_pressure_level").unwrap_or(1),
        swap_total: swap.xsu_total,
        swap_used: swap.xsu_used,
        swapouts: stats.swapouts,
        swapins: Some(stats.swapins),
        idle: None,
    })
}

#[cfg(windows)]
fn platform_inputs() -> io::Result<MemInputs> {
    let m = crate::sys::memory_status()?;
    Ok(windows_inputs(
        m.total,
        m.available,
        m.commit_limit,
        m.commit_available,
    ))
}

/// Windows: available and total physical memory, and the page file beyond RAM as swap. The
/// level stays normal: pressure shows as less available memory. Memory is promised (committed)
/// before it is used, and with no page file no more than the RAM can be: what is left to
/// promise is then all a new process gets, however much RAM is still unused. A page file may
/// grow, so with one the RAM counts.
#[cfg(any(windows, test))]
fn windows_inputs(
    total: u64,
    available: u64,
    commit_limit: u64,
    commit_available: u64,
) -> MemInputs {
    let swap_total = commit_limit.saturating_sub(total);
    MemInputs {
        page: 1,
        free: if swap_total == 0 {
            available.min(commit_available)
        } else {
            available
        },
        inactive: 0,
        file_backed: 0,
        purgeable: 0,
        compressor: 0,
        uncompressed_pct: 0,
        physical: total,
        level: 1,
        swap_total,
        swap_used: commit_limit
            .saturating_sub(commit_available)
            .saturating_sub(total.saturating_sub(available))
            .min(swap_total),
        swapouts: 0,
        swapins: None,
        idle: None,
    }
}

/// A sysctl holding a plain value (`u32`, `u64`, `xsw_usage`).
#[cfg(target_os = "macos")]
fn sysctl_int<T: Copy>(name: &str) -> io::Result<T> {
    let c = std::ffi::CString::new(name).map_err(io::Error::other)?;
    // SAFETY: only plain-data types (integers, C structs) are read this way.
    let mut v: T = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<T>();
    // SAFETY: sysctlbyname writes at most `len` bytes into `v`.
    let r = unsafe {
        libc::sysctlbyname(
            c.as_ptr(),
            (&mut v as *mut T).cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if r != 0 {
        return Err(io::Error::last_os_error());
    }
    if len != std::mem::size_of::<T>() {
        return Err(io::Error::other(format!("{name}: {len} bytes")));
    }
    Ok(v)
}

#[cfg(all(unix, not(target_os = "macos")))]
fn platform_inputs() -> io::Result<MemInputs> {
    use std::sync::OnceLock;
    let read = |p: &Path| std::fs::read_to_string(p).ok();
    // The daemon's cgroups don't change while it runs: found once.
    static LEVELS: OnceLock<Vec<CgroupLevel>> = OnceLock::new();
    let levels = LEVELS.get_or_init(|| {
        cgroup_levels(
            &read(Path::new("/proc/self/cgroup")).unwrap_or_default(),
            &read(Path::new("/proc/self/mountinfo")).unwrap_or_default(),
        )
    });
    // SAFETY: sysconf has no preconditions.
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    linux_now(levels, u64::try_from(page).unwrap_or(4096), &read, &|p| {
        use std::os::unix::fs::{FileTypeExt, MetadataExt};
        let m = std::fs::metadata(p).ok()?;
        let dev = if m.file_type().is_block_device() {
            m.rdev()
        } else {
            m.dev()
        };
        Some((libc::major(dev).into(), libc::minor(dev).into()))
    })
}

/// Linux's inputs, its files read through `read`; `page`: the kernel's page size; `device`: the
/// (major, minor) of a block device, or of the one a file is on.
#[cfg(any(all(unix, not(target_os = "macos")), test))]
fn linux_now(
    levels: &[CgroupLevel],
    page: u64,
    read: &dyn Fn(&Path) -> Option<String>,
    device: &dyn Fn(&Path) -> Option<(u64, u64)>,
) -> io::Result<MemInputs> {
    let meminfo = read(Path::new("/proc/meminfo"))
        .ok_or_else(|| io::Error::other("/proc/meminfo cannot be read"))?;
    let cgroup = cgroup_mem(levels, read);
    let vmstat = linux_vmstat(&meminfo, cgroup, levels, read);
    let level = linux_level(&meminfo, cgroup, levels, read);
    let mut i = linux_inputs(&meminfo, &vmstat, cgroup, level)?;
    i.swapouts = i.swapouts.saturating_mul(page) / SWAP_PAGE;
    i.swapins = (i.swapins).map(|n| n.saturating_mul(page) / SWAP_PAGE);
    // Under a limit below the RAM, the host's idle memory gives the daemon's cgroup nothing.
    if i.swap_total > 0 && !limited(&meminfo, cgroup) {
        i.idle = linux_idle(&meminfo, levels, read, device);
    }
    Ok(i)
}

/// The idle memory swap can take; `None` where it can't be told how much tasks stall on memory
/// (no PSI), or the kernel is told not to swap (`vm.swappiness` 0).
#[cfg(any(all(unix, not(target_os = "macos")), test))]
fn linux_idle(
    meminfo: &str,
    levels: &[CgroupLevel],
    read: &dyn Fn(&Path) -> Option<String>,
    device: &dyn Fn(&Path) -> Option<(u64, u64)>,
) -> Option<Idle> {
    let text = |p: &str| read(Path::new(p));
    if text("/proc/sys/vm/swappiness").is_some_and(|s| s.trim() == "0") {
        return None;
    }
    let (free, zram) = swap_room(&text("/proc/swaps")?, read, device);
    let zswap = text("/sys/module/zswap/parameters/enabled").is_some_and(|s| s.starts_with('Y'));
    let stalled = psi_avg10(&text("/proc/pressure/memory")?, "some");
    let own = own_psi(levels, read).map_or(0.0, |t| psi_avg10(&t, "some"));
    Some(Idle {
        inactive: meminfo_field(meminfo, "Inactive(anon)")?,
        anonymous: meminfo_field(meminfo, "AnonPages")?,
        room: swap_use(
            free.min(cgroup_swap(levels, read)),
            meminfo_field(meminfo, "MemTotal")?,
        ),
        in_ram: zram || zswap,
        calm_pct: calm_pct(stalled.max(own)),
    })
}

/// The bytes the swap limits (v2) of the daemon's cgroups still let go to swap, `u64::MAX` with
/// none. What other cgroups hold may go out past it, but which of them may isn't seen from
/// here, and a machine that keeps one container off swap keeps its others off it too. v1 has none
/// to look at: its limit on memory with swap is never below that on memory.
#[cfg(any(all(unix, not(target_os = "macos")), test))]
fn cgroup_swap(levels: &[CgroupLevel], read: &dyn Fn(&Path) -> Option<String>) -> u64 {
    let num = |l: &CgroupLevel, f: &str| read(&l.dir.join(f))?.trim().parse::<u64>().ok();
    (levels.iter().filter(|l| l.v2))
        .filter_map(|l| {
            // `max` (no limit) doesn't parse.
            let limit = num(l, "memory.swap.max")?;
            Some(limit.saturating_sub(num(l, "memory.swap.current").unwrap_or(0)))
        })
        .min()
        .unwrap_or(u64::MAX)
}

/// The percent of idle memory that counts with tasks stalled on memory for `some` percent of the
/// last 10 s: none at [`PSI_PERCENT`], where admission stops altogether.
#[cfg(any(all(unix, not(target_os = "macos")), test))]
fn calm_pct(some: f64) -> u32 {
    (fade(some, PSI_PERCENT) * 100.0) as u32
}

/// How much of `free` bytes of swap idle memory may be counted on to go to, on a machine with
/// `physical` RAM: a third, as compiles never seen before may need several times what was
/// predicted, and never the last of it, the size of the RAM's reserve.
#[cfg(any(all(unix, not(target_os = "macos")), test))]
fn swap_use(free: u64, physical: u64) -> u64 {
    (free / 3).min(free.saturating_sub(reserve(physical)))
}

/// The bytes the swap of `/proc/swaps` text still takes, and whether some of it is zram. Swap on a
/// spinning disk counts for nothing, nor does any the kernel would use no sooner than that: its
/// pages come back too slowly.
#[cfg(any(all(unix, not(target_os = "macos")), test))]
fn swap_room(
    swaps: &str,
    read: &dyn Fn(&Path) -> Option<String>,
    device: &dyn Fn(&Path) -> Option<(u64, u64)>,
) -> (u64, bool) {
    // A partition's queue is its disk's.
    let spins = |name: &str| {
        device(Path::new(name)).is_some_and(|(major, minor)| {
            ["queue", "../queue"].iter().any(|q| {
                read(Path::new(&format!(
                    "/sys/dev/block/{major}:{minor}/{q}/rotational"
                )))
                .is_some_and(|t| t.trim() == "1")
            })
        })
    };
    // Filename, type, size, used (KiB), priority.
    let all: Vec<(&str, u64, u64, i64)> = (swaps.lines().skip(1))
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            let [name, _, size, used, priority] = f[..] else {
                return None;
            };
            let kib = |v: &str| v.parse::<u64>().ok().map(|n| n.saturating_mul(1024));
            Some((name, kib(size)?, kib(used)?, priority.parse().ok()?))
        })
        .collect();
    let slow = all.iter().filter(|s| spins(s.0)).map(|s| s.3).max();
    let fast = all.iter().filter(|s| slow.is_none_or(|p| s.3 > p));
    fast.fold((0, false), |(room, zram), &(name, size, used, _)| {
        (
            room + size.saturating_sub(used),
            zram || name.starts_with("/dev/zram"),
        )
    })
}

/// The pressure level: the system's or the cgroup's own (v2), the higher; the cgroup's alone
/// where its limit is below the RAM: a container's compiles aren't what stalls the rest of
/// the host, and what stalls them shows there.
#[cfg(any(all(unix, not(target_os = "macos")), test))]
fn linux_level(
    meminfo: &str,
    cgroup: Option<CgroupMem>,
    levels: &[CgroupLevel],
    read: &dyn Fn(&Path) -> Option<String>,
) -> u32 {
    let own = own_psi(levels, read);
    let system = if own.is_some() && limited(meminfo, cgroup) {
        None
    } else {
        read(Path::new("/proc/pressure/memory"))
    };
    let level = |t: Option<String>| t.map(|t| psi_level(&t));
    level(own).max(level(system)).unwrap_or(1)
}

/// `/proc/vmstat`, whose swap-outs are the whole host's: empty where the cgroup's own pressure
/// alone counts ([`linux_level`]).
#[cfg(any(all(unix, not(target_os = "macos")), test))]
fn linux_vmstat(
    meminfo: &str,
    cgroup: Option<CgroupMem>,
    levels: &[CgroupLevel],
    read: &dyn Fn(&Path) -> Option<String>,
) -> String {
    if limited(meminfo, cgroup) && own_psi(levels, read).is_some() {
        return String::new();
    }
    read(Path::new("/proc/vmstat")).unwrap_or_default()
}

/// The PSI text of the daemon's own cgroup (v2).
#[cfg(any(all(unix, not(target_os = "macos")), test))]
fn own_psi(levels: &[CgroupLevel], read: &dyn Fn(&Path) -> Option<String>) -> Option<String> {
    let own = levels.first().filter(|l| l.v2)?;
    read(&own.dir.join("memory.pressure"))
}

/// Whether the cgroup's limit is below the RAM.
#[cfg(any(all(unix, not(target_os = "macos")), test))]
fn limited(meminfo: &str, cgroup: Option<CgroupMem>) -> bool {
    cgroup.is_some_and(|c| meminfo_field(meminfo, "MemTotal") > Some(c.limit))
}

/// `name`'s value in `/proc/meminfo` text, in bytes.
#[cfg(any(all(unix, not(target_os = "macos")), test))]
fn meminfo_field(text: &str, name: &str) -> Option<u64> {
    text.lines()
        .find_map(|l| l.strip_prefix(name)?.strip_prefix(':'))
        .and_then(|v| v.trim().trim_end_matches("kB").trim().parse::<u64>().ok())
        .map(|kib| kib * 1024)
}

/// Linux's inputs from `/proc/meminfo` and `/proc/vmstat` text, the cgroup's memory and the
/// PSI level. available = `MemAvailable`, the kernel's own estimate of what a new workload can
/// have without swapping (free, plus the reclaimable page cache and slab); kernels before 3.14
/// lack it: `MemFree` + `Inactive(file)` then. Within a cgroup's limit, available and
/// physical are at most what the cgroup allows: `/proc/meminfo` shows the host's memory even
/// in a container.
#[cfg(any(all(unix, not(target_os = "macos")), test))]
fn linux_inputs(
    meminfo: &str,
    vmstat: &str,
    cgroup: Option<CgroupMem>,
    level: u32,
) -> io::Result<MemInputs> {
    let field = |name: &str| {
        meminfo_field(meminfo, name)
            .ok_or_else(|| io::Error::other(format!("/proc/meminfo has no {name}")))
    };
    let (mut free, mut file_inactive) = match meminfo_field(meminfo, "MemAvailable") {
        Some(a) => (a, 0),
        None => (field("MemFree")?, field("Inactive(file)")?),
    };
    let mut physical = field("MemTotal")?;
    if let Some(cg) = cgroup {
        physical = physical.min(cg.limit);
        if cg.headroom < free + file_inactive {
            (free, file_inactive) = (cg.headroom, 0);
        }
    }
    let swap_total = meminfo_field(meminfo, "SwapTotal").unwrap_or(0);
    let count = |name: &str| {
        (vmstat.lines()).find_map(|l| l.strip_prefix(name)?.trim().parse::<u64>().ok())
    };
    Ok(MemInputs {
        page: 1,
        free,
        inactive: file_inactive,
        file_backed: file_inactive,
        purgeable: 0,
        compressor: 0,
        uncompressed_pct: 0,
        physical,
        level,
        swap_total,
        swap_used: swap_total
            .saturating_sub(meminfo_field(meminfo, "SwapFree").unwrap_or(swap_total)),
        swapouts: count("pswpout ").unwrap_or(0),
        swapins: count("pswpin "),
        idle: None,
    })
}

/// One cgroup the daemon is in (its own or an ancestor, up to its hierarchy's mount point),
/// whose memory limit bounds it: cgroup v2 (`memory.max`, `memory.high`) or v1's memory controller
/// (`memory.limit_in_bytes`).
#[cfg(any(all(unix, not(target_os = "macos")), test))]
#[derive(Clone, Debug, PartialEq, Eq)]
struct CgroupLevel {
    dir: PathBuf,
    v2: bool,
}

/// The daemon's cgroups with a memory controller, its own first then each ancestor, from
/// `/proc/self/cgroup` and `/proc/self/mountinfo` text: v2's hierarchy, else v1's memory
/// controller. A cgroup path is relative to its hierarchy's mount root (a container's mount
/// root is its own cgroup). Empty if there are none (not Linux, or nothing mounted).
#[cfg(any(all(unix, not(target_os = "macos")), test))]
fn cgroup_levels(cgroups: &str, mountinfo: &str) -> Vec<CgroupLevel> {
    // (mount root, mount point) of the v2 hierarchy, and of v1's memory controller.
    let (mut v2, mut v1) = (None, None);
    for line in mountinfo.lines() {
        let Some((pre, post)) = line.split_once(" - ") else {
            continue;
        };
        let pre: Vec<&str> = pre.split(' ').collect();
        let post: Vec<&str> = post.split(' ').collect();
        let (Some(root), Some(point), Some(fs)) = (pre.get(3), pre.get(4), post.first()) else {
            continue;
        };
        let path = crate::storage::unescape_mount;
        let mount = (path(root), path(point));
        match *fs {
            "cgroup2" if v2.is_none() => v2 = Some(mount),
            "cgroup"
                if v1.is_none()
                    && post
                        .get(2)
                        .is_some_and(|o| o.split(',').any(|o| o == "memory")) =>
            {
                v1 = Some(mount)
            }
            _ => {}
        }
    }
    // `hierarchy:controllers:path`: v2's is `0::path`, v1's memory one lists `memory`.
    let path_of = |v2: bool| {
        cgroups.lines().find_map(|l| {
            let mut it = l.splitn(3, ':');
            let (id, ctl, path) = (it.next()?, it.next()?, it.next()?);
            let ours = if v2 {
                id == "0" && ctl.is_empty()
            } else {
                ctl.split(',').any(|c| c == "memory")
            };
            ours.then(|| path.to_string())
        })
    };
    let (mount, path, is_v2) = match (v1, path_of(false), v2, path_of(true)) {
        (Some(m), Some(p), _, _) => (m, p, false),
        (_, _, Some(m), Some(p)) => (m, p, true),
        _ => return Vec::new(),
    };
    let (root, point) = mount;
    // Outside the mount's root (a container's cgroup namespace shows `/`): the mount point is
    // the daemon's own cgroup.
    let rel = Path::new(&path)
        .strip_prefix(&root)
        .unwrap_or(Path::new(""));
    let mut dir = point.join(rel).components().collect::<PathBuf>();
    let mut levels = Vec::new();
    while dir.starts_with(&point) {
        levels.push(CgroupLevel {
            dir: dir.clone(),
            v2: is_v2,
        });
        if !dir.pop() {
            break;
        }
    }
    levels
}

/// The tightest memory limit over a cgroup and its ancestors.
#[cfg(any(all(unix, not(target_os = "macos")), test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CgroupMem {
    /// The limit, in bytes.
    limit: u64,
    /// What it still allows: limit − usage, plus the page cache and slab the kernel reclaims
    /// within the cgroup, as `MemAvailable` counts them.
    headroom: u64,
}

/// The tightest limit of `levels` (none: `None`), read through `read`.
#[cfg(any(all(unix, not(target_os = "macos")), test))]
fn cgroup_mem(levels: &[CgroupLevel], read: &dyn Fn(&Path) -> Option<String>) -> Option<CgroupMem> {
    let num = |dir: &Path, f: &str| read(&dir.join(f))?.trim().parse::<u64>().ok();
    let stat = |dir: &Path, key: &str| {
        read(&dir.join("memory.stat"))?.lines().find_map(|l| {
            let (k, v) = l.split_once(' ')?;
            (k == key).then(|| v.trim().parse::<u64>().ok()).flatten()
        })
    };
    levels
        .iter()
        .filter_map(|l| {
            // v2's `max` (no limit) doesn't parse; v1's no limit is a huge number, which the
            // RAM bounds later. Past `memory.high` the kernel slows the cgroup down.
            // Page cache read twice is active: after a build, most of it.
            let (limit, usage, reclaimable) = if l.v2 {
                let (max, high) = (num(&l.dir, "memory.max"), num(&l.dir, "memory.high"));
                (
                    max.into_iter().chain(high).min()?,
                    num(&l.dir, "memory.current")?,
                    ["inactive_file", "active_file", "slab_reclaimable"]
                        .iter()
                        .filter_map(|k| stat(&l.dir, k))
                        .fold(0, u64::saturating_add),
                )
            } else {
                (
                    num(&l.dir, "memory.limit_in_bytes")?,
                    num(&l.dir, "memory.usage_in_bytes")?,
                    ["inactive_file", "active_file"]
                        .iter()
                        .filter_map(|k| {
                            stat(&l.dir, &format!("total_{k}")).or_else(|| stat(&l.dir, k))
                        })
                        .fold(0, u64::saturating_add),
                )
            };
            Some(CgroupMem {
                limit,
                headroom: limit
                    .saturating_sub(usage)
                    .saturating_add(reclaimable.min(usage)),
            })
        })
        .min_by_key(|c| c.headroom)
}

/// The pressure level (1 normal, 2 warn, 4 critical, as macOS's) from PSI text
/// (`/proc/pressure/memory`, a cgroup's `memory.pressure`): warn once some task was stalled on
/// memory for 10% of the last 10 s, critical once every task was (`full`). Normal if unread.
#[cfg(any(all(unix, not(target_os = "macos")), test))]
pub fn psi_level(text: &str) -> u32 {
    if psi_avg10(text, "full") >= PSI_PERCENT {
        4
    } else if psi_avg10(text, "some") >= PSI_PERCENT {
        2
    } else {
        1
    }
}

/// The percent of the last 10 s that PSI text gives for `kind` (`some` or `full` tasks stalled);
/// 0 if it has none.
#[cfg(any(all(unix, not(target_os = "macos")), test))]
fn psi_avg10(text: &str, kind: &str) -> f64 {
    text.lines()
        .find_map(|l| l.strip_prefix(kind)?.strip_prefix(' '))
        .and_then(|rest| {
            rest.split(' ')
                .find_map(|kv| kv.strip_prefix("avg10="))?
                .parse::<f64>()
                .ok()
        })
        .unwrap_or(0.0)
}

/// The PSI share of the last 10 s (percent) that means pressure ([`psi_level`]).
#[cfg(any(all(unix, not(target_os = "macos")), test))]
const PSI_PERCENT: f64 = 10.0;

/// `kern.memorystatus_vm_pressure_level`: 1 normal, 2 warn, 4 critical.
pub fn pressure_of_level(level: u32) -> Pressure {
    match level {
        0 | 1 => Pressure::Normal,
        2 => Pressure::Warn,
        _ => Pressure::Critical,
    }
}

/// `MMRC_TEST_MEM`'s value: `<available>,<physical>,<pressure>` in bytes, the pressure as
/// `normal`/`warn`/`critical` or the kernel's level (1, 2, 4).
pub fn parse_test_mem(v: &str) -> Option<MemSample> {
    let mut it = v.split(',').map(str::trim);
    let available = it.next()?.parse().ok()?;
    let physical = it.next()?.parse().ok()?;
    let pressure = match it.next()? {
        "normal" => Pressure::Normal,
        "warn" => Pressure::Warn,
        "critical" => Pressure::Critical,
        n => pressure_of_level(n.parse().ok()?),
    };
    Some(MemSample {
        available,
        physical,
        pressure,
    })
}

/// What a compile's memory and time are predicted by: (crate name, crate types, profile
/// summary `opt=<o>,debug=<d>`, with `,check` for one that makes no code, package): the package
/// as `<name>@<version>`, then its features' digest when any is on, then ` test` for a test
/// harness.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct UnitClass {
    pub krate: String,
    pub crate_types: Vec<String>,
    pub profile: String,
    pub package: String,
}

/// `<name>@<version>`, then ` <digest>` of its `--cfg feature="..."` set when one is on, then
/// ` test` with `--test`: what tells apart the units of one crate name ([`UnitClass`]).
fn package_of(args: &RustcArgs, env: &[(String, String)]) -> String {
    let var = |k: &str| {
        (env.iter())
            .find(|(n, _)| n == k)
            .map_or("", |(_, v)| v.as_str())
    };
    let mut features: Vec<&str> = (args.argv.windows(2))
        .filter(|w| w[0] == "--cfg" && w[1].starts_with("feature="))
        .map(|w| w[1].as_str())
        .collect();
    features.sort_unstable();
    let mut out = format!("{}@{}", var("CARGO_PKG_NAME"), var("CARGO_PKG_VERSION"));
    if !features.is_empty() {
        let digest = blake3::hash(features.join("\n").as_bytes());
        out.push(' ');
        out.push_str(&digest.to_hex()[..8]);
    }
    if args.test {
        out.push_str(" test");
    }
    out
}

/// Whether the compile makes no code (`cargo check`, clippy): it takes about half the time of
/// one that does, and less memory.
fn checks_only(args: &RustcArgs) -> bool {
    let codeless = |k: EmitKind| matches!(k, EmitKind::DepInfo | EmitKind::Metadata);
    !args.emit.is_empty() && args.emit.iter().all(|e| codeless(e.kind))
}

impl UnitClass {
    /// The class of the compile `args` describes (run with `env`), from its unit info.
    pub fn of(args: &RustcArgs, env: &[(String, String)]) -> UnitClass {
        let info = crate::variants::unit_info(args, &[], "");
        let get = |key: &str| {
            info.profile
                .split(',')
                .find_map(|kv| kv.strip_prefix(key)?.strip_prefix('='))
                .unwrap_or("0")
                .to_string()
        };
        UnitClass {
            krate: args.crate_name.clone().unwrap_or_default(),
            crate_types: info.crate_types,
            profile: format!(
                "opt={},debug={}{}",
                get("opt-level"),
                get("debuginfo"),
                if checks_only(args) { ",check" } else { "" }
            ),
            package: package_of(args, env),
        }
    }
}

/// Samples kept per class.
const WINDOW: usize = 20;
/// Classes kept: the ones recorded most recently.
const MAX_CLASSES: usize = 4096;
/// Predicted without history: a linking unit (rustc plus its linker), and any other.
pub const DEFAULT_LINKING: u64 = 3 * GIB / 2;
pub const DEFAULT_OTHER: u64 = GIB;

/// The p95 of `samples` by nearest rank (the smallest with at least 95% of them at or below
/// it); `None` of none.
fn p95(samples: &VecDeque<u64>) -> Option<u64> {
    let mut s: Vec<u64> = samples.iter().copied().collect();
    s.sort_unstable();
    let rank = (s.len() * 95).div_ceil(100).max(1);
    s.get(rank - 1).copied()
}

/// Samples a class needs before one of them can be an outlier ([`likely_peak`]).
const OUTLIER_SAMPLES: usize = 5;

/// The [`p95`] of `samples`, less one outlier: of [`OUTLIER_SAMPLES`] or more, the largest does
/// not count when it is over twice the next. Of fewer than 20 samples the p95 is the largest,
/// so one odd peak would be kept free for every such compile. (Seen: one of 16.5 GiB among 13
/// of up to 6.5, and 106 compiles waiting for memory with 11 GiB to have.) Two high ones count.
fn likely_peak(samples: &VecDeque<u64>) -> Option<u64> {
    let p = p95(samples)?;
    if samples.len() < OUTLIER_SAMPLES {
        return Some(p);
    }
    let mut s: Vec<u64> = samples.iter().copied().collect();
    s.sort_unstable();
    let (next, most) = (s[s.len() - 2], s[s.len() - 1]);
    Some(if most / 2 > next { p.min(next) } else { p })
}

/// The peak RSS of recent compiles per [`UnitClass`], kept in `<dir>/rss-history` (postcard)
/// and saved with the counters.
#[derive(Debug)]
pub struct RssHistory {
    path: PathBuf,
    inner: Mutex<History>,
}

#[derive(Debug, Default)]
struct History {
    /// Each class's samples, and when it was last recorded (a [`History::seq`] value).
    by_class: HashMap<UnitClass, (VecDeque<u64>, u64)>,
    /// Counts records: orders the classes by recency.
    seq: u64,
    /// Changed since the last save.
    dirty: bool,
}

impl History {
    /// Drop the least recently recorded class while there are more than [`MAX_CLASSES`] (one
    /// at most after a record: a scan, no sort).
    fn bound(&mut self) {
        while self.by_class.len() > MAX_CLASSES {
            let oldest = self
                .by_class
                .iter()
                .min_by_key(|(_, (_, at))| *at)
                .map(|(c, _)| c.clone());
            match oldest {
                Some(c) => self.by_class.remove(&c),
                None => break,
            };
        }
    }
}

impl RssHistory {
    /// The history saved at `path` (classes least recently recorded first); empty if there
    /// is none or it can't be read.
    pub fn open(path: &Path) -> RssHistory {
        let saved = std::fs::read(path)
            .ok()
            .and_then(|b| postcard::from_bytes::<Vec<(UnitClass, Vec<u64>)>>(&b).ok())
            .unwrap_or_default();
        let mut h = History::default();
        let skip = saved.len().saturating_sub(MAX_CLASSES);
        for (c, s) in saved.into_iter().skip(skip) {
            h.seq += 1;
            let s = s.into_iter().rev().take(WINDOW).rev().collect();
            h.by_class.insert(c, (s, h.seq));
        }
        RssHistory {
            path: path.to_path_buf(),
            inner: Mutex::new(h),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, History> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// One compile of class `c` peaked at `max_rss` bytes; the oldest of more than 20 goes,
    /// and so does the least recently recorded class beyond `MAX_CLASSES` (4096).
    pub fn record(&self, c: &UnitClass, max_rss: u64) {
        let mut g = self.lock();
        g.seq += 1;
        let seq = g.seq;
        let (v, at) = g.by_class.entry(c.clone()).or_default();
        v.push_back(max_rss);
        while v.len() > WINDOW {
            v.pop_front();
        }
        *at = seq;
        g.bound();
        g.dirty = true;
    }

    /// The memory a compile of class `c` is predicted to need: the p95 (nearest rank) of its
    /// samples, less one outlier ([`likely_peak`]); without any, the largest of the same crate in another version, profile or
    /// set of features; without those, 1.5 GiB if it links (`linking`), else 1 GiB.
    pub fn predict(&self, c: &UnitClass, linking: bool) -> u64 {
        let g = self.lock();
        if let Some(p) = g.by_class.get(c).and_then(|(v, _)| likely_peak(v)) {
            return p;
        }
        let test = c.package.ends_with(" test");
        g.by_class
            .iter()
            .filter(|(k, _)| k.krate == c.krate && k.crate_types == c.crate_types)
            .filter(|(k, _)| k.package.ends_with(" test") == test)
            .filter_map(|(_, (v, _))| likely_peak(v))
            .max()
            .unwrap_or(if linking {
                DEFAULT_LINKING
            } else {
                DEFAULT_OTHER
            })
    }

    /// Every class with its samples, oldest first.
    pub fn samples(&self) -> Vec<(UnitClass, Vec<u64>)> {
        let g = self.lock();
        let mut v: Vec<_> = g
            .by_class
            .iter()
            .map(|(c, (s, _))| (c.clone(), s.iter().copied().collect()))
            .collect();
        v.sort_by(|a, b| a.0.krate.cmp(&b.0.krate));
        v
    }

    /// Save to the file it was opened from (written aside, renamed into place) if anything
    /// changed. Best effort.
    pub fn save(&self) {
        let body = {
            let mut g = self.lock();
            if !g.dirty {
                return;
            }
            g.dirty = false;
            // Least recently recorded first: `open` restores the order from it.
            let mut by_age: Vec<_> = g.by_class.iter().collect();
            by_age.sort_unstable_by_key(|(_, (_, at))| *at);
            let v: Vec<(&UnitClass, Vec<u64>)> = by_age
                .into_iter()
                .map(|(c, (s, _))| (c, s.iter().copied().collect()))
                .collect();
            match postcard::to_stdvec(&v) {
                Ok(b) => b,
                Err(_) => return,
            }
        };
        // The periodic writer and the exit paths share the temp name: one write at a time.
        static WRITING: Mutex<()> = Mutex::new(());
        let _one = WRITING.lock().unwrap_or_else(|p| p.into_inner());
        let mut tmp = self.path.clone().into_os_string();
        tmp.push(format!(".{}", std::process::id()));
        let tmp = PathBuf::from(tmp);
        if std::fs::write(&tmp, &body)
            .and_then(|()| std::fs::rename(&tmp, &self.path))
            .is_err()
        {
            let _ = std::fs::remove_file(&tmp);
            self.lock().dirty = true;
        }
    }
}

/// A human size for logs and status: `1.5 GiB`, `300 MiB`.
pub fn human(bytes: u64) -> String {
    if bytes >= GIB {
        format!("{:.1} GiB", bytes as f64 / GIB as f64)
    } else {
        format!("{} MiB", bytes / MIB)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::Arc;

    /// Public-first: the reserve suits any machine. An 8 GiB laptop keeps
    /// 1 GiB (not 4 GiB, half its RAM), a 4 GiB board or VM 512 MiB; 32 GiB and up keep 4 GiB.
    #[test]
    fn reserve_scales_with_ram_up_to_4gib() {
        assert_eq!(reserve(4 * GIB), GIB / 2);
        assert_eq!(reserve(8 * GIB), GIB);
        assert_eq!(reserve(16 * GIB), 2 * GIB);
        assert_eq!(reserve(32 * GIB), 4 * GIB);
        assert_eq!(reserve(64 * GIB), 4 * GIB);
        assert_eq!(reserve(1024 * GIB), 4 * GIB);
        assert_eq!(reserve(0), 0);
        for physical in [2 * GIB, 8 * GIB, 64 * GIB, 512 * GIB] {
            assert!(reserve(physical) < physical / 2, "{}", human(physical));
        }
    }

    /// `/proc/meminfo` of a 32 GiB Linux machine that has been building for a while: little
    /// free, much page cache.
    const MEMINFO: &str = "MemTotal:       32768000 kB\nMemFree:         1572864 kB\n\
        MemAvailable:   18874368 kB\nBuffers:          102400 kB\nCached:         17000000 kB\n\
        Active(file):   12582912 kB\nInactive(file):  5242880 kB\nSwapTotal:       8388608 kB\n\
        SwapFree:        8000000 kB\n";

    /// Linux: available is `MemAvailable` (18 GiB here, not MemFree + Inactive(file) = 6.5
    /// GiB), swap and swap-outs from meminfo and vmstat; a kernel without `MemAvailable`
    /// (before 3.14) falls back to MemFree + Inactive(file).
    #[test]
    fn linux_available_is_memavailable() {
        let i = linux_inputs(MEMINFO, "pgpgin 1\npswpout 77\n", None, 1).unwrap();
        let s = i.sample(0.0, 256, false);
        assert_eq!(s.available, 18_874_368 * 1024);
        assert_eq!(s.physical, 32_768_000 * 1024);
        assert_eq!(s.pressure, Pressure::Normal);
        assert_eq!(i.swapouts, 77);
        assert_eq!(i.swap_total, 8_388_608 * 1024);
        assert_eq!(i.swap_used, (8_388_608 - 8_000_000) * 1024);
        let old: String = MEMINFO
            .lines()
            .filter(|l| !l.starts_with("MemAvailable"))
            .map(|l| format!("{l}\n"))
            .collect();
        let s = linux_inputs(&old, "", None, 1)
            .unwrap()
            .sample(0.0, 256, false);
        assert_eq!(s.available, (1_572_864 + 5_242_880) * 1024);
        assert!(linux_inputs("MemFree: 1 kB\n", "", None, 1).is_err());
        // The PSI level is the pressure, but not while there is plenty: over half the RAM here.
        let level = |meminfo: &str, swapouts: f64| {
            let i = linux_inputs(meminfo, "", None, 4).unwrap();
            i.sample(swapouts, 256, true).pressure
        };
        assert_eq!(level(MEMINFO, 0.0), Pressure::Normal);
        assert_eq!(level(MEMINFO, 5000.0), Pressure::Normal);
        let less = MEMINFO.replace("18874368", "8100000");
        assert_eq!(level(&less, 0.0), Pressure::Critical);
    }

    /// Linux in an 8 GiB container on a big host: `/proc/meminfo` shows the host; the cgroup's
    /// limit bounds available and physical (so the reserve too).
    #[test]
    fn linux_cgroup_limit_bounds_memory() {
        let cg = CgroupMem {
            limit: 8 * GIB,
            headroom: 3 * GIB,
        };
        let s = linux_inputs(MEMINFO, "", Some(cg), 1)
            .unwrap()
            .sample(0.0, 256, false);
        assert_eq!((s.available, s.physical), (3 * GIB, 8 * GIB));
        assert_eq!(reserve(s.physical), GIB);
        // A limit above what the host has changes nothing.
        let loose = CgroupMem {
            limit: 1024 * GIB,
            headroom: 1000 * GIB,
        };
        let s = linux_inputs(MEMINFO, "", Some(loose), 1)
            .unwrap()
            .sample(0.0, 256, false);
        assert_eq!(s.available, 18_874_368 * 1024);
        assert_eq!(s.physical, 32_768_000 * 1024);
    }

    /// The daemon's cgroups, found from `/proc/self/cgroup` and `/proc/self/mountinfo`: v2
    /// (a systemd service: its own cgroup up to the mount point), v2 in a container (its
    /// cgroup namespace shows `/`), v1's memory controller (a container without one: the
    /// mount's root is its own cgroup), and none.
    #[cfg(unix)]
    #[test]
    fn cgroup_levels_found() {
        let v2_mounts = "24 30 0:22 / /sys/fs/cgroup rw,nosuid shared:9 - cgroup2 cgroup2 \
                         rw,nsdelegate\n30 1 8:1 / / rw - ext4 /dev/sda1 rw\n";
        let dirs = |levels: Vec<CgroupLevel>| -> Vec<(String, bool)> {
            levels
                .into_iter()
                .map(|l| (l.dir.display().to_string(), l.v2))
                .collect()
        };
        assert_eq!(
            dirs(cgroup_levels("0::/system.slice/rf.service\n", v2_mounts)),
            [
                ("/sys/fs/cgroup/system.slice/rf.service".to_string(), true),
                ("/sys/fs/cgroup/system.slice".to_string(), true),
                ("/sys/fs/cgroup".to_string(), true),
            ]
        );
        assert_eq!(
            dirs(cgroup_levels("0::/\n", v2_mounts)),
            [("/sys/fs/cgroup".to_string(), true)]
        );
        let v1_mounts = "40 35 0:35 /docker/abc /sys/fs/cgroup/memory ro,nosuid - cgroup \
                         cgroup rw,memory\n41 35 0:36 /docker/abc /sys/fs/cgroup/cpu ro - \
                         cgroup cgroup rw,cpu,cpuacct\n";
        assert_eq!(
            dirs(cgroup_levels(
                "12:cpu,cpuacct:/docker/abc\n9:memory:/docker/abc\n0::/\n",
                v1_mounts
            )),
            [("/sys/fs/cgroup/memory".to_string(), false)]
        );
        // The mount table writes a space and a backslash (systemd's unit names) as octal.
        assert_eq!(
            dirs(cgroup_levels(
                "0::/system.slice/my\\x2dci.service/run\n",
                "24 30 0:22 /system.slice/my\\134x2dci.service /run/my\\040box/cgroup rw - \
                 cgroup2 cgroup2 rw\n"
            )),
            [
                ("/run/my box/cgroup/run".to_string(), true),
                ("/run/my box/cgroup".to_string(), true),
            ]
        );
        assert!(cgroup_levels("", "").is_empty());
        assert!(cgroup_levels("0::/x\n", "30 1 8:1 / / rw - ext4 /dev/sda1 rw\n").is_empty());
    }

    /// The tightest limit of the levels: limit − usage plus the page cache and slab the kernel
    /// reclaims (active cache too, most of it after a build), never more than is used; a level
    /// without a limit (`max`, or no file at the root) doesn't count; v1's files too.
    #[cfg(unix)]
    #[test]
    fn cgroup_mem_takes_the_tightest_limit() {
        let files: HashMap<&str, &str> = HashMap::from([
            ("/cg/a/b/memory.max", "max\n"),
            ("/cg/a/b/memory.current", "1000\n"),
            ("/cg/a/memory.max", "8589934592\n"),
            ("/cg/a/memory.current", "6442450944\n"),
            (
                "/cg/a/memory.stat",
                "anon 1\ninactive_file 536870912\nactive_file 3221225472\n\
                 slab_reclaimable 536870912\n",
            ),
            ("/cg/full/memory.max", "4294967296\n"),
            ("/cg/full/memory.current", "4294967296\n"),
            ("/cg/full/memory.stat", "active_file 5368709120\n"),
            ("/v1/memory.limit_in_bytes", "4294967296\n"),
            ("/v1/memory.usage_in_bytes", "1073741824\n"),
            (
                "/v1/memory.stat",
                "inactive_file 7\ntotal_inactive_file 268435456\nactive_file 9\n\
                 total_active_file 268435456\n",
            ),
        ]);
        let read = |p: &Path| files.get(p.to_str()?).map(|s| s.to_string());
        let level = |dir: &str, v2| CgroupLevel {
            dir: dir.into(),
            v2,
        };
        let v2 = [
            level("/cg/a/b", true),
            level("/cg/a", true),
            level("/cg", true),
        ];
        assert_eq!(
            cgroup_mem(&v2, &read),
            Some(CgroupMem {
                limit: 8 * GIB,
                headroom: 2 * GIB + 4 * GIB,
            })
        );
        assert_eq!(
            cgroup_mem(&[level("/cg/full", true)], &read).map(|c| c.headroom),
            Some(4 * GIB)
        );
        assert_eq!(cgroup_mem(&v2[..1], &read), None, "no limit");
        assert_eq!(
            cgroup_mem(&[level("/v1", false)], &read),
            Some(CgroupMem {
                limit: 4 * GIB,
                headroom: 3 * GIB + GIB / 2,
            })
        );
        assert_eq!(cgroup_mem(&[], &read), None);
    }

    /// In a container the host's stalls are not ours: its own pressure alone counts where its
    /// limit is below the RAM; and `memory.high` is a limit too.
    #[test]
    fn a_container_goes_by_its_own_limits_and_pressure() {
        let stalled = "full avg10=50.00 avg60=0.00 avg300=0.00 total=1\n";
        let calm = "full avg10=0.00 avg60=0.00 avg300=0.00 total=1\n";
        let level = |max: &'static str, own: Option<&'static str>| {
            let read = move |p: &Path| match p.to_str()?.replace('\\', "/").as_str() {
                "/proc/pressure/memory" => Some(stalled.to_string()),
                "/cg/memory.pressure" => own.map(str::to_string),
                "/cg/memory.max" => Some(max.to_string()),
                "/cg/memory.high" => Some("4294967296\n".to_string()),
                "/cg/memory.current" => Some("1073741824\n".to_string()),
                _ => None,
            };
            let levels = [CgroupLevel {
                dir: "/cg".into(),
                v2: true,
            }];
            let cg = cgroup_mem(&levels, &read);
            assert_eq!(cg.map(|c| (c.limit, c.headroom)), Some((4 * GIB, 3 * GIB)));
            linux_level(MEMINFO, cg, &levels, &read)
        };
        assert_eq!(level("8589934592\n", Some(calm)), 1);
        assert_eq!(level("max\n", Some(calm)), 1);
        assert_eq!(level("max\n", None), 4, "no figure of its own");
        // No limit below the RAM: the machine is the user's own.
        let read = |p: &Path| (p.starts_with("/proc")).then(|| stalled.to_string());
        assert_eq!(linux_level(MEMINFO, None, &[], &read), 4);
    }

    /// Nor are the host's swap-outs a container's; on a machine of the user's own, or where the
    /// container has no pressure figure, they count.
    #[test]
    fn a_containers_host_swapping_is_not_its_own() {
        let swapouts = |limit: u64, own: bool| {
            let read = move |p: &Path| match p.to_str()?.replace('\\', "/").as_str() {
                "/proc/vmstat" => Some("pswpout 77\n".to_string()),
                "/cg/memory.pressure" => own.then(String::new),
                _ => None,
            };
            let levels = [CgroupLevel {
                dir: "/cg".into(),
                v2: true,
            }];
            let headroom = GIB;
            let cg = Some(CgroupMem { limit, headroom });
            let vmstat = linux_vmstat(MEMINFO, cg, &levels, &read);
            linux_inputs(MEMINFO, &vmstat, cg, 1).unwrap().swapouts
        };
        assert_eq!(swapouts(8 * GIB, true), 0);
        assert_eq!(swapouts(8 * GIB, false), 77);
        assert_eq!(swapouts(1024 * GIB, true), 77);
    }

    /// A 64 GB Linux machine where programs that aren't compiles hold 23 GB, much of it idle, and
    /// compiles 22 GB; its files as `change` leaves them (`None`: not there), on 4 KiB pages.
    fn with_swap(change: &dyn Fn(&str) -> Option<Option<String>>) -> MemInputs {
        with_swap_in(&[], change)
    }

    /// [`with_swap`], the daemon in the cgroups `levels`.
    fn with_swap_in(
        levels: &[CgroupLevel],
        change: &dyn Fn(&str) -> Option<Option<String>>,
    ) -> MemInputs {
        let files = |p: &str| {
            let text = match p {
                "/proc/meminfo" => {
                    "MemTotal: 64000000 kB\nMemFree: 1000000 kB\nMemAvailable: 15000000 kB\n\
                     Inactive(anon): 17000000 kB\nAnonPages: 45000000 kB\n\
                     SwapTotal: 24000000 kB\nSwapFree: 24000000 kB\n"
                }
                "/proc/vmstat" => "pswpin 400\npswpout 800\n",
                "/proc/pressure/memory" => "some avg10=0.00 avg60=0.00\nfull avg10=0.00\n",
                "/proc/swaps" => {
                    "Filename\t\t\tType\t\tSize\t\tUsed\t\tPriority\n\
                     /dev/fast3 partition\t24000000\t0\t-2\n"
                }
                "/proc/sys/vm/swappiness" => "60\n",
                "/sys/dev/block/259:3/../queue/rotational" => "0\n",
                "/sys/dev/block/8:2/../queue/rotational" => "1\n",
                "/sys/dev/block/253:0/queue/rotational" => "0\n",
                _ => return None,
            };
            Some(text.to_string())
        };
        let read = |p: &Path| {
            let p = p.to_str()?.replace('\\', "/");
            change(&p).unwrap_or_else(|| files(&p))
        };
        let device = |p: &Path| match p.to_str()? {
            "/dev/fast3" => Some((259, 3)),
            "/dev/disk2" => Some((8, 2)),
            "/dev/zram0" => Some((253, 0)),
            _ => None,
        };
        linux_now(levels, 4096, &read, &device).unwrap()
    }

    /// `kB` of [`with_swap`]'s files that count beyond `MemAvailable`, its compiles' 22 GB known.
    fn idle_kb(change: &dyn Fn(&str) -> Option<Option<String>>) -> u64 {
        let idle = with_swap(change).idle;
        idle.map_or(0, |i| i.gives(22_000_000 * 1024, 0.0, 256)) / 1024
    }

    /// Swap on Linux: half of what the kernel found inactive counts as available, at most half
    /// of what isn't the compiles', and at most a third of what swap still takes, and that beyond 4 GiB. None
    /// without swap, on a spinning disk, where the kernel is told not to swap, or without PSI;
    /// half where swap is compressed memory.
    #[test]
    fn linux_idle_memory_counts_as_far_as_swap_takes_it() {
        let file = |name: &'static str, text: &'static str| {
            move |p: &str| (p == name).then(|| (!text.is_empty()).then(|| text.to_string()))
        };
        let i = with_swap(&|_| None);
        assert_eq!(i.free, 15_000_000 * 1024);
        assert_eq!((i.swapouts, i.swapins), (200, Some(100)), "in 16 KiB pages");
        assert_eq!(idle_kb(&|_| None), 8_000_000);
        let gives = |mb: u64| i.idle.unwrap().gives(mb * 1000 * 1024, 0.0, 256) / 1024;
        assert_eq!(gives(35_000), 5_000_000, "10 GB are others'");
        assert_eq!(gives(50_000), 0, "all of it compiles'");
        let swaps = |text| idle_kb(&file("/proc/swaps", text));
        assert_eq!(
            swaps("H\n/dev/fast3 partition 24000000 12000000 -2\n"),
            4_000_000
        );
        assert_eq!(
            swaps("H\n/dev/fast3 partition 4000000 0 -2\n"),
            0,
            "too little"
        );
        assert_eq!(swaps("H\n/dev/fast3 partition 24000000 24000000 -2\n"), 0);
        assert_eq!(
            swaps("H\n/swapfile file 48000000 0 -2\n"),
            8_500_000,
            "no such disk"
        );
        assert_eq!(swaps("H\n/dev/disk2 partition 24000000 0 -2\n"), 0, "spins");
        assert_eq!(swaps("H\n/dev/zram0 partition 24000000 0 100\n"), 4_000_000);
        // What the kernel uses before the spinning disk counts, what it uses after doesn't.
        let two = |fast: i32| {
            let text = format!(
                "H\n/dev/disk2 partition 24000000 0 0\n/dev/fast3 partition 18000000 0 {fast}\n"
            );
            idle_kb(&|p| (p == "/proc/swaps").then(|| Some(text.clone())))
        };
        assert_eq!((two(5), two(0), two(-2)), (6_000_000, 0, 0));
        assert_eq!(idle_kb(&file("/proc/swaps", "")), 0);
        assert_eq!(idle_kb(&file("/proc/sys/vm/swappiness", "0\n")), 0);
        assert_eq!(idle_kb(&file("/proc/pressure/memory", "")), 0);
        let zswap = file("/sys/module/zswap/parameters/enabled", "Y\n");
        assert_eq!(idle_kb(&zswap), 4_000_000);
        // Without swap: as the kernel says, nothing more.
        let none = with_swap(&|p| {
            let text = "MemTotal: 64000000 kB\nMemAvailable: 15000000 kB\nSwapTotal: 0 kB\n\
                        Inactive(anon): 17000000 kB\nAnonPages: 45000000 kB\n";
            (p == "/proc/meminfo").then(|| Some(text.to_string()))
        });
        assert_eq!((none.idle, none.free), (None, 15_000_000 * 1024));
    }

    /// A cgroup without a RAM limit may still have one on swap: idle memory counts as far as the
    /// tightest of the daemon's cgroups lets swap take more, not as far as the machine's swap does.
    #[test]
    fn linux_idle_memory_counts_within_the_cgroups_swap_limit() {
        let level = |dir: &str, v2| CgroupLevel {
            dir: dir.into(),
            v2,
        };
        let levels = [level("/cg/a", true), level("/cg", true)];
        let idle = |own: &'static str, above: &'static str, used: &'static str| {
            let i = with_swap_in(&levels, &|p| {
                let text = match p {
                    "/cg/a/memory.max" | "/cg/memory.max" => "max\n",
                    "/cg/a/memory.swap.max" => own,
                    "/cg/memory.swap.max" => above,
                    "/cg/a/memory.swap.current" | "/cg/memory.swap.current" => used,
                    _ => return None,
                };
                Some((!text.is_empty()).then(|| text.to_string()))
            });
            i.idle
                .map_or(0, |i| i.gives(22_000_000 * 1024, 0.0, 256) / 1024)
        };
        assert_eq!(idle("max\n", "max\n", "0\n"), 8_000_000);
        assert_eq!(idle("", "", ""), 8_000_000, "no such files");
        assert_eq!(idle("0\n", "max\n", "0\n"), 0);
        assert_eq!(idle("max\n", "0\n", "0\n"), 0, "an ancestor's");
        // 18 GB of the 24 GB free, 6 GB of them used: a third of 12 GB.
        assert_eq!(idle("18432000000\n", "max\n", "6144000000\n"), 4_000_000);
        assert_eq!(idle("6144000000\n", "max\n", "6144000000\n"), 0);
    }

    /// The more tasks stall on memory, or pages come back from swap, the less of it counts: no
    /// step on the way, and none left where admission stops.
    #[test]
    fn linux_idle_memory_fades_as_memory_is_missed() {
        let stalled = |tenths: u32| {
            let text = format!("some avg10={}.{}0 avg60=0.00\n", tenths / 10, tenths % 10);
            idle_kb(&|p| (p == "/proc/pressure/memory").then(|| Some(text.clone())))
        };
        let idle = with_swap(&|_| None).idle.unwrap();
        let back = |rate: u32| idle.gives(22_000_000 * 1024, f64::from(rate), 256) / 1024;
        assert_eq!((stalled(25), back(64)), (8_000_000, 8_000_000));
        assert_eq!((stalled(100), back(256), back(100_000)), (0, 0, 0));
        for t in 1..=100 {
            let (a, b) = (stalled(t - 1), stalled(t));
            assert!(b <= a && a - b <= 8_500_000 / 40, "{t}: {a}, {b}");
        }
        for r in 1..=256 {
            let (a, b) = (back(r - 1), back(r));
            assert!(b <= a && a - b <= 8_500_000 / 150, "{r}: {a}, {b}");
        }
    }

    /// Linux: idle memory going out to swap is no pressure, however fast; pages going out while
    /// others come back are, and then no idle memory counts.
    #[test]
    fn linux_swapouts_are_pressure_only_with_pages_coming_back() {
        let pages = Arc::new(Mutex::new((0u64, 0u64)));
        let ms = Arc::new(AtomicU64::new(0));
        let (p, m, base) = (pages.clone(), ms.clone(), Instant::now());
        let i = with_swap(&|_| None);
        let s = MemSampler::with(
            256,
            Box::new(move || {
                let (swapouts, back) = *p.lock().unwrap();
                Ok(MemInputs {
                    swapouts,
                    swapins: Some(back),
                    ..i
                })
            }),
            Box::new(move || base + Duration::from_millis(m.load(Ordering::SeqCst))),
        );
        s.set_compiles(22_000_000 * 1024);
        let all = (15_000_000 + 8_000_000) * 1024;
        let run = |from: u64, out: u64, back: u64| {
            let mut last = s.sample().unwrap();
            for t in from..from + 12 {
                ms.store(t * 1000, Ordering::SeqCst);
                let mut p = pages.lock().unwrap();
                *p = (p.0 + out, p.1 + back);
                drop(p);
                last = s.sample().unwrap();
            }
            (last.pressure, last.available)
        };
        assert_eq!(run(1, 100_000, 0), (Pressure::Normal, all));
        assert_eq!(
            run(20, 100_000, 60),
            (Pressure::Normal, all),
            "a few come back"
        );
        let (pressure, available) = run(40, 0, 1000);
        assert_eq!(
            pressure,
            Pressure::Normal,
            "only back: RAM has room for them"
        );
        assert_eq!(available, 15_000_000 * 1024);
        assert_eq!(run(60, 1000, 1000), (Pressure::Warn, 15_000_000 * 1024));
        let (pressure, available) = run(80, 0, 0);
        assert_eq!(pressure, Pressure::Normal);
        assert!(available < all, "what was missed is remembered");
        assert_eq!(run(200, 0, 0), (Pressure::Normal, all));
    }

    /// Windows without a page file: what is left to commit bounds what a compile can have, and
    /// no swap is in use. With one, the unused RAM counts.
    #[test]
    fn windows_memory_is_bounded_by_the_commit_limit() {
        let i = windows_inputs(32 * GIB, 14 * GIB, 32 * GIB, 3 * GIB);
        assert_eq!(i.sample(0.0, 256, false).available, 3 * GIB);
        assert_eq!((i.swap_total, i.swap_used), (0, 0));
        let i = windows_inputs(32 * GIB, 14 * GIB, 40 * GIB, 3 * GIB);
        assert_eq!(i.sample(0.0, 256, false).available, 14 * GIB);
        assert_eq!((i.swap_total, i.swap_used), (8 * GIB, 8 * GIB));
    }

    /// PSI: warn at 10% `some` over 10 s, critical at 10% `full`.
    #[test]
    fn psi_levels() {
        let psi = |some: f64, full: f64| {
            format!(
                "some avg10={some:.2} avg60=0.00 avg300=0.00 total=1\n\
                 full avg10={full:.2} avg60=0.00 avg300=0.00 total=1\n"
            )
        };
        assert_eq!(psi_level(&psi(0.0, 0.0)), 1);
        assert_eq!(psi_level(&psi(9.99, 0.0)), 1);
        assert_eq!(psi_level(&psi(12.5, 3.0)), 2);
        assert_eq!(psi_level(&psi(40.0, 10.0)), 4);
        assert_eq!(psi_level(""), 1);
        assert_eq!(
            pressure_of_level(psi_level(&psi(40.0, 10.0))),
            Pressure::Critical
        );
    }

    /// One odd peak among samples that agree does not count; a second one like it does, and so
    /// does the only high one of a few samples or one not far above the rest.
    #[test]
    fn one_outlier_is_not_predicted() {
        let of = |v: &[u64]| likely_peak(&v.iter().copied().collect());
        // The peaks of one crate's optimized build, in MiB.
        let mut seen = vec![
            6459, 4534, 16547, 5877, 6001, 4537, 6402, 4458, 6443, 4635, 5906, 6495, 5821, 4848,
        ];
        assert_eq!(of(&seen), Some(6495));
        seen.push(15000);
        assert_eq!(of(&seen), Some(16547));
        assert_eq!(of(&[]), None);
        assert_eq!(of(&[100, 100, 100, 900]), Some(900), "too few to tell");
        assert_eq!(of(&[100, 100, 100, 100, 200]), Some(200), "not over twice");
        assert_eq!(of(&[100, 100, 100, 100, 202]), Some(100));
    }

    #[test]
    fn rss_prediction_p95_and_defaults() {
        let td = tempfile::tempdir().unwrap();
        let h = RssHistory::open(&td.path().join("rss-history"));
        let c = UnitClass {
            krate: "x".into(),
            crate_types: vec!["lib".into()],
            profile: "opt=0,debug=2".into(),
            ..Default::default()
        };
        assert_eq!(h.predict(&c, true), 3 * GIB / 2);
        assert_eq!(h.predict(&c, false), GIB);
        // Out of order: the prediction does not depend on it.
        for i in (1..=20u64).rev() {
            h.record(&c, i * 100 * MIB);
        }
        assert_eq!(h.predict(&c, false), 1900 * MIB);
        assert_eq!(
            h.predict(&c, true),
            1900 * MIB,
            "history wins over the default"
        );
        // The window is 20: the oldest (2000 MiB) goes.
        h.record(&c, 50 * MIB);
        assert_eq!(h.samples()[0].1.len(), 20);
        assert_eq!(h.predict(&c, false), 1800 * MIB);
        // One sample: it is its own p95.
        let d = UnitClass {
            krate: "y".into(),
            ..c.clone()
        };
        h.record(&d, 7 * MIB);
        assert_eq!(h.predict(&d, true), 7 * MIB);
    }

    /// A class not compiled here yet is predicted by the same crate's others (a new version,
    /// other features, another profile), the largest; never by a crate of another type, nor a
    /// test harness by the crate itself.
    #[test]
    fn an_unseen_class_is_predicted_by_its_crate() {
        let td = tempfile::tempdir().unwrap();
        let h = RssHistory::open(&td.path().join("rss-history"));
        let class = |package: &str, ty: &str, profile: &str| UnitClass {
            krate: "serde_derive".into(),
            crate_types: vec![ty.into()],
            profile: profile.into(),
            package: package.into(),
        };
        let (debug, release) = ("opt=0,debug=2", "opt=3,debug=0");
        h.record(&class("serde_derive@1.0.1", "proc-macro", debug), 200 * MIB);
        h.record(
            &class("serde_derive@1.0.2 ab", "proc-macro", release),
            300 * MIB,
        );
        let new = class("serde_derive@1.0.3", "proc-macro", debug);
        assert_eq!(h.predict(&new, true), 300 * MIB);
        let lib = class("serde_derive@1.0.3", "lib", debug);
        assert_eq!(h.predict(&lib, false), DEFAULT_OTHER);
        let test = class("serde_derive@1.0.3 test", "proc-macro", debug);
        assert_eq!(h.predict(&test, true), DEFAULT_LINKING);
        h.record(&new, 150 * MIB);
        assert_eq!(h.predict(&new, true), 150 * MIB, "its own history wins");
    }

    /// The history keeps at most `MAX_CLASSES` classes, the ones recorded most
    /// recently, also across a save and reopen.
    #[test]
    fn rss_history_bounded_to_recent_classes() {
        let td = tempfile::tempdir().unwrap();
        let path = td.path().join("rss-history");
        let h = RssHistory::open(&path);
        let class = |i: usize| UnitClass {
            krate: format!("c{i}"),
            crate_types: vec!["lib".into()],
            profile: "opt=0,debug=2".into(),
            ..Default::default()
        };
        for i in 0..MAX_CLASSES {
            h.record(&class(i), MIB);
        }
        // Class 0 is recorded again: now the most recent, it outlives class 1.
        h.record(&class(0), 2 * MIB);
        for i in MAX_CLASSES..MAX_CLASSES + 10 {
            h.record(&class(i), MIB);
        }
        let kept = |h: &RssHistory| -> std::collections::HashSet<String> {
            h.samples().into_iter().map(|(c, _)| c.krate).collect()
        };
        let k = kept(&h);
        assert_eq!(k.len(), MAX_CLASSES);
        assert!(k.contains("c0"), "recorded recently");
        assert!(
            !k.contains("c1") && !k.contains("c10"),
            "the least recent go"
        );
        assert!(k.contains(&format!("c{}", MAX_CLASSES + 9)));
        h.save();
        let again = RssHistory::open(&path);
        assert_eq!(kept(&again), k, "the same classes after a reopen");
        // Recency survives the reopen: the next new class evicts c11, not c0.
        again.record(&class(MAX_CLASSES + 10), MIB);
        let k = kept(&again);
        assert!(k.contains("c0") && !k.contains("c11"), "{}", k.len());
        assert_eq!(k.len(), MAX_CLASSES);
    }

    #[test]
    fn rss_history_saved_and_reopened() {
        let td = tempfile::tempdir().unwrap();
        let path = td.path().join("rss-history");
        let h = RssHistory::open(&path);
        h.save();
        assert!(!path.exists(), "nothing to save");
        let c = UnitClass {
            krate: "x".into(),
            crate_types: vec!["bin".into()],
            profile: "opt=3,debug=0".into(),
            ..Default::default()
        };
        h.record(&c, 42 * MIB);
        h.save();
        let again = RssHistory::open(&path);
        assert_eq!(again.samples(), vec![(c.clone(), vec![42 * MIB])]);
        // Garbage reads as empty.
        std::fs::write(&path, b"\xff\xff\xff").unwrap();
        assert!(RssHistory::open(&path).samples().is_empty());
    }

    /// A unit's class is its crate name, types and profile, and its package: name and version,
    /// its features (in any order), and whether it is a test harness.
    #[test]
    fn class_of_args() {
        let parse = |extra: &[&str]| {
            let argv: Vec<std::ffi::OsString> = [
                "--crate-name",
                "foo",
                "--crate-type",
                "lib",
                "-C",
                "opt-level=3",
                "-C",
                "debuginfo=2",
                "--emit=link",
                "src/lib.rs",
            ]
            .iter()
            .chain(extra)
            .map(Into::into)
            .collect();
            let crate::args::Parsed::Args(a) = crate::args::parse(&argv, Path::new("/w")) else {
                panic!("unparsed");
            };
            a
        };
        let env = |v: &str| {
            vec![
                ("CARGO_PKG_NAME".to_string(), "foo".to_string()),
                ("CARGO_PKG_VERSION".to_string(), v.to_string()),
            ]
        };
        assert_eq!(
            UnitClass::of(&parse(&[]), &env("1.2.0")),
            UnitClass {
                krate: "foo".into(),
                crate_types: vec!["lib".into()],
                profile: "opt=3,debug=2".into(),
                package: "foo@1.2.0".into(),
            }
        );
        let other_version = UnitClass::of(&parse(&[]), &env("0.9.1"));
        assert_ne!(other_version, UnitClass::of(&parse(&[]), &env("1.2.0")));
        let ab = ["--cfg", "feature=\"a\"", "--cfg", "feature=\"b\""];
        let ba = ["--cfg", "feature=\"b\"", "--cfg", "feature=\"a\""];
        let with_ab = UnitClass::of(&parse(&ab), &env("1.2.0"));
        assert_eq!(with_ab, UnitClass::of(&parse(&ba), &env("1.2.0")));
        assert_ne!(with_ab, UnitClass::of(&parse(&ab[..2]), &env("1.2.0")));
        assert!(with_ab.package.starts_with("foo@1.2.0 "), "{with_ab:?}");
        // `cargo check`'s: no code, a class apart from the build's.
        let emits = |emit: &str| {
            let argv = ["--crate-name", "foo", "--crate-type", "lib", emit, "l.rs"];
            let argv: Vec<std::ffi::OsString> = argv.iter().map(Into::into).collect();
            let crate::args::Parsed::Args(a) = crate::args::parse(&argv, Path::new("/w")) else {
                panic!("unparsed");
            };
            UnitClass::of(&a, &env("1.2.0")).profile
        };
        assert_eq!(emits("--emit=dep-info,metadata"), "opt=0,debug=0,check");
        assert_eq!(emits("--emit=dep-info,metadata,link"), "opt=0,debug=0");
        let test = UnitClass::of(&parse(&["--test"]), &env("1.2.0"));
        assert!(test.package.ends_with(" test"), "{test:?}");
    }

    #[test]
    fn test_mem_parsed() {
        assert_eq!(
            parse_test_mem("6442450944,68719476736,normal"),
            Some(MemSample {
                available: 6 * GIB,
                physical: 64 * GIB,
                pressure: Pressure::Normal,
            })
        );
        assert_eq!(
            parse_test_mem("1,2,4").unwrap().pressure,
            Pressure::Critical
        );
        assert_eq!(parse_test_mem("1,2,warn").unwrap().pressure, Pressure::Warn);
        assert_eq!(parse_test_mem("1,2"), None);
        assert_eq!(parse_test_mem("x,2,1"), None);
    }

    /// A live sample of a 64 GiB laptop with 16 KiB pages, under load: free + inactive said
    /// 18 GiB available; only file-backed inactive counts.
    pub(crate) fn laptop_64gib_sample() -> MemInputs {
        MemInputs {
            page: 16384,
            free: 81_549,
            inactive: 1_093_866,
            file_backed: 320_588,
            purgeable: 2_782,
            compressor: 1_308_278,
            uncompressed_pct: 59,
            physical: 64 * GIB,
            level: 1,
            swap_total: 10 * GIB,
            swap_used: 9_100 * MIB,
            swapouts: 5_000_000,
            swapins: None,
            idle: None,
        }
    }

    /// A live sample of a 64 GiB machine full of idle programs, 5 to 9 of its 18 slots in use:
    /// nothing ever swapped out, the kernel at normal.
    pub(crate) fn idle_programs_64gib_sample() -> MemInputs {
        MemInputs {
            page: 16384,
            free: 44_000,
            inactive: 1_440_000,
            file_backed: 785_000,
            purgeable: 5_000,
            compressor: 833_000,
            uncompressed_pct: 71,
            physical: 64 * GIB,
            level: 1,
            swap_total: 0,
            swap_used: 0,
            swapouts: 0,
            swapins: None,
            idle: None,
        }
    }

    /// Half the idle programs' memory counts as available while there is plenty; less and less
    /// of it as the compressor fills RAM, none once the kernel reports pressure.
    #[test]
    fn idle_memory_counts_while_there_is_plenty() {
        let i = idle_programs_64gib_sample();
        let strict = 44_000 + 785_000 + 5_000;
        let idle = (1_440_000 - 785_000) / 2;
        let at = |i: MemInputs| i.sample(0.0, 256, false).available / 16384;
        assert_eq!(at(i), strict + idle);
        assert_eq!(i.sample(0.0, 256, true).available / 16384, strict);
        let mut last = u64::MAX;
        for pct in (40..=80).rev() {
            let now = at(MemInputs {
                uncompressed_pct: pct,
                ..i
            });
            assert!(now <= last, "more at {pct}%");
            assert!(last == u64::MAX || last - now <= idle / 15 + 1, "{pct}%");
            last = now;
        }
        assert_eq!(last, strict, "none left at 40%");
        for level in [2, 4] {
            assert_eq!(at(MemInputs { level, ..i }), strict, "level {level}");
        }
        // What is in swap already is in no RAM: it takes nothing off.
        let swap_used = 21 * GIB;
        assert_eq!(at(MemInputs { swap_used, ..i }), strict + idle);
    }

    /// A page swapped out takes the idle memory off for a minute, and no reading in that
    /// minute puts it back.
    #[test]
    fn idle_memory_is_withheld_after_a_swapout() {
        let i = idle_programs_64gib_sample();
        let (s, count, ms) = sampler(i, 256);
        let plenty = i.sample(0.0, 256, false).available;
        let strict = i.sample(0.0, 256, true).available;
        let at = |t: u64, add: u64| {
            ms.store(t * 1000, Ordering::SeqCst);
            count.fetch_add(add, Ordering::SeqCst);
            s.sample().unwrap().available
        };
        assert_eq!(at(0, 0), plenty);
        assert_eq!(at(1, 1), strict);
        for t in 2..=60 {
            assert_eq!(at(t, 0), strict, "at {t} s");
        }
        assert_eq!(at(61, 0), plenty);
    }

    #[test]
    fn available_excludes_anonymous_inactive_and_compressor() {
        let i = laptop_64gib_sample();
        let s = i.sample(0.0, 256, true);
        assert_eq!(s.available, (81_549 + 320_588 + 2_782) * 16384);
        // File-backed pages beyond the inactive ones are active: never more than inactive.
        let all_file = MemInputs {
            file_backed: 5_000_000,
            ..i
        };
        assert_eq!(
            all_file.sample(0.0, 256, true).available,
            (81_549 + 1_093_866 + 2_782) * 16384
        );
        // Swapping never lowers the kernel's level.
        let level = |level| MemInputs { level, ..i }.sample(1e9, 256, false).pressure;
        assert_eq!(level(2), Pressure::Warn);
        assert_eq!(level(4), Pressure::Critical);
    }

    /// macOS's `warn` alone is no pressure (much of RAM is compressed; how much is available
    /// decides), while Linux's is, and `critical` always.
    #[test]
    fn a_macs_warn_without_swapping_leaves_it_to_what_is_available() {
        let mac = idle_programs_64gib_sample();
        let linux = MemInputs {
            uncompressed_pct: 0,
            ..mac
        };
        let quiet = |i: MemInputs, level| MemInputs { level, ..i }.sample(0.0, 256, false);
        assert_eq!(quiet(mac, 2).pressure, Pressure::Normal);
        assert!(quiet(mac, 2).available < quiet(mac, 1).available);
        assert_eq!(quiet(linux, 2).pressure, Pressure::Warn);
        assert_eq!(quiet(mac, 4).pressure, Pressure::Critical);
    }

    /// A sampler over injected readings: (sampler, swap-outs so far, seconds elapsed).
    fn sampler(i: MemInputs, warn: u64) -> (MemSampler, Arc<AtomicU64>, Arc<AtomicU64>) {
        let count = Arc::new(AtomicU64::new(i.swapouts));
        let ms = Arc::new(AtomicU64::new(0));
        let (c, m) = (count.clone(), ms.clone());
        let base = Instant::now();
        let s = MemSampler::with(
            warn,
            Box::new(move || {
                Ok(MemInputs {
                    swapouts: c.load(Ordering::SeqCst),
                    ..i
                })
            }),
            Box::new(move || base + Duration::from_millis(m.load(Ordering::SeqCst))),
        );
        (s, count, ms)
    }

    /// Swap 89% full, nothing being swapped out: normal (macOS keeps swap
    /// occupied long after pressure ends).
    #[test]
    fn high_swap_occupancy_without_swapouts_is_normal() {
        let (s, _, ms) = sampler(laptop_64gib_sample(), 256);
        for t in 0..=30 {
            ms.store(t * 1000, Ordering::SeqCst);
            assert_eq!(s.sample().unwrap().pressure, Pressure::Normal, "at {t} s");
        }
    }

    /// More than 256 swap-outs per second over the last 10 s is pressure
    /// (`Warn`), configurably; it ends once the window has no more of them.
    #[test]
    fn swapout_rate_above_threshold_warns() {
        let (s, count, ms) = sampler(laptop_64gib_sample(), 256);
        let at = |secs: u64, per_s: u64| {
            ms.store(secs * 1000, Ordering::SeqCst);
            count.fetch_add(per_s, Ordering::SeqCst);
            s.sample().unwrap().pressure
        };
        assert_eq!(at(0, 0), Pressure::Normal, "one reading: no rate yet");
        for t in 1..=10 {
            assert_eq!(at(t, 200), Pressure::Normal, "200/s at {t} s");
        }
        for t in 11..=12 {
            assert_eq!(at(t, 2000), Pressure::Warn, "a burst at {t} s");
        }
        // The burst leaves the 10 s window.
        let mut t = 13;
        while at(t, 0) == Pressure::Warn {
            t += 1;
            assert!(t < 30, "the burst never left the window");
        }
        assert!(t <= 23, "pressure ended at {t} s");
        // Configurable: 100/s is pressure at a threshold of 50.
        s.set_warn(50);
        for t in 30..=41 {
            at(t, 100);
        }
        assert_eq!(at(42, 100), Pressure::Warn);
        // Readings closer than 1 s keep the last rate (no noise from tiny intervals).
        s.set_warn(1000);
        ms.store(42_100, Ordering::SeqCst);
        count.fetch_add(500_000, Ordering::SeqCst);
        assert_eq!(
            s.sample().unwrap().pressure,
            Pressure::Normal,
            "rate kept at 100/s"
        );
    }

    /// After a quiet spell, the first rate spans it; then the window again, but only once its
    /// readings span 3 s: one ~1 s step, say one compressor segment going to
    /// swap, is never pressure.
    #[test]
    fn swapout_rate_after_a_quiet_spell() {
        let (s, count, ms) = sampler(laptop_64gib_sample(), 256);
        let at = |ms_now: u64, add: u64| {
            ms.store(ms_now, Ordering::SeqCst);
            count.fetch_add(add, Ordering::SeqCst);
            s.sample().unwrap().pressure
        };
        assert_eq!(at(0, 0), Pressure::Normal);
        assert_eq!(at(300_000, 3000), Pressure::Normal, "10/s over 300 s");
        assert_eq!(
            at(301_000, 3000),
            Pressure::Normal,
            "3000 in 1 s: too short to judge"
        );
        assert_eq!(at(302_000, 0), Pressure::Normal, "2 s: still too short");
        assert_eq!(at(303_000, 3000), Pressure::Warn, "3000/s over 3 s");
        // 600 pages in a single step, then nothing: a 1 s step would read 600/s (above 256),
        // the 3 s span reads 200/s. Never pressure.
        let (s2, count2, ms2) = sampler(laptop_64gib_sample(), 256);
        ms2.store(0, Ordering::SeqCst);
        s2.sample().unwrap();
        ms2.store(600_000, Ordering::SeqCst);
        s2.sample().unwrap();
        for (t, add) in [(601_000, 600), (602_000, 0), (603_000, 0), (604_000, 0)] {
            ms2.store(t, Ordering::SeqCst);
            count2.fetch_add(add, Ordering::SeqCst);
            assert_eq!(s2.sample().unwrap().pressure, Pressure::Normal, "at {t} ms");
        }
    }

    /// The real machine's verdict over a full window: two readings 10 s apart (`--ignored
    /// --nocapture`, for the report; it waits 10 s).
    #[test]
    #[ignore]
    fn live_verdict_over_ten_seconds() {
        let s = MemSampler::new(256);
        let first = inputs().unwrap();
        s.sample().unwrap();
        std::thread::sleep(SWAPOUT_WINDOW);
        let i = inputs().unwrap();
        let v = s.sample().unwrap();
        let rate = i.swapouts.saturating_sub(first.swapouts) as f64 / SWAPOUT_WINDOW.as_secs_f64();
        eprintln!("memory inputs: {i:?}");
        eprintln!(
            "available {} = (free {} + min(inactive {}, file-backed {}) + purgeable {}) × {}; \
             reserve {}; swap {} of {} (status only); swap-outs {} → {} over 10 s = {rate:.1} \
             pages/s (warn above 256); kernel level {}; verdict {:?}",
            human(v.available),
            i.free,
            i.inactive,
            i.file_backed,
            i.purgeable,
            i.page,
            human(reserve(v.physical)),
            human(i.swap_used),
            human(i.swap_total),
            first.swapouts,
            i.swapouts,
            i.level,
            v.pressure
        );
    }

    /// The real machine: plausible numbers (no assertion on how much is free). Prints every
    /// input (`--nocapture`), for the report.
    #[test]
    fn sample_reads_this_machine() {
        let i = inputs().unwrap();
        // Else idle memory going out would hold compiles back.
        #[cfg(target_os = "macos")]
        assert!(i.swapins.is_some());
        let s = i.sample(0.0, 256, false);
        eprintln!("memory inputs: {i:?}");
        eprintln!(
            "available {} = (free {} + min(inactive {}, file-backed {}) + purgeable {}) × {}; \
             compressor {} (not counted); swap {} of {} (shown only); swap-outs so far {}; \
             level {}; physical {}; reserve {}; pressure by the kernel {:?}",
            human(s.available),
            i.free,
            i.inactive,
            i.file_backed,
            i.purgeable,
            i.page,
            human(i.compressor * i.page),
            human(i.swap_used),
            human(i.swap_total),
            i.swapouts,
            i.level,
            human(s.physical),
            human(reserve(s.physical)),
            s.pressure
        );
        assert!(s.physical >= GIB, "{s:?}");
        assert!(s.available <= s.physical, "{s:?}");
        assert!(i.page > 0, "{i:?}");
    }
}
