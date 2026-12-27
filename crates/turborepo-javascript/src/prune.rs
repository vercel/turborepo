//! JavaScript prune planning: the immutable knowledge through which the
//! JavaScript ecosystem tells `turbo prune` which workspaces to keep and
//! which files to write.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    io,
    sync::Arc,
};

use turbopath::{
    AbsoluteSystemPath, AbsoluteSystemPathBuf, AnchoredSystemPathBuf, RelativeUnixPathBuf,
};
use turborepo_lockfiles::Lockfile;
pub use turborepo_repository::package_graph::PRUNE_DOMAIN;
use turborepo_repository::{
    external_resolution::{ExternalResolutionData, ExternalResolutionDomain},
    knowledge::{RelationshipKnowledge, RepositoryKnowledge},
    package_json::PackageJson,
    package_manager::{JsPackageManager, npmrc::NpmRc},
    prune_knowledge::{
        Error as PruneKnowledgeError, PruneCopy, PruneDomain, PruneDomainId, PruneFile,
        PruneFileTarget, PruneOptions, PrunePlan,
    },
    relationships::{DependencyKind, RelationshipTarget, internal_task_dependencies},
    repo_files::RepoFiles,
};

use crate::resolution::external_dependencies;

/// A JavaScript patch path that escapes, or resolves outside, the repository.
#[derive(Debug, thiserror::Error)]
pub enum PatchPathError {
    #[error(
        "Invalid patched dependency path `{0}`: path escapes the repository or output directory"
    )]
    InvalidPath(RelativeUnixPathBuf),
    #[error(transparent)]
    Path(#[from] turbopath::PathError),
}

