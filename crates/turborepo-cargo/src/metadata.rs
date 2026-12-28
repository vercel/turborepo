use std::collections::{BTreeSet, HashMap, HashSet};

use serde::Deserialize;
use turbopath::{AbsoluteSystemPath, AbsoluteSystemPathBuf};
use turborepo_repository::{
    package_json::DependencyKind, relationships::Relationship, toolchain::ProbeEnv,
};

use crate::{CARGO_TOML, Error};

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
    pub(super) test_targets: Vec<TestTarget>,
    pub manifest_alters_output_layout: bool,
}

impl CargoCrate {
    /// Whether this crate is an entrypoint: it produces deliverable
    /// artifacts.
    pub fn is_entrypoint(&self) -> bool {
        !self.deliverables.is_empty()
    }
}

/// Optional workspace test policy. Keep exclusions in the inferred command
/// so inspection, direct child runs and cache hashes all agree.
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct TestFilters {
    pub exclude: Vec<String>,
    pub skip: Vec<String>,
}

impl TestFilters {
    fn from_metadata(metadata: &Metadata) -> Result<Self, Error> {
        let Some(value) = metadata.metadata.pointer("/turborepo/test") else {
            return Ok(Self::default());
        };
        let mut filters: Self = serde_json::from_value(value.clone())
            .map_err(|error| Error::TestFilters(error.to_string()))?;
        let mut excluded = BTreeSet::new();
        for pattern in &filters.exclude {
            let glob = glob::Pattern::new(pattern)
                .map_err(|error| Error::TestFilters(error.to_string()))?;
            let mut matches = metadata
                .packages
                .iter()
                .filter(|pkg| {
                    metadata.workspace_members.contains(&pkg.id) && glob.matches(&pkg.name)
                })
                .peekable();
            if matches.peek().is_none() {
                return Err(Error::TestFilters(format!("no member matches {pattern:?}")));
            }
            excluded.extend(matches.map(|pkg| pkg.name.clone()));
        }
        if excluded.len() == metadata.workspace_members.len()
            || filters
                .skip
                .iter()
                .any(|s| s.trim().is_empty() || s.starts_with('-'))
        {
            return Err(Error::TestFilters(
                "expected at least one included member and nonempty test names".into(),
            ));
        }
        let total_filter_entries = filters.exclude.len() + filters.skip.len();
        let total_filter_bytes: usize = filters
            .exclude
            .iter()
            .chain(filters.skip.iter())
            .map(String::len)
            .sum();
        if total_filter_bytes > 4 * 1024 || total_filter_entries > 128 {
            return Err(Error::TestFilters(
                "workspace test filters are too large".into(),
            ));
        }
        filters.exclude = excluded.into_iter().collect();
        Ok(filters)
    }
}

