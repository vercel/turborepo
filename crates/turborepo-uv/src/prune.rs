use super::{resolution::*, tasks::*, *};

// ---------------------------------------------------------------------------
// Prune
// ---------------------------------------------------------------------------

/// Rewrite the workspace root manifest for a pruned repository.
pub fn prune_root_manifest(
    contents: &str,
    kept_dirs: &[String],
    kept_names: &HashSet<String>,
) -> Result<String, Error> {
    let document: toml::Table = contents
        .parse()
        .map_err(|error| Error::ManifestEdit(Box::new(error)))?;
    let normalized_kept: HashSet<String> = kept_dirs.iter().map(|dir| normalize_dir(dir)).collect();

    let uv = document
        .get("tool")
        .and_then(toml::Value::as_table)
        .and_then(|tool| tool.get("uv"))
        .and_then(toml::Value::as_table)
        .ok_or(Error::NotAWorkspace)?;
    let workspace = uv
        .get("workspace")
        .and_then(toml::Value::as_table)
        .ok_or(Error::NotAWorkspace)?;
    let mut editor = turborepo_toml::TomlEditor::new(contents)
        .map_err(|error| Error::ManifestEdit(Box::new(error)))?;

    let mut sorted_dirs = kept_dirs.to_vec();
    sorted_dirs.sort();
    sorted_dirs.dedup();
    if !editor.set_string_array(&["tool", "uv", "workspace"], "members", &sorted_dirs) {
        return Err(Error::NotAWorkspace);
    }
    editor.remove_key(&["tool", "uv", "workspace"], "exclude");
    let _ = workspace;

    if let Some(sources) = uv.get("sources").and_then(toml::Value::as_table) {
        let removed: Vec<String> = sources
            .iter()
            .filter(|(name, value)| {
                let value = value.as_table();
                let workspace_target = value
                    .and_then(|value| value.get("workspace"))
                    .and_then(toml::Value::as_bool)
                    .unwrap_or(false);
                if workspace_target {
                    return !kept_names.contains(&normalize_name(name));
                }
                value
                    .and_then(|value| value.get("path"))
                    .and_then(toml::Value::as_str)
                    .is_some_and(|path| !normalized_kept.contains(&normalize_dir(path)))
            })
            .map(|(name, _)| name.to_string())
            .collect();
        for name in removed {
            editor.remove_table_entry(&["tool", "uv", "sources"], &name);
        }
    }

    Ok(editor.into_string())
}

pub(super) fn normalize_dir(dir: &str) -> String {
    dir.replace('\\', "/")
        .trim_start_matches("./")
        .trim_end_matches('/')
        .to_string()
}

#[derive(Debug)]
pub(super) struct UvPruneKnowledge {
    domain: turborepo_repository::prune_knowledge::PruneDomainId,
    lockfile: Result<String, String>,
    root_manifest: String,
    package_directories: HashMap<String, String>,
    root_project_name: Option<String>,
    metadata: Option<UvWorkspaceMetadata>,
}

impl UvPruneKnowledge {
    pub(super) fn discover(
        repo_root: &AbsoluteSystemPath,
        package_directories: HashMap<String, String>,
        root_project_name: Option<String>,
        lockfile: Result<String, String>,
        metadata: Option<UvWorkspaceMetadata>,
    ) -> Result<Self, Error> {
        let root_manifest = repo_root
            .join_component(PYPROJECT_TOML)
            .read_to_string()
            .map_err(|source| Error::ManifestRead {
                path: repo_root.join_component(PYPROJECT_TOML).to_string(),
                source,
            })?;
        Ok(Self {
            domain: PRUNE_DOMAIN.clone(),
            lockfile,
            root_manifest,
            package_directories,
            root_project_name,
            metadata,
        })
    }
}

impl PruneDomain for UvPruneKnowledge {
    fn id(&self) -> &turborepo_repository::prune_knowledge::PruneDomainId {
        &self.domain
    }

