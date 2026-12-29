use std::{future::Future, pin::Pin};

use turborepo_secret::Credential;

/// The error returned when a credential provider cannot produce a replacement.
pub type CredentialRecoveryError = Box<dyn std::error::Error + Send + Sync>;

/// Boxed future returned by [`CredentialProvider`].
pub type CredentialRecoveryFuture<'a> =
    Pin<Box<dyn Future<Output = Result<Option<Credential>, CredentialRecoveryError>> + Send + 'a>>;

/// Supplies replacement credentials when a remote endpoint rejects the current
/// credential (for example with HTTP 403).
pub trait CredentialProvider: Send + Sync {
    /// Attempts to recover a replacement credential after `rejected` was
    /// rejected by the server.
    ///
    /// Returns `Ok(Some(replacement))` when a candidate replacement credential
    /// was obtained, `Ok(None)` when no replacement is available, or `Err` when
    /// recovery failed.
    fn recover_after_forbidden<'a>(
        &'a self,
        rejected: &'a Credential,
    ) -> CredentialRecoveryFuture<'a>;

    /// Attempts to refresh a credential that may have expired before the first
    /// request of a run. Providers that do not refresh return `Ok(None)`.
    fn refresh_expired<'a>(&'a self, _current: &'a Credential) -> CredentialRecoveryFuture<'a> {
        Box::pin(std::future::ready(Ok(None)))
    }
}

/// A provider for static credentials that cannot be refreshed or recovered.
#[derive(Debug, Default, Clone, Copy)]
pub struct StaticCredentialProvider;

impl CredentialProvider for StaticCredentialProvider {
    fn recover_after_forbidden<'a>(
        &'a self,
        _rejected: &'a Credential,
    ) -> CredentialRecoveryFuture<'a> {
        Box::pin(std::future::ready(Ok(None)))
    }
}

#[cfg(test)]
mod tests {
    use turborepo_secret::Credential;

    use super::{CredentialProvider, StaticCredentialProvider};

    #[tokio::test]
    async fn static_provider_returns_no_replacement() {
        let provider = StaticCredentialProvider;
        let rejected = Credential::from("static-token");
        let recovered = provider
            .recover_after_forbidden(&rejected)
            .await
            .expect("static recovery should not error");
        assert!(recovered.is_none());
    }
}
