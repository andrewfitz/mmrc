//! How busy the machine's GPU is, in percent: macOS from the accelerators' performance statistics
//! (IOKit), Linux from the kernel (`gpu_busy_percent`, AMD) and NVIDIA's management library
//! (`libnvidia-ml.so.1`, loaded if it is there), Windows from its `GPU Engine` counters. The mean
//! of the machine's GPUs (Windows: the busiest one). `None` where there is none, or it can't
//! say.
//!
//! A thread of its own asks once per [`EVERY`] while someone wants to know: a driver that hangs
//! holds up no summary.

use std::collections::VecDeque;
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

/// How often the GPU is asked.
const EVERY: Duration = Duration::from_secs(1);
/// What is told is the mean of this many of the last answers: one of them alone jumps.
const MEAN_OF: usize = 3;
/// Not asked for this long, the thread stops asking.
const WANTED_FOR: Duration = Duration::from_secs(10);
/// An answer older than this is not told.
const FRESH: Duration = Duration::from_secs(5);
/// This many looks in a row without an answer: this machine has nothing to ask.
const GIVE_UP: u32 = 3;

#[derive(Default)]
struct Book {
    started: bool,
    wanted: Option<Instant>,
    last: VecDeque<u8>,
    at: Option<Instant>,
}

fn book() -> MutexGuard<'static, Book> {
    static BOOK: OnceLock<Mutex<Book>> = OnceLock::new();
    (BOOK.get_or_init(Mutex::default).lock()).unwrap_or_else(|p| p.into_inner())
}

/// How busy the GPU was over the last seconds, % (`None`: not known, or not yet: the first ask
/// starts the measuring).
pub fn busy() -> Option<u8> {
    let mut b = book();
    b.wanted = Some(Instant::now());
    if !b.started {
        b.started = true;
        let spawned = std::thread::Builder::new()
            .name("mmrc-gpu".into())
            .stack_size(256 * 1024)
            .spawn(run);
        if let Err(e) = spawned {
            tracing::debug!("the GPU's use is not measured: {e}");
        }
    }
    if b.at.is_none_or(|t| t.elapsed() > FRESH) {
        return None;
    }
    mean(&b.last)
}

fn mean(v: &VecDeque<u8>) -> Option<u8> {
    let sum: usize = v.iter().map(|&p| usize::from(p)).sum();
    (sum + v.len() / 2)
        .checked_div(v.len())
        .and_then(|p| u8::try_from(p).ok())
}

fn run() {
    let mut source = sys::Source::open();
    let (mut answered, mut silent) = (false, 0);
    loop {
        if book().wanted.is_some_and(|t| t.elapsed() < WANTED_FOR) {
            let p = source.as_mut().and_then(sys::Source::busy);
            match p {
                Some(p) => {
                    (answered, silent) = (true, 0);
                    let mut b = book();
                    // After a pause the old answers say nothing of now.
                    if b.at.is_none_or(|t| t.elapsed() > FRESH) {
                        b.last.clear();
                    }
                    if b.last.len() >= MEAN_OF {
                        b.last.pop_front();
                    }
                    b.last.push_back(p.min(100));
                    b.at = Some(Instant::now());
                }
                None if !answered => {
                    silent += 1;
                    if silent >= GIVE_UP {
                        return;
                    }
                }
                None => {}
            }
        }
        std::thread::sleep(EVERY);
    }
}

/// The mean of `v`, `None` if there is none.
#[cfg(any(target_os = "macos", target_os = "linux", test))]
fn mean_of(v: &[u32]) -> Option<u8> {
    let n = u32::try_from(v.len()).ok()?;
    (v.iter().map(|p| (*p).min(100)).sum::<u32>() + n / 2)
        .checked_div(n)
        .and_then(|p| u8::try_from(p).ok())
}

/// The busiest GPU of Windows's `GPU Engine` counters, as Task Manager shows it: each engine's
/// use summed over the processes on it, the busiest engine of each GPU. The names are
/// `pid_812_luid_0x00000000_0x0000D2F1_phys_0_eng_3_engtype_Compute`.
#[cfg(any(windows, test))]
fn busiest(engines: &[(String, f64)]) -> Option<u8> {
    let mut by_engine = std::collections::HashMap::<&str, f64>::new();
    for (name, p) in engines {
        // The engine of one GPU: all but the process.
        let engine = name.find("luid_").map_or(name.as_str(), |i| &name[i..]);
        *by_engine.entry(engine).or_default() += p.max(0.0);
    }
    by_engine
        .into_values()
        .max_by(f64::total_cmp)
        .map(|p| p.min(100.0).round() as u8)
}

