//! The test files of a jest or vitest task that a change can affect.
//!
//! A script of a package is the package's: `turbo run` does not change its
//! command, and it always runs. A test runner can apply a selection itself,
//! with the plugin of `@turbo/trace` for it (`withTurboTrace` for jest,
//! `turboTrace()` for vitest). The plugin reads the document named by
//! `TURBO_TRACE_SELECTION` and drops the test files the document lists as
//! not selected; every other file runs. So the opt-in is the plugin: a task
//! is narrowed only when
//!
//! - a package of the repository declares `@turbo/trace`,
//! - everything its script starts is jest or vitest in its own package,
//!   directly or through a binary of a workspace package that wraps the runner,
//! - the runner's configuration is the one in the package, and it loads the
//!   plugin, and
//! - the run has no pass-through arguments: they reach the runner, and can name
//!   another configuration.
//!
//! The second and third are answered by the task model of `turbo trace`
//! (`turborepo_trace::selection_runs`), not by the text of the script.
//!
//! | The selection, below the task's package | The task |
//! |---|---|
//! | Lists some test files as not selected | Runs with a document of its own test files ([`Narrowed::Selection`]): the runner drops those files, also when that is every file the document lists |
//! | Lists no file as not selected, covers the package by a directory that runs whole, or selects every test | Runs as it is |
//!
//! A task is never left out: what a script does besides running the test
//! files the selection knows (a `pretest` script, a binary that checks
//! something first, test files of another configuration or outside the
//! package) is not for the selection to say.
//!
//! No task is narrowed when a changed file steers what every test runs with
//! and the selection does not follow it yet: a `package.json`, a lockfile of
//! a JavaScript package manager, a `turbo.json` ([`steering_change`]).
//!
//! # The document of a task
//!
//! A task gets the selection of its own package directory, not that of the
//! repository ([`task_document`]). What the plugin drops is a function of the
//! bytes it reads, so the digest of these bytes says what the task runs, and
//! it is the part of the task's hash that a selection adds
//! (`TaskDefinition::test_selection`). A change elsewhere in the repository
//! leaves the document as it is, and the task's hash with it. A test file
//! outside the package directory is one the document does not list, and the
//! plugin runs every file it does not find there.
//!
//! The documents are files of the graph directory (`.turbo/trace`), which is
//! never a change of the repository, named by their digest.
//!
//! # A selection of the user's
//!
//! When `TURBO_TRACE_SELECTION` is set for `turbo` itself, the runners read
//! that document and `turbo run` makes none. What a runner with the plugin
//! runs then depends on the document, so its digest is part of the hash of
//! each such task ([`user_selection`]).

use std::{
    collections::{BTreeSet, HashMap},
    env, fs,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

use sha2::{Digest, Sha256};
use turborepo_repository::package_graph::PackageName;
use turborepo_run::affected_tests::{AffectedTestsContext, Narrowed, PackageScript};
use turborepo_task_id::TaskId;
use turborepo_trace::{Repo, RunnerSelection, Script};
use turborepo_types::{TEST_SELECTION_ENV_VAR, TestSelection};

/// The package of the runner plugins.
const PLUGIN_PACKAGE: &str = "@turbo/trace";

/// Where the documents are, below the repository root: in the graph
/// directory of `turbo trace`.
const SELECTIONS_DIR: &str = ".turbo/trace/selections";

/// More tasks than this without a selected test file are said in one line.
const MANY_TASKS: usize = 10;

/// A document nothing wrote or read for this long is removed.
const KEPT_FOR: Duration = Duration::from_secs(24 * 60 * 60);

/// A task whose script starts a test runner that loads the plugin.
pub(crate) struct RunnerTask<'a> {
    pub(crate) id: &'a TaskId<'static>,
    /// `jest`, `vitest`: the frameworks of `turbo trace` whose tests it runs.
    pub(crate) frameworks: Vec<String>,
    /// The directory of the task's package, relative to the repository root
    /// and `/`-separated (empty: the root).
    dir: String,
}

