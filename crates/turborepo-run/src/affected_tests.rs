//! Running only the tests that a change can affect.
//!
//! The inferred test task of a workspace runs every test of it:
//! `cargo test --workspace --locked`. `turbo trace` knows which tests a change
//! can affect. The run asks it once, after the engine is built, and narrows
//! the inferred commands to the selected tests.
//!
//! Inferred commands are narrowed by their arguments: turbo wrote them, so
//! turbo may say what they run. A script of a package is the package's: its
//! command stays as it is, and it is narrowed only when its test runner loads
//! a plugin that applies a selection. Such a task gets a document with its
//! selected test files ([`TaskDefinition::test_selection`]), named by an
//! environment variable. A `command` in turbo.json runs as it is written.
//!
//! The run does not know `turbo trace`: the command that builds the run hands
//! it an [`AffectedTests`], which gets the inferred commands and the package
//! scripts and answers with what each of them is narrowed to. The answer goes
//! into the task's definition ([`TaskDefinition::added_args`],
//! [`TaskDefinition::test_selection`], or an opt-out), so the task's hash,
//! its execution and `--dry` all see what the task runs, and a narrowed run
//! is never a cache hit for a full one.

use std::collections::HashMap;

use turbopath::AbsoluteSystemPath;
use turborepo_repository::{
    native_tasks::NativeCommandProgram,
    package_graph::{PackageGraph, PackageName},
};
use turborepo_scm::SCM;
use turborepo_task_id::TaskId;
use turborepo_types::{TaskCommandOverride, TaskDefinition, TestSelection};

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
    /// The arguments after `--`, which every task's command gets.
    pub pass_through_args: &'a [String],
}

/// A task of the run whose command a toolchain inferred.
pub struct InferredCommand<'a> {
    pub id: &'a TaskId<'static>,
    /// The tool and its arguments, without pass-through arguments:
    /// `cargo test --workspace --locked`.
    pub argv: Vec<String>,
}

/// A task of the run that runs a script of its package.
pub struct PackageScript<'a> {
    pub id: &'a TaskId<'static>,
    /// The text of the script: `jest --ci`.
    pub script: &'a str,
    /// The task's definition: what it depends on, and the environment
    /// variables it declares.
    pub definition: &'a TaskDefinition,
}

/// What a test task is narrowed to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Narrowed {
    /// These arguments are added to the task's command, after its own.
    Args(Vec<String>),
    /// The task's command stays as it is, and its test runner is handed this
    /// selection of test files.
    Selection(TestSelection),
    /// No test of the task is selected: it does not run.
    Skip,
}

/// Narrows test tasks to the tests a change can affect.
pub trait AffectedTests: Send + Sync {
    /// What to narrow, by task. A task that is left out runs as it is: one
    /// that starts no tests, one whose command the selection cannot narrow,
    /// and every task when there is no selection.
    fn narrow(
        &self,
        cx: &AffectedTestsContext<'_>,
        tasks: &[InferredCommand<'_>],
        scripts: &[PackageScript<'_>],
    ) -> HashMap<TaskId<'static>, Narrowed>;
}

/// Narrows the inferred commands and the package scripts of `engine`'s tasks
/// with `selection`.
pub(crate) fn apply(
    selection: &dyn AffectedTests,
    cx: &AffectedTestsContext<'_>,
    engine: &mut RunEngine,
) {
    let narrowed = {
        let tasks: Vec<InferredCommand<'_>> = engine
            .task_definitions()
            .iter()
            .filter_map(|(id, definition)| {
                let argv = inferred_argv(cx.package_graph, id, definition)?;
                Some(InferredCommand { id, argv })
            })
            .collect();
        let scripts: Vec<PackageScript<'_>> = engine
            .task_definitions()
            .iter()
            .filter_map(|(id, definition)| {
                let script = package_script(cx.package_graph, id, definition)?;
                Some(PackageScript {
                    id,
                    script,
                    definition,
                })
            })
            .collect();
        if tasks.is_empty() && scripts.is_empty() {
            return;
        }
        selection.narrow(cx, &tasks, &scripts)
    };
    for (id, narrowed) in narrowed {
        if let Some(definition) = engine.task_definition_mut(&id) {
            narrow_definition(definition, narrowed);
        }
    }
}

/// The command a toolchain inferred for the task, when the task runs it: no
/// `command` in turbo.json, and a tool of the toolchain (a package.json
/// script is the package's, not inferred).
fn inferred_argv(
    package_graph: &PackageGraph,
    id: &TaskId<'_>,
    definition: &TaskDefinition,
) -> Option<Vec<String>> {
    if definition.command.is_some() {
        return None;
    }
    let context = package_graph.package_task_context(&PackageName::from(id.package()))?;
    let template = context.native_tasks().get(id.task())?.command()?;
    let NativeCommandProgram::Tool(tool) = &template.program else {
        return None;
    };
    Some(
        std::iter::once(tool)
            .chain(&template.arguments.prefix)
            .chain(&template.arguments.suffix)
            .cloned()
            .collect(),
    )
}

/// The script of its package that the task runs: no `command` in turbo.json,
/// and a script the package wrote.
fn package_script<'a>(
    package_graph: &'a PackageGraph,
    id: &TaskId<'_>,
    definition: &TaskDefinition,
) -> Option<&'a str> {
    if definition.command.is_some() {
        return None;
    }
    let context = package_graph.package_task_context(&PackageName::from(id.package()))?;
    let task = context.native_tasks().get(id.task())?;
    let NativeCommandProgram::PackageManager = &task.command()?.program else {
        return None;
    };
    task.script().map(|script| script.as_inner().as_str())
}

