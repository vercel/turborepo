//! The Go toolchain: modules discovered from a `go.work` workspace.
//!
//! Turborepo does not replace the Go toolchain — Go owns module resolution,
//! compilation, and testing. Turborepo's job is orchestration: decide *which*
//! modules are in scope and how they relate, using authoritative output from
//! the `go` command.
//!
//! Discovery reads workspace membership from `go work edit -json`, module paths
//! from `go mod edit -json`, internal relationships from `go mod graph` plus
//! package imports reported by `go list`, and module versions from
//! `go list -m all`.
//!
//! Support is experimental and gated behind
//! `futureFlags.experimentalGoWorkspaces`.

#![allow(clippy::disallowed_macros)]
// Go resolution and contributor APIs return shared structured errors.
#![allow(clippy::result_large_err)]

mod prelude {
    pub(super) use std::{
        collections::{BTreeMap, HashMap, HashSet},
        io,
        path::Path,
        process::Command,
        sync::Arc,
    };

    pub(super) use serde::Deserialize;
    pub(super) use turbopath::{AbsoluteSystemPath, AbsoluteSystemPathBuf, AnchoredSystemPathBuf};
    pub(super) use turborepo_repository::{
        change_knowledge::ChangeObservation,
        external_resolution::{
            ExternalPackageIdentity, ExternalResolutionData, ExternalResolutionDomain,
            ExternalResolutionDomainId, PackageResolution, ResolutionCompleteness,
        },
        native_tasks::{
            NativeTaskContract, PassThroughPlacement, TaskEntrypoint, WorkingDirectoryPolicy,
        },
        prune_knowledge::{
            PruneDomain, PruneDomainId, PruneFile, PruneFileTarget, PruneOptions, PrunePlan,
        },
        relationships::{DependencyKind, Relationship, RelationshipTarget},
        task_contracts::{
            DependencySourceInputs, PrunePackageMode, ScopeTaskContract, TaskContract,
            TaskEntrypointDomain, TaskEnvironmentDomain, TaskEnvironmentRequirement,
        },
        toolchain::{
            self, DerivedInputSafety, DerivedOutputs, DiscoveredPackage, DiscoveredPackages,
            ProbeEnv, RepositoryContributor, ToolchainId, WorkspaceRoot,
        },
    };
}

use prelude::*;

mod contributor;
mod discovery;
mod prune;
mod resolution;
mod scope_inventory;
mod tasks;
#[cfg(test)]
mod test;

pub use contributor::GoContributor;
pub use discovery::{DiscoveredWorkspace, discover_workspace};
pub use scope_inventory::{manifest_module_path, validate_workspace_root};
pub use tasks::{
    GoTaskContract, HASHED_ENV_VARS, native_tasks_for_module, native_tasks_for_workspace,
};
pub const GO_WORK: &str = "go.work";

/// The conventional file name for a Go module manifest.
pub const GO_MOD: &str = "go.mod";

const GO_SUM: &str = "go.sum";
const GO_WORK_SUM: &str = "go.work.sum";

/// Deterministic identity for the workspace-wide Go verification scope.
pub const GO_WORKSPACE_NAME: &str = "go-workspace";

/// External resolution domain for Go module and toolchain identity data.
pub static RESOLUTION_DOMAIN: ExternalResolutionDomainId =
    ExternalResolutionDomainId::from_static("go");

/// Native prune domain for Go workspaces.
pub static PRUNE_DOMAIN: PruneDomainId = PruneDomainId::from_static("go");

