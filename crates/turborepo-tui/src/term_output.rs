use std::{
    borrow::Cow,
    io::{BufWriter, Seek, SeekFrom, Write},
};

use turborepo_ghostty as ghostty;
use turborepo_log::CacheOutcome;
use turborepo_ui::has_bare_lf;

use super::{
    Error,
    event::{Direction, OutputLogs, TaskResult},
};

/// Per-task raw output is kept in memory up to this size, then rolls over to
/// an anonymous temporary file. The terminal parser already bounds visible
/// scrollback; this bounds the retained raw stream independently so a verbose
/// task cannot grow memory without limit.
const OUTPUT_SPOOL_THRESHOLD: usize = 1024 * 1024;

/// Spool writes are coalesced up to this size. Once the spool has rolled over
/// to its temp file, every unbuffered chunk would otherwise be one `write(2)`.
const OUTPUT_SPOOL_WRITE_BUFFER: usize = 32 * 1024;

fn new_spool() -> BufWriter<tempfile::SpooledTempFile> {
    BufWriter::with_capacity(
        OUTPUT_SPOOL_WRITE_BUFFER,
        tempfile::spooled_tempfile(OUTPUT_SPOOL_THRESHOLD),
    )
}

pub struct TerminalOutput<W> {
    /// The complete raw (newline-normalized) byte stream, spooled through a
    /// bounded in-memory buffer that rolls over to disk.
    output: BufWriter<tempfile::SpooledTempFile>,
    /// Total bytes written to `output` (its write position is disturbed by
    /// replay reads, so length is tracked explicitly).
    output_len: usize,
    pub parser: ghostty::Parser,
    pub stdin: Option<W>,
    pub status: Option<String>,
    pub output_logs: Option<OutputLogs>,
    pub task_result: Option<TaskResult>,
    pub cache_result: Option<CacheOutcome>,
    pub scrollback_len: u64,
    /// Pending selection start position (row, col) - set on mouse down, used on
    /// first drag
    selection_start: Option<(u16, u16)>,
}

#[derive(Debug, Clone, Copy)]
enum LogBehavior {
    Full,
    Status,
    Nothing,
}

impl<W> TerminalOutput<W> {
    pub fn new(rows: u16, cols: u16, stdin: Option<W>, scrollback_len: u64) -> Result<Self, Error> {
        Ok(Self {
            output: new_spool(),
            output_len: 0,
            parser: ghostty::Parser::try_new(rows, cols, scrollback_len as usize)?,
            stdin,
            status: None,
            output_logs: None,
            task_result: None,
            cache_result: None,
            scrollback_len,
            selection_start: None,
        })
    }

    /// Total number of raw output bytes produced so far.
    pub fn output_len(&self) -> usize {
        self.output_len
    }

    /// Reads the raw (newline-normalized) output bytes from `offset` to the
    /// end. Used to backfill streamed logs when the user switches from the
    /// TUI to streaming mid-run. Reads come from the in-memory buffer or the
    /// backing temp file, so replay never requires retaining the whole
    /// stream in memory.
    pub fn read_output_from(&mut self, offset: usize) -> Vec<u8> {
        let mut buf = Vec::with_capacity(self.output_len.saturating_sub(offset));
        let result = self.output.flush().and_then(|_| {
            let spool = self.output.get_mut();
            spool.seek(SeekFrom::Start(offset as u64)).and_then(|_| {
                let result = std::io::Read::read_to_end(spool, &mut buf);
                let _ = spool.seek(SeekFrom::Start(self.output_len as u64));
                result
            })
        });
        if let Err(err) = result {
            tracing::debug!("failed to read spooled task output: {err}");
        }
        buf
    }

    pub fn title(&self, task_name: &str) -> String {
        match self.status.as_deref() {
            Some(status) => format!(" {task_name} > {status} "),
            None => format!(" {task_name} > "),
        }
    }

    pub fn size(&self) -> (u16, u16) {
        self.parser.size().unwrap_or((0, 0))
    }

