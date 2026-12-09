//! The tests of a run that a change can affect, selected by `turbo trace`.
//!
//! `turbo trace affected` selects test files: for Rust, the crate roots of
//! unit and integration tests. A test task runs a command, and what narrows a
//! command is the runner's own arguments. What is narrowed here:
//!
//! | Inferred command | Narrowed to |
//! |---|---|
//! | `cargo test --workspace --locked` | `--exclude <crate>` for every crate of the workspace without a selected test. The task does not run when no crate has one |
//!
//! A crate with one selected test runs all of its tests: the selection is by
//! test file, the narrowing by crate.
//!
//! A script of a package keeps its command and always runs. When it starts
//! jest or vitest and the runner loads the plugin of `@turbo/trace`, the
//! task is handed its selected test files and the run they were selected
//! for, which the plugin compares with its own
//! ([`super::affected_test_runners`]).
//!
//! Every other task runs as it is. So does every task when there is nothing
//! to select with: on a platform `turbo trace` does not support, without a
//! change, when the changes cannot be read, when the selection fails, and
//! when it selects every test.
//!
//! The selection is made once for the run, for the frameworks of the tasks
//! it can narrow. `TURBO_AFFECTED_TESTS=0` switches all of it off for a run,
//! a selection of the user's included: no task is handed one.
//!
//! The changes are those `turbo trace affected` reads without arguments: from
//! `TURBO_SCM_BASE` (else the base of the pull request in GitHub Actions,
//! else the merge base with the default branch) to `TURBO_SCM_HEAD` (else the
//! working tree).

use std::{
    collections::{BTreeSet, HashMap},
    env,
};

use turbopath::AbsoluteSystemPathBuf;
use turborepo_repository::package_graph::PackageName;
use turborepo_run::affected_tests::{
    AffectedTests, AffectedTestsContext, InferredCommand, Narrowed, PackageScript,
};
use turborepo_task_id::TaskId;
use turborepo_trace::{AffectedRequest, Changes, Packages, Repo};
use turborepo_types::affected_tests_switched_off as switched_off;

use super::affected_test_runners;

/// The framework of `turbo trace` whose tests `cargo test` runs.
const CARGO_TEST: &str = "cargo-test";

