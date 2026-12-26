use super::{discovery::*, resolution::*, tasks::*, *};




pub(super) fn go_change_observation(
    repo_root: &AbsoluteSystemPath,
    modules: &[GoModule],
    cache_prefixes: &[String],
) -> Result<ChangeObservation, Error> {
    let mut observation = ChangeObservation::new()
        .with_rediscovery_file_name(GO_WORK)
        .with_rediscovery_file_name(GO_MOD)
        .with_resolution_file(GO_WORK_SUM, RESOLUTION_DOMAIN.clone());
    for module in modules {
        let manifest = AnchoredSystemPathBuf::new(repo_root, &module.manifest_path)?;
        let directory = manifest.parent().ok_or_else(|| Error::MissingGoMod {
            path: module.manifest_path.to_string(),
        })?;
        observation = observation.with_resolution_file(
            directory.join_component(GO_SUM).to_unix().to_string(),
            RESOLUTION_DOMAIN.clone(),
        );
    }
    for prefix in cache_prefixes {
        observation = observation.with_ignore_prefix(prefix.clone());
    }
    Ok(observation)
}

pub(super) fn package_from_module(
    module: &GoModule,
    target_os: &str,
    cache_prefixes: &[String],
    go_flags: &str,
) -> DiscoveredPackage {
    let name = module.package_name().to_string();
    DiscoveredPackage::package(Some(name), module.manifest_path.clone())
        .with_native_relationships(module.relationships.clone())
        .with_native_tasks(native_tasks_for_module(module))
        .with_task_contract(
            GoTaskContract::module(module, target_os, cache_prefixes)
                .with_go_flags(go_flags)
                .into_scope_contract(),
        )
}

/// The Go repository contributor. Registered during graph construction when
/// `futureFlags.experimentalGoWorkspaces` is enabled.
pub(crate) struct GoContributor {
    repo_root: AbsoluteSystemPathBuf,
    probe_env: ProbeEnv,
}

impl GoContributor {
    pub(crate) fn new(repo_root: AbsoluteSystemPathBuf) -> std::sync::Arc<Self> {
        Self::new_with_probe_env(repo_root, ProbeEnv::default())
    }

    pub(crate) fn new_with_probe_env(
        repo_root: AbsoluteSystemPathBuf,
        probe_env: ProbeEnv,
    ) -> std::sync::Arc<Self> {
        std::sync::Arc::new(Self {
            repo_root,
            probe_env,
        })
    }

    /// Cheap scope inventory without invoking `go` (see [`scope_inventory`]).
    ///
    /// Core's lazy discovery needs only the workspace's scope identities —
    /// which Go modules exist, their manifests, the `go-workspace` aggregate,
    /// and the workspace root — to route a selection, so unrelated selections
    /// never spawn a `go` process. Identities match
    /// [`Self::discover_packages`], which remains the single source of
    /// tasks, edges, contracts, external resolution, and prune facts once a
    /// selection actually needs Go.
    pub(super) async fn discover_package_scopes_inner(
        &self,
    ) -> Result<DiscoveredPackageScopes, toolchain::Error> {
        turborepo_rayon_compat::block_in_place(|| {
            scope_inventory::discover_package_scopes(&self.repo_root)
        })
        .map_err(|error| toolchain::Error::Failed(Box::new(error)))
    }
}

/// Wrap an ecosystem failure at the contributor boundary.
pub(super) fn contribution_failure(error: Error) -> toolchain::Error {
    toolchain::Error::Failed(Box::new(error))
}

