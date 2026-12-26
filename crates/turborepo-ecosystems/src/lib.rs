//! Ecosystem registration and composition above the individual ecosystem
//! implementations.
//!
//! Built-in ecosystems are declared once in [`ecosystem_descriptors`] and
//! instantiated into a [`Registry`] through [`registry`],
//! [`registry_from_flags`], or [`registry_from_root_manifests`]. Root
//! inference and repository loading live here because they select those
//! registrations; the repository crate owns the package graph and the
//! bootstrap contracts the adapters implement.

pub mod inference;
mod packages;
mod registry;
pub mod repository_loader;

pub use packages::{is_package_manifest, package_for_manifest};
pub use registry::{
    ecosystem_descriptors, registry, registry_from_flags, registry_from_root_manifests,
};
pub use turborepo_repository::{
    bootstrap::{
        BootstrapError, BootstrapWorkspace, ContributorOptions, ContributorPlan,
        EcosystemDeclaration, EcosystemDescriptor, Registry, RepositoryBootstrap, RootObservation,
        RootObservationError, ToolchainBootstrap,
    },
    toolchain::{PackageBoundary, PackageManifest},
};
