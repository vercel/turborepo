use std::{
    any::Any,
    collections::{BTreeMap, HashMap, HashSet},
};

use semver::Version;
use turbopath::RelativeUnixPathBuf;

use super::{BunLockfile, VersionSpec, resolve::LOCKFILE_KEY_SPEC_PREFIX};
use crate::Lockfile;

impl Lockfile for BunLockfile {
    #[tracing::instrument(skip(self, workspace_path))]
    fn resolve_package(
        &self,
        workspace_path: &str,
        name: &str,
        version: &str,
    ) -> Result<Option<crate::Package>, crate::Error> {
        let workspace_entry = self
            .data
            .workspaces
            .get(workspace_path)
            .ok_or_else(|| crate::Error::MissingWorkspace(workspace_path.into()))?;
        let workspace_name = &workspace_entry.name;

        // A dependency enumerated from a specific installation names the
        // lockfile key it resolved to. Return that entry instead of searching
        // by version again, which cannot tell two installations of one ident
        // apart.
        if let Some(entry_key) = name.strip_prefix(LOCKFILE_KEY_SPEC_PREFIX) {
            return self.resolve_named_entry(entry_key);
        }

        // Parse version spec using structured type
        let version_spec = VersionSpec::parse(version);

        // Handle catalog references
        let resolved_version = if version_spec.is_catalog() {
            // Try to resolve catalog reference
            if let Some(catalog_version) = self.resolve_catalog_version(name, version) {
                catalog_version
            } else {
                // Catalog reference couldn't be resolved, return None
                return Ok(None);
            }
        } else {
            version
        };

        // Apply overrides to the resolved version if any exist for this package
        let override_version = self.apply_overrides(name, resolved_version);

        // V1 optimization: Check if this is a workspace dependency that can be resolved
        // directly from the workspaces section without requiring a packages entry
        if self.data.lockfile_version >= 1 {
            let override_spec = VersionSpec::parse(override_version);
            if let Some(workspace_target_path) = override_spec.workspace_path()
                && let Some(target_workspace) = self.data.workspaces.get(workspace_target_path)
            {
                // This is a workspace dependency, create a synthetic package entry
                let workspace_version = target_workspace.version.as_deref().unwrap_or("0.0.0");
                return Ok(Some(crate::Package {
                    key: format!("{name}@{workspace_version}"),
                    version: workspace_version.to_string(),
                }));
            }
        }

        // Find a package version that satisfies the version spec
        // This searches workspace-scoped, hoisted, and nested entries
        if let Some(pkg) = self.find_matching_version(
            workspace_name,
            name,
            version,
            override_version,
            resolved_version,
        )? {
            return Ok(Some(pkg));
        }

        Ok(None)
    }

    #[tracing::instrument(skip(self))]
    fn all_dependencies(
        &self,
        key: &str,
    ) -> Result<
        Option<std::borrow::Cow<'_, std::collections::BTreeMap<String, String>>>,
        crate::Error,
    > {
        let installations = self.index.keys_for_ident(key);
        if installations.is_empty() {
            return Err(crate::Error::MissingPackage(key.into()));
        }

        let mut deps = std::collections::BTreeMap::new();

        // Every installation of an ident is walked in its own context: two
        // installs of one ident and checksum can resolve the same dependency to
        // different nested entries, and a change beneath either has to reach
        // the consumers of the ident.
        for installation in installations {
            let Some(entry) = self.data.packages.get(installation.as_ref()) else {
                continue;
            };
            let Some(info) = &entry.info else {
                continue;
            };

            for (dependency, version) in info.all_dependencies() {
                // Bun resolves nested dependencies by walking up the parent chain
                // from the installation that declares them.
                let nested_entry = self.nested_dependency_entry(installation, dependency, version);

                let is_optional = info.optional_dependencies.contains_key(dependency)
                    || info.optional_peers.contains(dependency);

                if is_optional && nested_entry.is_none() {
                    let is_optional_peer_only =
                        !info.optional_dependencies.contains_key(dependency);
                    let has_hoisted = self.data.packages.contains_key(dependency);

                    if is_optional_peer_only || !has_hoisted {
                        continue;
                    }
                }

                match nested_entry {
                    // The same dependency name can resolve to two different
                    // nested entries across installations of one ident, so the
                    // dependency name cannot carry both. Name the entry itself
                    // and let `resolve_package` return it.
                    Some((nested_key, nested)) => {
                        deps.insert(
                            format!("{LOCKFILE_KEY_SPEC_PREFIX}{nested_key}"),
                            format!("={}", nested.version()),
                        );
                    }
                    None => {
                        deps.insert(dependency.to_string(), version.to_string());
                    }
                }
            }
        }

        Ok(Some(std::borrow::Cow::Owned(deps)))
    }

