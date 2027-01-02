use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use proptest::{
    prelude::*,
    test_runner::{
        Config as ProptestConfig, FileFailurePersistence, TestRunner, contextualize_config,
    },
};
use serde_json::json;
use tempfile::TempDir;
use tokio::sync::{broadcast, mpsc, oneshot};
use turbopath::{AbsoluteSystemPathBuf, AnchoredSystemPathBuf};
use turborepo_repository::{
    discovery::{DiscoveryResponse, WorkspaceData},
    package_graph::{PackageGraph, PackageName},
    package_json::PackageJson,
    package_manager::JsPackageManager,
    toolchain::WatchSpec,
};
use turborepo_repository_watcher::PackageChangeEvent;
use turborepo_signals::{SignalHandler, listeners::get_signal};
use turborepo_task_filter::TaskGraph;
use turborepo_task_graph::Building;
use turborepo_task_id::TaskId;
use turborepo_types::{TaskDefinition, TaskInputs};

use super::{
    Error, RunHandle, WatchRunLifecycle, WatchRunner, drive_watch_loop,
    state::{
        MAX_COALESCE_WINDOW, QUIET_WINDOW, RerunPlan, RunTrigger, WatchTaskSelection, plan_rerun,
    },
};

const DEFAULT_LOOP_CASES: u32 = 64;
const EXTENDED_LOOP_CASES: u32 = 1024;
const DEFAULT_PLAN_CASES: u32 = 96;
const EXTENDED_PLAN_CASES: u32 = 1024;

const LOOP_PKGS: [&str; 4] = ["web", "ui", "api", "docs"];
const LOOP_FILES: [&str; 5] = [
    "packages/web/a.ts",
    "packages/web/b.ts",
    "packages/ui/c.ts",
    "packages/api/d.ts",
    "packages/docs/e.md",
];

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

#[derive(Debug, Clone)]
enum LoopStep {
    Package { pkg_idx: usize, file_idx: usize },
    Rediscover,
    LagBurst,
    AdvanceMs(u64),
    AdvancePhase { fail_run: bool },
    ShutdownSignal,
}

fn loop_step_strategy() -> impl Strategy<Value = LoopStep> {
    prop_oneof![
        5 => (0..LOOP_PKGS.len(), 0..LOOP_FILES.len())
            .prop_map(|(pkg_idx, file_idx)| LoopStep::Package { pkg_idx, file_idx }),
        2 => Just(LoopStep::Rediscover),
        1 => Just(LoopStep::LagBurst),
        5 => prop_oneof![
            Just(10u64),
            Just(50u64),
            Just(150u64),
            Just(200u64),
            Just(350u64),
            Just(1000u64),
        ]
        .prop_map(LoopStep::AdvanceMs),
        5 => any::<bool>().prop_map(|fail_run| LoopStep::AdvancePhase { fail_run }),
        1 => Just(LoopStep::ShutdownSignal),
    ]
}

#[derive(Debug, Clone)]
struct StopperLog {
    partial_stops: Arc<Mutex<Vec<(usize, usize)>>>,
    rediscover_stops: Arc<Mutex<Vec<(usize, usize)>>>,
    shutdown_stops: Arc<Mutex<Vec<usize>>>,
    join_counts: Arc<Mutex<HashMap<usize, usize>>>,
}

impl StopperLog {
    fn new() -> Self {
        Self {
            partial_stops: Arc::new(Mutex::new(Vec::new())),
            rediscover_stops: Arc::new(Mutex::new(Vec::new())),
            shutdown_stops: Arc::new(Mutex::new(Vec::new())),
            join_counts: Arc::new(Mutex::new(HashMap::new())),
        }
    }
}

type RunFinishHandle = Arc<Mutex<Option<oneshot::Sender<Result<i32, turborepo_run::Error>>>>>;

#[derive(Clone)]
struct TrackedStopper {
    run_id: usize,
    log: StopperLog,
    finish_tx: RunFinishHandle,
}

impl TrackedStopper {
    fn record_partial_stop(&self, by_run_id: usize) {
        self.log
            .partial_stops
            .lock()
            .unwrap()
            .push((by_run_id, self.run_id));
    }

    async fn stop_for_rediscovery(&self, by_run_id: usize) {
        self.log
            .rediscover_stops
            .lock()
            .unwrap()
            .push((by_run_id, self.run_id));
        if let Some(tx) = self.finish_tx.lock().unwrap().take() {
            let _ = tx.send(Ok(0));
        }
    }

    async fn stop_for_shutdown(&self) {
        self.log.shutdown_stops.lock().unwrap().push(self.run_id);
        if let Some(tx) = self.finish_tx.lock().unwrap().take() {
            let _ = tx.send(Ok(0));
        }
    }
}

enum RunnerEvent {
    Cancelling {
        run_id: usize,
        trigger: RunTrigger,
        release_cancel: oneshot::Sender<()>,
    },
    Running {
        run_id: usize,
        finish_run: RunFinishHandle,
    },
    Completed {
        run_id: usize,
    },
}

struct TriggerActiveGuard {
    in_flight: Arc<AtomicUsize>,
}

