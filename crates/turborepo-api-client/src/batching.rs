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
enum CloseInput {
    ChannelClosed,
    ShutdownRequested,
    DrainComplete,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CloseDecision {
    Ignore,
    Drain(CloseDrain),
    Finalize { await_in_flight: bool },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CloseLifecycle {
    phase: WorkerPhase,
    close_drain: CloseDrain,
    await_in_flight: bool,
}

impl CloseLifecycle {
    fn new(policy: BatchPolicy) -> Self {
        Self {
            phase: WorkerPhase::Open,
            close_drain: policy.close_drain,
            await_in_flight: policy.await_in_flight,
        }
    }

    #[cfg(test)]
    fn phase(self) -> WorkerPhase {
        self.phase
    }

    fn step(&mut self, input: CloseInput) -> CloseDecision {
        match (self.phase, input) {
            (WorkerPhase::Open, CloseInput::ChannelClosed | CloseInput::ShutdownRequested) => {
                self.phase = WorkerPhase::Closing;
                CloseDecision::Drain(self.close_drain)
            }
            (WorkerPhase::Closing, CloseInput::DrainComplete) => {
                self.phase = WorkerPhase::Finished;
                CloseDecision::Finalize {
                    await_in_flight: self.await_in_flight,
                }
            }
            (WorkerPhase::Open, CloseInput::DrainComplete)
            | (WorkerPhase::Closing, CloseInput::ChannelClosed | CloseInput::ShutdownRequested)
            | (WorkerPhase::Finished, _) => CloseDecision::Ignore,
        }
    }
}

/// A background task that buffers `T` events and hands them to `S` in batches.
pub struct BatchWorker<T, S> {
    rx: mpsc::UnboundedReceiver<T>,
    buffer: Vec<T>,
    exit_ch: oneshot::Sender<()>,
    sender: S,
    policy: BatchPolicy,
    lifecycle: CloseLifecycle,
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
            buffer: Vec::new(),
            exit_ch,
            sender,
            policy,
            lifecycle: CloseLifecycle::new(policy),
        };
        tokio::spawn(worker.run())
    }

    async fn run(mut self) {
        let close_input = match self.policy.idle_timeout {
            Some(idle_timeout) => {
                let mut timeout = Box::pin(tokio::time::sleep(NO_TIMEOUT));
                loop {
                    select! {
                        biased;
                        event = self.rx.recv() => {
                            let Some(event) = event else {
                                break CloseInput::ChannelClosed;
                            };
                            self.buffer.push(event);
                            if self.buffer.len() >= self.policy.threshold {
                                self.flush_events();
                                timeout = Box::pin(tokio::time::sleep(NO_TIMEOUT));
                            } else {
                                timeout = Box::pin(tokio::time::sleep(idle_timeout));
                            }
                        }
                        _ = &mut timeout => {
                            self.flush_events();
                            timeout = Box::pin(tokio::time::sleep(NO_TIMEOUT));
                        }
                        _ = self.exit_ch.closed() => {
                            break CloseInput::ShutdownRequested;
                        }
                    }
                }
            }
            None => loop {
                select! {
                    biased;
                    event = self.rx.recv() => {
                        let Some(event) = event else {
                            break CloseInput::ChannelClosed;
                        };
                        self.buffer.push(event);
                        if self.buffer.len() >= self.policy.threshold {
                            self.flush_events();
                        }
                    }
                    _ = self.exit_ch.closed() => {
                        break CloseInput::ShutdownRequested;
                    }
                }
            },
        };

        if let CloseDecision::Drain(drain) = self.lifecycle.step(close_input) {
            self.drain_queued(drain).await;
            if let CloseDecision::Finalize { await_in_flight } =
                self.lifecycle.step(CloseInput::DrainComplete)
            {
                self.flush_events();
                if await_in_flight {
                    self.sender.finish().await;
                }
            }
        }
    }

    async fn drain_queued(&mut self, drain: CloseDrain) {
        match drain {
            CloseDrain::TryRecv => {
                while let Ok(event) = self.rx.try_recv() {
                    self.buffer.push(event);
                    if self.buffer.len() >= self.policy.threshold {
                        self.flush_events();
                    }
                }
            }
            CloseDrain::CloseThenRecv => {
                self.rx.close();
                while let Some(event) = self.rx.recv().await {
                    self.buffer.push(event);
                    if self.buffer.len() >= self.policy.threshold {
                        self.flush_events();
                    }
                }
            }
        }
    }

