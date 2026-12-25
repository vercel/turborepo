//! Task-level filter resolution for tag selectors and `filterUsingTasks`.
//!
//! Tags match package metadata or individual task definitions without a future
//! flag. With `filterUsingTasks`, other `--filter` patterns also resolve
//! against the task graph rather than the package graph:
//!
//! - Git-range selectors (`[main]`) match changed files against each task's
//!   `inputs` globs, catching out-of-package inputs like `$TURBO_ROOT$`.
//! - The `...` dependency/dependent syntax traverses the task graph, picking up
//!   cross-package task dependencies (e.g. `web#build -> schema#gen` where
//!   `web` has no package-level dependency on `schema`).
//!
//! The core matching logic reuses
//! `turborepo_task_graph::match_tasks_against_changed_files`
//! and `crate::task_change_detector::affected_task_ids`, sharing code with
//! `--affected` + `affectedUsingTaskInputs`.

use std::collections::{HashMap, HashSet};

use turbopath::AbsoluteSystemPath;
use turborepo_repository::{
    change_mapper::LockfileContents,
    package_graph::{PackageGraph, PackageName},
};
use turborepo_scope::{
    ChangedFilesDetector, PackageMatcher, TargetSelector, target_selector::GitRange,
};
use turborepo_task_id::TaskId;

use crate::{TaskGraph, TaskNode, task_has_command};

/// Resolves an `--affected` range to the set of task IDs that are affected
/// (changed + dependents). Used by the builder to compute an intersection
/// constraint when both `--affected` and `--filter` are active.
pub fn resolve_affected_tasks(
    engine: &TaskGraph,
    affected_range: &(Option<String>, Option<String>),
    pkg_dep_graph: &PackageGraph,
    scm: &impl ChangedFilesDetector,
    repo_root: &AbsoluteSystemPath,
    global_deps: &[String],
    managed_setup: bool,
) -> Result<HashSet<TaskId<'static>>, crate::Error> {
    let selector = TargetSelector {
        git_range: Some(GitRange::affected(
            affected_range.0.as_deref(),
            affected_range.1.as_deref(),
        )),
        include_dependents: true,
        ..Default::default()
    };
    resolve_selector_to_tasks(
        engine,
        &selector,
        pkg_dep_graph,
        scm,
        repo_root,
        None,
        &TaskSelectorContext {
            managed_setup,
            global_deps,
            package_has_tag: &|_, _| false,
            package_selections: &HashMap::new(),
        },
    )
}

pub struct TaskFilterConstraints<'a> {
    pub affected: Option<&'a HashSet<TaskId<'static>>>,
    pub always_include: &'a HashSet<TaskId<'static>>,
    pub entrypoints: Option<&'a HashSet<TaskId<'static>>>,
    pub excluded_entrypoints: &'a HashSet<TaskId<'static>>,
    pub orchestration_entrypoints: Option<&'a HashMap<String, HashSet<TaskId<'static>>>>,
}

/// Filters an engine down to only the tasks matching the given selectors.
///
/// Each include selector contributes a set of tasks (unioned together).
/// Exclude selectors remove tasks from the result. When
/// `affected_constraint` is provided, the included tasks are intersected
/// with it before excludes are applied.
pub fn filter_engine_to_tasks(
    engine: TaskGraph,
    selectors: &[TargetSelector],
    affected_constraint: Option<&HashSet<TaskId<'static>>>,
    pkg_dep_graph: &PackageGraph,
    scm: &impl ChangedFilesDetector,
    repo_root: &AbsoluteSystemPath,
    global_deps: &[String],
) -> Result<TaskGraph, crate::Error> {
    let always_include = HashSet::new();
    let excluded_entrypoints = HashSet::new();
    filter_engine_to_tasks_with_inclusions(
        engine,
        selectors,
        TaskFilterConstraints {
            affected: affected_constraint,
            always_include: &always_include,
            entrypoints: None,
            excluded_entrypoints: &excluded_entrypoints,
            orchestration_entrypoints: None,
        },
        pkg_dep_graph,
        scm,
        repo_root,
        global_deps,
    )
}

/// Additional selector knowledge supplied by the run builder. Package tags
/// are accessed generically, without depending on boundaries configuration.
/// Pre-resolved package selections preserve legacy selectors' package-graph
/// and change-detection semantics when tags are used without filterUsingTasks.
pub struct TaskSelectorContext<'a> {
    /// Whether HEAD contains a setup lock and experimentalSetup is enabled.
    pub managed_setup: bool,
    pub global_deps: &'a [String],
    pub package_has_tag: &'a dyn Fn(&PackageName, &str) -> bool,
    pub package_selections: &'a HashMap<String, HashSet<PackageName>>,
}

pub fn filter_engine_to_tasks_with_inclusions(
    engine: TaskGraph,
    selectors: &[TargetSelector],
    constraints: TaskFilterConstraints<'_>,
    pkg_dep_graph: &PackageGraph,
    scm: &impl ChangedFilesDetector,
    repo_root: &AbsoluteSystemPath,
    global_deps: &[String],
) -> Result<TaskGraph, crate::Error> {
    filter_engine_to_tasks_with_context(
        engine,
        selectors,
        constraints,
        pkg_dep_graph,
        scm,
        repo_root,
        &TaskSelectorContext {
            managed_setup: false,
            global_deps,
            package_has_tag: &|_, _| false,
            package_selections: &HashMap::new(),
        },
    )
}

pub fn filter_engine_to_tasks_with_context(
    engine: TaskGraph,
    selectors: &[TargetSelector],
    constraints: TaskFilterConstraints<'_>,
    pkg_dep_graph: &PackageGraph,
    scm: &impl ChangedFilesDetector,
    repo_root: &AbsoluteSystemPath,
    context: &TaskSelectorContext<'_>,
) -> Result<TaskGraph, crate::Error> {
    let (include, exclude): (Vec<_>, Vec<_>) = selectors.iter().partition(|s| !s.exclude);

    let mut included_tasks: HashSet<TaskId<'static>> = HashSet::new();

    for selector in &include {
        let matched = resolve_selector_to_tasks(
            &engine,
            selector,
            pkg_dep_graph,
            scm,
            repo_root,
            constraints.entrypoints,
            context,
        )?;
        included_tasks.extend(matched);
    }

    // If there were no include selectors (only excludes), start with all tasks.
    if include.is_empty() {
        included_tasks = constraints
            .entrypoints
            .map_or_else(|| engine.task_ids().cloned().collect(), HashSet::clone);
    }

    if let Some(affected) = constraints.affected {
        included_tasks.retain(|t| affected.contains(t));
    }

    for selector in &exclude {
        let to_exclude = resolve_selector_to_tasks(
            &engine,
            selector,
            pkg_dep_graph,
            scm,
            repo_root,
            constraints.entrypoints,
            context,
        )?;
        included_tasks.retain(|t| !to_exclude.contains(t));
    }

    included_tasks.retain(|task| !constraints.excluded_entrypoints.contains(task));

    included_tasks.extend(constraints.always_include.iter().cloned());

    if let Some(orchestration_entrypoints) = constraints.orchestration_entrypoints {
        return Ok(retain_strict_task_graph(
            engine,
            pkg_dep_graph,
            included_tasks,
            orchestration_entrypoints,
        ));
    }

    if included_tasks.is_empty() {
        return Ok(engine.retain_filtered_tasks(&included_tasks));
    }

    // `with` relationships have no graph edges. Close both relationships
    // before pruning: dependencies may have siblings, and those siblings may
    // introduce further dependencies with their own siblings.
    let included_tasks = expand_dependencies_and_with(&engine, included_tasks);

    // retain_filtered_tasks includes transitive dependencies for
    // execution and prunes the rest. Dependent expansion was already
    // handled during selector resolution via `include_dependents`.
    Ok(engine.retain_filtered_tasks(&included_tasks))
}

/// Resolves a single selector to the set of matching task IDs.
///
/// Steps:
/// 1. Find the "base" task set from name/directory/git-range
/// 2. Expand via `...` (dependencies/dependents) in the task graph
fn resolve_selector_to_tasks(
    engine: &TaskGraph,
    selector: &TargetSelector,
    pkg_dep_graph: &PackageGraph,
    scm: &impl ChangedFilesDetector,
    repo_root: &AbsoluteSystemPath,
    entrypoints: Option<&HashSet<TaskId<'static>>>,
    context: &TaskSelectorContext<'_>,
) -> Result<HashSet<TaskId<'static>>, crate::Error> {
    if let Some(packages) = context.package_selections.get(&selector.raw) {
        let mut tasks = engine.task_ids_for_packages(packages);
        if let Some(entrypoints) = entrypoints {
            tasks.retain(|task| entrypoints.contains(task));
        }
        return Ok(tasks);
    }

    if selector.match_dependencies {
        return resolve_match_dependencies(
            engine,
            selector,
            pkg_dep_graph,
            scm,
            repo_root,
            entrypoints,
            context,
        );
    }

    let base_tasks = resolve_base_tasks(engine, selector, pkg_dep_graph, scm, repo_root, context)?;

    // Requested entrypoints restrict which matched tasks are selected as
    // themselves. Dependent expansion is the exception: it starts from every
    // matched task, because a changed task the run did not request is what
    // reaches the requested tasks that depend on it.
    let selected_base: HashSet<TaskId<'static>> = match entrypoints {
        Some(entrypoints) => base_tasks
            .iter()
            .filter(|task| entrypoints.contains(*task))
            .cloned()
            .collect(),
        None => base_tasks.clone(),
    };

    let mut result = HashSet::new();

    if selector.include_dependencies {
        let deps = engine.collect_task_dependencies(&selected_base);
        result.extend(deps);
    }

    if selector.include_dependents {
        let mut dependents = engine.collect_task_dependents(&base_tasks);
        // The traversal includes its seeds and intermediate tasks. Matched
        // tasks outside the requested entrypoints may seed the search, but
        // neither they nor unrequested tasks on the path to a requested task
        // are selected as command entrypoints; only the requested tasks that
        // depend on them are.
        if let Some(entrypoints) = entrypoints {
            dependents.retain(|task| entrypoints.contains(task));
        } else {
            for task in base_tasks.difference(&selected_base) {
                dependents.remove(task);
            }
        }
        result.extend(dependents);
    }

    if selector.include_dependencies || selector.include_dependents {
        if selector.exclude_self {
            // Remove the originally matched requested tasks, keeping only the
            // traversed deps/dependents.
            for t in &selected_base {
                result.remove(t);
            }
        } else {
            result.extend(selected_base);
        }
    } else {
        result.extend(selected_base);
    }

    Ok(result)
}

/// The base task set before `...` expansion.
///
/// Combines name/directory matching (package-level) with git-range matching
/// (task-level via inputs). When both are present, the result is their
/// intersection (same semantics as the package-level filter). Requested
/// entrypoints restrict this set in `resolve_selector_to_tasks`, after the
/// traversal that starts from it.
fn resolve_base_tasks(
    engine: &TaskGraph,
    selector: &TargetSelector,
    pkg_dep_graph: &PackageGraph,
    scm: &impl ChangedFilesDetector,
    repo_root: &AbsoluteSystemPath,
    context: &TaskSelectorContext<'_>,
) -> Result<HashSet<TaskId<'static>>, crate::Error> {
    let tasks_from_packages =
        resolve_name_and_dir(engine, selector, pkg_dep_graph, repo_root, context)?;
    let tasks_from_git_range = resolve_git_range(
        engine,
        selector,
        pkg_dep_graph,
        scm,
        repo_root,
        context.global_deps,
        context.managed_setup,
    )?;

    Ok(match (tasks_from_packages, tasks_from_git_range) {
        (Some(pkg_tasks), Some(git_tasks)) => {
            // Intersection: task must match both name/dir AND git range.
            pkg_tasks.intersection(&git_tasks).cloned().collect()
        }
        (Some(tasks), None) | (None, Some(tasks)) => tasks,
        (None, None) => HashSet::new(),
    })
}

