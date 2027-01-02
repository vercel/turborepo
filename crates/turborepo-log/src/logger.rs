use std::{
    fmt,
    sync::{
        Arc, OnceLock, RwLock, Weak,
        atomic::{AtomicU64, Ordering},
    },
    time::SystemTime,
};

use crate::{
    RunEvent, TaskEvent,
    event::{Level, LogEvent, OutputChannel, Source, Value},
    sink::LogSink,
};

static GLOBAL_LOGGER: OnceLock<Arc<Logger>> = OnceLock::new();

#[allow(dead_code)]
const _: () = {
    fn assert_send_sync<T: Send + Sync>() {}
    fn check() {
        assert_send_sync::<Logger>();
    }
};

/// Process-wide logger that dispatches events to registered sinks.
///
/// Create via [`Logger::new`], then either register globally with [`init`]
/// or use directly via [`Logger::handle`] for testing.
pub struct Logger {
    sinks: RwLock<Vec<RegisteredSink>>,
    next_sink_id: AtomicU64,
}

struct RegisteredSink {
    id: u64,
    sink: Arc<dyn LogSink>,
}

/// A sink attached to a logger. Dropping it removes that sink.
#[derive(Debug)]
pub struct SinkRegistration {
    logger: Weak<Logger>,
    id: u64,
}

impl Drop for SinkRegistration {
    fn drop(&mut self) {
        if let Some(logger) = self.logger.upgrade() {
            logger.remove_sink(self.id);
        }
    }
}

impl fmt::Debug for Logger {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Logger")
            .field("sinks", &self.read_sinks().len())
            .finish()
    }
}

impl Logger {
    /// Create a logger that dispatches to the given sinks.
    ///
    /// An empty `sinks` list is valid — events will be silently dropped.
    /// Sinks are called sequentially in registration order.
    #[must_use]
    pub fn new(sinks: Vec<Box<dyn LogSink>>) -> Self {
        let mut registered = Vec::with_capacity(sinks.len());
        for (id, sink) in (0u64..).zip(sinks) {
            registered.push(RegisteredSink {
                id,
                sink: Arc::from(sink),
            });
        }
        let next_sink_id = registered.len() as u64;
        Self {
            sinks: RwLock::new(registered),
            next_sink_id: AtomicU64::new(next_sink_id),
        }
    }

    fn read_sinks(&self) -> std::sync::RwLockReadGuard<'_, Vec<RegisteredSink>> {
        self.sinks
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn remove_sink(&self, id: u64) {
        self.sinks
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .retain(|registered| registered.id != id);
    }

    /// Attach a sink and return a registration that removes it when dropped.
    pub fn add_sink(self: &Arc<Self>, sink: Arc<dyn LogSink>) -> SinkRegistration {
        let id = self.next_sink_id.fetch_add(1, Ordering::Relaxed);
        self.sinks
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(RegisteredSink { id, sink });
        SinkRegistration {
            logger: Arc::downgrade(self),
            id,
        }
    }

    /// Dispatch an event to all registered sinks.
    ///
    /// Each sink's [`LogSink::enabled`] method is checked before dispatch.
    pub fn emit(&self, event: &LogEvent) {
        for registered in self.read_sinks().iter() {
            if registered.sink.enabled(event.level) {
                registered.sink.emit(event);
            }
        }
    }

    /// Dispatch raw task output bytes to all registered sinks.
    pub fn task_output(&self, task: &str, channel: OutputChannel, bytes: &[u8]) {
        self.task_output_at(task, channel, bytes, SystemTime::now());
    }

    /// Dispatch raw task output bytes with the time they were emitted.
    pub fn task_output_at(
        &self,
        task: &str,
        channel: OutputChannel,
        bytes: &[u8],
        emitted_at: SystemTime,
    ) {
        for registered in self.read_sinks().iter() {
            registered
                .sink
                .task_output_at(task, channel, bytes, emitted_at);
        }
    }

    /// Dispatch a task lifecycle event to all registered sinks.
    pub fn task_event(&self, event: &TaskEvent) {
        for registered in self.read_sinks().iter() {
            registered.sink.task_event(event);
        }
    }

    /// Dispatch a typed run-domain event to all registered sinks.
    pub fn run_event(&self, event: &RunEvent) {
        for registered in self.read_sinks().iter() {
            registered.sink.run_event(event);
        }
    }

