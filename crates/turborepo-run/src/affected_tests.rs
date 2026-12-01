//! Running only the tests that a change can affect
//! (`futureFlags.experimentalAffectedTests`).
//!
//! A test task runs every test of its package, or of the whole workspace:
//! `cargo test --workspace`. `turbo trace` knows which tests a change can
//! affect. With the future flag on, the run asks it once, after the engine is
//! built, and narrows the commands of the test tasks to the selected tests.
//!
//! The run does not know `turbo trace`: the command that builds the run hands
//! it an [`AffectedTests`], which gets the tasks with a `command` and answers
//! with what each of them is narrowed to. The answer changes the task's
//! command itself ([`turborepo_types::TaskCommandOverride`]), so the task's
//! hash, its execution and `--dry` all see the narrowed command, and a
//! narrowed run is never a cache hit for a full one.

use std::collections::HashMap;

use turbopath::AbsoluteSystemPath;
use turborepo_repository::package_graph::PackageGraph;
use turborepo_scm::SCM;
use turborepo_task_id::TaskId;
use turborepo_types::{TaskCommandOverride, TaskDefinition};

use crate::builder::RunEngine;

/// What the selection may read of the run.
pub struct AffectedTestsContext<'a> {
    pub repo_root: &'a AbsoluteSystemPath,
    pub package_graph: &'a PackageGraph,
    pub scm: &'a SCM,
    /// The root `turbo.json` the run reads.
    pub root_turbo_json: &'a AbsoluteSystemPath,
    /// The local cache directory of the run.
    pub cache_dir: &'a AbsoluteSystemPath,
}

/// A task of the run with a `command`: the process argv.
pub struct CommandTask<'a> {
    pub id: &'a TaskId<'static>,
    pub argv: &'a [String],
}

/// What a test task is narrowed to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Narrowed {
    /// These arguments are added to the task's command: at its end, or
    /// before a `--`, behind which the arguments are not the command's own.
    Args(Vec<String>),
    /// No test of the task is selected: it does not run.
    Skip,
}

/// Narrows test tasks to the tests a change can affect.
pub trait AffectedTests: Send + Sync {
    /// What to narrow, by task. A task that is left out runs as it is: one
    /// that starts no tests, one whose command the selection cannot narrow,
    /// and every task when the selection fails.
    fn narrow(
        &self,
        cx: &AffectedTestsContext<'_>,
        tasks: &[CommandTask<'_>],
    ) -> HashMap<TaskId<'static>, Narrowed>;
}

/// Narrows the commands of `engine`'s tasks with `selection`.
pub(crate) fn apply(
    selection: &dyn AffectedTests,
    cx: &AffectedTestsContext<'_>,
    engine: &mut RunEngine,
) {
    let narrowed = {
        let tasks: Vec<CommandTask<'_>> = engine
            .task_definitions()
            .iter()
            .filter_map(|(id, definition)| match &definition.command {
                Some(TaskCommandOverride::Argv(argv)) => Some(CommandTask {
                    id,
                    argv: argv.as_slice(),
                }),
                _ => None,
            })
            .collect();
        if tasks.is_empty() {
            return;
        }
        selection.narrow(cx, &tasks)
    };
    for (id, narrowed) in narrowed {
        if let Some(definition) = engine.task_definition_mut(&id) {
            narrow_definition(definition, narrowed);
        }
    }
}

fn narrow_definition(definition: &mut TaskDefinition, narrowed: Narrowed) {
    match (&mut definition.command, narrowed) {
        (Some(TaskCommandOverride::Argv(argv)), Narrowed::Args(args)) => {
            let at = argv
                .iter()
                .position(|arg| arg == "--")
                .unwrap_or(argv.len());
            argv.splice(at..at, args);
        }
        (command @ Some(TaskCommandOverride::Argv(_)), Narrowed::Skip) => {
            *command = Some(TaskCommandOverride::OptOut);
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn definition(argv: &[&str]) -> TaskDefinition {
        TaskDefinition {
            command: Some(TaskCommandOverride::Argv(
                argv.iter().map(|arg| arg.to_string()).collect(),
            )),
            ..Default::default()
        }
    }

    #[test]
    fn arguments_are_added_to_the_command() {
        let mut task = definition(&["cargo", "test", "--workspace"]);
        narrow_definition(
            &mut task,
            Narrowed::Args(vec!["--exclude".into(), "a".into()]),
        );
        assert_eq!(
            task.command,
            Some(TaskCommandOverride::Argv(
                ["cargo", "test", "--workspace", "--exclude", "a"]
                    .map(String::from)
                    .to_vec()
            ))
        );
    }

    #[test]
    fn arguments_are_added_before_what_the_command_hands_on() {
        let mut task = definition(&["cargo", "test", "--workspace", "--", "--nocapture"]);
        narrow_definition(
            &mut task,
            Narrowed::Args(vec!["--exclude".into(), "a".into()]),
        );
        assert_eq!(
            task.command,
            Some(TaskCommandOverride::Argv(
                [
                    "cargo",
                    "test",
                    "--workspace",
                    "--exclude",
                    "a",
                    "--",
                    "--nocapture"
                ]
                .map(String::from)
                .to_vec()
            ))
        );
    }

    #[test]
    fn a_task_without_a_selected_test_does_not_run() {
        let mut task = definition(&["cargo", "test", "--workspace"]);
        narrow_definition(&mut task, Narrowed::Skip);
        assert_eq!(task.command, Some(TaskCommandOverride::OptOut));
    }

    #[test]
    fn a_task_without_a_command_is_left_alone() {
        let mut task = TaskDefinition::default();
        narrow_definition(&mut task, Narrowed::Skip);
        assert_eq!(task.command, None);
        let mut task = TaskDefinition {
            command: Some(TaskCommandOverride::OptOut),
            ..Default::default()
        };
        narrow_definition(&mut task, Narrowed::Args(vec!["--lib".into()]));
        assert_eq!(task.command, Some(TaskCommandOverride::OptOut));
    }
}
