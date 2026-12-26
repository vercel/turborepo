mod command;
mod exec;
mod recursive_invocation;

use std::{
    borrow::Cow,
    collections::{BTreeMap, HashMap, HashSet},
    error::Error as StdError,
    fmt,
    sync::Arc,
};

use convert_case::{Case, Casing};
use exec::ExecContextFactory;
use futures::{StreamExt, stream::FuturesUnordered};
use globwalk::{MatchPath, Matcher, PatternSet};
use itertools::Itertools;
use miette::{Diagnostic, NamedSource, SourceSpan};
pub use recursive_invocation::command_invokes_turbo;
use tokio::{sync::mpsc, task::JoinError};
use tracing::{Instrument, Span, debug};
use turbopath::{AnchoredSystemPath, AnchoredSystemPathBuf};
use turborepo_env::{EnvironmentVariableMap, platform::PlatformEnv};
use turborepo_log::{
    RunErrorScope, RunEvent, RunEventSender, TrackedErrors,
    grouping::{GroupingLayer, GroupingMode},
};
use turborepo_microfrontends_config::MicrofrontendsConfigs;
use turborepo_process::ProcessManager;
use turborepo_repository::package_graph::{PackageName, PackageTaskContext, ROOT_PKG_NAME};
use turborepo_run_cache::{RunCache, TaskCacheContext};
use turborepo_run_context::Workspace;
use turborepo_run_summary::{
    self as summary, GlobalHashSummary, RunReport, RunTracker, SummaryConfig, SummaryState,
    TaskState, TaskTracker,
};
use turborepo_scm::OidHash;
use turborepo_spanned::TURBO_SITE;
use turborepo_task_graph::{ExecuteError, ExecutionOptions, Message, TaskError};
use turborepo_task_hash::{
    ComputedHashes, DependencyOutputHashes, Error as TaskHashError, GlobalHashes, HashConfig,
    HashPlan, PackageInputsHashes, PrecomputedTask, TaskHashTracker, TaskHasher,
};
use turborepo_task_id::TaskId;
use turborepo_telemetry::events::generic::GenericEventBuilder;
use turborepo_types::{
    EnvMode, HashTrackerCacheHitMetadata, HashTrackerDetailedMap, HashTrackerInfo,
    ResolvedLogOrder, ResolvedLogPrefix, StopExecution,
};

use crate::{
    ExecConfig, ExecOutcome, InternalError as TaskInternalError, SuccessOutcome, TaskAccessProvider,
    TaskGraph, TaskOutcome,
};

type TaskJoinHandle = tokio::task::JoinHandle<Result<TaskOutcome, TaskInternalError>>;

