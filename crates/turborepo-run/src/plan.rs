//! Task planning for one run: selection, the package graph and task graph
//! settlement loop, task filtering, and watch narrowing.
//!
//! [`SelectionStrategy`] is the resolved form of the selection future flags and
//! the run's options. Its resolver is the only place task planning reads those
//! flags, and it derives every selection boolean from the strategy.

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use turbopath::AbsoluteSystemPath;
use turborepo_engine::{Built, Engine, EngineBuilder, task_has_command, task_participates};
use turborepo_env::EnvironmentVariableMap;
use turborepo_errors::Spanned;
use turborepo_microfrontends_config::UnifiedTurboJsonLoader;
use turborepo_repository::{
    bootstrap::{EcosystemDescriptor, Registry, ecosystem_descriptors},
    change_mapper::PackageInclusionReason,
    discovery::{CachingPackageDiscovery, LocalPackageDiscovery},
    package_graph::{LazyPlan, PackageGraph, PackageName, TaskEntrypointPreference},
    repo_files::RepoFiles,
    toolchain::ToolchainId,
};
use turborepo_scm::SCM;
use turborepo_scope::{
    ChangedFilesDetector, GitChangeDetector, GitRange, Selection, TargetSelector,
    filter::ResolutionError,
};
use turborepo_task_id::{TaskId, TaskName};
use turborepo_turbo_json::{FutureFlags, TurboJson};
use turborepo_types::{FilterMode, ScopeOpts, TaskDefinition};

use crate::{Error, engine_loader::EngineTurboJsonLoader, opts::Opts, scope};

/// How a watch rerun narrows the tasks it keeps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WatchSelection {
    /// No watch narrowing is active.
    None,
    /// Narrow to the watcher's entrypoint packages.
    ByPackage,
    /// Narrow to tasks whose declared inputs include changed files.
    ByChangedFiles,
}

/// How one run selects the packages and tasks it plans.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SelectionStrategy {
    /// Package-level `--filter` and `--affected` selection.
    Packages { strict_entrypoints: bool },
    /// Task-level filtering from tag selectors or `filterUsingTasks`.
    Tasks {
        has_tag_filter: bool,
        filter_using_tasks: bool,
        affected_uses_task_inputs: bool,
        watch: WatchSelection,
        strict_entrypoints: bool,
    },
    /// Task-level `--affected` selection from `affectedUsingTaskInputs`.
    AffectedTaskInputs {
        package_scope: bool,
        watch: WatchSelection,
        strict_entrypoints: bool,
    },
    /// A watch rerun narrowed to the watcher's entrypoint packages.
    WatchByPackage { strict_entrypoints: bool },
    /// A watch rerun narrowed to tasks whose inputs changed.
    WatchByChangedFiles { strict_entrypoints: bool },
    /// Whole-graph selection with every task in the graph.
    Everything {
        watch: WatchSelection,
        strict_entrypoints: bool,
    },
}

impl SelectionStrategy {
    /// Resolves the selection mode for one run.
    pub(crate) fn resolve(
        flags: &FutureFlags,
        scope: &ScopeOpts,
        selectors: &[TargetSelector],
        has_entrypoint_packages: bool,
        has_changed_files: bool,
        add_all_tasks: bool,
    ) -> Self {
        let has_tag_filter = selectors.iter().any(|selector| selector.tag.is_some());
        let has_selectors = !selectors.is_empty();
        let has_affected = scope.affected_range.is_some();

        let use_task_level_filter =
            has_tag_filter || (flags.filter_using_tasks && (has_selectors || has_affected));
        let use_task_level_affected =
            !use_task_level_filter && has_affected && flags.affected_using_task_inputs;

        let watch = if has_changed_files && flags.watch_using_task_inputs {
            WatchSelection::ByChangedFiles
        } else if has_entrypoint_packages {
            WatchSelection::ByPackage
        } else {
            WatchSelection::None
        };

        let strict_entrypoints = flags.strict_task_entrypoint_selection;

        if use_task_level_filter {
            SelectionStrategy::Tasks {
                has_tag_filter,
                filter_using_tasks: flags.filter_using_tasks,
                affected_uses_task_inputs: flags.filter_using_tasks
                    || flags.affected_using_task_inputs,
                watch,
                strict_entrypoints,
            }
        } else if use_task_level_affected {
            SelectionStrategy::AffectedTaskInputs {
                package_scope: has_selectors || scope.pkg_inference_root.is_some(),
                watch,
                strict_entrypoints,
            }
        } else if add_all_tasks {
            SelectionStrategy::Everything {
                watch,
                strict_entrypoints,
            }
        } else {
            match watch {
                WatchSelection::ByChangedFiles => {
                    SelectionStrategy::WatchByChangedFiles { strict_entrypoints }
                }
                WatchSelection::ByPackage => {
                    SelectionStrategy::WatchByPackage { strict_entrypoints }
                }
                WatchSelection::None => SelectionStrategy::Packages { strict_entrypoints },
            }
        }
    }

    pub(crate) fn use_task_level_filter(&self) -> bool {
        matches!(self, Self::Tasks { .. })
    }

    pub(crate) fn use_task_level_affected(&self) -> bool {
        matches!(self, Self::AffectedTaskInputs { .. })
    }

    pub(crate) fn has_tag_filter(&self) -> bool {
        matches!(
            self,
            Self::Tasks {
                has_tag_filter: true,
                ..
            }
        )
    }

    pub(crate) fn filter_using_tasks(&self) -> bool {
        matches!(
            self,
            Self::Tasks {
                filter_using_tasks: true,
                ..
            }
        )
    }

    pub(crate) fn affected_uses_task_inputs(&self) -> bool {
        matches!(
            self,
            Self::Tasks {
                affected_uses_task_inputs: true,
                ..
            }
        )
    }

    pub(crate) fn has_task_level_affected_package_scope(&self) -> bool {
        matches!(
            self,
            Self::AffectedTaskInputs {
                package_scope: true,
                ..
            }
        )
    }

    pub(crate) fn watch_selection(&self) -> WatchSelection {
        match self {
            Self::Tasks { watch, .. }
            | Self::AffectedTaskInputs { watch, .. }
            | Self::Everything { watch, .. } => *watch,
            Self::WatchByPackage { .. } => WatchSelection::ByPackage,
            Self::WatchByChangedFiles { .. } => WatchSelection::ByChangedFiles,
            Self::Packages { .. } => WatchSelection::None,
        }
    }

    pub(crate) fn use_watch_task_level_filter(&self) -> bool {
        self.watch_selection() == WatchSelection::ByChangedFiles
    }

    pub(crate) fn strict_entrypoints(&self) -> bool {
        match self {
            Self::Packages { strict_entrypoints }
            | Self::Tasks {
                strict_entrypoints, ..
            }
            | Self::AffectedTaskInputs {
                strict_entrypoints, ..
            }
            | Self::WatchByPackage { strict_entrypoints }
            | Self::WatchByChangedFiles { strict_entrypoints }
            | Self::Everything {
                strict_entrypoints, ..
            } => *strict_entrypoints,
        }
    }

    pub(crate) fn needs_all_packages(&self) -> bool {
        matches!(
            self,
            Self::Tasks { .. }
                | Self::AffectedTaskInputs { .. }
                | Self::WatchByChangedFiles { .. }
                | Self::Everything { .. }
        )
    }

    pub(crate) fn needs_task_graph_for_scope(&self) -> bool {
        self.use_task_level_filter() || self.use_task_level_affected()
    }
}

pub(crate) type RunEngine = Engine<Built, TaskDefinition>;

type FilteredPackages = (
    HashMap<PackageName, PackageInclusionReason>,
    FilterMode,
    HashSet<PackageName>,
);

#[derive(Default)]
pub(crate) struct TaskEntrypointSelection {
    pub(crate) candidates: HashSet<TaskId<'static>>,
    pub(crate) selected: HashSet<TaskId<'static>>,
    pub(crate) excluded: HashSet<TaskId<'static>>,
    pub(crate) orchestration: HashMap<String, HashSet<TaskId<'static>>>,
}

