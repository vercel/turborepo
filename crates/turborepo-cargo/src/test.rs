use std::collections::{HashMap, HashSet};

use turbopath::{AbsoluteSystemPath, AbsoluteSystemPathBuf, IntoUnix};
use turborepo_repository::{
    external_resolution::{ExternalResolutionData, ResolutionCompleteness},
    package_json::DependencyKind,
    relationships::Relationship,
    task_contracts::TaskContract,
    test_support::{
        assert_conformance_dependencies, assert_conformance_scopes, ecosystem_conformance_cases,
        materialize_conformance_files,
    },
    toolchain::{self, DiscoveredPackage, ProbeEnv, RepositoryContributor, ToolchainId},
};

use super::{
    contributor::*, layout::*, metadata::*, resolution::*, static_manifest::*, tasks::*, *,
};

#[test]
fn cargo_domain_constants_are_stable() {
    assert_eq!(RESOLUTION_DOMAIN.as_str(), "cargo");
    assert_eq!(PRUNE_DOMAIN.as_str(), "cargo");
    assert_eq!(CARGO_TOML, "Cargo.toml");
    assert_eq!(CARGO_LOCK, "Cargo.lock");
}

#[test]
fn full_metadata_discovers_only_workspace_members() {
    let (_temp, root) = tempdir_root();
    let member_manifest = root.join_components(&["crates", "member", CARGO_TOML]);
    let metadata = Metadata {
        packages: vec![
            MetadataPackage {
                id: "member 0.1.0 (path+file:///repo/crates/member)".to_string(),
                name: "member".to_string(),
                source: None,
                manifest_path: member_manifest.to_string(),
                dependencies: Vec::new(),
                targets: Vec::new(),
            },
            MetadataPackage {
                id: "registry 1.0.0 (registry+https://example.com/index)".to_string(),
                name: "registry".to_string(),
                source: Some("registry+https://example.com/index".to_string()),
                manifest_path: "/registry/registry-1.0.0/Cargo.toml".to_string(),
                dependencies: Vec::new(),
                targets: Vec::new(),
            },
        ],
        workspace_members: HashSet::from([
            "member 0.1.0 (path+file:///repo/crates/member)".to_string()
        ]),
        target_directory: root.join_component("target").to_string(),
        metadata: serde_json::json!({ "name": "workspace" }),
        resolve: None,
    };

    let workspace = workspace_from_metadata(&root, &metadata).unwrap();
    assert!(workspace.has_packages);
    assert_eq!(workspace.crates.len(), 1);
    assert_eq!(workspace.crates[0].name, "member");
}

/// Cargo's metadata is a toolchain observation; graph interpretation is
/// deterministic and can be tested without running cargo or the CLI.
#[test]
fn metadata_relationships_keep_cycle_closing_dev_inputs_without_task_cycles() {
    let (_temp, root) = tempdir_root();
    let crate_at = |name: &str, dependencies: Vec<(&str, DependencyKind)>| ParsedCrate {
        name: name.to_string(),
        manifest_path: root.join_components(&["crates", name, CARGO_TOML]),
        dependencies: dependencies
            .into_iter()
            .map(|(target, kind)| ResolvedDep {
                target: target.to_string(),
                kind,
            })
            .collect(),
        deliverables: Vec::new(),
        test_targets: Vec::new(),
        manifest_alters_output_layout: false,
    };
    let crates = connect_crates(vec![
        crate_at("app", vec![("lib", DependencyKind::Production)]),
        crate_at("lib", vec![("test-util", DependencyKind::Development)]),
        crate_at("test-util", vec![("lib", DependencyKind::Production)]),
    ]);
    let relation = |name: &str| {
        &crates
            .iter()
            .find(|item| item.name == name)
            .unwrap()
            .relationships
    };
    assert_eq!(
        relation("app"),
        &vec![Relationship::internal("lib", DependencyKind::Production)]
    );
    assert_eq!(
        relation("lib"),
        &vec![Relationship::internal_input(
            "test-util",
            DependencyKind::Development
        )]
    );
    assert_eq!(
        relation("test-util"),
        &vec![Relationship::internal("lib", DependencyKind::Production)]
    );
}

/// A registry dependency redirected to a workspace member by a local
/// `[patch]` has no declared `path`: only Cargo's resolved graph relates
/// the two crates.
#[test]
fn resolved_graph_relates_a_registry_dependency_patched_to_a_member() {
    let (_temp, root) = tempdir_root();
    let app_id = "path+file:///repo/crates/app#0.1.0".to_string();
    let lib_id = "path+file:///repo/crates/lib#0.1.0".to_string();
    let metadata = Metadata {
        packages: vec![
            MetadataPackage {
                id: app_id.clone(),
                name: "app".to_string(),
                source: None,
                manifest_path: root
                    .join_components(&["crates", "app", CARGO_TOML])
                    .to_string(),
                dependencies: vec![MetadataDependency {
                    path: None,
                    kind: None,
                    optional: false,
                }],
                targets: Vec::new(),
            },
            MetadataPackage {
                id: lib_id.clone(),
                name: "lib".to_string(),
                source: None,
                manifest_path: root
                    .join_components(&["crates", "lib", CARGO_TOML])
                    .to_string(),
                dependencies: Vec::new(),
                targets: Vec::new(),
            },
        ],
        workspace_members: HashSet::from([app_id.clone(), lib_id.clone()]),
        target_directory: root.join_component("target").to_string(),
        metadata: serde_json::json!({ "name": "workspace" }),
        resolve: Some(MetadataResolve {
            nodes: vec![
                MetadataResolveNode {
                    id: app_id,
                    deps: vec![MetadataResolveDep {
                        pkg: lib_id.clone(),
                        dep_kinds: vec![MetadataResolveDependencyKind { kind: None }],
                    }],
                },
                MetadataResolveNode {
                    id: lib_id,
                    deps: Vec::new(),
                },
            ],
        }),
    };

    let workspace = workspace_from_metadata(&root, &metadata).unwrap();
    assert!(
        workspace.internal_relationships_resolved,
        "a resolved graph establishes local relationships"
    );
    let app = workspace
        .crates
        .iter()
        .find(|cargo_crate| cargo_crate.name == "app")
        .unwrap();
    assert_eq!(
        app.relationships,
        vec![Relationship::internal("lib", DependencyKind::Production)]
    );
}

/// Resolved edges keep their dependency kinds and drop packages outside
/// the workspace, which the lockfile closure hashes instead.
#[test]
fn resolved_graph_preserves_dependency_kinds_and_skips_external_packages() {
    let (_temp, root) = tempdir_root();
    let app_id = "path+file:///repo/crates/app#0.1.0".to_string();
    let lib_id = "path+file:///repo/crates/lib#0.1.0".to_string();
    let test_util_id = "path+file:///repo/crates/test-util#0.1.0".to_string();
    let registry_id = "registry+https://github.com/rust-lang/crates.io-index#registry@1.0.0";
    let member = |id: &str, name: &str| MetadataPackage {
        id: id.to_string(),
        name: name.to_string(),
        source: None,
        manifest_path: root
            .join_components(&["crates", name, CARGO_TOML])
            .to_string(),
        dependencies: Vec::new(),
        targets: Vec::new(),
    };
    let metadata = Metadata {
        packages: vec![
            member(&app_id, "app"),
            member(&lib_id, "lib"),
            member(&test_util_id, "test-util"),
            MetadataPackage {
                id: registry_id.to_string(),
                name: "registry".to_string(),
                source: Some("registry+https://github.com/rust-lang/crates.io-index".to_string()),
                manifest_path: "/registry/registry-1.0.0/Cargo.toml".to_string(),
                dependencies: Vec::new(),
                targets: Vec::new(),
            },
        ],
        workspace_members: HashSet::from([app_id.clone(), lib_id.clone(), test_util_id.clone()]),
        target_directory: root.join_component("target").to_string(),
        metadata: serde_json::json!({ "name": "workspace" }),
        resolve: Some(MetadataResolve {
            nodes: vec![
                MetadataResolveNode {
                    id: app_id,
                    deps: vec![
                        MetadataResolveDep {
                            pkg: lib_id.clone(),
                            dep_kinds: vec![MetadataResolveDependencyKind { kind: None }],
                        },
                        MetadataResolveDep {
                            pkg: test_util_id.clone(),
                            dep_kinds: vec![MetadataResolveDependencyKind {
                                kind: Some("dev".to_string()),
                            }],
                        },
                        MetadataResolveDep {
                            pkg: registry_id.to_string(),
                            dep_kinds: vec![MetadataResolveDependencyKind { kind: None }],
                        },
                    ],
                },
                MetadataResolveNode {
                    id: lib_id,
                    deps: Vec::new(),
                },
                MetadataResolveNode {
                    id: test_util_id,
                    deps: Vec::new(),
                },
            ],
        }),
    };

    let workspace = workspace_from_metadata(&root, &metadata).unwrap();
    let app = workspace
        .crates
        .iter()
        .find(|cargo_crate| cargo_crate.name == "app")
        .unwrap();
    assert_eq!(
        app.relationships,
        vec![
            Relationship::internal("lib", DependencyKind::Production),
            Relationship::internal("test-util", DependencyKind::Development),
        ]
    );
}

/// Without a resolved graph, manifest-only discovery keeps declared path
/// dependencies and reports the relationships as unresolved.
#[test]
fn unresolved_metadata_falls_back_to_declared_paths() {
    let (_temp, root) = tempdir_root();
    let app_manifest = root.join_components(&["crates", "app", CARGO_TOML]);
    let lib_manifest = root.join_components(&["crates", "lib", CARGO_TOML]);
    let metadata = Metadata {
        packages: vec![
            MetadataPackage {
                id: "path+file:///repo/crates/app#0.1.0".to_string(),
                name: "app".to_string(),
                source: None,
                manifest_path: app_manifest.to_string(),
                dependencies: vec![MetadataDependency {
                    path: Some(root.join_components(&["crates", "lib"]).to_string()),
                    kind: None,
                    optional: false,
                }],
                targets: Vec::new(),
            },
            MetadataPackage {
                id: "path+file:///repo/crates/lib#0.1.0".to_string(),
                name: "lib".to_string(),
                source: None,
                manifest_path: lib_manifest.to_string(),
                dependencies: Vec::new(),
                targets: Vec::new(),
            },
        ],
        workspace_members: HashSet::from([
            "path+file:///repo/crates/app#0.1.0".to_string(),
            "path+file:///repo/crates/lib#0.1.0".to_string(),
        ]),
        target_directory: root.join_component("target").to_string(),
        metadata: serde_json::json!({ "name": "workspace" }),
        resolve: None,
    };

    let workspace = workspace_from_metadata(&root, &metadata).unwrap();
    assert!(!workspace.internal_relationships_resolved);
    let app = workspace
        .crates
        .iter()
        .find(|cargo_crate| cargo_crate.name == "app")
        .unwrap();
    assert_eq!(
        app.relationships,
        vec![Relationship::internal("lib", DependencyKind::Production)]
    );
}

/// A member missing from the resolved graph leaves local relationships
/// unverified even when a graph was reported.
#[test]
fn member_missing_from_resolved_graph_is_unresolved() {
    let (_temp, root) = tempdir_root();
    let app_id = "path+file:///repo/crates/app#0.1.0".to_string();
    let lib_id = "path+file:///repo/crates/lib#0.1.0".to_string();
    let metadata = Metadata {
        packages: vec![
            MetadataPackage {
                id: app_id.clone(),
                name: "app".to_string(),
                source: None,
                manifest_path: root
                    .join_components(&["crates", "app", CARGO_TOML])
                    .to_string(),
                dependencies: Vec::new(),
                targets: Vec::new(),
            },
            MetadataPackage {
                id: lib_id.clone(),
                name: "lib".to_string(),
                source: None,
                manifest_path: root
                    .join_components(&["crates", "lib", CARGO_TOML])
                    .to_string(),
                dependencies: Vec::new(),
                targets: Vec::new(),
            },
        ],
        workspace_members: HashSet::from([app_id.clone(), lib_id.clone()]),
        target_directory: root.join_component("target").to_string(),
        metadata: serde_json::json!({ "name": "workspace" }),
        resolve: Some(MetadataResolve {
            nodes: vec![MetadataResolveNode {
                id: app_id,
                deps: Vec::new(),
            }],
        }),
    };

    let workspace = workspace_from_metadata(&root, &metadata).unwrap();
    assert!(!workspace.internal_relationships_resolved);
}

#[test]
fn crates_register_scoped_tasks() {
    let details = |kind, deliverables| CargoPackageDetails {
        kind,
        deliverables,
        manifest_alters_output_layout: false,
    };
    let deliverable = |name: &str, kind| Deliverable {
        name: name.to_string(),
        kind,
    };
    let verification = ["test", "check", "lint", "format"];

    for entrypoint in [
        details(
            CargoPackageKind::Entrypoint,
            vec![deliverable("ffi", DeliverableKind::Cdylib)],
        ),
        details(
            CargoPackageKind::Entrypoint,
            vec![
                deliverable("one", DeliverableKind::Bin),
                deliverable("two", DeliverableKind::Bin),
            ],
        ),
    ] {
        let tasks = registered_tasks(&entrypoint);
        assert_eq!(
            tasks,
            ["build"]
                .into_iter()
                .chain(verification)
                .collect::<Vec<_>>()
        );
    }

    let binary = details(
        CargoPackageKind::Entrypoint,
        vec![deliverable("app", DeliverableKind::Bin)],
    );
    assert_eq!(
        registered_tasks(&binary),
        ["build", "run", "dev"]
            .into_iter()
            .chain(verification)
            .collect::<Vec<_>>()
    );

    let library = details(CargoPackageKind::Library, Vec::new());
    assert_eq!(
        registered_tasks(&library),
        ["build"]
            .into_iter()
            .chain(verification)
            .collect::<Vec<_>>()
    );
}

