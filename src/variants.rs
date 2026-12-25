//! Feature variants of a unit across the store's entries, for `doctor`.
//!
//! mmrc can't unify features: a package built with two feature sets is two compiles and two
//! entries. Each entry records its [`UnitInfo`]; [`find`] groups the entries of every store by
//! package, version, target, crate types and profile and reports those built with more than one
//! feature set. It also counts how many entries each registry unit has ([`Spread`]): features
//! that differ anywhere below a crate change its `-C metadata`, so one feature set can still
//! be several compiles.

use crate::args::{CrateType, RustcArgs};
use crate::store::{self, UnitInfo};
use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::io;
use std::path::PathBuf;

/// The `-C` options that make up an entry's profile summary, sorted.
const PROFILE_KEYS: &[&str] = &[
    "debug-assertions",
    "debuginfo",
    "opt-level",
    "overflow-checks",
    "panic",
];

/// The cargo unit `args` compiles:
/// - package and version: cargo's `CARGO_PKG_NAME` and `CARGO_PKG_VERSION` (outside cargo, the
///   crate name and `""`);
/// - target: the `--target` triple, else `host`;
/// - crate types (`bin` when none is given);
/// - profile: the `-C` opt-level, debuginfo, debug-assertions, overflow-checks and panic given
///   (the last of each), sorted, as `k=v` joined by `,`;
/// - features: the sorted `--cfg feature="x"` values.
///
/// Flags are read as the parser reads them ([`crate::args::flag_values`]).
pub fn unit_info(args: &RustcArgs, env: &[(String, String)], host: &str) -> UnitInfo {
    let var = |name: &str| env.iter().rev().find(|(k, _)| k == name).map(|(_, v)| v);
    let mut features: Vec<String> = crate::args::flag_values(&args.argv, &["--cfg"])
        .iter()
        .filter_map(|v| v.strip_prefix("feature=\"")?.strip_suffix('"'))
        .map(str::to_string)
        .collect();
    let codegen = crate::args::flag_values(&args.argv, &["-C", "--codegen"]);
    let mut profile = BTreeMap::new();
    for value in &codegen {
        if let Some((k, v)) = value.split_once('=')
            && PROFILE_KEYS.contains(&k)
        {
            profile.insert(k, v);
        }
    }
    features.sort();
    features.dedup();
    let crate_types = if args.crate_types.is_empty() {
        vec![crate_type_name(CrateType::Bin).to_string()]
    } else {
        let mut names: Vec<String> = (args.crate_types.iter())
            .map(|t| crate_type_name(*t).to_string())
            .collect();
        // `--crate-type rlib --crate-type lib` and `lib,rlib` are one unit's.
        names.sort();
        names.dedup();
        names
    };
    UnitInfo {
        package: var("CARGO_PKG_NAME")
            .or(args.crate_name.as_ref())
            .cloned()
            .unwrap_or_default(),
        version: var("CARGO_PKG_VERSION").cloned().unwrap_or_default(),
        target: args.target.clone().unwrap_or_else(|| host.to_string()),
        crate_types,
        profile: profile
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join(","),
        features,
    }
}

/// The `--crate-type` spelling of `t`.
fn crate_type_name(t: CrateType) -> &'static str {
    match t {
        CrateType::Bin => "bin",
        CrateType::Lib => "lib",
        CrateType::Rlib => "rlib",
        CrateType::Dylib => "dylib",
        CrateType::Cdylib => "cdylib",
        CrateType::Staticlib => "staticlib",
        CrateType::ProcMacro => "proc-macro",
    }
}

/// A package built at one version, for one target, as the same crate types and with the same
/// profile, with more than one feature set.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Variant {
    pub package: String,
    pub version: String,
    pub target: String,
    pub crate_types: Vec<String>,
    /// [`UnitInfo::profile`].
    pub profile: String,
    /// Each feature set and how many entries have it, most entries first.
    pub feature_sets: Vec<(Vec<String>, u64)>,
}

/// What [`find`] found.
#[derive(Debug, Default)]
pub struct Found {
    pub variants: Vec<Variant>,
    /// The registry units' entries.
    pub registry: Spread,
    /// The stores whose entries couldn't be read, and why (the variants are the others').
    pub unreadable: Vec<(PathBuf, io::Error)>,
}

