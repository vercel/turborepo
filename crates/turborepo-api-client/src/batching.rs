//! One batching worker for background uploads.
//!
//! Telemetry and analytics both buffer events on an unbounded channel and send
//! them in batches through their own clients. They keep separate senders and
//! clients because they reach different backends; the queue, buffering, flush
//! triggers, and shutdown drain live here once.

use std::{future::Future, time::Duration};

use tokio::{
    select,
    sync::{mpsc, oneshot},
    task::JoinHandle,
};

/// An idle interval that never fires during a run.
const NO_TIMEOUT: Duration = Duration::from_secs(24 * 60 * 60);

/// How the worker empties the channel when it shuts down.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseDrain {
    /// Take the events that are queued when the shutdown is observed.
    TryRecv,
    /// Stop accepting new events, then drain everything that was queued.
    CloseThenRecv,
}

/// When the worker flushes, and how it shuts down.
#[derive(Debug, Clone, Copy)]
pub struct BatchPolicy {
    /// Flush as soon as the buffer holds this many events.
    pub threshold: usize,
    /// Flush a partial buffer after this idle time. `None` waits for the next
    /// batch to fill or for shutdown.
    pub idle_timeout: Option<Duration>,
    /// How queued events are collected at shutdown.
    pub close_drain: CloseDrain,
    /// Wait for in-flight uploads after the final flush.
    pub await_in_flight: bool,
}

/// The backend half of a batch worker.
pub trait BatchSender<T: Send + 'static>: Send + Sync + 'static {
    /// Start sending one batch. The sender owns the request lifecycle.
    fn send_batch(&self, batch: Vec<T>);

    /// Reap finished uploads. Called before each flush.
    fn reap(&self) {}

