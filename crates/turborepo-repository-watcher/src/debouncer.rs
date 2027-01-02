use std::{
    fmt::Debug,
    sync::{Arc, Mutex},
    time::Duration,
};

use tokio::{select, sync, time::Instant};
use tracing::trace;

pub(crate) struct Debouncer {
    bump: sync::Notify,
    serial: Mutex<Option<usize>>,
    timeout: Duration,
}

const DEFAULT_DEBOUNCE_TIMEOUT: Duration = Duration::from_millis(10);

impl Default for Debouncer {
    fn default() -> Self {
        Self::new(DEFAULT_DEBOUNCE_TIMEOUT)
    }
}

impl Debug for Debouncer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let serial = {
            self.serial
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
        };
        f.debug_struct("Debouncer")
            .field("is_pending", &serial.is_some())
            .field("timeout", &self.timeout)
            .finish()
    }
}

impl Debouncer {
    pub(crate) fn new(timeout: Duration) -> Self {
        let bump = sync::Notify::new();
        let serial = Mutex::new(Some(0));
        Self {
            bump,
            serial,
            timeout,
        }
    }

    pub(crate) fn bump(&self) -> bool {
        let mut serial = self
            .serial
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match *serial {
            None => false,
            Some(previous) => {
                *serial = Some(previous + 1);
                self.bump.notify_one();
                true
            }
        }
    }

