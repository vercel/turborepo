use ratatui::{
    Frame,
    layout::{Constraint, Layout},
    widgets::Clear,
};

use super::{
    app::App,
    log_panel,
    pane::TerminalPane,
    popup::{popup, popup_area},
    table::TaskTable,
};

pub(super) fn view<W>(app: &mut App<W>, f: &mut Frame) {
    let cols = app.size.rendered_pane_cols();
    let horizontal = if app.preferences.is_task_list_visible() {
        Layout::horizontal([Constraint::Fill(1), Constraint::Length(cols)])
    } else {
        // When sidebar is hidden, let the pane fill the entire width
        Layout::horizontal([Constraint::Max(0), Constraint::Fill(1)])
    };
    let [table, pane] = horizontal.areas(f.area());

    let table_to_render = TaskTable::new(&app.tasks, &app.section_focus);
    if app.task_list_scroll_detached {
        let offset = app.task_list_scroll.offset();
        let visible_rows = usize::from(app.size.task_list_visible_task_rows());
        let selected = app
            .task_list_scroll
            .selected()
            .filter(|selected| (offset..offset.saturating_add(visible_rows)).contains(selected));
        let mut render_state = app.task_list_scroll.with_selected(selected);
        f.render_stateful_widget(&table_to_render, table, &mut render_state);
        *app.task_list_scroll.offset_mut() = render_state.offset();
    } else {
        f.render_stateful_widget(&table_to_render, table, &mut app.task_list_scroll);
    }

    if let Ok(active_task) = app.active_task() {
        let active_task = active_task.to_string();
        let show_copied_notice = app.clipboard_notice_expiry.is_some();
        if let Some(entry) = app.tasks.get_mut(&active_task) {
            let mut pane_to_render = TerminalPane::new(
                entry.output_mut(),
                &active_task,
                &app.section_focus,
                app.preferences.is_task_list_visible(),
                show_copied_notice,
            );
            f.render_widget(&mut pane_to_render, pane);
        }
    }

    if app.showing_help_popup {
        let area = popup_area(*f.buffer_mut().area());
        let area = area.intersection(*f.buffer_mut().area());
        f.render_widget(Clear, area);
        f.render_widget(popup(area), area);
    }

    if app.showing_log_panel {
        log_panel::render_log_panel(f, &app.log_events);
    }
}
