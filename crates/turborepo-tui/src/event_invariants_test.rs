use std::{
    collections::{BTreeMap, BTreeSet},
    io::{self, Write},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use proptest::{
    prelude::*,
    test_runner::{Config as ProptestConfig, FileFailurePersistence, contextualize_config},
};
use ratatui::{Terminal, backend::TestBackend};
use tempfile::tempdir;
use tokio::sync::oneshot;
use turbopath::AbsoluteSystemPathBuf;
use turborepo_log::{CacheOutcome, Level, LogEvent, Source, Subsystem};

use crate::{
    Error,
    app::{App, LayoutSections},
    event::{Direction, Event, OutputLogs, TaskResult},
    preferences::PreferenceLoader,
    task::TaskState,
    update::update,
    view::view,
};

const KNOWN_TASKS: [&str; 8] = [
    "app#build",
    "app#dev",
    "app#test",
    "web#build",
    "web#dev",
    "pkg#lint",
    "api#build",
    "docs#dev",
];

const UNKNOWN_TASKS: [&str; 2] = ["ghost#build", "stale#dev"];

const SEARCH_CHARS: [char; 10] = ['a', 'b', 'd', 'e', 'l', 'p', 't', 'w', '#', 'z'];

const OUTPUT_PAYLOADS: [&[u8]; 6] = [
    b"",
    b"ok\n",
    b"line 1\r\nline 2\r\nline 3\r\n",
    b"bare\nlf\nchunk\n",
    b"\x1b[32mgreen\x1b[0m\r\n",
    b"a\r\nb\nc\r\nd\ne\nf\ng\nh\n",
];

const SCROLLBACK_LEN: u64 = 64;

const DEFAULT_MAIN_CASES: u32 = 48;
const EXTENDED_MAIN_CASES: u32 = 384;
const DEFAULT_EMPTY_CASES: u32 = 32;
const EXTENDED_EMPTY_CASES: u32 = 256;
const DEFAULT_RESIZE_CASES: u32 = 32;
const EXTENDED_RESIZE_CASES: u32 = 256;
const DEFAULT_SEARCH_CASES: u32 = 48;
const EXTENDED_SEARCH_CASES: u32 = 384;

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TaskRef {
    Known(usize),
    Unknown(usize),
}

impl TaskRef {
    fn as_str(self) -> &'static str {
        match self {
            TaskRef::Known(i) => KNOWN_TASKS[i],
            TaskRef::Unknown(i) => UNKNOWN_TASKS[i],
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TuiOp {
    StartTask {
        task: TaskRef,
        output_logs: OutputLogs,
    },
    EndTask {
        task: TaskRef,
        result: TaskResult,
    },
    Status {
        task: TaskRef,
        cache_outcome: CacheOutcome,
        output_logs: OutputLogs,
    },
    TaskOutput {
        task: TaskRef,
        payload_idx: usize,
    },
    SetStdin {
        task: TaskRef,
    },
    UpdateTasks {
        tasks: Vec<usize>,
    },
    RestartTasks {
        tasks: Vec<usize>,
    },
    Up,
    Down,
    ScrollUp,
    ScrollDown,
    PageUp,
    PageDown,
    JumpToLogsTop,
    JumpToLogsBottom,
    ClearLogs,
    TogglePinnedTask,
    ToggleSidebar,
    ToggleHelpPopup,
    ToggleLogPanel,
    LogEvent {
        level_idx: u8,
    },
    EnterInteractive,
    ExitInteractive,
    Input {
        len: u8,
    },
    Resize {
        rows: u16,
        cols: u16,
    },
    PaneSizeQuery,
    SearchEnter,
    SearchEnterChar(char),
    SearchBackspace,
    SearchScroll(Direction),
    SearchLock,
    SearchExit {
        restore_scroll: bool,
    },
    MouseScrollTaskList(Direction),
    MouseScrollPane(Direction),
    MouseClickTaskList {
        row: u16,
    },
    MouseDragStart {
        row: u16,
        col: u16,
    },
    MouseDragMove {
        row: u16,
        col: u16,
    },
    MouseDragEnd {
        row: u16,
        col: u16,
        use_moved: bool,
    },
    Interrupt,
    Render,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ModelLifecycle {
    Planned,
    Running(u64),
    Finished(TaskResult, u64),
}

#[derive(Debug, Clone)]
struct ModelTask {
    lifecycle: ModelLifecycle,
    raw_output_len: usize,
    has_stdin: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ModelSearch {
    Inactive,
    Active { query: String },
    Locked { query: String },
}

#[derive(Debug, Clone)]
struct Model {
    tasks: BTreeMap<String, ModelTask>,
    next_order: u64,
    rows: u16,
    cols: u16,
    sidebar_visible: bool,
    showing_help_popup: bool,
    showing_log_panel: bool,
    log_event_count: usize,
    interrupt_count: usize,
    search: ModelSearch,
}

impl Model {
    fn new(rows: u16, cols: u16, initial_tasks: &[String]) -> Self {
        let mut tasks = BTreeMap::new();
        for name in initial_tasks {
            tasks.entry(name.clone()).or_insert(ModelTask {
                lifecycle: ModelLifecycle::Planned,
                raw_output_len: 0,
                has_stdin: false,
            });
        }
        Self {
            tasks,
            next_order: 0,
            rows,
            cols,
            sidebar_visible: true,
            showing_help_popup: false,
            showing_log_panel: false,
            log_event_count: 0,
            interrupt_count: 0,
            search: ModelSearch::Inactive,
        }
    }

    fn stamp(&mut self) -> u64 {
        let order = self.next_order;
        self.next_order += 1;
        order
    }

    fn expected_displayed_order(&self) -> Vec<(&str, TaskState)> {
        let mut running: Vec<(u64, &str)> = Vec::new();
        let mut planned: Vec<&str> = Vec::new();
        let mut finished: Vec<(u8, u64, TaskResult, &str)> = Vec::new();

        for (name, task) in &self.tasks {
            match task.lifecycle {
                ModelLifecycle::Running(order) => running.push((order, name.as_str())),
                ModelLifecycle::Planned => planned.push(name.as_str()),
                ModelLifecycle::Finished(result, order) => {
                    let rank = match result {
                        TaskResult::Failure => 0,
                        TaskResult::Success => 1,
                        TaskResult::CacheHit => 2,
                    };
                    finished.push((rank, order, result, name.as_str()));
                }
            }
        }

        running.sort_unstable();
        finished.sort_unstable_by_key(|(rank, order, ..)| (*rank, *order));

        let mut rows = Vec::with_capacity(self.tasks.len());
        rows.extend(running.into_iter().map(|(_, n)| (n, TaskState::Running)));
        rows.extend(planned.into_iter().map(|n| (n, TaskState::Planned)));
        rows.extend(
            finished
                .into_iter()
                .map(|(_, _, result, n)| (n, TaskState::Finished { result })),
        );
        rows
    }

    fn expected_matches(&self, query: &str) -> Vec<&str> {
        if query.is_empty() {
            return Vec::new();
        }
        self.expected_displayed_order()
            .into_iter()
            .map(|(name, _)| name)
            .filter(|name| name.contains(query))
            .collect()
    }

    fn expected_max_scroll_offset(&self) -> usize {
        let visible_rows = usize::from(self.rows.saturating_sub(3));
        self.tasks.len().saturating_sub(visible_rows)
    }

    fn normalized_byte_len(bytes: &[u8]) -> usize {
        let mut extra = 0usize;
        for (i, &b) in bytes.iter().enumerate() {
            if b == b'\n' && (i == 0 || bytes[i - 1] != b'\r') {
                extra += 1;
            }
        }
        bytes.len() + extra
    }
}

fn new_app(
    repo_root: &AbsoluteSystemPathBuf,
    rows: u16,
    cols: u16,
    tasks: Vec<String>,
) -> App<Box<dyn Write + Send>> {
    App::new_for_test(
        rows,
        cols,
        tasks,
        PreferenceLoader::new(repo_root),
        SCROLLBACK_LEN,
    )
}

fn render_in_memory(app: &mut App<Box<dyn Write + Send>>, rows: u16, cols: u16) {
    let mut terminal =
        Terminal::new(TestBackend::new(cols, rows)).expect("test backend should initialize");
    terminal
        .draw(|frame| view(app, frame))
        .expect("in-memory render should succeed");
}

fn assert_invariants(
    app: &App<Box<dyn Write + Send>>,
    model: &Model,
    interrupts: &AtomicUsize,
    context: &str,
) -> Result<(), TestCaseError> {
    let actual_displayed: Vec<(&str, TaskState)> = app.tasks.displayed().collect();
    let expected_displayed = model.expected_displayed_order();
    prop_assert_eq!(
        actual_displayed,
        expected_displayed,
        "displayed task order mismatch ({})",
        context
    );

    let expected_pane = app.pane_size();
    prop_assert!(
        expected_pane.rows >= 1,
        "pane rows must be >= 1 ({})",
        context
    );
    prop_assert!(
        expected_pane.cols >= 1,
        "pane cols must be >= 1 ({})",
        context
    );

    for (name, mtask) in &model.tasks {
        let entry = app.tasks.get(name).expect("model task must exist in app");
        prop_assert_eq!(
            entry.output().size(),
            (expected_pane.rows, expected_pane.cols),
            "terminal output size mismatch for {} ({})",
            name,
            context
        );
        prop_assert_eq!(
            entry.output().output_len(),
            mtask.raw_output_len,
            "raw output length mismatch for {} ({})",
            name,
            context
        );
        prop_assert_eq!(
            entry.output().stdin.is_some(),
            mtask.has_stdin,
            "stdin presence mismatch for {} ({})",
            name,
            context
        );
    }

    if model.tasks.is_empty() {
        prop_assert!(app.tasks.is_empty(), "expected empty tasks ({})", context);
        prop_assert!(
            app.active_task().is_err(),
            "empty app must not report an active task ({})",
            context
        );
        prop_assert_eq!(
            app.task_list_scroll.offset(),
            0,
            "empty app scroll offset must be 0 ({})",
            context
        );
    } else {
        let active = app
            .active_task()
            .map_err(|e| TestCaseError::fail(format!("active_task failed ({context}): {e}")))?;
        prop_assert!(
            app.tasks.contains(active),
            "active task {:?} missing from tasks ({})",
            active,
            context
        );
        let active_idx = app
            .tasks
            .index_of(active)
            .expect("active task must have a displayed index");
        prop_assert!(
            active_idx < app.tasks.len(),
            "active index {} out of bounds {} ({})",
            active_idx,
            app.tasks.len(),
            context
        );
        prop_assert_eq!(
            app.task_list_scroll.selected(),
            Some(active_idx),
            "table selection must match active task index ({})",
            context
        );
        prop_assert!(
            app.get_full_task().is_ok(),
            "get_full_task must succeed for non-empty app ({})",
            context
        );
        prop_assert!(
            app.input_options().is_ok(),
            "input_options must succeed for non-empty app ({})",
            context
        );
    }

    let max_offset = model.expected_max_scroll_offset();
    prop_assert!(
        app.task_list_scroll.offset() <= max_offset,
        "task list scroll offset {} exceeds max {} ({})",
        app.task_list_scroll.offset(),
        max_offset,
        context
    );

    match (&model.search, &app.section_focus) {
        (ModelSearch::Inactive, LayoutSections::TaskList | LayoutSections::Pane) => {}
        (ModelSearch::Active { query }, LayoutSections::Search { results, .. })
        | (ModelSearch::Locked { query }, LayoutSections::SearchLocked { results }) => {
            prop_assert_eq!(
                results.query(),
                query.as_str(),
                "search query out of sync ({})",
                context
            );
            let expected_matches = model.expected_matches(query);
            prop_assert_eq!(
                results.has_matches(),
                !expected_matches.is_empty(),
                "search has_matches out of sync for query {:?} ({})",
                query,
                context
            );
            for task_name in KNOWN_TASKS.iter().chain(UNKNOWN_TASKS.iter()) {
                let expected = !query.is_empty()
                    && model.tasks.contains_key(*task_name)
                    && task_name.contains(query.as_str());
                prop_assert_eq!(
                    results.is_match(task_name),
                    expected,
                    "search is_match({:?}) out of sync for query {:?} ({})",
                    task_name,
                    query,
                    context
                );
            }
        }
        (expected_mode, actual_focus) => {
            return Err(TestCaseError::fail(format!(
                "search focus mismatch ({context}): expected {expected_mode:?}, got \
                 {actual_focus:?}"
            )));
        }
    }

    if let Some(drag_task) = app.selection_drag_task.as_deref() {
        prop_assert!(
            app.tasks.contains(drag_task),
            "selection drag points to removed task {:?} ({})",
            drag_task,
            context
        );
        prop_assert_eq!(
            app.active_task().ok(),
            Some(drag_task),
            "selection drag task must be the active task ({})",
            context
        );
    }

    if app.selection_autoscroll.is_some() {
        prop_assert!(
            app.selection_drag_task.is_some(),
            "selection autoscroll must only be active during a selection drag ({})",
            context
        );
    }

    prop_assert_eq!(
        app.log_events.len(),
        model.log_event_count,
        "log_events length mismatch ({})",
        context
    );
    prop_assert_eq!(
        app.showing_help_popup,
        model.showing_help_popup,
        "help popup visibility mismatch ({})",
        context
    );
    prop_assert_eq!(
        app.showing_log_panel,
        model.showing_log_panel,
        "log panel visibility mismatch ({})",
        context
    );
    prop_assert_eq!(
        app.preferences.is_task_list_visible(),
        model.sidebar_visible,
        "sidebar visibility mismatch ({})",
        context
    );
    prop_assert_eq!(
        interrupts.load(Ordering::SeqCst),
        model.interrupt_count,
        "interrupt callback count mismatch ({})",
        context
    );
    prop_assert!(
        !app.done,
        "app.done must stay false while interrupt handler is present ({})",
        context
    );

    Ok(())
}

fn apply_op(
    app: &mut App<Box<dyn Write + Send>>,
    model: &mut Model,
    op: &TuiOp,
    interrupt_fn: &(dyn Fn() + Send + Sync),
) -> Result<(), TestCaseError> {
    match op {
        TuiOp::StartTask { task, output_logs } => {
            let name = task.as_str();
            let res = update(
                app,
                Event::StartTask {
                    task: name.to_owned(),
                    output_logs: *output_logs,
                },
                Some(interrupt_fn),
            );
            prop_assert!(res.is_ok(), "StartTask({name}) returned error: {res:?}");
            if model
                .tasks
                .get(name)
                .is_some_and(|t| !matches!(t.lifecycle, ModelLifecycle::Running(_)))
            {
                let order = model.stamp();
                model.tasks.get_mut(name).expect("task exists").lifecycle =
                    ModelLifecycle::Running(order);
            }
        }
        TuiOp::EndTask { task, result } => {
            let name = task.as_str();
            let res = update(
                app,
                Event::EndTask {
                    task: name.to_owned(),
                    result: *result,
                },
                Some(interrupt_fn),
            );
            prop_assert!(res.is_ok(), "EndTask({name}) returned error: {res:?}");
            if model.tasks.contains_key(name) {
                let order = model.stamp();
                model.tasks.get_mut(name).expect("task exists").lifecycle =
                    ModelLifecycle::Finished(*result, order);
            }
        }
        TuiOp::Status {
            task,
            cache_outcome,
            output_logs,
        } => {
            let name = task.as_str();
            let res = update(
                app,
                Event::Status {
                    task: name.to_owned(),
                    status: "running".to_owned(),
                    result: *cache_outcome,
                    output_logs: *output_logs,
                },
                Some(interrupt_fn),
            );
            prop_assert!(res.is_ok(), "Status({name}) returned error: {res:?}");
        }
        TuiOp::TaskOutput { task, payload_idx } => {
            let name = task.as_str();
            let payload = OUTPUT_PAYLOADS[*payload_idx];
            let res = update(
                app,
                Event::TaskOutput {
                    task: name.to_owned(),
                    output: payload.to_vec(),
                },
                Some(interrupt_fn),
            );
            prop_assert!(res.is_ok(), "TaskOutput({name}) returned error: {res:?}");
            if let Some(mtask) = model.tasks.get_mut(name) {
                mtask.raw_output_len += Model::normalized_byte_len(payload);
            }
        }
        TuiOp::SetStdin { task } => {
            let name = task.as_str();
            let res = update(
                app,
                Event::SetStdin {
                    task: name.to_owned(),
                    stdin: Box::new(io::sink()),
                },
                Some(interrupt_fn),
            );
            prop_assert!(res.is_ok(), "SetStdin({name}) returned error: {res:?}");
            if let Some(mtask) = model.tasks.get_mut(name) {
                mtask.has_stdin = true;
            }
        }
        TuiOp::UpdateTasks { tasks } => {
            let names: Vec<String> = tasks.iter().map(|&i| KNOWN_TASKS[i].to_owned()).collect();
            let res = update(
                app,
                Event::UpdateTasks {
                    tasks: names.clone(),
                },
                Some(interrupt_fn),
            );
            prop_assert!(
                res.is_ok(),
                "UpdateTasks({names:?}) returned error: {res:?}"
            );
            if !names.is_empty() {
                let keep: BTreeSet<String> = names.into_iter().collect();
                model.tasks.retain(|k, _| keep.contains(k));
                for name in keep {
                    model.tasks.entry(name).or_insert(ModelTask {
                        lifecycle: ModelLifecycle::Planned,
                        raw_output_len: 0,
                        has_stdin: false,
                    });
                }
                for mtask in model.tasks.values_mut() {
                    mtask.lifecycle = ModelLifecycle::Planned;
                }
                if let ModelSearch::Active { query } | ModelSearch::Locked { query } = &model.search
                    && !model.expected_matches(query).is_empty()
                {
                    let active = app.active_task().expect("active task after update_tasks");
                    prop_assert!(
                        active.contains(query.as_str()),
                        "active task {active:?} must match search query {query:?} after \
                         UpdateTasks"
                    );
                }
            }
        }
        TuiOp::RestartTasks { tasks } => {
            let names: Vec<String> = tasks.iter().map(|&i| KNOWN_TASKS[i].to_owned()).collect();
            let res = update(
                app,
                Event::RestartTasks {
                    tasks: names.clone(),
                },
                Some(interrupt_fn),
            );
            prop_assert!(
                res.is_ok(),
                "RestartTasks({names:?}) returned error: {res:?}"
            );
            for name in names {
                model
                    .tasks
                    .entry(name)
                    .and_modify(|t| t.lifecycle = ModelLifecycle::Planned)
                    .or_insert(ModelTask {
                        lifecycle: ModelLifecycle::Planned,
                        raw_output_len: 0,
                        has_stdin: false,
                    });
            }
            if let ModelSearch::Active { query } | ModelSearch::Locked { query } = &model.search
                && !model.expected_matches(query).is_empty()
            {
                let active = app.active_task().expect("active task after restart_tasks");
                prop_assert!(
                    active.contains(query.as_str()),
                    "active task {active:?} must match search query {query:?} after RestartTasks"
                );
            }
        }
        TuiOp::Up => {
            let res = update(app, Event::Up, Some(interrupt_fn));
            prop_assert!(res.is_ok(), "Up returned error: {res:?}");
            if let ModelSearch::Locked { query } = &model.search
                && !model.expected_matches(query).is_empty()
            {
                let active = app.active_task().expect("active task after Up");
                prop_assert!(
                    active.contains(query.as_str()),
                    "Up in SearchLocked must land on matching task for {query:?}, got {active:?}"
                );
            }
        }
        TuiOp::Down => {
            let res = update(app, Event::Down, Some(interrupt_fn));
            prop_assert!(res.is_ok(), "Down returned error: {res:?}");
            if let ModelSearch::Locked { query } = &model.search
                && !model.expected_matches(query).is_empty()
            {
                let active = app.active_task().expect("active task after Down");
                prop_assert!(
                    active.contains(query.as_str()),
                    "Down in SearchLocked must land on matching task for {query:?}, got {active:?}"
                );
            }
        }
        TuiOp::ScrollUp => {
            let detached_before = app.task_list_scroll_detached;
            let offset_before = app.task_list_scroll.offset();
            let res = update(app, Event::ScrollUp, Some(interrupt_fn));
            prop_assert!(res.is_ok(), "ScrollUp returned error: {res:?}");
            prop_assert_eq!(app.task_list_scroll_detached, detached_before);
            prop_assert_eq!(app.task_list_scroll.offset(), offset_before);
        }
        TuiOp::ScrollDown => {
            let detached_before = app.task_list_scroll_detached;
            let offset_before = app.task_list_scroll.offset();
            let res = update(app, Event::ScrollDown, Some(interrupt_fn));
            prop_assert!(res.is_ok(), "ScrollDown returned error: {res:?}");
            prop_assert_eq!(app.task_list_scroll_detached, detached_before);
            prop_assert_eq!(app.task_list_scroll.offset(), offset_before);
        }
        TuiOp::PageUp => {
            let detached_before = app.task_list_scroll_detached;
            let offset_before = app.task_list_scroll.offset();
            let res = update(app, Event::PageUp, Some(interrupt_fn));
            prop_assert!(res.is_ok(), "PageUp returned error: {res:?}");
            prop_assert_eq!(app.task_list_scroll_detached, detached_before);
            prop_assert_eq!(app.task_list_scroll.offset(), offset_before);
        }
        TuiOp::PageDown => {
            let detached_before = app.task_list_scroll_detached;
            let offset_before = app.task_list_scroll.offset();
            let res = update(app, Event::PageDown, Some(interrupt_fn));
            prop_assert!(res.is_ok(), "PageDown returned error: {res:?}");
            prop_assert_eq!(app.task_list_scroll_detached, detached_before);
            prop_assert_eq!(app.task_list_scroll.offset(), offset_before);
        }
        TuiOp::JumpToLogsTop => {
            let res = update(app, Event::JumpToLogsTop, Some(interrupt_fn));
            prop_assert!(res.is_ok(), "JumpToLogsTop returned error: {res:?}");
        }
        TuiOp::JumpToLogsBottom => {
            let res = update(app, Event::JumpToLogsBottom, Some(interrupt_fn));
            prop_assert!(res.is_ok(), "JumpToLogsBottom returned error: {res:?}");
        }
        TuiOp::ClearLogs => {
            let active_before = app.active_task().ok().map(str::to_owned);
            let res = update(app, Event::ClearLogs, Some(interrupt_fn));
            prop_assert!(res.is_ok(), "ClearLogs returned error: {res:?}");
            if let Some(name) = active_before
                && let Some(mtask) = model.tasks.get_mut(&name)
            {
                mtask.raw_output_len = 0;
            }
            prop_assert!(
                app.selection_drag_task.is_none(),
                "ClearLogs must cancel active selection drag"
            );
        }
        TuiOp::TogglePinnedTask => {
            let res = update(app, Event::TogglePinnedTask, Some(interrupt_fn));
            prop_assert!(res.is_ok(), "TogglePinnedTask returned error: {res:?}");
        }
        TuiOp::ToggleSidebar => {
            let res = update(app, Event::ToggleSidebar, Some(interrupt_fn));
            prop_assert!(res.is_ok(), "ToggleSidebar returned error: {res:?}");
            model.sidebar_visible = !model.sidebar_visible;
            prop_assert!(app.selection_drag_task.is_none());
        }
        TuiOp::ToggleHelpPopup => {
            let res = update(app, Event::ToggleHelpPopup, Some(interrupt_fn));
            prop_assert!(res.is_ok(), "ToggleHelpPopup returned error: {res:?}");
            model.showing_help_popup = !model.showing_help_popup;
        }
        TuiOp::ToggleLogPanel => {
            let res = update(app, Event::ToggleLogPanel, Some(interrupt_fn));
            prop_assert!(res.is_ok(), "ToggleLogPanel returned error: {res:?}");
            model.showing_log_panel = !model.showing_log_panel;
        }
        TuiOp::LogEvent { level_idx } => {
            let level = match level_idx % 3 {
                0 => Level::Info,
                1 => Level::Warn,
                _ => Level::Error,
            };
            let event = LogEvent::new(level, Source::turbo(Subsystem::Scm), "synthetic log event");
            let res = update(app, Event::LogEvent(event), Some(interrupt_fn));
            prop_assert!(res.is_ok(), "LogEvent returned error: {res:?}");
            model.log_event_count += 1;
        }
        TuiOp::EnterInteractive => {
            let res = update(app, Event::EnterInteractive, Some(interrupt_fn));
            prop_assert!(res.is_ok(), "EnterInteractive returned error: {res:?}");
            match app.section_focus {
                LayoutSections::Pane | LayoutSections::TaskList => {
                    model.search = ModelSearch::Inactive;
                }
                LayoutSections::Search { .. } | LayoutSections::SearchLocked { .. } => {}
            }
        }
        TuiOp::ExitInteractive => {
            let res = update(app, Event::ExitInteractive, Some(interrupt_fn));
            prop_assert!(res.is_ok(), "ExitInteractive returned error: {res:?}");
            match app.section_focus {
                LayoutSections::Pane | LayoutSections::TaskList => {
                    model.search = ModelSearch::Inactive;
                }
                LayoutSections::Search { .. } | LayoutSections::SearchLocked { .. } => {}
            }
        }
        TuiOp::Input { len } => {
            let bytes = vec![b'x'; usize::from(*len)];
            let res = update(app, Event::Input { bytes }, Some(interrupt_fn));
            prop_assert!(res.is_ok(), "Input returned error: {res:?}");
        }
        TuiOp::Resize { rows, cols } => {
            let res = update(
                app,
                Event::Resize {
                    rows: *rows,
                    cols: *cols,
                },
                Some(interrupt_fn),
            );
            prop_assert!(
                res.is_ok(),
                "Resize({rows}, {cols}) returned error: {res:?}"
            );
            model.rows = *rows;
            model.cols = *cols;
            prop_assert!(
                app.selection_drag_task.is_none(),
                "Resize must cancel active selection drag"
            );
        }
        TuiOp::PaneSizeQuery => {
            let (tx, rx) = oneshot::channel();
            let res = update(app, Event::PaneSizeQuery(tx), Some(interrupt_fn));
            prop_assert!(res.is_ok(), "PaneSizeQuery returned error: {res:?}");
            let queried = rx
                .blocking_recv()
                .expect("PaneSizeQuery must reply immediately");
            prop_assert_eq!(queried, app.pane_size());
            prop_assert_eq!(queried.rows, model.rows.saturating_sub(2).max(1));
        }
        TuiOp::SearchEnter => {
            let res = update(app, Event::SearchEnter, Some(interrupt_fn));
            prop_assert!(res.is_ok(), "SearchEnter returned error: {res:?}");
            model.sidebar_visible = true;
            model.search = ModelSearch::Active {
                query: String::new(),
            };
            prop_assert!(app.selection_drag_task.is_none());
        }
        TuiOp::SearchEnterChar(c) => {
            let res = update(app, Event::SearchEnterChar(*c), Some(interrupt_fn));
            prop_assert!(res.is_ok(), "SearchEnterChar returned error: {res:?}");
            if let ModelSearch::Active { query } = &mut model.search {
                query.push(*c);
                let query_clone = query.clone();
                if !model.expected_matches(&query_clone).is_empty() {
                    let active = app
                        .active_task()
                        .expect("active task after SearchEnterChar");
                    prop_assert!(
                        active.contains(query_clone.as_str()),
                        "SearchEnterChar({c:?}) must select matching task for {query_clone:?}, \
                         got {active:?}"
                    );
                }
            }
        }
        TuiOp::SearchBackspace => {
            let res = update(app, Event::SearchBackspace, Some(interrupt_fn));
            prop_assert!(res.is_ok(), "SearchBackspace returned error: {res:?}");
            if let ModelSearch::Active { query } = &mut model.search {
                if query.pop().is_none() {
                    model.search = ModelSearch::Inactive;
                } else {
                    let query_clone = query.clone();
                    if !model.expected_matches(&query_clone).is_empty() {
                        let active = app
                            .active_task()
                            .expect("active task after SearchBackspace");
                        prop_assert!(
                            active.contains(query_clone.as_str()),
                            "SearchBackspace must select matching task for {query_clone:?}, got \
                             {active:?}"
                        );
                    }
                }
            }
        }
        TuiOp::SearchScroll(direction) => {
            let res = update(
                app,
                Event::SearchScroll {
                    direction: *direction,
                },
                Some(interrupt_fn),
            );
            prop_assert!(res.is_ok(), "SearchScroll returned error: {res:?}");
            if let ModelSearch::Active { query } = &model.search
                && !model.expected_matches(query).is_empty()
            {
                let active = app.active_task().expect("active task after SearchScroll");
                prop_assert!(
                    active.contains(query.as_str()),
                    "SearchScroll must select matching task for {query:?}, got {active:?}"
                );
            }
        }
        TuiOp::SearchLock => {
            let res = update(app, Event::SearchLock, Some(interrupt_fn));
            prop_assert!(res.is_ok(), "SearchLock returned error: {res:?}");
            if let ModelSearch::Active { query } = &model.search {
                model.search = ModelSearch::Locked {
                    query: query.clone(),
                };
            }
        }
        TuiOp::SearchExit { restore_scroll } => {
            let res = update(
                app,
                Event::SearchExit {
                    restore_scroll: *restore_scroll,
                },
                Some(interrupt_fn),
            );
            prop_assert!(res.is_ok(), "SearchExit returned error: {res:?}");
            model.search = ModelSearch::Inactive;
        }
        TuiOp::MouseScrollTaskList(direction) => {
            if model.sidebar_visible && app.size.task_list_width() > 0 {
                let kind = match direction {
                    Direction::Up => MouseEventKind::ScrollUp,
                    Direction::Down => MouseEventKind::ScrollDown,
                };
                let mouse = MouseEvent {
                    kind,
                    column: 0,
                    row: 1,
                    modifiers: KeyModifiers::empty(),
                };
                let res = update(app, Event::Mouse(mouse), Some(interrupt_fn));
                prop_assert!(res.is_ok(), "MouseScrollTaskList returned error: {res:?}");
                prop_assert!(app.task_list_scroll_detached);
            }
        }
        TuiOp::MouseScrollPane(direction) => {
            let kind = match direction {
                Direction::Up => MouseEventKind::ScrollUp,
                Direction::Down => MouseEventKind::ScrollDown,
            };
            let table_width = if model.sidebar_visible {
                app.size.task_list_width()
            } else {
                0
            };
            let mouse = MouseEvent {
                kind,
                column: table_width,
                row: 1,
                modifiers: KeyModifiers::empty(),
            };
            let res = update(app, Event::Mouse(mouse), Some(interrupt_fn));
            prop_assert!(res.is_ok(), "MouseScrollPane returned error: {res:?}");
        }
        TuiOp::MouseClickTaskList { row } => {
            if model.sidebar_visible && app.size.task_list_width() > 0 {
                let mouse = MouseEvent {
                    kind: MouseEventKind::Down(MouseButton::Left),
                    column: 0,
                    row: *row,
                    modifiers: KeyModifiers::empty(),
                };
                let res = update(app, Event::Mouse(mouse), Some(interrupt_fn));
                prop_assert!(res.is_ok(), "MouseClickTaskList returned error: {res:?}");
            }
        }
        TuiOp::MouseDragStart { row, col } => {
            let table_width = if model.sidebar_visible {
                app.size.task_list_width()
            } else {
                0
            };
            let down = MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: table_width.saturating_add(*col),
                row: *row,
                modifiers: KeyModifiers::empty(),
            };
            let res = update(app, Event::Mouse(down), Some(interrupt_fn));
            prop_assert!(res.is_ok(), "MouseDragStart returned error: {res:?}");
        }
        TuiOp::MouseDragMove { row, col } => {
            let table_width = if model.sidebar_visible {
                app.size.task_list_width()
            } else {
                0
            };
            let drag = MouseEvent {
                kind: MouseEventKind::Drag(MouseButton::Left),
                column: table_width.saturating_add(*col),
                row: *row,
                modifiers: KeyModifiers::empty(),
            };
            let res = update(app, Event::Mouse(drag), Some(interrupt_fn));
            prop_assert!(res.is_ok(), "MouseDragMove returned error: {res:?}");
        }
        TuiOp::MouseDragEnd {
            row,
            col,
            use_moved,
        } => {
            let table_width = if model.sidebar_visible {
                app.size.task_list_width()
            } else {
                0
            };
            // End drag with Shift+Up or Moved so selection state is exercised without
            // invoking platform clipboard commands or writing OSC52 escape
            // sequences during tests.
            let finish = if *use_moved {
                MouseEvent {
                    kind: MouseEventKind::Moved,
                    column: table_width.saturating_add(*col),
                    row: *row,
                    modifiers: KeyModifiers::empty(),
                }
            } else {
                MouseEvent {
                    kind: MouseEventKind::Up(MouseButton::Left),
                    column: table_width.saturating_add(*col),
                    row: *row,
                    modifiers: KeyModifiers::SHIFT,
                }
            };
            let res = update(app, Event::Mouse(finish), Some(interrupt_fn));
            prop_assert!(res.is_ok(), "MouseDragEnd returned error: {res:?}");
            prop_assert!(app.selection_drag_task.is_none());
            prop_assert!(app.selection_autoscroll.is_none());
        }
        TuiOp::Interrupt => {
            let res = update(app, Event::Interrupt, Some(interrupt_fn));
            prop_assert!(res.is_ok(), "Interrupt returned error: {res:?}");
            model.interrupt_count += 1;
        }
        TuiOp::Render => {
            render_in_memory(app, model.rows, model.cols);
        }
    }

    Ok(())
}

fn task_ref_strategy() -> impl Strategy<Value = TaskRef> {
    prop_oneof![
        8 => (0..KNOWN_TASKS.len()).prop_map(TaskRef::Known),
        2 => (0..UNKNOWN_TASKS.len()).prop_map(TaskRef::Unknown),
    ]
}

fn output_logs_strategy() -> impl Strategy<Value = OutputLogs> {
    prop_oneof![
        Just(OutputLogs::Full),
        Just(OutputLogs::None),
        Just(OutputLogs::HashOnly),
        Just(OutputLogs::NewOnly),
        Just(OutputLogs::ErrorsOnly),
    ]
}

fn task_result_strategy() -> impl Strategy<Value = TaskResult> {
    prop_oneof![
        Just(TaskResult::Success),
        Just(TaskResult::Failure),
        Just(TaskResult::CacheHit),
    ]
}

fn cache_outcome_strategy() -> impl Strategy<Value = CacheOutcome> {
    prop_oneof![Just(CacheOutcome::Hit), Just(CacheOutcome::Miss)]
}

fn direction_strategy() -> impl Strategy<Value = Direction> {
    prop_oneof![Just(Direction::Up), Just(Direction::Down)]
}

fn search_char_strategy() -> impl Strategy<Value = char> {
    (0..SEARCH_CHARS.len()).prop_map(|i| SEARCH_CHARS[i])
}

fn task_subset_strategy(min_len: usize, max_len: usize) -> impl Strategy<Value = Vec<usize>> {
    prop::collection::vec(0..KNOWN_TASKS.len(), min_len..=max_len)
}

fn tui_op_strategy() -> impl Strategy<Value = TuiOp> {
    prop_oneof![
        5 => (task_ref_strategy(), output_logs_strategy()).prop_map(|(task, output_logs)| TuiOp::StartTask { task, output_logs }),
        5 => (task_ref_strategy(), task_result_strategy()).prop_map(|(task, result)| TuiOp::EndTask { task, result }),
        3 => (task_ref_strategy(), cache_outcome_strategy(), output_logs_strategy()).prop_map(|(task, cache_outcome, output_logs)| TuiOp::Status { task, cache_outcome, output_logs }),
        5 => (task_ref_strategy(), 0..OUTPUT_PAYLOADS.len()).prop_map(|(task, payload_idx)| TuiOp::TaskOutput { task, payload_idx }),
        2 => task_ref_strategy().prop_map(|task| TuiOp::SetStdin { task }),
        5 => task_subset_strategy(0, KNOWN_TASKS.len()).prop_map(|tasks| TuiOp::UpdateTasks { tasks }),
        4 => task_subset_strategy(0, 5).prop_map(|tasks| TuiOp::RestartTasks { tasks }),
        4 => Just(TuiOp::Up),
        4 => Just(TuiOp::Down),
        3 => Just(TuiOp::ScrollUp),
        3 => Just(TuiOp::ScrollDown),
        2 => Just(TuiOp::PageUp),
        2 => Just(TuiOp::PageDown),
        2 => Just(TuiOp::JumpToLogsTop),
        2 => Just(TuiOp::JumpToLogsBottom),
        2 => Just(TuiOp::ClearLogs),
        1 => Just(TuiOp::TogglePinnedTask),
        3 => Just(TuiOp::ToggleSidebar),
        2 => Just(TuiOp::ToggleHelpPopup),
        2 => Just(TuiOp::ToggleLogPanel),
        3 => any::<u8>().prop_map(|level_idx| TuiOp::LogEvent { level_idx }),
        2 => Just(TuiOp::EnterInteractive),
        2 => Just(TuiOp::ExitInteractive),
        2 => (0u8..8).prop_map(|len| TuiOp::Input { len }),
        5 => (4u16..=40, 20u16..=140).prop_map(|(rows, cols)| TuiOp::Resize { rows, cols }),
        2 => Just(TuiOp::PaneSizeQuery),
        4 => Just(TuiOp::SearchEnter),
        5 => search_char_strategy().prop_map(TuiOp::SearchEnterChar),
        4 => Just(TuiOp::SearchBackspace),
        4 => direction_strategy().prop_map(TuiOp::SearchScroll),
        3 => Just(TuiOp::SearchLock),
        3 => any::<bool>().prop_map(|restore_scroll| TuiOp::SearchExit { restore_scroll }),
        4 => direction_strategy().prop_map(TuiOp::MouseScrollTaskList),
        3 => direction_strategy().prop_map(TuiOp::MouseScrollPane),
        3 => (0u16..20).prop_map(|row| TuiOp::MouseClickTaskList { row }),
        3 => (0u16..12, 0u16..125).prop_map(|(row, col)| TuiOp::MouseDragStart { row, col }),
        3 => (0u16..14, 0u16..125).prop_map(|(row, col)| TuiOp::MouseDragMove { row, col }),
        2 => (0u16..12, 0u16..125, any::<bool>()).prop_map(|(row, col, use_moved)| {
            TuiOp::MouseDragEnd {
                row,
                col,
                use_moved,
            }
        }),
        1 => Just(TuiOp::Interrupt),
        3 => Just(TuiOp::Render),
    ]
}

fn run_main_sequence(
    repo_root: &AbsoluteSystemPathBuf,
    init_rows: u16,
    init_cols: u16,
    init_tasks: Vec<usize>,
    ops: Vec<TuiOp>,
) -> Result<(), TestCaseError> {
    let initial_names: Vec<String> = init_tasks
        .into_iter()
        .map(|i| KNOWN_TASKS[i].to_owned())
        .collect();
    let mut app = new_app(repo_root, init_rows, init_cols, initial_names.clone());
    let mut model = Model::new(init_rows, init_cols, &initial_names);
    let interrupts = Arc::new(AtomicUsize::new(0));
    let counter = interrupts.clone();
    let interrupt_fn = move || {
        counter.fetch_add(1, Ordering::SeqCst);
    };

    assert_invariants(&app, &model, &interrupts, "initial")?;

    for (step, op) in ops.iter().enumerate() {
        apply_op(&mut app, &mut model, op, &interrupt_fn)?;
        assert_invariants(&app, &model, &interrupts, &format!("step {step}: {op:?}"))?;
    }

    render_in_memory(&mut app, model.rows, model.cols);
    assert_invariants(&app, &model, &interrupts, "final render")?;

    let (stop_tx, _stop_rx) = oneshot::channel();
    let returned = update(&mut app, Event::Stop(stop_tx), Some(&interrupt_fn))
        .map_err(|e| TestCaseError::fail(format!("Stop returned error: {e}")))?;
    prop_assert!(returned.is_some(), "Stop must hand back its callback");

    Ok(())
}

#[derive(Debug, Clone)]
enum EmptyPhaseOp {
    Up,
    Down,
    StartTask(TaskRef),
    EndTask(TaskRef),
    TaskOutput(TaskRef),
    RestartTasks(Vec<usize>),
    UpdateTasksEmpty,
    ScrollUp,
    ClearLogs,
    EnterSearch,
    SearchEnterChar(char),
    SearchBackspace,
    SearchScroll(Direction),
    SearchLock,
    SearchExit(bool),
    Resize { rows: u16, cols: u16 },
    ToggleSidebar,
    ToggleHelpPopup,
    ToggleLogPanel,
    LogEvent,
    MouseScrollTaskList(Direction),
    MouseClickTaskList(u16),
    PaneSizeQuery,
    Render,
}

fn empty_phase_op_strategy() -> impl Strategy<Value = EmptyPhaseOp> {
    prop_oneof![
        Just(EmptyPhaseOp::Up),
        Just(EmptyPhaseOp::Down),
        task_ref_strategy().prop_map(EmptyPhaseOp::StartTask),
        task_ref_strategy().prop_map(EmptyPhaseOp::EndTask),
        task_ref_strategy().prop_map(EmptyPhaseOp::TaskOutput),
        task_subset_strategy(0, 3).prop_map(EmptyPhaseOp::RestartTasks),
        Just(EmptyPhaseOp::UpdateTasksEmpty),
        Just(EmptyPhaseOp::ScrollUp),
        Just(EmptyPhaseOp::ClearLogs),
        Just(EmptyPhaseOp::EnterSearch),
        search_char_strategy().prop_map(EmptyPhaseOp::SearchEnterChar),
        Just(EmptyPhaseOp::SearchBackspace),
        direction_strategy().prop_map(EmptyPhaseOp::SearchScroll),
        Just(EmptyPhaseOp::SearchLock),
        any::<bool>().prop_map(EmptyPhaseOp::SearchExit),
        (4u16..=30, 20u16..=100).prop_map(|(rows, cols)| EmptyPhaseOp::Resize { rows, cols }),
        Just(EmptyPhaseOp::ToggleSidebar),
        Just(EmptyPhaseOp::ToggleHelpPopup),
        Just(EmptyPhaseOp::ToggleLogPanel),
        Just(EmptyPhaseOp::LogEvent),
        direction_strategy().prop_map(EmptyPhaseOp::MouseScrollTaskList),
        (0u16..15).prop_map(EmptyPhaseOp::MouseClickTaskList),
        Just(EmptyPhaseOp::PaneSizeQuery),
        Just(EmptyPhaseOp::Render),
    ]
}

fn run_empty_and_recovery(
    repo_root: &AbsoluteSystemPathBuf,
    init_rows: u16,
    init_cols: u16,
    empty_ops: Vec<EmptyPhaseOp>,
    recovery_tasks: Vec<usize>,
    after_ops: Vec<TuiOp>,
) -> Result<(), TestCaseError> {
    let mut app = new_app(repo_root, init_rows, init_cols, Vec::new());
    let mut rows = init_rows;
    let mut cols = init_cols;
    let mut log_events = 0usize;
    let mut sidebar_visible = true;
    let mut help_open = false;
    let mut log_open = false;

    for (step, op) in empty_ops.iter().enumerate() {
        match op {
            EmptyPhaseOp::Up => {
                prop_assert!(update(&mut app, Event::Up, None).is_ok());
            }
            EmptyPhaseOp::Down => {
                prop_assert!(update(&mut app, Event::Down, None).is_ok());
            }
            EmptyPhaseOp::StartTask(t) => {
                let res = update(
                    &mut app,
                    Event::StartTask {
                        task: t.as_str().to_owned(),
                        output_logs: OutputLogs::Full,
                    },
                    None,
                );
                let ok = matches!(
                    res,
                    Ok(None) | Err(Error::TaskNotFoundIndex { index: 0, len: 0 })
                );
                prop_assert!(ok, "unexpected StartTask on empty app: {:?}", res);
            }
            EmptyPhaseOp::EndTask(t) => {
                let res = update(
                    &mut app,
                    Event::EndTask {
                        task: t.as_str().to_owned(),
                        result: TaskResult::Success,
                    },
                    None,
                );
                let ok = matches!(
                    res,
                    Ok(None) | Err(Error::TaskNotFoundIndex { index: 0, len: 0 })
                );
                prop_assert!(ok, "unexpected EndTask on empty app: {:?}", res);
            }
            EmptyPhaseOp::TaskOutput(t) => {
                let res = update(
                    &mut app,
                    Event::TaskOutput {
                        task: t.as_str().to_owned(),
                        output: b"hello\n".to_vec(),
                    },
                    None,
                );
                prop_assert!(res.is_ok(), "TaskOutput on empty app failed: {:?}", res);
            }
            EmptyPhaseOp::RestartTasks(tasks) => {
                let names = tasks.iter().map(|&i| KNOWN_TASKS[i].to_owned()).collect();
                let res = update(&mut app, Event::RestartTasks { tasks: names }, None);
                let ok = matches!(res, Err(Error::TaskNotFoundIndex { index: 0, len: 0 }));
                prop_assert!(ok, "unexpected RestartTasks on empty app: {:?}", res);
            }
            EmptyPhaseOp::UpdateTasksEmpty => {
                let res = update(&mut app, Event::UpdateTasks { tasks: Vec::new() }, None);
                prop_assert!(res.is_ok(), "UpdateTasks(empty) failed: {:?}", res);
            }
            EmptyPhaseOp::ScrollUp => {
                let res = update(&mut app, Event::ScrollUp, None);
                let ok = matches!(res, Err(Error::TaskNotFoundIndex { index: 0, len: 0 }));
                prop_assert!(ok, "unexpected ScrollUp on empty app: {:?}", res);
            }
            EmptyPhaseOp::ClearLogs => {
                let res = update(&mut app, Event::ClearLogs, None);
                let ok = matches!(res, Err(Error::TaskNotFoundIndex { index: 0, len: 0 }));
                prop_assert!(ok, "unexpected ClearLogs on empty app: {:?}", res);
            }
            EmptyPhaseOp::EnterSearch => {
                let res = update(&mut app, Event::SearchEnter, None);
                let ok = matches!(res, Err(Error::TaskNotFoundIndex { index: 0, len: 0 }));
                prop_assert!(ok, "unexpected SearchEnter on empty app: {:?}", res);
                sidebar_visible = true;
            }
            EmptyPhaseOp::SearchEnterChar(c) => {
                let res = update(&mut app, Event::SearchEnterChar(*c), None);
                prop_assert!(
                    res.is_ok(),
                    "SearchEnterChar on empty app failed: {:?}",
                    res
                );
            }
            EmptyPhaseOp::SearchBackspace => {
                let res = update(&mut app, Event::SearchBackspace, None);
                prop_assert!(
                    res.is_ok(),
                    "SearchBackspace on empty app failed: {:?}",
                    res
                );
            }
            EmptyPhaseOp::SearchScroll(direction) => {
                let res = update(
                    &mut app,
                    Event::SearchScroll {
                        direction: *direction,
                    },
                    None,
                );
                prop_assert!(res.is_ok(), "SearchScroll on empty app failed: {:?}", res);
            }
            EmptyPhaseOp::SearchLock => {
                let res = update(&mut app, Event::SearchLock, None);
                prop_assert!(res.is_ok(), "SearchLock on empty app failed: {:?}", res);
            }
            EmptyPhaseOp::SearchExit(restore_scroll) => {
                let res = update(
                    &mut app,
                    Event::SearchExit {
                        restore_scroll: *restore_scroll,
                    },
                    None,
                );
                prop_assert!(res.is_ok(), "SearchExit on empty app failed: {:?}", res);
            }
            EmptyPhaseOp::Resize { rows: r, cols: c } => {
                let res = update(&mut app, Event::Resize { rows: *r, cols: *c }, None);
                prop_assert!(res.is_ok(), "Resize on empty app failed: {:?}", res);
                rows = *r;
                cols = *c;
            }
            EmptyPhaseOp::ToggleSidebar => {
                prop_assert!(update(&mut app, Event::ToggleSidebar, None).is_ok());
                sidebar_visible = !sidebar_visible;
            }
            EmptyPhaseOp::ToggleHelpPopup => {
                prop_assert!(update(&mut app, Event::ToggleHelpPopup, None).is_ok());
                help_open = !help_open;
            }
            EmptyPhaseOp::ToggleLogPanel => {
                prop_assert!(update(&mut app, Event::ToggleLogPanel, None).is_ok());
                log_open = !log_open;
            }
            EmptyPhaseOp::LogEvent => {
                let event = LogEvent::new(Level::Info, Source::turbo(Subsystem::Scm), "empty-log");
                prop_assert!(update(&mut app, Event::LogEvent(event), None).is_ok());
                log_events += 1;
            }
            EmptyPhaseOp::MouseScrollTaskList(direction) => {
                let kind = match direction {
                    Direction::Up => MouseEventKind::ScrollUp,
                    Direction::Down => MouseEventKind::ScrollDown,
                };
                if sidebar_visible && app.size.task_list_width() > 0 {
                    let res = update(
                        &mut app,
                        Event::Mouse(MouseEvent {
                            kind,
                            column: 0,
                            row: 1,
                            modifiers: KeyModifiers::empty(),
                        }),
                        None,
                    );
                    prop_assert!(
                        res.is_ok(),
                        "MouseScrollTaskList on empty app failed: {:?}",
                        res
                    );
                }
            }
            EmptyPhaseOp::MouseClickTaskList(row) => {
                if sidebar_visible && app.size.task_list_width() > 0 {
                    let res = update(
                        &mut app,
                        Event::Mouse(MouseEvent {
                            kind: MouseEventKind::Down(MouseButton::Left),
                            column: 0,
                            row: *row,
                            modifiers: KeyModifiers::empty(),
                        }),
                        None,
                    );
                    prop_assert!(
                        res.is_ok(),
                        "MouseClickTaskList on empty app failed: {:?}",
                        res
                    );
                }
            }
            EmptyPhaseOp::PaneSizeQuery => {
                let (tx, rx) = oneshot::channel();
                prop_assert!(update(&mut app, Event::PaneSizeQuery(tx), None).is_ok());
                prop_assert_eq!(rx.blocking_recv().expect("pane size"), app.pane_size());
            }
            EmptyPhaseOp::Render => {
                render_in_memory(&mut app, rows, cols);
            }
        }

        prop_assert!(
            app.tasks.is_empty(),
            "tasks must remain empty during empty phase step {step}: {op:?}"
        );
        prop_assert!(app.active_task().is_err());
        prop_assert_eq!(app.task_list_scroll.offset(), 0);
        prop_assert_eq!(app.log_events.len(), log_events);
        prop_assert_eq!(app.preferences.is_task_list_visible(), sidebar_visible);
        prop_assert_eq!(app.showing_help_popup, help_open);
        prop_assert_eq!(app.showing_log_panel, log_open);
    }

    render_in_memory(&mut app, rows, cols);

    let names: Vec<String> = recovery_tasks
        .into_iter()
        .map(|i| KNOWN_TASKS[i].to_owned())
        .collect();
    let res = update(
        &mut app,
        Event::UpdateTasks {
            tasks: names.clone(),
        },
        None,
    );
    prop_assert!(res.is_ok(), "recovery UpdateTasks failed: {:?}", res);

    let mut model = Model::new(rows, cols, &names);
    model.sidebar_visible = sidebar_visible;
    model.showing_help_popup = help_open;
    model.showing_log_panel = log_open;
    model.log_event_count = log_events;

    let interrupts = Arc::new(AtomicUsize::new(0));
    let counter = interrupts.clone();
    let interrupt_fn = move || {
        counter.fetch_add(1, Ordering::SeqCst);
    };

    assert_invariants(&app, &model, &interrupts, "after recovery UpdateTasks")?;

    for (step, op) in after_ops.iter().enumerate() {
        apply_op(&mut app, &mut model, op, &interrupt_fn)?;
        assert_invariants(
            &app,
            &model,
            &interrupts,
            &format!("post-recovery step {step}: {op:?}"),
        )?;
    }

    prop_assert!(update(&mut app, Event::Interrupt, None).is_ok());
    prop_assert!(app.done, "Interrupt without handler must mark app.done");

    Ok(())
}

#[derive(Debug, Clone)]
enum ResizeStressOp {
    Resize { rows: u16, cols: u16 },
    ToggleSidebar,
    ToggleHelpPopup,
    ToggleLogPanel,
    LogEvent,
    ScrollTaskList(Direction),
    Up,
    Down,
    UpdateTasks(Vec<usize>),
    TaskOutput(usize, usize),
    Render,
}

fn resize_stress_op_strategy() -> impl Strategy<Value = ResizeStressOp> {
    prop_oneof![
        6 => (1u16..=60, 1u16..=160).prop_map(|(rows, cols)| ResizeStressOp::Resize { rows, cols }),
        3 => Just(ResizeStressOp::ToggleSidebar),
        2 => Just(ResizeStressOp::ToggleHelpPopup),
        2 => Just(ResizeStressOp::ToggleLogPanel),
        2 => Just(ResizeStressOp::LogEvent),
        4 => direction_strategy().prop_map(ResizeStressOp::ScrollTaskList),
        3 => Just(ResizeStressOp::Up),
        3 => Just(ResizeStressOp::Down),
        3 => task_subset_strategy(1, KNOWN_TASKS.len()).prop_map(ResizeStressOp::UpdateTasks),
        3 => (0..KNOWN_TASKS.len(), 0..OUTPUT_PAYLOADS.len()).prop_map(|(t, p)| ResizeStressOp::TaskOutput(t, p)),
        5 => Just(ResizeStressOp::Render),
    ]
}

fn run_extreme_resize_sequence(
    repo_root: &AbsoluteSystemPathBuf,
    init_rows: u16,
    init_cols: u16,
    init_tasks: Vec<usize>,
    ops: Vec<ResizeStressOp>,
) -> Result<(), TestCaseError> {
    let initial_names: Vec<String> = init_tasks
        .into_iter()
        .map(|i| KNOWN_TASKS[i].to_owned())
        .collect();
    let mut app = new_app(repo_root, init_rows, init_cols, initial_names);
    let mut rows = init_rows;
    let mut cols = init_cols;

    for (step, op) in ops.iter().enumerate() {
        match op {
            ResizeStressOp::Resize { rows: r, cols: c } => {
                let res = update(&mut app, Event::Resize { rows: *r, cols: *c }, None);
                prop_assert!(res.is_ok(), "Resize({r}, {c}) failed: {:?}", res);
                rows = *r;
                cols = *c;
            }
            ResizeStressOp::ToggleSidebar => {
                prop_assert!(update(&mut app, Event::ToggleSidebar, None).is_ok());
            }
            ResizeStressOp::ToggleHelpPopup => {
                prop_assert!(update(&mut app, Event::ToggleHelpPopup, None).is_ok());
            }
            ResizeStressOp::ToggleLogPanel => {
                prop_assert!(update(&mut app, Event::ToggleLogPanel, None).is_ok());
            }
            ResizeStressOp::LogEvent => {
                let event = LogEvent::new(Level::Warn, Source::turbo(Subsystem::Scm), "resize-log");
                prop_assert!(update(&mut app, Event::LogEvent(event), None).is_ok());
            }
            ResizeStressOp::ScrollTaskList(direction) => {
                if app.preferences.is_task_list_visible() && app.size.task_list_width() > 0 {
                    let kind = match direction {
                        Direction::Up => MouseEventKind::ScrollUp,
                        Direction::Down => MouseEventKind::ScrollDown,
                    };
                    let res = update(
                        &mut app,
                        Event::Mouse(MouseEvent {
                            kind,
                            column: 0,
                            row: 1,
                            modifiers: KeyModifiers::empty(),
                        }),
                        None,
                    );
                    prop_assert!(res.is_ok(), "MouseScrollTaskList failed: {:?}", res);
                }
            }
            ResizeStressOp::Up => {
                prop_assert!(update(&mut app, Event::Up, None).is_ok());
            }
            ResizeStressOp::Down => {
                prop_assert!(update(&mut app, Event::Down, None).is_ok());
            }
            ResizeStressOp::UpdateTasks(tasks) => {
                let names: Vec<String> = tasks.iter().map(|&i| KNOWN_TASKS[i].to_owned()).collect();
                let res = update(&mut app, Event::UpdateTasks { tasks: names }, None);
                prop_assert!(
                    res.is_ok(),
                    "UpdateTasks at ({rows}x{cols}) returned error: {:?}",
                    res
                );
            }
            ResizeStressOp::TaskOutput(task_idx, payload_idx) => {
                let res = update(
                    &mut app,
                    Event::TaskOutput {
                        task: KNOWN_TASKS[*task_idx].to_owned(),
                        output: OUTPUT_PAYLOADS[*payload_idx].to_vec(),
                    },
                    None,
                );
                prop_assert!(res.is_ok(), "TaskOutput failed: {:?}", res);
            }
            ResizeStressOp::Render => {
                render_in_memory(&mut app, rows, cols);
            }
        }

        let visible_rows = usize::from(rows.saturating_sub(3));
        let max_offset = app.tasks.len().saturating_sub(visible_rows);
        prop_assert!(
            app.task_list_scroll.offset() <= max_offset,
            "offset {} exceeds max {} at step {} ({rows}x{cols})",
            app.task_list_scroll.offset(),
            max_offset,
            step
        );
        let active = app
            .active_task()
            .map_err(|e| TestCaseError::fail(format!("active_task failed at step {step}: {e}")))?;
        let active_idx = app
            .tasks
            .index_of(active)
            .expect("active task must exist in displayed order");
        prop_assert_eq!(app.task_list_scroll.selected(), Some(active_idx));
    }

    render_in_memory(&mut app, rows, cols);
    Ok(())
}

#[derive(Debug, Clone)]
enum SearchOp {
    Enter,
    TypeChar(char),
    Backspace,
    Scroll(Direction),
    Lock,
    Exit { restore_scroll: bool },
    Up,
    Down,
    StartTask(usize),
    EndTask(usize, TaskResult),
    UpdateTasks(Vec<usize>),
    RestartTasks(Vec<usize>),
}

fn search_op_strategy() -> impl Strategy<Value = SearchOp> {
    prop_oneof![
        4 => Just(SearchOp::Enter),
        6 => search_char_strategy().prop_map(SearchOp::TypeChar),
        5 => Just(SearchOp::Backspace),
        5 => direction_strategy().prop_map(SearchOp::Scroll),
        4 => Just(SearchOp::Lock),
        3 => any::<bool>().prop_map(|restore_scroll| SearchOp::Exit { restore_scroll }),
        5 => Just(SearchOp::Up),
        5 => Just(SearchOp::Down),
        3 => (0..KNOWN_TASKS.len()).prop_map(SearchOp::StartTask),
        3 => (0..KNOWN_TASKS.len(), task_result_strategy()).prop_map(|(t, r)| SearchOp::EndTask(t, r)),
        4 => task_subset_strategy(1, KNOWN_TASKS.len()).prop_map(SearchOp::UpdateTasks),
        3 => task_subset_strategy(1, 5).prop_map(SearchOp::RestartTasks),
    ]
}

fn expected_cycle_target(
    displayed: &[String],
    matches: &[String],
    current_index: usize,
    direction: Direction,
) -> Option<String> {
    if matches.is_empty() {
        return None;
    }
    let is_match = |name: &String| matches.contains(name);
    match direction {
        Direction::Down => displayed
            .iter()
            .skip(current_index + 1)
            .find(|n| is_match(n))
            .or_else(|| displayed.iter().find(|n| is_match(n)))
            .cloned(),
        Direction::Up => displayed
            .iter()
            .take(current_index)
            .rev()
            .find(|n| is_match(n))
            .or_else(|| displayed.iter().rev().find(|n| is_match(n)))
            .cloned(),
    }
}

fn run_search_navigation_contract(
    repo_root: &AbsoluteSystemPathBuf,
    init_tasks: Vec<usize>,
    ops: Vec<SearchOp>,
) -> Result<(), TestCaseError> {
    let initial_names: Vec<String> = init_tasks
        .into_iter()
        .map(|i| KNOWN_TASKS[i].to_owned())
        .collect();
    let mut app = new_app(repo_root, 20, 100, initial_names);
    let mut expected_search = ModelSearch::Inactive;

    for (step, op) in ops.iter().enumerate() {
        let displayed_before: Vec<String> = app
            .tasks
            .names_in_displayed_order()
            .map(str::to_owned)
            .collect();
        let active_before = app.active_task().expect("active task").to_owned();
        let idx_before = app
            .tasks
            .index_of(&active_before)
            .expect("active task index");

        match op {
            SearchOp::Enter => {
                prop_assert!(update(&mut app, Event::SearchEnter, None).is_ok());
                expected_search = ModelSearch::Active {
                    query: String::new(),
                };
            }
            SearchOp::TypeChar(c) => {
                prop_assert!(update(&mut app, Event::SearchEnterChar(*c), None).is_ok());
                if let ModelSearch::Active { query } = &mut expected_search {
                    query.push(*c);
                }
            }
            SearchOp::Backspace => {
                prop_assert!(update(&mut app, Event::SearchBackspace, None).is_ok());
                if let ModelSearch::Active { query } = &mut expected_search
                    && query.pop().is_none()
                {
                    expected_search = ModelSearch::Inactive;
                }
            }
            SearchOp::Scroll(direction) => {
                let res = update(
                    &mut app,
                    Event::SearchScroll {
                        direction: *direction,
                    },
                    None,
                );
                prop_assert!(res.is_ok(), "SearchScroll failed: {:?}", res);
                if let ModelSearch::Active { query } = &expected_search {
                    let matches: Vec<String> = if query.is_empty() {
                        Vec::new()
                    } else {
                        displayed_before
                            .iter()
                            .filter(|t| t.contains(query.as_str()))
                            .cloned()
                            .collect()
                    };
                    if let Some(expected_target) =
                        expected_cycle_target(&displayed_before, &matches, idx_before, *direction)
                    {
                        prop_assert_eq!(
                            app.active_task().expect("active"),
                            expected_target.as_str(),
                            "SearchScroll({:?}) at step {} for query {:?}",
                            direction,
                            step,
                            query
                        );
                    } else {
                        prop_assert_eq!(
                            app.active_task().expect("active"),
                            active_before.as_str(),
                            "SearchScroll with 0 matches must preserve selection at step {}",
                            step
                        );
                    }
                }
            }
            SearchOp::Lock => {
                prop_assert!(update(&mut app, Event::SearchLock, None).is_ok());
                if let ModelSearch::Active { query } = &expected_search {
                    expected_search = ModelSearch::Locked {
                        query: query.clone(),
                    };
                }
            }
            SearchOp::Exit { restore_scroll } => {
                let res = update(
                    &mut app,
                    Event::SearchExit {
                        restore_scroll: *restore_scroll,
                    },
                    None,
                );
                prop_assert!(res.is_ok(), "SearchExit failed: {:?}", res);
                if !*restore_scroll || matches!(expected_search, ModelSearch::Locked { .. }) {
                    prop_assert_eq!(
                        app.active_task().expect("active"),
                        active_before.as_str(),
                        "exiting search without restoring must keep active task at step {}",
                        step
                    );
                }
                expected_search = ModelSearch::Inactive;
            }
            SearchOp::Up | SearchOp::Down => {
                let direction = if matches!(op, SearchOp::Up) {
                    Direction::Up
                } else {
                    Direction::Down
                };
                let event = if matches!(op, SearchOp::Up) {
                    Event::Up
                } else {
                    Event::Down
                };
                prop_assert!(update(&mut app, event, None).is_ok());
                if let ModelSearch::Locked { query } = &expected_search {
                    let matches: Vec<String> = if query.is_empty() {
                        Vec::new()
                    } else {
                        displayed_before
                            .iter()
                            .filter(|t| t.contains(query.as_str()))
                            .cloned()
                            .collect()
                    };
                    if let Some(expected_target) =
                        expected_cycle_target(&displayed_before, &matches, idx_before, direction)
                    {
                        prop_assert_eq!(
                            app.active_task().expect("active"),
                            expected_target.as_str(),
                            "locked {:?} at step {} for query {:?}",
                            direction,
                            step,
                            query
                        );
                    } else {
                        prop_assert_eq!(
                            app.active_task().expect("active"),
                            active_before.as_str(),
                            "locked {:?} with 0 matches must preserve selection at step {}",
                            direction,
                            step
                        );
                    }
                }
            }
            SearchOp::StartTask(i) => {
                let res = update(
                    &mut app,
                    Event::StartTask {
                        task: KNOWN_TASKS[*i].to_owned(),
                        output_logs: OutputLogs::Full,
                    },
                    None,
                );
                prop_assert!(res.is_ok(), "StartTask failed: {:?}", res);
            }
            SearchOp::EndTask(i, result) => {
                let res = update(
                    &mut app,
                    Event::EndTask {
                        task: KNOWN_TASKS[*i].to_owned(),
                        result: *result,
                    },
                    None,
                );
                prop_assert!(res.is_ok(), "EndTask failed: {:?}", res);
            }
            SearchOp::UpdateTasks(tasks) => {
                let names = tasks.iter().map(|&i| KNOWN_TASKS[i].to_owned()).collect();
                let res = update(&mut app, Event::UpdateTasks { tasks: names }, None);
                prop_assert!(res.is_ok(), "UpdateTasks failed: {:?}", res);
            }
            SearchOp::RestartTasks(tasks) => {
                let names = tasks.iter().map(|&i| KNOWN_TASKS[i].to_owned()).collect();
                let res = update(&mut app, Event::RestartTasks { tasks: names }, None);
                prop_assert!(res.is_ok(), "RestartTasks failed: {:?}", res);
            }
        }

        let displayed_after: Vec<String> = app
            .tasks
            .names_in_displayed_order()
            .map(str::to_owned)
            .collect();
        let active_after = app
            .active_task()
            .map_err(|e| TestCaseError::fail(format!("active_task failed at step {step}: {e}")))?;
        let active_idx_after = app.tasks.index_of(active_after).expect("active index");
        prop_assert_eq!(app.task_list_scroll.selected(), Some(active_idx_after));

        match (&expected_search, &app.section_focus) {
            (ModelSearch::Inactive, LayoutSections::TaskList) => {}
            (ModelSearch::Active { query }, LayoutSections::Search { results, .. })
            | (ModelSearch::Locked { query }, LayoutSections::SearchLocked { results }) => {
                prop_assert_eq!(results.query(), query.as_str());
                let matches: Vec<&String> = if query.is_empty() {
                    Vec::new()
                } else {
                    displayed_after
                        .iter()
                        .filter(|t| t.contains(query.as_str()))
                        .collect()
                };
                prop_assert_eq!(results.has_matches(), !matches.is_empty());
                for task_name in KNOWN_TASKS {
                    let expected = !query.is_empty()
                        && app.tasks.contains(task_name)
                        && task_name.contains(query.as_str());
                    prop_assert_eq!(
                        results.is_match(task_name),
                        expected,
                        "search sync mismatch for {:?} at step {}",
                        task_name,
                        step
                    );
                }
                let is_locked = matches!(expected_search, ModelSearch::Locked { .. });
                let expects_reconciled_match = match op {
                    SearchOp::UpdateTasks(_) | SearchOp::RestartTasks(_) => true,
                    SearchOp::TypeChar(_) | SearchOp::Backspace | SearchOp::Scroll(_) => !is_locked,
                    _ => false,
                };
                if !matches.is_empty() && expects_reconciled_match {
                    prop_assert!(
                        active_after.contains(query.as_str()),
                        "expected matching selection after {op:?} at step {step}, got \
                         {active_after:?} for {query:?}"
                    );
                }
            }
            (expected, actual) => {
                return Err(TestCaseError::fail(format!(
                    "search state mismatch at step {step}: expected {expected:?}, got {actual:?}"
                )));
            }
        }
    }

    Ok(())
}

#[test]
fn event_sequences_preserve_selection_scroll_and_search_invariants() {
    let tmp = tempdir().expect("tempdir");
    let repo_root =
        AbsoluteSystemPathBuf::try_from(tmp.path()).expect("AbsoluteSystemPathBuf from tempdir");
    proptest!(
        proptest_config(DEFAULT_MAIN_CASES),
        |(init_rows in 6u16..=32,
          init_cols in 24u16..=120,
          init_tasks in task_subset_strategy(1, KNOWN_TASKS.len()),
          ops in prop::collection::vec(tui_op_strategy(), 1..=36))| {
            run_main_sequence(&repo_root, init_rows, init_cols, init_tasks, ops)?;
        }
    );
}

#[test]
#[ignore = "extended generated exploration; run with --ignored"]
fn event_sequences_preserve_selection_scroll_and_search_invariants_extended() {
    let tmp = tempdir().expect("tempdir");
    let repo_root =
        AbsoluteSystemPathBuf::try_from(tmp.path()).expect("AbsoluteSystemPathBuf from tempdir");
    proptest!(
        proptest_config(EXTENDED_MAIN_CASES),
        |(init_rows in 6u16..=32,
          init_cols in 24u16..=120,
          init_tasks in task_subset_strategy(1, KNOWN_TASKS.len()),
          ops in prop::collection::vec(tui_op_strategy(), 1..=80))| {
            run_main_sequence(&repo_root, init_rows, init_cols, init_tasks, ops)?;
        }
    );
}

#[test]
fn empty_task_list_and_recovery_never_panic() {
    let tmp = tempdir().expect("tempdir");
    let repo_root =
        AbsoluteSystemPathBuf::try_from(tmp.path()).expect("AbsoluteSystemPathBuf from tempdir");
    proptest!(
        proptest_config(DEFAULT_EMPTY_CASES),
        |(init_rows in 4u16..=30,
          init_cols in 20u16..=100,
          empty_ops in prop::collection::vec(empty_phase_op_strategy(), 1..=20),
          recovery_tasks in task_subset_strategy(1, KNOWN_TASKS.len()),
          after_ops in prop::collection::vec(tui_op_strategy(), 1..=20))| {
            run_empty_and_recovery(&repo_root, init_rows, init_cols, empty_ops, recovery_tasks, after_ops)?;
        }
    );
}

#[test]
#[ignore = "extended generated exploration; run with --ignored"]
fn empty_task_list_and_recovery_never_panic_extended() {
    let tmp = tempdir().expect("tempdir");
    let repo_root =
        AbsoluteSystemPathBuf::try_from(tmp.path()).expect("AbsoluteSystemPathBuf from tempdir");
    proptest!(
        proptest_config(EXTENDED_EMPTY_CASES),
        |(init_rows in 4u16..=30,
          init_cols in 20u16..=100,
          empty_ops in prop::collection::vec(empty_phase_op_strategy(), 1..=40),
          recovery_tasks in task_subset_strategy(1, KNOWN_TASKS.len()),
          after_ops in prop::collection::vec(tui_op_strategy(), 1..=40))| {
            run_empty_and_recovery(&repo_root, init_rows, init_cols, empty_ops, recovery_tasks, after_ops)?;
        }
    );
}

#[test]
fn extreme_resizes_and_rendering_never_panic() {
    let tmp = tempdir().expect("tempdir");
    let repo_root =
        AbsoluteSystemPathBuf::try_from(tmp.path()).expect("AbsoluteSystemPathBuf from tempdir");
    proptest!(
        proptest_config(DEFAULT_RESIZE_CASES),
        |(init_rows in 4u16..=30,
          init_cols in 20u16..=100,
          init_tasks in task_subset_strategy(1, KNOWN_TASKS.len()),
          ops in prop::collection::vec(resize_stress_op_strategy(), 1..=24))| {
            run_extreme_resize_sequence(&repo_root, init_rows, init_cols, init_tasks, ops)?;
        }
    );
}

#[test]
#[ignore = "extended generated exploration; run with --ignored"]
fn extreme_resizes_and_rendering_never_panic_extended() {
    let tmp = tempdir().expect("tempdir");
    let repo_root =
        AbsoluteSystemPathBuf::try_from(tmp.path()).expect("AbsoluteSystemPathBuf from tempdir");
    proptest!(
        proptest_config(EXTENDED_RESIZE_CASES),
        |(init_rows in 4u16..=30,
          init_cols in 20u16..=100,
          init_tasks in task_subset_strategy(1, KNOWN_TASKS.len()),
          ops in prop::collection::vec(resize_stress_op_strategy(), 1..=60))| {
            run_extreme_resize_sequence(&repo_root, init_rows, init_cols, init_tasks, ops)?;
        }
    );
}

#[test]
fn search_and_locked_search_navigation_cycles_exact_matches() {
    let tmp = tempdir().expect("tempdir");
    let repo_root =
        AbsoluteSystemPathBuf::try_from(tmp.path()).expect("AbsoluteSystemPathBuf from tempdir");
    proptest!(
        proptest_config(DEFAULT_SEARCH_CASES),
        |(init_tasks in task_subset_strategy(1, KNOWN_TASKS.len()),
          ops in prop::collection::vec(search_op_strategy(), 1..=36))| {
            run_search_navigation_contract(&repo_root, init_tasks, ops)?;
        }
    );
}

#[test]
#[ignore = "extended generated exploration; run with --ignored"]
fn search_and_locked_search_navigation_cycles_exact_matches_extended() {
    let tmp = tempdir().expect("tempdir");
    let repo_root =
        AbsoluteSystemPathBuf::try_from(tmp.path()).expect("AbsoluteSystemPathBuf from tempdir");
    proptest!(
        proptest_config(EXTENDED_SEARCH_CASES),
        |(init_tasks in task_subset_strategy(1, KNOWN_TASKS.len()),
          ops in prop::collection::vec(search_op_strategy(), 1..=80))| {
            run_search_navigation_contract(&repo_root, init_tasks, ops)?;
        }
    );
}

#[test]
fn narrow_resize_then_update_tasks_keeps_valid_selection() -> Result<(), Error> {
    let tmp = tempdir().expect("tempdir");
    let repo_root =
        AbsoluteSystemPathBuf::try_from(tmp.path()).expect("AbsoluteSystemPathBuf from tempdir");
    let mut app = new_app(&repo_root, 4, 20, vec!["app#build".to_owned()]);

    update(&mut app, Event::Resize { rows: 1, cols: 1 }, None)?;
    update(
        &mut app,
        Event::UpdateTasks {
            tasks: vec!["web#build".to_owned()],
        },
        None,
    )?;

    assert_eq!(app.active_task()?, "web#build");
    assert_eq!(app.task_list_scroll.selected(), Some(0));
    assert_eq!(app.task_list_scroll.offset(), 0);
    assert!(app.pane_size().rows >= 1);
    assert!(app.pane_size().cols >= 1);
    render_in_memory(&mut app, 1, 1);
    Ok(())
}

#[test]
fn mouse_drag_on_rightmost_column_with_hidden_sidebar_does_not_error() -> Result<(), Error> {
    let tmp = tempdir().expect("tempdir");
    let repo_root =
        AbsoluteSystemPathBuf::try_from(tmp.path()).expect("AbsoluteSystemPathBuf from tempdir");
    let mut app = new_app(&repo_root, 6, 24, vec!["app#build".to_owned()]);

    update(&mut app, Event::ToggleSidebar, None)?;
    assert!(!app.preferences.is_task_list_visible());

    let down = MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: 23,
        row: 1,
        modifiers: KeyModifiers::empty(),
    };
    let drag = MouseEvent {
        kind: MouseEventKind::Drag(MouseButton::Left),
        column: 23,
        row: 2,
        modifiers: KeyModifiers::empty(),
    };
    let release = MouseEvent {
        kind: MouseEventKind::Up(MouseButton::Left),
        column: 23,
        row: 2,
        modifiers: KeyModifiers::SHIFT,
    };

    update(&mut app, Event::Mouse(down), None)?;
    assert_eq!(app.selection_drag_task.as_deref(), Some("app#build"));
    update(&mut app, Event::Mouse(drag), None)?;
    update(&mut app, Event::Mouse(release), None)?;
    assert!(app.selection_drag_task.is_none());
    Ok(())
}

#[test]
fn enter_search_with_hidden_sidebar_resizes_task_outputs() -> Result<(), Error> {
    let tmp = tempdir().expect("tempdir");
    let repo_root =
        AbsoluteSystemPathBuf::try_from(tmp.path()).expect("AbsoluteSystemPathBuf from tempdir");
    let mut app = new_app(&repo_root, 12, 80, vec!["app#build".to_owned()]);

    update(&mut app, Event::ToggleSidebar, None)?;
    assert!(!app.preferences.is_task_list_visible());
    let hidden_pane = app.pane_size();
    assert_eq!(
        app.tasks.get("app#build").unwrap().output().size(),
        (hidden_pane.rows, hidden_pane.cols)
    );

    update(&mut app, Event::SearchEnter, None)?;
    assert!(app.preferences.is_task_list_visible());
    let visible_pane = app.pane_size();
    assert!(visible_pane.cols < hidden_pane.cols);
    assert_eq!(
        app.tasks.get("app#build").unwrap().output().size(),
        (visible_pane.rows, visible_pane.cols)
    );
    Ok(())
}
