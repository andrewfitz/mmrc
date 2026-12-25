//! Parsing of rustc command lines.

use crate::daemon::stats::PassthroughReason;
use crate::toolchain::TargetCfg;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// A `--crate-type` value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CrateType {
    Bin,
    Lib,
    Rlib,
    Dylib,
    Cdylib,
    Staticlib,
    ProcMacro,
}

/// An `--emit` output kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmitKind {
    DepInfo,
    Metadata,
    Link,
    Asm,
    LlvmIr,
    LlvmBc,
    Obj,
    Mir,
}

/// One `--emit` item, with its optional explicit path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Emit {
    pub kind: EmitKind,
    pub path: Option<PathBuf>,
}

/// The kind of a `-L` search path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LibPathKind {
    Dependency,
    Crate,
    Native,
    Framework,
    All,
}

/// A `--extern name[=path]` item (`priv:`/`noprelude:` prefixes are dropped).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Extern {
    pub name: String,
    pub path: Option<PathBuf>,
}

/// A `-l [kind[:mods]=]name[:rename]` item. `kind` excludes modifiers and
/// `name` excludes the rename; the full text stays in `RustcArgs::argv`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeLib {
    pub kind: Option<String>,
    pub name: String,
}

/// The interesting parts of a rustc invocation.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RustcArgs {
    /// After `@argfile` expansion, program excluded.
    pub argv: Vec<String>,
    /// Working directory the command line was parsed against.
    pub cwd: PathBuf,
    /// Absolute (joined with cwd).
    pub input: Option<PathBuf>,
    /// The crate root was given relative to the working dir, without a root (cargo does that for
    /// path packages under the workspace root, run from the workspace root: the checkout root).
    /// A Unix client's `/a/b` read on Windows has a root: not relative.
    pub input_relative: bool,
    pub crate_name: Option<String>,
    /// Empty means rustc default (Bin).
    pub crate_types: Vec<CrateType>,
    pub emit: Vec<Emit>,
    pub out_dir: Option<PathBuf>,
    /// `-o`.
    pub output: Option<PathBuf>,
    /// `-C extra-filename`, empty if absent.
    pub extra_filename: String,
    pub externs: Vec<Extern>,
    pub lib_paths: Vec<(LibPathKind, PathBuf)>,
    pub native_libs: Vec<NativeLib>,
    pub target: Option<String>,
    pub linker: Option<PathBuf>,
    pub incremental: bool,
    /// `-C linker-plugin-lto` (enabled; the last occurrence wins).
    pub linker_plugin_lto: bool,
    /// `-C split-debuginfo` value, if given (the last occurrence wins).
    pub split_debuginfo: Option<String>,
    /// Debuginfo is on: `-g`, or a `-C debuginfo` other than `0`/`none`, the last of them wins
    /// (as rustc picks between the two).
    pub debuginfo: bool,
    pub test: bool,
    /// `-vV`, `-V`, `--version`, `--print`, `-h`, `--help`, `--explain`, or no input.
    pub info_only: bool,
    /// What `rustc --print cfg` says about the compile's target (the host without `--target`):
    /// filled in by whoever runs the compile ([`crate::toolchain::target_cfg`]); `None` until then.
    pub target_cfg: Option<Arc<TargetCfg>>,
}

/// How many values a known flag takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Arity {
    /// No value (`--test`, `-g`).
    None,
    /// One value: in the same argument (`-Cx=y`, `-Lpath`, `--flag=v`) or the next one.
    One,
    /// An optional value, only in the same argument (`-Cx=y`, `--flag=v`), never the next one.
    /// None of rustc 1.88..=1.101's flags is like this; the parser honours it all the same.
    Joined,
}

/// Every flag rustc 1.88..=1.101 accepts that cargo or users pass, stable and unstable, with its
/// arity. Short flags (`-X`) take a value in the same argument (`-Lpath`) or the next one; a
/// cluster of valueless ones (`-vV`) is several flags. Long flags match exactly.
pub const KNOWN_FLAGS: &[(&str, Arity)] = &[
    ("-h", Arity::None),
    ("--help", Arity::None),
    ("-V", Arity::None),
    ("--version", Arity::None),
    ("-v", Arity::None),
    ("--verbose", Arity::None),
    ("-g", Arity::None),
    ("-O", Arity::None),
    ("--test", Arity::None),
    ("-C", Arity::One),
    ("--codegen", Arity::One),
    ("-Z", Arity::One),
    ("-L", Arity::One),
    ("-l", Arity::One),
    ("-o", Arity::One),
    ("-A", Arity::One),
    ("--allow", Arity::One),
    ("-W", Arity::One),
    ("--warn", Arity::One),
    ("-D", Arity::One),
    ("--deny", Arity::One),
    ("-F", Arity::One),
    ("--forbid", Arity::One),
    ("--force-warn", Arity::One),
    ("--cap-lints", Arity::One),
    ("--cfg", Arity::One),
    ("--check-cfg", Arity::One),
    ("--crate-name", Arity::One),
    ("--crate-type", Arity::One),
    ("--edition", Arity::One),
    ("--emit", Arity::One),
    ("--print", Arity::One),
    ("--out-dir", Arity::One),
    ("--explain", Arity::One),
    ("--target", Arity::One),
    ("--extern", Arity::One),
    ("--sysroot", Arity::One),
    ("--error-format", Arity::One),
    ("--json", Arity::One),
    ("--color", Arity::One),
    ("--diagnostic-width", Arity::One),
    ("--remap-path-prefix", Arity::One),
    ("--remap-path-scope", Arity::One),
    ("--env-set", Arity::One),
    ("-j", Arity::One),
    ("--jobs", Arity::One),
    ("--jobs-frontend", Arity::One),
    ("--jobs-backend", Arity::One),
    ("--jobs-linker", Arity::One),
];

/// A rustc command line: parsed, or why it can't be cached (it goes to rustc unchanged).
#[derive(Debug, Clone, PartialEq, Eq)]
// One per request, moved once: boxing the common case buys nothing.
#[allow(clippy::large_enum_variant)]
pub enum Parsed {
    Args(RustcArgs),
    /// [`PassthroughReason::UnknownFlag`] for a flag not in [`KNOWN_FLAGS`];
    /// [`PassthroughReason::Unparseable`] for anything else (non-UTF-8, `@argfile` errors,
    /// source on stdin, a missing or bad value, two inputs).
    Unsupported(PassthroughReason),
}

