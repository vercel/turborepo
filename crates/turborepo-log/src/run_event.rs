//! Typed run-domain events carried beside log and task lifecycle events.
//!
//! Producers emit these through
//! [`Logger::run_event`](crate::Logger::run_event); sinks receive them in
//! [`LogSink::run_event`](crate::LogSink::run_event).

use std::{fmt, sync::Arc};

use serde::Serialize;

use crate::{Logger, logger::SinkRegistration, sink::LogSink};

/// Whether a cache lookup found an entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum CacheOutcome {
    /// An entry was found and restored.
    Hit,
    /// No entry was found.
    Miss,
}

/// Which cache answered a lookup.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum CacheSource {
    /// The local filesystem cache.
    Local,
    /// The remote cache.
    Remote,
}

/// How a task ended, as recorded by the run summary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskOutcome {
    /// The task ran and succeeded.
    Success {
        /// The task's exit code.
        exit_code: i32,
    },
    /// The task's result came from the cache.
    CacheHit,
    /// The task ran and failed.
    Failed {
        /// The task's exit code, when one was observed.
        exit_code: Option<i32>,
        /// The failure message shown to the user.
        error: String,
    },
    /// The task was stopped without producing an execution result.
    Canceled,
    /// The task was only checked for cache existence in a dry run.
    DryRun,
}

/// Failures the run path reports as telemetry events.
///
/// The backend aggregates on these exact values, so renaming one is a wire
/// change rather than a local edit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrackedErrors {
    /// The output watcher could not mark outputs as cached.
    WatcherFailedToMarkOutputsAsCached,
    /// The output watcher could not check whether outputs changed.
    WatcherSkipOutputRestoreCheckFailed,
    /// A package script invokes `turbo` again for its own task.
    RecursiveError,
    /// The output client could not be flushed.
    UnableToFlushOutputClient,
    /// Output could not be captured to a writer.
    FailedToCaptureOutputs,
    /// Restoring outputs from the cache failed.
    ErrorFetchingFromCache,
    /// Reading the task process's output streams failed.
    FailedToPipeOutputs,
    /// The reason the child process exited could not be determined.
    UnknownChildExit,
    /// Yielded when package discovery yields a
    /// list of packages that fails downstream.
    /// Currently only indicates a package being
    /// reported when it does not exist.
    InvalidPackageDiscovery,
}

impl fmt::Display for TrackedErrors {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TrackedErrors::WatcherFailedToMarkOutputsAsCached => {
                write!(f, "watcher:failed_to_mark_outputs_as_cached")
            }
            TrackedErrors::WatcherSkipOutputRestoreCheckFailed => {
                write!(f, "watcher:skip_output_restore_check_failed")
            }
            TrackedErrors::RecursiveError => write!(f, "recursive_error"),
            TrackedErrors::UnableToFlushOutputClient => write!(f, "unable_to_flush_output_client"),
            TrackedErrors::FailedToCaptureOutputs => write!(f, "failed_to_capture_outputs"),
            TrackedErrors::ErrorFetchingFromCache => write!(f, "error_fetching_from_cache"),
            TrackedErrors::FailedToPipeOutputs => write!(f, "failed_to_pipe_outputs"),
            TrackedErrors::UnknownChildExit => write!(f, "unknown_child_exit"),
            TrackedErrors::InvalidPackageDiscovery => write!(f, "invalid_package_discovery"),
        }
    }
}

/// Which stage of a run reported a tracked error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunErrorScope {
    /// The run as a whole, outside any single task.
    Run,
    /// A task's definition was rejected before it could execute.
    TaskDefinition {
        /// The task identifier.
        task: String,
    },
    /// A task failed while executing or restoring its cache.
    TaskExecution {
        /// The task identifier.
        task: String,
    },
}

/// The facts a finished run reports on the event stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunCompleted {
    /// The run's identifier.
    pub run_id: String,
    /// The Turborepo version that produced the run.
    pub turbo_version: String,
    /// The run's wall-clock duration in milliseconds.
    pub duration_ms: i64,
    /// How many tasks the run attempted.
    pub attempted_tasks: u64,
    /// How many attempted tasks failed.
    pub failed_tasks: u64,
    /// How many attempted tasks came from the cache.
    pub cached_tasks: u64,
    /// The run's exit code.
    pub exit_code: i32,
    /// The SCM branch, when one was detected.
    pub scm_branch: Option<String>,
    /// The SCM revision, when one was detected.
    pub scm_revision: Option<String>,
    /// The run's tasks.
    pub tasks: Vec<CompletedTask>,
}

