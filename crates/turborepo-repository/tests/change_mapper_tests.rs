#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::disallowed_macros,
    clippy::disallowed_methods
)]

use std::collections::HashMap;

use turborepo_repository::{
    change_mapper::*,
    package_graph::{PackageName, WorkspacePackage},
};

mod test {
    use std::collections::HashSet;

    use test_case::test_case;
    use turbopath::{AbsoluteSystemPath, AnchoredSystemPath, AnchoredSystemPathBuf};
    use turborepo_repository::{
        change_mapper::DefaultPackageChangeMapper, package_json::PackageJson,
        package_manager::JsPackageManager,
    };

    use super::*;

    struct UnknownPackageMapper;

    impl PackageChangeMapper for UnknownPackageMapper {
        fn detect_package(&self, _file: &AnchoredSystemPath) -> PackageMapping {
            PackageMapping::Packages(vec![(
                WorkspacePackage {
                    name: PackageName::from("missing"),
                    path: AnchoredSystemPathBuf::try_from("missing").unwrap(),
                },
                PackageInclusionReason::FileChanged {
                    file: AnchoredSystemPathBuf::try_from("missing/file.txt").unwrap(),
                },
            )])
        }
    }

    #[tokio::test]
    async fn unknown_relationship_package_conservatively_changes_all_packages() {
        let temp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(temp.path()).unwrap();
        let graph = turborepo_javascript::graph_builder(root, PackageJson::default())
            .with_single_package_mode(true)
            .with_package_manager(JsPackageManager::npm())
            .build()
            .await
            .unwrap();
        let mapper = ChangeMapper::new(&graph, Vec::new(), UnknownPackageMapper);

        let changes = mapper
            .changed_packages(
                HashSet::from([AnchoredSystemPathBuf::try_from("missing/file.txt").unwrap()]),
                LockfileContents::Unchanged,
            )
            .unwrap();
        assert_eq!(
            changes,
            PackageChanges::All(AllPackageChangeReason::ConservativeFallback)
        );
    }

    #[tokio::test]
    async fn managed_setup_lock_is_a_default_global_file() {
        let temp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(temp.path()).unwrap();
        let graph = turborepo_javascript::graph_builder(root, PackageJson::default())
            .with_single_package_mode(true)
            .with_package_manager(JsPackageManager::npm())
            .build()
            .await
            .unwrap();
        let file = AnchoredSystemPathBuf::try_from("turbo.lock").unwrap();
        for managed_setup in [false, true] {
            let detector =
                GlobalDepsPackageChangeMapper::new(&graph, ["!turbo.lock"].into_iter()).unwrap();
            let mapper = ChangeMapper::new(&graph, vec!["turbo.lock".to_string()], detector)
                .with_managed_setup(managed_setup);
            let changes = mapper
                .changed_packages(HashSet::from([file.clone()]), LockfileContents::Unchanged)
                .unwrap();
            assert_eq!(
                changes,
                if managed_setup {
                    PackageChanges::All(AllPackageChangeReason::DefaultGlobalFileChanged {
                        file: file.clone(),
                    })
                } else {
                    PackageChanges::Some(HashMap::new())
                }
            );
        }
        assert!(!is_default_global_file("packages/a/turbo.lock", true));
    }

    #[tokio::test]
    async fn ignored_directory_hides_changes_under_it() {
        let temp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(temp.path()).unwrap();
        let graph = turborepo_javascript::graph_builder(root, PackageJson::default())
            .with_single_package_mode(true)
            .with_package_manager(JsPackageManager::npm())
            .build()
            .await
            .unwrap();
        let mapper = ChangeMapper::new(
            &graph,
            vec!["ignored".to_string()],
            DefaultPackageChangeMapper::new(&graph),
        );

        let ignored = mapper
            .changed_packages(
                HashSet::from([AnchoredSystemPathBuf::try_from("ignored/nested.txt").unwrap()]),
                LockfileContents::Unchanged,
            )
            .unwrap();
        assert_eq!(ignored, PackageChanges::Some(HashMap::new()));

        let kept = mapper
            .changed_packages(
                HashSet::from([AnchoredSystemPathBuf::try_from("kept.txt").unwrap()]),
                LockfileContents::Unchanged,
            )
            .unwrap();
        assert!(matches!(
            kept,
            PackageChanges::All(AllPackageChangeReason::GlobalDepsChanged { .. })
        ));
    }

