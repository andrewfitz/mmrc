//! Runs `make -j` (`/usr/bin/make`, GNU make 3.81 on macOS; `$BS_MAKE` overrides) on 6
//! targets with `MAKEFLAGS` = `CARGO_MAKEFLAGS`, as the cmake and autotools crates hand make
//! cargo's jobserver. Each target, at its start, appends how many targets are running to
//! `$OUT_DIR/counts`; `$OUT_DIR/peak` holds the largest. make's stderr is passed through, so
//! cargo shows it with `-vv` or on failure.
use std::process::Command;
use std::{env, fs, path::Path};

const MAKEFILE: &str = "\
T := 1 2 3 4 5 6
all: $(T)
$(T):
\t@mkdir \"$(OUT)/run.$@\"; ls \"$(OUT)\" | grep -c '^run\\.' >> \"$(OUT)/counts\"; sleep 1; rmdir \"$(OUT)/run.$@\"
.PHONY: all $(T)
";

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    // Records the jobserver cargo passed, in `OUT_DIR/makeflags`.
    let _ = fs::write(
        Path::new(&env::var("OUT_DIR").unwrap()).join("makeflags"),
        env::var("CARGO_MAKEFLAGS").unwrap_or_default(),
    );
    let out = env::var("OUT_DIR").unwrap();
    let out = Path::new(&out);
    let mf = out.join("Makefile");
    fs::write(&mf, MAKEFILE).unwrap();
    let _ = fs::remove_file(out.join("counts"));
    let make = env::var("BS_MAKE").unwrap_or_else(|_| "/usr/bin/make".into());
    let mut cmd = Command::new(make);
    cmd.arg("-j").arg("-f").arg(&mf).arg(format!("OUT={}", out.display()));
    match env::var("CARGO_MAKEFLAGS") {
        Ok(f) => cmd.env("MAKEFLAGS", f),
        Err(_) => cmd.env_remove("MAKEFLAGS"),
    };
    let st = cmd.status().expect("running make");
    assert!(st.success(), "make failed: {st}");
    let counts = fs::read_to_string(out.join("counts")).unwrap_or_default();
    let peak = counts
        .lines()
        .filter_map(|l| l.trim().parse::<usize>().ok())
        .max()
        .unwrap_or(0);
    fs::write(out.join("peak"), format!("{peak}\n")).unwrap();
    fs::write(
        out.join("peak.rs"),
        format!("pub const PEAK: usize = {peak};\n"),
    )
    .unwrap();
}
