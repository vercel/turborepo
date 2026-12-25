use std::path::Path;

#[test]
fn renders_the_data() {
    let data = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/samples");
    assert_eq!(report::render(&data), "data\n");
}
