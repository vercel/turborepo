use std::{
    future::Future,
    sync::{Arc, Mutex},
};

use turborepo_secret::Credential;

use crate::{
    APIAuth,
    credential_provider::{CredentialProvider, CredentialRecoveryError, StaticCredentialProvider},
};

/// One attempt at an API operation run through an [`ApiSession`].
#[derive(Debug)]
pub enum Attempt<T, E> {
    /// The operation finished; return this value.
    Done(T),
    /// The operation failed without rejecting the credential.
    Failed(E),
    /// The server rejected the credential; recover once and retry.
    Rejected(E),
}

/// What happened when an operation ran through an [`ApiSession`].
#[derive(Debug)]
pub enum SessionOutcome<T, E> {
    /// The first attempt finished.
    Done(T),
    /// An attempt after recovering the credential finished.
    Recovered(T),
    /// An attempt failed for a reason other than a rejected credential.
    Failed(E),
    /// The credential was rejected and no replacement was available, or the
    /// replacement was rejected too. Holds the last attempt's failure.
    Rejected(E),
    /// The credential was rejected and recovery itself failed.
    RecoveryFailed {
        rejected: E,
        error: CredentialRecoveryError,
    },
}

/// One owner of the credential an API client is using, and of the loop that
/// recovers it when a server rejects it.
///
/// Cloning a session shares the same credential state and recovery lock, so a
/// replacement is visible to every caller holding a clone.
#[derive(Clone)]
pub struct ApiSession {
    inner: Arc<SessionInner>,
}

struct SessionInner {
    auth: Mutex<APIAuth>,
    provider: Arc<dyn CredentialProvider>,
    recovery_lock: tokio::sync::Mutex<()>,
}

impl ApiSession {
    pub fn new(auth: APIAuth, provider: Arc<dyn CredentialProvider>) -> Self {
        Self {
            inner: Arc::new(SessionInner {
                auth: Mutex::new(auth),
                provider,
                recovery_lock: tokio::sync::Mutex::new(()),
            }),
        }
    }

    pub fn from_token(token: Credential, provider: Arc<dyn CredentialProvider>) -> Self {
        Self::new(
            APIAuth {
                team_id: None,
                team_slug: None,
                token,
            },
            provider,
        )
    }

