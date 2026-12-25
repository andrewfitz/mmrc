//! `mmrc config`: the paths, the effective configuration, and the config file's error.

use super::status::config_error_line;
use crate::config::{self, Config, ConfigError, Paths};

/// `mmrc config [--json]`: the paths (`dir`, `socket`, `config_file`), the effective config
/// (the last good one if the file can't be used) and the file's error. `--json` prints
/// `{"paths": {...}, "config": {...}, "auto": [...], "error": null | "..."}`.
pub fn main(args: &[String]) -> i32 {
    let json = match args {
        [] => false,
        [j] if j == "--json" => true,
        _ => {
            eprintln!("usage: mmrc config [--json]");
            return 2;
        }
    };
    let p = config::paths();
    let (c, error) = Config::load_or_last_good(&p);
    let auto = auto_keys(&c);
    // The default store's budget (`[[store]]` volumes size their own).
    let c = c.effective(&c.store_root());
    let out = if json {
        config_json(&p, &c, &auto, error.as_ref())
            .map(|v| format!("{v:#}\n"))
            .map_err(anyhow::Error::from)
    } else {
        config_report(&p, &c, &auto, error.as_ref())
    };
    match out {
        Ok(text) => {
            print!("{text}");
            0
        }
        Err(e) => {
            eprintln!("mmrc config: {e}");
            1
        }
    }
}

/// The keys of `c` (as loaded) whose values are sized from the disk or the RAM.
fn auto_keys(c: &Config) -> Vec<&'static str> {
    [
        ("cache_size_gb", c.cache_size_auto()),
        ("pool_max_gb", c.pool_max_auto()),
        ("memory_reserve_mb", c.memory_reserve_mb.is_none()),
    ]
    .into_iter()
    .filter_map(|(k, auto)| auto.then_some(k))
    .collect()
}

/// What `mmrc config --json` prints; `auto` lists the keys sized from the disk or the RAM.
/// `Err` for a path that is not Unicode, which JSON can't hold.
fn config_json(
    p: &Paths,
    c: &Config,
    auto: &[&str],
    error: Option<&ConfigError>,
) -> serde_json::Result<serde_json::Value> {
    Ok(serde_json::json!({
        "paths": serde_json::to_value(p)?,
        "config": serde_json::to_value(c)?,
        "auto": auto,
        "error": error.map(ConfigError::to_string),
    }))
}

/// What `mmrc config` prints: the paths, the config as TOML (each key in `auto` marked
/// `# (auto)`: sized from the disk or the RAM), then the error.
fn config_report(
    p: &Paths,
    c: &Config,
    auto: &[&str],
    error: Option<&ConfigError>,
) -> anyhow::Result<String> {
    let mut r = String::new();
    for (k, v) in [
        ("dir", &p.dir),
        ("socket", &p.socket),
        ("config_file", &p.config_file),
    ] {
        r.push_str(&format!("{k:<13}{}\n", v.display()));
    }
    r.push('\n');
    for line in toml::to_string(c)?.lines() {
        r.push_str(line);
        let key = line.split(" = ").next().unwrap_or("");
        if auto.contains(&key) {
            r.push_str(" # (auto)");
        }
        r.push('\n');
    }
    if let Some(e) = error {
        r.push_str(&format!(
            "\nconfig: {}\n",
            config_error_line(&e.to_string())
        ));
    }
    Ok(r)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn paths() -> Paths {
        Paths {
            dir: "/rf".into(),
            socket: "/rf/daemon.sock".into(),
            config_file: "/x/c.toml".into(),
        }
    }

    /// The paths, then the effective config as TOML, then the error.
    #[test]
    fn config_report_shows_paths_config_and_error() {
        let c = Config {
            cores: Some(3),
            ..Config::default()
        };
        let auto = auto_keys(&c);
        let c = c.effective(Path::new(""));
        let r = config_report(&paths(), &c, &auto, None).unwrap();
        assert!(
            r.starts_with(
                "dir          /rf\nsocket       /rf/daemon.sock\nconfig_file  /x/c.toml\n\n"
            ),
            "{r}"
        );
        assert!(r.contains("\ncores = 3\n"), "{r}");
        assert!(r.contains("\nstorage_share = 50\n"), "{r}");
        // Sized from the disk.
        assert!(r.contains("\ncache_size_gb = 50 # (auto)\n"), "{r}");
        assert!(!r.contains("ERROR"), "{r}");
        let e = ConfigError {
            path: "/x/c.toml".into(),
            message: "2:1: unknown field `bogus`".into(),
        };
        let r = config_report(&paths(), &c, &auto, Some(&e)).unwrap();
        assert!(
            r.ends_with(
                "\nconfig: ERROR /x/c.toml:2:1: unknown field `bogus` (using last good config)\n"
            ),
            "{r}"
        );
    }

    #[test]
    fn config_json_has_paths_config_and_error() {
        let c = Config::default().effective(Path::new(""));
        let v = config_json(&paths(), &c, &["cache_size_gb"], None).unwrap();
        assert_eq!(v["paths"]["socket"], "/rf/daemon.sock");
        assert_eq!(v["paths"]["dir"], "/rf");
        assert_eq!(v["paths"]["config_file"], "/x/c.toml");
        assert_eq!(v["config"]["cache_size_gb"], 50);
        assert_eq!(v["auto"][0], "cache_size_gb");
        assert!(v["error"].is_null());
        let e = ConfigError {
            path: "/x/c.toml".into(),
            message: "cannot read: denied".into(),
        };
        let v = config_json(&paths(), &c, &[], Some(&e)).unwrap();
        assert_eq!(v["error"], "/x/c.toml: cannot read: denied");
    }

    /// A path that is not Unicode, which JSON can't hold, is an error to print.
    #[cfg(unix)]
    #[test]
    fn config_json_of_a_non_unicode_path_is_an_error() {
        use std::os::unix::ffi::OsStrExt;
        let c = Config::default().effective(Path::new(""));
        let p = Paths {
            dir: Path::new(std::ffi::OsStr::from_bytes(b"/rf\xff")).into(),
            ..paths()
        };
        let e = config_json(&p, &c, &[], None).unwrap_err();
        assert!(e.to_string().contains("UTF-8"), "{e}");
    }
}
