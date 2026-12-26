#![allow(clippy::disallowed_methods)]

use std::{
    collections::HashMap,
    io::Write,
    sync::{Arc, Mutex, MutexGuard},
    time::SystemTime,
};

use turborepo_log::{Level, LogEvent, LogSink, OutputChannel, Source};
use turborepo_style::{BOLD, BOLD_RED, BOLD_YELLOW_REVERSE, ColorConfig, GREY, YELLOW};

use crate::color_selector::ColorSelector;

/// Normalize lone `\n` to `\r\n`.
///
/// Already-correct `\r\n` sequences are left as-is. Used by [`TerminalSink`]
/// when streaming under raw mode (where a lone `\n` would staircase the
/// output) and by the TUI's virtual terminal emulator.
pub fn normalize_newlines(bytes: &[u8]) -> Vec<u8> {
    let mut result = Vec::with_capacity(bytes.len());
    normalize_newlines_into(&mut result, bytes);
    result
}

/// Append `bytes` to `out`, converting lone `\n` to `\r\n`. Same output as
/// [`normalize_newlines`] for a single call.
fn normalize_newlines_into(out: &mut Vec<u8>, bytes: &[u8]) {
    if !has_bare_lf(bytes) {
        out.extend_from_slice(bytes);
        return;
    }
    let mut prev_cr = false;
    for &b in bytes {
        if b == b'\n' && !prev_cr {
            out.push(b'\r');
        }
        out.push(b);
        prev_cr = b == b'\r';
    }
}

/// Whether `bytes` contains a `\n` that isn't preceded by `\r` (a `\n` at the
/// very start counts), i.e. whether newline normalization would change it.
///
/// Output read from a PTY normally has none, because the kernel already
/// turns `\n` into `\r\n`. The scan is branch-free so it vectorizes.
pub fn has_bare_lf(bytes: &[u8]) -> bool {
    match bytes.first() {
        None => false,
        Some(b'\n') => true,
        Some(_) => {
            bytes[1..]
                .iter()
                .zip(bytes)
                .fold(0u8, |found, (&b, &prev)| {
                    found | u8::from((b == b'\n') & (prev != b'\r'))
                })
                != 0
        }
    }
}

/// Ownership of the terminal screen and TUI-controlled rendering options.
///
/// Only the TUI thread can leave [`ScreenOwner::Free`], by holding the single
/// [`ScreenGuard`] returned from [`TerminalSink::try_acquire_screen`]. Storing
/// `raw_terminal` and `filter` inside the guard-owned variants guarantees
/// neither can outlive the TUI thread.
#[derive(Debug, Default, PartialEq, Eq)]
enum ScreenOwner {
    /// No TUI owns the screen. `TerminalSink` emits normally (subject to
    /// `stdout_reserved`) with cooked-mode newlines and no task filter.
    #[default]
    Free,
    /// The TUI thread holds the [`ScreenGuard`] and owns the screen,
    /// suppressing all `TerminalSink` output.
    Tui { raw_terminal: bool },
    /// The TUI thread holds the [`ScreenGuard`] and has temporarily yielded
    /// the screen back to `TerminalSink` (stream-toggle mode).
    TuiStreaming {
        raw_terminal: bool,
        filter: Option<String>,
    },
}

impl ScreenOwner {
    fn raw_terminal(&self) -> bool {
        match self {
            Self::Free => false,
            Self::Tui { raw_terminal } | Self::TuiStreaming { raw_terminal, .. } => *raw_terminal,
        }
    }
}

/// Snapshot of screen state for a single write so the screen mutex is never
/// held across I/O or while locking `tasks`.
struct RenderPolicy {
    raw_terminal: bool,
    filter: Option<String>,
}

/// Exclusive handle to the terminal screen held by the TUI thread.
///
/// Acquiring a guard silences [`TerminalSink`]. While held, the TUI thread may
/// record raw-mode state and toggle back and forth between owning the screen
/// ([`Self::take_screen`]) and streaming with an optional single-task filter
/// ([`Self::stream`]). Dropping the guard releases the screen back to normal
/// streaming (still respecting `stdout_reserved`) and clears both the
/// raw-terminal flag and the task filter.
pub struct ScreenGuard {
    sink: Arc<TerminalSink>,
}

impl ScreenGuard {
    /// Access the underlying sink (for example, to replay buffered TUI logs
    /// when toggling to stream mode).
    pub fn sink(&self) -> &TerminalSink {
        &self.sink
    }

    /// Record whether the terminal is in raw mode. While `true`, streamed
    /// output converts lone `\n` to `\r\n` so text does not staircase.
    pub fn set_raw_terminal(&mut self, raw: bool) {
        let mut owner = self.sink.lock_screen();
        match &mut *owner {
            ScreenOwner::Tui { raw_terminal } | ScreenOwner::TuiStreaming { raw_terminal, .. } => {
                *raw_terminal = raw;
            }
            ScreenOwner::Free => {}
        }
    }

    /// Yield the screen to streamed output, optionally restricted to a single
    /// task (`Some(task)` emits verbatim; `None` emits all tasks with
    /// prefixes). Preserves the current raw-terminal setting.
    pub fn stream(&mut self, filter: Option<String>) {
        let mut owner = self.sink.lock_screen();
        let raw_terminal = owner.raw_terminal();
        *owner = ScreenOwner::TuiStreaming {
            raw_terminal,
            filter,
        };
    }

    /// Reclaim the screen for the TUI, silencing `TerminalSink` and clearing
    /// any active task filter. Preserves the current raw-terminal setting.
    pub fn take_screen(&mut self) {
        let mut owner = self.sink.lock_screen();
        let raw_terminal = owner.raw_terminal();
        *owner = ScreenOwner::Tui { raw_terminal };
    }
}

