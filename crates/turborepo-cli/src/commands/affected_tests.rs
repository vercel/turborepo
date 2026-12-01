//! The tests of a run that a change can affect
//! (`futureFlags.experimentalAffectedTests`), selected by `turbo trace`.
//!
//! `turbo trace affected` selects test files: for Rust, the crate roots of
//! unit and integration tests. A test task runs a command, and what narrows a
//! command is the runner's own arguments. What is narrowed here:
//!
//! | Command of the task | Narrowed to |
//! |---|---|
//! | `cargo test --workspace`, `cargo nextest run --workspace` | `--exclude <crate>` for every crate of the workspace without a selected test, before a `--`. The task does not run when no crate is left |
//!
//! A crate with one selected test runs all of its tests: the selection is by
//! test file, the narrowing by crate. Every other task runs as it is. So does
//! every task when the selection is not known: on a platform `turbo trace`
//! does not support, when it fails, and when it selects every test.
//!
//! The changes are those `turbo trace affected` reads without arguments: from
//! `TURBO_SCM_BASE` (else the merge base with the default branch) to
//! `TURBO_SCM_HEAD` (else the working tree).

use std::{
    collections::{BTreeSet, HashMap},
    env,
};

use turbopath::AbsoluteSystemPathBuf;
use turborepo_repository::package_graph::PackageName;
use turborepo_run::affected_tests::{AffectedTests, AffectedTestsContext, CommandTask, Narrowed};
use turborepo_task_id::TaskId;
use turborepo_trace::{AffectedRequest, Changes, Packages, Repo};

/// The framework of `turbo trace` whose tests `cargo test` runs.
const CARGO_TEST: &str = "cargo-test";

/// Narrows test tasks with the selection of `turbo trace affected`.
pub(crate) struct TraceAffectedTests {
    /// Where turbo was invoked.
    cwd: AbsoluteSystemPathBuf,
}

impl TraceAffectedTests {
    pub(crate) fn new(cwd: AbsoluteSystemPathBuf) -> Self {
        Self { cwd }
    }
}

impl AffectedTests for TraceAffectedTests {
    fn narrow(
        &self,
        cx: &AffectedTestsContext<'_>,
        tasks: &[CommandTask<'_>],
    ) -> HashMap<TaskId<'static>, Narrowed> {
        let mut narrowed = HashMap::new();
        let cargo: Vec<&CommandTask<'_>> = tasks
            .iter()
            .filter(|task| is_cargo_workspace_test(task.argv))
            .collect();
        if cargo.is_empty() || turborepo_trace::supported().is_err() {
            return narrowed;
        }

        let packages = Packages::new(cx.package_graph);
        let repo = Repo {
            root: cx.repo_root,
            cwd: &self.cwd,
            packages: &packages,
            scm: cx.scm,
            root_turbo_json: cx.root_turbo_json,
            cache_dir: cx.cache_dir,
        };
        let env_ref = |name: &str| env::var(name).ok().filter(|value| !value.is_empty());
        let request = AffectedRequest {
            changes: Changes::Scm {
                base: env_ref("TURBO_SCM_BASE"),
                head: env_ref("TURBO_SCM_HEAD"),
            },
            tests: vec![CARGO_TEST.to_owned()],
            strict: false,
            packages: None,
        };
        // The library is synchronous and CPU-bound (rayon inside).
        let selection =
            turborepo_rayon_compat::block_in_place(|| turborepo_trace::affected(&repo, &request));
        let selection = match selection {
            Ok(selection) => selection,
            Err(error) => {
                note(format!("affected tests: {error}; every test runs",));
                return narrowed;
            }
        };

        for task in cargo {
            // The crates of the task's workspace: the packages with a manifest
            // below the directory of the task's package.
            let crates = workspace_crates(cx, task.id);
            let Some(selected) = selected_crates(&selection, &crates) else {
                note(format!(
                    "affected tests: every test is selected; {} runs as it is",
                    task.id
                ));
                continue;
            };
            let result = narrow_cargo_test(task.argv, &crates, &selected);
            match &result {
                Narrowed::Args(_) => note(format!(
                    "affected tests: {} runs the tests of {} of {} crates",
                    task.id,
                    selected.len(),
                    crates.len()
                )),
                Narrowed::Skip => note(format!(
                    "affected tests: no test of {} is selected; it does not run",
                    task.id
                )),
            }
            narrowed.insert(task.id.clone(), result);
        }
        narrowed
    }
}

/// Says what was narrowed. On stderr: stdout is the run's (`--dry=json`).
fn note(message: String) {
    turborepo_stdio::stderrln!("{message}");
}

/// The names of the crates of the Cargo workspace that the package of `task`
/// is the root of.
fn workspace_crates(cx: &AffectedTestsContext<'_>, task: &TaskId<'_>) -> BTreeSet<String> {
    let own = PackageName::from(task.package());
    let directories: Vec<_> = cx.package_graph.package_scope_directories().collect();
    let Some(root) = directories
        .iter()
        .find(|(name, _)| *name == own)
        .map(|(_, directory)| cx.repo_root.resolve(directory))
    else {
        return BTreeSet::new();
    };
    directories
        .iter()
        .filter_map(|(name, directory)| {
            let directory = cx.repo_root.resolve(directory);
            // Not the workspace's own directory: its manifest is the
            // workspace's, whichever packages are there.
            (directory != root
                && directory.as_std_path().starts_with(root.as_std_path())
                && directory.join_component("Cargo.toml").exists())
            .then(|| name.to_string())
        })
        .collect()
}

