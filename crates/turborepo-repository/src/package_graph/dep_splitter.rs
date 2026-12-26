use std::{collections::HashMap, fmt};

use turbopath::{
    AbsoluteSystemPath, AnchoredSystemPath, AnchoredSystemPathBuf, RelativeUnixPath,
    RelativeUnixPathBuf,
};

use super::PackageName;
use crate::{
    knowledge::RepositoryKnowledge,
    package_json::{DependencyKind, PackageJson},
    package_manager::pnpm::PnpmCatalogs,
    relationships::{Relationship, RelationshipTarget},
};

/// Reverse index from package path to package name, built once and shared
/// across all `DependencySplitter` instances.
///
/// Non-package.json scopes are excluded: JS `workspace:`/`file:` path
/// specifiers can never target them, and a Cargo aggregate at the repo root
/// would otherwise collide with the Root package's path.
pub(crate) struct WorkspacePathIndex<'a>(HashMap<&'a AnchoredSystemPath, PackageName>);

impl<'a> WorkspacePathIndex<'a> {
    /// Builds the production index from authoritative package definitions
    /// rather than contributor identity.
    pub(crate) fn from_knowledge(knowledge: &'a RepositoryKnowledge) -> Self {
        Self::from_directories(
            knowledge
                .package_json_packages()
                .map(|(identity, directory)| (directory, PackageName::from(identity))),
        )
    }

    /// Builds the index from explicit package directories, for callers that
    /// resolve manifests without constructing repository knowledge.
    pub(crate) fn from_directories(
        directories: impl IntoIterator<Item = (&'a AnchoredSystemPath, PackageName)>,
    ) -> Self {
        Self(directories.into_iter().collect())
    }

    pub(crate) fn get(&self, path: &AnchoredSystemPath) -> Option<&PackageName> {
        self.0.get(path)
    }
}

/// Reverse index from a package's manifest name to its identity and manifest,
/// built once and shared across all `DependencySplitter` instances.
///
/// The root sentinel is excluded: its `//` key is an internal encoding detail,
/// not a name that a dependency specifier can target.
pub(crate) struct WorkspaceNameIndex<'a>(HashMap<&'a str, (PackageName, Option<&'a PackageJson>)>);

impl<'a> WorkspaceNameIndex<'a> {
    /// Native package names must not capture npm dependencies with the same
    /// name. Like the path index, only authored package.json scopes participate
    /// in JavaScript dependency resolution, and the scope's membership comes
    /// from repository knowledge. A scope whose manifest is not on hand has no
    /// declared version, which is not the same thing as not being a workspace.
    pub(crate) fn from_knowledge(
        knowledge: &'a RepositoryKnowledge,
        manifests: &'a HashMap<PackageName, PackageJson>,
    ) -> Self {
        Self(
            knowledge
                .package_json_packages()
                .filter(|(identity, _)| *identity != "//")
                .map(|(identity, _)| {
                    let name = PackageName::from(identity);
                    let manifest = manifests.get(&name);
                    (knowledge.manifest_name(identity), (name, manifest))
                })
                .collect(),
        )
    }

    /// For callers whose manifests are already restricted to package.json.
    pub(crate) fn from_workspaces(workspaces: &'a HashMap<PackageName, PackageJson>) -> Self {
        Self::from_entries(workspaces.iter())
    }

    fn from_entries(entries: impl Iterator<Item = (&'a PackageName, &'a PackageJson)>) -> Self {
        Self(
            entries
                .filter_map(|(name, package_json)| match name {
                    PackageName::Other(_) => {
                        Some((name.as_str(), (name.clone(), Some(package_json))))
                    }
                    PackageName::Root => None,
                })
                .collect(),
        )
    }
}

pub(crate) struct DependencySplitter<'a> {
    repo_root: &'a AbsoluteSystemPath,
    workspace_dir: &'a AbsoluteSystemPath,
    workspaces: &'a HashMap<PackageName, PackageJson>,
    path_index: &'a WorkspacePathIndex<'a>,
    name_index: &'a WorkspaceNameIndex<'a>,
    link_workspace_packages: bool,
    catalogs: Option<&'a PnpmCatalogs>,
}

impl<'a> DependencySplitter<'a> {
    pub(crate) fn new(
        repo_root: &'a AbsoluteSystemPath,
        workspace_dir: &'a AbsoluteSystemPath,
        workspaces: &'a HashMap<PackageName, PackageJson>,
        link_workspace_packages: bool,
        path_index: &'a WorkspacePathIndex<'a>,
        name_index: &'a WorkspaceNameIndex<'a>,
        catalogs: Option<&'a PnpmCatalogs>,
    ) -> Self {
        Self {
            repo_root,
            workspace_dir,
            workspaces,
            path_index,
            name_index,
            link_workspace_packages,
            catalogs,
        }
    }

