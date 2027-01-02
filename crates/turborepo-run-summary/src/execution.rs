use std::fmt;
#[cfg(test)]
use std::{collections::HashMap, sync::Arc};

use chrono::{DateTime, Local};
use serde::Serialize;
#[cfg(test)]
use tokio::sync::mpsc;
use turbopath::{AbsoluteSystemPathBuf, AnchoredSystemPath};
#[cfg(test)]
use turborepo_log::{LogEvent, LogSink, SinkRegistration};
use turborepo_log::{RunEvent, RunEventSender, TaskOutcome};
use turborepo_style::{BOLD, BOLD_GREEN, BOLD_RED, ColorConfig, color};
use turborepo_task_id::TaskId;

use crate::{TurboDuration, task::TaskExecutionSummary};

#[cfg(test)]
struct ExecutionTracker {
    state_thread: tokio::task::JoinHandle<SummaryState>,
    sender: mpsc::UnboundedSender<TrackerMessage>,
    registration: Option<SinkRegistration>,
}

#[cfg(test)]
impl fmt::Debug for ExecutionTracker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExecutionTracker")
            .field("attached", &self.registration.is_some())
            .finish()
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecutionSummary<'a> {
    command: String,
    #[serde(rename = "repoPath")]
    repo_path: &'a AnchoredSystemPath,
    success: usize,
    failed: usize,
    cached: usize,
    attempted: usize,
    pub start_time: i64,
    pub end_time: i64,
    #[serde(skip)]
    duration: TurboDuration,
    pub exit_code: i32,
}

impl<'a> ExecutionSummary<'a> {
    pub fn new(
        command: String,
        state: SummaryState,
        package_inference_root: Option<&'a AnchoredSystemPath>,
        exit_code: i32,
        start_time: DateTime<Local>,
        end_time: DateTime<Local>,
    ) -> Self {
        let duration = TurboDuration::new(&start_time, &end_time);
        Self {
            command,
            success: state.success,
            failed: state.failed,
            cached: state.cached,
            attempted: state.attempted,
            repo_path: package_inference_root.unwrap_or_else(|| AnchoredSystemPath::empty()),
            start_time: start_time.timestamp_millis(),
            end_time: end_time.timestamp_millis(),
            duration,
            exit_code,
        }
    }

    /// We implement this on `ExecutionSummary` and not `RunSummary` because
    /// the `execution` field is nullable (due to normalize).
    pub fn print<T: TaskSummaryInfo>(
        &self,
        ui: ColorConfig,
        path: AbsoluteSystemPathBuf,
        failed_tasks: Vec<&T>,
    ) {
        let maybe_full_turbo = if self.is_full_turbo() {
            ui.rainbow(">>> FULL TURBO").to_string()
        } else {
            String::new()
        };

        let mut line_data = vec![
            (
                "Tasks",
                format!(
                    "{}, {} total",
                    color!(ui, BOLD_GREEN, "{} successful", self.successful()),
                    self.attempted
                ),
            ),
            (
                "Cached",
                format!(
                    "{}, {} total",
                    color!(ui, BOLD, "{} cached", self.cached),
                    self.attempted
                )
                .to_string(),
            ),
            (
                "Time",
                format!(
                    "{} {}",
                    color!(ui, BOLD, "{}", self.duration),
                    maybe_full_turbo
                ),
            ),
        ];

        if path.exists() {
            line_data.push(("Summary", path.to_string()));
        }

        if !failed_tasks.is_empty() {
            let mut formatted: Vec<_> = failed_tasks
                .iter()
                .map(|task| color!(ui, BOLD_RED, "{}", task.task_id()).to_string())
                .collect();
            formatted.sort();
            line_data.push(("Failed", formatted.join(", ")));
        }

        let max_length = line_data
            .iter()
            .map(|(header, _)| header.len())
            .max()
            .unwrap_or_default();

        if self.attempted == 0 {
            turborepo_log::warn(
                turborepo_log::Source::turbo(turborepo_log::Subsystem::Summary),
                "No tasks were executed as part of this run.",
            )
            .emit();
        }

        turborepo_log::info(
            turborepo_log::Source::turbo(turborepo_log::Subsystem::Summary),
            "",
        )
        .emit();
        for (header, trailer) in &line_data {
            turborepo_log::info(
                turborepo_log::Source::turbo(turborepo_log::Subsystem::Summary),
                format!(
                    "{}",
                    color!(
                        ui,
                        BOLD,
                        "{}{}:    {}",
                        " ".repeat(max_length - header.len()),
                        header,
                        trailer
                    )
                ),
            )
            .emit();
        }
        turborepo_log::info(
            turborepo_log::Source::turbo(turborepo_log::Subsystem::Summary),
            "",
        )
        .emit();
    }

