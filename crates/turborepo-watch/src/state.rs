use std::{collections::HashSet, time::Duration};

use turbopath::{AbsoluteSystemPath, AnchoredSystemPathBuf};
use turborepo_repository::package_graph::{PackageGraph, PackageName};
use turborepo_repository_watcher::PackageChangeEvent;
use turborepo_task_graph::TaskNode;
use turborepo_task_id::TaskId;

pub(crate) const QUIET_WINDOW: Duration = Duration::from_millis(200);
pub(crate) const MAX_COALESCE_WINDOW: Duration = Duration::from_secs(1);

#[derive(Debug, Default, Clone, PartialEq, Eq)]
enum PendingChanges {
    #[default]
    Idle,
    Partial {
        packages: HashSet<PackageName>,
        changed_files: HashSet<AnchoredSystemPathBuf>,
        first_event_at: Duration,
        last_event_at: Duration,
    },
    Rediscover,
}

impl PendingChanges {
    #[cfg(test)]
    fn is_idle(&self) -> bool {
        matches!(self, Self::Idle)
    }

    fn record_event(&mut self, event: PackageChangeEvent, now: Duration) {
        match event {
            PackageChangeEvent::Package {
                name,
                changed_files: files,
            } => match self {
                Self::Idle => {
                    let mut packages = HashSet::new();
                    packages.insert(name);
                    *self = Self::Partial {
                        packages,
                        changed_files: files.iter().cloned().collect(),
                        first_event_at: now,
                        last_event_at: now,
                    };
                }
                Self::Partial {
                    packages,
                    changed_files,
                    last_event_at,
                    ..
                } => {
                    packages.insert(name);
                    changed_files.extend(files.iter().cloned());
                    *last_event_at = (*last_event_at).max(now);
                }
                Self::Rediscover => {}
            },
            PackageChangeEvent::Rediscover => {
                *self = Self::Rediscover;
            }
        }
    }