    fn subgraph(
        &self,
        workspace_packages: &[String],
        packages: &[String],
    ) -> Result<Box<dyn Lockfile>, crate::Error> {
        // Workspace mappings must be included in the packages list to ensure they're
        // found during pruning
        let mut packages_with_workspaces: std::collections::HashSet<String> =
            packages.iter().cloned().collect();

        if let Some(root_workspace) = self.data.workspaces.get("") {
            let mut root_deps = BTreeMap::new();
            if let Some(deps) = &root_workspace.dependencies {
                root_deps.extend(deps.clone());
            }
            if let Some(dev_deps) = &root_workspace.dev_dependencies {
                root_deps.extend(dev_deps.clone());
            }
            if let Some(optional_deps) = &root_workspace.optional_dependencies {
                root_deps.extend(optional_deps.clone());
            }
            if let Some(peer_deps) = &root_workspace.peer_dependencies {
                root_deps.extend(peer_deps.clone());
            }

            if !root_deps.is_empty() {
                let root_closures = crate::all_transitive_closures(
                    self,
                    Some(("".to_string(), root_deps)).into_iter().collect(),
                    true,
                )?;
                if let Some(root_closure) = root_closures.get("") {
                    packages_with_workspaces
                        .extend(root_closure.iter().map(|package| package.key.clone()));
                }
            }
        }

        let workspace_deps: HashMap<String, BTreeMap<String, String>> = workspace_packages
            .iter()
            .filter(|ws_path| !ws_path.is_empty())
            .filter_map(|ws_path| {
                let workspace_entry = self.data.workspaces.get(ws_path.as_str())?;
                let mut deps = BTreeMap::new();
                if let Some(d) = &workspace_entry.dependencies {
                    deps.extend(d.clone());
                }
                if let Some(dd) = &workspace_entry.dev_dependencies {
                    deps.extend(dd.clone());
                }
                if let Some(od) = &workspace_entry.optional_dependencies {
                    deps.extend(od.clone());
                }
                if let Some(pd) = &workspace_entry.peer_dependencies {
                    deps.extend(pd.clone());
                }
                (!deps.is_empty()).then(|| (ws_path.clone(), deps))
            })
            .collect();

        if !workspace_deps.is_empty() {
            let workspace_closures = crate::all_transitive_closures(self, workspace_deps, true)?;
            packages_with_workspaces.extend(
                workspace_closures
                    .values()
                    .flat_map(|closure| closure.iter().map(|package| package.key.clone())),
            );
        }

        for ws_path in workspace_packages {
            if ws_path.is_empty() {
                continue;
            }
            if let Some(workspace_entry) = self.data.workspaces.get(ws_path.as_str()) {
                packages_with_workspaces.insert(workspace_entry.name.clone());
            }
        }

        // Add workspace peer dependencies that are actually installed
        // Peer dependencies declared at workspace level are requirements, not automatic
        // dependencies, but if they're installed (exist in packages section), they
        // should be included in the pruned lockfile
        for ws_path in workspace_packages {
            if let Some(workspace_entry) = self.data.workspaces.get(ws_path.as_str())
                && let Some(peer_deps) = &workspace_entry.peer_dependencies
            {
                for peer_name in peer_deps.keys() {
                    // Check if this peer dependency exists as an installed package
                    if self.data.packages.contains_key(peer_name) {
                        packages_with_workspaces.insert(peer_name.clone());
                    }
                }
            }
        }

        // Also check root workspace peer dependencies
        if let Some(root_workspace) = self.data.workspaces.get("")
            && let Some(peer_deps) = &root_workspace.peer_dependencies
        {
            for peer_name in peer_deps.keys() {
                if self.data.packages.contains_key(peer_name) {
                    packages_with_workspaces.insert(peer_name.clone());
                }
            }
        }

        let packages_vec: Vec<String> = packages_with_workspaces.into_iter().collect();

        let subgraph = self.subgraph(workspace_packages, &packages_vec)?;
        Ok(Box::new(subgraph))
    }