impl Drop for TriggerActiveGuard {
    fn drop(&mut self) {
        self.in_flight.fetch_sub(1, Ordering::SeqCst);
    }
}

struct LifecycleWatchRunner {
    next_run_id: usize,
    lifecycle: WatchRunLifecycle<TrackedStopper>,
    log: StopperLog,
    events: mpsc::UnboundedSender<RunnerEvent>,
    settled_failures: Arc<AtomicUsize>,
    in_flight_triggers: Arc<AtomicUsize>,
    overlap_detected: Arc<AtomicBool>,
    pushed_runs: Vec<(usize, bool)>,
}

impl LifecycleWatchRunner {
    fn new(
        log: StopperLog,
        events: mpsc::UnboundedSender<RunnerEvent>,
        overlap_detected: Arc<AtomicBool>,
    ) -> Self {
        Self {
            next_run_id: 0,
            lifecycle: WatchRunLifecycle::new(),
            log,
            events,
            settled_failures: Arc::new(AtomicUsize::new(0)),
            in_flight_triggers: Arc::new(AtomicUsize::new(0)),
            overlap_detected,
            pushed_runs: Vec::new(),
        }
    }
}

impl WatchRunner for LifecycleWatchRunner {
    async fn run_trigger(&mut self, trigger: RunTrigger) -> Result<(), Error> {
        if self.in_flight_triggers.fetch_add(1, Ordering::SeqCst) != 0 {
            self.overlap_detected.store(true, Ordering::SeqCst);
        }
        let _active_guard = TriggerActiveGuard {
            in_flight: self.in_flight_triggers.clone(),
        };

        let run_id = self.next_run_id;
        self.next_run_id += 1;

        let (release_cancel, cancel_rx) = oneshot::channel();
        let _ = self.events.send(RunnerEvent::Cancelling {
            run_id,
            trigger: trigger.clone(),
            release_cancel,
        });

        let is_rediscover = matches!(trigger, RunTrigger::Rediscover);
        match trigger {
            RunTrigger::Partial { .. } => {
                self.lifecycle
                    .stop_tasks(|stopper| async move {
                        stopper.record_partial_stop(run_id);
                    })
                    .await;
                let _ = cancel_rx.await;
            }
            RunTrigger::Rediscover => {
                let _ = cancel_rx.await;
                self.lifecycle
                    .stop_for_rediscovery(|stopper| async move {
                        stopper.stop_for_rediscovery(run_id).await;
                    })
                    .await;
            }
        }

        let (finish_tx, finish_rx) = oneshot::channel();
        let shared_finish = Arc::new(Mutex::new(Some(finish_tx)));
        let stopper = TrackedStopper {
            run_id,
            log: self.log.clone(),
            finish_tx: shared_finish.clone(),
        };
        let join_counts = self.log.join_counts.clone();
        let run_task = tokio::spawn(async move {
            let result = finish_rx.await.unwrap_or(Ok(0));
            *join_counts.lock().unwrap().entry(run_id).or_insert(0) += 1;
            result
        });
        self.lifecycle.push(RunHandle { stopper, run_task });
        self.pushed_runs.push((run_id, is_rediscover));

        let _ = self.events.send(RunnerEvent::Running {
            run_id,
            finish_run: shared_finish,
        });

        let failures = self.lifecycle.settle_completed().await;
        self.settled_failures
            .fetch_add(failures.len(), Ordering::SeqCst);
        let _ = self.events.send(RunnerEvent::Completed { run_id });
        Ok(())
    }
}

#[derive(Debug, Clone)]
enum InjectedInput {
    Package {
        sent_at: Duration,
        pkg: PackageName,
        file: AnchoredSystemPathBuf,
    },
    Rediscover {
        sent_at: Duration,
    },
    LagBurst {
        sent_at: Duration,
    },
}

impl InjectedInput {
    fn sent_at(&self) -> Duration {
        match self {
            Self::Package { sent_at, .. }
            | Self::Rediscover { sent_at }
            | Self::LagBurst { sent_at } => *sent_at,
        }
    }
}

#[derive(Debug, Clone)]
struct StartedRun {
    started_at: Duration,
    batch_start: usize,
    served_up_to: usize,
    trigger: RunTrigger,
}

enum ActiveTrigger {
    Cancelling {
        run_id: usize,
        release_cancel: oneshot::Sender<()>,
    },
    CancelReleased {
        run_id: usize,
    },
    Settling {
        run_id: usize,
    },
}

struct LiveChild {
    finish_run: RunFinishHandle,
}

async fn yield_repeatedly() {
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
}