// This holds the whole world
pub struct Visitor<'a, A> {
    dry: bool,
    global_env_mode: EnvMode,
    grouping_layer: Arc<GroupingLayer>,
    manager: ProcessManager,
    repo: &'a Workspace,
    exec: ExecConfig<'a>,
    summary: SummaryConfig,
    run_cache: Arc<RunCache>,
    run_tracker: RunTracker,
    task_access: &'a A,
    hash_plan: HashPlan<'a>,
    is_watch: bool,
    outcomes: Vec<TaskOutcome>,
    internal_attempts: usize,
    micro_frontends_configs: Option<&'a MicrofrontendsConfigs>,
    managed_environment: Option<Arc<dyn crate::ManagedEnvironment>>,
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
    CommandProvider(#[from] crate::CommandProviderError),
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

impl<'a, A: TaskAccessProvider> Visitor<'a, A> {
    pub fn with_managed_environment(mut self, tools: Arc<dyn crate::ManagedEnvironment>) -> Self {
        self.managed_environment = Some(tools);
        self
    }

    // Disabling this lint until we stop adding state to the visitor.
    // Once we have the full picture we will go about grouping these pieces of data
    // together
    #[expect(clippy::too_many_arguments)]
    pub async fn new(
        repo: &'a Workspace,
        run_cache: Arc<RunCache>,
        run_tracker: RunTracker,
        run_events: RunEventSender,
        task_access: &'a A,
        exec: ExecConfig<'a>,
        summary: SummaryConfig,
        hash_config: HashConfig,
        package_inputs_hashes: PackageInputsHashes,
        env_at_execution_start: &'a EnvironmentVariableMap,
        global_hashes: &'a GlobalHashes,
        manager: ProcessManager,
        global_env: EnvironmentVariableMap,
        global_env_patterns: &'a [String],
        is_watch: bool,
        micro_frontends_configs: Option<&'a MicrofrontendsConfigs>,
        external_deps_hashes: Option<HashMap<String, String>>,
    ) -> Result<Self, Error> {
        let (task_hasher, grouping_layer) = {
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

            let grouping_mode = match exec.log_order {
                ResolvedLogOrder::Stream => GroupingMode::Passthrough,
                ResolvedLogOrder::Grouped => GroupingMode::Grouped,
            };
            let grouping_layer = GroupingLayer::new(run_events.logger(), grouping_mode);

            (task_hasher, grouping_layer)
        };
        let run_tracker = run_tracker.with_run_events(&run_events);

        Ok(Self {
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
            is_watch,
            outcomes: Vec::new(),
            internal_attempts: 0,
            managed_environment: None,
            micro_frontends_configs,
        })
    }

    fn dependency_output_hashes(
        &self,
        engine: &TaskGraph,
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

            // The producer has already run, so hash its outputs from disk rather than
            // consulting the run-start repo index.
            let output_hashes = if dependency_outputs.globs.is_empty() {
                turborepo_task_hash::file_hashes_for_inputs(
                    &self.repo.scm,
                    &self.repo.repo_root,
                    producer_directory,
                    &declared_output_globs,
                    false,
                )?
            } else {
                let requested_hashes = turborepo_task_hash::file_hashes_for_inputs(
                    &self.repo.scm,
                    &self.repo.repo_root,
                    producer_directory,
                    &dependency_outputs.globs,
                    false,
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

    fn dispatch_task(
        &self,
        message: Message<TaskId<'static>, Result<(), StopExecution>>,
        engine: &TaskGraph,
        task_hashes: &mut ComputedHashes,
        factory: &ExecContextFactory<'_, A>,
        telemetry: &GenericEventBuilder,
        tasks: &mut FuturesUnordered<TaskJoinHandle>,
    ) -> Result<(), Error> {
        let parent = Span::current();
        let span = tracing::debug_span!(parent: &parent, "queue_task", task = %message.info);
        let _enter = span.enter();
        let Message { info, callback } = message;
        let package_name = PackageName::from(info.package());

        let Some(package_context) = self.repo.pkg_dep_graph.package_task_context(&package_name)
        else {
            return Err(Error::MissingPackage {
                package_name: package_name.clone(),
                task_id: info.clone(),
            });
        };
        if let Some(error) = recursive_root_script(&info, &package_context) {
            self.grouping_layer
                .run_event_sender()
                .emit(RunEvent::Error {
                    scope: RunErrorScope::TaskDefinition {
                        task: info.to_string(),
                    },
                    error: TrackedErrors::RecursiveError,
                });
            return Err(Error::RecursiveTurbo(Box::new(error)));
        }

        let task_definition = engine
            .task_definition(&info)
            .ok_or(Error::MissingDefinition)?;

        // Move pre-computed hash and env out of the plan — each task is
        // dispatched exactly once, so taking avoids cloning the env map.
        let precomputed_task = task_hashes.take(&info).ok_or(Error::MissingDefinition)?;

        let (task_hash, execution_env) = match precomputed_task {
            PrecomputedTask::Ready(facts) => (facts.hash, facts.env),
            PrecomputedTask::Deferred => {
                if self.dry {
                    (
                        turborepo_task_hash::deferred_task_hash_message(&task_definition.inputs)
                            .to_string(),
                        EnvironmentVariableMap::default(),
                    )
                } else {
                    let dependency_output_hashes = self.dependency_output_hashes(engine, &info)?;
                    let facts = self.hash_plan.resolve(
                        task_hashes,
                        engine,
                        &info,
                        telemetry,
                        dependency_output_hashes,
                    )?;
                    (facts.hash, facts.env)
                }
            }
        };

        debug!("task {} hash is {}", info, task_hash);

        let task_cache = {
            let _span = tracing::info_span!("task_cache_new").entered();
            self.run_cache.task_cache(TaskCacheContext {
                task_definition,
                package_context: &package_context,
                task_id: info.clone(),
                hash: &task_hash,
            })?
        };

        // Drop to avoid holding the span across an await

        drop(_enter);

        // here is where we do the logic split
        match self.dry {
            true => {
                let dry_run_exec_context = factory.dry_run_exec_context(info.clone(), task_cache);
                let run_events = self.grouping_layer.run_event_sender();
                tasks.push(tokio::spawn(async move {
                    Ok(dry_run_exec_context.execute_dry_run(&run_events).await)
                }));
            }
            false => {
                let takes_input = task_definition.interactive || task_definition.persistent;

                let exec_context = {
                    let _span = tracing::info_span!("exec_context_new").entered();
                    factory.exec_context(
                        info.clone(),
                        task_hash,
                        task_cache,
                        execution_env,
                        takes_input,
                        self.task_access.clone(),
                    )?
                };
                let Some(mut exec_context) = exec_context else {
                    return Ok(());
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
                        let _outcome = exec_context
                            .execute(parent_span.id(), bg_tracker, task_handle, bg_callback)
                            .await;
                        manager.stop_tasks(&with_tasks).await;
                    });
                } else {
                    let tracker = self.run_tracker.track_task(info.into_owned());
                    tasks.push(tokio::spawn(async move {
                        let outcome = exec_context
                            .execute(parent_span.id(), tracker, task_handle, callback)
                            .await;
                        manager.stop_tasks(&with_tasks).await;
                        outcome
                    }));
                }
            }
        }
        Ok(())
    }

    #[tracing::instrument(skip_all)]
    pub async fn visit(
        &mut self,
        engine: Arc<TaskGraph>,
        telemetry: &GenericEventBuilder,
    ) -> Result<Vec<TaskError>, Error> {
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

        let factory = ExecContextFactory::new(self, self.manager.clone(), &engine)?;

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
                            let PrecomputedTask::Ready(facts) = task_hashes.get(task_id)? else {
                                return None;
                            };
                            let caches = engine.task_definition(task_id)?.cache;
                            (caches && factory.has_command(task_id)).then(|| facts.hash.clone())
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
            if let Err(err) = self.dispatch_task(
                message,
                &engine,
                &mut task_hashes,
                &factory,
                telemetry,
                &mut tasks,
            ) {
                dispatch_error = Some(err);
                break;
            }
        }

        drop(factory);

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

        // Always drain spawned tasks so every TaskTracker is consumed and
        // every outcome reaches the caller.
        let mut internal_errors = Vec::new();
        while let Some(result) = tasks.next().await {
            match result {
                Ok(Ok(outcome)) => self.outcomes.push(outcome),
                Ok(Err(e)) => {
                    self.internal_attempts += 1;
                    internal_errors.push(InternalVisitorError::Task(e));
                }
                Err(e) => {
                    self.internal_attempts += 1;
                    internal_errors.push(InternalVisitorError::TaskJoin(e));
                }
            }
        }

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

        let mut task_errors = Vec::new();
        for outcome in &mut self.outcomes {
            task_errors.append(&mut outcome.errors);
        }
        Ok(task_errors)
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
        engine: &TaskGraph,
        env_at_execution_start: &EnvironmentVariableMap,
        pkg_inference_root: Option<&AnchoredSystemPath>,
    ) -> Result<Option<RunReport>, Error> {
        let Self {
            repo,
            summary,
            global_env_mode,
            hash_plan,
            is_watch,
            outcomes,
            internal_attempts,
            run_tracker,
            ..
        } = self;
        let ui = repo.color_config;

        // output any warnings that we collected while running tasks
        let warnings: Vec<_> = outcomes
            .iter()
            .flat_map(|outcome| outcome.warnings.iter().cloned())
            .collect();
        if !warnings.is_empty() {
            turborepo_log::warn(
                turborepo_log::Source::turbo(turborepo_log::Subsystem::Run),
                "finished with warnings",
            )
            .emit();

            PlatformEnv::output_header(global_env_mode == EnvMode::Strict, ui);

            for warning in &warnings {
                PlatformEnv::output_for_task(
                    warning.missing_platform_env().to_owned(),
                    warning.task_id(),
                    ui,
                )
            }
        }

        let summary_state = summary_state_from_outcomes(&outcomes, internal_attempts);
        let summary_hashes = SummaryHashes::new(hash_plan.hasher().task_hash_tracker(), &outcomes);
        run_tracker
            .with_summary_state(summary_state)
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
                &summary_hashes,
                env_at_execution_start,
                &repo.scm,
                is_watch,
                Some(hash_plan.hasher().external_deps_hash_cache()),
            )
            .await
            .map_err(Error::from)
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
    }
}


