use std::{io::Write, mem, time::Duration};

use ratatui::widgets::TableState;
use tokio::time::Instant;
use tracing::{debug, trace};
use turborepo_log::{CacheOutcome, LogSink};
use turborepo_ui::TerminalSink;

use super::{
    Error, InputOptions, SizeInfo,
    event::{Direction, OutputLogs, PaneSize, TaskResult},
    preferences::PreferenceLoader,
    scroll::ScrollMomentum,
    search::SearchResults,
    task::Tasks,
    term_output::TerminalOutput,
};

const SELECTION_AUTOSCROLL_INTERVAL: Duration = Duration::from_millis(50);
/// How long the pane footer shows "Copied to clipboard" after a copy.
const CLIPBOARD_NOTICE_DURATION: Duration = Duration::from_secs(2);

#[derive(Debug, Clone)]
pub enum LayoutSections {
    Pane,
    TaskList,
    Search {
        previous_selection: String,
        results: SearchResults,
    },
    SearchLocked {
        results: SearchResults,
    },
}

pub(crate) struct App<W> {
    pub(super) size: SizeInfo,
    /// One entry per task, keyed by task name.
    pub(super) tasks: Tasks<W>,
    /// The task the user pinned, or `None` while the top of the list stays
    /// selected.
    selected_task: Option<String>,
    pub(super) section_focus: LayoutSections,
    pub(super) task_list_scroll: TableState,
    pub(super) task_list_scroll_detached: bool,
    pub(super) showing_help_popup: bool,
    pub(super) showing_log_panel: bool,
    pub(super) log_events: Vec<turborepo_log::LogEvent>,
    pub(super) done: bool,
    pub(super) preferences: PreferenceLoader,
    log_scroll_momentum: ScrollMomentum,
    task_list_scroll_momentum: ScrollMomentum,
    /// While set, the pane footer shows "Copied to clipboard". Cleared once
    /// the deadline passes.
    pub(super) clipboard_notice_expiry: Option<Instant>,
    /// The task whose pane has a live selection drag.
    pub(super) selection_drag_task: Option<String>,
    pub(super) selection_autoscroll: Option<SelectionAutoscroll>,
}

#[derive(Clone)]
pub(crate) struct SelectionAutoscroll {
    task: String,
    direction: Direction,
    row: u16,
    column: u16,
    pub(super) next_scroll_at: Instant,
}

impl<W> App<W> {
    pub(crate) fn new(
        rows: u16,
        cols: u16,
        tasks: Vec<String>,
        preferences: PreferenceLoader,
        scrollback_len: u64,
    ) -> Result<Self, Error> {
        debug!("tasks: {tasks:?}");
        let size = SizeInfo::new(rows, cols, tasks.iter().map(|s| s.as_str()));
        let pane_rows = size.pane_rows();
        let pane_cols = size.pane_cols_with_sidebar(preferences.is_task_list_visible());
        let tasks = Tasks::new(pane_rows, pane_cols, tasks, scrollback_len)?;

        // Attempt to load the previous selection. Only a task that is still in
        // the list can be selected.
        let selected_task = preferences
            .active_task()
            .filter(|active_task| tasks.contains(active_task))
            .map(str::to_owned);
        let selected_index = selected_task
            .as_deref()
            .and_then(|active_task| tasks.index_of(active_task))
            .unwrap_or(0);

        Ok(Self {
            size,
            tasks,
            selected_task,
            done: false,
            section_focus: LayoutSections::TaskList,
            task_list_scroll: TableState::default().with_selected(selected_index),
            task_list_scroll_detached: false,
            showing_help_popup: false,
            preferences,
            log_scroll_momentum: ScrollMomentum::new(),
            task_list_scroll_momentum: ScrollMomentum::new(),
            log_events: Vec::new(),
            showing_log_panel: false,
            clipboard_notice_expiry: None,
            selection_drag_task: None,
            selection_autoscroll: None,
        })
    }

    #[cfg(test)]
    pub(super) fn new_for_test(
        rows: u16,
        cols: u16,
        tasks: Vec<String>,
        preferences: PreferenceLoader,
        scrollback_len: u64,
    ) -> Self {
        Self::new(rows, cols, tasks, preferences, scrollback_len).expect("failed to initialize app")
    }

    #[cfg(test)]
    pub(super) fn is_focusing_pane(&self) -> bool {
        match self.section_focus {
            LayoutSections::Pane => true,
            LayoutSections::TaskList
            | LayoutSections::Search { .. }
            | LayoutSections::SearchLocked { .. } => false,
        }
    }

    pub(crate) fn active_task(&self) -> Result<&str, Error> {
        self.tasks.name_at(self.selected_index())
    }

    /// Where the selected task sits in the list. Zero when the user has not
    /// pinned one, so the top of the list stays selected.
    fn selected_index(&self) -> usize {
        self.selected_task
            .as_deref()
            .and_then(|active_task| self.tasks.index_of(active_task))
            .unwrap_or(0)
    }

    fn is_task_selection_pinned(&self) -> bool {
        self.selected_task
            .as_deref()
            .is_some_and(|active_task| self.tasks.contains(active_task))
    }

    /// Stay on the selected task when the list reorders under it, without
    /// snapping an independently scrolled task-list viewport back.
    pub(crate) fn pin_selection(&mut self) {
        if let Ok(active_task) = self.active_task() {
            self.selected_task = Some(active_task.to_owned());
            self.task_list_scroll.select(Some(self.selected_index()));
        }
    }

    /// Point the list's highlight at the selected task.
    fn sync_selection(&mut self) {
        let index = self.selected_index();
        self.task_list_scroll.select(Some(index));
        self.reattach_task_list_scroll();
    }

