use libghostty_vt::{
    RenderState, Terminal,
    render::{CellIterator, CursorViewport, RowIterator},
    terminal::CursorStyle as CursorVisualStyle,
};
use ratatui::{
    buffer::Buffer,
    layout::{Position, Rect},
    style::Modifier,
    widgets::Widget,
};

use crate::convert;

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

pub struct TerminalWidget<'a, 'alloc> {
    terminal: &'a mut Terminal<'alloc>,
    render_state: &'a mut RenderState<'alloc>,
    focused: bool,
    cursor: CursorState,
}

impl<'a, 'alloc> TerminalWidget<'a, 'alloc> {
    pub fn new(
        terminal: &'a mut Terminal<'alloc>,
        render_state: &'a mut RenderState<'alloc>,
    ) -> Self {
        Self {
            terminal,
            render_state,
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

impl Widget for &mut TerminalWidget<'_, '_> {
    fn render(self, area: Rect, buf: &mut Buffer) {
        let Ok(snapshot) = self.render_state.update(self.terminal) else {
            return;
        };

        let cursor_visible = snapshot.cursor_visible().unwrap_or(false);
        let cursor_viewport = snapshot.cursor_viewport().ok().flatten();
        let cursor_visual_style = snapshot.cursor_visual_style().ok();
        let cursor_blinking = snapshot.cursor_blinking().unwrap_or(false);

        self.cursor = CursorState::default();
        if self.focused
            && cursor_visible
            && let Some(CursorViewport {
                x, y, at_wide_tail, ..
            }) = cursor_viewport
            && !at_wide_tail
            && x < area.width
            && y < area.height
        {
            self.cursor.position = Some(Position::new(x, y));
            self.cursor.style = match cursor_visual_style {
                Some(CursorVisualStyle::Bar) => CursorStyle::Bar,
                Some(CursorVisualStyle::Underline) => CursorStyle::Underline,
                _ => CursorStyle::Block,
            };
            self.cursor.blinking = cursor_blinking;
        }

        let Ok(mut row_iter) = RowIterator::new() else {
            return;
        };
        let Ok(mut cell_iter) = CellIterator::new() else {
            return;
        };

        let Ok(mut row_iteration) = row_iter.update(&snapshot) else {
            return;
        };

        let mut row_idx: u16 = 0;
        while let Some(row) = row_iteration.next() {
            if row_idx >= area.height {
                break;
            }

            let row_selection = row.selection().ok().flatten();

            let Ok(mut cell_iteration) = cell_iter.update(row) else {
                row_idx += 1;
                continue;
            };

            let mut col_idx: u16 = 0;
            while let Some(cell) = cell_iteration.next() {
                if col_idx >= area.width {
                    break;
                }

                let symbol = match cell.graphemes_len() {
                    Ok(0) | Err(_) => " ".to_string(),
                    Ok(_) => match cell.graphemes() {
                        Ok(chars) => chars.into_iter().collect::<String>(),
                        Err(_) => " ".to_string(),
                    },
                };

                let cell_style = cell.style().ok();
                let mut ratatui_style = cell_style.as_ref().map(convert::style).unwrap_or_default();

                if row_selection.is_some_and(|selection| {
                    col_idx >= selection.start_x && col_idx <= selection.end_x
                }) {
                    ratatui_style = ratatui_style.add_modifier(Modifier::REVERSED);
                }

                let buf_x = area.x + col_idx;
                let buf_y = area.y + row_idx;
                if buf_x < buf.area().right() && buf_y < buf.area().bottom() {
                    let buf_cell = &mut buf[(buf_x, buf_y)];
                    buf_cell.set_symbol(&symbol);
                    buf_cell.set_style(ratatui_style);
                }

                col_idx += 1;
            }

            row_idx += 1;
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

    fn render_buffer(
        parser: &mut Parser,
        cols: u16,
        rows: u16,
        focused: bool,
    ) -> (Buffer, CursorState) {
        let backend = TestBackend::new(cols, rows);
        let mut terminal = Terminal::new(backend).expect("terminal");
        let mut cursor = CursorState::default();
        terminal
            .draw(|frame| {
                let mut widget =
                    TerminalWidget::new(&mut parser.terminal, &mut parser.render_state)
                        .focused(focused);
                widget.render(frame.area(), frame.buffer_mut());
                cursor = widget.cursor().clone();
            })
            .expect("draw");
        (terminal.backend().buffer().clone(), cursor)
    }

    fn visible_row(buf: &Buffer, row: u16) -> String {
        let width = buf.area().width;
        let line: String = (0..width)
            .map(|col| buf[Position::new(col, row)].symbol())
            .collect();
        line.trim_end().to_string()
    }

    #[test]
    fn renders_colors_modifiers_selection_and_cursor_state() {
        let (cols, rows): (u16, u16) = (32, 6);
        let mut parser = Parser::try_new(rows, cols, 0).expect("parser");
        parser.process(
            b"Plain \x1b[31;44mPal\x1b[0m \x1b[38;2;12;34;56;48;2;90;80;70mRgb\x1b[0m\r\n\
              \x1b[1;2;3;4;5;7;8;9mAll\x1b[0m\r\n\
              \x1b[5 qselect-me",
        );
        parser.update_selection(2, 0, 2, 5).expect("selection");
        parser.prepare_render().expect("prepare render");

        let (unfocused_buf, unfocused_cursor) = render_buffer(&mut parser, cols, rows, false);
        assert_eq!(unfocused_cursor.position, None);

        let plain = &unfocused_buf[Position::new(0, 0)];
        assert_eq!(plain.symbol(), "P");
        assert_eq!(plain.fg, Color::Reset);
        assert_eq!(plain.bg, Color::Reset);
        assert_eq!(plain.modifier, Modifier::empty());

        let pal = &unfocused_buf[Position::new(6, 0)];
        assert_eq!(pal.symbol(), "P");
        assert_eq!(pal.fg, Color::Indexed(1));
        assert_eq!(pal.bg, Color::Indexed(4));

        let rgb = &unfocused_buf[Position::new(10, 0)];
        assert_eq!(rgb.symbol(), "R");
        assert_eq!(rgb.fg, Color::Rgb(12, 34, 56));
        assert_eq!(rgb.bg, Color::Rgb(90, 80, 70));

        let styled = &unfocused_buf[Position::new(0, 1)];
        assert_eq!(styled.symbol(), "A");
        assert_eq!(
            styled.modifier,
            Modifier::BOLD
                | Modifier::DIM
                | Modifier::ITALIC
                | Modifier::UNDERLINED
                | Modifier::SLOW_BLINK
                | Modifier::REVERSED
                | Modifier::HIDDEN
                | Modifier::CROSSED_OUT
        );

        assert!(
            unfocused_buf[Position::new(0, 2)]
                .modifier
                .contains(Modifier::REVERSED)
        );
        assert!(
            unfocused_buf[Position::new(5, 2)]
                .modifier
                .contains(Modifier::REVERSED)
        );
        assert!(
            !unfocused_buf[Position::new(6, 2)]
                .modifier
                .contains(Modifier::REVERSED)
        );

        let (_, focused_cursor) = render_buffer(&mut parser, cols, rows, true);
        assert_eq!(focused_cursor.position, Some(Position::new(9, 2)));
        assert_eq!(focused_cursor.style, CursorStyle::Bar);
        assert!(focused_cursor.blinking);

        let (_, clipped_cursor) = render_buffer(&mut parser, 4, 2, true);
        assert_eq!(clipped_cursor.position, None);

        parser.process(b"\x1b[?25l");
        let (_, hidden_cursor) = render_buffer(&mut parser, cols, rows, true);
        assert_eq!(hidden_cursor.position, None);
    }

    #[test]
    fn viewport_scroll_changes_rendered_widget_frame() {
        let mut parser = Parser::try_new(2, 16, 16).expect("parser");
        parser.process(b"line-0\r\nline-1\r\nline-2\r\nline-3");

        let (bottom, _) = render_buffer(&mut parser, 16, 2, false);
        assert_eq!(visible_row(&bottom, 0), "line-2");
        assert_eq!(visible_row(&bottom, 1), "line-3");

        parser.scroll_to_top().expect("scroll to top");
        let (top, _) = render_buffer(&mut parser, 16, 2, false);
        assert_eq!(visible_row(&top, 0), "line-0");
        assert_eq!(visible_row(&top, 1), "line-1");

        parser.scroll_by(false, 1).expect("scroll down 1");
        let (mid, _) = render_buffer(&mut parser, 16, 2, false);
        assert_eq!(visible_row(&mid, 0), "line-1");
        assert_eq!(visible_row(&mid, 1), "line-2");

        parser.scroll_to_bottom().expect("scroll to bottom");
        let (back, _) = render_buffer(&mut parser, 16, 2, false);
        assert_eq!(visible_row(&back, 0), "line-2");
        assert_eq!(visible_row(&back, 1), "line-3");
    }
}