#[derive(Debug, thiserror::Error)]
enum PruneError {
    #[error("Cannot prune without parsed lockfile.")]
    MissingLockfile,
    #[error(transparent)]
    PatchPath(#[from] PatchPathError),
    #[error("I/O error while pruning: {source}")]
    Io {
        operation: &'static str,
        #[source]
        source: io::Error,
    },
    #[error("I/O error while pruning: {0}")]
    CapturedIo(String),
    #[error("{0}")]
    Captured(String),
    #[error("JSON error while pruning: {0}")]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    PackageJson(#[from] turborepo_repository::package_json::Error),
    #[error(transparent)]
    PackageManager(#[from] turborepo_repository::package_manager::Error),
    #[error(transparent)]
    Lockfile(#[from] turborepo_lockfiles::Error),
    #[error(transparent)]
    Path(#[from] turbopath::PathError),
}

fn workspace_dependency_target<'a>(name: &'a str, version: &'a str) -> Option<&'a str> {
    if version == "*" {
        return Some(name);
    }
    let specifier = version.strip_prefix("workspace:")?;
    match specifier.rsplit_once('@') {
        Some((target, "*" | "^" | "~")) if !target.is_empty() => Some(target),
        _ => Some(name),
    }
}

/// Removes the `devDependencies` that name a workspace left out of the pruned
/// repository. `workspace_dependencies` are the workspaces the package graph
/// links for this package: with a package manager that links a workspace for
/// a plain range, the specifier alone does not tell.
fn prune_package_json_dev_dependencies(
    package_json: &mut serde_json::Value,
    excluded_workspaces: &HashSet<String>,
    workspace_dependencies: &HashSet<String>,
) -> bool {
    let Some(dev_dependencies) = package_json
        .get_mut("devDependencies")
        .and_then(serde_json::Value::as_object_mut)
    else {
        return false;
    };

    let original_len = dev_dependencies.len();
    dev_dependencies.retain(|name, version| {
        let Some(version) = version.as_str() else {
            return true;
        };
        workspace_dependency_target(name, version)
            .or_else(|| {
                workspace_dependencies
                    .contains(name)
                    .then_some(name.as_str())
            })
            .is_none_or(|target| !excluded_workspaces.contains(target))
    });
    let changed = dev_dependencies.len() != original_len;
    let remove_dev_dependencies = dev_dependencies.is_empty();
    if remove_dev_dependencies && let Some(package_json) = package_json.as_object_mut() {
        package_json.remove("devDependencies");
    }
    changed
}

fn prune_package_json_workspaces(package_json: &mut serde_json::Value, workspace_paths: &[String]) {
    let Some(workspaces) = package_json.get_mut("workspaces") else {
        return;
    };

    let pruned_workspaces = || {
        workspace_paths
            .iter()
            .map(|workspace| serde_json::Value::String(workspace.clone()))
            .collect::<Vec<_>>()
    };

    match workspaces {
        serde_json::Value::Array(packages) => *packages = pruned_workspaces(),
        serde_json::Value::Object(config) => {
            if let Some(packages) = config.get_mut("packages") {
                *packages = serde_json::Value::Array(pruned_workspaces());
            }
        }
        _ => {}
    }
}

fn collect_patch_paths(
    lockfile: &dyn Lockfile,
    root_package_json: &PackageJson,
    repo_root: &AbsoluteSystemPath,
    package_manager: &JsPackageManager,
    pnpm_workspace_config: Option<&str>,
) -> Result<Vec<RelativeUnixPathBuf>, PruneError> {
    let mut patches = lockfile.patches()?;
    let patch_keys = lockfile.patch_keys();

    if !patch_keys.is_empty() {
        patches.extend(package_json_patch_paths(root_package_json, &patch_keys));

        if package_manager.is_pnpm_family() {
            patches.extend(
                turborepo_repository::package_manager::pnpm::patch_paths_for_keys_in_contents(
                    pnpm_workspace_config,
                    &patch_keys,
                )
                .map_err(|source| PruneError::Io {
                    operation: "collect_patch_paths",
                    source,
                })?,
            );
        }
    }

    patches.sort();
    patches.dedup();
    validate_patch_source_paths(repo_root, &patches)?;
    Ok(patches)
}

fn validate_patch_source_paths(
    repo_root: &AbsoluteSystemPath,
    patches: &[RelativeUnixPathBuf],
) -> Result<(), PatchPathError> {
    for patch in patches {
        resolve_patch_source_path(repo_root, patch)?;
    }
    Ok(())
}

/// Resolve the original path components before checking canonical containment.
/// Cleaning `symlink/..` first can hide a traversal outside the repository.
/// Copying must use the returned path, not resolve the untrusted path again.
pub fn resolve_patch_source_path(
    repo_root: &AbsoluteSystemPath,
    patch: &RelativeUnixPathBuf,
) -> Result<Option<AbsoluteSystemPathBuf>, PatchPathError> {
    if !repo_root
        .join_unix_path(patch)
        .starts_with(repo_root.as_std_path())
    {
        return Err(PatchPathError::InvalidPath(patch.clone()));
    }

    let patch_path = repo_root.resolve(&patch.to_anchored_system_path_buf());
    if !patch_path.try_exists()? {
        return Ok(None);
    }
    let patch_realpath = patch_path.to_realpath()?;
    let repo_root_realpath = repo_root.to_realpath()?;
    if !patch_realpath.starts_with(repo_root_realpath.as_std_path()) {
        return Err(PatchPathError::InvalidPath(patch.clone()));
    }
    Ok(Some(patch_realpath))
}

fn package_json_patch_paths(
    package_json: &PackageJson,
    patch_keys: &[String],
) -> Vec<RelativeUnixPathBuf> {
    let patch_keys: BTreeSet<_> = patch_keys.iter().map(String::as_str).collect();
    let mut patches = Vec::new();

    if let Some(patched_dependencies) = package_json.patched_dependencies.as_ref() {
        patches.extend(
            patched_dependencies.iter().filter_map(|(key, path)| {
                patch_keys.contains(key.as_str()).then_some(path.clone())
            }),
        );
    }

    if let Some(patched_dependencies) = package_json
        .pnpm
        .as_ref()
        .and_then(|config| config.patched_dependencies.as_ref())
    {
        patches.extend(
            patched_dependencies.iter().filter_map(|(key, path)| {
                patch_keys.contains(key.as_str()).then_some(path.clone())
            }),
        );
    }

    patches
}

fn merge_preserving_key_order(
    original: &serde_json::Value,
    pruned: &serde_json::Value,
) -> serde_json::Value {
    match (original, pruned) {
        (serde_json::Value::Object(orig_map), serde_json::Value::Object(pruned_map)) => {
            let mut result = serde_json::Map::new();
            for (key, orig_val) in orig_map {
                if let Some(pruned_val) = pruned_map.get(key) {
                    result.insert(
                        key.clone(),
                        merge_preserving_key_order(orig_val, pruned_val),
                    );
                }
            }
            for (key, pruned_val) in pruned_map {
                if !orig_map.contains_key(key) {
                    result.insert(key.clone(), pruned_val.clone());
                }
            }
            serde_json::Value::Object(result)
        }
        (_, pruned) => pruned.clone(),
    }
}

#[derive(Debug)]
struct JavaScriptPrunePackage {
    identity: String,
    manifest_name: String,
    directory: String,
    definition_path: String,
    definition_contents: Result<String, String>,
}

/// Immutable JavaScript discovery facts needed to plan a prune. Captured with
/// the package graph generation; planning never invokes discovery or a
/// toolchain.
#[derive(Debug)]
pub(crate) struct JavaScriptPruneKnowledge {
    domain: PruneDomainId,
    repo_root: AbsoluteSystemPathBuf,
    package_manager: JsPackageManager,
    lockfile: Option<Arc<dyn Lockfile>>,
    uses_per_workspace_lockfiles: bool,
    root_definition: String,
    root_package_json: PackageJson,
    root_package_contents: Result<String, String>,
    pnpm_workspace_config: Result<Option<String>, String>,
    workspace_configuration_paths: Result<Vec<String>, String>,
    packages: Vec<JavaScriptPrunePackage>,
    by_identity: HashMap<String, usize>,
    by_directory: HashMap<String, String>,
    resolved_external_dependencies: Option<HashMap<String, BTreeMap<String, String>>>,
    required_external_peers: HashMap<String, BTreeMap<String, String>>,
    workspace_dependencies: HashMap<String, HashSet<String>>,
}

impl JavaScriptPruneKnowledge {
    #[expect(
        clippy::expect_used,
        clippy::too_many_arguments,
        reason = "graph assembly supplies the immutable prune inputs"
    )]
    pub(crate) fn new(
        repo_root: &AbsoluteSystemPath,
        knowledge: &RepositoryKnowledge,
        relationships: &RelationshipKnowledge,
        package_manager: &JsPackageManager,
        root_package_json: &PackageJson,
        workspace_manifest_contents: Option<&HashMap<AnchoredSystemPathBuf, String>>,
        lockfile: Option<Arc<dyn Lockfile>>,
        resolution_domain: Option<&ExternalResolutionDomain>,
    ) -> Self {
        let root_definition_anchored = knowledge
            .root_javascript_scope()
            .map(|scope| scope.definition_path().to_owned())
            .unwrap_or_else(|| {
                AnchoredSystemPathBuf::try_from("package.json").expect("static path")
            });
        let root_definition = root_definition_anchored.to_unix().to_string();
        let root_package_contents = repo_root
            .resolve(&root_definition_anchored)
            .read_to_string()
            .map_err(|error| error.to_string());

        let mut packages = Vec::new();
        let mut by_identity = HashMap::new();
        let mut by_directory = HashMap::new();
        for (identity, directory) in knowledge.package_json_packages() {
            let definition_anchored = if identity == "//" {
                root_definition_anchored.clone()
            } else {
                knowledge
                    .scope(identity)
                    .map(|scope| scope.definition_path().to_owned())
                    .unwrap_or_else(|| {
                        AnchoredSystemPathBuf::try_from("package.json").expect("static path")
                    })
            };
            let definition_contents = if identity == "//" {
                root_package_contents.clone()
            } else if let Some(contents) =
                workspace_manifest_contents.and_then(|contents| contents.get(&definition_anchored))
            {
                Ok(contents.clone())
            } else {
                repo_root
                    .resolve(&definition_anchored)
                    .read_to_string()
                    .map_err(|error| error.to_string())
            };
            let package = JavaScriptPrunePackage {
                identity: identity.to_string(),
                manifest_name: knowledge.manifest_name(identity).to_string(),
                directory: directory.to_unix().to_string(),
                definition_path: definition_anchored.to_unix().to_string(),
                definition_contents,
            };
            by_directory.insert(package.directory.clone(), package.identity.clone());
            by_identity.insert(package.identity.clone(), packages.len());
            packages.push(package);
        }

        let resolved_external_dependencies = resolution_domain
            .map(ExternalResolutionDomain::data)
            .and_then(|data| match data {
                ExternalResolutionData::Resolved { .. } => {
                    Some(external_dependencies(knowledge, relationships))
                }
                _ => None,
            });

        let mut required_external_peers = HashMap::new();
        for package in &packages {
            let peers = relationships
                .relationships_for_source(&package.identity)
                .iter()
                .filter_map(|relationship| {
                    if relationship.kind() != (DependencyKind::Peer { optional: false }) {
                        return None;
                    }
                    let RelationshipTarget::UnresolvedExternal { specifier, .. } =
                        relationship.target()
                    else {
                        return None;
                    };
                    let declaration_name = relationship.declaration_name();
                    if declaration_name == "//" || knowledge.scope(declaration_name).is_some() {
                        return None;
                    }
                    Some((declaration_name.to_string(), specifier.clone()))
                })
                .collect::<BTreeMap<_, _>>();
            if !peers.is_empty() {
                required_external_peers.insert(package.identity.clone(), peers);
            }
        }

        let mut workspace_dependencies = HashMap::new();
        for package in &packages {
            let dependencies = internal_task_dependencies(
                relationships.relationships_for_source(&package.identity),
            )
            .into_iter()
            .filter_map(|(target, _)| {
                knowledge
                    .scope(target)
                    .map(|_| knowledge.manifest_name(target).to_string())
            })
            .collect::<HashSet<_>>();
            workspace_dependencies.insert(package.identity.clone(), dependencies);
        }

        let uses_per_workspace_lockfiles = package_manager.is_pnpm_family()
            && NpmRc::from_file(repo_root)
                .unwrap_or_default()
                .shared_workspace_lockfile
                == Some(false);
        let pnpm_workspace_config = if package_manager.is_pnpm_family() {
            let path = repo_root.join_component(
                turborepo_repository::package_manager::pnpm::WORKSPACE_CONFIGURATION_PATH,
            );
            match path.try_exists() {
                Ok(true) => path
                    .read_to_string()
                    .map(Some)
                    .map_err(|error| error.to_string()),
                Ok(false) => Ok(None),
                Err(error) => Err(error.to_string()),
            }
        } else {
            Ok(None)
        };
        let workspace_configuration_paths = package_manager
            .workspace_configuration_paths(repo_root, &RepoFiles::new())
            .map(|paths| paths.into_iter().map(str::to_string).collect::<Vec<_>>())
            .map_err(|error| error.to_string());

        Self {
            domain: PRUNE_DOMAIN.clone(),
            repo_root: repo_root.to_owned(),
            package_manager: *package_manager,
            lockfile,
            uses_per_workspace_lockfiles,
            root_definition: root_definition.clone(),
            root_package_json: root_package_json.clone(),
            root_package_contents,
            pnpm_workspace_config,
            workspace_configuration_paths,
            packages,
            by_identity,
            by_directory,
            resolved_external_dependencies,
            required_external_peers,
            workspace_dependencies,
        }
    }

    fn lockfile_keys(
        &self,
        kept_packages: &[String],
        lockfile: &dyn Lockfile,
    ) -> Result<Vec<String>, PruneError> {
        let mut keys = HashSet::new();
        if let Some(dependencies) = &self.resolved_external_dependencies {
            let workspaces = kept_packages
                .iter()
                .filter_map(|identity| {
                    let index = self.by_identity.get(identity)?;
                    let directory = self.packages[*index].directory.clone();
                    let dependencies = dependencies.get(&directory)?.clone();
                    Some((directory, dependencies))
                })
                .collect::<HashMap<_, _>>();
            let closures = turborepo_lockfiles::required_all_transitive_closures_indexed(
                lockfile, workspaces, false,
            )?;
            keys.extend(closures.packages.iter().map(|package| package.key.clone()));
        }

        for identity in kept_packages {
            let Some(index) = self.by_identity.get(identity) else {
                continue;
            };
            let package = &self.packages[*index];
            let Some(peers) = self
                .required_external_peers
                .get(identity)
                .filter(|peers| !peers.is_empty())
            else {
                continue;
            };
            keys.extend(
                turborepo_lockfiles::required_transitive_closure(
                    lockfile,
                    &package.directory,
                    peers.clone(),
                    false,
                )?
                .into_iter()
                .map(|package| package.key),
            );
        }

        let mut keys = keys.into_iter().collect::<Vec<_>>();
        keys.sort();
        Ok(keys)
    }
}

impl PruneDomain for JavaScriptPruneKnowledge {
    fn id(&self) -> &PruneDomainId {
        &self.domain
    }

    fn plan(
        &self,
        kept_packages: &[String],
        options: &PruneOptions,
    ) -> Result<Option<PrunePlan>, PruneKnowledgeError> {
        if kept_packages.is_empty() {
            return Ok(None);
        }
        let failed = |error: PruneError| PruneKnowledgeError::Failed(Box::new(error));
        let kept: HashSet<&str> = kept_packages.iter().map(String::as_str).collect();
        let mut workspace_paths = kept_packages
            .iter()
            .filter(|identity| identity.as_str() != "//")
            .filter_map(|identity| {
                self.by_identity
                    .get(identity)
                    .map(|index| self.packages[*index].directory.clone())
            })
            .collect::<Vec<_>>();

        let mut extra_packages = Vec::new();
        if let Some(lockfile) = self.lockfile.as_deref() {
            let linked = lockfile
                .linked_workspaces(&workspace_paths)
                .map_err(|error| failed(PruneError::Lockfile(error)))?;
            let mut linked_paths = BTreeSet::new();
            for path in linked {
                let Some(identity) = self.by_directory.get(&path) else {
                    continue;
                };
                if identity == "//" {
                    continue;
                }
                linked_paths.insert(path);
                if !kept.contains(identity.as_str()) {
                    extra_packages.push(identity.clone());
                }
            }
            for path in linked_paths {
                if !workspace_paths.contains(&path) {
                    workspace_paths.push(path);
                }
            }
            extra_packages.sort();
            extra_packages.dedup();
        }

        // Exclusion decisions use the complete retained selection, including
        // package.json scopes owned by another prune domain.
        let retained: HashSet<String> = if options.retained_packages.is_empty() {
            kept_packages
                .iter()
                .cloned()
                .chain(extra_packages.iter().cloned())
                .collect()
        } else {
            options.retained_packages.iter().cloned().collect()
        };

        let lockfile = self
            .lockfile
            .as_deref()
            .ok_or_else(|| failed(PruneError::MissingLockfile))?;
        let lockfile_keys = self
            .lockfile_keys(kept_packages, lockfile)
            .map_err(failed)?;
        let subgraph = lockfile
            .subgraph(&workspace_paths, &lockfile_keys)
            .map_err(|error| failed(PruneError::Lockfile(error)))?;

        let lockfile_name = self.package_manager.lockfile_name();
        let mut plan = PrunePlan {
            extra_packages,
            ..Default::default()
        };
        if self.uses_per_workspace_lockfiles {
            plan.copies.push(PruneCopy::new(
                lockfile_name,
                PruneFileTarget::OutputRootAndDockerJson,
            ));
        } else {
            let encoded = subgraph
                .encode()
                .map_err(|error| failed(PruneError::Lockfile(error)))?;
            plan.files.push(PruneFile::bytes(
                lockfile_name,
                encoded,
                PruneFileTarget::OutputRootAndDockerJson,
            ));
        }

        let root_package_json = &self.root_package_json;
        let original_root_contents = self
            .root_package_contents
            .as_ref()
            .map_err(|error| failed(PruneError::CapturedIo(error.clone())))?;
        let pnpm_workspace_config = self
            .pnpm_workspace_config
            .as_ref()
            .map_err(|error| failed(PruneError::Captured(error.clone())))?;
        let original_patches = collect_patch_paths(
            lockfile,
            root_package_json,
            &self.repo_root,
            &self.package_manager,
            pnpm_workspace_config.as_deref(),
        )
        .map_err(failed)?;
        let pruned_patches = if original_patches.is_empty() {
            Vec::new()
        } else {
            collect_patch_paths(
                subgraph.as_ref(),
                root_package_json,
                &self.repo_root,
                &self.package_manager,
                pnpm_workspace_config.as_deref(),
            )
            .map_err(failed)?
        };
        plan.patches = pruned_patches.iter().map(ToString::to_string).collect();

        let excluded_dev_workspaces =
            if options.production && self.package_manager.requires_dev_workspaces_on_install() {
                self.packages
                    .iter()
                    .filter(|package| {
                        package.identity != "//" && !retained.contains(package.identity.as_str())
                    })
                    .map(|package| package.manifest_name.clone())
                    .collect::<HashSet<_>>()
            } else {
                HashSet::new()
            };

        let original_value: serde_json::Value = serde_json::from_str(original_root_contents)
            .map_err(|error| failed(PruneError::Json(error)))?;
        if !original_patches.is_empty()
            || original_value.get("workspaces").is_some()
            || !excluded_dev_workspaces.is_empty()
        {
            let pruned_json = if original_patches.is_empty() {
                root_package_json.clone()
            } else {
                self.package_manager.prune_patched_packages(
                    root_package_json,
                    &pruned_patches,
                    &self.repo_root,
                )
            };
            let mut pruned_value = serde_json::to_value(&pruned_json)
                .map_err(|error| failed(PruneError::Json(error)))?;
            prune_package_json_workspaces(&mut pruned_value, &workspace_paths);
            let root_workspace_dependencies = self
                .workspace_dependencies
                .get("//")
                .cloned()
                .unwrap_or_default();
            prune_package_json_dev_dependencies(
                &mut pruned_value,
                &excluded_dev_workspaces,
                &root_workspace_dependencies,
            );
            let merged = merge_preserving_key_order(&original_value, &pruned_value);
            let mut contents = serde_json::to_string_pretty(&merged)
                .map_err(|error| failed(PruneError::Json(error)))?;
            contents.push('\n');
            plan.files.push(PruneFile::text(
                self.root_definition.clone(),
                contents,
                PruneFileTarget::Project,
            ));
        } else {
            plan.copies.push(PruneCopy::new(
                self.root_definition.clone(),
                PruneFileTarget::Project,
            ));
        }

        if !excluded_dev_workspaces.is_empty() {
            for package in &self.packages {
                if package.identity == "//" || !kept.contains(package.identity.as_str()) {
                    continue;
                }
                let contents = package
                    .definition_contents
                    .as_ref()
                    .map_err(|error| failed(PruneError::CapturedIo(error.clone())))?;
                let mut package_json_value: serde_json::Value = serde_json::from_str(contents)
                    .map_err(|error| failed(PruneError::Json(error)))?;
                let workspace_dependencies = self
                    .workspace_dependencies
                    .get(&package.identity)
                    .cloned()
                    .unwrap_or_default();
                if prune_package_json_dev_dependencies(
                    &mut package_json_value,
                    &excluded_dev_workspaces,
                    &workspace_dependencies,
                ) {
                    let mut contents = serde_json::to_string_pretty(&package_json_value)
                        .map_err(|error| failed(PruneError::Json(error)))?;
                    contents.push('\n');
                    plan.files.push(PruneFile::text(
                        package.definition_path.clone(),
                        contents,
                        PruneFileTarget::Project,
                    ));
                }
            }
        }

        if self.uses_per_workspace_lockfiles {
            for package in &self.packages {
                if package.identity == "//"
                    || package.directory.is_empty()
                    || !kept.contains(package.identity.as_str())
                {
                    continue;
                }
                plan.copies.push(PruneCopy::new(
                    format!("{}/{}", package.directory, lockfile_name),
                    PruneFileTarget::DockerJson,
                ));
            }
        }

        let mut rendered_workspace_config = None;
        if let Some(contents) = pnpm_workspace_config.as_deref() {
            let path = turborepo_repository::package_manager::pnpm::WORKSPACE_CONFIGURATION_PATH;
            let contents =
                turborepo_repository::package_manager::pnpm::prune_workspace_patches_contents(
                    contents,
                    &pruned_patches,
                )
                .map_err(|error| {
                    failed(PruneError::Io {
                        operation: "prune_workspace_patches",
                        source: error,
                    })
                })?;
            plan.files
                .push(PruneFile::text(path, contents, PruneFileTarget::AllLayers));
            rendered_workspace_config = Some(path.to_string());
        }
        let workspace_configuration_paths = self
            .workspace_configuration_paths
            .as_ref()
            .map_err(|error| failed(PruneError::Captured(error.clone())))?;
        for path in workspace_configuration_paths {
            if rendered_workspace_config.as_deref() == Some(path.as_str()) {
                continue;
            }
            plan.copies
                .push(PruneCopy::new(path.clone(), PruneFileTarget::AllLayers));
        }

        Ok(Some(plan))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use turbopath::AbsoluteSystemPathBuf;
    use turborepo_repository::{
        package_graph::PackageGraph, package_json::PackageJson, package_manager::JsPackageManager,
        test_support::StaticPackageDiscovery,
    };

    use super::*;

    fn graph_with_manifests(
        root: &AbsoluteSystemPathBuf,
        package_manager: JsPackageManager,
        root_manifest: serde_json::Value,
        manifests: HashMap<AbsoluteSystemPathBuf, PackageJson>,
    ) -> PackageGraph {
        // The graph is built synchronously in tests through the same builder.
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(
                crate::graph_builder(root, PackageJson::from_value(root_manifest).unwrap())
                    .with_package_discovery(StaticPackageDiscovery::empty(package_manager))
                    .with_package_jsons(Some(manifests))
                    .build(),
            )
            .unwrap()
    }

    #[test]
    fn prune_workspaces_replaces_top_level_workspace_list() {
        let mut package_json = json!({
            "name": "repo",
            "workspaces": ["app", "scripts", "packages/*"]
        });

        prune_package_json_workspaces(&mut package_json, &["app".into(), "packages/ui".into()]);

        assert_eq!(package_json["workspaces"], json!(["app", "packages/ui"]));
    }

    #[test]
    fn prune_workspaces_preserves_nested_workspace_metadata() {
        let mut package_json = json!({
            "name": "repo",
            "workspaces": {
                "packages": ["app", "scripts", "packages/*"],
                "catalog": {
                    "react": "latest"
                }
            }
        });

        prune_package_json_workspaces(&mut package_json, &["app".into()]);

        assert_eq!(package_json["workspaces"]["packages"], json!(["app"]));
        assert_eq!(
            package_json["workspaces"]["catalog"],
            json!({"react": "latest"})
        );
    }

    #[test]
    fn merge_preserves_key_order() {
        let original: serde_json::Value = serde_json::from_str(
            r#"{"z_last": 1, "a_first": 2, "m_middle": {"nested_z": true, "nested_a": false}}"#,
        )
        .unwrap();
        let pruned =
            json!({"a_first": 2, "m_middle": {"nested_a": false, "nested_z": true}, "z_last": 1});

        let merged = merge_preserving_key_order(&original, &pruned);
        let keys: Vec<_> = merged.as_object().unwrap().keys().collect();
        assert_eq!(keys, vec!["z_last", "a_first", "m_middle"]);

        let nested_keys: Vec<_> = merged["m_middle"].as_object().unwrap().keys().collect();
        assert_eq!(nested_keys, vec!["nested_z", "nested_a"]);
    }

    #[test]
    fn merge_drops_removed_keys() {
        let original: serde_json::Value =
            serde_json::from_str(r#"{"keep": 1, "drop": 2, "also_keep": 3}"#).unwrap();
        let pruned = json!({"keep": 1, "also_keep": 3});

        let merged = merge_preserving_key_order(&original, &pruned);
        let keys: Vec<_> = merged.as_object().unwrap().keys().collect();
        assert_eq!(keys, vec!["keep", "also_keep"]);
    }

    #[test]
    fn prune_dev_dependencies_removes_excluded_workspaces() {
        let mut package_json = json!({
            "name": "app",
            "devDependencies": {
                "included": "workspace:*",
                "excluded": "workspace:*",
                "plain": "^1.0.0"
            }
        });
        let excluded = HashSet::from(["excluded".to_string()]);
        let workspace_dependencies = HashSet::from(["included".to_string(), "plain".to_string()]);
        assert!(prune_package_json_dev_dependencies(
            &mut package_json,
            &excluded,
            &workspace_dependencies
        ));
        assert_eq!(
            package_json["devDependencies"],
            json!({"included": "workspace:*", "plain": "^1.0.0"})
        );
    }

    #[test]
    fn prune_domain_plans_patched_root_manifest_and_workspace_members() {
        let tempdir = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tempdir.path()).unwrap();
        root.join_component("package.json")
            .create_with_contents(
                json!({
                    "name": "repo",
                    "packageManager": "npm@10.5.0",
                    "workspaces": ["packages/*"],
                    "dependencies": {"left-pad": "^1.0.0"}
                })
                .to_string(),
            )
            .unwrap();
        root.join_component("package-lock.json")
            .create_with_contents(
                json!({
                    "name": "repo",
                    "lockfileVersion": 3,
                    "requires": true,
                    "packages": {
                        "": {"name": "repo", "workspaces": ["packages/*"], "dependencies": {"left-pad": "^1.0.0"}},
                        "node_modules/left-pad": {"version": "1.0.0"},
                        "packages/app": {"name": "app", "version": "1.0.0"}
                    }
                })
                .to_string(),
            )
            .unwrap();
        let app_dir = root.join_components(&["packages", "app"]);
        app_dir.create_dir_all().unwrap();
        app_dir
            .join_component("package.json")
            .create_with_contents(json!({"name": "app"}).to_string())
            .unwrap();

        let graph = graph_with_manifests(
            &root,
            JsPackageManager::npm(),
            json!({
                "name": "repo",
                "packageManager": "npm@10.5.0",
                "workspaces": ["packages/*"],
                "dependencies": {"left-pad": "^1.0.0"}
            }),
            HashMap::from([(
                app_dir.join_component("package.json"),
                PackageJson::from_value(json!({"name": "app"})).unwrap(),
            )]),
        );
        let plan = graph
            .prune_plan(
                &PRUNE_DOMAIN,
                &["//".into(), "app".into()],
                &PruneOptions::default(),
            )
            .unwrap();
        let plan = plan.expect("js domain plans a kept workspace");
        assert!(plan.files.iter().any(|file| file.path == "package.json"));
        let lockfile = plan
            .files
            .iter()
            .find(|file| file.path == "package-lock.json")
            .expect("the pruned lockfile is a planned file");
        let lockfile = String::from_utf8(lockfile.contents.clone()).unwrap();
        assert!(lockfile.contains("left-pad"), "{lockfile}");
    }

    #[test]
    fn prune_domain_reports_lockfile_linked_workspaces_before_final_plan() {
        let tempdir = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tempdir.path()).unwrap();
        root.join_component("package.json")
            .create_with_contents(
                json!({
                    "name": "repo",
                    "packageManager": "vlt@1.9.0",
                    "workspaces": ["packages/*"]
                })
                .to_string(),
            )
            .unwrap();
        root.join_component("vlt-lock.json")
            .create_with_contents(
                r#"{
  "lockfileVersion": 1,
  "options": {},
  "nodes": {
    "~npm~is-odd@3.0.1": [0,"is-odd"]
  },
  "edges": {
    "workspace~packages+app is-odd": "prod ^3.0.1 ~npm~is-odd@3.0.1",
    "~npm~is-odd@3.0.1 is-number": "prod ^6.0.0 workspace~packages+is-number"
  }
}
"#,
            )
            .unwrap();
        let mut manifests = HashMap::new();
        for (name, fields) in [
            ("app", json!({"dependencies": {"is-odd": "^3.0.1"}})),
            ("is-number", json!({"version": "6.0.0"})),
        ] {
            let dir = root.join_components(&["packages", name]);
            dir.create_dir_all().unwrap();
            let mut manifest = json!({"name": name, "version": "1.0.0"});
            manifest
                .as_object_mut()
                .unwrap()
                .extend(fields.as_object().unwrap().clone());
            let path = dir.join_component("package.json");
            path.create_with_contents(manifest.to_string()).unwrap();
            manifests.insert(path, PackageJson::from_value(manifest).unwrap());
        }
        let graph = graph_with_manifests(
            &root,
            JsPackageManager::vlt(),
            json!({
                "name": "repo",
                "packageManager": "vlt@1.9.0",
                "workspaces": ["packages/*"]
            }),
            manifests,
        );

        let first = graph
            .prune_plan(
                &PRUNE_DOMAIN,
                &["//".into(), "app".into()],
                &PruneOptions::default(),
            )
            .unwrap()
            .unwrap();
        assert_eq!(first.extra_packages, ["is-number"]);
        assert!(first.files.iter().any(|file| file.path == "package.json"));
        assert!(first.files.iter().any(|file| file.path == "vlt-lock.json"));

        let final_plan = graph
            .prune_plan(
                &PRUNE_DOMAIN,
                &["//".into(), "app".into(), "is-number".into()],
                &PruneOptions::default(),
            )
            .unwrap()
            .unwrap();
        assert!(final_plan.extra_packages.is_empty());
        let lockfile = final_plan
            .files
            .iter()
            .find(|file| file.path == "vlt-lock.json")
            .expect("the pruned lockfile is a planned file");
        let lockfile = String::from_utf8(lockfile.contents.clone()).unwrap();
        assert!(lockfile.contains("workspace~packages+app is-odd"));
        assert!(lockfile.contains("workspace~packages+is-number"));
    }

    #[test]
    fn prune_domain_uses_manifest_contents_captured_with_the_graph() {
        let tempdir = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tempdir.path()).unwrap();
        let root_manifest_path = root.join_component("package.json");
        root_manifest_path
            .create_with_contents(
                json!({
                    "name": "repo",
                    "packageManager": "npm@10.5.0",
                    "workspaces": ["packages/*"],
                    "dependencies": {"left-pad": "^1.0.0"}
                })
                .to_string(),
            )
            .unwrap();
        root.join_component("package-lock.json")
            .create_with_contents(
                json!({
                    "name": "repo",
                    "lockfileVersion": 3,
                    "requires": true,
                    "packages": {
                        "": {"name": "repo", "workspaces": ["packages/*"], "dependencies": {"left-pad": "^1.0.0"}},
                        "node_modules/left-pad": {"version": "1.0.0"},
                        "packages/app": {"name": "app", "version": "1.0.0"}
                    }
                })
                .to_string(),
            )
            .unwrap();
        let app_dir = root.join_components(&["packages", "app"]);
        app_dir.create_dir_all().unwrap();
        let app_manifest_path = app_dir.join_component("package.json");
        app_manifest_path
            .create_with_contents(json!({"name": "app"}).to_string())
            .unwrap();

        let graph = graph_with_manifests(
            &root,
            JsPackageManager::npm(),
            json!({
                "name": "repo",
                "packageManager": "npm@10.5.0",
                "workspaces": ["packages/*"],
                "dependencies": {"left-pad": "^1.0.0"}
            }),
            HashMap::from([(
                app_manifest_path.clone(),
                PackageJson::from_value(json!({"name": "app"})).unwrap(),
            )]),
        );

        let kept = ["//".into(), "app".into()];
        let first = graph
            .prune_plan(&PRUNE_DOMAIN, &kept, &PruneOptions::default())
            .unwrap()
            .unwrap();

        root_manifest_path
            .create_with_contents(
                json!({
                    "name": "repo",
                    "packageManager": "npm@10.5.0",
                    "workspaces": ["packages/*"],
                    "dependencies": {"right-pad": "^2.0.0"}
                })
                .to_string(),
            )
            .unwrap();
        std::fs::remove_file(app_manifest_path.as_std_path()).unwrap();
        std::fs::remove_file(root.join_component("package-lock.json").as_std_path()).unwrap();

        let second = graph
            .prune_plan(&PRUNE_DOMAIN, &kept, &PruneOptions::default())
            .unwrap()
            .unwrap();
        assert_eq!(first, second);
    }

