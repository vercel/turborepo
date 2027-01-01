use std::{
    collections::{BTreeSet, VecDeque},
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    sync::Arc,
    time::Duration,
};

use futures::FutureExt;
use notify::{
    Event, EventKind,
    event::{CreateKind, Flag, ModifyKind},
};
use proptest::{
    prelude::*,
    test_runner::{Config as ProptestConfig, FileFailurePersistence},
};
use tokio::sync::{broadcast, mpsc, watch};

use crate::{
    EVENT_CHANNEL_CAPACITY, NotifyError, SourceState, SubscribeError, SubscriptionRegistry,
    WatchError, WatchIgnore, WatchIgnoreRefresh, WatchIgnoreRefreshFuture, WatchInterest,
    WatchScope, WatchSource, WatchSubscription, WatcherControl, route_event,
    route_fatal_driver_error,
};

const PATH_COUNT: usize = 6;
const FULL_PATH_MASK: u8 = (1u8 << PATH_COUNT) - 1;
const BOUNDED_WAIT: Duration = Duration::from_secs(1);

const DEFAULT_SOURCE_CASES: u32 = 64;
const EXTENDED_SOURCE_CASES: u32 = 1024;
const DEFAULT_REPLACEMENT_CASES: u32 = 64;
const EXTENDED_REPLACEMENT_CASES: u32 = 512;
const DEFAULT_LAG_CASES: u32 = 32;
const EXTENDED_LAG_CASES: u32 = 256;
const DEFAULT_IGNORE_CASES: u32 = 48;
const EXTENDED_IGNORE_CASES: u32 = 512;

fn proptest_config(cases: u32) -> ProptestConfig {
    ProptestConfig {
        cases,
        failure_persistence: Some(Box::new(FileFailurePersistence::WithSource(
            "proptest-regressions",
        ))),
        ..ProptestConfig::default()
    }
}

fn block_on_current_thread<F: Future<Output = ()>>(future: F) {
    thread_local! {
        static RUNTIME: tokio::runtime::Runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("current-thread tokio runtime");
    }
    RUNTIME.with(|rt| rt.block_on(tokio::task::unconstrained(future)));
}

async fn bounded<F: Future>(future: F, context: &str) -> F::Output {
    tokio::time::timeout(BOUNDED_WAIT, future)
        .await
        .unwrap_or_else(|_| panic!("{context} timed out after {BOUNDED_WAIT:?}"))
}

fn root_path(index: usize) -> PathBuf {
    debug_assert!(index < PATH_COUNT);
    PathBuf::from(format!("repo/p{index}"))
}

fn event_path(index: usize, seq: u64) -> PathBuf {
    root_path(index).join(format!("ev-{seq}"))
}

fn path_index(path: &Path) -> Option<usize> {
    let mut components = path.components();
    if components.next()?.as_os_str() != "repo" {
        return None;
    }
    let bucket = components.next()?.as_os_str().to_str()?;
    let index: usize = bucket.strip_prefix('p')?.parse().ok()?;
    (index < PATH_COUNT).then_some(index)
}

