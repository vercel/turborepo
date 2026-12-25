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
//! the workspace root — so [`RepositoryContributor::discover_package_scopes`]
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

use std::{
    collections::{BTreeSet, HashMap, HashSet},
    io,
    sync::Arc,
};

use serde::Deserialize;
use turbopath::{
    AbsoluteSystemPath, AbsoluteSystemPathBuf, AnchoredSystemPathBuf, MAX_CONFIG_FILE_BYTES,
};

use crate::{
    change_knowledge::ChangeObservation,
    external_resolution::{
        ExternalPackageIdentity, ExternalResolutionChanges, ExternalResolutionData,
        ExternalResolutionDomain, ExternalResolutionDomainId, PackageResolution,
        PackageResolutionChange, ResolutionCompleteness, compare_resolution_data,
    },
    package_graph::{ChangedPackagesError, ROOT_PKG_NAME},
    package_json::DependencyKind,
    prune_knowledge::{
        PruneDomain, PruneDomainId, PruneFile, PruneFileTarget, PruneOptions, PrunePlan,
    },
    relationships::Relationship,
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
    WorkspaceDiscovery(#[from] crate::workspaces::Error),
    #[error("root Cargo.toml has no [workspace] table")]
    NotAWorkspace,
    #[error(
        "The Cargo workspace has no name.\n\nTurborepo needs a name for the workspace's tasks \
         (`<name>#test`), filters (`--filter=<name>`), and configuration. Add one to the root \
         Cargo.toml:\n\n    [workspace.metadata]\n    name = \"my-workspace\""
    )]
    MissingWorkspaceName,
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

/// Builds package resolutions from indexed lockfile closures. Members'
/// closures overlap heavily, so each external identity is materialized and
/// ordered once and shared by every resolution that contains it.
struct ResolutionIdentities {
    /// Every closure identity, in [`ExternalPackageIdentity`] order.
    sorted: Vec<ExternalPackageIdentity>,
    /// Position in `sorted` of each closure package index.
    rank: Vec<usize>,
    compiler: Option<ExternalPackageIdentity>,
}

impl ResolutionIdentities {
    fn new(
        packages: &[turborepo_lockfiles::Package],
        compiler: Option<&turborepo_lockfiles::Package>,
    ) -> Self {
        let identity = |package: &turborepo_lockfiles::Package| {
            ExternalPackageIdentity::new(package.key.as_str(), package.version.as_str())
        };
        let identities: Vec<_> = packages.iter().map(identity).collect();
        let mut order: Vec<usize> = (0..identities.len()).collect();
        order.sort_by(|&a, &b| identities[a].cmp(&identities[b]));
        let mut rank = vec![0; identities.len()];
        for (position, &idx) in order.iter().enumerate() {
            rank[idx] = position;
        }
        Self {
            sorted: order
                .into_iter()
                .map(|idx| identities[idx].clone())
                .collect(),
            rank,
            compiler: compiler.map(identity),
        }
    }

    /// The resolution of `package`: its closure plus the compiler identity.
    fn resolution(
        &self,
        package: impl Into<String>,
        closure: impl IntoIterator<Item = usize>,
    ) -> PackageResolution {
        let mut ranks: Vec<usize> = closure.into_iter().map(|idx| self.rank[idx]).collect();
        ranks.sort_unstable();
        PackageResolution::new(
            package,
            ranks
                .into_iter()
                .map(|rank| self.sorted[rank].clone())
                .chain(self.compiler.clone()),
        )
    }
}

fn parse_rustc_info(stdout: &[u8]) -> Result<(turborepo_lockfiles::Package, String), Error> {
    let stdout = std::str::from_utf8(stdout)?;
    let lines: Vec<&str> = stdout
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    lines
        .first()
        .filter(|line| {
            line.strip_prefix("rustc ")
                .is_some_and(|version| !version.trim().is_empty())
        })
        .ok_or(Error::InvalidRustcOutput {
            reason: "missing compiler version",
        })?;
    let mut hosts = lines
        .iter()
        .filter_map(|line| line.strip_prefix("host:").map(str::trim));
    let host = hosts
        .next()
        .filter(|host| !host.is_empty())
        .ok_or(Error::InvalidRustcOutput {
            reason: "missing host triple",
        })?;
    if hosts.next().is_some() {
        return Err(Error::InvalidRustcOutput {
            reason: "multiple host triples",
        });
    }

    Ok((
        turborepo_lockfiles::Package {
            key: "rustc".to_string(),
            version: lines.join("\n"),
        },
        host.to_string(),
    ))
}

#[cfg(test)]
fn parse_rustc_identity(stdout: &[u8]) -> Result<turborepo_lockfiles::Package, Error> {
    parse_rustc_info(stdout).map(|(identity, _)| identity)
}

fn rustc_info(
    repo_root: &AbsoluteSystemPath,
    probe_env: &ProbeEnv,
) -> Result<(turborepo_lockfiles::Package, String), Error> {
    let output = probe_env
        .command("rustc", repo_root.as_std_path())
        .arg("-vV")
        .current_dir(repo_root.as_std_path())
        .output()
        .map_err(Error::RustcSpawn)?;
    if !output.status.success() {
        return Err(Error::Rustc {
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
        });
    }

    parse_rustc_info(&output.stdout)
}

fn rustc_supported_targets(
    repo_root: &AbsoluteSystemPath,
    probe_env: &ProbeEnv,
) -> HashSet<String> {
    probe_env
        .command("rustc", repo_root.as_std_path())
        .args(["--print", "target-list"])
        .current_dir(repo_root.as_std_path())
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .map(|stdout| stdout.lines().map(str::to_string).collect())
        .unwrap_or_default()
}

fn read_lockfile(repo_root: &AbsoluteSystemPath) -> Result<String, Error> {
    match repo_root.join_component(CARGO_LOCK).read_to_string() {
        Ok(contents) => Ok(contents),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Err(Error::MissingLockfile),
        Err(error) => Err(Error::LockfileRead(error)),
    }
}

fn external_closures_from_lockfile(
    contents: &str,
    members: &[String],
) -> Result<turborepo_lockfiles::CargoExternalClosures, Error> {
    Ok(turborepo_lockfiles::cargo_external_closure_indices(
        contents, members,
    )?)
}

/// Verify Cargo can resolve the workspace without changing Cargo.lock and that
/// every resolved local package is an in-repository workspace member.
/// Validation happens before task hashes and cache lookup, so artifacts are
/// always keyed by sources Turborepo can hash, watch, and prune.
pub fn validate_lockfile(repo_root: &AbsoluteSystemPath) -> Result<(), Error> {
    require_lockfile(repo_root)?;
    let metadata = locked_metadata(repo_root, &ProbeEnv::default())?;
    validate_resolved_local_packages(repo_root, &metadata)
}

fn require_lockfile(repo_root: &AbsoluteSystemPath) -> Result<(), Error> {
    read_lockfile(repo_root).map(drop)
}

fn locked_metadata(
    repo_root: &AbsoluteSystemPath,
    probe_env: &ProbeEnv,
) -> Result<Metadata, Error> {
    let root_manifest_path = repo_root.join_component(CARGO_TOML);
    let output = probe_env
        .command("cargo", repo_root.as_std_path())
        .args([
            "metadata",
            "--format-version",
            "1",
            "--locked",
            "--all-features",
            "--manifest-path",
            root_manifest_path.as_str(),
        ])
        .current_dir(repo_root.as_std_path())
        .output()
        .map_err(Error::LockfileValidationSpawn)?;
    if !output.status.success() {
        return Err(Error::InvalidLockfile {
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
        });
    }

    Ok(serde_json::from_slice(&output.stdout)?)
}

fn validate_resolved_local_packages(
    repo_root: &AbsoluteSystemPath,
    metadata: &Metadata,
) -> Result<(), Error> {
    let real_repo_root = repo_root
        .to_realpath()
        .map_err(|source| Error::LocalPackagePath {
            path: repo_root.to_string(),
            source,
        })?;
    for package in &metadata.packages {
        if package.source.is_some() {
            continue;
        }
        let Some(manifest_path) = metadata_path(&package.manifest_path) else {
            return Err(Error::OutsideRepositoryLocalPackage {
                name: package.name.clone(),
                manifest_path: package.manifest_path.clone(),
            });
        };
        let real_manifest_path =
            manifest_path
                .to_realpath()
                .map_err(|source| Error::LocalPackagePath {
                    path: package.manifest_path.clone(),
                    source,
                })?;
        if !real_repo_root.contains(&real_manifest_path) {
            return Err(Error::OutsideRepositoryLocalPackage {
                name: package.name.clone(),
                manifest_path: package.manifest_path.clone(),
            });
        }
        if !metadata.workspace_members.contains(&package.id) {
            return Err(Error::NonMemberLocalPackage {
                name: package.name.clone(),
                manifest_path: package.manifest_path.clone(),
            });
        }
    }

    Ok(())
}

/// How a Cargo-toolchain package participates in task execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CargoPackageKind {
    /// An internal library crate. Filtered build and verification tasks execute
    /// `cargo <verb> --package=<crate>`; unfiltered builds prefer entrypoints
    /// because Cargo builds their library dependency closures implicitly.
    Library,
    /// A crate with `bin`/`cdylib`/`staticlib` targets: a deliverable.
    /// Build, run, and verification tasks execute
    /// `cargo <verb> --package=<crate>`.
    Entrypoint,
    /// The user-named workspace aggregate hosting workspace-scoped
    /// verification tasks (`cargo test --workspace`, ...).
    Workspace,
}

/// Cargo-specific details captured in immutable task-contract knowledge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CargoPackageDetails {
    pub kind: CargoPackageKind,
    /// The crate's deliverable targets (empty for libraries and the
    /// workspace aggregate).
    pub deliverables: Vec<Deliverable>,
    pub manifest_alters_output_layout: bool,
}

const VERIFICATION_SUBCOMMANDS: &[(&str, &str)] = &[
    ("test", "test"),
    ("check", "check"),
    ("lint", "clippy"),
    ("format", "fmt"),
];

const ENTRYPOINT_SUBCOMMANDS: &[(&str, &str)] =
    &[("build", "build"), ("run", "run"), ("dev", "run")];

const LIBRARY_SUBCOMMANDS: &[(&str, &str)] = &[("build", "build")];

fn subcommand(task: &str, tasks: &'static [(&'static str, &'static str)]) -> Option<&'static str> {
    tasks
        .iter()
        .find_map(|(name, subcommand)| (*name == task).then_some(*subcommand))
}

/// Map a Turborepo task name to the Cargo subcommand that implements it for
/// an entrypoint crate.
pub fn entrypoint_subcommand(task: &str) -> Option<&'static str> {
    subcommand(task, ENTRYPOINT_SUBCOMMANDS).or_else(|| library_subcommand(task))
}

/// Map a Turborepo task name to the Cargo subcommand that implements it for a
/// library crate.
pub fn library_subcommand(task: &str) -> Option<&'static str> {
    subcommand(task, LIBRARY_SUBCOMMANDS).or_else(|| subcommand(task, VERIFICATION_SUBCOMMANDS))
}

/// Map a verification task to the Cargo subcommand that implements it at
/// workspace scope (the synthetic user-named package).
pub fn workspace_subcommand(task: &str) -> Option<&'static str> {
    subcommand(task, VERIFICATION_SUBCOMMANDS)
}

fn registered_tasks(details: &CargoPackageDetails) -> Vec<&'static str> {
    let runnable = details
        .deliverables
        .iter()
        .filter(|deliverable| deliverable.kind == DeliverableKind::Bin)
        .count()
        == 1;
    let mut tasks: Vec<_> = match details.kind {
        CargoPackageKind::Entrypoint => ENTRYPOINT_SUBCOMMANDS,
        CargoPackageKind::Library => LIBRARY_SUBCOMMANDS,
        CargoPackageKind::Workspace => VERIFICATION_SUBCOMMANDS,
    }
    .iter()
    .map(|(task, _)| *task)
    .collect();
    if details.kind != CargoPackageKind::Workspace {
        tasks.extend(VERIFICATION_SUBCOMMANDS.iter().map(|(task, _)| *task));
    }
    tasks.retain(|task| runnable || !matches!(*task, "run" | "dev"));
    tasks
}

/// The Cargo subcommand a task resolves to for a package, given its
/// [`CargoPackageKind`]. `None` means the task is a no-op for this package
/// (like a missing package.json script).
pub fn task_subcommand(kind: CargoPackageKind, task: &str) -> Option<&'static str> {
    match kind {
        CargoPackageKind::Entrypoint => entrypoint_subcommand(task),
        CargoPackageKind::Workspace => workspace_subcommand(task),
        CargoPackageKind::Library => library_subcommand(task),
    }
}

/// The display string for a Cargo task's command, derived from the same
/// tables as execution so it cannot drift.
pub fn display_command(kind: CargoPackageKind, task: &str, package: &str) -> Option<String> {
    let subcommand = task_subcommand(kind, task)?;
    Some(match (kind, subcommand) {
        (CargoPackageKind::Entrypoint | CargoPackageKind::Library, "fmt") => {
            format!("cargo fmt --package={package}")
        }
        (CargoPackageKind::Workspace, "fmt") => "cargo fmt --all".to_string(),
        (CargoPackageKind::Entrypoint | CargoPackageKind::Library, _) => {
            format!("cargo {subcommand} --package={package} --locked")
        }
        (CargoPackageKind::Workspace, _) => format!("cargo {subcommand} --workspace --locked"),
    })
}

/// Build native-task facts for a Cargo package from its verb tables.
pub fn native_tasks_for_package(
    details: &CargoPackageDetails,
    package: &str,
) -> Vec<crate::native_tasks::NativeTask> {
    use crate::native_tasks::{
        NativeCommandArguments, NativeCommandProgram, NativeTask, NativeTaskContract,
        PassThroughPlacement, PassThroughSeparator, WorkingDirectoryPolicy,
    };

    let mut tasks: Vec<_> = registered_tasks(details)
        .into_iter()
        .filter_map(|task| {
            let subcommand = task_subcommand(details.kind, task)?;
            let display = display_command(details.kind, task, package)?;
            let scope_arg = match (details.kind, subcommand) {
                (CargoPackageKind::Workspace, "fmt") => "--all".to_string(),
                (CargoPackageKind::Workspace, _) => "--workspace".to_string(),
                (CargoPackageKind::Entrypoint | CargoPackageKind::Library, _) => {
                    format!("--package={package}")
                }
            };
            Some(
                NativeTask::command_task(
                    task,
                    display,
                    NativeCommandProgram::Tool("cargo".to_string()),
                    NativeCommandArguments {
                        prefix: vec![subcommand.to_string(), scope_arg],
                        pass_through_placement: PassThroughPlacement::AfterSuffix,
                        pass_through_separator: pass_through_uses_separator(subcommand)
                            .then(|| PassThroughSeparator::Fixed("--".to_string())),
                        suffix: (subcommand != "fmt")
                            .then(|| "--locked".to_string())
                            .into_iter()
                            .collect(),
                    },
                    (!matches!(subcommand, "run" | "fmt")).then(|| "cargo".to_string()),
                    WorkingDirectoryPolicy::RepositoryRoot,
                )
                .with_contract(NativeTaskContract::new(
                    cargo_task_defaults(details, task),
                    cargo_task_entrypoint(details.kind, task),
                    true,
                )),
            )
        })
        .collect();
    if !tasks.iter().any(|task| task.name() == "build") {
        tasks.push(NativeTask::contract_task(
            "build",
            NativeTaskContract::new(
                cargo_task_defaults(details, "build"),
                cargo_task_entrypoint(details.kind, "build"),
                false,
            ),
        ));
    }
    tasks
}

fn cargo_task_defaults(details: &CargoPackageDetails, task: &str) -> toolchain::TaskDefaults {
    let cache = task_subcommand(details.kind, task).and_then(|subcommand| {
        (subcommand == "run"
            || subcommand == "fmt"
            || (details.kind == CargoPackageKind::Library && subcommand == "build"))
            .then_some(false)
    });
    toolchain::TaskDefaults { cache }
}

fn cargo_task_entrypoint(
    kind: CargoPackageKind,
    task: &str,
) -> Option<crate::native_tasks::TaskEntrypoint> {
    use crate::native_tasks::TaskEntrypoint;

    library_subcommand(task)?;
    Some(match (task == "build", kind) {
        (true, CargoPackageKind::Workspace) => TaskEntrypoint::Excluded,
        (true, CargoPackageKind::Entrypoint) => TaskEntrypoint::Preferred,
        (false, CargoPackageKind::Workspace) => TaskEntrypoint::PreferredOnly,
        _ => TaskEntrypoint::Candidate,
    })
}

/// Whether pass-through args for `subcommand` must follow a `--` separator.
/// These subcommands forward everything after `--` to the underlying tool
/// (the built binary for `run`, the test harness, clippy's lint flags, or
/// rustfmt); the remaining subcommands take no trailing args, so pass-through
/// args are attached directly as cargo flags.
pub fn pass_through_uses_separator(subcommand: &str) -> bool {
    matches!(subcommand, "test" | "run" | "clippy" | "fmt")
}

/// Standard Cargo and cc-rs environment variables that can change build
/// outputs or select the tools that produce them. Patterns cover Cargo's
/// profile/target configuration and cc-rs's target-qualified forms without
/// pulling unrelated Cargo credentials or network settings into task hashes.
/// Build-script-specific variables remain explicit task config.
pub const HASHED_ENV_VARS: &[&str] = &[
    // Compiler and rustdoc selection and flags.
    "RUSTC",
    "RUSTC_WRAPPER",
    "RUSTC_WORKSPACE_WRAPPER",
    "RUSTC_BOOTSTRAP",
    "RUSTUP_TOOLCHAIN",
    "RUSTFLAGS",
    "CARGO_ENCODED_RUSTFLAGS",
    "RUSTDOC",
    "RUSTDOCFLAGS",
    "CARGO_ENCODED_RUSTDOCFLAGS",
    // Environment equivalents of Cargo's [build] configuration. Location-only
    // settings are projected for derived I/O below, but are not hashed
    // verbatim. Cargo home configuration is checked separately; supported
    // target directories participate through derived output paths; unsupported
    // automatic layouts fail closed to uncached execution.
    "CARGO_BUILD_BUILD_DIR",
    "CARGO_BUILD_TARGET",
    "CARGO_BUILD_RUSTC",
    "CARGO_BUILD_RUSTC_WRAPPER",
    "CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER",
    "CARGO_BUILD_RUSTDOC",
    "CARGO_BUILD_RUSTFLAGS",
    "CARGO_BUILD_RUSTDOCFLAGS",
    "CARGO_INCREMENTAL",
    "CARGO_BUILD_INCREMENTAL",
    // Cargo normalizes profile names and target triples into these families.
    "CARGO_PROFILE_*",
    "CARGO_PROFILE_*_DIR_NAME",
    // Target-table settings have at least a target and key component. Avoid
    // matching the location-only CARGO_TARGET_DIR variable.
    "CARGO_TARGET_*_*",
    // Native toolchain variables recognized by cc-rs. `VAR_*` covers both
    // raw and underscore-normalized target suffixes.
    "CC",
    "CC_*",
    "HOST_CC",
    "TARGET_CC",
    "CFLAGS",
    "CFLAGS_*",
    "HOST_CFLAGS",
    "TARGET_CFLAGS",
    "CXX",
    "CXX_*",
    "HOST_CXX",
    "TARGET_CXX",
    "CXXFLAGS",
    "CXXFLAGS_*",
    "HOST_CXXFLAGS",
    "TARGET_CXXFLAGS",
    "CXXSTDLIB",
    "CXXSTDLIB_*",
    "HOST_CXXSTDLIB",
    "TARGET_CXXSTDLIB",
    "AR",
    "AR_*",
    "HOST_AR",
    "TARGET_AR",
    "ARFLAGS",
    "ARFLAGS_*",
    "HOST_ARFLAGS",
    "TARGET_ARFLAGS",
    "RANLIB",
    "RANLIB_*",
    "HOST_RANLIB",
    "TARGET_RANLIB",
    "RANLIBFLAGS",
    "RANLIBFLAGS_*",
    "HOST_RANLIBFLAGS",
    "TARGET_RANLIBFLAGS",
    "NVCC",
    "NVCC_*",
    "HOST_NVCC",
    "TARGET_NVCC",
    "CRATE_CC_NO_DEFAULTS",
    "CROSS_COMPILE",
    // SDK selection is consumed directly by cc-rs on these platforms.
    "SDKROOT",
    "MACOSX_DEPLOYMENT_TARGET",
    "IPHONEOS_DEPLOYMENT_TARGET",
    "WATCHOS_DEPLOYMENT_TARGET",
    "TVOS_DEPLOYMENT_TARGET",
    "XROS_DEPLOYMENT_TARGET",
    "WASI_SDK_PATH",
    "WASI_SYSROOT",
    "WASM_MUSL_SYSROOT",
];

pub(crate) const TASK_IO_ENV_VARS: &[&str] = &[
    "CARGO_BUILD_ARTIFACT_DIR",
    "CARGO_BUILD_TARGET",
    "CARGO_BUILD_TARGET_DIR",
    "CARGO_HOME",
    "CARGO_PROFILE_*_DIR_NAME",
    "CARGO_TARGET_DIR",
    "RUSTC",
    "CARGO_BUILD_RUSTC",
    "RUSTUP_HOME",
    "RUSTUP_TOOLCHAIN",
];

/// Rewrite the workspace root Cargo.toml for a pruned repository containing
/// only `kept_dirs` (workspace-relative unix paths of the retained crates).
///
/// * `members` becomes the explicit kept list — glob patterns like `crates/*`
///   would otherwise still match removed directories' absence, but explicitness
///   costs nothing and `default-members`/path hygiene need the concrete set
///   anyway.
/// * `default-members` is filtered to kept dirs (dropped when empty), since
///   entries referencing removed crates make Cargo error at load.
/// * `[workspace.dependencies]` entries whose `path` points at a removed crate
///   are dropped: no kept crate can reference them (anything referenced is in
///   the closure and therefore kept), and Cargo validates the paths of
///   workspace dependencies eagerly.
///
/// Everything else — profiles, lints, `[patch]`, non-path workspace
/// dependencies, comments, formatting — is preserved via `toml_edit`.
pub fn prune_root_manifest(contents: &str, kept_dirs: &[String]) -> Result<String, Error> {
    let mut doc: toml_edit::DocumentMut = contents.parse().map_err(Box::new)?;
    let normalized_kept: HashSet<String> = kept_dirs.iter().map(|d| normalize_dir(d)).collect();

    let workspace = doc
        .get_mut("workspace")
        .and_then(|item| item.as_table_like_mut())
        .ok_or(Error::NotAWorkspace)?;

    let mut members = toml_edit::Array::new();
    let mut sorted_dirs = kept_dirs.to_vec();
    sorted_dirs.sort();
    sorted_dirs.dedup();
    for dir in &sorted_dirs {
        members.push(dir.as_str());
    }
    workspace.insert("members", toml_edit::value(members));

    if let Some(default_members) = workspace
        .get_mut("default-members")
        .and_then(|item| item.as_array_mut())
    {
        default_members.retain(|entry| {
            entry
                .as_str()
                .is_some_and(|dir| normalized_kept.contains(&normalize_dir(dir)))
        });
        if default_members.is_empty() {
            workspace.remove("default-members");
        }
    }

    if let Some(dependencies) = workspace
        .get_mut("dependencies")
        .and_then(|item| item.as_table_like_mut())
    {
        let removed: Vec<String> = dependencies
            .iter()
            .filter(|(_, value)| {
                value
                    .get("path")
                    .and_then(|path| path.as_str())
                    .is_some_and(|path| !normalized_kept.contains(&normalize_dir(path)))
            })
            .map(|(name, _)| name.to_string())
            .collect();
        for name in removed {
            dependencies.remove(&name);
        }
    }

    Ok(doc.to_string())
}

/// Normalize a manifest-relative directory path for comparison: unix
/// separators, no leading `./`, no trailing `/`.
fn normalize_dir(dir: &str) -> String {
    dir.replace('\\', "/")
        .trim_start_matches("./")
        .trim_end_matches('/')
        .to_string()
}

fn join_prefix(prefix: &str, rel: &str) -> String {
    if prefix.is_empty() {
        rel.to_string()
    } else {
        format!("{prefix}/{rel}")
    }
}

/// Input globs for tool configuration that applies to a crate from the
/// repository root and from every directory between the root and the crate:
/// Clippy reads `clippy.toml` from the linted crate's manifest directory
/// upward, and rustfmt resolves `rustfmt.toml` per formatted file. Unlike
/// Cargo's own config, neither depends on the task's working directory.
/// `crate_directories` are repository-relative; the crate's own directory is
/// already covered by its sources.
fn ancestor_config_globs(
    path_to_root: &str,
    crate_directories: &[String],
    files: &[&str],
) -> Vec<String> {
    let mut directories = BTreeSet::from([String::new()]);
    for directory in crate_directories {
        let mut ancestor = directory.as_str();
        while let Some((parent, _)) = ancestor.rsplit_once('/') {
            directories.insert(parent.to_string());
            ancestor = parent;
        }
    }
    directories
        .iter()
        .flat_map(|directory| {
            files
                .iter()
                .map(move |file| join_prefix(path_to_root, &join_prefix(directory, file)))
        })
        .collect()
}

/// Input globs whose changes should invalidate a Cargo task's cache: the
/// workspace root manifest (profiles, lints, `[patch]`, and feature
/// unification all live there), Cargo config files, and pinned toolchain
/// files — expressed relative to the task's package directory via `prefix`
/// (the path from the package to the repo root, e.g. `../..`; empty for the
/// workspace package). Globs that don't match anything (e.g. a missing
/// `rust-toolchain` file) simply contribute nothing.
///
/// Cargo.lock is deliberately absent: locked dependencies participate in
/// each crate task's external-dependency hash, scoped to that crate's
/// transitive closure (see [`external_closures`]), so a dependency bump only
/// invalidates the crates that actually depend on it. The compiler identity
/// participates the same way (see [`rustc_info`]).
pub fn hash_input_globs(prefix: &str) -> Vec<String> {
    [
        "Cargo.toml",
        ".cargo/config.toml",
        ".cargo/config",
        "rust-toolchain.toml",
        "rust-toolchain",
    ]
    .iter()
    .map(|rel| join_prefix(prefix, rel))
    .collect()
}

