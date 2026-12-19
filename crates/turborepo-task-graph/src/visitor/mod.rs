mod command;
mod exec;

use std::{
    borrow::Cow,
    collections::{BTreeMap, HashMap, HashSet},
    error::Error as StdError,
    fmt,
    sync::{Arc, Mutex},
};

use convert_case::{Case, Casing};
use exec::ExecContextFactory;
use futures::{StreamExt, stream::FuturesUnordered};
use itertools::Itertools;
use miette::{Diagnostic, NamedSource, SourceSpan};
use tokio::{sync::mpsc, task::JoinError};
use tracing::{Instrument, Span, debug};
use turbopath::{AnchoredSystemPath, AnchoredSystemPathBuf};
use turborepo_engine::{ExecuteError, ExecutionOptions, Message, TaskError, TaskWarning};
use turborepo_env::{EnvironmentVariableMap, platform::PlatformEnv};
use turborepo_errors::TURBO_SITE;
use turborepo_log::grouping::{GroupingLayer, GroupingMode};
use turborepo_microfrontends_config::MicrofrontendsConfigs;
use turborepo_process::ProcessManager;
use turborepo_repository::package_graph::{PackageName, PackageTaskContext, ROOT_PKG_NAME};
use turborepo_run_cache::{RunCache, TaskCacheContext};
use turborepo_run_context::RepoContext;
use turborepo_run_summary::{
    self as summary, GlobalHashSummary, RunTracker, SummaryConfig, TaskTracker,
};
use turborepo_scm::{OidHash, RepoGitIndex};
use turborepo_task_access::TaskAccess;
use turborepo_task_executor::{
    InternalError as TaskInternalError, TaskOutput, command_invokes_turbo,
};
use turborepo_task_hash::{
    DependencyOutputHashes, Error as TaskHashError, GlobalHashes, HashConfig, HashPlan,
    PackageInputsHashes, PrecomputedTask, TaskHasher,
};
use turborepo_task_id::TaskId;
use turborepo_telemetry::events::{
    EventBuilder, TrackedErrors, generic::GenericEventBuilder, task::PackageTaskEventBuilder,
};
use turborepo_types::{EnvMode, ResolvedLogOrder, ResolvedLogPrefix};
use turborepo_ui::{ColorSelector, sender::UISender};
use wax::Program;

use crate::{Engine, ExecConfig};

// This holds the whole world
pub struct Visitor<'a> {
    color_cache: ColorSelector,
    dry: bool,
    global_env_mode: EnvMode,
    grouping_layer: Arc<GroupingLayer>,
    manager: ProcessManager,
    repo: &'a RepoContext,
    exec: ExecConfig<'a>,
    summary: SummaryConfig,
    run_cache: Arc<RunCache>,
    run_tracker: RunTracker,
    task_access: &'a TaskAccess,
    hash_plan: HashPlan<'a>,
    _repo_index: Option<&'a RepoGitIndex>,
    is_watch: bool,
    ui_sender: Option<UISender>,
    warnings: Arc<Mutex<Vec<TaskWarning>>>,
    micro_frontends_configs: Option<&'a MicrofrontendsConfigs>,
    managed_environment: Option<Arc<dyn turborepo_task_executor::ManagedEnvironment>>,
}

#[derive(Debug, thiserror::Error, Diagnostic)]
#[error(
    "Your `package.json` script looks like it invokes a Root Task ({task_name}), creating a loop \
     of `turbo` invocations. You likely have misconfigured your scripts and tasks or your package \
     manager's Workspace structure."
)]
#[diagnostic(
    code(recursive_turbo_invocations),
    url(
            "{}/messages/{}",
            TURBO_SITE,
            self.code().map_or_else(
                || "recursive-turbo-invocations".to_string(),
                |code| code.to_string().to_case(Case::Kebab),
            )
    )
)]
pub struct RecursiveTurboError {
    pub task_name: String,
    pub command: String,
    #[label("This script calls `turbo`, which calls the script, which calls `turbo`...")]
    pub span: Option<SourceSpan>,
    #[source_code]
    pub text: NamedSource<String>,
}

/// Classify the authoritative graph task before dispatch can spawn its script.
/// Keeping this decision independent of the process runner lets the recursion
/// contract be tested without risking an unbounded child-process loop.
fn recursive_root_script(
    info: &TaskId<'_>,
    package_context: &PackageTaskContext<'_>,
) -> Option<RecursiveTurboError> {
    if info.package() != ROOT_PKG_NAME {
        return None;
    }
    let task = package_context.native_tasks().get(info.task())?;
    let command = task
        .display()
        .or_else(|| task.script().map(|script| script.as_inner().as_str()))?;
    if !command_invokes_turbo(command) {
        return None;
    }
    let (span, text) = task
        .script()
        .map(|script| script.span_and_text("package.json"))
        .unwrap_or((None, NamedSource::new("", String::new())));
    Some(RecursiveTurboError {
        task_name: info.to_string(),
        command: command.to_string(),
        span,
        text,
    })
}

