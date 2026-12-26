use super::{discovery::*, manifest::*, prune::*, resolution::*, tasks::*, *};

// ---------------------------------------------------------------------------
// The contributor
// ---------------------------------------------------------------------------

/// The uv repository contributor. Registered during graph construction when
/// `futureFlags.experimentalPythonWorkspaces` is enabled.
pub struct UvContributor {
    repo_root: AbsoluteSystemPathBuf,
    probe_env: ProbeEnv,
}

impl UvContributor {
    pub fn new(repo_root: AbsoluteSystemPathBuf) -> Arc<Self> {
        Self::new_with_probe_env(repo_root, ProbeEnv::default())
    }

    pub fn new_with_probe_env(repo_root: AbsoluteSystemPathBuf, probe_env: ProbeEnv) -> Arc<Self> {
        Arc::new(Self {
            repo_root,
            probe_env,
        })
    }

    pub(super) fn workspace_roots(&self) -> Vec<WorkspaceRoot> {
        self.repo_root
            .join_component(PYPROJECT_TOML)
            .exists()
            .then(|| WorkspaceRoot::new("uv", self.repo_root.clone()))
            .into_iter()
            .collect()
    }
}

/// The plain-data scope inventory behind lazy discovery: every workspace
/// member's name and manifest path, plus the workspace aggregate's name, or
/// `None` when the workspace has no members. Manifest parsing only — no `uv`,
/// Python, or `which` subprocess — and no facts beyond scope identity, which
/// full discovery owns.
pub(super) type WorkspaceScopeInventory = (Vec<(String, AbsoluteSystemPathBuf)>, String);

pub(super) fn package_scope_inventory(
    repo_root: &AbsoluteSystemPath,
) -> Result<Option<WorkspaceScopeInventory>, Error> {
    let workspace = discover_workspace_from_manifests(repo_root, false)?;
    if workspace.packages.is_empty() {
        return Ok(None);
    }
    // Mirrors full discovery: a workspace with members must be named so the
    // aggregate scope has an identity.
    let aggregate = workspace.name.ok_or(Error::MissingWorkspaceName)?;
    let members = workspace
        .packages
        .into_iter()
        .map(|package| (package.name, package.manifest_path))
        .collect();
    Ok(Some((members, aggregate)))
}

pub(super) fn static_source_dependencies(
    source: &toml::Value,
    name: &str,
    base: &AbsoluteSystemPath,
    members: &HashMap<String, AbsoluteSystemPathBuf>,
    dependencies: &mut HashSet<String>,
) -> bool {
    if let Some(sources) = source.as_array() {
        let mut unresolved = false;
        for source in sources {
            unresolved |= static_source_dependencies(source, name, base, members, dependencies);
        }
        return unresolved;
    }
    if source.get("workspace").and_then(toml::Value::as_bool) == Some(true) {
        if members.contains_key(name) {
            dependencies.insert(name.to_string());
            return false;
        }
        return true;
    }
    if let Some(path) = source.get("path").and_then(toml::Value::as_str) {
        let path = AbsoluteSystemPathBuf::from_unknown(base, path);
        if let Some((name, _)) = members
            .iter()
            .find(|(_, directory)| directory.as_std_path() == path.as_std_path())
        {
            dependencies.insert(name.clone());
            return false;
        }
        return true;
    }
    !["git", "url", "index"]
        .iter()
        .any(|key| source.get(key).is_some())
}

