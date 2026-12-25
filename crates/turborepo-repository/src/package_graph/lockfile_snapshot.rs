use std::collections::{HashMap, HashSet};

use turbopath::{AbsoluteSystemPath, AnchoredSystemPath};

use super::{
    ChangedPackagesError, ExternalDependencyChange, PackageGraph, PackageName,
    dep_splitter::{DependencySplitter, WorkspaceNameIndex, WorkspacePathIndex},
    javascript::lockfile_identity_resolution,
};
use crate::{
    external_resolution::{DeclaredDependency, PeerDeclarations, external_declarations},
    package_json::PackageJson,
    package_manager::javascript::LockfileFormat,
    repo_files::RepoFiles,
};

fn configuration_matches(path: &str, historical: Option<&[u8]>, local: Option<&[u8]>) -> bool {
    match path {
        ".npmrc" => {
            use crate::package_manager::npmrc::NpmRc;
            matches!((NpmRc::from_reader(historical.unwrap_or_default()),
                      NpmRc::from_reader(local.unwrap_or_default())), (Ok(a), Ok(b)) if a == b)
        }
        ".yarnrc.yml" => {
            use crate::package_manager::yarnrc::YarnRc;
            let parse = |contents: Option<&[u8]>| match contents {
                Some(bytes) => YarnRc::from_reader(bytes),
                None => Ok(YarnRc::default()),
            };
            matches!((parse(historical), parse(local)), (Ok(a), Ok(b)) if a == b)
        }
        "pnpm-workspace.yaml" => match (historical, local) {
            (Some(historical), Some(local)) => {
                match (std::str::from_utf8(historical), std::str::from_utf8(local)) {
                    // Git can check out CRLF while the historical blob contains LF.
                    (Ok(historical), Ok(local)) => {
                        historical.replace("\r\n", "\n") == local.replace("\r\n", "\n")
                    }
                    _ => historical == local,
                }
            }
            _ => historical == local,
        },
        _ => historical == local,
    }
}

impl PackageGraph {
    /// Whether the dependency-resolution configuration on disk matches the
    /// configuration returned by `read`. Ignored files are invisible to git
    /// status, so a clean checkout does not imply this.
    ///
    /// Only JavaScript lockfile interpretation reads this configuration from
    /// disk (workspace linking, catalogs, Yarn settings). `uv.lock` and
    /// `Cargo.lock` comparisons diff lockfile contents against the graph's
    /// existing resolution, so a repository without a JavaScript package
    /// manager has nothing here that git status could miss. A native
    /// comparison that starts reading such configuration must compare it here.
    pub fn dependency_configuration_matches(
        &self,
        read: impl Fn(&AbsoluteSystemPath) -> Option<Vec<u8>>,
    ) -> bool {
        let Some(pm) = self.javascript().package_manager() else {
            return true;
        };
        let format = LockfileFormat::from(pm);
        let pnpm = format.is_pnpm();
        let configuration: HashSet<_> = [
            pnpm.then_some(".npmrc"),
            pnpm.then_some("pnpm-workspace.yaml"),
            matches!(format, LockfileFormat::Berry).then_some(".yarnrc.yml"),
            pm.workspace_configuration_path(),
        ]
        .into_iter()
        .flatten()
        .collect();
        configuration.into_iter().all(|relative| {
            let absolute = self.repo_root().join_component(relative);
            let local = match std::fs::read(&absolute) {
                Ok(bytes) => Some(bytes),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                Err(_) => return false,
            };
            configuration_matches(relative, read(&absolute).as_deref(), local.as_deref())
        })
    }

