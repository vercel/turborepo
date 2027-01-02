use std::{
    collections::HashMap,
    future::Future,
    io::Write,
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};

use tracing::Instrument;
use turbopath::AnchoredSystemPathBuf;
use turborepo_cache::CacheHitMetadata;
use turborepo_env::{EnvironmentVariableMap, platform::PlatformEnv};
use turborepo_log::{RunErrorScope, RunEvent, RunEventSender, TrackedErrors};
use turborepo_process::{ChildExit, ChildStdin, Command, ProcessManager};
use turborepo_run_cache::TaskCache;
use turborepo_run_summary::{TaskExecutionSummary, TaskTracker};
use turborepo_setup_engine::ManagedError;
use turborepo_task_graph::{TaskError, TaskWarning};
use turborepo_task_id::TaskId;
use turborepo_types::{CargoTestExecutionFilter, ContinueMode, StopExecution};

use crate::TaskHook;

fn serial_group_lock(group: &str) -> Arc<tokio::sync::Mutex<()>> {
    static GROUPS: OnceLock<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> = OnceLock::new();
    let mut groups = GROUPS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    groups.entry(group.to_string()).or_default().clone()
}

struct SharedTaskWriter<'a>(&'a Mutex<&'a mut turborepo_log::grouping::TaskHandle>);

impl Write for SharedTaskWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let mut handle = self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        handle.task_output(turborepo_log::OutputChannel::Stdout, buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

const OUTPUT_WAIT_STATUS_DELAY: Duration = Duration::from_secs(5);

pub(crate) async fn wait_for_output<T>(
    process_exit: impl Future<Output = Option<ChildExit>>,
    output: impl Future<Output = T>,
    report_wait: impl FnOnce(),
) -> T {
    tokio::pin!(process_exit, output);
    tokio::select! {
        biased;
        result = &mut output => return result,
        _ = &mut process_exit => {}
    }

    tokio::select! {
        biased;
        result = &mut output => return result,
        _ = tokio::time::sleep(OUTPUT_WAIT_STATUS_DELAY) => report_wait(),
    }
    output.await
}

pub(crate) fn emit_output_wait_status(log: &turborepo_log::LogHandle, task_id: &str) {
    log.info(format!(
        "Waiting for output from {task_id} after its process exited. A descendant process may be \
         keeping stdout or stderr open."
    ))
    .emit();
}

/// Windows NT status codes that indicate out-of-memory conditions.
/// These are the signed i32 representations of the unsigned NT status codes.
#[cfg(windows)]
mod windows_oom {
    pub(crate) const STATUS_NO_MEMORY: i32 = 0xC0000017_u32 as i32;
    pub(crate) const STATUS_STACK_OVERFLOW: i32 = 0xC00000FD_u32 as i32;
    pub(crate) const STATUS_COMMITMENT_LIMIT: i32 = 0xC000012D_u32 as i32;

    pub(crate) fn is_oom_exit_code(code: i32) -> bool {
        matches!(
            code,
            STATUS_NO_MEMORY | STATUS_STACK_OVERFLOW | STATUS_COMMITMENT_LIMIT
        )
    }

    pub(crate) fn oom_description(code: i32) -> &'static str {
        match code {
            STATUS_NO_MEMORY => "STATUS_NO_MEMORY: insufficient memory",
            STATUS_STACK_OVERFLOW => "STATUS_STACK_OVERFLOW: stack overflow",
            STATUS_COMMITMENT_LIMIT => "STATUS_COMMITMENT_LIMIT: system memory limit reached",
            _ => "unknown memory error",
        }
    }
}

pub(crate) fn oom_description(code: i32) -> Option<&'static str> {
    #[cfg(windows)]
    {
        if windows_oom::is_oom_exit_code(code) {
            Some(windows_oom::oom_description(code))
        } else {
            None
        }
    }
    #[cfg(not(windows))]
    {
        if code == 137 {
            Some("SIGKILL (signal 9): likely killed by OOM killer")
        } else {
            None
        }
    }
}

/// Why a task was stopped before it produced a terminal result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelReason {
    /// A shutdown stopped the task and stops every task in the run.
    Shutdown,
    /// The task was stopped so that it can restart; dependent tasks stop.
    Restarted,
}

/// The outcome of an execution attempt.
#[derive(Debug)]
pub enum ExecOutcome {
    /// All operations during execution succeeded
    Success(SuccessOutcome),
    /// An error with the task execution
    Task {
        exit_code: Option<i32>,
        message: String,
    },
    /// The task was stopped before it produced a terminal result.
    Canceled(CancelReason),
}

/// What a dispatched task produced for the run.
#[derive(Debug)]
pub enum TaskOutcomeResult {
    /// The task ran and reached an execution result or was canceled in flight.
    Executed(ExecOutcome),
    /// The task was only checked for cache existence in a dry run.
    DryRun,
}

/// Everything one task execution produced.
#[derive(Debug)]
pub struct TaskOutcome {
    /// The task that produced this outcome.
    pub task_id: TaskId<'static>,
    /// What happened to the task.
    pub result: TaskOutcomeResult,
    /// The cache facts this task produced.
    pub cache: CacheRecord,
    /// The run-summary execution record, when the task was tracked.
    pub execution: Option<TaskExecutionSummary>,
    /// The errors this task recorded for the run.
    pub errors: Vec<TaskError>,
    /// The warnings this task recorded for the run.
    pub warnings: Vec<TaskWarning>,
}

/// The type of successful outcome.
#[derive(Debug)]
pub enum SuccessOutcome {
    /// Task output was restored from cache
    CacheHit,
    /// Task was executed and outputs are safe to cache
    Run,
    /// Task was executed but log flush failed, so outputs should not be cached
    RunOutputError,
}