#[cfg(target_os = "macos")]
mod sys {
    use std::ffi::{c_char, c_void};

    type IoObject = u32;
    type CfRef = *const c_void;

    #[link(name = "IOKit", kind = "framework")]
    unsafe extern "C" {
        fn IOServiceMatching(name: *const c_char) -> *mut c_void;
        fn IOServiceGetMatchingServices(port: u32, matching: *mut c_void, it: *mut IoObject)
        -> i32;
        fn IOIteratorNext(it: IoObject) -> IoObject;
        fn IOObjectRelease(o: IoObject) -> i32;
        fn IORegistryEntryCreateCFProperty(
            o: IoObject,
            key: CfRef,
            alloc: CfRef,
            opt: u32,
        ) -> CfRef;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFStringCreateWithCString(alloc: CfRef, s: *const c_char, enc: u32) -> CfRef;
        fn CFGetTypeID(cf: CfRef) -> usize;
        fn CFDictionaryGetTypeID() -> usize;
        fn CFDictionaryGetValue(d: CfRef, key: CfRef) -> CfRef;
        fn CFNumberGetTypeID() -> usize;
        fn CFNumberGetValue(n: CfRef, kind: isize, out: *mut c_void) -> u8;
        fn CFRelease(cf: CfRef);
    }

    const UTF8: u32 = 0x0800_0100;
    /// `kCFNumberSInt64Type`.
    const SINT64: isize = 4;

    /// The keys looked up, made once.
    pub struct Source {
        statistics: CfRef,
        utilization: CfRef,
    }

    impl Source {
        pub fn open() -> Option<Source> {
            // SAFETY: two strings made from constants, kept as long as the source is.
            let (statistics, utilization) = unsafe {
                let s = |t: &std::ffi::CStr| {
                    CFStringCreateWithCString(std::ptr::null(), t.as_ptr(), UTF8)
                };
                (s(c"PerformanceStatistics"), s(c"Device Utilization %"))
            };
            let source = Source {
                statistics,
                utilization,
            };
            (!statistics.is_null() && !utilization.is_null()).then_some(source)
        }

        pub fn busy(&mut self) -> Option<u8> {
            let mut all = Vec::new();
            // SAFETY: IOKit and CoreFoundation calls on objects made and released here; the
            // matching dictionary is consumed by IOServiceGetMatchingServices; what
            // CFDictionaryGetValue returns lives as long as its dictionary, and both are checked
            // for their type before use.
            unsafe {
                let matching = IOServiceMatching(c"IOAccelerator".as_ptr());
                if matching.is_null() {
                    return None;
                }
                let mut it: IoObject = 0;
                if IOServiceGetMatchingServices(0, matching, &mut it) != 0 {
                    return None;
                }
                loop {
                    let gpu = IOIteratorNext(it);
                    if gpu == 0 {
                        break;
                    }
                    let d =
                        IORegistryEntryCreateCFProperty(gpu, self.statistics, std::ptr::null(), 0);
                    if !d.is_null() {
                        if CFGetTypeID(d) == CFDictionaryGetTypeID() {
                            let n = CFDictionaryGetValue(d, self.utilization);
                            let mut p = 0i64;
                            if !n.is_null()
                                && CFGetTypeID(n) == CFNumberGetTypeID()
                                && CFNumberGetValue(n, SINT64, (&raw mut p).cast()) != 0
                            {
                                all.push(u32::try_from(p.max(0)).unwrap_or(100));
                            }
                        }
                        CFRelease(d);
                    }
                    IOObjectRelease(gpu);
                }
                IOObjectRelease(it);
            }
            super::mean_of(&all)
        }
    }

    impl Drop for Source {
        fn drop(&mut self) {
            for s in [self.statistics, self.utilization] {
                if !s.is_null() {
                    // SAFETY: made in `open`, released once.
                    unsafe { CFRelease(s) };
                }
            }
        }
    }
}

#[cfg(target_os = "linux")]
mod sys {
    use std::ffi::{CStr, c_void};
    use std::path::PathBuf;

