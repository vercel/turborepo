//! Task lifecycle events carried beside a task's output bytes.
//!
//! A task's output bytes reach every sink through
//! [`LogSink::task_output`](crate::LogSink::task_output). These events carry
//! the task's own lifecycle, such as its start, cache status, and finish, on
//! that same interface so every sink can see them.

/// How much of a task's output to keep after the run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputLogs {
    /// Keep the whole output.
    Full,
    /// Keep nothing.
    None,
    /// Keep only the task's hash.
    HashOnly,
    /// Keep output only for tasks that did not come from the cache.
    NewOnly,
    /// Keep output only for tasks that failed.
    ErrorsOnly,
}

/// Whether a task's result came from the cache.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheResult {
    /// The task's result was restored from the cache.
    Hit,
    /// The task had to run.
    Miss,
}

/// How a task ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskResult {
    /// The task succeeded.
    Success,
    /// The task failed.
    Failure,
    /// The task's result came from the cache.
    CacheHit,
}

/// One event in a task's lifecycle.
///
/// Sent through [`LogSink::task_event`](crate::LogSink::task_event). An event
/// names the task it is about, so a sink never has to correlate it with a
/// separate stream of names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskEvent {
    /// The run's task list is now exactly these tasks.
    ///
    /// Replaces any list that a previous `Planned` event announced. A sink
    /// that shows a task list drops the tasks missing from this one.
    Planned {
        /// The tasks the run plans to execute.
        tasks: Vec<String>,
    },
    /// These tasks were reset to planned for a new attempt.
    Restarted {
        /// The tasks that were reset.
        tasks: Vec<String>,
    },
    /// The task's command started.
    Started {
        /// The task identifier, as used by
        /// [`LogSink::task_output`](crate::LogSink::task_output).
        task: String,
        /// How much of the task's output to keep.
        output_logs: OutputLogs,
    },
    /// The task's cache outcome was decided.
    CacheStatus {
        /// The task identifier.
        task: String,
        /// The line to show for the task, such as `"cache hit, replaying
        /// logs"`.
        status: String,
        /// Whether the result came from the cache.
        result: CacheResult,
        /// How much of the task's output to keep.
        output_logs: OutputLogs,
    },
    /// The task reached its terminal outcome.
    Finished {
        /// The task identifier.
        task: String,
        /// How the task ended.
        result: TaskResult,
    },
}
