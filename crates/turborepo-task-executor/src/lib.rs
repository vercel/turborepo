//! Task execution for Turborepo
//!
//! This crate provides the task execution infrastructure for Turborepo.
//!
//! # Architecture
//!
//! The executor runs one task of a graph and the scheduler dispatches the
//! tasks of that graph to it. The executor is decoupled from turborepo-run and
//! from automatic task caching through one trait:
//!
//! - [`TaskHook`]: Hook for task access tracing and cache eligibility
//!
//! The main execution logic is in [`TaskExecutor`], which handles:
//! - Cache checking and restoration
//! - Process spawning and output handling
//! - Cache saving on success
//! - Error and warning collection
//!
//! A finished task's execution and cache facts come back as a [`TaskOutcome`],
//! which the caller collects for the run summary; this crate names no hash
//! tracker.

mod cargo_test;
mod command;
mod exec;
mod exec_config;
mod schedule;

use std::{future::Future, pin::Pin};

pub use command::{
    CommandFactory, CommandProvider, CommandProviderError, MicroFrontendProxyProvider,
    ToolchainCommandProvider,
};
pub use exec::{
    CacheRecord, CancelReason, DryRunExecutor, ExecOutcome, InternalError, SuccessOutcome,
    TaskExecutor, TaskOutcome, TaskOutcomeResult,
};
pub use exec_config::ExecConfig;
pub use schedule::{Error as ScheduleError, Scheduler, TaskRunner, command_invokes_turbo};
use turbopath::AbsoluteSystemPathBuf;
pub use turborepo_setup_engine::ManagedEnvironment;

type TaskGraph =
    turborepo_task_graph::TaskGraph<turborepo_task_graph::Built, turborepo_types::TaskDefinition>;

/// Hook for task access tracing and cache eligibility.
///
/// This trait abstracts task access tracing to allow the executor to work with
/// automatic caching features without depending on the full TaskAccess
/// implementation in `turborepo-task-access`. The run hands the executor one
/// hook instead of a type parameter so the executor names no concrete owner.
///
/// # Implementors
/// - `TaskAccess` in `turborepo-task-access`
pub trait TaskHook: Send + Sync + 'static {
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
    fn save(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>>;
}

#[cfg(test)]
mod tests {
    use std::path::MAIN_SEPARATOR_STR;

    use pretty_assertions::assert_eq;
    use turbopath::{AnchoredSystemPath, AnchoredSystemPathBuf};
    use turborepo_types::{TaskDefinition, TaskDefinitionExt, TaskLogSpec, TaskOutputs};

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
            AnchoredSystemPathBuf::try_from([".turbo", "turbo-build.log"].join(MAIN_SEPARATOR_STR))
                .unwrap();
        assert_eq!(build_log.archive_path(), &*build_expected);

        let build_log = TaskLogSpec::new("foo", empty, "build:prod", None);
        let build_expected = AnchoredSystemPathBuf::try_from(
            [".turbo", "turbo-build$colon$prod.log"].join(MAIN_SEPARATOR_STR),
        )
        .unwrap();
        assert_eq!(build_log.archive_path(), &*build_expected);

        let build_log = TaskLogSpec::new("foo", empty, "build:prod:extra", None);
        let build_expected = AnchoredSystemPathBuf::try_from(
            [".turbo", "turbo-build$colon$prod$colon$extra.log"].join(MAIN_SEPARATOR_STR),
        )
        .unwrap();
        assert_eq!(build_log.archive_path(), &*build_expected);
    }
}
