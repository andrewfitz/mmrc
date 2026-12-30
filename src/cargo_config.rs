//! `$CARGO_HOME/config.toml` as `mmrc setup` writes it: plain cargo runs the installed mmrc
//! by its absolute path, workspace members build without incremental (so they are cached
//! and shared), and cargo's `jobs` comes from [`JOBS_FILE`], which the daemon keeps at the
//! slots of this machine and its peers.
//!
//! Edits go through `toml_edit`, so comments, ordering and every other key stay as they were;
//! the file is backed up first. An existing wrapper of another tool (sccache) is a
//! [`Edit::Conflict`], replaced only if the user agrees; a `jobs` the user set is left alone.
//!
//! The runner and `build.rustdoc` are never written here; the
//! cargo shim and `mmrc cargo` add them to one invocation ([`invocation`]) when nothing in
//! cargo's config chain or the environment sets them. The shim and its PATH block are
//! [`crate::activation`]'s.

use std::io;
use std::path::{Path, PathBuf};

/// `build.rustc-wrapper`.
pub const WRAPPER: &str = "build.rustc-wrapper";
/// `profile.dev.incremental`.
pub const INCREMENTAL: &str = "profile.dev.incremental";
/// `build.jobs`.
pub const JOBS: &str = "build.jobs";
/// `include`: the config files cargo reads into this one. Setup names one, [`INCLUDE_FILE`].
pub const INCLUDE: &str = "include";
/// The file beside cargo's config file that it includes, and that includes in turn what may be
/// missing ([`JOBS_FILE`], the opted-in build dir's file on the storage drive). Only a table
/// can call a file optional, and a cargo before 1.93 fails on a table in any list of a config
/// file. Those cargos ignore a plain `include`, so they never open this file.
pub const INCLUDE_FILE: &str = "mmrc-include.toml";
/// `<state dir>/cargo-jobs.toml`: `build.jobs` as the daemon keeps it ([`jobs_text`]).
pub const JOBS_FILE: &str = "cargo-jobs.toml";

/// The text of [`JOBS_FILE`]: cargo runs up to `jobs` compiles and build scripts at once.
pub fn jobs_text(jobs: u32) -> String {
    format!(
        "# Kept by the mmrc daemon: the compile slots of this machine and its peers.\n\
         [build]\njobs = {}\n",
        jobs.max(1)
    )
}

/// One key of the plan.
#[derive(Debug, PartialEq, Eq)]
pub enum Edit {
    /// Already as wanted (or, for `jobs`, set by the user: left alone).
    Present,
    /// To be written: absent (`from: None`), or another mmrc's value (another install).
    Set {
        key: &'static str,
        from: Option<String>,
        to: String,
    },
    /// [`INCLUDE_FILE`] (`file`) to hold `text`, and [`INCLUDE`] to be `to`, which names it.
    Include {
        file: PathBuf,
        text: String,
        /// The `include` now: the same as `to` when only `file` is to be written.
        from: Option<String>,
        to: String,
        /// `include` has an entry of mmrc's already, perhaps an earlier setup's table.
        named: bool,
    },
    /// To be taken out: `current`, a value an earlier setup wrote.
    Remove { key: &'static str, current: String },
    /// Set to something else on purpose (another wrapper; incremental on): replaced only if
    /// the user agrees.
    Conflict {
        key: &'static str,
        current: String,
        ours: String,
    },
}

/// What [`apply`] would change in one config file.
#[derive(Debug, PartialEq, Eq)]
pub struct CargoConfigPlan {
    pub wrapper: Edit,
    pub incremental: Edit,
    /// A `build.jobs` of an earlier setup, which would hide [`JOBS_FILE`]'s.
    pub jobs: Edit,
    /// The include of [`JOBS_FILE`].
    pub jobs_file: Edit,
}

impl CargoConfigPlan {
    /// The plan's edits, in file order.
    pub fn edits(&self) -> [&Edit; 4] {
        [
            &self.wrapper,
            &self.incremental,
            &self.jobs,
            &self.jobs_file,
        ]
    }
}

/// `build.rustdoc`: `~/.mmrc/bin/mmrc-rustdoc`, so `cargo doc` and doctests
/// are admitted.
pub const RUSTDOC: &str = "build.rustdoc";

/// `build.rustc`: mmrc's rustc link ([`crate::rustc_entry`]), so a cargo whose
/// `RUSTC_WRAPPER` is empty still compiles through mmrc. Only `RUSTC` set for cargo wins over it.
pub const RUSTC: &str = "build.rustc";

/// Whether a `build.rustc` value is mmrc's rustc link (any install): `.mmrc/libexec/rustc`,
/// or a `rustc` that resolves to a binary named `mmrc`.
pub fn is_our_rustc(v: &str) -> bool {
    let p = Path::new(v);
    p.ends_with(
        Path::new(".mmrc")
            .join(crate::rustc_entry::DIR)
            .join(crate::sys::fs::exe_name(crate::rustc_entry::LINK)),
    ) || (crate::sys::fs::is_program_named(p, crate::rustc_entry::LINK)
        && if cfg!(windows) {
            crate::sys::fs::is_mmrc_binary(p)
        } else {
            p.canonicalize()
                .is_ok_and(|c| c.file_name().is_some_and(|n| n == "mmrc"))
        })
}

/// What to change in the config file at `path` so that `build.rustc` is `link` (absolute) where
/// rustc is rustup's (`rustup`; `None`: can't tell, so only a link that is there is kept
/// right): absent or another mmrc's link, [`Edit::Set`]; a rustc of the user's own is left
/// ([`Edit::Present`]; [`foreign_rustc`] names it).
///
/// Any other rustc would be replaced behind the link's back: cargo tells a new rustc by the
/// file it runs, which is then mmrc, so it would mix the old rustc's units with the new one's
/// (E0514). Under rustup it looks at the toolchain's own rustc too. A link there is taken out.
pub fn rustc_plan(path: &Path, link: &Path, rustup: Option<bool>) -> io::Result<Edit> {
    let doc = read(path)?.1;
    let ours = link.display().to_string();
    Ok(match get(&doc, RUSTC) {
        None if rustup != Some(true) => Edit::Present,
        Some(v) if rustup == Some(false) && is_our_rustc(&v) => Edit::Remove {
            key: RUSTC,
            current: v,
        },
        None => Edit::Set {
            key: RUSTC,
            from: None,
            to: ours,
        },
        Some(v) if v == ours => Edit::Present,
        Some(v) if is_our_rustc(&v) => Edit::Set {
            key: RUSTC,
            from: Some(v),
            to: ours,
        },
        Some(_) => Edit::Present,
    })
}

/// The `build.rustc` of the config file at `path` if it is set and not mmrc's link.
pub fn foreign_rustc(path: &Path) -> Option<String> {
    let doc = read(path).ok()?.1;
    get(&doc, RUSTC).filter(|v| !v.is_empty() && !is_our_rustc(v))
}

/// `target.<host>.runner`: `["<mmrc>", "run"]`, so test binaries are admitted
/// (added per invocation: [`Invocation::config_args`]).
pub fn runner_key() -> &'static str {
    static KEY: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    KEY.get_or_init(|| format!("target.{}.runner", crate::remote::server::host_triple()))
}

/// Whether `runner` is `mmrc run` (any install).
pub fn is_our_runner(runner: &[String]) -> bool {
    runner.len() == 2
        && runner[1] == "run"
        && crate::sys::fs::is_program_named(Path::new(&runner[0]), "mmrc")
}

/// `CARGO_HOME` as cargo finds it: the variable, else `~/.cargo`.
pub fn cargo_home(getenv: &dyn Fn(&str) -> Option<std::ffi::OsString>) -> PathBuf {
    if let Some(h) = getenv("CARGO_HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(h);
    }
    crate::fsutil::cargos_home(getenv)
        .or_else(crate::fsutil::passwd_home)
        .unwrap_or_else(|| PathBuf::from("/"))
        .join(".cargo")
}

/// The config file cargo reads in `dir`, if any: `config` when it exists (cargo then ignores
/// `config.toml` beside it), else `config.toml`.
pub(crate) fn config_file_in(dir: &Path) -> Option<PathBuf> {
    [dir.join("config"), dir.join("config.toml")]
        .into_iter()
        .find(|f| f.is_file())
}

/// The config file cargo reads in `<cargo_home>` ([`config_file_in`]); `config.toml` if there
/// is none yet.
pub fn config_path(cargo_home: &Path) -> PathBuf {
    config_file_in(cargo_home).unwrap_or_else(|| cargo_home.join("config.toml"))
}

/// What to change in the config file at `path` (absent: empty) so that plain cargo runs
/// `wrapper` (absolute), without incremental in the dev profile, with its `jobs` from
/// `jobs_file`: included, and a `build.jobs` setup wrote (as `record` says, [`setups_jobs`])
/// taken out (the file's own keys win over what it includes). A `jobs` the user set stays.
pub fn plan(
    path: &Path,
    wrapper: &Path,
    record: &Path,
    jobs_file: &Path,
) -> io::Result<CargoConfigPlan> {
    // A bare name resolves through each agent's PATH, to whichever mmrc is first there:
    // never written.
    debug_assert!(wrapper.is_absolute(), "{}", wrapper.display());
    if !wrapper.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("rustc-wrapper must be absolute: {}", wrapper.display()),
        ));
    }
    let doc = read(path)?.1;
    let ours = wrapper.display().to_string();
    let wrapper = match get(&doc, WRAPPER) {
        None => Edit::Set {
            key: WRAPPER,
            from: None,
            to: ours,
        },
        Some(v) if v == ours => Edit::Present,
        // Another mmrc (by its bare name, or another install): ours to fix.
        Some(v) if crate::sys::fs::is_program_named(Path::new(&v), "mmrc") => Edit::Set {
            key: WRAPPER,
            from: Some(v),
            to: ours,
        },
        Some(v) => Edit::Conflict {
            key: WRAPPER,
            current: v,
            ours,
        },
    };
    let incremental = match get(&doc, INCREMENTAL) {
        None => Edit::Set {
            key: INCREMENTAL,
            from: None,
            to: "false".into(),
        },
        Some(v) if v == "false" => Edit::Present,
        Some(v) => Edit::Conflict {
            key: INCREMENTAL,
            current: v,
            ours: "false".into(),
        },
    };
    let jobs = match setups_jobs(path, &doc, record)? {
        Some(current) => Edit::Remove { key: JOBS, current },
        None => Edit::Present,
    };
    Ok(CargoConfigPlan {
        wrapper,
        incremental,
        jobs,
        jobs_file: include_plan(path, jobs_file)?,
    })
}

/// In `<cargo_home>`'s config, a `build.jobs` that setup wrote (its `record` in `record`
/// says so, and the value is still setup's) taken out and `jobs_file` included instead,
/// recorded like setup's own writes: what an upgrade does, so a machine set up earlier gets
/// the farm's jobs without running setup again. `None`: nothing to do (no such `jobs`, or the
/// user changed it). Otherwise what changed, a line each, and the backup.
pub fn migrate_jobs(
    cargo_home: &Path,
    record: &Path,
    jobs_file: &Path,
) -> io::Result<Option<(Vec<String>, Option<PathBuf>)>> {
    let path = config_path(cargo_home);
    let doc = read(&path)?.1;
    let Some(current) = setups_jobs(&path, &doc, record)? else {
        return Ok(None);
    };
    let remove = Edit::Remove {
        key: JOBS,
        current: current.clone(),
    };
    let include = include_plan(&path, jobs_file)?;
    let mut lines = vec![format!("remove {}", shown(JOBS, &current))];
    if let Edit::Include { to, .. } = &include {
        lines.push(shown(INCLUDE, to));
    }
    let (backup, recorded) = apply_recorded(&path, &[&remove, &include], record)?;
    recorded?;
    Ok(Some((lines, backup)))
}

/// The `build.jobs` of `doc`, the config file at `path`, when setup wrote it: `record` has
/// it as setup's for that file, and the value is still setup's. `None`: no `jobs`, or the
/// user's.
fn setups_jobs(
    path: &Path,
    doc: &toml_edit::DocumentMut,
    record: &Path,
) -> io::Result<Option<String>> {
    let Some(current) = get_toml(doc, JOBS) else {
        return Ok(None);
    };
    let file = load_record(record, false)?;
    let setups = file
        .file
        .iter()
        .find(|r| r.path == path)
        .and_then(|r| r.keys.iter().find(|k| k.key == JOBS))
        .is_some_and(|k| k.ours == current);
    Ok(setups.then_some(current))
}

/// The file at `path` (absent: empty) and its document.
fn read(path: &Path) -> io::Result<(Option<String>, toml_edit::DocumentMut)> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => Some(t),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(e),
    };
    let doc = text
        .as_deref()
        .unwrap_or("")
        .parse::<toml_edit::DocumentMut>()
        .map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{}: {e}", path.display()),
            )
        })?;
    Ok((text, doc))
}

/// The value at dotted `key`, as text (a string without its quotes).
fn get(doc: &toml_edit::DocumentMut, key: &str) -> Option<String> {
    let mut parts: Vec<&str> = key.split('.').collect();
    let last = parts.pop()?;
    let mut t: &dyn toml_edit::TableLike = doc.as_table();
    for p in parts {
        t = t.get(p)?.as_table_like()?;
    }
    let v = t.get(last)?.as_value()?;
    Some(match v.as_str() {
        Some(s) => s.to_string(),
        None => v.to_string().trim().to_string(),
    })
}

/// `text` as the value `key` takes.
fn typed(key: &str, text: &str) -> io::Result<toml_edit::Value> {
    let bad = || {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{key} = {text:?}: not a valid value"),
        )
    };
    Ok(match key {
        INCREMENTAL => text.parse::<bool>().map_err(|_| bad())?.into(),
        JOBS => text.parse::<i64>().map_err(|_| bad())?.into(),
        INCLUDE => text.parse::<toml_edit::Value>().map_err(|_| bad())?,
        _ => text.into(),
    })
}

/// Set dotted `key` to `v` in `doc`: missing tables are created (the outer ones of a
/// three-part key implicit, so `[profile.dev]` gets no `[profile]` header); an existing value
/// keeps its comments.
fn set(doc: &mut toml_edit::DocumentMut, key: &str, mut v: toml_edit::Value) -> io::Result<()> {
    let not_table = |p: &str| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("`{p}` is not a table: cannot set {key}"),
        )
    };
    let mut parts: Vec<&str> = key.split('.').collect();
    let last = parts.pop().unwrap_or(key);
    let n = parts.len();
    let mut t: &mut dyn toml_edit::TableLike = doc.as_table_mut();
    for (i, p) in parts.into_iter().enumerate() {
        if t.get(p).is_none() {
            let mut nt = toml_edit::Table::new();
            nt.set_implicit(i + 1 < n);
            t.insert(p, toml_edit::Item::Table(nt));
        }
        t = t
            .get_mut(p)
            .and_then(toml_edit::Item::as_table_like_mut)
            .ok_or_else(|| not_table(p))?;
    }
    match t.get_mut(last) {
        Some(toml_edit::Item::Value(old)) => {
            *v.decor_mut() = old.decor().clone();
            *old = v;
        }
        // `[[include]]` keeps its form; tables that stay as they were keep their
        // comments, new ones are appended.
        Some(toml_edit::Item::ArrayOfTables(old)) => {
            let not_tables = || {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("`[[{last}]]` can only be set to a list of tables: cannot set {key}"),
                )
            };
            let toml_edit::Value::Array(list) = v else {
                return Err(not_tables());
            };
            let mut aot = toml_edit::ArrayOfTables::new();
            for (i, e) in list.into_iter().enumerate() {
                let toml_edit::Value::InlineTable(it) = e else {
                    return Err(not_tables());
                };
                match old.get(i) {
                    Some(t) if same_value(&table_value(t), &toml_edit::Value::from(it.clone())) => {
                        aot.push(t.clone());
                    }
                    _ => aot.push(it.into_table()),
                }
            }
            *old = aot;
        }
        Some(_) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("`{last}` is a table, not a value: cannot set {key}"),
            ));
        }
        None => {
            t.insert(last, toml_edit::Item::Value(v));
        }
    }
    Ok(())
}

