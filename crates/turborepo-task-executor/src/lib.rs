//! Task execution for Turborepo
//!
//! This crate provides the task execution infrastructure for Turborepo.
//!
//! # Architecture
//!
//! The executor runs one task of a graph and the visitor dispatches the tasks
//! of that graph to it. The executor is decoupled from turborepo-run and from
//! automatic task caching through one trait:
//!
//! - [`TaskAccessProvider`]: Abstraction for task access tracing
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
mod exec_config;
mod managed;
mod visitor;

pub use command::{
    CommandFactory, CommandProvider, CommandProviderError, MicroFrontendProxyProvider,
    ToolchainCommandProvider,
};
pub use exec::{
    CacheRecord, DryRunExecutor, ExecOutcome, InternalError, SuccessOutcome, TaskErrorCollector,
    TaskExecutor, TaskWarningCollector,
};
pub use exec_config::ExecConfig;
pub use managed::ManagedEnvironment;
use turbopath::AbsoluteSystemPathBuf;
pub use visitor::{Error as VisitorError, Visitor, command_invokes_turbo};

type Engine = turborepo_engine::Engine<turborepo_engine::Built, turborepo_types::TaskDefinition>;

/// Trait for task access tracing provider.
///
/// This trait abstracts task access tracing to allow the executor to work with
/// automatic caching features without depending on the full TaskAccess
/// implementation in `turborepo-task-access`.
///
/// Each task's executor owns a clone of the provider and runs on a spawned
/// task, so an implementor is `'static`.
///
/// # Implementors
/// - `TaskAccess` in `turborepo-task-access`
pub trait TaskAccessProvider: Clone + Send + Sync + 'static {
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
    use std::path::MAIN_SEPARATOR_STR;

    use pretty_assertions::assert_eq;
    use turbopath::{AnchoredSystemPath, AnchoredSystemPathBuf};
    use turborepo_types::{TaskDefinition, TaskDefinitionExt, TaskLogSpec, TaskOutputs};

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

    #[test]
    fn test_relative_output_globs() {
        let task_defn = TaskDefinition {
            outputs: TaskOutputs {
                inclusions: vec![".next/**/*".to_string()],
                exclusions: vec![".next/bad-file".to_string()],
            },
            ..Default::default()
        };

        let workspace_dir = AnchoredSystemPath::new(match cfg!(windows) {
            true => "apps\\foo",
            false => "apps/foo",
        })
        .unwrap();

        let relative_outputs = task_defn.repo_relative_user_outputs(workspace_dir);
        let relative_prefix = match cfg!(windows) {
            true => "apps\\foo\\",
            false => "apps/foo/",
        };
        assert_eq!(
            relative_outputs,
            TaskOutputs {
                inclusions: vec![format!("{relative_prefix}.next/**/*")],
                exclusions: vec![format!("{relative_prefix}.next/bad-file")],
            }
        );
    }

    #[test]
    fn test_escape_log_file() {
        let empty = AnchoredSystemPath::empty();
        let build_log = TaskLogSpec::new("foo", empty, "build", None);
        let build_expected =
            AnchoredSystemPathBuf::from_raw([".turbo", "turbo-build.log"].join(MAIN_SEPARATOR_STR))
                .unwrap();
        assert_eq!(build_log.archive_path(), &*build_expected);

        let build_log = TaskLogSpec::new("foo", empty, "build:prod", None);
        let build_expected = AnchoredSystemPathBuf::from_raw(
            [".turbo", "turbo-build$colon$prod.log"].join(MAIN_SEPARATOR_STR),
        )
        .unwrap();
        assert_eq!(build_log.archive_path(), &*build_expected);

        let build_log = TaskLogSpec::new("foo", empty, "build:prod:extra", None);
        let build_expected = AnchoredSystemPathBuf::from_raw(
            [".turbo", "turbo-build$colon$prod$colon$extra.log"].join(MAIN_SEPARATOR_STR),
        )
        .unwrap();
        assert_eq!(build_log.archive_path(), &*build_expected);
    }
}