    /// `nvmlDevice_t`.
    type Device = *mut c_void;
    /// `nvmlUtilization_t`.
    #[repr(C)]
    #[derive(Default)]
    struct Use {
        gpu: u32,
        memory: u32,
    }

    struct Nvidia {
        devices: Vec<Device>,
        rates: unsafe extern "C" fn(Device, *mut Use) -> i32,
    }

    pub struct Source {
        files: Vec<PathBuf>,
        nvidia: Option<Nvidia>,
    }

    impl Source {
        pub fn open() -> Option<Source> {
            let mut files: Vec<PathBuf> = std::fs::read_dir("/sys/class/drm")
                .into_iter()
                .flatten()
                .flatten()
                // `card0`, not its outputs (`card0-DP-1`).
                .filter(|e| {
                    (e.file_name().to_str())
                        .and_then(|n| n.strip_prefix("card"))
                        .is_some_and(|n| n.parse::<u32>().is_ok())
                })
                .map(|e| e.path().join("device/gpu_busy_percent"))
                .filter(|p| p.is_file())
                .collect();
            files.sort();
            let s = Source {
                files,
                nvidia: nvidia(),
            };
            (!s.files.is_empty() || s.nvidia.is_some()).then_some(s)
        }

        pub fn busy(&mut self) -> Option<u8> {
            let mut all: Vec<u32> = (self.files.iter())
                .filter_map(|p| std::fs::read_to_string(p).ok()?.trim().parse().ok())
                .collect();
            if let Some(n) = &self.nvidia {
                for &d in &n.devices {
                    let mut u = Use::default();
                    // SAFETY: a device NVML gave, and room for what it writes.
                    if unsafe { (n.rates)(d, &mut u) } == 0 {
                        all.push(u.gpu);
                    }
                }
            }
            super::mean_of(&all)
        }
    }

    /// NVIDIA's GPUs, if its library is there and starts. It stays loaded.
    fn nvidia() -> Option<Nvidia> {
        // SAFETY: the library NVIDIA's driver installs, loaded by its fixed name; each function
        // has the signature it is called by (nvml.h), and is told room for what it writes.
        unsafe {
            let lib = libc::dlopen(
                c"libnvidia-ml.so.1".as_ptr(),
                libc::RTLD_LAZY | libc::RTLD_LOCAL,
            );
            if lib.is_null() {
                return None;
            }
            let sym = |name: &CStr| {
                let p = libc::dlsym(lib, name.as_ptr());
                (!p.is_null()).then_some(p)
            };
            type Init = unsafe extern "C" fn() -> i32;
            type Count = unsafe extern "C" fn(*mut u32) -> i32;
            type Handle = unsafe extern "C" fn(u32, *mut Device) -> i32;
            type Rates = unsafe extern "C" fn(Device, *mut Use) -> i32;
            let init = std::mem::transmute::<*mut c_void, Init>(sym(c"nvmlInit_v2")?);
            let count = std::mem::transmute::<*mut c_void, Count>(sym(c"nvmlDeviceGetCount_v2")?);
            let handle =
                std::mem::transmute::<*mut c_void, Handle>(sym(c"nvmlDeviceGetHandleByIndex_v2")?);
            let rates =
                std::mem::transmute::<*mut c_void, Rates>(sym(c"nvmlDeviceGetUtilizationRates")?);
            if init() != 0 {
                return None;
            }
            let mut n = 0;
            if count(&mut n) != 0 {
                return None;
            }
            let devices: Vec<Device> = (0..n)
                .filter_map(|i| {
                    let mut d: Device = std::ptr::null_mut();
                    (handle(i, &mut d) == 0).then_some(d)
                })
                .collect();
            (!devices.is_empty()).then_some(Nvidia { devices, rates })
        }
    }
}

#[cfg(windows)]
mod sys {
    use windows_sys::Win32::System::Performance::{
        PDH_FMT_COUNTERVALUE_ITEM_W, PDH_FMT_DOUBLE, PDH_HCOUNTER, PDH_HQUERY, PDH_MORE_DATA,
        PdhAddEnglishCounterW, PdhCloseQuery, PdhCollectQueryData, PdhGetFormattedCounterArrayW,
        PdhOpenQueryW,
    };

    pub struct Source {
        query: PDH_HQUERY,
        counter: PDH_HCOUNTER,
    }

