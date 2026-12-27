#![deny(clippy::all)]

//! Turborepo's analytics library. Handles sending analytics events to the
//! Vercel API in the background. We only record cache usage events,
//! so when the cache is hit or missed for the file system or the HTTP cache.
//! Requires the user to be logged in to Vercel.

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use thiserror::Error;
use tokio::{
    sync::{mpsc, oneshot},
    task::{JoinError, JoinHandle, JoinSet},
};
use tracing::debug;
use turborepo_api_client::{
    ApiSession, Attempt,
    analytics::AnalyticsClient,
    batching::{BatchPolicy, BatchSender, BatchWorker, CloseDrain},
};
use turborepo_log::{CacheOutcome, CacheSource, LogEvent, LogSink, RunEvent};
use turborepo_secret::Credential;
pub use turborepo_vercel_api::AnalyticsEvent;
use uuid::Uuid;

// Bound each request to 100 events; any partial batch is sent at the end of the
// run. The API's request body limit is not specified here; this is an event
// count, not a byte limit.
const BUFFER_THRESHOLD: usize = 100;

/// Credential refreshes running outside the analytics worker runtime.
static PENDING_RECOVERIES: AtomicUsize = AtomicUsize::new(0);

/// Wait for in-flight credential recovery to finish before the process shuts
/// down its runtime. Analytics has no other blocking work to wait for.
pub fn wait_for_pending_recoveries(timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while PENDING_RECOVERIES.load(Ordering::Acquire) > 0 {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    true
}

static EVENT_TIMEOUT: Duration = Duration::from_millis(200);
static REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Error)]
pub enum Error {
    #[error("Failed to send analytics event.")]
    SendError(#[from] mpsc::error::SendError<AnalyticsEvent>),
    #[error("Failed to record analytics.")]
    Join(#[from] JoinError),
}

pub type AnalyticsSender = mpsc::UnboundedSender<AnalyticsEvent>;

/// The handle on the `Worker` tokio thread, along with a channel
/// to indicate to the thread that it should shut down.
pub struct AnalyticsHandle {
    exit_ch: oneshot::Receiver<()>,
    handle: JoinHandle<()>,
}

/// Starts the `Worker` on a separate tokio thread. Returns an `AnalyticsSender`
/// and an `AnalyticsHandle`.
///
/// We have two different types because the AnalyticsSender should be shared
/// across threads (i.e. Clone + Send), while the AnalyticsHandle cannot be
/// shared since it contains the structs necessary to shut down the worker.
pub fn start_analytics(
    session: impl Into<ApiSession>,
    client: impl AnalyticsClient + Clone + Send + Sync + 'static,
) -> (AnalyticsSender, AnalyticsHandle) {
    let (tx, rx) = mpsc::unbounded_channel();
    let (cancel_tx, cancel_rx) = oneshot::channel();
    let sender = AnalyticsBatchSender {
        client,
        session: session.into(),
        session_id: Uuid::new_v4(),
        requests: Mutex::new(None),
        recovery_failed: Arc::new(Mutex::new(None)),
        recovery_in_flight: Arc::new(AtomicBool::new(false)),
        recovery_done: tokio::sync::watch::channel(0).0,
    };
    let handle = BatchWorker::start(rx, cancel_tx, sender, BATCH_POLICY);

    let analytics_handle = AnalyticsHandle {
        exit_ch: cancel_rx,
        handle,
    };

    (tx, analytics_handle)
}

const BATCH_POLICY: BatchPolicy = BatchPolicy {
    threshold: BUFFER_THRESHOLD,
    idle_timeout: None,
    close_drain: CloseDrain::CloseThenRecv,
    await_in_flight: true,
};

/// A sink that turns cache lookup run events into analytics uploads.
///
/// The worker still uploads only to the Remote Cache server.
pub struct AnalyticsSink {
    sender: AnalyticsSender,
}

impl AnalyticsSink {
    pub fn new(sender: AnalyticsSender) -> Self {
        Self { sender }
    }
}

impl LogSink for AnalyticsSink {
    fn emit(&self, _event: &LogEvent) {}

    fn run_event(&self, event: &RunEvent) {
        let RunEvent::CacheLookup {
            hash,
            source,
            outcome,
            duration,
        } = event
        else {
            return;
        };
        let event = AnalyticsEvent {
            session_id: None,
            source: match source {
                CacheSource::Local => turborepo_vercel_api::CacheSource::Local,
                CacheSource::Remote => turborepo_vercel_api::CacheSource::Remote,
            },
            event: match outcome {
                CacheOutcome::Hit => turborepo_vercel_api::CacheEvent::Hit,
                CacheOutcome::Miss => turborepo_vercel_api::CacheEvent::Miss,
            },
            hash: hash.clone(),
            duration: *duration,
        };
        debug!("logging fetch: {event:?}");
        let _ = self.sender.send(event);
    }
}

impl AnalyticsHandle {
    async fn close(self) -> Result<(), Error> {
        drop(self.exit_ch);
        self.handle.await?;

        Ok(())
    }

    /// Closes the handle with an explicit timeout. If the handle fails to close
    /// within that timeout, it will log an error and drop the handle.
    #[tracing::instrument(skip_all)]
    pub async fn close_with_timeout(self) {
        if let Err(err) = tokio::time::timeout(EVENT_TIMEOUT, self.close()).await {
            debug!("failed to close analytics handle. error: {}", err)
        }
    }
}

struct AnalyticsBatchSender<C> {
    client: C,
    session: ApiSession,
    session_id: Uuid,
    requests: Mutex<Option<JoinSet<()>>>,
    /// The rejected token whose recovery already failed, so later batches do
    /// not repeat OAuth introspection/refresh until the session token changes.
    recovery_failed: Arc<Mutex<Option<Credential>>>,
    /// One native recovery worker at a time, however many batches reject in
    /// parallel while recovery is slow.
    recovery_in_flight: Arc<AtomicBool>,
    /// Bumped when the recovery worker finishes, so waiting batches retry.
    recovery_done: tokio::sync::watch::Sender<u64>,
}

impl<C: AnalyticsClient + Clone + Send + Sync + 'static> BatchSender<AnalyticsEvent>
    for AnalyticsBatchSender<C>
{
    fn send_batch(&self, mut events: Vec<AnalyticsEvent>) {
        let session_id = self.session_id;
        let client = self.client.clone();
        let session = self.session.clone();
        add_session_id(session_id, &mut events);

        let mut guard = self
            .requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let recovery_failed = self.recovery_failed.clone();
        let recovery_in_flight = self.recovery_in_flight.clone();
        let recovery_done = self.recovery_done.clone();
        let mut recovery_wait = self.recovery_done.subscribe();
        guard.get_or_insert_with(JoinSet::new).spawn(async move {
            let auth = session.auth();
            let first = tokio::time::timeout(
                REQUEST_TIMEOUT,
                client.record_analytics(&auth, events.clone()),
            )
            .await;
            let rejected = match first {
                // We don't log an error for a timeout because
                // that's what the Go code does.
                Err(_) => return,
                Ok(Ok(())) => return,
                Ok(Err(err)) if !err.is_auth_rejection() => {
                    debug!("failed to record cache usage analytics. error: {}", err);
                    return;
                }
                Ok(Err(err)) => err,
            };
            if recovery_in_flight.swap(true, Ordering::AcqRel) {
                let _ = recovery_wait.changed().await;
                let auth = session.auth();
                match tokio::time::timeout(REQUEST_TIMEOUT, client.record_analytics(&auth, events))
                    .await
                {
                    Err(_) => {}
                    Ok(Ok(())) => {}
                    Ok(Err(err)) => {
                        debug!("failed to record cache usage analytics. error: {}", err)
                    }
                }
                return;
            }
            let rejected_token = auth.token.clone();
            let recover_session = session.clone();
            let recovery_in_flight_worker = recovery_in_flight;
            let allow_session = session.clone();
            let allow_failed = recovery_failed.clone();
            let failure_session = session.clone();
            let failure_failed = recovery_failed;
            // Recovery is not part of the best-effort HTTP upload: a batch
            // timeout, worker shutdown, or runtime shutdown must not drop a
            // token refresh that already rotated the refresh token. Run it on
            // its own runtime in an OS thread, then deliver its result.
            let (tx, rx) = tokio::sync::oneshot::channel();
            // A blocking task is awaited by Tokio on runtime shutdown, so a
            // token refresh that already rotated the refresh token still
            // finishes and persists even after the analytics worker closes.
            PENDING_RECOVERIES.fetch_add(1, Ordering::AcqRel);
            tokio::task::spawn_blocking(move || {
                let result: Result<
                    Option<Credential>,
                    turborepo_api_client::CredentialRecoveryError,
                > = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => runtime.block_on(recover_session.recover_with_guard(
                        &rejected_token,
                        move || {
                            let token = allow_session.token();
                            let failed = allow_failed
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner());
                            failed.as_ref() != Some(&token)
                        },
                        move || {
                            let token = failure_session.token();
                            *failure_failed
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(token);
                        },
                    )),
                    Err(error) => Err(Box::new(error)),
                };
                recovery_in_flight_worker.store(false, Ordering::Release);
                PENDING_RECOVERIES.fetch_sub(1, Ordering::AcqRel);
                recovery_done.send_modify(|generation| *generation = generation.wrapping_add(1));
                let _ = tx.send(result);
            });
            match rx.await {
                Ok(Ok(Some(_))) => {
                    let auth = session.auth();
                    match tokio::time::timeout(
                        REQUEST_TIMEOUT,
                        client.record_analytics(&auth, events),
                    )
                    .await
                    {
                        Err(_) => {}
                        Ok(Ok(())) => {}
                        Ok(Err(err)) => {
                            debug!("failed to record cache usage analytics. error: {}", err)
                        }
                    }
                }
                Ok(Ok(None)) => {
                    debug!(
                        "failed to record cache usage analytics. error: {}",
                        rejected
                    )
                }
                Ok(Err(error)) => {
                    debug!("failed to recover token for analytics: {error}")
                }
                Err(error) => {
                    debug!("analytics credential recovery task failed: {error}")
                }
            }
        });
    }

