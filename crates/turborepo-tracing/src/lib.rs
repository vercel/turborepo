//! Tracing subscriber configuration and terminal log formatting for Turborepo.
#![allow(clippy::disallowed_macros)]

use std::{
    io::{self, Write},
    marker::PhantomData,
    path::Path,
    sync::{Arc, Mutex},
};

use chrono::Local;
use owo_colors::{
    Color, OwoColorize,
    colors::{Black, Default, Red, Yellow},
};
use tracing::{Event, Level, Subscriber, field::Visit, metadata::LevelFilter, trace};
use tracing_appender::{non_blocking::NonBlocking, rolling::RollingFileAppender};
use tracing_chrome::ChromeLayer;
pub use tracing_subscriber::reload::Error;
use tracing_subscriber::{
    EnvFilter, Layer, Registry,
    filter::Filtered,
    fmt::{
        self, FmtContext, FormatEvent, FormatFields, MakeWriter,
        format::{DefaultFields, Writer},
    },
    layer,
    prelude::*,
    registry::LookupSpan,
    reload::{self, Handle},
};
use turborepo_style::ColorConfig;

/// Where the tracing stderr layer directs output.
#[derive(Clone)]
enum WriterTarget {
    Stderr,
    File(Arc<Mutex<Box<dyn Write + Send>>>),
    Null,
}

/// A switchable writer for the tracing stderr layer.
///
/// Starts writing to stderr. When the TUI is active, the target can be
/// switched to a file (with `--verbosity`) or suppressed entirely so
/// that tracing output doesn't corrupt the alternate screen.
#[derive(Clone)]
pub struct SwitchableWriter {
    target: Arc<Mutex<WriterTarget>>,
}

/// The concrete writer returned by [`SwitchableWriter::make_writer`].
pub struct SwitchableOutput {
    target: WriterTarget,
}

impl Write for SwitchableOutput {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match &self.target {
            WriterTarget::Stderr => turborepo_stdio::stderr().write(buf),
            WriterTarget::File(f) => f
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .write(buf),
            WriterTarget::Null => Ok(buf.len()),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match &self.target {
            WriterTarget::Stderr => turborepo_stdio::stderr().flush(),
            WriterTarget::File(f) => f
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .flush(),
            WriterTarget::Null => Ok(()),
        }
    }
}

impl SwitchableWriter {
    fn new() -> Self {
        Self {
            target: Arc::new(Mutex::new(WriterTarget::Stderr)),
        }
    }

    fn handle(&self) -> SwitchableWriterHandle {
        SwitchableWriterHandle {
            target: self.target.clone(),
            redirect_path: Arc::new(Mutex::new(None)),
        }
    }
}

impl<'a> MakeWriter<'a> for SwitchableWriter {
    type Writer = SwitchableOutput;

    fn make_writer(&'a self) -> Self::Writer {
        SwitchableOutput {
            target: self
                .target
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone(),
        }
    }
}

/// Handle for switching the tracing stderr writer at runtime.
/// Stored on [`TurboSubscriber`] and exposed via its methods.
#[derive(Clone)]
pub struct SwitchableWriterHandle {
    target: Arc<Mutex<WriterTarget>>,
    redirect_path: Arc<Mutex<Option<String>>>,
}

impl SwitchableWriterHandle {
    pub fn is_stderr(&self) -> bool {
        matches!(
            *self
                .target
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
            WriterTarget::Stderr
        )
    }

    pub fn suppress(&self) {
        *self
            .target
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = WriterTarget::Null;
    }

    pub fn redirect_to_file(&self, writer: Box<dyn Write + Send>, path: String) {
        *self
            .target
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) =
            WriterTarget::File(Arc::new(Mutex::new(writer)));
        *self
            .redirect_path
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(path);
    }

    pub fn redirect_path(&self) -> Option<String> {
        self.redirect_path
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub fn restore(&self) {
        *self
            .target
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = WriterTarget::Stderr;
        *self
            .redirect_path
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
    }
}

