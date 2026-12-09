//! Task execution context creation for Turborepo.
//!
//! This module provides the factory for creating task executors. The actual
//! execution logic is in `turborepo-task-executor`.

use std::sync::{Arc, Mutex};

use console::StyledObject;
use turborepo_engine::{TaskError, TaskErrorCollectorWrapper, TaskWarningCollectorWrapper};
use turborepo_env::{EnvironmentVariableMap, platform::PlatformEnv};
use turborepo_process::ProcessManager;
use turborepo_run_cache::TaskCache;
use turborepo_task_access::TaskAccess;
use turborepo_task_executor::{DryRunExecutor, TaskExecutor};
use turborepo_task_hash::TaskHashTracker;
use turborepo_task_id::TaskId;

use super::{
    Visitor,
    command::{CommandFactory, MicroFrontendProxyProvider, ToolchainCommandProvider},
};
use crate::{Engine, TaskGraphRunOpts};

/// Type alias for the concrete TaskExecutor used by task graph execution.
pub type ExecContext = TaskExecutor<
    TaskHashTracker,
    TaskErrorCollectorWrapper,
    TaskWarningCollectorWrapper,
    TaskAccess,
>;

/// Type alias for the concrete DryRunExecutor used by task graph execution.
pub type DryRunExecContext = DryRunExecutor<TaskHashTracker>;

/// Factory for creating task execution contexts.
///
/// This struct wraps the visitor and provides methods to create TaskExecutor
/// and DryRunExecutor instances.
pub struct ExecContextFactory<'a, R: TaskGraphRunOpts> {
    visitor: &'a Visitor<'a, R>,
    errors: Arc<Mutex<Vec<TaskError>>>,
    manager: ProcessManager,
    engine: &'a Arc<Engine>,
    command_factory: CommandFactory<'a>,
}

impl<'a, R: TaskGraphRunOpts> ExecContextFactory<'a, R> {
    pub fn new(
        visitor: &'a Visitor<'a, R>,
        errors: Arc<Mutex<Vec<TaskError>>>,
        manager: ProcessManager,
        engine: &'a Arc<Engine>,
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
            visitor.run_opts.task_args(),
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
            engine,
            command_factory,
        })
    }

    /// Whether `exec_context` would produce a runnable task (and so a cache
    /// restore) for `task_id`. Answered from the repository, not a run: which
    /// provider handles a task does not depend on the environment, so nothing
    /// is resolved and no managed selection is revalidated.
    pub fn has_command(&self, task_id: &TaskId<'static>) -> bool {
        self.command_factory.has_command(task_id)
    }

    pub fn exec_context(
        &self,
        task_id: TaskId<'static>,
        task_hash: String,
        task_cache: TaskCache,
        mut execution_env: EnvironmentVariableMap,
        takes_input: bool,
        task_access: TaskAccess,
    ) -> Result<Option<ExecContext>, super::Error> {
        let task_id_for_display = self.visitor.display_task_id(&task_id);
        self.populate_env(&mut execution_env, &task_hash, &task_access);
        // The selection of test files the run hands the task's test runner.
        // Like TURBO_HASH it is set after Strict Mode filtering, so the task
        // needs no `env` for it, and it replaces a value of the user's: the
        // task's hash holds the digest of this document.
        if let Some(selection) = self
            .engine
            .task_definition(&task_id)
            .and_then(|definition| definition.test_selection.as_ref())
        {
            execution_env.insert(
                turborepo_types::TEST_SELECTION_ENV_VAR.to_owned(),
                selection.path.clone(),
            );
        } else if turborepo_types::affected_tests_switched_off(
            std::env::var(turborepo_types::AFFECTED_TESTS_SWITCH_ENV_VAR)
                .ok()
                .as_deref(),
        ) {
            // The run is one of every test, and no document is part of a
            // task's hash: a selection of the user's must not reach a
            // runner either, in loose mode or through `passThroughEnv`, or
            // the result of some tests would be cached as that of all.
            execution_env.remove(turborepo_types::TEST_SELECTION_ENV_VAR);
        }
        // Overlay only managed values AFTER normal strict/loose filtering.
        // Lookup sees the same freshly validated PATH as the task process.
        if let Some(tools) = &self.visitor.managed_environment {
            execution_env.union(&tools.revalidate().map_err(super::Error::ManagedTools)?);
        }

        let Some(cmd) = self.command_factory.command(&task_id, &execution_env)? else {
            return Ok(None);
        };

        let pretty_prefix = self.prefix_with_color(&task_id);

        Ok(Some(TaskExecutor {
            task_id,
            task_id_for_display,
            task_hash,
            cmd,
            execution_env,
            manager: self.manager.clone(),
            managed_environment: self.visitor.managed_environment.clone(),
            takes_input,
            continue_on_error: self.visitor.run_opts.continue_on_error(),
            ui_mode: self.visitor.run_opts.ui_mode(),
            color_config: self.visitor.repo.color_config,
            is_github_actions: self.visitor.run_opts.is_github_actions(),
            pretty_prefix,
            task_cache,
            hash_tracker: self.visitor.task_hasher.task_hash_tracker(),
            errors: TaskErrorCollectorWrapper::from_arc(self.errors.clone()),
            warnings: TaskWarningCollectorWrapper::from_arc(self.visitor.warnings.clone()),
            task_access,
            platform_env: PlatformEnv::new(),
        }))
    }

    pub fn dry_run_exec_context(
        &self,
        task_id: TaskId<'static>,
        task_cache: TaskCache,
    ) -> DryRunExecContext {
        DryRunExecutor {
            task_id,
            task_cache,
            hash_tracker: self.visitor.task_hasher.task_hash_tracker(),
        }
    }

    /// Get a colored prefix for the task.
    fn prefix_with_color(&self, task_id: &TaskId) -> StyledObject<String> {
        let task_id_string = &task_id.to_string();
        self.visitor
            .color_cache
            .prefix_with_color(task_id_string, &self.visitor.prefix(task_id))
    }

    /// Add turbo-specific env vars to the task environment.
    fn populate_env(
        &self,
        execution_env: &mut EnvironmentVariableMap,
        task_hash: &str,
        task_access: &TaskAccess,
    ) {
        // Always last to make sure it overwrites any user configured env var.
        execution_env.insert("TURBO_HASH".to_owned(), task_hash.to_owned());

        // Allow downstream tools to detect if the task is being ran with TUI
        if self.visitor.run_opts.ui_mode().use_tui() {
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