struct SettledEngine {
    pkg_dep_graph: Arc<PackageGraph>,
    engine: RunEngine,
    filtered_pkgs: HashMap<PackageName, PackageInclusionReason>,
    filter_mode: FilterMode,
    unqualified_entrypoint_packages: HashSet<PackageName>,
    all_pkgs: Vec<PackageName>,
    task_level_affected_package_scope: Option<HashSet<PackageName>>,
}

struct PassEngineContext<'a> {
    root_turbo_json: &'a TurboJson,
    engine_loader: &'a EngineTurboJsonLoader<'a>,
    env_at_execution_start: &'a EnvironmentVariableMap,
    needs_all_packages: bool,
}

struct SettleInput<'a> {
    pkg_dep_graph: Arc<PackageGraph>,
    lazy_plan: Option<LazyPlan<CachingPackageDiscovery<LocalPackageDiscovery>>>,
    turbo_json_loader: &'a UnifiedTurboJsonLoader,
    root_turbo_json: &'a TurboJson,
    env_at_execution_start: &'a EnvironmentVariableMap,
    scm: &'a SCM,
}

pub(crate) struct TaskPlanningInput<'a> {
    pub(crate) repo_root: &'a AbsoluteSystemPath,
    pub(crate) opts: &'a Opts,
    pub(crate) filter_selectors: &'a [TargetSelector],
    pub(crate) repo_files: &'a RepoFiles,
    pub(crate) entrypoint_packages: Option<&'a HashSet<PackageName>>,
    pub(crate) changed_files_for_watch: Option<&'a HashSet<turbopath::AnchoredSystemPathBuf>>,
    pub(crate) add_all_tasks: bool,
    pub(crate) should_validate_engine: bool,
    pub(crate) pkg_dep_graph: Arc<PackageGraph>,
    pub(crate) lazy_plan: Option<LazyPlan<CachingPackageDiscovery<LocalPackageDiscovery>>>,
    pub(crate) turbo_json_loader: &'a UnifiedTurboJsonLoader,
    pub(crate) root_turbo_json: &'a TurboJson,
    pub(crate) env_at_execution_start: &'a EnvironmentVariableMap,
    pub(crate) scm: &'a SCM,
}

pub(crate) struct PlannedTasks {
    pub(crate) pkg_dep_graph: Arc<PackageGraph>,
    pub(crate) engine: RunEngine,
    pub(crate) filtered_pkgs: HashMap<PackageName, PackageInclusionReason>,
    pub(crate) filter_mode: FilterMode,
}

struct TaskPlanner<'a> {
    repo_root: &'a AbsoluteSystemPath,
    opts: &'a Opts,
    filter_selectors: &'a [TargetSelector],
    repo_files: &'a RepoFiles,
    entrypoint_packages: Option<&'a HashSet<PackageName>>,
    changed_files_for_watch: Option<&'a HashSet<turbopath::AnchoredSystemPathBuf>>,
    add_all_tasks: bool,
    should_validate_engine: bool,
    selection: SelectionStrategy,
}

pub(crate) async fn plan_tasks(input: TaskPlanningInput<'_>) -> Result<PlannedTasks, Error> {
    let TaskPlanningInput {
        repo_root,
        opts,
        filter_selectors,
        repo_files,
        entrypoint_packages,
        changed_files_for_watch,
        add_all_tasks,
        should_validate_engine,
        pkg_dep_graph,
        lazy_plan,
        turbo_json_loader,
        root_turbo_json,
        env_at_execution_start,
        scm,
    } = input;
    let selection = SelectionStrategy::resolve(
        &opts.future_flags,
        &opts.scope_opts,
        filter_selectors,
        entrypoint_packages.is_some(),
        changed_files_for_watch.is_some_and(|files| !files.is_empty()),
        add_all_tasks,
    );
    let planner = TaskPlanner {
        repo_root,
        opts,
        filter_selectors,
        repo_files,
        entrypoint_packages,
        changed_files_for_watch,
        add_all_tasks,
        should_validate_engine,
        selection,
    };
    planner
        .plan(SettleInput {
            pkg_dep_graph,
            lazy_plan,
            turbo_json_loader,
            root_turbo_json,
            env_at_execution_start,
            scm,
        })
        .await
}

pub(crate) fn changed_files_for_affected_range<D: ChangedFilesDetector>(
    detector: &D,
    repo_root: &AbsoluteSystemPath,
    from_ref: Option<&str>,
    to_ref: Option<&str>,
) -> Result<
    Result<turborepo_types::TaskInputChanges, turborepo_scm::git::InvalidRange>,
    turborepo_scm::Error,
> {
    let range = GitRange::affected(from_ref, to_ref);
    detector.task_input_changes(repo_root, &range)
}

/// Resolve CLI selectors against the current inventory. Re-read the original
/// requests on each lazy graph pass and preserve unknown packages for engine
/// errors.
fn requested_tasks<'a>(
    graph: &'a PackageGraph,
    requests: &'a [String],
) -> impl Iterator<Item = TaskName<'a>> {
    requests.iter().flat_map(|request| {
        TaskName::from(request.as_str())
            .resolve_packages(&|name| graph.resolve_package_selector(name))
    })
}

fn requested_package_tasks(graph: &PackageGraph, requests: &[String]) -> HashSet<TaskId<'static>> {
    requested_tasks(graph, requests)
        .filter_map(|task| task.task_id().map(TaskId::into_owned))
        .collect()
}

/// Whether any selector's answer depends on the package graph's edges or on
/// git history: dependency (`pkg...`) or dependents (`...pkg`) expansion,
/// match-dependencies (`pkg...[range]` — a reverse traversal, despite the
/// name), or git ranges. Such queries cannot be narrowed against an
/// inventory graph, whose edges are only the always-loaded JavaScript ones.
/// Tags also require every owner's task catalogue before building the loader.
/// The run conservatively loads every native owner for these selectors.
pub(crate) fn selectors_require_complete_graph(selectors: &[TargetSelector]) -> bool {
    selectors.iter().any(|selector| {
        selector.include_dependencies
            || selector.include_dependents
            || selector.match_dependencies
            || selector.git_range.is_some()
            || selector.tag.is_some()
    })
}

/// Resolve the set of packages that should participate in this run.
///
/// Starts with the result of scope resolution (which handles `--filter`
/// and `--affected`), then layers on root-task inclusion:
///
/// - **No filter** (`AllPackages`): root tasks defined in `turbo.json` are
///   included automatically.
/// - **Exclude-only** (`ExcludeOnly`): semantically "all packages minus
///   excluded ones" — root tasks are still included unless the root Turbo
///   namespace itself was explicitly excluded (e.g. `--filter=!//` or
///   `--filter=!{.}`). Root-directory syntax addresses this namespace even when
///   no root JavaScript package exists.
/// - **Explicit selection** (`ExplicitSelection`): the user opted into specific
///   packages — root tasks are not auto-injected.
///
/// When `AllPackages` is active and every requested task uses
/// `package#task` syntax, the set is narrowed to only the referenced
/// packages.
pub(crate) fn calculate_filtered_packages(
    repo_root: &AbsoluteSystemPath,
    opts: &Opts,
    selection: &Selection,
    pkg_dep_graph: &PackageGraph,
    scm: &SCM,
    root_turbo_json: &TurboJson,
    repo_files: &RepoFiles,
) -> Result<FilteredPackages, Error> {
    let change_detector = scope::change_detector(
        &opts.scope_opts,
        selection,
        repo_root,
        pkg_dep_graph,
        scm,
        root_turbo_json,
        repo_files,
    )?;
    calculate_filtered_packages_with_change_detector(
        repo_root,
        opts,
        selection,
        pkg_dep_graph,
        change_detector,
        root_turbo_json,
    )
}