/// Internal errors that can occur during task execution.
#[derive(Debug, thiserror::Error)]
pub enum InternalError {
    #[error("managed setup validation failed: {0}")]
    ManagedTools(ManagedError),
    #[error(transparent)]
    Io(turbopath::IoError),
    #[error("unable to determine why task exited")]
    UnknownChildExit,
    #[error("unable to find package manager binary: {0}")]
    Which(#[from] which::Error),
    #[error("error with cache: {0}")]
    Cache(#[from] turborepo_run_cache::Error),
}

/// The cache facts a finished task reports to its caller.
///
/// The executor does not write to the run's hash tracker itself, so the caller
/// records these where the run summary reads them.
#[derive(Debug, Default)]
pub struct CacheRecord {
    /// The cache entry the task's outputs were restored from, if any.
    pub hit: Option<CacheHitMetadata>,
    /// The outputs the task expanded for caching, when this run saved them.
    pub expanded_outputs: Option<Vec<AnchoredSystemPathBuf>>,
}

/// Executes a single task.
///
/// This struct encapsulates all the logic for executing a task, including:
/// - Checking and restoring from cache
/// - Spawning the process
/// - Capturing output
/// - Saving to cache on success
/// - Reporting errors and warnings
///
/// It uses the concrete `TaskCache` from turborepo-run-cache, reports errors,
/// warnings, and cache facts through its [`TaskOutcome`], and holds a
/// [`TaskHook`] so automatic caching works without this crate depending on
/// `turborepo-task-access`.
pub struct TaskExecutor {
    pub task_id: TaskId<'static>,
    pub task_id_for_display: String,
    pub task_hash: String,

    pub cmd: Command,
    pub cargo_test_execution_filter: Option<CargoTestExecutionFilter>,
    pub execution_env: EnvironmentVariableMap,
    pub manager: ProcessManager,
    pub managed_environment: Option<Arc<dyn crate::ManagedEnvironment>>,
    pub takes_input: bool,

    pub continue_on_error: ContinueMode,

    pub task_cache: TaskCache,

    pub task_hook: Arc<dyn TaskHook>,

    pub platform_env: PlatformEnv,

    pub run_events: RunEventSender,
}

impl TaskExecutor {
    /// Execute the task.
    ///
    /// This is the main entry point for task execution. It:
    /// 1. Starts tracking
    /// 2. Executes the task (checking cache, running process)
    /// 3. Reports the stop result through `on_result`
    /// 4. Saves outputs to cache (off the critical path)
    /// 5. Reports the cache facts its caller records
    pub async fn execute(
        &mut self,
        parent_span_id: Option<tracing::Id>,
        tracker: TaskTracker<()>,
        mut task_handle: turborepo_log::grouping::TaskHandle,
        on_result: impl FnOnce(Result<(), StopExecution>),
    ) -> Result<TaskOutcome, InternalError> {
        let tracker: TaskTracker<chrono::DateTime<chrono::Local>> = tracker.start().await;
        let task_start = Instant::now();
        let span = tracing::debug_span!("execute_task", task = %self.task_id.task());
        span.follows_from(parent_span_id);

        let mut record = CacheRecord::default();
        let mut errors = Vec::new();
        let mut warnings = Vec::new();
        let result = self
            .execute_inner(&mut task_handle, &mut record, &mut errors, &mut warnings)
            .instrument(span)
            .await;
        let task_duration = task_start.elapsed();

        let CompletionPlan {
            task_result,
            stop,
            save_outputs,
            effect,
        } = CompletionPlan::new(&result, self.continue_on_error);

        task_handle.finish(task_result);
        on_result(stop);

        let execution = match effect {
            CompletionEffect::CacheHit => Some(tracker.cached().await),
            CompletionEffect::Succeeded => Some(tracker.build_succeeded(0).await),
            CompletionEffect::Failed {
                exit_code,
                message,
                stop_processes,
            } => {
                let execution = tracker.build_failed(exit_code, message).await;
                if stop_processes {
                    self.manager.stop().await;
                }
                Some(execution)
            }
            CompletionEffect::Canceled { stop_processes } => {
                tracker.cancel();
                if stop_processes {
                    self.manager.stop().await;
                }
                None
            }
        };

        let outcome = match result {
            Ok(outcome) => outcome,
            Err(e) => return Err(e),
        };

        if save_outputs
            && self
                .task_hook
                .can_cache(&self.task_hash, &self.task_id_for_display)
                .unwrap_or(true)
        {
            self.task_cache.save_build_state().await;
            if let Err(e) = self
                .task_cache
                .save_outputs(task_duration)
                .instrument(tracing::info_span!("cache_save", task = %self.task_id))
                .await
            {
                turborepo_log::error(
                    turborepo_log::Source::turbo(turborepo_log::Subsystem::Cache),
                    format!("error caching output: {e}"),
                )
                .emit();
            } else {
                record.expanded_outputs = Some(self.task_cache.expanded_outputs().to_vec());
            }
        }

        Ok(TaskOutcome {
            task_id: self.task_id.clone(),
            result: TaskOutcomeResult::Executed(outcome),
            cache: record,
            execution,
            errors,
            warnings,
        })
    }

    async fn execute_inner(
        &mut self,
        task_handle: &mut turborepo_log::grouping::TaskHandle,
        record: &mut CacheRecord,
        errors: &mut Vec<TaskError>,
        warnings: &mut Vec<TaskWarning>,
    ) -> Result<ExecOutcome, InternalError> {
        if let Some(tools) = &self.managed_environment {
            tools.revalidate().map_err(InternalError::ManagedTools)?;
        }
        if !self.task_cache.is_caching_disabled() {
            let missing_platform_env = self.platform_env.validate(&self.execution_env);
            if !missing_platform_env.is_empty()
                && let Some(warning) =
                    TaskWarning::new(&self.task_id_for_display, missing_platform_env)
            {
                warnings.push(warning);
            }
        }

        let cache_result = validated_restore(
            self.task_cache
                .restore_outputs(task_handle)
                .instrument(tracing::info_span!("cache_restore", task = %self.task_id)),
            self.managed_environment.as_deref(),
        )
        .await?;
        match cache_result {
            Ok(Some(status)) => {
                record.expanded_outputs = Some(self.task_cache.expanded_outputs().to_vec());
                record.hit = Some(status);
                return Ok(ExecOutcome::Success(SuccessOutcome::CacheHit));
            }
            Ok(None) => (),
            Err(e) => {
                self.record_error(TrackedErrors::ErrorFetchingFromCache);
                task_handle.emit(turborepo_log::LogEvent::new(
                    turborepo_log::Level::Error,
                    turborepo_log::Source::task(&self.task_id_for_display),
                    format!("error fetching from cache: {e}"),
                ));
            }
        }

        // Commands in a serial group run one at a time: their tools hold
        // global locks (e.g. Cargo's build directory), so concurrent
        // processes cannot make progress and just emit "waiting for file
        // lock" noise. The guard is held until the process exits.
        let _serial_group_guard = match self.cmd.serial_group_name() {
            Some(group) => Some(serial_group_lock(group).lock_owned().await),
            None => None,
        };

        let mut cmd = self.cmd.clone();
        let compiler_cache = self.task_cache.compiler_cache(|| cmd.clone().into()).await;
        if let Some(cache) = &compiler_cache {
            cmd.envs(cache.environment());
        }

        task_handle.started(self.task_cache.output_logs());

        let mut cargo_filter_fallback_reason = None;
        if let Some(filter) = &self.cargo_test_execution_filter {
            match crate::cargo_test::prepare_filtered_execution(
                &cmd,
                filter,
                &self.manager,
                self.managed_environment.as_ref(),
                &self.task_id,
                &self.task_id_for_display,
            )
            .await?
            {
                crate::cargo_test::PrepareOutcome::Ready(prepared) => {
                    let step_outcome = {
                        let shared_handle = Mutex::new(&mut *task_handle);
                        let writer = SharedTaskWriter(&shared_handle);
                        let mut stdout_writer =
                            self.task_cache.output_writer(writer).inspect_err(|_| {
                                self.record_error(TrackedErrors::FailedToCaptureOutputs);
                            })?;
                        let offer_stdin = |stdin: Box<dyn Write + Send>| {
                            let handle = shared_handle
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner());
                            handle.offer_stdin(stdin)
                        };
                        let result = crate::cargo_test::execute_filtered(
                            *prepared,
                            &cmd,
                            filter,
                            &self.manager,
                            self.managed_environment.as_ref(),
                            &self.task_id,
                            &self.task_id_for_display,
                            self.takes_input,
                            Some(&offer_stdin),
                            &mut stdout_writer,
                        )
                        .await?;
                        if let Err(e) = stdout_writer.flush() {
                            turborepo_log::error(
                                turborepo_log::Source::turbo(turborepo_log::Subsystem::Logs),
                                format!("error flushing logs: {e}"),
                            )
                            .emit();
                        }
                        result
                    };
                    return match step_outcome {
                        crate::cargo_test::StepOutcome::Success => {
                            if let Some(cache) = compiler_cache {
                                cache.finish(&mut self.task_cache);
                            }
                            Ok(ExecOutcome::Success(SuccessOutcome::Run))
                        }
                        crate::cargo_test::StepOutcome::Canceled(reason) => {
                            Ok(ExecOutcome::Canceled(reason))
                        }
                        crate::cargo_test::StepOutcome::SpawnError(e) => {
                            task_handle.emit(turborepo_log::LogEvent::new(
                                turborepo_log::Level::Error,
                                turborepo_log::Source::task(&self.task_id_for_display),
                                format!("command finished with error: {e}"),
                            ));
                            let error_string = e.to_string();
                            errors.push(TaskError::from_spawn(self.task_id_for_display.clone(), e));
                            Ok(ExecOutcome::Task {
                                exit_code: None,
                                message: error_string,
                            })
                        }
                        crate::cargo_test::StepOutcome::Failed {
                            exit,
                            label,
                            is_closing,
                        } => Ok(self.finish_child_exit(
                            exit,
                            &label,
                            is_closing,
                            compiler_cache,
                            task_handle,
                            errors,
                        )),
                    };
                }
                crate::cargo_test::PrepareOutcome::Fallback(reason) => {
                    cargo_filter_fallback_reason = Some(reason);
                }
                crate::cargo_test::PrepareOutcome::Canceled(reason) => {
                    return Ok(ExecOutcome::Canceled(reason));
                }
            }
        }

        if let Some(tools) = &self.managed_environment {
            tools.revalidate().map_err(InternalError::ManagedTools)?;
        }
        let mut process =
            match self
                .manager
                .spawn(cmd, Duration::from_millis(500), self.task_id.clone())
            {
                Some(Ok(child)) => child,
                Some(Err(e)) => {
                    task_handle.emit(turborepo_log::LogEvent::new(
                        turborepo_log::Level::Error,
                        turborepo_log::Source::task(&self.task_id_for_display),
                        format!("command finished with error: {e}"),
                    ));
                    let error_string = e.to_string();
                    errors.push(TaskError::from_spawn(self.task_id_for_display.clone(), e));
                    return Ok(ExecOutcome::Task {
                        exit_code: None,
                        message: error_string,
                    });
                }
                None => {
                    return Ok(ExecOutcome::Canceled(CancelReason::Shutdown));
                }
            };

        // For persistent/interactive tasks, keep stdin alive so tools like
        // Vite that exit on EOF don't terminate prematurely.
        //
        // Offer writable stdin to the sinks (for example, a connected TUI). If
        // no sink takes ownership, hold it in a guard until the process exits.
        let _stdin_guard = if self.takes_input {
            match process.take_stdin() {
                Some(ChildStdin::Writable(stdin)) => {
                    task_handle.offer_stdin(stdin).map(ChildStdin::Writable)
                }
                Some(stdin) => Some(stdin),
                None => None,
            }
        } else {
            None
        };

        // Close piped stdin for non-interactive tasks so tools that read stdin
        // before starting don't hang. In PTY mode, keep stdin open without
        // forwarding input: EOF on a PTY is observable and can shut down tools
        // that treat it as a terminal/session close signal.
        let _non_interactive_stdin_guard = if !self.takes_input {
            if self.manager.use_pty() {
                process.take_stdin()
            } else if !self.manager.closing_stdin_ends_process() {
                process.stdin();
                None
            } else {
                None
            }
        } else {
            None
        };

        let exit_status = {
            let writer = task_handle.writer(turborepo_log::OutputChannel::Stdout);
            let mut stdout_writer = self.task_cache.output_writer(writer).inspect_err(|_| {
                self.record_error(TrackedErrors::FailedToCaptureOutputs);
            })?;
            if let Some(reason) = cargo_filter_fallback_reason {
                let _ = writeln!(
                    stdout_writer,
                    "affected tests: {} could not apply test execution filter ({reason}); running \
                     original Cargo command",
                    self.task_id,
                );
            }

            let mut exit_observer = process.clone();
            let log =
                turborepo_log::log(turborepo_log::Source::turbo(turborepo_log::Subsystem::Run));
            let result = wait_for_output(
                exit_observer.wait(),
                process.wait_with_piped_outputs(&mut stdout_writer),
                || emit_output_wait_status(&log, &self.task_id_for_display),
            )
            .await;
            let status = match result {
                Ok(Some(exit_status)) => exit_status,
                Err(e) => {
                    self.record_error(TrackedErrors::FailedToPipeOutputs);
                    return Err(InternalError::Io(turbopath::IoError::new("run", e)));
                }
                Ok(None) => {
                    self.record_error(TrackedErrors::UnknownChildExit);
                    tracing::debug!("unable to determine why child exited");
                    return Err(InternalError::UnknownChildExit);
                }
            };

            if let Err(e) = stdout_writer.flush() {
                turborepo_log::error(
                    turborepo_log::Source::turbo(turborepo_log::Subsystem::Logs),
                    format!("error flushing logs: {e}"),
                )
                .emit();
            }
            status
        };
        Ok(self.finish_child_exit(
            exit_status,
            process.label(),
            process.is_closing(),
            compiler_cache,
            task_handle,
            errors,
        ))
    }

    fn finish_child_exit(
        &mut self,
        exit_status: ChildExit,
        process_label: &str,
        is_closing: bool,
        compiler_cache: Option<turborepo_run_cache::CompilerCache>,
        task_handle: &mut turborepo_log::grouping::TaskHandle,
        errors: &mut Vec<TaskError>,
    ) -> ExecOutcome {
        match exit_status {
            ChildExit::Finished(Some(0)) => {
                if let Some(cache) = compiler_cache {
                    cache.finish(&mut self.task_cache);
                }
                ExecOutcome::Success(SuccessOutcome::Run)
            }
            ChildExit::Finished(Some(code)) => {
                if let Err(e) = self.task_cache.on_error(task_handle) {
                    tracing::debug!("error reading logs: {e}");
                }
                let message = if let Some(oom_desc) = oom_description(code) {
                    format!(
                        "command {} was killed (exit code {}): {}, likely ran out of memory",
                        process_label, code, oom_desc
                    )
                } else {
                    format!("command {} exited ({})", process_label, code)
                };
                Self::emit_task_error(
                    task_handle,
                    &self.task_id_for_display,
                    self.continue_on_error,
                    &message,
                );
                errors.push(TaskError::from_execution(
                    self.task_id_for_display.clone(),
                    process_label.to_string(),
                    code,
                ));
                ExecOutcome::Task {
                    exit_code: Some(code),
                    message,
                }
            }
            ChildExit::Finished(None) | ChildExit::Failed => {
                if let Err(e) = self.task_cache.on_error(task_handle) {
                    tracing::debug!("error reading logs: {e}");
                }
                let message = format!("command {} exited unexpectedly", process_label);
                Self::emit_task_error(
                    task_handle,
                    &self.task_id_for_display,
                    self.continue_on_error,
                    &message,
                );
                errors.push(TaskError::from_execution(
                    self.task_id_for_display.clone(),
                    process_label.to_string(),
                    1,
                ));
                ExecOutcome::Task {
                    exit_code: Some(1),
                    message,
                }
            }
            ChildExit::KilledExternal => {
                const SIGKILL_EXIT_CODE: i32 = 137;
                if let Err(e) = self.task_cache.on_error(task_handle) {
                    tracing::debug!("error reading logs: {e}");
                }
                let message = format!(
                    "command {} was killed (exit code {}), likely due to running out of memory",
                    process_label, SIGKILL_EXIT_CODE
                );
                Self::emit_task_error(
                    task_handle,
                    &self.task_id_for_display,
                    self.continue_on_error,
                    &message,
                );
                errors.push(TaskError::from_execution(
                    self.task_id_for_display.clone(),
                    process_label.to_string(),
                    SIGKILL_EXIT_CODE,
                ));
                ExecOutcome::Task {
                    exit_code: Some(SIGKILL_EXIT_CODE),
                    message,
                }
            }
            ChildExit::Killed | ChildExit::Interrupted => {
                if is_closing {
                    ExecOutcome::Canceled(CancelReason::Shutdown)
                } else {
                    ExecOutcome::Canceled(CancelReason::Restarted)
                }
            }
        }
    }

    fn record_error(&self, error: TrackedErrors) {
        self.run_events.emit(RunEvent::Error {
            scope: RunErrorScope::TaskExecution {
                task: self.task_id.to_string(),
            },
            error,
        });
    }

    fn emit_task_error(
        task_handle: &mut turborepo_log::grouping::TaskHandle,
        task_id: &str,
        continue_on_error: ContinueMode,
        _message: &str,
    ) {
        if matches!(
            continue_on_error,
            ContinueMode::Always | ContinueMode::DependenciesSuccessful
        ) {
            task_handle.emit(turborepo_log::LogEvent::new(
                turborepo_log::Level::Warn,
                turborepo_log::Source::task(task_id),
                "command finished with error, but continuing...",
            ));
        }
    }
}

async fn validated_restore<F: std::future::Future>(
    restore: F,
    tools: Option<&dyn crate::ManagedEnvironment>,
) -> Result<F::Output, InternalError> {
    let result = restore.await;
    if let Some(tools) = tools {
        tools.revalidate().map_err(InternalError::ManagedTools)?;
    }
    Ok(result)
}

fn stop_execution_for_task_error(continue_on_error: ContinueMode) -> Result<(), StopExecution> {
    match continue_on_error {
        ContinueMode::Always => Ok(()),
        ContinueMode::DependenciesSuccessful => Err(StopExecution::DependentTasks),
        ContinueMode::Never => Err(StopExecution::AllTasks),
    }
}

/// What a finished execution means for the run, decided before any effect
/// runs.
pub(crate) struct CompletionPlan<'a> {
    task_result: turborepo_log::TaskResult,
    pub(crate) stop: Result<(), StopExecution>,
    save_outputs: bool,
    effect: CompletionEffect<'a>,
}

