use std::{collections::HashSet, time::Duration};

use turbopath::{AbsoluteSystemPath, AnchoredSystemPathBuf};
use turborepo_repository::package_graph::{PackageGraph, PackageName};
use turborepo_repository_watcher::PackageChangeEvent;
use turborepo_task_graph::TaskNode;
use turborepo_task_id::TaskId;

const QUIET_WINDOW: Duration = Duration::from_millis(200);
const MAX_COALESCE_WINDOW: Duration = Duration::from_secs(1);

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

    use proptest::prelude::*;
    use turbopath::AnchoredSystemPathBuf;
    use turborepo_repository::package_graph::PackageName;
    use turborepo_repository_watcher::PackageChangeEvent;

    use super::{
        MAX_COALESCE_WINDOW, PendingChanges, QUIET_WINDOW, RunTrigger, ShutdownTrigger,
        WatchAction, WatchState,
    };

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

    proptest! {
        #![proptest_config(ProptestConfig {
            cases: 128,
            ..ProptestConfig::default()
        })]

        #[test]
        fn watch_state_never_drops_edits_or_overlaps_runs(
            steps in proptest::collection::vec(step_strategy(), 1..40)
        ) {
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
            let mut expected_shutdown: Option<ShutdownTrigger> = None;

            let mut unserved_packages: HashSet<PackageName> = HashSet::new();
            let mut unserved_files: HashSet<AnchoredSystemPathBuf> = HashSet::new();
            let mut unserved_rediscover = false;
            let mut first_unserved_at: Option<Duration> = None;
            let mut last_unserved_at: Option<Duration> = None;

            for step in steps {
                match step {
                    Step::Package { pkg_idx, file_idx } => {
                        let pkg = PackageName::from(PKGS[pkg_idx]);
                        let path = AnchoredSystemPathBuf::try_from(FILES[file_idx]).unwrap();
                        state.on_event(
                            PackageChangeEvent::Package {
                                name: pkg.clone(),
                                changed_files: Arc::new(HashSet::from([path.clone()])),
                            },
                            now,
                        );
                        if !unserved_rediscover {
                            unserved_packages.insert(pkg);
                            unserved_files.insert(path);
                            first_unserved_at.get_or_insert(now);
                            last_unserved_at = Some(now);
                        }
                    }
                    Step::Rediscover => {
                        state.on_event(PackageChangeEvent::Rediscover, now);
                        unserved_rediscover = true;
                        unserved_packages.clear();
                        unserved_files.clear();
                        first_unserved_at = None;
                        last_unserved_at = None;
                    }
                    Step::Lagged => {
                        state.on_lagged();
                        unserved_rediscover = true;
                        unserved_packages.clear();
                        unserved_files.clear();
                        first_unserved_at = None;
                        last_unserved_at = None;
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
                        expected_shutdown.get_or_insert(trigger);
                    }
                }

                let action = state.next_action(now);
                match expected_shutdown {
                    Some(trigger) => {
                        prop_assert_eq!(action, WatchAction::Shutdown(trigger));
                    }
                    None if active => {
                        prop_assert_eq!(action, WatchAction::WaitForRunOrEvent);
                    }
                    None => {
                        if unserved_rediscover {
                            prop_assert_eq!(
                                action,
                                WatchAction::StartRun(RunTrigger::Rediscover)
                            );
                            active = true;
                            unserved_rediscover = false;
                        } else if !unserved_packages.is_empty() {
                            let expected_deadline = (last_unserved_at.unwrap() + QUIET_WINDOW)
                                .min(first_unserved_at.unwrap() + MAX_COALESCE_WINDOW);
                            if now >= expected_deadline {
                                prop_assert_eq!(
                                    action,
                                    WatchAction::StartRun(RunTrigger::Partial {
                                        packages: std::mem::take(&mut unserved_packages),
                                        changed_files: std::mem::take(&mut unserved_files),
                                    })
                                );
                                active = true;
                                first_unserved_at = None;
                                last_unserved_at = None;
                            } else {
                                prop_assert_eq!(action, WatchAction::WaitUntil(expected_deadline));
                            }
                        } else {
                            prop_assert_eq!(action, WatchAction::WaitForEvent);
                        }
                    }
                }

                if let PendingChanges::Partial { packages, .. } = state.pending() {
                    prop_assert!(!packages.is_empty());
                }
            }

            if expected_shutdown.is_none() {
                if active {
                    state.on_run_completed();
                }
                now += MAX_COALESCE_WINDOW;
                let final_action = state.next_action(now);
                if unserved_rediscover {
                    prop_assert_eq!(final_action, WatchAction::StartRun(RunTrigger::Rediscover));
                } else if !unserved_packages.is_empty() {
                    prop_assert_eq!(
                        final_action,
                        WatchAction::StartRun(RunTrigger::Partial {
                            packages: unserved_packages,
                            changed_files: unserved_files,
                        })
                    );
                } else {
                    prop_assert_eq!(final_action, WatchAction::WaitForEvent);
                }
                prop_assert!(state.pending().is_idle());
            }
        }
    }
}