    /// Offer a task's stdin handle to the sinks.
    ///
    /// The first sink that takes the handle keeps it. Returns the handle when
    /// no sink wanted it, so the caller holds it for the life of the task.
    pub fn offer_stdin(
        &self,
        task: &str,
        stdin: Box<dyn std::io::Write + Send>,
    ) -> Option<Box<dyn std::io::Write + Send>> {
        let mut stdin = stdin;
        for registered in self.read_sinks().iter() {
            stdin = registered.sink.offer_stdin(task, stdin)?;
        }
        Some(stdin)
    }

    /// Notify all sinks that a grouped task flush is starting.
    pub fn begin_task_group(&self, task: &str, is_error: bool) {
        for registered in self.read_sinks().iter() {
            registered.sink.begin_task_group(task, is_error);
        }
    }

    /// Notify all sinks that a grouped task flush has completed.
    pub fn end_task_group(&self, task: &str, is_error: bool) {
        for registered in self.read_sinks().iter() {
            registered.sink.end_task_group(task, is_error);
        }
    }

    /// Register a task with all sinks.
    pub fn register_task(&self, task: &str, prefix: &str) {
        for registered in self.read_sinks().iter() {
            registered.sink.register_task(task, prefix);
        }
    }

    /// Flush all sinks. Call during graceful shutdown.
    pub fn flush(&self) {
        for registered in self.read_sinks().iter() {
            registered.sink.flush();
        }
    }

    /// Create a source-scoped log handle bound to this logger.
    ///
    /// Use this in tests and when you need to bypass the global logger.
    pub fn handle(self: &Arc<Self>, source: Source) -> LogHandle {
        LogHandle {
            source,
            logger: LoggerRef::Direct(Arc::clone(self)),
        }
    }
}

/// Error returned by [`init`] when the global logger has already been set.
#[derive(Debug, Clone, Copy)]
pub struct InitError;

impl fmt::Display for InitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("global logger already initialized")
    }
}

impl std::error::Error for InitError {}

/// Set the global logger. Returns `Err` if already initialized.
///
/// Call this once during process startup, after sinks are configured.
/// Events emitted before `init` are silently dropped.
///
/// # Errors
///
/// Returns [`InitError`] if the global logger was already set. The
/// provided `Logger` (and its sinks) is dropped in that case — the
/// existing global logger remains active.
#[must_use = "returns Err(InitError) if the global logger was already initialized"]
pub fn init(logger: Logger) -> Result<(), InitError> {
    GLOBAL_LOGGER.set(Arc::new(logger)).map_err(|_| InitError)
}

/// Get a reference to the global logger, if initialized.
///
/// Returns `None` if [`init`] has not been called yet.
pub fn global_logger() -> Option<Arc<Logger>> {
    GLOBAL_LOGGER.get().cloned()
}

/// Flush all sinks on the global logger. Call during graceful shutdown.
pub fn flush() {
    if let Some(logger) = GLOBAL_LOGGER.get() {
        logger.flush();
    }
}

/// How a [`LogHandle`] resolves its logger.
#[derive(Clone)]
enum LoggerRef {
    /// Resolve the global logger at emit time (lazy). Handles created
    /// before `init()` will start working once `init()` is called.
    Global,
    /// Bound to a specific logger (eager). Used by `Logger::handle()`.
    Direct(Arc<Logger>),
}

/// A source-scoped handle for emitting user-facing log events.
///
/// Created via [`log()`] (global logger) or [`Logger::handle()`]
/// (specific logger). Cheap to clone — carries the source and either
/// a reference-counted logger pointer or a marker to use the global.
///
/// **Important**: Handles created via [`log()`] resolve the global
/// logger at `.emit()` time, not at handle or builder creation time.
/// This means handles — and builders created from them — will work
/// once [`init()`] is called, even if both were created before
/// initialization. Handles created via [`Logger::handle()`] are
/// permanently bound to their logger.
///
/// ```no_run
/// use turborepo_log::{log, Source, Subsystem};
///
/// let handle = log(Source::turbo(Subsystem::Cache));
/// handle.warn("'daemon' config option is deprecated").emit();
/// handle.warn("deprecated field").field("name", "daemon").emit();
/// ```
#[derive(Clone)]
pub struct LogHandle {
    source: Source,
    logger: LoggerRef,
}

