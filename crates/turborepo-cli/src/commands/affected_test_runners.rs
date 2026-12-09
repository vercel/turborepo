//! The test files of a jest or vitest task that a change can affect.
//!
//! A script of a package is the package's: `turbo run` does not change its
//! command, and it always runs. A test runner can apply a selection itself,
//! with the plugin of `@turbo/trace` for it (`withTurboTrace` for jest,
//! `turboTrace()` for vitest). The plugin reads the document named by
//! `TURBO_TRACE_SELECTION` and drops the test files the document lists as
//! not selected; every other file runs. So the opt-in is the plugin: a task
//! is handed a document when
//!
//! - a package of the repository declares `@turbo/trace`,
//! - the configuration that jest or vitest finds in the task's package loads
//!   the plugin, and
//! - the script starts that runner in its own package.
//!
//! The last two are answered by `turbo trace`
//! (`turborepo_trace::selection_runs`), by its task model. Neither is what
//! keeps a narrowed run sound.
//!
//! # The run a document is made for
//!
//! `turbo trace` selects the tests of a package for one run of its runner:
//! the runner, started in the package's directory, with the configuration
//! it finds there, and nothing else. A script can start another run: with
//! another configuration, a setup file on the command line, a module
//! preloaded through `NODE_OPTIONS`, through a binary that adds any of
//! these, with arguments after `--`. The words of a command do not say
//! which run it is, so they are not read here. The document says which run
//! it was made for ([`Assumptions`]), and the plugin, in the runner, on the
//! configuration the runner resolved, drops a test file only when the run
//! is that one. For any other run it keeps every file and says why.
//!
//! | The selection, for the test files of the task's package | The task |
//! |---|---|
//! | Lists some test files as not selected | Runs with a document of its own test files ([`Narrowed::Selection`]): the runner drops those files, also when that is every file the document lists |
//! | Lists no file as not selected, covers the package by a directory that runs whole for its runner, or selects every test | Runs as it is |
//!
//! A task is never left out: what a script does besides running the test
//! files the selection knows (a `pretest` script, a binary that checks
//! something first, test files of another configuration or outside the
//! package) is not for the selection to say.
//!
//! A task runs every test when a change reaches it in a way the selection
//! does not follow yet ([`super::affected_test_gaps`]).
//!
//! # The document of a task
//!
//! A task gets the selection of its own package, not that of the repository
//! ([`SelectionIndex::task_document`]): the test files whose nearest package
//! is the task's. What the plugin drops is a function of the bytes it reads
//! and of the run, so the digest of these bytes is the part of the task's
//! hash that a selection adds (`TaskDefinition::test_selection`). A run in
//! which the plugin keeps every file, under the hash of the document, ran
//! more than the document asks for: its result holds for every run of that
//! hash. A change elsewhere in the repository leaves the document as it is,
//! and the task's hash with it. A test file of another package, or outside
//! the package directory, is one the document does not list, and the plugin
//! runs every file it does not find there.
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
    collections::{BTreeMap, HashMap},
    env, fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use serde::Serialize;
use sha2::{Digest, Sha256};
use turborepo_repository::package_graph::PackageName;
use turborepo_run::affected_tests::{AffectedTestsContext, Narrowed, PackageScript};
use turborepo_task_id::TaskId;
use turborepo_trace::{Changes, Repo, RunnerRun, Script};
use turborepo_types::{TEST_SELECTION_ENV_VAR, TestSelection};

use super::affected_test_gaps;

/// The package of the runner plugins.
const PLUGIN_PACKAGE: &str = "@turbo/trace";

/// Where the documents are, below the repository root: in the graph
/// directory of `turbo trace`.
const SELECTIONS_DIR: &str = ".turbo/trace/selections";

/// More tasks than this without a selected test file are said in one line.
const MANY_TASKS: usize = 10;

/// A document nothing wrote or read for this long is removed.
const KEPT_FOR: Duration = Duration::from_secs(24 * 60 * 60);

/// The version of the document of a task: the `--for-runners` document of
/// `turbo trace affected` (version 2) with the run it was made for.
const DOCUMENT_VERSION: u32 = 3;

/// A task whose script starts a test runner that loads the plugin.
pub(crate) struct RunnerTask<'a> {
    pub(crate) id: &'a TaskId<'static>,
    /// The runs of the script that the selection speaks for: one for each
    /// framework of `turbo trace` (`jest`, `vitest`) whose tests it runs.
    pub(crate) runs: Vec<RunnerRun>,
    /// The files that define how the script runs what it starts
    /// (`turborepo_trace::ScriptRuns::definition`).
    pub(crate) definition: Vec<std::path::PathBuf>,
    /// The directory of the task's package, relative to the repository root
    /// and `/`-separated (empty: the root).
    pub(crate) dir: String,
    pub(crate) script: &'a PackageScript<'a>,
}