    pub(crate) fn is_internal(&self, name: &str, version: &str) -> Option<&PackageName> {
        // Resolve catalog: specifiers to their actual version strings
        let resolved;
        let version = if version.starts_with("catalog:") {
            if let Some(catalogs) = self.catalogs {
                resolved = catalogs.resolve(name, version);
                resolved.unwrap_or(version)
            } else {
                version
            }
        } else {
            version
        };

        // If link_workspace_packages isn't set any version without workspace protocol
        // is considered external.
        if !self.link_workspace_packages && !version.starts_with("workspace:") {
            return None;
        }
        let workspace_specifier = WorkspacePackageSpecifier::new(version)
            .unwrap_or(WorkspacePackageSpecifier::Alias(name));
        let (workspace_name, manifest) = self.find_package(workspace_specifier)?;
        let is_internal = DependencyVersion::new(version).matches_workspace_package(
            // This is the current Go behavior, in the future we might not want to paper over a
            // missing version
            manifest
                .and_then(|manifest| manifest.version.as_deref())
                .unwrap_or_default(),
            self.workspace_dir,
            self.repo_root,
        );

        match is_internal {
            true => Some(workspace_name),
            false => None,
        }
    }

    // Find a package in workspace from a specifier
    fn find_package(
        &self,
        specifier: WorkspacePackageSpecifier,
    ) -> Option<(&PackageName, Option<&'a PackageJson>)> {
        match specifier {
            WorkspacePackageSpecifier::Alias(name) => {
                let (package_name, manifest) = self.name_index.0.get(name)?;
                Some((package_name, *manifest))
            }
            WorkspacePackageSpecifier::Path(path) => {
                let package_path = self.workspace_dir.join_unix_path(path);
                // There's a chance that the user provided path could escape the root, in which
                // case we don't support packages outside of the workspace.
                // Pnpm also doesn't support this so we defer to them to provide the error
                // message.
                let package_path = AnchoredSystemPathBuf::new(self.repo_root, package_path).ok()?;
                self.workspace(&package_path).or_else(|| {
                    // Yarn4 allows for workspace root relative paths
                    let package_path = self.repo_root.join_unix_path(path);
                    let package_path =
                        AnchoredSystemPathBuf::new(self.repo_root, package_path).ok()?;
                    self.workspace(&package_path)
                })
            }
        }
    }

    fn workspace(
        &self,
        path: &AnchoredSystemPath,
    ) -> Option<(&PackageName, Option<&'a PackageJson>)> {
        // Membership comes from repository knowledge; the manifest only
        // supplies the declared version.
        let name = self.path_index.0.get(path)?;
        Some((name, self.workspaces.get(name)))
    }
}

/// Classifies one manifest's declared dependencies against the repository's
/// JavaScript workspaces.
///
/// This is the single rule that turns a `package.json` dependency declaration
/// into an internal relationship or an unresolved external one. The JavaScript
/// contributor calls it for every manifest it discovers, and the package graph
/// builder calls it for the root manifest it owns.
pub(crate) struct ManifestRelationshipClassifier<'a> {
    repo_root: &'a AbsoluteSystemPath,
    workspaces: &'a HashMap<PackageName, PackageJson>,
    path_index: &'a WorkspacePathIndex<'a>,
    name_index: &'a WorkspaceNameIndex<'a>,
    link_workspace_packages: bool,
    catalogs: Option<&'a PnpmCatalogs>,
}

impl<'a> ManifestRelationshipClassifier<'a> {
    pub(crate) fn new(
        repo_root: &'a AbsoluteSystemPath,
        workspaces: &'a HashMap<PackageName, PackageJson>,
        path_index: &'a WorkspacePathIndex<'a>,
        name_index: &'a WorkspaceNameIndex<'a>,
        link_workspace_packages: bool,
        catalogs: Option<&'a PnpmCatalogs>,
    ) -> Self {
        Self {
            repo_root,
            workspaces,
            path_index,
            name_index,
            link_workspace_packages,
            catalogs,
        }
    }

    #[expect(
        clippy::expect_used,
        reason = "package.json paths have a parent directory"
    )]
    pub(crate) fn classify<'b, I>(
        &self,
        manifest_path: &AnchoredSystemPath,
        dependencies: I,
    ) -> Vec<Relationship>
    where
        I: IntoIterator<Item = (&'b String, &'b String, DependencyKind)>,
    {
        let resolved_manifest_path = self.repo_root.resolve(manifest_path);
        let workspace_dir = resolved_manifest_path
            .parent()
            .expect("package.json path should have parent");
        let dependencies = dependencies.into_iter();
        let mut relationships = Vec::with_capacity(dependencies.size_hint().0);
        let splitter = DependencySplitter::new(
            self.repo_root,
            workspace_dir,
            self.workspaces,
            self.link_workspace_packages,
            self.path_index,
            self.name_index,
            self.catalogs,
        );
        for (name, version, kind) in dependencies {
            let target = splitter.is_internal(name, version).map_or_else(
                || RelationshipTarget::UnresolvedExternal {
                    name: name.clone(),
                    specifier: version.clone(),
                },
                |workspace| RelationshipTarget::Internal(workspace.as_str().to_string()),
            );
            relationships.push(Relationship::new(name, kind, target));
        }
        relationships
    }
}

