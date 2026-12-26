//! The uv toolchain: Python packages as Turborepo packages.
//!
//! Turborepo does not replace uv — uv owns resolution, environments, and
//! installation. Turborepo's job is orchestration: decide *which* packages
//! are in scope and *whether* anything changed, then hand the work to uv
//! and get out of the way. uv is the only supported Python package manager.
//!
//! Discovery parses the root `pyproject.toml`'s `[tool.uv.workspace]` table
//! in-process: member globs are expanded against the filesystem and each
//! member's `pyproject.toml` is parsed for its identity, task configuration,
//! and internal relationships. Exact external resolution comes from
//! `uv workspace metadata --frozen --offline`, avoiding direct interpretation
//! of uv's unstable lockfile schema. Discovery also probes uv and its selected
//! Python interpreter so command tasks can be cached safely.
//!
//! Buildable packages register `build` (`uv build --package=<name>`), and all
//! packages register `format` and `check`. A synthetic package
//! anchored at the root `pyproject.toml` and depending on every member
//! represents the workspace itself; it registers workspace-wide versions of the
//! same quality tasks. A root pytest declaration registers one workspace-wide
//! `test` task, while a member pytest declaration registers `test` only for
//! that member. Every other task comes from normal task definitions (via the
//! `command` map's `python` key). The
//! workspace package's name is declared by the user in the root manifest —
//! using Turborepo with Python requires naming the workspace:
//!
//! ```toml
//! [tool.turbo]
//! name = "acme"
//! ```
//!
//! External dependencies hash from uv's workspace metadata per member (see
//! [`external_closures`]), scoped to each member's transitive closure, so a
//! dependency bump only invalidates the packages that depend on it. Resolved
//! uv and Python identities participate in every Python package hash.
//!
//! Support is experimental and gated behind
//! `futureFlags.experimentalPythonWorkspaces`.
#![allow(clippy::disallowed_macros)]
// uv resolution and contributor APIs return shared structured errors.
#![allow(clippy::result_large_err)]
#![allow(clippy::disallowed_methods)]

mod prelude {
    pub(super) use std::{
        collections::{BTreeMap, HashMap, HashSet},
        io,
        process::Command,
        sync::Arc,
    };

    pub(super) use serde::Deserialize;
    pub(super) use turbopath::{
        AbsoluteSystemPath, AbsoluteSystemPathBuf, AnchoredSystemPathBuf, MAX_CONFIG_FILE_BYTES,
    };
    pub(super) use turborepo_repository::{
        change_knowledge::ChangeObservation,
        external_resolution::{
            ExternalPackageIdentity, ExternalResolutionData, ExternalResolutionDomain,
            ExternalResolutionDomainId, PackageResolution, PackageResolutionChange,
            ResolutionCompleteness,
        },
        package_graph::ChangedPackagesError,
        prune_knowledge::{
            PruneDomain, PruneDomainId, PruneFile, PruneFileTarget, PruneOptions, PrunePlan,
        },
        relationships::{DependencyKind, Relationship},
        resolution_diff::{ResolutionDiff, ResolutionDiffContext},
        task_contracts::{
            DependencySourceInputs, PrunePackageMode, ScopeTaskContract, TaskContract,
            TaskEntrypointDomain, TaskEnvironmentDomain, TaskEnvironmentRequirement,
        },
        toolchain::{
            self, DiscoverPackageScopesFuture, DiscoverPackagesFuture, DiscoveredPackage,
            DiscoveredPackageScope, DiscoveredPackageScopes, DiscoveredPackages, ProbeEnv,
            RepositoryContributor, ToolchainId, WorkspaceRoot,
        },
    };
}

use prelude::*;

mod contributor;
mod discovery;
mod manifest;
mod prune;
mod resolution;
mod tasks;
#[cfg(test)]
mod test;