    pub fn process(&mut self, bytes: &[u8]) {
        let normalized = normalize_newlines(bytes);
        self.parser.process(&normalized);
        if let Err(err) = self.output.write_all(&normalized) {
            tracing::debug!("failed to spool task output: {err}");
        }
        self.output_len += normalized.len();
    }

    pub fn resize(&mut self, rows: u16, cols: u16) {
        if self.size() != (rows, cols) {
            let _ = self.parser.resize(rows, cols);
        }
    }

    pub fn scroll(&mut self, direction: Direction) -> Result<(), Error> {
        self.scroll_by(direction, 1)
    }

    pub fn scroll_by(&mut self, direction: Direction, magnitude: usize) -> Result<(), Error> {
        let up = matches!(direction, Direction::Up);
        self.parser.scroll_by(up, magnitude)?;
        Ok(())
    }

    pub fn scroll_to_top(&mut self) -> Result<(), Error> {
        self.parser.scroll_to_top()?;
        Ok(())
    }

    pub fn scroll_to_bottom(&mut self) -> Result<(), Error> {
        self.parser.scroll_to_bottom()?;
        Ok(())
    }

    fn persist_behavior(&self) -> LogBehavior {
        match self.output_logs.unwrap_or(OutputLogs::Full) {
            OutputLogs::Full => LogBehavior::Full,
            OutputLogs::None => LogBehavior::Nothing,
            OutputLogs::HashOnly => LogBehavior::Status,
            OutputLogs::NewOnly => {
                if matches!(self.cache_result, Some(super::event::CacheOutcome::Miss),) {
                    LogBehavior::Full
                } else {
                    LogBehavior::Status
                }
            }
            OutputLogs::ErrorsOnly => {
                if matches!(self.task_result, Some(TaskResult::Failure)) {
                    LogBehavior::Full
                } else {
                    LogBehavior::Nothing
                }
            }
        }
    }

    #[tracing::instrument(skip(self))]
    pub fn persist_screen(&self, task_name: &str) -> std::io::Result<()> {
        let mut stdout = turborepo_stdio::stdout().lock();
        let title = self.title(task_name);
        match self.persist_behavior() {
            LogBehavior::Full => {
                let screen = self
                    .parser
                    .format_screen_vt()
                    .map_err(std::io::Error::other)?;
                stdout.write_all("┌─".as_bytes())?;
                stdout.write_all(title.as_bytes())?;
                stdout.write_all(b"\r\n")?;
                stdout.write_all(&screen)?;
                if !screen.ends_with(b"\n") && !screen.ends_with(b"\r\n") {
                    stdout.write_all(b"\r\n")?;
                }
                stdout.write_all("└─ ".as_bytes())?;
                stdout.write_all(task_name.as_bytes())?;
                stdout.write_all(" ──\r\n".as_bytes())?;
            }
            LogBehavior::Status => {
                stdout.write_all(title.as_bytes())?;
                stdout.write_all(b"\r\n")?;
            }
            LogBehavior::Nothing => (),
        }
        Ok(())
    }

    pub fn has_selection(&self) -> bool {
        self.parser.has_selection()
    }

    /// Whether a mouse-driven selection is in progress (the button is still
    /// held down).
    pub fn is_selecting(&self) -> bool {
        self.selection_start.is_some()
    }

    /// Clears the selection highlight and any pending selection anchor.
    pub fn clear_selection(&mut self) -> Result<(), Error> {
        self.parser.clear_selection()?;
        self.selection_start = None;
        Ok(())
    }

    pub fn handle_mouse(&mut self, event: crossterm::event::MouseEvent) -> Result<(), Error> {
        self.handle_mouse_with_scroll(event, None)
    }