    fn encode(&self) -> Result<Vec<u8>, crate::Error> {
        let mut output = String::new();
        self.write_header(&mut output);
        self.write_workspaces(&mut output)?;
        self.write_trusted_dependencies(&mut output)?;
        self.write_overrides(&mut output)?;
        self.write_catalogs(&mut output)?;
        self.write_packages(&mut output)?;
        self.write_patched_dependencies(&mut output)?;
        output.push_str("}\n");
        Ok(output.into_bytes())
    }

    fn patches(&self) -> Result<Vec<RelativeUnixPathBuf>, crate::Error> {
        let mut patches = self
            .data
            .patched_dependencies
            .values()
            .map(RelativeUnixPathBuf::new)
            .collect::<Result<Vec<_>, turbopath::PathError>>()?;
        patches.sort();
        Ok(patches)
    }

    fn external_file_inputs(
        &self,
        package: &crate::Package,
    ) -> Result<Vec<RelativeUnixPathBuf>, crate::Error> {
        self.data
            .patched_dependencies
            .get(&package.key)
            .map(|path| RelativeUnixPathBuf::new(path.clone()))
            .transpose()
            .map(|path| path.into_iter().collect())
            .map_err(Into::into)
    }

    fn global_change(&self, other: &dyn Lockfile) -> bool {
        let any_other = other as &dyn Any;
        let Some(other_bun) = any_other.downcast_ref::<Self>() else {
            return true;
        };

        self.data.lockfile_version != other_bun.data.lockfile_version
    }

    fn turbo_version(&self) -> Option<String> {
        let (_, entry) = self.package_entry("turbo")?;
        let version = entry.version();
        Version::parse(version).ok()?;
        Some(version.to_owned())
    }

    fn human_name(&self, package: &crate::Package) -> Option<String> {
        let entry = self.data.packages.get(&package.key)?;
        Some(entry.ident.clone())
    }

    fn package_source(&self, package: &crate::Package) -> crate::PackageSource {
        self.data
            .packages
            .get(&package.key)
            .map(|entry| crate::package_source_from_identifier(&entry.ident))
            .unwrap_or(crate::PackageSource::Registry)
    }

    fn artifact_identity(&self, package: &crate::Package) -> Option<String> {
        // `Package::key` is the entry's ident, which several lockfile keys can
        // share, so resolve it through the package index. Overridden packages
        // arrive here with the override entry's own ident, so they report the
        // bytes the override installs.
        let (_, entry) = self.index.get_by_ident(&package.key)?;
        let registry = entry.registry.as_deref().unwrap_or_default();
        let checksum = entry.checksum.as_deref().unwrap_or_default();
        let integrity = entry.integrity.as_deref().unwrap_or_default();
        if registry.is_empty() && checksum.is_empty() && integrity.is_empty() {
            return None;
        }
        // Tarball URLs live in the ident and reach the identity as its version.
        // What is left is the registry an entry came from, the checksum it must
        // match, and (for git sources) the packed checkout's integrity. Lengths
        // prefix the first two, since a registry URL can contain any separator
        // and no set of these values may read back as a different set.
        Some(format!(
            "{registry_len}:{checksum_len}:{registry}{checksum}{integrity}",
            registry_len = registry.len(),
            checksum_len = checksum.len()
        ))
    }