    fn mark_rediscover(&mut self) {
        *self = Self::Rediscover;
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RunTrigger {
    Rediscover,
    Partial {
        packages: HashSet<PackageName>,
        changed_files: HashSet<AnchoredSystemPathBuf>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ShutdownTrigger {
    Signal,
    ChannelClosed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RunPhase {
    Idle,
    Running,
}

#[must_use]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum WatchAction {
    WaitForEvent,
    WaitUntil(Duration),
    StartRun(RunTrigger),
    WaitForRunOrEvent,
    Shutdown(ShutdownTrigger),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WatchState {
    pending: PendingChanges,
    run_phase: RunPhase,
    shutdown: Option<ShutdownTrigger>,
}

impl WatchState {
    pub(crate) fn new() -> Self {
        Self {
            pending: PendingChanges::Idle,
            run_phase: RunPhase::Idle,
            shutdown: None,
        }
    }

    pub(crate) fn on_event(&mut self, event: PackageChangeEvent, now: Duration) {
        self.pending.record_event(event, now);
    }

    pub(crate) fn on_lagged(&mut self) {
        self.pending.mark_rediscover();
    }

    pub(crate) fn on_run_completed(&mut self) {
        debug_assert_eq!(self.run_phase, RunPhase::Running);
        self.run_phase = RunPhase::Idle;
    }

    pub(crate) fn on_shutdown(&mut self, trigger: ShutdownTrigger) {
        if self.shutdown.is_none() {
            self.shutdown = Some(trigger);
        }
    }

    pub(crate) fn is_run_active(&self) -> bool {
        self.run_phase == RunPhase::Running
    }

    pub(crate) fn is_shutdown(&self) -> bool {
        self.shutdown.is_some()
    }

    #[cfg(test)]
    fn pending(&self) -> &PendingChanges {
        &self.pending
    }

    pub(crate) fn next_action(&mut self, now: Duration) -> WatchAction {
        if let Some(trigger) = self.shutdown {
            return WatchAction::Shutdown(trigger);
        }
        if self.run_phase == RunPhase::Running {
            return WatchAction::WaitForRunOrEvent;
        }
        match std::mem::take(&mut self.pending) {
            PendingChanges::Idle => WatchAction::WaitForEvent,
            PendingChanges::Rediscover => {
                self.run_phase = RunPhase::Running;
                WatchAction::StartRun(RunTrigger::Rediscover)
            }
            PendingChanges::Partial {
                packages,
                changed_files,
                first_event_at,
                last_event_at,
            } => {
                let deadline = last_event_at
                    .saturating_add(QUIET_WINDOW)
                    .min(first_event_at.saturating_add(MAX_COALESCE_WINDOW));
                if now >= deadline {
                    self.run_phase = RunPhase::Running;
                    WatchAction::StartRun(RunTrigger::Partial {
                        packages,
                        changed_files,
                    })
                } else {
                    self.pending = PendingChanges::Partial {
                        packages,
                        changed_files,
                        first_event_at,
                        last_event_at,
                    };
                    WatchAction::WaitUntil(deadline)
                }
            }
        }
    }
}

pub(crate) struct ImpactedTasks {
    pub(crate) packages: HashSet<PackageName>,
    pub(crate) stoppable_ids: Vec<TaskId<'static>>,
}

pub(crate) struct WatchTaskSelection<'a> {
    pub(crate) engine: &'a turborepo_task_filter::TaskGraph,
    pub(crate) graph: &'a PackageGraph,
    pub(crate) repo_root: &'a AbsoluteSystemPath,
    pub(crate) global_deps: &'a [String],
    pub(crate) task_inputs: bool,
}

impl WatchTaskSelection<'_> {
    pub(crate) fn impacted_by(
        &self,
        packages: &HashSet<PackageName>,
        changed_files: &HashSet<AnchoredSystemPathBuf>,
    ) -> ImpactedTasks {
        let task_ids: Vec<_> = if self.task_inputs && !changed_files.is_empty() {
            turborepo_task_filter::resolve_watch_task_filter(
                self.engine,
                self.graph,
                self.repo_root,
                changed_files,
                self.global_deps,
            )
            .execution_tasks
            .into_iter()
            .collect()
        } else {
            self.engine
                .tasks_impacted_by_packages(packages)
                .iter()
                .filter_map(|node| match node {
                    TaskNode::Task(id) => Some(id.clone()),
                    TaskNode::Root => None,
                })
                .collect()
        };

        let packages = task_ids
            .iter()
            .map(|id| PackageName::from(id.package()))
            .collect();
        let stoppable_ids = task_ids
            .into_iter()
            .filter(|id| {
                !self
                    .engine
                    .task_definition(id)
                    .is_some_and(|def| def.persistent && !def.interruptible)
            })
            .collect();
        ImpactedTasks {
            packages,
            stoppable_ids,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RerunPlan {
    Rediscover,
    Partial {
        stoppable_ids: Vec<TaskId<'static>>,
        entrypoint_packages: HashSet<PackageName>,
        changed_files: HashSet<AnchoredSystemPathBuf>,
        invalidate_package_graph: bool,
    },
}

pub(crate) fn plan_rerun(
    trigger: RunTrigger,
    selection: &WatchTaskSelection<'_>,
    watched_packages: &HashSet<PackageName>,
    lockfile_name: Option<&str>,
    watch_spec: &turborepo_repository::toolchain::WatchSpec,
) -> RerunPlan {
    match trigger {
        RunTrigger::Rediscover => RerunPlan::Rediscover,
        RunTrigger::Partial {
            packages,
            changed_files,
        } => {
            let impacted = selection.impacted_by(&packages, &changed_files);
            let entrypoint_packages = impacted
                .packages
                .into_iter()
                .filter(|pkg| watched_packages.contains(pkg))
                .collect();
            let invalidate_package_graph =
                package_graph_invalidated(&changed_files, lockfile_name, watch_spec);
            RerunPlan::Partial {
                stoppable_ids: impacted.stoppable_ids,
                entrypoint_packages,
                changed_files,
                invalidate_package_graph,
            }
        }
    }
}

pub(crate) fn package_graph_invalidated(
    changed_files: &HashSet<AnchoredSystemPathBuf>,
    lockfile_name: Option<&str>,
    watch_spec: &turborepo_repository::toolchain::WatchSpec,
) -> bool {
    changed_files.iter().any(|path| {
        let unix_path = path.to_unix();
        let file_name = path.as_path().file_name().and_then(|name| name.to_str());
        matches!(file_name, Some("package.json") | Some("package.jsonc"))
            || Some(unix_path.as_str()) == lockfile_name
            || file_name == Some("pnpm-workspace.yaml")
            || watch_spec
                .definition_paths
                .iter()
                .any(|definition| unix_path.as_str() == definition)
            || watch_spec
                .definition_file_names
                .iter()
                .any(|name| file_name == Some(name.as_str()))
    })
}

#[cfg(test)]
mod tests {
    use std::{collections::HashSet, sync::Arc, time::Duration};

    use proptest::{
        prelude::*,
        test_runner::{
            Config as ProptestConfig, FileFailurePersistence, TestRunner, contextualize_config,
        },
    };
    use turbopath::AnchoredSystemPathBuf;
    use turborepo_repository::package_graph::PackageName;
    use turborepo_repository_watcher::PackageChangeEvent;

    use super::{
        MAX_COALESCE_WINDOW, PendingChanges, QUIET_WINDOW, RunTrigger, ShutdownTrigger,
        WatchAction, WatchState,
    };

    const DEFAULT_STATE_CASES: u32 = 128;
    const EXTENDED_STATE_CASES: u32 = 2048;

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

    fn files(paths: &[&str]) -> HashSet<AnchoredSystemPathBuf> {
        paths
            .iter()
            .map(|path| AnchoredSystemPathBuf::try_from(*path).unwrap())
            .collect()
    }

    fn packages(names: &[&str]) -> HashSet<PackageName> {
        names.iter().copied().map(PackageName::from).collect()
    }

    fn package_event(name: &str, paths: &[&str]) -> PackageChangeEvent {
        PackageChangeEvent::Package {
            name: PackageName::from(name),
            changed_files: Arc::new(files(paths)),
        }
    }

    #[test]
    fn coalesces_five_edits_until_quiet_window() {
        let mut state = WatchState::new();
        let mut now = Duration::ZERO;
        assert_eq!(state.next_action(now), WatchAction::WaitForEvent);

        for edit in 0..5 {
            state.on_event(package_event("web", &[&format!("apps/web/{edit}.ts")]), now);
            assert_eq!(
                state.next_action(now),
                WatchAction::WaitUntil(now + QUIET_WINDOW)
            );
            now += Duration::from_millis(100);
        }

        assert_eq!(
            state.next_action(now),
            WatchAction::WaitUntil(Duration::from_millis(600))
        );
        now += Duration::from_millis(99);
        assert_eq!(
            state.next_action(now),
            WatchAction::WaitUntil(Duration::from_millis(600))
        );
        now += Duration::from_millis(1);
        assert_eq!(
            state.next_action(now),
            WatchAction::StartRun(RunTrigger::Partial {
                packages: packages(&["web"]),
                changed_files: files(&[
                    "apps/web/0.ts",
                    "apps/web/1.ts",
                    "apps/web/2.ts",
                    "apps/web/3.ts",
                    "apps/web/4.ts",
                ]),
            })
        );
        assert!(state.pending().is_idle());
        assert!(state.is_run_active());
    }

    #[test]
    fn flushes_continuous_edits_at_maximum_window() {
        let mut state = WatchState::new();
        let mut now = Duration::ZERO;

        for _ in 0..10 {
            state.on_event(package_event("web", &[]), now);
            assert!(matches!(state.next_action(now), WatchAction::WaitUntil(_)));
            now += Duration::from_millis(100);
        }
        assert_eq!(now, MAX_COALESCE_WINDOW);
        state.on_event(package_event("ui", &[]), now);
        assert_eq!(
            state.next_action(now),
            WatchAction::StartRun(RunTrigger::Partial {
                packages: packages(&["web", "ui"]),
                changed_files: HashSet::new(),
            })
        );
    }

    #[test]
    fn rediscover_is_immediate_and_supersedes_partial_edits() {
        let mut state = WatchState::new();
        state.on_event(PackageChangeEvent::Rediscover, Duration::ZERO);
        assert_eq!(
            state.next_action(Duration::ZERO),
            WatchAction::StartRun(RunTrigger::Rediscover)
        );
        state.on_run_completed();

        let t0 = Duration::from_millis(50);
        state.on_event(package_event("web", &["apps/web/a.ts"]), t0);
        assert_eq!(
            state.next_action(t0),
            WatchAction::WaitUntil(t0 + QUIET_WINDOW)
        );

        let t1 = Duration::from_millis(150);
        state.on_event(PackageChangeEvent::Rediscover, t1);
        state.on_event(package_event("py-app", &["apps/py/main.py"]), t1);
        assert_eq!(
            state.next_action(t1),
            WatchAction::StartRun(RunTrigger::Rediscover)
        );
        assert!(state.pending().is_idle());
    }

    #[test]
    fn unions_packages_and_files_and_starts_fresh_batch_after_completion() {
        let mut state = WatchState::new();
        for (pkg, paths) in [
            ("web", &["apps/web/a.ts"][..]),
            ("ui", &["packages/ui/b.ts"][..]),
            ("web", &["apps/web/a.ts", "apps/web/c.ts"][..]),
        ] {
            state.on_event(package_event(pkg, paths), Duration::ZERO);
        }
        assert_eq!(
            state.next_action(QUIET_WINDOW),
            WatchAction::StartRun(RunTrigger::Partial {
                packages: packages(&["web", "ui"]),
                changed_files: files(&["apps/web/a.ts", "apps/web/c.ts", "packages/ui/b.ts"]),
            })
        );
        state.on_run_completed();

        let t1 = Duration::from_millis(500);
        state.on_event(package_event("web", &["apps/web/a.ts"]), t1);
        state.on_event(package_event("ui", &["packages/ui/d.ts"]), t1);
        assert_eq!(
            state.next_action(t1 + QUIET_WINDOW),
            WatchAction::StartRun(RunTrigger::Partial {
                packages: packages(&["web", "ui"]),
                changed_files: files(&["apps/web/a.ts", "packages/ui/d.ts"]),
            })
        );
        assert!(state.pending().is_idle());
    }

    #[test]
    fn edits_during_active_run_are_retained_until_completion() {
        let mut state = WatchState::new();
        state.on_event(PackageChangeEvent::Rediscover, Duration::ZERO);
        assert_eq!(
            state.next_action(Duration::ZERO),
            WatchAction::StartRun(RunTrigger::Rediscover)
        );

        state.on_event(
            package_event("web", &["apps/web/1.ts"]),
            Duration::from_millis(50),
        );
        assert_eq!(
            state.next_action(Duration::from_millis(50)),
            WatchAction::WaitForRunOrEvent
        );
        assert_eq!(
            state.next_action(Duration::from_millis(500)),
            WatchAction::WaitForRunOrEvent
        );

        state.on_run_completed();
        assert_eq!(
            state.next_action(Duration::from_millis(500)),
            WatchAction::StartRun(RunTrigger::Partial {
                packages: packages(&["web"]),
                changed_files: files(&["apps/web/1.ts"]),
            })
        );

        state.on_event(
            package_event("ui", &["packages/ui/1.ts"]),
            Duration::from_millis(550),
        );
        state.on_run_completed();
        assert_eq!(
            state.next_action(Duration::from_millis(600)),
            WatchAction::WaitUntil(Duration::from_millis(750))
        );
        state.on_event(
            package_event("ui", &["packages/ui/2.ts"]),
            Duration::from_millis(620),
        );
        assert_eq!(
            state.next_action(Duration::from_millis(620)),
            WatchAction::WaitUntil(Duration::from_millis(820))
        );
        assert_eq!(
            state.next_action(Duration::from_millis(820)),
            WatchAction::StartRun(RunTrigger::Partial {
                packages: packages(&["ui"]),
                changed_files: files(&["packages/ui/1.ts", "packages/ui/2.ts"]),
            })
        );
    }

    #[test]
    fn lagged_event_during_run_triggers_immediate_rediscovery_on_completion() {
        let mut state = WatchState::new();
        state.on_event(package_event("web", &["apps/web/a.ts"]), Duration::ZERO);
        assert!(matches!(
            state.next_action(QUIET_WINDOW),
            WatchAction::StartRun(RunTrigger::Partial { .. })
        ));

        state.on_event(
            package_event("ui", &["packages/ui/b.ts"]),
            Duration::from_millis(250),
        );
        state.on_lagged();
        assert_eq!(
            state.next_action(Duration::from_millis(250)),
            WatchAction::WaitForRunOrEvent
        );

        state.on_run_completed();
        assert_eq!(
            state.next_action(Duration::from_millis(250)),
            WatchAction::StartRun(RunTrigger::Rediscover)
        );
    }

    #[test]
    fn shutdown_preempts_pending_and_active_work() {
        let mut state = WatchState::new();
        state.on_event(PackageChangeEvent::Rediscover, Duration::ZERO);
        state.on_shutdown(ShutdownTrigger::Signal);
        assert_eq!(
            state.next_action(Duration::ZERO),
            WatchAction::Shutdown(ShutdownTrigger::Signal)
        );
        state.on_shutdown(ShutdownTrigger::ChannelClosed);
        assert_eq!(
            state.next_action(Duration::from_secs(5)),
            WatchAction::Shutdown(ShutdownTrigger::Signal)
        );
    }

    #[derive(Debug, Clone)]
    enum Step {
        Package { pkg_idx: usize, file_idx: usize },
        Rediscover,
        Lagged,
        AdvanceMs(u64),
        CompleteRun,
        Shutdown(ShutdownTrigger),
    }

    fn step_strategy() -> impl Strategy<Value = Step> {
        prop_oneof![
            4 => (0usize..4, 0usize..6).prop_map(|(pkg_idx, file_idx)| Step::Package {
                pkg_idx,
                file_idx,
            }),
            1 => Just(Step::Rediscover),
            1 => Just(Step::Lagged),
            4 => prop_oneof![
                Just(0u64),
                Just(50u64),
                Just(100u64),
                Just(199u64),
                Just(200u64),
                Just(500u64),
                Just(1000u64),
            ]
            .prop_map(Step::AdvanceMs),
            3 => Just(Step::CompleteRun),
            1 => prop_oneof![
                Just(ShutdownTrigger::Signal),
                Just(ShutdownTrigger::ChannelClosed),
            ]
            .prop_map(Step::Shutdown),
        ]
    }

    #[derive(Debug, Clone)]
    enum RecordedInput {
        Package {
            at: Duration,
            pkg: PackageName,
            file: AnchoredSystemPathBuf,
        },
        Rediscover {
            at: Duration,
        },
        Lagged {
            at: Duration,
        },
    }

    impl RecordedInput {
        fn at(&self) -> Duration {
            match self {
                Self::Package { at, .. } | Self::Rediscover { at } | Self::Lagged { at } => *at,
            }
        }
    }

    #[derive(Debug, Clone)]
    struct RecordedRun {
        started_at: Duration,
        batch_start: usize,
        served_up_to: usize,
        trigger: RunTrigger,
    }

    fn expected_trigger_for_batch(unserved: &[RecordedInput]) -> Option<RunTrigger> {
        if unserved.is_empty() {
            return None;
        }
        let has_rediscover = unserved.iter().any(|input| {
            matches!(
                input,
                RecordedInput::Rediscover { .. } | RecordedInput::Lagged { .. }
            )
        });
        if has_rediscover {
            Some(RunTrigger::Rediscover)
        } else {
            let packages = unserved
                .iter()
                .filter_map(|input| match input {
                    RecordedInput::Package { pkg, .. } => Some(pkg.clone()),
                    _ => None,
                })
                .collect();
            let changed_files = unserved
                .iter()
                .filter_map(|input| match input {
                    RecordedInput::Package { file, .. } => Some(file.clone()),
                    _ => None,
                })
                .collect();
            Some(RunTrigger::Partial {
                packages,
                changed_files,
            })
        }
    }

    fn verify_watch_state_sequence(steps: Vec<Step>) -> Result<(), TestCaseError> {
        const PKGS: [&str; 4] = ["web", "ui", "api", "docs"];
        const FILES: [&str; 6] = [
            "packages/web/a.ts",
            "packages/web/b.ts",
            "packages/ui/c.ts",
            "packages/api/d.ts",
            "packages/docs/e.md",
            "package.json",
        ];

        let mut state = WatchState::new();
        let mut now = Duration::ZERO;
        let mut active = false;
        let mut first_shutdown: Option<ShutdownTrigger> = None;
        let mut inputs: Vec<RecordedInput> = Vec::new();
        let mut runs: Vec<RecordedRun> = Vec::new();
        let mut batch_start_idx: usize = 0;

        for step in steps {
            match step {
                Step::Package { pkg_idx, file_idx } => {
                    let pkg = PackageName::from(PKGS[pkg_idx]);
                    let file = AnchoredSystemPathBuf::try_from(FILES[file_idx]).unwrap();
                    state.on_event(
                        PackageChangeEvent::Package {
                            name: pkg.clone(),
                            changed_files: Arc::new(HashSet::from([file.clone()])),
                        },
                        now,
                    );
                    if first_shutdown.is_none() {
                        inputs.push(RecordedInput::Package { at: now, pkg, file });
                    }
                }
                Step::Rediscover => {
                    state.on_event(PackageChangeEvent::Rediscover, now);
                    if first_shutdown.is_none() {
                        inputs.push(RecordedInput::Rediscover { at: now });
                    }
                }
                Step::Lagged => {
                    state.on_lagged();
                    if first_shutdown.is_none() {
                        inputs.push(RecordedInput::Lagged { at: now });
                    }
                }
                Step::AdvanceMs(ms) => {
                    now += Duration::from_millis(ms);
                }
                Step::CompleteRun => {
                    if active {
                        state.on_run_completed();
                        active = false;
                    }
                }
                Step::Shutdown(trigger) => {
                    state.on_shutdown(trigger);
                    first_shutdown.get_or_insert(trigger);
                }
            }

            let action = state.next_action(now);
            let unserved = &inputs[batch_start_idx..];

            if let Some(expected_trigger) = first_shutdown {
                prop_assert_eq!(action, WatchAction::Shutdown(expected_trigger));
                continue;
            }

            if active {
                prop_assert_eq!(action, WatchAction::WaitForRunOrEvent);
            } else {
                match expected_trigger_for_batch(unserved) {
                    None => {
                        prop_assert_eq!(action, WatchAction::WaitForEvent);
                    }
                    Some(RunTrigger::Rediscover) => {
                        prop_assert_eq!(action, WatchAction::StartRun(RunTrigger::Rediscover));
                        runs.push(RecordedRun {
                            started_at: now,
                            batch_start: batch_start_idx,
                            served_up_to: inputs.len(),
                            trigger: RunTrigger::Rediscover,
                        });
                        batch_start_idx = inputs.len();
                        active = true;
                    }
                    Some(expected_trigger @ RunTrigger::Partial { .. }) => {
                        let first_at = unserved.iter().map(RecordedInput::at).min().unwrap();
                        let last_at = unserved.iter().map(RecordedInput::at).max().unwrap();
                        let deadline = (last_at + QUIET_WINDOW).min(first_at + MAX_COALESCE_WINDOW);
                        if now >= deadline {
                            prop_assert_eq!(
                                action,
                                WatchAction::StartRun(expected_trigger.clone())
                            );
                            runs.push(RecordedRun {
                                started_at: now,
                                batch_start: batch_start_idx,
                                served_up_to: inputs.len(),
                                trigger: expected_trigger,
                            });
                            batch_start_idx = inputs.len();
                            active = true;
                        } else {
                            prop_assert_eq!(action, WatchAction::WaitUntil(deadline));
                            prop_assert!(deadline > now);
                        }
                    }
                }
            }

            if let PendingChanges::Partial { packages, .. } = state.pending() {
                prop_assert!(!packages.is_empty());
            }
        }

        if first_shutdown.is_none() {
            if active {
                state.on_run_completed();
            }
            now += MAX_COALESCE_WINDOW;
            let unserved = &inputs[batch_start_idx..];
            let final_action = state.next_action(now);
            match expected_trigger_for_batch(unserved) {
                None => {
                    prop_assert_eq!(
                        final_action,
                        WatchAction::WaitForEvent,
                        "spurious final action when no unserved inputs remain"
                    );
                }
                Some(expected_trigger) => {
                    prop_assert_eq!(
                        final_action,
                        WatchAction::StartRun(expected_trigger.clone()),
                        "final drain trigger did not match unserved input batch"
                    );
                    runs.push(RecordedRun {
                        started_at: now,
                        batch_start: batch_start_idx,
                        served_up_to: inputs.len(),
                        trigger: expected_trigger,
                    });
                    batch_start_idx = inputs.len();
                }
            }
            prop_assert_eq!(batch_start_idx, inputs.len());
            prop_assert!(state.pending().is_idle());

            // Independent end-to-end coverage oracle over the raw input log, using
            // event order so an earlier run at the same timestamp cannot mask a later edit.
            for (idx, input) in inputs.iter().enumerate() {
                match input {
                    RecordedInput::Package { at, pkg, file } => {
                        let covered = runs.iter().any(|run| {
                            run.batch_start <= idx
                                && idx < run.served_up_to
                                && run.started_at >= *at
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
                            "package edit ({pkg}, {file}) at idx {idx} ({at:?}) was lost; \
                             runs={runs:?}"
                        );
                    }
                    RecordedInput::Rediscover { at } | RecordedInput::Lagged { at } => {
                        let covered = runs.iter().any(|run| {
                            run.batch_start <= idx
                                && idx < run.served_up_to
                                && run.started_at >= *at
                                && matches!(run.trigger, RunTrigger::Rediscover)
                        });
                        prop_assert!(
                            covered,
                            "rediscovery/lag at idx {idx} ({at:?}) was lost; runs={runs:?}"
                        );
                    }
                }
            }
        }
        Ok(())
    }

    #[test]
    fn watch_state_never_drops_edits_or_overlaps_runs() {
        let mut runner = TestRunner::new(proptest_config(DEFAULT_STATE_CASES));
        runner
            .run(
                &proptest::collection::vec(step_strategy(), 1..40),
                verify_watch_state_sequence,
            )
            .unwrap();
    }

    #[test]
    #[ignore = "extended watch state exploration"]
    fn watch_state_extended_history_invariants() {
        let mut runner = TestRunner::new(proptest_config(EXTENDED_STATE_CASES));
        runner
            .run(
                &proptest::collection::vec(step_strategy(), 1..60),
                verify_watch_state_sequence,
            )
            .unwrap();
    }
}