/// Input globs covering a Cargo crate's sources. See
/// [`toolchain::directory_source_globs`] for the excluded directories.
fn crate_source_globs(prefix: &str, crate_path: &str) -> [String; 4] {
    toolchain::directory_source_globs(&join_prefix(prefix, crate_path))
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CargoWorkspaceDetails {
    target_directory: AbsoluteSystemPathBuf,
    host_target: Option<String>,
    supported_targets: HashSet<String>,
    compiler_identified: bool,
    repository_config_alters_output_layout: bool,
    repository_config_untracked: bool,
    external_config_present: bool,
    manifest_alters_profile_dirs: bool,
    /// Whether internal crate dependencies come from Cargo's resolved package
    /// graph. Declared manifest paths omit a registry dependency that a local
    /// `[patch]` or `[replace]` redirects to a workspace member, so without
    /// the resolved graph the dependency closure is not complete.
    internal_relationships_resolved: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CargoTaskContract {
    /// Only the aggregate runs `cargo test --workspace`. Package IDs are
    /// opaque: join them to the unit graph, never parse them as URLs.
    pub(crate) members: Option<Arc<HashMap<String, String>>>,
    repo_root: AbsoluteSystemPathBuf,
    package: CargoPackageDetails,
    workspace: Option<CargoWorkspaceDetails>,
}

impl CargoTaskContract {
    fn new(
        repo_root: AbsoluteSystemPathBuf,
        package: CargoPackageDetails,
        workspace: Option<CargoWorkspaceDetails>,
    ) -> Self {
        Self {
            members: None,
            repo_root,
            package,
            workspace,
        }
    }

    /// Package IDs and names from `cargo metadata` for a Cargo workspace
    /// aggregate.
    pub fn workspace_members(&self) -> Option<&HashMap<String, String>> {
        self.members.as_deref()
    }

    pub(crate) fn into_scope_contract(self) -> ScopeTaskContract {
        ScopeTaskContract::dynamic(
            ToolchainId::RUST,
            Some(TaskEnvironmentRequirement::new(
                TaskEnvironmentDomain::new("cargo-task-io"),
                TASK_IO_ENV_VARS.to_vec(),
            )),
            Arc::new(self),
        )
        .with_command_map_key(ToolchainId::RUST.into_command_map_key())
        .with_entrypoint_domain(TaskEntrypointDomain::new("cargo"))
        .with_prune_package_mode(PrunePackageMode::NativeDomain(PRUNE_DOMAIN.clone()))
    }
}

impl TaskContract for CargoTaskContract {
    /// Classifies Cargo package sources for dependent derived-input closures.
    /// Workspace aggregates have no package source directory to include.
    fn dependency_source_inputs(&self) -> DependencySourceInputs {
        if self.package.kind == CargoPackageKind::Workspace {
            DependencySourceInputs::Exclude
        } else {
            DependencySourceInputs::Include
        }
    }

    fn derived_task_io(
        &self,
        package: &crate::package_graph::PackageTaskContext<'_>,
        task: &str,
        path_to_root: &str,
        dependencies: &[crate::package_graph::PackageTaskContext<'_>],
        wants_automatic_inputs: bool,
        context: &toolchain::TaskIOContext<'_>,
    ) -> Option<toolchain::DerivedTaskIO> {
        let subcommand = task_subcommand(self.package.kind, task)?;
        let mut io = toolchain::DerivedTaskIO {
            input_globs: hash_input_globs(path_to_root),
            env: HASHED_ENV_VARS.iter().map(|var| var.to_string()).collect(),
            ..Default::default()
        };
        let dependency_directories = || {
            dependencies
                .iter()
                .map(|dependency| dependency.directory().to_unix().to_string())
        };
        // The workspace package's commands cover every member. A crate's own
        // `cargo fmt` formats only that crate, while its `cargo clippy` also
        // lints the local crates it depends on.
        let own_directories: Vec<String> = match self.package.kind {
            CargoPackageKind::Workspace => dependency_directories().collect(),
            CargoPackageKind::Entrypoint | CargoPackageKind::Library => {
                vec![package.directory().to_unix().to_string()]
            }
        };
        if subcommand == "fmt" {
            io.input_globs.extend(ancestor_config_globs(
                path_to_root,
                &own_directories,
                &["rustfmt.toml", ".rustfmt.toml"],
            ));
            io.env.push("RUSTFMT".to_string());
        }
        if subcommand == "clippy" {
            let mut linted_directories = own_directories;
            linted_directories.extend(dependency_directories());
            io.input_globs.extend(ancestor_config_globs(
                path_to_root,
                &linted_directories,
                &["clippy.toml", ".clippy.toml"],
            ));
            io.env.push("CLIPPY_CONF_DIR".to_string());
        }
        if let Some(workspace) = &self.workspace
            && !workspace.compiler_identified
        {
            io.input_safety = toolchain::DerivedInputSafety::Untracked;
            io.cache_reason = Some("Turborepo could not identify the Rust compiler".to_string());
        } else if let Some(workspace) = &self.workspace
            && (workspace.repository_config_untracked || workspace.external_config_present)
        {
            io.input_safety = toolchain::DerivedInputSafety::Untracked;
            if workspace.repository_config_untracked {
                io.cache_reason =
                    Some("repository Cargo configuration cannot be hashed safely".to_string());
                io.input_globs.retain(|glob| {
                    !glob.ends_with(".cargo/config.toml") && !glob.ends_with(".cargo/config")
                });
            } else {
                io.cache_reason = Some(
                    "Cargo configuration outside the repository is not included in the task hash"
                        .to_string(),
                );
            }
        } else if let Some(workspace) = &self.workspace
            && !workspace.internal_relationships_resolved
        {
            io.input_safety = toolchain::DerivedInputSafety::Untracked;
            io.cache_reason = Some(
                "Cargo's resolved package graph is unavailable, so local crate dependencies \
                 cannot be verified"
                    .to_string(),
            );
        }

        let dependency_globs = || {
            let mut unknown = false;
            let mut globs: Vec<String> = dependencies
                .iter()
                .filter(
                    |dependency| match dependency.task_contract().dependency_source_inputs() {
                        crate::task_contracts::DependencySourceInputs::Include => true,
                        crate::task_contracts::DependencySourceInputs::Exclude => false,
                        crate::task_contracts::DependencySourceInputs::Unknown => {
                            unknown = true;
                            false
                        }
                    },
                )
                .flat_map(|dependency| {
                    crate_source_globs(path_to_root, dependency.directory().to_unix().as_str())
                })
                .collect();
            globs.sort();
            globs.dedup();
            (globs, unknown)
        };

        match self.package.kind {
            CargoPackageKind::Entrypoint | CargoPackageKind::Library => {
                if wants_automatic_inputs {
                    io.package_default_inputs = Some(true);
                    let (globs, unknown) = dependency_globs();
                    io.input_globs.extend(globs);
                    if unknown {
                        io.input_safety = toolchain::DerivedInputSafety::Untracked;
                    }
                }
                if subcommand == "build" {
                    if self.package.kind == CargoPackageKind::Library {
                        io.outputs = toolchain::DerivedOutputs::Unavailable;
                        io.cache_reason = Some(
                            "Cargo library artifacts have no stable outputs for Turborepo to \
                             restore"
                                .to_string(),
                        );
                    } else {
                        io.outputs = self
                            .workspace
                            .as_ref()
                            .and_then(|workspace| {
                                let layout = cargo_output_layout(
                                    &self.repo_root,
                                    workspace,
                                    &self.package,
                                    context,
                                )?;
                                let effective_target = layout
                                    .target
                                    .as_deref()
                                    .or(workspace.host_target.as_deref())?;
                                let platform = target_platform(effective_target)?;
                                let package_directory = self.repo_root.resolve(package.directory());
                                let target_directory =
                                    AnchoredSystemPathBuf::relative_path_between(
                                        &package_directory,
                                        &layout.target_directory,
                                    )
                                    .to_unix();
                                Some(toolchain::DerivedOutputs::Resolved(
                                    deliverable_output_paths(
                                        target_directory.as_str(),
                                        layout.target.as_deref(),
                                        &layout.profile,
                                        platform,
                                        &self.package.deliverables,
                                    ),
                                ))
                            })
                            .unwrap_or(toolchain::DerivedOutputs::Unavailable);
                    }
                }
            }
            CargoPackageKind::Workspace => {
                if wants_automatic_inputs {
                    io.package_default_inputs = Some(false);
                    let (globs, unknown) = dependency_globs();
                    io.input_globs.extend(globs);
                    if unknown {
                        io.input_safety = toolchain::DerivedInputSafety::Untracked;
                    }
                }
            }
        }
        Some(io)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CargoTargetPlatform {
    Unix,
    Apple,
    WindowsMsvc,
    WindowsGnu,
}

fn target_platform(target: &str) -> Option<CargoTargetPlatform> {
    if target.is_empty()
        || !target
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return None;
    }
    let parts: Vec<&str> = target.split('-').collect();
    if parts.contains(&"windows") {
        return if parts.contains(&"msvc") {
            Some(CargoTargetPlatform::WindowsMsvc)
        } else if parts.iter().any(|part| matches!(*part, "gnu" | "gnullvm")) {
            Some(CargoTargetPlatform::WindowsGnu)
        } else {
            None
        };
    }
    if parts.contains(&"apple") && parts.contains(&"darwin") {
        return Some(CargoTargetPlatform::Apple);
    }
    parts
        .iter()
        .any(|part| {
            matches!(
                *part,
                "linux"
                    | "android"
                    | "freebsd"
                    | "netbsd"
                    | "openbsd"
                    | "dragonfly"
                    | "solaris"
                    | "illumos"
            )
        })
        .then_some(CargoTargetPlatform::Unix)
}

fn deliverable_basename(deliverable: &Deliverable, platform: CargoTargetPlatform) -> String {
    let name = &deliverable.name;
    match (deliverable.kind, platform) {
        (
            DeliverableKind::Bin,
            CargoTargetPlatform::WindowsMsvc | CargoTargetPlatform::WindowsGnu,
        ) => format!("{name}.exe"),
        (DeliverableKind::Bin, _) => name.clone(),
        (DeliverableKind::Cdylib, CargoTargetPlatform::Apple) => format!("lib{name}.dylib"),
        (
            DeliverableKind::Cdylib,
            CargoTargetPlatform::WindowsMsvc | CargoTargetPlatform::WindowsGnu,
        ) => format!("{name}.dll"),
        (DeliverableKind::Cdylib, CargoTargetPlatform::Unix) => format!("lib{name}.so"),
        (DeliverableKind::Staticlib, CargoTargetPlatform::WindowsMsvc) => format!("{name}.lib"),
        (DeliverableKind::Staticlib, _) => format!("lib{name}.a"),
    }
}

fn deliverable_output_paths(
    target_directory: &str,
    target: Option<&str>,
    profile: &str,
    platform: CargoTargetPlatform,
    deliverables: &[Deliverable],
) -> Vec<String> {
    let mut directory = target_directory.to_string();
    if let Some(target) = target {
        directory = join_prefix(&directory, target);
    }
    directory = join_prefix(&directory, profile);
    deliverables
        .iter()
        .map(|deliverable| join_prefix(&directory, &deliverable_basename(deliverable, platform)))
        .collect()
}

fn set_once(slot: &mut Option<String>, value: String) -> Option<()> {
    if slot.is_some() || value.is_empty() {
        return None;
    }
    *slot = Some(value);
    Some(())
}

#[derive(Debug, PartialEq, Eq)]
struct CargoOutputArguments {
    profile: String,
    target: Option<String>,
    target_directory: Option<String>,
}

fn cargo_output_arguments(args: &[String]) -> Option<CargoOutputArguments> {
    let mut release = false;
    let mut profile = None;
    let mut target = None;
    let mut target_directory = None;
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        let separate_value = |index: &mut usize| {
            *index += 1;
            args.get(*index)
                .cloned()
                .filter(|value| !value.is_empty() && !value.starts_with('-'))
        };
        match arg.as_str() {
            "-r" | "--release" if !release => release = true,
            "-r" | "--release" => return None,
            "--profile" => set_once(&mut profile, separate_value(&mut index)?)?,
            "--target" => set_once(&mut target, separate_value(&mut index)?)?,
            "--target-dir" => set_once(&mut target_directory, separate_value(&mut index)?)?,
            "--features" | "-F" | "--jobs" | "-j" | "--color" | "--message-format" => {
                separate_value(&mut index)?;
            }
            "-q"
            | "-v"
            | "--quiet"
            | "--verbose"
            | "--future-incompat-report"
            | "--keep-going"
            | "--all-features"
            | "--no-default-features"
            | "--timings"
            | "--ignore-rust-version"
            | "--locked"
            | "--offline"
            | "--frozen" => {}
            _ if arg.starts_with("--profile=") => {
                set_once(&mut profile, arg["--profile=".len()..].to_string())?
            }
            _ if arg.starts_with("--target=") => {
                set_once(&mut target, arg["--target=".len()..].to_string())?
            }
            _ if arg.starts_with("--target-dir=") => set_once(
                &mut target_directory,
                arg["--target-dir=".len()..].to_string(),
            )?,
            _ if [
                "--features=",
                "--jobs=",
                "--color=",
                "--message-format=",
                "--timings=",
            ]
            .iter()
            .any(|prefix| {
                arg.strip_prefix(prefix)
                    .is_some_and(|value| !value.is_empty())
            }) => {}
            _ if arg.len() > 2
                && (arg.starts_with("-F")
                    || arg.starts_with("-j")
                    || (arg.starts_with('-') && arg[1..].bytes().all(|byte| byte == b'v'))) => {}
            _ => return None,
        }
        index += 1;
    }
    if release && profile.is_some() {
        return None;
    }
    let profile = if release {
        "release".to_string()
    } else {
        match profile.as_deref() {
            None | Some("dev" | "test") => "debug".to_string(),
            Some("release" | "bench") => "release".to_string(),
            Some(profile)
                if profile
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_')) =>
            {
                profile.to_string()
            }
            Some(_) => return None,
        }
    };
    Some(CargoOutputArguments {
        profile,
        target,
        target_directory,
    })
}

fn contains_glob_syntax(value: &str) -> bool {
    value
        .bytes()
        .any(|byte| matches!(byte, b'*' | b'?' | b'[' | b']' | b'{' | b'}'))
}

fn normalize_target_directory(
    repo_root: &AbsoluteSystemPath,
    target_directory: &AbsoluteSystemPath,
) -> Option<AbsoluteSystemPathBuf> {
    let real_repo_root = dunce::canonicalize(repo_root.as_std_path()).ok()?;
    let mut existing_ancestor = target_directory.as_std_path();
    let mut missing_components = Vec::new();
    while !existing_ancestor.exists() {
        missing_components.push(existing_ancestor.file_name()?.to_os_string());
        existing_ancestor = existing_ancestor.parent()?;
    }
    let mut normalized = dunce::canonicalize(existing_ancestor).ok()?;
    if !normalized.starts_with(real_repo_root) {
        return None;
    }
    normalized.extend(missing_components.into_iter().rev());
    AbsoluteSystemPathBuf::new(normalized.to_str()?.to_string()).ok()
}

#[cfg(test)]
fn target_directory_within_repo(
    repo_root: &AbsoluteSystemPath,
    target_directory: &AbsoluteSystemPath,
) -> bool {
    normalize_target_directory(repo_root, target_directory).is_some()
}

#[derive(Debug, PartialEq, Eq)]
struct CargoOutputLayout {
    profile: String,
    target: Option<String>,
    target_directory: AbsoluteSystemPathBuf,
}

fn cargo_output_layout(
    repo_root: &AbsoluteSystemPath,
    workspace: &CargoWorkspaceDetails,
    package: &CargoPackageDetails,
    context: &toolchain::TaskIOContext<'_>,
) -> Option<CargoOutputLayout> {
    let environment = context.environment;
    let profile_dir_name = environment.iter().any(|(name, _)| {
        let name = name.to_ascii_uppercase();
        name.starts_with("CARGO_PROFILE_") && name.ends_with("_DIR_NAME")
    });

    if package.manifest_alters_output_layout
        || workspace.repository_config_alters_output_layout
        || workspace.repository_config_untracked
        || workspace.external_config_present
        || workspace.manifest_alters_profile_dirs
        || environment.get("RUSTC").is_some()
        || environment.get("CARGO_BUILD_RUSTC").is_some()
        || environment.get("CARGO_BUILD_TARGET_DIR").is_some()
        || environment.get("CARGO_BUILD_ARTIFACT_DIR").is_some()
        || profile_dir_name
    {
        return None;
    }

    let arguments = context
        .task_args
        .map_or_else(|| cargo_output_arguments(&[]), cargo_output_arguments)?;
    let target = arguments
        .target
        .or_else(|| environment.get("CARGO_BUILD_TARGET").map(str::to_string));
    if target
        .as_ref()
        .is_some_and(|target| !workspace.supported_targets.contains(target))
    {
        return None;
    }

    let target_directory = if let Some(configured) = arguments
        .target_directory
        .or_else(|| environment.get("CARGO_TARGET_DIR").map(str::to_string))
    {
        if contains_glob_syntax(&configured) {
            return None;
        }
        let path = std::path::Path::new(&configured);
        if path
            .components()
            .any(|component| component == std::path::Component::ParentDir)
        {
            return None;
        }
        let path = if path.is_absolute() {
            path.to_path_buf()
        } else {
            repo_root.as_std_path().join(path)
        };
        AbsoluteSystemPathBuf::new(path.to_str()?.to_string()).ok()?
    } else {
        workspace.target_directory.clone()
    };
    if contains_glob_syntax(target_directory.as_str()) {
        return None;
    }
    let target_directory = normalize_target_directory(repo_root, &target_directory)?;

    Some(CargoOutputLayout {
        profile: arguments.profile,
        target,
        target_directory,
    })
}

fn cargo_change_observation(
    repo_root: &AbsoluteSystemPath,
    target_directory: Option<&AbsoluteSystemPath>,
) -> ChangeObservation {
    let mut observation = ChangeObservation::new()
        .with_rediscovery_file_name(CARGO_TOML)
        .with_resolution_file(CARGO_LOCK, RESOLUTION_DOMAIN.clone());
    if let Some(prefix) = target_directory
        .and_then(|path| repo_root.anchor(path).ok())
        .filter(|path| path.components().next().is_some())
    {
        observation = observation.with_ignore_prefix(prefix.to_unix().to_string());
    }
    observation
}

/// Cargo prune inputs captured atomically with the discovery generation.
#[derive(Debug)]
struct CargoPruneKnowledge {
    domain: crate::prune_knowledge::PruneDomainId,
    lockfile: Result<String, String>,
    root_manifest: String,
    package_directories: HashMap<String, String>,
    probe_env: ProbeEnv,
}

impl CargoPruneKnowledge {
    fn discover(
        repo_root: &AbsoluteSystemPath,
        crates: &[CargoCrate],
        lockfile: Result<String, String>,
        probe_env: ProbeEnv,
    ) -> Result<Self, Error> {
        let root_manifest = repo_root
            .join_component(CARGO_TOML)
            .read_to_string()
            .map_err(Error::WorkspaceFileRead)?;
        let package_directories = crates
            .iter()
            .filter_map(|cargo_crate| {
                let directory = cargo_crate.manifest_path.parent()?;
                let directory = AnchoredSystemPathBuf::new(repo_root, directory).ok()?;
                Some((cargo_crate.name.clone(), directory.to_unix().to_string()))
            })
            .collect();
        Ok(Self {
            domain: PRUNE_DOMAIN.clone(),
            lockfile,
            root_manifest,
            package_directories,
            probe_env,
        })
    }
}

impl PruneDomain for CargoPruneKnowledge {
    fn id(&self) -> &crate::prune_knowledge::PruneDomainId {
        &self.domain
    }

    fn plan(
        &self,
        kept_packages: &[String],
        _options: &PruneOptions,
    ) -> Result<Option<PrunePlan>, crate::prune_knowledge::Error> {
        if kept_packages.is_empty() {
            return Ok(None);
        }
        let failed = |error: Error| crate::prune_knowledge::Error::Failed(Box::new(error));
        let lockfile = self
            .lockfile
            .as_ref()
            .map_err(|reason| failed(Error::ResolutionUnavailable(reason.clone())))?;
        let pruned_lock = turborepo_lockfiles::cargo_prune_lock(lockfile, kept_packages)
            .map_err(|error| failed(Error::Lockfile(error)))?;

        let mut kept_dirs = Vec::with_capacity(pruned_lock.members.len());
        let mut extra_packages = Vec::new();
        for member in &pruned_lock.members {
            let Some(directory) = self.package_directories.get(member) else {
                tracing::warn!(
                    "Cargo.lock member {member} is not a discovered workspace crate; skipping"
                );
                continue;
            };
            kept_dirs.push(directory.clone());
            if !kept_packages.contains(member) {
                extra_packages.push(member.clone());
            }
        }
        let pruned_manifest =
            prune_root_manifest(&self.root_manifest, &kept_dirs).map_err(failed)?;
        Ok(Some(PrunePlan {
            extra_packages,
            files: vec![
                PruneFile::text(CARGO_LOCK, pruned_lock.lockfile, PruneFileTarget::Project),
                PruneFile::text(CARGO_TOML, pruned_manifest, PruneFileTarget::Project),
            ],
            copies: [
                "rust-toolchain.toml",
                "rust-toolchain",
                ".cargo/config.toml",
                ".cargo/config",
            ]
            .into_iter()
            .map(|path| crate::prune_knowledge::PruneCopy::new(path, PruneFileTarget::Project))
            .collect(),
            patches: Vec::new(),
        }))
    }

    fn finalize(&self, pruned_root: &AbsoluteSystemPath) -> Vec<String> {
        finalize_cargo_prune(pruned_root, &self.probe_env)
    }
}

/// The Cargo repository contributor. Registered during graph construction when
/// `futureFlags.experimentalCargoWorkspaces` is enabled and the repository
/// root contains a `Cargo.toml`.
pub(crate) struct CargoContributor {
    repo_root: AbsoluteSystemPathBuf,
    resolve_external_dependencies: bool,
    probe_env: ProbeEnv,
    /// The locked `cargo metadata` attempt started by
    /// [`RepositoryContributor::prefetch_packages`], consumed by the next
    /// [`RepositoryContributor::discover_packages`].
    prefetched: std::sync::Mutex<Option<std::thread::JoinHandle<LockedProbe>>>,
}

/// The locked `cargo metadata` attempt of [`discover_contributor_workspace`],
/// separated so it can run ahead of
/// [`RepositoryContributor::discover_packages`]. Holds only the lockfile read
/// that gates the subprocess and the subprocess result; every error, warning,
/// and derived fact is still produced by `discover_packages` in its original
/// order.
enum LockedProbe {
    NoManifest,
    LockfileUnavailable(Error),
    Ran {
        lockfile: String,
        metadata: Result<Metadata, Error>,
    },
}

impl CargoContributor {
    pub(crate) fn new(repo_root: AbsoluteSystemPathBuf) -> Arc<Self> {
        Self::new_with_options(repo_root, true, ProbeEnv::default())
    }

    #[cfg(test)]
    pub(crate) fn new_without_external_dependencies(repo_root: AbsoluteSystemPathBuf) -> Arc<Self> {
        Self::new_with_options(repo_root, false, ProbeEnv::default())
    }

    pub(crate) fn new_with_options(
        repo_root: AbsoluteSystemPathBuf,
        resolve_external_dependencies: bool,
        probe_env: ProbeEnv,
    ) -> Arc<Self> {
        Arc::new(Self {
            repo_root,
            resolve_external_dependencies,
            probe_env,
            prefetched: std::sync::Mutex::new(None),
        })
    }

    fn take_prefetched(&self) -> Option<std::thread::JoinHandle<LockedProbe>> {
        self.prefetched
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
    }

    fn workspace_roots(&self) -> Vec<WorkspaceRoot> {
        self.repo_root
            .join_component(CARGO_TOML)
            .exists()
            .then(|| WorkspaceRoot::new("cargo", self.repo_root.clone()))
            .into_iter()
            .collect()
    }
}

/// Let Cargo remove feature-dead entries after the reachability-based lockfile
/// projection. Failure is non-fatal: the superset lock remains buildable.
fn finalize_cargo_prune(pruned_root: &AbsoluteSystemPath, probe_env: &ProbeEnv) -> Vec<String> {
    let sync = |offline: bool| {
        let mut cmd = probe_env.command("cargo", pruned_root.as_std_path());
        cmd.args(["metadata", "--format-version", "1"]);
        if offline {
            cmd.arg("--offline");
        }
        cmd.current_dir(pruned_root.as_std_path()).output()
    };
    match sync(true).and_then(|offline| {
        if offline.status.success() {
            Ok(offline)
        } else {
            sync(false)
        }
    }) {
        Ok(output) if output.status.success() => {}
        Ok(output) => {
            tracing::warn!(
                "unable to canonicalize the pruned Cargo.lock; `cargo build --locked` may require \
                 a lockfile refresh: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        Err(error) => {
            tracing::warn!("unable to run cargo to canonicalize the pruned Cargo.lock: {error}");
        }
    }
    vec![CARGO_LOCK.to_string()]
}

enum ContributorMetadata {
    Absent,
    Resolved {
        metadata: Metadata,
        lockfile: String,
    },
    Unresolved(Error),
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

impl ContributorMetadata {
    fn lockfile(&self) -> Option<&str> {
        match self {
            Self::Resolved { lockfile, .. } => Some(lockfile),
            Self::Absent | Self::Unresolved(_) => None,
        }
    }
}

fn probe_locked_metadata(repo_root: &AbsoluteSystemPath, probe_env: &ProbeEnv) -> LockedProbe {
    if !repo_root.join_component(CARGO_TOML).exists() {
        return LockedProbe::NoManifest;
    }
    match read_lockfile(repo_root) {
        Ok(lockfile) => LockedProbe::Ran {
            lockfile,
            metadata: locked_metadata(repo_root, probe_env),
        },
        Err(error) => LockedProbe::LockfileUnavailable(error),
    }
}

fn discover_contributor_workspace(
    repo_root: &AbsoluteSystemPath,
    probe: LockedProbe,
    probe_env: &ProbeEnv,
) -> Result<(DiscoveredWorkspace, ContributorMetadata), Error> {
    match probe {
        LockedProbe::NoManifest => Ok((
            discover_crates_with_env(repo_root, probe_env)?,
            ContributorMetadata::Absent,
        )),
        LockedProbe::LockfileUnavailable(error) => Ok((
            discover_crates_with_env(repo_root, probe_env)?,
            ContributorMetadata::Unresolved(error),
        )),
        LockedProbe::Ran {
            lockfile,
            metadata: Ok(metadata),
        } => {
            let workspace = workspace_from_metadata(repo_root, &metadata)?;
            Ok((
                workspace,
                ContributorMetadata::Resolved { metadata, lockfile },
            ))
        }
        LockedProbe::Ran {
            metadata: Err(error),
            ..
        } => Ok((
            discover_crates_with_env(repo_root, probe_env)?,
            ContributorMetadata::Unresolved(error),
        )),
    }
}

fn validate_contributor_metadata(
    repo_root: &AbsoluteSystemPath,
    metadata: ContributorMetadata,
) -> Result<(), Error> {
    match metadata {
        ContributorMetadata::Absent => Ok(()),
        ContributorMetadata::Resolved { metadata, lockfile } => {
            if read_lockfile(repo_root)? != lockfile {
                return Err(Error::InvalidLockfile {
                    stderr: "Cargo.lock changed during repository discovery".to_string(),
                });
            }
            validate_resolved_local_packages(repo_root, &metadata)
        }
        ContributorMetadata::Unresolved(error) => {
            require_lockfile(repo_root)?;
            Err(error)
        }
    }
}

/// The plain-data scope inventory behind lazy discovery: every workspace
/// crate's name and manifest path, plus the workspace aggregate's name, or
/// `None` when the workspace has no crates. Manifest parsing only — no
/// Cargo, rustc, or `which` subprocess — and no facts beyond scope identity,
/// which full discovery owns.
type WorkspaceScopeInventory = (Vec<(String, AbsoluteSystemPathBuf)>, String);

fn package_scope_inventory(
    repo_root: &AbsoluteSystemPath,
) -> Result<Option<WorkspaceScopeInventory>, Error> {
    let workspace = discover_crates_from_manifests(repo_root)?;
    if workspace.crates.is_empty() {
        return Ok(None);
    }
    // Mirrors full discovery: a workspace with crates must be named so the
    // aggregate scope has an identity.
    let aggregate = workspace.name.ok_or(Error::MissingWorkspaceName)?;
    let members = workspace
        .crates
        .into_iter()
        .map(|cargo_crate| (cargo_crate.name, cargo_crate.manifest_path))
        .collect();
    Ok(Some((members, aggregate)))
}

fn static_cargo_configs(
    repo_root: &AbsoluteSystemPath,
    manifest: &AbsoluteSystemPath,
) -> Vec<AbsoluteSystemPathBuf> {
    let mut result = Vec::new();
    let mut directory = manifest.parent();
    while let Some(path) = directory {
        if !repo_root.contains(path) {
            break;
        }
        for file in [".cargo/config", ".cargo/config.toml"] {
            result.push(AbsoluteSystemPathBuf::from_unknown(path, file));
        }
        directory = path.parent();
    }
    result
}

fn static_package_dependencies(
    repo_root: &AbsoluteSystemPath,
) -> Result<Vec<crate::static_dependencies::StaticPackageDependencies>, Error> {
    let workspace = discover_crates_from_manifests(repo_root)?;
    if workspace.crates.is_empty() {
        return Ok(Vec::new());
    }
    let root = static_manifest_document(&repo_root.join_component(CARGO_TOML))?;
    let inherited = static_workspace_dependency_paths(&root);
    let mut unresolved = root.get("patch").is_some() || root.get("replace").is_some();
    let mut invalidation_paths = Vec::new();
    for path in [
        CARGO_TOML,
        CARGO_LOCK,
        ".cargo/config",
        ".cargo/config.toml",
        "rust-toolchain",
        "rust-toolchain.toml",
    ] {
        invalidation_paths.push(AbsoluteSystemPathBuf::from_unknown(repo_root, path));
    }
    let configs = workspace
        .crates
        .iter()
        .flat_map(|package| static_cargo_configs(repo_root, &package.manifest_path))
        .collect::<BTreeSet<_>>();
    for path in configs {
        if path.as_std_path().is_symlink() {
            unresolved = true;
            continue;
        }
        if path.exists() {
            let config = static_manifest_document(&path)?;
            unresolved |= ["paths", "source", "patch", "replace"]
                .iter()
                .any(|key| config.get(key).is_some());
        }
    }
    let directories = workspace
        .crates
        .iter()
        .filter_map(|package| package.manifest_path.parent())
        .map(|path| path.as_std_path().to_path_buf())
        .collect::<HashSet<_>>();
    workspace
        .crates
        .into_iter()
        .map(|package| {
            let document = static_manifest_document(&package.manifest_path)?;
            let mut package_inputs = invalidation_paths.clone();
            package_inputs.extend(static_cargo_configs(repo_root, &package.manifest_path));
            let unknown_path = static_manifest_dependencies(
                &document,
                &package.manifest_path,
                repo_root,
                &inherited,
            )
            .iter()
            .filter_map(|dependency| dependency.path.as_deref())
            .any(|path| {
                metadata_path(path).is_none_or(|path| !directories.contains(path.as_std_path()))
            });
            Ok(crate::static_dependencies::StaticPackageDependencies {
                package: package.name,
                dependencies: package
                    .relationships
                    .iter()
                    .filter_map(|relationship| match relationship.target() {
                        crate::relationships::RelationshipTarget::Internal(name) => {
                            Some(name.clone())
                        }
                        _ => None,
                    })
                    .collect(),
                invalidation_paths: package_inputs,
                invalidation_file_names: vec![CARGO_TOML.to_string()],
                unresolved: unresolved || unknown_path,
            })
        })
        .collect()
}

/// Cargo's comparison of a changed `Cargo.lock` against the resolution this
/// generation was built from.
#[derive(Debug)]
pub struct CargoResolutionDiff;

impl ResolutionDiff for CargoResolutionDiff {
    fn domain(&self) -> &ExternalResolutionDomainId {
        &RESOLUTION_DOMAIN
    }

    fn resolution_file(&self) -> &str {
        CARGO_LOCK
    }

    /// The compiler identity is left out of both sides: rustc detection
    /// supplies it rather than `Cargo.lock`, so it cannot differ between two
    /// lockfiles.
    fn changed_packages(
        &self,
        context: &ResolutionDiffContext<'_>,
        previous_contents: &[u8],
    ) -> Result<Vec<PackageResolutionChange>, ChangedPackagesError> {
        let previous = std::str::from_utf8(previous_contents)
            .map_err(|_| ChangedPackagesError::NonUtf8Lockfile)?;
        let current = context
            .root()
            .join_component(CARGO_LOCK)
            .read_to_string()
            .map_err(|source| crate::package_manager::Error::Io {
                operation: "changed_packages",
                source,
            })?;
        let domain = context
            .domain()
            .ok_or(ChangedPackagesError::ResolutionUnavailable)?;
        // A domain resolved without the lockfile has no closures to compare
        // against.
        if !matches!(
            domain.data(),
            ExternalResolutionData::Resolved {
                completeness: ResolutionCompleteness::Complete,
                ..
            }
        ) {
            return Err(ChangedPackagesError::ResolutionUnavailable);
        }
        let (crates, aggregates): (Vec<String>, Vec<String>) = domain
            .members()
            .iter()
            .cloned()
            .partition(|member| !context.is_aggregate(member));

        fn to_identities<'a>(
            packages: impl IntoIterator<Item = &'a turborepo_lockfiles::Package>,
        ) -> Vec<ExternalPackageIdentity> {
            packages
                .into_iter()
                .map(|package| {
                    ExternalPackageIdentity::new(package.key.clone(), package.version.clone())
                })
                .collect()
        }
        let resolve = |contents: &str| -> Result<ExternalResolutionData, ChangedPackagesError> {
            let closures = turborepo_lockfiles::cargo_external_closures(contents, &crates)?;
            let workspace_identities = to_identities(closures.values().flatten());
            let mut packages = closures
                .iter()
                .map(|(name, closure)| PackageResolution::new(name.clone(), to_identities(closure)))
                .chain(aggregates.iter().map(|name| {
                    PackageResolution::new(name.clone(), workspace_identities.iter().cloned())
                }))
                .collect::<Vec<_>>();
            packages.sort_by(|a, b| a.package().cmp(b.package()));
            Ok(ExternalResolutionData::Resolved {
                completeness: ResolutionCompleteness::Complete,
                packages,
            })
        };
        let changes = compare_resolution_data(
            &resolve(&current)?,
            &resolve(previous)?,
            false,
            ROOT_PKG_NAME,
        )
        .map_err(|_| ChangedPackagesError::ResolutionUnavailable)?;
        let ExternalResolutionChanges::Packages(changes) = changes else {
            return Err(ChangedPackagesError::ResolutionUnavailable);
        };
        Ok(changes)
    }
}

impl RepositoryContributor for CargoContributor {
    fn discover_static_dependencies(&self) -> toolchain::DiscoverStaticDependenciesFuture<'_> {
        Box::pin(async move {
            turborepo_rayon_compat::block_in_place(|| static_package_dependencies(&self.repo_root))
                .map(Some)
                .map_err(|error| toolchain::Error::Failed(Box::new(error)))
        })
    }

    fn id(&self) -> ToolchainId {
        ToolchainId::RUST
    }

    /// Starts only the locked `cargo metadata` attempt. Core calls this only
    /// after [`Self::discover_package_scopes`] found named workspace crates,
    /// so Cargo eligibility is established statically before any subprocess
    /// starts. The `rustc` probes stay in `discover_packages`, after the
    /// checks that consume this metadata, exactly as without a prefetch.
    fn prefetch_packages(&self) {
        if !self.resolve_external_dependencies {
            return;
        }
        let mut slot = self
            .prefetched
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if slot.is_some() {
            return;
        }
        let repo_root = self.repo_root.clone();
        let probe_env = self.probe_env.clone();
        // Failing to spawn leaves the slot empty; discovery then runs inline.
        *slot = std::thread::Builder::new()
            .name("cargo-metadata-prefetch".to_string())
            .spawn(move || {
                let _span = tracing::info_span!("cargo_metadata_prefetch").entered();
                probe_locked_metadata(&repo_root, &probe_env)
            })
            .ok();
    }

    #[expect(clippy::expect_used, reason = "CARGO_TOML is a validated static path")]
    fn discover_packages(&self) -> DiscoverPackagesFuture<'_> {
        Box::pin(async move {
            // Discovery spawns `cargo metadata` synchronously, so keep it off
            // the async runtime like the JavaScript manifest-parsing path.
            let (workspace, metadata) = turborepo_rayon_compat::block_in_place(|| {
                if self.resolve_external_dependencies {
                    let probe = match self.take_prefetched() {
                        Some(prefetched) => prefetched
                            .join()
                            .unwrap_or_else(|panic| std::panic::resume_unwind(panic)),
                        None => probe_locked_metadata(&self.repo_root, &self.probe_env),
                    };
                    discover_contributor_workspace(&self.repo_root, probe, &self.probe_env)
                } else {
                    discover_crates_with_env(&self.repo_root, &self.probe_env)
                        .map(|workspace| (workspace, ContributorMetadata::Absent))
                }
            })
            .map_err(|err| toolchain::Error::Failed(Box::new(err)))?;
            let workspace_roots = self
                .repo_root
                .join_component(CARGO_TOML)
                .exists()
                .then(|| WorkspaceRoot::new("cargo", self.repo_root.clone()))
                .into_iter()
                .collect();
            let target_directory = workspace.target_directory.clone();
            let internal_relationships_resolved = workspace.internal_relationships_resolved;
            let crates = workspace.crates;

            if crates.is_empty() {
                if workspace.has_packages {
                    turborepo_rayon_compat::block_in_place(|| {
                        validate_contributor_metadata(&self.repo_root, metadata)
                    })
                    .map_err(|err| toolchain::Error::Failed(Box::new(err)))?;
                }
                return Ok(DiscoveredPackages::new(Vec::new(), workspace_roots));
            }

            // Using Turborepo with Rust requires naming the workspace: the
            // synthetic workspace package is a real package (task keys,
            // filters), and every package must have a name. Only enforced
            // when there are crates to host — a memberless manifest doesn't
            // demand a name for nothing.
            let workspace_name = workspace
                .name
                .ok_or_else(|| toolchain::Error::Failed(Box::new(Error::MissingWorkspaceName)))?;

            let change_observation =
                cargo_change_observation(&self.repo_root, target_directory.as_deref());
            // Exact lockfile resolution is optional for graph construction.
            // When it fails, retain Cargo's lockfile-independent `--no-deps`
            // package graph and let the generic resolution-domain fallback
            // hash manifests plus raw Cargo.lock bytes conservatively.
            let all_names: Vec<String> = crates.iter().map(|c| c.name.clone()).collect();
            let resolution_result = turborepo_rayon_compat::block_in_place(|| {
                let lockfile = metadata
                    .lockfile()
                    .map(str::to_string)
                    .or_else(|| read_lockfile(&self.repo_root).ok());
                validate_contributor_metadata(&self.repo_root, metadata)?;
                let lockfile = lockfile.ok_or(Error::MissingLockfile)?;
                let closures = external_closures_from_lockfile(&lockfile, &all_names)?;
                Ok::<_, Error>((lockfile, closures))
            });
            let (lockfile, closures, resolution_incomplete) = match resolution_result {
                Ok((lockfile, closures)) => (Ok(lockfile), closures, None),
                Err(error) => {
                    if !error.supports_lockfile_fallback() {
                        return Err(toolchain::Error::Failed(Box::new(error)));
                    }
                    let message = error.to_string();
                    tracing::warn!(
                        "Unable to resolve Cargo.lock; using conservative Cargo task hashing. Run                          `cargo generate-lockfile` or `cargo update` and commit Cargo.lock to restore                          dependency-aware caching: {}",
                        message
                    );
                    (
                        Err(message.clone()),
                        turborepo_lockfiles::CargoExternalClosures::default(),
                        Some(crate::external_resolution::ResolutionIncompleteReason::new(
                            "cargo-lockfile-unavailable",
                            message,
                        )),
                    )
                }
            };
            let prune_domain = CargoPruneKnowledge::discover(
                &self.repo_root,
                &crates,
                lockfile.clone(),
                self.probe_env.clone(),
            )
            .map_err(|error| toolchain::Error::Failed(Box::new(error)))?;

            let compiler_identity = turborepo_rayon_compat::block_in_place(|| {
                rustc_info(&self.repo_root, &self.probe_env)
            });
            if let Err(reason) = &compiler_identity {
                tracing::warn!(
                    "Cargo task caching is disabled because Turborepo could not identify the Rust \
                     compiler: {reason}"
                );
            }
            let compiler_identity = compiler_identity.ok();
            let compiler_identified = compiler_identity.is_some();
            let rustc = compiler_identity.as_ref().map(|(identity, _)| identity);
            let host_target = compiler_identity
                .as_ref()
                .map(|(_, host_target)| host_target.clone());
            let mut supported_targets = if compiler_identified {
                rustc_supported_targets(&self.repo_root, &self.probe_env)
            } else {
                HashSet::new()
            };
            if let Some(host_target) = &host_target {
                supported_targets.insert(host_target.clone());
            }
            let workspace_contract_details = target_directory.map(|target_directory| {
                let startup_environment = CargoHomeEnvironment::from_probe_env(&self.probe_env);
                let config = cargo_config_influence(&self.repo_root, &startup_environment);
                CargoWorkspaceDetails {
                    target_directory,
                    host_target,
                    supported_targets,
                    compiler_identified,
                    repository_config_alters_output_layout: config.repository_alters_output_layout,
                    repository_config_untracked: config.repository_config_untracked,
                    external_config_present: config.external_present,
                    manifest_alters_profile_dirs: manifest_alters_profile_dirs(&self.repo_root),
                    internal_relationships_resolved,
                }
            });
            let resolution_identities = ResolutionIdentities::new(&closures.packages, rustc);
            // The workspace aggregate's closure is the union of its crates'.
            let mut in_workspace_closure = vec![false; closures.packages.len()];
            for &idx in closures.closures.values().flatten() {
                in_workspace_closure[idx] = true;
            }
            let workspace_closure: Vec<usize> = in_workspace_closure
                .iter()
                .enumerate()
                .filter_map(|(idx, &included)| included.then_some(idx))
                .collect();
            let mut closures = closures.closures;

            let fallback_inputs = std::iter::once(
                AnchoredSystemPathBuf::try_from(CARGO_TOML).expect("static path is valid"),
            )
            .chain(crates.iter().filter_map(|cargo_crate| {
                AnchoredSystemPathBuf::new(&self.repo_root, &cargo_crate.manifest_path).ok()
            }))
            .collect::<Vec<_>>();
            let mut packages = Vec::with_capacity(crates.len() + 1);
            let mut resolutions = Vec::with_capacity(crates.len() + 1);
            let mut crate_names = Vec::with_capacity(crates.len());
            for cargo_crate in crates {
                let relationships = cargo_crate.relationships.clone();
                let kind = if cargo_crate.is_entrypoint() {
                    CargoPackageKind::Entrypoint
                } else {
                    CargoPackageKind::Library
                };
                let details = CargoPackageDetails {
                    kind,
                    deliverables: cargo_crate.deliverables,
                    manifest_alters_output_layout: cargo_crate.manifest_alters_output_layout,
                };
                let native_tasks = native_tasks_for_package(&details, &cargo_crate.name);
                let task_contract = CargoTaskContract::new(
                    self.repo_root.clone(),
                    details.clone(),
                    workspace_contract_details.clone(),
                );
                resolutions.push(resolution_identities.resolution(
                    cargo_crate.name.clone(),
                    closures.remove(&cargo_crate.name).unwrap_or_default(),
                ));
                crate_names.push(cargo_crate.name.clone());
                packages.push(
                    DiscoveredPackage::package(
                        Some(cargo_crate.name.clone()),
                        cargo_crate.manifest_path,
                    )
                    .with_native_relationships(relationships)
                    .with_native_tasks(native_tasks)
                    .with_task_contract(task_contract.into_scope_contract()),
                );
            }

            // The workspace aggregate, anchored at the root
            // Cargo.toml and named by the user via `[workspace.metadata]
            // name`. It depends on every crate so `--affected` and
            // dependent-filters propagate crate changes to it.
            if !crate_names.is_empty() {
                let workspace_package_details = CargoPackageDetails {
                    kind: CargoPackageKind::Workspace,
                    deliverables: Vec::new(),
                    manifest_alters_output_layout: false,
                };
                let workspace_native_tasks =
                    native_tasks_for_package(&workspace_package_details, &workspace_name);
                let mut task_contract = CargoTaskContract::new(
                    self.repo_root.clone(),
                    workspace_package_details.clone(),
                    workspace_contract_details.clone(),
                );
                task_contract.members = Some(Arc::new(workspace.member_ids));
                crate_names.sort();
                let relationships = crate_names
                    .into_iter()
                    .map(|name| Relationship::internal(name, DependencyKind::Production))
                    .collect();
                resolutions.push(
                    resolution_identities.resolution(workspace_name.clone(), workspace_closure),
                );
                packages.push(
                    DiscoveredPackage::aggregate(
                        workspace_name,
                        self.repo_root.join_component(CARGO_TOML),
                    )
                    .with_native_relationships(relationships)
                    .with_native_tasks(workspace_native_tasks)
                    .with_task_contract(task_contract.into_scope_contract()),
                );
            }

            let members = resolutions
                .iter()
                .map(|resolution| resolution.package().to_string())
                .collect::<Vec<_>>();
            let resolution = ExternalResolutionDomain::new(
                RESOLUTION_DOMAIN.clone(),
                ToolchainId::RUST,
                AnchoredSystemPathBuf::default(),
                members,
                [AnchoredSystemPathBuf::try_from(CARGO_LOCK)
                    .map_err(Error::from)
                    .map_err(|error| toolchain::Error::Failed(Box::new(error)))?],
                ExternalResolutionData::Resolved {
                    completeness: resolution_incomplete.map_or(
                        ResolutionCompleteness::Complete,
                        ResolutionCompleteness::Partial,
                    ),
                    packages: resolutions,
                },
            )
            .with_fallback_inputs(fallback_inputs);
            Ok(DiscoveredPackages::new(packages, workspace_roots)
                .with_external_resolution(resolution)
                .with_change_observation(change_observation)
                .with_prune_domain(Arc::new(prune_domain)))
        })
    }

    /// The cheap scope inventory for lazy discovery: every workspace crate's
    /// name and manifest path, plus the workspace aggregate scope, without
    /// invoking Cargo, rustc, `which`, or any other process. Scope identities
    /// match [`RepositoryContributor::discover_packages`] exactly; facts
    /// beyond identity — tasks, relationships, external resolution, hashing,
    /// and prune — stay with full discovery, which remains authoritative.
    fn discover_package_scopes(&self) -> DiscoverPackageScopesFuture<'_> {
        Box::pin(async move {
            let inventory =
                turborepo_rayon_compat::block_in_place(|| package_scope_inventory(&self.repo_root))
                    .map_err(|error| toolchain::Error::Failed(Box::new(error)))?;
            let workspace_roots = self.workspace_roots();
            let Some((members, aggregate)) = inventory else {
                return Ok(DiscoveredPackageScopes::new(Vec::new(), workspace_roots));
            };
            let mut scopes = members
                .into_iter()
                .map(|(name, manifest_path)| DiscoveredPackageScope::new(Some(name), manifest_path))
                .collect::<Vec<_>>();
            scopes.push(
                DiscoveredPackageScope::new(
                    Some(aggregate),
                    self.repo_root.join_component(CARGO_TOML),
                )
                .into_aggregate(),
            );
            Ok(DiscoveredPackageScopes::new(scopes, workspace_roots))
        })
    }
}

/// The Cargo default build directory, relative to the repo root.
pub const TARGET_DIR: &str = "target";

/// Whether `name` is a valid Cargo crate name for our purposes. Cargo itself
/// enforces this for published crates; local manifests are looser, so guard
/// against names that would break downstream task identifiers.
pub fn is_valid_crate_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// A deliverable artifact an entrypoint crate produces: the target name plus
/// the artifact flavor, which determines the file names Cargo writes to the
/// target directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Deliverable {
    /// The target name as reported by `cargo metadata`. Bin targets keep
    /// their manifest spelling; lib-flavored targets are already
    /// snake_cased, matching the artifact file name.
    pub name: String,
    pub kind: DeliverableKind,
}

