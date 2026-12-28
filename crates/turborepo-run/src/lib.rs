#![allow(clippy::disallowed_macros)]

pub mod affected_tests;
pub mod boundaries;
pub mod builder;
pub mod engine_loader;
mod error;
mod frontend;
mod log_sinks;
mod microfrontends_proxy;
pub mod opts;
mod plan;
mod session;
mod task_plan;

pub use frontend::RunFrontend;
pub use log_sinks::LogSinks;
pub use session::{CacheHandle, RunSession};
pub use shutdown::RunStopper;
pub use task_plan::TaskPlan;
pub use turborepo_setup_engine::{ManagedEnvironment, ManagedError, ManagedRun};
pub(crate) mod scope;
mod shutdown;
#[cfg(test)]
mod task_definition_test;

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::{Arc, OnceLock, atomic::AtomicBool},
};

use tokio::task::JoinHandle;
use tracing::{Instrument, debug, instrument};
use turbopath::{AbsoluteSystemPath, AbsoluteSystemPathBuf};
use turborepo_api_client::CredentialProvider;

#[derive(Clone)]
pub struct RunBuilderInput {
    pub repo_root: AbsoluteSystemPathBuf,
    pub color_config: ColorConfig,
    pub opts: Opts,
    pub version: &'static str,
    /// Run-only opt-in. Other graph consumers leave this absent.
    pub managed_environment: Option<Arc<ManagedRun>>,
    /// The parsed root `turbo.json` carried down from configuration resolution
    /// so the task loader reuses it instead of re-reading the file.
    pub root_config: Option<turborepo_turbo_json::RootConfig>,
    /// Supplies replacement credentials when the remote cache rejects the
    /// current token. Absent for runs that use static credentials only.
    pub credential_provider: Option<Arc<dyn CredentialProvider>>,
}

use turborepo_ci::Vendor;
pub use turborepo_env::EnvironmentVariableMap;
use turborepo_process::ProcessManager;
use turborepo_query_api::{QueryTaskHash, QueryTaskId, TaskHashError};
use turborepo_repository::package_graph::{PackageGraph, PackageName};
pub use turborepo_run_cache::RunCache;
pub use turborepo_run_context::Workspace;
use turborepo_run_summary::{
    GlobalEnvVarSummary, GlobalHashSummary, RunReport as SummaryReport, RunTracker, SummaryConfig,
};
use turborepo_scm::{RepoGitIndex, SCM};
use turborepo_scope::Selection;
use turborepo_signals::SignalHandler;
use turborepo_style::ColorConfig;
use turborepo_task_executor::{ExecConfig, Scheduler, TaskHook, TaskRunner};
use turborepo_task_graph::{Built, TaskGraph};
use turborepo_task_hash::{
    GlobalHashes, GlobalInputs, HashPlan, PackageInputsHashes, PrecomputedTask, TaskHasher,
    deferred_task_hash_message,
};
use turborepo_tui::{self as tui, TuiSender};
use turborepo_turbo_json::{TurboJson, TurboJsonLoader};
use turborepo_types::{TaskDefinition, UIMode};
use turborepo_ui::TerminalSink;

pub use crate::error::{
    CacheError, ConfigurationError, Error, ExecutionError, GraphError, IoError, RepositoryError,
};
use crate::opts::{Opts, RemoteCacheDisabledReason};

/// Whether the `• turbo <version>` line should be shown. Disabled in CI and
/// when `TURBO_PRINT_VERSION_DISABLED` is `1` or `true`.
#[allow(clippy::disallowed_methods)]
pub fn should_print_version() -> bool {
    let disabled = std::env::var("TURBO_PRINT_VERSION_DISABLED")
        .is_ok_and(|var| matches!(var.as_str(), "1" | "true"));
    !disabled && !turborepo_ci::is_ci()
}

/// Live status of the remote cache, determined by a preflight API check
/// that runs concurrently with graph building.
#[derive(Debug, Clone, Copy)]
pub enum RemoteCacheUnavailableReason {
    SavedVercelCredentialDestination,
    CouldNotConnect,
    UsageLimitExceeded,
    SpendingPaused,
    DisabledForTeam,
    AuthenticationFailed,
    UnexpectedServerError,
}

/// Resolved remote cache status for the run prelude display.
#[derive(Debug, Clone, Copy)]
pub enum RemoteCacheStatus {
    Disabled(RemoteCacheDisabledReason),
    Enabled,
    /// Remote reads are enabled but uploads are skipped, either by the
    /// server (read-only token) or by configuration.
    EnabledReadOnly,
    Unavailable(RemoteCacheUnavailableReason),
}

/// A repo index whose untracked-file scan may still be running in the
/// background. Holding this instead of the finished index lets `Run`
/// construction complete without waiting for the scan; consumers await
/// [`PendingRepoIndex::get`] at their barrier point and share the result.
///
/// A scan task that fails to join (panic/cancellation) resolves to `None`:
/// every consumer treats the index as an optimization and has a slower
/// index-free fallback.
#[derive(Clone)]
pub struct PendingRepoIndex {
    index: futures::future::Shared<futures::future::BoxFuture<'static, Option<Arc<RepoGitIndex>>>>,
}

impl PendingRepoIndex {
    pub(crate) fn new(task: tokio::task::JoinHandle<Option<RepoGitIndex>>) -> Self {
        use futures::FutureExt;
        Self {
            index: async move {
                task.await
                    .unwrap_or_else(|e| {
                        tracing::debug!("repo index task failed to join: {e}");
                        None
                    })
                    .map(Arc::new)
            }
            .boxed()
            .shared(),
        }
    }

    pub(crate) async fn get(&self) -> Option<Arc<RepoGitIndex>> {
        self.index.clone().await
    }
}

#[derive(Clone)]
pub(crate) struct RunServices {
    pub(crate) processes: ProcessManager,
    pub(crate) signal_handler: SignalHandler,
    // CLI and watch pass this in; keep it alive for the duration of the run
    // until query-server ownership and shutdown behavior are reviewed.
    #[allow(dead_code)]
    pub(crate) query_server: Option<Arc<dyn turborepo_query_api::QueryServer>>,
    pub(crate) shutdown_started_emitted: Arc<AtomicBool>,
}

#[derive(Clone)]
pub struct Run {
    plan: Arc<TaskPlan>,
    session: RunSession,
    remote_cache_status: RemoteCacheStatus,
    services: RunServices,
    /// Whether the caller asked for a typed report of the finished run.
    report_requested: bool,
    /// The report from the most recent visit, when one was requested.
    report: Arc<std::sync::Mutex<Option<SummaryReport>>>,
}

/// Task hashes keyed by task identity, as a dry-run summary reports them.
type TaskHashes = HashMap<QueryTaskId, QueryTaskHash>;