pub(crate) fn calculate_filtered_packages_with_change_detector<D: GitChangeDetector>(
    repo_root: &AbsoluteSystemPath,
    opts: &Opts,
    selection: &Selection,
    pkg_dep_graph: &PackageGraph,
    change_detector: D,
    root_turbo_json: &TurboJson,
) -> Result<FilteredPackages, Error> {
    let (mut filtered_pkgs, filter_mode) = scope::resolve_packages_with_change_detector(
        selection,
        repo_root,
        pkg_dep_graph,
        change_detector,
    )
    .map_err(|err| map_scope_error(repo_root, &opts.future_flags, err))?;

    let should_include_root_tasks = match filter_mode {
        FilterMode::AllPackages => true,
        FilterMode::ExcludeOnly { root_excluded } => !root_excluded,
        FilterMode::ExplicitSelection => false,
    };

    let task_names: Vec<_> = requested_tasks(pkg_dep_graph, &opts.run_opts.tasks).collect();
    if should_include_root_tasks {
        for mut task_name in task_names.iter().cloned() {
            if !task_name.is_package_task() {
                task_name = task_name.into_root_task()
            }

            if root_turbo_json.tasks.contains_key(&task_name) {
                filtered_pkgs.insert(
                    PackageName::Root,
                    PackageInclusionReason::RootTask {
                        task: task_name.to_string(),
                    },
                );
                break;
            }
        }
    }

    if matches!(filter_mode, FilterMode::AllPackages) {
        // When all tasks use package#task syntax, we can narrow the package
        // set to only the referenced packages rather than the entire monorepo.
        let all_package_qualified =
            !task_names.is_empty() && task_names.iter().all(|t| t.is_package_task());
        if all_package_qualified {
            let target_packages: HashSet<PackageName> = task_names
                .iter()
                .filter_map(|t| t.package().map(PackageName::from))
                .collect();
            filtered_pkgs.retain(|pkg, _| target_packages.contains(pkg));
        }
    }

    let unqualified_entrypoint_packages = filtered_pkgs.keys().cloned().collect();

    // Packages referenced by `pkg#task` CLI args are direct task graph
    // entry points regardless of --filter. Add them to filtered_pkgs so
    // the engine builder iterates their workspace.
    for task_name in task_names {
        if let Some(pkg) = task_name.package() {
            filtered_pkgs.entry(PackageName::from(pkg)).or_insert(
                PackageInclusionReason::IncludedByFilter {
                    filters: vec![task_name.to_string()],
                },
            );
        }
    }

    Ok((filtered_pkgs, filter_mode, unqualified_entrypoint_packages))
}

/// Packages whose turbo.json a scoped engine may consult: the filtered
/// packages plus the transitive package dependencies their topological
/// `^task` edges follow. Anything else loads lazily if engine traversal
/// ever reaches it, so this is only a pre-warm set, not a correctness
/// boundary.
pub(crate) fn scoped_preload_packages<'a>(
    pkg_dep_graph: &PackageGraph,
    filtered_pkgs: impl Iterator<Item = &'a PackageName>,
) -> Vec<PackageName> {
    let ordering = pkg_dep_graph.ordering_relationships();
    let mut seen: HashSet<PackageName> = filtered_pkgs.cloned().collect();
    let mut queue: Vec<PackageName> = seen.iter().cloned().collect();
    while let Some(package) = queue.pop() {
        // Unknown packages surface through engine construction, which
        // resolves the same relationships.
        let Ok(dependencies) = ordering.direct_dependencies(&package) else {
            continue;
        };
        for dependency in dependencies {
            if seen.insert(dependency.clone()) {
                queue.push(dependency.clone());
            }
        }
    }
    seen.into_iter().collect()
}

pub(crate) fn project_task_io_environment(
    patterns: std::collections::BTreeMap<
        turborepo_repository::task_contracts::TaskEnvironmentDomain,
        Vec<&'static str>,
    >,
    environment: &EnvironmentVariableMap,
) -> Result<
    HashMap<
        turborepo_repository::task_contracts::TaskEnvironmentDomain,
        turborepo_repository::toolchain::TaskIOEnvironment,
    >,
    turborepo_env::Error,
> {
    patterns
        .into_iter()
        .map(|(domain, patterns)| {
            let selected = environment.from_wildcards(&patterns)?;
            Ok((
                domain,
                turborepo_repository::toolchain::TaskIOEnvironment::new(selected.into_inner()),
            ))
        })
        .collect()
}

/// Returns a new engine containing only tasks whose declared `inputs`
/// globs match the changed files (plus their transitive dependents).
/// Called after the engine is built via the normal scope resolution path.
///
/// `scm.changed_files()` returns a `Result<Result<..>>`: the outer error
/// is an SCM communication failure (propagated via `?`), the inner error
/// means the change set couldn't be computed (e.g. invalid ref, shallow
/// clone). In the inner-error case, filtering is skipped and all tasks
/// run — a fail-open to prevent `--affected` from silently dropping tasks
/// when git state is ambiguous.
#[allow(clippy::too_many_arguments)]
#[tracing::instrument(skip_all)]
pub(crate) fn filter_engine_to_affected_tasks(
    repo_root: &AbsoluteSystemPath,
    opts: &Opts,
    engine: RunEngine,
    pkg_dep_graph: &PackageGraph,
    root_turbo_json: &TurboJson,
    change_detector: &impl ChangedFilesDetector,
    package_scope: Option<&HashSet<PackageName>>,
    managed_setup: bool,
) -> Result<(RunEngine, Option<HashSet<PackageName>>), Error> {
    let (from_ref, to_ref) = opts
        .scope_opts
        .affected_range
        .as_ref()
        .ok_or(Error::MissingAffectedRange)?;
    let range = GitRange::affected(from_ref.as_deref(), to_ref.as_deref());
    let maybe_changed_files = changed_files_for_affected_range(
        change_detector,
        repo_root,
        from_ref.as_deref(),
        to_ref.as_deref(),
    )?;

    match maybe_changed_files {
        Ok(changed_files) => {
            let total_tasks = engine.task_ids().count();
            let affected_tasks = turborepo_task_filter::affected_task_ids_with_managed_setup(
                &engine,
                pkg_dep_graph,
                &changed_files,
                root_turbo_json.global_deps_for_hash(),
                managed_setup,
                || {
                    change_detector.lockfile_contents(
                        repo_root,
                        pkg_dep_graph,
                        &range,
                        &changed_files.files,
                    )
                },
            );
            tracing::info!(
                total_tasks,
                affected_tasks = affected_tasks.len(),
                changed_files = changed_files.files.len(),
                "task-level affected detection complete"
            );
            // Scope affected entrypoints before retaining their execution
            // dependencies. Scoping the fully expanded execution graph
            // would incorrectly promote unaffected upstream dependencies
            // to selected tasks.
            let mut affected_entrypoints = engine.collect_task_dependents(&affected_tasks);
            affected_entrypoints.extend(affected_tasks);
            if let Some(package_scope) = package_scope {
                let scoped_tasks = engine.task_ids_for_packages(package_scope);
                affected_entrypoints.retain(|task| scoped_tasks.contains(task));
            }
            let selected_packages = affected_entrypoints
                .iter()
                .map(|task| PackageName::from(task.package()))
                .collect();
            let affected_entrypoints =
                turborepo_task_filter::expand_with_siblings(&engine, affected_entrypoints);
            Ok((
                engine.retain_filtered_tasks(&affected_entrypoints),
                Some(selected_packages),
            ))
        }
        Err(e) => {
            tracing::warn!(
                error = ?e,
                "SCM returned invalid change set; skipping task-level filtering"
            );
            turborepo_log::warn(
                turborepo_log::Source::turbo(turborepo_log::Subsystem::Scm),
                "--affected could not determine changed files. All tasks will run. Check your git \
                 fetch depth.",
            )
            .field("error", format!("{e:?}"))
            .emit();
            let Some(package_scope) = package_scope else {
                return Ok((engine, None));
            };
            let scoped_tasks = engine.task_ids_for_packages(package_scope);
            let scoped_tasks = turborepo_task_filter::expand_with_siblings(&engine, scoped_tasks);
            Ok((engine.retain_filtered_tasks(&scoped_tasks), None))
        }
    }
}