impl Parsed {
    /// The parsed arguments, panicking on an unsupported command line (tests).
    #[cfg(test)]
    pub fn unwrap(self) -> RustcArgs {
        match self {
            Parsed::Args(a) => a,
            Parsed::Unsupported(r) => panic!("unsupported command line: {r:?}"),
        }
    }
}

fn arity(flag: &str) -> Option<Arity> {
    KNOWN_FLAGS
        .iter()
        .find(|(f, _)| *f == flag)
        .map(|&(_, a)| a)
}

fn unparseable<T>() -> Result<T, PassthroughReason> {
    Err(PassthroughReason::Unparseable)
}

fn expand_argfiles(argv: &[OsString], cwd: &Path) -> Result<Vec<String>, PassthroughReason> {
    let mut out = Vec::with_capacity(argv.len());
    for a in argv {
        let a = a.to_str().ok_or(PassthroughReason::Unparseable)?;
        match a.strip_prefix('@') {
            Some(path) if path.starts_with("shell:") => return unparseable(),
            Some(path) => {
                let content = std::fs::read_to_string(cwd.join(path))
                    .map_err(|_| PassthroughReason::Unparseable)?;
                out.extend(content.lines().map(str::to_string));
            }
            None => out.push(a.to_string()),
        }
    }
    Ok(out)
}

fn parse_crate_type(s: &str) -> Result<CrateType, PassthroughReason> {
    Ok(match s {
        "bin" => CrateType::Bin,
        "lib" => CrateType::Lib,
        "rlib" => CrateType::Rlib,
        "dylib" => CrateType::Dylib,
        "cdylib" => CrateType::Cdylib,
        "staticlib" => CrateType::Staticlib,
        "proc-macro" => CrateType::ProcMacro,
        _ => return unparseable(),
    })
}

fn parse_emit_kind(s: &str) -> Result<EmitKind, PassthroughReason> {
    Ok(match s {
        "dep-info" => EmitKind::DepInfo,
        "metadata" => EmitKind::Metadata,
        "link" => EmitKind::Link,
        "asm" => EmitKind::Asm,
        "llvm-ir" => EmitKind::LlvmIr,
        "llvm-bc" => EmitKind::LlvmBc,
        "obj" => EmitKind::Obj,
        "mir" => EmitKind::Mir,
        _ => return unparseable(),
    })
}

fn parse_lib_path(v: &str, cwd: &Path) -> (LibPathKind, PathBuf) {
    if let Some((k, p)) = v.split_once('=') {
        let kind = match k {
            "dependency" => Some(LibPathKind::Dependency),
            "crate" => Some(LibPathKind::Crate),
            "native" => Some(LibPathKind::Native),
            "framework" => Some(LibPathKind::Framework),
            "all" => Some(LibPathKind::All),
            _ => None,
        };
        if let Some(kind) = kind {
            return (kind, cwd.join(p));
        }
    }
    (LibPathKind::All, cwd.join(v))
}

fn parse_native_lib(v: &str) -> NativeLib {
    let (kind, name) = match v.split_once('=') {
        Some((k, n)) => (Some(k.split(':').next().unwrap_or(k).to_string()), n),
        None => (None, v),
    };
    let name = name.split(':').next().unwrap_or(name).to_string();
    NativeLib { kind, name }
}

fn parse_extern(v: &str, cwd: &Path) -> Extern {
    let (head, path) = match v.split_once('=') {
        Some((h, p)) => (h, Some(cwd.join(p))),
        None => (v, None),
    };
    // Drop option prefixes such as `priv:` and `noprelude:`.
    let name = head.rsplit(':').next().unwrap_or(head).to_string();
    Extern { name, path }
}

fn apply_codegen(r: &mut RustcArgs, v: &str) {
    let (k, val) = v.split_once('=').unwrap_or((v, ""));
    match k {
        "extra-filename" => r.extra_filename = val.to_string(),
        "incremental" => r.incremental = true,
        "linker" if !val.is_empty() => r.linker = Some(PathBuf::from(val)),
        // A bare flag, `yes`/`on`, or a plugin path enables it.
        "linker-plugin-lto" => {
            r.linker_plugin_lto = !matches!(val, "no" | "n" | "off" | "false");
        }
        "split-debuginfo" => r.split_debuginfo = Some(val.to_string()),
        // Anything else rustc accepts (`1`, `2`, `limited`, `full`, `line-tables-only`, ...)
        // turns it on; a value it refuses fails the compile anyway.
        "debuginfo" => r.debuginfo = !matches!(val, "0" | "none"),
        _ => {}
    }
}

/// `opt`, the value of `flag`, as rustc reads it: `_` in the name of a `-C`, `--codegen` or `-Z`
/// option is `-` (`-C target_cpu=native`). The option's own value stays as it is.
fn canonical_option(flag: &str, opt: String) -> String {
    let end = opt.find('=').unwrap_or(opt.len());
    if !matches!(flag, "-C" | "--codegen" | "-Z") || !opt[..end].contains('_') {
        return opt;
    }
    format!("{}{}", opt[..end].replace('_', "-"), &opt[end..])
}

/// Apply one flag (a [`KNOWN_FLAGS`] name) and its value.
fn apply(r: &mut RustcArgs, flag: &str, value: Option<String>) -> Result<(), PassthroughReason> {
    let cwd = r.cwd.clone();
    match flag {
        "-V" | "--version" | "-h" | "--help" => r.info_only = true,
        "--test" => r.test = true,
        "-g" => r.debuginfo = true,
        _ => {}
    }
    let Some(value) = value else {
        return Ok(());
    };
    match flag {
        "-C" | "--codegen" => apply_codegen(r, &canonical_option(flag, value)),
        "--crate-name" => r.crate_name = Some(value),
        "--crate-type" => {
            for t in value.split(',') {
                r.crate_types.push(parse_crate_type(t)?);
            }
        }
        "--emit" => {
            for item in value.split(',') {
                let (k, p) = match item.split_once('=') {
                    Some((k, p)) => (k, Some(cwd.join(p))),
                    None => (item, None),
                };
                r.emit.push(Emit {
                    kind: parse_emit_kind(k)?,
                    path: p,
                });
            }
        }
        "--out-dir" => r.out_dir = Some(cwd.join(value)),
        "-o" => r.output = Some(cwd.join(value)),
        "--extern" => r.externs.push(parse_extern(&value, &cwd)),
        "-L" => r.lib_paths.push(parse_lib_path(&value, &cwd)),
        "-l" => r.native_libs.push(parse_native_lib(&value)),
        "--target" => r.target = Some(value),
        "--print" | "--explain" => r.info_only = true,
        _ => {}
    }
    Ok(())
}