    pub(super) fn input_options(&self) -> Result<InputOptions<'_>, Error> {
        let task = self.get_full_task()?;
        Ok(InputOptions {
            focus: &self.section_focus,
            has_selection: task.has_selection(),
            is_selecting: task.is_selecting(),
            is_help_popup_open: self.showing_help_popup,
            is_log_panel_open: self.showing_log_panel,
        })
    }

    /// The size of the pane, which a task's pseudoterminal is resized to.
    pub(super) fn pane_size(&self) -> PaneSize {
        PaneSize {
            rows: self.size.pane_rows(),
            cols: self
                .size
                .pane_cols_with_sidebar(self.preferences.is_task_list_visible()),
        }
    }

    /// The size a task's terminal output is created at.
    fn output_size(&self) -> (u16, u16) {
        let size = self.pane_size();
        (size.rows, size.cols)
    }

    /// Match every task's terminal output to the pane's current size.
    fn resize_task_outputs(&mut self) {
        let (rows, cols) = self.output_size();
        self.tasks.resize(rows, cols);
    }

    pub(super) fn update_sidebar_toggle(&mut self) {
        self.cancel_selection_drag();
        let value = !self.preferences.is_task_list_visible();
        self.preferences.set_is_task_list_visible(Some(value));
        self.resize_task_outputs();
    }

    pub(super) fn update_task_selection_pinned_state(&mut self) -> Result<(), Error> {
        // Preferences assume a pinned state when there is an active task.
        // This `None` creates "un-pinned-ness" on the next TUI startup.
        self.preferences.set_active_task(None);
        Ok(())
    }

    pub(crate) fn get_full_task(&self) -> Result<&TerminalOutput<W>, Error> {
        let active_task = self.active_task()?;
        self.tasks
            .get(active_task)
            .map(|entry| entry.output())
            .ok_or_else(|| Error::TaskNotFound {
                name: active_task.to_owned(),
            })
    }

    pub(crate) fn get_full_task_mut(&mut self) -> Result<&mut TerminalOutput<W>, Error> {
        // Clippy is wrong here, we need this to avoid a borrow checker error
        #[allow(clippy::unnecessary_to_owned)]
        let active_task = self.active_task()?.to_owned();
        self.tasks
            .get_mut(&active_task)
            .map(|entry| entry.output_mut())
            .ok_or(Error::TaskNotFound { name: active_task })
    }

    pub(crate) fn cancel_selection_drag(&mut self) {
        self.selection_autoscroll = None;
        if let Some(task_name) = self.selection_drag_task.take()
            && let Some(entry) = self.tasks.get_mut(&task_name)
        {
            entry.output_mut().cancel_selection_drag();
        }
    }

    fn cancel_selection_drag_if_task_changed(&mut self) {
        let task_changed = self
            .selection_drag_task
            .as_deref()
            .is_some_and(|task_name| self.active_task().ok() != Some(task_name));
        if task_changed {
            self.cancel_selection_drag();
        }
    }

    fn persist_active_task(&mut self) -> Result<(), Error> {
        let active_task = self.active_task()?;
        self.preferences.set_active_task(
            self.is_task_selection_pinned()
                .then(|| active_task.to_owned()),
        );
        Ok(())
    }

    /// Navigate to the next matching task in locked search mode, with
    /// wrap-around
    fn next_matching_task(&mut self, results: SearchResults) {
        let next_task = results
            .first_match(
                self.tasks
                    .names_in_displayed_order()
                    .skip(self.selected_index() + 1),
            )
            .or_else(|| {
                // Wrap around to first match
                results.first_match(self.tasks.names_in_displayed_order())
            })
            .map(str::to_owned);

        if let Some(task) = next_task
            && let Some(index) = self.tasks.index_of(&task)
        {
            // Safe to ignore error as we're in a navigation flow
            let _ = self.select_task_at(index);
        }
    }

    /// Navigate to the previous matching task in locked search mode, with
    /// wrap-around
    fn previous_matching_task(&mut self, results: SearchResults) {
        let num_rows = self.tasks.len();
        let prev_task = results
            .first_match(
                self.tasks
                    .names_in_displayed_order()
                    .rev()
                    .skip(num_rows - self.selected_index()),
            )
            .or_else(|| {
                // Wrap around to last match
                results.first_match(self.tasks.names_in_displayed_order().rev())
            })
            .map(str::to_owned);

        if let Some(task) = prev_task
            && let Some(index) = self.tasks.index_of(&task)
        {
            // Safe to ignore error as we're in a navigation flow
            let _ = self.select_task_at(index);
        }
    }

    fn select_task_at(&mut self, index: usize) -> Result<(), Error> {
        let task_name = self.tasks.name_at(index)?.to_owned();
        self.selected_task = Some(task_name);
        self.sync_selection();
        Ok(())
    }

    #[tracing::instrument(skip(self))]
    pub(crate) fn next(&mut self) {
        let num_rows = self.tasks.len();
        if num_rows == 0 {
            return;
        }

        if let LayoutSections::SearchLocked { results } = &self.section_focus {
            self.next_matching_task(results.clone());
        } else {
            self.select_task_at((self.selected_index() + 1) % num_rows)
                .ok();
        }

        self.cancel_selection_drag_if_task_changed();
        self.persist_active_task().ok();
    }

    #[tracing::instrument(skip(self))]
    pub(crate) fn previous(&mut self) {
        let num_rows = self.tasks.len();
        if num_rows == 0 {
            return;
        }

        if let LayoutSections::SearchLocked { results } = &self.section_focus {
            self.previous_matching_task(results.clone());
        } else {
            self.select_task_at(self.selected_index().checked_sub(1).unwrap_or(num_rows - 1))
                .ok();
        }

        self.cancel_selection_drag_if_task_changed();
        self.persist_active_task().ok();
    }

    fn scroll_task_list(&mut self, direction: Direction) -> Result<(), Error> {
        let lines = self.task_list_scroll_momentum.on_scroll_event(direction);
        let visible_rows = usize::from(self.size.task_list_visible_task_rows());
        let max_offset = self.tasks.len().saturating_sub(visible_rows);
        let offset = match direction {
            Direction::Down => self
                .task_list_scroll
                .offset()
                .saturating_add(lines)
                .min(max_offset),
            Direction::Up => self.task_list_scroll.offset().saturating_sub(lines),
        };
        *self.task_list_scroll.offset_mut() = offset;
        self.task_list_scroll_detached = true;
        Ok(())
    }

    fn reattach_task_list_scroll(&mut self) {
        self.task_list_scroll_detached = false;
        self.task_list_scroll_momentum.reset();
    }

    #[tracing::instrument(skip_all)]
    pub(crate) fn scroll_terminal_output(
        &mut self,
        direction: Direction,
        use_momentum: bool,
    ) -> Result<(), Error> {
        let lines = if use_momentum {
            self.log_scroll_momentum.on_scroll_event(direction)
        } else {
            self.log_scroll_momentum.reset();
            1
        };

        if lines > 0 {
            self.get_full_task_mut()?.scroll_by(direction, lines)?;
        }
        Ok(())
    }

    pub(crate) fn scroll_terminal_output_by_page(
        &mut self,
        direction: Direction,
    ) -> Result<(), Error> {
        self.log_scroll_momentum.reset();
        let pane_rows = self.size.pane_rows();
        let task = self.get_full_task_mut()?;
        // Scroll by the height of the terminal pane
        task.scroll_by(direction, usize::from(pane_rows))?;

        Ok(())
    }

    pub(crate) fn enter_search(&mut self) -> Result<(), Error> {
        self.cancel_selection_drag();
        // Ensure task list is visible when searching
        if !self.preferences.is_task_list_visible() {
            self.preferences.set_is_task_list_visible(Some(true));
        }

        self.section_focus = LayoutSections::Search {
            previous_selection: self.active_task()?.to_string(),
            results: SearchResults::new(self.tasks.names_in_displayed_order()),
        };
        // We set scroll as we want to keep the current selection
        self.pin_selection();
        Ok(())
    }

    pub(crate) fn exit_search(&mut self, restore_scroll: bool) {
        self.cancel_selection_drag();
        let mut prev_focus = LayoutSections::TaskList;
        mem::swap(&mut self.section_focus, &mut prev_focus);
        match prev_focus {
            LayoutSections::Search {
                previous_selection, ..
            } if restore_scroll && self.select_task(&previous_selection).is_err() =>
            // If the task that was selected is no longer in the task list we reset
            // scrolling.
            {
                self.reset_scroll()
            }
            _ => {}
        }
    }

    pub(crate) fn lock_search(&mut self) {
        self.cancel_selection_drag();
        if let LayoutSections::Search { results, .. } = &self.section_focus {
            self.section_focus = LayoutSections::SearchLocked {
                results: results.clone(),
            };
        }
    }

    pub(crate) fn search_scroll(&mut self, direction: Direction) -> Result<(), Error> {
        self.cancel_selection_drag();
        let LayoutSections::Search { results, .. } = &self.section_focus else {
            debug!("scrolling search while not searching");
            return Ok(());
        };
        let results = results.clone();

        match direction {
            Direction::Down => self.next_matching_task(results),
            Direction::Up => self.previous_matching_task(results),
        }

        Ok(())
    }

    pub(crate) fn search_enter_char(&mut self, c: char) -> Result<(), Error> {
        self.cancel_selection_drag();
        let LayoutSections::Search { results, .. } = &mut self.section_focus else {
            debug!("modifying search query while not searching");
            return Ok(());
        };
        results.modify_query(|s| s.push(c));
        self.update_search_results();
        Ok(())
    }

    pub(crate) fn search_remove_char(&mut self) -> Result<(), Error> {
        self.cancel_selection_drag();
        let LayoutSections::Search { results, .. } = &mut self.section_focus else {
            debug!("modified search query while not searching");
            return Ok(());
        };
        let mut query_was_empty = false;
        results.modify_query(|s| {
            query_was_empty = s.pop().is_none();
        });
        if query_was_empty {
            self.exit_search(true);
        } else {
            self.update_search_results();
        }
        Ok(())
    }

    fn update_search_results(&mut self) {
        let LayoutSections::Search { results, .. } = &self.section_focus else {
            return;
        };

        // if currently selected task is in results stay on it
        // if not we go forward looking for a task in results
        if let Some(result) = results
            .first_match(
                self.tasks
                    .names_in_displayed_order()
                    .skip(self.selected_index()),
            )
            .or_else(|| results.first_match(self.tasks.names_in_displayed_order()))
        {
            self.selected_task = Some(result.to_owned());
            self.sync_selection();
            self.cancel_selection_drag_if_task_changed();
        }
    }

    /// Rebuild the search's task list after the list changed.
    fn update_search_tasks(&mut self) {
        match &mut self.section_focus {
            LayoutSections::Search { results, .. }
            | LayoutSections::SearchLocked { results, .. } => {
                results.update_tasks(self.tasks.names_in_displayed_order());
            }
            _ => {}
        }
    }

    /// Mark the given task as started. A task that is already running stays
    /// running, and a finished task starts again, as it does when a watch run
    /// starts a task that completed in an earlier run.
    #[tracing::instrument(skip(self, output_logs))]
    pub(crate) fn start_task(&mut self, task: &str, output_logs: OutputLogs) -> Result<(), Error> {
        debug!("starting {task}");
        // Name of currently highlighted task.
        // We will use this after the order switches.
        let highlighted_task = self.active_task()?.to_string();

        self.tasks.start(task, output_logs)?;

        // If user hasn't interacted, keep highlighting top-most task in list.
        self.select_task(&highlighted_task)?;

        Ok(())
    }

    /// Mark the given task as finished.
    ///
    /// A task is only marked as started once its process actually spawns,
    /// so cache hits legitimately finish straight from the planned state —
    /// they never ran.
    #[tracing::instrument(skip(self, result))]
    pub(crate) fn finish_task(&mut self, task: &str, result: TaskResult) -> Result<(), Error> {
        debug!("finishing task {task}");
        // Name of currently highlighted task.
        // We will use this after the order switches.
        let highlighted_task = self.active_task()?.to_string();

        self.tasks.finish(task, result)?;

        // Find the highlighted task from before the list movement in the new list.
        self.select_task(&highlighted_task)?;

        Ok(())
    }

    pub(crate) fn has_stdin(&self) -> Result<bool, Error> {
        if let Some(entry) = self.tasks.get(self.active_task()?) {
            Ok(entry.output().stdin.is_some())
        } else {
            Ok(false)
        }
    }

    pub(crate) fn interact(&mut self) -> Result<(), Error> {
        if matches!(self.section_focus, LayoutSections::Pane) {
            self.section_focus = LayoutSections::TaskList
        } else if self.has_stdin()? {
            self.section_focus = LayoutSections::Pane;
        }
        Ok(())
    }

    #[tracing::instrument(skip(self))]
    pub(crate) fn update_tasks(&mut self, tasks: Vec<String>) -> Result<(), Error> {
        if tasks.is_empty() {
            debug!("got request to update task list to empty list, ignoring request");
            return Ok(());
        }
        debug!("updating task list: {tasks:?}");
        let (rows, cols) = self.output_size();
        self.tasks.replace(tasks, rows, cols)?;

        // The task the user pinned may have been removed: go back to the top of
        // the list then.
        if self.selected_task.is_some() && !self.is_task_selection_pinned() {
            trace!("selected task was removed from list");
            self.reset_scroll();
        }
        self.sync_selection();
        self.update_search_tasks();
        self.update_search_results();

        Ok(())
    }

    #[tracing::instrument(skip(self))]
    pub(crate) fn restart_tasks(&mut self, tasks: Vec<String>) -> Result<(), Error> {
        debug!("tasks to reset: {tasks:?}");
        let highlighted_task = self.active_task()?.to_owned();
        let (rows, cols) = self.output_size();
        self.tasks
            .restart(tasks.iter().map(String::as_str), rows, cols)?;

        self.update_search_tasks();

        if self.select_task(&highlighted_task).is_err() {
            debug!("was unable to find {highlighted_task} after restart");
            self.reset_scroll();
        }

        Ok(())
    }

    /// Persist all task output after closing the TUI
    pub(crate) fn persist_tasks(&mut self) -> std::io::Result<()> {
        for task_name in self.tasks.started_names() {
            if let Some(entry) = self.tasks.get(&task_name) {
                entry.output().persist_screen(&task_name)?;
            }
        }
        Ok(())
    }

    /// Write the run summary (Tasks/Cached/Time) to stdout after TUI cleanup.
    ///
    /// These events were emitted by `ExecutionSummary::print()` while the TUI
    /// owned the screen. They're already stored in `self.log_events` with ANSI
    /// color codes baked in — we just need to replay the `Subsystem::Summary`
    /// subset to the terminal now that we've left the alternate screen.
    pub(crate) fn persist_summary(&self) -> std::io::Result<()> {
        let mut stdout = turborepo_stdio::stdout().lock();
        for event in &self.log_events {
            if event.source() == &turborepo_log::Source::turbo(turborepo_log::Subsystem::Summary) {
                stdout.write_all(event.message().as_bytes())?;
                stdout.write_all(b"\r\n")?;
            }
        }
        Ok(())
    }

    /// Replay each started task's buffered output through the sink so that
    /// switching from the TUI to streamed logs shows the history that was
    /// printed while the TUI owned the screen, not just output from the
    /// moment of the switch onward.
    ///
    /// Tasks are replayed in displayed order. When `filter` is `Some`, only
    /// that task is replayed; other tasks are skipped entirely so their
    /// watermarks don't advance for output that never reached the screen.
    /// `filter` must match the sink's active stream filter, otherwise the
    /// sink would drop bytes the watermark records as emitted.
    ///
    /// Each task's watermark tracks how many bytes have already been emitted to
    /// the sink, so repeated TUI<->stream toggles only backfill the output
    /// produced since the previous excursion rather than re-printing the whole
    /// history each time. If a task's buffer shrinks (e.g. logs were cleared)
    /// the watermark resets and the remaining output is replayed in full.
    pub(crate) fn replay_to_sink(&mut self, sink: &TerminalSink, filter: Option<&str>) {
        for task_name in self.tasks.started_names() {
            if filter.is_some_and(|selected| selected != task_name) {
                continue;
            }
            let Some(entry) = self.tasks.get_mut(&task_name) else {
                continue;
            };
            let total = entry.output().output_len();
            let already = replay_offset(entry.replayed(), total);

            if already >= total {
                entry.set_replayed(total);
                continue;
            }
            let pending = entry.output_mut().read_output_from(already);
            entry.set_replayed(total);

            sink.task_output(&task_name, turborepo_log::OutputChannel::Stdout, &pending);
        }
    }

    #[tracing::instrument(skip(self))]
    pub(crate) fn set_status(
        &mut self,
        task: String,
        status: String,
        result: CacheOutcome,
        output_logs: OutputLogs,
    ) -> Result<(), Error> {
        let entry = self
            .tasks
            .get_mut(&task)
            .ok_or_else(|| Error::TaskNotFound {
                name: task.to_owned(),
            })?;
        let output = entry.output_mut();
        output.status = Some(status);
        output.cache_result = Some(result);
        // Cache hits finish without ever starting, so `StartTask` cannot be
        // relied on to deliver the output verbosity before persistence.
        output.output_logs = Some(output_logs);
        Ok(())
    }

    pub(crate) fn handle_mouse(
        &mut self,
        event: crossterm::event::MouseEvent,
    ) -> Result<(), Error> {
        self.handle_mouse_at(event, Instant::now())
    }

    fn handle_mouse_at(
        &mut self,
        mut event: crossterm::event::MouseEvent,
        now: Instant,
    ) -> Result<(), Error> {
        let has_sidebar = self.preferences.is_task_list_visible();
        let table_width = if has_sidebar {
            self.size.task_list_width()
        } else {
            0
        };
        let scroll_direction = match event.kind {
            crossterm::event::MouseEventKind::ScrollDown => Some(Direction::Down),
            crossterm::event::MouseEventKind::ScrollUp => Some(Direction::Up),
            _ => None,
        };
        if let Some(direction) = scroll_direction {
            if event.column < table_width {
                self.scroll_task_list(direction)?;
            } else {
                self.pin_selection();
                self.scroll_terminal_output(direction, true)?;
            }
            return Ok(());
        }

        let is_selection_down = matches!(
            event.kind,
            crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left)
        );
        let is_selection_drag = matches!(
            event.kind,
            crossterm::event::MouseEventKind::Drag(crossterm::event::MouseButton::Left)
        );

        if is_selection_down {
            self.cancel_selection_drag();
        }

        // Releasing the left button ends a selection wherever the cursor is,
        // so handle it before any hit-testing. Whatever was selected gets
        // copied to the clipboard automatically.
        if matches!(
            event.kind,
            crossterm::event::MouseEventKind::Up(crossterm::event::MouseButton::Left)
        ) {
            let shift_held = event
                .modifiers
                .contains(crossterm::event::KeyModifiers::SHIFT);
            let drag_task_is_active = self
                .selection_drag_task
                .as_deref()
                .is_some_and(|task_name| self.active_task().ok() == Some(task_name));
            if !drag_task_is_active {
                self.cancel_selection_drag();
                return Ok(());
            }
            let should_copy = {
                let task = self.get_full_task_mut()?;
                let was_selecting = task.is_selecting();
                task.handle_mouse(event)?;
                was_selecting && task.has_selection() && !shift_held
            };
            self.selection_drag_task = None;
            self.selection_autoscroll = None;
            // Shift prevents the automatic copy, leaving the selection in
            // place so the user can still copy it with `c` or dismiss it by
            // clicking.
            if should_copy {
                self.copy_selection()?;
            }
            return Ok(());
        }

        // A hover event can only arrive while the button is up, so if a drag
        // is still live we missed the release (the terminal swallowed the
        // shifted mouse events). End the drag and keep the selection, the
        // same outcome as an observed shift-release.
        if matches!(event.kind, crossterm::event::MouseEventKind::Moved) {
            if self
                .selection_drag_task
                .as_deref()
                .is_some_and(|task_name| self.active_task().ok() == Some(task_name))
            {
                self.get_full_task_mut()?.handle_mouse(event)?;
            }
            self.cancel_selection_drag();
            return Ok(());
        }

        if is_selection_drag {
            let drag_task_is_active = self
                .selection_drag_task
                .as_deref()
                .is_some_and(|task_name| self.active_task().ok() == Some(task_name));
            if !drag_task_is_active {
                self.cancel_selection_drag();
                return Ok(());
            }
        }

        let pane_left_padding = self.size.pane_left_padding_with_sidebar(has_sidebar);
        let pane_rows = self.size.pane_rows();
        debug!("original mouse event: {event:?}, table_width: {table_width}");
        // Mouse-down events must start in the content. Drags may reach the pane titles
        // to scroll.
        if event.column >= table_width && (event.row > 0 || is_selection_drag) {
            let selection_scroll = if is_selection_drag && event.row == 0 {
                Some(Direction::Up)
            } else if is_selection_drag && event.row > pane_rows {
                Some(Direction::Down)
            } else {
                None
            };
            event.row = event.row.saturating_sub(1).min(pane_rows.saturating_sub(1));
            // Subtract the width of the table and the pane's link-safe left padding.
            event.column = event
                .column
                .saturating_sub(table_width.saturating_add(pane_left_padding));
            debug!("translated mouse event: {event:?}");

            let task_name = self.active_task()?.to_owned();
            let task = self.get_full_task_mut()?;
            task.handle_mouse_with_scroll(event, selection_scroll)?;
            if is_selection_down && task.is_selecting() {
                self.selection_drag_task = Some(task_name.clone());
            }
            self.selection_autoscroll = selection_scroll.map(|direction| SelectionAutoscroll {
                task: task_name,
                direction,
                row: event.row,
                column: event.column,
                next_scroll_at: now + SELECTION_AUTOSCROLL_INTERVAL,
            });
        } else if is_selection_drag {
            self.selection_autoscroll = None;
        } else if event.column < table_width
            && matches!(
                event.kind,
                crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left)
            )
        {
            self.handle_task_list_click(event.row);
        }

        Ok(())
    }

    pub(super) fn tick_selection_autoscroll(&mut self, now: Instant) -> Result<bool, Error> {
        let Some(mut selection_autoscroll) = self.selection_autoscroll.take() else {
            return Ok(false);
        };
        let is_active_task = self.active_task()? == selection_autoscroll.task;

        if !is_active_task {
            self.cancel_selection_drag();
            return Ok(false);
        }

        if now < selection_autoscroll.next_scroll_at {
            self.selection_autoscroll = Some(selection_autoscroll);
            return Ok(false);
        }

        self.get_full_task_mut()?.continue_selection_drag(
            selection_autoscroll.direction,
            selection_autoscroll.row,
            selection_autoscroll.column,
        )?;
        selection_autoscroll.next_scroll_at = now + SELECTION_AUTOSCROLL_INTERVAL;
        self.selection_autoscroll = Some(selection_autoscroll);
        Ok(true)
    }

    /// Selects the task whose row in the task list was clicked. Clicks on the
    /// header, the key-binds footer, or empty space below the last task leave
    /// the selection unchanged.
    fn handle_task_list_click(&mut self, clicked_row: u16) {
        // Row 0 is the table header.
        let Some(row_in_list) = clicked_row.checked_sub(1) else {
            return;
        };
        if row_in_list >= self.size.task_list_visible_task_rows() {
            return;
        }
        // The table scrolls when tasks overflow the screen, so translate the
        // clicked row into an index in the full task list.
        let index = self.task_list_scroll.offset() + usize::from(row_in_list);
        if index >= self.tasks.len() {
            return;
        }
        self.select_task_at(index).ok();
        self.persist_active_task().ok();
    }

    pub(crate) fn copy_selection(&mut self) -> Result<(), Error> {
        self.cancel_selection_drag();
        let task = self.get_full_task_mut()?;
        let Some(text) = task.copy_selection() else {
            return Ok(());
        };
        super::copy_to_clipboard(&text);
        // The selection has served its purpose; drop the highlight.
        task.clear_selection()?;
        self.clipboard_notice_expiry = Some(Instant::now() + CLIPBOARD_NOTICE_DURATION);
        Ok(())
    }

    /// Clears the "Copied to clipboard" notice once it has been shown long
    /// enough. Returns true if the notice was just cleared, meaning the
    /// footer needs a rerender.
    pub(super) fn clear_expired_clipboard_notice(&mut self) -> bool {
        if self
            .clipboard_notice_expiry
            .is_some_and(|deadline| deadline <= Instant::now())
        {
            self.clipboard_notice_expiry = None;
            return true;
        }
        false
    }

    fn select_task(&mut self, task_name: &str) -> Result<(), Error> {
        if !self.is_task_selection_pinned() {
            self.cancel_selection_drag_if_task_changed();
            return Ok(());
        }

        if !self.tasks.contains(task_name) {
            return Err(Error::TaskNotFound {
                name: task_name.to_owned(),
            });
        }
        self.selected_task = Some(task_name.to_owned());
        self.sync_selection();
        self.cancel_selection_drag_if_task_changed();

        Ok(())
    }

    /// Resets scroll state
    pub(crate) fn reset_scroll(&mut self) {
        self.selected_task = None;
        self.task_list_scroll.select(Some(0));
        self.reattach_task_list_scroll();
        self.cancel_selection_drag_if_task_changed();
    }

    pub(crate) fn resize(&mut self, rows: u16, cols: u16) {
        self.cancel_selection_drag();
        self.size.resize(rows, cols);
        self.resize_task_outputs();
    }

    pub(crate) fn jump_to_logs_top(&mut self) -> Result<(), Error> {
        self.log_scroll_momentum.reset();
        let task = self.get_full_task_mut()?;
        task.scroll_to_top()?;
        Ok(())
    }

    pub(crate) fn jump_to_logs_bottom(&mut self) -> Result<(), Error> {
        self.log_scroll_momentum.reset();
        let task = self.get_full_task_mut()?;
        task.scroll_to_bottom()?;
        Ok(())
    }

    pub(crate) fn clear_task_logs(&mut self) -> Result<(), Error> {
        self.cancel_selection_drag();
        let task = self.get_full_task_mut()?;
        task.clear_logs();
        Ok(())
    }
}