/// Machine-local Go variables required by task execution but excluded from
/// verbatim task hashes. Path-bearing behavior is already represented by its
/// checkout-normalized external identity; cache locations never participate.
pub(crate) const PROJECTED_ONLY_ENV_VARS: &[&str] = &[
    "GOENV",
    "GOPATH",
    "GOROOT",
    "GOTMPDIR",
    "GOCACHE",
    "GOMODCACHE",
    "AR",
    "CC",
    "CXX",
    "GCCGO",
    "GOCACHEPROG",
    "GOFLAGS",
    "GOWORK",
    "CGO_CFLAGS",
    "CGO_CPPFLAGS",
    "CGO_CXXFLAGS",
    "CGO_FFLAGS",
    "CGO_LDFLAGS",
    "PKG_CONFIG",
];

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(
        "Go is required for experimental Go workspaces, but `go` was not found while running \
         `{command}`. Install Go 1.22 or newer and ensure `go` is on PATH."
    )]
    GoExecutableNotFound { command: &'static str },
    #[error("failed to run `{command}`: {source}")]
    CommandSpawn {
        command: &'static str,
        #[source]
        source: io::Error,
    },
    #[error("`{command}` failed: {stderr}. {remediation}")]
    CommandFailed {
        command: &'static str,
        stderr: String,
        remediation: &'static str,
    },
    #[error(
        "`{command}` returned invalid output. Verify that `go` is Go 1.22 or newer and is not \
         replaced by a wrapper that changes JSON output."
    )]
    CommandParse {
        command: &'static str,
        _source: serde_json::Error,
    },
    #[error("`go env` did not return requested variable {name}")]
    MissingEnvironmentVariable { name: &'static str },
    #[error("failed to serialize normalized Go toolchain identity: {0}")]
    IdentitySerialize(serde_json::Error),
    #[error("failed to serialize a Go workspace token: {0}")]
    WorkspaceSerialize(serde_json::Error),
    #[error("root {path} is not a Go workspace (missing go.work)")]
    NotAWorkspace { path: String },
    #[error("go.work lists no workspace modules. Add at least one module with `go work use`.")]
    EmptyWorkspace,
    #[error(
        "go.work member at {path} is outside the repository. Move the module into the repository \
         or remove it from go.work."
    )]
    MemberOutsideRepository { path: String },
    #[error(
        "go.work member at {path} has no go.mod. Create the module with `go mod init` or remove \
         it with `go work edit -dropuse`."
    )]
    MissingGoMod { path: String },
    #[error(
        "go.mod at {path} has no module path. Add one with `go mod edit -module=<module-path>`."
    )]
    MissingModulePath { path: String },
    #[error(
        "could not determine complete Go imports for {path} in a large workspace. Fix the \
         reported source errors so `go list ./...` succeeds."
    )]
    IncompleteModuleImports { path: String },
    #[error(
        "duplicate Go module identity {module_path:?} (also declared at {other_manifest}). Give \
         every go.work member a unique `module` path."
    )]
    DuplicateModuleIdentity {
        module_path: String,
        other_manifest: String,
    },
    #[error(
        "Turborepo package name {name:?} is reserved for the Go workspace aggregate. Rename the \
         Go module before enabling experimental Go workspaces."
    )]
    WorkspaceNameCollision { name: String },
    #[error(
        "go.work member at {path} resolves to module {module_path:?}, which collides with the \
         repository root module definition. Root modules cannot be go.work members; move the \
         module into a subdirectory."
    )]
    RootDefinitionCollision { path: String, module_path: String },
    #[error(
        "secondary Go workspace at {path} is unsupported. Keep a single go.work at the Turborepo \
         root and remove or relocate the secondary workspace."
    )]
    SecondaryWorkspace { path: String },
    #[error(
        "vendored Go module at {path} is unsupported because vendor contents cannot be resolved \
         safely for Turborepo caching. Remove the vendor directory and use go.sum/go.work.sum."
    )]
    VendoredModule { path: String },
    #[error(
        "local Go module {module_path:?} at {manifest_path} is outside the repository and cannot \
         be cached, watched, or pruned safely. Move it into the repository and add it to go.work."
    )]
    OutsideRepositoryLocalModule {
        module_path: String,
        manifest_path: String,
    },
    #[error(
        "local Go module {module_path:?} at {manifest_path} is not a go.work member and cannot be \
         hashed or pruned safely. Add it with `go work use` or replace it with a versioned module."
    )]
    NonMemberLocalModule {
        module_path: String,
        manifest_path: String,
    },
    #[error(
        "`go mod graph` returned an unrecognized line: {line}. Run `go mod tidy` in each member, \
         then `go work sync`, and commit the resulting sums."
    )]
    MalformedModGraphLine { line: String },
    #[error(
        "malformed Go replacement: {reason}. Repair the replace directive and run `go work sync`."
    )]
    MalformedReplacement { reason: String },
    #[error(
        "`go mod graph` references {module}, but `go list -m all` did not resolve it. Run `go mod \
         tidy` in each member, then `go work sync`, and commit go.sum/go.work.sum."
    )]
    UnknownResolutionModule { module: String },
    #[error("failed to scan for secondary Go workspaces: {0}")]
    WorkspaceScan(#[source] globwalk::WalkError),
    #[error("failed to configure the Go workspace scan: {0}")]
    WorkspaceGlob(#[source] globwalk::GlobError),
    #[error("failed to resolve Go module path {path}: {source}")]
    ModulePath {
        path: String,
        #[source]
        source: turbopath::PathError,
    },
    #[error("failed to read {path}: {source}")]
    ManifestRead {
        path: String,
        #[source]
        source: io::Error,
    },
    #[error("malformed go.work: {reason}. Repair the directive and run `go work sync`.")]
    MalformedGoWork { reason: String },
    #[error(
        "go.work at {path} contains an unknown `{directive}` directive. The go command supports \
         only `go`, `toolchain`, `use`, `replace`, and `godebug` directives in go.work. Repair \
         the repository-root go.work with `go work edit` and `go work use`."
    )]
    UnknownGoWorkDirective { path: String, directive: String },
    #[error("malformed go.mod at {path}: {reason}. Repair the directive and run `go mod tidy`.")]
    MalformedGoMod { path: String, reason: String },
    #[error(transparent)]
    Path(#[from] turbopath::PathError),
}