/// One option argument (starting with `-`, not `-` or `--`) as (flag, value in the same
/// argument) pairs: one long flag, or a cluster of short ones whose last may take the rest of
/// the argument as its value (`-gCopt-level=3` is `-g` and `-C opt-level=3`, as rustc reads it).
fn split_flags(arg: &str) -> Vec<(String, Option<String>)> {
    let mut flags = Vec::new();
    if let Some(long) = arg.strip_prefix("--") {
        match long.split_once('=') {
            Some((k, v)) => flags.push((format!("--{k}"), Some(v.to_string()))),
            None => flags.push((arg.to_string(), None)),
        }
    } else {
        let rest = &arg[1..];
        for (i, c) in rest.char_indices() {
            let flag = format!("-{c}");
            let tail = &rest[i + c.len_utf8()..];
            if arity(&flag).is_some_and(|a| a != Arity::None) {
                flags.push((flag, (!tail.is_empty()).then(|| tail.to_string())));
                break;
            }
            flags.push((flag, None));
        }
    }
    flags
}

/// The values of the flags named `names` in `argv` (a command line with argfiles expanded, as
/// [`RustcArgs::argv`] has it), in order, each flag split and given its value exactly as
/// [`parse`] does: a flag's value is never read as a flag, and a flag at the end of a short
/// cluster is not missed (rescanning argv by its text did both). The names of `-C` and `-Z`
/// options are given with `-` for `_`, as rustc reads them. An unknown flag counts
/// as taking no value; a command line with one never parses, so that only matters to callers
/// of unparsed argv.
pub fn flag_values(argv: &[String], names: &[&str]) -> Vec<String> {
    let mut out = Vec::new();
    let mut it = argv.iter();
    while let Some(arg) = it.next() {
        if arg == "--" {
            break;
        }
        if arg == "-" || !arg.starts_with('-') {
            continue;
        }
        for (flag, inline) in split_flags(arg) {
            let value = match (arity(&flag), inline) {
                (Some(Arity::One), None) => it.next().cloned(),
                (Some(Arity::One | Arity::Joined), v) => v,
                _ => None,
            };
            if let Some(v) = value.filter(|_| names.contains(&flag.as_str())) {
                out.push(canonical_option(&flag, v));
            }
        }
    }
    out
}

/// The codegen and unstable options that only the link step reads: rustc writes the same
/// rlib, rmeta and objects with or without them.
const LINK_ONLY_OPTS: [&str; 7] = [
    "link-arg",
    "link-args",
    "linker",
    "linker-flavor",
    "link-self-contained",
    "pre-link-arg",
    "pre-link-args",
];

/// The positions in `argv` (as [`flag_values`] takes it) of every link-only option
/// ([`LINK_ONLY_OPTS`] through `-C`, `--codegen` or `-Z`).
pub fn link_only_positions(argv: &[String]) -> Vec<usize> {
    positions(argv, |flag, v| {
        let opt = v.split_once('=').map_or(v, |(k, _)| k);
        matches!(flag, "-C" | "--codegen" | "-Z")
            && LINK_ONLY_OPTS.contains(&opt.replace('_', "-").as_str())
    })
}

/// The positions in `argv` of `--diagnostic-width`, the width of the terminal cargo writes to:
/// it decides how diagnostics wrap and nothing else.
pub fn diagnostic_width_positions(argv: &[String]) -> Vec<usize> {
    positions(argv, |flag, _| flag == "--diagnostic-width")
}

/// The positions in `argv` (as [`flag_values`] takes it) of the flags for which `wanted(flag,
/// value)`: the flag's argument and, when its value is the next argument, that one too. A flag
/// clustered with other short flags in one argument is not counted.
fn positions(argv: &[String], wanted: impl Fn(&str, &str) -> bool) -> Vec<usize> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < argv.len() {
        let arg = &argv[i];
        if arg == "--" {
            break;
        }
        i += 1;
        if arg == "-" || !arg.starts_with('-') {
            continue;
        }
        let flags = split_flags(arg);
        let one = flags.len() == 1;
        for (flag, inline) in flags {
            let arity = arity(&flag);
            let (value, at) = match (arity, inline) {
                (Some(Arity::One), None) => (argv.get(i).cloned(), Some(i)),
                (Some(Arity::One | Arity::Joined), v) => (v, None),
                _ => (None, None),
            };
            if at.is_some() {
                i += 1;
            }
            let Some(v) = value else { continue };
            if one && wanted(&flag, &v) {
                out.push(i - 1 - usize::from(at.is_some()));
                out.extend(at);
            }
        }
    }
    out
}

/// Parse a rustc command line (program name excluded), run in `cwd`. Every flag must be in
/// [`KNOWN_FLAGS`] and is consumed by its arity before any argument counts as the crate root:
/// with an unknown flag, the argument after it could be its value or the input.
pub fn parse(argv: &[OsString], cwd: &Path) -> Parsed {
    match parse_known(argv, cwd, &mut None) {
        Ok(a) => Parsed::Args(a),
        Err(reason) => Parsed::Unsupported(reason),
    }
}

/// The flag that makes `argv` [`PassthroughReason::UnknownFlag`] (its name, never its value),
/// for doctor's hint; `None` if `argv` has no unknown flag.
pub fn first_unknown_flag(argv: &[OsString], cwd: &Path) -> Option<String> {
    let mut flag = None;
    match parse_known(argv, cwd, &mut flag) {
        Err(PassthroughReason::UnknownFlag) => flag,
        _ => None,
    }
}