    #[test]
    fn prune_domain_uses_pnpm_config_captured_with_the_graph() {
        let tempdir = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tempdir.path()).unwrap();
        let root_manifest_path = root.join_component("package.json");
        root_manifest_path
            .create_with_contents(
                json!({"name": "repo", "packageManager": "pnpm@9.0.0"}).to_string(),
            )
            .unwrap();
        let workspace_config_path = root.join_component("pnpm-workspace.yaml");
        workspace_config_path
            .create_with_contents("packages:\n  - packages/*\n")
            .unwrap();
        root.join_component("pnpm-lock.yaml")
            .create_with_contents(
                "lockfileVersion: '9.0'\nimporters:\n  .: {}\n  packages/app: {}\n",
            )
            .unwrap();
        let app_dir = root.join_components(&["packages", "app"]);
        app_dir.create_dir_all().unwrap();
        let app_manifest_path = app_dir.join_component("package.json");
        app_manifest_path
            .create_with_contents(json!({"name": "app"}).to_string())
            .unwrap();

        let graph = graph_with_manifests(
            &root,
            JsPackageManager::pnpm9(),
            json!({"name": "repo", "packageManager": "pnpm@9.0.0"}),
            HashMap::from([(
                app_manifest_path.clone(),
                PackageJson::from_value(json!({"name": "app"})).unwrap(),
            )]),
        );
        let kept = ["//".into(), "app".into()];
        let first = graph
            .prune_plan(&PRUNE_DOMAIN, &kept, &PruneOptions::default())
            .unwrap()
            .unwrap();
        assert!(
            first
                .files
                .iter()
                .any(|file| file.path == "pnpm-workspace.yaml")
        );

