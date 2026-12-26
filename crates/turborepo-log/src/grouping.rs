//! Per-task output buffering for grouped and passthrough modes.
//!
//! The [`GroupingLayer`] sits between task executors and the [`Logger`],
//! managing per-task buffering. Each task gets a [`TaskHandle`] that
//! either forwards events immediately (passthrough) or buffers them
//! for atomic flush on task completion (grouped).
//!
//! ```text
//! TaskExecutor ──► TaskHandle ──► GroupingLayer ──► Logger ──► Sinks
//! ```

use std::{
    sync::{Arc, Mutex},
    time::SystemTime,
};

use crate::{
    CacheOutcome, LogEvent, Logger, OutputChannel, OutputLogs, RunEvent, RunEventSender, TaskEvent,
    TaskResult,
};

/// Whether task output is streamed immediately or buffered for atomic flush.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroupingMode {
    /// Each write reaches sinks immediately. Used for stream mode
    /// (`--log-order=stream`).
    Passthrough,
    /// All output for a task is buffered and flushed atomically when
    /// the task completes. Used for grouped mode (`--log-order=grouped`).
    Grouped,
}

/// Manages per-task output buffering and dispatches to a [`Logger`].
///
/// Create one per run via [`GroupingLayer::new`], then call
/// [`task`](Self::task) to get a [`TaskHandle`] for each task.
pub struct GroupingLayer {
    logger: Arc<Logger>,
    mode: GroupingMode,
    /// Serializes grouped flushes so concurrent task completions don't
    /// interleave their output on the terminal. Only contended in
    /// grouped mode; passthrough mode never touches this.
    flush_lock: Mutex<()>,
}

impl GroupingLayer {
    /// Create a new grouping layer wrapping the given logger.
    pub fn new(logger: Arc<Logger>, mode: GroupingMode) -> Arc<Self> {
        Arc::new(Self {
            logger,
            mode,
            flush_lock: Mutex::new(()),
        })
    }

    /// Get a reference to the underlying logger.
    pub fn logger(&self) -> &Logger {
        &self.logger
    }

    /// A handle for emitting typed run events to the underlying logger.
    pub fn run_event_sender(&self) -> RunEventSender {
        RunEventSender::new(Arc::clone(&self.logger))
    }

    /// Create a [`TaskHandle`] for a task.
    ///
    /// In passthrough mode the handle forwards directly to the logger.
    /// In grouped mode it buffers until [`TaskHandle::finish`] is called.
    /// Create a [`TaskHandle`] for a task.
    ///
    /// `task_id` is the canonical identifier (e.g., `"my-app#build"`).
    /// `display_label` is used for CI group markers and other
    /// human-facing contexts (e.g., `"my-app:build"`). If not
    /// provided, `task_id` is used.
    pub fn task(self: &Arc<Self>, task_id: impl Into<String>) -> TaskHandle {
        let id = task_id.into();
        let buffer = match self.mode {
            GroupingMode::Passthrough => None,
            GroupingMode::Grouped => Some(Vec::new()),
        };
        TaskHandle {
            display_label: id.clone(),
            task_id: id,
            layer: Arc::clone(self),
            buffer,
        }
    }

    /// Create a [`TaskHandle`] with a separate display label.
    pub fn task_with_label(
        self: &Arc<Self>,
        task_id: impl Into<String>,
        display_label: impl Into<String>,
    ) -> TaskHandle {
        let buffer = match self.mode {
            GroupingMode::Passthrough => None,
            GroupingMode::Grouped => Some(Vec::new()),
        };
        TaskHandle {
            task_id: task_id.into(),
            display_label: display_label.into(),
            layer: Arc::clone(self),
            buffer,
        }
    }
}

/// A buffered item from a task, replayed on [`TaskHandle::finish`].
enum BufferedItem {
    Log(LogEvent),
    Output {
        channel: OutputChannel,
        bytes: Vec<u8>,
        emitted_at: SystemTime,
    },
}

/// Per-task handle for emitting structured events and streaming output.
///
/// In passthrough mode, all calls forward to the logger immediately.
/// In grouped mode, calls are buffered and flushed atomically when
/// [`finish`](Self::finish) is called.
pub struct TaskHandle {
    task_id: String,
    /// Human-facing label for CI group markers. Defaults to `task_id`.
    display_label: String,
    layer: Arc<GroupingLayer>,
    /// `None` in passthrough mode; `Some` in grouped mode.
    buffer: Option<Vec<BufferedItem>>,
}