/// The artifact flavor of a [`Deliverable`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliverableKind {
    /// An executable: `<name>` / `<name>.exe`.
    Bin,
    /// A C-compatible dynamic library: `lib<name>.so` / `lib<name>.dylib` /
    /// `<name>.dll`.
    Cdylib,
    /// A C-compatible static archive: `lib<name>.a` / `<name>.lib`.
    Staticlib,
}

/// A single Rust crate discovered within a Cargo workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CargoCrate {
    /// The crate's package name (from `[package].name`).
    pub name: String,
    /// Absolute path to the crate's `Cargo.toml`.
    pub manifest_path: AbsoluteSystemPathBuf,
    /// Direct relationships to other workspace crates, resolved by Cargo.
    /// Development edges that would make task ordering cyclic remain as
    /// hash/affectedness inputs without participating in ordering.
    pub relationships: Vec<Relationship>,
    /// The crate's deliverable targets. Non-empty exactly when the crate is
    /// an entrypoint (has `bin`/`cdylib`/`staticlib` targets).
    pub deliverables: Vec<Deliverable>,
    pub manifest_alters_output_layout: bool,
}

impl CargoCrate {
    /// Whether this crate is an entrypoint: it produces deliverable
    /// artifacts.
    pub fn is_entrypoint(&self) -> bool {
        !self.deliverables.is_empty()
    }
}

/// The result of Cargo workspace discovery: the member crates plus the
/// user-declared workspace name.
#[derive(Debug)]
pub struct DiscoveredWorkspace {
    member_ids: HashMap<String, String>,
    /// Whether internal crate relationships were read from Cargo's resolved
    /// package graph rather than from declared manifest paths.
    pub(crate) internal_relationships_resolved: bool,
    /// The workspace's name from `[workspace.metadata] name`, validated
    /// against the crate set when present. Not required at this layer —
    /// it only becomes mandatory when the workspace package is actually
    /// synthesized (see [`RepositoryContributor::discover_packages`]), so
    /// manifests without members don't demand a name for nothing.
    pub name: Option<String>,
    pub crates: Vec<CargoCrate>,
    /// Whether Cargo reported any workspace packages before Turborepo's
    /// repository-boundary filtering. A workspace with packages that all get
    /// filtered must still run full validation rather than be mistaken for a
    /// memberless virtual workspace.
    pub has_packages: bool,
    pub target_directory: Option<AbsoluteSystemPathBuf>,
}

fn manifest_alters_profile_dirs(repo_root: &AbsoluteSystemPath) -> bool {
    let Ok(contents) = repo_root.join_component(CARGO_TOML).read_to_string() else {
        return true;
    };
    let Ok(manifest) = contents.parse::<toml_edit::DocumentMut>() else {
        return true;
    };
    manifest
        .get("profile")
        .and_then(toml_edit::Item::as_table_like)
        .is_some_and(|profiles| {
            profiles
                .iter()
                .any(|(_, profile)| profile.get("dir-name").is_some())
        })
}

#[derive(Debug, Default)]
struct CargoConfigInfluence {
    repository_alters_output_layout: bool,
    repository_config_untracked: bool,
    external_present: bool,
}

fn path_contains_symlink(repo_root: &AbsoluteSystemPath, path: &std::path::Path) -> bool {
    let Ok(relative) = path.strip_prefix(repo_root.as_std_path()) else {
        return true;
    };
    let mut current = repo_root.as_std_path().to_path_buf();
    if std::fs::symlink_metadata(&current)
        .map_or(true, |metadata| metadata.file_type().is_symlink())
    {
        return true;
    }
    for component in relative.components() {
        current.push(component);
        if std::fs::symlink_metadata(&current)
            .map_or(true, |metadata| metadata.file_type().is_symlink())
        {
            return true;
        }
    }
    false
}

fn config_alters_output_layout(
    repo_root: &AbsoluteSystemPath,
    path: &std::path::Path,
) -> Option<(bool, bool)> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => return None,
        Err(_) => return Some((true, true)),
    }
    let has_symlink = path_contains_symlink(repo_root, path);
    let contained = dunce::canonicalize(repo_root.as_std_path())
        .ok()
        .zip(dunce::canonicalize(path).ok())
        .is_some_and(|(root, config)| config.starts_with(root));
    if !contained {
        return Some((true, true));
    }
    let contents = match std::fs::read_to_string(path) {
        Ok(contents) => contents,
        Err(_) => return Some((true, has_symlink)),
    };
    let config = match contents.parse::<toml_edit::DocumentMut>() {
        Ok(config) => config,
        Err(_) => return Some((true, has_symlink)),
    };
    let build = config.get("build");
    // Cargo metadata reports the effective target-dir as an absolute path, so
    // that key is resolved separately with repository containment checks.
    let profile_dir_name = config
        .get("profile")
        .and_then(toml_edit::Item::as_table_like)
        .is_some_and(|profiles| {
            profiles
                .iter()
                .any(|(_, profile)| profile.get("dir-name").is_some())
        });
    let includes = config.get("include").is_some();
    Some((
        build.is_some_and(|build| {
            ["target", "rustc", "artifact-dir"]
                .iter()
                .any(|key| build.get(key).is_some())
        }) || profile_dir_name
            || includes,
        has_symlink || includes,
    ))
}

#[derive(Debug, Default)]
struct CargoHomeEnvironment {
    cargo_home: Option<std::ffi::OsString>,
    user_profile: Option<std::ffi::OsString>,
    home: Option<std::ffi::OsString>,
}

impl CargoHomeEnvironment {
    fn from_probe_env(probe_env: &ProbeEnv) -> Self {
        // `var_os` preserves non-UTF-8 values and follows Windows' case-insensitive
        // lookup, while letting managed activation override `CARGO_HOME`.
        Self {
            cargo_home: probe_env.var_os("CARGO_HOME"),
            user_profile: probe_env.var_os("USERPROFILE"),
            home: probe_env.var_os("HOME"),
        }
    }
}

fn cargo_home_candidates(
    repo_root: &AbsoluteSystemPath,
    environment: &CargoHomeEnvironment,
    windows: bool,
) -> Vec<std::path::PathBuf> {
    if let Some(cargo_home) = environment.cargo_home.as_deref() {
        let cargo_home = std::path::Path::new(cargo_home);
        return vec![if cargo_home.is_absolute() {
            cargo_home.to_path_buf()
        } else {
            repo_root.as_std_path().join(cargo_home)
        }];
    }

    let mut candidates = Vec::new();
    if windows && let Some(user_profile) = environment.user_profile.as_deref() {
        candidates.push(std::path::Path::new(user_profile).join(".cargo"));
    }
    if let Some(home) = environment.home.as_deref() {
        let home = std::path::Path::new(home).join(".cargo");
        if !candidates.contains(&home) {
            candidates.push(home);
        }
    }
    candidates
}

fn cargo_config_influence(
    repo_root: &AbsoluteSystemPath,
    environment: &CargoHomeEnvironment,
) -> CargoConfigInfluence {
    let repository_cargo = repo_root.as_std_path().join(".cargo");
    let mut influence = CargoConfigInfluence::default();
    for name in ["config.toml", "config"] {
        if let Some((alters_output_layout, untracked)) =
            config_alters_output_layout(repo_root, &repository_cargo.join(name))
        {
            influence.repository_alters_output_layout |= alters_output_layout;
            influence.repository_config_untracked |= untracked;
        }
    }

    let ancestor_cargo_homes = repo_root
        .as_std_path()
        .ancestors()
        .skip(1)
        .map(|ancestor| ancestor.join(".cargo"));
    let cargo_homes = cargo_home_candidates(repo_root, environment, cfg!(windows));
    for cargo_home in ancestor_cargo_homes.chain(cargo_homes) {
        if cargo_home == repository_cargo {
            continue;
        }
        for name in ["config.toml", "config"] {
            match std::fs::symlink_metadata(cargo_home.join(name)) {
                Ok(_) => influence.external_present = true,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(_) => influence.external_present = true,
            }
        }
    }
    influence
}

/// A path-valued dependency declaration read directly from Cargo.toml.
/// `path` retains its manifest spelling until it is resolved relative to the
/// declaration's owner (or the workspace root for `workspace = true`).
#[derive(Clone)]
struct StaticPathDependency {
    path: String,
    optional: bool,
}

fn static_manifest_document(
    manifest_path: &AbsoluteSystemPath,
) -> Result<toml_edit::DocumentMut, Error> {
    let contents = manifest_path
        .read_to_string_bounded(MAX_CONFIG_FILE_BYTES)
        .map_err(Error::WorkspaceFileRead)?;
    contents
        .parse()
        .map_err(|error| Error::ManifestParse(Box::new(error)))
}

fn static_string_array(table: &toml_edit::Table, key: &str) -> Vec<String> {
    table
        .get(key)
        .and_then(toml_edit::Item::as_array)
        .into_iter()
        .flatten()
        .filter_map(toml_edit::Value::as_str)
        .map(str::to_string)
        .collect()
}

fn static_path_dependency(item: &toml_edit::Item) -> Option<StaticPathDependency> {
    Some(StaticPathDependency {
        path: item.get("path")?.as_str()?.to_string(),
        optional: item
            .get("optional")
            .and_then(toml_edit::Item::as_bool)
            .unwrap_or(false),
    })
}