        workspace_config_path
            .create_with_contents("packages: []\n")
            .unwrap();
        std::fs::remove_file(root_manifest_path.as_std_path()).unwrap();
        std::fs::remove_file(app_manifest_path.as_std_path()).unwrap();

        let second = graph
            .prune_plan(&PRUNE_DOMAIN, &kept, &PruneOptions::default())
            .unwrap()
            .unwrap();
        assert_eq!(first, second);
    }

    #[test]
    fn prune_domain_uses_workspace_manifest_contents_captured_with_the_graph() {
        let tempdir = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tempdir.path()).unwrap();
        root.join_component("package.json")
            .create_with_contents(
                json!({
                    "name": "repo",
                    "packageManager": "vlt@1.9.0",
                    "workspaces": ["packages/*"]
                })
                .to_string(),
            )
            .unwrap();
        root.join_component("vlt-lock.json")
            .create_with_contents(
                r#"{
  "lockfileVersion": 1,
  "options": {},
  "nodes": {
    "~npm~kind-of@6.0.3": [0,"kind-of"]
  },
  "edges": {
    "workspace~packages+app devtool": "dev ^1.0.0 workspace~packages+devtool",
    "workspace~packages+devtool kind-of": "prod ^6.0.3 ~npm~kind-of@6.0.3"
  }
}
"#,
            )
            .unwrap();
        let mut manifests = HashMap::new();
        for (name, fields) in [
            ("app", json!({"devDependencies": {"devtool": "^1.0.0"}})),
            ("devtool", json!({"dependencies": {"kind-of": "^6.0.3"}})),
        ] {
            let dir = root.join_components(&["packages", name]);
            dir.create_dir_all().unwrap();
            let mut manifest = json!({"name": name, "version": "1.0.0"});
            manifest
                .as_object_mut()
                .unwrap()
                .extend(fields.as_object().unwrap().clone());
            let path = dir.join_component("package.json");
            path.create_with_contents(manifest.to_string()).unwrap();
            manifests.insert(path, PackageJson::from_value(manifest).unwrap());
        }
        let graph = graph_with_manifests(
            &root,
            JsPackageManager::vlt(),
            json!({
                "name": "repo",
                "packageManager": "vlt@1.9.0",
                "workspaces": ["packages/*"]
            }),
            manifests,
        );
        let kept = ["//".into(), "app".into()];
        let options = PruneOptions {
            production: true,
            retained_packages: kept.to_vec(),
        };
        let first = graph
            .prune_plan(&PRUNE_DOMAIN, &kept, &options)
            .unwrap()
            .unwrap();
        let app_manifest = first
            .files
            .iter()
            .find(|file| file.path == "packages/app/package.json")
            .expect("the app manifest is rewritten");
        let app_manifest = String::from_utf8(app_manifest.contents.clone()).unwrap();
        assert!(!app_manifest.contains("devtool"), "{app_manifest}");

        std::fs::remove_file(
            root.join_components(&["packages", "app", "package.json"])
                .as_std_path(),
        )
        .unwrap();
        std::fs::remove_file(root.join_component("package.json").as_std_path()).unwrap();
        std::fs::remove_file(root.join_component("vlt-lock.json").as_std_path()).unwrap();

        let second = graph
            .prune_plan(&PRUNE_DOMAIN, &kept, &options)
            .unwrap()
            .unwrap();
        assert_eq!(first, second);
    }

    #[test]
    fn production_preserves_dev_dependency_on_another_contracts_retained_package() {
        let tempdir = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tempdir.path()).unwrap();
        root.join_component("package.json")
            .create_with_contents(
                json!({
                    "name": "repo",
                    "packageManager": "vlt@1.9.0",
                    "workspaces": ["packages/*"]
                })
                .to_string(),
            )
            .unwrap();
        root.join_component("vlt-lock.json")
            .create_with_contents(
                r#"{
  "lockfileVersion": 1,
  "options": {},
  "nodes": {
    "~npm~is-odd@3.0.1": [0,"is-odd"]
  },
  "edges": {
    "workspace~packages+app tools": "dev ^1.0.0 workspace~packages+tools",
    "workspace~packages+app is-odd": "prod ^3.0.1 ~npm~is-odd@3.0.1",
    "~npm~is-odd@3.0.1 tools": "prod ^1.0.0 workspace~packages+tools"
  }
}
"#,
            )
            .unwrap();
        let mut manifests = HashMap::new();
        for (name, fields) in [
            (
                "app",
                json!({
                    "dependencies": {"is-odd": "^3.0.1"},
                    "devDependencies": {"tools": "^1.0.0"}
                }),
            ),
            ("tools", json!({})),
        ] {
            let dir = root.join_components(&["packages", name]);
            dir.create_dir_all().unwrap();
            let mut manifest = json!({"name": name, "version": "1.0.0"});
            manifest
                .as_object_mut()
                .unwrap()
                .extend(fields.as_object().unwrap().clone());
            let path = dir.join_component("package.json");
            path.create_with_contents(manifest.to_string()).unwrap();
            manifests.insert(path, PackageJson::from_value(manifest).unwrap());
        }
        let graph = graph_with_manifests(
            &root,
            JsPackageManager::vlt(),
            json!({
                "name": "repo",
                "packageManager": "vlt@1.9.0",
                "workspaces": ["packages/*"]
            }),
            manifests,
        );

        let plan = graph
            .prune_plan(
                &PRUNE_DOMAIN,
                &["//".into(), "app".into()],
                &PruneOptions {
                    production: true,
                    retained_packages: vec!["//".into(), "app".into(), "tools".into()],
                },
            )
            .unwrap()
            .unwrap();
        assert!(
            plan.files
                .iter()
                .all(|file| file.path != "packages/app/package.json"),
            "retained tools must keep app's devDependency declaration"
        );
    }
}
