// Test code: helpers outside `#[test]` functions unwrap and expect as the tests
// do.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::disallowed_macros,
    clippy::disallowed_methods
)]

use turborepo_repository::change_mapper::*;

mod tests {
    use tempfile::tempdir;
    use turbopath::{AbsoluteSystemPath, AbsoluteSystemPathBuf, AnchoredSystemPathBuf};
    use turborepo_repository::{
        change_mapper::{
            AllPackageChangeReason, ChangeMapper, LockfileContents, PackageChanges,
            PackageInclusionReason,
        },
        external_resolution::ExternalResolutionDomainId,
        package_graph::WorkspacePackage,
        package_json::PackageJson,
        package_manager::JsPackageManager,
        test_support::StaticPackageDiscovery,
    };

    use super::{
        DefaultPackageChangeMapper, DefaultPackageChangeMapperWithLockfile,
        GlobalDepsPackageChangeMapper, PackageChangeMapper, PackageMapping,
    };

    static GO_RESOLUTION_DOMAIN: ExternalResolutionDomainId =
        ExternalResolutionDomainId::from_static("go");

    /// A Cargo contributor with a root package at the repository root and one
    /// nested library package.
    struct RootNativeContributor {
        root: AbsoluteSystemPathBuf,
    }

    impl turborepo_repository::toolchain::RepositoryContributor for RootNativeContributor {
        fn id(&self) -> turborepo_repository::toolchain::ToolchainId {
            turborepo_repository::toolchain::ToolchainId::RUST
        }

        fn discover_packages(
            &self,
        ) -> Result<
            turborepo_repository::toolchain::DiscoveredPackages,
            turborepo_repository::toolchain::Error,
        > {
            use turborepo_repository::toolchain::{
                DiscoveredPackage, DiscoveredPackages, WorkspaceRoot,
            };

            Ok(DiscoveredPackages::new(
                vec![
                    DiscoveredPackage::package(
                        Some("root-app".to_string()),
                        self.root.join_component("Cargo.toml"),
                    ),
                    DiscoveredPackage::package(
                        Some("lib-a".to_string()),
                        self.root
                            .join_components(&["crates", "lib-a", "Cargo.toml"]),
                    ),
                ],
                vec![WorkspaceRoot::new("cargo", self.root.clone())],
            ))
        }

        fn discover_package_scopes(
            &self,
        ) -> Result<
            turborepo_repository::toolchain::DiscoveredPackageScopes,
            turborepo_repository::toolchain::Error,
        > {
            let output = self.discover_packages()?;
            Ok(
                turborepo_repository::toolchain::DiscoveredPackageScopes::from_full_observation(
                    output.packages(),
                    output.workspace_roots(),
                ),
            )
        }
    }

