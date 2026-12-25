//! Files a rustc invocation is expected to write.

use crate::args::{CrateType, EmitKind, RustcArgs};
use std::path::PathBuf;

/// How a target names what a link writes, as rustc's target options do: `{exe}` after a bin's
/// name, `{dll}` around a dynamic library's (dylib, cdylib, proc macro), `{staticlib}` around a
/// static library's.
struct Naming {
    exe: String,
    dll: (String, String),
    staticlib: (String, String),
}

/// rustc's defaults (Linux, the BSDs, bare metal, ...), with a dynamic library's suffix `dll`
/// and a bin's `exe`.
fn default_naming(exe: &str, dll: (&str, &str)) -> Naming {
    Naming {
        exe: exe.to_string(),
        dll: (dll.0.to_string(), dll.1.to_string()),
        staticlib: ("lib".to_string(), ".a".to_string()),
    }
}

/// The naming of the compile's target ([`RustcArgs::target_cfg`]); `None` if its cfg is not
/// known, or for a target whose naming mmrc doesn't know: Windows except on a Windows host
/// (whose side files, [`debug_objects`], mmrc knows there), UEFI (`.exe`, a `.dll` with its
/// import library, `.lib`), Emscripten (a `.js` beside the `.wasm`), and the GPU,
/// console and AIX targets whose rustc names differ from the defaults. Their outputs can't be
/// worked out, so they pass through. Otherwise the names rustc gives the target's links
/// ([`TargetCfg::names`](crate::toolchain::TargetCfg::names)) win over what `target_os`
/// suggests: an AVR bin (`none` OS) is `.elf`.
fn naming(args: &RustcArgs) -> Option<Naming> {
    let cfg = args.target_cfg.as_deref()?;
    let unknown = matches!(
        cfg.os.as_str(),
        "uefi" | "emscripten" | "cuda" | "amdhsa" | "vita" | "horizon" | "psp" | "vxworks" | "aix"
    );
    let windows = cfg.os == "windows" || cfg.family == "windows";
    if unknown || (windows && !cfg!(windows)) {
        return None;
    }
    let mut nm = if windows {
        let mut nm = default_naming(".exe", ("", ".dll"));
        if cfg.env == "msvc" {
            nm.staticlib = (String::new(), ".lib".to_string());
        }
        nm
    } else if cfg.is_apple() {
        default_naming("", ("lib", ".dylib"))
    } else if cfg.family == "wasm" {
        default_naming(".wasm", ("", ".wasm"))
    } else {
        default_naming("", ("lib", ".so"))
    };
    if let Some(names) = &cfg.names {
        if let Some(exe) = &names.exe {
            nm.exe.clone_from(exe);
        }
        if let Some(dll) = &names.dll {
            nm.dll.clone_from(dll);
        }
        if let Some(staticlib) = &names.staticlib {
            nm.staticlib.clone_from(staticlib);
        }
    }
    Some(nm)
}

fn base_name(args: &RustcArgs) -> Option<String> {
    if let Some(n) = &args.crate_name {
        return Some(n.clone());
    }
    let stem = args.input.as_ref()?.file_stem()?.to_str()?;
    Some(stem.replace('-', "_"))
}

fn out_dir(args: &RustcArgs) -> PathBuf {
    args.out_dir.clone().unwrap_or_else(|| args.cwd.clone())
}