/// Table `t` as an inline table value, without its comments.
fn table_value(t: &toml_edit::Table) -> toml_edit::Value {
    let mut it = t.clone().into_inline_table();
    it.decor_mut().clear();
    it.fmt();
    toml_edit::Value::InlineTable(it)
}

/// Whether `a` and `b` are the same value, comments and spacing aside.
fn same_value(a: &toml_edit::Value, b: &toml_edit::Value) -> bool {
    let parse = |v: &toml_edit::Value| format!("v = {v}").parse::<toml::Table>().ok();
    parse(a).is_some_and(|x| parse(b) == Some(x))
}

/// The value of `item`: an `[[array]]` of tables as a list of inline tables (cargo reads both
/// forms alike); `None` for a table.
fn item_value(item: &toml_edit::Item) -> Option<toml_edit::Value> {
    match item {
        toml_edit::Item::Value(v) => Some(v.clone()),
        toml_edit::Item::ArrayOfTables(aot) => {
            let mut list = toml_edit::Array::new();
            for t in aot.iter() {
                list.push_formatted(table_value(t));
            }
            list.fmt();
            Some(toml_edit::Value::Array(list))
        }
        _ => None,
    }
}

/// The [`INCLUDE_FILE`] of the config file at `path`.
pub fn include_file(path: &Path) -> PathBuf {
    path.with_file_name(INCLUDE_FILE)
}

/// The entries of `doc`'s `include` (a path, or a list of either form).
fn include_entries(doc: &toml_edit::DocumentMut) -> Vec<toml_edit::Value> {
    match doc.get(INCLUDE).and_then(item_value) {
        Some(toml_edit::Value::Array(a)) => a.iter().cloned().collect(),
        Some(v) => vec![v],
        None => Vec::new(),
    }
}

/// The path an entry of an `include` names.
fn include_path(v: &toml_edit::Value) -> Option<&str> {
    match v {
        toml_edit::Value::String(s) => Some(s.value()),
        toml_edit::Value::InlineTable(t) => t.get("path")?.as_str(),
        _ => None,
    }
}

/// Whether an entry of an `include` names the file at `file`.
fn include_names(v: &toml_edit::Value, file: &Path) -> bool {
    include_path(v).is_some_and(|p| Path::new(p) == file)
}

/// Whether an entry of an `include` is a table an earlier setup wrote for a file that is now
/// included from [`INCLUDE_FILE`].
fn is_table_include(v: &toml_edit::Value) -> bool {
    matches!(v, toml_edit::Value::InlineTable(_))
        && include_path(v)
            .and_then(|p| Path::new(p).file_name()?.to_str())
            .is_some_and(|n| n == JOBS_FILE || n == crate::storage::BUILD_DIR_FILE)
}

/// Whether an entry of the `include` of the config file at `path` is mmrc's.
fn is_our_include(path: &Path, v: &toml_edit::Value) -> bool {
    include_names(v, &include_file(path)) || is_table_include(v)
}

/// The files mmrc has the config file at `path` (`doc`) include, in order.
fn our_includes(path: &Path, doc: &toml_edit::DocumentMut) -> Vec<String> {
    let file = include_file(path);
    let entries = include_entries(doc);
    let mut inner = Vec::new();
    if entries.iter().any(|v| include_names(v, &file))
        && let Ok((_, d)) = read(&file)
    {
        inner = include_entries(&d);
    }
    let tables = entries.iter().filter(|v| is_table_include(v));
    let mut files: Vec<String> = Vec::new();
    for f in inner.iter().chain(tables).filter_map(include_path) {
        if !files.iter().any(|x| x == f) {
            files.push(f.to_string());
        }
    }
    files
}

/// Whether mmrc has the config file at `path` include `file`.
pub fn includes(path: &Path, file: &Path) -> io::Result<bool> {
    let doc = read(path)?.1;
    Ok(our_includes(path, &doc)
        .iter()
        .any(|f| Path::new(f) == file))
}

/// The text of an [`INCLUDE_FILE`] that includes `files`.
fn include_text(files: &[String]) -> String {
    let mut list = toml_edit::Array::new();
    for f in files {
        let mut t = toml_edit::InlineTable::new();
        t.insert("path", f.as_str().into());
        t.insert("optional", true.into());
        list.push(t);
    }
    list.fmt();
    format!(
        "# Kept by mmrc and included from cargo's config file beside it: take that `include` \
         out\n# before deleting this file. Cargo skips the files named here while they are \
         missing.\ninclude = {}\n",
        toml_edit::Value::Array(list).to_string().trim()
    )
}

/// What to change so that the config file at `path` (`doc`) includes `files` through its
/// [`INCLUDE_FILE`]. The user's own entries stay, and `[[include]]` keeps its form.
fn include_edit(path: &Path, doc: &toml_edit::DocumentMut, files: &[String]) -> Edit {
    let file = include_file(path);
    let text = include_text(files);
    let name = file.display().to_string();
    let ours = match doc.get(INCLUDE) {
        Some(toml_edit::Item::ArrayOfTables(_)) => {
            let mut t = toml_edit::InlineTable::new();
            t.insert("path", name.as_str().into());
            toml_edit::Value::InlineTable(t)
        }
        _ => name.as_str().into(),
    };
    let mut list = toml_edit::Array::new();
    let mut named = false;
    for v in include_entries(doc) {
        let mut v = if !is_our_include(path, &v) {
            v
        } else if named {
            continue;
        } else {
            named = true;
            ours.clone()
        };
        v.decor_mut().clear();
        list.push_formatted(v);
    }
    if !named {
        list.push_formatted(ours);
    }
    list.fmt();
    let wanted = toml_edit::Value::Array(list);
    let from = get_toml(doc, INCLUDE);
    let to = match (&from, doc.get(INCLUDE).and_then(item_value)) {
        // As wanted already, however it is laid out.
        (Some(f), Some(now)) if same_value(&now, &wanted) => f.clone(),
        _ => wanted.to_string().trim().to_string(),
    };
    if from.as_ref() == Some(&to) && std::fs::read_to_string(&file).is_ok_and(|t| t == text) {
        return Edit::Present;
    }
    Edit::Include {
        file,
        text,
        from,
        to,
        named,
    }
}

/// What to change so that a cargo run reading the config file at `path` reads `file` too, if it
/// is there (a storage drive may be unplugged): included from [`INCLUDE_FILE`], which `path`
/// includes. What an earlier setup had `path` include itself moves there. [`Edit::Present`]:
/// all of it is so already.
pub fn include_plan(path: &Path, file: &Path) -> io::Result<Edit> {
    let doc = read(path)?.1;
    let mut files = our_includes(path, &doc);
    let want = file.display().to_string();
    if !files.contains(&want) {
        files.push(want);
    }
    Ok(include_edit(path, &doc, &files))
}

/// What to change so that `new` is included in place of `old` (the storage folder moved), if
/// mmrc has the config file at `path` include that; else [`Edit::Present`].
pub fn include_switch_plan(path: &Path, old: &Path, new: &Path) -> io::Result<Edit> {
    let doc = read(path)?.1;
    let (old, new) = (old.display().to_string(), new.display().to_string());
    let mut files = our_includes(path, &doc);
    let Some(i) = files.iter().position(|f| *f == old) else {
        return Ok(Edit::Present);
    };
    if files.contains(&new) {
        files.remove(i);
    } else {
        files[i] = new;
    }
    Ok(include_edit(path, &doc, &files))
}

/// `doc`, the config file at `path`, without mmrc's entries in its `include`: whether there
/// were any.
fn remove_our_includes(path: &Path, doc: &mut toml_edit::DocumentMut) -> io::Result<bool> {
    let entries = include_entries(doc);
    let mut list = toml_edit::Array::new();
    for v in entries.iter().filter(|v| !is_our_include(path, v)) {
        let mut v = v.clone();
        v.decor_mut().clear();
        list.push_formatted(v);
    }
    if list.len() == entries.len() {
        return Ok(false);
    }
    if list.is_empty() {
        remove(doc, INCLUDE);
    } else {
        list.fmt();
        set(doc, INCLUDE, toml_edit::Value::Array(list))?;
    }
    Ok(true)
}

/// Remove the [`INCLUDE_FILE`] of the config file at `path`, unless that still includes it.
fn drop_include_file(path: &Path) -> io::Result<()> {
    let file = include_file(path);
    let doc = read(path)?.1;
    if include_entries(&doc)
        .iter()
        .any(|v| include_names(v, &file))
    {
        return Ok(());
    }
    match std::fs::remove_file(&file) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// `build.build-dir` as the config file at `path` sets it itself (it wins over
/// what that file includes), if it does.
pub fn own_build_dir(path: &Path) -> Option<String> {
    get(&read(path).ok()?.1, "build.build-dir")
}

/// `YYYYMMDD-HHMMSS`, local time, now.
fn stamp() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs()) as i64;
    let Some(t) = crate::sys::local_time(now) else {
        return format!("{now}");
    };
    format!(
        "{:04}{:02}{:02}-{:02}{:02}{:02}",
        t.year, t.month, t.day, t.hour, t.minute, t.second
    )
}

/// Write `edits` (`Set`, and the `Conflict`s the user agreed to replace) into the file at
/// `path`, keeping everything else byte for byte. The file, if it existed, is first copied to
/// `<path>.mmrc-<YYYYMMDD-HHMMSS>`: that copy is returned. Nothing to write: `Ok(None)`
/// and the file untouched. An [`INCLUDE_FILE`] is written before the config names it: cargo
/// fails on an include that is not there.
pub fn apply(path: &Path, edits: &[&Edit]) -> io::Result<Option<PathBuf>> {
    let (text, doc) = read(path)?;
    match edited(doc, edits)? {
        Some(doc) => write(path, text.as_deref(), &doc.to_string()),
        None => Ok(None),
    }
}

/// `new` written over `old`, the text of the file at `path`, after a copy of it ([`apply`]).
fn write(path: &Path, old: Option<&str>, new: &str) -> io::Result<Option<PathBuf>> {
    let backup = old.map(|t| backup(path, t)).transpose()?;
    replace(path, new)?;
    Ok(backup)
}

/// `doc` with `edits` made, and the [`INCLUDE_FILE`] of one written. `None`: nothing to write.
fn edited(
    mut doc: toml_edit::DocumentMut,
    edits: &[&Edit],
) -> io::Result<Option<toml_edit::DocumentMut>> {
    let mut changed = false;
    let mut files = Vec::new();
    for e in edits {
        let (key, to) = match e {
            Edit::Present => continue,
            Edit::Remove { key, .. } => {
                remove(&mut doc, key);
                changed = true;
                continue;
            }
            Edit::Set { key, to, .. } => (*key, to),
            Edit::Conflict { key, ours, .. } => (*key, ours),
            Edit::Include {
                file,
                text,
                from,
                to,
                ..
            } => {
                files.push((file, text));
                if from.as_ref() == Some(to) {
                    continue;
                }
                (INCLUDE, to)
            }
        };
        set(&mut doc, key, typed(key, to)?)?;
        changed = true;
    }
    // Once every edit can be made: a refused one leaves no file behind.
    for (file, text) in files {
        replace(file, text)?;
    }
    Ok(changed.then_some(doc))
}

/// The mode of the file at `path` (behind symlinks), if there is one.
fn mode_of(path: &Path) -> Option<u32> {
    use crate::sys::fs::PermissionsExt;
    std::fs::metadata(path)
        .ok()
        .map(|m| m.permissions().mode() & 0o7777)
}

/// A new file at `path` holding `text`, created with `mode` (the umask still applies), so a
/// copy of a private file is never readable by others, not even for a moment.
fn create_with(path: &Path, text: &str, mode: Option<u32>) -> io::Result<()> {
    use crate::sys::fs::OpenOptionsExt;
    use std::io::Write;
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create_new(true);
    if let Some(m) = mode {
        o.mode(m);
    }
    let mut f = o.open(path)?;
    f.write_all(text.as_bytes())?;
    if let Some(m) = mode {
        // `mode` at create is masked by the umask; the copy gets exactly the source's.
        crate::sys::fs::set_file_mode(&f, m)?;
    }
    f.sync_all()
}

/// `<path>.mmrc-<YYYYMMDD-HHMMSS>` (`-2`, `-3`... if taken) holding `text`, with the mode
/// of the file at `path` (a 0600 config with a registry token stays private).
pub(crate) fn backup(path: &Path, text: &str) -> io::Result<PathBuf> {
    let mode = mode_of(path);
    let base = format!("{}.mmrc-{}", path.display(), stamp());
    let mut b = PathBuf::from(&base);
    let mut n = 1;
    loop {
        match create_with(&b, text, mode) {
            Ok(()) => return Ok(b),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                n += 1;
                b = PathBuf::from(format!("{base}-{n}"));
            }
            Err(e) => return Err(e),
        }
    }
}

/// The file at `path` replaced whole by `text`: behind any symlink (a dotfiles checkout), by a
/// rename, keeping its mode. A missing file is created (and its dir).
pub(crate) fn replace(path: &Path, text: &str) -> io::Result<()> {
    let real = match std::fs::canonicalize(path) {
        Ok(r) => r,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir)?;
            }
            path.to_path_buf()
        }
        Err(e) => return Err(e),
    };
    let name = real
        .file_name()
        .map_or_else(|| "config".into(), |n| n.to_string_lossy().into_owned());
    let tmp = real.with_file_name(format!(".{name}.mmrc-tmp-{}", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    let res = create_with(&tmp, text, mode_of(&real)).and_then(|()| std::fs::rename(&tmp, &real));
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

/// The `build.rustc-wrapper` of `<cargo_home>`'s config file, as written (drift: the daemon
/// compares it with its own binary).
pub fn configured_wrapper(cargo_home: &Path) -> Option<PathBuf> {
    let (_, doc) = read(&config_path(cargo_home)).ok()?;
    get(&doc, WRAPPER)
        .filter(|w| !w.is_empty())
        .map(PathBuf::from)
}

/// The `build.rustc` of `<cargo_home>`'s config file, as written.
pub fn configured_rustc(cargo_home: &Path) -> Option<PathBuf> {
    let (_, doc) = read(&config_path(cargo_home)).ok()?;
    get(&doc, RUSTC)
        .filter(|w| !w.is_empty())
        .map(PathBuf::from)
}

/// The `build.rustdoc` of `<cargo_home>`'s config file, as written.
pub fn configured_rustdoc(cargo_home: &Path) -> Option<PathBuf> {
    let (_, doc) = read(&config_path(cargo_home)).ok()?;
    get(&doc, RUSTDOC)
        .filter(|w| !w.is_empty())
        .map(PathBuf::from)
}

// ---- Per invocation: the runner and rustdoc as `--config` ----

/// The config files cargo reads in `cwd`, highest precedence first: the one of `.cargo/` in
/// `cwd` and each ancestor ([`config_file_in`]), then `<cargo_home>`'s (each file once), which
/// cargo takes relative to `cwd`.
pub fn config_chain(cwd: &Path, cargo_home: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = Vec::new();
    let dirs = cwd
        .ancestors()
        .map(|d| d.join(".cargo"))
        .chain([cwd.join(cargo_home)]);
    for f in dirs.filter_map(|d| config_file_in(&d)) {
        if !v.contains(&f) {
            v.push(f);
        }
    }
    v
}

/// Who sets a key mmrc would otherwise add.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// A config file in cargo's chain.
    File(PathBuf),
    /// An environment variable.
    Env(String),
    /// A `--config` argument of this invocation.
    Arg(String),
}

impl std::fmt::Display for Source {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Source::File(p) => write!(f, "{}", p.display()),
            Source::Env(k) => write!(f, "environment {k}"),
            Source::Arg(a) => write!(f, "--config {a}"),
        }
    }
}

