use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::Arc,
};

use turborepo_repository::{
    change_mapper::{AllPackageChangeReason, PackageInclusionReason},
    package_graph::{PackageGraph, PackageName},
};

use crate::{Error, QueryRun, QueryTaskId};

/// Why a specific task is affected by changes.
#[derive(Debug, Clone)]
pub enum TaskChangeReason {
    /// A file that is part of this task's inputs changed directly.
    FileChanged { file_path: String },
    /// An upstream task dependency is affected, causing this task to be
    /// affected.
    DependencyTaskChanged {
        task_name: String,
        package_name: String,
    },
    /// This package's lockfile-derived external dependency closure changed.
    /// Unlike `DependencyTaskChanged`, there is no specific upstream task.
    PackageDependencyChanged { package_name: String },
    /// A global file (package.json, turbo.json, etc.) changed, affecting all
    /// tasks.
    GlobalFileChanged { file_path: String },
    /// A configured global dependency changed.
    GlobalDepsChanged { file_path: String },
    /// All tasks affected due to a lockfile, git ref, or other global change.
    AllTasksChanged { description: String },
}

/// A task that was determined to be affected by changes.
#[derive(Debug)]
pub struct AffectedTask {
    pub task_id: QueryTaskId,
    pub reason: TaskChangeReason,
}

/// Computes which tasks are affected by changes between two git refs.
///
/// # Algorithm
///
/// 1. **All-packages check**: If `calculate_affected_packages` reports a global
///    change (lockfile, global dep, missing git ref), every task in the engine
///    is returned immediately with the corresponding reason. A global dep is
///    not a global change when `globalConfiguration` puts `global.inputs` in
///    each task's inputs.
///
/// 2. **Resolution fallback**: A changed file the global hash covers as a
///    conservative external-resolution fallback — the root manifest of a
///    workspace without a readable lockfile — affects every task.
///
/// 3. **Direct input matching**: Each task's `inputs` globs are checked against
///    the changed files. Packages whose lockfile-derived external dependency
///    closure changed seed their own tasks directly, even when no package-local
///    file changed.
///
/// 4. **Graph propagation**: BFS from directly affected tasks through the task
///    dependency graph in O(V + E). If task A depends on task B and B is
///    affected, A is marked affected with a `DependencyTaskChanged` reason.
#[cfg(test)]
pub fn calculate_affected_tasks(
    run: &Arc<dyn QueryRun>,
    base: Option<String>,
    head: Option<String>,
) -> Result<Vec<AffectedTask>, Error> {
    let affected_packages = run.calculate_affected_packages(base.clone(), head.clone())?;
    calculate_affected_tasks_with_packages(run, base, head, &affected_packages, &mut HashSet::new())
}

/// Whether a changed file is one the graph compares for external resolution.
///
/// The change mapper returns the global-input reason before it compares
/// resolution files, so a range that also changes one hides every package whose
/// resolved dependencies moved. Every ecosystem's resolution file counts here,
/// not only the JavaScript package manager lockfile.
fn resolution_file_changed(
    pkg_dep_graph: &PackageGraph,
    changed_files: &turborepo_types::TaskInputChanges,
) -> bool {
    pkg_dep_graph.resolution_files().iter().any(|resolution| {
        changed_files
            .files
            .iter()
            .any(|file| file.as_str() == resolution.path().as_str())
    })
}

/// Whether a changed file sits in a workspace the root package depends on.
///
/// The change mapper reports the global-input reason before it projects root
/// dependency affectedness, so a range that also changes such a workspace
/// hides the packages that inherit the root's dependencies.
fn touches_root_internal_dependency(
    run: &Arc<dyn QueryRun>,
    changed_files: &turborepo_types::TaskInputChanges,
) -> bool {
    let dependency_paths = run
        .workspace()
        .pkg_dep_graph()
        .root_internal_package_dependencies_paths();
    changed_files.files.iter().any(|file| {
        dependency_paths
            .iter()
            .any(|path| file.as_path().starts_with(path.as_path()))
    })
}

/// Reuse legacy package affectedness when the caller also needs its detailed
/// reasons. This remains raw task affectedness, without scheduled
/// prerequisites.
pub(crate) fn calculate_affected_tasks_with_packages(
    run: &Arc<dyn QueryRun>,
    base: Option<String>,
    head: Option<String>,
    affected_packages: &HashMap<PackageName, PackageInclusionReason>,
    spared: &mut HashSet<QueryTaskId>,
) -> Result<Vec<AffectedTask>, Error> {
    let global_deps_are_task_inputs = run
        .workspace()
        .root_turbo_json()
        .future_flags
        .global_configuration;
    let mut global_deps_reason_skipped = false;
    let all_packages_reason = affected_packages.values().find_map(|reason| match reason {
        PackageInclusionReason::All(AllPackageChangeReason::GlobalDepsChanged { .. })
            if global_deps_are_task_inputs =>
        {
            global_deps_reason_skipped = true;
            None
        }
        PackageInclusionReason::All(all_reason) => Some(all_reason.clone()),
        _ => None,
    });

    if let Some(all_reason) = all_packages_reason {
        let description = match &all_reason {
            AllPackageChangeReason::GlobalDepsChanged { file } => {
                return Ok(run
                    .task_ids()
                    .into_iter()
                    .map(|task_id| AffectedTask {
                        task_id: task_id.clone(),
                        reason: TaskChangeReason::GlobalDepsChanged {
                            file_path: file.to_string(),
                        },
                    })
                    .collect());
            }
            AllPackageChangeReason::DefaultGlobalFileChanged { file } => {
                return Ok(run
                    .task_ids()
                    .into_iter()
                    .map(|task_id| AffectedTask {
                        task_id: task_id.clone(),
                        reason: TaskChangeReason::GlobalFileChanged {
                            file_path: file.to_string(),
                        },
                    })
                    .collect());
            }
            AllPackageChangeReason::LockfileChangeDetectionFailed => {
                "lockfile change detection failed".to_string()
            }
            AllPackageChangeReason::LockfileChangedWithoutDetails => "lockfile changed".to_string(),
            AllPackageChangeReason::RootInternalDepChanged { root_internal_dep } => {
                format!("root internal dependency changed: {root_internal_dep}")
            }
            AllPackageChangeReason::GitRefNotFound { .. } => "git ref not found".to_string(),
            AllPackageChangeReason::ScmError { error } => {
                format!("SCM error: {error}")
            }
            AllPackageChangeReason::ConservativeFallback => {
                "conservative affectedness fallback".to_string()
            }
        };

        return Ok(run
            .task_ids()
            .into_iter()
            .map(|task_id| AffectedTask {
                task_id,
                reason: TaskChangeReason::AllTasksChanged {
                    description: description.clone(),
                },
            })
            .collect());
    }

    let changed_files = run.changed_files(base.as_deref(), head.as_deref())?;

    if global_deps_reason_skipped
        && resolution_file_changed(run.workspace().pkg_dep_graph(), &changed_files)
    {
        return Ok(run
            .task_ids()
            .into_iter()
            .map(|task_id| AffectedTask {
                task_id,
                reason: TaskChangeReason::AllTasksChanged {
                    description: "lockfile changed".to_string(),
                },
            })
            .collect());
    }

    if let Some(fallback) = run
        .workspace()
        .pkg_dep_graph()
        .changed_external_resolution_fallback(&changed_files.files)
    {
        let file_path = fallback.to_string();
        return Ok(run
            .task_ids()
            .into_iter()
            .map(|task_id| AffectedTask {
                task_id,
                reason: TaskChangeReason::GlobalFileChanged {
                    file_path: file_path.clone(),
                },
            })
            .collect());
    }

    let matched = match run.match_tasks_against_changed_files(&changed_files) {
        Ok(matched) => matched,
        Err(error) => {
            tracing::error!("failed to determine affected tasks: {error}");
            return Ok(run
                .task_ids()
                .into_iter()
                .map(|task_id| AffectedTask {
                    task_id,
                    reason: TaskChangeReason::AllTasksChanged {
                        description: "conservative affectedness fallback".to_string(),
                    },
                })
                .collect());
        }
    };
    let mut affected: HashMap<QueryTaskId, TaskChangeReason> = matched
        .into_iter()
        .map(|(task_id, file_path)| (task_id, TaskChangeReason::FileChanged { file_path }))
        .collect();

    let external_file_owners = run
        .workspace()
        .pkg_dep_graph()
        .external_file_input_packages();
    if !external_file_owners.is_empty() {
        let mut changed_packages: HashMap<&str, String> = HashMap::new();
        for file in &changed_files.files {
            if let Some(packages) = external_file_owners.get(file) {
                for package in packages {
                    changed_packages
                        .entry(package.name.as_str())
                        .or_insert_with(|| file.to_string());
                }
            }
        }
        if !changed_packages.is_empty() {
            for task_id in run.task_ids() {
                if let Some(file_path) = changed_packages.get(task_id.package.as_str()) {
                    affected
                        .entry(task_id)
                        .or_insert_with(|| TaskChangeReason::FileChanged {
                            file_path: file_path.clone(),
                        });
                }
            }
        }
    }

    let inheriting_root_dependencies: HashSet<String> =
        if global_deps_reason_skipped && touches_root_internal_dependency(run, &changed_files) {
            run.workspace()
                .pkg_dep_graph()
                .packages_with_root_dependency_inputs()
                .map(|package| package.to_string())
                .collect()
        } else {
            HashSet::new()
        };
    if !inheriting_root_dependencies.is_empty() {
        for task_id in run.task_ids() {
            if inheriting_root_dependencies.contains(task_id.package.as_str()) {
                affected
                    .entry(task_id)
                    .or_insert_with(|| TaskChangeReason::AllTasksChanged {
                        description: "root internal dependency changed".to_string(),
                    });
            }
        }
    }

    let lockfile_changed_packages: HashSet<&str> = affected_packages
        .iter()
        .filter_map(|(package_name, reason)| match reason {
            PackageInclusionReason::ConservativeRootLockfileChanged
            | PackageInclusionReason::LockfileChanged { .. } => Some(package_name.as_str()),
            _ => None,
        })
        .collect();

    let root_dependency_changed_packages: HashMap<&str, &PackageName> = affected_packages
        .iter()
        .filter_map(|(package_name, reason)| match reason {
            PackageInclusionReason::RootInternalDepChanged { root_internal_dep } => {
                Some((package_name.as_str(), root_internal_dep))
            }
            _ => None,
        })
        .collect();
    if !root_dependency_changed_packages.is_empty() {
        for task_id in run.task_ids() {
            if let Some(root_internal_dep) =
                root_dependency_changed_packages.get(task_id.package.as_str())
            {
                affected.insert(
                    task_id,
                    TaskChangeReason::AllTasksChanged {
                        description: format!(
                            "root internal dependency changed: {root_internal_dep}"
                        ),
                    },
                );
            }
        }
    }

    if !lockfile_changed_packages.is_empty() {
        for task_id in run.task_ids() {
            if lockfile_changed_packages.contains(task_id.package.as_str()) {
                affected.entry(task_id.clone()).or_insert_with(|| {
                    TaskChangeReason::PackageDependencyChanged {
                        package_name: task_id.package.clone(),
                    }
                });
            }
        }
    }

    crate::test_selection::narrow(&**run, &mut affected, &changed_files, base, head, spared);

    let mut visited: HashSet<QueryTaskId> = affected.keys().cloned().collect();
    let mut queue: VecDeque<QueryTaskId> = affected.keys().cloned().collect();

    while let Some(cause_id) = queue.pop_front() {
        for dependent_id in run.task_dependents(&cause_id) {
            if !visited.insert(dependent_id.clone()) {
                continue;
            }
            queue.push_back(dependent_id.clone());
            affected.insert(
                dependent_id,
                TaskChangeReason::DependencyTaskChanged {
                    task_name: cause_id.task.clone(),
                    package_name: cause_id.package.clone(),
                },
            );
        }
    }

    Ok(affected
        .into_iter()
        .map(|(task_id, reason)| AffectedTask { task_id, reason })
        .collect())
}

#[cfg(test)]
mod tests {
    use std::{
        collections::{HashMap, HashSet},
        sync::Arc,
    };

    use turbopath::{AbsoluteSystemPath, AnchoredSystemPathBuf};
    use turborepo_query_api::{AffectedPackagesError, BoundariesFuture};
    use turborepo_repository::{
        change_mapper::{
            AllPackageChangeReason, ChangeMapper, GlobalDepsPackageChangeMapper, LockfileContents,
            PackageChanges, PackageInclusionReason,
        },
        discovery::DiscoveryResponse,
        package_graph::{ExternalDependencyChange, PackageGraph, PackageName, WorkspacePackage},
        package_json::PackageJson,
        package_manager::JsPackageManager,
        test_support::StaticPackageDiscovery,
    };
    use turborepo_run_context::Workspace;
    use turborepo_scm::SCM;
    use turborepo_style::ColorConfig;
    use turborepo_task_graph::Building;
    use turborepo_task_id::TaskId;
    use turborepo_turbo_json::{TurboJson, TurboJsonLoader};
    use turborepo_types::{TaskCommandOverride, TaskDefinition, TaskInputs};

    use super::*;
    use crate::{Package, QueryRun};

    async fn make_pkg_graph(repo_root: &AbsoluteSystemPath, packages: &[&str]) -> PackageGraph {
        let mut pkgs = HashMap::new();
        for name in packages {
            let path = repo_root.join_components(&["packages", name, "package.json"]);
            let pkg = PackageJson {
                name: Some(turborepo_spanned::Spanned::new(name.to_string())),
                ..Default::default()
            };
            pkgs.insert(path, pkg);
        }
        std::fs::write(
            repo_root.join_component("package-lock.json"),
            r#"{"lockfileVersion":3,"packages":{"":{}}}"#,
        )
        .unwrap();
        turborepo_javascript::graph_builder(repo_root, PackageJson::default())
            .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
            .with_package_jsons(Some(pkgs))
            .build()
            .await
            .unwrap()
    }