fn verify_watch_loop_sequence(
    initial_is_rediscover: bool,
    steps: Vec<LoopStep>,
) -> Result<(), TestCaseError> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .unwrap();

    rt.block_on(async move {
        let clock_origin = tokio::time::Instant::now();
        let (tx, rx) = broadcast::channel(8);
        let handler = SignalHandler::new(get_signal().unwrap());
        let subscriber = handler.subscribe().unwrap();

        let log = StopperLog::new();
        let overlap_detected = Arc::new(AtomicBool::new(false));
        let (runner_tx, mut runner_rx) = mpsc::unbounded_channel();
        let mut runner =
            LifecycleWatchRunner::new(log.clone(), runner_tx, overlap_detected.clone());

        let initial_pkg = PackageName::from(LOOP_PKGS[0]);
        let initial_file = AnchoredSystemPathBuf::try_from(LOOP_FILES[0]).unwrap();
        let initial_event = if initial_is_rediscover {
            PackageChangeEvent::Rediscover
        } else {
            PackageChangeEvent::Package {
                name: initial_pkg.clone(),
                changed_files: Arc::new(HashSet::from([initial_file.clone()])),
            }
        };

        let mut inputs: Vec<InjectedInput> = vec![if initial_is_rediscover {
            InjectedInput::Rediscover {
                sent_at: Duration::ZERO,
            }
        } else {
            InjectedInput::Package {
                sent_at: Duration::ZERO,
                pkg: initial_pkg,
                file: initial_file,
            }
        }];
        let mut batch_start_idx: usize = 0;
        let mut started_runs: Vec<StartedRun> = Vec::new();
        let mut active_trigger: Option<ActiveTrigger> = None;
        let mut live_children: VecDeque<LiveChild> = VecDeque::with_capacity(0);
        let mut expected_failures: usize = 0;

        let loop_task = tokio::spawn(async move {
            let (guard, err) = drive_watch_loop(&mut runner, initial_event, rx, subscriber).await;
            (runner, guard, err)
        });

        let drain_runner_events = |runner_rx: &mut mpsc::UnboundedReceiver<RunnerEvent>,
                                   active_trigger: &mut Option<ActiveTrigger>,
                                   live_children: &mut VecDeque<LiveChild>,
                                   started_runs: &mut Vec<StartedRun>,
                                   batch_start_idx: &mut usize,
                                   inputs: &[InjectedInput],
                                   now: Duration|
         -> Result<(), TestCaseError> {
            while let Ok(event) = runner_rx.try_recv() {
                match event {
                    RunnerEvent::Cancelling {
                        run_id,
                        trigger,
                        release_cancel,
                    } => {
                        prop_assert!(
                            active_trigger.is_none(),
                            "overlapping run_trigger {run_id} started while previous trigger was \
                             still in flight"
                        );
                        let batch = &inputs[*batch_start_idx..];
                        prop_assert!(
                            !batch.is_empty(),
                            "spurious run {run_id} started with no pending inputs"
                        );
                        let has_rediscover = batch.iter().any(|input| {
                            matches!(
                                input,
                                InjectedInput::Rediscover { .. } | InjectedInput::LagBurst { .. }
                            )
                        });
                        if has_rediscover {
                            prop_assert_eq!(&trigger, &RunTrigger::Rediscover);
                        } else {
                            let first_at = batch.iter().map(InjectedInput::sent_at).min().unwrap();
                            let last_at = batch.iter().map(InjectedInput::sent_at).max().unwrap();
                            let min_deadline =
                                (last_at + QUIET_WINDOW).min(first_at + MAX_COALESCE_WINDOW);
                            prop_assert!(
                                now >= min_deadline,
                                "partial run {run_id} started at {now:?} before coalesce deadline \
                                 {min_deadline:?}"
                            );
                            let expected_packages: HashSet<PackageName> = batch
                                .iter()
                                .filter_map(|input| match input {
                                    InjectedInput::Package { pkg, .. } => Some(pkg.clone()),
                                    _ => None,
                                })
                                .collect();
                            let expected_files: HashSet<AnchoredSystemPathBuf> = batch
                                .iter()
                                .filter_map(|input| match input {
                                    InjectedInput::Package { file, .. } => Some(file.clone()),
                                    _ => None,
                                })
                                .collect();
                            prop_assert_eq!(
                                &trigger,
                                &RunTrigger::Partial {
                                    packages: expected_packages,
                                    changed_files: expected_files,
                                }
                            );
                        }
                        let batch_start = *batch_start_idx;
                        *batch_start_idx = inputs.len();
                        started_runs.push(StartedRun {
                            started_at: now,
                            batch_start,
                            served_up_to: inputs.len(),
                            trigger,
                        });
                        *active_trigger = Some(ActiveTrigger::Cancelling {
                            run_id,
                            release_cancel,
                        });
                    }
                    RunnerEvent::Running { run_id, finish_run } => {
                        let expected_id = match active_trigger {
                            Some(
                                ActiveTrigger::Cancelling { run_id: id, .. }
                                | ActiveTrigger::CancelReleased { run_id: id },
                            ) => *id,
                            _ => {
                                prop_assert!(false, "unexpected Running event for run {run_id}");
                                0
                            }
                        };
                        prop_assert_eq!(run_id, expected_id);
                        live_children.push_back(LiveChild { finish_run });
                        *active_trigger = Some(ActiveTrigger::Settling { run_id });
                    }
                    RunnerEvent::Completed { run_id } => {
                        let expected_id = match active_trigger {
                            Some(ActiveTrigger::Settling { run_id: id }) => *id,
                            _ => {
                                prop_assert!(false, "unexpected Completed event for run {run_id}");
                                0
                            }
                        };
                        prop_assert_eq!(run_id, expected_id);
                        *active_trigger = None;
                    }
                }
            }
            Ok(())
        };

        yield_repeatedly().await;
        drain_runner_events(
            &mut runner_rx,
            &mut active_trigger,
            &mut live_children,
            &mut started_runs,
            &mut batch_start_idx,
            &inputs,
            clock_origin.elapsed(),
        )?;

        let mut signalled = false;
        for step in steps {
            match step {
                LoopStep::Package { pkg_idx, file_idx } => {
                    let pkg = PackageName::from(LOOP_PKGS[pkg_idx]);
                    let file = AnchoredSystemPathBuf::try_from(LOOP_FILES[file_idx]).unwrap();
                    let sent_at = clock_origin.elapsed();
                    let _ = tx.send(PackageChangeEvent::Package {
                        name: pkg.clone(),
                        changed_files: Arc::new(HashSet::from([file.clone()])),
                    });
                    inputs.push(InjectedInput::Package { sent_at, pkg, file });
                    yield_repeatedly().await;
                }
                LoopStep::Rediscover => {
                    let sent_at = clock_origin.elapsed();
                    let _ = tx.send(PackageChangeEvent::Rediscover);
                    inputs.push(InjectedInput::Rediscover { sent_at });
                    yield_repeatedly().await;
                }
                LoopStep::LagBurst => {
                    let sent_at = clock_origin.elapsed();
                    for idx in 0..12usize {
                        let pkg = PackageName::from(LOOP_PKGS[idx % LOOP_PKGS.len()]);
                        let file =
                            AnchoredSystemPathBuf::try_from(LOOP_FILES[idx % LOOP_FILES.len()])
                                .unwrap();
                        let _ = tx.send(PackageChangeEvent::Package {
                            name: pkg,
                            changed_files: Arc::new(HashSet::from([file])),
                        });
                    }
                    inputs.push(InjectedInput::LagBurst { sent_at });
                    yield_repeatedly().await;
                }
                LoopStep::AdvanceMs(ms) => {
                    tokio::time::advance(Duration::from_millis(ms)).await;
                    yield_repeatedly().await;
                }
                LoopStep::AdvancePhase { fail_run } => {
                    if matches!(active_trigger, Some(ActiveTrigger::Cancelling { .. })) {
                        if let Some(ActiveTrigger::Cancelling {
                            run_id,
                            release_cancel,
                        }) = active_trigger.take()
                        {
                            active_trigger = Some(ActiveTrigger::CancelReleased { run_id });
                            let _ = release_cancel.send(());
                            yield_repeatedly().await;
                        }
                    } else {
                        while let Some(child) = live_children.pop_front() {
                            let done_tx = child.finish_run.lock().unwrap().take();
                            if let Some(done_tx) = done_tx {
                                let outcome = if fail_run {
                                    expected_failures += 1;
                                    Err(turborepo_run::Error::ManagedTools(
                                        turborepo_run::ManagedError::SetupRequired,
                                    ))
                                } else {
                                    Ok(0)
                                };
                                let _ = done_tx.send(outcome);
                                yield_repeatedly().await;
                                break;
                            }
                        }
                    }
                }
                LoopStep::ShutdownSignal => {
                    handler.notify_signal();
                    signalled = true;
                    break;
                }
            }

            drain_runner_events(
                &mut runner_rx,
                &mut active_trigger,
                &mut live_children,
                &mut started_runs,
                &mut batch_start_idx,
                &inputs,
                clock_origin.elapsed(),
            )?;
        }

        if !signalled {
            for _ in 0..8 {
                loop {
                    if matches!(active_trigger, Some(ActiveTrigger::Cancelling { .. })) {
                        if let Some(ActiveTrigger::Cancelling {
                            run_id,
                            release_cancel,
                        }) = active_trigger.take()
                        {
                            active_trigger = Some(ActiveTrigger::CancelReleased { run_id });
                            let _ = release_cancel.send(());
                            yield_repeatedly().await;
                        }
                    } else if let Some(child) = live_children.pop_front() {
                        let done_tx = child.finish_run.lock().unwrap().take();
                        if let Some(done_tx) = done_tx {
                            let _ = done_tx.send(Ok(0));
                            yield_repeatedly().await;
                        }
                    } else {
                        break;
                    }
                    drain_runner_events(
                        &mut runner_rx,
                        &mut active_trigger,
                        &mut live_children,
                        &mut started_runs,
                        &mut batch_start_idx,
                        &inputs,
                        clock_origin.elapsed(),
                    )?;
                }

                tokio::time::advance(MAX_COALESCE_WINDOW).await;
                yield_repeatedly().await;
                drain_runner_events(
                    &mut runner_rx,
                    &mut active_trigger,
                    &mut live_children,
                    &mut started_runs,
                    &mut batch_start_idx,
                    &inputs,
                    clock_origin.elapsed(),
                )?;
                if active_trigger.is_none()
                    && live_children.is_empty()
                    && batch_start_idx == inputs.len()
                {
                    break;
                }
            }
            prop_assert!(
                active_trigger.is_none(),
                "watch loop left an in-flight trigger after drain"
            );
            prop_assert!(
                live_children.is_empty(),
                "watch loop left unfinished child handles after drain"
            );
            prop_assert_eq!(batch_start_idx, inputs.len());

            // Independent coverage oracle over the raw injected input log, using
            // event order so an earlier run at the same timestamp cannot mask a later edit.
            for (idx, input) in inputs.iter().enumerate() {
                match input {
                    InjectedInput::Package { sent_at, pkg, file } => {
                        let covered = started_runs.iter().any(|run| {
                            run.batch_start <= idx
                                && idx < run.served_up_to
                                && run.started_at >= *sent_at
                                && match &run.trigger {
                                    RunTrigger::Rediscover => true,
                                    RunTrigger::Partial {
                                        packages,
                                        changed_files,
                                    } => packages.contains(pkg) && changed_files.contains(file),
                                }
                        });
                        prop_assert!(
                            covered,
                            "package edit ({pkg}, {file}) at idx {idx} ({sent_at:?}) was lost; \
                             runs={started_runs:?}"
                        );
                    }
                    InjectedInput::Rediscover { sent_at } | InjectedInput::LagBurst { sent_at } => {
                        let covered = started_runs.iter().any(|run| {
                            run.batch_start <= idx
                                && idx < run.served_up_to
                                && run.started_at >= *sent_at
                                && matches!(run.trigger, RunTrigger::Rediscover)
                        });
                        prop_assert!(
                            covered,
                            "rediscovery/lag at idx {idx} ({sent_at:?}) was lost; \
                             runs={started_runs:?}"
                        );
                    }
                }
            }

            drop(tx);
        }

        let (mut runner, guard, err) = loop_task.await.unwrap();
        prop_assert!(
            !overlap_detected.load(Ordering::SeqCst),
            "watch loop invoked run_trigger concurrently"
        );
        if signalled {
            prop_assert!(guard.is_some());
            prop_assert!(matches!(err, Error::SignalInterrupt));
        } else {
            prop_assert!(guard.is_none());
            prop_assert!(matches!(err, Error::PackageChangeClosed));
            prop_assert_eq!(
                runner.settled_failures.load(Ordering::SeqCst),
                expected_failures
            );
        }

        let drained_stoppers = runner
            .lifecycle
            .drain_for_shutdown(|stopper| async move {
                stopper.stop_for_shutdown().await;
            })
            .await;
        prop_assert!(runner.lifecycle.active_runs.is_empty());
        prop_assert!(runner.lifecycle.background_stoppers.is_empty());

        let join_counts = log.join_counts.lock().unwrap().clone();
        for &(pushed_id, _) in &runner.pushed_runs {
            prop_assert_eq!(
                join_counts.get(&pushed_id).copied().unwrap_or(0),
                1,
                "run {} must be joined exactly once",
                pushed_id
            );
        }

        // Independent stopper epoch oracle: every pushed run lives until the next
        // completed rediscovery run or final shutdown.
        let mut live_ids: Vec<usize> = Vec::new();
        let partial_stops = log.partial_stops.lock().unwrap().clone();
        let rediscover_stops = log.rediscover_stops.lock().unwrap().clone();
        for &(run_id, is_rediscover) in &runner.pushed_runs {
            if is_rediscover {
                let stopped: HashSet<usize> = rediscover_stops
                    .iter()
                    .filter(|(by, _)| *by == run_id)
                    .map(|(_, target)| *target)
                    .collect();
                let expected: HashSet<usize> = live_ids.iter().copied().collect();
                prop_assert_eq!(
                    stopped,
                    expected,
                    "rediscover run {} must stop exactly all live prior runs",
                    run_id
                );
                live_ids.clear();
            } else {
                let stopped: HashSet<usize> = partial_stops
                    .iter()
                    .filter(|(by, _)| *by == run_id)
                    .map(|(_, target)| *target)
                    .collect();
                let expected: HashSet<usize> = live_ids.iter().copied().collect();
                prop_assert_eq!(
                    stopped,
                    expected,
                    "partial run {} must target all live stoppers since last rediscover",
                    run_id
                );
            }
            live_ids.push(run_id);
        }
        let drained_ids: HashSet<usize> = drained_stoppers.iter().map(|s| s.run_id).collect();
        let expected_remaining: HashSet<usize> = live_ids.into_iter().collect();
        prop_assert_eq!(
            drained_ids,
            expected_remaining,
            "shutdown must drain every remaining live stopper"
        );

        drop(guard);
        handler.close().await;
        Ok(())
    })
}

