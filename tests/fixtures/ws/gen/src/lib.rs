include!(concat!(env!("OUT_DIR"), "/gen.rs"));

pub fn answer() -> u32 {
    GENERATED + 1
}