    fn format_version(&self) -> Option<String> {
        Some(self.data.lockfile_version.to_string())
    }

    fn transitive_edge_resolver(&self) -> Option<Box<dyn crate::TransitiveEdgeResolver + '_>> {
        let workspace_path = self.data.workspaces.keys().next()?;
        let workspace_names: HashSet<&str> = self
            .data
            .workspaces
            .values()
            .map(|workspace| workspace.name.as_str())
            .collect();
        Some(Box::new(BunEdgeResolver {
            lockfile: self,
            workspace_path,
            sensitive_names: self.index.names_scoped_under(&workspace_names),
        }))
    }
}

/// Resolves transitive dependency edges for the shared closure DP.
///
/// [`Lockfile::resolve_package`] consults the workspace only through the
/// workspace-scoped index (`<workspace name>/<dependency>` entries, checked by
/// `find_matching_version` and `find_package`); catalog, override, workspace
/// protocol, hoisted, and nested lookups ignore it. A dependency name with no
/// entry nested under any workspace name therefore resolves identically for
/// every workspace. Names that do have one are reported as sensitive so the
/// DP falls back to the per-workspace walk.
struct BunEdgeResolver<'a> {
    lockfile: &'a BunLockfile,
    // Any workspace: non-sensitive edges resolve identically for all of them.
    workspace_path: &'a str,
    sensitive_names: HashSet<&'a str>,
}

impl crate::TransitiveEdgeResolver for BunEdgeResolver<'_> {
    fn resolve_edge(
        &self,
        name: &str,
        version: &str,
    ) -> Result<crate::TransitiveEdgeResolution, crate::Error> {
        if self.sensitive_names.contains(name) {
            return Ok(crate::TransitiveEdgeResolution::WorkspaceSensitive);
        }
        Ok(crate::TransitiveEdgeResolution::Global(
            self.lockfile
                .resolve_package(self.workspace_path, name, version)?,
        ))
    }
}