/// The pre-execution hash inputs for a run.
///
/// These are the expensive parts of hashing that do not depend on which tasks
/// run or on their order: package file hashes, global file inputs, internal
/// and external dependency hashes, and the global hash. Execution hands them
/// to the scheduler; a query hashes tasks from them. Computing them once per
/// run keeps both paths in agreement.
pub(crate) struct RunHashInputs {
    package_inputs_hashes: PackageInputsHashes,
    external_deps_hashes: Option<HashMap<String, String>>,
    /// Every global hash input, collected once for the whole run.
    global: GlobalInputs,
    global_hashes: GlobalHashes,
    /// The environment tasks inherit from the global configuration.
    task_env: EnvironmentVariableMap,
    /// Task hashes derived from the inputs above, computed on first request.
    task_hashes: OnceLock<Arc<TaskHashes>>,
}

fn hash_config(run_opts: &opts::RunOpts) -> turborepo_task_hash::HashConfig {
    turborepo_task_hash::HashConfig {
        framework_inference: run_opts.framework_inference,
        single_package: run_opts.single_package,
        env_mode: run_opts.env_mode,
        pass_through_args: run_opts.pass_through_args.clone(),
    }
}

fn summary_config(run_opts: &opts::RunOpts) -> SummaryConfig {
    SummaryConfig {
        dry_run: run_opts.dry_run,
        should_save: run_opts.summarize,
        single_package: run_opts.single_package,
        framework_inference: run_opts.framework_inference,
        pass_through_args: run_opts.pass_through_args.clone(),
    }
}

impl RunHashInputs {
    /// Hash and hash reason for every task in the run's Task Graph.
    fn task_hashes(&self, plan: &TaskPlan) -> Result<Arc<TaskHashes>, TaskHashError> {
        if let Some(task_hashes) = self.task_hashes.get() {
            return Ok(task_hashes.clone());
        }
        let task_hashes = Arc::new(self.calculate_task_hashes(plan)?);
        // Racing first callers both compute the same hashes; the first result
        // stored is kept.
        Ok(self.task_hashes.get_or_init(|| task_hashes).clone())
    }

    fn calculate_task_hashes(&self, plan: &TaskPlan) -> Result<TaskHashes, TaskHashError> {
        let engine = &plan.engine;
        let config = hash_config(&plan.opts.run_opts);
        let global_env_mode = config.env_mode;
        let mut task_hasher = TaskHasher::new(
            self.package_inputs_hashes.clone(),
            config,
            &plan.env_at_execution_start,
            &self.global_hashes,
            plan.repo_root(),
            self.task_env.clone(),
            &self.global.env,
        );
        if let Some(external_deps_hashes) = &self.external_deps_hashes {
            task_hasher.set_external_deps_hash_cache(external_deps_hashes.clone());
        }
        let hash_plan = HashPlan::new(
            task_hasher,
            plan.pkg_dep_graph(),
            plan.scm(),
            global_env_mode,
        );

        // Query reports the hashes a dry-run summary reports: a task whose
        // hash waits for a dependency is deferred with its reason.
        let mut computed = turborepo_blocking::block_in_place(|| {
            let _span = tracing::info_span!("precompute_task_hashes").entered();
            hash_plan.compute(engine, &plan.run_telemetry, true)
        })?;

        let mut hashes = HashMap::with_capacity(engine.task_ids().count());
        for task_id in engine.task_ids() {
            let precomputed = computed
                .take(task_id)
                .ok_or(TaskHashError::MissingTaskGraphEntry)?;
            let hash = match precomputed {
                PrecomputedTask::Ready(facts) => QueryTaskHash {
                    hash: Some(facts.hash),
                    hash_reason: None,
                },
                PrecomputedTask::Deferred => {
                    let definition = engine
                        .task_definition(task_id)
                        .ok_or(TaskHashError::MissingTaskGraphEntry)?;
                    QueryTaskHash {
                        hash: None,
                        hash_reason: Some(
                            deferred_task_hash_message(&definition.inputs).to_string(),
                        ),
                    }
                }
            };
            hashes.insert(query_task_id(task_id), hash);
        }

        Ok(hashes)
    }
}

// The join handle covers the render thread plus its sink-restoring
// watchdog; render errors are logged there, not surfaced to the caller.
type UIResult<T> = Result<Option<(T, JoinHandle<()>)>, Error>;

type TuiResult = UIResult<TuiSender>;

/// The cache endpoint shown in messages: scheme, host, and port only, or a
/// placeholder when the URL cannot be parsed.
fn sanitized_cache_endpoint(api_url: &str) -> String {
    let Ok(url) = url::Url::parse(api_url) else {
        return "<configured remote cache>".to_string();
    };
    let Some(host) = url.host_str() else {
        return "<configured remote cache>".to_string();
    };
    match url.port() {
        Some(port) => format!("{}://{host}:{port}", url.scheme()),
        None => format!("{}://{host}", url.scheme()),
    }
}

fn remote_cache_status_message(status: RemoteCacheStatus, api_url: &str) -> (String, bool) {
    match status {
        RemoteCacheStatus::Enabled => ("Remote caching enabled".to_string(), false),
        RemoteCacheStatus::EnabledReadOnly => {
            ("Remote caching enabled (read-only)".to_string(), false)
        }
        RemoteCacheStatus::Disabled(reason) => {
            let msg = match reason {
                RemoteCacheDisabledReason::NotLinked => "Remote caching disabled".to_string(),
                RemoteCacheDisabledReason::TokenWithoutTeam => {
                    "Remote caching disabled (TURBO_TOKEN set without TURBO_TEAM)".to_string()
                }
                RemoteCacheDisabledReason::InConfig => {
                    "Remote caching disabled (in configuration)".to_string()
                }
                RemoteCacheDisabledReason::ByFlags => {
                    "Remote caching disabled (by flags)".to_string()
                }
                RemoteCacheDisabledReason::RequestedWithoutCredentials => {
                    "Remote caching disabled (remote cache requested \u{2014} set TURBO_TOKEN and \
                     TURBO_TEAM, or run \"turbo login\" and \"turbo link\")"
                        .to_string()
                }
                RemoteCacheDisabledReason::VercelDpopLogin => {
                    "Remote caching disabled (Vercel CLI is using a device-bound DPoP login \
                     \u{2014} run \"turbo login\" to create a Turborepo session)"
                        .to_string()
                }
                RemoteCacheDisabledReason::RequestedWithVercelDpopLogin => {
                    "Remote caching disabled (remote cache requested \u{2014} Vercel CLI is using \
                     a device-bound DPoP login; run \"turbo login\" and \"turbo link\", or set \
                     TURBO_TOKEN and TURBO_TEAM)"
                        .to_string()
                }
            };
            (msg, false)
        }
        RemoteCacheStatus::Unavailable(reason) => {
            let endpoint = sanitized_cache_endpoint(api_url);
            let msg = match reason {
                RemoteCacheUnavailableReason::SavedVercelCredentialDestination => {
                    turborepo_api_client::Error::SavedVercelCredentialDestination.to_string()
                }
                RemoteCacheUnavailableReason::CouldNotConnect => {
                    format!("Remote caching unavailable (Could not connect to \"{endpoint}\")")
                }
                RemoteCacheUnavailableReason::AuthenticationFailed => {
                    "Remote caching unavailable (Authentication failed \u{2014} check TURBO_TOKEN \
                     or run \"turbo login\")"
                        .to_string()
                }
                RemoteCacheUnavailableReason::UsageLimitExceeded => {
                    "Remote caching unavailable (Usage limit exceeded)".to_string()
                }
                RemoteCacheUnavailableReason::SpendingPaused => {
                    "Remote caching unavailable (Spending paused)".to_string()
                }
                RemoteCacheUnavailableReason::DisabledForTeam => {
                    "Remote caching unavailable (Disabled for this team)".to_string()
                }
                RemoteCacheUnavailableReason::UnexpectedServerError => {
                    format!(
                        "Remote caching unavailable (Unexpected server error at \"{endpoint}\")"
                    )
                }
            };
            (msg, true)
        }
    }
}