impl Drop for ScreenGuard {
    fn drop(&mut self) {
        *self.sink.lock_screen() = ScreenOwner::Free;
    }
}

/// Per-task rendering state held by `TerminalSink`.
struct TaskRenderState {
    /// Pre-formatted ANSI-colored prefix (e.g., "\x1b[36mmy-app:build:
    /// \x1b[0m").
    prefix: String,
    /// Partial line buffer — bytes accumulate until `\n` before being written
    /// with the prefix prepended.
    line_buffer: Vec<u8>,
}

/// How the single-task stream filter treats a task's output.
#[derive(Debug, PartialEq, Eq)]
enum StreamDisposition {
    /// Another task is being streamed; drop this output.
    Suppress,
    /// This is the single streamed task; write its bytes exactly as the TUI
    /// pane would show them, with no per-line prefix.
    Verbatim,
    /// No filter is active; write with the usual per-task colored prefix.
    Prefixed,
}

/// Decide how to render `task`'s output given the active stream filter.
fn stream_disposition(filter: Option<&str>, task: &str) -> StreamDisposition {
    match filter {
        Some(selected) if selected == task => StreamDisposition::Verbatim,
        Some(_) => StreamDisposition::Suppress,
        None => StreamDisposition::Prefixed,
    }
}

/// Write `bytes` to `handle`, converting lone `\n` to `\r\n` when the terminal
/// is in raw mode.
fn write_bytes(handle: &mut impl Write, bytes: &[u8], raw_terminal: bool) {
    if raw_terminal {
        let _ = handle.write_all(&normalize_newlines(bytes));
    } else {
        let _ = handle.write_all(bytes);
    }
}

fn github_actions_annotations() -> bool {
    std::env::var("GITHUB_ACTIONS")
        .ok()
        .filter(|v| !v.is_empty())
        .is_some()
}

struct LockedWriter(Mutex<Box<dyn Write + Send>>);

impl LockedWriter {
    fn new(writer: impl Write + Send + 'static) -> Self {
        Self(Mutex::new(Box::new(writer)))
    }

    fn lock(&self) -> MutexGuard<'_, Box<dyn Write + Send>> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn write(&self, bytes: &[u8], raw_terminal: bool) {
        write_bytes(&mut *self.lock(), bytes, raw_terminal);
    }

    fn write_line(&self, line: &str) {
        let _ = writeln!(self.lock(), "{line}");
    }
}

/// Routes [`LogEvent`]s and task output to the appropriate file
/// descriptor with color styling:
///
/// | Level | Destination | Style |
/// |-------|-------------|-------|
/// | Info  | stdout      | grey, no badge |
/// | Warn  | stderr      | yellow, `WARNING` badge |
/// | Error | stderr      | red, `ERROR` badge |
///
/// Task output bytes are rendered with a per-task colored prefix.
/// Call [`register_task`](LogSink::register_task) before a task
/// starts producing output so the sink can assign a color.
///
/// Two orthogonal facts control emission:
///
/// - **`stdout_reserved`.** Immutable after construction. When `true`
///   (`--graph`, `--dry=json`), nothing is written to stdout while Warn and
///   Error still reach stderr.
/// - **[`ScreenGuard`].** Held exclusively by the TUI thread while active.
///   Silences all output while the TUI owns the screen, and owns the
///   raw-terminal flag and optional single-task filter during stream toggles.
///
/// When constructed [`with_timestamps`](TerminalSink::with_timestamps),
/// streamed task output and info, warning, and error lines start with a grey
/// `[HH:MM:SS.mmm]` clock for the `stream-with-experimental-timestamps` UI
/// mode. GitHub Actions workflow markers stay unprefixed.
///
/// On GitHub Actions, `Error` events also emit a `::error::` annotation
/// line before the formatted output so the runner can parse it.
pub struct TerminalSink {
    color_config: ColorConfig,
    stdout_reserved: bool,
    ci_annotations: bool,
    timestamps: bool,
    clock: fn(SystemTime) -> String,
    color_selector: ColorSelector,
    tasks: Mutex<HashMap<String, TaskRenderState>>,
    screen: Mutex<ScreenOwner>,
    stdout: LockedWriter,
    stderr: LockedWriter,
}

fn local_timestamp(time: SystemTime) -> String {
    chrono::DateTime::<chrono::Local>::from(time)
        .format("%H:%M:%S%.3f")
        .to_string()
}

impl TerminalSink {
    /// A sink for the process's own stdout and stderr.
    pub fn stdio(color_config: ColorConfig, stdout_reserved: bool) -> Self {
        Self::with_writers(
            color_config,
            stdout_reserved,
            github_actions_annotations(),
            turborepo_stdio::stdout(),
            turborepo_stdio::stderr(),
        )
    }

    /// A sink that writes through the given streams, with `ci_annotations`
    /// enabling the GitHub Actions workflow commands.
    pub fn with_writers(
        color_config: ColorConfig,
        stdout_reserved: bool,
        ci_annotations: bool,
        stdout: impl Write + Send + 'static,
        stderr: impl Write + Send + 'static,
    ) -> Self {
        Self {
            color_config,
            stdout_reserved,
            ci_annotations,
            timestamps: false,
            clock: local_timestamp,
            color_selector: ColorSelector::default(),
            tasks: Mutex::new(HashMap::new()),
            screen: Mutex::new(ScreenOwner::Free),
            stdout: LockedWriter::new(stdout),
            stderr: LockedWriter::new(stderr),
        }
    }

    /// Prefix each rendered line with the current local time.
    pub fn with_timestamps(mut self, timestamps: bool) -> Self {
        self.timestamps = timestamps;
        self
    }