/// Assemble the Go contributor's observation envelope from an already-observed
/// workspace and toolchain environment.
///
/// Split from [`GoContributor::discover_packages`] so the subprocess-free half
/// of Go support — package identities, native tasks, task contracts, external
/// resolution domains, change observations, and prune knowledge — is directly
/// exercisable with in-memory observation inputs. Toolchain identity stays lazy
/// because observing it costs a `go version` process that an empty workspace
/// never needs.
pub(super) fn contributed_packages(
    repo_root: &AbsoluteSystemPath,
    workspace: DiscoveredWorkspace,
    environment: &GoEnvironment,
    toolchain_identity: impl FnOnce() -> Result<ExternalPackageIdentity, Error>,
) -> Result<DiscoveredPackages, Error> {
    let cache_prefixes = go_cache_prefixes(repo_root, environment);
    let change_observation = go_change_observation(repo_root, &workspace.modules, &cache_prefixes)?;

    let workspace_roots = repo_root
        .join_component(GO_WORK)
        .exists()
        .then(|| WorkspaceRoot::new("go", repo_root.to_owned()))
        .into_iter()
        .collect();

    if workspace.modules.is_empty() {
        return Ok(DiscoveredPackages::new(Vec::new(), workspace_roots)
            .with_change_observation(change_observation));
    }

    let toolchain_identity = toolchain_identity()?;

    let mut module_names = workspace
        .modules
        .iter()
        .map(|module| module.package_name().to_string())
        .collect::<Vec<_>>();
    module_names.sort();
    let workspace_relationships = module_names
        .into_iter()
        .map(|name| Relationship::internal(name, DependencyKind::Production))
        .collect();

    let mut packages = workspace
        .modules
        .iter()
        .map(|module| {
            package_from_module(
                module,
                &environment.target_os,
                &cache_prefixes,
                environment
                    .fingerprint_values
                    .get("GOFLAGS")
                    .map(String::as_str)
                    .unwrap_or_default(),
            )
        })
        .collect::<Vec<_>>();
    packages.push(
        DiscoveredPackage::aggregate(
            GO_WORKSPACE_NAME.to_string(),
            repo_root.join_component(GO_WORK),
        )
        .with_native_relationships(workspace_relationships)
        .with_native_tasks(native_tasks_for_workspace())
        .with_task_contract(
            GoTaskContract::workspace(&environment.target_os, &cache_prefixes)
                .with_go_flags(
                    environment
                        .fingerprint_values
                        .get("GOFLAGS")
                        .map(String::as_str)
                        .unwrap_or_default(),
                )
                .into_scope_contract(),
        ),
    );

    let resolutions = external_resolutions(
        &workspace.graph,
        &workspace.modules,
        &workspace.listed,
        &toolchain_identity,
    )?;
    let members = resolutions
        .iter()
        .map(|resolution| resolution.package().to_string())
        .collect::<Vec<_>>();
    let anchored = |path| AnchoredSystemPathBuf::try_from(path).map_err(Error::from);
    let mut definition_sources = vec![anchored(GO_WORK)?];
    if repo_root.join_component(GO_WORK_SUM).exists() {
        definition_sources.push(anchored(GO_WORK_SUM)?);
    }
    for module in &workspace.modules {
        let manifest =
            AnchoredSystemPathBuf::new(repo_root, &module.manifest_path).map_err(Error::from)?;
        let module_dir = manifest.parent().ok_or_else(|| Error::MissingGoMod {
            path: module.manifest_path.to_string(),
        })?;
        let sum = module_dir.join_component(GO_SUM);
        definition_sources.push(manifest);
        if repo_root.resolve(&sum).exists() {
            definition_sources.push(sum);
        }
    }
    let resolution = ExternalResolutionDomain::new(
        RESOLUTION_DOMAIN.clone(),
        ToolchainId::GO,
        AnchoredSystemPathBuf::default(),
        members,
        definition_sources,
        ExternalResolutionData::Resolved {
            completeness: ResolutionCompleteness::Complete,
            packages: resolutions,
        },
    );

    let discovered = DiscoveredPackages::new(packages, workspace_roots)
        .with_external_resolution(resolution)
        .with_change_observation(change_observation);
    Ok(match workspace.prune {
        Some(prune) => discovered.with_prune_domain(std::sync::Arc::new(prune)),
        None => discovered,
    })
}

impl RepositoryContributor for GoContributor {
    fn id(&self) -> ToolchainId {
        ToolchainId::GO
    }

    fn discover_packages(&self) -> DiscoverPackagesFuture<'_> {
        Box::pin(async move {
            let workspace = turborepo_rayon_compat::block_in_place(|| {
                discover_workspace_with_env(&self.repo_root, &self.probe_env)
            })
            .map_err(contribution_failure)?;
            let environment = turborepo_rayon_compat::block_in_place(|| {
                go_environment(&self.repo_root, &self.probe_env)
            })
            .map_err(contribution_failure)?;
            contributed_packages(&self.repo_root, workspace, &environment, || {
                turborepo_rayon_compat::block_in_place(|| {
                    go_toolchain_identity(&self.repo_root, &environment, &self.probe_env)
                })
            })
            .map_err(contribution_failure)
        })
    }

    fn discover_package_scopes(&self) -> DiscoverPackageScopesFuture<'_> {
        Box::pin(self.discover_package_scopes_inner())
    }
}