/// Below this many manifests, dependency classification runs on the calling
/// thread instead of the rayon pool.
const PARALLEL_CLASSIFICATION_MIN_MANIFESTS: usize = 32;

/// Classifies each manifest's declared dependencies against the repository's
/// JavaScript workspaces.
///
/// The workspace set is the root package, when present, plus every named
/// `package.json` manifest outside the repository root. A manifest at the
/// repository root is the root package, so it never enters the indexes under
/// its own name: a dependency that shares the root package's name stays
/// external. The result aligns with `manifests`.
pub(crate) fn classify_manifests(
    repo_root: &AbsoluteSystemPath,
    manifests: &[(&AnchoredSystemPath, &PackageJson)],
    root_package_json: Option<&PackageJson>,
    link_workspace_packages: bool,
    catalogs: Option<&PnpmCatalogs>,
) -> Vec<Vec<Relationship>> {
    let mut workspaces = HashMap::with_capacity(manifests.len());
    let mut directories = Vec::with_capacity(manifests.len());
    for (manifest_path, package_json) in manifests {
        let Some(directory) = manifest_path.parent() else {
            continue;
        };
        if directory.as_str().is_empty() && root_package_json.is_some() {
            continue;
        }
        let Some(name) = package_json.name.as_ref().map(|name| name.as_inner()) else {
            continue;
        };
        let package_name = PackageName::from(name.clone());
        directories.push((directory.to_owned(), package_name.clone()));
        workspaces.insert(package_name, (*package_json).clone());
    }
    if let Some(root_package_json) = root_package_json {
        directories.push((AnchoredSystemPathBuf::default(), PackageName::Root));
        workspaces.insert(PackageName::Root, root_package_json.clone());
    }
    let path_index = WorkspacePathIndex::from_directories(
        directories
            .iter()
            .map(|(directory, name)| (directory.as_ref(), name.clone())),
    );
    let name_index = WorkspaceNameIndex::from_workspaces(&workspaces);
    let classifier = ManifestRelationshipClassifier::new(
        repo_root,
        &workspaces,
        &path_index,
        &name_index,
        link_workspace_packages,
        catalogs,
    );
    let classify = |(manifest_path, package_json): &(&AnchoredSystemPath, &PackageJson)| {
        classifier.classify(manifest_path, package_json.dependencies_with_kind())
    };
    if manifests.len() < PARALLEL_CLASSIFICATION_MIN_MANIFESTS {
        manifests.iter().map(classify).collect()
    } else {
        use rayon::prelude::*;
        manifests.par_iter().map(classify).collect()
    }
}

// A parsed variant of a package dependency that uses the workspace protocol
// The specifier can either be a package name or a relative path
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WorkspacePackageSpecifier<'a> {
    Alias(&'a str),
    Path(&'a RelativeUnixPath),
}

impl<'a> WorkspacePackageSpecifier<'a> {
    fn new(version: &'a str) -> Option<Self> {
        let version = version.strip_prefix("workspace:")?;
        match version.rsplit_once('@') {
            Some((name, "*")) | Some((name, "^")) | Some((name, "~")) => Some(Self::Alias(name)),
            // No indication of different name for the package
            // We want to capture specifiers that have type "directory" by npa which boils down to
            // checking for slashes: https://github.com/pnpm/npm-package-arg/blob/main/npa.js#L79
            Some(_) | None if version.contains('/') => {
                RelativeUnixPath::new(version).ok().map(Self::Path)
            }
            Some(_) | None => None,
        }
    }
}

struct DependencyVersion<'a> {
    protocol: Option<&'a str>,
    version: &'a str,
}

impl<'a> DependencyVersion<'a> {
    fn new(qualified_version: &'a str) -> Self {
        qualified_version.split_once(':').map_or(
            Self {
                protocol: None,
                version: qualified_version,
            },
            |(protocol, version)| Self {
                protocol: Some(protocol),
                version,
            },
        )
    }

    /// Returns true if this dependency uses an npm alias (`npm:pkg@version`).
    /// This is distinct from a plain npm range (`npm:^1.0.0`). When a package
    /// name is present in the specifier, the user is explicitly requesting an
    /// npm registry package, which should never resolve to a workspace.
    fn is_npm_alias(&self) -> bool {
        if self.protocol != Some("npm") {
            return false;
        }
        // npm alias format: `npm:<package-name>@<version>`
        // A scoped package looks like `npm:@scope/pkg@version`, so we need to
        // handle the leading `@` carefully.
        let name_and_version = if let Some(rest) = self.version.strip_prefix('@') {
            // Scoped: skip past scope to find the `@version` separator
            rest.find('@').map(|i| i + 1)
        } else {
            self.version.find('@')
        };
        // If there's an `@` separating a package name from a version, and the
        // part before it isn't empty, this is an alias.
        name_and_version.is_some_and(|i| i > 0)
    }