#[expect(
    clippy::unwrap_used,
    reason = "discovered pyproject.toml manifests have a parent directory"
)]
pub(super) fn static_package_dependencies(
    repo_root: &AbsoluteSystemPath,
) -> Result<Vec<turborepo_repository::static_dependencies::StaticPackageDependencies>, Error> {
    let workspace = discover_workspace_from_manifests(repo_root, false)?;
    if workspace.packages.is_empty() {
        return Ok(Vec::new());
    }
    let root_path = repo_root.join_component(PYPROJECT_TOML);
    let root = PyProjectManifest::load(&root_path)?
        .ok_or_else(|| Error::MissingMemberName(root_path.to_string()))?;
    let members = workspace
        .packages
        .iter()
        .map(|package| {
            (
                package.name.clone(),
                package.manifest_path.parent().unwrap().to_owned(),
            )
        })
        .collect::<HashMap<_, _>>();
    let invalidation_paths = vec![root_path.clone(), repo_root.join_component(UV_LOCK)];
    let mut result = Vec::new();
    for package in workspace.packages {
        let manifest = PyProjectManifest::load(&package.manifest_path)?
            .ok_or_else(|| Error::MissingMemberName(package.manifest_path.to_string()))?;
        let mut unresolved = false;
        let configs = turborepo_repository::static_dependencies::ancestor_configuration_paths(
            repo_root,
            &package.manifest_path,
            &["uv.toml"],
        );
        let mut package_inputs = invalidation_paths.clone();
        package_inputs.extend(configs.iter().cloned());
        for path in [&root_path, &package.manifest_path].into_iter().chain(
            configs
                .iter()
                .filter(|path| path.exists() || path.as_std_path().is_symlink()),
        ) {
            if path.as_std_path().is_symlink() {
                unresolved = true;
                continue;
            }
            let contents = path
                .read_to_string()
                .map_err(|source| Error::ManifestRead {
                    path: path.to_string(),
                    source,
                })?;
            let document: toml::Value =
                toml::from_str(&contents).map_err(|source| Error::ManifestParse {
                    path: path.to_string(),
                    source: Box::new(source),
                })?;
            if path
                .as_std_path()
                .file_name()
                .and_then(|name| name.to_str())
                == Some("uv.toml")
            {
                unresolved |= [
                    "sources",
                    "workspace",
                    "override-dependencies",
                    "dependency-metadata",
                ]
                .iter()
                .any(|key| document.get(key).is_some());
            }
            unresolved |= document
                .get("project")
                .and_then(|project| project.get("dynamic"))
                .and_then(toml::Value::as_array)
                .is_some_and(|fields| {
                    fields.iter().any(|field| {
                        matches!(
                            field.as_str(),
                            Some("dependencies" | "optional-dependencies")
                        )
                    })
                });
            unresolved |= document
                .get("tool")
                .and_then(|tool| tool.get("uv"))
                .is_some_and(|uv| {
                    uv.get("override-dependencies").is_some()
                        || uv.get("dependency-metadata").is_some()
                });
            unresolved |= document
                .get("tool")
                .and_then(|tool| tool.get("maturin"))
                .and_then(|maturin| maturin.get("manifest-path"))
                .is_some();
        }
        let mut dependencies = HashSet::new();
        let declared = manifest
            .dependencies_with_kind()
            .map(|(dependency, _)| dependency)
            .chain(
                manifest
                    .build_system
                    .iter()
                    .flat_map(|system| system.requires.iter().map(String::as_str)),
            );
        for dependency in declared {
            let Some(name) = pep508_name(dependency).map(normalize_name) else {
                unresolved = true;
                continue;
            };
            let find_source = |manifest: &PyProjectManifest| {
                manifest.uv().and_then(|uv| {
                    uv.sources
                        .iter()
                        .find(|(key, _)| normalize_name(key) == name)
                        .map(|(_, source)| source.clone())
                })
            };
            let (source, base) = match find_source(&manifest) {
                Some(source) => (Some(source), package.manifest_path.parent().unwrap()),
                None => (find_source(&root), repo_root),
            };
            if let Some(source) = source {
                unresolved |=
                    static_source_dependencies(&source, &name, base, &members, &mut dependencies);
            } else if dependency.contains("file:") {
                unresolved = true;
            }
        }
        let mut dependencies = dependencies.into_iter().collect::<Vec<_>>();
        dependencies.sort();
        result.push(
            turborepo_repository::static_dependencies::StaticPackageDependencies {
                package: package.name,
                dependencies,
                invalidation_paths: package_inputs,
                invalidation_file_names: vec![PYPROJECT_TOML.to_string()],
                unresolved,
            },
        );
    }
    Ok(result)
}

