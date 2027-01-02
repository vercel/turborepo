use libghostty_vt::{
    RenderState, Terminal,
    error::Error as GhosttyInnerError,
    fmt::{Format, Formatter},
    grid_ref::TrackedGridRef,
    point::{Coordinate, Point},
    terminal::ScrollViewport,
};

use crate::{Error, Result};

const DEFAULT_CELL_WIDTH_PX: u32 = 8;
const DEFAULT_CELL_HEIGHT_PX: u32 = 16;

/// Virtual terminal parser backed by Ghostty's libghostty-vt.
pub struct Parser {
    pub terminal: Terminal<'static>,
    pub render_state: RenderState<'static>,
    selection_start: Option<(u16, u16)>,
    /// Last viewport selection endpoints, retained for introspection.
    selection_range: Option<(u16, u16, u16, u16)>,
    selection_start_ref: Option<TrackedGridRef<'static>>,
    selection_end_ref: Option<TrackedGridRef<'static>>,
    max_scrollback: usize,
}

impl Parser {
    pub fn try_new(rows: u16, cols: u16, scrollback_len: usize) -> Result<Self> {
        let mut terminal = Terminal::new(cols, rows)?;
        if scrollback_len == 0 {
            // A zero byte cap disables history; a zero line cap still retains
            // history at page granularity, so it is not equivalent.
            terminal.set_scrollback_max_bytes(Some(0))?;
        } else {
            // Preserve the caller's line limit without replacing Ghostty's
            // default byte cap or interpreting the line count as bytes.
            terminal.set_scrollback_max_lines(Some(scrollback_len))?;
        }
        let render_state = RenderState::new()?;

        Ok(Self {
            terminal,
            render_state,
            selection_start: None,
            selection_range: None,
            selection_start_ref: None,
            selection_end_ref: None,
            max_scrollback: scrollback_len,
        })
    }

    pub fn process(&mut self, bytes: &[u8]) {
        self.terminal.vt_write(bytes);
    }

    pub fn size(&self) -> Result<(u16, u16)> {
        Ok((self.terminal.rows()?, self.terminal.cols()?))
    }

    pub fn resize(&mut self, rows: u16, cols: u16) -> Result<()> {
        let current = self.size()?;
        if current != (rows, cols) {
            self.terminal
                .resize(cols, rows, DEFAULT_CELL_WIDTH_PX, DEFAULT_CELL_HEIGHT_PX)?;
        }
        Ok(())
    }

    pub fn scroll_by(&mut self, up: bool, magnitude: usize) -> Result<()> {
        let delta = if up {
            -(isize::try_from(magnitude)
                .map_err(|_| Error::Ghostty(GhosttyInnerError::InvalidValue))?)
        } else {
            isize::try_from(magnitude)
                .map_err(|_| Error::Ghostty(GhosttyInnerError::InvalidValue))?
        };
        self.terminal
            .scroll_viewport(ScrollViewport::Delta(delta))?;
        Ok(())
    }

    pub fn scroll_to_top(&mut self) -> Result<()> {
        self.terminal.scroll_viewport(ScrollViewport::Top)?;
        Ok(())
    }

    pub fn scroll_to_bottom(&mut self) -> Result<()> {
        self.terminal.scroll_viewport(ScrollViewport::Bottom)?;
        Ok(())
    }

    pub fn format_screen_vt(&self) -> Result<Vec<u8>> {
        let mut formatter = Formatter::new(&self.terminal)?;
        formatter
            .set_format(Format::Vt)?
            .set_trim(true)?
            .set_extras(libghostty_vt::fmt::Extras::NONE)?;
        let bytes = formatter.format_alloc(None)?;
        Ok(bytes.to_vec())
    }

    pub fn clear_selection(&mut self) -> Result<()> {
        self.selection_start = None;
        self.selection_range = None;
        self.selection_start_ref = None;
        self.selection_end_ref = None;
        self.terminal.set_selection(None)?;
        Ok(())
    }

    pub fn begin_selection(&mut self, row: u16, col: u16) -> Result<()> {
        self.clear_selection()?;
        self.selection_start = Some((row, col));
        self.selection_start_ref = Some(self.terminal.track_grid_ref(viewport_point(row, col))?);
        Ok(())
    }

    pub fn cancel_incomplete_selection(&mut self) {
        if self.selection_range.is_none() {
            self.selection_start = None;
            self.selection_start_ref = None;
            self.selection_end_ref = None;
        }
    }

    pub fn update_selection(
        &mut self,
        start_row: u16,
        start_col: u16,
        end_row: u16,
        end_col: u16,
    ) -> Result<()> {
        if self.selection_start_ref.is_none() {
            self.begin_selection(start_row, start_col)?;
        }
        self.update_selection_end(end_row, end_col)
    }

