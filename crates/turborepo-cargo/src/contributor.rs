use std::{collections::HashSet, sync::Arc};

use turbopath::{AbsoluteSystemPath, AbsoluteSystemPathBuf, AnchoredSystemPathBuf};
use turborepo_repository::{
    change_knowledge::ChangeObservation,
    external_resolution::{
        ExternalResolutionData, ExternalResolutionDomain, ResolutionCompleteness,
    },
    package_json::DependencyKind,
    relationships::Relationship,
    toolchain::{
        self, DiscoverPackageScopesFuture, DiscoverPackagesFuture, DiscoveredPackage,
        DiscoveredPackageScope, DiscoveredPackageScopes, DiscoveredPackages, ProbeEnv,
        RepositoryContributor, ToolchainId, WorkspaceRoot,
    },
};

use crate::{
    CARGO_LOCK, CARGO_TOML, Error, RESOLUTION_DOMAIN,
    layout::{CargoHomeEnvironment, cargo_config_influence, manifest_alters_profile_dirs},
    metadata::{DiscoveredWorkspace, Metadata, discover_crates_with_env, workspace_from_metadata},
    prune::CargoPruneKnowledge,
    resolution::{
        ResolutionIdentities, external_closures_from_lockfile, locked_metadata, read_lockfile,
        require_lockfile, rustc_info, rustc_supported_targets, validate_resolved_local_packages,
    },
    static_manifest::{package_scope_inventory, static_package_dependencies},
    tasks::{
        CargoPackageDetails, CargoPackageKind, CargoTaskContract, CargoWorkspaceDetails,
        package_tasks_with_tests,
    },
};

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

/// The Cargo repository contributor. Registered during graph construction when
/// `futureFlags.experimentalCargoWorkspaces` is enabled and the repository
/// root contains a `Cargo.toml`.
pub struct CargoContributor {
    repo_root: AbsoluteSystemPathBuf,
    resolve_external_dependencies: bool,
    probe_env: ProbeEnv,
    /// The locked `cargo metadata` attempt started by
    /// [`RepositoryContributor::prefetch_packages`](turborepo_repository::toolchain::RepositoryContributor::prefetch_packages), consumed by the next
    /// [`RepositoryContributor::discover_packages`](turborepo_repository::toolchain::RepositoryContributor::discover_packages).
    prefetched: std::sync::Mutex<Option<std::thread::JoinHandle<LockedProbe>>>,
}

/// The locked `cargo metadata` attempt of [`discover_contributor_workspace`],
/// separated so it can run ahead of
/// [`RepositoryContributor::discover_packages`](turborepo_repository::toolchain::RepositoryContributor::discover_packages). Holds only the lockfile read
/// that gates the subprocess and the subprocess result; every error, warning,
/// and derived fact is still produced by `discover_packages` in its original
/// order.
pub(super) enum LockedProbe {
    NoManifest,
    LockfileUnavailable(Error),
    Ran {
        lockfile: String,
        metadata: Result<Metadata, Error>,
    },
}

impl CargoContributor {
    pub fn new(repo_root: AbsoluteSystemPathBuf) -> Arc<Self> {
        Self::new_with_options(repo_root, true, ProbeEnv::default())
    }

    pub fn new_with_options(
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

    pub(super) fn take_prefetched(&self) -> Option<std::thread::JoinHandle<LockedProbe>> {
        self.prefetched
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
    }

    pub(super) fn workspace_roots(&self) -> Vec<WorkspaceRoot> {
        self.repo_root
            .join_component(CARGO_TOML)
            .exists()
            .then(|| WorkspaceRoot::new("cargo", self.repo_root.clone()))
            .into_iter()
            .collect()
    }
}

pub(super) enum ContributorMetadata {
    Absent,
    Resolved {
        metadata: Metadata,
        lockfile: String,
    },
    Unresolved(Error),
}

impl ContributorMetadata {
    pub(super) fn lockfile(&self) -> Option<&str> {
        match self {
            Self::Resolved { lockfile, .. } => Some(lockfile),
            Self::Absent | Self::Unresolved(_) => None,
        }
    }
}

pub(super) fn probe_locked_metadata(
    repo_root: &AbsoluteSystemPath,
    probe_env: &ProbeEnv,
) -> LockedProbe {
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

pub(super) fn discover_contributor_workspace(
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

pub(super) fn validate_contributor_metadata(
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

impl RepositoryContributor for CargoContributor {
    fn discover_static_dependencies(&self) -> toolchain::DiscoverStaticDependenciesFuture<'_> {
        Box::pin(async move {
            turborepo_blocking::block_in_place(|| static_package_dependencies(&self.repo_root))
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
            let (workspace, metadata) = turborepo_blocking::block_in_place(|| {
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
                    turborepo_blocking::block_in_place(|| {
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
            let resolution_result = turborepo_blocking::block_in_place(|| {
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
                        Some(turborepo_repository::external_resolution::ResolutionIncompleteReason::new(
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

            let compiler_identity =
                turborepo_blocking::block_in_place(|| rustc_info(&self.repo_root, &self.probe_env));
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
                let native_tasks = package_tasks_with_tests(
                    &details,
                    &cargo_crate.name,
                    cargo_crate.test_targets,
                    &Default::default(),
                );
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
                let workspace_native_tasks = package_tasks_with_tests(
                    &workspace_package_details,
                    &workspace_name,
                    workspace.test_targets,
                    &workspace.test_filters,
                );
                let mut task_contract = CargoTaskContract::new(
                    self.repo_root.clone(),
                    workspace_package_details.clone(),
                    workspace_contract_details.clone(),
                );
                task_contract.test_sources = workspace.test_sources;
                task_contract.members = Some(Arc::new(workspace.member_ids));
                task_contract.excluded_tests = workspace.test_filters.exclude;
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
    /// match [`RepositoryContributor::discover_packages`](turborepo_repository::toolchain::RepositoryContributor::discover_packages) exactly; facts
    /// beyond identity — tasks, relationships, external resolution, hashing,
    /// and prune — stay with full discovery, which remains authoritative.
    fn discover_package_scopes(&self) -> DiscoverPackageScopesFuture<'_> {
        Box::pin(async move {
            let inventory =
                turborepo_blocking::block_in_place(|| package_scope_inventory(&self.repo_root))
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
