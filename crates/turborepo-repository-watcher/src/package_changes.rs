use std::{collections::HashSet, sync::Arc};

use tokio::sync::broadcast;
use turbopath::AnchoredSystemPathBuf;
use turborepo_repository::package_graph::{PackageName, RepositoryDiscoverySnapshot};

#[derive(Debug, Clone, thiserror::Error)]
pub enum RepositoryDiscoveryError {
    #[error("repository discovery unavailable")]
    Unavailable,
    #[error("repository discovery failed: {0}")]
    InvalidState(String),
}

/// Trait for watching package changes and publishing the repository discovery
/// generation used to classify them.
pub trait PackageChangesWatcher: Send + Sync {
    /// Get a receiver for package change events.
    fn package_changes(
        &self,
    ) -> impl std::future::Future<Output = broadcast::Receiver<PackageChangeEvent>> + Send;

    /// Return the latest completed repository discovery generation without
    /// waiting for initialization.
    fn repository_discovery(
        &self,
    ) -> impl std::future::Future<
        Output = Option<Result<Arc<RepositoryDiscoverySnapshot>, RepositoryDiscoveryError>>,
    > + Send;

    /// Wait for the first repository discovery generation.
    fn repository_discovery_blocking(
        &self,
    ) -> impl std::future::Future<
        Output = Result<Arc<RepositoryDiscoverySnapshot>, RepositoryDiscoveryError>,
    > + Send;
}

/// Events that indicate package changes in the repository.
#[derive(Clone, Debug)]
pub enum PackageChangeEvent {
    /// A specific package has changed.
    ///
    /// `changed_files` contains the repo-relative paths that triggered this
    /// event. Shared via `Arc` so broadcast clones are cheap. When file-level
    /// information is unavailable (e.g. daemon gRPC), this will be an empty
    /// set.
    Package {
        name: PackageName,
        changed_files: Arc<HashSet<AnchoredSystemPathBuf>>,
    },
    /// All packages need to be rediscovered
    Rediscover,
}
