use std::collections::VecDeque;

use crate::{Error, Result};

const DEFAULT_SCROLLBACK_MAX_BYTES: usize = 10 * 1024 * 1024;
const CSI_MAX_PARAMS: usize = 32;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub(crate) enum StyleColor {
    #[default]
    None,
    Palette(u8),
    Rgb(u8, u8, u8),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub(crate) struct CellStyle {
    pub fg: StyleColor,
    pub bg: StyleColor,
    pub bold: bool,
    pub faint: bool,
    pub italic: bool,
    pub underline: bool,
    pub blink: bool,
    pub inverse: bool,
    pub invisible: bool,
    pub strikethrough: bool,
}

impl CellStyle {
    fn erase(self) -> Self {
        Self {
            bg: self.bg,
            ..Self::default()
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Cell {
    pub ch: char,
    pub combining: Option<Box<str>>,
    pub width: u8,
    pub style: CellStyle,
}

impl Cell {
    fn blank(style: CellStyle) -> Self {
        Self {
            ch: ' ',
            combining: None,
            width: 1,
            style,
        }
    }

    fn default_blank() -> Self {
        Self::blank(CellStyle::default())
    }

    fn is_default_padding(&self) -> bool {
        self.width == 1
            && self.ch == ' '
            && self.combining.is_none()
            && self.style == CellStyle::default()
    }

    fn is_significant(&self) -> bool {
        self.width != 0 && !self.is_default_padding()
    }
}

#[derive(Clone, Debug)]
struct Line {
    id: u64,
    cells: Vec<Cell>,
    wrapped: bool,
}

impl Line {
    fn blank(id: u64, cols: usize) -> Self {
        Self {
            id,
            cells: vec![Cell::default_blank(); cols],
            wrapped: false,
        }
    }

    fn clear(&mut self, style: CellStyle) {
        self.cells.fill(Cell::blank(style));
        self.wrapped = false;
    }

    fn line_bytes(&self) -> usize {
        self.cells.len() * std::mem::size_of::<Cell>()
            + self
                .cells
                .iter()
                .filter_map(|cell| cell.combining.as_deref())
                .map(str::len)
                .sum::<usize>()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Anchor {
    pub line_id: u64,
    pub col: u16,
}

#[derive(Debug, Clone, Copy)]
pub struct Scrollbar {
    pub offset: usize,
    pub total: usize,
    pub visible: usize,
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum ScrollViewport {
    Top,
    Bottom,
    Delta(isize),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum CursorVisualStyle {
    #[default]
    Block,
    Bar,
    Underline,
}

#[derive(Clone, Copy, Debug, Default)]
struct Cursor {
    row: u16,
    col: u16,
    pending_wrap: bool,
}

#[derive(Clone, Copy, Debug)]
struct SavedCursor {
    cursor: Cursor,
    style: CellStyle,
    autowrap: bool,
}

struct MainScreenState {
    screen: Vec<Line>,
    cursor: Cursor,
    saved_cursor: Option<SavedCursor>,
    scroll_region: Option<(u16, u16)>,
    viewport_offset: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ParseState {
    Ground,
    Escape,
    Csi,
    StringIgnore,
    StringIgnoreEsc,
    Charset,
    EscIntermediate,
}

pub struct Terminal {
    cols: u16,
    rows: u16,
    history: VecDeque<Line>,
    history_bytes: usize,
    screen: Vec<Line>,
    cursor: Cursor,
    saved_cursor: Option<SavedCursor>,
    style: CellStyle,
    scroll_region: Option<(u16, u16)>,
    autowrap: bool,
    insert_mode: bool,
    cursor_visible: bool,
    cursor_style: CursorVisualStyle,
    cursor_blink: bool,
    alt_active: bool,
    main_screen: Option<MainScreenState>,
    max_scrollback_lines: Option<usize>,
    max_scrollback_bytes: Option<usize>,
    viewport_offset: usize,
    next_line_id: u64,
    selection: Option<(Anchor, Anchor)>,
    state: ParseState,
    csi_buf: Vec<u8>,
    utf8_buf: [u8; 4],
    utf8_len: u8,
    utf8_remaining: u8,
}

impl Terminal {
    pub fn new(cols: u16, rows: u16) -> Result<Self> {
        if cols == 0 || rows == 0 {
            return Err(Error::InvalidValue);
        }
        let mut next_line_id = 1u64;
        let mut screen = Vec::with_capacity(rows as usize);
        for _ in 0..rows {
            screen.push(Line::blank(next_id(&mut next_line_id), cols as usize));
        }
        Ok(Self {
            cols,
            rows,
            history: VecDeque::with_capacity(0),
            history_bytes: 0,
            screen,
            cursor: Cursor::default(),
            saved_cursor: None,
            style: CellStyle::default(),
            scroll_region: None,
            autowrap: true,
            insert_mode: false,
            cursor_visible: true,
            cursor_style: CursorVisualStyle::Block,
            cursor_blink: false,
            alt_active: false,
            main_screen: None,
            max_scrollback_lines: None,
            max_scrollback_bytes: Some(DEFAULT_SCROLLBACK_MAX_BYTES),
            viewport_offset: 0,
            next_line_id,
            selection: None,
            state: ParseState::Ground,
            csi_buf: Vec::with_capacity(CSI_MAX_PARAMS),
            utf8_buf: [0; 4],
            utf8_len: 0,
            utf8_remaining: 0,
        })
    }

    pub fn rows(&self) -> u16 {
        self.rows
    }

    pub fn cols(&self) -> u16 {
        self.cols
    }

    fn alloc_id(&mut self) -> u64 {
        next_id(&mut self.next_line_id)
    }

    pub(crate) fn set_scrollback_max_bytes(&mut self, max: Option<usize>) -> Result<()> {
        self.max_scrollback_bytes = max;
        self.trim_history();
        Ok(())
    }

    pub(crate) fn set_scrollback_max_lines(&mut self, max: Option<usize>) -> Result<()> {
        self.max_scrollback_lines = max;
        self.trim_history();
        Ok(())
    }

    pub fn scrollback_max_bytes(&self) -> Result<Option<usize>> {
        Ok(self.max_scrollback_bytes)
    }

    pub fn scrollback_max_lines(&self) -> Result<Option<usize>> {
        Ok(self.max_scrollback_lines)
    }

    fn trim_history(&mut self) {
        if let Some(max_lines) = self.max_scrollback_lines {
            while self.history.len() > max_lines {
                if let Some(line) = self.history.pop_front() {
                    self.history_bytes = self.history_bytes.saturating_sub(line.line_bytes());
                }
            }
        }
        if let Some(max_bytes) = self.max_scrollback_bytes {
            while self.history_bytes > max_bytes && !self.history.is_empty() {
                if let Some(line) = self.history.pop_front() {
                    self.history_bytes = self.history_bytes.saturating_sub(line.line_bytes());
                }
            }
            if max_bytes == 0 {
                self.history.clear();
                self.history_bytes = 0;
            }
        }
        if self.viewport_offset > self.history.len() {
            self.viewport_offset = self.history.len();
        }
    }

    fn push_history(&mut self, line: Line) {
        if self.max_scrollback_lines == Some(0) || self.max_scrollback_bytes == Some(0) {
            return;
        }
        self.history_bytes += line.line_bytes();
        self.history.push_back(line);
        self.trim_history();
    }

    fn visible_history_len(&self) -> usize {
        if self.alt_active {
            0
        } else {
            self.history.len()
        }
    }

    fn combined_index_of(&self, line_id: u64) -> Option<usize> {
        let history_len = self.visible_history_len();
        for (index, line) in self.history.iter().take(history_len).enumerate() {
            if line.id == line_id {
                return Some(index);
            }
        }
        for (index, line) in self.screen.iter().enumerate() {
            if line.id == line_id {
                return Some(history_len + index);
            }
        }
        None
    }

    fn combined_line(&self, index: usize) -> Option<&Line> {
        let history_len = self.visible_history_len();
        if index < history_len {
            self.history.get(index)
        } else {
            self.screen.get(index - history_len)
        }
    }

    fn visible_line(&self, row: usize) -> Option<&Line> {
        if row >= self.rows as usize {
            return None;
        }
        let history_len = self.visible_history_len();
        let start = history_len.saturating_sub(self.viewport_offset);
        self.combined_line(start + row)
    }

    pub(crate) fn line_exists(&self, line_id: u64) -> bool {
        self.combined_index_of(line_id).is_some()
    }

    pub(crate) fn anchor_at_viewport(&self, row: u16, col: u16) -> Option<Anchor> {
        let history_len = self.visible_history_len();
        let start = history_len.saturating_sub(self.viewport_offset);
        let index = start + row as usize;
        let line = self.combined_line(index)?;
        Some(Anchor {
            line_id: line.id,
            col: col.min(self.cols.saturating_sub(1)),
        })
    }

    pub(crate) fn set_selection(&mut self, selection: Option<(Anchor, Anchor)>) {
        self.selection = selection;
    }

    fn ordered_selection(&self) -> Option<(Anchor, Anchor)> {
        let (start, end) = self.selection?;
        let start_index = self.combined_index_of(start.line_id)?;
        let end_index = self.combined_index_of(end.line_id)?;
        if start_index < end_index || (start_index == end_index && start.col <= end.col) {
            Some((start, end))
        } else {
            Some((end, start))
        }
    }

    pub(crate) fn selection_text(&self) -> Option<String> {
        let (start, end) = self.ordered_selection()?;
        let start_index = self.combined_index_of(start.line_id)?;
        let end_index = self.combined_index_of(end.line_id)?;
        let mut text = String::new();
        for index in start_index..=end_index {
            let line = self.combined_line(index)?;
            let start_col = if index == start_index {
                start.col as usize
            } else {
                0
            };
            let end_col = if index == end_index {
                (end.col as usize).min(line.cells.len().saturating_sub(1))
            } else {
                line.cells.len().saturating_sub(1)
            };
            let mut line_text = String::new();
            let mut col = start_col.min(line.cells.len());
            while col <= end_col && col < line.cells.len() {
                let cell = &line.cells[col];
                if cell.width == 0 {
                    col += 1;
                    continue;
                }
                line_text.push(cell.ch);
                if let Some(combining) = &cell.combining {
                    line_text.push_str(combining);
                }
                col += if cell.width == 2 { 2 } else { 1 };
            }
            if index > start_index {
                text.push('\n');
            }
            text.push_str(line_text.trim_end_matches(' '));
        }
        Some(text)
    }

    pub(crate) fn selection_row_cols(&self, viewport_row: usize) -> Option<(u16, u16)> {
        let (start, end) = self.ordered_selection()?;
        let start_index = self.combined_index_of(start.line_id)?;
        let end_index = self.combined_index_of(end.line_id)?;
        let history_len = self.visible_history_len();
        let viewport_start = history_len.saturating_sub(self.viewport_offset);
        let index = viewport_start + viewport_row;
        if index < start_index || index > end_index {
            return None;
        }
        let start_x = if index == start_index { start.col } else { 0 };
        let end_x = if index == end_index {
            end.col.min(self.cols.saturating_sub(1))
        } else {
            self.cols.saturating_sub(1)
        };
        if start_x > end_x {
            None
        } else {
            Some((start_x.min(end_x), end_x))
        }
    }

    pub(crate) fn scroll_viewport(&mut self, viewport: ScrollViewport) -> Result<()> {
        if self.alt_active {
            return Ok(());
        }
        let max = self.history.len();
        match viewport {
            ScrollViewport::Top => self.viewport_offset = max,
            ScrollViewport::Bottom => self.viewport_offset = 0,
            ScrollViewport::Delta(delta) => {
                if delta < 0 {
                    let magnitude = delta.unsigned_abs();
                    self.viewport_offset = self.viewport_offset.saturating_add(magnitude).min(max);
                } else {
                    self.viewport_offset = self.viewport_offset.saturating_sub(delta as usize);
                }
            }
        }
        Ok(())
    }

    pub fn scrollbar(&self) -> Option<Scrollbar> {
        let history_len = self.visible_history_len();
        Some(Scrollbar {
            offset: history_len.saturating_sub(self.viewport_offset),
            total: history_len + self.rows as usize,
            visible: self.rows as usize,
        })
    }

    pub(crate) fn visible_cell(&self, row: usize, col: usize) -> Option<&Cell> {
        if col >= self.cols as usize {
            return None;
        }
        self.visible_line(row)?.cells.get(col)
    }

    pub(crate) fn cursor_position(&self) -> Option<(u16, u16)> {
        if !self.cursor_visible {
            return None;
        }
        let y = (self.cursor.row as usize).checked_add(self.viewport_offset)?;
        if y >= self.rows as usize {
            return None;
        }
        let x = self.cursor.col as usize;
        if x >= self.cols as usize {
            return None;
        }
        Some((x as u16, y as u16))
    }

    pub(crate) fn cursor_style(&self) -> CursorVisualStyle {
        self.cursor_style
    }

    pub(crate) fn cursor_blinking(&self) -> bool {
        self.cursor_blink
    }

    pub fn reset(&mut self) {
        let cols = self.cols as usize;
        let rows = self.rows as usize;
        self.state = ParseState::Ground;
        self.csi_buf.clear();
        self.utf8_len = 0;
        self.utf8_remaining = 0;
        self.history.clear();
        self.history_bytes = 0;
        self.screen.clear();
        for _ in 0..rows {
            let id = self.alloc_id();
            self.screen.push(Line::blank(id, cols));
        }
        self.cursor = Cursor::default();
        self.saved_cursor = None;
        self.style = CellStyle::default();
        self.scroll_region = None;
        self.autowrap = true;
        self.insert_mode = false;
        self.cursor_visible = true;
        self.cursor_style = CursorVisualStyle::Block;
        self.cursor_blink = false;
        self.alt_active = false;
        self.main_screen = None;
        self.viewport_offset = 0;
        self.selection = None;
    }

    pub fn resize(
        &mut self,
        cols: u16,
        rows: u16,
        _cell_width_px: u32,
        _cell_height_px: u32,
    ) -> Result<()> {
        if cols == 0 || rows == 0 {
            return Err(Error::InvalidValue);
        }
        if cols == self.cols && rows == self.rows {
            return Ok(());
        }
        let old_cols = self.cols as usize;
        self.cols = cols;
        self.rows = rows;
        self.scroll_region = None;
        if self.alt_active {
            adapt_screen(
                &mut self.screen,
                cols as usize,
                rows as usize,
                &mut self.next_line_id,
            );
            if let Some(main) = &mut self.main_screen {
                adapt_screen(
                    &mut main.screen,
                    cols as usize,
                    rows as usize,
                    &mut self.next_line_id,
                );
            }
            self.cursor.row = self.cursor.row.min(rows - 1);
            self.cursor.col = self.cursor.col.min(cols - 1);
            self.cursor.pending_wrap = false;
            self.viewport_offset = 0;
            return Ok(());
        }
        self.reflow(old_cols, cols as usize, rows as usize);
        Ok(())
    }

    fn reflow(&mut self, old_cols: usize, new_cols: usize, new_rows: usize) {
        let cursor_line_id = self
            .screen
            .get(self.cursor.row as usize)
            .map(|line| line.id);
        let cursor_effective_col = if self.cursor.pending_wrap {
            old_cols
        } else {
            self.cursor.col as usize
        };

        let screen_len = self.screen.len();
        let last_significant = self
            .screen
            .iter()
            .rposition(|line| line.cells.iter().any(Cell::is_significant));
        let cursor_row = self.cursor.row as usize;
        let content_len = screen_len
            .min(
                last_significant
                    .map_or(1, |index| index + 1)
                    .max(cursor_row + 1),
            )
            .max(1);

        let history_len = self.history.len();
        let mut combined = Vec::with_capacity(history_len + content_len);
        combined.extend(self.history.drain(..));
        self.history_bytes = 0;
        for line in self.screen.drain(..content_len.min(screen_len)) {
            combined.push(line);
        }
        self.screen.clear();

        let mut logical: Vec<(u64, Vec<Cell>)> = Vec::new();
        let mut cursor_logical: Option<(usize, usize)> = None;
        let mut prev_wrapped = false;
        for line in combined {
            let line_id = line.id;
            let wrapped = line.wrapped;
            let mut cells = line.cells;
            while cells.last().is_some_and(Cell::is_default_padding) {
                cells.pop();
            }
            let is_cursor = Some(line_id) == cursor_line_id;
            if prev_wrapped && !logical.is_empty() {
                let group_index = logical.len() - 1;
                let previous_len = logical[group_index].1.len();
                if is_cursor {
                    cursor_logical = Some((
                        group_index,
                        previous_len + cursor_effective_col.min(cells.len()),
                    ));
                }
                logical[group_index].1.extend(cells);
            } else {
                let group_index = logical.len();
                if is_cursor {
                    cursor_logical = Some((group_index, cursor_effective_col.min(cells.len())));
                }
                logical.push((line_id, cells));
            }
            prev_wrapped = wrapped;
        }

        let mut new_lines: Vec<Line> = Vec::new();
        let mut cursor_new: Option<(usize, usize)> = None;
        for (group_index, (base_id, cells)) in logical.into_iter().enumerate() {
            let logical_cursor =
                cursor_logical.and_then(|(index, offset)| (index == group_index).then_some(offset));
            let mut cursor_placed = false;
            if cells.is_empty() {
                let line_index = new_lines.len();
                new_lines.push(Line {
                    id: base_id,
                    cells: vec![Cell::default_blank(); new_cols],
                    wrapped: false,
                });
                if let Some(offset) = logical_cursor {
                    cursor_new = Some((line_index, offset.min(new_cols)));
                    cursor_placed = true;
                }
                let _ = cursor_placed;
                continue;
            }
            let mut idx = 0usize;
            let mut first = true;
            loop {
                let line_index = new_lines.len();
                let id = if first {
                    base_id
                } else {
                    next_id(&mut self.next_line_id)
                };
                let mut out = vec![Cell::default_blank(); new_cols];
                let mut col = 0usize;
                while idx < cells.len() {
                    if let Some(offset) = logical_cursor
                        && !cursor_placed
                        && offset <= idx
                    {
                        cursor_new = Some((line_index, col));
                        cursor_placed = true;
                    }
                    let cell = &cells[idx];
                    if cell.width == 0 {
                        idx += 1;
                        continue;
                    }
                    let width = cell.width as usize;
                    let effective_width = if width > new_cols { 1 } else { width };
                    if col + effective_width > new_cols {
                        break;
                    }
                    out[col] = cell.clone();
                    out[col].width = effective_width as u8;
                    if effective_width == 2 && col + 1 < new_cols {
                        out[col + 1] = Cell {
                            ch: ' ',
                            combining: None,
                            width: 0,
                            style: cell.style,
                        };
                    }
                    col += effective_width;
                    idx += 1;
                }
                if let Some(offset) = logical_cursor
                    && !cursor_placed
                    && offset <= idx
                {
                    cursor_new = Some((line_index, col));
                    cursor_placed = true;
                }
                let more = idx < cells.len();
                new_lines.push(Line {
                    id,
                    cells: out,
                    wrapped: more,
                });
                first = false;
                if !more {
                    break;
                }
            }
        }

        let total = new_lines.len();
        let split = total.saturating_sub(new_rows);
        self.history.clear();
        self.history_bytes = 0;
        if split > 0 {
            let history_lines: Vec<Line> = new_lines.drain(..split).collect();
            for line in history_lines {
                self.push_history(line);
            }
        }
        self.screen = new_lines;
        while self.screen.len() < new_rows {
            let id = next_id(&mut self.next_line_id);
            self.screen.push(Line::blank(id, new_cols));
        }
        if self.screen.len() > new_rows {
            let extra = self.screen.len() - new_rows;
            self.screen.drain(..extra);
        }
        self.trim_history();
        self.viewport_offset = 0;

        let (original_line, raw_col) =
            cursor_new.unwrap_or_else(|| (split + self.screen.len().saturating_sub(1), 0));
        let (row, col) = if original_line < split {
            (0usize, 0usize)
        } else {
            (
                (original_line - split).min(self.screen.len().saturating_sub(1)),
                raw_col,
            )
        };
        self.cursor.row = row as u16;
        if col >= new_cols {
            self.cursor.col = new_cols.saturating_sub(1) as u16;
            self.cursor.pending_wrap = self.autowrap;
        } else {
            self.cursor.col = col as u16;
            self.cursor.pending_wrap = false;
        }
    }

    pub fn vt_write(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            match self.state {
                ParseState::Ground => self.ground_byte(byte),
                ParseState::Escape => self.escape_byte(byte),
                ParseState::Csi => self.csi_byte(byte),
                ParseState::StringIgnore => {
                    if byte == 0x07 {
                        self.state = ParseState::Ground;
                    } else if byte == 0x1b {
                        self.state = ParseState::StringIgnoreEsc;
                    }
                }
                ParseState::StringIgnoreEsc => {
                    if byte == b'\\' {
                        self.state = ParseState::Ground;
                    } else if byte != 0x1b {
                        self.state = ParseState::StringIgnore;
                    }
                }
                ParseState::Charset => {
                    self.state = if byte == 0x1b {
                        ParseState::Escape
                    } else {
                        ParseState::Ground
                    };
                }
                ParseState::EscIntermediate => {
                    self.state = if byte == 0x1b {
                        ParseState::Escape
                    } else {
                        ParseState::Ground
                    };
                }
            }
        }
    }

    fn start_utf8(&mut self, byte: u8, remaining: u8) {
        self.utf8_buf[0] = byte;
        self.utf8_len = 1;
        self.utf8_remaining = remaining;
    }

    fn ground_byte(&mut self, byte: u8) {
        if self.utf8_remaining > 0 {
            if byte & 0xc0 == 0x80 {
                let index = self.utf8_len as usize;
                if index < 4 {
                    self.utf8_buf[index] = byte;
                    self.utf8_len += 1;
                }
                self.utf8_remaining -= 1;
                if self.utf8_remaining == 0 {
                    let len = self.utf8_len as usize;
                    if let Ok(text) = std::str::from_utf8(&self.utf8_buf[..len])
                        && let Some(ch) = text.chars().next()
                    {
                        self.put_char(ch);
                    }
                    self.utf8_len = 0;
                }
                return;
            }
            self.utf8_remaining = 0;
            self.utf8_len = 0;
        }

        match byte {
            0x1b => {
                self.state = ParseState::Escape;
            }
            0x00..=0x1f => self.control(byte),
            0x7f => {}
            0x20..=0x7e => self.put_char(byte as char),
            _ if (0xc2..=0xdf).contains(&byte) => self.start_utf8(byte, 1),
            _ if (0xe0..=0xef).contains(&byte) => self.start_utf8(byte, 2),
            _ if (0xf0..=0xf4).contains(&byte) => self.start_utf8(byte, 3),
            _ => {}
        }
    }

    fn control(&mut self, byte: u8) {
        match byte {
            0x07 => {}
            0x08 => {
                self.cursor.pending_wrap = false;
                self.cursor.col = self.cursor.col.saturating_sub(1);
            }
            0x09 => {
                self.cursor.pending_wrap = false;
                let col = self.cursor.col as usize;
                let next = ((col / 8) + 1) * 8;
                self.cursor.col = next.min(self.cols as usize - 1) as u16;
            }
            0x0a..=0x0c => {
                self.cursor.pending_wrap = false;
                self.index();
            }
            0x0d => {
                self.cursor.pending_wrap = false;
                self.cursor.col = 0;
            }
            0x0e | 0x0f => {}
            0x18 | 0x1a => {
                self.state = ParseState::Ground;
            }
            _ => {}
        }
    }

    fn escape_byte(&mut self, byte: u8) {
        match byte {
            b'[' => {
                self.state = ParseState::Csi;
                self.csi_buf.clear();
            }
            b']' | b'P' | b'^' | b'_' => {
                self.state = ParseState::StringIgnore;
            }
            b'(' | b')' | b'*' | b'+' | b'-' | b'.' | b'/' => {
                self.state = ParseState::Charset;
            }
            b'#' | b'%' | b' ' => {
                self.state = ParseState::EscIntermediate;
            }
            b'7' => {
                self.save_cursor();
                self.state = ParseState::Ground;
            }
            b'8' => {
                self.restore_cursor();
                self.state = ParseState::Ground;
            }
            b'D' => {
                self.index();
                self.state = ParseState::Ground;
            }
            b'E' => {
                self.cursor.col = 0;
                self.cursor.pending_wrap = false;
                self.index();
                self.state = ParseState::Ground;
            }
            b'M' => {
                self.reverse_index();
                self.state = ParseState::Ground;
            }
            b'c' => {
                self.reset();
            }
            b'H' | b'\\' | b'=' | b'>' | b'N' | b'O' => {
                self.state = ParseState::Ground;
            }
            0x1b => {
                self.state = ParseState::Escape;
            }
            0x18 | 0x1a => {
                self.state = ParseState::Ground;
            }
            _ => {
                self.state = ParseState::Ground;
            }
        }
    }

    fn csi_byte(&mut self, byte: u8) {
        match byte {
            0x1b => {
                self.state = ParseState::Escape;
                self.csi_buf.clear();
            }
            0x18 | 0x1a => {
                self.state = ParseState::Ground;
                self.csi_buf.clear();
            }
            0x20..=0x3f => {
                if self.csi_buf.len() < 256 {
                    self.csi_buf.push(byte);
                }
            }
            0x40..=0x7e => {
                let params = parse_csi(&self.csi_buf);
                self.csi_buf.clear();
                self.state = ParseState::Ground;
                self.dispatch_csi(byte, &params);
            }
            0x00..=0x1f | 0x7f => {}
            _ => {
                self.state = ParseState::Ground;
                self.csi_buf.clear();
            }
        }
    }

    fn dispatch_csi(&mut self, final_byte: u8, params: &CsiParams) {
        match final_byte {
            b'm' => self.sgr(params),
            b'A' => {
                let count = params.param(0, 1).max(1) as usize;
                let (top, bottom) = self.region_bounds();
                let row = self.cursor.row as usize;
                let floor = if row >= top && row <= bottom { top } else { 0 };
                self.cursor.row = row.saturating_sub(count).max(floor) as u16;
                self.cursor.pending_wrap = false;
            }
            b'B' => {
                let count = params.param(0, 1).max(1) as usize;
                let (top, bottom) = self.region_bounds();
                let row = self.cursor.row as usize;
                let ceiling = if row >= top && row <= bottom {
                    bottom
                } else {
                    self.rows as usize - 1
                };
                self.cursor.row = (row + count).min(ceiling) as u16;
                self.cursor.pending_wrap = false;
            }
            b'C' | b'a' => {
                let count = params.param(0, 1).max(1) as usize;
                self.cursor.col =
                    ((self.cursor.col as usize) + count).min(self.cols as usize - 1) as u16;
                self.cursor.pending_wrap = false;
            }
            b'D' => {
                let count = params.param(0, 1).max(1) as usize;
                self.cursor.col = (self.cursor.col as usize).saturating_sub(count) as u16;
                self.cursor.pending_wrap = false;
            }
            b'E' => {
                let count = params.param(0, 1).max(1) as usize;
                self.cursor.col = 0;
                self.cursor.pending_wrap = false;
                for _ in 0..count {
                    self.index();
                }
            }
            b'F' => {
                let count = params.param(0, 1).max(1) as usize;
                let (top, bottom) = self.region_bounds();
                let row = self.cursor.row as usize;
                let floor = if row >= top && row <= bottom { top } else { 0 };
                self.cursor.row = row.saturating_sub(count).max(floor) as u16;
                self.cursor.col = 0;
                self.cursor.pending_wrap = false;
            }
            b'G' | b'`' => {
                let col = params.param(0, 1).max(1) as usize - 1;
                self.cursor.col = col.min(self.cols as usize - 1) as u16;
                self.cursor.pending_wrap = false;
            }
            b'd' => {
                let row = params.param(0, 1).max(1) as usize - 1;
                self.cursor.row = row.min(self.rows as usize - 1) as u16;
                self.cursor.pending_wrap = false;
            }
            b'e' => {
                let count = params.param(0, 1).max(1) as usize;
                self.cursor.row =
                    ((self.cursor.row as usize) + count).min(self.rows as usize - 1) as u16;
                self.cursor.pending_wrap = false;
            }
            b'H' | b'f' => {
                let row = params.param(0, 1).max(1) as usize - 1;
                let col = params.param(1, 1).max(1) as usize - 1;
                self.cursor.row = row.min(self.rows as usize - 1) as u16;
                self.cursor.col = col.min(self.cols as usize - 1) as u16;
                self.cursor.pending_wrap = false;
            }
            b'J' => self.erase_display(params.param(0, 0)),
            b'K' => self.erase_line(params.param(0, 0)),
            b'L' => self.insert_lines(params.param(0, 1).max(1) as usize),
            b'M' => self.delete_lines(params.param(0, 1).max(1) as usize),
            b'P' => self.delete_chars(params.param(0, 1).max(1) as usize),
            b'@' => self.insert_chars(params.param(0, 1).max(1) as usize),
            b'X' => self.erase_chars(params.param(0, 1).max(1) as usize),
            b'S' => self.scroll_up(params.param(0, 1).max(1) as usize),
            b'T' => self.scroll_down(params.param(0, 1).max(1) as usize),
            b'r' => {
                let top = params.param(0, 1).max(1);
                let bottom = params.param(1, self.rows);
                if top >= 1 && top <= bottom && bottom <= self.rows {
                    self.scroll_region = Some((top - 1, bottom - 1));
                    self.cursor.row = (top - 1).min(self.rows - 1);
                    self.cursor.col = 0;
                    self.cursor.pending_wrap = false;
                }
            }
            b's' => self.save_cursor(),
            b'u' => self.restore_cursor(),
            b'h' => self.set_mode(params, true),
            b'l' => self.set_mode(params, false),
            b'q' => {
                if params.intermediate == Some(b' ') {
                    let style = params.param(0, 0);
                    match style {
                        0..=2 => {
                            self.cursor_style = CursorVisualStyle::Block;
                            self.cursor_blink = style == 1;
                        }
                        3 | 4 => {
                            self.cursor_style = CursorVisualStyle::Underline;
                            self.cursor_blink = style == 3;
                        }
                        5 | 6 => {
                            self.cursor_style = CursorVisualStyle::Bar;
                            self.cursor_blink = style == 5;
                        }
                        _ => {}
                    }
                }
            }
            b'Z' => {
                let count = params.param(0, 1).max(1) as usize;
                let col = self.cursor.col as usize;
                let target = col.saturating_sub(count * 8);
                self.cursor.col = ((target / 8) * 8) as u16;
                self.cursor.pending_wrap = false;
            }
            b'I' => {
                let count = params.param(0, 1).max(1) as usize;
                let col = self.cursor.col as usize;
                let target = ((col / 8) + count) * 8;
                self.cursor.col = target.min(self.cols as usize - 1) as u16;
                self.cursor.pending_wrap = false;
            }
            _ => {}
        }
    }

    fn sgr(&mut self, params: &CsiParams) {
        if params.len == 0 {
            self.style = CellStyle::default();
            return;
        }
        let mut index = 0usize;
        while index < params.len {
            let raw = params.nums[index];
            let code = if raw == u32::MAX { 0 } else { raw as u16 };
            if code == 38 || code == 48 || code == 58 {
                let colon_form = params.sep(index + 1) == b':';
                let mut color: Option<StyleColor> = None;
                let next_index;
                if colon_form {
                    let mut end = index + 1;
                    while end < params.len && params.sep(end) == b':' {
                        end += 1;
                    }
                    let mode = if index + 1 < params.len {
                        params.raw(index + 1).unwrap_or(0) as u16
                    } else {
                        0
                    };
                    if mode == 5 {
                        if index + 2 < end
                            && let Some(value) = params.raw(index + 2)
                        {
                            color = Some(StyleColor::Palette((value & 0xff) as u8));
                        }
                    } else if mode == 2 {
                        let start = index + 2;
                        let available = end.saturating_sub(start);
                        let base = if available >= 4 { end - 3 } else { start };
                        if base + 2 < end {
                            let r = params.raw(base).unwrap_or(0) as u8;
                            let g = params.raw(base + 1).unwrap_or(0) as u8;
                            let b = params.raw(base + 2).unwrap_or(0) as u8;
                            color = Some(StyleColor::Rgb(r, g, b));
                        }
                    }
                    next_index = end;
                } else {
                    let mode = if index + 1 < params.len {
                        params.param(index + 1, 0)
                    } else {
                        0
                    };
                    if mode == 5 {
                        if index + 2 < params.len
                            && let Some(value) = params.raw(index + 2)
                        {
                            color = Some(StyleColor::Palette((value & 0xff) as u8));
                        }
                        next_index = (index + 3).min(params.len);
                    } else if mode == 2 {
                        if index + 4 < params.len {
                            let r = params.raw(index + 2).unwrap_or(0) as u8;
                            let g = params.raw(index + 3).unwrap_or(0) as u8;
                            let b = params.raw(index + 4).unwrap_or(0) as u8;
                            color = Some(StyleColor::Rgb(r, g, b));
                        }
                        next_index = (index + 5).min(params.len);
                    } else {
                        next_index = index + 1;
                    }
                }
                if let Some(color) = color {
                    if code == 38 {
                        self.style.fg = color;
                    } else if code == 48 {
                        self.style.bg = color;
                    }
                }
                index = next_index;
                continue;
            }
            let mut next = index + 1;
            while next < params.len && params.sep(next) == b':' {
                next += 1;
            }
            match code {
                0 => self.style = CellStyle::default(),
                1 => self.style.bold = true,
                2 => self.style.faint = true,
                3 => self.style.italic = true,
                4 | 21 => self.style.underline = true,
                5 | 6 => self.style.blink = true,
                7 => self.style.inverse = true,
                8 => self.style.invisible = true,
                9 => self.style.strikethrough = true,
                22 => {
                    self.style.bold = false;
                    self.style.faint = false;
                }
                23 => self.style.italic = false,
                24 => self.style.underline = false,
                25 => self.style.blink = false,
                27 => self.style.inverse = false,
                28 => self.style.invisible = false,
                29 => self.style.strikethrough = false,
                30..=37 => self.style.fg = StyleColor::Palette((code - 30) as u8),
                39 => self.style.fg = StyleColor::None,
                40..=47 => self.style.bg = StyleColor::Palette((code - 40) as u8),
                49 => self.style.bg = StyleColor::None,
                90..=97 => self.style.fg = StyleColor::Palette((code - 90 + 8) as u8),
                100..=107 => self.style.bg = StyleColor::Palette((code - 100 + 8) as u8),
                _ => {}
            }
            index = next;
        }
    }

    fn set_mode(&mut self, params: &CsiParams, enable: bool) {
        let private = params.private.is_some();
        for index in 0..params.len {
            let raw = params.nums[index];
            if raw == u32::MAX {
                continue;
            }
            let mode = raw as u16;
            if private {
                match mode {
                    7 => self.autowrap = enable,
                    25 => self.cursor_visible = enable,
                    47 | 1047 => {
                        if enable {
                            self.enter_alt();
                        } else {
                            self.leave_alt();
                        }
                    }
                    1048 => {
                        if enable {
                            self.save_cursor();
                        } else {
                            self.restore_cursor();
                        }
                    }
                    1049 => {
                        if enable {
                            self.save_cursor();
                            self.enter_alt();
                        } else {
                            self.leave_alt();
                            self.restore_cursor();
                        }
                    }
                    _ => {}
                }
            } else if mode == 4 {
                self.insert_mode = enable;
            }
        }
    }

    fn enter_alt(&mut self) {
        if self.alt_active {
            return;
        }
        self.alt_active = true;
        let rows = self.rows as usize;
        let cols = self.cols as usize;
        self.main_screen = Some(MainScreenState {
            screen: std::mem::take(&mut self.screen),
            cursor: self.cursor,
            saved_cursor: self.saved_cursor,
            scroll_region: self.scroll_region,
            viewport_offset: self.viewport_offset,
        });
        self.screen = Vec::with_capacity(rows);
        for _ in 0..rows {
            let id = self.alloc_id();
            self.screen.push(Line::blank(id, cols));
        }
        self.cursor = Cursor::default();
        self.saved_cursor = None;
        self.scroll_region = None;
        self.viewport_offset = 0;
        self.selection = None;
    }

    fn leave_alt(&mut self) {
        if !self.alt_active {
            return;
        }
        self.alt_active = false;
        if let Some(main) = self.main_screen.take() {
            self.screen = main.screen;
            self.cursor = main.cursor;
            self.saved_cursor = main.saved_cursor;
            self.scroll_region = main.scroll_region;
            self.viewport_offset = main.viewport_offset.min(self.history.len());
        }
        self.selection = None;
    }

    fn save_cursor(&mut self) {
        self.saved_cursor = Some(SavedCursor {
            cursor: self.cursor,
            style: self.style,
            autowrap: self.autowrap,
        });
    }

    fn restore_cursor(&mut self) {
        if let Some(saved) = self.saved_cursor {
            self.cursor = saved.cursor;
            self.cursor.row = self.cursor.row.min(self.rows - 1);
            self.cursor.col = self.cursor.col.min(self.cols - 1);
            self.cursor.pending_wrap = false;
            self.style = saved.style;
            self.autowrap = saved.autowrap;
        } else {
            self.cursor = Cursor::default();
        }
    }

    fn region_bounds(&self) -> (usize, usize) {
        match self.scroll_region {
            Some((top, bottom)) => (top as usize, bottom as usize),
            None => (0, self.rows as usize - 1),
        }
    }

    fn scroll_up(&mut self, amount: usize) {
        let cols = self.cols as usize;
        let rows = self.rows as usize;
        let (top, bottom) = self.region_bounds();
        let full_region = top == 0 && bottom + 1 == rows;
        for _ in 0..amount {
            if full_region && !self.alt_active {
                let removed = self.screen.remove(0);
                let id = self.alloc_id();
                self.screen.push(Line::blank(id, cols));
                let before = self.history.len();
                self.push_history(removed);
                let added = self.history.len().saturating_sub(before);
                if self.viewport_offset > 0 && added > 0 {
                    self.viewport_offset = (self.viewport_offset + added).min(self.history.len());
                }
            } else if top <= bottom && bottom < self.screen.len() {
                self.screen.remove(top);
                let id = self.alloc_id();
                self.screen.insert(bottom, Line::blank(id, cols));
            }
        }
    }

    fn scroll_down(&mut self, amount: usize) {
        let cols = self.cols as usize;
        let (top, bottom) = self.region_bounds();
        for _ in 0..amount {
            if top <= bottom && bottom < self.screen.len() {
                if top == 0 && bottom + 1 == self.screen.len() {
                    let id = self.alloc_id();
                    self.screen.insert(0, Line::blank(id, cols));
                    self.screen.pop();
                } else {
                    self.screen.remove(bottom);
                    let id = self.alloc_id();
                    self.screen.insert(top, Line::blank(id, cols));
                }
            }
        }
    }

    fn index(&mut self) {
        let bottom = self.region_bounds().1;
        if self.cursor.row as usize == bottom {
            self.scroll_up(1);
        } else if (self.cursor.row as usize) < self.rows as usize - 1 {
            self.cursor.row += 1;
        }
    }

    fn reverse_index(&mut self) {
        let top = self.region_bounds().0;
        if self.cursor.row as usize == top {
            self.scroll_down(1);
        } else if self.cursor.row > 0 {
            self.cursor.row -= 1;
        }
    }

    fn erase_display(&mut self, mode: u16) {
        let style = self.style.erase();
        let row = self.cursor.row as usize;
        let col = self.cursor.col as usize;
        let cols = self.cols as usize;
        match mode {
            0 => {
                if let Some(line) = self.screen.get_mut(row) {
                    for cell in line.cells.iter_mut().skip(col.min(cols)) {
                        *cell = Cell::blank(style);
                    }
                    line.wrapped = false;
                }
                for line in self.screen.iter_mut().skip(row + 1) {
                    line.clear(style);
                }
            }
            1 => {
                for line in self.screen.iter_mut().take(row) {
                    line.clear(style);
                }
                if let Some(line) = self.screen.get_mut(row) {
                    let end = (col + 1).min(cols);
                    for cell in line.cells.iter_mut().take(end) {
                        *cell = Cell::blank(style);
                    }
                    line.wrapped = false;
                }
            }
            2 => {
                for line in &mut self.screen {
                    line.clear(style);
                }
            }
            3 => {
                self.history.clear();
                self.history_bytes = 0;
                self.viewport_offset = 0;
                for line in &mut self.screen {
                    line.clear(style);
                }
            }
            _ => {}
        }
    }

    fn erase_line(&mut self, mode: u16) {
        let style = self.style.erase();
        let row = self.cursor.row as usize;
        let col = self.cursor.col as usize;
        let cols = self.cols as usize;
        if let Some(line) = self.screen.get_mut(row) {
            let col = col.min(cols.saturating_sub(1));
            match mode {
                0 => {
                    for cell in line.cells.iter_mut().skip(col) {
                        *cell = Cell::blank(style);
                    }
                    line.wrapped = false;
                }
                1 => {
                    let end = (col + 1).min(cols);
                    for cell in line.cells.iter_mut().take(end) {
                        *cell = Cell::blank(style);
                    }
                    line.wrapped = false;
                }
                2 => line.clear(style),
                _ => {}
            }
        }
    }

    fn insert_lines(&mut self, amount: usize) {
        let row = self.cursor.row as usize;
        let (top, bottom) = self.region_bounds();
        if row < top || row > bottom || bottom >= self.screen.len() {
            return;
        }
        let cols = self.cols as usize;
        let count = amount.min(bottom - row + 1);
        for _ in 0..count {
            self.screen.remove(bottom);
            let id = self.alloc_id();
            self.screen.insert(row, Line::blank(id, cols));
        }
    }

    fn delete_lines(&mut self, amount: usize) {
        let row = self.cursor.row as usize;
        let (top, bottom) = self.region_bounds();
        if row < top || row > bottom || bottom >= self.screen.len() {
            return;
        }
        let cols = self.cols as usize;
        let count = amount.min(bottom - row + 1);
        for _ in 0..count {
            self.screen.remove(row);
            let id = self.alloc_id();
            self.screen.insert(bottom, Line::blank(id, cols));
        }
    }

    fn insert_chars(&mut self, amount: usize) {
        let style = self.style.erase();
        let row = self.cursor.row as usize;
        let col = self.cursor.col as usize;
        let cols = self.cols as usize;
        if let Some(line) = self.screen.get_mut(row) {
            insert_cells(line, col, amount, cols, style);
        }
    }

    fn delete_chars(&mut self, amount: usize) {
        let style = self.style.erase();
        let row = self.cursor.row as usize;
        let col = self.cursor.col as usize;
        let cols = self.cols as usize;
        if let Some(line) = self.screen.get_mut(row) {
            if col >= cols {
                return;
            }
            let count = amount.min(cols - col);
            for cell_col in col..cols - count {
                line.cells[cell_col] = line.cells[cell_col + count].clone();
            }
            for cell in line.cells.iter_mut().skip(cols - count) {
                *cell = Cell::blank(style);
            }
        }
    }

    fn erase_chars(&mut self, amount: usize) {
        let style = self.style.erase();
        let row = self.cursor.row as usize;
        let col = self.cursor.col as usize;
        let cols = self.cols as usize;
        if let Some(line) = self.screen.get_mut(row) {
            let start = col.min(cols);
            let end = (start + amount).min(cols);
            for cell in line.cells.iter_mut().take(end).skip(start) {
                *cell = Cell::blank(style);
            }
        }
    }

    fn clear_wide_at(&mut self, row: usize, col: usize) {
        let cols = self.cols as usize;
        if col >= cols {
            return;
        }
        let Some(line) = self.screen.get_mut(row) else {
            return;
        };
        let width = line.cells[col].width;
        if width == 0 {
            if col > 0 {
                line.cells[col - 1] = Cell::default_blank();
            }
            line.cells[col] = Cell::default_blank();
        } else if width == 2 {
            line.cells[col] = Cell::default_blank();
            if col + 1 < cols {
                line.cells[col + 1] = Cell::default_blank();
            }
        }
    }

    fn put_char(&mut self, ch: char) {
        let mut width = char_width(ch);
        if width == 0 {
            self.attach_combining(ch);
            return;
        }
        if width == 2 && self.cols < 2 {
            width = 1;
        }
        if self.cursor.pending_wrap {
            self.wrap_pending();
        }
        if width == 2 && self.cursor.col as usize + 2 > self.cols as usize {
            if self.autowrap {
                self.wrap_pending();
            } else {
                width = 1;
            }
        }
        let row = self.cursor.row as usize;
        let col = self.cursor.col as usize;
        if self.insert_mode {
            let style = self.style.erase();
            let cols = self.cols as usize;
            if let Some(line) = self.screen.get_mut(row) {
                insert_cells(line, col, width as usize, cols, style);
            }
        }
        self.clear_wide_at(row, col);
        if width == 2 {
            self.clear_wide_at(row, col + 1);
        }
        let style = self.style;
        if let Some(line) = self.screen.get_mut(row) {
            if col < line.cells.len() {
                line.cells[col] = Cell {
                    ch,
                    combining: None,
                    width,
                    style,
                };
            }
            if width == 2 && col + 1 < line.cells.len() {
                line.cells[col + 1] = Cell {
                    ch: ' ',
                    combining: None,
                    width: 0,
                    style,
                };
            }
            line.wrapped = false;
        }
        let next_col = col + width as usize;
        if next_col >= self.cols as usize {
            self.cursor.col = self.cols - 1;
            self.cursor.pending_wrap = self.autowrap;
        } else {
            self.cursor.col = next_col as u16;
            self.cursor.pending_wrap = false;
        }
    }

    fn attach_combining(&mut self, ch: char) {
        let row = self.cursor.row as usize;
        let cols = self.cols as usize;
        let mut col = if self.cursor.pending_wrap {
            cols.saturating_sub(1)
        } else {
            (self.cursor.col as usize).saturating_sub(1)
        };
        let Some(line) = self.screen.get_mut(row) else {
            return;
        };
        if col < line.cells.len() && line.cells[col].width == 0 && col > 0 {
            col -= 1;
        }
        if col >= line.cells.len() {
            return;
        }
        if line.cells[col].width == 0 {
            return;
        }
        let cell = &mut line.cells[col];
        let mut combined = String::new();
        if let Some(existing) = &cell.combining {
            combined.push_str(existing);
        }
        combined.push(ch);
        cell.combining = Some(combined.into_boxed_str());
    }

    fn wrap_pending(&mut self) {
        self.cursor.pending_wrap = false;
        let row = self.cursor.row as usize;
        if let Some(line) = self.screen.get_mut(row) {
            line.wrapped = true;
        }
        let bottom = self.region_bounds().1;
        if self.cursor.row as usize >= bottom {
            self.scroll_up(1);
        } else if (self.cursor.row as usize) < self.rows as usize - 1 {
            self.cursor.row += 1;
        }
        self.cursor.col = 0;
    }

    pub(crate) fn format_vt(&self) -> Vec<u8> {
        let rows = self.rows as usize;
        let mut output = Vec::new();
        let mut last_row = None;
        for row in 0..rows {
            if let Some(line) = self.visible_line(row)
                && line.cells.iter().any(Cell::is_significant)
            {
                last_row = Some(row);
            }
        }
        let Some(last_row) = last_row else {
            return output;
        };
        for row in 0..=last_row {
            if let Some(line) = self.visible_line(row)
                && let Some(last_significant) = line.cells.iter().rposition(Cell::is_significant)
            {
                let mut current_style = CellStyle::default();
                let last_col = last_significant.min(line.cells.len().saturating_sub(1));
                for col in 0..=last_col {
                    let cell = &line.cells[col];
                    if cell.width == 0 {
                        continue;
                    }
                    if cell.style != current_style {
                        write_sgr(&mut output, &cell.style);
                        current_style = cell.style;
                    }
                    let mut buffer = [0u8; 4];
                    let encoded = cell.ch.encode_utf8(&mut buffer);
                    output.extend_from_slice(encoded.as_bytes());
                    if let Some(combining) = &cell.combining {
                        output.extend_from_slice(combining.as_bytes());
                    }
                }
                if current_style != CellStyle::default() {
                    output.extend_from_slice(b"\x1b[0m");
                }
            }
            if row < last_row {
                output.extend_from_slice(b"\r\n");
            }
        }
        output
    }
}

fn next_id(counter: &mut u64) -> u64 {
    let id = *counter;
    *counter = counter.wrapping_add(1);
    id
}

fn adapt_screen(lines: &mut Vec<Line>, cols: usize, rows: usize, next_line_id: &mut u64) {
    for line in lines.iter_mut() {
        if line.cells.len() < cols {
            line.cells.resize(cols, Cell::default_blank());
        } else {
            line.cells.truncate(cols);
        }
    }
    if lines.len() > rows {
        let remove = lines.len() - rows;
        lines.drain(..remove);
    } else {
        while lines.len() < rows {
            lines.push(Line::blank(next_id(next_line_id), cols));
        }
    }
}

fn insert_cells(line: &mut Line, col: usize, amount: usize, cols: usize, style: CellStyle) {
    if col >= cols || amount == 0 {
        return;
    }
    let count = amount.min(cols - col);
    for cell_col in (col + count..cols).rev() {
        line.cells[cell_col] = line.cells[cell_col - count].clone();
    }
    for cell in line.cells.iter_mut().take(col + count).skip(col) {
        *cell = Cell::blank(style);
    }
}

fn char_width(ch: char) -> u8 {
    let value = ch as u32;
    if value == 0 || value < 0x20 || (0x7f..0xa0).contains(&value) {
        return 0;
    }
    if is_zero_width(value) {
        return 0;
    }
    if is_wide(value) {
        return 2;
    }
    1
}

fn is_zero_width(value: u32) -> bool {
    matches!(
        value,
        0x0300..=0x036f
            | 0x0483..=0x0489
            | 0x0591..=0x05bd
            | 0x05bf
            | 0x05c1..=0x05c2
            | 0x05c4..=0x05c5
            | 0x05c7
            | 0x0610..=0x061a
            | 0x064b..=0x065f
            | 0x0670
            | 0x06d6..=0x06dc
            | 0x06df..=0x06e4
            | 0x06e7..=0x06e8
            | 0x06ea..=0x06ed
            | 0x0711
            | 0x0730..=0x074a
            | 0x07a6..=0x07b0
            | 0x07eb..=0x07f3
            | 0x0816..=0x082d
            | 0x0859..=0x085b
            | 0x08d3..=0x0902
            | 0x093a
            | 0x093c
            | 0x0941..=0x0948
            | 0x094d
            | 0x0951..=0x0957
            | 0x0962..=0x0963
            | 0x0e31
            | 0x0e34..=0x0e3a
            | 0x0e47..=0x0e4e
            | 0x0eb1
            | 0x0eb4..=0x0ebc
            | 0x0ec8..=0x0ecd
            | 0x0f18..=0x0f19
            | 0x0f35
            | 0x0f37
            | 0x0f39
            | 0x0f71..=0x0f7e
            | 0x0f80..=0x0f84
            | 0x0f86..=0x0f87
            | 0x0f8d..=0x0f97
            | 0x0f99..=0x0fbc
            | 0x0fc6
            | 0x102d..=0x1030
            | 0x1032..=0x1037
            | 0x1039..=0x103a
            | 0x103d..=0x103e
            | 0x1058..=0x1059
            | 0x105e..=0x1060
            | 0x1071..=0x1074
            | 0x1082
            | 0x1085..=0x1086
            | 0x108d
            | 0x109d
            | 0x135d..=0x135f
            | 0x1712..=0x1714
            | 0x1732..=0x1734
            | 0x1752..=0x1753
            | 0x1772..=0x1773
            | 0x17b4..=0x17b5
            | 0x17b7..=0x17bd
            | 0x17c6
            | 0x17c9..=0x17d3
            | 0x17dd
            | 0x180b..=0x180e
            | 0x1885..=0x1886
            | 0x18a9
            | 0x1920..=0x1922
            | 0x1927..=0x1928
            | 0x1932
            | 0x1939..=0x193b
            | 0x1a17..=0x1a18
            | 0x1a1b
            | 0x1a56
            | 0x1a58..=0x1a5e
            | 0x1a60
            | 0x1a62
            | 0x1a65..=0x1a6c
            | 0x1a73..=0x1a7c
            | 0x1a7f
            | 0x1ab0..=0x1aff
            | 0x1b00..=0x1b03
            | 0x1b34
            | 0x1b36..=0x1b3a
            | 0x1b3c
            | 0x1b42
            | 0x1b6b..=0x1b73
            | 0x1b80..=0x1b81
            | 0x1ba2..=0x1ba5
            | 0x1ba8..=0x1ba9
            | 0x1bab..=0x1bad
            | 0x1be6
            | 0x1be8..=0x1be9
            | 0x1bed
            | 0x1bef..=0x1bf1
            | 0x1c2c..=0x1c33
            | 0x1c36..=0x1c37
            | 0x1cd0..=0x1cd2
            | 0x1cd4..=0x1ce0
            | 0x1ce2..=0x1ce8
            | 0x1ced
            | 0x1cf4
            | 0x1cf8..=0x1cf9
            | 0x1dc0..=0x1dff
            | 0x200b..=0x200f
            | 0x202a..=0x202e
            | 0x2060..=0x2064
            | 0x2066..=0x206f
            | 0x20d0..=0x20ff
            | 0x2cef..=0x2cf1
            | 0x2d7f
            | 0x2de0..=0x2dff
            | 0x302a..=0x302d
            | 0x3099..=0x309a
            | 0xa66f
            | 0xa674..=0xa67d
            | 0xa69e..=0xa69f
            | 0xa6f0..=0xa6f1
            | 0xa802
            | 0xa806
            | 0xa80b
            | 0xa825..=0xa826
            | 0xa8c4..=0xa8c5
            | 0xa8e0..=0xa8f1
            | 0xa926..=0xa92d
            | 0xa947..=0xa951
            | 0xa980..=0xa982
            | 0xa9b3
            | 0xa9b6..=0xa9b9
            | 0xa9bc..=0xa9bd
            | 0xa9e5
            | 0xaa29..=0xaa2e
            | 0xaa31..=0xaa32
            | 0xaa35..=0xaa36
            | 0xaa43
            | 0xaa4c
            | 0xaa7c
            | 0xaab0
            | 0xaab2..=0xaab4
            | 0xaab7..=0xaab8
            | 0xaabe..=0xaabf
            | 0xaac1
            | 0xaaec..=0xaaed
            | 0xaaf6
            | 0xabe5
            | 0xabe8
            | 0xabed
            | 0xfb1e
            | 0xfe00..=0xfe0f
            | 0xfe20..=0xfe2f
            | 0xfeff
            | 0xfff9..=0xfffb
            | 0x101fd
            | 0x102e0..=0x102e1
            | 0x10376..=0x1037a
            | 0x10a01..=0x10a0f
            | 0x10a38..=0x10a3f
            | 0x11001
            | 0x11038..=0x11046
            | 0x1d167..=0x1d169
            | 0x1d173..=0x1d182
            | 0x1d185..=0x1d18b
            | 0x1d1aa..=0x1d1ad
            | 0x1d242..=0x1d244
            | 0xe0100..=0xe01ef
    )
}

fn is_wide(value: u32) -> bool {
    matches!(
        value,
        0x1100..=0x115f
            | 0x231a..=0x231b
            | 0x2329..=0x232a
            | 0x23e9..=0x23ec
            | 0x23f0
            | 0x23f3
            | 0x25fd..=0x25fe
            | 0x2614..=0x2615
            | 0x2648..=0x2653
            | 0x267f
            | 0x2693
            | 0x26a1
            | 0x26aa..=0x26ab
            | 0x26bd..=0x26be
            | 0x26c4..=0x26c5
            | 0x26ce
            | 0x26d4
            | 0x26ea
            | 0x26f2..=0x26f3
            | 0x26f5
            | 0x26fa
            | 0x26fd
            | 0x2705
            | 0x270a..=0x270b
            | 0x2728
            | 0x274c
            | 0x274e
            | 0x2753..=0x2755
            | 0x2757
            | 0x2795..=0x2797
            | 0x27b0
            | 0x27bf
            | 0x2b1b..=0x2b1c
            | 0x2b50
            | 0x2b55
            | 0x2e80..=0x303e
            | 0x3041..=0x33ff
            | 0x3400..=0x4dbf
            | 0x4e00..=0x9fff
            | 0xa000..=0xa4cf
            | 0xa960..=0xa97f
            | 0xac00..=0xd7a3
            | 0xf900..=0xfaff
            | 0xfe10..=0xfe19
            | 0xfe30..=0xfe6f
            | 0xff00..=0xff60
            | 0xffe0..=0xffe6
            | 0x1f004
            | 0x1f0cf
            | 0x1f18e
            | 0x1f191..=0x1f19a
            | 0x1f200..=0x1f251
            | 0x1f300..=0x1f64f
            | 0x1f680..=0x1f6ff
            | 0x1f900..=0x1f9ff
            | 0x1fa70..=0x1faff
            | 0x20000..=0x3fffd
    )
}

struct CsiParams {
    nums: [u32; CSI_MAX_PARAMS],
    seps: [u8; CSI_MAX_PARAMS],
    len: usize,
    private: Option<u8>,
    intermediate: Option<u8>,
}

impl CsiParams {
    fn param(&self, index: usize, default: u16) -> u16 {
        match self.nums.get(index).copied() {
            None | Some(u32::MAX) => default,
            Some(value) => value.min(u16::MAX as u32) as u16,
        }
    }

    fn raw(&self, index: usize) -> Option<u32> {
        self.nums
            .get(index)
            .copied()
            .filter(|value| *value != u32::MAX)
    }

    fn sep(&self, index: usize) -> u8 {
        if index < self.len {
            self.seps[index]
        } else {
            0
        }
    }

    fn push(&mut self, number: u32, separator: u8) {
        if self.len < CSI_MAX_PARAMS {
            self.nums[self.len] = number;
            self.seps[self.len] = separator;
            self.len += 1;
        }
    }
}

fn parse_csi(buf: &[u8]) -> CsiParams {
    let mut params = CsiParams {
        nums: [0; CSI_MAX_PARAMS],
        seps: [0; CSI_MAX_PARAMS],
        len: 0,
        private: None,
        intermediate: None,
    };
    let mut index = 0usize;
    if let Some(&first) = buf.first()
        && matches!(first, b'?' | b'>' | b'<' | b'=' | b'!')
    {
        params.private = Some(first);
        index = 1;
    }
    let mut current = 0u32;
    let mut has_digits = false;
    let mut pending_sep = 0u8;
    let mut last_was_sep = false;
    while index < buf.len() {
        let byte = buf[index];
        if byte.is_ascii_digit() {
            last_was_sep = false;
            current = current
                .saturating_mul(10)
                .saturating_add((byte - b'0') as u32);
            has_digits = true;
            index += 1;
        } else if byte == b';' || byte == b':' {
            last_was_sep = true;
            params.push(if has_digits { current } else { u32::MAX }, pending_sep);
            pending_sep = if byte == b':' { b':' } else { 0 };
            current = 0;
            has_digits = false;
            index += 1;
        } else {
            if (0x20..=0x2f).contains(&byte) {
                params.intermediate = Some(byte);
            }
            break;
        }
    }
    if has_digits || last_was_sep {
        params.push(if has_digits { current } else { u32::MAX }, pending_sep);
    }
    params
}

fn write_sgr(output: &mut Vec<u8>, style: &CellStyle) {
    output.extend_from_slice(b"\x1b[0");
    let write_code = |output: &mut Vec<u8>, code: u16| {
        output.push(b';');
        write_number(output, u32::from(code));
    };
    if style.bold {
        write_code(output, 1);
    }
    if style.faint {
        write_code(output, 2);
    }
    if style.italic {
        write_code(output, 3);
    }
    if style.underline {
        write_code(output, 4);
    }
    if style.blink {
        write_code(output, 5);
    }
    if style.inverse {
        write_code(output, 7);
    }
    if style.invisible {
        write_code(output, 8);
    }
    if style.strikethrough {
        write_code(output, 9);
    }
    match style.fg {
        StyleColor::None => {}
        StyleColor::Palette(index) if index < 8 => write_code(output, 30 + u16::from(index)),
        StyleColor::Palette(index) if index < 16 => {
            write_code(output, 90 + u16::from(index - 8));
        }
        StyleColor::Palette(index) => {
            write_code(output, 38);
            write_code(output, 5);
            write_code(output, u16::from(index));
        }
        StyleColor::Rgb(r, g, b) => {
            write_code(output, 38);
            write_code(output, 2);
            write_code(output, u16::from(r));
            write_code(output, u16::from(g));
            write_code(output, u16::from(b));
        }
    }
    match style.bg {
        StyleColor::None => {}
        StyleColor::Palette(index) if index < 8 => write_code(output, 40 + u16::from(index)),
        StyleColor::Palette(index) if index < 16 => {
            write_code(output, 100 + u16::from(index - 8));
        }
        StyleColor::Palette(index) => {
            write_code(output, 48);
            write_code(output, 5);
            write_code(output, u16::from(index));
        }
        StyleColor::Rgb(r, g, b) => {
            write_code(output, 48);
            write_code(output, 2);
            write_code(output, u16::from(r));
            write_code(output, u16::from(g));
            write_code(output, u16::from(b));
        }
    }
    output.push(b'm');
}

fn write_number(output: &mut Vec<u8>, mut value: u32) {
    if value == 0 {
        output.push(b'0');
        return;
    }
    let mut digits = [0u8; 10];
    let mut index = 0usize;
    while value > 0 {
        digits[index] = b'0' + (value % 10) as u8;
        value /= 10;
        index += 1;
    }
    while index > 0 {
        index -= 1;
        output.push(digits[index]);
    }
}