/// Collect the path-valued entries of `[workspace.dependencies]`, which Cargo
/// accepts as either a table or an inline table (`dependencies = { ... }`
/// inside `[workspace]`).
fn static_workspace_dependency_paths(
    document: &toml_edit::DocumentMut,
) -> HashMap<String, StaticPathDependency> {
    document
        .get("workspace")
        .and_then(toml_edit::Item::as_table_like)
        .and_then(|workspace| workspace.get("dependencies"))
        .and_then(toml_edit::Item::as_table_like)
        .into_iter()
        .flat_map(|table| table.iter())
        .filter_map(|(name, item)| {
            static_path_dependency(item).map(|path| (name.to_string(), path))
        })
        .collect()
}

fn static_workspace_metadata(document: &toml_edit::DocumentMut) -> serde_json::Value {
    let mut metadata = serde_json::Map::new();
    let name = document
        .get("workspace")
        .and_then(toml_edit::Item::as_table)
        .and_then(|workspace| workspace.get("metadata"))
        .and_then(toml_edit::Item::as_table)
        .and_then(|metadata| metadata.get("name"));
    if let Some(name) = name {
        // `workspace_name` owns the public validation/error behavior. Preserve
        // that it was present even when it was not a string.
        metadata.insert(
            "name".to_string(),
            name.as_str()
                .map(|name| serde_json::Value::String(name.to_string()))
                .unwrap_or(serde_json::Value::Null),
        );
    }
    serde_json::Value::Object(metadata)
}

/// Read one dependency table's entries. `TableLike` covers both the
/// `[dependencies]` table form and the inline `dependencies = { ... }` form;
/// iteration order is the manifest's own in both cases.
fn static_add_dependency_table(
    dependencies: &mut Vec<MetadataDependency>,
    table: &dyn toml_edit::TableLike,
    kind: Option<&str>,
    manifest_directory: &AbsoluteSystemPath,
    repo_root: &AbsoluteSystemPath,
    workspace_dependencies: &HashMap<String, StaticPathDependency>,
) {
    for (name, item) in table.iter() {
        let inherited = item
            .get("workspace")
            .and_then(toml_edit::Item::as_bool)
            .unwrap_or(false);
        let dependency = if inherited {
            workspace_dependencies.get(name).cloned()
        } else {
            static_path_dependency(item)
        };
        let Some(dependency) = dependency else {
            continue;
        };
        let base = if inherited {
            repo_root
        } else {
            manifest_directory
        };
        let optional = dependency.optional
            || item
                .get("optional")
                .and_then(toml_edit::Item::as_bool)
                .unwrap_or(false);
        dependencies.push(MetadataDependency {
            path: Some(AbsoluteSystemPathBuf::from_unknown(base, dependency.path).to_string()),
            kind: kind.map(str::to_string),
            optional,
        });
    }
}

/// Parse path dependencies from all normal and target-conditional Cargo
/// dependency tables. Cargo reports every conditional table in metadata; the
/// graph constructor keeps their relationship kinds while Cargo decides which
/// ones are active for a particular invocation. Every level — the root
/// dependency tables, the `target` table, each selector's view, and the
/// selector's dependency tables — may be spelled as a table or an inline
/// table, so all of them are read through `TableLike`.
fn static_manifest_dependencies(
    document: &toml_edit::DocumentMut,
    manifest_path: &AbsoluteSystemPath,
    repo_root: &AbsoluteSystemPath,
    workspace_dependencies: &HashMap<String, StaticPathDependency>,
) -> Vec<MetadataDependency> {
    let Some(manifest_directory) = manifest_path.parent() else {
        return Vec::new();
    };
    let mut dependencies = Vec::new();
    for (table_name, kind) in [
        ("dependencies", None),
        ("dev-dependencies", Some("dev")),
        ("build-dependencies", Some("build")),
    ] {
        if let Some(table) = document
            .get(table_name)
            .and_then(toml_edit::Item::as_table_like)
        {
            static_add_dependency_table(
                &mut dependencies,
                table,
                kind,
                manifest_directory,
                repo_root,
                workspace_dependencies,
            );
        }
    }
    if let Some(targets) = document
        .get("target")
        .and_then(toml_edit::Item::as_table_like)
    {
        for (_, target) in targets.iter() {
            let Some(target) = target.as_table_like() else {
                continue;
            };
            for (table_name, kind) in [
                ("dependencies", None),
                ("dev-dependencies", Some("dev")),
                ("build-dependencies", Some("build")),
            ] {
                if let Some(table) = target
                    .get(table_name)
                    .and_then(toml_edit::Item::as_table_like)
                {
                    static_add_dependency_table(
                        &mut dependencies,
                        table,
                        kind,
                        manifest_directory,
                        repo_root,
                        workspace_dependencies,
                    );
                }
            }
        }
    }
    dependencies
}

fn static_metadata_package(
    manifest_path: &AbsoluteSystemPath,
    repo_root: &AbsoluteSystemPath,
    workspace_dependencies: &HashMap<String, StaticPathDependency>,
) -> Result<Option<MetadataPackage>, Error> {
    let document = static_manifest_document(manifest_path)?;
    let Some(package) = document.get("package").and_then(toml_edit::Item::as_table) else {
        return Ok(None);
    };
    let Some(name) = package
        .get("name")
        .and_then(toml_edit::Item::as_str)
        .map(str::to_string)
    else {
        return Ok(None);
    };
    Ok(Some(MetadataPackage {
        // IDs only need to be unique and agree with `workspace_members` for
        // `workspace_from_metadata`; manifest paths are stable without Cargo.
        id: manifest_path.to_string(),
        name: name.clone(),
        source: None,
        manifest_path: manifest_path.to_string(),
        dependencies: static_manifest_dependencies(
            &document,
            manifest_path,
            repo_root,
            workspace_dependencies,
        ),
        // Targets — and the deliverables they imply — are full-discovery
        // facts; the scope inventory never reads them.
        targets: Vec::new(),
    }))
}

fn static_path_is_automatic_member(
    repo_root: &AbsoluteSystemPath,
    directory: &AbsoluteSystemPath,
    membership: &crate::workspaces::WorkspaceGlobs,
) -> Result<bool, Error> {
    if !repo_root.contains(directory) || !directory.join_component(CARGO_TOML).exists() {
        return Ok(false);
    }
    membership
        .target_is_workspace(repo_root, directory)
        .map_err(Error::ResolutionPath)
}

/// Construct Cargo's scope identities from manifests without invoking Cargo.
///
/// This backs [`package_scope_inventory`] for lazy discovery, which needs
/// only names, manifests, and the workspace aggregate. Membership mirrors
/// what `cargo metadata` resolves — member globs, excludes, the root crate,
/// and automatic path-dependency members (including workspace-inherited
/// paths and target-conditional tables) — and validation runs through the
/// same [`workspace_from_metadata`] path as native discovery. Everything
/// else — targets, deliverables, lockfile, compiler, configuration — stays
/// with full discovery, which remains authoritative.
fn discover_crates_from_manifests(
    repo_root: &AbsoluteSystemPath,
) -> Result<DiscoveredWorkspace, Error> {
    let root_manifest_path = repo_root.join_component(CARGO_TOML);
    if !root_manifest_path.exists() {
        return Ok(DiscoveredWorkspace {
            member_ids: HashMap::new(),
            internal_relationships_resolved: false,
            name: None,
            crates: Vec::new(),
            has_packages: false,
            target_directory: None,
        });
    }

    let root_document = static_manifest_document(&root_manifest_path)?;
    let workspace = root_document
        .get("workspace")
        .and_then(toml_edit::Item::as_table);
    let root_is_package = root_document
        .get("package")
        .and_then(toml_edit::Item::as_table)
        .is_some();
    if workspace.is_none() && !root_is_package {
        return Err(Error::NotAWorkspace);
    }

    let workspace_dependencies = static_workspace_dependency_paths(&root_document);
    let exclusions = workspace.map_or_else(Vec::new, |workspace| {
        static_string_array(workspace, "exclude")
    });
    let automatic_members =
        crate::workspaces::WorkspaceGlobs::new(vec!["**".to_string()], exclusions.clone())?;
    let mut pending = Vec::new();
    if let Some(workspace) = workspace {
        let members = static_string_array(workspace, "members");
        if !members.is_empty() {
            let globs = crate::workspaces::WorkspaceGlobs::new(members, exclusions)?;
            pending.extend(globs.get_manifests(repo_root, CARGO_TOML)?);
        }
    }
    if root_is_package {
        // Cargo makes a package in the workspace root a member even when it is
        // not repeated in `[workspace].members`.
        pending.push(root_manifest_path);
    }

    let mut seen = HashSet::new();
    let mut packages = Vec::new();
    let mut cursor = 0;
    while cursor < pending.len() {
        let manifest_path = pending[cursor].clone();
        cursor += 1;
        // Workspace globs and path dependencies can spell the same Windows
        // path with different separators. Compare native paths so those
        // representations resolve to one workspace member.
        if !seen.insert(manifest_path.as_std_path().to_path_buf()) {
            continue;
        }
        let Some(package) =
            static_metadata_package(&manifest_path, repo_root, &workspace_dependencies)?
        else {
            continue;
        };
        for dependency in &package.dependencies {
            let Some(directory) = dependency.path.as_deref().and_then(metadata_path) else {
                continue;
            };
            if static_path_is_automatic_member(repo_root, &directory, &automatic_members)? {
                pending.push(directory.join_component(CARGO_TOML));
            }
        }
        packages.push(package);
    }
    packages.sort_by(|left, right| left.manifest_path.cmp(&right.manifest_path));
    let workspace_members = packages.iter().map(|package| package.id.clone()).collect();
    let metadata = Metadata {
        packages,
        workspace_members,
        // The target directory is a full-discovery fact; the field is
        // required by `workspace_from_metadata` but never read by the
        // inventory.
        target_directory: repo_root.join_component(TARGET_DIR).to_string(),
        metadata: static_workspace_metadata(&root_document),
        resolve: None,
    };
    workspace_from_metadata(repo_root, &metadata)
}

/// Discover all Rust crates in the Cargo workspace rooted at `repo_root` by
/// invoking `cargo metadata --no-deps`.
///
/// Returns an empty workspace if `repo_root` has no `Cargo.toml`. A root
/// manifest that exists but that Cargo rejects is an error — the user opted
/// into Cargo support, so silently discovering nothing would be misleading.
/// `--no-deps` skips registry resolution, so no lockfile or network access
/// is required.
///
/// Crates whose manifests live outside the repository root, or whose names
/// are invalid, are skipped with a warning. A `[package]` in the root manifest
/// is modeled as a normal Cargo package anchored at the repository root.
pub fn discover_crates(repo_root: &AbsoluteSystemPath) -> Result<DiscoveredWorkspace, Error> {
    discover_crates_with_env(repo_root, &ProbeEnv::default())
}

fn discover_crates_with_env(
    repo_root: &AbsoluteSystemPath,
    probe_env: &ProbeEnv,
) -> Result<DiscoveredWorkspace, Error> {
    let root_manifest_path = repo_root.join_component(CARGO_TOML);
    if !root_manifest_path.exists() {
        return Ok(DiscoveredWorkspace {
            member_ids: HashMap::new(),
            internal_relationships_resolved: false,
            name: None,
            crates: Vec::new(),
            has_packages: false,
            target_directory: None,
        });
    }

    let output = probe_env
        .command("cargo", repo_root.as_std_path())
        .args([
            "metadata",
            "--format-version",
            "1",
            "--no-deps",
            "--manifest-path",
            root_manifest_path.as_str(),
        ])
        .current_dir(repo_root.as_std_path())
        .output()
        .map_err(Error::MetadataSpawn)?;
    if !output.status.success() {
        return Err(Error::Metadata {
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
        });
    }
    let metadata: Metadata = serde_json::from_slice(&output.stdout)?;

    workspace_from_metadata(repo_root, &metadata)
}

fn workspace_from_metadata(
    repo_root: &AbsoluteSystemPath,
    metadata: &Metadata,
) -> Result<DiscoveredWorkspace, Error> {
    let has_packages = !metadata.workspace_members.is_empty();
    let name = workspace_name(metadata)?;
    let target_directory = metadata_path(&metadata.target_directory);
    let packages: Vec<_> = metadata
        .packages
        .iter()
        .filter(|package| metadata.workspace_members.contains(&package.id))
        .cloned()
        .collect();
    let member_ids = packages
        .iter()
        .map(|p| (p.id.clone(), p.name.clone()))
        .collect();
    let (parsed, internal_relationships_resolved) =
        parse_members(repo_root, packages, metadata.resolve.as_ref());
    let crates = connect_crates(parsed);

    if let Some(name) = &name
        && let Some(collision) = crates.iter().find(|c| &c.name == name)
    {
        return Err(Error::WorkspaceNameCollision {
            name: name.clone(),
            dir: collision
                .manifest_path
                .parent()
                .map(|dir| dir.to_string())
                .unwrap_or_default(),
        });
    }

    Ok(DiscoveredWorkspace {
        member_ids,
        internal_relationships_resolved,
        name,
        crates,
        has_packages,
        target_directory,
    })
}

/// Extract and validate the user-declared workspace name from the
/// `[workspace.metadata]` table. The name becomes a package name — it
/// appears in task keys (`<name>#test`) and `--filter` expressions — so it
/// follows the same shape rules as crate names.
fn workspace_name(metadata: &Metadata) -> Result<Option<String>, Error> {
    let Some(value) = metadata.metadata.get("name") else {
        return Ok(None);
    };
    let Some(name) = value.as_str() else {
        return Err(Error::InvalidWorkspaceName {
            name: value.to_string(),
            reason: "must be a string".to_string(),
        });
    };
    if !is_valid_crate_name(name) {
        return Err(Error::InvalidWorkspaceName {
            name: name.to_string(),
            reason: "names may only contain alphanumeric characters, `-`, and `_`".to_string(),
        });
    }
    // Legal, but re-introduces exactly the toolchain-id/package-name
    // confusion user-chosen names exist to remove.
    if name == "rust" || name == "javascript" {
        tracing::warn!(
            "the Cargo workspace is named {name:?}, which is also a toolchain id; consider a more \
             distinctive name"
        );
    }
    Ok(Some(name.to_string()))
}

/// A workspace member parsed from `cargo metadata`, before dependency edges
/// are deduplicated and ordered.
struct ParsedCrate {
    name: String,
    manifest_path: AbsoluteSystemPathBuf,
    dependencies: Vec<ResolvedDep>,
    deliverables: Vec<Deliverable>,
    manifest_alters_output_layout: bool,
}

/// A dependency on another workspace member, resolved to that member's crate
/// name.
struct ResolvedDep {
    target: String,
    kind: DependencyKind,
}

/// Normalize a path reported by `cargo metadata` into an
/// [`AbsoluteSystemPathBuf`]. On Windows, Cargo reports canonicalized
/// dependency paths in verbatim form (`\\?\C:\...`) while manifest paths
/// stay plain — `dunce::simplified` strips the verbatim prefix so the two
/// families compare equal.
fn metadata_path(path: &str) -> Option<AbsoluteSystemPathBuf> {
    AbsoluteSystemPathBuf::new(
        dunce::simplified(std::path::Path::new(path))
            .to_str()?
            .to_owned(),
    )
    .ok()
}

fn manifest_alters_output_layout(manifest_path: &AbsoluteSystemPath) -> bool {
    let Ok(contents) = manifest_path.read_to_string() else {
        return true;
    };
    let Ok(manifest) = contents.parse::<toml_edit::DocumentMut>() else {
        return true;
    };
    let enables_per_package_target = manifest
        .get("cargo-features")
        .and_then(toml_edit::Item::as_array)
        .is_some_and(|features| {
            features
                .iter()
                .any(|feature| feature.as_str() == Some("per-package-target"))
        });
    let package_selects_target = manifest.get("package").is_some_and(|package| {
        package.get("default-target").is_some() || package.get("forced-target").is_some()
    });
    let target_renames_output = ["bin", "example", "test", "bench"]
        .iter()
        .filter_map(|kind| manifest.get(kind)?.as_array_of_tables())
        .flatten()
        .any(|target| target.contains_key("filename"));
    enables_per_package_target || package_selects_target || target_renames_output
}

fn parse_members(
    repo_root: &AbsoluteSystemPath,
    packages: Vec<MetadataPackage>,
    resolve: Option<&MetadataResolve>,
) -> (Vec<ParsedCrate>, bool) {
    let mut members = Vec::new();
    for package in packages {
        let Some(manifest_path) = metadata_path(&package.manifest_path) else {
            tracing::warn!(
                "skipping Cargo crate {}: non-absolute manifest path {}",
                package.name,
                package.manifest_path
            );
            continue;
        };
        if !repo_root.contains(&manifest_path) {
            tracing::warn!(
                "skipping Cargo crate {}: manifest {manifest_path} is outside the repository",
                package.name
            );
            continue;
        };
        if !is_valid_crate_name(&package.name) {
            tracing::warn!(
                "skipping Cargo manifest {manifest_path}: invalid crate name {:?}",
                package.name
            );
            continue;
        }
        members.push((package, manifest_path));
    }

    // Cargo's resolved graph names dependency targets by package ID. A
    // registry dependency redirected to a workspace member by a local
    // `[patch]` or `[replace]` has no declared `path`, so only the resolved
    // graph relates the two crates. Manifest-only discovery has no resolved
    // graph and falls back to declared path dependencies.
    let name_by_id: HashMap<&str, &str> = members
        .iter()
        .map(|(package, _)| (package.id.as_str(), package.name.as_str()))
        .collect();
    let name_by_dir: HashMap<&AbsoluteSystemPath, &str> = members
        .iter()
        .filter_map(|(package, manifest_path)| {
            Some((manifest_path.parent()?, package.name.as_str()))
        })
        .collect();
    let nodes_by_id: Option<HashMap<&str, &MetadataResolveNode>> = resolve.map(|resolve| {
        resolve
            .nodes
            .iter()
            .map(|node| (node.id.as_str(), node))
            .collect()
    });

    let mut relationships_resolved = resolve.is_some();
    let parsed = members
        .iter()
        .map(|(package, manifest_path)| {
            // A target's `kind` distinguishes real bins from tests/benches/
            // build scripts (which share the `bin` crate-type). A single lib
            // target can carry multiple flavors (`crate-type = ["lib",
            // "cdylib", "staticlib"]`), so each flavor becomes its own
            // deliverable.
            let deliverables: Vec<Deliverable> = package
                .targets
                .iter()
                .flat_map(|target| {
                    target.kind.iter().filter_map(|kind| {
                        let kind = match kind.as_str() {
                            "bin" => DeliverableKind::Bin,
                            "cdylib" => DeliverableKind::Cdylib,
                            "staticlib" => DeliverableKind::Staticlib,
                            _ => return None,
                        };
                        Some(Deliverable {
                            name: target.name.clone(),
                            kind,
                        })
                    })
                })
                .collect();

            let resolved_node = nodes_by_id
                .as_ref()
                .and_then(|nodes| nodes.get(package.id.as_str()).copied());
            let dependencies = match resolved_node {
                Some(node) => resolved_dependencies(node, &package.name, &name_by_id),
                None => {
                    relationships_resolved = false;
                    declared_dependencies(&package.dependencies, &name_by_dir)
                }
            };

            let manifest_alters_output_layout = manifest_alters_output_layout(manifest_path);
            ParsedCrate {
                name: package.name.clone(),
                manifest_path: manifest_path.clone(),
                dependencies,
                deliverables,
                manifest_alters_output_layout,
            }
        })
        .collect();
    (parsed, relationships_resolved)
}

/// Internal dependency edges from Cargo's resolved package graph. Edges to
/// packages outside the workspace are external dependencies, hashed through
/// the crate's lockfile closure instead.
fn resolved_dependencies(
    node: &MetadataResolveNode,
    member: &str,
    name_by_id: &HashMap<&str, &str>,
) -> Vec<ResolvedDep> {
    let mut dependencies = Vec::new();
    for dep in &node.deps {
        let Some(target) = name_by_id.get(dep.pkg.as_str()).copied() else {
            continue;
        };
        if target == member {
            continue;
        }
        if dep.dep_kinds.is_empty() {
            dependencies.push(ResolvedDep {
                target: target.to_string(),
                kind: DependencyKind::Production,
            });
            continue;
        }
        for dep_kind in &dep.dep_kinds {
            dependencies.push(ResolvedDep {
                target: target.to_string(),
                kind: if dep_kind.kind.as_deref() == Some("dev") {
                    DependencyKind::Development
                } else {
                    // Build and optional dependencies participate like normal
                    // ones; Cargo only resolves optional dependencies that
                    // the resolved feature set activates.
                    DependencyKind::Production
                },
            });
        }
    }
    dependencies
}

/// Internal dependency edges from declared manifest paths, for discovery
/// without a resolved package graph.
fn declared_dependencies(
    declared: &[MetadataDependency],
    name_by_dir: &HashMap<&AbsoluteSystemPath, &str>,
) -> Vec<ResolvedDep> {
    declared
        .iter()
        .filter_map(|dep| {
            let path = dep.path.as_deref()?;
            let dir = metadata_path(path)?;
            let target = name_by_dir.get(&*dir)?;
            Some(ResolvedDep {
                target: (*target).to_string(),
                kind: if dep.kind.as_deref() == Some("dev") {
                    DependencyKind::Development
                } else if dep.optional {
                    DependencyKind::Optional
                } else {
                    DependencyKind::Production
                },
            })
        })
        .collect()
}

/// Order workspace relationships and break dev-dependency cycles. Development
/// edges that would form a cycle remain compilation inputs but do not order
/// tasks, since Cargo permits dev-dependency cycles while the task graph is a
/// DAG.
fn connect_crates(parsed: Vec<ParsedCrate>) -> Vec<CargoCrate> {
    let member_names: HashSet<&str> = parsed
        .iter()
        .map(|parsed_crate| parsed_crate.name.as_str())
        .collect();

    let mut adjacency: HashMap<&str, BTreeSet<&str>> = HashMap::new();
    let mut relationships: HashMap<String, Vec<Relationship>> = HashMap::new();
    let mut dev_edges: Vec<(&str, &str, DependencyKind)> = Vec::new();
    for parsed_crate in &parsed {
        let from = parsed_crate.name.as_str();
        adjacency.entry(from).or_default();
        relationships.entry(from.to_string()).or_default();
        for dep in &parsed_crate.dependencies {
            let Some(to) = member_names.get(dep.target.as_str()).copied() else {
                // A dependency on a local crate outside the workspace.
                continue;
            };
            if to == from {
                continue;
            }
            if dep.kind == DependencyKind::Development {
                dev_edges.push((from, to, dep.kind));
            } else {
                adjacency.entry(from).or_default().insert(to);
                relationships
                    .entry(from.to_string())
                    .or_default()
                    .push(Relationship::internal(to, dep.kind));
            }
        }
    }
    // Deterministic order so the same dev edge always wins when a cycle must
    // be broken.
    dev_edges.sort_unstable_by(|left, right| (left.0, left.1).cmp(&(right.0, right.1)));
    dev_edges.dedup();
    for (from, to, kind) in dev_edges {
        if reaches(&adjacency, to, from) {
            tracing::debug!(
                "dropping dev-dependency edge {from} -> {to}: it would create a cycle in the \
                 package graph"
            );
            relationships
                .entry(from.to_string())
                .or_default()
                .push(Relationship::internal_input(to, kind));
        } else {
            adjacency.entry(from).or_default().insert(to);
            relationships
                .entry(from.to_string())
                .or_default()
                .push(Relationship::internal(to, kind));
        }
    }

    parsed
        .into_iter()
        .map(|parsed_crate| {
            let mut crate_relationships = relationships
                .remove(parsed_crate.name.as_str())
                .unwrap_or_default();
            crate_relationships
                .sort_by(|left, right| left.declaration_name().cmp(right.declaration_name()));
            crate_relationships.dedup();
            CargoCrate {
                relationships: crate_relationships,
                name: parsed_crate.name,
                manifest_path: parsed_crate.manifest_path,
                deliverables: parsed_crate.deliverables,
                manifest_alters_output_layout: parsed_crate.manifest_alters_output_layout,
            }
        })
        .collect()
}

/// Whether `target` is reachable from `start` in the current adjacency map.
fn reaches(adjacency: &HashMap<&str, BTreeSet<&str>>, start: &str, target: &str) -> bool {
    if start == target {
        return true;
    }
    let mut stack = vec![start];
    let mut visited = HashSet::new();
    while let Some(node) = stack.pop() {
        if !visited.insert(node) {
            continue;
        }
        if let Some(next) = adjacency.get(node) {
            for &dep in next {
                if dep == target {
                    return true;
                }
                stack.push(dep);
            }
        }
    }
    false
}

/// The subset of `cargo metadata` output used for discovery and validation.
#[derive(Debug, Deserialize)]
struct Metadata {
    packages: Vec<MetadataPackage>,
    workspace_members: HashSet<String>,
    target_directory: String,
    /// The `[workspace.metadata]` table, serialized as JSON. Carries the
    /// user-declared workspace name.
    #[serde(default)]
    metadata: serde_json::Value,
    /// Cargo's resolved package graph. Absent for `cargo metadata --no-deps`
    /// and for the manifest-only inventory.
    #[serde(default)]
    resolve: Option<MetadataResolve>,
}

/// Cargo's resolved package graph: one node per resolved package, whose edges
/// are the packages Cargo actually builds with, including registry
/// dependencies redirected to workspace members by a local patch.
#[derive(Debug, Deserialize)]
struct MetadataResolve {
    #[serde(default)]
    nodes: Vec<MetadataResolveNode>,
}

#[derive(Debug, Deserialize)]
struct MetadataResolveNode {
    id: String,
    /// Resolved dependencies with their dependency kinds. Cargo also emits
    /// `dependencies`, the same targets without kinds; only `deps` is read.
    #[serde(default)]
    deps: Vec<MetadataResolveDep>,
}

#[derive(Debug, Deserialize)]
struct MetadataResolveDep {
    /// Package ID of the resolved dependency.
    pkg: String,
    #[serde(default)]
    dep_kinds: Vec<MetadataResolveDependencyKind>,
}

#[derive(Debug, Deserialize)]
struct MetadataResolveDependencyKind {
    /// `null` for normal deps, `"dev"` or `"build"` otherwise.
    kind: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
struct MetadataPackage {
    id: String,
    name: String,
    source: Option<String>,
    manifest_path: String,
    #[serde(default)]
    dependencies: Vec<MetadataDependency>,
    #[serde(default)]
    targets: Vec<MetadataTarget>,
}

#[derive(Clone, Debug, Deserialize)]
struct MetadataDependency {
    /// Absolute path to the dependency's directory, present only for path
    /// dependencies.
    path: Option<String>,
    /// `null` for normal deps, `"dev"` or `"build"` otherwise.
    kind: Option<String>,
    #[serde(default)]
    optional: bool,
}

#[derive(Clone, Debug, Deserialize)]
struct MetadataTarget {
    name: String,
    kind: Vec<String>,
}

#[cfg(test)]
mod test {
    use turbopath::{AbsoluteSystemPathBuf, IntoUnix};

    use super::*;

    #[test]
    fn full_metadata_discovers_only_workspace_members() {
        let (_temp, root) = tempdir_root();
        let member_manifest = root.join_components(&["crates", "member", CARGO_TOML]);
        let metadata = Metadata {
            packages: vec![
                MetadataPackage {
                    id: "member 0.1.0 (path+file:///repo/crates/member)".to_string(),
                    name: "member".to_string(),
                    source: None,
                    manifest_path: member_manifest.to_string(),
                    dependencies: Vec::new(),
                    targets: Vec::new(),
                },
                MetadataPackage {
                    id: "registry 1.0.0 (registry+https://example.com/index)".to_string(),
                    name: "registry".to_string(),
                    source: Some("registry+https://example.com/index".to_string()),
                    manifest_path: "/registry/registry-1.0.0/Cargo.toml".to_string(),
                    dependencies: Vec::new(),
                    targets: Vec::new(),
                },
            ],
            workspace_members: HashSet::from([
                "member 0.1.0 (path+file:///repo/crates/member)".to_string()
            ]),
            target_directory: root.join_component("target").to_string(),
            metadata: serde_json::json!({ "name": "workspace" }),
            resolve: None,
        };

        let workspace = workspace_from_metadata(&root, &metadata).unwrap();
        assert!(workspace.has_packages);
        assert_eq!(workspace.crates.len(), 1);
        assert_eq!(workspace.crates[0].name, "member");
    }

