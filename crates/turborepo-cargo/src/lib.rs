//! The Cargo toolchain: Rust crates as Turborepo packages.
//!
//! Turborepo does not replace Cargo — Cargo is itself a build system with
//! its own dependency graph, scheduler, and incremental cache. Turborepo's
//! job is orchestration: decide *which* crates are in scope and *whether*
//! anything changed, then hand the work to Cargo and get out of the way.
//!
//! Full discovery shells out to `cargo metadata`, because Cargo is the only
//! correct implementation of its own workspace-membership semantics (member
//! globs, automatic path-dependency members, excludes, target-specific
//! dependency tables, renames). Lazy core discovery needs only scope
//! identity — which crates, which manifests, the workspace aggregate, and
//! the workspace root — so
//! [`RepositoryContributor::discover_package_scopes`](turborepo_repository::toolchain::RepositoryContributor::discover_package_scopes)
//! parses the same manifests in-process, without invoking Cargo, rustc, or
//! `which`. A separate static-dependency query exposes conservative local
//! inputs for affectedness; it does not promote inventory to authoritative task
//! knowledge. Tasks, contracts, external resolution, hashing, and prune remain
//! full-discovery concerns. Crates are
//! classified into two shapes:
//!
//! * **Entrypoints** — crates with `bin`/`cdylib`/`staticlib` targets: the
//!   deliverables of the workspace.
//! * **Libraries** — everything else. They exist in the package graph (so
//!   `--filter` and `--affected` propagate through them): being buildable is
//!   not the same as being an entrypoint.
//!
//! Verification verbs execute per crate when a crate is filtered (`lib-a#test`
//! → `cargo test --package=lib-a`). A synthetic package anchored at the root
//! `Cargo.toml` and depending on every crate represents the workspace itself;
//! it runs the same verbs at workspace scope for unfiltered runs (`<name>#test`
//! → `cargo test --workspace`; see [`workspace_subcommand`]). Its name is
//! declared by the user in the root manifest — using Turborepo with Rust
//! requires naming the workspace:
//!
//! ```toml
//! [workspace.metadata]
//! name = "acme"
//! ```
//!
//! Support is experimental and gated behind
//! `futureFlags.experimentalCargoWorkspaces`.

#![allow(clippy::disallowed_macros)]
// Cargo resolution and contributor APIs return shared structured errors.
#![allow(clippy::result_large_err)]

use std::io;

use turborepo_repository::{
    external_resolution::ExternalResolutionDomainId, prune_knowledge::PruneDomainId,
};

mod build_state;
mod contributor;
mod layout;
mod metadata;
mod prune;
mod resolution;
mod static_manifest;
mod tasks;
#[cfg(test)]
mod test;
mod test_inputs;

pub use contributor::CargoContributor;
pub use metadata::{
    CargoCrate, Deliverable, DeliverableKind, DiscoveredWorkspace, TARGET_DIR, discover_crates,
    is_valid_crate_name,
};
pub use prune::prune_root_manifest;
pub use resolution::{CargoResolutionDiff, validate_lockfile};
pub use static_manifest::manifest_package_name;
#[allow(unused_imports)]
pub(crate) use tasks::TASK_IO_ENV_VARS;
pub use tasks::{
    CargoPackageDetails, CargoPackageKind, CargoTaskContract, HASHED_ENV_VARS, display_command,
    entrypoint_subcommand, hash_input_globs, library_subcommand, native_tasks_for_package,
    pass_through_uses_separator, task_subcommand, workspace_subcommand,
};

/// The conventional file name for a Cargo manifest.
pub const CARGO_TOML: &str = "Cargo.toml";

/// The conventional file name for a Cargo lockfile.
pub const CARGO_LOCK: &str = "Cargo.lock";

/// External resolution domain for Cargo lockfile and compiler-identity data.
pub static RESOLUTION_DOMAIN: ExternalResolutionDomainId =
    ExternalResolutionDomainId::from_static("cargo");