    fn reap(&self) {
        let mut guard = self
            .requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(requests) = guard.as_mut() else {
            return;
        };
        while let Some(result) = requests.try_join_next() {
            if let Err(err) = result {
                debug!("analytics request task failed: {}", err);
            }
        }
    }

    async fn finish(&self) {
        let requests = {
            let mut guard = self
                .requests
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.take()
        };
        let Some(mut requests) = requests else {
            return;
        };
        // If close_with_timeout expires, dropping the JoinHandle detaches
        // the worker, allowing pending requests to finish in the background.
        while let Some(result) = requests.join_next().await {
            if let Err(err) = result {
                debug!("analytics request task failed: {}", err);
            }
        }
    }
}

fn add_session_id(id: Uuid, events: &mut Vec<AnalyticsEvent>) {
    for event in events {
        event.set_session_id(id.to_string());
    }
}

#[cfg(test)]
mod tests {
    use std::{
        cell::RefCell,
        future::Future,
        sync::{Arc, Mutex},
        time::Duration,
    };

    use tokio::{
        select,
        sync::{mpsc, mpsc::UnboundedReceiver},
    };
    use turborepo_api_client::{
        APIAuth, ApiSession, CredentialProvider, CredentialRecoveryError, CredentialRecoveryFuture,
        analytics::AnalyticsClient,
    };
    use turborepo_secret::Credential;
    use turborepo_vercel_api::{AnalyticsEvent, CacheEvent, CacheSource};
    use uuid::Uuid;