pub use contributor::UvContributor;
pub use discovery::{DiscoveredWorkspace, UvPackage};
pub use manifest::{is_workspace_root, manifest_project_name};
pub use prune::prune_root_manifest;
pub use resolution::{UvResolutionDiff, discover_workspace};
pub use tasks::{
    HASHED_ENV_VARS, UvPackageKind, UvTaskContract, hash_input_globs, native_tasks_for_package,
};

/// The conventional file name for a Python project manifest.
pub const PYPROJECT_TOML: &str = "pyproject.toml";

/// The conventional file name for a uv lockfile.
pub const UV_LOCK: &str = "uv.lock";

/// External resolution domain for uv lockfile data.
pub static RESOLUTION_DOMAIN: ExternalResolutionDomainId =
    ExternalResolutionDomainId::from_static("python");

/// Native prune domain for Python (uv) workspaces.
pub static PRUNE_DOMAIN: PruneDomainId = PruneDomainId::from_static("python");

/// Variables needed for task-I/O derivation or strict-mode execution whose raw
/// values are represented semantically elsewhere rather than in the task hash.
pub(crate) const PROJECTED_ONLY_ENV_VARS: &[&str] = &[
    // Config roots locate uv configuration. Frozen verification tasks classify
    // its fields, while builds conservatively disable implicit caching.
    "APPDATA",
    "HOME",
    "XDG_CONFIG_HOME",
    // Interpreter policy and selectors are represented by the exact resolved
    // Python executable, version, and host compatibility identity.
    "UV_MANAGED_PYTHON",
    "UV_NO_MANAGED_PYTHON",
    "UV_PYTHON",
    "UV_PYTHON_DOWNLOADS",
    "UV_PYTHON_PREFERENCE",
    // Frozen resolution is represented by the lockfile closure. Keep download
    // policy available to uv without hashing URLs that may embed credentials.
    "UV_DEFAULT_INDEX",
    "UV_EXCLUDE_NEWER",
    "UV_INDEX",
    "UV_INDEX_STRATEGY",
    "UV_INDEX_URL",
    "UV_EXTRA_INDEX_URL",
    "UV_FIND_LINKS",
    "UV_INSECURE_HOST",
    "UV_RESOLUTION",
    "UV_PRERELEASE",
    "UV_SYSTEM_CERTS",
    "PIP_INDEX_URL",
    "PIP_EXTRA_INDEX_URL",
];

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("failed to read {path}: {source}")]
    ManifestRead {
        path: String,
        #[source]
        source: io::Error,
    },
    #[error("failed to parse {path}: {source}")]
    ManifestParse {
        path: String,
        #[source]
        source: Box<toml::de::Error>,
    },
    #[error("failed to parse root pyproject.toml: {0}")]
    ManifestEdit(#[from] Box<toml_edit::TomlError>),
    #[error(transparent)]
    WorkspaceGlob(#[from] turborepo_repository::workspaces::Error),
    #[error("invalid [tool.uv.workspace] exclude pattern {pattern:?}: {source}")]
    InvalidExclude {
        pattern: String,
        #[source]
        source: glob::PatternError,
    },
    #[error("uv workspace member at {0} has no [project].name")]
    MissingMemberName(String),
    #[error("root pyproject.toml has no [tool.uv.workspace] table")]
    NotAWorkspace,
    #[error(
        "The uv workspace has no name.\n\nTurborepo needs a name for the workspace's tasks \
         (`<name>#check`), filters (`--filter=<name>`), and configuration. Add one to the root \
         pyproject.toml:\n\n    [tool.turbo]\n    name = \"my-workspace\""
    )]
    MissingWorkspaceName,
    #[error(
        "invalid uv workspace name {name:?}: {reason}. Set a valid name in the root \
         pyproject.toml under `[tool.turbo] name`."
    )]
    InvalidWorkspaceName { name: String, reason: String },
    #[error(
        "the uv workspace name {name:?} collides with the package of the same name at {dir}. Pick \
         a different `[tool.turbo] name`."
    )]
    WorkspaceNameCollision { name: String, dir: String },
    #[error(
        "uv workspace members {first} and {second} share the normalized package name {name:?}. \
         Rename one of them."
    )]
    DuplicateMemberName {
        name: String,
        first: String,
        second: String,
    },
    #[error("uv.lock is required for Python workspaces. Run `uv lock` and commit the result.")]
    MissingLockfile,
    #[error("failed to read uv.lock: {0}")]
    LockfileRead(#[source] io::Error),
    #[error("failed to run `uv workspace metadata --frozen`: {0}")]
    MetadataSpawn(#[source] io::Error),
    #[error("`uv workspace metadata --frozen` failed: {0}")]
    MetadataCommand(String),
    #[error("failed to parse `uv workspace metadata` output: {0}")]
    MetadataParse(#[source] serde_json::Error),
    #[error("uv workspace metadata references unknown resolution node {0:?}")]
    UnknownMetadataNode(String),
    #[error(
        "uv workspace metadata contains reachable local dependency {0:?}, but only uv workspace \
         members are supported. Add it to [tool.uv.workspace] or replace it with a non-local \
         source."
    )]
    UnsupportedLocalMetadataNode(String),
    #[error(
        "{manifest} declares local path source {path:?} for {dependency:?}, but only uv workspace \
         members are supported. Add it to [tool.uv.workspace] or replace it with a non-local \
         source."
    )]
    UnsupportedLocalPathSource {
        manifest: String,
        dependency: String,
        path: String,
    },
    #[error(transparent)]
    Lockfile(#[from] turborepo_lockfiles::UvLockError),
    #[error("uv workspace member manifest has no parent directory: {0}")]
    InvalidMemberManifestPath(String),
    #[error("uv workspace metadata returned member path outside the repository: {0}")]
    MetadataMemberOutsideRepository(String),
    #[error("uv dependency resolution is unavailable: {0}")]
    ResolutionUnavailable(String),
    #[error(transparent)]
    ResolutionPath(#[from] turbopath::PathError),
}

/// Normalize a Python package name per PEP 503: lowercase, with runs of
/// `-`, `_`, and `.` collapsed to a single `-`. uv.lock entries and
/// distribution file names use the normalized form; manifests may use any
/// spelling, so every name comparison must normalize first.
pub fn normalize_name(name: &str) -> String {
    let mut normalized = String::with_capacity(name.len());
    let mut last_was_separator = false;
    for char in name.chars() {
        if matches!(char, '-' | '_' | '.') {
            last_was_separator = true;
        } else {
            if last_was_separator && !normalized.is_empty() {
                normalized.push('-');
            }
            last_was_separator = false;
            normalized.push(char.to_ascii_lowercase());
        }
    }
    normalized
}

/// The distribution-name form of a normalized package name: `-` becomes
/// `_`, matching the file names `uv build` writes to the dist directory
/// (PEP 625 / the wheel file name convention).
pub(crate) fn dist_name(normalized_name: &str) -> String {
    normalized_name.replace('-', "_")
}

/// Extract the package name from a PEP 508 dependency string: the leading
/// identifier before any extras (`[...]`), version specifier, URL (`@`),
/// or environment marker (`;`). Returns `None` for strings that do not
/// start with a valid name.
pub(crate) fn pep508_name(dependency: &str) -> Option<&str> {
    let dependency = dependency.trim_start();
    let end = dependency
        .find(|char: char| !(char.is_ascii_alphanumeric() || matches!(char, '-' | '_' | '.')))
        .unwrap_or(dependency.len());
    (end > 0).then(|| &dependency[..end])
}

/// Whether `name` is a valid uv workspace name for our purposes. The name
/// becomes a package name — it appears in task keys (`<name>#check`) and
/// `--filter` expressions — so it follows the same shape rules as package
/// names.
pub fn is_valid_workspace_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}
