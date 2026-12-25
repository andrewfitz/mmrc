// Generates a bulky module so that rustc takes a moment to type-check the crate (and so
// concurrent cargo runs overlap on it).
use std::{env, fmt::Write, fs, path::Path};

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let mut s = String::new();
    for i in 0..4000 {
        writeln!(
            s,
            "pub fn bulk_{i}(x: u64) -> u64 {{ let v: Vec<u64> = (0..x).map(|y| y.wrapping_mul({i})).collect(); v.iter().sum::<u64>() ^ {i} }}"
        )
        .unwrap();
    }
    fs::write(Path::new(&env::var("OUT_DIR").unwrap()).join("bulk.rs"), s).unwrap();
}
