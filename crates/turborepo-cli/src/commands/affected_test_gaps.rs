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

/// A changed file that no file of the graph reads keeps every test of the
/// task when a tool the trace does not model can read it.
///
/// In the task's own package:
///
/// - a file the graph has no node for (data, a dotfile, the configuration of a
///   tool in a format the trace does not parse), anywhere in the package;
/// - a source file without an importer at the top of the package
///   (`babel.config.js`), or anywhere in the package when its name is that of a
///   tool's configuration ([`tool_configuration`]: `src/.babelrc.js`, which
///   babel reads for the files of `src`);
/// - a file without a reader that is no source code ([`source_code`]:
///   `config/values.json`, which a program can read by its path), anywhere in
///   the package.
///
/// At the top of the repository, for the task of another package: a file
/// that the tools of a JavaScript test run find by its name
/// ([`TEST_TOOLCHAIN`]), and a file named like the configuration of a tool
/// ([`tool_configuration`]) that is not known to stay out of a test run. A
/// test reads the files of other directories through imports and paths the
/// trace follows, and by computed paths inside its own package: any other
/// file at the top (data, a script nothing imports) is not found by a name.
///
/// Nowhere: a file of a tool that takes no part in a test run
/// ([`not_in_a_test_run`]: a linter, a formatter, an editor, CI,
/// documentation). That list is an assumption, and
/// [`counted_for_no_test`] says when it decides.
///
/// Any other source file without an importer in a directory of the package
/// (a script, an entry point) is not read by a test: code runs when it is
/// imported, and a tool finds a file that no import names by its name,
/// which these names are not.
fn gap<'p>(
    selection: &'p turborepo_trace::AffectedTests,
    dir: &str,
    nearest: &dyn Fn(&'p str) -> &'p str,
    upstream: &BTreeSet<&str>,
) -> Option<String> {
    let at_the_top_of_the_package = |path: &str| match path.rsplit_once('/') {
        None => dir.is_empty(),
        Some((directory, _)) => directory == dir,
    };
    let own = |path: &'p str| at_the_top_of_the_package(path) || nearest(path) == dir;
    let at_the_root = |path: &str| !path.contains('/');
    let found_by_name = |path: &str| test_toolchain(path) || tool_configuration(path);
    let unread = selection
        .unmatched_changes
        .iter()
        .filter(|path| own(path) || (at_the_root(path) && found_by_name(path)))
        .chain(selection.unread_changes.iter().filter(|path| {
            if own(path) {
                at_the_top_of_the_package(path) || tool_configuration(path) || !source_code(path)
            } else {
                at_the_root(path) && found_by_name(path)
            }
        }))
        .find(|path| !not_in_a_test_run(path));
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

/// The changed files without a reader that the assumptions of [`gap`] count
/// for no test, although a file of their kind kept every test before: the
/// configuration of a tool that takes no part in a test run
/// ([`TOOLS_OUTSIDE_TEST_RUNS`]), and a file at the top of the repository
/// that no test tool finds by its name. Documentation and the files of
/// git are not among them: nobody asks what reads those.
///
/// A file that another rule accounts for is not among them either: no
/// assumption decides about it. That is every file when every test is
/// selected, a file that a selected test is selected for (the definition
/// of its task, a name that refers to it), and the configuration of turbo
/// itself, which the tasks are read from.
pub(crate) fn counted_for_no_test(selection: &turborepo_trace::AffectedTests) -> Vec<&str> {
    use turborepo_trace::Reason;
    if selection.run_all {
        return Vec::new();
    }
    let selects: HashSet<&str> = selection
        .items
        .iter()
        .filter_map(|item| match &item.reason {
            Reason::FileChanged { file_path }
            | Reason::NameReferenced { file_path }
            | Reason::TaskChanged { file_path }
            | Reason::Uncertain { file_path } => Some(file_path.as_str()),
            _ => None,
        })
        .collect();
    selection
        .unmatched_changes
        .iter()
        .chain(&selection.unread_changes)
        .map(String::as_str)
        .filter(|path| !selects.contains(path) && !read_by_turbo(path))
        .filter(|path| {
            if not_in_a_test_run(path) {
                outside_test_runs(path, TOOLS_OUTSIDE_TEST_RUNS, TOOL_DIRECTORIES)
            } else {
                !path.contains('/') && !test_toolchain(path) && !tool_configuration(path)
            }
        })
        .collect()
}

/// Whether `path` is a configuration of turbo: the tasks, and what they
/// run with, are read from it.
fn read_by_turbo(path: &str) -> bool {
    matches!(
        path.rsplit('/').next().unwrap_or(path),
        "turbo.json" | "turbo.jsonc"
    )
}

/// File names that the tools of a JavaScript test run look for by
/// themselves, besides the names of [`tool_configuration`] (`*.config.*`,
/// dotfiles, `*rc`), each with the tool that finds it. `*` stands for any
/// characters.
const TEST_TOOLCHAIN: &[(&str, &str)] = &[
    // The runners, and what compiles the files of a test.
    ("jest.config.*", "jest"),
    ("jest.preset.*", "jest"),
    ("vitest.config.*", "vitest"),
    ("vitest.workspace.*", "vitest"),
    ("vite.config.*", "vite"),
    ("babel.config.*", "babel"),
    (".babelrc", "babel"),
    (".babelrc.*", "babel"),
    (".swcrc", "swc"),
    ("postcss.config.*", "postcss"),
    (".postcssrc", "postcss"),
    (".postcssrc.*", "postcss"),
    ("tailwind.config.*", "tailwind"),
    ("tsconfig.json", "typescript"),
    ("tsconfig.*.json", "typescript"),
    ("jsconfig.json", "typescript"),
    ("jsconfig.*.json", "typescript"),
    ("browserslist", "browserslist"),
    (".browserslistrc", "browserslist"),
    // What node and the runners take from the environment.
    (".env", "node"),
    (".env.*", "node"),
    // The version of the runtime.
    (".node-version", "node"),
    (".nvmrc", "node"),
    (".tool-versions", "node"),
    // The package managers: what is installed, and how scripts run.
    ("package.json", "package manager"),
    (".npmrc", "package manager"),
    (".yarnrc", "package manager"),
    (".yarnrc.yml", "package manager"),
    (".pnpmfile.cjs", "package manager"),
    ("pnpm-workspace.yaml", "package manager"),
    ("pnpm-lock.yaml", "package manager"),
    ("package-lock.json", "package manager"),
    ("npm-shrinkwrap.json", "package manager"),
    ("yarn.lock", "package manager"),
    ("bun.lock", "package manager"),
    ("bun.lockb", "package manager"),
    ("bunfig.toml", "package manager"),
];

/// File names of tools that take no part in a test run, each with its
/// tool: linters, formatters, checks of the repository's shape, hooks of
/// git, bots. An assumption: these tools run outside test runs. A test
/// that reads such a file by a computed path, and a test that starts such
/// a tool itself (a subprocess that formats or lints), is not selected for
/// a change of it.
const TOOLS_OUTSIDE_TEST_RUNS: &[(&str, &str)] = &[
    (".eslintrc", "eslint"),
    (".eslintrc.*", "eslint"),
    ("eslint.config.*", "eslint"),
    (".eslintignore", "eslint"),
    ("eslint-suppressions.json", "eslint"),
    (".oxlintrc.json", "oxlint"),
    ("oxlint.config.*", "oxlint"),
    (".oxfmtrc.json", "oxfmt"),
    (".oxfmtrc.jsonc", "oxfmt"),
    ("biome.json", "biome"),
    ("biome.jsonc", "biome"),
    (".prettierrc", "prettier"),
    (".prettierrc.*", "prettier"),
    ("prettier.config.*", "prettier"),
    (".prettierignore", "prettier"),
    // What formatters and editors take the shape of a file from.
    (".editorconfig", "formatters"),
    (".stylelintrc", "stylelint"),
    (".stylelintrc.*", "stylelint"),
    ("stylelint.config.*", "stylelint"),
    (".stylelintignore", "stylelint"),
    (".markdownlint.*", "markdownlint"),
    (".markdownlintignore", "markdownlint"),
    ("cspell.json", "cspell"),
    (".cspell.json", "cspell"),
    ("cspell.config.*", "cspell"),
    ("knip.json", "knip"),
    ("knip.jsonc", "knip"),
    (".knip.json", "knip"),
    (".knip.jsonc", "knip"),
    ("knip.ts", "knip"),
    ("knip.js", "knip"),
    ("knip.config.*", "knip"),
    (".syncpackrc", "syncpack"),
    (".syncpackrc.*", "syncpack"),
    ("syncpack.config.*", "syncpack"),
    (".lintstagedrc", "lint-staged"),
    (".lintstagedrc.*", "lint-staged"),
    ("lint-staged.config.*", "lint-staged"),
    (".commitlintrc", "commitlint"),
    (".commitlintrc.*", "commitlint"),
    ("commitlint.config.*", "commitlint"),
    ("renovate.json", "renovate"),
    ("renovate.json5", "renovate"),
    (".renovaterc", "renovate"),
    (".renovaterc.*", "renovate"),
    (".dockerignore", "docker"),
    (".vercelignore", "deployment"),
];

/// Directories of tools that take no part in a test run, anywhere on a
/// path: editors, CI and bots, hooks of git, change notes.
const TOOL_DIRECTORIES: &[&str] = &[
    ".github",
    ".vscode",
    ".idea",
    ".zed",
    ".devcontainer",
    ".husky",
    ".changeset",
];

/// File names of what describes the repository to people and to git:
/// documentation, licenses, owners, the files of git and of editors.
const REPOSITORY_META: &[(&str, &str)] = &[
    ("*.md", "documentation"),
    ("*.mdx", "documentation"),
    ("*.txt", "documentation"),
    ("*.rst", "documentation"),
    ("LICENSE", "license"),
    ("LICENSE.*", "license"),
    ("LICENSE-*", "license"),
    ("LICENCE", "license"),
    ("LICENCE.*", "license"),
    ("COPYING", "license"),
    ("NOTICE", "license"),
    ("CODEOWNERS", "owners"),
    (".gitignore", "git"),
    (".gitattributes", "git"),
    (".gitkeep", "git"),
    (".git-blame-ignore-revs", "git"),
    (".mailmap", "git"),
];

/// Whether `name` is `pattern`, in which one `*` stands for any characters.
fn named_like(name: &str, pattern: &str) -> bool {
    match pattern.split_once('*') {
        None => name == pattern,
        Some((start, end)) => {
            name.len() >= start.len() + end.len() && name.starts_with(start) && name.ends_with(end)
        }
    }
}

/// Whether the file name of `path` is one of [`TEST_TOOLCHAIN`].
fn test_toolchain(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    TEST_TOOLCHAIN
        .iter()
        .any(|(pattern, _)| named_like(name, pattern))
}

/// Whether `path` is a file of `names`, or in a directory of `directories`.
fn outside_test_runs(path: &str, names: &[(&str, &str)], directories: &[&str]) -> bool {
    let mut parts = path.rsplit('/');
    let name = parts.next().unwrap_or(path);
    names.iter().any(|(pattern, _)| named_like(name, pattern))
        || parts.any(|directory| directories.contains(&directory))
}

/// Whether `path` is a file that takes no part in a test run: of a tool of
/// [`TOOLS_OUTSIDE_TEST_RUNS`] or [`TOOL_DIRECTORIES`], or of
/// [`REPOSITORY_META`]. A name of [`TEST_TOOLCHAIN`] never is.
fn not_in_a_test_run(path: &str) -> bool {
    !test_toolchain(path)
        && (outside_test_runs(path, TOOLS_OUTSIDE_TEST_RUNS, TOOL_DIRECTORIES)
            || outside_test_runs(path, REPOSITORY_META, &[]))
}

/// Whether the file name of `path` is one that tools look for as their
/// configuration: a dotfile, `*.config.*`, `*rc` and `*rc.*`.
fn tool_configuration(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    let mut parts = name.split('.');
    let last = parts.next_back().unwrap_or(name);
    name.starts_with('.')
        || name.contains(".config.")
        || last.ends_with("rc")
        || parts.any(|part| part.ends_with("rc"))
}

/// Whether `path` is code of a language whose imports the trace follows.
fn source_code(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    name.rsplit_once('.').is_some_and(|(_, extension)| {
        [
            "js", "jsx", "ts", "tsx", "mjs", "cjs", "mts", "cts", "py", "go", "rs",
        ]
        .contains(&extension)
    })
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
        for path in [
            "packages/math/babel.config.js",
            "babel.config.js",
            // A tool's configuration in a directory of the package.
            "packages/math/src/.babelrc.js",
            "packages/math/src/deep/.babelrc.cjs",
            "packages/math/src/postcss.config.mjs",
            "packages/math/src/toolrc.ts",
            "packages/math/src/.hidden.js",
            // Data that a program reads by its path.
            "packages/math/config/values.json",
            "packages/math/src/schema.graphql",
        ] {
            assert!(math(&changes(&[], &[path], &[path]), &[]), "{path}");
        }
    }

    /// At the top of the repository, for the task of a package: what the
    /// tools of a test run find by name, one of each kind of
    /// [`TEST_TOOLCHAIN`], and a name of configuration that no list knows.
    #[test]
    fn a_changed_file_at_the_root_that_a_test_tool_finds_by_name_runs_every_test() {
        for path in [
            "jest.config.ts",
            "jest.preset.js",
            "vitest.workspace.ts",
            "vitest.config.mts",
            "vite.config.ts",
            "babel.config.json",
            ".babelrc",
            ".babelrc.json",
            ".swcrc",
            "postcss.config.cjs",
            ".postcssrc.json",
            "tailwind.config.ts",
            "tsconfig.json",
            "tsconfig.base.json",
            "jsconfig.json",
            "browserslist",
            ".browserslistrc",
            ".env",
            ".env.test",
            ".node-version",
            ".nvmrc",
            ".tool-versions",
            ".npmrc",
            ".yarnrc.yml",
            ".pnpmfile.cjs",
            "pnpm-workspace.yaml",
            "pnpm-lock.yaml",
            "bunfig.toml",
            // Names no list has: a dotfile, `*.config.*`, `*rc`.
            ".toolrc",
            "tool.config.json",
            ".hidden",
            "newtool.config.yaml",
        ] {
            assert!(math(&changes(&[path], &[], &[path]), &[]), "{path}");
            assert!(math(&changes(&[], &[path], &[path]), &[]), "{path}");
            assert!(
                counted_for_no_test(&changes(&[path], &[], &[path])).is_empty(),
                "{path}"
            );
        }
        // Every pattern of the list is a name the guard takes.
        for (pattern, tool) in TEST_TOOLCHAIN {
            let name = pattern.replace('*', "x");
            assert!(test_toolchain(&name), "{name} ({tool})");
            assert!(!not_in_a_test_run(&name), "{name} ({tool})");
            assert!(math(&changes(&[&name], &[], &[&name]), &[]), "{name}");
        }
    }

    /// The files of tools that take no part in a test run keep no test,
    /// at the root, in the package and below it: one of each tool, and
    /// every pattern of the lists.
    #[test]
    fn a_changed_file_of_a_tool_outside_test_runs_does_not() {
        for path in [
            ".eslintrc.json",
            "eslint.config.mjs",
            "eslint-suppressions.json",
            ".oxlintrc.json",
            "biome.jsonc",
            ".prettierrc",
            "prettier.config.js",
            ".prettierignore",
            "knip.json",
            "knip.config.ts",
            ".syncpackrc.json",
            ".lintstagedrc.json",
            "lint-staged.config.js",
            ".husky/pre-commit",
            "commitlint.config.js",
            "renovate.json",
            ".github/dependabot.yml",
            ".github/workflows/test.yml",
            ".editorconfig",
            ".gitattributes",
            "CODEOWNERS",
            ".changeset/config.json",
            ".changeset/odd-cats-run.md",
            ".vscode/settings.json",
            "LICENSE",
            "LICENSE.md",
            "packages/math/.eslintrc.js",
            "packages/math/test/.eslintrc.js",
            "packages/math/.prettierrc.json",
            "packages/math/knip.json",
            "packages/math/.vscode/launch.json",
        ] {
            assert!(!math(&changes(&[path], &[], &[path]), &[]), "{path}");
            assert!(!math(&changes(&[], &[path], &[path]), &[]), "{path}");
        }
        for (pattern, tool) in TOOLS_OUTSIDE_TEST_RUNS.iter().chain(REPOSITORY_META) {
            let name = pattern.replace('*', "x");
            assert!(not_in_a_test_run(&name), "{name} ({tool})");
            for path in [name.clone(), format!("packages/math/{name}")] {
                assert!(!math(&changes(&[&path], &[], &[&path]), &[]), "{path}");
            }
        }
        for directory in TOOL_DIRECTORIES {
            let path = format!("{directory}/file.json");
            assert!(!math(&changes(&[&path], &[], &[&path]), &[]), "{path}");
        }
        // No name is on both lists.
        for (pattern, _) in TEST_TOOLCHAIN {
            let name = pattern.replace('*', "x");
            assert!(
                !outside_test_runs(&name, TOOLS_OUTSIDE_TEST_RUNS, TOOL_DIRECTORIES)
                    && !outside_test_runs(&name, REPOSITORY_META, &[]),
                "{name}"
            );
        }
    }

    /// At the top of the repository, a file that no test tool finds by its
    /// name keeps no test of a package: data, a script nothing imports. In
    /// the task's own package, and for the task of the root package, it
    /// does as before.
    #[test]
    fn a_changed_file_at_the_root_without_a_name_tools_look_for_does_not() {
        for path in ["suppressions.json", "values.yaml", "Makefile", "Dockerfile"] {
            let changed = changes(&[path], &[], &[path]);
            assert!(!math(&changed, &[]), "{path}");
            assert_eq!(counted_for_no_test(&changed), [path]);
            // The task of the root package: the file is in its package.
            assert!(
                gap(&changed, "", &nearest, &BTreeSet::new()).is_some(),
                "{path}"
            );
        }
        for path in ["check.js", "release.mjs"] {
            let changed = changes(&[], &[path], &[path]);
            assert!(!math(&changed, &[]), "{path}");
            assert!(
                gap(&changed, "", &nearest, &BTreeSet::new()).is_some(),
                "{path}"
            );
        }
        // Said once for the run: the files of tools on the list, and not
        // documentation.
        let changed = changes(
            &[
                "knip.json",
                "README.md",
                ".gitignore",
                "packages/math/.eslintrc.json",
            ],
            &["eslint.config.mjs", "packages/math/src/unused.ts"],
            &[],
        );
        assert_eq!(
            counted_for_no_test(&changed),
            [
                "knip.json",
                "packages/math/.eslintrc.json",
                "eslint.config.mjs"
            ]
        );
    }

    /// A file that another rule accounts for is not said to be read by
    /// no test: the configuration of turbo, a file that a selected test
    /// names as its reason, and any file when every test is selected.
    #[test]
    fn a_file_that_another_rule_accounts_for_is_not_counted_for_no_test() {
        for path in ["turbo.json", "turbo.jsonc", "packages/math/turbo.json"] {
            assert!(
                counted_for_no_test(&changes(&[path], &[], &[path])).is_empty(),
                "{path}"
            );
        }
        // What a formatter reads is said, like the formatter's own file.
        for path in [".editorconfig", "packages/math/.editorconfig"] {
            assert_eq!(counted_for_no_test(&changes(&[path], &[], &[path])), [path]);
        }
        let mut changed = changes(&["Makefile", "values.yaml"], &[], &[]);
        assert_eq!(counted_for_no_test(&changed), ["Makefile", "values.yaml"]);
        changed.items.push(turborepo_trace::AffectedTest {
            path: "packages/math/test/add.test.js".to_owned(),
            package: "math".to_owned(),
            task: Some("math#test".to_owned()),
            framework: Some("jest".to_owned()),
            reason: turborepo_trace::Reason::TaskChanged {
                file_path: "Makefile".to_owned(),
            },
        });
        assert_eq!(counted_for_no_test(&changed), ["values.yaml"]);
        changed.run_all = true;
        assert!(counted_for_no_test(&changed).is_empty());
    }

    #[test]
    fn the_names_of_tool_configuration() {
        for name in [
            ".babelrc.js",
            ".babelrc",
            "src/.eslintrc.cjs",
            "vite.config.ts",
            "a/b/tailwind.config.js",
            ".env.js",
            "npmrc",
            "toolrc.json",
        ] {
            assert!(tool_configuration(name), "{name}");
        }
        for name in [
            "release.js",
            "src/index.ts",
            "configure.js",
            "config.js",
            "rc/x.js",
        ] {
            assert!(!tool_configuration(name), "{name}");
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
            "packages/math/src/unused.ts",
            "packages/math/src/deep/unused.py",
            "packages/dates/config/values.json",
            "packages/dates/babel.config.js",
            "packages/dates/src/.babelrc.js",
            "tools/check.js",
            "tools/.babelrc.js",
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
