mod command;
mod exec;
#[cfg(test)]
mod history_tests;
mod recursive_invocation;
mod runner;
mod state;

use std::{
    borrow::Cow,
    collections::{BTreeMap, HashMap, HashSet},
    error::Error as StdError,
    fmt,
    future::Future,
    num::NonZeroUsize,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};

use convert_case::{Case, Casing};
use exec::ExecContextFactory;
use futures::{StreamExt, stream::FuturesUnordered};
use globwalk::{MatchPath, Matcher, PatternSet};
use itertools::Itertools;
use miette::{Diagnostic, NamedSource, SourceSpan};
pub use recursive_invocation::command_invokes_turbo;
use runner::StartedTask;
pub use runner::TaskRunner;
use state::{DispatchOutcome, ScheduleAction, ScheduleState, ScheduledTask, WaitFor};
use tokio::{sync::mpsc, task::JoinError};
use tracing::{Instrument, debug};
use turbopath::{AnchoredSystemPath, AnchoredSystemPathBuf};
use turborepo_env::{EnvironmentVariableMap, platform::PlatformEnv};
use turborepo_log::{
    RunEventSender,
    grouping::{GroupingLayer, GroupingMode},
};
use turborepo_microfrontends_config::MicrofrontendsConfigs;
use turborepo_process::ProcessManager;
use turborepo_repository::package_graph::{PackageName, PackageTaskContext, ROOT_PKG_NAME};
use turborepo_run_cache::RunCache;
use turborepo_run_context::Workspace;
use turborepo_run_summary::{
    self as summary, GlobalHashSummary, RunReport, RunTracker, SummaryConfig, SummaryState,
    TaskState,
};
use turborepo_scm::OidHash;
use turborepo_setup_engine::ManagedError;
use turborepo_spanned::TURBO_SITE;
use turborepo_task_graph::TaskError;
use turborepo_task_hash::{
    DependencyOutputHashes, Error as TaskHashError, GlobalHashes, HashConfig, HashPlan,
    PackageInputsHashes, PrecomputedTask, TaskHashTracker, TaskHasher,
};
use turborepo_task_id::TaskId;
use turborepo_telemetry::events::generic::GenericEventBuilder;
use turborepo_types::{
    EnvMode, HashTrackerCacheHitMetadata, HashTrackerDetailedMap, HashTrackerInfo,
    ResolvedLogOrder, ResolvedLogPrefix, StopExecution,
};

use crate::{
    ExecConfig, ExecOutcome, InternalError as TaskInternalError, SuccessOutcome, TaskGraph,
    TaskHook, TaskOutcome, TaskOutcomeResult,
};

pub(crate) type TaskJoinHandle = tokio::task::JoinHandle<Result<TaskOutcome, TaskInternalError>>;

type TaskHandleResult = Result<Result<TaskOutcome, TaskInternalError>, JoinError>;

struct TaskFuture {
    task: ScheduledTask,
    handle: TaskJoinHandle,
}

impl Future for TaskFuture {
    type Output = (ScheduledTask, TaskHandleResult);

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        Pin::new(&mut self.handle)
            .poll(cx)
            .map(|result| (self.task, result))
    }
}

type TaskSignalCallback = Box<dyn FnOnce(TaskReport) + Send>;

/// What a dispatched task told the scheduler when it released its slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TaskReport {
    /// The executor reported the task's stop result.
    Reported(Result<(), StopExecution>),
    /// The task was dropped before it reported; the schedule continues as it
    /// did for a dropped result sender.
    Unreported,
}

pub(crate) struct TaskSignal {
    on_finish: Option<TaskSignalCallback>,
}

impl TaskSignal {
    pub(crate) fn new(on_finish: impl FnOnce(TaskReport) + Send + 'static) -> Self {
        Self {
            on_finish: Some(Box::new(on_finish)),
        }
    }

    pub(crate) fn finish(&mut self, result: Result<(), StopExecution>) {
        self.report(TaskReport::Reported(result));
    }

    fn report(&mut self, report: TaskReport) {
        if let Some(on_finish) = self.on_finish.take() {
            on_finish(report);
        }
    }
}

impl Drop for TaskSignal {
    fn drop(&mut self) {
        self.report(TaskReport::Unreported);
    }
}

#[cfg(test)]
mod task_signal_tests {
    use turborepo_types::StopExecution;

    use super::{TaskReport, TaskSignal};

    #[tokio::test]
    async fn finished_signal_reports_once_and_drops_quietly() {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let mut signal = TaskSignal::new(move |report| {
            tx.send(report).ok();
        });
        signal.finish(Err(StopExecution::DependentTasks));
        drop(signal);

        assert_eq!(
            rx.await.unwrap(),
            TaskReport::Reported(Err(StopExecution::DependentTasks))
        );
    }

    #[tokio::test]
    async fn unreported_signal_reports_unreported_on_drop() {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let signal = TaskSignal::new(move |report| {
            tx.send(report).ok();
        });
        drop(signal);

        assert_eq!(rx.await.unwrap(), TaskReport::Unreported);
    }
}

pub struct Scheduler<'a> {
    global_env_mode: EnvMode,
    grouping_layer: Arc<GroupingLayer>,
    manager: ProcessManager,
    repo: &'a Workspace,
    exec: ExecConfig<'a>,
    summary: SummaryConfig,
    run_cache: Arc<RunCache>,
    run_tracker: RunTracker,
    task_hook: Arc<dyn TaskHook>,
    hash_plan: HashPlan<'a>,
    runner: TaskRunner,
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
    ManagedTools(ManagedError),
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
    #[error(
        "Error while executing engine: Task graph contains a cycle — validate_graph should have \
         rejected it before execution"
    )]
    CyclicTaskGraph,
    #[error("Error while executing engine: Concurrency must be at least 1")]
    InvalidConcurrency,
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
pub struct InternalErrors(Vec<InternalScheduleError>);