    fn plan(
        &self,
        kept_packages: &[String],
        _options: &PruneOptions,
    ) -> Result<Option<PrunePlan>, turborepo_repository::prune_knowledge::Error> {
        if kept_packages.is_empty() {
            return Ok(None);
        }
        let failed =
            |error: Error| turborepo_repository::prune_knowledge::Error::Failed(Box::new(error));
        let lockfile = self
            .lockfile
            .as_ref()
            .map_err(|reason| failed(Error::ResolutionUnavailable(reason.clone())))?;
        let requested_packages: HashSet<&str> = kept_packages.iter().map(String::as_str).collect();
        let (kept_packages, members) = if let Some(metadata) = &self.metadata {
            let mut roots = kept_packages.to_vec();
            if let Some(root_project) = &self.root_project_name {
                roots.push(root_project.clone());
            }
            let member_ids = metadata
                .members
                .iter()
                .map(|member| (normalize_name(&member.name), member.id.as_str()))
                .collect::<HashMap<_, _>>();
            let mut reachable = HashSet::new();
            for root in &roots {
                let id = member_ids
                    .get(root)
                    .ok_or_else(|| failed(Error::UnknownMetadataNode(root.clone())))?;
                collect_metadata_nodes(metadata, id, &mut reachable).map_err(failed)?;
            }
            let packages = reachable
                .iter()
                .filter_map(|id| metadata.resolution.get(*id))
                .filter_map(|node| {
                    Some(turborepo_lockfiles::UvPackageKey {
                        name: node.name.clone()?,
                        version: node.version.clone(),
                    })
                })
                .collect::<HashSet<_>>();
            let members = metadata
                .members
                .iter()
                .filter(|member| reachable.contains(member.id.as_str()))
                .map(|member| normalize_name(&member.name))
                .collect::<HashSet<_>>();
            (packages, members)
        } else {
            let members = kept_packages
                .iter()
                .cloned()
                .chain(self.root_project_name.iter().cloned())
                .collect::<HashSet<_>>();
            let mut packages = turborepo_lockfiles::uv_package_keys(lockfile)
                .map_err(|error| failed(Error::Lockfile(error)))?;
            packages.retain(|package| {
                !self
                    .package_directories
                    .contains_key(&normalize_name(&package.name))
                    || members.contains(&normalize_name(&package.name))
            });
            (packages, members)
        };
        let pruned_lock = turborepo_lockfiles::uv_prune_lock(lockfile, &kept_packages, &members)
            .map_err(|error| failed(Error::Lockfile(error)))?;

        let mut kept_dirs = Vec::with_capacity(pruned_lock.members.len());
        let mut kept_names = HashSet::with_capacity(pruned_lock.members.len());
        let mut extra_packages = Vec::new();
        for member in &pruned_lock.members {
            if self.root_project_name.as_deref() == Some(member.as_str()) {
                kept_names.insert(member.clone());
                continue;
            }
            let Some(directory) = self.package_directories.get(member) else {
                tracing::warn!(
                    "uv.lock member {member} is not a discovered workspace package; skipping"
                );
                continue;
            };
            kept_dirs.push(directory.clone());
            kept_names.insert(member.clone());
            if !requested_packages.contains(member.as_str()) {
                extra_packages.push(member.clone());
            }
        }
        let pruned_manifest =
            prune_root_manifest(&self.root_manifest, &kept_dirs, &kept_names).map_err(failed)?;
        Ok(Some(PrunePlan {
            extra_packages,
            files: vec![
                PruneFile::text(UV_LOCK, pruned_lock.lockfile, PruneFileTarget::Project),
                PruneFile::text(PYPROJECT_TOML, pruned_manifest, PruneFileTarget::Project),
            ],
            copies: PRUNE_COPY_PATHS
                .into_iter()
                .map(|path| {
                    turborepo_repository::prune_knowledge::PruneCopy::new(
                        path,
                        PruneFileTarget::Project,
                    )
                })
                .collect(),
            patches: Vec::new(),
        }))
    }
}

/// Root files carried into a pruned uv workspace: uv's own configuration and
/// the tool configuration [`hash_input_globs`] treats as task inputs, so tasks
/// in the pruned output see the same configuration they were hashed with.
/// `pyproject.toml` is rewritten separately. `setup.py` and `setup.cfg` are
/// left out: they can configure a root setuptools package whose sources are
/// not carried over, which would break installing the pruned workspace.
pub(super) const PRUNE_COPY_PATHS: [&str; 14] = [
    ".python-version",
    "uv.toml",
    "ruff.toml",
    ".ruff.toml",
    "mypy.ini",
    ".mypy.ini",
    "pyrightconfig.json",
    ".pytest.ini",
    ".pytest.toml",
    "pytest.ini",
    "pytest.toml",
    "tox.ini",
    "ty.toml",
    "conftest.py",
];

pub(super) fn uv_change_observation(
    repo_root: &AbsoluteSystemPath,
    package_directories: &[String],
    probe_env: &ProbeEnv,
) -> ChangeObservation {
    let mut observation = ChangeObservation::new()
        .with_rediscovery_file_name(PYPROJECT_TOML)
        .with_resolution_file(UV_LOCK, RESOLUTION_DOMAIN.clone())
        .with_resolution_file(".python-version", RESOLUTION_DOMAIN.clone())
        .with_resolution_file("uv.toml", RESOLUTION_DOMAIN.clone())
        .with_ignore_prefix(".venv")
        .with_ignore_prefix("dist");
    for name in ["VIRTUAL_ENV", "UV_PROJECT_ENVIRONMENT"] {
        if let Some(path) = probe_env
            .var_os(name)
            .map(|path| {
                AbsoluteSystemPathBuf::from_unknown(repo_root, path.to_string_lossy().as_ref())
            })
            .and_then(|path| repo_root.anchor(&path).ok())
            .filter(|path| path.components().next().is_some())
        {
            observation = observation.with_ignore_prefix(path.to_unix().to_string());
        }
    }
    for directory in std::iter::once("").chain(package_directories.iter().map(String::as_str)) {
        for cache in [
            ".ruff_cache",
            ".pytest_cache",
            ".mypy_cache",
            ".pyright",
            ".ty",
            "__pycache__",
        ] {
            observation = observation.with_ignore_prefix(join_prefix(directory, cache));
        }
    }
    observation
}