    fn is_external(&self) -> bool {
        // The npm protocol for yarn by default still uses the workspace package if the
        // workspace version is in a compatible semver range. See https://github.com/yarnpkg/berry/discussions/4015
        // For now, we will just assume if the npm protocol is being used and the
        // version matches its an internal dependency which matches the existing
        // behavior before this additional logic was added.

        self.protocol.is_some_and(|p| p != "npm")
    }

    fn matches_workspace_package(
        &self,
        package_version: &str,
        cwd: &AbsoluteSystemPath,
        root: &AbsoluteSystemPath,
    ) -> bool {
        match self.protocol {
            Some("workspace") => {
                // TODO: Since support at the moment is non-existent for workspaces that contain
                // multiple versions of the same package name, just assume its a
                // match and don't check the range for an exact match.
                true
            }
            Some("file") | Some("link") => {
                // Default to internal if we have the package but somehow cannot get the path
                RelativeUnixPathBuf::new(self.version)
                    .map(|file_path| cwd.join_unix_path(file_path))
                    .map_or(true, |dep_path| root.contains(&dep_path))
            }
            Some(_) if self.is_external() => {
                // Other protocols are assumed to be external references ("github:", etc)
                false
            }
            // npm: alias syntax (e.g. `npm:buffer@6.0.3` or `npm:@scope/pkg@^1.0.0`)
            // means the user explicitly wants the npm registry package, not a workspace.
            Some("npm") if self.is_npm_alias() => false,
            _ if self.version == "*" => true,
            _ if package_version.is_empty() => {
                // The workspace version of this package does not contain a version, no version
                // based constraints will match it so it must be external.
                false
            }
            _ => {
                // If we got this far, then we need to check the workspace package version to
                // see it satisfies the dependencies range to determine whether
                // or not it's an internal or external dependency.
                let constraint = node_semver::Range::parse(self.version);
                let version = node_semver::Version::parse(package_version);

                // For backwards compatibility with existing behavior, if we can't parse the
                // version then we treat the dependency as an internal package
                // reference and swallow the error.

                // TODO: some package managers also support tags like "latest". Does extra
                // handling need to be added for this corner-case
                constraint
                    .ok()
                    .zip(version.ok())
                    .is_none_or(|(constraint, version)| constraint.satisfies(&version))
            }
        }
    }
}

impl fmt::Display for DependencyVersion<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.protocol {
            Some(protocol) => f.write_fmt(format_args!("{}:{}", protocol, self.version)),
            None => f.write_str(self.version),
        }
    }
}

#[cfg(test)]
mod test {
    use test_case::test_case;
    use turbopath::AbsoluteSystemPathBuf;
    use turborepo_spanned::Spanned;

    use super::*;
    use crate::{
        knowledge::{
            PackageScopeObservation, RepositoryKnowledge, ScopeKind, WorkspaceRootObservation,
        },
        package_json::PackageJson,
        toolchain::{ToolchainId, WorkspaceRoot},
    };