fn task_entrypoint_exclusions<'a>(
    opts: &Opts,
    pkg_dep_graph: &PackageGraph,
    candidates: impl Iterator<Item = &'a PackageName>,
    exclusion_candidates: impl Iterator<Item = &'a PackageName>,
    filter_mode: &FilterMode,
) -> HashSet<TaskId<'static>> {
    let candidates: Vec<_> = candidates.cloned().collect();
    let exclusion_candidates: Vec<_> = exclusion_candidates.cloned().collect();
    opts.run_opts
        .tasks
        .iter()
        .map(|requested| TaskName::from(requested.as_str()))
        .filter(|task| task.package().is_none())
        .flat_map(|task| {
            task_entrypoint_exclusions_for_task(
                pkg_dep_graph,
                &task,
                &candidates,
                &exclusion_candidates,
                filter_mode,
            )
        })
        .collect()
}

pub(crate) fn command_task_entrypoints(
    opts: &Opts,
    engine: &RunEngine,
    pkg_dep_graph: &PackageGraph,
    candidate_packages: &HashSet<PackageName>,
) -> TaskEntrypointSelection {
    let mut selection = TaskEntrypointSelection::default();

    for task in requested_tasks(pkg_dep_graph, &opts.run_opts.tasks) {
        if let Some(task_id) = task.task_id().map(TaskId::into_owned) {
            if engine.task_definition(&task_id).is_some() {
                selection.candidates.insert(task_id.clone());
                selection.selected.insert(task_id.clone());
                if !task_has_command(engine, pkg_dep_graph, &task_id) {
                    selection
                        .orchestration
                        .entry(task.to_string())
                        .or_default()
                        .insert(task_id);
                }
            }
            continue;
        }

        let has_participant = pkg_dep_graph
            .package_task_contexts()
            .any(|context| context.native_tasks().participates(task.task()))
            || engine.task_ids().any(|task_id| {
                task_id.task() == task.task() && task_participates(engine, pkg_dep_graph, task_id)
            });

        for package in candidate_packages {
            let task_id = TaskId::new(package.as_ref(), task.task()).into_owned();
            if engine.task_definition(&task_id).is_none() {
                continue;
            }

            selection.candidates.insert(task_id.clone());
            if !has_participant || task_participates(engine, pkg_dep_graph, &task_id) {
                selection.selected.insert(task_id.clone());
                if !has_participant {
                    selection
                        .orchestration
                        .entry(task.task().to_string())
                        .or_default()
                        .insert(task_id);
                }
            } else {
                selection.excluded.insert(task_id);
            }
        }
    }

    selection
}

fn task_entrypoint_exclusions_for_task(
    pkg_dep_graph: &PackageGraph,
    task: &TaskName,
    candidates: &[PackageName],
    exclusion_candidates: &[PackageName],
    filter_mode: &FilterMode,
) -> HashSet<TaskId<'static>> {
    let preference = match filter_mode {
        FilterMode::AllPackages => TaskEntrypointPreference::Always,
        FilterMode::ExcludeOnly { .. } => TaskEntrypointPreference::Never,
        FilterMode::ExplicitSelection => TaskEntrypointPreference::WhenSingleCandidate,
    };
    pkg_dep_graph
        .task_entrypoint_exclusions(task.task(), candidates, exclusion_candidates, preference)
        .into_iter()
        .map(|name| TaskId::new(name.as_str(), task.task()).into_owned())
        .collect()
}

fn select_engine_task_entrypoints(
    opts: &Opts,
    engine: RunEngine,
    pkg_dep_graph: &PackageGraph,
    filter_mode: &FilterMode,
) -> RunEngine {
    let package_tasks = requested_package_tasks(pkg_dep_graph, &opts.run_opts.tasks);
    let mut exclusions = HashSet::new();
    for requested in &opts.run_opts.tasks {
        let task = TaskName::from(requested.as_str());
        if task.package().is_some() {
            continue;
        }
        let candidates: Vec<_> = engine
            .task_ids()
            .filter(|task_id| task_id.task() == task.task() && !package_tasks.contains(*task_id))
            .map(|task_id| PackageName::from(task_id.package()))
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        exclusions.extend(task_entrypoint_exclusions_for_task(
            pkg_dep_graph,
            &task,
            &candidates,
            &candidates,
            filter_mode,
        ));
    }
    if exclusions.is_empty() {
        return engine;
    }
    // Native-task preferences select entrypoints, not the dependency closure.
    // Keep excluded entrypoints when a retained task depends on them or schedules
    // them with `with`. Dependencies may themselves have `with` siblings, so
    // alternate both closures until no new tasks are added.
    let mut retained_tasks: HashSet<TaskId<'static>> = engine
        .task_ids()
        .filter(|task_id| !exclusions.contains(*task_id))
        .cloned()
        .collect();
    loop {
        let previous_len = retained_tasks.len();
        retained_tasks = turborepo_task_filter::expand_with_siblings(&engine, retained_tasks);
        let dependencies = engine.collect_task_dependencies(&retained_tasks);
        retained_tasks.extend(dependencies);
        if retained_tasks.len() == previous_len {
            break;
        }
    }
    engine.retain_filtered_tasks(&retained_tasks)
}

/// Point a filter that matched no package at an ecosystem whose root this
/// repository defines but this run has not enabled. Which ecosystems exist,
/// where their root lives, and how their opt-in reads all travel with each
/// ecosystem's declaration.
/// A filter that names a package an unenabled ecosystem would provide is a
/// likely mistake when the repository defines that ecosystem's root; point at
/// the opt-in.
fn map_scope_error(
    repo_root: &AbsoluteSystemPath,
    future_flags: &FutureFlags,
    error: ResolutionError,
) -> Error {
    match error {
        ResolutionError::NoPackagesMatchedWithName(name) => {
            disabled_ecosystem_error(repo_root, future_flags, &name).unwrap_or(Error::Scope(
                ResolutionError::NoPackagesMatchedWithName(name),
            ))
        }
        error => Error::Scope(error),
    }
}

fn map_task_filter_error(
    repo_root: &AbsoluteSystemPath,
    future_flags: &FutureFlags,
    error: turborepo_task_filter::Error,
) -> Error {
    match error {
        turborepo_task_filter::Error::Scm(error) => Error::Scm(error),
        turborepo_task_filter::Error::Scope(error) => {
            map_scope_error(repo_root, future_flags, *error)
        }
    }
}

fn disabled_ecosystem_error(
    repo_root: &AbsoluteSystemPath,
    future_flags: &FutureFlags,
    name: &str,
) -> Option<Error> {
    let enabled = Registry::from_flags(future_flags);
    ecosystem_descriptors()
        .iter()
        .find(|descriptor| {
            !enabled.is_enabled(&descriptor.id()) && descriptor.defines_root(repo_root)
        })
        .and_then(EcosystemDescriptor::disabled_package_help)
        .map(|help| Error::PackageInDisabledEcosystem {
            name: name.to_owned(),
            help,
        })
}

