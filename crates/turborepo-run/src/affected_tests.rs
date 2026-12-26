//! Running only the tests that a change can affect.
//!
//! The inferred test task of a workspace runs every test of it:
//! `cargo test --workspace --locked`. `turbo trace` knows which tests a change
//! can affect. The run asks it once, after the engine is built, and narrows
//! the inferred commands to the selected tests.
//!
//! Only inferred commands are narrowed: turbo wrote them, so turbo may say
//! what they run. A `command` in turbo.json runs as it is written.
//!
//! The run does not know `turbo trace`: the command that builds the run hands
//! it an [`AffectedTests`], which gets the inferred commands and answers with
//! what each of them is narrowed to. The answer goes into the task's
//! definition ([`TaskDefinition::added_args`], or an opt-out), so the task's
//! hash, its execution and `--dry` all see the narrowed command, and a
//! narrowed run is never a cache hit for a full one.

use std::{collections::HashMap, future::Future, pin::Pin};

use turbopath::AbsoluteSystemPath;
use turborepo_cache::{AsyncCache, CacheOpts};
use turborepo_repository::{
    native_tasks::NativeCommandProgram,
    package_graph::{PackageGraph, PackageName},
    toolchain::ProbeEnv,
};
use turborepo_scm::SCM;
use turborepo_task_id::TaskId;
use turborepo_types::{TaskCommandOverride, TaskDefinition};

use crate::plan::RunEngine;

/// What the selection may read of the run.
pub struct AffectedTestsContext<'a> {
    pub repo_root: &'a AbsoluteSystemPath,
    pub package_graph: &'a PackageGraph,
    pub scm: &'a SCM,
    /// The root `turbo.json` the run reads.
    pub root_turbo_json: &'a AbsoluteSystemPath,
    /// The local cache directory of the run.
    pub cache_dir: &'a AbsoluteSystemPath,
    /// The base ref configuration resolved, when set.
    pub scm_base: Option<&'a str>,
    /// The head ref configuration resolved, when set.
    pub scm_head: Option<&'a str>,
    /// Managed-tool overrides for any toolchain subprocesses selection spawns.
    pub probe_env: &'a ProbeEnv,
    /// The run's cache, when one is open: the trace graph travels through it.
    pub cache: Option<&'a AsyncCache>,
    /// The run's cache actions and graph cache limits.
    pub cache_opts: &'a CacheOpts,
}

/// A task of the run whose command a toolchain inferred.
pub struct InferredCommand<'a> {
    pub id: &'a TaskId<'static>,
    /// The tool and its arguments, without pass-through arguments:
    /// `cargo test --workspace --locked`.
    pub argv: Vec<String>,
}

/// What a test task is narrowed to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Narrowed {
    /// These arguments are added to the task's command, after its own.
    Args(Vec<String>),
    /// Test targets for shards that can use a narrower command.
    Cargo {
        args: Vec<String>,
        binaries: std::collections::BTreeMap<String, Vec<String>>,
        libraries: std::collections::BTreeMap<String, turborepo_types::CargoLibraryTests>,
    },
    /// No test of the task is selected: it does not run.
    Skip,
}

/// Narrows test tasks to the tests a change can affect.
pub trait AffectedTests: Send + Sync {
    /// What to narrow, by task. A task that is left out runs as it is: one
    /// that starts no tests, one whose command the selection cannot narrow,
    /// and every task when there is no selection. The selection may await the
    /// graph transport through the run's cache.
    fn narrow<'a>(
        &'a self,
        cx: &'a AffectedTestsContext<'a>,
        tasks: &'a [InferredCommand<'a>],
    ) -> Pin<Box<dyn Future<Output = HashMap<TaskId<'static>, Narrowed>> + Send + 'a>>;
}

/// Select before committing to an expansion. An inferred aggregate still has
/// its original command; a user-supplied command must never be narrowed.
pub(crate) async fn select(
    selection: &dyn AffectedTests,
    cx: &AffectedTestsContext<'_>,
    engine: &RunEngine,
) -> HashMap<TaskId<'static>, Narrowed> {
    let tasks: Vec<InferredCommand<'_>> = engine
        .task_definitions()
        .iter()
        .filter_map(|(id, definition)| {
            let argv = inferred_argv(cx.package_graph, id, definition)?;
            Some(InferredCommand { id, argv })
        })
        .collect();
    if tasks.is_empty() {
        return HashMap::new();
    }
    selection.narrow(cx, &tasks).await
}

pub(crate) fn apply(engine: &mut RunEngine, narrowed: HashMap<TaskId<'static>, Narrowed>) {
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
    if !matches!(
        definition.command,
        None | Some(TaskCommandOverride::Aggregate)
    ) {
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

fn narrow_definition(definition: &mut TaskDefinition, narrowed: Narrowed) {
    // A `command` of turbo.json is not narrowed.
    if definition.command.is_some() {
        return;
    }
    match narrowed {
        Narrowed::Args(args) => definition.added_args = args,
        Narrowed::Cargo {
            args,
            binaries,
            libraries,
        } => {
            definition.added_args = args;
            definition.cargo_test_binaries = binaries;
            definition.cargo_test_libraries = libraries;
        }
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
    fn a_task_without_a_selected_test_does_not_run() {
        let mut task = TaskDefinition::default();
        narrow_definition(&mut task, Narrowed::Skip);
        assert_eq!(task.command, Some(TaskCommandOverride::OptOut));
        assert!(task.added_args.is_empty());
    }

    #[test]
    fn a_command_of_turbo_json_is_left_alone() {
        let argv = TaskCommandOverride::Argv(vec!["cargo".into(), "test".into()]);
        for narrowed in [Narrowed::Skip, Narrowed::Args(vec!["--lib".into()])] {
            let mut task = TaskDefinition {
                command: Some(argv.clone()),
                ..Default::default()
            };
            narrow_definition(&mut task, narrowed);
            assert_eq!(task.command, Some(argv.clone()));
            assert!(task.added_args.is_empty());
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
