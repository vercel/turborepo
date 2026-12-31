mod data;
mod dep_path;
mod ser;

pub use data::PnpmLockfile;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("Error parsing dependency path: {0}")]
    DependencyPath(#[from] dep_path::Error),
    #[error("Unable to find '{0}' other than reference in `dependenciesMeta`")]
    MissingInjectedPackage(String),
    #[error("Unsupported lockfile version: {0}")]
    UnsupportedVersion(String),
    #[error("Unable to parse pnpm lockfile: {0}")]
    LegacySyntax(String),
    #[error(
        "Root `{section}.{name}` entry does not match the dependency format of lockfileVersion \
         {version}"
    )]
    RootDependencyShape {
        section: &'static str,
        name: String,
        version: String,
    },
    #[error(
        "The pnpm lockfile expands shared package metadata into {spent} bytes of snapshot \
         entries, past the {limit} a document its size can hold"
    )]
    SnapshotMetadataExpansion { spent: usize, limit: usize },
    #[error(transparent)]
    NextFormat(#[from] NextFormatError),
}

#[derive(Debug, thiserror::Error)]
pub enum NextFormatError {
    #[error("Unable to parse pnpm v13 lockfile: {0}")]
    Syntax(String),
    #[error(
        "The lockfile does not say which version {name} resolves to in {importer}: nothing \
         follows from the specifier {specifier}"
    )]
    UnderivableVersion {
        importer: String,
        name: String,
        specifier: String,
    },
    #[error(
        "The lockfile does not say which version {name} resolves to in the catalog {catalog}: \
         nothing follows from the specifier {specifier}"
    )]
    UnderivableCatalogVersion {
        catalog: String,
        name: String,
        specifier: String,
    },
    #[error("The lockfile records no resolution for {key}")]
    MissingResolution { key: String },
    #[error("Two snapshots of the pnpm v13 lockfile restore to the same key {key}")]
    DuplicateKey { key: String },
    #[error(
        "The pnpm v13 lockfile expands the peers nothing binds below its snapshots to {spent} \
         entries, past the {limit} a document its size can hold"
    )]
    UnboundPeerExpansion { spent: usize, limit: usize },
    #[error(
        "The pnpm v13 lockfile expands the shared dependencies of {package} into {spent} snapshot \
         entries, past the {limit} a document its size can hold"
    )]
    SnapshotInheritanceExpansion {
        package: String,
        spent: usize,
        limit: usize,
    },
    #[error("Pruning retained {key}, which no snapshot of the pnpm v13 lockfile restores to")]
    UnknownRetainedKey { key: String },
    #[error("Unable to write the pruned pnpm v13 lockfile: {detail}")]
    NotRepresentable { detail: String },
    #[error(
        "Unable to prune a pnpm v13 lockfile merged from per-project lockfiles \
         (shared-workspace-lockfile=false)"
    )]
    Merged,
}

#[derive(Debug, PartialEq, Eq, Clone)]
struct LockfileVersion {
    version: String,
    format: VersionFormat,
}

#[derive(Debug, PartialEq, Eq, Clone)]
enum VersionFormat {
    String,
    Float,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum SupportedLockfileVersion {
    V5,
    #[default]
    V6,
    // As of pnpm@9.0.0-rc.0 the lockfile version will now match the pnpm version
    // Lockfile version 7.0 and 9.0 are both the same version
    // See https://github.com/pnpm/pnpm/pull/7861
    V7AndV9,
}
