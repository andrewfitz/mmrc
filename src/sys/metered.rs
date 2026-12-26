//! Whether the network a connection goes over is metered (its bytes cost money or a data
//! plan): what the operating system says of it.
//!
//! - macOS: Network.framework's path monitors, one per interface type; a path that is
//!   expensive (cellular, a personal hotspot) or constrained (Low Data Mode) makes its
//!   interfaces metered.
//! - Linux: NetworkManager's `Metered` property of the interface's device (`busctl`); without
//!   NetworkManager, a cellular interface (`ww*`) or a USB tethering driver.
//! - Windows: the Network List Manager's cost of the route to the peer's address.
//!
//! Answers are kept for [`KEEP`], and sessions that open together wait for one question to
//! the OS (`busctl` may take seconds); an interface the OS says nothing of is not metered.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

/// How long an answer is kept.
pub const KEEP: Duration = Duration::from_secs(30);

/// The local address, and the peer's where the answer depends on it.
type Key = (Option<IpAddr>, Option<IpAddr>);
/// One key's answer and when it came; locked while the OS is asked.
type Answer = Arc<Mutex<Option<(bool, Instant)>>>;
type Cache = Mutex<HashMap<Key, Answer>>;

static CACHE: LazyLock<Cache> = LazyLock::new(Cache::default);

/// Whether a connection from local address `local` to `peer` goes over a metered network, as
/// the OS says (false when it says nothing).
pub fn is_metered(local: Option<IpAddr>, peer: Option<SocketAddr>) -> bool {
    // Only Windows is asked by the route to the peer; elsewhere the interface alone decides,
    // for every peer reached over it.
    let to = peer.filter(|_| cfg!(windows)).map(|p| p.ip());
    kept(&CACHE, (local, to), || query(local, peer).unwrap_or(false))
}

/// The answer for `key` in `cache`, from `ask` when there is none of the last [`KEEP`]. Those
/// that want the same one meanwhile wait for it, those that want another do not.
fn kept(cache: &Cache, key: Key, ask: impl FnOnce() -> bool) -> bool {
    let fresh = |a: &Option<(bool, Instant)>| a.filter(|(_, at)| at.elapsed() < KEEP);
    let mine = {
        let mut g = cache.lock().unwrap_or_else(|p| p.into_inner());
        // One nobody else holds is not locked: this never waits for a question.
        g.retain(|_, a| {
            Arc::strong_count(a) > 1
                || fresh(&a.lock().unwrap_or_else(|p| p.into_inner())).is_some()
        });
        g.entry(key).or_default().clone()
    };
    let mut answer = mine.lock().unwrap_or_else(|p| p.into_inner());
    if let Some((m, _)) = fresh(&answer) {
        return m;
    }
    let m = ask();
    *answer = Some((m, Instant::now()));
    m
}

/// The name of the interface that has address `ip`.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn interface_of(ip: IpAddr) -> Option<String> {
    let ip = ip.to_canonical();
    crate::net::netif::addresses()
        .into_iter()
        .find(|i| i.addr.to_canonical() == ip)
        .map(|i| i.name)
}

/// NetworkManager's `NMMetered` value as `busctl get-property` prints it (`u 1`): metered for
/// `YES` (1) and `GUESS_YES` (3), not for `NO` (2) and `GUESS_NO` (4); `None` for unknown (0)
/// or text that is not one.
pub fn nm_metered(text: &str) -> Option<bool> {
    let v: u32 = text.trim().strip_prefix("u ")?.trim().parse().ok()?;
    match v {
        1 | 3 => Some(true),
        2 | 4 => Some(false),
        _ => None,
    }
}

/// The object path `busctl call ... GetDeviceByIpIface` prints (`o "/org/..."`).
pub fn nm_device_path(text: &str) -> Option<String> {
    let p = text.trim().strip_prefix("o ")?.trim().trim_matches('"');
    p.starts_with('/').then(|| p.to_string())
}

/// Whether an interface named `name`, bound to kernel driver `driver`, is a cellular modem or
/// USB tethering to a phone.
pub fn linux_mobile(name: &str, driver: Option<&str>) -> bool {
    const DRIVERS: [&str; 4] = ["qmi_wwan", "cdc_mbim", "rndis_host", "ipheth"];
    name.starts_with("ww") || driver.is_some_and(|d| DRIVERS.contains(&d))
}

