//! Package discovery fixtures shared by tests in this crate and its dependents.

use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use turbopath::AbsoluteSystemPathBuf;

use crate::{
    discovery::{DiscoveryFuture, DiscoveryResponse, Error, PackageDiscovery, WorkspaceData},
    package_manager::JsPackageManager,
};

/// A [`PackageDiscovery`] that returns one fixed response without reading the
/// filesystem.
#[derive(Clone, Debug)]
pub struct StaticPackageDiscovery {
    response: DiscoveryResponse,
    calls: Arc<AtomicUsize>,
}

impl StaticPackageDiscovery {
    pub fn new(package_manager: JsPackageManager, workspaces: Vec<WorkspaceData>) -> Self {
        Self {
            response: DiscoveryResponse {
                package_manager,
                workspaces,
            },
            calls: Arc::new(AtomicUsize::new(0)),
        }
    }

    pub fn empty(package_manager: JsPackageManager) -> Self {
        Self::new(package_manager, Vec::new())
    }

    pub fn from_workspace_paths<I>(
        package_manager: JsPackageManager,
        paths: I,
    ) -> Result<Self, Error>
    where
        I: IntoIterator<Item = AbsoluteSystemPathBuf>,
    {
        let workspaces = paths
            .into_iter()
            .map(|path| WorkspaceData::new(path, None))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self::new(package_manager, workspaces))
    }

    /// How many discovery calls this strategy answered, including clones that
    /// share the counter.
    pub fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl From<DiscoveryResponse> for StaticPackageDiscovery {
    fn from(response: DiscoveryResponse) -> Self {
        Self {
            response,
            calls: Arc::new(AtomicUsize::new(0)),
        }
    }
}

impl PackageDiscovery for StaticPackageDiscovery {
    fn discover_packages(&self) -> DiscoveryFuture<'_> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let response = self.response.clone();
        Box::pin(async move { Ok(response) })
    }

    fn discover_packages_blocking(&self) -> DiscoveryFuture<'_> {
        self.discover_packages()
    }
}