/// What a document says of the run it was made for, for one runner. The
/// plugin of that runner compares it with the run it is in.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Assumptions {
    /// The directory the runner starts in: that of the task's package,
    /// relative to the repository root (empty: the root).
    cwd: String,
    /// The configuration file the runner reads, relative to the repository
    /// root.
    config: String,
    /// The files of the repository that the script's command preloads into
    /// the runner (`node --require`) and that the selection takes as inputs
    /// of every test.
    preloads: Vec<String>,
    /// The files of the repository that the selection read from the
    /// configuration and the command (`turborepo_trace::RunReading`): the
    /// plugin drops nothing when the configuration the runner resolved
    /// names a file that is not here.
    inputs: Vec<String>,
    /// The same for the directories the selection takes as directories.
    directories: Vec<String>,
    /// The conditions the selection resolves `exports` and `imports` of
    /// packages with, or that it follows every condition branch of the
    /// packages of the workspace.
    conditions: Conditions,
    /// Every condition that a manifest of the workspace's packages names in
    /// `exports` or `imports` (`turborepo_trace::repository_conditions`):
    /// the plugin drops nothing when its run resolves with one of them and
    /// the selection does not, or the other way round.
    condition_names: Vec<String>,
    /// The manifest fields by which the selection enters a package of the
    /// workspace without `exports` (`turborepo_trace::FOLLOWED_MAIN_FIELDS`):
    /// the plugin drops nothing when its run resolves packages by a field
    /// that is not here.
    main_fields: Vec<String>,
    /// The changed files of the task's own package (below `cwd`), deleted
    /// and new ones too, relative to the repository root and sorted. The
    /// plugin accepts a directory of the package that only the options of
    /// a transformer name when none of these is at or below it, and none
    /// holds it: what the transformer reads there is then what it read at
    /// the base.
    ///
    /// A submodule of the package is always listed, by its own path: git
    /// lists the changed files of this repository, and what a submodule
    /// holds can differ (another commit, a file that is not committed)
    /// without one. Left out when nothing says what changed in the
    /// package: it is inside a submodule, or the submodules cannot be
    /// listed. The plugin then accepts no directory.
    #[serde(skip_serializing_if = "Option::is_none")]
    changed: Option<Vec<String>>,
}

/// What a document says of the conditions of `exports` and `imports`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum Conditions {
    /// `"all"`: the selection follows the file behind every condition
    /// branch of a package of the workspace
    /// (`turborepo_trace::FOLLOWS_EVERY_CONDITION_BRANCH`). The plugin
    /// compares no conditions.
    All,
    /// The conditions the selection resolves with: the plugin drops
    /// nothing when its run resolves with another one that a manifest of
    /// the workspace names.
    #[serde(untagged)]
    These(Vec<String>),
}

/// The selection of one task, as the plugins of its runners read it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TaskDocument {
    version: u32,
    run_all: bool,
    /// For each runner of the task that may drop test files: the
    /// directories below which it runs every test all the same (none). A
    /// runner without an entry runs every test.
    run_whole: BTreeMap<String, Vec<String>>,
    /// The selected test files, relative to the repository root.
    files: Vec<String>,
    /// The known test files that are not selected.
    unselected: Vec<String>,
    total: usize,
    /// For each runner of `run_whole`: the run the selection was made for.
    assumptions: BTreeMap<String, Assumptions>,
}