    /// Cargo's metadata is a toolchain observation; graph interpretation is
    /// deterministic and can be tested without running cargo or the CLI.
    #[test]
    fn metadata_relationships_keep_cycle_closing_dev_inputs_without_task_cycles() {
        let (_temp, root) = tempdir_root();
        let crate_at = |name: &str, dependencies: Vec<(&str, DependencyKind)>| ParsedCrate {
            name: name.to_string(),
            manifest_path: root.join_components(&["crates", name, CARGO_TOML]),
            dependencies: dependencies
                .into_iter()
                .map(|(target, kind)| ResolvedDep {
                    target: target.to_string(),
                    kind,
                })
                .collect(),
            deliverables: Vec::new(),
            manifest_alters_output_layout: false,
        };
        let crates = connect_crates(vec![
            crate_at("app", vec![("lib", DependencyKind::Production)]),
            crate_at("lib", vec![("test-util", DependencyKind::Development)]),
            crate_at("test-util", vec![("lib", DependencyKind::Production)]),
        ]);
        let relation = |name: &str| {
            &crates
                .iter()
                .find(|item| item.name == name)
                .unwrap()
                .relationships
        };
        assert_eq!(
            relation("app"),
            &vec![Relationship::internal("lib", DependencyKind::Production)]
        );
        assert_eq!(
            relation("lib"),
            &vec![Relationship::internal_input(
                "test-util",
                DependencyKind::Development
            )]
        );
        assert_eq!(
            relation("test-util"),
            &vec![Relationship::internal("lib", DependencyKind::Production)]
        );
    }

    /// A registry dependency redirected to a workspace member by a local
    /// `[patch]` has no declared `path`: only Cargo's resolved graph relates
    /// the two crates.
    #[test]
    fn resolved_graph_relates_a_registry_dependency_patched_to_a_member() {
        let (_temp, root) = tempdir_root();
        let app_id = "path+file:///repo/crates/app#0.1.0".to_string();
        let lib_id = "path+file:///repo/crates/lib#0.1.0".to_string();
        let metadata = Metadata {
            packages: vec![
                MetadataPackage {
                    id: app_id.clone(),
                    name: "app".to_string(),
                    source: None,
                    manifest_path: root
                        .join_components(&["crates", "app", CARGO_TOML])
                        .to_string(),
                    dependencies: vec![MetadataDependency {
                        path: None,
                        kind: None,
                        optional: false,
                    }],
                    targets: Vec::new(),
                },
                MetadataPackage {
                    id: lib_id.clone(),
                    name: "lib".to_string(),
                    source: None,
                    manifest_path: root
                        .join_components(&["crates", "lib", CARGO_TOML])
                        .to_string(),
                    dependencies: Vec::new(),
                    targets: Vec::new(),
                },
            ],
            workspace_members: HashSet::from([app_id.clone(), lib_id.clone()]),
            target_directory: root.join_component("target").to_string(),
            metadata: serde_json::json!({ "name": "workspace" }),
            resolve: Some(MetadataResolve {
                nodes: vec![
                    MetadataResolveNode {
                        id: app_id,
                        deps: vec![MetadataResolveDep {
                            pkg: lib_id.clone(),
                            dep_kinds: vec![MetadataResolveDependencyKind { kind: None }],
                        }],
                    },
                    MetadataResolveNode {
                        id: lib_id,
                        deps: Vec::new(),
                    },
                ],
            }),
        };

        let workspace = workspace_from_metadata(&root, &metadata).unwrap();
        assert!(
            workspace.internal_relationships_resolved,
            "a resolved graph establishes local relationships"
        );
        let app = workspace
            .crates
            .iter()
            .find(|cargo_crate| cargo_crate.name == "app")
            .unwrap();
        assert_eq!(
            app.relationships,
            vec![Relationship::internal("lib", DependencyKind::Production)]
        );
    }

    /// Resolved edges keep their dependency kinds and drop packages outside
    /// the workspace, which the lockfile closure hashes instead.
    #[test]
    fn resolved_graph_preserves_dependency_kinds_and_skips_external_packages() {
        let (_temp, root) = tempdir_root();
        let app_id = "path+file:///repo/crates/app#0.1.0".to_string();
        let lib_id = "path+file:///repo/crates/lib#0.1.0".to_string();
        let test_util_id = "path+file:///repo/crates/test-util#0.1.0".to_string();
        let registry_id = "registry+https://github.com/rust-lang/crates.io-index#registry@1.0.0";
        let member = |id: &str, name: &str| MetadataPackage {
            id: id.to_string(),
            name: name.to_string(),
            source: None,
            manifest_path: root
                .join_components(&["crates", name, CARGO_TOML])
                .to_string(),
            dependencies: Vec::new(),
            targets: Vec::new(),
        };
        let metadata = Metadata {
            packages: vec![
                member(&app_id, "app"),
                member(&lib_id, "lib"),
                member(&test_util_id, "test-util"),
                MetadataPackage {
                    id: registry_id.to_string(),
                    name: "registry".to_string(),
                    source: Some(
                        "registry+https://github.com/rust-lang/crates.io-index".to_string(),
                    ),
                    manifest_path: "/registry/registry-1.0.0/Cargo.toml".to_string(),
                    dependencies: Vec::new(),
                    targets: Vec::new(),
                },
            ],
            workspace_members: HashSet::from([
                app_id.clone(),
                lib_id.clone(),
                test_util_id.clone(),
            ]),
            target_directory: root.join_component("target").to_string(),
            metadata: serde_json::json!({ "name": "workspace" }),
            resolve: Some(MetadataResolve {
                nodes: vec![
                    MetadataResolveNode {
                        id: app_id,
                        deps: vec![
                            MetadataResolveDep {
                                pkg: lib_id.clone(),
                                dep_kinds: vec![MetadataResolveDependencyKind { kind: None }],
                            },
                            MetadataResolveDep {
                                pkg: test_util_id.clone(),
                                dep_kinds: vec![MetadataResolveDependencyKind {
                                    kind: Some("dev".to_string()),
                                }],
                            },
                            MetadataResolveDep {
                                pkg: registry_id.to_string(),
                                dep_kinds: vec![MetadataResolveDependencyKind { kind: None }],
                            },
                        ],
                    },
                    MetadataResolveNode {
                        id: lib_id,
                        deps: Vec::new(),
                    },
                    MetadataResolveNode {
                        id: test_util_id,
                        deps: Vec::new(),
                    },
                ],
            }),
        };

        let workspace = workspace_from_metadata(&root, &metadata).unwrap();
        let app = workspace
            .crates
            .iter()
            .find(|cargo_crate| cargo_crate.name == "app")
            .unwrap();
        assert_eq!(
            app.relationships,
            vec![
                Relationship::internal("lib", DependencyKind::Production),
                Relationship::internal("test-util", DependencyKind::Development),
            ]
        );
    }

    /// Without a resolved graph, manifest-only discovery keeps declared path
    /// dependencies and reports the relationships as unresolved.
    #[test]
    fn unresolved_metadata_falls_back_to_declared_paths() {
        let (_temp, root) = tempdir_root();
        let app_manifest = root.join_components(&["crates", "app", CARGO_TOML]);
        let lib_manifest = root.join_components(&["crates", "lib", CARGO_TOML]);
        let metadata = Metadata {
            packages: vec![
                MetadataPackage {
                    id: "path+file:///repo/crates/app#0.1.0".to_string(),
                    name: "app".to_string(),
                    source: None,
                    manifest_path: app_manifest.to_string(),
                    dependencies: vec![MetadataDependency {
                        path: Some(root.join_components(&["crates", "lib"]).to_string()),
                        kind: None,
                        optional: false,
                    }],
                    targets: Vec::new(),
                },
                MetadataPackage {
                    id: "path+file:///repo/crates/lib#0.1.0".to_string(),
                    name: "lib".to_string(),
                    source: None,
                    manifest_path: lib_manifest.to_string(),
                    dependencies: Vec::new(),
                    targets: Vec::new(),
                },
            ],
            workspace_members: HashSet::from([
                "path+file:///repo/crates/app#0.1.0".to_string(),
                "path+file:///repo/crates/lib#0.1.0".to_string(),
            ]),
            target_directory: root.join_component("target").to_string(),
            metadata: serde_json::json!({ "name": "workspace" }),
            resolve: None,
        };

        let workspace = workspace_from_metadata(&root, &metadata).unwrap();
        assert!(!workspace.internal_relationships_resolved);
        let app = workspace
            .crates
            .iter()
            .find(|cargo_crate| cargo_crate.name == "app")
            .unwrap();
        assert_eq!(
            app.relationships,
            vec![Relationship::internal("lib", DependencyKind::Production)]
        );
    }

    /// A member missing from the resolved graph leaves local relationships
    /// unverified even when a graph was reported.
    #[test]
    fn member_missing_from_resolved_graph_is_unresolved() {
        let (_temp, root) = tempdir_root();
        let app_id = "path+file:///repo/crates/app#0.1.0".to_string();
        let lib_id = "path+file:///repo/crates/lib#0.1.0".to_string();
        let metadata = Metadata {
            packages: vec![
                MetadataPackage {
                    id: app_id.clone(),
                    name: "app".to_string(),
                    source: None,
                    manifest_path: root
                        .join_components(&["crates", "app", CARGO_TOML])
                        .to_string(),
                    dependencies: Vec::new(),
                    targets: Vec::new(),
                },
                MetadataPackage {
                    id: lib_id.clone(),
                    name: "lib".to_string(),
                    source: None,
                    manifest_path: root
                        .join_components(&["crates", "lib", CARGO_TOML])
                        .to_string(),
                    dependencies: Vec::new(),
                    targets: Vec::new(),
                },
            ],
            workspace_members: HashSet::from([app_id.clone(), lib_id.clone()]),
            target_directory: root.join_component("target").to_string(),
            metadata: serde_json::json!({ "name": "workspace" }),
            resolve: Some(MetadataResolve {
                nodes: vec![MetadataResolveNode {
                    id: app_id,
                    deps: Vec::new(),
                }],
            }),
        };

        let workspace = workspace_from_metadata(&root, &metadata).unwrap();
        assert!(!workspace.internal_relationships_resolved);
    }

    #[test]
    fn crates_register_scoped_tasks() {
        let details = |kind, deliverables| CargoPackageDetails {
            kind,
            deliverables,
            manifest_alters_output_layout: false,
        };
        let deliverable = |name: &str, kind| Deliverable {
            name: name.to_string(),
            kind,
        };
        let verification = ["test", "check", "lint", "format"];

        for entrypoint in [
            details(
                CargoPackageKind::Entrypoint,
                vec![deliverable("ffi", DeliverableKind::Cdylib)],
            ),
            details(
                CargoPackageKind::Entrypoint,
                vec![
                    deliverable("one", DeliverableKind::Bin),
                    deliverable("two", DeliverableKind::Bin),
                ],
            ),
        ] {
            let tasks = registered_tasks(&entrypoint);
            assert_eq!(
                tasks,
                ["build"]
                    .into_iter()
                    .chain(verification)
                    .collect::<Vec<_>>()
            );
        }

        let binary = details(
            CargoPackageKind::Entrypoint,
            vec![deliverable("app", DeliverableKind::Bin)],
        );
        assert_eq!(
            registered_tasks(&binary),
            ["build", "run", "dev"]
                .into_iter()
                .chain(verification)
                .collect::<Vec<_>>()
        );

        let library = details(CargoPackageKind::Library, Vec::new());
        assert_eq!(
            registered_tasks(&library),
            ["build"]
                .into_iter()
                .chain(verification)
                .collect::<Vec<_>>()
        );
    }

    fn tempdir_root() -> (tempfile::TempDir, AbsoluteSystemPathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        // dunce: `cargo metadata` reports plain (non-verbatim) paths on
        // Windows, so the fixture root must be plain too.
        let root = AbsoluteSystemPathBuf::new(
            dunce::canonicalize(tmp.path())
                .unwrap()
                .to_string_lossy()
                .to_string(),
        )
        .unwrap();
        (tmp, root)
    }

    fn write(root: &AbsoluteSystemPathBuf, rel: &[&str], contents: &str) {
        let path = root.join_components(rel);
        std::fs::create_dir_all(path.parent().unwrap().as_std_path()).unwrap();
        std::fs::write(path.as_std_path(), contents).unwrap();
    }

