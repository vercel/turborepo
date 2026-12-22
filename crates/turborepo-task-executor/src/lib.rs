//! Task execution for Turborepo
//!
//! This crate provides the task execution infrastructure for Turborepo.
//!
//! # Architecture
//!
//! The executor is designed to be decoupled from turborepo-run
//! through trait abstractions:
//!
//! - [`TaskAccessProvider`]: Abstraction for task access tracing
//! - [`TaskErrorCollector`]: Abstraction for error collection
//! - [`TaskWarningCollector`]: Abstraction for warning collection
//!
//! The main execution logic is in [`TaskExecutor`], which handles:
//! - Cache checking and restoration
//! - Process spawning and output handling
//! - Cache saving on success
//! - Error and warning collection
//!
//! A finished task's cache facts come back as a [`CacheRecord`], which the
//! caller records; this crate names no hash tracker.

mod command;
mod exec;
mod managed;
mod output;

pub use managed::ManagedEnvironment;
mod visitor;

pub use command::{
    CommandFactory, CommandProvider, CommandProviderError, MicroFrontendProxyProvider,
    ToolchainCommandProvider,
};
pub use exec::{
    CacheRecord, DryRunExecutor, ExecOutcome, InternalError, SuccessOutcome, TaskErrorCollector,
    TaskExecutor, TaskWarningCollector,
};
pub use output::{StdWriter, TaskOutput};
use turbopath::AbsoluteSystemPathBuf;
pub use visitor::{
    EngineExecutor, EngineMessage, EngineProvider, TaskCallback, command_invokes_turbo,
};

/// Trait for task access tracing provider.
///
/// This trait abstracts task access tracing to allow the executor to work with
/// automatic caching features without depending on the full TaskAccess
/// implementation in `turborepo-task-access`.
///
/// # Implementors
/// - `TaskAccess` in `turborepo-task-access`
pub trait TaskAccessProvider: Clone + Send + Sync {
    /// Returns true if task access tracing is enabled
    fn is_enabled(&self) -> bool;

    /// Returns the environment variable key and trace file path for a task
    fn get_env_var(&self, task_hash: &str) -> (String, AbsoluteSystemPathBuf);

    /// Returns whether the task can be cached based on its trace.
    ///
    /// Returns `None` if tracing is disabled or the trace can't be found.
    /// Returns `Some(true)` if the task can be cached.
    /// Returns `Some(false)` if the task cannot be cached (e.g., network
    /// access).
    fn can_cache(&self, task_hash: &str, task_id: &str) -> Option<bool>;

    /// Saves the task access trace results
    fn save(&self) -> impl Future<Output = ()> + Send;
}

/// A no-op implementation of TaskAccessProvider for when task access tracing is
/// disabled.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoTaskAccess;

impl TaskAccessProvider for NoTaskAccess {
    fn is_enabled(&self) -> bool {
        false
    }

    fn get_env_var(&self, _task_hash: &str) -> (String, AbsoluteSystemPathBuf) {
        // This should never be called when tracing is disabled
        (String::new(), AbsoluteSystemPathBuf::default())
    }

    fn can_cache(&self, _task_hash: &str, _task_id: &str) -> Option<bool> {
        None
    }

    async fn save(&self) {
        // No-op
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_no_task_access() {
        let provider = NoTaskAccess;

        assert!(!provider.is_enabled());
        assert!(provider.can_cache("hash", "task").is_none());
    }

    #[tokio::test]
    async fn test_no_task_access_save() {
        let provider = NoTaskAccess;
        provider.save().await; // Should not panic
    }
}
