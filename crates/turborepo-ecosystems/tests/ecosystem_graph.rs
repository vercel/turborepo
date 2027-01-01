#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    fs,
    sync::Arc,
};

use serde_json::json;
use test_case::test_case;
use turbopath::{
    AbsoluteSystemPath, AbsoluteSystemPathBuf, AnchoredSystemPath, AnchoredSystemPathBuf,
};
use turborepo_ecosystems::{
    registry, registry_from_flags, registry_from_root_manifests,
    repository_loader::{LoadOptions, RepositoryLoader},
};
use turborepo_javascript::JavaScriptLockfileSnapshots;
use turborepo_lockfiles::Lockfile;
use turborepo_repository::{
    bootstrap::RepositoryBootstrap,
    change_mapper::{
        AllPackageChangeReason, ChangeMapper, ChangedResolutionFile, GlobalDepsPackageChangeMapper,
        LockfileContents, PackageChangeMapper, PackageChanges, PackageInclusionReason,
        PackageMapping,
    },
    external_resolution::PackageResolutionState,
    package_graph::{
        ChangedPackagesError, PackageGraph, PackageGraphNodeKind, PackageName, PackageNode,
        PackageTaskContextKind, PruneDependencyMode, TaskEntrypointPreference, WorkspacePackage,
    },
    package_json::PackageJson,
    package_manager::JsPackageManager,
    repo_files::RepoFiles,
    test_support::StaticPackageDiscovery,
    toolchain::{ProbeEnv, ToolchainId},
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

    for iteration in 0..8 {
        let _defer_resolution = iteration % 2 == 1;
        let pkg_graph = turborepo_javascript::graph_builder(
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

        let root_identities =
            pkg_graph.external_package_identities_for_packages([&PackageName::Root]);
        assert_eq!(
            root_identities
                .iter()
                .map(|identity| (identity.key(), identity.version()))
                .collect::<Vec<_>>(),
            vec![("key:a", "1"), ("key:c", "1")],
        );

        assert!(
            pkg_graph
                .resolution_files()
                .iter()
                .any(|file| file.path().to_unix().as_str() == "Cargo.lock"
                    && file.domain().as_str() == turborepo_cargo::RESOLUTION_DOMAIN.as_str()),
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

    let pkg_graph = turborepo_javascript::graph_builder_optional(&root, None)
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
                && file.domain().as_str() == turborepo_cargo::RESOLUTION_DOMAIN.as_str()),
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

    let enabled = turborepo_javascript::graph_builder_optional(&root, None)
        .with_bootstrap_registry(&registry_from_flags(
            &json!({ "experimentalCargoWorkspaces": true }),
        ))
        .build()
        .await
        .unwrap();
    let disabled = turborepo_javascript::graph_builder_optional(&root, None)
        .with_bootstrap_registry(&registry_from_flags(&json!({})))
        .build()
        .await
        .unwrap();
    let detected = turborepo_javascript::graph_builder_optional(&root, None)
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
            let graph = turborepo_javascript::graph_builder_optional(&root, None)
                .with_contributor(turborepo_cargo::CargoContributor::new_with_options(
                    root.clone(),
                    false,
                    turborepo_repository::toolchain::ProbeEnv::default(),
                ))
                .with_resolution_diff(Arc::new(turborepo_cargo::CargoResolutionDiff))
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

    let graph = turborepo_javascript::graph_builder(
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
            &turborepo_cargo::PRUNE_DOMAIN,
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

    let graph = turborepo_javascript::graph_builder(
        root,
        PackageJson::load(&root.join_component("package.json"))?,
    )
    .with_contributor(turborepo_cargo::CargoContributor::new_with_options(
        root.to_owned(),
        false,
        turborepo_repository::toolchain::ProbeEnv::default(),
    ))
    .with_resolution_diff(std::sync::Arc::new(turborepo_cargo::CargoResolutionDiff))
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
                turborepo_cargo::RESOLUTION_DOMAIN.as_str(),
            ),
        ]
    );

    let lockfile_mapper =
        turborepo_repository::change_mapper::DefaultPackageChangeMapperWithLockfile::new(&graph);
    let global_mapper = GlobalDepsPackageChangeMapper::new(&graph, std::iter::empty::<&str>())?;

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
    let graph = turborepo_javascript::graph_builder_optional(root, None)
        .with_contributor(turborepo_cargo::CargoContributor::new_with_options(
            root.to_owned(),
            false,
            turborepo_repository::toolchain::ProbeEnv::default(),
        ))
        .build()
        .await
        .unwrap();
    assert!(graph.javascript().package_manager().is_none());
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

    let graph = turborepo_javascript::graph_builder(
        root,
        PackageJson::load(&root.join_component("package.json")).unwrap(),
    )
    .with_contributor(turborepo_cargo::CargoContributor::new_with_options(
        root.to_owned(),
        false,
        turborepo_repository::toolchain::ProbeEnv::default(),
    ))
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
                turborepo_cargo::RESOLUTION_DOMAIN.as_str(),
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

    let (javascript, _) = RepositoryBootstrap::default()
        .observe(root)
        .unwrap()
        .into_graph_parts()
        .unwrap();
    assert!(javascript.is_some());
}