/// A single Go module discovered within a `go.work` workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoModule {
    /// The module path from `go.mod` (for example `example.com/api`).
    pub module_path: String,
    /// Absolute path to the module's `go.mod`.
    pub manifest_path: AbsoluteSystemPathBuf,
    /// Direct internal relationships to other workspace modules.
    pub relationships: Vec<Relationship>,
    /// Package pattern for the sole `main` package used by the `build` and
    /// `dev` tasks, when unambiguous.
    pub runnable_target: Option<String>,
    /// Module-root source files that must not be treated as generated binaries.
    /// None means discovery could not safely classify potential output names.
    pub root_source_inputs: Option<HashSet<String>>,
}

impl GoModule {
    /// The unique Turborepo identity, distinct from Go's full module path.
    fn package_name(&self) -> &str {
        package_name(&self.module_path)
    }
}

/// Derive a Turborepo name from a Go module path, retaining a trailing major
/// version with its preceding component: `example.com/api/v2` becomes `api/v2`.
/// This is the sole package identity, not an alias for the full module path.
fn package_name(module_path: &str) -> &str {
    let Some((prefix, last)) = module_path.rsplit_once('/') else {
        return module_path;
    };
    if is_version_element(last) {
        &module_path[prefix.rfind('/').map_or(0, |index| index + 1)..]
    } else {
        last
    }
}

// Match cmd/go/internal/load's isVersionElement: N >= 2, no leading zero.
// Do not parse N: Go imposes no integer limit.
fn is_version_element(element: &str) -> bool {
    element.strip_prefix('v').is_some_and(|version| {
        !version.is_empty()
            && version != "1"
            && !version.starts_with('0')
            && version.bytes().all(|byte| byte.is_ascii_digit())
    })
}