enum CompletionEffect<'a> {
    CacheHit,
    Succeeded,
    Failed {
        exit_code: Option<i32>,
        message: &'a str,
        stop_processes: bool,
    },
    Canceled {
        stop_processes: bool,
    },
}

impl<'a> CompletionPlan<'a> {
    pub(crate) fn new(
        result: &'a Result<ExecOutcome, InternalError>,
        continue_on_error: ContinueMode,
    ) -> Self {
        match result {
            Ok(ExecOutcome::Success(SuccessOutcome::CacheHit)) => Self {
                task_result: turborepo_log::TaskResult::CacheHit,
                stop: Ok(()),
                save_outputs: false,
                effect: CompletionEffect::CacheHit,
            },
            Ok(ExecOutcome::Success(SuccessOutcome::Run)) => Self {
                task_result: turborepo_log::TaskResult::Success,
                stop: Ok(()),
                save_outputs: true,
                effect: CompletionEffect::Succeeded,
            },
            Ok(ExecOutcome::Success(SuccessOutcome::RunOutputError)) => Self {
                task_result: turborepo_log::TaskResult::Success,
                stop: Ok(()),
                save_outputs: false,
                effect: CompletionEffect::Succeeded,
            },
            Ok(ExecOutcome::Task { exit_code, message }) => Self {
                task_result: turborepo_log::TaskResult::Failure,
                stop: stop_execution_for_task_error(continue_on_error),
                save_outputs: false,
                effect: CompletionEffect::Failed {
                    exit_code: *exit_code,
                    message,
                    stop_processes: matches!(continue_on_error, ContinueMode::Never),
                },
            },
            Ok(ExecOutcome::Canceled(CancelReason::Shutdown)) | Err(_) => Self {
                task_result: turborepo_log::TaskResult::Success,
                stop: Err(StopExecution::AllTasks),
                save_outputs: false,
                effect: CompletionEffect::Canceled {
                    stop_processes: true,
                },
            },
            Ok(ExecOutcome::Canceled(CancelReason::Restarted)) => Self {
                task_result: turborepo_log::TaskResult::Success,
                stop: Err(StopExecution::DependentTasks),
                save_outputs: false,
                effect: CompletionEffect::Canceled {
                    stop_processes: false,
                },
            },
        }
    }

    #[cfg(test)]
    pub(crate) fn stops_processes(&self) -> bool {
        matches!(
            self.effect,
            CompletionEffect::Failed {
                stop_processes: true,
                ..
            } | CompletionEffect::Canceled {
                stop_processes: true,
            }
        )
    }
}

/// Execution context for dry runs.
///
/// A simplified executor for dry run mode that only checks cache status.
pub struct DryRunExecutor {
    pub task_id: TaskId<'static>,
    pub task_cache: TaskCache,
}