    fn make_engine(
        tasks: &[(TaskId<'static>, TaskDefinition)],
    ) -> turborepo_task_graph::TaskGraph<turborepo_task_graph::Built, TaskDefinition> {
        make_engine_with_edges(tasks, &[])
    }

    fn make_engine_with_edges(
        tasks: &[(TaskId<'static>, TaskDefinition)],
        edges: &[(TaskId<'static>, TaskId<'static>)],
    ) -> turborepo_task_graph::TaskGraph<turborepo_task_graph::Built, TaskDefinition> {
        let mut engine: turborepo_task_graph::TaskGraph<Building, TaskDefinition> =
            turborepo_task_graph::TaskGraph::new();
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

    fn make_workspace(
        repo_root: &AbsoluteSystemPath,
        pkg_dep_graph: PackageGraph,
        root_turbo_json: TurboJson,
    ) -> Workspace {
        let turbo_json_loader = TurboJsonLoader::noop(HashMap::from([(
            PackageName::Root,
            root_turbo_json.clone(),
        )]));
        Workspace {
            repo_root: repo_root.to_owned(),
            color_config: ColorConfig::new(true),
            version: "test",
            scm: SCM::new(repo_root),
            pkg_dep_graph: Arc::new(pkg_dep_graph),
            turbo_json_loader,
            root_turbo_json,
        }
    }

    fn query_task_id(task_id: &TaskId) -> QueryTaskId {
        QueryTaskId::new(task_id.package(), task_id.task())
    }

    fn engine_task_id(task_id: &QueryTaskId) -> TaskId<'static> {
        TaskId::from_static(task_id.package.clone(), task_id.task.clone())
    }

    fn query_task_nodes<'a>(
        nodes: impl IntoIterator<Item = &'a turborepo_task_graph::TaskNode>,
    ) -> Vec<QueryTaskId> {
        nodes
            .into_iter()
            .filter_map(|node| match node {
                turborepo_task_graph::TaskNode::Root => None,
                turborepo_task_graph::TaskNode::Task(task_id) => Some(query_task_id(task_id)),
            })
            .collect()
    }

    struct MockQueryRun {
        engine: turborepo_task_graph::TaskGraph<turborepo_task_graph::Built, TaskDefinition>,
        workspace: Workspace,
        affected_packages: HashMap<PackageName, PackageInclusionReason>,
        changed_files: HashSet<AnchoredSystemPathBuf>,
        recorded_calls: Arc<std::sync::Mutex<Vec<String>>>,
    }

    impl QueryRun for MockQueryRun {
        fn workspace(&self) -> &Workspace {
            &self.workspace
        }

        fn package_tags(&self, package: &PackageName) -> Vec<String> {
            self.workspace
                .turbo_json_loader
                .load(package)
                .ok()
                .flatten()
                .and_then(|config| config.tags.as_ref())
                .map(|tags| tags.iter().map(|tag| tag.as_inner().clone()).collect())
                .unwrap_or_default()
        }

        fn task_ids(&self) -> Vec<QueryTaskId> {
            self.engine.task_ids().map(query_task_id).collect()
        }

        fn task_ids_for_package(&self, package: &str) -> Vec<QueryTaskId> {
            self.recorded_calls
                .lock()
                .unwrap()
                .push(format!("task_ids_for_package:{package}"));
            self.engine
                .task_ids_for_packages(&HashSet::from([PackageName::from(package)]))
                .iter()
                .map(query_task_id)
                .collect()
        }

        fn task_definition(&self, task_id: &QueryTaskId) -> Option<&TaskDefinition> {
            self.engine.task_definition(&engine_task_id(task_id))
        }

        fn task_dependencies(&self, task_id: &QueryTaskId) -> Vec<QueryTaskId> {
            query_task_nodes(
                self.engine
                    .dependencies(&engine_task_id(task_id))
                    .into_iter()
                    .flatten(),
            )
        }

        fn task_dependents(&self, task_id: &QueryTaskId) -> Vec<QueryTaskId> {
            query_task_nodes(
                self.engine
                    .dependents(&engine_task_id(task_id))
                    .into_iter()
                    .flatten(),
            )
        }

        fn transitive_task_dependencies(&self, task_id: &QueryTaskId) -> Vec<QueryTaskId> {
            query_task_nodes(
                self.engine
                    .transitive_dependencies(&engine_task_id(task_id)),
            )
        }

        fn transitive_task_dependents(&self, task_id: &QueryTaskId) -> Vec<QueryTaskId> {
            query_task_nodes(self.engine.transitive_dependents(&engine_task_id(task_id)))
        }

        fn collect_task_dependencies(
            &self,
            task_ids: &HashSet<QueryTaskId>,
        ) -> HashSet<QueryTaskId> {
            let task_ids = task_ids.iter().map(engine_task_id).collect();
            self.engine
                .collect_task_dependencies(&task_ids)
                .iter()
                .map(query_task_id)
                .collect()
        }

        fn collect_task_dependents(&self, task_ids: &HashSet<QueryTaskId>) -> HashSet<QueryTaskId> {
            let task_ids = task_ids.iter().map(engine_task_id).collect();
            self.engine
                .collect_task_dependents(&task_ids)
                .iter()
                .map(query_task_id)
                .collect()
        }

        fn calculate_affected_packages(
            &self,
            base: Option<String>,
            head: Option<String>,
        ) -> Result<HashMap<PackageName, PackageInclusionReason>, AffectedPackagesError> {
            self.recorded_calls
                .lock()
                .unwrap()
                .push(format!("calculate_affected_packages:{base:?}:{head:?}"));
            Ok(self.affected_packages.clone())
        }

        fn changed_files(
            &self,
            base: Option<&str>,
            head: Option<&str>,
        ) -> Result<turborepo_types::TaskInputChanges, AffectedPackagesError> {
            self.recorded_calls
                .lock()
                .unwrap()
                .push(format!("changed_files:{base:?}:{head:?}"));
            Ok(turborepo_types::TaskInputChanges::from_tracked(
                self.changed_files.clone(),
            ))
        }

        fn match_tasks_against_changed_files(
            &self,
            changed_files: &turborepo_types::TaskInputChanges,
        ) -> Result<HashMap<QueryTaskId, String>, AffectedPackagesError> {
            turborepo_task_graph::match_tasks_against_changed_files(
                &self.engine,
                self.workspace.pkg_dep_graph(),
                changed_files,
            )
            .map(|matched| {
                matched
                    .into_iter()
                    .map(|(task_id, file)| (query_task_id(&task_id), file))
                    .collect()
            })
            .map_err(|error| AffectedPackagesError::Affectedness(Box::new(error)))
        }

        fn task_hashes(&self) -> turborepo_query_api::TaskHashesFuture<'_> {
            Box::pin(std::future::ready(Ok(Arc::new(HashMap::new()))))
        }

        fn check_boundaries(&self, _show_progress: bool) -> BoundariesFuture<'_> {
            unimplemented!("not needed for affected_tasks tests")
        }
    }

    async fn affected_packages_query_run(
        root: &AbsoluteSystemPath,
        affected_using_task_inputs: bool,
        filter_using_tasks: bool,
        files: &[&str],
    ) -> Arc<MockQueryRun> {
        let pkg_dep_graph =
            make_pkg_graph(root, &["app-a", "lib-a", "lib-b", "ignored", "no-tasks"]).await;
        let source_task = TaskDefinition {
            command: Some(TaskCommandOverride::Argv(vec!["echo".to_string()])),
            inputs: TaskInputs {
                globs: vec!["src/**".to_string()],
                ..Default::default()
            },
            ..Default::default()
        };
        let engine = make_engine_with_edges(
            &[
                (TaskId::new("lib-a", "build"), source_task.clone()),
                (TaskId::new("lib-a", "test"), source_task.clone()),
                (TaskId::new("lib-b", "build"), source_task.clone()),
                (TaskId::new("app-a", "build"), source_task.clone()),
                (TaskId::new("app-a", "test"), source_task.clone()),
                (TaskId::new("ignored", "build"), source_task),
                (
                    TaskId::new("//", "build"),
                    TaskDefinition {
                        inputs: TaskInputs {
                            globs: vec!["root.txt".to_string()],
                            ..Default::default()
                        },
                        ..Default::default()
                    },
                ),
            ],
            &[
                (TaskId::new("app-a", "build"), TaskId::new("lib-a", "build")),
                (TaskId::new("app-a", "test"), TaskId::new("lib-a", "build")),
                (TaskId::new("app-a", "build"), TaskId::new("lib-b", "build")),
            ],
        );
        let affected_packages = files
            .iter()
            .map(|file| {
                let package = file
                    .strip_prefix("packages/")
                    .and_then(|file| file.split('/').next())
                    .unwrap_or("//");
                (
                    PackageName::from(package),
                    PackageInclusionReason::FileChanged {
                        file: AnchoredSystemPathBuf::try_from(*file).unwrap(),
                    },
                )
            })
            .collect();
        let mut root_turbo_json = TurboJson::default();
        root_turbo_json.future_flags.affected_using_task_inputs = affected_using_task_inputs;
        root_turbo_json.future_flags.filter_using_tasks = filter_using_tasks;
        Arc::new(MockQueryRun {
            recorded_calls: Default::default(),
            engine,
            workspace: make_workspace(root, pkg_dep_graph, root_turbo_json),
            affected_packages,
            changed_files: files
                .iter()
                .map(|file| AnchoredSystemPathBuf::try_from(*file).unwrap())
                .collect(),
        })
    }

    async fn single_package_task_input_run(
        root: &AbsoluteSystemPath,
        affected_using_task_inputs: bool,
        changed_files: &[&str],
    ) -> Arc<MockQueryRun> {
        let pkg_dep_graph = make_pkg_graph(root, &[]).await;
        let engine = make_engine(&[(
            TaskId::new("//", "build"),
            TaskDefinition {
                command: Some(TaskCommandOverride::Argv(vec!["echo".to_string()])),
                inputs: TaskInputs {
                    globs: vec!["src/**".to_string()],
                    ..Default::default()
                },
                ..Default::default()
            },
        )]);
        let affected_packages = changed_files
            .first()
            .map(|file| {
                HashMap::from([(
                    PackageName::Root,
                    PackageInclusionReason::FileChanged {
                        file: AnchoredSystemPathBuf::try_from(*file).unwrap(),
                    },
                )])
            })
            .unwrap_or_default();
        let mut root_turbo_json = TurboJson::default();
        root_turbo_json.future_flags.affected_using_task_inputs = affected_using_task_inputs;
        Arc::new(MockQueryRun {
            recorded_calls: Default::default(),
            engine,
            workspace: make_workspace(root, pkg_dep_graph, root_turbo_json),
            affected_packages,
            changed_files: changed_files
                .iter()
                .map(|file| AnchoredSystemPathBuf::try_from(*file).unwrap())
                .collect(),
        })
    }

    async fn affected_packages_task_input_run(
        root: &AbsoluteSystemPath,
        affected_using_task_inputs: bool,
        changed_file: Option<&str>,
    ) -> Arc<MockQueryRun> {
        let pkg_dep_graph = make_pkg_graph(root, &["a", "b", "c"]).await;
        let build = TaskDefinition {
            command: Some(TaskCommandOverride::Argv(vec!["echo".to_string()])),
            inputs: TaskInputs {
                globs: vec!["src/**".to_string()],
                ..Default::default()
            },
            ..Default::default()
        };
        let engine = make_engine_with_edges(
            &[
                (TaskId::new("a", "build"), build.clone()),
                (TaskId::new("b", "build"), build),
            ],
            &[(TaskId::new("b", "build"), TaskId::new("a", "build"))],
        );
        let mut affected_packages = HashMap::new();
        if let Some(file) = changed_file {
            let package = file
                .strip_prefix("packages/")
                .and_then(|file| file.split('/').next())
                .unwrap();
            affected_packages.insert(
                PackageName::from(package),
                PackageInclusionReason::FileChanged {
                    file: AnchoredSystemPathBuf::try_from(file).unwrap(),
                },
            );
            if package == "a" {
                affected_packages.insert(
                    PackageName::from("b"),
                    PackageInclusionReason::DependencyChanged {
                        dependency: PackageName::from("a"),
                    },
                );
            }
        }
        let mut root_turbo_json = TurboJson::default();
        root_turbo_json.future_flags.affected_using_task_inputs = affected_using_task_inputs;
        Arc::new(MockQueryRun {
            recorded_calls: Default::default(),
            engine,
            workspace: make_workspace(root, pkg_dep_graph, root_turbo_json),
            affected_packages,
            changed_files: changed_file
                .into_iter()
                .map(|file| AnchoredSystemPathBuf::try_from(file).unwrap())
                .collect(),
        })
    }

    /// Observed Go scopes, not Go discovery: the graph and query run are
    /// injected.
    struct MemoryGoContributor {
        root: turbopath::AbsoluteSystemPathBuf,
        resolve_external: bool,
    }

    impl turborepo_repository::toolchain::RepositoryContributor for MemoryGoContributor {
        fn id(&self) -> turborepo_repository::toolchain::ToolchainId {
            turborepo_repository::toolchain::ToolchainId::GO
        }

        fn discover_packages(
            &self,
        ) -> Result<
            turborepo_repository::toolchain::DiscoveredPackages,
            turborepo_repository::toolchain::Error,
        > {
            use turborepo_go::{
                self as go, GoModule, native_tasks_for_module, native_tasks_for_workspace,
            };
            use turborepo_repository::{
                external_resolution::{
                    ExternalPackageIdentity, ExternalResolutionData, ExternalResolutionDomain,
                    PackageResolution, ResolutionCompleteness,
                },
                relationships::{DependencyKind, Relationship},
                toolchain::{DiscoveredPackage, DiscoveredPackages, ToolchainId, WorkspaceRoot},
            };

            let root = self.root.clone();
            let resolve_external = self.resolve_external;
            {
                let module = |dir: &[&str], name: &str, relationships| GoModule {
                    module_path: format!("example.com/{name}"),
                    manifest_path: root.join_components(dir).join_component("go.mod"),
                    relationships,
                    runnable_target: (name == "api").then(|| ".".to_string()),
                    root_source_inputs: Some(HashSet::new()),
                };
                let modules = [
                    module(
                        &["apps", "api"],
                        "api",
                        vec![Relationship::internal("lib", DependencyKind::Production)],
                    ),
                    module(&["packages", "lib"], "lib", vec![]),
                ];
                let mut packages = modules
                    .iter()
                    .map(|module| {
                        DiscoveredPackage::package(
                            Some(module.module_path.rsplit('/').next().unwrap().to_string()),
                            module.manifest_path.clone(),
                        )
                        .with_native_relationships(module.relationships.clone())
                        .with_native_tasks(native_tasks_for_module(module))
                    })
                    .collect::<Vec<_>>();
                packages.push(
                    DiscoveredPackage::aggregate(
                        "go-workspace".to_string(),
                        root.join_component("go.work"),
                    )
                    .with_native_relationships(vec![
                        Relationship::internal("api", DependencyKind::Production),
                        Relationship::internal("lib", DependencyKind::Production),
                    ])
                    .with_native_tasks(native_tasks_for_workspace()),
                );
                let discovered =
                    DiscoveredPackages::new(packages, vec![WorkspaceRoot::new("go", root)]);
                if !resolve_external {
                    return Ok(discovered);
                }
                let go = ExternalPackageIdentity::new("go", "go1.24.0").with_human_name("go");
                let members = ["api", "lib", "go-workspace"];
                Ok(
                    discovered.with_external_resolution(ExternalResolutionDomain::new(
                        go::RESOLUTION_DOMAIN.clone(),
                        ToolchainId::GO,
                        AnchoredSystemPathBuf::default(),
                        members.into_iter().map(str::to_string),
                        [AnchoredSystemPathBuf::try_from("go.work").unwrap()],
                        ExternalResolutionData::Resolved {
                            completeness: ResolutionCompleteness::Complete,
                            packages: members
                                .into_iter()
                                .map(|name| PackageResolution::new(name, [go.clone()]))
                                .collect(),
                        },
                    )),
                )
            }
        }

        fn discover_package_scopes(
            &self,
        ) -> Result<
            turborepo_repository::toolchain::DiscoveredPackageScopes,
            turborepo_repository::toolchain::Error,
        > {
            use turborepo_repository::toolchain::DiscoveredPackageScopes;
            {
                let packages = self.discover_packages()?;
                Ok(DiscoveredPackageScopes::from_full_observation(
                    packages.packages(),
                    packages.workspace_roots(),
                ))
            }
        }
    }

    #[tokio::test]
    async fn injected_go_graph_queries_packages_tasks_and_scriptless_aggregate_entries() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        let graph = turborepo_javascript::graph_builder_optional(root, None)
            .with_allow_no_package_manager(true)
            .with_contributor(Arc::new(MemoryGoContributor {
                root: root.to_owned(),
                resolve_external: false,
            }))
            .build()
            .await
            .unwrap();
        let engine = make_engine_with_edges(
            &[
                (TaskId::new("api", "build"), TaskDefinition::default()),
                (TaskId::new("api", "test"), TaskDefinition::default()),
                (TaskId::new("lib", "build"), TaskDefinition::default()),
                (TaskId::new("lib", "test"), TaskDefinition::default()),
                (
                    TaskId::new("go-workspace", "build"),
                    TaskDefinition::default(),
                ),
            ],
            &[
                (TaskId::new("api", "build"), TaskId::new("lib", "build")),
                (TaskId::new("api", "test"), TaskId::new("lib", "test")),
            ],
        );
        let run: Arc<dyn QueryRun> = Arc::new(MockQueryRun {
            engine,
            workspace: make_workspace(root, graph, TurboJson::default()),
            affected_packages: HashMap::new(),
            changed_files: HashSet::new(),
            recorded_calls: Default::default(),
        });
        let data = query_data(
            run,
            "{ packages { items { name path directDependencies { items { name } } \
             directDependents { items { name } } tasks { items { name fullName script command \
             directDependencies { items { fullName command } } } } } } packageGraph { nodes { \
             items { name } } edges { items { source target } } } package(name: \"go-workspace\") \
             { name tasks { items { name command directDependencies { items { fullName } } } } } }",
        )
        .await;
        let packages = data["packages"]["items"].as_array().unwrap();
        assert_eq!(packages.len(), 3, "aggregate is a queryable scope: {data}");
        let api = packages.iter().find(|pkg| pkg["name"] == "api").unwrap();
        let lib = packages.iter().find(|pkg| pkg["name"] == "lib").unwrap();
        let workspace = packages
            .iter()
            .find(|pkg| pkg["name"] == "go-workspace")
            .unwrap();
        assert_eq!(
            workspace["directDependencies"]["items"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        assert_eq!(
            workspace["tasks"]["items"],
            serde_json::json!([{
                "name": "build", "fullName": "go-workspace#build", "script": null,
                "command": null, "directDependencies": {"items": []}
            }])
        );
        assert_eq!(api["path"], "apps/api");
        assert_eq!(lib["path"], "packages/lib");
        assert_eq!(api["directDependencies"]["items"][0]["name"], "lib");
        assert_eq!(lib["directDependents"]["items"][0]["name"], "api");
        let tasks = api["tasks"]["items"].as_array().unwrap();
        let build = tasks.iter().find(|task| task["name"] == "build").unwrap();
        assert_eq!(build["fullName"], "api#build");
        assert!(build["script"].is_null(), "native tasks are not JS scripts");
        assert_eq!(build["command"], "go build .");
        assert_eq!(
            build["directDependencies"]["items"][0]["fullName"],
            "lib#build"
        );
        assert_eq!(
            build["directDependencies"]["items"][0]["command"],
            "go build ./..."
        );
        let test = tasks.iter().find(|task| task["name"] == "test").unwrap();
        assert_eq!(test["command"], "go test ./...");
        assert_eq!(
            test["directDependencies"]["items"][0]["fullName"],
            "lib#test"
        );
        assert_eq!(
            data["packageGraph"]["nodes"]["items"]
                .as_array()
                .unwrap()
                .len(),
            3
        );
        assert!(
            data["packageGraph"]["edges"]["items"]
                .as_array()
                .unwrap()
                .iter()
                .any(|edge| edge["source"] == "api" && edge["target"] == "lib")
        );
        assert_eq!(data["package"]["name"], "go-workspace");
        assert_eq!(
            data["package"]["tasks"]["items"],
            serde_json::json!([{
                "name": "build", "command": null, "directDependencies": {"items": []}
            }])
        );
    }

    #[derive(Debug)]
    struct PicocolorsLockfile;

    impl turborepo_lockfiles::Lockfile for PicocolorsLockfile {
        fn resolve_package(
            &self,
            _workspace_path: &str,
            name: &str,
            _version: &str,
        ) -> Result<Option<turborepo_lockfiles::Package>, turborepo_lockfiles::Error> {
            Ok((name == "picocolors")
                .then(|| turborepo_lockfiles::Package::new("picocolors@1.1.1", "1.1.1")))
        }

        fn all_dependencies(
            &self,
            _key: &str,
        ) -> Result<
            Option<std::borrow::Cow<'_, std::collections::BTreeMap<String, String>>>,
            turborepo_lockfiles::Error,
        > {
            Ok(None)
        }

        fn subgraph(
            &self,
            _workspaces: &[String],
            _packages: &[String],
        ) -> Result<Box<dyn turborepo_lockfiles::Lockfile>, turborepo_lockfiles::Error> {
            unreachable!("graph construction does not prune")
        }

        fn encode(&self) -> Result<Vec<u8>, turborepo_lockfiles::Error> {
            unreachable!("graph construction does not encode")
        }

        fn global_change(&self, _other: &dyn turborepo_lockfiles::Lockfile) -> bool {
            unreachable!("graph construction does not compare lockfiles")
        }

        fn turbo_version(&self) -> Option<String> {
            None
        }
    }

    #[tokio::test]
    async fn injected_mixed_graph_keeps_external_resolution_domains_separate() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        let js_manifest = root.join_components(&["packages", "js-pkg", "package.json"]);
        let js_package = PackageJson::from_value(serde_json::json!({
            "name": "js-pkg",
            "dependencies": { "picocolors": "1.1.1" }
        }))
        .unwrap();
        let graph = turborepo_javascript::graph_builder(
            root,
            PackageJson::from_value(serde_json::json!({ "name": "root" })).unwrap(),
        )
        .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
        .with_package_jsons(Some(HashMap::from([(js_manifest, js_package)])))
        .with_lockfile(Some(Box::new(PicocolorsLockfile)))
        .with_contributor(Arc::new(MemoryGoContributor {
            root: root.to_owned(),
            resolve_external: true,
        }))
        .build()
        .await
        .unwrap();
        let run: Arc<dyn QueryRun> = Arc::new(MockQueryRun {
            engine: make_engine(&[]),
            workspace: make_workspace(root, graph, TurboJson::default()),
            affected_packages: HashMap::new(),
            changed_files: HashSet::new(),
            recorded_calls: Default::default(),
        });
        let data = query_data(
            run,
            "{ externalDependencies { items { name internalDependents { items { name } } } } }",
        )
        .await;
        let external = data["externalDependencies"]["items"].as_array().unwrap();
        assert_eq!(external.len(), 2, "unexpected external identities: {data}");
        let names = |external_name: &str| {
            let dependency = external
                .iter()
                .find(|item| item["name"] == external_name)
                .unwrap_or_else(|| panic!("missing {external_name}: {data}"));
            dependency["internalDependents"]["items"]
                .as_array()
                .unwrap()
                .iter()
                .map(|pkg| pkg["name"].as_str().unwrap().to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(names("go"), ["api", "go-workspace", "lib"]);
        assert_eq!(names("picocolors@1.1.1"), ["js-pkg"]);
    }

    async fn query_data(run: Arc<dyn QueryRun>, query: &str) -> serde_json::Value {
        let result = crate::execute_query(run, query, None).await.unwrap();
        let result: serde_json::Value = serde_json::from_str(&result.result_json).unwrap();
        assert!(result.get("errors").is_none(), "{result}");
        result["data"].clone()
    }

    async fn task_paths_run(root: &AbsoluteSystemPath) -> Arc<MockQueryRun> {
        use turborepo_spanned::Spanned;
        use turborepo_types::ExperimentalCIConfig;

        let packages = ["web", "api", "real"]
            .into_iter()
            .map(|name| {
                let mut pkg = PackageJson {
                    name: Some(Spanned::new(name.to_string())),
                    ..Default::default()
                };
                if name == "real" {
                    pkg.scripts.insert(
                        "deployment".to_string(),
                        Spanned::new("vercel deploy".to_string()),
                    );
                }
                (
                    root.join_components(&["packages", name, "package.json"]),
                    pkg,
                )
            })
            .collect();
        let graph = turborepo_javascript::graph_builder(root, PackageJson::default())
            .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
            .with_package_jsons(Some(packages))
            .build()
            .await
            .unwrap();
        let check = TaskDefinition {
            experimental_ci: Some(ExperimentalCIConfig::Enabled(true)),
            command: Some(TaskCommandOverride::Argv(vec![
                "run".into(),
                "check".into(),
            ])),
            ..Default::default()
        };
        let web = TaskId::new("web", "check");
        let api = TaskId::new("api", "check");
        let prepare = TaskId::new("web", "prepare");
        let build = TaskId::new("web", "build");
        let web_deploy = TaskId::new("web", "deployment");
        let api_deploy = TaskId::new("api", "deployment");
        let real = TaskId::new("real", "deployment");
        let engine = make_engine_with_edges(
            &[
                (web.clone(), check.clone()),
                (prepare.clone(), TaskDefinition::default()),
                (web_deploy.clone(), TaskDefinition::default()),
                (real.clone(), TaskDefinition::default()),
                (
                    build.clone(),
                    TaskDefinition {
                        command: Some(TaskCommandOverride::Argv(vec!["build".into()])),
                        ..Default::default()
                    },
                ),
                (api_deploy.clone(), TaskDefinition::default()),
                (api.clone(), check),
            ],
            &[
                (web.clone(), prepare.clone()),
                (web.clone(), api_deploy.clone()),
                (web.clone(), build.clone()),
                (web, real),
                (api, prepare.clone()),
                (prepare.clone(), web_deploy.clone()),
                (prepare, api_deploy),
                (web_deploy, build),
            ],
        );
        Arc::new(MockQueryRun {
            engine,
            workspace: make_workspace(root, graph, TurboJson::default()),
            affected_packages: HashMap::new(),
            changed_files: HashSet::new(),
            recorded_calls: Default::default(),
        })
    }

    #[tokio::test]
    async fn task_paths_keep_shared_non_ci_steps_and_prune_only_path_edges() {
        use serde_json::json;

        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        let data = query_data(task_paths_run(root).await, r#"{
            tasks(filter: {equal: {field: EXPERIMENTAL_CI, value: true}}) {
                length items { fullName directDependencies { items { fullName } } }
                withDependencies { length items { fullName } }
                scripts: withDependencies(filter: {equal: {field: COMMAND, value: "vercel deploy"}}) {
                    length items { fullName }
                }
                pathsTo(filter: {and: [
                    {equal: {field: NAME, value: "deployment"}},
                    {equal: {field: COMMAND, value: null}}
                ]}) { length items { fullName directDependencies { items { fullName } } } }
            }
            package(name: "web") {
                tasks(filter: {equal: {field: NAME, value: "check"}}) {
                    items { fullName directDependencies { items { fullName } } }
                }
            }
            affectedTasks { length }
        }"#).await;
        let tasks = &data["tasks"];
        let node = |name: &str, deps: &[&str]| {
            let items = deps
                .iter()
                .map(|dep| json!({"fullName": dep}))
                .collect::<Vec<_>>();
            json!({"fullName": name, "directDependencies": {"items": items}})
        };
        let web = node(
            "web#check",
            &[
                "api#deployment",
                "real#deployment",
                "web#build",
                "web#prepare",
            ],
        );
        assert_eq!(tasks["length"], 2);
        assert_eq!(
            tasks["items"],
            json!([node("api#check", &["web#prepare"]), web])
        );
        assert_eq!(data["package"]["tasks"]["items"], json!([web]));
        assert_eq!(data["affectedTasks"]["length"], 0);
        assert_eq!(
            tasks["withDependencies"],
            json!({"length": 7, "items": [
                {"fullName": "api#check"}, {"fullName": "api#deployment"},
                {"fullName": "real#deployment"}, {"fullName": "web#build"},
                {"fullName": "web#check"}, {"fullName": "web#deployment"},
                {"fullName": "web#prepare"}
            ]})
        );
        assert_eq!(
            tasks["scripts"],
            json!({"length": 1, "items": [{"fullName": "real#deployment"}]})
        );
        assert_eq!(
            tasks["pathsTo"],
            json!({"length": 5, "items": [
                node("api#check", &["web#prepare"]),
                node("api#deployment", &[]),
                node("web#check", &["api#deployment", "web#prepare"]),
                node("web#deployment", &[]),
                node("web#prepare", &["api#deployment", "web#deployment"])
            ]})
        );
    }

    #[tokio::test]
    async fn task_paths_include_self_and_return_empty_for_missing_or_unreachable_endpoints() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        let data = query_data(task_paths_run(root).await, r#"{
            tasks(filter: {equal: {field: FULL_NAME, value: "api#check"}}) {
                same: pathsTo(filter: {equal: {field: COMMAND, value: "run check"}}) {
                    length items { fullName directDependencies { length } }
                }
                missing: pathsTo(filter: {equal: {field: NAME, value: "missing"}}) { length items { fullName } }
                unreachable: pathsTo(filter: {equal: {field: FULL_NAME, value: "web#check"}}) { length items { fullName } }
            }
            empty: tasks(filter: {equal: {field: NAME, value: "missing"}}) {
                pathsTo(filter: {}) { length items { fullName } }
            }
        }"#).await;
        assert_eq!(
            data["tasks"]["same"],
            serde_json::json!({"length": 1, "items": [
                {"fullName": "api#check", "directDependencies": {"length": 0}}
            ]})
        );
        for result in [
            &data["tasks"]["missing"],
            &data["tasks"]["unreachable"],
            &data["empty"]["pathsTo"],
        ] {
            assert_eq!(result, &serde_json::json!({"length": 0, "items": []}));
        }
    }

    async fn tagged_query_run(root: &AbsoluteSystemPath) -> Arc<MockQueryRun> {
        let packages = ["app-a", "lib-a", "lib-b"]
            .into_iter()
            .map(|name| {
                (
                    root.join_components(&["packages", name, "package.json"]),
                    PackageJson {
                        name: Some(turborepo_spanned::Spanned::new(name.to_string())),
                        scripts: std::collections::BTreeMap::from([(
                            "build".to_string(),
                            turborepo_spanned::Spanned::new("echo build".to_string()),
                        )]),
                        ..Default::default()
                    },
                )
            })
            .collect();
        let graph = turborepo_javascript::graph_builder(root, PackageJson::default())
            .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
            .with_package_jsons(Some(packages))
            .build()
            .await
            .unwrap();
        let mut run = MockQueryRun {
            engine: make_engine(&[]),
            workspace: make_workspace(root, graph, TurboJson::default()),
            affected_packages: Default::default(),
            changed_files: Default::default(),
            recorded_calls: Default::default(),
        };
        let definition = |tags: &[&str]| TaskDefinition {
            tags: tags.iter().map(|tag| tag.to_string()).collect(),
            ..Default::default()
        };
        run.engine = make_engine_with_edges(
            &[
                (
                    TaskId::new("app-a", "build"),
                    definition(&["deploy", "shared"]),
                ),
                (
                    TaskId::new("lib-a", "build"),
                    definition(&["compile", "shared"]),
                ),
                (TaskId::new("lib-b", "build"), definition(&[])),
            ],
            &[
                (TaskId::new("app-a", "build"), TaskId::new("lib-a", "build")),
                (TaskId::new("app-a", "build"), TaskId::new("lib-b", "build")),
            ],
        );
        let config = |tags: &[&str]| {
            let mut config = TurboJson::default();
            config.tags = Some(turborepo_spanned::Spanned::new(
                tags.iter()
                    .map(|tag| turborepo_spanned::Spanned::new(tag.to_string()))
                    .collect(),
            ));
            config
        };
        run.workspace.turbo_json_loader = TurboJsonLoader::noop(HashMap::from([
            (PackageName::Root, run.workspace.root_turbo_json.clone()),
            (
                PackageName::from("app-a"),
                config(&["application", "shared"]),
            ),
            (PackageName::from("lib-a"), config(&["library", "shared"])),
        ]));
        Arc::new(run)
    }

    async fn tagged_filter_query_run(root: &AbsoluteSystemPath) -> Arc<MockQueryRun> {
        let mut run = Arc::try_unwrap(
            affected_packages_query_run(root, true, false, &["packages/lib-a/src/index.ts"]).await,
        )
        .ok()
        .unwrap();
        let definition = |tags: &[&str]| TaskDefinition {
            tags: tags.iter().map(|tag| tag.to_string()).collect(),
            command: Some(TaskCommandOverride::Argv(vec!["echo".to_string()])),
            inputs: TaskInputs {
                globs: vec!["src/**".to_string()],
                ..Default::default()
            },
            ..Default::default()
        };
        run.engine = make_engine_with_edges(
            &[
                (
                    TaskId::new("app-a", "build"),
                    definition(&["deploy", "shared"]),
                ),
                (
                    TaskId::new("lib-a", "build"),
                    definition(&["compile", "shared"]),
                ),
                (TaskId::new("lib-b", "build"), definition(&[])),
            ],
            &[
                (TaskId::new("app-a", "build"), TaskId::new("lib-a", "build")),
                (TaskId::new("app-a", "build"), TaskId::new("lib-b", "build")),
            ],
        );
        let config = |tags: &[&str]| {
            let mut config = TurboJson::default();
            config.tags = Some(turborepo_spanned::Spanned::new(
                tags.iter()
                    .map(|tag| turborepo_spanned::Spanned::new(tag.to_string()))
                    .collect(),
            ));
            config
        };
        run.workspace.turbo_json_loader = TurboJsonLoader::noop(HashMap::from([
            (PackageName::Root, run.workspace.root_turbo_json.clone()),
            (
                PackageName::from("app-a"),
                config(&["application", "shared"]),
            ),
            (PackageName::from("lib-a"), config(&["library", "shared"])),
        ]));
        Arc::new(run)
    }

    #[tokio::test]
    async fn query_tags_metadata_keeps_task_and_package_labels_separate() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        let run = tagged_query_run(root).await;
        let data = query_data(
            run,
            r#"{
            package(name: "app-a") {
                tags
                tasks { items { fullName tags package { tags }
                    directDependencies { items { fullName tags package { tags } } }
                } }
            }
            untagged: package(name: "lib-b") { tags tasks { items { tags } } }
        }"#,
        )
        .await;
        assert_eq!(
            data["package"]["tags"],
            serde_json::json!(["application", "shared"])
        );
        assert_eq!(
            data["package"]["tasks"]["items"],
            serde_json::json!([{
                "fullName": "app-a#build", "tags": ["deploy", "shared"],
                "package": {"tags": ["application", "shared"]},
                "directDependencies": {"items": [
                    {"fullName": "lib-a#build", "tags": ["compile", "shared"],
                        "package": {"tags": ["library", "shared"]}},
                    {"fullName": "lib-b#build", "tags": [], "package": {"tags": []}}
                ]}
            }])
        );
        assert_eq!(
            data["untagged"],
            serde_json::json!({"tags": [], "tasks": {"items": [{"tags": []}]}})
        );
    }