/// The environment variable that switches the narrowing off for a run:
/// with `0`, `false` or `off`, every task runs every test. A selection of
/// the user's (`TURBO_TRACE_SELECTION`) is then not part of a task's hash,
/// and it does not reach the task either: the run withholds the variable
/// from every task, in every environment mode.
const SWITCH: &str = turborepo_types::AFFECTED_TESTS_SWITCH_ENV_VAR;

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
        tasks: &[InferredCommand<'_>],
        scripts: &[PackageScript<'_>],
    ) -> HashMap<TaskId<'static>, Narrowed> {
        let mut narrowed = HashMap::new();
        if switched_off(env::var(SWITCH).ok().as_deref()) || turborepo_trace::supported().is_err() {
            return narrowed;
        }
        let cargo: Vec<&InferredCommand<'_>> = tasks
            .iter()
            .filter(|task| is_cargo_workspace_test(&task.argv))
            .collect();
        let packages = Packages::new(cx.package_graph);
        // Git is asked for the changes once: whether there is one, and then
        // the selection, read the same working tree.
        let read_changes = turborepo_trace::ChangesCache::default();
        let repo = Repo {
            root: cx.repo_root,
            cwd: &self.cwd,
            packages: &packages,
            scm: cx.scm,
            root_turbo_json: cx.root_turbo_json,
            cache_dir: cx.cache_dir,
            changes: Some(&read_changes),
        };
        let started = std::time::Instant::now();
        let env_ref = |name: &str| env::var(name).ok().filter(|value| !value.is_empty());
        let changes = Changes::Scm {
            base: env_ref("TURBO_SCM_BASE"),
            head: env_ref("TURBO_SCM_HEAD"),
        };
        // A selection of the user's: the runners read that one, and its
        // digest says what they run. Else the scripts whose test runner
        // applies a selection itself.
        let runners = if let Some(path) = affected_test_runners::user_selection_path() {
            affected_test_runners::user_selection(cx, &path, scripts, &mut narrowed);
            Vec::new()
        } else {
            affected_test_runners::runner_tasks(cx, &repo, &changes, scripts)
        };
        tracing::debug!(
            "affected tests: {} of {} scripts start a runner with the plugin ({:?})",
            runners.len(),
            scripts.len(),
            started.elapsed()
        );
        if cargo.is_empty() && runners.is_empty() {
            return narrowed;
        }
        // One selection for the run: the frameworks of the tasks it narrows.
        let mut tests: Vec<String> = Vec::new();
        if !cargo.is_empty() {
            tests.push(CARGO_TEST.to_owned());
        }
        for run in runners.iter().flat_map(|task| &task.runs) {
            if !tests.contains(&run.framework) {
                tests.push(run.framework.clone());
            }
        }
        let request = AffectedRequest {
            changes,
            tests,
            strict: false,
            packages: None,
        };
        // The library is synchronous and CPU-bound (rayon inside).
        let selection = turborepo_rayon_compat::block_in_place(|| {
            turborepo_trace::affected_by_changes(&repo, &request)
        });
        tracing::debug!("affected tests: selection made ({:?})", started.elapsed());
        let selection = match selection {
            Ok(Some(selection)) => selection,
            // Without a base to compare with there is nothing to select
            // with, and asking for the tests means running them: a checkout
            // of the default branch (the base is the commit that is checked
            // out), a repository that is not git's, a clone without the
            // base.
            Ok(None) => return narrowed,
            Err(error) => {
                note(format!("affected tests: {error}; every test runs"));
                return narrowed;
            }
        };

        // The base is another commit, and no file differs from it: said
        // apart from the run without a base, which says nothing.
        if selection.changed_paths.is_empty() && matches!(request.changes, Changes::Scm { .. }) {
            note(
                "affected tests: no file differs from the base of the changes, so no test is \
                 affected by them"
                    .to_owned(),
            );
        }
        for task in cargo {
            // The crates of the task's workspace: the packages with a manifest
            // below the directory of the task's package.
            let crates = workspace_crates(cx, task.id);
            let Some(selected) = selected_crates(&selection, &crates) else {
                tracing::debug!(
                    "affected tests: every test is selected; {} runs as it is",
                    task.id
                );
                continue;
            };
            let result = narrow_cargo_test(&crates, &selected);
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
                // An inferred command is narrowed by its arguments.
                Narrowed::Selection(_) => {}
            }
            narrowed.insert(task.id.clone(), result);
        }
        affected_test_runners::narrow(cx, &selection, &runners, &mut narrowed, &note);
        tracing::debug!("affected tests: tasks narrowed ({:?})", started.elapsed());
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

/// Whether `argv` is the inferred command that runs the tests of a whole
/// Cargo workspace.
fn is_cargo_workspace_test(argv: &[String]) -> bool {
    matches!(
        argv,
        [cargo, test, rest @ ..]
            if cargo == "cargo" && test == "test" && rest.iter().any(|arg| arg == "--workspace")
    )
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
fn narrow_cargo_test(crates: &BTreeSet<String>, selected: &BTreeSet<String>) -> Narrowed {
    if selected.is_empty() {
        return Narrowed::Skip;
    }
    Narrowed::Args(
        crates
            .iter()
            .filter(|name| !selected.contains(*name))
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
            run_whole: Default::default(),
            unselected: Vec::new(),
            changed_paths: Vec::new(),
            unmatched_changes: Vec::new(),
            unread_changes: Vec::new(),
        }
    }

    #[test]
    fn the_switch() {
        for off in ["0", "false", "FALSE", "off", " no "] {
            assert!(switched_off(Some(off)), "{off}");
        }
        for on in ["", "1", "true", "on", "yes"] {
            assert!(!switched_off(Some(on)), "{on}");
        }
        assert!(!switched_off(None));
    }

    #[test]
    fn the_inferred_command_that_runs_the_tests_of_a_workspace() {
        assert!(is_cargo_workspace_test(&argv(
            "cargo test --workspace --locked"
        )));
        for no in [
            "cargo test --package=a --locked",
            "cargo clippy --workspace --locked",
            "cargo fmt --all",
            "go test ./...",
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
            narrow_cargo_test(&crates, &set(&["b"])),
            Narrowed::Args(argv("--exclude a --exclude c --exclude d"))
        );
        // Every crate is selected: nothing to add.
        assert_eq!(
            narrow_cargo_test(&crates, &crates),
            Narrowed::Args(Vec::new())
        );
    }

    #[test]
    fn a_task_without_a_selected_crate_does_not_run() {
        let crates = set(&["a", "b"]);
        assert_eq!(narrow_cargo_test(&crates, &BTreeSet::new()), Narrowed::Skip);
    }
}