#[derive(Debug, thiserror::Error, Diagnostic)]
pub enum Error {
    #[error("managed setup validation failed: {0}")]
    ManagedTools(String),
    #[error("Cannot find package {package_name} for task {task_id}.")]
    MissingPackage {
        package_name: PackageName,
        task_id: TaskId<'static>,
    },
    #[error(transparent)]
    #[diagnostic(transparent)]
    RecursiveTurbo(Box<RecursiveTurboError>),
    #[error("Could not find definition for task")]
    MissingDefinition,
    #[error("Error while executing engine: {0}")]
    Engine(#[from] ExecuteError),
    #[error(transparent)]
    TaskHash(#[from] TaskHashError),
    #[error(transparent)]
    RunCache(#[from] turborepo_run_cache::Error),
    #[error(transparent)]
    RunSummary(#[from] summary::Error),
    #[error("Internal errors encountered: {0}")]
    InternalErrors(InternalErrors),
    #[error("Unable to find package manager binary: {0}")]
    Which(#[from] which::Error),
    #[error(transparent)]
    CommandProvider(#[from] turborepo_task_executor::CommandProviderError),
}

#[derive(Debug)]
pub struct InternalErrors(Vec<InternalVisitorError>);

impl InternalErrors {
    fn new(errors: Vec<InternalVisitorError>) -> Self {
        Self(errors)
    }
}

impl From<String> for InternalErrors {
    fn from(message: String) -> Self {
        Self(vec![InternalVisitorError::Message(message)])
    }
}

impl From<&str> for InternalErrors {
    fn from(message: &str) -> Self {
        Self::from(message.to_string())
    }
}

impl fmt::Display for InternalErrors {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0.iter().format(","))
    }
}

#[derive(Debug)]
enum InternalVisitorError {
    EngineJoin(JoinError),
    Task(TaskInternalError),
    TaskJoin(JoinError),
    Message(String),
}

impl fmt::Display for InternalVisitorError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EngineJoin(err) => write_join_error(f, "engine execution", err),
            Self::Task(err) => write!(f, "{err}"),
            Self::TaskJoin(err) => write_join_error(f, "task executor", err),
            Self::Message(message) => write!(f, "{message}"),
        }
    }
}

impl StdError for InternalVisitorError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        match self {
            Self::EngineJoin(err) | Self::TaskJoin(err) => Some(err),
            Self::Task(err) => Some(err),
            Self::Message(_) => None,
        }
    }
}

fn write_join_error(f: &mut fmt::Formatter<'_>, context: &str, err: &JoinError) -> fmt::Result {
    if err.is_panic() {
        write!(f, "{context} panicked: {err}")
    } else if err.is_cancelled() {
        write!(f, "{context} was cancelled: {err}")
    } else {
        write!(f, "{context} join failed: {err}")
    }
}

impl<'a> Visitor<'a> {
    pub fn with_managed_environment(
        mut self,
        tools: Arc<dyn turborepo_task_executor::ManagedEnvironment>,
    ) -> Self {
        self.managed_environment = Some(tools);
        self
    }

