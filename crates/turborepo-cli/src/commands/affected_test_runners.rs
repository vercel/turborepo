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
//!   directly or through a binary of a workspace package that starts only the
//!   runner,
//! - every word of the command that starts the runner is understood: flags that
//!   cannot change which test files the runner collects or what code it loads,
//! - the configuration in the package loads the plugin, and
//! - the run has no pass-through arguments: they reach the runner.
//!
//! All but the first and the last are answered by `turbo trace`
//! (`turborepo_trace::selection_runs`): by its task model, and by the words
//! of the script.
//!
//! | The selection, for the test files of the task's package | The task |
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
//! a JavaScript package manager, a `turbo.json` ([`steering_change`]). And a
//! task runs every test when a change reaches it in a way the selection
//! cannot speak for ([`left_alone`]): a changed file that nothing in the
//! graph reads, in its package or in the root directory, and a changed file
//! of a package whose task results it takes.
//!
//! # The document of a task
//!
//! A task gets the selection of its own package, not that of the repository
//! ([`SelectionIndex::task_document`]): the test files whose nearest package
//! is the task's. What the plugin drops is a function of the bytes it reads,
//! so the digest of these bytes says what the task runs, and it is the part
//! of the task's hash that a selection adds
//! (`TaskDefinition::test_selection`). A change elsewhere in the repository
//! leaves the document as it is, and the task's hash with it. A test file of
//! another package, or outside the package directory, is one the document
//! does not list, and the plugin runs every file it does not find there.
//!
//! The documents are files of the graph directory (`.turbo/trace`), which is
//! never a change of the repository, named by their digest.
//!
//! # A selection of the user's
//!
//! When `TURBO_TRACE_SELECTION` is set for `turbo` itself, the runners read
//! that document and `turbo run` makes none. What a runner with the plugin
//! runs then depends on the document, so its digest is part of the hash of
//! every script of the run that does not declare the variable in its `env`
//! ([`user_selection`]).

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    env, fs,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