    pub fn handle_mouse_with_scroll(
        &mut self,
        event: crossterm::event::MouseEvent,
        selection_scroll: Option<Direction>,
    ) -> Result<(), Error> {
        match event.kind {
            crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left) => {
                // terminals never deliver shifted mouse events (shift
                // bypasses mouse capture for native selection), but honor
                // them when they do arrive.
                let selection_start = (!event
                    .modifiers
                    .contains(crossterm::event::KeyModifiers::SHIFT))
                .then_some((event.row, event.column));
                if let Some((row, column)) = selection_start {
                    self.parser.begin_selection(row, column)?;
                } else {
                    self.parser.clear_selection()?;
                }
                self.selection_start = selection_start;
            }
            crossterm::event::MouseEventKind::Drag(crossterm::event::MouseButton::Left) => {
                if self.selection_start.is_some() {
                    if let Some(direction) = selection_scroll {
                        self.scroll(direction)?;
                    }
                    self.parser.update_selection_end(event.row, event.column)?;
                }
            }
            crossterm::event::MouseEventKind::ScrollDown => (),
            crossterm::event::MouseEventKind::ScrollUp => (),
            crossterm::event::MouseEventKind::Moved => {
                self.cancel_selection_drag();
            }
            crossterm::event::MouseEventKind::Down(_) => (),
            crossterm::event::MouseEventKind::Drag(_) => (),
            crossterm::event::MouseEventKind::ScrollLeft
            | crossterm::event::MouseEventKind::ScrollRight => (),
            crossterm::event::MouseEventKind::Up(_) => {
                self.cancel_selection_drag();
            }
        }
        Ok(())
    }

    pub fn continue_selection_drag(
        &mut self,
        direction: Direction,
        row: u16,
        column: u16,
    ) -> Result<(), Error> {
        if self.selection_start.is_none() {
            return Ok(());
        }
        self.scroll(direction)?;
        self.parser.update_selection_end(row, column)?;
        Ok(())
    }

    pub fn cancel_selection_drag(&mut self) {
        self.selection_start = None;
        self.parser.cancel_incomplete_selection();
    }

    #[cfg(test)]
    pub(crate) fn has_pending_selection_anchor(&self) -> bool {
        self.selection_start.is_some()
    }

    pub fn copy_selection(&mut self) -> Option<String> {
        self.parser.selected_text().ok().flatten()
    }

    pub fn clear_logs(&mut self) {
        self.output = new_spool();
        self.output_len = 0;
        self.parser.reset();
    }
}

/// Ensures every `\n` (LF) is preceded by `\r` (CR).
///
/// Child processes running in a PTY may disable the kernel's ONLCR flag
/// (e.g. Node.js calling `setRawMode(true)`), which means their output
/// contains bare `\n` without `\r`. Without `\r`, subsequent lines start at
/// whatever column the cursor was at, producing garbled overlapping text.
///
/// Output that already has no bare `\n` (task output is normalized before it
/// reaches the TUI) is returned as-is, without a copy.
fn normalize_newlines(bytes: &[u8]) -> Cow<'_, [u8]> {
    if !has_bare_lf(bytes) {
        return Cow::Borrowed(bytes);
    }

    let mut result = Vec::with_capacity(bytes.len() + bytes.len() / 10);
    for (i, &byte) in bytes.iter().enumerate() {
        if byte == b'\n' && (i == 0 || bytes[i - 1] != b'\r') {
            result.push(b'\r');
        }
        result.push(byte);
    }
    Cow::Owned(result)
}

#[cfg(test)]
mod spool_tests {
    use super::*;

    /// Output far beyond the spool threshold must roll to disk and stay
    /// byte-complete on replay, including partial replays from a watermark.
    #[test]
    fn rolled_output_replays_completely() -> Result<(), Error> {
        let mut output = TerminalOutput::<std::io::Empty>::new(24, 80, None, 1000)?;

        let mut expected = Vec::new();
        for i in 0..32768u32 {
            expected.extend_from_slice(format!("line number {i} of the build log\r\n").as_bytes());
        }
        output.process(&expected);

        assert!(
            output.output.get_ref().is_rolled(),
            "output beyond the threshold must be spooled to disk"
        );
        assert_eq!(output.output_len(), expected.len());
        assert_eq!(output.read_output_from(0), expected);

        let watermark = 500_000;
        assert_eq!(output.read_output_from(watermark), expected[watermark..]);

        Ok(())
    }

