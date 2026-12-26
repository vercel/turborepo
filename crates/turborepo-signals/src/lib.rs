#![deny(clippy::all)]
#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]

//! A crate for registering listeners for a given signal

pub mod foreground;
pub mod interrupts;
pub mod listeners;
pub mod signals;

use std::{
    fmt::Debug,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU8, Ordering},
    },
};

pub use foreground::{ForegroundChild, foreground_child};
use futures::{Stream, StreamExt, stream::FuturesUnordered};
pub use interrupts::{ConsoleInterruptGuard, Interrupts};
use signals::Signal;
use tokio::{
    pin,
    sync::{Notify, mpsc, oneshot, watch},
};

/// Why the signal handler started shutdown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShutdownReason {
    /// A real OS signal, such as Ctrl+C or SIGTERM, started shutdown.
    Signal = 1,
    /// Shutdown started because `close()` was called or because the signal
    /// source ended without yielding a signal.
    Close = 2,
}

/// SignalHandler notifies subscribers when shutdown starts because of a real
/// signal, an explicit `close()`, or a signal source that ends without yielding
/// a signal.
#[derive(Debug, Clone)]
pub struct SignalHandler {
    state: Arc<Mutex<HandlerState>>,
    close: mpsc::Sender<()>,
    in_process_signal: mpsc::UnboundedSender<Signal>,
    signals: watch::Receiver<u64>,
    shutdown_reason: Arc<AtomicU8>,
    started: Arc<Notify>,
}

#[derive(Debug, Default)]
struct HandlerState {
    subscribers: Vec<oneshot::Sender<Notification>>,
    is_closing: bool,
}

#[derive(Debug)]
struct Notification {
    signal: Option<Signal>,
    guard: oneshot::Sender<()>,
}

pub struct SignalSubscriber(oneshot::Receiver<Notification>);

#[derive(Debug, thiserror::Error)]
pub enum ListenError {
    #[error("signal handler worker exited before alerting subscriber")]
    WorkerExited,
}

/// SubscriberGuard should be kept until a subscriber is done processing the
/// signal
pub struct SubscriberGuard {
    signal: Option<Signal>,
    _guard: oneshot::Sender<()>,
}

impl SubscriberGuard {
    /// The signal that started shutdown, or `None` when shutdown started from
    /// `close()` or the signal source ending without a signal.
    pub fn signal(&self) -> Option<Signal> {
        self.signal
    }
}

impl SignalHandler {
    /// Construct a new SignalHandler that alerts subscribers when
    /// `signal_source` yields a signal, when `close()` is called, or when the
    /// signal source ends without yielding a signal.
    pub fn new(signal_source: impl Stream<Item = Option<Signal>> + Send + 'static) -> Self {
        let state = Arc::new(Mutex::new(HandlerState::default()));
        let worker_state = state.clone();
        let shutdown_reason = Arc::new(AtomicU8::new(0));
        let worker_shutdown_reason = shutdown_reason.clone();
        let started = Arc::new(Notify::new());
        let worker_started = started.clone();
        let (close, mut rx) = mpsc::channel::<()>(1);
        let (in_process_signal, mut in_process_signal_rx) = mpsc::unbounded_channel::<Signal>();
        let (signal_tx, signals) = watch::channel(0u64);
        tokio::spawn(async move {
            pin!(signal_source);
            let (shutdown_reason, signal) = tokio::select! {
                signal = signal_source.next() => match signal {
                    Some(Some(signal)) => {
                        signal_tx.send_modify(|count| *count = count.saturating_add(1));
                        (ShutdownReason::Signal, Some(signal))
                    }
                    Some(None) | None => (ShutdownReason::Close, None),
                },
                signal = in_process_signal_rx.recv() => match signal {
                    Some(signal) => {
                        signal_tx.send_modify(|count| *count = count.saturating_add(1));
                        (ShutdownReason::Signal, Some(signal))
                    }
                    None => (ShutdownReason::Close, None),
                },
                // We don't care if a close message was sent or if all handlers are dropped.
                // Either way start the shutdown process.
                _ = rx.recv() => (ShutdownReason::Close, None),
            };
            worker_shutdown_reason.store(shutdown_reason as u8, Ordering::Release);
            worker_started.notify_waiters();

            let mut callbacks = {
                let mut state = worker_state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                // Mark ourselves as closing to prevent any additional subscribers from being
                // added
                state.is_closing = true;
                state
                    .subscribers
                    .drain(..)
                    .filter_map(|callback| {
                        let (guard, rx) = oneshot::channel();
                        // If the subscriber is no longer around we don't wait for the callback
                        callback.send(Notification { signal, guard }).ok()?;
                        Some(rx)
                    })
                    .collect::<FuturesUnordered<_>>()
            };

            let mut signal_source_open = shutdown_reason == ShutdownReason::Signal;
            let mut in_process_signal_open = signal_source_open;
            while !callbacks.is_empty() {
                tokio::select! {
                    _ = callbacks.next() => {}
                    signal = signal_source.next(), if signal_source_open => match signal {
                        Some(Some(_signal)) => {
                            signal_tx.send_modify(|count| *count = count.saturating_add(1));
                        }
                        Some(None) | None => signal_source_open = false,
                    },
                    signal = in_process_signal_rx.recv(), if in_process_signal_open => match signal {
                        Some(_signal) => {
                            signal_tx.send_modify(|count| *count = count.saturating_add(1));
                        }
                        None => in_process_signal_open = false,
                    }
                }
            }
        });

        Self {
            state,
            close,
            in_process_signal,
            signals,
            shutdown_reason,
            started,
        }
    }