use sha2::{Digest, Sha256};
use turborepo_repository::package_graph::{PackageName, PackageNode};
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
    script: &'a PackageScript<'a>,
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
                script: task,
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
/// `TURBO_TRACE_SELECTION`), as part of the hash of every script of the run:
/// the digest of the document. Whether a script's runner reads the document
/// is not asked: a script can start a runner in ways this does not see, and
/// a result of some of the tests under the hash of all of them is worse
/// than a cache miss. A task that declares the variable in its `env` has
/// its value in its hash already (a repository that names the document by
/// its content needs no more), and is left as it is.
///
/// A relative path is the runner's, which starts in the task's package. A
/// document that cannot be read is one the plugin reads no selection from:
/// every test runs, and the task has the hash of the task that runs every
/// test.
pub(crate) fn user_selection(
    cx: &AffectedTestsContext<'_>,
    path: &str,
    scripts: &[PackageScript<'_>],
    narrowed: &mut HashMap<TaskId<'static>, Narrowed>,
) {
    // One read of a document that every task names by the same path.
    let mut digests: HashMap<std::path::PathBuf, Option<String>> = HashMap::new();
    for task in scripts {
        if declares(&task.definition.env, TEST_SELECTION_ENV_VAR) {
            continue;
        }
        let package = PackageName::from(task.id.package());
        let Some(directory) = cx.package_graph.package_dir(&package) else {
            continue;
        };
        let document = cx.repo_root.resolve(directory).as_std_path().join(path);
        let digest = digests.entry(document).or_insert_with_key(|document| {
            fs::read(document)
                .ok()
                .map(|bytes| format!("{:x}", Sha256::digest(&bytes)))
        });
        let Some(digest) = digest else {
            tracing::debug!(
                "affected tests: {TEST_SELECTION_ENV_VAR} names no readable file for {}",
                task.id
            );
            continue;
        };
        narrowed.insert(
            task.id.clone(),
            Narrowed::Selection(TestSelection {
                digest: digest.clone(),
                path: path.to_owned(),
            }),
        );
    }
}

/// Whether `env`, the `env` of a task, declares the variable `name`: by its
/// name, or by a pattern with `*` that matches it.
fn declares(env: &[String], name: &str) -> bool {
    env.iter().any(|entry| match entry.split_once('*') {
        None => entry == name,
        Some((before, after)) => {
            !entry.starts_with('!')
                && name.len() >= before.len() + after.len()
                && name.starts_with(before)
                && name.ends_with(after)
        }
    })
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

/// File names and extensions of documentation and of settings of git and
/// editors: a change of one, with no reader in the graph, is no reason to
/// run every test.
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

/// Whether a changed file that the graph knows no reader of can still be
/// read by a test run: every file but those of [`NOT_READ_BY_TESTS`]. The
/// configuration of a tool the trace does not model (`babel.config.js`,
/// `.swcrc`, `.npmrc`, `.env`) is such a file.
fn unmodelled(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    !NOT_READ_BY_TESTS
        .iter()
        .any(|known| name == *known || (known.starts_with('.') && name.ends_with(known)))
}

/// The directories of the repository's packages, for the nearest package
/// of a path.
struct PackageDirs {
    /// Directory (relative, `/`-separated) to package name.
    names: BTreeMap<String, PackageName>,
}

impl PackageDirs {
    fn new(cx: &AffectedTestsContext<'_>) -> Self {
        Self {
            names: cx
                .package_graph
                .package_scope_directories()
                .map(|(name, directory)| (directory.to_unix().to_string(), name))
                .filter(|(directory, _)| !directory.is_empty())
                .collect(),
        }
    }

    /// The directory of the nearest package around `path` (empty: the root
    /// package).
    fn nearest<'p>(&self, path: &'p str) -> &'p str {
        let mut directory = path;
        while let Some((parent, _)) = directory.rsplit_once('/') {
            if self.names.contains_key(parent) {
                return parent;
            }
            directory = parent;
        }
        ""
    }

    /// The directories of the packages that `task` takes results of: the
    /// packages its package depends on when it depends on tasks of them
    /// (`^build`), and the packages of the tasks it names (`ui#build`).
    fn upstream(&self, cx: &AffectedTestsContext<'_>, task: &RunnerTask<'_>) -> BTreeSet<&str> {
        let definition = task.script.definition;
        let own = PackageName::from(task.id.package());
        let mut packages: std::collections::HashSet<PackageName> = definition
            .task_dependencies
            .iter()
            .filter_map(|dependency| dependency.as_inner().package())
            .map(PackageName::from)
            .collect();
        if !definition.topological_dependencies.is_empty() {
            packages.extend(
                cx.package_graph
                    .dependencies(&PackageNode::Workspace(own.clone()))
                    .into_iter()
                    .filter_map(|node| match node {
                        PackageNode::Workspace(name) => Some(name.clone()),
                        PackageNode::Root => None,
                    }),
            );
        }
        packages.remove(&own);
        self.names
            .iter()
            .filter(|(_, name)| packages.contains(name))
            .map(|(directory, _)| directory.as_str())
            .collect()
    }
}