/// Native prune domain for Cargo workspaces.
pub static PRUNE_DOMAIN: PruneDomainId = PruneDomainId::from_static("cargo");

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("failed to run `cargo metadata`: {0}")]
    MetadataSpawn(#[source] io::Error),
    #[error("`cargo metadata` failed: {stderr}")]
    Metadata { stderr: String },
    #[error("failed to parse `cargo metadata` output: {0}")]
    Parse(#[from] serde_json::Error),
    #[error("failed to read Cargo.lock: {0}")]
    LockfileRead(#[source] io::Error),
    #[error(transparent)]
    Lockfile(#[from] turborepo_lockfiles::CargoLockError),
    #[error("failed to parse Cargo.toml: {0}")]
    ManifestParse(#[from] Box<toml_edit::TomlError>),
    #[error("failed to discover Cargo workspace members: {0}")]
    WorkspaceDiscovery(#[from] turborepo_repository::workspaces::Error),
    #[error("root Cargo.toml has no [workspace] table")]
    NotAWorkspace,
    #[error(
        "The Cargo workspace has no name.\n\nTurborepo needs a name for the workspace's tasks \
         (`<name>#test`), filters (`--filter=<name>`), and configuration. Add one to the root \
         Cargo.toml:\n\n    [workspace.metadata]\n    name = \"my-workspace\""
    )]
    MissingWorkspaceName,
    #[error("invalid [workspace.metadata.turborepo.test]: {0}")]
    TestFilters(String),
    #[error(
        "invalid Cargo workspace name {name:?}: {reason}. Set a valid name in the root Cargo.toml \
         under `[workspace.metadata] name`."
    )]
    InvalidWorkspaceName { name: String, reason: String },
    #[error(
        "the Cargo workspace name {name:?} collides with the crate of the same name at {dir}. \
         Pick a different `[workspace.metadata] name`."
    )]
    WorkspaceNameCollision { name: String, dir: String },
    #[error(
        "Cargo.lock is required for Cargo workspace caching. Run `cargo generate-lockfile` and \
         commit the result."
    )]
    MissingLockfile,
    #[error(
        "Cargo.lock is out of date or could not be validated. Run `cargo metadata` to refresh it, \
         then commit the result.\n\nCargo reported:\n{stderr}"
    )]
    InvalidLockfile { stderr: String },
    #[error("failed to validate Cargo.lock with `cargo metadata --locked`: {0}")]
    LockfileValidationSpawn(#[source] io::Error),
    #[error(
        "Cargo local package {name:?} at {manifest_path} is outside the repository and cannot be \
         cached, watched, or pruned safely. Move it into the repository and make it a workspace \
         member."
    )]
    OutsideRepositoryLocalPackage { name: String, manifest_path: String },
    #[error(
        "Cargo local package {name:?} at {manifest_path} is not a workspace member and cannot be \
         hashed or pruned safely. Add it to `[workspace].members` and remove it from \
         `[workspace].exclude`."
    )]
    NonMemberLocalPackage { name: String, manifest_path: String },
    #[error("failed to resolve Cargo local package path {path}: {source}")]
    LocalPackagePath {
        path: String,
        #[source]
        source: turbopath::PathError,
    },
    #[error("failed to read workspace file: {0}")]
    WorkspaceFileRead(#[source] io::Error),
    #[error("Cargo dependency resolution is unavailable: {0}")]
    ResolutionUnavailable(String),
    #[error("failed to run `rustc -vV`: {0}")]
    RustcSpawn(#[source] io::Error),
    #[error("`rustc -vV` failed: {stderr}")]
    Rustc { stderr: String },
    #[error("`rustc -vV` output is not UTF-8: {0}")]
    RustcOutputUtf8(#[from] std::str::Utf8Error),
    #[error("invalid `rustc -vV` output: {reason}")]
    InvalidRustcOutput { reason: &'static str },
    #[error(transparent)]
    ResolutionPath(#[from] turbopath::PathError),
}

impl Error {
    fn supports_lockfile_fallback(&self) -> bool {
        matches!(
            self,
            Self::MissingLockfile
                | Self::LockfileRead(_)
                | Self::Lockfile(_)
                | Self::InvalidLockfile { .. }
                | Self::LockfileValidationSpawn(_)
        )
    }
}
