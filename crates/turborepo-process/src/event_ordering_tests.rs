use std::{
    collections::BTreeSet,
    io,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use futures::poll;
use proptest::prelude::*;
use tokio::{
    sync::watch,
    task::JoinHandle,
    time::{Instant, advance},
};
use turborepo_task_id::TaskId;

use crate::{
    Child, ChildExit, CloseMode, ProcessManager, PtySize,
    child::{
        LifecycleHandle, PROCESS_TREE_DRAIN_POLL_INTERVAL, PtyResizer, ShutdownStyle, WaitOutcome,
    },
};

// Off-grid relative to `PROCESS_TREE_DRAIN_POLL_INTERVAL` (10ms) so deadlines
// never tie with a scope-drain poll tick inside `tokio::select!`.
const SHORT_TIMEOUT: Duration = Duration::from_millis(55);
const LONG_TIMEOUT: Duration = Duration::from_millis(125);
const TASK_NAMES: [&str; 3] = ["alpha", "beta", "gamma"];

fn task_id(idx: usize) -> TaskId<'static> {
    TaskId::new("pkg", TASK_NAMES[idx % TASK_NAMES.len()]).into_owned()
}

#[derive(Debug, Default, Clone)]
struct FakeChildRecord {
    interrupt_scope_calls: usize,
    interrupt_survivors_calls: usize,
    kill_scope_calls: usize,
    kill_child_calls: usize,
    resizes: Vec<PtySize>,
    controller_dropped: bool,
    scope_drained: bool,
}

struct FakeChildHandle {
    pid: u32,
    record: Arc<Mutex<FakeChildRecord>>,
    wait_rx: watch::Receiver<Option<WaitOutcome>>,
    kill_rx: watch::Receiver<Option<bool>>,
}

impl LifecycleHandle for FakeChildHandle {
    fn pid(&self) -> Option<u32> {
        Some(self.pid)
    }

    fn interrupt_process_scope(&mut self) {
        self.record.lock().unwrap().interrupt_scope_calls += 1;
    }

    fn interrupt_scope_survivors(&mut self) {
        self.record.lock().unwrap().interrupt_survivors_calls += 1;
    }

    fn is_scope_drained(&self) -> bool {
        self.record.lock().unwrap().scope_drained
    }

    fn kill_process_scope(&self) {
        self.record.lock().unwrap().kill_scope_calls += 1;
    }

    async fn wait(&mut self) -> io::Result<Option<i32>> {
        loop {
            if let Some(outcome) = *self.wait_rx.borrow_and_update() {
                return match outcome {
                    WaitOutcome::Exited(code) => Ok(code),
                    WaitOutcome::Failed => Err(io::Error::other("synthetic wait failure")),
                };
            }
            if self.wait_rx.changed().await.is_err() {
                return std::future::pending().await;
            }
        }
    }

    async fn kill(&mut self) -> io::Result<()> {
        self.record.lock().unwrap().kill_child_calls += 1;
        loop {
            if let Some(ok) = *self.kill_rx.borrow_and_update() {
                return if ok {
                    Ok(())
                } else {
                    Err(io::Error::other("synthetic kill failure"))
                };
            }
            if self.kill_rx.changed().await.is_err() {
                return std::future::pending().await;
            }
        }
    }
}

struct FakePtyResizer {
    record: Arc<Mutex<FakeChildRecord>>,
}

impl PtyResizer for FakePtyResizer {
    fn resize(&self, size: PtySize) -> Result<(), String> {
        self.record.lock().unwrap().resizes.push(size);
        Ok(())
    }
}

impl Drop for FakePtyResizer {
    fn drop(&mut self) {
        self.record.lock().unwrap().controller_dropped = true;
    }
}

struct FakeChildControl {
    record: Arc<Mutex<FakeChildRecord>>,
    wait_tx: watch::Sender<Option<WaitOutcome>>,
    kill_tx: watch::Sender<Option<bool>>,
    exit_transitions: Arc<Mutex<Vec<Option<ChildExit>>>>,
    observer: JoinHandle<()>,
}

impl FakeChildControl {
    fn spawn(
        pid: u32,
        shutdown_style: ShutdownStyle,
        with_pty: bool,
        initial_scope_drained: bool,
    ) -> (Child, Self) {
        let record = Arc::new(Mutex::new(FakeChildRecord {
            scope_drained: initial_scope_drained,
            ..FakeChildRecord::default()
        }));
        let (wait_tx, wait_rx) = watch::channel(None);
        let (kill_tx, kill_rx) = watch::channel(None);
        let handle = FakeChildHandle {
            pid,
            record: record.clone(),
            wait_rx,
            kill_rx,
        };
        let controller = with_pty.then(|| FakePtyResizer {
            record: record.clone(),
        });
        let child =
            Child::from_test_handle(format!("fake-{pid}"), shutdown_style, handle, controller);

        let mut exit_rx = child.exit_receiver();
        let exit_transitions = Arc::new(Mutex::new(Vec::new()));
        let transitions_clone = exit_transitions.clone();
        let observer = tokio::spawn(async move {
            while exit_rx.changed().await.is_ok() {
                transitions_clone
                    .lock()
                    .unwrap()
                    .push(*exit_rx.borrow_and_update());
            }
        });

        (
            child,
            Self {
                record,
                wait_tx,
                kill_tx,
                exit_transitions,
                observer,
            },
        )
    }

    fn complete_wait(&self, outcome: WaitOutcome) {
        self.wait_tx.send_replace(Some(outcome));
    }

    fn set_scope_drained(&self, drained: bool) {
        self.record.lock().unwrap().scope_drained = drained;
    }

    fn complete_kill(&self, ok: bool) {
        self.kill_tx.send_replace(Some(ok));
    }

    fn snapshot(&self) -> FakeChildRecord {
        self.record.lock().unwrap().clone()
    }

    fn exit_transitions(&self) -> Vec<Option<ChildExit>> {
        self.exit_transitions.lock().unwrap().clone()
    }
}

async fn drain_tasks() {
    for _ in 0..16 {
        tokio::task::yield_now().await;
    }
}

const HALF_POLL_STEP: Duration = Duration::from_millis(5);

async fn advance_paused_time(total: Duration) {
    let mut remaining = total;
    while remaining >= HALF_POLL_STEP {
        advance(HALF_POLL_STEP).await;
        drain_tasks().await;
        remaining -= HALF_POLL_STEP;
    }
    if !remaining.is_zero() {
        advance(remaining).await;
        drain_tasks().await;
    }
}

fn paused_runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .expect("paused current_thread tokio runtime")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OraclePhase {
    Alive,
    StoppingChild { deadline: Option<Instant> },
    DrainingScope { deadline: Option<Instant> },
    ForceKillingChild,
    Done(ChildExit),
}

