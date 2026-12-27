// Test code: helpers outside `#[test]` functions unwrap and expect as the tests
// do.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::disallowed_macros,
    clippy::disallowed_methods
)]

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use turbopath::{AbsoluteSystemPath, AbsoluteSystemPathBuf};
use turborepo_lockfiles::Lockfile;
use turborepo_repository::{
    bootstrap::{ContributorOptions, Registry},
    discovery::{self, PackageDiscovery},
    package_graph::{
        Error, PackageGraph, PackageGraphNodeKind, PackageName, PackageNode,
        builder::ExternalResolutionSource,
    },
    package_json::{DependencyKind, PackageJson},
    package_manager::JsPackageManager,
    relationships::{Relationship, RelationshipTarget},
    toolchain::{DiscoveredPackage, RepositoryContributor, ToolchainId},
};

mod test {
    use std::{
        collections::{HashMap, HashSet},
        sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    };

    use turbopath::AnchoredSystemPath;
    use turborepo_repository::{
        test_support::StaticPackageDiscovery,
        toolchain::{
            DiscoveredPackageScope, DiscoveredPackageScopes, DiscoveredPackages, WorkspaceRoot,
        },
    };
    use turborepo_spanned::Spanned;

    use super::*;

    #[tokio::test]
    async fn injected_sources_control_discovery_and_manifest_errors() {
        let dir = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(dir.path()).unwrap();
        let selected = root.join_components(&["apps", "selected", "package.json"]);
        let undiscovered = root.join_components(&["apps", "undiscovered", "package.json"]);
        let response =
            StaticPackageDiscovery::from(turborepo_repository::discovery::DiscoveryResponse {
                package_manager: JsPackageManager::pnpm6(),
                workspaces: vec![
                    turborepo_repository::discovery::WorkspaceData::new(selected.clone(), None)
                        .unwrap(),
                ],
            });
        let manifests = HashMap::from([
            (
                selected,
                PackageJson {
                    name: Some(Spanned::new("selected".to_string())),
                    ..Default::default()
                },
            ),
            (
                undiscovered,
                PackageJson {
                    name: Some(Spanned::new("undiscovered".to_string())),
                    ..Default::default()
                },
            ),
        ]);
        let graph = turborepo_javascript::graph_builder(root, PackageJson::default())
            .with_package_discovery(response.clone())
            .with_package_json_loader(move |path: &AbsoluteSystemPath| {
                manifests.get(path).cloned().ok_or_else(|| {
                    turborepo_repository::package_json::Error::Io {
                        operation: "manifest_loader",
                        source: std::io::Error::new(
                            std::io::ErrorKind::NotFound,
                            "missing fixture manifest",
                        ),
                    }
                })
            })
            .without_external_dependencies()
            .build()
            .await
            .unwrap();
        assert_eq!(
            graph.javascript().package_manager(),
            Some(&JsPackageManager::pnpm6())
        );
        assert!(
            graph
                .package_task_context(&PackageName::Other("selected".into()))
                .is_some()
        );
        assert!(
            graph
                .package_task_context(&PackageName::Other("undiscovered".into()))
                .is_none()
        );

        let error = turborepo_javascript::graph_builder(root, PackageJson::default())
            .with_package_discovery(response)
            .with_package_json_loader(|_path: &AbsoluteSystemPath| {
                Err(turborepo_repository::package_json::Error::Io {
                    operation: "manifest_loader",
                    source: std::io::Error::new(
                        std::io::ErrorKind::NotFound,
                        "missing fixture manifest",
                    ),
                })
            })
            .without_external_dependencies()
            .build()
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            Error::PackageJson(turborepo_repository::package_json::Error::Io { source: ref io, .. })
                if io.kind() == std::io::ErrorKind::NotFound
        ));
    }

    #[tokio::test]
    async fn missing_bun_patch_fails_with_external_resolution_error() {
        let temp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(temp.path()).unwrap();
        let manifest = root.join_component("package.json");
        std::fs::write(
            &manifest,
            r#"{"name":"root","dependencies":{"foo":"1.0.0"}}"#,
        )
        .unwrap();
        let lockfile: turborepo_lockfiles::BunLockfile = r#"{
            "lockfileVersion": 1,
            "workspaces": { "": { "name": "root" } },
            "packages": { "foo": ["foo@1.0.0", "", {}, "sha512-foo"] },
            "patchedDependencies": { "foo@1.0.0": "missing.patch" }
        }"#
        .parse()
        .unwrap();
        let error =
            turborepo_javascript::graph_builder(root, PackageJson::load(&manifest).unwrap())
                .with_package_manager(JsPackageManager::bun())
                .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::bun()))
                .with_package_jsons(Some(HashMap::new()))
                .with_lockfile(Some(Box::new(lockfile)))
                .build()
                .await
                .unwrap_err();
        let Error::Discovery(discovery::Error::Failed(source)) = &error else {
            panic!("expected a discovery failure, got {error}");
        };
        assert!(
            matches!(
                source.downcast_ref::<Error>(),
                Some(Error::ExternalResolution(ExternalResolutionSource::JavaScript(message)))
                    if message.to_string().contains("missing.patch")
                        && message.to_string().contains("foo@1.0.0")
            ),
            "{error}"
        );
    }

    // npm lets an `optionalDependencies` entry override a same-named
    // `dependencies` entry, so the workspace declaration it shadows must not
    // keep the installed registry package out of the external resolution.
    #[tokio::test]
    async fn optional_override_resolves_the_installed_external_package() {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();
        let manifest = |value: serde_json::Value| PackageJson::from_value(value).unwrap();

        let package_jsons = HashMap::from([
            (
                root.join_components(&["packages", "app", "package.json"]),
                manifest(serde_json::json!({
                    "name": "app",
                    "version": "1.0.0",
                    "dependencies": { "lib": "workspace:*" },
                    "optionalDependencies": { "lib": "npm:external-lib@^1.0.0" }
                })),
            ),
            (
                root.join_components(&["packages", "lib", "package.json"]),
                manifest(serde_json::json!({ "name": "lib", "version": "1.0.0" })),
            ),
        ]);
        // npm installs the optional override, so `lib` under `node_modules` is
        // the registry package the lockfile pins, not the workspace link.
        let lockfile = turborepo_lockfiles::NpmLockfile::load(
            br#"{
                "name": "root",
                "version": "1.0.0",
                "lockfileVersion": 3,
                "requires": true,
                "packages": {
                    "": { "name": "root", "version": "1.0.0", "workspaces": ["packages/*"] },
                    "node_modules/app": { "resolved": "packages/app", "link": true },
                    "packages/app": { "name": "app", "version": "1.0.0" },
                    "packages/lib": { "name": "lib", "version": "1.0.0" },
                    "node_modules/lib": {
                        "name": "external-lib",
                        "version": "1.2.0",
                        "resolved": "https://registry.npmjs.org/external-lib/-/external-lib-1.2.0.tgz",
                        "dependencies": { "transitive": "^1.0.0" }
                    },
                    "node_modules/transitive": {
                        "version": "1.0.0",
                        "resolved": "https://registry.npmjs.org/transitive/-/transitive-1.0.0.tgz"
                    }
                }
            }"#,
        )
        .unwrap();

        let graph = turborepo_javascript::graph_builder(
            &root,
            manifest(serde_json::json!({ "name": "root" })),
        )
        .with_single_package_mode(false)
        .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
        .with_package_jsons(Some(package_jsons))
        .with_lockfile(Some(Box::new(lockfile)))
        .build()
        .await
        .unwrap();

        let mut identities: Vec<&str> = graph
            .external_package_identities()
            .iter()
            .map(|identity| identity.display_name())
            .collect();
        identities.sort_unstable();
        assert_eq!(identities, vec!["external-lib@1.2.0", "transitive@1.0.0"]);
    }

    struct RootObservingContributor {
        id: ToolchainId,
        roots: Vec<WorkspaceRoot>,
    }

    impl RepositoryContributor for RootObservingContributor {
        fn id(&self) -> ToolchainId {
            self.id.clone()
        }

        fn discover_packages(
            &self,
        ) -> Result<
            turborepo_repository::toolchain::DiscoveredPackages,
            turborepo_repository::toolchain::Error,
        > {
            Ok(DiscoveredPackages::new(Vec::new(), self.roots.clone()))
        }

        fn discover_package_scopes(
            &self,
        ) -> Result<
            turborepo_repository::toolchain::DiscoveredPackageScopes,
            turborepo_repository::toolchain::Error,
        > {
            {
                let output = self.discover_packages()?;
                Ok(DiscoveredPackageScopes::from_full_observation(
                    output.packages(),
                    output.workspace_roots(),
                ))
            }
        }
    }

    struct PackageWithoutRootContributor {
        root: AbsoluteSystemPathBuf,
    }

    impl RepositoryContributor for PackageWithoutRootContributor {
        fn id(&self) -> ToolchainId {
            ToolchainId::new("missing-root")
        }

        fn discover_packages(
            &self,
        ) -> Result<
            turborepo_repository::toolchain::DiscoveredPackages,
            turborepo_repository::toolchain::Error,
        > {
            {
                Ok(DiscoveredPackages::new(
                    vec![DiscoveredPackage::package(
                        Some("orphan".to_string()),
                        self.root.join_components(&["orphan", "manifest"]),
                    )],
                    Vec::new(),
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
                Ok(DiscoveredPackageScopes::from_full_observation(
                    output.packages(),
                    output.workspace_roots(),
                ))
            }
        }
    }

    struct PackageContributor {
        id: ToolchainId,
        root: AbsoluteSystemPathBuf,
        packages: Vec<DiscoveredPackage>,
    }

    impl RepositoryContributor for PackageContributor {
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
                    self.packages.clone(),
                    vec![WorkspaceRoot::new("custom", self.root.clone())],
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
                Ok(DiscoveredPackageScopes::from_full_observation(
                    output.packages(),
                    output.workspace_roots(),
                ))
            }
        }
    }

    fn custom_package(root: &AbsoluteSystemPath, name: &str) -> DiscoveredPackage {
        let directory = name.replace(['/', '@'], "_");
        DiscoveredPackage::package(
            Some(name.to_string()),
            root.join_components(&["custom-packages", &directory, "custom-manifest"]),
        )
    }

    /// Generic lazy-loading fake: counts scope-inventory and full-discovery
    /// observations separately so substitution is observable. It uses only
    /// the open `ToolchainId` — no language-specific branches.
    struct LazyContributor {
        id: ToolchainId,
        root: AbsoluteSystemPathBuf,
        scopes: Vec<DiscoveredPackageScope>,
        full_packages: Vec<DiscoveredPackage>,
        inventory_calls: Arc<AtomicUsize>,
        full_calls: Arc<AtomicUsize>,
        prefetch_calls: Arc<AtomicUsize>,
        inventory_fails: bool,
    }

    impl LazyContributor {
        fn new(
            id: ToolchainId,
            root: &AbsoluteSystemPath,
            scope_names: &[&str],
            full_packages: Vec<DiscoveredPackage>,
        ) -> Self {
            let scopes = scope_names
                .iter()
                .map(|&name| {
                    DiscoveredPackageScope::new(
                        Some(name.to_string()),
                        root.join_components(&["native", name, "manifest"]),
                    )
                })
                .collect();
            Self {
                id,
                root: root.to_owned(),
                scopes,
                full_packages,
                inventory_calls: Arc::new(AtomicUsize::new(0)),
                full_calls: Arc::new(AtomicUsize::new(0)),
                prefetch_calls: Arc::new(AtomicUsize::new(0)),
                inventory_fails: false,
            }
        }

        fn native_package(root: &AbsoluteSystemPath, name: &str) -> DiscoveredPackage {
            DiscoveredPackage::package(
                Some(name.to_string()),
                root.join_components(&["native", name, "manifest"]),
            )
            .with_native_relationships(Vec::new())
            .with_native_tasks(vec![
                turborepo_repository::native_tasks::NativeTask::command_task(
                    format!("{name}-check"),
                    format!("{name} check"),
                    turborepo_repository::native_tasks::NativeCommandProgram::Tool(
                        "native".to_string(),
                    ),
                    turborepo_repository::native_tasks::NativeCommandArguments::new(vec![
                        "check".to_string(),
                    ]),
                    None,
                    turborepo_repository::native_tasks::WorkingDirectoryPolicy::PackageDirectory,
                ),
            ])
        }
    }

    impl RepositoryContributor for LazyContributor {
        fn id(&self) -> ToolchainId {
            self.id.clone()
        }

        fn discover_packages(
            &self,
        ) -> Result<
            turborepo_repository::toolchain::DiscoveredPackages,
            turborepo_repository::toolchain::Error,
        > {
            self.full_calls.fetch_add(1, Ordering::SeqCst);
            let packages = self.full_packages.clone();
            let root = self.root.clone();
            {
                Ok(DiscoveredPackages::new(
                    packages,
                    vec![WorkspaceRoot::new("lazy", root)],
                ))
            }
        }

        fn prefetch_packages(&self) {
            self.prefetch_calls.fetch_add(1, Ordering::SeqCst);
        }

        fn discover_package_scopes(
            &self,
        ) -> Result<
            turborepo_repository::toolchain::DiscoveredPackageScopes,
            turborepo_repository::toolchain::Error,
        > {
            self.inventory_calls.fetch_add(1, Ordering::SeqCst);
            let scopes = self.scopes.clone();
            let root = self.root.clone();
            let fails = self.inventory_fails;
            {
                if fails {
                    return Err(turborepo_repository::toolchain::Error::Failed(
                        format!("malformed native manifest: {}", self.id).into(),
                    ));
                }
                Ok(DiscoveredPackageScopes::new(
                    scopes,
                    vec![WorkspaceRoot::new("lazy", root)],
                ))
            }
        }
    }

    struct TestBootstrap {
        contributor: Arc<LazyContributor>,
        recognizes_root: bool,
        external_dependencies: Arc<AtomicBool>,
        factory_calls: Arc<AtomicUsize>,
    }

    impl turborepo_repository::bootstrap::ToolchainBootstrap for TestBootstrap {
        fn id(&self) -> ToolchainId {
            self.contributor.id()
        }

        fn probe(
            &self,
            root: &AbsoluteSystemPath,
        ) -> Result<
            Option<turborepo_repository::bootstrap::BootstrapWorkspace>,
            turborepo_repository::bootstrap::BootstrapError,
        > {
            Ok(self.recognizes_root.then(|| {
                turborepo_repository::bootstrap::BootstrapWorkspace::new(
                    root.to_owned(),
                    root.join_component("native-root"),
                    self.contributor.clone(),
                )
            }))
        }

        fn contributor(
            &self,
            _root: &AbsoluteSystemPath,
            options: ContributorOptions,
        ) -> Option<Arc<dyn RepositoryContributor>> {
            self.factory_calls.fetch_add(1, Ordering::SeqCst);
            self.external_dependencies
                .store(options.resolve_external_dependencies, Ordering::SeqCst);
            Some(self.contributor.clone())
        }
    }

    #[tokio::test]
    async fn bootstrap_registry_only_registers_applicable_roots_with_final_options() {
        let temp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(temp.path()).unwrap();
        for recognizes_root in [false, true] {
            let contributor = Arc::new(LazyContributor::new(
                ToolchainId::new("custom-bootstrap"),
                root,
                &["native-pkg"],
                vec![LazyContributor::native_package(root, "native-pkg")],
            ));
            let external_dependencies = Arc::new(AtomicBool::new(true));
            let factory_calls = Arc::new(AtomicUsize::new(0));
            let registry = Registry::default().with_adapter(Arc::new(TestBootstrap {
                contributor: contributor.clone(),
                recognizes_root,
                external_dependencies: external_dependencies.clone(),
                factory_calls: factory_calls.clone(),
            }));
            let lazy = turborepo_javascript::graph_builder_optional(root, None)
                .with_bootstrap_registry(&registry)
                // This must work even when set after registry registration.
                .without_external_dependencies()
                .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
                .build_lazy()
                .await
                .unwrap();
            assert_eq!(
                factory_calls.load(Ordering::SeqCst),
                usize::from(recognizes_root)
            );
            assert_eq!(
                contributor.inventory_calls.load(Ordering::SeqCst),
                usize::from(recognizes_root)
            );
            assert_eq!(contributor.full_calls.load(Ordering::SeqCst), 0);
            assert_eq!(lazy.graph().has_unloaded_scopes(), recognizes_root);
            if recognizes_root {
                assert!(!external_dependencies.load(Ordering::SeqCst));
            }
        }
    }

    struct FailingBootstrap;

    impl turborepo_repository::bootstrap::ToolchainBootstrap for FailingBootstrap {
        fn id(&self) -> ToolchainId {
            ToolchainId::RUST
        }

        fn probe(
            &self,
            root: &AbsoluteSystemPath,
        ) -> Result<
            Option<turborepo_repository::bootstrap::BootstrapWorkspace>,
            turborepo_repository::bootstrap::BootstrapError,
        > {
            let path = root.join_component("Cargo.toml");
            if path.exists() {
                return Err(turborepo_repository::bootstrap::BootstrapError::new(
                    self.id(),
                    path,
                    std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "malformed native root manifest",
                    ),
                ));
            }
            Ok(None)
        }
    }

    #[tokio::test]
    async fn bootstrap_registry_preserves_probe_errors_in_eager_and_lazy_builds() {
        let temp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(temp.path()).unwrap();
        let path = root.join_component("Cargo.toml");
        path.create_with_contents("[workspace").unwrap();
        let registry = Registry::default().with_adapter(Arc::new(FailingBootstrap));
        let builder = || {
            turborepo_javascript::graph_builder_optional(root, None)
                .with_bootstrap_registry(&registry)
        };
        for error in [
            builder().build().await.err().unwrap(),
            builder().build_lazy().await.err().unwrap(),
        ] {
            let Error::Bootstrap(error) = error else {
                panic!("expected bootstrap error, got {error}");
            };
            assert_eq!(error.toolchain, ToolchainId::RUST);
            assert_eq!(error.path, path);
        }
    }

    #[tokio::test]
    async fn single_package_mode_does_not_discard_registered_native_contributors() {
        let temp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(temp.path()).unwrap();
        let id = ToolchainId::new("native");
        let contributor = Arc::new(LazyContributor::new(
            id.clone(),
            root,
            &["native-pkg"],
            vec![LazyContributor::native_package(root, "native-pkg")],
        ));
        let builder = || {
            turborepo_javascript::graph_builder_optional(root, None)
                .with_single_package_mode(true)
                .with_contributor(contributor.clone())
        };
        let graph = builder().build().await.unwrap();
        let native = PackageName::from("native-pkg");
        assert_eq!(graph.package_toolchain(&native), Some(&id));
        assert!(!graph.has_unloaded_scopes());
        let (graph, mut plan) = builder().build_lazy().await.unwrap().into_parts();
        assert_eq!(graph.unloaded_scope_owner(&native), Some(&id));
        assert_eq!(contributor.inventory_calls.load(Ordering::SeqCst), 1);
        assert_eq!(contributor.full_calls.load(Ordering::SeqCst), 1);
        let graph = plan.load(&HashSet::from([id.clone()])).await.unwrap();
        assert_eq!(graph.package_toolchain(&native), Some(&id));
        assert!(!graph.has_unloaded_scopes());
        assert_eq!(contributor.full_calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn shared_names_survive_partial_and_full_loading() {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();
        let mut builder = turborepo_javascript::graph_builder(&root, PackageJson::default())
            .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()));
        let owners = [ToolchainId::GO, ToolchainId::PYTHON, ToolchainId::RUST];
        for id in &owners {
            let dir = root.join_components(&[id.as_str()]);
            builder = builder.with_contributor(Arc::new(LazyContributor::new(
                id.clone(),
                &dir,
                &["vercel-blob"],
                vec![LazyContributor::native_package(&dir, "vercel-blob")],
            )));
        }
        let (mut graph, mut plan) = builder.build_lazy().await.unwrap().into_parts();
        for id in &owners {
            let name = PackageName::from(format!("{id}:vercel-blob"));
            assert_eq!(graph.unloaded_scope_owner(&name), Some(id));
            graph = Arc::new(plan.load(&HashSet::from([id.clone()])).await.unwrap());
            assert!(
                graph
                    .package_task_context(&name)
                    .unwrap()
                    .native_tasks()
                    .registers("vercel-blob-check")
            );
        }
        assert!(!graph.has_unloaded_scopes());
    }

    #[tokio::test]
    async fn lazy_build_inventories_scopes_without_full_discovery() {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();
        let contributor = LazyContributor::new(
            ToolchainId::new("lazy-native"),
            &root,
            &["native-pkg"],
            vec![LazyContributor::native_package(&root, "native-pkg")],
        );
        let (inventory_calls, full_calls) = (
            contributor.inventory_calls.clone(),
            contributor.full_calls.clone(),
        );

        let lazy = turborepo_javascript::graph_builder(&root, PackageJson::default())
            .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
            .with_contributor(Arc::new(contributor))
            .build_lazy()
            .await
            .unwrap();
        let graph = lazy.graph();

        assert_eq!(
            full_calls.load(Ordering::SeqCst),
            0,
            "an inventory-only graph never invokes full native discovery"
        );
        assert_eq!(inventory_calls.load(Ordering::SeqCst), 1);
        // The inventory scope is an exact graph node: identity, directory,
        // and provenance are addressable, and it is marked as belonging to a
        // not-yet-loaded owner.
        let native = PackageName::from("native-pkg");
        assert_eq!(
            graph.unloaded_scope_owner(&native),
            Some(&ToolchainId::new("lazy-native"))
        );
        assert!(graph.has_unloaded_scopes());
        assert_eq!(
            graph.unloaded_owners(),
            BTreeSet::from([ToolchainId::new("lazy-native")])
        );
        assert_eq!(
            graph.package_toolchain(&native),
            Some(&ToolchainId::new("lazy-native"))
        );
    }

    #[tokio::test]
    async fn lazy_inventories_run_together_and_surface_the_first_error() {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();
        let mut contributors = Vec::new();
        for (id, fails) in [("first", true), ("second", false), ("third", false)] {
            let mut contributor = LazyContributor::new(
                ToolchainId::new(id),
                &root,
                &[id],
                vec![LazyContributor::native_package(&root, id)],
            );
            contributor.inventory_fails = fails;
            contributors.push(contributor);
        }
        let calls = contributors
            .iter()
            .map(|contributor| {
                (
                    contributor.inventory_calls.clone(),
                    contributor.prefetch_calls.clone(),
                )
            })
            .collect::<Vec<_>>();
        let mut builder = turborepo_javascript::graph_builder(&root, PackageJson::default())
            .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
            .with_contributor_prefetch(true);
        for contributor in contributors {
            builder = builder.with_contributor(Arc::new(contributor));
        }
        let error = builder.build_lazy().await.err().unwrap();
        assert!(error.to_string().contains("first"), "{error}");
        for (inventory_calls, prefetch_calls) in calls {
            assert_eq!(inventory_calls.load(Ordering::SeqCst), 1);
            assert_eq!(prefetch_calls.load(Ordering::SeqCst), 0);
        }
    }

    #[tokio::test]
    async fn lazy_prefetch_waits_for_a_successful_non_empty_inventory() {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();
        // (scope names, inventory fails, prefetch requested, expected prefetches)
        let cases: [(&[&str], bool, bool, usize); 4] = [
            (&["native-pkg"], false, true, 1),
            (&["native-pkg"], false, false, 0),
            // Static analysis found nothing to own: no toolchain subprocess.
            (&[], false, true, 0),
            // Static analysis rejected the workspace: no toolchain subprocess.
            (&["native-pkg"], true, true, 0),
        ];
        for (scope_names, inventory_fails, prefetch, expected) in cases {
            let mut contributor = LazyContributor::new(
                ToolchainId::new("lazy-native"),
                &root,
                scope_names,
                Vec::new(),
            );
            contributor.inventory_fails = inventory_fails;
            let (inventory_calls, prefetch_calls, full_calls) = (
                contributor.inventory_calls.clone(),
                contributor.prefetch_calls.clone(),
                contributor.full_calls.clone(),
            );
            let result = turborepo_javascript::graph_builder(&root, PackageJson::default())
                .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
                .with_contributor(Arc::new(contributor))
                .with_contributor_prefetch(prefetch)
                .build_lazy()
                .await;
            assert_eq!(result.is_err(), inventory_fails);
            assert_eq!(inventory_calls.load(Ordering::SeqCst), 1);
            assert_eq!(prefetch_calls.load(Ordering::SeqCst), expected);
            assert_eq!(full_calls.load(Ordering::SeqCst), 0);
        }
    }

    #[tokio::test]
    async fn lazy_load_replaces_inventory_with_authoritative_facts() {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();
        let contributor = LazyContributor::new(
            ToolchainId::new("lazy-native"),
            &root,
            &["native-pkg"],
            vec![LazyContributor::native_package(&root, "native-pkg")],
        );
        let full_calls = contributor.full_calls.clone();

        let (graph, mut plan) = turborepo_javascript::graph_builder(&root, PackageJson::default())
            .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
            .with_contributor(Arc::new(contributor))
            .build_lazy()
            .await
            .unwrap()
            .into_parts();
        // The inventory graph marks the scope as belonging to a
        // not-yet-loaded owner; loading replaces that marking below.
        assert_eq!(
            graph.unloaded_scope_owner(&PackageName::from("native-pkg")),
            Some(&ToolchainId::new("lazy-native"))
        );
        assert!(
            !plan
                .loaded_owners()
                .contains(&ToolchainId::new("lazy-native"))
        );

        let owners = std::iter::once(ToolchainId::new("lazy-native")).collect();
        let graph = Arc::new(plan.load(&owners).await.unwrap());
        assert_eq!(full_calls.load(Ordering::SeqCst), 1);
        assert!(
            plan.loaded_owners()
                .contains(&ToolchainId::new("lazy-native"))
        );

        // The loaded scope is authoritative: no longer inventory-only, with
        // its native task catalogue present.
        let native = PackageName::from("native-pkg");
        assert_eq!(graph.unloaded_scope_owner(&native), None);
        assert!(!graph.has_unloaded_scopes());
        assert!(
            graph
                .package_task_context(&native)
                .is_some_and(|context| context.native_tasks().registers("native-pkg-check"))
        );
    }

    struct MockDiscovery;
    impl PackageDiscovery for MockDiscovery {
        fn discover_packages(&self) -> turborepo_repository::discovery::DiscoveryFuture<'_> {
            Box::pin(async {
                Ok(turborepo_repository::discovery::DiscoveryResponse {
                    package_manager: turborepo_repository::package_manager::JsPackageManager::npm(),
                    workspaces: vec![],
                })
            })
        }

        fn discover_packages_blocking(
            &self,
        ) -> turborepo_repository::discovery::DiscoveryFuture<'_> {
            self.discover_packages()
        }
    }

    #[tokio::test]
    async fn lazy_inventory_preserves_package_json_contract_classification() {
        for declares_package_json in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let root = AbsoluteSystemPathBuf::try_from(temp.path()).unwrap();
            let root_json = PackageJson::from_value(serde_json::json!({
                "name": "root",
                "dependencies": { "bridge": "workspace:*" }
            }))
            .unwrap();
            let manifest = root.join_components(&["packages", "bridge", "package.json"]);
            let mut bridge = DiscoveredPackage::package(Some("bridge".to_string()), manifest);
            if declares_package_json {
                bridge = bridge.with_task_contract(
                    turborepo_repository::task_contracts::ScopeTaskContract::empty()
                        .with_package_json_scope(),
                );
            }
            let contributor = Arc::new(PackageContributor {
                id: ToolchainId::new("contract-inventory"),
                root: root.clone(),
                packages: vec![bridge],
            });
            let owner = ToolchainId::new("contract-inventory");
            let builder = || {
                turborepo_javascript::graph_builder(&root, root_json.clone())
                    .with_package_discovery(MockDiscovery)
                    .with_package_jsons(Some(HashMap::new()))
                    .with_contributor(contributor.clone())
                    .without_external_dependencies()
            };
            let snapshot = |graph: &PackageGraph| {
                let members = graph
                    .repository_knowledge()
                    .package_json_packages()
                    .map(|(identity, _)| identity.to_string())
                    .collect::<Vec<_>>();
                let mut root_closure = graph
                    .transitive_closure(Some(&PackageNode::Workspace(PackageName::Root)))
                    .into_iter()
                    .map(|node| format!("{node:?}"))
                    .collect::<Vec<_>>();
                root_closure.sort();
                (members, root_closure)
            };

            let eager = builder().build().await.unwrap();
            let eager_snapshot = snapshot(&eager);
            assert_eq!(
                eager_snapshot.0.iter().any(|member| member == "bridge"),
                declares_package_json
            );
            assert_eq!(
                eager_snapshot.1.iter().any(|node| node.contains("bridge")),
                declares_package_json
            );

            let (inventory, mut plan) = builder().build_lazy().await.unwrap().into_parts();
            let inventory_snapshot = snapshot(&inventory);
            assert_eq!(
                inventory_snapshot, eager_snapshot,
                "lazy inventory must agree with eager discovery"
            );
            let loaded = plan.load(&HashSet::from([owner])).await.unwrap();
            assert_eq!(
                snapshot(&loaded),
                eager_snapshot,
                "loading the owner must not change membership or dependency edges"
            );
        }
    }

    #[tokio::test]
    async fn lazy_load_is_monotone() {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();
        let contributor = LazyContributor::new(
            ToolchainId::new("lazy-native"),
            &root,
            &["native-pkg"],
            vec![LazyContributor::native_package(&root, "native-pkg")],
        );
        let full_calls = contributor.full_calls.clone();

        let (_graph, mut plan) = turborepo_javascript::graph_builder(&root, PackageJson::default())
            .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
            .with_contributor(Arc::new(contributor))
            .build_lazy()
            .await
            .unwrap()
            .into_parts();

        let owners = std::iter::once(ToolchainId::new("lazy-native")).collect();
        let _ = plan.load(&owners).await.unwrap();
        let _ = plan.load(&owners).await.unwrap();
        assert_eq!(
            full_calls.load(Ordering::SeqCst),
            1,
            "loading an already-loaded owner never rediscovers it"
        );
    }

    #[tokio::test]
    async fn custom_toolchain_relationships_come_only_from_native_observations() {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();
        let declared = custom_package(&root, "declared-app").with_native_relationships(vec![
            Relationship::internal("custom-lib", DependencyKind::Production),
        ]);
        let undeclared = custom_package(&root, "undeclared-app");
        let library = custom_package(&root, "custom-lib");
        let toolchain = PackageContributor {
            id: ToolchainId::new("custom-relationships"),
            root: root.clone(),
            packages: vec![declared, undeclared, library],
        };

        let graph = turborepo_javascript::graph_builder(&root, PackageJson::default())
            .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
            .with_contributor(Arc::new(toolchain))
            .build()
            .await
            .unwrap();

        let undeclared_dependencies = graph
            .immediate_dependencies(&PackageNode::Workspace(PackageName::from("undeclared-app")))
            .unwrap();
        assert_eq!(undeclared_dependencies.len(), 1);
        assert!(undeclared_dependencies.contains(&PackageNode::Root));
        assert!(
            graph
                .relationship_knowledge()
                .groups()
                .iter()
                .find(|group| group.source() == "undeclared-app")
                .unwrap()
                .relationships()
                .is_empty(),
            "a scope's edges come only from its own native observations"
        );
        assert!(
            graph
                .immediate_dependencies(&PackageNode::Workspace(PackageName::from("declared-app")))
                .unwrap()
                .contains(&PackageNode::Workspace(PackageName::from("custom-lib")))
        );
        let custom_context = graph
            .package_task_context(&PackageName::from("undeclared-app"))
            .unwrap();
        let custom_contract = custom_context.task_contract();
        assert_eq!(custom_contract.toolchain(), None);
        assert_eq!(
            custom_contract.command_map_argv(&[("javascript".into(), vec!["node".into()])]),
            None
        );
    }

    #[tokio::test]
    async fn javascript_relationships_target_the_qualified_shared_name() {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();
        let package_jsons = HashMap::from([
            (
                root.join_components(&["packages", "app", "package.json"]),
                PackageJson {
                    name: Some(Spanned::new("app".into())),
                    dependencies: Some(
                        [("shared".to_string(), "workspace:*".to_string())]
                            .into_iter()
                            .collect(),
                    ),
                    ..Default::default()
                },
            ),
            (
                root.join_components(&["packages", "shared", "package.json"]),
                PackageJson {
                    name: Some(Spanned::new("shared".into())),
                    version: Some("1.0.0".to_string()),
                    ..Default::default()
                },
            ),
        ]);
        let native = PackageContributor {
            id: ToolchainId::new("native-shared"),
            root: root.clone(),
            packages: vec![custom_package(&root, "shared").with_native_relationships(Vec::new())],
        };

        let graph = turborepo_javascript::graph_builder(
            &root,
            PackageJson {
                name: Some(Spanned::new("root".into())),
                ..Default::default()
            },
        )
        .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
        .with_package_jsons(Some(package_jsons))
        .with_contributor(Arc::new(native))
        .build()
        .await
        .unwrap();

        assert!(
            graph
                .immediate_dependencies(&PackageNode::Workspace(PackageName::from("app")))
                .unwrap()
                .contains(&PackageNode::Workspace(PackageName::from(
                    "javascript:shared"
                ))),
            "a JavaScript workspace dependency resolves to the JavaScript identity"
        );
    }

    #[tokio::test]
    async fn lockfile_linked_workspaces_stay_internal_relationships() {
        #[derive(Debug)]
        struct LinkedLockfile;
        impl Lockfile for LinkedLockfile {
            fn resolve_package(
                &self,
                _workspace_path: &str,
                _name: &str,
                _version: &str,
            ) -> Result<Option<turborepo_lockfiles::Package>, turborepo_lockfiles::Error>
            {
                Ok(None)
            }

            fn all_dependencies(
                &self,
                _key: &str,
            ) -> Result<
                Option<std::borrow::Cow<'_, BTreeMap<String, String>>>,
                turborepo_lockfiles::Error,
            > {
                Ok(None)
            }

            fn subgraph(
                &self,
                _workspace_packages: &[String],
                _packages: &[String],
            ) -> Result<Box<dyn Lockfile>, turborepo_lockfiles::Error> {
                unreachable!("lockfile pruning is not part of graph construction")
            }

            fn encode(&self) -> Result<Vec<u8>, turborepo_lockfiles::Error> {
                unreachable!("lockfile encoding is not part of graph construction")
            }

            fn global_change(&self, _other: &dyn Lockfile) -> bool {
                false
            }

            fn turbo_version(&self) -> Option<String> {
                None
            }

            fn workspace_linked_workspaces(
                &self,
                workspace_path: &str,
            ) -> Result<Vec<turborepo_lockfiles::LinkedWorkspace>, turborepo_lockfiles::Error>
            {
                if workspace_path != "packages/app" {
                    return Ok(Vec::new());
                }
                Ok(vec![turborepo_lockfiles::LinkedWorkspace {
                    path: "packages/lib".to_string(),
                    dev_only: false,
                }])
            }
        }

        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();
        let package_jsons = HashMap::from([
            (
                root.join_components(&["packages", "app", "package.json"]),
                PackageJson {
                    name: Some(Spanned::new("app".into())),
                    version: Some("1.0.0".to_string()),
                    ..Default::default()
                },
            ),
            (
                root.join_components(&["packages", "lib", "package.json"]),
                PackageJson {
                    name: Some(Spanned::new("lib".into())),
                    version: Some("1.0.0".to_string()),
                    ..Default::default()
                },
            ),
        ]);

        let graph = turborepo_javascript::graph_builder(
            &root,
            PackageJson {
                name: Some(Spanned::new("root".into())),
                ..Default::default()
            },
        )
        .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
        .with_package_jsons(Some(package_jsons))
        .with_lockfile(Some(Box::new(LinkedLockfile)))
        .build()
        .await
        .unwrap();

        assert!(
            graph
                .immediate_dependencies(&PackageNode::Workspace(PackageName::from("app")))
                .unwrap()
                .contains(&PackageNode::Workspace(PackageName::from("lib")))
        );
        assert!(graph.relationship_knowledge().groups().iter().any(|group| {
            group.source() == "app"
                && group.relationships().iter().any(|relationship| {
                    relationship.kind() == DependencyKind::Production
                        && relationship.target() == &RelationshipTarget::Internal("lib".to_string())
                })
        }));
    }

    #[tokio::test]
    async fn reserved_root_identity_is_rejected_in_pure_native_and_mixed_repositories() {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();
        for mixed in [false, true] {
            let toolchain = PackageContributor {
                id: ToolchainId::new("reserved-root"),
                root: root.clone(),
                packages: vec![custom_package(&root, "//").with_native_relationships(Vec::new())],
            };
            let result = turborepo_javascript::graph_builder_optional(
                &root,
                mixed.then(PackageJson::default),
            )
            .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
            .with_contributor(Arc::new(toolchain))
            .build()
            .await;

            assert!(matches!(result, Err(Error::ReservedRootIdentity { .. })));
        }
    }

    #[tokio::test]
    async fn javascript_packages_have_canonical_identities_paths_and_root_scope() {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();

        for root_name in [Some("named-root"), None] {
            let package_jsons = HashMap::from([
                (
                    root.join_components(&["apps", "app", "package.json"]),
                    PackageJson {
                        name: Some(
                            Spanned::new("app".to_string())
                                .with_range(9..14)
                                .with_text(r#"{"name": "app"}"#)
                                .with_path("apps/app/package.json".into()),
                        ),
                        ..Default::default()
                    },
                ),
                (
                    root.join_components(&["packages", "group", "nested", "package.json"]),
                    PackageJson {
                        name: Some(Spanned::new("@scope/nested".into())),
                        ..Default::default()
                    },
                ),
                (
                    root.join_components(&["packages", "unnamed", "package.json"]),
                    PackageJson::default(),
                ),
            ]);
            let root_package_json = PackageJson {
                name: root_name.map(|name| Spanned::new(name.to_string())),
                ..Default::default()
            };

            let graph = turborepo_javascript::graph_builder(&root, root_package_json)
                .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
                .with_package_jsons(Some(package_jsons))
                .build()
                .await
                .unwrap();

            let knowledge = graph.repository_knowledge();
            assert_eq!(knowledge.repository_root(), root.as_ref());
            let root_scope = knowledge
                .root_javascript_scope()
                .expect("a root package.json creates a JavaScript execution scope");
            assert_eq!(root_scope.user_facing_name(), root_name);
            assert_eq!(
                graph
                    .package_dir(&PackageName::Root)
                    .expect("root graph scope has a directory")
                    .to_unix()
                    .as_str(),
                ""
            );
            assert_eq!(
                root_scope.definition_path().to_unix().as_str(),
                "package.json"
            );
            assert_eq!(knowledge.packages().count(), 2);
            assert!(knowledge.scope("//").is_none());
            assert!(knowledge.scope("unnamed").is_none());
            assert_eq!(knowledge.aggregate_scopes().count(), 0);
            assert_ne!(
                PackageNode::Root,
                PackageNode::Workspace(PackageName::Root),
                "the graph sentinel and root execution scope node are distinct"
            );
            assert_eq!(graph.root_javascript_scope_name(), Some(root_name));
            let sentinel = graph
                .node_view(&PackageNode::Root)
                .expect("the graph sentinel is always present");
            assert_eq!(sentinel.kind(), PackageGraphNodeKind::GraphSentinel);
            assert_eq!(sentinel.directory(), None);
            assert_eq!(sentinel.definition_path(), None);
            assert_eq!(sentinel.toolchain(), None);

            let root_view = graph
                .node_view(&PackageNode::Workspace(PackageName::Root))
                .expect("a package.json contributes the root JavaScript scope");
            assert_eq!(root_view.kind(), PackageGraphNodeKind::RootJavaScript);
            assert_eq!(
                root_view.directory(),
                Some(knowledge.repository_directory())
            );
            assert_eq!(
                root_view
                    .definition_path()
                    .map(|path| path.to_unix().to_string()),
                Some("package.json".to_string())
            );
            assert_eq!(root_view.toolchain(), Some(&ToolchainId::JAVASCRIPT));

            let app_view = graph
                .node_view(&PackageNode::Workspace(PackageName::from("app")))
                .expect("the real package has an authoritative view");
            assert_eq!(app_view.kind(), PackageGraphNodeKind::Package);
            assert_eq!(
                app_view.directory().map(|path| path.to_unix().to_string()),
                Some("apps/app".to_string())
            );
            assert_eq!(
                app_view
                    .definition_path()
                    .map(|path| path.to_unix().to_string()),
                Some("apps/app/package.json".to_string())
            );
            assert_eq!(app_view.toolchain(), Some(&ToolchainId::JAVASCRIPT));
            let app_contract = graph
                .package_task_context(&PackageName::from("app"))
                .unwrap()
                .task_contract()
                .clone();
            assert_eq!(app_contract.toolchain(), Some(&ToolchainId::JAVASCRIPT));
            assert_eq!(
                app_contract.command_map_argv(&[("javascript".into(), vec!["node".into()])]),
                Some(vec!["node".into()])
            );
            let app_name_source = app_view
                .name_source()
                .expect("the authored JavaScript name retains diagnostic provenance");
            assert_eq!(app_name_source.range, Some(9..14));
            assert_eq!(app_name_source.text.as_deref(), Some(r#"{"name": "app"}"#));
            assert_eq!(
                app_name_source.path.as_deref(),
                Some("apps/app/package.json")
            );
            assert_eq!(graph.node_views().count(), 4);

            let mut packages = graph
                .package_task_contexts()
                .map(|context| {
                    let definition = graph
                        .package_definition_path(context.package())
                        .map(|path| path.to_unix().to_string());
                    (
                        context.package().as_str().to_string(),
                        context.directory().to_unix().to_string(),
                        definition,
                    )
                })
                .collect::<Vec<_>>();
            packages.sort();

            assert_eq!(
                packages,
                vec![
                    (
                        "//".to_string(),
                        "".to_string(),
                        Some("package.json".to_string()),
                    ),
                    (
                        "@scope/nested".to_string(),
                        "packages/group/nested".to_string(),
                        Some("packages/group/nested/package.json".to_string()),
                    ),
                    (
                        "app".to_string(),
                        "apps/app".to_string(),
                        Some("apps/app/package.json".to_string()),
                    ),
                ]
            );
        }
    }

    #[tokio::test]
    async fn single_package_mode_exposes_only_the_canonical_root_scope() {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();
        let graph = turborepo_javascript::graph_builder(
            &root,
            PackageJson {
                name: Some(Spanned::new("user-facing-root-name".into())),
                dependencies: Some(
                    [("prod".to_string(), "1".to_string())]
                        .into_iter()
                        .collect(),
                ),
                optional_dependencies: Some(
                    [("optional".to_string(), "1".to_string())]
                        .into_iter()
                        .collect(),
                ),
                dev_dependencies: Some(
                    [("dev".to_string(), "1".to_string())].into_iter().collect(),
                ),
                peer_dependencies: Some(
                    [("peer".to_string(), "1".to_string())]
                        .into_iter()
                        .collect(),
                ),
                ..Default::default()
            },
        )
        .with_single_package_mode(true)
        .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
        .build()
        .await
        .unwrap();

        let retained_generation = graph.repository_knowledge();
        assert!(std::ptr::eq(
            retained_generation,
            graph.repository_knowledge()
        ));
        assert_eq!(
            retained_generation
                .root_javascript_scope()
                .expect("single-package mode retains the root execution scope")
                .user_facing_name(),
            Some("user-facing-root-name")
        );
        assert_eq!(retained_generation.packages().count(), 0);
        assert_eq!(
            graph.external_resolution_fallback_inputs(),
            Some(vec![root.join_component("package.json")]),
            "single-package mode must preserve package.json as a global hash input"
        );

        let contexts = graph.package_task_contexts().collect::<Vec<_>>();
        assert_eq!(contexts.len(), 1);
        assert_eq!(contexts[0].package(), &PackageName::Root);
        assert_eq!(
            contexts[0]
                .external_declarations()
                .iter()
                .map(|declaration| (declaration.declaration_name(), declaration.kind()))
                .collect::<Vec<_>>(),
            vec![
                ("prod", DependencyKind::Production),
                ("optional", DependencyKind::Optional),
                ("dev", DependencyKind::Development),
                ("peer", DependencyKind::Peer { optional: false }),
            ]
        );
        assert_eq!(
            graph
                .package_dir(&PackageName::Root)
                .unwrap()
                .to_unix()
                .to_string(),
            ""
        );
        assert_eq!(
            graph.package_definition_path(&PackageName::Root),
            Some(AnchoredSystemPath::new("package.json").unwrap())
        );
    }

    // Regression test: relationship projection must produce correct graph
    // edges and external declaration views regardless of iteration order or
    // parallelism. This captures edges and declaration projections so any
    // refactor of the collection phase (e.g. rayon parallelization) is safe.
    #[tokio::test]
    async fn test_connect_internal_dependencies_produces_correct_edges() {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();

        let mut package_jsons = HashMap::new();
        // "web" depends on "ui" (workspace:*) and "react" (external)
        package_jsons.insert(
            root.join_components(&["apps", "web", "package.json"]),
            PackageJson {
                name: Some(Spanned::new("web".into())),
                version: Some("1.0.0".to_string()),
                dependencies: Some(
                    [
                        ("ui".to_string(), "workspace:*".to_string()),
                        ("react".to_string(), "^18.0.0".to_string()),
                    ]
                    .into_iter()
                    .collect(),
                ),
                ..Default::default()
            },
        );
        // "api" depends on "utils" (workspace:*) and "express" (external)
        package_jsons.insert(
            root.join_components(&["apps", "api", "package.json"]),
            PackageJson {
                name: Some(Spanned::new("api".into())),
                version: Some("1.0.0".to_string()),
                dependencies: Some(
                    [
                        ("utils".to_string(), "workspace:*".to_string()),
                        ("express".to_string(), "^4.0.0".to_string()),
                    ]
                    .into_iter()
                    .collect(),
                ),
                ..Default::default()
            },
        );
        // "ui" has no workspace deps, only "csstype" (external)
        package_jsons.insert(
            root.join_components(&["packages", "ui", "package.json"]),
            PackageJson {
                name: Some(Spanned::new("ui".into())),
                version: Some("1.0.0".to_string()),
                dependencies: Some(
                    [("csstype".to_string(), "^3.0.0".to_string())]
                        .into_iter()
                        .collect(),
                ),
                ..Default::default()
            },
        );
        // "utils" has no deps at all
        package_jsons.insert(
            root.join_components(&["packages", "utils", "package.json"]),
            PackageJson {
                name: Some(Spanned::new("utils".into())),
                version: Some("1.0.0".to_string()),
                ..Default::default()
            },
        );

        let graph = turborepo_javascript::graph_builder(
            &root,
            PackageJson {
                name: Some(Spanned::new("root".into())),
                ..Default::default()
            },
        )
        .with_single_package_mode(false)
        .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
        .with_package_jsons(Some(package_jsons))
        .build()
        .await
        .unwrap();

        let web_relationships = graph
            .relationship_knowledge()
            .groups()
            .iter()
            .find(|group| group.source() == "web")
            .unwrap()
            .relationships();
        assert!(web_relationships.iter().any(|relationship| {
            relationship.kind() == DependencyKind::Production
                && relationship.target() == &RelationshipTarget::Internal("ui".to_string())
        }));
        assert!(web_relationships.iter().any(|relationship| {
            relationship.target()
                == &RelationshipTarget::UnresolvedExternal {
                    name: "react".to_string(),
                    specifier: "^18.0.0".to_string(),
                }
        }));

        // Verify internal dependency edges via the package graph API
        let web_name = PackageName::from("web");
        let api_name = PackageName::from("api");
        let ui_name = PackageName::from("ui");
        let utils_name = PackageName::from("utils");

        // web -> ui (internal)
        let web_deps = graph
            .immediate_dependencies(&PackageNode::Workspace(web_name.clone()))
            .unwrap();
        assert!(
            web_deps.contains(&PackageNode::Workspace(ui_name.clone())),
            "web should depend on ui, got: {:?}",
            web_deps
        );
        let mut graph_ordering: Vec<_> = web_deps
            .iter()
            .filter_map(|node| match node {
                PackageNode::Workspace(name) => Some(name.clone()),
                PackageNode::Root => None,
            })
            .collect();
        graph_ordering.sort();
        let projected_ordering: Vec<_> = graph
            .ordering_relationships()
            .direct_dependencies(&web_name)
            .expect("web is authoritative")
            .cloned()
            .collect();
        assert_eq!(projected_ordering, graph_ordering);

        let mut graph_dependencies: Vec<_> = graph
            .dependencies(&PackageNode::Workspace(web_name.clone()))
            .into_iter()
            .filter_map(|node| match node {
                PackageNode::Workspace(name) if name != &web_name => Some(name.clone()),
                PackageNode::Root | PackageNode::Workspace(_) => None,
            })
            .collect();
        graph_dependencies.sort();
        assert_eq!(
            graph
                .filtering_relationships()
                .transitive_dependencies(&web_name),
            Ok(graph_dependencies.clone())
        );
        assert_eq!(
            graph.hash_relationships().dependency_inputs(&web_name),
            Ok(graph_dependencies)
        );

        let mut graph_dependents: Vec<_> = graph
            .ancestors(&PackageNode::Workspace(ui_name.clone()))
            .into_iter()
            .filter_map(|node| match node {
                PackageNode::Workspace(name) if name != &ui_name => Some(name.clone()),
                PackageNode::Root | PackageNode::Workspace(_) => None,
            })
            .collect();
        graph_dependents.sort();
        assert_eq!(
            graph
                .filtering_relationships()
                .transitive_dependents(&ui_name),
            Ok(graph_dependents.clone())
        );
        graph_dependents.push(ui_name.clone());
        graph_dependents.sort();
        assert_eq!(
            graph
                .affected_relationships()
                .affected_by(std::slice::from_ref(&ui_name)),
            Ok(graph_dependents)
        );

        // api -> utils (internal)
        let api_deps = graph
            .immediate_dependencies(&PackageNode::Workspace(api_name.clone()))
            .unwrap();
        assert!(
            api_deps.contains(&PackageNode::Workspace(utils_name.clone())),
            "api should depend on utils, got: {:?}",
            api_deps
        );

        // ui has no internal deps -> should connect to root
        let ui_deps = graph
            .immediate_dependencies(&PackageNode::Workspace(ui_name.clone()))
            .unwrap();
        assert!(
            ui_deps.contains(&PackageNode::Root),
            "ui should depend on root (no internal deps), got: {:?}",
            ui_deps
        );

        // utils has no internal deps -> should connect to root
        let utils_deps = graph
            .immediate_dependencies(&PackageNode::Workspace(utils_name.clone()))
            .unwrap();
        assert!(
            utils_deps.contains(&PackageNode::Root),
            "utils should depend on root (no internal deps), got: {:?}",
            utils_deps
        );

        // Verify external deps are recorded correctly
        let web_ext: std::collections::BTreeMap<_, _> = graph
            .external_declarations(&web_name)
            .iter()
            .map(|declaration| {
                (
                    declaration.package_name().to_string(),
                    declaration.specifier().to_string(),
                )
            })
            .collect();
        assert_eq!(web_ext.get("react").map(|v| v.as_str()), Some("^18.0.0"));
        assert!(
            !web_ext.contains_key("ui"),
            "ui should be internal, not external"
        );

        let api_ext: std::collections::BTreeMap<_, _> = graph
            .external_declarations(&api_name)
            .iter()
            .map(|declaration| {
                (
                    declaration.package_name().to_string(),
                    declaration.specifier().to_string(),
                )
            })
            .collect();
        assert_eq!(api_ext.get("express").map(|v| v.as_str()), Some("^4.0.0"));
        assert!(
            !api_ext.contains_key("utils"),
            "utils should be internal, not external"
        );

        let ui_ext: std::collections::BTreeMap<_, _> = graph
            .external_declarations(&ui_name)
            .iter()
            .map(|declaration| {
                (
                    declaration.package_name().to_string(),
                    declaration.specifier().to_string(),
                )
            })
            .collect();
        assert_eq!(ui_ext.get("csstype").map(|v| v.as_str()), Some("^3.0.0"));

        let utils_ext: std::collections::BTreeMap<_, _> = graph
            .external_declarations(&utils_name)
            .iter()
            .map(|declaration| {
                (
                    declaration.package_name().to_string(),
                    declaration.specifier().to_string(),
                )
            })
            .collect();
        assert!(
            utils_ext.is_empty(),
            "utils should have no external deps, got: {:?}",
            utils_ext
        );
    }

    #[tokio::test]
    async fn test_dev_dependency_edge_kind() {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();

        let graph = turborepo_javascript::graph_builder(
            &root,
            PackageJson {
                name: Some(Spanned::new("root".into())),
                ..Default::default()
            },
        )
        .with_single_package_mode(false)
        .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
        .with_package_jsons(Some({
            let mut package_jsons = HashMap::new();
            package_jsons.insert(
                root.join_components(&["apps", "web", "package.json"]),
                PackageJson {
                    name: Some(Spanned::new("web".into())),
                    version: Some("1.0.0".to_string()),
                    dependencies: Some(
                        [("lib".to_string(), "workspace:*".to_string())]
                            .into_iter()
                            .collect(),
                    ),
                    dev_dependencies: Some(
                        [("tooling".to_string(), "workspace:*".to_string())]
                            .into_iter()
                            .collect(),
                    ),
                    ..Default::default()
                },
            );
            package_jsons.insert(
                root.join_components(&["packages", "lib", "package.json"]),
                PackageJson {
                    name: Some(Spanned::new("lib".into())),
                    version: Some("1.0.0".to_string()),
                    ..Default::default()
                },
            );
            package_jsons.insert(
                root.join_components(&["packages", "tooling", "package.json"]),
                PackageJson {
                    name: Some(Spanned::new("tooling".into())),
                    version: Some("1.0.0".to_string()),
                    ..Default::default()
                },
            );
            package_jsons
        }))
        .build()
        .await
        .unwrap();

        let web = PackageNode::Workspace(PackageName::from("web"));
        let lib = PackageNode::Workspace(PackageName::from("lib"));
        let tooling = PackageNode::Workspace(PackageName::from("tooling"));

        assert_eq!(
            graph.dependency_kind(&web, &lib),
            Some(DependencyKind::Production)
        );
        assert_eq!(
            graph.dependency_kind(&web, &tooling),
            Some(DependencyKind::Development)
        );

        let web_closure = graph.production_transitive_closure([&web]);
        assert!(web_closure.contains(&web));
        assert!(web_closure.contains(&lib));
        assert!(!web_closure.contains(&tooling));
    }

    #[tokio::test]
    async fn test_duplicate_dependency_prefers_production_kind() {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();

        let graph = turborepo_javascript::graph_builder(
            &root,
            PackageJson {
                name: Some(Spanned::new("root".into())),
                ..Default::default()
            },
        )
        .with_single_package_mode(false)
        .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
        .with_package_jsons(Some({
            let mut package_jsons = HashMap::new();
            package_jsons.insert(
                root.join_components(&["apps", "web", "package.json"]),
                PackageJson {
                    name: Some(Spanned::new("web".into())),
                    version: Some("1.0.0".to_string()),
                    dependencies: Some(
                        [("shared".to_string(), "workspace:*".to_string())]
                            .into_iter()
                            .collect(),
                    ),
                    dev_dependencies: Some(
                        [("shared".to_string(), "workspace:*".to_string())]
                            .into_iter()
                            .collect(),
                    ),
                    peer_dependencies: Some(
                        [("shared".to_string(), "workspace:*".to_string())]
                            .into_iter()
                            .collect(),
                    ),
                    ..Default::default()
                },
            );
            package_jsons.insert(
                root.join_components(&["packages", "shared", "package.json"]),
                PackageJson {
                    name: Some(Spanned::new("shared".into())),
                    version: Some("1.0.0".to_string()),
                    ..Default::default()
                },
            );
            package_jsons
        }))
        .build()
        .await
        .unwrap();

        let web = PackageNode::Workspace(PackageName::from("web"));
        let shared = PackageNode::Workspace(PackageName::from("shared"));

        assert_eq!(
            graph.dependency_kind(&web, &shared),
            Some(DependencyKind::Production)
        );
        let retained_kinds: Vec<_> = graph
            .relationship_knowledge()
            .groups()
            .iter()
            .find(|group| group.source() == "web")
            .unwrap()
            .relationships()
            .iter()
            .filter(|relationship| relationship.declaration_name() == "shared")
            .map(Relationship::kind)
            .collect();
        assert_eq!(
            retained_kinds,
            [
                DependencyKind::Production,
                DependencyKind::Development,
                DependencyKind::Peer { optional: false },
            ]
        );
    }

    #[tokio::test]
    async fn test_peer_workspace_dep_does_not_override_concrete_external_dep() {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();

        let graph = turborepo_javascript::graph_builder(
            &root,
            PackageJson {
                name: Some(Spanned::new("root".into())),
                ..Default::default()
            },
        )
        .with_single_package_mode(false)
        .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
        .with_package_jsons(Some({
            let mut package_jsons = HashMap::new();
            package_jsons.insert(
                root.join_components(&["packages", "a", "package.json"]),
                PackageJson {
                    name: Some(Spanned::new("a".into())),
                    version: Some("1.0.0".to_string()),
                    dependencies: Some(
                        [("b".to_string(), "workspace:*".to_string())]
                            .into_iter()
                            .collect(),
                    ),
                    ..Default::default()
                },
            );
            package_jsons.insert(
                root.join_components(&["packages", "b", "package.json"]),
                PackageJson {
                    name: Some(Spanned::new("b".into())),
                    version: Some("1.0.0".to_string()),
                    dev_dependencies: Some(
                        [("buffer".to_string(), "npm:buffer@6.0.3".to_string())]
                            .into_iter()
                            .collect(),
                    ),
                    peer_dependencies: Some(
                        [("buffer".to_string(), "workspace:*".to_string())]
                            .into_iter()
                            .collect(),
                    ),
                    ..Default::default()
                },
            );
            package_jsons.insert(
                root.join_components(&["packages", "buffer", "package.json"]),
                PackageJson {
                    name: Some(Spanned::new("buffer".into())),
                    version: Some("6.0.3".to_string()),
                    ..Default::default()
                },
            );
            package_jsons
        }))
        .build()
        .await
        .unwrap();

        let b = PackageName::from("b");
        let buffer = PackageName::from("buffer");
        let b_deps = graph
            .immediate_dependencies(&PackageNode::Workspace(b.clone()))
            .unwrap();
        assert!(
            !b_deps.contains(&PackageNode::Workspace(buffer)),
            "peer workspace specifier should not create an internal edge when a concrete external \
             dependency exists, got: {:?}",
            b_deps
        );

        let b_external = {
            let decls: std::collections::BTreeMap<_, _> = graph
                .external_declarations(&b)
                .iter()
                .map(|d| (d.package_name().to_string(), d.specifier().to_string()))
                .collect();
            decls
        };
        assert_eq!(
            b_external.get("buffer").map(|v| v.as_str()),
            Some("npm:buffer@6.0.3")
        );
    }

    #[tokio::test]
    async fn test_pure_peer_workspace_dep_does_not_create_edge() {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();

        let graph = turborepo_javascript::graph_builder(
            &root,
            PackageJson {
                name: Some(Spanned::new("root".into())),
                ..Default::default()
            },
        )
        .with_single_package_mode(false)
        .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
        .with_package_jsons(Some({
            let mut package_jsons = HashMap::new();
            package_jsons.insert(
                root.join_components(&["packages", "a", "package.json"]),
                PackageJson {
                    name: Some(Spanned::new("a".into())),
                    version: Some("1.0.0".to_string()),
                    dependencies: Some(
                        [("b".to_string(), "workspace:*".to_string())]
                            .into_iter()
                            .collect(),
                    ),
                    ..Default::default()
                },
            );
            package_jsons.insert(
                root.join_components(&["packages", "b", "package.json"]),
                PackageJson {
                    name: Some(Spanned::new("b".into())),
                    version: Some("1.0.0".to_string()),
                    peer_dependencies: Some(
                        [("a".to_string(), "workspace:*".to_string())]
                            .into_iter()
                            .collect(),
                    ),
                    ..Default::default()
                },
            );
            package_jsons
        }))
        .build()
        .await
        .unwrap();

        let a = PackageName::from("a");
        let b = PackageName::from("b");

        let a_deps = graph
            .immediate_dependencies(&PackageNode::Workspace(a.clone()))
            .unwrap();
        assert!(
            a_deps.contains(&PackageNode::Workspace(b.clone())),
            "a should depend on b, got: {:?}",
            a_deps
        );

        let b_deps = graph
            .immediate_dependencies(&PackageNode::Workspace(b.clone()))
            .unwrap();
        assert!(
            !b_deps.contains(&PackageNode::Workspace(a)),
            "pure peer workspace specifier should not create an internal edge, got: {:?}",
            b_deps
        );

        assert!(
            graph.find_cycles().is_empty(),
            "package graph should be acyclic once the pure peer edge is dropped"
        );
    }

    #[tokio::test]
    async fn test_external_peer_dep_is_retained_as_peer_declaration() {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();

        let graph = turborepo_javascript::graph_builder(
            &root,
            PackageJson {
                name: Some(Spanned::new("root".into())),
                ..Default::default()
            },
        )
        .with_single_package_mode(false)
        .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
        .with_package_jsons(Some({
            let mut package_jsons = HashMap::new();
            package_jsons.insert(
                root.join_components(&["packages", "a", "package.json"]),
                PackageJson {
                    name: Some(Spanned::new("a".into())),
                    version: Some("1.0.0".to_string()),
                    peer_dependencies: Some(
                        [("react".to_string(), "*".to_string())]
                            .into_iter()
                            .collect(),
                    ),
                    ..Default::default()
                },
            );
            package_jsons
        }))
        .build()
        .await
        .unwrap();

        let a = PackageName::from("a");
        let declaration = graph
            .external_declarations(&a)
            .iter()
            .find(|declaration| declaration.package_name() == "react")
            .expect("external peer should remain available to declaration consumers");
        assert_eq!(declaration.kind(), DependencyKind::Peer { optional: false });
        let resolution_inputs = turborepo_javascript::external_dependencies(
            graph.repository_knowledge(),
            graph.relationship_knowledge(),
        );
        assert!(
            resolution_inputs
                .values()
                .all(|dependencies| !dependencies.contains_key("react")),
            "external peer dependency must not reach JavaScript resolution inputs, got: \
             {resolution_inputs:?}"
        );
    }

    #[tokio::test]
    async fn test_external_peers_preserve_optional_metadata() {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();

        let graph = turborepo_javascript::graph_builder(
            &root,
            PackageJson {
                name: Some(Spanned::new("root".into())),
                ..Default::default()
            },
        )
        .with_single_package_mode(false)
        .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
        .with_package_jsons(Some({
            let mut package_jsons = HashMap::new();
            package_jsons.insert(
                root.join_components(&["packages", "a", "package.json"]),
                PackageJson::from_value(serde_json::json!({
                    "name": "a",
                    "version": "1.0.0",
                    "peerDependencies": {
                        "react": "*",
                        "lodash": "*"
                    },
                    "peerDependenciesMeta": {
                        "react": { "optional": true }
                    }
                }))
                .unwrap(),
            );
            package_jsons
        }))
        .build()
        .await
        .unwrap();

        let a = PackageName::from("a");
        let peers: std::collections::BTreeMap<_, _> = graph
            .external_declarations(&a)
            .iter()
            .map(|declaration| (declaration.package_name(), declaration.kind()))
            .collect();
        assert_eq!(
            peers.get("react"),
            Some(&DependencyKind::Peer { optional: true })
        );
        assert_eq!(
            peers.get("lodash"),
            Some(&DependencyKind::Peer { optional: false })
        );
        let resolution_inputs = turborepo_javascript::external_dependencies(
            graph.repository_knowledge(),
            graph.relationship_knowledge(),
        );
        assert!(
            resolution_inputs.values().all(|dependencies| {
                !dependencies.contains_key("react") && !dependencies.contains_key("lodash")
            }),
            "peer dependencies must not reach JavaScript resolution inputs, got: \
             {resolution_inputs:?}"
        );
    }

    #[tokio::test]
    async fn test_peer_dependencies_do_not_create_internal_edges() {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();

        let graph = turborepo_javascript::graph_builder(
            &root,
            PackageJson {
                name: Some(Spanned::new("root".into())),
                ..Default::default()
            },
        )
        .with_single_package_mode(false)
        .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
        .with_package_jsons(Some({
            let mut package_jsons = HashMap::new();
            package_jsons.insert(
                root.join_components(&["packages", "app", "package.json"]),
                PackageJson {
                    name: Some(Spanned::new("app".into())),
                    version: Some("1.0.0".to_string()),
                    dependencies: Some(
                        [("lib".to_string(), "workspace:*".to_string())]
                            .into_iter()
                            .collect(),
                    ),
                    ..Default::default()
                },
            );
            package_jsons.insert(
                root.join_components(&["packages", "lib", "package.json"]),
                PackageJson {
                    name: Some(Spanned::new("lib".into())),
                    version: Some("1.0.0".to_string()),
                    peer_dependencies: Some(
                        [
                            ("app".to_string(), "workspace:*".to_string()),
                            ("react".to_string(), "*".to_string()),
                        ]
                        .into_iter()
                        .collect(),
                    ),
                    ..Default::default()
                },
            );
            package_jsons
        }))
        .build()
        .await
        .unwrap();

        let app = PackageNode::Workspace(PackageName::from("app"));
        let lib_name = PackageName::from("lib");
        let lib = PackageNode::Workspace(lib_name.clone());

        let lib_closure = graph.transitive_closure([&lib]);
        assert!(
            !lib_closure.contains(&app),
            "package graph closure for lib should exclude pure-peer workspace app, got: \
             {lib_closure:?}"
        );
        assert!(
            graph.transitive_closure([&app]).contains(&lib),
            "prune closure for app should include its regular dependency lib"
        );

        let react = graph
            .external_declarations(&lib_name)
            .iter()
            .find(|declaration| declaration.package_name() == "react")
            .expect("external peer should remain available to declaration consumers");
        assert_eq!(react.kind(), DependencyKind::Peer { optional: false });
        let resolution_inputs = turborepo_javascript::external_dependencies(
            graph.repository_knowledge(),
            graph.relationship_knowledge(),
        );
        assert!(
            resolution_inputs
                .values()
                .all(|dependencies| !dependencies.contains_key("react")),
            "external peer must not reach JavaScript resolution inputs, got: {resolution_inputs:?}"
        );
    }

    #[tokio::test]
    async fn test_duplicate_package_names() {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();
        let builder = turborepo_javascript::graph_builder(
            &root,
            PackageJson {
                name: Some(Spanned::new("root".into())),
                ..Default::default()
            },
        )
        .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
        .with_package_jsons(Some({
            let mut map = HashMap::new();
            map.insert(
                root.join_components(&["packages", "a", "package.json"]),
                PackageJson {
                    name: Some(Spanned::new("foo".into())),
                    ..Default::default()
                },
            );
            map.insert(
                root.join_components(&["packages", "b", "package.json"]),
                PackageJson {
                    name: Some(Spanned::new("foo".into())),
                    ..Default::default()
                },
            );
            map
        }));
        let error = builder.build().await.unwrap_err();
        let Error::DuplicateWorkspace {
            name,
            path,
            existing_path,
        } = error
        else {
            panic!("expected duplicate workspace error, got {error:?}");
        };
        let mut paths = [path.replace('\\', "/"), existing_path.replace('\\', "/")];
        paths.sort();

        assert_eq!(name, "foo");
        assert_eq!(
            paths,
            ["packages/a/package.json", "packages/b/package.json"]
        );
    }

    #[tokio::test]
    async fn package_definition_outside_repository_is_a_typed_error() {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();
        let outside = AbsoluteSystemPathBuf::new(if cfg!(windows) {
            r"C:\outside\package.json"
        } else {
            "/outside/package.json"
        })
        .unwrap();
        let result = turborepo_javascript::graph_builder(&root, PackageJson::default())
            .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
            .with_package_jsons(Some(HashMap::from([(
                outside.clone(),
                PackageJson {
                    name: Some(Spanned::new("escaped".into())),
                    ..Default::default()
                },
            )])))
            .build()
            .await;

        assert!(matches!(
            result,
            Err(Error::DefinitionOutsideRepository {
                path,
                repository_root,
            }) if path == outside && repository_root == root
        ));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn package_definition_escaping_through_symlink_is_a_typed_error() {
        let tempdir = tempfile::tempdir().unwrap();
        let repository = tempdir.path().join("repository");
        let outside = tempdir.path().join("outside");
        std::fs::create_dir_all(repository.join("packages")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("package.json"), "{}").unwrap();
        std::os::unix::fs::symlink(&outside, repository.join("packages/escaped")).unwrap();

        let root = AbsoluteSystemPathBuf::new(
            dunce::canonicalize(&repository)
                .unwrap()
                .to_string_lossy()
                .into_owned(),
        )
        .unwrap();
        let definition = root.join_components(&["packages", "escaped", "package.json"]);
        let result = turborepo_javascript::graph_builder(&root, PackageJson::default())
            .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
            .with_package_jsons(Some(HashMap::from([(
                definition.clone(),
                PackageJson {
                    name: Some(Spanned::new("escaped".into())),
                    ..Default::default()
                },
            )])))
            .build()
            .await;

        assert!(matches!(
            result,
            Err(Error::DefinitionOutsideRepository {
                path,
                repository_root,
            }) if path == definition && repository_root == root
        ));
    }

    #[tokio::test]
    async fn single_package_reports_javascript_and_registered_contributor_roots() {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();
        let graph = turborepo_javascript::graph_builder(&root, PackageJson::default())
            .with_package_manager(JsPackageManager::npm())
            .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
            .with_package_jsons(Some(HashMap::new()))
            .with_single_package_mode(true)
            .with_contributor(Arc::new(RootObservingContributor {
                id: ToolchainId::new("extra"),
                roots: vec![WorkspaceRoot::new("extra", root.clone())],
            }))
            .build()
            .await
            .unwrap();
        let roots = graph
            .repository_knowledge()
            .workspace_roots()
            .collect::<Vec<_>>();
        assert_eq!(roots.len(), 2);
        assert!(roots.iter().any(|root| root.kind() == "npm"));
        assert!(roots.iter().any(|root| root.kind() == "extra"));
    }

    #[tokio::test]
    async fn contributor_ids_are_unique() {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();
        let id = ToolchainId::new("duplicate");
        let result = turborepo_javascript::graph_builder(&root, PackageJson::default())
            .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
            .with_package_jsons(Some(HashMap::new()))
            .with_contributor(Arc::new(RootObservingContributor {
                id: id.clone(),
                roots: Vec::new(),
            }))
            .with_contributor(Arc::new(RootObservingContributor {
                id: id.clone(),
                roots: Vec::new(),
            }))
            .build()
            .await;

        assert!(
            matches!(result, Err(Error::DuplicateContributor { id: duplicate }) if duplicate == id)
        );

        let result = turborepo_javascript::graph_builder(&root, PackageJson::default())
            .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
            .with_contributor(Arc::new(RootObservingContributor {
                id: ToolchainId::JAVASCRIPT,
                roots: Vec::new(),
            }))
            .build()
            .await;
        assert!(matches!(
            result,
            Err(Error::DuplicateContributor { id }) if id == ToolchainId::JAVASCRIPT
        ));
    }

    #[tokio::test]
    async fn contributor_cannot_contribute_multiple_workspace_root_kinds() {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();
        let first = root.join_component("first");
        let second = root.join_component("second");

        let duplicate = turborepo_javascript::graph_builder(&root, PackageJson::default())
            .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
            .with_package_jsons(Some(HashMap::new()))
            .with_contributor(Arc::new(RootObservingContributor {
                id: ToolchainId::new("future-one"),
                roots: vec![
                    WorkspaceRoot::new("npm", first.clone()),
                    WorkspaceRoot::new("pnpm", second.clone()),
                ],
            }))
            .build()
            .await;
        assert!(matches!(
            duplicate,
            Err(Error::MultipleWorkspaceRoots {
                ref toolchain,
                ref accepted_kind,
                ref conflicting_kind,
                ..
            }) if toolchain == &ToolchainId::new("future-one")
                && accepted_kind == "npm"
                && conflicting_kind == "pnpm"
        ));

        let graph = turborepo_javascript::graph_builder(&root, PackageJson::default())
            .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
            .with_package_jsons(Some(HashMap::new()))
            .with_contributor(Arc::new(RootObservingContributor {
                id: ToolchainId::new("future-two"),
                roots: vec![WorkspaceRoot::new("future-a", first)],
            }))
            .with_contributor(Arc::new(RootObservingContributor {
                id: ToolchainId::new("future-three"),
                roots: vec![WorkspaceRoot::new("future-b", second)],
            }))
            .build()
            .await
            .unwrap();
        assert_eq!(graph.repository_knowledge().workspace_roots().count(), 3);
    }

    #[tokio::test]
    async fn same_physical_root_retains_each_core_bound_producer() {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();
        let first = ToolchainId::new("future-first");
        let second = ToolchainId::new("future-second");
        let graph = turborepo_javascript::graph_builder(&root, PackageJson::default())
            .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
            .with_package_jsons(Some(HashMap::new()))
            .with_contributor(Arc::new(RootObservingContributor {
                id: first.clone(),
                roots: vec![WorkspaceRoot::new("shared", root.clone())],
            }))
            .with_contributor(Arc::new(RootObservingContributor {
                id: second.clone(),
                roots: vec![WorkspaceRoot::new("shared", root.clone())],
            }))
            .build()
            .await
            .unwrap();
        let owners = graph
            .repository_knowledge()
            .workspace_roots()
            .filter(|root| root.kind() == "shared")
            .map(|root| root.toolchain().clone())
            .collect::<HashSet<_>>();

        assert_eq!(owners, HashSet::from([first, second]));
    }

    #[tokio::test]
    async fn contributed_packages_require_a_workspace_root() {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();
        let result = turborepo_javascript::graph_builder(&root, PackageJson::default())
            .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
            .with_package_jsons(Some(HashMap::new()))
            .with_contributor(Arc::new(PackageWithoutRootContributor {
                root: root.clone(),
            }))
            .build()
            .await;
        assert!(matches!(
            result,
            Err(Error::MissingWorkspaceRoot { ref toolchain })
                if toolchain == &ToolchainId::new("missing-root")
        ));

        // A root returned by another registry entry cannot claim ownership for
        // the package producer, even when its kind and path would otherwise be
        // accepted.
        let cross_producer = turborepo_javascript::graph_builder(&root, PackageJson::default())
            .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
            .with_package_jsons(Some(HashMap::new()))
            .with_contributor(Arc::new(RootObservingContributor {
                id: ToolchainId::new("spoof-attempt"),
                roots: vec![WorkspaceRoot::new("claimed", root.clone())],
            }))
            .with_contributor(Arc::new(PackageWithoutRootContributor {
                root: root.clone(),
            }))
            .build()
            .await;
        assert!(matches!(
            cross_producer,
            Err(Error::MissingWorkspaceRoot { ref toolchain })
                if toolchain == &ToolchainId::new("missing-root")
        ));

        turborepo_javascript::graph_builder(&root, PackageJson::default())
            .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
            .with_package_jsons(Some(HashMap::new()))
            .with_contributor(Arc::new(RootObservingContributor {
                id: ToolchainId::new("empty-no-op"),
                roots: Vec::new(),
            }))
            .build()
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn discovery_manager_must_match_the_authoritative_command_family() {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();
        let mismatch = turborepo_javascript::graph_builder(&root, PackageJson::default())
            .with_package_manager(JsPackageManager::npm())
            .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::pnpm9()))
            .build()
            .await;
        assert!(matches!(
            mismatch,
            Err(Error::Discovery(
                turborepo_repository::discovery::Error::InvalidResponse(_)
            ))
        ));

        for (authoritative, discovered, family) in [
            (JsPackageManager::pnpm9(), JsPackageManager::pnpm6(), "pnpm"),
            (JsPackageManager::berry(), JsPackageManager::yarn(), "yarn"),
        ] {
            let graph = turborepo_javascript::graph_builder(&root, PackageJson::default())
                .with_package_manager(authoritative)
                .with_package_discovery(StaticPackageDiscovery::empty(discovered))
                .build()
                .await
                .unwrap();
            assert_eq!(graph.javascript().package_manager(), Some(&authoritative));
            assert!(
                graph
                    .repository_knowledge()
                    .workspace_roots()
                    .any(|root| root.kind() == family)
            );
        }
    }

    #[tokio::test]
    async fn multiple_contributed_cargo_roots_use_generic_core_validation() {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();
        let result = turborepo_javascript::graph_builder(&root, PackageJson::default())
            .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
            .with_package_jsons(Some(HashMap::new()))
            .with_contributor(Arc::new(RootObservingContributor {
                id: ToolchainId::new("future-cargo-adapter"),
                roots: vec![
                    WorkspaceRoot::new("cargo", root.join_component("first")),
                    WorkspaceRoot::new("cargo", root.join_component("second")),
                ],
            }))
            .build()
            .await;
        assert!(matches!(
            result,
            Err(Error::MultipleWorkspaceRoots { ref toolchain, .. })
                if toolchain == &ToolchainId::new("future-cargo-adapter")
        ));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn workspace_root_symlink_aliases_deduplicate_by_physical_path() {
        let tempdir = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tempdir.path()).unwrap();
        let physical = root.join_component("physical");
        std::fs::create_dir_all(physical.as_std_path()).unwrap();
        let alias = root.join_component("alias");
        std::os::unix::fs::symlink(physical.as_std_path(), alias.as_std_path()).unwrap();

        let graph = turborepo_javascript::graph_builder(&root, PackageJson::default())
            .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
            .with_package_jsons(Some(HashMap::new()))
            .with_contributor(Arc::new(RootObservingContributor {
                id: ToolchainId::new("future-symlink"),
                roots: vec![
                    WorkspaceRoot::new("future-build", physical),
                    WorkspaceRoot::new("future-build", alias),
                ],
            }))
            .build()
            .await
            .unwrap();
        assert_eq!(
            graph
                .repository_knowledge()
                .workspace_roots()
                .filter(|root| root.kind() == "future-build")
                .count(),
            1
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn workspace_root_symlink_escape_is_rejected() {
        let repository = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(repository.path()).unwrap();
        let outside_root = AbsoluteSystemPathBuf::try_from(outside.path()).unwrap();
        let alias = root.join_component("escaped");
        std::os::unix::fs::symlink(outside_root.as_std_path(), alias.as_std_path()).unwrap();
        let unresolved_root = alias.join_component("not-created");

        let result = turborepo_javascript::graph_builder(&root, PackageJson::default())
            .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
            .with_package_jsons(Some(HashMap::new()))
            .with_contributor(Arc::new(RootObservingContributor {
                id: ToolchainId::new("future-symlink-escape"),
                roots: vec![WorkspaceRoot::new("future-build", unresolved_root.clone())],
            }))
            .build()
            .await;
        assert!(matches!(
            result,
            Err(Error::WorkspaceRootOutsideRepository {
                ref kind,
                ref path,
                ..
            }) if kind == "future-build" && path == &unresolved_root
        ));
    }

    #[tokio::test]
    async fn task_contract_toolchain_mismatch_keeps_typed_source() {
        let tempdir = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tempdir.path()).unwrap();
        let package = DiscoveredPackage::package(
            Some("mismatch".to_string()),
            root.join_components(&["crates", "mismatch", "custom-manifest"]),
        )
        .with_task_contract(turborepo_repository::task_contracts::ScopeTaskContract::javascript());
        let error = turborepo_javascript::graph_builder_optional(&root, None)
            .with_package_jsons(Some(HashMap::new()))
            .with_contributor(Arc::new(PackageContributor {
                id: ToolchainId::new("custom"),
                root: root.clone(),
                packages: vec![package],
            }))
            .without_external_dependencies()
            .build()
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "Task contract knowledge error: scope task contract belongs to javascript, not custom"
        );
        assert!(matches!(
            error,
            Error::TaskContracts(
                turborepo_repository::task_contracts::TaskContractError::ToolchainMismatch {
                    contract,
                    toolchain,
                }
            ) if contract == ToolchainId::JAVASCRIPT && toolchain == ToolchainId::new("custom")
        ));
    }
}
