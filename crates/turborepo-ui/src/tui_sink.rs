use std::sync::Mutex;

use turborepo_log::{Level, LogEvent, LogSink, OutputChannel, Source, TaskEvent};

use crate::{terminal_sink::normalize_newlines, tui::TuiSender};

/// Format a task-scoped log event as a string for the task output pane.
///
/// Produces output like `ERROR: command finished with error: exit code 1\r\n`
/// that will be rendered by the TUI's virtual terminal parser in the task pane.
fn format_task_event(event: &LogEvent) -> String {
    let badge = match event.level() {
        Level::Error => "ERROR: ",
        Level::Warn => "WARNING: ",
        Level::Info => "",
        _ => "",
    };
    format!("{badge}{}\r\n", event.message())
}

/// Routes [`LogEvent`]s, task output, and task lifecycle events into the
/// TUI's event channel.
///
/// Created before the TUI starts, so it buffers events until
/// [`connect()`](Self::connect) is called with a live [`TuiSender`].
/// Buffered events are drained through the sender on connect.
///
/// If the TUI never starts (stream mode, terminal too small), the
/// buffer is simply unused.
pub struct TuiSink {
    state: Mutex<SinkState>,
}

enum SinkState {
    Buffering { items: Vec<Buffered> },
    Connected(TuiSender),
    Disabled,
}

/// One thing the sink queued before the TUI connected, kept in arrival order
/// so a task's start event reaches the TUI before its first output.
enum Buffered {
    Log(LogEvent),
    Output { task: String, bytes: Vec<u8> },
    Task(TaskEvent),
}

impl Default for TuiSink {
    fn default() -> Self {
        Self::new()
    }
}

impl TuiSink {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(SinkState::Buffering { items: Vec::new() }),
        }
    }

    /// Transition from buffering to connected. Drains all buffered
    /// events and task output through the sender, then forwards
    /// directly from here on.
    pub fn connect(&self, sender: TuiSender) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let SinkState::Buffering { items } = &mut *state {
            for item in items.drain(..) {
                match item {
                    Buffered::Log(event) => sender.log_event(event),
                    Buffered::Output { task, bytes } => {
                        let _ = sender.output(task, bytes);
                    }
                    Buffered::Task(event) => forward_task_event(&sender, &event),
                }
            }
        }
        *state = SinkState::Connected(sender);
    }

    /// Discard startup output and stop buffering when the TUI will not start.
    pub fn disable(&self) {
        *self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = SinkState::Disabled;
    }
}

impl LogSink for TuiSink {
    fn emit(&self, event: &LogEvent) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match &mut *state {
            SinkState::Buffering { items } => items.push(Buffered::Log(event.clone())),
            SinkState::Connected(sender) => {
                // Task-scoped events go to the task's output pane so
                // they appear inline with the task's process output.
                // Non-task events go to the global log panel.
                if let Source::Task(id) = event.source() {
                    let formatted = format_task_event(event);
                    let _ = sender.output(id.to_string(), formatted.into_bytes());
                } else {
                    sender.log_event(event.clone());
                }
            }
            SinkState::Disabled => {}
        }
    }

    fn task_output(&self, task: &str, _channel: OutputChannel, bytes: &[u8]) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // Normalize only when the bytes are kept: in stream mode the sink
        // is disabled and every chunk would be copied and dropped.
        match &mut *state {
            SinkState::Buffering { items } => items.push(Buffered::Output {
                task: task.to_string(),
                bytes: normalize_newlines(bytes),
            }),
            SinkState::Connected(sender) => {
                let _ = sender.output(task.to_string(), normalize_newlines(bytes));
            }
            SinkState::Disabled => {}
        }
    }

    fn task_event(&self, event: &TaskEvent) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match &mut *state {
            SinkState::Buffering { items } => items.push(Buffered::Task(event.clone())),
            SinkState::Connected(sender) => forward_task_event(sender, event),
            SinkState::Disabled => {}
        }
    }

    fn offer_stdin(
        &self,
        task: &str,
        stdin: Box<dyn std::io::Write + Send>,
    ) -> Option<Box<dyn std::io::Write + Send>> {
        let state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match &*state {
            // No terminal UI to give the input to, or the one that connected is
            // gone: the caller keeps the handle so the task's stdin stays
            // open.
            SinkState::Connected(sender) => sender.offer_stdin(task.to_string(), stdin),
            SinkState::Buffering { .. } | SinkState::Disabled => Some(stdin),
        }
    }
}