impl RepositoryContributor for UvContributor {
    fn discover_static_dependencies(&self) -> toolchain::DiscoverStaticDependenciesFuture<'_> {
        Box::pin(async move {
            turborepo_rayon_compat::block_in_place(|| static_package_dependencies(&self.repo_root))
                .map(Some)
                .map_err(|error| toolchain::Error::Failed(Box::new(error)))
        })
    }

    fn id(&self) -> ToolchainId {
        ToolchainId::PYTHON
    }

    /// The cheap scope inventory for lazy discovery: every workspace member's
    /// name and manifest path, plus the workspace aggregate scope, without
    /// invoking `uv`, Python, `which`, or any other process. Scope identities
    /// match [`RepositoryContributor::discover_packages`] exactly; facts
    /// beyond identity — tasks, relationships, external resolution, hashing,
    /// and prune — stay with full discovery, which remains authoritative
    /// (including its manifest fallback when uv is unavailable).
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
                    self.repo_root.join_component(PYPROJECT_TOML),
                )
                .into_aggregate(),
            );
            Ok(DiscoveredPackageScopes::new(scopes, workspace_roots))
        })
    }

    fn discover_packages(&self) -> DiscoverPackagesFuture<'_> {
        Box::pin(async move {
            // Try uv's authoritative view first. Manifest discovery is a
            // fallback, not a prerequisite: differences between uv's workspace
            // semantics and our conservative parser must not reject a workspace
            // whose metadata resolved successfully.
            let exact = turborepo_rayon_compat::block_in_place(|| {
                let metadata = workspace_metadata(&self.repo_root, &self.probe_env)?;
                let workspace = discover_workspace_from_metadata(&self.repo_root, &metadata)?;
                let lockfile = read_lockfile(&self.repo_root)?;
                Ok::<_, Error>((metadata, workspace, lockfile))
            });
            let (metadata, workspace, lockfile, resolution_incomplete) = match exact {
                Ok((metadata, workspace, lockfile)) => {
                    (Some(metadata), workspace, Ok(lockfile), None)
                }
                Err(error) => {
                    let can_prune_without_metadata = matches!(&error, Error::MetadataSpawn(source) if source.kind() == io::ErrorKind::NotFound);
                    let message = error.to_string();
                    // Warn before manifest discovery so that, if the fallback
                    // fails too, the user still learns why exact discovery
                    // was skipped.
                    tracing::warn!(
                        "Unable to resolve uv.lock; using conservative Python task hashing. Run \
                         `uv lock` and commit uv.lock to restore dependency-aware caching: {}",
                        message
                    );
                    // The fallback fails closed on local path sources it
                    // cannot hash, exactly as exact discovery would.
                    let manifest_workspace = turborepo_rayon_compat::block_in_place(|| {
                        let workspace = discover_workspace_from_manifests(&self.repo_root, true)?;
                        reject_unsupported_local_sources(&self.repo_root, &workspace)?;
                        Ok::<_, Error>(workspace)
                    })
                    .map_err(|err| toolchain::Error::Failed(Box::new(err)))?;
                    let raw_lockfile = if can_prune_without_metadata {
                        read_lockfile(&self.repo_root).map_err(|error| error.to_string())
                    } else {
                        Err(message.clone())
                    };
                    (
                        None,
                        manifest_workspace,
                        raw_lockfile,
                        Some(turborepo_repository::external_resolution::ResolutionIncompleteReason::new(
                            "uv-lockfile-unavailable",
                            message,
                        )),
                    )
                }
            };
            assemble_uv_contribution(
                &self.repo_root,
                workspace,
                metadata,
                lockfile,
                resolution_incomplete,
                self.workspace_roots(),
                &self.probe_env,
                || {
                    turborepo_rayon_compat::block_in_place(|| {
                        toolchain_identities(&self.repo_root, &self.probe_env)
                    })
                },
            )
        })
    }
}