/// The Network List Manager's connection cost bits that make a connection metered: variable,
/// fixed, over its data limit, or roaming.
pub fn windows_cost_metered(cost: u32) -> bool {
    const FIXED: u32 = 0x2;
    const VARIABLE: u32 = 0x4;
    const OVERDATALIMIT: u32 = 0x1_0000;
    const ROAMING: u32 = 0x4_0000;
    cost & (FIXED | VARIABLE | OVERDATALIMIT | ROAMING) != 0
}

#[cfg(target_os = "linux")]
fn query(local: Option<IpAddr>, _peer: Option<SocketAddr>) -> Option<bool> {
    let name = interface_of(local?)?;
    if let Some(m) = nm_query(&name) {
        return Some(m);
    }
    let driver = std::fs::read_link(format!("/sys/class/net/{name}/device/driver"))
        .ok()
        .and_then(|p| p.file_name().map(|f| f.to_string_lossy().into_owned()));
    Some(linux_mobile(&name, driver.as_deref()))
}

/// NetworkManager's answer for interface `name`, through `busctl` (at most 2 s each call).
#[cfg(target_os = "linux")]
fn nm_query(name: &str) -> Option<bool> {
    const NM: &str = "org.freedesktop.NetworkManager";
    let dev = busctl(&[
        "--system",
        "call",
        NM,
        "/org/freedesktop/NetworkManager",
        NM,
        "GetDeviceByIpIface",
        "s",
        name,
    ])?;
    let path = nm_device_path(&dev)?;
    let metered = busctl(&[
        "--system",
        "get-property",
        NM,
        &path,
        "org.freedesktop.NetworkManager.Device",
        "Metered",
    ])?;
    nm_metered(&metered)
}

