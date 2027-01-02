use std::{
    future::Future,
    sync::{Arc, Mutex, MutexGuard},
};

use tokio::sync::Notify;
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TokenVersion(u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RefreshId(u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RefreshKind {
    RecoverAfterForbidden,
    RefreshExpired,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RefreshLease {
    id: RefreshId,
    kind: RefreshKind,
    base_version: TokenVersion,
    base_token: Credential,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum RefreshOwnership {
    Idle,
    Claimed(RefreshId),
    InFlight(RefreshLease),
    FinalizingFailure(RefreshId),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum RecoveryStart {
    StaleOwner,
    RefusedByGuard,
    AlreadyReplaced(Credential),
    InvokeProvider(RefreshLease),
}

#[derive(Debug)]
enum ProviderOutcome<E> {
    Replaced(Credential),
    NoReplacement,
    Failed(E),
}

impl<E> ProviderOutcome<E> {
    fn from_result(result: Result<Option<Credential>, E>) -> Self {
        match result {
            Ok(Some(token)) => Self::Replaced(token),
            Ok(None) => Self::NoReplacement,
            Err(error) => Self::Failed(error),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum RecoveryCompletion<E> {
    Updated(Credential),
    SupersededByCurrent(Credential),
    StaleIgnored,
    RefusedSameToken,
    NoReplacement,
    Failed(E),
}

#[derive(Debug, PartialEq, Eq)]
enum RefreshCompletion<E> {
    Applied(Credential),
    SupersededByCurrent(Credential),
    StaleIgnored,
    NoReplacement,
    Failed(E),
}

#[derive(Debug)]
enum InitialAttemptTransition<T, E> {
    Finish(SessionOutcome<T, E>),
    Recover { rejected: E },
}

#[derive(Debug)]
enum ReplayDecision<T, E> {
    Replay,
    Finish(SessionOutcome<T, E>),
}

fn resolve_initial_attempt<T, E>(attempt: Attempt<T, E>) -> InitialAttemptTransition<T, E> {
    match attempt {
        Attempt::Done(value) => InitialAttemptTransition::Finish(SessionOutcome::Done(value)),
        Attempt::Failed(error) => InitialAttemptTransition::Finish(SessionOutcome::Failed(error)),
        Attempt::Rejected(rejected) => InitialAttemptTransition::Recover { rejected },
    }
}

fn decide_replay<T, E>(
    rejected: E,
    recovery: Result<Option<Credential>, CredentialRecoveryError>,
) -> ReplayDecision<T, E> {
    match recovery {
        Ok(Some(_)) => ReplayDecision::Replay,
        Ok(None) => ReplayDecision::Finish(SessionOutcome::Rejected(rejected)),
        Err(error) => ReplayDecision::Finish(SessionOutcome::RecoveryFailed { rejected, error }),
    }
}

fn resolve_replay_attempt<T, E>(attempt: Attempt<T, E>) -> SessionOutcome<T, E> {
    match attempt {
        Attempt::Done(value) => SessionOutcome::Recovered(value),
        Attempt::Failed(error) => SessionOutcome::Failed(error),
        Attempt::Rejected(error) => SessionOutcome::Rejected(error),
    }
}

struct SessionState {
    auth: APIAuth,
    version: TokenVersion,
    next_refresh_id: u64,
    ownership: RefreshOwnership,
}

impl SessionState {
    fn new(auth: APIAuth) -> Self {
        Self {
            auth,
            version: TokenVersion(0),
            next_refresh_id: 1,
            ownership: RefreshOwnership::Idle,
        }
    }

    fn auth(&self) -> APIAuth {
        self.auth.clone()
    }

    fn set_token(&mut self, token: Credential) -> bool {
        if self.auth.token == token {
            return false;
        }
        self.auth.token = token;
        self.version.0 += 1;
        true
    }

    fn claim_ownership(&mut self) -> Option<RefreshId> {
        if self.ownership != RefreshOwnership::Idle {
            return None;
        }
        let id = RefreshId(self.next_refresh_id);
        self.next_refresh_id += 1;
        self.ownership = RefreshOwnership::Claimed(id);
        Some(id)
    }

    fn start_recovery(
        &mut self,
        id: RefreshId,
        rejected: &Credential,
        allow_recovery: bool,
    ) -> RecoveryStart {
        if self.ownership != RefreshOwnership::Claimed(id) {
            return RecoveryStart::StaleOwner;
        }
        if !allow_recovery {
            self.ownership = RefreshOwnership::Idle;
            return RecoveryStart::RefusedByGuard;
        }
        if self.auth.token != *rejected {
            self.ownership = RefreshOwnership::Idle;
            return RecoveryStart::AlreadyReplaced(self.auth.token.clone());
        }
        let lease = RefreshLease {
            id,
            kind: RefreshKind::RecoverAfterForbidden,
            base_version: self.version,
            base_token: self.auth.token.clone(),
        };
        self.ownership = RefreshOwnership::InFlight(lease.clone());
        RecoveryStart::InvokeProvider(lease)
    }

    fn start_refresh_expired(&mut self, id: RefreshId) -> Option<RefreshLease> {
        if self.ownership != RefreshOwnership::Claimed(id) {
            return None;
        }
        let lease = RefreshLease {
            id,
            kind: RefreshKind::RefreshExpired,
            base_version: self.version,
            base_token: self.auth.token.clone(),
        };
        self.ownership = RefreshOwnership::InFlight(lease.clone());
        Some(lease)
    }

    fn complete_recovery<E>(
        &mut self,
        id: RefreshId,
        outcome: ProviderOutcome<E>,
    ) -> RecoveryCompletion<E> {
        let lease = match &self.ownership {
            RefreshOwnership::InFlight(lease)
                if lease.id == id && lease.kind == RefreshKind::RecoverAfterForbidden =>
            {
                lease.clone()
            }
            _ => return RecoveryCompletion::StaleIgnored,
        };

        match outcome {
            ProviderOutcome::Replaced(new_token) if new_token != lease.base_token => {
                self.ownership = RefreshOwnership::Idle;
                if self.version != lease.base_version {
                    if self.auth.token != lease.base_token {
                        return RecoveryCompletion::SupersededByCurrent(self.auth.token.clone());
                    }
                    return RecoveryCompletion::StaleIgnored;
                }
                self.auth.token = new_token.clone();
                self.version.0 += 1;
                RecoveryCompletion::Updated(new_token)
            }
            ProviderOutcome::Replaced(_) => {
                self.ownership = RefreshOwnership::FinalizingFailure(id);
                RecoveryCompletion::RefusedSameToken
            }
            ProviderOutcome::NoReplacement => {
                self.ownership = RefreshOwnership::FinalizingFailure(id);
                RecoveryCompletion::NoReplacement
            }
            ProviderOutcome::Failed(error) => {
                self.ownership = RefreshOwnership::FinalizingFailure(id);
                RecoveryCompletion::Failed(error)
            }
        }
    }

    fn complete_refresh_expired<E>(
        &mut self,
        id: RefreshId,
        outcome: ProviderOutcome<E>,
    ) -> RefreshCompletion<E> {
        let lease = match &self.ownership {
            RefreshOwnership::InFlight(lease)
                if lease.id == id && lease.kind == RefreshKind::RefreshExpired =>
            {
                lease.clone()
            }
            _ => return RefreshCompletion::StaleIgnored,
        };

        self.ownership = RefreshOwnership::Idle;
        match outcome {
            ProviderOutcome::Replaced(replacement) => {
                if self.version != lease.base_version {
                    return RefreshCompletion::SupersededByCurrent(self.auth.token.clone());
                }
                if self.auth.token != replacement {
                    self.auth.token = replacement.clone();
                    self.version.0 += 1;
                }
                RefreshCompletion::Applied(replacement)
            }
            ProviderOutcome::NoReplacement => RefreshCompletion::NoReplacement,
            ProviderOutcome::Failed(error) => RefreshCompletion::Failed(error),
        }
    }

    fn release_ownership(&mut self, id: RefreshId) -> bool {
        let owns = match &self.ownership {
            RefreshOwnership::Claimed(active) | RefreshOwnership::FinalizingFailure(active) => {
                *active == id
            }
            RefreshOwnership::InFlight(lease) => lease.id == id,
            RefreshOwnership::Idle => false,
        };
        if owns {
            self.ownership = RefreshOwnership::Idle;
        }
        owns
    }
}

/// One owner of the credential an API client is using, and of the loop that
/// recovers it when a server rejects it.
///
/// Cloning a session shares the same credential state and recovery ownership,
/// so a replacement is visible to every caller holding a clone.
#[derive(Clone)]
pub struct ApiSession {
    inner: Arc<SessionInner>,
}

struct SessionInner {
    state: Mutex<SessionState>,
    provider: Arc<dyn CredentialProvider>,
    ownership_changed: Notify,
}

/// Releases refresh ownership and wakes waiting callers even when the owning
/// future is cancelled or a guard/failure hook unwinds.
struct OwnershipGuard<'a> {
    inner: &'a SessionInner,
    id: RefreshId,
}

impl Drop for OwnershipGuard<'_> {
    fn drop(&mut self) {
        {
            let mut state = self
                .inner
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.release_ownership(self.id);
        }
        self.inner.ownership_changed.notify_waiters();
    }
}

impl ApiSession {
    pub fn new(auth: APIAuth, provider: Arc<dyn CredentialProvider>) -> Self {
        Self {
            inner: Arc::new(SessionInner {
                state: Mutex::new(SessionState::new(auth)),
                provider,
                ownership_changed: Notify::new(),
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

    fn lock_state(&self) -> MutexGuard<'_, SessionState> {
        self.inner
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    async fn acquire_ownership(&self) -> OwnershipGuard<'_> {
        loop {
            let notified = self.inner.ownership_changed.notified();
            tokio::pin!(notified);
            // Register before checking ownership so a release immediately after
            // unlocking cannot be missed.
            notified.as_mut().enable();

            if let Some(id) = self.lock_state().claim_ownership() {
                return OwnershipGuard {
                    inner: &self.inner,
                    id,
                };
            }

            notified.await;
        }
    }

    /// A snapshot of the current credentials and team binding.
    pub fn auth(&self) -> APIAuth {
        self.lock_state().auth()
    }

    pub fn token(&self) -> Credential {
        self.auth().token
    }

    /// Replaces the current token, reporting whether it changed.
    pub fn set_token(&self, token: Credential) -> bool {
        self.lock_state().set_token(token)
    }

    /// Asks the provider for a fresh credential before the first request of a
    /// run.
    pub async fn refresh_expired(&self) -> Result<Option<Credential>, CredentialRecoveryError> {
        let guard = self.acquire_ownership().await;
        let Some(lease) = self.lock_state().start_refresh_expired(guard.id) else {
            return Ok(None);
        };

        let outcome = ProviderOutcome::from_result(
            self.inner.provider.refresh_expired(&lease.base_token).await,
        );
        let completion = self
            .lock_state()
            .complete_refresh_expired(lease.id, outcome);

        match completion {
            RefreshCompletion::Applied(token) | RefreshCompletion::SupersededByCurrent(token) => {
                Ok(Some(token))
            }
            RefreshCompletion::NoReplacement | RefreshCompletion::StaleIgnored => Ok(None),
            RefreshCompletion::Failed(error) => Err(error),
        }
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
    /// hook that runs while recovery ownership is still held when no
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
        let rejected = match resolve_initial_attempt(attempt(auth.clone()).await) {
            InitialAttemptTransition::Finish(outcome) => return outcome,
            InitialAttemptTransition::Recover { rejected } => rejected,
        };
        let recovery = self
            .recover(&auth.token, &allow_recovery, &on_recovery_failed)
            .await;
        match decide_replay(rejected, recovery) {
            ReplayDecision::Finish(outcome) => outcome,
            ReplayDecision::Replay => {
                let auth = self.auth();
                resolve_replay_attempt(attempt(auth).await)
            }
        }
    }

    /// Recovers a replacement for a rejected credential, updating this
    /// session's shared token. `allow_recovery` can suppress retries and
    /// `on_recovery_failed` runs while recovery ownership is held when no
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
        let guard = self.acquire_ownership().await;
        // Guard callbacks may read `self.token()`, so evaluate them outside
        // `self.inner.state` while ownership is held.
        let allow = allow_recovery();
        let lease = match self.lock_state().start_recovery(guard.id, rejected, allow) {
            RecoveryStart::RefusedByGuard | RecoveryStart::StaleOwner => return Ok(None),
            RecoveryStart::AlreadyReplaced(token) => return Ok(Some(token)),
            RecoveryStart::InvokeProvider(lease) => lease,
        };

        let outcome = ProviderOutcome::from_result(
            self.inner
                .provider
                .recover_after_forbidden(&lease.base_token)
                .await,
        );
        let completion = self.lock_state().complete_recovery(lease.id, outcome);

        match completion {
            RecoveryCompletion::Updated(token) | RecoveryCompletion::SupersededByCurrent(token) => {
                Ok(Some(token))
            }
            RecoveryCompletion::StaleIgnored => Ok(None),
            RecoveryCompletion::RefusedSameToken | RecoveryCompletion::NoReplacement => {
                on_recovery_failed();
                Ok(None)
            }
            RecoveryCompletion::Failed(error) => {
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
    };

    use proptest::prelude::*;
    use tokio::sync::{Barrier, oneshot};
    use turborepo_secret::Credential;

    use super::{
        ApiSession, Attempt, InitialAttemptTransition, ProviderOutcome, RecoveryCompletion,
        RecoveryStart, RefreshCompletion, RefreshId, RefreshKind, RefreshOwnership, ReplayDecision,
        SessionOutcome, SessionState, TokenVersion, decide_replay, resolve_initial_attempt,
        resolve_replay_attempt,
    };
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
        let initial_attempts = Arc::new(Barrier::new(WORKERS));
        let allow = Arc::new(AtomicBool::new(true));
        let recoveries = Arc::new(AtomicUsize::new(0));
        let failures = Arc::new(AtomicUsize::new(0));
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
            provider(move |_| {
                let recoveries = provider_recoveries.clone();
                let gate = provider_gate.clone();
                async move {
                    recoveries.fetch_add(1, Ordering::SeqCst);
                    let gate = gate.lock().unwrap_or_else(|p| p.into_inner()).take();
                    if let Some((started, release)) = gate {
                        started.send(()).expect("signal recovery start");
                        release.await.expect("wait for recovery release");
                    }
                    Ok(None)
                }
            }),
        ));

        let tasks: Vec<_> = (0..WORKERS)
            .map(|_| {
                let session = session.clone();
                let initial_attempts = initial_attempts.clone();
                let allow = allow.clone();
                let failures = failures.clone();
                tokio::spawn(async move {
                    let allow_guard = allow.clone();
                    let allow_failure = allow;
                    session
                        .run_with_guard(
                            move |_| {
                                let initial_attempts = initial_attempts.clone();
                                async move {
                                    initial_attempts.wait().await;
                                    Attempt::<(), _>::Rejected("forbidden")
                                }
                            },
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

        started.await.expect("recovery started");
        assert_eq!(recoveries.load(Ordering::SeqCst), 1);
        release.send(()).expect("release recovery");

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

    #[test]
    fn replay_transition_table_enforces_at_most_one_recovery_and_replay() {
        assert!(matches!(
            resolve_initial_attempt::<_, &str>(Attempt::Done(1)),
            InitialAttemptTransition::Finish(SessionOutcome::Done(1))
        ));
        assert!(matches!(
            resolve_initial_attempt::<i32, _>(Attempt::Failed("io")),
            InitialAttemptTransition::Finish(SessionOutcome::Failed("io"))
        ));
        assert!(matches!(
            resolve_initial_attempt::<i32, _>(Attempt::Rejected("403")),
            InitialAttemptTransition::Recover { rejected: "403" }
        ));

        assert!(matches!(
            decide_replay::<i32, _>("403", Ok(Some(Credential::from("new")))),
            ReplayDecision::Replay
        ));
        assert!(matches!(
            decide_replay::<i32, _>("403", Ok(None)),
            ReplayDecision::Finish(SessionOutcome::Rejected("403"))
        ));
        assert!(matches!(
            decide_replay::<i32, _>("403", Err("boom".into())),
            ReplayDecision::Finish(SessionOutcome::RecoveryFailed {
                rejected: "403",
                ..
            })
        ));

        assert!(matches!(
            resolve_replay_attempt::<_, &str>(Attempt::Done(2)),
            SessionOutcome::Recovered(2)
        ));
        assert!(matches!(
            resolve_replay_attempt::<i32, _>(Attempt::Failed("timeout")),
            SessionOutcome::Failed("timeout")
        ));
        assert!(matches!(
            resolve_replay_attempt::<i32, _>(Attempt::Rejected("still-403")),
            SessionOutcome::Rejected("still-403")
        ));
    }

    #[test]
    fn session_state_transition_table_enforces_ownership_staleness_and_refusal() {
        let mut state = SessionState::new(auth("tok-a"));
        assert!(!state.set_token(Credential::from("tok-a")));
        assert_eq!(state.version, TokenVersion(0));

        // Only one caller may own refresh/recovery at a time.
        let owner = state.claim_ownership().expect("idle session grants claim");
        assert!(state.claim_ownership().is_none());

        // Non-owner calls do not mutate state.
        let bogus = RefreshId(999);
        assert_eq!(
            state.start_recovery(bogus, &Credential::from("tok-a"), true),
            RecoveryStart::StaleOwner
        );
        assert!(state.start_refresh_expired(bogus).is_none());
        assert!(!state.release_ownership(bogus));
        assert_eq!(state.ownership, RefreshOwnership::Claimed(owner));

        // Guard refusal returns to Idle without changing token or version.
        assert_eq!(
            state.start_recovery(owner, &Credential::from("tok-a"), false),
            RecoveryStart::RefusedByGuard
        );
        assert_eq!(state.ownership, RefreshOwnership::Idle);
        assert_eq!(state.version, TokenVersion(0));

        // Stale rejection reuses the already-updated token and returns to Idle.
        assert!(state.set_token(Credential::from("tok-b")));
        assert_eq!(state.version, TokenVersion(1));
        let owner = state.claim_ownership().expect("idle after guard refusal");
        assert_eq!(
            state.start_recovery(owner, &Credential::from("tok-a"), true),
            RecoveryStart::AlreadyReplaced(Credential::from("tok-b"))
        );
        assert_eq!(state.ownership, RefreshOwnership::Idle);

        // Fresh recovery updates token, advances version, and releases ownership.
        let owner = state.claim_ownership().expect("idle");
        let lease = match state.start_recovery(owner, &Credential::from("tok-b"), true) {
            RecoveryStart::InvokeProvider(lease) => lease,
            other => panic!("expected InvokeProvider, got {other:?}"),
        };
        assert_eq!(lease.kind, RefreshKind::RecoverAfterForbidden);
        assert_eq!(
            state.complete_refresh_expired::<&str>(
                lease.id,
                ProviderOutcome::Replaced(Credential::from("wrong-kind"))
            ),
            RefreshCompletion::StaleIgnored
        );
        assert_eq!(
            state.complete_recovery::<&str>(
                lease.id,
                ProviderOutcome::Replaced(Credential::from("tok-c"))
            ),
            RecoveryCompletion::Updated(Credential::from("tok-c"))
        );
        assert_eq!(state.auth.token.expose(), "tok-c");
        assert_eq!(state.version, TokenVersion(2));
        assert_eq!(state.ownership, RefreshOwnership::Idle);

        // Out-of-band token update supersedes an in-flight recovery without clobbering.
        let owner = state.claim_ownership().expect("idle");
        let lease = match state.start_recovery(owner, &Credential::from("tok-c"), true) {
            RecoveryStart::InvokeProvider(lease) => lease,
            other => panic!("expected InvokeProvider, got {other:?}"),
        };
        assert!(state.set_token(Credential::from("tok-override")));
        assert_eq!(
            state.complete_recovery::<&str>(
                lease.id,
                ProviderOutcome::Replaced(Credential::from("tok-stale"))
            ),
            RecoveryCompletion::SupersededByCurrent(Credential::from("tok-override"))
        );
        assert_eq!(state.auth.token.expose(), "tok-override");
        assert_eq!(state.ownership, RefreshOwnership::Idle);

        // ABA out-of-band update (`override -> other -> override`) refuses stale
        // clobber.
        let owner = state.claim_ownership().expect("idle");
        let lease = match state.start_recovery(owner, &Credential::from("tok-override"), true) {
            RecoveryStart::InvokeProvider(lease) => lease,
            other => panic!("expected InvokeProvider, got {other:?}"),
        };
        assert!(state.set_token(Credential::from("tok-mid")));
        assert!(state.set_token(Credential::from("tok-override")));
        assert_eq!(
            state.complete_recovery::<&str>(
                lease.id,
                ProviderOutcome::Replaced(Credential::from("tok-stale"))
            ),
            RecoveryCompletion::StaleIgnored
        );
        assert_eq!(state.auth.token.expose(), "tok-override");
        assert_eq!(state.ownership, RefreshOwnership::Idle);

        // Refusal and failure hold FinalizingFailure until explicitly released.
        for outcome in [
            ProviderOutcome::Replaced(Credential::from("tok-override")),
            ProviderOutcome::NoReplacement,
            ProviderOutcome::Failed("err"),
        ] {
            let owner = state.claim_ownership().expect("idle");
            let lease = match state.start_recovery(owner, &Credential::from("tok-override"), true) {
                RecoveryStart::InvokeProvider(lease) => lease,
                other => panic!("expected InvokeProvider, got {other:?}"),
            };
            let completion = state.complete_recovery(lease.id, outcome);
            assert!(matches!(
                completion,
                RecoveryCompletion::RefusedSameToken
                    | RecoveryCompletion::NoReplacement
                    | RecoveryCompletion::Failed("err")
            ));
            assert_eq!(state.ownership, RefreshOwnership::FinalizingFailure(owner));
            assert!(state.claim_ownership().is_none());
            assert!(state.release_ownership(owner));
            assert_eq!(state.ownership, RefreshOwnership::Idle);
        }

        // RefreshExpired applies fresh tokens, ignores stale overwrites, and releases
        // on cancel.
        let owner = state.claim_ownership().expect("idle");
        let lease = state.start_refresh_expired(owner).expect("refresh lease");
        assert_eq!(
            state.complete_recovery::<&str>(
                lease.id,
                ProviderOutcome::Replaced(Credential::from("wrong-kind"))
            ),
            RecoveryCompletion::StaleIgnored
        );
        assert!(state.set_token(Credential::from("tok-newest")));
        assert_eq!(
            state.complete_refresh_expired::<&str>(
                lease.id,
                ProviderOutcome::Replaced(Credential::from("tok-old-refresh"))
            ),
            RefreshCompletion::SupersededByCurrent(Credential::from("tok-newest"))
        );
        assert_eq!(state.auth.token.expose(), "tok-newest");

        let owner = state.claim_ownership().expect("idle");
        let lease = state.start_refresh_expired(owner).expect("refresh lease");
        assert!(state.release_ownership(owner));
        assert_eq!(state.ownership, RefreshOwnership::Idle);
        assert_eq!(
            state.complete_refresh_expired::<&str>(
                lease.id,
                ProviderOutcome::Replaced(Credential::from("tok-after-cancel"))
            ),
            RefreshCompletion::StaleIgnored
        );
        assert_eq!(state.auth.token.expose(), "tok-newest");
    }

    #[derive(Debug, Clone)]
    enum HistoryStep {
        SetToken(u8),
        Claim,
        StartRecovery {
            use_stale_id: bool,
            rejected: u8,
            allow: bool,
        },
        StartRefresh {
            use_stale_id: bool,
        },
        CompleteRecovery {
            use_stale_id: bool,
            outcome: StepOutcome,
        },
        CompleteRefresh {
            use_stale_id: bool,
            outcome: StepOutcome,
        },
        Cancel {
            use_stale_id: bool,
        },
    }

    #[derive(Debug, Clone, Copy)]
    enum StepOutcome {
        Replaced(u8),
        NoReplacement,
        Failed,
    }

    fn token_for(index: u8) -> Credential {
        Credential::from(format!("tok-{}", index % 4))
    }

    fn step_outcome_strategy() -> impl Strategy<Value = StepOutcome> {
        prop_oneof![
            (0u8..4).prop_map(StepOutcome::Replaced),
            Just(StepOutcome::NoReplacement),
            Just(StepOutcome::Failed),
        ]
    }

    fn history_step_strategy() -> impl Strategy<Value = HistoryStep> {
        prop_oneof![
            (0u8..4).prop_map(HistoryStep::SetToken),
            Just(HistoryStep::Claim),
            (any::<bool>(), 0u8..4, any::<bool>()).prop_map(|(use_stale_id, rejected, allow)| {
                HistoryStep::StartRecovery {
                    use_stale_id,
                    rejected,
                    allow,
                }
            }),
            any::<bool>().prop_map(|use_stale_id| HistoryStep::StartRefresh { use_stale_id }),
            (any::<bool>(), step_outcome_strategy()).prop_map(|(use_stale_id, outcome)| {
                HistoryStep::CompleteRecovery {
                    use_stale_id,
                    outcome,
                }
            }),
            (any::<bool>(), step_outcome_strategy()).prop_map(|(use_stale_id, outcome)| {
                HistoryStep::CompleteRefresh {
                    use_stale_id,
                    outcome,
                }
            }),
            any::<bool>().prop_map(|use_stale_id| HistoryStep::Cancel { use_stale_id }),
        ]
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum OracleOwner {
        Idle,
        Claimed(u64),
        InFlight {
            id: u64,
            kind: RefreshKind,
            base_version: u64,
            base_token: String,
        },
        FinalizingFailure(u64),
    }

    struct SessionOracle {
        token: String,
        version: u64,
        next_id: u64,
        owner: OracleOwner,
        known_ids: Vec<u64>,
    }

    impl SessionOracle {
        fn new(initial: &str) -> Self {
            Self {
                token: initial.to_string(),
                version: 0,
                next_id: 1,
                owner: OracleOwner::Idle,
                known_ids: vec![0],
            }
        }

        fn active_id(&self) -> Option<u64> {
            match &self.owner {
                OracleOwner::Idle => None,
                OracleOwner::Claimed(id)
                | OracleOwner::InFlight { id, .. }
                | OracleOwner::FinalizingFailure(id) => Some(*id),
            }
        }

        fn pick_id(&self, use_stale_id: bool) -> RefreshId {
            if use_stale_id {
                let stale = self
                    .known_ids
                    .iter()
                    .rev()
                    .copied()
                    .find(|id| Some(*id) != self.active_id())
                    .unwrap_or(0);
                RefreshId(stale)
            } else {
                RefreshId(self.active_id().unwrap_or(0))
            }
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(256))]

        #[test]
        fn session_state_histories_preserve_ownership_and_staleness_invariants(
            steps in proptest::collection::vec(history_step_strategy(), 1..64),
        ) {
            let mut state = SessionState::new(auth("tok-0"));
            let mut oracle = SessionOracle::new("tok-0");

            for step in steps {
                match step {
                    HistoryStep::SetToken(index) => {
                        let tok = token_for(index);
                        let changed = state.set_token(tok.clone());
                        let expected_changed = oracle.token != tok.expose();
                        prop_assert_eq!(changed, expected_changed);
                        if expected_changed {
                            oracle.token = tok.expose().to_string();
                            oracle.version += 1;
                        }
                    }
                    HistoryStep::Claim => {
                        let claimed = state.claim_ownership();
                        if oracle.owner == OracleOwner::Idle {
                            let id = oracle.next_id;
                            oracle.next_id += 1;
                            oracle.known_ids.push(id);
                            oracle.owner = OracleOwner::Claimed(id);
                            prop_assert_eq!(claimed, Some(RefreshId(id)));
                        } else {
                            prop_assert_eq!(claimed, None);
                        }
                    }
                    HistoryStep::StartRecovery {
                        use_stale_id,
                        rejected,
                        allow,
                    } => {
                        let id = oracle.pick_id(use_stale_id);
                        let rejected_tok = token_for(rejected);
                        let start = state.start_recovery(id, &rejected_tok, allow);
                        match oracle.owner {
                            OracleOwner::Claimed(active) if active == id.0 => {
                                if !allow {
                                    oracle.owner = OracleOwner::Idle;
                                    prop_assert_eq!(start, RecoveryStart::RefusedByGuard);
                                } else if oracle.token != rejected_tok.expose() {
                                    oracle.owner = OracleOwner::Idle;
                                    prop_assert_eq!(
                                        start,
                                        RecoveryStart::AlreadyReplaced(Credential::from(
                                            oracle.token.as_str()
                                        ))
                                    );
                                } else {
                                    oracle.owner = OracleOwner::InFlight {
                                        id: active,
                                        kind: RefreshKind::RecoverAfterForbidden,
                                        base_version: oracle.version,
                                        base_token: oracle.token.clone(),
                                    };
                                    match start {
                                        RecoveryStart::InvokeProvider(lease) => {
                                            prop_assert_eq!(lease.id, RefreshId(active));
                                            prop_assert_eq!(
                                                lease.base_version,
                                                TokenVersion(oracle.version)
                                            );
                                            prop_assert_eq!(
                                                lease.base_token.expose(),
                                                oracle.token.as_str()
                                            );
                                        }
                                        other => prop_assert!(
                                            false,
                                            "expected InvokeProvider, got {other:?}"
                                        ),
                                    }
                                }
                            }
                            _ => prop_assert_eq!(start, RecoveryStart::StaleOwner),
                        }
                    }
                    HistoryStep::StartRefresh { use_stale_id } => {
                        let id = oracle.pick_id(use_stale_id);
                        let lease = state.start_refresh_expired(id);
                        match oracle.owner {
                            OracleOwner::Claimed(active) if active == id.0 => {
                                oracle.owner = OracleOwner::InFlight {
                                    id: active,
                                    kind: RefreshKind::RefreshExpired,
                                    base_version: oracle.version,
                                    base_token: oracle.token.clone(),
                                };
                                let lease = lease.expect("claimed owner starts refresh");
                                prop_assert_eq!(lease.id, RefreshId(active));
                                prop_assert_eq!(lease.base_version, TokenVersion(oracle.version));
                                prop_assert_eq!(lease.base_token.expose(), oracle.token.as_str());
                            }
                            _ => prop_assert!(lease.is_none()),
                        }
                    }
                    HistoryStep::CompleteRecovery {
                        use_stale_id,
                        outcome,
                    } => {
                        let id = oracle.pick_id(use_stale_id);
                        let provider_outcome = match outcome {
                            StepOutcome::Replaced(i) => ProviderOutcome::Replaced(token_for(i)),
                            StepOutcome::NoReplacement => ProviderOutcome::NoReplacement,
                            StepOutcome::Failed => ProviderOutcome::Failed("err"),
                        };
                        let completion = state.complete_recovery(id, provider_outcome);
                        match oracle.owner.clone() {
                            OracleOwner::InFlight {
                                id: active,
                                kind: RefreshKind::RecoverAfterForbidden,
                                base_version,
                                base_token,
                            } if active == id.0 => match outcome {
                                StepOutcome::Replaced(i)
                                    if token_for(i).expose() != base_token.as_str() =>
                                {
                                    oracle.owner = OracleOwner::Idle;
                                    if oracle.version != base_version {
                                        if oracle.token != base_token {
                                            prop_assert_eq!(
                                                completion,
                                                RecoveryCompletion::SupersededByCurrent(
                                                    Credential::from(oracle.token.as_str())
                                                )
                                            );
                                        } else {
                                            prop_assert_eq!(
                                                completion,
                                                RecoveryCompletion::StaleIgnored
                                            );
                                        }
                                    } else {
                                        let next = token_for(i);
                                        oracle.token = next.expose().to_string();
                                        oracle.version += 1;
                                        prop_assert_eq!(
                                            completion,
                                            RecoveryCompletion::Updated(next)
                                        );
                                    }
                                }
                                StepOutcome::Replaced(_) => {
                                    oracle.owner = OracleOwner::FinalizingFailure(active);
                                    prop_assert_eq!(
                                        completion,
                                        RecoveryCompletion::RefusedSameToken
                                    );
                                }
                                StepOutcome::NoReplacement => {
                                    oracle.owner = OracleOwner::FinalizingFailure(active);
                                    prop_assert_eq!(completion, RecoveryCompletion::NoReplacement);
                                }
                                StepOutcome::Failed => {
                                    oracle.owner = OracleOwner::FinalizingFailure(active);
                                    prop_assert_eq!(completion, RecoveryCompletion::Failed("err"));
                                }
                            },
                            _ => prop_assert_eq!(completion, RecoveryCompletion::StaleIgnored),
                        }
                    }
                    HistoryStep::CompleteRefresh {
                        use_stale_id,
                        outcome,
                    } => {
                        let id = oracle.pick_id(use_stale_id);
                        let provider_outcome = match outcome {
                            StepOutcome::Replaced(i) => ProviderOutcome::Replaced(token_for(i)),
                            StepOutcome::NoReplacement => ProviderOutcome::NoReplacement,
                            StepOutcome::Failed => ProviderOutcome::Failed("err"),
                        };
                        let completion = state.complete_refresh_expired(id, provider_outcome);
                        match oracle.owner.clone() {
                            OracleOwner::InFlight {
                                id: active,
                                kind: RefreshKind::RefreshExpired,
                                base_version,
                                ..
                            } if active == id.0 => {
                                oracle.owner = OracleOwner::Idle;
                                match outcome {
                                    StepOutcome::Replaced(i) => {
                                        if oracle.version != base_version {
                                            prop_assert_eq!(
                                                completion,
                                                RefreshCompletion::SupersededByCurrent(
                                                    Credential::from(oracle.token.as_str())
                                                )
                                            );
                                        } else {
                                            let next = token_for(i);
                                            if oracle.token != next.expose() {
                                                oracle.token = next.expose().to_string();
                                                oracle.version += 1;
                                            }
                                            prop_assert_eq!(
                                                completion,
                                                RefreshCompletion::Applied(next)
                                            );
                                        }
                                    }
                                    StepOutcome::NoReplacement => {
                                        prop_assert_eq!(
                                            completion,
                                            RefreshCompletion::NoReplacement
                                        );
                                    }
                                    StepOutcome::Failed => {
                                        prop_assert_eq!(
                                            completion,
                                            RefreshCompletion::Failed("err")
                                        );
                                    }
                                }
                            }
                            _ => prop_assert_eq!(completion, RefreshCompletion::StaleIgnored),
                        }
                    }
                    HistoryStep::Cancel { use_stale_id } => {
                        let id = oracle.pick_id(use_stale_id);
                        let released = state.release_ownership(id);
                        let expected_released = oracle.active_id() == Some(id.0);
                        prop_assert_eq!(released, expected_released);
                        if expected_released {
                            oracle.owner = OracleOwner::Idle;
                        }
                    }
                }

                prop_assert_eq!(state.auth.token.expose(), oracle.token.as_str());
                prop_assert_eq!(state.version, TokenVersion(oracle.version));
                let state_is_idle = state.ownership == RefreshOwnership::Idle;
                prop_assert_eq!(state_is_idle, oracle.owner == OracleOwner::Idle);
            }
        }
    }

    #[tokio::test]
    async fn replacement_rejection_does_not_recover_or_retry_a_second_time() {
        let recoveries = Arc::new(AtomicUsize::new(0));
        let provider_recoveries = recoveries.clone();
        let session = ApiSession::new(
            auth("old"),
            provider(move |_| {
                provider_recoveries.fetch_add(1, Ordering::SeqCst);
                async { Ok(Some(Credential::from("new"))) }
            }),
        );

        let attempts = Arc::new(std::sync::Mutex::new(Vec::new()));
        let operation_attempts = attempts.clone();
        let outcome = session
            .run(move |auth| {
                let operation_attempts = operation_attempts.clone();
                async move {
                    let token = auth.token.expose().to_string();
                    operation_attempts
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .push(token.clone());
                    if token == "old" {
                        Attempt::<(), _>::Rejected("first-403")
                    } else {
                        Attempt::Rejected("second-403")
                    }
                }
            })
            .await;

        assert!(matches!(outcome, SessionOutcome::Rejected("second-403")));
        assert_eq!(recoveries.load(Ordering::SeqCst), 1);
        assert_eq!(
            *attempts.lock().unwrap_or_else(|p| p.into_inner()),
            ["old", "new"]
        );
        assert_eq!(session.token().expose(), "new");
    }

    #[tokio::test]
    async fn stale_recovery_completion_does_not_clobber_newer_token() {
        let (started_tx, started_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        let gate = Arc::new(std::sync::Mutex::new(Some((started_tx, release_rx))));
        let provider_gate = gate.clone();
        let session = ApiSession::new(
            auth("old"),
            provider(move |_| {
                let gate = provider_gate.clone();
                async move {
                    let (started, release) = gate
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .take()
                        .expect("provider invoked once");
                    started.send(()).expect("signal provider start");
                    release.await.expect("wait for release");
                    Ok(Some(Credential::from("stale-new")))
                }
            }),
        );

        let run_session = session.clone();
        let task = tokio::spawn(async move {
            run_session
                .run(|auth| async move {
                    if auth.token.expose() == "old" {
                        Attempt::Rejected("forbidden")
                    } else {
                        Attempt::Done(auth.token.expose().to_string())
                    }
                })
                .await
        });

        started_rx.await.expect("recovery entered provider");
        assert!(session.set_token(Credential::from("override")));
        release_tx.send(()).expect("release stale provider");

        let outcome = task.await.expect("task finished");
        assert!(matches!(outcome, SessionOutcome::Recovered(tok) if tok == "override"));
        assert_eq!(session.token().expose(), "override");
    }

    #[tokio::test]
    async fn stale_refresh_expired_completion_does_not_clobber_newer_token() {
        let (started_tx, started_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        let gate = Arc::new(std::sync::Mutex::new(Some((started_tx, release_rx))));
        let provider_gate = gate.clone();
        let session = ApiSession::new(
            auth("old"),
            Arc::new(FnRefreshProvider(move |_| {
                let gate = provider_gate.clone();
                async move {
                    let (started, release) = gate
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .take()
                        .expect("refresh invoked once");
                    started.send(()).expect("signal refresh start");
                    release.await.expect("wait for release");
                    Ok(Some(Credential::from("stale-fresh")))
                }
            })),
        );

        let refresh_session = session.clone();
        let task = tokio::spawn(async move { refresh_session.refresh_expired().await });

        started_rx.await.expect("refresh entered provider");
        assert!(session.set_token(Credential::from("override")));
        release_tx.send(()).expect("release stale refresh");

        let returned = task
            .await
            .expect("task finished")
            .expect("no error")
            .expect("returns active token");
        assert_eq!(returned.expose(), "override");
        assert_eq!(session.token().expose(), "override");
    }

    #[tokio::test]
    async fn concurrent_refresh_expired_satisfies_waiting_recovery_without_extra_provider_call() {
        struct CombinedProvider {
            refresh_calls: AtomicUsize,
            recover_calls: AtomicUsize,
            gate: std::sync::Mutex<Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>>,
        }

        impl CredentialProvider for CombinedProvider {
            fn recover_after_forbidden<'a>(
                &'a self,
                _rejected: &'a Credential,
            ) -> CredentialRecoveryFuture<'a> {
                self.recover_calls.fetch_add(1, Ordering::SeqCst);
                Box::pin(async { Ok(Some(Credential::from("unexpected-recover"))) })
            }

            fn refresh_expired<'a>(
                &'a self,
                _current: &'a Credential,
            ) -> CredentialRecoveryFuture<'a> {
                self.refresh_calls.fetch_add(1, Ordering::SeqCst);
                let gate = self.gate.lock().unwrap_or_else(|p| p.into_inner()).take();
                Box::pin(async move {
                    if let Some((started, release)) = gate {
                        started.send(()).expect("signal refresh start");
                        release.await.expect("wait for refresh release");
                    }
                    Ok(Some(Credential::from("refreshed")))
                })
            }
        }

        let (started_tx, started_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        let combined = Arc::new(CombinedProvider {
            refresh_calls: AtomicUsize::new(0),
            recover_calls: AtomicUsize::new(0),
            gate: std::sync::Mutex::new(Some((started_tx, release_rx))),
        });
        let session = ApiSession::new(auth("old"), combined.clone());

        let refresh_session = session.clone();
        let refresh_task = tokio::spawn(async move { refresh_session.refresh_expired().await });

        started_rx.await.expect("refresh owns session");

        let recover_session = session.clone();
        let recover_task = tokio::spawn(async move {
            recover_session
                .run(|auth| async move {
                    if auth.token.expose() == "old" {
                        Attempt::Rejected("forbidden")
                    } else {
                        Attempt::Done(auth.token.expose().to_string())
                    }
                })
                .await
        });

        tokio::task::yield_now().await;
        release_tx.send(()).expect("release refresh");

        let refreshed = refresh_task
            .await
            .expect("refresh task")
            .expect("refresh ok")
            .expect("refreshed token");
        assert_eq!(refreshed.expose(), "refreshed");

        let outcome = recover_task.await.expect("recover task");
        assert!(matches!(outcome, SessionOutcome::Recovered(tok) if tok == "refreshed"));
        assert_eq!(combined.refresh_calls.load(Ordering::SeqCst), 1);
        assert_eq!(combined.recover_calls.load(Ordering::SeqCst), 0);
        assert_eq!(session.token().expose(), "refreshed");
    }

    #[tokio::test]
    async fn cancelling_in_flight_recovery_owner_hands_off_to_waiting_caller() {
        let recoveries = Arc::new(AtomicUsize::new(0));
        let (first_started_tx, first_started_rx) = oneshot::channel();
        let (first_hold_tx, first_hold_rx) = oneshot::channel::<()>();
        let gate = Arc::new(std::sync::Mutex::new(Some((
            first_started_tx,
            first_hold_rx,
        ))));
        let provider_recoveries = recoveries.clone();
        let provider_gate = gate.clone();
        let session = ApiSession::new(
            auth("old"),
            provider(move |_| {
                let recoveries = provider_recoveries.clone();
                let gate = provider_gate.clone();
                async move {
                    let call = recoveries.fetch_add(1, Ordering::SeqCst);
                    if call == 0 {
                        let (started, hold) = gate
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .take()
                            .expect("first call gate");
                        started.send(()).expect("signal first owner");
                        let _ = hold.await;
                        return Ok(Some(Credential::from("never-committed")));
                    }
                    Ok(Some(Credential::from("second-owner-token")))
                }
            }),
        );

        let first_session = session.clone();
        let first_owner = tokio::spawn(async move {
            first_session
                .recover_with_guard(&Credential::from("old"), || true, || {})
                .await
        });

        first_started_rx.await.expect("first owner in provider");

        let waiter_session = session.clone();
        let waiter = tokio::spawn(async move {
            waiter_session
                .run(|auth| async move {
                    if auth.token.expose() == "old" {
                        Attempt::Rejected("forbidden")
                    } else {
                        Attempt::Done(auth.token.expose().to_string())
                    }
                })
                .await
        });

        tokio::task::yield_now().await;
        first_owner.abort();
        let _ = first_owner.await;
        drop(first_hold_tx);

        let outcome = waiter.await.expect("waiter finished");
        assert!(matches!(outcome, SessionOutcome::Recovered(tok) if tok == "second-owner-token"));
        assert_eq!(recoveries.load(Ordering::SeqCst), 2);
        assert_eq!(session.token().expose(), "second-owner-token");
    }

    #[tokio::test]
    async fn cancelling_in_flight_refresh_or_waiter_leaves_session_usable() {
        let calls = Arc::new(AtomicUsize::new(0));
        let (started_tx, started_rx) = oneshot::channel();
        let (hold_tx, hold_rx) = oneshot::channel::<()>();
        let gate = Arc::new(std::sync::Mutex::new(Some((started_tx, hold_rx))));
        let provider_calls = calls.clone();
        let provider_gate = gate.clone();
        let session = ApiSession::new(
            auth("old"),
            Arc::new(FnRefreshProvider(move |_| {
                let calls = provider_calls.clone();
                let gate = provider_gate.clone();
                async move {
                    let call = calls.fetch_add(1, Ordering::SeqCst);
                    if call == 0 {
                        let (started, hold) = gate
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .take()
                            .expect("first refresh gate");
                        started.send(()).expect("signal first refresh");
                        let _ = hold.await;
                        return Ok(Some(Credential::from("aborted")));
                    }
                    Ok(Some(Credential::from("fresh-after-cancel")))
                }
            })),
        );

        let owner_session = session.clone();
        let owner = tokio::spawn(async move { owner_session.refresh_expired().await });
        started_rx.await.expect("owner started refresh");

        let dropped_waiter_session = session.clone();
        let dropped_waiter =
            tokio::spawn(async move { dropped_waiter_session.refresh_expired().await });
        tokio::task::yield_now().await;
        dropped_waiter.abort();
        let _ = dropped_waiter.await;

        owner.abort();
        let _ = owner.await;
        drop(hold_tx);

        let refreshed = session
            .refresh_expired()
            .await
            .expect("refresh ok")
            .expect("replacement");
        assert_eq!(refreshed.expose(), "fresh-after-cancel");
        assert_eq!(session.token().expose(), "fresh-after-cancel");
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn guard_and_failure_callbacks_may_read_session_token_without_deadlocking() {
        let recorded_failure = Arc::new(std::sync::Mutex::new(None::<Credential>));
        let session = ApiSession::new(auth("old"), provider(|_| async { Ok(None) }));

        let allow_session = session.clone();
        let allow_failed = recorded_failure.clone();
        let failure_session = session.clone();
        let failure_failed = recorded_failure.clone();

        let first = session
            .recover_with_guard(
                &Credential::from("old"),
                move || {
                    let token = allow_session.token();
                    allow_failed.lock().unwrap().as_ref() != Some(&token)
                },
                move || {
                    let token = failure_session.token();
                    *failure_failed.lock().unwrap() = Some(token);
                },
            )
            .await
            .expect("no error");
        assert!(first.is_none());
        assert_eq!(
            recorded_failure
                .lock()
                .unwrap()
                .as_ref()
                .map(Credential::expose),
            Some("old")
        );

        let allow_session = session.clone();
        let allow_failed = recorded_failure.clone();
        let second = session
            .recover_with_guard(
                &Credential::from("old"),
                move || {
                    let token = allow_session.token();
                    allow_failed.lock().unwrap().as_ref() != Some(&token)
                },
                || panic!("failure hook must not run when guard refuses recovery"),
            )
            .await
            .expect("no error");
        assert!(second.is_none());
    }
}