impl InternalErrors {
    fn new(errors: Vec<InternalScheduleError>) -> Self {
        Self(errors)
    }
}

impl From<String> for InternalErrors {
    fn from(message: String) -> Self {
        Self(vec![InternalScheduleError::Message(message)])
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
enum InternalScheduleError {
    Task(TaskInternalError),
    TaskJoin(JoinError),
    Message(String),
}

impl fmt::Display for InternalScheduleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Task(err) => write!(f, "{err}"),
            Self::TaskJoin(err) => write_join_error(f, "task executor", err),
            Self::Message(message) => write!(f, "{message}"),
        }
    }
}

impl StdError for InternalScheduleError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        match self {
            Self::TaskJoin(err) => Some(err),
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

impl<'a> Scheduler<'a> {
    pub fn with_managed_environment(mut self, tools: Arc<dyn crate::ManagedEnvironment>) -> Self {
        self.managed_environment = Some(tools);
        self
    }

    #[expect(clippy::too_many_arguments)]
    pub async fn new(
        repo: &'a Workspace,
        run_cache: Arc<RunCache>,
        run_tracker: RunTracker,
        run_events: RunEventSender,
        task_hook: Arc<dyn TaskHook>,
        exec: ExecConfig<'a>,
        summary: SummaryConfig,
        hash_config: HashConfig,
        package_inputs_hashes: PackageInputsHashes,
        env_at_execution_start: &'a EnvironmentVariableMap,
        global_hashes: &'a GlobalHashes,
        manager: ProcessManager,
        global_env: EnvironmentVariableMap,
        global_env_patterns: &'a [String],
        runner: TaskRunner,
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

            match external_deps_hashes {
                Some(cache) => task_hasher.set_external_deps_hash_cache(cache),
                None => turborepo_blocking::block_in_place(|| {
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
            global_env_mode: exec.env_mode,
            grouping_layer,
            manager,
            repo,
            exec,
            summary,
            run_cache,
            run_tracker,
            task_hook,
            hash_plan: HashPlan::new(task_hasher, &repo.pkg_dep_graph, &repo.scm, exec.env_mode),
            runner,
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

    #[tracing::instrument(skip_all)]
    pub async fn schedule(
        &mut self,
        engine: Arc<TaskGraph>,
        telemetry: &GenericEventBuilder,
    ) -> Result<Vec<TaskError>, Error> {
        let mut task_hashes = self
            .runner
            .compute_hashes(&self.hash_plan, &engine, telemetry)?;

        let concurrency = self.exec.concurrency as usize;
        let capacity = NonZeroUsize::new(concurrency).ok_or(Error::InvalidConcurrency)?;
        let factory = ExecContextFactory::new(self, self.manager.clone(), &engine)?;

        if !self.runner.is_dry() {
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

        let mut state = ScheduleState::new(engine.task_graph(), capacity)?;
        let (report_tx, mut report_rx) = mpsc::unbounded_channel();
        let mut tasks: FuturesUnordered<TaskFuture> = FuturesUnordered::new();

        let mut dispatch_error: Option<Error> = None;
        let mut outcomes = Vec::new();
        let mut internal_errors = Vec::new();

        loop {
            if !self.runner.is_dry() && self.manager.is_closing() {
                state.cancel();
            }

            match state.next_action() {
                ScheduleAction::Dispatch(ticket) => {
                    let task = ticket.task();
                    let task_id = ticket.task_id().clone();
                    match self.runner.start(
                        self,
                        task_id,
                        &engine,
                        &mut task_hashes,
                        &factory,
                        telemetry,
                        || {
                            let report_tx = report_tx.clone();
                            TaskSignal::new(move |report| {
                                if report_tx.send((task, report)).is_err() {
                                    debug!(
                                        "Scheduler report receiver closed before task finished \
                                         reporting"
                                    );
                                }
                            })
                        },
                    ) {
                        Ok(StartedTask::Running(handle)) => {
                            tasks.push(TaskFuture { task, handle });
                            state.on_dispatched(ticket, DispatchOutcome::Running);
                        }
                        Ok(StartedTask::DryRun(handle)) => {
                            tasks.push(TaskFuture { task, handle });
                            state.on_dispatched(ticket, DispatchOutcome::DryRun);
                        }
                        Ok(StartedTask::Completed) => {
                            state.on_dispatched(ticket, DispatchOutcome::Completed);
                        }
                        Err(err) => {
                            dispatch_error = Some(err);
                            state.on_dispatched(ticket, DispatchOutcome::Failed);
                        }
                    }
                }
                ScheduleAction::Wait(wait_for) => match wait_for {
                    WaitFor::ReportOrHandle => {
                        let progressed = async {
                            tokio::select! {
                                biased;
                                Some((task, report)) = report_rx.recv() => {
                                    state.on_report(task, report);
                                    true
                                }
                                Some((task, result)) = tasks.next() => {
                                    state.on_handle_finished(task);
                                    record_handle_result(result, &mut outcomes, &mut internal_errors);
                                    true
                                }
                                else => false,
                            }
                        }
                        .instrument(tracing::info_span!("visit_recv_wait"))
                        .await;
                        if !progressed {
                            break;
                        }
                    }
                    WaitFor::ReportOnly => {
                        let Some((task, report)) = report_rx
                            .recv()
                            .instrument(tracing::info_span!("visit_recv_wait"))
                            .await
                        else {
                            break;
                        };
                        state.on_report(task, report);
                    }
                    WaitFor::HandlesOnly => {
                        let Some((task, result)) = tasks.next().await else {
                            break;
                        };
                        state.on_handle_finished(task);
                        record_handle_result(result, &mut outcomes, &mut internal_errors);
                    }
                },
                ScheduleAction::Complete => break,
            }
        }

        drop(report_tx);
        drop(report_rx);
        drop(factory);

        self.outcomes.extend(outcomes);
        self.internal_attempts += internal_errors.len();

        if let Some(err) = dispatch_error {
            return Err(err);
        }

        if !internal_errors.is_empty() {
            return Err(Error::InternalErrors(InternalErrors::new(internal_errors)));
        }

        self.task_hook.save().await;

        let mut task_errors = Vec::new();
        for outcome in &mut self.outcomes {
            task_errors.append(&mut outcome.errors);
        }
        Ok(task_errors)
    }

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
            runner,
            outcomes,
            internal_attempts,
            run_tracker,
            ..
        } = self;
        let ui = repo.color_config;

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
                runner.is_watch(),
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

    pub(crate) fn display_task_id(&self, task_id: &TaskId) -> String {
        match self.exec.single_package {
            true => task_id.task().to_string(),
            false => task_id.to_string(),
        }
    }
}

fn record_handle_result(
    result: TaskHandleResult,
    outcomes: &mut Vec<TaskOutcome>,
    internal_errors: &mut Vec<InternalScheduleError>,
) {
    match result {
        Ok(Ok(outcome)) => outcomes.push(outcome),
        Ok(Err(e)) => internal_errors.push(InternalScheduleError::Task(e)),
        Err(e) => internal_errors.push(InternalScheduleError::TaskJoin(e)),
    }
}

fn summary_state_from_outcomes(outcomes: &[TaskOutcome], internal_attempts: usize) -> SummaryState {
    let mut state = SummaryState {
        attempted: internal_attempts,
        ..Default::default()
    };
    for outcome in outcomes {
        match &outcome.result {
            TaskOutcomeResult::DryRun => {
                state.tasks.push(TaskState {
                    task_id: outcome.task_id.clone(),
                    execution: None,
                });
            }
            TaskOutcomeResult::Executed(ExecOutcome::Success(success)) => {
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
            TaskOutcomeResult::Executed(ExecOutcome::Task { .. }) => {
                state.attempted += 1;
                state.failed += 1;
                state.tasks.push(TaskState {
                    task_id: outcome.task_id.clone(),
                    execution: outcome.execution.clone(),
                });
            }
            TaskOutcomeResult::Executed(ExecOutcome::Canceled(_)) => {
                state.attempted += 1;
            }
        }
    }
    state
}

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
        self.outcomes.get(task_id)?.cache.expanded_outputs.clone()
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

#[cfg(test)]
mod outcome_summary_tests {
    use turbopath::AnchoredSystemPathBuf;
    use turborepo_run_summary::TaskExecutionSummary;
    use turborepo_task_id::TaskId;
    use turborepo_types::HashTrackerInfo;

    use super::{ExecOutcome, SuccessOutcome, SummaryHashes, summary_state_from_outcomes};
    use crate::{CacheRecord, CancelReason, TaskOutcome, TaskOutcomeResult};

    fn task(name: &str) -> TaskId<'static> {
        TaskId::new("pkg", name).into_owned()
    }

    fn execution(exit_code: Option<i32>, error: Option<&str>) -> TaskExecutionSummary {
        TaskExecutionSummary {
            start_time: 10,
            end_time: 20,
            exit_code,
            error: error.map(str::to_owned),
        }
    }

    fn outcome(
        name: &str,
        result: ExecOutcome,
        execution: Option<TaskExecutionSummary>,
    ) -> TaskOutcome {
        TaskOutcome {
            task_id: task(name),
            result: TaskOutcomeResult::Executed(result),
            cache: CacheRecord::default(),
            execution,
            errors: Vec::new(),
            warnings: Vec::new(),
        }
    }

    fn dry_run_outcome(name: &str) -> TaskOutcome {
        TaskOutcome {
            task_id: task(name),
            result: TaskOutcomeResult::DryRun,
            cache: CacheRecord::default(),
            execution: None,
            errors: Vec::new(),
            warnings: Vec::new(),
        }
    }

    #[test]
    fn outcomes_build_the_same_summary_counts_and_entries_as_task_events() {
        let outcomes = vec![
            dry_run_outcome("dry"),
            outcome(
                "hit",
                ExecOutcome::Success(SuccessOutcome::CacheHit),
                Some(execution(Some(0), None)),
            ),
            outcome(
                "run",
                ExecOutcome::Success(SuccessOutcome::Run),
                Some(execution(Some(0), None)),
            ),
            outcome(
                "failed",
                ExecOutcome::Task {
                    exit_code: Some(2),
                    message: "boom".to_owned(),
                },
                Some(execution(Some(2), Some("boom"))),
            ),
            outcome(
                "shutdown",
                ExecOutcome::Canceled(CancelReason::Shutdown),
                None,
            ),
        ];

        let state = summary_state_from_outcomes(&outcomes, 1);

        assert_eq!(
            state.attempted, 5,
            "four tracked outcomes plus one internal error"
        );
        assert_eq!(state.success, 1);
        assert_eq!(state.cached, 1);
        assert_eq!(state.failed, 1);
        assert_eq!(
            state.tasks.len(),
            4,
            "dry runs are listed; canceled and internal tasks have no entry"
        );
        let dry = state
            .tasks
            .iter()
            .find(|entry| entry.task_id == task("dry"))
            .expect("dry-run task is listed");
        assert!(
            dry.execution.is_none(),
            "dry runs list the task without execution facts"
        );
        let failed = state
            .tasks
            .iter()
            .find(|entry| entry.task_id == task("failed"))
            .expect("failed task is listed");
        let failed_execution = failed
            .execution
            .as_ref()
            .expect("failed execution is recorded");
        assert_eq!(failed_execution.exit_code, Some(2));
        assert_eq!(failed_execution.error.as_deref(), Some("boom"));
        assert!(
            state
                .tasks
                .iter()
                .all(|entry| entry.task_id != task("shutdown"))
        );
    }

    #[test]
    fn dry_run_outcomes_do_not_count_as_attempted() {
        let outcomes = vec![dry_run_outcome("dry")];

        let state = summary_state_from_outcomes(&outcomes, 0);

        assert_eq!(state.attempted, 0);
        assert_eq!(state.tasks.len(), 1);
        assert!(state.tasks[0].execution.is_none());
    }

    #[test]
    fn restarted_task_counts_as_attempted_without_an_entry() {
        let outcomes = vec![outcome(
            "restarted",
            ExecOutcome::Canceled(CancelReason::Restarted),
            None,
        )];

        let state = summary_state_from_outcomes(&outcomes, 0);

        assert_eq!(state.attempted, 1);
        assert!(state.tasks.is_empty());
    }

    #[test]
    fn summary_reads_cache_facts_from_outcomes() {
        let outputs = vec![AnchoredSystemPathBuf::try_from("dist").unwrap()];
        let mut outcome = outcome(
            "hit",
            ExecOutcome::Success(SuccessOutcome::CacheHit),
            Some(execution(Some(0), None)),
        );
        outcome.cache = CacheRecord {
            hit: Some(turborepo_cache::CacheHitMetadata {
                source: turborepo_cache::CacheSource::Local,
                time_saved: 42,
                sha: Some("abc123".to_owned()),
                dirty_hash: None,
            }),
            expanded_outputs: Some(outputs.clone()),
        };
        let outcomes = vec![outcome];
        let summary_hashes =
            SummaryHashes::new(turborepo_task_hash::TaskHashTracker::default(), &outcomes);

        let hit = HashTrackerInfo::cache_status(&summary_hashes, &task("hit"))
            .expect("cache hit comes from the outcome");
        assert!(hit.local);
        assert!(!hit.remote);
        assert_eq!(hit.time_saved, 42);
        assert_eq!(hit.sha.as_deref(), Some("abc123"));
        assert_eq!(
            HashTrackerInfo::expanded_outputs(&summary_hashes, &task("hit")),
            Some(outputs)
        );
        assert!(HashTrackerInfo::cache_status(&summary_hashes, &task("missing")).is_none());
        assert!(HashTrackerInfo::expanded_outputs(&summary_hashes, &task("missing")).is_none());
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
        package_graph::{PackageName, ROOT_PKG_NAME},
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
        let graph = turborepo_javascript::graph_builder(&root, root_manifest)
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
mod scheduler_tests {
    use std::{
        collections::{BTreeMap, HashMap},
        sync::{Arc, Mutex},
    };

    use chrono::Local;
    use turbopath::AbsoluteSystemPathBuf;
    use turborepo_cache::{AsyncCache, CacheActions, CacheConfig, CacheOpts};
    use turborepo_env::EnvironmentVariableMap;
    use turborepo_log::{
        CacheOutcome, LogEvent, LogSink, Logger, OutputChannel, OutputLogs, RunEvent,
        RunEventSender, TaskEvent, TaskOutcome, TaskResult,
    };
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
    use turborepo_task_graph::{Building, TaskError, TaskGraph as RawTaskGraph, TaskNode};
    use turborepo_task_hash::{
        GlobalConfig, GlobalFileHashInputs, GlobalInputs, HashConfig, PackageInputsHashes,
        compute_external_deps_hashes,
    };
    use turborepo_task_id::TaskId;
    use turborepo_telemetry::events::generic::GenericEventBuilder;
    use turborepo_turbo_json::{TurboJson, TurboJsonLoader};
    use turborepo_types::{
        ContinueMode, EnvMode, OutputLogsMode, ResolvedLogOrder, ResolvedLogPrefix, RunCacheOpts,
        TaskCommandOverride, TaskDefinition, UIMode,
    };

    use super::{Scheduler, TaskRunner};
    use crate::{ExecConfig, TaskGraph, TaskHook};

    #[derive(Clone)]
    struct NoTaskAccess;

    impl TaskHook for NoTaskAccess {
        fn is_enabled(&self) -> bool {
            false
        }

        fn get_env_var(&self, _task_hash: &str) -> (String, AbsoluteSystemPathBuf) {
            (String::new(), AbsoluteSystemPathBuf::default())
        }

        fn can_cache(&self, _task_hash: &str, _task_id: &str) -> Option<bool> {
            None
        }

        fn save(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
            Box::pin(async {})
        }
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

    #[cfg(windows)]
    fn failing_command(marker: &AbsoluteSystemPathBuf, label: &str) -> TaskCommandOverride {
        let script = marker.parent().unwrap().join_component("fail-marker.bat");
        TaskCommandOverride::Argv(vec![
            "cmd.exe".to_string(),
            "/C".to_string(),
            script.as_str().to_owned(),
            marker.as_str().to_owned(),
            label.to_owned(),
        ])
    }

    #[cfg(not(windows))]
    fn failing_command(marker: &AbsoluteSystemPathBuf, label: &str) -> TaskCommandOverride {
        TaskCommandOverride::Argv(vec![
            "sh".to_string(),
            "-c".to_string(),
            format!("printf '%s\\n' '{label}' >> '{}'; exit 1", marker.as_str()),
        ])
    }

    async fn setup_repo() -> (
        tempfile::TempDir,
        AbsoluteSystemPathBuf,
        AbsoluteSystemPathBuf,
    ) {
        let tmp = tempfile::tempdir().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(tmp.path())
            .unwrap()
            .to_realpath()
            .unwrap();
        let marker = repo_root.join_component("marker.log");
        #[cfg(windows)]
        {
            repo_root
                .join_component("record-marker.bat")
                .create_with_contents("@echo %~2>>\"%~1\"\r\n")
                .unwrap();
            repo_root
                .join_component("fail-marker.bat")
                .create_with_contents("@echo %~2>>\"%~1\"\r\n@exit /b 1\r\n")
                .unwrap();
        }
        (tmp, repo_root, marker)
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
        turborepo_javascript::graph_builder(repo_root, root_package)
            .build()
            .await
            .unwrap()
    }

    fn build_graph(
        tasks: Vec<(TaskId<'static>, TaskCommandOverride)>,
        edges: &[(usize, usize)],
        connected: &[usize],
    ) -> TaskGraph {
        build_graph_with_definitions(
            tasks
                .into_iter()
                .map(|(task_id, command)| {
                    (
                        task_id,
                        TaskDefinition {
                            command: Some(command),
                            ..Default::default()
                        },
                    )
                })
                .collect(),
            edges,
            connected,
        )
    }

    fn build_graph_with_definitions(
        tasks: Vec<(TaskId<'static>, TaskDefinition)>,
        edges: &[(usize, usize)],
        connected: &[usize],
    ) -> TaskGraph {
        let mut graph = RawTaskGraph::<Building, TaskDefinition>::new();
        for (task_id, definition) in &tasks {
            graph.get_index(task_id);
            graph.add_definition(task_id.clone(), definition.clone());
        }
        for &(dependent, dependency) in edges {
            let dependent_index = graph.get_index(&tasks[dependent].0);
            let dependency_index = graph.get_index(&tasks[dependency].0);
            graph
                .task_graph_mut()
                .add_edge(dependent_index, dependency_index, ());
        }
        for &index in connected {
            graph.connect_to_root(&tasks[index].0);
        }
        graph.seal()
    }

    fn chain_graph(marker: &AbsoluteSystemPathBuf, base_command: TaskCommandOverride) -> TaskGraph {
        build_graph(
            vec![
                (TaskId::new("base", "build").into_owned(), base_command),
                (
                    TaskId::new("lib", "build").into_owned(),
                    fake_command(marker, "lib#build"),
                ),
                (
                    TaskId::new("app", "build").into_owned(),
                    fake_command(marker, "app#build"),
                ),
            ],
            &[(2, 1), (1, 0)],
            &[0],
        )
    }

    fn fake_task_graph(marker: &AbsoluteSystemPathBuf) -> TaskGraph {
        chain_graph(marker, fake_command(marker, "base#build"))
    }

    fn marker_lines(marker: &AbsoluteSystemPathBuf) -> Vec<String> {
        let mut lines = std::fs::read_to_string(marker.as_std_path())
            .unwrap_or_default()
            .replace("\r\n", "\n")
            .lines()
            .map(str::to_owned)
            .collect::<Vec<_>>();
        lines.sort();
        lines
    }

    async fn run_fake_scheduler(
        repo_root: &AbsoluteSystemPathBuf,
        engine: Arc<TaskGraph>,
        continue_on_error: ContinueMode,
        concurrency: u32,
    ) -> (Vec<TaskError>, Vec<TaskId<'static>>) {
        run_fake_scheduler_with(
            repo_root,
            engine,
            continue_on_error,
            concurrency,
            RunEventSender::new(Arc::new(Logger::new(vec![]))),
            ProcessManager::new(false, false),
            Arc::new(NoTaskAccess),
        )
        .await
    }

    async fn run_fake_scheduler_with(
        repo_root: &AbsoluteSystemPathBuf,
        engine: Arc<TaskGraph>,
        continue_on_error: ContinueMode,
        concurrency: u32,
        run_events: RunEventSender,
        manager: ProcessManager,
        task_hook: Arc<dyn TaskHook>,
    ) -> (Vec<TaskError>, Vec<TaskId<'static>>) {
        let package_graph = fake_workspace(repo_root).await;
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
            repo_root,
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
        let async_cache =
            AsyncCache::new(&cache_opts, repo_root, None, Some(run_events.clone())).unwrap();
        let git_state = LazyGitState::new();
        git_state.resolve(None);
        let run_cache = Arc::new(RunCache::new(
            async_cache,
            repo_root,
            RunCacheOpts::default(),
            &cache_opts,
            None,
            ColorConfig::new(false),
            false,
            git_state,
            run_events.clone(),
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
            "scheduler-test-global-key".to_string(),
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
            concurrency,
            env_mode: EnvMode::Strict,
            continue_on_error,
            log_order: ResolvedLogOrder::Stream,
            log_prefix: ResolvedLogPrefix::None,
            single_package: false,
            is_github_actions: false,
            ui_mode: UIMode::Stream,
        };
        let mut scheduler = Scheduler::new(
            &workspace,
            run_cache,
            run_tracker,
            run_events,
            task_hook,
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
            manager,
            task_env,
            &global_env_patterns,
            TaskRunner::new(false, false),
            None,
            Some(external_deps_hashes),
        )
        .await
        .unwrap();

        let telemetry = GenericEventBuilder::new(turborepo_telemetry::Telemetry::default());
        let task_ids = engine.task_ids().cloned().collect::<Vec<_>>();
        let errors = scheduler
            .schedule(engine.clone(), &telemetry)
            .await
            .unwrap();
        scheduler.run_cache.async_cache().wait().await.unwrap();
        let tracker = scheduler.hash_plan.hasher().task_hash_tracker();
        let missing_hashes = task_ids
            .into_iter()
            .filter(|task_id| tracker.hash(task_id).is_none())
            .collect();
        (errors, missing_hashes)
    }

    #[tokio::test]
    async fn scheduler_runs_three_tasks_with_a_fake_command() {
        let (_tmp, repo_root, marker) = setup_repo().await;
        let engine = Arc::new(fake_task_graph(&marker));
        let (errors, missing_hashes) =
            run_fake_scheduler(&repo_root, engine, ContinueMode::Never, 2).await;
        assert!(errors.is_empty(), "unexpected task errors: {errors:?}");
        assert!(
            missing_hashes.is_empty(),
            "missing hashes: {missing_hashes:?}"
        );
        assert_eq!(
            std::fs::read_to_string(marker.as_std_path())
                .unwrap()
                .replace("\r\n", "\n"),
            "base#build\nlib#build\napp#build\n"
        );
    }

    #[tokio::test]
    async fn scheduler_stops_dependents_but_continues_independent_tasks_after_soft_failure() {
        let (_tmp, repo_root, marker) = setup_repo().await;
        let engine = Arc::new(build_graph(
            vec![
                (
                    TaskId::new("base", "build").into_owned(),
                    failing_command(&marker, "base#build"),
                ),
                (
                    TaskId::new("lib", "build").into_owned(),
                    fake_command(&marker, "lib#build"),
                ),
                (
                    TaskId::new("app", "build").into_owned(),
                    fake_command(&marker, "app#build"),
                ),
            ],
            &[(1, 0)],
            &[0, 2],
        ));

        let (errors, _) =
            run_fake_scheduler(&repo_root, engine, ContinueMode::DependenciesSuccessful, 1).await;

        assert!(errors.iter().any(|error| error.task_id() == "base#build"));
        assert_eq!(marker_lines(&marker), ["app#build", "base#build"]);
    }

    #[tokio::test]
    async fn scheduler_stops_all_downstream_tasks_after_hard_failure() {
        let (_tmp, repo_root, marker) = setup_repo().await;
        let engine = Arc::new(chain_graph(&marker, failing_command(&marker, "base#build")));

        let (errors, _) = run_fake_scheduler(&repo_root, engine, ContinueMode::Never, 1).await;

        assert!(errors.iter().any(|error| error.task_id() == "base#build"));
        assert_eq!(marker_lines(&marker), ["base#build"]);
    }

    #[tokio::test]
    async fn scheduler_continues_dependents_after_always_continue_failure() {
        let (_tmp, repo_root, marker) = setup_repo().await;
        let engine = Arc::new(chain_graph(&marker, failing_command(&marker, "base#build")));

        let (errors, _) = run_fake_scheduler(&repo_root, engine, ContinueMode::Always, 1).await;

        assert!(errors.iter().any(|error| error.task_id() == "base#build"));
        assert_eq!(
            marker_lines(&marker),
            ["app#build", "base#build", "lib#build"]
        );
    }
    #[derive(Default)]
    struct ContractObserver {
        task_events: Mutex<Vec<TaskEvent>>,
        run_events: Mutex<Vec<RunEvent>>,
        output_chunks: Mutex<Vec<(String, OutputChannel, Vec<u8>)>>,
    }

    impl LogSink for ContractObserver {
        fn emit(&self, _event: &LogEvent) {}

        fn task_output(&self, task: &str, channel: OutputChannel, bytes: &[u8]) {
            self.output_chunks
                .lock()
                .unwrap()
                .push((task.to_owned(), channel, bytes.to_vec()));
        }

        fn task_event(&self, event: &TaskEvent) {
            self.task_events.lock().unwrap().push(event.clone());
        }

        fn run_event(&self, event: &RunEvent) {
            self.run_events.lock().unwrap().push(event.clone());
        }
    }

    impl ContractObserver {
        fn detached() -> RunEventSender {
            RunEventSender::new(Arc::new(Logger::new(vec![])))
        }

        fn started_count(&self, task: &str) -> usize {
            self.task_events
                .lock()
                .unwrap()
                .iter()
                .filter(|event| matches!(event, TaskEvent::Started { task: t, .. } if t == task))
                .count()
        }

        fn cache_statuses(&self, task: &str) -> Vec<(String, CacheOutcome, OutputLogs)> {
            self.task_events
                .lock()
                .unwrap()
                .iter()
                .filter_map(|event| match event {
                    TaskEvent::CacheStatus {
                        task: t,
                        status,
                        result,
                        output_logs,
                    } if t == task => Some((status.clone(), *result, *output_logs)),
                    _ => None,
                })
                .collect()
        }

        fn finished_results(&self, task: &str) -> Vec<TaskResult> {
            self.task_events
                .lock()
                .unwrap()
                .iter()
                .filter_map(|event| match event {
                    TaskEvent::Finished { task: t, result } if t == task => Some(*result),
                    _ => None,
                })
                .collect()
        }

        fn run_started_count(&self, task: &str) -> usize {
            self.run_events
                .lock()
                .unwrap()
                .iter()
                .filter(|event| matches!(event, RunEvent::TaskStarted { task: t } if t == task))
                .count()
        }

        fn run_finished_outcomes(&self, task: &str) -> Vec<TaskOutcome> {
            self.run_events
                .lock()
                .unwrap()
                .iter()
                .filter_map(|event| match event {
                    RunEvent::TaskFinished { task: t, outcome } if t == task => {
                        Some(outcome.clone())
                    }
                    _ => None,
                })
                .collect()
        }

        fn output_chunks(&self) -> usize {
            self.output_chunks.lock().unwrap().len()
        }
    }

    mod lifecycle_contract_tests {
        use super::*;

        const TASK: &str = "base#build";

        fn task() -> TaskId<'static> {
            TaskId::new("base", "build").into_owned()
        }

        fn single_task_graph(definition: TaskDefinition) -> Arc<TaskGraph> {
            Arc::new(build_graph_with_definitions(
                vec![(task(), definition)],
                &[],
                &[0],
            ))
        }

        #[cfg(windows)]
        fn ready_then_wait_command(marker: &AbsoluteSystemPathBuf) -> TaskCommandOverride {
            let script = marker.parent().unwrap().join_component("ready-marker.bat");
            std::fs::write(
                script.as_std_path(),
                "@echo ready>>\"%~1\"\r\n:loop\r\ngoto loop\r\n",
            )
            .unwrap();
            TaskCommandOverride::Argv(vec![
                "cmd.exe".to_string(),
                "/C".to_string(),
                script.as_str().to_owned(),
                marker.as_str().to_owned(),
            ])
        }

        #[cfg(not(windows))]
        fn ready_then_wait_command(marker: &AbsoluteSystemPathBuf) -> TaskCommandOverride {
            let node = which::which("node").expect("node is needed for the task executor tests");
            let marker = marker.as_str().replace('\\', "\\\\");
            let script = format!(
                "require('fs').appendFileSync('{marker}', 'ready\\n'); setInterval(() => {{}}, \
                 1000);"
            );
            TaskCommandOverride::Argv(vec![
                node.to_string_lossy().into_owned(),
                "-e".to_string(),
                script,
            ])
        }

        async fn wait_until_ready(marker: &AbsoluteSystemPathBuf) {
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
            loop {
                if std::fs::read_to_string(marker.as_std_path())
                    .is_ok_and(|contents| contents.contains("ready"))
                {
                    return;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "timed out waiting for the task start marker"
                );
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        }

        async fn run_cancelled(
            repo_root: &AbsoluteSystemPathBuf,
            engine: Arc<TaskGraph>,
            marker: &AbsoluteSystemPathBuf,
            run_events: RunEventSender,
        ) -> (Vec<TaskError>, Vec<TaskId<'static>>) {
            let manager = ProcessManager::new(false, false);
            let stopper_manager = manager.clone();
            let stopper_marker = marker.clone();
            let stopper = tokio::spawn(async move {
                wait_until_ready(&stopper_marker).await;
                stopper_manager.stop().await;
            });
            let outcome = tokio::time::timeout(
                std::time::Duration::from_secs(30),
                run_fake_scheduler_with(
                    repo_root,
                    engine,
                    ContinueMode::Never,
                    1,
                    run_events,
                    manager,
                    Arc::new(NoTaskAccess),
                ),
            )
            .await
            .expect("cancelled scheduler must finish promptly");
            stopper.await.unwrap();
            outcome
        }

        fn observed_events() -> (Arc<ContractObserver>, RunEventSender) {
            let observer = Arc::new(ContractObserver::default());
            let logger = Arc::new(Logger::new(vec![Box::new(observer.clone())]));
            (observer, RunEventSender::new(logger))
        }

        fn assert_no_task_log(repo_root: &AbsoluteSystemPathBuf) {
            assert!(
                !repo_root.join_components(&[".turbo", "task-logs"]).exists(),
                "task lifecycle must not create or require task-log storage"
            );
        }

        #[tokio::test]
        async fn lifecycle_contract_execution_and_cache_hit_without_logs_or_reporters() {
            let (_tmp, repo_root, marker) = setup_repo().await;
            let engine = single_task_graph(TaskDefinition {
                command: Some(fake_command(&marker, TASK)),
                output_logs: OutputLogsMode::None,
                ..Default::default()
            });

            let (observer, events) = observed_events();
            let (errors, missing) = run_fake_scheduler_with(
                &repo_root,
                engine.clone(),
                ContinueMode::Never,
                1,
                events,
                ProcessManager::new(false, false),
                Arc::new(NoTaskAccess),
            )
            .await;
            assert!(errors.is_empty(), "unexpected task errors: {errors:?}");
            assert!(missing.is_empty(), "missing hashes: {missing:?}");
            assert_eq!(marker_lines(&marker), [TASK]);
            assert_eq!(observer.started_count(TASK), 1);
            assert_eq!(
                observer.cache_statuses(TASK),
                vec![(String::new(), CacheOutcome::Miss, OutputLogs::None)]
            );
            assert_eq!(observer.finished_results(TASK), vec![TaskResult::Success]);
            assert_eq!(observer.run_started_count(TASK), 1);
            assert_eq!(
                observer.run_finished_outcomes(TASK),
                vec![TaskOutcome::Success { exit_code: 0 }]
            );
            assert_eq!(observer.output_chunks(), 0);

            let (errors, missing) = run_fake_scheduler_with(
                &repo_root,
                engine.clone(),
                ContinueMode::Never,
                1,
                ContractObserver::detached(),
                ProcessManager::new(false, false),
                Arc::new(NoTaskAccess),
            )
            .await;
            assert!(errors.is_empty(), "detached cache hit errored: {errors:?}");
            assert!(missing.is_empty(), "missing hashes: {missing:?}");
            assert_eq!(
                marker_lines(&marker),
                [TASK],
                "a cache hit must complete without running the command"
            );

            let (hit_observer, hit_events) = observed_events();
            let (errors, missing) = run_fake_scheduler_with(
                &repo_root,
                engine,
                ContinueMode::Never,
                1,
                hit_events,
                ProcessManager::new(false, false),
                Arc::new(NoTaskAccess),
            )
            .await;
            assert!(errors.is_empty(), "cache hit errored: {errors:?}");
            assert!(missing.is_empty(), "missing hashes: {missing:?}");
            assert_eq!(marker_lines(&marker), [TASK]);
            assert_eq!(
                hit_observer.started_count(TASK),
                0,
                "a cache hit must not invent a process start"
            );
            assert_eq!(
                hit_observer.cache_statuses(TASK),
                vec![(String::new(), CacheOutcome::Hit, OutputLogs::None)],
                "the cache hit reports its status without a status line or replay"
            );
            assert_eq!(
                hit_observer.finished_results(TASK),
                vec![TaskResult::CacheHit]
            );
            assert_eq!(
                hit_observer.run_finished_outcomes(TASK),
                vec![TaskOutcome::CacheHit]
            );
            assert_eq!(
                hit_observer.output_chunks(),
                0,
                "a cache hit with output_logs=none must not replay output"
            );
        }

        #[tokio::test]
        async fn lifecycle_contract_failure_without_logs_or_reporters() {
            let (_tmp, repo_root, marker) = setup_repo().await;
            let engine = single_task_graph(TaskDefinition {
                command: Some(failing_command(&marker, TASK)),
                output_logs: OutputLogsMode::None,
                cache: false,
                ..Default::default()
            });

            let (observer, events) = observed_events();
            let (errors, missing) = run_fake_scheduler_with(
                &repo_root,
                engine,
                ContinueMode::Never,
                1,
                events,
                ProcessManager::new(false, false),
                Arc::new(NoTaskAccess),
            )
            .await;
            assert!(errors.iter().any(|error| error.task_id() == TASK));
            assert!(missing.is_empty(), "missing hashes: {missing:?}");
            assert_eq!(marker_lines(&marker), [TASK]);
            assert_eq!(observer.started_count(TASK), 1);
            assert_eq!(
                observer.cache_statuses(TASK),
                vec![(String::new(), CacheOutcome::Miss, OutputLogs::None)]
            );
            assert_eq!(
                observer.finished_results(TASK),
                vec![TaskResult::Failure],
                "one terminal task event per failed attempt"
            );
            assert_eq!(observer.run_started_count(TASK), 1);
            let outcomes = observer.run_finished_outcomes(TASK);
            assert_eq!(
                outcomes.len(),
                1,
                "one terminal run event per failed attempt"
            );
            assert!(matches!(
                outcomes[0],
                TaskOutcome::Failed {
                    exit_code: Some(1),
                    ..
                }
            ));
            assert_eq!(observer.output_chunks(), 0);
            assert_no_task_log(&repo_root);

            let (_detached_tmp, detached_root, detached_marker) = setup_repo().await;
            let detached_engine = single_task_graph(TaskDefinition {
                command: Some(failing_command(&detached_marker, TASK)),
                output_logs: OutputLogsMode::None,
                cache: false,
                ..Default::default()
            });
            let (errors, _) = run_fake_scheduler_with(
                &detached_root,
                detached_engine,
                ContinueMode::Never,
                1,
                ContractObserver::detached(),
                ProcessManager::new(false, false),
                Arc::new(NoTaskAccess),
            )
            .await;
            assert!(errors.iter().any(|error| error.task_id() == TASK));
            assert_eq!(marker_lines(&detached_marker), [TASK]);
            assert_no_task_log(&detached_root);
        }

        #[tokio::test]
        async fn lifecycle_contract_cancellation_without_logs_or_reporters() {
            let (_tmp, repo_root, marker) = setup_repo().await;
            let engine = single_task_graph(TaskDefinition {
                command: Some(ready_then_wait_command(&marker)),
                output_logs: OutputLogsMode::None,
                cache: false,
                ..Default::default()
            });

            let (observer, events) = observed_events();
            let (errors, missing) = run_cancelled(&repo_root, engine, &marker, events).await;
            assert!(
                errors.is_empty(),
                "cancellation is not a task error: {errors:?}"
            );
            assert!(missing.is_empty(), "missing hashes: {missing:?}");
            assert_eq!(marker_lines(&marker), ["ready"]);
            assert_eq!(observer.started_count(TASK), 1);
            assert_eq!(
                observer.cache_statuses(TASK),
                vec![(String::new(), CacheOutcome::Miss, OutputLogs::None)]
            );
            assert_eq!(
                observer.finished_results(TASK),
                vec![TaskResult::Success],
                "cancellation preserves the historical task event result"
            );
            assert_eq!(observer.run_started_count(TASK), 1);
            assert_eq!(
                observer.run_finished_outcomes(TASK),
                vec![TaskOutcome::Canceled],
                "one terminal run event per cancelled attempt"
            );
            assert_eq!(observer.output_chunks(), 0);
            assert_no_task_log(&repo_root);

            let (_detached_tmp, detached_root, detached_marker) = setup_repo().await;
            let detached_engine = single_task_graph(TaskDefinition {
                command: Some(ready_then_wait_command(&detached_marker)),
                output_logs: OutputLogsMode::None,
                cache: false,
                ..Default::default()
            });
            let (errors, missing) = run_cancelled(
                &detached_root,
                detached_engine,
                &detached_marker,
                ContractObserver::detached(),
            )
            .await;
            assert!(
                errors.is_empty(),
                "detached cancellation errored: {errors:?}"
            );
            assert!(missing.is_empty(), "missing hashes: {missing:?}");
            assert_eq!(marker_lines(&detached_marker), ["ready"]);
            assert_no_task_log(&detached_root);
        }
    }
}