/// A basic logger that logs to stderr using the TurboFormatter.
/// The first generic parameter refers to the previous layer, which
/// is in this case the default layer (`Registry`).
type StdErrLog = fmt::Layer<Registry, DefaultFields, TurboFormatter, SwitchableWriter>;
/// We filter this using an EnvFilter.
type StdErrLogFiltered = Filtered<StdErrLog, EnvFilter, Registry>;
/// When the `StdErrLogFiltered` is applied to the `Registry`, we get a
/// `StdErrLogLayered`, which forms the base for the next layer.
type StdErrLogLayered = layer::Layered<StdErrLogFiltered, Registry>;

/// A logger that spits lines into a file, using the standard formatter.
/// It is applied on top of the `StdErrLogLayered` layer.
type DaemonLog = fmt::Layer<StdErrLogLayered, DefaultFields, fmt::format::Format, NonBlocking>;
/// This layer can be reloaded. `None` means the layer is disabled.
type DaemonReload = reload::Layer<Option<DaemonLog>, StdErrLogLayered>;
/// The daemon log's `EnvFilter` is itself reloadable. It starts as `off` and
/// is swapped to an INFO-level filter when daemon logging is enabled.
///
/// The filter must start `off`: it declares interest in callsites for the
/// whole layer stack, and the daemon logger is disabled in every non-daemon
/// process. If it were INFO from the start, the registry would materialize
/// every INFO-level span (slab insert, enter/exit bookkeeping, close) with
/// no consumer — measured at ~5% of total CPU on cache-hit runs with many
/// tasks.
///
/// The filter is swapped rather than the whole `Filtered` because a
/// `Filtered` only gets a `FilterId` when the subscriber stack is first
/// built; one constructed later and swapped in via `reload` would silently
/// drop everything.
type DaemonFilterReload = reload::Layer<EnvFilter, StdErrLogLayered>;
/// The reloadable daemon log layer combined with its reloadable filter.
type DaemonLogFiltered = Filtered<DaemonReload, DaemonFilterReload, StdErrLogLayered>;
/// When the `DaemonLogFiltered` is applied to the `StdErrLogLayered`, we get a
/// `DaemonLogLayered`, which forms the base for the next layer.
type DaemonLogLayered = layer::Layered<DaemonLogFiltered, StdErrLogLayered>;

/// A logger that converts events to chrome tracing format and writes them
/// to a file. It is applied on top of the `DaemonLogLayered` layer.
type ChromeLog = ChromeLayer<DaemonLogLayered>;

/// Builds the `EnvFilter` used by the stderr and daemon log layers.
///
/// `level` is the default directive when neither `TURBO_LOG_VERBOSITY` nor a
/// verbosity flag override is present. `level_override` (derived from `-v`
/// flags) takes precedence over the global default but not over per-module
/// directives.
fn build_env_filter(level: LevelFilter, level_override: Option<LevelFilter>) -> EnvFilter {
    let mut filter = EnvFilter::builder()
        .with_default_directive(level.into())
        .with_env_var("TURBO_LOG_VERBOSITY")
        .from_env_lossy();

    for directive in ["reqwest=error", "rustls=error", "hyper=warn", "h2=warn"] {
        if let Ok(directive) = directive.parse() {
            filter = filter.add_directive(directive);
        }
    }

    if let Some(max_level) = level_override {
        filter.add_directive(max_level.into())
    } else {
        filter
    }
}

pub struct TurboSubscriber {
    stderr_handle: SwitchableWriterHandle,

    daemon_update: Handle<Option<DaemonLog>, StdErrLogLayered>,

    /// Handle to swap the daemon log filter from `off` to a real filter when
    /// daemon logging is enabled.
    daemon_filter_update: Handle<EnvFilter, StdErrLogLayered>,

    /// The level override derived from the `-v` verbosity flag, kept so that
    /// the daemon log filter can be constructed when daemon logging is
    /// enabled.
    level_override: Option<LevelFilter>,

    /// The non-blocking file logger only continues to log while this guard is
    /// held. We keep it here so that it doesn't get dropped.
    daemon_guard: Mutex<Option<tracing_appender::non_blocking::WorkerGuard>>,

    chrome_update: Handle<Option<ChromeLog>, DaemonLogLayered>,
    chrome_guard: Mutex<Option<tracing_chrome::FlushGuard>>,

    /// The resolved file path for chrome tracing output, if enabled.
    chrome_tracing_file: Mutex<Option<String>>,

    #[cfg(feature = "pprof")]
    pprof_guard: pprof::ProfilerGuard<'static>,
}