    /// A snapshot of the current credentials and team binding.
    pub fn auth(&self) -> APIAuth {
        self.inner
            .auth
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub fn token(&self) -> Credential {
        self.auth().token
    }

    /// Replaces the current token, reporting whether it changed.
    pub fn set_token(&self, token: Credential) -> bool {
        let mut auth = self
            .inner
            .auth
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if auth.token == token {
            return false;
        }
        auth.token = token;
        true
    }

    /// Asks the provider for a fresh credential before the first request of a
    /// run.
    pub async fn refresh_expired(&self) -> Result<Option<Credential>, CredentialRecoveryError> {
        let _guard = self.inner.recovery_lock.lock().await;
        let current = self.token();
        let Some(replacement) = self.inner.provider.refresh_expired(&current).await? else {
            return Ok(None);
        };
        let mut auth = self
            .inner
            .auth
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if auth.token != current {
            return Ok(Some(auth.token.clone()));
        }
        auth.token = replacement.clone();
        Ok(Some(replacement))
    }

    /// Runs an operation and, if the server rejected its credential, recovers
    /// a replacement once and retries with it.
    pub async fn run<T, E, F, Fut>(&self, attempt: F) -> SessionOutcome<T, E>
    where
        F: Fn(APIAuth) -> Fut,
        Fut: Future<Output = Attempt<T, E>>,
    {
        self.run_with_guard(attempt, || true, || {}).await
    }

    /// Like [`Self::run`], with a guard that can stop recovery (for example
    /// when the caller disabled the endpoint for the rest of the run) and a
    /// hook that runs while the recovery lock is still held when no
    /// replacement could be used.
    pub async fn run_with_guard<T, E, F, Fut, AllowRecovery, OnFailure>(
        &self,
        attempt: F,
        allow_recovery: AllowRecovery,
        on_recovery_failed: OnFailure,
    ) -> SessionOutcome<T, E>
    where
        F: Fn(APIAuth) -> Fut,
        Fut: Future<Output = Attempt<T, E>>,
        AllowRecovery: Fn() -> bool + Send + Sync,
        OnFailure: Fn() + Send + Sync,
    {
        let auth = self.auth();
        match attempt(auth.clone()).await {
            Attempt::Done(value) => SessionOutcome::Done(value),
            Attempt::Failed(error) => SessionOutcome::Failed(error),
            Attempt::Rejected(rejected) => {
                match self
                    .recover(&auth.token, &allow_recovery, &on_recovery_failed)
                    .await
                {
                    Ok(Some(_)) => {
                        let auth = self.auth();
                        match attempt(auth).await {
                            Attempt::Done(value) => SessionOutcome::Recovered(value),
                            Attempt::Failed(error) => SessionOutcome::Failed(error),
                            Attempt::Rejected(error) => SessionOutcome::Rejected(error),
                        }
                    }
                    Ok(None) => SessionOutcome::Rejected(rejected),
                    Err(error) => SessionOutcome::RecoveryFailed { rejected, error },
                }
            }
        }
    }

    /// Recovers a replacement for a rejected credential, updating this
    /// session's shared token. `allow_recovery` can suppress retries and
    /// `on_recovery_failed` runs while the recovery lock is held when no
    /// replacement was available.
    pub async fn recover_with_guard<AllowRecovery, OnFailure>(
        &self,
        rejected: &Credential,
        allow_recovery: AllowRecovery,
        on_recovery_failed: OnFailure,
    ) -> Result<Option<Credential>, CredentialRecoveryError>
    where
        AllowRecovery: Fn() -> bool + Send + Sync,
        OnFailure: Fn() + Send + Sync,
    {
        self.recover(rejected, &allow_recovery, &on_recovery_failed)
            .await
    }

    async fn recover<AllowRecovery, OnFailure>(
        &self,
        rejected: &Credential,
        allow_recovery: &AllowRecovery,
        on_recovery_failed: &OnFailure,
    ) -> Result<Option<Credential>, CredentialRecoveryError>
    where
        AllowRecovery: Fn() -> bool + Send + Sync + ?Sized,
        OnFailure: Fn() + Send + Sync + ?Sized,
    {
        let _guard = self.inner.recovery_lock.lock().await;
        if !allow_recovery() {
            return Ok(None);
        }

        let current = self.token();
        if current != *rejected {
            return Ok(Some(current));
        }

        match self.inner.provider.recover_after_forbidden(&current).await {
            Ok(Some(new_token)) if new_token != current => {
                let mut auth = self
                    .inner
                    .auth
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if auth.token != current {
                    return Ok(Some(auth.token.clone()));
                }
                auth.token = new_token.clone();
                Ok(Some(new_token))
            }
            Ok(Some(_)) | Ok(None) => {
                on_recovery_failed();
                Ok(None)
            }
            Err(error) => {
                on_recovery_failed();
                Err(error)
            }
        }
    }
}

impl From<APIAuth> for ApiSession {
    fn from(auth: APIAuth) -> Self {
        Self::new(auth, Arc::new(StaticCredentialProvider))
    }
}

impl From<Credential> for ApiSession {
    fn from(token: Credential) -> Self {
        Self::from_token(token, Arc::new(StaticCredentialProvider))
    }
}

#[cfg(test)]
mod tests {
    use std::{
        future::Future,
        sync::{
            Arc,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        },
        time::Duration,
    };

    use tokio::sync::{Barrier, oneshot};
    use turborepo_secret::Credential;

    use super::{ApiSession, Attempt, SessionOutcome};
    use crate::{APIAuth, CredentialProvider, CredentialRecoveryError, CredentialRecoveryFuture};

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

    struct FnRefreshProvider<F>(F);

    impl<F, Fut> CredentialProvider for FnRefreshProvider<F>
    where
        F: Fn(Credential) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Option<Credential>, CredentialRecoveryError>> + Send + 'static,
    {
        fn recover_after_forbidden<'a>(
            &'a self,
            _rejected: &'a Credential,
        ) -> CredentialRecoveryFuture<'a> {
            Box::pin(std::future::ready(Ok(None)))
        }

