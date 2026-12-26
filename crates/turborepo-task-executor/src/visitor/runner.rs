//! Running one dispatched task: its execution mode, executor, and outcome.

use futures::stream::FuturesUnordered;
use tracing::{Span, debug};
use turborepo_env::EnvironmentVariableMap;
use turborepo_log::{RunErrorScope, RunEvent, TrackedErrors};
use turborepo_repository::package_graph::PackageName;
use turborepo_run_cache::TaskCacheContext;
use turborepo_run_summary::TaskTracker;
use turborepo_task_graph::Message;
use turborepo_task_hash::{
    ComputedHashes, Error as TaskHashError, HashPlan, PrecomputedTask,
};
use turborepo_task_id::TaskId;
use turborepo_telemetry::events::generic::GenericEventBuilder;
use turborepo_types::StopExecution;

use super::{
    Error, ExecContextFactory, TaskJoinHandle, Visitor, recursive_root_script,
};
use crate::TaskGraph;

/// Executes the tasks a visitor dispatches and returns their outcomes.
///
/// The runner owns the run's execution mode so the visitor only schedules
/// tasks: dry runs check cache existence, while real runs execute each task
/// and report what it produced.
pub struct TaskRunner {
    dry: bool,
    is_watch: bool,
}

impl TaskRunner {
    pub fn new(is_watch: bool, dry_run: bool) -> Self {
        Self {
            dry: dry_run,
            is_watch,
        }
    }

    pub(crate) fn is_dry(&self) -> bool {
        self.dry
    }

    pub(crate) fn is_watch(&self) -> bool {
        self.is_watch
    }

