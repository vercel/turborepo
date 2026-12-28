use super::{manifest::*, resolution::*, *};

// ---------------------------------------------------------------------------
// Workspace discovery
// ---------------------------------------------------------------------------

/// A single Python package discovered within a uv workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UvPackage {
    /// The package's PEP 503-normalized name. uv.lock and distribution file
    /// names use this form, and it is the package's Turborepo identity.
    pub name: String,
    /// Absolute path to the package's `pyproject.toml`.
    pub manifest_path: AbsoluteSystemPathBuf,
    /// Direct relationships to other workspace packages. Dependency-group
    /// edges that would make task ordering cyclic remain as
    /// hash/affectedness inputs without participating in ordering.
    pub relationships: Vec<Relationship>,
    /// Whether uv can build this member as a Python distribution.
    pub buildable: bool,
    pub(super) bundled_uv_build_requirement: Option<String>,
    pub(super) quality_plan: QualityPlan,
    pub(super) pytest: Option<ToolExecution>,
}

/// The result of uv workspace discovery: the member packages plus the
/// user-declared workspace name.
#[derive(Debug)]
pub struct DiscoveredWorkspace {
    /// The workspace's name from `[tool.turbo] name`, validated against the
    /// package set when present. Not required at this layer — it only
    /// becomes mandatory when the workspace package is actually synthesized
    /// (see [`RepositoryContributor::discover_packages`]), so manifests
    /// without members don't demand a name for nothing.
    pub name: Option<String>,
    pub packages: Vec<UvPackage>,
    /// The normalized name of the root `[project]`, when the workspace root
    /// is itself a package rather than a virtual workspace. The root
    /// project is not modeled as a Turborepo package (its directory would
    /// be the entire repository), but its uv.lock entry participates in
    /// workspace-scoped hashing and pruning.
    pub root_project_name: Option<String>,
    #[allow(dead_code, reason = "consumed by native task synthesis layer")]
    pub(super) quality_plan: QualityPlan,
    pub(super) pytest: Option<ToolExecution>,
}

/// `[tool.uv.workspace] exclude`, matched the way uv matches it. Each entry is
/// normalized like a path and tested by the `glob` crate against one member's
/// repository-relative directory. `*` crosses `/`, and an excluded directory
/// does not hide members nested below it.
pub(super) struct UvExclusions(Vec<glob::Pattern>);

impl UvExclusions {
    pub(super) fn new(patterns: &[String]) -> Result<Self, Error> {
        patterns
            .iter()
            .map(|pattern| {
                let mut components = Vec::new();
                for component in std::path::Path::new(pattern).components() {
                    match component {
                        std::path::Component::Normal(part) => {
                            components.push(part.to_string_lossy())
                        }
                        std::path::Component::ParentDir => {
                            components.pop();
                        }
                        _ => {}
                    }
                }
                glob::Pattern::new(&components.join("/")).map_err(|source| Error::InvalidExclude {
                    pattern: pattern.clone(),
                    source,
                })
            })
            .collect::<Result<_, _>>()
            .map(Self)
    }

    pub(super) fn excludes(&self, member_dir: &str) -> bool {
        self.0.iter().any(|pattern| pattern.matches(member_dir))
    }
}