    /// Register a new subscriber
    /// Will return `None` if SignalHandler is in the process of shutting down
    /// or if it has already shut down.
    pub fn subscribe(&self) -> Option<SignalSubscriber> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .add_subscriber()
            .map(SignalSubscriber)
    }

    /// Send message to signal handler that it should shut down and alert
    /// subscribers
    pub async fn close(&self) {
        if self.close.send(()).await.is_err() {
            // watcher has already closed
            return;
        }
        self.done().await;
    }

    /// Notify subscribers that shutdown should start because of an in-process
    /// Ctrl-C, such as the TUI consuming it while raw mode is active.
    pub fn notify_signal(&self) {
        self.in_process_signal.send(Signal::Interrupt).ok();
    }

    /// Subscribe to the retained count of OS and in-process signals.
    pub fn subscribe_signals(&self) -> watch::Receiver<u64> {
        self.signals.clone()
    }

    /// Wait until handler is finished and all subscribers finish their cleanup
    /// work
    pub async fn done(&self) {
        // Receiver is dropped once the worker task completes
        self.close.closed().await;
    }

    /// Wait until shutdown starts because of a real OS signal.
    pub async fn signal_started(&self) {
        loop {
            let started = self.started.notified();
            match self.shutdown_reason() {
                Some(ShutdownReason::Signal) => return,
                Some(ShutdownReason::Close) => std::future::pending::<()>().await,
                None => started.await,
            }
        }
    }

    /// Return the reason shutdown started, if shutdown has started.
    pub fn shutdown_reason(&self) -> Option<ShutdownReason> {
        match self.shutdown_reason.load(Ordering::Acquire) {
            1 => Some(ShutdownReason::Signal),
            2 => Some(ShutdownReason::Close),
            _ => None,
        }
    }

    // Check if the worker thread is done, only meant to be used for assertions in
    // testing
    #[cfg(test)]
    fn is_done(&self) -> bool {
        self.close.is_closed()
    }
}

impl SignalSubscriber {
    /// Wait until signal is received by the signal handler
    pub async fn listen(self) -> Result<SubscriberGuard, ListenError> {
        let notification = self.0.await.map_err(|_| ListenError::WorkerExited)?;
        Ok(SubscriberGuard {
            signal: notification.signal,
            _guard: notification.guard,
        })
    }
}

impl HandlerState {
    fn add_subscriber(&mut self) -> Option<oneshot::Receiver<Notification>> {
        (!self.is_closing).then(|| {
            let (tx, rx) = oneshot::channel();
            self.subscribers.push(tx);
            rx
        })
    }
}

#[cfg(test)]
mod test {
    use std::{assert_matches, time::Duration};

    use futures::stream;

    use super::*;

    const DEFAULT_SIGNAL: Signal = Signal::Interrupt;

