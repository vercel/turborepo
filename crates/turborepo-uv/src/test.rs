use std::ffi::OsString;

use turborepo_repository::{
    package_graph::{PackageName, PackageTaskContext, PackageTaskContextKind},
    test_support::{
        assert_conformance_dependencies, assert_conformance_scopes, ecosystem_conformance_cases,
        materialize_conformance_files,
    },
};

use super::{contributor::*, discovery::*, manifest::*, prune::*, resolution::*, tasks::*, *};

#[test]
fn uv_domain_constants_are_stable() {
    assert_eq!(RESOLUTION_DOMAIN.as_str(), "python");
    assert_eq!(PRUNE_DOMAIN.as_str(), "python");
    assert_eq!(PYPROJECT_TOML, "pyproject.toml");
    assert_eq!(UV_LOCK, "uv.lock");
}

#[test]
fn only_the_managed_uv_inside_the_repository_is_trusted() {
    let root =
        AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();
    let bin = root.as_std_path().join(".turbo/tools/generation-1/bin");
    let host = std::path::Path::new(if cfg!(windows) {
        r"C:\bin\uv"
    } else {
        "/bin/uv"
    });
    assert!(trusted_uv(host, &root, None).is_ok());
    assert!(trusted_uv(&bin.join("uv"), &root, Some(&bin)).is_ok());
    for uv in [
        root.as_std_path().join("uv"),
        root.as_std_path().join(".turbo/tools/generation-2/bin/uv"),
        bin.join("nested/uv"),
    ] {
        assert!(trusted_uv(&uv, &root, Some(&bin)).is_err(), "{uv:?}");
    }
    assert!(trusted_uv(&bin.join("uv"), &root, None).is_err());
}