#[test]
fn watch_loop_and_lifecycle_handle_mid_run_cancelling_edits_and_shutdown() {
    let mut runner = TestRunner::new(proptest_config(DEFAULT_LOOP_CASES));
    runner
        .run(
            &(
                any::<bool>(),
                proptest::collection::vec(loop_step_strategy(), 1..30),
            ),
            |(initial_is_rediscover, steps)| {
                verify_watch_loop_sequence(initial_is_rediscover, steps)
            },
        )
        .unwrap();
}

#[test]
#[ignore = "extended watch loop and lifecycle exploration"]
fn watch_loop_and_lifecycle_extended_exploration() {
    let mut runner = TestRunner::new(proptest_config(EXTENDED_LOOP_CASES));
    runner
        .run(
            &(
                any::<bool>(),
                proptest::collection::vec(loop_step_strategy(), 1..45),
            ),
            |(initial_is_rediscover, steps)| {
                verify_watch_loop_sequence(initial_is_rediscover, steps)
            },
        )
        .unwrap();
}

const PLAN_PKGS: [&str; 4] = ["p0", "p1", "p2", "p3"];
const PLAN_INPUTS: [&str; 3] = ["a.txt", "b.txt", "c.txt"];

const PLAN_FILE_CANDIDATES: [&str; 22] = [
    "packages/p0/a.txt",
    "packages/p0/b.txt",
    "packages/p0/c.txt",
    "packages/p0/notes.md",
    "packages/p0/deleted.txt",
    "packages/p0/package.json",
    "packages/p1/a.txt",
    "packages/p1/b.txt",
    "packages/p1/c.txt",
    "packages/p1/notes.md",
    "packages/p1/Cargo.toml",
    "packages/p2/a.txt",
    "packages/p2/b.txt",
    "packages/p2/c.txt",
    "packages/p2/package.jsonc",
    "packages/p3/a.txt",
    "packages/p3/b.txt",
    "packages/p3/c.txt",
    "turbo.json",
    "package-lock.json",
    "pnpm-workspace.yaml",
    "Cargo.lock",
];