/// The run summary's record of the global hash, made from the same inputs
/// the run's cache key came from.
fn summarize_global_hash<'a>(
    inputs: &'a GlobalInputs,
    env_at_execution_start: &'a EnvironmentVariableMap,
) -> Result<GlobalHashSummary<'a>, turborepo_run_summary::Error> {
    let pass_through =
        inputs
            .pass_through_env
            .as_deref()
            .map(
                |pass_through_env| -> Result<
                    turborepo_env::EnvironmentVariablePairs,
                    turborepo_run_summary::Error,
                > {
                    Ok(env_at_execution_start
                        .from_wildcards(pass_through_env)
                        .map_err(turborepo_run_summary::Error::Env)?
                        .to_secret_hashable())
                },
            )
            .transpose()?;

    Ok(GlobalHashSummary {
        root_key: &inputs.global_cache_key,
        files: inputs
            .global_file_hash_map
            .iter()
            .map(|(path, hash)| (path.clone(), hash.clone()))
            .collect(),
        // This can be empty in single package mode
        hash_of_external_dependencies: inputs
            .root_external_dependencies_hash
            .as_deref()
            .unwrap_or_default(),
        hash_of_internal_dependencies: inputs
            .root_internal_dependencies_hash
            .as_deref()
            .unwrap_or_default(),
        environment_variables: GlobalEnvVarSummary {
            specified: turborepo_run_summary::GlobalEnvConfiguration {
                env: &inputs.env,
                pass_through_env: inputs.pass_through_env.as_deref(),
            },
            configured: Some(
                inputs
                    .resolved_env_vars
                    .by_source
                    .explicit
                    .to_secret_hashable(),
            ),
            inferred: Some(
                inputs
                    .resolved_env_vars
                    .by_source
                    .matching
                    .to_secret_hashable(),
            ),
            pass_through,
        },
        engines: inputs.engines.as_ref().map(|engines| {
            engines
                .iter()
                .map(|(key, value)| (key.as_str(), value.as_str()))
                .collect()
        }),
    })
}

impl Run {
    /// The planned tasks and repository state shared with query paths.
    pub fn plan(&self) -> Arc<TaskPlan> {
        self.plan.clone()
    }

    /// The run session a caller can reuse to plan another change.
    pub fn session(&self) -> &RunSession {
        &self.session
    }

    /// The remote cache status resolved for this session.
    pub fn remote_cache_status(&self) -> RemoteCacheStatus {
        self.remote_cache_status
    }

    /// The typed report of the run that finished, when the caller asked for one
    /// with [`builder::RunBuilder::with_report`].
    pub fn report(&self) -> Option<turborepo_run_summary::RunReport> {
        self.report.lock().ok().and_then(|slot| slot.clone())
    }

    /// Emit run prelude through `turborepo_log`. In stream mode,
    /// `TerminalSink` writes these to stdout; in TUI mode, `TuiSink`
    /// captures them for the log panel.
    pub(crate) fn emit_run_prelude_logs(&self) {
        let pad = "   ";
        turborepo_log::info(
            turborepo_log::Source::turbo(turborepo_log::Subsystem::Run),
            "",
        )
        .emit();

        if should_print_version() {
            turborepo_log::info(
                turborepo_log::Source::turbo(turborepo_log::Subsystem::Run),
                format!("{pad}• turbo {}", self.plan.workspace.version),
            )
            .emit();
        }

        let targets_list = self.plan.opts.run_opts.tasks.join(", ");
        if self.plan.opts.run_opts.single_package {
            turborepo_log::info(
                turborepo_log::Source::turbo(turborepo_log::Subsystem::Run),
                format!("{pad}• Running {targets_list}"),
            )
            .emit();
        } else {
            let mut packages = self
                .plan
                .filtered_pkgs
                .iter()
                .map(|workspace_name| workspace_name.to_string())
                .collect::<Vec<String>>();
            packages.sort();
            turborepo_log::info(
                turborepo_log::Source::turbo(turborepo_log::Subsystem::Run),
                format!("{pad}• Packages in scope: {}", packages.join(", ")),
            )
            .emit();
            turborepo_log::info(
                turborepo_log::Source::turbo(turborepo_log::Subsystem::Run),
                format!(
                    "{pad}• Running {targets_list} in {package_count} {package_label}",
                    package_count = self.plan.filtered_pkgs.len(),
                    package_label = if self.plan.filtered_pkgs.len() == 1 {
                        "package"
                    } else {
                        "packages"
                    }
                ),
            )
            .emit();
        }

        let (base_msg, is_warning) = remote_cache_status_message(
            self.remote_cache_status,
            &self.plan.opts.api_client_opts.api_url,
        );

        let cache_status = if self.plan.opts.run_opts.is_shared_worktree_cache {
            format!("{pad}• {base_msg}, using shared worktree cache")
        } else {
            format!("{pad}• {base_msg}")
        };

        if is_warning {
            turborepo_log::warn(
                turborepo_log::Source::turbo(turborepo_log::Subsystem::Run),
                cache_status,
            )
            .emit();
        } else {
            turborepo_log::info(
                turborepo_log::Source::turbo(turborepo_log::Subsystem::Run),
                cache_status,
            )
            .emit();
        }
        turborepo_log::info(
            turborepo_log::Source::turbo(turborepo_log::Subsystem::Run),
            "",
        )
        .emit();
    }

