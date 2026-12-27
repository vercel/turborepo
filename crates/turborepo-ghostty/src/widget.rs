use ratatui::{
    buffer::Buffer,
    layout::{Position, Rect},
    style::{Modifier, Style},
    widgets::Widget,
};

use crate::{
    Result,
    terminal::{CursorVisualStyle, Terminal},
};

/// Render-state handle retained for API compatibility with the terminal widget.
pub struct RenderState {
    _private: (),
}

impl RenderState {
    pub fn new() -> Result<Self> {
        Ok(Self { _private: () })
    }
}

/// Cursor information extracted during rendering.
#[derive(Debug, Clone, Default)]
pub struct CursorState {
    /// Position relative to the widget's render area where the cursor should be
    /// drawn. `None` when the cursor is hidden or outside the visible area.
    pub position: Option<Position>,
    pub style: CursorStyle,
    pub blinking: bool,
}

/// Visual style of the terminal cursor.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum CursorStyle {
    #[default]
    Block,
    Bar,
    Underline,
}

pub struct TerminalWidget<'a> {
    terminal: &'a mut Terminal,
    _render_state: &'a mut RenderState,
    focused: bool,
    cursor: CursorState,
}

impl<'a> TerminalWidget<'a> {
    pub fn new(terminal: &'a mut Terminal, render_state: &'a mut RenderState) -> Self {
        Self {
            terminal,
            _render_state: render_state,
            focused: false,
            cursor: CursorState::default(),
        }
    }

    pub fn focused(mut self, focused: bool) -> Self {
        self.focused = focused;
        self
    }

    pub fn cursor(&self) -> &CursorState {
        &self.cursor
    }
}

