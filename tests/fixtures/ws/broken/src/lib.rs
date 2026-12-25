include!(concat!(env!("OUT_DIR"), "/bulk.rs"));

#[cfg(feature = "broken")]
pub fn broken() -> u32 {
    "not a number"
}