/// Whether `argv` runs the tests of a whole Cargo workspace.
fn is_cargo_workspace_test(argv: &[String]) -> bool {
    let Some(program) = argv.first() else {
        return false;
    };
    let program = program.rsplit(['/', '\\']).next().unwrap_or(program);
    if !matches!(program, "cargo" | "cargo.exe") {
        return false;
    }
    let args = cargo_args(argv);
    // `cargo [+toolchain] test`, `cargo nextest run`.
    let mut words = args
        .iter()
        .filter(|arg| !arg.starts_with('-') && !arg.starts_with('+'));
    let runs_tests = match words.next().map(String::as_str) {
        Some("test" | "t") => true,
        Some("nextest") => words.next().map(String::as_str) == Some("run"),
        _ => false,
    };
    runs_tests
        && args
            .iter()
            .any(|arg| arg == "--workspace" || arg == "--all")
}

/// The arguments of cargo itself: after the program, before a `--`.
fn cargo_args(argv: &[String]) -> &[String] {
    let end = argv
        .iter()
        .position(|arg| arg == "--")
        .unwrap_or(argv.len());
    argv.get(1..end).unwrap_or_default()
}

/// The `--exclude` patterns of a cargo command.
fn excludes(argv: &[String]) -> Vec<&str> {
    let args = cargo_args(argv);
    let mut patterns = Vec::new();
    let mut at = 0;
    while at < args.len() {
        if args[at] == "--exclude" {
            patterns.extend(args.get(at + 1).map(String::as_str));
            at += 1;
        } else if let Some(pattern) = args[at].strip_prefix("--exclude=") {
            patterns.push(pattern);
        }
        at += 1;
    }
    patterns
}

/// Whether the cargo package pattern `pattern` (`*` and `?` wildcards) names
/// `name`.
fn pattern_matches(pattern: &str, name: &str) -> bool {
    fn matches(pattern: &[u8], name: &[u8]) -> bool {
        match (pattern.split_first(), name.split_first()) {
            (None, None) => true,
            (Some((b'*', rest)), _) => {
                matches(rest, name) || (!name.is_empty() && matches(pattern, &name[1..]))
            }
            (Some((b'?', rest)), Some((_, name))) => matches(rest, name),
            (Some((a, rest)), Some((b, name))) if a == b => matches(rest, name),
            _ => false,
        }
    }
    matches(pattern.as_bytes(), name.as_bytes())
}

/// The crates of `crates` with a selected test. `None`: the selection cannot
/// be narrowed to crates, and every test runs.
fn selected_crates(
    selection: &turborepo_trace::AffectedTests,
    crates: &BTreeSet<String>,
) -> Option<BTreeSet<String>> {
    if selection.run_all {
        return None;
    }
    let mut selected = BTreeSet::new();
    // A task whose tests the selection does not list runs whole.
    for task in &selection.uncovered_tasks {
        if crates.contains(&task.package) {
            selected.insert(task.package.clone());
        }
    }
    for test in &selection.items {
        match test.framework.as_deref() {
            Some(CARGO_TEST) => {
                // A test of a crate that is in no workspace this knows cannot
                // be placed.
                if !crates.contains(&test.package) {
                    return None;
                }
                selected.insert(test.package.clone());
            }
            Some(_) => {}
            // A file no framework lists always runs: with its crate, if it is
            // in one.
            None => {
                if crates.contains(&test.package) {
                    selected.insert(test.package.clone());
                }
            }
        }
    }
    Some(selected)
}