    // Disabling this lint until we stop adding state to the visitor.
    // Once we have the full picture we will go about grouping these pieces of data
    // together
    #[expect(clippy::too_many_arguments)]
    pub async fn new(
        repo: &'a RepoContext,
        run_cache: Arc<RunCache>,
        run_tracker: RunTracker,
        task_access: &'a TaskAccess,
        exec: ExecConfig<'a>,
        summary: SummaryConfig,
        hash_config: HashConfig,
        package_inputs_hashes: PackageInputsHashes,
        env_at_execution_start: &'a EnvironmentVariableMap,
        global_hashes: &'a GlobalHashes,
        manager: ProcessManager,
        repo_index: Option<&'a RepoGitIndex>,
        global_env: EnvironmentVariableMap,
        global_env_patterns: &'a [String],
        ui_sender: Option<UISender>,
        is_watch: bool,
        micro_frontends_configs: Option<&'a MicrofrontendsConfigs>,
        external_deps_hashes: Option<HashMap<String, String>>,
    ) -> Result<Self, Error> {
        let (task_hasher, color_cache, grouping_layer) = {
            let _span = tracing::info_span!("visitor_new").entered();
            let mut task_hasher = TaskHasher::new(
                package_inputs_hashes,
                hash_config,
                env_at_execution_start,
                global_hashes,
                &repo.repo_root,
                global_env,
                global_env_patterns,
            );

            // The caller may have computed the external dependency hashes
            // concurrently with other startup work; fall back to computing
            // them here if not.
            match external_deps_hashes {
                Some(cache) => task_hasher.set_external_deps_hash_cache(cache),
                None => turborepo_rayon_compat::block_in_place(|| {
                    task_hasher.precompute_external_deps_hashes(&repo.pkg_dep_graph)
                })?,
            }

            let color_cache = ColorSelector::default();

            let grouping_mode = match exec.log_order {
                ResolvedLogOrder::Stream => GroupingMode::Passthrough,
                ResolvedLogOrder::Grouped => GroupingMode::Grouped,
            };
            let logger = turborepo_log::global_logger()
                .unwrap_or_else(|| Arc::new(turborepo_log::Logger::new(vec![])));
            let grouping_layer = GroupingLayer::new(logger, grouping_mode);

            (task_hasher, color_cache, grouping_layer)
        };

        // Set up correct size for underlying pty (requires .await, so outside span)
        if let Some(app) = ui_sender.as_ref()
            && let Some(pane_size) = app
                .pane_size()
                .instrument(tracing::debug_span!("configure_pane_size"))
                .await
        {
            manager.set_pty_size(pane_size.rows, pane_size.cols);
        }

        Ok(Self {
            color_cache,
            dry: false,
            global_env_mode: exec.env_mode,
            grouping_layer,
            manager,
            repo,
            exec,
            summary,
            run_cache,
            run_tracker,
            task_access,
            hash_plan: HashPlan::new(task_hasher, &repo.pkg_dep_graph, &repo.scm, exec.env_mode),
            _repo_index: repo_index,
            ui_sender,
            is_watch,
            warnings: Default::default(),
            managed_environment: None,
            micro_frontends_configs,
        })
    }

    fn dependency_output_hashes(
        &self,
        engine: &Engine,
        task_id: &TaskId<'static>,
    ) -> Result<DependencyOutputHashes, Error> {
        let Some(task_definition) = engine.task_definition(task_id) else {
            return Err(Error::MissingDefinition);
        };
        let Some(dependency_outputs) = task_definition.inputs.dependency_outputs.as_ref() else {
            return Ok(DependencyOutputHashes {
                hashes: None,
                producers: HashSet::new(),
            });
        };

        let selected_tasks =
            engine.dependency_output_producers(task_id, dependency_outputs.from.as_deref());
        let selected_task_set = selected_tasks.iter().cloned().collect::<HashSet<_>>();

        let mut combined = BTreeMap::new();
        let mut selected_any = false;
        for producer_task_id in selected_tasks {
            selected_any = true;
            let producer_package = PackageName::from(producer_task_id.package());
            let Some(producer_context) = self
                .repo
                .pkg_dep_graph
                .package_task_context(&producer_package)
            else {
                return Err(Error::MissingPackage {
                    package_name: producer_package,
                    task_id: producer_task_id,
                });
            };
            let producer_directory = producer_context.directory();
            let Some(producer_definition) = engine.task_definition(&producer_task_id) else {
                return Err(Error::MissingDefinition);
            };

            let declared_output_globs = producer_definition
                .outputs
                .inclusions
                .iter()
                .cloned()
                .chain(
                    producer_definition
                        .outputs
                        .exclusions
                        .iter()
                        .map(|glob| format!("!{glob}")),
                )
                .collect::<Vec<_>>();

            let output_hashes = if dependency_outputs.globs.is_empty() {
                turborepo_task_hash::file_hashes_for_inputs(
                    &self.repo.scm,
                    &self.repo.repo_root,
                    producer_directory,
                    &declared_output_globs,
                    false,
                    // The producer has already run, so the repo index captured at startup may
                    // contain stale hashes for outputs it changed.
                    None,
                )?
            } else {
                let requested_hashes = turborepo_task_hash::file_hashes_for_inputs(
                    &self.repo.scm,
                    &self.repo.repo_root,
                    producer_directory,
                    &dependency_outputs.globs,
                    false,
                    // The producer has already run, so the repo index captured at startup may
                    // contain stale hashes for outputs it changed.
                    None,
                )?;
                filter_hashes_to_declared_outputs(&requested_hashes, &declared_output_globs)
            };

            for (path, hash) in output_hashes.0.iter() {
                let full_output_path = self
                    .repo
                    .repo_root
                    .resolve(producer_directory)
                    .join_unix_path(path);
                let repo_relative_path = AnchoredSystemPathBuf::relative_path_between(
                    &self.repo.repo_root,
                    &full_output_path,
                )
                .to_unix();
                combined.insert(repo_relative_path, *hash);
            }
        }

        if selected_any {
            Ok(DependencyOutputHashes {
                hashes: Some(Arc::new(turborepo_hash::FileHashes::<OidHash>(
                    combined.into_iter().collect(),
                ))),
                producers: selected_task_set,
            })
        } else {
            Ok(DependencyOutputHashes {
                hashes: None,
                producers: selected_task_set,
            })
        }
    }