    #[cfg(test)]
    fn with_clock(mut self, clock: fn(SystemTime) -> String) -> Self {
        self.clock = clock;
        self
    }

    /// Whether stdout is permanently reserved for machine-readable output.
    pub fn stdout_reserved(&self) -> bool {
        self.stdout_reserved
    }

    /// Acquire exclusive ownership of the terminal screen for the TUI thread.
    ///
    /// Returns `None` if a [`ScreenGuard`] is already held.
    pub fn try_acquire_screen(self: &Arc<Self>) -> Option<ScreenGuard> {
        let mut owner = self.lock_screen();
        if *owner != ScreenOwner::Free {
            return None;
        }
        *owner = ScreenOwner::Tui {
            raw_terminal: false,
        };
        drop(owner);
        Some(ScreenGuard {
            sink: Arc::clone(self),
        })
    }

    fn lock_screen(&self) -> MutexGuard<'_, ScreenOwner> {
        self.screen
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn is_tui_active(&self) -> bool {
        matches!(*self.lock_screen(), ScreenOwner::Tui { .. })
    }

    /// Returns `Some(RenderPolicy)` when `TerminalSink` may emit, or `None`
    /// while the TUI owns the screen.
    fn render_policy(&self) -> Option<RenderPolicy> {
        match &*self.lock_screen() {
            ScreenOwner::Free => Some(RenderPolicy {
                raw_terminal: false,
                filter: None,
            }),
            ScreenOwner::Tui { .. } => None,
            ScreenOwner::TuiStreaming {
                raw_terminal,
                filter,
            } => Some(RenderPolicy {
                raw_terminal: *raw_terminal,
                filter: filter.clone(),
            }),
        }
    }

    /// The `[HH:MM:SS.mmm] ` prefix for output emitted at `emitted_at`, or
    /// empty when timestamps are off.
    fn timestamp_prefix(&self, emitted_at: SystemTime) -> String {
        if !self.timestamps {
            return String::new();
        }
        let timestamp = (self.clock)(emitted_at);
        let grey_timestamp = self
            .color_config
            .apply(GREY.apply_to(format!("[{timestamp}]")));
        format!("{grey_timestamp} ")
    }

    /// Prefix every line in `text` with `prefix`.
    fn prefix_lines(&self, prefix: &str, text: &str) -> String {
        if !self.timestamps {
            return text.to_owned();
        }
        let mut prefixed = String::with_capacity(text.len() + prefix.len());
        for line in text.split_inclusive('\n') {
            prefixed.push_str(prefix);
            prefixed.push_str(line);
        }
        prefixed
    }

    fn render_task_prefix(&self, base: &str, emitted_at: SystemTime) -> String {
        if self.timestamps {
            format!("{}{base}", self.timestamp_prefix(emitted_at))
        } else {
            base.to_owned()
        }
    }

    fn write_task_output(
        &self,
        task: &str,
        bytes: &[u8],
        raw: bool,
        emitted_at: Option<SystemTime>,
    ) {
        let mut tasks = self
            .tasks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(state) = tasks.get_mut(task) else {
            drop(tasks);
            self.stdout.write(bytes, raw);
            return;
        };

        let mut rendered = Vec::with_capacity(bytes.len() + bytes.len() / 2);

        // Split on newlines. For each complete line, render prefix + line.
        for line in split_inclusive_byte(bytes, b'\n') {
            if line.ends_with(b"\n") {
                let prefix = self
                    .render_task_prefix(&state.prefix, emitted_at.unwrap_or_else(SystemTime::now));
                if state.line_buffer.is_empty() {
                    render_prefixed_line(&mut rendered, &prefix, line, raw);
                } else {
                    state.line_buffer.extend_from_slice(line);
                    render_prefixed_line(&mut rendered, &prefix, &state.line_buffer, raw);
                    state.line_buffer.clear();
                }
            } else {
                state.line_buffer.extend_from_slice(line);
            }
        }
        drop(tasks);

        if !rendered.is_empty() {
            self.stdout.write(&rendered, false);
        }
    }
}

/// Size of the blocks [`find_byte`] skips at a time.
const SCAN_BLOCK: usize = 32;

/// Index of the first `needle` in `bytes`.
///
/// Whole blocks without `needle` are skipped with a branch-free test that
/// vectorizes, so long lines cost far less than a byte-at-a-time search.
fn find_byte(bytes: &[u8], needle: u8) -> Option<usize> {
    let (blocks, _) = bytes.as_chunks::<SCAN_BLOCK>();
    let skipped = blocks
        .iter()
        .take_while(|block| !block.iter().fold(false, |found, &b| found | (b == needle)))
        .count();
    let start = skipped * SCAN_BLOCK;
    bytes[start..]
        .iter()
        .position(|&b| b == needle)
        .map(|index| start + index)
}

/// Same pieces as `bytes.split_inclusive(|b| *b == needle)`, found with
/// [`find_byte`].
fn split_inclusive_byte(bytes: &[u8], needle: u8) -> impl Iterator<Item = &[u8]> {
    let mut rest = bytes;
    std::iter::from_fn(move || {
        if rest.is_empty() {
            return None;
        }
        let end = find_byte(rest, needle).map_or(rest.len(), |index| index + 1);
        let (piece, tail) = rest.split_at(end);
        rest = tail;
        Some(piece)
    })
}