fn paths_from_mask(mask: u8) -> BTreeSet<PathBuf> {
    (0..PATH_COUNT)
        .filter(|bit| (mask & (1u8 << bit)) != 0)
        .map(root_path)
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScopeSpec {
    All,
    Predicate(u8),
    EventFilter(u8),
}

impl ScopeSpec {
    fn to_watch_scope(self, interest: Option<WatchInterest>) -> WatchScope {
        let scope = match self {
            Self::All => WatchScope::all(),
            Self::Predicate(mask) => WatchScope::predicate(move |path| {
                path_index(path).is_some_and(|idx| (mask & (1u8 << idx)) != 0)
            }),
            Self::EventFilter(mask) => WatchScope::event_filter(move |event| {
                event
                    .paths
                    .retain(|path| path_index(path).is_some_and(|idx| (mask & (1u8 << idx)) != 0));
            }),
        };
        match interest {
            Some(interest) => scope.with_physical_interest(interest),
            None => scope,
        }
    }

    fn filter_paths(self, paths: &[PathBuf]) -> Vec<PathBuf> {
        match self {
            Self::All => paths.to_vec(),
            Self::Predicate(mask) | Self::EventFilter(mask) => paths
                .iter()
                .filter(|path| path_index(path).is_some_and(|idx| (mask & (1u8 << idx)) != 0))
                .cloned()
                .collect(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InterestSpec {
    None,
    Fresh(u8),
    Shared(usize),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ExpectedDelivery {
    Event(Vec<PathBuf>),
    Invalidation,
    NonInvalidation(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ExpectedRecv {
    Item(ExpectedDelivery),
    Lagged(u64),
    Closed,
    Pending,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LifecycleModel {
    Starting,
    Ready,
    Failed,
    Closed,
}

struct InterestSlot {
    handle: WatchInterest,
    paths: BTreeSet<PathBuf>,
    bind_count: usize,
}

struct ActiveSub {
    subscription: WatchSubscription,
    scope: ScopeSpec,
    interest_slot: Option<usize>,
    buffer: VecDeque<ExpectedDelivery>,
    lagged: u64,
    observed_lag_total: u64,
    observed_items_total: usize,
}

impl ActiveSub {
    fn new(
        subscription: WatchSubscription,
        scope: ScopeSpec,
        interest_slot: Option<usize>,
    ) -> Self {
        Self {
            subscription,
            scope,
            interest_slot,
            buffer: VecDeque::with_capacity(EVENT_CHANNEL_CAPACITY),
            lagged: 0,
            observed_lag_total: 0,
            observed_items_total: 0,
        }
    }

    fn push(&mut self, delivery: ExpectedDelivery) {
        if self.buffer.len() == EVENT_CHANNEL_CAPACITY {
            self.buffer.pop_front();
            self.lagged += 1;
        }
        self.buffer.push_back(delivery);
    }

    fn pop_expected(&mut self, source_closed: bool) -> ExpectedRecv {
        if self.lagged > 0 {
            let skipped = std::mem::take(&mut self.lagged);
            return ExpectedRecv::Lagged(skipped);
        }
        if let Some(item) = self.buffer.pop_front() {
            return ExpectedRecv::Item(item);
        }
        if source_closed {
            ExpectedRecv::Closed
        } else {
            ExpectedRecv::Pending
        }
    }

    fn assert_next(&mut self, source_closed: bool) -> bool {
        let expected = self.pop_expected(source_closed);
        match expected {
            ExpectedRecv::Pending => {
                assert!(
                    self.subscription.recv().now_or_never().is_none(),
                    "subscription received unexpected item while model expects pending"
                );
                false
            }
            ExpectedRecv::Closed => {
                let actual = self
                    .subscription
                    .recv()
                    .now_or_never()
                    .expect("expected Closed immediately, but subscription remained pending");
                assert!(
                    matches!(actual, Err(broadcast::error::RecvError::Closed)),
                    "expected Closed, got {actual:?}"
                );
                false
            }
            ExpectedRecv::Lagged(expected_skipped) => {
                let actual = self
                    .subscription
                    .recv()
                    .now_or_never()
                    .expect("expected Lagged immediately, but subscription remained pending");
                assert!(
                    matches!(
                        actual,
                        Err(broadcast::error::RecvError::Lagged(skipped)) if skipped == expected_skipped
                    ),
                    "expected Lagged({expected_skipped}), got {actual:?}"
                );
                self.observed_lag_total += expected_skipped;
                true
            }
            ExpectedRecv::Item(expected_item) => {
                let actual = self
                    .subscription
                    .recv()
                    .now_or_never()
                    .unwrap_or_else(|| {
                        panic!(
                            "expected buffered delivery {expected_item:?} immediately, but \
                             subscription remained pending"
                        )
                    })
                    .expect("expected buffered delivery, got broadcast error");
                match (actual, expected_item) {
                    (Ok(event), ExpectedDelivery::Event(expected_paths)) => {
                        assert_eq!(event.paths, expected_paths);
                    }
                    (Err(error), ExpectedDelivery::Invalidation) => {
                        assert!(
                            error.is_invalidation(),
                            "expected invalidation NotifyError, got {error}"
                        );
                    }
                    (Err(error), ExpectedDelivery::NonInvalidation(expected_substr)) => {
                        assert!(
                            !error.is_invalidation(),
                            "expected non-invalidation NotifyError, got invalidation {error}"
                        );
                        assert!(
                            error.to_string().contains(&expected_substr),
                            "expected error containing {expected_substr:?}, got {error}"
                        );
                    }
                    (actual, expected) => {
                        panic!("delivery mismatch: expected {expected:?}, got {actual:?}");
                    }
                }
                self.observed_items_total += 1;
                true
            }
        }
    }

    fn drain_all(&mut self, source_closed: bool) {
        while self.assert_next(source_closed) {}
    }
}

type SubscribeFuture = Pin<Box<dyn Future<Output = Result<WatchSubscription, SubscribeError>>>>;

struct PendingSub {
    future: SubscribeFuture,
    scope: ScopeSpec,
    interest_slot: Option<usize>,
    buffer: VecDeque<ExpectedDelivery>,
    lagged: u64,
}

impl PendingSub {
    fn push(&mut self, delivery: ExpectedDelivery) {
        if self.buffer.len() == EVENT_CHANNEL_CAPACITY {
            self.buffer.pop_front();
            self.lagged += 1;
        }
        self.buffer.push_back(delivery);
    }
}

struct ControlDriver {
    rx: Option<mpsc::UnboundedReceiver<WatcherControl>>,
    applied: BTreeSet<PathBuf>,
}

impl ControlDriver {
    fn new(rx: mpsc::UnboundedReceiver<WatcherControl>) -> Self {
        Self {
            rx: Some(rx),
            applied: BTreeSet::new(),
        }
    }

    fn is_open(&self) -> bool {
        self.rx.is_some()
    }

    fn close(&mut self) {
        self.rx = None;
    }

    fn process_pending(&mut self, registry: &SubscriptionRegistry) -> usize {
        let Some(rx) = self.rx.as_mut() else {
            return 0;
        };
        let mut count = 0;
        let mut acks = Vec::new();
        while let Ok(WatcherControl::Refresh(ack)) = rx.try_recv() {
            count += 1;
            if let Some(ack) = ack {
                acks.push(ack);
            }
        }
        if count > 0 {
            self.applied = registry.physical_paths().into_iter().collect();
            for ack in acks {
                let _ = ack.send(());
            }
        }
        count
    }
}

struct SourceHarness {
    source: WatchSource,
    ready_tx: Option<watch::Sender<SourceState>>,
    registry: Arc<SubscriptionRegistry>,
    driver: ControlDriver,
    lifecycle: LifecycleModel,
    failure_cause: Option<Arc<WatchError>>,
    interests: Vec<InterestSlot>,
    detached_interest: WatchInterest,
    pending_subs: Vec<PendingSub>,
    active_subs: Vec<ActiveSub>,
    next_seq: u64,
}

impl SourceHarness {
    fn new(start_ready: bool) -> Self {
        let (control_tx, control_rx) = mpsc::unbounded_channel();
        let registry = Arc::new(SubscriptionRegistry::new(Some(control_tx)));
        let initial = if start_ready {
            SourceState::Ready
        } else {
            SourceState::Starting
        };
        let (ready_tx, ready_rx) = watch::channel(initial);
        let source = WatchSource {
            ready: ready_rx,
            registry: registry.clone(),
            repository_ignore: None,
        };
        Self {
            source,
            ready_tx: Some(ready_tx),
            registry,
            driver: ControlDriver::new(control_rx),
            lifecycle: if start_ready {
                LifecycleModel::Ready
            } else {
                LifecycleModel::Starting
            },
            failure_cause: None,
            interests: Vec::new(),
            detached_interest: WatchInterest::new(),
            pending_subs: Vec::new(),
            active_subs: Vec::new(),
            next_seq: 0,
        }
    }

    fn is_closed(&self) -> bool {
        matches!(
            self.lifecycle,
            LifecycleModel::Closed | LifecycleModel::Failed
        )
    }

    fn expected_physical_interest(&self) -> BTreeSet<PathBuf> {
        if self.is_closed() {
            return BTreeSet::new();
        }
        let mut union = BTreeSet::new();
        for sub in &self.active_subs {
            if let Some(slot) = sub.interest_slot {
                union.extend(self.interests[slot].paths.iter().cloned());
            }
        }
        for sub in &self.pending_subs {
            if let Some(slot) = sub.interest_slot {
                union.extend(self.interests[slot].paths.iter().cloned());
            }
        }
        union
    }

    fn resolve_interest(&mut self, spec: InterestSpec) -> (Option<usize>, Option<WatchInterest>) {
        match spec {
            InterestSpec::None => (None, None),
            InterestSpec::Fresh(mask) => {
                let handle = WatchInterest::new();
                let paths = paths_from_mask(mask);
                handle.replace(paths.iter().cloned());
                let slot = self.interests.len();
                self.interests.push(InterestSlot {
                    handle: handle.clone(),
                    paths,
                    bind_count: 0,
                });
                (Some(slot), Some(handle))
            }
            InterestSpec::Shared(idx) => {
                if self.interests.is_empty() {
                    self.resolve_interest(InterestSpec::Fresh(1u8 << (idx % PATH_COUNT)))
                } else {
                    let slot = idx % self.interests.len();
                    let handle = self.interests[slot].handle.clone();
                    (Some(slot), Some(handle))
                }
            }
        }
    }

    async fn subscribe(&mut self, scope: ScopeSpec, interest_spec: InterestSpec) {
        let (interest_slot, interest_handle) = self.resolve_interest(interest_spec);
        let watch_scope = scope.to_watch_scope(interest_handle);

        match self.lifecycle {
            LifecycleModel::Starting => {
                let source = self.source.clone();
                let mut future: SubscribeFuture =
                    Box::pin(async move { source.subscribe(watch_scope).await });
                // First poll executes synchronous registration and interest binding,
                // then suspends awaiting SourceState to leave Starting.
                assert!(
                    future.as_mut().now_or_never().is_none(),
                    "subscribe must stay pending while SourceState::Starting"
                );
                if let Some(slot) = interest_slot {
                    self.interests[slot].bind_count += 1;
                }
                self.pending_subs.push(PendingSub {
                    future,
                    scope,
                    interest_slot,
                    buffer: VecDeque::with_capacity(EVENT_CHANNEL_CAPACITY),
                    lagged: 0,
                });
            }
            LifecycleModel::Ready => {
                let subscription =
                    bounded(self.source.subscribe(watch_scope), "subscribe while Ready")
                        .await
                        .expect("subscribe must succeed while Ready");
                if let Some(slot) = interest_slot {
                    self.interests[slot].bind_count += 1;
                }
                self.active_subs
                    .push(ActiveSub::new(subscription, scope, interest_slot));
            }
            LifecycleModel::Failed => {
                let error =
                    match bounded(self.source.subscribe(watch_scope), "subscribe while Failed")
                        .await
                    {
                        Ok(_) => panic!("subscribe must fail after SourceState::Failed"),
                        Err(error) => error,
                    };
                let SubscribeError::Startup(received) = error else {
                    panic!("expected SubscribeError::Startup, got {error}");
                };
                let expected = self.failure_cause.as_ref().unwrap();
                assert!(Arc::ptr_eq(expected, &received));
            }
            LifecycleModel::Closed => {
                let error =
                    match bounded(self.source.subscribe(watch_scope), "subscribe while Closed")
                        .await
                    {
                        Ok(_) => panic!("subscribe must fail after SourceState::Closed"),
                        Err(error) => error,
                    };
                assert!(
                    matches!(error, SubscribeError::Closed),
                    "expected SubscribeError::Closed, got {error}"
                );
            }
        }
    }

    async fn replace_sub(
        &mut self,
        idx: usize,
        new_scope: ScopeSpec,
        new_interest: InterestSpec,
        drop_first: bool,
    ) {
        if self.active_subs.is_empty() {
            return;
        }
        let pos = idx % self.active_subs.len();
        if drop_first {
            self.active_subs.remove(pos);
            self.subscribe(new_scope, new_interest).await;
        } else {
            self.subscribe(new_scope, new_interest).await;
            self.active_subs.remove(pos);
        }
    }

    fn drop_sub(&mut self, idx: usize) {
        if !self.active_subs.is_empty() {
            let pos = idx % self.active_subs.len();
            self.active_subs.remove(pos);
        }
    }

    fn mutate_interest(&mut self, idx: usize, mask: u8, is_replace: bool) {
        let paths = paths_from_mask(mask);
        if self.interests.is_empty() {
            if is_replace {
                self.detached_interest.replace(paths);
            } else {
                self.detached_interest.extend(paths);
            }
            return;
        }
        let slot = idx % self.interests.len();
        if is_replace {
            self.interests[slot].handle.replace(paths.iter().cloned());
            self.interests[slot].paths = paths;
        } else {
            self.interests[slot].handle.extend(paths.iter().cloned());
            self.interests[slot].paths.extend(paths);
        }
    }

    fn flush_interest(&mut self, idx: usize) {
        if self.interests.is_empty() {
            assert!(
                self.detached_interest.flush().now_or_never().is_some(),
                "detached WatchInterest::flush must complete immediately"
            );
            return;
        }
        let slot = idx % self.interests.len();
        let bind_count = self.interests[slot].bind_count;
        let driver_open = self.driver.is_open();
        let handle = self.interests[slot].handle.clone();
        let mut fut = Box::pin(handle.flush());

        if driver_open && bind_count > 0 {
            for round in 0..bind_count {
                assert!(
                    fut.as_mut().now_or_never().is_none(),
                    "bound WatchInterest::flush must stay pending until driver acknowledges \
                     Refresh (round {round}/{bind_count})"
                );
                let processed = self.driver.process_pending(&self.registry);
                assert!(
                    processed > 0,
                    "driver must observe at least one Refresh control message for pending flush"
                );
            }
            assert!(
                fut.as_mut().now_or_never().is_some(),
                "WatchInterest::flush must resolve immediately after driver acknowledgement"
            );
            assert_eq!(self.driver.applied, self.expected_physical_interest());
        } else {
            assert!(
                fut.as_mut().now_or_never().is_some(),
                "unbound or closed-driver WatchInterest::flush must complete immediately"
            );
        }
    }

    fn ack_driver(&mut self) {
        if self.driver.process_pending(&self.registry) > 0 {
            assert_eq!(self.driver.applied, self.expected_physical_interest());
        }
    }

    fn route_event_op(&mut self, path_mask: u8, rescan: bool) -> Vec<PathBuf> {
        let mask = if path_mask == 0 { 1 } else { path_mask };
        let seq = self.next_seq;
        self.next_seq += 1;
        let paths: Vec<PathBuf> = (0..PATH_COUNT)
            .filter(|bit| (mask & (1u8 << bit)) != 0)
            .map(|bit| event_path(bit, seq))
            .collect();
        let mut event = Event::new(EventKind::Create(CreateKind::File));
        for path in &paths {
            event = event.add_path(path.clone());
        }
        if rescan {
            event = event.set_flag(Flag::Rescan);
        }

        route_event(&self.registry, Ok(&event));

        if self.is_closed() {
            return paths;
        }
        for sub in &mut self.active_subs {
            if rescan {
                sub.push(ExpectedDelivery::Invalidation);
            } else {
                let filtered = sub.scope.filter_paths(&paths);
                if !filtered.is_empty() {
                    sub.push(ExpectedDelivery::Event(filtered));
                }
            }
        }
        for sub in &mut self.pending_subs {
            if rescan {
                sub.push(ExpectedDelivery::Invalidation);
            } else {
                let filtered = sub.scope.filter_paths(&paths);
                if !filtered.is_empty() {
                    sub.push(ExpectedDelivery::Event(filtered));
                }
            }
        }
        paths
    }

    fn route_error_op(&mut self, fatal: bool) {
        let seq = self.next_seq;
        self.next_seq += 1;
        let tag = format!("err-{seq}");
        if fatal {
            route_fatal_driver_error(
                &self.registry,
                "driver failure",
                &WatchError::Setup(tag.clone()),
            );
        } else {
            route_event(
                &self.registry,
                Err(NotifyError::from(notify::Error::generic(&tag))),
            );
        }

        if self.is_closed() {
            return;
        }
        for sub in &mut self.active_subs {
            sub.push(ExpectedDelivery::NonInvalidation(tag.clone()));
        }
        for sub in &mut self.pending_subs {
            sub.push(ExpectedDelivery::NonInvalidation(tag.clone()));
        }
    }

    fn burst_events(&mut self, bucket: usize, overflow: usize) {
        let bucket = bucket % PATH_COUNT;
        let count = EVENT_CHANNEL_CAPACITY + overflow;
        for _ in 0..count {
            self.route_event_op(1u8 << bucket, false);
        }
    }

    fn drain_sub(&mut self, idx: usize, max_items: usize) {
        if self.active_subs.is_empty() {
            return;
        }
        let pos = idx % self.active_subs.len();
        let closed = self.is_closed();
        for _ in 0..max_items {
            if !self.active_subs[pos].assert_next(closed) {
                break;
            }
        }
    }

    async fn become_ready(&mut self) {
        if self.lifecycle != LifecycleModel::Starting {
            return;
        }
        let Some(tx) = self.ready_tx.as_ref() else {
            return;
        };
        let _ = tx.send(SourceState::Ready);
        self.lifecycle = LifecycleModel::Ready;

        for mut pending in self.pending_subs.drain(..) {
            let subscription = pending
                .future
                .as_mut()
                .now_or_never()
                .expect("pending subscriber must resolve once SourceState::Ready")
                .expect("pending subscriber must succeed on Ready");
            self.active_subs.push(ActiveSub {
                subscription,
                scope: pending.scope,
                interest_slot: pending.interest_slot,
                buffer: pending.buffer,
                lagged: pending.lagged,
                observed_lag_total: 0,
                observed_items_total: 0,
            });
        }
        assert!(
            bounded(self.source.ready(), "ready() after Ready")
                .await
                .is_ok()
        );
    }

    async fn fail_startup(&mut self) {
        if self.lifecycle != LifecycleModel::Starting {
            return;
        }
        let cause = Arc::new(WatchError::Setup("injected startup failure".to_string()));
        if let Some(tx) = self.ready_tx.as_ref() {
            let _ = tx.send(SourceState::Failed(cause.clone()));
        }
        self.registry.close();
        self.lifecycle = LifecycleModel::Failed;
        self.failure_cause = Some(cause.clone());

        for mut pending in self.pending_subs.drain(..) {
            let error = match pending
                .future
                .as_mut()
                .now_or_never()
                .expect("pending subscriber must resolve on SourceState::Failed")
            {
                Ok(_) => panic!("expected startup failure"),
                Err(error) => error,
            };
            let SubscribeError::Startup(received) = error else {
                panic!("expected SubscribeError::Startup, got {error}");
            };
            assert!(Arc::ptr_eq(&cause, &received));
        }

        let ready_err = bounded(self.source.ready(), "ready() after Failed")
            .await
            .unwrap_err();
        let SubscribeError::Startup(received) = ready_err else {
            panic!("expected SubscribeError::Startup from ready(), got {ready_err}");
        };
        assert!(Arc::ptr_eq(&cause, &received));
    }

    async fn close_source(&mut self) {
        if self.is_closed() {
            return;
        }
        self.registry.close();
        if let Some(tx) = self.ready_tx.as_ref() {
            let _ = tx.send(SourceState::Closed);
        }
        self.lifecycle = LifecycleModel::Closed;

        for mut pending in self.pending_subs.drain(..) {
            let error = match pending
                .future
                .as_mut()
                .now_or_never()
                .expect("pending subscriber must resolve on SourceState::Closed")
            {
                Ok(_) => panic!("expected Closed error"),
                Err(error) => error,
            };
            assert!(matches!(error, SubscribeError::Closed));
        }
        assert!(matches!(
            bounded(self.source.ready(), "ready() after Closed").await,
            Err(SubscribeError::Closed)
        ));
    }

    async fn verify_all_drain_to_terminal(&mut self) {
        if !self.is_closed() {
            self.close_source().await;
        }
        let closed = self.is_closed();
        for sub in &mut self.active_subs {
            sub.drain_all(closed);
        }
        for slot in 0..self.interests.len() {
            self.flush_interest(slot);
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum SourceOp {
    Subscribe(ScopeSpec, InterestSpec),
    ReplaceSub {
        idx: usize,
        scope: ScopeSpec,
        interest: InterestSpec,
        drop_first: bool,
    },
    DropSub(usize),
    InterestReplace {
        idx: usize,
        mask: u8,
    },
    InterestExtend {
        idx: usize,
        mask: u8,
    },
    FlushInterest(usize),
    AckDriver,
    RouteEvent {
        mask: u8,
        rescan: bool,
    },
    RouteError {
        fatal: bool,
    },
    DrainSub {
        idx: usize,
        max_items: usize,
    },
    BecomeReady,
    FailStartup,
    CloseSource,
    CloseDriver,
}

fn scope_strategy() -> impl Strategy<Value = ScopeSpec> {
    prop_oneof![
        1 => Just(ScopeSpec::All),
        3 => (0u8..=FULL_PATH_MASK).prop_map(ScopeSpec::Predicate),
        2 => (0u8..=FULL_PATH_MASK).prop_map(ScopeSpec::EventFilter),
    ]
}

fn interest_strategy() -> impl Strategy<Value = InterestSpec> {
    prop_oneof![
        1 => Just(InterestSpec::None),
        3 => (0u8..=FULL_PATH_MASK).prop_map(InterestSpec::Fresh),
        3 => (0usize..4).prop_map(InterestSpec::Shared),
    ]
}

fn source_op_strategy() -> impl Strategy<Value = SourceOp> {
    prop_oneof![
        4 => (scope_strategy(), interest_strategy()).prop_map(|(s, i)| SourceOp::Subscribe(s, i)),
        3 => (0usize..4, scope_strategy(), interest_strategy(), any::<bool>()).prop_map(
            |(idx, scope, interest, drop_first)| SourceOp::ReplaceSub {
                idx,
                scope,
                interest,
                drop_first,
            },
        ),
        2 => (0usize..4).prop_map(SourceOp::DropSub),
        3 => (0usize..4, 0u8..=FULL_PATH_MASK).prop_map(|(idx, mask)| SourceOp::InterestReplace { idx, mask }),
        3 => (0usize..4, 0u8..=FULL_PATH_MASK).prop_map(|(idx, mask)| SourceOp::InterestExtend { idx, mask }),
        3 => (0usize..4).prop_map(SourceOp::FlushInterest),
        2 => Just(SourceOp::AckDriver),
        5 => (1u8..=FULL_PATH_MASK, prop::bool::weighted(0.15)).prop_map(|(mask, rescan)| SourceOp::RouteEvent { mask, rescan }),
        2 => any::<bool>().prop_map(|fatal| SourceOp::RouteError { fatal }),
        4 => (0usize..4, 1usize..=8).prop_map(|(idx, max_items)| SourceOp::DrainSub { idx, max_items }),
        2 => Just(SourceOp::BecomeReady),
        1 => Just(SourceOp::FailStartup),
        1 => Just(SourceOp::CloseSource),
        1 => Just(SourceOp::CloseDriver),
    ]
}

async fn run_source_sequence(start_ready: bool, ops: &[SourceOp]) {
    let mut harness = SourceHarness::new(start_ready);
    for &op in ops {
        match op {
            SourceOp::Subscribe(scope, interest) => {
                if harness.active_subs.len() + harness.pending_subs.len() < 5 {
                    harness.subscribe(scope, interest).await;
                }
            }
            SourceOp::ReplaceSub {
                idx,
                scope,
                interest,
                drop_first,
            } => {
                harness.replace_sub(idx, scope, interest, drop_first).await;
            }
            SourceOp::DropSub(idx) => harness.drop_sub(idx),
            SourceOp::InterestReplace { idx, mask } => harness.mutate_interest(idx, mask, true),
            SourceOp::InterestExtend { idx, mask } => harness.mutate_interest(idx, mask, false),
            SourceOp::FlushInterest(idx) => harness.flush_interest(idx),
            SourceOp::AckDriver => harness.ack_driver(),
            SourceOp::RouteEvent { mask, rescan } => {
                harness.route_event_op(mask, rescan);
            }
            SourceOp::RouteError { fatal } => harness.route_error_op(fatal),
            SourceOp::DrainSub { idx, max_items } => harness.drain_sub(idx, max_items),
            SourceOp::BecomeReady => harness.become_ready().await,
            SourceOp::FailStartup => harness.fail_startup().await,
            SourceOp::CloseSource => harness.close_source().await,
            SourceOp::CloseDriver => harness.driver.close(),
        }
    }
    harness.verify_all_drain_to_terminal().await;
}

#[derive(Debug, Clone)]
struct ReplacementCase {
    old_mask: u8,
    new_mask: u8,
    bystander_mask: u8,
    drop_first: bool,
    old_event_filter: bool,
    new_event_filter: bool,
    reuse_interest: bool,
    pre_events: Vec<u8>,
    post_events: Vec<u8>,
}

fn disjoint_masks_strategy() -> impl Strategy<Value = (u8, u8, u8)> {
    // Partition the PATH_COUNT bits into old, new, and optional bystander buckets
    // so old_mask and new_mask are always non-empty and strictly disjoint.
    (
        0usize..PATH_COUNT,
        1usize..PATH_COUNT,
        prop::collection::vec(0u8..4, PATH_COUNT),
    )
        .prop_map(|(old_seed, step, assignments)| {
            let new_seed = (old_seed + step) % PATH_COUNT;
            let mut old_mask = 1u8 << old_seed;
            let mut new_mask = 1u8 << new_seed;
            let mut bystander_mask = 0u8;
            for (bit, &bucket) in assignments.iter().enumerate() {
                if bit == old_seed || bit == new_seed {
                    continue;
                }
                match bucket {
                    0 => old_mask |= 1u8 << bit,
                    1 => new_mask |= 1u8 << bit,
                    2 => bystander_mask |= 1u8 << bit,
                    _ => {}
                }
            }
            (old_mask, new_mask, bystander_mask)
        })
}

fn replacement_case_strategy() -> impl Strategy<Value = ReplacementCase> {
    (
        disjoint_masks_strategy(),
        any::<bool>(),
        any::<bool>(),
        any::<bool>(),
        any::<bool>(),
        prop::collection::vec(1u8..=FULL_PATH_MASK, 1..=6),
        prop::collection::vec(1u8..=FULL_PATH_MASK, 1..=6),
    )
        .prop_map(
            |(
                (old_mask, new_mask, bystander_mask),
                drop_first,
                old_event_filter,
                new_event_filter,
                reuse_interest,
                pre_events,
                post_events,
            )| ReplacementCase {
                old_mask,
                new_mask,
                bystander_mask,
                drop_first,
                old_event_filter,
                new_event_filter,
                reuse_interest,
                pre_events,
                post_events,
            },
        )
}

async fn run_acknowledged_replacement_case(case: &ReplacementCase) {
    assert_ne!(case.old_mask, 0);
    assert_ne!(case.new_mask, 0);
    assert_eq!(case.old_mask & case.new_mask, 0);
    assert_eq!(case.bystander_mask & (case.old_mask | case.new_mask), 0);

    let mut harness = SourceHarness::new(true);
    let has_bystander = case.bystander_mask != 0;
    if has_bystander {
        harness
            .subscribe(
                ScopeSpec::Predicate(case.bystander_mask),
                InterestSpec::Fresh(case.bystander_mask),
            )
            .await;
    }

    let old_scope = if case.old_event_filter {
        ScopeSpec::EventFilter(case.old_mask)
    } else {
        ScopeSpec::Predicate(case.old_mask)
    };
    let old_interest_slot = harness.interests.len();
    harness
        .subscribe(old_scope, InterestSpec::Fresh(case.old_mask))
        .await;
    harness.flush_interest(old_interest_slot);
    assert_eq!(
        harness.driver.applied,
        paths_from_mask(case.old_mask | case.bystander_mask)
    );

    let target_sub_idx = usize::from(has_bystander);
    for &mask in &case.pre_events {
        harness.route_event_op(mask, false);
    }
    harness.active_subs[target_sub_idx].drain_all(false);
    if has_bystander {
        harness.active_subs[0].drain_all(false);
    }

    let new_scope = if case.new_event_filter {
        ScopeSpec::EventFilter(case.new_mask)
    } else {
        ScopeSpec::Predicate(case.new_mask)
    };
    let new_interest_slot = if case.reuse_interest {
        harness.mutate_interest(old_interest_slot, case.new_mask, true);
        harness
            .replace_sub(
                target_sub_idx,
                new_scope,
                InterestSpec::Shared(old_interest_slot),
                case.drop_first,
            )
            .await;
        old_interest_slot
    } else {
        let slot = harness.interests.len();
        harness
            .replace_sub(
                target_sub_idx,
                new_scope,
                InterestSpec::Fresh(case.new_mask),
                case.drop_first,
            )
            .await;
        slot
    };

    assert_eq!(
        harness.driver.applied,
        paths_from_mask(case.old_mask | case.bystander_mask),
        "applied interest must not advance before driver acknowledges replacement flush"
    );
    harness.flush_interest(new_interest_slot);

    let expected_applied = paths_from_mask(case.new_mask | case.bystander_mask);
    assert_eq!(harness.driver.applied, expected_applied);
    for old_root in paths_from_mask(case.old_mask) {
        assert!(
            !harness.driver.applied.contains(&old_root),
            "old root {old_root:?} remained in applied interest after acknowledged replacement"
        );
    }
    for new_root in paths_from_mask(case.new_mask) {
        assert!(
            harness.driver.applied.contains(&new_root),
            "new root {new_root:?} missing from applied interest after acknowledged replacement"
        );
    }

    harness.route_event_op(case.old_mask, false);
    assert!(!harness.active_subs[target_sub_idx].assert_next(false));

    let new_only_paths = harness.route_event_op(case.new_mask, false);
    assert!(harness.active_subs[target_sub_idx].assert_next(false));
    assert!(!new_only_paths.is_empty());

    harness.route_event_op(case.old_mask | case.new_mask, false);
    assert!(harness.active_subs[target_sub_idx].assert_next(false));

    for &mask in &case.post_events {
        harness.route_event_op(mask, false);
    }
    harness.active_subs[target_sub_idx].drain_all(false);
    if has_bystander {
        harness.active_subs[0].drain_all(false);
    }

    harness.verify_all_drain_to_terminal().await;
}

#[derive(Debug, Clone, Copy)]
enum LagOp {
    SubscribeExtra(ScopeSpec, InterestSpec),
    ReplaceExtra {
        idx: usize,
        scope: ScopeSpec,
        interest: InterestSpec,
        drop_first: bool,
    },
    DropExtra(usize),
    BurstMatching {
        overflow: usize,
    },
    RouteEvent {
        mask: u8,
        rescan: bool,
    },
    RouteError {
        fatal: bool,
    },
    DrainLiveLag(usize),
    DrainDisjoint(usize),
    DrainExtra {
        idx: usize,
        max_items: usize,
    },
    Flush(usize),
}

fn lag_op_strategy() -> impl Strategy<Value = LagOp> {
    prop_oneof![
        2 => (scope_strategy(), interest_strategy()).prop_map(|(s, i)| LagOp::SubscribeExtra(s, i)),
        2 => (0usize..4, scope_strategy(), interest_strategy(), any::<bool>()).prop_map(
            |(idx, scope, interest, drop_first)| LagOp::ReplaceExtra {
                idx,
                scope,
                interest,
                drop_first,
            },
        ),
        1 => (0usize..4).prop_map(LagOp::DropExtra),
        2 => (1usize..=32).prop_map(|overflow| LagOp::BurstMatching { overflow }),
        4 => (1u8..=FULL_PATH_MASK, prop::bool::weighted(0.15)).prop_map(|(mask, rescan)| LagOp::RouteEvent { mask, rescan }),
        2 => any::<bool>().prop_map(|fatal| LagOp::RouteError { fatal }),
        3 => (1usize..=8).prop_map(LagOp::DrainLiveLag),
        2 => (1usize..=8).prop_map(LagOp::DrainDisjoint),
        2 => (0usize..4, 1usize..=8).prop_map(|(idx, max_items)| LagOp::DrainExtra { idx, max_items }),
        1 => (0usize..4).prop_map(LagOp::Flush),
    ]
}

async fn run_lag_sequence(matching_bucket: usize, initial_overflow: usize, ops: &[LagOp]) {
    let disjoint_bucket = (matching_bucket + 1) % PATH_COUNT;
    let matching_mask = 1u8 << matching_bucket;
    let disjoint_mask = 1u8 << disjoint_bucket;

    let mut harness = SourceHarness::new(true);
    // Keep three pinned subscribers at indices 0..3 so every case exercises live
    // lag recovery (0), disjoint burst isolation (1), and closing while lagged
    // (2).
    harness
        .subscribe(
            ScopeSpec::Predicate(matching_mask),
            InterestSpec::Fresh(matching_mask),
        )
        .await;
    harness
        .subscribe(
            ScopeSpec::Predicate(disjoint_mask),
            InterestSpec::Fresh(disjoint_mask),
        )
        .await;
    harness
        .subscribe(ScopeSpec::Predicate(matching_mask), InterestSpec::None)
        .await;
    harness.flush_interest(0);

    harness.burst_events(matching_bucket, initial_overflow);

    let mut bursts_run = 1usize;
    for &op in ops {
        match op {
            LagOp::SubscribeExtra(scope, interest) => {
                if harness.active_subs.len() < 5 {
                    harness.subscribe(scope, interest).await;
                }
            }
            LagOp::ReplaceExtra {
                idx,
                scope,
                interest,
                drop_first,
            } => {
                let extra_count = harness.active_subs.len().saturating_sub(3);
                if extra_count > 0 {
                    let pos = 3 + (idx % extra_count);
                    harness.replace_sub(pos, scope, interest, drop_first).await;
                }
            }
            LagOp::DropExtra(idx) => {
                let extra_count = harness.active_subs.len().saturating_sub(3);
                if extra_count > 0 {
                    let pos = 3 + (idx % extra_count);
                    harness.drop_sub(pos);
                }
            }
            LagOp::BurstMatching { overflow } => {
                if bursts_run < 3 {
                    bursts_run += 1;
                    harness.burst_events(matching_bucket, overflow);
                }
            }
            LagOp::RouteEvent { mask, rescan } => {
                harness.route_event_op(mask, rescan);
            }
            LagOp::RouteError { fatal } => harness.route_error_op(fatal),
            LagOp::DrainLiveLag(max_items) => harness.drain_sub(0, max_items),
            LagOp::DrainDisjoint(max_items) => harness.drain_sub(1, max_items),
            LagOp::DrainExtra { idx, max_items } => {
                let extra_count = harness.active_subs.len().saturating_sub(3);
                if extra_count > 0 {
                    harness.drain_sub(3 + (idx % extra_count), max_items);
                }
            }
            LagOp::Flush(idx) => harness.flush_interest(idx),
        }
    }

    assert!(!harness.is_closed());
    harness.active_subs[0].drain_all(false);
    assert!(
        harness.active_subs[0].observed_lag_total >= initial_overflow as u64,
        "live matching subscriber must observe at least {initial_overflow} lagged events before \
         close"
    );
    assert!(
        harness.active_subs[0].observed_items_total >= EVENT_CHANNEL_CAPACITY,
        "live matching subscriber must receive retained events after reporting Lagged"
    );

    harness.active_subs[1].drain_all(false);
    assert_eq!(
        harness.active_subs[1].observed_lag_total, 0,
        "disjoint subscriber must not lag from matching bursts"
    );

    harness.route_event_op(matching_mask, false);
    assert!(harness.active_subs[0].assert_next(false));
    assert!(!harness.active_subs[0].assert_next(false));
    assert!(!harness.active_subs[1].assert_next(false));

    harness.route_event_op(disjoint_mask, false);
    assert!(harness.active_subs[1].assert_next(false));
    assert!(!harness.active_subs[1].assert_next(false));
    assert!(!harness.active_subs[0].assert_next(false));
    assert_eq!(harness.active_subs[1].observed_lag_total, 0);

    harness.verify_all_drain_to_terminal().await;
    assert!(
        harness.active_subs[2].observed_lag_total >= initial_overflow as u64,
        "subscriber closed while lagged must report Lagged before retained events and Closed"
    );
    assert!(
        harness.active_subs[2].observed_items_total >= EVENT_CHANNEL_CAPACITY,
        "subscriber closed while lagged must drain retained events before Closed"
    );
}

struct MockIgnore {
    invalidating: PathBuf,
    failing_refresh: PathBuf,
}

impl WatchIgnore for MockIgnore {
    fn refresh_for_event<'a>(&'a self, paths: &'a [PathBuf]) -> WatchIgnoreRefreshFuture<'a> {
        if paths.iter().any(|path| path == &self.failing_refresh) {
            return Box::pin(async {
                let handle =
                    tokio::spawn(async { std::future::pending::<WatchIgnoreRefresh>().await });
                handle.abort();
                handle.await
            });
        }
        let invalidates_consumers = paths.iter().any(|path| path == &self.invalidating);
        Box::pin(async move {
            Ok(WatchIgnoreRefresh {
                invalidates_consumers,
                previous_controls: None,
            })
        })
    }

    fn control_paths(&self) -> Vec<PathBuf> {
        Vec::new()
    }

    fn is_relevant(&self, _path: &Path, _is_dir: bool) -> bool {
        true
    }

    fn should_refresh(&self, path: &Path) -> bool {
        path == self.invalidating || path == self.failing_refresh
    }

    fn into_any(self: Arc<Self>) -> Arc<dyn std::any::Any + Send + Sync> {
        self
    }
}

struct OtherIgnore;

impl WatchIgnore for OtherIgnore {
    fn refresh_for_event<'a>(&'a self, _paths: &'a [PathBuf]) -> WatchIgnoreRefreshFuture<'a> {
        Box::pin(async {
            Ok(WatchIgnoreRefresh {
                invalidates_consumers: false,
                previous_controls: None,
            })
        })
    }

    fn control_paths(&self) -> Vec<PathBuf> {
        Vec::new()
    }

    fn is_relevant(&self, _path: &Path, _is_dir: bool) -> bool {
        true
    }

    fn should_refresh(&self, _path: &Path) -> bool {
        false
    }

    fn into_any(self: Arc<Self>) -> Arc<dyn std::any::Any + Send + Sync> {
        self
    }
}

#[derive(Debug, Clone, Copy)]
enum IgnoreChannelOp {
    Subscribe(ScopeSpec),
    ReplaceSub {
        idx: usize,
        scope: ScopeSpec,
        drop_first: bool,
    },
    DropSub(usize),
    SendNormal(u8),
    SendRescan(u8),
    SendInvalidating(u8),
    SendRefreshFailure(u8),
    SendError,
    DrainSub {
        idx: usize,
        max_items: usize,
    },
    DropSender,
}

fn ignore_channel_op_strategy() -> impl Strategy<Value = IgnoreChannelOp> {
    prop_oneof![
        3 => scope_strategy().prop_map(IgnoreChannelOp::Subscribe),
        2 => (0usize..4, scope_strategy(), any::<bool>()).prop_map(
            |(idx, scope, drop_first)| IgnoreChannelOp::ReplaceSub {
                idx,
                scope,
                drop_first,
            },
        ),
        2 => (0usize..4).prop_map(IgnoreChannelOp::DropSub),
        4 => (1u8..=FULL_PATH_MASK).prop_map(IgnoreChannelOp::SendNormal),
        2 => (0u8..=FULL_PATH_MASK).prop_map(IgnoreChannelOp::SendRescan),
        3 => (0u8..=FULL_PATH_MASK).prop_map(IgnoreChannelOp::SendInvalidating),
        2 => (1u8..=FULL_PATH_MASK).prop_map(IgnoreChannelOp::SendRefreshFailure),
        2 => Just(IgnoreChannelOp::SendError),
        4 => (0usize..4, 1usize..=8).prop_map(|(idx, max_items)| IgnoreChannelOp::DrainSub { idx, max_items }),
        1 => Just(IgnoreChannelOp::DropSender),
    ]
}

async fn run_ignore_channel_sequence(ops: &[IgnoreChannelOp]) {
    let invalidating = PathBuf::from("repo/.gitignore");
    let failing_refresh = PathBuf::from("repo/.refresh_err");
    let ignore = Arc::new(MockIgnore {
        invalidating: invalidating.clone(),
        failing_refresh: failing_refresh.clone(),
    });
    let (sender, source) = WatchSource::channel_with_ignore(ignore.clone());
    assert!(Arc::ptr_eq(
        &source.repository_ignore::<MockIgnore>().unwrap(),
        &ignore
    ));
    assert!(source.repository_ignore::<OtherIgnore>().is_none());

    let mut sender = Some(sender);
    let mut subs: Vec<ActiveSub> = Vec::new();
    let mut seq = 0u64;

    for &op in ops {
        match op {
            IgnoreChannelOp::Subscribe(scope) => {
                if subs.len() < 5 {
                    match bounded(
                        source.subscribe(scope.to_watch_scope(None)),
                        "ignore channel subscribe",
                    )
                    .await
                    {
                        Ok(sub) => {
                            assert!(sender.is_some());
                            subs.push(ActiveSub::new(sub, scope, None));
                        }
                        Err(error) => {
                            assert!(sender.is_none());
                            assert!(matches!(error, SubscribeError::Closed));
                        }
                    }
                }
            }
            IgnoreChannelOp::ReplaceSub {
                idx,
                scope,
                drop_first,
            } => {
                if !subs.is_empty() {
                    let pos = idx % subs.len();
                    if drop_first {
                        subs.remove(pos);
                    }
                    match bounded(
                        source.subscribe(scope.to_watch_scope(None)),
                        "ignore channel replace subscribe",
                    )
                    .await
                    {
                        Ok(sub) => {
                            assert!(sender.is_some());
                            subs.push(ActiveSub::new(sub, scope, None));
                        }
                        Err(error) => {
                            assert!(sender.is_none());
                            assert!(matches!(error, SubscribeError::Closed));
                        }
                    }
                    if !drop_first {
                        subs.remove(pos);
                    }
                }
            }
            IgnoreChannelOp::DropSub(idx) => {
                if !subs.is_empty() {
                    let pos = idx % subs.len();
                    subs.remove(pos);
                }
            }
            IgnoreChannelOp::SendNormal(mask) => {
                if let Some(tx) = sender.as_ref() {
                    assert_eq!(tx.receiver_count(), subs.len());
                    let current = seq;
                    seq += 1;
                    let paths: Vec<PathBuf> = (0..PATH_COUNT)
                        .filter(|bit| (mask & (1u8 << bit)) != 0)
                        .map(|bit| event_path(bit, current))
                        .collect();
                    let mut event = Event::new(EventKind::Modify(ModifyKind::Any));
                    for path in &paths {
                        event = event.add_path(path.clone());
                    }
                    bounded(tx.send(Ok(event)), "send normal event")
                        .await
                        .unwrap();
                    for sub in &mut subs {
                        let filtered = sub.scope.filter_paths(&paths);
                        if !filtered.is_empty() {
                            sub.push(ExpectedDelivery::Event(filtered));
                        }
                    }
                }
            }
            IgnoreChannelOp::SendRescan(mask) => {
                if let Some(tx) = sender.as_ref() {
                    let current = seq;
                    seq += 1;
                    let mut event = Event::new(EventKind::Other).set_flag(Flag::Rescan);
                    for bit in 0..PATH_COUNT {
                        if (mask & (1u8 << bit)) != 0 {
                            event = event.add_path(event_path(bit, current));
                        }
                    }
                    if event.paths.is_empty() {
                        event = event.add_path(PathBuf::from("outside-scope"));
                    }
                    bounded(tx.send(Ok(event)), "send rescan event")
                        .await
                        .unwrap();
                    for sub in &mut subs {
                        sub.push(ExpectedDelivery::Invalidation);
                    }
                }
            }
            IgnoreChannelOp::SendInvalidating(mask) => {
                if let Some(tx) = sender.as_ref() {
                    let current = seq;
                    seq += 1;
                    let mut event = Event::new(EventKind::Modify(ModifyKind::Any))
                        .add_path(invalidating.clone());
                    for bit in 0..PATH_COUNT {
                        if (mask & (1u8 << bit)) != 0 {
                            event = event.add_path(event_path(bit, current));
                        }
                    }
                    bounded(tx.send(Ok(event)), "send invalidating event")
                        .await
                        .unwrap();
                    for sub in &mut subs {
                        sub.push(ExpectedDelivery::Invalidation);
                    }
                }
            }
            IgnoreChannelOp::SendRefreshFailure(mask) => {
                if let Some(tx) = sender.as_ref() {
                    let current = seq;
                    seq += 1;
                    let mut paths = vec![failing_refresh.clone()];
                    for bit in 0..PATH_COUNT {
                        if (mask & (1u8 << bit)) != 0 {
                            paths.push(event_path(bit, current));
                        }
                    }
                    let mut event = Event::new(EventKind::Modify(ModifyKind::Any));
                    for path in &paths {
                        event = event.add_path(path.clone());
                    }
                    bounded(tx.send(Ok(event)), "send refresh-failure event")
                        .await
                        .unwrap();
                    for sub in &mut subs {
                        let filtered = sub.scope.filter_paths(&paths);
                        if !filtered.is_empty() {
                            sub.push(ExpectedDelivery::Event(filtered));
                        }
                    }
                }
            }
            IgnoreChannelOp::SendError => {
                if let Some(tx) = sender.as_ref() {
                    let current = seq;
                    seq += 1;
                    let tag = format!("channel-err-{current}");
                    bounded(
                        tx.send(Err(NotifyError::from(notify::Error::generic(&tag)))),
                        "send notify error",
                    )
                    .await
                    .unwrap();
                    for sub in &mut subs {
                        sub.push(ExpectedDelivery::NonInvalidation(tag.clone()));
                    }
                }
            }
            IgnoreChannelOp::DrainSub { idx, max_items } => {
                if !subs.is_empty() {
                    let pos = idx % subs.len();
                    let closed = sender.is_none();
                    for _ in 0..max_items {
                        if !subs[pos].assert_next(closed) {
                            break;
                        }
                    }
                }
            }
            IgnoreChannelOp::DropSender => {
                sender = None;
            }
        }
        if let Some(tx) = sender.as_ref() {
            assert_eq!(tx.receiver_count(), subs.len());
        }
    }

    drop(sender);
    for sub in &mut subs {
        sub.drain_all(true);
    }
    assert!(matches!(
        bounded(
            source.subscribe(WatchScope::all()),
            "subscribe after sender drop"
        )
        .await,
        Err(SubscribeError::Closed)
    ));
}

#[tokio::test]
async fn source_state_lifecycle_table() {
    tokio::task::unconstrained(async {
        #[derive(Clone, Copy, Debug)]
        enum StartupOutcome {
            Ready,
            Failed,
            Closed,
            DropReadySender,
        }

        for outcome in [
            StartupOutcome::Ready,
            StartupOutcome::Failed,
            StartupOutcome::Closed,
            StartupOutcome::DropReadySender,
        ] {
            let mut harness = SourceHarness::new(false);
            harness
                .subscribe(
                    ScopeSpec::Predicate(0b00_0001),
                    InterestSpec::Fresh(0b00_0001),
                )
                .await;
            harness.flush_interest(0);
            assert_eq!(harness.driver.applied, paths_from_mask(0b00_0001));

            match outcome {
                StartupOutcome::Ready => {
                    harness.become_ready().await;
                    assert_eq!(harness.active_subs.len(), 1);
                    harness.route_event_op(0b00_0001, false);
                    harness.drain_sub(0, 4);
                    harness
                        .subscribe(
                            ScopeSpec::Predicate(0b00_0010),
                            InterestSpec::Fresh(0b00_0010),
                        )
                        .await;
                    harness.flush_interest(1);
                    assert_eq!(harness.driver.applied, paths_from_mask(0b00_0011));
                    harness.route_event_op(0b00_0011, false);
                    harness.drain_sub(0, 4);
                    harness.drain_sub(1, 4);
                    harness.route_error_op(true);
                    harness.close_source().await;
                    harness.verify_all_drain_to_terminal().await;
                    assert!(harness.driver.applied.is_empty());
                }
                StartupOutcome::Failed => {
                    harness.fail_startup().await;
                    harness.subscribe(ScopeSpec::All, InterestSpec::None).await;
                    harness.flush_interest(0);
                    assert!(harness.driver.applied.is_empty());
                }
                StartupOutcome::Closed => {
                    harness.close_source().await;
                    harness.subscribe(ScopeSpec::All, InterestSpec::None).await;
                    harness.flush_interest(0);
                    assert!(harness.driver.applied.is_empty());
                }
                StartupOutcome::DropReadySender => {
                    harness.ready_tx = None;
                    harness.registry.close();
                    harness.lifecycle = LifecycleModel::Closed;
                    for mut pending in harness.pending_subs.drain(..) {
                        let error = match pending
                            .future
                            .as_mut()
                            .now_or_never()
                            .expect("pending subscriber must resolve when ready sender drops")
                        {
                            Ok(_) => panic!("expected Closed error"),
                            Err(error) => error,
                        };
                        assert!(matches!(error, SubscribeError::Closed));
                    }
                    assert!(matches!(
                        bounded(harness.source.ready(), "ready() after sender drop").await,
                        Err(SubscribeError::Closed)
                    ));
                    harness.subscribe(ScopeSpec::All, InterestSpec::None).await;
                }
            }
        }

        let (sender, source) = WatchSource::channel();
        assert!(source.repository_ignore::<MockIgnore>().is_none());
        assert_eq!(sender.receiver_count(), 0);
        let mut sub = bounded(source.subscribe(WatchScope::all()), "channel subscribe")
            .await
            .unwrap();
        assert_eq!(sender.receiver_count(), 1);
        bounded(
            sender.send(Ok(
                Event::new(EventKind::Create(CreateKind::File)).add_path(event_path(0, 1))
            )),
            "channel send",
        )
        .await
        .unwrap();
        drop(sender);
        let event = sub
            .recv()
            .now_or_never()
            .expect("buffered channel event must be immediately ready")
            .unwrap()
            .unwrap();
        assert_eq!(event.paths, vec![event_path(0, 1)]);
        assert!(matches!(
            sub.recv()
                .now_or_never()
                .expect("Closed must be immediately ready after sender drop"),
            Err(broadcast::error::RecvError::Closed)
        ));
        assert!(matches!(
            bounded(
                source.subscribe(WatchScope::all()),
                "late channel subscribe"
            )
            .await,
            Err(SubscribeError::Closed)
        ));
    })
    .await;
}

#[tokio::test]
async fn watch_interest_flush_and_noop_refresh_contracts() {
    tokio::task::unconstrained(async {
        let detached = WatchInterest::new();
        detached.replace([root_path(0)]);
        detached.extend([root_path(1)]);
        assert!(detached.flush().now_or_never().is_some());

        let (control_tx, mut control_rx) = mpsc::unbounded_channel();
        let registry = Arc::new(SubscriptionRegistry::new(Some(control_tx)));
        let (_ready_tx, ready_rx) = watch::channel(SourceState::Ready);
        let source = WatchSource {
            ready: ready_rx,
            registry: registry.clone(),
            repository_ignore: None,
        };

        let shared = WatchInterest::new();
        shared.replace([root_path(0), root_path(1)]);
        let sub_a = bounded(
            source.subscribe(WatchScope::all().with_physical_interest(shared.clone())),
            "subscribe sub_a",
        )
        .await
        .unwrap();
        assert!(control_rx.try_recv().is_ok());
        assert!(control_rx.try_recv().is_err());

        shared.replace([root_path(1), root_path(0)]);
        shared.extend([root_path(0)]);
        assert!(control_rx.try_recv().is_err());

        shared.extend([root_path(2)]);
        assert!(control_rx.try_recv().is_ok());
        assert_eq!(
            registry
                .physical_paths()
                .into_iter()
                .collect::<BTreeSet<_>>(),
            paths_from_mask(0b00_0111)
        );

        let sub_b = bounded(
            source.subscribe(WatchScope::all().with_physical_interest(shared.clone())),
            "subscribe sub_b",
        )
        .await
        .unwrap();
        assert!(control_rx.try_recv().is_ok());
        drop(sub_a);
        assert!(control_rx.try_recv().is_ok());
        assert_eq!(
            registry
                .physical_paths()
                .into_iter()
                .collect::<BTreeSet<_>>(),
            paths_from_mask(0b00_0111)
        );

        drop(sub_b);
        assert!(control_rx.try_recv().is_ok());
        assert!(registry.physical_paths().is_empty());

        let mut flush_fut = Box::pin(shared.flush());
        assert!(flush_fut.as_mut().now_or_never().is_none());
        drop(control_rx);
        assert!(flush_fut.as_mut().now_or_never().is_some());

        shared.replace([root_path(3)]);
        assert!(shared.flush().now_or_never().is_some());
    })
    .await;
}

proptest! {
    #![proptest_config(proptest_config(DEFAULT_SOURCE_CASES))]

    #[test]
    fn watch_source_sequences_match_model(
        start_ready in any::<bool>(),
        ops in prop::collection::vec(source_op_strategy(), 1..=32)
    ) {
        block_on_current_thread(run_source_sequence(start_ready, &ops));
    }
}

proptest! {
    #![proptest_config(proptest_config(DEFAULT_REPLACEMENT_CASES))]

    #[test]
    fn watch_source_acknowledged_replacement_updates_interest_and_delivery(
        case in replacement_case_strategy()
    ) {
        block_on_current_thread(run_acknowledged_replacement_case(&case));
    }
}

proptest! {
    #![proptest_config(proptest_config(DEFAULT_LAG_CASES))]

    #[test]
    fn watch_source_lag_and_recovery_sequences(
        matching_bucket in 0usize..PATH_COUNT,
        initial_overflow in 1usize..=48,
        ops in prop::collection::vec(lag_op_strategy(), 1..=20)
    ) {
        block_on_current_thread(run_lag_sequence(matching_bucket, initial_overflow, &ops));
    }
}

proptest! {
    #![proptest_config(proptest_config(DEFAULT_IGNORE_CASES))]

    #[test]
    fn watch_source_ignore_channel_sequences(
        ops in prop::collection::vec(ignore_channel_op_strategy(), 1..=32)
    ) {
        block_on_current_thread(run_ignore_channel_sequence(&ops));
    }
}

proptest! {
    #![proptest_config(proptest_config(EXTENDED_SOURCE_CASES))]

    #[test]
    #[ignore = "extended WatchSource state-machine exploration; run with --ignored"]
    fn watch_source_sequences_match_model_extended(
        start_ready in any::<bool>(),
        ops in prop::collection::vec(source_op_strategy(), 1..=64)
    ) {
        block_on_current_thread(run_source_sequence(start_ready, &ops));
    }
}

proptest! {
    #![proptest_config(proptest_config(EXTENDED_REPLACEMENT_CASES))]

    #[test]
    #[ignore = "extended WatchSource replacement exploration; run with --ignored"]
    fn watch_source_acknowledged_replacement_updates_interest_and_delivery_extended(
        case in replacement_case_strategy()
    ) {
        block_on_current_thread(run_acknowledged_replacement_case(&case));
    }
}

proptest! {
    #![proptest_config(proptest_config(EXTENDED_LAG_CASES))]

    #[test]
    #[ignore = "extended WatchSource lag and recovery exploration; run with --ignored"]
    fn watch_source_lag_and_recovery_sequences_extended(
        matching_bucket in 0usize..PATH_COUNT,
        initial_overflow in 1usize..=48,
        ops in prop::collection::vec(lag_op_strategy(), 1..=40)
    ) {
        block_on_current_thread(run_lag_sequence(matching_bucket, initial_overflow, &ops));
    }
}

proptest! {
    #![proptest_config(proptest_config(EXTENDED_IGNORE_CASES))]

    #[test]
    #[ignore = "extended WatchSource ignore channel exploration; run with --ignored"]
    fn watch_source_ignore_channel_sequences_extended(
        ops in prop::collection::vec(ignore_channel_op_strategy(), 1..=64)
    ) {
        block_on_current_thread(run_ignore_channel_sequence(&ops));
    }
}
