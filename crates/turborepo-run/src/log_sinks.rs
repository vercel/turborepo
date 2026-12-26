use std::sync::Arc;

use turborepo_log::{Logger, StructuredLogSink, sinks::collector::CollectorSink};
use turborepo_style::ColorConfig;
use turborepo_tui::TuiSink;
use turborepo_types::OutputPlan;
use turborepo_ui::TerminalSink;

/// Owns the shared sink handles and coordinates their lifecycle.
///
/// Both `turbo run` and `turbo watch` need the same set of sinks wired
/// into the global logger. This struct is the single source of truth
/// for that setup so the init ceremony doesn't drift between call sites.
///
/// # Lifecycle
///
/// 1. `LogSinks::new()`, `LogSinks::with_stdout_reserved()`, or
///    `LogSinks::with_output_plan()` fixes whether stdout is permanently
///    reserved for machine-readable output (`--graph`, `--dry=json`) and
///    whether the terminal presenter stamps timestamps.
/// 2. Optionally call `with_structured_sink()` or `without_terminal()` (for
///    `--json` mode).
/// 3. `init_logger()` registers sinks with the global `turborepo_log` logger.
/// 4. Emit prelude logs (Info to stdout unless `stdout_reserved` or omitted).
/// 5. If TUI starts, its thread holds a
///    [`ScreenGuard`](turborepo_ui::ScreenGuard) on `terminal`, and the caller
///    connects `tui.connect(sender)` to forward buffered events. If TUI does
///    not start, call `enable_for_stream()` to disable `tui` buffering without
///    altering `stdout_reserved`.
pub struct LogSinks {
    pub terminal: Arc<TerminalSink>,
    pub tui: Arc<TuiSink>,
    pub structured: Option<Arc<StructuredLogSink>>,
    terminal_enabled: bool,
}

impl LogSinks {
    pub fn new(color_config: ColorConfig) -> Self {
        Self::with_stdout_reserved(color_config, false)
    }

    /// Create sinks with an immutable `stdout_reserved` policy. When `true`,
    /// `TerminalSink` never writes to stdout (keeping it clean for `--graph`
    /// or `--dry=json`) while still emitting warnings and errors to stderr.
    pub fn with_stdout_reserved(color_config: ColorConfig, stdout_reserved: bool) -> Self {
        Self::with_terminal(Arc::new(TerminalSink::stdio(color_config, stdout_reserved)))
    }

    /// Create sinks from one run's resolved output plan.
    ///
    /// The plan decides whether stdout is reserved and whether the terminal
    /// presenter stamps rendered lines with timestamps.
    pub fn with_output_plan(color_config: ColorConfig, output: &OutputPlan) -> Self {
        let terminal = TerminalSink::stdio(color_config, output.stdout_reserved)
            .with_timestamps(output.presenter.should_include_timestamps());
        Self::with_terminal(Arc::new(terminal))
    }

    #[cfg(test)]
    pub(crate) fn with_writers(
        color_config: ColorConfig,
        stdout_reserved: bool,
        stdout: impl std::io::Write + Send + 'static,
        stderr: impl std::io::Write + Send + 'static,
    ) -> Self {
        Self::with_terminal(Arc::new(TerminalSink::with_writers(
            color_config,
            stdout_reserved,
            false,
            stdout,
            stderr,
        )))
    }

    fn with_terminal(terminal: Arc<TerminalSink>) -> Self {
        Self {
            terminal,
            tui: Arc::new(TuiSink::new()),
            structured: None,
            terminal_enabled: true,
        }
    }

    /// Set the structured log sink. Must be called before `init_logger()`.
    pub fn with_structured_sink(&mut self, sink: Arc<StructuredLogSink>) {
        self.structured = Some(sink);
    }

    /// Omit terminal and TUI sinks when registering the global logger. Used
    /// for `--json` mode where `StructuredLogSink` owns all terminal output.
    /// Must be called before `init_logger()`.
    pub fn without_terminal(&mut self) {
        self.terminal_enabled = false;
        self.tui.disable();
    }

    fn build_logger(&self) -> Logger {
        let collector = Arc::new(CollectorSink::new());
        let mut sinks: Vec<Box<dyn turborepo_log::LogSink>> = vec![Box::new(collector)];
        if self.terminal_enabled {
            sinks.push(Box::new(self.terminal.clone()));
            sinks.push(Box::new(self.tui.clone()));
        }
        if let Some(ref structured) = self.structured {
            sinks.push(Box::new(structured.clone()));
        }
        Logger::new(sinks)
    }

