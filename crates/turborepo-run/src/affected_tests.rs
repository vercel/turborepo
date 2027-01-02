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

pub struct AffectedTestsContext<'a> {
    pub repo_root: &'a AbsoluteSystemPath,
    pub package_graph: &'a PackageGraph,
    pub scm: &'a SCM,
    pub root_turbo_json: &'a AbsoluteSystemPath,
    pub cache_dir: &'a AbsoluteSystemPath,
    pub scm_base: Option<&'a str>,
    pub scm_head: Option<&'a str>,
    pub has_pass_through_args: bool,
    pub probe_env: &'a ProbeEnv,
    pub cache: Option<&'a AsyncCache>,
    pub cache_opts: &'a CacheOpts,
}

pub struct InferredCommand<'a> {
    pub id: &'a TaskId<'static>,
    pub argv: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Narrowed {
    Args(Vec<String>),
    Cargo {
        args: Vec<String>,
        binaries: std::collections::BTreeMap<String, Vec<String>>,
        libraries: std::collections::BTreeMap<String, turborepo_types::CargoLibraryTests>,
        filter: Option<turborepo_types::CargoTestExecutionFilter>,
    },
    Skip,
}

pub trait AffectedTests: Send + Sync {
    fn narrow<'a>(
        &'a self,
        cx: &'a AffectedTestsContext<'a>,
        tasks: &'a [InferredCommand<'a>],
    ) -> Pin<Box<dyn Future<Output = HashMap<TaskId<'static>, Narrowed>> + Send + 'a>>;
}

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
    if definition.command.is_some() {
        return;
    }
    match narrowed {
        Narrowed::Args(args) => definition.added_args = args,
        Narrowed::Cargo {
            args,
            binaries,
            libraries,
            filter,
        } => {
            definition.added_args = args;
            definition.cargo_test_binaries = binaries;
            definition.cargo_test_libraries = libraries;
            definition.cargo_test_execution_filter = filter;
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