impl BunLockfile {
    pub(crate) fn diff_view(&self) -> Result<crate::diff::LockfileView, crate::Error> {
        use std::collections::{BTreeSet, HashMap};

        use serde_json::Value;

        use super::{
            Error, MAX_RESOLVE_STEPS,
            types::{install_ancestors, install_parent},
        };
        use crate::{
            bun::data::Negatable,
            diff::{
                LockfileView, ViewCatalogEntry, ViewDepKind, ViewEdge, ViewImporter, ViewMeta,
                ViewPackage, ViewPlatform, ViewTarget, normalize_importer_path, split_name_at,
            },
        };

        let mut children: HashMap<&str, HashMap<&str, &str>> = HashMap::new();
        for key in self.data.packages.keys() {
            let parent = install_parent(key);
            let name = key[parent.len()..].trim_start_matches('/');
            children
                .entry(parent)
                .or_default()
                .insert(name, key.as_str());
        }
        let target_of = |key: &str| -> ViewTarget {
            let Some(entry) = self.data.packages.get(key) else {
                return ViewTarget::Package(key.to_string());
            };
            let Some((_, rest)) = split_name_at(&entry.ident) else {
                return ViewTarget::Package(key.to_string());
            };
            if let Some(path) = rest.strip_prefix("workspace:") {
                ViewTarget::Importer(normalize_importer_path(path))
            } else {
                ViewTarget::Package(key.to_string())
            }
        };
        let platform_strings = |neg: &Negatable| -> Vec<String> {
            match neg {
                Negatable::None => Vec::new(),
                Negatable::Single(s) if s == "none" => Vec::new(),
                Negatable::Single(s) => vec![s.clone()],
                Negatable::Multiple(v) => v.clone(),
                Negatable::Negated(v) => v.iter().map(|s| format!("!{s}")).collect(),
            }
        };
        let value_strings = |v: Option<&Value>| -> Vec<String> {
            match v {
                Some(Value::String(s)) if !s.is_empty() && s != "none" => vec![s.clone()],
                Some(Value::Array(a)) => a
                    .iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect(),
                _ => Vec::new(),
            }
        };
        let mut steps = 0usize;
        let mut make_edges = |from: &str,
                              sections: &[(
            ViewDepKind,
            Option<&std::collections::BTreeMap<String, String>>,
        )],
                              optional_peers: &BTreeSet<String>,
                              include_dev: bool|
         -> Result<Vec<ViewEdge>, crate::Error> {
            let scopes: Vec<Option<&HashMap<&str, &str>>> = install_ancestors(from)
                .into_iter()
                .map(|parent| children.get(parent))
                .collect();
            let mut edges = Vec::new();
            for (kind, deps) in sections {
                if *kind == ViewDepKind::Dev && !include_dev {
                    continue;
                }
                let Some(deps) = deps else { continue };
                for (name, range) in deps.iter() {
                    let mut target_key = None;
                    for scope in &scopes {
                        steps = steps.saturating_add(1);
                        if steps > MAX_RESOLVE_STEPS {
                            return Err(Error::ResolveBudget.into());
                        }
                        if let Some(entries) = scope
                            && let Some(key) = entries.get(name.as_str())
                        {
                            target_key = Some(*key);
                            break;
                        }
                    }
                    let target = match target_key {
                        Some(key) => target_of(key),
                        None => ViewTarget::Unresolved(range.clone()),
                    };
                    if *kind == ViewDepKind::Peer
                        && !matches!(target, ViewTarget::Package(_))
                        && optional_peers.contains(name)
                    {
                        continue;
                    }
                    edges.push(ViewEdge {
                        name: name.clone(),
                        kind: *kind,
                        target,
                        specifier: Some(range.clone()),
                    });
                }
            }
            Ok(edges)
        };

        let mut importers = Vec::new();
        for (path, workspace) in &self.data.workspaces {
            let prefix = if path.is_empty() {
                ""
            } else {
                workspace.name.as_str()
            };
            let sections = [
                (ViewDepKind::Prod, workspace.dependencies.as_ref()),
                (
                    ViewDepKind::Optional,
                    workspace.optional_dependencies.as_ref(),
                ),
                (ViewDepKind::Peer, workspace.peer_dependencies.as_ref()),
                (ViewDepKind::Dev, workspace.dev_dependencies.as_ref()),
            ];
            let optional_peers = workspace
                .optional_peers
                .as_deref()
                .map(|v| v.iter().cloned().collect())
                .unwrap_or_default();
            let mut imp = ViewImporter::new(path);
            imp.name = (!workspace.name.is_empty()).then(|| workspace.name.clone());
            imp.dependencies = make_edges(prefix, &sections, &optional_peers, true)?;
            importers.push(imp);
        }

        let mut packages = Vec::new();
        for (key, entry) in &self.data.packages {
            let Some((name, rest)) = split_name_at(&entry.ident) else {
                continue;
            };
            if rest.starts_with("workspace:") {
                continue;
            }
            let is_registry_version = !rest.contains(':') && !rest.contains('/');
            let info = entry.info.as_ref();
            let mut pkg = ViewPackage::new(
                key.clone(),
                name,
                if is_registry_version { rest } else { "" },
            );
            if !is_registry_version {
                pkg.resolution = Some(rest.to_string());
                if let Some(version) = info
                    .and_then(|i| i.other.get("version"))
                    .and_then(Value::as_str)
                {
                    pkg.version = version.to_string();
                }
            } else if let Some(registry) = entry.registry.as_deref().filter(|s| !s.is_empty()) {
                pkg.resolution = Some(registry.to_string());
            }
            pkg.integrity = entry
                .checksum
                .as_deref()
                .filter(|s| s.starts_with("sha"))
                .or_else(|| entry.integrity.as_deref().filter(|s| s.starts_with("sha")))
                .map(str::to_string);
            if let Some(info) = info {
                let optional_peers = info.optional_peers.clone();
                let sections = [
                    (ViewDepKind::Prod, Some(&info.dependencies)),
                    (ViewDepKind::Optional, Some(&info.optional_dependencies)),
                    (ViewDepKind::Peer, Some(&info.peer_dependencies)),
                    (ViewDepKind::Dev, Some(&info.dev_dependencies)),
                ];
                pkg.dependencies = make_edges(key, &sections, &optional_peers, false)?;
                pkg.platform = ViewPlatform {
                    os: platform_strings(&info.os),
                    cpu: platform_strings(&info.cpu),
                    libc: value_strings(info.other.get("libc")),
                };
            }
            packages.push(pkg);
        }

        let mut meta = ViewMeta::default();
        for (k, v) in &self.data.overrides {
            if let Some(version) = v.version() {
                meta.overrides.insert(k.clone(), version.to_string());
            }
        }
        for (cat, entries) in &self.data.catalogs {
            let m = entries
                .iter()
                .map(|(k, v)| {
                    (
                        k.clone(),
                        ViewCatalogEntry {
                            specifier: v.clone(),
                            version: v.clone(),
                        },
                    )
                })
                .collect();
            meta.catalogs.insert(cat.clone(), m);
        }
        if !self.data.catalog.is_empty() {
            let m = self
                .data
                .catalog
                .iter()
                .map(|(k, v)| {
                    (
                        k.clone(),
                        ViewCatalogEntry {
                            specifier: v.clone(),
                            version: v.clone(),
                        },
                    )
                })
                .collect();
            meta.catalogs.insert("default".to_string(), m);
        }
        meta.patched_dependencies = self.data.patched_dependencies.clone();

        Ok(LockfileView::from_parts(
            packages,
            importers,
            Default::default(),
            meta,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn external_file_inputs_follow_resolved_keys_without_changing_identities() {
        let lockfile: BunLockfile = serde_json::json!({
            "lockfileVersion": 1,
            "workspaces": { "": { "name": "root" } },
            "packages": {
                "foo": ["foo@1.0.0", "", {}, "sha512-one"],
                "other/foo": ["foo@2.0.0", "", {}, "sha512-two"],
                "renamed": ["foo@2.0.0", "", {}, "sha512-two"]
            },
            "overrides": { "foo": "2.0.0" },
            "patchedDependencies": {
                "foo@1.0.0": "patches/one.patch",
                "foo@2.0.0": "patches/two.patch"
            }
        })
        .to_string()
        .parse()
        .unwrap();
        for (name, specifier) in [("foo", "^1.0.0"), ("renamed", "npm:foo@2.0.0")] {
            let package = lockfile
                .resolve_package("", name, specifier)
                .unwrap()
                .unwrap();
            assert_eq!(package.key, "foo@2.0.0");
            assert_eq!(package.version, "2.0.0+patches/two.patch");
            assert_eq!(
                lockfile.external_file_inputs(&package).unwrap(),
                vec![RelativeUnixPathBuf::new("patches/two.patch").unwrap()]
            );
        }
        assert_eq!(
            lockfile
                .external_file_inputs(&crate::Package::new("foo@1.0.0", "opaque+version"))
                .unwrap(),
            vec![RelativeUnixPathBuf::new("patches/one.patch").unwrap()]
        );
        assert!(
            lockfile
                .external_file_inputs(&crate::Package::new("foo@3.0.0", "3.0.0"))
                .unwrap()
                .is_empty()
        );
    }
}