impl<'a> TaskPlanner<'a> {
    async fn plan(&self, input: SettleInput<'_>) -> Result<PlannedTasks, Error> {
        let selection = self.selection;
        let has_tag_filter = selection.has_tag_filter();
        let use_task_level_affected = selection.use_task_level_affected();

        // Task-level affectedness replaces package-level affectedness. Resolve
        // package constraints independently so SCM is queried only by the task
        // detector and the final package list can come from selected tasks.
        let base_selection = Selection::from_scope_opts(
            &self.opts.scope_opts,
            Arc::<[TargetSelector]>::from(self.filter_selectors),
        );
        let package_resolution_selection = if use_task_level_affected || has_tag_filter {
            let selection = base_selection.without_affected_range();
            if has_tag_filter {
                // Task tags cannot be resolved until definitions are loaded.
                // Enumerate all namespaces (including lazy native owners), then
                // apply the original selectors to the settled task graph.
                selection
                    .without_package_inference()
                    .with_selectors([TargetSelector {
                        name_pattern: "*".to_string(),
                        raw: "*".to_string(),
                        ..Default::default()
                    }])
            } else {
                selection
            }
        } else {
            base_selection
        };

        // Resolution knowledge is complete at package-graph construction, so
        // scope filtering can read lockfile-affected packages without joining
        // deferred closure work.
        let SettleInput {
            pkg_dep_graph,
            lazy_plan,
            turbo_json_loader,
            root_turbo_json,
            env_at_execution_start,
            scm,
        } = input;
        let settled = self
            .settle_engine(
                SettleInput {
                    pkg_dep_graph,
                    lazy_plan,
                    turbo_json_loader,
                    root_turbo_json,
                    env_at_execution_start,
                    scm,
                },
                &package_resolution_selection,
            )
            .await?;
        let settled =
            self.select_tasks(settled, selection, root_turbo_json, turbo_json_loader, scm)?;
        let SettledEngine {
            pkg_dep_graph,
            engine,
            filtered_pkgs,
            filter_mode,
            ..
        } = settled;
        Ok(PlannedTasks {
            pkg_dep_graph,
            engine,
            filtered_pkgs,
            filter_mode,
        })
    }

    /// Settles package selection, the package graph, and the engine against
    /// the run's metadata demands, then validates the settled graph.
    async fn settle_engine(
        &self,
        input: SettleInput<'_>,
        package_resolution_selection: &Selection,
    ) -> Result<SettledEngine, Error> {
        let SettleInput {
            mut pkg_dep_graph,
            mut lazy_plan,
            turbo_json_loader,
            root_turbo_json,
            env_at_execution_start,
            scm,
        } = input;
        let selection = self.selection;
        let use_task_level_affected = selection.use_task_level_affected();
        let has_task_level_affected_package_scope =
            selection.has_task_level_affected_package_scope();
        let needs_all_packages = selection.needs_all_packages();

        // The task graph is finalized only after the run's metadata demands
        // settle. Each pass recomputes package selection and the engine over
        // the current graph; engine construction records the owner of any
        // inventory-only scope it had to consult, that owner is loaded, and
        // the pass repeats with authoritative facts. Loading is monotone, so
        // the loop terminates; the final selection below runs exactly once,
        // on the settled graph and engine — no frozen task set, no post-hoc
        // reconciliation.
        let engine_loader = EngineTurboJsonLoader::new(turbo_json_loader);
        let pass = PassEngineContext {
            root_turbo_json,
            engine_loader: &engine_loader,
            env_at_execution_start,
            needs_all_packages,
        };
        let mut engine;
        let mut filtered_pkgs;
        let mut filter_mode;
        let mut unqualified_entrypoint_packages;
        let mut entrypoint_exclusions;
        let mut all_pkgs;
        let mut task_level_affected_package_scope;
        loop {
            let (resolution, mode, entrypoint_packages) = {
                let _span = tracing::info_span!("calculate_filtered_packages").entered();
                calculate_filtered_packages(
                    self.repo_root,
                    self.opts,
                    package_resolution_selection,
                    &pkg_dep_graph,
                    scm,
                    root_turbo_json,
                    self.repo_files,
                )?
            };
            filtered_pkgs = resolution;
            filter_mode = mode;
            unqualified_entrypoint_packages = entrypoint_packages;
            if use_task_level_affected {
                filter_mode = FilterMode::ExplicitSelection;
            }

            // Narrowing: the existing package filter resolver matched this
            // selection against the inventory's exact identities (names,
            // directories, globs, negation — none of which need edges). Load
            // exactly the owners of the inventory-only scopes the selection
            // named, then recompute: identities do not change on load.
            //
            // The root's internal dependencies are hashed into every task —
            // their package directories feed the global hash regardless of
            // any `^task` edges — so their closure must be settled before
            // the run finalizes. An inventory-only scope inside the closure
            // has unknown outgoing edges: loading its owner can grow the
            // closure (and the hashed directory set) further, so each pass
            // re-checks until the closure reaches no unloaded scope.
            // Identity-only consumers (plain `ls`) have no task metadata or
            // hashing demands. Selecting an inventory scope is not itself a
            // reason to load its owner. Task/edge queries still load through
            // whole-graph requirements above or their requested tasks here.
            if (!self.opts.run_opts.tasks.is_empty() || needs_all_packages)
                && let Some(plan) = lazy_plan.as_mut()
            {
                let mut owners_to_load: HashSet<ToolchainId> = filtered_pkgs
                    .keys()
                    .filter_map(|package| pkg_dep_graph.unloaded_scope_owner(package))
                    .cloned()
                    .collect();
                owners_to_load.extend(
                    pkg_dep_graph
                        .root_internal_package_dependencies()
                        .into_iter()
                        .filter_map(|package| pkg_dep_graph.unloaded_scope_owner(&package.name))
                        .cloned(),
                );
                if !owners_to_load.is_empty() {
                    pkg_dep_graph = Arc::new(plan.load(&owners_to_load).await?);
                    continue;
                }
            }

            // The root Turbo task namespace exists independently of a root
            // JavaScript package scope. Non-root namespaces, including
            // aggregate scopes, come from authoritative repository knowledge.
            let task_namespace_packages: Vec<_> = std::iter::once(PackageName::Root)
                .chain(
                    pkg_dep_graph
                        .package_scope_directories()
                        .map(|(name, _)| name)
                        .filter(|name| name != &PackageName::Root),
                )
                .collect();
            task_level_affected_package_scope = if has_task_level_affected_package_scope {
                Some(filtered_pkgs.keys().cloned().collect())
            } else {
                None
            };

            entrypoint_exclusions = self.pass_entrypoint_exclusions(
                &pkg_dep_graph,
                &unqualified_entrypoint_packages,
                &task_namespace_packages,
                &filter_mode,
                needs_all_packages,
            );

            // Config preloading overlaps engine construction. Repository-wide
            // engines consult every package's config, but scoped engines only
            // consult the filtered packages and the dependency closure their
            // `^task` edges follow, so narrow runs skip preloading unrelated
            // packages and let the engine load anything else lazily.
            turborepo_rayon_compat::block_in_place(|| {
                let _span = tracing::info_span!("turbo_json_preload").entered();
                if needs_all_packages {
                    turbo_json_loader.preload_all();
                } else {
                    let packages = scoped_preload_packages(&pkg_dep_graph, filtered_pkgs.keys());
                    turbo_json_loader.preload_packages(packages);
                }
            });

            // When task-level filtering or add_all_tasks is active, the engine
            // must contain tasks for ALL packages so that tasks in packages
            // not flagged by package-level scope resolution can still be
            // matched. The task-level filter (below) does the pruning when
            // needed.
            //
            // Inventory-only scopes are excluded from the repository-wide
            // workspace set: package-level resolution already loaded every
            // scope the selectors named (inventory identities are exact), so
            // an unloaded scope's tasks can only enter this run through a
            // dependency edge — and engine construction demands the owner for
            // exactly those. Whole-workspace enumeration therefore never
            // demands unrelated native owners.
            all_pkgs = if needs_all_packages {
                task_namespace_packages
                    .into_iter()
                    .filter(|package| pkg_dep_graph.unloaded_scope_owner(package).is_none())
                    .collect()
            } else {
                Vec::new()
            };
            let (built_engine, demands) = self.build_pass_engine(
                &mut pkg_dep_graph,
                &pass,
                &all_pkgs,
                &filtered_pkgs,
                &entrypoint_exclusions,
            )?;
            engine = built_engine;

            // Settle: load the owners construction had to consult and repeat
            // the pass. A reused complete snapshot has no inventory-only
            // scopes, so it records no demands.
            let newly_demanded = Self::newly_demanded_owners(lazy_plan.as_ref(), &demands);
            if newly_demanded.is_empty() {
                break;
            }
            let Some(plan) = lazy_plan.as_mut() else {
                unreachable!("metadata demands require a construction plan");
            };
            pkg_dep_graph = Arc::new(plan.load(&newly_demanded).await?);
        }

        // Validate the settled graph: the inventory graph and every
        // intermediate recomputation are provisional by construction, so
        // the invariant check belongs on the graph the run finalizes.
        {
            let _span = tracing::info_span!("pkg_dep_graph_validate").entered();
            pkg_dep_graph.validate()?;
        }

        Ok(SettledEngine {
            pkg_dep_graph,
            engine,
            filtered_pkgs,
            filter_mode,
            unqualified_entrypoint_packages,
            all_pkgs,
            task_level_affected_package_scope,
        })
    }