/// Render a complete line with per-chunk prefix handling for `\r`.
///
/// Under raw mode each `\r`-delimited chunk is newline-normalized on its
/// own, exactly as if it had been written separately.
fn render_prefixed_line(out: &mut Vec<u8>, prefix: &str, line: &[u8], raw: bool) {
    let mut is_first = true;
    for chunk in split_inclusive_byte(line, b'\r') {
        if is_first || chunk != b"\n" {
            out.extend_from_slice(prefix.as_bytes());
        }
        if raw {
            normalize_newlines_into(out, chunk);
        } else {
            out.extend_from_slice(chunk);
        }
        is_first = false;
    }
}

impl LogSink for TerminalSink {
    fn enabled(&self, level: Level) -> bool {
        if self.is_tui_active() {
            return false;
        }
        if self.stdout_reserved {
            matches!(level, Level::Warn | Level::Error)
        } else {
            true
        }
    }

    fn emit(&self, event: &LogEvent) {
        let Some(policy) = self.render_policy() else {
            return;
        };

        if let Source::Task(id) = event.source()
            && stream_disposition(policy.filter.as_deref(), id) == StreamDisposition::Suppress
        {
            return;
        }

        match event.level() {
            Level::Info => {
                if self.stdout_reserved {
                    return;
                }
                // Print the raw message — it may carry its own ANSI
                // formatting (e.g., summary colors). Don't wrap in GREY.
                let prefix = self.timestamp_prefix(event.timestamp());
                let message = self.prefix_lines(&prefix, &format!("{}\n", event.message()));
                self.stdout.write(message.as_bytes(), policy.raw_terminal);
            }
            Level::Warn | Level::Error => {
                if let Some(line) = self.format_stderr(event) {
                    self.stderr.write(line.as_bytes(), policy.raw_terminal);
                }
            }
            _ => {}
        }
    }

    fn task_output(&self, task: &str, channel: OutputChannel, bytes: &[u8]) {
        self.emit_task_output(task, channel, bytes, None);
    }

    fn task_output_at(
        &self,
        task: &str,
        channel: OutputChannel,
        bytes: &[u8],
        emitted_at: SystemTime,
    ) {
        self.emit_task_output(task, channel, bytes, Some(emitted_at));
    }

    fn register_task(&self, task: &str, prefix: &str) {
        let styled = self.color_selector.prefix_with_color(task, prefix);
        let formatted = self.color_config.apply(styled).to_string();
        let mut tasks = self
            .tasks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        tasks.entry(task.to_string()).or_insert(TaskRenderState {
            prefix: formatted,
            line_buffer: Vec::with_capacity(512),
        });
    }

    fn begin_task_group(&self, task: &str, is_error: bool) {
        if self.stdout_reserved || self.is_tui_active() {
            return;
        }
        if self.ci_annotations {
            if is_error {
                self.stdout.write_line(&format!("\x1b[;31m{task}\x1b[;0m"));
            } else {
                self.stdout.write_line(&format!("::group::{task}"));
            }
        }
    }

    fn end_task_group(&self, _task: &str, is_error: bool) {
        if self.stdout_reserved || self.is_tui_active() {
            return;
        }
        // Error tasks use a red header instead of ::group::, so
        // emitting ::endgroup:: would be unpaired.
        if self.ci_annotations && !is_error {
            self.stdout.write_line("::endgroup::");
        }
    }
}

impl TerminalSink {
    fn emit_task_output(
        &self,
        task: &str,
        _channel: OutputChannel,
        bytes: &[u8],
        emitted_at: Option<SystemTime>,
    ) {
        if self.stdout_reserved {
            return;
        }
        let Some(policy) = self.render_policy() else {
            return;
        };
        match stream_disposition(policy.filter.as_deref(), task) {
            StreamDisposition::Suppress => {}
            StreamDisposition::Verbatim => self.stdout.write(bytes, policy.raw_terminal),
            StreamDisposition::Prefixed => {
                self.write_task_output(task, bytes, policy.raw_terminal, emitted_at);
            }
        }
    }

    fn format_stderr(&self, event: &LogEvent) -> Option<String> {
        let badge = match event.level() {
            Level::Error => self.color_config.apply(BOLD_RED.apply_to(" ERROR ")),
            Level::Warn => self
                .color_config
                .apply(BOLD_YELLOW_REVERSE.apply_to(" WARNING ")),
            _ => return None,
        };

        let message_style = match event.level() {
            Level::Error => &*BOLD_RED,
            Level::Warn => &*YELLOW,
            _ => return None,
        };

        // Build the output up front so it can be newline-normalized in one
        // pass before writing (important under raw mode).
        let mut human = String::new();

        // Task-scoped events get the task ID prefix so the user
        // knows which task produced the warning/error.
        if let Source::Task(id) = event.source() {
            human.push_str(
                &self
                    .color_config
                    .apply(BOLD.apply_to(format!("{id}: ")))
                    .to_string(),
            );
        }

        human.push_str(&format!(
            "{badge} {}",
            self.color_config
                .apply(message_style.apply_to(event.message()))
        ));

        for (key, value) in event.fields() {
            human.push_str(&format!(
                " {}",
                self.color_config
                    .apply(GREY.apply_to(format!("{key}={value}")))
            ));
        }

        human.push('\n');

        let mut line = String::new();
        // GitHub Actions annotation — must start the line for
        // the runner to parse it as a workflow command.
        if self.ci_annotations && event.level() == Level::Error {
            line.push_str(&format!("::error::{}\n", event.message()));
        }
        let prefix = self.timestamp_prefix(event.timestamp());
        line.push_str(&self.prefix_lines(&prefix, &human));
        Some(line)
    }
}

#[cfg(test)]
#[derive(Clone, Default)]
pub(crate) struct Recorder(Arc<Mutex<Vec<u8>>>);