/// What mmrc does to one cargo invocation (the shim, `mmrc cargo`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Invocation {
    /// The rustc wrapper in force is not mmrc (`wrapper`, set by `from`; empty: none): the
    /// real cargo runs untouched.
    Foreign { wrapper: String, from: Source },
    /// mmrc's runner and rustdoc are added unless set (`Some`: by whom). `wrapper`: some
    /// config or variable already names mmrc as the rustc wrapper.
    Admit {
        runner: Option<Source>,
        rustdoc: Option<Source>,
        wrapper: bool,
    },
}

/// The values of `--config` among cargo's own arguments in `args` ([`crate::fetch::own`]).
fn config_values(args: &[std::ffi::OsString]) -> Vec<String> {
    let mut v = Vec::new();
    let mut it = crate::fetch::own(args).iter().map(|a| a.to_string_lossy());
    while let Some(a) = it.next() {
        if a == "--config" {
            if let Some(x) = it.next() {
                v.push(x.into_owned());
            }
        } else if let Some(x) = a.strip_prefix("--config=") {
            v.push(x.to_string());
        }
    }
    v
}

/// One `--config` value as documents, highest precedence first: `KEY=VALUE`, else a file
/// (relative to `cwd`) with those it includes ([`with_includes`]), each with its path.
fn config_value_docs(v: &str, cwd: &Path) -> Vec<(Option<PathBuf>, toml_edit::DocumentMut)> {
    if let Ok(d) = v.parse::<toml_edit::DocumentMut>()
        && !d.as_table().is_empty()
    {
        return vec![(None, d)];
    }
    with_includes(&cwd.join(v))
        .into_iter()
        .map(|(f, d)| (Some(f), d))
        .collect()
}

/// Cargo's own subcommands, which an alias can't replace (its short ones, `t` for `test`, it
/// can).
const CARGO_COMMANDS: &[&str] = &[
    "add",
    "bench",
    "build",
    "check",
    "clean",
    "config",
    "doc",
    "fetch",
    "fix",
    "generate-lockfile",
    "help",
    "info",
    "init",
    "install",
    "locate-project",
    "login",
    "logout",
    "metadata",
    "new",
    "owner",
    "package",
    "pkgid",
    "publish",
    "remove",
    "report",
    "run",
    "rustc",
    "rustdoc",
    "search",
    "test",
    "tree",
    "uninstall",
    "update",
    "vendor",
    "verify-project",
    "version",
    "yank",
];

/// `cargo <args>` run in `cwd`, with an alias written out as cargo does (`xtask` as `run
/// --package xtask --`): from `--config`, `CARGO_ALIAS_<NAME>` or the config files, one leading
/// to another too. As given if its subcommand is no alias, or one that never ends.
pub fn without_alias(
    args: &[std::ffi::OsString],
    cwd: &Path,
    getenv: &dyn Fn(&str) -> Option<std::ffi::OsString>,
) -> Vec<std::ffi::OsString> {
    let mut out = args.to_vec();
    let mut docs = None;
    for _ in 0..8 {
        let Some((at, name)) = crate::fetch::subcommand(&out) else {
            return out;
        };
        if CARGO_COMMANDS.contains(&name) {
            return out;
        }
        let (from_args, files) = docs.get_or_insert_with(|| {
            let from_args: Vec<_> = config_values(args)
                .iter()
                .rev()
                .flat_map(|v| config_value_docs(v, cwd))
                .map(|(_, d)| d)
                .collect();
            let files: Vec<_> = config_chain(cwd, &cargo_home(getenv))
                .iter()
                .flat_map(|f| with_includes(f))
                .map(|(_, d)| d)
                .collect();
            (from_args, files)
        });
        let find = |docs: &[toml_edit::DocumentMut]| {
            docs.iter()
                .find_map(|d| words(d.get("alias")?.as_table_like()?.get(name)?))
        };
        let var = format!("CARGO_ALIAS_{}", name.to_uppercase().replace('-', "_"));
        let alias = find(from_args)
            .or_else(|| Some(split_words(getenv(&var)?.to_str()?)))
            .or_else(|| find(files));
        let Some(alias) = alias.filter(|a| !a.is_empty()) else {
            return out;
        };
        out.splice(at..=at, alias.into_iter().map(Into::into));
    }
    args.to_vec()
}

fn split_words(s: &str) -> Vec<String> {
    s.split_whitespace().map(str::to_string).collect()
}

/// An alias's words: a string split at blanks, or a list.
fn words(v: &toml_edit::Item) -> Option<Vec<String>> {
    match v.as_str() {
        Some(s) => Some(split_words(s)),
        None => v
            .as_array()?
            .iter()
            .map(|w| w.as_str().map(str::to_string))
            .collect(),
    }
}

/// The config file `file` and every file it includes (cargo's `include`: strings or `{ path,
/// optional }` tables, relative to the including file's dir, nested), highest precedence
/// first, as cargo merges them: a file over what it includes, a later include over an earlier
/// one (a runner or wrapper set in an included file is the project's own). Files that can't
/// be read, and files met before (a cycle, which cargo refuses), are left out.
pub(crate) fn with_includes(file: &Path) -> Vec<(PathBuf, toml_edit::DocumentMut)> {
    type Docs = Vec<(PathBuf, toml_edit::DocumentMut)>;
    fn go(file: &Path, seen: &mut Vec<PathBuf>, out: &mut Docs) {
        let id = file.canonicalize().unwrap_or_else(|_| file.to_path_buf());
        if seen.contains(&id) {
            return;
        }
        seen.push(id);
        let Ok((Some(_), doc)) = read(file) else {
            return;
        };
        let dir = file.parent().unwrap_or(Path::new(""));
        let included: Vec<PathBuf> = match doc.get("include") {
            Some(toml_edit::Item::Value(toml_edit::Value::String(p))) => vec![p.value().into()],
            Some(toml_edit::Item::Value(toml_edit::Value::Array(a))) => a
                .iter()
                .filter_map(|v| match v {
                    toml_edit::Value::String(p) => Some(p.value().into()),
                    toml_edit::Value::InlineTable(t) => t.get("path")?.as_str().map(Into::into),
                    _ => None,
                })
                .collect(),
            Some(toml_edit::Item::ArrayOfTables(a)) => a
                .iter()
                .filter_map(|t| t.get("path")?.as_str().map(Into::into))
                .collect(),
            _ => Vec::new(),
        };
        out.push((file.to_path_buf(), doc));
        for p in included.iter().rev() {
            go(&dir.join(p), seen, out);
        }
    }
    let mut out = Vec::new();
    go(file, &mut Vec::new(), &mut out);
    out
}

/// Whether `doc` sets a runner for this machine's own target: `target.<host>`, or a
/// `target.'cfg(..)'` that may hold here ([`may_hold_here`]), which [`runner_key`] would beat.
fn sets_runner(doc: &toml_edit::DocumentMut) -> bool {
    let host = crate::remote::server::host_triple();
    let here = |name: &str| {
        let cfg = name.trim().strip_prefix("cfg(");
        match cfg.and_then(|c| c.strip_suffix(')')) {
            Some(cfg) => may_hold_here(cfg),
            None => name == host,
        }
    };
    doc.get("target")
        .and_then(toml_edit::Item::as_table_like)
        .is_some_and(|t| {
            t.iter().any(|(name, v)| {
                v.as_table_like().is_some_and(|t| t.get("runner").is_some()) && here(name)
            })
        })
}

/// Whether the `cfg(..)` expression `e` may hold for this machine's own target: always, unless
/// it names only what is known without asking rustc (the system and the processor) and is false.
fn may_hold_here(e: &str) -> bool {
    use std::env::consts::{ARCH, FAMILY, OS};
    const KNOWN: &[&str] = &[
        "all",
        "any",
        "not",
        "unix",
        "windows",
        "target_family",
        "target_os",
        "target_arch",
        "target_pointer_width",
        "target_endian",
    ];
    // Every second part is in quotes.
    let known = (e.split('"').step_by(2))
        .flat_map(|p| p.split(|c: char| !(c.is_alphanumeric() || c == '_')))
        .all(|w| w.is_empty() || KNOWN.contains(&w));
    let endian = if cfg!(target_endian = "big") {
        "big"
    } else {
        "little"
    };
    let cfgs = [
        FAMILY.to_string(),
        format!("target_family=\"{FAMILY}\""),
        format!("target_os=\"{OS}\""),
        format!("target_arch=\"{ARCH}\""),
        format!("target_pointer_width=\"{}\"", usize::BITS),
        format!("target_endian=\"{endian}\""),
    ];
    !known || cfg_holds(e, &cfgs) != Some(false)
}

/// What `cargo <args>` run in `cwd` is configured with, highest precedence first: its
/// `--config`s, then the files of [`config_chain`], each with what it includes.
fn docs_of(
    args: &[std::ffi::OsString],
    cwd: &Path,
    cargo_home: &Path,
) -> Vec<(Source, toml_edit::DocumentMut)> {
    (docs_at(args, cwd, cargo_home).into_iter())
        .map(|(source, _, d)| (source, d))
        .collect()
}

/// A config with who gave it, and the file it is in (`None`: a `--config KEY=VALUE`).
type DocAt = (Source, Option<PathBuf>, toml_edit::DocumentMut);

/// [`docs_of`], each with its file.
fn docs_at(args: &[std::ffi::OsString], cwd: &Path, cargo_home: &Path) -> Vec<DocAt> {
    let mut docs: Vec<DocAt> = config_values(args)
        .into_iter()
        .rev()
        .flat_map(|v| {
            config_value_docs(&v, cwd)
                .into_iter()
                .map(move |(f, d)| (Source::Arg(v.clone()), f, d))
        })
        .collect();
    docs.extend(
        config_chain(cwd, cargo_home)
            .iter()
            .flat_map(|f| with_includes(f))
            .map(|(f, d)| (Source::File(f.clone()), Some(f), d)),
    );
    docs
}

/// Whether `cargo <args>` run in `cwd` builds the standard library itself (`-Z build-std`,
/// `CARGO_UNSTABLE_BUILD_STD`, `unstable.build-std` in a config): std's own dependencies are
/// then needed too, which the project's `Cargo.lock` does not name.
pub fn builds_std(
    args: &[std::ffi::OsString],
    cwd: &Path,
    getenv: &dyn Fn(&str) -> Option<std::ffi::OsString>,
) -> bool {
    let named = |z: &str| z.split('=').next() == Some("build-std");
    let mut it = crate::fetch::own(args).iter().map(|a| a.to_string_lossy());
    while let Some(a) = it.next() {
        let z = match a.strip_prefix("-Z") {
            Some("") => it.next(),
            Some(z) => Some(z.to_string().into()),
            None => None,
        };
        if z.is_some_and(|z| named(&z)) {
            return true;
        }
    }
    getenv("CARGO_UNSTABLE_BUILD_STD").is_some()
        || docs_of(args, cwd, &cargo_home(getenv))
            .iter()
            .any(|(_, d)| {
                d.get("unstable")
                    .and_then(toml_edit::Item::as_table_like)
                    .is_some_and(|t| t.contains_key("build-std"))
            })
}

/// `net.offline` as `cargo <args>` run in `cwd` reads it: from `--config` (a file it names and
/// what that includes too), else `CARGO_NET_OFFLINE`, else the config files. `Some(false)` also
/// for a value that is no boolean (cargo 1.100 takes exactly `true` and `false`, and rejects
/// others itself); `None`: not set.
pub fn net_offline(
    args: &[std::ffi::OsString],
    cwd: &Path,
    getenv: &dyn Fn(&str) -> Option<std::ffi::OsString>,
) -> Option<bool> {
    let docs = docs_of(args, cwd, &cargo_home(getenv));
    let set = |in_args: bool| {
        docs.iter()
            .filter(|(s, _)| matches!(s, Source::Arg(_)) == in_args)
            .find_map(|(_, d)| {
                let v = d.get("net")?.as_table_like()?.get("offline")?;
                Some(v.as_bool().unwrap_or(false))
            })
    };
    set(true)
        .or_else(|| getenv("CARGO_NET_OFFLINE").map(|v| v == "true"))
        .or_else(|| set(false))
}

/// Whether a config of `cargo <args>` run in `cwd` says where it builds (`build.target-dir`,
/// `build.build-dir`).
pub fn sets_build_place(
    args: &[std::ffi::OsString],
    cwd: &Path,
    getenv: &dyn Fn(&str) -> Option<std::ffi::OsString>,
) -> bool {
    docs_of(args, cwd, &cargo_home(getenv))
        .iter()
        .any(|(_, d)| get(d, "build.target-dir").is_some() || get(d, "build.build-dir").is_some())
}

/// Whether a config of `cargo <args>` run in `cwd` says whose features count
/// (`resolver.feature-unification`) or for what platform it builds (`build.target`), or has
/// `[unstable]` settings, which a stable cargo ignores until it is told it is a nightly one.
pub fn keeps_its_features(
    args: &[std::ffi::OsString],
    cwd: &Path,
    getenv: &dyn Fn(&str) -> Option<std::ffi::OsString>,
) -> bool {
    let has = |d: &toml_edit::DocumentMut, table: &str, key: &str| {
        (d.get(table).and_then(toml_edit::Item::as_table_like)).is_some_and(|t| t.contains_key(key))
    };
    docs_of(args, cwd, &cargo_home(getenv))
        .iter()
        .any(|(_, d)| {
            has(d, "resolver", "feature-unification")
                || has(d, "build", "target")
                || d.contains_key("unstable")
        })
}

/// The targets a config of `cargo <args>` run in `cwd` builds for (`build.target`), if one says.
pub fn build_targets(
    args: &[std::ffi::OsString],
    cwd: &Path,
    getenv: &dyn Fn(&str) -> Option<std::ffi::OsString>,
) -> Vec<String> {
    let target = |d: &toml_edit::DocumentMut| {
        let t = d.get("build")?.as_table_like()?.get("target")?;
        match t.as_str() {
            Some(t) => Some(vec![t.to_string()]),
            None => words(t),
        }
    };
    (docs_of(args, cwd, &cargo_home(getenv)).iter())
        .find_map(|(_, d)| target(d))
        .unwrap_or_default()
}

/// The program `target.<target>.<key>` (a linker, a runner) of the config files cargo reads in
/// `cwd`.
pub fn target_key(cwd: &Path, target: &str, key: &str) -> Option<String> {
    target_key_of(&[], cwd, target, key)
}

/// [`target_key`] for `cargo <args>`, whose `--config`s count too; else that of a
/// `target.'cfg(..)'` that holds for `target`. A relative path is taken as cargo takes it
/// ([`program_at`]).
pub(crate) fn target_key_of(
    args: &[std::ffi::OsString],
    cwd: &Path,
    target: &str,
    key: &str,
) -> Option<String> {
    let docs = docs_at(args, cwd, &cargo_home(&|k| std::env::var_os(k)));
    let named = |file: &Option<PathBuf>, t: &toml_edit::Item| {
        let v = t.as_table_like()?.get(key)?;
        // A runner may have arguments; a linker is a path, blanks and all.
        let program = match v.as_str().filter(|_| key == "linker") {
            Some(path) => path.to_string(),
            None => words(v)?.into_iter().next()?,
        };
        Some(program_at(&program, file.as_deref(), cwd))
    };
    let exact = |(_, file, d): &DocAt| named(file, d.get("target")?.as_table_like()?.get(target)?);
    if let Some(p) = docs.iter().find_map(exact) {
        return Some(p);
    }
    let mut cfgs = None;
    docs.iter().find_map(|(_, file, d)| {
        let tables = d.get("target")?.as_table_like()?;
        tables.iter().find_map(|(name, t)| {
            let cfg = name.trim().strip_prefix("cfg(")?.strip_suffix(')')?;
            let program = named(file, t)?;
            let cfgs = cfgs.get_or_insert_with(|| {
                cfgs_of(
                    &rustc_of(&docs, cwd, &|k| std::env::var_os(k)),
                    args,
                    cwd,
                    target,
                )
            });
            (cfg_holds(cfg, cfgs) == Some(true)).then_some(program)
        })
    })
}