/// Discover package membership and internal relationships without consulting
/// uv.lock. Exact metadata remains authoritative when available, but this
/// snapshot keeps graph construction usable when lockfile resolution fails.
/// It does not validate dependency sources: full discovery's fallback pairs it
/// with [`reject_unsupported_local_sources`], while the lazy callers only need
/// scope identity.
///
/// `emit_warnings` follows the caller: the lazy scope inventory passes `false`
/// because it only reports names and full discovery owns every user-facing
/// warning, while full discovery's manifest fallback passes `true`.
pub(super) fn discover_workspace_from_manifests(
    repo_root: &AbsoluteSystemPath,
    emit_warnings: bool,
) -> Result<DiscoveredWorkspace, Error> {
    let root_manifest_path = repo_root.join_component(PYPROJECT_TOML);
    let Some(root_manifest) = PyProjectManifest::load(&root_manifest_path)? else {
        return Ok(empty_workspace(None));
    };
    let name = workspace_name(&root_manifest, emit_warnings)?;
    let Some(workspace) = root_manifest.workspace() else {
        return Ok(empty_workspace(name));
    };
    let globs = turborepo_repository::workspaces::WorkspaceGlobs::new(
        workspace.members.clone(),
        Vec::new(),
    )?;
    let exclusions = UvExclusions::new(&workspace.exclude)?;
    let mut parsed = Vec::new();
    let mut seen = HashMap::<String, String>::new();
    for manifest_path in globs.get_manifests(repo_root, PYPROJECT_TOML)? {
        let member_dir = manifest_path
            .parent()
            .ok_or_else(|| Error::InvalidMemberManifestPath(manifest_path.to_string()))?;
        let member_dir = repo_root.anchor(member_dir)?.to_unix();
        if exclusions.excludes(member_dir.as_str()) {
            continue;
        }
        let Some(manifest) = PyProjectManifest::load(&manifest_path)? else {
            continue;
        };
        let raw_name = manifest
            .project_name()
            .ok_or_else(|| Error::MissingMemberName(manifest_path.to_string()))?;
        let package_name = normalize_name(raw_name);
        if let Some(first) = seen.insert(package_name.clone(), manifest_path.to_string()) {
            return Err(Error::DuplicateMemberName {
                name: package_name,
                first,
                second: manifest_path.to_string(),
            });
        }
        parsed.push((package_name, manifest_path, manifest));
    }
    parsed.sort_by(|left, right| left.0.cmp(&right.0));
    let package_names = parsed
        .iter()
        .map(|(package, _, _)| package.clone())
        .collect::<HashSet<_>>();
    let internal_dependencies = parsed
        .iter()
        .map(|(package, _, manifest)| {
            let dependencies = manifest
                .dependencies_with_kind()
                .filter_map(|(dependency, _)| pep508_name(dependency))
                .map(normalize_name)
                .filter(|dependency| {
                    package_names.contains(dependency)
                        && manifest
                            .source_override(dependency)
                            .or_else(|| root_manifest.source_override(dependency))
                            .unwrap_or(false)
                })
                .collect();
            (package.clone(), dependencies)
        })
        .collect();
    let root_tools = root_manifest.tool_declarations(DeclarationOwner::Root);
    let pytest = root_tools.execution(PythonTool::Pytest);
    let packages = connect_packages(parsed, internal_dependencies, &root_tools);
    let quality_plan = QualityPlan::homogeneous(
        &packages
            .iter()
            .map(|package| package.quality_plan.clone())
            .collect::<Vec<_>>(),
    );
    let root_project_name = root_manifest.project_name().map(normalize_name);
    if let Some(name) = &name {
        if let Some(package) = packages.iter().find(|package| &package.name == name) {
            return Err(Error::WorkspaceNameCollision {
                name: name.clone(),
                dir: package
                    .manifest_path
                    .parent()
                    .map(ToString::to_string)
                    .unwrap_or_default(),
            });
        }
        if root_project_name.as_deref() == Some(name) {
            return Err(Error::WorkspaceNameCollision {
                name: name.clone(),
                dir: repo_root.to_string(),
            });
        }
    }
    Ok(DiscoveredWorkspace {
        name,
        packages,
        root_project_name,
        quality_plan,
        pytest,
    })
}