    fn generate_lockfile(root: &AbsoluteSystemPath) {
        let output = std::process::Command::new("cargo")
            .arg("generate-lockfile")
            .current_dir(root.as_std_path())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "failed to generate fixture lockfile: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn write_local_dependency_workspace(
        root: &AbsoluteSystemPathBuf,
        dependency_table: &str,
        exclude_local: bool,
    ) {
        let exclude = if exclude_local {
            "exclude = [\"crates/local\"]\n"
        } else {
            ""
        };
        write(
            root,
            &["Cargo.toml"],
            &format!("[workspace]\nmembers = [\"crates/app\"]\n{exclude}resolver = \"2\"\n"),
        );
        write(
            root,
            &["crates", "app", "Cargo.toml"],
            &format!(
                "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \
                 \"2021\"\n\n{dependency_table}"
            ),
        );
        write(root, &["crates", "app", "src", "main.rs"], "fn main() {}\n");
        write(
            root,
            &["crates", "local", "Cargo.toml"],
            "[package]\nname = \"local\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        write(root, &["crates", "local", "src", "lib.rs"], "");
        generate_lockfile(root);
    }

    /// Write a small workspace: `app` (bin) depends on `lib-a` (lib), plus a
    /// dev-dep cycle between `lib-a` and `lib-a-test-util`.
    fn write_fixture_workspace(root: &AbsoluteSystemPathBuf) {
        write(
            root,
            &["Cargo.toml"],
            "[workspace]\nmembers = [\"crates/*\"]\nresolver = \
             \"2\"\n\n[workspace.metadata]\nname = \"fixture-ws\"\n",
        );
        write(
            root,
            &["crates", "app", "Cargo.toml"],
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \
             \"2021\"\n\n[dependencies]\nlib-a = { path = \"../lib-a\" }\n",
        );
        write(root, &["crates", "app", "src", "main.rs"], "fn main() {}\n");
        write(
            root,
            &["crates", "lib-a", "Cargo.toml"],
            "[package]\nname = \"lib-a\"\nversion = \"0.1.0\"\nedition = \
             \"2021\"\n\n[dev-dependencies]\nlib-a-test-util = { path = \"../lib-a-test-util\" }\n",
        );
        write(root, &["crates", "lib-a", "src", "lib.rs"], "");
        write(
            root,
            &["crates", "lib-a-test-util", "Cargo.toml"],
            "[package]\nname = \"lib-a-test-util\"\nversion = \"0.1.0\"\nedition = \
             \"2021\"\n\n[dependencies]\nlib-a = { path = \"../lib-a\" }\n",
        );
        write(root, &["crates", "lib-a-test-util", "src", "lib.rs"], "");
        // The lockfile must match the manifests exactly: discovery validates
        // it with `cargo metadata --locked` before computing closures.
        write(
            root,
            &["Cargo.lock"],
            r#"version = 4

[[package]]
name = "app"
version = "0.1.0"
dependencies = ["lib-a"]

[[package]]
name = "lib-a"
version = "0.1.0"
dependencies = ["lib-a-test-util"]

[[package]]
name = "lib-a-test-util"
version = "0.1.0"
dependencies = ["lib-a"]
"#,
        );
    }

    #[test]
    fn test_validate_lockfile_rejects_missing_and_stale_files() {
        let (_tmp, root) = tempdir_root();
        write_fixture_workspace(&root);
        let lock_path = root.join_component(CARGO_LOCK);
        let original_lock = lock_path.read_to_string().unwrap();

        validate_lockfile(&root).unwrap();
        assert_eq!(lock_path.read_to_string().unwrap(), original_lock);

        write(
            &root,
            &["crates", "app", "Cargo.toml"],
            "[package]\nname = \"app\"\nversion = \"0.2.0\"\nedition = \
             \"2021\"\n\n[dependencies]\nlib-a = { path = \"../lib-a\" }\n",
        );
        let error = validate_lockfile(&root).unwrap_err();
        assert!(matches!(error, Error::InvalidLockfile { .. }));
        assert_eq!(lock_path.read_to_string().unwrap(), original_lock);

        std::fs::remove_file(lock_path.as_std_path()).unwrap();
        let error = validate_lockfile(&root).unwrap_err();
        assert!(matches!(error, Error::MissingLockfile));
    }

    #[test]
    fn test_validate_lockfile_accepts_automatic_path_member() {
        let (_tmp, root) = tempdir_root();
        write_local_dependency_workspace(
            &root,
            "[dependencies]\nlocal = { path = \"../local\" }\n",
            false,
        );

        validate_lockfile(&root).unwrap();
    }

    #[test]
    fn test_validate_lockfile_rejects_nonmember_path_dependency_kinds() {
        for dependency_table in [
            "[dependencies]\nlocal = { path = \"../local\" }\n",
            "[build-dependencies]\nlocal = { path = \"../local\" }\n",
            "[dev-dependencies]\nlocal = { path = \"../local\" }\n",
            "[target.'cfg(target_os = \"none\")'.dependencies]\nlocal = { path = \"../local\" }\n",
            "[dependencies]\nlocal = { path = \"../local\", optional = true }\n",
        ] {
            let (_tmp, root) = tempdir_root();
            write_local_dependency_workspace(&root, dependency_table, true);

            let error = validate_lockfile(&root).unwrap_err();
            assert!(
                matches!(error, Error::NonMemberLocalPackage { ref name, .. } if name == "local"),
                "unexpected validation result for {dependency_table:?}: {error}"
            );
        }
    }

    #[test]
    fn test_validate_lockfile_rejects_outside_repository_path_dependency() {
        let (_tmp, root) = tempdir_root();
        let repo = root.join_component("repo");
        let outside = root.join_component("outside");
        write(
            &repo,
            &["Cargo.toml"],
            "[workspace]\nmembers = [\"crates/app\"]\nresolver = \"2\"\n",
        );
        write(
            &repo,
            &["crates", "app", "Cargo.toml"],
            &format!(
                "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \
                 \"2021\"\n\n[dependencies]\noutside = {{ path = '{}' }}\n",
                outside.as_str().into_unix()
            ),
        );
        write(
            &repo,
            &["crates", "app", "src", "main.rs"],
            "fn main() {}\n",
        );
        write(
            &outside,
            &["Cargo.toml"],
            "[package]\nname = \"outside\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        write(&outside, &["src", "lib.rs"], "");
        generate_lockfile(&repo);

        let error = validate_lockfile(&repo).unwrap_err();
        assert!(
            matches!(error, Error::OutsideRepositoryLocalPackage { ref name, .. } if name == "outside"),
            "unexpected validation result: {error}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_cargo_toolchain_accepts_root_package() {
        let (_tmp, root) = tempdir_root();
        write(
            &root,
            &["Cargo.toml"],
            "[package]\nname = \"root-package\"\nversion = \"0.1.0\"\nedition = \
             \"2021\"\n\n[workspace]\nmembers = []\nresolver = \
             \"2\"\n\n[workspace.metadata]\nname = \"root-workspace\"\n",
        );
        write(&root, &["src", "lib.rs"], "");
        generate_lockfile(&root);

        let discovered = CargoContributor::new(root)
            .discover_packages()
            .await
            .unwrap();
        let names: Vec<_> = discovered
            .packages()
            .iter()
            .filter_map(|package| package.clone().into_parts().name)
            .collect();
        assert_eq!(names, ["root-package", "root-workspace"]);
    }

    fn output_test_workspace(root: &AbsoluteSystemPath) -> CargoWorkspaceDetails {
        CargoWorkspaceDetails {
            target_directory: root.join_component(TARGET_DIR),
            host_target: Some("x86_64-unknown-linux-gnu".to_string()),
            supported_targets: HashSet::from([
                "x86_64-unknown-linux-gnu".to_string(),
                "aarch64-apple-darwin".to_string(),
                "x86_64-pc-windows-msvc".to_string(),
            ]),
            compiler_identified: true,
            repository_config_alters_output_layout: false,
            repository_config_untracked: false,
            external_config_present: false,
            manifest_alters_profile_dirs: false,
            internal_relationships_resolved: true,
        }
    }

    fn output_test_package() -> CargoPackageDetails {
        CargoPackageDetails {
            kind: CargoPackageKind::Entrypoint,
            deliverables: vec![Deliverable {
                name: "app".to_string(),
                kind: DeliverableKind::Bin,
            }],
            manifest_alters_output_layout: false,
        }
    }

    fn workspace_with_config_influence(
        root: &AbsoluteSystemPathBuf,
        influence: &CargoConfigInfluence,
    ) -> CargoWorkspaceDetails {
        let mut workspace = output_test_workspace(root);
        workspace.repository_config_alters_output_layout =
            influence.repository_alters_output_layout;
        workspace.repository_config_untracked = influence.repository_config_untracked;
        workspace.external_config_present = influence.external_present;
        workspace
    }

    fn derived_build_io(
        root: &AbsoluteSystemPathBuf,
        workspace: CargoWorkspaceDetails,
        environment: &toolchain::TaskIOEnvironment,
    ) -> toolchain::DerivedTaskIO {
        let contributor = CargoContributor::new(root.clone());
        let package = task_context(&contributor, root, "app", "crates/app");
        let contract = CargoTaskContract::new(root.clone(), output_test_package(), Some(workspace));
        let args: [String; 0] = [];
        contract
            .derived_task_io(
                &package,
                "build",
                "../..",
                &[],
                true,
                &toolchain::TaskIOContext {
                    task_args: Some(&args),
                    environment,
                },
            )
            .unwrap()
    }

    fn assert_untracked_repository_config_io(
        root: &AbsoluteSystemPathBuf,
        influence: &CargoConfigInfluence,
    ) {
        let io = derived_build_io(
            root,
            workspace_with_config_influence(root, influence),
            &toolchain::TaskIOEnvironment::default(),
        );
        assert_eq!(io.input_safety, toolchain::DerivedInputSafety::Untracked);
        assert_eq!(io.outputs, toolchain::DerivedOutputs::Unavailable);
        assert_eq!(
            io.cache_reason.as_deref(),
            Some("repository Cargo configuration cannot be hashed safely")
        );
        assert!(
            io.input_globs.iter().all(|input| {
                !input.ends_with(".cargo/config.toml") && !input.ends_with(".cargo/config")
            }),
            "unsafe repository config must not be a hash input: {:?}",
            io.input_globs
        );
    }

    #[test]
    fn test_location_only_environment_is_projected_but_not_hashed_verbatim() {
        for variable in [
            "CARGO_BUILD_ARTIFACT_DIR",
            "CARGO_BUILD_TARGET_DIR",
            "CARGO_HOME",
            "CARGO_TARGET_DIR",
            "RUSTUP_HOME",
        ] {
            assert!(!HASHED_ENV_VARS.contains(&variable));
            assert!(TASK_IO_ENV_VARS.contains(&variable));
        }
    }

    #[test]
    fn test_rustup_selector_and_location_environment_are_classified() {
        assert!(HASHED_ENV_VARS.contains(&"RUSTUP_TOOLCHAIN"));
        assert!(TASK_IO_ENV_VARS.contains(&"RUSTUP_TOOLCHAIN"));
        assert!(!HASHED_ENV_VARS.contains(&"RUSTUP_HOME"));
        assert!(TASK_IO_ENV_VARS.contains(&"RUSTUP_HOME"));
        assert!(!HASHED_ENV_VARS.contains(&"RUSTUP_DIST_SERVER"));
        assert!(!TASK_IO_ENV_VARS.contains(&"RUSTUP_UPDATE_ROOT"));
    }

    #[test]
    fn test_cargo_output_arguments_resolve_profiles_and_selectors() {
        for (args, expected) in [
            (vec![], Some("debug")),
            (vec!["--release"], Some("release")),
            (vec!["-r"], Some("release")),
            (vec!["--profile", "dev"], Some("debug")),
            (vec!["--profile=test"], Some("debug")),
            (vec!["--profile=release"], Some("release")),
            (vec!["--profile", "bench"], Some("release")),
            (vec!["--profile=ci"], Some("ci")),
        ] {
            let args = args.into_iter().map(str::to_string).collect::<Vec<_>>();
            assert_eq!(
                cargo_output_arguments(&args)
                    .map(|arguments| arguments.profile)
                    .as_deref(),
                expected
            );
        }
        let selectors = [
            "--target=aarch64-apple-darwin".to_string(),
            "--target-dir".to_string(),
            "build-target".to_string(),
        ];
        assert_eq!(
            cargo_output_arguments(&selectors),
            Some(CargoOutputArguments {
                profile: "debug".to_string(),
                target: Some("aarch64-apple-darwin".to_string()),
                target_directory: Some("build-target".to_string()),
            })
        );
        for args in [
            vec!["--release", "--profile=ci"],
            vec!["--profile=ci", "--profile=dev"],
            vec!["--release", "--release"],
            vec!["--profile=../release"],
            vec!["--target=one", "--target=two"],
            vec!["--target-dir=one", "--target-dir=two"],
        ] {
            let args = args.into_iter().map(str::to_string).collect::<Vec<_>>();
            assert_eq!(cargo_output_arguments(&args), None);
        }
    }

    #[test]
    fn test_cargo_output_arguments_accept_only_known_neutral_flags() {
        let neutral = [
            "--all-features",
            "--features=one,two",
            "-vv",
            "--jobs=2",
            "--message-format=json",
            "--timings=html",
        ]
        .into_iter()
        .map(str::to_string)
        .collect::<Vec<_>>();
        assert_eq!(
            cargo_output_arguments(&neutral)
                .map(|arguments| arguments.profile)
                .as_deref(),
            Some("debug")
        );
        assert_eq!(
            cargo_output_arguments(&["--future-layout-control".to_string()]),
            None
        );
    }

    #[test]
    fn test_cargo_deliverable_basenames_are_platform_exact() {
        let deliverable = |kind| Deliverable {
            name: "app".to_string(),
            kind,
        };
        for (kind, platform, expected) in [
            (DeliverableKind::Bin, CargoTargetPlatform::Unix, "app"),
            (DeliverableKind::Bin, CargoTargetPlatform::Apple, "app"),
            (
                DeliverableKind::Bin,
                CargoTargetPlatform::WindowsMsvc,
                "app.exe",
            ),
            (
                DeliverableKind::Bin,
                CargoTargetPlatform::WindowsGnu,
                "app.exe",
            ),
            (
                DeliverableKind::Cdylib,
                CargoTargetPlatform::Unix,
                "libapp.so",
            ),
            (
                DeliverableKind::Cdylib,
                CargoTargetPlatform::Apple,
                "libapp.dylib",
            ),
            (
                DeliverableKind::Cdylib,
                CargoTargetPlatform::WindowsMsvc,
                "app.dll",
            ),
            (
                DeliverableKind::Cdylib,
                CargoTargetPlatform::WindowsGnu,
                "app.dll",
            ),
            (
                DeliverableKind::Staticlib,
                CargoTargetPlatform::Unix,
                "libapp.a",
            ),
            (
                DeliverableKind::Staticlib,
                CargoTargetPlatform::Apple,
                "libapp.a",
            ),
            (
                DeliverableKind::Staticlib,
                CargoTargetPlatform::WindowsMsvc,
                "app.lib",
            ),
            (
                DeliverableKind::Staticlib,
                CargoTargetPlatform::WindowsGnu,
                "libapp.a",
            ),
        ] {
            assert_eq!(deliverable_basename(&deliverable(kind), platform), expected);
        }
        assert_eq!(
            target_platform("x86_64-unknown-linux-gnu"),
            Some(CargoTargetPlatform::Unix)
        );
        assert_eq!(
            target_platform("aarch64-apple-darwin"),
            Some(CargoTargetPlatform::Apple)
        );
        assert_eq!(
            target_platform("x86_64-pc-windows-msvc"),
            Some(CargoTargetPlatform::WindowsMsvc)
        );
        assert_eq!(
            target_platform("x86_64-pc-windows-gnu"),
            Some(CargoTargetPlatform::WindowsGnu)
        );
        assert_eq!(target_platform("custom-target.json"), None);
        assert_eq!(target_platform("thumbv7em-none-eabihf"), None);
    }

    #[test]
    fn test_cargo_output_paths_are_exact_and_have_no_wildcards() {
        let outputs = deliverable_output_paths(
            "../../target",
            None,
            "release",
            CargoTargetPlatform::Unix,
            &[Deliverable {
                name: "app".to_string(),
                kind: DeliverableKind::Bin,
            }],
        );
        assert_eq!(outputs, ["../../target/release/app"]);
        assert!(outputs.iter().all(|output| !output.contains('*')));
        let targeted = deliverable_output_paths(
            "../../artifacts",
            Some("x86_64-pc-windows-msvc"),
            "debug",
            CargoTargetPlatform::WindowsMsvc,
            &[Deliverable {
                name: "app".to_string(),
                kind: DeliverableKind::Bin,
            }],
        );
        assert_eq!(
            targeted,
            ["../../artifacts/x86_64-pc-windows-msvc/debug/app.exe"]
        );
        assert!(targeted.iter().all(|output| !output.contains('*')));
    }

    #[test]
    fn test_cargo_output_layout_resolves_target_and_directory_precedence() {
        let (_tmp, root) = tempdir_root();
        let workspace = output_test_workspace(&root);
        let package = output_test_package();
        let empty_environment = toolchain::TaskIOEnvironment::default();
        let default_args = ["--release".to_string()];
        let default_context = toolchain::TaskIOContext {
            task_args: Some(&default_args),
            environment: &empty_environment,
        };
        assert_eq!(
            cargo_output_layout(&root, &workspace, &package, &default_context),
            Some(CargoOutputLayout {
                profile: "release".to_string(),
                target: None,
                target_directory: root.join_component(TARGET_DIR),
            })
        );

        let environment = toolchain::TaskIOEnvironment::new(HashMap::from([
            (
                "CARGO_BUILD_TARGET".to_string(),
                "aarch64-apple-darwin".to_string(),
            ),
            ("CARGO_TARGET_DIR".to_string(), "env-target".to_string()),
        ]));
        let environment_context = toolchain::TaskIOContext {
            task_args: None,
            environment: &environment,
        };
        assert_eq!(
            cargo_output_layout(&root, &workspace, &package, &environment_context),
            Some(CargoOutputLayout {
                profile: "debug".to_string(),
                target: Some("aarch64-apple-darwin".to_string()),
                target_directory: root.join_component("env-target"),
            })
        );

        let absolute_target_environment = toolchain::TaskIOEnvironment::new(HashMap::from([
            (
                "CARGO_BUILD_TARGET".to_string(),
                "aarch64-apple-darwin".to_string(),
            ),
            (
                "CARGO_TARGET_DIR".to_string(),
                root.join_component("env-target").to_string(),
            ),
        ]));
        assert_eq!(
            cargo_output_layout(
                &root,
                &workspace,
                &package,
                &toolchain::TaskIOContext {
                    task_args: None,
                    environment: &absolute_target_environment,
                },
            ),
            cargo_output_layout(&root, &workspace, &package, &environment_context),
            "equivalent target directories project the same output path",
        );

        let cli_args = [
            "--release".to_string(),
            "--target=x86_64-pc-windows-msvc".to_string(),
            "--target-dir=cli-target".to_string(),
        ];
        let cli_context = toolchain::TaskIOContext {
            task_args: Some(&cli_args),
            environment: &environment,
        };
        assert_eq!(
            cargo_output_layout(&root, &workspace, &package, &cli_context),
            Some(CargoOutputLayout {
                profile: "release".to_string(),
                target: Some("x86_64-pc-windows-msvc".to_string()),
                target_directory: root.join_component("cli-target"),
            })
        );
    }

    #[test]
    fn test_cargo_output_contract_projects_profiles_targets_and_directory_precedence() {
        let (_tmp, root) = tempdir_root();
        let contributor = CargoContributor::new(root.clone());
        let package_context = task_context(&contributor, &root, "app", "crates/app");
        let mut workspace = output_test_workspace(&root);
        workspace.target_directory = root.join_component("config-target");
        let contract = CargoTaskContract::new(root.clone(), output_test_package(), Some(workspace));

        for (args, env, expected) in [
            (vec![], vec![], "../../config-target/debug/app"),
            (vec!["--release"], vec![], "../../config-target/release/app"),
            (
                vec!["--profile=test"],
                vec![],
                "../../config-target/debug/app",
            ),
            (
                vec!["--profile=bench"],
                vec![],
                "../../config-target/release/app",
            ),
            (vec!["--profile=ci"], vec![], "../../config-target/ci/app"),
            (
                vec![],
                vec![("CARGO_TARGET_DIR", "env-target")],
                "../../env-target/debug/app",
            ),
            (
                vec!["--target-dir=cli-target"],
                vec![("CARGO_TARGET_DIR", "env-target")],
                "../../cli-target/debug/app",
            ),
            (
                vec![],
                vec![("CARGO_BUILD_TARGET", "aarch64-apple-darwin")],
                "../../config-target/aarch64-apple-darwin/debug/app",
            ),
            (
                vec!["--target=x86_64-pc-windows-msvc"],
                vec![("CARGO_BUILD_TARGET", "aarch64-apple-darwin")],
                "../../config-target/x86_64-pc-windows-msvc/debug/app.exe",
            ),
        ] {
            let args = args.into_iter().map(str::to_string).collect::<Vec<_>>();
            let environment = toolchain::TaskIOEnvironment::new(
                env.into_iter()
                    .map(|(name, value)| (name.to_string(), value.to_string()))
                    .collect(),
            );
            let io = contract
                .derived_task_io(
                    &package_context,
                    "build",
                    "../..",
                    &[],
                    true,
                    &toolchain::TaskIOContext {
                        task_args: Some(&args),
                        environment: &environment,
                    },
                )
                .unwrap();
            assert_eq!(
                io.outputs,
                toolchain::DerivedOutputs::Resolved(vec![expected.to_string()]),
                "args={args:?}, environment={environment:?}",
            );
        }
    }

    #[test]
    fn test_cargo_output_layout_fails_closed_for_unsupported_controls() {
        let (_tmp, root) = tempdir_root();
        let workspace = output_test_workspace(&root);
        let package = output_test_package();
        let empty_environment = toolchain::TaskIOEnvironment::default();

        for name in [
            "CARGO_BUILD_TARGET_DIR",
            "CARGO_BUILD_ARTIFACT_DIR",
            "RUSTC",
            "CARGO_BUILD_RUSTC",
            "CARGO_PROFILE_CI_DIR_NAME",
        ] {
            let environment = toolchain::TaskIOEnvironment::new(HashMap::from([(
                name.to_string(),
                "configured".to_string(),
            )]));
            let context = toolchain::TaskIOContext {
                task_args: None,
                environment: &environment,
            };
            assert_eq!(
                cargo_output_layout(&root, &workspace, &package, &context),
                None
            );
        }

        // The same in-memory observations flow through the native task contract:
        // automatic caching cannot be enabled without restorable outputs.
        let contributor = CargoContributor::new(root.clone());
        let package_context = task_context(&contributor, &root, "app", "crates/app");
        let contract =
            CargoTaskContract::new(root.clone(), package.clone(), Some(workspace.clone()));
        for name in [
            "CARGO_BUILD_TARGET_DIR",
            "CARGO_BUILD_ARTIFACT_DIR",
            "RUSTC",
            "CARGO_BUILD_RUSTC",
            "CARGO_PROFILE_CI_DIR_NAME",
        ] {
            let environment = toolchain::TaskIOEnvironment::new(HashMap::from([(
                name.to_string(),
                "configured".to_string(),
            )]));
            let io = contract
                .derived_task_io(
                    &package_context,
                    "build",
                    "../..",
                    &[],
                    true,
                    &toolchain::TaskIOContext {
                        task_args: None,
                        environment: &environment,
                    },
                )
                .unwrap();
            assert_eq!(io.outputs, toolchain::DerivedOutputs::Unavailable, "{name}");
        }

        for args in [
            vec!["--target=thumbv7em-none-eabihf".to_string()],
            vec!["--target=custom-target.json".to_string()],
            vec!["--target-dir=../outside".to_string()],
            vec!["--config=build.target-dir='other'".to_string()],
            vec!["--future-layout-control".to_string()],
        ] {
            let context = toolchain::TaskIOContext {
                task_args: Some(&args),
                environment: &empty_environment,
            };
            assert_eq!(
                cargo_output_layout(&root, &workspace, &package, &context),
                None
            );
        }

        let mut unsafe_workspace = workspace.clone();
        unsafe_workspace.repository_config_untracked = true;
        let context = toolchain::TaskIOContext {
            task_args: None,
            environment: &empty_environment,
        };
        assert_eq!(
            cargo_output_layout(&root, &unsafe_workspace, &package, &context),
            None
        );
    }

    #[test]
    fn test_target_directory_containment_rejects_absolute_and_lexical_escapes() {
        let (_tmp, root) = tempdir_root();
        assert!(target_directory_within_repo(
            &root,
            &root.join_components(&["new", "target"])
        ));

        let outside = tempfile::tempdir().unwrap();
        let outside_path = AbsoluteSystemPathBuf::new(
            dunce::canonicalize(outside.path())
                .unwrap()
                .to_string_lossy()
                .to_string(),
        )
        .unwrap();
        assert!(!target_directory_within_repo(&root, &outside_path));

        #[cfg(unix)]
        {
            let alias = root.join_component("root-alias");
            std::os::unix::fs::symlink(&root, &alias).unwrap();
            let aliased_target = alias.join_components(&["new", "target"]);
            assert_eq!(
                normalize_target_directory(&root, &aliased_target),
                Some(root.join_components(&["new", "target"]))
            );
        }

        #[cfg(windows)]
        {
            let other_drive = if root
                .as_str()
                .get(..2)
                .is_some_and(|drive| drive.eq_ignore_ascii_case("C:"))
            {
                "D:"
            } else {
                "C:"
            };
            let other_root = AbsoluteSystemPathBuf::new(format!(r"{other_drive}\outside")).unwrap();
            assert!(!target_directory_within_repo(&root, &other_root));
        }
    }

    #[cfg(unix)]
    #[test]
    fn test_target_directory_containment_rejects_symlink_escapes() {
        let (_tmp, root) = tempdir_root();
        let outside = tempfile::tempdir().unwrap();
        let escape = root.join_component("escape");
        std::os::unix::fs::symlink(outside.path(), escape.as_std_path()).unwrap();
        assert!(!target_directory_within_repo(
            &root,
            &escape.join_component("target")
        ));
        let environment = toolchain::TaskIOEnvironment::new(HashMap::from([(
            "CARGO_TARGET_DIR".to_string(),
            "escape/build".to_string(),
        )]));
        let io = derived_build_io(&root, output_test_workspace(&root), &environment);
        assert_eq!(io.outputs, toolchain::DerivedOutputs::Unavailable);
        assert_eq!(io.input_safety, toolchain::DerivedInputSafety::Tracked);

        let contained = root.join_component("contained");
        std::fs::create_dir_all(contained.as_std_path()).unwrap();
        let link = root.join_component("contained-link");
        std::os::unix::fs::symlink(contained.as_std_path(), link.as_std_path()).unwrap();
        assert!(target_directory_within_repo(
            &root,
            &link.join_component("target")
        ));
    }

    /// Without Cargo's resolved package graph, a registry dependency patched
    /// to a local member cannot be discovered, so automatic caching must not
    /// assume the dependency closure is complete.
    #[test]
    fn test_unresolved_internal_relationships_disable_automatic_caching() {
        let (_tmp, root) = tempdir_root();
        let mut workspace = output_test_workspace(&root);
        workspace.internal_relationships_resolved = false;
        let io = derived_build_io(&root, workspace, &toolchain::TaskIOEnvironment::default());
        assert_eq!(io.input_safety, toolchain::DerivedInputSafety::Untracked);
        assert_eq!(
            io.cache_reason.as_deref(),
            Some(
                "Cargo's resolved package graph is unavailable, so local crate dependencies \
                 cannot be verified"
            )
        );
        assert_eq!(
            io.outputs,
            toolchain::DerivedOutputs::Resolved(vec!["../../target/debug/app".to_string()])
        );
    }

    #[test]
    fn test_manifest_layout_controls_are_detected() {
        let (_tmp, root) = tempdir_root();
        let manifest = root.join_component(CARGO_TOML);
        for contents in [
            "cargo-features = [\"different-binary-name\"]\n\n[[bin]]\nname = \"app\"\nfilename = \
             \"renamed\"\n",
            "cargo-features = [\"per-package-target\"]\n\n[package]\nname = \"app\"\nversion = \
             \"0.1.0\"\n",
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\ndefault-target = \"host\"\n",
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nforced-target = \"host\"\n",
        ] {
            write(&root, &[CARGO_TOML], contents);
            assert!(manifest_alters_output_layout(&manifest));
        }
        write(
            &root,
            &[CARGO_TOML],
            "[workspace]\nmembers = []\n\n[profile.ci]\ninherits = \"dev\"\ndir-name = \
             \"ci-output\"\n",
        );
        assert!(manifest_alters_profile_dirs(&root));
    }

    #[test]
    fn test_cargo_output_contract_fails_closed_for_config_and_manifest_layout() {
        let (_tmp, root) = tempdir_root();
        let contributor = CargoContributor::new(root.clone());
        let package_context = task_context(&contributor, &root, "app", "crates/app");
        let environment = toolchain::TaskIOEnvironment::default();
        let assert_unavailable = |workspace: CargoWorkspaceDetails,
                                  package: CargoPackageDetails| {
            let io = CargoTaskContract::new(root.clone(), package, Some(workspace))
                .derived_task_io(
                    &package_context,
                    "build",
                    "../..",
                    &[],
                    true,
                    &toolchain::TaskIOContext {
                        task_args: None,
                        environment: &environment,
                    },
                )
                .unwrap();
            assert_eq!(io.outputs, toolchain::DerivedOutputs::Unavailable);
            assert_eq!(io.input_safety, toolchain::DerivedInputSafety::Tracked);
            assert!(
                io.input_globs
                    .iter()
                    .any(|input| input.ends_with(".cargo/config.toml")),
                "tracked output-layout config must remain a task input: {:?}",
                io.input_globs
            );
        };

        for config in [
            "[build]\ntarget = \"x86_64-unknown-linux-gnu\"\n",
            "[build]\nartifact-dir = \"artifact-copy\"\n",
            "[profile.ci]\ninherits = \"dev\"\ndir-name = \"profile-output\"\n",
        ] {
            write(&root, &[".cargo", "config.toml"], config);
            let influence = cargo_config_influence(&root, &CargoHomeEnvironment::default());
            assert!(influence.repository_alters_output_layout, "{config}");
            let mut workspace = output_test_workspace(&root);
            workspace.repository_config_alters_output_layout =
                influence.repository_alters_output_layout;
            assert_unavailable(workspace, output_test_package());
        }

        for manifest in [
            "cargo-features = [\"per-package-target\"]\n[package]\nname = \"app\"\ndefault-target \
             = \"x86_64-unknown-linux-gnu\"\n",
            "cargo-features = [\"different-binary-name\"]\n[[bin]]\nname = \"app\"\nfilename = \
             \"renamed-app\"\n",
        ] {
            write(&root, &["crates", "app", CARGO_TOML], manifest);
            let mut package = output_test_package();
            package.manifest_alters_output_layout = manifest_alters_output_layout(
                &root.join_components(&["crates", "app", CARGO_TOML]),
            );
            assert!(package.manifest_alters_output_layout, "{manifest}");
            assert_unavailable(output_test_workspace(&root), package);
        }
        write(
            &root,
            &[CARGO_TOML],
            "[workspace]\nmembers = []\n[profile.ci]\ninherits = \"dev\"\ndir-name = \
             \"profile-output\"\n",
        );
        let mut workspace = output_test_workspace(&root);
        workspace.manifest_alters_profile_dirs = manifest_alters_profile_dirs(&root);
        assert!(workspace.manifest_alters_profile_dirs);
        assert_unavailable(workspace, output_test_package());
    }

    #[test]
    fn test_repository_and_external_config_influence_is_detected() {
        let (_tmp, root) = tempdir_root();
        let repo = root.join_component("repo");
        std::fs::create_dir_all(repo.as_std_path()).unwrap();
        write(
            &repo,
            &[".cargo", "config.toml"],
            "[build]\ntarget-dir = \"configured-target\"\n",
        );
        assert!(
            !cargo_config_influence(&repo, &CargoHomeEnvironment::default())
                .repository_alters_output_layout
        );
        write(
            &repo,
            &[".cargo", "config.toml"],
            "[build]\ntarget = \"x86_64-unknown-linux-gnu\"\n",
        );
        assert!(
            cargo_config_influence(&repo, &CargoHomeEnvironment::default())
                .repository_alters_output_layout
        );
        write(
            &repo,
            &[".cargo", "config.toml"],
            "include = \"other-config.toml\"\n",
        );
        let influence = cargo_config_influence(&repo, &CargoHomeEnvironment::default());
        assert!(influence.repository_config_untracked);
        assert_untracked_repository_config_io(&repo, &influence);
        write(&root, &[".cargo", "config.toml"], "[net]\nretry = 2\n");
        assert!(cargo_config_influence(&repo, &CargoHomeEnvironment::default()).external_present);
    }

    #[test]
    fn cargo_home_config_marks_derived_inputs_untracked() {
        let (_tmp, root) = tempdir_root();
        let repo = root.join_component("repo");
        let cargo_home = root.join_component("external-cargo-home");
        std::fs::create_dir_all(repo.as_std_path()).unwrap();
        std::fs::create_dir_all(cargo_home.as_std_path()).unwrap();
        cargo_home
            .join_component("config.toml")
            .create_with_contents("[build]\ntarget-dir = \"cargo-home-target\"\n")
            .unwrap();

        let cargo_home_environment = CargoHomeEnvironment {
            cargo_home: Some(cargo_home.as_std_path().as_os_str().to_owned()),
            ..Default::default()
        };
        let influence = cargo_config_influence(&repo, &cargo_home_environment);
        assert!(influence.external_present);
        let task_environment = toolchain::TaskIOEnvironment::new(HashMap::from([(
            "CARGO_HOME".to_string(),
            cargo_home.to_string(),
        )]));
        let io = derived_build_io(
            &repo,
            workspace_with_config_influence(&repo, &influence),
            &task_environment,
        );

        assert_eq!(io.input_safety, toolchain::DerivedInputSafety::Untracked);
        assert_eq!(io.outputs, toolchain::DerivedOutputs::Unavailable);
        assert_eq!(
            io.cache_reason.as_deref(),
            Some("Cargo configuration outside the repository is not included in the task hash")
        );
        assert!(
            io.input_globs
                .iter()
                .all(|input| !input.contains(cargo_home.as_str()))
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_escaping_repository_config_is_detected() {
        let (_tmp, root) = tempdir_root();
        let repo = root.join_component("repo");
        std::fs::create_dir_all(repo.join_component(".cargo").as_std_path()).unwrap();
        let outside = root.join_component("outside.toml");
        outside
            .create_with_contents("[build]\ntarget = \"host\"\n")
            .unwrap();
        std::os::unix::fs::symlink(
            outside.as_std_path(),
            repo.join_components(&[".cargo", "config.toml"])
                .as_std_path(),
        )
        .unwrap();
        let influence = cargo_config_influence(&repo, &CargoHomeEnvironment::default());
        assert!(influence.repository_alters_output_layout);
        assert!(influence.repository_config_untracked);
        assert_untracked_repository_config_io(&repo, &influence);
    }

    #[cfg(unix)]
    #[test]
    fn test_internal_repository_config_symlink_is_untracked() {
        let (_tmp, root) = tempdir_root();
        let repo = root.join_component("repo");
        std::fs::create_dir_all(repo.join_component(".cargo").as_std_path()).unwrap();
        let target = repo.join_component("cargo-config.toml");
        target.create_with_contents("[net]\nretry = 2\n").unwrap();
        std::os::unix::fs::symlink(
            target.as_std_path(),
            repo.join_components(&[".cargo", "config.toml"])
                .as_std_path(),
        )
        .unwrap();

        let influence = cargo_config_influence(&repo, &CargoHomeEnvironment::default());
        assert!(!influence.repository_alters_output_layout);
        assert!(influence.repository_config_untracked);
        assert_untracked_repository_config_io(&repo, &influence);
    }

    #[cfg(unix)]
    #[test]
    fn test_config_beneath_symlinked_cargo_directory_is_untracked() {
        let (_tmp, root) = tempdir_root();
        let repo = root.join_component("repo");
        std::fs::create_dir_all(repo.as_std_path()).unwrap();
        let cargo_target = repo.join_component("cargo-config");
        std::fs::create_dir_all(cargo_target.as_std_path()).unwrap();
        cargo_target
            .join_component("config.toml")
            .create_with_contents("[net]\nretry = 2\n")
            .unwrap();
        std::os::unix::fs::symlink(
            cargo_target.as_std_path(),
            repo.join_component(".cargo").as_std_path(),
        )
        .unwrap();

        let influence = cargo_config_influence(&repo, &CargoHomeEnvironment::default());
        assert!(!influence.repository_alters_output_layout);
        assert!(influence.repository_config_untracked);
        assert_untracked_repository_config_io(&repo, &influence);
    }

    #[test]
    fn test_cargo_home_reads_managed_probe_env_before_process_env() {
        let (_tmp, root) = tempdir_root();
        let repo = root.join_component("repo");
        let managed_cargo_home = root.join_component("managed-cargo");
        std::fs::create_dir_all(repo.as_std_path()).unwrap();
        std::fs::create_dir_all(managed_cargo_home.as_std_path()).unwrap();

        let probe_env = ProbeEnv::from_managed_overrides([(
            "CARGO_HOME".to_string(),
            managed_cargo_home.to_string(),
        )]);
        let startup = CargoHomeEnvironment::from_probe_env(&probe_env);
        assert_eq!(
            startup.cargo_home.as_deref(),
            Some(managed_cargo_home.as_std_path().as_os_str())
        );
        assert!(!cargo_config_influence(&repo, &startup).external_present);

        managed_cargo_home
            .join_component("config.toml")
            .create_with_contents("[net]\nretry = 2\n")
            .unwrap();
        assert!(cargo_config_influence(&repo, &startup).external_present);
    }

    #[cfg(unix)]
    #[test]
    fn test_non_utf8_cargo_home_path_is_preserved() {
        use std::os::unix::ffi::OsStringExt;

        let (_tmp, root) = tempdir_root();
        let relative = std::ffi::OsString::from_vec(b"cargo-\xff".to_vec());
        let environment = CargoHomeEnvironment {
            cargo_home: Some(relative.clone()),
            ..Default::default()
        };
        assert_eq!(
            cargo_home_candidates(&root, &environment, false),
            [root.as_std_path().join(relative)]
        );
    }

    #[test]
    fn test_parse_rustc_identity_includes_host() {
        let identity = parse_rustc_identity(
            b"rustc 1.96.0-nightly (f5eca4fcf 2026-04-09)\n\
binary: rustc\n\
commit-hash: f5eca4fcf\n\
host: aarch64-apple-darwin\n\
release: 1.96.0-nightly\n",
        )
        .unwrap();

        assert_eq!(identity.key, "rustc");
        assert_eq!(
            identity.version,
            concat!(
                "rustc 1.96.0-nightly (f5eca4fcf 2026-04-09)\n",
                "binary: rustc\n",
                "commit-hash: f5eca4fcf\n",
                "host: aarch64-apple-darwin\n",
                "release: 1.96.0-nightly"
            )
        );
    }

    #[test]
    fn test_parse_rustc_identity_changes_with_host() {
        let macos =
            parse_rustc_identity(b"rustc 1.85.0 (abc 2025-01-01)\nhost: x86_64-apple-darwin\n")
                .unwrap();
        let linux = parse_rustc_identity(
            b"rustc 1.85.0 (abc 2025-01-01)\nhost: x86_64-unknown-linux-gnu\n",
        )
        .unwrap();

        assert_ne!(macos, linux);
    }

    #[test]
    fn test_parse_rustc_identity_requires_host() {
        let error =
            parse_rustc_identity(b"rustc 1.85.0 (abc 2025-01-01)\nrelease: 1.85.0\n").unwrap_err();

        assert!(matches!(
            error,
            Error::InvalidRustcOutput {
                reason: "missing host triple"
            }
        ));
    }

    #[test]
    fn test_discover_crates_via_metadata() {
        let (_tmp, root) = tempdir_root();
        write_fixture_workspace(&root);

        let mut crates = discover_crates(&root).unwrap().crates;
        crates.sort_by(|a, b| a.name.cmp(&b.name));

        assert_eq!(
            crates.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
            vec!["app", "lib-a", "lib-a-test-util"]
        );

        let app = &crates[0];
        assert!(app.is_entrypoint(), "bin crate should be an entrypoint");
        assert_eq!(
            app.deliverables,
            vec![Deliverable {
                name: "app".to_string(),
                kind: DeliverableKind::Bin,
            }]
        );
        assert_eq!(
            app.relationships,
            vec![Relationship::internal("lib-a", DependencyKind::Production)]
        );

        let lib_a = &crates[1];
        assert!(
            !lib_a.is_entrypoint(),
            "plain lib crate is not an entrypoint"
        );
        assert!(lib_a.deliverables.is_empty());
        // The dev-dep edge lib-a -> lib-a-test-util closes a cycle with the
        // normal edge lib-a-test-util -> lib-a, so it remains an input without
        // ordering tasks.
        assert_eq!(
            lib_a.relationships,
            vec![Relationship::internal_input(
                "lib-a-test-util",
                DependencyKind::Development
            )]
        );

        let test_util = &crates[2];
        assert_eq!(
            test_util.relationships,
            vec![Relationship::internal("lib-a", DependencyKind::Production)]
        );
    }

    #[test]
    fn test_discover_crates_preserves_relationship_kinds() {
        let (_tmp, root) = tempdir_root();
        write(
            &root,
            &["Cargo.toml"],
            "[workspace]\nmembers = [\"crates/*\"]\nresolver = \"2\"\n",
        );
        write(
            &root,
            &["crates", "app", "Cargo.toml"],
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \
             \"2021\"\n\n[dependencies]\noptional-lib = { path = \"../optional-lib\", optional = \
             true }\n\n[build-dependencies]\nbuild-lib = { path = \"../build-lib\" \
             }\n\n[target.'cfg(target_os = \"none\")'.dependencies]\ntarget-lib = { path = \
             \"../target-lib\" }\n",
        );
        write(&root, &["crates", "app", "src", "lib.rs"], "");
        for name in ["optional-lib", "build-lib", "target-lib"] {
            write(
                &root,
                &["crates", name, "Cargo.toml"],
                &format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"),
            );
            write(&root, &["crates", name, "src", "lib.rs"], "");
        }

        let workspace = discover_crates(&root).unwrap();
        let app = workspace
            .crates
            .iter()
            .find(|cargo_crate| cargo_crate.name == "app")
            .unwrap();

        assert_eq!(
            app.relationships,
            vec![
                Relationship::internal("build-lib", DependencyKind::Production),
                Relationship::internal("optional-lib", DependencyKind::Optional),
                Relationship::internal("target-lib", DependencyKind::Production),
            ]
        );
    }

    #[test]
    fn test_discover_crates_not_a_workspace() {
        let (_tmp, root) = tempdir_root();
        let workspace = discover_crates(&root).unwrap();
        assert!(workspace.crates.is_empty());
        assert!(workspace.name.is_none());
    }

    #[test]
    fn test_workspace_name_discovered_and_validated() {
        let (_tmp, root) = tempdir_root();
        write_fixture_workspace(&root);

        let workspace = discover_crates(&root).unwrap();
        assert_eq!(workspace.name.as_deref(), Some("fixture-ws"));

        // A name colliding with a crate is an error naming the crate's
        // location, not a silent skip.
        write(
            &root,
            &["Cargo.toml"],
            "[workspace]\nmembers = [\"crates/*\"]\nresolver = \
             \"2\"\n\n[workspace.metadata]\nname = \"lib-a\"\n",
        );
        let err = discover_crates(&root).unwrap_err();
        assert!(
            matches!(err, Error::WorkspaceNameCollision { ref name, .. } if name == "lib-a"),
            "expected collision error, got: {err}"
        );

        // Shape rules match crate names: `#` can never appear in a task key.
        write(
            &root,
            &["Cargo.toml"],
            "[workspace]\nmembers = [\"crates/*\"]\nresolver = \
             \"2\"\n\n[workspace.metadata]\nname = \"bad#name\"\n",
        );
        assert!(matches!(
            discover_crates(&root).unwrap_err(),
            Error::InvalidWorkspaceName { .. }
        ));

        // A non-string name is rejected rather than coerced.
        write(
            &root,
            &["Cargo.toml"],
            "[workspace]\nmembers = [\"crates/*\"]\nresolver = \
             \"2\"\n\n[workspace.metadata]\nname = 42\n",
        );
        assert!(matches!(
            discover_crates(&root).unwrap_err(),
            Error::InvalidWorkspaceName { .. }
        ));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_missing_workspace_name_is_an_error() {
        let (_tmp, root) = tempdir_root();
        write_fixture_workspace(&root);
        // Remove the name: crates exist, so the workspace package would be
        // synthesized — and every package must have a name.
        write(
            &root,
            &["Cargo.toml"],
            "[workspace]\nmembers = [\"crates/*\"]\nresolver = \"2\"\n",
        );

        let toolchain = CargoContributor::new(root.clone());
        let err = toolchain.discover_packages().await.unwrap_err();
        assert!(
            err.to_string().contains("[workspace.metadata]"),
            "the error must show the fix, got: {err}"
        );

        std::fs::remove_file(root.join_component(CARGO_LOCK)).unwrap();
        let err = CargoContributor::new(root.clone())
            .discover_packages()
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("[workspace.metadata]"),
            "workspace naming must be validated before the lockfile, got: {err}"
        );

        // Crate discovery itself still works: the name is only mandatory
        // for package synthesis.
        assert_eq!(discover_crates(&root).unwrap().crates.len(), 3);
    }

    #[test]
    fn test_discover_crates_malformed_root_errors() {
        let (_tmp, root) = tempdir_root();
        write(&root, &["Cargo.toml"], "[workspace\nmembers = [");
        assert!(
            discover_crates(&root).is_err(),
            "a broken root manifest should surface an error, not silently discover nothing"
        );
    }

    #[test]
    fn test_discover_crates_includes_root_crate() {
        let (_tmp, root) = tempdir_root();
        write(
            &root,
            &["Cargo.toml"],
            "[package]\nname = \"root-crate\"\nversion = \"0.1.0\"\nedition = \
             \"2021\"\n\n[workspace]\nmembers = [\"crates/*\"]\n",
        );
        write(&root, &["src", "lib.rs"], "");
        write(
            &root,
            &["crates", "member", "Cargo.toml"],
            "[package]\nname = \"member\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        write(&root, &["crates", "member", "src", "lib.rs"], "");

        let crates = discover_crates(&root).unwrap().crates;
        assert_eq!(
            crates.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
            vec!["member", "root-crate"]
        );
    }

    #[test]
    fn test_discover_crates_auto_includes_path_dependency_members() {
        // `tools/helper` matches no `members` glob but is a path dependency
        // of a member; Cargo treats it as an automatic workspace member and
        // so must we (via `cargo metadata`).
        let (_tmp, root) = tempdir_root();
        write(
            &root,
            &["Cargo.toml"],
            "[workspace]\nmembers = [\"crates/*\"]\nresolver = \"2\"\n",
        );
        write(
            &root,
            &["crates", "app", "Cargo.toml"],
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \
             \"2021\"\n\n[dependencies]\nhelper = { path = \"../../tools/helper\" }\n",
        );
        write(&root, &["crates", "app", "src", "lib.rs"], "");
        write(
            &root,
            &["tools", "helper", "Cargo.toml"],
            "[package]\nname = \"helper\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        write(&root, &["tools", "helper", "src", "lib.rs"], "");

        let mut crates = discover_crates(&root).unwrap().crates;
        crates.sort_by(|a, b| a.name.cmp(&b.name));
        assert_eq!(
            crates.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
            vec!["app", "helper"]
        );
        assert_eq!(
            crates[0].relationships,
            vec![Relationship::internal("helper", DependencyKind::Production)]
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_cargo_toolchain_falls_back_without_lockfile() {
        let (_tmp, root) = tempdir_root();
        write_fixture_workspace(&root);
        std::fs::remove_file(root.join_component(CARGO_LOCK).as_std_path()).unwrap();
        let (packages, _, resolutions, _, prune_domains) = CargoContributor::new(root)
            .discover_packages()
            .await
            .unwrap()
            .into_parts();
        assert_eq!(packages.len(), 4);
        let ExternalResolutionData::Resolved {
            completeness: ResolutionCompleteness::Partial(reason),
            packages: resolved,
        } = resolutions[0].data()
        else {
            panic!("missing Cargo.lock should produce partial resolution")
        };
        assert_eq!(reason.code(), "cargo-lockfile-unavailable");
        assert_eq!(resolved.len(), 4);
        assert!(
            resolutions[0]
                .fallback_inputs()
                .iter()
                .any(|path| path.as_str().ends_with(CARGO_TOML))
        );
        assert!(
            prune_domains[0]
                .plan(
                    &["app".to_string()],
                    &crate::prune_knowledge::PruneOptions::default()
                )
                .is_err()
        );
    }

    async fn assert_cargo_lockfile_fallback(root: &AbsoluteSystemPathBuf, original_lock: &str) {
        let (packages, _, resolutions, _, _) = CargoContributor::new(root.clone())
            .discover_packages()
            .await
            .unwrap()
            .into_parts();
        assert_eq!(packages.len(), 4);
        let ExternalResolutionData::Resolved {
            completeness: ResolutionCompleteness::Partial(reason),
            packages: resolved,
        } = resolutions[0].data()
        else {
            panic!("unusable Cargo.lock should produce partial resolution")
        };
        assert_eq!(reason.code(), "cargo-lockfile-unavailable");
        assert_eq!(resolved.len(), 4);
        assert!(
            resolutions[0]
                .fallback_inputs()
                .iter()
                .any(|path| path.as_str().ends_with(CARGO_TOML))
        );
        assert_eq!(
            root.join_component(CARGO_LOCK).read_to_string().unwrap(),
            original_lock,
            "fallback discovery must not rewrite Cargo.lock"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_cargo_toolchain_falls_back_with_stale_lockfile() {
        let (_tmp, root) = tempdir_root();
        write_fixture_workspace(&root);
        let lockfile = root.join_component(CARGO_LOCK).read_to_string().unwrap();
        write(
            &root,
            &["crates", "app", CARGO_TOML],
            "[package]\nname = \"app\"\nversion = \"0.2.0\"\nedition = \
             \"2021\"\n\n[dependencies]\nlib-a = { path = \"../lib-a\" }\n",
        );

        assert_cargo_lockfile_fallback(&root, &lockfile).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_cargo_toolchain_falls_back_with_unparsable_lockfile() {
        let (_tmp, root) = tempdir_root();
        write_fixture_workspace(&root);
        let lockfile = "not valid lockfile TOML";
        write(&root, &[CARGO_LOCK], lockfile);

        assert_cargo_lockfile_fallback(&root, lockfile).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_cargo_toolchain_rejects_excluded_path_dependency() {
        let (_tmp, root) = tempdir_root();
        write_local_dependency_workspace(
            &root,
            "[dependencies]\nlocal = { path = \"../local\" }\n",
            true,
        );
        let root_manifest = root.join_component(CARGO_TOML);
        let manifest = root_manifest.read_to_string().unwrap();
        root_manifest
            .create_with_contents(format!(
                "{manifest}\n[workspace.metadata]\nname = \"fixture-ws\"\n"
            ))
            .unwrap();

        let error = CargoContributor::new(root.clone())
            .discover_packages()
            .await
            .unwrap_err();
        let error = error.to_string().replace('\\', "/");
        assert!(error.contains("local"), "{error}");
        assert!(error.contains("not a workspace member"), "{error}");
        assert!(error.contains("crates/local/Cargo.toml"), "{error}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_cargo_toolchain_emits_native_relationships() {
        let (_tmp, root) = tempdir_root();
        write_fixture_workspace(&root);

        let toolchain = CargoContributor::new(root.clone());
        assert_eq!(toolchain.id(), ToolchainId::RUST);

        let (packages, roots, resolutions, changes, prune_domains) =
            toolchain.discover_packages().await.unwrap().into_parts();
        assert_eq!(roots.len(), 1);
        assert_eq!(roots[0].kind(), "cargo");
        assert_eq!(roots[0].path(), root.as_ref());
        assert_eq!(resolutions.len(), 1);
        assert_eq!(resolutions[0].toolchain(), &ToolchainId::RUST);
        assert_eq!(changes.len(), 1);
        assert_eq!(prune_domains.len(), 1);
        let prune_plan = prune_domains[0]
            .plan(
                &["app".to_string()],
                &crate::prune_knowledge::PruneOptions::default(),
            )
            .unwrap()
            .expect("a retained Cargo crate produces a prune plan");
        assert_eq!(
            prune_plan
                .files
                .iter()
                .map(|file| file.path.as_str())
                .collect::<Vec<_>>(),
            [CARGO_LOCK, CARGO_TOML]
        );
        assert!(
            prune_plan
                .copies
                .iter()
                .any(|copy| copy.path == ".cargo/config")
        );
        assert_eq!(resolutions[0].definition_sources()[0].as_str(), CARGO_LOCK);
        let ExternalResolutionData::Resolved {
            completeness,
            packages: resolution_packages,
        } = resolutions[0].data()
        else {
            panic!("Cargo resolution must be complete")
        };
        assert_eq!(completeness, &ResolutionCompleteness::Complete);
        assert_eq!(resolution_packages.len(), 4);
        // Producers supply normalized identities; generation construction owns
        // byte-compatible package fingerprints.
        assert!(
            resolution_packages
                .iter()
                .all(|package| package.fingerprint().is_none())
        );
        assert!(resolution_packages.iter().all(|package| {
            package
                .identities()
                .iter()
                .any(|identity| identity.key() == "rustc")
        }));
        assert!(
            resolution_packages
                .iter()
                .all(|package| package.identities().len() == 1),
            "the all-local fixture should expose only compiler identities"
        );
        let mut packages: Vec<_> = packages
            .into_iter()
            .map(DiscoveredPackage::into_parts)
            .collect();
        packages.sort_by(|a, b| a.name.cmp(&b.name));

        let names: Vec<&str> = packages
            .iter()
            .map(|package| package.name.as_deref().unwrap())
            .collect();
        assert_eq!(names, vec!["app", "fixture-ws", "lib-a", "lib-a-test-util"]);

        let app = &packages[0];
        assert_eq!(
            app.native_relationships,
            [Relationship::internal("lib-a", DependencyKind::Production)]
        );
        assert_eq!(
            app.manifest_path,
            root.join_components(&["crates", "app", "Cargo.toml"])
        );

        // The workspace aggregate is anchored at the root manifest
        // and depends on every crate.
        let workspace = &packages[1];
        assert_eq!(workspace.manifest_path, root.join_component(CARGO_TOML));
        let workspace_relationships = &workspace.native_relationships;
        assert_eq!(workspace_relationships.len(), 3);
        assert_eq!(
            workspace_relationships,
            &[
                Relationship::internal("app", DependencyKind::Production),
                Relationship::internal("lib-a", DependencyKind::Production),
                Relationship::internal("lib-a-test-util", DependencyKind::Production),
            ]
        );
    }

    /// A registry dependency redirected to a workspace member by a local
    /// `[patch]` is not declared with a `path`; discovery must still relate
    /// the crates so the member's sources are consumer cache inputs.
    #[tokio::test(flavor = "multi_thread")]
    async fn test_cargo_toolchain_relates_patched_registry_dependency_to_member() {
        let (_tmp, root) = tempdir_root();
        write(
            &root,
            &["Cargo.toml"],
            "[workspace]\nmembers = [\"crates/*\"]\nresolver = \"2\"\n\n[workspace.metadata]\n \
             name = \"fixture-ws\"\n\n[patch.crates-io]\nlib-a = { path = \"crates/lib-a\" }\n",
        );
        write(
            &root,
            &["crates", "app", "Cargo.toml"],
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \
             \"2021\"\n\n[dependencies]\n lib-a = \"0.1.0\"\n",
        );
        write(
            &root,
            &["crates", "app", "src", "main.rs"],
            "fn main() {}\n",
        );
        write(
            &root,
            &["crates", "lib-a", "Cargo.toml"],
            "[package]\nname = \"lib-a\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        write(&root, &["crates", "lib-a", "src", "lib.rs"], "");
        write(
            &root,
            &[CARGO_LOCK],
            r#"version = 4

[[package]]
name = "app"
version = "0.1.0"
dependencies = [
 "lib-a",
]

[[package]]
name = "lib-a"
version = "0.1.0"
"#,
        );

        let (packages, _, resolutions, _, _) = CargoContributor::new(root.clone())
            .discover_packages()
            .await
            .unwrap()
            .into_parts();
        let app = packages
            .into_iter()
            .map(DiscoveredPackage::into_parts)
            .find(|package| package.name.as_deref() == Some("app"))
            .unwrap();
        assert_eq!(
            app.native_relationships,
            [Relationship::internal("lib-a", DependencyKind::Production)]
        );
        let ExternalResolutionData::Resolved { completeness, .. } = resolutions[0].data() else {
            panic!("a patched workspace resolves through the lockfile");
        };
        assert_eq!(completeness, &ResolutionCompleteness::Complete);

        // `--no-deps` discovery has no resolved graph and cannot see the
        // patch, which is why its relationships are reported as unresolved.
        let workspace = discover_crates(&root).unwrap();
        assert!(!workspace.internal_relationships_resolved);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_cargo_toolchain_empty_without_manifest() {
        let (_tmp, root) = tempdir_root();
        let toolchain = CargoContributor::new(root);
        let (packages, roots, resolutions, changes, prune_domains) =
            toolchain.discover_packages().await.unwrap().into_parts();
        assert!(packages.is_empty());
        assert!(roots.is_empty());
        assert!(resolutions.is_empty());
        assert!(changes.is_empty());
        assert!(prune_domains.is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_cargo_toolchain_empty_for_memberless_workspace() {
        let (_tmp, root) = tempdir_root();
        write(&root, &["Cargo.toml"], "[workspace]\nmembers = []\n");

        let toolchain = CargoContributor::new(root);
        let (packages, roots, resolutions, changes, prune_domains) =
            toolchain.discover_packages().await.unwrap().into_parts();
        assert!(packages.is_empty());
        assert_eq!(roots.len(), 1);
        assert!(resolutions.is_empty());
        assert!(changes.is_empty());
        assert!(prune_domains.is_empty());
    }

    #[rustfmt::skip]
    fn task_context<'a>(
        _toolchain: &CargoContributor,
        root: &'a AbsoluteSystemPath,
        name: &str,
        directory: &'a str,
    ) -> crate::package_graph::PackageTaskContext<'a> {
        let kind = if directory.is_empty() {
            crate::package_graph::PackageTaskContextKind::Aggregate
        } else {
            crate::package_graph::PackageTaskContextKind::Package
        };
        let cargo_kind = if directory.is_empty() {
            CargoPackageKind::Workspace
        } else if name == "app" {
            CargoPackageKind::Entrypoint
        } else {
            CargoPackageKind::Library
        };
        let deliverables = if cargo_kind == CargoPackageKind::Entrypoint {
            vec![Deliverable {
                name: name.to_string(),
                kind: DeliverableKind::Bin,
            }]
        } else {
            Vec::new()
        };
        let details = CargoPackageDetails {
            kind: cargo_kind,
            deliverables,
            manifest_alters_output_layout: false,
        };
        let native_tasks = Some(native_tasks_for_package(&details, name));
        let task_contract = (kind == crate::package_graph::PackageTaskContextKind::Package).then(|| {
            crate::task_contracts::ScopeTaskContract::derived(
                ToolchainId::RUST,
                None,
                std::collections::BTreeMap::new(),
                std::collections::BTreeMap::new(),
            )
            .with_dependency_source_inputs(
                crate::task_contracts::DependencySourceInputs::Include,
            )
        });
        crate::package_graph::PackageTaskContext::new_for_test_with_native_tasks(
            name.into(),
            root,
            turbopath::AnchoredSystemPath::new(directory).unwrap(),
            kind,
            Some(&ToolchainId::RUST),
            native_tasks,
            task_contract,
        )
    }

    fn os_args(args: &[&str]) -> Vec<std::ffi::OsString> {
        args.iter().map(std::ffi::OsString::from).collect()
    }

    fn resolve_cargo_cmd(
        context: &crate::package_graph::PackageTaskContext<'_>,
        task: &str,
        pass_through_args: Option<&[String]>,
        override_command: Option<&[String]>,
    ) -> Option<crate::toolchain::TaskCommand> {
        let cargo_binary = override_command
            .is_none()
            .then(|| which::which("cargo").ok())
            .flatten();
        if let Some(native_task) = context.native_tasks().get(task) {
            return crate::native_tasks::resolve_task_command(
                context,
                native_task,
                None,
                None,
                cargo_binary.as_deref(),
                pass_through_args,
                override_command,
            )
            .unwrap();
        }
        let override_command = override_command?;
        let serial_group = (override_command.first().map(String::as_str) == Some("cargo"))
            .then(|| "cargo".to_string());
        crate::toolchain::override_task_command(
            context,
            override_command,
            pass_through_args,
            serial_group,
        )
    }

    #[rustfmt::skip]
    #[tokio::test(flavor = "multi_thread")]
    async fn test_cargo_task_commands() {
        let (_tmp, root) = tempdir_root();
        write_fixture_workspace(&root);

        let toolchain = CargoContributor::new(root.clone());
        let app_context = task_context(&toolchain, &root, "app", "crates/app");
        let lib_a_context = task_context(&toolchain, &root, "lib-a", "crates/lib-a");
        let workspace_context = task_context(&toolchain, &root, "fixture-ws", "");

        // Entrypoint build: scoped to the crate, serialized on the cargo
        // group, run from the workspace root.
        let cmd = resolve_cargo_cmd(&app_context, "build", None, None)
            .expect("entrypoint build resolves");
        assert_eq!(cmd.args, os_args(&["build", "--package=app", "--locked"]));
        assert_eq!(cmd.cwd, root);
        assert_eq!(cmd.serial_group.as_deref(), Some("cargo"));

        // `run` is exempt from the serial group and forwards pass-through
        // args to the binary after `--`.
        let cmd = resolve_cargo_cmd(&app_context, "dev", Some(&["--port".to_string()]), None).expect("entrypoint dev resolves to cargo run");
        assert_eq!(
            cmd.args,
            os_args(&["run", "--package=app", "--locked", "--", "--port"])
        );
        assert_eq!(cmd.serial_group, None);

        // Other subcommands attach pass-through args as cargo flags, no
        // separator.
        let cmd = resolve_cargo_cmd(
                &app_context,
                "build",
                Some(&["--release".to_string()]),
                None,
            ).expect("entrypoint build resolves");
        assert_eq!(
            cmd.args,
            os_args(&["build", "--package=app", "--locked", "--release"])
        );

        // A filtered library build resolves directly to that package.
        let cmd = resolve_cargo_cmd(&lib_a_context, "build", None, None)
            .expect("library build resolves");
        assert_eq!(cmd.args, os_args(&["build", "--package=lib-a", "--locked"]));
        let cmd = resolve_cargo_cmd(&lib_a_context, "test", None, None)
            .expect("library test resolves");
        assert_eq!(cmd.args, os_args(&["test", "--package=lib-a", "--locked"]));
        let cmd = resolve_cargo_cmd(&app_context, "check", None, None)
            .expect("entrypoint check resolves");
        assert_eq!(cmd.args, os_args(&["check", "--package=app", "--locked"]));
        let cmd = resolve_cargo_cmd(
                &lib_a_context,
                "format",
                Some(&["--check".to_string()]),
                None,
            ).expect("library format resolves");
        assert_eq!(cmd.args, os_args(&["fmt", "--package=lib-a", "--", "--check"]));
        assert_eq!(cmd.serial_group, None);

        // The workspace package runs verification verbs at workspace scope.
        let cmd = resolve_cargo_cmd(&workspace_context, "lint", None, None)
            .expect("workspace lint resolves to clippy");
        assert_eq!(cmd.args, os_args(&["clippy", "--workspace", "--locked"]));
        assert_eq!(cmd.serial_group.as_deref(), Some("cargo"));
        let cmd = resolve_cargo_cmd(&workspace_context, "format", None, None)
            .expect("workspace format resolves");
        assert_eq!(cmd.args, os_args(&["fmt", "--all"]));
        assert_eq!(cmd.serial_group, None);

        // Harness-forwarding subcommands separate pass-through args with
        // `--`; e.g. `turbo test -- --nocapture` reaches the test harness.
        let cmd = resolve_cargo_cmd(
                &workspace_context,
                "test",
                Some(&["--nocapture".to_string()]),
                None,
            ).expect("workspace test resolves");
        assert_eq!(
            cmd.args,
            os_args(&["test", "--workspace", "--locked", "--", "--nocapture"])
        );
        assert!(
            resolve_cargo_cmd(&workspace_context, "build", None, None)
                .is_none(),
            "workspace-wide build would duplicate entrypoint builds"
        );

        // Display strings derive from the same tables.
        assert_eq!(app_context.native_tasks().get("build").and_then(|t| t.display()), Some("cargo build --package=app --locked"));
        assert_eq!(workspace_context.native_tasks().get("test").and_then(|t| t.display()), Some("cargo test --workspace --locked"));
        assert_eq!(lib_a_context.native_tasks().get("test").and_then(|t| t.display()), Some("cargo test --package=lib-a --locked"));
        assert_eq!(workspace_context.native_tasks().get("format").and_then(|t| t.display()), Some("cargo fmt --all"));
        assert_eq!(lib_a_context.native_tasks().get("format").and_then(|t| t.display()), Some("cargo fmt --package=lib-a"));
        assert_eq!(
            lib_a_context.native_tasks().get("build").and_then(|t| t.display()),
            Some("cargo build --package=lib-a --locked")
        );

        let app_build = app_context.native_tasks().get("build").unwrap().contract();
        let library_build = lib_a_context.native_tasks().get("build").unwrap().contract();
        let workspace_build = workspace_context.native_tasks().get("build").unwrap().contract();
        assert_eq!(app_context.native_tasks().get("run").unwrap().contract().defaults().cache, Some(false));
        assert_eq!(app_context.native_tasks().get("dev").unwrap().contract().defaults().cache, Some(false));
        assert_eq!(app_build.defaults().cache, None);
        assert_eq!(workspace_context.native_tasks().get("test").unwrap().contract().defaults().cache, None);
        assert_eq!(lib_a_context.native_tasks().get("test").unwrap().contract().defaults().cache, None);
        assert_eq!(workspace_context.native_tasks().get("format").unwrap().contract().defaults().cache, Some(false));
        assert_eq!(lib_a_context.native_tasks().get("format").unwrap().contract().defaults().cache, Some(false));
        assert_eq!(library_build.defaults().cache, Some(false));
        assert!(app_build.derives_io());
        assert_eq!(
            app_context
                .native_tasks()
                .override_serial_group(&["cargo".to_string(), "fuzz".to_string()]),
            Some("cargo".to_string())
        );
        assert_eq!(
            app_context
                .native_tasks()
                .override_serial_group(&["./script".to_string()]),
            None
        );

        assert_eq!(
            app_build.entrypoint(),
            Some(crate::task_contracts::TaskEntrypoint::Preferred)
        );
        assert_eq!(
            library_build.entrypoint(),
            Some(crate::task_contracts::TaskEntrypoint::Candidate)
        );
        assert_eq!(
            workspace_build.entrypoint(),
            Some(crate::task_contracts::TaskEntrypoint::Excluded)
        );
        assert_eq!(
            workspace_context.native_tasks().get("test").unwrap().contract().entrypoint(),
            Some(crate::task_contracts::TaskEntrypoint::PreferredOnly)
        );
        assert_eq!(
            workspace_context.native_tasks().get("format").unwrap().contract().entrypoint(),
            Some(crate::task_contracts::TaskEntrypoint::PreferredOnly)
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_cargo_command_override_frame() {
        let (_tmp, root) = tempdir_root();
        write_fixture_workspace(&root);

        let toolchain = CargoContributor::new(root.clone());
        toolchain.discover_packages().await.unwrap();

        let lib_a_context = task_context(&toolchain, &root, "lib-a", "crates/lib-a");
        let workspace_context = task_context(&toolchain, &root, "fixture-ws", "");

        // An override applies to any crate and any task. cwd is the package's
        // directory, and an argv still invoking cargo keeps the serial group
        // (the group
        // exists because of cargo's build-directory lock).
        let override_argv = vec!["cargo".to_string(), "fuzz".to_string(), "run".to_string()];
        let cmd = resolve_cargo_cmd(&lib_a_context, "fuzz", None, Some(&override_argv))
            .expect("override defines the task for a library crate");
        assert_eq!(cmd.program, std::ffi::OsString::from("cargo"));
        assert_eq!(cmd.args, os_args(&["fuzz", "run"]));
        assert_eq!(cmd.cwd, root.join_components(&["crates", "lib-a"]));
        assert_eq!(cmd.serial_group.as_deref(), Some("cargo"));

        // A non-cargo argv drops the group; pass-through args append
        // verbatim (no separator injection). Overrides must not require the
        // cargo binary, even for tasks present in the native catalog.
        let override_argv = vec!["./scripts/test.sh".to_string()];
        let cmd = resolve_cargo_cmd(
            &workspace_context,
            "test",
            Some(&["--fast".to_string()]),
            Some(&override_argv),
        )
        .expect("override resolves");
        assert_eq!(cmd.program, std::ffi::OsString::from("./scripts/test.sh"));
        assert_eq!(cmd.args, os_args(&["--fast"]));
        // The workspace package's directory is the repo root.
        assert_eq!(cmd.cwd, root);
        assert_eq!(cmd.serial_group, None);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_lint_and_format_inputs_include_tool_config_above_crates() {
        let (_tmp, root) = tempdir_root();
        write_fixture_workspace(&root);
        let toolchain = CargoContributor::new(root.clone());
        let discovered = toolchain.discover_packages().await.unwrap();
        let contracts: HashMap<_, _> = discovered
            .packages()
            .iter()
            .cloned()
            .filter_map(|package| {
                let parts = package.into_parts();
                Some((parts.name?, parts.task_contract?))
            })
            .collect();
        let app_ctx = task_context(&toolchain, &root, "app", "crates/app");
        let lib_ctx = task_context(&toolchain, &root, "lib-a", "crates/lib-a");
        let workspace_ctx = task_context(&toolchain, &root, "fixture-ws", "");
        let environment = toolchain::TaskIOEnvironment::default();
        let context = toolchain::TaskIOContext {
            task_args: None,
            environment: &environment,
        };

        let lint = contracts["app"]
            .derived_task_io(
                &app_ctx,
                "lint",
                "../..",
                std::slice::from_ref(&lib_ctx),
                true,
                &context,
            )
            .unwrap();
        for glob in [
            "../../clippy.toml",
            "../../.clippy.toml",
            "../../crates/clippy.toml",
            "../../crates/.clippy.toml",
        ] {
            assert!(lint.input_globs.contains(&glob.to_string()), "{glob}");
        }
        assert!(lint.env.contains(&"CLIPPY_CONF_DIR".to_string()));
        assert!(
            !lint.input_globs.iter().any(|glob| glob.contains("rustfmt")),
            "{:?}",
            lint.input_globs
        );

        let workspace_lint = contracts["fixture-ws"]
            .derived_task_io(
                &workspace_ctx,
                "lint",
                "",
                &[app_ctx.clone(), lib_ctx.clone()],
                true,
                &context,
            )
            .unwrap();
        for glob in ["clippy.toml", "crates/clippy.toml", "crates/.clippy.toml"] {
            assert!(
                workspace_lint.input_globs.contains(&glob.to_string()),
                "{glob}"
            );
        }

        let format = contracts["app"]
            .derived_task_io(&app_ctx, "format", "../..", &[], true, &context)
            .unwrap();
        for glob in ["../../rustfmt.toml", "../../crates/.rustfmt.toml"] {
            assert!(format.input_globs.contains(&glob.to_string()), "{glob}");
        }

        // Clippy lints local dependencies too, so configuration above a
        // dependency in another subtree applies; rustfmt formats only the crate.
        let distant_dependency = task_context(&toolchain, &root, "lib-a", "libs/lib-a");
        let lint = contracts["app"]
            .derived_task_io(
                &app_ctx,
                "lint",
                "../..",
                std::slice::from_ref(&distant_dependency),
                true,
                &context,
            )
            .unwrap();
        assert!(
            lint.input_globs
                .contains(&"../../libs/clippy.toml".to_string()),
            "{:?}",
            lint.input_globs
        );
        let format = contracts["app"]
            .derived_task_io(
                &app_ctx,
                "format",
                "../..",
                std::slice::from_ref(&distant_dependency),
                true,
                &context,
            )
            .unwrap();
        assert!(
            !format
                .input_globs
                .iter()
                .any(|glob| glob.starts_with("../../libs/") && glob.ends_with("rustfmt.toml")),
            "{:?}",
            format.input_globs
        );

        let build = contracts["app"]
            .derived_task_io(&app_ctx, "build", "../..", &[lib_ctx], true, &context)
            .unwrap();
        assert!(
            !build
                .input_globs
                .iter()
                .any(|glob| glob.contains("clippy") || glob.contains("rustfmt")),
            "{:?}",
            build.input_globs
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_cargo_derived_task_io() {
        let (_tmp, root) = tempdir_root();
        write_fixture_workspace(&root);

        let toolchain = CargoContributor::new(root.clone());
        let discovered = toolchain.discover_packages().await.unwrap();
        let contracts: HashMap<_, _> = discovered
            .packages()
            .iter()
            .cloned()
            .filter_map(|package| {
                let parts = package.into_parts();
                Some((parts.name?, parts.task_contract?))
            })
            .collect();
        let app_contract = &contracts["app"];
        let library_contract = &contracts["lib-a"];
        let workspace_contract = &contracts["fixture-ws"];

        let app_ctx = task_context(&toolchain, &root, "app", "crates/app");
        let lib_ctx = task_context(&toolchain, &root, "lib-a", "crates/lib-a");
        let test_util_ctx = task_context(
            &toolchain,
            &root,
            "lib-a-test-util",
            "crates/lib-a-test-util",
        );
        let workspace_ctx = task_context(&toolchain, &root, "fixture-ws", "");
        let environment = toolchain::TaskIOEnvironment::default();
        let context = toolchain::TaskIOContext {
            task_args: None,
            environment: &environment,
        };

        // defines_task mirrors the verb tables.
        assert!(app_ctx.native_tasks().defines("build"));
        assert!(app_ctx.native_tasks().defines("test"));
        assert!(lib_ctx.native_tasks().defines("test"));
        assert!(lib_ctx.native_tasks().defines("build"));
        assert!(workspace_ctx.native_tasks().defines("test"));

        // Entrypoint build with automatic inputs: workspace files + the
        // dependency crate closure as inputs (own sources via default
        // hashing), deliverables as outputs.
        let deps = [lib_ctx.clone()];
        let io = app_contract
            .derived_task_io(&app_ctx, "build", "../..", &deps, true, &context)
            .expect("entrypoint build derives IO");
        let mut unidentified_workspace = output_test_workspace(&root);
        unidentified_workspace.compiler_identified = false;
        unidentified_workspace.host_target = None;
        unidentified_workspace.supported_targets.clear();
        let unidentified_contract = CargoTaskContract::new(
            root.clone(),
            output_test_package(),
            Some(unidentified_workspace),
        );
        let unidentified_io = unidentified_contract
            .derived_task_io(&app_ctx, "build", "../..", &deps, true, &context)
            .expect("entrypoint build remains runnable without compiler identity");
        assert_eq!(
            unidentified_io.input_safety,
            toolchain::DerivedInputSafety::Untracked
        );
        assert_eq!(
            unidentified_io.cache_reason.as_deref(),
            Some("Turborepo could not identify the Rust compiler")
        );
        assert_eq!(
            unidentified_io.outputs,
            toolchain::DerivedOutputs::Unavailable
        );
        assert!(
            !io.input_globs
                .iter()
                .any(|glob| glob.contains("Cargo.lock")),
            "Cargo.lock is hashed via per-crate closures, not as a raw input: {:?}",
            io.input_globs
        );
        assert!(
            io.input_globs
                .contains(&"../../rust-toolchain.toml".to_string())
        );
        assert!(
            io.input_globs
                .contains(&"../../crates/lib-a/**".to_string()),
            "dependency crate sources are inputs, got {:?}",
            io.input_globs
        );
        assert!(
            io.input_globs
                .contains(&"!../../crates/lib-a/.turbo/**".to_string()),
            "dependency crate task logs are excluded, got {:?}",
            io.input_globs
        );
        for exclusion in [
            "!../../crates/lib-a/.git/**",
            "!../../crates/lib-a/**/node_modules/**",
        ] {
            assert!(
                io.input_globs.contains(&exclusion.to_string()),
                "tool-managed directories in dependency crates are excluded, got {:?}",
                io.input_globs
            );
        }
        assert_eq!(io.package_default_inputs, Some(true));
        assert!(io.env.contains(&"RUSTC_WRAPPER".to_string()));
        assert!(!io.env.contains(&"RUSTUP_HOME".to_string()));
        assert!(io.env.contains(&"RUSTUP_TOOLCHAIN".to_string()));
        assert!(io.env.contains(&"CARGO_ENCODED_RUSTFLAGS".to_string()));
        assert!(io.env.contains(&"CARGO_PROFILE_*".to_string()));
        assert!(io.env.contains(&"CARGO_TARGET_*_*".to_string()));
        assert!(io.env.contains(&"CC_*".to_string()));
        assert!(io.env.contains(&"TARGET_CFLAGS".to_string()));

        let custom_toolchain = ToolchainId::new("custom-cargo-producer");
        let custom_dependency =
            crate::package_graph::PackageTaskContext::new_for_test_with_native_tasks(
                "custom-dep".into(),
                &root,
                turbopath::AnchoredSystemPath::new("crates/custom-dep").unwrap(),
                crate::package_graph::PackageTaskContextKind::Package,
                Some(&custom_toolchain),
                None,
                Some(
                    crate::task_contracts::ScopeTaskContract::derived(
                        custom_toolchain.clone(),
                        None,
                        std::collections::BTreeMap::new(),
                        std::collections::BTreeMap::new(),
                    )
                    .with_dependency_source_inputs(
                        crate::task_contracts::DependencySourceInputs::Include,
                    ),
                ),
            );
        let unclassified_rust_dependency =
            crate::package_graph::PackageTaskContext::new_for_test_with_native_tasks(
                "rust-by-id-only".into(),
                &root,
                turbopath::AnchoredSystemPath::new("crates/rust-by-id-only").unwrap(),
                crate::package_graph::PackageTaskContextKind::Package,
                Some(&ToolchainId::RUST),
                None,
                None,
            );
        let capability_io = app_contract
            .derived_task_io(
                &app_ctx,
                "build",
                "../..",
                &[custom_dependency, unclassified_rust_dependency],
                true,
                &context,
            )
            .unwrap();
        assert!(
            capability_io
                .input_globs
                .contains(&"../../crates/custom-dep/**".to_string())
        );
        assert!(
            !capability_io
                .input_globs
                .iter()
                .any(|glob| glob.contains("rust-by-id-only"))
        );
        assert_eq!(
            capability_io.input_safety,
            toolchain::DerivedInputSafety::Untracked
        );
        let excluded_dependency =
            crate::package_graph::PackageTaskContext::new_for_test_with_native_tasks(
                "generated-scope".into(),
                &root,
                turbopath::AnchoredSystemPath::new("generated/scope").unwrap(),
                crate::package_graph::PackageTaskContextKind::Package,
                Some(&custom_toolchain),
                None,
                Some(
                    crate::task_contracts::ScopeTaskContract::derived(
                        custom_toolchain.clone(),
                        None,
                        std::collections::BTreeMap::new(),
                        std::collections::BTreeMap::new(),
                    )
                    .with_dependency_source_inputs(
                        crate::task_contracts::DependencySourceInputs::Exclude,
                    ),
                ),
            );
        let excluded_io = app_contract
            .derived_task_io(
                &app_ctx,
                "build",
                "../..",
                &[excluded_dependency],
                true,
                &context,
            )
            .unwrap();
        assert!(
            !excluded_io
                .input_globs
                .iter()
                .any(|glob| glob.contains("generated/scope"))
        );
        assert_eq!(
            excluded_io.input_safety,
            toolchain::DerivedInputSafety::Tracked
        );
        let toolchain::DerivedOutputs::Resolved(outputs) = &io.outputs else {
            panic!("Cargo host outputs must remain resolved");
        };
        let (_, host_target) = rustc_info(&root, &ProbeEnv::default()).unwrap();
        let platform = target_platform(&host_target).unwrap();
        let basename = deliverable_basename(
            &Deliverable {
                name: "app".to_string(),
                kind: DeliverableKind::Bin,
            },
            platform,
        );
        assert_eq!(outputs, &[format!("../../target/debug/{basename}")]);
        assert!(outputs.iter().all(|output| !output.contains('*')));

        let unsupported_target = ["--target=thumbv7em-none-eabihf".to_string()];
        let unsupported_context = toolchain::TaskIOContext {
            task_args: Some(&unsupported_target),
            environment: &environment,
        };
        let unsupported = app_contract
            .derived_task_io(
                &app_ctx,
                "build",
                "../..",
                &deps,
                true,
                &unsupported_context,
            )
            .expect("entrypoint build derives IO");
        assert_eq!(unsupported.outputs, toolchain::DerivedOutputs::Unavailable);

        // Explicit inputs without $TURBO_DEFAULT$: workspace files still
        // apply, but no closure globs and no default-hashing override.
        let io = app_contract
            .derived_task_io(&app_ctx, "build", "../..", &deps, false, &context)
            .expect("entrypoint build derives IO");
        assert!(io.input_globs.contains(&"../../Cargo.toml".to_string()));
        assert!(!io.input_globs.iter().any(|glob| glob.contains("lib-a")));
        assert_eq!(io.package_default_inputs, None);

        // Non-build entrypoint verbs cache no deliverables.
        let io = app_contract
            .derived_task_io(&app_ctx, "dev", "../..", &deps, true, &context)
            .expect("entrypoint dev derives IO");
        assert_eq!(io.outputs, toolchain::DerivedOutputs::Resolved(Vec::new()));

        // The workspace package hashes crate directories instead of the
        // repo root's default file set.
        let deps = [app_ctx.clone(), lib_ctx.clone()];
        let io = workspace_contract
            .derived_task_io(&workspace_ctx, "test", "", &deps, true, &context)
            .expect("workspace test derives IO");
        assert_eq!(io.package_default_inputs, Some(false));
        assert!(io.input_globs.contains(&"crates/app/**".to_string()));
        assert!(io.input_globs.contains(&"crates/lib-a/**".to_string()));
        assert!(io.input_globs.contains(&"Cargo.toml".to_string()));
        assert_eq!(io.outputs, toolchain::DerivedOutputs::Resolved(Vec::new()));

        // Library verification hashes dev dependencies even when their cycle
        // prevents them from appearing in the package graph.
        let cycle_inputs = [test_util_ctx];
        let io = library_contract
            .derived_task_io(&lib_ctx, "test", "../..", &cycle_inputs, true, &context)
            .expect("library test derives IO");
        assert_eq!(io.package_default_inputs, Some(true));
        assert!(
            io.input_globs
                .contains(&"../../crates/lib-a-test-util/**".to_string()),
            "dev-dependency sources are inputs, got {:?}",
            io.input_globs
        );
        assert_eq!(io.outputs, toolchain::DerivedOutputs::Resolved(Vec::new()));

        // Library build artifacts are Cargo-internal and cannot be restored as
        // stable Turborepo outputs, so implicit caching fails closed.
        let io = library_contract
            .derived_task_io(&lib_ctx, "build", "../..", &cycle_inputs, true, &context)
            .expect("library build derives IO");
        assert_eq!(io.package_default_inputs, Some(true));
        assert_eq!(io.outputs, toolchain::DerivedOutputs::Unavailable);
    }

    #[test]
    fn static_manifest_discovery_expands_members_excludes_and_path_members() {
        let (_tmp, root) = tempdir_root();
        write(
            &root,
            &[CARGO_TOML],
            r#"
[package]
name = "root-package"
version = "0.1.0"
edition = "2021"

[workspace]
members = ["crates/*"]
exclude = ["crates/excluded", "support/excluded"]

[workspace.metadata]
name = "cargo-workspace"
"#,
        );
        write(&root, &["src", "lib.rs"], "");
        write(
            &root,
            &["crates", "app", CARGO_TOML],
            r#"
[package]
name = "app"
version = "0.1.0"
edition = "2021"

[dependencies]
automatic = { path = "../../support/automatic" }
"#,
        );
        write(&root, &["crates", "app", "src", "lib.rs"], "");
        write(
            &root,
            &["support", "automatic", CARGO_TOML],
            r#"
[package]
name = "automatic"
version = "0.1.0"
edition = "2021"

[dependencies]
transitive = { path = "../transitive" }
excluded = { path = "../excluded" }
"#,
        );
        write(&root, &["support", "automatic", "src", "lib.rs"], "");
        write(
            &root,
            &["support", "transitive", CARGO_TOML],
            "[package]\nname = \"transitive\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        write(&root, &["support", "transitive", "src", "lib.rs"], "");
        write(
            &root,
            &["support", "excluded", CARGO_TOML],
            "[package]\nname = \"excluded\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        write(&root, &["support", "excluded", "src", "lib.rs"], "");
        write(
            &root,
            &["crates", "excluded", CARGO_TOML],
            "[package]\nname = \"glob-excluded\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        write(&root, &["crates", "excluded", "src", "lib.rs"], "");

        let workspace = discover_crates_from_manifests(&root).unwrap();
        assert_eq!(workspace.name.as_deref(), Some("cargo-workspace"));
        assert!(workspace.has_packages);
        let mut names = workspace
            .crates
            .iter()
            .map(|cargo_crate| cargo_crate.name.as_str())
            .collect::<Vec<_>>();
        names.sort();
        assert_eq!(names, ["app", "automatic", "root-package", "transitive"]);
        assert!(
            workspace
                .crates
                .iter()
                .all(|cargo_crate| cargo_crate.name != "excluded"),
            "an excluded automatic path dependency must not become a member"
        );
        let app = workspace
            .crates
            .iter()
            .find(|cargo_crate| cargo_crate.name == "app")
            .unwrap();
        assert_eq!(
            app.relationships,
            [Relationship::internal(
                "automatic",
                DependencyKind::Production
            )]
        );
        let automatic = workspace
            .crates
            .iter()
            .find(|cargo_crate| cargo_crate.name == "automatic")
            .unwrap();
        assert_eq!(
            automatic.relationships,
            [Relationship::internal(
                "transitive",
                DependencyKind::Production
            )]
        );
        assert!(
            workspace
                .crates
                .iter()
                .any(|cargo_crate| cargo_crate.manifest_path == root.join_component(CARGO_TOML))
        );
    }

    #[test]
    fn static_manifest_dependencies_use_workspace_paths_renames_and_target_kinds() {
        let (_tmp, root) = tempdir_root();
        write(
            &root,
            &[CARGO_TOML],
            r#"
[workspace]
members = ["crates/app"]

[workspace.dependencies]
renamed = { package = "actual", path = "crates/actual" }

[workspace.metadata]
name = "cargo-workspace"
"#,
        );
        write(
            &root,
            &["crates", "app", CARGO_TOML],
            r#"
[package]
name = "app"
version = "0.1.0"
edition = "2021"

[dependencies]
renamed = { workspace = true }

[build-dependencies]
build-dependency = { path = "../build-dependency" }

[target.'cfg(unix)'.dependencies]
target-production = { path = "../target-production" }
target-optional = { path = "../target-optional", optional = true }

[target.'cfg(unix)'.dev-dependencies]
target-development = { path = "../target-development" }
"#,
        );
        for name in [
            "actual",
            "build-dependency",
            "target-production",
            "target-optional",
            "target-development",
        ] {
            write(
                &root,
                &["crates", name, CARGO_TOML],
                &format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"),
            );
            write(&root, &["crates", name, "src", "lib.rs"], "");
        }

        let workspace = discover_crates_from_manifests(&root).unwrap();
        let app = workspace
            .crates
            .iter()
            .find(|cargo_crate| cargo_crate.name == "app")
            .unwrap();
        assert_eq!(
            app.relationships,
            [
                Relationship::internal("actual", DependencyKind::Production),
                Relationship::internal("build-dependency", DependencyKind::Production),
                Relationship::internal("target-development", DependencyKind::Development),
                Relationship::internal("target-optional", DependencyKind::Optional),
                Relationship::internal("target-production", DependencyKind::Production),
            ]
        );
    }

    /// Cargo accepts every dependency table in two spellings: a `[table]`
    /// section or an inline `key = { ... }` table. Both spellings of the same
    /// manifests must discover identically, and the expectations are pinned
    /// explicitly so a regression that breaks both spellings equally cannot
    /// pass the parity comparison silently.
    #[test]
    fn static_manifest_dependencies_match_inline_and_table_workspace_and_member_forms() {
        let (_tmp, root) = tempdir_root();
        let write_root_and_member = |root_manifest: &str, app_manifest: &str| {
            write(&root, &[CARGO_TOML], root_manifest);
            write(&root, &["crates", "app", CARGO_TOML], app_manifest);
        };
        write_root_and_member(
            r#"
[workspace]
members = ["crates/app"]

[workspace.dependencies]
renamed = { package = "actual", path = "crates/actual" }

[workspace.metadata]
name = "cargo-workspace"

[package]
name = "root-package"
version = "0.1.0"
edition = "2021"

[dependencies]
root-normal = { path = "crates/root-normal" }

[dev-dependencies]
root-dev = { path = "crates/root-dev" }

[build-dependencies]
root-build = { path = "crates/root-build" }
"#,
            r#"
[package]
name = "app"
version = "0.1.0"
edition = "2021"

[dependencies]
renamed = { workspace = true }
app-normal = { path = "../app-normal" }

[dev-dependencies]
app-dev = { path = "../app-dev" }

[build-dependencies]
app-build = { path = "../app-build" }
"#,
        );
        for name in [
            "actual",
            "app-build",
            "app-dev",
            "app-normal",
            "root-build",
            "root-dev",
            "root-normal",
        ] {
            write(
                &root,
                &["crates", name, CARGO_TOML],
                &format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"),
            );
            write(&root, &["crates", name, "src", "lib.rs"], "");
        }
        write(&root, &["crates", "app", "src", "lib.rs"], "");

        let assert_expected = |workspace: &DiscoveredWorkspace| {
            assert_eq!(workspace.name.as_deref(), Some("cargo-workspace"));
            assert!(workspace.has_packages);
            let mut names = workspace
                .crates
                .iter()
                .map(|cargo_crate| cargo_crate.name.as_str())
                .collect::<Vec<_>>();
            names.sort();
            assert_eq!(
                names,
                [
                    "actual",
                    "app",
                    "app-build",
                    "app-dev",
                    "app-normal",
                    "root-build",
                    "root-dev",
                    "root-normal",
                    "root-package",
                ]
            );
            let app = workspace
                .crates
                .iter()
                .find(|cargo_crate| cargo_crate.name == "app")
                .unwrap();
            assert_eq!(
                app.relationships,
                [
                    Relationship::internal("actual", DependencyKind::Production),
                    Relationship::internal("app-build", DependencyKind::Production),
                    Relationship::internal("app-dev", DependencyKind::Development),
                    Relationship::internal("app-normal", DependencyKind::Production),
                ]
            );
            let root_package = workspace
                .crates
                .iter()
                .find(|cargo_crate| cargo_crate.name == "root-package")
                .unwrap();
            assert_eq!(
                root_package.relationships,
                [
                    Relationship::internal("root-build", DependencyKind::Production),
                    Relationship::internal("root-dev", DependencyKind::Development),
                    Relationship::internal("root-normal", DependencyKind::Production),
                ]
            );
        };

        let table_form = discover_crates_from_manifests(&root).unwrap();
        assert_expected(&table_form);

        // Rewrite the same manifest paths with the inline spellings: the
        // workspace dependency view, the root member's dependency tables, and
        // the member's dependency tables all become inline tables.
        write_root_and_member(
            r#"
dependencies = { root-normal = { path = "crates/root-normal" } }
dev-dependencies = { root-dev = { path = "crates/root-dev" } }
build-dependencies = { root-build = { path = "crates/root-build" } }

[workspace]
members = ["crates/app"]
dependencies = { renamed = { package = "actual", path = "crates/actual" } }

[workspace.metadata]
name = "cargo-workspace"

[package]
name = "root-package"
version = "0.1.0"
edition = "2021"
"#,
            r#"
dependencies = { renamed = { workspace = true }, app-normal = { path = "../app-normal" } }
dev-dependencies = { app-dev = { path = "../app-dev" } }
build-dependencies = { app-build = { path = "../app-build" } }

[package]
name = "app"
version = "0.1.0"
edition = "2021"
"#,
        );
        let inline_form = discover_crates_from_manifests(&root).unwrap();
        assert_expected(&inline_form);

        assert_eq!(inline_form.crates, table_form.crates);
    }

    /// The target-conditional tables nest three levels deep (`target`, each
    /// selector, the selector's dependency tables), and every level accepts
    /// the inline spelling. Both spellings must discover identically.
    #[test]
    fn static_manifest_dependencies_match_inline_and_table_target_forms() {
        let (_tmp, root) = tempdir_root();
        write(
            &root,
            &[CARGO_TOML],
            r#"
[workspace]
members = ["crates/app"]

[workspace.metadata]
name = "cargo-workspace"
"#,
        );
        let write_app = |manifest: &str| {
            write(&root, &["crates", "app", CARGO_TOML], manifest);
        };
        write_app(
            r#"
[package]
name = "app"
version = "0.1.0"
edition = "2021"

[target.'cfg(unix)'.dependencies]
target-normal = { path = "../target-normal" }
target-optional = { path = "../target-optional", optional = true }

[target.'cfg(windows)'.dev-dependencies]
target-dev = { path = "../target-dev" }

[target.'cfg(windows)'.build-dependencies]
target-build = { path = "../target-build" }
"#,
        );
        for name in [
            "target-build",
            "target-dev",
            "target-normal",
            "target-optional",
        ] {
            write(
                &root,
                &["crates", name, CARGO_TOML],
                &format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"),
            );
            write(&root, &["crates", name, "src", "lib.rs"], "");
        }
        let assert_expected = |workspace: &DiscoveredWorkspace| {
            assert_eq!(workspace.name.as_deref(), Some("cargo-workspace"));
            assert!(workspace.has_packages);
            let mut names = workspace
                .crates
                .iter()
                .map(|cargo_crate| cargo_crate.name.as_str())
                .collect::<Vec<_>>();
            names.sort();
            assert_eq!(
                names,
                [
                    "app",
                    "target-build",
                    "target-dev",
                    "target-normal",
                    "target-optional"
                ]
            );
            let app = workspace
                .crates
                .iter()
                .find(|cargo_crate| cargo_crate.name == "app")
                .unwrap();
            assert_eq!(
                app.relationships,
                [
                    Relationship::internal("target-build", DependencyKind::Production),
                    Relationship::internal("target-dev", DependencyKind::Development),
                    Relationship::internal("target-normal", DependencyKind::Production),
                    Relationship::internal("target-optional", DependencyKind::Optional),
                ]
            );
        };

        let table_form = discover_crates_from_manifests(&root).unwrap();
        assert_expected(&table_form);

        // Inline tables cannot span lines in TOML, so the entire `target`
        // nesting is a single key: the outer table, each selector's view, and
        // the selector's dependency tables are all inline tables.
        write_app(
            r#"
target = { 'cfg(unix)' = { dependencies = { target-normal = { path = "../target-normal" }, target-optional = { path = "../target-optional", optional = true } } }, 'cfg(windows)' = { dev-dependencies = { target-dev = { path = "../target-dev" } }, build-dependencies = { target-build = { path = "../target-build" } } } }

[package]
name = "app"
version = "0.1.0"
edition = "2021"
"#,
        );
        let inline_form = discover_crates_from_manifests(&root).unwrap();
        assert_expected(&inline_form);

        assert_eq!(inline_form.crates, table_form.crates);
    }

    /// The inventory reports scope identity only: member names, their
    /// manifests, and the aggregate. Manifest parsing only — no Cargo, rustc,
    /// or `which` subprocess.
    #[test]
    fn test_package_scope_inventory_reports_members_and_aggregate() {
        let (_tmp, root) = tempdir_root();
        write_fixture_workspace(&root);

        let (members, aggregate) = package_scope_inventory(&root)
            .expect("the inventory must not require cargo or rustc")
            .expect("a workspace with crates has an aggregate scope");
        // The inventory's member order follows manifest paths, which is not a
        // public invariant; compare the names as a sorted set.
        let mut names = members
            .iter()
            .map(|(name, _)| name.as_str())
            .collect::<Vec<_>>();
        names.sort();
        assert_eq!(names, ["app", "lib-a", "lib-a-test-util"]);
        assert_eq!(aggregate, "fixture-ws");
        for (name, manifest_path) in &members {
            assert_eq!(
                manifest_path,
                &root
                    .join_components(&["crates", name.as_str()])
                    .join_component(CARGO_TOML)
            );
        }
    }

    #[test]
    fn test_package_scope_inventory_without_manifest_is_empty() {
        let (_tmp, root) = tempdir_root();

        assert!(package_scope_inventory(&root).unwrap().is_none());
    }

    #[test]
    fn test_package_scope_inventory_requires_workspace_name() {
        let (_tmp, root) = tempdir_root();
        write(
            &root,
            &[CARGO_TOML],
            "[workspace]\nmembers = [\"crates/app\"]\n",
        );
        write(
            &root,
            &["crates", "app", CARGO_TOML],
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );

        // Crates without a `[workspace.metadata]` name leave the aggregate
        // scope unnamed; the inventory fails exactly like full discovery.
        assert!(matches!(
            package_scope_inventory(&root),
            Err(Error::MissingWorkspaceName)
        ));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_discover_package_scopes_reports_roots_and_aggregate() {
        let (_tmp, root) = tempdir_root();
        write_fixture_workspace(&root);

        let (scopes, workspace_roots) = CargoContributor::new(root.clone())
            .discover_package_scopes()
            .await
            .expect("the inventory must not require cargo or rustc")
            .into_parts();
        assert_eq!(
            workspace_roots,
            vec![WorkspaceRoot::new("cargo", root.clone())]
        );
        // One scope per crate plus the workspace aggregate, which is anchored
        // at the root manifest like full discovery's synthetic package.
        assert_eq!(scopes.len(), 4);
        let aggregate = scopes.last().unwrap();
        assert_eq!(aggregate.name(), Some("fixture-ws"));
        assert_eq!(
            aggregate.manifest_path().as_str(),
            root.join_component(CARGO_TOML).as_str()
        );
        assert!(matches!(
            aggregate.scope_kind(),
            toolchain::DiscoveredScopeKind::Aggregate
        ));
    }
}