/// Per-task facts reported in [`RunCompleted`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletedTask {
    /// The task identifier.
    pub task_id: String,
    /// The task name.
    pub task: String,
    /// The package name.
    pub package: String,
    /// The task's hash, or an empty string when it has none.
    pub hash: String,
    /// The hash of the task's external dependencies.
    pub external_inputs_hash: String,
    /// The task's command line.
    pub command: String,
    /// The task's duration in milliseconds, when it executed.
    pub duration_ms: Option<i64>,
    /// Whether the task's result came from the cache.
    pub cache_status: CacheOutcome,
    /// Which cache answered, when the result was a cache hit.
    pub cache_source: Option<CacheSource>,
    /// The task's exit code, when one was observed.
    pub exit_code: Option<i32>,
}

/// One typed event in a run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunEvent {
    /// A task started executing.
    TaskStarted {
        /// The task identifier, as used in task output and lifecycle events.
        task: String,
    },
    /// A task reached its terminal outcome.
    TaskFinished {
        /// The task identifier.
        task: String,
        /// How the task ended.
        outcome: TaskOutcome,
    },
    /// A cache store resolved a lookup.
    CacheLookup {
        /// The artifact hash looked up.
        hash: String,
        /// Which cache answered the lookup.
        source: CacheSource,
        /// Whether the lookup found an entry.
        outcome: CacheOutcome,
        /// The cached task duration, or zero for a miss.
        duration: u64,
    },
    /// A run-path failure reported for telemetry, not shown to the user.
    Error {
        /// Where the failure happened.
        scope: RunErrorScope,
        /// The kind of failure.
        error: TrackedErrors,
    },
    /// The run finished with these facts.
    RunCompleted(RunCompleted),
}

/// A handle for emitting run events to a logger's sinks.
#[derive(Clone, Debug)]
pub struct RunEventSender {
    logger: Arc<Logger>,
}

impl RunEventSender {
    /// Wrap a logger as a run-event stream.
    pub fn new(logger: Arc<Logger>) -> Self {
        Self { logger }
    }

    /// The logger behind this stream.
    pub fn logger(&self) -> Arc<Logger> {
        Arc::clone(&self.logger)
    }

    /// Dispatch an event to every registered sink.
    pub fn emit(&self, event: RunEvent) {
        self.logger.run_event(&event);
    }

    /// Attach a sink for the lifetime of the returned registration.
    pub fn add_sink(&self, sink: Arc<dyn LogSink>) -> SinkRegistration {
        self.logger.add_sink(sink)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    // The backend aggregates on these exact values, so renaming one is a wire
    // change rather than a local edit.
    #[test]
    fn tracked_error_names_are_stable() {
        use super::TrackedErrors;

        let names: Vec<String> = [
            TrackedErrors::WatcherFailedToMarkOutputsAsCached,
            TrackedErrors::WatcherSkipOutputRestoreCheckFailed,
            TrackedErrors::RecursiveError,
            TrackedErrors::UnableToFlushOutputClient,
            TrackedErrors::FailedToCaptureOutputs,
            TrackedErrors::ErrorFetchingFromCache,
            TrackedErrors::FailedToPipeOutputs,
            TrackedErrors::UnknownChildExit,
            TrackedErrors::InvalidPackageDiscovery,
        ]
        .into_iter()
        .map(|error| error.to_string())
        .collect();
        assert_eq!(
            names,
            [
                "watcher:failed_to_mark_outputs_as_cached",
                "watcher:skip_output_restore_check_failed",
                "recursive_error",
                "unable_to_flush_output_client",
                "failed_to_capture_outputs",
                "error_fetching_from_cache",
                "failed_to_pipe_outputs",
                "unknown_child_exit",
                "invalid_package_discovery",
            ]
        );
        // No run path talks to a daemon any more: the output watcher that
        // produces these two errors lives in process.
        assert!(names.iter().all(|name| !name.contains("daemon")));
    }

    #[test]
    fn cache_vocabulary_serializes_as_the_wire_values() {
        for (value, expected) in [
            (CacheOutcome::Hit, json!("HIT")),
            (CacheOutcome::Miss, json!("MISS")),
        ] {
            assert_eq!(serde_json::to_value(value).unwrap(), expected);
        }
        for (value, expected) in [
            (CacheSource::Local, json!("LOCAL")),
            (CacheSource::Remote, json!("REMOTE")),
        ] {
            assert_eq!(serde_json::to_value(value).unwrap(), expected);
        }
    }
}
