fn main() {
    // Deliberate warning (unused variable) for the diagnostics test.
    let unused = 1;
    println!("{}", core_lib::report());
}

#[cfg(test)]
mod tests {
    #[test]
    fn report_has_widget() {
        assert!(core_lib::report().starts_with("Widget #7"));
    }
}