    /// Computes one settlement pass's task entrypoint exclusions. Explicitly
    /// requested package tasks are never excluded, and repository-wide
    /// engines exclude nothing.
    fn pass_entrypoint_exclusions(
        &self,
        pkg_dep_graph: &PackageGraph,
        unqualified_entrypoint_packages: &HashSet<PackageName>,
        task_namespace_packages: &[PackageName],
        filter_mode: &FilterMode,
        needs_all_packages: bool,
    ) -> HashSet<TaskId<'static>> {
        let mut scoped_entrypoint_exclusions = task_entrypoint_exclusions(
            self.opts,
            pkg_dep_graph,
            unqualified_entrypoint_packages.iter(),
            task_namespace_packages.iter(),
            filter_mode,
        );
        let explicitly_requested_tasks =
            requested_package_tasks(pkg_dep_graph, &self.opts.run_opts.tasks);
        scoped_entrypoint_exclusions
            .retain(|task_id| !explicitly_requested_tasks.contains(task_id));

        if needs_all_packages {
            HashSet::new()
        } else {
            scoped_entrypoint_exclusions
        }
    }

    /// Builds one settlement pass's engine, rebuilding it without package
    /// dependencies for `--parallel`, and returns the owners it demanded.
    fn build_pass_engine(
        &self,
        pkg_dep_graph: &mut Arc<PackageGraph>,
        pass: &PassEngineContext<'_>,
        all_pkgs: &[PackageName],
        filtered_pkgs: &HashMap<PackageName, PackageInclusionReason>,
        entrypoint_exclusions: &HashSet<TaskId<'static>>,
    ) -> Result<(RunEngine, HashSet<ToolchainId>), Error> {
        let needs_all_packages = pass.needs_all_packages;
        let engine_pkgs: Box<dyn Iterator<Item = &PackageName>> = if needs_all_packages {
            Box::new(all_pkgs.iter())
        } else {
            Box::new(filtered_pkgs.keys())
        };

        let (mut engine, mut demands) = self.build_engine(
            pkg_dep_graph,
            pass.root_turbo_json,
            engine_pkgs,
            entrypoint_exclusions,
            pass.engine_loader,
            pass.env_at_execution_start,
        )?;

        // --parallel removes inter-package dependencies from the package
        // graph, requiring a fresh engine build. Affected filtering runs
        // once afterward rather than on both engines to avoid a
        // redundant SCM query.
        if self.opts.run_opts.parallel {
            // A --parallel run never reuses a shared package graph (watch
            // graph sharing opts out for parallel), so this Arc is uniquely
            // owned here.
            let Some(graph) = Arc::get_mut(pkg_dep_graph) else {
                unreachable!("--parallel runs never reuse a shared package graph");
            };
            graph.remove_package_dependencies();
            let engine_pkgs: Box<dyn Iterator<Item = &PackageName>> = if needs_all_packages {
                Box::new(all_pkgs.iter())
            } else {
                Box::new(filtered_pkgs.keys())
            };
            let (rebuilt_engine, rebuilt_demands) = self.build_engine(
                pkg_dep_graph,
                pass.root_turbo_json,
                engine_pkgs,
                entrypoint_exclusions,
                pass.engine_loader,
                pass.env_at_execution_start,
            )?;
            engine = rebuilt_engine;
            demands.extend(rebuilt_demands);
        }

        Ok((engine, demands))
    }

    /// Owners demanded by engine construction that the plan has not loaded.
    fn newly_demanded_owners(
        lazy_plan: Option<&LazyPlan<CachingPackageDiscovery<LocalPackageDiscovery>>>,
        demands: &HashSet<ToolchainId>,
    ) -> HashSet<ToolchainId> {
        match lazy_plan {
            Some(plan) => {
                let loaded = plan.loaded_owners();
                demands
                    .iter()
                    .filter(|owner| !loaded.contains(*owner))
                    .cloned()
                    .collect()
            }
            None => {
                debug_assert!(
                    demands.is_empty(),
                    "a complete graph snapshot cannot produce metadata demands"
                );
                HashSet::new()
            }
        }
    }

    /// Applies task-level filtering, affectedness, and entrypoint selection to
    /// the settled engine.
    fn select_tasks(
        &self,
        settled: SettledEngine,
        selection: SelectionStrategy,
        root_turbo_json: &TurboJson,
        turbo_json_loader: &UnifiedTurboJsonLoader,
        scm: &SCM,
    ) -> Result<SettledEngine, Error> {
        let SettledEngine {
            pkg_dep_graph,
            mut engine,
            mut filtered_pkgs,
            mut filter_mode,
            unqualified_entrypoint_packages,
            all_pkgs,
            task_level_affected_package_scope,
        } = settled;
        let use_task_level_filter = selection.use_task_level_filter();
        let use_task_level_affected = selection.use_task_level_affected();
        let needs_all_packages = selection.needs_all_packages();

        let managed_setup = scope::has_committed_setup_lock(self.repo_root, scm, root_turbo_json);

        // Task-level filter: resolve --filter and/or --affected against the task graph.
        if use_task_level_filter {
            let task_entrypoints = selection.strict_entrypoints().then(|| {
                command_task_entrypoints(
                    self.opts,
                    &engine,
                    &pkg_dep_graph,
                    &all_pkgs.iter().cloned().collect(),
                )
            });
            let excluded_entrypoints = HashSet::new();
            let selectors = self.filter_selectors;
            let has_tag_filter = selection.has_tag_filter();
            let mut package_selections = HashMap::new();
            if has_tag_filter && !selection.filter_using_tasks() {
                // Keep ordinary filters on their existing package resolver,
                // including package graph traversal and cwd inference.
                for selector in selectors.iter().filter(|selector| selector.tag.is_none()) {
                    let mut package_selector = selector.clone();
                    package_selector.exclude = false;
                    let package_selection =
                        Selection::from_scope_opts(&self.opts.scope_opts, [package_selector])
                            .without_affected_range();
                    let detector = scope::change_detector(
                        &self.opts.scope_opts,
                        &package_selection,
                        self.repo_root,
                        &pkg_dep_graph,
                        scm,
                        root_turbo_json,
                        self.repo_files,
                    )?;
                    let (packages, _) = scope::resolve_packages_with_change_detector(
                        &package_selection,
                        self.repo_root,
                        &pkg_dep_graph,
                        detector,
                    )
                    .map_err(|error| {
                        map_scope_error(self.repo_root, &self.opts.future_flags, error)
                    })?;
                    package_selections.insert(selector.raw.clone(), packages.into_keys().collect());
                }
            }

            let affected_constraint =
                if let Some(affected_range) = &self.opts.scope_opts.affected_range {
                    if selection.affected_uses_task_inputs() {
                        Some(turborepo_task_filter::resolve_affected_tasks(
                            &engine,
                            affected_range,
                            &pkg_dep_graph,
                            scm,
                            self.repo_root,
                            root_turbo_json.global_deps_for_hash(),
                            managed_setup,
                        )?)
                    } else {
                        // Adding a tag must not opt --affected into task-input semantics.
                        let package_selection =
                            Selection::from_scope_opts(&self.opts.scope_opts, Vec::new())
                                .without_package_inference();
                        let (packages, _, _) = calculate_filtered_packages(
                            self.repo_root,
                            self.opts,
                            &package_selection,
                            &pkg_dep_graph,
                            scm,
                            root_turbo_json,
                            self.repo_files,
                        )?;
                        Some(engine.task_ids_for_packages(&packages.into_keys().collect()))
                    }
                } else {
                    None
                };

            let package_has_tag = |package: &PackageName, label: &str| {
                turbo_json_loader
                    .load(package)
                    .ok()
                    .and_then(|json| json.tags.as_ref())
                    .is_some_and(|tags| {
                        tags.iter().any(|tag| {
                            // Package tags are still plain biome strings, whose
                            // JSON escapes are preserved by the config parser.
                            // Decode at this generic access boundary so they
                            // match the literal labels used by task selectors.
                            turborepo_unescape::UnescapedString::from_escaped(
                                tag.as_inner().clone(),
                            )
                            .is_ok_and(|tag| tag.as_ref() == label)
                        })
                    })
            };

            let package_tasks = requested_package_tasks(&pkg_dep_graph, &self.opts.run_opts.tasks);
            engine = turborepo_task_filter::filter_engine_to_tasks_with_context(
                engine,
                selectors,
                turborepo_task_filter::TaskFilterConstraints {
                    affected: affected_constraint.as_ref(),
                    always_include: &package_tasks,
                    entrypoints: task_entrypoints
                        .as_ref()
                        .map(|selection| &selection.candidates),
                    excluded_entrypoints: task_entrypoints
                        .as_ref()
                        .map_or(&excluded_entrypoints, |selection| &selection.excluded),
                    orchestration_entrypoints: task_entrypoints
                        .as_ref()
                        .map(|selection| &selection.orchestration),
                },
                &pkg_dep_graph,
                scm,
                self.repo_root,
                &turborepo_task_filter::TaskSelectorContext {
                    global_deps: root_turbo_json.global_deps_for_hash(),
                    managed_setup,
                    package_has_tag: &package_has_tag,
                    package_selections: &package_selections,
                },
            )
            .map_err(|error| {
                map_task_filter_error(self.repo_root, &self.opts.future_flags, error)
            })?;
            if has_tag_filter {
                let selected_packages: HashSet<_> = engine
                    .task_ids()
                    .map(|task| PackageName::from(task.package()))
                    .collect();
                filtered_pkgs.retain(|package, _| selected_packages.contains(package));
                // The broad discovery filter must not turn an exclude-only
                // invocation into explicit selection (native entrypoint
                // preferences depend on this distinction).
                if selectors.iter().all(|selector| selector.exclude)
                    && self.opts.scope_opts.affected_range.is_none()
                    && self.opts.scope_opts.pkg_inference_root.is_none()
                {
                    filter_mode = FilterMode::ExcludeOnly {
                        root_excluded: !selected_packages.contains(&PackageName::Root),
                    };
                }
            }
        }

        // Task-level --affected detection (separate from --filter).
        if use_task_level_affected {
            let (affected_engine, selected_packages) = filter_engine_to_affected_tasks(
                self.repo_root,
                self.opts,
                engine,
                &pkg_dep_graph,
                root_turbo_json,
                scm,
                task_level_affected_package_scope.as_ref(),
                managed_setup,
            )?;
            engine = affected_engine;
            if let Some(selected_packages) = selected_packages {
                filtered_pkgs.retain(|package, _| selected_packages.contains(package));
            }
        }

        if needs_all_packages {
            engine =
                select_engine_task_entrypoints(self.opts, engine, &pkg_dep_graph, &filter_mode);
        }

        if selection.strict_entrypoints() && !use_task_level_filter && !self.add_all_tasks {
            let task_entrypoints = command_task_entrypoints(
                self.opts,
                &engine,
                &pkg_dep_graph,
                &unqualified_entrypoint_packages,
            );
            engine = turborepo_task_filter::retain_strict_task_graph(
                engine,
                &pkg_dep_graph,
                task_entrypoints.selected,
                &task_entrypoints.orchestration,
            );
        }

        Ok(SettledEngine {
            pkg_dep_graph,
            engine,
            filtered_pkgs,
            filter_mode,
            unqualified_entrypoint_packages,
            all_pkgs,
            task_level_affected_package_scope,
        })
    }

    #[tracing::instrument(skip_all)]
    /// Build the engine for the current graph, returning it together with
    /// the owners of inventory-only scopes whose task metadata construction
    /// consulted. The demands are internal orchestration state: the caller
    /// loads the owners and rebuilds until no new demands arise, so the
    /// finalized engine never contains a task resolved against
    /// inventory-only metadata.
    fn build_engine<'pkg>(
        &self,
        pkg_dep_graph: &PackageGraph,
        root_turbo_json: &TurboJson,
        filtered_pkgs: impl Iterator<Item = &'pkg PackageName>,
        entrypoint_exclusions: &HashSet<TaskId<'static>>,
        turbo_json_loader: &impl turborepo_engine::TurboJsonLoader,
        environment: &EnvironmentVariableMap,
    ) -> Result<(RunEngine, HashSet<ToolchainId>), Error> {
        let tasks = requested_tasks(pkg_dep_graph, &self.opts.run_opts.tasks)
            .map(|task| Spanned::new(task.into_owned()));
        // Inverse of global_deps_for_hash: when globalConfiguration is on,
        // global deps are embedded in per-task inputs via prepend_global_inputs.
        let global_deps_for_task_inputs = if self.opts.future_flags.global_configuration {
            root_turbo_json.global_deps.clone()
        } else {
            Vec::new()
        };
        let task_io_environment =
            project_task_io_environment(pkg_dep_graph.task_io_env_vars_by_domain(), environment)
                .map_err(Error::Env)?;
        let mut builder = EngineBuilder::new(
            self.repo_root,
            pkg_dep_graph,
            turbo_json_loader,
            self.opts.run_opts.single_package,
        )
        .with_root_tasks(root_turbo_json.tasks.keys().cloned())
        .with_tasks_only(self.opts.run_opts.only)
        .with_entrypoint_exclusions(entrypoint_exclusions.clone())
        .with_workspaces(filtered_pkgs.cloned().collect())
        .with_future_flags(self.opts.future_flags)
        .with_global_deps(global_deps_for_task_inputs)
        .with_global_env(root_turbo_json.global_env.clone())
        .with_task_io_context(
            self.opts.run_opts.pass_through_args.clone(),
            self.opts.run_opts.tasks.clone(),
            task_io_environment,
        )
        .with_tasks(tasks);

        if self.add_all_tasks {
            builder = builder.add_all_tasks();
        }

        if !self.should_validate_engine {
            builder = builder.do_not_validate_engine();
        }

        let (mut engine, unloaded_demands) = builder.build_with_unloaded_demands()?;

        // In watch mode with the future flag, filter the engine to only tasks
        // whose declared inputs match the changed files.
        //
        // When active, this REPLACES create_engine_for_subgraph because
        // the entrypoint packages (from file watcher events) may not overlap
        // with the affected tasks (e.g. a $TURBO_ROOT$ input in another
        // package changes but the watcher only reports the package containing
        // the file).
        let watch_task_filtered = if let Some(changed_files) = self.changed_files_for_watch {
            if self.selection.use_watch_task_level_filter() {
                let filter = turborepo_task_filter::resolve_watch_task_filter(
                    &engine,
                    pkg_dep_graph,
                    self.repo_root,
                    changed_files,
                    root_turbo_json.global_deps_for_hash(),
                );
                tracing::info!(
                    total_tasks = engine.task_ids().count(),
                    affected_tasks = filter.directly_affected.len(),
                    changed_files = filter.existing_files.len(),
                    "watch task-level input filtering complete"
                );
                engine = engine.retain_watch_affected_tasks(&filter.directly_affected);
                true
            } else {
                false
            }
        } else {
            false
        };

        // If we have an initial task, we prune out the engine to only
        // tasks that are reachable from that initial task.
        if !watch_task_filtered && let Some(entrypoint_packages) = self.entrypoint_packages {
            engine = engine.create_engine_for_subgraph(entrypoint_packages);
        }

        Ok((engine, unloaded_demands))
    }
}