#[cfg(test)]
impl Recorder {
    pub(crate) fn bytes(&self) -> Vec<u8> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub(crate) fn text(&self) -> String {
        String::from_utf8_lossy(&self.bytes()).into_owned()
    }

    pub(crate) fn take(&self) -> Vec<u8> {
        std::mem::take(
            &mut *self
                .0
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
        )
    }
}

#[cfg(test)]
impl Write for Recorder {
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

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use turborepo_log::{Logger, Source, Subsystem, sinks::collector::CollectorSink};

    use super::*;

    fn info_event(msg: &str) -> LogEvent {
        LogEvent::new(Level::Info, Source::turbo(Subsystem::Run), msg)
    }

    fn warn_event(msg: &str) -> LogEvent {
        LogEvent::new(Level::Warn, Source::turbo(Subsystem::Cache), msg)
    }

    fn error_event(msg: &str) -> LogEvent {
        LogEvent::new(Level::Error, Source::turbo(Subsystem::Run), msg)
    }

    fn task_warn_event(task: &str, msg: &str) -> LogEvent {
        LogEvent::new(Level::Warn, Source::task(task), msg)
    }

    fn buffered_sink(
        stdout_reserved: bool,
        ci_annotations: bool,
    ) -> (Arc<TerminalSink>, Recorder, Recorder) {
        let stdout = Recorder::default();
        let stderr = Recorder::default();
        let sink = Arc::new(TerminalSink::with_writers(
            ColorConfig::new(true),
            stdout_reserved,
            ci_annotations,
            stdout.clone(),
            stderr.clone(),
        ));
        (sink, stdout, stderr)
    }

    fn fixed_clock(_: SystemTime) -> String {
        "14:32:15.123".to_owned()
    }

    fn epoch_millis_clock(time: SystemTime) -> String {
        time.duration_since(SystemTime::UNIX_EPOCH)
            .expect("test time is after the epoch")
            .as_millis()
            .to_string()
    }

    fn timestamped_sink(
        color_config: ColorConfig,
        ci_annotations: bool,
    ) -> (Arc<TerminalSink>, Recorder, Recorder) {
        timestamped_sink_with_clock(color_config, ci_annotations, fixed_clock)
    }

    fn timestamped_sink_with_clock(
        color_config: ColorConfig,
        ci_annotations: bool,
        clock: fn(SystemTime) -> String,
    ) -> (Arc<TerminalSink>, Recorder, Recorder) {
        let stdout = Recorder::default();
        let stderr = Recorder::default();
        let sink = Arc::new(
            TerminalSink::with_writers(
                color_config,
                false,
                ci_annotations,
                stdout.clone(),
                stderr.clone(),
            )
            .with_timestamps(true)
            .with_clock(clock),
        );
        (sink, stdout, stderr)
    }

    #[test]
    fn emits_all_levels_without_panic() {
        let (sink, stdout, stderr) = buffered_sink(false, false);
        let collector = Arc::new(CollectorSink::new());
        let logger = Arc::new(Logger::new(vec![
            Box::new(sink),
            Box::new(collector.clone()),
        ]));

        let handle = logger.handle(Source::turbo(Subsystem::Cache));
        handle.info("test info").emit();
        handle.warn("test warning").emit();
        handle.error("test error").field("code", 1).emit();

        assert_eq!(collector.events().len(), 3);
        assert_eq!(stdout.text(), "test info\n");
        assert!(stderr.text().contains("test warning"));
        assert!(stderr.text().contains("test error"));
    }

    #[test]
    fn unreserved_sink_enables_all_levels() {
        let (sink, _, _) = buffered_sink(false, false);

        assert!(!sink.stdout_reserved());
        assert!(sink.enabled(Level::Info));
        assert!(sink.enabled(Level::Warn));
        assert!(sink.enabled(Level::Error));
    }

    #[test]
    fn stdout_reserved_suppresses_info_and_task_output_but_keeps_stderr() {
        let (sink, stdout, stderr) = buffered_sink(true, false);
        sink.register_task("a", "a");

        assert!(sink.stdout_reserved());
        assert!(!sink.enabled(Level::Info));
        assert!(sink.enabled(Level::Warn));
        assert!(sink.enabled(Level::Error));

        sink.emit(&info_event("prelude"));
        sink.task_output("a", OutputChannel::Stdout, b"task stdout\n");
        sink.emit(&warn_event("cache warning"));

        assert!(
            stdout.bytes().is_empty(),
            "reserved stdout must receive no info or task output"
        );
        assert!(
            stderr.text().contains("cache warning"),
            "stderr warnings must still emit when stdout is reserved"
        );
    }

    #[test]
    fn screen_guard_is_exclusive_and_restores_on_drop() {
        let (sink, stdout, stderr) = buffered_sink(false, false);

        let guard = sink
            .try_acquire_screen()
            .expect("first screen acquisition should succeed");
        assert!(
            sink.try_acquire_screen().is_none(),
            "second screen acquisition must fail while guard is held"
        );
        assert!(!sink.enabled(Level::Info));
        assert!(!sink.enabled(Level::Warn));
        assert!(!sink.enabled(Level::Error));

        sink.emit(&info_event("hidden info"));
        sink.emit(&warn_event("hidden warn"));
        assert!(stdout.bytes().is_empty());
        assert!(stderr.bytes().is_empty());

        drop(guard);

        assert!(sink.enabled(Level::Info));
        assert!(sink.enabled(Level::Warn));
        assert!(sink.enabled(Level::Error));
        assert!(
            sink.try_acquire_screen().is_some(),
            "screen must be acquirable again after guard drop"
        );
    }