/// Program `p` of the config file `file` (`None`: of a variable or a `--config KEY=VALUE`) as
/// cargo run in `cwd` takes it: a name is looked up on `PATH`, a relative path starts at the dir
/// that holds the file's, else at `cwd`.
pub(crate) fn program_at(p: &str, file: Option<&Path>, cwd: &Path) -> String {
    if !p.contains(std::path::is_separator) {
        return p.to_string();
    }
    let dir = match file {
        Some(f) => f.parent().and_then(Path::parent),
        None => Some(cwd),
    };
    dir.map_or(p.to_string(), |d| d.join(p).display().to_string())
}

/// The rustc that cargo run in `cwd` with `docs` runs: `RUSTC`, else `build.rustc` (of a
/// `--config`, `CARGO_BUILD_RUSTC`, a file), else the one on `PATH`.
fn rustc_of(
    docs: &[DocAt],
    cwd: &Path,
    getenv: &dyn Fn(&str) -> Option<std::ffi::OsString>,
) -> String {
    let var = |k: &str| {
        let v = getenv(k)?.into_string().ok().filter(|v| !v.is_empty())?;
        Some(program_at(&v, None, cwd))
    };
    let set = |in_args: bool| {
        docs.iter()
            .filter(|(s, ..)| matches!(s, Source::Arg(_)) == in_args)
            .find_map(|(_, f, d)| Some(program_at(&get(d, RUSTC)?, f.as_deref(), cwd)))
    };
    var("RUSTC")
        .or_else(|| set(true))
        .or_else(|| var("CARGO_BUILD_RUSTC"))
        .or_else(|| set(false))
        .unwrap_or_else(|| "rustc".into())
}

/// What `rustc` run in `cwd` for `cargo <args>` (which may name a toolchain) says `target` is
/// (`unix`, `target_os="linux"`); empty if it can't say.
fn cfgs_of(rustc: &str, args: &[std::ffi::OsString], cwd: &Path, target: &str) -> Vec<String> {
    let mut c = std::process::Command::new(rustc);
    if let Some(t) = (args.first()).and_then(|a| a.to_str()?.strip_prefix('+')) {
        c.env("RUSTUP_TOOLCHAIN", t);
    }
    let out = c
        .args(["--print", "cfg", "--target", target])
        .current_dir(cwd)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output();
    let text = out.map(|o| String::from_utf8_lossy(&o.stdout).into_owned());
    text.unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

/// Whether the `cfg(..)` expression `e` holds where rustc has `cfgs` set. `None`: it can't be
/// read.
fn cfg_holds(e: &str, cfgs: &[String]) -> Option<bool> {
    let e = e.trim();
    let within = |name: &str| {
        let list = e.strip_prefix(name)?.trim_start();
        list.strip_prefix('(')?.strip_suffix(')')
    };
    // The parts between the commas that are in no parentheses or quotes of their own.
    let parts = |list: &str| -> Option<Vec<bool>> {
        let (mut depth, mut quoted) = (0i32, false);
        let split = list.split(|c: char| {
            match c {
                '"' => quoted = !quoted,
                '(' if !quoted => depth += 1,
                ')' if !quoted => depth -= 1,
                _ => {}
            }
            c == ',' && depth == 0 && !quoted
        });
        split
            .filter(|p| !p.trim().is_empty())
            .map(|p| cfg_holds(p, cfgs))
            .collect()
    };
    if let Some(list) = within("not") {
        return Some(!*parts(list)?.first()?);
    }
    if let Some(list) = within("all") {
        return Some(parts(list)?.into_iter().all(|p| p));
    }
    if let Some(list) = within("any") {
        return Some(parts(list)?.into_iter().any(|p| p));
    }
    if e.is_empty() || e.contains(['(', ')']) {
        return None;
    }
    let want = match e.split_once('=') {
        Some((k, v)) => format!("{}={}", k.trim(), v.trim()),
        None => e.to_string(),
    };
    Some(cfgs.contains(&want))
}

/// The variable cargo reads `target.<target>.<key>` from.
pub fn target_var(target: &str, key: &str) -> String {
    let t = target.to_uppercase().replace(['-', '.'], "_");
    format!("CARGO_TARGET_{t}_{key}")
}

/// What mmrc does to `cargo <args>` run in `cwd` with environment `env` (cargo's own
/// precedence: `RUSTC_WRAPPER` and `RUSTDOC` first, then `--config`, `CARGO_*` variables, and
/// the config files of [`config_chain`]).
pub fn invocation(
    args: &[std::ffi::OsString],
    cwd: &Path,
    env: &[(std::ffi::OsString, std::ffi::OsString)],
) -> Invocation {
    let var = |k: &str| {
        env.iter()
            .rev()
            .find(|(n, _)| n == k)
            .map(|(_, v)| v.to_string_lossy().into_owned())
    };
    let docs = docs_of(args, cwd, &cargo_home(&|k| var(k).map(Into::into)));
    let in_docs = |key: &str| {
        docs.iter()
            .find_map(|(src, d)| get(d, key).map(|v| (v, src.clone())))
    };
    let wrapper = var("RUSTC_WRAPPER")
        .map(|v| (v, Source::Env("RUSTC_WRAPPER".into())))
        .or_else(|| {
            let mut arg = docs
                .iter()
                .take_while(|(s, _)| matches!(s, Source::Arg(_)))
                .find_map(|(src, d)| get(d, WRAPPER).map(|v| (v, src.clone())));
            if arg.is_none() {
                arg = var("CARGO_BUILD_RUSTC_WRAPPER")
                    .map(|v| (v, Source::Env("CARGO_BUILD_RUSTC_WRAPPER".into())));
            }
            arg.or_else(|| in_docs(WRAPPER))
        });
    let ours = |w: &str| crate::sys::fs::is_program_named(Path::new(w), "mmrc");
    if let Some((w, from)) = &wrapper
        && !ours(w)
    {
        return Invocation::Foreign {
            wrapper: w.clone(),
            from: from.clone(),
        };
    }
    let own = target_var(&crate::remote::server::host_triple(), "RUNNER");
    let runner_var = var(&own).map(|_| Source::Env(own));
    let runner = runner_var.or_else(|| {
        docs.iter()
            .find(|(_, d)| sets_runner(d))
            .map(|(src, _)| src.clone())
    });
    let rustdoc = ["RUSTDOC", "CARGO_BUILD_RUSTDOC"]
        .into_iter()
        .find(|k| var(k).is_some())
        .map(|k| Source::Env(k.into()))
        .or_else(|| in_docs(RUSTDOC).map(|(_, src)| src));
    Invocation::Admit {
        runner,
        rustdoc,
        wrapper: wrapper.is_some(),
    }
}

impl Invocation {
    /// The `--config` arguments to add: the runner `mmrc run` (`mmrc`, absolute) and
    /// `build.rustdoc` = `rustdoc` (the link), each unless set or unavailable (`None`).
    pub fn config_args(
        &self,
        mmrc: Option<&Path>,
        rustdoc: Option<&Path>,
    ) -> Vec<std::ffi::OsString> {
        let Invocation::Admit {
            runner: set_runner,
            rustdoc: set_rustdoc,
            ..
        } = self
        else {
            return Vec::new();
        };
        let mut v = Vec::new();
        if set_runner.is_none()
            && let Some(rf) = mmrc
        {
            let want = [rf.display().to_string(), "run".to_string()];
            let arr = toml_edit::Value::from(toml_edit::Array::from_iter(want.iter()));
            v.push("--config".into());
            v.push(format!("{}={arr}", runner_key()).into());
        }
        if set_rustdoc.is_none()
            && let Some(d) = rustdoc
        {
            let s = toml_edit::Value::from(d.display().to_string());
            v.push("--config".into());
            v.push(format!("{RUSTDOC}={s}").into());
        }
        v
    }
}

/// `args` with `extra` (`--config`s) before the run's own, so that a later one of the user's
/// wins: first, after a leading `+toolchain`, or right after the subcommand of a run with a
/// `--config` behind it, where cargo ignores those in front.
pub fn with_config_args(
    args: &[std::ffi::OsString],
    extra: &[std::ffi::OsString],
) -> Vec<std::ffi::OsString> {
    let toolchain = usize::from(
        args.first()
            .and_then(|a| a.to_str())
            .is_some_and(|a| a.starts_with('+')),
    );
    let at = crate::fetch::config_after_subcommand(args).unwrap_or(toolchain);
    let mut v = args[..at].to_vec();
    v.extend_from_slice(extra);
    v.extend_from_slice(&args[at..]);
    v
}

/// The rustdoc link the shim names (`~/.mmrc/bin/mmrc-rustdoc`), if it is there.
pub fn rustdoc_link() -> Option<PathBuf> {
    let l = crate::activation::link_in(
        &crate::activation::bin_dir(),
        crate::cli::rustdoc::RUSTDOC_LINK,
    );
    std::fs::metadata(&l)
        .is_ok_and(|m| m.is_file())
        .then_some(l)
}

/// `<state dir>/<RECORD_FILE>`: what `mmrc setup` wrote into cargo config files, so
/// `mmrc uninstall` can take it out again ([`plan_undo`]).
pub const RECORD_FILE: &str = "cargo-config-record.toml";

/// The record of the config files setup wrote.
#[derive(Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct RecordFile {
    #[serde(default)]
    file: Vec<Record>,
}

/// What setup wrote into one config file.
#[derive(Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct Record {
    path: PathBuf,
    /// The file before setup first wrote it (absent: there was none). Valid while `exact`.
    original: Option<String>,
    /// Every write since `original` was setup's own, starting from the text setup had left:
    /// putting `original` back undoes exactly setup's writes.
    exact: bool,
    /// The file as setup last wrote it.
    written: String,
    /// The keys setup wrote.
    keys: Vec<KeyRecord>,
}

/// One key setup wrote: its value (TOML) and the value before setup's first write of it.
#[derive(Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct KeyRecord {
    key: String,
    ours: String,
    previous: Option<String>,
}

/// [`apply`], recorded in `record` (see [`RECORD_FILE`]). The second result is the record's
/// write: the config may be written while its record is not. The record goes first, so a setup
/// killed between the two never leaves a config whose earlier values nothing remembers.
pub fn apply_recorded(
    path: &Path,
    edits: &[&Edit],
    record: &Path,
) -> io::Result<(Option<PathBuf>, io::Result<()>)> {
    let (before, before_doc) = read(path)?;
    let mut file = load_record(record, true)?;
    let Some(after_doc) = edited(before_doc.clone(), edits)? else {
        return Ok((None, Ok(())));
    };
    let after = after_doc.to_string();
    if before.as_deref() == Some(after.as_str()) {
        return Ok((None, Ok(())));
    }
    let old = before.clone();
    let new = after.clone();
    let i = match file.file.iter().position(|r| r.path == path) {
        Some(i) => {
            let r = &mut file.file[i];
            // A write that starts from a text setup had not left: `original` no longer
            // undoes exactly setup's writes (unless it is `original`: the write recorded last
            // was never made).
            if before.as_deref() != Some(r.written.as_str()) && !(r.exact && before == r.original) {
                r.exact = false;
                r.original = None;
            }
            i
        }
        None => {
            // With an include of mmrc's in it already (a record that was lost), it is not
            // what was there before setup.
            let exact = !include_entries(&before_doc)
                .iter()
                .any(|v| is_our_include(path, v));
            file.file.push(Record {
                path: path.to_path_buf(),
                exact,
                original: before.filter(|_| exact),
                written: String::new(),
                keys: Vec::new(),
            });
            file.file.len() - 1
        }
    };
    let r = &mut file.file[i];
    r.written = after;
    for e in edits {
        let key = match e {
            Edit::Present | Edit::Remove { .. } => continue,
            Edit::Set { key, .. } | Edit::Conflict { key, .. } => *key,
            Edit::Include { .. } => INCLUDE,
        };
        let Some(ours) = get_toml(&after_doc, key) else {
            continue;
        };
        match r.keys.iter_mut().find(|k| k.key == key) {
            // Taken out by its entries ([`remove_our_includes`]), not by what was there before.
            Some(k) if key == INCLUDE => k.ours = ours,
            // Changed by the user since setup's last write, and replaced now:
            // undoing puts back what was replaced, the user's latest value.
            Some(k) => {
                let replaced = get_toml(&before_doc, key);
                if replaced.as_deref() != Some(k.ours.as_str()) {
                    k.previous = replaced;
                }
                k.ours = ours;
            }
            None => r.keys.push(KeyRecord {
                key: key.to_string(),
                ours,
                previous: get_toml(&before_doc, key),
            }),
        }
    }
    let recorded = save_record(record, &file);
    Ok((write(path, old.as_deref(), &new)?, recorded))
}

/// The keys setup wrote into the config file at `path`, as `record` has them; `None` when
/// setup never wrote that file.
pub fn recorded_keys(record: &Path, path: &Path) -> io::Result<Option<Vec<String>>> {
    let file = load_record(record, false)?;
    Ok(file
        .file
        .into_iter()
        .find(|r| r.path == path)
        .map(|r| r.keys.into_iter().map(|k| k.key).collect()))
}

fn load_record(record: &Path, set_aside: bool) -> io::Result<RecordFile> {
    load_or_set_aside(record, set_aside)
}

/// The TOML file at `path` (none: the default). One that can't be parsed is set aside as
/// `<path>.corrupt-<YYYYMMDD-HHMMSS>` (only with `set_aside`: a dry run writes nothing), with
/// a warning, and the default returned: a damaged record never stops setup.
pub(crate) fn load_or_set_aside<T: Default + serde::de::DeserializeOwned>(
    path: &Path,
    set_aside: bool,
) -> io::Result<T> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(T::default()),
        Err(e) => return Err(e),
    };
    match toml::from_str(&text) {
        Ok(v) => Ok(v),
        Err(e) if !set_aside => {
            eprintln!(
                "mmrc: {} could not be read ({}); a run that is not a dry run sets it aside",
                path.display(),
                e.message()
            );
            Ok(T::default())
        }
        Err(e) => {
            let aside = PathBuf::from(format!("{}.corrupt-{}", path.display(), stamp()));
            std::fs::rename(path, &aside)?;
            eprintln!(
                "mmrc: {} could not be read ({}); set aside as {}",
                path.display(),
                e.message(),
                aside.display()
            );
            tracing::warn!("{} set aside as {}: {e}", path.display(), aside.display());
            Ok(T::default())
        }
    }
}

/// `file` to `record` (by a rename); none left: the record removed.
fn save_record(record: &Path, file: &RecordFile) -> io::Result<()> {
    if file.file.is_empty() {
        return match std::fs::remove_file(record) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        };
    }
    let text = toml::to_string(file).map_err(io::Error::other)?;
    if let Some(dir) = record.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = record.with_file_name(format!(
        ".{}.tmp-{}",
        record
            .file_name()
            .map_or_else(|| RECORD_FILE.into(), |n| n.to_string_lossy()),
        std::process::id()
    ));
    let _ = std::fs::remove_file(&tmp);
    create_with(&tmp, &text, Some(0o600)).and_then(|()| std::fs::rename(&tmp, record))
}

/// The value at dotted `key`, as TOML (`"/x"`, `false`, `9`).
fn get_toml(doc: &toml_edit::DocumentMut, key: &str) -> Option<String> {
    let mut parts: Vec<&str> = key.split('.').collect();
    let last = parts.pop()?;
    let mut t: &dyn toml_edit::TableLike = doc.as_table();
    for p in parts {
        t = t.get(p)?.as_table_like()?;
    }
    let mut v = item_value(t.get(last)?)?;
    v.decor_mut().clear();
    Some(v.to_string())
}

/// Take dotted `key` out of `doc`, and the tables on its way that it leaves empty.
fn remove(doc: &mut toml_edit::DocumentMut, key: &str) {
    fn go(t: &mut dyn toml_edit::TableLike, parts: &[&str]) {
        match parts {
            [] => {}
            [last] => {
                t.remove(last);
            }
            [first, rest @ ..] => {
                let Some(inner) = t
                    .get_mut(first)
                    .and_then(toml_edit::Item::as_table_like_mut)
                else {
                    return;
                };
                go(inner, rest);
                if inner.is_empty() {
                    t.remove(first);
                }
            }
        }
    }
    let parts: Vec<&str> = key.split('.').collect();
    go(doc.as_table_mut(), &parts);
}

