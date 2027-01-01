use std::cmp::min;

use ratatui::{
    layout::{Constraint, Flex, Layout, Rect},
    text::Line,
    widgets::{Block, List, ListItem, Padding},
};

use super::keymap;

pub(crate) fn popup_area(area: Rect) -> Rect {
    let lines = keymap::help_lines();
    let screen_width = area.width;
    let screen_height = area.height;

    let popup_width = lines
        .iter()
        .map(|line| line.chars().count().saturating_add(4))
        .max()
        .unwrap_or(0) as u16;
    let popup_height = min((lines.len().saturating_add(4)) as u16, screen_height);

    let x = screen_width.saturating_sub(popup_width) / 2;
    let y = screen_height.saturating_sub(popup_height) / 2;

    let vertical = Layout::vertical([Constraint::Percentage(100)]).flex(Flex::Center);
    let horizontal = Layout::horizontal([Constraint::Percentage(100)]).flex(Flex::Center);

    let [vertical_area] = vertical.areas(Rect {
        x,
        y,
        width: popup_width,
        height: popup_height,
    });

    let [area] = horizontal.areas(vertical_area);

    area
}

pub(crate) fn popup(area: Rect) -> List<'static> {
    let lines = keymap::help_lines();
    let available_height = area.height.saturating_sub(4) as usize;

    let items: Vec<ListItem> = lines
        .iter()
        .take(available_height)
        .map(|item| ListItem::new(Line::from(item.clone())))
        .collect();

    let title_bottom = if available_height < lines.len() {
        let binds_not_visible = lines.len().saturating_sub(available_height);

        let pluralize = if binds_not_visible > 1 { "s" } else { "" };
        let message =
            format!(" {binds_not_visible} more bind{pluralize}. Make your terminal taller. ");
        Line::from(message)
    } else {
        Line::from("")
    };

    let outer = Block::bordered()
        .title(" Keybinds ")
        .title_bottom(title_bottom.to_string())
        .padding(Padding::uniform(1));

    List::new(items).block(outer)
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::{event::Event, keymap::bound_hint_events};

    #[test]
    fn test_help_lines_name_bound_keys() {
        for hint in keymap::help_lines() {
            assert!(
                !bound_hint_events(&hint).is_empty(),
                "no key labels in {hint:?}"
            );
        }
    }

    #[test]
    fn test_task_list_hint_matches_sidebar_binding() {
        let hint = keymap::help_lines()
            .into_iter()
            .find(|hint| hint.ends_with("Toggle task list"))
            .expect("task list hint");
        let events = bound_hint_events(&hint);
        assert_eq!(events.len(), 1);
        assert!(matches!(events[0], Event::ToggleSidebar));
    }

    #[test]
    fn test_help_popup_fits_in_63_column_terminal() {
        let area = popup_area(Rect::new(0, 0, 63, 30));
        assert_eq!(area.width, 63);
        let inner_width = area.width.saturating_sub(4) as usize;
        for line in keymap::help_lines() {
            assert!(
                line.chars().count() <= inner_width,
                "help line clips in 63-column terminal ({} > {inner_width}): {line:?}",
                line.chars().count()
            );
        }
    }
}