    /// Wait for in-flight uploads after the final flush.
    fn finish(&self) -> impl Future<Output = ()> + Send {
        async {}
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WorkerPhase {
    Open,
    Closing,
    Finished,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IdleTimer {
    Unchanged,
    Arm(Duration),
    Disarm,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum WorkerInput<T> {
    Event(T),
    IdleTimeout,
    ChannelClosed,
    ShutdownRequested,
    DrainedEvent(T),
    DrainComplete,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Transition<T> {
    reap: bool,
    flush: Option<Vec<T>>,
    timer: IdleTimer,
    start_drain: Option<CloseDrain>,
    finish: bool,
}

impl<T> Transition<T> {
    fn none() -> Self {
        Self {
            reap: false,
            flush: None,
            timer: IdleTimer::Unchanged,
            start_drain: None,
            finish: false,
        }
    }
}

struct WorkerState<T> {
    phase: WorkerPhase,
    buffer: Vec<T>,
    policy: BatchPolicy,
}

impl<T> WorkerState<T> {
    fn new(policy: BatchPolicy) -> Self {
        Self {
            phase: WorkerPhase::Open,
            buffer: Vec::new(),
            policy,
        }
    }

    #[cfg(test)]
    fn phase(&self) -> WorkerPhase {
        self.phase
    }

    fn policy(&self) -> BatchPolicy {
        self.policy
    }

    fn take_flush(&mut self) -> Option<Vec<T>> {
        (!self.buffer.is_empty()).then(|| std::mem::take(&mut self.buffer))
    }

    fn step(&mut self, input: WorkerInput<T>) -> Transition<T> {
        match (self.phase, input) {
            (WorkerPhase::Open, WorkerInput::Event(event)) => {
                self.buffer.push(event);
                if self.buffer.len() >= self.policy.threshold {
                    Transition {
                        reap: true,
                        flush: self.take_flush(),
                        timer: if self.policy.idle_timeout.is_some() {
                            IdleTimer::Disarm
                        } else {
                            IdleTimer::Unchanged
                        },
                        start_drain: None,
                        finish: false,
                    }
                } else {
                    Transition {
                        reap: false,
                        flush: None,
                        timer: self
                            .policy
                            .idle_timeout
                            .map_or(IdleTimer::Unchanged, IdleTimer::Arm),
                        start_drain: None,
                        finish: false,
                    }
                }
            }
            (WorkerPhase::Open, WorkerInput::IdleTimeout) => Transition {
                reap: true,
                flush: self.take_flush(),
                timer: IdleTimer::Disarm,
                start_drain: None,
                finish: false,
            },
            (WorkerPhase::Open, WorkerInput::ChannelClosed | WorkerInput::ShutdownRequested) => {
                self.phase = WorkerPhase::Closing;
                Transition {
                    reap: false,
                    flush: None,
                    timer: if self.policy.idle_timeout.is_some() {
                        IdleTimer::Disarm
                    } else {
                        IdleTimer::Unchanged
                    },
                    start_drain: Some(self.policy.close_drain),
                    finish: false,
                }
            }
            (WorkerPhase::Closing, WorkerInput::DrainedEvent(event)) => {
                self.buffer.push(event);
                if self.buffer.len() >= self.policy.threshold {
                    Transition {
                        reap: true,
                        flush: self.take_flush(),
                        timer: IdleTimer::Unchanged,
                        start_drain: None,
                        finish: false,
                    }
                } else {
                    Transition::none()
                }
            }
            (WorkerPhase::Closing, WorkerInput::DrainComplete) => {
                self.phase = WorkerPhase::Finished;
                Transition {
                    reap: true,
                    flush: self.take_flush(),
                    timer: IdleTimer::Unchanged,
                    start_drain: None,
                    finish: self.policy.await_in_flight,
                }
            }
            (WorkerPhase::Open, WorkerInput::DrainedEvent(_) | WorkerInput::DrainComplete)
            | (
                WorkerPhase::Closing,
                WorkerInput::Event(_)
                | WorkerInput::IdleTimeout
                | WorkerInput::ChannelClosed
                | WorkerInput::ShutdownRequested,
            )
            | (WorkerPhase::Finished, _) => Transition::none(),
        }
    }
}

/// A background task that buffers `T` events and hands them to `S` in batches.
pub struct BatchWorker<T, S> {
    rx: mpsc::UnboundedReceiver<T>,
    exit_ch: oneshot::Sender<()>,
    sender: S,
    state: WorkerState<T>,
}

impl<T: Send + 'static, S: BatchSender<T>> BatchWorker<T, S> {
    /// Start the worker on the current tokio runtime.
    pub fn start(
        rx: mpsc::UnboundedReceiver<T>,
        exit_ch: oneshot::Sender<()>,
        sender: S,
        policy: BatchPolicy,
    ) -> JoinHandle<()> {
        let worker = Self {
            rx,
            exit_ch,
            sender,
            state: WorkerState::new(policy),
        };
        tokio::spawn(worker.run())
    }

    async fn run(mut self) {
        let drain = match self.state.policy().idle_timeout {
            Some(_) => {
                let mut timeout = Box::pin(tokio::time::sleep(NO_TIMEOUT));
                loop {
                    let input = select! {
                        biased;
                        event = self.rx.recv() => match event {
                            Some(event) => WorkerInput::Event(event),
                            None => WorkerInput::ChannelClosed,
                        },
                        _ = &mut timeout => WorkerInput::IdleTimeout,
                        _ = self.exit_ch.closed() => WorkerInput::ShutdownRequested,
                    };
                    let transition = self.state.step(input);
                    self.apply_batch(transition.reap, transition.flush);
                    match transition.timer {
                        IdleTimer::Unchanged => {}
                        IdleTimer::Arm(duration) => {
                            timeout = Box::pin(tokio::time::sleep(duration))
                        }
                        IdleTimer::Disarm => timeout = Box::pin(tokio::time::sleep(NO_TIMEOUT)),
                    }
                    if let Some(drain) = transition.start_drain {
                        break drain;
                    }
                }
            }
            None => loop {
                let input = select! {
                    biased;
                    event = self.rx.recv() => match event {
                        Some(event) => WorkerInput::Event(event),
                        None => WorkerInput::ChannelClosed,
                    },
                    _ = self.exit_ch.closed() => WorkerInput::ShutdownRequested,
                };
                let transition = self.state.step(input);
                self.apply_batch(transition.reap, transition.flush);
                if let Some(drain) = transition.start_drain {
                    break drain;
                }
            },
        };

        match drain {
            CloseDrain::TryRecv => {
                while let Ok(event) = self.rx.try_recv() {
                    let transition = self.state.step(WorkerInput::DrainedEvent(event));
                    self.apply_batch(transition.reap, transition.flush);
                }
            }
            CloseDrain::CloseThenRecv => {
                self.rx.close();
                while let Some(event) = self.rx.recv().await {
                    let transition = self.state.step(WorkerInput::DrainedEvent(event));
                    self.apply_batch(transition.reap, transition.flush);
                }
            }
        }

        let final_transition = self.state.step(WorkerInput::DrainComplete);
        self.apply_batch(final_transition.reap, final_transition.flush);
        if final_transition.finish {
            self.sender.finish().await;
        }
    }

    fn apply_batch(&self, reap: bool, flush: Option<Vec<T>>) {
        if reap {
            self.sender.reap();
        }
        if let Some(events) = flush {
            self.sender.send_batch(events);
        }
    }
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used)]
mod tests {
    use std::{
        sync::{
            Arc, Mutex,
            atomic::{AtomicUsize, Ordering},
        },
        time::Duration,
    };

    use proptest::prelude::*;
    use tokio::sync::{Notify, mpsc, oneshot};

    use super::{
        BatchPolicy, BatchSender, BatchWorker, CloseDrain, IdleTimer, Transition, WorkerInput,
        WorkerPhase, WorkerState,
    };

    fn policy(
        threshold: usize,
        idle_timeout: Option<Duration>,
        close_drain: CloseDrain,
        await_in_flight: bool,
    ) -> BatchPolicy {
        BatchPolicy {
            threshold,
            idle_timeout,
            close_drain,
            await_in_flight,
        }
    }

    #[test]
    fn open_phase_transition_table() {
        let idle = Duration::from_millis(50);

        for (idle_timeout, expected_arm, expected_disarm) in [
            (None, IdleTimer::Unchanged, IdleTimer::Unchanged),
            (Some(idle), IdleTimer::Arm(idle), IdleTimer::Disarm),
        ] {
            let mut state = WorkerState::new(policy(2, idle_timeout, CloseDrain::TryRecv, false));
            assert_eq!(state.phase(), WorkerPhase::Open);

            // Out-of-phase inputs do not change state or flush.
            assert_eq!(
                state.step(WorkerInput::DrainedEvent(99)),
                Transition::none()
            );
            assert_eq!(state.step(WorkerInput::DrainComplete), Transition::none());
            assert_eq!(state.phase(), WorkerPhase::Open);

            // Idle timeout with empty buffer reaps and disarms without sending a batch.
            assert_eq!(
                state.step(WorkerInput::IdleTimeout),
                Transition {
                    reap: true,
                    flush: None,
                    timer: IdleTimer::Disarm,
                    start_drain: None,
                    finish: false,
                }
            );

            // Below threshold buffers and arms idle timer when configured.
            assert_eq!(
                state.step(WorkerInput::Event(1)),
                Transition {
                    reap: false,
                    flush: None,
                    timer: expected_arm,
                    start_drain: None,
                    finish: false,
                }
            );

            // Reaching threshold flushes buffered events and disarms idle timer.
            assert_eq!(
                state.step(WorkerInput::Event(2)),
                Transition {
                    reap: true,
                    flush: Some(vec![1, 2]),
                    timer: expected_disarm,
                    start_drain: None,
                    finish: false,
                }
            );

            // Idle timeout flushes partial buffer once; a second timeout does not
            // duplicate.
            assert_eq!(state.step(WorkerInput::Event(3)).flush, None);
            assert_eq!(
                state.step(WorkerInput::IdleTimeout),
                Transition {
                    reap: true,
                    flush: Some(vec![3]),
                    timer: IdleTimer::Disarm,
                    start_drain: None,
                    finish: false,
                }
            );
            assert_eq!(state.step(WorkerInput::IdleTimeout).flush, None);
        }

        // Both shutdown triggers move Open -> Closing with the configured drain mode.
        for (trigger, drain) in [
            (WorkerInput::ChannelClosed, CloseDrain::TryRecv),
            (WorkerInput::ShutdownRequested, CloseDrain::CloseThenRecv),
        ] {
            let mut state = WorkerState::new(policy(2, Some(idle), drain, true));
            state.step(WorkerInput::Event(1));
            assert_eq!(
                state.step(trigger),
                Transition {
                    reap: false,
                    flush: None,
                    timer: IdleTimer::Disarm,
                    start_drain: Some(drain),
                    finish: false,
                }
            );
            assert_eq!(state.phase(), WorkerPhase::Closing);
        }
    }

    #[test]
    fn closing_phase_transition_table() {
        for await_in_flight in [false, true] {
            let mut state =
                WorkerState::new(policy(2, None, CloseDrain::CloseThenRecv, await_in_flight));
            state.step(WorkerInput::Event(1));
            state.step(WorkerInput::ShutdownRequested);
            assert_eq!(state.phase(), WorkerPhase::Closing);

            // Open-phase inputs and duplicate shutdowns are ignored while closing.
            for ignored in [
                WorkerInput::Event(99),
                WorkerInput::IdleTimeout,
                WorkerInput::ChannelClosed,
                WorkerInput::ShutdownRequested,
            ] {
                assert_eq!(state.step(ignored), Transition::none());
                assert_eq!(state.phase(), WorkerPhase::Closing);
            }

            // Drained events continue filling and flushing at threshold.
            assert_eq!(
                state.step(WorkerInput::DrainedEvent(2)),
                Transition {
                    reap: true,
                    flush: Some(vec![1, 2]),
                    timer: IdleTimer::Unchanged,
                    start_drain: None,
                    finish: false,
                }
            );
            assert_eq!(state.step(WorkerInput::DrainedEvent(3)), Transition::none());

            // DrainComplete flushes remainder once, requests finish iff configured, and
            // finishes.
            assert_eq!(
                state.step(WorkerInput::DrainComplete),
                Transition {
                    reap: true,
                    flush: Some(vec![3]),
                    timer: IdleTimer::Unchanged,
                    start_drain: None,
                    finish: await_in_flight,
                }
            );
            assert_eq!(state.phase(), WorkerPhase::Finished);
        }

        // Empty buffer on DrainComplete skips flush without suppressing finish.
        let mut empty = WorkerState::<usize>::new(policy(2, None, CloseDrain::TryRecv, true));
        empty.step(WorkerInput::ChannelClosed);
        assert_eq!(
            empty.step(WorkerInput::DrainComplete),
            Transition {
                reap: true,
                flush: None,
                timer: IdleTimer::Unchanged,
                start_drain: None,
                finish: true,
            }
        );
        assert_eq!(empty.phase(), WorkerPhase::Finished);
    }

    #[test]
    fn finished_phase_is_terminal() {
        let mut state = WorkerState::new(policy(
            1,
            Some(Duration::from_millis(10)),
            CloseDrain::CloseThenRecv,
            true,
        ));
        state.step(WorkerInput::ShutdownRequested);
        state.step(WorkerInput::DrainComplete);
        assert_eq!(state.phase(), WorkerPhase::Finished);

        for input in [
            WorkerInput::Event(1),
            WorkerInput::IdleTimeout,
            WorkerInput::ChannelClosed,
            WorkerInput::ShutdownRequested,
            WorkerInput::DrainedEvent(2),
            WorkerInput::DrainComplete,
        ] {
            assert_eq!(state.step(input), Transition::none());
            assert_eq!(state.phase(), WorkerPhase::Finished);
        }
    }

    #[derive(Clone, Debug)]
    enum StateStep {
        Event,
        IdleTimeout,
        ChannelClosed,
        ShutdownRequested,
        DrainedEvent,
        DrainComplete,
    }

    fn policy_strategy() -> impl Strategy<Value = BatchPolicy> {
        (
            1usize..=5,
            prop_oneof![Just(None), Just(Some(Duration::from_millis(50)))],
            prop_oneof![Just(CloseDrain::TryRecv), Just(CloseDrain::CloseThenRecv)],
            any::<bool>(),
        )
            .prop_map(|(threshold, idle_timeout, close_drain, await_in_flight)| {
                BatchPolicy {
                    threshold,
                    idle_timeout,
                    close_drain,
                    await_in_flight,
                }
            })
    }

    fn state_step_strategy() -> impl Strategy<Value = StateStep> {
        prop_oneof![
            4 => Just(StateStep::Event),
            2 => Just(StateStep::IdleTimeout),
            1 => Just(StateStep::ChannelClosed),
            1 => Just(StateStep::ShutdownRequested),
            2 => Just(StateStep::DrainedEvent),
            2 => Just(StateStep::DrainComplete),
        ]
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(64))]

        #[test]
        fn state_histories_deliver_accepted_events_once_without_duplicate_flush(
            policy in policy_strategy(),
            steps in prop::collection::vec(state_step_strategy(), 1..48),
        ) {
            let mut state = WorkerState::new(policy);
            let mut next_id = 0usize;
            let mut accepted = Vec::new();
            let mut delivered = Vec::new();
            let mut finish_count = 0usize;
            let mut drain_starts = 0usize;

            let phase_rank = |phase| match phase {
                WorkerPhase::Open => 0u8,
                WorkerPhase::Closing => 1,
                WorkerPhase::Finished => 2,
            };

            let mut max_phase = 0u8;
            for step in steps {
                let phase_before = state.phase();
                let input = match step {
                    StateStep::Event => {
                        let id = next_id;
                        next_id += 1;
                        if phase_before == WorkerPhase::Open {
                            accepted.push(id);
                        }
                        WorkerInput::Event(id)
                    }
                    StateStep::IdleTimeout => WorkerInput::IdleTimeout,
                    StateStep::ChannelClosed => WorkerInput::ChannelClosed,
                    StateStep::ShutdownRequested => WorkerInput::ShutdownRequested,
                    StateStep::DrainedEvent => {
                        let id = next_id;
                        next_id += 1;
                        if phase_before == WorkerPhase::Closing {
                            accepted.push(id);
                        }
                        WorkerInput::DrainedEvent(id)
                    }
                    StateStep::DrainComplete => WorkerInput::DrainComplete,
                };

                let transition = state.step(input);
                let rank = phase_rank(state.phase());
                prop_assert!(rank >= max_phase, "phase moved backwards");
                max_phase = rank;

                if phase_before == WorkerPhase::Finished {
                    prop_assert_eq!(&transition, &Transition::none());
                }
                if let Some(batch) = transition.flush {
                    prop_assert!(!batch.is_empty());
                    prop_assert!(batch.len() <= policy.threshold);
                    delivered.extend(batch);
                }
                if transition.start_drain.is_some() {
                    drain_starts += 1;
                }
                if transition.finish {
                    finish_count += 1;
                }
            }

            // Finish any open or closing history to observe final delivery.
            if state.phase() == WorkerPhase::Open {
                let transition = state.step(WorkerInput::ShutdownRequested);
                prop_assert_eq!(transition.start_drain, Some(policy.close_drain));
                drain_starts += 1;
            }
            if state.phase() == WorkerPhase::Closing {
                let transition = state.step(WorkerInput::DrainComplete);
                if let Some(batch) = transition.flush {
                    prop_assert!(!batch.is_empty());
                    prop_assert!(batch.len() <= policy.threshold);
                    delivered.extend(batch);
                }
                if transition.finish {
                    finish_count += 1;
                }
            }

            // A duplicate DrainComplete after Finished must be a no-op.
            prop_assert_eq!(state.step(WorkerInput::DrainComplete), Transition::none());
            prop_assert_eq!(delivered, accepted);
            prop_assert_eq!(drain_starts, 1);
            prop_assert_eq!(finish_count, usize::from(policy.await_in_flight));
        }
    }

    #[derive(Clone, Default)]
    struct RecordingSender {
        batches: Arc<Mutex<Vec<Vec<usize>>>>,
        reaps: Arc<AtomicUsize>,
        finishes: Arc<AtomicUsize>,
        finish_gate: Option<Arc<Notify>>,
        finish_started: Option<Arc<Notify>>,
    }

    impl RecordingSender {
        fn batches(&self) -> Vec<Vec<usize>> {
            self.batches.lock().unwrap().clone()
        }
    }

    impl BatchSender<usize> for RecordingSender {
        fn send_batch(&self, batch: Vec<usize>) {
            self.batches.lock().unwrap().push(batch);
        }

        fn reap(&self) {
            self.reaps.fetch_add(1, Ordering::AcqRel);
        }

        async fn finish(&self) {
            self.finishes.fetch_add(1, Ordering::AcqRel);
            if let Some(started) = &self.finish_started {
                started.notify_one();
            }
            if let Some(gate) = &self.finish_gate {
                gate.notified().await;
            }
        }
    }

    #[derive(Clone, Debug)]
    enum RuntimeStep {
        Send,
        Advance(u64),
        DropSender,
        RequestShutdown,
    }

    fn runtime_step_strategy() -> impl Strategy<Value = RuntimeStep> {
        prop_oneof![
            5 => Just(RuntimeStep::Send),
            3 => prop_oneof![Just(10u64), Just(60u64)].prop_map(RuntimeStep::Advance),
            1 => Just(RuntimeStep::DropSender),
            1 => Just(RuntimeStep::RequestShutdown),
        ]
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(32))]

