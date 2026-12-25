use turborepo_repository::package_graph::PackageName;
use turborepo_task_graph::BuilderError;
use turborepo_turbo_json::{TurboJson, TurboJsonLoader};

/// Adapts the shared turbo.json loader to the engine's error boundary.
///
/// The newtype is local to turborepo-run because both the loader type and the
/// engine trait are defined in other crates.
pub struct EngineTurboJsonLoader<'a>(&'a TurboJsonLoader);

impl<'a> EngineTurboJsonLoader<'a> {
    pub fn new(loader: &'a TurboJsonLoader) -> Self {
        Self(loader)
    }

    #[expect(
        clippy::result_large_err,
        reason = "engine loader returns turborepo-task-graph's builder error"
    )]
    pub fn load(&self, package: &PackageName) -> Result<&'a TurboJson, BuilderError> {
        self.0
            .load(package)
            .map_err(|error| BuilderError::from(turborepo_config::Error::from(error)))
    }
}

impl turborepo_task_graph::TurboJsonLoader for EngineTurboJsonLoader<'_> {
    fn load(&self, package: &PackageName) -> Result<&TurboJson, BuilderError> {
        EngineTurboJsonLoader::load(self, package)
    }
}
