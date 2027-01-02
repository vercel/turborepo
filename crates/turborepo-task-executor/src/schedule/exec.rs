use std::{collections::HashMap, sync::Arc};

use turborepo_env::{EnvironmentVariableMap, platform::PlatformEnv};
use turborepo_process::ProcessManager;
use turborepo_run_cache::TaskCache;
use turborepo_task_id::TaskId;
use turborepo_types::CargoTestExecutionFilter;

use super::{
    Scheduler,
    command::{CommandFactory, MicroFrontendProxyProvider, ToolchainCommandProvider},
};
use crate::{DryRunExecutor, TaskExecutor, TaskGraph, TaskHook};

pub(crate) struct ExecContextFactory<'a> {
    scheduler: &'a Scheduler<'a>,
    manager: ProcessManager,
    command_factory: CommandFactory<'a>,
    cargo_test_execution_filters: HashMap<TaskId<'static>, CargoTestExecutionFilter>,
}

impl<'a> ExecContextFactory<'a> {
    pub(crate) fn new(
        scheduler: &'a Scheduler<'a>,
        manager: ProcessManager,
        engine: &'a Arc<TaskGraph>,
    ) -> Result<Self, super::Error> {
        let command_overrides = engine
            .task_ids()
            .filter_map(|task_id| {
                let command = engine.task_definition(task_id)?.command.clone()?;
                Some((task_id.clone(), command))
            })
            .collect();
        let added_args = engine
            .task_ids()
            .filter_map(|task_id| {
                let added_args = &engine.task_definition(task_id)?.added_args;
                (!added_args.is_empty()).then(|| (task_id.clone(), added_args.clone()))
            })
            .collect();
        let cargo_test_execution_filters = engine
            .task_ids()
            .filter_map(|task_id| {
                let def = engine.task_definition(task_id)?;
                if def.command.is_some() {
                    return None;
                }
                let filter = def.cargo_test_execution_filter.clone()?;
                Some((task_id.clone(), filter))
            })
            .collect();
        let pkg_graph_provider = ToolchainCommandProvider::new(
            &scheduler.repo.pkg_dep_graph,
            scheduler.exec.task_args(),
            scheduler.micro_frontends_configs,
            command_overrides,
        )
        .with_added_args(added_args);
        let pkg_graph_provider = if scheduler.managed_environment.is_some() {
            pkg_graph_provider.with_managed_path()
        } else {
            pkg_graph_provider
        };
        let mut command_factory = CommandFactory::new();
        if let Some(micro_frontends_configs) = scheduler.micro_frontends_configs {
            let provider = MicroFrontendProxyProvider::new(
                scheduler.repo.pkg_dep_graph.as_ref(),
                engine.task_ids(),
                micro_frontends_configs,
            );
            command_factory.add_provider(if scheduler.managed_environment.is_some() {
                provider.with_managed_path()
            } else {
                provider
            });
        }
        command_factory.add_provider(pkg_graph_provider);

        Ok(Self {
            scheduler,
            manager,
            command_factory,
            cargo_test_execution_filters,
        })
    }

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
        task_hook: Arc<dyn TaskHook>,
    ) -> Result<Option<TaskExecutor>, super::Error> {
        let task_id_for_display = self.scheduler.display_task_id(&task_id);
        self.populate_env(&mut execution_env, &task_hash, &*task_hook);
        if let Some(tools) = &self.scheduler.managed_environment {
            execution_env.union(&tools.revalidate().map_err(super::Error::ManagedTools)?);
        }

        let Some(cmd) = self.command_factory.command(&task_id, &execution_env)? else {
            return Ok(None);
        };

        let cargo_test_execution_filter = self.cargo_test_execution_filters.get(&task_id).cloned();

        Ok(Some(TaskExecutor {
            task_id,
            task_id_for_display,
            task_hash,
            cmd,
            cargo_test_execution_filter,
            execution_env,
            manager: self.manager.clone(),
            managed_environment: self.scheduler.managed_environment.clone(),
            takes_input,
            continue_on_error: self.scheduler.exec.continue_on_error,
            task_cache,
            task_hook,
            platform_env: PlatformEnv::new(),
            run_events: self.scheduler.grouping_layer.run_event_sender(),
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

    fn populate_env(
        &self,
        execution_env: &mut EnvironmentVariableMap,
        task_hash: &str,
        task_hook: &dyn TaskHook,
    ) {
        execution_env.insert("TURBO_HASH".to_owned(), task_hash.to_owned());

        if self.scheduler.exec.ui_mode.use_tui() {
            execution_env.insert("TURBO_IS_TUI".to_owned(), "true".to_owned());
        }

        if task_hook.is_enabled() {
            let (task_access_trace_key, trace_file) = task_hook.get_env_var(task_hash);
            execution_env.insert(task_access_trace_key, trace_file.to_string());
        }
    }
}