fn narrow_definition(definition: &mut TaskDefinition, narrowed: Narrowed) {
    // A `command` of turbo.json is not narrowed.
    if definition.command.is_some() {
        return;
    }
    match narrowed {
        Narrowed::Args(args) => definition.added_args = args,
        Narrowed::Selection(selection) => definition.test_selection = Some(selection),
        Narrowed::Skip => definition.command = Some(TaskCommandOverride::OptOut),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arguments_are_added_to_the_inferred_command() {
        let mut task = TaskDefinition::default();
        narrow_definition(
            &mut task,
            Narrowed::Args(vec!["--exclude".into(), "a".into()]),
        );
        assert_eq!(task.command, None);
        assert_eq!(task.added_args, ["--exclude", "a"]);
    }

    #[test]
    fn a_selection_is_handed_over_and_the_command_stays() {
        let selection = TestSelection {
            digest: "digest".into(),
            path: "/repo/.turbo/trace/selections/digest.json".into(),
        };
        let mut task = TaskDefinition::default();
        narrow_definition(&mut task, Narrowed::Selection(selection.clone()));
        assert_eq!(task.command, None);
        assert!(task.added_args.is_empty());
        assert_eq!(task.test_selection, Some(selection));
    }

    #[test]
    fn a_task_without_a_selected_test_does_not_run() {
        let mut task = TaskDefinition::default();
        narrow_definition(&mut task, Narrowed::Skip);
        assert_eq!(task.command, Some(TaskCommandOverride::OptOut));
        assert!(task.added_args.is_empty());
    }

    #[test]
    fn a_command_of_turbo_json_is_left_alone() {
        let argv = TaskCommandOverride::Argv(vec!["cargo".into(), "test".into()]);
        let selection = Narrowed::Selection(TestSelection {
            digest: "digest".into(),
            path: "/repo/selection.json".into(),
        });
        for narrowed in [
            Narrowed::Skip,
            Narrowed::Args(vec!["--lib".into()]),
            selection,
        ] {
            let mut task = TaskDefinition {
                command: Some(argv.clone()),
                ..Default::default()
            };
            narrow_definition(&mut task, narrowed);
            assert_eq!(task.command, Some(argv.clone()));
            assert!(task.added_args.is_empty());
            assert_eq!(task.test_selection, None);
        }
        let mut task = TaskDefinition {
            command: Some(TaskCommandOverride::OptOut),
            ..Default::default()
        };
        narrow_definition(&mut task, Narrowed::Args(vec!["--lib".into()]));
        assert_eq!(task.command, Some(TaskCommandOverride::OptOut));
        assert!(task.added_args.is_empty());
    }
}