/// Turn one lifecycle event into the terminal UI's own event.
fn forward_task_event(sender: &TuiSender, event: &TaskEvent) {
    match event {
        TaskEvent::Planned { tasks } => {
            let _ = sender.update_tasks(tasks.clone());
        }
        TaskEvent::Restarted { tasks } => {
            let _ = sender.restart_tasks(tasks.clone());
        }
        TaskEvent::Started { task, output_logs } => {
            sender.start_task(task.clone(), (*output_logs).into());
        }
        TaskEvent::CacheStatus {
            task,
            status,
            result,
            output_logs,
        } => {
            sender.status(
                task.clone(),
                status.clone(),
                (*result).into(),
                (*output_logs).into(),
            );
        }
        TaskEvent::Finished { task, result } => {
            sender.end_task(task.clone(), (*result).into());
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    use tokio::sync::mpsc;
    use turborepo_log::{CacheResult, Level, LogEvent, OutputLogs, Source, TaskResult};

    use super::*;
    use crate::tui::event::{
        CacheResult as TuiCacheResult, Event, OutputLogs as TuiOutputLogs,
        TaskResult as TuiTaskResult,
    };

    fn make_event(msg: &str) -> LogEvent {
        LogEvent::new(
            Level::Warn,
            Source::turbo(turborepo_log::Subsystem::Cache),
            msg,
        )
    }

    fn make_tui_sender() -> (TuiSender, mpsc::UnboundedReceiver<Event>) {
        let (tx, rx) = mpsc::unbounded_channel();
        (TuiSender::new_for_test(tx), rx)
    }

    /// A stdin handle that records writes and whether it was dropped. A task
    /// whose stdin is dropped sees the end of its input, so the tests assert
    /// it is still alive when a sink hands it back.
    struct TrackedStdin {
        dropped: Arc<AtomicBool>,
        written: Arc<Mutex<Vec<u8>>>,
    }

    impl TrackedStdin {
        fn new() -> (Self, Arc<AtomicBool>, Arc<Mutex<Vec<u8>>>) {
            let dropped = Arc::new(AtomicBool::new(false));
            let written = Arc::new(Mutex::new(Vec::new()));
            (
                Self {
                    dropped: dropped.clone(),
                    written: written.clone(),
                },
                dropped,
                written,
            )
        }
    }

    impl std::io::Write for TrackedStdin {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.written.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl Drop for TrackedStdin {
        fn drop(&mut self) {
            self.dropped.store(true, Ordering::SeqCst);
        }
    }

    #[test]
    fn buffers_events_before_connect() {
        let sink = TuiSink::new();
        sink.emit(&make_event("first"));
        sink.emit(&make_event("second"));

        let state = sink.state.lock().unwrap();
        match &*state {
            SinkState::Buffering { items } => {
                assert_eq!(items.len(), 2);
                match (&items[0], &items[1]) {
                    (Buffered::Log(first), Buffered::Log(second)) => {
                        assert_eq!(first.message(), "first");
                        assert_eq!(second.message(), "second");
                    }
                    _ => panic!("expected two buffered log events"),
                }
            }
            SinkState::Connected(_) | SinkState::Disabled => panic!("expected Buffering state"),
        }
    }

    #[test]
    fn disable_discards_buffer_and_future_output() {
        let sink = TuiSink::new();
        sink.emit(&make_event("buffered"));
        sink.task_output("web#build", OutputChannel::Stdout, b"output\n");
        sink.task_event(&TaskEvent::Started {
            task: "web#build".to_string(),
            output_logs: OutputLogs::Full,
        });

        sink.disable();
        sink.emit(&make_event("ignored"));
        sink.task_output("web#build", OutputChannel::Stdout, b"ignored\n");
        sink.task_event(&TaskEvent::Finished {
            task: "web#build".to_string(),
            result: TaskResult::Success,
        });

        assert!(matches!(*sink.state.lock().unwrap(), SinkState::Disabled));
    }

    #[test]
    fn connect_drains_buffer() {
        let sink = TuiSink::new();
        sink.emit(&make_event("buffered"));

        let (sender, mut rx) = make_tui_sender();
        sink.connect(sender);

        let event = rx.try_recv().expect("should have drained buffered event");
        match event {
            Event::LogEvent(e) => assert_eq!(e.message(), "buffered"),
            _ => panic!("expected LogEvent"),
        }
    }

    #[test]
    fn forwards_after_connect() {
        let sink = TuiSink::new();
        let (sender, mut rx) = make_tui_sender();
        sink.connect(sender);

        sink.emit(&make_event("live"));

        let event = rx.try_recv().expect("should have forwarded event");
        match event {
            Event::LogEvent(e) => assert_eq!(e.message(), "live"),
            _ => panic!("expected LogEvent"),
        }
    }

    #[test]
    fn works_behind_arc() {
        let sink = Arc::new(TuiSink::new());
        sink.emit(&make_event("arc event"));

        let (sender, mut rx) = make_tui_sender();
        sink.connect(sender);

        let event = rx.try_recv().expect("should have drained");
        match event {
            Event::LogEvent(e) => assert_eq!(e.message(), "arc event"),
            _ => panic!("expected LogEvent"),
        }
    }

    #[test]
    fn buffers_task_events_in_arrival_order() {
        let sink = TuiSink::new();
        sink.task_event(&TaskEvent::Planned {
            tasks: vec!["web#build".to_string()],
        });
        sink.task_event(&TaskEvent::Started {
            task: "web#build".to_string(),
            output_logs: OutputLogs::Full,
        });
        sink.task_output("web#build", OutputChannel::Stdout, b"hello\n");
        sink.task_event(&TaskEvent::Finished {
            task: "web#build".to_string(),
            result: TaskResult::Success,
        });

        let (sender, mut rx) = make_tui_sender();
        sink.connect(sender);

        // The start reaches the TUI before the output that follows it.
        assert!(matches!(
            rx.try_recv().expect("planned"),
            Event::UpdateTasks { tasks } if tasks == ["web#build"]
        ));
        assert!(matches!(
            rx.try_recv().expect("started"),
            Event::StartTask { task, output_logs }
                if task == "web#build" && output_logs == TuiOutputLogs::Full
        ));
        assert!(matches!(
            rx.try_recv().expect("output"),
            Event::TaskOutput { task, output }
                if task == "web#build" && output == b"hello\r\n"
        ));
        assert!(matches!(
            rx.try_recv().expect("finished"),
            Event::EndTask { task, result }
                if task == "web#build" && result == TuiTaskResult::Success
        ));
        assert!(rx.try_recv().is_err(), "no other events should be sent");
    }

    #[test]
    fn forwards_task_events_in_order() {
        let sink = TuiSink::new();
        let (sender, mut rx) = make_tui_sender();
        sink.connect(sender);

        sink.task_event(&TaskEvent::Planned {
            tasks: vec!["web#build".to_string(), "api#build".to_string()],
        });
        sink.task_event(&TaskEvent::Restarted {
            tasks: vec!["web#build".to_string()],
        });
        sink.task_event(&TaskEvent::Started {
            task: "web#build".to_string(),
            output_logs: OutputLogs::ErrorsOnly,
        });
        sink.task_event(&TaskEvent::CacheStatus {
            task: "api#build".to_string(),
            status: "cache hit, replaying logs".to_string(),
            result: CacheResult::Hit,
            output_logs: OutputLogs::HashOnly,
        });
        sink.task_event(&TaskEvent::Finished {
            task: "api#build".to_string(),
            result: TaskResult::CacheHit,
        });

        assert!(matches!(
            rx.try_recv().expect("planned"),
            Event::UpdateTasks { tasks } if tasks == ["web#build", "api#build"]
        ));
        assert!(matches!(
            rx.try_recv().expect("restarted"),
            Event::RestartTasks { tasks } if tasks == ["web#build"]
        ));
        assert!(matches!(
            rx.try_recv().expect("started"),
            Event::StartTask { task, .. } if task == "web#build"
        ));
        assert!(matches!(
            rx.try_recv().expect("status"),
            Event::Status { task, status, result, .. }
                if task == "api#build"
                    && status == "cache hit, replaying logs"
                    && result == TuiCacheResult::Hit
        ));
        assert!(matches!(
            rx.try_recv().expect("finished"),
            Event::EndTask { task, result }
                if task == "api#build" && result == TuiTaskResult::CacheHit
        ));
        assert!(rx.try_recv().is_err(), "no other events should be sent");
    }

    /// Regression test for #12393: before a sink takes the stdin handle, the
    /// caller gets it back alive, so an interactive task keeps its input.
    #[test]
    fn offer_stdin_returns_the_handle_until_the_tui_connects() {
        let sink = TuiSink::new();
        let (stdin, dropped, written) = TrackedStdin::new();
        let returned = sink
            .offer_stdin("web#dev", Box::new(stdin))
            .expect("a sink with no terminal UI hands the handle back");

        assert!(!dropped.load(Ordering::SeqCst), "handle must stay alive");
        let mut returned = returned;
        returned.write_all(b"q").unwrap();
        assert_eq!(&written.lock().unwrap()[..], b"q");

        sink.disable();
        let (stdin, dropped, _) = TrackedStdin::new();
        let returned = sink
            .offer_stdin("web#dev", Box::new(stdin))
            .expect("a disabled sink hands the handle back");
        assert!(!dropped.load(Ordering::SeqCst), "handle must stay alive");
        drop(returned);
        assert!(dropped.load(Ordering::SeqCst), "caller owns the handle");
    }

    #[test]
    fn offer_stdin_hands_the_handle_to_a_connected_tui() {
        let sink = TuiSink::new();
        let (sender, mut rx) = make_tui_sender();
        sink.connect(sender);

        let (stdin, _, _) = TrackedStdin::new();
        assert!(
            sink.offer_stdin("web#dev", Box::new(stdin)).is_none(),
            "a connected terminal UI keeps the handle"
        );

        match rx.try_recv().expect("stdin should reach the terminal UI") {
            Event::SetStdin { task, .. } => assert_eq!(task, "web#dev"),
            _ => panic!("expected SetStdin"),
        }
    }

    /// A connected sender whose receiver is gone can no longer deliver input,
    /// so the handle comes back instead of being dropped in a failed send.
    #[test]
    fn offer_stdin_returns_the_handle_when_the_tui_is_gone() {
        let sink = TuiSink::new();
        let (sender, rx) = make_tui_sender();
        sink.connect(sender);
        drop(rx);

        let (stdin, dropped, _) = TrackedStdin::new();
        let returned = sink
            .offer_stdin("web#dev", Box::new(stdin))
            .expect("a closed terminal UI channel hands the handle back");
        assert!(!dropped.load(Ordering::SeqCst), "handle must stay alive");
        drop(returned);
        assert!(dropped.load(Ordering::SeqCst), "caller owns the handle");
    }

    #[test]
    fn strips_ansi_codes_from_the_cache_status() {
        let sink = TuiSink::new();
        let (sender, mut rx) = make_tui_sender();
        sink.connect(sender);

        sink.task_event(&TaskEvent::CacheStatus {
            task: "api#build".to_string(),
            status: "cache miss, executing \u{1b}[90mabc123\u{1b}[0m".to_string(),
            result: CacheResult::Miss,
            output_logs: OutputLogs::Full,
        });

        match rx.try_recv().expect("status should reach the terminal UI") {
            Event::Status { status, .. } => {
                assert_eq!(status, "cache miss, executing abc123");
            }
            _ => panic!("expected Status"),
        }
    }
}