#[cfg(unix)]
#[test]
fn toolchain_identities_use_probe_env_without_global_state() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempfile::tempdir().unwrap();
    let root = AbsoluteSystemPathBuf::try_from(temp.path()).unwrap();
    let managed_bin = temp.path().join(".turbo/tools/gen-1/bin");
    let untrusted_bin = temp.path().join(".turbo/tools/gen-2/bin");
    std::fs::create_dir_all(&managed_bin).unwrap();
    std::fs::create_dir_all(&untrusted_bin).unwrap();

    let python_path = managed_bin.join("python3");
    std::fs::write(&python_path, "#!/bin/sh\necho \"Python 3.12.12\"\n").unwrap();
    std::fs::set_permissions(&python_path, std::fs::Permissions::from_mode(0o755)).unwrap();

    let uv_script = format!(
        "#!/bin/sh\ncase \"$1\" in\n--version) echo \"uv 0.13.0 ($UV_PYTHON)\" ;;\npython) echo \
         '{}' ;;\n*) exit 1 ;;\nesac\n",
        python_path.display()
    );
    for bin in [&managed_bin, &untrusted_bin] {
        let uv_path = bin.join("uv");
        std::fs::write(&uv_path, &uv_script).unwrap();
        std::fs::set_permissions(&uv_path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    let managed_path = std::env::join_paths([
        managed_bin.as_path(),
        std::path::Path::new("/usr/bin"),
        std::path::Path::new("/bin"),
    ])
    .unwrap()
    .into_string()
    .unwrap();
    let managed_env = ProbeEnv::from_managed_overrides([
        ("PATH".to_string(), managed_path),
        ("UV_PYTHON".to_string(), "cpython-3.12.12-test".to_string()),
    ]);
    let identity = toolchain_identities(&root, &managed_env).unwrap();
    assert_eq!(
        identity.packages[0].version,
        "uv 0.13.0 (cpython-3.12.12-test)"
    );
    assert!(
        identity.packages[1]
            .version
            .starts_with("Python 3.12.12\nhost:")
    );
    assert!(std::env::var_os("UV_PYTHON").is_none());

    let empty_managed = temp.path().join(".turbo/tools/gen-empty/bin");
    std::fs::create_dir_all(&empty_managed).unwrap();
    let untrusted_path = std::env::join_paths([
        empty_managed.as_path(),
        untrusted_bin.as_path(),
        std::path::Path::new("/usr/bin"),
        std::path::Path::new("/bin"),
    ])
    .unwrap()
    .into_string()
    .unwrap();
    let untrusted_env = ProbeEnv::from_managed_overrides([("PATH".to_string(), untrusted_path)]);
    let Err(err) = toolchain_identities(&root, &untrusted_env) else {
        panic!("untrusted in-repo uv should be rejected");
    };
    assert!(err.contains("inside the repository"), "{err}");
}

#[test]
fn test_workspace_metadata_external_closures() {
    let metadata: UvWorkspaceMetadata = serde_json::from_value(serde_json::json!({
        "members": [{ "name": "app", "path": "/workspace/app", "id": "app" }],
        "resolution": {
            "app": {
                "name": "app",
                "version": "0.1.0",
                "source": { "editable": "/workspace/app" },
                "dependencies": [{ "id": "six" }]
            },
            "six": {
                "name": "six",
                "version": "1.17.0",
                "source": { "registry": { "url": "https://pypi.org/simple" } },
                "dependencies": [],
                "sdist": { "hashes": { "sha256": "sdist" } },
                "wheels": [{ "hashes": { "sha256": "wheel" } }]
            }
        }
    }))
    .unwrap();

    let closure = metadata_closure(&metadata, "app").unwrap();
    assert_eq!(closure.len(), 1);
    let package = closure.iter().next().unwrap();
    assert_eq!(package.key, "six");
    assert_eq!(
        package.version,
        "1.17.0 registry+url=https://pypi.org/simple sha256:sdist sha256:wheel"
    );
}

struct UvLockObservation {
    root: AbsoluteSystemPathBuf,
    metadata: UvWorkspaceMetadata,
    lockfile: String,
}

impl RepositoryContributor for UvLockObservation {
    fn id(&self) -> ToolchainId {
        ToolchainId::PYTHON
    }

    fn discover_packages(
        &self,
    ) -> Result<
        turborepo_repository::toolchain::DiscoveredPackages,
        turborepo_repository::toolchain::Error,
    > {
        let workspace = discover_workspace_from_manifests(&self.root, false)
            .map_err(|error| toolchain::Error::Failed(Box::new(error)))?;
        assemble_uv_contribution(
            &self.root,
            workspace,
            Some(self.metadata.clone()),
            Ok(self.lockfile.clone()),
            None,
            vec![WorkspaceRoot::new("uv", self.root.clone())],
            &ProbeEnv::default(),
            || Err("fixture has no native toolchain identity".to_string()),
        )
    }

    fn discover_package_scopes(
        &self,
    ) -> Result<
        turborepo_repository::toolchain::DiscoveredPackageScopes,
        turborepo_repository::toolchain::Error,
    > {
        let observed = self.discover_packages()?;
        Ok(toolchain::DiscoveredPackageScopes::from_full_observation(
            observed.packages(),
            observed.workspace_roots(),
        ))
    }
}

#[tokio::test]
async fn injected_uv_lock_observations_scope_dependency_fingerprints() {
    let tmp = tempfile::tempdir().unwrap();
    let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
    root.join_component(PYPROJECT_TOML)
        .create_with_contents(
            "[tool.turbo]\nname = 'acme'\n[tool.uv.workspace]\nmembers = ['packages/*']\n",
        )
        .unwrap();
    for (name, extra) in [
        (
            "py-app",
            "dependencies = ['py-lib', 'ruff>=0.12']\n[tool.uv.sources]\npy-lib = { workspace = \
             true }\n",
        ),
        ("py-lib", ""),
    ] {
        let manifest = root.join_components(&["packages", name, PYPROJECT_TOML]);
        manifest.parent().unwrap().create_dir_all().unwrap();
        manifest
            .create_with_contents(format!(
                "[project]\nname = '{name}'\nversion = '0.1.0'\n{extra}"
            ))
            .unwrap();
    }
    let metadata = |ruff_version: &str| -> UvWorkspaceMetadata {
        serde_json::from_value(serde_json::json!({
            "members": [
                {"name":"py-app","path":"/workspace/packages/py-app","id":"app"},
                {"name":"py-lib","path":"/workspace/packages/py-lib","id":"lib"}
            ],
            "resolution": {
                "app": {
                    "name":"py-app", "version":"0.1.0",
                    "source":{"editable":"/workspace/packages/py-app"},
                    "dependencies":[{"id":"lib"},{"id":"ruff"}]
                },
                "lib": {
                    "name":"py-lib", "version":"0.1.0",
                    "source":{"editable":"/workspace/packages/py-lib"},
                    "dependencies":[]
                },
                "ruff": {
                    "name":"ruff", "version":ruff_version,
                    "source":{"registry":{"url":"https://pypi.org/simple"}},
                    "dependencies":[],
                    "wheels":[{"hashes":{"sha256":"ruff-wheel"}}]
                }
            }
        }))
        .unwrap()
    };
    async fn graph_for(
        root: &AbsoluteSystemPathBuf,
        metadata: UvWorkspaceMetadata,
        lockfile: &str,
    ) -> turborepo_repository::package_graph::PackageGraph {
        turborepo_javascript::graph_builder_optional(root, None)
            .with_package_jsons(Some(HashMap::new()))
            .with_contributor(Arc::new(UvLockObservation {
                root: root.clone(),
                metadata,
                lockfile: lockfile.to_string(),
            }))
            .with_resolution_diff(Arc::new(UvResolutionDiff))
            .build()
            .await
            .unwrap()
    }
    let initial_lock = concat!(
        "version = 1\n",
        "[[package]]\nname = 'py-app'\nversion = '0.1.0'\n",
        "[[package]]\nname = 'py-lib'\nversion = '0.1.0'\n",
        "[[package]]\nname = 'ruff'\nversion = '0.12.0'\n",
    );
    let comment_lock = format!("{initial_lock}\n# metadata only\n");
    let upgraded_lock = initial_lock.replace("version = '0.12.0'", "version = '0.12.1'");
    let before = graph_for(&root, metadata("0.12.0"), initial_lock).await;
    let comment_only = graph_for(&root, metadata("0.12.0"), &comment_lock).await;
    let upgraded = graph_for(&root, metadata("0.12.1"), &upgraded_lock).await;
    let fingerprint = |graph: &turborepo_repository::package_graph::PackageGraph, name: &str| {
        graph.package_resolution_states()[name]
            .task_hash()
            .expect("resolved package fingerprint")
            .to_string()
    };
    for name in ["py-app", "py-lib", "acme"] {
        assert_eq!(
            fingerprint(&before, name),
            fingerprint(&comment_only, name),
            "metadata-only lockfile edits do not change {name}'s closure"
        );
    }
    assert_ne!(
        fingerprint(&before, "py-app"),
        fingerprint(&upgraded, "py-app")
    );
    assert_ne!(fingerprint(&before, "acme"), fingerprint(&upgraded, "acme"));
    assert_eq!(
        fingerprint(&before, "py-lib"),
        fingerprint(&upgraded, "py-lib")
    );
    assert_eq!(
        before
            .filtering_relationships()
            .transitive_dependencies(&PackageName::from("py-app"))
            .unwrap(),
        [PackageName::from("py-lib")],
        "an unaffected library remains a build prerequisite"
    );

    use turborepo_repository::change_mapper::{
        ChangeMapper, ChangedResolutionFile, GlobalDepsPackageChangeMapper, LockfileContents,
        PackageChanges,
    };
    let lock_path = AnchoredSystemPathBuf::try_from(UV_LOCK).unwrap();
    let changed = HashSet::from([lock_path.clone()]);
    let classify = |graph: &turborepo_repository::package_graph::PackageGraph, current: &str| {
        root.join_component(UV_LOCK)
            .create_with_contents(current)
            .unwrap();
        let detector =
            GlobalDepsPackageChangeMapper::new(graph, std::iter::empty::<&str>()).unwrap();
        let mapper = ChangeMapper::new(graph, Vec::new(), detector);
        mapper
            .changed_packages(
                changed.clone(),
                LockfileContents::Changed(vec![ChangedResolutionFile {
                    path: lock_path.clone(),
                    previous_contents: initial_lock.as_bytes().to_vec(),
                }]),
            )
            .unwrap()
    };
    let PackageChanges::Some(comment_only_changes) = classify(&comment_only, &comment_lock) else {
        panic!("a lockfile comment must not cause global invalidation");
    };
    assert!(
        comment_only_changes
            .keys()
            .all(|package| package.name == PackageName::Root),
        "metadata-only lock edits must not affect members: {comment_only_changes:?}"
    );
    let PackageChanges::Some(upgrade_changes) = classify(&upgraded, &upgraded_lock) else {
        panic!("a single distribution update must not affect every package");
    };
    let changed_names = upgrade_changes
        .keys()
        .map(|package| package.name.clone())
        .collect::<HashSet<_>>();
    assert!(changed_names.contains(&PackageName::from("py-app")));
    assert!(changed_names.contains(&PackageName::from("acme")));
    assert!(!changed_names.contains(&PackageName::from("py-lib")));

    let python_version = AnchoredSystemPathBuf::try_from(".python-version").unwrap();
    let detector =
        GlobalDepsPackageChangeMapper::new(&upgraded, std::iter::empty::<&str>()).unwrap();
    let mapper = ChangeMapper::new(&upgraded, Vec::new(), detector);
    let PackageChanges::Some(python_version_changes) = mapper
        .changed_packages(
            HashSet::from([python_version.clone()]),
            LockfileContents::Changed(vec![ChangedResolutionFile {
                path: python_version,
                previous_contents: b"3.12".to_vec(),
            }]),
        )
        .unwrap()
    else {
        panic!("an uncompared Python resolution file must stay scoped to its domain");
    };
    let selected: HashSet<&str> = python_version_changes
        .keys()
        .map(|package| package.name.as_str())
        .collect();
    assert_eq!(
        selected,
        HashSet::from(["//", "acme", "py-app", "py-lib"]),
        "an uncompared Python resolution file selects every Python package"
    );

    let unchanged = mapper
        .changed_packages(HashSet::new(), LockfileContents::Unchanged)
        .unwrap();
    let PackageChanges::Some(unchanged) = unchanged else {
        panic!("an unchanged range must stay scoped");
    };
    assert!(
        unchanged.is_empty(),
        "unchanged inputs select nothing: {unchanged:?}"
    );

    std::fs::remove_file(root.join_component(UV_LOCK)).unwrap();
    let fallback = assemble_uv_contribution(
        &root,
        discover_workspace_from_manifests(&root, false).unwrap(),
        None,
        Err("no lockfile".to_string()),
        Some(
            turborepo_repository::external_resolution::ResolutionIncompleteReason::new(
                "uv-lockfile-unavailable",
                "no lockfile",
            ),
        ),
        vec![WorkspaceRoot::new("uv", root.clone())],
        &ProbeEnv::default(),
        || Err("no uv identity".to_string()),
    )
    .unwrap();
    let (_, _, domains, _, _) = fallback.into_parts();
    let domain = &domains[0];
    assert!(matches!(
        domain.data(),
        ExternalResolutionData::Resolved {
            completeness: ResolutionCompleteness::Partial(reason), ..
        } if reason.code() == "uv-lockfile-unavailable"
    ));
    let fallback_inputs = domain
        .fallback_inputs()
        .iter()
        .map(|path| path.to_unix().to_string())
        .collect::<HashSet<_>>();
    for path in [
        "pyproject.toml",
        "packages/py-app/pyproject.toml",
        "packages/py-lib/pyproject.toml",
    ] {
        assert!(fallback_inputs.contains(path), "missing {path}");
    }
}

#[tokio::test]
async fn conservative_uv_resolution_makes_a_lockfile_change_undetermined() {
    use turborepo_repository::{
        change_mapper::{
            ChangeMapper, ChangedResolutionFile, GlobalDepsPackageChangeMapper, LockfileContents,
            PackageChanges,
        },
        external_resolution::ResolutionIncompleteReason,
    };

    struct ConservativeUv {
        root: AbsoluteSystemPathBuf,
        lockfile: String,
    }

    impl RepositoryContributor for ConservativeUv {
        fn id(&self) -> ToolchainId {
            ToolchainId::PYTHON
        }

        fn discover_packages(
            &self,
        ) -> Result<
            turborepo_repository::toolchain::DiscoveredPackages,
            turborepo_repository::toolchain::Error,
        > {
            let workspace = discover_workspace_from_manifests(&self.root, false)
                .map_err(|error| toolchain::Error::Failed(Box::new(error)))?;
            assemble_uv_contribution(
                &self.root,
                workspace,
                None,
                Ok(self.lockfile.clone()),
                Some(ResolutionIncompleteReason::new(
                    "uv-lockfile-unavailable",
                    "uv metadata is unavailable",
                )),
                vec![WorkspaceRoot::new("uv", self.root.clone())],
                &ProbeEnv::default(),
                || Err("fixture has no native toolchain identity".to_string()),
            )
        }

        fn discover_package_scopes(
            &self,
        ) -> Result<
            turborepo_repository::toolchain::DiscoveredPackageScopes,
            turborepo_repository::toolchain::Error,
        > {
            Ok(DiscoveredPackageScopes::from_full_observation(
                &[],
                &[WorkspaceRoot::new("uv", self.root.clone())],
            ))
        }
    }

    let tmp = tempfile::tempdir().unwrap();
    let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
    root.join_component(PYPROJECT_TOML)
        .create_with_contents(
            "[tool.turbo]\nname = 'acme'\n[tool.uv.workspace]\nmembers = ['packages/*']\n",
        )
        .unwrap();
    for name in ["py-app", "py-lib"] {
        let manifest = root.join_components(&["packages", name, PYPROJECT_TOML]);
        manifest.parent().unwrap().create_dir_all().unwrap();
        manifest
            .create_with_contents(format!("[project]\nname = '{name}'\nversion = '0.1.0'\n"))
            .unwrap();
    }
    let previous = concat!(
        "version = 1\n",
        "[[package]]\nname = 'py-app'\nversion = '0.1.0'\n",
        "[[package]]\nname = 'ruff'\nversion = '0.11.0'\n",
    );
    let current = previous.replace("0.11.0", "0.12.0");
    root.join_component(UV_LOCK)
        .create_with_contents(&current)
        .unwrap();

    let graph = turborepo_javascript::graph_builder_optional(&root, None)
        .with_package_jsons(Some(HashMap::new()))
        .with_contributor(Arc::new(ConservativeUv {
            root: root.clone(),
            lockfile: current.clone(),
        }))
        .with_resolution_diff(Arc::new(UvResolutionDiff))
        .build()
        .await
        .unwrap();
    let detector = GlobalDepsPackageChangeMapper::new(&graph, std::iter::empty::<&str>()).unwrap();
    let mapper = ChangeMapper::new(&graph, Vec::new(), detector);
    let lock_path = AnchoredSystemPathBuf::try_from(UV_LOCK).unwrap();
    let changes = mapper
        .changed_packages(
            HashSet::from([lock_path.clone()]),
            LockfileContents::Changed(vec![ChangedResolutionFile {
                path: lock_path,
                previous_contents: previous.as_bytes().to_vec(),
            }]),
        )
        .unwrap();

    assert!(
        matches!(
            changes,
            PackageChanges::All(
                turborepo_repository::change_mapper::AllPackageChangeReason::LockfileChangeDetectionFailed
            )
        ),
        "a lockfile change no closure can explain must be undetermined, not empty: {changes:?}"
    );

    let comment_only_previous = format!("# leading comment\n{current}");
    let lock_path = AnchoredSystemPathBuf::try_from(UV_LOCK).unwrap();
    let PackageChanges::Some(comment_only_changes) = mapper
        .changed_packages(
            HashSet::from([lock_path.clone()]),
            LockfileContents::Changed(vec![ChangedResolutionFile {
                path: lock_path,
                previous_contents: comment_only_previous.into_bytes(),
            }]),
        )
        .unwrap()
    else {
        panic!("a comment-only lockfile diff must not cause global invalidation");
    };
    assert!(
        comment_only_changes
            .keys()
            .all(|package| package.name == PackageName::Root),
        "a comment-only lockfile diff needs no closures and must not affect members: \
         {comment_only_changes:?}"
    );
}

#[test]
fn test_workspace_metadata_unknown_node_errors() {
    let metadata = UvWorkspaceMetadata {
        members: Vec::new(),
        resolution: HashMap::new(),
    };
    assert!(matches!(
        metadata_closure(&metadata, "missing"),
        Err(Error::UnknownMetadataNode(node)) if node == "missing"
    ));
}

#[test]
fn test_workspace_metadata_rejects_non_workspace_local_dependency() {
    let metadata: UvWorkspaceMetadata = serde_json::from_value(serde_json::json!({
        "members": [{ "name": "app", "path": "/workspace/app", "id": "app" }],
        "resolution": {
            "app": {
                "name": "app",
                "kind": "package",
                "source": { "editable": "/workspace/app" },
                "dependencies": [{ "id": "shared" }]
            },
            "shared": {
                "name": "shared",
                "kind": "package",
                "source": { "directory": "/shared" },
                "dependencies": []
            }
        }
    }))
    .unwrap();
    assert!(matches!(
        metadata_closure(&metadata, "app"),
        Err(Error::UnsupportedLocalMetadataNode(node)) if node == "shared"
    ));
}

fn resolved_args(
    task: &turborepo_repository::native_tasks::NativeTask,
    pass_through: &[&str],
) -> Vec<OsString> {
    let repo_root =
        AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();
    let context = PackageTaskContext::new_for_test(
        PackageName::from("app"),
        &repo_root,
        turbopath::AnchoredSystemPath::new("packages/app").unwrap(),
        PackageTaskContextKind::Package,
        None,
    );
    let binary = std::path::Path::new(if cfg!(windows) {
        r"C:\bin\uv.exe"
    } else {
        "/bin/uv"
    });
    let pass_through = pass_through
        .iter()
        .map(|argument| (*argument).to_string())
        .collect::<Vec<_>>();

    turborepo_repository::native_tasks::resolve_task_command(
        &context,
        task,
        None,
        None,
        Some(binary),
        Some(&pass_through),
        None,
    )
    .unwrap()
    .unwrap()
    .args
}

#[test]
fn test_normalize_name() {
    assert_eq!(normalize_name("Django"), "django");
    assert_eq!(normalize_name("My_Package"), "my-package");
    assert_eq!(normalize_name("a.b--c__d"), "a-b-c-d");
    assert_eq!(normalize_name("already-normal"), "already-normal");
    assert_eq!(normalize_name(""), "");
}

#[test]
fn test_dist_name() {
    assert_eq!(dist_name("py-app"), "py_app");
    assert_eq!(dist_name("single"), "single");
}

#[test]
fn test_pep508_name() {
    assert_eq!(pep508_name("requests"), Some("requests"));
    assert_eq!(pep508_name("requests>=2.31"), Some("requests"));
    assert_eq!(pep508_name("requests[socks]>=2.31"), Some("requests"));
    assert_eq!(
        pep508_name("typing-extensions ; python_version < '3.12'"),
        Some("typing-extensions")
    );
    assert_eq!(pep508_name("My_Package (>=1.0)"), Some("My_Package"));
    assert_eq!(
        pep508_name("pkg @ https://example.com/pkg.whl"),
        Some("pkg")
    );
    assert_eq!(pep508_name(""), None);
    assert_eq!(pep508_name(">=1.0"), None);
}

#[test]
fn test_tool_declaration_sources() {
    let manifest: PyProjectManifest = toml::from_str(
        r#"
[project]
dependencies = ["ruff>=0.12"]

[dependency-groups]
types = ["mypy"]

[tool.uv]
dev-dependencies = ["black"]
"#,
    )
    .unwrap();

    let declarations = manifest.tool_declarations(DeclarationOwner::Root);
    assert_eq!(
        declarations.0[&PythonTool::Ruff],
        ToolDeclaration {
            owner: DeclarationOwner::Root,
            group: None,
        }
    );
    assert_eq!(
        declarations.0[&PythonTool::Mypy]
            .group
            .as_ref()
            .unwrap()
            .name,
        "types"
    );
    let legacy = declarations.0[&PythonTool::Black].group.as_ref().unwrap();
    assert_eq!(legacy.name, "dev");
    assert!(legacy.is_default);
}

#[test]
fn test_tool_declaration_recursive_includes_use_declaring_group() {
    let manifest: PyProjectManifest = toml::from_str(
        r#"
[dependency-groups]
dev = [{ include-group = "quality" }]
quality = [{ include-group = "typing" }, "ruff"]
typing = ["mypy", { include-group = "missing" }]
"#,
    )
    .unwrap();

    let declarations = manifest.tool_declarations(DeclarationOwner::Member);
    for tool in [PythonTool::Ruff, PythonTool::Mypy] {
        let declaration = &declarations.0[&tool];
        assert_eq!(declaration.owner, DeclarationOwner::Member);
        assert_eq!(declaration.group.as_ref().unwrap().name, "dev");
        assert!(declaration.group.as_ref().unwrap().is_default);
    }
}

#[test]
fn test_tool_declaration_include_cycles_terminate() {
    let manifest: PyProjectManifest = toml::from_str(
        r#"
[dependency-groups]
dev = [{ include-group = "quality" }]
quality = ["black", { include-group = "dev" }]
self-cycle = ["pyright", { include-group = "self-cycle" }]
"#,
    )
    .unwrap();

    let declarations = manifest.tool_declarations(DeclarationOwner::Member);
    let black = declarations.0[&PythonTool::Black].group.as_ref().unwrap();
    assert_eq!(black.name, "dev");
    assert!(black.is_default);
    assert_eq!(
        declarations.0[&PythonTool::Pyright]
            .group
            .as_ref()
            .unwrap()
            .name,
        "self-cycle"
    );
}

/// Each group includes the next one twice, so the cheapest manifest that
/// reaches `ruff` has 2^40 paths to it. Resolved per group, the walk
/// costs the manifest; resolved per path, this test never returns.
#[test]
fn test_tool_declaration_include_dag_resolves_each_group_once() {
    let depth = 40;
    let mut text = String::from("[dependency-groups]\n");
    for level in 0..depth {
        let included = level + 1;
        text.push_str(&format!(
            "g{level} = [{{ include-group = \"g{included}\" }}, {{ include-group = \
             \"g{included}\" }}]\n"
        ));
    }
    text.push_str(&format!("g{depth} = [\"ruff\"]\n"));

    let manifest: PyProjectManifest = toml::from_str(&text).unwrap();
    let declarations = manifest.tool_declarations(DeclarationOwner::Member);

    assert_eq!(
        declarations.0.keys().copied().collect::<Vec<_>>(),
        [PythonTool::Ruff]
    );
    assert_eq!(
        declarations.0[&PythonTool::Ruff]
            .group
            .as_ref()
            .unwrap()
            .name,
        "g0"
    );
}

#[test]
fn test_tool_declaration_names_are_normalized() {
    let manifest: PyProjectManifest = toml::from_str(
        r#"
[project]
dependencies = [
  "RuFf[format]>=0.12",
  "BLACK @ https://example.com/black.whl",
  "MyPy (>=1.0)",
  "TY",
  "PyRight",
  "PyTest",
  "not-a-tool",
]
"#,
    )
    .unwrap();

    let declarations = manifest.tool_declarations(DeclarationOwner::Member);
    assert_eq!(
        declarations.0.keys().copied().collect::<Vec<_>>(),
        [
            PythonTool::Ruff,
            PythonTool::Black,
            PythonTool::Mypy,
            PythonTool::Ty,
            PythonTool::Pyright,
            PythonTool::Pytest,
        ]
    );
}

#[test]
fn test_optional_only_tool_declarations_are_excluded() {
    let manifest: PyProjectManifest = toml::from_str(
        r#"
[project.optional-dependencies]
quality = ["ruff", "black", "mypy", "pytest"]
"#,
    )
    .unwrap();

    assert!(
        manifest
            .tool_declarations(DeclarationOwner::Member)
            .0
            .is_empty()
    );
}

#[test]
fn test_marker_qualified_tool_declarations_are_excluded() {
    let manifest: PyProjectManifest = toml::from_str(
        r#"
[project]
dependencies = ["ruff; python_version >= '3.12'", "pytest; python_version >= '3.12'"]

[dependency-groups]
types = ["mypy ; platform_system == 'Linux'"]

[tool.uv]
dev-dependencies = ["black; implementation_name == 'cpython'"]
"#,
    )
    .unwrap();

    assert!(
        manifest
            .tool_declarations(DeclarationOwner::Member)
            .0
            .is_empty()
    );
}

#[test]
fn test_legacy_dev_declaration_respects_default_groups() {
    let default_manifest: PyProjectManifest =
        toml::from_str("[tool.uv]\ndev-dependencies = ['ruff']\n").unwrap();
    let disabled_manifest: PyProjectManifest =
        toml::from_str("[tool.uv]\ndev-dependencies = ['ruff']\ndefault-groups = []\n").unwrap();

    let declaration = |manifest: &PyProjectManifest| {
        manifest
            .tool_declarations(DeclarationOwner::Member)
            .0
            .remove(&PythonTool::Ruff)
            .unwrap()
    };
    assert!(declaration(&default_manifest).group.unwrap().is_default);
    assert!(!declaration(&disabled_manifest).group.unwrap().is_default);
}

#[test]
fn test_configured_default_groups() {
    let listed: PyProjectManifest = toml::from_str(
        r#"
[dependency-groups]
quality = ["ruff"]
types = ["mypy"]

[tool.uv]
default-groups = ["quality"]
"#,
    )
    .unwrap();
    let declarations = listed.tool_declarations(DeclarationOwner::Member);
    assert!(
        declarations.0[&PythonTool::Ruff]
            .group
            .as_ref()
            .unwrap()
            .is_default
    );
    assert!(
        !declarations.0[&PythonTool::Mypy]
            .group
            .as_ref()
            .unwrap()
            .is_default
    );

    let all: PyProjectManifest = toml::from_str(
        "[dependency-groups]\nquality = ['ruff']\n[tool.uv]\ndev-dependencies = \
         ['black']\ndefault-groups = 'all'\n",
    )
    .unwrap();
    assert!(
        all.tool_declarations(DeclarationOwner::Member)
            .0
            .values()
            .all(|declaration| declaration.group.as_ref().unwrap().is_default)
    );
}

#[test]
fn test_quality_plan_root_defaults_and_member_role_overrides() {
    let root: PyProjectManifest = toml::from_str(
        r#"
[project]
dependencies = ["ruff", "mypy", "ty"]
"#,
    )
    .unwrap();
    let member: PyProjectManifest = toml::from_str(
        r#"
[project]
dependencies = ["black"]

[dependency-groups]
types = ["pyright"]
"#,
    )
    .unwrap();
    let root = root.tool_declarations(DeclarationOwner::Root);
    let member = member.tool_declarations(DeclarationOwner::Member);
    let plan = QualityPlan::effective(&root, &member);

    assert_eq!(
        plan.lint.keys().copied().collect::<Vec<_>>(),
        [PythonTool::Ruff]
    );
    assert_eq!(
        plan.format.keys().copied().collect::<Vec<_>>(),
        [PythonTool::Black]
    );
    assert_eq!(
        plan.check.keys().copied().collect::<Vec<_>>(),
        [PythonTool::Pyright]
    );
    assert_eq!(plan.lint[&PythonTool::Ruff].owner, ExecutionOwner::Root);
    assert_eq!(
        plan.format[&PythonTool::Black].owner,
        ExecutionOwner::Member
    );
    assert_eq!(
        plan.check[&PythonTool::Pyright]
            .group
            .as_ref()
            .map(|group| group.name.as_str()),
        Some("types")
    );
    assert!(plan.uses_root_tools());

    let inherited = QualityPlan::effective(&root, &ToolDeclarations::default());
    assert_eq!(
        inherited.format.keys().copied().collect::<Vec<_>>(),
        [PythonTool::Ruff]
    );
    assert_eq!(
        inherited.check.keys().copied().collect::<Vec<_>>(),
        [PythonTool::Mypy, PythonTool::Ty]
    );
    assert!(
        inherited
            .check
            .values()
            .all(|execution| execution.owner == ExecutionOwner::Root)
    );
}

#[test]
fn test_homogeneous_and_heterogeneous_quality_plans() {
    let declarations = |contents: &str| {
        toml::from_str::<PyProjectManifest>(contents)
            .unwrap()
            .tool_declarations(DeclarationOwner::Member)
    };
    let ruff = declarations("[project]\ndependencies=['ruff']\n");
    let black = declarations("[project]\ndependencies=['black']\n");
    let quality_group = declarations("[dependency-groups]\nquality=['ruff']\n");
    let other_group = declarations("[dependency-groups]\nother=['ruff']\n");
    let effective =
        |member: &ToolDeclarations| QualityPlan::effective(&ToolDeclarations::default(), member);

    let member_owned = QualityPlan::homogeneous(&[effective(&ruff), effective(&ruff)]);
    assert!(member_owned.lint_homogeneous);
    assert!(member_owned.format_homogeneous);
    assert_eq!(
        member_owned.lint[&PythonTool::Ruff].owner,
        ExecutionOwner::AllMembers
    );

    let grouped = QualityPlan::homogeneous(&[effective(&quality_group), effective(&quality_group)]);
    assert_eq!(
        grouped.lint[&PythonTool::Ruff]
            .group
            .as_ref()
            .map(|group| group.name.as_str()),
        Some("quality")
    );
    let incompatible_groups =
        QualityPlan::homogeneous(&[effective(&quality_group), effective(&other_group)]);
    assert!(!incompatible_groups.lint_homogeneous);

    let different_tools = QualityPlan::homogeneous(&[effective(&ruff), effective(&black)]);
    assert!(!different_tools.lint_homogeneous);
    assert!(!different_tools.format_homogeneous);
    assert!(different_tools.check_homogeneous);

    let root_manifest: PyProjectManifest =
        toml::from_str("[project]\ndependencies=['ruff']\n").unwrap();
    let root = root_manifest.tool_declarations(DeclarationOwner::Root);
    let root_owned = QualityPlan::effective(&root, &ToolDeclarations::default());
    let root_workspace = QualityPlan::homogeneous(&[root_owned.clone(), root_owned.clone()]);
    assert_eq!(
        root_workspace.lint[&PythonTool::Ruff].owner,
        ExecutionOwner::Root
    );
    assert!(root_workspace.uses_root_tools());

    let mixed_owners = QualityPlan::homogeneous(&[root_owned, effective(&ruff)]);
    assert!(!mixed_owners.lint_homogeneous);
    assert!(!mixed_owners.format_homogeneous);
}

fn write_workspace(root: &AbsoluteSystemPath) {
    root.join_component(PYPROJECT_TOML)
        .create_with_contents(
            r#"
[project]
name = "root-project"
version = "0.1.0"
dependencies = ["py-app", "mypy"]

[tool.turbo]
name = "acme"

[tool.uv.workspace]
members = ["packages/*"]
exclude = ["packages/skipped"]

[tool.uv.sources]
py-app = { workspace = true }
"#,
        )
        .unwrap();
    for (dir, contents) in [
        (
            "py-app",
            r#"
[project]
name = "py-app"
version = "0.1.0"
dependencies = ["py-lib", "click>=8.1", "ruff"]

[dependency-groups]
dev = ["pytest>=8", "py-lib"]

[tool.uv.sources]
py-lib = { workspace = true }
"#,
        ),
        (
            "py-lib",
            r#"
[project]
name = "Py_Lib"
version = "0.1.0"
dependencies = ["six>=1.16"]
"#,
        ),
        (
            "skipped",
            r#"
[project]
name = "skipped"
version = "0.1.0"
"#,
        ),
    ] {
        let package_dir = root.join_components(&["packages", dir]);
        package_dir.create_dir_all().unwrap();
        package_dir
            .join_component(PYPROJECT_TOML)
            .create_with_contents(contents)
            .unwrap();
    }
}

/// Supplies manifest observations to the production assembly boundary,
/// without asking uv or Python for metadata or toolchain identity.
struct ObservedUvContributor {
    root: AbsoluteSystemPathBuf,
}

impl RepositoryContributor for ObservedUvContributor {
    fn id(&self) -> ToolchainId {
        ToolchainId::PYTHON
    }

    fn discover_packages(
        &self,
    ) -> Result<
        turborepo_repository::toolchain::DiscoveredPackages,
        turborepo_repository::toolchain::Error,
    > {
        let workspace = discover_workspace_from_manifests(&self.root, false)
            .map_err(|error| toolchain::Error::Failed(Box::new(error)))?;
        assemble_uv_contribution(
            &self.root,
            workspace,
            None,
            Err("fixture has no lockfile".to_string()),
            Some(
                turborepo_repository::external_resolution::ResolutionIncompleteReason::new(
                    "uv-fixture",
                    "no lockfile",
                ),
            ),
            vec![WorkspaceRoot::new("uv", self.root.clone())],
            &ProbeEnv::default(),
            || Err("fixture omits native toolchain identity".to_string()),
        )
    }

    fn discover_package_scopes(
        &self,
    ) -> Result<
        turborepo_repository::toolchain::DiscoveredPackageScopes,
        turborepo_repository::toolchain::Error,
    > {
        let observed = self.discover_packages()?;
        Ok(toolchain::DiscoveredPackageScopes::from_full_observation(
            observed.packages(),
            observed.workspace_roots(),
        ))
    }
}

#[tokio::test]
async fn observed_uv_workspace_builds_native_graph_and_quality_plan_without_uv() {
    let tmp = tempfile::tempdir().unwrap();
    let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
    write_workspace(&root);
    for (manifest, extra) in [
        (
            root.join_component(PYPROJECT_TOML),
            "\n[dependency-groups]\ndev = ['pytest', 'ruff']\n",
        ),
        (
            root.join_components(&["packages", "py-app", PYPROJECT_TOML]),
            "\n[build-system]\nrequires = ['uv_build>=0.12']\nbuild-backend = 'uv_build'\n",
        ),
        (
            root.join_components(&["packages", "py-lib", PYPROJECT_TOML]),
            "\n[dependency-groups]\ndev = ['black', 'mypy']\n",
        ),
    ] {
        let contents = manifest.read_to_string().unwrap();
        manifest
            .create_with_contents(format!("{contents}{extra}"))
            .unwrap();
    }
    let contributor = Arc::new(ObservedUvContributor { root: root.clone() });
    let observed = contributor.discover_packages().unwrap();
    let names = observed
        .packages()
        .iter()
        .map(|package| package.name().unwrap())
        .collect::<std::collections::HashSet<_>>();
    assert_eq!(
        names,
        ["py-app", "py-lib", "acme"]
            .into_iter()
            .collect::<std::collections::HashSet<_>>()
    );

    let graph = turborepo_javascript::graph_builder_optional(&root, None)
        .with_package_jsons(Some(HashMap::new()))
        .with_contributor(contributor)
        .build()
        .await
        .unwrap();
    assert!(!graph.has_root_javascript_scope());
    let task = |name: &str, task: &str| {
        let context = graph
            .package_task_context(&PackageName::from(name))
            .unwrap_or_else(|| panic!("missing {name} scope"));
        context
            .native_tasks()
            .get(task)
            .map(|task| task.display().map(str::to_string))
    };
    assert_eq!(
        task("py-app", "build"),
        Some(Some("uv build --package=py-app".to_string()))
    );
    assert_eq!(task("py-lib", "build"), Some(None));
    assert_eq!(task("acme", "build"), Some(None));
    let aggregate = graph
        .package_task_context(&PackageName::from("acme"))
        .unwrap();
    assert!(
        !aggregate
            .native_tasks()
            .get("build")
            .unwrap()
            .participates()
    );
    assert_eq!(
        task("acme", "test"),
        Some(Some(
            "uv run --active --frozen --all-packages pytest".to_string()
        ))
    );
    assert!(task("py-app", "test").is_some());
    assert!(task("py-lib", "test").is_none());
    assert!(task("acme", "check:mypy").is_some());
    assert!(task("py-app", "lint:ruff").is_some());
    assert!(task("py-app", "format:ruff").is_some());
    assert_eq!(
        task("py-lib", "format:black"),
        Some(Some(
            "uv run --active --frozen --package py-lib black packages/py-lib".to_string()
        ))
    );
    assert!(task("py-lib", "check:mypy").is_some());
    assert_eq!(task("acme", "lint:ruff"), Some(None));
    assert_eq!(
        task("py-app", "lint:ruff"),
        Some(Some(
            "uv run --active --frozen --package py-app ruff check packages/py-app".to_string()
        ))
    );
    assert!(
        !aggregate
            .native_tasks()
            .get("format")
            .unwrap()
            .participates()
    );
    assert_eq!(
        graph
            .filtering_relationships()
            .transitive_dependencies(&PackageName::from("acme"))
            .unwrap(),
        [PackageName::from("py-app"), PackageName::from("py-lib")]
    );
}

#[test]
fn test_manifest_fallback_discovers_internal_relationships() {
    let tempdir = tempfile::tempdir().unwrap();
    let root = AbsoluteSystemPathBuf::try_from(tempdir.path()).unwrap();
    write_workspace(&root);
    let workspace = discover_workspace_from_manifests(&root, true).unwrap();
    assert_eq!(
        workspace
            .packages
            .iter()
            .map(|package| package.name.as_str())
            .collect::<Vec<_>>(),
        ["py-app", "py-lib"]
    );
    let py_app = &workspace.packages[0];
    assert_eq!(py_app.relationships.len(), 2);
    assert!(
        py_app
            .relationships
            .iter()
            .all(|relationship| relationship.declaration_name() == "py-lib"
                && relationship.orders_tasks())
    );
}

#[test_case::test_case("services/group", &["api", "web"] ; "excluded parent keeps children")]
#[test_case::test_case("./services/group", &["api", "web"] ; "dot slash prefix")]
#[test_case::test_case("services/group/", &["api", "web"] ; "trailing slash")]
#[test_case::test_case("services/g*", &["web"] ; "star matches nested member")]
#[test_case::test_case("services/*", &[] ; "star crosses separators")]
fn test_manifest_discovery_matches_uv_exclusions(exclude: &str, expected: &[&str]) {
    let tempdir = tempfile::tempdir().unwrap();
    let root = AbsoluteSystemPathBuf::try_from(tempdir.path()).unwrap();
    root.join_component(PYPROJECT_TOML)
        .create_with_contents(format!(
            "[tool.turbo]\nname = \"acme\"\n\n[tool.uv.workspace]\nmembers = [\"services/*\", \
             \"services/group/*\"]\nexclude = [\"{exclude}\"]\n"
        ))
        .unwrap();
    for (dir, name) in [
        (&["services", "web"][..], "web"),
        (&["services", "group", "api"], "api"),
    ] {
        let package_dir = root.join_components(dir);
        package_dir.create_dir_all().unwrap();
        package_dir
            .join_component(PYPROJECT_TOML)
            .create_with_contents(format!(
                "[project]\nname = \"{name}\"\nversion = \"0.1.0\"\n"
            ))
            .unwrap();
    }
    let workspace = discover_workspace_from_manifests(&root, false).unwrap();
    assert_eq!(
        workspace
            .packages
            .iter()
            .map(|package| package.name.as_str())
            .collect::<Vec<_>>(),
        expected
    );
}

/// Writes a two-member workspace (`core`, `util`) with no uv.lock, where
/// `core` depends on `helper` through the given member and root
/// `[tool.uv.sources]` tables.
fn manifest_fallback_sources(member_sources: &str, root_sources: &str) -> Result<(), Error> {
    let tempdir = tempfile::tempdir().unwrap();
    let root = AbsoluteSystemPathBuf::try_from(tempdir.path()).unwrap();
    root.join_component(PYPROJECT_TOML)
        .create_with_contents(format!(
            "[tool.turbo]\nname = \"acme\"\n\n[tool.uv.workspace]\nmembers = \
             [\"packages/*\"]\n\n[tool.uv.sources]\n{root_sources}\n"
        ))
        .unwrap();
    for (dir, contents) in [
        (
            "core",
            format!(
                "[project]\nname = \"core\"\nversion = \"0.1.0\"\ndependencies = \
                 [\"helper>=1\"]\n\n[tool.uv.sources]\n{member_sources}\n"
            ),
        ),
        (
            "util",
            "[project]\nname = \"util\"\nversion = \"0.1.0\"\n".to_string(),
        ),
    ] {
        let manifest = root.join_components(&["packages", dir, PYPROJECT_TOML]);
        manifest.ensure_dir().unwrap();
        manifest.create_with_contents(contents).unwrap();
    }
    let vendored = root.join_components(&["vendor", "helper", PYPROJECT_TOML]);
    vendored.ensure_dir().unwrap();
    vendored
        .create_with_contents("[project]\nname = \"helper\"\nversion = \"0.1.0\"\n")
        .unwrap();
    let workspace = discover_workspace_from_manifests(&root, true).unwrap();
    reject_unsupported_local_sources(&root, &workspace)
}

#[test]
fn test_manifest_fallback_rejects_non_member_path_sources() {
    for (member_sources, root_sources, declared_in) in [
        (
            "helper = { path = \"../../vendor/helper\", editable = true }",
            "",
            "packages/core",
        ),
        ("", "helper = { path = \"vendor/helper\" }", ""),
        (
            "helper = [{ path = \"../../vendor/helper\", marker = \"sys_platform == 'linux'\" }, \
             { index = \"pypi\" }]",
            "",
            "packages/core",
        ),
    ] {
        let result = manifest_fallback_sources(member_sources, root_sources);
        let Err(Error::UnsupportedLocalPathSource {
            manifest,
            dependency,
            ..
        }) = result
        else {
            panic!(
                "expected a local path source error for {member_sources}{root_sources}, got \
                 {result:?}"
            );
        };
        assert_eq!(dependency, "helper");
        let manifest = std::path::PathBuf::from(manifest);
        assert!(
            manifest.parent().unwrap().ends_with(declared_in),
            "{manifest:?} must declare the source"
        );
    }
}

#[test]
fn test_manifest_fallback_rejects_local_file_direct_references() {
    for (requirement, rejected) in [
        ("helper @ file:///opt/vendor/helper", true),
        (
            "helper[cli] @ file:///opt/vendor/helper ; python_version >= '3.11'",
            true,
        ),
        ("helper @ FILE:///opt/vendor/helper", true),
        ("helper @ git+https://example.com/helper@v1", false),
        ("helper>=1", false),
    ] {
        let tempdir = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tempdir.path()).unwrap();
        root.join_component(PYPROJECT_TOML)
            .create_with_contents(
                "[tool.turbo]\nname = \"acme\"\n\n[tool.uv.workspace]\nmembers = \
                 [\"packages/*\"]\n",
            )
            .unwrap();
        let manifest = root.join_components(&["packages", "core", PYPROJECT_TOML]);
        manifest.ensure_dir().unwrap();
        manifest
            .create_with_contents(format!(
                "[project]\nname = \"core\"\nversion = \"0.1.0\"\ndependencies = \
                 [\"{requirement}\"]\n"
            ))
            .unwrap();
        let workspace = discover_workspace_from_manifests(&root, true).unwrap();
        let result = reject_unsupported_local_sources(&root, &workspace);
        assert_eq!(
            matches!(result, Err(Error::UnsupportedLocalPathSource { .. })),
            rejected,
            "{requirement}: {result:?}"
        );
    }
}

