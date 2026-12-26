use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs,
    sync::Arc,
};

use serde_json::json;
use test_case::test_case;
use turbopath::{
    AbsoluteSystemPath, AbsoluteSystemPathBuf, AnchoredSystemPath, AnchoredSystemPathBuf,
};
use turborepo_ecosystems::{registry, registry_from_flags, registry_from_root_manifests};
use turborepo_lockfiles::Lockfile;
use turborepo_repository::{
    bootstrap::RepositoryBootstrap,
    cargo,
    change_mapper::{
        AllPackageChangeReason, ChangeMapper, ChangedResolutionFile, GlobalDepsPackageChangeMapper,
        LockfileContents, PackageChangeMapper, PackageChanges, PackageInclusionReason,
        PackageMapping,
    },
    external_resolution::PackageResolutionState,
    package_graph::{
        ChangedPackagesError, PackageGraph, PackageGraphBuilder, PackageGraphNodeKind, PackageName,
        PackageNode, PackageTaskContextKind, PruneDependencyMode, TaskEntrypointPreference,
        WorkspacePackage,
    },
    package_json::PackageJson,
    package_manager::JsPackageManager,
    repo_files::RepoFiles,
    test_support::StaticPackageDiscovery,
    toolchain::ToolchainId,
};

fn write_cargo_workspace_fixture(root: &AbsoluteSystemPathBuf) {
    let write = |rel: &[&str], contents: &str| {
        let path = root.join_components(rel);
        std::fs::create_dir_all(path.parent().unwrap().as_std_path()).unwrap();
        std::fs::write(path.as_std_path(), contents).unwrap();
    };
    write(
        &["Cargo.toml"],
        "[workspace]\nmembers = [\"rust/*\"]\nresolver = \"2\"\n\n[workspace.metadata]\nname = \
         \"acme\"\n",
    );
    write(
        &["rust", "app", "Cargo.toml"],
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \
         \"2021\"\n\n[dependencies]\nlib-a = { path = \"../lib-a\" }\n",
    );
    write(&["rust", "app", "src", "main.rs"], "fn main() {}\n");
    write(
        &["rust", "lib-a", "Cargo.toml"],
        "[package]\nname = \"lib-a\"\nversion = \"0.1.0\"\nedition = \
         \"2021\"\n\n[dependencies]\nlib-b = { path = \"../lib-b\" }\n",
    );
    write(&["rust", "lib-a", "src", "lib.rs"], "");
    write(
        &["rust", "lib-b", "Cargo.toml"],
        "[package]\nname = \"lib-b\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(&["rust", "lib-b", "src", "lib.rs"], "");
    write(
        &["Cargo.lock"],
        r#"version = 4

[[package]]
name = "app"
version = "0.1.0"
dependencies = ["lib-a"]

[[package]]
name = "lib-a"
version = "0.1.0"
dependencies = ["lib-b"]

[[package]]
name = "lib-b"
version = "0.1.0"
"#,
    );
}

fn canonical_tempdir() -> (tempfile::TempDir, AbsoluteSystemPathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    // dunce: `cargo metadata` reports plain (non-verbatim) paths on
    // Windows, so the fixture root must be plain too.
    let root = AbsoluteSystemPathBuf::new(
        dunce::canonicalize(tmp.path())
            .unwrap()
            .to_string_lossy()
            .to_string(),
    )
    .unwrap();
    (tmp, root)
}

/// Crates from a registered Cargo toolchain join the graph alongside JS
/// packages: crate->crate edges come from Cargo path dependencies, the
/// synthetic `cargo` workspace package depends on every crate, and the
/// JS lockfile closure of the root package is untouched by the Cargo
/// packages (the workspace package shares the repo-root directory with
/// the root package, which previously made closure attribution
/// nondeterministic).
#[tokio::test(flavor = "multi_thread")]
async fn test_cargo_toolchain_packages_in_graph() {
    let (_tmp, root) = canonical_tempdir();
    write_cargo_workspace_fixture(&root);

    // Several iterations: the closure-attribution regression this guards
    // was decided by HashMap iteration order, roughly a coin flip per
    // process/build.
    for iteration in 0..8 {
        let _defer_resolution = iteration % 2 == 1;
        let pkg_graph = PackageGraph::builder(
            &root,
            PackageJson::from_value(json!({ "name": "root", "dependencies": { "a": "1" } }))
                .unwrap(),
        )
        .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
        .with_package_jsons(Some({
            let mut map = HashMap::new();
            map.insert(
                root.join_components(&["js-pkg", "package.json"]),
                PackageJson::from_value(json!({ "name": "js-pkg" })).unwrap(),
            );
            map
        }))
        .with_lockfile(Some(Box::new(MockLockfile {})))
        .with_bootstrap_registry(&registry([ToolchainId::RUST]))
        .build()
        .await
        .unwrap();

        assert!(pkg_graph.validate().is_ok());
        assert!(
            pkg_graph
                .package_task_contexts()
                .all(|context| { pkg_graph.package_task_context(context.package()).is_some() })
        );

        let app_name = PackageName::from("app");
        assert_eq!(
            pkg_graph.package_task_context(&app_name).unwrap().package(),
            &app_name
        );

        // All packages are present with knowledge-backed provenance.
        assert_eq!(
            pkg_graph.package_toolchain(&PackageName::from("app")),
            Some(&ToolchainId::RUST)
        );
        assert_eq!(
            pkg_graph.package_toolchain(&PackageName::from("js-pkg")),
            Some(&ToolchainId::JAVASCRIPT)
        );
        assert_eq!(
            pkg_graph.package_toolchain(&PackageName::from("acme")),
            Some(&ToolchainId::RUST)
        );

        let discovery = pkg_graph.repository_discovery_snapshot();
        assert!(discovery.scopes.iter().any(|scope| {
            scope.name == PackageName::from("js-pkg")
                && scope.toolchain == ToolchainId::JAVASCRIPT
                && scope.manifest_path.ends_with("js-pkg/package.json")
                && scope.tasks.is_empty()
        }));
        assert!(discovery.scopes.iter().any(|scope| {
            scope.name == PackageName::from("app")
                && scope.toolchain == ToolchainId::RUST
                && scope.manifest_path.ends_with("rust/app/Cargo.toml")
                && scope.tasks.contains(&"build".to_string())
        }));
        assert!(discovery.workspace_roots.iter().any(|workspace_root| {
            workspace_root.toolchain == ToolchainId::JAVASCRIPT
                && workspace_root.kind == "npm"
                && workspace_root.path == root
        }));
        assert!(discovery.workspace_roots.iter().any(|workspace_root| {
            workspace_root.toolchain == ToolchainId::RUST
                && workspace_root.kind == "cargo"
                && workspace_root.path == root
        }));

        assert_eq!(
            pkg_graph
                .package_task_context(&PackageName::from("app"))
                .unwrap()
                .kind(),
            PackageTaskContextKind::Package
        );
        let cargo_app_view = pkg_graph
            .package_view(&PackageName::from("app"))
            .expect("Cargo contributes a real package");
        assert_eq!(cargo_app_view.kind(), PackageGraphNodeKind::Package);
        assert_eq!(
            cargo_app_view
                .directory()
                .map(|path| path.to_unix().to_string()),
            Some("rust/app".to_string())
        );
        assert_eq!(
            cargo_app_view
                .definition_path()
                .map(|path| path.to_unix().to_string()),
            Some("rust/app/Cargo.toml".to_string())
        );
        assert_eq!(cargo_app_view.toolchain(), Some(&ToolchainId::RUST));
        let acme_dir = AnchoredSystemPathBuf::try_from("").unwrap();
        assert_eq!(
            pkg_graph.package_dir(&PackageName::from("acme")),
            Some(acme_dir.as_ref())
        );
        let cargo_workspace_view = pkg_graph
            .node_view(&PackageNode::Workspace(PackageName::from("acme")))
            .expect("Cargo contributes an aggregate execution scope");
        assert_eq!(cargo_workspace_view.kind(), PackageGraphNodeKind::Aggregate);
        assert_eq!(
            cargo_workspace_view
                .definition_path()
                .map(|path| path.to_unix().to_string()),
            Some("Cargo.toml".to_string())
        );
        assert_eq!(cargo_workspace_view.toolchain(), Some(&ToolchainId::RUST));

        // Crate path dependencies became graph edges.
        let app_deps = pkg_graph
            .immediate_dependencies(&PackageNode::Workspace(PackageName::from("app")))
            .unwrap();
        assert!(
            app_deps.contains(&PackageNode::Workspace(PackageName::from("lib-a"))),
            "app should depend on lib-a, got {app_deps:?}"
        );
        assert_eq!(
            pkg_graph
                .ordering_relationships()
                .direct_dependencies(&PackageName::from("app"))
                .map(|dependencies| dependencies.cloned().collect::<Vec<_>>()),
            Ok(vec![PackageName::from("lib-a")])
        );
        assert_eq!(
            pkg_graph
                .hash_relationships()
                .dependency_inputs(&PackageName::from("app")),
            Ok(vec![PackageName::from("lib-a"), PackageName::from("lib-b")]),
            "mixed repositories retain transitive native hash inputs"
        );
        let workspace_deps = pkg_graph
            .immediate_dependencies(&PackageNode::Workspace(PackageName::from("acme")))
            .unwrap();
        assert!(
            workspace_deps.contains(&PackageNode::Workspace(PackageName::from("app")))
                && workspace_deps.contains(&PackageNode::Workspace(PackageName::from("lib-a"))),
            "workspace package should depend on every crate, got {workspace_deps:?}"
        );

        // The root's JS resolution identities are attributed to the root
        // package, not stolen by the Cargo workspace package sharing its
        // directory.
        let root_identities =
            pkg_graph.external_package_identities_for_packages([&PackageName::Root]);
        assert_eq!(
            root_identities
                .iter()
                .map(|identity| (identity.key(), identity.version()))
                .collect::<Vec<_>>(),
            vec![("key:a", "1"), ("key:c", "1")],
        );
        // Cargo packages contribute identities through the Rust resolution
        // domain, never JS lockfile entries.

        assert!(
            pkg_graph
                .resolution_files()
                .iter()
                .any(|file| file.path().to_unix().as_str() == "Cargo.lock"
                    && file.domain().as_str() == cargo::RESOLUTION_DOMAIN.as_str()),
            "Cargo resolution must remain a graph resolution file"
        );
        assert!(matches!(
            pkg_graph.package_resolution_states()["app"],
            PackageResolutionState::Resolved { .. }
        ));
    }
}

/// A pure Cargo workspace has no root package.json and no JavaScript
/// package manager: the graph is built entirely from the Cargo toolchain,
/// and `javascript()` reports none of its facts.
#[tokio::test(flavor = "multi_thread")]
async fn test_pure_cargo_workspace_has_no_javascript() {
    let (_tmp, root) = canonical_tempdir();
    write_cargo_workspace_fixture(&root);

    let pkg_graph = PackageGraph::builder_optional(&root, None)
        .with_bootstrap_registry(&registry([ToolchainId::RUST]))
        .build()
        .await
        .unwrap();

    assert!(pkg_graph.validate().is_ok());
    assert!(
        pkg_graph
            .resolution_files()
            .iter()
            .any(|file| file.path().to_unix().as_str() == "Cargo.lock"
                && file.domain().as_str() == cargo::RESOLUTION_DOMAIN.as_str()),
        "pure Cargo repository retains its resolution files"
    );
    let states = pkg_graph.package_resolution_states();
    assert_eq!(states["//"], PackageResolutionState::NotApplicable);
    assert!(matches!(
        states["app"],
        PackageResolutionState::Resolved { .. }
    ));

    assert_eq!(
        pkg_graph
            .ordering_relationships()
            .direct_dependencies(&PackageName::Root)
            .map(|dependencies| dependencies.cloned().collect::<Vec<_>>()),
        Ok(Vec::new()),
        "pure Cargo recognizes the root Turbo namespace without JS edges"
    );
    let app = PackageName::from("app");
    let expected_dependencies = vec![PackageName::from("lib-a"), PackageName::from("lib-b")];
    assert_eq!(
        pkg_graph.hash_relationships().dependency_inputs(&app),
        Ok(expected_dependencies.clone()),
        "Cargo hash inputs include transitive path dependencies"
    );
    assert_eq!(
        pkg_graph
            .filtering_relationships()
            .transitive_dependencies(&app),
        Ok(expected_dependencies.clone())
    );
    let mut graph_dependencies: Vec<_> = pkg_graph
        .dependencies(&PackageNode::Workspace(app.clone()))
        .into_iter()
        .filter_map(|node| match node {
            PackageNode::Workspace(name) if name != &app => Some(name.clone()),
            PackageNode::Root | PackageNode::Workspace(_) => None,
        })
        .collect();
    graph_dependencies.sort();
    assert_eq!(graph_dependencies, expected_dependencies);
    assert_eq!(
        pkg_graph.prune_relationships().package_closure(
            std::slice::from_ref(&app),
            PruneDependencyMode::ProductionOnly,
        ),
        Ok(vec![
            PackageName::Root,
            PackageName::from("app"),
            PackageName::from("lib-a"),
            PackageName::from("lib-b"),
        ])
    );

    assert!(!pkg_graph.has_root_javascript_scope());
    let root_context = pkg_graph
        .package_task_context(&PackageName::Root)
        .expect("pure Cargo still has a root Turbo task namespace");
    assert_eq!(root_context.package(), &PackageName::Root);
    let expected_root_dir = AnchoredSystemPath::new("").unwrap();
    assert_eq!(root_context.directory(), expected_root_dir);
    assert_eq!(root_context.kind(), PackageTaskContextKind::Root);
    assert_eq!(root_context.toolchain(), None);
    assert!(!root_context.task_contract().is_package_json_scope());
    assert_eq!(pkg_graph.package_definition_path(&PackageName::Root), None);
    assert_eq!(pkg_graph.package_toolchain(&PackageName::Root), None);
    assert!(
        pkg_graph
            .node_view(&PackageNode::Workspace(PackageName::Root))
            .is_none(),
        "the compatibility root workspace is not a JavaScript scope"
    );
    assert_eq!(
        pkg_graph
            .node_view(&PackageNode::Root)
            .map(|view| view.kind()),
        Some(PackageGraphNodeKind::GraphSentinel)
    );
    assert!(
        pkg_graph
            .node_views()
            .all(|(_, view)| view.kind() != PackageGraphNodeKind::RootJavaScript)
    );
    let scope_directories = pkg_graph
        .package_scope_directories()
        .map(|(name, directory)| (name, directory.to_owned()))
        .collect::<BTreeMap<_, _>>();
    assert!(!scope_directories.contains_key(&PackageName::Root));
    assert_eq!(
        scope_directories.get(&PackageName::from("acme")),
        Some(&AnchoredSystemPathBuf::try_from("").unwrap())
    );
    assert_eq!(
        pkg_graph
            .package_view(&PackageName::from("acme"))
            .unwrap()
            .kind(),
        PackageGraphNodeKind::Aggregate,
        "existing workspace-scoped Cargo behavior is represented as an aggregate"
    );

    // No JavaScript project: no package manager or root JavaScript scope.
    assert!(
        pkg_graph.javascript().package_manager().is_none(),
        "a pure Cargo workspace has no JavaScript package manager"
    );
    assert!(
        pkg_graph.javascript().lockfile().is_none(),
        "a pure Cargo workspace has no JavaScript lockfile"
    );
    assert!(
        pkg_graph.javascript().root_package_json().is_none(),
        "a pure Cargo workspace has no root package.json"
    );
    assert!(!pkg_graph.has_root_javascript_scope());

    // The Cargo crates and workspace aggregate populate the graph.
    assert_eq!(
        pkg_graph.package_toolchain(&PackageName::from("app")),
        Some(&ToolchainId::RUST)
    );
    assert_eq!(
        pkg_graph.package_toolchain(&PackageName::from("lib-a")),
        Some(&ToolchainId::RUST)
    );
    assert_eq!(
        pkg_graph.package_toolchain(&PackageName::from("acme")),
        Some(&ToolchainId::RUST)
    );

    let app_name = PackageName::from("app");
    let app_context = pkg_graph.package_task_context(&app_name).unwrap();
    assert_eq!(app_context.package(), &app_name);
    assert_eq!(
        app_context.directory(),
        AnchoredSystemPath::new("rust/app").unwrap()
    );
    assert_eq!(app_context.toolchain(), Some(&ToolchainId::RUST));
    assert!(
        pkg_graph
            .task_entrypoint_exclusions(
                "test",
                &[PackageName::Root],
                std::slice::from_ref(&app_name),
                TaskEntrypointPreference::Always,
            )
            .is_empty(),
        "an unclassified root candidate must not activate Cargo exclusions"
    );
    // Crate path dependencies still become graph edges without a package
    // manager: the `workspace:*` protocol resolves internally regardless.
    let app_deps = pkg_graph
        .immediate_dependencies(&PackageNode::Workspace(PackageName::from("app")))
        .unwrap();
    assert!(
        app_deps.contains(&PackageNode::Workspace(PackageName::from("lib-a"))),
        "app should depend on lib-a, got {app_deps:?}"
    );

    let contexts = pkg_graph.package_task_contexts().collect::<Vec<_>>();
    assert_eq!(
        contexts.first().map(|context| context.package()),
        Some(&PackageName::Root)
    );
    assert_eq!(
        contexts
            .iter()
            .filter(|context| context.package() == &PackageName::Root)
            .count(),
        1
    );
    assert!(contexts.iter().any(|context| {
        context.package() == &app_name && context.kind() == PackageTaskContextKind::Package
    }));
    assert!(contexts.iter().any(|context| {
        context.package() == &PackageName::from("acme")
            && context.kind() == PackageTaskContextKind::Aggregate
    }));
    for enumerated in &contexts {
        let point = pkg_graph
            .package_task_context(enumerated.package())
            .expect("enumerated authoritative name must support point lookup");
        assert_eq!(enumerated.package(), point.package());
        assert_eq!(enumerated.repository_root(), point.repository_root());
        assert_eq!(enumerated.directory(), point.directory());
        assert_eq!(enumerated.kind(), point.kind());
        assert_eq!(enumerated.toolchain(), point.toolchain());
    }
    let root_context = pkg_graph
        .package_task_context(&PackageName::Root)
        .expect("root Turbo namespace always has a context");
    assert_eq!(root_context.repository_root(), root.as_ref());
}

/// The enabled registry decides native membership, not the presence of a
/// root manifest: the ecosystem's flag brings its crates and their path
/// dependencies into the graph, no flag leaves them out, and the flagless
/// registry a caller without configuration builds recognizes the same root.
#[tokio::test(flavor = "multi_thread")]
async fn test_registry_descriptors_decide_native_membership() {
    let (_tmp, root) = canonical_tempdir();
    write_cargo_workspace_fixture(&root);

    let enabled = PackageGraph::builder_optional(&root, None)
        .with_bootstrap_registry(&registry_from_flags(
            &json!({ "experimentalCargoWorkspaces": true }),
        ))
        .build()
        .await
        .unwrap();
    let disabled = PackageGraph::builder_optional(&root, None)
        .with_bootstrap_registry(&registry_from_flags(&json!({})))
        .build()
        .await
        .unwrap();
    let detected = PackageGraph::builder_optional(&root, None)
        .with_bootstrap_registry(&registry_from_root_manifests(&root))
        .build()
        .await
        .unwrap();

    let cargo_packages = |graph: &PackageGraph| {
        let mut names = graph
            .package_task_contexts()
            .filter(|context| context.toolchain() == Some(&ToolchainId::RUST))
            .map(|context| context.package().to_string())
            .collect::<Vec<_>>();
        names.sort();
        names
    };
    let expected = ["acme", "app", "lib-a", "lib-b"];
    assert_eq!(cargo_packages(&enabled), expected);
    assert_eq!(
        cargo_packages(&detected),
        expected,
        "a caller without configuration recognizes the root its manifest defines"
    );
    assert!(
        cargo_packages(&disabled).is_empty(),
        "a root manifest is not an opt-in"
    );

    let app_dependencies = enabled
        .immediate_dependencies(&PackageNode::Workspace(PackageName::from("app")))
        .unwrap();
    assert!(
        app_dependencies.contains(&PackageNode::Workspace(PackageName::from("lib-a"))),
        "crate path dependencies stay graph edges, got {app_dependencies:?}"
    );
    assert!(detected.validate().is_ok() && disabled.validate().is_ok());
}

/// A Cargo.lock change is attributed to the crates whose external closure
/// changed, the same way JavaScript and uv lockfile changes are, instead of
/// failing detection and marking every package changed.
#[tokio::test(flavor = "multi_thread")]
async fn test_cargo_lockfile_change_affects_only_crates_whose_closure_changed() {
    let (_tmp, root) = canonical_tempdir();
    let write = |rel: &[&str], contents: &str| {
        let path = root.join_components(rel);
        std::fs::create_dir_all(path.parent().unwrap().as_std_path()).unwrap();
        std::fs::write(path.as_std_path(), contents).unwrap();
    };
    write(
        &["Cargo.toml"],
        "[workspace]\nmembers = [\"crates/*\"]\nresolver = \"2\"\n\n[workspace.metadata]\nname = \
         \"acme\"\n",
    );
    for (name, dependency) in [("app", "reg-a"), ("lib", "reg-b")] {
        write(
            &["crates", name, "Cargo.toml"],
            &format!(
                "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \
                 \"2021\"\n\n[dependencies]\n{dependency} = \"1\"\n"
            ),
        );
        write(&["crates", name, "src", "lib.rs"], "");
    }
    let lockfile = |reg_a_version: &str| {
        format!(
            r#"version = 4

[[package]]
name = "app"
version = "0.1.0"
dependencies = ["reg-a"]

[[package]]
name = "lib"
version = "0.1.0"
dependencies = ["reg-b"]

[[package]]
name = "reg-a"
version = "{reg_a_version}"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "reg-a-{reg_a_version}"

[[package]]
name = "reg-b"
version = "1.0.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "reg-b-1.0.0"
"#
        )
    };
    let initial_lock = lockfile("1.0.0");
    let lock_path = AnchoredSystemPathBuf::try_from("Cargo.lock").unwrap();

    let classify = |current: String| {
        let root = root.clone();
        let lock_path = lock_path.clone();
        let previous_contents = initial_lock.as_bytes().to_vec();
        async move {
            root.join_component("Cargo.lock")
                .create_with_contents(&current)
                .unwrap();
            let graph = PackageGraph::builder_optional(&root, None)
                .with_contributor(
                    turborepo_repository::cargo::CargoContributor::new_with_options(
                        root.clone(),
                        false,
                        turborepo_repository::toolchain::ProbeEnv::default(),
                    ),
                )
                .with_resolution_diff(Arc::new(turborepo_repository::cargo::CargoResolutionDiff))
                .build()
                .await
                .unwrap();
            let detector =
                GlobalDepsPackageChangeMapper::new(&graph, std::iter::empty::<&str>()).unwrap();
            ChangeMapper::new(&graph, Vec::new(), detector)
                .changed_packages(
                    HashSet::from([lock_path.clone()]),
                    LockfileContents::Changed(vec![ChangedResolutionFile {
                        path: lock_path,
                        previous_contents,
                    }]),
                )
                .unwrap()
        }
    };
    let changed_names = |changes: PackageChanges| match changes {
        PackageChanges::Some(changes) => changes
            .into_keys()
            .map(|package| package.name)
            .collect::<HashSet<_>>(),
        PackageChanges::All(reason) => {
            panic!("a Cargo.lock change must not invalidate every package: {reason:?}")
        }
    };

    let comment_only = changed_names(classify(format!("{initial_lock}\n# comment\n")).await);
    assert_eq!(
        comment_only,
        HashSet::from([PackageName::Root]),
        "a Cargo.lock edit that changes no closure affects no crate"
    );

    let upgraded = changed_names(classify(lockfile("1.0.1")).await);
    assert!(upgraded.contains(&PackageName::from("app")), "{upgraded:?}");
    assert!(
        upgraded.contains(&PackageName::from("acme")),
        "the workspace aggregate depends on every crate: {upgraded:?}"
    );
    assert!(
        !upgraded.contains(&PackageName::from("lib")),
        "lib's closure did not change: {upgraded:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn cargo_and_javascript_keep_separate_dependency_graphs() {
    let (_tmp, root) = canonical_tempdir();
    write_cargo_workspace_fixture(&root);

    let graph = PackageGraph::builder(
        &root,
        PackageJson::from_value(json!({ "name": "root" })).unwrap(),
    )
    .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
    .with_package_jsons(Some({
        let mut map = HashMap::new();
        map.insert(
            root.join_components(&["js-app", "package.json"]),
            PackageJson::from_value(json!({ "name": "app", "dependencies": {"lib-a": "*"} }))
                .unwrap(),
        );
        map.insert(
            root.join_components(&["js-lib", "package.json"]),
            PackageJson::from_value(json!({ "name": "lib-a", "version": "1.0.0" })).unwrap(),
        );
        map
    }))
    .with_lockfile(Some(Box::new(MockLockfile {})))
    .with_bootstrap_registry(&registry([ToolchainId::RUST]))
    .build()
    .await
    .unwrap();
    let app = PackageName::from("rust:app");
    let context = graph.package_task_context(&app).unwrap();
    assert_eq!(
        context.native_tasks().get("build").unwrap().display(),
        Some("cargo build --package=app --locked")
    );
    assert_eq!(
        graph
            .filtering_relationships()
            .transitive_dependencies(&PackageName::from("javascript:app"))
            .unwrap(),
        [PackageName::from("javascript:lib-a")]
    );
    assert_eq!(
        graph
            .filtering_relationships()
            .transitive_dependencies(&app)
            .unwrap(),
        [PackageName::from("lib-b"), PackageName::from("rust:lib-a")]
    );
    assert!(graph.package_resolution_states().contains_key("rust:app"));
    let plan = graph
        .prune_plan(
            &turborepo_repository::cargo::PRUNE_DOMAIN,
            &["rust:app".into()],
            &turborepo_repository::prune_knowledge::PruneOptions::default(),
        )
        .unwrap()
        .unwrap();
    assert!(plan.extra_packages.contains(&"rust:lib-a".to_owned()));
}

#[derive(Debug)]
struct MockLockfile {}
impl turborepo_lockfiles::Lockfile for MockLockfile {
    fn resolve_package(
        &self,
        _workspace_path: &str,
        name: &str,
        _version: &str,
    ) -> std::result::Result<Option<turborepo_lockfiles::Package>, turborepo_lockfiles::Error> {
        Ok(match name {
            "a" => Some(turborepo_lockfiles::Package::new("key:a", "1")),
            "b" => Some(turborepo_lockfiles::Package::new("key:b", "1")),
            "c" => Some(turborepo_lockfiles::Package::new("key:c", "1")),
            _ => None,
        })
    }

    fn all_dependencies(
        &self,
        key: &str,
    ) -> std::result::Result<
        Option<std::borrow::Cow<'_, BTreeMap<String, String>>>,
        turborepo_lockfiles::Error,
    > {
        match key {
            "key:a" => Ok(Some(std::borrow::Cow::Owned(
                [("c", "1")]
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect(),
            ))),
            "key:b" => Ok(Some(std::borrow::Cow::Owned(
                [("c", "1")]
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect(),
            ))),
            "key:c" => Ok(None),
            _ => Ok(None),
        }
    }

    fn subgraph(
        &self,
        _workspace_packages: &[String],
        _packages: &[String],
    ) -> std::result::Result<Box<dyn Lockfile>, turborepo_lockfiles::Error> {
        unreachable!("lockfile pruning not necessary for package graph construction")
    }

    fn encode(&self) -> std::result::Result<Vec<u8>, turborepo_lockfiles::Error> {
        unreachable!("lockfile encoding not necessary for package graph construction")
    }

    fn global_change(&self, _other: &dyn Lockfile) -> bool {
        unreachable!("global change detection not necessary for package graph construction")
    }

    fn turbo_version(&self) -> Option<String> {
        None
    }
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
    format!(
        "lockfileVersion: '9.0'\nimporters:\n  .: {{}}\n  packages/a:\n    dependencies:\n      \
         foo:\n        specifier: '{specifier}'\n        version: {version}\n  \
         packages/b:\n{b}packages:\n  foo@{version}:\n    resolution: {{integrity: \
         sha512-foo}}\n{package}snapshots:\n  foo@{version}: {{}}\n{snapshot}"
    )
    .into_bytes()
}

#[tokio::test]
async fn resolution_files_drive_lockfile_change_mapper_across_ecosystems()
-> Result<(), anyhow::Error> {
    let repo_root = tempfile::tempdir()?;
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
        r#"{"name":"root","private":true,"packageManager":"npm@10.5.0","workspaces":["packages/*"]}"#,
    )?;
    write(&["packages", "a", "package.json"], r#"{"name":"a"}"#)?;
    write(
        &["Cargo.toml"],
        "[workspace]\nmembers = [\"crates/*\"]\nresolver = \"2\"\n\n[workspace.metadata]\nname = \
         \"acme\"\n",
    )?;
    write(
        &["crates", "app", "Cargo.toml"],
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )?;
    write(&["crates", "app", "src", "lib.rs"], "")?;
    write(
        &["Cargo.lock"],
        "version = 4\n\n[[package]]\nname = \"app\"\nversion = \"0.1.0\"\n",
    )?;

    let graph = PackageGraphBuilder::new(
        root,
        PackageJson::load(&root.join_component("package.json"))?,
    )
    .with_contributor(
        turborepo_repository::cargo::CargoContributor::new_with_options(
            root.to_owned(),
            false,
            turborepo_repository::toolchain::ProbeEnv::default(),
        ),
    )
    .with_resolution_diff(std::sync::Arc::new(
        turborepo_repository::cargo::CargoResolutionDiff,
    ))
    .build()
    .await?;

    assert_eq!(
        graph
            .resolution_files()
            .iter()
            .map(|file| (file.path().to_unix().to_string(), file.domain().as_str()))
            .collect::<Vec<_>>(),
        vec![
            ("package-lock.json".to_string(), "javascript",),
            (
                "Cargo.lock".to_string(),
                turborepo_repository::cargo::RESOLUTION_DOMAIN.as_str(),
            ),
        ]
    );

    let lockfile_mapper =
        turborepo_repository::change_mapper::DefaultPackageChangeMapperWithLockfile::new(&graph);
    let global_mapper = GlobalDepsPackageChangeMapper::new(&graph, std::iter::empty::<&str>())?;

    // Active resolution files from every ecosystem share the same conservative
    // root lockfile mapping instead of falling through to a global change or
    // plain root FileChanged.
    for file in ["package-lock.json", "Cargo.lock"] {
        let path = AnchoredSystemPathBuf::try_from(file)?;
        let expected = vec![(
            WorkspacePackage::root(),
            PackageInclusionReason::ConservativeRootLockfileChanged,
        )];
        let PackageMapping::Packages(direct) = lockfile_mapper.detect_package(&path) else {
            panic!("{file} must map to conservative root lockfile change");
        };
        assert_eq!(direct, expected, "direct lockfile mapper for {file}");
        let PackageMapping::Packages(with_global) = global_mapper.detect_package(&path) else {
            panic!("{file} must stay scoped under global deps mapper");
        };
        assert_eq!(with_global, expected, "global deps mapper for {file}");
    }

    // An inactive JavaScript lockfile name is not a resolution file of this
    // npm repository, so it is treated as an ordinary root-level file.
    let inactive = AnchoredSystemPathBuf::try_from("yarn.lock")?;
    assert!(matches!(
        lockfile_mapper.detect_package(&inactive),
        PackageMapping::All(AllPackageChangeReason::GlobalDepsChanged { ref file })
            if file == &inactive
    ));
    let PackageMapping::Packages(inactive_global) = global_mapper.detect_package(&inactive) else {
        panic!("inactive lockfile must map to root FileChanged under global deps mapper");
    };
    assert_eq!(
        inactive_global,
        vec![(
            WorkspacePackage::root(),
            PackageInclusionReason::FileChanged { file: inactive },
        )]
    );

    // Explicit globalDependencies still take precedence over native lockfiles.
    let global_cargo = GlobalDepsPackageChangeMapper::new(&graph, ["Cargo.lock"].into_iter())?;
    let cargo_lock = AnchoredSystemPathBuf::try_from("Cargo.lock")?;
    assert!(matches!(
        global_cargo.detect_package(&cargo_lock),
        PackageMapping::All(AllPackageChangeReason::GlobalDepsChanged { ref file })
            if file == &cargo_lock
    ));

    Ok(())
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
            turborepo_repository::cargo::CargoContributor::new_with_options(
                root.to_owned(),
                false,
                turborepo_repository::toolchain::ProbeEnv::default(),
            ),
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
        turborepo_repository::cargo::CargoContributor::new_with_options(
            root.to_owned(),
            false,
            turborepo_repository::toolchain::ProbeEnv::default(),
        ),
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
            ("pnpm-lock.yaml".to_string(), "javascript",),
            (
                "Cargo.lock".to_string(),
                turborepo_repository::cargo::RESOLUTION_DOMAIN.as_str(),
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

#[test_case(r#"{"name":"metadata","private":true,"version":"1.0.0"}"#, false; "metadata_only")]
#[test_case(r#"{"scripts":{"build":"echo build"}}"#, true; "scripts")]
#[test_case(r#"{"dependencies":{"library":"1.0.0"}}"#, true; "dependencies")]
#[test_case(r#"{"devDependencies":{"turbo":"2.0.0"}}"#, true; "dev_dependencies")]
#[test_case(r#"{"workspaces":[]}"#, true; "empty_workspace_declaration")]
#[test_case(r#"{"packageManager":"invalid"}"#, true; "invalid_explicit_manager")]
#[test_case(r#"{"devEngines":{"packageManager":{"name":"invalid"}}}"#, true; "invalid_dev_engines")]
fn native_root_only_omits_incidental_javascript(contents: &str, participates: bool) {
    let temp = tempfile::tempdir().unwrap();
    let root = AbsoluteSystemPath::from_std_path(temp.path()).unwrap();
    root.join_component("package.json")
        .create_with_contents(contents)
        .unwrap();
    root.join_component("Cargo.toml")
        .create_with_contents("[workspace]\nmembers = []\n")
        .unwrap();
    let bootstrap = RepositoryBootstrap::new(registry([ToolchainId::RUST]));
    let observation = bootstrap.observe(root).unwrap();
    assert!(observation.is_repository());
    let (javascript, plan) = observation.into_graph_parts().unwrap();
    assert_eq!(javascript.is_some(), participates);
    assert_eq!(plan.native_workspaces().len(), 1);

    // Omitting metadata is permitted only when another ecosystem recognizes
    // the root; JS-only repositories retain their legacy validation path.
    let (javascript, _) = RepositoryBootstrap::default()
        .observe(root)
        .unwrap()
        .into_graph_parts()
        .unwrap();
    assert!(javascript.is_some());
}