    /// Output under the threshold stays in memory (no temp file).
    #[test]
    fn small_output_stays_in_memory() -> Result<(), Error> {
        let mut output = TerminalOutput::<std::io::Empty>::new(24, 80, None, 1000)?;
        output.process(b"hello\r\n");
        assert!(!output.output.get_ref().is_rolled());
        assert_eq!(output.read_output_from(0), b"hello\r\n");
        Ok(())
    }

    /// Writing more output after a replay must append, not clobber.
    #[test]
    fn replay_does_not_disturb_appends() -> Result<(), Error> {
        let mut output = TerminalOutput::<std::io::Empty>::new(24, 80, None, 1000)?;
        output.process(b"first\r\n");
        assert_eq!(output.read_output_from(0), b"first\r\n");
        output.process(b"second\r\n");
        assert_eq!(output.read_output_from(0), b"first\r\nsecond\r\n");
        assert_eq!(output.read_output_from(7), b"second\r\n");
        Ok(())
    }
}

#[cfg(test)]
mod newline_tests {
    use super::*;

    #[test]
    fn normalize_newlines_borrows_clean_input_and_normalizes_bare_lf() {
        let plain = normalize_newlines(b"hello");
        assert!(matches!(plain, Cow::Borrowed(_)));
        assert_eq!(&*plain, b"hello");

        let crlf = normalize_newlines(b"hello\r\nworld\r\n");
        assert!(matches!(crlf, Cow::Borrowed(_)));
        assert_eq!(&*crlf, b"hello\r\nworld\r\n");

        let bare = normalize_newlines(b"hello\nworld");
        assert!(matches!(bare, Cow::Owned(_)));
        assert_eq!(&*bare, b"hello\r\nworld");

        assert_eq!(&*normalize_newlines(b"\nhello"), b"\r\nhello");
        assert_eq!(
            &*normalize_newlines(b"a\r\nb\nc\r\nd\n"),
            b"a\r\nb\r\nc\r\nd\r\n"
        );
    }

    #[test]
    fn bare_lf_aligns_following_line_to_column_zero_even_when_byte_chunked() -> Result<(), Error> {
        let input = "hello\nworld\ncafé 中文 🚀\r\ndone".as_bytes();
        let mut whole = TerminalOutput::<()>::new(6, 20, None, 16)?;
        let mut by_byte = TerminalOutput::<()>::new(6, 20, None, 16)?;

        whole.process(input);
        for byte in input {
            by_byte.process(std::slice::from_ref(byte));
        }

        let whole_vt = whole.parser.format_screen_vt().expect("whole vt");
        let by_byte_vt = by_byte.parser.format_screen_vt().expect("by_byte vt");
        assert_eq!(by_byte_vt, whole_vt);

        let rendered = String::from_utf8(whole_vt).expect("utf8");
        let lines: Vec<&str> = rendered.lines().collect();
        assert_eq!(lines[0], "hello");
        assert_eq!(lines[1], "world");
        assert_eq!(lines[2], "café 中文 🚀");
        assert_eq!(lines[3], "done");
        Ok(())
    }
}

#[cfg(test)]
mod selection_tests {
    use super::*;