/// The tasks of `scripts` whose runner applies a selection: see the module
/// docs. Empty, with nothing read, when no package declares the plugins and
/// when the run has pass-through arguments.
pub(crate) fn runner_tasks<'a>(
    cx: &AffectedTestsContext<'_>,
    repo: &Repo<'_>,
    scripts: &'a [PackageScript<'a>],
) -> Vec<RunnerTask<'a>> {
    if scripts.is_empty() {
        return Vec::new();
    }
    if !cx.pass_through_args.is_empty() {
        tracing::debug!(
            "affected tests: the run has pass-through arguments; the scripts run as they are"
        );
        return Vec::new();
    }
    let declared = std::iter::once(PackageName::Root)
        .chain(
            cx.package_graph
                .package_scope_directories()
                .map(|(name, _)| name),
        )
        .any(|package| {
            cx.package_graph
                .has_dependency_declaration(&package, PLUGIN_PACKAGE)
        });
    if !declared {
        return Vec::new();
    }
    let located: Vec<(&PackageScript<'a>, String)> = scripts
        .iter()
        .filter_map(|task| {
            let package = PackageName::from(task.id.package());
            let directory = cx.package_graph.package_dir(&package)?;
            Some((task, directory.to_unix().to_string()))
        })
        .collect();
    let asked: Vec<Script<'_>> = located
        .iter()
        .map(|(task, dir)| Script {
            dir: dir.as_str(),
            name: task.id.task(),
            text: task.script,
        })
        .collect();
    // Synchronous file reads, on several threads.
    let runs =
        turborepo_rayon_compat::block_in_place(|| turborepo_trace::selection_runs(repo, &asked));
    let mut tasks: Vec<RunnerTask<'a>> = located
        .iter()
        .zip(runs)
        .filter_map(|((task, dir), runs)| {
            Some(RunnerTask {
                id: task.id,
                frameworks: runs?.frameworks,
                dir: dir.clone(),
            })
        })
        .collect();
    // The scripts come in no order: what is said of them does.
    tasks.sort_by_cached_key(|task| task.id.to_string());
    tasks
}

/// The value of `TURBO_TRACE_SELECTION` in the environment of `turbo`: the
/// user hands the runners a selection.
pub(crate) fn user_selection_path() -> Option<String> {
    env::var(TEST_SELECTION_ENV_VAR)
        .ok()
        .filter(|value| !value.is_empty())
}