    fn successful(&self) -> usize {
        self.success + self.cached
    }

    pub(crate) fn is_full_turbo(&self) -> bool {
        self.cached == self.attempted && self.attempted > 0
    }

    pub(crate) fn success(&self) -> usize {
        self.success
    }

    pub(crate) fn attempted(&self) -> usize {
        self.attempted
    }

    pub(crate) fn failed(&self) -> usize {
        self.failed
    }

    pub(crate) fn cached(&self) -> usize {
        self.cached
    }
}

/// Trait for types that can provide task summary information for printing
pub trait TaskSummaryInfo {
    fn task_id(&self) -> &TaskId<'static>;
}

/// The final states of all task executions
#[derive(Debug, Default, Clone)]
pub struct SummaryState {
    pub attempted: usize,
    pub failed: usize,
    pub cached: usize,
    pub success: usize,
    pub tasks: Vec<TaskState>,
}

#[derive(Debug, Clone)]
pub struct TaskState {
    pub task_id: TaskId<'static>,
    pub execution: Option<TaskExecutionSummary>,
}

impl TaskSummaryInfo for TaskState {
    fn task_id(&self) -> &TaskId<'static> {
        &self.task_id
    }
}

/// A started attempt that owes its run exactly one terminal task event.
struct OpenAttempt {
    events: Option<RunEventSender>,
    task_id: TaskId<'static>,
    reported: bool,
}

impl OpenAttempt {
    fn report(&mut self, outcome: TaskOutcome) {
        if self.reported {
            return;
        }
        self.reported = true;
        if let Some(events) = &self.events {
            events.emit(RunEvent::TaskFinished {
                task: self.task_id.to_string(),
                outcome,
            });
        }
    }
}

impl Drop for OpenAttempt {
    fn drop(&mut self) {
        self.report(TaskOutcome::Canceled);
    }
}

/// A tracker constructed for each task and used to communicate task events back
/// to the execution summary.
pub struct TaskTracker<T> {
    events: Option<RunEventSender>,
    started_at: T,
    task_id: TaskId<'static>,
    attempt: Option<OpenAttempt>,
}

#[cfg(test)]
enum TrackerMessage {
    Started {
        task_id: TaskId<'static>,
        at: i64,
    },
    Finished {
        task_id: TaskId<'static>,
        outcome: TaskOutcome,
        at: i64,
    },
}

#[cfg(test)]
struct ExecutionSink {
    sender: mpsc::UnboundedSender<TrackerMessage>,
}

#[cfg(test)]
impl LogSink for ExecutionSink {
    fn emit(&self, _event: &LogEvent) {}