    #[test]
    fn out_of_repo_lockfile_is_ignored() {
        let repo = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let repo_root = AbsoluteSystemPath::from_std_path(repo.path()).unwrap();
        let outside_root = AbsoluteSystemPath::from_std_path(outside.path()).unwrap();
        let lockfile_path = outside_root.join_component("package.lock");
        let changed_files =
            HashSet::from([AnchoredSystemPathBuf::try_from("package.lock").unwrap()]);

        assert!(
            !ChangeMapper::<DefaultPackageChangeMapper>::lockfile_changed(
                repo_root,
                &changed_files,
                &lockfile_path,
            )
        );
    }

    #[cfg(unix)]
    #[test_case("/a/b/c", &["package.lock"], "/a/b/c/package.lock", true ; "simple")]
    #[test_case("/a/b/c", &["a", "b", "c"], "/a/b/c/package.lock", false ; "lockfile unchanged")]
    fn test_lockfile_changed(
        turbo_root: &str,
        changed_files: &[&str],
        lockfile_path: &str,
        expected: bool,
    ) {
        let turbo_root = turbopath::AbsoluteSystemPathBuf::new(turbo_root).unwrap();
        let lockfile_path = turbopath::AbsoluteSystemPathBuf::new(lockfile_path).unwrap();
        let changed_files = changed_files
            .iter()
            .map(|s| turbopath::AnchoredSystemPathBuf::try_from(*s).unwrap())
            .collect();
        let changes = ChangeMapper::<DefaultPackageChangeMapper>::lockfile_changed(
            &turbo_root,
            &changed_files,
            &lockfile_path,
        );

        assert_eq!(changes, expected);
    }

    #[cfg(windows)]
    #[test_case("C:\\\\a\\b\\c", &["package.lock"], "C:\\\\a\\b\\c\\package.lock", true ; "simple")]
    #[test_case("C:\\\\a\\b\\c", &["a", "b", "c"],  "C:\\\\a\\b\\c\\package.lock", false ; "lockfile unchanged")]
    fn test_lockfile_changed(
        turbo_root: &str,
        changed_files: &[&str],
        lockfile_path: &str,
        expected: bool,
    ) {
        let turbo_root = turbopath::AbsoluteSystemPathBuf::new(turbo_root).unwrap();
        let lockfile_path = turbopath::AbsoluteSystemPathBuf::new(lockfile_path).unwrap();
        let changed_files = changed_files
            .iter()
            .map(|s| turbopath::AnchoredSystemPathBuf::try_from(*s).unwrap())
            .collect();
        let changes = ChangeMapper::<DefaultPackageChangeMapper>::lockfile_changed(
            &turbo_root,
            &changed_files,
            &lockfile_path,
        );

        assert_eq!(changes, expected);
    }

    #[tokio::test]
    async fn test_yarnrc_change_invalidates_all_packages_for_berry_formats() {
        use turborepo_repository::{package_json::PackageJson, package_manager::JsPackageManager};

        let root_tmp = tempfile::tempdir().unwrap();
        let root = turbopath::AbsoluteSystemPathBuf::try_from(root_tmp.path()).unwrap();
        root.join_component("yarn.lock")
            .create_with_contents("__metadata:\n  version: 8\n")
            .unwrap();
        let yarnrc = AnchoredSystemPathBuf::try_from(".yarnrc.yml").unwrap();

        for pm in [
            JsPackageManager::berry(),
            JsPackageManager::nub(JsPackageManager::berry().lockfile_format()),
            JsPackageManager::aube(JsPackageManager::berry().lockfile_format()),
        ] {
            let graph = turborepo_javascript::graph_builder(&root, PackageJson::default())
                .with_package_manager(pm)
                .with_package_jsons(Some(HashMap::new()))
                .with_lockfile(None)
                .build()
                .await
                .unwrap();
            let detector =
                GlobalDepsPackageChangeMapper::new(&graph, std::iter::empty::<&str>()).unwrap();
            let mapper = ChangeMapper::new(&graph, vec![], detector);
            let changes = mapper
                .changed_packages(HashSet::from([yarnrc.clone()]), LockfileContents::Unchanged)
                .unwrap();
            assert_eq!(
                changes,
                PackageChanges::All(AllPackageChangeReason::DefaultGlobalFileChanged {
                    file: yarnrc.clone(),
                }),
                "{pm:?} must treat root .yarnrc.yml changes as global"
            );
        }

        let pnpm_graph = turborepo_javascript::graph_builder(&root, PackageJson::default())
            .with_package_manager(JsPackageManager::pnpm9())
            .with_package_jsons(Some(HashMap::new()))
            .with_lockfile(None)
            .build()
            .await
            .unwrap();
        let detector =
            GlobalDepsPackageChangeMapper::new(&pnpm_graph, std::iter::empty::<&str>()).unwrap();
        let mapper = ChangeMapper::new(&pnpm_graph, vec![], detector);
        let changes = mapper
            .changed_packages(HashSet::from([yarnrc.clone()]), LockfileContents::Unchanged)
            .unwrap();
        assert!(matches!(changes, PackageChanges::Some(_)));
    }