    #[test]
    fn mouse_drag_selection_can_be_copied() -> Result<(), Error> {
        use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

        let mut output: TerminalOutput<()> =
            TerminalOutput::new(10, 40, None, 100).expect("terminal output");
        output.process(b"hello world\r\n");

        output.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 0,
            row: 0,
            modifiers: crossterm::event::KeyModifiers::empty(),
        })?;
        output.handle_mouse(MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column: 4,
            row: 0,
            modifiers: crossterm::event::KeyModifiers::empty(),
        })?;

        assert!(output.has_selection());
        assert!(output.is_selecting());
        assert_eq!(output.copy_selection().as_deref(), Some("hello"));

        output.handle_mouse(MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column: 4,
            row: 0,
            modifiers: crossterm::event::KeyModifiers::empty(),
        })?;
        assert!(!output.is_selecting());
        assert!(output.has_selection());
        Ok(())
    }

    #[test]
    fn click_without_drag_has_no_selection() -> Result<(), Error> {
        use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

        let mut output: TerminalOutput<()> = TerminalOutput::new(10, 40, None, 100)?;
        output.process(b"hello world\r\n");
        output.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 0,
            row: 0,
            modifiers: crossterm::event::KeyModifiers::empty(),
        })?;

        assert!(!output.has_selection());
        assert_eq!(output.copy_selection(), None);
        output.handle_mouse(MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column: 0,
            row: 0,
            modifiers: crossterm::event::KeyModifiers::empty(),
        })?;
        assert_eq!(output.parser.selection_start(), None);
        Ok(())
    }

    #[test]
    fn mouse_down_pins_anchor_before_output_arrives() -> Result<(), Error> {
        use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

        let mut output: TerminalOutput<()> = TerminalOutput::new(2, 40, None, 100)?;
        output.process(b"anchor\r\nnext");
        output.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 0,
            row: 0,
            modifiers: crossterm::event::KeyModifiers::empty(),
        })?;
        output.process(b"\r\nnew");
        output.handle_mouse(MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column: 2,
            row: 1,
            modifiers: crossterm::event::KeyModifiers::empty(),
        })?;

        assert!(
            output
                .copy_selection()
                .is_some_and(|text| text.starts_with("anchor"))
        );
        Ok(())
    }

    #[test]
    fn selection_tick_without_anchor_does_not_scroll() -> Result<(), Error> {
        let mut output: TerminalOutput<()> = TerminalOutput::new(2, 40, None, 100)?;
        output.process(b"zero\r\none\r\ntwo\r\nthree");
        output.scroll_to_top()?;
        let before = output
            .parser
            .terminal
            .scrollbar()
            .expect("scrollbar")
            .offset;

        output.continue_selection_drag(Direction::Down, 1, 0)?;

        assert_eq!(
            output
                .parser
                .terminal
                .scrollbar()
                .expect("scrollbar")
                .offset,
            before
        );
        Ok(())
    }

    #[test]
    fn shift_on_click_does_not_start_selection() -> Result<(), Error> {
        use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};

        let mut output: TerminalOutput<()> = TerminalOutput::new(10, 40, None, 100)?;
        output.process(b"hello world\r\n");

        output.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 0,
            row: 0,
            modifiers: KeyModifiers::SHIFT,
        })?;
        assert!(!output.is_selecting());

        output.handle_mouse(MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column: 4,
            row: 0,
            modifiers: KeyModifiers::empty(),
        })?;
        assert!(!output.has_selection());
        Ok(())
    }

    #[test]
    fn release_with_shift_keeps_selection() -> Result<(), Error> {
        use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};

        let mut output: TerminalOutput<()> = TerminalOutput::new(10, 40, None, 100)?;
        output.process(b"hello world\r\n");

        output.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 0,
            row: 0,
            modifiers: KeyModifiers::empty(),
        })?;
        output.handle_mouse(MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column: 4,
            row: 0,
            modifiers: KeyModifiers::empty(),
        })?;
        assert!(output.has_selection());

        output.handle_mouse(MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column: 4,
            row: 0,
            modifiers: KeyModifiers::SHIFT,
        })?;
        assert!(output.has_selection());
        assert!(!output.is_selecting());
        Ok(())
    }
}

#[cfg(test)]
mod frame_tests {
    use proptest::{
        prelude::*,
        test_runner::{Config as ProptestConfig, FileFailurePersistence, contextualize_config},
    };
    use ratatui::{
        buffer::Buffer,
        layout::{Position, Rect},
        style::{Color, Modifier},
        widgets::Widget,
    };

    use super::*;
    use crate::{app::LayoutSections, pane::TerminalPane};

    const DEFAULT_CASES: u32 = 48;
    const EXTENDED_CASES: u32 = 384;

    // Focused on newline normalization, spooling, and TerminalPane wrapping;
    // the broad parser/widget CSI and resize matrix lives in turborepo-ghostty.
    const STREAM_TOKENS: [&[u8]; 13] = [
        b"ok",
        b"task-output-0123456789",
        b"\n",
        b"\n\n",
        b"\r\n",
        b"\r",
        b"caf\xc3\xa9",
        b"\xe4\xb8\xad\xe6\x96\x87",
        b"\xf0\x9f\x9a\x80",
        b"e\xcc\x81",
        b"\x1b[31m",
        b"\x1b[1;4m",
        b"\x1b[0m",
    ];