        #[test]
        fn worker_runtime_histories_preserve_fifo_delivery_and_single_finish(
            policy in policy_strategy(),
            steps in prop::collection::vec(runtime_step_strategy(), 1..32),
        ) {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .start_paused(true)
                .build()
                .unwrap();

            runtime.block_on(async {
                let (tx, rx) = mpsc::unbounded_channel();
                let (cancel_tx, cancel_rx) = oneshot::channel();
                let sender = RecordingSender::default();
                let worker = BatchWorker::start(rx, cancel_tx, sender.clone(), policy);

                let mut tx = Some(tx);
                let mut cancel_rx = Some(cancel_rx);
                let mut sent = Vec::new();
                let mut next_id = 0usize;
                let mut shutdown_signaled = false;

                for step in steps {
                    match step {
                        RuntimeStep::Send => {
                            if let Some(channel) = &tx {
                                let id = next_id;
                                next_id += 1;
                                if channel.send(id).is_ok() {
                                    // Before shutdown is signaled, every accepted send must be delivered.
                                    if !shutdown_signaled {
                                        sent.push(id);
                                    }
                                }
                            }
                            tokio::task::yield_now().await;
                        }
                        RuntimeStep::Advance(ms) => {
                            tokio::time::advance(Duration::from_millis(ms)).await;
                            tokio::task::yield_now().await;
                        }
                        RuntimeStep::DropSender => {
                            tx.take();
                            shutdown_signaled = true;
                            tokio::task::yield_now().await;
                        }
                        RuntimeStep::RequestShutdown => {
                            cancel_rx.take();
                            shutdown_signaled = true;
                            tokio::task::yield_now().await;
                        }
                    }
                }

                // Trigger shutdown if neither trigger fired yet.
                drop(cancel_rx);
                worker.await.unwrap();

                if policy.close_drain == CloseDrain::CloseThenRecv
                    && let Some(channel) = &tx
                {
                    assert!(channel.is_closed());
                }
                // Late sends after the worker finishes fail cleanly and never flush.
                if let Some(channel) = &tx {
                    assert!(channel.send(usize::MAX).is_err());
                }

                let batches = sender.batches();
                for batch in &batches {
                    assert!(!batch.is_empty());
                    assert!(batch.len() <= policy.threshold);
                }
                let delivered: Vec<usize> = batches.into_iter().flatten().collect();
                // Delivered sequence must start with every pre-shutdown event in FIFO order
                // with no duplicates (TryRecv may also include post-signal sends that raced
                // before worker exit, so check prefix + strict ordering).
                assert!(delivered.starts_with(&sent), "delivered={delivered:?}, sent={sent:?}");
                assert!(delivered.windows(2).all(|pair| pair[0] < pair[1]));
                assert_eq!(
                    sender.finishes.load(Ordering::Acquire),
                    usize::from(policy.await_in_flight)
                );
            });
        }
    }

    #[tokio::test(start_paused = true)]
    async fn worker_waits_for_in_flight_finish_only_when_configured() {
        for await_in_flight in [true, false] {
            let (tx, rx) = mpsc::unbounded_channel();
            let (cancel_tx, cancel_rx) = oneshot::channel();
            let finish_gate = Arc::new(Notify::new());
            let finish_started = Arc::new(Notify::new());
            let sender = RecordingSender {
                finish_gate: Some(finish_gate.clone()),
                finish_started: Some(finish_started.clone()),
                ..Default::default()
            };
            let mut worker = BatchWorker::start(
                rx,
                cancel_tx,
                sender.clone(),
                policy(4, None, CloseDrain::CloseThenRecv, await_in_flight),
            );

            tx.send(1).unwrap();
            drop(cancel_rx);

            if await_in_flight {
                finish_started.notified().await;
                // Worker stays pending while finish() is blocked, so caller timeout fires.
                assert!(
                    tokio::time::timeout(Duration::from_millis(50), &mut worker)
                        .await
                        .is_err()
                );
                finish_gate.notify_one();
                worker.await.unwrap();
                assert_eq!(sender.finishes.load(Ordering::Acquire), 1);
            } else {
                worker.await.unwrap();
                assert_eq!(sender.finishes.load(Ordering::Acquire), 0);
            }

            assert_eq!(sender.batches(), vec![vec![1]]);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn simultaneous_sender_drop_and_shutdown_flushes_once() {
        for drain in [CloseDrain::TryRecv, CloseDrain::CloseThenRecv] {
            let (tx, rx) = mpsc::unbounded_channel();
            let (cancel_tx, cancel_rx) = oneshot::channel();
            let sender = RecordingSender::default();
            let worker = BatchWorker::start(
                rx,
                cancel_tx,
                sender.clone(),
                policy(10, Some(Duration::from_millis(100)), drain, true),
            );

            tx.send(1).unwrap();
            tx.send(2).unwrap();
            drop(tx);
            drop(cancel_rx);

            worker.await.unwrap();
            assert_eq!(sender.batches(), vec![vec![1, 2]]);
            assert_eq!(sender.finishes.load(Ordering::Acquire), 1);
        }
    }
}