struct PlanFixture {
    _tmp: TempDir,
    root: AbsoluteSystemPathBuf,
    graph: PackageGraph,
}

impl PlanFixture {
    fn new() -> Self {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let tmp = tempfile::tempdir().unwrap();
            let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();

            for path in PLAN_FILE_CANDIDATES {
                if path.ends_with("deleted.txt") {
                    continue;
                }
                let full = root.join_components(&path.split('/').collect::<Vec<_>>());
                fs::create_dir_all(full.as_path().parent().unwrap()).unwrap();
                fs::write(full, "content").unwrap();
            }

            let mut manifests = HashMap::new();
            let mut workspaces = Vec::new();
            for pkg in PLAN_PKGS {
                let manifest = root.join_components(&["packages", pkg, "package.json"]);
                manifests.insert(manifest.clone(), pkg);
                workspaces.push(WorkspaceData::new(manifest, None).unwrap());
            }
            let discovery = DiscoveryResponse {
                package_manager: JsPackageManager::npm(),
                workspaces,
            };
            let graph = turborepo_javascript::graph_builder(&root, PackageJson::default())
                .with_package_discovery(move || {
                    let discovery = discovery.clone();
                    async move { Ok(discovery) }
                })
                .with_package_json_loader(move |path: &turbopath::AbsoluteSystemPath| {
                    manifests
                        .get(path)
                        .map(|pkg| PackageJson::from_value(json!({ "name": pkg })).unwrap())
                        .ok_or_else(|| turborepo_repository::package_json::Error::Io {
                            operation: "manifest_loader",
                            source: std::io::Error::new(
                                std::io::ErrorKind::NotFound,
                                "unknown manifest",
                            ),
                        })
                })
                .without_external_dependencies()
                .build()
                .await
                .unwrap();

            Self {
                _tmp: tmp,
                root,
                graph,
            }
        })
    }
}

