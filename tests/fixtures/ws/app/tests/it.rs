#[test]
fn report_is_complete() {
    let r = core_lib::report();
    assert!(r.contains("gen=42"), "{r}");
    assert!(r.contains("ext=5"), "{r}");
}