    #[tracing::instrument(skip_all)]
    pub async fn visit(
        &self,
        engine: Arc<Engine>,
        telemetry: &GenericEventBuilder,
    ) -> Result<Vec<TaskError>, Error> {
        for task in engine.tasks().sorted() {
            self.color_cache.color_for_key(&task.to_string());
        }

        // Pre-compute all task hashes and execution envs in parallel using
        // rayon. Tasks are grouped into topological waves so that each
        // task's dependency hashes are available before it is hashed.
        // This replaces the per-task serial hashing that was inside the
        // dispatch loop.
        let mut task_hashes = turborepo_rayon_compat::block_in_place(|| {
            let _span = tracing::info_span!("precompute_task_hashes").entered();
            self.hash_plan.compute(&engine, telemetry, self.dry)
        })?;

        let concurrency = self.exec.concurrency as usize;
        let (node_sender, mut node_stream) = mpsc::channel(concurrency);

        let engine_handle = {
            let engine = engine.clone();
            tokio::spawn(engine.execute(ExecutionOptions::new(false, concurrency), node_sender))
        };
        let mut tasks = FuturesUnordered::new();
        let errors = Arc::new(Mutex::new(Vec::new()));
        let span = Span::current();

        let factory = ExecContextFactory::new(self, errors.clone(), self.manager.clone(), &engine)?;

        // Every hash that isn't deferred is known now, so start downloading
        // remote artifacts instead of waiting for each task's dependencies to
        // finish. Only tasks that will try a cache restore when dispatched are
        // included: caching enabled and a command to run.
        if !self.dry {
            self.run_cache.prefetch_remote(
                || {
                    task_hashes
                        .order()
                        .iter()
                        .filter_map(|task_id| {
                            let PrecomputedTask::Ready(hashed) = task_hashes.get(task_id)? else {
                                return None;
                            };
                            let caches = engine.task_definition(task_id)?.cache;
                            (caches && factory.has_command(task_id))
                                .then(|| hashed.task_hash.clone())
                        })
                        .collect()
                },
                concurrency,
            );
        }

        // Errors from the dispatch loop are captured here rather than returned
        // immediately. This ensures we always drain the FuturesUnordered below,
        // so that every spawned task's TaskTracker is consumed before the
        // ExecutionTracker is dropped. Without this, orphaned TaskTrackers can
        // panic with SendError during shutdown.
        let mut dispatch_error: Option<Error> = None;

        loop {
            let message = node_stream
                .recv()
                .instrument(tracing::info_span!("visit_recv_wait"))
                .await;
            let Some(message) = message else {
                break;
            };
            let span = tracing::debug_span!(parent: &span, "queue_task", task = %message.info);
            let _enter = span.enter();
            let Message { info, callback } = message;
            let package_name = PackageName::from(info.package());

            let Some(package_context) = self.repo.pkg_dep_graph.package_task_context(&package_name)
            else {
                dispatch_error = Some(Error::MissingPackage {
                    package_name: package_name.clone(),
                    task_id: info.clone(),
                });
                break;
            };
            if let Some(error) = recursive_root_script(&info, &package_context) {
                let package_task_event = PackageTaskEventBuilder::new(info.package(), info.task())
                    .with_parent(telemetry);
                package_task_event.track_error(TrackedErrors::RecursiveError);
                dispatch_error = Some(Error::RecursiveTurbo(Box::new(error)));
                break;
            }

            let Some(task_definition) = engine.task_definition(&info) else {
                dispatch_error = Some(Error::MissingDefinition);
                break;
            };

            // Move pre-computed hash and env out of the plan — each task is
            // dispatched exactly once, so taking avoids cloning the env map.
            let Some(precomputed_task) = task_hashes.take(&info) else {
                dispatch_error = Some(Error::MissingDefinition);
                break;
            };

            let (task_hash, execution_env) = match precomputed_task {
                PrecomputedTask::Ready(hashed) => (hashed.task_hash, hashed.execution_env),
                PrecomputedTask::Deferred => {
                    if self.dry {
                        (
                            turborepo_task_hash::deferred_task_hash_message(
                                &task_definition.inputs,
                            )
                            .to_string(),
                            EnvironmentVariableMap::default(),
                        )
                    } else {
                        let dependency_output_hashes =
                            match self.dependency_output_hashes(&engine, &info) {
                                Ok(hashes) => hashes,
                                Err(err) => {
                                    dispatch_error = Some(err);
                                    break;
                                }
                            };
                        match self.hash_plan.resolve(
                            &mut task_hashes,
                            &engine,
                            &info,
                            telemetry,
                            dependency_output_hashes,
                        ) {
                            Ok(hashed) => (hashed.task_hash, hashed.execution_env),
                            Err(err) => {
                                dispatch_error = Some(Error::TaskHash(err));
                                break;
                            }
                        }
                    }
                }
            };

            debug!("task {} hash is {}", info, task_hash);

            let task_cache = {
                let _span = tracing::info_span!("task_cache_new").entered();
                match self.run_cache.task_cache(TaskCacheContext {
                    task_definition,
                    package_context: &package_context,
                    task_id: info.clone(),
                    hash: &task_hash,
                }) {
                    Ok(task_cache) => task_cache,
                    Err(err) => {
                        dispatch_error = Some(Error::RunCache(err));
                        break;
                    }
                }
            };

            // Drop to avoid holding the span across an await

            drop(_enter);

            // here is where we do the logic split
            match self.dry {
                true => {
                    let dry_run_exec_context =
                        factory.dry_run_exec_context(info.clone(), task_cache);
                    let task_hash_tracker = self.hash_plan.hasher().task_hash_tracker();
                    let tracker_task_id = info.clone();
                    let tracker = self.run_tracker.track_task(info.into_owned());
                    tasks.push(tokio::spawn(async move {
                        dry_run_exec_context
                            .execute_dry_run(tracker)
                            .await
                            .map(|record| {
                                task_hash_tracker.record_cache(
                                    tracker_task_id,
                                    record.hit,
                                    record.expanded_outputs,
                                )
                            })
                    }));
                }
                false => {
                    let takes_input = task_definition.interactive || task_definition.persistent;

                    let task_output = if let Some(handle) = &self.ui_sender {
                        TaskOutput::tui(handle.task(info.to_string()))
                    } else {
                        TaskOutput::stream()
                    };
                    let package_task_event =
                        PackageTaskEventBuilder::new(info.package(), info.task())
                            .with_parent(telemetry);
                    let execution_telemetry = package_task_event.child();

                    let exec_context = {
                        let _span = tracing::info_span!("exec_context_new").entered();
                        match factory.exec_context(
                            info.clone(),
                            task_hash,
                            task_cache,
                            execution_env,
                            takes_input,
                            self.task_access.clone(),
                        ) {
                            Ok(ctx) => ctx,
                            Err(e) => {
                                dispatch_error = Some(e);
                                break;
                            }
                        }
                    };
                    let Some(mut exec_context) = exec_context else {
                        continue;
                    };

                    let task_id_str = info.to_string();
                    let task_prefix = self.prefix(&info);
                    // The display label always includes the task name for
                    // CI group markers, even when log_prefix is None.
                    let display_label = if self.exec.single_package {
                        info.task().to_string()
                    } else {
                        format!("{}:{}", info.package(), info.task())
                    };
                    let task_handle = self
                        .grouping_layer
                        .task_with_label(&task_id_str, display_label);
                    self.grouping_layer
                        .logger()
                        .register_task(&task_id_str, &task_prefix);
                    let parent_span = Span::current();
                    let with_tasks = task_definition
                        .with
                        .iter()
                        .flatten()
                        .map(|task| {
                            task.task_id()
                                .unwrap_or_else(|| TaskId::new(info.package(), task.task()))
                                .into_owned()
                        })
                        .collect::<Vec<_>>();
                    let manager = self.manager.clone();
                    let task_hash_tracker = self.hash_plan.hasher().task_hash_tracker();
                    let tracker_task_id = info.clone();

                    if self.is_watch && task_definition.persistent {
                        // In watch mode, persistent tasks are "fire-and-forget":
                        // signal success to the engine immediately so dependent
                        // tasks can proceed, then run the executor in a detached
                        // background task. The child process stays tracked by
                        // the ProcessManager for later stop_tasks() calls.
                        let _ = callback.send(Ok(()));
                        // Use a no-op tracker for the detached task. The real
                        // tracker (from run_tracker.track_task) must NOT be
                        // passed to the spawn — its sender clone would keep
                        // ExecutionTracker::finish() blocked forever since
                        // the persistent process never exits. This caused
                        // Run::run() to never return, preventing the watch
                        // loop from processing file-change events.
                        let bg_tracker = TaskTracker::noop(info.into_owned());
                        let (bg_callback, _) = tokio::sync::oneshot::channel();
                        tokio::spawn(async move {
                            let result = exec_context
                                .execute(
                                    parent_span.id(),
                                    bg_tracker,
                                    task_output,
                                    task_handle,
                                    bg_callback,
                                    &execution_telemetry,
                                )
                                .await;
                            manager.stop_tasks(&with_tasks).await;
                            result.map(|record| {
                                task_hash_tracker.record_cache(
                                    tracker_task_id,
                                    record.hit,
                                    record.expanded_outputs,
                                )
                            })
                        });
                    } else {
                        let tracker = self.run_tracker.track_task(info.into_owned());
                        tasks.push(tokio::spawn(async move {
                            let result = exec_context
                                .execute(
                                    parent_span.id(),
                                    tracker,
                                    task_output,
                                    task_handle,
                                    callback,
                                    &execution_telemetry,
                                )
                                .await;
                            manager.stop_tasks(&with_tasks).await;
                            result.map(|record| {
                                task_hash_tracker.record_cache(
                                    tracker_task_id,
                                    record.hit,
                                    record.expanded_outputs,
                                )
                            })
                        }));
                    }
                }
            }
        }

        // Close the receiver so the engine can finish if we broke out early.
        // Without this, the engine would block trying to send the next task.
        drop(node_stream);

        // Always wait for the engine, even after a dispatch error. If we broke
        // early the engine will see the closed channel and return
        // Err(ExecuteError::Visitor), which is expected — not a real error.
        let engine_result = engine_handle.await.map_err(|err| {
            Error::InternalErrors(InternalErrors::new(vec![InternalVisitorError::EngineJoin(
                err,
            )]))
        })?;

        // Always drain spawned tasks so every TaskTracker is consumed before
        // the ExecutionTracker is dropped.
        let mut internal_errors = Vec::new();
        while let Some(result) = tasks.next().await {
            match result {
                Ok(Ok(())) => {}
                Ok(Err(e)) => internal_errors.push(InternalVisitorError::Task(e)),
                Err(e) => internal_errors.push(InternalVisitorError::TaskJoin(e)),
            }
        }
        drop(factory);

        // Don't send Event::Stop here. The caller (commands/run.rs) sends Stop
        // after run.run() returns, which is after visitor.finish() has emitted
        // the run summary through the logger. Stopping the TUI here would kill
        // the event loop before the summary events reach app.log_events.

        // Propagate the dispatch error first — the engine error is an expected
        // consequence of us closing the channel early, not a root cause.
        if let Some(err) = dispatch_error {
            return Err(err);
        }

        engine_result?;

        if !internal_errors.is_empty() {
            return Err(Error::InternalErrors(InternalErrors::new(internal_errors)));
        }

        // Write out the traced-config.json file if we have one
        self.task_access.save().await;

        let errors = match Arc::try_unwrap(errors) {
            Ok(mutex) => mutex
                .into_inner()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
            Err(arc) => {
                // In watch mode, fire-and-forget persistent tasks may still
                // hold references. Drain the collected errors from the mutex.
                std::mem::take(&mut *arc.lock().unwrap_or_else(|poisoned| poisoned.into_inner()))
            }
        };

        Ok(errors)
    }

