//! Trait abstraction for TurboJson loading.
//!
//! This trait allows the engine to be decoupled from the concrete
//! TurboJsonLoader implementation in turborepo-run.

use turborepo_repository::package_graph::PackageName;
use turborepo_turbo_json::TurboJson;

use crate::BuilderError;

/// Trait for loading TurboJson configurations.
///
/// This abstraction allows EngineBuilder to work with different
/// loader implementations (real filesystem, in-memory for tests, etc.)
pub trait TurboJsonLoader {
    /// Load the TurboJson for a given package.
    ///
    /// Returns the TurboJson configuration or an error if loading fails.
    /// The error should indicate if no turbo.json exists (via
    /// is_no_turbo_json).
    fn load(&self, package: &PackageName) -> Result<&TurboJson, BuilderError>;
}

/// Adapts the engine loader to the chain resolver's missing-config boundary.
pub(crate) struct ChainLoaderAdapter<'a, L: TurboJsonLoader>(pub(crate) &'a L);

impl<'a, L: TurboJsonLoader> turborepo_turbo_json::ChainLoader<'a> for ChainLoaderAdapter<'a, L> {
    type Error = BuilderError;

    fn load(&self, package: &PackageName) -> Result<Option<&'a TurboJson>, BuilderError> {
        let loader: &'a L = self.0;
        match loader.load(package) {
            Ok(turbo_json) => Ok(Some(turbo_json)),
            Err(err) if err.is_no_turbo_json() => Ok(None),
            Err(err) => Err(err),
        }
    }
}