    pub fn update_selection_end(&mut self, end_row: u16, end_col: u16) -> Result<()> {
        let Some((start_row, start_col)) = self.selection_start else {
            return Ok(());
        };
        self.selection_range = Some((start_row, start_col, end_row, end_col));
        self.selection_end_ref = Some(
            self.terminal
                .track_grid_ref(viewport_point(end_row, end_col))?,
        );
        self.refresh_selection()
    }

    fn refresh_selection(&mut self) -> Result<()> {
        let (Some(start), Some(end)) = (&self.selection_start_ref, &self.selection_end_ref) else {
            self.terminal.set_selection(None)?;
            return Ok(());
        };
        let snapshots = (
            start.snapshot(&self.terminal)?,
            end.snapshot(&self.terminal)?,
        );
        let (Some(start), Some(end)) = snapshots else {
            self.selection_start = None;
            self.selection_range = None;
            self.selection_start_ref = None;
            self.selection_end_ref = None;
            self.terminal.set_selection(None)?;
            return Ok(());
        };
        let selection = self.terminal.select(start, end, false);
        self.terminal.set_selection(Some(selection))?;
        Ok(())
    }

    pub fn selected_text(&mut self) -> Result<Option<String>> {
        self.refresh_selection()?;
        let Some(selection) = self.terminal.selection()? else {
            return Ok(None);
        };
        let mut formatter = Formatter::new(&self.terminal)?;
        formatter.set_selection(Some(selection))?.set_unwrap(true)?;
        let bytes = formatter.format_alloc(None)?;
        Ok(Some(String::from_utf8_lossy(bytes.as_ref()).into_owned()))
    }

    pub fn has_selection(&self) -> bool {
        self.selection_range.is_some()
            && self
                .selection_start_ref
                .as_ref()
                .is_some_and(TrackedGridRef::has_value)
            && self
                .selection_end_ref
                .as_ref()
                .is_some_and(TrackedGridRef::has_value)
    }

    pub fn selection_range(&self) -> Option<(u16, u16, u16, u16)> {
        self.selection_range
    }

    /// Refresh the terminal selection from stored viewport coordinates.
    ///
    /// Call before rendering or copying so grid refs stay valid after output
    /// or scroll changes.
    pub fn prepare_render(&mut self) -> Result<()> {
        self.refresh_selection()
    }

    pub fn set_selection_start(&mut self, row: u16, col: u16) {
        self.selection_start = Some((row, col));
    }

    pub fn selection_start(&self) -> Option<(u16, u16)> {
        self.selection_start
    }

    pub fn clear_selection_start(&mut self) {
        self.selection_start = None;
    }

    pub fn reset(&mut self) {
        self.terminal.reset();
        self.selection_start = None;
        self.selection_range = None;
        self.selection_start_ref = None;
        self.selection_end_ref = None;
    }

    pub fn max_scrollback(&self) -> usize {
        self.max_scrollback
    }
}