    /// Finishes visiting the tasks, creates the run summary, and either
    /// prints, saves, or sends it to spaces.
    #[tracing::instrument(skip(
        self,
        packages,
        global_hash_summary,
        engine,
        env_at_execution_start,
    ))]
    pub async fn finish(
        self,
        exit_code: i32,
        packages: &HashSet<PackageName>,
        global_hash_summary: GlobalHashSummary<'_>,
        engine: &Engine,
        env_at_execution_start: &EnvironmentVariableMap,
        pkg_inference_root: Option<&AnchoredSystemPath>,
    ) -> Result<(), Error> {
        let Self {
            repo,
            summary,
            global_env_mode,
            hash_plan,
            is_watch,
            ..
        } = self;
        let ui = repo.color_config;

        // output any warnings that we collected while running tasks
        if let Ok(warnings) = self.warnings.lock()
            && !warnings.is_empty()
        {
            turborepo_log::warn(
                turborepo_log::Source::turbo(turborepo_log::Subsystem::Run),
                "finished with warnings",
            )
            .emit();

            PlatformEnv::output_header(global_env_mode == EnvMode::Strict, ui);

            for warning in warnings.iter() {
                PlatformEnv::output_for_task(
                    warning.missing_platform_env().to_owned(),
                    warning.task_id(),
                    ui,
                )
            }
        }

        Ok(self
            .run_tracker
            .finish(
                exit_code,
                &repo.pkg_dep_graph,
                ui,
                &repo.repo_root,
                pkg_inference_root,
                &summary,
                packages,
                global_hash_summary,
                global_env_mode,
                engine,
                &hash_plan.hasher().task_hash_tracker(),
                env_at_execution_start,
                &repo.scm,
                is_watch,
                Some(hash_plan.hasher().external_deps_hash_cache()),
            )
            .await?)
    }

    pub(crate) fn prefix<'b>(&self, task_id: &'b TaskId) -> Cow<'b, str> {
        match self.exec.log_prefix {
            ResolvedLogPrefix::Task if self.exec.single_package => task_id.task().into(),
            ResolvedLogPrefix::Task => format!("{}:{}", task_id.package(), task_id.task()).into(),
            ResolvedLogPrefix::None => "".into(),
        }
    }

    // Task ID as displayed in error messages
    pub(crate) fn display_task_id(&self, task_id: &TaskId) -> String {
        match self.exec.single_package {
            true => task_id.task().to_string(),
            false => task_id.to_string(),
        }
    }

    pub fn dry_run(&mut self) {
        self.dry = true;
        // No need to start a UI on dry run
        self.ui_sender = None;
    }
}