impl fmt::Debug for LogHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LogHandle")
            .field("source", &self.source)
            .field(
                "logger",
                &match &self.logger {
                    LoggerRef::Global => "Global",
                    LoggerRef::Direct(_) => "Direct",
                },
            )
            .finish()
    }
}

impl LogHandle {
    fn build<'a>(&'a self, level: Level, message: impl Into<String>) -> LogEventBuilder<'a> {
        let resolver = match &self.logger {
            LoggerRef::Global => LogResolver::Global,
            LoggerRef::Direct(arc) => LogResolver::Direct(arc.as_ref()),
        };
        LogEventBuilder {
            event: LogEvent::new(level, self.source.clone(), message),
            resolver,
        }
    }

    /// Create a warning-level event builder.
    pub fn warn(&self, message: impl Into<String>) -> LogEventBuilder<'_> {
        self.build(Level::Warn, message)
    }

    /// Create an info-level event builder.
    pub fn info(&self, message: impl Into<String>) -> LogEventBuilder<'_> {
        self.build(Level::Info, message)
    }

    /// Create an error-level event builder.
    pub fn error(&self, message: impl Into<String>) -> LogEventBuilder<'_> {
        self.build(Level::Error, message)
    }
}

/// Create a source-scoped log handle using the global logger.
///
/// The handle resolves the global logger at emit time, not at creation
/// time. This means handles created before [`init()`] will work once
/// the global logger is set.
///
/// Prefer creating a handle and reusing it when emitting multiple events
/// from the same source. For one-off events, the free functions
/// [`warn()`], [`info()`], and [`error()`] are more concise.
pub fn log(source: Source) -> LogHandle {
    LogHandle {
        source,
        logger: LoggerRef::Global,
    }
}

/// How a [`LogEventBuilder`] resolves its logger at emit time.
enum LogResolver<'a> {
    /// Resolve the global logger at emit time (lazy).
    Global,
    /// Bound to a specific logger (eager). Used by `Logger::handle()`.
    Direct(&'a Logger),
}

/// Builder for a log event. Call `.emit()` to dispatch.
///
/// Chain `.field()` calls to attach structured metadata:
///
/// ```
/// use std::sync::Arc;
/// use turborepo_log::{Logger, Source, Subsystem};
/// use turborepo_log::sinks::collector::CollectorSink;
///
/// let collector = Arc::new(CollectorSink::new());
/// let logger = Arc::new(Logger::new(vec![Box::new(collector.clone())]));
///
/// logger.handle(Source::turbo(Subsystem::Cache))
///     .warn("cache miss")
///     .field("task", "web#build")
///     .field("hash", "abc123")
///     .emit();
///
/// assert_eq!(collector.events().len(), 1);
/// ```
///
/// Events are **not** emitted automatically. You must call `.emit()`.
///
/// The global logger is resolved at `.emit()` time, not when the
/// builder is created. This means a builder created before [`init()`]
/// will dispatch correctly if `init()` is called before `.emit()`.
#[must_use = "log events are not emitted until .emit() is called"]
pub struct LogEventBuilder<'a> {
    event: LogEvent,
    resolver: LogResolver<'a>,
}

impl<'a> LogEventBuilder<'a> {
    /// Attach a structured field to this event.
    pub fn field(mut self, key: &'static str, value: impl Into<Value>) -> Self {
        self.event.push_field(key, value.into());
        self
    }

    /// Attach a redacted field. The value is recorded as `[REDACTED]`
    /// and will never appear in log output.
    pub fn field_redacted(mut self, key: &'static str) -> Self {
        self.event.push_field(key, Value::Redacted);
        self
    }

    /// Dispatch the event to all registered sinks.
    ///
    /// For global-logger builders, resolution happens now — not when
    /// the builder was created. This is the lazy-resolution guarantee.
    pub fn emit(self) {
        let logger = match self.resolver {
            LogResolver::Global => GLOBAL_LOGGER.get().map(|arc| arc.as_ref()),
            LogResolver::Direct(l) => Some(l),
        };
        if let Some(logger) = logger {
            logger.emit(&self.event);
        }
    }
}