fn summary_state_from_outcomes(outcomes: &[TaskOutcome], internal_attempts: usize) -> SummaryState {
    let mut state = SummaryState {
        attempted: internal_attempts,
        ..Default::default()
    };
    for outcome in outcomes {
        match &outcome.result {
            ExecOutcome::DryRun => {
                state.tasks.push(TaskState {
                    task_id: outcome.task_id.clone(),
                    execution: None,
                });
            }
            ExecOutcome::Success(success) => {
                state.attempted += 1;
                match success {
                    SuccessOutcome::CacheHit => state.cached += 1,
                    SuccessOutcome::Run | SuccessOutcome::RunOutputError => state.success += 1,
                }
                state.tasks.push(TaskState {
                    task_id: outcome.task_id.clone(),
                    execution: outcome.execution.clone(),
                });
            }
            ExecOutcome::Task { .. } => {
                state.attempted += 1;
                state.failed += 1;
                state.tasks.push(TaskState {
                    task_id: outcome.task_id.clone(),
                    execution: outcome.execution.clone(),
                });
            }
            ExecOutcome::Shutdown | ExecOutcome::Restarted => {
                state.attempted += 1;
            }
        }
    }
    state
}

/// The hash facts a run summary reads: hashes and hashing inputs come from
/// the run's [`HashPlan`], while cache facts come from the finished tasks'
/// outcomes instead of writes during execution.
struct SummaryHashes<'a> {
    hashes: TaskHashTracker,
    outcomes: HashMap<TaskId<'static>, &'a TaskOutcome>,
}