    #[tokio::test]
    async fn test_subscribers_triggered_from_signal() {
        let (tx, rx) = oneshot::channel();
        let handler = SignalHandler::new(stream::once(async move {
            rx.await.ok();
            Some(DEFAULT_SIGNAL)
        }));
        let subscriber = handler.subscribe().unwrap();
        // Send mocked SIGINT
        tx.send(DEFAULT_SIGNAL).unwrap();

        let (done, mut is_done) = oneshot::channel();
        let handler2 = handler.clone();
        tokio::spawn(async move {
            handler2.done().await;
            done.send(()).ok();
        });

        let guard = subscriber.listen().await.unwrap();
        assert_eq!(guard.signal(), Some(DEFAULT_SIGNAL));
        assert_eq!(handler.shutdown_reason(), Some(ShutdownReason::Signal));
        assert_matches!(
            is_done.try_recv(),
            Err(oneshot::error::TryRecvError::Empty),
            "done shouldn't be finished"
        );
        drop(guard);
        tokio::time::sleep(Duration::from_millis(5)).await;
        handler.done().await;
    }

    #[tokio::test]
    async fn test_followup_signal_is_retained_during_shutdown() {
        let handler =
            SignalHandler::new(stream::iter([Some(DEFAULT_SIGNAL), Some(DEFAULT_SIGNAL)]));
        let subscriber = handler.subscribe().unwrap();
        let guard = subscriber.listen().await.unwrap();
        assert_eq!(guard.signal(), Some(DEFAULT_SIGNAL));
        let mut signals = handler.subscribe_signals();

        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                if *signals.borrow_and_update() > 1 {
                    return;
                }
                signals.changed().await.unwrap();
            }
        })
        .await
        .expect("followup signal should remain observable");

        drop(guard);
        handler.done().await;
    }

    /// COUNTER-CHARACTERIZATION, not a correctness proof: pins how the worker
    /// currently folds an ordered Interrupt-then-Terminate sequence into the
    /// retained signal count while a shutdown guard is held. The count drops
    /// signal type and source, so Interrupt+Terminate reaching the same
    /// threshold as two Interrupts is the observed behavior. This documents
    /// the input the worker sees today; it does not assert that collapsing the
    /// two signals is the desired OS signal policy.
    #[tokio::test]
    async fn test_followup_ordered_interrupt_then_terminate_is_retained() {
        // Gate the second signal on the test observing the first so delivery
        // order is explicit rather than scheduler-dependent.
        let gate = Arc::new(Notify::new());
        let stream_gate = gate.clone();
        let handler = SignalHandler::new(stream::unfold(0u8, move |state| {
            let gate = stream_gate.clone();
            async move {
                match state {
                    0 => Some((Some(Signal::Interrupt), 1)),
                    1 => {
                        gate.notified().await;
                        Some((Some(Signal::Terminate), 2))
                    }
                    _ => None,
                }
            }
        }));
        let subscriber = handler.subscribe().unwrap();
        let guard = subscriber.listen().await.unwrap();
        assert_eq!(guard.signal(), Some(Signal::Interrupt));
        let mut signals = handler.subscribe_signals();

        // Retain the first signal before allowing the second to be delivered.
        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                if *signals.borrow_and_update() >= 1 {
                    return;
                }
                signals.changed().await.unwrap();
            }
        })
        .await
        .expect("the first SIGINT should be retained while a guard is held");

        gate.notify_one();

        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                if *signals.borrow_and_update() >= 2 {
                    return;
                }
                signals.changed().await.unwrap();
            }
        })
        .await
        .expect("ordered SIGINT then SIGTERM should both be retained while a guard is held");

        assert_eq!(
            *signals.borrow_and_update(),
            2,
            "the retained count should be exactly the two delivered signals"
        );
        assert_eq!(handler.shutdown_reason(), Some(ShutdownReason::Signal));

        drop(guard);
        handler.done().await;
    }

    #[tokio::test]
    async fn test_subscribers_triggered_from_close() {
        let (_tx, rx) = oneshot::channel::<()>();
        let handler = SignalHandler::new(stream::once(async move {
            rx.await.ok();
            Some(DEFAULT_SIGNAL)
        }));
        let subscriber = handler.subscribe().unwrap();
        let (close_done, mut is_close_done) = oneshot::channel();

        let h2 = handler.clone();
        let _handle = tokio::spawn(async move {
            h2.close().await;
            close_done.send(()).ok();
        });

        let guard = subscriber.listen().await.unwrap();
        assert_eq!(guard.signal(), None);
        assert_eq!(handler.shutdown_reason(), Some(ShutdownReason::Close));
        assert_matches!(
            is_close_done.try_recv(),
            Err(oneshot::error::TryRecvError::Empty),
            "close shouldn't be finished"
        );
        drop(guard);
        handler.done().await;
    }

    #[tokio::test]
    async fn test_subscribers_triggered_from_notify_signal() {
        let (_tx, rx) = oneshot::channel::<()>();
        let handler = SignalHandler::new(stream::once(async move {
            rx.await.ok();
            Some(DEFAULT_SIGNAL)
        }));
        let subscriber = handler.subscribe().unwrap();

        handler.notify_signal();

        let guard = subscriber.listen().await.unwrap();
        assert_eq!(guard.signal(), Some(Signal::Interrupt));
        assert_eq!(handler.shutdown_reason(), Some(ShutdownReason::Signal));
        drop(guard);
        handler.done().await;
    }

    #[tokio::test]
    async fn test_subscriber_receives_each_signal_variant() {
        for signal in [Signal::Interrupt, Signal::Terminate] {
            let handler = SignalHandler::new(stream::iter([Some(signal)]));
            let subscriber = handler.subscribe().unwrap();
            let guard = subscriber.listen().await.unwrap();
            assert_eq!(guard.signal(), Some(signal));
            assert_eq!(handler.shutdown_reason(), Some(ShutdownReason::Signal));
            drop(guard);
            handler.done().await;
        }
    }

    #[tokio::test]
    async fn test_close_idempotent() {
        let (_tx, rx) = oneshot::channel::<()>();
        let handler = SignalHandler::new(stream::once(async move {
            rx.await.ok();
            Some(DEFAULT_SIGNAL)
        }));
        handler.close().await;
        handler.close().await;
    }

    #[tokio::test]
    async fn test_signal_source_none_treated_as_close() {
        let handler = SignalHandler::new(stream::iter([None]));
        let subscriber = handler.subscribe().unwrap();

        let guard = subscriber.listen().await.unwrap();
        assert_eq!(guard.signal(), None);
        assert_eq!(handler.shutdown_reason(), Some(ShutdownReason::Close));
        drop(guard);
        handler.done().await;
    }

    #[tokio::test]
    async fn test_signal_started_only_resolves_for_signal() {
        let (_tx, rx) = oneshot::channel::<()>();
        let handler = SignalHandler::new(stream::once(async move {
            rx.await.ok();
            Some(DEFAULT_SIGNAL)
        }));

        let signal_started = {
            let handler = handler.clone();
            tokio::spawn(async move {
                handler.signal_started().await;
            })
        };

        handler.close().await;
        tokio::time::sleep(Duration::from_millis(5)).await;
        assert!(
            !signal_started.is_finished(),
            "signal_started should stay pending for close-driven shutdown"
        );
        signal_started.abort();
    }

    #[tokio::test]
    async fn test_signal_started_resolves_for_signal() {
        let (tx, rx) = oneshot::channel();
        let handler = SignalHandler::new(stream::once(async move {
            rx.await.ok();
            Some(DEFAULT_SIGNAL)
        }));

        let signal_started = {
            let handler = handler.clone();
            tokio::spawn(async move {
                handler.signal_started().await;
            })
        };

        tx.send(DEFAULT_SIGNAL).unwrap();
        tokio::time::timeout(Duration::from_secs(1), signal_started)
            .await
            .expect("signal_started should resolve after a signal")
            .unwrap();
        assert_eq!(handler.shutdown_reason(), Some(ShutdownReason::Signal));
        handler.done().await;
    }

    #[tokio::test]
    async fn test_subscribe_after_close() {
        let (tx, rx) = oneshot::channel();
        let handler = SignalHandler::new(stream::once(async move {
            rx.await.ok();
            Some(DEFAULT_SIGNAL)
        }));
        let subscriber = handler.subscribe().unwrap();

        // Send SIGINT
        tx.send(DEFAULT_SIGNAL).unwrap();
        // Do a quick yield to give the worker a chance to read the sigint
        tokio::task::yield_now().await;
        assert!(
            !handler.is_done(),
            "handler should not finish until subscriber finishes"
        );
        assert!(
            handler.subscribe().is_none(),
            "handler that has received a signal should not accept new subscribers"
        );
        let guard = subscriber.listen().await.unwrap();
        assert_eq!(guard.signal(), Some(DEFAULT_SIGNAL));
        assert_eq!(handler.shutdown_reason(), Some(ShutdownReason::Signal));
        drop(guard);
        handler.done().await;
    }
}