    fn berry_catalog_lockfile(include_pkg_a_dependency: bool) -> String {
        let pkg_a_dependencies = if include_pkg_a_dependency {
            "  dependencies:\n    is-odd: 3.0.1\n"
        } else {
            ""
        };
        let is_odd_entries = if include_pkg_a_dependency {
            r#"
"is-number@npm:^6.0.0":
  version: 6.0.0
  resolution: "is-number@npm:6.0.0"
  checksum: abc123
  languageName: node
  linkType: hard

"is-odd@npm:3.0.1":
  version: 3.0.1
  resolution: "is-odd@npm:3.0.1"
  dependencies:
    is-number: ^6.0.0
  checksum: abc123
  languageName: node
  linkType: hard
"#
        } else {
            ""
        };

        format!(
            r#"__metadata:
  version: 8
  cacheKey: 10

"root@workspace:.":
  version: 0.0.0-use.local
  resolution: "root@workspace:."
  dependencies:
    lodash: "catalog:"
  languageName: unknown
  linkType: soft

"pkg-a@workspace:packages/pkg-a":
  version: 0.0.0-use.local
  resolution: "pkg-a@workspace:packages/pkg-a"
{pkg_a_dependencies}  languageName: unknown
  linkType: soft

"pkg-b@workspace:packages/pkg-b":
  version: 0.0.0-use.local
  resolution: "pkg-b@workspace:packages/pkg-b"
  dependencies:
    chalk: "catalog:"
  languageName: unknown
  linkType: soft

"chalk@npm:^5.3.0":
  version: 5.3.0
  resolution: "chalk@npm:5.3.0"
  checksum: abc123
  languageName: node
  linkType: hard

"lodash@npm:^4.17.21":
  version: 4.17.21
  resolution: "lodash@npm:4.17.21"
  checksum: abc123
  languageName: node
  linkType: hard
{is_odd_entries}"#,
        )
    }

