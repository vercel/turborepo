use std::collections::BTreeSet;

pub(crate) fn same_lines(old: Option<&str>, new: Option<&str>) -> bool {
    let lines = |t: Option<&str>| -> BTreeSet<String> {
        t.unwrap_or("")
            .lines()
            .map(|l| l.split_ascii_whitespace().collect::<Vec<_>>().join(" "))
            .filter(|l| !l.is_empty())
            .collect()
    };
    lines(old) == lines(new)
}

#[cfg(test)]
mod tests {
    use super::same_lines;

    const A: &str = "a.test/m v1.0.0 h1:AAA=\na.test/m v1.0.0/go.mod h1:BBB=\n";

    #[test]
    fn order_and_whitespace_do_not_count() {
        let reordered = "a.test/m v1.0.0/go.mod  h1:BBB=\n\na.test/m v1.0.0 h1:AAA=\n";
        assert!(same_lines(Some(A), Some(reordered)));
        assert!(same_lines(None, Some("\n")));
    }

    #[test]
    fn a_changed_added_or_removed_hash_counts() {
        assert!(!same_lines(Some(A), Some(&A.replace("AAA", "CCC"))));
        assert!(!same_lines(
            Some(A),
            Some(&format!("{A}b.test/n v0.1.0 h1:DDD=\n"))
        ));
        assert!(!same_lines(Some(A), None));
    }
}