#[derive(Debug, Clone)]
struct GeneratedTask {
    pkg_idx: usize,
    input_idx: usize,
    persistent: bool,
    interruptible: bool,
    cache: bool,
}

#[derive(Debug, Clone)]
struct GeneratedPlanCase {
    tasks: Vec<GeneratedTask>,
    edges: Vec<(usize, usize)>,
    trigger_rediscover: bool,
    changed_pkg_mask: u8,
    changed_file_indices: Vec<usize>,
    watched_pkg_mask: u8,
    task_inputs: bool,
    lockfile_choice: u8,
    with_cargo_watch_spec: bool,
}

fn plan_case_strategy() -> impl Strategy<Value = GeneratedPlanCase> {
    proptest::collection::vec(
        (
            0..PLAN_PKGS.len(),
            0..PLAN_INPUTS.len(),
            any::<bool>(),
            any::<bool>(),
            any::<bool>(),
        )
            .prop_map(|(pkg_idx, input_idx, persistent, interruptible, cache)| {
                GeneratedTask {
                    pkg_idx,
                    input_idx,
                    persistent,
                    interruptible,
                    cache,
                }
            }),
        2..=8,
    )
    .prop_flat_map(|tasks| {
        let n = tasks.len();
        let mut possible_edges = Vec::new();
        for u in 0..n {
            for v in (u + 1)..n {
                possible_edges.push((u, v));
            }
        }
        let edge_strat =
            proptest::collection::vec(any::<bool>(), possible_edges.len()).prop_map(move |flags| {
                possible_edges
                    .iter()
                    .zip(flags)
                    .filter_map(|(&edge, include)| include.then_some(edge))
                    .collect::<Vec<_>>()
            });
        (
            Just(tasks),
            edge_strat,
            prop_oneof![1 => Just(true), 7 => Just(false)],
            1u8..16u8,
            proptest::collection::vec(0..PLAN_FILE_CANDIDATES.len(), 0..=5),
            0u8..16u8,
            any::<bool>(),
            0u8..3u8,
            any::<bool>(),
        )
            .prop_map(
                |(
                    tasks,
                    edges,
                    trigger_rediscover,
                    changed_pkg_mask,
                    changed_file_indices,
                    watched_pkg_mask,
                    task_inputs,
                    lockfile_choice,
                    with_cargo_watch_spec,
                )| GeneratedPlanCase {
                    tasks,
                    edges,
                    trigger_rediscover,
                    changed_pkg_mask,
                    changed_file_indices,
                    watched_pkg_mask,
                    task_inputs,
                    lockfile_choice,
                    with_cargo_watch_spec,
                },
            )
    })
}