    impl Source {
        pub fn open() -> Option<Source> {
            let mut s = Source {
                query: std::ptr::null_mut(),
                counter: std::ptr::null_mut(),
            };
            let path: Vec<u16> = "\\GPU Engine(*)\\Utilization Percentage\0"
                .encode_utf16()
                .collect();
            // SAFETY: a query opened here and closed on drop, a counter of it, and a
            // NUL-terminated path.
            unsafe {
                if PdhOpenQueryW(std::ptr::null(), 0, &mut s.query) != 0 {
                    return None;
                }
                if PdhAddEnglishCounterW(s.query, path.as_ptr(), 0, &mut s.counter) != 0 {
                    return None;
                }
                // A rate: the first reading is what the next is compared with.
                PdhCollectQueryData(s.query);
            }
            Some(s)
        }

        pub fn busy(&mut self) -> Option<u8> {
            // SAFETY: `self`'s own query and counter; the buffer holds the bytes PDH asked for,
            // aligned for its items, whose names point into it.
            unsafe {
                if PdhCollectQueryData(self.query) != 0 {
                    return None;
                }
                let (mut bytes, mut n) = (0u32, 0u32);
                let more = PdhGetFormattedCounterArrayW(
                    self.counter,
                    PDH_FMT_DOUBLE,
                    &mut bytes,
                    &mut n,
                    std::ptr::null_mut(),
                );
                if more != PDH_MORE_DATA || bytes == 0 {
                    return None;
                }
                let mut buf = vec![0u64; (bytes as usize).div_ceil(8)];
                let items = buf.as_mut_ptr().cast::<PDH_FMT_COUNTERVALUE_ITEM_W>();
                if PdhGetFormattedCounterArrayW(
                    self.counter,
                    PDH_FMT_DOUBLE,
                    &mut bytes,
                    &mut n,
                    items,
                ) != 0
                {
                    return None;
                }
                let engines: Vec<(String, f64)> = std::slice::from_raw_parts(items, n as usize)
                    .iter()
                    .filter(|i| i.FmtValue.CStatus == 0 && !i.szName.is_null())
                    .map(|i| {
                        let len = (0..).take_while(|&k| *i.szName.add(k) != 0).count();
                        let name =
                            String::from_utf16_lossy(std::slice::from_raw_parts(i.szName, len));
                        (name, i.FmtValue.Anonymous.doubleValue)
                    })
                    .collect();
                super::busiest(&engines)
            }
        }
    }

    impl Drop for Source {
        fn drop(&mut self) {
            if !self.query.is_null() {
                // SAFETY: opened in `open`, closed once.
                unsafe { PdhCloseQuery(self.query) };
            }
        }
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
mod sys {
    pub struct Source;

    impl Source {
        pub fn open() -> Option<Source> {
            None
        }

        pub fn busy(&mut self) -> Option<u8> {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn means_round_and_need_an_answer() {
        assert_eq!(mean(&VecDeque::new()), None);
        assert_eq!(mean(&VecDeque::from([80, 20, 21])), Some(40));
        assert_eq!(mean_of(&[]), None);
        assert_eq!(mean_of(&[100, 0]), Some(50));
        assert_eq!(mean_of(&[250]), Some(100), "never over all of it");
    }

    #[test]
    fn windows_engines_add_up_over_processes_not_over_engines() {
        let e = |pid: u32, gpu: u32, eng: u32, p: f64| {
            let name = format!("pid_{pid}_luid_0x00000000_0x{gpu:08X}_phys_0_eng_{eng}_engtype_3D");
            (name, p)
        };
        assert_eq!(busiest(&[]), None);
        let v = [
            e(1, 7, 0, 30.0),
            e(2, 7, 0, 25.4),
            e(1, 7, 1, 40.0),
            e(3, 9, 0, 10.0),
        ];
        assert_eq!(busiest(&v), Some(55));
        assert_eq!(busiest(&[e(1, 7, 0, 90.0), e(2, 7, 0, 90.0)]), Some(100));
    }

    /// What this machine says, if it has a GPU that says it, is a percentage.
    #[test]
    fn this_machine_answers_or_has_none() {
        if let Some(mut s) = sys::Source::open() {
            std::thread::sleep(Duration::from_millis(50));
            assert!(s.busy().is_none_or(|p| p <= 100));
        }
    }
}
