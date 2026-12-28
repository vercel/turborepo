use thiserror::Error;

#[derive(Debug, Error)]
pub enum Error {
    #[error("Workspace '{0}' not found in lockfile.")]
    MissingWorkspace(String),
    #[error("No lockfile entry found for '{0}'")]
    MissingPackage(String),
    #[error("Missing version from non-workspace package: '{0}'")]
    MissingVersion(String),
    #[error("Unable to convert from json: {0}")]
    JsonError(#[from] serde_json::Error),
    #[error("Unable to convert from json: {0}")]
    BiomeJsonError(String),
    #[error("Unable to convert to yaml: {0}")]
    Yaml(#[from] serde_yaml_ng::Error),
    #[error("Turborepo doesn't support npm lockfiles without a 'packages' field")]
    UnsupportedNpmVersion,
    #[error("npm lockfile install path exceeds depth limit")]
    NpmInstallDepth,
    #[error("npm lockfile dependency resolution exceeded work budget")]
    NpmResolveBudget,
    #[error("Unsupported bun lockfile version: {0}")]
    UnsupportedBunVersion(i32),
    #[error(transparent)]
    Pnpm(#[from] crate::pnpm::Error),
    #[error(transparent)]
    Yarn1(#[from] crate::yarn1::Error),
    #[error(transparent)]
    Bun(#[from] crate::bun::Error),
    #[error(transparent)]
    Berry(#[from] crate::berry::Error),
    #[error(transparent)]
    CargoLock(#[from] crate::cargo::Error),
    #[error(transparent)]
    Vlt(#[from] crate::vlt::Error),
    #[error("Lockfile contains invalid path: {0}")]
    Path(#[from] turbopath::PathError),
    #[error("Unsupported lockfile for per-package diff: {0}")]
    UnsupportedLockfile(String),
}
