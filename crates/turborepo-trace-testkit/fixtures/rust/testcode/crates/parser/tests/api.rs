#[test]
fn counts_through_the_api() {
    assert_eq!(parser::parse("a b"), 2);
    assert_eq!(parser::KEYWORDS.lines().count(), 2);
}
