//! The planned tasks for one run: the settled task graph, the packages it
//! covers, and the inputs hashing and queries read.

use std::{
    collections::{BTreeMap, HashSet},
    io,
    process::Command,
    sync::{Arc, OnceLock},
};

use chrono::{DateTime, Local};
use tracing::Instrument;
use turbopath::AbsoluteSystemPath;
use turborepo_cache::AsyncCache;
use turborepo_env::EnvironmentVariableMap;
use turborepo_microfrontends_config::MicrofrontendsConfigs;
use turborepo_query_api::TaskHashError;
use turborepo_repository::{
    package_graph::{PackageGraph, PackageName, PackageNode},
    repo_files::RepoFiles,
};
use turborepo_run_context::Workspace;
use turborepo_run_summary::ScmStatePrefetch;
use turborepo_scm::SCM;
use turborepo_scope::TargetSelector;
use turborepo_style::ColorConfig;
use turborepo_task_access::TaskAccess;
use turborepo_task_graph::{Built, TaskGraph};
use turborepo_task_hash::{
    GlobalConfig, GlobalInputs, PackageInputsHashes, collect_global_file_hash_inputs,
    compute_external_deps_hashes, get_internal_deps_hash, global_hash::GLOBAL_CACHE_KEY,
};
use turborepo_telemetry::events::generic::GenericEventBuilder;
use turborepo_turbo_json::{TurboJson, TurboJsonLoader};
use turborepo_types::TaskDefinition;

use crate::{Error, ManagedRun, PendingRepoIndex, RunHashInputs, opts::Opts};

/// The final task graph and everything planned around it.
pub struct TaskPlan {
    pub(crate) workspace: Arc<Workspace>,
    pub(crate) repo_files: RepoFiles,
    pub(crate) opts: Arc<Opts>,
    pub(crate) filter_selectors: Arc<[TargetSelector]>,
    pub(crate) env_at_execution_start: EnvironmentVariableMap,
    pub(crate) managed_environment: Option<Arc<ManagedRun>>,
    pub(crate) filtered_pkgs: HashSet<PackageName>,
    pub(crate) engine: Arc<TaskGraph<Built, TaskDefinition>>,
    pub(crate) micro_frontend_configs: Option<MicrofrontendsConfigs>,
    pub(crate) task_access: Option<TaskAccess>,
    pub(crate) repo_index: PendingRepoIndex,
    pub(crate) run_telemetry: GenericEventBuilder,
    pub(crate) scm_state_prefetch: Arc<std::sync::Mutex<Option<ScmStatePrefetch>>>,
    pub(crate) hash_inputs: Arc<tokio::sync::OnceCell<RunHashInputs>>,
    pub(crate) start_at: DateTime<Local>,
    pub(crate) observability_enabled: bool,
    /// Whether [crate::Run::report] keeps the finished run's typed report.
    pub(crate) report_requested: bool,
    /// Kept alive for commands that keep a cache handle only for task access.
    #[allow(dead_code)]
    pub(crate) held_cache: Option<AsyncCache>,
}

impl TaskPlan {
    pub fn workspace(&self) -> &Workspace {
        &self.workspace
    }

    pub fn repo_root(&self) -> &AbsoluteSystemPath {
        self.workspace.repo_root()
    }

    pub fn opts(&self) -> &Opts {
        &self.opts
    }

    pub fn scm(&self) -> &SCM {
        &self.workspace.scm
    }

    pub fn turbo_json_loader(&self) -> &TurboJsonLoader {
        &self.workspace.turbo_json_loader
    }

    pub fn root_turbo_json(&self) -> &TurboJson {
        &self.workspace.root_turbo_json
    }

    pub fn pkg_dep_graph(&self) -> &PackageGraph {
        &self.workspace.pkg_dep_graph
    }

    pub fn pkg_dep_graph_handle(&self) -> Arc<PackageGraph> {
        self.workspace.pkg_dep_graph.clone()
    }

    pub fn engine(&self) -> &TaskGraph<Built, TaskDefinition> {
        &self.engine
    }

    pub fn filtered_pkgs(&self) -> &HashSet<PackageName> {
        &self.filtered_pkgs
    }

    pub fn color_config(&self) -> ColorConfig {
        self.workspace.color_config
    }

    pub fn get_relevant_packages(&self) -> HashSet<PackageName> {
        let packages: Vec<_> = self
            .filtered_pkgs
            .iter()
            .map(|pkg| PackageNode::Workspace(pkg.clone()))
            .collect();
        self.pkg_dep_graph()
            .transitive_closure(&packages)
            .into_iter()
            .filter_map(|node| match node {
                PackageNode::Root => None,
                PackageNode::Workspace(pkg) => Some(pkg.clone()),
            })
            .collect()
    }