impl Widget for &mut TerminalWidget<'_> {
    fn render(self, area: Rect, buf: &mut Buffer) {
        self.cursor = CursorState::default();
        if self.focused
            && let Some((x, y)) = self.terminal.cursor_position()
            && x < area.width
            && y < area.height
        {
            self.cursor.position = Some(Position::new(x, y));
            self.cursor.style = match self.terminal.cursor_style() {
                CursorVisualStyle::Bar => CursorStyle::Bar,
                CursorVisualStyle::Underline => CursorStyle::Underline,
                CursorVisualStyle::Block => CursorStyle::Block,
            };
            self.cursor.blinking = self.terminal.cursor_blinking();
        }

        for row in 0..area.height {
            let row_selection = self.terminal.selection_row_cols(row as usize);
            for col in 0..area.width {
                let mut combined = String::new();
                let mut small = [0u8; 4];
                let (symbol, mut ratatui_style): (&str, Style) =
                    match self.terminal.visible_cell(row as usize, col as usize) {
                        Some(cell) => {
                            let style = crate::convert::style(&cell.style);
                            if cell.width == 0 {
                                (" ", style)
                            } else if let Some(extra) = &cell.combining {
                                combined.push(cell.ch);
                                combined.push_str(extra);
                                (combined.as_str(), style)
                            } else {
                                (cell.ch.encode_utf8(&mut small), style)
                            }
                        }
                        None => (" ", Style::default()),
                    };

                if row_selection.is_some_and(|(start_x, end_x)| col >= start_x && col <= end_x) {
                    ratatui_style = ratatui_style.add_modifier(Modifier::REVERSED);
                }

                let buf_x = area.x + col;
                let buf_y = area.y + row;
                if buf_x < buf.area().right() && buf_y < buf.area().bottom() {
                    let buf_cell = &mut buf[(buf_x, buf_y)];
                    buf_cell.set_symbol(symbol);
                    buf_cell.set_style(ratatui_style);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use ratatui::{Terminal, backend::TestBackend, style::Color, widgets::Widget};

    use super::*;
    use crate::Parser;

    /// Regression test for #11779: switching between task output buffers
    /// must fully repaint the pane.
    #[test]
    fn switching_screens_fully_clears_previous_content() {
        let (cols, rows): (u16, u16) = (20, 5);
        let backend = TestBackend::new(cols, rows);
        let mut terminal = Terminal::new(backend).expect("terminal");

        let mut parser_long = Parser::try_new(rows, cols, 0).expect("parser");
        parser_long.process(b"Line 1\r\nLine 2\r\nLine 3\r\nLine 4\r\nLine 5");
        terminal
            .draw(|frame| {
                let mut widget =
                    TerminalWidget::new(&mut parser_long.terminal, &mut parser_long.render_state);
                widget.render(frame.area(), frame.buffer_mut());
            })
            .expect("draw long");

        let mut parser_short = Parser::try_new(rows, cols, 0).expect("parser");
        parser_short.process(b"Short");
        terminal
            .draw(|frame| {
                let mut widget =
                    TerminalWidget::new(&mut parser_short.terminal, &mut parser_short.render_state);
                widget.render(frame.area(), frame.buffer_mut());
            })
            .expect("draw short");

        let buf = terminal.backend().buffer();
        let cursor_col = 5u16;
        for row in 0..rows {
            for col in 0..cols {
                let cell = &buf[ratatui::layout::Position::new(col, row)];
                let sym = cell.symbol();
                let is_text = row == 0 && col < 5;
                let is_cursor = row == 0 && col == cursor_col;
                assert!(
                    sym == " " || is_text || is_cursor,
                    "Cell ({col}, {row}) has unexpected symbol {sym:?}"
                );
            }
        }
    }

    #[test]
    fn renders_ansi_palette_color() {
        let (cols, rows): (u16, u16) = (20, 5);
        let backend = TestBackend::new(cols, rows);
        let mut terminal = Terminal::new(backend).expect("terminal");

        let mut parser = Parser::try_new(rows, cols, 0).expect("parser");
        parser.process(b"\x1b[31mRed\x1b[0m");
        terminal
            .draw(|frame| {
                let mut widget =
                    TerminalWidget::new(&mut parser.terminal, &mut parser.render_state);
                widget.render(frame.area(), frame.buffer_mut());
            })
            .expect("draw");

        let buf = terminal.backend().buffer();
        let cell = &buf[ratatui::layout::Position::new(0, 0)];
        assert_eq!(cell.symbol(), "R");
        assert_eq!(cell.fg, Color::Indexed(1));
    }

    #[test]
    fn renders_truecolor() {
        let (cols, rows): (u16, u16) = (20, 5);
        let backend = TestBackend::new(cols, rows);
        let mut terminal = Terminal::new(backend).expect("terminal");

        let mut parser = Parser::try_new(rows, cols, 0).expect("parser");
        parser.process(b"\x1b[38;2;12;34;56mColor\x1b[0m");
        terminal
            .draw(|frame| {
                let mut widget =
                    TerminalWidget::new(&mut parser.terminal, &mut parser.render_state);
                widget.render(frame.area(), frame.buffer_mut());
            })
            .expect("draw");

        let buf = terminal.backend().buffer();
        let cell = &buf[ratatui::layout::Position::new(0, 0)];
        assert_eq!(cell.symbol(), "C");
        assert_eq!(cell.fg, Color::Rgb(12, 34, 56));
    }

    #[test]
    fn leaves_default_colors_reset() {
        let (cols, rows): (u16, u16) = (20, 5);
        let backend = TestBackend::new(cols, rows);
        let mut terminal = Terminal::new(backend).expect("terminal");

        let mut parser = Parser::try_new(rows, cols, 0).expect("parser");
        parser.process(b"Plain");
        terminal
            .draw(|frame| {
                let mut widget =
                    TerminalWidget::new(&mut parser.terminal, &mut parser.render_state);
                widget.render(frame.area(), frame.buffer_mut());
            })
            .expect("draw");

        let buf = terminal.backend().buffer();
        let cell = &buf[ratatui::layout::Position::new(0, 0)];
        assert_eq!(cell.symbol(), "P");
        assert_eq!(cell.fg, Color::Reset);
        assert_eq!(cell.bg, Color::Reset);
    }
}