impl TurboSubscriber {
    /// Sets up the tracing subscriber, with a default stderr layer using the
    /// TurboFormatter.
    ///
    /// ## Logging behaviour:
    /// - If stdout is a terminal, we use ansi colors. Otherwise, we do not.
    /// - If the `TURBO_LOG_VERBOSITY` env var is set, it will be used to set
    ///   the verbosity level. Otherwise, the default is `WARN`. See the
    ///   documentation on the RUST_LOG env var for syntax.
    /// - If the verbosity argument (usually determined by a flag) is provided,
    ///   it overrides the default global log level. This means it overrides the
    ///   `TURBO_LOG_VERBOSITY` global setting, but not per-module settings.
    ///
    /// `TurboSubscriber` has optional loggers that can be enabled later:
    /// - `set_daemon_logger` enables logging to a file, using the standard
    ///   formatter.
    /// - `enable_chrome_tracing` enables logging to a file, using the chrome
    ///   tracing formatter.
    pub fn new_with_verbosity(verbosity: usize, color_config: &ColorConfig) -> Self {
        let level_override = match verbosity {
            0 => None,
            1 => Some(LevelFilter::INFO),
            2 => Some(LevelFilter::DEBUG),
            _ => Some(LevelFilter::TRACE),
        };

        let switchable = SwitchableWriter::new();
        let stderr_handle = switchable.handle();

        let stderr = fmt::layer()
            .with_writer(switchable)
            .event_format(TurboFormatter::new(
                !color_config.should_strip_ansi(),
                stderr_handle.clone(),
            ))
            .with_filter(build_env_filter(LevelFilter::WARN, level_override));

        let (logrotate, daemon_update) = reload::Layer::new(Option::<DaemonLog>::None);
        // the filter starts as `off` so the disabled layer declares no
        // callsite interest; `set_daemon_logger` swaps in a real filter
        let (daemon_filter, daemon_filter_update) = reload::Layer::new(EnvFilter::new("off"));
        let logrotate: DaemonLogFiltered = logrotate.with_filter(daemon_filter);

        let (chrome, chrome_update) = reload::Layer::new(Option::<ChromeLog>::None);

        let registry = Registry::default()
            .with(stderr)
            .with(logrotate)
            .with(chrome);

        #[cfg(feature = "pprof")]
        let pprof_guard = pprof::ProfilerGuardBuilder::default()
            .frequency(1000)
            .blocklist(&["libc", "libgcc", "pthread", "vdso"])
            .build()
            .unwrap();

        registry.init();

        Self {
            stderr_handle,
            daemon_update,
            daemon_filter_update,
            level_override,
            daemon_guard: Mutex::new(None),
            chrome_update,
            chrome_guard: Mutex::new(None),
            chrome_tracing_file: Mutex::new(None),
            #[cfg(feature = "pprof")]
            pprof_guard,
        }
    }

    /// A cloneable handle to the switchable tracing stderr writer.
    pub fn stderr_handle(&self) -> SwitchableWriterHandle {
        self.stderr_handle.clone()
    }

    /// Suppress the tracing stderr layer. Used when the TUI is active
    /// and verbosity is off — tracing output is silently dropped.
    pub fn suppress_stderr(&self) {
        self.stderr_handle.suppress();
    }

    /// Redirect the tracing stderr layer to a file. Used when the TUI
    /// is active but verbosity is on — tracing output goes to a file
    /// instead of corrupting the alternate screen.
    ///
    /// The file is written to `<repo_root>/.turbo/debug-logs/`.
    /// Returns the path to the log file.
    pub fn redirect_stderr_to_file(&self, repo_root: &Path) -> io::Result<String> {
        let timestamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
        let dir = repo_root.join(".turbo").join("debug-logs");
        std::fs::create_dir_all(&dir)?;
        let path = dir.join(format!("turbo-{timestamp}.log"));
        let file = std::fs::File::create(&path)?;
        let path_str = path.to_string_lossy().into_owned();
        self.stderr_handle
            .redirect_to_file(Box::new(std::io::BufWriter::new(file)), path_str.clone());
        Ok(path_str)
    }

