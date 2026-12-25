// Bakes this target dir's OUT_DIR into the binary: never shareable across target dirs.
fn main() {
    println!("{}", env!("OUT_DIR"));
}