/// Paths rustc will write, in `--emit` order (`link` expands per crate type). Empty when they
/// can't be worked out: no crate name, or a link other than an rlib's for a target whose naming
/// is not known ([`naming`]).
pub fn expected_outputs(args: &RustcArgs) -> Vec<PathBuf> {
    let Some(n) = base_name(args) else {
        return Vec::new();
    };
    let x = &args.extra_filename;
    let dir = out_dir(args);

    let mut out = Vec::new();
    let default_emit = [crate::args::Emit {
        kind: EmitKind::Link,
        path: None,
    }];
    let emits = if args.emit.is_empty() {
        &default_emit[..]
    } else {
        &args.emit[..]
    };
    for e in emits {
        if let Some(p) = &e.path {
            out.push(p.clone());
            continue;
        }
        match e.kind {
            EmitKind::Link => {
                if let Some(o) = &args.output {
                    out.push(o.clone());
                    continue;
                }
                let types: &[CrateType] = if args.test || args.crate_types.is_empty() {
                    &[CrateType::Bin]
                } else {
                    &args.crate_types
                };
                for t in types {
                    if let CrateType::Lib | CrateType::Rlib = t {
                        out.push(dir.join(format!("lib{n}{x}.rlib")));
                        continue;
                    }
                    let Some(nm) = naming(args) else {
                        return Vec::new();
                    };
                    let ((pre, suf), exe) = (&nm.dll, &nm.exe);
                    out.push(match t {
                        CrateType::Bin => dir.join(format!("{n}{x}{exe}")),
                        CrateType::Staticlib => {
                            let (pre, suf) = &nm.staticlib;
                            dir.join(format!("{pre}{n}{x}{suf}"))
                        }
                        _ => dir.join(format!("{pre}{n}{x}{suf}")),
                    });
                }
            }
            kind => out.push(dir.join(default_name(kind, &n, x))),
        }
    }
    out
}

/// The file name rustc gives `--emit` kind `kind` (not `link`) of crate `n` with extra
/// filename `x`: the same for every target.
fn default_name(kind: EmitKind, n: &str, x: &str) -> String {
    match kind {
        EmitKind::DepInfo => format!("{n}{x}.d"),
        EmitKind::Metadata => format!("lib{n}{x}.rmeta"),
        EmitKind::Asm => format!("{n}{x}.s"),
        EmitKind::LlvmIr => format!("{n}{x}.ll"),
        EmitKind::LlvmBc => format!("{n}{x}.bc"),
        EmitKind::Obj => format!("{n}{x}.o"),
        EmitKind::Mir => format!("{n}{x}.mir"),
        EmitKind::Link => unreachable!("a link's names depend on the target"),
    }
}

/// Where this invocation writes `--emit` kind `kind` (not `link`), if it emits it: its explicit
/// path, else the default in the out dir (`None` without a crate name). Unlike
/// [`expected_outputs`], known whatever the target.
pub fn emitted(args: &RustcArgs, kind: EmitKind) -> Option<PathBuf> {
    debug_assert!(kind != EmitKind::Link);
    let e = args.emit.iter().find(|e| e.kind == kind)?;
    if let Some(p) = &e.path {
        return Some(p.clone());
    }
    let n = base_name(args)?;
    Some(out_dir(args).join(default_name(kind, &n, &args.extra_filename)))
}

/// Unpacked debuginfo files in the out dir whose metadata `fresh` accepts (written by this
/// compile: the caller knows its start and how that filesystem's times compare): the objects
/// (`{n}{x}.*.o`) an Apple target's debug map names, and the split DWARF (`{n}{x}.*.dwo`) the
/// skeleton units elsewhere name (`-C split-debuginfo=unpacked`). rustc leaves them only for
/// unpacked debuginfo. On a Windows host, a Windows target's link side files too: its PDB
/// (`{n}{x}.pdb`) and a dynamic library's import library and exports (`{n}{x}.dll.lib`,
/// `{n}{x}.dll.exp`, `{n}{x}.dll.a`).
pub fn debug_objects(
    args: &RustcArgs,
    fresh: &dyn Fn(&std::path::Path, &std::fs::Metadata) -> bool,
) -> Vec<PathBuf> {
    let Some(prefix) = debug_prefix(args) else {
        return Vec::new();
    };
    let Ok(rd) = std::fs::read_dir(out_dir(args)) else {
        return Vec::new();
    };
    let mut found: Vec<PathBuf> = rd
        .filter_map(Result::ok)
        .filter(|e| {
            e.file_name()
                .to_str()
                .is_some_and(|name| debug_name(args, &prefix, name))
                && e.metadata().is_ok_and(|m| fresh(&e.path(), &m))
        })
        .map(|e| e.path())
        .collect();
    found.sort();
    found
}