    /// Returns the path to the current redirect file, if active.
    pub fn stderr_redirect_path(&self) -> Option<String> {
        self.stderr_handle.redirect_path()
    }

    /// Restore the tracing stderr layer to write to stderr.
    pub fn restore_stderr(&self) {
        self.stderr_handle.restore();
    }

    /// Enables daemon logging with the specified rotation settings.
    ///
    /// Daemon logging uses the standard tracing formatter.
    #[tracing::instrument(skip(self, appender))]
    pub fn set_daemon_logger(&self, appender: RollingFileAppender) -> Result<(), Error> {
        let (file_writer, guard) = tracing_appender::non_blocking(appender);
        trace!("created non-blocking file writer");

        let layer: DaemonLog = tracing_subscriber::fmt::layer()
            .with_writer(file_writer)
            .with_ansi(false);

        self.daemon_filter_update
            .reload(build_env_filter(LevelFilter::INFO, self.level_override))?;
        self.daemon_update.reload(Some(layer))?;
        self.daemon_guard
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .replace(guard);

        Ok(())
    }

    /// Enables chrome tracing.
    #[tracing::instrument(skip(self, to_file))]
    pub fn enable_chrome_tracing<P: AsRef<Path>>(
        &self,
        to_file: P,
        include_args: bool,
    ) -> Result<(), Error> {
        let file_path = to_file.as_ref().to_string_lossy().to_string();

        let (layer, guard) = tracing_chrome::ChromeLayerBuilder::new()
            .file(to_file)
            .include_args(include_args)
            .include_locations(true)
            .trace_style(tracing_chrome::TraceStyle::Async)
            .build();

        self.chrome_update.reload(Some(layer))?;
        self.chrome_guard
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .replace(guard);
        self.chrome_tracing_file
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .replace(file_path);

        Ok(())
    }

    /// Returns the chrome tracing output file path, if chrome tracing is
    /// enabled.
    pub fn chrome_tracing_file(&self) -> Option<String> {
        self.chrome_tracing_file
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Flushes and closes the chrome tracing layer so the trace file is
    /// fully written. This must be called before reading the trace file
    /// for post-processing (e.g., markdown generation).
    pub fn flush_chrome_tracing(&self) -> Result<(), Error> {
        self.chrome_update.reload(None)?;
        self.chrome_guard
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        Ok(())
    }
}

/// Injects process-level metadata events (version, platform, CPU count) into
/// a Chrome trace file. Call after `flush_chrome_tracing` and before any
/// post-processing that reads the trace.
pub fn inject_trace_metadata(trace_path: &Path, version: &str) -> std::io::Result<()> {
    use std::io::Write;

    let contents = std::fs::read(trace_path)?;

    // The trace file is a JSON array: [\n{event},\n{event},\n...\n]
    let insert_pos = contents
        .iter()
        .position(|&b| b == b'\n')
        .map(|p| p + 1)
        .unwrap_or(1);

    let cpus = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);

    let metadata = format!(
        "{{\"ph\":\"M\",\"pid\":1,\"name\":\"process_name\",\"args\":{{\"name\":\"turbo \
         {version}\"}}}},\n{{\"ph\":\"M\",\"pid\":1,\"name\":\"process_labels\",\"args\":{{\"\
         labels\":\"{platform}, {cpus} CPUs\"}}}},\n",
        version = version,
        platform = std::env::consts::OS,
        cpus = cpus,
    );

    let mut file = std::fs::File::create(trace_path)?;
    file.write_all(&contents[..insert_pos])?;
    file.write_all(metadata.as_bytes())?;
    file.write_all(&contents[insert_pos..])?;
    file.flush()?;

    Ok(())
}

impl Drop for TurboSubscriber {
    fn drop(&mut self) {
        #[cfg(feature = "pprof")]
        if let Ok(report) = self.pprof_guard.report().build() {
            use std::io::Write;

            use pprof::protos::Message;

            let mut file = std::fs::File::create("pprof.pb").unwrap();
            let mut content = Vec::new();

            let Ok(profile) = report.pprof() else {
                tracing::error!("failed to generate pprof report");
                return;
            };
            if let Err(e) = profile.encode(&mut content) {
                tracing::error!("failed to encode pprof profile: {}", e);
            };
            if let Err(e) = file.write_all(&content) {
                tracing::error!("failed to write pprof profile: {}", e)
            };
        } else {
            tracing::error!("failed to generate pprof report")
        }
    }
}