impl DryRunExecutor {
    #[tracing::instrument(skip_all, fields(task = %self.task_id))]
    pub async fn execute_dry_run(&self, run_events: &turborepo_log::RunEventSender) -> TaskOutcome {
        let mut record = CacheRecord::default();
        if let Ok(Some(status)) = self.task_cache.exists().await {
            record.hit = Some(status);
        }
        run_events.emit(turborepo_log::RunEvent::TaskFinished {
            task: self.task_id.to_string(),
            outcome: turborepo_log::TaskOutcome::DryRun,
        });
        TaskOutcome {
            task_id: self.task_id.clone(),
            result: TaskOutcomeResult::DryRun,
            cache: record,
            execution: None,
            errors: Vec::new(),
            warnings: Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use tokio::sync::oneshot;

    use super::*;
    use crate::ManagedEnvironment;

    fn stop_callback(
        callback: oneshot::Sender<Result<(), StopExecution>>,
    ) -> impl FnOnce(Result<(), StopExecution>) {
        move |result| {
            callback.send(result).ok();
        }
    }

    struct FileGeneration(std::path::PathBuf);
    impl crate::ManagedEnvironment for FileGeneration {
        fn revalidate(&self) -> Result<EnvironmentVariableMap, ManagedError> {
            match std::fs::read(&self.0) {
                Ok(bytes) if bytes == b"selected generation" => {
                    Ok(EnvironmentVariableMap::default())
                }
                _ => Err(ManagedError::GenerationChanged),
            }
        }
        fn cache_identity(&self) -> &str {
            "selected-snapshot"
        }
    }

    #[tokio::test]
    async fn delayed_cache_hit_rejects_ordinary_source_or_setup_generation_changes() {
        for remove in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("generation");
            std::fs::write(&path, b"selected generation").unwrap();
            let tools = FileGeneration(path.clone());
            tools.revalidate().unwrap();
            let (started, waiting) = oneshot::channel();
            let (resume, resumed) = oneshot::channel();
            let restore = async {
                started.send(()).unwrap();
                resumed.await.unwrap();
                Some("cache hit")
            };
            let edit = async {
                waiting.await.unwrap();
                if remove {
                    std::fs::remove_file(path).unwrap();
                } else {
                    std::fs::write(path, b"new setup generation").unwrap();
                }
                resume.send(()).unwrap();
            };
            let (result, ()) = tokio::join!(validated_restore(restore, Some(&tools)), edit);
            assert!(result.unwrap_err().to_string().contains("turbo setup"));
        }
    }

    #[tokio::test]
    async fn unchanged_and_unconfigured_cache_hits_preserve_results() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("generation");
        std::fs::write(&path, b"selected generation").unwrap();
        let tools = FileGeneration(path);
        assert_eq!(
            validated_restore(async { Some("hit") }, Some(&tools))
                .await
                .unwrap(),
            Some("hit")
        );
        assert_eq!(
            validated_restore(async { Some("hit") }, None)
                .await
                .unwrap(),
            Some("hit")
        );
        assert_eq!(
            validated_restore(async { None::<()> }, None).await.unwrap(),
            None
        );
    }

