//! Changes that reach a test task in a way the selection of `turbo trace`
//! does not follow yet. A task with such a change is handed no document:
//! it runs every test.
//!
//! This is one function, [`trace_gaps`], and its tests are its contract.
//! It goes when the selection follows these changes itself: a file a tool
//! reads without an import, the build output of a dependency, and a patch
//! that an install applies to a package without a change of the lockfile.

use std::collections::{BTreeSet, HashSet};

use turborepo_repository::package_graph::{PackageName, PackageNode};
use turborepo_run::affected_tests::AffectedTestsContext;

use super::affected_test_runners::{PackageDirs, RunnerTask};

/// Why `task` runs every test although the selection is made, if it does.
pub(crate) fn trace_gaps(
    cx: &AffectedTestsContext<'_>,
    selection: &turborepo_trace::AffectedTests,
    packages: &PackageDirs,
    task: &RunnerTask<'_>,
) -> Option<String> {
    let upstream = upstream(cx, packages, task);
    gap(
        selection,
        &task.dir,
        &|path| packages.nearest(path),
        &upstream,
    )
}

fn gap<'p>(
    selection: &'p turborepo_trace::AffectedTests,
    dir: &str,
    nearest: &dyn Fn(&'p str) -> &'p str,
    upstream: &BTreeSet<&str>,
) -> Option<String> {
    let at_the_top = |path: &str| match path.rsplit_once('/') {
        None => true,
        Some((directory, _)) => directory == dir,
    };
    let unread = selection
        .unmatched_changes
        .iter()
        .filter(|path| at_the_top(path) || nearest(path) == dir)
        .chain(
            selection
                .unread_changes
                .iter()
                .filter(|path| at_the_top(path)),
        )
        .find(|path| unmodelled(path));
    if let Some(path) = unread {
        return Some(format!("{path} changed, and nothing says what reads it"));
    }
    let patch = selection
        .changed_paths
        .iter()
        .find(|path| path.split('/').rev().skip(1).any(|dir| dir == "patches"));
    if let Some(path) = patch {
        return Some(format!(
            "{path} changed, and a patch can change an installed package"
        ));
    }
    selection
        .changed_paths
        .iter()
        .map(|path| nearest(path))
        .find(|directory| upstream.contains(directory))
        .map(|directory| format!("it depends on a task of {directory}, which has changes"))
}

const NOT_READ_BY_TESTS: &[&str] = &[
    ".md",
    ".mdx",
    ".txt",
    ".rst",
    "LICENSE",
    "NOTICE",
    "CODEOWNERS",
    ".gitignore",
    ".gitattributes",
    ".editorconfig",
];

fn unmodelled(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    !NOT_READ_BY_TESTS
        .iter()
        .any(|known| name == *known || (known.starts_with('.') && name.ends_with(known)))
}

fn upstream<'d>(
    cx: &AffectedTestsContext<'_>,
    packages: &'d PackageDirs,
    task: &RunnerTask<'_>,
) -> BTreeSet<&'d str> {
    let definition = task.script.definition;
    let own = PackageName::from(task.id.package());
    let mut named: HashSet<PackageName> = definition
        .task_dependencies
        .iter()
        .filter_map(|dependency| dependency.as_inner().package())
        .map(PackageName::from)
        .collect();
    if !definition.topological_dependencies.is_empty() {
        named.extend(
            cx.package_graph
                .dependencies(&PackageNode::Workspace(own.clone()))
                .into_iter()
                .filter_map(|node| match node {
                    PackageNode::Workspace(name) => Some(name.clone()),
                    PackageNode::Root => None,
                }),
        );
    }
    named.remove(&own);
    packages
        .names
        .iter()
        .filter(|(_, name)| named.contains(name))
        .map(|(directory, _)| directory.as_str())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const PACKAGES: [&str; 3] = ["packages/math", "packages/dates", "apps/web"];

    fn nearest(path: &str) -> &str {
        PACKAGES
            .iter()
            .find(|dir| path.starts_with(&format!("{dir}/")))
            .copied()
            .unwrap_or("")
    }

    fn changes(
        unmatched: &[&str],
        unread: &[&str],
        changed: &[&str],
    ) -> turborepo_trace::AffectedTests {
        let owned = |paths: &[&str]| paths.iter().map(|path| (*path).to_owned()).collect();
        turborepo_trace::AffectedTests {
            items: Vec::new(),
            uncovered_tasks: Vec::new(),
            run_all: false,
            run_whole: Default::default(),
            unselected: Vec::new(),
            changed_paths: owned(changed),
            unmatched_changes: owned(unmatched),
            unread_changes: owned(unread),
        }
    }

    fn math(selection: &turborepo_trace::AffectedTests, upstream: &[&str]) -> bool {
        let upstream: BTreeSet<&str> = upstream.iter().copied().collect();
        gap(selection, "packages/math", &nearest, &upstream).is_some()
    }

    #[test]
    fn a_changed_file_nothing_reads_in_the_package_or_at_the_root_runs_every_test() {
        for path in [
            "packages/math/.babelrc",
            "packages/math/.env.test",
            "packages/math/data/rates.csv",
            ".npmrc",
            ".swcrc",
        ] {
            assert!(math(&changes(&[path], &[], &[path]), &[]), "{path}");
        }
        for path in ["packages/math/babel.config.js", "babel.config.js"] {
            assert!(math(&changes(&[], &[path], &[path]), &[]), "{path}");
        }
    }

    #[test]
    fn a_changed_file_elsewhere_or_of_documentation_does_not() {
        for path in [
            "packages/dates/.babelrc",
            "apps/web/data/rates.csv",
            "packages/math/README.md",
            "README.md",
            "LICENSE",
            "packages/math/notes.txt",
            ".gitignore",
            "CODEOWNERS",
        ] {
            assert!(!math(&changes(&[path], &[], &[path]), &[]), "{path}");
        }
        for path in [
            "packages/math/scripts/release.js",
            "packages/dates/babel.config.js",
            "tools/check.js",
        ] {
            assert!(!math(&changes(&[], &[path], &[path]), &[]), "{path}");
        }
        assert!(!math(
            &changes(&[], &[], &["packages/math/src/add.js"]),
            &[]
        ));
    }

    #[test]
    fn a_changed_patch_of_an_installed_package_runs_every_test() {
        for path in [
            "patches/left-pad+1.3.0.patch",
            ".yarn/patches/left-pad-npm-1.3.0.patch",
            "apps/web/patches/react.patch",
        ] {
            assert!(math(&changes(&[], &[], &[path]), &[]), "{path}");
        }
        for path in ["packages/math/src/patches.js", "docs/patches.md"] {
            assert!(!math(&changes(&[], &[], &[path]), &[]), "{path}");
        }
    }

    #[test]
    fn a_change_in_a_package_whose_task_results_the_task_takes_runs_every_test() {
        let changed = changes(&[], &[], &["packages/dates/src/day.js"]);
        assert!(math(&changed, &["packages/dates"]));
        assert!(!math(&changed, &["apps/web"]));
        assert!(!math(&changed, &[]));
    }
}
