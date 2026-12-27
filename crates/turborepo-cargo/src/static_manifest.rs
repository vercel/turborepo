use std::collections::{BTreeSet, HashMap, HashSet};

use turbopath::{AbsoluteSystemPath, AbsoluteSystemPathBuf, MAX_CONFIG_FILE_BYTES};

use crate::{
    CARGO_LOCK, CARGO_TOML, Error, TARGET_DIR,
    metadata::{
        DiscoveredWorkspace, Metadata, MetadataDependency, MetadataPackage, metadata_path,
        workspace_from_metadata,
    },
};

/// The plain-data scope inventory behind lazy discovery: every workspace
/// crate's name and manifest path, plus the workspace aggregate's name, or
/// `None` when the workspace has no crates. Manifest parsing only — no
/// Cargo, rustc, or `which` subprocess — and no facts beyond scope identity,
/// which full discovery owns.
pub(super) type WorkspaceScopeInventory = (Vec<(String, AbsoluteSystemPathBuf)>, String);

pub(super) fn package_scope_inventory(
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

pub(super) fn static_cargo_configs(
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

pub(super) fn static_package_dependencies(
    repo_root: &AbsoluteSystemPath,
) -> Result<Vec<turborepo_repository::static_dependencies::StaticPackageDependencies>, Error> {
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
            Ok(
                turborepo_repository::static_dependencies::StaticPackageDependencies {
                    package: package.name,
                    dependencies: package
                        .relationships
                        .iter()
                        .filter_map(|relationship| match relationship.target() {
                            turborepo_repository::relationships::RelationshipTarget::Internal(
                                name,
                            ) => Some(name.clone()),
                            _ => None,
                        })
                        .collect(),
                    invalidation_paths: package_inputs,
                    invalidation_file_names: vec![CARGO_TOML.to_string()],
                    unresolved: unresolved || unknown_path,
                },
            )
        })
        .collect()
}

/// A path-valued dependency declaration read directly from Cargo.toml.
/// `path` retains its manifest spelling until it is resolved relative to the
/// declaration's owner (or the workspace root for `workspace = true`).
#[derive(Clone)]
pub(super) struct StaticPathDependency {
    path: String,
    optional: bool,
}

/// The `[package].name` a `Cargo.toml` manifest declares. Virtual workspace
/// manifests declare no package and return `None`.
pub fn manifest_package_name(contents: &str) -> Option<String> {
    let document: toml_edit::DocumentMut = contents.parse().ok()?;
    document
        .get("package")?
        .get("name")?
        .as_str()
        .map(str::to_owned)
}

pub(super) fn static_manifest_document(
    manifest_path: &AbsoluteSystemPath,
) -> Result<toml_edit::DocumentMut, Error> {
    let contents = manifest_path
        .read_to_string_bounded(MAX_CONFIG_FILE_BYTES)
        .map_err(Error::WorkspaceFileRead)?;
    contents
        .parse()
        .map_err(|error| Error::ManifestParse(Box::new(error)))
}

pub(super) fn static_string_array(table: &toml_edit::Table, key: &str) -> Vec<String> {
    table
        .get(key)
        .and_then(toml_edit::Item::as_array)
        .into_iter()
        .flatten()
        .filter_map(toml_edit::Value::as_str)
        .map(str::to_string)
        .collect()
}

pub(super) fn static_path_dependency(item: &toml_edit::Item) -> Option<StaticPathDependency> {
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
pub(super) fn static_workspace_dependency_paths(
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

pub(super) fn static_workspace_metadata(document: &toml_edit::DocumentMut) -> serde_json::Value {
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
pub(super) fn static_add_dependency_table(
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
pub(super) fn static_manifest_dependencies(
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

pub(super) fn static_metadata_package(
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

pub(super) fn static_path_is_automatic_member(
    repo_root: &AbsoluteSystemPath,
    directory: &AbsoluteSystemPath,
    membership: &turborepo_repository::workspaces::WorkspaceGlobs,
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
pub(super) fn discover_crates_from_manifests(
    repo_root: &AbsoluteSystemPath,
) -> Result<DiscoveredWorkspace, Error> {
    let root_manifest_path = repo_root.join_component(CARGO_TOML);
    if !root_manifest_path.exists() {
        return Ok(DiscoveredWorkspace {
            member_ids: HashMap::new(),
            test_targets: Vec::new(),
            test_filters: Default::default(),
            test_sources: Default::default(),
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
    let automatic_members = turborepo_repository::workspaces::WorkspaceGlobs::new(
        vec!["**".to_string()],
        exclusions.clone(),
    )?;
    let mut pending = Vec::new();
    if let Some(workspace) = workspace {
        let members = static_string_array(workspace, "members");
        if !members.is_empty() {
            let globs = turborepo_repository::workspaces::WorkspaceGlobs::new(members, exclusions)?;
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