/// The result of Cargo workspace discovery: the member crates plus the
/// user-declared workspace name.
#[derive(Debug)]
pub struct DiscoveredWorkspace {
    pub(super) member_ids: HashMap<String, String>,
    pub(super) test_filters: TestFilters,
    pub(super) test_sources: crate::test_inputs::Sources,
    pub(super) test_targets: Vec<TestTarget>,
    /// Whether internal crate relationships were read from Cargo's resolved
    /// package graph rather than from declared manifest paths.
    pub(crate) internal_relationships_resolved: bool,
    /// The workspace's name from `[workspace.metadata] name`, validated
    /// against the crate set when present. Not required at this layer —
    /// it only becomes mandatory when the workspace package is actually
    /// synthesized (see
    /// [`RepositoryContributor::discover_packages`](turborepo_repository::toolchain::RepositoryContributor::discover_packages)),
    /// so manifests without members don't demand a name for nothing.
    pub name: Option<String>,
    pub crates: Vec<CargoCrate>,
    /// Whether Cargo reported any workspace packages before Turborepo's
    /// repository-boundary filtering. A workspace with packages that all get
    /// filtered must still run full validation rather than be mistaken for a
    /// memberless virtual workspace.
    pub has_packages: bool,
    pub target_directory: Option<AbsoluteSystemPathBuf>,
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

pub(super) fn discover_crates_with_env(
    repo_root: &AbsoluteSystemPath,
    probe_env: &ProbeEnv,
) -> Result<DiscoveredWorkspace, Error> {
    let root_manifest_path = repo_root.join_component(CARGO_TOML);
    if !root_manifest_path.exists() {
        return Ok(DiscoveredWorkspace {
            member_ids: HashMap::new(),
            test_filters: TestFilters::default(),
            test_sources: Default::default(),
            test_targets: Vec::new(),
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

pub(super) fn workspace_from_metadata(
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
    let test_filters = TestFilters::from_metadata(metadata)?;
    let test_sources = crate::test_inputs::Sources::from_packages(repo_root, &packages);
    let test_targets = test_targets(
        packages
            .iter()
            .filter(|package| !test_filters.exclude.contains(&package.name))
            .flat_map(|package| &package.targets),
        true,
    )
    .unwrap_or_default();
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
        test_filters,
        test_sources,
        test_targets,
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
pub(super) struct ParsedCrate {
    pub(super) name: String,
    pub(super) manifest_path: AbsoluteSystemPathBuf,
    pub(super) dependencies: Vec<ResolvedDep>,
    pub(super) deliverables: Vec<Deliverable>,
    pub(super) test_targets: Vec<TestTarget>,
    pub(super) manifest_alters_output_layout: bool,
}

/// A dependency on another workspace member, resolved to that member's crate
/// name.
pub(super) struct ResolvedDep {
    pub(super) target: String,
    pub(super) kind: DependencyKind,
}

/// Normalize a path reported by `cargo metadata` into an
/// [`AbsoluteSystemPathBuf`]. On Windows, Cargo reports canonicalized
/// dependency paths in verbatim form (`\\?\C:\...`) while manifest paths
/// stay plain — `dunce::simplified` strips the verbatim prefix so the two
/// families compare equal.
pub(super) fn metadata_path(path: &str) -> Option<AbsoluteSystemPathBuf> {
    AbsoluteSystemPathBuf::new(
        dunce::simplified(std::path::Path::new(path))
            .to_str()?
            .to_owned(),
    )
    .ok()
}

pub(super) fn manifest_alters_output_layout(manifest_path: &AbsoluteSystemPath) -> bool {
    let Ok(contents) = manifest_path.read_to_string() else {
        return true;
    };
    let Ok(manifest) = contents.parse::<toml::Table>() else {
        return true;
    };
    let enables_per_package_target = manifest
        .get("cargo-features")
        .and_then(toml::Value::as_array)
        .is_some_and(|features| {
            features
                .iter()
                .any(|feature| feature.as_str() == Some("per-package-target"))
        });
    let package_selects_target = manifest
        .get("package")
        .and_then(toml::Value::as_table)
        .is_some_and(|package| {
            package.contains_key("default-target") || package.contains_key("forced-target")
        });
    let target_renames_output = ["bin", "example", "test", "bench"]
        .iter()
        .filter_map(|kind| manifest.get(*kind)?.as_array())
        .flatten()
        .any(|target| {
            target
                .as_table()
                .is_some_and(|target| target.contains_key("filename"))
        });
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
                test_targets: test_targets(&package.targets, false).unwrap_or_default(),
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
pub(super) fn connect_crates(parsed: Vec<ParsedCrate>) -> Vec<CargoCrate> {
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
                test_targets: parsed_crate.test_targets,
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
pub(super) struct Metadata {
    pub(super) packages: Vec<MetadataPackage>,
    pub(super) workspace_members: HashSet<String>,
    pub(super) target_directory: String,
    /// The `[workspace.metadata]` table, serialized as JSON. Carries the
    /// user-declared workspace name.
    #[serde(default)]
    pub(super) metadata: serde_json::Value,
    /// Cargo's resolved package graph. Absent for `cargo metadata --no-deps`
    /// and for the manifest-only inventory.
    #[serde(default)]
    pub(super) resolve: Option<MetadataResolve>,
}

/// Cargo's resolved package graph: one node per resolved package, whose edges
/// are the packages Cargo actually builds with, including registry
/// dependencies redirected to workspace members by a local patch.
#[derive(Debug, Deserialize)]
pub(super) struct MetadataResolve {
    #[serde(default)]
    pub(super) nodes: Vec<MetadataResolveNode>,
}

#[derive(Debug, Deserialize)]
pub(super) struct MetadataResolveNode {
    pub(super) id: String,
    /// Resolved dependencies with their dependency kinds. Cargo also emits
    /// `dependencies`, the same targets without kinds; only `deps` is read.
    #[serde(default)]
    pub(super) deps: Vec<MetadataResolveDep>,
}

#[derive(Debug, Deserialize)]
pub(super) struct MetadataResolveDep {
    /// Package ID of the resolved dependency.
    pub(super) pkg: String,
    #[serde(default)]
    pub(super) dep_kinds: Vec<MetadataResolveDependencyKind>,
}

#[derive(Debug, Deserialize)]
pub(super) struct MetadataResolveDependencyKind {
    /// `null` for normal deps, `"dev"` or `"build"` otherwise.
    pub(super) kind: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
pub(super) struct MetadataPackage {
    pub(super) id: String,
    pub(super) name: String,
    pub(super) source: Option<String>,
    pub(super) manifest_path: String,
    #[serde(default)]
    pub(super) dependencies: Vec<MetadataDependency>,
    #[serde(default)]
    pub(super) targets: Vec<MetadataTarget>,
}

#[derive(Clone, Debug, Deserialize)]
pub(super) struct MetadataDependency {
    /// Absolute path to the dependency's directory, present only for path
    /// dependencies.
    pub(super) path: Option<String>,
    /// `null` for normal deps, `"dev"` or `"build"` otherwise.
    pub(super) kind: Option<String>,
    #[serde(default)]
    pub(super) optional: bool,
}

#[derive(Clone, Debug, Deserialize)]
pub(super) struct MetadataTarget {
    pub(super) src_path: Option<String>,
    pub(super) name: String,
    pub(super) kind: Vec<String>,
    test: Option<bool>,
    doctest: Option<bool>,
    #[serde(default, rename = "required-features")]
    required_features: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum TestTarget {
    Lib,
    Doc,
    Bin(String),
    Integration(String),
    BuildExamples,
}

/// Cargo applies each selector to every selected package. One `--test smoke`
/// runs all members' `smoke` targets, including ones with `test = false`.
/// Only split if every selector has the same default across its owners.
fn test_targets<'a>(
    targets: impl IntoIterator<Item = &'a MetadataTarget>,
    workspace: bool,
) -> Option<Vec<TestTarget>> {
    let mut enabled = BTreeSet::new();
    let mut disabled = BTreeSet::new();
    let mut record = |target, active: bool| {
        if active {
            enabled.insert(target);
        } else {
            disabled.insert(target);
        }
    };
    for target in targets {
        // Required features can make an explicit selector an error. Examples
        // can be built without running; explicit test selectors skip that check.
        if !target.required_features.is_empty() {
            return None;
        }
        let [kind] = target.kind.as_slice() else {
            return None;
        };
        match kind.as_str() {
            "custom-build" => (),
            // Explicit --doc skips cdylib-only targets, but --lib still
            // runs their unit tests. They must not veto other crates' docs.
            "cdylib" | "staticlib" if workspace && !target.doctest? => {
                record(TestTarget::Lib, target.test?);
            }
            "example" if workspace && !target.test? => {
                record(TestTarget::BuildExamples, true);
            }
            "lib" => {
                record(TestTarget::Lib, target.test?);
                record(TestTarget::Doc, target.doctest?);
            }
            "bin" | "test" => {
                if !is_valid_crate_name(&target.name) || target.name.starts_with('-') {
                    return None;
                }
                let selector = if kind == "bin" {
                    TestTarget::Bin(target.name.clone())
                } else {
                    TestTarget::Integration(target.name.clone())
                };
                record(selector, target.test?);
            }
            _ => return None,
        }
    }
    enabled
        .is_disjoint(&disabled)
        .then(|| enabled.into_iter().collect())
}