#[test]
fn test_manifest_fallback_source_overrides_local_file_reference() {
    for (member_sources, root_sources, rejected) in [
        ("util = { workspace = true }", "", false),
        ("", "util = { workspace = true }", false),
        (
            "util = { workspace = true }",
            "util = { path = \"vendor/util\" }",
            false,
        ),
        (
            "util = { index = \"pypi\" }",
            "util = { path = \"vendor/util\" }",
            false,
        ),
        (
            "util = { git = \"https://example.com/util.git\" }",
            "",
            false,
        ),
        (
            "",
            "util = { url = \"https://example.com/util-1.0.tar.gz\" }",
            false,
        ),
        (
            "util = { path = \"../../vendor/util\" }",
            "util = { workspace = true }",
            true,
        ),
        ("", "util = { path = \"vendor/util\" }", true),
    ] {
        let tempdir = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tempdir.path()).unwrap();
        root.join_component(PYPROJECT_TOML)
            .create_with_contents(format!(
                "[tool.turbo]\nname = \"acme\"\n\n[tool.uv.workspace]\nmembers = \
                 [\"packages/*\"]\n\n[tool.uv.sources]\n{root_sources}\n"
            ))
            .unwrap();
        for (name, dependencies) in [
            (
                "core",
                format!(
                    "dependencies = [\"util @ file:///nonexistent/vendor/util\"]\n\n\
                     [tool.uv.sources]\n{member_sources}\n"
                ),
            ),
            ("util", String::new()),
        ] {
            let manifest = root.join_components(&["packages", name, PYPROJECT_TOML]);
            manifest.ensure_dir().unwrap();
            manifest
                .create_with_contents(format!(
                    "[project]\nname = \"{name}\"\nversion = \"0.1.0\"\n{dependencies}"
                ))
                .unwrap();
        }
        let workspace = discover_workspace_from_manifests(&root, true).unwrap();
        let result = reject_unsupported_local_sources(&root, &workspace);
        if rejected {
            let Err(Error::UnsupportedLocalPathSource { path, .. }) = result else {
                panic!("expected a local path source error, got {result:?}");
            };
            assert!(path.ends_with("vendor/util"), "{path}");
            assert!(!path.starts_with("file:"), "{path}");
        } else {
            assert!(result.is_ok(), "{member_sources}{root_sources}: {result:?}");
        }
        if member_sources.contains("workspace = true")
            || (member_sources.is_empty() && root_sources.contains("workspace = true"))
        {
            let core = &workspace.packages[0];
            assert_eq!(core.name, "core");
            assert!(
                core.relationships.iter().any(|relationship| {
                    relationship.declaration_name() == "util" && relationship.orders_tasks()
                }),
                "workspace override must retain the internal dependency edge"
            );
        }
    }
}

#[test]
fn test_manifest_fallback_allows_member_and_non_local_sources() {
    for (member_sources, root_sources) in [
        ("helper = { path = \"../util\" }", ""),
        ("", "helper = { path = \"packages/util\", editable = true }"),
        ("helper = { workspace = true }", ""),
        ("helper = { git = \"https://example.com/helper.git\" }", ""),
        (
            "helper = { url = \"https://example.com/helper-1.0.tar.gz\" }",
            "",
        ),
        (
            "helper = { index = \"pypi\" }",
            "helper = { path = \"vendor/helper\" }",
        ),
        ("", "other = { path = \"vendor/helper\" }"),
    ] {
        let result = manifest_fallback_sources(member_sources, root_sources);
        assert!(
            result.is_ok(),
            "{member_sources}{root_sources} must be accepted: {result:?}"
        );
    }
}