    #[tokio::test]
    async fn nested_package_owns_its_files() -> Result<(), anyhow::Error> {
        let repo_root = tempdir()?;
        let root = AbsoluteSystemPath::from_std_path(repo_root.path())?;
        let parent_manifest = root.join_components(&["packages", "parent", "package.json"]);
        let child_manifest = root.join_components(&["packages", "parent", "child", "package.json"]);
        parent_manifest.ensure_dir()?;
        parent_manifest.create_with_contents(r#"{"name":"parent"}"#)?;
        child_manifest.ensure_dir()?;
        child_manifest.create_with_contents(r#"{"name":"child"}"#)?;

        // Parent first reproduces the observation order that used to make it
        // incorrectly claim the child's files.
        let graph = turborepo_javascript::graph_builder(root, PackageJson::default())
            .with_package_discovery(StaticPackageDiscovery::from_workspace_paths(
                JsPackageManager::npm(),
                [parent_manifest, child_manifest],
            )?)
            .build()
            .await?;
        let file = AnchoredSystemPathBuf::try_from(
            ["packages", "parent", "child", "src", "index.ts"].join(std::path::MAIN_SEPARATOR_STR),
        )?;

        let PackageMapping::Packages(packages) =
            DefaultPackageChangeMapper::new(&graph).detect_package(&file)
        else {
            panic!("expected a package mapping");
        };
        let [(package, _)] = packages.as_slice() else {
            panic!("expected only the child package");
        };
        assert_eq!(package.name.as_ref(), "child");
        assert_eq!(package.path.to_unix().as_str(), "packages/parent/child");

        Ok(())
    }

    /// A root-directory `package.json` scope must not claim files during
    /// change mapping: the root JavaScript package is the synthetic `//`
    /// namespace, and a separate package.json scope at the repository root
    /// would steal root-level files from the root fallback. Native root
    /// packages are distinct and own root-level files.
    #[tokio::test]
    async fn root_directory_package_does_not_claim_files() -> Result<(), anyhow::Error> {
        let repo_root = tempdir()?;
        let root = AbsoluteSystemPath::from_std_path(repo_root.path())?;

        let write = |rel: &[&str], contents: &str| -> Result<(), anyhow::Error> {
            let path = root.join_components(rel);
            path.ensure_dir()?;
            path.create_with_contents(contents)?;
            Ok(())
        };
        write(&["package.json"], r#"{"name": "rooted-pkg"}"#)?;
        write(
            &["packages", "lib-a", "package.json"],
            r#"{"name": "lib-a"}"#,
        )?;

        let pkg_graph = turborepo_javascript::graph_builder(root, PackageJson::default())
            .with_package_discovery(StaticPackageDiscovery::from_workspace_paths(
                JsPackageManager::npm(),
                [
                    root.join_component("package.json"),
                    root.join_components(&["packages", "lib-a", "package.json"]),
                ],
            )?)
            .build()
            .await?;

        let detector = GlobalDepsPackageChangeMapper::new(&pkg_graph, std::iter::empty::<&str>())?;
        let change_mapper = ChangeMapper::new(&pkg_graph, vec![], detector);

        // A change in a real package maps to that package alone.
        let result = change_mapper.changed_packages(
            [AnchoredSystemPathBuf::try_from(
                ["packages", "lib-a", "index.js"].join(std::path::MAIN_SEPARATOR_STR),
            )?]
            .into_iter()
            .collect(),
            LockfileContents::Unchanged,
        )?;
        let PackageChanges::Some(packages) = result else {
            panic!("expected Some, got {result:?}");
        };
        let names: Vec<&str> = packages.keys().map(|p| p.name.as_ref()).collect();
        assert_eq!(names, vec!["lib-a"]);

        // A root-level file falls through to the root fallback; it must not
        // be attributed to the root-directory package.
        let result = change_mapper.changed_packages(
            [AnchoredSystemPathBuf::try_from("README.md")?]
                .into_iter()
                .collect(),
            LockfileContents::Unchanged,
        )?;
        let PackageChanges::Some(packages) = result else {
            panic!("expected Some, got {result:?}");
        };
        assert!(
            packages.keys().all(|p| p.name.as_ref() != "rooted-pkg"),
            "root-level files must not map to a root-directory package, got {packages:?}"
        );

        Ok(())
    }

    #[tokio::test]
    async fn root_native_package_owns_root_files() -> Result<(), anyhow::Error> {
        use std::sync::Arc;

        let repo_root = tempdir()?;
        let root = AbsoluteSystemPath::from_std_path(repo_root.path())?;
        let write = |rel: &[&str], contents: &str| -> Result<(), anyhow::Error> {
            let path = root.join_components(rel);
            path.ensure_dir()?;
            path.create_with_contents(contents)?;
            Ok(())
        };
        write(&["Cargo.toml"], "[package]\nname = \"root-app\"\n")?;
        write(&["src", "lib.rs"], "")?;
        write(
            &["crates", "lib-a", "Cargo.toml"],
            "[package]\nname = \"lib-a\"\n",
        )?;
        write(&["crates", "lib-a", "src", "lib.rs"], "")?;

        let graph = turborepo_javascript::graph_builder_optional(root, None)
            .with_package_jsons(Some(std::collections::HashMap::new()))
            .with_contributor(Arc::new(RootNativeContributor {
                root: root.to_owned(),
            }))
            .build()
            .await?;

        let root_source =
            AnchoredSystemPathBuf::try_from(["src", "lib.rs"].join(std::path::MAIN_SEPARATOR_STR))?;
        let PackageMapping::Packages(mapped) =
            DefaultPackageChangeMapper::new(&graph).detect_package(&root_source)
        else {
            panic!("expected the root native package to own its source");
        };
        assert_eq!(
            mapped
                .iter()
                .map(|(package, _)| package.name.as_str())
                .collect::<std::collections::BTreeSet<_>>(),
            std::collections::BTreeSet::from(["root-app"])
        );
        assert_eq!(mapped[0].0.path, AnchoredSystemPathBuf::default());

        let detector = GlobalDepsPackageChangeMapper::new(&graph, std::iter::empty::<&str>())?;
        let mapper = ChangeMapper::new(&graph, vec![], detector);
        let PackageChanges::Some(packages) =
            mapper.changed_packages([root_source.clone()].into(), LockfileContents::Unchanged)?
        else {
            panic!("expected scoped package changes");
        };
        assert_eq!(
            packages
                .keys()
                .map(|package| package.name.as_str())
                .collect::<std::collections::BTreeSet<_>>(),
            std::collections::BTreeSet::from(["//", "root-app"])
        );
        assert_eq!(
            packages
                .iter()
                .find(|(package, _)| package.name.as_str() == "root-app")
                .map(|(package, reason)| (package.path.clone(), reason.clone())),
            Some((
                AnchoredSystemPathBuf::default(),
                PackageInclusionReason::FileChanged { file: root_source }
            ))
        );

        let nested_source = AnchoredSystemPathBuf::try_from(
            ["crates", "lib-a", "src", "lib.rs"].join(std::path::MAIN_SEPARATOR_STR),
        )?;
        let PackageChanges::Some(nested) =
            mapper.changed_packages([nested_source].into(), LockfileContents::Unchanged)?
        else {
            panic!("expected scoped package changes");
        };
        assert_eq!(
            nested
                .keys()
                .map(|package| package.name.as_str())
                .collect::<std::collections::BTreeSet<_>>(),
            std::collections::BTreeSet::from(["lib-a"]),
            "a deeper package must still own its files"
        );

        Ok(())
    }

    #[tokio::test]
    async fn root_files_stay_conservative_with_root_native_package() -> Result<(), anyhow::Error> {
        use std::sync::Arc;

        let repo_root = tempdir()?;
        let root = AbsoluteSystemPath::from_std_path(repo_root.path())?;
        let write = |rel: &[&str], contents: &str| -> Result<(), anyhow::Error> {
            let path = root.join_components(rel);
            path.ensure_dir()?;
            path.create_with_contents(contents)?;
            Ok(())
        };
        write(
            &["package.json"],
            r#"{"name": "rooted-pkg", "workspaces": ["packages/*"]}"#,
        )?;
        write(&["tsconfig.json"], "{}")?;
        write(&["packages", "web", "package.json"], r#"{"name": "web"}"#)?;
        write(&["Cargo.toml"], "[package]\nname = \"root-app\"\n")?;
        write(&["src", "lib.rs"], "")?;
        write(
            &["crates", "lib-a", "Cargo.toml"],
            "[package]\nname = \"lib-a\"\n",
        )?;
        write(&["crates", "lib-a", "src", "lib.rs"], "")?;

        let root_manifest_path = root.join_component("package.json");
        let web_manifest = root.join_components(&["packages", "web", "package.json"]);
        let graph = turborepo_javascript::graph_builder(root, PackageJson::default())
            .with_package_discovery(StaticPackageDiscovery::from_workspace_paths(
                JsPackageManager::npm(),
                [root_manifest_path, web_manifest],
            )?)
            .with_contributor(Arc::new(RootNativeContributor {
                root: root.to_owned(),
            }))
            .build()
            .await?;

        let root_source =
            AnchoredSystemPathBuf::try_from(["src", "lib.rs"].join(std::path::MAIN_SEPARATOR_STR))?;
        // The default mapper (both repository API modes) must keep the
        // conservative fallback for every root-level file while the root is
        // shared with the root JavaScript namespace.
        let default_mapper = DefaultPackageChangeMapper::new(&graph);
        let lockfile_mapper = DefaultPackageChangeMapperWithLockfile::new(&graph);
        let conservative_files = [
            AnchoredSystemPathBuf::try_from("package.json")?,
            AnchoredSystemPathBuf::try_from("tsconfig.json")?,
            root_source.clone(),
        ];
        for file in &conservative_files {
            for (name, mapping) in [
                ("default", default_mapper.detect_package(file)),
                ("lockfile", lockfile_mapper.detect_package(file)),
            ] {
                assert!(
                    matches!(
                        mapping,
                        PackageMapping::All(AllPackageChangeReason::GlobalDepsChanged {
                            file: ref changed
                        }) if changed == file
                    ),
                    "{name} mapper must keep root file {file:?} conservative"
                );
            }
        }

        // Global deps handling attributes root files to the root namespace and
        // the co-located native root package.
        let detector = GlobalDepsPackageChangeMapper::new(&graph, std::iter::empty::<&str>())?;
        let mapper = ChangeMapper::new(&graph, vec![], detector);
        for file in &conservative_files {
            let PackageChanges::Some(packages) =
                mapper.changed_packages([file.clone()].into(), LockfileContents::Unchanged)?
            else {
                panic!("expected scoped package changes");
            };
            assert_eq!(
                packages
                    .keys()
                    .map(|package| package.name.as_str())
                    .collect::<std::collections::BTreeSet<_>>(),
                std::collections::BTreeSet::from(["//", "root-app"])
            );
        }
        let PackageChanges::Some(packages) =
            mapper.changed_packages([root_source.clone()].into(), LockfileContents::Unchanged)?
        else {
            panic!("expected scoped package changes");
        };
        assert_eq!(
            packages
                .iter()
                .find(|(package, _)| package.name.as_str() == "root-app")
                .map(|(package, reason)| (package.path.clone(), reason.clone())),
            Some((
                AnchoredSystemPathBuf::default(),
                PackageInclusionReason::FileChanged { file: root_source }
            ))
        );

        Ok(())
    }

    async fn colocated_graph(
        root: &AbsoluteSystemPath,
        javascript_name: &str,
        native_packages: &[(turborepo_repository::toolchain::ToolchainId, &str)],
        root_package_json: PackageJson,
    ) -> Result<turborepo_repository::package_graph::PackageGraph, anyhow::Error> {
        use std::sync::Arc;

        use turborepo_repository::toolchain::{
            DiscoveredPackage, DiscoveredPackages, RepositoryContributor, ToolchainId,
            WorkspaceRoot,
        };

        struct SharedDirContributor {
            root: AbsoluteSystemPathBuf,
            id: ToolchainId,
            manifest: String,
        }
        impl RepositoryContributor for SharedDirContributor {
            fn id(&self) -> ToolchainId {
                self.id.clone()
            }
            fn discover_packages(
                &self,
            ) -> Result<
                turborepo_repository::toolchain::DiscoveredPackages,
                turborepo_repository::toolchain::Error,
            > {
                {
                    Ok(DiscoveredPackages::new(
                        vec![
                            DiscoveredPackage::package(
                                Some(self.id.to_string()),
                                self.root
                                    .join_components(&["packages", "shared", &self.manifest]),
                            ),
                            DiscoveredPackage::package(
                                Some(format!("child-{}", self.id)),
                                self.root.join_components(&[
                                    "packages",
                                    "shared",
                                    "child",
                                    &self.manifest,
                                ]),
                            ),
                        ],
                        vec![WorkspaceRoot::new(self.id.as_str(), self.root.clone())],
                    ))
                }
            }
            fn discover_package_scopes(
                &self,
            ) -> Result<
                turborepo_repository::toolchain::DiscoveredPackageScopes,
                turborepo_repository::toolchain::Error,
            > {
                {
                    let output = self.discover_packages()?;
                    Ok(
                        turborepo_repository::toolchain::DiscoveredPackageScopes::from_full_observation(
                            output.packages(),
                            output.workspace_roots(),
                        ),
                    )
                }
            }
        }

        let mut manifests = std::collections::HashMap::new();
        for (directory, name) in [
            (vec!["packages"], "parent"),
            (vec!["packages", "shared"], javascript_name),
            (vec!["packages", "shared", "child"], "child-js"),
            (vec!["packages", "unrelated"], "unrelated"),
        ] {
            let path = root
                .join_components(&directory)
                .join_component("package.json");
            path.ensure_dir()?;
            path.create_with_contents(format!(r#"{{"name":"{name}"}}"#))?;
            manifests.insert(path.clone(), PackageJson::load(&path)?);
        }
        let mut builder = turborepo_javascript::graph_builder(root, root_package_json)
            .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
            .with_package_jsons(Some(manifests));
        for (id, manifest) in native_packages {
            builder = builder.with_contributor(Arc::new(SharedDirContributor {
                root: root.to_owned(),
                id: id.clone(),
                manifest: manifest.to_string(),
            }));
        }
        Ok(builder.build().await?)
    }

    #[tokio::test]
    async fn colocated_packages_all_own_changed_files() -> Result<(), anyhow::Error> {
        use turborepo_repository::toolchain::ToolchainId;

        let go = (ToolchainId::GO, "go.mod");
        let rust = (ToolchainId::RUST, "Cargo.toml");
        for native in [
            vec![go.clone()],
            vec![go.clone(), rust.clone()],
            vec![rust, go],
        ] {
            for javascript_name in ["aaa-js", "zzz-js"] {
                let repo_root = tempdir()?;
                let root = AbsoluteSystemPath::from_std_path(repo_root.path())?;
                let graph =
                    colocated_graph(root, javascript_name, &native, PackageJson::default()).await?;
                let detector =
                    GlobalDepsPackageChangeMapper::new(&graph, std::iter::empty::<&str>())?;
                let mapper = ChangeMapper::new(&graph, vec![], detector);
                for relative in [
                    "src/index.ts",
                    "src/lib.go",
                    "src/lib.rs",
                    "deleted.txt",
                    "",
                ] {
                    let directory = AnchoredSystemPathBuf::try_from(
                        ["packages", "shared"].join(std::path::MAIN_SEPARATOR_STR),
                    )?;
                    let file = directory.join(&AnchoredSystemPathBuf::try_from(
                        relative.replace('/', std::path::MAIN_SEPARATOR_STR),
                    )?);
                    let result = mapper
                        .changed_packages([file.clone()].into(), LockfileContents::Unchanged)?;
                    let PackageChanges::Some(packages) = result else {
                        panic!("expected directly changed packages, got {result:?}");
                    };
                    let expected = std::iter::once(javascript_name.to_string())
                        .chain(native.iter().map(|(id, _)| id.to_string()))
                        .collect::<std::collections::BTreeSet<_>>();
                    assert_eq!(
                        packages
                            .keys()
                            .map(|pkg| pkg.name.to_string())
                            .collect::<std::collections::BTreeSet<_>>(),
                        expected
                    );
                    for (package, reason) in packages {
                        assert_eq!(package.path, directory);
                        assert_eq!(
                            reason,
                            PackageInclusionReason::FileChanged { file: file.clone() }
                        );
                    }
                }
                // Co-location does not let parents claim a deeper package's files.
                let file = AnchoredSystemPathBuf::try_from("packages/shared/child/src/file.txt")?;
                let PackageChanges::Some(packages) =
                    mapper.changed_packages([file].into(), LockfileContents::Unchanged)?
                else {
                    panic!("expected nested packages");
                };
                let expected = std::iter::once("child-js".to_string())
                    .chain(native.iter().map(|(id, _)| format!("child-{id}")))
                    .collect::<std::collections::BTreeSet<_>>();
                assert_eq!(
                    packages
                        .keys()
                        .map(|pkg| pkg.name.to_string())
                        .collect::<std::collections::BTreeSet<_>>(),
                    expected
                );
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn colocated_root_dependency_invalidates_only_javascript_packages()
    -> Result<(), anyhow::Error> {
        use turborepo_repository::{package_graph::PackageName, toolchain::ToolchainId};

        let repo_root = tempdir()?;
        let root = AbsoluteSystemPath::from_std_path(repo_root.path())?;
        let root_package_json = || PackageJson {
            dependencies: Some([("aaa-js".to_string(), "*".to_string())].into()),
            ..Default::default()
        };
        let file = AnchoredSystemPathBuf::try_from("packages/shared/src/file.txt")?;
        let root_dependency_changed = PackageInclusionReason::RootInternalDepChanged {
            root_internal_dep: PackageName::from("aaa-js"),
        };

        let graph = colocated_graph(
            root,
            "aaa-js",
            &[
                (ToolchainId::GO, "go.mod"),
                (ToolchainId::RUST, "Cargo.toml"),
            ],
            root_package_json(),
        )
        .await?;
        let mapper = ChangeMapper::new(&graph, vec![], DefaultPackageChangeMapper::new(&graph));
        let PackageChanges::Some(packages) =
            mapper.changed_packages([file.clone()].into(), LockfileContents::Unchanged)?
        else {
            panic!("a mixed repository must not invalidate every package");
        };
        let reasons = packages
            .into_iter()
            .map(|(package, reason)| (package.name.to_string(), reason))
            .collect::<std::collections::BTreeMap<_, _>>();
        let file_changed = PackageInclusionReason::FileChanged { file: file.clone() };
        assert_eq!(
            reasons,
            std::collections::BTreeMap::from([
                ("//".to_string(), root_dependency_changed.clone()),
                ("aaa-js".to_string(), root_dependency_changed.clone()),
                ("child-js".to_string(), root_dependency_changed.clone()),
                ("parent".to_string(), root_dependency_changed.clone()),
                ("unrelated".to_string(), root_dependency_changed.clone()),
                ("go".to_string(), file_changed.clone()),
                ("rust".to_string(), file_changed),
            ])
        );

        let repo_root = tempdir()?;
        let root = AbsoluteSystemPath::from_std_path(repo_root.path())?;
        let graph = colocated_graph(root, "aaa-js", &[], root_package_json()).await?;
        let mapper = ChangeMapper::new(&graph, vec![], DefaultPackageChangeMapper::new(&graph));
        assert_eq!(
            mapper.changed_packages([file].into(), LockfileContents::Unchanged)?,
            PackageChanges::All(AllPackageChangeReason::RootInternalDepChanged {
                root_internal_dep: PackageName::from("aaa-js")
            }),
            "a JavaScript-only repository keeps the all-packages reason"
        );
        Ok(())
    }

    /// A changed path that *is* a package directory must still map to that
    /// package (directory-level change events rely on this).
    #[tokio::test]
    async fn package_directory_path_maps_to_package() -> Result<(), anyhow::Error> {
        let repo_root = tempdir()?;
        let root = AbsoluteSystemPath::from_std_path(repo_root.path())?;
        let manifest = root.join_components(&["packages", "lib-a", "package.json"]);
        manifest.ensure_dir()?;
        manifest.create_with_contents(r#"{"name":"lib-a"}"#)?;

        let graph = turborepo_javascript::graph_builder(root, PackageJson::default())
            .with_package_discovery(StaticPackageDiscovery::from_workspace_paths(
                JsPackageManager::npm(),
                [manifest],
            )?)
            .build()
            .await?;

        let dir_path = AnchoredSystemPathBuf::try_from(
            ["packages", "lib-a"].join(std::path::MAIN_SEPARATOR_STR),
        )?;
        let PackageMapping::Packages(packages) =
            DefaultPackageChangeMapper::new(&graph).detect_package(&dir_path)
        else {
            panic!("expected a package mapping for the package directory itself");
        };
        let [(package, _)] = packages.as_slice() else {
            panic!("expected only lib-a");
        };
        assert_eq!(package.name.as_ref(), "lib-a");

        Ok(())
    }

    #[tokio::test]
    async fn test_different_package_detectors() -> Result<(), anyhow::Error> {
        let repo_root = tempdir()?;
        let root_package_json = PackageJson::default();

        let pkg_graph = turborepo_javascript::graph_builder(
            AbsoluteSystemPath::from_std_path(repo_root.path())?,
            root_package_json,
        )
        .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
        .build()
        .await?;

        let default_package_detector = DefaultPackageChangeMapper::new(&pkg_graph);
        let change_mapper = ChangeMapper::new(&pkg_graph, vec![], default_package_detector);

        let package_changes = change_mapper.changed_packages(
            [AnchoredSystemPathBuf::try_from("README.md")?]
                .into_iter()
                .collect(),
            LockfileContents::Unchanged,
        )?;

        // We should return All because we don't have global deps and
        // therefore must be conservative about changes
        assert_eq!(
            package_changes,
            PackageChanges::All(AllPackageChangeReason::GlobalDepsChanged {
                file: AnchoredSystemPathBuf::try_from("README.md")?,
            })
        );

        let turbo_package_detector =
            GlobalDepsPackageChangeMapper::new(&pkg_graph, std::iter::empty::<&str>())?;
        let change_mapper = ChangeMapper::new(&pkg_graph, vec![], turbo_package_detector);

        let package_changes = change_mapper.changed_packages(
            [AnchoredSystemPathBuf::try_from("README.md")?]
                .into_iter()
                .collect(),
            LockfileContents::Unchanged,
        )?;

        // We only get a root workspace change since we have global deps specified and
        // README.md is not one of them
        assert_eq!(
            package_changes,
            PackageChanges::Some(
                [(
                    WorkspacePackage::root(),
                    PackageInclusionReason::FileChanged {
                        file: AnchoredSystemPathBuf::try_from("README.md")?,
                    }
                )]
                .into_iter()
                .collect()
            )
        );

        Ok(())
    }

    #[tokio::test]
    async fn root_package_json_not_global_with_global_deps_mapper() -> Result<(), anyhow::Error> {
        let repo_root = tempdir()?;
        let pkg_graph = turborepo_javascript::graph_builder(
            AbsoluteSystemPath::from_std_path(repo_root.path())?,
            PackageJson::default(),
        )
        .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
        .build()
        .await?;

        let detector = GlobalDepsPackageChangeMapper::new(&pkg_graph, std::iter::empty::<&str>())?;
        let change_mapper = ChangeMapper::new(&pkg_graph, vec![], detector);

        // root package.json is not in the global hash when a lockfile exists,
        // so it should only affect the root workspace — not all packages.
        let result = change_mapper.changed_packages(
            [AnchoredSystemPathBuf::try_from("package.json")?]
                .into_iter()
                .collect(),
            LockfileContents::Unchanged,
        )?;

        assert_eq!(
            result,
            PackageChanges::Some(
                [(
                    WorkspacePackage::root(),
                    PackageInclusionReason::FileChanged {
                        file: AnchoredSystemPathBuf::try_from("package.json")?,
                    }
                )]
                .into_iter()
                .collect()
            )
        );

        Ok(())
    }

    #[tokio::test]
    async fn turbo_json_still_global() -> Result<(), anyhow::Error> {
        let repo_root = tempdir()?;
        let pkg_graph = turborepo_javascript::graph_builder(
            AbsoluteSystemPath::from_std_path(repo_root.path())?,
            PackageJson::default(),
        )
        .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
        .build()
        .await?;

        let detector = GlobalDepsPackageChangeMapper::new(&pkg_graph, std::iter::empty::<&str>())?;
        let change_mapper = ChangeMapper::new(&pkg_graph, vec![], detector);

        // turbo.json task definitions are part of every task hash,
        // so it must remain a global trigger.
        let result = change_mapper.changed_packages(
            [AnchoredSystemPathBuf::try_from("turbo.json")?]
                .into_iter()
                .collect(),
            LockfileContents::Unchanged,
        )?;

        assert_eq!(
            result,
            PackageChanges::All(AllPackageChangeReason::DefaultGlobalFileChanged {
                file: AnchoredSystemPathBuf::try_from("turbo.json")?,
            })
        );

        Ok(())
    }

    #[tokio::test]
    async fn root_gitattributes_is_global() -> Result<(), anyhow::Error> {
        let repo_root = tempdir()?;
        let pkg_graph = turborepo_javascript::graph_builder(
            AbsoluteSystemPath::from_std_path(repo_root.path())?,
            PackageJson::default(),
        )
        .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
        .build()
        .await?;

        let detector = GlobalDepsPackageChangeMapper::new(&pkg_graph, std::iter::empty::<&str>())?;
        let change_mapper = ChangeMapper::new(&pkg_graph, vec![], detector);

        let result = change_mapper.changed_packages(
            [AnchoredSystemPathBuf::try_from(".gitattributes")?]
                .into_iter()
                .collect(),
            LockfileContents::Unchanged,
        )?;

        assert_eq!(
            result,
            PackageChanges::All(AllPackageChangeReason::DefaultGlobalFileChanged {
                file: AnchoredSystemPathBuf::try_from(".gitattributes")?,
            })
        );

        Ok(())
    }

    #[tokio::test]
    async fn negated_global_deps_do_not_affect_all_packages() -> Result<(), anyhow::Error> {
        let repo_root = tempdir()?;
        let pkg_graph = turborepo_javascript::graph_builder(
            AbsoluteSystemPath::from_std_path(repo_root.path())?,
            PackageJson::default(),
        )
        .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
        .build()
        .await?;

        let detector =
            GlobalDepsPackageChangeMapper::new(&pkg_graph, ["ci/**", "!ci/test/**"].into_iter())?;
        let change_mapper = ChangeMapper::new(&pkg_graph, vec![], detector);

        for (file, expected) in [
            ("ci/test/plan.test.ts", false),
            ("ci/plan.ts", true),
            ("docs/notes.md", false),
        ] {
            let result = change_mapper.changed_packages(
                [AnchoredSystemPathBuf::try_from(file)?]
                    .into_iter()
                    .collect(),
                LockfileContents::Unchanged,
            )?;
            assert_eq!(matches!(result, PackageChanges::All(_)), expected, "{file}");
        }

        Ok(())
    }

    #[tokio::test]
    async fn package_json_in_global_deps_triggers_all() -> Result<(), anyhow::Error> {
        let repo_root = tempdir()?;
        let pkg_graph = turborepo_javascript::graph_builder(
            AbsoluteSystemPath::from_std_path(repo_root.path())?,
            PackageJson::default(),
        )
        .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
        .build()
        .await?;

        // Users can opt-in to the old behavior via globalDependencies.
        let detector =
            GlobalDepsPackageChangeMapper::new(&pkg_graph, ["package.json"].into_iter())?;
        let change_mapper = ChangeMapper::new(&pkg_graph, vec![], detector);

        let result = change_mapper.changed_packages(
            [AnchoredSystemPathBuf::try_from("package.json")?]
                .into_iter()
                .collect(),
            LockfileContents::Unchanged,
        )?;

        assert_eq!(
            result,
            PackageChanges::All(AllPackageChangeReason::GlobalDepsChanged {
                file: AnchoredSystemPathBuf::try_from("package.json")?,
            })
        );

        Ok(())
    }

    /// Configured global dependencies are part of every task hash, so they must
    /// invalidate every package even when the file is a lockfile or lives
    /// inside a package.
    #[tokio::test]
    async fn global_deps_take_precedence_over_lockfile_and_package_owner()
    -> Result<(), anyhow::Error> {
        let repo_root = tempdir()?;
        let root = AbsoluteSystemPath::from_std_path(repo_root.path())?;
        let manifest = root.join_components(&["packages", "a", "package.json"]);
        manifest.ensure_dir()?;
        manifest.create_with_contents(r#"{"name":"a"}"#)?;

        let pkg_graph = turborepo_javascript::graph_builder(root, PackageJson::default())
            .with_package_discovery(StaticPackageDiscovery::from_workspace_paths(
                JsPackageManager::npm(),
                [manifest],
            )?)
            .build()
            .await?;

        let shared = ["packages", "a", "shared.json"].join(std::path::MAIN_SEPARATOR_STR);
        let detector = GlobalDepsPackageChangeMapper::new(
            &pkg_graph,
            ["package-lock.json", "packages/a/shared.json"].into_iter(),
        )?;
        let change_mapper = ChangeMapper::new(&pkg_graph, vec![], detector);

        for file in ["package-lock.json", shared.as_str()] {
            let file = AnchoredSystemPathBuf::try_from(file)?;
            let result = change_mapper
                .changed_packages([file.clone()].into(), LockfileContents::Unchanged)?;
            assert_eq!(
                result,
                PackageChanges::All(AllPackageChangeReason::GlobalDepsChanged { file })
            );
        }

        // A non-global file in the same package stays scoped to it.
        let other = AnchoredSystemPathBuf::try_from(
            ["packages", "a", "index.js"].join(std::path::MAIN_SEPARATOR_STR),
        )?;
        let PackageChanges::Some(packages) =
            change_mapper.changed_packages([other].into(), LockfileContents::Unchanged)?
        else {
            panic!("expected a scoped change");
        };
        let names: Vec<&str> = packages.keys().map(|p| p.name.as_ref()).collect();
        assert_eq!(names, vec!["a"]);

        Ok(())
    }

    /// The written rule: a native resolution file without a registered
    /// `ResolutionDiff` (such as a Go module's `go.sum`) selects every package
    /// its resolution domain owns instead of falling through to another
    /// ecosystem's comparison or keeping only its owning-package seed.
    #[tokio::test]
    async fn uncompared_native_resolution_file_selects_all_domain_packages()
    -> Result<(), anyhow::Error> {
        use std::{collections::HashSet, sync::Arc};

        use turborepo_repository::{
            change_knowledge::ChangeObservation,
            change_mapper::ChangedResolutionFile,
            external_resolution::{
                ExternalPackageIdentity, ExternalResolutionData, ExternalResolutionDomain,
                PackageResolution, ResolutionCompleteness,
            },
            relationships::{DependencyKind, Relationship},
            toolchain::{
                DiscoveredPackage, DiscoveredPackageScopes, DiscoveredPackages,
                RepositoryContributor, ToolchainId, WorkspaceRoot,
            },
        };

        struct GoWithoutDiffContributor {
            root: AbsoluteSystemPathBuf,
        }
        impl RepositoryContributor for GoWithoutDiffContributor {
            fn id(&self) -> ToolchainId {
                ToolchainId::GO
            }
            fn discover_packages(
                &self,
            ) -> Result<
                turborepo_repository::toolchain::DiscoveredPackages,
                turborepo_repository::toolchain::Error,
            > {
                {
                    let api = DiscoveredPackage::package(
                        Some("api".to_string()),
                        self.root.join_components(&["packages", "api", "go.mod"]),
                    );
                    let consumer = DiscoveredPackage::package(
                        Some("consumer".to_string()),
                        self.root
                            .join_components(&["packages", "consumer", "go.mod"]),
                    )
                    .with_native_relationships(vec![Relationship::internal(
                        "api",
                        DependencyKind::Production,
                    )]);
                    let independent = DiscoveredPackage::package(
                        Some("independent".to_string()),
                        self.root
                            .join_components(&["packages", "independent", "go.mod"]),
                    );
                    let members = ["api", "consumer", "independent"];
                    let packages = members
                        .iter()
                        .map(|member| {
                            PackageResolution::new(
                                (*member).to_string(),
                                Vec::<ExternalPackageIdentity>::new(),
                            )
                        })
                        .collect();
                    let resolution = ExternalResolutionDomain::new(
                        GO_RESOLUTION_DOMAIN.clone(),
                        ToolchainId::GO,
                        AnchoredSystemPathBuf::default(),
                        members.map(String::from),
                        [
                            AnchoredSystemPathBuf::try_from("go.work.sum").map_err(|error| {
                                turborepo_repository::toolchain::Error::Failed(Box::new(error))
                            })?,
                        ],
                        ExternalResolutionData::Resolved {
                            completeness: ResolutionCompleteness::Complete,
                            packages,
                        },
                    );
                    Ok(DiscoveredPackages::new(
                        vec![api, consumer, independent],
                        vec![WorkspaceRoot::new("go", self.root.clone())],
                    )
                    .with_external_resolution(resolution)
                    .with_change_observation(
                        ChangeObservation::new()
                            .with_resolution_file("go.work.sum", GO_RESOLUTION_DOMAIN.clone())
                            .with_resolution_file(
                                "packages/api/go.sum",
                                GO_RESOLUTION_DOMAIN.clone(),
                            ),
                    ))
                }
            }
            fn discover_package_scopes(
                &self,
            ) -> Result<
                turborepo_repository::toolchain::DiscoveredPackageScopes,
                turborepo_repository::toolchain::Error,
            > {
                {
                    let discovered = self.discover_packages()?;
                    Ok(DiscoveredPackageScopes::from_full_observation(
                        discovered.packages(),
                        discovered.workspace_roots(),
                    ))
                }
            }
        }

        let repo_root = tempdir()?;
        let canonical = dunce::canonicalize(repo_root.path())?;
        let root = AbsoluteSystemPath::from_std_path(&canonical)?;
        let write = |rel: &[&str], contents: &str| -> Result<(), anyhow::Error> {
            let path = root.join_components(rel);
            path.ensure_dir()?;
            path.create_with_contents(contents)?;
            Ok(())
        };
        write(
            &["package.json"],
            r#"{"name":"root","private":true,"packageManager":"yarn@1.22.22","workspaces":["packages/*"]}"#,
        )?;
        write(&["yarn.lock"], "")?;
        write(&["packages", "web", "package.json"], r#"{"name":"web"}"#)?;
        write(&["packages", "api", "go.mod"], "module example.com/api\n")?;
        write(
            &["packages", "api", "go.sum"],
            "example.com/dep v1.0.0 h1:abc=\n",
        )?;
        write(
            &["packages", "consumer", "go.mod"],
            "module example.com/consumer\n",
        )?;
        write(
            &["packages", "independent", "go.mod"],
            "module example.com/independent\n",
        )?;

        let graph = turborepo_javascript::graph_builder(
            root,
            PackageJson::load(&root.join_component("package.json"))?,
        )
        .with_contributor(Arc::new(GoWithoutDiffContributor {
            root: root.to_owned(),
        }))
        .build()
        .await?;

        let members: std::collections::BTreeSet<String> = graph
            .package_task_contexts()
            .map(|context| context.package().as_str().to_string())
            .collect();
        assert_eq!(
            members,
            std::collections::BTreeSet::from([
                "//".to_string(),
                "api".to_string(),
                "consumer".to_string(),
                "independent".to_string(),
                "web".to_string(),
            ])
        );
        assert!(
            graph
                .immediate_dependencies(
                    &turborepo_repository::package_graph::PackageNode::Workspace(
                        turborepo_repository::package_graph::PackageName::from("consumer"),
                    )
                )
                .unwrap()
                .contains(
                    &turborepo_repository::package_graph::PackageNode::Workspace(
                        turborepo_repository::package_graph::PackageName::from("api"),
                    )
                ),
            "consumer keeps its dependency edge on api"
        );
        assert_eq!(
            graph
                .resolution_files()
                .iter()
                .map(|file| {
                    (
                        file.path().to_unix().to_string(),
                        file.domain().as_str().to_string(),
                    )
                })
                .collect::<Vec<_>>(),
            vec![
                ("yarn.lock".to_string(), "javascript".to_string()),
                ("go.work.sum".to_string(), "go".to_string()),
                ("packages/api/go.sum".to_string(), "go".to_string()),
            ]
        );

        let go_sum = AnchoredSystemPathBuf::try_from(
            ["packages", "api", "go.sum"].join(std::path::MAIN_SEPARATOR_STR),
        )?;
        let detector = GlobalDepsPackageChangeMapper::new(&graph, std::iter::empty::<&str>())?;
        let mapper = ChangeMapper::new(&graph, Vec::new(), detector);

        let result = mapper.changed_packages(
            [go_sum.clone()].into(),
            LockfileContents::Changed(vec![ChangedResolutionFile {
                path: go_sum,
                previous_contents: Vec::new(),
            }]),
        )?;
        let PackageChanges::Some(packages) = result else {
            panic!("expected scoped package changes, got {result:?}");
        };
        let names: std::collections::BTreeSet<&str> =
            packages.keys().map(|pkg| pkg.name.as_str()).collect();
        assert_eq!(
            names,
            std::collections::BTreeSet::from(["api", "consumer", "independent"]),
            "an uncompared Go resolution file selects every Go package, including unrelated ones"
        );
        for reason in packages.values() {
            assert!(
                matches!(
                    reason,
                    PackageInclusionReason::LockfileChanged { added, removed }
                        if added.is_empty() && removed.is_empty()
                ),
                "the uncompared domain attributes no external change: {reason:?}"
            );
        }

        let unchanged = mapper.changed_packages(HashSet::new(), LockfileContents::Unchanged)?;
        let PackageChanges::Some(unchanged) = unchanged else {
            panic!("an unchanged range must stay scoped");
        };
        assert!(
            unchanged.is_empty(),
            "unchanged inputs select nothing: {unchanged:?}"
        );

        let go_work_sum = AnchoredSystemPathBuf::try_from("go.work.sum")?;
        let root_result = mapper.changed_packages(
            [go_work_sum.clone()].into(),
            LockfileContents::Changed(vec![ChangedResolutionFile {
                path: go_work_sum.clone(),
                previous_contents: Vec::new(),
            }]),
        )?;
        let PackageChanges::Some(root_packages) = root_result else {
            panic!("expected scoped package changes, got {root_result:?}");
        };
        let root_names: std::collections::BTreeSet<&str> =
            root_packages.keys().map(|pkg| pkg.name.as_str()).collect();
        assert_eq!(
            root_names,
            std::collections::BTreeSet::from(["//", "api", "consumer", "independent"]),
            "a root uncompared resolution file keeps its root seed and selects every Go package"
        );
        assert!(
            !root_names.contains("web"),
            "the JavaScript package stays unselected"
        );

        let lockfile_mapper = super::DefaultPackageChangeMapperWithLockfile::new(&graph);
        assert!(
            matches!(
                lockfile_mapper.detect_package(&go_work_sum),
                PackageMapping::All(AllPackageChangeReason::GlobalDepsChanged { ref file })
                    if file == &go_work_sum
            ),
            "uncompared root native resolution file must stay conservative in the direct lockfile \
             mapper"
        );

        Ok(())
    }

    #[tokio::test]
    async fn bun_patch_file_maps_to_consuming_packages() -> Result<(), anyhow::Error> {
        let repo_root = tempdir()?;
        let root = AbsoluteSystemPath::from_std_path(repo_root.path())?;
        let write = |relative: &str, contents: &str| -> Result<(), anyhow::Error> {
            let components: Vec<&str> = relative.split('/').collect();
            let path = root.join_components(&components);
            path.ensure_dir()?;
            path.create_with_contents(contents)?;
            Ok(())
        };
        write("patches/dep.patch", "patch")?;
        write(
            "package.json",
            r#"{"name":"root","private":true,"packageManager":"bun@1.4.2","workspaces":["packages/*"],"patchedDependencies":{"dep@1.0.0":"patches/dep.patch"}}"#,
        )?;
        write(
            "bun.lock",
            r#"{
              "lockfileVersion": 1,
              "workspaces": {
                "": {"name":"root"},
                "packages/a": {"name":"a","dependencies":{"dep":"1.0.0"}},
                "packages/b": {"name":"b"}
              },
              "packages": {
                "a": ["a@workspace:packages/a"],
                "b": ["b@workspace:packages/b"],
                "dep": ["dep@1.0.0", "", {}, "sha512-dep"]
              },
              "patchedDependencies": {"dep@1.0.0":"patches/dep.patch"}
            }"#,
        )?;
        write(
            "packages/a/package.json",
            r#"{"name":"a","dependencies":{"dep":"1.0.0"}}"#,
        )?;
        write("packages/b/package.json", r#"{"name":"b"}"#)?;

        let manifests = [
            root.join_components(&["packages", "a", "package.json"]),
            root.join_components(&["packages", "b", "package.json"]),
        ];
        let graph = turborepo_javascript::graph_builder(
            root,
            PackageJson::load(&root.join_component("package.json"))?,
        )
        .with_package_manager(JsPackageManager::bun())
        .with_package_discovery(StaticPackageDiscovery::from_workspace_paths(
            JsPackageManager::bun(),
            manifests,
        )?)
        .build()
        .await?;

        let patch = AnchoredSystemPathBuf::try_from("patches/dep.patch")?;
        assert_eq!(
            graph
                .external_file_input_packages()
                .get(&patch)
                .map(|packages| {
                    packages
                        .iter()
                        .map(|package| package.name.to_string())
                        .collect::<Vec<_>>()
                }),
            Some(vec!["a".to_string()])
        );

        let detector = GlobalDepsPackageChangeMapper::new(&graph, std::iter::empty::<&str>())?;
        let mapper = ChangeMapper::new(&graph, Vec::new(), detector);
        let PackageChanges::Some(packages) =
            mapper.changed_packages([patch.clone()].into(), LockfileContents::Unchanged)?
        else {
            panic!("expected the consuming package to change");
        };
        assert_eq!(
            packages
                .keys()
                .map(|package| package.name.to_string())
                .collect::<std::collections::BTreeSet<_>>(),
            std::collections::BTreeSet::from(["//".to_string(), "a".to_string()])
        );
        for package in packages.values() {
            assert_eq!(
                package,
                &PackageInclusionReason::FileChanged {
                    file: patch.clone()
                }
            );
        }

        let detector = GlobalDepsPackageChangeMapper::new(&graph, ["patches/**"].into_iter())?;
        let global_mapper = ChangeMapper::new(&graph, Vec::new(), detector);
        let changes =
            global_mapper.changed_packages([patch.clone()].into(), LockfileContents::Unchanged)?;
        assert_eq!(
            changes,
            PackageChanges::All(AllPackageChangeReason::GlobalDepsChanged {
                file: patch.clone()
            })
        );

        let unreferenced = AnchoredSystemPathBuf::try_from("patches/unused.patch")?;
        let PackageChanges::Some(packages) =
            mapper.changed_packages([unreferenced].into(), LockfileContents::Unchanged)?
        else {
            panic!("expected an unreferenced root file to map to the root package");
        };
        assert_eq!(
            packages
                .keys()
                .map(|package| package.name.to_string())
                .collect::<Vec<_>>(),
            vec!["//"]
        );

        Ok(())
    }
}
