use std::{
    collections::{HashMap, VecDeque},
    num::NonZeroUsize,
};

use petgraph::{Direction, Graph};
use turborepo_task_graph::TaskNode;
use turborepo_task_id::TaskId;
use turborepo_types::StopExecution;

use super::{Error, TaskReport};

/// Dense identifier for a runnable task inside [`ScheduleState`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct ScheduledTask(usize);

/// Move-only proof that [`ScheduleState`] reserved a capacity slot to dispatch
/// a task. Consumed by [`ScheduleState::on_dispatched`].
#[must_use = "every dispatch ticket must be resolved via ScheduleState::on_dispatched"]
#[derive(Debug)]
pub(crate) struct DispatchTicket {
    task: ScheduledTask,
    task_id: TaskId<'static>,
}

impl DispatchTicket {
    pub(crate) fn task(&self) -> ScheduledTask {
        self.task
    }

    pub(crate) fn task_id(&self) -> &TaskId<'static> {
        &self.task_id
    }
}

/// Result of handing a [`DispatchTicket`] to the runner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DispatchOutcome {
    /// Spawned an async task that holds its capacity slot until its
    /// [`TaskReport`] arrives and owns a handle that must drain.
    Running,
    /// Spawned a dry-run handle whose slot releases immediately while its
    /// handle still drains before the schedule completes.
    DryRun,
    /// Completed without a drained handle (no command or watch-mode persistent
    /// background task); releases its slot and unblocks dependents immediately.
    Completed,
    /// Failed before spawning; releases its slot, stops further dispatches,
    /// and drains only already-spawned handles.
    Failed,
}

/// Scheduling effect of a finished task's report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FailurePolicyDecision {
    /// Unblock downstream dependents whose dependencies are all satisfied.
    Continue,
    /// Skip all transitive dependents while allowing independent tasks to run.
    SkipDependents,
    /// Stop dispatching remaining tasks and drain only in-flight work.
    StopAll,
}

impl From<TaskReport> for FailurePolicyDecision {
    fn from(report: TaskReport) -> Self {
        match report {
            TaskReport::Reported(Ok(())) | TaskReport::Unreported => Self::Continue,
            TaskReport::Reported(Err(StopExecution::DependentTasks)) => Self::SkipDependents,
            TaskReport::Reported(Err(StopExecution::AllTasks)) => Self::StopAll,
        }
    }
}

/// Which async events can make progress while [`ScheduleState`] cannot
/// dispatch immediately.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WaitFor {
    /// Both active slots (awaiting reports) and spawned handles are in flight.
    ReportOrHandle,
    /// Active slots still have unread reports, with no pending handles.
    ReportOnly,
    /// All scheduling slots are free; only spawned handles remain to drain.
    HandlesOnly,
}

