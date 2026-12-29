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

/// A background task that buffers `T` events and hands them to `S` in batches.
pub struct BatchWorker<T, S> {
    rx: mpsc::UnboundedReceiver<T>,
    buffer: Vec<T>,
    exit_ch: oneshot::Sender<()>,
    sender: S,
    policy: BatchPolicy,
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
        };
        tokio::spawn(worker.run())
    }

    async fn run(mut self) {
        match self.policy.idle_timeout {
            Some(idle_timeout) => {
                let mut timeout = Box::pin(tokio::time::sleep(NO_TIMEOUT));
                loop {
                    select! {
                        biased;
                        event = self.rx.recv() => {
                            let Some(event) = event else {
                                break;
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
                            break;
                        }
                    }
                }
            }
            None => loop {
                select! {
                    biased;
                    event = self.rx.recv() => {
                        let Some(event) = event else {
                            break;
                        };
                        self.buffer.push(event);
                        if self.buffer.len() >= self.policy.threshold {
                            self.flush_events();
                        }
                    }
                    _ = self.exit_ch.closed() => {
                        break;
                    }
                }
            },
        }

        match self.policy.close_drain {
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

        self.flush_events();
        if self.policy.await_in_flight {
            self.sender.finish().await;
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
