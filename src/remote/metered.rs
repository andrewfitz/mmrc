//! Metered links: a link whose bytes cost money (cellular, a hotspot, Low Data Mode). Either
//! end saying so makes it metered for both: each tells the other in its hello or welcome, and
//! on every `Load` and `Alive`.
//!
//! On a metered link transfers compress at the highest level, `Load` comes every
//! [`METERED_LOAD_EVERY`], no path is probed, and the planner charges each MB shipped
//! (`metered_cost_ms`).

use crate::config::Metered;
use crate::remote::transport::Route;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::Duration;

/// How often a peer pushes `Load` over a metered link.
pub const METERED_LOAD_EVERY: Duration = Duration::from_secs(5);

/// Milliseconds of placement time each MB shipped over a metered link costs by default.
pub const COST_MS_PER_MB: u64 = 500;

/// The `metered` setting in force, shared with the links and peers (the config's, unless
/// `MMRC_METERED` says otherwise).
#[derive(Clone, Debug, Default)]
pub struct Setting(Arc<AtomicU8>);

impl Setting {
    /// Put the config's `metered` in force.
    pub fn set(&self, m: Option<Metered>) {
        let v = match m.unwrap_or(Metered::Auto) {
            Metered::Auto => 0,
            Metered::Yes => 1,
            Metered::No => 2,
        };
        self.0.store(v, Ordering::Relaxed);
    }

    /// The setting in force: `MMRC_METERED` (`yes`, `no`, `auto`; `1` and `0` too), else the
    /// config's.
    pub fn get(&self) -> Metered {
        if let Some(m) = std::env::var("MMRC_METERED").ok().and_then(|v| parse(&v)) {
            return m;
        }
        match self.0.load(Ordering::Relaxed) {
            1 => Metered::Yes,
            2 => Metered::No,
            _ => Metered::Auto,
        }
    }

    /// Whether this machine's end of a connection from `local` to `peer` (over `route`, if
    /// known) is metered: as the setting says, else as the OS says; a direct link never is.
    pub fn here(
        &self,
        route: Option<Route>,
        local: Option<SocketAddr>,
        peer: Option<SocketAddr>,
    ) -> bool {
        match self.get() {
            Metered::Yes => true,
            Metered::No => false,
            Metered::Auto if route == Some(Route::Direct) => false,
            Metered::Auto => crate::sys::metered::is_metered(local.map(|l| l.ip()), peer),
        }
    }
}

/// `yes`, `no`, `auto`, `1` or `0`, as a setting.
pub fn parse(v: &str) -> Option<Metered> {
    match v.trim().to_ascii_lowercase().as_str() {
        "yes" | "1" | "true" => Some(Metered::Yes),
        "no" | "0" | "false" => Some(Metered::No),
        "auto" | "" => Some(Metered::Auto),
        _ => None,
    }
}

/// The `every`s between two `Load`s to a client that builds nothing: nothing is placed by them
/// then, they only keep the farm's figures current and show that the session lives.
pub const IDLE_LOADS: u32 = 4;

/// How long after a `Load` the next is pushed on a session: [`METERED_LOAD_EVERY`] if it is
/// metered, [`IDLE_LOADS`] times `every` while the client builds nothing, else `every`. Always
/// a few within `stale`, the silence that ends a session.
pub fn load_gap(metered: bool, idle: bool, every: Duration, stale: Duration) -> Duration {
    if metered {
        METERED_LOAD_EVERY.max(every)
    } else if idle {
        (every * IDLE_LOADS).min(stale / 4).max(every)
    } else {
        every
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_setting_decides_before_the_os() {
        let s = Setting::default();
        s.set(Some(Metered::Yes));
        if std::env::var_os("MMRC_METERED").is_none() {
            assert!(s.here(Some(Route::Local), None, None));
            assert!(s.here(Some(Route::Direct), None, None));
            s.set(Some(Metered::No));
            assert!(!s.here(Some(Route::Vpn), None, None));
            s.set(None);
            assert_eq!(s.get(), Metered::Auto);
            assert!(!s.here(Some(Route::Direct), None, None), "a cable never is");
        }
        assert_eq!(parse("Yes"), Some(Metered::Yes));
        assert_eq!(parse("0"), Some(Metered::No));
        assert_eq!(parse("maybe"), None);
        let ms = Duration::from_millis;
        let gap = |metered, idle| load_gap(metered, idle, ms(500), ms(10_000));
        assert_eq!(gap(true, false), METERED_LOAD_EVERY);
        assert_eq!(gap(true, true), METERED_LOAD_EVERY);
        assert_eq!(gap(false, false), ms(500));
        assert_eq!(gap(false, true), ms(2000));
        // A session that ends sooner hears more often.
        assert_eq!(load_gap(false, true, ms(500), ms(4000)), ms(1000));
        assert_eq!(load_gap(false, true, ms(500), ms(800)), ms(500));
    }
}