    pub(crate) async fn debounce(&self) {
        let mut serial = {
            let serial = self
                .serial
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let Some(serial) = *serial else {
                return;
            };
            serial
        };
        let mut deadline = Instant::now() + self.timeout;
        loop {
            let timeout = tokio::time::sleep_until(deadline);
            select! {
                _ = self.bump.notified() => {
                    trace!("debouncer notified");
                    let current_serial = {
                        let current_serial = self
                            .serial
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        let Some(current_serial) = *current_serial else {
                            return;
                        };
                        current_serial
                    };
                    if current_serial == serial {
                        continue;
                    } else {
                        serial = current_serial;
                        deadline = Instant::now() + self.timeout;
                    }
                }
                _ = timeout => {
                    let mut current_serial_opt = self
                        .serial
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    let Some(current_serial) = *current_serial_opt else {
                        return;
                    };
                    if current_serial == serial {
                        *current_serial_opt = None;
                        return;
                    } else {
                        serial = current_serial;
                        deadline = Instant::now() + self.timeout;
                    }
                }
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct RefreshVersion(pub(crate) usize);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RefreshCompletion {
    IgnoreStale,
    Publish,
    Rerun,
}

#[derive(Debug)]
pub(crate) enum PendingRefresh {
    Current {
        version: RefreshVersion,
        debouncer: Arc<Debouncer>,
    },
    RerunAfterCurrent {
        version: RefreshVersion,
    },
}

impl PendingRefresh {
    pub(crate) fn new(version: RefreshVersion, debouncer: Arc<Debouncer>) -> Self {
        Self::Current { version, debouncer }
    }

    pub(crate) fn version(&self) -> RefreshVersion {
        match self {
            Self::Current { version, .. } | Self::RerunAfterCurrent { version } => *version,
        }
    }

    #[cfg(test)]
    pub(crate) fn is_rerun_scheduled(&self) -> bool {
        matches!(self, Self::RerunAfterCurrent { .. })
    }

    pub(crate) fn invalidate(&mut self) {
        if let Self::Current { version, debouncer } = self
            && !debouncer.bump()
        {
            *self = Self::RerunAfterCurrent { version: *version };
        }
    }

    pub(crate) fn complete(&self, completed: RefreshVersion) -> RefreshCompletion {
        if completed != self.version() {
            return RefreshCompletion::IgnoreStale;
        }
        match self {
            Self::Current { .. } => RefreshCompletion::Publish,
            Self::RerunAfterCurrent { .. } => RefreshCompletion::Rerun,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{Arc, Mutex},
        time::{Duration, Instant},
    };

    use proptest::{
        prelude::*,
        test_runner::{
            Config as ProptestConfig, FileFailurePersistence, TestRunner, contextualize_config,
        },
    };
    use tokio::time::Instant as TokioInstant;

    use crate::debouncer::{
        DEFAULT_DEBOUNCE_TIMEOUT, Debouncer, PendingRefresh, RefreshCompletion, RefreshVersion,
    };

    const DEFAULT_REFRESH_CASES: u32 = 128;
    const EXTENDED_REFRESH_CASES: u32 = 2048;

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

    #[tokio::test]
    async fn test_debouncer() {
        let debouncer = Arc::new(Debouncer::new(Duration::from_millis(10)));
        let debouncer_copy = debouncer.clone();
        let handle = tokio::task::spawn(async move {
            debouncer_copy.debounce().await;
        });
        for _ in 0..10 {
            tokio::time::sleep(Duration::from_millis(2)).await;
            assert!(debouncer.bump());
        }
        let start = Instant::now();
        handle.await.unwrap();
        let end = Instant::now();
        assert!(end - start > Duration::from_millis(5));
        assert!(!debouncer.bump());
    }

    #[tokio::test]
    async fn pending_refresh_transition_matrix() {
        #[derive(Clone, Copy)]
        enum Phase {
            Debouncing,
            InFlight,
            RerunScheduled,
        }

        let current = RefreshVersion(7);
        let stale = RefreshVersion(6);

        for phase in [Phase::Debouncing, Phase::InFlight, Phase::RerunScheduled] {
            let mut refresh = match phase {
                Phase::Debouncing => {
                    PendingRefresh::new(current, Arc::new(Debouncer::new(Duration::from_secs(1))))
                }
                Phase::InFlight => {
                    let debouncer = Arc::new(Debouncer::new(Duration::ZERO));
                    debouncer.debounce().await;
                    PendingRefresh::new(current, debouncer)
                }
                Phase::RerunScheduled => PendingRefresh::RerunAfterCurrent { version: current },
            };

            assert_eq!(refresh.version(), current);
            assert_eq!(refresh.complete(stale), RefreshCompletion::IgnoreStale);
            assert_eq!(
                refresh.complete(current),
                match phase {
                    Phase::Debouncing | Phase::InFlight => RefreshCompletion::Publish,
                    Phase::RerunScheduled => RefreshCompletion::Rerun,
                }
            );

            refresh.invalidate();
            assert_eq!(refresh.version(), current);
            assert_eq!(
                refresh.is_rerun_scheduled(),
                !matches!(phase, Phase::Debouncing)
            );
            assert_eq!(refresh.complete(stale), RefreshCompletion::IgnoreStale);
            assert_eq!(
                refresh.complete(current),
                match phase {
                    Phase::Debouncing => RefreshCompletion::Publish,
                    Phase::InFlight | Phase::RerunScheduled => RefreshCompletion::Rerun,
                }
            );

            refresh.invalidate();
            assert_eq!(
                refresh.is_rerun_scheduled(),
                !matches!(phase, Phase::Debouncing)
            );
        }
    }

    #[derive(Debug, Clone)]
    enum RefreshStep {
        Invalidate,
        AdvanceMs(u64),
        CompleteCurrent,
        CompleteStale(usize),
        CompleteUnknownFuture,
    }

    fn refresh_step_strategy() -> impl Strategy<Value = RefreshStep> {
        prop_oneof![
            5 => Just(RefreshStep::Invalidate),
            5 => prop_oneof![Just(3u64), Just(6u64), Just(10u64), Just(15u64)]
                .prop_map(RefreshStep::AdvanceMs),
            4 => Just(RefreshStep::CompleteCurrent),
            3 => (0usize..8usize).prop_map(RefreshStep::CompleteStale),
            1 => Just(RefreshStep::CompleteUnknownFuture),
        ]
    }

    struct InFlightJob {
        version: RefreshVersion,
        debounce_done: Arc<std::sync::atomic::AtomicBool>,
        started_epoch: Arc<std::sync::atomic::AtomicUsize>,
        started_at: Arc<Mutex<Option<TokioInstant>>>,
        starts: Arc<std::sync::atomic::AtomicUsize>,
        expected_deadline: TokioInstant,
    }

    fn spawn_debounced_job(
        next_version: &mut usize,
        invalidation_epoch: &Arc<std::sync::atomic::AtomicUsize>,
    ) -> (PendingRefresh, InFlightJob) {
        let version = RefreshVersion(*next_version);
        *next_version += 1;
        let debouncer = Arc::new(Debouncer::default());
        let debouncer_copy = debouncer.clone();
        let debounce_done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let debounce_done_copy = debounce_done.clone();
        let started_epoch = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let started_epoch_copy = started_epoch.clone();
        let started_at = Arc::new(Mutex::new(None));
        let started_at_copy = started_at.clone();
        let starts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let starts_copy = starts.clone();
        let epoch_ref = invalidation_epoch.clone();
        let expected_deadline = TokioInstant::now() + DEFAULT_DEBOUNCE_TIMEOUT;
        tokio::spawn(async move {
            debouncer_copy.debounce().await;
            *started_at_copy.lock().unwrap() = Some(TokioInstant::now());
            starts_copy.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            started_epoch_copy.store(
                epoch_ref.load(std::sync::atomic::Ordering::SeqCst),
                std::sync::atomic::Ordering::SeqCst,
            );
            debounce_done_copy.store(true, std::sync::atomic::Ordering::SeqCst);
        });
        (
            PendingRefresh::new(version, debouncer),
            InFlightJob {
                version,
                debounce_done,
                started_epoch,
                started_at,
                starts,
                expected_deadline,
            },
        )
    }

    fn verify_pending_refresh_sequence(steps: Vec<RefreshStep>) -> Result<(), TestCaseError> {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .unwrap();

        rt.block_on(async move {
            let invalidation_epoch = Arc::new(AtomicUsize::new(1));
            let mut next_version: usize = 0;
            let (refresh, job) = spawn_debounced_job(&mut next_version, &invalidation_epoch);
            let mut active: Option<(PendingRefresh, InFlightJob)> = Some((refresh, job));
            let mut stale_versions: Vec<RefreshVersion> = Vec::new();
            let mut published_epoch: usize = 0;

            for _ in 0..4 {
                tokio::task::yield_now().await;
            }

            for step in steps {
                match step {
                    RefreshStep::Invalidate => {
                        invalidation_epoch.fetch_add(1, Ordering::SeqCst);
                        match active.as_mut() {
                            Some((refresh, job)) => {
                                let was_in_flight = job.debounce_done.load(Ordering::SeqCst);
                                refresh.invalidate();
                                if was_in_flight {
                                    prop_assert!(
                                        refresh.is_rerun_scheduled(),
                                        "invalidation after debounce elapsed must schedule rerun"
                                    );
                                } else {
                                    job.expected_deadline =
                                        TokioInstant::now() + DEFAULT_DEBOUNCE_TIMEOUT;
                                    prop_assert!(
                                        !refresh.is_rerun_scheduled(),
                                        "pre-start invalidation must extend debounce instead of \
                                         scheduling rerun"
                                    );
                                }
                                for _ in 0..4 {
                                    tokio::task::yield_now().await;
                                }
                                if !was_in_flight {
                                    prop_assert!(
                                        !job.debounce_done.load(Ordering::SeqCst),
                                        "pre-start invalidation must keep job debouncing"
                                    );
                                }
                            }
                            None => {
                                let (refresh, job) =
                                    spawn_debounced_job(&mut next_version, &invalidation_epoch);
                                active = Some((refresh, job));
                                for _ in 0..4 {
                                    tokio::task::yield_now().await;
                                }
                            }
                        }
                    }
                    RefreshStep::AdvanceMs(ms) => {
                        tokio::time::advance(Duration::from_millis(ms)).await;
                        for _ in 0..4 {
                            tokio::task::yield_now().await;
                        }
                        if let Some((_, job)) = active.as_ref() {
                            let now = TokioInstant::now();
                            if now < job.expected_deadline {
                                prop_assert!(
                                    !job.debounce_done.load(Ordering::SeqCst),
                                    "debounced job started early at {:?} before extended deadline \
                                     {:?}",
                                    *job.started_at.lock().unwrap(),
                                    job.expected_deadline
                                );
                            } else {
                                prop_assert!(
                                    job.debounce_done.load(Ordering::SeqCst),
                                    "debounced job did not start after extended deadline {:?} \
                                     elapsed at {:?}",
                                    job.expected_deadline,
                                    now
                                );
                                let started_at = job
                                    .started_at
                                    .lock()
                                    .unwrap()
                                    .expect("started job must record start time");
                                prop_assert!(
                                    started_at >= job.expected_deadline,
                                    "debounced job started at {:?} before extended deadline {:?}",
                                    started_at,
                                    job.expected_deadline
                                );
                                prop_assert_eq!(
                                    job.starts.load(Ordering::SeqCst),
                                    1,
                                    "debounced job must start exactly once"
                                );
                            }
                        }
                    }
                    RefreshStep::CompleteCurrent => {
                        let ready_to_complete = active
                            .as_ref()
                            .is_some_and(|(_, job)| job.debounce_done.load(Ordering::SeqCst));
                        if ready_to_complete {
                            let (refresh, job) = active.take().unwrap();
                            let latest_epoch = invalidation_epoch.load(Ordering::SeqCst);
                            let job_epoch = job.started_epoch.load(Ordering::SeqCst);
                            let completion = refresh.complete(job.version);
                            stale_versions.push(job.version);

                            if job_epoch < latest_epoch {
                                prop_assert_eq!(
                                    completion,
                                    RefreshCompletion::Rerun,
                                    "refresh started at epoch {} must rerun when latest epoch is \
                                     {}",
                                    job_epoch,
                                    latest_epoch
                                );
                                let (next_refresh, next_job) =
                                    spawn_debounced_job(&mut next_version, &invalidation_epoch);
                                active = Some((next_refresh, next_job));
                                for _ in 0..4 {
                                    tokio::task::yield_now().await;
                                }
                            } else {
                                prop_assert_eq!(
                                    completion,
                                    RefreshCompletion::Publish,
                                    "un-invalidated refresh at epoch {} must publish",
                                    job_epoch
                                );
                                prop_assert!(
                                    job_epoch >= published_epoch,
                                    "published epoch regressed from {} to {}",
                                    published_epoch,
                                    job_epoch
                                );
                                published_epoch = job_epoch;
                            }
                        }
                    }
                    RefreshStep::CompleteStale(idx) => {
                        if let Some(&stale_version) =
                            stale_versions.get(idx % stale_versions.len().max(1))
                            && let Some((refresh, _)) = active.as_ref()
                        {
                            prop_assert_eq!(
                                refresh.complete(stale_version),
                                RefreshCompletion::IgnoreStale,
                                "stale version {:?} must always be ignored",
                                stale_version
                            );
                        }
                    }
                    RefreshStep::CompleteUnknownFuture => {
                        if let Some((refresh, _)) = active.as_ref() {
                            let unknown = RefreshVersion(next_version + 10);
                            prop_assert_eq!(
                                refresh.complete(unknown),
                                RefreshCompletion::IgnoreStale
                            );
                        }
                    }
                }
            }

            // Quiescent drain: complete pending refresh and any scheduled follow-up rerun.
            for _ in 0..3 {
                let Some((refresh, job)) = active.take() else {
                    break;
                };
                if !job.debounce_done.load(Ordering::SeqCst) {
                    tokio::time::advance(Duration::from_millis(20)).await;
                    for _ in 0..4 {
                        tokio::task::yield_now().await;
                    }
                }
                prop_assert!(job.debounce_done.load(Ordering::SeqCst));
                let job_epoch = job.started_epoch.load(Ordering::SeqCst);
                let latest_epoch = invalidation_epoch.load(Ordering::SeqCst);
                match refresh.complete(job.version) {
                    RefreshCompletion::Rerun => {
                        prop_assert!(job_epoch < latest_epoch);
                        let (next_refresh, next_job) =
                            spawn_debounced_job(&mut next_version, &invalidation_epoch);
                        active = Some((next_refresh, next_job));
                        for _ in 0..4 {
                            tokio::task::yield_now().await;
                        }
                    }
                    RefreshCompletion::Publish => {
                        prop_assert_eq!(job_epoch, latest_epoch);
                        published_epoch = job_epoch;
                    }
                    RefreshCompletion::IgnoreStale => {
                        prop_assert!(false, "current version must not be reported stale");
                    }
                }
            }

            prop_assert!(active.is_none());
            prop_assert_eq!(
                published_epoch,
                invalidation_epoch.load(Ordering::SeqCst),
                "final published refresh must cover the last invalidation"
            );
            Ok(())
        })
    }

    #[tokio::test(start_paused = true)]
    async fn repeated_invalidations_extend_debounce_window_before_starting_once() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let origin = TokioInstant::now();
        let invalidation_epoch = Arc::new(AtomicUsize::new(1));
        let mut next_version = 0usize;
        let (mut refresh, job) = spawn_debounced_job(&mut next_version, &invalidation_epoch);
        for _ in 0..4 {
            tokio::task::yield_now().await;
        }

        // First invalidation at 6ms extends the 10ms deadline to 16ms.
        tokio::time::advance(Duration::from_millis(6)).await;
        for _ in 0..4 {
            tokio::task::yield_now().await;
        }
        assert_eq!(job.starts.load(Ordering::SeqCst), 0);
        invalidation_epoch.fetch_add(1, Ordering::SeqCst);
        refresh.invalidate();
        assert!(!refresh.is_rerun_scheduled());
        for _ in 0..4 {
            tokio::task::yield_now().await;
        }
        assert_eq!(job.starts.load(Ordering::SeqCst), 0);

        // Original 10ms deadline must not start the job.
        tokio::time::advance(Duration::from_millis(4)).await;
        for _ in 0..4 {
            tokio::task::yield_now().await;
        }
        assert_eq!(job.starts.load(Ordering::SeqCst), 0);

        // Second invalidation at 12ms extends the deadline to 22ms.
        tokio::time::advance(Duration::from_millis(2)).await;
        for _ in 0..4 {
            tokio::task::yield_now().await;
        }
        assert_eq!(job.starts.load(Ordering::SeqCst), 0);
        invalidation_epoch.fetch_add(1, Ordering::SeqCst);
        refresh.invalidate();
        assert!(!refresh.is_rerun_scheduled());
        for _ in 0..4 {
            tokio::task::yield_now().await;
        }
        assert_eq!(job.starts.load(Ordering::SeqCst), 0);

        // Neither the first extended deadline (16ms) nor 21ms may start the job.
        tokio::time::advance(Duration::from_millis(4)).await;
        for _ in 0..4 {
            tokio::task::yield_now().await;
        }
        assert_eq!(job.starts.load(Ordering::SeqCst), 0);
        tokio::time::advance(Duration::from_millis(5)).await;
        for _ in 0..4 {
            tokio::task::yield_now().await;
        }
        assert_eq!(job.starts.load(Ordering::SeqCst), 0);

        // At 22ms the quiet window expires and the job starts exactly once.
        tokio::time::advance(Duration::from_millis(1)).await;
        for _ in 0..4 {
            tokio::task::yield_now().await;
        }
        assert_eq!(job.starts.load(Ordering::SeqCst), 1);
        assert_eq!(
            *job.started_at.lock().unwrap(),
            Some(origin + Duration::from_millis(22))
        );
        assert_eq!(job.started_epoch.load(Ordering::SeqCst), 3);
        assert_eq!(refresh.complete(job.version), RefreshCompletion::Publish);
    }

    #[test]
    fn pending_refresh_handles_repeated_invalidations_and_stale_completions() {
        let mut runner = TestRunner::new(proptest_config(DEFAULT_REFRESH_CASES));
        runner
            .run(
                &proptest::collection::vec(refresh_step_strategy(), 1..40),
                verify_pending_refresh_sequence,
            )
            .unwrap();
    }

    #[test]
    #[ignore = "extended pending refresh exploration"]
    fn pending_refresh_extended_exploration() {
        let mut runner = TestRunner::new(proptest_config(EXTENDED_REFRESH_CASES));
        runner
            .run(
                &proptest::collection::vec(refresh_step_strategy(), 1..60),
                verify_pending_refresh_sequence,
            )
            .unwrap();
    }
}