impl<W: Write> App<W> {
    /// Insert a stdin to be associated with a task
    pub(crate) fn insert_stdin(&mut self, task: &str, stdin: Option<W>) -> Result<(), Error> {
        let entry = self
            .tasks
            .get_mut(task)
            .ok_or_else(|| Error::TaskNotFound {
                name: task.to_owned(),
            })?;
        entry.output_mut().stdin = stdin;
        Ok(())
    }

    #[tracing::instrument(skip_all)]
    pub(crate) fn forward_input(&mut self, bytes: &[u8]) -> Result<(), Error> {
        if matches!(self.section_focus, LayoutSections::Pane) {
            let task_output = self.get_full_task_mut()?;
            if let Some(stdin) = &mut task_output.stdin {
                stdin.write_all(bytes).map_err(|e| Error::Stdin {
                    name: self
                        .active_task()
                        .unwrap_or("<unable to retrieve task name>")
                        .to_owned(),
                    e,
                })?;
            }
            Ok(())
        } else {
            Ok(())
        }
    }

    #[tracing::instrument(skip(self, output))]
    pub(crate) fn process_output(&mut self, task: &str, output: &[u8]) -> Result<(), Error> {
        let entry = self
            .tasks
            .get_mut(task)
            .ok_or_else(|| Error::TaskNotFound {
                name: task.to_owned(),
            })?;
        entry.output_mut().process(output);
        Ok(())
    }
}

#[cfg(test)]
pub(super) fn mouse_event(
    kind: crossterm::event::MouseEventKind,
    row: u16,
    column: u16,
) -> crossterm::event::MouseEvent {
    crossterm::event::MouseEvent {
        kind,
        column,
        row,
        modifiers: crossterm::event::KeyModifiers::empty(),
    }
}

/// Determine where to resume replaying a task's buffered output, given the
/// byte count emitted on a previous excursion (`previous`) and the task's
/// current buffer length (`len`).
///
/// Returns `previous` when the buffer has only grown, so repeated toggles
/// backfill only the new output. Returns `0` when the buffer shrank below the
/// watermark (e.g. logs were cleared), so the remaining output replays in
/// full.
fn replay_offset(previous: usize, len: usize) -> usize {
    if previous <= len { previous } else { 0 }
}

#[cfg(test)]
mod test {
    use std::sync::Arc;

    use tempfile::tempdir;
    use tokio::time::Instant;
    use turbopath::AbsoluteSystemPathBuf;
    use turborepo_style::ColorConfig;

    use super::*;
    use crate::{event::CacheOutcome, task::TaskState};

    fn count<W>(app: &App<W>, matches: impl Fn(TaskState) -> bool) -> usize {
        app.tasks
            .displayed()
            .filter(|(_, state)| matches(*state))
            .count()
    }

    fn running<W>(app: &App<W>) -> usize {
        count(app, |state| matches!(state, TaskState::Running))
    }

    fn planned<W>(app: &App<W>) -> usize {
        count(app, |state| matches!(state, TaskState::Planned))
    }

    fn finished<W>(app: &App<W>) -> usize {
        count(app, |state| matches!(state, TaskState::Finished { .. }))
    }

    #[test]
    fn replay_offset_resumes_from_watermark_when_buffer_grows() {
        // No prior excursion: start from the beginning.
        assert_eq!(replay_offset(0, 10), 0);
        // Buffer grew past the watermark: resume from the watermark.
        assert_eq!(replay_offset(4, 10), 4);
        // Buffer unchanged: nothing new to replay.
        assert_eq!(replay_offset(10, 10), 10);
        // Buffer shrank (logs cleared): replay everything remaining.
        assert_eq!(replay_offset(10, 3), 0);
    }

    #[test]
    fn replay_to_sink_advances_watermark_for_started_tasks() -> Result<(), Error> {
        let repo_root_tmp = tempdir().map_err(|source| {
            crate::Error::Io(turbopath::IoError::new(
                "replay_to_sink_advances_watermark_for_started_tasks",
                source,
            ))
        })?;
        let repo_root = AbsoluteSystemPathBuf::try_from(repo_root_tmp.path())
            .expect("Failed to create AbsoluteSystemPathBuf");

        let mut app: App<Vec<u8>> = App::new_for_test(
            100,
            100,
            vec!["a".to_string(), "b".to_string()],
            PreferenceLoader::new(&repo_root),
            2048,
        );
        let sink = Arc::new(TerminalSink::with_writers(
            ColorConfig::new(true),
            false,
            false,
            std::io::sink(),
            std::io::sink(),
        ));
        app.start_task("a", OutputLogs::Full)?;
        app.process_output("a", b"hello\r\n")?;

        // First excursion replays all of task "a"'s output and records the
        // watermark. Task "b" hasn't started, so nothing of it was emitted.
        app.replay_to_sink(&sink, None);
        assert_eq!(app.tasks.get("a").map(|entry| entry.replayed()), Some(7));
        assert_eq!(app.tasks.get("b").map(|entry| entry.replayed()), Some(0));

        // More output arrives; the next excursion advances the watermark by
        // exactly the new bytes (no re-replay of the earlier history).
        app.process_output("a", b"world\r\n")?;
        app.replay_to_sink(&sink, None);
        assert_eq!(app.tasks.get("a").map(|entry| entry.replayed()), Some(14));

        // No new output: the watermark holds steady.
        app.replay_to_sink(&sink, None);
        assert_eq!(app.tasks.get("a").map(|entry| entry.replayed()), Some(14));

        Ok(())
    }

    #[test]
    fn single_task_replay_preserves_other_tasks_backlog() -> Result<(), Error> {
        let repo_root_tmp = tempdir().map_err(|source| {
            crate::Error::Io(turbopath::IoError::new(
                "single_task_replay_preserves_other_tasks_backlog",
                source,
            ))
        })?;
        let repo_root = AbsoluteSystemPathBuf::try_from(repo_root_tmp.path())
            .expect("Failed to create AbsoluteSystemPathBuf");

        let mut app: App<Vec<u8>> = App::new_for_test(
            100,
            100,
            vec!["a".to_string(), "b".to_string()],
            PreferenceLoader::new(&repo_root),
            2048,
        );
        let sink = Arc::new(TerminalSink::with_writers(
            ColorConfig::new(true),
            false,
            false,
            std::io::sink(),
            std::io::sink(),
        ));
        app.start_task("a", OutputLogs::Full)?;
        app.start_task("b", OutputLogs::Full)?;
        app.process_output("a", b"a-history\r\n")?;
        app.process_output("b", b"b-history\r\n")?;

        // Streaming only task "a" must not advance task "b"'s watermark:
        // "b"'s bytes never reached the screen.
        app.replay_to_sink(&sink, Some("a"));
        assert_eq!(app.tasks.get("a").map(|entry| entry.replayed()), Some(11));
        assert_eq!(app.tasks.get("b").map(|entry| entry.replayed()), Some(0));

        // A later stream-all excursion still replays task "b"'s full backlog.
        app.replay_to_sink(&sink, None);
        assert_eq!(app.tasks.get("b").map(|entry| entry.replayed()), Some(11));

        Ok(())
    }

    #[test]
    fn test_scroll() -> Result<(), Error> {
        let repo_root_tmp = tempdir()
            .map_err(|source| crate::Error::Io(turbopath::IoError::new("test_scroll", source)))?;
        let repo_root = AbsoluteSystemPathBuf::try_from(repo_root_tmp.path())
            .expect("Failed to create AbsoluteSystemPathBuf");

        let mut app: App<bool> = App::new_for_test(
            100,
            100,
            vec!["foo".to_string(), "bar".to_string(), "baz".to_string()],
            PreferenceLoader::new(&repo_root),
            2048,
        );
        assert_eq!(
            app.task_list_scroll.selected(),
            Some(0),
            "starts with first selection"
        );
        app.next();
        assert_eq!(
            app.task_list_scroll.selected(),
            Some(1),
            "scroll starts from 0 and goes to 1"
        );
        app.previous();
        assert_eq!(
            app.task_list_scroll.selected(),
            Some(0),
            "scroll stays in bounds"
        );
        app.next();
        app.next();
        assert_eq!(
            app.task_list_scroll.selected(),
            Some(2),
            "scroll moves forwards"
        );
        app.next();
        assert_eq!(app.task_list_scroll.selected(), Some(0), "scroll wraps");
        app.previous();
        assert_eq!(
            app.task_list_scroll.selected(),
            Some(2),
            "scroll stays in bounds"
        );
        Ok(())
    }