/// The entries of registry (and git) dependencies by unit: package, version, target, crate
/// types, profile, and whether it was a check (metadata only).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Spread {
    /// Units.
    pub units: u64,
    /// Their entries: each a compile of its own.
    pub entries: u64,
    /// Units with [`SPREAD_MANY`] entries or more.
    pub many: u64,
    /// The compile time, in ms, of each unit's entries past its first.
    pub extra_ms: u64,
}

/// A registry unit with this many entries or more is built in many variants.
pub const SPREAD_MANY: u64 = 3;

/// [`Spread`]s with at least this many units built in many variants are worth a workspace-hack.
pub const SPREAD_UNITS_MIN: u64 = 10;

impl Spread {
    /// Worth a workspace-hack: at least [`SPREAD_UNITS_MIN`] units with [`SPREAD_MANY`] or more
    /// entries.
    pub fn worth_unifying(&self) -> bool {
        self.many >= SPREAD_UNITS_MIN
    }

    /// In two lines: what the variants cost, and what unifies them.
    pub fn report(&self) -> String {
        let per = self.entries as f64 / self.units.max(1) as f64;
        format!(
            "{} registry units are stored in {} variants ({per:.1} each; {} units in {} or \
             more): the variants past each unit's first took {} CPU-s to compile\n\
             Each feature set cargo picks per invocation (`cargo test -p a`, then `-p b`) \
             builds its dependencies again; a workspace-hack crate (`cargo hakari`, \
             https://docs.rs/cargo-hakari) unifies them so each builds once",
            self.units,
            self.entries,
            self.many,
            SPREAD_MANY,
            self.extra_ms / 1000,
        )
    }
}

/// Whether entry `e` compiled a registry or git dependency: its sources are under cargo's
/// `registry/src` or `git/checkouts`.
fn from_registry(e: &store::Entry) -> bool {
    e.manifest.files.iter().any(|f| {
        let f = f.to_string_lossy();
        [
            "registry/src/",
            "registry\\src\\",
            "git/checkouts/",
            "git\\checkouts\\",
        ]
        .iter()
        .any(|n| f.contains(n))
    })
}

/// Whether entry `e` is a check: it wrote no code, only metadata.
fn check_only(e: &store::Entry) -> bool {
    !e.outputs.iter().any(|o| {
        let p = o.path.rsplit(['/', '\\']).next().unwrap_or_default();
        !p.ends_with(".rmeta") && !p.ends_with(".d")
    })
}

/// The variants in the stores at `stores` (read, not opened: a root that isn't a directory is
/// skipped, and nothing is created): each (package, version, target, crate types, profile)
/// whose entries have more than one feature set, most sets first (then most entries, then by
/// unit). Entries without unit info are skipped. A store that can't be read is listed in
/// [`Found::unreadable`] and hides only its own entries.
pub fn find(stores: &[PathBuf]) -> Found {
    type Unit = (String, String, String, Vec<String>, String);
    let mut groups: HashMap<Unit, HashMap<Vec<String>, u64>> = HashMap::new();
    let mut registry: HashMap<(Unit, bool), Vec<u64>> = HashMap::new();
    let mut unreadable = Vec::new();
    for root in stores.iter().filter(|r| r.is_dir()) {
        let read = store::read_entries(root, &mut |_, e| {
            if let Some(u) = &e.unit {
                // Sorted here too: entries stored before unit_info sorted them.
                let mut crate_types = u.crate_types.clone();
                crate_types.sort();
                crate_types.dedup();
                let key = (
                    u.package.clone(),
                    u.version.clone(),
                    u.target.clone(),
                    crate_types,
                    u.profile.clone(),
                );
                if from_registry(e) {
                    (registry.entry((key.clone(), check_only(e))).or_default()).push(e.compile_ms);
                }
                *groups
                    .entry(key)
                    .or_default()
                    .entry(u.features.clone())
                    .or_default() += 1;
            }
        });
        if let Err(e) = read {
            unreadable.push((root.clone(), e));
        }
    }
    let mut v: Vec<Variant> = groups
        .into_iter()
        .filter(|(_, sets)| sets.len() > 1)
        .map(|((package, version, target, crate_types, profile), sets)| {
            let mut feature_sets: Vec<(Vec<String>, u64)> = sets.into_iter().collect();
            feature_sets.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            Variant {
                package,
                version,
                target,
                crate_types,
                profile,
                feature_sets,
            }
        })
        .collect();
    let entries = |v: &Variant| v.feature_sets.iter().map(|s| s.1).sum::<u64>();
    fn unit(v: &Variant) -> (&String, &String, &String, &Vec<String>, &String) {
        (
            &v.package,
            &v.version,
            &v.target,
            &v.crate_types,
            &v.profile,
        )
    }
    v.sort_by(|a, b| {
        (b.feature_sets.len(), entries(b))
            .cmp(&(a.feature_sets.len(), entries(a)))
            .then_with(|| unit(a).cmp(&unit(b)))
    });
    let mut spread = Spread::default();
    for mut ms in registry.into_values() {
        let n = ms.len() as u64;
        spread.units += 1;
        spread.entries += n;
        spread.many += u64::from(n >= SPREAD_MANY);
        ms.sort_unstable();
        spread.extra_ms += ms.iter().skip(1).sum::<u64>();
    }
    Found {
        variants: v,
        registry: spread,
        unreadable,
    }
}