/// Reject local `path` sources that full discovery's manifest fallback cannot
/// hash or prune, failing closed like exact discovery does for the same
/// dependencies (see [`Error::UnsupportedLocalMetadataNode`]).
///
/// A local path dependency outside the workspace belongs to no package, so
/// edits to its files would never invalidate dependent tasks. Every declared
/// dependency of each member and of the root project is checked against its
/// effective source: the declaring manifest's own `[tool.uv.sources]` entry,
/// else the root's, with paths resolved relative to the manifest that declares
/// the source. Paths resolving to a member directory (or to the root project)
/// are allowed, as are `workspace`, `git`, `url`, and `index` sources.
pub(super) fn reject_unsupported_local_sources(
    repo_root: &AbsoluteSystemPath,
    workspace: &DiscoveredWorkspace,
) -> Result<(), Error> {
    let root_manifest_path = repo_root.join_component(PYPROJECT_TOML);
    let Some(root_manifest) = PyProjectManifest::load(&root_manifest_path)? else {
        return Ok(());
    };
    let mut member_dirs = workspace
        .packages
        .iter()
        .filter_map(|package| package.manifest_path.parent())
        .collect::<Vec<_>>();
    if workspace.root_project_name.is_some() {
        member_dirs.push(repo_root);
    }
    let mut manifests = Vec::new();
    for package in &workspace.packages {
        let Some(manifest) = PyProjectManifest::load(&package.manifest_path)? else {
            continue;
        };
        manifests.push((package.manifest_path.clone(), manifest));
    }
    let root_project = workspace
        .root_project_name
        .is_some()
        .then_some((root_manifest_path.clone(), &root_manifest));
    for (manifest_path, manifest) in manifests
        .iter()
        .map(|(path, manifest)| (path.clone(), manifest))
        .chain(root_project)
    {
        for (requirement, _) in manifest.dependencies_with_kind() {
            let Some(name) = pep508_name(requirement) else {
                continue;
            };
            let dependency = normalize_name(name);
            // uv sources override even direct references. Resolve the member's
            // override before the root's, and validate only the effective source.
            let source = manifest
                .source(&dependency)
                .map(|source| (source, &manifest_path))
                .or_else(|| {
                    root_manifest
                        .source(&dependency)
                        .map(|source| (source, &root_manifest_path))
                });
            if let Some((source, declared_in)) = source {
                let base = declared_in
                    .parent()
                    .ok_or_else(|| Error::InvalidMemberManifestPath(declared_in.to_string()))?;
                if let Some(path) = non_member_path_source(source, base, &member_dirs) {
                    return Err(Error::UnsupportedLocalPathSource {
                        manifest: declared_in.to_string(),
                        dependency,
                        path: path.to_string(),
                    });
                }
                continue;
            }
            // Without a source override, a direct reference to a local file
            // (`name @ file:///...`) is just as unhashable as a path source.
            if let Some((_, reference)) = requirement.split_once('@')
                && let Some(url) = reference.split(';').next().map(str::trim)
                && url
                    .get(..5)
                    .is_some_and(|scheme| scheme.eq_ignore_ascii_case("file:"))
            {
                return Err(Error::UnsupportedLocalPathSource {
                    manifest: manifest_path.to_string(),
                    dependency,
                    path: url.to_string(),
                });
            }
        }
    }
    Ok(())
}

/// The first `path` in a `[tool.uv.sources]` entry (or list of
/// marker-scoped entries) that does not resolve to a workspace member.
pub(super) fn non_member_path_source<'a>(
    source: &'a toml::Value,
    base: &AbsoluteSystemPath,
    member_dirs: &[&AbsoluteSystemPath],
) -> Option<&'a str> {
    if let Some(sources) = source.as_array() {
        return sources
            .iter()
            .find_map(|source| non_member_path_source(source, base, member_dirs));
    }
    let path = source.get("path")?.as_str()?;
    let resolved = AbsoluteSystemPathBuf::from_unknown(base, path);
    (!member_dirs
        .iter()
        .any(|dir| dir.as_std_path() == resolved.as_std_path()))
    .then_some(path)
}