    #[tokio::test]
    async fn query_tags_exposure_and_package_predicates_are_distinct() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        let run = tagged_filter_query_run(root).await;
        let data = query_data(run, r#"{
            packages(filter: {has: {field: TAG, value: "library"}}) {
                length items { name tags }
            }
            taskOnly: packages(filter: {has: {field: TAG, value: "compile"}}) { length }
            composed: packages(filter: {
                or: [{has: {field: TAG, value: "library"}}, {has: {field: TAG, value: "application"}}],
                not: {equal: {field: NAME, value: "app-a"}}
            }) { length items { name } }
            wrongType: packages(filter: {has: {field: TAG, value: 42}}) { length }
            caseSensitive: packages(filter: {has: {field: TAG, value: "Library"}}) { length }
            package(name: "lib-b") { tags }
            packageGraph(filter: {has: {field: TAG, value: "library"}}) { nodes { length items { name } } }
            affectedPackages(filter: {has: {field: TAG, value: "library"}}) { length items { name tags } }
            affectedTasks(taskFilter: {has: {field: TAG, value: "library"}}) {
                length items { fullName tags package { tags } }
            }
        }"#).await;
        assert_eq!(
            data["packages"],
            serde_json::json!({
                "length": 1, "items": [{"name": "lib-a", "tags": ["library", "shared"]}]
            })
        );
        assert_eq!(data["taskOnly"]["length"], 0);
        assert_eq!(
            data["composed"]["items"],
            serde_json::json!([{"name": "lib-a"}])
        );
        assert_eq!(data["wrongType"]["length"], 0);
        assert_eq!(data["caseSensitive"]["length"], 0);
        assert_eq!(data["package"]["tags"], serde_json::json!([]));
        assert_eq!(
            data["packageGraph"]["nodes"],
            serde_json::json!({
                "length": 1, "items": [{"name": "lib-a"}]
            })
        );
        assert_eq!(data["affectedPackages"], data["packages"]);
        assert_eq!(
            data["affectedTasks"],
            serde_json::json!({
                "length": 1, "items": [{"fullName": "lib-a#build", "tags": ["compile", "shared"],
                    "package": {"tags": ["library", "shared"]}}]
            })
        );
    }

    #[tokio::test]
    async fn query_experimental_ci_predicates_compare_resolved_json_before_dependencies() {
        use turborepo_types::ExperimentalCIConfig;

        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        let graph = make_pkg_graph(root, &["app"]).await;
        let definition = |experimental_ci| TaskDefinition {
            experimental_ci,
            command: Some(TaskCommandOverride::Argv(vec!["echo".to_string()])),
            ..Default::default()
        };
        let options = serde_json::json!({"nested": {"enabled": false}, "jobs": [1, "test"]});
        let engine = make_engine_with_edges(
            &[
                (
                    TaskId::new("app", "true"),
                    definition(Some(ExperimentalCIConfig::Enabled(true))),
                ),
                (
                    TaskId::new("app", "false"),
                    definition(Some(ExperimentalCIConfig::Enabled(false))),
                ),
                (
                    TaskId::new("app", "object"),
                    definition(Some(ExperimentalCIConfig::Options(
                        options.as_object().unwrap().clone(),
                    ))),
                ),
                (TaskId::new("app", "unset"), definition(None)),
            ],
            &[
                (TaskId::new("app", "true"), TaskId::new("app", "false")),
                (TaskId::new("app", "true"), TaskId::new("app", "unset")),
            ],
        );
        let run = Arc::new(MockQueryRun {
            engine,
            workspace: make_workspace(root, graph, TurboJson::default()),
            affected_packages: HashMap::from([(
                PackageName::from("app"),
                PackageInclusionReason::FileChanged {
                    file: AnchoredSystemPathBuf::try_from("packages/app/changed.ts").unwrap(),
                },
            )]),
            changed_files: HashSet::new(),
            recorded_calls: Default::default(),
        });
        let data = query_data(run, r#"{
            package(name: "app") {
                yes: tasks(filter: {equal: {field: EXPERIMENTAL_CI, value: true}}) { items { name experimentalCI } }
                no: tasks(filter: {equal: {field: EXPERIMENTAL_CI, value: false}}) { items { name experimentalCI } }
                unset: tasks(filter: {equal: {field: EXPERIMENTAL_CI, value: null}}) { items { name experimentalCI } }
                object: tasks(filter: {equal: {field: EXPERIMENTAL_CI, value: {jobs: [1, "test"], nested: {enabled: false}}}}) { items { name experimentalCI } }
                partial: tasks(filter: {equal: {field: EXPERIMENTAL_CI, value: {nested: {enabled: false}}}}) { length }
                invalid: tasks(filter: {equal: {field: EXPERIMENTAL_CI, value: "true"}}) { length }
                notNull: tasks(filter: {notEqual: {field: EXPERIMENTAL_CI, value: null}}) { items { name } }
                notFalse: tasks(filter: {notEqual: {field: EXPERIMENTAL_CI, value: false}}) { items { name } }
            }
            affectedTasks(taskFilter: {and: [
                {notEqual: {field: EXPERIMENTAL_CI, value: null}},
                {notEqual: {field: EXPERIMENTAL_CI, value: false}}
            ]}) { withDependencies { items { fullName experimentalCI } } }
        }"#).await;
        for (alias, name, value) in [
            ("yes", "true", serde_json::json!(true)),
            ("no", "false", serde_json::json!(false)),
            ("unset", "unset", serde_json::Value::Null),
            ("object", "object", options.clone()),
        ] {
            assert_eq!(
                data["package"][alias]["items"],
                serde_json::json!([
                    {"name": name, "experimentalCI": value}
                ])
            );
        }
        for alias in ["partial", "invalid"] {
            assert_eq!(data["package"][alias]["length"], 0);
        }
        assert_eq!(
            data["package"]["notNull"]["items"],
            serde_json::json!([
                {"name":"false"}, {"name":"object"}, {"name":"true"}
            ])
        );
        assert_eq!(
            data["package"]["notFalse"]["items"],
            serde_json::json!([
                {"name":"object"}, {"name":"true"}, {"name":"unset"}
            ])
        );
        assert_eq!(
            data["affectedTasks"]["withDependencies"]["items"],
            serde_json::json!([
                {"fullName":"app#false", "experimentalCI":false},
                {"fullName":"app#object", "experimentalCI":options},
                {"fullName":"app#true", "experimentalCI":true},
                {"fullName":"app#unset", "experimentalCI":null}
            ])
        );
    }

    #[tokio::test]
    async fn query_tags_task_predicates_select_before_prerequisite_expansion() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        let run = tagged_filter_query_run(root).await;
        let data = query_data(run, r#"{
            affectedTasks(tasks: ["build"], filter: {equal: {field: NAME, value: "app-a"}},
                taskFilter: {and: [{has: {field: TAG, value: "deploy"}},
                    {or: [{has: {field: TAG, value: "application"}}, {has: {field: TAG, value: "missing"}}]}],
                    not: {has: {field: TAG, value: "compile"}},
                    equal: {field: FULL_NAME, value: "app-a#build"},
                    notEqual: {field: NAME, value: "test"}}
            ) {
                length items {
                    fullName tags
                    directDependencies(filter: {has: {field: TAG, value: "compile"}}) { length items { fullName } }
                    allDependencies(filter: {has: {field: TAG, value: "library"}}) { length }
                    indirectDependencies(filter: {}) { length }
                    directDependents(filter: {has: {field: TAG, value: "deploy"}}) { length }
                    allDependents(filter: {has: {field: TAG, value: "application"}}) { length }
                    indirectDependents(filter: {has: {field: TAG, value: "missing"}}) { length }
                }
                withDependencies(filter: {has: {field: TAG, value: "shared"}}) { length items { fullName } }
            }
            noMatch: affectedTasks(taskFilter: {has: {field: TAG, value: "missing"}}) { length }
            wrongType: affectedTasks(taskFilter: {has: {field: TAG, value: 42}}) { length }
            caseSensitive: affectedTasks(taskFilter: {has: {field: TAG, value: "Deploy"}}) { length }
            intersect: affectedTasks(filter: {has: {field: TAG, value: "library"}},
                taskFilter: {has: {field: TAG, value: "deploy"}}) { length }
        }"#).await;
        let affected = &data["affectedTasks"];
        assert_eq!(
            affected["length"], 3,
            "unmatched prerequisites must remain scheduled"
        );
        let items = affected["items"].as_array().unwrap();
        assert_eq!(
            items
                .iter()
                .map(|item| item["fullName"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["app-a#build", "lib-a#build", "lib-b#build"]
        );
        assert_eq!(
            items[0]["directDependencies"],
            serde_json::json!({
                "length": 1, "items": [{"fullName": "lib-a#build"}]
            })
        );
        assert_eq!(items[0]["allDependencies"]["length"], 1);
        assert_eq!(items[0]["indirectDependencies"]["length"], 0);
        assert_eq!(items[1]["directDependents"]["length"], 1);
        assert_eq!(items[1]["allDependents"]["length"], 1);
        assert_eq!(items[1]["indirectDependents"]["length"], 0);
        assert_eq!(items[2]["tags"], serde_json::json!([]));
        assert_eq!(
            affected["withDependencies"],
            serde_json::json!({
                "length": 2, "items": [{"fullName": "app-a#build"}, {"fullName": "lib-a#build"}]
            })
        );
        for alias in ["noMatch", "wrongType", "caseSensitive", "intersect"] {
            assert_eq!(data[alias]["length"], 0, "{alias}: {data}");
        }
    }

    #[tokio::test]
    async fn affected_tasks_query_filters_fixed_files_and_forwards_base_head() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        let run = affected_packages_query_run(
            root,
            true,
            false,
            &["packages/lib-a/src/index.ts", "packages/lib-b/src/index.ts"],
        )
        .await;
        let data = query_data(
            run.clone(),
            r#"{
                affectedTasks(
                    base: "main",
                    head: "HEAD",
                    tasks: ["test"],
                    filter: { equal: { field: NAME, value: "lib-a" } }
                ) {
                    length
                    items { fullName package { name } reason { __typename } }
                }
            }"#,
        )
        .await;
        let items = data["affectedTasks"]["items"].as_array().unwrap();
        let task_names: HashSet<_> = items
            .iter()
            .map(|item| item["fullName"].as_str().unwrap())
            .collect();
        assert_eq!(data["affectedTasks"]["length"], 1);
        assert!(task_names.contains("lib-a#test"));
        assert!(!task_names.contains("app-a#test"));

        {
            let calls = run.recorded_calls.lock().unwrap();
            assert!(calls.contains(
                &"calculate_affected_packages:Some(\"main\"):Some(\"HEAD\")".to_string()
            ));
            assert!(calls.contains(&"changed_files:Some(\"main\"):Some(\"HEAD\")".to_string()));
        }

        let no_matching_task = query_data(
            run,
            r#"{
                affectedTasks(
                    tasks: ["test"],
                    filter: { equal: { field: NAME, value: "lib-b" } }
                ) {
                    length
                    items { fullName }
                }
            }"#,
        )
        .await;
        assert_eq!(no_matching_task["affectedTasks"]["length"], 0);
    }

    #[tokio::test]
    async fn affected_tasks_query_respects_task_input_flags_with_fixed_files() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        for (affected_using_task_inputs, filter_using_tasks, expected) in
            [(false, false, 2), (true, false, 0), (false, true, 0)]
        {
            let run = affected_packages_query_run(
                root,
                affected_using_task_inputs,
                filter_using_tasks,
                &["packages/lib-a/README.md"],
            )
            .await;
            let data = query_data(
                run,
                "{ affectedTasks { length items { fullName reason { __typename } } } }",
            )
            .await;
            assert_eq!(
                data["affectedTasks"]["length"], expected,
                "unexpected result for affectedUsingTaskInputs={affected_using_task_inputs}, \
                 filterUsingTasks={filter_using_tasks}"
            );
        }

        let root_package_change =
            affected_packages_query_run(root, true, false, &["package.json"]).await;
        let data = query_data(
            root_package_change,
            "{ affectedTasks { length items { fullName } } }",
        )
        .await;
        assert_eq!(data["affectedTasks"]["length"], 0);
    }

    #[tokio::test]
    async fn affected_tasks_root_input_combinations_preserve_selection_reason_and_identity() {
        for affected_using_task_inputs in [false, true] {
            for changed_files in [
                &[][..],
                &["README.md"][..],
                &["src/index.js"][..],
                &["README.md", "src/index.js"][..],
            ] {
                let case = format!(
                    "affectedUsingTaskInputs={affected_using_task_inputs}, \
                     changed_files={changed_files:?}"
                );
                let tmp = tempfile::tempdir().unwrap();
                let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
                let run =
                    single_package_task_input_run(root, affected_using_task_inputs, changed_files)
                        .await;
                let changed = crate::RepositoryQuery::new(run)
                    .affected_tasks(None, None, None, None, None)
                    .await
                    .unwrap();
                let source_changed = changed_files.contains(&"src/index.js");
                let selected =
                    source_changed || (!affected_using_task_inputs && !changed_files.is_empty());
                assert_eq!(changed.length, usize::from(selected), "{case}");
                assert_eq!(changed.items.len(), changed.length, "{case}");
                let Some(item) = changed.items.first() else {
                    continue;
                };
                assert_eq!(item.task.full_name_string(), "//#build", "{case}");
                assert_eq!(item.task.name, "build", "{case}");
                assert_eq!(item.task.package.get_name().to_string(), "//", "{case}");
                match &item.reason {
                    crate::TaskChangeReason::TaskFileChanged(reason) => {
                        assert!(source_changed, "{case}: selected for a non-input file");
                        assert_eq!(reason.file_path, "src/index.js", "{case}");
                    }
                    crate::TaskChangeReason::TaskAllChanged(_) => {
                        assert!(
                            !affected_using_task_inputs && !source_changed,
                            "{case}: unexpected package fallback reason"
                        );
                    }
                    _ => panic!("unexpected reason for {case}"),
                }
            }
        }
    }

    /// One workspace with many configured tasks and one long script nothing
    /// asks for. Representing each affected task used to rebuild and clone the
    /// workspace's whole script table, so the cost grew with tasks × script
    /// bytes. This listing took 29.3 s before the table stopped being rebuilt
    /// per task, and 0.12 s after.
    #[tokio::test]
    async fn affected_tasks_query_does_not_rebuild_the_script_table() {
        const TASKS: usize = 4_000;
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        let mut scripts = std::collections::BTreeMap::from([(
            "unused".to_string(),
            turborepo_spanned::Spanned::new("x".repeat(1024 * 1024)),
        )]);
        for index in 0..TASKS {
            scripts.insert(
                format!("task{index:05}"),
                turborepo_spanned::Spanned::new("echo hi".to_string()),
            );
        }
        let graph = turborepo_javascript::graph_builder(root, PackageJson::default())
            .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
            .with_package_jsons(Some(HashMap::from([(
                root.join_components(&["packages", "app", "package.json"]),
                PackageJson {
                    name: Some(turborepo_spanned::Spanned::new("app".to_string())),
                    scripts,
                    ..Default::default()
                },
            )])))
            .build()
            .await
            .unwrap();
        let definition = TaskDefinition {
            command: Some(TaskCommandOverride::Argv(vec!["echo".to_string()])),
            ..Default::default()
        };
        let tasks = (0..TASKS)
            .map(|index| {
                (
                    TaskId::from_static("app".to_string(), format!("task{index:05}")),
                    definition.clone(),
                )
            })
            .collect::<Vec<_>>();
        let run: Arc<dyn QueryRun> = Arc::new(MockQueryRun {
            engine: make_engine(&tasks),
            workspace: make_workspace(root, graph, TurboJson::default()),
            affected_packages: HashMap::from([(
                PackageName::from("app"),
                PackageInclusionReason::FileChanged {
                    file: AnchoredSystemPathBuf::try_from("packages/app/src/index.ts").unwrap(),
                },
            )]),
            changed_files: HashSet::from([AnchoredSystemPathBuf::try_from(
                "packages/app/src/index.ts",
            )
            .unwrap()]),
            recorded_calls: Default::default(),
        });

        let started = std::time::Instant::now();
        let data = query_data(
            run.clone(),
            "{ affectedTasks { length items { fullName } } }",
        )
        .await;
        let elapsed = started.elapsed();

        assert_eq!(data["affectedTasks"]["length"], TASKS);
        assert!(
            elapsed < std::time::Duration::from_secs(5),
            "listing {TASKS} affected tasks took {elapsed:?}"
        );

        let script = query_data(
            run,
            r#"{ affectedTasks(tasks: ["task00007"]) { items { fullName script } } }"#,
        )
        .await;
        assert_eq!(
            script["affectedTasks"]["items"],
            serde_json::json!([{"fullName": "app#task00007", "script": "echo hi"}])
        );
    }

    #[tokio::test]
    async fn affected_tasks_query_preserves_global_dependency_reason() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        let mut run = affected_packages_query_run(root, true, false, &[]).await;
        Arc::get_mut(&mut run).unwrap().affected_packages = HashMap::from([(
            PackageName::from("lib-a"),
            PackageInclusionReason::All(AllPackageChangeReason::GlobalDepsChanged {
                file: AnchoredSystemPathBuf::try_from("foo.txt").unwrap(),
            }),
        )]);

        let data = query_data(
            run,
            "{ affectedTasks { length items { fullName reason { __typename } } } }",
        )
        .await;
        let items = data["affectedTasks"]["items"].as_array().unwrap();
        assert!(!items.is_empty());
        assert!(
            items
                .iter()
                .all(|item| { item["reason"]["__typename"] == "TaskGlobalDepsChanged" })
        );
    }

    #[tokio::test]
    async fn affected_tasks_select_every_task_when_a_global_input_and_the_lockfile_change() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        let mut run = affected_packages_query_run(root, true, false, &[]).await;
        let mock = Arc::get_mut(&mut run).unwrap();
        mock.workspace
            .root_turbo_json
            .future_flags
            .global_configuration = true;
        mock.affected_packages = HashMap::from([(
            PackageName::from("lib-a"),
            PackageInclusionReason::All(AllPackageChangeReason::GlobalDepsChanged {
                file: AnchoredSystemPathBuf::try_from("config.txt").unwrap(),
            }),
        )]);
        mock.changed_files = HashSet::from([
            AnchoredSystemPathBuf::try_from("config.txt").unwrap(),
            AnchoredSystemPathBuf::try_from("package-lock.json").unwrap(),
        ]);

        let data = query_data(run, "{ affectedTasks { items { fullName } } }").await;
        let names: HashSet<&str> = data["affectedTasks"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["fullName"].as_str().unwrap())
            .collect();
        assert!(
            names.contains("lib-b#build"),
            "a lockfile change is unresolved beside a global input change, so every task is \
             selected: {names:?}"
        );
    }

    #[tokio::test]
    async fn affected_tasks_keep_root_dependency_packages_when_the_global_input_reason_is_skipped()
    {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        std::fs::write(
            root.join_component("package.json"),
            r#"{"name":"root","packageManager":"npm@10.0.0","workspaces":["packages/*"],"dependencies":{"tools":"workspace:*"}}"#,
        )
        .unwrap();
        std::fs::write(
            root.join_component("package-lock.json"),
            r#"{"lockfileVersion":3,"packages":{"":{}}}"#,
        )
        .unwrap();
        let mut pkgs = HashMap::new();
        for name in ["app", "tools"] {
            let path = root.join_components(&["packages", name, "package.json"]);
            pkgs.insert(
                path,
                PackageJson {
                    name: Some(turborepo_spanned::Spanned::new(name.to_string())),
                    ..Default::default()
                },
            );
        }
        let root_manifest = PackageJson::load(&root.join_component("package.json")).unwrap();
        let pkg_dep_graph = turborepo_javascript::graph_builder(root, root_manifest)
            .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
            .with_package_jsons(Some(pkgs))
            .build()
            .await
            .unwrap();
        let source_task = TaskDefinition {
            command: Some(TaskCommandOverride::Argv(vec!["echo".to_string()])),
            inputs: TaskInputs {
                globs: vec!["src/**".to_string()],
                ..Default::default()
            },
            ..Default::default()
        };
        let engine = make_engine(&[
            (TaskId::new("app", "build"), source_task.clone()),
            (TaskId::new("tools", "build"), source_task),
        ]);
        let mut root_turbo_json = TurboJson::default();
        root_turbo_json.future_flags.global_configuration = true;
        let run: Arc<dyn QueryRun> = Arc::new(MockQueryRun {
            engine,
            workspace: make_workspace(root, pkg_dep_graph, root_turbo_json),
            affected_packages: HashMap::from([(
                PackageName::from("tools"),
                PackageInclusionReason::All(AllPackageChangeReason::GlobalDepsChanged {
                    file: AnchoredSystemPathBuf::try_from("packages/tools/index.js").unwrap(),
                }),
            )]),
            changed_files: HashSet::from([AnchoredSystemPathBuf::try_from(
                "packages/tools/index.js",
            )
            .unwrap()]),
            recorded_calls: Default::default(),
        });

        let data = query_data(run, "{ affectedTasks { items { fullName } } }").await;
        let names: HashSet<&str> = data["affectedTasks"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["fullName"].as_str().unwrap())
            .collect();
        assert!(
            names.contains("app#build"),
            "app inherits the root's dependency on tools, so it stays affected when its inputs \
             exclude the file: {names:?}"
        );
    }

    #[tokio::test]
    async fn resolution_file_changed_follows_the_graphs_resolution_files() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        let graph = make_pkg_graph(root, &["app-a"]).await;
        let resolution = graph
            .resolution_files()
            .first()
            .expect("the fixture writes the package manager lockfile")
            .path()
            .to_owned();
        let changed = |files: &[&str]| {
            turborepo_types::TaskInputChanges::from_tracked(
                files
                    .iter()
                    .map(|file| AnchoredSystemPathBuf::try_from(*file).unwrap())
                    .collect(),
            )
        };

        assert!(resolution_file_changed(
            &graph,
            &changed(&[resolution.as_str()])
        ));
        assert!(!resolution_file_changed(&graph, &changed(&["config.txt"])));
    }

    #[derive(Default)]
    struct RecordingQueryServer {
        calls: std::sync::Mutex<Vec<(String, Option<String>)>>,
    }

    impl turborepo_query_api::QueryServer for RecordingQueryServer {
        fn execute_query<'a>(
            &'a self,
            run: Arc<dyn QueryRun>,
            query: &'a str,
            variables_json: Option<&'a str>,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = Result<
                            turborepo_query_api::QueryResult,
                            turborepo_query_api::Error,
                        >,
                    > + Send
                    + 'a,
            >,
        > {
            Box::pin(async move {
                self.calls
                    .lock()
                    .unwrap()
                    .push((query.to_string(), variables_json.map(str::to_string)));
                crate::execute_query(run, query, variables_json).await
            })
        }

        fn run_query_server(
            &self,
            _run: Arc<dyn QueryRun>,
            _signal: turborepo_signals::SignalHandler,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = Result<(), turborepo_query_api::Error>>
                    + Send
                    + '_,
            >,
        > {
            Box::pin(async { unreachable!("recording fake never starts a network server") })
        }

        fn affected_packages(
            &self,
            _run: std::sync::Arc<dyn turborepo_query_api::QueryRun>,
            _request: turborepo_query_api::AffectedQueryRequest,
        ) -> Result<turborepo_query_api::QueryResult, turborepo_query_api::Error> {
            unreachable!("recording fake only serves GraphQL documents")
        }

        fn affected_tasks(
            &self,
            _run: std::sync::Arc<dyn turborepo_query_api::QueryRun>,
            _request: turborepo_query_api::AffectedQueryRequest,
        ) -> Result<turborepo_query_api::QueryResult, turborepo_query_api::Error> {
            unreachable!("recording fake only serves GraphQL documents")
        }

        fn list_packages(
            &self,
            _run: std::sync::Arc<dyn turborepo_query_api::QueryRun>,
        ) -> Result<Vec<turborepo_query_api::QueryPackage>, turborepo_query_api::Error> {
            unreachable!("recording fake only serves GraphQL documents")
        }

        fn package_details(
            &self,
            _run: std::sync::Arc<dyn turborepo_query_api::QueryRun>,
            _packages: Vec<String>,
        ) -> Result<Vec<turborepo_query_api::QueryPackageDetail>, turborepo_query_api::Error>
        {
            unreachable!("recording fake only serves GraphQL documents")
        }
    }

    #[tokio::test]
    async fn injected_manifest_graph_projects_tasks_through_recording_query_contracts() {
        use turborepo_query_api::QueryServer;
        use turborepo_repository::discovery::WorkspaceData;

        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        let app_manifest = root.join_components(&["packages", "app", "package.json"]);
        let lib_manifest = root.join_components(&["packages", "lib", "package.json"]);
        let response = StaticPackageDiscovery::from(DiscoveryResponse {
            package_manager: JsPackageManager::npm(),
            workspaces: [app_manifest.clone(), lib_manifest.clone()]
                .into_iter()
                .map(|path| WorkspaceData::new(path, None).unwrap())
                .collect(),
        });
        let observed_discovery = response.clone();
        let manifests = HashMap::from([
            (
                app_manifest,
                PackageJson::from_value(serde_json::json!({
                    "name": "app", "scripts": {"build": "echo app"},
                    "dependencies": {"lib": "*"}
                }))
                .unwrap(),
            ),
            (
                lib_manifest,
                PackageJson::from_value(serde_json::json!({
                    "name": "lib", "scripts": {"build": "echo lib"}
                }))
                .unwrap(),
            ),
        ]);
        let loader_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let graph = turborepo_javascript::graph_builder(root, PackageJson::default())
            .with_package_discovery(response)
            .with_package_json_loader({
                let calls = loader_calls.clone();
                move |path: &AbsoluteSystemPath| {
                    calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    manifests.get(path).cloned().ok_or_else(|| {
                        turborepo_repository::package_json::Error::Io {
                            operation: "manifest_loader",
                            source: std::io::Error::new(
                                std::io::ErrorKind::NotFound,
                                "missing injected manifest",
                            ),
                        }
                    })
                }
            })
            .without_external_dependencies()
            .build()
            .await
            .unwrap();
        assert_eq!(observed_discovery.calls(), 1);
        assert_eq!(loader_calls.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert_eq!(
            graph
                .filtering_relationships()
                .transitive_dependencies(&PackageName::from("app"))
                .unwrap(),
            [PackageName::from("lib")],
            "the manifest loader must produce the real package edge"
        );
        let engine = make_engine_with_edges(
            &[
                (TaskId::new("app", "build"), TaskDefinition::default()),
                (TaskId::new("lib", "build"), TaskDefinition::default()),
            ],
            &[(TaskId::new("app", "build"), TaskId::new("lib", "build"))],
        );
        let run = Arc::new(MockQueryRun {
            engine,
            workspace: make_workspace(root, graph, TurboJson::default()),
            affected_packages: HashMap::new(),
            changed_files: HashSet::new(),
            recorded_calls: Default::default(),
        });
        let server = RecordingQueryServer::default();
        let query = r#"query($name: String!) { package(name: $name) { name tasks { items {
            name fullName script directDependencies { items { fullName } }
        } } } }"#;
        let result = server
            .execute_query(run.clone(), query, Some(r#"{"name":"app"}"#))
            .await
            .unwrap();
        assert!(result.errors.is_empty(), "{}", result.result_json);
        let data: serde_json::Value = serde_json::from_str(&result.result_json).unwrap();
        assert_eq!(
            data["data"]["package"]["tasks"]["items"],
            serde_json::json!([{
                "name": "build", "fullName": "app#build", "script": "echo app",
                "directDependencies": {"items": [{"fullName": "lib#build"}]}
            }])
        );
        assert_eq!(
            *server.calls.lock().unwrap(),
            [(query.to_string(), Some(r#"{"name":"app"}"#.to_string()))]
        );
        assert!(
            run.recorded_calls
                .lock()
                .unwrap()
                .iter()
                .any(|call| call == "task_ids_for_package:app")
        );
    }

    #[tokio::test]
    async fn package_task_names_include_scriptless_engine_tasks_in_sorted_package_scope() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        let graph = make_pkg_graph(root, &["app", "lib"]).await;
        let engine = make_engine(&[
            (TaskId::new("app", "check"), TaskDefinition::default()),
            (TaskId::new("app", "build"), TaskDefinition::default()),
            (
                TaskId::new("app", "local-command"),
                TaskDefinition {
                    command: Some(TaskCommandOverride::Argv(vec![
                        "echo".to_string(),
                        "local".to_string(),
                    ])),
                    ..Default::default()
                },
            ),
            (TaskId::new("lib", "other"), TaskDefinition::default()),
        ]);
        let run = Arc::new(MockQueryRun {
            engine,
            workspace: make_workspace(root, graph, TurboJson::default()),
            affected_packages: HashMap::new(),
            changed_files: HashSet::new(),
            recorded_calls: Default::default(),
        });
        let package = Package::new(run, PackageName::from("app")).unwrap();
        assert_eq!(package.get_script("build"), None);
        assert_eq!(
            package.get_task_names().into_iter().collect::<Vec<_>>(),
            ["build", "check", "local-command"]
        );
    }

    struct QueryCargoContributor {
        root: turbopath::AbsoluteSystemPathBuf,
    }

    impl turborepo_repository::toolchain::RepositoryContributor for QueryCargoContributor {
        fn id(&self) -> turborepo_repository::toolchain::ToolchainId {
            turborepo_repository::toolchain::ToolchainId::RUST
        }

        fn discover_package_scopes(
            &self,
        ) -> Result<
            turborepo_repository::toolchain::DiscoveredPackageScopes,
            turborepo_repository::toolchain::Error,
        > {
            {
                let packages = self.discover_packages()?;
                Ok(
                    turborepo_repository::toolchain::DiscoveredPackageScopes::from_full_observation(
                        packages.packages(),
                        packages.workspace_roots(),
                    ),
                )
            }
        }

        fn discover_packages(
            &self,
        ) -> Result<
            turborepo_repository::toolchain::DiscoveredPackages,
            turborepo_repository::toolchain::Error,
        > {
            use turborepo_cargo::{
                CargoPackageDetails, CargoPackageKind, Deliverable, DeliverableKind,
                native_tasks_for_package,
            };
            use turborepo_repository::toolchain::{
                DiscoveredPackage, DiscoveredPackages, WorkspaceRoot,
            };

            {
                let packages = [
                    ("app", CargoPackageKind::Entrypoint, "crates/app/Cargo.toml"),
                    (
                        "lib-a",
                        CargoPackageKind::Library,
                        "crates/lib-a/Cargo.toml",
                    ),
                    ("acme", CargoPackageKind::Workspace, "Cargo.toml"),
                ]
                .into_iter()
                .map(|(name, kind, path)| {
                    let details = CargoPackageDetails {
                        kind,
                        deliverables: (kind == CargoPackageKind::Entrypoint)
                            .then(|| Deliverable {
                                name: name.to_string(),
                                kind: DeliverableKind::Bin,
                            })
                            .into_iter()
                            .collect(),
                        manifest_alters_output_layout: false,
                    };
                    let manifest = self
                        .root
                        .join_components(&path.split('/').collect::<Vec<_>>());
                    let package = if kind == CargoPackageKind::Workspace {
                        DiscoveredPackage::aggregate(name.to_string(), manifest)
                    } else {
                        DiscoveredPackage::package(Some(name.to_string()), manifest)
                    };
                    package
                        .with_native_relationships(Vec::new())
                        .with_native_tasks(native_tasks_for_package(&details, name))
                })
                .collect();
                Ok(DiscoveredPackages::new(
                    packages,
                    vec![WorkspaceRoot::new("cargo", self.root.clone())],
                ))
            }
        }
    }

    async fn cargo_query_run(root: &AbsoluteSystemPath, javascript: bool) -> Arc<MockQueryRun> {
        let mut builder = if javascript {
            turborepo_javascript::graph_builder_optional(root, Some(PackageJson::default()))
                .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
                .with_package_jsons(Some(HashMap::from([(
                    root.join_components(&["packages", "web", "package.json"]),
                    PackageJson::from_value(serde_json::json!({
                        "name": "web", "scripts": {"build": "echo web", "doc": "echo docs"}
                    }))
                    .unwrap(),
                )])))
        } else {
            turborepo_javascript::graph_builder_optional(root, None)
                .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
                .with_package_jsons(Some(HashMap::new()))
        };
        builder = builder.with_contributor(Arc::new(QueryCargoContributor {
            root: root.to_owned(),
        }));
        let graph = builder.build().await.unwrap();
        let tasks = ["app", "lib-a", "acme"]
            .into_iter()
            .flat_map(|name| {
                graph
                    .package_task_context(&PackageName::from(name))
                    .unwrap()
                    .native_tasks()
                    .registered_names()
                    .into_iter()
                    .map(move |task| {
                        (
                            TaskId::from_static(name.to_string(), task.to_string()),
                            TaskDefinition::default(),
                        )
                    })
            })
            .collect::<Vec<_>>();
        Arc::new(MockQueryRun {
            engine: make_engine(&tasks),
            workspace: make_workspace(root, graph, TurboJson::default()),
            affected_packages: HashMap::new(),
            changed_files: HashSet::new(),
            recorded_calls: Default::default(),
        })
    }

    async fn queried_tasks(run: Arc<MockQueryRun>, name: &str) -> serde_json::Value {
        let data = query_data(
            run,
            &format!(
                r#"{{ package(name: "{name}") {{ tasks {{ items {{ name script command }} }} }} }}"#
            ),
        )
        .await;
        let items = data["package"]["tasks"]["items"].as_array().unwrap();
        items
            .iter()
            .map(|task| (task["name"].as_str().unwrap().to_string(), task.clone()))
            .collect::<serde_json::Map<_, _>>()
            .into()
    }

    #[tokio::test]
    async fn cargo_package_and_aggregate_tasks_query_native_commands_without_aliases() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        let run = cargo_query_run(root, false).await;
        assert!(!run.workspace.pkg_dep_graph().has_root_javascript_scope());

        for (package, expected) in [
            (
                "app",
                vec![
                    ("build", "cargo build --package=app --locked"),
                    ("run", "cargo run --package=app --locked"),
                    ("dev", "cargo run --package=app --locked"),
                    ("test", "cargo test --package=app --locked"),
                    ("check", "cargo check --package=app --locked"),
                    ("lint", "cargo clippy --package=app --locked"),
                    ("format", "cargo fmt --package=app"),
                ],
            ),
            (
                "lib-a",
                vec![
                    ("build", "cargo build --package=lib-a --locked"),
                    ("test", "cargo test --package=lib-a --locked"),
                    ("check", "cargo check --package=lib-a --locked"),
                    ("lint", "cargo clippy --package=lib-a --locked"),
                    ("format", "cargo fmt --package=lib-a"),
                ],
            ),
            (
                "acme",
                vec![
                    ("test", "cargo test --workspace --locked"),
                    ("check", "cargo check --workspace --locked"),
                    ("lint", "cargo clippy --workspace --locked"),
                    ("format", "cargo fmt --all"),
                ],
            ),
        ] {
            let tasks = queried_tasks(run.clone(), package).await;
            let names: HashSet<_> = tasks
                .as_object()
                .unwrap()
                .keys()
                .map(String::as_str)
                .collect();
            assert_eq!(
                names,
                expected
                    .iter()
                    .map(|(name, _)| *name)
                    .collect::<HashSet<_>>(),
                "{package}"
            );
            for (name, command) in expected {
                assert_eq!(tasks[name]["command"], command, "{package}#{name}");
                assert!(tasks[name]["script"].is_null(), "{package}#{name}");
            }
            for alias in ["doc", "docs", "clippy", "bench"] {
                assert!(tasks.get(alias).is_none(), "{package}#{alias}");
            }
        }
    }

    #[tokio::test]
    async fn mixed_cargo_and_javascript_tasks_keep_javascript_scripts() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        let run = cargo_query_run(root, true).await;
        let web = queried_tasks(run.clone(), "web").await;
        assert_eq!(
            web["build"],
            serde_json::json!({
                "name": "build", "script": "echo web", "command": "echo web"
            })
        );
        assert_eq!(web["doc"]["script"], "echo docs");
        assert!(web.get("lint").is_none());
        let rust = queried_tasks(run, "lib-a").await;
        assert_eq!(
            rust["lint"]["command"],
            "cargo clippy --package=lib-a --locked"
        );
        assert!(rust.get("doc").is_none());
    }

    #[tokio::test]
    async fn affected_packages_preserves_flag_edits_and_name_filters() {
        for enabled in [false, true] {
            for (changed_file, package_names, task_package_names) in [
                (None, vec![], vec![]),
                (
                    Some("packages/a/src/index.js"),
                    vec!["a", "b"],
                    vec!["a", "b"],
                ),
                (Some("packages/a/README.md"), vec!["a", "b"], vec![]),
                (Some("packages/c/src/index.js"), vec!["c"], vec![]),
            ] {
                let flag_expected = if enabled {
                    &task_package_names
                } else {
                    &package_names
                };
                let tmp = tempfile::tempdir().unwrap();
                let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
                let run = affected_packages_task_input_run(root, enabled, changed_file).await;
                for (predicate, keep) in [
                    (None, (|_: &str| true) as fn(&str) -> bool),
                    (
                        Some(r#"{ equal: { field: NAME, value: "b" } }"#),
                        (|name: &str| name == "b") as fn(&str) -> bool,
                    ),
                    (
                        Some(r#"{ not: { equal: { field: NAME, value: "b" } } }"#),
                        (|name: &str| name != "b") as fn(&str) -> bool,
                    ),
                ] {
                    let query = match predicate {
                        Some(predicate) => format!(
                            r#"{{ affectedPackages(filter: {predicate}) {{ length items {{ name }} }} }}"#
                        ),
                        None => "{ affectedPackages { length items { name } } }".to_string(),
                    };
                    let data = query_data(run.clone(), &query).await;
                    let items = data["affectedPackages"]["items"].as_array().unwrap();
                    let names = items
                        .iter()
                        .map(|item| item["name"].as_str().unwrap())
                        .collect::<Vec<_>>();
                    let expected = flag_expected
                        .iter()
                        .copied()
                        .filter(|name| keep(name))
                        .collect::<Vec<_>>();
                    assert_eq!(
                        data["affectedPackages"]["length"],
                        expected.len(),
                        "flag={enabled}, change={changed_file:?}, filter={predicate:?}"
                    );
                    assert_eq!(
                        names, expected,
                        "flag={enabled}, change={changed_file:?}, filter={predicate:?}"
                    );
                }
            }
        }
    }

    #[tokio::test]
    async fn affected_packages_projects_raw_task_owners_and_preserves_predicates() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        let run =
            affected_packages_query_run(root, true, false, &["packages/lib-a/src/index.ts"]).await;
        let data = query_data(
            run,
            r#"{
                affectedPackages {
                    length
                    items {
                        name
                        reason {
                            __typename
                            ... on FileChanged { filePath }
                            ... on DependencyChanged { dependencyName }
                        }
                    }
                }
                filtered: affectedPackages(filter: {and: [
                    {equal: {field: NAME, value: "app-a"}},
                    {equal: {field: DIRECT_DEPENDENCY_COUNT, value: 0}}
                ]}) { length items { name } }
                prerequisite: affectedPackages(filter: {equal: {field: NAME, value: "lib-b"}}) {
                    length items { name }
                }
            }"#,
        )
        .await;
        assert_eq!(
            data,
            serde_json::json!({
                "affectedPackages": {
                    "length": 2,
                    "items": [
                        {"name": "app-a", "reason": {
                            "__typename": "DependencyChanged", "dependencyName": "lib-a"
                        }},
                        {"name": "lib-a", "reason": {
                            "__typename": "FileChanged", "filePath": "packages/lib-a/src/index.ts"
                        }}
                    ]
                },
                "filtered": {"length": 1, "items": [{"name": "app-a"}]},
                "prerequisite": {"length": 0, "items": []}
            })
        );
    }

    #[tokio::test]
    async fn affected_packages_preserves_lockfile_reasons_and_maps_upstream_task_changes() {
        use serde_json::json;

        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        for (reason, expected) in [
            (
                PackageInclusionReason::LockfileChanged {
                    added: vec![turborepo_lockfiles::Package {
                        key: "new-dep".to_string(),
                        version: "2.0.0".to_string(),
                    }],
                    removed: vec![turborepo_lockfiles::Package {
                        key: "old-dep".to_string(),
                        version: "1.0.0".to_string(),
                    }],
                },
                json!({
                    "__typename": "LockfileChanged", "empty": false,
                    "added": {"length": 1, "items": [{"name": "new-dep"}]},
                    "removed": {"length": 1, "items": [{"name": "old-dep"}]}
                }),
            ),
            (
                PackageInclusionReason::ConservativeRootLockfileChanged,
                json!({"__typename": "ConservativeRootLockfileChanged", "empty": false}),
            ),
        ] {
            let mut run = affected_packages_query_run(root, true, false, &[]).await;
            Arc::get_mut(&mut run).unwrap().affected_packages = HashMap::from([
                (PackageName::from("lib-a"), reason),
                (
                    PackageName::from("app-a"),
                    PackageInclusionReason::DependencyChanged {
                        dependency: PackageName::from("lib-b"),
                    },
                ),
            ]);
            let data = query_data(
                run,
                "{ affectedPackages { length items { name reason {
                    __typename
                    ... on LockfileChanged { empty added { length items { name } }
                        removed { length items { name } } }
                    ... on ConservativeRootLockfileChanged { empty }
                    ... on DependencyChanged { dependencyName }
                } } } }",
            )
            .await;
            assert_eq!(
                data["affectedPackages"],
                json!({"length": 2, "items": [
                    {"name": "app-a", "reason": {
                        "__typename": "DependencyChanged", "dependencyName": "lib-a"
                    }},
                    {"name": "lib-a", "reason": expected}
                ]})
            );
        }
    }

    #[tokio::test]
    async fn affected_packages_preserves_structured_global_reasons_for_raw_task_owners() {
        use serde_json::json;

        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        for (reason, expected) in [
            (
                AllPackageChangeReason::GitRefNotFound {
                    from_ref: Some("missing-base".to_string()),
                    to_ref: Some("missing-head".to_string()),
                },
                json!({"__typename": "GitRefNotFound", "fromRef": "missing-base", "toRef": "missing-head"}),
            ),
            (
                AllPackageChangeReason::RootInternalDepChanged {
                    root_internal_dep: PackageName::from("lib-a"),
                },
                json!({"__typename": "RootInternalDepChanged", "rootInternalDep": "lib-a"}),
            ),
            (
                AllPackageChangeReason::ScmError {
                    error: "git failed".to_string(),
                },
                json!({"__typename": "ScmError", "error": "git failed"}),
            ),
            (
                AllPackageChangeReason::LockfileChangeDetectionFailed,
                json!({"__typename": "LockfileChangeDetectionFailed", "empty": false}),
            ),
            (
                AllPackageChangeReason::LockfileChangedWithoutDetails,
                json!({"__typename": "LockfileChangedWithoutDetails", "empty": false}),
            ),
            (
                AllPackageChangeReason::ConservativeFallback,
                json!({"__typename": "AllPackagesChanged", "empty": false}),
            ),
        ] {
            let mut run = affected_packages_query_run(root, true, false, &[]).await;
            Arc::get_mut(&mut run).unwrap().affected_packages = HashMap::from([(
                PackageName::from("no-tasks"),
                PackageInclusionReason::All(reason),
            )]);
            let data = query_data(
                run,
                "{ affectedPackages { length items { name reason {
                    __typename
                    ... on GitRefNotFound { fromRef toRef }
                    ... on RootInternalDepChanged { rootInternalDep }
                    ... on ScmError { error }
                    ... on LockfileChangeDetectionFailed { empty }
                    ... on LockfileChangedWithoutDetails { empty }
                    ... on AllPackagesChanged { empty }
                } } } }",
            )
            .await;
            let items: Vec<_> = ["//", "app-a", "ignored", "lib-a", "lib-b"]
                .into_iter()
                .map(|name| json!({"name": name, "reason": expected}))
                .collect();
            assert_eq!(
                data["affectedPackages"],
                json!({"length": 5, "items": items})
            );
        }
    }

    #[tokio::test]
    async fn affected_packages_flag_off_keeps_legacy_owners_even_with_filter_using_tasks() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        for filter_using_tasks in [false, true] {
            let run = affected_packages_query_run(
                root,
                false,
                filter_using_tasks,
                &["packages/lib-a/src/index.ts"],
            )
            .await;
            let data = query_data(
                run,
                "{ affectedPackages { length items { name reason { __typename ... on FileChanged \
                 { filePath } } } } }",
            )
            .await;
            assert_eq!(
                data["affectedPackages"],
                serde_json::json!({"length": 1, "items": [{
                    "name": "lib-a",
                    "reason": {"__typename": "FileChanged", "filePath": "packages/lib-a/src/index.ts"}
                }]})
            );
        }
    }

    #[tokio::test]
    async fn affected_packages_ignores_non_inputs_and_packages_without_tasks_only_with_flag() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        for enabled in [false, true] {
            let run = affected_packages_query_run(
                root,
                enabled,
                false,
                &[
                    "packages/ignored/README.md",
                    "packages/no-tasks/src/index.ts",
                ],
            )
            .await;
            let data = query_data(run, "{ affectedPackages { length items { name } } }").await;
            let expected = if enabled {
                serde_json::json!({"length": 0, "items": []})
            } else {
                serde_json::json!({"length": 2, "items": [{"name": "ignored"}, {"name": "no-tasks"}]})
            };
            assert_eq!(data["affectedPackages"], expected);
        }
    }

    #[tokio::test]
    async fn affected_packages_preserves_root_package() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        for enabled in [false, true] {
            let run = affected_packages_query_run(root, enabled, false, &["root.txt"]).await;
            let data = query_data(run, "{ affectedPackages { length items { name } } }").await;
            assert_eq!(
                data["affectedPackages"],
                serde_json::json!({"length": 1, "items": [{"name": "//"}]})
            );
        }
    }

    /// Regression test: a task in a non-affected package that has
    /// $TURBO_ROOT$ inputs (resolved to ../../ paths) pointing to a changed
    /// root file should be detected as affected.
    ///
    /// The `turbo run --affected` path (task_change_detector.rs) iterates
    /// ALL engine tasks and catches this. The query path must do the same.
    #[tokio::test]
    async fn turbo_root_input_in_non_affected_package_is_detected() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        let pkg_graph = make_pkg_graph(root, &["lib-a", "lib-b"]).await;

        let a_build = TaskId::new("lib-a", "build");
        let b_build = TaskId::new("lib-b", "build");

        let engine = make_engine(&[
            (a_build.clone(), TaskDefinition::default()),
            (
                b_build.clone(),
                TaskDefinition {
                    inputs: TaskInputs {
                        globs: vec!["../../config.txt".to_string()],
                        default: true,
                        ..Default::default()
                    },
                    ..Default::default()
                },
            ),
        ]);

        let mut affected_packages = HashMap::new();
        affected_packages.insert(
            PackageName::from("lib-a"),
            PackageInclusionReason::FileChanged {
                file: AnchoredSystemPathBuf::try_from("packages/lib-a/src/index.ts").unwrap(),
            },
        );

        let changed_files: HashSet<AnchoredSystemPathBuf> =
            ["config.txt", "packages/lib-a/src/index.ts"]
                .iter()
                .map(|f| AnchoredSystemPathBuf::try_from(*f).unwrap())
                .collect();

        let mock: Arc<dyn QueryRun> = Arc::new(MockQueryRun {
            recorded_calls: Default::default(),
            engine,
            workspace: make_workspace(root, pkg_graph, TurboJson::default()),
            affected_packages,
            changed_files,
        });

        let result = calculate_affected_tasks(&mock, None, None).unwrap();

        let affected_ids: HashSet<_> = result.iter().map(|at| at.task_id.clone()).collect();

        assert!(
            affected_ids.contains(&query_task_id(&a_build)),
            "lib-a#build should be affected (source file changed)"
        );
        assert!(
            affected_ids.contains(&query_task_id(&b_build)),
            "lib-b#build should be affected ($TURBO_ROOT$ input config.txt changed), but the \
             query path only visited tasks in affected packages and missed it"
        );
    }

    #[tokio::test]
    async fn lockfile_changed_package_seeds_own_tasks() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        let pkg_graph = make_pkg_graph(root, &["lib-a", "lib-b"]).await;

        let a_typecheck = TaskId::new("lib-a", "typecheck");
        let b_typecheck = TaskId::new("lib-b", "typecheck");

        let engine = make_engine(&[
            (a_typecheck.clone(), TaskDefinition::default()),
            (b_typecheck.clone(), TaskDefinition::default()),
        ]);

        let mut affected_packages = HashMap::new();
        affected_packages.insert(
            PackageName::from("lib-b"),
            PackageInclusionReason::LockfileChanged {
                added: Vec::new(),
                removed: Vec::new(),
            },
        );

        let changed_files =
            HashSet::from([AnchoredSystemPathBuf::try_from("pnpm-lock.yaml").unwrap()]);

        let mock: Arc<dyn QueryRun> = Arc::new(MockQueryRun {
            recorded_calls: Default::default(),
            engine,
            workspace: make_workspace(root, pkg_graph, TurboJson::default()),
            affected_packages,
            changed_files,
        });

        let result = calculate_affected_tasks(&mock, None, None).unwrap();
        let affected_ids: HashSet<_> = result.iter().map(|at| at.task_id.clone()).collect();

        assert!(
            !affected_ids.contains(&query_task_id(&a_typecheck)),
            "lib-a should not be affected by lib-b's lockfile closure change"
        );
        assert!(
            affected_ids.contains(&query_task_id(&b_typecheck)),
            "lib-b#typecheck should be affected when lib-b's lockfile closure changes"
        );

        let b_task = result
            .iter()
            .find(|at| at.task_id == query_task_id(&b_typecheck))
            .unwrap();
        assert!(
            matches!(
                &b_task.reason,
                TaskChangeReason::PackageDependencyChanged { package_name }
                    if package_name == "lib-b"
            ),
            "expected package dependency reason, got {:?}",
            b_task.reason
        );
    }

    /// A lockfile invalidation must survive a file change in the same package.
    /// A package carries one inclusion reason, and task-level affectedness
    /// seeds a package's tasks from the lockfile reason, so a file outside the
    /// task's inputs must not swallow the dependency invalidation.
    #[tokio::test]
    async fn lockfile_change_survives_a_file_change_in_the_same_package() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        let pkg_graph = make_pkg_graph(root, &["lib-a", "lib-b"]).await;

        let a_typecheck = TaskId::new("lib-a", "typecheck");
        let b_typecheck = TaskId::new("lib-b", "typecheck");

        let engine = make_engine(&[
            (a_typecheck.clone(), TaskDefinition::default()),
            (
                b_typecheck.clone(),
                TaskDefinition {
                    inputs: TaskInputs {
                        globs: vec!["src/**".to_string()],
                        ..Default::default()
                    },
                    ..Default::default()
                },
            ),
        ]);

        let changed_files: HashSet<AnchoredSystemPathBuf> =
            ["packages/lib-b/README.md", "pnpm-lock.yaml"]
                .iter()
                .map(|file| AnchoredSystemPathBuf::try_from(*file).unwrap())
                .collect();

        let package_changes = ChangeMapper::new(
            &pkg_graph,
            vec![],
            GlobalDepsPackageChangeMapper::new(&pkg_graph, std::iter::empty::<&str>()).unwrap(),
        )
        .changed_packages(
            changed_files.clone(),
            LockfileContents::Resolved(vec![ExternalDependencyChange {
                package: WorkspacePackage {
                    name: PackageName::from("lib-b"),
                    path: AnchoredSystemPathBuf::try_from("packages/lib-b").unwrap(),
                },
                added: Vec::new(),
                removed: Vec::new(),
            }]),
        )
        .unwrap();
        let PackageChanges::Some(changed_packages) = package_changes else {
            panic!("expected a scoped change set, got {package_changes:?}");
        };
        let affected_packages: HashMap<PackageName, PackageInclusionReason> = changed_packages
            .into_iter()
            .map(|(package, reason)| (package.name, reason))
            .collect();
        assert!(
            matches!(
                affected_packages.get(&PackageName::from("lib-b")),
                Some(PackageInclusionReason::LockfileChanged { .. })
            ),
            "lib-b must keep the lockfile reason: {affected_packages:?}"
        );

        let mock: Arc<dyn QueryRun> = Arc::new(MockQueryRun {
            recorded_calls: Default::default(),
            engine,
            workspace: make_workspace(root, pkg_graph, TurboJson::default()),
            affected_packages,
            changed_files,
        });

        let result = calculate_affected_tasks(&mock, None, None).unwrap();
        let affected: HashMap<_, _> = result
            .into_iter()
            .map(|task| (task.task_id, task.reason))
            .collect();

        assert_eq!(
            affected.keys().cloned().collect::<HashSet<_>>(),
            HashSet::from([query_task_id(&b_typecheck)]),
            "lib-b#typecheck must stay affected by the lockfile change alone"
        );
        assert!(
            matches!(
                affected.get(&query_task_id(&b_typecheck)),
                Some(TaskChangeReason::PackageDependencyChanged { package_name })
                    if package_name == "lib-b"
            ),
            "expected package dependency reason, got {:?}",
            affected.get(&query_task_id(&b_typecheck))
        );
    }

    #[tokio::test]
    async fn invalid_input_glob_conservatively_changes_all_tasks() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        let pkg_graph = make_pkg_graph(root, &["lib-a"]).await;
        let task_id = TaskId::new("lib-a", "build");
        let unaffected_id = TaskId::new("lib-a", "test");
        let engine = make_engine(&[
            (
                task_id.clone(),
                TaskDefinition {
                    inputs: TaskInputs {
                        globs: vec!["[invalid".to_string()],
                        ..Default::default()
                    },
                    ..Default::default()
                },
            ),
            (unaffected_id.clone(), TaskDefinition::default()),
        ]);
        let mock: Arc<dyn QueryRun> = Arc::new(MockQueryRun {
            recorded_calls: Default::default(),
            engine,
            workspace: make_workspace(root, pkg_graph, TurboJson::default()),
            affected_packages: HashMap::new(),
            changed_files: HashSet::new(),
        });

        let affected = calculate_affected_tasks(&mock, None, None).unwrap();
        let affected: HashMap<_, _> = affected
            .into_iter()
            .map(|task| (task.task_id, task.reason))
            .collect();
        assert_eq!(affected.len(), 2);
        for task_id in [task_id, unaffected_id] {
            assert!(matches!(
                affected.get(&query_task_id(&task_id)),
                Some(TaskChangeReason::AllTasksChanged { description })
                    if description == "conservative affectedness fallback"
            ));
        }
    }

    struct QueryPythonContributor {
        root: turbopath::AbsoluteSystemPathBuf,
    }

    impl turborepo_repository::toolchain::RepositoryContributor for QueryPythonContributor {
        fn id(&self) -> turborepo_repository::toolchain::ToolchainId {
            turborepo_repository::toolchain::ToolchainId::PYTHON
        }

        fn discover_packages(
            &self,
        ) -> Result<
            turborepo_repository::toolchain::DiscoveredPackages,
            turborepo_repository::toolchain::Error,
        > {
            use turborepo_repository::{
                native_tasks::{
                    NativeCommandArguments, NativeCommandProgram, NativeTask,
                    WorkingDirectoryPolicy,
                },
                toolchain::{DiscoveredPackage, DiscoveredPackages, WorkspaceRoot},
            };

            fn command(name: &str, arguments: &str) -> NativeTask {
                NativeTask::command_task(
                    name,
                    format!("uv {arguments}"),
                    NativeCommandProgram::Tool("uv".into()),
                    NativeCommandArguments::new(
                        arguments.split_whitespace().map(str::to_string).collect(),
                    ),
                    None,
                    WorkingDirectoryPolicy::RepositoryRoot,
                )
            }

            {
                let root = DiscoveredPackage::aggregate(
                    "acme".into(),
                    self.root.join_component("pyproject.toml"),
                )
                .with_native_relationships(vec![])
                .with_native_tasks(vec![
                    command("test", "run --active --frozen --all-packages pytest"),
                    NativeTask::aggregate("lint", ["lint:ruff"]),
                    command(
                        "lint:ruff",
                        "run --active --frozen ruff check packages/py-app packages/py-lib",
                    ),
                    NativeTask::aggregate("check", ["check:mypy"]),
                    command(
                        "check:mypy",
                        "run --active --frozen mypy packages/py-app packages/py-lib",
                    ),
                    command(
                        "format",
                        "run --active --frozen ruff format packages/py-app packages/py-lib",
                    ),
                    command(
                        "format:ruff",
                        "run --active --frozen ruff format packages/py-app packages/py-lib",
                    ),
                ]);
                let app = DiscoveredPackage::package(
                    Some("py-app".into()),
                    self.root
                        .join_components(&["packages", "py-app", "pyproject.toml"]),
                )
                .with_native_relationships(vec![])
                .with_native_tasks(vec![
                    command(
                        "test",
                        "run --active --frozen --package py-app pytest packages/py-app",
                    ),
                    NativeTask::aggregate("lint", ["lint:ruff"]),
                    command(
                        "lint:ruff",
                        "run --active --frozen --package py-app ruff check packages/py-app",
                    ),
                    NativeTask::aggregate("check", ["check:mypy"]),
                    command(
                        "check:mypy",
                        "run --active --frozen --package py-app mypy packages/py-app",
                    ),
                    command(
                        "format",
                        "run --active --frozen --package py-app ruff format packages/py-app",
                    ),
                    command(
                        "format:ruff",
                        "run --active --frozen --package py-app ruff format packages/py-app",
                    ),
                ]);
                let lib = DiscoveredPackage::package(
                    Some("py-lib".into()),
                    self.root
                        .join_components(&["packages", "py-lib", "pyproject.toml"]),
                )
                .with_native_relationships(vec![])
                .with_native_tasks(vec![command("format", "format -- packages/py-lib")]);
                Ok(DiscoveredPackages::new(
                    vec![root, app, lib],
                    vec![WorkspaceRoot::new("python", self.root.clone())],
                ))
            }
        }

        fn discover_package_scopes(
            &self,
        ) -> Result<
            turborepo_repository::toolchain::DiscoveredPackageScopes,
            turborepo_repository::toolchain::Error,
        > {
            {
                let observation = self.discover_packages()?;
                Ok(
                    turborepo_repository::toolchain::DiscoveredPackageScopes::from_full_observation(
                        observation.packages(),
                        observation.workspace_roots(),
                    ),
                )
            }
        }
    }

    #[tokio::test]
    async fn uv_native_query_projects_root_member_and_mixed_js_tasks() {
        use serde_json::{Value, json};

        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        let js_path = root.join_components(&["packages", "web", "package.json"]);
        let js = PackageJson {
            name: Some(turborepo_spanned::Spanned::new("web".into())),
            scripts: [(
                "lint".into(),
                turborepo_spanned::Spanned::new("eslint .".into()),
            )]
            .into(),
            ..Default::default()
        };
        let graph = turborepo_javascript::graph_builder(root, PackageJson::default())
            .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
            .with_package_jsons(Some(HashMap::from([(js_path, js)])))
            .with_contributor(Arc::new(QueryPythonContributor {
                root: root.to_owned(),
            }))
            .build()
            .await
            .unwrap();
        let native_tasks: Vec<_> = ["acme", "py-app"]
            .into_iter()
            .flat_map(|package| {
                [
                    "test",
                    "lint",
                    "lint:ruff",
                    "check",
                    "check:mypy",
                    "format",
                    "format:ruff",
                ]
                .into_iter()
                .map(move |task| (TaskId::new(package, task), TaskDefinition::default()))
            })
            .chain([(TaskId::new("py-lib", "format"), TaskDefinition::default())])
            .collect();
        let edges: Vec<_> = ["acme", "py-app"]
            .into_iter()
            .flat_map(|package| {
                [("lint", "lint:ruff"), ("check", "check:mypy")]
                    .into_iter()
                    .map(move |(parent, child)| {
                        (TaskId::new(package, parent), TaskId::new(package, child))
                    })
            })
            .collect();
        let engine = make_engine_with_edges(&native_tasks, &edges);
        let run: Arc<dyn QueryRun> = Arc::new(MockQueryRun {
            recorded_calls: Default::default(),
            engine,
            workspace: make_workspace(root, graph, TurboJson::default()),
            affected_packages: HashMap::new(),
            changed_files: HashSet::new(),
        });

        for (name, expected) in [
            (
                "acme",
                json!({
                    "test": "uv run --active --frozen --all-packages pytest",
                    "lint": null,
                    "lint:ruff": "uv run --active --frozen ruff check packages/py-app packages/py-lib",
                    "check": null,
                    "check:mypy": "uv run --active --frozen mypy packages/py-app packages/py-lib",
                    "format": "uv run --active --frozen ruff format packages/py-app packages/py-lib",
                    "format:ruff": "uv run --active --frozen ruff format packages/py-app packages/py-lib"
                }),
            ),
            (
                "py-app",
                json!({
                    "test": "uv run --active --frozen --package py-app pytest packages/py-app",
                    "lint": null,
                    "lint:ruff": "uv run --active --frozen --package py-app ruff check packages/py-app",
                    "check": null,
                    "check:mypy": "uv run --active --frozen --package py-app mypy packages/py-app",
                    "format": "uv run --active --frozen --package py-app ruff format packages/py-app",
                    "format:ruff": "uv run --active --frozen --package py-app ruff format packages/py-app"
                }),
            ),
            ("py-lib", json!({"format": "uv format -- packages/py-lib"})),
            ("web", json!({"lint": "eslint ."})),
        ] {
            let data = query_data(
                run.clone(),
                &format!(
                    "{{ package(name: \"{name}\") {{ tasks {{ items {{ name command script \
                     directDependencies {{ items {{ fullName }} }} }} }} }} }}"
                ),
            )
            .await;
            let tasks = data["package"]["tasks"]["items"].as_array().unwrap();
            let commands: Value = tasks
                .iter()
                .map(|task| {
                    (
                        task["name"].as_str().unwrap().to_string(),
                        task["command"].clone(),
                    )
                })
                .collect::<serde_json::Map<_, _>>()
                .into();
            assert_eq!(commands, expected, "package: {name}");
            for task in tasks {
                let task_name = task["name"].as_str().unwrap();
                if name == "web" && task_name == "lint" {
                    assert_eq!(task["script"], "eslint .");
                } else {
                    assert!(task["script"].is_null(), "{name}#{task_name}");
                }
                let dependencies = &task["directDependencies"]["items"];
                let expected_child = match task_name {
                    "lint" if name != "web" => Some(format!("{name}#lint:ruff")),
                    "check" => Some(format!("{name}#check:mypy")),
                    _ => None,
                };
                assert_eq!(
                    dependencies,
                    &json!(
                        expected_child
                            .into_iter()
                            .map(|full_name| json!({"fullName": full_name}))
                            .collect::<Vec<_>>()
                    ),
                    "{name}#{task_name}"
                );
            }
        }
    }

    #[tokio::test]
    async fn directly_affected_task_propagates_to_task_dependents() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        let pkg_graph = make_pkg_graph(root, &["lib-a", "app-a"]).await;

        let lib_build = TaskId::new("lib-a", "build");
        let app_test = TaskId::new("app-a", "test");
        let app_lint = TaskId::new("app-a", "lint");

        let engine = make_engine_with_edges(
            &[
                (lib_build.clone(), TaskDefinition::default()),
                (app_test.clone(), TaskDefinition::default()),
                (app_lint.clone(), TaskDefinition::default()),
            ],
            &[(app_test.clone(), lib_build.clone())],
        );

        let mut affected_packages = HashMap::new();
        affected_packages.insert(
            PackageName::from("lib-a"),
            PackageInclusionReason::FileChanged {
                file: AnchoredSystemPathBuf::try_from("packages/lib-a/index.ts").unwrap(),
            },
        );
        let changed_files =
            HashSet::from([AnchoredSystemPathBuf::try_from("packages/lib-a/index.ts").unwrap()]);

        let mock: Arc<dyn QueryRun> = Arc::new(MockQueryRun {
            recorded_calls: Default::default(),
            engine,
            workspace: make_workspace(root, pkg_graph, TurboJson::default()),
            affected_packages,
            changed_files,
        });

        let result = calculate_affected_tasks(&mock, None, None).unwrap();
        let reasons: HashMap<_, _> = result
            .iter()
            .map(|task| (task.task_id.clone(), &task.reason))
            .collect();

        assert!(matches!(
            reasons.get(&query_task_id(&lib_build)),
            Some(TaskChangeReason::FileChanged { file_path })
                if file_path == "packages/lib-a/index.ts"
        ));
        assert!(matches!(
            reasons.get(&query_task_id(&app_test)),
            Some(TaskChangeReason::DependencyTaskChanged {
                task_name,
                package_name,
            }) if task_name == "build" && package_name == "lib-a"
        ));
        assert!(
            !reasons.contains_key(&query_task_id(&app_lint)),
            "unrelated app task should not be affected: {reasons:?}"
        );
    }
}