    /// Initialize the global logger with these sinks plus a fresh
    /// `CollectorSink`. Safe to call more than once — subsequent calls
    /// return `Err` but the original sinks remain active via `Arc`.
    pub fn init_logger(&self) {
        let _ = turborepo_log::init(self.build_logger());
    }

    /// Finish stream-mode setup when the TUI didn't start (stream mode,
    /// `--dry=json`, terminal too small, no tasks).
    ///
    /// Stops `TuiSink` from buffering events. `TerminalSink`'s
    /// `stdout_reserved` policy is immutable and unaffected.
    pub fn enable_for_stream(&self) {
        self.tui.disable();
    }
}

#[cfg(test)]
mod tests {
    use futures::FutureExt as _;
    use turborepo_log::{Level, LogEvent, LogSink, Source, Subsystem};
    use turborepo_tui::TuiSender;

    use super::*;

    #[derive(Clone, Default)]
    struct Recorder(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    impl Recorder {
        fn bytes(&self) -> Vec<u8> {
            self.0
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone()
        }

        fn text(&self) -> String {
            String::from_utf8_lossy(&self.bytes()).into_owned()
        }
    }

    impl std::io::Write for Recorder {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn info_event(msg: &str) -> LogEvent {
        LogEvent::new(Level::Info, Source::turbo(Subsystem::Run), msg)
    }

    fn warn_event(msg: &str) -> LogEvent {
        LogEvent::new(Level::Warn, Source::turbo(Subsystem::Cache), msg)
    }

    #[test]
    fn dry_json_sequence_keeps_stdout_reserved_after_enable_for_stream() {
        let stdout = Recorder::default();
        let stderr = Recorder::default();
        let sinks =
            LogSinks::with_writers(ColorConfig::new(true), true, stdout.clone(), stderr.clone());

        sinks.terminal.emit(&info_event("• Packages in scope: web"));
        sinks.terminal.emit(&warn_event("prelude warning"));

        sinks.enable_for_stream();

        assert!(!sinks.terminal.enabled(Level::Info));
        assert!(sinks.terminal.enabled(Level::Warn));
        assert!(sinks.terminal.enabled(Level::Error));

        sinks.terminal.emit(&info_event("post-stream info"));
        sinks.terminal.emit(&warn_event("post-stream warning"));

        assert!(
            stdout.bytes().is_empty(),
            "enable_for_stream must not clear stdout_reserved in --dry=json sequence"
        );
        let stderr_text = stderr.text();
        let first = stderr_text
            .find("prelude warning")
            .expect("prelude warning on stderr");
        let second = stderr_text
            .find("post-stream warning")
            .expect("post-stream warning on stderr");
        assert!(first < second, "stderr warnings must stay ordered");
    }

    #[test]
    fn tui_screen_guard_lifecycle_preserves_ordered_stream_output() {
        let stdout = Recorder::default();
        let stderr = Recorder::default();
        let sinks = LogSinks::with_writers(
            ColorConfig::new(true),
            false,
            stdout.clone(),
            stderr.clone(),
        );

        sinks.terminal.emit(&info_event("prelude"));

        let mut screen = sinks
            .terminal
            .try_acquire_screen()
            .expect("TUI thread acquires screen");
        sinks.terminal.emit(&info_event("during-tui"));

        screen.set_raw_terminal(true);
        screen.stream(None);
        sinks.terminal.emit(&info_event("toggled-stream"));

        screen.take_screen();
        sinks.terminal.emit(&info_event("back-in-tui"));

        drop(screen);
        sinks.terminal.emit(&info_event("after-tui"));

        assert_eq!(stdout.bytes(), b"prelude\ntoggled-stream\r\nafter-tui\n");
        assert!(stderr.bytes().is_empty());
    }

    #[test]
    fn without_terminal_omits_terminal_and_disables_tui_buffering() {
        let mut sinks = LogSinks::with_stdout_reserved(ColorConfig::new(true), true);
        sinks.without_terminal();

        let logger = Arc::new(sinks.build_logger());
        let handle = logger.handle(Source::turbo(Subsystem::Run));
        handle.info("json-only info").emit();
        handle.warn("json-only warn").emit();

        // TuiSink was disabled rather than buffering events forever in --json mode.
        let (sender, mut receiver) = TuiSender::new();
        sinks.tui.connect(sender);
        assert!(
            receiver.recv().now_or_never().is_none(),
            "disabled TuiSink must not have buffered any events"
        );
    }
}