/// The formatter for TURBOREPO
///
/// This is a port of the go formatter, which follows a few main rules:
/// - Errors are red
/// - Warnings are yellow
/// - Info is default
/// - Debug and trace are default, but with timestamp and level attached
///
/// This formatter does not print any information about spans, and does
/// not print any event metadata other than the message set when you
/// call `debug!(...)` or `info!(...)` etc.
pub struct TurboFormatter {
    default_ansi: bool,
    writer_handle: SwitchableWriterHandle,
}

impl TurboFormatter {
    pub fn new(default_ansi: bool, writer_handle: SwitchableWriterHandle) -> Self {
        Self {
            default_ansi,
            writer_handle,
        }
    }

    fn is_ansi(&self) -> bool {
        self.default_ansi && self.writer_handle.is_stderr()
    }
}

impl<S, N> FormatEvent<S, N> for TurboFormatter
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    N: for<'a> FormatFields<'a> + 'static,
{
    fn format_event(
        &self,
        _ctx: &FmtContext<'_, S, N>,
        mut writer: Writer<'_>,
        event: &Event<'_>,
    ) -> std::fmt::Result {
        let level = event.metadata().level();
        let target = event.metadata().target();

        let is_ansi = self.is_ansi();
        match *level {
            Level::ERROR => write_string::<Red, Black>(writer.by_ref(), is_ansi, " ERROR ")
                .and_then(|_| write_message::<Red, Default>(writer, is_ansi, event)),
            Level::WARN => write_string::<Yellow, Black>(writer.by_ref(), is_ansi, " WARNING ")
                .and_then(|_| write_message::<Yellow, Default>(writer, is_ansi, event)),
            Level::INFO => write_message::<Default, Default>(writer, is_ansi, event),
            _ => {
                let now = Local::now();
                write!(
                    writer,
                    "{} [{}] {}: ",
                    now.format("%Y-%m-%dT%H:%M:%S.%3f%z"),
                    level,
                    target,
                )
                .and_then(|_| write_message::<Default, Default>(writer, is_ansi, event))
            }
        }
    }
}

/// A visitor that writes the message field of an event to the given writer.
///
/// The FG and BG type parameters are the foreground and background colors
/// to use when writing the message.
struct MessageVisitor<'a, FG: Color, BG: Color> {
    colorize: bool,
    writer: Writer<'a>,
    _fg: PhantomData<FG>,
    _bg: PhantomData<BG>,
}

impl<'a, FG: Color, BG: Color> Visit for MessageVisitor<'a, FG, BG> {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            if self.colorize {
                let value = value.fg::<FG>().bg::<BG>();
                let _ = write!(self.writer, "{value:?}");
            } else {
                let _ = write!(self.writer, "{value:?}");
            }
        }
    }
}

fn write_string<FG: Color, BG: Color>(
    mut writer: Writer<'_>,
    colorize: bool,
    value: &str,
) -> Result<(), std::fmt::Error> {
    if colorize {
        let value = value.fg::<FG>().bg::<BG>();
        write!(writer, "{value} ")
    } else {
        write!(writer, "{value} ")
    }
}

/// Writes the message field of an event to the given writer.
fn write_message<FG: Color, BG: Color>(
    mut writer: Writer<'_>,
    colorize: bool,
    event: &Event,
) -> Result<(), std::fmt::Error> {
    let mut visitor = MessageVisitor::<FG, BG> {
        colorize,
        writer: writer.by_ref(),
        _fg: PhantomData,
        _bg: PhantomData,
    };
    event.record(&mut visitor);
    writeln!(writer)
}

#[cfg(test)]
mod tests {
    use std::{
        io::{Cursor, Write},
        sync::{Arc, Mutex},
    };

    use super::*;

    struct CursorWriter(Arc<Mutex<Cursor<Vec<u8>>>>);