#[test]
fn uv_matches_shared_ecosystem_conformance_cases() {
    for case in ecosystem_conformance_cases("uv") {
        let temp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(temp.path()).unwrap();
        materialize_conformance_files(&root, &case.files).unwrap();
        let contributor = UvContributor::new(root.clone());
        let scopes = contributor
            .discover_package_scopes()
            .expect("the inventory must not require uv or python");
        assert_conformance_scopes(&case, &root, &scopes);
        if case.expected.dependencies.is_some() {
            let dependencies = contributor
                .discover_static_dependencies()
                .unwrap()
                .expect("uv provides static dependencies");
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
fn test_package_scope_inventory_without_workspace_is_empty() {
    let tempdir = tempfile::tempdir().unwrap();
    let root = AbsoluteSystemPathBuf::try_from(tempdir.path()).unwrap();
    root.join_component(PYPROJECT_TOML)
        .create_with_contents(
            r#"
[project]
name = "solo"
version = "0.1.0"
"#,
        )
        .unwrap();

    assert!(package_scope_inventory(&root).unwrap().is_none());
}

#[test]
fn test_package_scope_inventory_requires_workspace_name() {
    let tempdir = tempfile::tempdir().unwrap();
    let root = AbsoluteSystemPathBuf::try_from(tempdir.path()).unwrap();
    root.join_component(PYPROJECT_TOML)
        .create_with_contents(
            r#"
[project]
name = "root-project"
version = "0.1.0"

[tool.uv.workspace]
members = ["packages/*"]
"#,
        )
        .unwrap();
    let package_dir = root.join_components(&["packages", "lib"]);
    package_dir.create_dir_all().unwrap();
    package_dir
        .join_component(PYPROJECT_TOML)
        .create_with_contents(
            r#"
[project]
name = "lib"
version = "0.1.0"
"#,
        )
        .unwrap();

    assert!(matches!(
        package_scope_inventory(&root),
        Err(Error::MissingWorkspaceName)
    ));
}

#[test]
fn test_discover_workspace() {
    let tempdir = tempfile::tempdir().unwrap();
    let root = AbsoluteSystemPathBuf::try_from(tempdir.path()).unwrap();
    write_workspace(&root);
    let metadata: UvWorkspaceMetadata = serde_json::from_value(serde_json::json!({
        "members": [
            { "name": "root-project", "path": root.as_str(), "id": "root-project" },
            {
                "name": "py-app",
                "path": root.join_components(&["packages", "py-app"]).as_str(),
                "id": "py-app"
            },
            {
                "name": "Py_Lib",
                "path": root.join_components(&["packages", "py-lib"]).as_str(),
                "id": "py-lib"
            }
        ],
        "resolution": {
            "root-project": {
                "name": "root-project",
                "version": "0.1.0",
                "dependencies": [{ "id": "py-app" }]
            },
            "py-app": {
                "name": "py-app",
                "version": "0.1.0",
                "dependencies": [{ "id": "py-lib" }],
                "dependency_groups": [{ "id": "py-lib" }]
            },
            "py-lib": {
                "name": "py-lib",
                "version": "0.1.0",
                "dependencies": []
            }
        }
    }))
    .unwrap();

    let workspace = discover_workspace_from_metadata(&root, &metadata).unwrap();
    assert_eq!(workspace.name.as_deref(), Some("acme"));
    assert_eq!(workspace.root_project_name.as_deref(), Some("root-project"));
    let names: Vec<&str> = workspace
        .packages
        .iter()
        .map(|package| package.name.as_str())
        .collect();
    assert_eq!(names, ["py-app", "py-lib"]);

    let py_app = &workspace.packages[0];
    assert_eq!(
        py_app.quality_plan.lint[&PythonTool::Ruff].owner,
        ExecutionOwner::Member
    );
    assert_eq!(
        py_app.pytest.as_ref().unwrap().owner,
        ExecutionOwner::Member
    );
    assert!(workspace.packages[1].pytest.is_none());
    assert!(workspace.pytest.is_none());
    assert!(!workspace.quality_plan.lint_homogeneous);
    assert!(!workspace.quality_plan.format_homogeneous);
    assert!(workspace.quality_plan.check_homogeneous);
    assert_eq!(
        workspace.quality_plan.check[&PythonTool::Mypy].owner,
        ExecutionOwner::Root
    );
    assert!(workspace.packages.iter().all(|package| {
        package.quality_plan.check[&PythonTool::Mypy].owner == ExecutionOwner::Root
    }));
    assert_eq!(py_app.relationships.len(), 2);
    assert!(
        py_app
            .relationships
            .iter()
            .all(|relationship| relationship.declaration_name() == "py-lib"
                && relationship.orders_tasks())
    );
    assert!(workspace.packages[1].relationships.is_empty());

    let outside = tempfile::tempdir().unwrap();
    let outside_metadata: UvWorkspaceMetadata = serde_json::from_value(serde_json::json!({
        "members": [{ "name": "escaped", "path": outside.path().to_string_lossy(), "id": "escaped" }],
        "resolution": {}
    }))
    .unwrap();
    assert!(matches!(
        discover_workspace_from_metadata(&root, &outside_metadata),
        Err(Error::MetadataMemberOutsideRepository(_))
    ));

    let colliding_root = tempdir.path().join("colliding");
    std::fs::create_dir_all(colliding_root.join("packages/acme")).unwrap();
    let colliding = AbsoluteSystemPathBuf::try_from(colliding_root).unwrap();
    colliding
        .join_component(PYPROJECT_TOML)
        .create_with_contents(
            "[tool.turbo]\nname = \"acme\"\n[tool.uv.workspace]\nmembers = [\"packages/*\"]\n",
        )
        .unwrap();
    colliding
        .join_components(&["packages", "acme", PYPROJECT_TOML])
        .create_with_contents("[project]\nname = \"acme\"\nversion = \"0.1.0\"\n")
        .unwrap();
    let colliding_metadata: UvWorkspaceMetadata = serde_json::from_value(serde_json::json!({
        "members": [{
            "name": "acme",
            "path": colliding.join_components(&["packages", "acme"]).as_str(),
            "id": "acme"
        }],
        "resolution": {}
    }))
    .unwrap();
    assert!(matches!(
        discover_workspace_from_metadata(&colliding, &colliding_metadata),
        Err(Error::WorkspaceNameCollision { .. })
    ));
}

#[test]
fn test_discover_workspace_without_pyproject_is_empty() {
    let tempdir = tempfile::tempdir().unwrap();
    let root = AbsoluteSystemPathBuf::try_from(tempdir.path()).unwrap();
    let workspace = discover_workspace(&root).unwrap();
    assert!(workspace.packages.is_empty());
    assert!(workspace.name.is_none());
}

#[test]
fn test_buildable_member_detection() {
    let virtual_project: PyProjectManifest = toml::from_str("[project]\nname = \"app\"\n").unwrap();
    assert!(!virtual_project.is_buildable());

    let standard_project: PyProjectManifest =
        toml::from_str("[project]\nname = \"app\"\n[build-system]\nrequires = [\"hatchling\"]\n")
            .unwrap();
    assert!(standard_project.is_buildable());

    let legacy_project: PyProjectManifest =
        toml::from_str("[project]\nname = \"app\"\n[tool.uv]\npackage = true\n").unwrap();
    assert!(legacy_project.is_buildable());

    let explicit_build: PyProjectManifest = toml::from_str(
        "[project]\nname = \"app\"\n[build-system]\nrequires = \
         [\"hatchling\"]\n[tool.uv]\npackage = false\n",
    )
    .unwrap();
    assert!(explicit_build.is_buildable());

    let bundled: PyProjectManifest = toml::from_str(
        "[project]\nname = \"app\"\n[build-system]\nrequires = \
         [\"uv_build>=0.12,<0.13\"]\nbuild-backend = \"uv_build\"\n",
    )
    .unwrap();
    assert_eq!(
        bundled.bundled_uv_build_requirement(),
        Some("uv_build>=0.12,<0.13")
    );
}

#[cfg(target_os = "linux")]
#[test]
fn test_host_compatibility_identity_contains_only_platform() {
    assert_eq!(
        host_compatibility_identity(),
        Some(format!(
            "{}-{}",
            std::env::consts::OS,
            std::env::consts::ARCH
        ))
    );
}

#[test]
fn test_bundled_uv_build_version_compatibility() {
    let version = node_semver::Version::parse("0.12.1").unwrap();
    assert!(bundled_uv_build_matches("uv_build>=0.12,<0.13", &version));
    assert!(bundled_uv_build_matches("uv-build==0.12.1", &version));
    assert!(!bundled_uv_build_matches("uv-build==0.12", &version));
    assert!(bundled_uv_build_matches(
        "uv-build==0.12",
        &node_semver::Version::parse("0.12.0").unwrap()
    ));
    assert!(!bundled_uv_build_matches("uv_build>=0.13", &version));
    assert!(!bundled_uv_build_matches("uv_build~=0.12", &version));
    assert!(!bundled_uv_build_matches("hatchling>=1", &version));
}

#[test]
fn test_location_and_python_selection_environment_is_projected_not_hashed() {
    let scope_contract =
        UvTaskContract::new(UvPackageKind::Package, "py-app").into_scope_contract();
    assert_eq!(scope_contract.command_map_key(), Some("python"));
    assert_eq!(
        scope_contract.task_entrypoint_domain(),
        Some(&TaskEntrypointDomain::new("uv"))
    );
    let declared_vars: HashSet<&str> = scope_contract.env_vars().iter().copied().collect();
    let hashed_vars: HashSet<&str> = HASHED_ENV_VARS.iter().copied().collect();
    let projected_vars: HashSet<&str> = PROJECTED_ONLY_ENV_VARS.iter().copied().collect();
    assert!(hashed_vars.is_disjoint(&projected_vars));
    assert_eq!(
        declared_vars,
        hashed_vars.union(&projected_vars).copied().collect()
    );
    for variable in [
        "APPDATA",
        "HOME",
        "XDG_CONFIG_HOME",
        "UV_MANAGED_PYTHON",
        "UV_NO_MANAGED_PYTHON",
        "UV_PYTHON",
        "UV_PYTHON_DOWNLOADS",
        "UV_PYTHON_PREFERENCE",
    ] {
        assert!(projected_vars.contains(variable));
    }
    for variable in UV_DOWNLOAD_POLICY_ENV_VARS {
        assert!(!hashed_vars.contains(variable));
        assert!(projected_vars.contains(variable));
    }
}

#[test]
fn python_selector_and_virtual_environment_have_distinct_hash_contracts() {
    let tmp = tempfile::tempdir().unwrap();
    let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
    let member_package = PackageTaskContext::new_for_test(
        PackageName::from("py-app"),
        &root,
        turbopath::AnchoredSystemPath::new("packages/py-app").unwrap(),
        PackageTaskContextKind::Package,
        None,
    );
    let workspace_package = PackageTaskContext::new_for_test(
        PackageName::from("acme"),
        &root,
        turbopath::AnchoredSystemPath::new("").unwrap(),
        PackageTaskContextKind::Aggregate,
        None,
    );
    let scopes: [(UvTaskContract, &PackageTaskContext<'_>, &str, &[&str]); 3] = [
        (
            UvTaskContract::new(UvPackageKind::Package, "py-app"),
            &member_package,
            "../..",
            &[
                "build",
                "lint:ruff",
                "format",
                "format:ruff",
                "format:black",
                "check",
                "check:mypy",
                "check:ty",
                "check:pyright",
                "test",
            ],
        ),
        (
            UvTaskContract::new(UvPackageKind::VirtualPackage, "py-app"),
            &member_package,
            "../..",
            &["lint:ruff", "format", "check", "check:mypy", "test"],
        ),
        (
            UvTaskContract::workspace(
                "acme",
                vec!["packages/py-app".to_string(), "packages/py-lib".to_string()],
            ),
            &workspace_package,
            "",
            &["lint:ruff", "format", "check", "check:mypy", "test"],
        ),
    ];

    let env_a = toolchain::TaskIOEnvironment::new(HashMap::from([
        ("UV_NO_CONFIG".to_string(), "1".to_string()),
        (
            "UV_PYTHON".to_string(),
            "/opt/python/3.12/bin/python".to_string(),
        ),
        (
            "HOME".to_string(),
            tmp.path().join("home-a").to_string_lossy().to_string(),
        ),
        (
            "APPDATA".to_string(),
            tmp.path().join("home-a").to_string_lossy().to_string(),
        ),
        (
            "XDG_CONFIG_HOME".to_string(),
            tmp.path().join("home-a").to_string_lossy().to_string(),
        ),
    ]));
    let env_b = toolchain::TaskIOEnvironment::new(HashMap::from([
        ("UV_NO_CONFIG".to_string(), "1".to_string()),
        (
            "UV_PYTHON".to_string(),
            "/usr/local/bin/python3.13".to_string(),
        ),
        (
            "HOME".to_string(),
            tmp.path().join("home-b").to_string_lossy().to_string(),
        ),
        (
            "APPDATA".to_string(),
            tmp.path().join("home-b").to_string_lossy().to_string(),
        ),
        (
            "XDG_CONFIG_HOME".to_string(),
            tmp.path().join("home-b").to_string_lossy().to_string(),
        ),
    ]));
    let index_env = toolchain::TaskIOEnvironment::new(HashMap::from([
        ("UV_NO_CONFIG".to_string(), "1".to_string()),
        (
            "UV_INDEX_URL".to_string(),
            "https://user:secret@example.com/simple".to_string(),
        ),
    ]));

    for (contract, package, path_to_root, tasks) in &scopes {
        for task in *tasks {
            let io_a = contract
                .derived_task_io(
                    package,
                    task,
                    path_to_root,
                    &[],
                    true,
                    &toolchain::TaskIOContext {
                        task_args: None,
                        environment: &env_a,
                    },
                )
                .unwrap();
            let io_b = contract
                .derived_task_io(
                    package,
                    task,
                    path_to_root,
                    &[],
                    true,
                    &toolchain::TaskIOContext {
                        task_args: None,
                        environment: &env_b,
                    },
                )
                .unwrap();
            assert_eq!(
                io_a, io_b,
                "selector and config-home paths must not alter derived task IO for {task}"
            );
            assert_eq!(io_a.input_safety, toolchain::DerivedInputSafety::Tracked);
            for projected in PROJECTED_ONLY_ENV_VARS {
                assert!(
                    !io_a.env.iter().any(|name| name == projected),
                    "{projected} must not enter hashed env for {task}"
                );
            }
            assert!(io_a.env.contains(&"VIRTUAL_ENV".to_string()));
            assert!(io_a.env.contains(&"UV_PROJECT_ENVIRONMENT".to_string()));

            let io_index = contract
                .derived_task_io(
                    package,
                    task,
                    path_to_root,
                    &[],
                    true,
                    &toolchain::TaskIOContext {
                        task_args: None,
                        environment: &index_env,
                    },
                )
                .unwrap();
            assert!(!io_index.env.contains(&"UV_INDEX_URL".to_string()));
            let expected_safety = if *task == "build" {
                toolchain::DerivedInputSafety::Untracked
            } else {
                toolchain::DerivedInputSafety::Tracked
            };
            assert_eq!(io_index.input_safety, expected_safety, "task {task}");
        }
    }
}

#[test]
fn virtual_environment_exclusions_cover_precedence_depths_tasks_and_watch() {
    let precedence_cases: [(&[(&str, &str)], &str); 6] = [
        (&[], ".venv"),
        (
            &[("VIRTUAL_ENV", ""), ("UV_PROJECT_ENVIRONMENT", "")],
            ".venv",
        ),
        (
            &[("UV_PROJECT_ENVIRONMENT", "envs/project")],
            "envs/project",
        ),
        (
            &[
                ("VIRTUAL_ENV", ""),
                ("UV_PROJECT_ENVIRONMENT", "envs/project"),
            ],
            "envs/project",
        ),
        (&[("VIRTUAL_ENV", "envs/active")], "envs/active"),
        (
            &[
                ("VIRTUAL_ENV", "envs/active"),
                ("UV_PROJECT_ENVIRONMENT", "envs/project"),
            ],
            "envs/active",
        ),
    ];
    for (vars, expected) in precedence_cases {
        let environment = toolchain::TaskIOEnvironment::new(
            vars.iter()
                .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
                .collect(),
        );
        assert_eq!(
            effective_virtual_environment(&environment),
            expected,
            "vars: {vars:?}"
        );
    }

    let tmp = tempfile::tempdir().unwrap();
    let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
    let outside = tempfile::tempdir().unwrap();
    for dir in [
        "envs/active",
        "envs/project",
        ".venv",
        "packages/py-app",
        "packages/group/app",
    ] {
        root.join_components(&dir.split('/').collect::<Vec<_>>())
            .create_dir_all()
            .unwrap();
    }

    let workspace_ctx = PackageTaskContext::new_for_test(
        PackageName::from("acme"),
        &root,
        turbopath::AnchoredSystemPath::new("").unwrap(),
        PackageTaskContextKind::Aggregate,
        None,
    );
    let member_ctx = PackageTaskContext::new_for_test(
        PackageName::from("py-app"),
        &root,
        turbopath::AnchoredSystemPath::new("packages/py-app").unwrap(),
        PackageTaskContextKind::Package,
        None,
    );
    let nested_ctx = PackageTaskContext::new_for_test(
        PackageName::from("nested-app"),
        &root,
        turbopath::AnchoredSystemPath::new("packages/group/app").unwrap(),
        PackageTaskContextKind::Package,
        None,
    );

    for (ctx, kind, pkg_name, path_to_root, expected_prefix) in [
        (&workspace_ctx, UvPackageKind::Workspace, "acme", "", ""),
        (
            &member_ctx,
            UvPackageKind::Package,
            "py-app",
            "../..",
            "../../",
        ),
        (
            &nested_ctx,
            UvPackageKind::VirtualPackage,
            "nested-app",
            "../../..",
            "../../../",
        ),
    ] {
        let contract = match kind {
            UvPackageKind::Workspace => {
                UvTaskContract::workspace("acme", vec!["packages/py-app".to_string()])
            }
            _ => UvTaskContract::new(kind, pkg_name),
        };
        let tasks: &[&str] = match kind {
            UvPackageKind::Package => &[
                "build",
                "lint:ruff",
                "format",
                "format:ruff",
                "format:black",
                "check",
                "check:mypy",
                "check:ty",
                "check:pyright",
                "test",
            ],
            UvPackageKind::VirtualPackage | UvPackageKind::Workspace => &[
                "lint:ruff",
                "format",
                "format:ruff",
                "format:black",
                "check",
                "check:mypy",
                "check:ty",
                "check:pyright",
                "test",
            ],
        };

        let in_repo_cases = [
            (HashMap::new(), ".venv"),
            (
                HashMap::from([("VIRTUAL_ENV".to_string(), "envs/active".to_string())]),
                "envs/active",
            ),
            (
                HashMap::from([(
                    "UV_PROJECT_ENVIRONMENT".to_string(),
                    root.join_components(&["envs", "project"]).to_string(),
                )]),
                "envs/project",
            ),
        ];
        for (env_vars, expected_venv) in &in_repo_cases {
            let environment = toolchain::TaskIOEnvironment::new(env_vars.clone());
            let expected_relative = format!("{expected_prefix}{expected_venv}");
            for task in tasks {
                let io = contract
                    .derived_task_io(
                        ctx,
                        task,
                        path_to_root,
                        &[],
                        true,
                        &toolchain::TaskIOContext {
                            task_args: None,
                            environment: &environment,
                        },
                    )
                    .unwrap();
                assert!(
                    io.input_globs.contains(&"!**/.venv/**".to_string()),
                    "{task} must always exclude nested .venv"
                );
                assert!(
                    io.input_globs.contains(&format!("!{expected_relative}/**")),
                    "{task} missing !{expected_relative}/** in {:?}",
                    io.input_globs
                );
                assert_eq!(
                    io.forbidden_output_prefixes,
                    vec![expected_relative.clone()],
                    "{task} forbidden_output_prefixes"
                );
            }
        }

        let outside_env = toolchain::TaskIOEnvironment::new(HashMap::from([(
            "VIRTUAL_ENV".to_string(),
            outside.path().to_string_lossy().to_string(),
        )]));
        let outside_io = contract
            .derived_task_io(
                ctx,
                "check",
                path_to_root,
                &[],
                true,
                &toolchain::TaskIOContext {
                    task_args: None,
                    environment: &outside_env,
                },
            )
            .unwrap();
        assert!(outside_io.env.contains(&"VIRTUAL_ENV".to_string()));
        assert!(outside_io.forbidden_output_prefixes.is_empty());
        assert!(outside_io.input_globs.contains(&"!**/.venv/**".to_string()));
    }

    let write = |rel: &str, contents: &str| {
        let file = root.join_components(&rel.split('/').collect::<Vec<_>>());
        file.parent().unwrap().create_dir_all().unwrap();
        file.create_with_contents(contents).unwrap();
    };
    write("pyproject.toml", "[project]\nname = \"root\"\n");
    write(
        "packages/py-app/pyproject.toml",
        "[project]\nname = \"py-app\"\n",
    );
    write("packages/py-app/src/app.py", "X = 1\n");
    write("packages/py-app/.venv/lib/site.py", "ignored\n");
    write("packages/py-app/custom-venv/lib/site.py", "custom-venv\n");

    let walk_for = |environment: &toolchain::TaskIOEnvironment| -> HashSet<String> {
        let workspace_io = UvTaskContract::workspace("acme", vec!["packages/py-app".to_string()])
            .derived_task_io(
                &workspace_ctx,
                "lint:ruff",
                "",
                &[],
                true,
                &toolchain::TaskIOContext {
                    task_args: None,
                    environment,
                },
            )
            .unwrap();
        let mut includes = Vec::<globwalk::ValidatedGlob>::new();
        let mut excludes = Vec::new();
        for glob in &workspace_io.input_globs {
            if let Some(exclude) = glob.strip_prefix('!') {
                excludes.push(exclude.parse().unwrap());
            } else {
                includes.push(glob.parse().unwrap());
            }
        }
        globwalk::globwalk(&root, &includes, &excludes, globwalk::WalkType::Files)
            .unwrap()
            .into_iter()
            .map(|path| {
                turbopath::AnchoredSystemPathBuf::new(&root, &path)
                    .unwrap()
                    .to_unix()
                    .to_string()
            })
            .collect()
    };

    let default_walked = walk_for(&toolchain::TaskIOEnvironment::default());
    assert!(default_walked.contains("packages/py-app/src/app.py"));
    assert!(
        default_walked.contains("packages/py-app/custom-venv/lib/site.py"),
        "custom-venv file must be included when not configured as VIRTUAL_ENV: {default_walked:?}"
    );
    assert!(!default_walked.iter().any(|path| path.contains(".venv")));

    let custom_env = toolchain::TaskIOEnvironment::new(HashMap::from([(
        "VIRTUAL_ENV".to_string(),
        root.join_components(&["packages", "py-app", "custom-venv"])
            .to_string(),
    )]));
    let custom_walked = walk_for(&custom_env);
    assert!(custom_walked.contains("packages/py-app/src/app.py"));
    assert!(!custom_walked.iter().any(|path| path.contains(".venv")));
    assert!(
        !custom_walked.contains("packages/py-app/custom-venv/lib/site.py"),
        "custom VIRTUAL_ENV under an included member must be excluded: {custom_walked:?}"
    );

    let watch_env = ProbeEnv::from_managed_overrides([
        ("VIRTUAL_ENV".to_string(), "envs/active".to_string()),
        (
            "UV_PROJECT_ENVIRONMENT".to_string(),
            root.join_components(&["envs", "project"]).to_string(),
        ),
    ]);
    let observation = uv_change_observation(&root, &["packages/py-app".to_string()], &watch_env);
    let expected = ChangeObservation::new()
        .with_rediscovery_file_name(PYPROJECT_TOML)
        .with_resolution_file(UV_LOCK, RESOLUTION_DOMAIN.clone())
        .with_resolution_file(".python-version", RESOLUTION_DOMAIN.clone())
        .with_resolution_file("uv.toml", RESOLUTION_DOMAIN.clone())
        .with_ignore_prefix(".venv")
        .with_ignore_prefix("dist")
        .with_ignore_prefix("envs/active")
        .with_ignore_prefix("envs/project");
    let expected = ["", "packages/py-app"]
        .into_iter()
        .fold(expected, |observation, dir| {
            [
                ".ruff_cache",
                ".pytest_cache",
                ".mypy_cache",
                ".pyright",
                ".ty",
                "__pycache__",
            ]
            .into_iter()
            .fold(observation, |observation, cache| {
                observation.with_ignore_prefix(join_prefix(dir, cache))
            })
        });
    assert_eq!(observation, expected);

    let outside_watch_env = ProbeEnv::from_managed_overrides([
        (
            "VIRTUAL_ENV".to_string(),
            outside.path().to_string_lossy().to_string(),
        ),
        ("UV_PROJECT_ENVIRONMENT".to_string(), root.to_string()),
    ]);
    assert_eq!(
        uv_change_observation(&root, &["packages/py-app".to_string()], &outside_watch_env),
        uv_change_observation(
            &root,
            &["packages/py-app".to_string()],
            &ProbeEnv::default()
        )
    );
}

#[test]
fn test_uv_path_environment_disables_automatic_inputs() {
    let environment = toolchain::TaskIOEnvironment::new(HashMap::from([(
        "UV_CONFIG_FILE".to_string(),
        "/outside/uv.toml".to_string(),
    )]));
    assert_eq!(
        untracked_uv_configuration_reason(UvTaskClass::Quality, &environment).as_deref(),
        Some("UV_CONFIG_FILE points to inputs Turborepo cannot hash")
    );
    assert_eq!(
        untracked_uv_configuration_reason(
            UvTaskClass::Quality,
            &toolchain::TaskIOEnvironment::default()
        ),
        None
    );

    let no_sync = toolchain::TaskIOEnvironment::new(HashMap::from([(
        "UV_NO_SYNC".to_string(),
        "true".to_string(),
    )]));
    assert_eq!(
        untracked_uv_configuration_reason(UvTaskClass::Quality, &no_sync).as_deref(),
        Some("UV_NO_SYNC can use an environment Turborepo cannot hash")
    );
}

#[test]
fn test_no_config_does_not_hide_other_path_inputs() {
    let environment = toolchain::TaskIOEnvironment::new(HashMap::from([
        ("UV_NO_CONFIG".to_string(), "true".to_string()),
        (
            "UV_BUILD_CONSTRAINT".to_string(),
            "/outside/constraints.txt".to_string(),
        ),
    ]));
    assert!(untracked_uv_configuration_reason(UvTaskClass::Quality, &environment).is_some());
}

#[test]
fn test_user_uv_config_is_classified_by_task_effect() {
    let tempdir = tempfile::tempdir().unwrap();
    let config_dir = tempdir.path().join("uv");
    std::fs::create_dir_all(&config_dir).unwrap();
    let config_path = config_dir.join("uv.toml");
    std::fs::write(
        &config_path,
        "exclude-newer = \"2026-01-01T00:00:00Z\"\noffline = true\nlink-mode = \"copy\"\n",
    )
    .unwrap();
    let environment = toolchain::TaskIOEnvironment::new(HashMap::from([(
        "XDG_CONFIG_HOME".to_string(),
        tempdir.path().to_string_lossy().to_string(),
    )]));
    assert_eq!(
        untracked_uv_configuration_reason(UvTaskClass::Quality, &environment),
        None
    );
    assert_eq!(
        untracked_uv_configuration_reason(UvTaskClass::Test, &environment),
        None
    );
    assert!(untracked_uv_configuration_reason(UvTaskClass::Build, &environment).is_some());

    let index_environment = toolchain::TaskIOEnvironment::new(HashMap::from([(
        "UV_INDEX_URL".to_string(),
        "https://user:secret@example.com/simple".to_string(),
    )]));
    assert_eq!(
        untracked_uv_configuration_reason(UvTaskClass::Quality, &index_environment),
        None
    );
    assert!(untracked_uv_configuration_reason(UvTaskClass::Build, &index_environment).is_some());

    std::fs::write(&config_path, "constraint-dependencies = [\"foo==1\"]\n").unwrap();
    assert!(untracked_uv_configuration_reason(UvTaskClass::Quality, &environment).is_some());
}

#[test]
fn test_missing_workspace_table_discovers_nothing() {
    let tempdir = tempfile::tempdir().unwrap();
    let root = AbsoluteSystemPathBuf::try_from(tempdir.path()).unwrap();
    root.join_component(PYPROJECT_TOML)
        .create_with_contents("[project]\nname = \"solo\"\nversion = \"0.1.0\"\n")
        .unwrap();
    let workspace = discover_workspace(&root).unwrap();
    assert!(workspace.packages.is_empty());
}

#[test]
fn test_invalid_workspace_name_errors() {
    let tempdir = tempfile::tempdir().unwrap();
    let root = AbsoluteSystemPathBuf::try_from(tempdir.path()).unwrap();
    root.join_component(PYPROJECT_TOML)
        .create_with_contents(
            "[tool.turbo]\nname = \"not a name\"\n\n[tool.uv.workspace]\nmembers = []\n",
        )
        .unwrap();
    let error = discover_workspace(&root).unwrap_err();
    assert!(matches!(error, Error::InvalidWorkspaceName { .. }));
}

#[test]
fn test_quality_task_fallbacks_preserve_build() {
    let tasks = python_tasks_for_package(
        PythonTaskContext {
            kind: UvPackageKind::Package,
            package: "py-app",
            package_directory: "packages/py-app",
            workspace_directories: &[],
            toolchain_identified: true,
        },
        &QualityPlan::effective(&ToolDeclarations::default(), &ToolDeclarations::default()),
        None,
        PythonTaskOptions {
            emit_formatter_warning: true,
            build_cacheable: false,
        },
    );
    let display = |name| {
        tasks
            .iter()
            .find(|task| task.name() == name)
            .and_then(|task| task.display())
    };
    assert_eq!(display("build"), Some("uv build --package=py-app"));
    assert_eq!(display("format"), Some("uv format -- packages/py-app"));
    assert_eq!(display("check"), Some("uv check --frozen --package=py-app"));
    let workspace_tasks = native_tasks_for_package(
        UvPackageKind::Workspace,
        "acme",
        ".",
        &["packages/py-app".to_string()],
        true,
        false,
    );
    assert_eq!(
        workspace_tasks
            .iter()
            .find(|task| task.name() == "check")
            .and_then(|task| task.display()),
        Some("uv check --frozen --all-packages")
    );
    let build = tasks.iter().find(|task| task.name() == "build").unwrap();
    assert_eq!(build.contract().defaults().cache, Some(false));
    let format = tasks.iter().find(|task| task.name() == "format").unwrap();
    assert_eq!(format.contract().defaults().cache, Some(false));
    assert_eq!(
        build.contract().entrypoint(),
        Some(turborepo_repository::native_tasks::TaskEntrypoint::Candidate)
    );
    assert!(build.contract().derives_io());

    let lint = tasks.iter().find(|task| task.name() == "lint").unwrap();
    assert!(!lint.participates());
    assert_eq!(
        lint.contract().entrypoint(),
        Some(turborepo_repository::native_tasks::TaskEntrypoint::Excluded)
    );
    assert!(!tasks.iter().any(|task| task.name() == "test"));
}

#[test]
fn test_exact_root_and_member_pytest_commands() {
    let root: PyProjectManifest = toml::from_str("[project]\ndependencies=['pytest']\n").unwrap();
    let root_execution = root
        .tool_declarations(DeclarationOwner::Root)
        .execution(PythonTool::Pytest)
        .unwrap();
    let root_tasks = python_tasks_for_package(
        PythonTaskContext {
            kind: UvPackageKind::Workspace,
            package: "acme",
            package_directory: ".",
            workspace_directories: &["packages/app".to_string()],
            toolchain_identified: true,
        },
        &QualityPlan::default(),
        Some(&root_execution),
        PythonTaskOptions {
            emit_formatter_warning: true,
            build_cacheable: false,
        },
    );
    let root_test = root_tasks
        .iter()
        .find(|task| task.name() == "test")
        .unwrap();
    assert_eq!(
        root_test.display(),
        Some("uv run --active --frozen --all-packages pytest")
    );
    assert_eq!(
        root_test.contract().entrypoint(),
        Some(turborepo_repository::native_tasks::TaskEntrypoint::Candidate)
    );

    let member: PyProjectManifest =
        toml::from_str("[dependency-groups]\ntests=['pytest']\n[tool.uv]\ndefault-groups=[]\n")
            .unwrap();
    let member_execution = member
        .tool_declarations(DeclarationOwner::Member)
        .execution(PythonTool::Pytest)
        .unwrap();
    let member_tasks = python_tasks_for_package(
        PythonTaskContext {
            kind: UvPackageKind::VirtualPackage,
            package: "app",
            package_directory: "packages/app",
            workspace_directories: &[],
            toolchain_identified: true,
        },
        &QualityPlan::default(),
        Some(&member_execution),
        PythonTaskOptions {
            emit_formatter_warning: true,
            build_cacheable: false,
        },
    );
    let member_test = member_tasks
        .iter()
        .find(|task| task.name() == "test")
        .unwrap();
    assert_eq!(
        member_test.display(),
        Some(
            "uv run --active --frozen --package app --no-default-groups --group tests pytest \
             packages/app"
        )
    );
    assert_eq!(
        member_test.contract().entrypoint(),
        Some(turborepo_repository::native_tasks::TaskEntrypoint::Candidate)
    );
    assert!(member_test.command().unwrap().serial_group.is_none());
    assert_eq!(
        resolved_args(member_test, &["-k", "smoke"]),
        [
            "run",
            "--active",
            "--frozen",
            "--package",
            "app",
            "--no-default-groups",
            "--group",
            "tests",
            "pytest",
            "-k",
            "smoke",
            "packages/app",
        ]
        .map(OsString::from)
    );
}

#[test]
fn test_exact_root_and_member_quality_commands() {
    let root: PyProjectManifest = toml::from_str(
        "[dependency-groups]\nquality=['ruff']\n[tool.uv]\ndefault-groups=['quality']\n",
    )
    .unwrap();
    let member: PyProjectManifest =
        toml::from_str("[dependency-groups]\ntypes=['pyright']\n").unwrap();
    let plan = QualityPlan::effective(
        &root.tool_declarations(DeclarationOwner::Root),
        &member.tool_declarations(DeclarationOwner::Member),
    );
    let tasks = python_tasks_for_package(
        PythonTaskContext {
            kind: UvPackageKind::VirtualPackage,
            package: "app",
            package_directory: "packages/app",
            workspace_directories: &[],
            toolchain_identified: true,
        },
        &plan,
        None,
        PythonTaskOptions {
            emit_formatter_warning: true,
            build_cacheable: false,
        },
    );
    let task = |name| tasks.iter().find(|task| task.name() == name).unwrap();
    assert_eq!(
        task("lint:ruff").display(),
        Some("uv run --active --frozen ruff check packages/app")
    );
    assert_eq!(
        task("check:pyright").display(),
        Some(
            "uv run --active --frozen --package app --no-default-groups --group types pyright \
             packages/app"
        )
    );
    let arguments = &task("check:pyright").command().unwrap().arguments;
    assert_eq!(
        arguments.pass_through_placement,
        turborepo_repository::native_tasks::PassThroughPlacement::BeforeSuffix
    );
    assert_eq!(arguments.suffix, ["packages/app"]);
    assert_eq!(
        resolved_args(task("lint:ruff"), &["--fix"]),
        [
            "run",
            "--active",
            "--frozen",
            "ruff",
            "check",
            "--fix",
            "packages/app",
        ]
        .map(OsString::from)
    );
    assert_eq!(
        resolved_args(task("check:pyright"), &["--warnings"]),
        [
            "run",
            "--active",
            "--frozen",
            "--package",
            "app",
            "--no-default-groups",
            "--group",
            "types",
            "pyright",
            "--warnings",
            "packages/app",
        ]
        .map(OsString::from)
    );
}

#[test]
fn test_workspace_all_members_command() {
    let manifest: PyProjectManifest = toml::from_str("[project]\ndependencies=['ruff']\n").unwrap();
    let declarations = manifest.tool_declarations(DeclarationOwner::Member);
    let member = QualityPlan::effective(&ToolDeclarations::default(), &declarations);
    let plan = QualityPlan::homogeneous(&[member.clone(), member]);
    let tasks = python_tasks_for_package(
        PythonTaskContext {
            kind: UvPackageKind::Workspace,
            package: "acme",
            package_directory: ".",
            workspace_directories: &["packages/one".to_string(), "packages/two".to_string()],
            toolchain_identified: true,
        },
        &plan,
        None,
        PythonTaskOptions {
            emit_formatter_warning: true,
            build_cacheable: false,
        },
    );
    let lint = tasks
        .iter()
        .find(|task| task.name() == "lint:ruff")
        .unwrap();
    assert_eq!(
        lint.display(),
        Some("uv run --active --frozen --all-packages ruff check packages/one packages/two")
    );
    assert_eq!(
        resolved_args(lint, &["--fix", "--unsafe-fixes"]),
        [
            "run",
            "--active",
            "--frozen",
            "--all-packages",
            "ruff",
            "check",
            "--fix",
            "--unsafe-fixes",
            "packages/one",
            "packages/two",
        ]
        .map(OsString::from)
    );
}

#[test]
fn test_quality_aggregates_fan_out_and_ruff_formats_canonically() {
    let manifest: PyProjectManifest =
        toml::from_str("[project]\ndependencies=['ruff', 'black', 'mypy', 'ty', 'pyright']\n")
            .unwrap();
    let declarations = manifest.tool_declarations(DeclarationOwner::Member);
    let plan = QualityPlan::effective(&ToolDeclarations::default(), &declarations);
    let tasks = python_tasks_for_package(
        PythonTaskContext {
            kind: UvPackageKind::VirtualPackage,
            package: "app",
            package_directory: "app",
            workspace_directories: &[],
            toolchain_identified: true,
        },
        &plan,
        None,
        PythonTaskOptions {
            emit_formatter_warning: true,
            build_cacheable: false,
        },
    );
    let task = |name| tasks.iter().find(|task| task.name() == name).unwrap();
    assert_eq!(
        task("format:ruff").display(),
        Some("uv run --active --frozen --package app ruff format app")
    );
    assert_eq!(
        task("format:black").display(),
        Some("uv run --active --frozen --package app black app")
    );
    assert_eq!(
        task("format").display(),
        task("format:ruff").display(),
        "the unqualified formatter must prefer Ruff while retaining Black's qualified task"
    );
    assert_eq!(
        task("check:mypy").display(),
        Some("uv run --active --frozen --package app mypy app")
    );
    assert_eq!(
        task("check:ty").display(),
        Some("uv run --active --frozen --package app ty check app")
    );
    assert_eq!(
        task("check:pyright").display(),
        Some("uv run --active --frozen --package app pyright app")
    );
    assert!(matches!(
        task("lint").execution(),
        turborepo_repository::native_tasks::NativeTaskExecution::Aggregate(children)
            if children.as_ref() == ["lint:ruff"]
    ));
    let check = task("check");
    assert!(matches!(
        check.execution(),
        turborepo_repository::native_tasks::NativeTaskExecution::Aggregate(children)
            if children.as_ref() == ["check:mypy", "check:ty", "check:pyright"]
    ));
    assert!(check.command().is_none());
    assert_eq!(check.contract().defaults().cache, None);
    assert_eq!(
        check.contract().entrypoint(),
        Some(turborepo_repository::native_tasks::TaskEntrypoint::Candidate)
    );
    assert!(!check.contract().derives_io());

    let mypy = task("check:mypy");
    assert_eq!(mypy.command().unwrap().serial_group.as_deref(), Some("uv"));
    assert_eq!(mypy.contract().defaults().cache, Some(true));
    assert_eq!(
        mypy.contract().entrypoint(),
        Some(turborepo_repository::native_tasks::TaskEntrypoint::Candidate)
    );
    assert!(mypy.contract().derives_io());
}

#[test]
fn test_uv_commands_stay_uncached_without_toolchain_identity() {
    let tasks = native_tasks_for_package(
        UvPackageKind::Package,
        "py-app",
        "packages/py-app",
        &[],
        false,
        false,
    );

    for task in tasks.iter().filter(|task| task.command().is_some()) {
        assert_eq!(
            task.contract().defaults().cache,
            Some(false),
            "{} must fail closed",
            task.name()
        );
    }
}

#[test]
fn test_uv_check_is_cacheable_with_toolchain_identity() {
    let tasks = native_tasks_for_package(
        UvPackageKind::Package,
        "py-app",
        "packages/py-app",
        &[],
        true,
        false,
    );
    let check = tasks.iter().find(|task| task.name() == "check").unwrap();
    assert_eq!(check.display(), Some("uv check --frozen --package=py-app"));
    assert_eq!(check.contract().defaults().cache, Some(true));
}

#[test]
fn quality_task_fanout_precedence_and_cache_matrix() {
    use std::sync::Mutex;

    use turborepo_repository::native_tasks::{
        NativeTaskExecution, PassThroughPlacement, TaskEntrypoint,
    };

    #[derive(Default)]
    struct WarningCapture {
        messages: Arc<Mutex<Vec<String>>>,
    }

    struct MessageVisitor(Option<String>);

    impl tracing::field::Visit for MessageVisitor {
        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            if field.name() == "message" {
                self.0 = Some(format!("{value:?}"));
            }
        }
    }

    impl tracing::Subscriber for WarningCapture {
        fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
            *metadata.level() <= tracing::Level::WARN
        }
        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }
        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
        fn event(&self, event: &tracing::Event<'_>) {
            if *event.metadata().level() == tracing::Level::WARN {
                let mut visitor = MessageVisitor(None);
                event.record(&mut visitor);
                if let Some(message) = visitor.0 {
                    self.messages.lock().unwrap().push(message);
                }
            }
        }
        fn enter(&self, _: &tracing::span::Id) {}
        fn exit(&self, _: &tracing::span::Id) {}
    }

    let collect_formatter_warnings = |root_deps: &str, app_deps: &str| -> Vec<String> {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
        let root_group = if root_deps.is_empty() {
            String::new()
        } else {
            format!("\n[dependency-groups]\ndev = [{root_deps}]\n")
        };
        root.join_component(PYPROJECT_TOML)
            .create_with_contents(format!(
                "[tool.turbo]\nname = \"acme\"\n\n[tool.uv.workspace]\nmembers = \
                 [\"packages/*\"]\n{root_group}"
            ))
            .unwrap();
        for (name, extra) in [("py-app", app_deps), ("py-lib", "")] {
            let dir = root.join_components(&["packages", name]);
            dir.create_dir_all().unwrap();
            let group = if extra.is_empty() {
                String::new()
            } else {
                format!("\n[dependency-groups]\ndev = [{extra}]\n")
            };
            dir.join_component(PYPROJECT_TOML)
                .create_with_contents(format!(
                    "[project]\nname = \"{name}\"\nversion = \"0.1.0\"\n{group}"
                ))
                .unwrap();
        }
        let workspace = discover_workspace_from_manifests(&root, false).unwrap();
        let capture = WarningCapture::default();
        let messages = Arc::clone(&capture.messages);
        tracing::subscriber::with_default(capture, || {
            assemble_uv_contribution(
                &root,
                workspace,
                None,
                Err("no lockfile".to_string()),
                None,
                vec![WorkspaceRoot::new("uv", root.clone())],
                &ProbeEnv::default(),
                || Err("no uv".to_string()),
            )
            .unwrap();
        });
        let locked = messages.lock().unwrap();
        locked
            .iter()
            .filter(|message| message.contains("declares multiple formatters"))
            .cloned()
            .collect()
    };

    assert!(collect_formatter_warnings("\"ruff\"", "").is_empty());

    let homogeneous_warnings = collect_formatter_warnings("\"Ruff\", \"black\"", "");
    assert_eq!(homogeneous_warnings.len(), 1, "{homogeneous_warnings:?}");
    for expected in [
        "declares multiple formatters",
        "scope \"acme\"",
        "ruff, black",
        "selected ruff",
        "Ruff before Black",
        "format:ruff, format:black",
    ] {
        assert!(
            homogeneous_warnings[0].contains(expected),
            "missing {expected:?}: {}",
            homogeneous_warnings[0]
        );
    }

    let heterogeneous_warnings = collect_formatter_warnings("\"ruff\"", "\"Ruff\", \"black\"");
    assert_eq!(
        heterogeneous_warnings.len(),
        1,
        "{heterogeneous_warnings:?}"
    );
    assert!(
        heterogeneous_warnings[0].contains("scope \"py-app\""),
        "{heterogeneous_warnings:?}"
    );

    let workspace_dirs = vec!["packages/py-app".to_string(), "packages/py-lib".to_string()];
    let check_tools = [PythonTool::Mypy, PythonTool::Ty, PythonTool::Pyright];

    for kind in [
        UvPackageKind::Package,
        UvPackageKind::VirtualPackage,
        UvPackageKind::Workspace,
    ] {
        let (package, package_dir, dirs) = match kind {
            UvPackageKind::Workspace => ("acme", ".", workspace_dirs.as_slice()),
            UvPackageKind::Package | UvPackageKind::VirtualPackage => {
                ("py-app", "packages/py-app", &[][..])
            }
        };
        let expected_entrypoint = |task: &str| match (kind, task) {
            (UvPackageKind::Workspace, "test") => TaskEntrypoint::Candidate,
            (UvPackageKind::Workspace, _) => TaskEntrypoint::PreferredOnly,
            (UvPackageKind::Package | UvPackageKind::VirtualPackage, _) => {
                TaskEntrypoint::Candidate
            }
        };
        assert_eq!(
            uv_task_entrypoint(kind, "build"),
            expected_entrypoint("build")
        );
        assert_eq!(
            uv_task_entrypoint(kind, "test"),
            expected_entrypoint("test")
        );
        assert_eq!(
            uv_task_entrypoint(kind, "check"),
            expected_entrypoint("check")
        );
        assert_eq!(
            uv_task_entrypoint(kind, "format"),
            expected_entrypoint("format")
        );
        assert_eq!(
            uv_task_entrypoint(kind, "lint"),
            expected_entrypoint("lint")
        );

        for check_mask in 0u8..8 {
            let mut declared = Vec::new();
            let mut expected_check_children = Vec::new();
            for (bit, tool) in check_tools.iter().enumerate() {
                if (check_mask & (1 << bit)) != 0 {
                    declared.push(tool.name());
                    expected_check_children.push(format!("check:{}", tool.name()));
                }
            }
            for format_mask in 0u8..4 {
                let mut format_declared = declared.clone();
                let has_ruff = (format_mask & 1) != 0;
                let has_black = (format_mask & 2) != 0;
                if has_ruff {
                    format_declared.push("Ruff");
                }
                if has_black {
                    format_declared.push("black");
                }
                let deps = format_declared
                    .iter()
                    .map(|name| format!("\"{name}\""))
                    .collect::<Vec<_>>()
                    .join(", ");
                let manifest: PyProjectManifest =
                    toml::from_str(&format!("[dependency-groups]\ndev = [{deps}]\n")).unwrap();
                let owner = if kind == UvPackageKind::Workspace {
                    DeclarationOwner::Root
                } else {
                    DeclarationOwner::Member
                };
                let plan = match owner {
                    DeclarationOwner::Root => QualityPlan::effective(
                        &manifest.tool_declarations(DeclarationOwner::Root),
                        &ToolDeclarations::default(),
                    ),
                    DeclarationOwner::Member => QualityPlan::effective(
                        &ToolDeclarations::default(),
                        &manifest.tool_declarations(DeclarationOwner::Member),
                    ),
                };

                for (toolchain_identified, build_cacheable) in
                    [(false, false), (true, false), (true, true)]
                {
                    let tasks = python_tasks_for_package(
                        PythonTaskContext {
                            kind,
                            package,
                            package_directory: package_dir,
                            workspace_directories: dirs,
                            toolchain_identified,
                        },
                        &plan,
                        None,
                        PythonTaskOptions {
                            emit_formatter_warning: false,
                            build_cacheable,
                        },
                    );
                    let by_name = |name: &str| tasks.iter().find(|task| task.name() == name);

                    // Undeclared pytest omits `test` rather than excluding it so an
                    // explicit turbo.json `command.python` can still supply it.
                    assert!(by_name("test").is_none());

                    let build = by_name("build").unwrap();
                    if kind == UvPackageKind::Package {
                        assert_eq!(build.display(), Some("uv build --package=py-app"));
                        assert_eq!(build.contract().defaults().cache, Some(build_cacheable));
                        assert_eq!(
                            build.contract().entrypoint(),
                            Some(TaskEntrypoint::Candidate)
                        );
                    } else {
                        assert!(!build.participates());
                        assert_eq!(
                            build.contract().entrypoint(),
                            Some(TaskEntrypoint::Excluded)
                        );
                    }

                    let lint = by_name("lint").unwrap();
                    let lint_ruff = by_name("lint:ruff").unwrap();
                    if has_ruff {
                        assert!(matches!(
                            lint.execution(),
                            NativeTaskExecution::Aggregate(children)
                                if children.as_ref() == ["lint:ruff"]
                        ));
                        assert_eq!(
                            lint.contract().entrypoint(),
                            Some(expected_entrypoint("lint"))
                        );
                        assert_eq!(
                            lint_ruff.contract().defaults().cache,
                            Some(toolchain_identified)
                        );
                        assert_eq!(
                            lint_ruff
                                .command()
                                .unwrap()
                                .arguments
                                .pass_through_placement,
                            PassThroughPlacement::BeforeSuffix
                        );
                    } else {
                        assert!(!lint.participates());
                        assert_eq!(lint.contract().entrypoint(), Some(TaskEntrypoint::Excluded));
                        assert!(!lint_ruff.participates());
                    }

                    let format = by_name("format").unwrap();
                    assert_eq!(format.contract().defaults().cache, Some(false));
                    assert_eq!(
                        format.contract().entrypoint(),
                        Some(expected_entrypoint("format"))
                    );
                    if has_ruff {
                        assert_eq!(format.display(), by_name("format:ruff").unwrap().display());
                        assert_eq!(
                            by_name("format:ruff").unwrap().contract().defaults().cache,
                            Some(false)
                        );
                    } else if has_black {
                        assert_eq!(format.display(), by_name("format:black").unwrap().display());
                    } else {
                        assert!(
                            format.display().unwrap().starts_with("uv format -- "),
                            "expected fallback format command: {:?}",
                            format.display()
                        );
                    }
                    assert_eq!(by_name("format:ruff").unwrap().participates(), has_ruff);
                    assert_eq!(by_name("format:black").unwrap().participates(), has_black);

                    let check = by_name("check").unwrap();
                    assert_eq!(
                        check.contract().entrypoint(),
                        Some(expected_entrypoint("check"))
                    );
                    if expected_check_children.is_empty() {
                        assert!(check.display().unwrap().starts_with("uv check --frozen "));
                        assert_eq!(
                            check.contract().defaults().cache,
                            Some(toolchain_identified)
                        );
                    } else {
                        assert!(matches!(
                            check.execution(),
                            NativeTaskExecution::Aggregate(children)
                                if children.as_ref() == expected_check_children.as_slice()
                        ));
                        assert_eq!(check.contract().defaults().cache, None);
                        for child_name in &expected_check_children {
                            let child = by_name(child_name).unwrap();
                            assert_eq!(
                                child.contract().defaults().cache,
                                Some(toolchain_identified)
                            );
                            assert_eq!(
                                child.contract().entrypoint(),
                                Some(expected_entrypoint(child_name))
                            );
                            assert_eq!(
                                child.command().unwrap().arguments.pass_through_placement,
                                PassThroughPlacement::BeforeSuffix
                            );
                        }
                    }
                }
            }
        }
    }

    let heterogeneous = python_tasks_for_package(
        PythonTaskContext {
            kind: UvPackageKind::Workspace,
            package: "acme",
            package_directory: ".",
            workspace_directories: &workspace_dirs,
            toolchain_identified: true,
        },
        &QualityPlan::default(),
        None,
        PythonTaskOptions {
            emit_formatter_warning: false,
            build_cacheable: false,
        },
    );
    for task_name in [
        "build",
        "lint",
        "lint:ruff",
        "format",
        "format:ruff",
        "check",
    ] {
        let task = heterogeneous
            .iter()
            .find(|task| task.name() == task_name)
            .unwrap();
        assert!(!task.participates(), "{task_name} must be excluded");
        assert_eq!(task.contract().entrypoint(), Some(TaskEntrypoint::Excluded));
    }

    let tmp = tempfile::tempdir().unwrap();
    let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
    write_workspace(&root);
    let root_manifest = root.join_component(PYPROJECT_TOML);
    let root_contents = root_manifest.read_to_string().unwrap();
    root_manifest
        .create_with_contents(format!(
            "{root_contents}\n[dependency-groups]\ndev = ['ruff']\n"
        ))
        .unwrap();
    let app_manifest = root.join_components(&["packages", "py-app", PYPROJECT_TOML]);
    let app_contents = app_manifest.read_to_string().unwrap();
    app_manifest
        .create_with_contents(format!(
            "{app_contents}\n[build-system]\nrequires = ['uv_build>=0.12,<2']\nbuild-backend = \
             'uv_build'\n"
        ))
        .unwrap();
    let build_contribution = |with_identity: bool| {
        let workspace = discover_workspace_from_manifests(&root, false).unwrap();
        let packages = assemble_uv_contribution(
            &root,
            workspace,
            None,
            Err("no lockfile".to_string()),
            None,
            vec![WorkspaceRoot::new("uv", root.clone())],
            &ProbeEnv::default(),
            || {
                if with_identity {
                    Ok(UvToolchainIdentity {
                        packages: [
                            turborepo_lockfiles::Package {
                                key: "uv".to_string(),
                                version: "uv 0.14.0".to_string(),
                            },
                            turborepo_lockfiles::Package {
                                key: "python".to_string(),
                                version: "Python 3.13.0\nhost:linux-x86_64".to_string(),
                            },
                        ],
                        uv_version: node_semver::Version::parse("0.14.0").unwrap(),
                    })
                } else {
                    Err("no uv".to_string())
                }
            },
        )
        .unwrap();
        struct StaticContributor(DiscoveredPackages);
        impl RepositoryContributor for StaticContributor {
            fn id(&self) -> ToolchainId {
                ToolchainId::PYTHON
            }
            fn discover_packages(
                &self,
            ) -> Result<DiscoveredPackages, turborepo_repository::toolchain::Error> {
                Ok(self.0.clone())
            }
            fn discover_package_scopes(
                &self,
            ) -> Result<DiscoveredPackageScopes, turborepo_repository::toolchain::Error>
            {
                Ok(DiscoveredPackageScopes::from_full_observation(
                    self.0.packages(),
                    self.0.workspace_roots(),
                ))
            }
        }
        Arc::new(StaticContributor(packages))
    };

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let identified = rt
        .block_on(
            turborepo_javascript::graph_builder_optional(&root, None)
                .with_package_jsons(Some(HashMap::new()))
                .with_contributor(build_contribution(true))
                .build(),
        )
        .unwrap();
    let task_cache =
        |graph: &turborepo_repository::package_graph::PackageGraph, pkg: &str, task: &str| {
            graph
                .package_task_context(&PackageName::from(pkg))
                .unwrap()
                .native_tasks()
                .get(task)
                .unwrap()
                .contract()
                .defaults()
                .cache
        };
    assert_eq!(task_cache(&identified, "py-lib", "lint:ruff"), Some(true));
    assert_eq!(
        task_cache(&identified, "py-lib", "format:ruff"),
        Some(false)
    );
    assert_eq!(task_cache(&identified, "py-app", "build"), Some(true));

    let unidentified = rt
        .block_on(
            turborepo_javascript::graph_builder_optional(&root, None)
                .with_package_jsons(Some(HashMap::new()))
                .with_contributor(build_contribution(false))
                .build(),
        )
        .unwrap();
    assert_eq!(
        task_cache(&unidentified, "py-lib", "lint:ruff"),
        Some(false)
    );
    assert_eq!(task_cache(&unidentified, "py-app", "build"), Some(false));
}

#[tokio::test]
async fn uv_task_entrypoints_follow_homogeneity_scope_and_filter() {
    use turborepo_repository::package_graph::TaskEntrypointPreference;

    async fn build_graph(
        root_extra: &str,
        app_extra: &str,
        lib_extra: &str,
    ) -> turborepo_repository::package_graph::PackageGraph {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
        root.join_component(PYPROJECT_TOML)
            .create_with_contents(format!(
                "[tool.turbo]\nname = \"acme\"\n\n[tool.uv.workspace]\nmembers = \
                 [\"packages/*\"]\n{root_extra}"
            ))
            .unwrap();
        for (dir, name, extra) in [
            ("py-app", "py-app", app_extra),
            ("py-lib", "py-lib", lib_extra),
        ] {
            let package_dir = root.join_components(&["packages", dir]);
            package_dir.create_dir_all().unwrap();
            package_dir
                .join_component(PYPROJECT_TOML)
                .create_with_contents(format!(
                    "[project]\nname = \"{name}\"\nversion = \"0.1.0\"\n{extra}"
                ))
                .unwrap();
        }
        let contributor = Arc::new(ObservedUvContributor { root: root.clone() });
        turborepo_javascript::graph_builder_optional(&root, None)
            .with_package_jsons(Some(HashMap::new()))
            .with_contributor(contributor)
            .build()
            .await
            .unwrap()
    }

    let selected = |graph: &turborepo_repository::package_graph::PackageGraph,
                    task: &str,
                    candidates: &[&str],
                    preference: TaskEntrypointPreference|
     -> Vec<String> {
        let candidate_names: Vec<PackageName> = candidates
            .iter()
            .map(|name| PackageName::from(*name))
            .collect();
        let excluded: HashSet<PackageName> = graph
            .task_entrypoint_exclusions(task, &candidate_names, &candidate_names, preference)
            .into_iter()
            .collect();
        candidate_names
            .into_iter()
            .filter(|name| !excluded.contains(name))
            .filter(|name| {
                graph
                    .package_task_context(name)
                    .is_some_and(|ctx| ctx.native_tasks().get(task).is_some())
            })
            .map(|name| name.as_str().to_string())
            .collect()
    };

    let all = ["acme", "py-app", "py-lib"];
    let build_system =
        "\n[build-system]\nrequires = ['uv_build>=0.12']\nbuild-backend = 'uv_build'\n";

    let pure = build_graph("", build_system, build_system).await;
    assert_eq!(
        selected(&pure, "format", &all, TaskEntrypointPreference::Always),
        ["acme"]
    );
    assert_eq!(
        selected(&pure, "check", &all, TaskEntrypointPreference::Always),
        ["acme"]
    );
    assert_eq!(
        selected(&pure, "build", &all, TaskEntrypointPreference::Always),
        ["py-app", "py-lib"]
    );
    assert_eq!(
        selected(
            &pure,
            "format",
            &["py-app"],
            TaskEntrypointPreference::WhenSingleCandidate
        ),
        ["py-app"]
    );
    assert_eq!(
        selected(
            &pure,
            "check",
            &["py-app"],
            TaskEntrypointPreference::WhenSingleCandidate
        ),
        ["py-app"]
    );
    assert_eq!(
        selected(
            &pure,
            "build",
            &["acme"],
            TaskEntrypointPreference::WhenSingleCandidate
        ),
        Vec::<String>::new()
    );

    let root_tools = build_graph(
        "\n[dependency-groups]\ndev = ['Ruff', 'black', 'mypy', 'ty', 'pyright', 'pytest']\n",
        "\n[dependency-groups]\ndev = ['pytest']\n",
        "",
    )
    .await;
    for task in [
        "check",
        "check:mypy",
        "check:ty",
        "check:pyright",
        "format",
        "format:ruff",
        "format:black",
        "lint",
        "lint:ruff",
    ] {
        assert_eq!(
            selected(&root_tools, task, &all, TaskEntrypointPreference::Always),
            ["acme"],
            "unfiltered {task} must prefer workspace aggregate"
        );
        assert_eq!(
            selected(
                &root_tools,
                task,
                &["py-app"],
                TaskEntrypointPreference::WhenSingleCandidate
            ),
            ["py-app"],
            "member-filtered {task} must select py-app"
        );
    }
    assert_eq!(
        selected(&root_tools, "test", &all, TaskEntrypointPreference::Always),
        ["acme", "py-app"]
    );
    assert_eq!(
        root_tools
            .package_task_context(&PackageName::from("py-app"))
            .unwrap()
            .native_tasks()
            .get("format:ruff")
            .unwrap()
            .display(),
        Some("uv run --active --frozen ruff format packages/py-app")
    );

    let compatible = build_graph(
        "",
        "\n[dependency-groups]\ndev = ['ruff']\n",
        "\n[dependency-groups]\ndev = ['ruff']\n",
    )
    .await;
    assert_eq!(
        selected(&compatible, "lint", &all, TaskEntrypointPreference::Always),
        ["acme"]
    );
    assert_eq!(
        selected(
            &compatible,
            "lint:ruff",
            &all,
            TaskEntrypointPreference::Always
        ),
        ["acme"]
    );
    assert_eq!(
        compatible
            .package_task_context(&PackageName::from("acme"))
            .unwrap()
            .native_tasks()
            .get("lint:ruff")
            .unwrap()
            .display(),
        Some("uv run --active --frozen --all-packages ruff check packages/py-app packages/py-lib")
    );
    assert_eq!(
        selected(
            &compatible,
            "lint:ruff",
            &["py-app"],
            TaskEntrypointPreference::WhenSingleCandidate
        ),
        ["py-app"]
    );
    assert_eq!(
        compatible
            .package_task_context(&PackageName::from("py-app"))
            .unwrap()
            .native_tasks()
            .get("lint:ruff")
            .unwrap()
            .display(),
        Some("uv run --active --frozen --package py-app ruff check packages/py-app")
    );

    let heterogeneous = build_graph(
        "\n[dependency-groups]\ndev = ['ruff', 'mypy']\n",
        "\n[dependency-groups]\ndev = ['black', 'pyright']\n",
        "",
    )
    .await;
    assert_eq!(
        selected(
            &heterogeneous,
            "lint",
            &all,
            TaskEntrypointPreference::Always
        ),
        ["acme"]
    );
    assert_eq!(
        selected(
            &heterogeneous,
            "format",
            &all,
            TaskEntrypointPreference::Always
        ),
        ["py-app", "py-lib"]
    );
    assert_eq!(
        selected(
            &heterogeneous,
            "check",
            &all,
            TaskEntrypointPreference::Always
        ),
        ["py-app", "py-lib"]
    );
    assert_eq!(
        selected(
            &heterogeneous,
            "format",
            &["acme"],
            TaskEntrypointPreference::WhenSingleCandidate
        ),
        Vec::<String>::new()
    );
}

#[test]
fn test_derived_outputs_for_build() {
    let contract = UvTaskContract::new(UvPackageKind::Package, "py-app");
    assert_eq!(contract.dist_name, "py_app");
    assert_eq!(
        hash_input_globs("../.."),
        [
            "pyproject.toml",
            "uv.toml",
            ".python-version",
            "ruff.toml",
            ".ruff.toml",
            "mypy.ini",
            ".mypy.ini",
            "pyrightconfig.json",
            ".pytest.ini",
            ".pytest.toml",
            "pytest.ini",
            "pytest.toml",
            "setup.py",
            "setup.cfg",
            "tox.ini",
            "ty.toml",
            "conftest.py",
        ]
        .map(|path| format!("../../{path}"))
        .into_iter()
        .chain(
            [
                "pyproject.toml",
                "ruff.toml",
                ".ruff.toml",
                ".pytest.ini",
                ".pytest.toml",
                "pytest.ini",
                "pytest.toml",
                "setup.cfg",
                "tox.ini",
                "conftest.py",
            ]
            .map(|path| format!("../{path}"))
        )
        .collect::<Vec<_>>()
    );
}

#[test]
fn test_hash_input_globs_cover_directories_between_package_and_root() {
    let root_only = hash_input_globs("");
    assert_eq!(root_only, CONFIG_FILES.map(str::to_string));
    assert_eq!(
        hash_input_globs(".."),
        CONFIG_FILES.map(|path| format!("../{path}"))
    );

    let depth_two = hash_input_globs("../..");
    assert!(depth_two.contains(&"../ruff.toml".to_string()));
    assert!(depth_two.contains(&"../conftest.py".to_string()));
    assert!(depth_two.contains(&"../pyproject.toml".to_string()));
    assert!(depth_two.contains(&"../pytest.ini".to_string()));
    for root_only in [
        "uv.toml",
        ".python-version",
        "mypy.ini",
        ".mypy.ini",
        "pyrightconfig.json",
        "ty.toml",
        "setup.py",
    ] {
        assert!(!depth_two.contains(&format!("../{root_only}")));
    }
    assert!(!depth_two.iter().any(|glob| glob.starts_with("../../../")));

    let depth_three = hash_input_globs("../../..");
    assert_eq!(
        depth_three[..CONFIG_FILES.len()],
        CONFIG_FILES.map(|path| format!("../../../{path}"))
    );
    let intermediate: Vec<_> = depth_three[CONFIG_FILES.len()..].to_vec();
    assert_eq!(intermediate.len(), 2 * INTERMEDIATE_CONFIG_FILES.len());
    assert_eq!(intermediate[0], "../pyproject.toml");
    assert!(intermediate.contains(&"../conftest.py".to_string()));
    assert!(intermediate.contains(&"../../ruff.toml".to_string()));
    assert!(intermediate.contains(&"../../conftest.py".to_string()));

    assert_eq!(intermediate_prefixes("../../"), [".."]);
    assert_eq!(
        intermediate_prefixes("packages/group/app"),
        ["packages", "packages/group"]
    );
}

#[test]
fn test_check_inputs_include_dependency_sources_and_exclude_python_caches() {
    let root =
        AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();
    let package_directory = turbopath::AnchoredSystemPath::new("packages/app").unwrap();
    let dependency_directory = turbopath::AnchoredSystemPath::new("packages/lib").unwrap();
    let package = PackageTaskContext::new_for_test(
        PackageName::from("app"),
        &root,
        package_directory,
        PackageTaskContextKind::Package,
        None,
    );
    let dependency = PackageTaskContext::new_for_test_with_native_tasks(
        PackageName::from("lib"),
        &root,
        dependency_directory,
        PackageTaskContextKind::Package,
        None,
        None,
        Some(UvTaskContract::new(UvPackageKind::Package, "lib").into_scope_contract()),
    );
    let environment = toolchain::TaskIOEnvironment::default();
    let context = toolchain::TaskIOContext {
        task_args: None,
        environment: &environment,
    };
    let io = UvTaskContract::new(UvPackageKind::VirtualPackage, "app")
        .derived_task_io(
            &package,
            "check:mypy",
            "../..",
            &[dependency],
            true,
            &context,
        )
        .unwrap();

    assert!(
        io.input_globs
            .contains(&"../../packages/lib/**".to_string())
    );
    assert!(
        io.input_globs
            .contains(&"!../../packages/lib/**/.mypy_cache/**".to_string())
    );
    assert!(
        io.input_globs
            .contains(&"!../../packages/lib/**/node_modules/**".to_string())
    );
    assert!(io.input_globs.contains(&"!**/__pycache__/**".to_string()));
    assert!(io.input_globs.contains(&"!**/.pytest_cache/**".to_string()));
    assert!(io.input_globs.contains(&"!**/.ruff_cache/**".to_string()));

    let args = vec!["--fix".to_string()];
    let context = toolchain::TaskIOContext {
        task_args: Some(&args),
        environment: &environment,
    };
    let io = UvTaskContract::new(UvPackageKind::VirtualPackage, "app")
        .derived_task_io(&package, "check", "../..", &[], true, &context)
        .unwrap();
    assert_eq!(io.input_safety, toolchain::DerivedInputSafety::Untracked);
}

#[test]
fn uv_derived_io_fails_closed_on_unknown_dependency_source_inputs() {
    let root =
        AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();
    let package = PackageTaskContext::new_for_test(
        PackageName::from("app"),
        &root,
        turbopath::AnchoredSystemPath::new("apps/app").unwrap(),
        PackageTaskContextKind::Package,
        None,
    );
    let unknown_dependency = PackageTaskContext::new_for_test_with_native_tasks(
        PackageName::from("unclassified"),
        &root,
        turbopath::AnchoredSystemPath::new("packages/unclassified").unwrap(),
        PackageTaskContextKind::Package,
        None,
        None,
        Some(ScopeTaskContract::empty()),
    );
    let excluded_dependency = PackageTaskContext::new_for_test_with_native_tasks(
        PackageName::from("js-lib"),
        &root,
        turbopath::AnchoredSystemPath::new("packages/js-lib").unwrap(),
        PackageTaskContextKind::Package,
        None,
        None,
        Some(ScopeTaskContract::javascript()),
    );
    let environment = toolchain::TaskIOEnvironment::default();
    let context = toolchain::TaskIOContext {
        task_args: None,
        environment: &environment,
    };

    let unknown_io = UvTaskContract::new(UvPackageKind::VirtualPackage, "app")
        .derived_task_io(
            &package,
            "test",
            "../..",
            &[unknown_dependency],
            true,
            &context,
        )
        .unwrap();
    assert_eq!(
        unknown_io.input_safety,
        toolchain::DerivedInputSafety::Untracked
    );
    assert!(unknown_io.cache_reason.is_some());
    assert!(
        !unknown_io
            .input_globs
            .iter()
            .any(|glob| glob.contains("unclassified"))
    );

    let excluded_io = UvTaskContract::new(UvPackageKind::VirtualPackage, "app")
        .derived_task_io(
            &package,
            "test",
            "../..",
            &[excluded_dependency],
            true,
            &context,
        )
        .unwrap();
    assert_eq!(
        excluded_io.input_safety,
        toolchain::DerivedInputSafety::Tracked
    );
    assert!(
        !excluded_io
            .input_globs
            .iter()
            .any(|glob| glob.contains("js-lib"))
    );
}

#[test]
fn member_inputs_include_config_between_package_and_root() {
    let tmp = tempfile::tempdir().unwrap();
    let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
    let package_directory = turbopath::AnchoredSystemPath::new("packages/core").unwrap();
    let package = PackageTaskContext::new_for_test(
        PackageName::from("core"),
        &root,
        package_directory,
        PackageTaskContextKind::Package,
        None,
    );
    let environment = toolchain::TaskIOEnvironment::default();
    let context = toolchain::TaskIOContext {
        task_args: None,
        environment: &environment,
    };
    let write = |name: &str, contents: &str| {
        let file = root.join_components(&name.split('/').collect::<Vec<_>>());
        file.parent().unwrap().create_dir_all().unwrap();
        file.create_with_contents(contents).unwrap();
    };
    for path in ["pyproject.toml", "packages/core/pyproject.toml"] {
        write(path, "before\n");
    }
    let package_root = root.resolve(package_directory);
    for task in ["lint:ruff", "test", "check:mypy"] {
        let io = UvTaskContract::new(UvPackageKind::Package, "core")
            .derived_task_io(&package, task, "../..", &[], true, &context)
            .unwrap();
        let snapshot = || {
            let mut includes = Vec::<globwalk::ValidatedGlob>::new();
            let mut excludes = Vec::new();
            for glob in &io.input_globs {
                if let Some(exclude) = glob.strip_prefix('!') {
                    excludes.push(exclude.parse().unwrap());
                } else {
                    includes.push(glob.parse().unwrap());
                }
            }
            globwalk::globwalk(
                &package_root,
                &includes,
                &excludes,
                globwalk::WalkType::Files,
            )
            .unwrap()
            .into_iter()
            .map(|path| {
                let bytes = std::fs::read(path.as_std_path()).unwrap();
                (
                    turbopath::AnchoredSystemPathBuf::new(&root, &path)
                        .unwrap()
                        .to_unix()
                        .to_string(),
                    bytes,
                )
            })
            .collect::<std::collections::BTreeMap<_, _>>()
        };
        let baseline = snapshot();
        assert!(baseline.contains_key("pyproject.toml"));
        for path in INTERMEDIATE_CONFIG_FILES.map(|file| format!("packages/{file}")) {
            let path = path.as_str();
            write(path, "changed\n");
            assert_ne!(snapshot(), baseline, "{path} is a {task} input");
            std::fs::remove_file(
                root.join_components(&path.split('/').collect::<Vec<_>>())
                    .as_std_path(),
            )
            .unwrap();
            assert_eq!(snapshot(), baseline);
        }
        for path in ["packages/.python-version", "packages/mypy.ini"] {
            write(path, "ignored\n");
            assert_eq!(snapshot(), baseline, "{path} is not a {task} input");
            std::fs::remove_file(
                root.join_components(&path.split('/').collect::<Vec<_>>())
                    .as_std_path(),
            )
            .unwrap();
        }
        write("packages/other/ruff.toml", "sibling\n");
        assert_eq!(snapshot(), baseline, "sibling config is not a {task} input");
        std::fs::remove_file(
            root.join_components(&["packages", "other", "ruff.toml"])
                .as_std_path(),
        )
        .unwrap();
    }
}

#[test]
fn workspace_quality_inputs_follow_members_and_ignore_nested_caches() {
    let tmp = tempfile::tempdir().unwrap();
    let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
    let aggregate = PackageTaskContext::new_for_test(
        PackageName::from("acme"),
        &root,
        turbopath::AnchoredSystemPath::new("").unwrap(),
        PackageTaskContextKind::Aggregate,
        None,
    );
    let contract = UvTaskContract::workspace(
        "acme",
        vec!["packages/py-app".to_string(), "packages/py-lib".to_string()],
    );
    let environment = toolchain::TaskIOEnvironment::default();
    let io = contract
        .derived_task_io(
            &aggregate,
            "lint:ruff",
            "",
            &[],
            true,
            &toolchain::TaskIOContext {
                task_args: None,
                environment: &environment,
            },
        )
        .unwrap();
    assert_eq!(io.package_default_inputs, Some(false));
    let write = |name: &str, contents: &str| {
        let file = root.join_components(&name.split('/').collect::<Vec<_>>());
        file.parent().unwrap().create_dir_all().unwrap();
        file.create_with_contents(contents).unwrap();
    };
    for path in [
        "pyproject.toml",
        "packages/py-app/pyproject.toml",
        "packages/py-lib/pyproject.toml",
        "packages/py-app/src/py_app/__init__.py",
    ] {
        write(path, "before\n");
    }
    let snapshot = || {
        let mut includes = Vec::<globwalk::ValidatedGlob>::new();
        let mut excludes = Vec::new();
        for glob in &io.input_globs {
            if let Some(exclude) = glob.strip_prefix('!') {
                excludes.push(exclude.parse().unwrap());
            } else {
                includes.push(glob.parse().unwrap());
            }
        }
        globwalk::globwalk(&root, &includes, &excludes, globwalk::WalkType::Files)
            .unwrap()
            .into_iter()
            .map(|path| {
                let bytes = std::fs::read(path.as_std_path()).unwrap();
                (
                    turbopath::AnchoredSystemPathBuf::new(&root, &path)
                        .unwrap()
                        .to_unix()
                        .to_string(),
                    bytes,
                )
            })
            .collect::<std::collections::BTreeMap<_, _>>()
    };
    let baseline = snapshot();
    for path in [
        "pyproject.toml",
        "packages/py-app/pyproject.toml",
        "packages/py-lib/pyproject.toml",
        "packages/py-app/src/py_app/__init__.py",
    ] {
        assert!(baseline.contains_key(path), "missing {path}");
    }
    for path in [
        "packages/py-app/src/py_app/.pytest_cache/nested/cache-file",
        "packages/py-app/src/py_app/.ruff_cache/nested/cache-file",
        "packages/py-lib/.venv/cache-file",
        "unrelated.txt",
    ] {
        write(path, "cache or sibling\n");
        assert_eq!(snapshot(), baseline, "{path} is not a quality input");
    }
    for path in [
        "packages/py-app/src/py_app/__init__.py",
        "packages/py-lib/src/py_lib/__init__.py",
        "ruff.toml",
        "packages/ruff.toml",
        "packages/conftest.py",
    ] {
        write(path, "changed\n");
        assert_ne!(snapshot(), baseline, "{path} is a quality input");
        if let Some(previous) = baseline.get(path) {
            write(path, std::str::from_utf8(previous).unwrap());
        } else {
            std::fs::remove_file(
                root.join_components(&path.split('/').collect::<Vec<_>>())
                    .as_std_path(),
            )
            .unwrap();
        }
        assert_eq!(snapshot(), baseline);
    }
}

#[test]
fn test_pytest_inputs_follow_collection_scope() {
    let root =
        AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();
    let package = PackageTaskContext::new_for_test(
        PackageName::from("app"),
        &root,
        turbopath::AnchoredSystemPath::new("packages/app").unwrap(),
        PackageTaskContextKind::Package,
        None,
    );
    let dependency = PackageTaskContext::new_for_test_with_native_tasks(
        PackageName::from("lib"),
        &root,
        turbopath::AnchoredSystemPath::new("packages/lib").unwrap(),
        PackageTaskContextKind::Package,
        None,
        None,
        Some(UvTaskContract::new(UvPackageKind::Package, "lib").into_scope_contract()),
    );
    let environment = toolchain::TaskIOEnvironment::default();
    let context = toolchain::TaskIOContext {
        task_args: None,
        environment: &environment,
    };
    let member_io = UvTaskContract::new(UvPackageKind::VirtualPackage, "app")
        .derived_task_io(&package, "test", "../..", &[dependency], true, &context)
        .unwrap();
    assert_eq!(member_io.package_default_inputs, Some(true));
    assert!(
        member_io
            .input_globs
            .contains(&"../../packages/lib/**".to_string())
    );

    let workspace_io = UvTaskContract::workspace(
        "acme",
        vec!["packages/app".to_string(), "packages/lib".to_string()],
    )
    .derived_task_io(&package, "test", "", &[], true, &context)
    .unwrap();
    assert_eq!(workspace_io.package_default_inputs, Some(true));
    assert!(
        !workspace_io
            .input_globs
            .contains(&"packages/app/**".to_string())
    );

    let workspace_lint = UvTaskContract::workspace(
        "acme",
        vec!["packages/app".to_string(), "packages/lib".to_string()],
    )
    .derived_task_io(&package, "lint:ruff", "", &[], true, &context)
    .unwrap();
    assert_eq!(workspace_lint.package_default_inputs, Some(false));
    assert!(
        workspace_lint
            .input_globs
            .contains(&"packages/app/**".to_string())
    );
    assert!(
        workspace_lint
            .input_globs
            .contains(&"packages/lib/**".to_string())
    );
    assert!(
        workspace_lint
            .input_globs
            .contains(&"!packages/lib/**/node_modules/**".to_string())
    );
}

#[test]
fn test_python_watch_ignores_root_and_member_caches() {
    let root = AbsoluteSystemPathBuf::cwd().unwrap();
    let observation =
        uv_change_observation(&root, &["packages/app".to_string()], &ProbeEnv::default());
    let expected = ChangeObservation::new()
        .with_rediscovery_file_name(PYPROJECT_TOML)
        .with_resolution_file(UV_LOCK, RESOLUTION_DOMAIN.clone())
        .with_resolution_file(".python-version", RESOLUTION_DOMAIN.clone())
        .with_resolution_file("uv.toml", RESOLUTION_DOMAIN.clone())
        .with_ignore_prefix(".venv")
        .with_ignore_prefix("dist");
    let expected = ["", "packages/app"]
        .into_iter()
        .fold(expected, |observation, dir| {
            [
                ".ruff_cache",
                ".pytest_cache",
                ".mypy_cache",
                ".pyright",
                ".ty",
                "__pycache__",
            ]
            .into_iter()
            .fold(observation, |observation, cache| {
                observation.with_ignore_prefix(join_prefix(dir, cache))
            })
        });

    assert_eq!(observation, expected);
}

#[test]
fn test_prune_root_manifest() {
    let manifest = r#"
[project]
name = "root-project"
version = "0.1.0"
dependencies = ["py-app"]

[tool.turbo]
name = "acme"

[tool.uv.workspace]
members = ["packages/*"]
exclude = ["packages/skipped"]

[tool.uv.sources]
py-app = { workspace = true }
gone = { workspace = true }
local = { path = "packages/gone-dir" }
"#;
    let kept_names: HashSet<String> = ["py-app".to_string(), "root-project".to_string()].into();
    let pruned =
        prune_root_manifest(manifest, &["packages/py-app".to_string()], &kept_names).unwrap();
    assert!(pruned.contains(r#"members = ["packages/py-app"]"#));
    assert!(!pruned.contains("exclude"));
    assert!(pruned.contains("py-app = { workspace = true }"));
    assert!(!pruned.contains("gone"));
    assert!(!pruned.contains("local"));
    assert!(pruned.contains("name = \"root-project\""));
    assert!(pruned.contains("name = \"acme\""));
}

#[test]
fn test_prune_root_manifest_requires_workspace() {
    let error = prune_root_manifest("[project]\nname = \"x\"\n", &[], &HashSet::new()).unwrap_err();
    assert!(matches!(error, Error::NotAWorkspace));
}

#[test]
fn test_non_workspace_member_source_override_is_not_internal() {
    let member: PyProjectManifest = toml::from_str(
        r#"
[project]
name = "app"
version = "0.1.0"
dependencies = ["lib"]

[tool.uv.sources]
lib = { index = "pypi" }
"#,
    )
    .unwrap();
    let root: PyProjectManifest = toml::from_str(
        r#"
[project]
name = "root-project"
version = "0.1.0"

[tool.uv.workspace]
members = ["packages/*"]

[tool.uv.sources]
lib = { workspace = true }
"#,
    )
    .unwrap();
    assert_eq!(member.source_override("lib"), Some(false));
    assert_eq!(root.source_override("lib"), Some(true));
    assert_eq!(member.source_override("absent"), None);

    assert!(
        !member
            .source_override("lib")
            .or_else(|| root.source_override("lib"))
            .unwrap_or(false)
    );
    assert!(
        member
            .source_override("lib-root")
            .or_else(|| root.source_override("lib"))
            .unwrap_or(false)
    );
}

#[test]
fn test_prune_root_manifest_preserves_comments_and_formatting() {
    let manifest = r#"# Root project
[project]
name = "root-project"
version = "0.1.0"  # pinned
dependencies = ["py-app"]

[tool.turbo]
name = "acme"  # workspace aggregate

[tool.uv.workspace]
# expanded members
members = ["packages/*"]  # workspace globs
exclude = ["packages/skipped"]

[tool.uv.sources]
py-app = { workspace = true }
"#;
    let kept_names: HashSet<String> = ["py-app".to_string(), "root-project".to_string()].into();
    let pruned =
        prune_root_manifest(manifest, &["packages/py-app".to_string()], &kept_names).unwrap();
    assert_eq!(
        pruned,
        r#"# Root project
[project]
name = "root-project"
version = "0.1.0"  # pinned
dependencies = ["py-app"]

[tool.turbo]
name = "acme"  # workspace aggregate

[tool.uv.workspace]
# expanded members
members = ["packages/py-app"]  # workspace globs

[tool.uv.sources]
py-app = { workspace = true }
"#
    );
}

#[test]
fn test_prune_root_manifest_reports_invalid_toml_diagnostics() {
    let error = prune_root_manifest("[tool.uv.workspace]\nmembers = [\n", &[], &HashSet::new())
        .unwrap_err();
    assert!(matches!(error, Error::ManifestEdit(_)));
    let diagnostic = error.to_string();
    assert!(
        diagnostic.contains("failed to parse root pyproject.toml"),
        "{diagnostic}"
    );
    assert!(
        diagnostic.contains("TOML parse error at line"),
        "{diagnostic}"
    );
}

#[test]
fn test_prune_root_manifest_updates_inline_workspace_and_child_sources() {
    let manifest = r#"description = '''Say 'hello''''

[project]
name = "root-project"
version = "0.1.0"

[tool.uv]
workspace = { members = ["packages/app", "packages/gone"], exclude = ["packages/skipped"] }

[tool.uv.sources.gone]
workspace = true

[tool.uv.sources]
py-app = { workspace = true }
"#;
    let kept_names: HashSet<String> = ["py-app".to_string(), "root-project".to_string()].into();
    let pruned =
        prune_root_manifest(manifest, &["packages/py-app".to_string()], &kept_names).unwrap();
    assert!(pruned.contains("description = '''Say 'hello''''"));
    let parsed: toml::Table = pruned.parse().unwrap();
    assert_eq!(
        parsed["tool"]["uv"]["workspace"]["members"][0].as_str(),
        Some("packages/py-app")
    );
    assert!(parsed["tool"]["uv"]["workspace"].get("exclude").is_none());
    let sources = parsed["tool"]["uv"]["sources"].as_table().unwrap();
    assert_eq!(
        sources.keys().map(String::as_str).collect::<Vec<_>>(),
        vec!["py-app"]
    );
}

#[test]
fn test_prune_root_manifest_inserts_into_implicit_workspace_table() {
    let manifest = r#"[project]
name = "root-project"
version = "0.1.0"

[tool.uv.workspace.metadata]
kind = "workspace"
"#;
    let kept_names: HashSet<String> = ["py-app".to_string(), "root-project".to_string()].into();
    let pruned =
        prune_root_manifest(manifest, &["packages/py-app".to_string()], &kept_names).unwrap();
    let parsed: toml::Table = pruned.parse().unwrap();
    assert_eq!(
        parsed["tool"]["uv"]["workspace"]["members"][0].as_str(),
        Some("packages/py-app")
    );
    assert_eq!(
        parsed["tool"]["uv"]["workspace"]["metadata"]["kind"].as_str(),
        Some("workspace")
    );
}

#[test]
fn test_prune_root_manifest_nested_inline_tables() {
    let manifest = r#"[project]
name = "root-project"
version = "0.1.0"

[tool]
uv = { workspace = { members = ["packages/app", "packages/gone"], exclude = ["packages/skipped"] }, sources = { gone = { workspace = true }, py-app = { workspace = true } } }
"#;
    let kept_names: HashSet<String> = ["py-app".to_string(), "root-project".to_string()].into();
    let pruned =
        prune_root_manifest(manifest, &["packages/py-app".to_string()], &kept_names).unwrap();
    let parsed: toml::Table = pruned.parse().unwrap();
    assert_eq!(
        parsed["tool"]["uv"]["workspace"]["members"][0].as_str(),
        Some("packages/py-app")
    );
    assert!(parsed["tool"]["uv"]["workspace"].get("exclude").is_none());
    let sources = parsed["tool"]["uv"]["sources"].as_table().unwrap();
    assert_eq!(
        sources.keys().map(String::as_str).collect::<Vec<_>>(),
        vec!["py-app"]
    );
    assert_eq!(sources["py-app"]["workspace"].as_bool(), Some(true));
}

#[test]
fn test_prune_root_manifest_multiline_inline_tables() {
    let manifest = r#"[tool]
uv = {
  workspace = {
    members = ["packages/app", "packages/gone"],
    exclude = ["packages/skipped"],
  },
  sources = {
    gone = { workspace = true },
    py-app = { workspace = true },
  },
}
"#;
    let kept_names: HashSet<String> = ["py-app".to_string(), "root-project".to_string()].into();
    let pruned = prune_root_manifest(manifest, &["packages/app".to_string()], &kept_names).unwrap();
    let parsed: toml::Table = pruned.parse().unwrap();
    assert_eq!(
        parsed["tool"]["uv"]["workspace"]["members"][0].as_str(),
        Some("packages/app")
    );
    assert!(parsed["tool"]["uv"]["workspace"].get("exclude").is_none());
    let sources = parsed["tool"]["uv"]["sources"].as_table().unwrap();
    assert_eq!(
        sources.keys().map(String::as_str).collect::<Vec<_>>(),
        vec!["py-app"]
    );
}