fn tempdir_root() -> (tempfile::TempDir, AbsoluteSystemPathBuf) {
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

fn write(root: &AbsoluteSystemPathBuf, rel: &[&str], contents: &str) {
    let path = root.join_components(rel);
    std::fs::create_dir_all(path.parent().unwrap().as_std_path()).unwrap();
    std::fs::write(path.as_std_path(), contents).unwrap();
}

fn generate_lockfile(root: &AbsoluteSystemPath) {
    let output = std::process::Command::new("cargo")
        .arg("generate-lockfile")
        .current_dir(root.as_std_path())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "failed to generate fixture lockfile: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn write_local_dependency_workspace(
    root: &AbsoluteSystemPathBuf,
    dependency_table: &str,
    exclude_local: bool,
) {
    let exclude = if exclude_local {
        "exclude = [\"crates/local\"]\n"
    } else {
        ""
    };
    write(
        root,
        &["Cargo.toml"],
        &format!("[workspace]\nmembers = [\"crates/app\"]\n{exclude}resolver = \"2\"\n"),
    );
    write(
        root,
        &["crates", "app", "Cargo.toml"],
        &format!(
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \
             \"2021\"\n\n{dependency_table}"
        ),
    );
    write(root, &["crates", "app", "src", "main.rs"], "fn main() {}\n");
    write(
        root,
        &["crates", "local", "Cargo.toml"],
        "[package]\nname = \"local\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(root, &["crates", "local", "src", "lib.rs"], "");
    generate_lockfile(root);
}

/// Write a small workspace: `app` (bin) depends on `lib-a` (lib), plus a
/// dev-dep cycle between `lib-a` and `lib-a-test-util`.
fn write_fixture_workspace(root: &AbsoluteSystemPathBuf) {
    write(
        root,
        &["Cargo.toml"],
        "[workspace]\nmembers = [\"crates/*\"]\nresolver = \"2\"\n\n[workspace.metadata]\nname = \
         \"fixture-ws\"\n",
    );
    write(
        root,
        &["crates", "app", "Cargo.toml"],
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \
         \"2021\"\n\n[dependencies]\nlib-a = { path = \"../lib-a\" }\n",
    );
    write(root, &["crates", "app", "src", "main.rs"], "fn main() {}\n");
    write(
        root,
        &["crates", "lib-a", "Cargo.toml"],
        "[package]\nname = \"lib-a\"\nversion = \"0.1.0\"\nedition = \
         \"2021\"\n\n[dev-dependencies]\nlib-a-test-util = { path = \"../lib-a-test-util\" }\n",
    );
    write(root, &["crates", "lib-a", "src", "lib.rs"], "");
    write(
        root,
        &["crates", "lib-a-test-util", "Cargo.toml"],
        "[package]\nname = \"lib-a-test-util\"\nversion = \"0.1.0\"\nedition = \
         \"2021\"\n\n[dependencies]\nlib-a = { path = \"../lib-a\" }\n",
    );
    write(root, &["crates", "lib-a-test-util", "src", "lib.rs"], "");
    write(
        root,
        &["Cargo.lock"],
        r#"version = 4

[[package]]
name = "app"
version = "0.1.0"
dependencies = ["lib-a"]

[[package]]
name = "lib-a"
version = "0.1.0"
dependencies = ["lib-a-test-util"]

[[package]]
name = "lib-a-test-util"
version = "0.1.0"
dependencies = ["lib-a"]
"#,
    );
}

#[test]
fn test_validate_lockfile_rejects_missing_and_stale_files() {
    let (_tmp, root) = tempdir_root();
    write_fixture_workspace(&root);
    let lock_path = root.join_component(CARGO_LOCK);
    let original_lock = lock_path.read_to_string().unwrap();

    validate_lockfile(&root).unwrap();
    assert_eq!(lock_path.read_to_string().unwrap(), original_lock);

    write(
        &root,
        &["crates", "app", "Cargo.toml"],
        "[package]\nname = \"app\"\nversion = \"0.2.0\"\nedition = \
         \"2021\"\n\n[dependencies]\nlib-a = { path = \"../lib-a\" }\n",
    );
    let error = validate_lockfile(&root).unwrap_err();
    assert!(matches!(error, Error::InvalidLockfile { .. }));
    assert_eq!(lock_path.read_to_string().unwrap(), original_lock);

    std::fs::remove_file(lock_path.as_std_path()).unwrap();
    let error = validate_lockfile(&root).unwrap_err();
    assert!(matches!(error, Error::MissingLockfile));
}

#[test]
fn test_validate_lockfile_accepts_automatic_path_member() {
    let (_tmp, root) = tempdir_root();
    write_local_dependency_workspace(
        &root,
        "[dependencies]\nlocal = { path = \"../local\" }\n",
        false,
    );

    validate_lockfile(&root).unwrap();
}

#[test]
fn test_validate_lockfile_rejects_nonmember_path_dependency_kinds() {
    for dependency_table in [
        "[dependencies]\nlocal = { path = \"../local\" }\n",
        "[build-dependencies]\nlocal = { path = \"../local\" }\n",
        "[dev-dependencies]\nlocal = { path = \"../local\" }\n",
        "[target.'cfg(target_os = \"none\")'.dependencies]\nlocal = { path = \"../local\" }\n",
        "[dependencies]\nlocal = { path = \"../local\", optional = true }\n",
    ] {
        let (_tmp, root) = tempdir_root();
        write_local_dependency_workspace(&root, dependency_table, true);

        let error = validate_lockfile(&root).unwrap_err();
        assert!(
            matches!(error, Error::NonMemberLocalPackage { ref name, .. } if name == "local"),
            "unexpected validation result for {dependency_table:?}: {error}"
        );
    }
}

#[test]
fn test_validate_lockfile_rejects_outside_repository_path_dependency() {
    let (_tmp, root) = tempdir_root();
    let repo = root.join_component("repo");
    let outside = root.join_component("outside");
    write(
        &repo,
        &["Cargo.toml"],
        "[workspace]\nmembers = [\"crates/app\"]\nresolver = \"2\"\n",
    );
    write(
        &repo,
        &["crates", "app", "Cargo.toml"],
        &format!(
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \
             \"2021\"\n\n[dependencies]\noutside = {{ path = '{}' }}\n",
            outside.as_str().into_unix()
        ),
    );
    write(
        &repo,
        &["crates", "app", "src", "main.rs"],
        "fn main() {}\n",
    );
    write(
        &outside,
        &["Cargo.toml"],
        "[package]\nname = \"outside\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(&outside, &["src", "lib.rs"], "");
    generate_lockfile(&repo);

    let error = validate_lockfile(&repo).unwrap_err();
    assert!(
        matches!(error, Error::OutsideRepositoryLocalPackage { ref name, .. } if name == "outside"),
        "unexpected validation result: {error}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn test_cargo_toolchain_accepts_root_package() {
    let (_tmp, root) = tempdir_root();
    write(
        &root,
        &["Cargo.toml"],
        "[package]\nname = \"root-package\"\nversion = \"0.1.0\"\nedition = \
         \"2021\"\n\n[workspace]\nmembers = []\nresolver = \"2\"\n\n[workspace.metadata]\nname = \
         \"root-workspace\"\n",
    );
    write(&root, &["src", "lib.rs"], "");
    generate_lockfile(&root);

    let discovered = CargoContributor::new(root).discover_packages().unwrap();
    let names: Vec<_> = discovered
        .packages()
        .iter()
        .filter_map(|package| package.clone().into_parts().name)
        .collect();
    assert_eq!(names, ["root-package", "root-workspace"]);
}

fn output_test_workspace(root: &AbsoluteSystemPath) -> CargoWorkspaceDetails {
    CargoWorkspaceDetails {
        target_directory: root.join_component(TARGET_DIR),
        host_target: Some("x86_64-unknown-linux-gnu".to_string()),
        supported_targets: HashSet::from([
            "x86_64-unknown-linux-gnu".to_string(),
            "aarch64-apple-darwin".to_string(),
            "x86_64-pc-windows-msvc".to_string(),
        ]),
        compiler: Some("fixture compiler".into()),
        repository_config_alters_output_layout: false,
        repository_config_untracked: false,
        external_config_present: false,
        manifest_alters_profile_dirs: false,
        internal_relationships_resolved: true,
    }
}

fn output_test_package() -> CargoPackageDetails {
    CargoPackageDetails {
        kind: CargoPackageKind::Entrypoint,
        deliverables: vec![Deliverable {
            name: "app".to_string(),
            kind: DeliverableKind::Bin,
        }],
        manifest_alters_output_layout: false,
    }
}

#[test]
fn build_state_tracks_compatibility_not_test_selection_or_workspace_edits() {
    let (_tmp, root) = tempdir_root();
    write(&root, &["Cargo.toml"], "[workspace]");
    write(&root, &["Cargo.lock"], "version = 4");
    let workspace = output_test_workspace(&root);
    let package = output_test_package();
    let plan = |command: &std::process::Command| {
        build_state::plan(&root, &workspace, &package, "test", command, "v1")
    };
    let mut test = std::process::Command::new("cargo");
    test.args(["test", "--package=app", "--locked"]);
    let key = plan(&test).unwrap();
    for marker in ["CI", "TF_BUILD"] {
        let mut ci = std::process::Command::new("cargo");
        ci.env_clear().args(test.get_args()).env(marker, "true");
        assert_ne!(key, plan(&ci).unwrap(), "{marker}");
        for (name, value) in [
            ("CARGO_INCREMENTAL", "1"),
            ("CARGO_BUILD_INCREMENTAL", "false"),
        ] {
            let mut local = std::process::Command::new("cargo");
            local.args(test.get_args()).env(name, value);
            ci.env(name, value);
            assert_eq!(plan(&local).unwrap(), plan(&ci).unwrap(), "{name}");
            ci.env_remove(name);
        }
    }
    let (_other, other) = tempdir_root();
    write(&other, &["Cargo.toml"], "[workspace]");
    write(&other, &["Cargo.lock"], "version = 4");
    let relocated = build_state::plan(
        &other,
        &output_test_workspace(&other),
        &package,
        "test",
        &test,
        "v1",
    )
    .unwrap();
    assert_eq!(key.key, relocated.key);
    write(&root, &["src", "lib.rs"], "// changed");
    test.args(["--", "different_test"]);
    assert_eq!(key, plan(&test).unwrap());
    test.env("RUSTFLAGS", "-C opt-level=2");
    assert_ne!(key, plan(&test).unwrap());
    test.env("CARGO_NET_OFFLINE", "true");
    assert!(plan(&test).unwrap().offline);
    let mut build = std::process::Command::new("cargo");
    build.args(["build", "--package=app", "--locked", "--release"]);
    let release = build_state::plan(&root, &workspace, &package, "build", &build, "v1").unwrap();
    assert_ne!(key, release);
    write(&root, &["Cargo.lock"], "version = 4\n# changed");
    assert_ne!(
        release,
        build_state::plan(&root, &workspace, &package, "build", &build, "v1").unwrap()
    );
    build.arg("--target-dir=other");
    assert!(build_state::plan(&root, &workspace, &package, "build", &build, "v1").is_none());
    assert_ne!(
        plan(&test),
        build_state::plan(&root, &workspace, &package, "test", &test, "v2")
    );
    for var in ["RUSTC_WRAPPER", "SCCACHE_DIR", "CARGO_BUILD_RUSTC_WRAPPER"] {
        let mut custom = std::process::Command::new("cargo");
        custom
            .args(["test", "--package=app", "--locked"])
            .env(var, "user-setting");
        assert!(plan(&custom).is_none());
    }
    write(&root, &["target", "debug", "live"], "existing state");
    assert!(plan(&test).is_none());
}

fn workspace_with_config_influence(
    root: &AbsoluteSystemPathBuf,
    influence: &CargoConfigInfluence,
) -> CargoWorkspaceDetails {
    let mut workspace = output_test_workspace(root);
    workspace.repository_config_alters_output_layout = influence.repository_alters_output_layout;
    workspace.repository_config_untracked = influence.repository_config_untracked;
    workspace.external_config_present = influence.external_present;
    workspace
}

fn derived_build_io(
    root: &AbsoluteSystemPathBuf,
    workspace: CargoWorkspaceDetails,
    environment: &toolchain::TaskIOEnvironment,
) -> toolchain::DerivedTaskIO {
    let contributor = CargoContributor::new(root.clone());
    let package = task_context(&contributor, root, "app", "crates/app");
    let contract = CargoTaskContract::new(root.clone(), output_test_package(), Some(workspace));
    let args: [String; 0] = [];
    contract
        .derived_task_io(
            &package,
            "build",
            "../..",
            &[],
            true,
            &toolchain::TaskIOContext {
                task_args: Some(&args),
                environment,
            },
        )
        .unwrap()
}

fn assert_untracked_repository_config_io(
    root: &AbsoluteSystemPathBuf,
    influence: &CargoConfigInfluence,
) {
    let io = derived_build_io(
        root,
        workspace_with_config_influence(root, influence),
        &toolchain::TaskIOEnvironment::default(),
    );
    assert_eq!(io.input_safety, toolchain::DerivedInputSafety::Untracked);
    assert_eq!(io.outputs, toolchain::DerivedOutputs::Unavailable);
    assert_eq!(
        io.cache_reason.as_deref(),
        Some("repository Cargo configuration cannot be hashed safely")
    );
    assert!(
        io.input_globs.iter().all(|input| {
            !input.ends_with(".cargo/config.toml") && !input.ends_with(".cargo/config")
        }),
        "unsafe repository config must not be a hash input: {:?}",
        io.input_globs
    );
}

#[test]
fn test_location_only_environment_is_projected_but_not_hashed_verbatim() {
    for variable in [
        "CARGO_BUILD_ARTIFACT_DIR",
        "CARGO_BUILD_TARGET_DIR",
        "CARGO_HOME",
        "CARGO_TARGET_DIR",
        "RUSTUP_HOME",
    ] {
        assert!(!HASHED_ENV_VARS.contains(&variable));
        assert!(TASK_IO_ENV_VARS.contains(&variable));
    }
}

#[test]
fn test_rustup_selector_and_location_environment_are_classified() {
    assert!(HASHED_ENV_VARS.contains(&"RUSTUP_TOOLCHAIN"));
    assert!(TASK_IO_ENV_VARS.contains(&"RUSTUP_TOOLCHAIN"));
    assert!(!HASHED_ENV_VARS.contains(&"RUSTUP_HOME"));
    assert!(TASK_IO_ENV_VARS.contains(&"RUSTUP_HOME"));
    assert!(!HASHED_ENV_VARS.contains(&"RUSTUP_DIST_SERVER"));
    assert!(!TASK_IO_ENV_VARS.contains(&"RUSTUP_UPDATE_ROOT"));
}

#[test]
fn test_cargo_output_arguments_resolve_profiles_and_selectors() {
    for (args, expected) in [
        (vec![], Some("debug")),
        (vec!["--release"], Some("release")),
        (vec!["-r"], Some("release")),
        (vec!["--profile", "dev"], Some("debug")),
        (vec!["--profile=test"], Some("debug")),
        (vec!["--profile=release"], Some("release")),
        (vec!["--profile", "bench"], Some("release")),
        (vec!["--profile=ci"], Some("ci")),
    ] {
        let args = args.into_iter().map(str::to_string).collect::<Vec<_>>();
        assert_eq!(
            cargo_output_arguments(&args)
                .map(|arguments| arguments.profile)
                .as_deref(),
            expected
        );
    }
    let selectors = [
        "--target=aarch64-apple-darwin".to_string(),
        "--target-dir".to_string(),
        "build-target".to_string(),
    ];
    assert_eq!(
        cargo_output_arguments(&selectors),
        Some(CargoOutputArguments {
            profile: "debug".to_string(),
            target: Some("aarch64-apple-darwin".to_string()),
            target_directory: Some("build-target".to_string()),
        })
    );
    for args in [
        vec!["--release", "--profile=ci"],
        vec!["--profile=ci", "--profile=dev"],
        vec!["--release", "--release"],
        vec!["--profile=../release"],
        vec!["--target=one", "--target=two"],
        vec!["--target-dir=one", "--target-dir=two"],
    ] {
        let args = args.into_iter().map(str::to_string).collect::<Vec<_>>();
        assert_eq!(cargo_output_arguments(&args), None);
    }
}

#[test]
fn test_cargo_output_arguments_accept_only_known_neutral_flags() {
    let neutral = [
        "--all-features",
        "--features=one,two",
        "-vv",
        "--jobs=2",
        "--message-format=json",
        "--timings=html",
    ]
    .into_iter()
    .map(str::to_string)
    .collect::<Vec<_>>();
    assert_eq!(
        cargo_output_arguments(&neutral)
            .map(|arguments| arguments.profile)
            .as_deref(),
        Some("debug")
    );
    assert_eq!(
        cargo_output_arguments(&["--future-layout-control".to_string()]),
        None
    );
}

#[test]
fn test_cargo_deliverable_basenames_are_platform_exact() {
    let deliverable = |kind| Deliverable {
        name: "app".to_string(),
        kind,
    };
    for (kind, platform, expected) in [
        (DeliverableKind::Bin, CargoTargetPlatform::Unix, "app"),
        (DeliverableKind::Bin, CargoTargetPlatform::Apple, "app"),
        (
            DeliverableKind::Bin,
            CargoTargetPlatform::WindowsMsvc,
            "app.exe",
        ),
        (
            DeliverableKind::Bin,
            CargoTargetPlatform::WindowsGnu,
            "app.exe",
        ),
        (
            DeliverableKind::Cdylib,
            CargoTargetPlatform::Unix,
            "libapp.so",
        ),
        (
            DeliverableKind::Cdylib,
            CargoTargetPlatform::Apple,
            "libapp.dylib",
        ),
        (
            DeliverableKind::Cdylib,
            CargoTargetPlatform::WindowsMsvc,
            "app.dll",
        ),
        (
            DeliverableKind::Cdylib,
            CargoTargetPlatform::WindowsGnu,
            "app.dll",
        ),
        (
            DeliverableKind::Staticlib,
            CargoTargetPlatform::Unix,
            "libapp.a",
        ),
        (
            DeliverableKind::Staticlib,
            CargoTargetPlatform::Apple,
            "libapp.a",
        ),
        (
            DeliverableKind::Staticlib,
            CargoTargetPlatform::WindowsMsvc,
            "app.lib",
        ),
        (
            DeliverableKind::Staticlib,
            CargoTargetPlatform::WindowsGnu,
            "libapp.a",
        ),
    ] {
        assert_eq!(deliverable_basename(&deliverable(kind), platform), expected);
    }
    assert_eq!(
        target_platform("x86_64-unknown-linux-gnu"),
        Some(CargoTargetPlatform::Unix)
    );
    assert_eq!(
        target_platform("aarch64-apple-darwin"),
        Some(CargoTargetPlatform::Apple)
    );
    assert_eq!(
        target_platform("x86_64-pc-windows-msvc"),
        Some(CargoTargetPlatform::WindowsMsvc)
    );
    assert_eq!(
        target_platform("x86_64-pc-windows-gnu"),
        Some(CargoTargetPlatform::WindowsGnu)
    );
    assert_eq!(target_platform("custom-target.json"), None);
    assert_eq!(target_platform("thumbv7em-none-eabihf"), None);
}

#[test]
fn test_cargo_output_paths_are_exact_and_have_no_wildcards() {
    let outputs = deliverable_output_paths(
        "../../target",
        None,
        "release",
        CargoTargetPlatform::Unix,
        &[Deliverable {
            name: "app".to_string(),
            kind: DeliverableKind::Bin,
        }],
    );
    assert_eq!(outputs, ["../../target/release/app"]);
    assert!(outputs.iter().all(|output| !output.contains('*')));
    let targeted = deliverable_output_paths(
        "../../artifacts",
        Some("x86_64-pc-windows-msvc"),
        "debug",
        CargoTargetPlatform::WindowsMsvc,
        &[Deliverable {
            name: "app".to_string(),
            kind: DeliverableKind::Bin,
        }],
    );
    assert_eq!(
        targeted,
        ["../../artifacts/x86_64-pc-windows-msvc/debug/app.exe"]
    );
    assert!(targeted.iter().all(|output| !output.contains('*')));
}

#[test]
fn test_cargo_output_layout_resolves_target_and_directory_precedence() {
    let (_tmp, root) = tempdir_root();
    let workspace = output_test_workspace(&root);
    let package = output_test_package();
    let empty_environment = toolchain::TaskIOEnvironment::default();
    let default_args = ["--release".to_string()];
    let default_context = toolchain::TaskIOContext {
        task_args: Some(&default_args),
        environment: &empty_environment,
    };
    assert_eq!(
        cargo_output_layout(&root, &workspace, &package, &default_context),
        Some(CargoOutputLayout {
            profile: "release".to_string(),
            target: None,
            target_directory: root.join_component(TARGET_DIR),
        })
    );

    let environment = toolchain::TaskIOEnvironment::new(HashMap::from([
        (
            "CARGO_BUILD_TARGET".to_string(),
            "aarch64-apple-darwin".to_string(),
        ),
        ("CARGO_TARGET_DIR".to_string(), "env-target".to_string()),
    ]));
    let environment_context = toolchain::TaskIOContext {
        task_args: None,
        environment: &environment,
    };
    assert_eq!(
        cargo_output_layout(&root, &workspace, &package, &environment_context),
        Some(CargoOutputLayout {
            profile: "debug".to_string(),
            target: Some("aarch64-apple-darwin".to_string()),
            target_directory: root.join_component("env-target"),
        })
    );

    let absolute_target_environment = toolchain::TaskIOEnvironment::new(HashMap::from([
        (
            "CARGO_BUILD_TARGET".to_string(),
            "aarch64-apple-darwin".to_string(),
        ),
        (
            "CARGO_TARGET_DIR".to_string(),
            root.join_component("env-target").to_string(),
        ),
    ]));
    assert_eq!(
        cargo_output_layout(
            &root,
            &workspace,
            &package,
            &toolchain::TaskIOContext {
                task_args: None,
                environment: &absolute_target_environment,
            },
        ),
        cargo_output_layout(&root, &workspace, &package, &environment_context),
        "equivalent target directories project the same output path",
    );

    let cli_args = [
        "--release".to_string(),
        "--target=x86_64-pc-windows-msvc".to_string(),
        "--target-dir=cli-target".to_string(),
    ];
    let cli_context = toolchain::TaskIOContext {
        task_args: Some(&cli_args),
        environment: &environment,
    };
    assert_eq!(
        cargo_output_layout(&root, &workspace, &package, &cli_context),
        Some(CargoOutputLayout {
            profile: "release".to_string(),
            target: Some("x86_64-pc-windows-msvc".to_string()),
            target_directory: root.join_component("cli-target"),
        })
    );
}

#[test]
fn test_cargo_output_contract_projects_profiles_targets_and_directory_precedence() {
    let (_tmp, root) = tempdir_root();
    let contributor = CargoContributor::new(root.clone());
    let package_context = task_context(&contributor, &root, "app", "crates/app");
    let mut workspace = output_test_workspace(&root);
    workspace.target_directory = root.join_component("config-target");
    let contract = CargoTaskContract::new(root.clone(), output_test_package(), Some(workspace));

    for (args, env, expected) in [
        (vec![], vec![], "../../config-target/debug/app"),
        (vec!["--release"], vec![], "../../config-target/release/app"),
        (
            vec!["--profile=test"],
            vec![],
            "../../config-target/debug/app",
        ),
        (
            vec!["--profile=bench"],
            vec![],
            "../../config-target/release/app",
        ),
        (vec!["--profile=ci"], vec![], "../../config-target/ci/app"),
        (
            vec![],
            vec![("CARGO_TARGET_DIR", "env-target")],
            "../../env-target/debug/app",
        ),
        (
            vec!["--target-dir=cli-target"],
            vec![("CARGO_TARGET_DIR", "env-target")],
            "../../cli-target/debug/app",
        ),
        (
            vec![],
            vec![("CARGO_BUILD_TARGET", "aarch64-apple-darwin")],
            "../../config-target/aarch64-apple-darwin/debug/app",
        ),
        (
            vec!["--target=x86_64-pc-windows-msvc"],
            vec![("CARGO_BUILD_TARGET", "aarch64-apple-darwin")],
            "../../config-target/x86_64-pc-windows-msvc/debug/app.exe",
        ),
    ] {
        let args = args.into_iter().map(str::to_string).collect::<Vec<_>>();
        let environment = toolchain::TaskIOEnvironment::new(
            env.into_iter()
                .map(|(name, value)| (name.to_string(), value.to_string()))
                .collect(),
        );
        let io = contract
            .derived_task_io(
                &package_context,
                "build",
                "../..",
                &[],
                true,
                &toolchain::TaskIOContext {
                    task_args: Some(&args),
                    environment: &environment,
                },
            )
            .unwrap();
        assert_eq!(
            io.outputs,
            toolchain::DerivedOutputs::Resolved(vec![expected.to_string()]),
            "args={args:?}, environment={environment:?}",
        );
    }
}

#[test]
fn test_cargo_output_layout_fails_closed_for_unsupported_controls() {
    let (_tmp, root) = tempdir_root();
    let workspace = output_test_workspace(&root);
    let package = output_test_package();
    let empty_environment = toolchain::TaskIOEnvironment::default();

    for name in [
        "CARGO_BUILD_TARGET_DIR",
        "CARGO_BUILD_ARTIFACT_DIR",
        "RUSTC",
        "CARGO_BUILD_RUSTC",
        "CARGO_PROFILE_CI_DIR_NAME",
    ] {
        let environment = toolchain::TaskIOEnvironment::new(HashMap::from([(
            name.to_string(),
            "configured".to_string(),
        )]));
        let context = toolchain::TaskIOContext {
            task_args: None,
            environment: &environment,
        };
        assert_eq!(
            cargo_output_layout(&root, &workspace, &package, &context),
            None
        );
    }

    let contributor = CargoContributor::new(root.clone());
    let package_context = task_context(&contributor, &root, "app", "crates/app");
    let contract = CargoTaskContract::new(root.clone(), package.clone(), Some(workspace.clone()));
    for name in [
        "CARGO_BUILD_TARGET_DIR",
        "CARGO_BUILD_ARTIFACT_DIR",
        "RUSTC",
        "CARGO_BUILD_RUSTC",
        "CARGO_PROFILE_CI_DIR_NAME",
    ] {
        let environment = toolchain::TaskIOEnvironment::new(HashMap::from([(
            name.to_string(),
            "configured".to_string(),
        )]));
        let io = contract
            .derived_task_io(
                &package_context,
                "build",
                "../..",
                &[],
                true,
                &toolchain::TaskIOContext {
                    task_args: None,
                    environment: &environment,
                },
            )
            .unwrap();
        assert_eq!(io.outputs, toolchain::DerivedOutputs::Unavailable, "{name}");
    }

    for args in [
        vec!["--target=thumbv7em-none-eabihf".to_string()],
        vec!["--target=custom-target.json".to_string()],
        vec!["--target-dir=../outside".to_string()],
        vec!["--config=build.target-dir='other'".to_string()],
        vec!["--future-layout-control".to_string()],
    ] {
        let context = toolchain::TaskIOContext {
            task_args: Some(&args),
            environment: &empty_environment,
        };
        assert_eq!(
            cargo_output_layout(&root, &workspace, &package, &context),
            None
        );
    }

    let mut unsafe_workspace = workspace.clone();
    unsafe_workspace.repository_config_untracked = true;
    let context = toolchain::TaskIOContext {
        task_args: None,
        environment: &empty_environment,
    };
    assert_eq!(
        cargo_output_layout(&root, &unsafe_workspace, &package, &context),
        None
    );
}

#[test]
fn test_target_directory_containment_rejects_absolute_and_lexical_escapes() {
    let (_tmp, root) = tempdir_root();
    assert!(target_directory_within_repo(
        &root,
        &root.join_components(&["new", "target"])
    ));

    let outside = tempfile::tempdir().unwrap();
    let outside_path = AbsoluteSystemPathBuf::new(
        dunce::canonicalize(outside.path())
            .unwrap()
            .to_string_lossy()
            .to_string(),
    )
    .unwrap();
    assert!(!target_directory_within_repo(&root, &outside_path));

    #[cfg(unix)]
    {
        let alias = root.join_component("root-alias");
        std::os::unix::fs::symlink(&root, &alias).unwrap();
        let aliased_target = alias.join_components(&["new", "target"]);
        assert_eq!(
            normalize_target_directory(&root, &aliased_target),
            Some(root.join_components(&["new", "target"]))
        );
    }

    #[cfg(windows)]
    {
        let other_drive = if root
            .as_str()
            .get(..2)
            .is_some_and(|drive| drive.eq_ignore_ascii_case("C:"))
        {
            "D:"
        } else {
            "C:"
        };
        let other_root = AbsoluteSystemPathBuf::new(format!(r"{other_drive}\outside")).unwrap();
        assert!(!target_directory_within_repo(&root, &other_root));
    }
}

#[cfg(unix)]
#[test]
fn test_target_directory_containment_rejects_symlink_escapes() {
    let (_tmp, root) = tempdir_root();
    let outside = tempfile::tempdir().unwrap();
    let escape = root.join_component("escape");
    std::os::unix::fs::symlink(outside.path(), escape.as_std_path()).unwrap();
    assert!(!target_directory_within_repo(
        &root,
        &escape.join_component("target")
    ));
    let environment = toolchain::TaskIOEnvironment::new(HashMap::from([(
        "CARGO_TARGET_DIR".to_string(),
        "escape/build".to_string(),
    )]));
    let io = derived_build_io(&root, output_test_workspace(&root), &environment);
    assert_eq!(io.outputs, toolchain::DerivedOutputs::Unavailable);
    assert_eq!(io.input_safety, toolchain::DerivedInputSafety::Tracked);

    let contained = root.join_component("contained");
    std::fs::create_dir_all(contained.as_std_path()).unwrap();
    let link = root.join_component("contained-link");
    std::os::unix::fs::symlink(contained.as_std_path(), link.as_std_path()).unwrap();
    assert!(target_directory_within_repo(
        &root,
        &link.join_component("target")
    ));
}

/// Without Cargo's resolved package graph, a registry dependency patched
/// to a local member cannot be discovered, so automatic caching must not
/// assume the dependency closure is complete.
#[test]
fn test_unresolved_internal_relationships_disable_automatic_caching() {
    let (_tmp, root) = tempdir_root();
    let mut workspace = output_test_workspace(&root);
    workspace.internal_relationships_resolved = false;
    let io = derived_build_io(&root, workspace, &toolchain::TaskIOEnvironment::default());
    assert_eq!(io.input_safety, toolchain::DerivedInputSafety::Untracked);
    assert_eq!(
        io.cache_reason.as_deref(),
        Some(
            "Cargo's resolved package graph is unavailable, so local crate dependencies cannot be \
             verified"
        )
    );
    assert_eq!(
        io.outputs,
        toolchain::DerivedOutputs::Resolved(vec!["../../target/debug/app".to_string()])
    );
}

#[test]
fn test_manifest_layout_controls_are_detected() {
    let (_tmp, root) = tempdir_root();
    let manifest = root.join_component(CARGO_TOML);
    for contents in [
        "cargo-features = [\"different-binary-name\"]\n\n[[bin]]\nname = \"app\"\nfilename = \
         \"renamed\"\n",
        "cargo-features = [\"per-package-target\"]\n\n[package]\nname = \"app\"\nversion = \
         \"0.1.0\"\n",
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\ndefault-target = \"host\"\n",
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nforced-target = \"host\"\n",
    ] {
        write(&root, &[CARGO_TOML], contents);
        assert!(manifest_alters_output_layout(&manifest));
    }
    write(
        &root,
        &[CARGO_TOML],
        "[workspace]\nmembers = []\n\n[profile.ci]\ninherits = \"dev\"\ndir-name = \"ci-output\"\n",
    );
    assert!(manifest_alters_profile_dirs(&root));
}

#[test]
fn test_cargo_output_contract_fails_closed_for_config_and_manifest_layout() {
    let (_tmp, root) = tempdir_root();
    let contributor = CargoContributor::new(root.clone());
    let package_context = task_context(&contributor, &root, "app", "crates/app");
    let environment = toolchain::TaskIOEnvironment::default();
    let assert_unavailable = |workspace: CargoWorkspaceDetails, package: CargoPackageDetails| {
        let io = CargoTaskContract::new(root.clone(), package, Some(workspace))
            .derived_task_io(
                &package_context,
                "build",
                "../..",
                &[],
                true,
                &toolchain::TaskIOContext {
                    task_args: None,
                    environment: &environment,
                },
            )
            .unwrap();
        assert_eq!(io.outputs, toolchain::DerivedOutputs::Unavailable);
        assert_eq!(io.input_safety, toolchain::DerivedInputSafety::Tracked);
        assert!(
            io.input_globs
                .iter()
                .any(|input| input.ends_with(".cargo/config.toml")),
            "tracked output-layout config must remain a task input: {:?}",
            io.input_globs
        );
    };

    for config in [
        "[build]\ntarget = \"x86_64-unknown-linux-gnu\"\n",
        "[build]\nartifact-dir = \"artifact-copy\"\n",
        "[profile.ci]\ninherits = \"dev\"\ndir-name = \"profile-output\"\n",
    ] {
        write(&root, &[".cargo", "config.toml"], config);
        let influence = cargo_config_influence(&root, &CargoHomeEnvironment::default());
        assert!(influence.repository_alters_output_layout, "{config}");
        let mut workspace = output_test_workspace(&root);
        workspace.repository_config_alters_output_layout =
            influence.repository_alters_output_layout;
        assert_unavailable(workspace, output_test_package());
    }

    for manifest in [
        "cargo-features = [\"per-package-target\"]\n[package]\nname = \"app\"\ndefault-target = \
         \"x86_64-unknown-linux-gnu\"\n",
        "cargo-features = [\"different-binary-name\"]\n[[bin]]\nname = \"app\"\nfilename = \
         \"renamed-app\"\n",
    ] {
        write(&root, &["crates", "app", CARGO_TOML], manifest);
        let mut package = output_test_package();
        package.manifest_alters_output_layout =
            manifest_alters_output_layout(&root.join_components(&["crates", "app", CARGO_TOML]));
        assert!(package.manifest_alters_output_layout, "{manifest}");
        assert_unavailable(output_test_workspace(&root), package);
    }
    write(
        &root,
        &[CARGO_TOML],
        "[workspace]\nmembers = []\n[profile.ci]\ninherits = \"dev\"\ndir-name = \
         \"profile-output\"\n",
    );
    let mut workspace = output_test_workspace(&root);
    workspace.manifest_alters_profile_dirs = manifest_alters_profile_dirs(&root);
    assert!(workspace.manifest_alters_profile_dirs);
    assert_unavailable(workspace, output_test_package());
}

#[test]
fn test_repository_and_external_config_influence_is_detected() {
    let (_tmp, root) = tempdir_root();
    let repo = root.join_component("repo");
    std::fs::create_dir_all(repo.as_std_path()).unwrap();
    write(
        &repo,
        &[".cargo", "config.toml"],
        "[build]\ntarget-dir = \"configured-target\"\n",
    );
    assert!(
        !cargo_config_influence(&repo, &CargoHomeEnvironment::default())
            .repository_alters_output_layout
    );
    write(
        &repo,
        &[".cargo", "config.toml"],
        "[build]\ntarget = \"x86_64-unknown-linux-gnu\"\n",
    );
    assert!(
        cargo_config_influence(&repo, &CargoHomeEnvironment::default())
            .repository_alters_output_layout
    );
    write(
        &repo,
        &[".cargo", "config.toml"],
        "include = \"other-config.toml\"\n",
    );
    let influence = cargo_config_influence(&repo, &CargoHomeEnvironment::default());
    assert!(influence.repository_config_untracked);
    assert_untracked_repository_config_io(&repo, &influence);
    write(&root, &[".cargo", "config.toml"], "[net]\nretry = 2\n");
    assert!(cargo_config_influence(&repo, &CargoHomeEnvironment::default()).external_present);
}

#[test]
fn cargo_home_config_marks_derived_inputs_untracked() {
    let (_tmp, root) = tempdir_root();
    let repo = root.join_component("repo");
    let cargo_home = root.join_component("external-cargo-home");
    std::fs::create_dir_all(repo.as_std_path()).unwrap();
    std::fs::create_dir_all(cargo_home.as_std_path()).unwrap();
    cargo_home
        .join_component("config.toml")
        .create_with_contents("[build]\ntarget-dir = \"cargo-home-target\"\n")
        .unwrap();

    let cargo_home_environment = CargoHomeEnvironment {
        cargo_home: Some(cargo_home.as_std_path().as_os_str().to_owned()),
        ..Default::default()
    };
    let influence = cargo_config_influence(&repo, &cargo_home_environment);
    assert!(influence.external_present);
    let task_environment = toolchain::TaskIOEnvironment::new(HashMap::from([(
        "CARGO_HOME".to_string(),
        cargo_home.to_string(),
    )]));
    let io = derived_build_io(
        &repo,
        workspace_with_config_influence(&repo, &influence),
        &task_environment,
    );

    assert_eq!(io.input_safety, toolchain::DerivedInputSafety::Untracked);
    assert_eq!(io.outputs, toolchain::DerivedOutputs::Unavailable);
    assert_eq!(
        io.cache_reason.as_deref(),
        Some("Cargo configuration outside the repository is not included in the task hash")
    );
    assert!(
        io.input_globs
            .iter()
            .all(|input| !input.contains(cargo_home.as_str()))
    );
}

#[cfg(unix)]
#[test]
fn test_escaping_repository_config_is_detected() {
    let (_tmp, root) = tempdir_root();
    let repo = root.join_component("repo");
    std::fs::create_dir_all(repo.join_component(".cargo").as_std_path()).unwrap();
    let outside = root.join_component("outside.toml");
    outside
        .create_with_contents("[build]\ntarget = \"host\"\n")
        .unwrap();
    std::os::unix::fs::symlink(
        outside.as_std_path(),
        repo.join_components(&[".cargo", "config.toml"])
            .as_std_path(),
    )
    .unwrap();
    let influence = cargo_config_influence(&repo, &CargoHomeEnvironment::default());
    assert!(influence.repository_alters_output_layout);
    assert!(influence.repository_config_untracked);
    assert_untracked_repository_config_io(&repo, &influence);
}

#[cfg(unix)]
#[test]
fn test_internal_repository_config_symlink_is_untracked() {
    let (_tmp, root) = tempdir_root();
    let repo = root.join_component("repo");
    std::fs::create_dir_all(repo.join_component(".cargo").as_std_path()).unwrap();
    let target = repo.join_component("cargo-config.toml");
    target.create_with_contents("[net]\nretry = 2\n").unwrap();
    std::os::unix::fs::symlink(
        target.as_std_path(),
        repo.join_components(&[".cargo", "config.toml"])
            .as_std_path(),
    )
    .unwrap();

    let influence = cargo_config_influence(&repo, &CargoHomeEnvironment::default());
    assert!(!influence.repository_alters_output_layout);
    assert!(influence.repository_config_untracked);
    assert_untracked_repository_config_io(&repo, &influence);
}

#[cfg(unix)]
#[test]
fn test_config_beneath_symlinked_cargo_directory_is_untracked() {
    let (_tmp, root) = tempdir_root();
    let repo = root.join_component("repo");
    std::fs::create_dir_all(repo.as_std_path()).unwrap();
    let cargo_target = repo.join_component("cargo-config");
    std::fs::create_dir_all(cargo_target.as_std_path()).unwrap();
    cargo_target
        .join_component("config.toml")
        .create_with_contents("[net]\nretry = 2\n")
        .unwrap();
    std::os::unix::fs::symlink(
        cargo_target.as_std_path(),
        repo.join_component(".cargo").as_std_path(),
    )
    .unwrap();

    let influence = cargo_config_influence(&repo, &CargoHomeEnvironment::default());
    assert!(!influence.repository_alters_output_layout);
    assert!(influence.repository_config_untracked);
    assert_untracked_repository_config_io(&repo, &influence);
}

#[test]
fn test_cargo_home_reads_managed_probe_env_before_process_env() {
    let (_tmp, root) = tempdir_root();
    let repo = root.join_component("repo");
    let managed_cargo_home = root.join_component("managed-cargo");
    std::fs::create_dir_all(repo.as_std_path()).unwrap();
    std::fs::create_dir_all(managed_cargo_home.as_std_path()).unwrap();

    let probe_env = ProbeEnv::from_managed_overrides([(
        "CARGO_HOME".to_string(),
        managed_cargo_home.to_string(),
    )]);
    let startup = CargoHomeEnvironment::from_probe_env(&probe_env);
    assert_eq!(
        startup.cargo_home.as_deref(),
        Some(managed_cargo_home.as_std_path().as_os_str())
    );
    assert!(!cargo_config_influence(&repo, &startup).external_present);

    managed_cargo_home
        .join_component("config.toml")
        .create_with_contents("[net]\nretry = 2\n")
        .unwrap();
    assert!(cargo_config_influence(&repo, &startup).external_present);
}

#[cfg(unix)]
#[test]
fn test_non_utf8_cargo_home_path_is_preserved() {
    use std::os::unix::ffi::OsStringExt;

    let (_tmp, root) = tempdir_root();
    let relative = std::ffi::OsString::from_vec(b"cargo-\xff".to_vec());
    let environment = CargoHomeEnvironment {
        cargo_home: Some(relative.clone()),
        ..Default::default()
    };
    assert_eq!(
        cargo_home_candidates(&root, &environment, false),
        [root.as_std_path().join(relative)]
    );
}

#[test]
fn test_parse_rustc_identity_includes_host() {
    let identity = parse_rustc_identity(
        b"rustc 1.96.0-nightly (f5eca4fcf 2026-04-09)\n\
binary: rustc\n\
commit-hash: f5eca4fcf\n\
host: aarch64-apple-darwin\n\
release: 1.96.0-nightly\n",
    )
    .unwrap();

    assert_eq!(identity.key, "rustc");
    assert_eq!(
        identity.version,
        concat!(
            "rustc 1.96.0-nightly (f5eca4fcf 2026-04-09)\n",
            "binary: rustc\n",
            "commit-hash: f5eca4fcf\n",
            "host: aarch64-apple-darwin\n",
            "release: 1.96.0-nightly"
        )
    );
}

#[test]
fn test_parse_rustc_identity_changes_with_host() {
    let macos = parse_rustc_identity(b"rustc 1.85.0 (abc 2025-01-01)\nhost: x86_64-apple-darwin\n")
        .unwrap();
    let linux =
        parse_rustc_identity(b"rustc 1.85.0 (abc 2025-01-01)\nhost: x86_64-unknown-linux-gnu\n")
            .unwrap();

    assert_ne!(macos, linux);
}

#[test]
fn test_parse_rustc_identity_requires_host() {
    let error =
        parse_rustc_identity(b"rustc 1.85.0 (abc 2025-01-01)\nrelease: 1.85.0\n").unwrap_err();

    assert!(matches!(
        error,
        Error::InvalidRustcOutput {
            reason: "missing host triple"
        }
    ));
}

#[test]
fn test_discover_crates_via_metadata() {
    let (_tmp, root) = tempdir_root();
    write_fixture_workspace(&root);

    let mut crates = discover_crates(&root).unwrap().crates;
    crates.sort_by(|a, b| a.name.cmp(&b.name));

    assert_eq!(
        crates.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
        vec!["app", "lib-a", "lib-a-test-util"]
    );

    let app = &crates[0];
    assert!(app.is_entrypoint(), "bin crate should be an entrypoint");
    assert_eq!(
        app.deliverables,
        vec![Deliverable {
            name: "app".to_string(),
            kind: DeliverableKind::Bin,
        }]
    );
    assert_eq!(
        app.relationships,
        vec![Relationship::internal("lib-a", DependencyKind::Production)]
    );

    let lib_a = &crates[1];
    assert!(
        !lib_a.is_entrypoint(),
        "plain lib crate is not an entrypoint"
    );
    assert!(lib_a.deliverables.is_empty());
    assert_eq!(
        lib_a.relationships,
        vec![Relationship::internal_input(
            "lib-a-test-util",
            DependencyKind::Development
        )]
    );

    let test_util = &crates[2];
    assert_eq!(
        test_util.relationships,
        vec![Relationship::internal("lib-a", DependencyKind::Production)]
    );
}

#[test]
fn test_discover_crates_preserves_relationship_kinds() {
    let (_tmp, root) = tempdir_root();
    write(
        &root,
        &["Cargo.toml"],
        "[workspace]\nmembers = [\"crates/*\"]\nresolver = \"2\"\n",
    );
    write(
        &root,
        &["crates", "app", "Cargo.toml"],
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \
         \"2021\"\n\n[dependencies]\noptional-lib = { path = \"../optional-lib\", optional = true \
         }\n\n[build-dependencies]\nbuild-lib = { path = \"../build-lib\" \
         }\n\n[target.'cfg(target_os = \"none\")'.dependencies]\ntarget-lib = { path = \
         \"../target-lib\" }\n",
    );
    write(&root, &["crates", "app", "src", "lib.rs"], "");
    for name in ["optional-lib", "build-lib", "target-lib"] {
        write(
            &root,
            &["crates", name, "Cargo.toml"],
            &format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"),
        );
        write(&root, &["crates", name, "src", "lib.rs"], "");
    }

    let workspace = discover_crates(&root).unwrap();
    let app = workspace
        .crates
        .iter()
        .find(|cargo_crate| cargo_crate.name == "app")
        .unwrap();

    assert_eq!(
        app.relationships,
        vec![
            Relationship::internal("build-lib", DependencyKind::Production),
            Relationship::internal("optional-lib", DependencyKind::Optional),
            Relationship::internal("target-lib", DependencyKind::Production),
        ]
    );
}

#[test]
fn test_discover_crates_not_a_workspace() {
    let (_tmp, root) = tempdir_root();
    let workspace = discover_crates(&root).unwrap();
    assert!(workspace.crates.is_empty());
    assert!(workspace.name.is_none());
}

#[test]
fn test_workspace_name_discovered_and_validated() {
    let (_tmp, root) = tempdir_root();
    write_fixture_workspace(&root);

    let workspace = discover_crates(&root).unwrap();
    assert_eq!(workspace.name.as_deref(), Some("fixture-ws"));

    write(
        &root,
        &["Cargo.toml"],
        "[workspace]\nmembers = [\"crates/*\"]\nresolver = \"2\"\n\n[workspace.metadata]\nname = \
         \"lib-a\"\n",
    );
    let err = discover_crates(&root).unwrap_err();
    assert!(
        matches!(err, Error::WorkspaceNameCollision { ref name, .. } if name == "lib-a"),
        "expected collision error, got: {err}"
    );

    write(
        &root,
        &["Cargo.toml"],
        "[workspace]\nmembers = [\"crates/*\"]\nresolver = \"2\"\n\n[workspace.metadata]\nname = \
         \"bad#name\"\n",
    );
    assert!(matches!(
        discover_crates(&root).unwrap_err(),
        Error::InvalidWorkspaceName { .. }
    ));

    write(
        &root,
        &["Cargo.toml"],
        "[workspace]\nmembers = [\"crates/*\"]\nresolver = \"2\"\n\n[workspace.metadata]\nname = \
         42\n",
    );
    assert!(matches!(
        discover_crates(&root).unwrap_err(),
        Error::InvalidWorkspaceName { .. }
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn test_missing_workspace_name_is_an_error() {
    let (_tmp, root) = tempdir_root();
    write_fixture_workspace(&root);
    write(
        &root,
        &["Cargo.toml"],
        "[workspace]\nmembers = [\"crates/*\"]\nresolver = \"2\"\n",
    );

    let toolchain = CargoContributor::new(root.clone());
    let err = toolchain.discover_packages().unwrap_err();
    assert!(
        err.to_string().contains("[workspace.metadata]"),
        "the error must show the fix, got: {err}"
    );

    std::fs::remove_file(root.join_component(CARGO_LOCK)).unwrap();
    let err = CargoContributor::new(root.clone())
        .discover_packages()
        .unwrap_err();
    assert!(
        err.to_string().contains("[workspace.metadata]"),
        "workspace naming must be validated before the lockfile, got: {err}"
    );

    assert_eq!(discover_crates(&root).unwrap().crates.len(), 3);
}

#[test]
fn test_discover_crates_malformed_root_errors() {
    let (_tmp, root) = tempdir_root();
    write(&root, &["Cargo.toml"], "[workspace\nmembers = [");
    assert!(
        discover_crates(&root).is_err(),
        "a broken root manifest should surface an error, not silently discover nothing"
    );
}

#[test]
fn test_discover_crates_includes_root_crate() {
    let (_tmp, root) = tempdir_root();
    write(
        &root,
        &["Cargo.toml"],
        "[package]\nname = \"root-crate\"\nversion = \"0.1.0\"\nedition = \
         \"2021\"\n\n[workspace]\nmembers = [\"crates/*\"]\n",
    );
    write(&root, &["src", "lib.rs"], "");
    write(
        &root,
        &["crates", "member", "Cargo.toml"],
        "[package]\nname = \"member\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(&root, &["crates", "member", "src", "lib.rs"], "");

    let crates = discover_crates(&root).unwrap().crates;
    assert_eq!(
        crates.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
        vec!["member", "root-crate"]
    );
}

#[test]
fn test_discover_crates_auto_includes_path_dependency_members() {
    let (_tmp, root) = tempdir_root();
    write(
        &root,
        &["Cargo.toml"],
        "[workspace]\nmembers = [\"crates/*\"]\nresolver = \"2\"\n",
    );
    write(
        &root,
        &["crates", "app", "Cargo.toml"],
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \
         \"2021\"\n\n[dependencies]\nhelper = { path = \"../../tools/helper\" }\n",
    );
    write(&root, &["crates", "app", "src", "lib.rs"], "");
    write(
        &root,
        &["tools", "helper", "Cargo.toml"],
        "[package]\nname = \"helper\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(&root, &["tools", "helper", "src", "lib.rs"], "");

    let mut crates = discover_crates(&root).unwrap().crates;
    crates.sort_by(|a, b| a.name.cmp(&b.name));
    assert_eq!(
        crates.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
        vec!["app", "helper"]
    );
    assert_eq!(
        crates[0].relationships,
        vec![Relationship::internal("helper", DependencyKind::Production)]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn test_cargo_toolchain_falls_back_without_lockfile() {
    let (_tmp, root) = tempdir_root();
    write_fixture_workspace(&root);
    std::fs::remove_file(root.join_component(CARGO_LOCK).as_std_path()).unwrap();
    let (packages, _, resolutions, _, prune_domains) = CargoContributor::new(root)
        .discover_packages()
        .unwrap()
        .into_parts();
    assert_eq!(packages.len(), 4);
    let ExternalResolutionData::Resolved {
        completeness: ResolutionCompleteness::Partial(reason),
        packages: resolved,
    } = resolutions[0].data()
    else {
        panic!("missing Cargo.lock should produce partial resolution")
    };
    assert_eq!(reason.code(), "cargo-lockfile-unavailable");
    assert_eq!(resolved.len(), 4);
    assert!(
        resolutions[0]
            .fallback_inputs()
            .iter()
            .any(|path| path.as_str().ends_with(CARGO_TOML))
    );
    assert!(
        prune_domains[0]
            .plan(
                &["app".to_string()],
                &turborepo_repository::prune_knowledge::PruneOptions::default()
            )
            .is_err()
    );
}

async fn assert_cargo_lockfile_fallback(root: &AbsoluteSystemPathBuf, original_lock: &str) {
    let (packages, _, resolutions, _, _) = CargoContributor::new(root.clone())
        .discover_packages()
        .unwrap()
        .into_parts();
    assert_eq!(packages.len(), 4);
    let ExternalResolutionData::Resolved {
        completeness: ResolutionCompleteness::Partial(reason),
        packages: resolved,
    } = resolutions[0].data()
    else {
        panic!("unusable Cargo.lock should produce partial resolution")
    };
    assert_eq!(reason.code(), "cargo-lockfile-unavailable");
    assert_eq!(resolved.len(), 4);
    assert!(
        resolutions[0]
            .fallback_inputs()
            .iter()
            .any(|path| path.as_str().ends_with(CARGO_TOML))
    );
    assert_eq!(
        root.join_component(CARGO_LOCK).read_to_string().unwrap(),
        original_lock,
        "fallback discovery must not rewrite Cargo.lock"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn test_cargo_toolchain_falls_back_with_stale_lockfile() {
    let (_tmp, root) = tempdir_root();
    write_fixture_workspace(&root);
    let lockfile = root.join_component(CARGO_LOCK).read_to_string().unwrap();
    write(
        &root,
        &["crates", "app", CARGO_TOML],
        "[package]\nname = \"app\"\nversion = \"0.2.0\"\nedition = \
         \"2021\"\n\n[dependencies]\nlib-a = { path = \"../lib-a\" }\n",
    );

    assert_cargo_lockfile_fallback(&root, &lockfile).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_cargo_toolchain_falls_back_with_unparsable_lockfile() {
    let (_tmp, root) = tempdir_root();
    write_fixture_workspace(&root);
    let lockfile = "not valid lockfile TOML";
    write(&root, &[CARGO_LOCK], lockfile);

    assert_cargo_lockfile_fallback(&root, lockfile).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_cargo_toolchain_rejects_excluded_path_dependency() {
    let (_tmp, root) = tempdir_root();
    write_local_dependency_workspace(
        &root,
        "[dependencies]\nlocal = { path = \"../local\" }\n",
        true,
    );
    let root_manifest = root.join_component(CARGO_TOML);
    let manifest = root_manifest.read_to_string().unwrap();
    root_manifest
        .create_with_contents(format!(
            "{manifest}\n[workspace.metadata]\nname = \"fixture-ws\"\n"
        ))
        .unwrap();

    let error = CargoContributor::new(root.clone())
        .discover_packages()
        .unwrap_err();
    let error = error.to_string().replace('\\', "/");
    assert!(error.contains("local"), "{error}");
    assert!(error.contains("not a workspace member"), "{error}");
    assert!(error.contains("crates/local/Cargo.toml"), "{error}");
}

#[tokio::test(flavor = "multi_thread")]
async fn test_cargo_toolchain_emits_native_relationships() {
    let (_tmp, root) = tempdir_root();
    write_fixture_workspace(&root);

    let toolchain = CargoContributor::new(root.clone());
    assert_eq!(toolchain.id(), ToolchainId::RUST);

    let (packages, roots, resolutions, changes, prune_domains) =
        toolchain.discover_packages().unwrap().into_parts();
    assert_eq!(roots.len(), 1);
    assert_eq!(roots[0].kind(), "cargo");
    assert_eq!(roots[0].path(), root.as_ref());
    assert_eq!(resolutions.len(), 1);
    assert_eq!(resolutions[0].toolchain(), &ToolchainId::RUST);
    assert_eq!(changes.len(), 1);
    assert_eq!(prune_domains.len(), 1);
    let prune_plan = prune_domains[0]
        .plan(
            &["app".to_string()],
            &turborepo_repository::prune_knowledge::PruneOptions::default(),
        )
        .unwrap()
        .expect("a retained Cargo crate produces a prune plan");
    assert_eq!(
        prune_plan
            .files
            .iter()
            .map(|file| file.path.as_str())
            .collect::<Vec<_>>(),
        [CARGO_LOCK, CARGO_TOML]
    );
    assert!(
        prune_plan
            .copies
            .iter()
            .any(|copy| copy.path == ".cargo/config")
    );
    assert_eq!(resolutions[0].definition_sources()[0].as_str(), CARGO_LOCK);
    let ExternalResolutionData::Resolved {
        completeness,
        packages: resolution_packages,
    } = resolutions[0].data()
    else {
        panic!("Cargo resolution must be complete")
    };
    assert_eq!(completeness, &ResolutionCompleteness::Complete);
    assert_eq!(resolution_packages.len(), 4);
    assert!(
        resolution_packages
            .iter()
            .all(|package| package.fingerprint().is_none())
    );
    assert!(resolution_packages.iter().all(|package| {
        package
            .identities()
            .iter()
            .any(|identity| identity.key() == "rustc")
    }));
    assert!(
        resolution_packages
            .iter()
            .all(|package| package.identities().len() == 1),
        "the all-local fixture should expose only compiler identities"
    );
    let mut packages: Vec<_> = packages
        .into_iter()
        .map(DiscoveredPackage::into_parts)
        .collect();
    packages.sort_by(|a, b| a.name.cmp(&b.name));

    let names: Vec<&str> = packages
        .iter()
        .map(|package| package.name.as_deref().unwrap())
        .collect();
    assert_eq!(names, vec!["app", "fixture-ws", "lib-a", "lib-a-test-util"]);

    let app = &packages[0];
    assert_eq!(
        app.native_relationships,
        [Relationship::internal("lib-a", DependencyKind::Production)]
    );
    assert_eq!(
        app.manifest_path,
        root.join_components(&["crates", "app", "Cargo.toml"])
    );

    let workspace = &packages[1];
    assert_eq!(workspace.manifest_path, root.join_component(CARGO_TOML));
    let workspace_relationships = &workspace.native_relationships;
    assert_eq!(workspace_relationships.len(), 3);
    assert_eq!(
        workspace_relationships,
        &[
            Relationship::internal("app", DependencyKind::Production),
            Relationship::internal("lib-a", DependencyKind::Production),
            Relationship::internal("lib-a-test-util", DependencyKind::Production),
        ]
    );
}

/// A registry dependency redirected to a workspace member by a local
/// `[patch]` is not declared with a `path`; discovery must still relate
/// the crates so the member's sources are consumer cache inputs.
#[tokio::test(flavor = "multi_thread")]
async fn test_cargo_toolchain_relates_patched_registry_dependency_to_member() {
    let (_tmp, root) = tempdir_root();
    write(
        &root,
        &["Cargo.toml"],
        "[workspace]\nmembers = [\"crates/*\"]\nresolver = \"2\"\n\n[workspace.metadata]\n name = \
         \"fixture-ws\"\n\n[patch.crates-io]\nlib-a = { path = \"crates/lib-a\" }\n",
    );
    write(
        &root,
        &["crates", "app", "Cargo.toml"],
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\n \
         lib-a = \"0.1.0\"\n",
    );
    write(
        &root,
        &["crates", "app", "src", "main.rs"],
        "fn main() {}\n",
    );
    write(
        &root,
        &["crates", "lib-a", "Cargo.toml"],
        "[package]\nname = \"lib-a\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(&root, &["crates", "lib-a", "src", "lib.rs"], "");
    write(
        &root,
        &[CARGO_LOCK],
        r#"version = 4

[[package]]
name = "app"
version = "0.1.0"
dependencies = [
 "lib-a",
]

[[package]]
name = "lib-a"
version = "0.1.0"
"#,
    );

    let (packages, _, resolutions, _, _) = CargoContributor::new(root.clone())
        .discover_packages()
        .unwrap()
        .into_parts();
    let app = packages
        .into_iter()
        .map(DiscoveredPackage::into_parts)
        .find(|package| package.name.as_deref() == Some("app"))
        .unwrap();
    assert_eq!(
        app.native_relationships,
        [Relationship::internal("lib-a", DependencyKind::Production)]
    );
    let ExternalResolutionData::Resolved { completeness, .. } = resolutions[0].data() else {
        panic!("a patched workspace resolves through the lockfile");
    };
    assert_eq!(completeness, &ResolutionCompleteness::Complete);

    let workspace = discover_crates(&root).unwrap();
    assert!(!workspace.internal_relationships_resolved);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_cargo_toolchain_empty_without_manifest() {
    let (_tmp, root) = tempdir_root();
    let toolchain = CargoContributor::new(root);
    let (packages, roots, resolutions, changes, prune_domains) =
        toolchain.discover_packages().unwrap().into_parts();
    assert!(packages.is_empty());
    assert!(roots.is_empty());
    assert!(resolutions.is_empty());
    assert!(changes.is_empty());
    assert!(prune_domains.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn test_cargo_toolchain_empty_for_memberless_workspace() {
    let (_tmp, root) = tempdir_root();
    write(&root, &["Cargo.toml"], "[workspace]\nmembers = []\n");

    let toolchain = CargoContributor::new(root);
    let (packages, roots, resolutions, changes, prune_domains) =
        toolchain.discover_packages().unwrap().into_parts();
    assert!(packages.is_empty());
    assert_eq!(roots.len(), 1);
    assert!(resolutions.is_empty());
    assert!(changes.is_empty());
    assert!(prune_domains.is_empty());
}

#[rustfmt::skip]
fn task_context<'a>(
    _toolchain: &CargoContributor,
    root: &'a AbsoluteSystemPath,
    name: &str,
    directory: &'a str,
) -> turborepo_repository::package_graph::PackageTaskContext<'a> {
    let kind = if directory.is_empty() {
        turborepo_repository::package_graph::PackageTaskContextKind::Aggregate
    } else {
        turborepo_repository::package_graph::PackageTaskContextKind::Package
    };
    let cargo_kind = if directory.is_empty() {
        CargoPackageKind::Workspace
    } else if name == "app" {
        CargoPackageKind::Entrypoint
    } else {
        CargoPackageKind::Library
    };
    let deliverables = if cargo_kind == CargoPackageKind::Entrypoint {
        vec![Deliverable {
            name: name.to_string(),
            kind: DeliverableKind::Bin,
        }]
    } else {
        Vec::new()
    };
    let details = CargoPackageDetails {
        kind: cargo_kind,
        deliverables,
        manifest_alters_output_layout: false,
    };
    let native_tasks = Some(native_tasks_for_package(&details, name));
    let task_contract = (kind == turborepo_repository::package_graph::PackageTaskContextKind::Package).then(|| {
        turborepo_repository::task_contracts::ScopeTaskContract::derived(
            ToolchainId::RUST,
            None,
            std::collections::BTreeMap::new(),
            std::collections::BTreeMap::new(),
        )
        .with_dependency_source_inputs(
            turborepo_repository::task_contracts::DependencySourceInputs::Include,
        )
    });
    turborepo_repository::package_graph::PackageTaskContext::new_for_test_with_native_tasks(
        name.into(),
        root,
        turbopath::AnchoredSystemPath::new(directory).unwrap(),
        kind,
        Some(&ToolchainId::RUST),
        native_tasks,
        task_contract,
    )
}

fn os_args(args: &[&str]) -> Vec<std::ffi::OsString> {
    args.iter().map(std::ffi::OsString::from).collect()
}

fn resolve_cargo_cmd(
    context: &turborepo_repository::package_graph::PackageTaskContext<'_>,
    task: &str,
    pass_through_args: Option<&[String]>,
    override_command: Option<&[String]>,
) -> Option<turborepo_repository::toolchain::TaskCommand> {
    let cargo_binary = override_command
        .is_none()
        .then(|| which::which("cargo").ok())
        .flatten();
    if let Some(native_task) = context.native_tasks().get(task) {
        return turborepo_repository::native_tasks::resolve_task_command(
            context,
            native_task,
            None,
            None,
            cargo_binary.as_deref(),
            pass_through_args,
            override_command,
        )
        .unwrap();
    }
    let override_command = override_command?;
    let serial_group = (override_command.first().map(String::as_str) == Some("cargo"))
        .then(|| "cargo".to_string());
    turborepo_repository::toolchain::override_task_command(
        context,
        override_command,
        pass_through_args,
        serial_group,
    )
}

#[rustfmt::skip]
#[tokio::test(flavor = "multi_thread")]
async fn test_cargo_task_commands() {
    let (_tmp, root) = tempdir_root();
    write_fixture_workspace(&root);

    let toolchain = CargoContributor::new(root.clone());
    let app_context = task_context(&toolchain, &root, "app", "crates/app");
    let lib_a_context = task_context(&toolchain, &root, "lib-a", "crates/lib-a");
    let workspace_context = task_context(&toolchain, &root, "fixture-ws", "");

    let cmd = resolve_cargo_cmd(&app_context, "build", None, None)
        .expect("entrypoint build resolves");
    assert_eq!(cmd.args, os_args(&["build", "--package=app", "--locked"]));
    assert_eq!(cmd.cwd, root);
    assert_eq!(cmd.serial_group.as_deref(), Some("cargo"));

    let cmd = resolve_cargo_cmd(&app_context, "dev", Some(&["--port".to_string()]), None).expect("entrypoint dev resolves to cargo run");
    assert_eq!(
        cmd.args,
        os_args(&["run", "--package=app", "--locked", "--", "--port"])
    );
    assert_eq!(cmd.serial_group, None);

    let cmd = resolve_cargo_cmd(
            &app_context,
            "build",
            Some(&["--release".to_string()]),
            None,
        ).expect("entrypoint build resolves");
    assert_eq!(
        cmd.args,
        os_args(&["build", "--package=app", "--locked", "--release"])
    );

    let cmd = resolve_cargo_cmd(&lib_a_context, "build", None, None)
        .expect("library build resolves");
    assert_eq!(cmd.args, os_args(&["build", "--package=lib-a", "--locked"]));
    let cmd = resolve_cargo_cmd(&lib_a_context, "test", None, None)
        .expect("library test resolves");
    assert_eq!(cmd.args, os_args(&["test", "--package=lib-a", "--locked"]));
    let cmd = resolve_cargo_cmd(&app_context, "check", None, None)
        .expect("entrypoint check resolves");
    assert_eq!(cmd.args, os_args(&["check", "--package=app", "--locked"]));
    let cmd = resolve_cargo_cmd(
            &lib_a_context,
            "format",
            Some(&["--check".to_string()]),
            None,
        ).expect("library format resolves");
    assert_eq!(cmd.args, os_args(&["fmt", "--package=lib-a", "--", "--check"]));
    assert_eq!(cmd.serial_group, None);

    let cmd = resolve_cargo_cmd(&workspace_context, "lint", None, None)
        .expect("workspace lint resolves to clippy");
    assert_eq!(cmd.args, os_args(&["clippy", "--workspace", "--locked"]));
    assert_eq!(cmd.serial_group.as_deref(), Some("cargo"));
    let cmd = resolve_cargo_cmd(&workspace_context, "format", None, None)
        .expect("workspace format resolves");
    assert_eq!(cmd.args, os_args(&["fmt", "--all"]));
    assert_eq!(cmd.serial_group, None);

    let cmd = resolve_cargo_cmd(
            &workspace_context,
            "test",
            Some(&["--nocapture".to_string()]),
            None,
        ).expect("workspace test resolves");
    assert_eq!(
        cmd.args,
        os_args(&["test", "--workspace", "--locked", "--", "--nocapture"])
    );
    assert!(
        resolve_cargo_cmd(&workspace_context, "build", None, None)
            .is_none(),
        "workspace-wide build would duplicate entrypoint builds"
    );

    assert_eq!(app_context.native_tasks().get("build").and_then(|t| t.display()), Some("cargo build --package=app --locked"));
    assert_eq!(workspace_context.native_tasks().get("test").and_then(|t| t.display()), Some("cargo test --workspace --locked"));
    assert_eq!(lib_a_context.native_tasks().get("test").and_then(|t| t.display()), Some("cargo test --package=lib-a --locked"));
    assert_eq!(workspace_context.native_tasks().get("format").and_then(|t| t.display()), Some("cargo fmt --all"));
    assert_eq!(lib_a_context.native_tasks().get("format").and_then(|t| t.display()), Some("cargo fmt --package=lib-a"));
    assert_eq!(
        lib_a_context.native_tasks().get("build").and_then(|t| t.display()),
        Some("cargo build --package=lib-a --locked")
    );

    let app_build = app_context.native_tasks().get("build").unwrap().contract();
    let library_build = lib_a_context.native_tasks().get("build").unwrap().contract();
    let workspace_build = workspace_context.native_tasks().get("build").unwrap().contract();
    assert_eq!(app_context.native_tasks().get("run").unwrap().contract().defaults().cache, Some(false));
    assert_eq!(app_context.native_tasks().get("dev").unwrap().contract().defaults().cache, Some(false));
    assert_eq!(app_build.defaults().cache, None);
    assert_eq!(workspace_context.native_tasks().get("test").unwrap().contract().defaults().cache, None);
    assert_eq!(lib_a_context.native_tasks().get("test").unwrap().contract().defaults().cache, None);
    assert_eq!(workspace_context.native_tasks().get("format").unwrap().contract().defaults().cache, Some(false));
    assert_eq!(lib_a_context.native_tasks().get("format").unwrap().contract().defaults().cache, Some(false));
    assert_eq!(library_build.defaults().cache, Some(false));
    assert!(app_build.derives_io());
    assert_eq!(
        app_context
            .native_tasks()
            .override_serial_group(&["cargo".to_string(), "fuzz".to_string()]),
        Some("cargo".to_string())
    );
    assert_eq!(
        app_context
            .native_tasks()
            .override_serial_group(&["./script".to_string()]),
        None
    );

    assert_eq!(
        app_build.entrypoint(),
        Some(turborepo_repository::task_contracts::TaskEntrypoint::Preferred)
    );
    assert_eq!(
        library_build.entrypoint(),
        Some(turborepo_repository::task_contracts::TaskEntrypoint::Candidate)
    );
    assert_eq!(
        workspace_build.entrypoint(),
        Some(turborepo_repository::task_contracts::TaskEntrypoint::Excluded)
    );
    assert_eq!(
        workspace_context.native_tasks().get("test").unwrap().contract().entrypoint(),
        Some(turborepo_repository::task_contracts::TaskEntrypoint::PreferredOnly)
    );
    assert_eq!(
        workspace_context.native_tasks().get("format").unwrap().contract().entrypoint(),
        Some(turborepo_repository::task_contracts::TaskEntrypoint::PreferredOnly)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn test_cargo_command_override_frame() {
    let (_tmp, root) = tempdir_root();
    write_fixture_workspace(&root);

    let toolchain = CargoContributor::new(root.clone());
    toolchain.discover_packages().unwrap();

    let lib_a_context = task_context(&toolchain, &root, "lib-a", "crates/lib-a");
    let workspace_context = task_context(&toolchain, &root, "fixture-ws", "");

    let override_argv = vec!["cargo".to_string(), "fuzz".to_string(), "run".to_string()];
    let cmd = resolve_cargo_cmd(&lib_a_context, "fuzz", None, Some(&override_argv))
        .expect("override defines the task for a library crate");
    assert_eq!(cmd.program, std::ffi::OsString::from("cargo"));
    assert_eq!(cmd.args, os_args(&["fuzz", "run"]));
    assert_eq!(cmd.cwd, root.join_components(&["crates", "lib-a"]));
    assert_eq!(cmd.serial_group.as_deref(), Some("cargo"));

    let override_argv = vec!["./scripts/test.sh".to_string()];
    let cmd = resolve_cargo_cmd(
        &workspace_context,
        "test",
        Some(&["--fast".to_string()]),
        Some(&override_argv),
    )
    .expect("override resolves");
    assert_eq!(cmd.program, std::ffi::OsString::from("./scripts/test.sh"));
    assert_eq!(cmd.args, os_args(&["--fast"]));
    assert_eq!(cmd.cwd, root);
    assert_eq!(cmd.serial_group, None);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_lint_and_format_inputs_include_tool_config_above_crates() {
    let (_tmp, root) = tempdir_root();
    write_fixture_workspace(&root);
    let toolchain = CargoContributor::new(root.clone());
    let discovered = toolchain.discover_packages().unwrap();
    let contracts: HashMap<_, _> = discovered
        .packages()
        .iter()
        .cloned()
        .filter_map(|package| {
            let parts = package.into_parts();
            Some((parts.name?, parts.task_contract?))
        })
        .collect();
    let app_ctx = task_context(&toolchain, &root, "app", "crates/app");
    let lib_ctx = task_context(&toolchain, &root, "lib-a", "crates/lib-a");
    let workspace_ctx = task_context(&toolchain, &root, "fixture-ws", "");
    let environment = toolchain::TaskIOEnvironment::default();
    let context = toolchain::TaskIOContext {
        task_args: None,
        environment: &environment,
    };

    let lint = contracts["app"]
        .derived_task_io(
            &app_ctx,
            "lint",
            "../..",
            std::slice::from_ref(&lib_ctx),
            true,
            &context,
        )
        .unwrap();
    for glob in [
        "../../clippy.toml",
        "../../.clippy.toml",
        "../../crates/clippy.toml",
        "../../crates/.clippy.toml",
    ] {
        assert!(lint.input_globs.contains(&glob.to_string()), "{glob}");
    }
    assert!(lint.env.contains(&"CLIPPY_CONF_DIR".to_string()));
    assert!(
        !lint.input_globs.iter().any(|glob| glob.contains("rustfmt")),
        "{:?}",
        lint.input_globs
    );

    let workspace_lint = contracts["fixture-ws"]
        .derived_task_io(
            &workspace_ctx,
            "lint",
            "",
            &[app_ctx.clone(), lib_ctx.clone()],
            true,
            &context,
        )
        .unwrap();
    for glob in ["clippy.toml", "crates/clippy.toml", "crates/.clippy.toml"] {
        assert!(
            workspace_lint.input_globs.contains(&glob.to_string()),
            "{glob}"
        );
    }

    let format = contracts["app"]
        .derived_task_io(&app_ctx, "format", "../..", &[], true, &context)
        .unwrap();
    for glob in ["../../rustfmt.toml", "../../crates/.rustfmt.toml"] {
        assert!(format.input_globs.contains(&glob.to_string()), "{glob}");
    }

    let distant_dependency = task_context(&toolchain, &root, "lib-a", "libs/lib-a");
    let lint = contracts["app"]
        .derived_task_io(
            &app_ctx,
            "lint",
            "../..",
            std::slice::from_ref(&distant_dependency),
            true,
            &context,
        )
        .unwrap();
    assert!(
        lint.input_globs
            .contains(&"../../libs/clippy.toml".to_string()),
        "{:?}",
        lint.input_globs
    );
    let format = contracts["app"]
        .derived_task_io(
            &app_ctx,
            "format",
            "../..",
            std::slice::from_ref(&distant_dependency),
            true,
            &context,
        )
        .unwrap();
    assert!(
        !format
            .input_globs
            .iter()
            .any(|glob| glob.starts_with("../../libs/") && glob.ends_with("rustfmt.toml")),
        "{:?}",
        format.input_globs
    );

    let build = contracts["app"]
        .derived_task_io(&app_ctx, "build", "../..", &[lib_ctx], true, &context)
        .unwrap();
    assert!(
        !build
            .input_globs
            .iter()
            .any(|glob| glob.contains("clippy") || glob.contains("rustfmt")),
        "{:?}",
        build.input_globs
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn test_cargo_derived_task_io() {
    let (_tmp, root) = tempdir_root();
    write_fixture_workspace(&root);

    let toolchain = CargoContributor::new(root.clone());
    let discovered = toolchain.discover_packages().unwrap();
    let contracts: HashMap<_, _> = discovered
        .packages()
        .iter()
        .cloned()
        .filter_map(|package| {
            let parts = package.into_parts();
            Some((parts.name?, parts.task_contract?))
        })
        .collect();
    let app_contract = &contracts["app"];
    let library_contract = &contracts["lib-a"];
    let workspace_contract = &contracts["fixture-ws"];

    let app_ctx = task_context(&toolchain, &root, "app", "crates/app");
    let lib_ctx = task_context(&toolchain, &root, "lib-a", "crates/lib-a");
    let test_util_ctx = task_context(
        &toolchain,
        &root,
        "lib-a-test-util",
        "crates/lib-a-test-util",
    );
    let workspace_ctx = task_context(&toolchain, &root, "fixture-ws", "");
    let environment = toolchain::TaskIOEnvironment::default();
    let context = toolchain::TaskIOContext {
        task_args: None,
        environment: &environment,
    };

    assert!(app_ctx.native_tasks().defines("build"));
    assert!(app_ctx.native_tasks().defines("test"));
    assert!(lib_ctx.native_tasks().defines("test"));
    assert!(lib_ctx.native_tasks().defines("build"));
    assert!(workspace_ctx.native_tasks().defines("test"));

    let deps = [lib_ctx.clone()];
    let io = app_contract
        .derived_task_io(&app_ctx, "build", "../..", &deps, true, &context)
        .expect("entrypoint build derives IO");
    let mut unidentified_workspace = output_test_workspace(&root);
    unidentified_workspace.compiler = None;
    unidentified_workspace.host_target = None;
    unidentified_workspace.supported_targets.clear();
    let unidentified_contract = CargoTaskContract::new(
        root.clone(),
        output_test_package(),
        Some(unidentified_workspace),
    );
    let unidentified_io = unidentified_contract
        .derived_task_io(&app_ctx, "build", "../..", &deps, true, &context)
        .expect("entrypoint build remains runnable without compiler identity");
    assert_eq!(
        unidentified_io.input_safety,
        toolchain::DerivedInputSafety::Untracked
    );
    assert_eq!(
        unidentified_io.cache_reason.as_deref(),
        Some("Turborepo could not identify the Rust compiler")
    );
    assert_eq!(
        unidentified_io.outputs,
        toolchain::DerivedOutputs::Unavailable
    );
    assert!(
        !io.input_globs
            .iter()
            .any(|glob| glob.contains("Cargo.lock")),
        "Cargo.lock is hashed via per-crate closures, not as a raw input: {:?}",
        io.input_globs
    );
    assert!(
        io.input_globs
            .contains(&"../../rust-toolchain.toml".to_string())
    );
    assert!(
        io.input_globs
            .contains(&"../../crates/lib-a/**".to_string()),
        "dependency crate sources are inputs, got {:?}",
        io.input_globs
    );
    assert!(
        io.input_globs
            .contains(&"!../../crates/lib-a/.turbo/**".to_string()),
        "dependency crate task logs are excluded, got {:?}",
        io.input_globs
    );
    for exclusion in [
        "!../../crates/lib-a/.git/**",
        "!../../crates/lib-a/**/node_modules/**",
    ] {
        assert!(
            io.input_globs.contains(&exclusion.to_string()),
            "tool-managed directories in dependency crates are excluded, got {:?}",
            io.input_globs
        );
    }
    assert_eq!(io.package_default_inputs, Some(true));
    for marker in ["CI", "TF_BUILD"] {
        assert!(io.env.contains(&marker.to_string()));
    }
    for (name, value) in [
        ("CARGO_INCREMENTAL", "1"),
        ("CARGO_BUILD_INCREMENTAL", "false"),
    ] {
        let environment =
            toolchain::TaskIOEnvironment::new(HashMap::from([(name.into(), value.into())]));
        let explicit = app_contract
            .derived_task_io(
                &app_ctx,
                "build",
                "../..",
                &deps,
                true,
                &toolchain::TaskIOContext {
                    task_args: None,
                    environment: &environment,
                },
            )
            .unwrap();
        assert!(explicit.env.contains(&name.to_string()));
        assert!(
            !explicit
                .env
                .iter()
                .any(|key| matches!(key.as_str(), "CI" | "TF_BUILD"))
        );
    }
    assert!(io.env.contains(&"RUSTC_WRAPPER".to_string()));
    assert!(!io.env.contains(&"RUSTUP_HOME".to_string()));
    assert!(io.env.contains(&"RUSTUP_TOOLCHAIN".to_string()));
    assert!(io.env.contains(&"CARGO_ENCODED_RUSTFLAGS".to_string()));
    assert!(io.env.contains(&"CARGO_PROFILE_*".to_string()));
    assert!(io.env.contains(&"CARGO_TARGET_*_*".to_string()));
    assert!(io.env.contains(&"CC_*".to_string()));
    assert!(io.env.contains(&"TARGET_CFLAGS".to_string()));

    let custom_toolchain = ToolchainId::new("custom-cargo-producer");
    let custom_dependency =
        turborepo_repository::package_graph::PackageTaskContext::new_for_test_with_native_tasks(
            "custom-dep".into(),
            &root,
            turbopath::AnchoredSystemPath::new("crates/custom-dep").unwrap(),
            turborepo_repository::package_graph::PackageTaskContextKind::Package,
            Some(&custom_toolchain),
            None,
            Some(
                turborepo_repository::task_contracts::ScopeTaskContract::derived(
                    custom_toolchain.clone(),
                    None,
                    std::collections::BTreeMap::new(),
                    std::collections::BTreeMap::new(),
                )
                .with_dependency_source_inputs(
                    turborepo_repository::task_contracts::DependencySourceInputs::Include,
                ),
            ),
        );
    let unclassified_rust_dependency =
        turborepo_repository::package_graph::PackageTaskContext::new_for_test_with_native_tasks(
            "rust-by-id-only".into(),
            &root,
            turbopath::AnchoredSystemPath::new("crates/rust-by-id-only").unwrap(),
            turborepo_repository::package_graph::PackageTaskContextKind::Package,
            Some(&ToolchainId::RUST),
            None,
            None,
        );
    let capability_io = app_contract
        .derived_task_io(
            &app_ctx,
            "build",
            "../..",
            &[custom_dependency, unclassified_rust_dependency],
            true,
            &context,
        )
        .unwrap();
    assert!(
        capability_io
            .input_globs
            .contains(&"../../crates/custom-dep/**".to_string())
    );
    assert!(
        !capability_io
            .input_globs
            .iter()
            .any(|glob| glob.contains("rust-by-id-only"))
    );
    assert_eq!(
        capability_io.input_safety,
        toolchain::DerivedInputSafety::Untracked
    );
    let excluded_dependency =
        turborepo_repository::package_graph::PackageTaskContext::new_for_test_with_native_tasks(
            "generated-scope".into(),
            &root,
            turbopath::AnchoredSystemPath::new("generated/scope").unwrap(),
            turborepo_repository::package_graph::PackageTaskContextKind::Package,
            Some(&custom_toolchain),
            None,
            Some(
                turborepo_repository::task_contracts::ScopeTaskContract::derived(
                    custom_toolchain.clone(),
                    None,
                    std::collections::BTreeMap::new(),
                    std::collections::BTreeMap::new(),
                )
                .with_dependency_source_inputs(
                    turborepo_repository::task_contracts::DependencySourceInputs::Exclude,
                ),
            ),
        );
    let excluded_io = app_contract
        .derived_task_io(
            &app_ctx,
            "build",
            "../..",
            &[excluded_dependency],
            true,
            &context,
        )
        .unwrap();
    assert!(
        !excluded_io
            .input_globs
            .iter()
            .any(|glob| glob.contains("generated/scope"))
    );
    assert_eq!(
        excluded_io.input_safety,
        toolchain::DerivedInputSafety::Tracked
    );
    let toolchain::DerivedOutputs::Resolved(outputs) = &io.outputs else {
        panic!("Cargo host outputs must remain resolved");
    };
    let (_, host_target) = rustc_info(&root, &ProbeEnv::default()).unwrap();
    let platform = target_platform(&host_target).unwrap();
    let basename = deliverable_basename(
        &Deliverable {
            name: "app".to_string(),
            kind: DeliverableKind::Bin,
        },
        platform,
    );
    assert_eq!(outputs, &[format!("../../target/debug/{basename}")]);
    assert!(outputs.iter().all(|output| !output.contains('*')));

    let unsupported_target = ["--target=thumbv7em-none-eabihf".to_string()];
    let unsupported_context = toolchain::TaskIOContext {
        task_args: Some(&unsupported_target),
        environment: &environment,
    };
    let unsupported = app_contract
        .derived_task_io(
            &app_ctx,
            "build",
            "../..",
            &deps,
            true,
            &unsupported_context,
        )
        .expect("entrypoint build derives IO");
    assert_eq!(unsupported.outputs, toolchain::DerivedOutputs::Unavailable);

    let io = app_contract
        .derived_task_io(&app_ctx, "build", "../..", &deps, false, &context)
        .expect("entrypoint build derives IO");
    assert!(io.input_globs.contains(&"../../Cargo.toml".to_string()));
    assert!(!io.input_globs.iter().any(|glob| glob.contains("lib-a")));
    assert_eq!(io.package_default_inputs, None);

    let io = app_contract
        .derived_task_io(&app_ctx, "dev", "../..", &deps, true, &context)
        .expect("entrypoint dev derives IO");
    assert_eq!(io.outputs, toolchain::DerivedOutputs::Resolved(Vec::new()));

    let deps = [app_ctx.clone(), lib_ctx.clone()];
    let io = workspace_contract
        .derived_task_io(&workspace_ctx, "test", "", &deps, true, &context)
        .expect("workspace test derives IO");
    assert_eq!(io.package_default_inputs, Some(false));
    assert!(io.input_globs.contains(&"crates/app/**".to_string()));
    assert!(io.input_globs.contains(&"crates/lib-a/**".to_string()));
    assert!(io.input_globs.contains(&"Cargo.toml".to_string()));
    assert_eq!(io.outputs, toolchain::DerivedOutputs::Resolved(Vec::new()));

    let cycle_inputs = [test_util_ctx];
    let io = library_contract
        .derived_task_io(&lib_ctx, "test", "../..", &cycle_inputs, true, &context)
        .expect("library test derives IO");
    assert_eq!(io.package_default_inputs, Some(true));
    assert!(
        io.input_globs
            .contains(&"../../crates/lib-a-test-util/**".to_string()),
        "dev-dependency sources are inputs, got {:?}",
        io.input_globs
    );
    assert_eq!(io.outputs, toolchain::DerivedOutputs::Resolved(Vec::new()));

    let io = library_contract
        .derived_task_io(&lib_ctx, "build", "../..", &cycle_inputs, true, &context)
        .expect("library build derives IO");
    assert_eq!(io.package_default_inputs, Some(true));
    assert_eq!(io.outputs, toolchain::DerivedOutputs::Unavailable);
}

#[test]
fn static_manifest_discovery_expands_members_excludes_and_path_members() {
    let (_tmp, root) = tempdir_root();
    write(
        &root,
        &[CARGO_TOML],
        r#"
[package]
name = "root-package"
version = "0.1.0"
edition = "2021"

[workspace]
members = ["crates/*"]
exclude = ["crates/excluded", "support/excluded"]

[workspace.metadata]
name = "cargo-workspace"
"#,
    );
    write(&root, &["src", "lib.rs"], "");
    write(
        &root,
        &["crates", "app", CARGO_TOML],
        r#"
[package]
name = "app"
version = "0.1.0"
edition = "2021"

[dependencies]
automatic = { path = "../../support/automatic" }
"#,
    );
    write(&root, &["crates", "app", "src", "lib.rs"], "");
    write(
        &root,
        &["support", "automatic", CARGO_TOML],
        r#"
[package]
name = "automatic"
version = "0.1.0"
edition = "2021"

[dependencies]
transitive = { path = "../transitive" }
excluded = { path = "../excluded" }
"#,
    );
    write(&root, &["support", "automatic", "src", "lib.rs"], "");
    write(
        &root,
        &["support", "transitive", CARGO_TOML],
        "[package]\nname = \"transitive\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(&root, &["support", "transitive", "src", "lib.rs"], "");
    write(
        &root,
        &["support", "excluded", CARGO_TOML],
        "[package]\nname = \"excluded\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(&root, &["support", "excluded", "src", "lib.rs"], "");
    write(
        &root,
        &["crates", "excluded", CARGO_TOML],
        "[package]\nname = \"glob-excluded\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(&root, &["crates", "excluded", "src", "lib.rs"], "");

    let workspace = discover_crates_from_manifests(&root).unwrap();
    assert_eq!(workspace.name.as_deref(), Some("cargo-workspace"));
    assert!(workspace.has_packages);
    let mut names = workspace
        .crates
        .iter()
        .map(|cargo_crate| cargo_crate.name.as_str())
        .collect::<Vec<_>>();
    names.sort();
    assert_eq!(names, ["app", "automatic", "root-package", "transitive"]);
    assert!(
        workspace
            .crates
            .iter()
            .all(|cargo_crate| cargo_crate.name != "excluded"),
        "an excluded automatic path dependency must not become a member"
    );
    let app = workspace
        .crates
        .iter()
        .find(|cargo_crate| cargo_crate.name == "app")
        .unwrap();
    assert_eq!(
        app.relationships,
        [Relationship::internal(
            "automatic",
            DependencyKind::Production
        )]
    );
    let automatic = workspace
        .crates
        .iter()
        .find(|cargo_crate| cargo_crate.name == "automatic")
        .unwrap();
    assert_eq!(
        automatic.relationships,
        [Relationship::internal(
            "transitive",
            DependencyKind::Production
        )]
    );
    assert!(
        workspace
            .crates
            .iter()
            .any(|cargo_crate| cargo_crate.manifest_path == root.join_component(CARGO_TOML))
    );
}

#[test]
fn static_manifest_dependencies_use_workspace_paths_renames_and_target_kinds() {
    let (_tmp, root) = tempdir_root();
    write(
        &root,
        &[CARGO_TOML],
        r#"
[workspace]
members = ["crates/app"]

[workspace.dependencies]
renamed = { package = "actual", path = "crates/actual" }

[workspace.metadata]
name = "cargo-workspace"
"#,
    );
    write(
        &root,
        &["crates", "app", CARGO_TOML],
        r#"
[package]
name = "app"
version = "0.1.0"
edition = "2021"

[dependencies]
renamed = { workspace = true }

[build-dependencies]
build-dependency = { path = "../build-dependency" }

[target.'cfg(unix)'.dependencies]
target-production = { path = "../target-production" }
target-optional = { path = "../target-optional", optional = true }

[target.'cfg(unix)'.dev-dependencies]
target-development = { path = "../target-development" }
"#,
    );
    for name in [
        "actual",
        "build-dependency",
        "target-production",
        "target-optional",
        "target-development",
    ] {
        write(
            &root,
            &["crates", name, CARGO_TOML],
            &format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"),
        );
        write(&root, &["crates", name, "src", "lib.rs"], "");
    }

    let workspace = discover_crates_from_manifests(&root).unwrap();
    let app = workspace
        .crates
        .iter()
        .find(|cargo_crate| cargo_crate.name == "app")
        .unwrap();
    assert_eq!(
        app.relationships,
        [
            Relationship::internal("actual", DependencyKind::Production),
            Relationship::internal("build-dependency", DependencyKind::Production),
            Relationship::internal("target-development", DependencyKind::Development),
            Relationship::internal("target-optional", DependencyKind::Optional),
            Relationship::internal("target-production", DependencyKind::Production),
        ]
    );
}

/// Cargo accepts every dependency table in two spellings: a `[table]`
/// section or an inline `key = { ... }` table. Both spellings of the same
/// manifests must discover identically, and the expectations are pinned
/// explicitly so a regression that breaks both spellings equally cannot
/// pass the parity comparison silently.
#[test]
fn static_manifest_dependencies_match_inline_and_table_workspace_and_member_forms() {
    let (_tmp, root) = tempdir_root();
    let write_root_and_member = |root_manifest: &str, app_manifest: &str| {
        write(&root, &[CARGO_TOML], root_manifest);
        write(&root, &["crates", "app", CARGO_TOML], app_manifest);
    };
    write_root_and_member(
        r#"
[workspace]
members = ["crates/app"]

[workspace.dependencies]
renamed = { package = "actual", path = "crates/actual" }

[workspace.metadata]
name = "cargo-workspace"

[package]
name = "root-package"
version = "0.1.0"
edition = "2021"

[dependencies]
root-normal = { path = "crates/root-normal" }

[dev-dependencies]
root-dev = { path = "crates/root-dev" }

[build-dependencies]
root-build = { path = "crates/root-build" }
"#,
        r#"
[package]
name = "app"
version = "0.1.0"
edition = "2021"

[dependencies]
renamed = { workspace = true }
app-normal = { path = "../app-normal" }

[dev-dependencies]
app-dev = { path = "../app-dev" }

[build-dependencies]
app-build = { path = "../app-build" }
"#,
    );
    for name in [
        "actual",
        "app-build",
        "app-dev",
        "app-normal",
        "root-build",
        "root-dev",
        "root-normal",
    ] {
        write(
            &root,
            &["crates", name, CARGO_TOML],
            &format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"),
        );
        write(&root, &["crates", name, "src", "lib.rs"], "");
    }
    write(&root, &["crates", "app", "src", "lib.rs"], "");

    let assert_expected = |workspace: &DiscoveredWorkspace| {
        assert_eq!(workspace.name.as_deref(), Some("cargo-workspace"));
        assert!(workspace.has_packages);
        let mut names = workspace
            .crates
            .iter()
            .map(|cargo_crate| cargo_crate.name.as_str())
            .collect::<Vec<_>>();
        names.sort();
        assert_eq!(
            names,
            [
                "actual",
                "app",
                "app-build",
                "app-dev",
                "app-normal",
                "root-build",
                "root-dev",
                "root-normal",
                "root-package",
            ]
        );
        let app = workspace
            .crates
            .iter()
            .find(|cargo_crate| cargo_crate.name == "app")
            .unwrap();
        assert_eq!(
            app.relationships,
            [
                Relationship::internal("actual", DependencyKind::Production),
                Relationship::internal("app-build", DependencyKind::Production),
                Relationship::internal("app-dev", DependencyKind::Development),
                Relationship::internal("app-normal", DependencyKind::Production),
            ]
        );
        let root_package = workspace
            .crates
            .iter()
            .find(|cargo_crate| cargo_crate.name == "root-package")
            .unwrap();
        assert_eq!(
            root_package.relationships,
            [
                Relationship::internal("root-build", DependencyKind::Production),
                Relationship::internal("root-dev", DependencyKind::Development),
                Relationship::internal("root-normal", DependencyKind::Production),
            ]
        );
    };

    let table_form = discover_crates_from_manifests(&root).unwrap();
    assert_expected(&table_form);

    write_root_and_member(
        r#"
dependencies = { root-normal = { path = "crates/root-normal" } }
dev-dependencies = { root-dev = { path = "crates/root-dev" } }
build-dependencies = { root-build = { path = "crates/root-build" } }

[workspace]
members = ["crates/app"]
dependencies = { renamed = { package = "actual", path = "crates/actual" } }

[workspace.metadata]
name = "cargo-workspace"

[package]
name = "root-package"
version = "0.1.0"
edition = "2021"
"#,
        r#"
dependencies = { renamed = { workspace = true }, app-normal = { path = "../app-normal" } }
dev-dependencies = { app-dev = { path = "../app-dev" } }
build-dependencies = { app-build = { path = "../app-build" } }

[package]
name = "app"
version = "0.1.0"
edition = "2021"
"#,
    );
    let inline_form = discover_crates_from_manifests(&root).unwrap();
    assert_expected(&inline_form);

    assert_eq!(inline_form.crates, table_form.crates);
}

/// The target-conditional tables nest three levels deep (`target`, each
/// selector, the selector's dependency tables), and every level accepts
/// the inline spelling. Both spellings must discover identically.
#[test]
fn static_manifest_dependencies_match_inline_and_table_target_forms() {
    let (_tmp, root) = tempdir_root();
    write(
        &root,
        &[CARGO_TOML],
        r#"
[workspace]
members = ["crates/app"]

[workspace.metadata]
name = "cargo-workspace"
"#,
    );
    let write_app = |manifest: &str| {
        write(&root, &["crates", "app", CARGO_TOML], manifest);
    };
    write_app(
        r#"
[package]
name = "app"
version = "0.1.0"
edition = "2021"

[target.'cfg(unix)'.dependencies]
target-normal = { path = "../target-normal" }
target-optional = { path = "../target-optional", optional = true }

[target.'cfg(windows)'.dev-dependencies]
target-dev = { path = "../target-dev" }

[target.'cfg(windows)'.build-dependencies]
target-build = { path = "../target-build" }
"#,
    );
    for name in [
        "target-build",
        "target-dev",
        "target-normal",
        "target-optional",
    ] {
        write(
            &root,
            &["crates", name, CARGO_TOML],
            &format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"),
        );
        write(&root, &["crates", name, "src", "lib.rs"], "");
    }
    let assert_expected = |workspace: &DiscoveredWorkspace| {
        assert_eq!(workspace.name.as_deref(), Some("cargo-workspace"));
        assert!(workspace.has_packages);
        let mut names = workspace
            .crates
            .iter()
            .map(|cargo_crate| cargo_crate.name.as_str())
            .collect::<Vec<_>>();
        names.sort();
        assert_eq!(
            names,
            [
                "app",
                "target-build",
                "target-dev",
                "target-normal",
                "target-optional"
            ]
        );
        let app = workspace
            .crates
            .iter()
            .find(|cargo_crate| cargo_crate.name == "app")
            .unwrap();
        assert_eq!(
            app.relationships,
            [
                Relationship::internal("target-build", DependencyKind::Production),
                Relationship::internal("target-dev", DependencyKind::Development),
                Relationship::internal("target-normal", DependencyKind::Production),
                Relationship::internal("target-optional", DependencyKind::Optional),
            ]
        );
    };

    let table_form = discover_crates_from_manifests(&root).unwrap();
    assert_expected(&table_form);

    // Inline tables cannot span lines in TOML, so the entire `target`
    // nesting is a single key: the outer table, each selector's view, and
    // the selector's dependency tables are all inline tables.
    write_app(
        r#"
target = { 'cfg(unix)' = { dependencies = { target-normal = { path = "../target-normal" }, target-optional = { path = "../target-optional", optional = true } } }, 'cfg(windows)' = { dev-dependencies = { target-dev = { path = "../target-dev" } }, build-dependencies = { target-build = { path = "../target-build" } } } }

[package]
name = "app"
version = "0.1.0"
edition = "2021"
"#,
    );
    let inline_form = discover_crates_from_manifests(&root).unwrap();
    assert_expected(&inline_form);

    assert_eq!(inline_form.crates, table_form.crates);
}

#[test]
fn cargo_matches_shared_ecosystem_conformance_cases() {
    for case in ecosystem_conformance_cases("cargo") {
        let temp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(temp.path()).unwrap();
        materialize_conformance_files(&root, &case.files).unwrap();
        let contributor = CargoContributor::new(root.clone());
        let scopes = contributor
            .discover_package_scopes()
            .expect("the inventory must not require cargo or rustc");
        assert_conformance_scopes(&case, &root, &scopes);
        if case.expected.dependencies.is_some() {
            let dependencies = contributor
                .discover_static_dependencies()
                .unwrap()
                .expect("Cargo provides static dependencies");
            assert_conformance_dependencies(
                &case,
                dependencies
                    .into_iter()
                    .map(|dependency| (dependency.package, dependency.dependencies))
                    .collect(),
            );
        }
    }
}

#[test]
fn test_package_scope_inventory_without_manifest_is_empty() {
    let (_tmp, root) = tempdir_root();

    assert!(package_scope_inventory(&root).unwrap().is_none());
}

#[test]
fn test_package_scope_inventory_requires_workspace_name() {
    let (_tmp, root) = tempdir_root();
    write(
        &root,
        &[CARGO_TOML],
        "[workspace]\nmembers = [\"crates/app\"]\n",
    );
    write(
        &root,
        &["crates", "app", CARGO_TOML],
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );

    assert!(matches!(
        package_scope_inventory(&root),
        Err(Error::MissingWorkspaceName)
    ));
}

#[test]
fn workspace_members_inherit_internal_dependencies_from_workspace() {
    let repo_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let root: toml::Value =
        toml::from_str(&std::fs::read_to_string(repo_root.join(CARGO_TOML)).unwrap()).unwrap();
    let workspace_dependencies = root["workspace"]["dependencies"].as_table().unwrap();

    let mut member_manifests = Vec::new();
    let mut member_names = HashSet::new();
    for entry in std::fs::read_dir(repo_root.join("crates")).unwrap() {
        let manifest_path = entry.unwrap().path().join(CARGO_TOML);
        if !manifest_path.is_file() {
            continue;
        }
        let manifest: toml::Value =
            toml::from_str(&std::fs::read_to_string(&manifest_path).unwrap()).unwrap();
        let Some(package) = manifest.get("package") else {
            continue;
        };
        member_names.insert(package["name"].as_str().unwrap().to_string());
        member_manifests.push((manifest_path, manifest));
    }

    for (manifest_path, manifest) in member_manifests {
        let mut tables = Vec::new();
        for section in ["dependencies", "dev-dependencies", "build-dependencies"] {
            if let Some(table) = manifest.get(section).and_then(toml::Value::as_table) {
                tables.push((section.to_string(), table));
            }
        }
        if let Some(targets) = manifest.get("target").and_then(toml::Value::as_table) {
            for (target, value) in targets {
                for section in ["dependencies", "dev-dependencies", "build-dependencies"] {
                    if let Some(table) = value.get(section).and_then(toml::Value::as_table) {
                        tables.push((format!("target.{target}.{section}"), table));
                    }
                }
            }
        }

        for (section, table) in tables {
            for (name, spec) in table {
                if !member_names.contains(name) {
                    continue;
                }
                let spec = spec.as_table().unwrap();
                assert_eq!(
                    spec.get("workspace").and_then(toml::Value::as_bool),
                    Some(true),
                    "{manifest_path:?} [{section}] {name} must inherit from workspace.dependencies"
                );
                assert!(
                    !spec.contains_key("path") && !spec.contains_key("version"),
                    "{manifest_path:?} [{section}] {name} must not declare its own path or version"
                );
                assert!(
                    workspace_dependencies
                        .get(name)
                        .and_then(|value| value.get("path"))
                        .is_some(),
                    "workspace.dependencies must declare a path for {name}"
                );
            }
        }
    }
}

#[test]
fn prune_root_manifest_preserves_comments_and_formatting() {
    let manifest = r#"# Root workspace

[workspace]
resolver = "2"  # locked resolver
members = ["crates/*"]  # expanded by prune
default-members = [
    # retained crate
    "crates/app",
    # removed crate
    "crates/gone",
]

# Shared lint configuration
[workspace.lints.rust]
unused = "deny"

# Workspace dependencies
[workspace.dependencies]
serde = { version = "1.0.228" }  # untouched
path-dep = { path = "crates/gone" }
"#;
    let pruned = prune_root_manifest(manifest, &["crates/app".to_string()]).unwrap();
    assert_eq!(
        pruned,
        r#"# Root workspace

[workspace]
resolver = "2"  # locked resolver
members = ["crates/app"]  # expanded by prune
default-members = [
    # retained crate
    "crates/app",
]

# Shared lint configuration
[workspace.lints.rust]
unused = "deny"

# Workspace dependencies
[workspace.dependencies]
serde = { version = "1.0.228" }  # untouched
"#
    );
}

#[test]
fn prune_root_manifest_reports_invalid_toml_diagnostics() {
    let error = prune_root_manifest("[workspace]\nmembers = [\n", &[]).unwrap_err();
    assert!(matches!(error, Error::ManifestParse(_)));
    let diagnostic = error.to_string();
    assert!(
        diagnostic.contains("failed to parse Cargo.toml"),
        "{diagnostic}"
    );
    assert!(
        diagnostic.contains("TOML parse error at line"),
        "{diagnostic}"
    );
}

#[test]
fn prune_root_manifest_removes_child_section_and_dotted_dependencies() {
    let manifest = r#"[workspace]
members = ["crates/app", "crates/gone"]

[workspace.dependencies]
kept = { version = "1" }
dotted-gone.path = "crates/gone"

[workspace.dependencies.gone]
path = "crates/gone"

[workspace.dependencies.gone.sub]
path = "crates/gone/sub"
"#;
    let pruned = prune_root_manifest(manifest, &["crates/app".to_string()]).unwrap();
    assert!(!pruned.contains("dotted-gone"));
    assert!(!pruned.contains("[workspace.dependencies.gone]"));
    assert!(!pruned.contains("[workspace.dependencies.gone.sub]"));
    let parsed: toml::Table = pruned.parse().unwrap();
    let dependencies = parsed["workspace"]["dependencies"].as_table().unwrap();
    assert_eq!(
        dependencies.keys().map(String::as_str).collect::<Vec<_>>(),
        vec!["kept"]
    );
}

#[test]
fn prune_root_manifest_supports_inline_and_implicit_workspace_tables() {
    let inline = r#"workspace = { members = ["crates/app", "crates/gone"], resolver = "2" }
"#;
    let pruned = prune_root_manifest(inline, &["crates/app".to_string()]).unwrap();
    let parsed: toml::Table = pruned.parse().unwrap();
    assert_eq!(
        parsed["workspace"]["members"][0].as_str(),
        Some("crates/app")
    );
    assert_eq!(parsed["workspace"]["resolver"].as_str(), Some("2"));

    let implicit = r#"[workspace.package]
version = "0.1.0"

[workspace.dependencies]
serde = "1"
"#;
    let pruned = prune_root_manifest(implicit, &["crates/app".to_string()]).unwrap();
    let parsed: toml::Table = pruned.parse().unwrap();
    assert_eq!(
        parsed["workspace"]["members"][0].as_str(),
        Some("crates/app")
    );
    assert_eq!(
        parsed["workspace"]["package"]["version"].as_str(),
        Some("0.1.0")
    );
    assert_eq!(
        parsed["workspace"]["dependencies"]["serde"].as_str(),
        Some("1")
    );
}

#[test]
fn prune_root_manifest_updates_inline_workspace_and_dependencies() {
    let manifest = r#"workspace = { members = ["crates/app", "crates/gone"], dependencies = { kept = { path = "crates/app" }, gone = { path = "crates/gone" } } }
"#;
    let pruned = prune_root_manifest(manifest, &["crates/app".to_string()]).unwrap();
    let parsed: toml::Table = pruned.parse().unwrap();
    assert_eq!(
        parsed["workspace"]["members"][0].as_str(),
        Some("crates/app")
    );
    let dependencies = parsed["workspace"]["dependencies"].as_table().unwrap();
    assert_eq!(
        dependencies.keys().map(String::as_str).collect::<Vec<_>>(),
        vec!["kept"]
    );
}

#[test]
fn prune_root_manifest_handles_multiline_inline_workspace() {
    let manifest = r#"workspace = {
  members = ["crates/app", "crates/gone"],
  dependencies = {
    kept = { path = "crates/app" },
    gone = { path = "crates/gone" },
  },
}
"#;
    let pruned = prune_root_manifest(manifest, &["crates/app".to_string()]).unwrap();
    let parsed: toml::Table = pruned.parse().unwrap();
    assert_eq!(
        parsed["workspace"]["members"][0].as_str(),
        Some("crates/app")
    );
    let dependencies = parsed["workspace"]["dependencies"].as_table().unwrap();
    assert_eq!(
        dependencies.keys().map(String::as_str).collect::<Vec<_>>(),
        vec!["kept"]
    );
}

#[test]
fn prune_root_manifest_handles_repository_fixture() {
    let manifest = include_str!("../../../Cargo.toml");
    let pruned = prune_root_manifest(manifest, &["crates/turbopath".to_string()]).unwrap();
    let parsed: toml::Table = pruned.parse().unwrap();
    let members = parsed["workspace"]["members"].as_array().unwrap();
    assert_eq!(members.len(), 1);
    assert_eq!(members[0].as_str(), Some("crates/turbopath"));
    assert!(pruned.contains(
        "# usage-derive 6.5.0 reads this table line by line to resolve the usage-rs facade"
    ));
    assert!(pruned.contains("[profile.release-turborepo]\ninherits = \"release\"\nstrip = true\n"));
}

#[test]
fn static_manifest_discovery_handles_root_virtual_nested_fixture_and_invalid_manifests() {
    assert_eq!(
        manifest_package_name("[package]\nname = \"solo\"\nversion = \"0.1.0\"\n").as_deref(),
        Some("solo")
    );
    assert_eq!(
        manifest_package_name("[workspace]\nmembers = [\"crates/*\"]\n"),
        None
    );
    assert_eq!(manifest_package_name("[package"), None);

    // Manifest with neither [workspace] nor [package] is rejected without spawning
    // cargo.
    let (_tmp, root) = tempdir_root();
    write(&root, &[CARGO_TOML], "[profile.release]\nlto = true\n");
    assert!(matches!(
        discover_crates_from_manifests(&root),
        Err(Error::NotAWorkspace)
    ));

    // Single root [package] without [workspace] is discovered as a member at repo
    // root.
    let (_tmp, root) = tempdir_root();
    write(
        &root,
        &[CARGO_TOML],
        "[package]\nname = \"root-app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(&root, &["src", "main.rs"], "fn main() {}\n");
    let workspace = discover_crates_from_manifests(&root).unwrap();
    assert_eq!(workspace.name, None);
    assert!(workspace.has_packages);
    assert_eq!(
        workspace
            .crates
            .iter()
            .map(|c| (c.name.as_str(), c.manifest_path.as_str()))
            .collect::<Vec<_>>(),
        vec![("root-app", root.join_component(CARGO_TOML).as_str())]
    );

    // Pure virtual workspace (no package.json) ignores nested fixture workspaces
    // unless listed in members or pulled in via an internal path dependency.
    let (_tmp, root) = tempdir_root();
    write(
        &root,
        &[CARGO_TOML],
        "[workspace]\nmembers = [\"crates/*\"]\n\n[workspace.metadata]\nname = \"acme\"\n",
    );
    write(
        &root,
        &["crates", "app", CARGO_TOML],
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\nlib-a = { path = \
         \"../lib-a\" }\n",
    );
    write(
        &root,
        &["crates", "app", "src", "main.rs"],
        "fn main() {}\n",
    );
    write(
        &root,
        &["crates", "lib-a", CARGO_TOML],
        "[package]\nname = \"lib-a\"\nversion = \"0.1.0\"\n",
    );
    write(&root, &["crates", "lib-a", "src", "lib.rs"], "");
    write(
        &root,
        &["crates", "app", "fixtures", "demo", CARGO_TOML],
        "[workspace]\n[package]\nname = \"demo\"\nversion = \"0.1.0\"\n",
    );
    write(
        &root,
        &["crates", "app", "fixtures", "demo", "src", "main.rs"],
        "fn main() {}\n",
    );

    let (members, aggregate) = package_scope_inventory(&root)
        .unwrap()
        .expect("virtual workspace inventory");
    assert_eq!(aggregate, "acme");
    let member_names: Vec<_> = members.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(member_names, vec!["app", "lib-a"]);
    assert!(!root.join_component("package.json").exists());
}

#[test]
fn static_package_dependencies_tracks_invalidation_and_unresolved_overrides() {
    // Memberless virtual workspace produces no static package dependencies.
    let (_tmp, empty_root) = tempdir_root();
    write(&empty_root, &[CARGO_TOML], "[workspace]\nmembers = []\n");
    assert!(static_package_dependencies(&empty_root).unwrap().is_empty());

    let (_tmp, root) = tempdir_root();
    write(
        &root,
        &[CARGO_TOML],
        "[workspace]\nmembers = [\"crates/*\"]\n\n[workspace.metadata]\nname = \"acme\"\n",
    );
    write(
        &root,
        &["crates", "app", CARGO_TOML],
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\nlib-a = { path = \
         \"../lib-a\" }\n",
    );
    write(
        &root,
        &["crates", "app", "src", "main.rs"],
        "fn main() {}\n",
    );
    write(
        &root,
        &["crates", "lib-a", CARGO_TOML],
        "[package]\nname = \"lib-a\"\nversion = \"0.1.0\"\n",
    );
    write(&root, &["crates", "lib-a", "src", "lib.rs"], "");
    // Benign Cargo config does not mark static dependencies unresolved.
    write(&root, &[".cargo", "config.toml"], "[build]\njobs = 4\n");

    let deps = static_package_dependencies(&root).unwrap();
    let app = deps.iter().find(|d| d.package == "app").unwrap();
    assert_eq!(app.dependencies, vec!["lib-a"]);
    assert!(!app.unresolved);
    assert_eq!(app.invalidation_file_names, vec![CARGO_TOML]);
    assert!(
        app.invalidation_paths
            .contains(&root.join_component(CARGO_TOML))
    );
    assert!(
        app.invalidation_paths
            .contains(&root.join_component(CARGO_LOCK))
    );
    assert!(app.invalidation_paths.contains(&root.join_components(&[
        "crates",
        "app",
        ".cargo",
        "config.toml"
    ])));

    // Cargo config keys that redirect dependency resolution mark packages
    // unresolved.
    for key in ["paths", "source", "patch", "replace"] {
        let content = match key {
            "paths" => "paths = [\"vendor/extra\"]\n",
            "source" => "[source.crates-io]\nreplace-with = \"vendored\"\n",
            "patch" => "[patch.crates-io]\nfoo = { path = \"vendor/foo\" }\n",
            "replace" => "[replace]\n\"foo:0.1.0\" = { path = \"vendor/foo\" }\n",
            _ => unreachable!(),
        };
        write(&root, &[".cargo", "config.toml"], content);
        let deps = static_package_dependencies(&root).unwrap();
        assert!(
            deps.iter().all(|d| d.unresolved),
            "config key `{key}` must mark static dependencies unresolved"
        );
    }
    std::fs::remove_file(
        root.join_components(&[".cargo", "config.toml"])
            .as_std_path(),
    )
    .unwrap();

    // Root manifest [patch] or [replace] marks static dependencies unresolved.
    for section in [
        "[patch.crates-io]\nfoo = { path = \"vendor/foo\" }\n",
        "[replace]\n\"foo:0.1.0\" = { path = \"vendor/foo\" }\n",
    ] {
        write(
            &root,
            &[CARGO_TOML],
            &format!(
                "[workspace]\nmembers = [\"crates/*\"]\n\n[workspace.metadata]\nname = \
                 \"acme\"\n\n{section}"
            ),
        );
        let deps = static_package_dependencies(&root).unwrap();
        assert!(
            deps.iter().all(|d| d.unresolved),
            "root section `{section}` must mark static dependencies unresolved"
        );
    }

    // Path dependency pointing outside the workspace marks only that crate
    // unresolved.
    write(
        &root,
        &[CARGO_TOML],
        "[workspace]\nmembers = [\"crates/*\"]\nexclude = \
         [\"vendor/ext\"]\n\n[workspace.metadata]\nname = \"acme\"\n",
    );
    write(
        &root,
        &["vendor", "ext", CARGO_TOML],
        "[package]\nname = \"ext\"\nversion = \"0.1.0\"\n",
    );
    write(&root, &["vendor", "ext", "src", "lib.rs"], "");
    write(
        &root,
        &["crates", "app", CARGO_TOML],
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\nlib-a = { path = \
         \"../lib-a\" }\next = { path = \"../../vendor/ext\" }\n",
    );
    let deps = static_package_dependencies(&root).unwrap();
    assert!(deps.iter().find(|d| d.package == "app").unwrap().unresolved);
    assert!(
        !deps
            .iter()
            .find(|d| d.package == "lib-a")
            .unwrap()
            .unresolved
    );

    // Symlinked Cargo config marks static dependencies unresolved.
    #[cfg(unix)]
    {
        write(
            &root,
            &["crates", "app", CARGO_TOML],
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\nlib-a = { path = \
             \"../lib-a\" }\n",
        );
        write(&root, &["shared-cargo.toml"], "[build]\njobs = 2\n");
        std::fs::create_dir_all(root.join_component(".cargo").as_std_path()).unwrap();
        std::os::unix::fs::symlink(
            root.join_component("shared-cargo.toml").as_std_path(),
            root.join_components(&[".cargo", "config.toml"])
                .as_std_path(),
        )
        .unwrap();
        let deps = static_package_dependencies(&root).unwrap();
        assert!(deps.iter().all(|d| d.unresolved));
    }
}

#[test]
fn cargo_package_task_matrix_covers_kinds_commands_defaults_and_entrypoints() {
    use turborepo_repository::task_contracts::TaskEntrypoint;

    let deliverable = |name: &str, kind| Deliverable {
        name: name.to_string(),
        kind,
    };
    let single_bin = CargoPackageDetails {
        kind: CargoPackageKind::Entrypoint,
        deliverables: vec![deliverable("app", DeliverableKind::Bin)],
        manifest_alters_output_layout: false,
    };
    let multi_bin = CargoPackageDetails {
        kind: CargoPackageKind::Entrypoint,
        deliverables: vec![
            deliverable("one", DeliverableKind::Bin),
            deliverable("two", DeliverableKind::Bin),
        ],
        manifest_alters_output_layout: false,
    };
    let cdylib = CargoPackageDetails {
        kind: CargoPackageKind::Entrypoint,
        deliverables: vec![deliverable("ffi", DeliverableKind::Cdylib)],
        manifest_alters_output_layout: false,
    };
    let library = CargoPackageDetails {
        kind: CargoPackageKind::Library,
        deliverables: Vec::new(),
        manifest_alters_output_layout: false,
    };
    let workspace = CargoPackageDetails {
        kind: CargoPackageKind::Workspace,
        deliverables: Vec::new(),
        manifest_alters_output_layout: false,
    };

    // Unknown tasks never resolve to a Cargo subcommand or display string.
    for kind in [
        CargoPackageKind::Entrypoint,
        CargoPackageKind::Library,
        CargoPackageKind::Workspace,
    ] {
        assert_eq!(task_subcommand(kind, "biuld"), None);
        assert_eq!(display_command(kind, "biuld", "app"), None);
        assert_eq!(cargo_task_entrypoint(kind, "biuld"), None);
    }

    // Pass-through separator policy across all subcommands.
    for (subcommand, uses_separator) in [
        ("build", false),
        ("check", false),
        ("test", true),
        ("run", true),
        ("clippy", true),
        ("fmt", true),
    ] {
        assert_eq!(
            pass_through_uses_separator(subcommand),
            uses_separator,
            "{subcommand}"
        );
    }

    type ExpectedTask<'a> = (
        &'a str,
        Option<&'a str>,
        Option<bool>,
        Option<TaskEntrypoint>,
        Option<&'a str>,
    );

    // Exhaustive task listing, commands, cache defaults, entrypoints, and serial
    // groups.
    let expected_cases: &[(&str, &CargoPackageDetails, &[ExpectedTask<'_>])] = &[
        (
            "app",
            &single_bin,
            &[
                (
                    "build",
                    Some("cargo build --package=app --locked"),
                    None,
                    Some(TaskEntrypoint::Preferred),
                    Some("cargo"),
                ),
                (
                    "run",
                    Some("cargo run --package=app --locked"),
                    Some(false),
                    None,
                    None,
                ),
                (
                    "dev",
                    Some("cargo run --package=app --locked"),
                    Some(false),
                    None,
                    None,
                ),
                (
                    "test",
                    Some("cargo test --package=app --locked"),
                    None,
                    Some(TaskEntrypoint::Candidate),
                    Some("cargo"),
                ),
                (
                    "check",
                    Some("cargo check --package=app --locked"),
                    None,
                    Some(TaskEntrypoint::Candidate),
                    Some("cargo"),
                ),
                (
                    "lint",
                    Some("cargo clippy --package=app --locked"),
                    None,
                    Some(TaskEntrypoint::Candidate),
                    Some("cargo"),
                ),
                (
                    "format",
                    Some("cargo fmt --package=app"),
                    Some(false),
                    Some(TaskEntrypoint::Candidate),
                    None,
                ),
            ],
        ),
        (
            "multi",
            &multi_bin,
            &[
                (
                    "build",
                    Some("cargo build --package=multi --locked"),
                    None,
                    Some(TaskEntrypoint::Preferred),
                    Some("cargo"),
                ),
                (
                    "test",
                    Some("cargo test --package=multi --locked"),
                    None,
                    Some(TaskEntrypoint::Candidate),
                    Some("cargo"),
                ),
                (
                    "check",
                    Some("cargo check --package=multi --locked"),
                    None,
                    Some(TaskEntrypoint::Candidate),
                    Some("cargo"),
                ),
                (
                    "lint",
                    Some("cargo clippy --package=multi --locked"),
                    None,
                    Some(TaskEntrypoint::Candidate),
                    Some("cargo"),
                ),
                (
                    "format",
                    Some("cargo fmt --package=multi"),
                    Some(false),
                    Some(TaskEntrypoint::Candidate),
                    None,
                ),
            ],
        ),
        (
            "ffi",
            &cdylib,
            &[
                (
                    "build",
                    Some("cargo build --package=ffi --locked"),
                    None,
                    Some(TaskEntrypoint::Preferred),
                    Some("cargo"),
                ),
                (
                    "test",
                    Some("cargo test --package=ffi --locked"),
                    None,
                    Some(TaskEntrypoint::Candidate),
                    Some("cargo"),
                ),
                (
                    "check",
                    Some("cargo check --package=ffi --locked"),
                    None,
                    Some(TaskEntrypoint::Candidate),
                    Some("cargo"),
                ),
                (
                    "lint",
                    Some("cargo clippy --package=ffi --locked"),
                    None,
                    Some(TaskEntrypoint::Candidate),
                    Some("cargo"),
                ),
                (
                    "format",
                    Some("cargo fmt --package=ffi"),
                    Some(false),
                    Some(TaskEntrypoint::Candidate),
                    None,
                ),
            ],
        ),
        (
            "lib-a",
            &library,
            &[
                (
                    "build",
                    Some("cargo build --package=lib-a --locked"),
                    Some(false),
                    Some(TaskEntrypoint::Candidate),
                    Some("cargo"),
                ),
                (
                    "test",
                    Some("cargo test --package=lib-a --locked"),
                    None,
                    Some(TaskEntrypoint::Candidate),
                    Some("cargo"),
                ),
                (
                    "check",
                    Some("cargo check --package=lib-a --locked"),
                    None,
                    Some(TaskEntrypoint::Candidate),
                    Some("cargo"),
                ),
                (
                    "lint",
                    Some("cargo clippy --package=lib-a --locked"),
                    None,
                    Some(TaskEntrypoint::Candidate),
                    Some("cargo"),
                ),
                (
                    "format",
                    Some("cargo fmt --package=lib-a"),
                    Some(false),
                    Some(TaskEntrypoint::Candidate),
                    None,
                ),
            ],
        ),
        (
            "acme",
            &workspace,
            &[
                (
                    "test",
                    Some("cargo test --workspace --locked"),
                    None,
                    Some(TaskEntrypoint::PreferredOnly),
                    Some("cargo"),
                ),
                (
                    "check",
                    Some("cargo check --workspace --locked"),
                    None,
                    Some(TaskEntrypoint::PreferredOnly),
                    Some("cargo"),
                ),
                (
                    "lint",
                    Some("cargo clippy --workspace --locked"),
                    None,
                    Some(TaskEntrypoint::PreferredOnly),
                    Some("cargo"),
                ),
                (
                    "format",
                    Some("cargo fmt --all"),
                    Some(false),
                    Some(TaskEntrypoint::PreferredOnly),
                    None,
                ),
                ("build", None, None, Some(TaskEntrypoint::Excluded), None),
            ],
        ),
    ];

    for (pkg, details, expected) in expected_cases {
        let tasks = native_tasks_for_package(details, pkg);
        let actual: Vec<_> = tasks
            .iter()
            .map(|task| {
                (
                    task.name(),
                    task.display(),
                    task.contract().defaults().cache,
                    task.contract().entrypoint(),
                    task.command().and_then(|cmd| cmd.serial_group.as_deref()),
                )
            })
            .collect();
        assert_eq!(actual, *expected, "task matrix mismatch for {pkg}");
    }
}

fn synthetic_metadata(
    root: &AbsoluteSystemPath,
    workspace_metadata: serde_json::Value,
    packages: serde_json::Value,
    workspace_members: &[&str],
) -> Metadata {
    serde_json::from_value(serde_json::json!({
        "packages": packages,
        "workspace_members": workspace_members,
        "target_directory": root.join_component("target").to_string(),
        "metadata": workspace_metadata,
        "resolve": null
    }))
    .unwrap()
}

#[test]
fn test_targets_and_package_tasks_cover_expansion_batching_and_fallbacks() {
    let (_tmp, root) = tempdir_root();
    let app_manifest = root
        .join_components(&["crates", "app", CARGO_TOML])
        .to_string();
    let lib_manifest = root
        .join_components(&["crates", "lib-a", CARGO_TOML])
        .to_string();

    // Example targets on a package and `required-features` on any test target
    // fall back to unexpanded package/workspace commands so selectors cannot drop
    // work.
    let metadata = synthetic_metadata(
        &root,
        serde_json::json!({ "name": "acme" }),
        serde_json::json!([
            {
                "id": "lib-a",
                "name": "lib-a",
                "source": null,
                "manifest_path": lib_manifest,
                "targets": [
                    { "name": "lib_a", "kind": ["lib"], "test": true, "doctest": true },
                    { "name": "demo", "kind": ["example"], "test": false, "doctest": false }
                ]
            },
            {
                "id": "app",
                "name": "app",
                "source": null,
                "manifest_path": app_manifest,
                "targets": [
                    { "name": "app", "kind": ["bin"], "test": true, "doctest": false },
                    {
                        "name": "gated",
                        "kind": ["test"],
                        "test": true,
                        "doctest": false,
                        "required-features": ["extra"]
                    }
                ]
            }
        ]),
        &["lib-a", "app"],
    );
    let workspace = workspace_from_metadata(&root, &metadata).unwrap();
    for pkg in &workspace.crates {
        assert!(
            pkg.test_targets.is_empty(),
            "{} must fall back to unexpanded package test",
            pkg.name
        );
        let details = CargoPackageDetails {
            kind: if pkg.is_entrypoint() {
                CargoPackageKind::Entrypoint
            } else {
                CargoPackageKind::Library
            },
            deliverables: pkg.deliverables.clone(),
            manifest_alters_output_layout: false,
        };
        let tasks = package_tasks_with_tests(
            &details,
            &pkg.name,
            pkg.test_targets.clone(),
            &TestFilters::default(),
        );
        let test = tasks.iter().find(|t| t.name() == "test").unwrap();
        assert_eq!(
            test.display(),
            Some(format!("cargo test --package={} --locked", pkg.name).as_str())
        );
        assert!(test.command().unwrap().expansion().is_none());
    }
    // Workspace-level also falls back because `app`'s `gated` test has
    // required-features.
    assert!(workspace.test_targets.is_empty());

    // Shared target names deduplicate across members when every member keeps
    // `test = true`, and fall back when any member disables `test = false`.
    let shared_enabled = synthetic_metadata(
        &root,
        serde_json::json!({ "name": "acme" }),
        serde_json::json!([
            {
                "id": "lib-a",
                "name": "lib-a",
                "source": null,
                "manifest_path": lib_manifest,
                "targets": [
                    { "name": "lib_a", "kind": ["lib"], "test": true, "doctest": true },
                    { "name": "smoke", "kind": ["test"], "test": true, "doctest": false }
                ]
            },
            {
                "id": "app",
                "name": "app",
                "source": null,
                "manifest_path": app_manifest,
                "targets": [
                    { "name": "app", "kind": ["bin"], "test": true, "doctest": false },
                    { "name": "smoke", "kind": ["test"], "test": true, "doctest": false }
                ]
            }
        ]),
        &["lib-a", "app"],
    );
    let ws_enabled = workspace_from_metadata(&root, &shared_enabled).unwrap();
    assert_eq!(
        ws_enabled.test_targets,
        vec![
            TestTarget::Lib,
            TestTarget::Doc,
            TestTarget::Bin("app".to_string()),
            TestTarget::Integration("smoke".to_string()),
        ]
    );
    let ws_details = CargoPackageDetails {
        kind: CargoPackageKind::Workspace,
        deliverables: Vec::new(),
        manifest_alters_output_layout: false,
    };
    let tasks = package_tasks_with_tests(
        &ws_details,
        "acme",
        ws_enabled.test_targets,
        &TestFilters::default(),
    );
    let test = tasks.iter().find(|t| t.name() == "test").unwrap();
    assert_eq!(
        test.command().unwrap().expansion().unwrap(),
        [
            "test:lib",
            "test:doc",
            "test:bin:app",
            "test:integration:smoke"
        ]
    );

    // One member setting `test = false` on the shared name `smoke` forces fallback.
    let shared_conflict = synthetic_metadata(
        &root,
        serde_json::json!({ "name": "acme" }),
        serde_json::json!([
            {
                "id": "lib-a",
                "name": "lib-a",
                "source": null,
                "manifest_path": lib_manifest,
                "targets": [
                    { "name": "lib_a", "kind": ["lib"], "test": true, "doctest": true },
                    { "name": "smoke", "kind": ["test"], "test": true, "doctest": false }
                ]
            },
            {
                "id": "app",
                "name": "app",
                "source": null,
                "manifest_path": app_manifest,
                "targets": [
                    { "name": "app", "kind": ["bin"], "test": true, "doctest": false },
                    { "name": "smoke", "kind": ["test"], "test": false, "doctest": false }
                ]
            }
        ]),
        &["lib-a", "app"],
    );
    let ws_conflict = workspace_from_metadata(&root, &shared_conflict).unwrap();
    assert!(ws_conflict.test_targets.is_empty());

    // Multiple bins and integration tests batch at workspace scope, cdylib
    // does not suppress doctests, and examples build under the test profile.
    let batched = synthetic_metadata(
        &root,
        serde_json::json!({ "name": "acme" }),
        serde_json::json!([
            {
                "id": "lib-a",
                "name": "lib-a",
                "source": null,
                "manifest_path": lib_manifest,
                "targets": [
                    { "name": "lib_a", "kind": ["lib"], "test": true, "doctest": true },
                    { "name": "ffi", "kind": ["cdylib"], "test": true, "doctest": false }
                ]
            },
            {
                "id": "app",
                "name": "app",
                "source": null,
                "manifest_path": app_manifest,
                "targets": [
                    { "name": "app", "kind": ["bin"], "test": true, "doctest": false },
                    { "name": "helper", "kind": ["bin"], "test": true, "doctest": false },
                    { "name": "one", "kind": ["test"], "test": true, "doctest": false },
                    { "name": "two", "kind": ["test"], "test": true, "doctest": false },
                    { "name": "demo", "kind": ["example"], "test": false, "doctest": false }
                ]
            }
        ]),
        &["lib-a", "app"],
    );
    let ws_batched = workspace_from_metadata(&root, &batched).unwrap();
    let tasks = package_tasks_with_tests(
        &ws_details,
        "acme",
        ws_batched.test_targets,
        &TestFilters::default(),
    );
    let by_name: HashMap<_, _> = tasks.iter().map(|t| (t.name(), t)).collect();
    assert_eq!(
        by_name["test"].command().unwrap().expansion().unwrap(),
        ["test:doc", "test:unit", "test:integration", "test:examples"]
    );
    assert_eq!(
        by_name["test:unit"].display(),
        Some("cargo test --workspace --locked --lib --bin app --bin helper")
    );
    assert_eq!(
        by_name["test:unit"].command().unwrap().batch_members(),
        ["test:lib", "test:bin:app", "test:bin:helper"]
    );
    assert_eq!(
        by_name["test:integration"].display(),
        Some("cargo test --workspace --locked --test one --test two")
    );
    assert_eq!(
        by_name["test:integration"]
            .command()
            .unwrap()
            .batch_members(),
        ["test:integration:one", "test:integration:two"]
    );
    assert_eq!(
        by_name["test:examples"].display(),
        Some("cargo build --workspace --locked --profile test --examples")
    );
    assert_eq!(
        by_name["test:bin:app"].command().unwrap().batch_parent(),
        Some("test:unit")
    );
    assert_eq!(
        by_name["test:integration:one"]
            .command()
            .unwrap()
            .batch_parent(),
        Some("test:integration")
    );
}

#[test]
fn workspace_test_filters_apply_excludes_skips_and_reject_invalid_policies() {
    let (_tmp, root) = tempdir_root();
    let app_manifest = root
        .join_components(&["crates", "app", CARGO_TOML])
        .to_string();
    let lib_manifest = root
        .join_components(&["crates", "lib-a", CARGO_TOML])
        .to_string();
    let packages = serde_json::json!([
        {
            "id": "lib-a",
            "name": "lib-a",
            "source": null,
            "manifest_path": lib_manifest,
            "targets": [
                { "name": "lib_a", "kind": ["lib"], "test": true, "doctest": true }
            ]
        },
        {
            "id": "app",
            "name": "app",
            "source": null,
            "manifest_path": app_manifest,
            "targets": [
                { "name": "app", "kind": ["bin"], "test": true, "doctest": false },
                { "name": "smoke", "kind": ["test"], "test": true, "doctest": false },
                { "name": "demo", "kind": ["example"], "test": false, "doctest": false }
            ]
        }
    ]);

    let metadata = synthetic_metadata(
        &root,
        serde_json::json!({
            "name": "acme",
            "turborepo": {
                "test": {
                    "exclude": ["lib-*"],
                    "skip": ["paused"]
                }
            }
        }),
        packages.clone(),
        &["lib-a", "app"],
    );
    let workspace = workspace_from_metadata(&root, &metadata).unwrap();
    assert_eq!(workspace.test_filters.exclude, vec!["lib-a"]);
    assert_eq!(workspace.test_filters.skip, vec!["paused"]);
    // Excluded member's lib/doc targets are omitted before expansion.
    assert_eq!(
        workspace.test_targets,
        vec![
            TestTarget::Bin("app".to_string()),
            TestTarget::Integration("smoke".to_string()),
            TestTarget::BuildExamples,
        ]
    );
    let ws_details = CargoPackageDetails {
        kind: CargoPackageKind::Workspace,
        deliverables: Vec::new(),
        manifest_alters_output_layout: false,
    };
    let tasks = package_tasks_with_tests(
        &ws_details,
        "acme",
        workspace.test_targets,
        &workspace.test_filters,
    );
    let by_name: HashMap<_, _> = tasks.iter().map(|t| (t.name(), t)).collect();
    assert_eq!(
        by_name["test"].display(),
        Some("cargo test --workspace --locked --exclude lib-a -- --skip paused")
    );
    assert_eq!(
        by_name["test:integration:smoke"].display(),
        Some("cargo test --workspace --locked --exclude lib-a --test smoke -- --skip paused")
    );
    // Build-only examples receive `--exclude`, never harness `-- --skip`.
    assert_eq!(
        by_name["test:examples"].display(),
        Some("cargo build --workspace --locked --profile test --examples --exclude lib-a")
    );

    // Invalid policies fail closed with `Error::TestFilters`.
    for invalid in [
        serde_json::json!({ "unknown": true }),
        serde_json::json!({ "exclude": ["missing-*"] }),
        serde_json::json!({ "exclude": ["*"] }),
        serde_json::json!({ "skip": [""] }),
        serde_json::json!({ "skip": ["--nocapture"] }),
        serde_json::json!({ "exclude": ["[invalid"] }),
    ] {
        let bad = synthetic_metadata(
            &root,
            serde_json::json!({ "name": "acme", "turborepo": { "test": invalid } }),
            packages.clone(),
            &["lib-a", "app"],
        );
        assert!(
            matches!(
                workspace_from_metadata(&root, &bad),
                Err(Error::TestFilters(_))
            ),
            "expected TestFilters error for {invalid}"
        );
    }
}

fn write_test_inputs_fixture(root: &AbsoluteSystemPathBuf) -> Vec<MetadataPackage> {
    write(
        root,
        &["crates", "app", "src", "main.rs"],
        "#[cfg(test)] mod checks;\nfn main() { let _ = include_str!(\"../tests/shared.rs\"); }\n",
    );
    write(
        root,
        &["crates", "app", "src", "checks.rs"],
        "#[test] fn check() {}\n",
    );
    write(
        root,
        &["crates", "app", "src", "bin", "helper.rs"],
        "fn main() {}\n",
    );
    write(
        root,
        &["crates", "app", "tests", "smoke", "main.rs"],
        "mod cases;\n",
    );
    write(
        root,
        &["crates", "app", "tests", "smoke", "cases.rs"],
        "#[test] fn ok() {}\n",
    );
    write(
        root,
        &["crates", "app", "tests", "shared.rs"],
        "#[test] fn shared() {}\n",
    );
    write(
        root,
        &["crates", "app", "tests", "fixture.txt"],
        "fixture\n",
    );
    write(
        root,
        &["crates", "app", "examples", "demo.rs"],
        "fn main() {}\n",
    );

    let app_manifest = root
        .join_components(&["crates", "app", CARGO_TOML])
        .to_string();
    let target = |name: &str, kind: &str, rel: &[&str]| {
        serde_json::json!({
            "name": name,
            "kind": [kind],
            "src_path": root.join_components(rel).to_string(),
            "test": kind != "example",
            "doctest": false
        })
    };
    serde_json::from_value(serde_json::json!([{
        "id": "app",
        "name": "app",
        "source": null,
        "manifest_path": app_manifest,
        "targets": [
            target("app", "bin", &["crates", "app", "src", "main.rs"]),
            target("helper", "bin", &["crates", "app", "src", "bin", "helper.rs"]),
            target("smoke", "test", &["crates", "app", "tests", "smoke", "main.rs"]),
            target("shared", "test", &["crates", "app", "tests", "shared.rs"]),
            target("demo", "example", &["crates", "app", "examples", "demo.rs"])
        ]
    }]))
    .unwrap()
}

fn workspace_test_scope_tasks() -> turborepo_repository::native_tasks::ScopeNativeTasks {
    let details = CargoPackageDetails {
        kind: CargoPackageKind::Workspace,
        deliverables: Vec::new(),
        manifest_alters_output_layout: false,
    };
    let tasks = package_tasks_with_tests(
        &details,
        "acme",
        vec![
            TestTarget::Lib,
            TestTarget::Doc,
            TestTarget::Bin("app".to_string()),
            TestTarget::Bin("helper".to_string()),
            TestTarget::Integration("smoke".to_string()),
            TestTarget::Integration("shared".to_string()),
            TestTarget::BuildExamples,
        ],
        &TestFilters::default(),
    );
    turborepo_repository::native_tasks::ScopeNativeTasks::Available(tasks.into_boxed_slice())
}

#[test]
fn test_inputs_narrow_rust_harnesses_and_preserve_shared_and_non_rs_files() {
    let (_tmp, root) = tempdir_root();
    let packages = write_test_inputs_fixture(&root);
    let sources = test_inputs::Sources::from_packages(&root, &packages);
    let tasks = workspace_test_scope_tasks();
    let env = toolchain::TaskIOEnvironment::default();

    let exclusions = sources.exclusions(root.as_std_path(), &tasks, &env);
    let excluded = |task: &str, file: &str| {
        exclusions
            .get(task)
            .expect("expanded task present")
            .iter()
            .any(|glob| glob == &format!("!{file}"))
    };

    let cases = [
        ("crates/app/tests/smoke/cases.rs", "integration"),
        ("crates/app/tests/smoke/main.rs", "integration"),
        ("crates/app/examples/demo.rs", "examples"),
        ("crates/app/src/checks.rs", "unit"),
        ("crates/app/tests/shared.rs", "all"),
        ("crates/app/src/main.rs", "all"),
        ("crates/app/tests/fixture.txt", "all"),
    ];
    for (file, owner) in cases {
        for (group, task_names) in [
            ("unit", &["test:unit", "test:lib", "test:bin:app"][..]),
            (
                "integration",
                &["test:integration", "test:integration:smoke"][..],
            ),
            ("examples", &["test:examples"][..]),
            ("doc", &["test:doc"][..]),
        ] {
            let should_exclude = owner != "all" && owner != group && group != "doc";
            for &task_name in task_names {
                assert_eq!(
                    excluded(task_name, file),
                    should_exclude,
                    "task={task_name} file={file} owner={owner}"
                );
            }
        }
    }
    assert!(exclusions["test:doc"].is_empty());
}

#[test]
fn test_inputs_bail_out_for_rustflags_cargo_config_build_scripts_and_non_rs_includes() {
    let (_tmp, root) = tempdir_root();
    let packages = write_test_inputs_fixture(&root);
    let sources = test_inputs::Sources::from_packages(&root, &packages);
    let tasks = workspace_test_scope_tasks();

    // Unrelated RUSTFLAGS still narrows.
    let benign_env = toolchain::TaskIOEnvironment::new(HashMap::from([(
        "RUSTFLAGS".to_string(),
        "-C debuginfo=2".to_string(),
    )]));
    assert!(
        !sources
            .exclusions(root.as_std_path(), &tasks, &benign_env)
            .is_empty()
    );

    // Every RUSTFLAGS env form enabling cfg(test) bails out to broad inputs.
    for (key, flags) in [
        ("RUSTFLAGS", "--cfg test"),
        ("CARGO_ENCODED_RUSTFLAGS", "--cfg\x1ftest"),
        ("CARGO_BUILD_RUSTFLAGS", "--cfg=test"),
        (
            "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS",
            "--cfg test",
        ),
    ] {
        let env = toolchain::TaskIOEnvironment::new(HashMap::from([(
            key.to_string(),
            flags.to_string(),
        )]));
        assert!(
            sources
                .exclusions(root.as_std_path(), &tasks, &env)
                .is_empty(),
            "{key}={flags:?} must disable test input narrowing"
        );
    }

    // Cargo config setting test cfg or malformed TOML bails out, and removing it
    // restores narrowing.
    let empty_env = toolchain::TaskIOEnvironment::default();
    for config in [
        "[build]\nrustflags = [\"--cfg\", \"test\"]\n",
        "[build]\nrustdocflags = [\"--cfg=test\"]\n",
        "[build\nnot valid toml",
    ] {
        write(&root, &[".cargo", "config.toml"], config);
        assert!(
            sources
                .exclusions(root.as_std_path(), &tasks, &empty_env)
                .is_empty(),
            "config `{config}` must disable test input narrowing"
        );
    }
    std::fs::remove_file(
        root.join_components(&[".cargo", "config.toml"])
            .as_std_path(),
    )
    .unwrap();
    assert!(
        !sources
            .exclusions(root.as_std_path(), &tasks, &empty_env)
            .is_empty()
    );

    // Build script (`custom-build` target) disables narrowing so build-script-read
    // files stay included.
    let mut with_build_script = packages.clone();
    write(
        &root,
        &["crates", "app", "build.rs"],
        "fn main() { println!(\"cargo:rerun-if-changed=tests/smoke/cases.rs\"); }\n",
    );
    with_build_script[0].targets.push(
        serde_json::from_value(serde_json::json!({
            "name": "build-script-build",
            "kind": ["custom-build"],
            "src_path": root.join_components(&["crates", "app", "build.rs"]).to_string(),
            "test": false,
            "doctest": false
        }))
        .unwrap(),
    );
    let build_script_sources = test_inputs::Sources::from_packages(&root, &with_build_script);
    assert!(
        build_script_sources
            .exclusions(root.as_std_path(), &tasks, &empty_env)
            .is_empty()
    );

    // Non-.rs `include!` splicing a module declaration bails out conservatively.
    write(
        &root,
        &["crates", "app", "src", "generated.inc"],
        "mod checks;\n",
    );
    write(
        &root,
        &["crates", "app", "src", "main.rs"],
        "include!(\"generated.inc\");\nfn main() {}\n",
    );
    assert!(
        sources
            .exclusions(root.as_std_path(), &tasks, &empty_env)
            .is_empty()
    );
}

#[test]
fn build_state_shared_build_dir_and_config_isolation() {
    let (_tmp, root) = tempdir_root();
    write(&root, &["Cargo.toml"], "[workspace]\nmembers = []\n");
    write(&root, &["Cargo.lock"], "version = 4\n");
    let workspace = output_test_workspace(&root);
    let package = output_test_package();
    let contributor = CargoContributor::new(root.clone());
    let package_ctx = task_context(&contributor, &root, "app", "crates/app");
    let contract = CargoTaskContract::new(root.clone(), package.clone(), Some(workspace.clone()));

    let baseline_io = derived_build_io(
        &root,
        workspace.clone(),
        &toolchain::TaskIOEnvironment::default(),
    );
    assert!(HASHED_ENV_VARS.contains(&"CARGO_BUILD_BUILD_DIR"));
    assert!(
        baseline_io
            .env
            .contains(&"CARGO_BUILD_BUILD_DIR".to_string())
    );
    assert_eq!(
        baseline_io.outputs,
        toolchain::DerivedOutputs::Resolved(vec!["../../target/debug/app".to_string()])
    );

    let shared_env = toolchain::TaskIOEnvironment::new(HashMap::from([(
        "CARGO_BUILD_BUILD_DIR".to_string(),
        root.join_component("shared-build").to_string(),
    )]));
    let shared_io = derived_build_io(&root, workspace.clone(), &shared_env);
    assert_eq!(
        shared_io.outputs, baseline_io.outputs,
        "CARGO_BUILD_BUILD_DIR must not relocate Cargo target outputs"
    );
    assert_eq!(
        cargo_output_layout(
            &root,
            &workspace,
            &package,
            &toolchain::TaskIOContext {
                task_args: None,
                environment: &shared_env,
            },
        ),
        Some(CargoOutputLayout {
            profile: "debug".to_string(),
            target: None,
            target_directory: root.join_component(TARGET_DIR),
        })
    );

    let mut command = std::process::Command::new("cargo");
    command.args(["build", "--package=app", "--locked"]);
    let baseline_plan = contract
        .compiler_cache("build", &command, "v1")
        .expect("clean default build is eligible for compiler cache");
    assert_eq!(
        build_state::plan(&root, &workspace, &package, "build", &command, "v1").as_ref(),
        Some(&baseline_plan)
    );

    let mut env_shared = std::process::Command::new("cargo");
    env_shared.args(["build", "--package=app", "--locked"]).env(
        "CARGO_BUILD_BUILD_DIR",
        root.join_component("shared-build").as_str(),
    );
    assert_eq!(
        contract.compiler_cache("build", &env_shared, "v1"),
        None,
        "CARGO_BUILD_BUILD_DIR disables compiler cache"
    );

    for config_name in ["config.toml", "config"] {
        let config_path = root.join_components(&[".cargo", config_name]);

        write(
            &root,
            &[".cargo", config_name],
            "[build]\nbuild-dir = \"shared-build\"\n",
        );
        let influence = cargo_config_influence(&root, &CargoHomeEnvironment::default());
        assert!(!influence.repository_alters_output_layout, "{config_name}");
        assert!(!influence.repository_config_untracked, "{config_name}");
        let config_io = contract
            .derived_task_io(
                &package_ctx,
                "build",
                "../..",
                &[],
                true,
                &toolchain::TaskIOContext {
                    task_args: None,
                    environment: &toolchain::TaskIOEnvironment::default(),
                },
            )
            .unwrap();
        assert_eq!(config_io.outputs, baseline_io.outputs, "{config_name}");
        assert!(
            config_io
                .input_globs
                .iter()
                .any(|glob| glob.ends_with(".cargo/config.toml"))
        );

        for (key, value) in [
            ("build-dir", "\"shared-build\""),
            ("rustc-wrapper", "\"sccache\""),
            ("rustc-workspace-wrapper", "\"clippy-driver\""),
        ] {
            write(
                &root,
                &[".cargo", config_name],
                &format!("[build]\n{key} = {value}\n"),
            );
            assert_eq!(
                build_state::plan(&root, &workspace, &package, "build", &command, "v1"),
                None,
                "{config_name} [build].{key} disables compiler cache"
            );
        }

        std::fs::remove_file(config_path.as_std_path()).unwrap();
        assert_eq!(
            build_state::plan(&root, &workspace, &package, "build", &command, "v1").as_ref(),
            Some(&baseline_plan),
            "removing {config_name} restores compiler cache eligibility"
        );
    }
}

#[test]
fn build_state_clean_profile_toggles_offline_and_bailouts() {
    let (_tmp, root) = tempdir_root();
    write(&root, &["Cargo.toml"], "[workspace]\nmembers = []\n");
    write(&root, &["Cargo.lock"], "version = 4\n");
    let workspace = output_test_workspace(&root);
    let package = output_test_package();

    let cargo_cmd = |args: &[&str]| {
        let mut cmd = std::process::Command::new("cargo");
        cmd.args(args);
        cmd
    };

    let debug_test = cargo_cmd(&["test", "--package=app", "--locked"]);
    let debug_build = cargo_cmd(&["build", "--package=app", "--locked"]);
    let release_build = cargo_cmd(&["build", "--package=app", "--locked", "--release"]);
    let ci_build = cargo_cmd(&["build", "--package=app", "--locked", "--profile=ci"]);

    let debug_test_plan =
        build_state::plan(&root, &workspace, &package, "test", &debug_test, "v1").unwrap();
    let debug_build_plan =
        build_state::plan(&root, &workspace, &package, "build", &debug_build, "v1").unwrap();
    let release_build_plan =
        build_state::plan(&root, &workspace, &package, "build", &release_build, "v1").unwrap();
    let ci_build_plan =
        build_state::plan(&root, &workspace, &package, "build", &ci_build, "v1").unwrap();
    let distinct_keys: HashSet<_> = [
        &debug_test_plan.key,
        &debug_build_plan.key,
        &release_build_plan.key,
        &ci_build_plan.key,
    ]
    .into_iter()
    .collect();
    assert_eq!(distinct_keys.len(), 4);

    std::fs::create_dir_all(root.join_components(&["target", "debug"]).as_std_path()).unwrap();
    assert_eq!(
        build_state::plan(&root, &workspace, &package, "test", &debug_test, "v1"),
        None
    );
    assert_eq!(
        build_state::plan(&root, &workspace, &package, "build", &debug_build, "v1"),
        None
    );
    assert_eq!(
        build_state::plan(&root, &workspace, &package, "build", &release_build, "v1").as_ref(),
        Some(&release_build_plan)
    );
    assert_eq!(
        build_state::plan(&root, &workspace, &package, "build", &ci_build, "v1").as_ref(),
        Some(&ci_build_plan)
    );
    std::fs::remove_dir_all(root.join_components(&["target", "debug"]).as_std_path()).unwrap();

    write(&root, &["target", "release"], "marker");
    assert_eq!(
        build_state::plan(&root, &workspace, &package, "build", &release_build, "v1"),
        None
    );
    assert_eq!(
        build_state::plan(&root, &workspace, &package, "build", &debug_build, "v1").as_ref(),
        Some(&debug_build_plan)
    );
    std::fs::remove_file(root.join_components(&["target", "release"]).as_std_path()).unwrap();

    #[cfg(unix)]
    {
        let dangling = root.join_components(&["target", "ci"]);
        std::os::unix::fs::symlink(
            root.join_component("missing").as_std_path(),
            dangling.as_std_path(),
        )
        .unwrap();
        assert_eq!(
            build_state::plan(&root, &workspace, &package, "build", &ci_build, "v1"),
            None,
            "symlink at target/<profile> must fail closed via symlink_metadata"
        );
        assert_eq!(
            build_state::plan(&root, &workspace, &package, "build", &debug_build, "v1").as_ref(),
            Some(&debug_build_plan)
        );
        std::fs::remove_file(dangling.as_std_path()).unwrap();
    }

    let ambient_offline = ProbeEnv::default()
        .var_os("CARGO_NET_OFFLINE")
        .is_some_and(|v| v == "true");
    assert_eq!(debug_build_plan.offline, ambient_offline);
    for flag in ["--offline", "--frozen"] {
        let cmd = cargo_cmd(&["build", "--package=app", "--locked", flag]);
        let plan = build_state::plan(&root, &workspace, &package, "build", &cmd, "v1").unwrap();
        assert!(plan.offline, "{flag} must mark compiler cache plan offline");
    }
    for config_name in ["config.toml", "config"] {
        let path = root.join_components(&[".cargo", config_name]);
        write(&root, &[".cargo", config_name], "[net]\noffline = false\n");
        let online =
            build_state::plan(&root, &workspace, &package, "build", &debug_build, "v1").unwrap();
        assert_eq!(
            online.offline, ambient_offline,
            "{config_name} offline=false"
        );
        assert_ne!(
            online.key, debug_build_plan.key,
            "benign {config_name} must participate in the compatibility key"
        );
        write(&root, &[".cargo", config_name], "[net]\noffline = true\n");
        let offline =
            build_state::plan(&root, &workspace, &package, "build", &debug_build, "v1").unwrap();
        assert!(offline.offline, "{config_name} [net].offline = true");
        std::fs::remove_file(path.as_std_path()).unwrap();
    }

    let (_other_tmp, other_root) = tempdir_root();
    write(&other_root, &["Cargo.toml"], "[workspace]\nmembers = []\n");
    write(&other_root, &["Cargo.lock"], "version = 4\n");
    let other_workspace = output_test_workspace(&other_root);
    for target_dir_value in [
        "target".to_string(),
        root.join_component("target").to_string(),
    ] {
        let mut with_default = cargo_cmd(&["build", "--package=app", "--locked"]);
        with_default.env("CARGO_TARGET_DIR", &target_dir_value);
        let plan =
            build_state::plan(&root, &workspace, &package, "build", &with_default, "v1").unwrap();
        assert_eq!(
            plan.key, debug_build_plan.key,
            "default CARGO_TARGET_DIR={target_dir_value} must not split compiler cache key"
        );

        let mut other_with_default = cargo_cmd(&["build", "--package=app", "--locked"]);
        other_with_default.env(
            "CARGO_TARGET_DIR",
            other_root.join_component("target").as_str(),
        );
        let other_plan = build_state::plan(
            &other_root,
            &other_workspace,
            &package,
            "build",
            &other_with_default,
            "v1",
        )
        .unwrap();
        assert_eq!(plan.key, other_plan.key);
    }

    let mut custom_target_arg = cargo_cmd(&[
        "build",
        "--package=app",
        "--locked",
        "--target=aarch64-apple-darwin",
    ]);
    assert_eq!(
        build_state::plan(
            &root,
            &workspace,
            &package,
            "build",
            &custom_target_arg,
            "v1"
        ),
        None
    );
    custom_target_arg = cargo_cmd(&["build", "--package=app", "--locked"]);
    custom_target_arg.env("CARGO_BUILD_TARGET", "aarch64-apple-darwin");
    assert_eq!(
        build_state::plan(
            &root,
            &workspace,
            &package,
            "build",
            &custom_target_arg,
            "v1"
        ),
        None
    );
    let mut custom_target_dir_env = cargo_cmd(&["build", "--package=app", "--locked"]);
    custom_target_dir_env.env("CARGO_TARGET_DIR", "custom-target");
    assert_eq!(
        build_state::plan(
            &root,
            &workspace,
            &package,
            "build",
            &custom_target_dir_env,
            "v1"
        ),
        None
    );
    let mut custom_workspace = workspace.clone();
    custom_workspace.target_directory = root.join_component("configured-target");
    assert_eq!(
        build_state::plan(
            &root,
            &custom_workspace,
            &package,
            "build",
            &debug_build,
            "v1"
        ),
        None
    );

    for subcommand in ["check", "clippy", "fmt", "run"] {
        let cmd = cargo_cmd(&[subcommand, "--package=app"]);
        assert_eq!(
            build_state::plan(&root, &workspace, &package, subcommand, &cmd, "v1"),
            None,
            "subcommand {subcommand} must not use compiler cache"
        );
    }
    let no_workspace_contract = CargoTaskContract::new(root.clone(), package.clone(), None);
    assert_eq!(
        no_workspace_contract.compiler_cache("build", &debug_build, "v1"),
        None
    );
    let mut no_compiler = workspace.clone();
    no_compiler.compiler = None;
    assert_eq!(
        build_state::plan(&root, &no_compiler, &package, "build", &debug_build, "v1"),
        None
    );
    let mut unresolved = workspace.clone();
    unresolved.internal_relationships_resolved = false;
    assert_eq!(
        build_state::plan(&root, &unresolved, &package, "build", &debug_build, "v1"),
        None
    );
    for var in [
        "RUSTC_WRAPPER",
        "RUSTC_WORKSPACE_WRAPPER",
        "CARGO_BUILD_RUSTC_WRAPPER",
        "CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER",
        "SCCACHE_DIR",
        "SCCACHE_CACHE_SIZE",
    ] {
        let mut cmd = cargo_cmd(&["build", "--package=app", "--locked"]);
        cmd.env(var, "custom");
        assert_eq!(
            build_state::plan(&root, &workspace, &package, "build", &cmd, "v1"),
            None,
            "{var} must disable compiler cache"
        );
    }
    for var in [
        "RUSTFLAGS",
        "CARGO_ENCODED_RUSTFLAGS",
        "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS",
    ] {
        let mut cmd = cargo_cmd(&["build", "--package=app", "--locked"]);
        cmd.env(var, "-C target-cpu=native");
        assert_eq!(
            build_state::plan(&root, &workspace, &package, "build", &cmd, "v1"),
            None,
            "{var} with target-cpu=native must disable compiler cache"
        );
    }
    for config_contents in [
        "[build]\nrustflags = [\"-C\", \"target-cpu=native\"]\n",
        "[build\ninvalid = toml",
    ] {
        write(&root, &[".cargo", "config.toml"], config_contents);
        assert_eq!(
            build_state::plan(&root, &workspace, &package, "build", &debug_build, "v1"),
            None,
            "{config_contents:?} must disable compiler cache"
        );
    }
    std::fs::remove_file(
        root.join_components(&[".cargo", "config.toml"])
            .as_std_path(),
    )
    .unwrap();

    write(
        &root,
        &["Cargo.toml"],
        "[workspace]\nmembers = []\n# edited\n",
    );
    let edited_manifest =
        build_state::plan(&root, &workspace, &package, "build", &debug_build, "v1").unwrap();
    assert_ne!(edited_manifest.key, debug_build_plan.key);
    std::fs::remove_file(root.join_component("Cargo.lock").as_std_path()).unwrap();
    assert_eq!(
        build_state::plan(&root, &workspace, &package, "build", &debug_build, "v1"),
        None
    );
}

#[test]
fn cargo_output_layout_isolates_profiles_targets_directories_and_rejects_escapes() {
    let (_tmp, root) = tempdir_root();
    let contributor = CargoContributor::new(root.clone());
    let app_ctx = task_context(&contributor, &root, "app", "crates/app");
    let lib_ctx = task_context(&contributor, &root, "lib-a", "crates/lib-a");
    let workspace_ctx = task_context(&contributor, &root, "fixture-ws", "");

    let target_dir_cases = [
        ("target", None, None, "target"),
        ("configured-target", None, None, "configured-target"),
        ("configured-target", Some("env-target"), None, "env-target"),
        (
            "configured-target",
            Some("env-target"),
            Some("cli-target"),
            "cli-target",
        ),
    ];
    let target_cases = [
        (None, None, None, "app"),
        (
            Some("aarch64-apple-darwin"),
            None,
            Some("aarch64-apple-darwin"),
            "app",
        ),
        (
            Some("aarch64-apple-darwin"),
            Some("x86_64-pc-windows-msvc"),
            Some("x86_64-pc-windows-msvc"),
            "app.exe",
        ),
    ];
    let profile_cases: [(&[&str], &str); 3] = [
        (&[], "debug"),
        (&["--release"], "release"),
        (&["--profile=ci"], "ci"),
    ];

    let mut seen_outputs = HashSet::new();
    for (ws_dir, env_dir, cli_dir, expected_dir) in target_dir_cases {
        let mut workspace = output_test_workspace(&root);
        workspace.target_directory = root.join_component(ws_dir);
        let contract = CargoTaskContract::new(root.clone(), output_test_package(), Some(workspace));

        for (env_target, cli_target, expected_target, expected_bin) in target_cases {
            for (profile_args, expected_profile) in profile_cases {
                let mut args: Vec<String> =
                    profile_args.iter().map(|arg| (*arg).to_string()).collect();
                if let Some(target) = cli_target {
                    args.push(format!("--target={target}"));
                }
                if let Some(dir) = cli_dir {
                    args.push(format!("--target-dir={dir}"));
                }
                let mut env_map = HashMap::new();
                if let Some(target) = env_target {
                    env_map.insert("CARGO_BUILD_TARGET".to_string(), target.to_string());
                }
                if let Some(dir) = env_dir {
                    env_map.insert("CARGO_TARGET_DIR".to_string(), dir.to_string());
                }
                let environment = toolchain::TaskIOEnvironment::new(env_map);
                let io = contract
                    .derived_task_io(
                        &app_ctx,
                        "build",
                        "../..",
                        &[],
                        true,
                        &toolchain::TaskIOContext {
                            task_args: Some(&args),
                            environment: &environment,
                        },
                    )
                    .unwrap();
                let expected = match expected_target {
                    Some(triple) => {
                        format!("../../{expected_dir}/{triple}/{expected_profile}/{expected_bin}")
                    }
                    None => format!("../../{expected_dir}/{expected_profile}/{expected_bin}"),
                };
                assert_eq!(
                    io.outputs,
                    toolchain::DerivedOutputs::Resolved(vec![expected.clone()]),
                    "ws_dir={ws_dir}, env_dir={env_dir:?}, cli_dir={cli_dir:?}, \
                     env_target={env_target:?}, cli_target={cli_target:?}, \
                     profile_args={profile_args:?}"
                );
                assert!(!expected.contains('*'));
                assert!(
                    seen_outputs.insert(expected.clone()),
                    "distinct layout resolved to overlapping output path {expected}"
                );
            }
        }
    }
    assert_eq!(seen_outputs.len(), 4 * 3 * 3);

    let multi_deliverables = [
        Deliverable {
            name: "tool".to_string(),
            kind: DeliverableKind::Bin,
        },
        Deliverable {
            name: "native".to_string(),
            kind: DeliverableKind::Cdylib,
        },
        Deliverable {
            name: "archive".to_string(),
            kind: DeliverableKind::Staticlib,
        },
    ];
    for (platform, expected) in [
        (
            CargoTargetPlatform::Unix,
            vec![
                "../../target/release/tool",
                "../../target/release/libnative.so",
                "../../target/release/libarchive.a",
            ],
        ),
        (
            CargoTargetPlatform::Apple,
            vec![
                "../../target/release/tool",
                "../../target/release/libnative.dylib",
                "../../target/release/libarchive.a",
            ],
        ),
        (
            CargoTargetPlatform::WindowsMsvc,
            vec![
                "../../target/release/tool.exe",
                "../../target/release/native.dll",
                "../../target/release/archive.lib",
            ],
        ),
        (
            CargoTargetPlatform::WindowsGnu,
            vec![
                "../../target/release/tool.exe",
                "../../target/release/native.dll",
                "../../target/release/libarchive.a",
            ],
        ),
    ] {
        assert_eq!(
            deliverable_output_paths(
                "../../target",
                None,
                "release",
                platform,
                &multi_deliverables
            ),
            expected
        );
    }

    let workspace = output_test_workspace(&root);
    let package = output_test_package();
    let empty_env = toolchain::TaskIOEnvironment::default();
    for bad_dir in [
        "target/*",
        "target/?",
        "target/[a]",
        "target/{a,b}",
        "../outside",
        "nested/../../outside",
    ] {
        let cli_args = [format!("--target-dir={bad_dir}")];
        assert_eq!(
            cargo_output_layout(
                &root,
                &workspace,
                &package,
                &toolchain::TaskIOContext {
                    task_args: Some(&cli_args),
                    environment: &empty_env,
                },
            ),
            None,
            "--target-dir={bad_dir} must fail closed"
        );
        let env = toolchain::TaskIOEnvironment::new(HashMap::from([(
            "CARGO_TARGET_DIR".to_string(),
            bad_dir.to_string(),
        )]));
        assert_eq!(
            cargo_output_layout(
                &root,
                &workspace,
                &package,
                &toolchain::TaskIOContext {
                    task_args: None,
                    environment: &env,
                },
            ),
            None,
            "CARGO_TARGET_DIR={bad_dir} must fail closed"
        );
    }

    #[cfg(any(unix, windows))]
    {
        let outside = tempfile::tempdir().unwrap();
        let link = root.join_component("escape-link");
        #[cfg(unix)]
        std::os::unix::fs::symlink(outside.path(), link.as_std_path()).unwrap();
        #[cfg(windows)]
        {
            let status = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(link.as_std_path())
                .arg(outside.path())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .unwrap();
            assert!(status.success());
        }
        let env = toolchain::TaskIOEnvironment::new(HashMap::from([(
            "CARGO_TARGET_DIR".to_string(),
            "escape-link/build".to_string(),
        )]));
        let io = derived_build_io(&root, workspace.clone(), &env);
        assert_eq!(io.outputs, toolchain::DerivedOutputs::Unavailable);
        assert_eq!(io.input_safety, toolchain::DerivedInputSafety::Tracked);
    }

    let lib_details = CargoPackageDetails {
        kind: CargoPackageKind::Library,
        deliverables: Vec::new(),
        manifest_alters_output_layout: false,
    };
    assert_eq!(
        cargo_task_defaults(&lib_details, "build").cache,
        Some(false)
    );
    let lib_contract = CargoTaskContract::new(root.clone(), lib_details, Some(workspace.clone()));
    let lib_build = lib_contract
        .derived_task_io(
            &lib_ctx,
            "build",
            "../..",
            &[],
            true,
            &toolchain::TaskIOContext {
                task_args: None,
                environment: &empty_env,
            },
        )
        .unwrap();
    assert_eq!(lib_build.outputs, toolchain::DerivedOutputs::Unavailable);
    assert_eq!(
        lib_build.cache_reason.as_deref(),
        Some("Cargo library artifacts have no stable outputs for Turborepo to restore")
    );

    let app_contract = CargoTaskContract::new(root.clone(), package, Some(workspace.clone()));
    for task in ["test", "check", "lint", "format", "run", "dev"] {
        let io = app_contract
            .derived_task_io(
                &app_ctx,
                task,
                "../..",
                &[],
                true,
                &toolchain::TaskIOContext {
                    task_args: None,
                    environment: &empty_env,
                },
            )
            .unwrap();
        assert_eq!(
            io.outputs,
            toolchain::DerivedOutputs::Resolved(Vec::new()),
            "entrypoint {task}"
        );
        let has_ci = io
            .env
            .iter()
            .any(|var| matches!(var.as_str(), "CI" | "TF_BUILD"));
        assert_eq!(has_ci, task != "format", "entrypoint {task} CI env gating");
    }

    let ws_contract = CargoTaskContract::new(
        root.clone(),
        CargoPackageDetails {
            kind: CargoPackageKind::Workspace,
            deliverables: Vec::new(),
            manifest_alters_output_layout: false,
        },
        Some(workspace),
    );
    for task in ["test", "check", "lint", "format"] {
        let io = ws_contract
            .derived_task_io(
                &workspace_ctx,
                task,
                "",
                &[app_ctx.clone(), lib_ctx.clone()],
                true,
                &toolchain::TaskIOContext {
                    task_args: None,
                    environment: &empty_env,
                },
            )
            .unwrap();
        assert_eq!(
            io.outputs,
            toolchain::DerivedOutputs::Resolved(Vec::new()),
            "workspace {task}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn cargo_contributor_discovers_repository_config_target_directory_for_derived_outputs() {
    let (_tmp, root) = tempdir_root();
    let cargo_home = root.join_component(".isolated-cargo-home");
    std::fs::create_dir_all(cargo_home.as_std_path()).unwrap();
    write_fixture_workspace(&root);
    write(
        &root,
        &[".cargo", "config.toml"],
        "[build]\ntarget-dir = \"configured-target\"\n",
    );

    let probe_env =
        ProbeEnv::from_managed_overrides([("CARGO_HOME".to_string(), cargo_home.to_string())]);
    let contributor = CargoContributor::new_with_options(root.clone(), true, probe_env.clone());
    let discovered = contributor.discover_packages().unwrap();
    let app_contract = discovered
        .packages()
        .iter()
        .cloned()
        .find_map(|package| {
            let parts = package.into_parts();
            (parts.name.as_deref() == Some("app")).then(|| parts.task_contract.unwrap())
        })
        .expect("app package discovered");
    let app_ctx = task_context(&contributor, &root, "app", "crates/app");
    let lib_ctx = task_context(&contributor, &root, "lib-a", "crates/lib-a");
    let environment = toolchain::TaskIOEnvironment::default();
    let io = app_contract
        .derived_task_io(
            &app_ctx,
            "build",
            "../..",
            &[lib_ctx],
            true,
            &toolchain::TaskIOContext {
                task_args: None,
                environment: &environment,
            },
        )
        .unwrap();

    let (_, host_target) = rustc_info(&root, &probe_env).unwrap();
    let platform = target_platform(&host_target).unwrap();
    let basename = deliverable_basename(
        &Deliverable {
            name: "app".to_string(),
            kind: DeliverableKind::Bin,
        },
        platform,
    );
    assert_eq!(
        io.outputs,
        toolchain::DerivedOutputs::Resolved(vec![format!(
            "../../configured-target/debug/{basename}"
        )])
    );
    assert_eq!(io.input_safety, toolchain::DerivedInputSafety::Tracked);
    assert!(
        io.input_globs
            .contains(&"../../.cargo/config.toml".to_string())
    );

    let mut build_cmd = std::process::Command::new("cargo");
    build_cmd.args(["build", "--package=app", "--locked"]);
    assert_eq!(
        app_contract
            .execution_contract()
            .unwrap()
            .compiler_cache("build", &build_cmd, "v1"),
        None,
        "non-default target-dir from .cargo/config.toml disables compiler cache"
    );
}