impl<'a> SummaryHashes<'a> {
    fn new(hashes: TaskHashTracker, outcomes: &'a [TaskOutcome]) -> Self {
        Self {
            hashes,
            outcomes: outcomes
                .iter()
                .map(|outcome| (outcome.task_id.clone(), outcome))
                .collect(),
        }
    }
}

impl HashTrackerInfo for SummaryHashes<'_> {
    fn hash(&self, task_id: &TaskId) -> Option<Arc<str>> {
        HashTrackerInfo::hash(&self.hashes, task_id)
    }

    fn env_vars(&self, task_id: &TaskId) -> Option<HashTrackerDetailedMap> {
        HashTrackerInfo::env_vars(&self.hashes, task_id)
    }

    fn cache_status(&self, task_id: &TaskId) -> Option<HashTrackerCacheHitMetadata> {
        let hit = self.outcomes.get(task_id)?.cache.hit.clone()?;
        let (local, remote) = match hit.source {
            turborepo_cache::CacheSource::Local => (true, false),
            turborepo_cache::CacheSource::Remote => (false, true),
        };
        Some(HashTrackerCacheHitMetadata {
            local,
            remote,
            time_saved: hit.time_saved,
            sha: hit.sha,
            dirty_hash: hit.dirty_hash,
        })
    }

    fn expanded_outputs(&self, task_id: &TaskId) -> Option<Vec<AnchoredSystemPathBuf>> {
        self.outcomes
            .get(task_id)?
            .cache
            .expanded_outputs
            .clone()
    }

    fn framework(&self, task_id: &TaskId) -> Option<String> {
        HashTrackerInfo::framework(&self.hashes, task_id)
    }

    fn expanded_inputs(
        &self,
        task_id: &TaskId,
    ) -> Option<Vec<(turbopath::RelativeUnixPathBuf, String)>> {
        HashTrackerInfo::expanded_inputs(&self.hashes, task_id)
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
            .filter(|(path, _)| declared_outputs.matches(path))
            .cloned()
            .collect(),
    ))
}