#[derive(Debug)]
struct ChildOracle {
    task_idx: usize,
    tracked_by_manager: bool,
    marked_closing: bool,
    with_pty: bool,
    default_shutdown: ShutdownStyle,
    phase: OraclePhase,
    command_rx_open: bool,
    scope_drained: bool,
    pending_wait: Option<WaitOutcome>,
    pending_kill: Option<bool>,
    expected_resizes: Vec<PtySize>,
    interrupt_scope_calls: usize,
    interrupt_survivors_calls: usize,
    kill_scope_calls: usize,
    kill_child_calls: usize,
}

impl ChildOracle {
    fn new(
        task_idx: usize,
        with_pty: bool,
        default_shutdown: ShutdownStyle,
        initial_scope_drained: bool,
    ) -> Self {
        Self {
            task_idx,
            tracked_by_manager: true,
            marked_closing: false,
            with_pty,
            default_shutdown,
            phase: OraclePhase::Alive,
            command_rx_open: true,
            scope_drained: initial_scope_drained,
            pending_wait: None,
            pending_kill: None,
            expected_resizes: Vec::new(),
            interrupt_scope_calls: 0,
            interrupt_survivors_calls: 0,
            kill_scope_calls: 0,
            kill_child_calls: 0,
        }
    }

    fn is_done(&self) -> bool {
        matches!(self.phase, OraclePhase::Done(_))
    }

    fn terminal_exit(&self) -> Option<ChildExit> {
        match self.phase {
            OraclePhase::Done(exit) => Some(exit),
            _ => None,
        }
    }

    fn start_force_kill_child(&mut self) {
        self.phase = OraclePhase::ForceKillingChild;
        self.kill_child_calls += 1;
        if let Some(ok) = self.pending_kill {
            self.finish_child_kill(ok);
        }
    }

    fn finish_child_kill(&mut self, ok: bool) {
        if self.phase == OraclePhase::ForceKillingChild {
            let exit = if ok {
                ChildExit::Killed
            } else {
                ChildExit::Failed
            };
            self.phase = OraclePhase::Done(exit);
        }
    }

    fn enter_scope_drain(&mut self, deadline: Option<Instant>) {
        self.interrupt_survivors_calls += 1;
        if self.scope_drained {
            self.phase = OraclePhase::Done(ChildExit::Interrupted);
        } else {
            self.phase = OraclePhase::DrainingScope { deadline };
        }
    }

    fn poll_scope_drain(&mut self) {
        if self.command_rx_open
            && matches!(self.phase, OraclePhase::DrainingScope { .. })
            && self.scope_drained
        {
            self.phase = OraclePhase::Done(ChildExit::Interrupted);
        }
    }

    fn apply_shutdown(&mut self, style: ShutdownStyle, now: Instant) {
        if self.phase != OraclePhase::Alive {
            self.poll_scope_drain();
            return;
        }
        match style {
            ShutdownStyle::Graceful(timeout) => {
                self.interrupt_scope_calls += 1;
                let deadline = timeout.map(|d| now + d);
                if let Some(outcome) = self.pending_wait {
                    match outcome {
                        WaitOutcome::Exited(_) => self.enter_scope_drain(deadline),
                        WaitOutcome::Failed => self.phase = OraclePhase::Done(ChildExit::Failed),
                    }
                } else {
                    self.phase = OraclePhase::StoppingChild { deadline };
                }
            }
            ShutdownStyle::Kill => self.start_force_kill_child(),
        }
    }

    fn apply_channel_closed(&mut self, now: Instant) {
        if !self.command_rx_open {
            return;
        }
        if self.phase == OraclePhase::Alive {
            self.apply_shutdown(self.default_shutdown, now);
        } else {
            self.poll_scope_drain();
        }
        self.command_rx_open = false;
    }

    fn apply_kill(&mut self) {
        match self.phase {
            OraclePhase::Alive | OraclePhase::StoppingChild { .. } => {
                self.start_force_kill_child();
            }
            OraclePhase::DrainingScope { .. } => {
                self.kill_scope_calls += 1;
                self.phase = OraclePhase::Done(ChildExit::Killed);
            }
            OraclePhase::ForceKillingChild | OraclePhase::Done(_) => {}
        }
    }

    fn apply_resize(&mut self, size: PtySize) {
        if self.phase == OraclePhase::Alive {
            if self.with_pty {
                self.expected_resizes.push(size);
            }
        } else {
            self.poll_scope_drain();
        }
    }

    fn apply_wait_complete(&mut self, outcome: WaitOutcome) {
        self.pending_wait = Some(outcome);
        match self.phase {
            OraclePhase::Alive => {
                let exit = match outcome {
                    WaitOutcome::Exited(Some(code)) => ChildExit::Finished(Some(code)),
                    WaitOutcome::Exited(None) => ChildExit::KilledExternal,
                    WaitOutcome::Failed => ChildExit::Failed,
                };
                self.phase = OraclePhase::Done(exit);
            }
            OraclePhase::StoppingChild { deadline } => match outcome {
                WaitOutcome::Exited(_) => self.enter_scope_drain(deadline),
                WaitOutcome::Failed => self.phase = OraclePhase::Done(ChildExit::Failed),
            },
            OraclePhase::DrainingScope { .. }
            | OraclePhase::ForceKillingChild
            | OraclePhase::Done(_) => {}
        }
    }

    fn apply_scope_drained(&mut self, drained: bool) {
        self.scope_drained = drained;
    }

    fn apply_kill_complete(&mut self, ok: bool) {
        self.pending_kill = Some(ok);
        self.finish_child_kill(ok);
    }