#[cfg(test)]
mod tests {
    use turbopath::AnchoredSystemPathBuf;

    use super::*;

    fn include_selector() -> TargetSelector {
        TargetSelector {
            name_pattern: "app".into(),
            raw: "app".into(),
            ..Default::default()
        }
    }

    fn exclude_selector() -> TargetSelector {
        TargetSelector {
            name_pattern: "app".into(),
            raw: "!app".into(),
            exclude: true,
            ..Default::default()
        }
    }

    fn tag_selector() -> TargetSelector {
        TargetSelector {
            name_pattern: "*".into(),
            raw: "tag:ci".into(),
            tag: Some("ci".into()),
            ..Default::default()
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn resolve(
        filter_using_tasks: bool,
        affected_using_task_inputs: bool,
        strict_task_entrypoint_selection: bool,
        watch_using_task_inputs: bool,
        selectors: &[TargetSelector],
        affected: bool,
        inference: bool,
        entrypoint_packages: bool,
        changed_files: bool,
        add_all_tasks: bool,
    ) -> SelectionStrategy {
        let flags = FutureFlags {
            filter_using_tasks,
            affected_using_task_inputs,
            strict_task_entrypoint_selection,
            watch_using_task_inputs,
            ..Default::default()
        };
        let scope = ScopeOpts {
            affected_range: affected.then_some((None, None)),
            pkg_inference_root: inference
                .then(|| AnchoredSystemPathBuf::from_raw("packages/app").unwrap()),
            ..Default::default()
        };
        SelectionStrategy::resolve(
            &flags,
            &scope,
            selectors,
            entrypoint_packages,
            changed_files,
            add_all_tasks,
        )
    }

    #[test]
    fn derived_booleans_match_the_selection_rules() {
        let selector_cases = [
            vec![],
            vec![include_selector()],
            vec![exclude_selector()],
            vec![tag_selector()],
        ];
        for filter_using_tasks in [false, true] {
            for affected_using_task_inputs in [false, true] {
                for strict in [false, true] {
                    for watch_using_task_inputs in [false, true] {
                        for selectors in &selector_cases {
                            for affected in [false, true] {
                                for inference in [false, true] {
                                    for entrypoint_packages in [false, true] {
                                        for changed_files in [false, true] {
                                            for add_all_tasks in [false, true] {
                                                let selection = resolve(
                                                    filter_using_tasks,
                                                    affected_using_task_inputs,
                                                    strict,
                                                    watch_using_task_inputs,
                                                    selectors,
                                                    affected,
                                                    inference,
                                                    entrypoint_packages,
                                                    changed_files,
                                                    add_all_tasks,
                                                );

                                                let has_tag_filter = selectors
                                                    .iter()
                                                    .any(|selector| selector.tag.is_some());
                                                let has_selectors = !selectors.is_empty();
                                                let use_task_level_filter = has_tag_filter
                                                    || (filter_using_tasks
                                                        && (has_selectors || affected));
                                                let use_task_level_affected = !use_task_level_filter
                                                    && affected
                                                    && affected_using_task_inputs;
                                                let package_scope = use_task_level_affected
                                                    && (has_selectors || inference);
                                                let watch_filter =
                                                    changed_files && watch_using_task_inputs;
                                                let needs_all = use_task_level_affected
                                                    || use_task_level_filter
                                                    || watch_filter
                                                    || add_all_tasks;
                                                let expected_watch = if watch_filter {
                                                    WatchSelection::ByChangedFiles
                                                } else if entrypoint_packages {
                                                    WatchSelection::ByPackage
                                                } else {
                                                    WatchSelection::None
                                                };

                                                assert_eq!(
                                                    selection.use_task_level_filter(),
                                                    use_task_level_filter
                                                );
                                                assert_eq!(
                                                    selection.use_task_level_affected(),
                                                    use_task_level_affected
                                                );
                                                assert_eq!(
                                                    selection.has_tag_filter(),
                                                    has_tag_filter
                                                );
                                                assert_eq!(
                                                    selection.filter_using_tasks(),
                                                    filter_using_tasks
                                                        && (has_selectors || affected)
                                                );
                                                assert_eq!(
                                                    selection.affected_uses_task_inputs(),
                                                    use_task_level_filter
                                                        && (filter_using_tasks
                                                            || affected_using_task_inputs)
                                                );
                                                assert_eq!(
                                                    selection
                                                        .has_task_level_affected_package_scope(),
                                                    package_scope
                                                );
                                                assert_eq!(
                                                    selection.use_watch_task_level_filter(),
                                                    watch_filter
                                                );
                                                assert_eq!(
                                                    selection.watch_selection(),
                                                    expected_watch
                                                );
                                                assert_eq!(
                                                    selection.needs_all_packages(),
                                                    needs_all
                                                );
                                                assert_eq!(selection.strict_entrypoints(), strict);
                                                assert_eq!(
                                                    selection.needs_task_graph_for_scope(),
                                                    (filter_using_tasks
                                                        && (has_selectors || affected))
                                                        || (affected_using_task_inputs && affected)
                                                        || has_tag_filter
                                                );
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn strategies_name_their_modes() {
        assert!(matches!(
            resolve(
                false,
                false,
                false,
                false,
                &[],
                false,
                false,
                false,
                false,
                false
            ),
            SelectionStrategy::Packages { .. }
        ));
        assert!(matches!(
            resolve(
                true,
                false,
                false,
                false,
                &[include_selector()],
                false,
                false,
                false,
                false,
                false
            ),
            SelectionStrategy::Tasks { .. }
        ));
        assert!(matches!(
            resolve(
                false,
                true,
                false,
                false,
                &[],
                true,
                false,
                false,
                false,
                false
            ),
            SelectionStrategy::AffectedTaskInputs { .. }
        ));
        assert!(matches!(
            resolve(
                false,
                false,
                false,
                false,
                &[],
                false,
                false,
                true,
                false,
                false
            ),
            SelectionStrategy::WatchByPackage { .. }
        ));
        assert!(matches!(
            resolve(
                false,
                false,
                false,
                true,
                &[],
                false,
                false,
                false,
                true,
                false
            ),
            SelectionStrategy::WatchByChangedFiles { .. }
        ));
        assert!(matches!(
            resolve(
                false,
                false,
                false,
                false,
                &[],
                false,
                false,
                false,
                false,
                true
            ),
            SelectionStrategy::Everything { .. }
        ));
    }

    #[test]
    fn watch_and_task_selection_combine() {
        let tasks = resolve(
            true,
            false,
            false,
            true,
            &[include_selector()],
            false,
            false,
            true,
            true,
            false,
        );
        assert!(matches!(
            tasks,
            SelectionStrategy::Tasks {
                watch: WatchSelection::ByChangedFiles,
                ..
            }
        ));
        assert!(tasks.use_task_level_filter());
        assert!(tasks.use_watch_task_level_filter());
        assert!(tasks.needs_all_packages());

        let affected = resolve(
            false,
            true,
            false,
            true,
            &[include_selector()],
            true,
            false,
            true,
            true,
            false,
        );
        assert!(matches!(
            affected,
            SelectionStrategy::AffectedTaskInputs {
                watch: WatchSelection::ByChangedFiles,
                package_scope: true,
                ..
            }
        ));
        assert!(affected.use_task_level_affected());
        assert!(affected.use_watch_task_level_filter());
        assert!(affected.needs_all_packages());

        let everything = resolve(
            false,
            false,
            true,
            true,
            &[],
            false,
            false,
            true,
            true,
            true,
        );
        assert!(matches!(
            everything,
            SelectionStrategy::Everything {
                watch: WatchSelection::ByChangedFiles,
                strict_entrypoints: true,
            }
        ));
        assert!(!everything.needs_task_graph_for_scope());
    }
}
