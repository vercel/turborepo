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

        let mut human = String::new();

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
    use std::{
        io::{self, Write},
        sync::Arc,
        time::Duration,
    };

    use proptest::{
        prelude::*,
        test_runner::{Config as ProptestConfig, FileFailurePersistence},
    };
    use turborepo_log::{Logger, Source, Subsystem, sinks::collector::CollectorSink};
    use turborepo_style::ColorStripWriter;

    use super::*;

    const DEFAULT_CASES: u32 = 96;
    const EXTENDED_CASES: u32 = 512;

    fn proptest_config(cases: u32) -> ProptestConfig {
        ProptestConfig {
            cases,
            failure_persistence: Some(Box::new(FileFailurePersistence::WithSource(
                "proptest-regressions",
            ))),
            ..ProptestConfig::default()
        }
    }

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

    fn fixed_clock(_: SystemTime) -> String {
        "14:32:15.123".to_owned()
    }

    fn epoch_millis_clock(time: SystemTime) -> String {
        time.duration_since(SystemTime::UNIX_EPOCH)
            .expect("test time is after the epoch")
            .as_millis()
            .to_string()
    }

    fn configured_sink(
        color_config: ColorConfig,
        stdout_reserved: bool,
        ci_annotations: bool,
        timestamps: bool,
        clock: fn(SystemTime) -> String,
    ) -> (Arc<TerminalSink>, Recorder, Recorder) {
        let stdout = Recorder::default();
        let stderr = Recorder::default();
        let sink = Arc::new(
            TerminalSink::with_writers(
                color_config,
                stdout_reserved,
                ci_annotations,
                stdout.clone(),
                stderr.clone(),
            )
            .with_timestamps(timestamps)
            .with_clock(clock),
        );
        (sink, stdout, stderr)
    }

    fn buffered_sink(
        stdout_reserved: bool,
        ci_annotations: bool,
    ) -> (Arc<TerminalSink>, Recorder, Recorder) {
        configured_sink(
            ColorConfig::new(true),
            stdout_reserved,
            ci_annotations,
            false,
            fixed_clock,
        )
    }

    fn timestamped_sink(
        color_config: ColorConfig,
        ci_annotations: bool,
    ) -> (Arc<TerminalSink>, Recorder, Recorder) {
        configured_sink(color_config, false, ci_annotations, true, fixed_clock)
    }

    fn strip_sgr_whole_and_bytewise(bytes: &[u8]) -> Vec<u8> {
        let mut whole = Vec::new();
        {
            let mut writer = ColorStripWriter::new(&mut whole, true);
            writer.write_all(bytes).unwrap();
        }
        let mut bytewise = Vec::new();
        {
            let mut writer = ColorStripWriter::new(&mut bytewise, true);
            for b in bytes.chunks(1) {
                writer.write_all(b).unwrap();
            }
        }
        assert_eq!(whole, bytewise, "1-byte and whole SGR stripping must agree");
        whole
    }

    fn partition_bytes<'a>(input: &'a [u8], cut_points: &[usize]) -> Vec<&'a [u8]> {
        if input.is_empty() {
            return vec![&[]];
        }
        let mut offsets: Vec<usize> = cut_points.iter().map(|&p| p % (input.len() + 1)).collect();
        offsets.sort_unstable();
        let mut chunks = Vec::with_capacity(offsets.len() + 1);
        let mut start = 0;
        for end in offsets {
            chunks.push(&input[start..end]);
            start = end;
        }
        chunks.push(&input[start..]);
        chunks
    }

    fn reference_normalize_newlines(bytes: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(bytes.len());
        let mut prev = None;
        for &b in bytes {
            if b == b'\n' && prev != Some(b'\r') {
                out.push(b'\r');
            }
            out.push(b);
            prev = Some(b);
        }
        out
    }

    fn reference_prefixed_output(prefix: &str, payload: &[u8], raw_terminal: bool) -> Vec<u8> {
        let mut out = Vec::new();
        for line in payload.split_inclusive(|&b| b == b'\n') {
            if !line.ends_with(b"\n") {
                continue;
            }
            for (idx, chunk) in line.split_inclusive(|&b| b == b'\r').enumerate() {
                if idx == 0 || chunk != b"\n" {
                    out.extend_from_slice(prefix.as_bytes());
                }
                if raw_terminal {
                    out.extend_from_slice(&reference_normalize_newlines(chunk));
                } else {
                    out.extend_from_slice(chunk);
                }
            }
        }
        out
    }

    struct SinkTaskWriter<'a> {
        sink: &'a TerminalSink,
        task: &'a str,
        emitted_at: SystemTime,
    }

    impl Write for SinkTaskWriter<'_> {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.sink
                .task_output_at(self.task, OutputChannel::Stdout, buf, self.emitted_at);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn run_task_chunks(
        color_config: ColorConfig,
        timestamps: bool,
        raw_terminal: bool,
        prefix: &str,
        chunks: &[&[u8]],
        strip_input: Option<bool>,
        trailing_newline: bool,
    ) -> Vec<u8> {
        let (sink, stdout, _) =
            configured_sink(color_config, false, false, timestamps, fixed_clock);
        sink.register_task("task", prefix);
        let _guard = if raw_terminal {
            let mut guard = sink.try_acquire_screen().expect("acquire screen");
            guard.set_raw_terminal(true);
            guard.stream(None);
            Some(guard)
        } else {
            None
        };
        let ts = SystemTime::UNIX_EPOCH + Duration::from_secs(1);

        if let Some(strip) = strip_input {
            let mut writer = ColorStripWriter::new(
                SinkTaskWriter {
                    sink: &sink,
                    task: "task",
                    emitted_at: ts,
                },
                strip,
            );
            for chunk in chunks {
                writer.write_all(chunk).unwrap();
            }
            if trailing_newline {
                writer.write_all(b"\n").unwrap();
            }
            writer.flush().unwrap();
        } else {
            for chunk in chunks {
                sink.task_output_at("task", OutputChannel::Stdout, chunk, ts);
            }
            if trailing_newline {
                sink.task_output_at("task", OutputChannel::Stdout, b"\n", ts);
            }
        }
        stdout.bytes()
    }

    fn newline_bytes_strategy() -> impl Strategy<Value = Vec<u8>> {
        let piece = prop_oneof![
            3 => Just(b"\n".to_vec()),
            3 => Just(b"\r\n".to_vec()),
            2 => Just(b"\r".to_vec()),
            2 => Just(b"\r\r\n".to_vec()),
            2 => Just("café 🚀 日本語".as_bytes().to_vec()),
            2 => Just(b"\x1b[31mred\x1b[0m".to_vec()),
            1 => Just(b"x".repeat(31)),
            1 => Just(b"y".repeat(32)),
            1 => Just(b"z".repeat(65)),
            2 => prop::collection::vec(any::<u8>(), 0..=8),
        ];
        prop::collection::vec(piece, 0..20).prop_map(|parts| parts.concat())
    }

    fn task_stream_strategy()
    -> impl Strategy<Value = (bool, bool, bool, Vec<u8>, Vec<u8>, Vec<usize>)> {
        let segment = prop_oneof![
            3 => Just(b"hello ".to_vec()),
            3 => Just("café 日本語 🚀 e\u{0301}".as_bytes().to_vec()),
            3 => Just(b"\x1b[31mred\x1b[39m".to_vec()),
            2 => Just(b"\x1b[38:2::255:0:0mrgb\x1b[m".to_vec()),
            2 => Just(b"\x1b[1A\x1b[2K\x1b]0;title\x07".to_vec()),
            2 => Just(b"50%\r100%".to_vec()),
            2 => Just(b"\r".to_vec()),
            1 => Just(b"a".repeat(31)),
            1 => Just(b"b".repeat(32)),
            1 => Just(b"c".repeat(64)),
            1 => Just(b"d".repeat(80)),
        ];
        let line_ending = prop_oneof![Just(b"\n".to_vec()), Just(b"\r\n".to_vec())];
        let complete_line = (prop::collection::vec(segment.clone(), 0..=4), line_ending).prop_map(
            |(parts, end)| {
                let mut line = parts.concat();
                line.extend_from_slice(&end);
                line
            },
        );
        let trailing_partial =
            prop::collection::vec(segment, 0..=3).prop_map(|parts| parts.concat());

        (
            any::<bool>(),
            any::<bool>(),
            any::<bool>(),
            prop::collection::vec(complete_line, 0..=6).prop_map(|lines| lines.concat()),
            trailing_partial,
            prop::collection::vec(0usize..512, 0..24),
        )
    }

    #[derive(Debug, Clone)]
    struct EventSpec {
        level: u8,
        task: Option<String>,
        message: String,
        fields: Vec<(&'static str, String)>,
    }

    fn utf8_label_strategy() -> impl Strategy<Value = String> {
        prop_oneof![
            Just("web:build".to_owned()),
            Just("api".to_owned()),
            Just("café-🚀".to_owned()),
            Just("日本語タスク".to_owned()),
            Just("plain text".to_owned()),
            Just("line1\nline2".to_owned()),
            Just("cache miss 100%".to_owned()),
        ]
    }

    fn event_stream_strategy() -> impl Strategy<Value = (bool, bool, bool, Vec<EventSpec>)> {
        let field = (
            prop_oneof![Just("code"), Just("pkg"), Just("lang")],
            prop_oneof![
                Just("1".to_owned()),
                Just("café".to_owned()),
                Just("日本語".to_owned()),
                Just("🚀".to_owned()),
            ],
        );
        let event = (
            0u8..3u8,
            proptest::option::of(prop_oneof![
                Just("app-a".to_owned()),
                Just("café:build".to_owned()),
                Just("日本語:test".to_owned()),
            ]),
            utf8_label_strategy(),
            prop::collection::vec(field, 0..=3),
        )
            .prop_map(|(level, task, message, fields)| EventSpec {
                level,
                task,
                message,
                fields,
            });
        (
            any::<bool>(),
            any::<bool>(),
            any::<bool>(),
            prop::collection::vec(event, 1..=8),
        )
    }

    fn assert_normalize_newlines_case(input: &[u8]) {
        let actual = normalize_newlines(input);
        let expected = reference_normalize_newlines(input);
        assert_eq!(actual, expected, "normalize_newlines must match oracle");
        assert_eq!(
            has_bare_lf(input),
            actual != input,
            "has_bare_lf must agree with whether normalization changes bytes"
        );
        assert!(
            !has_bare_lf(&actual),
            "normalized output must contain no bare LF"
        );
        assert_eq!(
            normalize_newlines(&actual),
            actual,
            "normalize_newlines must be idempotent"
        );
    }

    fn assert_prefixed_task_output_case(
        timestamps: bool,
        raw_terminal: bool,
        empty_prefix: bool,
        complete_lines: &[u8],
        trailing_partial: &[u8],
        cut_points: &[usize],
    ) {
        let mut raw_payload = Vec::with_capacity(complete_lines.len() + trailing_partial.len());
        raw_payload.extend_from_slice(complete_lines);
        raw_payload.extend_from_slice(trailing_partial);

        let prefix = if empty_prefix { "" } else { "app:build" };
        let plain_prefix = match (timestamps, empty_prefix) {
            (false, true) => String::new(),
            (false, false) => "app:build: ".to_owned(),
            (true, true) => "[14:32:15.123] ".to_owned(),
            (true, false) => "[14:32:15.123] app:build: ".to_owned(),
        };

        let chunks = partition_bytes(&raw_payload, cut_points);
        let single_bytes: Vec<&[u8]> = raw_payload.chunks(1).collect();

        let expected_plain = reference_prefixed_output(&plain_prefix, &raw_payload, raw_terminal);
        for color_config in [ColorConfig::new(true), ColorConfig::disabled_by_user()] {
            let whole = run_task_chunks(
                color_config,
                timestamps,
                raw_terminal,
                prefix,
                &[&raw_payload],
                None,
                false,
            );
            assert_eq!(whole, expected_plain, "whole write matches oracle");
            assert_eq!(
                run_task_chunks(
                    color_config,
                    timestamps,
                    raw_terminal,
                    prefix,
                    &chunks,
                    None,
                    false,
                ),
                whole,
                "arbitrary chunking matches whole write"
            );
            assert_eq!(
                run_task_chunks(
                    color_config,
                    timestamps,
                    raw_terminal,
                    prefix,
                    &single_bytes,
                    None,
                    false,
                ),
                whole,
                "1-byte chunking matches whole write"
            );
        }

        let mut flushed_payload = raw_payload.clone();
        flushed_payload.push(b'\n');
        let expected_flushed =
            reference_prefixed_output(&plain_prefix, &flushed_payload, raw_terminal);
        assert_eq!(
            run_task_chunks(
                ColorConfig::new(true),
                timestamps,
                raw_terminal,
                prefix,
                &chunks,
                None,
                true,
            ),
            expected_flushed,
            "buffered partial line flushes identically to whole write"
        );

        let stripped_payload = strip_sgr_whole_and_bytewise(&raw_payload);
        let stripped_chunks = partition_bytes(&stripped_payload, cut_points);
        let stripped_single: Vec<&[u8]> = stripped_payload.chunks(1).collect();

        let colored_whole = run_task_chunks(
            ColorConfig::new(false),
            timestamps,
            raw_terminal,
            prefix,
            &[&stripped_payload],
            None,
            false,
        );
        assert_eq!(
            run_task_chunks(
                ColorConfig::new(false),
                timestamps,
                raw_terminal,
                prefix,
                &stripped_chunks,
                None,
                false,
            ),
            colored_whole,
            "color-on arbitrary chunking matches whole write"
        );
        assert_eq!(
            run_task_chunks(
                ColorConfig::new(false),
                timestamps,
                raw_terminal,
                prefix,
                &stripped_single,
                None,
                false,
            ),
            colored_whole,
            "color-on 1-byte chunking matches whole write"
        );
        let plain_for_stripped = run_task_chunks(
            ColorConfig::new(true),
            timestamps,
            raw_terminal,
            prefix,
            &[&stripped_payload],
            None,
            false,
        );
        assert_eq!(
            strip_sgr_whole_and_bytewise(&colored_whole),
            plain_for_stripped,
            "stripping color-on sink output matches non-color sink output"
        );

        let expected_composed_stripped =
            reference_prefixed_output(&plain_prefix, &stripped_payload, raw_terminal);
        let composed_whole = run_task_chunks(
            ColorConfig::disabled_by_user(),
            timestamps,
            raw_terminal,
            prefix,
            &[&raw_payload],
            Some(true),
            false,
        );
        assert_eq!(
            composed_whole, expected_composed_stripped,
            "ColorStripWriter -> TerminalSink whole write strips task SGR and preserves \
             non-SGR/UTF-8"
        );
        assert_eq!(
            run_task_chunks(
                ColorConfig::disabled_by_user(),
                timestamps,
                raw_terminal,
                prefix,
                &chunks,
                Some(true),
                false,
            ),
            expected_composed_stripped,
            "ColorStripWriter -> TerminalSink arbitrary chunks match whole write"
        );
        assert_eq!(
            run_task_chunks(
                ColorConfig::disabled_by_user(),
                timestamps,
                raw_terminal,
                prefix,
                &single_bytes,
                Some(true),
                false,
            ),
            expected_composed_stripped,
            "ColorStripWriter -> TerminalSink 1-byte chunks match whole write"
        );
        assert_eq!(
            run_task_chunks(
                ColorConfig::new(true),
                timestamps,
                raw_terminal,
                prefix,
                &chunks,
                Some(false),
                false,
            ),
            expected_plain,
            "disabled ColorStripWriter -> TerminalSink preserves task SGR across chunks"
        );
    }

    fn emit_spec(logger: &Arc<Logger>, spec: &EventSpec) {
        let source = match &spec.task {
            Some(task) => Source::task(task.as_str()),
            None => Source::turbo(Subsystem::Run),
        };
        let handle = logger.handle(source);
        let mut builder = match spec.level {
            0 => handle.info(spec.message.as_str()),
            1 => handle.warn(spec.message.as_str()),
            _ => handle.error(spec.message.as_str()),
        };
        for &(k, ref v) in &spec.fields {
            builder = builder.field(k, v.as_str());
        }
        builder.emit();
    }

    fn assert_events_color_equivalence_case(
        timestamps: bool,
        ci_annotations: bool,
        raw_terminal: bool,
        specs: &[EventSpec],
    ) {
        let run = |color_config: ColorConfig| -> (Vec<u8>, Vec<u8>) {
            let (sink, stdout, stderr) =
                configured_sink(color_config, false, ci_annotations, timestamps, fixed_clock);
            let _guard = if raw_terminal {
                let mut guard = sink.try_acquire_screen().expect("acquire screen");
                guard.set_raw_terminal(true);
                guard.stream(None);
                Some(guard)
            } else {
                None
            };
            let logger = Arc::new(Logger::new(vec![Box::new(sink)]));
            for spec in specs {
                emit_spec(&logger, spec);
            }
            (stdout.bytes(), stderr.bytes())
        };

        let (on_out, on_err) = run(ColorConfig::new(false));
        let (off_out, off_err) = run(ColorConfig::new(true));
        let (user_off_out, user_off_err) = run(ColorConfig::disabled_by_user());

        assert_eq!(off_out, user_off_out);
        assert_eq!(off_err, user_off_err);
        assert_eq!(
            strip_sgr_whole_and_bytewise(&on_out),
            off_out,
            "stripped color-on stdout matches non-color stdout"
        );
        assert_eq!(
            strip_sgr_whole_and_bytewise(&on_err),
            off_err,
            "stripped color-on stderr matches non-color stderr"
        );

        if raw_terminal {
            assert!(!has_bare_lf(&on_out));
            assert!(!has_bare_lf(&on_err));
            assert!(!has_bare_lf(&off_out));
            assert!(!has_bare_lf(&off_err));
        }

        if ci_annotations {
            let on_err_str = std::str::from_utf8(&on_err).expect("valid utf-8 stderr");
            let off_err_str = std::str::from_utf8(&off_err).expect("valid utf-8 stderr");
            for spec in specs.iter().filter(|s| s.level == 2) {
                let first_line = spec.message.split('\n').next().unwrap_or("");
                let needle = format!("::error::{first_line}");
                assert!(
                    on_err_str
                        .lines()
                        .any(|line| line.trim_end_matches('\r') == needle),
                    "color-on stderr must keep unprefixed ::error:: line: {on_err_str:?}"
                );
                assert!(
                    off_err_str
                        .lines()
                        .any(|line| line.trim_end_matches('\r') == needle),
                    "color-off stderr must keep unprefixed ::error:: line: {off_err_str:?}"
                );
            }
        }
    }

    #[test]
    fn proptest_normalize_newlines_and_has_bare_lf_match_oracle() {
        proptest!(
            proptest_config(DEFAULT_CASES),
            |(input in newline_bytes_strategy())| {
                assert_normalize_newlines_case(&input);
            }
        );
    }

    #[test]
    fn proptest_prefixed_task_output_chunking_and_color_strip_equivalence() {
        proptest!(
            proptest_config(DEFAULT_CASES),
            |((timestamps, raw_terminal, empty_prefix, lines, partial, cuts) in task_stream_strategy())| {
                assert_prefixed_task_output_case(
                    timestamps,
                    raw_terminal,
                    empty_prefix,
                    &lines,
                    &partial,
                    &cuts,
                );
            }
        );
    }

    #[test]
    fn proptest_events_color_strip_matches_non_color_output() {
        proptest!(
            proptest_config(DEFAULT_CASES),
            |((timestamps, ci_annotations, raw_terminal, specs) in event_stream_strategy())| {
                assert_events_color_equivalence_case(
                    timestamps,
                    ci_annotations,
                    raw_terminal,
                    &specs,
                );
            }
        );
    }

    #[test]
    #[ignore = "extended proptest exploration for TerminalSink"]
    fn extended_terminal_sink_exploration() {
        proptest!(
            proptest_config(EXTENDED_CASES),
            |(input in newline_bytes_strategy())| {
                assert_normalize_newlines_case(&input);
            }
        );
        proptest!(
            proptest_config(EXTENDED_CASES),
            |((timestamps, raw_terminal, empty_prefix, lines, partial, cuts) in task_stream_strategy())| {
                assert_prefixed_task_output_case(
                    timestamps,
                    raw_terminal,
                    empty_prefix,
                    &lines,
                    &partial,
                    &cuts,
                );
            }
        );
        proptest!(
            proptest_config(EXTENDED_CASES),
            |((timestamps, ci_annotations, raw_terminal, specs) in event_stream_strategy())| {
                assert_events_color_equivalence_case(
                    timestamps,
                    ci_annotations,
                    raw_terminal,
                    &specs,
                );
            }
        );
    }

    #[test]
    fn emits_ordered_streams_and_respects_logger_fanout() {
        let (sink, stdout, stderr) = buffered_sink(false, true);
        sink.register_task("api", "api");

        assert!(!sink.stdout_reserved());
        assert!(sink.enabled(Level::Info));
        assert!(sink.enabled(Level::Warn));
        assert!(sink.enabled(Level::Error));

        let collector = Arc::new(CollectorSink::new());
        let logger = Arc::new(Logger::new(vec![
            Box::new(sink.clone()),
            Box::new(collector.clone()),
        ]));

        let handle = logger.handle(Source::turbo(Subsystem::Cache));
        handle.info("prelude").emit();
        sink.begin_task_group("api", false);
        sink.task_output("api", OutputChannel::Stdout, b"build\n");
        logger.handle(Source::task("api")).warn("slow").emit();
        handle.error("boom").field("code", 1).emit();
        sink.task_output("api", OutputChannel::Stdout, b"done\n");
        sink.end_task_group("api", false);

        let guard = sink.try_acquire_screen().expect("acquire screen");
        handle.warn("while guard held").emit();
        drop(guard);

        assert_eq!(collector.events().len(), 4);
        assert_eq!(
            stdout.text(),
            "prelude\n::group::api\napi: build\napi: done\n::endgroup::\n",
            "stdout keeps stream ordering and group markers"
        );
        assert_eq!(
            stderr.text(),
            "api:  WARNING  slow\n::error::boom\n ERROR  boom code=1\n",
            "stderr keeps warnings, annotations, fields, and drops events while guard is held"
        );
    }

    #[test]
    fn stdout_reserved_suppresses_stdout_and_survives_screen_guard_lifecycle() {
        let (sink, stdout, stderr) = buffered_sink(true, true);
        sink.register_task("a", "a");

        assert!(sink.stdout_reserved());
        assert!(!sink.enabled(Level::Info));
        assert!(sink.enabled(Level::Warn));
        assert!(sink.enabled(Level::Error));

        sink.begin_task_group("a", false);
        sink.emit(&info_event("prelude"));
        sink.task_output("a", OutputChannel::Stdout, b"task stdout\n");
        sink.end_task_group("a", false);
        sink.emit(&warn_event("cache warning"));

        let mut guard = sink.try_acquire_screen().expect("acquire screen");
        assert!(!sink.enabled(Level::Info));
        assert!(!sink.enabled(Level::Warn));
        sink.emit(&warn_event("hidden warn"));

        guard.stream(None);
        assert!(!sink.enabled(Level::Info));
        assert!(sink.enabled(Level::Warn));
        sink.emit(&info_event("must not leak"));
        sink.emit(&warn_event("visible warn"));

        drop(guard);

        assert!(!sink.enabled(Level::Info));
        assert!(sink.enabled(Level::Warn));
        assert!(sink.enabled(Level::Error));
        sink.emit(&info_event("still reserved"));
        sink.emit(&warn_event("after drop warn"));

        assert!(
            stdout.bytes().is_empty(),
            "reserved stdout must never receive info, task output, or group markers"
        );
        let stderr_text = stderr.text();
        assert!(stderr_text.contains("cache warning"));
        assert!(!stderr_text.contains("hidden warn"));
        assert!(stderr_text.contains("visible warn"));
        assert!(stderr_text.contains("after drop warn"));
    }

    #[test]
    fn screen_guard_exclusivity_filtering_raw_mode_and_drop_reset() {
        let (sink, stdout, stderr) = buffered_sink(false, true);
        sink.register_task("a", "a");
        sink.register_task("b", "b");

        let mut guard = sink
            .try_acquire_screen()
            .expect("first screen acquisition should succeed");
        assert!(
            sink.try_acquire_screen().is_none(),
            "second screen acquisition must fail while guard is held"
        );
        assert!(!sink.enabled(Level::Info));
        assert!(!sink.enabled(Level::Warn));
        assert!(!sink.enabled(Level::Error));

        sink.begin_task_group("a", false);
        sink.emit(&info_event("hidden info"));
        sink.emit(&warn_event("hidden warn"));
        sink.end_task_group("a", false);
        assert!(stdout.take().is_empty());
        assert!(stderr.take().is_empty());

        guard.set_raw_terminal(true);
        guard.stream(Some("a".to_string()));

        sink.task_output("a", OutputChannel::Stdout, b"10%\r20%\n");
        sink.task_output("b", OutputChannel::Stdout, b"b-line\n");
        sink.emit(&task_warn_event("a", "a-warn"));
        sink.emit(&task_warn_event("b", "b-warn"));
        sink.emit(&info_event("turbo-info"));

        assert_eq!(
            stdout.take(),
            b"10%\r20%\r\nturbo-info\r\n",
            "selected task streams verbatim with raw-mode newlines and non-task info passes"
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
        sink.task_output("b", OutputChannel::Stdout, b"b-raw\r\n");
        assert_eq!(
            stdout.take(),
            b"b: b-raw\r\r\n",
            "take_screen clears the filter while keeping raw mode active"
        );

        drop(guard);

        assert!(sink.enabled(Level::Info));
        assert!(sink.enabled(Level::Warn));
        assert!(sink.enabled(Level::Error));
        sink.task_output("a", OutputChannel::Stdout, b"a-cooked\n");
        sink.task_output("b", OutputChannel::Stdout, b"b-cooked\n");
        assert_eq!(
            stdout.take(),
            b"a: a-cooked\nb: b-cooked\n",
            "dropping ScreenGuard resets raw mode and task filter"
        );
        assert!(
            sink.try_acquire_screen().is_some(),
            "screen must be acquirable again after guard drop"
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
    fn task_output_isolates_partial_lines_unregistered_tasks_empty_prefix_and_long_buffers() {
        let (sink, stdout, _) = buffered_sink(false, false);
        sink.register_task("a", "a");
        sink.register_task("b", "b");
        sink.register_task("none", "");

        sink.task_output("a", OutputChannel::Stdout, b"one\ntwo\npart");
        assert_eq!(stdout.take(), b"a: one\na: two\n");

        sink.task_output("b", OutputChannel::Stdout, b"cache hit\n");
        assert_eq!(stdout.take(), b"b: cache hit\n");

        sink.task_output("a", OutputChannel::Stdout, b"ial\n");
        assert_eq!(stdout.take(), b"a: partial\n");

        sink.task_output("none", OutputChannel::Stdout, b"unprefixed\n");
        assert_eq!(stdout.take(), b"unprefixed\n");

        sink.task_output("unregistered", OutputChannel::Stdout, b"raw\n");
        assert_eq!(stdout.take(), b"raw\n");

        let mut long = b"line\r\n".repeat(10_000);
        assert!(!has_bare_lf(&long));
        long.push(b'\n');
        assert!(has_bare_lf(&long));
    }

    #[test]
    fn github_actions_groups_error_headers_and_unprefixed_timestamps() {
        let (sink, stdout, stderr) = timestamped_sink(ColorConfig::new(true), true);
        sink.register_task("api", "api");

        sink.begin_task_group("api", false);
        sink.task_output("api", OutputChannel::Stdout, b"compiled\n");
        sink.end_task_group("api", false);

        sink.begin_task_group("fail", true);
        sink.task_output("fail", OutputChannel::Stdout, b"failed\n");
        sink.end_task_group("fail", true);
        sink.emit(&error_event("boom"));

        assert_eq!(
            stdout.text(),
            "::group::api\n[14:32:15.123] api: \
             compiled\n::endgroup::\n\x1b[;31mfail\x1b[;0m\nfailed\n",
            "group markers stay unprefixed and error groups emit red header without ::endgroup::"
        );
        assert_eq!(
            stderr.text(),
            "::error::boom\n[14:32:15.123]  ERROR  boom\n",
            "only the human error line carries the clock"
        );
    }

    #[test]
    fn timestamps_mode_preserves_emission_times_grey_styling_and_progress_restamping() {
        let (sink, stdout, _) = configured_sink(
            ColorConfig::new(true),
            false,
            false,
            true,
            epoch_millis_clock,
        );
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
            b"10%\r100%\n",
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
            "[400] event\n[500] a: 10%\r[500] a: 100%\n[900] a: second\n",
            "events and buffered output keep their emission timestamps across \\r rewrites"
        );

        let (colored, colored_stdout, _) = timestamped_sink(ColorConfig::new(false), false);
        colored.emit(&info_event("hello"));
        assert_eq!(
            colored_stdout.text(),
            "\x1b[2m[14:32:15.123]\x1b[0m hello\n",
            "the clock is rendered grey before the message when color is enabled"
        );
    }
}