    async fn assert_pending<F: Future>(mut future: std::pin::Pin<&mut F>) {
        std::future::poll_fn(|cx| {
            assert!(future.as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
    }

    #[tokio::test(start_paused = true)]
    async fn held_open_output_reports_once_without_ending_the_wait() {
        let (collector, logger) = turborepo_log::sinks::collector::CollectorSink::with_logger();
        let log = logger.handle(turborepo_log::Source::turbo(turborepo_log::Subsystem::Run));
        let (exit_tx, exit_rx) = oneshot::channel();
        let (output_tx, output_rx) = oneshot::channel();
        let wait = wait_for_output(
            async { exit_rx.await.unwrap() },
            async { output_rx.await.unwrap() },
            || emit_output_wait_status(&log, "docs#typecheck"),
        );
        tokio::pin!(wait);
        assert_pending(wait.as_mut()).await;
        tokio::time::advance(Duration::from_secs(10)).await;
        assert_pending(wait.as_mut()).await;
        assert!(collector.events().is_empty());

        let expected = Some(ChildExit::Finished(Some(42)));
        exit_tx.send(expected).unwrap();
        assert_pending(wait.as_mut()).await;
        assert!(collector.events().is_empty());
        tokio::time::advance(Duration::from_millis(4999)).await;
        assert_pending(wait.as_mut()).await;
        assert!(collector.events().is_empty());
        tokio::time::advance(Duration::from_millis(1)).await;
        assert_pending(wait.as_mut()).await;
        let events = collector.events();
        assert_eq!(events.len(), 1);
        let event = &events[0];
        assert_eq!(event.level(), turborepo_log::Level::Info);
        assert_eq!(
            event.source(),
            &turborepo_log::Source::turbo(turborepo_log::Subsystem::Run)
        );
        assert!(event.message().contains("docs#typecheck"));
        assert!(event.message().contains("stdout or stderr open"));
        for _ in 0..3 {
            tokio::time::advance(Duration::from_secs(10)).await;
            assert_pending(wait.as_mut()).await;
            assert_eq!(collector.events().len(), 1);
        }
        output_tx.send(expected).unwrap();
        assert_eq!(wait.await, expected);
    }

    #[tokio::test(start_paused = true)]
    async fn output_completion_wins_over_a_ready_status_delay() {
        let (output_tx, output_rx) = oneshot::channel();
        let wait = wait_for_output(
            std::future::ready(Some(ChildExit::Finished(Some(0)))),
            output_rx,
            || panic!("completed output should not produce a waiting diagnostic"),
        );
        tokio::pin!(wait);
        assert_pending(wait.as_mut()).await;
        output_tx.send(()).unwrap();
        tokio::time::advance(OUTPUT_WAIT_STATUS_DELAY).await;
        assert_eq!(wait.await, Ok(()));
    }

    #[test]
    fn task_error_stop_signal_matches_continue_mode() {
        assert_eq!(stop_execution_for_task_error(ContinueMode::Always), Ok(()));
        assert_eq!(
            stop_execution_for_task_error(ContinueMode::DependenciesSuccessful),
            Err(StopExecution::DependentTasks)
        );
        assert_eq!(
            stop_execution_for_task_error(ContinueMode::Never),
            Err(StopExecution::AllTasks)
        );
    }

    #[test]
    fn only_successful_task_runs_save_outputs() {
        let saves = |result| CompletionPlan::new(&result, ContinueMode::Never).save_outputs;
        assert!(saves(Ok(ExecOutcome::Success(SuccessOutcome::Run))));

        for result in [
            Ok(ExecOutcome::Success(SuccessOutcome::CacheHit)),
            Ok(ExecOutcome::Success(SuccessOutcome::RunOutputError)),
            Ok(ExecOutcome::Task {
                exit_code: Some(1),
                message: "failed".to_string(),
            }),
            Ok(ExecOutcome::Canceled(CancelReason::Shutdown)),
            Ok(ExecOutcome::Canceled(CancelReason::Restarted)),
            Err(InternalError::UnknownChildExit),
        ] {
            assert!(!saves(result));
        }
    }

    #[tokio::test]
    async fn task_errors_emit_one_run_event_per_handle() {
        struct Capture(std::sync::Mutex<Vec<turborepo_log::RunEvent>>);
        impl turborepo_log::LogSink for Capture {
            fn emit(&self, _event: &turborepo_log::LogEvent) {}
            fn run_event(&self, event: &turborepo_log::RunEvent) {
                self.0.lock().unwrap().push(event.clone());
            }
        }
        let tmp = tempfile::tempdir().unwrap();
        let repo_root = turbopath::AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
        let (_cache, task_cache) = build_task_cache(
            &repo_root,
            "build",
            "hash-errors",
            turborepo_types::OutputLogsMode::Full,
        )
        .await;
        let capture = Arc::new(Capture(std::sync::Mutex::new(Vec::new())));
        let run_events = RunEventSender::new(Arc::new(turborepo_log::Logger::new(vec![Box::new(
            capture.clone(),
        )])));
        let mut executor = make_executor(
            "build",
            "hash-errors",
            node_command(&repo_root, "process.exit(0)"),
            ProcessManager::new(false, false),
            false,
            task_cache,
        );
        executor.run_events = run_events;
        executor.record_error(TrackedErrors::FailedToPipeOutputs);

        let events = capture.0.lock().unwrap().clone();
        let [RunEvent::Error { scope, error }] = events.as_slice() else {
            panic!("expected one error event, got {events:?}");
        };
        assert_eq!(*error, TrackedErrors::FailedToPipeOutputs);
        assert_eq!(
            scope,
            &RunErrorScope::TaskExecution {
                task: "//#build".to_string()
            }
        );
    }

    #[test]
    fn task_result_matches_execution_outcome() {
        let task_result = |result| CompletionPlan::new(&result, ContinueMode::Never).task_result;
        assert_eq!(
            task_result(Ok(ExecOutcome::Success(SuccessOutcome::Run))),
            turborepo_log::TaskResult::Success
        );
        assert_eq!(
            task_result(Ok(ExecOutcome::Success(SuccessOutcome::RunOutputError))),
            turborepo_log::TaskResult::Success
        );
        assert_eq!(
            task_result(Ok(ExecOutcome::Success(SuccessOutcome::CacheHit))),
            turborepo_log::TaskResult::CacheHit
        );
        assert_eq!(
            task_result(Ok(ExecOutcome::Task {
                exit_code: Some(1),
                message: "failed".to_string(),
            })),
            turborepo_log::TaskResult::Failure
        );
        assert_eq!(
            task_result(Ok(ExecOutcome::Canceled(CancelReason::Shutdown))),
            turborepo_log::TaskResult::Success
        );
        assert_eq!(
            task_result(Ok(ExecOutcome::Canceled(CancelReason::Restarted))),
            turborepo_log::TaskResult::Success
        );
        assert_eq!(
            task_result(Err(InternalError::UnknownChildExit)),
            turborepo_log::TaskResult::Success
        );
    }

    #[test]
    fn cancellation_plan_matches_cancel_reason() {
        let shutdown = CompletionPlan::new(
            &Ok(ExecOutcome::Canceled(CancelReason::Shutdown)),
            ContinueMode::Never,
        );
        assert_eq!(shutdown.stop, Err(StopExecution::AllTasks));
        assert!(matches!(
            shutdown.effect,
            CompletionEffect::Canceled {
                stop_processes: true
            }
        ));

        let restarted = CompletionPlan::new(
            &Ok(ExecOutcome::Canceled(CancelReason::Restarted)),
            ContinueMode::Never,
        );
        assert_eq!(restarted.stop, Err(StopExecution::DependentTasks));
        assert!(matches!(
            restarted.effect,
            CompletionEffect::Canceled {
                stop_processes: false
            }
        ));

        let error = CompletionPlan::new(&Err(InternalError::UnknownChildExit), ContinueMode::Never);
        assert_eq!(error.stop, Err(StopExecution::AllTasks));
        assert!(matches!(
            error.effect,
            CompletionEffect::Canceled {
                stop_processes: true
            }
        ));
    }

    #[derive(Clone, Copy, Default)]
    struct TestTaskAccess;

    impl TaskHook for TestTaskAccess {
        fn is_enabled(&self) -> bool {
            false
        }

        fn get_env_var(&self, _task_hash: &str) -> (String, turbopath::AbsoluteSystemPathBuf) {
            (String::new(), turbopath::AbsoluteSystemPathBuf::default())
        }

        fn can_cache(&self, _task_hash: &str, _task_id: &str) -> Option<bool> {
            None
        }

        fn save(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
            Box::pin(async {})
        }
    }

    #[derive(Debug, PartialEq, Eq)]
    enum RecordedCall {
        TaskEvent(turborepo_log::TaskEvent),
        BeginGroup(String, bool),
        Output(String, String),
        EndGroup(String, bool),
        Log(String),
        StdinOffered(String),
    }

    enum StdinPolicy {
        Return,
        ClaimAndWrite(&'static [u8]),
    }

    struct OrderedTestSink {
        calls: Mutex<Vec<RecordedCall>>,
        stdin_policy: StdinPolicy,
        claimed_stdin: Mutex<Vec<Box<dyn std::io::Write + Send>>>,
        output_notify: Option<(String, Arc<tokio::sync::Notify>)>,
    }

    impl OrderedTestSink {
        fn new(stdin_policy: StdinPolicy) -> Arc<Self> {
            Arc::new(Self {
                calls: Mutex::new(Vec::new()),
                stdin_policy,
                claimed_stdin: Mutex::new(Vec::new()),
                output_notify: None,
            })
        }

        fn with_output_notify(
            stdin_policy: StdinPolicy,
            needle: &str,
        ) -> (Arc<Self>, Arc<tokio::sync::Notify>) {
            let notify = Arc::new(tokio::sync::Notify::new());
            let sink = Arc::new(Self {
                calls: Mutex::new(Vec::new()),
                stdin_policy,
                claimed_stdin: Mutex::new(Vec::new()),
                output_notify: Some((needle.to_string(), notify.clone())),
            });
            (sink, notify)
        }

        fn snapshot(&self) -> Vec<RecordedCall> {
            self.calls
                .lock()
                .unwrap()
                .iter()
                .map(|c| match c {
                    RecordedCall::TaskEvent(e) => RecordedCall::TaskEvent(e.clone()),
                    RecordedCall::BeginGroup(t, err) => RecordedCall::BeginGroup(t.clone(), *err),
                    RecordedCall::Output(t, s) => RecordedCall::Output(t.clone(), s.clone()),
                    RecordedCall::EndGroup(t, err) => RecordedCall::EndGroup(t.clone(), *err),
                    RecordedCall::Log(m) => RecordedCall::Log(m.clone()),
                    RecordedCall::StdinOffered(t) => RecordedCall::StdinOffered(t.clone()),
                })
                .collect()
        }
    }

    impl turborepo_log::LogSink for OrderedTestSink {
        fn emit(&self, event: &turborepo_log::LogEvent) {
            self.calls
                .lock()
                .unwrap()
                .push(RecordedCall::Log(event.message().to_string()));
        }

        fn task_output(&self, task: &str, _channel: turborepo_log::OutputChannel, bytes: &[u8]) {
            let text = String::from_utf8_lossy(bytes).into_owned();
            let should_notify = self
                .output_notify
                .as_ref()
                .is_some_and(|(needle, _)| text.contains(needle));
            self.calls
                .lock()
                .unwrap()
                .push(RecordedCall::Output(task.to_string(), text));
            if should_notify && let Some((_, notify)) = &self.output_notify {
                notify.notify_waiters();
            }
        }

        fn task_event(&self, event: &turborepo_log::TaskEvent) {
            self.calls
                .lock()
                .unwrap()
                .push(RecordedCall::TaskEvent(event.clone()));
        }

        fn offer_stdin(
            &self,
            task: &str,
            mut stdin: Box<dyn std::io::Write + Send>,
        ) -> Option<Box<dyn std::io::Write + Send>> {
            self.calls
                .lock()
                .unwrap()
                .push(RecordedCall::StdinOffered(task.to_string()));
            match self.stdin_policy {
                StdinPolicy::Return => Some(stdin),
                StdinPolicy::ClaimAndWrite(bytes) => {
                    stdin.write_all(bytes).unwrap();
                    stdin.flush().unwrap();
                    self.claimed_stdin.lock().unwrap().push(stdin);
                    None
                }
            }
        }

        fn begin_task_group(&self, task: &str, is_error: bool) {
            self.calls
                .lock()
                .unwrap()
                .push(RecordedCall::BeginGroup(task.to_string(), is_error));
        }

        fn end_task_group(&self, task: &str, is_error: bool) {
            self.calls
                .lock()
                .unwrap()
                .push(RecordedCall::EndGroup(task.to_string(), is_error));
        }
    }

    fn log_collector() -> &'static Arc<turborepo_log::sinks::collector::CollectorSink> {
        use std::sync::OnceLock;

        use turborepo_log::sinks::collector::CollectorSink;

        static COLLECTOR: OnceLock<Arc<CollectorSink>> = OnceLock::new();
        COLLECTOR.get_or_init(|| {
            let collector = Arc::new(CollectorSink::new());
            let _ = turborepo_log::init(turborepo_log::Logger::new(vec![Box::new(
                collector.clone(),
            )]));
            collector
        })
    }

    async fn build_task_cache(
        repo_root: &turbopath::AbsoluteSystemPathBuf,
        task: &str,
        hash: &str,
        output_logs: turborepo_types::OutputLogsMode,
    ) -> (turborepo_cache::AsyncCache, TaskCache) {
        let definition = turborepo_types::TaskDefinition {
            cache: true,
            output_logs,
            ..Default::default()
        };
        build_task_cache_with_definition(repo_root, task, hash, definition).await
    }

    async fn build_task_cache_with_definition(
        repo_root: &turbopath::AbsoluteSystemPathBuf,
        task: &str,
        hash: &str,
        definition: turborepo_types::TaskDefinition,
    ) -> (turborepo_cache::AsyncCache, TaskCache) {
        std::fs::write(
            repo_root.join_component("package.json").as_std_path(),
            r#"{"name":"root","packageManager":"npm@10.0.0"}"#,
        )
        .unwrap();
        let pkg_json = turborepo_repository::package_json::PackageJson::load(
            &repo_root.join_component("package.json"),
        )
        .unwrap();
        let graph = turborepo_javascript::graph_builder(repo_root, pkg_json)
            .build()
            .await
            .unwrap();
        let cache_dir = repo_root.join_components(&[".turbo", "cache"]);
        let cache_opts = turborepo_cache::CacheOpts {
            cache_dir: cache_dir.to_string().into(),
            cache: turborepo_cache::CacheConfig {
                local: turborepo_cache::CacheActions {
                    read: true,
                    write: true,
                },
                remote: turborepo_cache::CacheActions {
                    read: false,
                    write: false,
                },
            },
            workers: 1,
            remote_cache_opts: None,
            cache_max_age: None,
            cache_max_size: None,
        };
        let async_cache =
            turborepo_cache::AsyncCache::new(&cache_opts, repo_root, None, None).unwrap();
        let scm_state = turborepo_scm::LazyGitState::new();
        scm_state.resolve(None);
        let run_cache = Arc::new(turborepo_run_cache::RunCache::new(
            async_cache.clone(),
            repo_root,
            turborepo_types::RunCacheOpts::default(),
            &cache_opts,
            None,
            turborepo_style::ColorConfig::new(false),
            false,
            scm_state,
            RunEventSender::new(Arc::new(turborepo_log::Logger::new(vec![]))),
        ));
        let task_cache = run_cache
            .task_cache(turborepo_run_cache::TaskCacheContext {
                task_definition: &definition,
                package_context: &graph
                    .package_task_context(&turborepo_repository::package_graph::PackageName::Root)
                    .unwrap(),
                task_id: TaskId::new("//", task).into_owned(),
                hash,
            })
            .unwrap();
        (async_cache, task_cache)
    }

    fn node_command(repo_root: &turbopath::AbsoluteSystemPathBuf, script: &str) -> Command {
        let mut cmd = Command::new("node");
        cmd.args(["-e", script])
            .current_dir(repo_root.clone())
            .open_stdin();
        cmd
    }

    fn make_executor(
        task: &str,
        hash: &str,
        cmd: Command,
        manager: ProcessManager,
        takes_input: bool,
        task_cache: TaskCache,
    ) -> TaskExecutor {
        TaskExecutor {
            task_id: TaskId::new("//", task).into_owned(),
            task_id_for_display: task.to_string(),
            task_hash: hash.to_string(),
            cmd,
            cargo_test_execution_filter: None,
            execution_env: EnvironmentVariableMap::default(),
            manager,
            managed_environment: None,
            takes_input,
            continue_on_error: ContinueMode::Never,
            task_cache,
            task_hook: Arc::new(TestTaskAccess),
            platform_env: PlatformEnv::default(),
            run_events: RunEventSender::new(Arc::new(turborepo_log::Logger::new(vec![]))),
        }
    }

    #[tokio::test]
    async fn execute_emits_ordered_lifecycle_and_output_in_passthrough_and_grouped_modes() {
        for mode in [
            turborepo_log::grouping::GroupingMode::Passthrough,
            turborepo_log::grouping::GroupingMode::Grouped,
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let repo_root = turbopath::AbsoluteSystemPathBuf::try_from(tmp.path())
                .unwrap()
                .to_realpath()
                .unwrap();
            let (_async_cache, task_cache) = build_task_cache(
                &repo_root,
                "build",
                "hash-order",
                turborepo_types::OutputLogsMode::Full,
            )
            .await;

            let sink = OrderedTestSink::new(StdinPolicy::Return);
            let logger = Arc::new(turborepo_log::Logger::new(vec![Box::new(sink.clone())]));
            let grouping = turborepo_log::grouping::GroupingLayer::new(logger, mode);
            let handle = grouping.task_with_label("//#build", "build");

            let manager = ProcessManager::new(false, false);
            let mut executor = make_executor(
                "build",
                "hash-order",
                node_command(&repo_root, "process.stdout.write('hello-exec\\n')"),
                manager.clone(),
                false,
                task_cache,
            );
            let (cb_tx, cb_rx) = oneshot::channel();

            executor
                .execute(
                    None,
                    TaskTracker::noop(TaskId::new("//", "build").into_owned()),
                    handle,
                    stop_callback(cb_tx),
                )
                .await
                .unwrap();
            assert_eq!(cb_rx.await.unwrap(), Ok(()));

            let calls = sink.snapshot();
            let cache_status_pos = calls
                .iter()
                .position(|c| {
                    matches!(
                        c,
                        RecordedCall::TaskEvent(turborepo_log::TaskEvent::CacheStatus {
                            task,
                            result: turborepo_log::CacheOutcome::Miss,
                            output_logs: turborepo_log::OutputLogs::Full,
                            ..
                        }) if task == "//#build"
                    )
                })
                .expect("expected CacheStatus(Miss)");
            let started_pos = calls
                .iter()
                .position(|c| {
                    matches!(
                        c,
                        RecordedCall::TaskEvent(turborepo_log::TaskEvent::Started {
                            task,
                            output_logs: turborepo_log::OutputLogs::Full,
                        }) if task == "//#build"
                    )
                })
                .expect("expected Started");
            let output_pos = calls
                .iter()
                .position(|c| {
                    matches!(c, RecordedCall::Output(task, text) if task == "//#build" && text.contains("hello-exec"))
                })
                .expect("expected process output");
            let finished_pos = calls
                .iter()
                .position(|c| {
                    matches!(
                        c,
                        RecordedCall::TaskEvent(turborepo_log::TaskEvent::Finished {
                            task,
                            result: turborepo_log::TaskResult::Success,
                        }) if task == "//#build"
                    )
                })
                .expect("expected Finished(Success)");

            assert!(cache_status_pos < started_pos);
            assert!(started_pos < output_pos);
            assert!(output_pos < finished_pos);

            if mode == turborepo_log::grouping::GroupingMode::Grouped {
                let begin_pos = calls
                    .iter()
                    .position(
                        |c| matches!(c, RecordedCall::BeginGroup(label, false) if label == "build"),
                    )
                    .expect("expected BeginGroup");
                let end_pos = calls
                    .iter()
                    .position(
                        |c| matches!(c, RecordedCall::EndGroup(label, false) if label == "build"),
                    )
                    .expect("expected EndGroup");
                assert!(started_pos < begin_pos);
                assert!(begin_pos < output_pos);
                assert!(output_pos < end_pos);
                assert!(end_pos < finished_pos);
            }
        }
    }

    #[tokio::test]
    async fn cache_save_failure_emits_one_log_event() {
        let collector = log_collector();
        let tmp = tempfile::tempdir().unwrap();
        let repo_root = turbopath::AbsoluteSystemPathBuf::try_from(tmp.path())
            .unwrap()
            .to_realpath()
            .unwrap();
        let definition = turborepo_types::TaskDefinition {
            cache: true,
            output_logs: turborepo_types::OutputLogsMode::Full,
            outputs: turborepo_types::TaskOutputs {
                inclusions: vec!["[".to_string()],
                exclusions: Vec::new(),
            },
            ..Default::default()
        };
        let (_async_cache, task_cache) =
            build_task_cache_with_definition(&repo_root, "build", "hash-bad-glob", definition)
                .await;

        let sink = OrderedTestSink::new(StdinPolicy::Return);
        let logger = Arc::new(turborepo_log::Logger::new(vec![Box::new(sink)]));
        let grouping = turborepo_log::grouping::GroupingLayer::new(
            logger,
            turborepo_log::grouping::GroupingMode::Passthrough,
        );
        let mut executor = make_executor(
            "build",
            "hash-bad-glob",
            node_command(&repo_root, ""),
            ProcessManager::new(false, false),
            false,
            task_cache,
        );
        let (cb_tx, cb_rx) = oneshot::channel();

        executor
            .execute(
                None,
                TaskTracker::noop(TaskId::new("//", "build").into_owned()),
                grouping.task("//#build"),
                stop_callback(cb_tx),
            )
            .await
            .unwrap();
        assert_eq!(cb_rx.await.unwrap(), Ok(()));

        let events = collector.events();
        let errors: Vec<_> = events
            .iter()
            .filter(|event| event.message().starts_with("error caching output:"))
            .collect();
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].level(), turborepo_log::Level::Error);
        assert_eq!(
            errors[0].source(),
            &turborepo_log::Source::turbo(turborepo_log::Subsystem::Cache)
        );
    }

    #[tokio::test]
    async fn execute_cache_hit_finishes_without_starting() {
        let tmp = tempfile::tempdir().unwrap();
        let repo_root = turbopath::AbsoluteSystemPathBuf::try_from(tmp.path())
            .unwrap()
            .to_realpath()
            .unwrap();

        let (first_async_cache, first_cache) = build_task_cache(
            &repo_root,
            "build",
            "hash-cached",
            turborepo_types::OutputLogsMode::Full,
        )
        .await;
        let first_sink = OrderedTestSink::new(StdinPolicy::Return);
        let first_logger = Arc::new(turborepo_log::Logger::new(vec![Box::new(first_sink)]));
        let first_grouping = turborepo_log::grouping::GroupingLayer::new(
            first_logger,
            turborepo_log::grouping::GroupingMode::Passthrough,
        );
        let mut first_exec = make_executor(
            "build",
            "hash-cached",
            node_command(&repo_root, "process.stdout.write('cached-line\\n')"),
            ProcessManager::new(false, false),
            false,
            first_cache,
        );
        let (cb_tx, cb_rx) = oneshot::channel();
        first_exec
            .execute(
                None,
                TaskTracker::noop(TaskId::new("//", "build").into_owned()),
                first_grouping.task("//#build"),
                stop_callback(cb_tx),
            )
            .await
            .unwrap();
        assert_eq!(cb_rx.await.unwrap(), Ok(()));
        first_async_cache.wait().await.unwrap();

        let (_second_async_cache, second_cache) = build_task_cache(
            &repo_root,
            "build",
            "hash-cached",
            turborepo_types::OutputLogsMode::Full,
        )
        .await;
        let second_sink = OrderedTestSink::new(StdinPolicy::Return);
        let second_logger = Arc::new(turborepo_log::Logger::new(vec![Box::new(
            second_sink.clone(),
        )]));
        let second_grouping = turborepo_log::grouping::GroupingLayer::new(
            second_logger,
            turborepo_log::grouping::GroupingMode::Grouped,
        );
        let mut second_exec = make_executor(
            "build",
            "hash-cached",
            node_command(&repo_root, "process.exit(99)"),
            ProcessManager::new(false, false),
            false,
            second_cache,
        );
        let (cb_tx, cb_rx) = oneshot::channel();
        let outcome = second_exec
            .execute(
                None,
                TaskTracker::noop(TaskId::new("//", "build").into_owned()),
                second_grouping.task_with_label("//#build", "build"),
                stop_callback(cb_tx),
            )
            .await
            .unwrap();
        assert!(outcome.cache.hit.is_some());
        assert_eq!(cb_rx.await.unwrap(), Ok(()));

        let calls = second_sink.snapshot();
        assert!(
            !calls.iter().any(|c| matches!(
                c,
                RecordedCall::TaskEvent(turborepo_log::TaskEvent::Started { .. })
            )),
            "cache hits must finish without emitting Started"
        );
        let hit_pos = calls
            .iter()
            .position(|c| {
                matches!(
                    c,
                    RecordedCall::TaskEvent(turborepo_log::TaskEvent::CacheStatus {
                        task,
                        result: turborepo_log::CacheOutcome::Hit,
                        ..
                    }) if task == "//#build"
                )
            })
            .expect("expected CacheStatus(Hit)");
        let replayed_pos = calls
            .iter()
            .position(|c| {
                matches!(c, RecordedCall::Output(task, text) if task == "//#build" && text.contains("cached-line"))
            })
            .expect("expected replayed cached output");
        let finished_pos = calls
            .iter()
            .position(|c| {
                matches!(
                    c,
                    RecordedCall::TaskEvent(turborepo_log::TaskEvent::Finished {
                        task,
                        result: turborepo_log::TaskResult::CacheHit,
                    }) if task == "//#build"
                )
            })
            .expect("expected Finished(CacheHit)");
        assert!(hit_pos < replayed_pos);
        assert!(replayed_pos < finished_pos);
    }

    #[tokio::test]
    async fn execute_failure_flushes_error_group_before_finished_failure() {
        let tmp = tempfile::tempdir().unwrap();
        let repo_root = turbopath::AbsoluteSystemPathBuf::try_from(tmp.path())
            .unwrap()
            .to_realpath()
            .unwrap();
        let (_async_cache, task_cache) = build_task_cache(
            &repo_root,
            "test",
            "hash-fail",
            turborepo_types::OutputLogsMode::Full,
        )
        .await;

        let sink = OrderedTestSink::new(StdinPolicy::Return);
        let logger = Arc::new(turborepo_log::Logger::new(vec![Box::new(sink.clone())]));
        let grouping = turborepo_log::grouping::GroupingLayer::new(
            logger,
            turborepo_log::grouping::GroupingMode::Grouped,
        );
        let mut executor = make_executor(
            "test",
            "hash-fail",
            node_command(
                &repo_root,
                "process.stdout.write('boom\\n'); process.exit(2)",
            ),
            ProcessManager::new(false, false),
            false,
            task_cache,
        );
        let (cb_tx, cb_rx) = oneshot::channel();

        let outcome = executor
            .execute(
                None,
                TaskTracker::noop(TaskId::new("//", "test").into_owned()),
                grouping.task_with_label("//#test", "test"),
                stop_callback(cb_tx),
            )
            .await
            .unwrap();
        assert_eq!(cb_rx.await.unwrap(), Err(StopExecution::AllTasks));
        assert_eq!(outcome.errors.len(), 1);
        assert_eq!(outcome.errors[0].task_id(), "test");
        assert_eq!(outcome.errors[0].exit_code(), Some(2));

        let calls = sink.snapshot();
        let begin_pos = calls
            .iter()
            .position(|c| matches!(c, RecordedCall::BeginGroup(label, true) if label == "test"))
            .expect("expected error BeginGroup");
        let output_pos = calls
            .iter()
            .position(|c| {
                matches!(c, RecordedCall::Output(task, text) if task == "//#test" && text.contains("boom"))
            })
            .expect("expected failure output");
        let end_pos = calls
            .iter()
            .position(|c| matches!(c, RecordedCall::EndGroup(label, true) if label == "test"))
            .expect("expected error EndGroup");
        let finished_pos = calls
            .iter()
            .position(|c| {
                matches!(
                    c,
                    RecordedCall::TaskEvent(turborepo_log::TaskEvent::Finished {
                        task,
                        result: turborepo_log::TaskResult::Failure,
                    }) if task == "//#test"
                )
            })
            .expect("expected Finished(Failure)");
        assert!(begin_pos < output_pos);
        assert!(output_pos < end_pos);
        assert!(end_pos < finished_pos);
    }

    #[tokio::test]
    async fn execute_cancellation_flushes_output_before_finished() {
        let tmp = tempfile::tempdir().unwrap();
        let repo_root = turbopath::AbsoluteSystemPathBuf::try_from(tmp.path())
            .unwrap()
            .to_realpath()
            .unwrap();
        let (_async_cache, task_cache) = build_task_cache(
            &repo_root,
            "dev",
            "hash-cancel",
            turborepo_types::OutputLogsMode::Full,
        )
        .await;

        let (sink, ready_notify) =
            OrderedTestSink::with_output_notify(StdinPolicy::Return, "ready-for-cancel");
        let logger = Arc::new(turborepo_log::Logger::new(vec![Box::new(sink.clone())]));
        let grouping = turborepo_log::grouping::GroupingLayer::new(
            logger,
            turborepo_log::grouping::GroupingMode::Passthrough,
        );
        let manager = ProcessManager::new(false, false);
        let mut executor = make_executor(
            "dev",
            "hash-cancel",
            node_command(
                &repo_root,
                "process.stdout.write('ready-for-cancel\\n'); setInterval(() => {}, 1000);",
            ),
            manager.clone(),
            false,
            task_cache,
        );
        let (cb_tx, cb_rx) = oneshot::channel();

        let stopper = {
            let manager = manager.clone();
            tokio::spawn(async move {
                ready_notify.notified().await;
                manager.stop().await;
            })
        };

        tokio::time::timeout(
            Duration::from_secs(10),
            executor.execute(
                None,
                TaskTracker::noop(TaskId::new("//", "dev").into_owned()),
                grouping.task("//#dev"),
                stop_callback(cb_tx),
            ),
        )
        .await
        .expect("cancelled task must terminate promptly")
        .unwrap();
        stopper.await.unwrap();

        assert_eq!(cb_rx.await.unwrap(), Err(StopExecution::AllTasks));

        let calls = sink.snapshot();
        let output_pos = calls
            .iter()
            .position(|c| {
                matches!(c, RecordedCall::Output(task, text) if task == "//#dev" && text.contains("ready-for-cancel"))
            })
            .expect("expected pre-cancellation output");
        let finished_pos = calls
            .iter()
            .position(|c| {
                matches!(
                    c,
                    RecordedCall::TaskEvent(turborepo_log::TaskEvent::Finished {
                        task,
                        result: turborepo_log::TaskResult::Success,
                    }) if task == "//#dev"
                )
            })
            .expect("expected Finished event after cancellation");
        assert!(output_pos < finished_pos);
    }

    #[tokio::test]
    async fn execute_noninteractive_piped_task_closes_stdin_without_offering_to_sinks() {
        let tmp = tempfile::tempdir().unwrap();
        let repo_root = turbopath::AbsoluteSystemPathBuf::try_from(tmp.path())
            .unwrap()
            .to_realpath()
            .unwrap();
        let (_async_cache, task_cache) = build_task_cache(
            &repo_root,
            "lint",
            "hash-noninteractive",
            turborepo_types::OutputLogsMode::Full,
        )
        .await;

        let sink = OrderedTestSink::new(StdinPolicy::Return);
        let logger = Arc::new(turborepo_log::Logger::new(vec![Box::new(sink.clone())]));
        let grouping = turborepo_log::grouping::GroupingLayer::new(
            logger,
            turborepo_log::grouping::GroupingMode::Passthrough,
        );
        let mut executor = make_executor(
            "lint",
            "hash-noninteractive",
            node_command(
                &repo_root,
                "process.stdin.resume(); process.stdin.on('end', () => { \
                 process.stdout.write('stdin-closed\\n'); });",
            ),
            ProcessManager::new(false, false),
            false,
            task_cache,
        );
        let (cb_tx, cb_rx) = oneshot::channel();

        tokio::time::timeout(
            Duration::from_secs(10),
            executor.execute(
                None,
                TaskTracker::noop(TaskId::new("//", "lint").into_owned()),
                grouping.task("//#lint"),
                stop_callback(cb_tx),
            ),
        )
        .await
        .expect("noninteractive piped task must see stdin EOF and exit")
        .unwrap();
        assert_eq!(cb_rx.await.unwrap(), Ok(()));

        let calls = sink.snapshot();
        assert!(
            !calls
                .iter()
                .any(|c| matches!(c, RecordedCall::StdinOffered(_))),
            "noninteractive tasks must not offer stdin to sinks"
        );
        assert!(calls.iter().any(|c| {
            matches!(c, RecordedCall::Output(task, text) if task == "//#lint" && text.contains("stdin-closed"))
        }));
    }

    #[cfg(not(windows))]
    #[tokio::test]
    async fn execute_offers_pty_stdin_to_sink_for_interactive_task() {
        let tmp = tempfile::tempdir().unwrap();
        let repo_root = turbopath::AbsoluteSystemPathBuf::try_from(tmp.path())
            .unwrap()
            .to_realpath()
            .unwrap();
        let (_async_cache, task_cache) = build_task_cache(
            &repo_root,
            "dev",
            "hash-stdin-claim",
            turborepo_types::OutputLogsMode::Full,
        )
        .await;

        let sink = OrderedTestSink::new(StdinPolicy::ClaimAndWrite(b"go\n"));
        let logger = Arc::new(turborepo_log::Logger::new(vec![Box::new(sink.clone())]));
        let grouping = turborepo_log::grouping::GroupingLayer::new(
            logger,
            turborepo_log::grouping::GroupingMode::Passthrough,
        );
        let manager = ProcessManager::new(true, false);
        manager.set_pty_size(24, 80);
        let mut executor = make_executor(
            "dev",
            "hash-stdin-claim",
            node_command(
                &repo_root,
                "let buf = ''; process.stdin.setEncoding('utf8'); process.stdin.on('data', (c) => \
                 { buf += c; if (buf.includes('go')) { process.stdout.write('got-input\\n'); \
                 process.exit(0); } });",
            ),
            manager,
            true,
            task_cache,
        );
        let (cb_tx, cb_rx) = oneshot::channel();

        tokio::time::timeout(
            Duration::from_secs(10),
            executor.execute(
                None,
                TaskTracker::noop(TaskId::new("//", "dev").into_owned()),
                grouping.task_with_label("//#dev", "dev"),
                stop_callback(cb_tx),
            ),
        )
        .await
        .expect("interactive child should read claimed stdin and exit")
        .unwrap();
        assert_eq!(cb_rx.await.unwrap(), Ok(()));

        let calls = sink.snapshot();
        let offered_pos = calls
            .iter()
            .position(|c| matches!(c, RecordedCall::StdinOffered(task) if task == "//#dev"))
            .expect("expected offer_stdin with canonical task id");
        let output_pos = calls
            .iter()
            .position(|c| {
                matches!(c, RecordedCall::Output(task, text) if task == "//#dev" && text.contains("got-input"))
            })
            .expect("expected output acknowledging stdin");
        let finished_pos = calls
            .iter()
            .position(|c| {
                matches!(
                    c,
                    RecordedCall::TaskEvent(turborepo_log::TaskEvent::Finished {
                        task,
                        result: turborepo_log::TaskResult::Success,
                    }) if task == "//#dev"
                )
            })
            .expect("expected Finished(Success)");
        assert!(offered_pos < output_pos);
        assert!(output_pos < finished_pos);
    }

    #[cfg(not(windows))]
    #[tokio::test]
    async fn execute_holds_returned_pty_stdin_open_when_sinks_decline() {
        let tmp = tempfile::tempdir().unwrap();
        let repo_root = turbopath::AbsoluteSystemPathBuf::try_from(tmp.path())
            .unwrap()
            .to_realpath()
            .unwrap();
        let (_async_cache, task_cache) = build_task_cache(
            &repo_root,
            "dev",
            "hash-stdin-guard",
            turborepo_types::OutputLogsMode::Full,
        )
        .await;

        let sink = OrderedTestSink::new(StdinPolicy::Return);
        let logger = Arc::new(turborepo_log::Logger::new(vec![Box::new(sink.clone())]));
        let grouping = turborepo_log::grouping::GroupingLayer::new(
            logger,
            turborepo_log::grouping::GroupingMode::Passthrough,
        );
        let manager = ProcessManager::new(true, false);
        manager.set_pty_size(24, 80);
        let mut executor = make_executor(
            "dev",
            "hash-stdin-guard",
            node_command(
                &repo_root,
                "process.stdin.resume(); process.stdin.on('end', () => { \
                 process.stdout.write('early-eof\\n'); process.exit(1); }); setTimeout(() => { \
                 process.stdout.write('stdin-stayed-open\\n'); process.exit(0); }, 200);",
            ),
            manager,
            true,
            task_cache,
        );
        let (cb_tx, cb_rx) = oneshot::channel();

        tokio::time::timeout(
            Duration::from_secs(10),
            executor.execute(
                None,
                TaskTracker::noop(TaskId::new("//", "dev").into_owned()),
                grouping.task("//#dev"),
                stop_callback(cb_tx),
            ),
        )
        .await
        .expect("persistent child should finish cleanly")
        .unwrap();
        assert_eq!(cb_rx.await.unwrap(), Ok(()));

        let calls = sink.snapshot();
        assert!(
            calls
                .iter()
                .any(|c| matches!(c, RecordedCall::StdinOffered(task) if task == "//#dev"))
        );
        assert!(calls.iter().any(|c| {
            matches!(c, RecordedCall::Output(task, text) if task == "//#dev" && text.contains("stdin-stayed-open"))
        }));
        assert!(
            !calls.iter().any(|c| {
                matches!(c, RecordedCall::Output(_, text) if text.contains("early-eof"))
            })
        );
    }

    #[cfg(not(windows))]
    #[tokio::test]
    async fn execute_offers_pty_stdin_to_sink_for_interactive_filtered_cargo_test() {
        use std::collections::{BTreeMap, BTreeSet};

        use turborepo_types::CargoTestPackageSelection;

        let tmp = tempfile::tempdir().unwrap();
        let repo_root = turbopath::AbsoluteSystemPathBuf::try_from(tmp.path())
            .unwrap()
            .to_realpath()
            .unwrap();
        let root = repo_root.as_std_path();

        std::fs::create_dir_all(root.join("crates/prompt/tests")).unwrap();
        std::fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nmembers = [\"crates/prompt\"]\nresolver = \"2\"\n",
        )
        .unwrap();
        std::fs::write(
            root.join("crates/prompt/Cargo.toml"),
            "[package]\nname = \"prompt\"\nversion = \"0.1.0\"\nedition = \
             \"2021\"\n\n[[test]]\nname = \"ask\"\nharness = false\n",
        )
        .unwrap();
        std::fs::write(
            root.join("crates/prompt/tests/ask.rs"),
            r#"use std::io::BufRead;

fn main() {
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line).unwrap();
    assert_eq!(line.trim(), "go");
    println!("filtered-got-input");
}
"#,
        )
        .unwrap();
        let lock = std::process::Command::new("cargo")
            .args(["generate-lockfile", "--offline"])
            .current_dir(root)
            .output()
            .unwrap();
        assert!(lock.status.success(), "lockfile generation failed");

        let (_async_cache, task_cache) = build_task_cache(
            &repo_root,
            "test",
            "hash-cargo-stdin-claim",
            turborepo_types::OutputLogsMode::Full,
        )
        .await;

        let sink = OrderedTestSink::new(StdinPolicy::ClaimAndWrite(b"go\n"));
        let logger = Arc::new(turborepo_log::Logger::new(vec![Box::new(sink.clone())]));
        let grouping = turborepo_log::grouping::GroupingLayer::new(
            logger,
            turborepo_log::grouping::GroupingMode::Passthrough,
        );
        let manager = ProcessManager::new(true, false);
        manager.set_pty_size(24, 80);

        let mut cmd = Command::new("cargo");
        cmd.current_dir(repo_root.clone());
        cmd.args(["test", "--workspace", "--locked", "--offline"]);
        cmd.open_stdin();

        let mut executor = make_executor(
            "test",
            "hash-cargo-stdin-claim",
            cmd,
            manager,
            true,
            task_cache,
        );
        executor.cargo_test_execution_filter = Some(CargoTestExecutionFilter {
            packages: BTreeMap::from([(
                "prompt".to_owned(),
                CargoTestPackageSelection::Integration(BTreeSet::from(["ask".to_owned()])),
            )]),
            skip_exact: BTreeSet::new(),
            total_crates: 1,
            full_workspace_build: true,
        });

        let (cb_tx, cb_rx) = oneshot::channel();
        tokio::time::timeout(
            Duration::from_secs(60),
            executor.execute(
                None,
                TaskTracker::noop(TaskId::new("//", "test").into_owned()),
                grouping.task_with_label("//#test", "test"),
                stop_callback(cb_tx),
            ),
        )
        .await
        .expect("interactive filtered cargo test should read claimed stdin and exit")
        .unwrap();
        assert_eq!(cb_rx.await.unwrap(), Ok(()));

        let calls = sink.snapshot();
        assert!(
            calls
                .iter()
                .any(|c| matches!(c, RecordedCall::StdinOffered(task) if task == "//#test")),
            "expected offer_stdin for filtered cargo test task: {calls:?}"
        );
        assert!(
            calls.iter().any(|c| {
                matches!(c, RecordedCall::Output(task, text) if task == "//#test" && text.contains("filtered-got-input"))
            }),
            "expected filtered test binary to observe stdin input: {calls:?}"
        );
    }
}