/// The tasks of `scripts` whose runner applies a selection: see the module
/// docs. Empty, with nothing read, when no package declares the plugins,
/// and with no configuration read when `changes` are read and hold no
/// change: there is no selection to hand a task then.
pub(crate) fn runner_tasks<'a>(
    cx: &AffectedTestsContext<'_>,
    repo: &Repo<'_>,
    changes: &Changes,
    scripts: &'a [PackageScript<'a>],
) -> Vec<RunnerTask<'a>> {
    if scripts.is_empty() {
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
    let runs = turborepo_rayon_compat::block_in_place(|| {
        turborepo_trace::selection_runs(repo, changes, &asked)
    });
    let mut tasks: Vec<RunnerTask<'a>> = located
        .iter()
        .zip(runs)
        .filter_map(|((task, dir), runs)| {
            let runs = runs?;
            Some(RunnerTask {
                id: task.id,
                runs: runs.runs,
                definition: runs.definition,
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

/// The directories of the repository's packages, for the nearest package
/// of a path.
pub(crate) struct PackageDirs {
    /// Directory (relative, `/`-separated) to package name.
    pub(crate) names: BTreeMap<String, PackageName>,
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
    pub(crate) fn nearest<'p>(&self, path: &'p str) -> &'p str {
        let mut directory = path;
        while let Some((parent, _)) = directory.rsplit_once('/') {
            if self.names.contains_key(parent) {
                return parent;
            }
            directory = parent;
        }
        ""
    }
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
    let directory = match selections_directory(cx.repo_root.as_std_path()) {
        Ok(directory) => directory,
        Err(error) => {
            note(format!(
                "affected tests: no selection is written below {SELECTIONS_DIR} ({error}); every \
                 test of the tasks runs"
            ));
            return;
        }
    };
    remove_old_documents(&directory);
    let packages = PackageDirs::new(cx);
    // The submodules: listed once, when a task can get a document.
    let submodules = if selection.run_all {
        None
    } else {
        turborepo_trace::submodule_paths(cx.repo_root.as_std_path())
            .inspect_err(|error| {
                tracing::debug!("affected tests: the submodules cannot be listed: {error}");
            })
            .ok()
    };
    let index = SelectionIndex::new(selection, &packages, submodules);
    // The tasks without a selected test file, each with the number of test
    // files its document lists, and the tasks that run every test for a
    // change: said together when they are many.
    let mut none_selected: Vec<(&TaskId<'static>, usize)> = Vec::new();
    let mut every_test: Vec<(&TaskId<'static>, String)> = Vec::new();
    let mut planned: Vec<(&RunnerTask<'_>, TaskDocument)> = Vec::new();
    for task in tasks {
        let Some(document) = index.task_document(task) else {
            tracing::debug!(
                "affected tests: no test file of {} can be left out; it runs as it is",
                task.id
            );
            continue;
        };
        if let Some(why) = affected_test_gaps::trace_gaps(cx, selection, &packages, task) {
            every_test.push((task.id, why));
            continue;
        }
        planned.push((task, document));
    }
    // The changed files that count for no test by an assumption of the
    // guards: said once, so that the assumption is seen where it decides.
    if let [first, rest @ ..] = affected_test_gaps::counted_for_no_test(selection).as_slice() {
        let more = if rest.is_empty() {
            String::new()
        } else {
            format!(" and {} more", rest.len())
        };
        note(format!(
            "affected tests: {first}{more} changed and nothing reads it: taken as read by no test \
             (assumed: no test reads the files of linters, formatters and other tools outside a \
             test run or starts such a tool, and no test tool finds the other files at the root \
             by name)"
        ));
    }
    read_runs(cx.repo_root.as_std_path(), &packages, &mut planned);
    for (task, document) in &planned {
        match write_document(&directory, document) {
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

/// Fills in what the selection read of each run of the documents
/// (`turborepo_trace::run_reading`): the configuration of each task's
/// package is read here, for the tasks that get a document only, on several
/// threads.
fn read_runs(root: &Path, packages: &PackageDirs, planned: &mut [(&RunnerTask<'_>, TaskDocument)]) {
    use rayon::prelude::*;
    if planned.is_empty() {
        return;
    }
    // The manifests of the workspace's packages, read once for the run.
    let members: Vec<String> = packages.names.keys().cloned().collect();
    // The selection follows every condition branch of the workspace's
    // packages: there is nothing to compare, and no manifest is read.
    let (conditions, condition_names) = if turborepo_trace::FOLLOWS_EVERY_CONDITION_BRANCH {
        (Conditions::All, Vec::new())
    } else {
        let (read, named) = turborepo_rayon_compat::block_in_place(|| {
            turborepo_trace::repository_conditions(root, &members)
        });
        (Conditions::These(read), named)
    };
    let asked: Vec<(&RunnerTask<'_>, &RunnerRun)> = planned
        .iter()
        .flat_map(|(task, document)| {
            task.runs
                .iter()
                .filter(|run| document.assumptions.contains_key(&run.framework))
                .map(|run| (*task, run))
        })
        .collect();
    let mut readings = turborepo_rayon_compat::block_in_place(|| {
        asked
            .par_iter()
            .map(|(task, run)| {
                let dir = if task.dir == "." {
                    ""
                } else {
                    task.dir.as_str()
                };
                turborepo_trace::run_reading(root, dir, run, task.script.script, &task.definition)
            })
            .collect::<Vec<_>>()
    })
    .into_iter();
    for (task, document) in planned {
        for run in &task.runs {
            let Some(assumptions) = document.assumptions.get_mut(&run.framework) else {
                continue;
            };
            let Some(reading) = readings.next() else {
                return;
            };
            assumptions.preloads = reading.preloads;
            assumptions.inputs = reading.inputs;
            assumptions.directories = reading.directories;
            assumptions.conditions.clone_from(&conditions);
            assumptions.condition_names.clone_from(&condition_names);
        }
    }
}

/// The test files of a selection by the directory of their nearest package:
/// each task takes its own, without a pass over every file.
struct SelectionIndex<'s> {
    selection: &'s turborepo_trace::AffectedTests,
    /// Selected and not selected test files, sorted, by package directory.
    files: HashMap<&'s str, (Vec<&'s str>, Vec<&'s str>)>,
    /// The paths of the submodules of the repository
    /// (`turborepo_trace::submodule_paths`): `None` when they cannot be
    /// listed.
    submodules: Option<Vec<String>>,
}

impl<'s> SelectionIndex<'s> {
    fn new(
        selection: &'s turborepo_trace::AffectedTests,
        packages: &PackageDirs,
        submodules: Option<Vec<String>>,
    ) -> Self {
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
        Self {
            selection,
            files,
            submodules,
        }
    }

    /// The changed paths of the package in `dir` (`prefix`: the directory
    /// with a `/`, empty for the root), for the document of a task
    /// ([`Assumptions::changed`]): the changed files below it, and each
    /// submodule below it. `None` when the package is inside a submodule,
    /// or the submodules are not known.
    fn changed(&self, dir: &str, prefix: &str) -> Option<Vec<String>> {
        let submodules = self.submodules.as_ref()?;
        let holds = |submodule: &String| {
            dir == submodule
                || prefix
                    .strip_prefix(submodule.as_str())
                    .is_some_and(|rest| rest.starts_with('/'))
        };
        if submodules.iter().any(holds) {
            return None;
        }
        let mut changed: Vec<String> = self
            .selection
            .changed_paths
            .iter()
            .chain(submodules)
            .filter(|path| path.starts_with(prefix))
            .cloned()
            .collect();
        changed.sort();
        changed.dedup();
        Some(changed)
    }

    /// The selection as the runners of `task` read it: the test files
    /// whose nearest package is the task's, and the run of each runner that
    /// the selection was made for. The test files of a package inside it, or
    /// of every package for the root, are not listed: the task's runner may
    /// collect them too, with a configuration of its own, and the selection
    /// speaks for them as tests of their own package only. A file the
    /// document does not list always runs.
    ///
    /// `None` when the task runs as it is: every test is selected, the
    /// package is below a directory whose tests all run for each of the
    /// task's runners (a task there starts the runner in a way that cannot
    /// be mapped to files), or no test file of the package is left out.
    fn task_document(&self, task: &RunnerTask<'_>) -> Option<TaskDocument> {
        let selection = self.selection;
        if selection.run_all {
            return None;
        }
        let dir = if task.dir == "." {
            ""
        } else {
            task.dir.as_str()
        };
        let prefix = if dir.is_empty() {
            String::new()
        } else {
            format!("{dir}/")
        };
        // A directory that runs whole and holds the package (the empty one
        // holds every package), or is in it. A runner the selection has no
        // list for runs whole.
        let whole = |framework: &str| {
            selection.run_whole.get(framework).is_none_or(|whole| {
                whole.iter().any(|whole| {
                    prefix.starts_with(whole.as_str()) || whole.starts_with(prefix.as_str())
                })
            })
        };
        let runs: Vec<&RunnerRun> = task
            .runs
            .iter()
            .filter(|run| !whole(&run.framework))
            .collect();
        if runs.is_empty() {
            return None;
        }
        let (files, unselected) = self.files.get(dir)?;
        if unselected.is_empty() {
            return None;
        }
        let owned = |paths: &[&str]| paths.iter().map(|path| (*path).to_owned()).collect();
        let changed = self.changed(dir, &prefix);
        Some(TaskDocument {
            version: DOCUMENT_VERSION,
            run_all: false,
            run_whole: runs
                .iter()
                .map(|run| (run.framework.clone(), Vec::new()))
                .collect(),
            total: files.len() + unselected.len(),
            files: owned(files),
            unselected: owned(unselected),
            assumptions: runs
                .iter()
                .map(|run| {
                    (
                        run.framework.clone(),
                        Assumptions {
                            cwd: dir.to_owned(),
                            config: run.config.clone(),
                            // Read for the tasks that get a document
                            // ([`read_runs`]).
                            preloads: Vec::new(),
                            inputs: Vec::new(),
                            directories: Vec::new(),
                            conditions: Conditions::These(Vec::new()),
                            condition_names: Vec::new(),
                            main_fields: turborepo_trace::FOLLOWED_MAIN_FIELDS
                                .iter()
                                .map(|field| (*field).to_owned())
                                .collect(),
                            changed: changed.clone(),
                        },
                    )
                })
                .collect(),
        })
    }
}

/// The directory of the documents, when it and the directories above it
/// below the repository root are directories or missing. A checkout can hold
/// a link in the place of any of them, and documents are written and removed
/// in this directory: none is, through a link.
fn selections_directory(repo_root: &Path) -> std::io::Result<PathBuf> {
    let mut directory = repo_root.to_path_buf();
    for part in SELECTIONS_DIR.split('/') {
        directory.push(part);
        match fs::symlink_metadata(&directory) {
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => {
                return Err(std::io::Error::other(format!(
                    "{} is not a directory",
                    directory.display()
                )));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(directory)
}

/// Whether `name` is the name of a document, or of one that is being
/// written.
fn is_document_name(name: &str) -> bool {
    let Some((digest, rest)) = name.split_once('.') else {
        return false;
    };
    digest.len() == 64
        && digest.bytes().all(|byte| byte.is_ascii_hexdigit())
        && (rest == "json" || rest.ends_with(".tmp"))
}

/// The file at `path`, when it is a file of its own (no link) that holds
/// `bytes`.
fn document_holding(path: &Path, bytes: &[u8]) -> Option<fs::File> {
    let metadata = fs::symlink_metadata(path).ok()?;
    if !metadata.is_file() || metadata.len() != bytes.len() as u64 {
        return None;
    }
    let mut file = fs::File::options()
        .read(true)
        .append(true)
        .open(path)
        .ok()?;
    let mut held = Vec::with_capacity(bytes.len());
    (&mut file)
        .take(bytes.len() as u64 + 1)
        .read_to_end(&mut held)
        .ok()?;
    (held == bytes).then_some(file)
}

/// Writes `document` into `directory`, named by the digest of its bytes.
fn write_document(directory: &Path, document: &TaskDocument) -> std::io::Result<TestSelection> {
    static WRITTEN: AtomicU64 = AtomicU64::new(0);
    let mut bytes = serde_json::to_vec(document).map_err(std::io::Error::other)?;
    bytes.push(b'\n');
    let digest = format!("{:x}", Sha256::digest(&bytes));
    let path = directory.join(format!("{digest}.json"));
    // A document of this name that holds these bytes is shared by the runs of
    // the same selection. Its bytes are compared: the directory is in the
    // checkout, and a file of this name and length can hold anything.
    if let Some(existing) = document_holding(&path, &bytes) {
        // Read again by this run: kept (see `remove_old_documents`). A
        // document touched in the last hours is not touched again.
        let fresh = existing
            .metadata()
            .and_then(|metadata| metadata.modified())
            .ok()
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|age| age < KEPT_FOR / 4);
        if !fresh {
            let _ = existing.set_modified(SystemTime::now());
        }
    } else {
        fs::create_dir_all(directory)?;
        // Whole or not at all: a runner never reads half a document. The
        // partial file is a new one: a file or a link that is there already
        // is not written to.
        let partial: PathBuf = directory.join(format!(
            "{digest}.{}.{}.{}.tmp",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |since| since.subsec_nanos()),
            WRITTEN.fetch_add(1, Ordering::Relaxed)
        ));
        let mut file = fs::File::options()
            .write(true)
            .create_new(true)
            .open(&partial)?;
        let written = file
            .write_all(&bytes)
            .and_then(|()| fs::rename(&partial, &path));
        if let Err(error) = written {
            let _ = fs::remove_file(&partial);
            return Err(error);
        }
    }
    Ok(TestSelection {
        digest,
        path: path.to_string_lossy().into_owned(),
    })
}

/// Removes the documents of `directory` that no run touched for a day:
/// files with the name of a document, and nothing else.
fn remove_old_documents(directory: &Path) {
    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        if !entry.file_name().to_str().is_some_and(is_document_name) {
            continue;
        }
        // (The metadata of an entry is that of a link, not of what it names.)
        let old = entry
            .metadata()
            .ok()
            .filter(fs::Metadata::is_file)
            .and_then(|metadata| metadata.modified().ok())
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|age| age > KEPT_FOR);
        if old {
            let _ = fs::remove_file(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use turborepo_trace::{AffectedTest, Reason};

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
            run_whole: ["jest", "vitest", "node-test"]
                .into_iter()
                .map(|runner| (runner.to_owned(), Vec::new()))
                .collect(),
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

    /// The document of the task `id` in `dir`, whose script starts
    /// `framework` with the configuration file of its package.
    fn document_of(
        selection: &turborepo_trace::AffectedTests,
        id: &str,
        dir: &str,
        frameworks: &[&str],
    ) -> Option<TaskDocument> {
        document_with(selection, id, dir, frameworks, Some(Vec::new()))
    }

    /// The same in a repository with the submodules `submodules` (`None`:
    /// they cannot be listed).
    fn document_with(
        selection: &turborepo_trace::AffectedTests,
        id: &str,
        dir: &str,
        frameworks: &[&str],
        submodules: Option<Vec<String>>,
    ) -> Option<TaskDocument> {
        let id = TaskId::try_from(id).unwrap().into_owned();
        let definition = turborepo_types::TaskDefinition::default();
        let script = PackageScript {
            id: &id,
            script: "test",
            definition: &definition,
        };
        let task = RunnerTask {
            id: &id,
            definition: Vec::new(),
            runs: frameworks
                .iter()
                .map(|framework| RunnerRun {
                    framework: (*framework).to_owned(),
                    config: format!("{dir}/{framework}.config.js"),
                })
                .collect(),
            dir: dir.to_owned(),
            script: &script,
        };
        SelectionIndex::new(selection, &package_dirs(), submodules).task_document(&task)
    }

    fn task_document(
        selection: &turborepo_trace::AffectedTests,
        id: &str,
        dir: &str,
    ) -> Option<TaskDocument> {
        document_of(selection, id, dir, &["jest"])
    }

    fn jest_run(dir: &str) -> (BTreeMap<String, Vec<String>>, BTreeMap<String, Assumptions>) {
        (
            [("jest".to_owned(), Vec::new())].into(),
            [(
                "jest".to_owned(),
                Assumptions {
                    cwd: dir.to_owned(),
                    config: format!("{dir}/jest.config.js"),
                    preloads: Vec::new(),
                    inputs: Vec::new(),
                    directories: Vec::new(),
                    conditions: Conditions::These(Vec::new()),
                    condition_names: Vec::new(),
                    main_fields: ["browser", "module", "jsnext:main", "jsnext", "main"]
                        .map(str::to_owned)
                        .to_vec(),
                    changed: Some(Vec::new()),
                },
            )]
            .into(),
        )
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
        let (run_whole, assumptions) = jest_run("packages/math");
        assert_eq!(
            document,
            TaskDocument {
                version: 3,
                run_all: false,
                run_whole,
                assumptions,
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
        // The package runs whole for its runner: its own directory, one
        // around it, the root.
        for whole in ["packages/math/", "packages/", ""] {
            let mut selection = sample();
            selection
                .run_whole
                .insert("jest".to_owned(), vec![whole.to_owned()]);
            assert_eq!(
                task_document(&selection, "math#test", "packages/math"),
                None,
                "{whole:?}"
            );
        }
        // A runner the selection has no list for.
        let mut unlisted = sample();
        unlisted.run_whole.remove("jest");
        assert_eq!(task_document(&unlisted, "math#test", "packages/math"), None);
    }

    /// A directory that runs whole for another runner (a Playwright script
    /// next to the jest script, a `node --test` script the selection cannot
    /// map) leaves the runs of jest and vitest to their plugins.
    #[test]
    fn a_directory_that_runs_whole_for_another_runner_is_narrowed() {
        for whole in ["packages/math/", ""] {
            let mut selection = sample();
            for runner in ["playwright", "node-test"] {
                selection
                    .run_whole
                    .insert(runner.to_owned(), vec![whole.to_owned()]);
            }
            let document = task_document(&selection, "math#test", "packages/math").unwrap();
            assert_eq!(document.unselected, ["packages/math/test/sub.test.js"]);
        }
    }

    /// A script that starts two runners: each has its entry, and the one
    /// whose directory runs whole has none, so its plugin keeps every file.
    #[test]
    fn a_task_of_two_runners_has_an_entry_for_each_that_may_be_narrowed() {
        let both =
            document_of(&sample(), "math#test", "packages/math", &["jest", "vitest"]).unwrap();
        assert_eq!(
            both.run_whole.keys().collect::<Vec<_>>(),
            ["jest", "vitest"]
        );
        assert_eq!(
            both.assumptions.keys().collect::<Vec<_>>(),
            ["jest", "vitest"]
        );
        let mut selection = sample();
        selection
            .run_whole
            .insert("vitest".to_owned(), vec!["packages/math/".to_owned()]);
        let one = document_of(
            &selection,
            "math#test",
            "packages/math",
            &["jest", "vitest"],
        )
        .unwrap();
        assert_eq!(one.run_whole.keys().collect::<Vec<_>>(), ["jest"]);
        assert_eq!(one.assumptions.keys().collect::<Vec<_>>(), ["jest"]);
    }

    #[test]
    fn a_directory_that_runs_whole_elsewhere_or_below() {
        let mut selection = sample();
        selection.run_whole.insert(
            "jest".to_owned(),
            vec![
                "apps/legacy/".to_owned(),
                "packages/math/vendor/".to_owned(),
            ],
        );
        // A directory in the package that runs whole: the package does.
        assert_eq!(
            task_document(&selection, "math#test", "packages/math"),
            None
        );
        // `packages/math-extra` is not below `packages/math`.
        selection
            .run_whole
            .insert("jest".to_owned(), vec!["packages/math-extra/".to_owned()]);
        let document = task_document(&selection, "math#test", "packages/math").unwrap();
        assert_eq!(document.run_whole["jest"], Vec::<String>::new());
    }

    #[test]
    fn a_task_without_a_selected_test() {
        let none = selection(Vec::new(), &["packages/math/test/add.test.js"]);
        let document = task_document(&none, "math#test", "packages/math").unwrap();
        assert!(document.files.is_empty());
        assert_eq!(document.total, 1);
    }

    /// The document lists the changed files of the task's own package,
    /// and of no other: a package whose name starts the same way is
    /// another one.
    #[test]
    fn the_document_lists_the_changed_files_of_the_package() {
        let mut changed = sample();
        changed.changed_paths = [
            "packages/math/src/b.js",
            "packages/math-extra/src/a.js",
            "packages/math/README.md",
            "apps/web/src/a.ts",
            "turbo.json",
        ]
        .map(str::to_owned)
        .to_vec();
        let list = |id: &str, dir: &str| {
            let document = task_document(&changed, id, dir).unwrap();
            document.assumptions["jest"].changed.clone().unwrap()
        };
        assert_eq!(
            list("math#test", "packages/math"),
            ["packages/math/README.md", "packages/math/src/b.js"]
        );
        assert_eq!(list("web#test", "apps/web"), ["apps/web/src/a.ts"]);
    }

    /// Git lists no file of a submodule as changed, whatever the submodule
    /// holds now: a submodule of the package is listed by its path, with
    /// or without a change. A package inside a submodule, and a repository
    /// whose submodules cannot be listed, have no list at all.
    #[test]
    fn the_document_lists_the_submodules_of_the_package_as_changed() {
        let mut changed = sample();
        changed.changed_paths = ["packages/math/src/b.js", "apps/web/src/a.ts"]
            .map(str::to_owned)
            .to_vec();
        let list = |id: &str, dir: &str, submodules: Option<&[&str]>| {
            let submodules =
                submodules.map(|paths| paths.iter().map(|p| (*p).to_owned()).collect());
            let document = document_with(&changed, id, dir, &["jest"], submodules).unwrap();
            let json = serde_json::to_value(&document).unwrap();
            assert_eq!(
                json["assumptions"]["jest"].get("changed").is_some(),
                document.assumptions["jest"].changed.is_some()
            );
            document.assumptions["jest"].changed.clone()
        };
        let submodules: &[&str] = &[
            "packages/math-extra/vendor",
            "packages/math/vendor",
            "packages/math/vendor/inner",
            "vendor/tools",
        ];
        assert_eq!(
            list("math#test", "packages/math", Some(submodules)).unwrap(),
            [
                "packages/math/src/b.js",
                "packages/math/vendor",
                "packages/math/vendor/inner"
            ]
        );
        assert_eq!(
            list("web#test", "apps/web", Some(submodules)).unwrap(),
            ["apps/web/src/a.ts"]
        );
        // The package is a submodule, or inside one.
        assert_eq!(
            list("math#test", "packages/math", Some(&["packages/math"])),
            None
        );
        assert_eq!(
            list("math#test", "packages/math", Some(&["packages"])),
            None
        );
        assert_eq!(
            list("math#test", "packages/math", Some(&["packages/mat"])).unwrap(),
            ["packages/math/src/b.js"]
        );
        // Nothing says which submodules there are.
        assert_eq!(list("math#test", "packages/math", None), None);
    }

    #[test]
    fn the_conditions_of_a_document() {
        assert_eq!(serde_json::to_string(&Conditions::All).unwrap(), "\"all\"");
        assert_eq!(
            serde_json::to_string(&Conditions::These(vec!["node".to_owned()])).unwrap(),
            "[\"node\"]"
        );
    }

    #[test]
    fn a_file_with_the_name_and_length_of_a_document_is_not_taken_for_it() {
        let directory = tempfile::tempdir().unwrap();
        let directory = directory.path().join(SELECTIONS_DIR);
        let math = task_document(&sample(), "math#test", "packages/math").unwrap();
        let first = write_document(&directory, &math).unwrap();
        let written = fs::read(&first.path).unwrap();
        // Another document of the same length under the name: what a
        // checkout can hold.
        let other = String::from_utf8(written.clone())
            .unwrap()
            .replace("add.test.js", "xxx.test.js");
        assert_eq!(other.len(), written.len());
        fs::write(&first.path, &other).unwrap();
        let again = write_document(&directory, &math).unwrap();
        assert_eq!(first, again);
        assert_eq!(fs::read(&first.path).unwrap(), written);
    }

    #[cfg(unix)]
    #[test]
    fn a_link_with_the_name_of_a_document_is_replaced_not_followed() {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path().join(SELECTIONS_DIR);
        let math = task_document(&sample(), "math#test", "packages/math").unwrap();
        let first = write_document(&directory, &math).unwrap();
        let written = fs::read(&first.path).unwrap();
        let outside = temp.path().join("outside.json");
        fs::write(&outside, &written).unwrap();
        fs::remove_file(&first.path).unwrap();
        std::os::unix::fs::symlink(&outside, &first.path).unwrap();
        let before = fs::metadata(&outside).unwrap().modified().unwrap();
        write_document(&directory, &math).unwrap();
        assert!(fs::symlink_metadata(&first.path).unwrap().is_file());
        assert_eq!(fs::read(&first.path).unwrap(), written);
        assert_eq!(fs::metadata(&outside).unwrap().modified().unwrap(), before);
    }

    #[test]
    fn only_old_documents_are_removed() {
        let directory = tempfile::tempdir().unwrap();
        let old = SystemTime::now() - KEPT_FOR * 2;
        let digest = "0123456789abcdef".repeat(4);
        let names = [
            format!("{digest}.json"),
            format!("{digest}.12.34.0.tmp"),
            "notes.json".to_owned(),
            format!("{digest}.txt"),
            "short.json".to_owned(),
        ];
        for name in &names {
            let path = directory.path().join(name);
            fs::write(&path, "{}").unwrap();
            fs::File::options()
                .append(true)
                .open(&path)
                .unwrap()
                .set_modified(old)
                .unwrap();
        }
        let young = directory.path().join(format!("{}.json", "f".repeat(64)));
        fs::write(&young, "{}").unwrap();
        remove_old_documents(directory.path());
        let mut left: Vec<String> = fs::read_dir(directory.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        let mut expected = vec![
            format!("{digest}.txt"),
            format!("{}.json", "f".repeat(64)),
            "notes.json".to_owned(),
            "short.json".to_owned(),
        ];
        expected.sort();
        assert_eq!(left, expected);
    }

    #[cfg(unix)]
    #[test]
    fn no_document_is_written_or_removed_through_a_link() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("repo");
        let outside = temp.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        // Nothing there yet: the directory is the one below the root.
        assert_eq!(
            selections_directory(&root).unwrap(),
            root.join(SELECTIONS_DIR)
        );
        fs::create_dir_all(root.join(".turbo/trace")).unwrap();
        assert!(selections_directory(&root).is_ok());
        // The directory itself is a link.
        std::os::unix::fs::symlink(&outside, root.join(SELECTIONS_DIR)).unwrap();
        assert!(selections_directory(&root).is_err());
        // A directory above it is one.
        fs::remove_dir_all(root.join(".turbo")).unwrap();
        fs::create_dir_all(outside.join("trace/selections")).unwrap();
        std::os::unix::fs::symlink(&outside, root.join(".turbo")).unwrap();
        assert!(selections_directory(&root).is_err());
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
        // (In parts: one long literal with escaped quotes is not kept whole by
        // the formatter.)
        let expected = [
            r#"{"version":3,"runAll":false,"runWhole":{"jest":[]},"#,
            r#""files":["packages/math/test/add.test.js","packages/math/test/mul.test.js"],"#,
            r#""unselected":["packages/math/test/sub.test.js"],"total":3,"#,
            r#""assumptions":{"jest":{"cwd":"packages/math","#,
            r#""config":"packages/math/jest.config.js","preloads":[],"#,
            r#""inputs":[],"directories":[],"conditions":[],"conditionNames":[],"#,
            r#""mainFields":["browser","module","jsnext:main","jsnext","main"],"#,
            r#""changed":[]}}}"#,
            "\n",
        ]
        .concat();
        assert_eq!(text, expected);
        assert_eq!(fs::read_dir(&directory).unwrap().count(), 2);
    }
}
