use super::*;

#[test]
fn counts_the_words() {
    assert_eq!(count(include_str!("../../cases/two.txt")), 2);
}