        fn refresh_expired<'a>(&'a self, current: &'a Credential) -> CredentialRecoveryFuture<'a> {
            Box::pin((self.0)(current.clone()))
        }
    }

    fn provider<F, Fut>(f: F) -> Arc<dyn CredentialProvider>
    where
        F: Fn(Credential) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Option<Credential>, CredentialRecoveryError>> + Send + 'static,
    {
        Arc::new(FnCredentialProvider(f))
    }

    fn auth(token: &str) -> APIAuth {
        APIAuth {
            team_id: Some("team_1".to_string()),
            team_slug: None,
            token: Credential::from(token),
        }
    }

    #[tokio::test]
    async fn recovers_once_and_retries_with_the_replacement() {
        let recoveries = Arc::new(AtomicUsize::new(0));
        let provider_recoveries = recoveries.clone();
        let session = ApiSession::new(
            auth("old"),
            provider(move |rejected| {
                let recoveries = provider_recoveries.clone();
                async move {
                    assert_eq!(rejected.expose(), "old");
                    recoveries.fetch_add(1, Ordering::SeqCst);
                    Ok(Some(Credential::from("new")))
                }
            }),
        );

        let attempts = Arc::new(std::sync::Mutex::new(Vec::new()));
        let operation_attempts = attempts.clone();
        let outcome = session
            .run(move |auth| {
                let operation_attempts = operation_attempts.clone();
                async move {
                    operation_attempts
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .push(auth.token.expose().to_string());
                    if auth.token.expose() == "old" {
                        Attempt::Rejected("forbidden")
                    } else {
                        Attempt::Done(auth.token.expose().to_string())
                    }
                }
            })
            .await;

        assert!(matches!(outcome, SessionOutcome::Recovered(token) if token == "new"));
        assert_eq!(recoveries.load(Ordering::SeqCst), 1);
        assert_eq!(
            *attempts
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
            ["old", "new"]
        );
        assert_eq!(session.token().expose(), "new");
        assert_eq!(session.auth().team_id.as_deref(), Some("team_1"));
    }

    #[tokio::test]
    async fn a_non_rejection_failure_does_not_recover() {
        let recoveries = Arc::new(AtomicUsize::new(0));
        let provider_recoveries = recoveries.clone();
        let attempts = Arc::new(AtomicUsize::new(0));
        let operation_attempts = attempts.clone();
        let session = ApiSession::new(
            auth("old"),
            provider(move |_| {
                provider_recoveries.fetch_add(1, Ordering::SeqCst);
                async { Ok(Some(Credential::from("new"))) }
            }),
        );

        let outcome = session
            .run(move |_| {
                operation_attempts.fetch_add(1, Ordering::SeqCst);
                async { Attempt::<(), _>::Failed("unavailable") }
            })
            .await;

        assert!(matches!(outcome, SessionOutcome::Failed("unavailable")));
        assert_eq!(recoveries.load(Ordering::SeqCst), 0);
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
        assert_eq!(session.token().expose(), "old");
    }

    #[tokio::test]
    async fn no_replacement_returns_the_rejected_failure_without_retrying() {
        let recoveries = Arc::new(AtomicUsize::new(0));
        let provider_recoveries = recoveries.clone();
        let attempts = Arc::new(AtomicUsize::new(0));
        let operation_attempts = attempts.clone();
        let session = ApiSession::new(
            auth("old"),
            provider(move |_| {
                provider_recoveries.fetch_add(1, Ordering::SeqCst);
                async { Ok(None) }
            }),
        );

        let outcome = session
            .run(move |_| {
                operation_attempts.fetch_add(1, Ordering::SeqCst);
                async { Attempt::<(), _>::Rejected("forbidden") }
            })
            .await;

        assert!(matches!(outcome, SessionOutcome::Rejected("forbidden")));
        assert_eq!(recoveries.load(Ordering::SeqCst), 1);
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
        assert_eq!(session.token().expose(), "old");
    }

    #[tokio::test]
    async fn returning_the_same_token_does_not_retry() {
        let recoveries = Arc::new(AtomicUsize::new(0));
        let provider_recoveries = recoveries.clone();
        let attempts = Arc::new(AtomicUsize::new(0));
        let operation_attempts = attempts.clone();
        let session = ApiSession::new(
            auth("old"),
            provider(move |rejected| {
                provider_recoveries.fetch_add(1, Ordering::SeqCst);
                async move { Ok(Some(rejected)) }
            }),
        );

        let outcome = session
            .run(move |_| {
                operation_attempts.fetch_add(1, Ordering::SeqCst);
                async { Attempt::<(), _>::Rejected("forbidden") }
            })
            .await;

        assert!(matches!(outcome, SessionOutcome::Rejected("forbidden")));
        assert_eq!(recoveries.load(Ordering::SeqCst), 1);
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
        assert_eq!(session.token().expose(), "old");
    }

    #[tokio::test]
    async fn recovery_failure_is_reported_without_a_retry() {
        let attempts = Arc::new(AtomicUsize::new(0));
        let operation_attempts = attempts.clone();
        let session = ApiSession::new(
            auth("old"),
            provider(|_| async { Err("recovery failed".into()) }),
        );

        let outcome = session
            .run(move |_| {
                operation_attempts.fetch_add(1, Ordering::SeqCst);
                async { Attempt::<(), _>::Rejected("forbidden") }
            })
            .await;

        match outcome {
            SessionOutcome::RecoveryFailed { rejected, error } => {
                assert_eq!(rejected, "forbidden");
                assert!(error.to_string().contains("recovery failed"), "{error}");
            }
            _ => panic!("expected recovery failure"),
        }
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
        assert_eq!(session.token().expose(), "old");
    }

    #[tokio::test]
    async fn simultaneous_rejections_recover_once_and_retry_each_operation() {
        const WORKERS: usize = 8;
        let initial_attempts = Arc::new(Barrier::new(WORKERS));
        let recoveries = Arc::new(AtomicUsize::new(0));
        let retries = Arc::new(AtomicUsize::new(0));
        let (recovery_started, started) = oneshot::channel();
        let (release, recovery_release) = oneshot::channel();
        let gate = Arc::new(std::sync::Mutex::new(Some((
            recovery_started,
            recovery_release,
        ))));
        let provider_recoveries = recoveries.clone();
        let provider_gate = gate.clone();
        let session = Arc::new(ApiSession::new(
            auth("old"),
            provider(move |rejected| {
                let recoveries = provider_recoveries.clone();
                let gate = provider_gate.clone();
                async move {
                    recoveries.fetch_add(1, Ordering::SeqCst);
                    assert_eq!(rejected.expose(), "old");
                    let gate = gate.lock().unwrap_or_else(|p| p.into_inner()).take();
                    if let Some((started, release)) = gate {
                        started.send(()).expect("signal recovery start");
                        release.await.expect("wait for recovery release");
                    }
                    Ok(Some(Credential::from("new")))
                }
            }),
        ));

        let tasks: Vec<_> = (0..WORKERS)
            .map(|id| {
                let session = session.clone();
                let initial_attempts = initial_attempts.clone();
                let retries = retries.clone();
                tokio::spawn(async move {
                    session
                        .run(move |auth| {
                            let initial_attempts = initial_attempts.clone();
                            let retries = retries.clone();
                            async move {
                                if auth.token.expose() == "old" {
                                    initial_attempts.wait().await;
                                    Attempt::Rejected("forbidden")
                                } else {
                                    retries.fetch_add(1, Ordering::SeqCst);
                                    Attempt::Done(id)
                                }
                            }
                        })
                        .await
                })
            })
            .collect();

        started.await.expect("recovery started");
        assert_eq!(recoveries.load(Ordering::SeqCst), 1);
        release.send(()).expect("release recovery");

        for (id, task) in tasks.into_iter().enumerate() {
            let outcome = task.await.expect("worker finished");
            assert!(
                matches!(outcome, SessionOutcome::Recovered(value) if value == id),
                "worker {id} got an unexpected outcome"
            );
        }
        assert_eq!(recoveries.load(Ordering::SeqCst), 1);
        assert_eq!(retries.load(Ordering::SeqCst), WORKERS);
        assert_eq!(session.token().expose(), "new");
    }

    #[tokio::test]
    async fn a_stale_rejection_uses_the_changed_token_without_recovering_it() {
        let recoveries = Arc::new(AtomicUsize::new(0));
        let provider_recoveries = recoveries.clone();
        let session = ApiSession::new(
            auth("old"),
            provider(move |_| {
                provider_recoveries.fetch_add(1, Ordering::SeqCst);
                async { Ok(Some(Credential::from("unexpected"))) }
            }),
        );
        let (attempted, old_attempted) = oneshot::channel();
        let (release, old_release) = oneshot::channel();
        let attempted = std::sync::Mutex::new(Some(attempted));
        let old_release = std::sync::Mutex::new(Some(old_release));
        let operation = session.run(|auth| {
            let (attempted, release) = if auth.token.expose() == "old" {
                (
                    attempted.lock().unwrap_or_else(|p| p.into_inner()).take(),
                    old_release.lock().unwrap_or_else(|p| p.into_inner()).take(),
                )
            } else {
                (None, None)
            };
            async move {
                if auth.token.expose() == "old" {
                    attempted.expect("old attempt").send(()).expect("signal");
                    release.expect("release channel").await.expect("wait");
                    Attempt::Rejected("forbidden")
                } else {
                    Attempt::Done(auth.token.expose().to_string())
                }
            }
        });
        tokio::pin!(operation);
        tokio::select! {
            outcome = &mut operation => panic!("operation finished early: {outcome:?}"),
            signal = old_attempted => signal.expect("old attempt started"),
        }
        assert!(session.set_token(Credential::from("new")));
        release.send(()).expect("release old attempt");
        let outcome = operation.await;
        assert!(matches!(outcome, SessionOutcome::Recovered(token) if token == "new"));
        assert_eq!(recoveries.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn guard_stops_recovery_and_waits_do_not_call_the_provider() {
        const WORKERS: usize = 8;
        let allow = Arc::new(AtomicBool::new(true));
        let recoveries = Arc::new(AtomicUsize::new(0));
        let failures = Arc::new(AtomicUsize::new(0));
        let provider_recoveries = recoveries.clone();
        let session = Arc::new(ApiSession::new(
            auth("old"),
            provider(move |_| {
                let recoveries = provider_recoveries.clone();
                async move {
                    recoveries.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(5)).await;
                    Ok(None)
                }
            }),
        ));

        let tasks: Vec<_> = (0..WORKERS)
            .map(|_| {
                let session = session.clone();
                let allow = allow.clone();
                let failures = failures.clone();
                tokio::spawn(async move {
                    let allow_guard = allow.clone();
                    let allow_failure = allow;
                    session
                        .run_with_guard(
                            |_| async { Attempt::<(), _>::Rejected("forbidden") },
                            move || allow_guard.load(Ordering::SeqCst),
                            move || {
                                failures.fetch_add(1, Ordering::SeqCst);
                                allow_failure.store(false, Ordering::SeqCst);
                            },
                        )
                        .await
                })
            })
            .collect();

        for task in tasks {
            let outcome = task.await.expect("worker finished");
            assert!(matches!(outcome, SessionOutcome::Rejected("forbidden")));
        }
        assert_eq!(recoveries.load(Ordering::SeqCst), 1);
        assert_eq!(failures.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn refresh_expired_updates_the_token_before_the_first_request() {
        let session = ApiSession::new(
            auth("old"),
            Arc::new(FnRefreshProvider(|current: Credential| async move {
                assert_eq!(current.expose(), "old");
                Ok(Some(Credential::from("fresh")))
            })),
        );

        let refreshed = session
            .refresh_expired()
            .await
            .expect("refresh succeeds")
            .expect("expired token replaced");
        assert_eq!(refreshed.expose(), "fresh");
        assert_eq!(session.token().expose(), "fresh");

        let outcome: SessionOutcome<String, ()> = session
            .run(|auth| async move { Attempt::Done(auth.token.expose().to_string()) })
            .await;
        assert!(matches!(outcome, SessionOutcome::Done(token) if token == "fresh"));
    }

    #[tokio::test]
    async fn a_static_provider_refreshes_nothing() {
        let session = ApiSession::new(auth("token"), Arc::new(crate::StaticCredentialProvider));
        assert!(session.refresh_expired().await.expect("no error").is_none());
        assert_eq!(session.token().expose(), "token");
    }
}