/// Assemble Python packages, task contracts, and resolution/prune facts from
/// observed workspace data. Discovery and toolchain process execution stay in
/// `UvContributor`; tests can supply observations without invoking either.
#[expect(
    clippy::expect_used,
    reason = "PYPROJECT_TOML is a validated static path"
)]
#[expect(
    clippy::too_many_arguments,
    reason = "internal assembly helper takes the observed workspace parts and probe environment"
)]
pub(super) fn assemble_uv_contribution(
    repo_root: &AbsoluteSystemPath,
    workspace: DiscoveredWorkspace,
    metadata: Option<UvWorkspaceMetadata>,
    lockfile: Result<String, String>,
    resolution_incomplete: Option<
        turborepo_repository::external_resolution::ResolutionIncompleteReason,
    >,
    workspace_roots: Vec<WorkspaceRoot>,
    probe_env: &ProbeEnv,
    toolchain_identity: impl FnOnce() -> Result<UvToolchainIdentity, String>,
) -> Result<DiscoveredPackages, toolchain::Error> {
    let packages = workspace.packages;
    if packages.is_empty() {
        return Ok(DiscoveredPackages::new(Vec::new(), workspace_roots));
    }

    // Using Turborepo with Python requires naming the workspace: the
    // synthetic workspace package is a real package (task keys,
    // filters), and every package must have a name. Only enforced
    // when there are members to host — a memberless manifest doesn't
    // demand a name for nothing.
    let workspace_name = workspace
        .name
        .ok_or_else(|| toolchain::Error::Failed(Box::new(Error::MissingWorkspaceName)))?;

    let mut package_directories: HashMap<String, String> = packages
        .iter()
        .map(|package| {
            let directory = package.manifest_path.parent().ok_or_else(|| {
                Error::InvalidMemberManifestPath(package.manifest_path.to_string())
            })?;
            let directory = AnchoredSystemPathBuf::new(repo_root, directory)?;
            Ok((package.name.clone(), directory.to_unix().to_string()))
        })
        .collect::<Result<_, Error>>()
        .map_err(|error| toolchain::Error::Failed(Box::new(error)))?;
    if let Some(root_project) = &workspace.root_project_name {
        package_directories.insert(root_project.clone(), ".".to_string());
    }
    let mut workspace_directories: Vec<String> = packages
        .iter()
        .filter_map(|package| package_directories.get(&package.name).cloned())
        .collect();
    workspace_directories.sort();
    workspace_directories.dedup();
    let change_observation = uv_change_observation(repo_root, &workspace_directories, probe_env);
    let prune_domain = UvPruneKnowledge::discover(
        repo_root,
        package_directories.clone(),
        workspace.root_project_name.clone(),
        lockfile.clone(),
        metadata.clone(),
    )
    .map_err(|error| toolchain::Error::Failed(Box::new(error)))?;

    // Each package contributes its already-classified native
    // internal relationships directly. External dependencies (locked
    // registry/git/URL distributions) participate in each package
    // task's hash through the same external-dependency mechanism JS
    // packages use, scoped to the package's transitive closure — a
    // dependency bump only invalidates packages that actually depend
    // on it.
    let mut closure_members: Vec<String> = packages
        .iter()
        .map(|package| package.name.clone())
        .collect();
    if let Some(root_project) = &workspace.root_project_name {
        closure_members.push(root_project.clone());
    }
    let mut closures = metadata
        .as_ref()
        .map(|metadata| external_closures(metadata, &closure_members))
        .transpose()
        .map_err(|err| toolchain::Error::Failed(Box::new(err)))?
        .unwrap_or_default();
    let toolchain_identity = toolchain_identity();
    if let Err(reason) = &toolchain_identity {
        tracing::warn!(
            "uv task caching is disabled because Turborepo could not identify uv and its Python \
             interpreter: {reason}"
        );
    }
    let toolchain_identity = toolchain_identity.ok();
    let toolchain_identified = toolchain_identity.is_some();
    let toolchain_packages = toolchain_identity
        .as_ref()
        .map(|identity| identity.packages.as_slice())
        .unwrap_or_default();

    // The workspace-scoped closure covers every member plus the root
    // project's own dependencies (when the root is a package).
    let workspace_externals: HashSet<turborepo_lockfiles::Package> = closures
        .values()
        .flatten()
        .cloned()
        .chain(toolchain_packages.iter().cloned())
        .collect();

    let fallback_inputs =
        std::iter::once(
            AnchoredSystemPathBuf::try_from(PYPROJECT_TOML).expect("static path is valid"),
        )
        .chain(packages.iter().filter_map(|package| {
            AnchoredSystemPathBuf::new(repo_root, &package.manifest_path).ok()
        }))
        .collect::<Vec<_>>();
    let mut discovered = Vec::with_capacity(packages.len() + 1);
    let mut resolutions = Vec::with_capacity(packages.len() + 1);
    let mut package_names = Vec::with_capacity(packages.len());
    for package in packages {
        let kind = if package.buildable {
            UvPackageKind::Package
        } else {
            UvPackageKind::VirtualPackage
        };
        let package_directory = package_directories
            .get(&package.name)
            .map_or(".", String::as_str);
        let build_cacheable = toolchain_identity.as_ref().is_some_and(|identity| {
            package
                .bundled_uv_build_requirement
                .as_deref()
                .is_some_and(|requirement| {
                    bundled_uv_build_matches(requirement, &identity.uv_version)
                })
        });
        let native_tasks = python_tasks_for_package(
            PythonTaskContext {
                kind,
                package: &package.name,
                package_directory,
                workspace_directories: &[],
                toolchain_identified,
            },
            &package.quality_plan,
            package.pytest.as_ref(),
            PythonTaskOptions {
                emit_formatter_warning: !workspace.quality_plan.format_homogeneous,
                build_cacheable,
            },
        );
        let task_contract = UvTaskContract::new(kind, &package.name);
        let mut external_dependencies = closures.remove(&package.name).unwrap_or_default();
        if package.quality_plan.uses_root_tools() {
            // Root-owned tools execute against the root environment.
            external_dependencies.extend(workspace_externals.iter().cloned());
        }
        external_dependencies.extend(toolchain_packages.iter().cloned());
        resolutions.push(package_resolution(
            package.name.clone(),
            &external_dependencies,
        ));
        package_names.push(package.name.clone());
        discovered.push(
            DiscoveredPackage::package(Some(package.name), package.manifest_path)
                .with_native_relationships(package.relationships)
                .with_native_tasks(native_tasks)
                .with_task_contract(task_contract.into_scope_contract()),
        );
    }

    // The workspace aggregate, anchored at the root pyproject.toml
    // and named by the user via `[tool.turbo] name`. It depends on
    // every package so `--affected` and dependent-filters propagate
    // package changes to it.
    let workspace_native_tasks = python_tasks_for_package(
        PythonTaskContext {
            kind: UvPackageKind::Workspace,
            package: &workspace_name,
            package_directory: ".",
            workspace_directories: &workspace_directories,
            toolchain_identified,
        },
        &workspace.quality_plan,
        workspace.pytest.as_ref(),
        PythonTaskOptions {
            emit_formatter_warning: true,
            build_cacheable: false,
        },
    );
    let workspace_task_contract = UvTaskContract::workspace(&workspace_name, workspace_directories);
    package_names.sort();
    let workspace_relationships = package_names
        .into_iter()
        .map(|name| Relationship::internal(name, DependencyKind::Production))
        .collect();
    resolutions.push(package_resolution(
        workspace_name.clone(),
        &workspace_externals,
    ));
    discovered.push(
        DiscoveredPackage::aggregate(workspace_name, repo_root.join_component(PYPROJECT_TOML))
            .with_native_relationships(workspace_relationships)
            .with_native_tasks(workspace_native_tasks)
            .with_task_contract(workspace_task_contract.into_scope_contract()),
    );

    let members = resolutions
        .iter()
        .map(|resolution| resolution.package().to_string())
        .collect::<Vec<_>>();
    let resolution = ExternalResolutionDomain::new(
        RESOLUTION_DOMAIN.clone(),
        ToolchainId::PYTHON,
        AnchoredSystemPathBuf::default(),
        members,
        [AnchoredSystemPathBuf::try_from(UV_LOCK)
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
    Ok(DiscoveredPackages::new(discovered, workspace_roots)
        .with_external_resolution(resolution)
        .with_change_observation(change_observation)
        .with_prune_domain(Arc::new(prune_domain)))
}
