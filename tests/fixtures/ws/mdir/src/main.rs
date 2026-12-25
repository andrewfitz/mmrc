// Bakes its checkout's path into the binary: never shareable across checkouts.
fn main() {
    println!("{}", env!("CARGO_MANIFEST_DIR"));
}