struct CompiledOutputGlobs {
    matcher: Option<Matcher>,
}

impl CompiledOutputGlobs {
    fn new(globs: &[String]) -> Self {
        let mut inclusions = Vec::new();
        let mut exclusions = Vec::new();

        for glob in globs {
            if let Some(exclusion) = glob.strip_prefix('!') {
                exclusions.push(exclusion.to_owned());
            } else {
                inclusions.push(glob.to_owned());
            }
        }

        let matcher = output_matcher(&inclusions, &exclusions)
            .or_else(|_| {
                let inclusions = valid_output_patterns(inclusions, false);
                let exclusions = valid_output_patterns(exclusions, true);
                output_matcher(&inclusions, &exclusions)
            })
            .ok();
        Self { matcher }
    }

    fn matches(&self, path: &(impl MatchPath + ?Sized)) -> bool {
        self.matcher
            .as_ref()
            .is_some_and(|matcher| matcher.is_match(path))
    }
}

/// Output globs are matched against package-relative paths, which may climb
/// with `..` to a parent directory. Compile them with
/// [`PatternSet::exact_matcher`] so those paths keep their declared scope
/// instead of being normalized as base-relative walker patterns, and add the
/// directory tree variant for literal inclusions the way the walker does.
fn output_matcher(
    inclusions: &[String],
    exclusions: &[String],
) -> Result<Matcher, globwalk::WalkError> {
    let patterns = PatternSet::new(inclusions, exclusions);
    let mut expanded = Vec::with_capacity(patterns.inclusions().len() * 2);
    for inclusion in patterns.inclusions() {
        expanded.push(inclusion.clone());
        if let Some(tree) = globwalk::directory_inclusion_tree(inclusion) {
            expanded.push(tree);
        }
    }
    PatternSet::new(&expanded, patterns.exclusions()).exact_matcher()
}

fn valid_output_patterns(patterns: Vec<String>, exclusion: bool) -> Vec<String> {
    patterns
        .into_iter()
        .filter(|pattern| {
            let valid = if exclusion {
                PatternSet::new(&[] as &[&str], &[pattern.as_str()]).exact_matcher()
            } else {
                PatternSet::new(&[pattern.as_str()], &[] as &[&str]).exact_matcher()
            };
            valid.is_ok()
        })
        .collect()
}

#[cfg(test)]
mod recursive_script_tests {
    use std::collections::{BTreeMap, HashMap};

    use turbopath::AbsoluteSystemPathBuf;
    use turborepo_repository::{
        package_graph::{PackageGraph, PackageName, ROOT_PKG_NAME},
        package_json::PackageJson,
        package_manager::JsPackageManager,
    };
    use turborepo_spanned::Spanned;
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
            .with_package_manager(JsPackageManager::npm())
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
    fn parent_relative_outputs_keep_their_declared_scope() {
        let globs = CompiledOutputGlobs::new(&[
            "../shared/**".to_owned(),
            "!../shared/cache/**".to_owned(),
        ]);
        assert!(globs.matches("../shared/file.js"));
        assert!(!globs.matches("../shared/cache/item.js"));
        assert!(!globs.matches("../other/file.js"));

        let literal = CompiledOutputGlobs::new(&["../shared".to_owned()]);
        assert!(literal.matches("../shared/file.js"));
        assert!(!literal.matches("../other/file.js"));
    }