    /// Resolve a ref-to-ref comparison independently of the checkout's lockfile
    /// and dependency declarations. The execution graph itself remains
    /// unchanged.
    pub fn changed_packages_from_lockfile_snapshots(
        &self,
        path: &AnchoredSystemPath,
        previous_contents: &[u8],
        current_contents: &[u8],
        repo_files: &RepoFiles,
        read: impl Fn(&AbsoluteSystemPath) -> Option<Vec<u8>>,
    ) -> Result<Vec<ExternalDependencyChange>, ChangedPackagesError> {
        let unavailable = || ChangedPackagesError::ResolutionUnavailable;
        // Native resolvers need their own historical metadata adapters. Never
        // silently compare a historical native lockfile with the working tree.
        if !self.resolution_files().iter().any(|file| {
            file.path() == path && file.domain() == &super::javascript::RESOLUTION_DOMAIN
        }) {
            return Err(unavailable());
        }
        let pm = self
            .javascript()
            .package_manager()
            .ok_or_else(unavailable)?;

        // The existing splitter reads package-manager configuration from disk.
        // Reuse it only if that configuration is identical at the requested ref.
        if !self.dependency_configuration_matches(&read) {
            return Err(unavailable());
        }

        let mut manifests = HashMap::new();
        for (identity, directory) in self.knowledge.package_json_packages() {
            let absolute = self
                .repo_root()
                .resolve(directory)
                .join_component("package.json");
            let contents = read(&absolute).ok_or_else(unavailable)?;
            let contents = std::str::from_utf8(&contents)
                .map_err(|_| ChangedPackagesError::NonUtf8Lockfile)?;
            let manifest = PackageJson::load_from_str(contents, absolute.as_str())
                .map_err(|error| ChangedPackagesError::Resolution(error.to_string()))?;
            let name = PackageName::from(identity);
            if name != PackageName::Root
                && manifest.name.as_ref().map(|name| name.as_str()) != Some(identity)
            {
                return Err(unavailable());
            }
            manifests.insert(name, manifest);
        }
        let root = manifests.get(&PackageName::Root).ok_or_else(unavailable)?;
        if root.package_manager.as_ref().map(|value| value.as_str())
            != self
                .javascript()
                .root_package_json()
                .and_then(|p| p.package_manager.as_ref())
                .map(|value| value.as_str())
        {
            return Err(unavailable());
        }
        let format = LockfileFormat::from(pm);
        let yarnrc = format.read_yarnrc(self.repo_root())?;
        let previous = format.parse_lockfile(root, previous_contents, yarnrc.clone())?;
        let current = format.parse_lockfile(root, current_contents, yarnrc)?;
        let link_workspaces = pm.link_workspace_packages(self.repo_root(), repo_files);
        let catalogs = pm.read_catalogs(self.repo_root(), repo_files);
        let paths = WorkspacePathIndex::from_knowledge(&self.knowledge);
        let names = WorkspaceNameIndex::from_workspaces(&manifests);
        let mut dependencies = HashMap::new();
        for (identity, directory) in self.knowledge.package_json_packages() {
            let manifest = &manifests[&PackageName::from(identity)];
            let absolute = self.repo_root().resolve(directory);
            let splitter = DependencySplitter::new(
                self.repo_root(),
                &absolute,
                &manifests,
                link_workspaces,
                &paths,
                &names,
                catalogs.as_ref(),
            );
            let external = external_declarations(
                manifest
                    .dependencies_with_kind()
                    .map(|(name, version, kind)| {
                        DeclaredDependency::from_manifest(
                            name,
                            version,
                            kind,
                            splitter.is_internal(name, version).is_none(),
                        )
                    }),
                PeerDeclarations::Drop,
            )
            .into_iter()
            .map(|declaration| {
                (
                    declaration.declaration_name.to_owned(),
                    declaration.specifier.to_owned(),
                )
            })
            .collect();
            dependencies.insert(directory.to_unix().to_string(), external);
        }
        turborepo_rayon_compat::block_in_place(|| {
            let previous_resolution = lockfile_identity_resolution(
                &self.knowledge,
                previous.as_ref(),
                dependencies.clone(),
            )
            .map_err(ChangedPackagesError::Resolution)?;
            let current_resolution =
                lockfile_identity_resolution(&self.knowledge, current.as_ref(), dependencies)
                    .map_err(ChangedPackagesError::Resolution)?;
            self.compare_lockfiles(
                current.as_ref(),
                previous.as_ref(),
                &current_resolution,
                &previous_resolution,
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::HashMap, fs};

    use turbopath::AbsoluteSystemPath;

    use super::*;

    #[test]
    fn configuration_comparison_only_checks_dependency_settings() {
        assert!(configuration_matches(
            ".npmrc",
            None,
            Some(b"script-shell=bash\n")
        ));
        assert!(!configuration_matches(
            ".npmrc",
            None,
            Some(b"link-workspace-packages=true\n")
        ));
        assert!(configuration_matches(
            ".yarnrc.yml",
            None,
            Some(b"cacheFolder: .cache\n")
        ));
        assert!(!configuration_matches(
            ".yarnrc.yml",
            None,
            Some(b"enableTransparentWorkspaces: false\n")
        ));
        assert!(!configuration_matches(
            ".yarnrc.yml",
            None,
            Some(b"invalid: [\n")
        ));
    }

    #[test]
    fn workspace_configuration_tolerates_checkout_line_endings() {
        let lf = b"packages:\n  - packages/*\n".as_slice();
        let crlf = b"packages:\r\n  - packages/*\r\n".as_slice();
        for (historical, local, expected) in [
            (lf, lf, true),
            (lf, crlf, true),
            (crlf, lf, true),
            (lf, b"packages:\r\n  - packages/*\n", true),
            (lf, b"packages:\r\n  - apps/*\r\n", false),
            (
                lf,
                b"packages:\r\n  - packages/*\r\nlinkWorkspacePackages: true\r\n",
                false,
            ),
            (
                b"catalog:\n  foo: 1.0.0\n",
                b"catalog:\r\n  foo: 2.0.0\r\n",
                false,
            ),
            (b"value: a\rb\n", b"value: ab\n", false),
            (b"\xff\n", b"\xfe\r\n", false),
        ] {
            assert_eq!(
                configuration_matches("pnpm-workspace.yaml", Some(historical), Some(local)),
                expected,
                "historical={historical:?}, local={local:?}"
            );
        }
        assert!(!configuration_matches(
            "pnpm-workspace.yaml",
            None,
            Some(lf)
        ));
        assert!(!configuration_matches(
            "pnpm-workspace.yaml",
            Some(lf),
            None
        ));
        assert!(!configuration_matches(
            "pnpm-workspace.yaml",
            None,
            Some(b"")
        ));
        assert!(configuration_matches("pnpm-workspace.yaml", None, None));
        assert!(!configuration_matches("other.yaml", Some(lf), Some(crlf)));
    }

    #[tokio::test]
    async fn configuration_matches_without_javascript_package_manager() {
        let dir = tempfile::tempdir().unwrap();
        // Cargo discovery reports plain (non-verbatim) paths on Windows.
        let canonical = dunce::canonicalize(dir.path()).unwrap();
        let root = AbsoluteSystemPath::new(canonical.to_str().unwrap()).unwrap();
        fs::create_dir_all(canonical.join("crates/app/src")).unwrap();
        for (path, contents) in [
            (
                "Cargo.toml",
                "[workspace]\nmembers = [\"crates/*\"]\nresolver = \
                 \"2\"\n\n[workspace.metadata]\nname = \"acme\"\n",
            ),
            (
                "crates/app/Cargo.toml",
                "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            ),
            ("crates/app/src/lib.rs", ""),
            (
                "Cargo.lock",
                "version = 4\n\n[[package]]\nname = \"app\"\nversion = \"0.1.0\"\n",
            ),
        ] {
            fs::write(canonical.join(path), contents).unwrap();
        }
        let graph = PackageGraph::builder_optional(root, None)
            .with_contributor(
                crate::cargo::CargoContributor::new_without_external_dependencies(root.to_owned()),
            )
            .build()
            .await
            .unwrap();
        assert!(graph.javascript().package_manager().is_none());
        // Even a head ref that lacks every file cannot differ in JavaScript
        // configuration, so an explicit head on a clean checkout keeps native
        // lockfile changes scoped.
        assert!(graph.dependency_configuration_matches(|_| None));
    }

    fn lockfile(version: &str, later_dependency: bool) -> Vec<u8> {
        let (b, package, snapshot) = if later_dependency {
            (
                "    dependencies:\n      bar:\n        specifier: 1.0.0\n        version: 1.0.0\n",
                "  bar@1.0.0:\n    resolution: {integrity: sha512-bar}\n",
                "  bar@1.0.0: {}\n",
            )
        } else {
            ("    {}\n", "", "")
        };
        let specifier = if version == "2.0.0" {
            "^2.0.0"
        } else {
            "^1.0.0"
        };
        format!("lockfileVersion: '9.0'\nimporters:\n  .: {{}}\n  packages/a:\n    dependencies:\n      foo:\n        specifier: '{specifier}'\n        version: {version}\n  packages/b:\n{b}packages:\n  foo@{version}:\n    resolution: {{integrity: sha512-foo}}\n{package}snapshots:\n  foo@{version}: {{}}\n{snapshot}").into_bytes()
    }

    #[tokio::test]
    async fn historical_lockfiles_use_head_manifests_not_later_checkout_dependencies() {
        let dir = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::new(dir.path().to_str().unwrap()).unwrap();
        fs::create_dir_all(dir.path().join("packages/a")).unwrap();
        fs::create_dir_all(dir.path().join("packages/b")).unwrap();
        let root_json = br#"{"name":"root","private":true,"packageManager":"pnpm@11.22.0"}"#;
        let workspace = b"packages:\n  - packages/*\n";
        let checkout_workspace = b"packages:\r\n  - packages/*\r\n";
        let a_head = br#"{"name":"a","dependencies":{"foo":"^1.0.0"}}"#;
        let b_head = br#"{"name":"b"}"#;
        for (path, bytes) in [
            ("package.json", root_json.as_slice()),
            ("pnpm-workspace.yaml", checkout_workspace.as_slice()),
            (
                "packages/a/package.json",
                br#"{"name":"a","dependencies":{"foo":"^2.0.0"}}"#.as_slice(),
            ),
            (
                "packages/b/package.json",
                br#"{"name":"b","dependencies":{"bar":"1.0.0"}}"#.as_slice(),
            ),
            ("pnpm-lock.yaml", lockfile("2.0.0", true).as_slice()),
        ] {
            fs::write(dir.path().join(path), bytes).unwrap();
        }
        let graph = PackageGraph::builder(
            root,
            PackageJson::load(&root.join_component("package.json")).unwrap(),
        )
        .build()
        .await
        .unwrap();
        let head_files: HashMap<_, _> = [
            ("package.json", root_json.to_vec()),
            ("pnpm-workspace.yaml", workspace.to_vec()),
            ("packages/a/package.json", a_head.to_vec()),
            ("packages/b/package.json", b_head.to_vec()),
        ]
        .into_iter()
        .map(|(path, data)| {
            (
                root.join_unix_path(turbopath::RelativeUnixPath::new(path).unwrap()),
                data,
            )
        })
        .collect();
        let read = |path: &AbsoluteSystemPath| head_files.get(path).cloned();
        let path = AnchoredSystemPath::new("pnpm-lock.yaml").unwrap();
        let previous = lockfile("1.0.0", false);
        let head = lockfile("1.1.0", false);
        let changes = graph
            .changed_packages_from_lockfile_snapshots(
                path,
                &previous,
                &head,
                &RepoFiles::new(),
                read,
            )
            .unwrap();
        let names: Vec<_> = changes
            .iter()
            .map(|change| change.package.name.as_str())
            .collect();
        assert_eq!(names, ["a"]);
        assert!(changes[0].added.iter().any(|p| p.version == "1.1.0"));
        assert!(changes[0].removed.iter().any(|p| p.version == "1.0.0"));
        assert!(
            graph
                .changed_packages_from_lockfile_snapshots(
                    path,
                    &previous,
                    &previous,
                    &RepoFiles::new(),
                    read
                )
                .unwrap()
                .is_empty()
        );
        let working = graph
            .changed_packages_from_lockfile_contents(path, &previous)
            .unwrap();
        assert!(
            working
                .iter()
                .any(|change| change.package.name.as_str() == "b")
        );
        assert!(
            graph
                .changed_packages_from_lockfile_snapshots(
                    path,
                    &previous,
                    b"invalid lockfile",
                    &RepoFiles::new(),
                    read,
                )
                .is_err()
        );
        assert!(
            graph
                .changed_packages_from_lockfile_snapshots(
                    path,
                    &previous,
                    &head,
                    &RepoFiles::new(),
                    |_| None
                )
                .is_err()
        );
        let changed_config = |path: &AbsoluteSystemPath| {
            if path.file_name() == Some("pnpm-workspace.yaml") {
                Some(b"packages: []\nlinkWorkspacePackages: true\n".to_vec())
            } else {
                read(path)
            }
        };
        assert!(
            graph
                .changed_packages_from_lockfile_snapshots(
                    path,
                    &previous,
                    &head,
                    &RepoFiles::new(),
                    changed_config
                )
                .is_err()
        );
    }

    #[tokio::test]
    async fn wrapper_over_berry_tracks_and_reads_yarnrc() {
        let berry_lockfile = |foo_version: &str| {
            format!(
                "__metadata:\n  version: 8\n  cacheKey: 10c0\n\n\"a@workspace:packages/a\":\n  \
                 version: 0.0.0-use.local\n  resolution: \"a@workspace:packages/a\"\n  \
                 dependencies:\n    foo: \"catalog:\"\n  languageName: unknown\n  linkType: \
                 soft\n\n\"foo@npm:^1.0.0\":\n  version: {foo_version}\n  resolution: \
                 \"foo@npm:{foo_version}\"\n  checksum: 10c0/{foo_version}\n  languageName: \
                 node\n  linkType: hard\n"
            )
            .into_bytes()
        };

        for wrapper in ["nub", "aube"] {
            let dir = tempfile::tempdir().unwrap();
            let root = AbsoluteSystemPath::new(dir.path().to_str().unwrap()).unwrap();
            fs::create_dir_all(dir.path().join("packages/a")).unwrap();
            let root_json = format!(
                r#"{{"name":"root","private":true,"packageManager":"{wrapper}@0.1.0","workspaces":["packages/*"]}}"#
            );
            let pkg_a = r#"{"name":"a","dependencies":{"foo":"catalog:"}}"#;
            let yarnrc = "catalog:\n  foo: ^1.0.0\n";
            let current = berry_lockfile("1.1.0");
            let previous = berry_lockfile("1.0.0");

            for (path, bytes) in [
                ("package.json", root_json.as_bytes()),
                ("packages/a/package.json", pkg_a.as_bytes()),
                (".yarnrc.yml", yarnrc.as_bytes()),
                ("yarn.lock", current.as_slice()),
            ] {
                fs::write(dir.path().join(path), bytes).unwrap();
            }

            let graph = PackageGraph::builder(
                root,
                PackageJson::load(&root.join_component("package.json")).unwrap(),
            )
            .build()
            .await
            .unwrap();

            assert!(
                !graph.dependency_configuration_matches(|path| {
                    if path.file_name() == Some(".yarnrc.yml") {
                        Some(b"catalog:\n  foo: ^2.0.0\n".to_vec())
                    } else {
                        fs::read(path.as_std_path()).ok()
                    }
                }),
                "{wrapper} over Berry must detect .yarnrc.yml drift"
            );

            let lockfile_path = AnchoredSystemPath::new("yarn.lock").unwrap();
            let changes = graph
                .changed_packages_from_lockfile_contents(lockfile_path, &previous)
                .unwrap();
            let names: Vec<_> = changes.iter().map(|c| c.package.name.as_str()).collect();
            assert_eq!(names, ["a"], "{wrapper} over Berry changed packages");

            let unchanged = graph
                .changed_packages_from_lockfile_contents(lockfile_path, &current)
                .unwrap();
            assert!(
                unchanged.is_empty(),
                "{wrapper} over Berry unchanged lockfile"
            );

            let snapshot_changes = graph
                .changed_packages_from_lockfile_snapshots(
                    lockfile_path,
                    &previous,
                    &current,
                    &RepoFiles::new(),
                    |path| fs::read(path.as_std_path()).ok(),
                )
                .unwrap();
            let snapshot_names: Vec<_> = snapshot_changes
                .iter()
                .map(|c| c.package.name.as_str())
                .collect();
            assert_eq!(
                snapshot_names,
                ["a"],
                "{wrapper} over Berry snapshot changes"
            );
        }
    }

    #[tokio::test]
    async fn snapshot_comparison_accepts_only_javascript_owned_resolution_files() {
        let dir = tempfile::tempdir().unwrap();
        let canonical = dunce::canonicalize(dir.path()).unwrap();
        let root = AbsoluteSystemPath::new(canonical.to_str().unwrap()).unwrap();
        fs::create_dir_all(canonical.join("packages/a")).unwrap();
        fs::create_dir_all(canonical.join("crates/app/src")).unwrap();
        let root_json = br#"{"name":"root","private":true,"packageManager":"pnpm@11.22.0"}"#;
        let workspace = b"packages:\n  - packages/*\n";
        let pkg_a = br#"{"name":"a","dependencies":{"foo":"^1.0.0"}}"#;
        let previous = lockfile("1.0.0", false);
        let current = lockfile("1.1.0", false);
        for (path, bytes) in [
            ("package.json", root_json.as_slice()),
            ("pnpm-workspace.yaml", workspace.as_slice()),
            ("packages/a/package.json", pkg_a.as_slice()),
            ("pnpm-lock.yaml", current.as_slice()),
            (
                "Cargo.toml",
                b"[workspace]\nmembers = [\"crates/*\"]\nresolver = \"2\"\n\n[workspace.metadata]\nname = \"acme\"\n".as_slice(),
            ),
            (
                "crates/app/Cargo.toml",
                b"[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n".as_slice(),
            ),
            ("crates/app/src/lib.rs", b"".as_slice()),
            (
                "Cargo.lock",
                b"version = 4\n\n[[package]]\nname = \"app\"\nversion = \"0.1.0\"\n".as_slice(),
            ),
        ] {
            fs::write(canonical.join(path), bytes).unwrap();
        }

        let graph = PackageGraph::builder(
            root,
            PackageJson::load(&root.join_component("package.json")).unwrap(),
        )
        .with_contributor(
            crate::cargo::CargoContributor::new_without_external_dependencies(root.to_owned()),
        )
        .build()
        .await
        .unwrap();

        assert_eq!(
            graph
                .resolution_files()
                .iter()
                .map(|file| (file.path().to_unix().to_string(), file.domain().as_str()))
                .collect::<Vec<_>>(),
            vec![
                (
                    "pnpm-lock.yaml".to_string(),
                    crate::package_graph::javascript::RESOLUTION_DOMAIN.as_str(),
                ),
                (
                    "Cargo.lock".to_string(),
                    crate::cargo::RESOLUTION_DOMAIN.as_str(),
                ),
            ]
        );

        let read = |path: &AbsoluteSystemPath| fs::read(path.as_std_path()).ok();

        let js_changes = graph
            .changed_packages_from_lockfile_snapshots(
                AnchoredSystemPath::new("pnpm-lock.yaml").unwrap(),
                &previous,
                &current,
                &RepoFiles::new(),
                read,
            )
            .unwrap();
        assert_eq!(
            js_changes
                .iter()
                .map(|change| change.package.name.as_str())
                .collect::<Vec<_>>(),
            ["a"]
        );

        // Native-owned resolution files and inactive lockfile names must fail
        // closed with ResolutionUnavailable instead of comparing against the
        // JavaScript snapshot adapter.
        for rejected in ["Cargo.lock", "yarn.lock"] {
            let err = graph
                .changed_packages_from_lockfile_snapshots(
                    AnchoredSystemPath::new(rejected).unwrap(),
                    &previous,
                    &current,
                    &RepoFiles::new(),
                    read,
                )
                .expect_err("non-JavaScript resolution file must not use JS snapshot comparison");
            assert!(
                matches!(err, ChangedPackagesError::ResolutionUnavailable),
                "expected ResolutionUnavailable for {rejected}, got {err:?}"
            );
        }
    }
}