    #[test]
    fn test_selection_follows() -> Result<(), Error> {
        let repo_root_tmp = tempdir().map_err(|source| {
            crate::Error::Io(turbopath::IoError::new("test_selection_follows", source))
        })?;
        let repo_root = AbsoluteSystemPathBuf::try_from(repo_root_tmp.path())
            .expect("Failed to create AbsoluteSystemPathBuf");

        let mut app: App<bool> = App::new_for_test(
            100,
            100,
            vec!["a".to_string(), "b".to_string(), "c".to_string()],
            PreferenceLoader::new(&repo_root),
            2048,
        );
        app.next();
        assert_eq!(app.task_list_scroll.selected(), Some(1), "selected b");
        assert_eq!(app.active_task()?, "b", "selected b");
        app.start_task("b", OutputLogs::Full).unwrap();
        assert_eq!(app.task_list_scroll.selected(), Some(0), "b stays selected");
        assert_eq!(app.active_task()?, "b", "selected b");
        app.start_task("a", OutputLogs::Full).unwrap();
        assert_eq!(app.task_list_scroll.selected(), Some(0), "b stays selected");
        assert_eq!(app.active_task()?, "b", "selected b");
        app.finish_task("a", TaskResult::Success).unwrap();
        assert_eq!(app.task_list_scroll.selected(), Some(0), "b stays selected");
        assert_eq!(app.active_task()?, "b", "selected b");
        Ok(())
    }

    #[test]
    fn test_restart_task() -> Result<(), Error> {
        let repo_root_tmp = tempdir().map_err(|source| {
            crate::Error::Io(turbopath::IoError::new("test_restart_task", source))
        })?;
        let repo_root = AbsoluteSystemPathBuf::try_from(repo_root_tmp.path())
            .expect("Failed to create AbsoluteSystemPathBuf");

        let mut app: App<()> = App::new_for_test(
            100,
            100,
            vec!["a".to_string(), "b".to_string(), "c".to_string()],
            PreferenceLoader::new(&repo_root),
            2048,
        );
        app.next();
        app.next();
        // Start all tasks
        app.start_task("b", OutputLogs::Full)?;
        app.start_task("a", OutputLogs::Full)?;
        app.start_task("c", OutputLogs::Full)?;
        assert_eq!(app.tasks.name_at(0)?, "b", "b is on top (running)");
        app.finish_task("a", TaskResult::Success)?;
        assert_eq!(
            (app.tasks.name_at(2)?, app.tasks.name_at(0)?),
            ("a", "b"),
            "a is on bottom (done), b is second (running)"
        );

        app.finish_task("b", TaskResult::Success)?;
        assert_eq!(
            (app.tasks.name_at(1)?, app.tasks.name_at(2)?),
            ("a", "b"),
            "a is second (done), b is last (done)"
        );

        // Restart b
        app.restart_tasks(vec!["b".to_string()])?;
        app.start_task("b", OutputLogs::Full)?;
        assert_eq!(
            (app.tasks.name_at(1)?, app.tasks.name_at(0)?),
            ("b", "c"),
            "b is second (running), c is first (running)"
        );

        // Restart a
        app.restart_tasks(vec!["a".to_string()])?;
        app.start_task("a", OutputLogs::Full)?;
        assert_eq!(
            (
                app.tasks.name_at(0)?,
                app.tasks.name_at(1)?,
                app.tasks.name_at(2)?
            ),
            ("c", "b", "a"),
            "c is on top (running), b is second (running), a is third
        (running)"
        );
        Ok(())
    }

    #[test]
    fn test_selection_stable() -> Result<(), Error> {
        let repo_root_tmp = tempdir().map_err(|source| {
            crate::Error::Io(turbopath::IoError::new("test_selection_stable", source))
        })?;
        let repo_root = AbsoluteSystemPathBuf::try_from(repo_root_tmp.path())
            .expect("Failed to create AbsoluteSystemPathBuf");

        let mut app: App<bool> = App::new_for_test(
            100,
            100,
            vec!["a".to_string(), "b".to_string(), "c".to_string()],
            PreferenceLoader::new(&repo_root),
            2048,
        );
        app.next();
        app.next();
        assert_eq!(app.task_list_scroll.selected(), Some(2), "selected c");
        assert_eq!(app.tasks.name_at(2)?, "c", "selected c");
        // start c which moves it to "running" which is before "planned"
        app.start_task("c", OutputLogs::Full)?;
        assert_eq!(
            app.task_list_scroll.selected(),
            Some(0),
            "selection stays on c"
        );
        assert_eq!(app.tasks.name_at(0)?, "c", "selected c");
        app.start_task("a", OutputLogs::Full)?;
        assert_eq!(
            app.task_list_scroll.selected(),
            Some(0),
            "selection stays on c"
        );
        assert_eq!(app.tasks.name_at(0)?, "c", "selected c");
        // c
        // a
        // b <-
        app.next();
        app.next();
        assert_eq!(app.task_list_scroll.selected(), Some(2), "selected b");
        assert_eq!(app.tasks.name_at(2)?, "b", "selected b");
        app.finish_task("a", TaskResult::Success)?;
        assert_eq!(app.task_list_scroll.selected(), Some(1), "b stays selected");
        assert_eq!(app.tasks.name_at(1)?, "b", "selected b");
        // c <-
        // b
        // a
        app.previous();
        app.finish_task("c", TaskResult::Success)?;
        assert_eq!(app.task_list_scroll.selected(), Some(2), "c stays selected");
        assert_eq!(app.tasks.name_at(2)?, "c", "selected c");
        Ok(())
    }

    #[test]
    fn test_forward_stdin() -> Result<(), Error> {
        let repo_root_tmp = tempdir().map_err(|source| {
            crate::Error::Io(turbopath::IoError::new("test_forward_stdin", source))
        })?;
        let repo_root = AbsoluteSystemPathBuf::try_from(repo_root_tmp.path())
            .expect("Failed to create AbsoluteSystemPathBuf");

        let mut app: App<Vec<u8>> = App::new_for_test(
            100,
            100,
            vec!["a".to_string(), "b".to_string()],
            PreferenceLoader::new(&repo_root),
            2048,
        );
        app.next();
        assert_eq!(app.task_list_scroll.selected(), Some(1), "selected b");
        assert_eq!(app.tasks.name_at(1)?, "b", "selected b");
        // start c which moves it to "running" which is before "planned"
        app.start_task("a", OutputLogs::Full)?;
        app.start_task("b", OutputLogs::Full)?;
        app.insert_stdin("a", Some(Vec::new())).unwrap();
        app.insert_stdin("b", Some(Vec::new())).unwrap();

        // Interact and type "hello"
        app.interact()?;
        app.forward_input(b"hello!").unwrap();

        // Exit interaction and move up
        app.interact()?;
        app.previous();
        app.interact()?;
        app.forward_input(b"world").unwrap();

        assert_eq!(
            app.tasks
                .get("b")
                .unwrap()
                .output()
                .stdin
                .as_deref()
                .unwrap(),
            b"hello!"
        );
        assert_eq!(
            app.tasks
                .get("a")
                .unwrap()
                .output()
                .stdin
                .as_deref()
                .unwrap(),
            b"world"
        );
        Ok(())
    }

    #[test]
    fn test_interact() -> Result<(), Error> {
        let repo_root_tmp = tempdir()
            .map_err(|source| crate::Error::Io(turbopath::IoError::new("test_interact", source)))?;
        let repo_root = AbsoluteSystemPathBuf::try_from(repo_root_tmp.path())
            .expect("Failed to create AbsoluteSystemPathBuf");

        let mut app: App<Vec<u8>> = App::new_for_test(
            100,
            100,
            vec!["a".to_string(), "b".to_string()],
            PreferenceLoader::new(&repo_root),
            2048,
        );
        assert!(!app.is_focusing_pane(), "app starts focused on table");
        app.insert_stdin("a", Some(Vec::new()))?;

        app.interact()?;
        assert!(app.is_focusing_pane(), "can focus pane when task has stdin");

        app.interact()?;
        assert!(
            !app.is_focusing_pane(),
            "interact changes focus to table if focused on pane"
        );

        app.next();
        assert!(!app.is_focusing_pane(), "pane isn't focused after move");
        app.interact()?;
        assert!(!app.is_focusing_pane(), "cannot focus task without stdin");
        Ok(())
    }

    #[test]
    fn test_task_status() -> Result<(), Error> {
        let repo_root_tmp = tempdir().map_err(|source| {
            crate::Error::Io(turbopath::IoError::new("test_task_status", source))
        })?;
        let repo_root = AbsoluteSystemPathBuf::try_from(repo_root_tmp.path())
            .expect("Failed to create AbsoluteSystemPathBuf");

        let mut app: App<Vec<u8>> = App::new_for_test(
            100,
            100,
            vec!["a".to_string(), "b".to_string()],
            PreferenceLoader::new(&repo_root),
            2048,
        );
        app.next();
        assert_eq!(app.task_list_scroll.selected(), Some(1), "selected b");
        assert_eq!(app.tasks.name_at(1)?, "b", "selected b");
        // set status for a
        app.set_status(
            "a".to_string(),
            "building".to_string(),
            CacheOutcome::Hit,
            OutputLogs::Full,
        )?;

        assert_eq!(
            app.tasks.get("a").unwrap().output().status.as_deref(),
            Some("building")
        );
        assert!(app.tasks.get("b").unwrap().output().status.is_none());
        Ok(())
    }

    #[test]
    fn test_finish_task_from_planned_state() -> Result<(), Error> {
        let repo_root_tmp = tempdir().map_err(|source| {
            crate::Error::Io(turbopath::IoError::new(
                "test_finish_task_from_planned_state",
                source,
            ))
        })?;
        let repo_root = AbsoluteSystemPathBuf::try_from(repo_root_tmp.path())
            .expect("Failed to create AbsoluteSystemPathBuf");

        let mut app: App<Vec<u8>> = App::new_for_test(
            100,
            100,
            vec!["a".to_string(), "b".to_string()],
            PreferenceLoader::new(&repo_root),
            2048,
        );

        // Cache hits finish without ever starting: planned -> finished.
        app.finish_task("a", TaskResult::CacheHit)?;
        assert_eq!(
            app.tasks.get("a").unwrap().state(),
            TaskState::Finished {
                result: TaskResult::CacheHit
            },
            "task should be finished"
        );
        // Persistence on TUI exit covers finished tasks, so the replayed
        // logs of a never-started cache hit still land in the terminal.
        assert!(app.tasks.started_names().contains(&"a".to_string()));

        // Unknown tasks remain a hard error.
        assert!(app.finish_task("missing", TaskResult::Success).is_err());
        Ok(())
    }

    #[test]
    fn test_set_status_carries_output_logs() -> Result<(), Error> {
        let repo_root_tmp = tempdir().map_err(|source| {
            crate::Error::Io(turbopath::IoError::new(
                "test_set_status_carries_output_logs",
                source,
            ))
        })?;
        let repo_root = AbsoluteSystemPathBuf::try_from(repo_root_tmp.path())
            .expect("Failed to create AbsoluteSystemPathBuf");

        let mut app: App<Vec<u8>> = App::new_for_test(
            100,
            100,
            vec!["a".to_string()],
            PreferenceLoader::new(&repo_root),
            2048,
        );

        app.set_status(
            "a".to_string(),
            "cache hit, replaying logs".to_string(),
            CacheOutcome::Hit,
            OutputLogs::HashOnly,
        )?;
        assert_eq!(
            app.tasks.get("a").unwrap().output().output_logs,
            Some(OutputLogs::HashOnly),
            "status must deliver output verbosity for tasks that never start"
        );
        Ok(())
    }

    #[test]
    fn test_restarting_task_no_scroll() -> Result<(), Error> {
        let repo_root_tmp = tempdir().map_err(|source| {
            crate::Error::Io(turbopath::IoError::new(
                "test_restarting_task_no_scroll",
                source,
            ))
        })?;
        let repo_root = AbsoluteSystemPathBuf::try_from(repo_root_tmp.path())
            .expect("Failed to create AbsoluteSystemPathBuf");

        let mut app: App<()> = App::new_for_test(
            100,
            100,
            vec!["a".to_string(), "b".to_string(), "c".to_string()],
            PreferenceLoader::new(&repo_root),
            2048,
        );
        assert_eq!(app.task_list_scroll.selected(), Some(0), "selected a");
        assert_eq!(app.tasks.name_at(0)?, "a", "selected a");
        app.start_task("a", OutputLogs::None)?;
        app.start_task("b", OutputLogs::None)?;
        app.start_task("c", OutputLogs::None)?;
        app.finish_task("b", TaskResult::Success)?;
        app.finish_task("c", TaskResult::Success)?;
        app.finish_task("a", TaskResult::Success)?;

        assert_eq!(app.task_list_scroll.selected(), Some(0), "selected b");
        assert_eq!(app.tasks.name_at(0)?, "b", "selected b");

        app.restart_tasks(vec!["c".to_string()])?;

        assert_eq!(
            app.tasks
                .name_at(app.task_list_scroll.selected().unwrap())?,
            "c",
            "selected c"
        );
        Ok(())
    }

    #[test]
    fn test_restarting_task() -> Result<(), Error> {
        let repo_root_tmp = tempdir().map_err(|source| {
            crate::Error::Io(turbopath::IoError::new("test_restarting_task", source))
        })?;
        let repo_root = AbsoluteSystemPathBuf::try_from(repo_root_tmp.path())
            .expect("Failed to create AbsoluteSystemPathBuf");

        let mut app: App<()> = App::new_for_test(
            100,
            100,
            vec!["a".to_string(), "b".to_string(), "c".to_string()],
            PreferenceLoader::new(&repo_root),
            2048,
        );
        app.next();
        assert_eq!(app.task_list_scroll.selected(), Some(1), "selected b");
        assert_eq!(app.tasks.name_at(1)?, "b", "selected b");
        app.start_task("a", OutputLogs::None)?;
        app.start_task("b", OutputLogs::None)?;
        app.start_task("c", OutputLogs::None)?;
        app.finish_task("b", TaskResult::Success)?;
        app.finish_task("c", TaskResult::Success)?;
        app.finish_task("a", TaskResult::Success)?;

        assert_eq!(app.task_list_scroll.selected(), Some(0), "selected b");
        assert_eq!(app.tasks.name_at(0)?, "b", "selected b");

        app.restart_tasks(vec!["c".to_string()])?;

        assert_eq!(
            app.tasks
                .name_at(app.task_list_scroll.selected().unwrap())?,
            "b",
            "selected b"
        );
        Ok(())
    }

