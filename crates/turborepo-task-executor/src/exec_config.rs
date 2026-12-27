//! The execution settings a run hands to its task graph.

use turborepo_types::{
    ContinueMode, EnvMode, ResolvedLogOrder, ResolvedLogPrefix, TaskArgs, UIMode,
};

/// What the scheduler reads while it dispatches the tasks of a graph.
///
/// A run builds this where it starts, so the task graph needs no view of the
/// command line's option type.
#[derive(Debug, Clone, Copy)]
pub struct ExecConfig<'a> {
    /// Arguments passed through to the tasks this run requested.
    pub pass_through_args: &'a [String],
    /// The tasks this run requested.
    pub tasks: &'a [String],
    /// Maximum number of tasks to run at once.
    pub concurrency: u32,
    /// Whether tasks see the strict or the loose environment.
    pub env_mode: EnvMode,
    /// What to do when a task fails.
    pub continue_on_error: ContinueMode,
    /// Whether logs stream or are grouped by task.
    pub log_order: ResolvedLogOrder,
    /// Whether a task's log lines are prefixed.
    pub log_prefix: ResolvedLogPrefix,
    /// Whether this is a single-package (non-monorepo) run.
    pub single_package: bool,
    /// Whether the run is on GitHub Actions, which groups its output.
    pub is_github_actions: bool,
    /// Which UI the run drives.
    pub ui_mode: UIMode,
}

impl<'a> ExecConfig<'a> {
    /// The pass-through arguments for the requested tasks.
    pub fn task_args(&self) -> TaskArgs<'a> {
        TaskArgs::new(self.pass_through_args, self.tasks)
    }
}