    fn path_index() -> WorkspacePathIndex<'static> {
        let foo = if cfg!(windows) {
            r"packages\@scope\foo"
        } else {
            "packages/@scope/foo"
        };
        let baz = if cfg!(windows) {
            r"packages\baz"
        } else {
            "packages/baz"
        };
        WorkspacePathIndex(HashMap::from([
            (
                AnchoredSystemPath::new(foo).unwrap(),
                PackageName::from("@scope/foo"),
            ),
            (
                AnchoredSystemPath::new(baz).unwrap(),
                PackageName::from("baz"),
            ),
        ]))
    }

    #[test]
    fn workspace_path_index_uses_authoritative_package_json_definitions() {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();
        let custom = ToolchainId::new("custom");
        let knowledge = RepositoryKnowledge::build(
            &root,
            None,
            &[
                PackageScopeObservation {
                    identity: Some("web".to_string()),
                    name_source: None,
                    definition_path: root.join_components(&["apps", "web", "package.json"]),
                    toolchain: custom.clone(),
                    scope_kind: ScopeKind::Package,
                    task_contract: crate::task_contracts::ScopeTaskContract::empty()
                        .with_package_json_scope(),
                },
                PackageScopeObservation {
                    identity: Some("rust".to_string()),
                    name_source: None,
                    definition_path: root.join_components(&["crates", "rust", "Cargo.toml"]),
                    toolchain: ToolchainId::JAVASCRIPT,
                    scope_kind: ScopeKind::Package,
                    task_contract: crate::task_contracts::ScopeTaskContract::empty(),
                },
            ],
            &[
                WorkspaceRootObservation::new(WorkspaceRoot::new("custom", root.clone()), custom),
                WorkspaceRootObservation::new(
                    WorkspaceRoot::new("javascript", root.clone()),
                    ToolchainId::JAVASCRIPT,
                ),
            ],
        )
        .unwrap();

        let index = WorkspacePathIndex::from_knowledge(&knowledge);
        assert_eq!(
            index.0.get(AnchoredSystemPath::new("apps/web").unwrap()),
            Some(&PackageName::from("web"))
        );
        assert!(
            !index
                .0
                .contains_key(AnchoredSystemPath::new("crates/rust").unwrap())
        );
    }

    #[test_case("1.2.3", None, "1.2.3", Some("@scope/foo"), true ; "handles exact match")]
    #[test_case("1.2.3", None, "^1.0.0", Some("@scope/foo"), true ; "handles semver range satisfied")]
    #[test_case("2.3.4", None, "^1.0.0", None, true ; "handles semver range not satisfied")]
    #[test_case("1.2.3", None, "workspace:1.2.3", Some("@scope/foo"), true ; "handles workspace protocol with version")]
    #[test_case("1.2.3", None, "workspace:*", Some("@scope/foo"), true ; "handles workspace protocol with no version")]
    #[test_case("1.2.3", None, "workspace:../@scope/foo", Some("@scope/foo"), true ; "handles workspace protocol with scoped relative path")]
    #[test_case("1.2.3", None, "workspace:packages/@scope/foo", Some("@scope/foo"), true ; "handles workspace protocol with root relative path")]
    #[test_case("1.2.3", Some("bar"), "workspace:../baz", Some("baz"), true ; "handles workspace protocol with path to differing package")]
    #[test_case("1.2.3", None, "npm:^1.2.3", Some("@scope/foo"), true ; "handles npm protocol with satisfied semver range")]
    #[test_case("2.3.4", None, "npm:^1.2.3", None, true ; "handles npm protocol with not satisfied semver range")]
    #[test_case("1.2.3", None, "npm:^1.2.3", None, false ; "transparent workspaces disabled")]
    #[test_case("1.2.3", None, "1.2.2-alpha-123abcd.0", None, true ; "handles pre-release versions")]
    // for backwards compatibility with the code before versions were verified
    #[test_case("sometag", None, "1.2.3", Some("@scope/foo"), true ; "handles non-semver package version")]
    // for backwards compatibility with the code before versions were verified
    #[test_case("1.2.3", None, "sometag", Some("@scope/foo"), true ; "handles non-semver dependency version")]
    #[test_case("1.2.3", None, "file:../libB", Some("@scope/foo"), true ; "handles file:.. inside repo")]
    #[test_case("1.2.3", None, "file:../../../otherproject", None, true ; "handles file:.. outside repo")]
    #[test_case("1.2.3", None, "link:../libB", Some("@scope/foo"), true ; "handles link:.. inside repo")]
    #[test_case("1.2.3", None, "link:../../../otherproject", None, true ; "handles link:.. outside repo")]
    #[test_case("0.0.0-development", None, "*", Some("@scope/foo"), true ; "handles development versions")]
    #[test_case("1.2.3", Some("foo"), "workspace:@scope/foo@*", Some("@scope/foo"), true ; "handles pnpm alias star")]
    #[test_case("1.2.3", Some("foo"), "workspace:@scope/foo@~", Some("@scope/foo"), true ; "handles pnpm alias tilde")]
    #[test_case("1.2.3", Some("foo"), "workspace:@scope/foo@^", Some("@scope/foo"), true ; "handles pnpm alias caret")]
    #[test_case("6.0.3", Some("buffer"), "npm:buffer@6.0.3", None, true ; "handles npm alias with matching workspace name")]
    #[test_case("1.2.3", None, "npm:other-pkg@^1.0.0", None, true ; "handles npm alias with different package name")]
    #[test_case("1.2.3", None, "npm:@scope/foo@^1.0.0", None, true ; "handles npm alias with scoped package")]
    #[test_case("1.2.3", None, "1.2.3", None, false ; "no workspace linking")]
    #[test_case("1.2.3", None, "workspace:1.2.3", Some("@scope/foo"), false ; "no workspace linking with protocol")]
    #[test_case("", None, "1.2.3", None, true ; "no workspace package version")]
    fn test_matches_workspace_package(
        package_version: &str,
        dependency_name: Option<&str>,
        range: &str,
        expected: Option<&str>,
        link_workspace_packages: bool,
    ) {
        let root = AbsoluteSystemPathBuf::new(if cfg!(windows) {
            "C:\\some\\repo"
        } else {
            "/some/repo"
        })
        .unwrap();
        let pkg_dir = root.join_components(&["packages", "libA"]);
        let workspaces = {
            let mut map = HashMap::new();
            map.insert(
                PackageName::Other("@scope/foo".to_string()),
                PackageJson {
                    version: Some(package_version.to_string()),
                    ..Default::default()
                },
            );
            map.insert(
                PackageName::Other("bar".to_string()),
                PackageJson {
                    version: Some("1.0.0".to_string()),
                    ..Default::default()
                },
            );
            map.insert(
                PackageName::Other("baz".to_string()),
                PackageJson {
                    version: Some("1.0.0".to_string()),
                    ..Default::default()
                },
            );
            map.insert(
                PackageName::Other("buffer".to_string()),
                PackageJson {
                    version: Some("6.0.3".to_string()),
                    ..Default::default()
                },
            );
            map
        };

        let path_index = path_index();
        let name_index = WorkspaceNameIndex::from_workspaces(&workspaces);
        let splitter = DependencySplitter {
            repo_root: &root,
            workspace_dir: &pkg_dir,
            workspaces: &workspaces,
            path_index: &path_index,
            name_index: &name_index,
            link_workspace_packages,
            catalogs: None,
        };

        let expected = expected.map(PackageName::from);
        assert_eq!(
            splitter.is_internal(dependency_name.unwrap_or("@scope/foo"), range),
            expected.as_ref()
        );
    }

    #[test]
    fn workspace_membership_comes_from_knowledge_not_from_an_available_manifest() {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();
        let knowledge = RepositoryKnowledge::build(
            &root,
            Some(None),
            &[
                PackageScopeObservation {
                    identity: Some("web".to_string()),
                    name_source: None,
                    definition_path: root.join_components(&["apps", "web", "package.json"]),
                    toolchain: ToolchainId::JAVASCRIPT,
                    scope_kind: ScopeKind::Package,
                    task_contract: crate::task_contracts::ScopeTaskContract::javascript(),
                },
                PackageScopeObservation {
                    identity: Some("native".to_string()),
                    name_source: None,
                    definition_path: root.join_components(&["apps", "native", "Cargo.toml"]),
                    toolchain: ToolchainId::JAVASCRIPT,
                    scope_kind: ScopeKind::Package,
                    task_contract: crate::task_contracts::ScopeTaskContract::empty(),
                },
            ],
            &[WorkspaceRootObservation::new(
                WorkspaceRoot::new("javascript", root.clone()),
                ToolchainId::JAVASCRIPT,
            )],
        )
        .unwrap();
        let pkg_dir = root.join_components(&["apps", "web"]);
        let path_index = WorkspacePathIndex::from_knowledge(&knowledge);

        // A package.json scope resolves as a workspace target even when the
        // manifest that carries its version is not on hand.
        let without_manifest = HashMap::new();
        let name_index = WorkspaceNameIndex::from_knowledge(&knowledge, &without_manifest);
        let splitter = DependencySplitter::new(
            &root,
            &pkg_dir,
            &without_manifest,
            true,
            &path_index,
            &name_index,
            None,
        );
        assert_eq!(
            splitter.is_internal("web", "workspace:*"),
            Some(&PackageName::from("web"))
        );
        assert_eq!(
            splitter.is_internal("web", "^1.0.0"),
            None,
            "a workspace with no declared version cannot satisfy a version range"
        );
        assert_eq!(
            splitter.is_internal("native", "workspace:*"),
            None,
            "a non-package.json scope is never a JavaScript workspace target"
        );

        // The manifest supplies the version the specifier is matched against.
        let with_manifest = HashMap::from([(
            PackageName::from("web"),
            PackageJson {
                version: Some("1.2.3".to_string()),
                ..Default::default()
            },
        )]);
        let name_index = WorkspaceNameIndex::from_knowledge(&knowledge, &with_manifest);
        let splitter = DependencySplitter::new(
            &root,
            &pkg_dir,
            &with_manifest,
            true,
            &path_index,
            &name_index,
            None,
        );
        assert_eq!(
            splitter.is_internal("web", "^1.0.0"),
            Some(&PackageName::from("web"))
        );
        assert_eq!(splitter.is_internal("web", "^2.0.0"), None);
    }

    #[test]
    fn root_manifest_name_never_resolves_as_a_workspace_target() {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();
        let root_json = PackageJson {
            name: Some(Spanned::new("root".to_string())),
            version: Some("1.0.0".to_string()),
            ..Default::default()
        };
        let app_json = PackageJson {
            name: Some(Spanned::new("app".to_string())),
            dependencies: Some(
                [("root".to_string(), "^1.0.0".to_string())]
                    .into_iter()
                    .collect(),
            ),
            ..Default::default()
        };
        let root_path = AnchoredSystemPath::new("package.json").unwrap();
        let app_path = AnchoredSystemPath::new("packages/app/package.json").unwrap();
        let manifests = [(root_path, &root_json), (app_path, &app_json)];

        let classified = classify_manifests(&root, &manifests, Some(&root_json), true, None);

        assert_eq!(
            classified[1],
            vec![Relationship::new(
                "root",
                DependencyKind::Production,
                RelationshipTarget::UnresolvedExternal {
                    name: "root".to_string(),
                    specifier: "^1.0.0".to_string(),
                },
            )]
        );
    }

    #[test_case("npm:buffer@6.0.3", true ; "npm alias unscoped")]
    #[test_case("npm:@scope/pkg@^1.0.0", true ; "npm alias scoped")]
    #[test_case("npm:^1.2.3", false ; "npm range")]
    #[test_case("npm:*", false ; "npm wildcard")]
    #[test_case("workspace:*", false ; "workspace protocol")]
    #[test_case("^1.0.0", false ; "bare range")]
    fn test_is_npm_alias(version: &str, expected: bool) {
        let dep = DependencyVersion::new(version);
        assert_eq!(dep.is_npm_alias(), expected, "is_npm_alias({version})");
    }

    #[test_case("1.2.3", None ; "non-workspace")]
    #[test_case("workspace:1.2.3", None ; "workspace version")]
    #[test_case("workspace:*", None ; "workspace any")]
    #[test_case("workspace:foo@*", Some(WorkspacePackageSpecifier::Alias("foo")) ; "star")]
    #[test_case("workspace:foo@~", Some(WorkspacePackageSpecifier::Alias("foo")) ; "tilde")]
    #[test_case("workspace:foo@^", Some(WorkspacePackageSpecifier::Alias("foo")) ; "caret")]
    #[test_case("workspace:@scope/foo@*", Some(WorkspacePackageSpecifier::Alias("@scope/foo")) ; "package with scope")]
    #[test_case("workspace:../bar", Some(WorkspacePackageSpecifier::Path(RelativeUnixPath::new("../bar").unwrap())) ; "package with path")]
    #[test_case("workspace:notpath", None ; "package with not a path")]
    #[test_case("workspace:../@scope/foo", Some(WorkspacePackageSpecifier::Path(RelativeUnixPath::new("../@scope/foo").unwrap())) ; "scope in path")]
    fn test_workspace_specifier(input: &str, expected: Option<WorkspacePackageSpecifier>) {
        assert_eq!(WorkspacePackageSpecifier::new(input), expected);
    }

    fn make_catalogs(default: &[(&str, &str)], named: &[(&str, &[(&str, &str)])]) -> PnpmCatalogs {
        PnpmCatalogs {
            default: default
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            named: named
                .iter()
                .map(|(name, entries)| {
                    (
                        name.to_string(),
                        entries
                            .iter()
                            .map(|(k, v)| (k.to_string(), v.to_string()))
                            .collect(),
                    )
                })
                .collect(),
            alias_default_name: true,
        }
    }

    #[test]
    fn catalog_default_resolves_to_workspace() {
        let root = AbsoluteSystemPathBuf::new(if cfg!(windows) {
            "C:\\some\\repo"
        } else {
            "/some/repo"
        })
        .unwrap();
        let pkg_dir = root.join_components(&["packages", "app-a"]);
        let workspaces = {
            let mut map = HashMap::new();
            map.insert(
                PackageName::Other("pkg-b".to_string()),
                PackageJson {
                    version: Some("1.0.0".to_string()),
                    ..Default::default()
                },
            );
            map
        };
        let catalogs = make_catalogs(&[("pkg-b", "workspace:*")], &[]);
        let path_index = path_index();
        let name_index = WorkspaceNameIndex::from_workspaces(&workspaces);
        let splitter = DependencySplitter {
            repo_root: &root,
            workspace_dir: &pkg_dir,
            workspaces: &workspaces,
            path_index: &path_index,
            name_index: &name_index,
            link_workspace_packages: false,
            catalogs: Some(&catalogs),
        };
        assert_eq!(
            splitter.is_internal("pkg-b", "catalog:"),
            Some(&PackageName::Other("pkg-b".to_string()))
        );
    }

    #[test]
    fn catalog_named_resolves_to_workspace() {
        let root = AbsoluteSystemPathBuf::new(if cfg!(windows) {
            "C:\\some\\repo"
        } else {
            "/some/repo"
        })
        .unwrap();
        let pkg_dir = root.join_components(&["packages", "app-a"]);
        let workspaces = {
            let mut map = HashMap::new();
            map.insert(
                PackageName::Other("pkg-b".to_string()),
                PackageJson {
                    version: Some("1.0.0".to_string()),
                    ..Default::default()
                },
            );
            map
        };
        let catalogs = make_catalogs(&[], &[("internal", &[("pkg-b", "workspace:*")])]);
        let path_index = path_index();
        let name_index = WorkspaceNameIndex::from_workspaces(&workspaces);
        let splitter = DependencySplitter {
            repo_root: &root,
            workspace_dir: &pkg_dir,
            workspaces: &workspaces,
            path_index: &path_index,
            name_index: &name_index,
            link_workspace_packages: false,
            catalogs: Some(&catalogs),
        };
        assert_eq!(
            splitter.is_internal("pkg-b", "catalog:internal"),
            Some(&PackageName::Other("pkg-b".to_string()))
        );
    }

    #[test]
    fn catalog_resolves_to_matching_semver() {
        let root = AbsoluteSystemPathBuf::new(if cfg!(windows) {
            "C:\\some\\repo"
        } else {
            "/some/repo"
        })
        .unwrap();
        let pkg_dir = root.join_components(&["packages", "app-a"]);
        let workspaces = {
            let mut map = HashMap::new();
            map.insert(
                PackageName::Other("pkg-b".to_string()),
                PackageJson {
                    version: Some("1.2.3".to_string()),
                    ..Default::default()
                },
            );
            map
        };
        // catalog resolves to a semver range that matches the workspace package version
        let catalogs = make_catalogs(&[("pkg-b", "^1.0.0")], &[]);
        let path_index = path_index();
        let name_index = WorkspaceNameIndex::from_workspaces(&workspaces);
        let splitter = DependencySplitter {
            repo_root: &root,
            workspace_dir: &pkg_dir,
            workspaces: &workspaces,
            path_index: &path_index,
            name_index: &name_index,
            link_workspace_packages: true,
            catalogs: Some(&catalogs),
        };
        assert_eq!(
            splitter.is_internal("pkg-b", "catalog:"),
            Some(&PackageName::Other("pkg-b".to_string()))
        );
    }

    #[test]
    fn catalog_resolves_to_external_package() {
        let root = AbsoluteSystemPathBuf::new(if cfg!(windows) {
            "C:\\some\\repo"
        } else {
            "/some/repo"
        })
        .unwrap();
        let pkg_dir = root.join_components(&["packages", "app-a"]);
        let workspaces = HashMap::new();
        // "react" is not a workspace package
        let catalogs = make_catalogs(&[("react", "^18.2.0")], &[]);
        let path_index = path_index();
        let name_index = WorkspaceNameIndex::from_workspaces(&workspaces);
        let splitter = DependencySplitter {
            repo_root: &root,
            workspace_dir: &pkg_dir,
            workspaces: &workspaces,
            path_index: &path_index,
            name_index: &name_index,
            link_workspace_packages: false,
            catalogs: Some(&catalogs),
        };
        assert_eq!(splitter.is_internal("react", "catalog:"), None);
    }

    #[test]
    fn catalog_without_catalogs_configured() {
        let root = AbsoluteSystemPathBuf::new(if cfg!(windows) {
            "C:\\some\\repo"
        } else {
            "/some/repo"
        })
        .unwrap();
        let pkg_dir = root.join_components(&["packages", "app-a"]);
        let workspaces = {
            let mut map = HashMap::new();
            map.insert(
                PackageName::Other("pkg-b".to_string()),
                PackageJson {
                    version: Some("1.0.0".to_string()),
                    ..Default::default()
                },
            );
            map
        };
        let path_index = path_index();
        let name_index = WorkspaceNameIndex::from_workspaces(&workspaces);
        // No catalogs - catalog: specifier can't be resolved, treated as external
        let splitter = DependencySplitter {
            repo_root: &root,
            workspace_dir: &pkg_dir,
            workspaces: &workspaces,
            path_index: &path_index,
            name_index: &name_index,
            link_workspace_packages: false,
            catalogs: None,
        };
        assert_eq!(splitter.is_internal("pkg-b", "catalog:internal"), None);
    }

    #[test]
    fn catalog_default_keyword() {
        let root = AbsoluteSystemPathBuf::new(if cfg!(windows) {
            "C:\\some\\repo"
        } else {
            "/some/repo"
        })
        .unwrap();
        let pkg_dir = root.join_components(&["packages", "app-a"]);
        let workspaces = {
            let mut map = HashMap::new();
            map.insert(
                PackageName::Other("pkg-b".to_string()),
                PackageJson {
                    version: Some("1.0.0".to_string()),
                    ..Default::default()
                },
            );
            map
        };
        // "catalog:default" should resolve to the default catalog
        let catalogs = make_catalogs(&[("pkg-b", "workspace:*")], &[]);
        let path_index = path_index();
        let name_index = WorkspaceNameIndex::from_workspaces(&workspaces);
        let splitter = DependencySplitter {
            repo_root: &root,
            workspace_dir: &pkg_dir,
            workspaces: &workspaces,
            path_index: &path_index,
            name_index: &name_index,
            link_workspace_packages: false,
            catalogs: Some(&catalogs),
        };
        assert_eq!(
            splitter.is_internal("pkg-b", "catalog:default"),
            Some(&PackageName::Other("pkg-b".to_string()))
        );
    }

    #[test]
    fn alias_lookup_never_resolves_the_root_sentinel() {
        let root = AbsoluteSystemPathBuf::new(if cfg!(windows) {
            "C:\\some\\repo"
        } else {
            "/some/repo"
        })
        .unwrap();
        let pkg_dir = root.join_components(&["packages", "app-a"]);
        let workspaces = {
            let mut map = HashMap::new();
            map.insert(
                PackageName::Root,
                PackageJson {
                    version: Some("1.0.0".to_string()),
                    ..Default::default()
                },
            );
            map
        };
        let path_index = path_index();
        let name_index = WorkspaceNameIndex::from_workspaces(&workspaces);
        let splitter = DependencySplitter {
            repo_root: &root,
            workspace_dir: &pkg_dir,
            workspaces: &workspaces,
            path_index: &path_index,
            name_index: &name_index,
            link_workspace_packages: true,
            catalogs: None,
        };
        // `//` is the internal root sentinel, not a name that a dependency
        // specifier can target, so it must never resolve to the root package.
        assert_eq!(splitter.is_internal("//", "workspace:*"), None);
    }
}