    fn run_event(&self, event: &RunEvent) {
        match event {
            RunEvent::TaskStarted { task } => {
                let Ok(task_id) = TaskId::try_from(task.as_str()) else {
                    return;
                };
                let _ = self.sender.send(TrackerMessage::Started {
                    task_id: task_id.into_owned(),
                    at: Local::now().timestamp_millis(),
                });
            }
            RunEvent::TaskFinished { task, outcome } => {
                let Ok(task_id) = TaskId::try_from(task.as_str()) else {
                    return;
                };
                let _ = self.sender.send(TrackerMessage::Finished {
                    task_id: task_id.into_owned(),
                    outcome: outcome.clone(),
                    at: Local::now().timestamp_millis(),
                });
            }
            RunEvent::CacheLookup { .. } | RunEvent::Error { .. } | RunEvent::RunCompleted(_) => {}
        }
    }
}

#[cfg(test)]
impl Default for ExecutionTracker {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
impl ExecutionTracker {
    fn new() -> Self {
        let (sender, mut receiver) = mpsc::unbounded_channel::<TrackerMessage>();
        let state_thread = tokio::spawn(async move {
            let mut state = SummaryState::default();
            let mut started = HashMap::new();
            while let Some(message) = receiver.recv().await {
                match message {
                    TrackerMessage::Started { task_id, at } => {
                        state.attempted += 1;
                        started.insert(task_id, at);
                    }
                    TrackerMessage::Finished {
                        task_id,
                        outcome,
                        at,
                    } => match outcome {
                        TaskOutcome::Success { exit_code } => {
                            state.success += 1;
                            let start_time = started.remove(&task_id).unwrap_or(at);
                            state.tasks.push(TaskState {
                                task_id,
                                execution: Some(TaskExecutionSummary {
                                    start_time,
                                    end_time: at,
                                    exit_code: Some(exit_code),
                                    error: None,
                                }),
                            });
                        }
                        TaskOutcome::CacheHit => {
                            state.cached += 1;
                            let start_time = started.remove(&task_id).unwrap_or(at);
                            state.tasks.push(TaskState {
                                task_id,
                                execution: Some(TaskExecutionSummary {
                                    start_time,
                                    end_time: at,
                                    exit_code: Some(0),
                                    error: None,
                                }),
                            });
                        }
                        TaskOutcome::Failed { exit_code, error } => {
                            state.failed += 1;
                            let start_time = started.remove(&task_id).unwrap_or(at);
                            state.tasks.push(TaskState {
                                task_id,
                                execution: Some(TaskExecutionSummary {
                                    start_time,
                                    end_time: at,
                                    exit_code,
                                    error: Some(error),
                                }),
                            });
                        }
                        TaskOutcome::Canceled => {
                            started.remove(&task_id);
                        }
                        TaskOutcome::DryRun => {
                            state.tasks.push(TaskState {
                                task_id,
                                execution: None,
                            });
                        }
                    },
                }
            }
            state
        });

        Self {
            state_thread,
            sender,
            registration: None,
        }
    }

    fn attach(&mut self, events: &RunEventSender) {
        if self.registration.is_some() {
            return;
        }
        let sink = Arc::new(ExecutionSink {
            sender: self.sender.clone(),
        });
        self.registration = Some(events.add_sink(sink));
    }

    async fn finish(self) -> Result<SummaryState, tokio::task::JoinError> {
        let Self {
            state_thread,
            sender,
            registration,
        } = self;
        drop(registration);
        drop(sender);

        let summary_state = state_thread.await?;

        Ok(summary_state)
    }
}

impl TaskTracker<()> {
    pub(crate) fn new(events: Option<RunEventSender>, task_id: TaskId<'static>) -> Self {
        TaskTracker {
            events,
            started_at: (),
            task_id,
            attempt: None,
        }
    }

    /// Create a tracker whose events are silently discarded.
    /// Used for fire-and-forget persistent tasks in watch mode where the
    /// real tracker must be dropped to unblock `ExecutionTracker::finish()`.
    pub fn noop(task_id: TaskId<'static>) -> Self {
        Self {
            events: None,
            task_id,
            started_at: (),
            attempt: None,
        }
    }