/// Matches tasks by package name pattern and/or directory.
/// Returns None if the selector has no name/directory constraints.
fn resolve_name_and_dir(
    engine: &TaskGraph,
    selector: &TargetSelector,
    pkg_dep_graph: &PackageGraph,
    repo_root: &AbsoluteSystemPath,
    context: &TaskSelectorContext<'_>,
) -> Result<Option<HashSet<TaskId<'static>>>, crate::Error> {
    let has_name = !selector.name_pattern.is_empty();
    let has_dir = selector.parent_dir.is_some();

    if !has_name && !has_dir && selector.tag.is_none() {
        return Ok(None);
    }

    let matching_packages =
        PackageMatcher::new(selector, pkg_dep_graph, repo_root)?.matching_packages();
    let mut tasks = engine.task_ids_for_packages(&matching_packages);
    if let Some(tag) = &selector.tag {
        tasks.retain(|task| {
            (context.package_has_tag)(&PackageName::from(task.package()), tag)
                || engine
                    .task_definition(task)
                    .is_some_and(|def| def.tags.contains(tag))
        });
    }
    Ok(Some(tasks))
}

/// Matches tasks by git range using task-level input matching.
/// Returns None if the selector has no git range.
fn resolve_git_range(
    engine: &TaskGraph,
    selector: &TargetSelector,
    pkg_dep_graph: &PackageGraph,
    scm: &impl ChangedFilesDetector,
    repo_root: &AbsoluteSystemPath,
    global_deps: &[String],
    managed_setup: bool,
) -> Result<Option<HashSet<TaskId<'static>>>, crate::Error> {
    let git_range = match &selector.git_range {
        Some(range) => range,
        None => return Ok(None),
    };

    let changed_files = get_changed_files(scm, repo_root, git_range)?;

    match changed_files {
        Ok(files) => {
            let affected = crate::task_change_detector::affected_task_ids_with_managed_setup(
                engine,
                pkg_dep_graph,
                &files,
                global_deps,
                managed_setup,
                || lockfile_contents(scm, repo_root, pkg_dep_graph, git_range, &files),
            );
            Ok(Some(affected))
        }
        Err(e) => {
            tracing::warn!(
                error = ?e,
                "SCM returned invalid change set for filter git range; including all tasks"
            );
            // If we can't determine changes, include all tasks (safe fallback).
            Ok(Some(engine.task_ids().cloned().collect()))
        }
    }
}

/// Resolves `match_dependencies` selectors (e.g. `web...[main]`).
///
/// Finds tasks in the named packages (or their task-graph dependencies)
/// whose inputs match the changed files.
fn resolve_match_dependencies(
    engine: &TaskGraph,
    selector: &TargetSelector,
    pkg_dep_graph: &PackageGraph,
    scm: &impl ChangedFilesDetector,
    repo_root: &AbsoluteSystemPath,
    entrypoints: Option<&HashSet<TaskId<'static>>>,
    context: &TaskSelectorContext<'_>,
) -> Result<HashSet<TaskId<'static>>, crate::Error> {
    let git_range = match &selector.git_range {
        Some(range) => range,
        None => return Ok(HashSet::new()),
    };

    // Find all tasks in the named packages
    let mut package_tasks =
        resolve_name_and_dir(engine, selector, pkg_dep_graph, repo_root, context)?
            .unwrap_or_default();
    if let Some(entrypoints) = entrypoints {
        package_tasks.retain(|task| entrypoints.contains(task));
    }

    // Expand to include all task-graph dependencies
    let mut candidate_tasks = engine.collect_task_dependencies(&package_tasks);
    if !selector.exclude_self {
        candidate_tasks.extend(package_tasks);
    }

    // Now check which of these candidates are affected by the git range
    let changed_files = get_changed_files(scm, repo_root, git_range)?;

    match changed_files {
        Ok(files) => {
            let affected = crate::task_change_detector::affected_task_ids_with_managed_setup(
                engine,
                pkg_dep_graph,
                &files,
                context.global_deps,
                context.managed_setup,
                || lockfile_contents(scm, repo_root, pkg_dep_graph, git_range, &files),
            );
            // Intersection: task must be in the candidate set AND affected
            Ok(candidate_tasks.intersection(&affected).cloned().collect())
        }
        Err(_) => {
            // Can't determine changes → return all candidates
            Ok(candidate_tasks)
        }
    }
}

fn get_changed_files(
    scm: &impl ChangedFilesDetector,
    repo_root: &AbsoluteSystemPath,
    git_range: &GitRange,
) -> Result<Result<turborepo_types::TaskInputChanges, turborepo_scm::git::InvalidRange>, crate::Error>
{
    let result = scm.task_input_changes(repo_root, git_range)?;
    Ok(result)
}

fn lockfile_contents(
    scm: &impl ChangedFilesDetector,
    repo_root: &AbsoluteSystemPath,
    pkg_dep_graph: &PackageGraph,
    git_range: &GitRange,
    changes: &turborepo_types::TaskInputChanges,
) -> LockfileContents {
    scm.lockfile_contents(repo_root, pkg_dep_graph, git_range, &changes.files)
}

/// Expands a task set to include all `with` siblings, transitively.
///
/// The `with` field on a task definition means "co-schedule these sibling
/// tasks alongside me." Unlike `dependsOn`, `with` creates no graph edges
/// in the task graph — siblings are simply pushed into the engine builder's
/// traversal queue during construction.
///
/// When `retain_filtered_tasks` prunes the engine via forward DFS, edge-less
/// `with` siblings are unreachable and get dropped. This function closes that
/// gap by expanding the retained set before pruning.
pub fn expand_with_siblings(
    engine: &TaskGraph,
    tasks: HashSet<TaskId<'static>>,
) -> HashSet<TaskId<'static>> {
    let mut result = tasks;
    let mut frontier: Vec<TaskId<'static>> = result.iter().cloned().collect();

    while let Some(task_id) = frontier.pop() {
        let Some(definition) = engine.task_definition(&task_id) else {
            continue;
        };
        let Some(with) = &definition.with else {
            continue;
        };
        for spanned_name in with {
            let name = spanned_name.as_inner();
            let sibling_id = name
                .task_id()
                .map(|id| id.into_owned())
                .unwrap_or_else(|| TaskId::new(task_id.package(), name.task()).into_owned());

            if result.insert(sibling_id.clone()) {
                frontier.push(sibling_id);
            }
        }
    }

    let added = result.len().saturating_sub(frontier.capacity());
    if added > 0 {
        tracing::debug!(
            expanded = result.len(),
            "expanded task filter set with `with` siblings"
        );
    }

    result
}

/// Compute the execution closure, alternating graph dependencies and edge-less
/// `with` relationships until neither can introduce more tasks.
fn expand_dependencies_and_with(
    engine: &TaskGraph,
    mut tasks: HashSet<TaskId<'static>>,
) -> HashSet<TaskId<'static>> {
    loop {
        let previous_len = tasks.len();
        let dependencies = engine.collect_task_dependencies(&tasks);
        tasks.extend(dependencies);
        tasks = expand_with_siblings(engine, tasks);
        if tasks.len() == previous_len {
            return tasks;
        }
    }
}

pub fn retain_strict_task_graph(
    engine: TaskGraph,
    pkg_dep_graph: &PackageGraph,
    selected: HashSet<TaskId<'static>>,
    orchestration: &HashMap<String, HashSet<TaskId<'static>>>,
) -> TaskGraph {
    let orchestration_tasks: HashSet<_> = orchestration
        .values()
        .flatten()
        .filter(|task| selected.contains(*task))
        .cloned()
        .collect();
    let command_entrypoints: HashSet<_> =
        selected.difference(&orchestration_tasks).cloned().collect();
    let command_entrypoints = expand_with_siblings(&engine, command_entrypoints);
    let mut retained = command_entrypoints.clone();
    retained.extend(engine.collect_task_dependencies(&command_entrypoints));

    let mut reaches_command = HashMap::new();

    for entrypoints in orchestration.values() {
        let selected_entrypoints: HashSet<_> =
            entrypoints.intersection(&selected).cloned().collect();
        if selected_entrypoints.is_empty() {
            continue;
        }

        let has_command_path = entrypoints.iter().any(|entrypoint| {
            orchestration_reaches_command(&engine, pkg_dep_graph, entrypoint, &mut reaches_command)
        });
        let mut paths_to_commands = HashSet::new();
        let mut visited = HashSet::new();
        for entrypoint in &selected_entrypoints {
            collect_orchestration_branch(
                &engine,
                pkg_dep_graph,
                entrypoint,
                &mut reaches_command,
                &mut visited,
                &mut paths_to_commands,
            );
        }

        if !has_command_path {
            retained.extend(selected_entrypoints.iter().cloned());
            retained.extend(engine.collect_task_dependencies(&selected_entrypoints));
        } else {
            retained.extend(paths_to_commands);
        }
    }

    let retained = expand_dependencies_and_with(&engine, retained);
    engine.retain_task_subset(&retained)
}

fn orchestration_reaches_command(
    engine: &TaskGraph,
    pkg_dep_graph: &PackageGraph,
    task_id: &TaskId<'static>,
    memo: &mut HashMap<TaskId<'static>, bool>,
) -> bool {
    if let Some(reaches_command) = memo.get(task_id) {
        return *reaches_command;
    }

    let reaches_command = task_has_command(engine, pkg_dep_graph, task_id)
        || engine
            .dependencies(task_id)
            .into_iter()
            .flatten()
            .filter_map(|dependency| match dependency {
                TaskNode::Task(task) => Some(task),
                TaskNode::Root => None,
            })
            .any(|dependency| {
                orchestration_reaches_command(engine, pkg_dep_graph, dependency, memo)
            });
    memo.insert(task_id.clone(), reaches_command);
    reaches_command
}

