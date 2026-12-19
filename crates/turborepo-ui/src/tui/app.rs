use std::{
    collections::BTreeMap,
    io::{self, Write},
    mem,
    sync::Arc,
    time::Duration,
};

use ratatui::{
    Frame, Terminal,
    backend::CrosstermBackend,
    layout::{Constraint, Layout},
    widgets::{Clear, TableState},
};
use tokio::{
    sync::{mpsc, oneshot},
    time::Instant,
};
use tracing::{debug, trace};
use turbopath::AbsoluteSystemPathBuf;
use turborepo_log::LogSink;
use turborepo_stdio::Stdout;

use crate::tui::popup::{popup, popup_area};

/// Maximum TUI render cadence. State changes still render on demand.
pub const FRAMERATE: Duration = Duration::from_millis(16);
const RESIZE_DEBOUNCE_DELAY: Duration = Duration::from_millis(10);
const SELECTION_AUTOSCROLL_INTERVAL: Duration = Duration::from_millis(50);
/// How long the pane footer shows "Copied to clipboard" after a copy.
const CLIPBOARD_NOTICE_DURATION: Duration = Duration::from_secs(2);

use turborepo_style::{ColorConfig, GREY};

use super::{
    AppReceiver, Debouncer, Error, Event, InputOptions, SizeInfo, TaskTable, TerminalPane,
    event::{CacheResult, Direction, OutputLogs, PaneSize, StreamScope, TaskResult},
    input,
    preferences::PreferenceLoader,
    search::SearchResults,
};
use crate::{
    ScreenGuard, TerminalSink,
    tui::{
        scroll::ScrollMomentum,
        task::{Task, TasksByStatus},
        term_output::TerminalOutput,
    },
};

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

pub struct App<W> {
    size: SizeInfo,
    tasks: BTreeMap<String, TerminalOutput<W>>,
    tasks_by_status: TasksByStatus,
    section_focus: LayoutSections,
    task_list_scroll: TableState,
    task_list_scroll_detached: bool,
    selected_task_index: usize,
    is_task_selection_pinned: bool,
    showing_help_popup: bool,
    done: bool,
    preferences: PreferenceLoader,
    scrollback_len: u64,
    log_scroll_momentum: ScrollMomentum,
    task_list_scroll_momentum: ScrollMomentum,
    log_events: Vec<turborepo_log::LogEvent>,
    showing_log_panel: bool,
    /// While set, the pane footer shows "Copied to clipboard". Cleared once
    /// the deadline passes.
    clipboard_notice_expiry: Option<Instant>,
    /// How many bytes of each task's output have already been emitted to the
    /// stream sink. Lets repeated TUI<->stream toggles backfill only the new
    /// output instead of re-printing the whole history each time.
    replayed_offsets: BTreeMap<String, usize>,
    selection_drag_task: Option<String>,
    selection_autoscroll: Option<SelectionAutoscroll>,
}

#[derive(Clone)]
struct SelectionAutoscroll {
    task: String,
    direction: Direction,
    row: u16,
    column: u16,
    next_scroll_at: Instant,
}

impl<W> App<W> {
    pub fn new(
        rows: u16,
        cols: u16,
        tasks: Vec<String>,
        preferences: PreferenceLoader,
        scrollback_len: u64,
    ) -> Result<Self, Error> {
        debug!("tasks: {tasks:?}");
        let size = SizeInfo::new(rows, cols, tasks.iter().map(|s| s.as_str()));

        // Initializes with the planned tasks
        // and will mutate as tasks change
        // to running, finished, etc.
        let mut task_list = tasks.clone().into_iter().map(Task::new).collect::<Vec<_>>();
        task_list.sort_unstable();
        task_list.dedup();

        let tasks_by_status = TasksByStatus {
            planned: task_list,
            finished: Vec::new(),
            running: Vec::new(),
        };

        let pane_rows = size.pane_rows();
        let pane_cols = size.pane_cols();

        // Attempt to load previous selection. If there isn't one, go to index 0.
        let selected_task_index = preferences
            .active_task()
            .and_then(|active_task| tasks_by_status.active_index(active_task))
            .unwrap_or(0);

        let tasks = tasks_by_status
            .task_names_in_displayed_order()
            .map(|task_name| {
                TerminalOutput::new(pane_rows, pane_cols, None, scrollback_len)
                    .map(|output| (task_name.to_owned(), output))
            })
            .collect::<Result<_, _>>()?;

        Ok(Self {
            size,
            done: false,
            section_focus: LayoutSections::TaskList,
            tasks,
            selected_task_index,
            tasks_by_status,
            task_list_scroll: TableState::default().with_selected(selected_task_index),
            task_list_scroll_detached: false,
            showing_help_popup: false,
            is_task_selection_pinned: preferences.active_task().is_some(),
            preferences,
            scrollback_len,
            log_scroll_momentum: ScrollMomentum::new(),
            task_list_scroll_momentum: ScrollMomentum::new(),
            log_events: Vec::new(),
            showing_log_panel: false,
            clipboard_notice_expiry: None,
            replayed_offsets: BTreeMap::new(),
            selection_drag_task: None,
            selection_autoscroll: None,
        })
    }

    #[cfg(test)]
    fn new_for_test(
        rows: u16,
        cols: u16,
        tasks: Vec<String>,
        preferences: PreferenceLoader,
        scrollback_len: u64,
    ) -> Self {
        Self::new(rows, cols, tasks, preferences, scrollback_len).expect("failed to initialize app")
    }

    #[cfg(test)]
    fn is_focusing_pane(&self) -> bool {
        match self.section_focus {
            LayoutSections::Pane => true,
            LayoutSections::TaskList
            | LayoutSections::Search { .. }
            | LayoutSections::SearchLocked { .. } => false,
        }
    }

    pub fn active_task(&self) -> Result<&str, Error> {
        self.tasks_by_status.task_name(self.selected_task_index)
    }