    pub async fn start(self) -> TaskTracker<DateTime<Local>> {
        let TaskTracker {
            events, task_id, ..
        } = self;
        let started_at = Local::now();
        if let Some(events) = &events {
            events.emit(RunEvent::TaskStarted {
                task: task_id.to_string(),
            });
        }
        let attempt = OpenAttempt {
            events: events.clone(),
            task_id: task_id.clone(),
            reported: false,
        };
        TaskTracker {
            events: None,
            started_at,
            task_id,
            attempt: Some(attempt),
        }
    }

    pub async fn dry_run(self) {
        if let Some(events) = &self.events {
            events.emit(RunEvent::TaskFinished {
                task: self.task_id.to_string(),
                outcome: TaskOutcome::DryRun,
            });
        }
    }
}

impl TaskTracker<chrono::DateTime<Local>> {
    pub fn cancel(mut self) {
        self.report(TaskOutcome::Canceled);
    }

    pub async fn cached(mut self) -> TaskExecutionSummary {
        let ended_at = Local::now();
        let execution = TaskExecutionSummary {
            start_time: self.started_at.timestamp_millis(),
            end_time: ended_at.timestamp_millis(),
            exit_code: Some(0),
            error: None,
        };
        self.report(TaskOutcome::CacheHit);
        execution
    }

    pub async fn build_succeeded(mut self, exit_code: i32) -> TaskExecutionSummary {
        let ended_at = Local::now();
        let execution = TaskExecutionSummary {
            start_time: self.started_at.timestamp_millis(),
            end_time: ended_at.timestamp_millis(),
            exit_code: Some(exit_code),
            error: None,
        };
        self.report(TaskOutcome::Success { exit_code });
        execution
    }

    pub async fn build_failed(
        mut self,
        exit_code: Option<i32>,
        error: impl fmt::Display,
    ) -> TaskExecutionSummary {
        let ended_at = Local::now();
        let error = error.to_string();
        let execution = TaskExecutionSummary {
            start_time: self.started_at.timestamp_millis(),
            end_time: ended_at.timestamp_millis(),
            exit_code,
            error: Some(error.clone()),
        };
        self.report(TaskOutcome::Failed { exit_code, error });
        execution
    }

    fn report(&mut self, outcome: TaskOutcome) {
        if let Some(mut attempt) = self.attempt.take() {
            attempt.report(outcome);
        }
    }
}

#[cfg(test)]
mod test {
    use chrono::Duration;
    use serde_json::json;
    use test_case::test_case;
    use turborepo_log::Logger;

    use super::*;

    fn attached() -> (ExecutionTracker, RunEventSender) {
        let mut summary = ExecutionTracker::new();
        let events = RunEventSender::new(Arc::new(Logger::new(vec![])));
        summary.attach(&events);
        (summary, events)
    }