    use crate::{AnalyticsSink, BUFFER_THRESHOLD, add_session_id, start_analytics};

    #[derive(Clone)]
    struct DummyClient {
        // A vector that stores each batch of events
        events: Arc<Mutex<RefCell<Vec<Vec<AnalyticsEvent>>>>>,
        tx: mpsc::UnboundedSender<()>,
    }

    impl DummyClient {
        pub(crate) fn events(&self) -> Vec<Vec<AnalyticsEvent>> {
            self.events.lock().unwrap().borrow().clone()
        }
    }

    impl AnalyticsClient for DummyClient {
        async fn record_analytics(
            &self,
            _api_auth: &APIAuth,
            events: Vec<AnalyticsEvent>,
        ) -> Result<(), turborepo_api_client::Error> {
            self.events.lock().unwrap().borrow_mut().push(events);
            self.tx.send(()).unwrap();

            Ok(())
        }
    }

    // Asserts that we get the message immediately before the timeout
    async fn expected_immediate_message(rx: &mut UnboundedReceiver<()>) {
        let timeout = tokio::time::sleep(std::time::Duration::from_millis(150));

        select! {
            _ = rx.recv() => {
            }
            _ = timeout => {
                panic!("expected to not wait out the flush timeout")
            }
        }
    }

    #[tokio::test]
    async fn test_batching() {
        let (tx, mut rx) = mpsc::unbounded_channel();

        let client = DummyClient {
            events: Default::default(),
            tx,
        };

        let (analytics_sender, analytics_handle) = start_analytics(
            APIAuth {
                token: Credential::from("foo".to_string()),
                team_id: Some("bar".to_string()),
                team_slug: None,
            },
            client.clone(),
        );

        for _ in 0..2 {
            analytics_sender
                .send(AnalyticsEvent {
                    session_id: None,
                    source: CacheSource::Local,
                    event: CacheEvent::Hit,
                    hash: "".to_string(),
                    duration: 0,
                })
                .unwrap();
        }
        let found = client.events();
        // Should have no events since we haven't flushed yet
        assert_eq!(found.len(), 0);

        // Even after the former idle flush timeout, the partial batch waits
        // until the run ends.
        assert!(
            tokio::time::timeout(Duration::from_millis(250), rx.recv())
                .await
                .is_err()
        );
        analytics_handle.close().await.unwrap();
        let found = client.events();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].len(), 2);
    }

    #[tokio::test]
    async fn test_batching_across_two_batches() {
        let (tx, mut rx) = mpsc::unbounded_channel();

        let client = DummyClient {
            events: Default::default(),
            tx,
        };

        let (analytics_sender, analytics_handle) = start_analytics(
            APIAuth {
                token: Credential::from("foo".to_string()),
                team_id: Some("bar".to_string()),
                team_slug: None,
            },
            client.clone(),
        );

        for _ in 0..BUFFER_THRESHOLD + 2 {
            analytics_sender
                .send(AnalyticsEvent {
                    session_id: None,
                    source: CacheSource::Local,
                    event: CacheEvent::Hit,
                    hash: "".to_string(),
                    duration: 0,
                })
                .unwrap();
        }

        expected_immediate_message(&mut rx).await;

        let found = client.events();
        assert_eq!(found.len(), 1);

        let payloads = &found[0];
        assert_eq!(payloads.len(), BUFFER_THRESHOLD);

        assert!(
            tokio::time::timeout(Duration::from_millis(250), rx.recv())
                .await
                .is_err()
        );
        analytics_handle.close().await.unwrap();
        let found = client.events();
        assert_eq!(found.len(), 2);
        assert_eq!(found[1].len(), 2);
    }

    #[derive(Clone, Copy)]
    struct SlowClient;

    impl AnalyticsClient for SlowClient {
        async fn record_analytics(
            &self,
            _api_auth: &APIAuth,
            _events: Vec<AnalyticsEvent>,
        ) -> Result<(), turborepo_api_client::Error> {
            tokio::time::sleep(Duration::from_secs(5)).await;
            Ok(())
        }
    }

    #[tokio::test]
    async fn test_close_does_not_block_on_slow_client() {
        let (analytics_sender, analytics_handle) = start_analytics(
            APIAuth {
                token: Credential::from("foo".to_string()),
                team_id: Some("bar".to_string()),
                team_slug: None,
            },
            SlowClient,
        );

        for _ in 0..2 {
            analytics_sender
                .send(AnalyticsEvent {
                    session_id: None,
                    source: CacheSource::Local,
                    event: CacheEvent::Hit,
                    hash: "".to_string(),
                    duration: 0,
                })
                .unwrap();
        }
        drop(analytics_sender);

        // The bounded public close should return even when HTTP is slow.
        tokio::time::timeout(
            Duration::from_secs(1),
            analytics_handle.close_with_timeout(),
        )
        .await
        .expect("bounded close blocked waiting for slow HTTP response");
    }

    #[derive(Clone)]
    struct DelayedClient {
        tx: mpsc::UnboundedSender<()>,
    }

    impl AnalyticsClient for DelayedClient {
        async fn record_analytics(
            &self,
            _api_auth: &APIAuth,
            _events: Vec<AnalyticsEvent>,
        ) -> Result<(), turborepo_api_client::Error> {
            tokio::time::sleep(Duration::from_millis(50)).await;
            self.tx.send(()).unwrap();
            Ok(())
        }
    }

    #[tokio::test]
    async fn test_close_waits_for_final_request() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (analytics_sender, analytics_handle) = start_analytics(
            APIAuth {
                token: Credential::from("foo".to_string()),
                team_id: Some("bar".to_string()),
                team_slug: None,
            },
            DelayedClient { tx },
        );
        analytics_sender
            .send(AnalyticsEvent {
                session_id: None,
                source: CacheSource::Local,
                event: CacheEvent::Hit,
                hash: "final".to_string(),
                duration: 0,
            })
            .unwrap();
        tokio::time::timeout(Duration::from_secs(1), analytics_handle.close())
            .await
            .expect("timeout before close")
            .expect("analytics worker panicked");
        assert_eq!(rx.try_recv(), Ok(()));
    }

    #[tokio::test]
    async fn test_closing() {
        let (tx, _rx) = mpsc::unbounded_channel();

        let client = DummyClient {
            events: Default::default(),
            tx,
        };

        let (analytics_sender, analytics_handle) = start_analytics(
            APIAuth {
                token: Credential::from("foo".to_string()),
                team_id: Some("bar".to_string()),
                team_slug: None,
            },
            client.clone(),
        );

        for _ in 0..2 {
            analytics_sender
                .send(AnalyticsEvent {
                    session_id: None,
                    source: CacheSource::Local,
                    event: CacheEvent::Hit,
                    hash: "".to_string(),
                    duration: 0,
                })
                .unwrap();
        }
        drop(analytics_sender);

        let found = client.events();
        assert!(found.is_empty());

        tokio::time::timeout(Duration::from_secs(1), analytics_handle.close())
            .await
            .expect("timeout before close")
            .expect("analytics worker panicked");
        let found = client.events();
        assert_eq!(found.len(), 1);
        let payloads = &found[0];
        assert_eq!(payloads.len(), 2);
    }

    #[tokio::test]
    async fn test_close_drains_queued_events_with_sender_alive() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let client = DummyClient {
            events: Default::default(),
            tx,
        };
        let (analytics_sender, analytics_handle) = start_analytics(
            APIAuth {
                token: Credential::from("foo".to_string()),
                team_id: Some("bar".to_string()),
                team_slug: None,
            },
            client.clone(),
        );

        let count = BUFFER_THRESHOLD * 2 + 3;
        for index in 0..count {
            analytics_sender
                .send(AnalyticsEvent {
                    session_id: None,
                    source: CacheSource::Local,
                    event: CacheEvent::Hit,
                    hash: index.to_string(),
                    duration: 0,
                })
                .unwrap();
        }
        // Don't drop the sender: closing must still drain the channel and wait
        // for all the requests, including the final partial batch.
        tokio::time::timeout(Duration::from_secs(1), analytics_handle.close())
            .await
            .expect("timeout before close")
            .expect("analytics worker panicked");

        let batches = client.events();
        assert!(batches.iter().all(|batch| batch.len() <= BUFFER_THRESHOLD));
        let mut hashes: Vec<_> = batches
            .iter()
            .flat_map(|batch| batch.iter().map(|event| event.hash.clone()))
            .collect();
        hashes.sort();
        let mut expected: Vec<_> = (0..count).map(|index| index.to_string()).collect();
        expected.sort();
        assert_eq!(hashes, expected);
        assert!(
            batches
                .iter()
                .flatten()
                .all(|event| event.session_id.is_some())
        );
        assert!(analytics_sender.is_closed());
    }

    #[tokio::test]
    async fn test_client_error_handling() {
        let client = ErrorClient;

        let (analytics_sender, analytics_handle) = start_analytics(
            APIAuth {
                token: Credential::from("foo".to_string()),
                team_id: Some("bar".to_string()),
                team_slug: None,
            },
            client,
        );

        // Send an event that will cause the client to error
        assert!(
            analytics_sender
                .send(AnalyticsEvent {
                    session_id: None,
                    source: CacheSource::Local,
                    event: CacheEvent::Hit,
                    hash: "".to_string(),
                    duration: 0,
                })
                .is_ok(),
            "sender should swallow client errors"
        );

        // Wait a bit for the error to be handled
        tokio::time::sleep(Duration::from_millis(50)).await;

        // Should not panic when closing
        analytics_handle.close_with_timeout().await;
    }

    #[test]
    fn analytics_sink_uploads_each_cache_lookup_once() {
        let (sender, mut receiver) = mpsc::unbounded_channel();
        let sink = AnalyticsSink::new(sender);
        let logger = Arc::new(turborepo_log::Logger::new(vec![Box::new(sink)]));

        logger.emit(&turborepo_log::LogEvent::new(
            turborepo_log::Level::Info,
            turborepo_log::Source::turbo(turborepo_log::Subsystem::Cache),
            "not analytics",
        ));
        logger.run_event(&turborepo_log::RunEvent::TaskStarted {
            task: "pkg#build".to_string(),
        });
        logger.run_event(&turborepo_log::RunEvent::TaskFinished {
            task: "pkg#build".to_string(),
            outcome: turborepo_log::TaskOutcome::Success { exit_code: 0 },
        });
        logger.run_event(&turborepo_log::RunEvent::CacheLookup {
            hash: "local-hit".to_string(),
            source: turborepo_log::CacheSource::Local,
            outcome: turborepo_log::CacheOutcome::Hit,
            duration: 12,
        });
        logger.run_event(&turborepo_log::RunEvent::CacheLookup {
            hash: "remote-miss".to_string(),
            source: turborepo_log::CacheSource::Remote,
            outcome: turborepo_log::CacheOutcome::Miss,
            duration: 0,
        });

        let mut events = Vec::new();
        while let Ok(event) = receiver.try_recv() {
            events.push(event);
        }
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].source, CacheSource::Local);
        assert_eq!(events[0].event, CacheEvent::Hit);
        assert_eq!(events[0].hash, "local-hit");
        assert_eq!(events[0].duration, 12);
        assert_eq!(events[1].source, CacheSource::Remote);
        assert_eq!(events[1].event, CacheEvent::Miss);
        assert_eq!(events[1].hash, "remote-miss");
        assert_eq!(events[1].duration, 0);
        assert!(receiver.try_recv().is_err(), "each lookup is sent once");
    }

    #[derive(Clone)]
    struct TokenRecordingClient {
        tokens: Arc<Mutex<Vec<String>>>,
        reject_old_token: bool,
    }

    impl AnalyticsClient for TokenRecordingClient {
        async fn record_analytics(
            &self,
            api_auth: &APIAuth,
            _events: Vec<AnalyticsEvent>,
        ) -> Result<(), turborepo_api_client::Error> {
            self.tokens
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(api_auth.token.expose().to_string());
            if self.reject_old_token && api_auth.token.expose() == "old" {
                return Err(turborepo_api_client::Error::ForbiddenToken {
                    url: "https://vercel.com/api/v8/artifacts/events".to_string(),
                });
            }
            Ok(())
        }
    }

    struct FnCredentialProvider<F>(F);

    impl<F, Fut> CredentialProvider for FnCredentialProvider<F>
    where
        F: Fn(Credential) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Option<Credential>, CredentialRecoveryError>> + Send + 'static,
    {
        fn recover_after_forbidden<'a>(
            &'a self,
            rejected: &'a Credential,
        ) -> CredentialRecoveryFuture<'a> {
            Box::pin((self.0)(rejected.clone()))
        }
    }

    fn analytics_event() -> AnalyticsEvent {
        AnalyticsEvent {
            session_id: None,
            source: CacheSource::Local,
            event: CacheEvent::Hit,
            hash: "hash".to_string(),
            duration: 0,
        }
    }

    #[tokio::test]
    async fn analytics_uses_the_shared_session_token() {
        let session = ApiSession::from(Credential::from("old"));
        let tokens = Arc::new(Mutex::new(Vec::new()));
        let client = TokenRecordingClient {
            tokens: tokens.clone(),
            reject_old_token: false,
        };

        let (sender, handle) = start_analytics(session.clone(), client);
        assert!(session.set_token(Credential::from("fresh")));
        sender.send(analytics_event()).unwrap();
        drop(sender);
        handle.close().await.unwrap();

        assert_eq!(
            *tokens
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
            ["fresh"]
        );
    }

    #[tokio::test]
    async fn analytics_recovers_a_rejected_token_through_the_shared_session() {
        let recoveries = Arc::new(Mutex::new(Vec::new()));
        let provider_recoveries = recoveries.clone();
        let session = ApiSession::new(
            APIAuth {
                team_id: Some("team".to_string()),
                team_slug: None,
                token: Credential::from("old"),
            },
            Arc::new(FnCredentialProvider(move |rejected: Credential| {
                let recoveries = provider_recoveries.clone();
                async move {
                    recoveries
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .push(rejected.expose().to_string());
                    Ok(Some(Credential::from("new")))
                }
            })),
        );
        let tokens = Arc::new(Mutex::new(Vec::new()));
        let client = TokenRecordingClient {
            tokens: tokens.clone(),
            reject_old_token: true,
        };

        let (sender, handle) = start_analytics(session.clone(), client);
        sender.send(analytics_event()).unwrap();
        drop(sender);
        handle.close().await.unwrap();

        assert_eq!(
            *tokens
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
            ["old", "new"]
        );
        assert_eq!(
            *recoveries
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
            ["old"]
        );
        assert_eq!(session.token().expose(), "new");
    }

    #[test]
    fn test_add_session_id() {
        let mut events = vec![
            AnalyticsEvent {
                session_id: None,
                source: CacheSource::Local,
                event: CacheEvent::Hit,
                hash: "hash1".to_string(),
                duration: 100,
            },
            AnalyticsEvent {
                session_id: Some("existing".to_string()),
                source: CacheSource::Remote,
                event: CacheEvent::Miss,
                hash: "hash2".to_string(),
                duration: 200,
            },
        ];

        let session_id = Uuid::new_v4();
        add_session_id(session_id, &mut events);

        assert_eq!(events[0].session_id, Some(session_id.to_string()));
        assert_eq!(events[1].session_id, Some(session_id.to_string()));
    }

    #[derive(Clone, Copy)]
    struct ErrorClient;

    impl AnalyticsClient for ErrorClient {
        async fn record_analytics(
            &self,
            _api_auth: &APIAuth,
            _events: Vec<AnalyticsEvent>,
        ) -> Result<(), turborepo_api_client::Error> {
            // Simulate an error using a simple error type
            Err(turborepo_api_client::Error::ReadError {
                operation: "record_analytics",
                source: std::io::Error::other("test error"),
            })
        }
    }
}