/// [`parse`]; on [`PassthroughReason::UnknownFlag`], `unknown` is the flag.
fn parse_known(
    argv: &[OsString],
    cwd: &Path,
    unknown: &mut Option<String>,
) -> Result<RustcArgs, PassthroughReason> {
    let args = expand_argfiles(argv, cwd)?;
    let mut r = RustcArgs {
        cwd: cwd.to_path_buf(),
        ..RustcArgs::default()
    };
    let mut stdin = false;
    let mut positional = Vec::new();
    let mut options_done = false;
    let mut it = args.iter();

    while let Some(arg) = it.next() {
        if options_done || arg == "-" || !arg.starts_with('-') {
            positional.push(arg.as_str());
            continue;
        }
        if arg == "--" {
            options_done = true;
            continue;
        }
        for (flag, inline) in split_flags(arg) {
            let value = match (arity(&flag), inline) {
                (None, _) => {
                    *unknown = Some(flag);
                    return Err(PassthroughReason::UnknownFlag);
                }
                (Some(Arity::None), Some(_)) => return unparseable(),
                (Some(Arity::None) | Some(Arity::Joined), None) => None,
                (Some(_), Some(v)) => Some(v),
                (Some(Arity::One), None) => match it.next() {
                    Some(v) => Some(v.clone()),
                    None => return unparseable(),
                },
            };
            apply(&mut r, &flag, value)?;
        }
    }

    for p in positional {
        if p == "-" {
            stdin = true;
        } else if r.input.is_none() {
            r.input = Some(cwd.join(p));
            r.input_relative = !Path::new(p).has_root();
        } else {
            // rustc refuses two inputs.
            return unparseable();
        }
    }
    if r.input.is_none() && !stdin {
        r.info_only = true;
    }
    if stdin && (r.input.is_some() || !r.info_only) {
        return unparseable();
    }
    r.argv = args;
    Ok(r)
}

impl RustcArgs {
    /// True for cargo's build script crates.
    pub fn is_build_script(&self) -> bool {
        self.crate_name
            .as_deref()
            .is_some_and(|n| n.starts_with("build_script_"))
    }

    /// True if the code this compile produces is LLVM bitcode only (`-C linker-plugin-lto`, or
    /// `llvm-bc` as the only code emit): string constants in bitcode are bit-packed, so the
    /// outputs are scanned for paths in their packed forms ([`crate::bitscan`]).
    pub fn bitcode_only(&self) -> bool {
        if self.linker_plugin_lto {
            return true;
        }
        let code = |k: &EmitKind| {
            matches!(
                k,
                EmitKind::Link
                    | EmitKind::Obj
                    | EmitKind::Asm
                    | EmitKind::LlvmIr
                    | EmitKind::LlvmBc
            )
        };
        let mut kinds = self.emit.iter().map(|e| e.kind).filter(code).peekable();
        kinds.peek().is_some() && kinds.all(|k| k == EmitKind::LlvmBc)
    }

    /// True when rustc writes packed debuginfo (a `.dSYM` bundle, a `.dwp`) next to this
    /// compile's outputs, which are then not all stored: `-C split-debuginfo=packed`, or a
    /// linking compile with debuginfo on and no `-C split-debuginfo` for an Apple target, whose
    /// rustc default is `packed` (it runs `dsymutil`; cargo passes `unpacked` only when the
    /// profile turns debuginfo on, not for `-g` in `RUSTFLAGS`). The default needs
    /// [`RustcArgs::target_cfg`]: before it is known, only the explicit flag counts.
    pub fn packed_debuginfo(&self) -> bool {
        match self.split_debuginfo.as_deref() {
            Some(s) => s == "packed",
            None => {
                self.debuginfo
                    && self.links_executable()
                    && self.target_cfg.as_deref().is_some_and(TargetCfg::is_apple)
            }
        }
    }

    /// True when an option asks rustc, or the linker it runs, for files beside its outputs, which
    /// are not stored: a hit would leave a profile, a dump, a link map or the temporary files out
    /// without a word.
    pub fn side_files(&self) -> bool {
        if self.links_executable()
            && (crate::key::link_arg_pieces(&self.argv).iter()).any(|p| linker_writes_file(p))
        {
            return true;
        }
        flag_values(&self.argv, &["-C", "--codegen", "-Z"])
            .iter()
            .any(|o| {
                let (k, v) = o.split_once('=').unwrap_or((o, ""));
                matches!(
                    k,
                    "save-temps"
                        | "remark-dir"
                        | "self-profile"
                        | "dump-mir"
                        | "dump-dep-graph"
                        | "dump-mono-stats"
                        | "llvm-time-trace"
                        | "link-only"
                        | "metrics-dir"
                        | "nll-facts"
                        | "no-link"
                        | "print-codegen-stats-json"
                        | "profile-closures"
                        | "split-dwarf-out-dir"
                ) && !matches!(v, "no" | "n" | "off" | "false")
            })
    }

    /// True when the compile also runs the linker to produce its Link output.
    pub fn links_executable(&self) -> bool {
        let links = self.emit.is_empty() || self.emit.iter().any(|e| e.kind == EmitKind::Link);
        let exe_type = self.crate_types.is_empty()
            || self.crate_types.iter().any(|t| {
                matches!(
                    t,
                    CrateType::Bin | CrateType::Dylib | CrateType::Cdylib | CrateType::ProcMacro
                )
            });
        links && (self.test || exe_type)
    }
}

/// Whether linker argument `piece` is an option that has the linker write a file beside its
/// output: a link map, an import library, a PDB, a list of what it read, a copy of its inputs or
/// its temporary files, in the spelling of GNU ld, lld, ld64 or `link.exe`.
fn linker_writes_file(piece: &str) -> bool {
    let Some(option) = piece.strip_prefix(['-', '/']) else {
        return false;
    };
    let option = option.strip_prefix('-').unwrap_or(option);
    let name = option.split(['=', ':']).next().unwrap_or(option);
    [
        "map",
        "implib",
        "out-implib",
        "pdb",
        "dependency-file",
        "dependency_info",
        "reproduce",
        "save-temps",
        "time-trace",
    ]
    .iter()
    .any(|o| name.eq_ignore_ascii_case(o))
}