/// `key = value`, as a line of the plan.
fn shown(key: &str, toml: &str) -> String {
    format!("{key} = {toml}")
}

/// How [`undo`] takes setup's settings out of one config file.
#[derive(Debug, PartialEq, Eq)]
pub enum UndoChange {
    /// The file as it was before setup wrote it (`None`: there was none, it is removed).
    Exact(Option<String>),
    /// Setup's keys taken out (the values before put back) of a file edited since: its text.
    Keys(String),
}

/// What [`undo`] does to one config file.
#[derive(Debug, PartialEq, Eq)]
pub struct Undo {
    pub path: PathBuf,
    pub change: UndoChange,
    /// What changes, a line each (`build.rustc-wrapper = "/x"`; `remove build.jobs = 9`).
    pub lines: Vec<String>,
    /// Setup's keys changed since setup wrote them: left as they are.
    pub kept: Vec<String>,
    /// The file as planned on: [`undo`] plans again if it is no longer this.
    seen: String,
}

/// What `mmrc uninstall` would change, from `record` (and without one, a mmrc
/// `build.rustc-wrapper` and mmrc's `build.rustc` in `<cargo_home>`'s config). Empty: nothing
/// of setup's is left.
/// A record that can't be read is set aside only with `set_aside` (not on a dry run).
pub fn plan_undo(record: &Path, cargo_home: &Path, set_aside: bool) -> io::Result<Vec<Undo>> {
    let file = load_record(record, set_aside)?;
    let mut undos = Vec::new();
    for r in &file.file {
        let (current, _) = read(&r.path)?;
        undos.extend(plan_one(Some(r), &r.path, current, true, record)?);
    }
    let path = config_path(cargo_home);
    if !file.file.iter().any(|r| r.path == path) {
        let (current, _) = read(&path)?;
        undos.extend(plan_one(None, &path, current, true, record)?);
    }
    Ok(undos)
}

/// The undo of the file at `path`, now `current`, from its record `r` (none: a mmrc
/// `build.rustc-wrapper` and mmrc's `build.rustc` only). `exact_ok`: the file may be put back
/// whole.
fn plan_one(
    r: Option<&Record>,
    path: &Path,
    current: Option<String>,
    exact_ok: bool,
    record: &Path,
) -> io::Result<Option<Undo>> {
    let Some(current) = current else {
        return Ok(None); // Removed since: nothing of setup's is left in it.
    };
    let mut doc = current.parse::<toml_edit::DocumentMut>().map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{}: {e}", path.display()),
        )
    })?;
    let mut lines = Vec::new();
    let mut kept = Vec::new();
    // By its entries, whatever else is there: the file they name goes ([`drop_include_file`]).
    let included = get_toml(&doc, INCLUDE);
    if remove_our_includes(path, &mut doc)? {
        lines.push(match get_toml(&doc, INCLUDE) {
            Some(rest) => shown(INCLUDE, &rest),
            None => format!("remove {}", shown(INCLUDE, &included.unwrap_or_default())),
        });
    }
    let Some(r) = r else {
        if let Some(w) = get(&doc, WRAPPER)
            && crate::sys::fs::is_program_named(Path::new(&w), "mmrc")
        {
            lines.push(format!(
                "remove {}",
                shown(WRAPPER, &get_toml(&doc, WRAPPER).unwrap_or(w))
            ));
            remove(&mut doc, WRAPPER);
        }
        if let Some(v) = get(&doc, RUSTC)
            && is_our_rustc(&v)
        {
            lines.push(format!(
                "remove {}",
                shown(RUSTC, &get_toml(&doc, RUSTC).unwrap_or(v))
            ));
            remove(&mut doc, RUSTC);
        }
        if lines.is_empty() {
            return Ok(None);
        }
        return Ok(Some(Undo {
            path: path.to_path_buf(),
            change: UndoChange::Keys(doc.to_string()),
            lines,
            kept,
            seen: current,
        }));
    };
    for k in r.keys.iter().filter(|k| k.key != INCLUDE) {
        let now = get_toml(&doc, &k.key);
        if now.as_deref() != Some(k.ours.as_str()) {
            if let Some(now) = now {
                kept.push(shown(&k.key, &now));
            }
            continue;
        }
        match &k.previous {
            Some(prev) => {
                lines.push(shown(&k.key, prev));
                let v = prev.parse::<toml_edit::Value>().map_err(|e| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("{}: {}: {e}", record.display(), k.key),
                    )
                })?;
                set(&mut doc, &k.key, v)?;
            }
            None => {
                lines.push(format!("remove {}", shown(&k.key, &k.ours)));
                remove(&mut doc, &k.key);
            }
        }
    }
    if lines.is_empty() {
        return Ok(None);
    }
    let change = if exact_ok && r.exact && current == r.written {
        UndoChange::Exact(r.original.clone())
    } else {
        UndoChange::Keys(doc.to_string())
    };
    Ok(Some(Undo {
        path: r.path.clone(),
        change,
        lines,
        kept,
        seen: current,
    }))
}

/// Make `u`'s change and drop its file from `record`. Returns the backup of a file that is
/// edited ([`UndoChange::Keys`]).
pub fn undo(u: &Undo, record: &Path) -> io::Result<Option<PathBuf>> {
    // Edited while the question waited: planned again on what is there now, by
    // key and with a backup, so the edit is neither lost nor overwritten.
    let (current, _) = read(&u.path)?;
    let replanned;
    let u = if current.as_deref() == Some(u.seen.as_str()) {
        u
    } else {
        let file = load_record(record, true)?;
        let r = file.file.iter().find(|r| r.path == u.path);
        match plan_one(r, &u.path, current, false, record)? {
            Some(again) => {
                replanned = again;
                &replanned
            }
            None => {
                drop_include_file(&u.path)?;
                forget(record, &u.path)?;
                return Ok(None);
            }
        }
    };
    let backup = match &u.change {
        UndoChange::Exact(None) => {
            match std::fs::remove_file(&u.path) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
                _ => {}
            }
            None
        }
        UndoChange::Exact(Some(text)) => {
            replace(&u.path, text)?;
            None
        }
        UndoChange::Keys(text) => {
            let (Some(current), _) = read(&u.path)? else {
                return Ok(None);
            };
            let b = backup(&u.path, &current)?;
            replace(&u.path, text)?;
            Some(b)
        }
    };
    drop_include_file(&u.path)?;
    forget(record, &u.path)?;
    Ok(backup)
}