    pub fn turbo_json_loader(&self) -> &TurboJsonLoader {
        &self.plan.workspace.turbo_json_loader
    }

    pub fn opts(&self) -> &Opts {
        &self.plan.opts
    }

    pub fn repo_root(&self) -> &AbsoluteSystemPath {
        &self.plan.workspace.repo_root
    }

    pub fn workspace(&self) -> &Workspace {
        &self.plan.workspace
    }

    pub fn scm(&self) -> &SCM {
        &self.plan.workspace.scm
    }

    /// The run's cache (local, remote, signing and `--cache` as configured).
    pub fn run_cache(&self) -> &Arc<RunCache> {
        self.session.run_cache()
    }

    pub fn root_turbo_json(&self) -> &TurboJson {
        &self.plan.workspace.root_turbo_json
    }

    // Produces the transitive closure of the filtered packages,
    // i.e. the packages relevant for this run.
    #[instrument(skip(self), ret)]
    pub fn get_relevant_packages(&self) -> HashSet<PackageName> {
        let packages: Vec<_> = self.plan.filtered_pkgs.iter().cloned().collect();
        self.pkg_dep_graph()
            .relationships()
            .filtering()
            .dependency_closure(&packages)
            .unwrap_or_default()
            .into_iter()
            .collect()
    }