/// Whether `p` is where this compile's unpacked debuginfo goes, by its name alone: a file
/// [`debug_objects`] would find. Directories compare by their components
/// ([`crate::key::lexical`]).
pub fn is_debug_object(args: &RustcArgs, p: &std::path::Path) -> bool {
    use crate::key::lexical;
    let Some(prefix) = debug_prefix(args) else {
        return false;
    };
    p.parent().map(lexical) == Some(lexical(&out_dir(args)))
        && p.file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|name| debug_name(args, &prefix, name))
}

/// `{n}{x}.`, what every unpacked debuginfo file of the compile is named after.
fn debug_prefix(args: &RustcArgs) -> Option<String> {
    base_name(args).map(|n| format!("{n}{}.", args.extra_filename))
}

/// `name` is `{prefix}*.o` or `{prefix}*.dwo`, or a link side file ([`side_file`]).
fn debug_name(args: &RustcArgs, prefix: &str, name: &str) -> bool {
    side_file(args, prefix, name)
        || (name
            .strip_suffix(".o")
            .or_else(|| name.strip_suffix(".dwo")))
        .is_some_and(|s| s.starts_with(prefix))
}

/// `name` is, on a Windows host compiling for a Windows target, one of the link side files
/// `{prefix}pdb`, `{prefix}dll.lib`, `{prefix}dll.exp`, `{prefix}dll.a`.
fn side_file(args: &RustcArgs, prefix: &str, name: &str) -> bool {
    cfg!(windows)
        && (args.target_cfg.as_deref()).is_some_and(|c| c.os == "windows" || c.family == "windows")
        && name
            .strip_prefix(prefix)
            .is_some_and(|rest| ["pdb", "dll.lib", "dll.exp", "dll.a"].contains(&rest))
}

