use ratatui::{
    prelude::Rect,
    style::{Modifier, Style, Stylize},
    text::Line,
    widgets::{Block, Widget},
};
use turborepo_ghostty::TerminalWidget;

use super::{PANE_LEFT_PADDING_WITH_SIDEBAR, TerminalOutput, app::LayoutSections, keymap::hints};

const CANCEL_SELECTION: &str = "Hold Shift - Prevent copy";
const COPIED_TO_CLIPBOARD: &str = "Copied to clipboard!";

pub struct TerminalPane<'a, W> {
    terminal_output: &'a mut TerminalOutput<W>,
    task_name: &'a str,
    section: &'a LayoutSections,
    has_sidebar: bool,
    show_copied_notice: bool,
}

impl<'a, W> TerminalPane<'a, W> {
    pub fn new(
        terminal_output: &'a mut TerminalOutput<W>,
        task_name: &'a str,
        section: &'a LayoutSections,
        has_sidebar: bool,
        show_copied_notice: bool,
    ) -> Self {
        Self {
            terminal_output,
            section,
            task_name,
            has_sidebar,
            show_copied_notice,
        }
    }

    fn has_stdin(&self) -> bool {
        self.terminal_output.stdin.is_some()
    }

    fn footer(&self) -> Line<'static> {
        // Selection flows replace the usual key binds with the one relevant
        // message: how to prevent the copy while dragging, confirmation
        // right after a copy, and the options for a selection that was kept
        // by releasing with shift held.
        if self.terminal_output.is_selecting() {
            return footer_line(&[CANCEL_SELECTION.to_owned()]);
        }
        if self.show_copied_notice {
            return footer_line(&[COPIED_TO_CLIPBOARD.to_owned()]);
        }
        if self.terminal_output.has_selection() {
            return footer_line(&[hints::COPY_SELECTION.line()]);
        }

        let mut messages = match self.section {
            LayoutSections::Pane => vec![hints::EXIT_INTERACTIVE.line()],
            LayoutSections::TaskList if self.has_stdin() => vec![
                hints::ENTER_INTERACTIVE.line(),
                hints::SCROLL_LOGS.line(),
                hints::PAGE_LOGS.line(),
                hints::JUMP_LOGS.line(),
            ],
            LayoutSections::TaskList
            | LayoutSections::Search { .. }
            | LayoutSections::SearchLocked { .. } => vec![
                hints::SCROLL_LOGS.line(),
                hints::PAGE_LOGS.line(),
                hints::JUMP_LOGS.line(),
            ],
        };

        if !self.has_sidebar {
            messages.push(hints::TASK_LIST.line());
        }

        footer_line(&messages)
    }
}

/// Spaces are used to pad the footer text for aesthetics
fn footer_line(messages: &[String]) -> Line<'static> {
    Line::styled(
        format!("   {}", messages.join("   ")),
        Style::default().add_modifier(Modifier::DIM),
    )
    .left_aligned()
}

impl<W> Widget for &mut TerminalPane<'_, W> {
    fn render(self, area: ratatui::prelude::Rect, buf: &mut ratatui::prelude::Buffer)
    where
        Self: Sized,
    {
        let block = Block::default()
            .title(
                self.terminal_output
                    .title(self.task_name)
                    .add_modifier(Modifier::DIM),
            )
            .title_bottom(self.footer());

        let content_area = self.content_area(area);
        let inner = block.inner(content_area);
        block.render(content_area, buf);

        let _ = self.terminal_output.parser.prepare_render();

        let mut widget = TerminalWidget::new(
            &mut self.terminal_output.parser.terminal,
            &mut self.terminal_output.parser.render_state,
        );
        widget.render(inner, buf);
    }
}

