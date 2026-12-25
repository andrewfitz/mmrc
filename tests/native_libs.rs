//! Static C archives whose code changes while every Rust source stays as it was: real `cargo`
//! through the built `mmrc` must link the new code, wherever the archive is and however the
//! crate names it.
// Unix only: the archives are built by `cc` and `ar`.
#![cfg(unix)]

use crate::common::harness::*;
use std::path::Path;
use std::process::Command;

fn write(p: &Path, text: &str) {
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, text).unwrap();
}

/// `dir/lib<name>.a`, whose `<name>_value()` returns `value`.
fn archive(dir: &Path, name: &str, value: i32) {
    let c = dir.join(format!("{name}.c"));
    write(
        &c,
        &format!("int {name}_value(void) {{ return {value}; }}\n"),
    );
    let o = dir.join(format!("{name}.o"));
    ok(
        Command::new("cc").arg("-c").arg(&c).arg("-o").arg(&o),
        "cc -c",
    );
    let a = dir.join(format!("lib{name}.a"));
    ok(Command::new("ar").arg("crs").arg(&a).arg(&o), "ar");
}

/// A workspace of `app` (a bin), `mid` (a lib) and `foo-sys` (`sys_lib` its source, `sys_build`
/// its build script), each using the next: `app` prints what the archive's function returns.
fn workspace(ws: &Path, sys_lib: &str, sys_build: &str) {
    write(
        &ws.join("Cargo.toml"),
        "[workspace]\nmembers = [\"app\", \"mid\", \"foo-sys\"]\nresolver = \"2\"\n",
    );
    let krate = |name: &str, dep: &str| {
        write(
            &ws.join(name).join("Cargo.toml"),
            &format!(
                "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
                 [dependencies]\n{dep}\n"
            ),
        );
    };
    krate("app", "mid = { path = \"../mid\" }");
    krate("mid", "foo-sys = { path = \"../foo-sys\" }");
    krate("foo-sys", "");
    write(
        &ws.join("app/src/main.rs"),
        "fn main() { println!(\"{}\", mid::value()); }\n",
    );
    write(
        &ws.join("mid/src/lib.rs"),
        "pub fn value() -> i32 { unsafe { foo_sys::foo_value() } }\n",
    );
    write(&ws.join("foo-sys/src/lib.rs"), sys_lib);
    write(&ws.join("foo-sys/build.rs"), sys_build);
}

/// A `-sys` crate bundles an archive from a dir outside the checkout and the target dir, and a
/// lib is between it and the binary: that lib is keyed by the `-sys` crate's metadata, which
/// doesn't change with the archive, so only the binary's own search dirs tell.
#[test]
fn binary_follows_an_outside_archive_through_a_lib() {
    let w = World::new();
    let d = start_daemon(&w.rf_dir("rf"));
    let ws = w.root.join("ws");
    let lib = w.root.join("outside/lib");
    archive(&lib, "foo", 1);
    let dir = lib.to_str().unwrap();
    workspace(
        &ws,
        "extern \"C\" { pub fn foo_value() -> i32; }\n",
        &format!(
            "fn main() {{\n    println!(\"cargo:rerun-if-changed={dir}/libfoo.a\");\n    \
             println!(\"cargo:rustc-link-search=native={dir}\");\n    \
             println!(\"cargo:rustc-link-lib=static=foo\");\n}}\n"
        ),
    );
    let a = w.target("a");
    ok(&mut cargo(&ws, &a, &d.dir, &["build"]), "v1");
    assert_eq!(run_bin(&a, "app").trim(), "1");

    archive(&lib, "foo", 2);
    ok(&mut cargo(&ws, &a, &d.dir, &["build"]), "v2");
    assert_eq!(run_bin(&a, "app").trim(), "2", "the same target dir");
    let b = w.target("b");
    ok(&mut cargo(&ws, &b, &d.dir, &["build"]), "v2, clean");
    assert_eq!(run_bin(&b, "app").trim(), "2", "a clean target dir");
}

/// The crate names its archive in the source (`#[link(kind = "static")]`) and its build script
/// only makes it and prints the search dir: no `-l` on the command line, nothing in the dep-info.
#[test]
fn rlib_follows_an_archive_named_by_a_link_attribute() {
    let w = World::new();
    let d = start_daemon(&w.rf_dir("rf"));
    let ws = w.root.join("ws");
    workspace(
        &ws,
        "#[link(name = \"foo\", kind = \"static\")]\nextern \"C\" { pub fn foo_value() -> i32; }\n",
        r#"use std::process::Command;
fn main() {
    println!("cargo:rerun-if-changed=foo.c");
    let out = std::env::var("OUT_DIR").unwrap();
    let (o, a) = (format!("{out}/foo.o"), format!("{out}/libfoo.a"));
    assert!(Command::new("cc").args(["-c", "foo.c", "-o", &o]).status().unwrap().success());
    assert!(Command::new("ar").args(["crs", &a, &o]).status().unwrap().success());
    println!("cargo:rustc-link-search=native={out}");
}
"#,
    );
    let c = ws.join("foo-sys/foo.c");
    write(&c, "int foo_value(void) { return 1; }\n");
    let a = w.target("a");
    ok(&mut cargo(&ws, &a, &d.dir, &["build"]), "v1");
    assert_eq!(run_bin(&a, "app").trim(), "1");

    write(&c, "int foo_value(void) { return 2; }\n");
    ok(&mut cargo(&ws, &a, &d.dir, &["build"]), "v2");
    assert_eq!(run_bin(&a, "app").trim(), "2", "the same target dir");
    let b = w.target("b");
    ok(&mut cargo(&ws, &b, &d.dir, &["build"]), "v2, clean");
    assert_eq!(run_bin(&b, "app").trim(), "2", "a clean target dir");
}

/// No build script: the archive's dir comes from `RUSTFLAGS`, its name from the source alone.
/// Nothing on the command line or in the dep-info says that the rlib holds it.
#[test]
fn rlib_follows_an_archive_that_only_its_source_names() {
    let w = World::new();
    let d = start_daemon(&w.rf_dir("rf"));
    let ws = w.root.join("ws");
    workspace(
        &ws,
        "#[link(name = \"foo\", kind = \"static\")]\nextern \"C\" { pub fn foo_value() -> i32; }\n",
        "",
    );
    std::fs::remove_file(ws.join("foo-sys/build.rs")).unwrap();
    let libs = w.root.join("libs");
    let build = |t: &Path, what: &str| {
        let mut c = cargo(&ws, t, &d.dir, &["build"]);
        ok(
            c.env("RUSTFLAGS", format!("-Lnative={}", libs.display())),
            what,
        );
        run_bin(t, "app").trim().to_string()
    };
    archive(&libs, "foo", 1);
    assert_eq!(build(&w.target("a"), "v1"), "1");
    archive(&libs, "foo", 2);
    assert_eq!(
        build(&w.target("b"), "v2, clean"),
        "2",
        "a clean target dir"
    );
}