/// Emit a warning without creating a handle.
///
/// Returns a [`LogEventBuilder`] — chain `.field()` calls to attach
/// metadata, then call `.emit()`. The global logger is resolved at
/// `.emit()` time; if it has not been initialized, `.emit()` is a
/// no-op.
///
/// Prefer [`log()`] to create a reusable [`LogHandle`] when emitting
/// multiple events from the same source.
pub fn warn(source: Source, message: impl Into<String>) -> LogEventBuilder<'static> {
    LogEventBuilder {
        event: LogEvent::new(Level::Warn, source, message),
        resolver: LogResolver::Global,
    }
}

/// Emit an info message without creating a handle.
///
/// See [`warn()`] for full semantics — this function behaves
/// identically except it creates an `Info`-level event.
pub fn info(source: Source, message: impl Into<String>) -> LogEventBuilder<'static> {
    LogEventBuilder {
        event: LogEvent::new(Level::Info, source, message),
        resolver: LogResolver::Global,
    }
}

/// Emit an error without creating a handle.
///
/// See [`warn()`] for full semantics — this function behaves
/// identically except it creates an `Error`-level event.
pub fn error(source: Source, message: impl Into<String>) -> LogEventBuilder<'static> {
    LogEventBuilder {
        event: LogEvent::new(Level::Error, source, message),
        resolver: LogResolver::Global,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    };

    use super::*;
    use crate::{CacheOutcome, OutputLogs, Subsystem, TaskResult, sinks::collector::CollectorSink};

    #[test]
    fn logger_dispatches_to_sinks() {
        let (collector, logger) = CollectorSink::with_logger();

        let event = LogEvent::new(Level::Warn, Source::turbo(Subsystem::Cache), "test warning");
        logger.emit(&event);

        let events = collector.events();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].message, "test warning");
        assert_eq!(events[0].level, Level::Warn);
    }

    #[test]
    fn added_sink_receives_run_events_until_registration_drops() {
        struct RunEvents(Mutex<Vec<RunEvent>>);

        impl LogSink for RunEvents {
            fn emit(&self, _event: &LogEvent) {}

            fn run_event(&self, event: &RunEvent) {
                self.0.lock().unwrap().push(event.clone());
            }
        }

        let sink = Arc::new(RunEvents(Mutex::new(Vec::new())));
        let logger = Arc::new(Logger::new(vec![]));
        let registration = logger.add_sink(sink.clone());
        logger.run_event(&RunEvent::TaskStarted {
            task: "pkg#build".to_string(),
        });
        assert_eq!(sink.0.lock().unwrap().len(), 1);

        drop(registration);
        logger.run_event(&RunEvent::TaskFinished {
            task: "pkg#build".to_string(),
            outcome: crate::TaskOutcome::Success { exit_code: 0 },
        });
        assert_eq!(sink.0.lock().unwrap().len(), 1);
    }

    #[test]
    fn logger_dispatches_to_multiple_sinks() {
        let c1 = Arc::new(CollectorSink::new());
        let c2 = Arc::new(CollectorSink::new());
        let logger = Logger::new(vec![Box::new(c1.clone()), Box::new(c2.clone())]);

        let event = LogEvent::new(Level::Error, Source::turbo(Subsystem::Cache), "broadcast");
        logger.emit(&event);

        assert_eq!(c1.events().len(), 1);
        assert_eq!(c2.events().len(), 1);
        assert_eq!(c1.events()[0].message, "broadcast");
    }

    #[test]
    fn log_handle_emits_via_builder() {
        let (collector, logger) = CollectorSink::with_logger();

        let handle = logger.handle(Source::turbo(Subsystem::Cache));
        handle
            .warn("deprecated field")
            .field("name", "daemon")
            .emit();

        let events = collector.events();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].message, "deprecated field");
        assert_eq!(events[0].level, Level::Warn);
        assert_eq!(events[0].fields.len(), 1);
        assert_eq!(events[0].fields[0].0, "name");
    }

    #[test]
    fn builder_without_emit_does_not_dispatch() {
        let (collector, logger) = CollectorSink::with_logger();

        let handle = logger.handle(Source::turbo(Subsystem::Cache));
        let _builder = handle.warn("should not appear");
        drop(_builder);
        assert_eq!(collector.events().len(), 0);
    }

    #[test]
    fn builder_field_chaining() {
        let (collector, logger) = CollectorSink::with_logger();

        logger
            .handle(Source::turbo(Subsystem::Cache))
            .warn("cache miss")
            .field("hash", "abc123")
            .field("task", "web#build")
            .field_redacted("token")
            .emit();

        let events = collector.events();
        assert_eq!(events[0].fields.len(), 3);
        assert_eq!(events[0].fields[0].0, "hash");
        assert_eq!(events[0].fields[2].1, Value::Redacted);
    }

    #[test]
    fn logger_with_no_sinks_does_not_panic() {
        let logger = Logger::new(vec![]);
        let event = LogEvent::new(Level::Warn, Source::turbo(Subsystem::Cache), "ignored");
        logger.emit(&event);
        logger.flush();
    }

    #[test]
    fn log_handle_all_levels() {
        let (collector, logger) = CollectorSink::with_logger();

        let handle = logger.handle(Source::turbo(Subsystem::Cache));
        handle.info("info msg").emit();
        handle.warn("warn msg").emit();
        handle.error("error msg").emit();

        let events = collector.events();
        assert_eq!(events.len(), 3);
        assert_eq!(events[0].level, Level::Info);
        assert_eq!(events[1].level, Level::Warn);
        assert_eq!(events[2].level, Level::Error);
    }

    #[test]
    fn flush_propagates_to_sinks() {
        #[derive(Clone, Default)]
        struct SharedBuf(Arc<Mutex<Vec<u8>>>);

        impl std::io::Write for SharedBuf {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let buf = SharedBuf::default();
        let sink = crate::sinks::file::FileSink::new(buf.clone());
        let logger = Logger::new(vec![Box::new(sink)]);

        logger.emit(&LogEvent::new(
            Level::Warn,
            Source::turbo(Subsystem::Cache),
            "buffered event",
        ));
        assert!(
            buf.0.lock().unwrap().is_empty(),
            "event stays buffered before flush"
        );

        logger.flush();
        let written = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(written.trim()).unwrap();
        assert_eq!(parsed["message"], "buffered event");
    }

    #[test]
    fn cloned_handle_emits_to_same_sinks() {
        let (collector, logger) = CollectorSink::with_logger();
        let handle = logger.handle(Source::turbo(Subsystem::Cache));
        let cloned = handle.clone();

        handle.warn("from original").emit();
        cloned.warn("from clone").emit();

        assert_eq!(collector.events().len(), 2);
    }

    #[test]
    fn logger_respects_sink_enabled_filter() {
        use crate::sink::LogSink;

        struct WarnAndAbove(Arc<CollectorSink>);

        impl LogSink for WarnAndAbove {
            fn emit(&self, event: &LogEvent) {
                self.0.emit(event);
            }

            fn enabled(&self, level: Level) -> bool {
                level >= Level::Warn
            }
        }

        let inner = Arc::new(CollectorSink::new());
        let sink = WarnAndAbove(inner.clone());
        let logger = Arc::new(Logger::new(vec![Box::new(sink)]));

        let handle = logger.handle(Source::turbo(Subsystem::Cache));
        handle.info("should be filtered").emit();
        handle.warn("should pass").emit();
        handle.error("should pass").emit();

        assert_eq!(inner.events().len(), 2);
        assert_eq!(inner.events()[0].level, Level::Warn);
        assert_eq!(inner.events()[1].level, Level::Error);
    }

    #[test]
    fn logger_selective_dispatch_with_multiple_sinks() {
        use crate::sink::LogSink;

        struct ErrorOnly(Arc<CollectorSink>);

        impl LogSink for ErrorOnly {
            fn emit(&self, event: &LogEvent) {
                self.0.emit(event);
            }

            fn enabled(&self, level: Level) -> bool {
                level >= Level::Error
            }
        }

        let all_events = Arc::new(CollectorSink::new());
        let errors_only_inner = Arc::new(CollectorSink::new());
        let errors_only = ErrorOnly(errors_only_inner.clone());

        let logger = Arc::new(Logger::new(vec![
            Box::new(all_events.clone()),
            Box::new(errors_only),
        ]));

        let handle = logger.handle(Source::turbo(Subsystem::Cache));
        handle.info("info").emit();
        handle.warn("warn").emit();
        handle.error("error").emit();

        assert_eq!(all_events.events().len(), 3);
        assert_eq!(errors_only_inner.events().len(), 1);
        assert_eq!(errors_only_inner.events()[0].level, Level::Error);
    }

    #[test]
    fn logger_debug_shows_sink_count() {
        let logger = Logger::new(vec![]);
        let debug = format!("{logger:?}");
        assert!(debug.contains("sinks: 0"));
    }

    /// A sink that records task events and leaves `offer_stdin` to the
    /// trait's default.
    struct EventsOnly {
        seen: Mutex<Vec<TaskEvent>>,
    }

    impl EventsOnly {
        fn new() -> Self {
            Self {
                seen: Mutex::new(Vec::new()),
            }
        }
    }

    impl LogSink for EventsOnly {
        fn emit(&self, _event: &LogEvent) {}

        fn task_event(&self, event: &TaskEvent) {
            self.seen.lock().unwrap().push(event.clone());
        }
    }

    /// Records whether the handle it was offered was dropped.
    struct TrackedStdin {
        dropped: Arc<AtomicBool>,
    }

    impl std::io::Write for TrackedStdin {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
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
    fn task_events_reach_every_sink_in_order() {
        let first = Arc::new(EventsOnly::new());
        let second = Arc::new(EventsOnly::new());
        let logger = Logger::new(vec![Box::new(first.clone()), Box::new(second.clone())]);

        let events = [
            TaskEvent::Planned {
                tasks: vec!["web#build".to_string()],
            },
            TaskEvent::Started {
                task: "web#build".to_string(),
                output_logs: OutputLogs::Full,
            },
            TaskEvent::CacheStatus {
                task: "web#build".to_string(),
                status: "cache miss, executing abc123".to_string(),
                result: CacheOutcome::Miss,
                output_logs: OutputLogs::Full,
            },
            TaskEvent::Finished {
                task: "web#build".to_string(),
                result: TaskResult::Success,
            },
        ];
        for event in &events {
            logger.task_event(event);
        }

        assert_eq!(*first.seen.lock().unwrap(), events);
        assert_eq!(*second.seen.lock().unwrap(), events);
    }

    /// A sink that does not implement `offer_stdin` leaves the handle to the
    /// caller. Dropping it would close an interactive task's input (#12393).
    #[test]
    fn offer_stdin_returns_the_handle_when_no_sink_wants_it() {
        let logger = Logger::new(vec![Box::new(EventsOnly::new())]);
        let dropped = Arc::new(AtomicBool::new(false));

        let returned = logger.offer_stdin(
            "web#dev",
            Box::new(TrackedStdin {
                dropped: dropped.clone(),
            }),
        );

        assert!(returned.is_some(), "no sink took the handle");
        assert!(!dropped.load(Ordering::SeqCst), "returned handle is alive");
    }
    #[test]
    fn offer_stdin_stops_at_the_first_sink_that_takes_it() {
        struct TakesStdin {
            offered: AtomicUsize,
        }

        impl LogSink for TakesStdin {
            fn emit(&self, _event: &LogEvent) {}

            fn offer_stdin(
                &self,
                _task: &str,
                _stdin: Box<dyn std::io::Write + Send>,
            ) -> Option<Box<dyn std::io::Write + Send>> {
                self.offered.fetch_add(1, Ordering::SeqCst);
                None
            }
        }

        let taker = Arc::new(TakesStdin {
            offered: AtomicUsize::new(0),
        });
        let later = Arc::new(TakesStdin {
            offered: AtomicUsize::new(0),
        });
        let logger = Logger::new(vec![
            Box::new(EventsOnly::new()),
            Box::new(taker.clone()),
            Box::new(later.clone()),
        ]);
        let dropped = Arc::new(AtomicBool::new(false));

        let returned = logger.offer_stdin(
            "web#dev",
            Box::new(TrackedStdin {
                dropped: dropped.clone(),
            }),
        );

        assert!(returned.is_none(), "the taking sink kept the handle");
        assert_eq!(taker.offered.load(Ordering::SeqCst), 1);
        assert_eq!(
            later.offered.load(Ordering::SeqCst),
            0,
            "sinks after the taker never see the handle"
        );
    }
}