impl TaskHandle {
    /// Emit a structured log event for this task.
    pub fn emit(&mut self, event: LogEvent) {
        match &mut self.buffer {
            None => self.layer.logger.emit(&event),
            Some(buf) => buf.push(BufferedItem::Log(event)),
        }
    }

    /// Write raw child process output bytes for this task.
    pub fn task_output(&mut self, channel: OutputChannel, bytes: &[u8]) {
        match &mut self.buffer {
            None => {
                self.layer.logger.task_output(&self.task_id, channel, bytes);
            }
            Some(buf) => {
                buf.push(BufferedItem::Output {
                    channel,
                    bytes: bytes.to_vec(),
                    emitted_at: SystemTime::now(),
                });
            }
        }
    }

    /// Report that the task's command started to every sink.
    ///
    /// Dispatched immediately, never through the grouped buffer, so sinks
    /// such as the terminal UI mark the task as running while its process
    /// runs.
    pub fn started(&self, output_logs: OutputLogs) {
        self.layer.logger.task_event(&TaskEvent::Started {
            task: self.task_id.clone(),
            output_logs,
        });
    }

    /// A handle for emitting typed run events to the sinks.
    pub fn run_event_sender(&self) -> RunEventSender {
        self.layer.run_event_sender()
    }

    /// Emit one typed run event to the sinks.
    pub fn run_event(&self, event: &RunEvent) {
        self.layer.logger.run_event(event);
    }

    /// Offer this task's stdin handle to the sinks.
    ///
    /// Returns `None` when a sink kept the handle, or `Some(stdin)` when no
    /// sink wanted it so the caller can hold it open for the life of the task.
    pub fn offer_stdin(
        &self,
        stdin: Box<dyn std::io::Write + Send>,
    ) -> Option<Box<dyn std::io::Write + Send>> {
        self.layer.logger.offer_stdin(&self.task_id, stdin)
    }

    /// Report the task's cache outcome to every sink.
    ///
    /// Dispatched to the sinks immediately, never through the grouped
    /// buffer: a cache status describes a decision that has already
    /// happened, and holding it back until the task ends would show the user
    /// the reason for a hit only after its output.
    pub fn cache_status(
        &self,
        status: impl Into<String>,
        result: CacheOutcome,
        output_logs: OutputLogs,
    ) {
        self.layer.logger.task_event(&TaskEvent::CacheStatus {
            task: self.task_id.clone(),
            status: status.into(),
            result,
            output_logs,
        });
    }

    /// Complete this task, flushing any buffered output and reporting the
    /// terminal result to every sink.
    ///
    /// In grouped mode, acquires the flush lock to prevent interleaving
    /// with other tasks, then replays all buffered events and output
    /// through the logger bracketed by `begin/end_task_group` calls before
    /// emitting [`TaskEvent::Finished`].
    pub fn finish(self, result: TaskResult) {
        let is_error = matches!(result, TaskResult::Failure);
        if let Some(buffer) = self.buffer
            && !buffer.is_empty()
        {
            let _lock = self
                .layer
                .flush_lock
                .lock()
                .unwrap_or_else(|e| e.into_inner());

            self.layer
                .logger
                .begin_task_group(&self.display_label, is_error);

            for event in buffer {
                match event {
                    BufferedItem::Log(e) => self.layer.logger.emit(&e),
                    BufferedItem::Output {
                        channel,
                        bytes,
                        emitted_at,
                    } => {
                        self.layer.logger.task_output_at(
                            &self.task_id,
                            channel,
                            &bytes,
                            emitted_at,
                        );
                    }
                }
            }

            self.layer
                .logger
                .end_task_group(&self.display_label, is_error);
        }

        self.layer.logger.task_event(&TaskEvent::Finished {
            task: self.task_id,
            result,
        });
    }

    /// Create a writer that forwards to [`task_output`](Self::task_output).
    ///
    /// The returned writer implements [`std::io::Write`], making it
    /// compatible with the child process output pipeline. Dropping
    /// the writer releases the mutable borrow on the `TaskHandle`.
    pub fn writer(&mut self, channel: OutputChannel) -> TaskHandleWriter<'_> {
        TaskHandleWriter {
            task_handle: self,
            channel,
        }
    }
}