    impl Write for CursorWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().write(buf)
        }
        fn flush(&mut self) -> io::Result<()> {
            self.0.lock().unwrap().flush()
        }
    }

    #[derive(Clone)]
    struct SharedMakeWriter(Arc<Mutex<Vec<u8>>>);

    struct SharedGuardWriter(Arc<Mutex<Vec<u8>>>);

    impl Write for SharedGuardWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl<'a> MakeWriter<'a> for SharedMakeWriter {
        type Writer = SharedGuardWriter;

        fn make_writer(&'a self) -> Self::Writer {
            SharedGuardWriter(Arc::clone(&self.0))
        }
    }

    fn take_output(buf: &Arc<Mutex<Vec<u8>>>) -> String {
        let bytes = std::mem::take(&mut *buf.lock().unwrap());
        String::from_utf8(bytes).unwrap()
    }

    #[test]
    fn formatter_emits_level_formats_and_omits_non_message_fields() {
        let writer = SwitchableWriter::new();
        let handle = writer.handle();
        let output = Arc::new(Mutex::new(Vec::new()));
        let subscriber = Registry::default().with(
            fmt::layer()
                .with_writer(SharedMakeWriter(Arc::clone(&output)))
                .event_format(TurboFormatter::new(false, handle)),
        );

        tracing::subscriber::with_default(subscriber, || {
            let _span = tracing::info_span!(
                "task_run",
                task = "@scope/web#build",
                secret = "synthetic-span-secret"
            )
            .entered();
            tracing::error!(token = "synthetic-tracing-secret", "err \"quoted\" \\ path");
            tracing::warn!(api_key = "synthetic-tracing-secret", "warn sentinel");
            tracing::info!(secret = "synthetic-tracing-secret", "info sentinel");
            tracing::debug!(secret = "synthetic-tracing-secret", "debug sentinel");
            tracing::trace!(secret = "synthetic-tracing-secret", "trace sentinel");
        });

        let rendered = take_output(&output);
        let lines: Vec<&str> = rendered.lines().collect();
        assert_eq!(lines.len(), 5, "unexpected output:\n{rendered}");
        assert_eq!(lines[0], " ERROR  err \"quoted\" \\ path");
        assert_eq!(lines[1], " WARNING  warn sentinel");
        assert_eq!(lines[2], "info sentinel");
        assert!(
            lines[3].contains(" [DEBUG] turborepo_tracing::tests: debug sentinel"),
            "unexpected debug line: {}",
            lines[3]
        );
        assert!(
            lines[4].contains(" [TRACE] turborepo_tracing::tests: trace sentinel"),
            "unexpected trace line: {}",
            lines[4]
        );
        assert!(!rendered.contains('\x1b'));
        assert!(!rendered.contains("synthetic-tracing-secret"));
        assert!(!rendered.contains("synthetic-span-secret"));
        assert!(!rendered.contains("@scope/web#build"));
    }

    #[test]
    fn formatter_ansi_output_tracks_stderr_target() {
        let writer = SwitchableWriter::new();
        let handle = writer.handle();
        let output = Arc::new(Mutex::new(Vec::new()));
        let subscriber = Registry::default().with(
            fmt::layer()
                .with_writer(SharedMakeWriter(Arc::clone(&output)))
                .event_format(TurboFormatter::new(true, handle.clone())),
        );

        tracing::subscriber::with_default(subscriber, || {
            tracing::error!("stderr error");
            let stderr_line = take_output(&output);
            assert!(
                stderr_line.contains('\x1b') && stderr_line.contains(" ERROR "),
                "expected ANSI-styled error on stderr: {stderr_line:?}"
            );

            let file_buf = Arc::new(Mutex::new(Cursor::new(Vec::new())));
            handle.redirect_to_file(
                Box::new(CursorWriter(file_buf)),
                "/tmp/test.log".to_string(),
            );
            tracing::error!("file error");
            assert_eq!(take_output(&output), " ERROR  file error\n");

            handle.suppress();
            tracing::warn!("suppressed warn");
            assert_eq!(take_output(&output), " WARNING  suppressed warn\n");

            handle.restore();
            tracing::warn!("restored warn");
            let restored_line = take_output(&output);
            assert!(
                restored_line.contains('\x1b') && restored_line.contains(" WARNING "),
                "expected ANSI-styled warning after restore: {restored_line:?}"
            );
        });
    }

    #[test]
    fn switchable_writer_routes_events_across_redirect_suppress_and_restore() {
        let writer = SwitchableWriter::new();
        let handle = writer.handle();
        let shared = handle.clone();

        assert!(handle.is_stderr());
        assert!(handle.redirect_path().is_none());

        shared.suppress();
        assert!(!handle.is_stderr());
        assert!(handle.redirect_path().is_none());
        assert_eq!(
            writer.make_writer().write(b"should be dropped").unwrap(),
            17
        );

        handle.restore();
        assert!(shared.is_stderr());
        assert!(shared.redirect_path().is_none());

        let subscriber = Registry::default().with(
            fmt::layer()
                .with_writer(writer.clone())
                .event_format(TurboFormatter::new(true, handle.clone())),
        );

        let buf1 = Arc::new(Mutex::new(Cursor::new(Vec::new())));
        let buf2 = Arc::new(Mutex::new(Cursor::new(Vec::new())));

        tracing::subscriber::with_default(subscriber, || {
            handle.redirect_to_file(Box::new(CursorWriter(buf1.clone())), "buf1.log".to_string());
            assert!(!handle.is_stderr());
            assert_eq!(handle.redirect_path().as_deref(), Some("buf1.log"));
            tracing::warn!("to buf1");

            handle.redirect_to_file(Box::new(CursorWriter(buf2.clone())), "buf2.log".to_string());
            assert_eq!(handle.redirect_path().as_deref(), Some("buf2.log"));
            tracing::error!("to buf2");

            handle.suppress();
            tracing::error!("dropped event");

            handle.restore();
            assert!(handle.is_stderr());
            assert!(handle.redirect_path().is_none());
        });

        assert_eq!(
            String::from_utf8(buf1.lock().unwrap().get_ref().clone()).unwrap(),
            " WARNING  to buf1\n"
        );
        assert_eq!(
            String::from_utf8(buf2.lock().unwrap().get_ref().clone()).unwrap(),
            " ERROR  to buf2\n"
        );
    }

    #[test]
    fn redirect_to_file_persists_formatted_output_to_disk() {
        let tmp = tempfile::tempdir().unwrap();
        let log_path = tmp.path().join("test.log");

        let writer = SwitchableWriter::new();
        let handle = writer.handle();

        let file = std::fs::File::create(&log_path).unwrap();
        handle.redirect_to_file(
            Box::new(std::io::BufWriter::new(file)),
            log_path.to_string_lossy().into_owned(),
        );

        let subscriber = Registry::default().with(
            fmt::layer()
                .with_writer(writer)
                .event_format(TurboFormatter::new(true, handle.clone())),
        );
        tracing::subscriber::with_default(subscriber, || {
            tracing::info!("line one");
            tracing::warn!("line two");
        });
        handle.restore();

        let content = std::fs::read_to_string(&log_path).unwrap();
        assert_eq!(content, "line one\n WARNING  line two\n");
    }

    #[test]
    fn inject_trace_metadata_inserts_process_entries_into_chrome_trace() {
        let tmp = tempfile::tempdir().unwrap();
        let trace_path = tmp.path().join("trace.json");
        std::fs::write(
            &trace_path,
            "[\n{\"ph\":\"X\",\"name\":\"@scope/web#build\",\"ts\":100,\"dur\":50}\n]\n",
        )
        .unwrap();

        inject_trace_metadata(&trace_path, "2.5.0-sentinel").unwrap();

        let content = std::fs::read_to_string(&trace_path).unwrap();
        let lines: Vec<&str> = content.lines().collect();
        assert_eq!(lines.first().copied(), Some("["));
        assert_eq!(lines.last().copied(), Some("]"));
        assert_eq!(
            lines[1],
            "{\"ph\":\"M\",\"pid\":1,\"name\":\"process_name\",\"args\":{\"name\":\"turbo \
             2.5.0-sentinel\"}},"
        );
        assert!(
            lines[2].starts_with(&format!(
                "{{\"ph\":\"M\",\"pid\":1,\"name\":\"process_labels\",\"args\":{{\"labels\":\"{}, ",
                std::env::consts::OS
            )) && lines[2].ends_with(" CPUs\"}},"),
            "unexpected process_labels line: {}",
            lines[2]
        );
        assert_eq!(
            lines[3],
            "{\"ph\":\"X\",\"name\":\"@scope/web#build\",\"ts\":100,\"dur\":50}"
        );
    }
}
