mod grammar;

/// The words every build of the parser knows.
pub const KEYWORDS: &str = include_str!("keywords.txt");

/// The number of words in `src`.
pub fn parse(src: &str) -> usize {
    grammar::count(src)
}

#[cfg(test)]
mod tests {
    use super::*;

    const CASE: &str = include_str!("../cases/one.txt");

    #[test]
    fn parses_a_case() {
        assert_eq!(parse(CASE), testkit::words_of_case_one());
    }
}