    #[test]
    fn stdout_reserved_survives_screen_guard_toggle_and_drop() {
        let (sink, stdout, stderr) = buffered_sink(true, false);
        let mut guard = sink.try_acquire_screen().expect("acquire screen");

        assert!(!sink.enabled(Level::Info));
        assert!(!sink.enabled(Level::Warn));

        guard.stream(None);
        assert!(!sink.enabled(Level::Info));
        assert!(sink.enabled(Level::Warn));

        sink.emit(&info_event("must not leak"));
        sink.emit(&warn_event("visible warn"));
        assert!(stdout.bytes().is_empty());
        assert!(stderr.text().contains("visible warn"));

        drop(guard);

        assert!(!sink.enabled(Level::Info));
        assert!(sink.enabled(Level::Warn));
        assert!(sink.enabled(Level::Error));

        sink.emit(&info_event("still reserved"));
        sink.emit(&warn_event("after drop warn"));
        assert!(stdout.bytes().is_empty());
        assert!(stderr.text().contains("after drop warn"));
    }

    #[test]
    fn screen_guard_owns_raw_terminal_and_stream_filter_and_resets_both_on_drop() {
        let (sink, stdout, stderr) = buffered_sink(false, false);
        sink.register_task("a", "a");
        sink.register_task("b", "b");

        let mut guard = sink.try_acquire_screen().expect("acquire screen");
        guard.set_raw_terminal(true);
        guard.stream(Some("a".to_string()));

        sink.task_output("a", OutputChannel::Stdout, b"a-line\n");
        sink.task_output("b", OutputChannel::Stdout, b"b-line\n");
        sink.emit(&task_warn_event("a", "a-warn"));
        sink.emit(&task_warn_event("b", "b-warn"));
        sink.emit(&info_event("turbo-info"));

        assert_eq!(
            stdout.take(),
            b"a-line\r\nturbo-info\r\n",
            "selected task streams verbatim and non-task info passes under raw mode"
        );
        let stderr_text = String::from_utf8_lossy(&stderr.take()).into_owned();
        assert!(stderr_text.contains("a-warn") && stderr_text.contains("\r\n"));
        assert!(!stderr_text.contains("b-warn"));

        guard.take_screen();
        sink.task_output("a", OutputChannel::Stdout, b"hidden\n");
        sink.emit(&warn_event("hidden"));
        assert!(stdout.take().is_empty());
        assert!(stderr.take().is_empty());

        guard.stream(None);
        sink.task_output("b", OutputChannel::Stdout, b"b-raw\n");
        assert_eq!(
            stdout.take(),
            b"b: b-raw\r\n",
            "take_screen clears the filter while keeping raw mode active"
        );

        drop(guard);

        sink.task_output("a", OutputChannel::Stdout, b"a-cooked\n");
        sink.task_output("b", OutputChannel::Stdout, b"b-cooked\n");
        assert_eq!(
            stdout.take(),
            b"a: a-cooked\nb: b-cooked\n",
            "dropping ScreenGuard resets raw mode and task filter"
        );
    }

    #[test]
    fn panicking_tui_thread_drops_screen_guard_and_restores_streaming() {
        let (sink, stdout, _) = buffered_sink(false, false);
        let mut guard = sink.try_acquire_screen().expect("acquire screen");
        guard.set_raw_terminal(true);
        guard.stream(Some("only-a".to_string()));
        guard.take_screen();

        let handle = std::thread::spawn(move || {
            let _held = guard;
            panic!("simulated TUI render panic");
        });
        assert!(handle.join().is_err(), "thread should panic");

        assert!(sink.enabled(Level::Info));
        assert!(sink.enabled(Level::Warn));
        sink.emit(&info_event("recovered"));
        assert_eq!(
            stdout.take(),
            b"recovered\n",
            "streaming must resume with cooked newlines after TUI panic"
        );
        assert!(sink.try_acquire_screen().is_some());
    }

    #[test]
    fn single_task_stream_is_verbatim_and_all_tasks_are_prefixed() {
        assert_eq!(
            stream_disposition(None, "a"),
            StreamDisposition::Prefixed,
            "no filter streams every task with its prefix"
        );
        assert_eq!(
            stream_disposition(Some("a"), "a"),
            StreamDisposition::Verbatim,
            "the selected task's output is shown exactly as in the TUI"
        );
        assert_eq!(
            stream_disposition(Some("a"), "b"),
            StreamDisposition::Suppress,
            "other tasks are dropped while a single task is streamed"
        );
    }

    #[test]
    fn write_bytes_normalizes_newlines_under_raw_mode() {
        let mut buf = Vec::new();
        write_bytes(&mut buf, b"a\nb\n", false);
        assert_eq!(buf, b"a\nb\n", "no normalization when not in raw mode");

        let mut buf = Vec::new();
        write_bytes(&mut buf, b"a\nb\r\n", true);
        assert_eq!(
            buf, b"a\r\nb\r\n",
            "lone \\n becomes \\r\\n, existing \\r\\n untouched"
        );
    }

    #[test]
    fn has_bare_lf_matches_normalization() {
        for (bytes, bare) in [
            (&b""[..], false),
            (b"\n", true),
            (b"\r\n", false),
            (b"\r", false),
            (b"a\r\nb\r\n", false),
            (b"a\r\nb\n", true),
            (b"\nb\r\n", true),
            (b"\r\r\n\n", true),
            (b"no newline", false),
        ] {
            assert_eq!(has_bare_lf(bytes), bare, "{bytes:?}");
            assert_eq!(normalize_newlines(bytes) != bytes, bare, "{bytes:?}");
        }
        // Long input exercises the vectorized scan, with the only bare LF last.
        let mut long = b"line\r\n".repeat(10_000);
        assert!(!has_bare_lf(&long));
        long.push(b'\n');
        assert!(has_bare_lf(&long));
    }

