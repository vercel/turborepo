use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    num::NonZeroUsize,
};

use petgraph::{Direction, Graph};
use proptest::{
    prelude::*,
    test_runner::{
        Config as ProptestConfig, FileFailurePersistence, TestRunner, contextualize_config,
    },
};
use turborepo_task_graph::TaskNode;
use turborepo_task_id::TaskId;
use turborepo_types::ContinueMode;

use super::{
    TaskReport,
    state::{DispatchOutcome, ScheduleAction, ScheduleState, ScheduledTask, TaskPhase, WaitFor},
};
use crate::{CancelReason, ExecOutcome, InternalError, SuccessOutcome, exec::CompletionPlan};

const MAX_DAG_NODES: usize = 8;
const DEFAULT_HISTORY_CASES: u32 = 128;
const EXTENDED_HISTORY_CASES: u32 = 2048;
const DEFAULT_PERSISTENT_CASES: u32 = 96;
const EXTENDED_PERSISTENT_CASES: u32 = 1024;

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
enum RunMode {
    Normal,
    Watch,
    DryRun,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScriptedOutcome {
    Success,
    CacheHit,
    TaskFailure,
    Restarted,
    Shutdown,
    InternalError,
    Unreported,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PersistentExit {
    HoldUntilSettled(ScriptedOutcome),
    ExitDuringRun(ScriptedOutcome),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TaskDispatchKind {
    Running {
        outcome: ScriptedOutcome,
        handle_before_report: bool,
    },
    NoCommand,
    DispatchError,
    Persistent {
        has_command: bool,
        exit: PersistentExit,
        handle_before_report: bool,
    },
}

#[derive(Debug, Clone)]
struct DagScenario {
    node_count: usize,
    edges: Vec<(usize, usize)>,
    root_edges: Vec<usize>,
    run_mode: RunMode,
    continue_mode: ContinueMode,
    capacity: usize,
    tasks: Vec<TaskDispatchKind>,
    cancel_at_step: Option<usize>,
    repeat_cancel: bool,
    cancel_on_stop_processes: bool,
    event_choices: Vec<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RecordedDispatch {
    Running,
    DryRun,
    Completed,
    DispatchFailed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReportCause {
    Scripted(ScriptedOutcome),
    StoppedRun,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HistoryEvent {
    Dispatched {
        task: usize,
        outcome: RecordedDispatch,
    },
    Reported {
        task: usize,
        cause: ReportCause,
    },
    HandleFinished {
        task: usize,
    },
    Canceled,
}

#[derive(Debug, Clone, Copy)]
struct InFlightTask {
    scheduled: ScheduledTask,
    needs_report: bool,
    needs_handle: bool,
    handle_before_report: bool,
    scripted_outcome: Option<ScriptedOutcome>,
    hold_until_settled: bool,
}

#[derive(Debug, Clone, Copy)]
enum DeliverableEvent {
    Report(usize),
    Handle(usize),
}

fn task_id_for(index: usize) -> TaskId<'static> {
    let package = format!("pkg-{index}");
    TaskId::new(&package, "task").into_owned()
}

fn build_petgraph(
    scenario: &DagScenario,
) -> (Graph<TaskNode, ()>, BTreeMap<TaskId<'static>, usize>) {
    let mut graph = Graph::new();
    let root = graph.add_node(TaskNode::Root);
    let mut nodes = Vec::with_capacity(scenario.node_count);
    let mut id_to_index = BTreeMap::new();

    for idx in 0..scenario.node_count {
        let id = task_id_for(idx);
        nodes.push(graph.add_node(TaskNode::Task(id.clone())));
        id_to_index.insert(id, idx);
    }

    for &(dependent, dependency) in &scenario.edges {
        graph.add_edge(nodes[dependent], nodes[dependency], ());
    }
    for &idx in &scenario.root_edges {
        graph.add_edge(nodes[idx], root, ());
    }

    (graph, id_to_index)
}

fn prerequisites_from_graph(
    graph: &Graph<TaskNode, ()>,
    id_to_index: &BTreeMap<TaskId<'static>, usize>,
    node_count: usize,
) -> Vec<BTreeSet<usize>> {
    let mut prereqs = vec![BTreeSet::new(); node_count];
    for node_idx in graph.node_indices() {
        let Some(TaskNode::Task(task_id)) = graph.node_weight(node_idx) else {
            continue;
        };
        let task = id_to_index[task_id];
        for dep_idx in graph.neighbors_directed(node_idx, Direction::Outgoing) {
            if let Some(TaskNode::Task(dep_id)) = graph.node_weight(dep_idx) {
                prereqs[task].insert(id_to_index[dep_id]);
            }
        }
    }
    prereqs
}

fn event_stops_all(event: HistoryEvent, continue_mode: ContinueMode) -> bool {
    match event {
        HistoryEvent::Canceled => true,
        HistoryEvent::Dispatched {
            outcome: RecordedDispatch::DispatchFailed,
            ..
        } => true,
        HistoryEvent::Reported {
            cause: ReportCause::StoppedRun,
            ..
        } => true,
        HistoryEvent::Reported {
            cause: ReportCause::Scripted(outcome),
            ..
        } => match outcome {
            ScriptedOutcome::Shutdown | ScriptedOutcome::InternalError => true,
            ScriptedOutcome::TaskFailure => matches!(continue_mode, ContinueMode::Never),
            ScriptedOutcome::Success
            | ScriptedOutcome::CacheHit
            | ScriptedOutcome::Restarted
            | ScriptedOutcome::Unreported => false,
        },
        HistoryEvent::Dispatched { .. } | HistoryEvent::HandleFinished { .. } => false,
    }
}

fn event_blocks_dependents(event: HistoryEvent, continue_mode: ContinueMode) -> Option<usize> {
    match event {
        HistoryEvent::Dispatched {
            task,
            outcome: RecordedDispatch::DispatchFailed,
        } => Some(task),
        HistoryEvent::Reported {
            task,
            cause: ReportCause::StoppedRun,
        } => Some(task),
        HistoryEvent::Reported {
            task,
            cause: ReportCause::Scripted(outcome),
        } => match outcome {
            ScriptedOutcome::Shutdown
            | ScriptedOutcome::InternalError
            | ScriptedOutcome::Restarted => Some(task),
            ScriptedOutcome::TaskFailure => matches!(
                continue_mode,
                ContinueMode::Never | ContinueMode::DependenciesSuccessful
            )
            .then_some(task),
            ScriptedOutcome::Success | ScriptedOutcome::CacheHit | ScriptedOutcome::Unreported => {
                None
            }
        },
        HistoryEvent::Dispatched { .. }
        | HistoryEvent::HandleFinished { .. }
        | HistoryEvent::Canceled => None,
    }
}

fn event_allows_dependents(event: HistoryEvent, continue_mode: ContinueMode) -> Option<usize> {
    match event {
        HistoryEvent::Dispatched {
            task,
            outcome: RecordedDispatch::DryRun | RecordedDispatch::Completed,
        } => Some(task),
        HistoryEvent::Reported {
            task,
            cause: ReportCause::Scripted(outcome),
        } => match outcome {
            ScriptedOutcome::Success | ScriptedOutcome::CacheHit | ScriptedOutcome::Unreported => {
                Some(task)
            }
            ScriptedOutcome::TaskFailure => {
                matches!(continue_mode, ContinueMode::Always).then_some(task)
            }
            ScriptedOutcome::Restarted
            | ScriptedOutcome::Shutdown
            | ScriptedOutcome::InternalError => None,
        },
        HistoryEvent::Dispatched { .. }
        | HistoryEvent::Reported {
            cause: ReportCause::StoppedRun,
            ..
        }
        | HistoryEvent::HandleFinished { .. }
        | HistoryEvent::Canceled => None,
    }
}

fn dispatched_from_history(history: &[HistoryEvent]) -> BTreeSet<usize> {
    let mut dispatched = BTreeSet::new();
    for &event in history {
        if let HistoryEvent::Dispatched { task, .. } = event {
            assert!(
                dispatched.insert(task),
                "duplicate dispatch for task {task} in history {history:?}"
            );
        }
    }
    dispatched
}

fn active_slots_from_history(history: &[HistoryEvent]) -> usize {
    let mut running = BTreeSet::new();
    for &event in history {
        match event {
            HistoryEvent::Dispatched {
                task,
                outcome: RecordedDispatch::Running,
            } => {
                assert!(
                    running.insert(task),
                    "duplicate running slot for task {task} in history {history:?}"
                );
            }
            HistoryEvent::Reported { task, .. } => {
                assert!(
                    running.remove(&task),
                    "report for task {task} without active slot in history {history:?}"
                );
            }
            _ => {}
        }
    }
    running.len()
}

fn pending_handles_from_history(history: &[HistoryEvent]) -> usize {
    let mut handles = BTreeSet::new();
    for &event in history {
        match event {
            HistoryEvent::Dispatched {
                task,
                outcome: RecordedDispatch::Running | RecordedDispatch::DryRun,
            } => {
                assert!(
                    handles.insert(task),
                    "duplicate handle for task {task} in history {history:?}"
                );
            }
            HistoryEvent::HandleFinished { task } => {
                assert!(
                    handles.remove(&task),
                    "handle finish for task {task} without pending handle in history {history:?}"
                );
            }
            _ => {}
        }
    }
    handles.len()
}

fn run_stopped_from_history(history: &[HistoryEvent], continue_mode: ContinueMode) -> bool {
    history
        .iter()
        .copied()
        .any(|event| event_stops_all(event, continue_mode))
}

fn settled_allowing_dependents(
    history: &[HistoryEvent],
    continue_mode: ContinueMode,
) -> BTreeSet<usize> {
    history
        .iter()
        .copied()
        .filter_map(|event| event_allows_dependents(event, continue_mode))
        .collect()
}

fn transitively_blocked_from_history(
    prereqs: &[BTreeSet<usize>],
    history: &[HistoryEvent],
    continue_mode: ContinueMode,
) -> BTreeSet<usize> {
    let mut blocked_roots: BTreeSet<usize> = history
        .iter()
        .copied()
        .filter_map(|event| event_blocks_dependents(event, continue_mode))
        .collect();

    if blocked_roots.is_empty() {
        return BTreeSet::new();
    }

    let mut dependents = vec![Vec::new(); prereqs.len()];
    for (task, deps) in prereqs.iter().enumerate() {
        for &dep in deps {
            dependents[dep].push(task);
        }
    }

    let mut transitively_blocked = BTreeSet::new();
    let mut queue: VecDeque<usize> = blocked_roots.iter().copied().collect();
    blocked_roots.clear();
    while let Some(node) = queue.pop_front() {
        for &dependent in &dependents[node] {
            if transitively_blocked.insert(dependent) {
                queue.push_back(dependent);
            }
        }
    }
    transitively_blocked
}

fn eligible_from_scratch(
    prereqs: &[BTreeSet<usize>],
    history: &[HistoryEvent],
    continue_mode: ContinueMode,
) -> BTreeSet<usize> {
    if run_stopped_from_history(history, continue_mode) {
        return BTreeSet::new();
    }

    let dispatched = dispatched_from_history(history);
    let settled = settled_allowing_dependents(history, continue_mode);
    let blocked = transitively_blocked_from_history(prereqs, history, continue_mode);

    (0..prereqs.len())
        .filter(|task| {
            !dispatched.contains(task)
                && !blocked.contains(task)
                && prereqs[*task].iter().all(|dep| settled.contains(dep))
        })
        .collect()
}

fn exec_result_for(outcome: ScriptedOutcome) -> Option<Result<ExecOutcome, InternalError>> {
    match outcome {
        ScriptedOutcome::Success => Some(Ok(ExecOutcome::Success(SuccessOutcome::Run))),
        ScriptedOutcome::CacheHit => Some(Ok(ExecOutcome::Success(SuccessOutcome::CacheHit))),
        ScriptedOutcome::TaskFailure => Some(Ok(ExecOutcome::Task {
            exit_code: Some(1),
            message: "task failed".to_owned(),
        })),
        ScriptedOutcome::Restarted => Some(Ok(ExecOutcome::Canceled(CancelReason::Restarted))),
        ScriptedOutcome::Shutdown => Some(Ok(ExecOutcome::Canceled(CancelReason::Shutdown))),
        ScriptedOutcome::InternalError => Some(Err(InternalError::UnknownChildExit)),
        ScriptedOutcome::Unreported => None,
    }
}

fn report_from_production_plan(
    cause: ReportCause,
    continue_mode: ContinueMode,
) -> (TaskReport, bool) {
    let exec_result = match cause {
        ReportCause::StoppedRun => Some(Ok(ExecOutcome::Canceled(CancelReason::Shutdown))),
        ReportCause::Scripted(outcome) => exec_result_for(outcome),
    };
    match exec_result {
        Some(result) => {
            let plan = CompletionPlan::new(&result, continue_mode);
            (TaskReport::Reported(plan.stop), plan.stops_processes())
        }
        None => (TaskReport::Unreported, false),
    }
}

fn dispatch_outcome_for(
    run_mode: RunMode,
    kind: TaskDispatchKind,
) -> (DispatchOutcome, RecordedDispatch) {
    match run_mode {
        RunMode::DryRun => match kind {
            TaskDispatchKind::DispatchError => {
                (DispatchOutcome::Failed, RecordedDispatch::DispatchFailed)
            }
            _ => (DispatchOutcome::DryRun, RecordedDispatch::DryRun),
        },
        RunMode::Watch => match kind {
            TaskDispatchKind::Running { .. } => {
                (DispatchOutcome::Running, RecordedDispatch::Running)
            }
            TaskDispatchKind::NoCommand | TaskDispatchKind::Persistent { .. } => {
                (DispatchOutcome::Completed, RecordedDispatch::Completed)
            }
            TaskDispatchKind::DispatchError => {
                (DispatchOutcome::Failed, RecordedDispatch::DispatchFailed)
            }
        },
        RunMode::Normal => match kind {
            TaskDispatchKind::Running { .. }
            | TaskDispatchKind::Persistent {
                has_command: true, ..
            } => (DispatchOutcome::Running, RecordedDispatch::Running),
            TaskDispatchKind::NoCommand
            | TaskDispatchKind::Persistent {
                has_command: false, ..
            } => (DispatchOutcome::Completed, RecordedDispatch::Completed),
            TaskDispatchKind::DispatchError => {
                (DispatchOutcome::Failed, RecordedDispatch::DispatchFailed)
            }
        },
    }
}

fn is_non_watch_running_persistent(run_mode: RunMode, kind: TaskDispatchKind) -> bool {
    matches!(run_mode, RunMode::Normal)
        && matches!(
            kind,
            TaskDispatchKind::Persistent {
                has_command: true,
                ..
            }
        )
}

fn collect_deliverable_events(
    in_flight: &BTreeMap<usize, InFlightTask>,
    wait_for: WaitFor,
    include_deferred: bool,
) -> Vec<DeliverableEvent> {
    let mut events = Vec::new();
    for (&task, entry) in in_flight {
        if entry.hold_until_settled && !include_deferred {
            continue;
        }
        match wait_for {
            WaitFor::ReportOnly => {
                if entry.needs_report {
                    events.push(DeliverableEvent::Report(task));
                }
            }
            WaitFor::HandlesOnly => {
                if entry.needs_handle {
                    events.push(DeliverableEvent::Handle(task));
                }
            }
            WaitFor::ReportOrHandle => match (
                entry.needs_report,
                entry.needs_handle,
                entry.handle_before_report,
            ) {
                (true, true, true) => events.push(DeliverableEvent::Handle(task)),
                (true, true, false) => events.push(DeliverableEvent::Report(task)),
                (true, false, _) => events.push(DeliverableEvent::Report(task)),
                (false, true, _) => events.push(DeliverableEvent::Handle(task)),
                (false, false, _) => {}
            },
        }
    }
    events
}

fn replay_and_check_full_history(
    prereqs: &[BTreeSet<usize>],
    capacity: usize,
    continue_mode: ContinueMode,
    history: &[HistoryEvent],
) {
    for idx in 0..history.len() {
        let prefix = &history[..idx];
        let event = history[idx];
        if let HistoryEvent::Dispatched { task, outcome } = event {
            let eligible = eligible_from_scratch(prereqs, prefix, continue_mode);
            assert!(
                !run_stopped_from_history(prefix, continue_mode),
                "history[{idx}] dispatched task {task} after run stopped: {history:?}"
            );
            assert!(
                eligible.contains(&task),
                "history[{idx}] dispatched ineligible task {task}; eligible={eligible:?}, \
                 prereqs={prereqs:?}, history={history:?}"
            );
            let slots_before = active_slots_from_history(prefix);
            assert!(
                slots_before < capacity,
                "history[{idx}] exceeded capacity {capacity} (active_slots={slots_before}) when \
                 dispatching {task} ({outcome:?})"
            );
            let settled_before = settled_allowing_dependents(prefix, continue_mode);
            for &dep in &prereqs[task] {
                assert!(
                    settled_before.contains(&dep),
                    "history[{idx}] violated partial order: task {task} dispatched before \
                     prerequisite {dep} allowed dependents"
                );
            }
            let blocked_before = transitively_blocked_from_history(prereqs, prefix, continue_mode);
            assert!(
                !blocked_before.contains(&task),
                "history[{idx}] violated failure propagation: task {task} dispatched despite \
                 blocked ancestor (blocked={blocked_before:?})"
            );
        }
    }
}

fn run_scenario(scenario: &DagScenario) {
    let (graph, id_to_index) = build_petgraph(scenario);
    let prereqs = prerequisites_from_graph(&graph, &id_to_index, scenario.node_count);
    let capacity = NonZeroUsize::new(scenario.capacity).expect("capacity must be non-zero");

    let mut state = ScheduleState::new(&graph, capacity).expect("generated DAG must be acyclic");
    let mut history = Vec::new();
    let mut in_flight: BTreeMap<usize, InFlightTask> = BTreeMap::new();
    let mut step = 0usize;
    let mut choice_cursor = 0usize;
    let mut canceled = false;
    let mut persistent_settlement_checked = false;
    let max_steps = scenario.node_count * 4 + 16;

    loop {
        assert!(
            step <= max_steps,
            "scheduler failed to terminate within {max_steps} steps; scenario={scenario:?}, \
             history={history:?}"
        );

        if !canceled && scenario.cancel_at_step == Some(step) {
            state.cancel();
            if scenario.repeat_cancel {
                state.cancel();
            }
            history.push(HistoryEvent::Canceled);
            canceled = true;
        }
        step += 1;

        let eligible_now = eligible_from_scratch(&prereqs, &history, scenario.continue_mode);
        let active_slots_now = active_slots_from_history(&history);
        let pending_handles_now = pending_handles_from_history(&history);
        let stopped_now = run_stopped_from_history(&history, scenario.continue_mode);

        assert_eq!(
            state.active_slots(),
            active_slots_now,
            "ScheduleState::active_slots drifted from history at step {step}"
        );
        assert_eq!(
            state.pending_handles(),
            pending_handles_now,
            "ScheduleState::pending_handles drifted from history at step {step}"
        );
        assert_eq!(
            state.is_stopping(),
            stopped_now,
            "ScheduleState::is_stopping drifted from history at step {step}"
        );

        match state.next_action() {
            ScheduleAction::Dispatch(ticket) => {
                let task = id_to_index[ticket.task_id()];
                let scheduled = ticket.task();

                assert!(
                    !stopped_now,
                    "dispatched task {task} while run was already stopped; history={history:?}"
                );
                assert!(
                    eligible_now.contains(&task),
                    "dispatched task {task} not in eligible_from_scratch {eligible_now:?}; \
                     prereqs={prereqs:?}, history={history:?}"
                );
                assert!(
                    active_slots_now < scenario.capacity,
                    "dispatching task {task} exceeded capacity {} \
                     (active_slots={active_slots_now})",
                    scenario.capacity
                );
                assert_eq!(state.active_slots(), active_slots_now + 1);

                let kind = scenario.tasks[task];
                let (dispatch_outcome, recorded_dispatch) =
                    dispatch_outcome_for(scenario.run_mode, kind);
                state.on_dispatched(ticket, dispatch_outcome);
                history.push(HistoryEvent::Dispatched {
                    task,
                    outcome: recorded_dispatch,
                });

                match dispatch_outcome {
                    DispatchOutcome::Running => {
                        let (outcome, handle_before_report, hold_until_settled) = match kind {
                            TaskDispatchKind::Running {
                                outcome,
                                handle_before_report,
                            } => (outcome, handle_before_report, false),
                            TaskDispatchKind::Persistent {
                                exit: PersistentExit::HoldUntilSettled(outcome),
                                handle_before_report,
                                ..
                            } => (outcome, handle_before_report, true),
                            TaskDispatchKind::Persistent {
                                exit: PersistentExit::ExitDuringRun(outcome),
                                handle_before_report,
                                ..
                            } => (outcome, handle_before_report, false),
                            TaskDispatchKind::NoCommand | TaskDispatchKind::DispatchError => {
                                unreachable!("Running dispatch only comes from runnable tasks")
                            }
                        };
                        in_flight.insert(
                            task,
                            InFlightTask {
                                scheduled,
                                needs_report: true,
                                needs_handle: true,
                                handle_before_report,
                                scripted_outcome: Some(outcome),
                                hold_until_settled,
                            },
                        );
                    }
                    DispatchOutcome::DryRun => {
                        in_flight.insert(
                            task,
                            InFlightTask {
                                scheduled,
                                needs_report: false,
                                needs_handle: true,
                                handle_before_report: false,
                                scripted_outcome: None,
                                hold_until_settled: false,
                            },
                        );
                    }
                    DispatchOutcome::Completed | DispatchOutcome::Failed => {}
                }
            }
            ScheduleAction::Wait(wait_for) => {
                assert!(
                    stopped_now || active_slots_now == scenario.capacity || eligible_now.is_empty(),
                    "scheduler waited ({wait_for:?}) while active_slots={active_slots_now} < \
                     capacity={} and eligible_from_scratch={eligible_now:?} was non-empty; \
                     history={history:?}",
                    scenario.capacity
                );
                let expected_wait = match (active_slots_now > 0, pending_handles_now > 0) {
                    (true, true) => WaitFor::ReportOrHandle,
                    (true, false) => WaitFor::ReportOnly,
                    (false, true) => WaitFor::HandlesOnly,
                    (false, false) => {
                        panic!("scheduler returned Wait({wait_for:?}) with nothing in flight")
                    }
                };
                assert_eq!(
                    wait_for, expected_wait,
                    "WaitFor mismatch at step {step}: active_slots={active_slots_now}, \
                     pending_handles={pending_handles_now}"
                );

                let mut available = collect_deliverable_events(&in_flight, wait_for, stopped_now);
                if available.is_empty() {
                    // Only deferred persistent tasks remain in flight. If slots
                    // are still free and the run has not stopped, every
                    // unblocked non-persistent task must already have settled.
                    if !stopped_now
                        && !persistent_settlement_checked
                        && active_slots_now < scenario.capacity
                    {
                        persistent_settlement_checked = true;
                        let dispatched = dispatched_from_history(&history);
                        let blocked = transitively_blocked_from_history(
                            &prereqs,
                            &history,
                            scenario.continue_mode,
                        );
                        for task in 0..scenario.node_count {
                            if !is_non_watch_running_persistent(
                                scenario.run_mode,
                                scenario.tasks[task],
                            ) && !blocked.contains(&task)
                            {
                                assert!(
                                    dispatched.contains(&task),
                                    "non-persistent task {task} starved while persistent tasks \
                                     held {active_slots_now}/{} slots; history={history:?}",
                                    scenario.capacity
                                );
                            }
                        }
                    }
                    available = collect_deliverable_events(&in_flight, wait_for, true);
                }

                assert!(
                    !available.is_empty(),
                    "Wait({wait_for:?}) had no deliverable in-flight events; \
                     in_flight={in_flight:?}"
                );

                let selector = scenario
                    .event_choices
                    .get(choice_cursor)
                    .copied()
                    .unwrap_or(0);
                choice_cursor += 1;
                let chosen = available[selector % available.len()];

                match chosen {
                    DeliverableEvent::Report(task) => {
                        let entry = in_flight.get_mut(&task).expect("in-flight task for report");
                        assert!(entry.needs_report);
                        entry.needs_report = false;
                        let scheduled = entry.scheduled;
                        let cause = if stopped_now && entry.hold_until_settled {
                            ReportCause::StoppedRun
                        } else {
                            ReportCause::Scripted(
                                entry
                                    .scripted_outcome
                                    .expect("running task must have scripted outcome"),
                            )
                        };
                        let should_remove = !entry.needs_handle;
                        if should_remove {
                            in_flight.remove(&task);
                        }

                        let (report, stops_processes) =
                            report_from_production_plan(cause, scenario.continue_mode);
                        state.on_report(scheduled, report);
                        history.push(HistoryEvent::Reported { task, cause });

                        if stops_processes && scenario.cancel_on_stop_processes && !canceled {
                            state.cancel();
                            history.push(HistoryEvent::Canceled);
                            canceled = true;
                        }
                    }
                    DeliverableEvent::Handle(task) => {
                        let entry = in_flight.get_mut(&task).expect("in-flight task for handle");
                        assert!(entry.needs_handle);
                        entry.needs_handle = false;
                        let scheduled = entry.scheduled;
                        let should_remove = !entry.needs_report;
                        if should_remove {
                            in_flight.remove(&task);
                        }

                        state.on_handle_finished(scheduled);
                        history.push(HistoryEvent::HandleFinished { task });
                    }
                }
            }
            ScheduleAction::Complete => {
                assert_eq!(
                    active_slots_now, 0,
                    "completed with {active_slots_now} active slots remaining; history={history:?}"
                );
                assert_eq!(
                    pending_handles_now, 0,
                    "completed with {pending_handles_now} pending handles remaining; \
                     history={history:?}"
                );
                assert!(
                    in_flight.is_empty(),
                    "completed while in-flight map still held {in_flight:?}"
                );
                assert!(
                    eligible_now.is_empty(),
                    "completed with eligible tasks remaining: {eligible_now:?}; \
                     history={history:?}"
                );

                let dispatched = dispatched_from_history(&history);
                if !stopped_now {
                    let blocked = transitively_blocked_from_history(
                        &prereqs,
                        &history,
                        scenario.continue_mode,
                    );
                    for task in 0..scenario.node_count {
                        let id = task_id_for(task);
                        if blocked.contains(&task) {
                            assert!(
                                !dispatched.contains(&task),
                                "blocked task {task} was dispatched; blocked={blocked:?}, \
                                 history={history:?}"
                            );
                            assert_eq!(
                                state.phase_of(&id),
                                Some(TaskPhase::Skipped),
                                "blocked task {task} should end Skipped"
                            );
                        } else {
                            assert!(
                                dispatched.contains(&task),
                                "unblocked task {task} never ran in non-stopped run; \
                                 blocked={blocked:?}, history={history:?}"
                            );
                            assert_eq!(
                                state.phase_of(&id),
                                Some(TaskPhase::Completed),
                                "dispatched task {task} should end Completed"
                            );
                        }
                    }
                } else {
                    for task in 0..scenario.node_count {
                        let id = task_id_for(task);
                        let expected_phase = if dispatched.contains(&task) {
                            TaskPhase::Completed
                        } else {
                            TaskPhase::Skipped
                        };
                        assert_eq!(
                            state.phase_of(&id),
                            Some(expected_phase),
                            "task {task} ended in wrong phase after stopped run"
                        );
                    }
                }

                replay_and_check_full_history(
                    &prereqs,
                    scenario.capacity,
                    scenario.continue_mode,
                    &history,
                );
                return;
            }
        }
    }
}

fn scripted_outcome_strategy() -> impl Strategy<Value = ScriptedOutcome> {
    prop_oneof![
        11 => Just(ScriptedOutcome::Success),
        3 => Just(ScriptedOutcome::CacheHit),
        4 => Just(ScriptedOutcome::TaskFailure),
        1 => Just(ScriptedOutcome::Restarted),
        1 => Just(ScriptedOutcome::Shutdown),
        1 => Just(ScriptedOutcome::InternalError),
        1 => Just(ScriptedOutcome::Unreported),
    ]
}

fn continue_mode_strategy() -> impl Strategy<Value = ContinueMode> {
    prop_oneof![
        Just(ContinueMode::Never),
        Just(ContinueMode::DependenciesSuccessful),
        Just(ContinueMode::Always),
    ]
}

fn run_mode_strategy() -> impl Strategy<Value = RunMode> {
    prop_oneof![
        6 => Just(RunMode::Normal),
        2 => Just(RunMode::Watch),
        2 => Just(RunMode::DryRun),
    ]
}

fn finite_task_strategy() -> impl Strategy<Value = TaskDispatchKind> {
    prop_oneof![
        12 => (scripted_outcome_strategy(), any::<bool>()).prop_map(
            |(outcome, handle_before_report)| TaskDispatchKind::Running {
                outcome,
                handle_before_report,
            },
        ),
        2 => Just(TaskDispatchKind::NoCommand),
        1 => Just(TaskDispatchKind::DispatchError),
    ]
}

fn persistent_exit_strategy() -> impl Strategy<Value = PersistentExit> {
    prop_oneof![
        3 => scripted_outcome_strategy().prop_map(PersistentExit::HoldUntilSettled),
        2 => scripted_outcome_strategy().prop_map(PersistentExit::ExitDuringRun),
    ]
}

fn sink_task_strategy() -> impl Strategy<Value = TaskDispatchKind> {
    prop_oneof![
        3 => finite_task_strategy(),
        2 => (
            prop::bool::weighted(0.85),
            persistent_exit_strategy(),
            any::<bool>(),
        )
            .prop_map(|(has_command, exit, handle_before_report)| {
                TaskDispatchKind::Persistent {
                    has_command,
                    exit,
                    handle_before_report,
                }
            }),
    ]
}

fn dag_edges_strategy(
    node_count: usize,
) -> impl Strategy<Value = (Vec<(usize, usize)>, Vec<usize>)> {
    let labels: Vec<usize> = (0..node_count).collect();
    let pairs: Vec<(usize, usize)> = (1..node_count)
        .flat_map(|dependent| (0..dependent).map(move |dependency| (dependent, dependency)))
        .collect();
    (
        Just(labels).prop_shuffle(),
        prop::collection::vec(
            prop_oneof![
                65 => Just(0u8),
                30 => Just(1u8),
                5 => Just(2u8),
            ],
            pairs.len(),
        ),
        prop::collection::vec(any::<bool>(), node_count),
    )
        .prop_map(move |(order, multiplicities, root_flags)| {
            let mut edges = Vec::new();
            for (&(dependent, dependency), count) in pairs.iter().zip(multiplicities) {
                for _ in 0..count {
                    edges.push((order[dependent], order[dependency]));
                }
            }
            let root_edges = root_flags
                .into_iter()
                .enumerate()
                .filter_map(|(idx, connected)| connected.then_some(idx))
                .collect();
            (edges, root_edges)
        })
}

fn scenario_strategy() -> impl Strategy<Value = DagScenario> {
    (0usize..=MAX_DAG_NODES).prop_flat_map(|node_count| {
        let max_capacity = (node_count + 2).max(1);
        let max_cancel_step = node_count * 2 + 2;
        let choice_len = node_count * 4 + 8;

        (
            dag_edges_strategy(node_count),
            run_mode_strategy(),
            continue_mode_strategy(),
            1usize..=max_capacity,
            prop_oneof![
                3 => Just(None),
                1 => (0usize..=max_cancel_step).prop_map(Some),
            ],
            any::<bool>(),
            any::<bool>(),
            prop::collection::vec(0usize..16, choice_len),
        )
            .prop_flat_map(
                move |(
                    (edges, root_edges),
                    run_mode,
                    continue_mode,
                    capacity,
                    cancel_at_step,
                    repeat_cancel,
                    cancel_on_stop_processes,
                    event_choices,
                )| {
                    // Only nodes with no dependents can be command-bearing
                    // persistent tasks, matching engine validation.
                    let has_dependent: Vec<bool> = (0..node_count)
                        .map(|idx| edges.iter().any(|&(_, dependency)| dependency == idx))
                        .collect();

                    let task_strategies: Vec<BoxedStrategy<TaskDispatchKind>> = (0..node_count)
                        .map(|idx| {
                            if has_dependent[idx] {
                                finite_task_strategy().boxed()
                            } else {
                                sink_task_strategy().boxed()
                            }
                        })
                        .collect();

                    task_strategies.prop_map(move |tasks| DagScenario {
                        node_count,
                        edges: edges.clone(),
                        root_edges: root_edges.clone(),
                        run_mode,
                        continue_mode,
                        capacity,
                        tasks,
                        cancel_at_step,
                        repeat_cancel,
                        cancel_on_stop_processes,
                        event_choices: event_choices.clone(),
                    })
                },
            )
    })
}

fn persistent_focus_scenario_strategy() -> impl Strategy<Value = DagScenario> {
    (2usize..=MAX_DAG_NODES).prop_flat_map(|node_count| {
        let max_capacity = node_count + 1;
        let max_cancel_step = node_count * 2 + 2;
        let choice_len = node_count * 4 + 8;

        (
            dag_edges_strategy(node_count),
            prop_oneof![
                3 => Just(RunMode::Normal),
                1 => Just(RunMode::Watch),
            ],
            continue_mode_strategy(),
            1usize..=max_capacity,
            prop_oneof![
                3 => Just(None),
                1 => (0usize..=max_cancel_step).prop_map(Some),
            ],
            any::<bool>(),
            any::<bool>(),
            prop::collection::vec(0usize..16, choice_len),
        )
            .prop_flat_map(
                move |(
                    (edges, root_edges),
                    run_mode,
                    continue_mode,
                    capacity,
                    cancel_at_step,
                    repeat_cancel,
                    cancel_on_stop_processes,
                    event_choices,
                )| {
                    let sinks: Vec<usize> = (0..node_count)
                        .filter(|&idx| !edges.iter().any(|&(_, dependency)| dependency == idx))
                        .collect();
                    let forced_persistent = sinks[0];

                    let task_strategies: Vec<BoxedStrategy<TaskDispatchKind>> = (0..node_count)
                        .map(|idx| {
                            if idx == forced_persistent {
                                (scripted_outcome_strategy(), any::<bool>())
                                    .prop_map(|(outcome, handle_before_report)| {
                                        TaskDispatchKind::Persistent {
                                            has_command: true,
                                            exit: PersistentExit::HoldUntilSettled(outcome),
                                            handle_before_report,
                                        }
                                    })
                                    .boxed()
                            } else if sinks.contains(&idx) {
                                sink_task_strategy().boxed()
                            } else {
                                finite_task_strategy().boxed()
                            }
                        })
                        .collect();

                    task_strategies.prop_map(move |tasks| DagScenario {
                        node_count,
                        edges: edges.clone(),
                        root_edges: root_edges.clone(),
                        run_mode,
                        continue_mode,
                        capacity,
                        tasks,
                        cancel_at_step,
                        repeat_cancel,
                        cancel_on_stop_processes,
                        event_choices: event_choices.clone(),
                    })
                },
            )
    })
}

fn run_history_property(cases: u32) {
    let mut runner = TestRunner::new(proptest_config(cases));
    runner
        .run(&scenario_strategy(), |scenario| {
            run_scenario(&scenario);
            Ok(())
        })
        .unwrap();
}

fn run_persistent_property(cases: u32) {
    let mut runner = TestRunner::new(proptest_config(cases));
    runner
        .run(&persistent_focus_scenario_strategy(), |scenario| {
            run_scenario(&scenario);
            Ok(())
        })
        .unwrap();
}

#[test]
fn scheduler_histories_satisfy_eligibility_from_scratch() {
    run_history_property(DEFAULT_HISTORY_CASES);
}

#[test]
fn persistent_tasks_hold_capacity_while_finite_work_progresses_and_drains() {
    run_persistent_property(DEFAULT_PERSISTENT_CASES);
}

#[test]
#[ignore = "extended generated scheduler history exploration; run with --ignored"]
fn scheduler_histories_satisfy_eligibility_from_scratch_extended() {
    run_history_property(EXTENDED_HISTORY_CASES);
}

#[test]
#[ignore = "extended generated persistent scheduler exploration; run with --ignored"]
fn persistent_tasks_hold_capacity_while_finite_work_progresses_and_drains_extended() {
    run_persistent_property(EXTENDED_PERSISTENT_CASES);
}