/// What `cargo test --workspace` is narrowed to when only the crates of
/// `selected` have a selected test.
fn narrow_cargo_test(
    argv: &[String],
    crates: &BTreeSet<String>,
    selected: &BTreeSet<String>,
) -> Narrowed {
    let excluded = excludes(argv);
    let runs = |name: &str| {
        !excluded
            .iter()
            .any(|pattern| pattern_matches(pattern, name))
    };
    if !selected.iter().any(|name| runs(name)) {
        return Narrowed::Skip;
    }
    Narrowed::Args(
        crates
            .iter()
            .filter(|name| !selected.contains(*name) && runs(name))
            .flat_map(|name| ["--exclude".to_owned(), name.clone()])
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use turborepo_trace::{AffectedTest, Reason, UncoveredTask};

    use super::*;

    fn argv(command: &str) -> Vec<String> {
        command.split(' ').map(str::to_owned).collect()
    }

    fn set(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
    }

    fn test(path: &str, package: &str, framework: Option<&str>) -> AffectedTest {
        AffectedTest {
            path: path.to_owned(),
            package: package.to_owned(),
            task: None,
            framework: framework.map(str::to_owned),
            reason: Reason::FileChanged {
                file_path: path.to_owned(),
            },
        }
    }

    fn selection(items: Vec<AffectedTest>) -> turborepo_trace::AffectedTests {
        turborepo_trace::AffectedTests {
            items,
            uncovered_tasks: Vec::new(),
            run_all: false,
            run_whole: Vec::new(),
            unselected: Vec::new(),
        }
    }

    #[test]
    fn the_commands_that_run_the_tests_of_a_workspace() {
        for yes in [
            "cargo test --workspace",
            "cargo t --all --no-fail-fast",
            "cargo +nightly test --locked --workspace --exclude a",
            "/usr/bin/cargo nextest run --workspace",
            "cargo test --workspace -- --nocapture",
        ] {
            assert!(is_cargo_workspace_test(&argv(yes)), "{yes}");
        }
        for no in [
            "cargo test",
            "cargo test --package=a",
            "cargo build --workspace",
            "cargo nextest list --workspace",
            "cargo test -- --workspace",
            "pnpm test --workspace",
            "cargo",
        ] {
            assert!(!is_cargo_workspace_test(&argv(no)), "{no}");
        }
    }

    #[test]
    fn the_crates_of_the_selected_tests() {
        let crates = set(&["a", "b", "c"]);
        let selected = selected_crates(
            &selection(vec![
                test("crates/a/src/lib.rs", "a", Some(CARGO_TEST)),
                test("crates/a/tests/it.rs", "a", Some(CARGO_TEST)),
                test("crates/c/src/lib.rs", "c", Some(CARGO_TEST)),
                // Another runner's test, and a file no framework lists.
                test("packages/web/a.test.ts", "web", Some("jest")),
                test("docs/x.spec.md", "docs", None),
            ]),
            &crates,
        );
        assert_eq!(selected, Some(set(&["a", "c"])));
    }

    #[test]
    fn a_selection_that_cannot_be_narrowed() {
        let crates = set(&["a", "b"]);
        let mut all = selection(vec![test("crates/a/src/lib.rs", "a", Some(CARGO_TEST))]);
        all.run_all = true;
        assert_eq!(selected_crates(&all, &crates), None);
        // A Rust test of a crate that is not in the workspace.
        let elsewhere = selection(vec![test("other/src/lib.rs", "other", Some(CARGO_TEST))]);
        assert_eq!(selected_crates(&elsewhere, &crates), None);
    }

    #[test]
    fn a_task_that_must_run_whole_selects_its_crate() {
        let crates = set(&["a", "b"]);
        let mut whole = selection(Vec::new());
        whole.uncovered_tasks = vec![
            UncoveredTask {
                task: "b#test".to_owned(),
                package: "b".to_owned(),
                description: String::new(),
            },
            UncoveredTask {
                task: "web#test".to_owned(),
                package: "web".to_owned(),
                description: String::new(),
            },
        ];
        assert_eq!(selected_crates(&whole, &crates), Some(set(&["b"])));
    }

    #[test]
    fn the_crates_without_a_selected_test_are_excluded() {
        let crates = set(&["a", "b", "c", "d"]);
        assert_eq!(
            narrow_cargo_test(&argv("cargo test --workspace"), &crates, &set(&["b"])),
            Narrowed::Args(argv("--exclude a --exclude c --exclude d"))
        );
        // Every crate is selected: nothing to add.
        assert_eq!(
            narrow_cargo_test(&argv("cargo test --workspace"), &crates, &crates),
            Narrowed::Args(Vec::new())
        );
    }

    #[test]
    fn what_the_command_excludes_itself_is_not_excluded_again() {
        let crates = set(&["a", "b", "tool-x", "tool-y"]);
        let command = argv("cargo test --workspace --exclude a --exclude=tool-*");
        assert_eq!(
            narrow_cargo_test(&command, &crates, &set(&["b"])),
            Narrowed::Args(Vec::new())
        );
        // An `--exclude` behind `--` is the test binary's.
        assert_eq!(
            narrow_cargo_test(
                &argv("cargo test --workspace -- --exclude a"),
                &set(&["a", "b"]),
                &set(&["b"])
            ),
            Narrowed::Args(argv("--exclude a"))
        );
    }

    #[test]
    fn a_task_without_a_selected_crate_does_not_run() {
        let crates = set(&["a", "b"]);
        let command = argv("cargo test --workspace --exclude a");
        assert_eq!(
            narrow_cargo_test(&command, &crates, &BTreeSet::new()),
            Narrowed::Skip
        );
        // The only selected crate is one the command excludes.
        assert_eq!(
            narrow_cargo_test(&command, &crates, &set(&["a"])),
            Narrowed::Skip
        );
    }

    #[test]
    fn package_patterns() {
        assert!(pattern_matches("turborepo-trace*", "turborepo-trace-core"));
        assert!(pattern_matches("turborepo-trace*", "turborepo-trace"));
        assert!(pattern_matches("a?c", "abc"));
        assert!(!pattern_matches("turborepo-trace*", "turbo-trace"));
        assert!(!pattern_matches("a", "ab"));
    }
}