    #[test]
    fn split_inclusive_byte_matches_std() {
        let long = "x".repeat(100);
        let inputs = [
            String::new(),
            "\n".to_string(),
            "a\nb".to_string(),
            "a\n\n".to_string(),
            "no break".to_string(),
            format!("{long}\n{long}"),
            format!("{}\n", "y".repeat(31)),
            format!("{}\n", "y".repeat(32)),
            format!("{}\n{}\n", "y".repeat(63), "z".repeat(64)),
            format!("\r{long}\r\n{long}\r"),
        ];
        for input in &inputs {
            for needle in *b"\n\r" {
                let bytes = input.as_bytes();
                let ours: Vec<&[u8]> = split_inclusive_byte(bytes, needle).collect();
                let std: Vec<&[u8]> = bytes.split_inclusive(|b| *b == needle).collect();
                assert_eq!(ours, std, "{input:?} split on {needle}");
            }
        }
    }

    #[test]
    fn render_prefixed_line_matches_per_chunk_writes() {
        let render = |line: &[u8], raw: bool| {
            let mut out = Vec::new();
            render_prefixed_line(&mut out, "P:", line, raw);
            out
        };
        assert_eq!(render(b"a\n", false), b"P:a\n");
        assert_eq!(render(b"b\r\n", false), b"P:b\r\n");
        assert_eq!(render(b"x\ry\n", false), b"P:x\rP:y\n");
        assert_eq!(render(b"a\n", true), b"P:a\r\n");
        // Each `\r`-delimited chunk is normalized on its own, as when the
        // chunks were written separately.
        assert_eq!(render(b"b\r\n", true), b"P:b\r\r\n");
        assert_eq!(render(b"x\ry\n", true), b"P:x\rP:y\r\n");
    }

    #[test]
    fn screen_guard_only_suppresses_terminal_sink() {
        let (sink, stdout, stderr) = buffered_sink(false, false);
        let collector = Arc::new(CollectorSink::new());
        let logger = Arc::new(Logger::new(vec![
            Box::new(sink.clone()),
            Box::new(collector.clone()),
        ]));

        let handle = logger.handle(Source::turbo(Subsystem::Cache));
        handle.warn("before guard").emit();

        let _guard = sink.try_acquire_screen().expect("acquire screen");
        handle.warn("while guard held").emit();

        assert_eq!(collector.events().len(), 2);
        assert!(stderr.text().contains("before guard"));
        assert!(!stderr.text().contains("while guard held"));
        assert!(stdout.bytes().is_empty());
    }

    #[test]
    fn task_output_prefixes_whole_lines_and_holds_partial_ones() {
        let (sink, stdout, _) = buffered_sink(false, false);
        sink.register_task("a", "a");
        sink.register_task("b", "b");

        sink.task_output("a", OutputChannel::Stdout, b"one\ntwo\npart");
        assert_eq!(
            stdout.take(),
            b"a: one\na: two\n",
            "every complete line carries the task's prefix and an incomplete one waits"
        );

        sink.task_output("a", OutputChannel::Stdout, b"ial\n");
        assert_eq!(
            stdout.take(),
            b"a: partial\n",
            "the prefix belongs to the line, not to the chunk it arrived in"
        );

        sink.task_output("b", OutputChannel::Stdout, b"cache hit\n");
        assert_eq!(
            stdout.take(),
            b"b: cache hit\n",
            "each task keeps its own prefix and its own partial line"
        );

        sink.task_output("unregistered", OutputChannel::Stdout, b"raw\n");
        assert_eq!(
            stdout.take(),
            b"raw\n",
            "output from a task nobody registered passes through unprefixed"
        );
    }

    #[test]
    fn carriage_returns_restart_the_prefixed_line() {
        let (sink, stdout, _) = buffered_sink(false, false);
        sink.register_task("build", "build");

        sink.task_output("build", OutputChannel::Stdout, b"10%\r20%\r100%\n");
        assert_eq!(
            stdout.take(),
            b"build: 10%\rbuild: 20%\rbuild: 100%\n",
            "a progress bar's carriage returns rewrite the prefix at the line start"
        );
    }

    #[test]
    fn streamed_task_output_keeps_carriage_returns_verbatim() {
        let (sink, stdout, _) = buffered_sink(false, false);
        sink.register_task("build", "build");
        let mut guard = sink.try_acquire_screen().expect("acquire screen");
        guard.set_raw_terminal(true);
        guard.stream(Some("build".to_string()));

        sink.task_output("build", OutputChannel::Stdout, b"10%\r20%\n");
        assert_eq!(
            stdout.take(),
            b"10%\r20%\r\n",
            "a streamed task writes verbatim, with lone newlines normalized for raw mode"
        );
    }

    #[test]
    fn github_actions_groups_wrap_a_grouped_task() {
        let (sink, stdout, _) = buffered_sink(false, true);
        sink.register_task("api", "api");

        sink.begin_task_group("api", false);
        sink.task_output("api", OutputChannel::Stdout, b"compiled\n");
        sink.end_task_group("api", false);

        assert_eq!(
            stdout.take(),
            b"::group::api\napi: compiled\n::endgroup::\n",
            "the group opens, holds the prefixed output and closes"
        );
    }

    #[test]
    fn github_actions_error_group_is_headed_but_not_closed() {
        let (sink, stdout, _) = buffered_sink(false, true);

        sink.begin_task_group("api", true);
        sink.task_output("api", OutputChannel::Stdout, b"failed\n");
        sink.end_task_group("api", true);

        assert_eq!(
            stdout.take(),
            b"\x1b[;31mapi\x1b[;0m\nfailed\n",
            "an error task gets a red header and no ::endgroup:: to leave unpaired"
        );
    }