    // Produces a map of tasks to the packages where they're defined.
    // Used to print a list of potential tasks to run. Obeys the `--filter` flag
    pub fn get_potential_tasks(&self) -> Result<BTreeMap<String, Vec<String>>, Error> {
        let mut tasks = BTreeMap::new();
        for context in self.pkg_dep_graph().package_task_contexts() {
            let name = context.package();
            if !self.plan.filtered_pkgs.contains(name) {
                continue;
            }
            // Authored scripts and registered native tasks both come from the
            // native-task catalog produced at repository construction.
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

    pub fn pkg_dep_graph(&self) -> &PackageGraph {
        &self.plan.workspace.pkg_dep_graph
    }

    /// The package graph as a shared handle so watch-mode partial reruns can
    /// reuse it when no graph-defining file (manifests, lockfile, workspace
    /// configuration) changed between runs.
    pub fn pkg_dep_graph_handle(&self) -> Arc<PackageGraph> {
        self.plan.workspace.pkg_dep_graph.clone()
    }

    pub fn engine(&self) -> &TaskGraph<Built, TaskDefinition> {
        &self.plan.engine
    }

    pub fn filtered_pkgs(&self) -> &HashSet<PackageName> {
        &self.plan.filtered_pkgs
    }

    pub fn color_config(&self) -> ColorConfig {
        self.plan.workspace.color_config
    }

    pub fn has_tui(&self) -> bool {
        self.plan.opts.run_opts.output.presenter.use_tui()
    }

    fn should_start_ui(&self) -> Result<bool, Error> {
        Ok(self.plan.opts.run_opts.output.presenter.use_tui()
            && self.plan.opts.run_opts.dry_run.is_none()
            && tui::terminal_big_enough()?)
    }

    pub(crate) async fn start_ui(
        self: &Arc<Self>,
        terminal_sink: Arc<TerminalSink>,
    ) -> UIResult<TuiSender> {
        match self.plan.opts.run_opts.output.presenter {
            UIMode::Tui => self.start_terminal_ui(terminal_sink).await,
            UIMode::Stream | UIMode::StreamWithTimestamps => Ok(None),
        }
    }

    #[allow(clippy::type_complexity)]
    async fn start_terminal_ui(&self, terminal_sink: Arc<TerminalSink>) -> TuiResult {
        if !self.should_start_ui()? {
            return Ok(None);
        }

        let task_names = self.plan.engine.tasks_with_command(self.pkg_dep_graph());
        // If there aren't any tasks to run, then shouldn't start the UI
        if task_names.is_empty() {
            return Ok(None);
        }

        let (sender, receiver) = TuiSender::new();
        let color_config = self.color_config();
        let scrollback_len = self.plan.opts.tui_opts.scrollback_length;
        let repo_root = self.repo_root().to_owned();
        let signal_handler = self.services.signal_handler.clone();
        let interrupt = Arc::new(move || signal_handler.notify_signal());
        let handle = tui::spawn_run_app(
            task_names,
            receiver,
            color_config,
            repo_root,
            scrollback_len,
            Some(interrupt),
            terminal_sink,
        )?;

        // The terminal UI owns the pane size, so every task's pseudoterminal
        // starts at it. Reading it here keeps the size in one place instead of
        // asking the UI again from the code that visits the graph.
        if let Some(pane_size) = sender
            .pane_size()
            .instrument(tracing::debug_span!("configure_pane_size"))
            .await
        {
            self.services
                .processes
                .set_pty_size(pane_size.rows, pane_size.cols);
        }

        // The TUI thread owns the `ScreenGuard` on `terminal_sink`, so normal
        // shutdown, render errors, and panics all drop the guard and restore
        // streaming automatically. This task surfaces render errors and panics
        // in tracing.
        let handle = tokio::spawn(async move {
            match handle.await {
                Ok(Err(e)) => tracing::error!("error encountered rendering tui: {e}"),
                Err(e) => tracing::error!("render thread panicked: {e}"),
                Ok(Ok(())) => {}
            }
        });

        Ok(Some((sender, handle)))
    }

    #[instrument(skip_all)]
    async fn execute_scheduler(
        &self,
        ui_sender: Option<TuiSender>,
        is_watch: bool,
        proxy_shutdown: Option<microfrontends_proxy::ProxyShutdown>,
    ) -> Result<i32, Error> {
        // Dry runs start resolving the summary's SCM state (a git subprocess)
        // during repo discovery. Hand it to the tracker so the summary
        // doesn't spawn git after the scheduler finishes.
        let scm_state_prefetch = self
            .plan
            .scm_state_prefetch
            .lock()
            .ok()
            .and_then(|mut prefetch| prefetch.take());

        self.pkg_dep_graph()
            .package_task_context(&PackageName::Root)
            .ok_or(Error::MissingRootWorkspace)?;

        let hash_inputs = self.plan.hash_inputs().await?;

        if let Some(tools) = &self.plan.managed_environment {
            tools.revalidate().map_err(Error::ManagedTools)?;
        }

        let global_hash_summary =
            summarize_global_hash(&hash_inputs.global, &self.plan.env_at_execution_start)?;

        let run_tracker = RunTracker::new(
            self.plan.start_at,
            self.plan.opts.synthesize_command(),
            self.plan.workspace.version,
            Vendor::get_user(),
            self.session.observability_handle().cloned(),
        )
        .with_scm_state_prefetch(scm_state_prefetch)
        .with_report(self.report_requested);

        let run_opts = &self.plan.opts.run_opts;
        // The task graph reads execution settings from a plain struct the run
        // builds here, not from the CLI's option type.
        let exec = ExecConfig {
            pass_through_args: &run_opts.pass_through_args,
            tasks: &run_opts.tasks,
            concurrency: run_opts.concurrency,
            env_mode: run_opts.env_mode,
            continue_on_error: run_opts.continue_on_error,
            log_order: run_opts.output.log_order,
            log_prefix: run_opts.log_prefix,
            single_package: run_opts.single_package,
            is_github_actions: run_opts.is_github_actions,
            ui_mode: run_opts.output.presenter,
        };

        let pane_size_rx = ui_sender
            .as_ref()
            .filter(|_| self.services.processes.use_pty())
            .map(TuiSender::subscribe_pane_size);

        let Some(task_access) = self.plan.task_access.as_ref() else {
            unreachable!("runs are built with a session cache");
        };
        let task_hook: Arc<dyn TaskHook> = Arc::new(task_access.clone());
        let dry_run = run_opts.dry_run.is_some();
        let mut scheduler = Scheduler::new(
            self.plan.workspace.as_ref(),
            self.session.run_cache().clone(),
            run_tracker,
            self.session.run_events().clone(),
            task_hook,
            exec,
            summary_config(run_opts),
            hash_config(run_opts),
            hash_inputs.package_inputs_hashes.clone(),
            &self.plan.env_at_execution_start,
            &hash_inputs.global_hashes,
            self.services.processes.clone(),
            hash_inputs.task_env.clone(),
            &hash_inputs.global.env,
            TaskRunner::new(is_watch, dry_run),
            self.plan.micro_frontend_configs.as_ref(),
            hash_inputs.external_deps_hashes.clone(),
        )
        .await?;

        if let Some(tools) = &self.plan.managed_environment {
            scheduler = scheduler.with_managed_environment(tools.clone());
        }
        if !dry_run && let Some(pane_size_rx) = pane_size_rx {
            spawn_pty_resize_listener(self.services.processes.clone(), pane_size_rx);
        }

        debug!("running visitor");

        let errors = scheduler
            .schedule(self.plan.engine.clone(), &self.plan.run_telemetry)
            .await?;

        debug!("visitor completed, calculating exit code");

        let exit_code = errors
            .iter()
            .filter_map(|err| err.exit_code())
            .max()
            .unwrap_or(if errors.is_empty() { 0 } else { 1 });

        // Task-scoped so sinks can attribute the failure to its task — e.g.
        // the single-task stream filter drops errors from other tasks.
        for err in &errors {
            turborepo_log::error(
                turborepo_log::Source::task(err.task_id()),
                err.cause().to_string(),
            )
            .emit();
        }

        self.cleanup_proxy(proxy_shutdown).await;

        // When a proxy is present, the signal handler only stops processes on OS
        // signal. For normal completion without user interruption, we need an
        // explicit stop here.
        //
        // In watch mode, persistent tasks run as fire-and-forget background
        // processes that outlive the visit() call. The watch coordinator
        // manages their lifecycle via RunStopper, so we must not kill them here.
        if !is_watch {
            self.services.processes.stop().await;
        }

        let report = scheduler
            .finish(
                exit_code,
                &self.plan.filtered_pkgs,
                global_hash_summary,
                &self.plan.engine,
                &self.plan.env_at_execution_start,
                self.plan.opts.scope_opts.pkg_inference_root.as_deref(),
            )
            .await?;
        if let Ok(mut slot) = self.report.lock() {
            *slot = report;
        }

        debug!("visitor.finish() completed, run cleanup done");

        Ok(exit_code)
    }

    #[instrument(skip_all)]
    pub async fn run(&self, ui_sender: Option<TuiSender>, is_watch: bool) -> Result<i32, Error> {
        let mut proxy_shutdown = self.start_proxy_if_needed(!is_watch).await?;
        if !is_watch {
            let proxy_interrupt = proxy_shutdown
                .as_mut()
                .and_then(microfrontends_proxy::ProxyShutdown::take_interrupt);
            self.setup_shutdown_handler(proxy_interrupt);
        }

        self.execute_scheduler(ui_sender, is_watch, proxy_shutdown)
            .await
    }
}

/// Forward the terminal UI's pane size to a run's task processes.
///
/// The size the UI has already published is applied before this returns. A
/// rerun reuses the UI without starting it again, so its tasks must not start
/// at the whole terminal's size while the spawned task waits to be scheduled.
/// Later changes are forwarded as they arrive.
fn spawn_pty_resize_listener(
    processes: ProcessManager,
    mut pane_size_rx: tokio::sync::watch::Receiver<Option<tui::event::PaneSize>>,
) -> tokio::task::JoinHandle<()> {
    if let Some(size) = *pane_size_rx.borrow_and_update() {
        processes.set_pty_size(size.rows, size.cols);
    }
    tokio::spawn(async move {
        loop {
            tokio::select! {
                biased;
                () = processes.wait_closed() => {
                    break;
                }
                changed = pane_size_rx.changed() => {
                    if changed.is_err() {
                        break;
                    }
                    if let Some(size) = *pane_size_rx.borrow_and_update() {
                        processes.set_pty_size(size.rows, size.cols);
                    }
                }
            }
        }
    })
}

fn query_task_id(task_id: &turborepo_task_id::TaskId) -> turborepo_query_api::QueryTaskId {
    turborepo_query_api::QueryTaskId::new(task_id.package(), task_id.task())
}

fn engine_task_id(
    task_id: &turborepo_query_api::QueryTaskId,
) -> turborepo_task_id::TaskId<'static> {
    turborepo_task_id::TaskId::from_static(task_id.package.clone(), task_id.task.clone())
}

fn query_task_nodes<'a>(
    nodes: impl IntoIterator<Item = &'a turborepo_task_graph::TaskNode>,
) -> Vec<turborepo_query_api::QueryTaskId> {
    nodes
        .into_iter()
        .filter_map(|node| match node {
            turborepo_task_graph::TaskNode::Root => None,
            turborepo_task_graph::TaskNode::Task(task_id) => Some(query_task_id(task_id)),
        })
        .collect()
}