    #[test]
    fn literal_file_output_is_unaffected() {
        let globs = CompiledOutputGlobs::new(&["dist/only.txt".to_owned()]);
        assert!(globs.matches("dist/only.txt"));
        assert!(!globs.matches("dist/other.txt"));
    }

    #[test]
    fn repeated_globstars_follow_the_shared_output_policy() {
        let globs =
            CompiledOutputGlobs::new(&["dist/**/**".to_owned(), "!dist/cache/**/**".to_owned()]);
        assert!(globs.matches("dist/generated.txt"));
        assert!(globs.matches("dist/cache-other/generated.txt"));
        assert!(!globs.matches("dist/cache/tmp.txt"));
        assert!(!globs.matches("other/generated.txt"));
    }

    #[test]
    fn invalid_patterns_are_skipped_without_dropping_valid_ones() {
        let globs = CompiledOutputGlobs::new(&["src/{".to_owned(), "dist/**".to_owned()]);
        assert!(globs.matches("dist/generated.txt"));
        assert!(!globs.matches("src/index.ts"));
    }
}

#[cfg(test)]
mod visitor_tests {
    use std::{
        collections::{BTreeMap, HashMap},
        sync::Arc,
    };

    use chrono::Local;
    use turbopath::AbsoluteSystemPathBuf;
    use turborepo_cache::{AsyncCache, CacheActions, CacheConfig, CacheOpts};
    use turborepo_env::EnvironmentVariableMap;
    use turborepo_log::{Logger, RunEventSender};
    use turborepo_process::ProcessManager;
    use turborepo_repository::{
        package_graph::{PackageGraph, PackageName},
        package_json::PackageJson,
    };
    use turborepo_run_cache::RunCache;
    use turborepo_run_context::Workspace;
    use turborepo_run_summary::{RunTracker, SummaryConfig};
    use turborepo_scm::{FileHashMode, LazyGitState, SCM};
    use turborepo_style::ColorConfig;
    use turborepo_task_graph::{Building, TaskGraph as RawTaskGraph, TaskNode};
    use turborepo_task_hash::{
        GlobalConfig, GlobalFileHashInputs, GlobalInputs, HashConfig, PackageInputsHashes,
        compute_external_deps_hashes,
    };
    use turborepo_task_id::TaskId;
    use turborepo_telemetry::events::generic::GenericEventBuilder;
    use turborepo_turbo_json::{TurboJson, TurboJsonLoader};
    use turborepo_types::{
        ContinueMode, EnvMode, ResolvedLogOrder, ResolvedLogPrefix, RunCacheOpts,
        TaskCommandOverride, TaskDefinition, UIMode,
    };

    use super::Visitor;
    use crate::{ExecConfig, TaskAccessProvider, TaskGraph};

    #[derive(Clone)]
    struct NoTaskAccess;

    impl TaskAccessProvider for NoTaskAccess {
        fn is_enabled(&self) -> bool {
            false
        }

        fn get_env_var(&self, _task_hash: &str) -> (String, AbsoluteSystemPathBuf) {
            (String::new(), AbsoluteSystemPathBuf::default())
        }

        fn can_cache(&self, _task_hash: &str, _task_id: &str) -> Option<bool> {
            None
        }

        async fn save(&self) {}
    }