    #[tokio::test]
    async fn test_multiple_tasks() -> Result<(), Box<dyn std::error::Error>> {
        let (summary, events) = attached();
        let foo = TaskId::new("foo", "build");
        let bar = TaskId::new("bar", "build");
        let baz = TaskId::new("baz", "build");
        let boo = TaskId::new("boo", "build");
        let mut tasks = Vec::new();
        {
            let tracker = TaskTracker::new(Some(events.clone()), foo.clone());
            tasks.push(tokio::spawn(async move {
                let tracker = tracker.start().await;
                tracker.build_succeeded(0).await;
            }));
        }
        {
            let tracker = TaskTracker::new(Some(events.clone()), bar.clone());
            tasks.push(tokio::spawn(async move {
                let tracker = tracker.start().await;
                tracker.cached().await;
            }));
        }
        {
            let tracker = TaskTracker::new(Some(events.clone()), baz.clone());
            tasks.push(tokio::spawn(async move {
                let tracker = tracker.start().await;
                tracker.build_failed(Some(1), "big bad error").await;
            }));
        }
        {
            let tracker = TaskTracker::new(Some(events.clone()), boo.clone());
            tasks.push(tokio::spawn(async move {
                let tracker = tracker.start().await;
                tracker.cancel();
            }));
        }
        for task in tasks {
            task.await?;
        }

        let state = summary.finish().await?;
        assert_eq!(state.attempted, 4);
        assert_eq!(state.cached, 1);
        assert_eq!(state.failed, 1);
        assert_eq!(state.success, 1);
        let Some(foo_state) = state.tasks.iter().find(|task| task.task_id == foo) else {
            panic!("foo task should be present");
        };
        assert_eq!(
            foo_state
                .execution
                .as_ref()
                .map(|execution| execution.exit_code),
            Some(Some(0))
        );
        let Some(bar_state) = state.tasks.iter().find(|task| task.task_id == bar) else {
            panic!("bar task should be present");
        };
        assert_eq!(
            bar_state
                .execution
                .as_ref()
                .map(|execution| execution.exit_code),
            Some(Some(0))
        );
        let Some(baz_state) = state.tasks.iter().find(|task| task.task_id == baz) else {
            panic!("baz task should be present");
        };
        assert_eq!(
            baz_state
                .execution
                .as_ref()
                .map(|execution| execution.exit_code),
            Some(Some(1))
        );
        let boo_state = state.tasks.iter().find(|task| task.task_id == boo);
        assert!(
            boo_state.is_none(),
            "canceling doesn't produce execution data"
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_timing() -> Result<(), Box<dyn std::error::Error>> {
        let (summary, events) = attached();
        let tracker = TaskTracker::new(Some(events), TaskId::new("foo", "build"));
        let post_construction_time = Local::now().timestamp_millis();
        let sleep_duration = Duration::milliseconds(5);
        tokio::time::sleep(sleep_duration.to_std()?).await;

        let tracker = tracker.start().await;

        tokio::time::sleep(sleep_duration.to_std()?).await;
        tracker.build_succeeded(0).await;
        let mut state = summary.finish().await?;
        assert_eq!(state.tasks.len(), 1);
        let Some(task_state) = state.tasks.pop() else {
            panic!("task state should exist");
        };
        let Some(summary) = task_state.execution else {
            panic!("task execution should exist");
        };
        assert!(
            post_construction_time < summary.start_time,
            "tracker start time should start when start is called"
        );
        assert!(
            summary.start_time + sleep_duration.num_milliseconds() <= summary.end_time,
            "tracker end should be at least as long as the time between calls"
        );
        Ok(())
    }

    #[test_case(
        TaskExecutionSummary {
            start_time: 123,
            end_time: 234,
            exit_code: Some(0),
            error: None
        },
        json!({ "startTime": 123, "endTime": 234, "exitCode": 0 })
        ; "success"
    )]
    #[test_case(
        TaskExecutionSummary {
            start_time: 123,
            end_time: 234,
            exit_code: Some(1),
            error: Some("cannot find anything".into()),
        },
        json!({ "startTime": 123, "endTime": 234, "exitCode": 1, "error": "cannot find anything" })
        ; "failure"
    )]
    #[test_case(
        TaskExecutionSummary {
            start_time: 123,
            end_time: 234,
            exit_code: None,
            error: Some("spawn failed".into()),
        },
        json!({ "startTime": 123, "endTime": 234, "exitCode": null, "error": "spawn failed" })
        ; "failure without exit code"
    )]
    fn test_serialization(
        value: TaskExecutionSummary,
        expected: serde_json::Value,
    ) -> Result<(), serde_json::Error> {
        let serialized = serde_json::to_value(&value)?;
        assert_eq!(serialized, expected);
        let obj = serialized.as_object().unwrap();
        assert_eq!(obj.contains_key("error"), value.error.is_some());
        assert!(obj.contains_key("exitCode"));
        assert_eq!(value.is_failure(), value.exit_code != Some(0));
        Ok(())
    }

    #[tokio::test]
    async fn test_failed_tasks_identifiable_from_task_state()
    -> Result<(), Box<dyn std::error::Error>> {
        let (summary, events) = attached();
        let success_task = TaskId::new("app", "build");
        let fail_task = TaskId::new("lib", "build");
        let cached_task = TaskId::new("utils", "build");

        let mut handles = Vec::new();
        {
            let tracker = TaskTracker::new(Some(events.clone()), success_task.clone());
            handles.push(tokio::spawn(async move {
                tracker.start().await.build_succeeded(0).await;
            }));
        }
        {
            let tracker = TaskTracker::new(Some(events.clone()), fail_task.clone());
            handles.push(tokio::spawn(async move {
                tracker.start().await.build_failed(Some(1), "uh oh").await;
            }));
        }
        {
            let tracker = TaskTracker::new(Some(events.clone()), cached_task.clone());
            handles.push(tokio::spawn(async move {
                tracker.start().await.cached().await;
            }));
        }
        for h in handles {
            h.await?;
        }

        let state = summary.finish().await?;

        let failed: Vec<&TaskState> = state
            .tasks
            .iter()
            .filter(|t| t.execution.as_ref().is_some_and(|e| e.is_failure()))
            .collect();
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0].task_id, fail_task);

        assert_eq!(state.attempted, 3);
        assert_eq!(state.failed, 1);
        assert_eq!(state.success, 1);
        assert_eq!(state.cached, 1);
        Ok(())
    }

    #[tokio::test]
    async fn attaching_twice_does_not_double_count_events() -> Result<(), Box<dyn std::error::Error>>
    {
        let mut summary = ExecutionTracker::new();
        let events = RunEventSender::new(Arc::new(Logger::new(vec![])));
        summary.attach(&events);
        summary.attach(&events);
        let task = TaskId::new("pkg", "build");
        let tracker = TaskTracker::new(Some(events), task);
        tracker.start().await.build_succeeded(0).await;
        let state = summary.finish().await?;
        assert_eq!(state.attempted, 1);
        assert_eq!(state.success, 1);
        assert_eq!(state.tasks.len(), 1);
        Ok(())
    }

    #[derive(Default)]
    struct RunEventLog(std::sync::Mutex<Vec<RunEvent>>);

    impl LogSink for RunEventLog {
        fn emit(&self, _event: &LogEvent) {}

        fn run_event(&self, event: &RunEvent) {
            self.0.lock().unwrap().push(event.clone());
        }
    }

    #[tokio::test]
    async fn dropping_a_started_tracker_reports_one_cancellation() {
        let capture = Arc::new(RunEventLog::default());
        let events = RunEventSender::new(Arc::new(Logger::new(vec![Box::new(capture.clone())])));
        let task = TaskId::new("pkg", "build");
        let tracker = TaskTracker::new(Some(events), task.clone());
        let tracker = tracker.start().await;
        drop(tracker);

        let events = capture.0.lock().unwrap().clone();
        assert_eq!(
            events,
            vec![
                RunEvent::TaskStarted {
                    task: task.to_string()
                },
                RunEvent::TaskFinished {
                    task: task.to_string(),
                    outcome: TaskOutcome::Canceled,
                },
            ]
        );
    }

    #[tokio::test]
    async fn finished_tracker_reports_one_terminal_outcome() {
        let capture = Arc::new(RunEventLog::default());
        let events = RunEventSender::new(Arc::new(Logger::new(vec![Box::new(capture.clone())])));
        let task = TaskId::new("pkg", "build");
        let tracker = TaskTracker::new(Some(events), task.clone());
        tracker.start().await.build_succeeded(0).await;

        let events = capture.0.lock().unwrap().clone();
        assert_eq!(
            events,
            vec![
                RunEvent::TaskStarted {
                    task: task.to_string()
                },
                RunEvent::TaskFinished {
                    task: task.to_string(),
                    outcome: TaskOutcome::Success { exit_code: 0 },
                },
            ]
        );
    }

    #[tokio::test]
    async fn dry_run_records_task_without_execution_or_attempt()
    -> Result<(), Box<dyn std::error::Error>> {
        let (summary, events) = attached();
        let task = TaskId::new("pkg", "build");
        let tracker = TaskTracker::new(Some(events), task.clone());
        tracker.dry_run().await;
        let state = summary.finish().await?;
        assert_eq!(state.attempted, 0);
        assert_eq!(state.tasks.len(), 1);
        assert_eq_task(&state, &task);
        Ok(())
    }

    fn assert_eq_task(state: &SummaryState, task: &TaskId<'static>) {
        let Some(task_state) = state.tasks.iter().find(|state| &state.task_id == task) else {
            panic!("task state should exist");
        };
        assert!(task_state.execution.is_none());
    }

    #[test]
    fn test_execution_summary_stats_from_state() {
        use turbopath::AnchoredSystemPath;

        let state = SummaryState {
            attempted: 10,
            failed: 2,
            cached: 5,
            success: 3,
            tasks: vec![],
        };

        let start = Local::now() - Duration::seconds(5);
        let end = Local::now();
        let summary = ExecutionSummary::new(
            "turbo run build".to_string(),
            state,
            Some(AnchoredSystemPath::empty()),
            1,
            start,
            end,
        );

        assert_eq!(summary.successful(), 8);
        assert_eq!(summary.attempted, 10);
        assert_eq!(summary.failed, 2);
        assert_eq!(summary.cached, 5);
        assert_eq!(summary.exit_code, 1);
        assert!(!summary.is_full_turbo());

        let zero_tasks = ExecutionSummary::new(
            "turbo run build".to_string(),
            SummaryState::default(),
            None,
            0,
            start,
            end,
        );
        assert!(!zero_tasks.is_full_turbo());

        let all_cached = ExecutionSummary::new(
            "turbo run build".to_string(),
            SummaryState {
                attempted: 3,
                failed: 0,
                cached: 3,
                success: 0,
                tasks: vec![],
            },
            None,
            0,
            start,
            end,
        );
        assert!(all_cached.is_full_turbo());
        assert_eq!(all_cached.successful(), 3);
    }

    // Regression tests for https://github.com/vercel/turborepo/issues/11527
    //
    // The crash occurs when a tracker tries to send to the state thread
    // after its receiver has been dropped (e.g. during tokio runtime shutdown).
    // These tests verify that every send site handles a dead receiver
    // gracefully instead of panicking.
    fn sink_with_dead_channel() -> ExecutionSink {
        let (sender, receiver) = mpsc::unbounded_channel::<TrackerMessage>();
        drop(receiver);
        ExecutionSink { sender }
    }

    #[test]
    fn run_events_with_dead_receiver_do_not_panic() {
        let sink = sink_with_dead_channel();
        for event in [
            RunEvent::TaskStarted {
                task: "pkg#build".to_string(),
            },
            RunEvent::TaskFinished {
                task: "pkg#build".to_string(),
                outcome: TaskOutcome::Success { exit_code: 0 },
            },
            RunEvent::TaskFinished {
                task: "pkg#build".to_string(),
                outcome: TaskOutcome::CacheHit,
            },
            RunEvent::TaskFinished {
                task: "pkg#build".to_string(),
                outcome: TaskOutcome::Failed {
                    exit_code: Some(1),
                    error: "error".to_string(),
                },
            },
            RunEvent::TaskFinished {
                task: "pkg#build".to_string(),
                outcome: TaskOutcome::Canceled,
            },
            RunEvent::TaskFinished {
                task: "pkg#build".to_string(),
                outcome: TaskOutcome::DryRun,
            },
            RunEvent::CacheLookup {
                hash: "hash".to_string(),
                source: turborepo_log::CacheSource::Local,
                outcome: turborepo_log::CacheOutcome::Hit,
                duration: 1,
            },
        ] {
            sink.run_event(&event);
        }
    }
}