    #[tokio::test]
    async fn berry_catalog_lockfile_change_does_not_affect_unchanged_workspace() {
        use std::collections::BTreeSet;

        use turborepo_repository::test_support::StaticPackageDiscovery;

        let temp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(temp.path()).unwrap();
        let write = |rel: &[&str], contents: &str| {
            let path = root.join_components(rel);
            path.ensure_dir().unwrap();
            path.create_with_contents(contents).unwrap();
            path
        };

        let root_manifest = write(
            &["package.json"],
            r#"{
  "name": "root",
  "private": true,
  "packageManager": "yarn@4.12.0",
  "workspaces": ["packages/*"],
  "dependencies": {
    "lodash": "catalog:"
  }
}"#,
        );
        write(
            &[".yarnrc.yml"],
            "nodeLinker: node-modules\ncatalog:\n  chalk: ^5.3.0\n  lodash: ^4.17.21\n",
        );
        let pkg_a_manifest = write(
            &["packages", "pkg-a", "package.json"],
            r#"{
  "name": "pkg-a",
  "version": "1.0.0",
  "dependencies": {
    "is-odd": "3.0.1"
  }
}"#,
        );
        let pkg_b_manifest = write(
            &["packages", "pkg-b", "package.json"],
            r#"{
  "name": "pkg-b",
  "version": "1.0.0",
  "dependencies": {
    "chalk": "catalog:"
  }
}"#,
        );
        let current_lockfile = berry_catalog_lockfile(true);
        let previous_lockfile = berry_catalog_lockfile(false);
        write(&["yarn.lock"], &current_lockfile);

        let graph =
            turborepo_javascript::graph_builder(root, PackageJson::load(&root_manifest).unwrap())
                .with_package_manager(JsPackageManager::berry())
                .with_package_discovery(
                    StaticPackageDiscovery::from_workspace_paths(
                        JsPackageManager::berry(),
                        [pkg_a_manifest, pkg_b_manifest],
                    )
                    .unwrap(),
                )
                .build()
                .await
                .unwrap();

        let detector =
            GlobalDepsPackageChangeMapper::new(&graph, std::iter::empty::<&str>()).unwrap();
        let mapper = ChangeMapper::new(&graph, Vec::new(), detector);

        let yarn_lock = AnchoredSystemPathBuf::try_from("yarn.lock").unwrap();
        let pkg_a_file = AnchoredSystemPathBuf::try_from(
            ["packages", "pkg-a", "package.json"].join(std::path::MAIN_SEPARATOR_STR),
        )
        .unwrap();

        let PackageChanges::Some(changes) = mapper
            .changed_packages(
                HashSet::from([pkg_a_file, yarn_lock.clone()]),
                LockfileContents::Changed(vec![ChangedResolutionFile {
                    path: yarn_lock.clone(),
                    previous_contents: previous_lockfile.clone().into_bytes(),
                }]),
            )
            .unwrap()
        else {
            panic!("expected scoped package changes for Berry catalog lockfile diff");
        };

        let workspace_names: BTreeSet<&str> = changes
            .keys()
            .map(|pkg| pkg.name.as_str())
            .filter(|name| *name != "//")
            .collect();
        assert_eq!(workspace_names, BTreeSet::from(["pkg-a"]));
        assert_eq!(
            changes.get(&WorkspacePackage::root()),
            Some(&PackageInclusionReason::ConservativeRootLockfileChanged)
        );
        let (_, pkg_a_reason) = changes
            .iter()
            .find(|(pkg, _)| pkg.name.as_str() == "pkg-a")
            .unwrap();
        match pkg_a_reason {
            PackageInclusionReason::LockfileChanged { added, removed } => {
                assert!(removed.is_empty(), "expected no removals: {removed:?}");
                assert!(
                    added.iter().any(|pkg| pkg.key.contains("is-odd")),
                    "expected is-odd in added dependencies: {added:?}"
                );
                assert!(
                    added.iter().any(|pkg| pkg.key.contains("is-number")),
                    "expected transitive is-number in added dependencies: {added:?}"
                );
            }
            other => panic!("expected LockfileChanged for pkg-a, got {other:?}"),
        }

        let PackageChanges::Some(lockfile_only) = mapper
            .changed_packages(
                HashSet::from([yarn_lock.clone()]),
                LockfileContents::Changed(vec![ChangedResolutionFile {
                    path: yarn_lock.clone(),
                    previous_contents: previous_lockfile.into_bytes(),
                }]),
            )
            .unwrap()
        else {
            panic!("expected scoped changes when only yarn.lock is listed");
        };
        assert_eq!(
            lockfile_only
                .keys()
                .map(|pkg| pkg.name.as_str())
                .filter(|name| *name != "//")
                .collect::<BTreeSet<_>>(),
            BTreeSet::from(["pkg-a"])
        );

        let PackageChanges::Some(identical_lockfile) = mapper
            .changed_packages(
                HashSet::from([yarn_lock.clone()]),
                LockfileContents::Changed(vec![ChangedResolutionFile {
                    path: yarn_lock.clone(),
                    previous_contents: current_lockfile.into_bytes(),
                }]),
            )
            .unwrap()
        else {
            panic!("expected scoped changes when lockfile contents match");
        };
        assert!(
            identical_lockfile
                .keys()
                .all(|pkg| pkg.name == PackageName::Root),
            "unchanged lockfile must not affect workspaces: {identical_lockfile:?}"
        );

        assert_eq!(
            mapper
                .changed_packages(HashSet::new(), LockfileContents::Unchanged)
                .unwrap(),
            PackageChanges::Some(HashMap::new())
        );

        assert_eq!(
            mapper
                .changed_packages(HashSet::from([yarn_lock]), LockfileContents::UnknownChange)
                .unwrap(),
            PackageChanges::All(AllPackageChangeReason::LockfileChangedWithoutDetails)
        );
    }

    #[tokio::test]
    async fn dependency_closure_and_non_ordering_input_reasons_from_typed_changes() {
        use std::{collections::BTreeSet, sync::Arc};

        use turborepo_repository::{
            package_graph::ExternalDependencyChange,
            relationships::{DependencyKind, Relationship},
            test_support::StaticPackageDiscovery,
            toolchain::{
                DiscoveredPackage, DiscoveredPackageScopes, DiscoveredPackages,
                RepositoryContributor, ToolchainId, WorkspaceRoot,
            },
        };

        struct InputRelationContributor {
            root: turbopath::AbsoluteSystemPathBuf,
        }

        impl RepositoryContributor for InputRelationContributor {
            fn id(&self) -> ToolchainId {
                ToolchainId::RUST
            }

            fn discover_packages(
                &self,
            ) -> Result<DiscoveredPackages, turborepo_repository::toolchain::Error> {
                Ok(DiscoveredPackages::new(
                    vec![
                        DiscoveredPackage::package(
                            Some("input-source".to_string()),
                            self.root
                                .join_components(&["crates", "input-source", "Cargo.toml"]),
                        ),
                        DiscoveredPackage::package(
                            Some("input-consumer".to_string()),
                            self.root
                                .join_components(&["crates", "input-consumer", "Cargo.toml"]),
                        )
                        .with_native_relationships(vec![
                            Relationship::internal_input(
                                "input-source",
                                DependencyKind::Development,
                            ),
                        ]),
                        DiscoveredPackage::package(
                            Some("chain-consumer".to_string()),
                            self.root
                                .join_components(&["crates", "chain-consumer", "Cargo.toml"]),
                        )
                        .with_native_relationships(vec![
                            Relationship::internal("input-consumer", DependencyKind::Production),
                        ]),
                    ],
                    vec![WorkspaceRoot::new("cargo", self.root.clone())],
                ))
            }

            fn discover_package_scopes(
                &self,
            ) -> Result<DiscoveredPackageScopes, turborepo_repository::toolchain::Error>
            {
                let output = self.discover_packages()?;
                Ok(DiscoveredPackageScopes::from_full_observation(
                    output.packages(),
                    output.workspace_roots(),
                ))
            }
        }

        let temp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(temp.path()).unwrap();
        let write = |rel: &[&str], contents: &str| {
            let path = root.join_components(rel);
            path.ensure_dir().unwrap();
            path.create_with_contents(contents).unwrap();
            path
        };

        let root_manifest = write(
            &["package.json"],
            r#"{"name":"root","private":true,"workspaces":["packages/*"]}"#,
        );
        let leaf_manifest = write(&["packages", "leaf", "package.json"], r#"{"name":"leaf"}"#);
        let mid_a_manifest = write(
            &["packages", "mid-a", "package.json"],
            r#"{"name":"mid-a","dependencies":{"leaf":"*"}}"#,
        );
        let mid_b_manifest = write(
            &["packages", "mid-b", "package.json"],
            r#"{"name":"mid-b","dependencies":{"leaf":"*"}}"#,
        );
        let app_manifest = write(
            &["packages", "app", "package.json"],
            r#"{"name":"app","dependencies":{"mid-a":"*","mid-b":"*"}}"#,
        );
        let isolated_manifest = write(
            &["packages", "isolated", "package.json"],
            r#"{"name":"isolated"}"#,
        );

        let graph =
            turborepo_javascript::graph_builder(root, PackageJson::load(&root_manifest).unwrap())
                .with_package_discovery(
                    StaticPackageDiscovery::from_workspace_paths(
                        JsPackageManager::npm(),
                        [
                            leaf_manifest,
                            mid_a_manifest,
                            mid_b_manifest,
                            app_manifest,
                            isolated_manifest,
                        ],
                    )
                    .unwrap(),
                )
                .with_contributor(Arc::new(InputRelationContributor {
                    root: root.to_owned(),
                }))
                .build()
                .await
                .unwrap();

        let detector =
            GlobalDepsPackageChangeMapper::new(&graph, std::iter::empty::<&str>()).unwrap();
        let mapper = ChangeMapper::new(&graph, Vec::new(), detector);

        let leaf_file = AnchoredSystemPathBuf::try_from(
            ["packages", "leaf", "index.js"].join(std::path::MAIN_SEPARATOR_STR),
        )
        .unwrap();
        let PackageChanges::Some(direct) = mapper
            .changed_packages(
                HashSet::from([leaf_file.clone()]),
                LockfileContents::Unchanged,
            )
            .unwrap()
        else {
            panic!("expected scoped changes for leaf file");
        };
        let direct_names: Vec<PackageName> = direct.keys().map(|pkg| pkg.name.clone()).collect();
        assert_eq!(direct_names, vec![PackageName::from("leaf")]);
        assert_eq!(
            direct.values().next(),
            Some(&PackageInclusionReason::FileChanged { file: leaf_file })
        );
        assert_eq!(
            graph
                .affected_relationships()
                .affected_by(&direct_names)
                .unwrap(),
            vec![
                PackageName::from("app"),
                PackageName::from("leaf"),
                PackageName::from("mid-a"),
                PackageName::from("mid-b"),
            ]
        );
        assert_eq!(
            graph
                .filtering_relationships()
                .transitive_dependents(&PackageName::from("leaf"))
                .unwrap(),
            vec![
                PackageName::from("app"),
                PackageName::from("mid-a"),
                PackageName::from("mid-b"),
            ]
        );

        let source_file = AnchoredSystemPathBuf::try_from(
            ["crates", "input-source", "src", "lib.rs"].join(std::path::MAIN_SEPARATOR_STR),
        )
        .unwrap();
        let PackageChanges::Some(propagated) = mapper
            .changed_packages(
                HashSet::from([source_file.clone()]),
                LockfileContents::Unchanged,
            )
            .unwrap()
        else {
            panic!("expected non-ordering input dependents to be added");
        };
        let reason_for = |changes: &HashMap<WorkspacePackage, PackageInclusionReason>,
                          name: &str| {
            changes
                .iter()
                .find(|(pkg, _)| pkg.name.as_str() == name)
                .map(|(_, reason)| reason.clone())
        };
        assert_eq!(
            propagated
                .keys()
                .map(|pkg| pkg.name.as_str())
                .collect::<BTreeSet<_>>(),
            BTreeSet::from(["chain-consumer", "input-consumer", "input-source"])
        );
        assert_eq!(
            reason_for(&propagated, "input-source"),
            Some(PackageInclusionReason::FileChanged {
                file: source_file.clone()
            })
        );
        assert_eq!(
            reason_for(&propagated, "input-consumer"),
            Some(PackageInclusionReason::DependencyChanged {
                dependency: PackageName::from("input-source")
            })
        );
        assert_eq!(
            reason_for(&propagated, "chain-consumer"),
            Some(PackageInclusionReason::DependencyChanged {
                dependency: PackageName::from("input-source")
            })
        );

        let consumer_file = AnchoredSystemPathBuf::try_from(
            ["crates", "input-consumer", "src", "lib.rs"].join(std::path::MAIN_SEPARATOR_STR),
        )
        .unwrap();
        let PackageChanges::Some(both_direct) = mapper
            .changed_packages(
                HashSet::from([source_file.clone(), consumer_file.clone()]),
                LockfileContents::Unchanged,
            )
            .unwrap()
        else {
            panic!("expected direct file changes to keep FileChanged reasons");
        };
        assert_eq!(
            reason_for(&both_direct, "input-consumer"),
            Some(PackageInclusionReason::FileChanged {
                file: consumer_file
            })
        );
        assert_eq!(
            reason_for(&both_direct, "chain-consumer"),
            Some(PackageInclusionReason::DependencyChanged {
                dependency: PackageName::from("input-source")
            })
        );

        let source_pkg = WorkspacePackage {
            name: PackageName::from("input-source"),
            path: AnchoredSystemPathBuf::try_from(
                ["crates", "input-source"].join(std::path::MAIN_SEPARATOR_STR),
            )
            .unwrap(),
        };
        let added_dep = turborepo_lockfiles::Package::new("dep-a@1.0.0", "1.0.0");
        let second_dep = turborepo_lockfiles::Package::new("dep-b@2.0.0", "2.0.0");
        let PackageChanges::Some(resolved) = mapper
            .changed_packages(
                HashSet::from([source_file]),
                LockfileContents::Resolved(vec![
                    ExternalDependencyChange {
                        package: source_pkg.clone(),
                        added: vec![added_dep.clone()],
                        removed: Vec::new(),
                    },
                    ExternalDependencyChange {
                        package: source_pkg,
                        added: vec![second_dep],
                        removed: Vec::new(),
                    },
                ]),
            )
            .unwrap()
        else {
            panic!("expected LockfileContents::Resolved to upgrade reason and propagate");
        };
        assert_eq!(
            reason_for(&resolved, "input-source"),
            Some(PackageInclusionReason::LockfileChanged {
                added: vec![added_dep],
                removed: Vec::new(),
            })
        );
        assert_eq!(
            reason_for(&resolved, "input-consumer"),
            Some(PackageInclusionReason::DependencyChanged {
                dependency: PackageName::from("input-source")
            })
        );
        assert_eq!(
            reason_for(&resolved, "chain-consumer"),
            Some(PackageInclusionReason::DependencyChanged {
                dependency: PackageName::from("input-source")
            })
        );
        assert_eq!(reason_for(&resolved, "isolated"), None);
    }
}