fn verify_plan_case(fixture: &PlanFixture, case: GeneratedPlanCase) -> Result<(), TestCaseError> {
    let mut engine: TaskGraph<Building> = TaskGraph::new();
    let task_ids: Vec<TaskId<'static>> = case
        .tasks
        .iter()
        .enumerate()
        .map(|(idx, task)| {
            let name = format!("t{idx}");
            TaskId::new(PLAN_PKGS[task.pkg_idx], &name).into_owned()
        })
        .collect();

    for (id, task) in task_ids.iter().zip(&case.tasks) {
        engine.get_index(id);
        engine.add_definition(
            id.clone(),
            TaskDefinition {
                persistent: task.persistent,
                interruptible: task.interruptible,
                cache: task.cache,
                inputs: TaskInputs::new(vec![PLAN_INPUTS[task.input_idx].into()]),
                ..Default::default()
            },
        );
    }
    for &(dependent, dependency) in &case.edges {
        let dep_from = engine.get_index(&task_ids[dependent]);
        let dep_to = engine.get_index(&task_ids[dependency]);
        engine.task_graph_mut().add_edge(dep_from, dep_to, ());
    }
    let engine = engine.seal();

    let changed_packages: HashSet<PackageName> = (0..PLAN_PKGS.len())
        .filter(|bit| (case.changed_pkg_mask & (1 << bit)) != 0)
        .map(|idx| PackageName::from(PLAN_PKGS[idx]))
        .collect();
    let changed_files: HashSet<AnchoredSystemPathBuf> = case
        .changed_file_indices
        .iter()
        .map(|&idx| {
            let components: Vec<&str> = PLAN_FILE_CANDIDATES[idx].split('/').collect();
            fixture
                .root
                .anchor(fixture.root.join_components(&components))
                .unwrap()
        })
        .collect();
    let watched_packages: HashSet<PackageName> = (0..PLAN_PKGS.len())
        .filter(|bit| (case.watched_pkg_mask & (1 << bit)) != 0)
        .map(|idx| PackageName::from(PLAN_PKGS[idx]))
        .collect();

    let lockfile_name = match case.lockfile_choice {
        0 => None,
        1 => Some("package-lock.json"),
        _ => Some("yarn.lock"),
    };
    let watch_spec = if case.with_cargo_watch_spec {
        WatchSpec {
            definition_paths: vec!["Cargo.lock".into()],
            definition_file_names: vec!["Cargo.toml".into()],
            ..Default::default()
        }
    } else {
        WatchSpec::default()
    };

    let trigger = if case.trigger_rediscover {
        RunTrigger::Rediscover
    } else {
        RunTrigger::Partial {
            packages: changed_packages.clone(),
            changed_files: changed_files.clone(),
        }
    };
    let selection = WatchTaskSelection {
        engine: &engine,
        graph: &fixture.graph,
        repo_root: &fixture.root,
        global_deps: &[],
        task_inputs: case.task_inputs,
    };

    let actual = plan_rerun(
        trigger,
        &selection,
        &watched_packages,
        lockfile_name,
        &watch_spec,
    );

    if case.trigger_rediscover {
        prop_assert_eq!(actual, RerunPlan::Rediscover);
        return Ok(());
    }

    let RerunPlan::Partial {
        stoppable_ids,
        entrypoint_packages,
        changed_files: plan_changed_files,
        invalidate_package_graph,
    } = actual
    else {
        prop_assert!(false, "partial trigger must produce partial plan");
        return Ok(());
    };

    prop_assert_eq!(&plan_changed_files, &changed_files);

    // Independent oracle for package graph invalidation.
    let expected_invalidate = changed_files.iter().any(|path| {
        let unix = path.to_unix();
        let name = path.as_path().file_name().and_then(|n| n.to_str());
        matches!(
            name,
            Some("package.json") | Some("package.jsonc") | Some("pnpm-workspace.yaml")
        ) || lockfile_name == Some(unix.as_str())
            || (case.with_cargo_watch_spec
                && (unix.as_str() == "Cargo.lock" || name == Some("Cargo.toml")))
    });
    prop_assert_eq!(invalidate_package_graph, expected_invalidate);

    // Build raw adjacency lists:
    // `dependents_of[v]` contains `u` where `u` depends on `v` (`(u, v)` edge).
    // `dependencies_of[u]` contains `v` where `u` depends on `v`.
    let n = case.tasks.len();
    let mut dependents_of: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut dependencies_of: Vec<Vec<usize>> = vec![Vec::new(); n];
    for &(u, v) in &case.edges {
        dependents_of[v].push(u);
        dependencies_of[u].push(v);
    }

    let is_non_interruptible_persistent =
        |idx: usize| case.tasks[idx].persistent && !case.tasks[idx].interruptible;

    let (expected_stoppable_indices, expected_package_indices): (HashSet<usize>, HashSet<usize>) =
        if case.task_inputs && !changed_files.is_empty() {
            let existing_files: HashSet<String> = changed_files
                .iter()
                .map(|p| p.to_unix().to_string())
                .filter(|p| !p.ends_with("deleted.txt"))
                .collect();

            let is_global = existing_files
                .iter()
                .any(|f| f == "turbo.json" || f == "package-lock.json");

            let mut direct: HashSet<usize> = HashSet::new();
            if is_global {
                direct.extend(0..n);
            } else {
                for (idx, task) in case.tasks.iter().enumerate() {
                    let pkg = PLAN_PKGS[task.pkg_idx];
                    let expected_input = format!("packages/{pkg}/{}", PLAN_INPUTS[task.input_idx]);
                    let pkg_manifest = format!("packages/{pkg}/package.json");
                    if existing_files.contains(expected_input.as_str())
                        || existing_files.contains(pkg_manifest.as_str())
                    {
                        direct.insert(idx);
                    }
                }
            }

            // Expand upward to all transitive dependents.
            let mut closure = direct.clone();
            let mut queue: VecDeque<usize> = direct.into_iter().collect();
            while let Some(node) = queue.pop_front() {
                for &dependent in &dependents_of[node] {
                    if closure.insert(dependent) {
                        queue.push_back(dependent);
                    }
                }
            }

            // Expand downward only through cacheable dependencies.
            let mut dep_queue: VecDeque<usize> = closure.iter().copied().collect();
            while let Some(node) = dep_queue.pop_front() {
                for &dependency in &dependencies_of[node] {
                    if case.tasks[dependency].cache && closure.insert(dependency) {
                        dep_queue.push_back(dependency);
                    }
                }
            }

            // Watch task-input execution omits persistent non-interruptible tasks.
            let executable: HashSet<usize> = closure
                .into_iter()
                .filter(|&idx| !is_non_interruptible_persistent(idx))
                .collect();
            (executable.clone(), executable)
        } else {
            let mut impacted: HashSet<usize> = case
                .tasks
                .iter()
                .enumerate()
                .filter(|(_, task)| {
                    changed_packages.contains(&PackageName::from(PLAN_PKGS[task.pkg_idx]))
                })
                .map(|(idx, _)| idx)
                .collect();
            let mut queue: VecDeque<usize> = impacted.iter().copied().collect();
            while let Some(node) = queue.pop_front() {
                for &dependent in &dependents_of[node] {
                    if impacted.insert(dependent) {
                        queue.push_back(dependent);
                    }
                }
            }
            let stoppable: HashSet<usize> = impacted
                .iter()
                .copied()
                .filter(|&idx| !is_non_interruptible_persistent(idx))
                .collect();
            (stoppable, impacted)
        };

    let actual_stoppable: HashSet<TaskId<'static>> = stoppable_ids.into_iter().collect();
    let expected_stoppable: HashSet<TaskId<'static>> = expected_stoppable_indices
        .iter()
        .map(|&idx| task_ids[idx].clone())
        .collect();
    prop_assert_eq!(&actual_stoppable, &expected_stoppable);

    // Explicitly assert persistent task invariants.
    for (idx, task) in case.tasks.iter().enumerate() {
        if task.persistent && !task.interruptible {
            prop_assert!(
                !actual_stoppable.contains(&task_ids[idx]),
                "non-interruptible persistent task {} must never be stopped",
                task_ids[idx]
            );
        }
    }

    let expected_entrypoints: HashSet<PackageName> = expected_package_indices
        .iter()
        .map(|&idx| PackageName::from(PLAN_PKGS[case.tasks[idx].pkg_idx]))
        .filter(|pkg| watched_packages.contains(pkg))
        .collect();
    prop_assert_eq!(&entrypoint_packages, &expected_entrypoints);
    prop_assert!(entrypoint_packages.is_subset(&watched_packages));

    Ok(())
}

#[test]
fn plan_rerun_enforces_persistent_task_and_invalidation_rules() {
    let fixture = PlanFixture::new();
    let mut runner = TestRunner::new(proptest_config(DEFAULT_PLAN_CASES));
    runner
        .run(&plan_case_strategy(), |case| {
            verify_plan_case(&fixture, case)
        })
        .unwrap();
}

#[test]
#[ignore = "extended rerun plan exploration"]
fn plan_rerun_extended_exploration() {
    let fixture = PlanFixture::new();
    let mut runner = TestRunner::new(proptest_config(EXTENDED_PLAN_CASES));
    runner
        .run(&plan_case_strategy(), |case| {
            verify_plan_case(&fixture, case)
        })
        .unwrap();
}