    pub fn get_potential_tasks(&self) -> Result<BTreeMap<String, Vec<String>>, Error> {
        let mut tasks = BTreeMap::new();
        for context in self.pkg_dep_graph().package_task_contexts() {
            let name = context.package();
            if !self.filtered_pkgs.contains(name) {
                continue;
            }
            for native_task in context.native_tasks().tasks() {
                if !native_task.participates() && !native_task.registered() {
                    continue;
                }
                tasks
                    .entry(native_task.name().to_string())
                    .or_insert_with(Vec::new)
                    .push(name.to_string());
            }
        }
        Ok(tasks)
    }

    /// Write the task graph when the invocation asked for `--graph`.
    ///
    /// The graph needs only the plan: it opens no run session, cache, network
    /// client, or terminal UI.
    pub fn write_graph(&self) -> Result<(), Error> {
        let Some(graph_opts) = &self.opts.run_opts.graph else {
            return Ok(());
        };
        let spawner = SharedChildSpawner;
        let graphviz_warning: turborepo_task_graph::GraphvizWarningFn =
            Box::new(emit_graphviz_warning);
        turborepo_task_graph::write_graph(
            graph_opts,
            &self.engine,
            self.opts.run_opts.single_package,
            self.repo_root(),
            &spawner,
            Some(graphviz_warning),
            Some(&|filename: &AbsoluteSystemPath| {
                turborepo_log::info(
                    turborepo_log::Source::turbo(turborepo_log::Subsystem::Run),
                    format!("\n✓ Generated task graph in {filename}"),
                )
                .emit();
            }),
        )?;
        Ok(())
    }
}

/// Implementation of `ChildSpawner` for graph visualizer using `SpawnedChild`.
struct SharedChildSpawner;

impl turborepo_task_graph::ChildSpawner for SharedChildSpawner {
    type Child = SharedChildWrapper;

    fn spawn(&self, command: Command) -> Result<Self::Child, io::Error> {
        turborepo_process::spawn_child(command).map(SharedChildWrapper)
    }
}

/// Wrapper around `SpawnedChild` to implement `ChildProcess` trait.
struct SharedChildWrapper(turborepo_process::SpawnedChild);

impl turborepo_task_graph::ChildProcess for SharedChildWrapper {
    fn take_stdin(&self) -> Option<Box<dyn io::Write + Send>> {
        self.0
            .take_stdin()
            .map(|s| Box::new(s) as Box<dyn io::Write + Send>)
    }

    fn wait(&self) -> Result<(), io::Error> {
        self.0.wait().map(|_| ())
    }
}

fn emit_graphviz_warning() -> Result<(), io::Error> {
    turborepo_log::warn(
        turborepo_log::Source::turbo(turborepo_log::Subsystem::Run),
        "`turbo` uses Graphviz to generate an image of your graph, but Graphviz isn't installed \
         on this machine.\n\nNote: --graph output to .png, .jpg, .pdf, and .json is deprecated \
         and will be removed in version 3.0. Use .svg, .html, .mermaid, or .dot instead.\n\nIn \
         the meantime, you can use this string output with an online Dot graph viewer.",
    )
    .emit();
    Ok(())
}