    #[test]
    fn test_resize() -> Result<(), Error> {
        let repo_root_tmp = tempdir()
            .map_err(|source| crate::Error::Io(turbopath::IoError::new("test_resize", source)))?;
        let repo_root = AbsoluteSystemPathBuf::try_from(repo_root_tmp.path())
            .expect("Failed to create AbsoluteSystemPathBuf");

        let mut app: App<Vec<u8>> = App::new_for_test(
            20,
            24,
            vec!["a".to_string(), "b".to_string()],
            PreferenceLoader::new(&repo_root),
            2048,
        );
        let pane_rows = app.size.pane_rows();
        let pane_cols = app.size.pane_cols_with_sidebar(true);
        for (name, entry) in app.tasks.iter() {
            let (rows, cols) = entry.output().size();
            assert_eq!(
                (rows, cols),
                (pane_rows, pane_cols),
                "size mismatch for {name}"
            );
        }

        app.resize(20, 18);
        let new_pane_rows = app.size.pane_rows();
        let new_pane_cols = app.size.pane_cols_with_sidebar(true);
        assert_eq!(pane_rows, new_pane_rows);
        assert_ne!(pane_cols, new_pane_cols);

        for (name, entry) in app.tasks.iter() {
            let (rows, cols) = entry.output().size();
            assert_eq!(
                (rows, cols),
                (new_pane_rows, new_pane_cols),
                "size mismatch for {name}"
            );
        }
        Ok(())
    }

    #[test]
    fn test_update_empty_task_list() -> Result<(), Error> {
        let repo_root_tmp = tempdir().map_err(|source| {
            crate::Error::Io(turbopath::IoError::new(
                "test_update_empty_task_list",
                source,
            ))
        })?;
        let repo_root = AbsoluteSystemPathBuf::try_from(repo_root_tmp.path())
            .expect("Failed to create AbsoluteSystemPathBuf");

        let mut app: App<()> = App::new_for_test(
            100,
            100,
            vec!["a".to_string(), "b".to_string(), "c".to_string()],
            PreferenceLoader::new(&repo_root),
            2048,
        );
        app.next();
        app.update_tasks(Vec::new())?;

        assert_eq!(app.active_task()?, "b", "selected b");
        Ok(())
    }

    #[test]
    fn test_restart_missing_task() -> Result<(), Error> {
        let repo_root_tmp = tempdir().map_err(|source| {
            crate::Error::Io(turbopath::IoError::new("test_restart_missing_task", source))
        })?;
        let repo_root = AbsoluteSystemPathBuf::try_from(repo_root_tmp.path())
            .expect("Failed to create AbsoluteSystemPathBuf");

        let mut app: App<()> = App::new_for_test(
            100,
            100,
            vec!["a".to_string(), "b".to_string(), "c".to_string()],
            PreferenceLoader::new(&repo_root),
            2048,
        );
        app.next();
        app.restart_tasks(vec!["d".to_string()])?;

        assert_eq!(app.active_task()?, "b", "selected b");

        app.start_task("d", OutputLogs::Full)?;
        Ok(())
    }

    #[test]
    fn test_search_backspace_exits_search() -> Result<(), Error> {
        let repo_root_tmp = tempdir().map_err(|source| {
            crate::Error::Io(turbopath::IoError::new(
                "test_search_backspace_exits_search",
                source,
            ))
        })?;
        let repo_root = AbsoluteSystemPathBuf::try_from(repo_root_tmp.path())
            .expect("Failed to create AbsoluteSystemPathBuf");

        let mut app: App<()> = App::new_for_test(
            100,
            100,
            vec!["a".to_string(), "b".to_string(), "c".to_string()],
            PreferenceLoader::new(&repo_root),
            2048,
        );
        app.enter_search()?;
        assert!(matches!(app.section_focus, LayoutSections::Search { .. }));
        app.search_remove_char()?;
        assert!(matches!(app.section_focus, LayoutSections::TaskList));
        app.enter_search()?;
        app.search_enter_char('a')?;
        assert!(matches!(app.section_focus, LayoutSections::Search { .. }));
        app.search_remove_char()?;
        assert!(matches!(app.section_focus, LayoutSections::Search { .. }));
        app.search_remove_char()?;
        assert!(matches!(app.section_focus, LayoutSections::TaskList));
        Ok(())
    }

    #[test]
    fn test_search_moves_with_typing() -> Result<(), Error> {
        let repo_root_tmp = tempdir().map_err(|source| {
            crate::Error::Io(turbopath::IoError::new(
                "test_search_moves_with_typing",
                source,
            ))
        })?;
        let repo_root = AbsoluteSystemPathBuf::try_from(repo_root_tmp.path())
            .expect("Failed to create AbsoluteSystemPathBuf");

        let mut app: App<()> = App::new_for_test(
            100,
            100,
            vec!["a".to_string(), "ab".to_string(), "abc".to_string()],
            PreferenceLoader::new(&repo_root),
            2048,
        );
        app.enter_search()?;
        app.search_enter_char('a')?;
        assert_eq!(app.active_task()?, "a");
        app.search_enter_char('b')?;
        assert_eq!(app.active_task()?, "ab");
        app.search_enter_char('c')?;
        assert_eq!(app.active_task()?, "abc");
        app.search_remove_char()?;
        assert_eq!(
            app.active_task()?,
            "abc",
            "should not move off of a search result if still a match"
        );
        Ok(())
    }

    #[test]
    fn test_search_scroll() -> Result<(), Error> {
        let repo_root_tmp = tempdir().map_err(|source| {
            crate::Error::Io(turbopath::IoError::new("test_search_scroll", source))
        })?;
        let repo_root = AbsoluteSystemPathBuf::try_from(repo_root_tmp.path())
            .expect("Failed to create AbsoluteSystemPathBuf");

        let mut app: App<()> = App::new_for_test(
            100,
            100,
            vec!["a".to_string(), "ab".to_string(), "abc".to_string()],
            PreferenceLoader::new(&repo_root),
            2048,
        );
        app.enter_search()?;
        app.search_enter_char('b')?;
        assert_eq!(app.active_task()?, "ab");
        app.start_task("ab", OutputLogs::Full)?;
        assert_eq!(
            app.active_task()?,
            "ab",
            "starting the selected task keeps selection"
        );
        app.search_scroll(Direction::Down)?;
        assert_eq!(app.active_task()?, "abc");
        app.search_scroll(Direction::Down)?;
        assert_eq!(app.active_task()?, "ab", "wraps around to first match");
        app.search_scroll(Direction::Up)?;
        assert_eq!(app.active_task()?, "abc", "wraps around to last match");
        app.search_scroll(Direction::Up)?;
        assert_eq!(app.active_task()?, "ab");
        Ok(())
    }

    #[test]
    fn test_exit_search_restore_selection() -> Result<(), Error> {
        let repo_root_tmp = tempdir().map_err(|source| {
            crate::Error::Io(turbopath::IoError::new(
                "test_exit_search_restore_selection",
                source,
            ))
        })?;
        let repo_root = AbsoluteSystemPathBuf::try_from(repo_root_tmp.path())
            .expect("Failed to create AbsoluteSystemPathBuf");

        let mut app: App<()> = App::new_for_test(
            100,
            100,
            vec!["a".to_string(), "abc".to_string(), "b".to_string()],
            PreferenceLoader::new(&repo_root),
            2048,
        );
        app.next();
        assert_eq!(app.active_task()?, "abc");
        app.enter_search()?;
        app.search_enter_char('b')?;
        assert_eq!(app.active_task()?, "abc");
        app.search_scroll(Direction::Down)?;
        assert_eq!(app.active_task()?, "b");
        app.exit_search(true);
        assert_eq!(app.active_task()?, "abc");
        Ok(())
    }

    #[test]
    fn test_exit_search_keep_selection() -> Result<(), Error> {
        let repo_root_tmp = tempdir().map_err(|source| {
            crate::Error::Io(turbopath::IoError::new(
                "test_exit_search_keep_selection",
                source,
            ))
        })?;
        let repo_root = AbsoluteSystemPathBuf::try_from(repo_root_tmp.path())
            .expect("Failed to create AbsoluteSystemPathBuf");

        let mut app: App<()> = App::new_for_test(
            100,
            100,
            vec!["a".to_string(), "abc".to_string(), "b".to_string()],
            PreferenceLoader::new(&repo_root),
            2048,
        );
        app.next();
        assert_eq!(app.active_task()?, "abc");
        app.enter_search()?;
        app.search_enter_char('b')?;
        assert_eq!(app.active_task()?, "abc");
        app.search_scroll(Direction::Down)?;
        assert_eq!(app.active_task()?, "b");
        app.exit_search(false);
        assert_eq!(app.active_task()?, "b");
        Ok(())
    }

    #[test]
    fn test_select_update_task_removes_task() -> Result<(), Error> {
        let repo_root_tmp = tempdir().map_err(|source| {
            crate::Error::Io(turbopath::IoError::new(
                "test_select_update_task_removes_task",
                source,
            ))
        })?;
        let repo_root = AbsoluteSystemPathBuf::try_from(repo_root_tmp.path())
            .expect("Failed to create AbsoluteSystemPathBuf");

        let mut app: App<()> = App::new_for_test(
            100,
            100,
            vec!["a".to_string(), "ab".to_string(), "abc".to_string()],
            PreferenceLoader::new(&repo_root),
            2048,
        );
        app.enter_search()?;
        app.search_enter_char('b')?;
        assert_eq!(app.active_task()?, "ab");
        // Remove selected task ab
        app.update_tasks(vec!["a".into(), "abc".into()])?;
        assert_eq!(app.active_task()?, "abc");
        Ok(())
    }

    #[test]
    fn test_select_restart_tasks_reorders_tasks() -> Result<(), Error> {
        let repo_root_tmp = tempdir().map_err(|source| {
            crate::Error::Io(turbopath::IoError::new(
                "test_select_restart_tasks_reorders_tasks",
                source,
            ))
        })?;
        let repo_root = AbsoluteSystemPathBuf::try_from(repo_root_tmp.path())
            .expect("Failed to create AbsoluteSystemPathBuf");

        let mut app: App<()> = App::new_for_test(
            100,
            100,
            vec!["a".to_string(), "ab".to_string(), "abc".to_string()],
            PreferenceLoader::new(&repo_root),
            2048,
        );
        app.enter_search()?;
        app.search_enter_char('b')?;
        assert_eq!(app.active_task()?, "ab");
        app.start_task("ab", OutputLogs::Full)?;
        assert_eq!(app.active_task()?, "ab");
        // Restart ab
        app.restart_tasks(vec!["ab".into()])?;
        assert_eq!(app.active_task()?, "ab");
        Ok(())
    }

    #[test]
    fn test_search_lock() -> Result<(), Error> {
        let repo_root_tmp = tempdir().map_err(|source| {
            crate::Error::Io(turbopath::IoError::new("test_search_lock", source))
        })?;
        let repo_root = AbsoluteSystemPathBuf::try_from(repo_root_tmp.path())
            .expect("Failed to create AbsoluteSystemPathBuf");

        let mut app: App<()> = App::new_for_test(
            100,
            100,
            vec![
                "app-a".to_string(),
                "app-b".to_string(),
                "pkg-a".to_string(),
            ],
            PreferenceLoader::new(&repo_root),
            2048,
        );

        // Enter search mode and type query
        app.enter_search()?;
        assert!(matches!(app.section_focus, LayoutSections::Search { .. }));
        app.search_enter_char('a')?;
        app.search_enter_char('p')?;
        app.search_enter_char('p')?;
        assert_eq!(app.active_task()?, "app-a");

        // Lock the search
        app.lock_search();
        assert!(
            matches!(app.section_focus, LayoutSections::SearchLocked { .. }),
            "search should be locked"
        );

        // Verify we're still on the same task
        assert_eq!(app.active_task()?, "app-a");

        Ok(())
    }

    #[test]
    fn test_locked_search_navigation() -> Result<(), Error> {
        let repo_root_tmp = tempdir().map_err(|source| {
            crate::Error::Io(turbopath::IoError::new(
                "test_locked_search_navigation",
                source,
            ))
        })?;
        let repo_root = AbsoluteSystemPathBuf::try_from(repo_root_tmp.path())
            .expect("Failed to create AbsoluteSystemPathBuf");

        let mut app: App<()> = App::new_for_test(
            100,
            100,
            vec![
                "app-a".to_string(),
                "app-b".to_string(),
                "pkg-a".to_string(),
                "pkg-b".to_string(),
            ],
            PreferenceLoader::new(&repo_root),
            2048,
        );

        // Enter search and lock with "app" query
        app.enter_search()?;
        app.search_enter_char('a')?;
        app.search_enter_char('p')?;
        app.search_enter_char('p')?;
        assert_eq!(app.active_task()?, "app-a");
        app.lock_search();

        // Navigate down should only go to next matching task (app-b)
        app.next();
        assert_eq!(
            app.active_task()?,
            "app-b",
            "should skip to next matching task"
        );

        // Navigate down again should wrap to first match
        app.next();
        assert_eq!(
            app.active_task()?,
            "app-a",
            "should wrap around to first matching task"
        );

        // Navigate up should wrap to last match
        app.previous();
        assert_eq!(
            app.active_task()?,
            "app-b",
            "should wrap to last matching task"
        );

        // Navigate up should go to previous match
        app.previous();
        assert_eq!(app.active_task()?, "app-a");

        Ok(())
    }