fn write_relative(root: &AbsoluteSystemPath, rel: &[&str], contents: &str) {
    let path = root.join_components(rel);
    fs::create_dir_all(path.parent().unwrap().as_std_path()).unwrap();
    fs::write(path.as_std_path(), contents).unwrap();
}

fn all_native_flags() -> serde_json::Value {
    json!({
        "experimentalCargoWorkspaces": true,
        "experimentalGoWorkspaces": true,
        "experimentalPythonWorkspaces": true,
    })
}

fn empty_path_probe_env(dir: &AbsoluteSystemPath) -> ProbeEnv {
    ProbeEnv::from_managed_overrides([("PATH".to_string(), dir.as_str().to_string())])
}

#[cfg(unix)]
fn trap_tools_probe_env(tools: &[&str]) -> (tempfile::TempDir, std::path::PathBuf, ProbeEnv) {
    use std::os::unix::fs::PermissionsExt;

    let trap_dir = tempfile::tempdir().unwrap();
    let log_path = trap_dir.path().join("invocations.log");
    for tool in tools {
        let script = trap_dir.path().join(tool);
        fs::write(
            &script,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$0 $*\" >> '{}'\nexit 1\n",
                log_path.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let mut paths = vec![trap_dir.path().to_path_buf()];
    #[allow(clippy::disallowed_methods)]
    if let Some(current) = std::env::var_os("PATH") {
        paths.extend(std::env::split_paths(&current));
    }
    let path_value = std::env::join_paths(paths)
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let probe_env = ProbeEnv::from_managed_overrides([("PATH".to_string(), path_value)]);
    (trap_dir, log_path, probe_env)
}

#[tokio::test(flavor = "multi_thread")]
async fn shared_display_names_qualify_identities_while_unique_names_stay_bare() {
    let (_tmp, root) = canonical_tempdir();
    write_relative(
        &root,
        &["package.json"],
        r#"{
          "name": "mixed-identity",
          "private": true,
          "packageManager": "npm@10.5.0",
          "workspaces": ["packages/js-shared", "packages/js-lib"]
        }"#,
    );
    write_relative(
        &root,
        &["packages", "js-shared", "package.json"],
        r#"{"name":"shared-app","version":"0.0.0","dependencies":{"js-lib":"0.0.0"}}"#,
    );
    write_relative(
        &root,
        &["packages", "js-lib", "package.json"],
        r#"{"name":"js-lib","version":"0.0.0"}"#,
    );
    write_relative(
        &root,
        &["Cargo.toml"],
        "[workspace]\nmembers = [\"crates/*\"]\nresolver = \"2\"\n\n[workspace.metadata]\nname = \
         \"rust-ws\"\n",
    );
    write_relative(
        &root,
        &["crates", "rust-shared", "Cargo.toml"],
        "[package]\nname = \"shared-app\"\nversion = \"0.1.0\"\nedition = \
         \"2021\"\n\n[dependencies]\nrust-lib = { path = \"../rust-lib\" }\n",
    );
    write_relative(&root, &["crates", "rust-shared", "src", "lib.rs"], "");
    write_relative(
        &root,
        &["crates", "rust-lib", "Cargo.toml"],
        "[package]\nname = \"rust-lib\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write_relative(&root, &["crates", "rust-lib", "src", "lib.rs"], "");
    write_relative(
        &root,
        &["Cargo.lock"],
        "version = 4\n\n[[package]]\nname = \"shared-app\"\nversion = \"0.1.0\"\ndependencies = \
         [\"rust-lib\"]\n\n[[package]]\nname = \"rust-lib\"\nversion = \"0.1.0\"\n",
    );
    write_relative(
        &root,
        &["go.work"],
        "go 1.22\n\nuse (\n\t./apps/go-shared\n\t./packages/go-lib\n)\n",
    );
    write_relative(
        &root,
        &["apps", "go-shared", "go.mod"],
        "module example.com/shared-app\n\ngo 1.22\n",
    );
    write_relative(
        &root,
        &["apps", "go-shared", "main.go"],
        "package main\n\nfunc main() {}\n",
    );
    write_relative(
        &root,
        &["packages", "go-lib", "go.mod"],
        "module example.com/go-lib\n\ngo 1.22\n",
    );
    write_relative(&root, &["packages", "go-lib", "lib.go"], "package golib\n");
    write_relative(
        &root,
        &["pyproject.toml"],
        "[tool.turbo]\nname = \"python-ws\"\n\n[tool.uv.workspace]\nmembers = \
         [\"packages/py-shared\", \"packages/py-lib\"]\n",
    );
    write_relative(
        &root,
        &["packages", "py-shared", "pyproject.toml"],
        "[project]\nname = \"shared-app\"\nversion = \"0.1.0\"\nrequires-python = \">=3.9\"\n",
    );
    write_relative(
        &root,
        &["packages", "py-lib", "pyproject.toml"],
        "[project]\nname = \"py-lib\"\nversion = \"0.1.0\"\nrequires-python = \">=3.9\"\n",
    );

    let loader = RepositoryLoader::new(&all_native_flags());
    let observation = loader.observe_root(&root).unwrap();
    let (lazy_graph, mut plan) = loader
        .load_lazy(observation, LoadOptions::new())
        .await
        .unwrap()
        .into_parts();

    let assert_identities = |graph: &PackageGraph| {
        assert_eq!(
            graph.package_toolchain(&PackageName::from("shared-app")),
            None,
            "a display name shared across toolchains must not keep a bare graph identity"
        );
        let expected_shared: BTreeSet<PackageName> = [
            "javascript:shared-app",
            "rust:shared-app",
            "go:shared-app",
            "python:shared-app",
        ]
        .into_iter()
        .map(PackageName::from)
        .collect();
        let resolved_bare: BTreeSet<PackageName> = graph
            .resolve_package_selector("shared-app")
            .into_iter()
            .collect();
        assert_eq!(resolved_bare, expected_shared);

        for (toolchain, qualified) in [
            (ToolchainId::JAVASCRIPT, "javascript:shared-app"),
            (ToolchainId::RUST, "rust:shared-app"),
            (ToolchainId::GO, "go:shared-app"),
            (ToolchainId::PYTHON, "python:shared-app"),
        ] {
            let name = PackageName::from(qualified);
            assert_eq!(graph.package_toolchain(&name), Some(&toolchain));
            assert_eq!(
                graph.resolve_package_selector(qualified),
                vec![name.clone()]
            );
            assert_eq!(
                graph.package_selectors(&name),
                Some(("shared-app", qualified.to_string()))
            );
        }

        for (toolchain, unique) in [
            (ToolchainId::JAVASCRIPT, "js-lib"),
            (ToolchainId::RUST, "rust-lib"),
            (ToolchainId::GO, "go-lib"),
            (ToolchainId::PYTHON, "py-lib"),
        ] {
            let name = PackageName::from(unique);
            let qualified = format!("{toolchain}:{unique}");
            assert_eq!(graph.package_toolchain(&name), Some(&toolchain));
            assert_eq!(graph.resolve_package_selector(unique), vec![name.clone()]);
            assert_eq!(
                graph.resolve_package_selector(&qualified),
                vec![name.clone()]
            );
            assert_eq!(graph.package_selectors(&name), Some((unique, qualified)));
        }

        assert!(graph.resolve_package_selector("rust:js-lib").is_empty());
        assert!(graph.resolve_package_selector("go:rust-lib").is_empty());
    };

    assert_identities(&lazy_graph);
    assert_eq!(
        lazy_graph.unloaded_scope_owner(&PackageName::from("javascript:shared-app")),
        None
    );
    assert_eq!(
        lazy_graph.unloaded_scope_owner(&PackageName::from("rust:shared-app")),
        Some(&ToolchainId::RUST)
    );
    assert_eq!(
        lazy_graph.unloaded_scope_owner(&PackageName::from("go:shared-app")),
        Some(&ToolchainId::GO)
    );
    assert_eq!(
        lazy_graph.unloaded_scope_owner(&PackageName::from("python:shared-app")),
        Some(&ToolchainId::PYTHON)
    );
    assert_eq!(
        lazy_graph
            .filtering_relationships()
            .transitive_dependencies(&PackageName::from("javascript:shared-app"))
            .unwrap(),
        [PackageName::from("js-lib")]
    );

    let after_rust = plan
        .load(&HashSet::from([ToolchainId::RUST]))
        .await
        .unwrap();
    assert_identities(&after_rust);
    assert_eq!(
        after_rust
            .filtering_relationships()
            .transitive_dependencies(&PackageName::from("rust:shared-app"))
            .unwrap(),
        [PackageName::from("rust-lib")]
    );
    assert_eq!(
        after_rust
            .filtering_relationships()
            .transitive_dependencies(&PackageName::from("javascript:shared-app"))
            .unwrap(),
        [PackageName::from("js-lib")]
    );
    assert_eq!(
        after_rust.unloaded_owners(),
        BTreeSet::from([ToolchainId::GO, ToolchainId::PYTHON])
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn external_npm_dependency_matching_native_package_stays_external() {
    let (_tmp, root) = canonical_tempdir();
    let (_empty_bin, empty_bin_root) = canonical_tempdir();

    write_relative(
        &root,
        &["package.json"],
        r#"{
          "name": "external-npm-with-native",
          "private": true,
          "packageManager": "npm@10.5.0",
          "workspaces": ["packages/js-app", "packages/js-lib"]
        }"#,
    );
    write_relative(
        &root,
        &["packages", "js-app", "package.json"],
        r#"{
          "name": "js-app",
          "version": "0.0.0",
          "dependencies": { "js-lib": "0.0.0", "chalk": "*" }
        }"#,
    );
    write_relative(
        &root,
        &["packages", "js-lib", "package.json"],
        r#"{"name":"js-lib","version":"0.0.0"}"#,
    );

    let write_native_workspaces = |native_name: &str| {
        write_relative(&root, &["go.work"], "go 1.22\n\nuse ./tools/go-chalk\n");
        write_relative(
            &root,
            &["tools", "go-chalk", "go.mod"],
            &format!("module example.com/{native_name}\n\ngo 1.22\n"),
        );
        write_relative(&root, &["tools", "go-chalk", "chalk.go"], "package chalk\n");

        write_relative(
            &root,
            &["Cargo.toml"],
            "[workspace]\nmembers = [\"crates/*\"]\nresolver = \
             \"2\"\n\n[workspace.metadata]\nname = \"rust-ws\"\n",
        );
        write_relative(
            &root,
            &["crates", "rust-chalk", "Cargo.toml"],
            &format!(
                "[package]\nname = \"{native_name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"
            ),
        );
        write_relative(&root, &["crates", "rust-chalk", "src", "lib.rs"], "");

        write_relative(
            &root,
            &["pyproject.toml"],
            "[tool.turbo]\nname = \"py-ws\"\n\n[tool.uv.workspace]\nmembers = \
             [\"tools/py-chalk\"]\n",
        );
        write_relative(
            &root,
            &["tools", "py-chalk", "pyproject.toml"],
            &format!(
                "[project]\nname = \"{native_name}\"\nversion = \"0.1.0\"\nrequires-python = \
                 \">=3.9\"\n"
            ),
        );
    };

    let npm_lockfile = |chalk_version: &str| {
        serde_json::to_string_pretty(&json!({
            "name": "external-npm-with-native",
            "lockfileVersion": 3,
            "requires": true,
            "packages": {
                "": {
                    "name": "external-npm-with-native",
                    "workspaces": ["packages/js-app", "packages/js-lib"]
                },
                "packages/js-app": {
                    "version": "0.0.0",
                    "dependencies": { "js-lib": "0.0.0", "chalk": "*" }
                },
                "packages/js-lib": { "version": "0.0.0" },
                "node_modules/js-app": { "resolved": "packages/js-app", "link": true },
                "node_modules/js-lib": { "resolved": "packages/js-lib", "link": true },
                "node_modules/chalk": {
                    "version": chalk_version,
                    "resolved": format!(
                        "https://registry.npmjs.org/chalk/-/chalk-{chalk_version}.tgz"
                    )
                }
            }
        }))
        .unwrap()
    };

    let loader = RepositoryLoader::new(&all_native_flags())
        .with_probe_env(empty_path_probe_env(&empty_bin_root));
    let js_app = PackageName::from("js-app");
    let js_lib = PackageName::from("js-lib");

    let load_and_inspect = || async {
        let observation = loader.observe_root(&root).unwrap();
        let (graph, plan) = loader
            .load_lazy(observation, LoadOptions::new())
            .await
            .unwrap()
            .into_parts();
        assert_eq!(
            plan.loaded_owners(),
            BTreeSet::from([ToolchainId::JAVASCRIPT])
        );
        assert_eq!(
            graph.unloaded_owners(),
            BTreeSet::from([ToolchainId::GO, ToolchainId::PYTHON, ToolchainId::RUST])
        );
        assert_eq!(
            graph
                .filtering_relationships()
                .transitive_dependencies(&js_app)
                .unwrap(),
            vec![js_lib.clone()],
            "npm chalk must not resolve to any registered native scope"
        );
        let identities: Vec<(String, String)> = graph
            .external_package_identities_for_packages([&js_app])
            .into_iter()
            .map(|id| (id.key().to_string(), id.version().to_string()))
            .collect();
        assert!(
            graph
                .external_package_identities_for_packages([&js_lib])
                .is_empty()
        );
        (graph, identities)
    };

    let lock_5_3_0 = npm_lockfile("5.3.0");
    write_relative(&root, &["package-lock.json"], &lock_5_3_0);
    write_native_workspaces("other-chalk");
    let (_baseline_graph, baseline_identities) = load_and_inspect().await;
    assert!(
        baseline_identities
            .iter()
            .any(|(key, version)| key.contains("chalk") && version == "5.3.0"),
        "expected npm chalk@5.3.0 in baseline identities, got {baseline_identities:?}"
    );

    write_native_workspaces("chalk");
    let (overlapping_graph, overlapping_identities) = load_and_inspect().await;
    assert_eq!(
        overlapping_identities, baseline_identities,
        "registering native packages named chalk must not alter npm chalk resolution"
    );
    assert_eq!(
        overlapping_graph.resolve_package_selector("chalk").len(),
        3,
        "all three native ecosystems registered a scope named chalk"
    );

    let lock_5_4_1 = npm_lockfile("5.4.1");
    write_relative(&root, &["package-lock.json"], &lock_5_4_1);
    let (updated_graph, updated_identities) = load_and_inspect().await;
    assert_ne!(updated_identities, overlapping_identities);
    assert!(
        updated_identities
            .iter()
            .any(|(key, version)| key.contains("chalk") && version == "5.4.1"),
        "expected updated npm chalk@5.4.1, got {updated_identities:?}"
    );

    let read = |path: &AbsoluteSystemPath| fs::read(path.as_std_path()).ok();
    let changed = updated_graph
        .changed_packages_from_lockfile_snapshots(
            AnchoredSystemPath::new("package-lock.json").unwrap(),
            lock_5_3_0.as_bytes(),
            lock_5_4_1.as_bytes(),
            &RepoFiles::new(),
            read,
        )
        .unwrap();
    assert_eq!(
        changed
            .iter()
            .map(|change| change.package.name.as_str())
            .collect::<Vec<_>>(),
        ["js-app"],
        "updating npm chalk must invalidate only js-app, not js-lib or native chalk scopes"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn unselected_toolchains_stay_unloaded_at_registration() {
    let (_tmp, root) = canonical_tempdir();
    let (_empty_bin, empty_bin_root) = canonical_tempdir();

    write_relative(
        &root,
        &["package.json"],
        r#"{
          "name": "unselected-toolchains",
          "private": true,
          "packageManager": "npm@10.5.0",
          "workspaces": ["packages/js-app", "packages/js-lib"]
        }"#,
    );
    write_relative(
        &root,
        &["packages", "js-app", "package.json"],
        r#"{"name":"js-app","version":"0.0.0","dependencies":{"js-lib":"0.0.0"}}"#,
    );
    write_relative(
        &root,
        &["packages", "js-lib", "package.json"],
        r#"{"name":"js-lib","version":"0.0.0"}"#,
    );
    write_relative(
        &root,
        &["Cargo.toml"],
        "[workspace]\nmembers = [\"crates/*\"]\nresolver = \"2\"\n\n[workspace.metadata]\nname = \
         \"rust-ws\"\n",
    );
    write_relative(
        &root,
        &["crates", "rust-app", "Cargo.toml"],
        "[package]\nname = \"rust-app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write_relative(&root, &["crates", "rust-app", "src", "lib.rs"], "");
    write_relative(
        &root,
        &["Cargo.lock"],
        "version = 4\n\n[[package]]\nname = \"rust-app\"\nversion = \"0.1.0\"\n",
    );
    // Include version-sensitive Go replace directives that require `go` if
    // Go were ever loaded eagerly.
    write_relative(
        &root,
        &["go.work"],
        "go 1.22\n\nuse (\n\t./apps/go-api\n\t./packages/go-lib\n\t./packages/go-extra\n)\n",
    );
    write_relative(
        &root,
        &["apps", "go-api", "go.mod"],
        "module example.com/api\n\ngo 1.22\n\nrequire (\n\texample.com/alias \
         v1.0.0\n\texample.com/remote v1.0.0\n)\n\nreplace (\n\texample.com/alias v1.0.0 => \
         ../../packages/go-lib\n\texample.com/alias v1.2.0 => ../../packages/go-extra\n)\n",
    );
    write_relative(
        &root,
        &["apps", "go-api", "main.go"],
        "package main\n\nfunc main() {}\n",
    );
    write_relative(
        &root,
        &["packages", "go-lib", "go.mod"],
        "module example.com/lib\n\ngo 1.22\n",
    );
    write_relative(&root, &["packages", "go-lib", "lib.go"], "package lib\n");
    write_relative(
        &root,
        &["packages", "go-extra", "go.mod"],
        "module example.com/extra\n\ngo 1.22\n",
    );
    write_relative(
        &root,
        &["packages", "go-extra", "extra.go"],
        "package extra\n",
    );
    write_relative(
        &root,
        &["pyproject.toml"],
        "[tool.turbo]\nname = \"py-ws\"\n\n[tool.uv.workspace]\nmembers = [\"packages/py-app\"]\n",
    );
    write_relative(
        &root,
        &["packages", "py-app", "pyproject.toml"],
        "[project]\nname = \"py-app\"\nversion = \"0.1.0\"\nrequires-python = \">=3.9\"\n",
    );

    // Phase 1: Lazy registration succeeds without any native tool on PATH and
    // keeps every native toolchain unloaded.
    let no_tools_loader = RepositoryLoader::new(&all_native_flags())
        .with_probe_env(empty_path_probe_env(&empty_bin_root));
    let observation = no_tools_loader.observe_root(&root).unwrap();
    let (lazy_graph, mut no_tools_plan) = no_tools_loader
        .load_lazy(observation, LoadOptions::new())
        .await
        .unwrap()
        .into_parts();
    assert_eq!(
        no_tools_plan.loaded_owners(),
        BTreeSet::from([ToolchainId::JAVASCRIPT])
    );
    assert_eq!(
        lazy_graph.unloaded_owners(),
        BTreeSet::from([ToolchainId::GO, ToolchainId::PYTHON, ToolchainId::RUST])
    );
    assert_eq!(
        lazy_graph.unloaded_scope_owner(&PackageName::from("js-app")),
        None
    );
    assert_eq!(
        lazy_graph.unloaded_scope_owner(&PackageName::from("rust-app")),
        Some(&ToolchainId::RUST)
    );
    assert_eq!(
        lazy_graph.unloaded_scope_owner(&PackageName::from("api")),
        Some(&ToolchainId::GO)
    );
    assert_eq!(
        lazy_graph.unloaded_scope_owner(&PackageName::from("py-app")),
        Some(&ToolchainId::PYTHON)
    );
    let after_empty_load = no_tools_plan.load(&HashSet::new()).await.unwrap();
    assert_eq!(
        after_empty_load.unloaded_owners(),
        BTreeSet::from([ToolchainId::GO, ToolchainId::PYTHON, ToolchainId::RUST])
    );

    // Phase 2: Selecting Rust loads only Rust; Go and Python remain unloaded
    // and their executables are never invoked.
    #[cfg(unix)]
    let (_trap_dir, trap_log, selective_env) =
        trap_tools_probe_env(&["go", "uv", "python", "python3"]);
    #[cfg(not(unix))]
    let selective_env = ProbeEnv::default();

    let selective_loader = RepositoryLoader::new(&all_native_flags()).with_probe_env(selective_env);
    let observation = selective_loader.observe_root(&root).unwrap();
    let (_graph, mut plan) = selective_loader
        .load_lazy(observation, LoadOptions::new())
        .await
        .unwrap()
        .into_parts();
    let after_rust = plan
        .load(&HashSet::from([ToolchainId::RUST]))
        .await
        .unwrap();
    assert_eq!(
        plan.loaded_owners(),
        BTreeSet::from([ToolchainId::JAVASCRIPT, ToolchainId::RUST])
    );
    assert_eq!(
        after_rust.unloaded_owners(),
        BTreeSet::from([ToolchainId::GO, ToolchainId::PYTHON])
    );
    assert_eq!(
        after_rust.unloaded_scope_owner(&PackageName::from("rust-app")),
        None
    );
    assert_eq!(
        after_rust.unloaded_scope_owner(&PackageName::from("api")),
        Some(&ToolchainId::GO)
    );
    assert_eq!(
        after_rust.unloaded_scope_owner(&PackageName::from("py-app")),
        Some(&ToolchainId::PYTHON)
    );
    #[cfg(unix)]
    assert!(
        !trap_log.exists(),
        "loading Rust must never invoke unselected Go or Python tools, got: {:?}",
        fs::read_to_string(&trap_log)
    );
}