/// Adapter that implements [`std::io::Write`] by forwarding to
/// [`TaskHandle::task_output`].
pub struct TaskHandleWriter<'a> {
    task_handle: &'a mut TaskHandle,
    channel: OutputChannel,
}

impl std::io::Write for TaskHandleWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.task_handle.task_output(self.channel, buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    };

    use super::*;
    use crate::{Level, LogEvent, LogSink, Source, Subsystem};

    type TimedOutput = (String, OutputChannel, Vec<u8>, SystemTime);

    /// Test sink that records all calls for assertions.
    struct RecordingSink {
        events: Mutex<Vec<LogEvent>>,
        task_events: Mutex<Vec<TaskEvent>>,
        output_chunks: Mutex<Vec<(String, OutputChannel, Vec<u8>)>>,
        timed_output_chunks: Mutex<Vec<TimedOutput>>,
        group_begins: Mutex<Vec<(String, bool)>>,
        group_ends: Mutex<Vec<(String, bool)>>,
    }

    impl RecordingSink {
        fn new() -> Self {
            Self {
                events: Mutex::new(Vec::new()),
                task_events: Mutex::new(Vec::new()),
                output_chunks: Mutex::new(Vec::new()),
                timed_output_chunks: Mutex::new(Vec::new()),
                group_begins: Mutex::new(Vec::new()),
                group_ends: Mutex::new(Vec::new()),
            }
        }
    }

    impl LogSink for RecordingSink {
        fn emit(&self, event: &LogEvent) {
            self.events.lock().unwrap().push(event.clone());
        }

        fn task_output(&self, task: &str, channel: OutputChannel, bytes: &[u8]) {
            self.output_chunks
                .lock()
                .unwrap()
                .push((task.to_string(), channel, bytes.to_vec()));
        }

        fn task_output_at(
            &self,
            task: &str,
            channel: OutputChannel,
            bytes: &[u8],
            emitted_at: SystemTime,
        ) {
            self.output_chunks
                .lock()
                .unwrap()
                .push((task.to_string(), channel, bytes.to_vec()));
            self.timed_output_chunks.lock().unwrap().push((
                task.to_string(),
                channel,
                bytes.to_vec(),
                emitted_at,
            ));
        }

        fn task_event(&self, event: &TaskEvent) {
            self.task_events.lock().unwrap().push(event.clone());
        }

        fn begin_task_group(&self, task: &str, is_error: bool) {
            self.group_begins
                .lock()
                .unwrap()
                .push((task.to_string(), is_error));
        }

        fn end_task_group(&self, task: &str, is_error: bool) {
            self.group_ends
                .lock()
                .unwrap()
                .push((task.to_string(), is_error));
        }
    }

    fn make_event(msg: &str) -> LogEvent {
        LogEvent::new(Level::Info, Source::turbo(Subsystem::Cache), msg)
    }

    fn setup(mode: GroupingMode) -> (Arc<RecordingSink>, Arc<GroupingLayer>) {
        let sink = Arc::new(RecordingSink::new());
        let logger = Arc::new(Logger::new(vec![Box::new(sink.clone())]));
        let layer = GroupingLayer::new(logger, mode);
        (sink, layer)
    }

    #[test]
    fn passthrough_forwards_events_immediately() {
        let (sink, layer) = setup(GroupingMode::Passthrough);
        let mut handle = layer.task("web#build");

        handle.emit(make_event("cache miss"));
        assert_eq!(sink.events.lock().unwrap().len(), 1);

        handle.task_output(OutputChannel::Stdout, b"hello\n");
        assert_eq!(sink.output_chunks.lock().unwrap().len(), 1);

        handle.finish(TaskResult::Success);

        // No group markers in passthrough
        assert!(sink.group_begins.lock().unwrap().is_empty());
        assert!(sink.group_ends.lock().unwrap().is_empty());
        assert_eq!(
            *sink.task_events.lock().unwrap(),
            vec![TaskEvent::Finished {
                task: "web#build".to_string(),
                result: TaskResult::Success,
            }]
        );
    }

    #[test]
    fn grouped_buffers_until_finish() {
        let (sink, layer) = setup(GroupingMode::Grouped);
        let mut handle = layer.task("web#build");

        handle.emit(make_event("cache miss"));
        handle.task_output(OutputChannel::Stdout, b"building...\n");
        handle.task_output(OutputChannel::Stderr, b"warning: unused var\n");

        // Nothing reached the sink yet
        assert!(sink.events.lock().unwrap().is_empty());
        assert!(sink.output_chunks.lock().unwrap().is_empty());

        handle.finish(TaskResult::Success);

        // Now everything flushed
        assert_eq!(sink.events.lock().unwrap().len(), 1);
        assert_eq!(sink.output_chunks.lock().unwrap().len(), 2);

        // Group markers were emitted
        let begins = sink.group_begins.lock().unwrap();
        assert_eq!(begins.len(), 1);
        assert_eq!(begins[0], ("web#build".to_string(), false));

        let ends = sink.group_ends.lock().unwrap();
        assert_eq!(ends.len(), 1);
        assert_eq!(ends[0], ("web#build".to_string(), false));
    }

    #[test]
    fn grouped_output_keeps_its_emission_time_across_the_flush() {
        let (sink, layer) = setup(GroupingMode::Grouped);
        let mut handle = layer.task("web#build");

        let before_write = SystemTime::now();
        handle.task_output(OutputChannel::Stdout, b"first\n");
        std::thread::sleep(std::time::Duration::from_millis(50));
        let before_finish = SystemTime::now();
        handle.finish(TaskResult::Success);

        let chunks = sink.timed_output_chunks.lock().unwrap();
        assert_eq!(chunks.len(), 1);
        assert!(chunks[0].3 >= before_write);
        assert!(
            chunks[0].3 < before_finish,
            "buffered output keeps its write time instead of using the flush time"
        );
    }

    #[test]
    fn cache_status_skips_the_grouped_buffer() {
        let (sink, layer) = setup(GroupingMode::Grouped);
        let mut handle = layer.task("web#build");

        handle.task_output(OutputChannel::Stdout, b"building...\n");
        handle.cache_status(
            "cache hit, replaying logs",
            CacheOutcome::Hit,
            OutputLogs::Full,
        );

        // The status reaches the sink before the task's output does, so a
        // grouped run does not report a cache hit only once it finished.
        {
            let task_events = sink.task_events.lock().unwrap();
            assert_eq!(task_events.len(), 1);
            assert_eq!(
                task_events[0],
                TaskEvent::CacheStatus {
                    task: "web#build".to_string(),
                    status: "cache hit, replaying logs".to_string(),
                    result: CacheOutcome::Hit,
                    output_logs: OutputLogs::Full,
                }
            );
            assert!(sink.output_chunks.lock().unwrap().is_empty());
        }

        handle.finish(TaskResult::CacheHit);
        assert_eq!(sink.output_chunks.lock().unwrap().len(), 1);
    }

    #[test]
    fn cache_status_uses_the_task_output_identifier() {
        let (sink, layer) = setup(GroupingMode::Passthrough);
        let handle = layer.task_with_label("web#build", "web:build");

        handle.cache_status(
            "cache miss, executing abc123",
            CacheOutcome::Miss,
            OutputLogs::HashOnly,
        );

        let task_events = sink.task_events.lock().unwrap();
        assert!(matches!(
            &task_events[0],
            TaskEvent::CacheStatus { task, result, output_logs, .. }
                if task == "web#build"
                    && *result == CacheOutcome::Miss
                    && *output_logs == OutputLogs::HashOnly
        ));
    }

    #[test]
    fn started_skips_the_grouped_buffer_and_uses_task_id() {
        let (sink, layer) = setup(GroupingMode::Grouped);
        let mut handle = layer.task_with_label("web#build", "web:build");

        handle.task_output(OutputChannel::Stdout, b"status\n");
        handle.started(OutputLogs::ErrorsOnly);

        {
            let task_events = sink.task_events.lock().unwrap();
            assert_eq!(
                *task_events,
                vec![TaskEvent::Started {
                    task: "web#build".to_string(),
                    output_logs: OutputLogs::ErrorsOnly,
                }]
            );
            assert!(sink.output_chunks.lock().unwrap().is_empty());
        }

        handle.finish(TaskResult::Success);
        assert_eq!(sink.output_chunks.lock().unwrap().len(), 1);
    }

    #[test]
    fn finish_flushes_grouped_output_before_finished_event() {
        #[derive(Debug, PartialEq, Eq)]
        enum Call {
            TaskEvent(TaskEvent),
            BeginGroup(String, bool),
            Log(String),
            Output(String, Vec<u8>),
            EndGroup(String, bool),
        }

        struct TraceSink(Mutex<Vec<Call>>);
        impl LogSink for TraceSink {
            fn emit(&self, event: &LogEvent) {
                self.0
                    .lock()
                    .unwrap()
                    .push(Call::Log(event.message().to_string()));
            }
            fn task_output(&self, task: &str, _channel: OutputChannel, bytes: &[u8]) {
                self.0
                    .lock()
                    .unwrap()
                    .push(Call::Output(task.to_string(), bytes.to_vec()));
            }
            fn task_event(&self, event: &TaskEvent) {
                self.0.lock().unwrap().push(Call::TaskEvent(event.clone()));
            }
            fn begin_task_group(&self, task: &str, is_error: bool) {
                self.0
                    .lock()
                    .unwrap()
                    .push(Call::BeginGroup(task.to_string(), is_error));
            }
            fn end_task_group(&self, task: &str, is_error: bool) {
                self.0
                    .lock()
                    .unwrap()
                    .push(Call::EndGroup(task.to_string(), is_error));
            }
        }

        let sink = Arc::new(TraceSink(Mutex::new(Vec::new())));
        let logger = Arc::new(Logger::new(vec![Box::new(sink.clone())]));
        let layer = GroupingLayer::new(logger, GroupingMode::Grouped);

        let mut handle = layer.task_with_label("web#build", "web:build");
        handle.started(OutputLogs::Full);
        handle.task_output(OutputChannel::Stdout, b"hello\n");
        handle.emit(make_event("warn"));
        handle.finish(TaskResult::Failure);

        assert_eq!(
            *sink.0.lock().unwrap(),
            vec![
                Call::TaskEvent(TaskEvent::Started {
                    task: "web#build".to_string(),
                    output_logs: OutputLogs::Full,
                }),
                Call::BeginGroup("web:build".to_string(), true),
                Call::Output("web#build".to_string(), b"hello\n".to_vec()),
                Call::Log("warn".to_string()),
                Call::EndGroup("web:build".to_string(), true),
                Call::TaskEvent(TaskEvent::Finished {
                    task: "web#build".to_string(),
                    result: TaskResult::Failure,
                }),
            ]
        );
    }

    #[test]
    fn offer_stdin_uses_task_id_and_returns_unclaimed_handle() {
        use std::sync::atomic::AtomicBool;

        struct DropTracked(Arc<AtomicBool>);
        impl std::io::Write for DropTracked {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        impl Drop for DropTracked {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }

        // Unclaimed stdin comes back alive.
        let (_sink, layer) = setup(GroupingMode::Passthrough);
        let handle = layer.task_with_label("web#dev", "web:dev");
        let dropped = Arc::new(AtomicBool::new(false));
        let returned = handle
            .offer_stdin(Box::new(DropTracked(dropped.clone())))
            .expect("unclaimed stdin must be returned");
        assert!(!dropped.load(Ordering::SeqCst));
        drop(returned);
        assert!(dropped.load(Ordering::SeqCst));

        // Claimed stdin records the canonical task_id, not the display label.
        struct ClaimSink(Mutex<Option<(String, Box<dyn std::io::Write + Send>)>>);
        impl LogSink for ClaimSink {
            fn emit(&self, _event: &LogEvent) {}
            fn offer_stdin(
                &self,
                task: &str,
                stdin: Box<dyn std::io::Write + Send>,
            ) -> Option<Box<dyn std::io::Write + Send>> {
                *self.0.lock().unwrap() = Some((task.to_string(), stdin));
                None
            }
        }

        let claim = Arc::new(ClaimSink(Mutex::new(None)));
        let logger = Arc::new(Logger::new(vec![Box::new(claim.clone())]));
        let layer = GroupingLayer::new(logger, GroupingMode::Passthrough);
        let handle = layer.task_with_label("web#dev", "web:dev");
        let dropped = Arc::new(AtomicBool::new(false));
        assert!(
            handle
                .offer_stdin(Box::new(DropTracked(dropped.clone())))
                .is_none()
        );
        assert!(!dropped.load(Ordering::SeqCst));
        let stored = claim.0.lock().unwrap();
        assert_eq!(stored.as_ref().unwrap().0, "web#dev");
    }

    #[test]
    fn grouped_error_task_passes_is_error() {
        let (sink, layer) = setup(GroupingMode::Grouped);
        let mut handle = layer.task("web#build");

        handle.task_output(OutputChannel::Stdout, b"fail\n");
        handle.finish(TaskResult::Failure);

        let begins = sink.group_begins.lock().unwrap();
        assert!(begins[0].1);

        let ends = sink.group_ends.lock().unwrap();
        assert!(ends[0].1);
    }

    #[test]
    fn grouped_empty_buffer_skips_group_markers_and_still_finishes() {
        let (sink, layer) = setup(GroupingMode::Grouped);
        let handle = layer.task("web#build");

        // Finish without emitting anything
        handle.finish(TaskResult::CacheHit);

        assert!(sink.group_begins.lock().unwrap().is_empty());
        assert!(sink.group_ends.lock().unwrap().is_empty());
        assert_eq!(
            *sink.task_events.lock().unwrap(),
            vec![TaskEvent::Finished {
                task: "web#build".to_string(),
                result: TaskResult::CacheHit,
            }]
        );
    }

    #[test]
    fn grouped_flushes_preserve_order() {
        let (sink, layer) = setup(GroupingMode::Grouped);
        let mut handle = layer.task("web#build");

        handle.task_output(OutputChannel::Stdout, b"A");
        handle.emit(make_event("mid-stream warning"));
        handle.task_output(OutputChannel::Stdout, b"B");

        handle.finish(TaskResult::Success);

        let chunks = sink.output_chunks.lock().unwrap();
        assert_eq!(chunks[0].2, b"A");
        assert_eq!(chunks[1].2, b"B");

        let events = sink.events.lock().unwrap();
        assert_eq!(events[0].message(), "mid-stream warning");
    }

    #[test]
    fn concurrent_grouped_flushes_do_not_interleave() {
        // Use an ordering counter to verify serialization
        let order = Arc::new(AtomicUsize::new(0));
        let order_clone = order.clone();

        struct OrderingSink {
            order: Arc<AtomicUsize>,
            log: Mutex<Vec<(usize, String, String)>>,
        }

        impl LogSink for OrderingSink {
            fn emit(&self, _event: &LogEvent) {}

            fn begin_task_group(&self, task: &str, _is_error: bool) {
                let seq = self.order.fetch_add(1, Ordering::SeqCst);
                self.log
                    .lock()
                    .unwrap()
                    .push((seq, task.to_string(), "begin".to_string()));
            }

            fn end_task_group(&self, task: &str, _is_error: bool) {
                let seq = self.order.fetch_add(1, Ordering::SeqCst);
                self.log
                    .lock()
                    .unwrap()
                    .push((seq, task.to_string(), "end".to_string()));
            }
        }

        let sink = Arc::new(OrderingSink {
            order: order_clone,
            log: Mutex::new(Vec::new()),
        });
        let logger = Arc::new(Logger::new(vec![Box::new(sink.clone())]));
        let layer = GroupingLayer::new(logger, GroupingMode::Grouped);

        let mut h1 = layer.task("task-a");
        let mut h2 = layer.task("task-b");

        h1.task_output(OutputChannel::Stdout, b"a-output");
        h2.task_output(OutputChannel::Stdout, b"b-output");

        // Finish sequentially to verify lock serialization
        h1.finish(TaskResult::Success);
        h2.finish(TaskResult::Success);

        let log = sink.log.lock().unwrap();
        assert_eq!(log.len(), 4);

        // First task's begin/end must be adjacent (not interleaved)
        assert_eq!(log[0].2, "begin");
        assert_eq!(log[1].2, "end");
        assert_eq!(log[0].1, log[1].1);

        // Second task's begin/end must be adjacent
        assert_eq!(log[2].2, "begin");
        assert_eq!(log[3].2, "end");
        assert_eq!(log[2].1, log[3].1);
    }
}