    fn proptest_config(cases: u32) -> ProptestConfig {
        contextualize_config(ProptestConfig {
            cases,
            source_file: Some(file!()),
            failure_persistence: Some(Box::new(FileFailurePersistence::WithSource(
                "proptest-regressions",
            ))),
            ..ProptestConfig::default()
        })
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct RenderedCell {
        symbol: String,
        fg: Color,
        bg: Color,
        modifier: Modifier,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct TermOutputSnapshot {
        size: (u16, u16),
        top_frame: Vec<Vec<RenderedCell>>,
        bottom_frame: Vec<Vec<RenderedCell>>,
        vt_screen: Vec<u8>,
        scrollback_rows: usize,
    }

    fn render_pane_frame(output: &mut TerminalOutput<()>) -> Vec<Vec<RenderedCell>> {
        let (rows, cols) = output.size();
        // Reserve 1 top row and 1 bottom row for TerminalPane's Block title/footer
        // so inner dimensions match the parser's (rows, cols).
        let area = Rect::new(0, 0, cols, rows.saturating_add(2));
        let mut buf = Buffer::empty(area);
        let mut pane =
            TerminalPane::new(output, "app#build", &LayoutSections::TaskList, false, false);
        pane.render(area, &mut buf);

        (0..area.height)
            .map(|row| {
                (0..area.width)
                    .map(|col| {
                        let cell = &buf[Position::new(col, row)];
                        RenderedCell {
                            symbol: cell.symbol().to_string(),
                            fg: cell.fg,
                            bg: cell.bg,
                            modifier: cell.modifier,
                        }
                    })
                    .collect()
            })
            .collect()
    }

    fn capture_snapshot(output: &mut TerminalOutput<()>) -> TermOutputSnapshot {
        let size = output.size();
        let vt_screen = output.parser.format_screen_vt().expect("format vt");
        let scrollback_rows = output
            .parser
            .terminal
            .scrollback_rows()
            .expect("scrollback rows");

        output.scroll_to_top().expect("scroll to top");
        let top_frame = render_pane_frame(output);

        output.scroll_to_bottom().expect("scroll to bottom");
        let bottom_frame = render_pane_frame(output);

        TermOutputSnapshot {
            size,
            top_frame,
            bottom_frame,
            vt_screen,
            scrollback_rows,
        }
    }

    fn split_bytes<'a>(bytes: &'a [u8], chunk_sizes: &[usize]) -> Vec<&'a [u8]> {
        let mut chunks = Vec::with_capacity(chunk_sizes.len() + 1);
        let mut pos = 0;
        for &size in chunk_sizes {
            if pos >= bytes.len() {
                if size == 0 {
                    chunks.push(&bytes[pos..pos]);
                }
                break;
            }
            let end = (pos + size).min(bytes.len());
            chunks.push(&bytes[pos..end]);
            pos = end;
        }
        if pos < bytes.len() {
            chunks.push(&bytes[pos..]);
        }
        chunks
    }

    fn chunks_split_crlf(chunks: &[&[u8]]) -> bool {
        let mut prev_ended_cr = false;
        for chunk in chunks {
            if chunk.is_empty() {
                continue;
            }
            if prev_ended_cr && chunk[0] == b'\n' {
                return true;
            }
            prev_ended_cr = *chunk.last().unwrap() == b'\r';
        }
        false
    }

    fn stream_bytes_strategy(max_tokens: usize) -> impl Strategy<Value = Vec<u8>> {
        prop::collection::vec(0..STREAM_TOKENS.len(), 0..=max_tokens).prop_map(|indices| {
            let mut bytes = Vec::new();
            for idx in indices {
                bytes.extend_from_slice(STREAM_TOKENS[idx]);
            }
            bytes
        })
    }

