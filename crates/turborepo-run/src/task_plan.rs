//! The planned tasks for one run: the settled task graph, the packages it
//! covers, and the inputs hashing and queries read.

use std::{
    collections::{BTreeMap, HashSet},
    sync::Arc,
};

use chrono::{DateTime, Local};
use turbopath::AbsoluteSystemPath;
use turborepo_cache::AsyncCache;
use turborepo_engine::{Built, Engine};
use turborepo_env::EnvironmentVariableMap;
use turborepo_microfrontends_config::{MicrofrontendsConfigs, UnifiedTurboJsonLoader};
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
use turborepo_telemetry::events::generic::GenericEventBuilder;
use turborepo_turbo_json::TurboJson;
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
    pub(crate) engine: Arc<Engine<Built, TaskDefinition>>,
    pub(crate) micro_frontend_configs: Option<MicrofrontendsConfigs>,
    pub(crate) task_access: Option<TaskAccess>,
    pub(crate) repo_index: PendingRepoIndex,
    pub(crate) run_telemetry: GenericEventBuilder,
    pub(crate) scm_state_prefetch: Arc<std::sync::Mutex<Option<ScmStatePrefetch>>>,
    pub(crate) hash_inputs: Arc<tokio::sync::OnceCell<RunHashInputs>>,
    pub(crate) start_at: DateTime<Local>,
    pub(crate) observability_enabled: bool,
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

    pub fn turbo_json_loader(&self) -> &UnifiedTurboJsonLoader {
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

    pub fn engine(&self) -> &Engine<Built, TaskDefinition> {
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

    pub(crate) fn task_access(&self) -> Option<&TaskAccess> {
        self.task_access.as_ref()
    }
}