    fn flush_events(&mut self) {
        self.sender.reap();
        if !self.buffer.is_empty() {
            let events = std::mem::take(&mut self.buffer);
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
        BatchPolicy, BatchSender, BatchWorker, CloseDecision, CloseDrain, CloseInput,
        CloseLifecycle, WorkerPhase,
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
    fn close_lifecycle_transition_table() {
        for drain in [CloseDrain::TryRecv, CloseDrain::CloseThenRecv] {
            for await_in_flight in [false, true] {
                for trigger in [CloseInput::ChannelClosed, CloseInput::ShutdownRequested] {
                    let mut lifecycle =
                        CloseLifecycle::new(policy(2, None, drain, await_in_flight));
                    assert_eq!(lifecycle.phase(), WorkerPhase::Open);

                    // Out-of-phase completion while open is ignored.
                    assert_eq!(
                        lifecycle.step(CloseInput::DrainComplete),
                        CloseDecision::Ignore
                    );
                    assert_eq!(lifecycle.phase(), WorkerPhase::Open);

                    // First close trigger moves Open -> Closing and selects the configured drain.
                    assert_eq!(lifecycle.step(trigger), CloseDecision::Drain(drain));
                    assert_eq!(lifecycle.phase(), WorkerPhase::Closing);

                    // Repeated close triggers while closing are ignored.
                    for duplicate in [CloseInput::ChannelClosed, CloseInput::ShutdownRequested] {
                        assert_eq!(lifecycle.step(duplicate), CloseDecision::Ignore);
                        assert_eq!(lifecycle.phase(), WorkerPhase::Closing);
                    }

                    // DrainComplete moves Closing -> Finished and requests finalize once.
                    assert_eq!(
                        lifecycle.step(CloseInput::DrainComplete),
                        CloseDecision::Finalize { await_in_flight }
                    );
                    assert_eq!(lifecycle.phase(), WorkerPhase::Finished);

                    // Finished is terminal: every subsequent input is ignored.
                    for after in [
                        CloseInput::ChannelClosed,
                        CloseInput::ShutdownRequested,
                        CloseInput::DrainComplete,
                    ] {
                        assert_eq!(lifecycle.step(after), CloseDecision::Ignore);
                        assert_eq!(lifecycle.phase(), WorkerPhase::Finished);
                    }
                }
            }
        }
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

    fn close_input_strategy() -> impl Strategy<Value = CloseInput> {
        prop_oneof![
            Just(CloseInput::ChannelClosed),
            Just(CloseInput::ShutdownRequested),
            Just(CloseInput::DrainComplete),
        ]
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(64))]

        #[test]
        fn close_lifecycle_histories_drain_and_finalize_at_most_once(
            policy in policy_strategy(),
            inputs in prop::collection::vec(close_input_strategy(), 1..32),
        ) {
            let mut lifecycle = CloseLifecycle::new(policy);
            let mut drain_starts = 0usize;
            let mut finalizes = 0usize;
            let mut max_phase = 0u8;

            let phase_rank = |phase| match phase {
                WorkerPhase::Open => 0u8,
                WorkerPhase::Closing => 1,
                WorkerPhase::Finished => 2,
            };

            for input in inputs {
                let before = lifecycle.phase();
                let decision = lifecycle.step(input);
                let rank = phase_rank(lifecycle.phase());
                prop_assert!(rank >= max_phase, "phase moved backwards");
                max_phase = rank;

                if before == WorkerPhase::Finished {
                    prop_assert_eq!(decision, CloseDecision::Ignore);
                }
                match decision {
                    CloseDecision::Ignore => {}
                    CloseDecision::Drain(drain) => {
                        prop_assert_eq!(before, WorkerPhase::Open);
                        prop_assert_eq!(drain, policy.close_drain);
                        drain_starts += 1;
                    }
                    CloseDecision::Finalize { await_in_flight } => {
                        prop_assert_eq!(before, WorkerPhase::Closing);
                        prop_assert_eq!(drain_starts, 1);
                        prop_assert_eq!(await_in_flight, policy.await_in_flight);
                        finalizes += 1;
                    }
                }
            }

            if lifecycle.phase() == WorkerPhase::Open {
                prop_assert_eq!(
                    lifecycle.step(CloseInput::ShutdownRequested),
                    CloseDecision::Drain(policy.close_drain)
                );
                drain_starts += 1;
            }
            if lifecycle.phase() == WorkerPhase::Closing {
                prop_assert_eq!(
                    lifecycle.step(CloseInput::DrainComplete),
                    CloseDecision::Finalize {
                        await_in_flight: policy.await_in_flight,
                    }
                );
                finalizes += 1;
            }

            prop_assert_eq!(lifecycle.phase(), WorkerPhase::Finished);
            prop_assert_eq!(lifecycle.step(CloseInput::DrainComplete), CloseDecision::Ignore);
            prop_assert_eq!(drain_starts, 1);
            prop_assert_eq!(finalizes, 1);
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

    #[tokio::test(start_paused = true)]
    async fn shutdown_drains_queued_events_while_sender_remains_open() {
        for drain in [CloseDrain::TryRecv, CloseDrain::CloseThenRecv] {
            let (tx, rx) = mpsc::unbounded_channel();
            let (cancel_tx, cancel_rx) = oneshot::channel();
            let sender = RecordingSender::default();
            let worker =
                BatchWorker::start(rx, cancel_tx, sender.clone(), policy(2, None, drain, false));

            for id in 0..5 {
                tx.send(id).unwrap();
            }
            // Request shutdown while `tx` is still alive.
            drop(cancel_rx);
            worker.await.unwrap();

            assert_eq!(sender.batches(), vec![vec![0, 1], vec![2, 3], vec![4]]);
            assert_eq!(sender.finishes.load(Ordering::Acquire), 0);
            assert!(tx.send(99).is_err(), "worker channel closes once finished");
        }
    }
}