impl<W> TerminalPane<'_, W> {
    fn content_area(&self, area: Rect) -> Rect {
        let left_padding = if self.has_sidebar {
            PANE_LEFT_PADDING_WITH_SIDEBAR
        } else {
            0
        };

        Rect {
            x: area.x.saturating_add(left_padding),
            width: area.width.saturating_sub(left_padding),
            ..area
        }
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::tui::{
        event::{Event, StreamScope},
        keymap::bound_hint_events,
    };

    #[test]
    fn test_footer_hints_name_bound_keys() {
        for hint in [
            hints::EXIT_INTERACTIVE.line(),
            hints::ENTER_INTERACTIVE.line(),
            hints::COPY_SELECTION.line(),
            hints::SCROLL_LOGS.line(),
            hints::PAGE_LOGS.line(),
            hints::JUMP_LOGS.line(),
            hints::TASK_LIST.line(),
        ] {
            assert!(
                !bound_hint_events(&hint).is_empty(),
                "no key labels in {hint:?}"
            );
        }
    }

    #[test]
    fn test_task_list_hint_matches_sidebar_binding() {
        let events = bound_hint_events(&hints::TASK_LIST.line());
        assert_eq!(events.len(), 1);
        assert!(matches!(events[0], Event::ToggleSidebar));

        let stream = bound_hint_events("h - Show selected task logs");
        assert!(matches!(
            stream[0],
            Event::ToggleStream {
                scope: StreamScope::SelectedTask
            }
        ));
    }

    #[test]
    fn test_footer_hidden_task_list_hint() {
        let mut term: TerminalOutput<Vec<u8>> =
            TerminalOutput::new(16, 16, None, 2048).expect("terminal output");
        let pane = TerminalPane::new(&mut term, "foo", &LayoutSections::TaskList, false, false);
        assert_eq!(
            String::from(pane.footer()),
            "   u/d - Scroll logs   Shift+u/Shift+d - Page logs   t/b - Jump to top/bottom   \
             Shift+h - Show task list"
        );
    }

    #[test]
    fn test_footer_interactive() {
        let mut term: TerminalOutput<Vec<u8>> =
            TerminalOutput::new(16, 16, Some(Vec::new()), 2048).expect("terminal output");
        let pane = TerminalPane::new(&mut term, "foo", &LayoutSections::TaskList, true, false);
        assert_eq!(
            String::from(pane.footer()),
            "   i - Interact   u/d - Scroll logs   Shift+u/Shift+d - Page logs   t/b - Jump to \
             top/bottom"
        );
    }

    #[test]
    fn test_footer_non_interactive() {
        let mut term: TerminalOutput<Vec<u8>> =
            TerminalOutput::new(16, 16, None, 2048).expect("terminal output");
        let pane = TerminalPane::new(&mut term, "foo", &LayoutSections::TaskList, true, false);
        assert_eq!(
            String::from(pane.footer()),
            "   u/d - Scroll logs   Shift+u/Shift+d - Page logs   t/b - Jump to top/bottom"
        );
    }

    #[test]
    fn test_footer_copied_notice() {
        let mut term: TerminalOutput<Vec<u8>> =
            TerminalOutput::new(16, 16, None, 2048).expect("terminal output");
        let pane = TerminalPane::new(&mut term, "foo", &LayoutSections::TaskList, true, true);
        assert_eq!(String::from(pane.footer()), "   Copied to clipboard!");
    }

    #[test]
    fn test_footer_cancel_selection_hint_while_selecting() {
        use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};

        let mut term: TerminalOutput<Vec<u8>> =
            TerminalOutput::new(16, 16, None, 2048).expect("terminal output");
        term.process(b"hello world\r\n");
        term.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 0,
            row: 0,
            modifiers: KeyModifiers::empty(),
        })
        .unwrap();
        term.handle_mouse(MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column: 4,
            row: 0,
            modifiers: KeyModifiers::empty(),
        })
        .unwrap();

        let pane = TerminalPane::new(&mut term, "foo", &LayoutSections::TaskList, true, false);
        assert_eq!(String::from(pane.footer()), "   Hold Shift - Prevent copy");
    }

    #[test]
    fn test_footer_held_selection_offers_copy_and_unselect() {
        use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};

        let mut term: TerminalOutput<Vec<u8>> =
            TerminalOutput::new(16, 16, None, 2048).expect("terminal output");
        term.process(b"hello world\r\n");
        term.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 0,
            row: 0,
            modifiers: KeyModifiers::empty(),
        })
        .unwrap();
        term.handle_mouse(MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column: 4,
            row: 0,
            modifiers: KeyModifiers::empty(),
        })
        .unwrap();
        term.handle_mouse(MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column: 4,
            row: 0,
            modifiers: KeyModifiers::SHIFT,
        })
        .unwrap();
        assert!(term.has_selection());
        assert!(!term.is_selecting());

        let pane = TerminalPane::new(&mut term, "foo", &LayoutSections::TaskList, true, false);
        assert_eq!(
            String::from(pane.footer()),
            "   c - Copy to clipboard | Click to unselect"
        );
    }

    #[test]
    fn test_content_area_pads_when_sidebar_visible() {
        let mut term: TerminalOutput<Vec<u8>> =
            TerminalOutput::new(16, 16, None, 2048).expect("terminal output");
        let pane = TerminalPane::new(&mut term, "foo", &LayoutSections::TaskList, true, false);

        assert_eq!(
            pane.content_area(Rect::new(10, 0, 20, 10)),
            Rect::new(11, 0, 19, 10)
        );
    }

    #[test]
    fn test_content_area_has_no_padding_when_sidebar_hidden() {
        let mut term: TerminalOutput<Vec<u8>> =
            TerminalOutput::new(16, 16, None, 2048).expect("terminal output");
        let pane = TerminalPane::new(&mut term, "foo", &LayoutSections::TaskList, false, false);

        assert_eq!(
            pane.content_area(Rect::new(10, 0, 20, 10)),
            Rect::new(10, 0, 20, 10)
        );
    }
}