    #[test]
    fn test_locked_search_only_shows_matches() -> Result<(), Error> {
        let repo_root_tmp = tempdir().map_err(|source| {
            crate::Error::Io(turbopath::IoError::new(
                "test_locked_search_only_shows_matches",
                source,
            ))
        })?;
        let repo_root = AbsoluteSystemPathBuf::try_from(repo_root_tmp.path())
            .expect("Failed to create AbsoluteSystemPathBuf");

        let mut app: App<()> = App::new_for_test(
            100,
            100,
            vec![
                "build-web".to_string(),
                "build-api".to_string(),
                "test-web".to_string(),
                "test-api".to_string(),
            ],
            PreferenceLoader::new(&repo_root),
            2048,
        );

        // Search for "build" - tasks are sorted alphabetically so build-api comes first
        app.enter_search()?;
        app.search_enter_char('b')?;
        app.search_enter_char('u')?;
        app.search_enter_char('i')?;
        app.search_enter_char('l')?;
        app.search_enter_char('d')?;
        assert_eq!(app.active_task()?, "build-api");
        app.lock_search();

        // Navigate through all tasks - should only hit "build" tasks
        let mut visited = vec![app.active_task()?.to_string()];
        app.next();
        visited.push(app.active_task()?.to_string());
        app.next();
        visited.push(app.active_task()?.to_string());

        assert_eq!(visited, vec!["build-api", "build-web", "build-api"]);
        assert!(
            !visited.contains(&"test-web".to_string()),
            "should not visit non-matching tasks"
        );
        assert!(
            !visited.contains(&"test-api".to_string()),
            "should not visit non-matching tasks"
        );

        Ok(())
    }

    #[test]
    fn test_exit_locked_search() -> Result<(), Error> {
        let repo_root_tmp = tempdir().map_err(|source| {
            crate::Error::Io(turbopath::IoError::new("test_exit_locked_search", source))
        })?;
        let repo_root = AbsoluteSystemPathBuf::try_from(repo_root_tmp.path())
            .expect("Failed to create AbsoluteSystemPathBuf");

        let mut app: App<()> = App::new_for_test(
            100,
            100,
            vec![
                "app-a".to_string(),
                "app-b".to_string(),
                "pkg-a".to_string(),
            ],
            PreferenceLoader::new(&repo_root),
            2048,
        );

        // Enter search, lock it
        app.enter_search()?;
        app.search_enter_char('a')?;
        app.search_enter_char('p')?;
        app.search_enter_char('p')?;
        app.lock_search();
        assert!(matches!(
            app.section_focus,
            LayoutSections::SearchLocked { .. }
        ));

        // Exit should go back to normal task list
        app.exit_search(false);
        assert!(
            matches!(app.section_focus, LayoutSections::TaskList),
            "should exit to task list"
        );

        // Navigation should now go through all tasks
        app.next();
        app.next();
        app.next();
        // Starting from app-a, should cycle through app-b, pkg-a, back to app-a
        assert_eq!(app.active_task()?, "app-a");

        Ok(())
    }

    #[test]
    fn test_locked_search_with_single_match() -> Result<(), Error> {
        let repo_root_tmp = tempdir().map_err(|source| {
            crate::Error::Io(turbopath::IoError::new(
                "test_locked_search_with_single_match",
                source,
            ))
        })?;
        let repo_root = AbsoluteSystemPathBuf::try_from(repo_root_tmp.path())
            .expect("Failed to create AbsoluteSystemPathBuf");

        let mut app: App<()> = App::new_for_test(
            100,
            100,
            vec![
                "app-a".to_string(),
                "app-b".to_string(),
                "unique".to_string(),
            ],
            PreferenceLoader::new(&repo_root),
            2048,
        );

        // Search for unique string
        app.enter_search()?;
        app.search_enter_char('u')?;
        app.search_enter_char('n')?;
        app.search_enter_char('i')?;
        app.search_enter_char('q')?;
        app.search_enter_char('u')?;
        app.search_enter_char('e')?;
        assert_eq!(app.active_task()?, "unique");
        app.lock_search();

        // Navigate should stay on the same task
        app.next();
        assert_eq!(app.active_task()?, "unique", "should stay on single match");
        app.previous();
        assert_eq!(app.active_task()?, "unique", "should stay on single match");

        Ok(())
    }

    #[test]
    fn test_locked_search_maintains_filter_after_task_changes() -> Result<(), Error> {
        let repo_root_tmp = tempdir().map_err(|source| {
            crate::Error::Io(turbopath::IoError::new(
                "test_locked_search_maintains_filter_after_task_changes",
                source,
            ))
        })?;
        let repo_root = AbsoluteSystemPathBuf::try_from(repo_root_tmp.path())
            .expect("Failed to create AbsoluteSystemPathBuf");

        let mut app: App<()> = App::new_for_test(
            100,
            100,
            vec![
                "app-a".to_string(),
                "app-b".to_string(),
                "pkg-a".to_string(),
            ],
            PreferenceLoader::new(&repo_root),
            2048,
        );

        // Lock search for "app"
        app.enter_search()?;
        app.search_enter_char('a')?;
        app.search_enter_char('p')?;
        app.search_enter_char('p')?;
        app.lock_search();
        assert_eq!(app.active_task()?, "app-a");

        // Start a task
        app.start_task("app-a", OutputLogs::Full)?;

        // Navigation should still only show "app" tasks
        app.next();
        assert_eq!(
            app.active_task()?,
            "app-b",
            "filter should persist after task changes"
        );

        Ok(())
    }

    #[test]
    fn test_search_wrap_around_empty_results() -> Result<(), Error> {
        let repo_root_tmp = tempdir().map_err(|source| {
            crate::Error::Io(turbopath::IoError::new(
                "test_search_wrap_around_empty_results",
                source,
            ))
        })?;
        let repo_root = AbsoluteSystemPathBuf::try_from(repo_root_tmp.path())
            .expect("Failed to create AbsoluteSystemPathBuf");

        let mut app: App<()> = App::new_for_test(
            100,
            100,
            vec![
                "app-a".to_string(),
                "app-b".to_string(),
                "pkg-a".to_string(),
            ],
            PreferenceLoader::new(&repo_root),
            2048,
        );

        // Search for something that doesn't match anything
        app.enter_search()?;
        app.search_enter_char('x')?;
        app.search_enter_char('y')?;
        app.search_enter_char('z')?;

        // Try to scroll - should not panic or change selection
        let initial_task = app.active_task()?.to_string();
        app.search_scroll(Direction::Down)?;
        assert_eq!(app.active_task()?, initial_task);
        app.search_scroll(Direction::Up)?;
        assert_eq!(app.active_task()?, initial_task);

        Ok(())
    }

    #[test]
    fn test_search_shows_hidden_task_list() -> Result<(), Error> {
        let repo_root_tmp = tempdir().map_err(|source| {
            crate::Error::Io(turbopath::IoError::new(
                "test_search_shows_hidden_task_list",
                source,
            ))
        })?;
        let repo_root = AbsoluteSystemPathBuf::try_from(repo_root_tmp.path())
            .expect("Failed to create AbsoluteSystemPathBuf");

        let mut app: App<()> = App::new_for_test(
            100,
            100,
            vec![
                "app-a".to_string(),
                "app-b".to_string(),
                "pkg-a".to_string(),
            ],
            PreferenceLoader::new(&repo_root),
            2048,
        );

        // Hide the task list
        app.preferences.set_is_task_list_visible(Some(false));
        assert!(!app.preferences.is_task_list_visible());

        // Enter search mode
        app.enter_search()?;

        // Task list should now be visible
        assert!(
            app.preferences.is_task_list_visible(),
            "task list should be visible after entering search"
        );

        Ok(())
    }

    #[test]
    fn test_persist_tasks_called_on_cache_hit_only() -> Result<(), Error> {
        // This test verifies that persist_tasks works correctly for cached tasks.
        // When all tasks are cache hits, the TUI terminal is never started,
        // but persist_tasks should still output the task logs.
        let repo_root_tmp = tempdir().map_err(|source| {
            crate::Error::Io(turbopath::IoError::new(
                "test_persist_tasks_called_on_cache_hit_only",
                source,
            ))
        })?;
        let repo_root = AbsoluteSystemPathBuf::try_from(repo_root_tmp.path())
            .expect("Failed to create AbsoluteSystemPathBuf");

        let mut app: App<Vec<u8>> = App::new_for_test(
            100,
            100,
            vec!["a".to_string(), "b".to_string()],
            PreferenceLoader::new(&repo_root),
            2048,
        );

        // Simulate a full cache hit scenario:
        // 1. Set status as cache hit (this doesn't start the task in running state)
        app.set_status(
            "a".to_string(),
            "cached".to_string(),
            CacheOutcome::Hit,
            OutputLogs::Full,
        )?;
        app.set_status(
            "b".to_string(),
            "cached".to_string(),
            CacheOutcome::Hit,
            OutputLogs::Full,
        )?;

        // 2. Start and finish tasks with CacheHit result
        app.start_task("a", OutputLogs::Full)?;
        app.start_task("b", OutputLogs::Full)?;
        app.finish_task("a", TaskResult::CacheHit)?;
        app.finish_task("b", TaskResult::CacheHit)?;

        // 3. Get the list of started tasks - this should include both tasks
        let tasks_started = app.tasks.started_names();
        assert_eq!(
            tasks_started.len(),
            2,
            "both tasks should be in started list"
        );
        assert!(tasks_started.contains(&"a".to_string()));
        assert!(tasks_started.contains(&"b".to_string()));

        // 4. Verify persist_tasks doesn't error (it writes to the task's output)
        app.persist_tasks().map_err(|source| {
            crate::Error::Io(turbopath::IoError::new(
                "test_persist_tasks_called_on_cache_hit_only",
                source,
            ))
        })?;

        Ok(())
    }

    #[test]
    fn test_handle_mouse_with_hidden_sidebar() -> Result<(), Error> {
        use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

        let repo_root_tmp = tempdir().map_err(|source| {
            crate::Error::Io(turbopath::IoError::new(
                "test_handle_mouse_with_hidden_sidebar",
                source,
            ))
        })?;
        let repo_root = AbsoluteSystemPathBuf::try_from(repo_root_tmp.path())
            .expect("Failed to create AbsoluteSystemPathBuf");

        let mut app: App<()> = App::new_for_test(
            100,
            100,
            vec!["app-a".to_string(), "app-b".to_string()],
            PreferenceLoader::new(&repo_root),
            2048,
        );

        // Start a task so we have something to interact with
        app.start_task("app-a", OutputLogs::Full)?;

        // Get the task list width when visible
        let table_width_visible = app.size.task_list_width();
        assert!(
            table_width_visible > 0,
            "task list should have non-zero width"
        );

        // Test with sidebar visible - mouse at column 0 should be ignored
        // because it's within the task list area
        let mouse_event_col_0 = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 0,
            row: 1,
            modifiers: crossterm::event::KeyModifiers::empty(),
        };
        // This should not error, and should not crash
        app.handle_mouse(mouse_event_col_0)?;