fn collect_orchestration_branch(
    engine: &TaskGraph,
    pkg_dep_graph: &PackageGraph,
    task_id: &TaskId<'static>,
    reaches_command: &mut HashMap<TaskId<'static>, bool>,
    visited: &mut HashSet<TaskId<'static>>,
    retained: &mut HashSet<TaskId<'static>>,
) {
    if !orchestration_reaches_command(engine, pkg_dep_graph, task_id, reaches_command)
        || !visited.insert(task_id.clone())
    {
        return;
    }

    retained.insert(task_id.clone());
    if task_has_command(engine, pkg_dep_graph, task_id) {
        let command = HashSet::from([task_id.clone()]);
        retained.extend(engine.collect_task_dependencies(&command));
        return;
    }

    for dependency in engine.dependencies(task_id).into_iter().flatten() {
        let TaskNode::Task(dependency) = dependency else {
            continue;
        };
        collect_orchestration_branch(
            engine,
            pkg_dep_graph,
            dependency,
            reaches_command,
            visited,
            retained,
        );
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::{HashMap, HashSet},
        sync::Mutex,
    };

    use turbopath::{AbsoluteSystemPath, AnchoredSystemPathBuf};
    use turborepo_repository::{
        bootstrap::Registry,
        discovery::{DiscoveryResponse, PackageDiscovery},
        package_graph::{PackageGraph, PackageName},
        package_json::PackageJson,
        package_manager::PackageManager,
        toolchain::ToolchainId,
    };
    use turborepo_scope::{ChangedFilesDetector, GitRange, TargetSelector};
    use turborepo_task_id::TaskId;
    use turborepo_types::{TaskCommandOverride, TaskDefinition, TaskInputs};

    use crate::{Building, TaskGraph};

    struct MockDiscovery;

    impl PackageDiscovery for MockDiscovery {
        async fn discover_packages(
            &self,
        ) -> Result<DiscoveryResponse, turborepo_repository::discovery::Error> {
            Ok(DiscoveryResponse {
                package_manager: PackageManager::Npm,
                workspaces: vec![],
            })
        }

        async fn discover_packages_blocking(
            &self,
        ) -> Result<DiscoveryResponse, turborepo_repository::discovery::Error> {
            self.discover_packages().await
        }
    }

    async fn make_pkg_graph(repo_root: &AbsoluteSystemPath, packages: &[&str]) -> PackageGraph {
        let mut pkgs = HashMap::new();
        for name in packages {
            let path = repo_root.join_components(&["packages", name, "package.json"]);
            path.ensure_dir().unwrap();
            let pkg = PackageJson {
                name: Some(turborepo_errors::Spanned::new(name.to_string())),
                ..Default::default()
            };
            pkgs.insert(path, pkg);
        }
        PackageGraph::builder(repo_root, PackageJson::default())
            .with_package_discovery(MockDiscovery)
            .with_package_jsons(Some(pkgs))
            .build()
            .await
            .unwrap()
    }

    fn make_engine(
        tasks: &[(TaskId<'static>, TaskDefinition)],
        edges: &[(TaskId<'static>, TaskId<'static>)],
    ) -> TaskGraph {
        let mut engine: TaskGraph<Building> = TaskGraph::new();
        for (task_id, def) in tasks {
            engine.get_index(task_id);
            engine.add_definition(task_id.clone(), def.clone());
        }
        for (from, to) in edges {
            let from_idx = engine.get_index(from);
            let to_idx = engine.get_index(to);
            engine.task_graph_mut().add_edge(from_idx, to_idx, ());
        }
        engine.seal()
    }

    fn def_with_inputs(globs: &[&str], default: bool) -> TaskDefinition {
        TaskDefinition {
            inputs: TaskInputs {
                globs: globs.iter().map(|s| s.to_string()).collect(),
                default,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn command_def() -> TaskDefinition {
        TaskDefinition {
            command: Some(TaskCommandOverride::Argv(vec!["run".to_string()])),
            ..Default::default()
        }
    }

    type DetectorCall = GitRange;

    struct FixedChangedFiles {
        files: HashSet<AnchoredSystemPathBuf>,
        calls: Mutex<Vec<DetectorCall>>,
    }

    impl ChangedFilesDetector for FixedChangedFiles {
        fn changed_files(
            &self,
            _turbo_root: &AbsoluteSystemPath,
            range: &GitRange,
        ) -> Result<
            Result<HashSet<AnchoredSystemPathBuf>, turborepo_scm::git::InvalidRange>,
            turborepo_scm::Error,
        > {
            self.calls.lock().unwrap().push(range.clone());
            Ok(Ok(self.files.clone()))
        }

        fn task_input_changes(
            &self,
            root: &AbsoluteSystemPath,
            range: &GitRange,
        ) -> Result<
            Result<turborepo_types::TaskInputChanges, turborepo_scm::git::InvalidRange>,
            turborepo_scm::Error,
        > {
            self.changed_files(root, range)
                .map(|files| files.map(turborepo_types::TaskInputChanges::from_tracked))
        }
    }

    // The package graph only supplies names; these task IDs model the tasks a
    // Cargo workspace contributes, without Cargo discovery or process execution.
    async fn make_cargo_task_pkg_graph(root: &AbsoluteSystemPath) -> PackageGraph {
        make_pkg_graph(root, &["acme", "app", "lib-a"]).await
    }

    fn fixed_changed_files(files: &[&str]) -> FixedChangedFiles {
        FixedChangedFiles {
            files: files
                .iter()
                .map(|file| AnchoredSystemPathBuf::from_raw(file).unwrap())
                .collect(),
            calls: Mutex::new(Vec::new()),
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "test helper passes through task inclusion constraints to the filter"
    )]
    fn filter_cargo_task_graph(
        engine: TaskGraph,
        selectors: &[TargetSelector],
        pkg_graph: &PackageGraph,
        changed_files: &FixedChangedFiles,
        root: &AbsoluteSystemPath,
        always_include: &HashSet<TaskId<'static>>,
        entrypoints: Option<&HashSet<TaskId<'static>>>,
        excluded_entrypoints: &HashSet<TaskId<'static>>,
    ) -> TaskGraph {
        super::filter_engine_to_tasks_with_inclusions(
            engine,
            selectors,
            super::TaskFilterConstraints {
                affected: None,
                always_include,
                entrypoints,
                excluded_entrypoints,
                orchestration_entrypoints: None,
            },
            pkg_graph,
            changed_files,
            root,
            &[],
        )
        .unwrap()
    }

    #[tokio::test]
    async fn tag_selectors_match_package_and_task_tags_and_expand_graph() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        let pkg_graph = make_pkg_graph(root, &["web", "api", "lib"]).await;
        let web = TaskId::new("web", "build");
        let web_test = TaskId::new("web", "test");
        let api = TaskId::new("api", "build");
        let api_test = TaskId::new("api", "test");
        let lib = TaskId::new("lib", "build");
        let tagged = TaskDefinition {
            tags: vec!["ci".to_string()],
            ..Default::default()
        };
        let tasks = [
            (web.clone(), TaskDefinition::default()),
            (web_test.clone(), TaskDefinition::default()),
            (api.clone(), tagged),
            (api_test.clone(), TaskDefinition::default()),
            (lib.clone(), TaskDefinition::default()),
        ];
        let edges = [(web.clone(), lib.clone()), (api_test.clone(), api.clone())];
        let detector = fixed_changed_files(&[]);
        let context = super::TaskSelectorContext {
            managed_setup: false,
            global_deps: &[],
            package_has_tag: &|package, label| {
                package == &PackageName::from("web") && label == "ci"
            },
            package_selections: &HashMap::new(),
        };
        for (patterns, expected) in [
            (
                vec!["tag:ci"],
                vec![web.clone(), web_test.clone(), api.clone(), lib.clone()],
            ),
            (
                vec!["...tag:ci"],
                vec![
                    web.clone(),
                    web_test.clone(),
                    api.clone(),
                    api_test.clone(),
                    lib.clone(),
                ],
            ),
            (vec!["tag:ci^..."], vec![lib.clone()]),
            (vec!["...^tag:ci"], vec![api_test.clone(), api.clone()]),
            (vec!["tag:ci", "!tag:ci"], vec![]),
            // Exclusions remove entrypoints, not a selected task's execution dependencies.
            (
                vec!["!tag:ci"],
                vec![api_test.clone(), api.clone(), lib.clone()],
            ),
            (vec!["tag:c*"], vec![]),
            (vec!["tag:missing"], vec![]),
            (vec!["tag:ci{packages/api}"], vec![api.clone()]),
        ] {
            let selectors: Vec<_> = patterns
                .iter()
                .map(|pattern| pattern.parse().unwrap())
                .collect();
            let filtered = super::filter_engine_to_tasks_with_context(
                make_engine(&tasks, &edges),
                &selectors,
                super::TaskFilterConstraints {
                    affected: None,
                    always_include: &HashSet::new(),
                    entrypoints: None,
                    excluded_entrypoints: &HashSet::new(),
                    orchestration_entrypoints: None,
                },
                &pkg_graph,
                &detector,
                root,
                &context,
            )
            .unwrap();
            assert_eq!(
                filtered.task_ids().cloned().collect::<HashSet<_>>(),
                expected.into_iter().collect(),
                "{patterns:?}"
            );
        }
        assert!(detector.calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn tag_git_selectors_intersect_inputs_and_affected_constraints() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        let pkg_graph = make_pkg_graph(root, &["web", "api", "lib"]).await;
        let web = TaskId::new("web", "build");
        let api = TaskId::new("api", "build");
        let lib = TaskId::new("lib", "build");
        let mut tagged = def_with_inputs(&["src/**"], false);
        tagged.tags = vec!["ci".to_string()];
        let tasks = [
            (web.clone(), tagged.clone()),
            (api.clone(), tagged),
            (lib.clone(), def_with_inputs(&["src/**"], false)),
        ];
        let edges = [(web.clone(), lib.clone())];
        let detector = fixed_changed_files(&["packages/lib/src/index.ts"]);
        let context = super::TaskSelectorContext {
            managed_setup: false,
            global_deps: &[],
            package_has_tag: &|_, _| false,
            package_selections: &HashMap::new(),
        };
        for (pattern, affected, expected) in [
            ("tag:ci[main]", None, HashSet::new()),
            ("tag:ci...[main]", None, HashSet::from([lib.clone()])),
            (
                "tag:ci...[main]",
                Some(HashSet::from([api.clone()])),
                HashSet::new(),
            ),
        ] {
            let filtered = super::filter_engine_to_tasks_with_context(
                make_engine(&tasks, &edges),
                &[pattern.parse().unwrap()],
                super::TaskFilterConstraints {
                    affected: affected.as_ref(),
                    always_include: &HashSet::new(),
                    entrypoints: None,
                    excluded_entrypoints: &HashSet::new(),
                    orchestration_entrypoints: None,
                },
                &pkg_graph,
                &detector,
                root,
                &context,
            )
            .unwrap();
            assert_eq!(
                filtered.task_ids().cloned().collect::<HashSet<_>>(),
                expected,
                "{pattern}"
            );
        }
    }

    #[tokio::test]
    async fn affected_task_resolution_accepts_fixed_changed_files() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        let pkg_graph = make_pkg_graph(root, &["lib-a"]).await;
        let build = TaskId::new("lib-a", "build");
        let engine = make_engine(&[(build.clone(), def_with_inputs(&["src/**"], true))], &[]);
        let detector = FixedChangedFiles {
            files: HashSet::from([
                AnchoredSystemPathBuf::from_raw("packages/lib-a/src/index.ts").unwrap(),
            ]),
            calls: Mutex::new(Vec::new()),
        };
        let affected_range = (Some("main".to_string()), Some("HEAD".to_string()));

        let affected = super::resolve_affected_tasks(
            &engine,
            &affected_range,
            &pkg_graph,
            &detector,
            root,
            &[],
            false,
        )
        .unwrap();

        assert!(affected.contains(&build));
        assert_eq!(
            *detector.calls.lock().unwrap(),
            [GitRange::affected(Some("main"), Some("HEAD"))]
        );
    }

    #[tokio::test]
    async fn task_filters_match_bare_and_toolchain_qualified_packages() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        root.join_component("Cargo.toml")
            .create_with_contents(
                r#"[workspace]
members = ["crates/*"]
[workspace.metadata]
name = "acme""#,
            )
            .unwrap();
        for name in ["app", "lib"] {
            let manifest = root.join_components(&["crates", name, "Cargo.toml"]);
            manifest.ensure_dir().unwrap();
            manifest
                .create_with_contents(format!(
                    r#"[package]
name = "{name}"
version = "0.1.0""#
                ))
                .unwrap();
        }
        root.join_component("js").create_dir_all().unwrap();
        let graph = PackageGraph::builder(root, PackageJson::default())
            .with_package_discovery(MockDiscovery)
            .with_package_jsons(Some(HashMap::from([(
                root.join_components(&["js", "package.json"]),
                PackageJson {
                    name: Some(turborepo_errors::Spanned::new("app".to_string())),
                    ..Default::default()
                },
            )])))
            .with_bootstrap_registry(&Registry::new([ToolchainId::RUST]))
            .build_lazy()
            .await
            .unwrap();
        let tasks = ["javascript:app", "rust:app", "lib"]
            .map(|pkg| (TaskId::new(pkg, "build"), command_def()));
        for (pattern, expected) in [
            ("app", &["javascript:app", "rust:app"][..]),
            ("ap*", &["javascript:app", "rust:app"]),
            ("javascript:app", &["javascript:app"]),
            ("javascript:*", &["javascript:app"]),
            ("rust:app", &["rust:app"]),
            ("rust:lib", &["lib"]),
            ("rust:*", &["rust:app", "lib"]),
            ("app{crates/*}", &["rust:app"]),
            ("rust:*{js}", &[]),
        ] {
            let filtered = super::filter_engine_to_tasks(
                make_engine(&tasks, &[]),
                &[pattern.parse().unwrap()],
                None,
                graph.graph(),
                &fixed_changed_files(&[]),
                root,
                &[],
            )
            .unwrap();
            assert_eq!(
                filtered
                    .task_ids()
                    .map(|task| task.package())
                    .collect::<HashSet<_>>(),
                expected.iter().copied().collect(),
                "{pattern}"
            );
        }
    }

    #[tokio::test]
    async fn package_matching_uses_scope_names_and_directories() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        let pkg_graph = make_pkg_graph(root, &["web", "api"]).await;

        let packages = turborepo_scope::PackageMatcher::new(
            &turborepo_scope::TargetSelector {
                parent_dir: Some(AnchoredSystemPathBuf::from_raw("packages/*").unwrap()),
                ..Default::default()
            },
            &pkg_graph,
            root,
        )
        .unwrap()
        .matching_packages();
        assert_eq!(
            packages,
            HashSet::from([PackageName::from("web"), PackageName::from("api")])
        );

        let root_directory = turborepo_scope::PackageMatcher::new(
            &turborepo_scope::TargetSelector {
                parent_dir: Some(AnchoredSystemPathBuf::from_raw(".").unwrap()),
                ..Default::default()
            },
            &pkg_graph,
            root,
        )
        .unwrap()
        .matching_packages();
        assert_eq!(root_directory, HashSet::from([PackageName::Root]));

        let root_namespace = turborepo_scope::PackageMatcher::new(
            &turborepo_scope::TargetSelector {
                name_pattern: "//".to_string(),
                ..Default::default()
            },
            &pkg_graph,
            root,
        )
        .unwrap()
        .matching_packages();
        assert_eq!(root_namespace, HashSet::from([PackageName::Root]));
    }

    #[tokio::test]
    async fn invalid_filters_report_the_shared_scope_errors() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        let pkg_graph = make_pkg_graph(root, &["web", "api"]).await;
        let task = TaskId::new("web", "build");
        let run = |selector: TargetSelector| {
            super::filter_engine_to_tasks(
                make_engine(&[(task.clone(), TaskDefinition::default())], &[]),
                &[selector],
                None,
                &pkg_graph,
                &fixed_changed_files(&[]),
                root,
                &[],
            )
        };

        let error = run(TargetSelector {
            parent_dir: Some(AnchoredSystemPathBuf::from_raw("packages/[").unwrap()),
            ..Default::default()
        })
        .unwrap_err();
        assert!(
            matches!(
                &error,
                crate::Error::Scope(error)
                    if matches!(
                        error.as_ref(),
                        turborepo_scope::ResolutionError::InvalidDirectoryGlob { .. }
                    )
            ),
            "{error}"
        );

        let error = run(TargetSelector {
            parent_dir: Some(AnchoredSystemPathBuf::from_raw("missing/*").unwrap()),
            ..Default::default()
        })
        .unwrap_err();
        assert!(
            matches!(
                &error,
                crate::Error::Scope(error)
                    if matches!(
                        error.as_ref(),
                        turborepo_scope::ResolutionError::DirectoryDoesNotExist(_)
                    )
            ),
            "{error}"
        );

        let error = run(TargetSelector {
            name_pattern: "web(*".to_string(),
            ..Default::default()
        })
        .unwrap_err();
        assert!(
            matches!(
                &error,
                crate::Error::Scope(error)
                    if matches!(
                        error.as_ref(),
                        turborepo_scope::ResolutionError::InvalidRegex(_)
                    )
            ),
            "{error}"
        );
    }

    #[tokio::test]
    async fn native_only_matching_keeps_root_namespace_without_root_package() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        let pkg_graph = PackageGraph::builder_optional(root, None)
            .with_package_discovery(MockDiscovery)
            .with_package_jsons(Some(HashMap::new()))
            .build()
            .await
            .unwrap();

        assert!(!pkg_graph.has_root_javascript_scope());

        let root_directory = turborepo_scope::PackageMatcher::new(
            &turborepo_scope::TargetSelector {
                parent_dir: Some(AnchoredSystemPathBuf::from_raw(".").unwrap()),
                ..Default::default()
            },
            &pkg_graph,
            root,
        )
        .unwrap()
        .matching_packages();
        assert_eq!(
            root_directory,
            HashSet::from([PackageName::Root]),
            "{{.}} selects the root Turbo namespace without a root package"
        );

        let root_namespace = turborepo_scope::PackageMatcher::new(
            &turborepo_scope::TargetSelector {
                name_pattern: "//".to_string(),
                ..Default::default()
            },
            &pkg_graph,
            root,
        )
        .unwrap()
        .matching_packages();
        assert_eq!(
            root_namespace,
            HashSet::from([PackageName::Root]),
            "root Turbo tasks remain addressable without a root package"
        );
    }

    #[tokio::test]
    async fn strict_orchestration_retains_only_paths_to_commands() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        let pkg_graph = make_pkg_graph(root, &["app", "lib"]).await;

        let app_checks = TaskId::new("app", "checks");
        let app_package_types = TaskId::new("app", "package:types");
        let lib_checks = TaskId::new("lib", "checks");
        let lib_package_types = TaskId::new("lib", "package:types");
        let engine = make_engine(
            &[
                (app_checks.clone(), TaskDefinition::default()),
                (app_package_types.clone(), TaskDefinition::default()),
                (lib_checks.clone(), TaskDefinition::default()),
                (lib_package_types.clone(), command_def()),
            ],
            &[
                (app_checks.clone(), app_package_types),
                (lib_checks.clone(), lib_package_types.clone()),
            ],
        );
        let selected = HashSet::from([app_checks.clone(), lib_checks.clone()]);
        let orchestration = HashMap::from([(
            "checks".to_string(),
            HashSet::from([app_checks, lib_checks.clone()]),
        )]);

        let result = super::retain_strict_task_graph(engine, &pkg_graph, selected, &orchestration);
        let remaining: HashSet<_> = result.task_ids().cloned().collect();

        assert_eq!(remaining, HashSet::from([lib_checks, lib_package_types]));
    }

    #[tokio::test]
    async fn strict_orchestration_preserves_fully_scriptless_graph() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        let pkg_graph = make_pkg_graph(root, &["app", "lib"]).await;

        let app_topo = TaskId::new("app", "topo");
        let lib_topo = TaskId::new("lib", "topo");
        let engine = make_engine(
            &[
                (app_topo.clone(), TaskDefinition::default()),
                (lib_topo.clone(), TaskDefinition::default()),
            ],
            &[(app_topo.clone(), lib_topo.clone())],
        );
        let selected = HashSet::from([app_topo.clone(), lib_topo.clone()]);
        let orchestration = HashMap::from([("topo".to_string(), selected.clone())]);

        let result = super::retain_strict_task_graph(engine, &pkg_graph, selected, &orchestration);
        let remaining: HashSet<_> = result.task_ids().cloned().collect();

        assert_eq!(remaining, HashSet::from([app_topo, lib_topo]));
    }

    #[tokio::test]
    async fn strict_orchestration_filter_drops_selected_dead_branch() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        let pkg_graph = make_pkg_graph(root, &["app", "lib"]).await;

        let app_checks = TaskId::new("app", "checks");
        let app_package_types = TaskId::new("app", "package:types");
        let lib_checks = TaskId::new("lib", "checks");
        let lib_package_types = TaskId::new("lib", "package:types");
        let engine = make_engine(
            &[
                (app_checks.clone(), TaskDefinition::default()),
                (app_package_types.clone(), TaskDefinition::default()),
                (lib_checks.clone(), TaskDefinition::default()),
                (lib_package_types.clone(), command_def()),
            ],
            &[
                (app_checks.clone(), app_package_types),
                (lib_checks.clone(), lib_package_types),
            ],
        );
        let selected = HashSet::from([app_checks.clone()]);
        let orchestration = HashMap::from([(
            "checks".to_string(),
            HashSet::from([app_checks, lib_checks]),
        )]);

        let result = super::retain_strict_task_graph(engine, &pkg_graph, selected, &orchestration);

        assert!(result.task_ids().next().is_none());
    }

    #[tokio::test]
    async fn orchestration_branch_handles_converging_dependency_dag() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        let pkg_graph = make_pkg_graph(root, &["app"]).await;

        let entrypoint = TaskId::new("app", "entrypoint");
        let layers: Vec<Vec<_>> = (0..64)
            .map(|layer| {
                (0..2)
                    .map(|node| TaskId::new("app", &format!("layer-{layer}-{node}")).into_owned())
                    .collect()
            })
            .collect();
        let mut tasks = vec![(entrypoint.clone(), TaskDefinition::default())];
        for (layer, task_ids) in layers.iter().enumerate() {
            tasks.extend(task_ids.iter().cloned().map(|task_id| {
                let definition = if layer == layers.len() - 1 {
                    command_def()
                } else {
                    TaskDefinition::default()
                };
                (task_id, definition)
            }));
        }

        let mut edges = Vec::new();
        edges.extend(
            layers[0]
                .iter()
                .cloned()
                .map(|dependency| (entrypoint.clone(), dependency)),
        );
        for adjacent_layers in layers.windows(2) {
            for task_id in &adjacent_layers[0] {
                edges.extend(
                    adjacent_layers[1]
                        .iter()
                        .cloned()
                        .map(|dependency| (task_id.clone(), dependency)),
                );
            }
        }
        let engine = make_engine(&tasks, &edges);
        let mut reaches_command = HashMap::new();
        let mut visited = HashSet::new();
        let mut retained = HashSet::new();

        super::collect_orchestration_branch(
            &engine,
            &pkg_graph,
            &entrypoint,
            &mut reaches_command,
            &mut visited,
            &mut retained,
        );

        assert_eq!(retained.len(), tasks.len());
        assert!(reaches_command.len() <= tasks.len());
    }

    /// `--filter=web...` should pick up cross-package task deps.
    ///
    /// web#build -> schema#gen is a task dependency but web has no
    /// package-level dep on schema. The filter should include schema#gen.
    #[tokio::test]
    async fn include_dependencies_traverses_task_graph() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        let _pkg_graph = make_pkg_graph(root, &["web", "schema"]).await;

        let web_build = TaskId::new("web", "build");
        let schema_gen = TaskId::new("schema", "gen");

        let engine = make_engine(
            &[
                (web_build.clone(), TaskDefinition::default()),
                (schema_gen.clone(), TaskDefinition::default()),
            ],
            // web#build depends on schema#gen (task dep, not package dep)
            &[(web_build.clone(), schema_gen.clone())],
        );

        let matching_packages: HashSet<_> = ["web"].iter().map(|s| PackageName::from(*s)).collect();
        let web_tasks = engine.task_ids_for_packages(&matching_packages);
        assert!(web_tasks.contains(&web_build));
        assert!(!web_tasks.contains(&schema_gen));

        // include_dependencies should traverse the task graph
        let mut all_tasks = engine.collect_task_dependencies(&web_tasks);
        all_tasks.extend(web_tasks);
        assert!(all_tasks.contains(&web_build));
        assert!(all_tasks.contains(&schema_gen));
    }

    /// `--filter=...schema` should pick up task-graph dependents.
    #[tokio::test]
    async fn include_dependents_traverses_task_graph() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        let _pkg_graph = make_pkg_graph(root, &["web", "schema"]).await;

        let web_build = TaskId::new("web", "build");
        let schema_gen = TaskId::new("schema", "gen");

        let engine = make_engine(
            &[
                (web_build.clone(), TaskDefinition::default()),
                (schema_gen.clone(), TaskDefinition::default()),
            ],
            &[(web_build.clone(), schema_gen.clone())],
        );

        let matching_packages: HashSet<_> =
            ["schema"].iter().map(|s| PackageName::from(*s)).collect();
        let schema_tasks = engine.task_ids_for_packages(&matching_packages);

        let mut all_tasks = engine.collect_task_dependents(&schema_tasks);
        all_tasks.extend(schema_tasks);
        assert!(all_tasks.contains(&web_build));
        assert!(all_tasks.contains(&schema_gen));
    }

    /// Task input matching: a task with $TURBO_ROOT$ inputs should be
    /// detectable through engine-level matching.
    #[tokio::test]
    async fn task_inputs_matching_via_engine() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        let pkg_graph = make_pkg_graph(root, &["lib-a"]).await;

        let a_build = TaskId::new("lib-a", "build");
        // ../../config.txt is the $TURBO_ROOT$ expansion for packages/lib-a
        let engine = make_engine(
            &[(
                a_build.clone(),
                def_with_inputs(&["../../config.txt"], true),
            )],
            &[],
        );

        let changed: HashSet<AnchoredSystemPathBuf> = ["config.txt"]
            .iter()
            .map(|f| AnchoredSystemPathBuf::from_raw(f).unwrap())
            .collect();

        let affected = turborepo_task_graph::match_tasks_against_changed_files(
            &engine,
            &pkg_graph,
            &turborepo_types::TaskInputChanges::from_tracked(changed),
        )
        .unwrap();
        assert!(
            affected.contains_key(&a_build),
            "task with $TURBO_ROOT$ input should match root file change"
        );
    }

    /// resolve_selector_to_tasks with a name-only selector returns
    /// only the matching package's tasks.
    #[tokio::test]
    async fn selector_name_only() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        let pkg_graph = make_pkg_graph(root, &["web", "api"]).await;
        let scm = turborepo_scm::SCM::new(root);

        let web_build = TaskId::new("web", "build");
        let api_build = TaskId::new("api", "build");

        let engine = make_engine(
            &[
                (web_build.clone(), TaskDefinition::default()),
                (api_build.clone(), TaskDefinition::default()),
            ],
            &[],
        );

        let selector = turborepo_scope::TargetSelector {
            name_pattern: "web".to_string(),
            ..Default::default()
        };

        let tasks = super::resolve_selector_to_tasks(
            &engine,
            &selector,
            &pkg_graph,
            &scm,
            root,
            None,
            &super::TaskSelectorContext {
                managed_setup: false,
                global_deps: &[],
                package_has_tag: &|_, _| false,
                package_selections: &HashMap::new(),
            },
        )
        .unwrap();

        assert!(tasks.contains(&web_build));
        assert!(!tasks.contains(&api_build));
    }

    /// resolve_selector_to_tasks with include_dependencies traverses
    /// the task graph, not the package graph.
    #[tokio::test]
    async fn selector_include_dependencies_uses_task_graph() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        // web has no package dep on schema
        let pkg_graph = make_pkg_graph(root, &["web", "schema"]).await;
        let scm = turborepo_scm::SCM::new(root);

        let web_build = TaskId::new("web", "build");
        let schema_gen = TaskId::new("schema", "gen");

        let engine = make_engine(
            &[
                (web_build.clone(), TaskDefinition::default()),
                (schema_gen.clone(), TaskDefinition::default()),
            ],
            // Task dep: web#build -> schema#gen
            &[(web_build.clone(), schema_gen.clone())],
        );

        let selector = turborepo_scope::TargetSelector {
            name_pattern: "web".to_string(),
            include_dependencies: true,
            ..Default::default()
        };

        let tasks = super::resolve_selector_to_tasks(
            &engine,
            &selector,
            &pkg_graph,
            &scm,
            root,
            None,
            &super::TaskSelectorContext {
                managed_setup: false,
                global_deps: &[],
                package_has_tag: &|_, _| false,
                package_selections: &HashMap::new(),
            },
        )
        .unwrap();

        assert!(
            tasks.contains(&web_build),
            "web#build should be included: {tasks:?}"
        );
        assert!(
            tasks.contains(&schema_gen),
            "schema#gen should be included via task graph traversal: {tasks:?}"
        );
    }

    #[tokio::test]
    async fn plain_filter_drops_missing_requested_task_and_implicit_dependencies() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        let pkg_graph = make_pkg_graph(root, &["web"]).await;
        let scm = turborepo_scm::SCM::new(root);

        let web_test = TaskId::new("web", "test");
        let web_build = TaskId::new("web", "build");
        let engine = make_engine(
            &[
                (web_test.clone(), TaskDefinition::default()),
                (web_build.clone(), TaskDefinition::default()),
            ],
            &[(web_test.clone(), web_build.clone())],
        );
        let entrypoints = HashSet::from([web_test.clone()]);
        let excluded_entrypoints = HashSet::from([web_test]);
        let always_include = HashSet::new();
        let selector = turborepo_scope::TargetSelector {
            name_pattern: "web".to_string(),
            ..Default::default()
        };

        let result = super::filter_engine_to_tasks_with_inclusions(
            engine,
            &[selector],
            super::TaskFilterConstraints {
                affected: None,
                always_include: &always_include,
                entrypoints: Some(&entrypoints),
                excluded_entrypoints: &excluded_entrypoints,
                orchestration_entrypoints: None,
            },
            &pkg_graph,
            &scm,
            root,
            &[],
        )
        .unwrap();

        assert!(result.task_ids().next().is_none());
    }

    #[tokio::test]
    async fn dependency_filter_keeps_tasks_beyond_missing_requested_task() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        let pkg_graph = make_pkg_graph(root, &["web"]).await;
        let scm = turborepo_scm::SCM::new(root);

        let web_test = TaskId::new("web", "test");
        let web_build = TaskId::new("web", "build");
        let engine = make_engine(
            &[
                (web_test.clone(), TaskDefinition::default()),
                (web_build.clone(), TaskDefinition::default()),
            ],
            &[(web_test.clone(), web_build.clone())],
        );
        let entrypoints = HashSet::from([web_test.clone()]);
        let excluded_entrypoints = HashSet::from([web_test]);
        let always_include = HashSet::new();
        let selector = turborepo_scope::TargetSelector {
            name_pattern: "web".to_string(),
            include_dependencies: true,
            ..Default::default()
        };

        let result = super::filter_engine_to_tasks_with_inclusions(
            engine,
            &[selector],
            super::TaskFilterConstraints {
                affected: None,
                always_include: &always_include,
                entrypoints: Some(&entrypoints),
                excluded_entrypoints: &excluded_entrypoints,
                orchestration_entrypoints: None,
            },
            &pkg_graph,
            &scm,
            root,
            &[],
        )
        .unwrap();
        let remaining: HashSet<_> = result.task_ids().cloned().collect();

        assert_eq!(remaining, HashSet::from([web_build]));
    }

    /// resolve_selector_to_tasks with include_dependents traverses
    /// the task graph backwards.
    #[tokio::test]
    async fn selector_include_dependents_uses_task_graph() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        let pkg_graph = make_pkg_graph(root, &["web", "schema"]).await;
        let scm = turborepo_scm::SCM::new(root);

        let web_build = TaskId::new("web", "build");
        let schema_gen = TaskId::new("schema", "gen");

        let engine = make_engine(
            &[
                (web_build.clone(), TaskDefinition::default()),
                (schema_gen.clone(), TaskDefinition::default()),
            ],
            &[(web_build.clone(), schema_gen.clone())],
        );

        let selector = turborepo_scope::TargetSelector {
            name_pattern: "schema".to_string(),
            include_dependents: true,
            ..Default::default()
        };

        let tasks = super::resolve_selector_to_tasks(
            &engine,
            &selector,
            &pkg_graph,
            &scm,
            root,
            None,
            &super::TaskSelectorContext {
                managed_setup: false,
                global_deps: &[],
                package_has_tag: &|_, _| false,
                package_selections: &HashMap::new(),
            },
        )
        .unwrap();

        assert!(
            tasks.contains(&schema_gen),
            "schema#gen should be included: {tasks:?}"
        );
        assert!(
            tasks.contains(&web_build),
            "web#build should be included as a task-level dependent: {tasks:?}"
        );
    }

    /// Regression: filtering to a specific package must NOT pull in
    /// dependent tasks after selector resolution. The engine pruning
    /// should only expand to transitive dependencies (upstream), not
    /// dependents (downstream).
    #[tokio::test]
    async fn filter_does_not_include_dependents() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        let pkg_graph = make_pkg_graph(root, &["ui", "app"]).await;
        let scm = turborepo_scm::SCM::new(root);

        let ui_build = TaskId::new("ui", "build");
        let app_build = TaskId::new("app", "build");

        // app#build depends on ui#build
        let engine = make_engine(
            &[
                (ui_build.clone(), TaskDefinition::default()),
                (app_build.clone(), TaskDefinition::default()),
            ],
            &[(app_build.clone(), ui_build.clone())],
        );

        let selector = turborepo_scope::TargetSelector {
            name_pattern: "ui".to_string(),
            ..Default::default()
        };

        let result =
            super::filter_engine_to_tasks(engine, &[selector], None, &pkg_graph, &scm, root, &[])
                .unwrap();

        let remaining: HashSet<_> = result.task_ids().cloned().collect();
        assert!(
            remaining.contains(&ui_build),
            "ui#build should be retained: {remaining:?}"
        );
        assert!(
            !remaining.contains(&app_build),
            "app#build should NOT be pulled in as a dependent: {remaining:?}"
        );
    }

    /// Include selector + affected constraint → only tasks matching both.
    ///
    /// TaskGraph: ui#build, app#build (app depends on ui).
    /// Selector: name=ui (selects ui#build, engine retains ui#build).
    /// Affected: {app#build} (only app is affected).
    /// Result: empty — ui#build is selected by filter but not affected.
    #[tokio::test]
    async fn affected_constraint_intersects_with_include() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        let pkg_graph = make_pkg_graph(root, &["ui", "app"]).await;
        let scm = turborepo_scm::SCM::new(root);

        let ui_build = TaskId::new("ui", "build");
        let app_build = TaskId::new("app", "build");

        let engine = make_engine(
            &[
                (ui_build.clone(), TaskDefinition::default()),
                (app_build.clone(), TaskDefinition::default()),
            ],
            &[(app_build.clone(), ui_build.clone())],
        );

        let selector = turborepo_scope::TargetSelector {
            name_pattern: "ui".to_string(),
            ..Default::default()
        };

        let affected: HashSet<TaskId<'static>> = [app_build.clone()].into_iter().collect();

        let result = super::filter_engine_to_tasks(
            engine,
            &[selector],
            Some(&affected),
            &pkg_graph,
            &scm,
            root,
            &[],
        )
        .unwrap();

        let remaining: HashSet<_> = result.task_ids().cloned().collect();
        assert!(
            !remaining.contains(&ui_build),
            "ui#build is not affected and should be excluded: {remaining:?}"
        );
    }

    /// Exclude selector + affected constraint → affected minus excluded.
    ///
    /// TaskGraph: ui#build, app#build, lib#build (no edges between them).
    /// Selector: exclude ui.
    /// Affected: {ui#build, app#build}.
    /// Result: {app#build} — ui is excluded, lib is not affected.
    #[tokio::test]
    async fn affected_constraint_with_exclude_selector() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        let pkg_graph = make_pkg_graph(root, &["ui", "app", "lib"]).await;
        let scm = turborepo_scm::SCM::new(root);

        let ui_build = TaskId::new("ui", "build");
        let app_build = TaskId::new("app", "build");
        let lib_build = TaskId::new("lib", "build");

        // No dependency edges — tasks are independent
        let engine = make_engine(
            &[
                (ui_build.clone(), TaskDefinition::default()),
                (app_build.clone(), TaskDefinition::default()),
                (lib_build.clone(), TaskDefinition::default()),
            ],
            &[],
        );

        let exclude_selector = turborepo_scope::TargetSelector {
            name_pattern: "ui".to_string(),
            exclude: true,
            ..Default::default()
        };

        let affected: HashSet<TaskId<'static>> =
            [ui_build.clone(), app_build.clone()].into_iter().collect();

        let result = super::filter_engine_to_tasks(
            engine,
            &[exclude_selector],
            Some(&affected),
            &pkg_graph,
            &scm,
            root,
            &[],
        )
        .unwrap();

        let remaining: HashSet<_> = result.task_ids().cloned().collect();
        assert!(
            remaining.contains(&app_build),
            "app#build is affected and not excluded: {remaining:?}"
        );
        assert!(
            !remaining.contains(&ui_build),
            "ui#build should be excluded: {remaining:?}"
        );
        assert!(
            !remaining.contains(&lib_build),
            "lib#build is not affected: {remaining:?}"
        );
    }

    /// Empty selectors + affected constraint → only affected tasks survive.
    ///
    /// TaskGraph: ui#build, app#build, lib#build.
    /// Selectors: none.
    /// Affected: {app#build}.
    /// Result: {app#build} (plus ui#build as a transitive dep for execution).
    #[tokio::test]
    async fn affected_constraint_with_empty_selectors() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        let pkg_graph = make_pkg_graph(root, &["ui", "app", "lib"]).await;
        let scm = turborepo_scm::SCM::new(root);

        let ui_build = TaskId::new("ui", "build");
        let app_build = TaskId::new("app", "build");
        let lib_build = TaskId::new("lib", "build");

        // app depends on ui
        let engine = make_engine(
            &[
                (ui_build.clone(), TaskDefinition::default()),
                (app_build.clone(), TaskDefinition::default()),
                (lib_build.clone(), TaskDefinition::default()),
            ],
            &[(app_build.clone(), ui_build.clone())],
        );

        let affected: HashSet<TaskId<'static>> = [app_build.clone()].into_iter().collect();

        let result = super::filter_engine_to_tasks(
            engine,
            &[],
            Some(&affected),
            &pkg_graph,
            &scm,
            root,
            &[],
        )
        .unwrap();

        let remaining: HashSet<_> = result.task_ids().cloned().collect();
        assert!(
            remaining.contains(&app_build),
            "app#build is affected: {remaining:?}"
        );
        assert!(
            remaining.contains(&ui_build),
            "ui#build should be retained as a transitive dependency of app#build: {remaining:?}"
        );
        assert!(
            !remaining.contains(&lib_build),
            "lib#build is not affected and not a dependency: {remaining:?}"
        );
    }

    /// A task with $TURBO_ROOT$ inputs should survive filtering when
    /// the affected constraint includes it (simulating a root-level file
    /// change detected by git-range resolution).
    ///
    /// This tests the integration path: affected_constraint intersection
    /// with name selector → retain_filtered_tasks preserves the task +
    /// its transitive dependencies.
    #[tokio::test]
    async fn turbo_root_task_survives_filter_with_affected_constraint() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        let pkg_graph = make_pkg_graph(root, &["lib-a", "lib-b"]).await;
        let scm = turborepo_scm::SCM::new(root);

        let a_build = TaskId::new("lib-a", "build");
        let b_build = TaskId::new("lib-b", "build");

        // lib-a has $TURBO_ROOT$ inputs (expanded to ../../config.txt).
        // lib-b has default inputs.
        let engine = make_engine(
            &[
                (
                    a_build.clone(),
                    def_with_inputs(&["../../config.txt"], true),
                ),
                (b_build.clone(), TaskDefinition::default()),
            ],
            &[],
        );

        // Simulate git-range resolution finding that only lib-a#build
        // is affected (its $TURBO_ROOT$ input matched a changed root file).
        let affected: HashSet<TaskId<'static>> = [a_build.clone()].into_iter().collect();

        // Filter to lib-a + affected constraint.
        let selector = turborepo_scope::TargetSelector {
            name_pattern: "lib-a".to_string(),
            ..Default::default()
        };

        let result = super::filter_engine_to_tasks(
            engine,
            &[selector],
            Some(&affected),
            &pkg_graph,
            &scm,
            root,
            &[],
        )
        .unwrap();

        let remaining: HashSet<_> = result.task_ids().cloned().collect();
        assert!(
            remaining.contains(&a_build),
            "lib-a#build should survive: matched by name AND affected via $TURBO_ROOT$ input: \
             {remaining:?}"
        );
        assert!(
            !remaining.contains(&b_build),
            "lib-b#build should be excluded: not in filter scope: {remaining:?}"
        );
    }

    /// When affected_constraint excludes a task whose $TURBO_ROOT$ input
    /// didn't match, the filter should respect that even if the name
    /// selector would include it.
    #[tokio::test]
    async fn turbo_root_task_excluded_when_not_affected() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        let pkg_graph = make_pkg_graph(root, &["lib-a", "lib-b"]).await;
        let scm = turborepo_scm::SCM::new(root);

        let a_build = TaskId::new("lib-a", "build");
        let b_build = TaskId::new("lib-b", "build");

        let engine = make_engine(
            &[
                (
                    a_build.clone(),
                    def_with_inputs(&["../../config.txt"], true),
                ),
                (b_build.clone(), TaskDefinition::default()),
            ],
            &[],
        );

        // Simulate: only lib-b is affected (a source file in lib-b changed).
        // lib-a's $TURBO_ROOT$ input did NOT match.
        let affected: HashSet<TaskId<'static>> = [b_build.clone()].into_iter().collect();

        // Filter to lib-a, but affected says lib-a isn't affected.
        let selector = turborepo_scope::TargetSelector {
            name_pattern: "lib-a".to_string(),
            ..Default::default()
        };

        let result = super::filter_engine_to_tasks(
            engine,
            &[selector],
            Some(&affected),
            &pkg_graph,
            &scm,
            root,
            &[],
        )
        .unwrap();

        let remaining: HashSet<_> = result.task_ids().cloned().collect();
        assert!(
            remaining.is_empty(),
            "no tasks should survive: lib-a matches name but not affected: {remaining:?}"
        );
    }

    /// exclude_self with include_dependencies should include deps but
    /// not the matched package's own tasks.
    #[tokio::test]
    async fn selector_exclude_self_with_dependencies() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        let pkg_graph = make_pkg_graph(root, &["web", "schema"]).await;
        let scm = turborepo_scm::SCM::new(root);

        let web_build = TaskId::new("web", "build");
        let schema_gen = TaskId::new("schema", "gen");

        let engine = make_engine(
            &[
                (web_build.clone(), TaskDefinition::default()),
                (schema_gen.clone(), TaskDefinition::default()),
            ],
            &[(web_build.clone(), schema_gen.clone())],
        );

        // ^web... — web's deps but not web itself
        let selector = turborepo_scope::TargetSelector {
            name_pattern: "web".to_string(),
            include_dependencies: true,
            exclude_self: true,
            ..Default::default()
        };

        let tasks = super::resolve_selector_to_tasks(
            &engine,
            &selector,
            &pkg_graph,
            &scm,
            root,
            None,
            &super::TaskSelectorContext {
                managed_setup: false,
                global_deps: &[],
                package_has_tag: &|_, _| false,
                package_selections: &HashMap::new(),
            },
        )
        .unwrap();

        assert!(
            !tasks.contains(&web_build),
            "web#build should be excluded by exclude_self: {tasks:?}"
        );
        assert!(
            tasks.contains(&schema_gen),
            "schema#gen should still be included as a dep: {tasks:?}"
        );
    }

    /// Glob name pattern should match multiple packages.
    #[tokio::test]
    async fn selector_glob_name_pattern() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        let pkg_graph = make_pkg_graph(root, &["lib-a", "lib-b", "app"]).await;
        let scm = turborepo_scm::SCM::new(root);

        let a_build = TaskId::new("lib-a", "build");
        let b_build = TaskId::new("lib-b", "build");
        let app_build = TaskId::new("app", "build");

        let engine = make_engine(
            &[
                (a_build.clone(), TaskDefinition::default()),
                (b_build.clone(), TaskDefinition::default()),
                (app_build.clone(), TaskDefinition::default()),
            ],
            &[],
        );

        let selector = turborepo_scope::TargetSelector {
            name_pattern: "lib-*".to_string(),
            ..Default::default()
        };

        let tasks = super::resolve_selector_to_tasks(
            &engine,
            &selector,
            &pkg_graph,
            &scm,
            root,
            None,
            &super::TaskSelectorContext {
                managed_setup: false,
                global_deps: &[],
                package_has_tag: &|_, _| false,
                package_selections: &HashMap::new(),
            },
        )
        .unwrap();

        assert!(
            tasks.contains(&a_build),
            "lib-a#build should match: {tasks:?}"
        );
        assert!(
            tasks.contains(&b_build),
            "lib-b#build should match: {tasks:?}"
        );
        assert!(
            !tasks.contains(&app_build),
            "app#build should not match lib-* glob: {tasks:?}"
        );
    }

    #[tokio::test]
    async fn cargo_task_level_filter_respects_command_entrypoints() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        let pkg_graph = make_cargo_task_pkg_graph(root).await;
        let acme_test = TaskId::new("acme", "test");
        let app_test = TaskId::new("app", "test");
        let lib_test = TaskId::new("lib-a", "test");
        let engine = make_engine(
            &[
                (acme_test.clone(), TaskDefinition::default()),
                (app_test.clone(), TaskDefinition::default()),
                (lib_test.clone(), TaskDefinition::default()),
            ],
            &[(app_test.clone(), lib_test.clone())],
        );
        let entrypoints = HashSet::from([acme_test.clone(), app_test.clone(), lib_test.clone()]);
        let excluded_entrypoints = HashSet::from([acme_test.clone()]);
        let always_include = HashSet::new();
        let changed_files = fixed_changed_files(&[]);
        let selector: TargetSelector = "...lib-a".parse().unwrap();

        let result = filter_cargo_task_graph(
            engine,
            &[selector],
            &pkg_graph,
            &changed_files,
            root,
            &always_include,
            Some(&entrypoints),
            &excluded_entrypoints,
        );
        let selected: HashSet<_> = result.task_ids().cloned().collect();

        assert!(
            selected.contains(&lib_test),
            "member test is selected: {selected:?}"
        );
        assert!(
            selected.contains(&app_test),
            "task dependent is retained: {selected:?}"
        );
        assert!(
            !selected.contains(&acme_test),
            "workspace aggregate is not a selected entrypoint: {selected:?}"
        );
    }

    /// Regression: dependent expansion must start from the tasks the git range
    /// matched, not from the requested entrypoints that survive restricting
    /// them. Requesting `test` with `--filter=...[main]` while only `build`'s
    /// inputs changed has to select the unchanged `test` task.
    #[tokio::test]
    async fn git_range_dependents_reach_requested_task_through_changed_dependency() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        let pkg_graph = make_pkg_graph(root, &["app"]).await;
        let app_build = TaskId::new("app", "build");
        let app_test = TaskId::new("app", "test");
        let engine = make_engine(
            &[
                (app_build.clone(), def_with_inputs(&["src/**"], false)),
                (app_test.clone(), def_with_inputs(&["tests/**"], false)),
            ],
            &[(app_test.clone(), app_build.clone())],
        );
        // A source-only change touches `build`'s inputs and nothing of `test`'s.
        let changed_files = fixed_changed_files(&["packages/app/src/index.ts"]);
        let selector: TargetSelector = "...[main]".parse().unwrap();
        let entrypoints = HashSet::from([app_test.clone()]);
        let empty = HashSet::new();

        let result = filter_cargo_task_graph(
            engine,
            &[selector],
            &pkg_graph,
            &changed_files,
            root,
            &empty,
            Some(&entrypoints),
            &empty,
        );
        let selected: HashSet<_> = result.task_ids().cloned().collect();

        assert!(
            selected.contains(&app_test),
            "the requested test task is selected through its changed dependency: {selected:?}"
        );
    }

    /// Regression: a changed task outside the requested entrypoints may seed
    /// dependent expansion, but it must not itself become a command entrypoint.
    #[tokio::test]
    async fn git_range_dependents_do_not_select_unrequested_changed_tasks() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        let pkg_graph = make_pkg_graph(root, &["app"]).await;
        let app_build = TaskId::new("app", "build");
        let app_test = TaskId::new("app", "test");
        let engine = make_engine(
            &[
                (app_build.clone(), def_with_inputs(&["src/**"], false)),
                (app_test.clone(), def_with_inputs(&["tests/**"], false)),
            ],
            &[],
        );
        // Only `build`'s inputs changed, and no requested task depends on it.
        let changed_files = fixed_changed_files(&["packages/app/src/index.ts"]);
        let selector: TargetSelector = "...[main]".parse().unwrap();
        let entrypoints = HashSet::from([app_test]);
        let empty = HashSet::new();

        let result = filter_cargo_task_graph(
            engine,
            &[selector],
            &pkg_graph,
            &changed_files,
            root,
            &empty,
            Some(&entrypoints),
            &empty,
        );
        let selected: HashSet<_> = result.task_ids().cloned().collect();

        assert!(
            selected.is_empty(),
            "unrequested changed tasks must not become command entrypoints: {selected:?}"
        );
    }

    /// Regression: dependent traversal can reach a requested task through an
    /// unrequested changed task without selecting the changed task itself.
    #[tokio::test]
    async fn git_range_dependents_select_only_requested_entrypoints_from_matched_seeds() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        let pkg_graph = make_pkg_graph(root, &["app"]).await;
        let app_build = TaskId::new("app", "build");
        let app_test = TaskId::new("app", "test");
        let engine = make_engine(
            &[
                (app_build.clone(), def_with_inputs(&["src/**"], false)),
                (app_test.clone(), def_with_inputs(&["tests/**"], false)),
            ],
            &[(app_test.clone(), app_build.clone())],
        );
        let changed_files = fixed_changed_files(&["packages/app/src/index.ts"]);
        let selector: TargetSelector = "...[main]".parse().unwrap();
        let entrypoints = HashSet::from([app_test.clone()]);
        let context = super::TaskSelectorContext {
            managed_setup: false,
            global_deps: &[],
            package_has_tag: &|_, _| false,
            package_selections: &HashMap::new(),
        };

        let selected = super::resolve_selector_to_tasks(
            &engine,
            &selector,
            &pkg_graph,
            &changed_files,
            root,
            Some(&entrypoints),
            &context,
        )
        .unwrap();

        assert_eq!(selected, HashSet::from([app_test]));
    }

    /// Regression: unrequested dependent tasks on the path from a changed seed
    /// to a requested entrypoint must not be selected as command entrypoints.
    #[tokio::test]
    async fn git_range_dependents_keep_unrequested_intermediate_tasks_out() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        let pkg_graph = make_pkg_graph(root, &["app"]).await;
        let app_prepare = TaskId::new("app", "prepare");
        let app_build = TaskId::new("app", "build");
        let app_test = TaskId::new("app", "test");
        let engine = make_engine(
            &[
                (app_prepare.clone(), def_with_inputs(&["src/**"], false)),
                (app_build.clone(), TaskDefinition::default()),
                (app_test.clone(), def_with_inputs(&["tests/**"], false)),
            ],
            &[
                (app_build.clone(), app_prepare.clone()),
                (app_test.clone(), app_build.clone()),
            ],
        );
        let changed_files = fixed_changed_files(&["packages/app/src/index.ts"]);
        let selector: TargetSelector = "...[main]".parse().unwrap();
        let entrypoints = HashSet::from([app_test.clone()]);
        let context = super::TaskSelectorContext {
            managed_setup: false,
            global_deps: &[],
            package_has_tag: &|_, _| false,
            package_selections: &HashMap::new(),
        };

        let selected = super::resolve_selector_to_tasks(
            &engine,
            &selector,
            &pkg_graph,
            &changed_files,
            root,
            Some(&entrypoints),
            &context,
        )
        .unwrap();

        assert_eq!(
            selected,
            HashSet::from([app_test]),
            "unrequested intermediate dependents must not be selected: {selected:?}"
        );
    }

    /// Regression: an unrequested intermediate dependent is not selected when
    /// no requested entrypoint depends on the changed seed.
    #[tokio::test]
    async fn git_range_dependents_select_no_unrequested_build_for_absent_test() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        let pkg_graph = make_pkg_graph(root, &["docs", "web"]).await;
        let docs_build = TaskId::new("docs", "build");
        let docs_prepare = TaskId::new("docs", "prepare");
        let web_test = TaskId::new("web", "test");
        let engine = make_engine(
            &[
                (docs_prepare.clone(), def_with_inputs(&["src/**"], false)),
                (docs_build.clone(), TaskDefinition::default()),
                (web_test.clone(), def_with_inputs(&["tests/**"], false)),
            ],
            &[(docs_build.clone(), docs_prepare.clone())],
        );
        let changed_files = fixed_changed_files(&["packages/docs/src/index.ts"]);
        let selector: TargetSelector = "...[main]".parse().unwrap();
        let entrypoints = HashSet::from([web_test]);
        let context = super::TaskSelectorContext {
            managed_setup: false,
            global_deps: &[],
            package_has_tag: &|_, _| false,
            package_selections: &HashMap::new(),
        };

        let selected = super::resolve_selector_to_tasks(
            &engine,
            &selector,
            &pkg_graph,
            &changed_files,
            root,
            Some(&entrypoints),
            &context,
        )
        .unwrap();

        assert!(
            selected.is_empty(),
            "an unrequested intermediate build must not become a command entrypoint: {selected:?}"
        );
    }

    #[tokio::test]
    async fn git_range_dependencies_do_not_select_unrequested_tasks() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        let pkg_graph = make_pkg_graph(root, &["app", "lib"]).await;
        let app_build = TaskId::new("app", "build");
        let app_test = TaskId::new("app", "test");
        let lib_build = TaskId::new("lib", "build");
        let engine = make_engine(
            &[
                (app_build.clone(), def_with_inputs(&["src/**"], false)),
                (app_test.clone(), def_with_inputs(&["tests/**"], false)),
                (lib_build.clone(), def_with_inputs(&["src/**"], false)),
            ],
            &[
                (app_test.clone(), app_build.clone()),
                (app_build.clone(), lib_build),
            ],
        );
        // A source-only change touches `build`'s inputs and nothing of `test`'s.
        let changed_files = fixed_changed_files(&["packages/app/src/index.ts"]);
        let selector: TargetSelector = "[main]...".parse().unwrap();
        let entrypoints = HashSet::from([app_test]);
        let empty = HashSet::new();

        let result = filter_cargo_task_graph(
            engine,
            &[selector],
            &pkg_graph,
            &changed_files,
            root,
            &empty,
            Some(&entrypoints),
            &empty,
        );
        let selected: HashSet<_> = result.task_ids().cloned().collect();

        assert!(
            selected.is_empty(),
            "dependency expansion keeps its requested scope: {selected:?}"
        );
    }

    #[tokio::test]
    async fn cargo_task_filter_retains_excluded_with_sibling() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        let pkg_graph = make_cargo_task_pkg_graph(root).await;
        let app_test = TaskId::new("app", "test");
        let acme_test = TaskId::new("acme", "test");
        let lib_test = TaskId::new("lib-a", "test");
        let engine = make_engine(
            &[
                (app_test.clone(), def_with_siblings(&["acme#test"])),
                (acme_test.clone(), TaskDefinition::default()),
                (lib_test.clone(), TaskDefinition::default()),
            ],
            &[],
        );
        let selector = TargetSelector {
            name_pattern: "app".to_string(),
            ..Default::default()
        };
        let empty = HashSet::new();
        let changed_files = fixed_changed_files(&[]);

        let result = filter_cargo_task_graph(
            engine,
            &[selector],
            &pkg_graph,
            &changed_files,
            root,
            &empty,
            None,
            &empty,
        );
        let selected: HashSet<_> = result.task_ids().cloned().collect();

        assert!(selected.contains(&app_test));
        assert!(
            selected.contains(&acme_test),
            "the excluded Cargo aggregate `with` sibling is retained: {selected:?}"
        );
        assert!(!selected.contains(&lib_test));
    }

    #[tokio::test]
    async fn cargo_task_filter_closes_dependencies_and_with_siblings() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        let pkg_graph = make_cargo_task_pkg_graph(root).await;
        let app_test = TaskId::new("app", "test");
        let lib_test = TaskId::new("lib-a", "test");
        let acme_test = TaskId::new("acme", "test");
        let acme_build = TaskId::new("acme", "build");
        let lib_build = TaskId::new("lib-a", "build");
        let engine = make_engine(
            &[
                (app_test.clone(), TaskDefinition::default()),
                (lib_test.clone(), TaskDefinition::default()),
                (acme_test.clone(), def_with_siblings(&["acme#build"])),
                (acme_build.clone(), TaskDefinition::default()),
                (lib_build.clone(), TaskDefinition::default()),
            ],
            &[
                (app_test.clone(), lib_test.clone()),
                (lib_test.clone(), acme_test.clone()),
            ],
        );
        let selectors = [
            TargetSelector {
                name_pattern: "app".to_string(),
                ..Default::default()
            },
            TargetSelector {
                name_pattern: "acme".to_string(),
                ..Default::default()
            },
        ];
        // The requested entrypoints include test tasks, but the build sibling
        // must come from the `with` relationship rather than package selection.
        let entrypoints = HashSet::from([app_test.clone(), acme_test.clone()]);
        let empty = HashSet::new();
        let changed_files = fixed_changed_files(&[]);

        let result = filter_cargo_task_graph(
            engine,
            &selectors,
            &pkg_graph,
            &changed_files,
            root,
            &empty,
            Some(&entrypoints),
            &empty,
        );
        let selected: HashSet<_> = result.task_ids().cloned().collect();

        for task in [&app_test, &lib_test, &acme_test, &acme_build] {
            assert!(
                selected.contains(task),
                "dependency/`with` closure lost {task}: {selected:?}"
            );
        }
        assert!(!selected.contains(&lib_build));
    }

    #[tokio::test]
    async fn cargo_task_input_filter_uses_injected_changed_files() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        let pkg_graph = make_cargo_task_pkg_graph(root).await;
        std::fs::write(tmp.path().join("shared.txt"), "after\n").unwrap();

        let acme_test = TaskId::new("acme", "test");
        let app_test = TaskId::new("app", "test");
        let lib_test = TaskId::new("lib-a", "test");
        let engine = make_engine(
            &[
                (acme_test.clone(), def_with_inputs(&["src/**"], true)),
                (app_test.clone(), def_with_inputs(&["src/**"], true)),
                (
                    lib_test.clone(),
                    def_with_inputs(&["../../shared.txt"], true),
                ),
            ],
            &[],
        );
        let selector: TargetSelector = "[HEAD]".parse().unwrap();
        let changed_files = fixed_changed_files(&["shared.txt"]);
        let empty = HashSet::new();

        let result = filter_cargo_task_graph(
            engine,
            &[selector],
            &pkg_graph,
            &changed_files,
            root,
            &empty,
            None,
            &empty,
        );
        let selected: HashSet<_> = result.task_ids().cloned().collect();

        assert!(
            selected.contains(&lib_test),
            "root-level task input selects the Cargo member: {selected:?}"
        );
        assert!(!selected.contains(&acme_test));
        assert!(!selected.contains(&app_test));
        assert_eq!(changed_files.calls.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn qualified_cargo_tasks_do_not_expand_unqualified_scope() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        let pkg_graph = make_cargo_task_pkg_graph(root).await;
        let acme_test = TaskId::new("acme", "test");
        let app_build = TaskId::new("app", "build");
        let app_test = TaskId::new("app", "test");
        let lib_test = TaskId::new("lib-a", "test");
        let tasks = [
            (acme_test.clone(), TaskDefinition::default()),
            (app_build.clone(), TaskDefinition::default()),
            (app_test.clone(), TaskDefinition::default()),
            (lib_test.clone(), TaskDefinition::default()),
        ];
        let selector = TargetSelector {
            name_pattern: "acme".to_string(),
            ..Default::default()
        };
        let changed_files = fixed_changed_files(&[]);
        let empty = HashSet::new();

        for qualified_task in [app_build, lib_test] {
            let engine = make_engine(&tasks, &[]);
            let always_include = HashSet::from([qualified_task.clone()]);
            let result = filter_cargo_task_graph(
                engine,
                std::slice::from_ref(&selector),
                &pkg_graph,
                &changed_files,
                root,
                &always_include,
                None,
                &empty,
            );
            let selected: HashSet<_> = result.task_ids().cloned().collect();

            assert!(selected.contains(&acme_test));
            assert!(selected.contains(&qualified_task));
            assert!(
                !selected.contains(&app_test),
                "qualified Cargo tasks must not broaden unqualified selection: {selected:?}"
            );
        }
    }

    fn def_with_siblings(siblings: &[&str]) -> TaskDefinition {
        use turborepo_errors::Spanned;
        use turborepo_task_id::TaskName;

        TaskDefinition {
            with: Some(
                siblings
                    .iter()
                    .map(|s| Spanned::new(TaskName::from(*s).into_owned()))
                    .collect(),
            ),
            ..Default::default()
        }
    }

    #[test]
    fn execution_closure_alternates_dependencies_and_with_until_stable() {
        let test = TaskId::new("app", "test");
        let build = TaskId::new("app", "build");
        let sidecar = TaskId::new("app", "sidecar");
        let prepare = TaskId::new("lib", "prepare");
        let watcher = TaskId::new("lib", "watcher");
        let unrelated = TaskId::new("lib", "unrelated");
        let engine = make_engine(
            &[
                (test.clone(), TaskDefinition::default()),
                (build.clone(), def_with_siblings(&["sidecar"])),
                (sidecar.clone(), TaskDefinition::default()),
                (prepare.clone(), def_with_siblings(&["watcher"])),
                // A mixed dependency/with cycle must terminate without dropping tasks.
                (watcher.clone(), def_with_siblings(&["app#build"])),
                (unrelated.clone(), TaskDefinition::default()),
            ],
            &[
                (test.clone(), build.clone()),
                (sidecar.clone(), prepare.clone()),
            ],
        );
        let expected = HashSet::from([test.clone(), build, sidecar, prepare, watcher]);
        let closure = super::expand_dependencies_and_with(&engine, HashSet::from([test]));
        assert_eq!(closure, expected);
        assert!(!closure.contains(&unrelated));
        assert_eq!(
            super::expand_dependencies_and_with(&engine, closure.clone()),
            closure
        );
        assert!(super::expand_dependencies_and_with(&engine, HashSet::new()).is_empty());
    }

    /// expand_with_siblings should include cross-package `with` siblings.
    ///
    /// This is the core microfrontends scenario: docs#dev has
    /// `with: ["web#proxy"]` but no graph edge to web#proxy.
    #[test]
    fn expand_with_siblings_cross_package() {
        let docs_dev = TaskId::new("docs", "dev");
        let web_proxy = TaskId::new("web", "proxy");

        let engine = make_engine(
            &[
                (docs_dev.clone(), def_with_siblings(&["web#proxy"])),
                (web_proxy.clone(), TaskDefinition::default()),
            ],
            &[],
        );

        let initial: HashSet<_> = [docs_dev.clone()].into_iter().collect();
        let expanded = super::expand_with_siblings(&engine, initial);

        assert!(
            expanded.contains(&docs_dev),
            "original task should survive: {expanded:?}"
        );
        assert!(
            expanded.contains(&web_proxy),
            "with sibling web#proxy should be included: {expanded:?}"
        );
    }

    /// expand_with_siblings should handle same-package siblings
    /// (no package prefix in the `with` value).
    #[test]
    fn expand_with_siblings_same_package() {
        let web_dev = TaskId::new("web", "dev");
        let web_proxy = TaskId::new("web", "proxy");

        let engine = make_engine(
            &[
                (web_dev.clone(), def_with_siblings(&["proxy"])),
                (web_proxy.clone(), TaskDefinition::default()),
            ],
            &[],
        );

        let initial: HashSet<_> = [web_dev.clone()].into_iter().collect();
        let expanded = super::expand_with_siblings(&engine, initial);

        assert!(expanded.contains(&web_dev));
        assert!(
            expanded.contains(&web_proxy),
            "same-package with sibling should be included: {expanded:?}"
        );
    }

    /// expand_with_siblings should follow chains transitively.
    /// a has with:[b], b has with:[c] → filtering to a includes b and c.
    #[test]
    fn expand_with_siblings_transitive() {
        let a = TaskId::new("a", "dev");
        let b = TaskId::new("b", "dev");
        let c = TaskId::new("c", "dev");

        let engine = make_engine(
            &[
                (a.clone(), def_with_siblings(&["b#dev"])),
                (b.clone(), def_with_siblings(&["c#dev"])),
                (c.clone(), TaskDefinition::default()),
            ],
            &[],
        );

        let initial: HashSet<_> = [a.clone()].into_iter().collect();
        let expanded = super::expand_with_siblings(&engine, initial);

        assert_eq!(
            expanded.len(),
            3,
            "all three should be included: {expanded:?}"
        );
        assert!(expanded.contains(&a));
        assert!(expanded.contains(&b));
        assert!(expanded.contains(&c));
    }

    /// Full microfrontends scenario: filtering to a child MFE package
    /// should retain the proxy task from the parent package.
    ///
    /// Setup:
    /// - web owns microfrontends.json, has web#dev (with: web#proxy)
    /// - docs is a child MFE app, has docs#dev (with: web#proxy)
    /// - web#proxy has a dependency on mfe-pkg#build
    /// - --filter=docs should produce: docs#dev, web#proxy, mfe-pkg#build
    #[tokio::test]
    async fn filter_retains_mfe_proxy_for_child_package() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        let pkg_graph = make_pkg_graph(root, &["web", "docs", "mfe-pkg"]).await;
        let scm = turborepo_scm::SCM::new(root);

        let web_dev = TaskId::new("web", "dev");
        let docs_dev = TaskId::new("docs", "dev");
        let web_proxy = TaskId::new("web", "proxy");
        let mfe_build = TaskId::new("mfe-pkg", "build");

        let engine = make_engine(
            &[
                (web_dev.clone(), def_with_siblings(&["web#proxy"])),
                (docs_dev.clone(), def_with_siblings(&["web#proxy"])),
                (web_proxy.clone(), TaskDefinition::default()),
                (mfe_build.clone(), TaskDefinition::default()),
            ],
            // web#proxy depends on mfe-pkg#build (like @vercel/microfrontends#build)
            &[(web_proxy.clone(), mfe_build.clone())],
        );

        let selector = turborepo_scope::TargetSelector {
            name_pattern: "docs".to_string(),
            ..Default::default()
        };

        let result =
            super::filter_engine_to_tasks(engine, &[selector], None, &pkg_graph, &scm, root, &[])
                .unwrap();

        let remaining: HashSet<_> = result.task_ids().cloned().collect();
        assert!(
            remaining.contains(&docs_dev),
            "docs#dev should be retained: {remaining:?}"
        );
        assert!(
            remaining.contains(&web_proxy),
            "web#proxy should be retained via `with` expansion: {remaining:?}"
        );
        assert!(
            remaining.contains(&mfe_build),
            "mfe-pkg#build should be retained as a dependency of web#proxy: {remaining:?}"
        );
        assert!(
            !remaining.contains(&web_dev),
            "web#dev should NOT be retained (not in filter): {remaining:?}"
        );
    }

    /// Filtering to the parent MFE package should also retain the proxy.
    #[tokio::test]
    async fn filter_retains_mfe_proxy_for_parent_package() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        let pkg_graph = make_pkg_graph(root, &["web", "docs"]).await;
        let scm = turborepo_scm::SCM::new(root);

        let web_dev = TaskId::new("web", "dev");
        let docs_dev = TaskId::new("docs", "dev");
        let web_proxy = TaskId::new("web", "proxy");

        let engine = make_engine(
            &[
                (web_dev.clone(), def_with_siblings(&["web#proxy"])),
                (docs_dev.clone(), def_with_siblings(&["web#proxy"])),
                (web_proxy.clone(), TaskDefinition::default()),
            ],
            &[],
        );

        let selector = turborepo_scope::TargetSelector {
            name_pattern: "web".to_string(),
            ..Default::default()
        };

        let result =
            super::filter_engine_to_tasks(engine, &[selector], None, &pkg_graph, &scm, root, &[])
                .unwrap();

        let remaining: HashSet<_> = result.task_ids().cloned().collect();
        assert!(
            remaining.contains(&web_dev),
            "web#dev should be retained: {remaining:?}"
        );
        assert!(
            remaining.contains(&web_proxy),
            "web#proxy should be retained via `with` expansion: {remaining:?}"
        );
        assert!(
            !remaining.contains(&docs_dev),
            "docs#dev should NOT be retained (not in filter): {remaining:?}"
        );
    }
}