/// The platforms a rustc or cargo command line names with `--target` (up to a `--`), each once:
/// a custom one's `.json` file by its name.
pub fn targets_of<S: AsRef<str>>(args: &[S]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut it = args.iter().map(AsRef::as_ref);
    while let Some(a) = it.next() {
        let t = match a.strip_prefix("--target") {
            _ if a == "--" => break,
            Some("") => it.next(),
            Some(v) => v.strip_prefix('='),
            None => None,
        };
        let Some(t) = t.filter(|t| !t.is_empty()) else {
            continue;
        };
        let name = t.rsplit(['/', '\\']).next().unwrap_or(t);
        let name = name.strip_suffix(".json").unwrap_or(name).to_string();
        if !out.contains(&name) {
            out.push(name);
        }
    }
    out
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::test_util::os;

    fn p(s: &str) -> PathBuf {
        PathBuf::from(s)
    }

    #[test]
    fn targets_are_read_from_a_command_line() {
        let of = |a: &str| targets_of(&a.split(' ').collect::<Vec<_>>()).join(",");
        assert_eq!(of("cargo build --release"), "");
        assert_eq!(
            of("rustc --crate-name a --target x86_64-pc-windows-msvc"),
            "x86_64-pc-windows-msvc"
        );
        assert_eq!(
            of("cargo build --target=a-b --target c-d --target a-b"),
            "a-b,c-d"
        );
        assert_eq!(of("cargo build --target ./specs/my-board.json"), "my-board");
        assert_eq!(of("cargo test --target-dir t -- --target x"), "");
        assert_eq!(of("cargo build --target"), "");
    }

    #[test]
    fn side_files_detected() {
        let a = |v: &[&str]| parse(&os(&[&["x.rs"], v].concat()), Path::new("/w")).unwrap();
        for on in [
            &["-Csave-temps"][..],
            &["-C", "save_temps=yes"],
            &["-Zself-profile"],
            &["-Zself-profile=/p"],
            &["-Z", "dump-mir=all"],
            &["-Zllvm-time-trace"],
            &["-Zremark-dir=/r"],
            &["-Zno-link"],
            &["-Zlink_only"],
            &["-Zmetrics-dir=/m"],
            &["-Znll-facts"],
            &["-Zprint-codegen-stats-json=/s.json"],
            &["-Zprofile-closures"],
            &["-Z", "split-dwarf-out-dir=/d"],
        ] {
            assert!(a(on).side_files(), "{on:?}");
        }
        for off in [
            &["-Csave-temps=no"][..],
            &["-Zno-link=no"],
            &["-Cremark=all"],
            &["-Zself-profile-events=default"],
            &["--cfg", "save-temps"],
        ] {
            assert!(!a(off).side_files(), "{off:?}");
        }
    }

    /// A link map and the like are files the linker writes beside the output; the same options on
    /// a unit that does not link (`RUSTFLAGS` gives them to every unit) write none.
    #[test]
    fn files_the_linker_writes_are_side_files() {
        let a = |v: &[&str]| parse(&os(&[&["x.rs"], v].concat()), Path::new("/w")).unwrap();
        for on in [
            &["-Clink-arg=-Wl,-Map=/t/fw.map"][..],
            &["-C", "link-arg=-Map=fw.map"],
            &["-C", "link-args=-v -Wl,-map,/t/a.txt"],
            &["-Clink-arg=-Map", "-Clink-arg=fw.map"],
            &["-Clink-arg=/MAP"],
            &["-Clink-arg=/PDB:C:\\out\\a.pdb"],
            &["-Clink-arg=-Wl,--out-implib,a.dll.a"],
            &["-Zpre-link-arg=-Wl,--dependency-file=a.d"],
        ] {
            assert!(a(on).side_files(), "{on:?}");
            let lib = [on, &["--crate-type", "rlib"]].concat();
            assert!(!a(&lib).side_files(), "{lib:?}");
        }
        for off in [
            &["-Clink-arg=-Wl,-z,now"][..],
            &["-Clink-arg=map"],
            &["-Clink-arg=-lmap"],
            &["-Clink-arg=/home/map/a.o"],
            &["-Clink-arg=-Wl,--version-script=a.map"],
            &["-Clink-arg=/PDBALTPATH:a.pdb"],
        ] {
            assert!(!a(off).side_files(), "{off:?}");
        }
    }

    #[test]
    fn bitcode_only_and_split_debuginfo_detected() {
        let a = |v: &[&str]| parse(&os(v), Path::new("/w")).unwrap();
        let base = ["x.rs", "--emit=dep-info,metadata,link"];
        assert!(!a(&base).bitcode_only());
        assert!(a(&[&base[..], &["-C", "linker-plugin-lto"]].concat()).bitcode_only());
        assert!(a(&[&base[..], &["-Clinker-plugin-lto=/p/LLVMgold.so"]].concat()).bitcode_only());
        let off = [
            &base[..],
            &["-Clinker-plugin-lto", "-C", "linker-plugin-lto=no"],
        ]
        .concat();
        assert!(!a(&off).bitcode_only(), "last occurrence wins");
        assert!(a(&["x.rs", "--emit=dep-info,llvm-bc"]).bitcode_only());
        assert!(!a(&["x.rs", "--emit=llvm-bc,obj"]).bitcode_only());
        assert!(!a(&["x.rs", "--emit=metadata"]).bitcode_only());
        assert!(!a(&["x.rs"]).bitcode_only());
        assert_eq!(a(&base).split_debuginfo, None);
        let packed = a(&[&base[..], &["-C", "split-debuginfo=packed"]].concat());
        assert_eq!(packed.split_debuginfo.as_deref(), Some("packed"));
    }

    /// Debuginfo is on for `-g` and any `-C debuginfo` but `0`/`none`, the last of them
    /// winning, as rustc picks; packed debuginfo is an explicit `packed`, or for an Apple
    /// target (rustc's default there is `packed`) a linking compile with debuginfo on and no
    /// `-C split-debuginfo`.
    #[test]
    fn debuginfo_and_default_packed_debuginfo() {
        let a = |v: &[&str]| parse(&os(v), Path::new("/w")).unwrap();
        let bin = ["m.rs", "--crate-type", "bin", "--emit=dep-info,link"];
        let with = |extra: &[&str]| a(&[&bin[..], extra].concat());
        assert!(!with(&[]).debuginfo);
        assert!(with(&["-g"]).debuginfo);
        for v in ["1", "2", "limited", "full", "line-tables-only"] {
            assert!(with(&["-C", &format!("debuginfo={v}")]).debuginfo, "{v}");
        }
        assert!(!with(&["-Cdebuginfo=0"]).debuginfo);
        assert!(!with(&["-C", "debuginfo=none"]).debuginfo);
        assert!(!with(&["-g", "-C", "debuginfo=0"]).debuginfo, "last wins");
        assert!(with(&["-C", "debuginfo=0", "-g"]).debuginfo, "last wins");

        let cfg = |os: &str| {
            Some(Arc::new(TargetCfg {
                os: os.into(),
                family: "unix".into(),
                ..TargetCfg::default()
            }))
        };
        let on = |mut r: RustcArgs, os: &str| {
            r.target_cfg = cfg(os);
            r.packed_debuginfo()
        };
        assert!(!with(&["-g"]).packed_debuginfo(), "no target cfg yet");
        assert!(on(with(&["-g"]), "macos"));
        assert!(on(with(&["-g"]), "ios"));
        assert!(!on(with(&["-g"]), "linux"));
        assert!(!on(with(&[]), "macos"), "no debuginfo");
        assert!(!on(
            with(&["-g", "-C", "split-debuginfo=unpacked"]),
            "macos"
        ));
        assert!(!on(with(&["-g", "-C", "split-debuginfo=off"]), "macos"));
        assert!(on(with(&["-C", "split-debuginfo=packed"]), "linux"));
        assert!(with(&["-C", "split-debuginfo=packed"]).packed_debuginfo());
        // rustc reads `_` in an option's name as `-`; the value stays as it is.
        assert!(with(&["-C", "split_debuginfo=packed"]).packed_debuginfo());
        assert!(with(&["-Clinker_plugin_lto"]).linker_plugin_lto);
        assert_eq!(with(&["-Cextra_filename=-a_b"]).extra_filename, "-a_b");
        // Only a link runs dsymutil.
        let lib = a(&[
            "l.rs",
            "--crate-type",
            "lib",
            "--emit=dep-info,metadata,link",
            "-g",
        ]);
        assert!(!on(lib, "macos"));
        let meta = a(&[
            "m.rs",
            "--crate-type",
            "bin",
            "--emit=dep-info,metadata",
            "-g",
        ]);
        assert!(!on(meta, "macos"));
        let test = a(&["l.rs", "--test", "--emit=dep-info,link", "-g"]);
        assert!(on(test, "macos"));
    }

    #[test]
    fn parses_cargo_lib_invocation() {
        let argv = os(&[
            "--crate-name",
            "serde",
            "--edition=2021",
            "src/lib.rs",
            "--error-format=json",
            "--json=diagnostic-rendered-ansi,artifacts,future-incompat",
            "--crate-type",
            "lib",
            "--emit=dep-info,metadata,link",
            "-C",
            "opt-level=3",
            "-C",
            "metadata=abc",
            "-C",
            "extra-filename=-abc",
            "--out-dir",
            "/t/debug/deps",
            "-L",
            "dependency=/t/debug/deps",
            "--extern",
            "serde_derive=/t/debug/deps/libserde_derive-1.dylib",
            "--cap-lints",
            "allow",
        ]);
        let a = parse(&argv, Path::new("/w")).unwrap();
        assert_eq!(a.argv.len(), argv.len());
        assert_eq!(a.input, Some(p("/w/src/lib.rs")));
        assert!(a.input_relative);
        assert_eq!(a.crate_name.as_deref(), Some("serde"));
        assert_eq!(a.crate_types, vec![CrateType::Lib]);
        assert_eq!(
            a.emit,
            vec![
                Emit {
                    kind: EmitKind::DepInfo,
                    path: None
                },
                Emit {
                    kind: EmitKind::Metadata,
                    path: None
                },
                Emit {
                    kind: EmitKind::Link,
                    path: None
                },
            ]
        );
        assert_eq!(a.out_dir, Some(p("/t/debug/deps")));
        assert_eq!(a.output, None);
        assert_eq!(a.extra_filename, "-abc");
        assert_eq!(
            a.externs,
            vec![Extern {
                name: "serde_derive".into(),
                path: Some(p("/t/debug/deps/libserde_derive-1.dylib"))
            }]
        );
        assert_eq!(
            a.lib_paths,
            vec![(LibPathKind::Dependency, p("/t/debug/deps"))]
        );
        assert!(a.native_libs.is_empty());
        assert_eq!(a.target, None);
        assert_eq!(a.linker, None);
        assert!(!a.incremental && !a.test && !a.info_only);
        assert!(!a.is_build_script());
        assert!(!a.links_executable());
    }

    #[test]
    fn parses_joined_and_split_flag_forms() {
        let argv = os(&[
            "/abs/main.rs",
            "-Cextra-filename=-x",
            "--codegen",
            "incremental=/inc",
            "-Clinker=/usr/bin/cc",
            "--emit",
            "link=/o/a,obj",
            "--crate-type=bin,cdylib",
            "--crate-type",
            "staticlib",
            "-L/plain",
            "-Lnative=/n",
            "-L",
            "framework=/f",
            "-lstatic:+bundle=foo:bar",
            "-l",
            "z",
            "--extern",
            "priv:dep=/d.rlib",
            "--extern",
            "bare",
            "--out-dir=/out",
            "-o",
            "/out/x",
            "--target",
            "aarch64-apple-darwin",
            "--test",
            "--crate-name=n",
            "-Zfoo",
        ]);
        let a = parse(&argv, Path::new("/w")).unwrap();
        assert_eq!(a.input, Some(p("/abs/main.rs")));
        assert!(!a.input_relative);
        assert_eq!(a.extra_filename, "-x");
        assert!(a.incremental);
        assert_eq!(a.linker, Some(p("/usr/bin/cc")));
        assert_eq!(
            a.emit,
            vec![
                Emit {
                    kind: EmitKind::Link,
                    path: Some(p("/o/a"))
                },
                Emit {
                    kind: EmitKind::Obj,
                    path: None
                },
            ]
        );
        assert_eq!(
            a.crate_types,
            vec![CrateType::Bin, CrateType::Cdylib, CrateType::Staticlib]
        );
        assert_eq!(
            a.lib_paths,
            vec![
                (LibPathKind::All, p("/plain")),
                (LibPathKind::Native, p("/n")),
                (LibPathKind::Framework, p("/f")),
            ]
        );
        assert_eq!(
            a.native_libs,
            vec![
                NativeLib {
                    kind: Some("static".into()),
                    name: "foo".into()
                },
                NativeLib {
                    kind: None,
                    name: "z".into()
                },
            ]
        );
        assert_eq!(
            a.externs,
            vec![
                Extern {
                    name: "dep".into(),
                    path: Some(p("/d.rlib"))
                },
                Extern {
                    name: "bare".into(),
                    path: None
                },
            ]
        );
        assert_eq!(a.out_dir, Some(p("/out")));
        assert_eq!(a.output, Some(p("/out/x")));
        assert_eq!(a.target.as_deref(), Some("aarch64-apple-darwin"));
        assert!(a.test);
        assert_eq!(a.crate_name.as_deref(), Some("n"));
        assert!(a.argv.contains(&"-Zfoo".to_string()));
    }

    #[test]
    fn expands_argfile() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("args.txt"),
            "--crate-name\nfoo\nsrc/lib.rs\n--crate-type=rlib\n",
        )
        .unwrap();
        let a = parse(&os(&["@args.txt", "--test"]), dir.path()).unwrap();
        assert_eq!(
            a.argv,
            [
                "--crate-name",
                "foo",
                "src/lib.rs",
                "--crate-type=rlib",
                "--test"
            ]
        );
        assert_eq!(a.crate_name.as_deref(), Some("foo"));
        assert_eq!(a.input, Some(dir.path().join("src/lib.rs")));
        assert!(a.test);

        for bad in ["@missing", "@shell:x"] {
            assert_eq!(parse(&os(&[bad]), dir.path()), UNPARSEABLE, "{bad}");
        }
    }

    const UNPARSEABLE: Parsed = Parsed::Unsupported(PassthroughReason::Unparseable);

    #[test]
    fn stdin_input_is_unparseable() {
        let w = Path::new("/w");
        assert_eq!(parse(&os(&["--crate-name", "x", "-"]), w), UNPARSEABLE);
        assert_eq!(parse(&os(&["x.rs", "-", "--print", "cfg"]), w), UNPARSEABLE);
    }

    #[test]
    fn non_utf8_is_unparseable() {
        use crate::sys::fs::OsStringExt;
        let bad = OsString::from_vec(vec![0xff, 0xfe]);
        assert_eq!(parse(&[bad], Path::new("/w")), UNPARSEABLE);
    }

    /// A flag mmrc does not know makes the command line unsupported; its value is never
    /// taken for the crate root.
    #[test]
    fn unknown_flag_is_unsupported() {
        let w = Path::new("/w");
        let unknown = Parsed::Unsupported(PassthroughReason::UnknownFlag);
        assert_eq!(
            parse(&os(&["--new-flag", "VALUE", "src/lib.rs"]), w),
            unknown
        );
        for v in [
            &["src/lib.rs", "--new-flag=v"][..],
            &["src/lib.rs", "-Q"],
            &["src/lib.rs", "-vQ"],
            &["src/lib.rs", "--pretty", "x"],
        ] {
            assert_eq!(parse(&os(v), w), unknown, "{v:?}");
        }
        // Known flags are consumed by their arity first: `-o x` takes `x`.
        let a = parse(
            &os(&["-o", "x", "-W", "warnings", "--cap-lints", "allow", "s.rs"]),
            w,
        );
        assert_eq!(a.unwrap().input, Some(p("/w/s.rs")));
        // A missing value, a value for a valueless flag and two inputs are unparseable.
        assert_eq!(parse(&os(&["s.rs", "--crate-name"]), w), UNPARSEABLE);
        assert_eq!(parse(&os(&["s.rs", "--test=yes"]), w), UNPARSEABLE);
        assert_eq!(parse(&os(&["s.rs", "t.rs"]), w), UNPARSEABLE);
        // After `--`, everything is an input.
        let dashed = parse(&os(&["--", "-weird.rs"]), w).unwrap();
        assert_eq!(dashed.input, Some(p("/w/-weird.rs")));
    }

    /// Doctor names the flag mmrc did not know (only its name, never its value).
    #[test]
    fn first_unknown_flag_named() {
        let w = Path::new("/w");
        let flag = |v: &[&str]| first_unknown_flag(&os(v), w);
        assert_eq!(
            flag(&["--new-flag", "VALUE", "src/lib.rs"]).as_deref(),
            Some("--new-flag")
        );
        assert_eq!(
            flag(&["src/lib.rs", "--new-flag=secret"]).as_deref(),
            Some("--new-flag")
        );
        assert_eq!(flag(&["src/lib.rs", "-vQ"]).as_deref(), Some("-Q"));
        assert_eq!(flag(&["-o", "x", "src/lib.rs"]), None);
        assert_eq!(flag(&["s.rs", "t.rs"]), None, "unparseable, not unknown");
    }

    /// Short flags cluster as rustc's option parser allows: valueless ones (`-vV`), the last of
    /// them possibly taking the rest as its value (`-gCopt-level=3`).
    #[test]
    fn short_flag_clusters() {
        let w = Path::new("/w");
        assert!(parse(&os(&["-vV"]), w).unwrap().info_only);
        let a = parse(&os(&["s.rs", "-gCextra-filename=-x", "-O"]), w).unwrap();
        assert_eq!(a.extra_filename, "-x");
        assert!(!a.info_only);
    }

    /// The argv of every compile cargo runs for the fixture workspace (lib, bins, tests,
    /// build scripts, a proc macro, plus cargo's own `-vV` and `--print` probes), recorded by a
    /// `RUSTC_WRAPPER` that logs it, parses.
    #[test]
    fn every_cargo_emitted_flag_known() {
        use crate::sys::fs::OsStrExt;
        use crate::sys::fs::PermissionsExt;
        let td = tempfile::tempdir().unwrap();
        let root = td.path();
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        for d in ["ws", "vendor"] {
            copy_tree(&fixtures.join(d), &root.join(d));
        }
        let logs = root.join("argv");
        std::fs::create_dir(&logs).unwrap();
        let rec = root.join("record.sh");
        std::fs::write(
            &rec,
            "#!/bin/sh\nf=$(mktemp \"$RF_ARGV_DIR/a.XXXXXX\")\n\
             { printf '%s\\0' \"$PWD\"; for a in \"$@\"; do printf '%s\\0' \"$a\"; done; } > \"$f\"\n\
             exec \"$@\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&rec, std::fs::Permissions::from_mode(0o755)).unwrap();
        let keep = ["PATH", "HOME", "TMPDIR", "RUSTUP_HOME", "RUSTUP_TOOLCHAIN"];
        let out = std::process::Command::new("cargo")
            .args([
                "build",
                "--workspace",
                "--all-targets",
                "--offline",
                "--keep-going",
            ])
            .current_dir(root.join("ws"))
            .env_clear()
            .envs(std::env::vars().filter(|(k, _)| keep.contains(&k.as_str())))
            .env("CARGO_HOME", root.join("cargo-home"))
            .env("CARGO_TARGET_DIR", root.join("target"))
            .env("CARGO_INCREMENTAL", "0")
            .env("RUSTC_WRAPPER", &rec)
            .env("MMRC_DISABLE", "1")
            .env("RF_ARGV_DIR", &logs)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let mut compiles = 0;
        let mut seen = std::collections::BTreeSet::new();
        for e in std::fs::read_dir(&logs).unwrap() {
            let bytes = std::fs::read(e.unwrap().path()).unwrap();
            let mut v: Vec<OsString> = bytes
                .split(|&b| b == 0)
                .map(|a| OsString::from(std::ffi::OsStr::from_bytes(a)))
                .collect();
            v.pop(); // after the last NUL
            let cwd = PathBuf::from(v.remove(0));
            let argv = &v[1..]; // after the rustc
            match parse(argv, &cwd) {
                Parsed::Args(a) => {
                    if !a.info_only {
                        compiles += 1;
                        seen.extend(a.crate_types.iter().map(|t| format!("{t:?}")));
                        if a.test {
                            seen.insert("test".into());
                        }
                    }
                }
                Parsed::Unsupported(r) => panic!("{r:?}: {argv:?}"),
            }
        }
        assert!(compiles >= 10, "only {compiles} compiles recorded");
        for want in ["Lib", "Bin", "ProcMacro", "test"] {
            assert!(seen.contains(want), "no {want} compile in {seen:?}");
        }
    }

    /// Copy the fixture tree `src` to `dst`, each `Cargo.toml.fixture` (the name the fixture
    /// manifests have in the repository, so `cargo package` keeps them) as `Cargo.toml`, as
    /// `tests/common/harness.rs`'s `copy_tree` does.
    fn copy_tree(src: &Path, dst: &Path) {
        std::fs::create_dir_all(dst).unwrap();
        for e in std::fs::read_dir(src).unwrap() {
            let e = e.unwrap();
            let to = if e.file_name() == "Cargo.toml.fixture" {
                dst.join("Cargo.toml")
            } else {
                dst.join(e.file_name())
            };
            if e.file_name() == "target" || e.file_name() == "Cargo.lock" {
                continue;
            }
            if e.file_type().unwrap().is_dir() {
                copy_tree(&e.path(), &to);
            } else {
                std::fs::copy(e.path(), &to).unwrap();
            }
        }
    }

    #[test]
    fn version_is_info_only() {
        for flags in [
            &["-vV"][..],
            &["--version"],
            &["--print", "cfg"],
            &["--print=sysroot"],
            &[],
        ] {
            let a = parse(&os(flags), Path::new("/w")).unwrap();
            assert!(a.info_only, "{flags:?}");
        }
        let a = parse(&os(&["-", "--version"]), Path::new("/w")).unwrap();
        assert!(a.info_only);
    }

    #[test]
    fn relative_paths_resolved_against_given_cwd() {
        let a = parse(
            &os(&[
                "--crate-name",
                "c",
                "s.rs",
                "--out-dir",
                "t/deps",
                "-o",
                "out/bin",
                "--emit=link=x.rlib,dep-info=y.d",
                "-L",
                "dependency=t/deps",
                "-Lrel",
                "--extern",
                "a=t/deps/liba.rlib",
            ]),
            Path::new("/work"),
        )
        .unwrap();
        assert_eq!(a.cwd, p("/work"));
        assert_eq!(a.out_dir, Some(p("/work/t/deps")));
        assert_eq!(a.output, Some(p("/work/out/bin")));
        assert_eq!(a.emit[0].path, Some(p("/work/x.rlib")));
        assert_eq!(a.emit[1].path, Some(p("/work/y.d")));
        assert_eq!(a.lib_paths[0], (LibPathKind::Dependency, p("/work/t/deps")));
        assert_eq!(a.lib_paths[1], (LibPathKind::All, p("/work/rel")));
        assert_eq!(a.externs[0].path, Some(p("/work/t/deps/liba.rlib")));
    }

    #[test]
    fn build_script_detected() {
        let a = parse(
            &os(&["--crate-name", "build_script_build", "b.rs"]),
            Path::new("/w"),
        )
        .unwrap();
        assert!(a.is_build_script());
    }

    #[test]
    fn build_script_and_links_executable() {
        let a = parse(
            &os(&[
                "--crate-name",
                "build_script_build",
                "b.rs",
                "--crate-type",
                "bin",
                "--emit=link",
            ]),
            Path::new("/w"),
        )
        .unwrap();
        assert!(a.is_build_script());
        assert!(a.links_executable());
        let t = parse(
            &os(&[
                "--crate-name",
                "t",
                "t.rs",
                "--test",
                "--emit=dep-info,link",
            ]),
            Path::new("/w"),
        )
        .unwrap();
        assert!(t.links_executable());
        let m = parse(
            &os(&[
                "--crate-name",
                "t",
                "t.rs",
                "--crate-type",
                "bin",
                "--emit=metadata",
            ]),
            Path::new("/w"),
        )
        .unwrap();
        assert!(!m.links_executable());
    }
}