fn viewport_point(row: u16, col: u16) -> Point {
    Point::Viewport(Coordinate {
        x: col,
        y: u32::from(row),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn persisted_screen_does_not_reprogram_the_users_palette() {
        let mut parser = Parser::try_new(20, 80, 1000).expect("parser");
        parser.process("build: \x1b[32mok\x1b[0m\r\n中文 café\r\n".as_bytes());
        let screen = parser.format_screen_vt().expect("format screen");
        let text = std::str::from_utf8(&screen).expect("UTF-8");
        assert!(!text.contains("\x1b]4;"));
        assert!(text.contains("中文 café"));
    }

    #[test]
    fn zero_scrollback_disables_history() {
        let mut parser = Parser::try_new(2, 20, 0).expect("parser");
        assert_eq!(parser.size().expect("size"), (2, 20));
        assert_eq!(parser.max_scrollback(), 0);
        assert_eq!(
            parser.terminal.scrollback_max_bytes().expect("byte cap"),
            Some(0)
        );

        parser.process(b"discarded\r\nvisible\r\nlast");
        parser.scroll_to_top().expect("scroll to top");
        let formatted = parser.format_screen_vt().expect("format screen");
        let output = String::from_utf8_lossy(&formatted);
        assert!(!output.contains("discarded"));
        assert!(output.contains("visible"));
        assert!(output.contains("last"));
    }

    #[test]
    fn positive_scrollback_sets_line_limit_and_preserves_default_byte_cap() {
        let default_terminal = Terminal::new(40, 2).expect("default terminal");
        let default_byte_cap = default_terminal
            .scrollback_max_bytes()
            .expect("default byte cap");
        let mut parser = Parser::try_new(2, 40, 100).expect("parser");
        assert_eq!(parser.max_scrollback(), 100);
        assert_eq!(
            parser.terminal.scrollback_max_lines().expect("line cap"),
            Some(100)
        );
        assert_eq!(
            parser.terminal.scrollback_max_bytes().expect("byte cap"),
            default_byte_cap
        );

        parser.process(b"retained\r\nnext\r\nlast");
        parser.scroll_to_top().expect("scroll to top");
        let formatted = parser.format_screen_vt().expect("format screen");
        assert!(String::from_utf8_lossy(&formatted).contains("retained"));
    }

    #[test]
    fn resize_reflows_wrapped_lines_and_reset_clears_history() {
        let mut parser = Parser::try_new(5, 10, 16).expect("parser");
        parser.process(b"hello world");

        let wrapped = format_plain(&parser);
        assert_eq!(wrapped, "hello worl\nd");

        parser.resize(5, 20).expect("widen");
        assert_eq!(parser.size().expect("size"), (5, 20));
        assert_eq!(format_plain(&parser), "hello world");

        parser.resize(5, 6).expect("narrow");
        assert_eq!(parser.size().expect("size"), (5, 6));
        assert_eq!(format_plain(&parser), "hello\nworld");

        parser.process(b"\r\nl1\r\nl2\r\nl3\r\nl4\r\nl5");
        assert!(parser.terminal.scrollback_rows().expect("scrollback") > 0);
        let history = format_plain(&parser);
        assert!(history.contains("hello"));
        assert!(history.contains("l5"));

        parser.reset();
        assert_eq!(parser.terminal.scrollback_rows().expect("scrollback"), 0);
        assert_eq!(format_plain(&parser), "");
    }

    fn format_plain(parser: &Parser) -> String {
        let mut formatter = Formatter::new(&parser.terminal).expect("formatter");
        formatter
            .set_format(Format::Plain)
            .expect("plain")
            .set_trim(true)
            .expect("trim");
        let bytes = formatter.format_alloc(None).expect("format");
        String::from_utf8(bytes.to_vec()).expect("utf8")
    }
}

#[cfg(test)]
mod selection_tests {
    use super::*;

    #[test]
    fn drag_selection_returns_text() {
        let mut parser = Parser::try_new(10, 40, 100).expect("parser");
        parser.process(b"hello world\r\n");
        parser
            .update_selection(0, 0, 0, 4)
            .expect("update selection");
        let text = parser.selected_text().expect("selected text");
        assert_eq!(text.as_deref(), Some("hello"));
        assert!(parser.has_selection());
    }

    #[test]
    fn pinned_anchor_survives_output_before_drag() {
        let mut parser = Parser::try_new(2, 40, 100).expect("parser");
        parser.process(b"anchor\r\nnext");
        parser.begin_selection(0, 0).expect("begin selection");
        assert!(!parser.has_selection());
        assert_eq!(parser.selected_text().expect("selected text"), None);

        parser.process(b"\r\nnew");
        parser
            .update_selection_end(1, 2)
            .expect("update selection end");
        let text = parser
            .selected_text()
            .expect("selected text")
            .expect("selection");
        assert_eq!(text, "anchor\nnext\nnew");
    }

    #[test]
    fn cancelling_incomplete_selection_releases_anchor() {
        let mut parser = Parser::try_new(2, 40, 100).expect("parser");
        parser.process(b"anchor");
        parser.begin_selection(0, 0).expect("begin selection");

        parser.cancel_incomplete_selection();

        assert_eq!(parser.selection_start, None);
        assert!(parser.selection_start_ref.is_none());
        assert!(!parser.has_selection());
    }

    #[test]
    fn invalid_selection_refs_clear_logical_state() {
        let mut parser = Parser::try_new(2, 40, 1).expect("parser");
        parser.process(b"anchor\r\nnext");
        parser.begin_selection(0, 0).expect("begin selection");
        parser
            .update_selection_end(1, 3)
            .expect("update selection end");
        assert!(parser.has_selection());

        parser.terminal.reset();
        parser.prepare_render().expect("prepare render");
        assert!(!parser.has_selection());
        assert_eq!(parser.selection_range(), None);
    }

    #[test]
    fn selection_survives_additional_output() {
        let mut parser = Parser::try_new(10, 40, 100).expect("parser");
        parser.process(b"hello world\r\n");
        parser
            .update_selection(0, 0, 0, 4)
            .expect("update selection");
        parser.process(b"more output\r\n");
        let text = parser.selected_text().expect("selected text");
        assert_eq!(text.as_deref(), Some("hello"));
    }
}
