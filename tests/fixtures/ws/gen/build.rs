use std::{env, fs, path::Path, thread, time::Duration};

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=FIXTURE_BUILD_SLEEP_MS");
    println!("cargo:rerun-if-env-changed=FIXTURE_GEN_BULK");
    if let Some(ms) = env::var("FIXTURE_BUILD_SLEEP_MS")
        .ok()
        .and_then(|v| v.parse().ok())
    {
        thread::sleep(Duration::from_millis(ms));
    }
    let mut code = String::from(
        "pub const GENERATED: u32 = 41;\n\
         pub fn greeting() -> &'static str { \"generated at build time\" }\n",
    );
    // Optional bulk, so that codegen goes on well after the rmeta is out (pipelining test).
    let bulk: usize = env::var("FIXTURE_GEN_BULK")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    for i in 0..bulk {
        code.push_str(&format!(
            "#[inline(never)] pub fn bulk_{i}(x: u64) -> u64 {{ \
             (0..x).map(|y| y.wrapping_mul({i}) ^ (y >> 3)).fold({i}, |a, b| a.rotate_left(5) ^ b) }}\n"
        ));
    }
    let out = env::var("OUT_DIR").unwrap();
    fs::write(Path::new(&out).join("gen.rs"), code).unwrap();
}