/// `busctl args`'s stdout, if it succeeds within 2 s.
#[cfg(target_os = "linux")]
fn busctl(args: &[&str]) -> Option<String> {
    use std::io::Read;
    let mut child = std::process::Command::new("busctl")
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match child.try_wait() {
            Ok(Some(st)) if st.success() => break,
            Ok(Some(_)) => return None,
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    let mut out = String::new();
    child.stdout.take()?.read_to_string(&mut out).ok()?;
    Some(out)
}

#[cfg(target_os = "macos")]
fn query(local: Option<IpAddr>, _peer: Option<SocketAddr>) -> Option<bool> {
    let name = interface_of(local?)?;
    macos::metered(&name)
}

#[cfg(target_os = "macos")]
mod macos {
    use block2::RcBlock;
    use std::collections::HashMap;
    use std::ffi::{CStr, c_char, c_void};
    use std::sync::{Mutex, OnceLock};
    use std::time::{Duration, Instant};

    type Obj = *mut c_void;

    #[link(name = "Network", kind = "framework")]
    unsafe extern "C" {
        fn nw_path_monitor_create_with_type(t: i32) -> Obj;
        fn nw_path_monitor_set_queue(m: Obj, q: Obj);
        fn nw_path_monitor_set_update_handler(m: Obj, h: &block2::Block<dyn Fn(Obj)>);
        fn nw_path_monitor_start(m: Obj);
        fn nw_path_is_expensive(p: Obj) -> bool;
        fn nw_path_is_constrained(p: Obj) -> bool;
        fn nw_path_enumerate_interfaces(p: Obj, b: &block2::Block<dyn Fn(Obj) -> u8>);
        fn nw_interface_get_name(i: Obj) -> *const c_char;
    }
    unsafe extern "C" {
        fn dispatch_queue_create(label: *const c_char, attr: Obj) -> Obj;
    }

    /// Per interface name, whether the path of its type is expensive or constrained.
    static PATHS: Mutex<Option<HashMap<String, bool>>> = Mutex::new(None);

    /// Start one monitor per interface type (Wi-Fi, cellular, wired, other), once; each
    /// update records the metered flag for the interfaces of its path. When they started.
    fn start() -> Instant {
        static STARTED: OnceLock<Instant> = OnceLock::new();
        *STARTED.get_or_init(|| {
            // SAFETY: plain C calls with valid arguments; the queue, monitors and blocks
            // live for the rest of the process (never released).
            unsafe {
                let q = dispatch_queue_create(c"mmrc-metered".as_ptr(), std::ptr::null_mut());
                for t in [1, 2, 3, 0] {
                    let m = nw_path_monitor_create_with_type(t);
                    if m.is_null() {
                        continue;
                    }
                    nw_path_monitor_set_queue(m, q);
                    let h = RcBlock::new(move |p: Obj| {
                        let metered = nw_path_is_expensive(p) || nw_path_is_constrained(p);
                        let names = std::sync::Arc::new(Mutex::new(Vec::<String>::new()));
                        let n2 = names.clone();
                        let each = RcBlock::new(move |i: Obj| -> u8 {
                            let name = nw_interface_get_name(i);
                            if !name.is_null() {
                                let name = CStr::from_ptr(name).to_string_lossy().into_owned();
                                n2.lock().unwrap_or_else(|p| p.into_inner()).push(name);
                            }
                            1
                        });
                        nw_path_enumerate_interfaces(p, &each);
                        let mut g = PATHS.lock().unwrap_or_else(|p| p.into_inner());
                        let map = g.get_or_insert_with(HashMap::new);
                        for n in names.lock().unwrap_or_else(|p| p.into_inner()).drain(..) {
                            map.insert(n, metered);
                        }
                    });
                    nw_path_monitor_set_update_handler(m, &h);
                    std::mem::forget(h);
                    nw_path_monitor_start(m);
                }
            }
            Instant::now()
        })
    }

    /// How long after they started the monitors may take to report.
    const FIRST_REPORTS: Duration = Duration::from_secs(1);

    /// Whether `name` is metered by what the monitors reported (`paths`); `over`: their time
    /// to report is over, and what none named is not metered. `None`: ask again.
    fn answer(paths: Option<&HashMap<String, bool>>, name: &str, over: bool) -> Option<bool> {
        let known = paths.and_then(|p| p.get(name).copied());
        known.or_else(|| (over && paths.is_some()).then_some(false))
    }

    /// Whether interface `name`'s path is metered. Right after the start it waits for the
    /// report that names it, up to [`FIRST_REPORTS`].
    pub fn metered(name: &str) -> Option<bool> {
        let until = start() + FIRST_REPORTS;
        loop {
            let over = Instant::now() >= until;
            {
                let g = PATHS.lock().unwrap_or_else(|p| p.into_inner());
                if let Some(m) = answer(g.as_ref(), name, over) {
                    return Some(m);
                }
            }
            if over {
                return None;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// An interface no monitor has named yet is not taken for an unmetered one while the
        /// first reports still come.
        #[test]
        fn an_interface_not_reported_yet_is_waited_for() {
            let some = HashMap::from([("en0".to_string(), false), ("en5".to_string(), true)]);
            assert_eq!(answer(None, "en1", false), None);
            assert_eq!(answer(Some(&some), "en1", false), None);
            assert_eq!(answer(Some(&some), "en5", false), Some(true));
            assert_eq!(answer(Some(&some), "en1", true), Some(false));
            assert_eq!(answer(None, "en1", true), None);
        }
    }
}

#[cfg(windows)]
fn query(_local: Option<IpAddr>, peer: Option<SocketAddr>) -> Option<bool> {
    static ASKING: LazyLock<Arc<()>> = LazyLock::new(Arc::default);
    let peer = peer?;
    let ask = move || crate::sys::windows::connection_cost(peer);
    answer_within(&ASKING, Duration::from_secs(2), ask)
        .flatten()
        .map(windows_cost_metered)
}

/// Most questions [`answer_within`] has under way.
#[cfg(any(windows, test))]
const ASKING_MAX: usize = 8;

/// What `ask` gives on a thread of its own, if it does within `limit`. A question that takes
/// longer goes on by itself: `asking` counts those under way, and with [`ASKING_MAX`] of them
/// nothing is asked.
#[cfg(any(windows, test))]
fn answer_within<T: Send + 'static>(
    asking: &Arc<()>,
    limit: Duration,
    ask: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    let mine = asking.clone();
    if Arc::strong_count(asking) > ASKING_MAX + 1 {
        return None;
    }
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    std::thread::Builder::new()
        .name("mmrc-netcost".into())
        .spawn(move || {
            let answer = ask();
            drop(mine);
            let _ = tx.send(answer);
        })
        .ok()?;
    rx.recv_timeout(limit).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    /// Sessions that open together over one interface ask the OS once and all get its answer;
    /// another interface's neither waits for that nor takes it.
    #[test]
    fn those_that_ask_together_wait_for_one_answer() {
        let cache = Cache::default();
        let asked = AtomicU32::new(0);
        let key = |n: u8| (Some(IpAddr::from([10, 0, 0, n])), None);
        let (asking, begun) = std::sync::mpsc::channel();
        let (go, wait) = std::sync::mpsc::channel::<()>();
        std::thread::scope(|sc| {
            let (cache, asked) = (&cache, &asked);
            let first = sc.spawn(move || {
                kept(cache, key(1), || {
                    asked.fetch_add(1, Ordering::Relaxed);
                    asking.send(()).unwrap();
                    wait.recv().unwrap();
                    true
                })
            });
            begun.recv().unwrap();
            let others = [(); 8].map(|()| {
                sc.spawn(move || {
                    kept(cache, key(1), || {
                        asked.fetch_add(1, Ordering::Relaxed);
                        false
                    })
                })
            });
            assert!(!kept(cache, key(2), || false), "not held up");
            // Time for the others to come while the first still asks.
            std::thread::sleep(Duration::from_millis(100));
            go.send(()).unwrap();
            assert!(first.join().unwrap());
            for o in others {
                assert!(o.join().unwrap());
            }
        });
        assert_eq!(asked.load(Ordering::Relaxed), 1);
    }

    /// A system that never answers holds up no session, and gets no thread per question.
    #[test]
    fn a_question_without_an_answer_is_given_up() {
        let asking = Arc::new(());
        let soon = Duration::from_millis(1);
        let hour = Duration::from_secs(3600);
        assert_eq!(answer_within(&asking, hour, || 7), Some(7));
        let mut hung = Vec::new();
        for _ in 0..ASKING_MAX {
            let (go, wait) = std::sync::mpsc::channel::<()>();
            hung.push(go);
            assert_eq!(answer_within(&asking, soon, move || wait.recv()), None);
        }
        assert_eq!(answer_within(&asking, hour, || 7), None, "not asked");
        assert_eq!(Arc::strong_count(&asking), ASKING_MAX + 1);
        drop(hung);
        let until = Instant::now() + Duration::from_secs(60);
        while Arc::strong_count(&asking) > 1 {
            assert!(Instant::now() < until, "a question goes on");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(answer_within(&asking, hour, || 7), Some(7));
    }

    #[test]
    fn network_manager_values() {
        assert_eq!(nm_metered("u 1\n"), Some(true));
        assert_eq!(nm_metered("u 3"), Some(true));
        assert_eq!(nm_metered("u 2"), Some(false));
        assert_eq!(nm_metered("u 4"), Some(false));
        assert_eq!(nm_metered("u 0"), None);
        assert_eq!(nm_metered("s \"x\""), None);
        assert_eq!(
            nm_device_path("o \"/org/freedesktop/NetworkManager/Devices/3\"\n").as_deref(),
            Some("/org/freedesktop/NetworkManager/Devices/3")
        );
        assert_eq!(nm_device_path("garbage"), None);
    }

    #[test]
    fn mobile_interfaces_without_network_manager() {
        assert!(linux_mobile("wwan0", None));
        assert!(linux_mobile("usb0", Some("rndis_host")));
        assert!(linux_mobile("enx0a", Some("qmi_wwan")));
        assert!(!linux_mobile("eth0", Some("e1000e")));
        assert!(!linux_mobile("wlan0", Some("iwlwifi")));
    }

    #[test]
    fn windows_cost_bits() {
        assert!(!windows_cost_metered(0x1), "unrestricted");
        assert!(windows_cost_metered(0x2), "fixed");
        assert!(windows_cost_metered(0x4), "variable");
        assert!(windows_cost_metered(0x1 | 0x4_0000), "roaming");
        assert!(windows_cost_metered(0x1_0000), "over its limit");
        assert!(!windows_cost_metered(0x1 | 0x2_0000), "congested only");
    }
}