/// The selection the user hands the runners (`path`, the value of
/// `TURBO_TRACE_SELECTION`), as part of the hash of each of `tasks`: the
/// digest of the document. A relative path is the runner's, which starts in
/// the task's package. A document that cannot be read is one the plugin
/// reads no selection from: every test runs, and the task has the hash of
/// the task that runs every test.
pub(crate) fn user_selection(
    cx: &AffectedTestsContext<'_>,
    path: &str,
    tasks: &[RunnerTask<'_>],
    narrowed: &mut HashMap<TaskId<'static>, Narrowed>,
) {
    for task in tasks {
        let document = cx.repo_root.as_std_path().join(&task.dir).join(path);
        let Ok(bytes) = fs::read(&document) else {
            tracing::debug!(
                "affected tests: {TEST_SELECTION_ENV_VAR} names no readable file for {}",
                task.id
            );
            continue;
        };
        narrowed.insert(
            task.id.clone(),
            Narrowed::Selection(TestSelection {
                digest: format!("{:x}", Sha256::digest(&bytes)),
                path: path.to_owned(),
            }),
        );
    }
}

/// File names that steer what every test of a package, or of the
/// repository, runs with: the manifests, the lockfiles of the JavaScript
/// package managers, and turbo's configuration.
const STEERING_FILES: &[&str] = &[
    "package.json",
    "package-lock.json",
    "npm-shrinkwrap.json",
    "pnpm-lock.yaml",
    "pnpm-workspace.yaml",
    "yarn.lock",
    "bun.lock",
    "bun.lockb",
    "turbo.json",
    "turbo.jsonc",
];

/// The first of the changed paths that is one of [`STEERING_FILES`], in any
/// directory. With such a change (another version of the runner, another
/// script, another task configuration) the scripts run as they are.
pub(crate) fn steering_change(changed_paths: &[String]) -> Option<&str> {
    changed_paths
        .iter()
        .map(String::as_str)
        .find(|path| STEERING_FILES.contains(&path.rsplit(['/', '\\']).next().unwrap_or(path)))
}

/// Narrows `tasks` with `selection`, and says so. A task that is left out
/// runs as it is.
pub(crate) fn narrow(
    cx: &AffectedTestsContext<'_>,
    selection: &turborepo_trace::AffectedTests,
    tasks: &[RunnerTask<'_>],
    narrowed: &mut HashMap<TaskId<'static>, Narrowed>,
    note: &dyn Fn(String),
) {
    if tasks.is_empty() {
        return;
    }
    if let Some(path) = steering_change(&selection.changed_paths) {
        note(format!(
            "affected tests: {path} changed; every test of the jest and vitest tasks runs"
        ));
        return;
    }
    let directory = cx.repo_root.as_std_path().join(SELECTIONS_DIR);
    remove_old_documents(&directory);
    // The tasks without a selected test file, each with the number of test
    // files its document lists: said together when they are many.
    let mut none_selected: Vec<(&TaskId<'static>, usize)> = Vec::new();
    for task in tasks {
        let Some(document) = task_document(selection, &task.id.to_string(), &task.dir) else {
            tracing::debug!(
                "affected tests: no test file of {} can be left out; it runs as it is",
                task.id
            );
            continue;
        };
        match write_document(&directory, &document) {
            Ok(test_selection) => {
                if document.files.is_empty() {
                    none_selected.push((task.id, document.total));
                } else {
                    note(format!(
                        "affected tests: {} runs {} of {} test files",
                        task.id,
                        document.files.len(),
                        document.total
                    ));
                }
                narrowed.insert(task.id.clone(), Narrowed::Selection(test_selection));
            }
            Err(error) => note(format!(
                "affected tests: the selection of {} cannot be written to {} ({error}); every \
                 test of it runs",
                task.id,
                directory.display()
            )),
        }
    }
    if none_selected.len() > MANY_TASKS {
        note(format!(
            "affected tests: {} tasks run 0 of their test files",
            none_selected.len()
        ));
    } else {
        for (id, total) in none_selected {
            note(format!("affected tests: {id} runs 0 of {total} test files"));
        }
    }
}

/// The selection as the runner of the task `id`, whose package is in `dir`,
/// reads it: the test files at or below `dir`. `None` when the task runs as
/// it is: every test is selected, the package is below a directory whose
/// tests all run, the task is one whose tests cannot be mapped to files, or
/// no test file below `dir` is left out.
fn task_document(
    selection: &turborepo_trace::AffectedTests,
    id: &str,
    dir: &str,
) -> Option<RunnerSelection> {
    if selection.run_all || selection.uncovered_tasks.iter().any(|task| task.task == id) {
        return None;
    }
    let prefix = if dir.is_empty() || dir == "." {
        String::new()
    } else {
        format!("{dir}/")
    };
    // A directory that runs whole and holds the package (the empty one holds
    // every package).
    if selection
        .run_whole
        .iter()
        .any(|whole| prefix.starts_with(whole.as_str()))
    {
        return None;
    }
    let below = |path: &str| path.starts_with(prefix.as_str());
    let unselected: Vec<String> = selection
        .unselected
        .iter()
        .filter(|path| below(path.as_str()))
        .cloned()
        .collect();
    if unselected.is_empty() {
        return None;
    }
    // One item per framework that takes a file: the document lists a file
    // once.
    let files: Vec<String> = selection
        .items
        .iter()
        .filter(|test| below(test.path.as_str()))
        .map(|test| test.path.clone())
        .collect::<BTreeSet<String>>()
        .into_iter()
        .collect();
    // The directories below the package that run whole (a package nested in
    // it): the plugin drops no file of them.
    let run_whole: Vec<String> = selection
        .run_whole
        .iter()
        .filter(|whole| below(whole.as_str()))
        .cloned()
        .collect();
    let total = files.len() + unselected.len();
    Some(RunnerSelection {
        version: 1,
        run_all: false,
        run_whole,
        files,
        unselected,
        total,
    })
}

/// Writes `document` into `directory`, named by the digest of its bytes.
fn write_document(directory: &Path, document: &RunnerSelection) -> std::io::Result<TestSelection> {
    let mut bytes = serde_json::to_vec(document).map_err(std::io::Error::other)?;
    bytes.push(b'\n');
    let digest = format!("{:x}", Sha256::digest(&bytes));
    let path = directory.join(format!("{digest}.json"));
    // A document of this name holds these bytes: runs of the same selection
    // share it.
    if fs::read(&path).is_ok_and(|existing| existing == bytes) {
        // Read again by this run: kept (see `remove_old_documents`).
        let _ = fs::File::options()
            .append(true)
            .open(&path)
            .and_then(|file| file.set_modified(SystemTime::now()));
    } else {
        fs::create_dir_all(directory)?;
        // Whole or not at all: a runner never reads half a document.
        let partial: PathBuf = directory.join(format!("{digest}.{}.tmp", std::process::id()));
        fs::write(&partial, &bytes)?;
        fs::rename(&partial, &path)?;
    }
    Ok(TestSelection {
        digest,
        path: path.to_string_lossy().into_owned(),
    })
}

/// Removes the documents of `directory` that no run touched for a day.
fn remove_old_documents(directory: &Path) {
    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let old = entry
            .metadata()
            .and_then(|metadata| metadata.modified())
            .ok()
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|age| age > KEPT_FOR);
        if old {
            let _ = fs::remove_file(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use turborepo_trace::{AffectedTest, Reason, UncoveredTask};

    use super::*;

    fn selected(path: &str, package: &str, framework: Option<&str>) -> AffectedTest {
        AffectedTest {
            path: path.to_owned(),
            package: package.to_owned(),
            task: None,
            framework: framework.map(str::to_owned),
            reason: Reason::TestChanged,
        }
    }

    fn selection(items: Vec<AffectedTest>, unselected: &[&str]) -> turborepo_trace::AffectedTests {
        turborepo_trace::AffectedTests {
            items,
            uncovered_tasks: Vec::new(),
            run_all: false,
            run_whole: Vec::new(),
            unselected: unselected.iter().map(|path| (*path).to_owned()).collect(),
            changed_paths: Vec::new(),
        }
    }

    fn sample() -> turborepo_trace::AffectedTests {
        selection(
            vec![
                selected("apps/web/test/a.test.ts", "web", Some("vitest")),
                selected("packages/math/test/add.test.js", "math", Some("jest")),
                // One file that two frameworks take.
                selected("packages/math/test/mul.test.js", "math", Some("jest")),
                selected("packages/math/test/mul.test.js", "math", Some("node-test")),
            ],
            &[
                "apps/web/test/b.test.ts",
                "apps/web/test/c.test.ts",
                "packages/math-extra/test/x.test.js",
                "packages/math/test/sub.test.js",
            ],
        )
    }

    #[test]
    fn the_document_of_a_task_lists_the_files_of_its_package() {
        let document = task_document(&sample(), "math#test", "packages/math").unwrap();
        assert_eq!(
            document,
            RunnerSelection {
                version: 1,
                run_all: false,
                run_whole: Vec::new(),
                files: vec![
                    "packages/math/test/add.test.js".to_owned(),
                    "packages/math/test/mul.test.js".to_owned(),
                ],
                // Not the file of `packages/math-extra`.
                unselected: vec!["packages/math/test/sub.test.js".to_owned()],
                total: 3,
            }
        );
        // The root package holds every file.
        for root in ["", "."] {
            let document = task_document(&sample(), "//#test", root).unwrap();
            assert_eq!(document.files.len(), 3);
            assert_eq!(document.unselected.len(), 4);
        }
    }

    #[test]
    fn a_change_elsewhere_leaves_the_document_of_a_task() {
        let before = task_document(&sample(), "math#test", "packages/math").unwrap();
        let mut elsewhere = sample();
        elsewhere
            .items
            .retain(|test| !test.path.starts_with("apps/web/"));
        elsewhere.items.insert(
            0,
            selected("apps/web/test/c.test.ts", "web", Some("vitest")),
        );
        elsewhere.unselected = vec![
            "apps/web/test/a.test.ts".to_owned(),
            "apps/web/test/b.test.ts".to_owned(),
            "packages/math-extra/test/x.test.js".to_owned(),
            "packages/math/test/sub.test.js".to_owned(),
        ];
        let after = task_document(&elsewhere, "math#test", "packages/math").unwrap();
        assert_eq!(after, before);
        assert_ne!(
            task_document(&elsewhere, "web#test", "apps/web"),
            task_document(&sample(), "web#test", "apps/web")
        );
    }

    #[test]
    fn a_task_with_nothing_to_leave_out_runs_as_it_is() {
        // Every known test of the package is selected.
        let all = selection(
            vec![selected(
                "packages/math/test/add.test.js",
                "math",
                Some("jest"),
            )],
            &["apps/web/test/b.test.ts"],
        );
        assert_eq!(task_document(&all, "math#test", "packages/math"), None);
        // No test of the package is known.
        assert_eq!(task_document(&all, "docs#test", "apps/docs"), None);
        // Every test is selected.
        let mut run_all = sample();
        run_all.run_all = true;
        assert_eq!(task_document(&run_all, "math#test", "packages/math"), None);
        // The package runs whole: its own directory, one around it, the root.
        for whole in ["packages/math/", "packages/", ""] {
            let mut selection = sample();
            selection.run_whole = vec![whole.to_owned()];
            assert_eq!(
                task_document(&selection, "math#test", "packages/math"),
                None,
                "{whole:?}"
            );
        }
        // The task's tests cannot be mapped to files.
        let mut uncovered = sample();
        uncovered.uncovered_tasks = vec![UncoveredTask {
            task: "math#test".to_owned(),
            package: "math".to_owned(),
            description: String::new(),
        }];
        assert_eq!(
            task_document(&uncovered, "math#test", "packages/math"),
            None
        );
    }

    #[test]
    fn a_directory_that_runs_whole_elsewhere_or_below() {
        let mut selection = sample();
        selection.run_whole = vec![
            "apps/legacy/".to_owned(),
            "packages/math/vendor/".to_owned(),
        ];
        let document = task_document(&selection, "math#test", "packages/math").unwrap();
        assert_eq!(document.run_whole, ["packages/math/vendor/"]);
        // `packages/math-extra` is not below `packages/math`.
        selection.run_whole = vec!["packages/math-extra/".to_owned()];
        let document = task_document(&selection, "math#test", "packages/math").unwrap();
        assert!(document.run_whole.is_empty());
    }

    #[test]
    fn a_task_without_a_selected_test() {
        let none = selection(Vec::new(), &["packages/math/test/add.test.js"]);
        let document = task_document(&none, "math#test", "packages/math").unwrap();
        assert!(document.files.is_empty());
        assert_eq!(document.total, 1);
    }

    #[test]
    fn a_changed_file_that_steers_every_test() {
        let paths = |paths: &[&str]| -> Vec<String> {
            paths.iter().map(|path| (*path).to_owned()).collect()
        };
        for path in [
            "package.json",
            "packages/math/package.json",
            "package-lock.json",
            "pnpm-lock.yaml",
            "yarn.lock",
            "bun.lock",
            "turbo.json",
            "apps/web/turbo.jsonc",
        ] {
            let changed = paths(&["packages/math/src/add.js", path]);
            assert_eq!(steering_change(&changed), Some(path), "{path}");
        }
        let changed = paths(&[
            "packages/math/src/add.js",
            "packages/math/src/package.json.js",
            "docs/turbo.json.md",
            "packages/math/tsconfig.json",
        ]);
        assert_eq!(steering_change(&changed), None);
        assert_eq!(steering_change(&[]), None);
    }

    #[test]
    fn a_document_is_named_by_the_digest_of_its_bytes() {
        let directory = tempfile::tempdir().unwrap();
        let directory = directory.path().join(SELECTIONS_DIR);
        let math = task_document(&sample(), "math#test", "packages/math").unwrap();
        let web = task_document(&sample(), "web#test", "apps/web").unwrap();
        let first = write_document(&directory, &math).unwrap();
        let again = write_document(&directory, &math).unwrap();
        let other = write_document(&directory, &web).unwrap();
        assert_eq!(first, again);
        assert_ne!(first.digest, other.digest);
        assert_eq!(
            Path::new(&first.path),
            directory.join(format!("{}.json", first.digest))
        );
        let text = fs::read_to_string(&first.path).unwrap();
        assert_eq!(
            text,
            "{\"version\":1,\"runAll\":false,\"runWhole\":[],\"files\":[\"packages/math/test/add.\
             test.js\",\"packages/math/test/mul.test.js\"],\"unselected\":[\"packages/math/test/\
             sub.test.js\"],\"total\":3}\n"
        );
        assert_eq!(fs::read_dir(&directory).unwrap().count(), 2);
    }
}
