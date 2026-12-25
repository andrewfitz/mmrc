pub use macros::Describe;

pub trait Describe {
    fn name(&self) -> &'static str;
}

pub const DATA: &str = include_str!("../../shared/data.txt");

#[derive(Describe)]
pub struct Widget {
    pub id: u32,
}

pub fn report() -> String {
    let w = Widget { id: 7 };
    format!(
        "{} #{}: {} | gen={} ({}) | ext={}",
        w.name(),
        w.id,
        DATA.trim(),
        gen::answer(),
        gen::greeting(),
        ext::ext_value()
    )
}

// Deliberate warning (dead code) for the diagnostics test.
fn unused_helper() {}

#[cfg(test)]
mod tests {
    #[test]
    fn report_mentions_data() {
        assert!(super::report().contains("shared data"));
    }

    /// The test threads the runner granted, written where the test asks.
    #[test]
    fn report_test_threads() {
        if let Ok(p) = std::env::var("FIXTURE_TEST_THREADS_FILE") {
            let n = std::env::var("RUST_TEST_THREADS").unwrap_or_default();
            std::fs::write(p, n).unwrap();
        }
    }
}
