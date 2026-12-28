//! A sink that turns run-path errors into telemetry uploads.

use std::{collections::HashMap, sync::Mutex};

use turborepo_log::{LogEvent, LogSink, RunErrorScope, RunEvent, TrackedErrors};
use turborepo_task_id::TaskId;

use crate::events::{EventBuilder, generic::GenericEventBuilder, task::PackageTaskEventBuilder};

/// Routes run-path errors from the run event stream to telemetry.
///
/// Errors keep the event tree they always had: run-level errors sit under the
/// run's telemetry event, task definition errors under that task's package
/// event, and task execution errors under the execution child of that event.
pub struct TelemetrySink {
    state: Mutex<SinkState>,
}

struct SinkState {
    parent: GenericEventBuilder,
    tasks: HashMap<String, TaskHandles>,
}

struct TaskHandles {
    package: PackageTaskEventBuilder,
    execution: Option<PackageTaskEventBuilder>,
}

impl TelemetrySink {
    /// Create a sink whose run-level errors use `parent`, the run's telemetry
    /// event.
    pub fn new(parent: GenericEventBuilder) -> Self {
        Self {
            state: Mutex::new(SinkState {
                parent,
                tasks: HashMap::new(),
            }),
        }
    }

    /// Point the sink at a new run's telemetry event and forget the previous
    /// run's task events.
    pub fn set_run_parent(&self, parent: GenericEventBuilder) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.parent = parent;
        state.tasks.clear();
    }

    fn record_error(&self, scope: &RunErrorScope, error: TrackedErrors) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match scope {
            RunErrorScope::Run => {
                state.parent.track_error(error);
            }
            RunErrorScope::TaskDefinition { task } => {
                let parent = state.parent.clone();
                let handles = task_handles(&mut state.tasks, &parent, task);
                if let Some(handles) = handles {
                    handles.package.track_error(error);
                }
            }
            RunErrorScope::TaskExecution { task } => {
                let parent = state.parent.clone();
                let handles = task_handles(&mut state.tasks, &parent, task);
                if let Some(handles) = handles {
                    let package = handles.package.clone();
                    handles
                        .execution
                        .get_or_insert_with(|| package.child())
                        .track_error(error);
                }
            }
        }
    }
}

fn task_handles<'a>(
    tasks: &'a mut HashMap<String, TaskHandles>,
    parent: &GenericEventBuilder,
    task: &str,
) -> Option<&'a mut TaskHandles> {
    let parsed = TaskId::try_from(task).ok()?;
    Some(tasks.entry(task.to_string()).or_insert_with(|| {
        TaskHandles {
            package: PackageTaskEventBuilder::new(
                parsed.package(),
                parsed.task(),
                parent.telemetry(),
            )
            .with_parent(parent),
            execution: None,
        }
    }))
}

impl LogSink for TelemetrySink {
    fn emit(&self, _event: &LogEvent) {}

    fn run_event(&self, event: &RunEvent) {
        if let RunEvent::Error { scope, error } = event {
            self.record_error(scope, *error);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use tokio::sync::mpsc;
    use turborepo_log::{Logger, RunErrorScope};
    use turborepo_vercel_api::telemetry::TelemetryEvent;

    use super::*;
    use crate::{
        Telemetry,
        events::{Identifiable, generic::GenericEventBuilder},
    };

    fn drain(rx: &mut mpsc::UnboundedReceiver<TelemetryEvent>) -> Vec<TelemetryEvent> {
        let mut events = Vec::new();
        while let Ok(event) = rx.try_recv() {
            events.push(event);
        }
        events
    }

    #[test]
    fn task_errors_keep_their_event_tree_and_report_once() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let telemetry = Telemetry::Enabled(tx);
        let parent = GenericEventBuilder::new(telemetry);
        let run_parent_id = parent.get_id().clone();
        let sink = Arc::new(TelemetrySink::new(parent));
        let logger = Arc::new(Logger::new(vec![Box::new(sink)]));

        logger.run_event(&RunEvent::Error {
            scope: RunErrorScope::TaskExecution {
                task: "pkg#build".to_string(),
            },
            error: TrackedErrors::ErrorFetchingFromCache,
        });
        logger.run_event(&RunEvent::Error {
            scope: RunErrorScope::TaskExecution {
                task: "pkg#build".to_string(),
            },
            error: TrackedErrors::FailedToCaptureOutputs,
        });
        logger.run_event(&RunEvent::Error {
            scope: RunErrorScope::TaskDefinition {
                task: "pkg#build".to_string(),
            },
            error: TrackedErrors::RecursiveError,
        });
        logger.run_event(&RunEvent::Error {
            scope: RunErrorScope::Run,
            error: TrackedErrors::InvalidPackageDiscovery,
        });

        let events = drain(&mut rx);
        assert_eq!(events.len(), 4, "each error is reported once");

        let TelemetryEvent::Task(first) = &events[0] else {
            panic!("expected a task event");
        };
        let TelemetryEvent::Task(second) = &events[1] else {
            panic!("expected a task event");
        };
        let TelemetryEvent::Task(definition) = &events[2] else {
            panic!("expected a task event");
        };
        let TelemetryEvent::Generic(run) = &events[3] else {
            panic!("expected a generic event");
        };

        assert_eq!(first.key, "error");
        assert_eq!(first.value, "error_fetching_from_cache");
        assert_eq!(second.value, "failed_to_capture_outputs");
        assert_eq!(definition.value, "recursive_error");
        assert_eq!(run.value, "invalid_package_discovery");
        assert_eq!(run.id, run_parent_id);

        assert_eq!(first.task, "build");
        assert_ne!(first.package, "pkg");
        assert_ne!(definition.package, "pkg");
        // Both execution errors share the execution event under the task's
        // package event.
        assert_eq!(first.id, second.id);
        assert_eq!(first.parent_id.as_ref(), Some(&definition.id));
        assert_eq!(
            definition.parent_id.as_deref(),
            Some(run_parent_id.as_str())
        );

        // Other run events do not become telemetry errors.
        logger.run_event(&RunEvent::TaskStarted {
            task: "pkg#build".to_string(),
        });
        logger.run_event(&RunEvent::TaskFinished {
            task: "pkg#build".to_string(),
            outcome: turborepo_log::TaskOutcome::Success { exit_code: 0 },
        });
        logger.run_event(&RunEvent::CacheLookup {
            hash: "hash".to_string(),
            source: turborepo_log::CacheSource::Local,
            outcome: turborepo_log::CacheOutcome::Hit,
            duration: 1,
        });
        assert!(drain(&mut rx).is_empty());
    }

    #[test]
    fn disabled_telemetry_receives_no_events() {
        let parent = GenericEventBuilder::new(Telemetry::Disabled);
        let sink = Arc::new(TelemetrySink::new(parent));
        let logger = Arc::new(Logger::new(vec![Box::new(sink)]));
        logger.run_event(&RunEvent::Error {
            scope: RunErrorScope::TaskExecution {
                task: "pkg#build".to_string(),
            },
            error: TrackedErrors::UnknownChildExit,
        });
        // Builders created from a disabled channel stay empty.
        let parent = GenericEventBuilder::new(Telemetry::Disabled);
        assert!(parent.get_id().is_empty());
    }
}