/// Why `task` runs every test although the selection is made, if it does:
/// a change the selection cannot speak for.
///
/// - A changed file that nothing in the graph reads, where a tool can read it
///   without an import ([`unmodelled`]): a file directly in the task's package
///   directory or in the root directory (`babel.config.js`, `.swcrc`, `.env`),
///   and a file anywhere in the package that is no source file of the graph (a
///   data file). A source file further down that no test loads is not one: a
///   page, a script.
/// - A changed file of a package whose task results the task takes (a
///   `dependsOn` of `^build`): a test can load what that task builds, and the
///   graph follows source files, not build outputs.
fn left_alone(
    cx: &AffectedTestsContext<'_>,
    selection: &turborepo_trace::AffectedTests,
    packages: &PackageDirs,
    task: &RunnerTask<'_>,
) -> Option<String> {
    // Directly in the root directory, or directly in the task's package.
    let at_the_top = |path: &str| match path.rsplit_once('/') {
        None => true,
        Some((directory, _)) => directory == task.dir,
    };
    let unread = selection
        .unmatched_changes
        .iter()
        .filter(|path| at_the_top(path) || packages.nearest(path) == task.dir)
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
    let upstream = packages.upstream(cx, task);
    if upstream.is_empty() {
        return None;
    }
    selection
        .changed_paths
        .iter()
        .map(|path| packages.nearest(path))
        .find(|directory| upstream.contains(directory))
        .map(|directory| format!("it depends on a task of {directory}, which has changes"))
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
    let packages = PackageDirs::new(cx);
    let index = SelectionIndex::new(selection, &packages);
    // The tasks without a selected test file, each with the number of test
    // files its document lists, and the tasks that run every test for a
    // change: said together when they are many.
    let mut none_selected: Vec<(&TaskId<'static>, usize)> = Vec::new();
    let mut every_test: Vec<(&TaskId<'static>, String)> = Vec::new();
    for task in tasks {
        let Some(document) = index.task_document(&task.id.to_string(), &task.dir) else {
            tracing::debug!(
                "affected tests: no test file of {} can be left out; it runs as it is",
                task.id
            );
            continue;
        };
        if let Some(why) = left_alone(cx, selection, &packages, task) {
            every_test.push((task.id, why));
            continue;
        }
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
    if every_test.len() > MANY_TASKS {
        note(format!(
            "affected tests: {} tasks run every test: {}",
            every_test.len(),
            every_test[0].1
        ));
    } else {
        for (id, why) in every_test {
            note(format!("affected tests: {id} runs every test: {why}"));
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

/// The test files of a selection by the directory of their nearest package:
/// each task takes its own, without a pass over every file.
struct SelectionIndex<'s> {
    selection: &'s turborepo_trace::AffectedTests,
    /// Selected and not selected test files, sorted, by package directory.
    files: HashMap<&'s str, (Vec<&'s str>, Vec<&'s str>)>,
}

impl<'s> SelectionIndex<'s> {
    fn new(selection: &'s turborepo_trace::AffectedTests, packages: &PackageDirs) -> Self {
        let mut files: HashMap<&str, (Vec<&str>, Vec<&str>)> = HashMap::new();
        for test in &selection.items {
            let path = test.path.as_str();
            let selected = &mut files.entry(packages.nearest(path)).or_default().0;
            // One item per framework that takes a file, sorted by path: the
            // document lists a file once.
            if selected.last() != Some(&path) {
                selected.push(path);
            }
        }
        for path in &selection.unselected {
            files
                .entry(packages.nearest(path))
                .or_default()
                .1
                .push(path);
        }
        Self { selection, files }
    }

    /// The selection as the runner of the task `id`, whose package is in
    /// `dir`, reads it: the test files whose nearest package is that
    /// package. The test files of a package inside it, or of every package
    /// for the root, are not listed: the task's runner may collect them
    /// too, with a configuration of its own, and the selection speaks for
    /// them as tests of their own package only. A file the document does
    /// not list always runs.
    ///
    /// `None` when the task runs as it is: every test is selected, the
    /// package is below a directory whose tests all run, the task is one
    /// whose tests cannot be mapped to files, or no test file of the package
    /// is left out.
    fn task_document(&self, id: &str, dir: &str) -> Option<RunnerSelection> {
        let selection = self.selection;
        if selection.run_all || selection.uncovered_tasks.iter().any(|task| task.task == id) {
            return None;
        }
        let dir = if dir == "." { "" } else { dir };
        let prefix = if dir.is_empty() {
            String::new()
        } else {
            format!("{dir}/")
        };
        // A directory that runs whole and holds the package (the empty one
        // holds every package), or is in it.
        if selection
            .run_whole
            .iter()
            .any(|whole| prefix.starts_with(whole.as_str()) || whole.starts_with(prefix.as_str()))
        {
            return None;
        }
        let (files, unselected) = self.files.get(dir)?;
        if unselected.is_empty() {
            return None;
        }
        let owned = |paths: &[&str]| paths.iter().map(|path| (*path).to_owned()).collect();
        Some(RunnerSelection {
            version: 1,
            run_all: false,
            run_whole: Vec::new(),
            total: files.len() + unselected.len(),
            files: owned(files),
            unselected: owned(unselected),
        })
    }
}

/// Writes `document` into `directory`, named by the digest of its bytes.
fn write_document(directory: &Path, document: &RunnerSelection) -> std::io::Result<TestSelection> {
    let mut bytes = serde_json::to_vec(document).map_err(std::io::Error::other)?;
    bytes.push(b'\n');
    let digest = format!("{:x}", Sha256::digest(&bytes));
    let path = directory.join(format!("{digest}.json"));
    // A document of this name holds these bytes: runs of the same selection
    // share it.
    // (Its length is looked at, not its bytes: the name is their digest.)
    let existing = fs::metadata(&path)
        .ok()
        .filter(|existing| existing.len() == bytes.len() as u64);
    if let Some(existing) = existing {
        // Read again by this run: kept (see `remove_old_documents`). A
        // document touched in the last hours is not touched again.
        let fresh = existing
            .modified()
            .ok()
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|age| age < KEPT_FOR / 4);
        if !fresh {
            let _ = fs::File::options()
                .append(true)
                .open(&path)
                .and_then(|file| file.set_modified(SystemTime::now()));
        }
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
            unmatched_changes: Vec::new(),
            unread_changes: Vec::new(),
        }
    }

    /// The packages of the samples: `packages/math-inner` is not one, and
    /// `packages/math/inner` is a package inside `packages/math`.
    fn package_dirs() -> PackageDirs {
        PackageDirs {
            names: [
                ("apps/web", "web"),
                ("apps/docs", "docs"),
                ("packages/math", "math"),
                ("packages/math/inner", "inner"),
                ("packages/math-extra", "math-extra"),
            ]
            .into_iter()
            .map(|(directory, name)| (directory.to_owned(), PackageName::from(name)))
            .collect(),
        }
    }

    fn task_document(
        selection: &turborepo_trace::AffectedTests,
        id: &str,
        dir: &str,
    ) -> Option<RunnerSelection> {
        SelectionIndex::new(selection, &package_dirs()).task_document(id, dir)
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
    }

    #[test]
    fn the_test_files_of_other_packages_are_not_listed() {
        // The root package has no test file of its own: its runner may
        // collect those of the packages, and none is dropped.
        for root in ["", "."] {
            assert_eq!(task_document(&sample(), "//#test", root), None);
        }
        let mut nested = sample();
        nested.unselected.extend([
            "packages/math/inner/test/in.test.js".to_owned(),
            "scripts/check.test.js".to_owned(),
        ]);
        nested.unselected.sort();
        // A package inside a package keeps its files.
        let outer = task_document(&nested, "math#test", "packages/math").unwrap();
        assert_eq!(outer.unselected, ["packages/math/test/sub.test.js"]);
        let inner = task_document(&nested, "inner#test", "packages/math/inner").unwrap();
        assert_eq!(inner.unselected, ["packages/math/inner/test/in.test.js"]);
        // The root's own test file.
        let root = task_document(&nested, "//#test", "").unwrap();
        assert_eq!(root.unselected, ["scripts/check.test.js"]);
        assert_eq!(root.total, 1);
    }

    #[test]
    fn the_nearest_package_of_a_path() {
        let packages = package_dirs();
        for (path, directory) in [
            ("packages/math/test/add.test.js", "packages/math"),
            ("packages/math/inner/test/in.test.js", "packages/math/inner"),
            ("packages/math-extra/x.js", "packages/math-extra"),
            ("packages/other/x.js", ""),
            ("README.md", ""),
            ("packages/math", ""),
        ] {
            assert_eq!(packages.nearest(path), directory, "{path}");
        }
    }

    #[test]
    fn a_changed_file_without_a_reader() {
        for path in [
            "packages/math/babel.config.js",
            "packages/math/.babelrc",
            ".npmrc",
            "packages/math/.env.test",
            "packages/math/data/rates.csv",
            ".swcrc",
        ] {
            assert!(unmodelled(path), "{path}");
        }
        for path in [
            "README.md",
            "packages/math/README.md",
            "docs/guide.mdx",
            "LICENSE",
            "packages/math/notes.txt",
            ".gitignore",
            "packages/math/.gitignore",
            "CODEOWNERS",
        ] {
            assert!(!unmodelled(path), "{path}");
        }
    }

    #[test]
    fn a_variable_a_task_declares() {
        let env = |entries: &[&str]| -> Vec<String> {
            entries.iter().map(|entry| (*entry).to_owned()).collect()
        };
        let name = "TURBO_TRACE_SELECTION";
        assert!(declares(&env(&["CI", "TURBO_TRACE_SELECTION"]), name));
        assert!(declares(&env(&["TURBO_TRACE_*"]), name));
        assert!(declares(&env(&["*_SELECTION"]), name));
        assert!(!declares(&env(&[]), name));
        assert!(!declares(
            &env(&["TURBO_TRACE_SELECTION_FILE", "NODE_*"]),
            name
        ));
        assert!(!declares(&env(&["!TURBO_TRACE_*"]), name));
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
        // A directory in the package that runs whole: the package does.
        assert_eq!(
            task_document(&selection, "math#test", "packages/math"),
            None
        );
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
