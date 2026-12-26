//! Task execution context creation for Turborepo.
//!
//! The visitor dispatches the tasks of a graph. This module builds the
//! executor that runs one of them.

use std::sync::Arc;

use turborepo_env::{EnvironmentVariableMap, platform::PlatformEnv};
use turborepo_process::ProcessManager;
use turborepo_run_cache::TaskCache;
use turborepo_task_id::TaskId;

use super::{
    Visitor,
    command::{CommandFactory, MicroFrontendProxyProvider, ToolchainCommandProvider},
};
use crate::{DryRunExecutor, TaskAccessProvider, TaskErrorCollector, TaskExecutor, TaskGraph};

/// Factory for creating task execution contexts.
///
/// This struct wraps the visitor and provides methods to create TaskExecutor
/// and DryRunExecutor instances.
pub(crate) struct ExecContextFactory<'a, A> {
    visitor: &'a Visitor<'a, A>,
    errors: TaskErrorCollector,
    manager: ProcessManager,
    command_factory: CommandFactory<'a>,
}

impl<'a, A: TaskAccessProvider> ExecContextFactory<'a, A> {
    pub(crate) fn new(
        visitor: &'a Visitor<'a, A>,
        errors: TaskErrorCollector,
        manager: ProcessManager,
        engine: &'a Arc<TaskGraph>,
    ) -> Result<Self, super::Error> {
        // Resolved `command` overrides travel from the engine's task
        // definitions into the provider: an argv replaces the toolchain's
        // own resolution, an opt-out is an explicit no-op.
        let command_overrides = engine
            .task_ids()
            .filter_map(|task_id| {
                let command = engine.task_definition(task_id)?.command.clone()?;
                Some((task_id.clone(), command))
            })
            .collect();
        // So do the arguments the run adds to a native command.
        let added_args = engine
            .task_ids()
            .filter_map(|task_id| {
                let added_args = &engine.task_definition(task_id)?.added_args;
                (!added_args.is_empty()).then(|| (task_id.clone(), added_args.clone()))
            })
            .collect();
        let pkg_graph_provider = ToolchainCommandProvider::new(
            &visitor.repo.pkg_dep_graph,
            visitor.exec.task_args(),
            visitor.micro_frontends_configs,
            command_overrides,
        )
        .with_added_args(added_args);
        let pkg_graph_provider = if visitor.managed_environment.is_some() {
            pkg_graph_provider.with_managed_path()
        } else {
            pkg_graph_provider
        };
        let mut command_factory = CommandFactory::new();
        if let Some(micro_frontends_configs) = visitor.micro_frontends_configs {
            let provider = MicroFrontendProxyProvider::new(
                visitor.repo.pkg_dep_graph.as_ref(),
                engine.task_ids(),
                micro_frontends_configs,
            );
            command_factory.add_provider(if visitor.managed_environment.is_some() {
                provider.with_managed_path()
            } else {
                provider
            });
        }
        command_factory.add_provider(pkg_graph_provider);

        Ok(Self {
            visitor,
            errors,
            manager,
            command_factory,
        })
    }

    /// Whether `exec_context` would produce a runnable task (and so a cache
    /// restore) for `task_id`. Answered from the repository, not a run: which
    /// provider handles a task does not depend on the environment, so nothing
    /// is resolved and no managed selection is revalidated.
    pub(crate) fn has_command(&self, task_id: &TaskId<'static>) -> bool {
        self.command_factory.has_command(task_id)
    }

    pub(crate) fn exec_context(
        &self,
        task_id: TaskId<'static>,
        task_hash: String,
        task_cache: TaskCache,
        mut execution_env: EnvironmentVariableMap,
        takes_input: bool,
        task_access: A,
    ) -> Result<Option<TaskExecutor<A>>, super::Error> {
        let task_id_for_display = self.visitor.display_task_id(&task_id);
        self.populate_env(&mut execution_env, &task_hash, &task_access);
        // Overlay only managed values AFTER normal strict/loose filtering.
        // Lookup sees the same freshly validated PATH as the task process.
        if let Some(tools) = &self.visitor.managed_environment {
            execution_env.union(&tools.revalidate().map_err(super::Error::ManagedTools)?);
        }

        let Some(cmd) = self.command_factory.command(&task_id, &execution_env)? else {
            return Ok(None);
        };

        Ok(Some(TaskExecutor {
            task_id,
            task_id_for_display,
            task_hash,
            cmd,
            execution_env,
            manager: self.manager.clone(),
            managed_environment: self.visitor.managed_environment.clone(),
            takes_input,
            continue_on_error: self.visitor.exec.continue_on_error,
            task_cache,
            errors: self.errors.clone(),
            warnings: self.visitor.warnings.clone(),
            task_access,
            platform_env: PlatformEnv::new(),
            run_events: self.visitor.grouping_layer.run_event_sender(),
        }))
    }

    pub(crate) fn dry_run_exec_context(
        &self,
        task_id: TaskId<'static>,
        task_cache: TaskCache,
    ) -> DryRunExecutor {
        DryRunExecutor {
            task_id,
            task_cache,
        }
    }

    /// Add turbo-specific env vars to the task environment.
    fn populate_env(
        &self,
        execution_env: &mut EnvironmentVariableMap,
        task_hash: &str,
        task_access: &A,
    ) {
        // Always last to make sure it overwrites any user configured env var.
        execution_env.insert("TURBO_HASH".to_owned(), task_hash.to_owned());

        // Allow downstream tools to detect if the task is being ran with TUI
        if self.visitor.exec.ui_mode.use_tui() {
            execution_env.insert("TURBO_IS_TUI".to_owned(), "true".to_owned());
        }

        // enable task access tracing
        // set the trace file env var - frameworks that support this can use it to
        // write out a trace file that we will use to automatically cache the task
        if task_access.is_enabled() {
            let (task_access_trace_key, trace_file) = task_access.get_env_var(task_hash);
            execution_env.insert(task_access_trace_key, trace_file.to_string());
        }
    }
}
