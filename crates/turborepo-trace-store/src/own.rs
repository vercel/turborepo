#[derive(Clone, Debug, Default)]
pub(crate) struct Nested {
    roots: Vec<String>,
}

impl Nested {
    pub(crate) fn new(roots: impl IntoIterator<Item = String>) -> Nested {
        let mut roots: Vec<String> = roots
            .into_iter()
            .filter(|r| !r.is_empty() && r != ".")
            .collect();
        roots.sort_unstable();
        roots.dedup();
        Nested { roots }
    }

    fn is_root(&self, dir: &str) -> bool {
        self.roots.binary_search_by(|r| r.as_str().cmp(dir)).is_ok()
    }

    pub(crate) fn inside(&self, dir: &str, file: &str) -> bool {
        let mut i = if dir.is_empty() { 0 } else { dir.len() + 1 };
        while let Some(j) = file.get(i..).and_then(|rest| rest.find('/')) {
            let end = i + j;
            if self.is_root(&file[..end]) {
                return true;
            }
            i = end + 1;
        }
        false
    }

    pub(crate) fn listings(&self, dir: &str, files: &[String]) -> Vec<(String, &'static str)> {
        let _ = files;
        vec![(dir.to_owned(), "**")]
    }
}

#[cfg(test)]
mod tests {
    use super::Nested;

    fn nested() -> Nested {
        Nested::new(
            ["", "apps/web", "services/svc-a", ".github/actions"]
                .iter()
                .map(|s| s.to_string()),
        )
    }

    #[test]
    fn own_files_are_outside_nested_packages() {
        let n = nested();
        assert!(!n.inside("", "package.json"));
        assert!(!n.inside("", "scripts/release.mjs"));
        assert!(!n.inside("", "apps/README.md"));
        assert!(!n.inside("", ".github/workflows/ci.yml"));
        assert!(n.inside("", "apps/web/src/index.ts"));
        assert!(n.inside("", ".github/actions/setup/action.yml"));
        assert!(n.inside("", "services/svc-a/package.json"));
        assert!(!n.inside("apps/web", "apps/web/src/index.ts"));
    }

    #[test]
    fn listings_are_a_recursive_matcher_without_the_walk() {
        let n = nested();
        assert_eq!(n.listings("", &[]), [(String::new(), "**")]);
        assert_eq!(
            n.listings("apps/web", &["apps/web/src/index.ts".to_string()]),
            [("apps/web".to_string(), "**")]
        );
    }
}