impl TaskPlan {
    /// The run's pre-execution hash inputs, computed on first use.
    ///
    /// Execution hands them to the visitor; a query hashes tasks from them.
    /// Both need the same expensive inputs, so they are computed once per run
    /// instead of per consumer.
    pub(crate) async fn hash_inputs(&self) -> Result<&RunHashInputs, TaskHashError> {
        self.hash_inputs
            .get_or_try_init(|| async {
                // Barrier for the untracked-file scan: file hashing below needs
                // the complete index. Nothing executes before this resolves, so
                // hash error semantics are unchanged from when `Run`
                // construction waited.
                let repo_index = {
                    self.repo_index
                        .get()
                        .instrument(tracing::info_span!("repo_index_untracked_await"))
                        .await
                };
                // The hashing view is chosen once for every input and tracked
                // output query in this plan. Without a pre-built index the same
                // package-count policy decides whether one is worth building.
                let hashing_scm = match repo_index {
                    Some(index) => self.scm().clone().with_repo_index(index),
                    None => turborepo_rayon_compat::block_in_place(|| {
                        self.scm()
                            .build_repo_index(self.pkg_dep_graph().len())
                            .map(Arc::new)
                            .map(|index| self.scm().clone().with_repo_index(index))
                            .unwrap_or_else(|| self.scm().clone())
                    }),
                };

                let is_monorepo = !self.opts.run_opts.single_package;

                // Run four expensive operations concurrently using rayon::scope:
                // 1. Package file hashing - walks every package's files and computes hashes
                // 2. Internal deps hashing - walks root internal dependency packages
                // 3. Global file hash inputs - globwalks global deps and hashes them
                // 4. External deps hashing - hashes every package's transitive lockfile
                //    dependencies (consumed later by the task hasher)
                //
                // These are completely independent and dominate the pre-execution
                // phase. Running them in parallel can significantly reduce wall-clock
                // time.
                let internal_dep_paths = is_monorepo.then(|| {
                    self.pkg_dep_graph()
                        .root_internal_package_dependencies_paths()
                });

                let mut file_hash_result = None;
                let mut internal_deps_result = None;
                let mut global_file_result = None;
                let mut external_deps_hashes = None;

                let _hash_scope_span = tracing::info_span!("hash_scope").entered();
                turborepo_rayon_compat::block_in_place(|| {
                    rayon::scope(|s| {
                        s.spawn(|_| {
                            let _span = tracing::info_span!("calculate_file_hashes_task").entered();
                            let needs_expanded = self.opts.run_opts.dry_run.is_some()
                                || self.opts.run_opts.summarize
                                || self.observability_enabled
                                || self.report_requested;
                            file_hash_result = Some(PackageInputsHashes::calculate_file_hashes(
                                &hashing_scm,
                                self.engine.tasks(),
                                self.pkg_dep_graph(),
                                self.engine.task_definitions(),
                                self.repo_root(),
                                needs_expanded,
                            ));
                        });
                        s.spawn(|_| {
                            let _span =
                                tracing::info_span!("get_internal_deps_hash_task").entered();
                            internal_deps_result = Some(
                                internal_dep_paths
                                    .map(|dep_paths| {
                                        get_internal_deps_hash(
                                            &hashing_scm,
                                            self.repo_root(),
                                            dep_paths,
                                        )
                                    })
                                    .transpose(),
                            );
                        });
                        s.spawn(|_| {
                            let _span = tracing::info_span!("collect_global_file_hash_inputs_task")
                                .entered();
                            let resolution_file_fallback = self
                                .pkg_dep_graph()
                                .external_resolution_fallback_inputs()
                                .unwrap_or_default();
                            global_file_result = Some(collect_global_file_hash_inputs(
                                self.repo_root(),
                                self.pkg_dep_graph().javascript().package_manager(),
                                &resolution_file_fallback,
                                self.root_turbo_json().global_deps_for_hash(),
                                &self.env_at_execution_start,
                                &self.root_turbo_json().global_env,
                                self.scm(),
                                &self.repo_files,
                            ));
                        });
                        if is_monorepo {
                            s.spawn(|_| {
                                let _span =
                                    tracing::info_span!("compute_external_deps_hashes_task")
                                        .entered();
                                external_deps_hashes =
                                    Some(compute_external_deps_hashes(self.pkg_dep_graph()));
                            });
                        }
                    });
                });

                drop(_hash_scope_span);

                let package_inputs_hashes =
                    file_hash_result.ok_or(TaskHashError::FileHashTaskIncomplete)??;
                let root_internal_dependencies_hash =
                    internal_deps_result.ok_or(TaskHashError::InternalDepsTaskIncomplete)??;
                let global_file_inputs =
                    global_file_result.ok_or(TaskHashError::GlobalFileHashTaskIncomplete)??;
                let external_deps_hashes = external_deps_hashes.transpose()?;

                let root_external_dependencies_hash = if is_monorepo {
                    let cache = external_deps_hashes.as_ref().ok_or_else(|| {
                        TaskHashError::TaskHash(Box::new(
                            turborepo_task_hash::Error::MissingExternalDependencyHash(
                                PackageName::Root,
                            ),
                        ))
                    })?;
                    Some(
                        cache
                            .get(PackageName::Root.as_str())
                            .cloned()
                            .ok_or_else(|| {
                                TaskHashError::TaskHash(Box::new(
                                    turborepo_task_hash::Error::MissingExternalDependencyHash(
                                        PackageName::Root,
                                    ),
                                ))
                            })?,
                    )
                } else {
                    None
                };

                // Bind every task to the selected portable snapshot, never the
                // local generation path. Preserve the exact original key when
                // unconfigured.
                let global_cache_key = self
                    .managed_environment
                    .as_ref()
                    .map(|tools| {
                        format!(
                            "{GLOBAL_CACHE_KEY}:turborepo.setup.execution.v1:{}",
                            tools.snapshot().fingerprint()
                        )
                    })
                    .unwrap_or_else(|| GLOBAL_CACHE_KEY.to_string());

                let global = GlobalInputs::collect(
                    global_file_inputs,
                    root_internal_dependencies_hash,
                    root_external_dependencies_hash,
                    global_cache_key,
                    GlobalConfig {
                        root_engines: self.pkg_dep_graph().root_engines(),
                        env: &self.root_turbo_json().global_env,
                        pass_through_env: self.root_turbo_json().global_pass_through_env.as_deref(),
                        env_mode: self.opts.run_opts.env_mode,
                        framework_inference: self.opts.run_opts.framework_inference,
                        global_configuration: self.opts.future_flags.global_configuration,
                    },
                );
                let global_hashes = global.calculate_global_hashes();
                let task_env = global.task_env(&self.env_at_execution_start)?;

                Ok(RunHashInputs {
                    package_inputs_hashes,
                    external_deps_hashes,
                    global,
                    global_hashes,
                    task_env,
                    task_hashes: OnceLock::new(),
                })
            })
            .await
    }
}