    fn input_options(&self) -> Result<InputOptions<'_>, Error> {
        let task = self.get_full_task()?;
        Ok(InputOptions {
            focus: &self.section_focus,
            has_selection: task.has_selection(),
            is_selecting: task.is_selecting(),
            is_help_popup_open: self.showing_help_popup,
            is_log_panel_open: self.showing_log_panel,
        })
    }

    fn update_sidebar_toggle(&mut self) {
        self.cancel_selection_drag();
        let value = !self.preferences.is_task_list_visible();
        self.preferences.set_is_task_list_visible(Some(value));
        // Resize terminal outputs to match new pane width
        let pane_rows = self.size.pane_rows();
        let pane_cols = self.size.pane_cols_with_sidebar(value);
        self.tasks.values_mut().for_each(|term| {
            term.resize(pane_rows, pane_cols);
        });
    }

    fn update_task_selection_pinned_state(&mut self) -> Result<(), Error> {
        // Preferences assume a pinned state when there is an active task.
        // This `None` creates "un-pinned-ness" on the next TUI startup.
        self.preferences.set_active_task(None);
        Ok(())
    }

    pub fn get_full_task(&self) -> Result<&TerminalOutput<W>, Error> {
        let active_task = self.active_task()?;
        self.tasks
            .get(active_task)
            .ok_or_else(|| Error::TaskNotFound {
                name: active_task.to_owned(),
            })
    }

    pub fn get_full_task_mut(&mut self) -> Result<&mut TerminalOutput<W>, Error> {
        // Clippy is wrong here, we need this to avoid a borrow checker error
        #[allow(clippy::unnecessary_to_owned)]
        let active_task = self.active_task()?.to_owned();
        self.tasks
            .get_mut(&active_task)
            .ok_or(Error::TaskNotFound { name: active_task })
    }

    fn cancel_selection_drag(&mut self) {
        self.selection_autoscroll = None;
        if let Some(task_name) = self.selection_drag_task.take()
            && let Some(task) = self.tasks.get_mut(&task_name)
        {
            task.cancel_selection_drag();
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
            self.is_task_selection_pinned
                .then(|| active_task.to_owned()),
        );
        Ok(())
    }

    /// Navigate to the next matching task in locked search mode, with
    /// wrap-around
    fn next_matching_task(&mut self, results: SearchResults) {
        let next_task = results
            .first_match(
                self.tasks_by_status
                    .task_names_in_displayed_order()
                    .skip(self.selected_task_index + 1),
            )
            .or_else(|| {
                // Wrap around to first match
                results.first_match(self.tasks_by_status.task_names_in_displayed_order())
            })
            .map(str::to_owned);

        if let Some(task) = next_task {
            // Safe to ignore error as we're in a navigation flow
            let _ = self.select_task(&task);
        }
    }

    /// Navigate to the previous matching task in locked search mode, with
    /// wrap-around
    fn previous_matching_task(&mut self, results: SearchResults) {
        let num_rows = self.tasks_by_status.count_all();
        let prev_task = results
            .first_match(
                self.tasks_by_status
                    .task_names_in_displayed_order()
                    .rev()
                    .skip(num_rows - self.selected_task_index),
            )
            .or_else(|| {
                // Wrap around to last match
                results.first_match(self.tasks_by_status.task_names_in_displayed_order().rev())
            })
            .map(str::to_owned);

        if let Some(task) = prev_task {
            // Safe to ignore error as we're in a navigation flow
            let _ = self.select_task(&task);
        }
    }

    #[tracing::instrument(skip(self))]
    pub fn next(&mut self) {
        let num_rows = self.tasks_by_status.count_all();
        if num_rows == 0 {
            return;
        }

        if let LayoutSections::SearchLocked { results } = &self.section_focus {
            self.next_matching_task(results.clone());
        } else {
            self.selected_task_index = (self.selected_task_index + 1) % num_rows;
            self.task_list_scroll.select(Some(self.selected_task_index));
            self.reattach_task_list_scroll();
        }

        self.cancel_selection_drag_if_task_changed();
        self.is_task_selection_pinned = true;
        self.persist_active_task().ok();
    }

    #[tracing::instrument(skip(self))]
    pub fn previous(&mut self) {
        let num_rows = self.tasks_by_status.count_all();
        if num_rows == 0 {
            return;
        }

        if let LayoutSections::SearchLocked { results } = &self.section_focus {
            self.previous_matching_task(results.clone());
        } else {
            self.selected_task_index = self
                .selected_task_index
                .checked_sub(1)
                .unwrap_or(num_rows - 1);
            self.task_list_scroll.select(Some(self.selected_task_index));
            self.reattach_task_list_scroll();
        }

        self.cancel_selection_drag_if_task_changed();
        self.is_task_selection_pinned = true;
        self.persist_active_task().ok();
    }

    fn scroll_task_list(&mut self, direction: Direction) -> Result<(), Error> {
        let lines = self.task_list_scroll_momentum.on_scroll_event(direction);
        let visible_rows = usize::from(self.size.task_list_visible_task_rows());
        let max_offset = self
            .tasks_by_status
            .count_all()
            .saturating_sub(visible_rows);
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
    pub fn scroll_terminal_output(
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

    pub fn scroll_terminal_output_by_page(&mut self, direction: Direction) -> Result<(), Error> {
        let pane_rows = self.size.pane_rows();
        let task = self.get_full_task_mut()?;
        // Scroll by the height of the terminal pane
        task.scroll_by(direction, usize::from(pane_rows))?;

        Ok(())
    }

    pub fn enter_search(&mut self) -> Result<(), Error> {
        self.cancel_selection_drag();
        // Ensure task list is visible when searching
        if !self.preferences.is_task_list_visible() {
            self.preferences.set_is_task_list_visible(Some(true));
        }

        self.section_focus = LayoutSections::Search {
            previous_selection: self.active_task()?.to_string(),
            results: SearchResults::new(&self.tasks_by_status),
        };
        // We set scroll as we want to keep the current selection
        self.is_task_selection_pinned = true;
        Ok(())
    }

    pub fn exit_search(&mut self, restore_scroll: bool) {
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

    pub fn lock_search(&mut self) {
        self.cancel_selection_drag();
        if let LayoutSections::Search { results, .. } = &self.section_focus {
            self.section_focus = LayoutSections::SearchLocked {
                results: results.clone(),
            };
        }
    }

    pub fn search_scroll(&mut self, direction: Direction) -> Result<(), Error> {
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

    pub fn search_enter_char(&mut self, c: char) -> Result<(), Error> {
        self.cancel_selection_drag();
        let LayoutSections::Search { results, .. } = &mut self.section_focus else {
            debug!("modifying search query while not searching");
            return Ok(());
        };
        results.modify_query(|s| s.push(c));
        self.update_search_results();
        Ok(())
    }

    pub fn search_remove_char(&mut self) -> Result<(), Error> {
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
                self.tasks_by_status
                    .task_names_in_displayed_order()
                    .skip(self.selected_task_index),
            )
            .or_else(|| results.first_match(self.tasks_by_status.task_names_in_displayed_order()))
        {
            let new_selection = result.to_owned();
            self.is_task_selection_pinned = true;
            if let Err(error) = self.select_task(&new_selection) {
                debug!("failed to select search result: {error}");
            }
        }
    }

    /// Mark the given task as started.
    /// If planned, pulls it from planned tasks and starts it.
    /// If finished, removes from finished and starts again as new task.
    #[tracing::instrument(skip(self, output_logs))]
    pub fn start_task(&mut self, task: &str, output_logs: OutputLogs) -> Result<(), Error> {
        debug!("starting {task}");
        // Name of currently highlighted task.
        // We will use this after the order switches.
        let highlighted_task = self
            .tasks_by_status
            .task_name(self.selected_task_index)?
            .to_string();

        let mut found_task = false;

        if let Some(planned_idx) = self
            .tasks_by_status
            .planned
            .iter()
            .position(|planned| planned.name() == task)
        {
            let planned = self.tasks_by_status.planned.remove(planned_idx);
            let running = planned.start();
            self.tasks_by_status.running.push(running);

            found_task = true;
        }

        if !found_task {
            // Task might already be running or finished (e.g., from a concurrent
            // watch run that hasn't fully stopped yet, or from in-flight events
            // of a prior run). Handle gracefully instead of crashing the TUI.
            let in_running = self
                .tasks_by_status
                .running
                .iter()
                .any(|t| t.name() == task);
            let in_finished = self
                .tasks_by_status
                .finished
                .iter()
                .any(|t| t.name() == task);
            if !in_running && !in_finished {
                return Err(Error::TaskNotFound { name: task.into() });
            }
            if in_finished
                && let Some(idx) = self
                    .tasks_by_status
                    .finished
                    .iter()
                    .position(|t| t.name() == task)
            {
                let finished = self.tasks_by_status.finished.remove(idx);
                self.tasks_by_status
                    .running
                    .push(finished.restart().start());
            }
        }
        self.tasks
            .get_mut(task)
            .ok_or_else(|| Error::TaskNotFound { name: task.into() })?
            .output_logs = Some(output_logs);

        // If user hasn't interacted, keep highlighting top-most task in list.
        self.select_task(&highlighted_task)?;

        Ok(())
    }

    /// Mark the given running or planned task as finished.
    ///
    /// A task is only marked as started once its process actually spawns,
    /// so cache hits legitimately finish straight from the planned state —
    /// they never ran. Errors if the task is unknown or already finished.
    #[tracing::instrument(skip(self, result))]
    pub fn finish_task(&mut self, task: &str, result: TaskResult) -> Result<(), Error> {
        debug!("finishing task {task}");
        // Name of currently highlighted task.
        // We will use this after the order switches.
        let highlighted_task = self
            .tasks_by_status
            .task_name(self.selected_task_index)?
            .to_string();

        let finished = if let Some(running_idx) = self
            .tasks_by_status
            .running
            .iter()
            .position(|running| running.name() == task)
        {
            self.tasks_by_status
                .running
                .remove(running_idx)
                .finish(result)
        } else {
            let planned_idx = self
                .tasks_by_status
                .planned
                .iter()
                .position(|planned| planned.name() == task)
                .ok_or_else(|| Error::TaskNotFound { name: task.into() })?;
            // start().finish() back to back: a task that never ran has a
            // (truthful) zero duration.
            self.tasks_by_status
                .planned
                .remove(planned_idx)
                .start()
                .finish(result)
        };
        self.tasks_by_status.insert_finished_task(finished);

        self.tasks
            .get_mut(task)
            .ok_or_else(|| Error::TaskNotFound { name: task.into() })?
            .task_result = Some(result);

        // Find the highlighted task from before the list movement in the new list.
        self.select_task(&highlighted_task)?;

        Ok(())
    }

    pub fn has_stdin(&self) -> Result<bool, Error> {
        if let Some(term) = self.tasks.get(self.active_task()?) {
            Ok(term.stdin.is_some())
        } else {
            Ok(false)
        }
    }

    pub fn interact(&mut self) -> Result<(), Error> {
        if matches!(self.section_focus, LayoutSections::Pane) {
            self.section_focus = LayoutSections::TaskList
        } else if self.has_stdin()? {
            self.section_focus = LayoutSections::Pane;
        }
        Ok(())
    }

    #[tracing::instrument(skip(self))]
    pub fn update_tasks(&mut self, tasks: Vec<String>) -> Result<(), Error> {
        if tasks.is_empty() {
            debug!("got request to update task list to empty list, ignoring request");
            return Ok(());
        }
        debug!("updating task list: {tasks:?}");
        let highlighted_task = self.active_task()?.to_owned();
        // Make sure all tasks have a terminal output
        let pane_cols = self
            .size
            .pane_cols_with_sidebar(self.preferences.is_task_list_visible());
        for task in &tasks {
            if !self.tasks.contains_key(task) {
                self.tasks.insert(
                    task.clone(),
                    TerminalOutput::new(
                        self.size.pane_rows(),
                        pane_cols,
                        None,
                        self.scrollback_len,
                    )?,
                );
            }
        }
        // Trim the terminal output to only tasks that exist in new list
        self.tasks.retain(|name, _| tasks.contains(name));
        // Update task list
        let mut task_list = tasks.into_iter().map(Task::new).collect::<Vec<_>>();
        task_list.sort_unstable();
        task_list.dedup();
        self.tasks_by_status = TasksByStatus {
            planned: task_list,
            running: Default::default(),
            finished: Default::default(),
        };

        // Task that was selected may have been removed, go back to top if this happens
        if self.select_task(&highlighted_task).is_err() {
            trace!("{highlighted_task} was removed from list");
            self.reset_scroll();
        }

        match &mut self.section_focus {
            LayoutSections::Search { results, .. }
            | LayoutSections::SearchLocked { results, .. } => {
                results.update_tasks(&self.tasks_by_status);
            }
            _ => {}
        }
        self.update_search_results();

        Ok(())
    }

    #[tracing::instrument(skip(self))]
    pub fn restart_tasks(&mut self, tasks: Vec<String>) -> Result<(), Error> {
        debug!("tasks to reset: {tasks:?}");
        let highlighted_task = self.active_task()?.to_owned();
        // Make sure all tasks have a terminal output
        let pane_cols = self
            .size
            .pane_cols_with_sidebar(self.preferences.is_task_list_visible());
        for task in &tasks {
            if !self.tasks.contains_key(task) {
                self.tasks.insert(
                    task.clone(),
                    TerminalOutput::new(
                        self.size.pane_rows(),
                        pane_cols,
                        None,
                        self.scrollback_len,
                    )?,
                );
            }
        }

        self.tasks_by_status
            .restart_tasks(tasks.iter().map(|s| s.as_str()));

        match &mut self.section_focus {
            LayoutSections::Search { results, .. }
            | LayoutSections::SearchLocked { results, .. } => {
                results.update_tasks(&self.tasks_by_status);
            }
            _ => {}
        }

        if self.select_task(&highlighted_task).is_err() {
            debug!("was unable to find {highlighted_task} after restart");
            self.reset_scroll();
        }

        Ok(())
    }

    /// Persist all task output to the after closing the TUI
    pub fn persist_tasks(&mut self, started_tasks: Vec<String>) -> std::io::Result<()> {
        for (task_name, task) in started_tasks.into_iter().filter_map(|started_task| {
            (Some(started_task.clone())).zip(self.tasks.get(&started_task))
        }) {
            task.persist_screen(&task_name)?;
        }
        Ok(())
    }

    /// Write the run summary (Tasks/Cached/Time) to stdout after TUI cleanup.
    ///
    /// These events were emitted by `ExecutionSummary::print()` while the TUI
    /// owned the screen. They're already stored in `self.log_events` with ANSI
    /// color codes baked in — we just need to replay the `Subsystem::Summary`
    /// subset to the terminal now that we've left the alternate screen.
    pub fn persist_summary(&self) -> std::io::Result<()> {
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
    /// A per-task watermark tracks how many bytes have already been emitted to
    /// the sink, so repeated TUI<->stream toggles only backfill the output
    /// produced since the previous excursion rather than re-printing the whole
    /// history each time. If a task's buffer shrinks (e.g. logs were cleared)
    /// the watermark resets and the remaining output is replayed in full.
    pub fn replay_to_sink(&mut self, sink: &TerminalSink, filter: Option<&str>) {
        for task_name in self.tasks_by_status.tasks_started() {
            if filter.is_some_and(|selected| selected != task_name) {
                continue;
            }
            let Some(task) = self.tasks.get_mut(&task_name) else {
                continue;
            };
            let total = task.output_len();
            let already = replay_offset(self.replayed_offsets.get(&task_name).copied(), total);

            if already >= total {
                self.replayed_offsets.insert(task_name.clone(), total);
                continue;
            }
            let pending = task.read_output_from(already);
            self.replayed_offsets.insert(task_name.clone(), total);

            sink.task_output(&task_name, turborepo_log::OutputChannel::Stdout, &pending);
        }
    }

    #[tracing::instrument(skip(self))]
    pub fn set_status(
        &mut self,
        task: String,
        status: String,
        result: CacheResult,
        output_logs: OutputLogs,
    ) -> Result<(), Error> {
        let task = self
            .tasks
            .get_mut(&task)
            .ok_or_else(|| Error::TaskNotFound {
                name: task.to_owned(),
            })?;
        task.status = Some(status);
        task.cache_result = Some(result);
        // Cache hits finish without ever starting, so `StartTask` cannot be
        // relied on to deliver the output verbosity before persistence.
        task.output_logs = Some(output_logs);
        Ok(())
    }

    pub fn handle_mouse(&mut self, event: crossterm::event::MouseEvent) -> Result<(), Error> {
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
                self.is_task_selection_pinned = true;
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

    fn tick_selection_autoscroll(&mut self, now: Instant) -> Result<bool, Error> {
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
        if index >= self.tasks_by_status.count_all() {
            return;
        }
        self.selected_task_index = index;
        self.task_list_scroll.select(Some(index));
        self.reattach_task_list_scroll();
        self.is_task_selection_pinned = true;
        self.persist_active_task().ok();
    }

    pub fn copy_selection(&mut self) -> Result<(), Error> {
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
    fn clear_expired_clipboard_notice(&mut self) -> bool {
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
        if !self.is_task_selection_pinned {
            self.cancel_selection_drag_if_task_changed();
            return Ok(());
        }

        let Some(new_index_to_highlight) = self
            .tasks_by_status
            .task_names_in_displayed_order()
            .position(|task| task == task_name)
        else {
            return Err(Error::TaskNotFound {
                name: task_name.to_owned(),
            });
        };
        self.selected_task_index = new_index_to_highlight;
        self.task_list_scroll.select(Some(new_index_to_highlight));
        self.reattach_task_list_scroll();
        self.cancel_selection_drag_if_task_changed();

        Ok(())
    }

    /// Resets scroll state
    pub fn reset_scroll(&mut self) {
        self.is_task_selection_pinned = false;
        self.task_list_scroll.select(Some(0));
        self.reattach_task_list_scroll();
        self.selected_task_index = 0;
        self.cancel_selection_drag_if_task_changed();
    }

    pub fn resize(&mut self, rows: u16, cols: u16) {
        self.cancel_selection_drag();
        self.size.resize(rows, cols);
        let pane_rows = self.size.pane_rows();
        let pane_cols = self
            .size
            .pane_cols_with_sidebar(self.preferences.is_task_list_visible());
        self.tasks.values_mut().for_each(|term| {
            term.resize(pane_rows, pane_cols);
        })
    }

    pub fn jump_to_logs_top(&mut self) -> Result<(), Error> {
        let task = self.get_full_task_mut()?;
        task.scroll_to_top()?;
        Ok(())
    }

    pub fn jump_to_logs_bottom(&mut self) -> Result<(), Error> {
        let task = self.get_full_task_mut()?;
        task.scroll_to_bottom()?;
        Ok(())
    }

    pub fn clear_task_logs(&mut self) -> Result<(), Error> {
        self.cancel_selection_drag();
        let task = self.get_full_task_mut()?;
        task.clear_logs();
        Ok(())
    }
}

impl<W: Write> App<W> {
    /// Insert a stdin to be associated with a task
    pub fn insert_stdin(&mut self, task: &str, stdin: Option<W>) -> Result<(), Error> {
        let task = self
            .tasks
            .get_mut(task)
            .ok_or_else(|| Error::TaskNotFound {
                name: task.to_owned(),
            })?;
        task.stdin = stdin;
        Ok(())
    }

    #[tracing::instrument(skip_all)]
    pub fn forward_input(&mut self, bytes: &[u8]) -> Result<(), Error> {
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
    pub fn process_output(&mut self, task: &str, output: &[u8]) -> Result<(), Error> {
        let task_output = self
            .tasks
            .get_mut(task)
            .ok_or_else(|| Error::TaskNotFound {
                name: task.to_owned(),
            })?;
        task_output.process(output);
        Ok(())
    }
}

/// Logical display state of the render loop.
///
/// The user can switch between the interactive TUI (alternate screen) and
/// streamed plain logs (main screen) repeatedly within one invocation. The
/// allocated ratatui `Terminal` is kept alive across stream excursions; only
/// the alternate-screen escape sequences are toggled. Raw mode stays enabled
/// the whole time (decoupled from this state) so the toggle hotkey is always
/// catchable.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum DisplayState {
    /// Nothing rendered yet (before the first non-cached task starts).
    Inactive,
    /// TUI is active and owns the alternate screen.
    Tui,
    /// Streaming plain logs to the main screen via `TerminalSink`.
    Streaming,
}

/// Handle the rendering of the `App` widget based on events received by
/// `receiver`
pub async fn run_app(
    tasks: Vec<String>,
    receiver: AppReceiver,
    color_config: ColorConfig,
    repo_root: &AbsoluteSystemPathBuf,
    scrollback_len: u64,
    interrupt: Option<Arc<dyn Fn() + Send + Sync>>,
    mut screen: ScreenGuard,
) -> Result<(), Error> {
    // Get terminal size before potentially entering alternate screen
    let size = crossterm::terminal::size()?;
    let preferences = PreferenceLoader::new(repo_root);

    let mut app: App<Box<dyn io::Write + Send>> =
        App::new(size.1, size.0, tasks, preferences, scrollback_len)?;
    let (crossterm_tx, crossterm_rx) = mpsc::channel(1024);
    input::start_crossterm_stream(crossterm_tx);

    // Terminal is lazily initialized - only started when a non-cached task runs.
    // Once allocated it is kept alive across TUI<->stream toggles.
    let mut terminal: Option<Terminal<CrosstermBackend<Stdout>>> = None;
    let mut display = DisplayState::Inactive;
    // Raw mode is enabled once on first activation and disabled once at the end.
    let mut raw_mode_enabled = false;

    let (result, callback) = match run_app_inner(
        &mut terminal,
        &mut display,
        &mut raw_mode_enabled,
        &mut app,
        receiver,
        crossterm_rx,
        color_config,
        interrupt.as_deref(),
        &mut screen,
    )
    .await
    {
        Ok(callback) => (Ok(()), callback),
        Err(err) => {
            debug!("tui shutting down: {err}");
            (Err(err), None)
        }
    };

    let cleanup_result = final_cleanup(
        terminal,
        display,
        raw_mode_enabled,
        app,
        callback,
        &mut screen,
    );

    // Safety net for racy shutdowns: if any restore step failed (or startup
    // failed partway), fall back to raw escape sequences so we never exit
    // leaving the user's terminal in the alternate screen or raw mode. This is
    // a flag-gated no-op when cleanup fully succeeded.
    super::panic_handler::restore_terminal_best_effort();

    cleanup_result?;
    result
}

/// Spawn the TUI on a dedicated thread.
///
/// Ghostty's terminal types are `!Send`, so the TUI must not run on the main
/// Tokio worker pool. This helper owns a single-threaded runtime on a dedicated
/// OS thread and returns a `JoinHandle` that can be awaited from any task.
pub fn spawn_run_app(
    tasks: Vec<String>,
    receiver: AppReceiver,
    color_config: ColorConfig,
    repo_root: AbsoluteSystemPathBuf,
    scrollback_len: u64,
    interrupt: Option<Arc<dyn Fn() + Send + Sync>>,
    terminal_sink: Arc<TerminalSink>,
) -> Result<tokio::task::JoinHandle<Result<(), crate::Error>>, Error> {
    let screen = terminal_sink
        .try_acquire_screen()
        .ok_or(Error::ScreenAlreadyOwned)?;
    let (done_tx, done_rx) = oneshot::channel();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;

    std::thread::Builder::new()
        .name("turbo-tui".into())
        .spawn(move || {
            let result = runtime.block_on(run_app(
                tasks,
                receiver,
                color_config,
                &repo_root,
                scrollback_len,
                interrupt,
                screen,
            ));
            done_tx.send(result).ok();
        })
        .map_err(Error::ThreadSpawn)?;

    Ok(tokio::spawn(async move {
        done_rx
            .await
            .map_err(|_| Error::ThreadJoin)?
            .map_err(crate::Error::Tui)
    }))
}

/// Determine where to resume replaying a task's buffered output, given the
/// byte count emitted on a previous excursion (`previous`) and the task's
/// current buffer length (`len`).
///
/// Returns `previous` when the buffer has only grown, so repeated toggles
/// backfill only the new output. Returns `0` when the buffer shrank below the
/// watermark (e.g. logs were cleared), so the remaining output replays in
/// full.
fn replay_offset(previous: Option<usize>, len: usize) -> usize {
    previous.filter(|&offset| offset <= len).unwrap_or(0)
}

/// Check if an event indicates we need to start rendering the TUI.
/// We start rendering when we receive a cache miss (meaning a task will
/// actually run) or when tasks are updated (which only happens in watch mode,
/// where the TUI must always render so the user can see status and interact).
fn should_start_terminal(event: &Event) -> bool {
    matches!(
        event,
        Event::Status {
            result: CacheResult::Miss,
            ..
        } | Event::UpdateTasks { .. }
    )
}

// Break out inner loop so we can use `?` without worrying about cleaning up the
// terminal.
#[expect(clippy::too_many_arguments)]
async fn run_app_inner(
    terminal: &mut Option<Terminal<CrosstermBackend<Stdout>>>,
    display: &mut DisplayState,
    raw_mode_enabled: &mut bool,
    app: &mut App<Box<dyn io::Write + Send>>,
    mut receiver: AppReceiver,
    mut crossterm_rx: mpsc::Receiver<crossterm::event::Event>,
    color_config: ColorConfig,
    interrupt: Option<&(dyn Fn() + Send + Sync)>,
    screen: &mut ScreenGuard,
) -> Result<Option<oneshot::Sender<()>>, Error> {
    let mut last_render = Instant::now();
    let mut resize_debouncer = Debouncer::new(RESIZE_DEBOUNCE_DELAY);
    let mut callback = None;
    let mut needs_rerender = true;

    while let Some(polled) = poll(
        app.input_options()?,
        &mut receiver,
        &mut crossterm_rx,
        next_deadline(
            app,
            &resize_debouncer,
            *display,
            needs_rerender,
            last_render,
        ),
    )
    .await
    {
        let now = Instant::now();
        if matches!(polled, PollResult::Deadline) {
            if app.tick_selection_autoscroll(now)? {
                needs_rerender = true;
            }
            if app.clear_expired_clipboard_notice() {
                needs_rerender = true;
            }
        }

        if let PollResult::Event(event) = polled {
            // Check if we need to start the terminal (on first cache miss). The
            // first activation always enters the TUI (the default mode).
            if *display == DisplayState::Inactive && should_start_terminal(&event) {
                if !*raw_mode_enabled {
                    enable_input(color_config, screen)?;
                    *raw_mode_enabled = true;
                }
                enter_alt_screen(terminal)?;
                *display = DisplayState::Tui;
                // Render initial state to paint the screen
                if let Some(terminal) = terminal.as_mut() {
                    terminal.draw(|f| view(app, f))?;
                }
                last_render = Instant::now();
            }

            // Toggling between TUI and streamed logs has terminal/sink side effects
            // that must happen here (not in `update`, which only mutates `App`).
            if let Event::ToggleStream { scope } = &event {
                handle_toggle_stream(terminal, display, app, screen, scope, color_config)?;
                last_render = Instant::now();
                continue;
            }

            needs_rerender = true;
            let mut event = Some(event);
            let mut resize_event = None;
            if matches!(event, Some(Event::Resize { .. }))
                && let Some(event) = event.take()
            {
                resize_event = resize_debouncer.update(event);
            }
            if let Some(resize) = resize_event.take().or_else(|| resize_debouncer.query()) {
                // If we got a resize event, make sure to update ratatui backend even
                // while streaming, so the view is correct when we return to the TUI.
                if let Some(term) = terminal.as_mut() {
                    term.autoresize()?;
                }
                update(app, resize, interrupt)?;
            }
            if let Some(event) = event {
                callback = update(app, event, interrupt)?;
                if callback.is_some() {
                    drain_after_stop(terminal, *display, app, &mut receiver, &mut last_render)
                        .await?;
                    break;
                }
                if app.done {
                    break;
                }
            }
        }

        if let Some(resize) = resize_debouncer.query() {
            if let Some(term) = terminal.as_mut() {
                term.autoresize()?;
            }
            update(app, resize, interrupt)?;
            needs_rerender = true;
        }

        // Only render the TUI when it owns the screen. While streaming, the
        // `TerminalSink` produces output directly and we must not draw.
        if *display == DisplayState::Tui
            && let Some(term) = terminal.as_mut()
            && FRAMERATE <= last_render.elapsed()
            && needs_rerender
        {
            term.draw(|f| view(app, f))?;
            last_render = Instant::now();
            needs_rerender = false;
        }
    }

    Ok(callback)
}

/// Switch between the TUI and streamed logs. The allocated `Terminal` is kept
/// alive; only the alternate screen and the screen guard state are toggled.
fn handle_toggle_stream(
    terminal: &mut Option<Terminal<CrosstermBackend<Stdout>>>,
    display: &mut DisplayState,
    app: &mut App<Box<dyn io::Write + Send>>,
    screen: &mut ScreenGuard,
    scope: &StreamScope,
    color_config: ColorConfig,
) -> Result<(), Error> {
    app.cancel_selection_drag();
    match *display {
        DisplayState::Tui => {
            let Some(term) = terminal.as_mut() else {
                return Ok(());
            };
            // Capture the selected task before leaving the TUI.
            let filter = match scope {
                StreamScope::All => None,
                StreamScope::SelectedTask => app.active_task().ok().map(|task| task.to_owned()),
            };
            leave_alt_screen(term)?;
            screen.stream(filter.clone());
            print_stream_banner(color_config, filter.as_deref());
            // Backfill the history printed while the TUI owned the screen so
            // the user sees the full log, not just output from this moment on.
            app.replay_to_sink(screen.sink(), filter.as_deref());
            *display = DisplayState::Streaming;
        }
        DisplayState::Streaming => {
            // Stop streaming before re-entering the alternate screen so the two
            // writers never contend for stdout.
            screen.take_screen();
            enter_alt_screen(terminal)?;
            if let Some(term) = terminal.as_mut() {
                term.draw(|f| view(app, f))?;
            }
            *display = DisplayState::Tui;
        }
        // Nothing is rendering yet; ignore until the first task runs.
        DisplayState::Inactive => {}
    }
    Ok(())
}

/// Print a light-grey line marking the boundary where streamed logs begin.
/// Always uses `\r\n` because raw mode is enabled whenever we stream.
fn print_stream_banner(color_config: ColorConfig, task: Option<&str>) {
    let label = match task {
        Some(task) => format!("Streaming logs for {task}. Press h to return to the TUI."),
        None => "Streaming logs for all tasks. Press s to return to the TUI.".to_string(),
    };
    let styled = color_config.apply(GREY.apply_to(label));
    let mut stdout = turborepo_stdio::stdout();
    let _ = write!(stdout, "\r\n{styled}\r\n");
    let _ = stdout.flush();
}

async fn drain_after_stop(
    terminal: &mut Option<Terminal<CrosstermBackend<Stdout>>>,
    display: DisplayState,
    app: &mut App<Box<dyn io::Write + Send>>,
    receiver: &mut AppReceiver,
    last_render: &mut Instant,
) -> Result<(), Error> {
    receiver.close();
    let mut needs_rerender = false;
    // Only draw if the TUI currently owns the screen; while streaming the
    // `TerminalSink` has already emitted everything.
    let drawing = display == DisplayState::Tui;

    while let Some(event) = receiver.recv().await {
        needs_rerender = true;
        update(app, event, None)?;

        if drawing
            && let Some(term) = terminal.as_mut()
            && FRAMERATE <= last_render.elapsed()
            && needs_rerender
        {
            term.draw(|f| view(app, f))?;
            *last_render = Instant::now();
            needs_rerender = false;
        }
    }

    if drawing
        && let Some(term) = terminal.as_mut()
        && needs_rerender
    {
        term.draw(|f| view(app, f))?;
        *last_render = Instant::now();
    }

    app.done = true;
    Ok(())
}

enum PollResult {
    Event(Event),
    Deadline,
}

fn next_deadline(
    app: &App<Box<dyn io::Write + Send>>,
    resize_debouncer: &Debouncer<Event>,
    display: DisplayState,
    needs_rerender: bool,
    last_render: Instant,
) -> Option<Instant> {
    [
        app.selection_autoscroll
            .as_ref()
            .map(|scroll| scroll.next_scroll_at),
        app.clipboard_notice_expiry,
        resize_debouncer.deadline().map(Instant::from_std),
        (display == DisplayState::Tui && needs_rerender).then_some(last_render + FRAMERATE),
    ]
    .into_iter()
    .flatten()
    .min()
}

/// Wait for an application event, terminal input, or the next locally-owned
/// deadline. Returns `None` only once the application event channel is closed.
async fn poll(
    input_options: InputOptions<'_>,
    receiver: &mut AppReceiver,
    crossterm_rx: &mut mpsc::Receiver<crossterm::event::Event>,
    deadline: Option<Instant>,
) -> Option<PollResult> {
    loop {
        let sleep_until = tokio::time::sleep_until(
            deadline.unwrap_or_else(|| Instant::now() + Duration::from_secs(86_400)),
        );
        tokio::pin!(sleep_until);

        tokio::select! {
            () = &mut sleep_until, if deadline.is_some() => return Some(PollResult::Deadline),
            event = receiver.recv() => return event.map(PollResult::Event),
            event = crossterm_rx.recv(), if !crossterm_rx.is_closed() => {
                if let Some(event) = event.and_then(|event| input_options.handle_crossterm_event(event)) {
                    return Some(PollResult::Event(event));
                }
            }
        }
    }
}

const MIN_HEIGHT: u16 = 10;
const MIN_WIDTH: u16 = 20;

pub fn terminal_big_enough() -> Result<bool, Error> {
    let (width, height) = crossterm::terminal::size()?;
    Ok(width >= MIN_WIDTH && height >= MIN_HEIGHT)
}

/// Enable raw mode and configure color output. Called once, lazily, the first
/// time the render loop takes ownership of terminal input. Raw mode then stays
/// on for the rest of the run (across TUI<->stream toggles) so the toggle
/// hotkey is always catchable.
#[tracing::instrument(skip(screen))]
fn enable_input(color_config: ColorConfig, screen: &mut ScreenGuard) -> io::Result<()> {
    if color_config.should_strip_ansi() {
        crossterm::style::force_color_output(false);
    }
    crossterm::terminal::enable_raw_mode()?;
    // Stream output must be `\r\n`-normalized while raw mode is on.
    screen.set_raw_terminal(true);
    super::panic_handler::set_raw_mode_enabled();
    Ok(())
}

/// Enter the alternate screen, building the ratatui `Terminal` on first use and
/// reusing it (forcing a full repaint) on subsequent re-entries. Does not touch
/// raw mode.
fn enter_alt_screen(terminal: &mut Option<Terminal<CrosstermBackend<Stdout>>>) -> io::Result<()> {
    let mut stdout = turborepo_stdio::stdout();
    // Ensure all pending writes are flushed before we switch to alternative screen
    stdout.flush()?;

    // Track terminal-state modification before issuing the commands: if the
    // execute partially applies (e.g. mouse capture enabled but the flush
    // fails), cleanup must still attempt restoration. Best-effort cleanup
    // tolerates disabling state that was never enabled.
    super::panic_handler::set_mouse_capture_enabled();
    super::panic_handler::set_tui_active();
    crossterm::execute!(
        stdout,
        crossterm::event::EnableMouseCapture,
        crossterm::terminal::EnterAlternateScreen
    )?;

    match terminal.as_mut() {
        // Re-entering after a stream excursion: force a full repaint.
        Some(term) => {
            clear_without_cursor_query(term)?;
            term.hide_cursor()?;
        }
        None => {
            let backend = CrosstermBackend::new(stdout);
            let mut term = Terminal::with_options(
                backend,
                ratatui::TerminalOptions {
                    viewport: ratatui::Viewport::Fullscreen,
                },
            )?;
            term.hide_cursor()?;
            *terminal = Some(term);
        }
    }

    Ok(())
}

/// Record `result` into `first_error`, keeping the earliest failure.
///
/// Terminal restoration must be best-effort: aborting a restore sequence
/// halfway (e.g. because the terminal went away during a racy shutdown) would
/// leave the user's terminal stuck in the alternate screen, raw mode, or with
/// mouse capture enabled. Each step is attempted regardless of earlier
/// failures and the first error is surfaced at the end.
fn record_restore_error(first_error: &mut Option<io::Error>, result: io::Result<()>) {
    if let Err(err) = result
        && first_error.is_none()
    {
        *first_error = Some(err);
    }
}

/// Clear the backend without querying the cursor position. Ratatui's
/// `Terminal::clear` queries the terminal in 0.30.2, which can race with our
/// input reader (and block in terminal emulators that don't answer). Swapping
/// buffers forces a full repaint when we re-enter the alternate screen.
fn clear_without_cursor_query(terminal: &mut Terminal<CrosstermBackend<Stdout>>) -> io::Result<()> {
    ratatui::backend::Backend::clear(terminal.backend_mut())?;
    terminal.swap_buffers();
    Ok(())
}

/// Leave the alternate screen, returning to the main screen with the cursor
/// visible and mouse capture off (so native terminal scrollback/selection
/// works while streaming). Does not touch raw mode.
///
/// Restoration is best-effort: every step runs even if an earlier one fails,
/// and the first error is returned. State-tracking flags are only cleared when
/// the corresponding step succeeds, so the panic handler or the caller's
/// fallback can re-attempt restoration.
fn leave_alt_screen(terminal: &mut Terminal<CrosstermBackend<Stdout>>) -> io::Result<()> {
    let mut first_error = None;

    record_restore_error(&mut first_error, clear_without_cursor_query(terminal));

    // On Windows, we must only call DisableMouseCapture if EnableMouseCapture
    // was called first, because crossterm requires the original console mode
    // to be saved before it can be restored. Calling DisableMouseCapture without
    // first calling EnableMouseCapture causes "Initial console modes not set"
    // error.
    //
    // On Unix, we can safely always disable mouse capture as it uses escape
    // sequences that are idempotent.
    //
    // Mouse capture and the alternate screen are restored in separate steps so
    // a failure in one cannot prevent the other.
    #[cfg(windows)]
    let disable_mouse_capture = super::panic_handler::is_mouse_capture_enabled();
    #[cfg(not(windows))]
    let disable_mouse_capture = true;

    if disable_mouse_capture {
        let result = crossterm::execute!(
            terminal.backend_mut(),
            crossterm::event::DisableMouseCapture
        );
        if result.is_ok() {
            super::panic_handler::set_mouse_capture_disabled();
        }
        record_restore_error(&mut first_error, result);
    }

    let leave_result = crossterm::execute!(
        terminal.backend_mut(),
        crossterm::terminal::LeaveAlternateScreen
    );
    if leave_result.is_ok() {
        // TUI no longer owns the screen; a panic now should not try to leave
        // the alternate screen.
        super::panic_handler::set_tui_inactive();
    }
    record_restore_error(&mut first_error, leave_result);

    record_restore_error(&mut first_error, terminal.show_cursor());
    record_restore_error(&mut first_error, terminal.backend_mut().flush());

    match first_error {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

/// Restores terminal to expected state at the end of the run, handling both the
/// case where we exit from the TUI (must leave the alternate screen) and from
/// streamed logs (already on the main screen).
///
/// Cleanup is best-effort: every step runs even if an earlier one fails, and
/// the first error is returned. State-tracking flags are only cleared when the
/// corresponding restore step succeeds, so `restore_terminal_best_effort` can
/// re-attempt whatever is still outstanding.
#[tracing::instrument(skip_all)]
fn final_cleanup(
    terminal: Option<Terminal<CrosstermBackend<Stdout>>>,
    display: DisplayState,
    raw_mode_enabled: bool,
    mut app: App<Box<dyn io::Write + Send>>,
    callback: Option<oneshot::Sender<()>>,
    screen: &mut ScreenGuard,
) -> io::Result<()> {
    let mut first_error = None;

    if let Some(mut terminal) = terminal
        && display == DisplayState::Tui
    {
        // Only leave the alternate screen if we're currently in it. When
        // streaming we're already on the main screen with the cursor shown.
        record_restore_error(&mut first_error, leave_alt_screen(&mut terminal));
    }

    // Keep the stream sink silent and clear any task filter while persisted
    // output and summary are written directly to stdout.
    screen.take_screen();

    let tasks_started = app.tasks_by_status.tasks_started();
    record_restore_error(&mut first_error, app.persist_tasks(tasks_started));
    record_restore_error(&mut first_error, app.persist_summary());
    app.preferences.flush_to_disk().ok();

    if raw_mode_enabled {
        screen.set_raw_terminal(false);
        let raw_result = crossterm::terminal::disable_raw_mode();
        if raw_result.is_ok() {
            super::panic_handler::set_raw_mode_disabled();
        }
        record_restore_error(&mut first_error, raw_result);
    }

    // We can close the channel now that terminal restoration has been
    // attempted. Note that on failure the panic-handler flags stay set so the
    // caller can fall back to restoring with raw escape sequences.
    drop(callback);

    match first_error {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

fn update(
    app: &mut App<Box<dyn io::Write + Send>>,
    event: Event,
    interrupt: Option<&(dyn Fn() + Send + Sync)>,
) -> Result<Option<oneshot::Sender<()>>, Error> {
    match event {
        Event::LogEvent(log_event) => {
            app.log_events.push(log_event);
        }
        Event::StartTask { task, output_logs } => {
            app.start_task(&task, output_logs)?;
        }
        Event::TaskOutput { task, output } => {
            app.process_output(&task, &output)?;
        }
        Event::Status {
            task,
            status,
            result,
            output_logs,
        } => {
            app.set_status(task, status, result, output_logs)?;
        }
        Event::InternalStop => {
            debug!("shutting down due to internal failure");
            app.done = true;
        }
        Event::Interrupt => {
            if let Some(interrupt) = interrupt {
                interrupt();
            } else {
                debug!("unable to notify interrupt handler, shutting down");
                app.done = true;
            }
        }
        Event::Stop(callback) => {
            debug!("shutting down due to message");
            return Ok(Some(callback));
        }
        Event::EndTask { task, result } => {
            app.finish_task(&task, result)?;
        }
        Event::Up => {
            app.previous();
        }
        Event::Down => {
            app.next();
        }
        Event::ScrollUp => {
            app.is_task_selection_pinned = true;
            app.log_scroll_momentum.reset();
            app.scroll_terminal_output(Direction::Up, false)?
        }
        Event::ScrollDown => {
            app.is_task_selection_pinned = true;
            app.log_scroll_momentum.reset();
            app.scroll_terminal_output(Direction::Down, false)?;
        }
        Event::PageUp => {
            app.is_task_selection_pinned = true;
            app.log_scroll_momentum.reset();
            app.scroll_terminal_output_by_page(Direction::Up)?;
        }
        Event::PageDown => {
            app.is_task_selection_pinned = true;
            app.log_scroll_momentum.reset();
            app.scroll_terminal_output_by_page(Direction::Down)?;
        }
        Event::JumpToLogsTop => {
            app.is_task_selection_pinned = true;
            app.log_scroll_momentum.reset();
            app.jump_to_logs_top()?;
        }
        Event::JumpToLogsBottom => {
            app.is_task_selection_pinned = true;
            app.log_scroll_momentum.reset();
            app.jump_to_logs_bottom()?;
        }
        Event::ClearLogs => {
            app.clear_task_logs()?;
        }
        Event::EnterInteractive => {
            app.is_task_selection_pinned = true;
            app.interact()?;
        }
        Event::ExitInteractive => {
            app.is_task_selection_pinned = true;
            app.interact()?;
        }
        Event::TogglePinnedTask => {
            app.update_task_selection_pinned_state()?;
        }
        Event::ToggleSidebar => {
            app.update_sidebar_toggle();
        }
        // Stream toggles are handled in the render loop (they have terminal
        // and sink side effects); nothing to do at the `App` level.
        Event::ToggleStream { .. } => {}
        Event::ToggleHelpPopup => {
            app.showing_help_popup = !app.showing_help_popup;
        }
        Event::ToggleLogPanel => {
            app.showing_log_panel = !app.showing_log_panel;
        }
        Event::Input { bytes } => {
            app.forward_input(&bytes)?;
        }
        Event::SetStdin { task, stdin } => {
            app.insert_stdin(&task, Some(stdin))?;
        }
        Event::UpdateTasks { tasks } => {
            app.update_tasks(tasks)?;
        }
        Event::Mouse(m) => {
            app.handle_mouse(m)?;
        }
        Event::CopySelection => {
            app.copy_selection()?;
        }
        Event::RestartTasks { tasks } => {
            app.restart_tasks(tasks)?;
        }
        Event::Resize { rows, cols } => {
            app.resize(rows, cols);
        }
        Event::SearchEnter => {
            app.enter_search()?;
        }
        Event::SearchExit { restore_scroll } => {
            app.exit_search(restore_scroll);
        }
        Event::SearchLock => {
            app.lock_search();
        }
        Event::SearchScroll { direction } => {
            app.search_scroll(direction)?;
        }
        Event::SearchEnterChar(c) => {
            app.search_enter_char(c)?;
        }
        Event::SearchBackspace => {
            app.search_remove_char()?;
        }
        Event::PaneSizeQuery(callback) => {
            // If caller has already hung up do nothing
            callback
                .send(PaneSize {
                    rows: app.size.pane_rows(),
                    cols: app
                        .size
                        .pane_cols_with_sidebar(app.preferences.is_task_list_visible()),
                })
                .ok();
        }
    }
    Ok(None)
}

fn view<W>(app: &mut App<W>, f: &mut Frame) {
    let cols = app.size.rendered_pane_cols();
    let horizontal = if app.preferences.is_task_list_visible() {
        Layout::horizontal([Constraint::Fill(1), Constraint::Length(cols)])
    } else {
        // When sidebar is hidden, let the pane fill the entire width
        Layout::horizontal([Constraint::Max(0), Constraint::Fill(1)])
    };
    let [table, pane] = horizontal.areas(f.area());

    let table_to_render = TaskTable::new(&app.tasks_by_status, &app.section_focus);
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
        if let Some(output_logs) = app.tasks.get_mut(&active_task) {
            let mut pane_to_render = TerminalPane::new(
                output_logs,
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
        super::log_panel::render_log_panel(f, &app.log_events);
    }
}

#[cfg(test)]
mod test {
    use tempfile::tempdir;
    use tokio::time::Instant;
    use turbopath::AbsoluteSystemPathBuf;
    use turborepo_style::ColorConfig;

    use super::*;
    use crate::tui::event::CacheResult;

    fn mouse_event(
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

    #[test]
    fn record_restore_error_keeps_first_error_and_continues() {
        let mut first_error = None;
        record_restore_error(&mut first_error, Ok(()));
        assert!(first_error.is_none());

        record_restore_error(&mut first_error, Err(io::Error::other("first")));
        record_restore_error(&mut first_error, Err(io::Error::other("second")));
        record_restore_error(&mut first_error, Ok(()));

        let err = first_error.expect("error should be recorded");
        assert_eq!(err.to_string(), "first");
    }

    #[test]
    fn replay_offset_resumes_from_watermark_when_buffer_grows() {
        // No prior excursion: start from the beginning.
        assert_eq!(replay_offset(None, 10), 0);
        // Buffer grew past the watermark: resume from the watermark.
        assert_eq!(replay_offset(Some(4), 10), 4);
        // Buffer unchanged: nothing new to replay.
        assert_eq!(replay_offset(Some(10), 10), 10);
        // Buffer shrank (logs cleared): replay everything remaining.
        assert_eq!(replay_offset(Some(10), 3), 0);
    }

    #[test]
    fn replay_to_sink_advances_watermark_for_started_tasks() -> Result<(), Error> {
        let repo_root_tmp = tempdir()?;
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
        // watermark. Task "b" hasn't started, so it gets no watermark.
        app.replay_to_sink(&sink, None);
        assert_eq!(app.replayed_offsets.get("a"), Some(&7));
        assert_eq!(app.replayed_offsets.get("b"), None);

        // More output arrives; the next excursion advances the watermark by
        // exactly the new bytes (no re-replay of the earlier history).
        app.process_output("a", b"world\r\n")?;
        app.replay_to_sink(&sink, None);
        assert_eq!(app.replayed_offsets.get("a"), Some(&14));

        // No new output: the watermark holds steady.
        app.replay_to_sink(&sink, None);
        assert_eq!(app.replayed_offsets.get("a"), Some(&14));

        Ok(())
    }

    #[test]
    fn single_task_replay_preserves_other_tasks_backlog() -> Result<(), Error> {
        let repo_root_tmp = tempdir()?;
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
        assert_eq!(app.replayed_offsets.get("a"), Some(&11));
        assert_eq!(app.replayed_offsets.get("b"), None);

        // A later stream-all excursion still replays task "b"'s full backlog.
        app.replay_to_sink(&sink, None);
        assert_eq!(app.replayed_offsets.get("b"), Some(&11));

        Ok(())
    }

    #[test]
    fn test_scroll() -> Result<(), Error> {
        let repo_root_tmp = tempdir()?;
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
        let repo_root_tmp = tempdir()?;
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
        let repo_root_tmp = tempdir()?;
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
        assert_eq!(
            app.tasks_by_status.task_name(0)?,
            "b",
            "b is on top (running)"
        );
        app.finish_task("a", TaskResult::Success)?;
        assert_eq!(
            (
                app.tasks_by_status.task_name(2)?,
                app.tasks_by_status.task_name(0)?
            ),
            ("a", "b"),
            "a is on bottom (done), b is second (running)"
        );

        app.finish_task("b", TaskResult::Success)?;
        assert_eq!(
            (
                app.tasks_by_status.task_name(1)?,
                app.tasks_by_status.task_name(2)?
            ),
            ("a", "b"),
            "a is second (done), b is last (done)"
        );

        // Restart b
        app.restart_tasks(vec!["b".to_string()])?;
        app.start_task("b", OutputLogs::Full)?;
        assert_eq!(
            (
                app.tasks_by_status.task_name(1)?,
                app.tasks_by_status.task_name(0)?
            ),
            ("b", "c"),
            "b is second (running), c is first (running)"
        );

        // Restart a
        app.restart_tasks(vec!["a".to_string()])?;
        app.start_task("a", OutputLogs::Full)?;
        assert_eq!(
            (
                app.tasks_by_status.task_name(0)?,
                app.tasks_by_status.task_name(1)?,
                app.tasks_by_status.task_name(2)?
            ),
            ("c", "b", "a"),
            "c is on top (running), b is second (running), a is third
        (running)"
        );
        Ok(())
    }

    #[test]
    fn test_selection_stable() -> Result<(), Error> {
        let repo_root_tmp = tempdir()?;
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
        assert_eq!(app.tasks_by_status.task_name(2)?, "c", "selected c");
        // start c which moves it to "running" which is before "planned"
        app.start_task("c", OutputLogs::Full)?;
        assert_eq!(
            app.task_list_scroll.selected(),
            Some(0),
            "selection stays on c"
        );
        assert_eq!(app.tasks_by_status.task_name(0)?, "c", "selected c");
        app.start_task("a", OutputLogs::Full)?;
        assert_eq!(
            app.task_list_scroll.selected(),
            Some(0),
            "selection stays on c"
        );
        assert_eq!(app.tasks_by_status.task_name(0)?, "c", "selected c");
        // c
        // a
        // b <-
        app.next();
        app.next();
        assert_eq!(app.task_list_scroll.selected(), Some(2), "selected b");
        assert_eq!(app.tasks_by_status.task_name(2)?, "b", "selected b");
        app.finish_task("a", TaskResult::Success)?;
        assert_eq!(app.task_list_scroll.selected(), Some(1), "b stays selected");
        assert_eq!(app.tasks_by_status.task_name(1)?, "b", "selected b");
        // c <-
        // b
        // a
        app.previous();
        app.finish_task("c", TaskResult::Success)?;
        assert_eq!(app.task_list_scroll.selected(), Some(2), "c stays selected");
        assert_eq!(app.tasks_by_status.task_name(2)?, "c", "selected c");
        Ok(())
    }

    #[test]
    fn test_forward_stdin() -> Result<(), Error> {
        let repo_root_tmp = tempdir()?;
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
        assert_eq!(app.tasks_by_status.task_name(1)?, "b", "selected b");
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
            app.tasks.get("b").unwrap().stdin.as_deref().unwrap(),
            b"hello!"
        );
        assert_eq!(
            app.tasks.get("a").unwrap().stdin.as_deref().unwrap(),
            b"world"
        );
        Ok(())
    }

    #[test]
    fn test_interact() -> Result<(), Error> {
        let repo_root_tmp = tempdir()?;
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
        let repo_root_tmp = tempdir()?;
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
        assert_eq!(app.tasks_by_status.task_name(1)?, "b", "selected b");
        // set status for a
        app.set_status(
            "a".to_string(),
            "building".to_string(),
            CacheResult::Hit,
            OutputLogs::Full,
        )?;

        assert_eq!(
            app.tasks.get("a").unwrap().status.as_deref(),
            Some("building")
        );
        assert!(app.tasks.get("b").unwrap().status.is_none());
        Ok(())
    }

    #[test]
    fn test_finish_task_from_planned_state() -> Result<(), Error> {
        let repo_root_tmp = tempdir()?;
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
        assert!(
            app.tasks_by_status
                .finished
                .iter()
                .any(|task| task.name() == "a"),
            "task should be finished"
        );
        assert!(
            !app.tasks_by_status
                .planned
                .iter()
                .any(|task| task.name() == "a"),
            "task should no longer be planned"
        );
        // Persistence on TUI exit covers finished tasks, so the replayed
        // logs of a never-started cache hit still land in the terminal.
        assert!(
            app.tasks_by_status
                .tasks_started()
                .contains(&"a".to_string())
        );

        // Unknown tasks remain a hard error.
        assert!(app.finish_task("missing", TaskResult::Success).is_err());
        Ok(())
    }

    #[test]
    fn test_set_status_carries_output_logs() -> Result<(), Error> {
        let repo_root_tmp = tempdir()?;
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
            CacheResult::Hit,
            OutputLogs::HashOnly,
        )?;
        assert_eq!(
            app.tasks.get("a").unwrap().output_logs,
            Some(OutputLogs::HashOnly),
            "status must deliver output verbosity for tasks that never start"
        );
        Ok(())
    }

    #[test]
    fn test_restarting_task_no_scroll() -> Result<(), Error> {
        let repo_root_tmp = tempdir()?;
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
        assert_eq!(app.tasks_by_status.task_name(0)?, "a", "selected a");
        app.start_task("a", OutputLogs::None)?;
        app.start_task("b", OutputLogs::None)?;
        app.start_task("c", OutputLogs::None)?;
        app.finish_task("b", TaskResult::Success)?;
        app.finish_task("c", TaskResult::Success)?;
        app.finish_task("a", TaskResult::Success)?;

        assert_eq!(app.task_list_scroll.selected(), Some(0), "selected b");
        assert_eq!(app.tasks_by_status.task_name(0)?, "b", "selected b");

        app.restart_tasks(vec!["c".to_string()])?;

        assert_eq!(
            app.tasks_by_status
                .task_name(app.task_list_scroll.selected().unwrap())?,
            "c",
            "selected c"
        );
        Ok(())
    }

    #[test]
    fn test_restarting_task() -> Result<(), Error> {
        let repo_root_tmp = tempdir()?;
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
        assert_eq!(app.tasks_by_status.task_name(1)?, "b", "selected b");
        app.start_task("a", OutputLogs::None)?;
        app.start_task("b", OutputLogs::None)?;
        app.start_task("c", OutputLogs::None)?;
        app.finish_task("b", TaskResult::Success)?;
        app.finish_task("c", TaskResult::Success)?;
        app.finish_task("a", TaskResult::Success)?;

        assert_eq!(app.task_list_scroll.selected(), Some(0), "selected b");
        assert_eq!(app.tasks_by_status.task_name(0)?, "b", "selected b");

        app.restart_tasks(vec!["c".to_string()])?;

        assert_eq!(
            app.tasks_by_status
                .task_name(app.task_list_scroll.selected().unwrap())?,
            "b",
            "selected b"
        );
        Ok(())
    }

    #[test]
    fn test_resize() -> Result<(), Error> {
        let repo_root_tmp = tempdir()?;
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
        let pane_cols = app.size.pane_cols();
        for (name, task) in app.tasks.iter() {
            let (rows, cols) = task.size();
            assert_eq!(
                (rows, cols),
                (pane_rows, pane_cols),
                "size mismatch for {name}"
            );
        }

        app.resize(20, 18);
        let new_pane_rows = app.size.pane_rows();
        let new_pane_cols = app.size.pane_cols();
        assert_eq!(pane_rows, new_pane_rows);
        assert_ne!(pane_cols, new_pane_cols);

        for (name, task) in app.tasks.iter() {
            let (rows, cols) = task.size();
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
        let repo_root_tmp = tempdir()?;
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
        let repo_root_tmp = tempdir()?;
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
        let repo_root_tmp = tempdir()?;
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
        let repo_root_tmp = tempdir()?;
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
        let repo_root_tmp = tempdir()?;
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
        let repo_root_tmp = tempdir()?;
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
        let repo_root_tmp = tempdir()?;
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
        let repo_root_tmp = tempdir()?;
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
        let repo_root_tmp = tempdir()?;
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
        let repo_root_tmp = tempdir()?;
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
        let repo_root_tmp = tempdir()?;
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
        let repo_root_tmp = tempdir()?;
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
        let repo_root_tmp = tempdir()?;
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
        let repo_root_tmp = tempdir()?;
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
        let repo_root_tmp = tempdir()?;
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
        let repo_root_tmp = tempdir()?;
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
        let repo_root_tmp = tempdir()?;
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
    fn test_should_start_terminal_on_cache_miss() {
        // Cache miss should trigger terminal start
        let miss_event = Event::Status {
            output_logs: OutputLogs::Full,
            task: "task-a".to_string(),
            status: "building".to_string(),
            // This includes cache bypasses via `--force`
            result: CacheResult::Miss,
        };
        assert!(
            super::should_start_terminal(&miss_event),
            "terminal should start on cache miss"
        );
    }

    #[test]
    fn test_should_not_start_terminal_on_cache_hit() {
        // Cache hit should NOT trigger terminal start
        let hit_event = Event::Status {
            output_logs: OutputLogs::Full,
            task: "task-a".to_string(),
            status: "cached".to_string(),
            result: CacheResult::Hit,
        };
        assert!(
            !super::should_start_terminal(&hit_event),
            "terminal should NOT start on cache hit"
        );
    }

    #[test]
    fn test_should_start_terminal_on_update_tasks() {
        // UpdateTasks should trigger terminal start (this event is only sent
        // in watch mode, where the TUI must always render)
        let update_event = Event::UpdateTasks {
            tasks: vec!["task-a".to_string()],
        };
        assert!(
            super::should_start_terminal(&update_event),
            "terminal should start on UpdateTasks event (watch mode)"
        );
    }

    #[test]
    fn test_should_not_start_terminal_on_other_events() {
        // Other events should NOT trigger terminal start
        let start_event = Event::StartTask {
            task: "task-a".to_string(),
            output_logs: OutputLogs::Full,
        };
        assert!(
            !super::should_start_terminal(&start_event),
            "terminal should NOT start on StartTask event"
        );

        let end_event = Event::EndTask {
            task: "task-a".to_string(),
            result: TaskResult::Success,
        };
        assert!(
            !super::should_start_terminal(&end_event),
            "terminal should NOT start on EndTask event"
        );
    }

    #[test]
    fn test_persist_tasks_called_on_cache_hit_only() -> Result<(), Error> {
        // This test verifies that persist_tasks works correctly for cached tasks.
        // When all tasks are cache hits, the TUI terminal is never started,
        // but persist_tasks should still output the task logs.
        let repo_root_tmp = tempdir()?;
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
            CacheResult::Hit,
            OutputLogs::Full,
        )?;
        app.set_status(
            "b".to_string(),
            "cached".to_string(),
            CacheResult::Hit,
            OutputLogs::Full,
        )?;

        // 2. Start and finish tasks with CacheHit result
        app.start_task("a", OutputLogs::Full)?;
        app.start_task("b", OutputLogs::Full)?;
        app.finish_task("a", TaskResult::CacheHit)?;
        app.finish_task("b", TaskResult::CacheHit)?;

        // 3. Get the list of started tasks - this should include both tasks
        let tasks_started = app.tasks_by_status.tasks_started();
        assert_eq!(
            tasks_started.len(),
            2,
            "both tasks should be in started list"
        );
        assert!(tasks_started.contains(&"a".to_string()));
        assert!(tasks_started.contains(&"b".to_string()));

        // 4. Verify persist_tasks doesn't error (it writes to the task's output)
        app.persist_tasks(tasks_started)?;

        Ok(())
    }

    #[test]
    fn test_handle_mouse_with_hidden_sidebar() -> Result<(), Error> {
        use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

        let repo_root_tmp = tempdir()?;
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
        for (name, task) in app.tasks.iter() {
            let (_, cols) = task.size();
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
        for (name, task) in app.tasks.iter() {
            let (_, cols) = task.size();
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

        let repo_root_tmp = tempdir()?;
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
        assert!(!app.is_task_selection_pinned);

        let click = |row| MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 0,
            row,
            modifiers: KeyModifiers::empty(),
        };

        // Row 0 is the header; clicking it leaves the selection alone.
        app.handle_mouse(click(0))?;
        assert_eq!(app.active_task()?, "a");
        assert!(!app.is_task_selection_pinned);

        // Rows 1..=3 map to the three tasks.
        app.handle_mouse(click(2))?;
        assert_eq!(app.active_task()?, "b");
        assert_eq!(app.task_list_scroll.selected(), Some(1));
        assert!(app.is_task_selection_pinned);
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

        let repo_root_tmp = tempdir()?;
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

        let repo_root_tmp = tempdir()?;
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
        assert!(!app.is_task_selection_pinned);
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

        let repo_root_tmp = tempdir()?;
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

        let repo_root_tmp = tempdir()?;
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

        let repo_root_tmp = tempdir()?;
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

        let repo_root_tmp = tempdir()?;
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

        let repo_root_tmp = tempdir()?;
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

        let repo_root_tmp = tempdir()?;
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
        assert!(!app.tasks["app-a"].has_pending_selection_anchor());
        assert!(app.selection_drag_task.is_none());

        app.reset_scroll();
        app.handle_mouse(mouse_event(
            MouseEventKind::Down(MouseButton::Left),
            2,
            pane_column,
        ))?;
        app.start_task("app-c", OutputLogs::Full)?;
        assert_eq!(app.active_task()?, "app-c");
        assert!(!app.tasks["app-a"].has_pending_selection_anchor());
        assert!(app.selection_drag_task.is_none());
        Ok(())
    }

    #[test]
    fn parser_reconstruction_cancels_selection_drag_and_autoscroll() -> Result<(), Error> {
        use crossterm::event::{MouseButton, MouseEventKind};

        let repo_root_tmp = tempdir()?;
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

        let repo_root_tmp = tempdir()?;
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

        let repo_root_tmp = tempdir()?;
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
    fn stream_toggle_cancels_selection_drag_and_autoscroll() -> Result<(), Error> {
        use crossterm::event::{MouseButton, MouseEventKind};

        let repo_root_tmp = tempdir()?;
        let repo_root = AbsoluteSystemPathBuf::try_from(repo_root_tmp.path())
            .expect("Failed to create AbsoluteSystemPathBuf");
        let mut app: App<Box<dyn io::Write + Send>> = App::new_for_test(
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
        app.handle_mouse(mouse_event(
            MouseEventKind::Drag(MouseButton::Left),
            0,
            pane_column,
        ))?;
        assert!(app.selection_autoscroll.is_some());

        let mut terminal = None;
        let mut display = DisplayState::Inactive;
        let sink = Arc::new(TerminalSink::with_writers(
            ColorConfig::new(true),
            false,
            false,
            std::io::sink(),
            std::io::sink(),
        ));
        let mut screen = sink.try_acquire_screen().expect("screen is free");
        handle_toggle_stream(
            &mut terminal,
            &mut display,
            &mut app,
            &mut screen,
            &StreamScope::All,
            ColorConfig::new(true),
        )?;

        assert!(app.selection_drag_task.is_none());
        assert!(app.selection_autoscroll.is_none());
        assert!(!app.get_full_task()?.is_selecting());
        Ok(())
    }

    #[test]
    fn test_start_task_idempotent_when_already_running() -> Result<(), Error> {
        let repo_root_tmp = tempdir()?;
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
        assert_eq!(app.tasks_by_status.running.len(), 1);
        assert_eq!(app.tasks_by_status.planned.len(), 1);

        // Call start_task again while a is already running. This can happen
        // when a concurrent watch run sends StartTask for a task that hasn't
        // been fully stopped yet. Should not error.
        app.start_task("a", OutputLogs::Full)?;
        assert_eq!(
            app.tasks_by_status.running.len(),
            1,
            "task should still be in running exactly once"
        );

        Ok(())
    }

    #[test]
    fn test_start_task_restarts_finished_task() -> Result<(), Error> {
        let repo_root_tmp = tempdir()?;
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
        assert_eq!(app.tasks_by_status.finished.len(), 1);
        assert_eq!(app.tasks_by_status.running.len(), 0);

        // Call start_task on the finished task. This happens when a watch
        // rebuild starts a task that completed in a prior run but wasn't
        // moved back to planned via restart_tasks. Should move it to running.
        app.start_task("a", OutputLogs::Full)?;
        assert_eq!(
            app.tasks_by_status.running.len(),
            1,
            "finished task should move to running"
        );
        assert_eq!(
            app.tasks_by_status.finished.len(),
            0,
            "task should no longer be in finished"
        );

        Ok(())
    }

    /// Regression test for watch mode hanging when all tasks hit cache.
    ///
    /// Before the fix, `should_start_terminal` only matched
    /// `CacheResult::Miss`. In watch mode the TUI is never stopped between
    /// runs, so when every task was a cache hit the terminal was never
    /// initialized and the user saw a blank screen with a cursor (appearing
    /// to hang). The fix makes `should_start_terminal` also match
    /// `UpdateTasks` (only sent in watch mode) so the TUI always renders.
    ///
    /// This test replays the exact event sequence that watch mode produces when
    /// all tasks hit cache, verifying:
    /// 1. `should_start_terminal` fires on the `UpdateTasks` event
    /// 2. The app correctly processes all subsequent cache-hit events
    /// 3. The app is NOT marked done (watch mode keeps running)
    #[test]
    fn test_watch_mode_all_cache_hits_does_not_hang() -> Result<(), Error> {
        let repo_root_tmp = tempdir()?;
        let repo_root = AbsoluteSystemPathBuf::try_from(repo_root_tmp.path())
            .expect("Failed to create AbsoluteSystemPathBuf");

        let tasks = vec!["build#app-a".to_string(), "build#app-b".to_string()];

        let mut app: App<Vec<u8>> = App::new_for_test(
            100,
            100,
            tasks.clone(),
            PreferenceLoader::new(&repo_root),
            2048,
        );

        // Simulate the watch mode event sequence for an all-cache-hit run.
        // In watch mode, execute_run sends UpdateTasks before spawning the run.
        let update_event = Event::UpdateTasks {
            tasks: tasks.clone(),
        };
        assert!(
            super::should_start_terminal(&update_event),
            "UpdateTasks must trigger terminal initialization in watch mode"
        );

        // The run proceeds: each task gets StartTask, Status(Hit), EndTask(CacheHit).
        for task in &tasks {
            app.start_task(task, OutputLogs::Full)?;
            app.set_status(
                task.clone(),
                "cached".to_string(),
                CacheResult::Hit,
                OutputLogs::Full,
            )?;
            app.finish_task(task, TaskResult::CacheHit)?;
        }

        // All tasks finished with cache hits
        assert_eq!(app.tasks_by_status.finished.len(), 2);
        assert_eq!(app.tasks_by_status.running.len(), 0);

        // In watch mode, the TUI must NOT be marked done after a run completes
        // (the visitor skips sending Event::Stop when is_watch=true).
        assert!(
            !app.done,
            "app must not be done after a watch run completes — it waits for file changes"
        );

        Ok(())
    }

    #[test]
    fn test_log_event_reaches_app() -> Result<(), Error> {
        let repo_root_tmp = tempdir()?;
        let repo_root = AbsoluteSystemPathBuf::try_from(repo_root_tmp.path())
            .expect("Failed to create AbsoluteSystemPathBuf");

        let mut app: App<Box<dyn io::Write + Send>> = App::new_for_test(
            100,
            100,
            vec!["a".to_string()],
            PreferenceLoader::new(&repo_root),
            2048,
        );

        assert!(app.log_events.is_empty());

        let event = turborepo_log::LogEvent::new(
            turborepo_log::Level::Warn,
            turborepo_log::Source::turbo(turborepo_log::Subsystem::Scm),
            "something went wrong",
        );
        update(&mut app, Event::LogEvent(event), None)?;

        assert_eq!(app.log_events.len(), 1);
        assert_eq!(app.log_events[0].message(), "something went wrong");
        assert_eq!(app.log_events[0].level(), turborepo_log::Level::Warn);

        Ok(())
    }

    #[tokio::test]
    async fn stop_drains_queued_task_output_before_cleanup() -> Result<(), Error> {
        let repo_root_tmp = tempdir()?;
        let repo_root = AbsoluteSystemPathBuf::try_from(repo_root_tmp.path())
            .expect("Failed to create AbsoluteSystemPathBuf");

        let mut app: App<Box<dyn io::Write + Send>> = App::new_for_test(
            100,
            100,
            vec!["app-a#dev".to_string()],
            PreferenceLoader::new(&repo_root),
            2048,
        );
        let (sender, mut receiver) = crate::tui::handle::TuiSender::new();

        sender.start_task("app-a#dev".to_string(), OutputLogs::Full);
        sender
            .output("app-a#dev".to_string(), b"before stop\n".to_vec())
            .expect("task output should enqueue");
        sender
            .output("app-a#dev".to_string(), b"after stop\n".to_vec())
            .expect("task output should enqueue");
        sender.end_task("app-a#dev".to_string(), TaskResult::Success);

        let (callback_tx, _callback_rx) = oneshot::channel();
        update(&mut app, Event::Stop(callback_tx), None)?;
        let mut terminal = None;
        let mut last_render = Instant::now();
        drain_after_stop(
            &mut terminal,
            DisplayState::Inactive,
            &mut app,
            &mut receiver,
            &mut last_render,
        )
        .await?;

        assert!(app.done);
        assert!(app.tasks_by_status.running.is_empty());
        assert_eq!(app.tasks_by_status.finished.len(), 1);
        let output = String::from_utf8(
            app.tasks["app-a#dev"]
                .parser
                .format_screen_vt()
                .expect("format screen"),
        )
        .unwrap();
        assert!(output.contains("before stop"));
        assert!(output.contains("after stop"));

        Ok(())
    }
}