/// Whether `p` is one of this compile's link side files ([`side_file`]): its PDB, a dynamic
/// library's import library and exports. The linker writes into them the paths of what it
/// read and wrote; what runs and what dependents link is the binary, which names its PDB by
/// file name only.
pub fn is_link_side_file(args: &RustcArgs, p: &std::path::Path) -> bool {
    let Some(prefix) = debug_prefix(args) else {
        return false;
    };
    is_debug_object(args, p)
        && p.file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|name| side_file(args, &prefix, name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::args::parse;
    use crate::toolchain::TargetCfg;
    use std::ffi::OsString;
    use std::path::Path;
    use std::sync::Arc;

    fn pa(v: &[&str]) -> RustcArgs {
        let argv: Vec<OsString> = v.iter().map(OsString::from).collect();
        parse(&argv, Path::new("/w")).unwrap()
    }

    /// `args` with the cfg `rustc --print cfg` gives for its target.
    fn with_cfg(mut args: RustcArgs, cfg: &str) -> RustcArgs {
        args.target_cfg = Some(Arc::new(TargetCfg::parse(cfg).unwrap()));
        args
    }

    const DARWIN: &str =
        "target_env=\"\"\ntarget_family=\"unix\"\ntarget_os=\"macos\"\ntarget_vendor=\"apple\"\n";
    const LINUX: &str = "target_env=\"gnu\"\ntarget_family=\"unix\"\ntarget_os=\"linux\"\n";

    /// The dynamic library extension comes from the target's cfg, not its triple; without
    /// a cfg a dynamic library's name can't be worked out.
    #[test]
    fn target_os_from_cfg() {
        let pm = || {
            pa(&[
                "--crate-name",
                "d",
                "l.rs",
                "--crate-type",
                "proc-macro",
                "--emit=link",
                "--out-dir",
                "/o",
            ])
        };
        assert_eq!(
            expected_outputs(&with_cfg(pm(), DARWIN)),
            pb(&["/o/libd.dylib"])
        );
        assert_eq!(
            expected_outputs(&with_cfg(pm(), LINUX)),
            pb(&["/o/libd.so"])
        );
        assert!(expected_outputs(&pm()).is_empty());
        // A triple that spells "apple" decides nothing.
        let mut tricky = with_cfg(pm(), LINUX);
        tricky.target = Some("x86_64-apple-linux".into());
        assert_eq!(expected_outputs(&tricky), pb(&["/o/libd.so"]));
        // An rlib needs no cfg.
        let lib = pa(&[
            "--crate-name",
            "d",
            "l.rs",
            "--crate-type",
            "lib",
            "--out-dir",
            "/o",
        ]);
        assert_eq!(expected_outputs(&lib), pb(&["/o/libd.rlib"]));
    }

    /// Bins and dynamic libraries are named as the target names them; a target whose naming
    /// isn't known can't have its outputs worked out (so it passes through, and no remote job
    /// is wasted on it).
    #[test]
    fn link_outputs_named_per_target() {
        const WASM: &str = "target_family=\"wasm\"\ntarget_os=\"unknown\"\n";
        const WASI: &str = "target_env=\"p1\"\ntarget_family=\"wasm\"\ntarget_os=\"wasi\"\n";
        const EMSCRIPTEN: &str =
            "target_family=\"unix\"\ntarget_family=\"wasm\"\ntarget_os=\"emscripten\"\n";
        const WINDOWS: &str =
            "target_env=\"msvc\"\ntarget_family=\"windows\"\ntarget_os=\"windows\"\n";
        const BARE: &str = "target_os=\"none\"\n";
        let link = |ty: &str| {
            pa(&[
                "--crate-name",
                "d",
                "l.rs",
                "--crate-type",
                ty,
                "--emit=dep-info,link",
                "-C",
                "extra-filename=-1",
                "--out-dir",
                "/o",
            ])
        };
        for cfg in [WASM, WASI] {
            assert_eq!(
                expected_outputs(&with_cfg(link("bin"), cfg)),
                pb(&["/o/d-1.d", "/o/d-1.wasm"])
            );
            assert_eq!(
                expected_outputs(&with_cfg(link("cdylib"), cfg)),
                pb(&["/o/d-1.d", "/o/d-1.wasm"])
            );
            assert_eq!(
                expected_outputs(&with_cfg(link("rlib"), cfg)),
                pb(&["/o/d-1.d", "/o/libd-1.rlib"])
            );
            assert_eq!(
                expected_outputs(&with_cfg(link("staticlib"), cfg)),
                pb(&["/o/d-1.d", "/o/libd-1.a"])
            );
        }
        // Windows names are known on a Windows host, whose side files (a PDB, an import
        // library) are found there.
        if cfg!(windows) {
            assert_eq!(
                expected_outputs(&with_cfg(link("bin"), WINDOWS)),
                pb(&["/o/d-1.d", "/o/d-1.exe"])
            );
            assert_eq!(
                expected_outputs(&with_cfg(link("cdylib"), WINDOWS)),
                pb(&["/o/d-1.d", "/o/d-1.dll"])
            );
            assert_eq!(
                expected_outputs(&with_cfg(link("staticlib"), WINDOWS)),
                pb(&["/o/d-1.d", "/o/d-1.lib"])
            );
        }
        let unknown: &[&str] = if cfg!(windows) {
            &[EMSCRIPTEN]
        } else {
            &[EMSCRIPTEN, WINDOWS]
        };
        for &cfg in unknown {
            for ty in ["bin", "cdylib", "staticlib"] {
                assert!(
                    expected_outputs(&with_cfg(link(ty), cfg)).is_empty(),
                    "{ty} for {cfg}"
                );
            }
            // An rlib is named the same everywhere.
            assert_eq!(
                expected_outputs(&with_cfg(link("rlib"), cfg)),
                pb(&["/o/d-1.d", "/o/libd-1.rlib"])
            );
        }
        // Bare metal (`thumbv7em-none-eabihf`) has rustc's default names.
        assert_eq!(
            expected_outputs(&with_cfg(link("bin"), BARE)),
            pb(&["/o/d-1.d", "/o/d-1"])
        );
        assert_eq!(
            expected_outputs(&with_cfg(link("staticlib"), BARE)),
            pb(&["/o/d-1.d", "/o/libd-1.a"])
        );
        // Without the target's cfg a bin's name can't be worked out either.
        assert!(expected_outputs(&link("bin")).is_empty());
    }

    /// The names rustc gives a target's links (`--print file-names`,
    /// [`TargetCfg::names`]) win over what `target_os` suggests: an AVR bin (`none` OS) is
    /// `.elf`. A crate type the probe got no name for keeps the OS's default.
    #[test]
    fn link_outputs_named_as_rustc_names_them() {
        use crate::toolchain::OutputNames;
        let link = |ty: &str, names: OutputNames| {
            let mut a = pa(&[
                "--crate-name",
                "d",
                "l.rs",
                "--crate-type",
                ty,
                "-C",
                "extra-filename=-1",
                "--out-dir",
                "/o",
            ]);
            let mut cfg = TargetCfg::parse("target_os=\"none\"\n").unwrap();
            cfg.names = Some(names);
            a.target_cfg = Some(Arc::new(cfg));
            a
        };
        let avr = OutputNames {
            exe: Some(".elf".into()),
            dll: None,
            staticlib: Some(("lib".into(), ".a".into())),
        };
        assert_eq!(
            expected_outputs(&link("bin", avr.clone())),
            pb(&["/o/d-1.elf"])
        );
        assert_eq!(
            expected_outputs(&link("cdylib", avr.clone())),
            pb(&["/o/libd-1.so"])
        );
        let odd = OutputNames {
            exe: Some(String::new()),
            dll: Some((String::new(), ".o".into())),
            staticlib: Some(("x".into(), ".lib".into())),
        };
        assert_eq!(
            expected_outputs(&link("proc-macro", odd.clone())),
            pb(&["/o/d-1.o"])
        );
        assert_eq!(
            expected_outputs(&link("staticlib", odd)),
            pb(&["/o/xd-1.lib"])
        );
    }

    fn pb(v: &[&str]) -> Vec<PathBuf> {
        v.iter().map(PathBuf::from).collect()
    }

    #[test]
    fn outputs_for_lib_with_metadata_and_link() {
        let a = pa(&[
            "--crate-name",
            "serde",
            "src/lib.rs",
            "--crate-type",
            "lib",
            "--emit=dep-info,metadata,link",
            "-C",
            "extra-filename=-abc",
            "--out-dir",
            "/t/deps",
        ]);
        assert_eq!(
            expected_outputs(&a),
            pb(&[
                "/t/deps/serde-abc.d",
                "/t/deps/libserde-abc.rmeta",
                "/t/deps/libserde-abc.rlib"
            ])
        );
    }

    #[test]
    fn outputs_for_proc_macro_macos_dylib() {
        let a = pa(&[
            "--crate-name",
            "d",
            "l.rs",
            "--crate-type",
            "proc-macro",
            "--emit=link",
            "-C",
            "extra-filename=-1",
            "--out-dir",
            "/o",
            "--target",
            "aarch64-apple-darwin",
        ]);
        let a = with_cfg(a, DARWIN);
        assert_eq!(expected_outputs(&a), pb(&["/o/libd-1.dylib"]));
        let l = pa(&[
            "--crate-name",
            "d",
            "l.rs",
            "--crate-type",
            "cdylib",
            "--emit=link",
            "--out-dir",
            "/o",
            "--target",
            "x86_64-unknown-linux-gnu",
        ]);
        let l = with_cfg(l, LINUX);
        assert_eq!(expected_outputs(&l), pb(&["/o/libd.so"]));
    }

    #[test]
    fn outputs_for_test_binary() {
        let a = pa(&[
            "--crate-name",
            "t",
            "l.rs",
            "--test",
            "--emit=dep-info,link",
            "-C",
            "extra-filename=-9",
            "--out-dir",
            "/o",
            "--crate-type",
            "lib",
        ]);
        assert_eq!(
            expected_outputs(&with_cfg(a, LINUX)),
            pb(&["/o/t-9.d", "/o/t-9"])
        );
    }

    #[test]
    fn dash_o_overrides_link_path() {
        let a = pa(&[
            "--crate-name",
            "t",
            "m.rs",
            "--emit=link",
            "--out-dir",
            "/o",
            "-o",
            "/x/y",
        ]);
        assert_eq!(expected_outputs(&a), pb(&["/x/y"]));
        let b = pa(&[
            "--crate-name",
            "t",
            "m.rs",
            "--emit=link=/p/q,dep-info",
            "--out-dir",
            "/o",
        ]);
        assert_eq!(expected_outputs(&b), pb(&["/p/q", "/o/t.d"]));
    }

    #[test]
    fn relative_paths_resolved_against_given_cwd() {
        let argv: Vec<OsString> = [
            "--crate-name",
            "c",
            "s.rs",
            "--out-dir",
            "t/deps",
            "-o",
            "out/bin",
            "--emit=link=x.rlib,dep-info",
            "-L",
            "dependency=t/deps",
            "--extern",
            "a=t/deps/liba.rlib",
        ]
        .iter()
        .map(OsString::from)
        .collect();
        let a = parse(&argv, Path::new("/work")).unwrap();
        assert_eq!(
            expected_outputs(&a),
            pb(&["/work/x.rlib", "/work/t/deps/c.d"])
        );
        let b = with_cfg(parse(&argv[..3], Path::new("/work")).unwrap(), LINUX);
        assert_eq!(expected_outputs(&b), pb(&["/work/c"]));
    }

    #[test]
    fn staticlib_and_default_bin() {
        let a = pa(&[
            "--crate-name",
            "s",
            "m.rs",
            "--crate-type",
            "staticlib",
            "--emit=link",
            "--out-dir",
            "/o",
        ]);
        assert_eq!(expected_outputs(&with_cfg(a, LINUX)), pb(&["/o/libs.a"]));
        let b = pa(&[
            "--crate-name",
            "b",
            "m.rs",
            "--emit=link",
            "--out-dir",
            "/o",
        ]);
        assert_eq!(expected_outputs(&with_cfg(b, DARWIN)), pb(&["/o/b"]));
    }

    #[test]
    fn debug_objects_filters_by_name_and_mtime() {
        let dir = tempfile::tempdir().unwrap();
        for f in [
            "foo-a.1.rcgu.o",
            "foo-a.2.rcgu.o",
            "foo-a.o",
            "foo-b.1.rcgu.o",
            "foo-a.d",
            // Split DWARF (`-C split-debuginfo=unpacked` off Apple).
            "foo-a.1.rcgu.dwo",
            "foo-b.1.rcgu.dwo",
            "foo-a.dwo",
        ] {
            std::fs::write(dir.path().join(f), "").unwrap();
        }
        let a = pa(&[
            "--crate-name",
            "foo",
            "m.rs",
            "-C",
            "extra-filename=-a",
            "--out-dir",
            dir.path().to_str().unwrap(),
        ]);
        let got = debug_objects(&a, &|_, _| true);
        assert_eq!(
            got,
            vec![
                dir.path().join("foo-a.1.rcgu.dwo"),
                dir.path().join("foo-a.1.rcgu.o"),
                dir.path().join("foo-a.2.rcgu.o")
            ]
        );
        assert!(debug_objects(&a, &|_, _| false).is_empty());
    }
}