fn query_boundary_diagnostic(
    diagnostic: turborepo_boundaries::BoundariesDiagnostic,
) -> turborepo_query_api::BoundaryDiagnostic {
    let message = diagnostic.to_string();
    match diagnostic {
        turborepo_boundaries::BoundariesDiagnostic::NotTypeOnlyImport {
            import,
            span,
            text: _,
            path,
            ..
        } => turborepo_query_api::BoundaryDiagnostic {
            message,
            path: Some(path.to_string()),
            start: Some(span.offset()),
            end: Some(span.offset() + span.len()),
            import: Some(import),
            reason: None,
        },
        turborepo_boundaries::BoundariesDiagnostic::PackageNotFound {
            name,
            span,
            text: _,
            path,
            ..
        } => turborepo_query_api::BoundaryDiagnostic {
            message,
            path: Some(path.to_string()),
            start: Some(span.offset()),
            end: Some(span.offset() + span.len()),
            import: Some(name.to_string()),
            reason: None,
        },
        turborepo_boundaries::BoundariesDiagnostic::ImportLeavesPackage {
            import,
            span,
            text: _,
            path,
            ..
        } => turborepo_query_api::BoundaryDiagnostic {
            message,
            path: Some(path.to_string()),
            start: Some(span.offset()),
            end: Some(span.offset() + span.len()),
            import: Some(import),
            reason: None,
        },
        turborepo_boundaries::BoundariesDiagnostic::ParseError(_, _) => {
            turborepo_query_api::BoundaryDiagnostic {
                message,
                start: None,
                end: None,
                import: None,
                path: None,
                reason: None,
            }
        }
        turborepo_boundaries::BoundariesDiagnostic::NoTagInAllowlist {
            source_package_name: _,
            help: _,
            secondary: _,
            package_name,
            span,
            text,
        } => turborepo_query_api::BoundaryDiagnostic {
            message,
            path: Some(text.name().to_string()),
            start: span.map(|span| span.offset()),
            end: span.map(|span| span.offset() + span.len()),
            import: Some(package_name.to_string()),
            reason: None,
        },
        turborepo_boundaries::BoundariesDiagnostic::DeniedTag {
            source_package_name: _,
            secondary: _,
            package_name,
            tag,
            span,
            text,
        } => turborepo_query_api::BoundaryDiagnostic {
            message,
            path: Some(text.name().to_string()),
            start: span.map(|span| span.offset()),
            end: span.map(|span| span.offset() + span.len()),
            import: Some(package_name.to_string()),
            reason: Some(tag),
        },
        turborepo_boundaries::BoundariesDiagnostic::InvalidPath { path } => {
            turborepo_query_api::BoundaryDiagnostic {
                message,
                path: Some(path),
                start: None,
                end: None,
                import: None,
                reason: None,
            }
        }
        turborepo_boundaries::BoundariesDiagnostic::TagSharesPackageName {
            tag, tag_span, ..
        } => turborepo_query_api::BoundaryDiagnostic {
            message,
            path: None,
            start: tag_span.map(|span| span.offset()),
            end: tag_span.map(|span| span.offset() + span.len()),
            import: None,
            reason: Some(tag),
        },
        turborepo_boundaries::BoundariesDiagnostic::PackageBoundariesHasTags { span, text: _ } => {
            turborepo_query_api::BoundaryDiagnostic {
                message,
                path: None,
                start: span.map(|span| span.offset()),
                end: span.map(|span| span.offset() + span.len()),
                import: None,
                reason: None,
            }
        }
        turborepo_boundaries::BoundariesDiagnostic::CircularDependency { .. }
        | turborepo_boundaries::BoundariesDiagnostic::AmbientMatchingLimit { .. } => {
            turborepo_query_api::BoundaryDiagnostic {
                message,
                path: None,
                start: None,
                end: None,
                import: None,
                reason: None,
            }
        }
    }
}

impl turborepo_query_api::QueryRun for TaskPlan {
    fn workspace(&self) -> &Workspace {
        &self.workspace
    }