fn filter_hashes_to_declared_outputs(
    requested_hashes: &turborepo_hash::FileHashes<OidHash>,
    declared_output_globs: &[String],
) -> Arc<turborepo_hash::FileHashes<OidHash>> {
    let declared_outputs = CompiledOutputGlobs::new(declared_output_globs);
    Arc::new(turborepo_hash::FileHashes::<OidHash>(
        requested_hashes
            .0
            .iter()
            .filter(|(path, _)| declared_outputs.matches(&path.to_string()))
            .cloned()
            .collect(),
    ))
}

/// same set turborepo-globwalk skips on in add_doublestar_to_dir
const GLOB_META: [char; 13] = [
    '?', '*', '$', ':', '<', '>', '(', ')', '[', ']', '{', '}', ',',
];

/// mirrors add_doublestar_to_dir in turborepo-globwalk, without the on disk
/// check, which we cannot do here because we only have the glob
fn inclusion_glob_variants(glob: &str) -> Vec<String> {
    if glob.ends_with("/**") || glob.contains(GLOB_META) {
        return vec![glob.to_owned()];
    }

    let trimmed = glob.strip_suffix('/').unwrap_or(glob);
    vec![trimmed.to_owned(), format!("{trimmed}/**")]
}

/// mirrors add_trailing_double_star in turborepo-globwalk
fn exclusion_glob_variants(glob: &str) -> Vec<String> {
    if let Some(stripped) = glob.strip_suffix('/') {
        if stripped.ends_with("**") {
            return vec![stripped.to_owned()];
        }
        return vec![format!("{glob}**")];
    }

    if glob.ends_with("/**") {
        return vec![glob.to_owned()];
    }

    vec![format!("{glob}/**"), glob.to_owned()]
}