/// Discover the uv workspace from uv's authoritative metadata, parsing member
/// manifests only for Turborepo task synthesis and dependency-kind labels.
pub(super) fn discover_workspace_from_metadata(
    repo_root: &AbsoluteSystemPath,
    metadata: &UvWorkspaceMetadata,
) -> Result<DiscoveredWorkspace, Error> {
    let root_manifest_path = repo_root.join_component(PYPROJECT_TOML);
    let Some(root_manifest) = PyProjectManifest::load(&root_manifest_path)? else {
        return Ok(DiscoveredWorkspace {
            name: None,
            packages: Vec::new(),
            root_project_name: None,
            quality_plan: QualityPlan::default(),
            pytest: None,
        });
    };
    let name = workspace_name(&root_manifest, true)?;
    if !root_manifest.has_workspace() {
        tracing::warn!(
            "the root pyproject.toml has no [tool.uv.workspace] table; Turborepo's Python support \
             requires a uv workspace, so no Python packages were discovered"
        );
        return Ok(DiscoveredWorkspace {
            name,
            packages: Vec::new(),
            root_project_name: None,
            quality_plan: QualityPlan::default(),
            pytest: None,
        });
    }

    let real_repo_root = repo_root.to_realpath()?;
    let mut parsed = Vec::new();
    let mut root_project_name = None;
    for member in &metadata.members {
        let member_path = AbsoluteSystemPathBuf::from_cwd(&member.path)?;
        let real_member = member_path.to_realpath()?;
        if !real_member.starts_with(&real_repo_root) {
            return Err(Error::MetadataMemberOutsideRepository(member.path.clone()));
        }
        let normalized = normalize_name(&member.name);
        if real_member == real_repo_root {
            root_project_name = Some(normalized);
            continue;
        }
        let manifest_path = member_path.join_component(PYPROJECT_TOML);
        let Some(manifest) = PyProjectManifest::load(&manifest_path)? else {
            continue;
        };
        parsed.push((normalized, manifest_path, manifest));
    }
    parsed.sort_by(|left, right| left.0.cmp(&right.0));

    let root_tools = root_manifest.tool_declarations(DeclarationOwner::Root);
    let pytest = root_tools.execution(PythonTool::Pytest);
    let packages = connect_packages(
        parsed,
        metadata_internal_dependencies(metadata),
        &root_tools,
    );
    let quality_plan = QualityPlan::homogeneous(
        &packages
            .iter()
            .map(|package| package.quality_plan.clone())
            .collect::<Vec<_>>(),
    );

    if let Some(name) = &name {
        let collision = packages
            .iter()
            .find(|package| &package.name == name)
            .map(|package| {
                package
                    .manifest_path
                    .parent()
                    .map(|dir| dir.to_string())
                    .unwrap_or_default()
            })
            .or_else(|| {
                (root_project_name.as_deref() == Some(name.as_str())).then(|| repo_root.to_string())
            });
        if let Some(dir) = collision {
            return Err(Error::WorkspaceNameCollision {
                name: name.clone(),
                dir,
            });
        }
    }

    Ok(DiscoveredWorkspace {
        name,
        packages,
        root_project_name,
        quality_plan,
        pytest,
    })
}

/// Resolve dependency edges to package names. Dependency-group
/// (development) edges that would form a cycle remain compilation inputs
/// but do not order tasks, since PEP 735 groups permit cycles while the
/// task graph is a DAG.
pub(super) fn metadata_internal_dependencies(
    metadata: &UvWorkspaceMetadata,
) -> HashMap<String, HashSet<String>> {
    let members_by_id = metadata
        .members
        .iter()
        .map(|member| (member.id.as_str(), normalize_name(&member.name)))
        .collect::<HashMap<_, _>>();
    metadata
        .members
        .iter()
        .map(|member| {
            let mut dependencies = HashSet::new();
            let mut pending = metadata
                .resolution
                .get(&member.id)
                .into_iter()
                .flat_map(|node| {
                    node.dependencies
                        .iter()
                        .chain(&node.optional_dependencies)
                        .chain(&node.dependency_groups)
                })
                .map(|dependency| dependency.id.as_str())
                .collect::<Vec<_>>();
            let mut visited = HashSet::new();
            while let Some(id) = pending.pop() {
                if !visited.insert(id) {
                    continue;
                }
                if let Some(name) = members_by_id.get(id) {
                    dependencies.insert(name.clone());
                    continue;
                }
                let Some(node) = metadata.resolution.get(id) else {
                    continue;
                };
                if node.kind.is_object() {
                    pending.extend(
                        node.dependencies
                            .iter()
                            .chain(&node.optional_dependencies)
                            .chain(&node.dependency_groups)
                            .map(|dependency| dependency.id.as_str()),
                    );
                }
            }
            (normalize_name(&member.name), dependencies)
        })
        .collect()
}