    fn package_tags(&self, package: &PackageName) -> Vec<String> {
        self.turbo_json_loader()
            .load(package)
            .ok()
            .flatten()
            .and_then(|config| config.tags.as_ref())
            .map(|tags| {
                tags.iter()
                    // Package tags retain JSON escapes from the config parser.
                    // Decode once at the query access boundary.
                    .filter_map(|tag| {
                        turborepo_unescape::UnescapedString::from_escaped(tag.as_inner().clone())
                            .ok()
                            .map(String::from)
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    fn task_ids(&self) -> Vec<turborepo_query_api::QueryTaskId> {
        self.engine.task_ids().map(query_task_id).collect()
    }

    fn task_ids_for_package(&self, package: &str) -> Vec<turborepo_query_api::QueryTaskId> {
        self.engine
            .task_ids_for_packages(&HashSet::from([PackageName::from(package)]))
            .iter()
            .map(query_task_id)
            .collect()
    }

    fn task_definition(
        &self,
        task_id: &turborepo_query_api::QueryTaskId,
    ) -> Option<&turborepo_types::TaskDefinition> {
        self.engine.task_definition(&engine_task_id(task_id))
    }

    fn task_dependencies(
        &self,
        task_id: &turborepo_query_api::QueryTaskId,
    ) -> Vec<turborepo_query_api::QueryTaskId> {
        query_task_nodes(
            self.engine
                .dependencies(&engine_task_id(task_id))
                .into_iter()
                .flatten(),
        )
    }

    fn task_dependents(
        &self,
        task_id: &turborepo_query_api::QueryTaskId,
    ) -> Vec<turborepo_query_api::QueryTaskId> {
        query_task_nodes(
            self.engine
                .dependents(&engine_task_id(task_id))
                .into_iter()
                .flatten(),
        )
    }

    fn transitive_task_dependencies(
        &self,
        task_id: &turborepo_query_api::QueryTaskId,
    ) -> Vec<turborepo_query_api::QueryTaskId> {
        query_task_nodes(
            self.engine
                .transitive_dependencies(&engine_task_id(task_id)),
        )
    }

    fn transitive_task_dependents(
        &self,
        task_id: &turborepo_query_api::QueryTaskId,
    ) -> Vec<turborepo_query_api::QueryTaskId> {
        query_task_nodes(self.engine.transitive_dependents(&engine_task_id(task_id)))
    }

    fn collect_task_dependencies(
        &self,
        task_ids: &HashSet<turborepo_query_api::QueryTaskId>,
    ) -> HashSet<turborepo_query_api::QueryTaskId> {
        let task_ids = task_ids.iter().map(engine_task_id).collect();
        self.engine
            .collect_task_dependencies(&task_ids)
            .iter()
            .map(query_task_id)
            .collect()
    }

    fn collect_task_dependents(
        &self,
        task_ids: &HashSet<turborepo_query_api::QueryTaskId>,
    ) -> HashSet<turborepo_query_api::QueryTaskId> {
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
    ) -> Result<
        std::collections::HashMap<
            turborepo_repository::package_graph::PackageName,
            turborepo_repository::change_mapper::PackageInclusionReason,
        >,
        turborepo_query_api::AffectedPackagesError,
    > {
        let selection =
            Selection::from_scope_opts(&self.opts.scope_opts, self.filter_selectors.clone())
                .with_affected_range(Some((base, head)));
        plan::calculate_filtered_packages(
            self.repo_root(),
            &self.opts,
            &selection,
            self.pkg_dep_graph(),
            self.scm(),
            self.root_turbo_json(),
            &self.repo_files,
        )
        .map(|(packages, _, _)| packages)
        .map_err(|error| match error {
            plan::SelectionError::Resolution(error) => {
                turborepo_query_api::AffectedPackagesError::Selection(error)
            }
            plan::SelectionError::PackageInDisabledEcosystem { name, help } => {
                turborepo_query_api::AffectedPackagesError::PackageInDisabledEcosystem {
                    name,
                    help,
                }
            }
        })
    }

    fn changed_files(
        &self,
        base: Option<&str>,
        head: Option<&str>,
    ) -> Result<turborepo_types::TaskInputChanges, turborepo_query_api::AffectedPackagesError> {
        match plan::changed_files_for_affected_range(self.scm(), self.repo_root(), base, head)
            .map_err(|e| turborepo_query_api::AffectedPackagesError::Scm(Box::new(e)))?
        {
            Ok(files) => Ok(files),
            Err(_invalid_range) => {
                // If git range is invalid, return empty set — the affected packages
                // computation will handle reporting all-packages-changed separately.
                Ok(turborepo_types::TaskInputChanges::default())
            }
        }
    }

    fn match_tasks_against_changed_files(
        &self,
        changed_files: &turborepo_types::TaskInputChanges,
    ) -> Result<
        std::collections::HashMap<turborepo_query_api::QueryTaskId, String>,
        turborepo_query_api::AffectedPackagesError,
    > {
        turborepo_task_graph::match_tasks_against_changed_files(
            &self.engine,
            self.pkg_dep_graph(),
            changed_files,
        )
        .map(|matched| {
            matched
                .into_iter()
                .map(|(task_id, file)| (query_task_id(&task_id), file))
                .collect()
        })
        .map_err(|error| turborepo_query_api::AffectedPackagesError::Affectedness(Box::new(error)))
    }

    fn task_hashes(&self) -> turborepo_query_api::TaskHashesFuture<'_> {
        Box::pin(async move {
            let inputs = self.hash_inputs().await?;
            Ok(inputs.task_hashes(self)?)
        })
    }

    fn check_boundaries(&self, show_progress: bool) -> turborepo_query_api::BoundariesFuture<'_> {
        let turbo_json_provider =
            crate::boundaries::RunTurboJsonProvider::new(self.turbo_json_loader());
        let root_boundaries_config = self
            .root_turbo_json()
            .boundaries
            .as_ref()
            .map(|spanned| spanned.as_inner());
        let ctx = turborepo_boundaries::BoundariesContext {
            repo_root: self.repo_root(),
            pkg_dep_graph: self.pkg_dep_graph(),
            turbo_json_provider: &turbo_json_provider,
            root_boundaries_config,
            filtered_pkgs: self.filtered_pkgs(),
        };
        let result = turborepo_boundaries::BoundariesChecker::check_boundaries(&ctx, show_progress)
            .map(|result| {
                result
                    .diagnostics
                    .into_iter()
                    .map(query_boundary_diagnostic)
                    .collect()
            })
            .map_err(|error| turborepo_query_api::Error::Boundaries(Box::new(error)));
        Box::pin(std::future::ready(result))
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::{BTreeMap, HashMap},
        time::Duration,
    };

    use turbopath::RelativeUnixPathBuf;
    use turborepo_env::EnvironmentVariableMap;
    use turborepo_process::Command;
    use turborepo_task_hash::{GlobalConfig, GlobalFileHashInputs, GlobalInputs};
    use turborepo_types::EnvMode;

    use super::{
        ProcessManager, RemoteCacheStatus, RemoteCacheUnavailableReason,
        remote_cache_status_message, spawn_pty_resize_listener, summarize_global_hash, tui,
    };
    use crate::opts::RemoteCacheDisabledReason;

    fn global_inputs(
        root_engines: &BTreeMap<String, String>,
        global_file_hash_map: HashMap<RelativeUnixPathBuf, String>,
        root_dependencies: (Option<String>, Option<String>),
        pass_through_env: Option<&[String]>,
    ) -> GlobalInputs {
        GlobalInputs::collect(
            GlobalFileHashInputs {
                global_file_hash_map,
                global_hashable_env_vars: Default::default(),
            },
            root_dependencies.0,
            root_dependencies.1,
            "cache-key".to_string(),
            GlobalConfig {
                root_engines,
                env: &[],
                pass_through_env,
                env_mode: EnvMode::Strict,
                framework_inference: false,
                global_configuration: false,
            },
        )
    }

    #[test]
    fn summary_records_the_global_hash_inputs() {
        let env_at_execution_start = EnvironmentVariableMap::default();
        let root_engines = BTreeMap::from([("node".to_string(), ">=18".to_string())]);
        let inputs = global_inputs(
            &root_engines,
            HashMap::from([(
                RelativeUnixPathBuf::new(".gitignore").unwrap(),
                "file-hash".to_string(),
            )]),
            (
                Some("internal-deps".to_string()),
                Some("external-deps".to_string()),
            ),
            None,
        );
        let summary = summarize_global_hash(&inputs, &env_at_execution_start).unwrap();

        assert_eq!(summary.root_key, "cache-key");
        assert_eq!(
            summary.files,
            BTreeMap::from([(
                RelativeUnixPathBuf::new(".gitignore").unwrap(),
                "file-hash".to_string()
            )])
        );
        assert_eq!(summary.hash_of_external_dependencies, "external-deps");
        assert_eq!(summary.hash_of_internal_dependencies, "internal-deps");
        assert_eq!(summary.engines, Some(BTreeMap::from([("node", ">=18")])));
        assert!(summary.environment_variables.pass_through.is_none());
    }

    #[test]
    fn summary_resolves_pass_through_variables() {
        let env_at_execution_start = EnvironmentVariableMap::from(HashMap::from([(
            "NEXT_PUBLIC_URL".to_string(),
            "https://example.com".to_string(),
        )]));
        let pass_through_env = [String::from("NEXT_PUBLIC_*")];
        let inputs = global_inputs(
            &BTreeMap::new(),
            HashMap::default(),
            (None, None),
            Some(&pass_through_env),
        );
        let summary = summarize_global_hash(&inputs, &env_at_execution_start).unwrap();

        assert_eq!(
            summary.environment_variables.specified.pass_through_env,
            Some(pass_through_env.as_slice())
        );
        let pass_through = summary
            .environment_variables
            .pass_through
            .expect("pass-through variables are resolved");
        assert_eq!(pass_through.len(), 1);
        assert!(
            pass_through[0].starts_with("NEXT_PUBLIC_URL="),
            "{pass_through:?}"
        );
    }

    #[test]
    fn remote_cache_status_messages_match_prelude_contract() {
        assert_eq!(
            remote_cache_status_message(RemoteCacheStatus::Enabled, "https://cache.example.com"),
            ("Remote caching enabled".to_string(), false)
        );
        assert_eq!(
            remote_cache_status_message(
                RemoteCacheStatus::EnabledReadOnly,
                "https://cache.example.com"
            ),
            ("Remote caching enabled (read-only)".to_string(), false)
        );
        assert_eq!(
            remote_cache_status_message(
                RemoteCacheStatus::Disabled(RemoteCacheDisabledReason::InConfig),
                "https://cache.example.com",
            ),
            (
                "Remote caching disabled (in configuration)".to_string(),
                false
            )
        );
        assert_eq!(
            remote_cache_status_message(
                RemoteCacheStatus::Disabled(RemoteCacheDisabledReason::RequestedWithoutCredentials),
                "https://cache.example.com",
            ),
            (
                "Remote caching disabled (remote cache requested — set TURBO_TOKEN and \
                 TURBO_TEAM, or run \"turbo login\" and \"turbo link\")"
                    .to_string(),
                false,
            )
        );
        assert_eq!(
            remote_cache_status_message(
                RemoteCacheStatus::Disabled(RemoteCacheDisabledReason::VercelDpopLogin),
                "https://cache.example.com",
            ),
            (
                "Remote caching disabled (Vercel CLI is using a device-bound DPoP login — run \
                 \"turbo login\" to create a Turborepo session)"
                    .to_string(),
                false,
            )
        );
        assert_eq!(
            remote_cache_status_message(
                RemoteCacheStatus::Disabled(
                    RemoteCacheDisabledReason::RequestedWithVercelDpopLogin
                ),
                "https://cache.example.com",
            ),
            (
                "Remote caching disabled (remote cache requested — Vercel CLI is using a \
                 device-bound DPoP login; run \"turbo login\" and \"turbo link\", or set \
                 TURBO_TOKEN and TURBO_TEAM)"
                    .to_string(),
                false,
            )
        );
        assert_eq!(
            remote_cache_status_message(
                RemoteCacheStatus::Unavailable(RemoteCacheUnavailableReason::CouldNotConnect),
                "https://cache.example.com",
            ),
            (
                "Remote caching unavailable (Could not connect to \"https://cache.example.com\")"
                    .to_string(),
                true,
            )
        );
    }

    #[test]
    fn remote_cache_status_messages_redact_api_url_credentials() {
        for (reason, phrase) in [
            (
                RemoteCacheUnavailableReason::CouldNotConnect,
                "Could not connect to",
            ),
            (
                RemoteCacheUnavailableReason::UnexpectedServerError,
                "Unexpected server error at",
            ),
        ] {
            let (message, is_warning) = remote_cache_status_message(
                RemoteCacheStatus::Unavailable(reason),
                "https://cache-user:cache-password@cache.example.com:8443/team-secret/artifacts?token=query-secret#fragment-secret",
            );
            assert_eq!(
                message,
                format!("Remote caching unavailable ({phrase} \"https://cache.example.com:8443\")")
            );
            assert!(is_warning);
            for secret in [
                "cache-user",
                "cache-password",
                "team-secret",
                "query-secret",
                "fragment-secret",
            ] {
                assert!(!message.contains(secret), "{message}");
            }
        }
    }

    #[test]
    fn remote_cache_status_messages_keep_only_the_endpoint_origin() {
        let message = |api_url| {
            remote_cache_status_message(
                RemoteCacheStatus::Unavailable(RemoteCacheUnavailableReason::CouldNotConnect),
                api_url,
            )
            .0
        };

        assert_eq!(
            message("https://token@cache.example.com/v8/artifacts?token=secret"),
            "Remote caching unavailable (Could not connect to \"https://cache.example.com\")"
        );
        assert_eq!(
            message("not-a-url token=secret"),
            "Remote caching unavailable (Could not connect to \"<configured remote cache>\")"
        );
    }

    /// A rerun reuses the terminal UI without starting it again, so the size
    /// the UI already published has to reach the run's process manager before a
    /// task's process starts. This runtime is current-thread, so the spawned
    /// listener cannot run before the child below reads the size.
    #[cfg(unix)]
    #[tokio::test]
    async fn pty_resize_listener_applies_the_pane_size_before_a_task_starts() {
        let processes = ProcessManager::new(true, false);
        let (pane_size_tx, pane_size_rx) = tokio::sync::watch::channel(None);
        pane_size_tx
            .send(Some(tui::event::PaneSize {
                rows: 28,
                cols: 100,
            }))
            .unwrap();
        let _listener = spawn_pty_resize_listener(processes.clone(), pane_size_rx);

        let mut stty = Command::new("sh");
        stty.args(["-c", "stty size"]);
        let mut child = processes
            .spawn(
                stty,
                Duration::from_secs(5),
                turborepo_task_id::TaskId::new("pkg", "build").into_owned(),
            )
            .expect("process manager is open")
            .expect("sh spawns");
        let mut output = Vec::new();
        tokio::time::timeout(
            Duration::from_secs(10),
            child.wait_with_piped_outputs(&mut output),
        )
        .await
        .expect("sh exits")
        .expect("output reads");
        processes.stop().await;

        let rendered = String::from_utf8_lossy(&output);
        assert_eq!(
            rendered.trim_matches(|c: char| c.is_whitespace() || c.is_control()),
            "28 100",
            "task process did not start at the terminal UI pane size"
        );
    }

    #[tokio::test]
    async fn pty_resize_listener_stops_when_process_manager_closes() {
        let processes = ProcessManager::new(false, false);
        let (tx, rx) =
            tokio::sync::watch::channel(Some(tui::event::PaneSize { rows: 24, cols: 80 }));

        let listener = spawn_pty_resize_listener(processes.clone(), rx);
        tx.send(Some(tui::event::PaneSize {
            rows: 36,
            cols: 120,
        }))
        .unwrap();

        processes.stop().await;

        tokio::time::timeout(Duration::from_secs(2), listener)
            .await
            .expect("resize listener should stop when ProcessManager closes")
            .expect("resize listener should not panic");
        drop(tx);
    }

    #[tokio::test]
    async fn pty_resize_listener_stops_when_tui_channel_closes() {
        let processes = ProcessManager::new(false, false);
        let (tx, rx) = tokio::sync::watch::channel(None);

        let listener = spawn_pty_resize_listener(processes, rx);
        drop(tx);

        tokio::time::timeout(Duration::from_secs(2), listener)
            .await
            .expect("resize listener should stop when pane size sender drops")
            .expect("resize listener should not panic");
    }
}