/// Next step decided by [`ScheduleState`] without performing any I/O or
/// spawning.
#[must_use]
#[derive(Debug)]
pub(crate) enum ScheduleAction {
    /// Start the next ready task under the configured capacity limit.
    Dispatch(DispatchTicket),
    /// Wait for the indicated in-flight events before asking again.
    Wait(WaitFor),
    /// Every task has completed or been skipped and every spawned handle has
    /// drained.
    Complete,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StopReason {
    AllTasks,
    DispatchError,
    Canceled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RunPhase {
    Active,
    Stopping(StopReason),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TaskPhase {
    Waiting { remaining_deps: NonZeroUsize },
    Ready,
    Dispatching,
    Running,
    DrainingHandle,
    AwaitingReport,
    Completed,
    Skipped,
}

struct TaskEntry {
    task_id: TaskId<'static>,
    phase: TaskPhase,
    dependents: Vec<ScheduledTask>,
}

/// Pure scheduling state machine tracking readiness, capacity, failure policy,
/// cancellation, and handle draining independently of task spawning.
pub(crate) struct ScheduleState {
    tasks: Vec<TaskEntry>,
    ready: VecDeque<ScheduledTask>,
    capacity: NonZeroUsize,
    active_slots: usize,
    pending_handles: usize,
    run_phase: RunPhase,
}

impl ScheduleState {
    pub(crate) fn new(graph: &Graph<TaskNode, ()>, capacity: NonZeroUsize) -> Result<Self, Error> {
        if petgraph::algo::is_cyclic_directed(graph) {
            return Err(Error::CyclicTaskGraph);
        }

        let mut node_to_task = HashMap::new();
        let mut ordered_nodes = Vec::new();
        let mut tasks = Vec::new();

        for node_idx in graph.node_indices() {
            if let Some(TaskNode::Task(task_id)) = graph.node_weight(node_idx) {
                let task = ScheduledTask(tasks.len());
                node_to_task.insert(node_idx, task);
                ordered_nodes.push((node_idx, task));
                tasks.push(TaskEntry {
                    task_id: task_id.clone(),
                    phase: TaskPhase::Ready,
                    dependents: Vec::new(),
                });
            }
        }

        let mut ready = VecDeque::with_capacity(tasks.len());
        let mut deps = Vec::new();
        for (node_idx, task) in ordered_nodes {
            deps.clear();
            for dep_node in graph.neighbors_directed(node_idx, Direction::Outgoing) {
                if let Some(&dep_task) = node_to_task.get(&dep_node) {
                    deps.push(dep_task);
                }
            }
            // Deduplicate parallel edges so each unique dependency decrements once.
            deps.sort_unstable_by_key(|dep| dep.0);
            deps.dedup();

            for &dep_task in &deps {
                tasks[dep_task.0].dependents.push(task);
            }

            match NonZeroUsize::new(deps.len()) {
                Some(remaining_deps) => {
                    tasks[task.0].phase = TaskPhase::Waiting { remaining_deps };
                }
                None => {
                    tasks[task.0].phase = TaskPhase::Ready;
                    ready.push_back(task);
                }
            }
        }

        Ok(Self {
            tasks,
            ready,
            capacity,
            active_slots: 0,
            pending_handles: 0,
            run_phase: RunPhase::Active,
        })
    }

    pub(crate) fn next_action(&mut self) -> ScheduleAction {
        if matches!(self.run_phase, RunPhase::Active)
            && self.active_slots < self.capacity.get()
            && let Some(task) = self.ready.pop_front()
        {
            let entry = &mut self.tasks[task.0];
            debug_assert_eq!(entry.phase, TaskPhase::Ready);
            entry.phase = TaskPhase::Dispatching;
            self.active_slots += 1;
            return ScheduleAction::Dispatch(DispatchTicket {
                task,
                task_id: entry.task_id.clone(),
            });
        }

        match (self.active_slots > 0, self.pending_handles > 0) {
            (true, true) => ScheduleAction::Wait(WaitFor::ReportOrHandle),
            (true, false) => ScheduleAction::Wait(WaitFor::ReportOnly),
            (false, true) => ScheduleAction::Wait(WaitFor::HandlesOnly),
            (false, false) => ScheduleAction::Complete,
        }
    }

    pub(crate) fn on_dispatched(&mut self, ticket: DispatchTicket, outcome: DispatchOutcome) {
        let task = ticket.task;
        assert_eq!(
            self.tasks[task.0].phase,
            TaskPhase::Dispatching,
            "on_dispatched requires a task in Dispatching phase"
        );

        match outcome {
            DispatchOutcome::Running => {
                self.tasks[task.0].phase = TaskPhase::Running;
                self.pending_handles += 1;
            }
            DispatchOutcome::DryRun => {
                self.tasks[task.0].phase = TaskPhase::DrainingHandle;
                self.active_slots -= 1;
                self.pending_handles += 1;
                if matches!(self.run_phase, RunPhase::Active) {
                    self.unblock_dependents(task);
                }
            }
            DispatchOutcome::Completed => {
                self.tasks[task.0].phase = TaskPhase::Completed;
                self.active_slots -= 1;
                if matches!(self.run_phase, RunPhase::Active) {
                    self.unblock_dependents(task);
                }
            }
            DispatchOutcome::Failed => {
                self.tasks[task.0].phase = TaskPhase::Completed;
                self.active_slots -= 1;
                self.stop_run(StopReason::DispatchError);
            }
        }
    }

    pub(crate) fn on_report(&mut self, task: ScheduledTask, report: TaskReport) {
        match self.tasks[task.0].phase {
            TaskPhase::Running => {
                self.tasks[task.0].phase = TaskPhase::DrainingHandle;
            }
            TaskPhase::AwaitingReport => {
                self.tasks[task.0].phase = TaskPhase::Completed;
            }
            phase => {
                panic!(
                    "unexpected task report for {} in phase {phase:?}",
                    self.tasks[task.0].task_id
                );
            }
        }
        self.active_slots -= 1;

        match FailurePolicyDecision::from(report) {
            FailurePolicyDecision::Continue => {
                if matches!(self.run_phase, RunPhase::Active) {
                    self.unblock_dependents(task);
                }
            }
            FailurePolicyDecision::SkipDependents => {
                self.skip_dependents(task);
            }
            FailurePolicyDecision::StopAll => {
                self.stop_run(StopReason::AllTasks);
            }
        }
    }

    pub(crate) fn on_handle_finished(&mut self, task: ScheduledTask) {
        match self.tasks[task.0].phase {
            TaskPhase::Running => {
                self.tasks[task.0].phase = TaskPhase::AwaitingReport;
            }
            TaskPhase::DrainingHandle => {
                self.tasks[task.0].phase = TaskPhase::Completed;
            }
            phase => {
                panic!(
                    "unexpected handle completion for {} in phase {phase:?}",
                    self.tasks[task.0].task_id
                );
            }
        }
        self.pending_handles -= 1;
    }

    pub(crate) fn cancel(&mut self) {
        self.stop_run(StopReason::Canceled);
    }

    #[cfg(test)]
    pub(crate) fn active_slots(&self) -> usize {
        self.active_slots
    }

    #[cfg(test)]
    pub(crate) fn pending_handles(&self) -> usize {
        self.pending_handles
    }

    #[cfg(test)]
    pub(crate) fn is_stopping(&self) -> bool {
        matches!(self.run_phase, RunPhase::Stopping(_))
    }

    #[cfg(test)]
    pub(crate) fn phase_of(&self, task_id: &TaskId<'static>) -> Option<TaskPhase> {
        self.tasks
            .iter()
            .find(|entry| &entry.task_id == task_id)
            .map(|entry| entry.phase)
    }

    fn unblock_dependents(&mut self, task: ScheduledTask) {
        let len = self.tasks[task.0].dependents.len();
        for idx in 0..len {
            let dependent = self.tasks[task.0].dependents[idx];
            let entry = &mut self.tasks[dependent.0];
            if let TaskPhase::Waiting { remaining_deps } = entry.phase {
                match NonZeroUsize::new(remaining_deps.get() - 1) {
                    Some(remaining) => {
                        entry.phase = TaskPhase::Waiting {
                            remaining_deps: remaining,
                        };
                    }
                    None => {
                        entry.phase = TaskPhase::Ready;
                        self.ready.push_back(dependent);
                    }
                }
            }
        }
    }

    fn skip_dependents(&mut self, task: ScheduledTask) {
        let mut stack = self.tasks[task.0].dependents.clone();
        while let Some(dependent) = stack.pop() {
            debug_assert!(
                matches!(
                    self.tasks[dependent.0].phase,
                    TaskPhase::Waiting { .. } | TaskPhase::Skipped
                ),
                "dependent {} of {} cannot be ready or running before its dependency reported",
                self.tasks[dependent.0].task_id,
                self.tasks[task.0].task_id,
            );
            let entry = &mut self.tasks[dependent.0];
            if matches!(entry.phase, TaskPhase::Waiting { .. }) {
                entry.phase = TaskPhase::Skipped;
                stack.extend_from_slice(&entry.dependents);
            }
        }
    }

    fn stop_run(&mut self, reason: StopReason) {
        if matches!(self.run_phase, RunPhase::Stopping(_)) {
            return;
        }
        self.run_phase = RunPhase::Stopping(reason);
        while let Some(task) = self.ready.pop_front() {
            debug_assert_eq!(self.tasks[task.0].phase, TaskPhase::Ready);
            self.tasks[task.0].phase = TaskPhase::Skipped;
        }
        for entry in &mut self.tasks {
            if matches!(entry.phase, TaskPhase::Waiting { .. }) {
                entry.phase = TaskPhase::Skipped;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroUsize;

    use petgraph::Graph;
    use turborepo_task_graph::TaskNode;
    use turborepo_task_id::TaskId;
    use turborepo_types::StopExecution;

    use super::{
        DispatchOutcome, DispatchTicket, FailurePolicyDecision, ScheduleAction, ScheduleState,
        TaskPhase, WaitFor,
    };
    use crate::schedule::{Error, TaskReport};

    fn task(pkg: &str, name: &str) -> TaskId<'static> {
        TaskId::new(pkg, name).into_owned()
    }

    fn nz(n: usize) -> NonZeroUsize {
        NonZeroUsize::new(n).unwrap()
    }

    fn make_graph(
        tasks: &[TaskId<'static>],
        edges: &[(usize, usize)],
        connected_to_root: &[usize],
    ) -> Graph<TaskNode, ()> {
        let mut graph = Graph::new();
        let root = graph.add_node(TaskNode::Root);
        let nodes = tasks
            .iter()
            .cloned()
            .map(|id| graph.add_node(TaskNode::Task(id)))
            .collect::<Vec<_>>();
        for &(dependent, dependency) in edges {
            graph.add_edge(nodes[dependent], nodes[dependency], ());
        }
        for &idx in connected_to_root {
            graph.add_edge(nodes[idx], root, ());
        }
        graph
    }

    fn expect_dispatch(state: &mut ScheduleState) -> DispatchTicket {
        match state.next_action() {
            ScheduleAction::Dispatch(ticket) => ticket,
            other => panic!("expected Dispatch, got {other:?}"),
        }
    }

    #[test]
    fn empty_graph_completes_immediately() {
        let graph = make_graph(&[], &[], &[]);
        let mut state = ScheduleState::new(&graph, nz(2)).unwrap();

        assert!(matches!(state.next_action(), ScheduleAction::Complete));
        assert_eq!(state.active_slots(), 0);
        assert_eq!(state.pending_handles(), 0);
    }

    #[test]
    fn cyclic_graphs_and_self_loops_are_rejected() {
        let a = task("a", "build");
        let b = task("b", "build");

        let cycle = make_graph(&[a.clone(), b], &[(0, 1), (1, 0)], &[]);
        assert!(matches!(
            ScheduleState::new(&cycle, nz(2)),
            Err(Error::CyclicTaskGraph)
        ));

        let self_loop = make_graph(&[a], &[(0, 0)], &[]);
        assert!(matches!(
            ScheduleState::new(&self_loop, nz(1)),
            Err(Error::CyclicTaskGraph)
        ));
    }

    #[test]
    fn diamond_readiness_deduplicates_parallel_edges() {
        let base = task("base", "build");
        let lib_a = task("lib-a", "build");
        let lib_b = task("lib-b", "build");
        let app = task("app", "build");
        let graph = make_graph(
            &[base.clone(), lib_a.clone(), lib_b.clone(), app.clone()],
            &[(1, 0), (2, 0), (3, 1), (3, 1), (3, 2)],
            &[0],
        );

        let mut state = ScheduleState::new(&graph, nz(4)).unwrap();

        let base_ticket = expect_dispatch(&mut state);
        assert_eq!(base_ticket.task_id(), &base);
        let base_task = base_ticket.task();
        state.on_dispatched(base_ticket, DispatchOutcome::Running);
        assert!(matches!(
            state.next_action(),
            ScheduleAction::Wait(WaitFor::ReportOrHandle)
        ));

        state.on_report(base_task, TaskReport::Reported(Ok(())));
        let t1 = expect_dispatch(&mut state);
        let t2 = expect_dispatch(&mut state);
        let dispatched = [t1.task_id().clone(), t2.task_id().clone()];
        assert_eq!(dispatched, [lib_a.clone(), lib_b.clone()]);
        let lib_a_task = t1.task();
        let lib_b_task = t2.task();
        state.on_dispatched(t1, DispatchOutcome::Running);
        state.on_dispatched(t2, DispatchOutcome::Running);
        assert!(matches!(
            state.next_action(),
            ScheduleAction::Wait(WaitFor::ReportOrHandle)
        ));

        state.on_report(lib_a_task, TaskReport::Reported(Ok(())));
        assert_eq!(
            state.phase_of(&app),
            Some(TaskPhase::Waiting {
                remaining_deps: nz(1)
            })
        );
        assert!(matches!(
            state.next_action(),
            ScheduleAction::Wait(WaitFor::ReportOrHandle)
        ));

        state.on_report(lib_b_task, TaskReport::Reported(Ok(())));
        let app_ticket = expect_dispatch(&mut state);
        assert_eq!(app_ticket.task_id(), &app);
        let app_task = app_ticket.task();
        state.on_dispatched(app_ticket, DispatchOutcome::Running);

        state.on_report(app_task, TaskReport::Reported(Ok(())));
        assert!(matches!(
            state.next_action(),
            ScheduleAction::Wait(WaitFor::HandlesOnly)
        ));

        for t in [base_task, lib_a_task, lib_b_task, app_task] {
            state.on_handle_finished(t);
        }
        assert!(matches!(state.next_action(), ScheduleAction::Complete));
    }

    #[test]
    fn capacity_bounds_active_slots_and_releases_on_report_before_handle_drain() {
        let a = task("a", "build");
        let b = task("b", "build");
        let c = task("c", "build");
        let graph = make_graph(&[a.clone(), b.clone(), c.clone()], &[], &[0, 1, 2]);
        let mut state = ScheduleState::new(&graph, nz(2)).unwrap();

        let ta = expect_dispatch(&mut state);
        let tb = expect_dispatch(&mut state);
        let a_task = ta.task();
        let b_task = tb.task();
        state.on_dispatched(ta, DispatchOutcome::Running);
        state.on_dispatched(tb, DispatchOutcome::Running);

        assert_eq!(state.active_slots(), 2);
        assert_eq!(state.pending_handles(), 2);
        assert!(matches!(
            state.next_action(),
            ScheduleAction::Wait(WaitFor::ReportOrHandle)
        ));

        state.on_report(a_task, TaskReport::Reported(Ok(())));
        assert_eq!(state.active_slots(), 1);
        assert_eq!(state.pending_handles(), 2);
        assert_eq!(state.phase_of(&a), Some(TaskPhase::DrainingHandle));

        let tc = expect_dispatch(&mut state);
        assert_eq!(tc.task_id(), &c);
        let c_task = tc.task();
        state.on_dispatched(tc, DispatchOutcome::Running);
        assert_eq!(state.active_slots(), 2);
        assert_eq!(state.pending_handles(), 3);

        state.on_report(b_task, TaskReport::Reported(Ok(())));
        state.on_report(c_task, TaskReport::Reported(Ok(())));
        assert!(matches!(
            state.next_action(),
            ScheduleAction::Wait(WaitFor::HandlesOnly)
        ));

        state.on_handle_finished(a_task);
        state.on_handle_finished(b_task);
        state.on_handle_finished(c_task);
        assert!(matches!(state.next_action(), ScheduleAction::Complete));
    }

    #[test]
    fn failure_policy_maps_all_task_reports() {
        assert_eq!(
            FailurePolicyDecision::from(TaskReport::Reported(Ok(()))),
            FailurePolicyDecision::Continue
        );
        assert_eq!(
            FailurePolicyDecision::from(TaskReport::Unreported),
            FailurePolicyDecision::Continue
        );
        assert_eq!(
            FailurePolicyDecision::from(TaskReport::Reported(Err(StopExecution::DependentTasks))),
            FailurePolicyDecision::SkipDependents
        );
        assert_eq!(
            FailurePolicyDecision::from(TaskReport::Reported(Err(StopExecution::AllTasks))),
            FailurePolicyDecision::StopAll
        );
    }

    #[test]
    fn dependent_stop_skips_transitive_dependents_while_independent_tasks_run() {
        let base = task("base", "build");
        let lib = task("lib", "build");
        let app = task("app", "build");
        let side = task("side", "build");
        // app -> lib -> base; app -> side; base and side are independent roots.
        let graph = make_graph(
            &[base.clone(), lib.clone(), app.clone(), side.clone()],
            &[(1, 0), (2, 1), (2, 3)],
            &[0, 3],
        );
        let mut state = ScheduleState::new(&graph, nz(1)).unwrap();

        let base_ticket = expect_dispatch(&mut state);
        assert_eq!(base_ticket.task_id(), &base);
        let base_task = base_ticket.task();
        state.on_dispatched(base_ticket, DispatchOutcome::Running);

        state.on_report(
            base_task,
            TaskReport::Reported(Err(StopExecution::DependentTasks)),
        );
        assert!(!state.is_stopping());
        assert_eq!(state.phase_of(&lib), Some(TaskPhase::Skipped));
        assert_eq!(state.phase_of(&app), Some(TaskPhase::Skipped));

        let side_ticket = expect_dispatch(&mut state);
        assert_eq!(side_ticket.task_id(), &side);
        let side_task = side_ticket.task();
        state.on_dispatched(side_ticket, DispatchOutcome::Running);

        state.on_report(side_task, TaskReport::Reported(Ok(())));
        assert_eq!(state.phase_of(&app), Some(TaskPhase::Skipped));
        assert!(matches!(
            state.next_action(),
            ScheduleAction::Wait(WaitFor::HandlesOnly)
        ));

        state.on_handle_finished(base_task);
        state.on_handle_finished(side_task);
        assert!(matches!(state.next_action(), ScheduleAction::Complete));
    }

    #[test]
    fn stop_all_prevents_queued_independent_tasks_from_starting_and_drains_in_flight() {
        let first = task("first", "build");
        let second = task("second", "build");
        let queued = task("queued", "build");
        let dependent = task("dep", "build");
        let graph = make_graph(
            &[
                first.clone(),
                second.clone(),
                queued.clone(),
                dependent.clone(),
            ],
            &[(3, 0)],
            &[0, 1, 2],
        );
        let mut state = ScheduleState::new(&graph, nz(2)).unwrap();

        let t1 = expect_dispatch(&mut state);
        let t2 = expect_dispatch(&mut state);
        let first_task = t1.task();
        let second_task = t2.task();
        state.on_dispatched(t1, DispatchOutcome::Running);
        state.on_dispatched(t2, DispatchOutcome::Running);

        state.on_report(
            first_task,
            TaskReport::Reported(Err(StopExecution::AllTasks)),
        );
        assert!(state.is_stopping());
        assert_eq!(state.phase_of(&queued), Some(TaskPhase::Skipped));
        assert_eq!(state.phase_of(&dependent), Some(TaskPhase::Skipped));
        assert!(matches!(
            state.next_action(),
            ScheduleAction::Wait(WaitFor::ReportOrHandle)
        ));

        state.on_report(second_task, TaskReport::Reported(Ok(())));
        assert!(matches!(
            state.next_action(),
            ScheduleAction::Wait(WaitFor::HandlesOnly)
        ));

        state.on_handle_finished(first_task);
        state.on_handle_finished(second_task);
        assert!(matches!(state.next_action(), ScheduleAction::Complete));
    }

    #[test]
    fn dispatch_failure_stops_remaining_work_and_drains_spawned_handles() {
        let a = task("a", "build");
        let b = task("b", "build");
        let c = task("c", "build");
        let graph = make_graph(&[a.clone(), b.clone(), c.clone()], &[(2, 0)], &[0, 1]);
        let mut state = ScheduleState::new(&graph, nz(2)).unwrap();

        let ta = expect_dispatch(&mut state);
        let tb = expect_dispatch(&mut state);
        let a_task = ta.task();
        state.on_dispatched(ta, DispatchOutcome::Running);
        state.on_dispatched(tb, DispatchOutcome::Failed);

        assert!(state.is_stopping());
        assert_eq!(state.active_slots(), 1);
        assert_eq!(state.pending_handles(), 1);
        assert_eq!(state.phase_of(&b), Some(TaskPhase::Completed));
        assert_eq!(state.phase_of(&c), Some(TaskPhase::Skipped));
        assert!(matches!(
            state.next_action(),
            ScheduleAction::Wait(WaitFor::ReportOrHandle)
        ));

        state.on_report(a_task, TaskReport::Reported(Ok(())));
        assert!(matches!(
            state.next_action(),
            ScheduleAction::Wait(WaitFor::HandlesOnly)
        ));

        state.on_handle_finished(a_task);
        assert!(matches!(state.next_action(), ScheduleAction::Complete));
    }

    #[test]
    fn dry_run_and_completed_dispatches_release_slots_immediately() {
        let base = task("base", "build");
        let lib = task("lib", "build");
        let app = task("app", "build");
        let graph = make_graph(
            &[base.clone(), lib.clone(), app.clone()],
            &[(1, 0), (2, 1)],
            &[0],
        );
        let mut state = ScheduleState::new(&graph, nz(1)).unwrap();

        let t_base = expect_dispatch(&mut state);
        let base_task = t_base.task();
        state.on_dispatched(t_base, DispatchOutcome::DryRun);
        assert_eq!(state.active_slots(), 0);
        assert_eq!(state.pending_handles(), 1);

        let t_lib = expect_dispatch(&mut state);
        assert_eq!(t_lib.task_id(), &lib);
        state.on_dispatched(t_lib, DispatchOutcome::Completed);
        assert_eq!(state.active_slots(), 0);
        assert_eq!(state.pending_handles(), 1);

        let t_app = expect_dispatch(&mut state);
        assert_eq!(t_app.task_id(), &app);
        let app_task = t_app.task();
        state.on_dispatched(t_app, DispatchOutcome::DryRun);
        assert_eq!(state.active_slots(), 0);
        assert_eq!(state.pending_handles(), 2);

        assert!(matches!(
            state.next_action(),
            ScheduleAction::Wait(WaitFor::HandlesOnly)
        ));

        state.on_handle_finished(base_task);
        assert!(matches!(
            state.next_action(),
            ScheduleAction::Wait(WaitFor::HandlesOnly)
        ));
        state.on_handle_finished(app_task);
        assert!(matches!(state.next_action(), ScheduleAction::Complete));
    }

    #[test]
    fn handle_finishing_before_report_waits_for_report_before_completing() {
        let base = task("base", "build");
        let app = task("app", "build");
        let graph = make_graph(&[base.clone(), app.clone()], &[(1, 0)], &[0]);
        let mut state = ScheduleState::new(&graph, nz(1)).unwrap();

        let t_base = expect_dispatch(&mut state);
        let base_task = t_base.task();
        state.on_dispatched(t_base, DispatchOutcome::Running);

        state.on_handle_finished(base_task);
        assert_eq!(state.phase_of(&base), Some(TaskPhase::AwaitingReport));
        assert_eq!(state.active_slots(), 1);
        assert_eq!(state.pending_handles(), 0);
        assert!(matches!(
            state.next_action(),
            ScheduleAction::Wait(WaitFor::ReportOnly)
        ));

        state.on_report(base_task, TaskReport::Unreported);
        assert_eq!(state.phase_of(&base), Some(TaskPhase::Completed));
        assert_eq!(state.active_slots(), 0);

        let t_app = expect_dispatch(&mut state);
        assert_eq!(t_app.task_id(), &app);
        state.on_dispatched(t_app, DispatchOutcome::Completed);
        assert!(matches!(state.next_action(), ScheduleAction::Complete));
    }

    #[test]
    fn explicit_cancel_skips_queued_and_waiting_tasks_and_drains_in_flight() {
        let a = task("a", "build");
        let b = task("b", "build");
        let c = task("c", "build");
        let graph = make_graph(&[a.clone(), b.clone(), c.clone()], &[(2, 0)], &[0, 1]);
        let mut state = ScheduleState::new(&graph, nz(1)).unwrap();

        let ta = expect_dispatch(&mut state);
        let a_task = ta.task();
        state.on_dispatched(ta, DispatchOutcome::Running);

        state.cancel();
        assert!(state.is_stopping());
        assert_eq!(state.phase_of(&b), Some(TaskPhase::Skipped));
        assert_eq!(state.phase_of(&c), Some(TaskPhase::Skipped));
        assert!(matches!(
            state.next_action(),
            ScheduleAction::Wait(WaitFor::ReportOrHandle)
        ));

        state.on_report(a_task, TaskReport::Reported(Ok(())));
        state.on_handle_finished(a_task);
        assert!(matches!(state.next_action(), ScheduleAction::Complete));
    }

    #[test]
    fn diamond_dependent_stop_skips_join_regardless_of_branch_completion_order() {
        let base = task("base", "build");
        let lib_a = task("lib-a", "build");
        let lib_b = task("lib-b", "build");
        let app = task("app", "build");
        let graph = make_graph(
            &[base.clone(), lib_a.clone(), lib_b.clone(), app.clone()],
            &[(1, 0), (2, 0), (3, 1), (3, 2)],
            &[0],
        );

        let mut state = ScheduleState::new(&graph, nz(2)).unwrap();
        let t_base = expect_dispatch(&mut state);
        state.on_dispatched(t_base, DispatchOutcome::Completed);

        let t_a = expect_dispatch(&mut state);
        let t_b = expect_dispatch(&mut state);
        let a_task = t_a.task();
        let b_task = t_b.task();
        state.on_dispatched(t_a, DispatchOutcome::Running);
        state.on_dispatched(t_b, DispatchOutcome::Running);

        state.on_report(a_task, TaskReport::Reported(Ok(())));
        assert_eq!(
            state.phase_of(&app),
            Some(TaskPhase::Waiting {
                remaining_deps: nz(1),
            })
        );
        state.on_report(
            b_task,
            TaskReport::Reported(Err(StopExecution::DependentTasks)),
        );
        assert_eq!(state.phase_of(&app), Some(TaskPhase::Skipped));
        state.on_handle_finished(a_task);
        state.on_handle_finished(b_task);
        assert!(matches!(state.next_action(), ScheduleAction::Complete));

        let mut state = ScheduleState::new(&graph, nz(2)).unwrap();
        let t_base = expect_dispatch(&mut state);
        state.on_dispatched(t_base, DispatchOutcome::Completed);

        let t_a = expect_dispatch(&mut state);
        let t_b = expect_dispatch(&mut state);
        let a_task = t_a.task();
        let b_task = t_b.task();
        state.on_dispatched(t_a, DispatchOutcome::Running);
        state.on_dispatched(t_b, DispatchOutcome::Running);

        state.on_report(
            a_task,
            TaskReport::Reported(Err(StopExecution::DependentTasks)),
        );
        assert_eq!(state.phase_of(&app), Some(TaskPhase::Skipped));
        state.on_report(b_task, TaskReport::Reported(Ok(())));
        assert_eq!(state.phase_of(&app), Some(TaskPhase::Skipped));
        state.on_handle_finished(a_task);
        state.on_handle_finished(b_task);
        assert!(matches!(state.next_action(), ScheduleAction::Complete));
    }

    #[test]
    fn stop_all_drains_previously_reported_handles_and_cancel_is_idempotent() {
        let a = task("a", "build");
        let b = task("b", "build");
        let c = task("c", "build");
        let graph = make_graph(&[a.clone(), b.clone(), c.clone()], &[(1, 0)], &[0, 2]);
        let mut state = ScheduleState::new(&graph, nz(1)).unwrap();

        let ta = expect_dispatch(&mut state);
        let a_task = ta.task();
        state.on_dispatched(ta, DispatchOutcome::Running);
        state.on_report(a_task, TaskReport::Reported(Ok(())));
        assert_eq!(state.phase_of(&a), Some(TaskPhase::DrainingHandle));

        let tc = expect_dispatch(&mut state);
        assert_eq!(tc.task_id(), &c);
        let c_task = tc.task();
        state.on_dispatched(tc, DispatchOutcome::Running);

        state.on_report(c_task, TaskReport::Reported(Err(StopExecution::AllTasks)));
        state.cancel();
        state.cancel();
        assert!(state.is_stopping());
        assert_eq!(state.phase_of(&b), Some(TaskPhase::Skipped));
        assert_eq!(state.active_slots(), 0);
        assert_eq!(state.pending_handles(), 2);
        assert!(matches!(
            state.next_action(),
            ScheduleAction::Wait(WaitFor::HandlesOnly)
        ));

        state.on_handle_finished(a_task);
        assert!(matches!(
            state.next_action(),
            ScheduleAction::Wait(WaitFor::HandlesOnly)
        ));
        state.on_handle_finished(c_task);
        assert!(matches!(state.next_action(), ScheduleAction::Complete));
    }
}