    #[cfg(windows)]
    fn fake_command(marker: &AbsoluteSystemPathBuf, label: &str) -> TaskCommandOverride {
        let script = marker.parent().unwrap().join_component("record-marker.bat");
        TaskCommandOverride::Argv(vec![
            "cmd.exe".to_string(),
            "/C".to_string(),
            script.as_str().to_owned(),
            marker.as_str().to_owned(),
            label.to_owned(),
        ])
    }

    #[cfg(not(windows))]
    fn fake_command(marker: &AbsoluteSystemPathBuf, label: &str) -> TaskCommandOverride {
        TaskCommandOverride::Argv(vec![
            "sh".to_string(),
            "-c".to_string(),
            format!("printf '%s\\n' '{label}' >> '{}'", marker.as_str()),
        ])
    }

    async fn fake_workspace(repo_root: &AbsoluteSystemPathBuf) -> PackageGraph {
        repo_root
            .join_component("package.json")
            .create_with_contents(
                r#"{"name":"root","private":true,"packageManager":"npm@10.0.0","workspaces":["packages/*"]}"#,
            )
            .unwrap();
        for name in ["base", "lib", "app"] {
            let package_json = repo_root.join_components(&["packages", name, "package.json"]);
            package_json.ensure_dir().unwrap();
            package_json
                .create_with_contents(format!(r#"{{"name":"{name}"}}"#))
                .unwrap();
        }
        let root_package = PackageJson::load(&repo_root.join_component("package.json")).unwrap();
        PackageGraph::builder(repo_root, root_package)
            .build()
            .await
            .unwrap()
    }

    fn fake_task_graph(marker: &AbsoluteSystemPathBuf) -> TaskGraph {
        let mut graph = RawTaskGraph::<Building, TaskDefinition>::new();
        let base = TaskId::new("base", "build").into_owned();
        let lib = TaskId::new("lib", "build").into_owned();
        let app = TaskId::new("app", "build").into_owned();
        for (task_id, label) in [
            (base.clone(), "base#build"),
            (lib.clone(), "lib#build"),
            (app.clone(), "app#build"),
        ] {
            graph.get_index(&task_id);
            graph.add_definition(
                task_id,
                TaskDefinition {
                    command: Some(fake_command(marker, label)),
                    ..Default::default()
                },
            );
        }
        let base_index = graph.get_index(&base);
        let lib_index = graph.get_index(&lib);
        let app_index = graph.get_index(&app);
        graph.task_graph_mut().add_edge(app_index, lib_index, ());
        graph.task_graph_mut().add_edge(lib_index, base_index, ());
        graph.connect_to_root(&base);
        graph.seal()
    }

    #[tokio::test]
    async fn visitor_runs_three_tasks_with_a_fake_command() {
        let tmp = tempfile::tempdir().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(tmp.path())
            .unwrap()
            .to_realpath()
            .unwrap();
        let marker = repo_root.join_component("marker.log");
        #[cfg(windows)]
        repo_root
            .join_component("record-marker.bat")
            .create_with_contents("@echo %~2>>\"%~1\"\r\n")
            .unwrap();
        let package_graph = fake_workspace(&repo_root).await;
        let engine = Arc::new(fake_task_graph(&marker));

        let definitions = engine
            .task_ids()
            .map(|task_id| {
                (
                    task_id.clone(),
                    engine.task_definition(task_id).unwrap().clone(),
                )
            })
            .collect::<HashMap<_, _>>();
        let task_nodes = definitions
            .keys()
            .cloned()
            .map(TaskNode::Task)
            .collect::<Vec<_>>();
        let scm = SCM::Manual(FileHashMode::ContentOnly);
        let package_inputs_hashes = PackageInputsHashes::calculate_file_hashes(
            &scm,
            task_nodes.iter(),
            &package_graph,
            &definitions,
            &repo_root,
            false,
        )
        .unwrap();
        let external_deps_hashes = compute_external_deps_hashes(&package_graph).unwrap();

        let cache_opts = CacheOpts {
            cache_dir: repo_root.as_path().join(".turbo/cache"),
            cache: CacheConfig {
                local: CacheActions::enabled(),
                remote: CacheActions::disabled(),
            },
            workers: 1,
            remote_cache_opts: None,
            cache_max_age: None,
            cache_max_size: None,
        };
        let async_cache = AsyncCache::new(&cache_opts, &repo_root, None, None, None).unwrap();
        let git_state = LazyGitState::new();
        git_state.resolve(None);
        let run_cache = Arc::new(RunCache::new(
            async_cache,
            &repo_root,
            RunCacheOpts::default(),
            &cache_opts,
            None,
            ColorConfig::new(false),
            false,
            git_state,
            RunEventSender::new(Arc::new(Logger::new(vec![]))),
        ));

        let workspace = Workspace {
            repo_root: repo_root.clone(),
            color_config: ColorConfig::new(false),
            version: "test",
            scm: scm.clone(),
            pkg_dep_graph: Arc::new(package_graph),
            turbo_json_loader: TurboJsonLoader::noop(HashMap::from([(
                PackageName::Root,
                TurboJson::default(),
            )])),
            root_turbo_json: TurboJson::default(),
        };

        let env_at_execution_start = EnvironmentVariableMap::default();
        let root_engines = BTreeMap::new();
        let global_inputs = GlobalInputs::collect(
            GlobalFileHashInputs {
                global_file_hash_map: HashMap::new(),
                global_hashable_env_vars: Default::default(),
            },
            None,
            None,
            "visitor-test-global-key".to_string(),
            GlobalConfig {
                root_engines: &root_engines,
                env: &[],
                pass_through_env: None,
                env_mode: EnvMode::Strict,
                framework_inference: false,
                global_configuration: false,
            },
        );
        let global_hashes = global_inputs.calculate_global_hashes();
        let task_env = global_inputs.task_env(&env_at_execution_start).unwrap();
        let global_env_patterns: [String; 0] = [];
        let no_args: [String; 0] = [];

        let task_access = NoTaskAccess;
        let run_tracker = RunTracker::new(
            Local::now(),
            "turbo run build".to_string(),
            "test",
            None,
            None,
        );
        let exec = ExecConfig {
            pass_through_args: &no_args,
            tasks: &no_args,
            concurrency: 2,
            env_mode: EnvMode::Strict,
            continue_on_error: ContinueMode::Never,
            log_order: ResolvedLogOrder::Stream,
            log_prefix: ResolvedLogPrefix::None,
            single_package: false,
            is_github_actions: false,
            ui_mode: UIMode::Stream,
        };
        let run_events = RunEventSender::new(Arc::new(Logger::new(vec![])));
        let mut visitor = Visitor::new(
            &workspace,
            run_cache,
            run_tracker,
            run_events,
            &task_access,
            exec,
            SummaryConfig::default(),
            HashConfig {
                framework_inference: false,
                single_package: false,
                env_mode: EnvMode::Strict,
                pass_through_args: Vec::new(),
            },
            package_inputs_hashes,
            &env_at_execution_start,
            &global_hashes,
            ProcessManager::new(false, false),
            task_env,
            &global_env_patterns,
            false,
            None,
            Some(external_deps_hashes),
        )
        .await
        .unwrap();

        let telemetry = GenericEventBuilder::new(turborepo_telemetry::Telemetry::default());
        let errors = visitor.visit(engine.clone(), &telemetry).await.unwrap();
        assert!(errors.is_empty(), "unexpected task errors: {errors:?}");
        assert_eq!(
            std::fs::read_to_string(marker.as_std_path())
                .unwrap()
                .replace("\r\n", "\n"),
            "base#build\nlib#build\napp#build\n"
        );
        let tracker = visitor.hash_plan.hasher().task_hash_tracker();
        for task_id in [
            TaskId::new("base", "build"),
            TaskId::new("lib", "build"),
            TaskId::new("app", "build"),
        ] {
            assert!(
                tracker.hash(&task_id).is_some(),
                "missing hash for {task_id}"
            );
        }
    }
}
