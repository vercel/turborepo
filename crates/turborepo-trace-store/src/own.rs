//! A package's own files: what is below its directory and not inside a package
//! nested below it. Used for membership hubs of the root package's
//! whole-package fallback (`turborepo_trace_tasks::spec::Membership::own`,
//! `turborepo_trace_tasks::fallback`): the hub of `**` at the repository root
//! with `own` set has the root package's files as members, not the files of the
//! workspace members.

/// The package roots of a repository (repo-relative, without the root package),
/// sorted.
#[derive(Clone, Debug, Default)]
pub(crate) struct Nested {
    roots: Vec<String>,
}

impl Nested {
    /// From package roots (`""` and `"."`, the root package, are dropped).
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

    /// Whether `file` (repo-relative, below `dir`) is inside a package nested
    /// below `dir`: not one of the own files of `dir`'s package.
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

    /// The membership that covers the own files below `dir`: `(dir, "**")`.
    /// Nested packages are excluded when the path is matched
    /// by the graph engine, not by splitting this into the directories the
    /// current walk happens to contain. A removed own-file subtree therefore
    /// still matches. `files` is unused; kept so callers that already hold the
    /// walk do not grow a second signature.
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
        // Below a package directory itself, only deeper packages count.
        assert!(!n.inside("apps/web", "apps/web/src/index.ts"));
    }

    #[test]
    fn listings_are_a_recursive_matcher_without_the_walk() {
        let n = nested();
        // The file list is not consulted: a directory that no longer exists is
        // still covered by the same matcher.
        assert_eq!(n.listings("", &[]), [(String::new(), "**")]);
        assert_eq!(
            n.listings("apps/web", &["apps/web/src/index.ts".to_string()]),
            [("apps/web".to_string(), "**")]
        );
    }
}