    #[test]
    fn groups_stay_off_when_stdout_is_reserved_or_the_tui_owns_the_screen() {
        let (reserved, reserved_stdout, _) = buffered_sink(true, true);
        reserved.begin_task_group("api", false);
        reserved.end_task_group("api", false);
        assert!(
            reserved_stdout.bytes().is_empty(),
            "reserved stdout gets no group markers"
        );

        let (sink, stdout, _) = buffered_sink(false, true);
        let _guard = sink.try_acquire_screen().expect("acquire screen");
        sink.begin_task_group("api", false);
        sink.end_task_group("api", false);
        assert!(
            stdout.bytes().is_empty(),
            "the TUI owns the screen, so the runner gets no group markers"
        );
    }

    #[test]
    fn timestamps_mode_prefixes_lines_on_both_streams_in_order() {
        let (sink, stdout, stderr) = timestamped_sink(ColorConfig::new(true), false);
        sink.register_task("a", "a");
        sink.register_task("b", "b");

        sink.emit(&info_event("prelude"));
        sink.task_output("a", OutputChannel::Stdout, b"one\ntwo\npar");
        sink.task_output("b", OutputChannel::Stdout, b"b-line\n");
        sink.task_output("a", OutputChannel::Stdout, b"tial\n");
        sink.emit(&task_warn_event("a", "slow"));
        sink.emit(&error_event("boom"));

        assert_eq!(
            stdout.text(),
            "[14:32:15.123] prelude\n[14:32:15.123] a: one\n[14:32:15.123] a: two\n[14:32:15.123] \
             b: b-line\n[14:32:15.123] a: partial\n",
            "stdout keeps its order and stamps every line"
        );
        assert_eq!(
            stderr.text(),
            "[14:32:15.123] a:  WARNING  slow\n[14:32:15.123]  ERROR  boom\n",
            "stderr keeps its order and stamps every line"
        );
    }

    #[test]
    fn timestamps_mode_uses_emission_time_for_events_and_grouped_output() {
        use std::time::Duration;

        let (sink, stdout, _) =
            timestamped_sink_with_clock(ColorConfig::new(true), false, epoch_millis_clock);
        sink.register_task("a", "a");

        sink.emit(&LogEvent::with_timestamp(
            Level::Info,
            Source::turbo(Subsystem::Run),
            "event",
            SystemTime::UNIX_EPOCH + Duration::from_millis(400),
        ));
        sink.task_output_at(
            "a",
            OutputChannel::Stdout,
            b"first\n",
            SystemTime::UNIX_EPOCH + Duration::from_millis(500),
        );
        sink.task_output_at(
            "a",
            OutputChannel::Stdout,
            b"second\n",
            SystemTime::UNIX_EPOCH + Duration::from_millis(900),
        );

        assert_eq!(
            stdout.text(),
            "[400] event\n[500] a: first\n[900] a: second\n",
            "events and buffered output keep the time they were emitted"
        );
    }

    #[test]
    fn timestamp_prefix_is_grey_when_color_is_enabled() {
        let (sink, stdout, _) = timestamped_sink(ColorConfig::new(false), false);

        sink.emit(&info_event("hello"));

        assert_eq!(
            stdout.text(),
            "\x1b[2m[14:32:15.123]\x1b[0m hello\n",
            "the clock is rendered grey before the message"
        );
    }

    #[test]
    fn timestamps_mode_keeps_github_actions_markers_unprefixed() {
        let (sink, stdout, stderr) = timestamped_sink(ColorConfig::new(true), true);
        sink.register_task("api", "api");

        sink.begin_task_group("api", false);
        sink.task_output("api", OutputChannel::Stdout, b"compiled\n");
        sink.end_task_group("api", false);
        sink.emit(&error_event("boom"));

        assert_eq!(
            stdout.text(),
            "::group::api\n[14:32:15.123] api: compiled\n::endgroup::\n",
            "workflow markers start the line so GitHub Actions can parse them"
        );
        assert_eq!(
            stderr.text(),
            "::error::boom\n[14:32:15.123]  ERROR  boom\n",
            "only the human error line carries the clock"
        );
    }

    #[test]
    fn timestamps_mode_restamps_carriage_return_progress() {
        let (sink, stdout, _) = timestamped_sink(ColorConfig::new(true), false);
        sink.register_task("build", "build");

        sink.task_output("build", OutputChannel::Stdout, b"10%\r20%\r100%\n");

        assert_eq!(
            stdout.text(),
            "[14:32:15.123] build: 10%\r[14:32:15.123] build: 20%\r[14:32:15.123] build: 100%\n",
            "each rewrite of a progress line starts with the clock"
        );
    }

    #[test]
    fn lines_keep_their_order_on_the_stream_they_belong_to() {
        let (sink, stdout, stderr) = buffered_sink(false, true);
        sink.register_task("api", "api");

        sink.emit(&info_event("prelude"));
        sink.begin_task_group("api", false);
        sink.task_output("api", OutputChannel::Stdout, b"build\n");
        sink.emit(&task_warn_event("api", "slow"));
        sink.emit(&error_event("boom"));
        sink.task_output("api", OutputChannel::Stdout, b"done\n");
        sink.end_task_group("api", false);

        assert_eq!(
            stdout.text(),
            "prelude\n::group::api\napi: build\napi: done\n::endgroup::\n",
            "stdout keeps the order its lines were written in"
        );
        assert_eq!(
            stderr.text(),
            "api:  WARNING  slow\n::error::boom\n ERROR  boom\n",
            "warnings and errors keep their order on stderr, annotations first"
        );
    }
}