    fn apply_time_tick(&mut self, now: Instant) {
        match self.phase {
            OraclePhase::StoppingChild {
                deadline: Some(deadline),
            } if now >= deadline => {
                self.start_force_kill_child();
            }
            OraclePhase::DrainingScope { deadline } => {
                if let Some(deadline) = deadline
                    && now >= deadline
                {
                    self.kill_scope_calls += 1;
                    self.phase = OraclePhase::Done(ChildExit::Killed);
                } else if self.scope_drained {
                    self.phase = OraclePhase::Done(ChildExit::Interrupted);
                }
            }
            _ => {}
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum ManagerHistoryOp {
    Spawn {
        task_idx: usize,
        fail: bool,
        timeout_ms: u64,
        scope_initially_drained: bool,
    },
    StopTasks {
        task_mask: u8,
    },
    Close(CloseMode),
    ChildStop {
        slot: usize,
    },
    ChildShutdown {
        slot: usize,
        style: ShutdownStyle,
    },
    ChildKill {
        slot: usize,
    },
    CompleteWait {
        slot: usize,
        outcome: WaitOutcome,
    },
    DrainScope {
        slot: usize,
    },
    CompleteKill {
        slot: usize,
        ok: bool,
    },
    SetPtySize {
        rows: u16,
        cols: u16,
    },
    AdvanceTimeTicks {
        ticks_10ms: u8,
    },
    ProbePostExit {
        slot: usize,
    },
}

fn shutdown_style_strategy() -> impl Strategy<Value = ShutdownStyle> {
    prop_oneof![
        Just(ShutdownStyle::Graceful(None)),
        Just(ShutdownStyle::Graceful(Some(SHORT_TIMEOUT))),
        Just(ShutdownStyle::Graceful(Some(LONG_TIMEOUT))),
        Just(ShutdownStyle::Kill),
    ]
}

fn close_mode_strategy() -> impl Strategy<Value = CloseMode> {
    prop_oneof![
        Just(CloseMode::Stop),
        Just(CloseMode::Shutdown(None)),
        Just(CloseMode::Shutdown(Some(SHORT_TIMEOUT))),
        Just(CloseMode::Kill),
        Just(CloseMode::Wait),
    ]
}

fn wait_outcome_strategy() -> impl Strategy<Value = WaitOutcome> {
    prop_oneof![
        Just(WaitOutcome::Exited(Some(0))),
        Just(WaitOutcome::Exited(Some(1))),
        Just(WaitOutcome::Exited(None)),
        Just(WaitOutcome::Failed),
    ]
}

fn manager_history_op_strategy() -> impl Strategy<Value = ManagerHistoryOp> {
    prop_oneof![
        4 => (
            0usize..TASK_NAMES.len(),
            prop_oneof![4 => Just(false), 1 => Just(true)],
            prop_oneof![Just(55u64), Just(125u64)],
            any::<bool>(),
        )
            .prop_map(|(task_idx, fail, timeout_ms, scope_initially_drained)| {
                ManagerHistoryOp::Spawn {
                    task_idx,
                    fail,
                    timeout_ms,
                    scope_initially_drained,
                }
            }),
        2 => (1u8..=7u8).prop_map(|task_mask| ManagerHistoryOp::StopTasks { task_mask }),
        2 => close_mode_strategy().prop_map(ManagerHistoryOp::Close),
        2 => (0usize..6).prop_map(|slot| ManagerHistoryOp::ChildStop { slot }),
        2 => (0usize..6, shutdown_style_strategy())
            .prop_map(|(slot, style)| ManagerHistoryOp::ChildShutdown { slot, style }),
        2 => (0usize..6).prop_map(|slot| ManagerHistoryOp::ChildKill { slot }),
        3 => (0usize..6, wait_outcome_strategy())
            .prop_map(|(slot, outcome)| ManagerHistoryOp::CompleteWait { slot, outcome }),
        2 => (0usize..6).prop_map(|slot| ManagerHistoryOp::DrainScope { slot }),
        2 => (0usize..6, any::<bool>())
            .prop_map(|(slot, ok)| ManagerHistoryOp::CompleteKill { slot, ok }),
        2 => (0u16..=4u16, 0u16..=4u16)
            .prop_map(|(rows, cols)| ManagerHistoryOp::SetPtySize { rows, cols }),
        2 => (1u8..=8u8).prop_map(|ticks_10ms| ManagerHistoryOp::AdvanceTimeTicks { ticks_10ms }),
        2 => (0usize..6).prop_map(|slot| ManagerHistoryOp::ProbePostExit { slot }),
    ]
}

struct ManagedChildEntry {
    child: Child,
    control: FakeChildControl,
    oracle: ChildOracle,
    command_tasks: Vec<JoinHandle<Option<ChildExit>>>,
}

fn check_child_invariants(entry: &ManagedChildEntry) -> Result<(), TestCaseError> {
    let snap = entry.control.snapshot();
    let transitions = entry.control.exit_transitions();

    prop_assert_eq!(entry.child.is_closing(), entry.oracle.marked_closing);
    prop_assert_eq!(entry.child.has_exited(), entry.oracle.is_done());
    prop_assert_eq!(
        snap.interrupt_scope_calls,
        entry.oracle.interrupt_scope_calls
    );
    prop_assert_eq!(
        snap.interrupt_survivors_calls,
        entry.oracle.interrupt_survivors_calls
    );
    prop_assert_eq!(snap.kill_scope_calls, entry.oracle.kill_scope_calls);
    prop_assert_eq!(snap.kill_child_calls, entry.oracle.kill_child_calls);
    prop_assert!(snap.interrupt_scope_calls <= 1);
    prop_assert!(snap.interrupt_survivors_calls <= 1);
    prop_assert!(snap.kill_scope_calls + snap.kill_child_calls <= 1);
    prop_assert_eq!(&snap.resizes, &entry.oracle.expected_resizes);

    match entry.oracle.terminal_exit() {
        Some(expected_exit) => {
            prop_assert_eq!(
                transitions,
                vec![Some(expected_exit)],
                "exit_channel must observe once-only completion with exact exit"
            );
            if entry.oracle.with_pty {
                prop_assert!(
                    snap.controller_dropped,
                    "PTY controller must be dropped on terminal exit"
                );
            }
        }
        None => {
            prop_assert!(
                transitions.is_empty(),
                "non-exited child must not have emitted an exit transition: {transitions:?}"
            );
            if entry.oracle.with_pty {
                prop_assert!(!snap.controller_dropped);
            }
        }
    }
    Ok(())
}

fn check_manager_invariants(
    manager: &ProcessManager,
    oracle_closing: bool,
    entries: &[ManagedChildEntry],
) -> Result<(), TestCaseError> {
    prop_assert_eq!(manager.is_closing(), oracle_closing);

    let expected_running: Vec<String> = entries
        .iter()
        .filter(|e| e.oracle.tracked_by_manager && !e.oracle.is_done())
        .map(|e| task_id(e.oracle.task_idx).to_string())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    prop_assert_eq!(manager.running_task_ids(), expected_running);

    for entry in entries {
        check_child_invariants(entry)?;
    }
    Ok(())
}

fn run_manager_history(use_pty: bool, ops: Vec<ManagerHistoryOp>) -> Result<(), TestCaseError> {
    let rt = paused_runtime();
    rt.block_on(async {
        let manager = ProcessManager::new(use_pty, false);
        let mut oracle_closing = false;
        let mut recorded_size: Option<PtySize> = None;
        let spawner_calls = Arc::new(AtomicUsize::new(0));
        let mut next_pid = 1000u32;

        let mut entries: Vec<ManagedChildEntry> = Vec::new();
        let mut close_tasks: Vec<JoinHandle<()>> = Vec::new();
        let mut stop_task_handles: Vec<JoinHandle<()>> = Vec::new();

        let wait_closed_mgr = manager.clone();
        let wait_closed_task = tokio::spawn(async move {
            wait_closed_mgr.wait_closed().await;
        });
        drain_tasks().await;
        prop_assert!(!wait_closed_task.is_finished());

        for op in ops {
            match op {
                ManagerHistoryOp::Spawn {
                    task_idx,
                    fail,
                    timeout_ms,
                    scope_initially_drained,
                } => {
                    // Cap spawned children per history to keep state small and bounded.
                    if !oracle_closing && entries.len() >= 6 {
                        continue;
                    }
                    let calls_before = spawner_calls.load(Ordering::SeqCst);
                    let calls_ref = spawner_calls.clone();
                    let style = ShutdownStyle::Graceful(Some(Duration::from_millis(timeout_ms)));
                    let pid = next_pid;
                    next_pid += 1;

                    let mut captured_control = None;
                    let mut captured_pty_size = None;
                    let result = manager.spawn_with("fake", task_id(task_idx), |pty_size| {
                        calls_ref.fetch_add(1, Ordering::SeqCst);
                        captured_pty_size = Some(pty_size);
                        if fail {
                            return Err(io::Error::other("synthetic spawn failure"));
                        }
                        let (child, control) =
                            FakeChildControl::spawn(pid, style, use_pty, scope_initially_drained);
                        captured_control = Some(control);
                        Ok(child)
                    });

                    if oracle_closing {
                        prop_assert!(
                            result.is_none(),
                            "closing manager must reject new spawns with None"
                        );
                        prop_assert_eq!(
                            spawner_calls.load(Ordering::SeqCst),
                            calls_before,
                            "closing manager must never invoke the spawner"
                        );
                    } else {
                        prop_assert_eq!(spawner_calls.load(Ordering::SeqCst), calls_before + 1);
                        let got_size = captured_pty_size.expect("spawner should have run");
                        if use_pty {
                            if let Some(expected_size) = recorded_size {
                                prop_assert_eq!(got_size, Some(expected_size));
                            } else if let Some(initial) = got_size {
                                recorded_size = Some(initial);
                            }
                        } else {
                            prop_assert_eq!(got_size, None);
                        }

                        match result {
                            Some(Ok(child)) => {
                                prop_assert!(!fail);
                                let control = captured_control.expect("control created on Ok");
                                entries.push(ManagedChildEntry {
                                    child,
                                    control,
                                    oracle: ChildOracle::new(
                                        task_idx,
                                        use_pty,
                                        style,
                                        scope_initially_drained,
                                    ),
                                    command_tasks: Vec::new(),
                                });
                            }
                            Some(Err(_)) => {
                                prop_assert!(fail);
                            }
                            None => prop_assert!(false, "open manager must not reject spawn"),
                        }
                    }
                    drain_tasks().await;
                }
                ManagerHistoryOp::StopTasks { task_mask } => {
                    let selected_indices: Vec<usize> = (0..TASK_NAMES.len())
                        .filter(|i| (task_mask & (1 << i)) != 0)
                        .collect();
                    let ids: Vec<TaskId<'static>> =
                        selected_indices.iter().map(|&i| task_id(i)).collect();

                    let mgr = manager.clone();
                    let handle = tokio::spawn(async move {
                        mgr.stop_tasks(&ids).await;
                    });
                    stop_task_handles.push(handle);
                    drain_tasks().await;

                    if !oracle_closing {
                        let now = Instant::now();
                        for entry in &mut entries {
                            if entry.oracle.tracked_by_manager
                                && selected_indices.contains(&entry.oracle.task_idx)
                            {
                                entry.oracle.tracked_by_manager = false;
                                entry
                                    .oracle
                                    .apply_shutdown(entry.oracle.default_shutdown, now);
                            }
                        }
                    }
                }
                ManagerHistoryOp::Close(mode) => {
                    let mgr = manager.clone();
                    let handle = tokio::spawn(async move {
                        match mode {
                            CloseMode::Stop => mgr.stop().await,
                            CloseMode::Shutdown(timeout) => mgr.shutdown(timeout).await,
                            CloseMode::Kill => mgr.kill_all().await,
                            CloseMode::Wait => mgr.wait().await,
                        }
                    });
                    close_tasks.push(handle);
                    drain_tasks().await;

                    oracle_closing = true;
                    let now = Instant::now();
                    for entry in &mut entries {
                        if entry.oracle.tracked_by_manager {
                            entry.oracle.marked_closing = true;
                            match mode {
                                CloseMode::Stop => {
                                    entry
                                        .oracle
                                        .apply_shutdown(entry.oracle.default_shutdown, now);
                                }
                                CloseMode::Shutdown(timeout) => {
                                    entry
                                        .oracle
                                        .apply_shutdown(ShutdownStyle::Graceful(timeout), now);
                                }
                                CloseMode::Kill => entry.oracle.apply_kill(),
                                CloseMode::Wait => {}
                            }
                        }
                    }

                    prop_assert!(
                        wait_closed_task.is_finished(),
                        "wait_closed must wake immediately once close starts"
                    );
                    let mut late_wait_closed = std::pin::pin!(manager.wait_closed());
                    prop_assert!(poll!(late_wait_closed.as_mut()).is_ready());
                }
                ManagerHistoryOp::ChildStop { slot } => {
                    if entries.is_empty() {
                        continue;
                    }
                    let idx = slot % entries.len();
                    let mut child = entries[idx].child.clone();
                    let handle = tokio::spawn(async move { child.stop().await });
                    entries[idx].command_tasks.push(handle);
                    drain_tasks().await;
                    let default_shutdown = entries[idx].oracle.default_shutdown;
                    entries[idx]
                        .oracle
                        .apply_shutdown(default_shutdown, Instant::now());
                }
                ManagerHistoryOp::ChildShutdown { slot, style } => {
                    if entries.is_empty() {
                        continue;
                    }
                    let idx = slot % entries.len();
                    let mut child = entries[idx].child.clone();
                    let handle = tokio::spawn(async move { child.shutdown(style).await });
                    entries[idx].command_tasks.push(handle);
                    drain_tasks().await;
                    entries[idx].oracle.apply_shutdown(style, Instant::now());
                }
                ManagerHistoryOp::ChildKill { slot } => {
                    if entries.is_empty() {
                        continue;
                    }
                    let idx = slot % entries.len();
                    let mut child = entries[idx].child.clone();
                    let handle = tokio::spawn(async move { child.kill().await });
                    entries[idx].command_tasks.push(handle);
                    drain_tasks().await;
                    entries[idx].oracle.apply_kill();
                }
                ManagerHistoryOp::CompleteWait { slot, outcome } => {
                    if entries.is_empty() {
                        continue;
                    }
                    let idx = slot % entries.len();
                    entries[idx].control.complete_wait(outcome);
                    drain_tasks().await;
                    entries[idx].oracle.apply_wait_complete(outcome);
                }
                ManagerHistoryOp::DrainScope { slot } => {
                    if entries.is_empty() {
                        continue;
                    }
                    let idx = slot % entries.len();
                    entries[idx].control.set_scope_drained(true);
                    entries[idx].oracle.apply_scope_drained(true);
                    drain_tasks().await;
                }
                ManagerHistoryOp::CompleteKill { slot, ok } => {
                    if entries.is_empty() {
                        continue;
                    }
                    let idx = slot % entries.len();
                    entries[idx].control.complete_kill(ok);
                    drain_tasks().await;
                    entries[idx].oracle.apply_kill_complete(ok);
                }
                ManagerHistoryOp::SetPtySize { rows, cols } => {
                    let next_size = PtySize::new(rows, cols);
                    let changed = recorded_size != Some(next_size);
                    manager.set_pty_size(rows, cols);
                    drain_tasks().await;

                    if changed {
                        recorded_size = Some(next_size);
                        if use_pty && !oracle_closing {
                            for entry in &mut entries {
                                if entry.oracle.tracked_by_manager && !entry.oracle.is_done() {
                                    entry.oracle.apply_resize(next_size);
                                }
                            }
                        }
                    }
                }
                ManagerHistoryOp::AdvanceTimeTicks { ticks_10ms } => {
                    for _ in 0..ticks_10ms {
                        advance_paused_time(PROCESS_TREE_DRAIN_POLL_INTERVAL).await;
                        let now = Instant::now();
                        for entry in &mut entries {
                            entry.oracle.apply_time_tick(now);
                        }
                    }
                }
                ManagerHistoryOp::ProbePostExit { slot } => {
                    if entries.is_empty() {
                        continue;
                    }
                    let idx = slot % entries.len();
                    if let Some(expected_exit) = entries[idx].oracle.terminal_exit() {
                        let mut probe = entries[idx].child.clone();
                        prop_assert_eq!(probe.wait().await, Some(expected_exit));
                        prop_assert_eq!(probe.stop().await, Some(expected_exit));
                        prop_assert_eq!(probe.kill().await, Some(expected_exit));
                        prop_assert_eq!(
                            probe.shutdown(ShutdownStyle::Graceful(None)).await,
                            Some(expected_exit)
                        );
                    }
                }
            }

            // Whenever all currently tracked children are done, any in-flight close()
            // calls finish and clear `lock.children`.
            if !close_tasks.is_empty()
                && entries
                    .iter()
                    .all(|e| !e.oracle.tracked_by_manager || e.oracle.is_done())
            {
                drain_tasks().await;
                for handle in close_tasks.drain(..) {
                    prop_assert!(
                        handle.is_finished(),
                        "close() must finish once all tracked children have exited"
                    );
                    handle.await.expect("close task panicked");
                }
                for entry in &mut entries {
                    entry.oracle.tracked_by_manager = false;
                }
            }

            check_manager_invariants(&manager, oracle_closing, &entries)?;
        }

        // Settle all remaining children so every task completes and once-only
        // completion + late-event immunity are checked across the whole history.
        for entry in &mut entries {
            entry.control.set_scope_drained(true);
            entry.oracle.apply_scope_drained(true);
            entry.control.complete_kill(true);
            entry.oracle.apply_kill_complete(true);
            entry.control.complete_wait(WaitOutcome::Exited(Some(0)));
            entry
                .oracle
                .apply_wait_complete(WaitOutcome::Exited(Some(0)));
        }
        drain_tasks().await;
        advance_paused_time(PROCESS_TREE_DRAIN_POLL_INTERVAL).await;
        let now = Instant::now();
        for entry in &mut entries {
            entry.oracle.apply_time_tick(now);
        }
        drain_tasks().await;

        for handle in close_tasks {
            prop_assert!(handle.is_finished(), "all close tasks must finish");
            handle.await.expect("close task panicked");
        }
        for handle in stop_task_handles {
            prop_assert!(handle.is_finished(), "all stop_tasks calls must finish");
            handle.await.expect("stop_tasks task panicked");
        }

        // Check unanimous once-only completion across all concurrent command callers
        // and late OS completions injected after exit.
        for entry in &mut entries {
            let expected_exit = entry
                .oracle
                .terminal_exit()
                .expect("every settled child must have a terminal exit");
            for handle in entry.command_tasks.drain(..) {
                prop_assert!(handle.is_finished());
                prop_assert_eq!(
                    handle.await.expect("child task panicked"),
                    Some(expected_exit)
                );
            }

            // Inject late OS completions after exit: must be complete no-ops.
            entry.control.complete_wait(WaitOutcome::Failed);
            entry.control.set_scope_drained(false);
            entry.control.complete_kill(false);
            drain_tasks().await;

            let mut late_probe = entry.child.clone();
            prop_assert_eq!(late_probe.wait().await, Some(expected_exit));
            prop_assert_eq!(late_probe.kill().await, Some(expected_exit));
            prop_assert_eq!(late_probe.stop().await, Some(expected_exit));

            check_child_invariants(entry)?;
            entry.control.observer.abort();
        }

        if !oracle_closing {
            wait_closed_task.abort();
        } else {
            prop_assert!(manager.running_task_ids().is_empty());
            let calls_before = spawner_calls.load(Ordering::SeqCst);
            let rejected = manager.spawn_with("late", task_id(0), |_| {
                spawner_calls.fetch_add(1, Ordering::SeqCst);
                Err(io::Error::other("must not run"))
            });
            prop_assert!(rejected.is_none());
            prop_assert_eq!(spawner_calls.load(Ordering::SeqCst), calls_before);
        }

        Ok(())
    })
}

#[derive(Debug, Clone, Copy)]
enum ChildLoopOp {
    Resize(u16, u16),
    Shutdown(ShutdownStyle),
    Kill,
    CompleteWait(WaitOutcome),
    DrainScope,
    CompleteKill(bool),
    AdvanceTimeTicks(u8),
    DropAllHandles,
    CancelAndRetryWait,
}

fn child_loop_op_strategy() -> impl Strategy<Value = ChildLoopOp> {
    prop_oneof![
        2 => (1u16..=4u16, 1u16..=4u16).prop_map(|(r, c)| ChildLoopOp::Resize(r, c)),
        2 => shutdown_style_strategy().prop_map(ChildLoopOp::Shutdown),
        2 => Just(ChildLoopOp::Kill),
        3 => wait_outcome_strategy().prop_map(ChildLoopOp::CompleteWait),
        2 => Just(ChildLoopOp::DrainScope),
        2 => any::<bool>().prop_map(ChildLoopOp::CompleteKill),
        2 => (1u8..=8u8).prop_map(ChildLoopOp::AdvanceTimeTicks),
        1 => Just(ChildLoopOp::DropAllHandles),
        2 => Just(ChildLoopOp::CancelAndRetryWait),
    ]
}

fn run_child_loop_history(
    default_shutdown: ShutdownStyle,
    with_pty: bool,
    initial_scope_drained: bool,
    ops: Vec<ChildLoopOp>,
) -> Result<(), TestCaseError> {
    let rt = paused_runtime();
    rt.block_on(async {
        let (child, control) =
            FakeChildControl::spawn(42, default_shutdown, with_pty, initial_scope_drained);
        let mut child_slot = Some(child);
        let mut oracle = ChildOracle::new(0, with_pty, default_shutdown, initial_scope_drained);
        let mut pending_waits: Vec<JoinHandle<Option<ChildExit>>> = Vec::new();
        drain_tasks().await;

        for op in ops {
            match op {
                ChildLoopOp::Resize(rows, cols) => {
                    if let Some(child) = child_slot.as_ref() {
                        let size = PtySize::new(rows, cols);
                        child.resize(rows, cols);
                        drain_tasks().await;
                        oracle.apply_resize(size);
                    }
                }
                ChildLoopOp::Shutdown(style) => {
                    if let Some(child) = child_slot.as_ref() {
                        let mut c = child.clone();
                        pending_waits.push(tokio::spawn(async move { c.shutdown(style).await }));
                        drain_tasks().await;
                        oracle.apply_shutdown(style, Instant::now());
                    }
                }
                ChildLoopOp::Kill => {
                    if let Some(child) = child_slot.as_ref() {
                        let mut c = child.clone();
                        pending_waits.push(tokio::spawn(async move { c.kill().await }));
                        drain_tasks().await;
                        oracle.apply_kill();
                    }
                }
                ChildLoopOp::CompleteWait(outcome) => {
                    control.complete_wait(outcome);
                    drain_tasks().await;
                    oracle.apply_wait_complete(outcome);
                }
                ChildLoopOp::DrainScope => {
                    control.set_scope_drained(true);
                    oracle.apply_scope_drained(true);
                    drain_tasks().await;
                }
                ChildLoopOp::CompleteKill(ok) => {
                    control.complete_kill(ok);
                    drain_tasks().await;
                    oracle.apply_kill_complete(ok);
                }
                ChildLoopOp::AdvanceTimeTicks(ticks) => {
                    for _ in 0..ticks {
                        advance_paused_time(PROCESS_TREE_DRAIN_POLL_INTERVAL).await;
                        oracle.apply_time_tick(Instant::now());
                    }
                }
                ChildLoopOp::DropAllHandles => {
                    // Drop every Child clone (including any in-flight wait tasks holding clones)
                    // so command_rx observes CommandChannelClosed.
                    for handle in pending_waits.drain(..) {
                        handle.abort();
                    }
                    child_slot.take();
                    drain_tasks().await;
                    oracle.apply_channel_closed(Instant::now());
                }
                ChildLoopOp::CancelAndRetryWait => {
                    if let Some(child) = child_slot.as_ref() {
                        let mut c = child.clone();
                        let fut = c.wait();
                        tokio::pin!(fut);
                        let polled = poll!(fut.as_mut());
                        match oracle.terminal_exit() {
                            Some(expected) => {
                                prop_assert_eq!(polled, std::task::Poll::Ready(Some(expected)));
                            }
                            None => {
                                prop_assert!(polled.is_pending());
                            }
                        }
                    }
                }
            }

            let snap = control.snapshot();
            let transitions = control.exit_transitions();
            prop_assert_eq!(snap.interrupt_scope_calls, oracle.interrupt_scope_calls);
            prop_assert_eq!(
                snap.interrupt_survivors_calls,
                oracle.interrupt_survivors_calls
            );
            prop_assert_eq!(snap.kill_scope_calls, oracle.kill_scope_calls);
            prop_assert_eq!(snap.kill_child_calls, oracle.kill_child_calls);
            prop_assert!(snap.interrupt_scope_calls <= 1);
            prop_assert!(snap.interrupt_survivors_calls <= 1);
            prop_assert!(snap.kill_scope_calls + snap.kill_child_calls <= 1);
            prop_assert_eq!(&snap.resizes, &oracle.expected_resizes);

            match oracle.terminal_exit() {
                Some(expected) => {
                    prop_assert_eq!(transitions, vec![Some(expected)]);
                    if with_pty {
                        prop_assert!(snap.controller_dropped);
                    }
                }
                None => {
                    prop_assert!(transitions.is_empty());
                    if with_pty {
                        prop_assert!(!snap.controller_dropped);
                    }
                }
            }
        }

        // Settle the child and verify every waiting handle receives the single exit.
        control.set_scope_drained(true);
        oracle.apply_scope_drained(true);
        control.complete_kill(true);
        oracle.apply_kill_complete(true);
        control.complete_wait(WaitOutcome::Exited(Some(0)));
        oracle.apply_wait_complete(WaitOutcome::Exited(Some(0)));
        drain_tasks().await;
        advance_paused_time(PROCESS_TREE_DRAIN_POLL_INTERVAL).await;
        oracle.apply_time_tick(Instant::now());
        drain_tasks().await;

        let expected = oracle
            .terminal_exit()
            .expect("settled child must have terminal exit");
        prop_assert_eq!(control.exit_transitions(), vec![Some(expected)]);
        for handle in pending_waits {
            prop_assert!(handle.is_finished());
            prop_assert_eq!(handle.await.expect("wait task panicked"), Some(expected));
        }
        if let Some(mut child) = child_slot {
            prop_assert_eq!(child.wait().await, Some(expected));
            prop_assert_eq!(child.kill().await, Some(expected));
        }
        control.observer.abort();

        Ok(())
    })
}

#[tokio::test(start_paused = true)]
async fn natural_exit_before_close_and_late_kill_preserves_first_exit() {
    let manager = ProcessManager::new(false, false);
    let (mut child, control) =
        FakeChildControl::spawn(1, ShutdownStyle::Graceful(Some(SHORT_TIMEOUT)), false, true);
    let tracked = manager
        .spawn_with("natural-exit", task_id(0), |_| Ok(child.clone()))
        .unwrap()
        .unwrap();
    drain_tasks().await;
    assert_eq!(manager.running_task_ids(), vec!["pkg#alpha"]);

    control.complete_wait(WaitOutcome::Exited(Some(0)));
    drain_tasks().await;

    assert_eq!(child.wait().await, Some(ChildExit::Finished(Some(0))));
    assert!(manager.running_task_ids().is_empty());

    manager.stop().await;
    assert!(tracked.is_closing());

    control.complete_wait(WaitOutcome::Failed);
    control.complete_kill(false);
    drain_tasks().await;

    assert_eq!(child.kill().await, Some(ChildExit::Finished(Some(0))));
    assert_eq!(child.stop().await, Some(ChildExit::Finished(Some(0))));
    assert_eq!(child.wait().await, Some(ChildExit::Finished(Some(0))));
    assert_eq!(
        control.exit_transitions(),
        vec![Some(ChildExit::Finished(Some(0)))]
    );
    let snap = control.snapshot();
    assert_eq!(snap.interrupt_scope_calls, 0);
    assert_eq!(snap.kill_child_calls + snap.kill_scope_calls, 0);
    control.observer.abort();
}

#[tokio::test(start_paused = true)]
async fn wait_close_escalates_when_stop_or_kill_arrives() {
    let manager = ProcessManager::new(false, false);
    let (mut child, control) =
        FakeChildControl::spawn(2, ShutdownStyle::Graceful(None), false, false);
    manager
        .spawn_with("escalate", task_id(0), |_| Ok(child.clone()))
        .unwrap()
        .unwrap();
    drain_tasks().await;

    let wait_mgr = manager.clone();
    let wait_task = tokio::spawn(async move { wait_mgr.wait().await });
    drain_tasks().await;
    assert!(manager.is_closing());
    assert!(child.is_closing());
    assert!(!wait_task.is_finished());
    assert_eq!(control.snapshot().interrupt_scope_calls, 0);

    let stop_mgr = manager.clone();
    let stop_task = tokio::spawn(async move { stop_mgr.stop().await });
    drain_tasks().await;
    assert!(!wait_task.is_finished());
    assert!(!stop_task.is_finished());
    assert_eq!(control.snapshot().interrupt_scope_calls, 1);

    let kill_mgr = manager.clone();
    let kill_task = tokio::spawn(async move { kill_mgr.kill_all().await });
    drain_tasks().await;
    assert_eq!(control.snapshot().kill_child_calls, 1);

    control.complete_kill(true);
    drain_tasks().await;

    wait_task.await.unwrap();
    stop_task.await.unwrap();
    kill_task.await.unwrap();
    assert_eq!(child.wait().await, Some(ChildExit::Killed));
    assert_eq!(control.exit_transitions(), vec![Some(ChildExit::Killed)]);
    assert!(manager.running_task_ids().is_empty());
    control.observer.abort();
}

#[tokio::test(start_paused = true)]
async fn stop_tasks_ordering_around_manager_close() {
    let manager = ProcessManager::new(false, false);
    let (mut child, control) =
        FakeChildControl::spawn(3, ShutdownStyle::Graceful(None), false, true);
    manager
        .spawn_with("close-first", task_id(0), |_| Ok(child.clone()))
        .unwrap()
        .unwrap();
    drain_tasks().await;

    let close_mgr = manager.clone();
    let close_task = tokio::spawn(async move { close_mgr.shutdown(None).await });
    drain_tasks().await;
    assert!(child.is_closing());

    manager.stop_tasks(&[task_id(0)]).await;
    assert_eq!(
        control.snapshot().interrupt_scope_calls,
        1,
        "stop_tasks during close must not duplicate interrupts"
    );

    control.complete_wait(WaitOutcome::Exited(Some(0)));
    drain_tasks().await;
    close_task.await.unwrap();
    assert_eq!(child.wait().await, Some(ChildExit::Interrupted));
    control.observer.abort();

    let manager = ProcessManager::new(false, false);
    let (mut detached, detached_ctl) =
        FakeChildControl::spawn(4, ShutdownStyle::Graceful(None), false, true);
    let (mut managed, managed_ctl) =
        FakeChildControl::spawn(5, ShutdownStyle::Graceful(None), false, true);
    manager
        .spawn_with("detached", task_id(0), |_| Ok(detached.clone()))
        .unwrap()
        .unwrap();
    manager
        .spawn_with("managed", task_id(1), |_| Ok(managed.clone()))
        .unwrap()
        .unwrap();
    drain_tasks().await;

    let stop_mgr = manager.clone();
    let stop_task = tokio::spawn(async move { stop_mgr.stop_tasks(&[task_id(0)]).await });
    drain_tasks().await;
    assert!(!detached.is_closing());
    assert_eq!(detached_ctl.snapshot().interrupt_scope_calls, 1);

    let kill_mgr = manager.clone();
    let kill_task = tokio::spawn(async move { kill_mgr.kill_all().await });
    drain_tasks().await;

    assert!(
        !detached.is_closing(),
        "task already detached by stop_tasks must not be marked closing"
    );
    assert_eq!(detached_ctl.snapshot().kill_child_calls, 0);
    assert!(managed.is_closing());
    assert_eq!(managed_ctl.snapshot().kill_child_calls, 1);

    managed_ctl.complete_kill(true);
    drain_tasks().await;
    kill_task.await.unwrap();
    assert_eq!(managed.wait().await, Some(ChildExit::Killed));
    assert!(!stop_task.is_finished());

    detached_ctl.complete_wait(WaitOutcome::Exited(Some(0)));
    drain_tasks().await;
    stop_task.await.unwrap();
    assert_eq!(detached.wait().await, Some(ChildExit::Interrupted));

    detached_ctl.observer.abort();
    managed_ctl.observer.abort();
}

#[tokio::test(start_paused = true)]
async fn stopped_manager_rejects_new_spawns_during_and_after_close() {
    for mode in [
        CloseMode::Stop,
        CloseMode::Shutdown(None),
        CloseMode::Shutdown(Some(SHORT_TIMEOUT)),
        CloseMode::Kill,
        CloseMode::Wait,
    ] {
        let manager = ProcessManager::new(false, false);
        let (child, control) =
            FakeChildControl::spawn(6, ShutdownStyle::Graceful(None), false, true);
        manager
            .spawn_with("running", task_id(0), |_| Ok(child))
            .unwrap()
            .unwrap();
        drain_tasks().await;

        let close_mgr = manager.clone();
        let close_task = tokio::spawn(async move {
            match mode {
                CloseMode::Stop => close_mgr.stop().await,
                CloseMode::Shutdown(t) => close_mgr.shutdown(t).await,
                CloseMode::Kill => close_mgr.kill_all().await,
                CloseMode::Wait => close_mgr.wait().await,
            }
        });
        drain_tasks().await;
        assert!(!close_task.is_finished());

        let calls = AtomicUsize::new(0);
        assert!(
            manager
                .spawn_with("during-close", task_id(1), |_| {
                    calls.fetch_add(1, Ordering::SeqCst);
                    Err(io::Error::other("unreachable"))
                })
                .is_none(),
            "spawn during close ({mode:?}) must be rejected"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0);

        control.complete_kill(true);
        control.complete_wait(WaitOutcome::Exited(Some(0)));
        drain_tasks().await;
        close_task.await.unwrap();

        assert!(
            manager
                .spawn_with("after-close", task_id(2), |_| {
                    calls.fetch_add(1, Ordering::SeqCst);
                    Err(io::Error::other("unreachable"))
                })
                .is_none(),
            "spawn after close ({mode:?}) must remain rejected"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        control.observer.abort();
    }
}

#[tokio::test(start_paused = true)]
async fn concurrent_stop_kill_and_wait_agree_on_single_exit() {
    let (child, control) = FakeChildControl::spawn(7, ShutdownStyle::Kill, false, true);
    drain_tasks().await;

    let mut handles = Vec::new();
    for _ in 0..4 {
        let mut c = child.clone();
        handles.push(tokio::spawn(async move { c.stop().await }));
        let mut c = child.clone();
        handles.push(tokio::spawn(async move { c.wait().await }));
    }
    let mut killer = child.clone();
    handles.push(tokio::spawn(async move { killer.kill().await }));

    drain_tasks().await;
    assert_eq!(control.snapshot().kill_child_calls, 1);

    control.complete_kill(true);
    control.complete_wait(WaitOutcome::Exited(Some(0)));
    drain_tasks().await;

    for handle in handles {
        assert_eq!(handle.await.unwrap(), Some(ChildExit::Killed));
    }
    assert_eq!(control.exit_transitions(), vec![Some(ChildExit::Killed)]);
    control.observer.abort();
}

#[tokio::test(start_paused = true)]
async fn resize_during_graceful_shutdown_preserves_wait_and_allows_kill() {
    let (child, control) = FakeChildControl::spawn(8, ShutdownStyle::Graceful(None), true, false);
    drain_tasks().await;

    child.resize(24, 80);
    drain_tasks().await;
    assert_eq!(control.snapshot().resizes, vec![PtySize::new(24, 80)]);

    let mut stopper = child.clone();
    let stop_task =
        tokio::spawn(async move { stopper.shutdown(ShutdownStyle::Graceful(None)).await });
    drain_tasks().await;
    assert_eq!(control.snapshot().interrupt_scope_calls, 1);

    child.resize(30, 100);
    advance_paused_time(Duration::from_secs(10)).await;
    assert!(
        !stop_task.is_finished(),
        "resize and time advance must not end an unbounded graceful wait"
    );
    assert_eq!(
        control.snapshot().resizes,
        vec![PtySize::new(24, 80)],
        "resize during graceful shutdown must be ignored"
    );

    let mut killer = child.clone();
    let kill_task = tokio::spawn(async move { killer.kill().await });
    drain_tasks().await;
    control.complete_kill(true);
    drain_tasks().await;

    assert_eq!(kill_task.await.unwrap(), Some(ChildExit::Killed));
    assert_eq!(stop_task.await.unwrap(), Some(ChildExit::Killed));
    assert!(control.snapshot().controller_dropped);
    control.observer.abort();
}

#[tokio::test(start_paused = true)]
async fn resize_during_graceful_shutdown_preserves_original_deadline() {
    let timeout = Duration::from_millis(500);
    let (child, control) =
        FakeChildControl::spawn(9, ShutdownStyle::Graceful(Some(timeout)), true, false);
    drain_tasks().await;

    let mut stopper = child.clone();
    let stop_task = tokio::spawn(async move { stopper.stop().await });
    drain_tasks().await;
    assert_eq!(control.snapshot().interrupt_scope_calls, 1);

    advance_paused_time(Duration::from_millis(300)).await;
    child.resize(30, 100);
    drain_tasks().await;
    assert!(!stop_task.is_finished());
    assert_eq!(control.snapshot().kill_child_calls, 0);

    advance_paused_time(Duration::from_millis(190)).await;
    assert!(!stop_task.is_finished());
    assert_eq!(
        control.snapshot().kill_child_calls,
        0,
        "deadline must not fire before 500ms"
    );

    advance_paused_time(Duration::from_millis(10)).await;
    assert_eq!(
        control.snapshot().kill_child_calls,
        1,
        "resize must preserve the original 500ms deadline rather than resetting it"
    );

    control.complete_kill(true);
    drain_tasks().await;
    assert_eq!(stop_task.await.unwrap(), Some(ChildExit::Killed));
    assert_eq!(control.exit_transitions(), vec![Some(ChildExit::Killed)]);
    control.observer.abort();
}

#[tokio::test(start_paused = true)]
async fn dropping_all_child_handles_triggers_default_shutdown_without_spinning() {
    let (child, control) = FakeChildControl::spawn(
        10,
        ShutdownStyle::Graceful(Some(SHORT_TIMEOUT)),
        true,
        false,
    );
    drain_tasks().await;

    drop(child);
    drain_tasks().await;
    assert_eq!(
        control.snapshot().interrupt_scope_calls,
        1,
        "dropping the last Child handle must start default shutdown"
    );

    control.complete_wait(WaitOutcome::Exited(Some(0)));
    drain_tasks().await;
    assert_eq!(control.snapshot().interrupt_survivors_calls, 1);
    assert!(control.exit_transitions().is_empty());

    advance_paused_time(SHORT_TIMEOUT).await;
    assert_eq!(control.snapshot().kill_scope_calls, 1);
    assert_eq!(control.exit_transitions(), vec![Some(ChildExit::Killed)]);
    assert!(control.snapshot().controller_dropped);
    control.observer.abort();
}

#[tokio::test(start_paused = true)]
async fn cancelled_child_wait_retains_exit_for_subsequent_wait() {
    let (mut child, control) = FakeChildControl::spawn(11, ShutdownStyle::Kill, false, true);
    drain_tasks().await;

    {
        let wait_fut = child.wait();
        tokio::pin!(wait_fut);
        assert!(poll!(wait_fut.as_mut()).is_pending());
    }

    control.complete_wait(WaitOutcome::Exited(Some(7)));
    drain_tasks().await;

    assert_eq!(child.wait().await, Some(ChildExit::Finished(Some(7))));
    assert_eq!(child.wait().await, Some(ChildExit::Finished(Some(7))));
    assert_eq!(
        control.exit_transitions(),
        vec![Some(ChildExit::Finished(Some(7)))]
    );
    control.observer.abort();
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(96))]

    #[test]
    fn process_manager_event_ordering_histories(
        use_pty in any::<bool>(),
        ops in prop::collection::vec(manager_history_op_strategy(), 1..25),
    ) {
        run_manager_history(use_pty, ops)?;
    }

    #[test]
    fn child_lifecycle_event_loop_histories(
        default_shutdown in shutdown_style_strategy(),
        with_pty in any::<bool>(),
        initial_scope_drained in any::<bool>(),
        ops in prop::collection::vec(child_loop_op_strategy(), 1..30),
    ) {
        run_child_loop_history(default_shutdown, with_pty, initial_scope_drained, ops)?;
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    #[test]
    #[ignore = "extended generated process manager event ordering exploration; run with --ignored"]
    fn process_manager_event_ordering_histories_extended(
        use_pty in any::<bool>(),
        ops in prop::collection::vec(manager_history_op_strategy(), 1..45),
    ) {
        run_manager_history(use_pty, ops)?;
    }

    #[test]
    #[ignore = "extended generated child lifecycle event loop exploration; run with --ignored"]
    fn child_lifecycle_event_loop_histories_extended(
        default_shutdown in shutdown_style_strategy(),
        with_pty in any::<bool>(),
        initial_scope_drained in any::<bool>(),
        ops in prop::collection::vec(child_loop_op_strategy(), 1..50),
    ) {
        run_child_loop_history(default_shutdown, with_pty, initial_scope_drained, ops)?;
    }
}