/// `v` as text: the first `limit` variants (named with their target, crate types and profile, so
/// units of one package can be told apart), each feature set with its number of entries, then the
/// `cargo hakari` recommendation as the last line.
pub fn report(v: &[Variant], limit: usize) -> String {
    let mut out = format!(
        "{} package{} built with more than one feature set (each set is a separate compile):\n",
        v.len(),
        if v.len() == 1 { "" } else { "s" }
    );
    for x in v.iter().take(limit) {
        let profile = if x.profile.is_empty() {
            "rustc defaults"
        } else {
            &x.profile
        };
        let _ = writeln!(
            out,
            "  {} {} ({}, {}, profile {profile}): {} feature sets",
            x.package,
            x.version,
            x.target,
            x.crate_types.join(","),
            x.feature_sets.len()
        );
        for (features, n) in &x.feature_sets {
            let list = if features.is_empty() {
                "(no features)".to_string()
            } else {
                features.join(", ")
            };
            let s = if *n == 1 { "entry" } else { "entries" };
            let _ = writeln!(out, "    {n} {s}: {list}");
        }
    }
    if v.len() > limit {
        let _ = writeln!(out, "  ... and {} more", v.len() - limit);
    }
    out.push_str(
        "Consider `cargo hakari` (https://docs.rs/cargo-hakari): a workspace-hack crate unifies \
         features so each package builds once\n",
    );
    out
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::depinfo::DepInfo;
    use crate::store::{Entry, Store};
    use std::ffi::OsString;

    pub(crate) fn unit(package: &str, features: &[&str]) -> UnitInfo {
        UnitInfo {
            package: package.into(),
            version: "1.0.0".into(),
            target: "aarch64-apple-darwin".into(),
            crate_types: vec!["lib".into()],
            profile: "debuginfo=2,opt-level=0".into(),
            features: features.iter().map(|f| f.to_string()).collect(),
        }
    }

    pub(crate) fn entry(unit: Option<UnitInfo>) -> Entry {
        Entry {
            outputs: vec![],
            stdout: vec![],
            stderr: vec![],
            manifest: DepInfo::default(),
            dir_bound: false,
            compile_ms: 0,
            prekey: None,
            unit,
            remote: false,
        }
    }

    /// A store at `root` holding these entries.
    pub(crate) fn store_with(root: &std::path::Path, entries: &[Entry]) {
        let s = Store::open(root, u64::MAX).unwrap();
        for (i, e) in entries.iter().enumerate() {
            s.put(&[i as u8 + 1; 32], e).unwrap();
        }
    }

    fn parse(argv: &[&str]) -> RustcArgs {
        let argv: Vec<OsString> = argv.iter().map(OsString::from).collect();
        crate::args::parse(&argv, std::path::Path::new("/w")).unwrap()
    }

    #[test]
    fn unit_info_from_cargo_args() {
        let args = parse(&[
            "--crate-name",
            "serde",
            "--edition=2021",
            "src/lib.rs",
            "--crate-type",
            "lib",
            "--emit=dep-info,metadata,link",
            "-C",
            "opt-level=3",
            "-Cpanic=abort",
            "-C",
            "embed-bitcode=no",
            "--codegen=debuginfo=2",
            "-C",
            "opt-level=1",
            "--cfg",
            "feature=\"std\"",
            "--cfg",
            "feature=\"derive\"",
            "--cfg=docsrs",
            "--check-cfg",
            "cfg(feature, values(\"derive\", \"std\", \"alloc\"))",
            "--target",
            "x86_64-unknown-linux-gnu",
        ]);
        let env = vec![
            ("CARGO_PKG_NAME".to_string(), "serde".to_string()),
            ("CARGO_PKG_VERSION".to_string(), "1.0.0".to_string()),
        ];
        let u = unit_info(&args, &env, "aarch64-apple-darwin");
        assert_eq!(u.features, ["derive", "std"]);
        assert_eq!(u.package, "serde");
        assert_eq!(u.version, "1.0.0");
        assert_eq!(u.target, "x86_64-unknown-linux-gnu");
        assert_eq!(u.crate_types, ["lib"]);
        assert_eq!(u.profile, "debuginfo=2,opt-level=1,panic=abort");

        // Outside cargo, on the host: the crate name, no version, the host triple; a crate
        // without `--crate-type` is a bin.
        let args = parse(&["main.rs", "--crate-name", "m"]);
        let u = unit_info(&args, &[], "aarch64-apple-darwin");
        assert_eq!(
            u,
            UnitInfo {
                package: "m".into(),
                version: String::new(),
                target: "aarch64-apple-darwin".into(),
                crate_types: vec!["bin".into()],
                profile: String::new(),
                features: vec![],
            }
        );

        // Crate types in any order, or repeated, are one unit's.
        let types = |argv: &[&str]| unit_info(&parse(argv), &[], "h").crate_types;
        let one = types(&["lib.rs", "--crate-type", "rlib", "--crate-type", "lib"]);
        assert_eq!(one, ["lib", "rlib"]);
        assert_eq!(types(&["lib.rs", "--crate-type=lib,rlib,lib"]), one);

        // Flags as the parser reads them: a `-C` ending a short cluster counts; another
        // flag's value that spells `-C…` or `--cfg=…` does not.
        let u = unit_info(
            &parse(&[
                "lib.rs",
                "-gCopt-level=3",
                "-L",
                "-Cpanic=abort",
                "-L",
                "--cfg=feature=\"x\"",
                "--cfg",
                "feature=\"y\"",
            ]),
            &[],
            "h",
        );
        assert_eq!(u.profile, "opt-level=3");
        assert_eq!(u.features, ["y"]);
    }

    /// An entry of registry package `package` with `features`, compiled in `ms`, writing
    /// `outputs`.
    pub(crate) fn registry_entry(package: &str, features: &[&str], ms: u64, rlib: bool) -> Entry {
        let mut e = entry(Some(unit(package, features)));
        e.compile_ms = ms;
        e.manifest.files = vec![
            format!(
                "/h/.cargo/registry/src/index.crates.io-1949cf8c6b5b557f/{package}-1.0.0/src/lib.rs"
            )
            .into(),
        ];
        let out = |ext: &str| crate::store::OutputRef {
            path: format!("@MMRC_TARGET@/debug/deps/lib{package}-0.{ext}"),
            digest: [0; 32],
            exec: false,
            size: 0,
        };
        e.outputs = vec![out("d"), out("rmeta")];
        if rlib {
            e.outputs.push(out("rlib"));
        }
        e
    }

    /// Registry units are counted by their entries, a check apart from a build, workspace
    /// members left out: past [`SPREAD_UNITS_MIN`] units with [`SPREAD_MANY`] entries or more,
    /// the spread is worth a workspace-hack, at the cost of the entries past each unit's first.
    #[test]
    fn registry_spread_counts_entries_per_unit() {
        let td = tempfile::tempdir().unwrap();
        let mut entries = Vec::new();
        for i in 0..SPREAD_UNITS_MIN {
            let pkg = format!("dep{i}");
            for (n, f) in [&["a"][..], &["b"][..], &["a"][..]].iter().enumerate() {
                entries.push(registry_entry(&pkg, f, 1000 * (n as u64 + 1), true));
            }
            // A check of it: a unit of its own.
            entries.push(registry_entry(&pkg, &["a"], 500, false));
        }
        // A workspace member: not counted.
        entries.push(entry(Some(unit("app", &[]))));
        store_with(&td.path().join("s"), &entries);
        let r = find(&[td.path().join("s")]).registry;
        let n = SPREAD_UNITS_MIN;
        assert_eq!(
            r,
            Spread {
                units: 2 * n,
                entries: 4 * n,
                many: n,
                extra_ms: 5000 * n,
            }
        );
        assert!(r.worth_unifying());
        let text = r.report();
        assert_eq!(text.lines().count(), 2, "{text}");
        assert!(text.contains("cargo hakari"), "{text}");
        assert!(!text.contains("  "), "{text}");
        assert!(text.contains(&format!("{} CPU-s", 5 * n)), "{text}");
        let few = Spread { many: n - 1, ..r };
        assert!(!few.worth_unifying());
    }

    #[test]
    fn variants_grouped() {
        let td = tempfile::tempdir().unwrap();
        store_with(
            &td.path().join("a"),
            &[
                entry(Some(unit("serde", &["derive"]))),
                entry(Some(unit("serde", &["derive", "std"]))),
                // One feature set only: not a variant.
                entry(Some(unit("libc", &["std"]))),
                entry(Some(unit("libc", &["std"]))),
            ],
        );
        // A second store counts too.
        store_with(
            &td.path().join("b"),
            &[entry(Some(unit("serde", &["derive"])))],
        );
        let v = find(&[td.path().join("a"), td.path().join("b")]).variants;
        assert_eq!(
            v,
            [Variant {
                package: "serde".into(),
                version: "1.0.0".into(),
                target: "aarch64-apple-darwin".into(),
                crate_types: vec!["lib".into()],
                profile: "debuginfo=2,opt-level=0".into(),
                feature_sets: vec![
                    (vec!["derive".into()], 2),
                    (vec!["derive".into(), "std".into()], 1)
                ],
            }]
        );
    }

    /// Units of one package that differ in profile or crate types are not variants of
    /// each other: a debug and a release build with one feature set each are not reported.
    #[test]
    fn debug_and_release_are_not_variants() {
        let release = |features: &[&str]| UnitInfo {
            profile: "opt-level=3".into(),
            ..unit("serde", features)
        };
        let proc_macro = |features: &[&str]| UnitInfo {
            crate_types: vec!["proc-macro".into()],
            ..unit("serde", features)
        };
        let td = tempfile::tempdir().unwrap();
        store_with(
            &td.path().join("a"),
            &[
                entry(Some(unit("serde", &["derive"]))),
                entry(Some(release(&["derive", "std"]))),
                entry(Some(proc_macro(&[]))),
            ],
        );
        assert_eq!(find(&[td.path().join("a")]).variants, []);

        // A second feature set in release: that profile's variant only.
        store_with(
            &td.path().join("b"),
            &[
                entry(Some(unit("serde", &["derive"]))),
                entry(Some(release(&["derive", "std"]))),
                entry(Some(release(&["std"]))),
            ],
        );
        let v = find(&[td.path().join("b")]).variants;
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].profile, "opt-level=3");
        assert_eq!(v[0].feature_sets.len(), 2);
    }

    /// Most feature sets first; a store root that doesn't exist is skipped, not created.
    #[test]
    fn variants_most_sets_first() {
        let td = tempfile::tempdir().unwrap();
        store_with(
            &td.path().join("a"),
            &[
                entry(Some(unit("serde", &[]))),
                entry(Some(unit("serde", &["std"]))),
                entry(Some(unit("tokio", &[]))),
                entry(Some(unit("tokio", &["rt"]))),
                entry(Some(unit("tokio", &["rt", "net"]))),
            ],
        );
        let missing = td.path().join("missing");
        let v = find(&[td.path().join("a"), missing.clone()]).variants;
        let names: Vec<_> = v.iter().map(|v| v.package.as_str()).collect();
        assert_eq!(names, ["tokio", "serde"]);
        assert!(!missing.exists());
    }

    /// A store that can't be opened doesn't hide the others'
    /// variants.
    #[cfg(unix)]
    #[test]
    fn unopenable_store_hides_only_itself() {
        use crate::sys::fs::PermissionsExt;
        let td = tempfile::tempdir().unwrap();
        store_with(
            &td.path().join("a"),
            &[
                entry(Some(unit("serde", &["derive"]))),
                entry(Some(unit("serde", &["std"]))),
            ],
        );
        // Read-only and empty: opening it as a store fails (it can't create its dirs).
        let ro = td.path().join("ro");
        std::fs::create_dir(&ro).unwrap();
        std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o500)).unwrap();
        let found = find(&[ro.clone(), td.path().join("a")]);
        assert_eq!(found.variants.len(), 1);
        assert!(found.unreadable.is_empty(), "{:?}", found.unreadable);
        assert!(!ro.join("entries").exists(), "find created a store");
        std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o700)).unwrap();
        // One whose entries can't be read is named, and still hides only itself.
        let b = td.path().join("b");
        store_with(&b, &[entry(Some(unit("libc", &["std"])))]);
        let entries = b.join("entries");
        std::fs::set_permissions(&entries, std::fs::Permissions::from_mode(0o000)).unwrap();
        let found = find(&[b.clone(), td.path().join("a")]);
        std::fs::set_permissions(&entries, std::fs::Permissions::from_mode(0o700)).unwrap();
        if std::fs::metadata(&entries).is_ok() && found.unreadable.is_empty() {
            // Running as root: permissions don't stop a read.
            return;
        }
        assert_eq!(found.variants.len(), 1);
        let named: Vec<&PathBuf> = found.unreadable.iter().map(|(p, _)| p).collect();
        assert_eq!(named, [&b]);
    }

    #[test]
    fn entries_without_unit_info_still_load() {
        let td = tempfile::tempdir().unwrap();
        store_with(
            &td.path().join("a"),
            &[
                entry(None),
                entry(Some(unit("serde", &["derive"]))),
                entry(None),
                entry(Some(unit("serde", &["std"]))),
            ],
        );
        let v = find(&[td.path().join("a")]).variants;
        assert_eq!(v.len(), 1);
        assert_eq!(
            v[0].feature_sets,
            [
                (vec!["derive".to_string()], 1),
                (vec!["std".to_string()], 1)
            ]
        );
        // Only entries without unit info: nothing to report.
        let td = tempfile::tempdir().unwrap();
        store_with(&td.path().join("a"), &[entry(None), entry(None)]);
        assert_eq!(find(&[td.path().join("a")]).variants, []);
    }

    #[test]
    fn report_lists_variants_and_recommends_hakari() {
        let v: Vec<Variant> = (0..3)
            .map(|i| Variant {
                package: format!("p{i}"),
                version: "1.0.0".into(),
                target: "aarch64-apple-darwin".into(),
                crate_types: vec!["lib".into()],
                profile: if i == 0 {
                    "opt-level=3".into()
                } else {
                    String::new()
                },
                feature_sets: vec![(vec![], 2), (vec!["derive".into(), "std".into()], 1)],
            })
            .collect();
        let r = report(&v, 2);
        assert!(
            r.contains("p0 1.0.0 (aarch64-apple-darwin, lib, profile opt-level=3): 2 feature sets"),
            "{r}"
        );
        assert!(r.contains("2 entries: (no features)"), "{r}");
        assert!(r.contains("1 entry: derive, std"), "{r}");
        assert!(
            r.contains("p1 1.0.0 (aarch64-apple-darwin, lib, profile rustc defaults)"),
            "{r}"
        );
        assert!(!r.contains("p2 1.0.0"), "{r}");
        assert!(r.contains("and 1 more"), "{r}");
        let last = r.trim_end().lines().last().unwrap();
        assert!(last.contains("cargo hakari"), "{r}");
    }
}