    pub(crate) fn compute_hashes(
        &self,
        hash_plan: &HashPlan<'_>,
        engine: &TaskGraph,
        telemetry: &GenericEventBuilder,
    ) -> Result<ComputedHashes, TaskHashError> {
        turborepo_rayon_compat::block_in_place(|| {
            let _span = tracing::info_span!("precompute_task_hashes").entered();
            hash_plan.compute(engine, telemetry, self.dry)
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn dispatch_task<A: crate::TaskAccessProvider>(
        &self,
        visitor: &Visitor<'_, A>,
        message: Message<TaskId<'static>, Result<(), StopExecution>>,
        engine: &TaskGraph,
        task_hashes: &mut ComputedHashes,
        factory: &ExecContextFactory<'_, A>,
        telemetry: &GenericEventBuilder,
        tasks: &mut FuturesUnordered<TaskJoinHandle>,
    ) -> Result<(), Error> {
        let parent = Span::current();
        let span = tracing::debug_span!(parent: &parent, "queue_task", task = %message.info);
        let _enter = span.enter();
        let Message { info, callback } = message;
        let package_name = PackageName::from(info.package());

        let Some(package_context) = visitor
            .repo
            .pkg_dep_graph
            .package_task_context(&package_name)
        else {
            return Err(Error::MissingPackage {
                package_name: package_name.clone(),
                task_id: info.clone(),
            });
        };
        if let Some(error) = recursive_root_script(&info, &package_context) {
            visitor
                .grouping_layer
                .run_event_sender()
                .emit(RunEvent::Error {
                    scope: RunErrorScope::TaskDefinition {
                        task: info.to_string(),
                    },
                    error: TrackedErrors::RecursiveError,
                });
            return Err(Error::RecursiveTurbo(Box::new(error)));
        }

        let task_definition = engine
            .task_definition(&info)
            .ok_or(Error::MissingDefinition)?;

        // Move pre-computed hash and env out of the plan — each task is
        // dispatched exactly once, so taking avoids cloning the env map.
        let precomputed_task = task_hashes.take(&info).ok_or(Error::MissingDefinition)?;

        let (task_hash, execution_env) = match precomputed_task {
            PrecomputedTask::Ready(facts) => (facts.hash, facts.env),
            PrecomputedTask::Deferred => {
                if self.dry {
                    (
                        turborepo_task_hash::deferred_task_hash_message(&task_definition.inputs)
                            .to_string(),
                        EnvironmentVariableMap::default(),
                    )
                } else {
                    let dependency_output_hashes =
                        visitor.dependency_output_hashes(engine, &info)?;
                    let facts = visitor.hash_plan.resolve(
                        task_hashes,
                        engine,
                        &info,
                        telemetry,
                        dependency_output_hashes,
                    )?;
                    (facts.hash, facts.env)
                }
            }
        };

        debug!("task {} hash is {}", info, task_hash);

        let task_cache = {
            let _span = tracing::info_span!("task_cache_new").entered();
            visitor.run_cache.task_cache(TaskCacheContext {
                task_definition,
                package_context: &package_context,
                task_id: info.clone(),
                hash: &task_hash,
            })?
        };

        // Drop to avoid holding the span across an await

        drop(_enter);

        // here is where we do the logic split
        if self.dry {
            let dry_run_exec_context = factory.dry_run_exec_context(info.clone(), task_cache);
            let run_events = visitor.grouping_layer.run_event_sender();
            tasks.push(tokio::spawn(async move {
                Ok(dry_run_exec_context.execute_dry_run(&run_events).await)
            }));
        } else {
            let takes_input = task_definition.interactive || task_definition.persistent;

            let exec_context = {
                let _span = tracing::info_span!("exec_context_new").entered();
                factory.exec_context(
                    info.clone(),
                    task_hash,
                    task_cache,
                    execution_env,
                    takes_input,
                    visitor.task_access.clone(),
                )?
            };
            let Some(mut exec_context) = exec_context else {
                return Ok(());
            };

            let task_id_str = info.to_string();
            let task_prefix = visitor.prefix(&info);
            // The display label always includes the task name for
            // CI group markers, even when log_prefix is None.
            let display_label = if visitor.exec.single_package {
                info.task().to_string()
            } else {
                format!("{}:{}", info.package(), info.task())
            };
            let task_handle = visitor
                .grouping_layer
                .task_with_label(&task_id_str, display_label);
            visitor
                .grouping_layer
                .logger()
                .register_task(&task_id_str, &task_prefix);
            let parent_span = Span::current();
            let with_tasks = task_definition
                .with
                .iter()
                .flatten()
                .map(|task| {
                    task.task_id()
                        .unwrap_or_else(|| TaskId::new(info.package(), task.task()))
                        .into_owned()
                })
                .collect::<Vec<_>>();
            let manager = visitor.manager.clone();

            if self.is_watch && task_definition.persistent {
                // In watch mode, persistent tasks are "fire-and-forget":
                // signal success to the engine immediately so dependent
                // tasks can proceed, then run the executor in a detached
                // background task. The child process stays tracked by
                // the ProcessManager for later stop_tasks() calls.
                let _ = callback.send(Ok(()));
                // Use a no-op tracker for the detached task. The real
                // tracker (from run_tracker.track_task) must NOT be
                // passed to the spawn — its sender clone would keep
                // ExecutionTracker::finish() blocked forever since
                // the persistent process never exits. This caused
                // Run::run() to never return, preventing the watch
                // loop from processing file-change events.
                let bg_tracker = TaskTracker::noop(info.into_owned());
                let (bg_callback, _) = tokio::sync::oneshot::channel();
                tokio::spawn(async move {
                    let _outcome = exec_context
                        .execute(parent_span.id(), bg_tracker, task_handle, bg_callback)
                        .await;
                    manager.stop_tasks(&with_tasks).await;
                });
            } else {
                let tracker = visitor.run_tracker.track_task(info.into_owned());
                tasks.push(tokio::spawn(async move {
                    let outcome = exec_context
                        .execute(parent_span.id(), tracker, task_handle, callback)
                        .await;
                    manager.stop_tasks(&with_tasks).await;
                    outcome
                }));
            }
        }
        Ok(())
    }
}
