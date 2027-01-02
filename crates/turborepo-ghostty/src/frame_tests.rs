use libghostty_vt::fmt::{Format, Formatter};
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

use crate::{CursorStyle, Parser, TerminalWidget};

const DEFAULT_CHUNK_CASES: u32 = 64;
const EXTENDED_CHUNK_CASES: u32 = 512;
const DEFAULT_RESIZE_CASES: u32 = 48;
const EXTENDED_RESIZE_CASES: u32 = 384;

const STREAM_TOKENS: [&[u8]; 27] = [
    b"ok",
    b"build-step-1234567890",
    b"alpha beta gamma delta",
    b" ",
    b"\r\n",
    b"\r\n\r\n",
    b"\r",
    b"\x1b[K",
    b"\x1b[2K",
    b"\x1b[H",
    b"\x1b[2J",
    b"caf\xc3\xa9",
    b"na\xc3\xafve \xc3\xbcber",
    b"\xe4\xb8\xad\xe6\x96\x87",
    b"\xe6\x97\xa5\xe6\x9c\xac\xe8\xaa\x9e",
    b"\xf0\x9f\x9a\x80",
    b"\xf0\x9f\x94\xa5",
    b"e\xcc\x81",
    b"\xe2\x94\x8c\xe2\x94\x80\xe2\x94\x90",
    b"\x1b[31m",
    b"\x1b[42m",
    b"\x1b[38;5;208m",
    b"\x1b[38;2;12;34;56m",
    b"\x1b[1;3;4m",
    b"\x1b[0m",
    b"\x1b[?25l",
    b"\x1b[?25h",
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
struct FrameSnapshot {
    rows: Vec<Vec<RenderedCell>>,
    cursor_position: Option<Position>,
    cursor_style: CursorStyle,
    cursor_blinking: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TerminalStateSnapshot {
    size: (u16, u16),
    current_frame: FrameSnapshot,
    top_frame: FrameSnapshot,
    bottom_frame: FrameSnapshot,
    plain_text: String,
    vt_screen: Vec<u8>,
    scrollback_rows: usize,
    total_rows: usize,
    scrollbar: (u64, u64, u64),
}

fn render_frame(parser: &mut Parser, area: Rect, focused: bool) -> FrameSnapshot {
    let mut buf = Buffer::empty(area);
    let mut widget =
        TerminalWidget::new(&mut parser.terminal, &mut parser.render_state).focused(focused);
    widget.render(area, &mut buf);
    let cursor = widget.cursor().clone();

    let rows = (0..area.height)
        .map(|row| {
            (0..area.width)
                .map(|col| {
                    let cell = &buf[Position::new(area.x + col, area.y + row)];
                    RenderedCell {
                        symbol: cell.symbol().to_string(),
                        fg: cell.fg,
                        bg: cell.bg,
                        modifier: cell.modifier,
                    }
                })
                .collect()
        })
        .collect();

    FrameSnapshot {
        rows,
        cursor_position: cursor.position,
        cursor_style: cursor.style,
        cursor_blinking: cursor.blinking,
    }
}

fn format_plain(parser: &Parser) -> String {
    let mut formatter = Formatter::new(&parser.terminal).expect("formatter");
    formatter
        .set_format(Format::Plain)
        .expect("plain format")
        .set_trim(true)
        .expect("trim");
    let bytes = formatter.format_alloc(None).expect("format plain");
    String::from_utf8(bytes.to_vec()).expect("valid utf8")
}

fn capture_state(parser: &mut Parser) -> TerminalStateSnapshot {
    let size = parser.size().expect("size");
    let area = Rect::new(0, 0, size.1, size.0);
    let scrollbar = parser.terminal.scrollbar().expect("scrollbar");
    let saved_offset = scrollbar.offset;

    let current_frame = render_frame(parser, area, true);
    let plain_text = format_plain(parser);
    let vt_screen = parser.format_screen_vt().expect("format vt");
    let scrollback_rows = parser.terminal.scrollback_rows().expect("scrollback rows");
    let total_rows = parser.terminal.total_rows().expect("total rows");

    parser.scroll_to_top().expect("scroll to top");
    let top_frame = render_frame(parser, area, true);

    parser.scroll_to_bottom().expect("scroll to bottom");
    let bottom_frame = render_frame(parser, area, true);

    // Restore the viewport offset so repeated captures inside a sequence do not
    // alter subsequent scroll operations.
    let bottom_offset = parser
        .terminal
        .scrollbar()
        .expect("bottom scrollbar")
        .offset;
    let delta_up = usize::try_from(bottom_offset.saturating_sub(saved_offset)).unwrap_or(0);
    if delta_up > 0 {
        parser.scroll_by(true, delta_up).expect("restore viewport");
    }

    TerminalStateSnapshot {
        size,
        current_frame,
        top_frame,
        bottom_frame,
        plain_text,
        vt_screen,
        scrollback_rows,
        total_rows,
        scrollbar: (scrollbar.total, scrollbar.offset, scrollbar.len),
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
            1 => 17usize..=64,
        ],
        1..=max_chunks,
    )
}

fn scrollback_strategy() -> impl Strategy<Value = usize> {
    prop_oneof![
        3 => Just(0usize),
        4 => 1usize..=8,
        3 => 9usize..=64,
    ]
}

#[derive(Debug, Clone)]
enum TerminalStep {
    Output {
        bytes: Vec<u8>,
        chunk_sizes: Vec<usize>,
    },
    Resize {
        rows: u16,
        cols: u16,
    },
    ScrollUp(usize),
    ScrollDown(usize),
    ScrollTop,
    ScrollBottom,
}

fn terminal_step_strategy() -> impl Strategy<Value = TerminalStep> {
    prop_oneof![
        6 => (stream_bytes_strategy(16), chunk_sizes_strategy(24))
            .prop_map(|(bytes, chunk_sizes)| TerminalStep::Output { bytes, chunk_sizes }),
        4 => (1u16..=16, 1u16..=48).prop_map(|(rows, cols)| TerminalStep::Resize { rows, cols }),
        2 => (1usize..=12).prop_map(TerminalStep::ScrollUp),
        2 => (1usize..=12).prop_map(TerminalStep::ScrollDown),
        1 => Just(TerminalStep::ScrollTop),
        1 => Just(TerminalStep::ScrollBottom),
    ]
}

fn run_whole_vs_chunked_property(
    rows: u16,
    cols: u16,
    scrollback_len: usize,
    bytes: &[u8],
    chunk_sizes: &[usize],
) -> Result<(), TestCaseError> {
    let mut whole = Parser::try_new(rows, cols, scrollback_len).expect("whole parser");
    let mut chunked = Parser::try_new(rows, cols, scrollback_len).expect("chunked parser");

    whole.process(bytes);
    for chunk in split_bytes(bytes, chunk_sizes) {
        chunked.process(chunk);
    }

    let whole_state = capture_state(&mut whole);
    let chunked_state = capture_state(&mut chunked);
    prop_assert_eq!(&chunked_state, &whole_state);

    if scrollback_len == 0 {
        prop_assert_eq!(whole_state.scrollback_rows, 0);
        prop_assert_eq!(whole_state.top_frame, whole_state.bottom_frame);
    }

    Ok(())
}

fn assert_clipped_widget_render_preserves_border(
    parser: &mut Parser,
    area_w: u16,
    area_h: u16,
) -> Result<(), TestCaseError> {
    let outer = Rect::new(0, 0, area_w + 2, area_h + 2);
    let inner = Rect::new(1, 1, area_w, area_h);
    let mut buf = Buffer::empty(outer);
    for y in 0..outer.height {
        for x in 0..outer.width {
            buf[Position::new(x, y)].set_symbol("#");
        }
    }

    let mut widget =
        TerminalWidget::new(&mut parser.terminal, &mut parser.render_state).focused(true);
    widget.render(inner, &mut buf);

    if let Some(pos) = widget.cursor().position {
        prop_assert!(pos.x < inner.width && pos.y < inner.height);
    }

    for y in 0..outer.height {
        for x in 0..outer.width {
            let inside = x >= inner.x && x < inner.right() && y >= inner.y && y < inner.bottom();
            if !inside {
                prop_assert_eq!(buf[Position::new(x, y)].symbol(), "#");
            }
        }
    }
    Ok(())
}

fn run_resize_and_scroll_sequence(
    init_rows: u16,
    init_cols: u16,
    scrollback_len: usize,
    steps: &[TerminalStep],
    clip_w: u16,
    clip_h: u16,
) -> Result<(), TestCaseError> {
    let mut whole = Parser::try_new(init_rows, init_cols, scrollback_len).expect("whole parser");
    let mut chunked =
        Parser::try_new(init_rows, init_cols, scrollback_len).expect("chunked parser");
    let mut expected_size = (init_rows, init_cols);

    for step in steps {
        match step {
            TerminalStep::Output { bytes, chunk_sizes } => {
                whole.process(bytes);
                for chunk in split_bytes(bytes, chunk_sizes) {
                    chunked.process(chunk);
                }
            }
            TerminalStep::Resize { rows, cols } => {
                whole.resize(*rows, *cols).expect("whole resize");
                chunked.resize(*rows, *cols).expect("chunked resize");
                expected_size = (*rows, *cols);

                let whole_state = capture_state(&mut whole);
                let chunked_state = capture_state(&mut chunked);
                prop_assert_eq!(whole_state.size, expected_size);
                prop_assert_eq!(chunked_state, whole_state);
            }
            TerminalStep::ScrollUp(n) => {
                whole.scroll_by(true, *n).expect("whole scroll up");
                chunked.scroll_by(true, *n).expect("chunked scroll up");
            }
            TerminalStep::ScrollDown(n) => {
                whole.scroll_by(false, *n).expect("whole scroll down");
                chunked.scroll_by(false, *n).expect("chunked scroll down");
            }
            TerminalStep::ScrollTop => {
                whole.scroll_to_top().expect("whole top");
                chunked.scroll_to_top().expect("chunked top");
            }
            TerminalStep::ScrollBottom => {
                whole.scroll_to_bottom().expect("whole bottom");
                chunked.scroll_to_bottom().expect("chunked bottom");
            }
        }
    }

    let whole_state = capture_state(&mut whole);
    let chunked_state = capture_state(&mut chunked);
    prop_assert_eq!(whole_state.size, expected_size);
    prop_assert_eq!(chunked_state, whole_state);

    assert_clipped_widget_render_preserves_border(&mut whole, clip_w, clip_h)?;
    assert_clipped_widget_render_preserves_border(&mut chunked, clip_w, clip_h)?;

    Ok(())
}

#[test]
fn whole_vs_chunked_output_matches_screen_and_scrollback() {
    proptest!(
        proptest_config(DEFAULT_CHUNK_CASES),
        |(rows in 1u16..=16,
          cols in 1u16..=48,
          scrollback in scrollback_strategy(),
          bytes in stream_bytes_strategy(32),
          chunk_sizes in chunk_sizes_strategy(48))| {
            run_whole_vs_chunked_property(rows, cols, scrollback, &bytes, &chunk_sizes)?;
        }
    );
}

#[test]
#[ignore = "extended generated exploration; run with --ignored"]
fn whole_vs_chunked_output_matches_screen_and_scrollback_extended() {
    proptest!(
        proptest_config(EXTENDED_CHUNK_CASES),
        |(rows in 1u16..=20,
          cols in 1u16..=60,
          scrollback in scrollback_strategy(),
          bytes in stream_bytes_strategy(64),
          chunk_sizes in chunk_sizes_strategy(96))| {
            run_whole_vs_chunked_property(rows, cols, scrollback, &bytes, &chunk_sizes)?;
        }
    );
}

#[test]
fn chunked_output_with_resizes_and_scrolls_matches_whole() {
    proptest!(
        proptest_config(DEFAULT_RESIZE_CASES),
        |(init_rows in 1u16..=16,
          init_cols in 1u16..=48,
          scrollback in scrollback_strategy(),
          steps in prop::collection::vec(terminal_step_strategy(), 1..=16),
          clip_w in 1u16..=60,
          clip_h in 1u16..=20)| {
            run_resize_and_scroll_sequence(init_rows, init_cols, scrollback, &steps, clip_w, clip_h)?;
        }
    );
}

#[test]
#[ignore = "extended generated exploration; run with --ignored"]
fn chunked_output_with_resizes_and_scrolls_matches_whole_extended() {
    proptest!(
        proptest_config(EXTENDED_RESIZE_CASES),
        |(init_rows in 1u16..=20,
          init_cols in 1u16..=60,
          scrollback in scrollback_strategy(),
          steps in prop::collection::vec(terminal_step_strategy(), 1..=32),
          clip_w in 1u16..=64,
          clip_h in 1u16..=24)| {
            run_resize_and_scroll_sequence(init_rows, init_cols, scrollback, &steps, clip_w, clip_h)?;
        }
    );
}