/// `path` dropped from `record`.
fn forget(record: &Path, path: &Path) -> io::Result<()> {
    let mut file = load_record(record, true)?;
    file.file.retain(|r| r.path != path);
    save_record(record, &file)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::{abs, os};

    fn setup(text: Option<&str>) -> (tempfile::TempDir, PathBuf) {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("config.toml");
        if let Some(t) = text {
            std::fs::write(&p, t).unwrap();
        }
        (d, p)
    }

    // Absolute on this system, with slashes that TOML writes as they are.
    #[cfg(unix)]
    const BIN: &str = "/Users/me/.mmrc/bin/mmrc";
    #[cfg(windows)]
    const BIN: &str = "C:/Users/me/.mmrc/bin/mmrc";
    #[cfg(unix)]
    const JF: &str = "/Users/me/.mmrc/cargo-jobs.toml";
    #[cfg(windows)]
    const JF: &str = "C:/Users/me/.mmrc/cargo-jobs.toml";
    /// A setup record that is not there: setup wrote nothing.
    const NO_RECORD: &str = "/nonexistent/cargo-config-record.toml";

    /// `p` as setup writes it into TOML.
    fn quoted(p: &Path) -> String {
        toml_edit::Value::from(p.display().to_string()).to_string()
    }

    #[test]
    fn plan_on_empty_config() {
        let (_d, p) = setup(None);
        let got = plan(&p, Path::new(BIN), Path::new(NO_RECORD), Path::new(JF)).unwrap();
        assert_eq!(
            got,
            CargoConfigPlan {
                wrapper: Edit::Set {
                    key: WRAPPER,
                    from: None,
                    to: BIN.into()
                },
                incremental: Edit::Set {
                    key: INCREMENTAL,
                    from: None,
                    to: "false".into()
                },
                jobs: Edit::Present,
                jobs_file: Edit::Include {
                    file: include_file(&p),
                    text: include_text(&[JF.to_string()]),
                    from: None,
                    to: format!("[{}]", quoted(&include_file(&p))),
                    named: false,
                },
            }
        );
        // An empty file plans the same.
        std::fs::write(&p, "").unwrap();
        assert_eq!(
            plan(&p, Path::new(BIN), Path::new(NO_RECORD), Path::new(JF)).unwrap(),
            got
        );
    }

    /// An upgrade moves the `jobs` setup wrote to the jobs file's include, once; a `jobs`
    /// the user changed since, or one setup never wrote, stays.
    #[test]
    fn migrate_jobs_takes_out_only_setups_jobs() {
        let d = tempfile::tempdir().unwrap();
        let rec = d.path().join(RECORD_FILE);
        let p = d.path().join("config.toml");
        std::fs::write(&p, "# mine\n").unwrap();
        let wrapper = Edit::Set {
            key: WRAPPER,
            from: None,
            to: BIN.into(),
        };
        let jobs = Edit::Set {
            key: JOBS,
            from: None,
            to: "9".into(),
        };
        let (_, recorded) = apply_recorded(&p, &[&wrapper, &jobs], &rec).unwrap();
        recorded.unwrap();
        let (lines, backup) = migrate_jobs(d.path(), &rec, Path::new(JF))
            .unwrap()
            .expect("migrated");
        assert_eq!(lines[0], "remove build.jobs = 9", "{lines:?}");
        assert!(backup.is_some());
        let t: toml::Table = toml::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
        assert!(t["build"].get("jobs").is_none(), "{t}");
        assert_eq!(t["build"]["rustc-wrapper"].as_str(), Some(BIN));
        assert_eq!(t["include"][0].as_str(), include_file(&p).to_str());
        assert!(includes(&p, Path::new(JF)).unwrap());
        assert_eq!(migrate_jobs(d.path(), &rec, Path::new(JF)).unwrap(), None);
        // Uninstall takes the include out again, and the file it named.
        let undos = plan_undo(&rec, d.path(), true).unwrap();
        assert_eq!(undos.len(), 1, "{undos:?}");
        undo(&undos[0], &rec).unwrap();
        let after = std::fs::read_to_string(&p).unwrap();
        assert!(!after.contains("include"), "{after}");
        assert!(!include_file(&p).exists());

        // Changed by the user: left alone.
        let d = tempfile::tempdir().unwrap();
        let rec = d.path().join(RECORD_FILE);
        let p = d.path().join("config.toml");
        let (_, recorded) = apply_recorded(&p, &[&jobs], &rec).unwrap();
        recorded.unwrap();
        std::fs::write(&p, "[build]\njobs = 12\n").unwrap();
        assert_eq!(migrate_jobs(d.path(), &rec, Path::new(JF)).unwrap(), None);
        // Never written by setup: left alone.
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("config.toml"), "[build]\njobs = 9\n").unwrap();
        let rec = d.path().join(RECORD_FILE);
        assert_eq!(migrate_jobs(d.path(), &rec, Path::new(JF)).unwrap(), None);
    }

    /// A config whose `include` can't be set (a table) is refused with no include file made.
    #[test]
    fn a_refused_include_leaves_no_file() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("config.toml");
        std::fs::write(&p, "[include]\nx = 1\n").unwrap();
        let include = include_plan(&p, Path::new(JF)).unwrap();
        assert!(matches!(include, Edit::Include { .. }), "{include:?}");
        assert!(apply(&p, &[&include]).is_err());
        assert!(!include_file(&p).exists());
        assert_eq!(std::fs::read_dir(d.path()).unwrap().count(), 1);
    }

    /// The `build.jobs` setup wrote, as its record says, is taken out so the jobs file's
    /// applies; a `jobs` setup did not write is the user's and stays, whatever its value.
    #[test]
    fn plan_removes_only_setups_jobs() {
        let d = tempfile::tempdir().unwrap();
        let rec = d.path().join(RECORD_FILE);
        let p = d.path().join("config.toml");
        let jobs = Edit::Set {
            key: JOBS,
            from: None,
            to: "9".into(),
        };
        let (_, recorded) = apply_recorded(&p, &[&jobs], &rec).unwrap();
        recorded.unwrap();
        let pl = plan(&p, Path::new(BIN), &rec, Path::new(JF)).unwrap();
        assert_eq!(
            pl.jobs,
            Edit::Remove {
                key: JOBS,
                current: "9".into()
            }
        );
        apply(&p, &pl.edits()).unwrap();
        let t: toml::Table = toml::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
        assert!(t["build"].get("jobs").is_none(), "{t}");
        assert!(includes(&p, Path::new(JF)).unwrap());
        // Changed by the user since: theirs.
        std::fs::write(&p, "[build]\njobs = 12\n").unwrap();
        let pl = plan(&p, Path::new(BIN), &rec, Path::new(JF)).unwrap();
        assert_eq!(pl.jobs, Edit::Present);
        // Never written by setup: the user's, whatever its value.
        for v in [2, 4, 9] {
            let (_d, p) = setup(Some(&format!("[build]\njobs = {v}\n")));
            let pl = plan(&p, Path::new(BIN), Path::new(NO_RECORD), Path::new(JF)).unwrap();
            assert_eq!(pl.jobs, Edit::Present, "{v}");
        }
    }

    #[test]
    fn apply_keeps_comments_and_other_keys() {
        let before = "# mine\n[net]\ngit-fetch-with-cli = true\n";
        let (_d, p) = setup(Some(before));
        let pl = plan(&p, Path::new(BIN), Path::new(NO_RECORD), Path::new(JF)).unwrap();
        let backup = apply(&p, &pl.edits()).unwrap().expect("a backup");
        assert_eq!(std::fs::read_to_string(&backup).unwrap(), before);
        let name = backup.file_name().unwrap().to_str().unwrap();
        assert!(name.starts_with("config.toml.mmrc-"), "{name}");
        let stamp = &name["config.toml.mmrc-".len()..];
        assert_eq!(stamp.len(), "YYYYMMDD-HHMMSS".len(), "{name}");
        let after = std::fs::read_to_string(&p).unwrap();
        assert!(after.contains(before), "{after}");
        let t: toml::Table = toml::from_str(&after).unwrap();
        assert_eq!(t["build"]["rustc-wrapper"].as_str(), Some(BIN));
        assert!(t["build"].get("jobs").is_none(), "{after}");
        assert!(includes(&p, Path::new(JF)).unwrap());
        assert_eq!(t["profile"]["dev"]["incremental"].as_bool(), Some(false));
        assert_eq!(t["net"]["git-fetch-with-cli"].as_bool(), Some(true));
        // No `[profile]` header of its own: only `[profile.dev]`.
        assert!(!after.contains("[profile]"), "{after}");

        // Existing tables are edited in place; their other keys and comments stay.
        let before = "# top\n[build]\n# the target\ntarget-dir = \"/t\" # inline\n\n\
                      [profile.dev]\ndebug = 1\n";
        let (_d, p) = setup(Some(before));
        let pl = plan(&p, Path::new(BIN), Path::new(NO_RECORD), Path::new(JF)).unwrap();
        apply(&p, &pl.edits()).unwrap();
        let after = std::fs::read_to_string(&p).unwrap();
        for kept in [
            "# top\n",
            "# the target\n",
            "target-dir = \"/t\" # inline\n",
            "debug = 1\n",
        ] {
            assert!(after.contains(kept), "{kept:?}: {after}");
        }
        let t: toml::Table = toml::from_str(&after).unwrap();
        assert_eq!(t["build"]["rustc-wrapper"].as_str(), Some(BIN));
        assert!(t["build"].get("jobs").is_none(), "{after}");
        assert_eq!(t["profile"]["dev"]["incremental"].as_bool(), Some(false));
        assert_eq!(t["profile"]["dev"]["debug"].as_integer(), Some(1));
    }

    #[test]
    fn apply_without_a_file_writes_one_and_no_backup() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("new-home/config.toml");
        let pl = plan(&p, Path::new(BIN), Path::new(NO_RECORD), Path::new(JF)).unwrap();
        assert_eq!(apply(&p, &pl.edits()).unwrap(), None);
        assert!(includes(&p, Path::new(JF)).unwrap());
        // Nothing to write: untouched.
        let pl = plan(&p, Path::new(BIN), Path::new(NO_RECORD), Path::new(JF)).unwrap();
        let mtime = std::fs::metadata(&p).unwrap().modified().unwrap();
        assert_eq!(apply(&p, &pl.edits()).unwrap(), None);
        assert_eq!(std::fs::metadata(&p).unwrap().modified().unwrap(), mtime);
        assert_eq!(std::fs::read_dir(p.parent().unwrap()).unwrap().count(), 2);
    }

    #[test]
    fn existing_sccache_is_conflict_not_set() {
        let (_d, p) = setup(Some(
            "[build]\nrustc-wrapper = \"/opt/homebrew/bin/sccache\"\n",
        ));
        let pl = plan(&p, Path::new(BIN), Path::new(NO_RECORD), Path::new(JF)).unwrap();
        assert_eq!(
            pl.wrapper,
            Edit::Conflict {
                key: WRAPPER,
                current: "/opt/homebrew/bin/sccache".into(),
                ours: BIN.into()
            }
        );
        // Only the other keys: sccache stays.
        apply(&p, &[&pl.incremental, &pl.jobs]).unwrap();
        assert_eq!(
            configured_wrapper(p.parent().unwrap()),
            Some(PathBuf::from("/opt/homebrew/bin/sccache"))
        );
        // Agreed: replaced.
        apply(&p, &[&pl.wrapper]).unwrap();
        assert_eq!(
            configured_wrapper(p.parent().unwrap()),
            Some(PathBuf::from(BIN))
        );

        // A mmrc by its bare name (or at another path) is ours to fix: a `Set`.
        let (_d, p) = setup(Some("[build]\nrustc-wrapper = \"mmrc\"\n"));
        assert_eq!(
            plan(&p, Path::new(BIN), Path::new(NO_RECORD), Path::new(JF))
                .unwrap()
                .wrapper,
            Edit::Set {
                key: WRAPPER,
                from: Some("mmrc".into()),
                to: BIN.into()
            }
        );
        // Incremental turned on on purpose: a conflict too.
        let (_d, p) = setup(Some("[profile.dev]\nincremental = true\n"));
        assert_eq!(
            plan(&p, Path::new(BIN), Path::new(NO_RECORD), Path::new(JF))
                .unwrap()
                .incremental,
            Edit::Conflict {
                key: INCREMENTAL,
                current: "true".into(),
                ours: "false".into()
            }
        );
    }

    #[test]
    fn existing_jobs_left_alone() {
        for text in [
            "[build]\njobs = 32\n",
            "build.jobs = -1\n",
            "build = { jobs = 3 }\n",
        ] {
            let (_d, p) = setup(Some(text));
            let pl = plan(&p, Path::new(BIN), Path::new(NO_RECORD), Path::new(JF)).unwrap();
            assert_eq!(pl.jobs, Edit::Present, "{text}");
            apply(&p, &pl.edits()).unwrap();
            let after = std::fs::read_to_string(&p).unwrap();
            // An inline `build = { .. }` is the edited table itself: only its line changes.
            if !text.contains('{') {
                assert!(after.contains(text), "{after}");
            }
            let t: toml::Table = toml::from_str(&after).unwrap();
            assert_eq!(t["build"]["rustc-wrapper"].as_str(), Some(BIN), "{after}");
            assert_eq!(
                t["build"]["jobs"],
                toml::from_str::<toml::Table>(text).unwrap()["build"]["jobs"]
            );
        }
    }

    #[test]
    fn second_plan_is_all_present() {
        let (_d, p) = setup(Some("# mine\n[net]\ngit-fetch-with-cli = true\n"));
        let pl = plan(&p, Path::new(BIN), Path::new(NO_RECORD), Path::new(JF)).unwrap();
        apply(&p, &pl.edits()).unwrap();
        let again = plan(&p, Path::new(BIN), Path::new(NO_RECORD), Path::new(JF)).unwrap();
        assert_eq!(
            again,
            CargoConfigPlan {
                wrapper: Edit::Present,
                incremental: Edit::Present,
                jobs: Edit::Present,
                jobs_file: Edit::Present,
            }
        );
        let text = std::fs::read_to_string(&p).unwrap();
        assert_eq!(apply(&p, &again.edits()).unwrap(), None);
        assert_eq!(std::fs::read_to_string(&p).unwrap(), text);
    }

    #[test]
    fn wrapper_path_absolute() {
        let (_d, p) = setup(None);
        let r = std::panic::catch_unwind(|| {
            plan(&p, Path::new("mmrc"), Path::new(NO_RECORD), Path::new(JF))
        });
        if cfg!(debug_assertions) {
            assert!(r.is_err(), "a relative wrapper must panic in debug");
        } else {
            assert!(r.unwrap().is_err());
        }
    }

    #[test]
    fn config_path_prefers_extensionless_config_like_cargo() {
        let d = tempfile::tempdir().unwrap();
        assert_eq!(config_path(d.path()), d.path().join("config.toml"));
        std::fs::write(d.path().join("config.toml"), "").unwrap();
        assert_eq!(config_path(d.path()), d.path().join("config.toml"));
        // Cargo: when both exist, it reads `config` and ignores `config.toml`.
        std::fs::write(d.path().join("config"), "").unwrap();
        assert_eq!(config_path(d.path()), d.path().join("config"));
        std::fs::remove_file(d.path().join("config.toml")).unwrap();
        assert_eq!(config_path(d.path()), d.path().join("config"));
        let env = |k: &str| match k {
            "HOME" => Some("/h".into()),
            _ => None,
        };
        assert_eq!(cargo_home(&env), Path::new("/h/.cargo"));
        let env = |k: &str| match k {
            "HOME" => Some("/h".into()),
            "CARGO_HOME" => Some("/c".into()),
            _ => None,
        };
        assert_eq!(cargo_home(&env), Path::new("/c"));
    }

    // The temp dir is in the home dir on Windows, whose config cargo reads there too.
    #[cfg(unix)]
    #[test]
    fn config_chain_lists_only_the_file_cargo_reads_per_dir() {
        let d = tempfile::tempdir().unwrap();
        let home = d.path().join("home");
        let proj = d.path().join("proj");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(proj.join(".cargo")).unwrap();
        for f in [
            home.join("config.toml"),
            home.join("config"),
            proj.join(".cargo/config.toml"),
        ] {
            std::fs::write(f, "").unwrap();
        }
        let chain = config_chain(&proj, &home);
        // `config.toml` beside `config` is ignored by cargo, so it is not in the chain.
        assert!(
            chain.contains(&proj.join(".cargo/config.toml")),
            "{chain:?}"
        );
        assert!(chain.contains(&home.join("config")), "{chain:?}");
        assert!(!chain.contains(&home.join("config.toml")), "{chain:?}");
        // A key set only in the ignored `config.toml` is not reported as set.
        std::fs::write(home.join("config.toml"), "[build]\nrustdoc = \"/x/doc\"\n").unwrap();
        let env = vec![(
            std::ffi::OsString::from("CARGO_HOME"),
            std::ffi::OsString::from(home.as_os_str()),
        )];
        match invocation(&[], &proj, &env) {
            Invocation::Admit { rustdoc, .. } => assert_eq!(rustdoc, None),
            other => panic!("{other:?}"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn apply_follows_a_symlinked_config() {
        let d = tempfile::tempdir().unwrap();
        let real = d.path().join("dotfiles-config.toml");
        std::fs::write(&real, "# dotfiles\n").unwrap();
        let link = d.path().join("config.toml");
        crate::sys::fs::symlink(&real, &link).unwrap();
        let pl = plan(&link, Path::new(BIN), Path::new(NO_RECORD), Path::new(JF)).unwrap();
        apply(&link, &pl.edits()).unwrap();
        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(
            std::fs::read_to_string(&real)
                .unwrap()
                .contains("rustc-wrapper")
        );
    }

    /// A 0600 config (registry tokens) gets a 0600 backup.
    #[cfg(unix)]
    #[test]
    fn backup_keeps_the_files_mode() {
        use crate::sys::fs::PermissionsExt;
        let (_d, p) = setup(Some("[registries.x]\ntoken = \"secret\"\n"));
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
        let pl = plan(&p, Path::new(BIN), Path::new(NO_RECORD), Path::new(JF)).unwrap();
        let b = apply(&p, &pl.edits()).unwrap().unwrap();
        let mode = |f: &Path| std::fs::metadata(f).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&b), 0o600);
        assert_eq!(mode(&p), 0o600);
    }

    /// The record is written before the config: with a config that can't be written, it holds
    /// what was there before, and the setup that then does write it can still be undone whole.
    #[cfg(unix)]
    #[test]
    fn the_record_is_written_before_the_config() {
        use crate::sys::fs::PermissionsExt;
        let mine = "[build]\nrustc-wrapper = \"sccache\"\n";
        let d = tempfile::tempdir().unwrap();
        let home = d.path().join("cargo");
        std::fs::create_dir(&home).unwrap();
        let p = home.join("config.toml");
        std::fs::write(&p, mine).unwrap();
        let rec = d.path().join(RECORD_FILE);
        let pl = plan(&p, Path::new(BIN), Path::new(NO_RECORD), Path::new(JF)).unwrap();
        let mode = |m| std::fs::set_permissions(&home, std::fs::Permissions::from_mode(m)).unwrap();
        let edits = [&pl.wrapper, &pl.incremental];
        mode(0o500);
        let refused = apply_recorded(&p, &edits, &rec);
        mode(0o700);
        assert!(refused.is_err(), "{refused:?}");
        assert!(
            std::fs::read_to_string(&rec).unwrap().contains("sccache"),
            "nothing remembers what the write would have replaced"
        );
        assert_eq!(std::fs::read_to_string(&p).unwrap(), mine);
        apply_recorded(&p, &edits, &rec).unwrap().1.unwrap();
        let undos = plan_undo(&rec, &home, true).unwrap();
        assert_eq!(undos[0].change, UndoChange::Exact(Some(mine.into())));
    }

    /// Setup's writes, recorded; then `undo` from that record.
    fn setup_then_undo(before: Option<&str>, wrappers: &[&str]) -> (tempfile::TempDir, PathBuf) {
        let (d, p) = setup(before);
        let rec = d.path().join(RECORD_FILE);
        for w in wrappers {
            let pl = plan(&p, Path::new(w), Path::new(NO_RECORD), Path::new(JF)).unwrap();
            let (_, recorded) = apply_recorded(&p, &pl.edits(), &rec).unwrap();
            recorded.unwrap();
        }
        (d, p)
    }

    /// A config setup alone wrote goes back byte for byte: none, an empty one, and one
    /// with sccache as the wrapper (setup replaced it), after one or two setup runs.
    #[test]
    fn undo_restores_byte_for_byte() {
        let sccache = "# mine\n[build]\nrustc-wrapper = \"/usr/local/bin/sccache\" # cache\n\
                       target-dir = \"/t\"\n";
        for before in [None, Some(""), Some(sccache)] {
            for wrappers in [&[BIN][..], &[BIN, &abs("/opt/other/mmrc")][..]] {
                let (d, p) = setup_then_undo(before, wrappers);
                let rec = d.path().join(RECORD_FILE);
                let undos = plan_undo(&rec, d.path(), true).unwrap();
                assert_eq!(undos.len(), 1, "{undos:?}");
                assert_eq!(
                    undos[0].change,
                    UndoChange::Exact(before.map(str::to_string))
                );
                if before == Some(sccache) {
                    assert!(
                        undos[0]
                            .lines
                            .contains(&"build.rustc-wrapper = \"/usr/local/bin/sccache\"".into()),
                        "{undos:?}"
                    );
                }
                assert_eq!(undo(&undos[0], &rec).unwrap(), None);
                assert_eq!(std::fs::read_to_string(&p).ok().as_deref(), before);
                // Done: nothing more to undo.
                assert_eq!(plan_undo(&rec, d.path(), true).unwrap(), []);
            }
        }
    }

    /// A config edited since setup wrote it: setup's keys come out (sccache back), the
    /// user's edits stay, and a key the user changed is kept.
    #[test]
    fn undo_by_keys_after_the_user_edits() {
        let before = "[build]\nrustc-wrapper = \"/usr/local/bin/sccache\"\n";
        let (d, p) = setup_then_undo(Some(before), &[BIN]);
        let rec = d.path().join(RECORD_FILE);
        let mut t = std::fs::read_to_string(&p).unwrap();
        t = t.replace("incremental = false", "incremental = true");
        t.push_str("\n[net]\noffline = true\n");
        std::fs::write(&p, &t).unwrap();
        let undos = plan_undo(&rec, d.path(), true).unwrap();
        assert_eq!(undos.len(), 1, "{undos:?}");
        assert!(matches!(undos[0].change, UndoChange::Keys(_)), "{undos:?}");
        assert_eq!(
            undos[0].kept,
            ["profile.dev.incremental = true"],
            "{undos:?}"
        );
        let b = undo(&undos[0], &rec).unwrap().expect("a backup");
        assert_eq!(std::fs::read_to_string(b).unwrap(), t);
        let after: toml::Table = toml::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
        assert_eq!(
            after["build"]["rustc-wrapper"].as_str(),
            Some("/usr/local/bin/sccache")
        );
        assert_eq!(after["profile"]["dev"]["incremental"].as_bool(), Some(true));
        assert!(after.get("include").is_none(), "{after:?}");
        assert_eq!(after["net"]["offline"].as_bool(), Some(true));
        assert_eq!(plan_undo(&rec, d.path(), true).unwrap(), []);
    }

    /// A value the user set after setup, which a later setup replaced, is what
    /// undoing puts back, not the value before the first setup.
    #[test]
    fn undo_restores_the_value_setup_last_replaced() {
        let before = "[build]\nrustc-wrapper = \"/usr/local/bin/sccache\"\n";
        let (d, p) = setup_then_undo(Some(before), &[BIN]);
        let rec = d.path().join(RECORD_FILE);
        let t = std::fs::read_to_string(&p).unwrap();
        std::fs::write(&p, t.replace(BIN, "/usr/local/bin/other-tool")).unwrap();
        let pl = plan(&p, Path::new(BIN), Path::new(NO_RECORD), Path::new(JF)).unwrap();
        assert!(matches!(pl.wrapper, Edit::Conflict { .. }), "{pl:?}");
        let (_, recorded) = apply_recorded(&p, &pl.edits(), &rec).unwrap();
        recorded.unwrap();
        let undos = plan_undo(&rec, d.path(), true).unwrap();
        assert_eq!(undos.len(), 1, "{undos:?}");
        undo(&undos[0], &rec).unwrap();
        let after: toml::Table = toml::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
        assert_eq!(
            after["build"]["rustc-wrapper"].as_str(),
            Some("/usr/local/bin/other-tool")
        );
    }

    /// The file changed while the question waited: `undo` plans again from what
    /// is there now, by key, with a backup; the edit stays.
    #[test]
    fn undo_replans_a_file_edited_after_the_question() {
        let before = "[build]\nrustc-wrapper = \"/usr/local/bin/sccache\"\n";
        let (d, p) = setup_then_undo(Some(before), &[BIN]);
        let rec = d.path().join(RECORD_FILE);
        let undos = plan_undo(&rec, d.path(), true).unwrap();
        assert!(matches!(undos[0].change, UndoChange::Exact(_)), "{undos:?}");
        let mut t = std::fs::read_to_string(&p).unwrap();
        t.push_str("\n[net]\noffline = true\n");
        std::fs::write(&p, &t).unwrap();
        let b = undo(&undos[0], &rec).unwrap().expect("a backup");
        assert_eq!(std::fs::read_to_string(b).unwrap(), t);
        let after: toml::Table = toml::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
        assert_eq!(
            after["build"]["rustc-wrapper"].as_str(),
            Some("/usr/local/bin/sccache")
        );
        assert_eq!(after["net"]["offline"].as_bool(), Some(true));
        assert!(after["build"].get("jobs").is_none(), "{after:?}");
    }

    /// A record that can't be read is set aside (kept, renamed), never in the way of
    /// setup's write.
    #[test]
    fn corrupt_record_is_set_aside() {
        let (d, p) = setup(None);
        let rec = d.path().join(RECORD_FILE);
        std::fs::write(&rec, "not [ toml").unwrap();
        let pl = plan(&p, Path::new(BIN), Path::new(NO_RECORD), Path::new(JF)).unwrap();
        let (_, recorded) = apply_recorded(&p, &pl.edits(), &rec).unwrap();
        recorded.unwrap();
        let aside: Vec<String> = std::fs::read_dir(d.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with(&format!("{RECORD_FILE}.corrupt-")))
            .collect();
        assert_eq!(aside.len(), 1, "{aside:?}");
        assert_eq!(
            std::fs::read_to_string(d.path().join(&aside[0])).unwrap(),
            "not [ toml"
        );
        // The new record works: uninstall removes the file setup created.
        let undos = plan_undo(&rec, d.path(), true).unwrap();
        assert_eq!(undos[0].change, UndoChange::Exact(None));
    }

    /// Without a record (written by hand, or the state dir purged): a wrapper naming a
    /// mmrc binary is taken out; another tool's wrapper is not ours.
    #[test]
    fn undo_without_a_record_removes_a_mmrc_wrapper_only() {
        let (d, p) = setup(Some("[build]\nrustc-wrapper = \"/x/mmrc\"\njobs = 2\n"));
        let rec = d.path().join(RECORD_FILE);
        let undos = plan_undo(&rec, d.path(), true).unwrap();
        assert_eq!(undos.len(), 1, "{undos:?}");
        assert_eq!(undos[0].lines, ["remove build.rustc-wrapper = \"/x/mmrc\""]);
        undo(&undos[0], &rec).unwrap();
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "[build]\njobs = 2\n");
        let (d, _p) = setup(Some("[build]\nrustc-wrapper = \"/x/sccache\"\n"));
        assert_eq!(
            plan_undo(&d.path().join(RECORD_FILE), d.path(), true).unwrap(),
            []
        );
    }

    /// Without a record, mmrc's `build.rustc` goes with its wrapper; a rustc of the user's
    /// stays.
    #[test]
    fn undo_without_a_record_removes_mmrc_rustc() {
        let link = crate::sys::fs::exe_name("/h/.mmrc/libexec/rustc");
        let (d, p) = setup(Some(&format!(
            "[build]\nrustc-wrapper = \"/x/mmrc\"\nrustc = \"{link}\"\njobs = 2\n"
        )));
        let rec = d.path().join(RECORD_FILE);
        let undos = plan_undo(&rec, d.path(), true).unwrap();
        assert_eq!(
            undos[0].lines,
            [
                "remove build.rustc-wrapper = \"/x/mmrc\"".to_string(),
                format!("remove build.rustc = \"{link}\""),
            ]
        );
        undo(&undos[0], &rec).unwrap();
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "[build]\njobs = 2\n");
        let (d, _p) = setup(Some("[build]\nrustc = \"/opt/rust/bin/rustc\"\n"));
        assert_eq!(
            plan_undo(&d.path().join(RECORD_FILE), d.path(), true).unwrap(),
            []
        );
    }

    /// `build.rustc`: set when absent or another install's link, left when the user's own;
    /// recorded, so uninstall takes it out again.
    #[test]
    fn rustc_planned_set_and_undone() {
        let link = crate::sys::fs::exe_name("/Users/me/.mmrc/libexec/rustc");
        let other = crate::sys::fs::exe_name("/Users/other/.mmrc/libexec/rustc");
        let (d, p) = setup(Some("[build]\njobs = 3\n"));
        // Where rustc is not rustup's, or no one knows: not set.
        for rustup in [Some(false), None] {
            assert_eq!(
                rustc_plan(&p, Path::new(&link), rustup).unwrap(),
                Edit::Present
            );
        }
        let e = rustc_plan(&p, Path::new(&link), Some(true)).unwrap();
        assert_eq!(
            e,
            Edit::Set {
                key: RUSTC,
                from: None,
                to: link.clone()
            }
        );
        let rec = d.path().join(RECORD_FILE);
        let (_, recorded) = apply_recorded(&p, &[&e], &rec).unwrap();
        recorded.unwrap();
        assert_eq!(
            std::fs::read_to_string(&p).unwrap(),
            format!("[build]\njobs = 3\nrustc = \"{link}\"\n")
        );
        assert_eq!(
            rustc_plan(&p, Path::new(&link), Some(true)).unwrap(),
            Edit::Present
        );
        assert_eq!(foreign_rustc(&p), None);
        assert!(matches!(
            rustc_plan(&p, Path::new(&other), None).unwrap(),
            Edit::Set { from: Some(_), .. }
        ));
        let undos = plan_undo(&rec, d.path(), true).unwrap();
        undo(&undos[0], &rec).unwrap();
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "[build]\njobs = 3\n");
        // There, and rustc is not rustup's: taken out.
        apply_recorded(&p, &[&e], &rec).unwrap().1.unwrap();
        let out = rustc_plan(&p, Path::new(&link), Some(false)).unwrap();
        assert!(matches!(out, Edit::Remove { key: RUSTC, .. }), "{out:?}");
        apply_recorded(&p, &[&out], &rec).unwrap().1.unwrap();
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "[build]\njobs = 3\n");
        let (_d, p) = setup(Some("[build]\nrustc = \"/opt/rust/bin/rustc\"\n"));
        assert_eq!(
            rustc_plan(&p, Path::new(&link), Some(false)).unwrap(),
            Edit::Present
        );
        assert_eq!(
            rustc_plan(&p, Path::new(&link), Some(true)).unwrap(),
            Edit::Present
        );
        assert_eq!(foreign_rustc(&p).as_deref(), Some("/opt/rust/bin/rustc"));
    }

    fn env(v: &[(&str, &str)]) -> Vec<(std::ffi::OsString, std::ffi::OsString)> {
        v.iter().map(|(k, v)| ((*k).into(), (*v).into())).collect()
    }

    /// An alias is written out as cargo does it: through the chain, from the environment, one
    /// leading to another; cargo's own commands can't be replaced, and what the user typed
    /// after it follows.
    #[test]
    fn aliases_written_out() {
        let d = tempfile::tempdir().unwrap();
        let home = d.path().join("cargo-home");
        let proj = d.path().join("proj");
        std::fs::create_dir_all(proj.join(".cargo")).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(
            proj.join(".cargo/config.toml"),
            "[alias]\nxtask = \"run --quiet --package xtask --\"\nxt = [\"xtask\", \"a b\"]\n\
             test = \"build\"\nt = \"test --lib\"\nloop = \"loop\"\n",
        )
        .unwrap();
        let getenv = |k: &str| match k {
            "CARGO_HOME" => Some(home.clone().into_os_string()),
            "CARGO_ALIAS_FROM_ENV" => Some("check --workspace".into()),
            _ => None,
        };
        let to = |args: &[&str], want: &[&str]| {
            let args: Vec<std::ffi::OsString> = args.iter().map(Into::into).collect();
            assert_eq!(without_alias(&args, &proj, &getenv), want, "{args:?}");
        };
        to(
            &["+nightly", "-q", "xtask", "ci", "--release"],
            &[
                "+nightly",
                "-q",
                "run",
                "--quiet",
                "--package",
                "xtask",
                "--",
                "ci",
                "--release",
            ],
        );
        to(
            &["xt", "c"],
            &["run", "--quiet", "--package", "xtask", "--", "a b", "c"],
        );
        to(&["test"], &["test"]);
        to(&["t", "x"], &["test", "--lib", "x"]);
        to(&["from-env"], &["check", "--workspace"]);
        to(
            &["--config", "alias.u=\"bench\"", "u"],
            &["--config", "alias.u=\"bench\"", "bench"],
        );
        for same in [&["loop"][..], &["nextest", "run"], &["--version"], &[]] {
            to(same, same);
        }
    }

    #[test]
    fn cfg_expressions() {
        let cfgs = ["unix", "target_os=\"linux\"", "target_arch=\"arm\""].map(String::from);
        for (e, want) in [
            ("unix", Some(true)),
            ("windows", Some(false)),
            ("target_os = \"linux\"", Some(true)),
            ("all(unix, not(target_arch = \"arm\"))", Some(false)),
            ("any(windows, all(unix, target_arch=\"arm\"),)", Some(true)),
            ("all()", Some(true)),
            ("any()", Some(false)),
            ("unix)", None),
            ("", None),
        ] {
            assert_eq!(cfg_holds(e, &cfgs), want, "{e}");
        }
    }

    /// A target's program is that of the run's `--config`, else the files'; a relative path is
    /// taken from the dir that holds `.cargo`. `cargo run`'s program's arguments aren't read.
    #[test]
    fn target_programs() {
        let d = tempfile::tempdir().unwrap();
        let sub = d.path().join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::create_dir_all(d.path().join(".cargo")).unwrap();
        std::fs::write(
            d.path().join(".cargo/config.toml"),
            "[target.t-one]\nlinker = \"tools/ld\"\nrunner = [\"emu\", \"-x\"]\n",
        )
        .unwrap();
        let key = |args: &[&str], key: &str| target_key_of(&os(args), &sub, "t-one", key);
        let ld = d.path().join("tools/ld").display().to_string();
        assert_eq!(key(&["build"], "linker"), Some(ld));
        assert_eq!(key(&["build"], "runner").as_deref(), Some("emu"));
        let mine = "target.t-one.runner='mine'";
        assert_eq!(
            key(&["run", "--config", mine], "runner").as_deref(),
            Some("mine")
        );
        assert_eq!(
            key(&["run", "x", "--config", mine], "runner").as_deref(),
            Some("emu")
        );
        // Of a file `--config` names: as in `.cargo`, from the dir that holds the file's. Of a
        // `--config key=value`: from where cargo runs. A linker's path may have a space in it.
        std::fs::create_dir_all(d.path().join("ci/conf")).unwrap();
        std::fs::write(
            d.path().join("ci/conf/c.toml"),
            "[target.t-one]\nlinker = \"my tools/ld\"\nrunner = \"tools/run -x\"\n",
        )
        .unwrap();
        let file = ["run", "--config", "../ci/conf/c.toml"];
        let ci = sub.join("../ci");
        let at = |p: &str| Some(ci.join(p).display().to_string());
        assert_eq!(key(&file, "runner"), at("tools/run"));
        assert_eq!(key(&file, "linker"), at("my tools/ld"));
        let mine = "target.t-one.linker='tools/ld'";
        let ld = sub.join("tools/ld").display().to_string();
        assert_eq!(key(&["build", "--config", mine], "linker"), Some(ld));
    }

    /// A `target.'cfg(..)'` holds or not as the rustc cargo runs says: the one the config names,
    /// of the toolchain asked for.
    #[cfg(unix)]
    #[test]
    fn a_cfg_is_asked_of_cargos_own_rustc() {
        let d = tempfile::tempdir().unwrap();
        let rustc = d.path().join("rustc");
        std::fs::write(&rustc, "#!/bin/sh\necho \"by_$RUSTUP_TOOLCHAIN\"\n").unwrap();
        let mode = std::os::unix::fs::PermissionsExt::from_mode(0o755);
        std::fs::set_permissions(&rustc, mode).unwrap();
        let named = format!("build.rustc='{}'", rustc.display());
        let runner = "target.'cfg(by_mine)'.runner='emu'";
        let key = |first: &str| {
            let args = [first, "run", "--config", &named, "--config", runner];
            target_key_of(&os(&args), d.path(), "t-one", "runner")
        };
        assert_eq!(key("+mine").as_deref(), Some("emu"));
        assert_eq!(key("+other"), None);
    }

    /// What one invocation gets, by what cargo's chain and the
    /// environment already set.
    // The temp dir is in the home dir on Windows, whose config cargo reads there too.
    #[cfg(unix)]
    #[test]
    fn invocation_by_chain_and_environment() {
        let d = tempfile::tempdir().unwrap();
        let home = d.path().join("cargo-home");
        let proj = d.path().join("proj");
        let sub = proj.join("a/b");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(proj.join(".cargo")).unwrap();
        let h = home.to_str().unwrap();
        let base = [("CARGO_HOME", h)];
        let admit = |runner, rustdoc, wrapper| Invocation::Admit {
            runner,
            rustdoc,
            wrapper,
        };
        assert_eq!(invocation(&[], &sub, &env(&base)), admit(None, None, false));
        // setup's wrapper in CARGO_HOME: admitted.
        std::fs::write(
            home.join("config.toml"),
            "[build]\nrustc-wrapper = \"/x/mmrc\"\n",
        )
        .unwrap();
        assert_eq!(invocation(&[], &sub, &env(&base)), admit(None, None, true));
        // A project's cfg runner and rustdoc.
        let pc = proj.join(".cargo/config.toml");
        std::fs::write(
            &pc,
            "[build]\nrustdoc = \"/my/rustdoc\"\n[target.'cfg(unix)']\nrunner = \"qemu\"\n",
        )
        .unwrap();
        let src = Some(Source::File(pc.clone()));
        assert_eq!(
            invocation(&[], &sub, &env(&base)),
            admit(src.clone(), src.clone(), true)
        );
        // The project's own wrapper beats CARGO_HOME's: untouched; RUSTC_WRAPPER beats both.
        std::fs::write(&pc, "[build]\nrustc-wrapper = \"sccache\"\n").unwrap();
        assert_eq!(
            invocation(&[], &sub, &env(&base)),
            Invocation::Foreign {
                wrapper: "sccache".into(),
                from: Source::File(pc.clone())
            }
        );
        let e = env(&[("CARGO_HOME", h), ("RUSTC_WRAPPER", "/y/mmrc")]);
        assert_eq!(invocation(&[], &sub, &e), admit(None, None, true));
        let e = env(&[("CARGO_HOME", h), ("RUSTC_WRAPPER", "")]);
        assert!(matches!(
            invocation(&[], &sub, &e),
            Invocation::Foreign { .. }
        ));
        std::fs::remove_file(&pc).unwrap();
        // The environment and --config.
        let host = crate::remote::server::host_triple();
        let own = target_var(&host, "RUNNER");
        let e = env(&[("CARGO_HOME", h), (&own, "r"), ("RUSTDOC", "/d")]);
        assert_eq!(
            invocation(&[], &sub, &e),
            admit(
                Some(Source::Env(own.clone())),
                Some(Source::Env("RUSTDOC".into())),
                true
            )
        );
        let arg = format!("target.{host}.runner=[\"r\"]");
        assert_eq!(
            invocation(&os(&["test", "--config", &arg]), &sub, &env(&base)),
            admit(Some(Source::Arg(arg)), None, true)
        );
        let arg = "build.rustc-wrapper=\"sccache\"";
        assert!(matches!(
            invocation(&os(&["--config", arg, "test"]), &sub, &env(&base)),
            Invocation::Foreign { .. }
        ));
        // After `--`: the program's, not cargo's.
        assert_eq!(
            invocation(&os(&["run", "--", "--config", arg]), &sub, &env(&base)),
            admit(None, None, true)
        );
    }

    /// A runner set for another target only leaves the tests that run here to mmrc's; one that
    /// is, or may be, this machine's own target's is kept.
    // The temp dir is in the home dir on Windows, whose config cargo reads there too.
    #[cfg(unix)]
    #[test]
    fn a_runner_for_another_target_is_not_this_machines() {
        let d = tempfile::tempdir().unwrap();
        let home = d.path().join("cargo-home");
        let dot = d.path().join("proj/.cargo");
        std::fs::create_dir_all(&dot).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        let home = ("CARGO_HOME", home.to_str().unwrap());
        let file = dot.join("config.toml");
        let runner =
            |vars: &[(&str, &str)]| match invocation(&[], dot.parent().unwrap(), &env(vars)) {
                Invocation::Admit { runner, .. } => runner,
                other => panic!("{other:?}"),
            };
        for (target, kept) in [
            ("wasm32-unknown-unknown", false),
            (
                "cfg(all(target_arch = \"arm\", target_os = \"none\"))",
                false,
            ),
            ("cfg(not(any(unix, windows)))", false),
            ("cfg(not(target_arch = \"wasm32\"))", true),
            // Only rustc knows these.
            ("cfg(all(unix, target_feature = \"crt-static\"))", true),
            ("cfg(target_env = \"another\")", true),
        ] {
            std::fs::write(&file, format!("[target.'{target}']\nrunner = \"r\"\n")).unwrap();
            let want = kept.then(|| Source::File(file.clone()));
            assert_eq!(runner(&[home]), want, "{target}");
        }
        std::fs::remove_file(&file).unwrap();
        let other = ("CARGO_TARGET_WASM32_UNKNOWN_UNKNOWN_RUNNER", "r");
        assert_eq!(runner(&[home, other]), None);
    }

    /// A relative `CARGO_HOME` is relative to the dir cargo runs in (`-C dir`), not to mmrc's.
    #[test]
    fn a_relative_cargo_home_is_read_where_cargo_runs() {
        let d = tempfile::tempdir().unwrap();
        let home = d.path().join("proj/home");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(home.join("config.toml"), "").unwrap();
        let chain = config_chain(&d.path().join("proj"), Path::new("home"));
        assert_eq!(chain.last(), Some(&home.join("config.toml")));
    }

    #[test]
    fn config_args_inserted_after_toolchain() {
        let a = admit_all();
        let extra = a.config_args(Some(Path::new("/r/mmrc")), Some(Path::new("/b/rd")));
        let host = crate::remote::server::host_triple();
        assert_eq!(
            extra,
            os(&[
                "--config",
                &format!("target.{host}.runner=[\"/r/mmrc\", \"run\"]"),
                "--config",
                "build.rustdoc=\"/b/rd\"",
            ])
        );
        assert_eq!(
            with_config_args(&os(&["+nightly", "test"]), &extra[..2]),
            os(&[
                "+nightly",
                &extra[0].to_string_lossy(),
                &extra[1].to_string_lossy(),
                "test"
            ])
        );
        assert_eq!(
            with_config_args(&os(&["test"]), &extra[2..]),
            os(&["--config", "build.rustdoc=\"/b/rd\"", "test"])
        );
        // Behind a subcommand of cargo's own that has a `--config` there: cargo ignores those in
        // front of it then. Not another program's, nor the one `cargo run` starts.
        for (args, at) in [
            (&["--config", "a=1", "test", "--config", "b=2"][..], 3),
            (&["+nightly", "b", "-p", "x", "--config=b=2"], 2),
            (&["package", "--config", "b=2"], 1),
            (&["clippy", "--config", "b=2"], 0),
            (&["deny", "check", "--config", "deny.toml"], 0),
            (&["run", "--", "--config", "b=2"], 0),
        ] {
            let mut want = os(args);
            want.splice(at..at, extra[2..].iter().cloned());
            assert_eq!(with_config_args(&os(args), &extra[2..]), want);
        }
        // Unavailable or set: nothing.
        assert!(a.config_args(None, None).is_empty());
        let set = Invocation::Admit {
            runner: Some(Source::Env("X".into())),
            rustdoc: Some(Source::Env("RUSTDOC".into())),
            wrapper: false,
        };
        assert!(
            set.config_args(Some(Path::new("/r")), Some(Path::new("/d")))
                .is_empty()
        );
    }

    fn admit_all() -> Invocation {
        Invocation::Admit {
            runner: None,
            rustdoc: None,
            wrapper: true,
        }
    }

    /// Cargo follows a config file's `include`s (relative to the file, nested; the file beats
    /// what it includes, a later include an earlier one), so a runner, rustdoc or rustc wrapper
    /// set in an included file is the project's own.
    // The temp dir is in the home dir on Windows, whose config cargo reads there too.
    #[cfg(unix)]
    #[test]
    fn invocation_follows_config_includes() {
        let d = tempfile::tempdir().unwrap();
        let home = d.path().join("cargo-home");
        let proj = d.path().join("proj");
        std::fs::create_dir_all(proj.join(".cargo/sub")).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        let base = [("CARGO_HOME", home.to_str().unwrap())];
        let pc = proj.join(".cargo/config.toml");
        std::fs::write(
            &pc,
            "include = [\"sub/a.toml\", { path = \"gone.toml\", optional = true }]\n",
        )
        .unwrap();
        let a = proj.join(".cargo/sub/a.toml");
        std::fs::write(
            &a,
            "include = [\"b.toml\"]\n[build]\nrustdoc = \"/my/rustdoc\"\n",
        )
        .unwrap();
        let b = proj.join(".cargo/sub/b.toml");
        std::fs::write(&b, "[target.'cfg(unix)']\nrunner = \"qemu\"\n").unwrap();
        assert_eq!(
            invocation(&[], &proj, &env(&base)),
            Invocation::Admit {
                runner: Some(Source::File(b.clone())),
                rustdoc: Some(Source::File(a.clone())),
                wrapper: false,
            }
        );
        // A wrapper of the project's own, set in an included file: cargo runs untouched.
        std::fs::write(&b, "[build]\nrustc-wrapper = \"sccache\"\n").unwrap();
        assert_eq!(
            invocation(&[], &proj, &env(&base)),
            Invocation::Foreign {
                wrapper: "sccache".into(),
                from: Source::File(b.clone()),
            }
        );
        // The including file beats its includes; a later include beats an earlier one.
        std::fs::write(&b, "[build]\nrustdoc = \"/b/rustdoc\"\n").unwrap();
        let c = proj.join(".cargo/sub/c.toml");
        std::fs::write(&c, "[build]\nrustdoc = \"/c/rustdoc\"\n").unwrap();
        std::fs::write(&a, "include = [\"b.toml\", \"c.toml\"]\n").unwrap();
        let rustdoc = |e: &Invocation| match e {
            Invocation::Admit { rustdoc, .. } => rustdoc.clone(),
            Invocation::Foreign { .. } => panic!("{e:?}"),
        };
        assert_eq!(
            rustdoc(&invocation(&[], &proj, &env(&base))),
            Some(Source::File(c.clone()))
        );
        // A cycle ends.
        std::fs::write(&c, "include = [\"../config.toml\"]\n").unwrap();
        assert_eq!(
            rustdoc(&invocation(&[], &proj, &env(&base))),
            Some(Source::File(b))
        );
    }

    /// What a cargo before 1.93 asks of every list in a config file: only strings.
    fn old_cargo_reads(text: &str) {
        fn go(v: &toml::Value) {
            match v {
                toml::Value::Array(a) => {
                    assert!(a.iter().all(toml::Value::is_str), "not a string: {a:?}")
                }
                toml::Value::Table(t) => t.values().for_each(go),
                _ => {}
            }
        }
        go(&toml::from_str(text).unwrap());
    }

    /// The build-dir file is included optionally (an unplugged drive is skipped by cargo),
    /// through a file every cargo can read the name of; an existing include list is appended
    /// to; a second plan is `Present`; uninstall's undo through the record puts back exactly
    /// what was there.
    #[test]
    fn include_is_added_kept_and_undone() {
        let inc = Path::new("/mnt/ext/rf/cargo-build-dir.toml");
        // No file yet.
        let (d, p) = setup(None);
        let e = include_plan(&p, inc).unwrap();
        assert!(matches!(&e, Edit::Include { from: None, .. }), "{e:?}");
        let record = d.path().join(RECORD_FILE);
        apply_recorded(&p, &[&e], &record).unwrap().1.unwrap();
        old_cargo_reads(&std::fs::read_to_string(&p).unwrap());
        let text = std::fs::read_to_string(include_file(&p)).unwrap();
        assert!(
            text.contains("{ path = \"/mnt/ext/rf/cargo-build-dir.toml\", optional = true }"),
            "{text}"
        );
        assert_eq!(include_plan(&p, inc).unwrap(), Edit::Present);
        // The included file lost: only that is written again.
        std::fs::remove_file(include_file(&p)).unwrap();
        let e = include_plan(&p, inc).unwrap();
        assert_eq!(apply(&p, &[&e]).unwrap(), None);
        assert_eq!(include_plan(&p, inc).unwrap(), Edit::Present);
        // An include list of the user's: appended to, both kept; undone back to theirs.
        let mine = "# mine\ninclude = [\"other.toml\"]\n\n[build]\njobs = 4\n";
        let (d, p) = setup(Some(mine));
        let e = include_plan(&p, inc).unwrap();
        let record = d.path().join(RECORD_FILE);
        apply_recorded(&p, &[&e], &record).unwrap().1.unwrap();
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(text.contains("\"other.toml\""), "{text}");
        assert!(includes(&p, inc).unwrap(), "{text}");
        old_cargo_reads(&text);
        assert!(
            text.contains("jobs = 4") && text.contains("# mine"),
            "{text}"
        );
        let undos = plan_undo(&record, d.path(), true).unwrap();
        assert_eq!(undos.len(), 1, "{undos:?}");
        undo(&undos[0], &record).unwrap();
        assert_eq!(std::fs::read_to_string(&p).unwrap(), mine);
        assert!(!include_file(&p).exists());
        // An entry the user added since stays; mmrc's goes, with its file.
        let e = include_plan(&p, inc).unwrap();
        apply_recorded(&p, &[&e], &record).unwrap().1.unwrap();
        let text = std::fs::read_to_string(&p).unwrap();
        std::fs::write(&p, text.replace("[\"other.toml\"", "[\"new.toml\"")).unwrap();
        let undos = plan_undo(&record, d.path(), true).unwrap();
        undo(&undos[0], &record).unwrap();
        assert_eq!(
            std::fs::read_to_string(&p).unwrap(),
            mine.replace("other.toml", "new.toml")
        );
        assert!(!include_file(&p).exists());
        // A single string include is kept as the list's first entry.
        let (_d, p) = setup(Some("include = \"one.toml\"\n"));
        let Edit::Include { to, .. } = include_plan(&p, inc).unwrap() else {
            panic!()
        };
        assert!(to.starts_with("[\"one.toml\", "), "{to}");
    }

    /// The tables earlier setups wrote, on which a cargo before 1.93 fails, move to the
    /// included file, whichever of the two files is planned; the user's entries stay.
    #[test]
    fn table_includes_move_to_the_included_file() {
        let bd = "/mnt/ext/rf/cargo-build-dir.toml";
        let table = |p: &str| format!("{{ path = \"{p}\", optional = true }}");
        let (d, p) = setup(Some(&format!(
            "include = [\"mine.toml\", {}, {}]\n",
            table(JF),
            table(bd)
        )));
        assert!(includes(&p, Path::new(bd)).unwrap());
        let e = include_plan(&p, Path::new(JF)).unwrap();
        assert!(matches!(e, Edit::Include { named: true, .. }), "{e:?}");
        let record = d.path().join(RECORD_FILE);
        apply_recorded(&p, &[&e], &record).unwrap().1.unwrap();
        assert_eq!(
            std::fs::read_to_string(&p).unwrap(),
            format!("include = [\"mine.toml\", {}]\n", quoted(&include_file(&p)))
        );
        for f in [JF, bd] {
            assert_eq!(include_plan(&p, Path::new(f)).unwrap(), Edit::Present);
        }
        // Undone: never back to the tables.
        let undos = plan_undo(&record, d.path(), true).unwrap();
        undo(&undos[0], &record).unwrap();
        assert_eq!(
            std::fs::read_to_string(&p).unwrap(),
            "include = [\"mine.toml\"]\n"
        );
    }

    /// An `[[include]]` array of tables (which cargo reads like `include = [...]`)
    /// keeps its form and its entries: ours is appended as one more table; a second plan is
    /// `Present`; undone by key after an edit of the user's, theirs stays as it was. Nothing
    /// replaces a table that is not a value.
    #[test]
    fn array_of_tables_include_keeps_its_form() {
        let inc = Path::new("/mnt/ext/rf/cargo-build-dir.toml");
        let mine = "[build]\njobs = 4\n\n# company\n[[include]]\npath = \"company.toml\"\n";
        let (d, p) = setup(Some(mine));
        let e = include_plan(&p, inc).unwrap();
        let record = d.path().join(RECORD_FILE);
        apply_recorded(&p, &[&e], &record).unwrap().1.unwrap();
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(
            text.contains("# company\n[[include]]\npath = \"company.toml\"\n"),
            "{text}"
        );
        assert_eq!(text.matches("[[include]]").count(), 2, "{text}");
        let v: toml::Value = toml::from_str(&text).unwrap();
        let list = v["include"].as_array().unwrap();
        assert_eq!(list.len(), 2, "{text}");
        assert_eq!(list[0]["path"].as_str(), Some("company.toml"));
        assert_eq!(list[1]["path"].as_str(), include_file(&p).to_str());
        assert_eq!(include_plan(&p, inc).unwrap(), Edit::Present);
        // Edited since: undone by key.
        std::fs::write(&p, format!("{text}\n[net]\nretry = 3\n")).unwrap();
        let undos = plan_undo(&record, d.path(), true).unwrap();
        assert_eq!(undos.len(), 1, "{undos:?}");
        undo(&undos[0], &record).unwrap();
        let text = std::fs::read_to_string(&p).unwrap();
        assert_eq!(text.matches("[[include]]").count(), 1, "{text}");
        assert!(text.contains("path = \"company.toml\""), "{text}");
        assert!(!text.contains(INCLUDE_FILE), "{text}");
        assert!(text.contains("retry = 3"), "{text}");
        // A key that is a table is never replaced by a value.
        let mut doc = "[include]\npath = \"x.toml\"\n"
            .parse::<toml_edit::DocumentMut>()
            .unwrap();
        assert!(set(&mut doc, INCLUDE, toml_edit::Value::from("y")).is_err());
        assert!(doc.to_string().contains("[include]"));
    }

    /// When the storage folder moves, the include of the old folder's build dir file
    /// is switched to the new one, the user's entries kept, an earlier setup's table moved to
    /// the included file; nothing includes it: `Present`. Undone, the user's include is back.
    #[test]
    fn include_switches_to_the_new_storage_folder() {
        let (old, new) = (
            Path::new("/mnt/a/mmrc/cargo-build-dir.toml"),
            Path::new("/mnt/b/mmrc/cargo-build-dir.toml"),
        );
        let mine = "include = [\"other.toml\"]\n";
        let (d, p) = setup(Some(mine));
        assert_eq!(include_switch_plan(&p, old, new).unwrap(), Edit::Present);
        let record = d.path().join(RECORD_FILE);
        let e = include_plan(&p, old).unwrap();
        apply_recorded(&p, &[&e], &record).unwrap().1.unwrap();
        let e = include_switch_plan(&p, old, new).unwrap();
        apply_recorded(&p, &[&e], &record).unwrap().1.unwrap();
        let text = std::fs::read_to_string(include_file(&p)).unwrap();
        assert!(!text.contains("/mnt/a/"), "{text}");
        assert!(
            text.contains("{ path = \"/mnt/b/mmrc/cargo-build-dir.toml\", optional = true }"),
            "{text}"
        );
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(text.contains("\"other.toml\""), "{text}");
        assert_eq!(include_plan(&p, new).unwrap(), Edit::Present);
        let undos = plan_undo(&record, d.path(), true).unwrap();
        undo(&undos[0], &record).unwrap();
        assert_eq!(std::fs::read_to_string(&p).unwrap(), mine);
        // A table, in either form.
        for text in [
            format!(
                "[[include]]\npath = \"{}\"\noptional = true\n",
                old.display()
            ),
            format!(
                "include = [{{ path = \"{}\", optional = true }}]\n",
                old.display()
            ),
        ] {
            let (_d, p) = setup(Some(&text));
            let e = include_switch_plan(&p, old, new).unwrap();
            apply(&p, &[&e]).unwrap();
            assert!(includes(&p, new).unwrap(), "{text}");
            assert!(!includes(&p, old).unwrap(), "{text}");
        }
    }
}