pub(super) fn connect_packages(
    parsed: Vec<(String, AbsoluteSystemPathBuf, PyProjectManifest)>,
    internal_dependencies: HashMap<String, HashSet<String>>,
    root_tools: &ToolDeclarations,
) -> Vec<UvPackage> {
    let mut graph = petgraph::Graph::<(), ()>::new();
    let node_indices: HashMap<&str, petgraph::graph::NodeIndex> = parsed
        .iter()
        .map(|(name, _, _)| (name.as_str(), graph.add_node(())))
        .collect();
    let mut relationships: HashMap<String, Vec<Relationship>> = HashMap::new();
    let mut dev_edges: Vec<(String, String)> = Vec::new();
    for (name, _, manifest) in &parsed {
        let from = name.as_str();
        relationships.entry(from.to_string()).or_default();
        for (dependency, kind) in manifest.dependencies_with_kind() {
            let Some(dependency_name) = pep508_name(dependency) else {
                continue;
            };
            let to = normalize_name(dependency_name);
            if to == *from
                || !internal_dependencies
                    .get(from)
                    .is_some_and(|dependencies| dependencies.contains(&to))
            {
                continue;
            }
            if kind == DependencyKind::Development {
                dev_edges.push((from.to_string(), to));
            } else {
                graph.add_edge(node_indices[from], node_indices[to.as_str()], ());
                relationships
                    .entry(from.to_string())
                    .or_default()
                    .push(Relationship::internal(to, kind));
            }
        }
    }
    dev_edges.sort();
    dev_edges.dedup();
    for (from, to) in &dev_edges {
        graph.add_edge(node_indices[from.as_str()], node_indices[to.as_str()], ());
    }
    let sccs = petgraph::algo::tarjan_scc(&graph);
    let mut scc_of = HashMap::with_capacity(node_indices.len());
    for (scc, nodes) in sccs.iter().enumerate() {
        for &node in nodes {
            scc_of.insert(node, (scc, nodes.len()));
        }
    }
    for (from, to) in dev_edges {
        let from_scc = scc_of[&node_indices[from.as_str()]];
        let to_scc = scc_of[&node_indices[to.as_str()]];
        if from_scc.0 == to_scc.0 && from_scc.1 > 1 {
            tracing::debug!(
                "dropping dependency-group edge {from} -> {to}: it would create a cycle in the \
                 package graph"
            );
            relationships
                .entry(from)
                .or_default()
                .push(Relationship::internal_input(
                    to,
                    DependencyKind::Development,
                ));
        } else {
            relationships
                .entry(from)
                .or_default()
                .push(Relationship::internal(to, DependencyKind::Development));
        }
    }

    parsed
        .into_iter()
        .map(|(name, manifest_path, manifest)| {
            let member_tools = manifest.tool_declarations(DeclarationOwner::Member);
            let mut package_relationships = relationships.remove(name.as_str()).unwrap_or_default();
            package_relationships
                .sort_by(|left, right| left.declaration_name().cmp(right.declaration_name()));
            package_relationships.dedup();
            UvPackage {
                name,
                manifest_path,
                relationships: package_relationships,
                buildable: manifest.is_buildable(),
                bundled_uv_build_requirement: manifest
                    .bundled_uv_build_requirement()
                    .map(str::to_string),
                quality_plan: QualityPlan::effective(root_tools, &member_tools),
                pytest: member_tools.execution(PythonTool::Pytest),
            }
        })
        .collect()
}