struct CompiledOutputGlobs {
    inclusions: Vec<wax::Glob<'static>>,
    exclusions: Vec<wax::Glob<'static>>,
}

impl CompiledOutputGlobs {
    fn new(globs: &[String]) -> Self {
        let mut inclusions = Vec::new();
        let mut exclusions = Vec::new();

        for glob in globs {
            if let Some(exclusion) = glob.strip_prefix('!') {
                for variant in exclusion_glob_variants(exclusion) {
                    if let Ok(glob) = wax::Glob::new(&variant) {
                        exclusions.push(glob.into_owned());
                    }
                }
            } else {
                for variant in inclusion_glob_variants(glob) {
                    if let Ok(glob) = wax::Glob::new(&variant) {
                        inclusions.push(glob.into_owned());
                    }
                }
            }
        }

        Self {
            inclusions,
            exclusions,
        }
    }

    fn matches(&self, path: &str) -> bool {
        if self.exclusions.iter().any(|glob| glob.is_match(path)) {
            return false;
        }

        self.inclusions.iter().any(|glob| glob.is_match(path))
    }
}

#[cfg(test)]
mod recursive_script_tests {
    use std::collections::{BTreeMap, HashMap};

    use turbopath::AbsoluteSystemPathBuf;
    use turborepo_errors::Spanned;
    use turborepo_repository::{
        package_graph::{PackageGraph, PackageName, ROOT_PKG_NAME},
        package_json::PackageJson,
        package_manager::PackageManager,
    };
    use turborepo_task_id::TaskId;

