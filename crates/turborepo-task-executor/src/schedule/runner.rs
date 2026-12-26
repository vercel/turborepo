//! Running one dispatched task: its execution mode, executor, and outcome.

use tracing::{Span, debug};
use turborepo_env::EnvironmentVariableMap;
use turborepo_log::{RunErrorScope, RunEvent, TrackedErrors};
use turborepo_repository::package_graph::PackageName;
use turborepo_run_cache::TaskCacheContext;
use turborepo_run_summary::TaskTracker;
use turborepo_task_hash::{ComputedHashes, Error as TaskHashError, HashPlan, PrecomputedTask};
use turborepo_task_id::TaskId;
use turborepo_telemetry::events::generic::GenericEventBuilder;

use super::{
    Error, ExecContextFactory, Scheduler, TaskJoinHandle, TaskSignal, recursive_root_script,
};
use crate::TaskGraph;

/// Executes the tasks a scheduler dispatches and returns their outcomes.
///
/// The runner owns the run's execution mode so the scheduler only schedules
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

    /// Starts one task once its dependencies are satisfied and returns the
    /// handle that yields its outcome, if this task has a tracked outcome.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn start(
        &self,
        scheduler: &Scheduler<'_>,
        info: TaskId<'static>,
        engine: &TaskGraph,
        task_hashes: &mut ComputedHashes,
        factory: &ExecContextFactory<'_>,
        telemetry: &GenericEventBuilder,
        mut signal: TaskSignal,
    ) -> Result<Option<TaskJoinHandle>, Error> {
        let parent = Span::current();
        let span = tracing::debug_span!(parent: &parent, "queue_task", task = %info);
        let _enter = span.enter();
        let package_name = PackageName::from(info.package());

        let Some(package_context) = scheduler
            .repo
            .pkg_dep_graph
            .package_task_context(&package_name)
        else {
            return Err(Error::MissingPackage {
                package_name: package_name.clone(),
                task_id: info,
            });
        };
        if let Some(error) = recursive_root_script(&info, &package_context) {
            scheduler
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
                        scheduler.dependency_output_hashes(engine, &info)?;
                    let facts = scheduler.hash_plan.resolve(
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
            scheduler.run_cache.task_cache(TaskCacheContext {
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
            let run_events = scheduler.grouping_layer.run_event_sender();
            let handle =
                tokio::spawn(
                    async move { Ok(dry_run_exec_context.execute_dry_run(&run_events).await) },
                );
            // Dry runs check cache existence without producing outputs, so
            // dependents do not wait for them.
            signal.finish(Ok(()));
            Ok(Some(handle))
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
                    scheduler.task_hook.clone(),
                )?
            };
            let Some(mut exec_context) = exec_context else {
                signal.finish(Ok(()));
                return Ok(None);
            };

            let task_id_str = info.to_string();
            let task_prefix = scheduler.prefix(&info);
            // The display label always includes the task name for
            // CI group markers, even when log_prefix is None.
            let display_label = if scheduler.exec.single_package {
                info.task().to_string()
            } else {
                format!("{}:{}", info.package(), info.task())
            };
            let task_handle = scheduler
                .grouping_layer
                .task_with_label(&task_id_str, display_label);
            scheduler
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
            let manager = scheduler.manager.clone();

            if self.is_watch && task_definition.persistent {
                // In watch mode, persistent tasks are "fire-and-forget":
                // signal success to the scheduler immediately so dependent
                // tasks can proceed, then run the executor in a detached
                // background task. The child process stays tracked by
                // the ProcessManager for later stop_tasks() calls.
                signal.finish(Ok(()));
                // Use a no-op tracker for the detached task: its outcome is
                // not part of this run's summary, and the persistent process
                // never exits while the watch run is still building its
                // summary.
                let bg_tracker = TaskTracker::noop(info);
                tokio::spawn(async move {
                    let _outcome = exec_context
                        .execute(parent_span.id(), bg_tracker, task_handle, |_| {})
                        .await;
                    manager.stop_tasks(&with_tasks).await;
                });
                Ok(None)
            } else {
                let tracker = scheduler.run_tracker.track_task(info);
                let handle = tokio::spawn(async move {
                    let mut signal = signal;
                    let outcome = exec_context
                        .execute(parent_span.id(), tracker, task_handle, move |result| {
                            signal.finish(result)
                        })
                        .await;
                    manager.stop_tasks(&with_tasks).await;
                    outcome
                });
                Ok(Some(handle))
            }
        }
    }
}
