/// The number of words in `line`.
pub fn words(line: &str) -> usize {
    parser::parse(line)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts() {
        assert_eq!(words("a b c"), 3);
    }
}