    use super::recursive_root_script;

    #[tokio::test]
    async fn graph_root_script_recursion_is_rejected_before_process_dispatch() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
        let root_manifest = PackageJson {
            name: Some(Spanned::new("monorepo".into())),
            scripts: BTreeMap::from([
                ("something".into(), Spanned::new("turbo run build".into())),
                ("safe".into(), Spanned::new("echo building".into())),
                ("similar".into(), Spanned::new("turbopack build".into())),
                ("boundaries".into(), Spanned::new("turbo boundaries".into())),
                ("echo-turbo".into(), Spanned::new("echo turbo".into())),
                (
                    "wrapped".into(),
                    Spanned::new("pnpm exec turbo boundaries".into()),
                ),
                (
                    "compound".into(),
                    Spanned::new("echo ready&&turbo run build".into()),
                ),
            ]),
            ..Default::default()
        };
        let member_manifest = PackageJson {
            name: Some(Spanned::new("util".into())),
            scripts: BTreeMap::from([("something".into(), Spanned::new("turbo run build".into()))]),
            ..Default::default()
        };
        let graph = PackageGraph::builder(&root, root_manifest)
            .with_package_manager(PackageManager::Npm)
            .with_package_jsons(Some(HashMap::from([(
                root.join_components(&["packages", "util", "package.json"]),
                member_manifest,
            )])))
            .without_external_dependencies()
            .build()
            .await
            .unwrap();
        let root_context = graph.package_task_context(&PackageName::Root).unwrap();
        let error = recursive_root_script(&TaskId::new(ROOT_PKG_NAME, "something"), &root_context)
            .expect("root turbo script is recursive");
        assert_eq!(error.task_name, "//#something");
        assert_eq!(error.command, "turbo run build");
        assert!(error.to_string().contains("creating a loop"));
        assert_eq!(
            miette::Diagnostic::code(&error).unwrap().to_string(),
            "recursive_turbo_invocations"
        );
        for task in ["safe", "similar", "boundaries", "echo-turbo", "wrapped"] {
            assert!(
                recursive_root_script(&TaskId::new(ROOT_PKG_NAME, task), &root_context).is_none(),
                "{task} must not be mistaken for a recursive invocation"
            );
        }
        assert!(
            recursive_root_script(&TaskId::new(ROOT_PKG_NAME, "compound"), &root_context).is_some()
        );
        let member_context = graph
            .package_task_context(&PackageName::from("util"))
            .unwrap();
        assert!(
            recursive_root_script(&TaskId::new("util", "something"), &member_context,).is_none()
        );
    }
}

#[cfg(test)]
mod compiled_output_globs_tests {
    use super::CompiledOutputGlobs;

    #[test]
    fn bare_directory_output_matches_files_inside_it() {
        let globs = CompiledOutputGlobs::new(&["dist".to_owned()]);
        assert!(globs.matches("dist/generated.txt"));
        assert!(globs.matches("dist/nested/generated.txt"));
        assert!(globs.matches("dist"));
        assert!(!globs.matches("other/generated.txt"));
    }

    #[test]
    fn trailing_slash_directory_output_matches_files_inside_it() {
        let globs = CompiledOutputGlobs::new(&["dist/".to_owned()]);
        assert!(globs.matches("dist/generated.txt"));
    }

    #[test]
    fn doublestar_output_still_matches() {
        let globs = CompiledOutputGlobs::new(&["dist/**".to_owned()]);
        assert!(globs.matches("dist/generated.txt"));
        assert!(!globs.matches("other/generated.txt"));
    }

    #[test]
    fn bare_directory_exclusion_excludes_files_inside_it() {
        let globs = CompiledOutputGlobs::new(&["dist/**".to_owned(), "!dist/cache".to_owned()]);
        assert!(globs.matches("dist/generated.txt"));
        assert!(!globs.matches("dist/cache/tmp.txt"));
        assert!(!globs.matches("dist/cache"));
    }

    #[test]
    fn literal_file_output_is_unaffected() {
        let globs = CompiledOutputGlobs::new(&["dist/only.txt".to_owned()]);
        assert!(globs.matches("dist/only.txt"));
        assert!(!globs.matches("dist/other.txt"));
    }
}