    fn chunk_sizes_strategy(max_chunks: usize) -> impl Strategy<Value = Vec<usize>> {
        prop::collection::vec(
            prop_oneof![
                2 => Just(0usize),
                5 => Just(1usize),
                4 => 2usize..=4,
                3 => 5usize..=16,
            ],
            1..=max_chunks,
        )
    }

    fn assert_spool_invariants(output: &mut TerminalOutput<()>) -> Result<(), TestCaseError> {
        let spooled = output.read_output_from(0);
        prop_assert_eq!(output.output_len(), spooled.len());
        prop_assert!(!has_bare_lf(&spooled));
        let mid = spooled.len() / 2;
        prop_assert_eq!(output.read_output_from(mid), &spooled[mid..]);
        Ok(())
    }

    fn run_term_output_contract(
        initial_size: (u16, u16),
        next_size: (u16, u16),
        scrollback_len: u64,
        bytes: &[u8],
        chunk_sizes: &[usize],
        clear_after_resize: bool,
    ) -> Result<(), TestCaseError> {
        let mut whole =
            TerminalOutput::<()>::new(initial_size.0, initial_size.1, None, scrollback_len)
                .expect("whole");
        let mut chunked =
            TerminalOutput::<()>::new(initial_size.0, initial_size.1, None, scrollback_len)
                .expect("chunked");

        let chunks = split_bytes(bytes, chunk_sizes);
        whole.process(bytes);
        for chunk in &chunks {
            chunked.process(chunk);
        }

        prop_assert_eq!(capture_snapshot(&mut chunked), capture_snapshot(&mut whole));
        assert_spool_invariants(&mut whole)?;
        assert_spool_invariants(&mut chunked)?;
        if !chunks_split_crlf(&chunks) {
            prop_assert_eq!(chunked.read_output_from(0), whole.read_output_from(0));
        }

        whole.resize(next_size.0, next_size.1);
        chunked.resize(next_size.0, next_size.1);
        let resized_whole = capture_snapshot(&mut whole);
        let resized_chunked = capture_snapshot(&mut chunked);
        prop_assert_eq!(resized_whole.size, next_size);
        prop_assert_eq!(resized_chunked, resized_whole);

        if clear_after_resize {
            whole.clear_logs();
            chunked.clear_logs();
            prop_assert_eq!(whole.output_len(), 0);
            prop_assert_eq!(chunked.output_len(), 0);
            prop_assert!(whole.read_output_from(0).is_empty());
            prop_assert!(chunked.read_output_from(0).is_empty());
            prop_assert_eq!(capture_snapshot(&mut chunked), capture_snapshot(&mut whole));
            prop_assert_eq!(
                whole.parser.terminal.scrollback_rows().expect("scrollback"),
                0
            );
        }

        Ok(())
    }

    #[test]
    fn whole_vs_chunked_normalization_spool_and_pane_match() {
        proptest!(
            proptest_config(DEFAULT_CASES),
            |(initial_size in (1u16..=12, 4u16..=40),
              next_size in (1u16..=12, 4u16..=40),
              scrollback in prop_oneof![Just(0u64), 1u64..=24],
              bytes in stream_bytes_strategy(24),
              chunk_sizes in chunk_sizes_strategy(36),
              clear_after_resize in any::<bool>())| {
                run_term_output_contract(
                    initial_size,
                    next_size,
                    scrollback,
                    &bytes,
                    &chunk_sizes,
                    clear_after_resize,
                )?;
            }
        );
    }

    #[test]
    #[ignore = "extended generated exploration; run with --ignored"]
    fn whole_vs_chunked_normalization_spool_and_pane_match_extended() {
        proptest!(
            proptest_config(EXTENDED_CASES),
            |(initial_size in (1u16..=16, 4u16..=48),
              next_size in (1u16..=16, 4u16..=48),
              scrollback in prop_oneof![Just(0u64), 1u64..=64],
              bytes in stream_bytes_strategy(48),
              chunk_sizes in chunk_sizes_strategy(72),
              clear_after_resize in any::<bool>())| {
                run_term_output_contract(
                    initial_size,
                    next_size,
                    scrollback,
                    &bytes,
                    &chunk_sizes,
                    clear_after_resize,
                )?;
            }
        );
    }
}