        // Test with sidebar visible - mouse at column >= table_width should work
        let mouse_event_in_pane = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: table_width_visible,
            row: 1,
            modifiers: crossterm::event::KeyModifiers::empty(),
        };
        app.handle_mouse(mouse_event_in_pane)?;

        // Now hide the sidebar using the toggle function (which also resizes terminals)
        app.update_sidebar_toggle();
        assert!(!app.preferences.is_task_list_visible());

        // Verify terminal outputs were resized to full width
        let full_pane_cols = app.size.pane_cols_with_sidebar(false);
        assert!(
            full_pane_cols > table_width_visible as u16,
            "pane should be wider when sidebar is hidden"
        );
        for (name, entry) in app.tasks.iter() {
            let (_, cols) = entry.output().size();
            assert_eq!(
                cols, full_pane_cols,
                "terminal output {name} should be resized to full width"
            );
        }

        // With sidebar hidden, mouse at column 0 should now be processed
        // (it's in the pane area, not the task list)
        let mouse_event_col_0_hidden = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 0,
            row: 1,
            modifiers: crossterm::event::KeyModifiers::empty(),
        };
        // This should work without error - previously this would have been
        // incorrectly ignored because the column check would fail
        app.handle_mouse(mouse_event_col_0_hidden)?;

        // Test dragging at column 5 with sidebar hidden
        let mouse_event_drag_hidden = MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column: 5,
            row: 2,
            modifiers: crossterm::event::KeyModifiers::empty(),
        };
        app.handle_mouse(mouse_event_drag_hidden)?;

        // Toggle sidebar back to visible
        app.update_sidebar_toggle();
        assert!(app.preferences.is_task_list_visible());

        // Verify terminal outputs were resized back
        let sidebar_pane_cols = app.size.pane_cols_with_sidebar(true);
        for (name, entry) in app.tasks.iter() {
            let (_, cols) = entry.output().size();
            assert_eq!(
                cols, sidebar_pane_cols,
                "terminal output {name} should be resized back when sidebar is shown"
            );
        }

        Ok(())
    }

    #[test]
    fn test_click_task_list_row_selects_task() -> Result<(), Error> {
        use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};

        let repo_root_tmp = tempdir().map_err(|source| {
            crate::Error::Io(turbopath::IoError::new(
                "test_click_task_list_row_selects_task",
                source,
            ))
        })?;
        let repo_root = AbsoluteSystemPathBuf::try_from(repo_root_tmp.path())
            .expect("Failed to create AbsoluteSystemPathBuf");

        let mut app: App<()> = App::new_for_test(
            100,
            100,
            vec!["a".to_string(), "b".to_string(), "c".to_string()],
            PreferenceLoader::new(&repo_root),
            2048,
        );

        assert!(app.size.task_list_width() > 0);
        assert_eq!(app.active_task()?, "a");
        assert!(!app.is_task_selection_pinned());

        let click = |row| MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 0,
            row,
            modifiers: KeyModifiers::empty(),
        };

        // Row 0 is the header; clicking it leaves the selection alone.
        app.handle_mouse(click(0))?;
        assert_eq!(app.active_task()?, "a");
        assert!(!app.is_task_selection_pinned());

        // Rows 1..=3 map to the three tasks.
        app.handle_mouse(click(2))?;
        assert_eq!(app.active_task()?, "b");
        assert_eq!(app.task_list_scroll.selected(), Some(1));
        assert!(app.is_task_selection_pinned());
        assert_eq!(app.preferences.active_task(), Some("b"));

        app.handle_mouse(click(1))?;
        assert_eq!(app.active_task()?, "a");

        app.handle_mouse(click(3))?;
        assert_eq!(app.active_task()?, "c");

        // Clicking empty space below the last task leaves the selection alone.
        app.handle_mouse(click(4))?;
        assert_eq!(app.active_task()?, "c");

        // Clicks at or right of the table edge belong to the pane, not the
        // task list.
        app.start_task("a", OutputLogs::Full)?;
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: app.size.task_list_width(),
            row: 1,
            modifiers: KeyModifiers::empty(),
        })?;
        assert_eq!(app.active_task()?, "c");

        Ok(())
    }

    #[test]
    fn test_click_task_list_accounts_for_scroll_and_footer() -> Result<(), Error> {
        use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};

        let repo_root_tmp = tempdir().map_err(|source| {
            crate::Error::Io(turbopath::IoError::new(
                "test_click_task_list_accounts_for_scroll_and_footer",
                source,
            ))
        })?;
        let repo_root = AbsoluteSystemPathBuf::try_from(repo_root_tmp.path())
            .expect("Failed to create AbsoluteSystemPathBuf");

        // 6 rows on screen: header, 3 task rows, 2 footer rows.
        let mut app: App<()> = App::new_for_test(
            6,
            100,
            (0..10).map(|i| format!("task-{i}")).collect(),
            PreferenceLoader::new(&repo_root),
            2048,
        );
        assert_eq!(app.size.task_list_visible_task_rows(), 3);

        let click = |row| MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 0,
            row,
            modifiers: KeyModifiers::empty(),
        };

        // Scrolled down two rows, so the first visible task row is task-2.
        *app.task_list_scroll.offset_mut() = 2;
        app.handle_mouse(click(1))?;
        assert_eq!(app.active_task()?, "task-2");
        app.handle_mouse(click(3))?;
        assert_eq!(app.active_task()?, "task-4");

        // Rows 4 and 5 are the key-binds footer; clicking there leaves the
        // selection alone even though more tasks exist below the fold.
        app.handle_mouse(click(4))?;
        assert_eq!(app.active_task()?, "task-4");
        app.handle_mouse(click(5))?;
        assert_eq!(app.active_task()?, "task-4");

        Ok(())
    }

    #[test]
    fn test_mouse_wheel_over_task_list_scrolls_viewport_without_selecting() -> Result<(), Error> {
        use crossterm::event::{KeyModifiers, MouseEvent, MouseEventKind};

        let repo_root_tmp = tempdir().map_err(|source| {
            crate::Error::Io(turbopath::IoError::new(
                "test_mouse_wheel_over_task_list_scrolls_viewport_without_selecting",
                source,
            ))
        })?;
        let repo_root = AbsoluteSystemPathBuf::try_from(repo_root_tmp.path())
            .expect("Failed to create AbsoluteSystemPathBuf");
        let mut app: App<()> = App::new_for_test(
            6,
            100,
            (0..10).map(|i| format!("task-{i}")).collect(),
            PreferenceLoader::new(&repo_root),
            2048,
        );
        let scroll = |kind| MouseEvent {
            kind,
            column: 0,
            row: 2,
            modifiers: KeyModifiers::empty(),
        };

        for _ in 0..12 {
            app.handle_mouse(scroll(MouseEventKind::ScrollDown))?;
        }
        assert_eq!(app.active_task()?, "task-0");
        assert_eq!(app.task_list_scroll.selected(), Some(0));
        let scrolled_offset = app.task_list_scroll.offset();
        assert!((1..=7).contains(&scrolled_offset));
        assert!(!app.is_task_selection_pinned());
        assert_eq!(app.preferences.active_task(), None);

        std::thread::sleep(Duration::from_millis(60));
        app.handle_mouse(scroll(MouseEventKind::ScrollUp))?;
        assert_eq!(app.active_task()?, "task-0");
        assert_eq!(app.task_list_scroll.offset(), scrolled_offset - 1);

        let mut pane_scroll = scroll(MouseEventKind::ScrollDown);
        pane_scroll.column = app.size.task_list_width();
        app.handle_mouse(pane_scroll)?;
        assert_eq!(app.active_task()?, "task-0");
        assert_eq!(app.task_list_scroll.offset(), scrolled_offset - 1);

        app.next();
        assert_eq!(app.active_task()?, "task-1");
        assert!(!app.task_list_scroll_detached);
        Ok(())
    }

    #[test]
    fn test_mouse_release_copies_selection_and_shows_notice() -> Result<(), Error> {
        use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};

        let repo_root_tmp = tempdir().map_err(|source| {
            crate::Error::Io(turbopath::IoError::new(
                "test_mouse_release_copies_selection_and_shows_notice",
                source,
            ))
        })?;
        let repo_root = AbsoluteSystemPathBuf::try_from(repo_root_tmp.path())
            .expect("Failed to create AbsoluteSystemPathBuf");

        let mut app: App<Vec<u8>> = App::new(
            100,
            100,
            vec!["a".to_string()],
            PreferenceLoader::new(&repo_root),
            2048,
        )?;
        app.start_task("a", OutputLogs::Full)?;
        app.process_output("a", b"hello world\r\n")?;

        let pane_column = app.size.task_list_width();
        let mouse = |kind, column, modifiers| MouseEvent {
            kind,
            column,
            row: 1,
            modifiers,
        };

        app.handle_mouse(mouse(
            MouseEventKind::Down(MouseButton::Left),
            pane_column,
            KeyModifiers::empty(),
        ))?;
        app.handle_mouse(mouse(
            MouseEventKind::Drag(MouseButton::Left),
            pane_column + 4,
            KeyModifiers::empty(),
        ))?;
        assert!(app.get_full_task()?.has_selection());
        assert!(app.clipboard_notice_expiry.is_none());

        app.handle_mouse(mouse(
            MouseEventKind::Up(MouseButton::Left),
            pane_column + 4,
            KeyModifiers::empty(),
        ))?;
        // Releasing the button copies the selection, clears the highlight,
        // and shows the notice.
        assert!(app.clipboard_notice_expiry.is_some());
        assert!(!app.get_full_task()?.has_selection());
        assert!(!app.get_full_task()?.is_selecting());
        assert!(!app.clear_expired_clipboard_notice());

        // Once the deadline passes the notice clears and requests a rerender.
        app.clipboard_notice_expiry = Some(Instant::now() - Duration::from_millis(1));
        assert!(app.clear_expired_clipboard_notice());
        assert!(app.clipboard_notice_expiry.is_none());

        Ok(())
    }

    #[test]
    fn test_mouse_release_with_shift_keeps_selection_for_manual_copy() -> Result<(), Error> {
        use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};

        let repo_root_tmp = tempdir().map_err(|source| {
            crate::Error::Io(turbopath::IoError::new(
                "test_mouse_release_with_shift_keeps_selection_for_manual_copy",
                source,
            ))
        })?;
        let repo_root = AbsoluteSystemPathBuf::try_from(repo_root_tmp.path())
            .expect("Failed to create AbsoluteSystemPathBuf");

        let mut app: App<Vec<u8>> = App::new(
            100,
            100,
            vec!["a".to_string()],
            PreferenceLoader::new(&repo_root),
            2048,
        )?;
        app.start_task("a", OutputLogs::Full)?;
        app.process_output("a", b"hello world\r\n")?;

        let pane_column = app.size.task_list_width();
        let mouse = |kind, column, modifiers| MouseEvent {
            kind,
            column,
            row: 1,
            modifiers,
        };

        app.handle_mouse(mouse(
            MouseEventKind::Down(MouseButton::Left),
            pane_column,
            KeyModifiers::empty(),
        ))?;
        app.handle_mouse(mouse(
            MouseEventKind::Drag(MouseButton::Left),
            pane_column + 4,
            KeyModifiers::empty(),
        ))?;
        assert!(app.get_full_task()?.has_selection());

        app.handle_mouse(mouse(
            MouseEventKind::Up(MouseButton::Left),
            pane_column + 4,
            KeyModifiers::SHIFT,
        ))?;
        // No automatic copy, but the selection is kept so it can still be
        // copied with `c`.
        assert!(app.clipboard_notice_expiry.is_none());
        assert!(app.get_full_task()?.has_selection());

        // `c` copies the held selection, then drops the highlight.
        app.copy_selection()?;
        assert!(app.clipboard_notice_expiry.is_some());
        assert!(!app.get_full_task()?.has_selection());

        Ok(())
    }

    #[test]
    fn test_hover_after_swallowed_release_ends_drag_and_keeps_selection() -> Result<(), Error> {
        use crossterm::event::{KeyModifiers, MouseEvent, MouseEventKind};

        let repo_root_tmp = tempdir().map_err(|source| {
            crate::Error::Io(turbopath::IoError::new(
                "test_hover_after_swallowed_release_ends_drag_and_keeps_selection",
                source,
            ))
        })?;
        let repo_root = AbsoluteSystemPathBuf::try_from(repo_root_tmp.path())
            .expect("Failed to create AbsoluteSystemPathBuf");

        let mut app: App<Vec<u8>> = App::new(
            100,
            100,
            vec!["a".to_string()],
            PreferenceLoader::new(&repo_root),
            2048,
        )?;
        app.start_task("a", OutputLogs::Full)?;
        app.process_output("a", b"hello world\r\n")?;

        let pane_column = app.size.task_list_width();
        let mouse = |kind, column| MouseEvent {
            kind,
            column,
            row: 1,
            modifiers: KeyModifiers::empty(),
        };

        app.handle_mouse(mouse(
            MouseEventKind::Down(crossterm::event::MouseButton::Left),
            pane_column,
        ))?;
        app.handle_mouse(mouse(
            MouseEventKind::Drag(crossterm::event::MouseButton::Left),
            pane_column + 4,
        ))?;
        assert!(app.get_full_task()?.is_selecting());

        // The user held shift and released: the terminal swallowed the
        // shifted release, so the next thing we see is a hover event.
        app.handle_mouse(mouse(MouseEventKind::Moved, pane_column + 4))?;
        assert!(!app.get_full_task()?.is_selecting());
        assert!(app.get_full_task()?.has_selection());
        assert!(app.clipboard_notice_expiry.is_none());

        Ok(())
    }

    #[test]
    fn selection_autoscroll_continues_on_deadlines_and_stops_away_from_boundary()
    -> Result<(), Error> {
        use crossterm::event::{MouseButton, MouseEventKind};

        let repo_root_tmp = tempdir().map_err(|source| {
            crate::Error::Io(turbopath::IoError::new(
                "selection_autoscroll_continues_on_deadlines_and_stops_away_from_boundary",
                source,
            ))
        })?;
        let repo_root = AbsoluteSystemPathBuf::try_from(repo_root_tmp.path())
            .expect("Failed to create AbsoluteSystemPathBuf");
        let mut app: App<Vec<u8>> = App::new(
            10,
            80,
            vec!["app-a".to_string()],
            PreferenceLoader::new(&repo_root),
            2048,
        )?;
        app.process_output(
            "app-a",
            b"zero\none\ntwo\nthree\nfour\nfive\nsix\nseven\neight\nnine\nten\neleven",
        )?;
        app.get_full_task_mut()?.scroll_to_top()?;
        let pane_column = app.size.task_list_width();
        let footer_row = app.size.pane_rows() + 1;
        let start = Instant::now();

        app.handle_mouse_at(
            mouse_event(MouseEventKind::Down(MouseButton::Left), 2, pane_column),
            start,
        )?;
        app.handle_mouse_at(
            mouse_event(
                MouseEventKind::Drag(MouseButton::Left),
                footer_row,
                pane_column,
            ),
            start,
        )?;
        let first_offset = app
            .get_full_task()?
            .parser
            .terminal
            .scrollbar()
            .expect("scrollbar should be available")
            .offset;
        assert!(first_offset > 0);
        let first_selection = app
            .get_full_task_mut()?
            .copy_selection()
            .expect("drag should select text");

        assert!(!app.tick_selection_autoscroll(
            start + SELECTION_AUTOSCROLL_INTERVAL - Duration::from_millis(1)
        )?);
        assert!(app.tick_selection_autoscroll(start + SELECTION_AUTOSCROLL_INTERVAL)?);
        let second_offset = app
            .get_full_task()?
            .parser
            .terminal
            .scrollbar()
            .expect("scrollbar should be available")
            .offset;
        assert!(second_offset > first_offset);
        let second_selection = app
            .get_full_task_mut()?
            .copy_selection()
            .expect("autoscroll should preserve the selection");
        assert!(second_selection.len() > first_selection.len());

        app.handle_mouse_at(
            mouse_event(MouseEventKind::Drag(MouseButton::Left), 2, pane_column),
            start + SELECTION_AUTOSCROLL_INTERVAL,
        )?;
        assert!(!app.tick_selection_autoscroll(start + SELECTION_AUTOSCROLL_INTERVAL * 2)?);
        assert_eq!(
            app.get_full_task()?
                .parser
                .terminal
                .scrollbar()
                .expect("scrollbar should be available")
                .offset,
            second_offset
        );
        Ok(())
    }

    #[test]
    fn selection_autoscroll_stops_on_release() -> Result<(), Error> {
        use crossterm::event::{KeyModifiers, MouseButton, MouseEventKind};

        let repo_root_tmp = tempdir().map_err(|source| {
            crate::Error::Io(turbopath::IoError::new(
                "selection_autoscroll_stops_on_release",
                source,
            ))
        })?;
        let repo_root = AbsoluteSystemPathBuf::try_from(repo_root_tmp.path())
            .expect("Failed to create AbsoluteSystemPathBuf");
        let mut app: App<Vec<u8>> = App::new(
            10,
            80,
            vec!["app-a".to_string()],
            PreferenceLoader::new(&repo_root),
            2048,
        )?;
        app.process_output("app-a", b"zero\none\ntwo\nthree\nfour\nfive\nsix\nseven")?;
        let pane_column = app.size.task_list_width();
        let start = Instant::now();

        app.handle_mouse_at(
            mouse_event(MouseEventKind::Down(MouseButton::Left), 2, pane_column),
            start,
        )?;
        app.handle_mouse_at(
            mouse_event(MouseEventKind::Drag(MouseButton::Left), 0, pane_column),
            start,
        )?;
        let mut release = mouse_event(MouseEventKind::Up(MouseButton::Left), 0, pane_column);
        release.modifiers = KeyModifiers::SHIFT;
        app.handle_mouse_at(release, start)?;
        let offset = app
            .get_full_task()?
            .parser
            .terminal
            .scrollbar()
            .expect("scrollbar should be available")
            .offset;

        assert!(!app.tick_selection_autoscroll(start + SELECTION_AUTOSCROLL_INTERVAL)?);
        assert_eq!(
            app.get_full_task()?
                .parser
                .terminal
                .scrollbar()
                .expect("scrollbar should be available")
                .offset,
            offset
        );
        assert!(app.get_full_task()?.has_selection());
        Ok(())
    }

    #[test]
    fn selection_drag_is_cancelled_on_task_navigation_and_reordering() -> Result<(), Error> {
        use crossterm::event::{MouseButton, MouseEventKind};

        let repo_root_tmp = tempdir().map_err(|source| {
            crate::Error::Io(turbopath::IoError::new(
                "selection_drag_is_cancelled_on_task_navigation_and_reordering",
                source,
            ))
        })?;
        let repo_root = AbsoluteSystemPathBuf::try_from(repo_root_tmp.path())
            .expect("Failed to create AbsoluteSystemPathBuf");
        let mut app: App<()> = App::new_for_test(
            10,
            80,
            vec![
                "app-a".to_string(),
                "app-b".to_string(),
                "app-c".to_string(),
            ],
            PreferenceLoader::new(&repo_root),
            2048,
        );
        let pane_column = app.size.task_list_width();

        app.handle_mouse(mouse_event(
            MouseEventKind::Down(MouseButton::Left),
            2,
            pane_column,
        ))?;
        app.next();
        assert!(
            !app.tasks
                .get("app-a")
                .unwrap()
                .output()
                .has_pending_selection_anchor()
        );
        assert!(app.selection_drag_task.is_none());

        app.reset_scroll();
        app.handle_mouse(mouse_event(
            MouseEventKind::Down(MouseButton::Left),
            2,
            pane_column,
        ))?;
        app.start_task("app-c", OutputLogs::Full)?;
        assert_eq!(app.active_task()?, "app-c");
        assert!(
            !app.tasks
                .get("app-a")
                .unwrap()
                .output()
                .has_pending_selection_anchor()
        );
        assert!(app.selection_drag_task.is_none());
        Ok(())
    }

    #[test]
    fn parser_reconstruction_cancels_selection_drag_and_autoscroll() -> Result<(), Error> {
        use crossterm::event::{MouseButton, MouseEventKind};

        let repo_root_tmp = tempdir().map_err(|source| {
            crate::Error::Io(turbopath::IoError::new(
                "parser_reconstruction_cancels_selection_drag_and_autoscroll",
                source,
            ))
        })?;
        let repo_root = AbsoluteSystemPathBuf::try_from(repo_root_tmp.path())
            .expect("Failed to create AbsoluteSystemPathBuf");
        let mut app: App<()> = App::new_for_test(
            10,
            80,
            vec!["app-a".to_string()],
            PreferenceLoader::new(&repo_root),
            2048,
        );
        let pane_column = app.size.task_list_width();
        let start = Instant::now();

        app.handle_mouse_at(
            mouse_event(MouseEventKind::Down(MouseButton::Left), 2, pane_column),
            start,
        )?;
        app.resize(11, 81);
        assert!(!app.get_full_task()?.has_pending_selection_anchor());
        assert!(app.selection_drag_task.is_none());

        let pane_column = app.size.task_list_width();
        app.handle_mouse_at(
            mouse_event(MouseEventKind::Down(MouseButton::Left), 2, pane_column),
            start,
        )?;
        app.handle_mouse_at(
            mouse_event(MouseEventKind::Drag(MouseButton::Left), 0, pane_column),
            start,
        )?;
        assert!(app.selection_autoscroll.is_some());
        app.update_sidebar_toggle();
        assert!(app.selection_drag_task.is_none());
        assert!(app.selection_autoscroll.is_none());
        Ok(())
    }

    #[test]
    fn search_and_clear_logs_cancel_selection_drag() -> Result<(), Error> {
        use crossterm::event::{MouseButton, MouseEventKind};

        let repo_root_tmp = tempdir().map_err(|source| {
            crate::Error::Io(turbopath::IoError::new(
                "search_and_clear_logs_cancel_selection_drag",
                source,
            ))
        })?;
        let repo_root = AbsoluteSystemPathBuf::try_from(repo_root_tmp.path())
            .expect("Failed to create AbsoluteSystemPathBuf");
        let mut app: App<()> = App::new_for_test(
            10,
            80,
            vec!["app-a".to_string()],
            PreferenceLoader::new(&repo_root),
            2048,
        );
        let pane_column = app.size.task_list_width();

        app.handle_mouse(mouse_event(
            MouseEventKind::Down(MouseButton::Left),
            2,
            pane_column,
        ))?;
        app.enter_search()?;
        assert!(!app.get_full_task()?.has_pending_selection_anchor());
        assert!(app.selection_drag_task.is_none());

        app.handle_mouse(mouse_event(
            MouseEventKind::Down(MouseButton::Left),
            2,
            pane_column,
        ))?;
        app.clear_task_logs()?;
        assert!(!app.get_full_task()?.has_pending_selection_anchor());
        assert!(app.selection_drag_task.is_none());
        Ok(())
    }

    #[test]
    fn manual_copy_cancels_selection_drag_and_autoscroll() -> Result<(), Error> {
        use crossterm::event::{MouseButton, MouseEventKind};

        let repo_root_tmp = tempdir().map_err(|source| {
            crate::Error::Io(turbopath::IoError::new(
                "manual_copy_cancels_selection_drag_and_autoscroll",
                source,
            ))
        })?;
        let repo_root = AbsoluteSystemPathBuf::try_from(repo_root_tmp.path())
            .expect("Failed to create AbsoluteSystemPathBuf");
        let mut app: App<Vec<u8>> = App::new(
            10,
            80,
            vec!["app-a".to_string()],
            PreferenceLoader::new(&repo_root),
            2048,
        )?;
        app.process_output("app-a", b"zero\none\ntwo\nthree\nfour\nfive")?;
        let pane_column = app.size.task_list_width();

        app.handle_mouse(mouse_event(
            MouseEventKind::Down(MouseButton::Left),
            2,
            pane_column,
        ))?;
        app.handle_mouse(mouse_event(
            MouseEventKind::Drag(MouseButton::Left),
            0,
            pane_column,
        ))?;
        assert!(app.selection_autoscroll.is_some());

        app.copy_selection()?;
        assert!(app.selection_drag_task.is_none());
        assert!(app.selection_autoscroll.is_none());
        assert!(!app.get_full_task()?.is_selecting());
        Ok(())
    }

    #[test]
    fn test_start_task_idempotent_when_already_running() -> Result<(), Error> {
        let repo_root_tmp = tempdir().map_err(|source| {
            crate::Error::Io(turbopath::IoError::new(
                "test_start_task_idempotent_when_already_running",
                source,
            ))
        })?;
        let repo_root = AbsoluteSystemPathBuf::try_from(repo_root_tmp.path())
            .expect("Failed to create AbsoluteSystemPathBuf");

        let mut app: App<bool> = App::new_for_test(
            100,
            100,
            vec!["a".to_string(), "b".to_string()],
            PreferenceLoader::new(&repo_root),
            2048,
        );

        // Start task a normally (planned -> running)
        app.start_task("a", OutputLogs::Full)?;
        assert_eq!(running(&app), 1);
        assert_eq!(planned(&app), 1);

        // Call start_task again while a is already running. This can happen
        // when a concurrent watch run sends StartTask for a task that hasn't
        // been fully stopped yet. Should not error.
        app.start_task("a", OutputLogs::Full)?;
        assert_eq!(
            running(&app),
            1,
            "task should still be in running exactly once"
        );

        Ok(())
    }

    #[test]
    fn test_start_task_restarts_finished_task() -> Result<(), Error> {
        let repo_root_tmp = tempdir().map_err(|source| {
            crate::Error::Io(turbopath::IoError::new(
                "test_start_task_restarts_finished_task",
                source,
            ))
        })?;
        let repo_root = AbsoluteSystemPathBuf::try_from(repo_root_tmp.path())
            .expect("Failed to create AbsoluteSystemPathBuf");

        let mut app: App<bool> = App::new_for_test(
            100,
            100,
            vec!["a".to_string(), "b".to_string()],
            PreferenceLoader::new(&repo_root),
            2048,
        );

        // Run task a to completion
        app.start_task("a", OutputLogs::Full)?;
        app.finish_task("a", TaskResult::Success)?;
        assert_eq!(finished(&app), 1);
        assert_eq!(running(&app), 0);

        // Call start_task on the finished task. This happens when a watch
        // rebuild starts a task that completed in a prior run but wasn't
        // moved back to planned via restart_tasks. Should move it to running.
        app.start_task("a", OutputLogs::Full)?;
        assert_eq!(running(&app), 1, "finished task should move to running");
        assert_eq!(finished(&app), 0, "task should no longer be in finished");

        Ok(())
    }

    #[test]
    fn test_pin_selection_preserves_detached_task_list_viewport() -> Result<(), Error> {
        let repo_root_tmp = tempdir().map_err(|source| {
            crate::Error::Io(turbopath::IoError::new(
                "test_pin_selection_preserves_detached_task_list_viewport",
                source,
            ))
        })?;
        let repo_root = AbsoluteSystemPathBuf::try_from(repo_root_tmp.path())
            .expect("Failed to create AbsoluteSystemPathBuf");

        let tasks: Vec<String> = (0..20).map(|i| format!("task-{i:02}")).collect();
        let mut app: App<bool> =
            App::new_for_test(10, 100, tasks, PreferenceLoader::new(&repo_root), 2048);

        app.scroll_task_list(Direction::Down)?;
        let offset = app.task_list_scroll.offset();
        assert!(app.task_list_scroll_detached);
        assert!(offset > 0);

        app.pin_selection();
        assert!(app.is_task_selection_pinned());
        assert!(
            app.task_list_scroll_detached,
            "pinning selection for log scrolling must not reset detached task-list viewport"
        );
        assert_eq!(app.task_list_scroll.offset(), offset);

        Ok(())
    }

    #[test]
    fn test_locked_search_navigation_recovers_after_selected_task_disappears() -> Result<(), Error>
    {
        let repo_root_tmp = tempdir().map_err(|source| {
            crate::Error::Io(turbopath::IoError::new(
                "test_locked_search_navigation_recovers_after_selected_task_disappears",
                source,
            ))
        })?;
        let repo_root = AbsoluteSystemPathBuf::try_from(repo_root_tmp.path())
            .expect("Failed to create AbsoluteSystemPathBuf");

        let mut app: App<bool> = App::new_for_test(
            20,
            100,
            vec![
                "app-a".to_string(),
                "app-b".to_string(),
                "app-c".to_string(),
                "other".to_string(),
            ],
            PreferenceLoader::new(&repo_root),
            2048,
        );

        app.enter_search()?;
        for ch in "app".chars() {
            app.search_enter_char(ch)?;
        }
        app.lock_search();
        assert_eq!(app.active_task()?, "app-a");

        // Watch update removes the currently selected task while keeping other matches.
        app.update_tasks(vec![
            "app-b".to_string(),
            "app-c".to_string(),
            "other".to_string(),
        ])?;
        assert!(!app.is_task_selection_pinned());

        app.next();
        assert!(app.is_task_selection_pinned());
        assert_eq!(app.active_task()?, "app-c");

        app.previous();
        assert_eq!(app.active_task()?, "app-b");

        Ok(())
    }
}
