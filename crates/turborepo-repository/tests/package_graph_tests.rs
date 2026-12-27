// Test code: helpers outside `#[test]` functions unwrap and expect as the tests
// do.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::disallowed_macros,
    clippy::disallowed_methods
)]

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use turbopath::{AbsoluteSystemPath, AnchoredSystemPath, AnchoredSystemPathBuf};
use turborepo_javascript::{JavaScriptLockfileChanges, JavaScriptLockfileSnapshots};
use turborepo_lockfiles::Lockfile;
use turborepo_repository::{
    external_resolution::*, package_graph::*, package_json::*, package_manager::*,
};

mod test {
    use std::{collections::BTreeMap, fs, path::Path, process::Command};

    use serde_json::json;
    use turbopath::AbsoluteSystemPathBuf;
    use turborepo_repository::{
        change_mapper::{
            AllPackageChangeReason, ChangeMapper, ChangedResolutionFile,
            GlobalDepsPackageChangeMapper, LockfileContents, PackageChanges,
        },
        repo_files::RepoFiles,
        test_support::StaticPackageDiscovery,
    };
    use turborepo_spanned::Spanned;

    use super::*;

    #[test]
    fn package_json_scope_is_independent_of_toolchain_provenance() {
        let custom_toolchain = turborepo_repository::toolchain::ToolchainId::new("custom");
        let package_json_contract =
            turborepo_repository::task_contracts::ScopeTaskContract::empty()
                .with_package_json_scope();
        let custom_view = PackageGraphNodeView::new_for_test(
            PackageGraphNodeKind::Package,
            Some(&custom_toolchain),
            Some(&package_json_contract),
        );
        assert!(custom_view.task_contract().is_some_and(
            turborepo_repository::task_contracts::ScopeTaskContract::is_package_json_scope
        ));

        let native_contract = turborepo_repository::task_contracts::ScopeTaskContract::empty();
        let javascript_view = PackageGraphNodeView::new_for_test(
            PackageGraphNodeKind::Package,
            Some(&turborepo_repository::toolchain::ToolchainId::JAVASCRIPT),
            Some(&native_contract),
        );
        assert!(!javascript_view.task_contract().is_some_and(
            turborepo_repository::task_contracts::ScopeTaskContract::is_package_json_scope
        ));
    }

    fn repo_root() -> std::path::PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(Path::parent)
            .expect("crate is under <repo>/crates")
            .to_owned()
    }

    fn copy_dir_all(from: &Path, to: &Path) {
        fs::create_dir_all(to).unwrap();
        for entry in fs::read_dir(from).unwrap() {
            let entry = entry.unwrap();
            let file_type = entry.file_type().unwrap();
            let dest = to.join(entry.file_name());
            if file_type.is_dir() {
                copy_dir_all(&entry.path(), &dest);
            } else {
                fs::copy(entry.path(), dest).unwrap();
            }
        }
    }

    fn apply_patch(dir: &Path, target: &str, patch_file: &str) {
        let patch = fs::read_to_string(dir.join(patch_file))
            .unwrap()
            .lines()
            .map(|line| {
                line.strip_prefix("+++ ")
                    .map_or_else(|| line.to_string(), |_| format!("+++ {target}"))
            })
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        let rewritten = tempfile::NamedTempFile::new().unwrap();
        fs::write(rewritten.path(), patch).unwrap();
        let status = Command::new("git")
            .args(["apply", "--unsafe-paths"])
            .arg(rewritten.path())
            .current_dir(dir)
            .stdout(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "git apply {patch_file} failed");
    }

    fn setup_lockfile_aware_fixture(dir: &Path, pm_name: &str) {
        let root = repo_root();
        copy_dir_all(
            &root.join("turborepo-tests/integration/fixtures/lockfile_aware_caching"),
            dir,
        );
        copy_dir_all(
            &root.join(format!(
                "turborepo-tests/integration/fixtures/lockfile_aware_caching_overlays/{pm_name}"
            )),
            dir,
        );
    }

    fn build_lockfile_aware_graph(
        root: &AbsoluteSystemPath,
        package_manager: JsPackageManager,
    ) -> PackageGraph {
        let root_package_json = PackageJson::load(&root.join_component("package.json")).unwrap();
        let builder = turborepo_javascript::graph_builder(root, root_package_json)
            .with_package_manager(package_manager)
            .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
            .with_package_jsons(Some(HashMap::from([
                (
                    root.join_components(&["apps", "a", "package.json"]),
                    PackageJson::load(&root.join_components(&["apps", "a", "package.json"]))
                        .unwrap(),
                ),
                (
                    root.join_components(&["apps", "b", "package.json"]),
                    PackageJson::load(&root.join_components(&["apps", "b", "package.json"]))
                        .unwrap(),
                ),
            ])));

        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(builder.build())
            .unwrap()
    }

    #[test]
    fn lockfile_changes_are_scoped_by_package_manager() {
        let cases = [
            (
                JsPackageManager::npm(),
                "npm",
                "package-lock.json",
                "package-lock.patch",
                "turbo-bump.patch",
            ),
            (
                JsPackageManager::yarn(),
                "yarn",
                "yarn.lock",
                "yarn-lock.patch",
                "turbo-bump.patch",
            ),
            (
                JsPackageManager::pnpm(),
                "pnpm",
                "pnpm-lock.yaml",
                "pnpm-lock.patch",
                "turbo-bump.patch",
            ),
            (
                JsPackageManager::berry(),
                "berry",
                "yarn.lock",
                "yarn-lock.patch",
                "turbo-bump.patch",
            ),
            (
                JsPackageManager::bun(),
                "bun",
                "bun.lock",
                "bun-lock.patch",
                "turbo-bump.patch",
            ),
            (
                JsPackageManager::vlt(),
                "vlt",
                "vlt-lock.json",
                "vlt-lock.patch",
                "turbo-bump.patch",
            ),
        ];

        for (package_manager, pm_name, lockfile, dep_patch, root_patch) in cases {
            let tempdir = tempfile::tempdir().unwrap();
            setup_lockfile_aware_fixture(tempdir.path(), pm_name);
            let root = AbsoluteSystemPathBuf::try_from(tempdir.path()).unwrap();
            let root_package_json =
                PackageJson::load(&root.join_component("package.json")).unwrap();

            let previous_contents = fs::read(tempdir.path().join(lockfile)).unwrap();
            let previous = package_manager
                .read_lockfile(&root, &root_package_json, &RepoFiles::new())
                .unwrap();

            apply_patch(tempdir.path(), lockfile, dep_patch);
            let mut dep_graph = build_lockfile_aware_graph(&root, package_manager);
            let javascript = dep_graph.javascript();
            assert_eq!(javascript.package_manager(), Some(&package_manager));
            assert_eq!(javascript.root_package_json(), Some(&root_package_json));
            assert!(
                javascript.lockfile().is_some(),
                "{pm_name}: the graph keeps the lockfile it resolved from"
            );
            let mut dep_changed = dep_graph
                .changed_packages_from_lockfile(previous.as_ref())
                .unwrap();
            dep_changed.sort_by(|a, b| a.package.name.cmp(&b.package.name));

            assert_eq!(
                dep_changed
                    .iter()
                    .map(|change| change.package.name.clone())
                    .collect::<Vec<_>>(),
                vec![PackageName::from("b")],
                "{pm_name}: dependency lockfile change should only affect b"
            );

            {
                let detector =
                    GlobalDepsPackageChangeMapper::new(&dep_graph, std::iter::empty::<&str>())
                        .unwrap();
                let mapper = ChangeMapper::new(&dep_graph, Vec::new(), detector);
                assert_eq!(
                    mapper
                        .changed_packages(
                            HashSet::new(),
                            LockfileContents::Changed(vec![ChangedResolutionFile {
                                path: AnchoredSystemPathBuf::try_from("package-lock.json").unwrap(),
                                previous_contents: b"invalid lockfile".to_vec(),
                            }]),
                        )
                        .unwrap(),
                    PackageChanges::All(AllPackageChangeReason::LockfileChangeDetectionFailed)
                );
            }

            let changed = PackageName::from("b");
            assert_eq!(
                dep_graph
                    .changed_packages_from_lockfile(previous.as_ref())
                    .unwrap()
                    .into_iter()
                    .map(|change| change.package.name)
                    .collect::<Vec<_>>(),
                vec![changed]
            );

            dep_graph.remove_external_resolution_for_test();
            let detector =
                GlobalDepsPackageChangeMapper::new(&dep_graph, std::iter::empty::<&str>()).unwrap();
            let mapper = ChangeMapper::new(&dep_graph, Vec::new(), detector);
            assert_eq!(
                mapper
                    .changed_packages(
                        HashSet::new(),
                        LockfileContents::Changed(vec![ChangedResolutionFile {
                            path: AnchoredSystemPathBuf::try_from(lockfile).unwrap(),
                            previous_contents,
                        }]),
                    )
                    .unwrap(),
                PackageChanges::All(AllPackageChangeReason::LockfileChangeDetectionFailed)
            );

            let previous_dep = package_manager
                .read_lockfile(&root, &root_package_json, &RepoFiles::new())
                .unwrap();
            apply_patch(tempdir.path(), lockfile, root_patch);
            let root_graph = build_lockfile_aware_graph(&root, package_manager);
            let mut root_changed = root_graph
                .changed_packages_from_lockfile(previous_dep.as_ref())
                .unwrap();
            root_changed.sort_by(|a, b| a.package.name.cmp(&b.package.name));

            let root_changed_names = root_changed
                .iter()
                .map(|change| change.package.name.clone())
                .collect::<HashSet<_>>();
            assert!(
                root_changed_names.contains(&PackageName::Root)
                    && root_changed_names.contains(&PackageName::from("a"))
                    && root_changed_names.contains(&PackageName::from("b")),
                "{pm_name}: root lockfile change should affect all workspaces: \
                 {root_changed_names:?}"
            );
        }
    }

    /// A pnpm lockfile declares each workspace's external versions. The
    /// JavaScript resolution comparator compares a changed lockfile against the
    /// graph's own resolution: membership and internal edges come from the
    /// manifests, a bumped external version selects only the workspace whose
    /// closure moved, and an unchanged lockfile selects nothing.
    #[tokio::test]
    async fn javascript_lockfile_change_is_scoped_to_its_affected_workspaces() {
        let tempdir = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tempdir.path()).unwrap();
        let manifest = |name: &str, dependencies: serde_json::Value| {
            PackageJson::from_value(serde_json::json!({
                "name": name,
                "version": "0.0.0",
                "dependencies": dependencies,
            }))
            .unwrap()
        };
        fs::write(
            tempdir.path().join("package.json"),
            r#"{"name":"root","private":true,"packageManager":"pnpm@9.15.0"}"#,
        )
        .unwrap();
        fs::write(
            tempdir.path().join("pnpm-workspace.yaml"),
            "packages:\n  - packages/*\n",
        )
        .unwrap();
        let lockfile = |picocolors: &str| {
            format!(
                r#"lockfileVersion: '9.0'

importers:

  .: {{}}

  packages/app:
    dependencies:
      is-number:
        specifier: ^7.0.0
        version: 7.0.0
      shared:
        specifier: workspace:*
        version: link:../shared

  packages/shared:
    dependencies:
      picocolors:
        specifier: ^1.0.0
        version: {picocolors}

packages:

  is-number@7.0.0:
    resolution: {{integrity: sha512-is-number}}

  picocolors@{picocolors}:
    resolution: {{integrity: sha512-picocolors}}

snapshots:

  is-number@7.0.0: {{}}

  picocolors@{picocolors}: {{}}
"#
            )
        };
        let lockfile_path = root.join_component("pnpm-lock.yaml");
        lockfile_path
            .create_with_contents(lockfile("1.0.0"))
            .unwrap();
        let previous_contents = fs::read(lockfile_path.as_std_path()).unwrap();
        lockfile_path
            .create_with_contents(lockfile("1.0.1"))
            .unwrap();

        let graph = turborepo_javascript::graph_builder(
            &root,
            PackageJson::load(&root.join_component("package.json")).unwrap(),
        )
        .with_package_manager(JsPackageManager::pnpm9())
        .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
        .with_package_jsons(Some(HashMap::from([
            (
                root.join_components(&["packages", "app", "package.json"]),
                manifest(
                    "app",
                    serde_json::json!({ "shared": "workspace:*", "is-number": "^7.0.0" }),
                ),
            ),
            (
                root.join_components(&["packages", "shared", "package.json"]),
                manifest("shared", serde_json::json!({ "picocolors": "^1.0.0" })),
            ),
        ])))
        .build()
        .await
        .unwrap();

        let mut members = graph
            .package_task_contexts()
            .map(|context| context.package().as_str().to_string())
            .collect::<Vec<_>>();
        members.sort();
        assert_eq!(members, ["//", "app", "shared"]);
        assert!(
            graph
                .immediate_dependencies(&PackageNode::Workspace(PackageName::from("app")))
                .unwrap()
                .contains(&PackageNode::Workspace(PackageName::from("shared"))),
            "app's workspace dependency on shared stays an internal edge"
        );
        assert!(
            graph
                .resolution_diffs()
                .iter()
                .any(|diff| diff.resolution_file() == "pnpm-lock.yaml"),
            "the JavaScript lockfile is compared by JavaScript's own comparator"
        );

        let path = AnchoredSystemPathBuf::try_from("pnpm-lock.yaml").unwrap();
        let unchanged = graph
            .changed_packages_from_lockfile_contents(
                &path,
                &fs::read(lockfile_path.as_std_path()).unwrap(),
            )
            .unwrap();
        assert!(
            unchanged.is_empty(),
            "an unchanged lockfile selects nothing: {unchanged:?}"
        );

        let changed = graph
            .changed_packages_from_lockfile_contents(&path, &previous_contents)
            .unwrap();
        assert_eq!(
            changed
                .iter()
                .map(|change| change.package.name.clone())
                .collect::<Vec<_>>(),
            [PackageName::from("shared")],
            "only the workspace whose external version moved is selected"
        );
        assert_eq!(
            changed[0]
                .added
                .iter()
                .map(|package| package.version.as_str())
                .collect::<Vec<_>>(),
            ["1.0.1"]
        );
        assert_eq!(
            changed[0]
                .removed
                .iter()
                .map(|package| package.version.as_str())
                .collect::<Vec<_>>(),
            ["1.0.0"]
        );
    }

    /// A hoisted optional peer installed for one workspace can still be loaded
    /// at runtime by another workspace whose dependency declares it as an
    /// optional peer. Changing that peer must invalidate the consuming
    /// workspace, not only the one that installed it directly.
    #[tokio::test]
    async fn npm_hoisted_optional_peer_change_invalidates_consuming_workspace() {
        let tempdir = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tempdir.path()).unwrap();
        fs::write(
            tempdir.path().join("package.json"),
            r#"{"name":"root","private":true,"packageManager":"npm@10.5.0","workspaces":["packages/*"]}"#,
        )
        .unwrap();
        let lockfile = |encoding: &str| {
            serde_json::json!({
                "name": "root",
                "lockfileVersion": 3,
                "requires": true,
                "packages": {
                    "": {"name": "root", "workspaces": ["packages/*"]},
                    "packages/consumer": {
                        "name": "consumer",
                        "dependencies": {"node-fetch": "2.7.0"}
                    },
                    "packages/provider": {
                        "name": "provider",
                        "dependencies": {"encoding": encoding}
                    },
                    "packages/unrelated": {
                        "name": "unrelated",
                        "dependencies": {"bar": "1.0.0"}
                    },
                    "node_modules/node-fetch": {
                        "version": "2.7.0",
                        "peerDependencies": {"encoding": "^0.1.0"},
                        "peerDependenciesMeta": {"encoding": {"optional": true}}
                    },
                    "node_modules/encoding": {"version": encoding},
                    "node_modules/bar": {"version": "1.0.0"}
                }
            })
            .to_string()
        };
        let lockfile_path = root.join_component("package-lock.json");
        lockfile_path
            .create_with_contents(lockfile("0.1.13"))
            .unwrap();
        let previous_contents = fs::read(lockfile_path.as_std_path()).unwrap();
        lockfile_path
            .create_with_contents(lockfile("0.1.14"))
            .unwrap();

        let manifest = |name: &str, dependencies: serde_json::Value| {
            PackageJson::from_value(serde_json::json!({
                "name": name,
                "version": "0.0.0",
                "dependencies": dependencies,
            }))
            .unwrap()
        };
        let graph = turborepo_javascript::graph_builder(
            &root,
            PackageJson::load(&root.join_component("package.json")).unwrap(),
        )
        .with_package_manager(JsPackageManager::npm())
        .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
        .with_package_jsons(Some(HashMap::from([
            (
                root.join_components(&["packages", "consumer", "package.json"]),
                manifest("consumer", serde_json::json!({"node-fetch": "2.7.0"})),
            ),
            (
                root.join_components(&["packages", "provider", "package.json"]),
                manifest("provider", serde_json::json!({"encoding": "^0.1.0"})),
            ),
            (
                root.join_components(&["packages", "unrelated", "package.json"]),
                manifest("unrelated", serde_json::json!({"bar": "1.0.0"})),
            ),
        ])))
        .build()
        .await
        .unwrap();

        let path = AnchoredSystemPathBuf::try_from("package-lock.json").unwrap();
        let unchanged = graph
            .changed_packages_from_lockfile_contents(
                &path,
                &fs::read(lockfile_path.as_std_path()).unwrap(),
            )
            .unwrap();
        assert!(
            unchanged.is_empty(),
            "an unchanged lockfile selects nothing: {unchanged:?}"
        );

        let changed = graph
            .changed_packages_from_lockfile_contents(&path, &previous_contents)
            .unwrap();
        let mut names = changed
            .iter()
            .map(|change| change.package.name.as_str().to_string())
            .collect::<Vec<_>>();
        names.sort();
        assert_eq!(
            names,
            ["consumer", "provider"],
            "the hoisted optional peer change must select its consuming app"
        );
    }

    fn pnpm_v9_lockfile(patch: Option<(&str, &str)>) -> String {
        let suffix = |name: &str| match patch {
            Some((patched, hash)) if patched == name => format!("(patch_hash={hash})"),
            _ => String::new(),
        };
        let patched_dependencies = patch.map_or_else(String::new, |(name, hash)| {
            let version = if name == "function-bind" {
                "1.1.1"
            } else {
                "1.0.0"
            };
            format!("patchedDependencies:\n  {name}@{version}: {hash}\n\n")
        });
        let function_bind = suffix("function-bind");
        let inner = suffix("inner");
        format!(
            r#"lockfileVersion: '9.0'

settings:
  autoInstallPeers: true
  excludeLinksFromLockfile: false

{patched_dependencies}importers:

  .: {{}}

  apps/a:
    dependencies:
      has-symbols:
        specifier: ^1.0.3
        version: 1.0.3

  apps/b:
    dependencies:
      function-bind:
        specifier: ^1.1.1
        version: 1.1.1{function_bind}

packages:

  function-bind@1.1.1:
    resolution: {{integrity: sha512-function-bind}}

  has-symbols@1.0.3:
    resolution: {{integrity: sha512-has-symbols}}

  inner@1.0.0:
    resolution: {{integrity: sha512-inner}}

snapshots:

  function-bind@1.1.1{function_bind}: {{}}

  has-symbols@1.0.3:
    dependencies:
      inner: 1.0.0{inner}

  inner@1.0.0{inner}: {{}}
"#
        )
    }

    #[test]
    fn pnpm_v9_patched_dependencies_only_affect_consumers() {
        // (patch, expected changed workspaces): a direct patch affects only
        // its direct consumer, a transitive patch affects only the workspace
        // that reaches it, and editing a patch keeps the same scope.
        let cases = [
            (None, Some(("function-bind", "aaaa")), vec!["b"]),
            (None, Some(("inner", "aaaa")), vec!["a"]),
            (Some(("function-bind", "aaaa")), None, vec!["b"]),
            (
                Some(("function-bind", "aaaa")),
                Some(("function-bind", "bbbb")),
                vec!["b"],
            ),
        ];

        for (before, after, expected) in cases {
            let tempdir = tempfile::tempdir().unwrap();
            setup_lockfile_aware_fixture(tempdir.path(), "pnpm");
            fs::write(
                tempdir.path().join("package.json"),
                r#"{"name": "monorepo", "packageManager": "pnpm@9.15.0"}"#,
            )
            .unwrap();
            let root = AbsoluteSystemPathBuf::try_from(tempdir.path()).unwrap();
            let root_package_json =
                PackageJson::load(&root.join_component("package.json")).unwrap();

            fs::write(
                tempdir.path().join("pnpm-lock.yaml"),
                pnpm_v9_lockfile(before),
            )
            .unwrap();
            let previous = JsPackageManager::pnpm9()
                .read_lockfile(&root, &root_package_json, &RepoFiles::new())
                .unwrap();

            fs::write(
                tempdir.path().join("pnpm-lock.yaml"),
                pnpm_v9_lockfile(after),
            )
            .unwrap();
            let graph = build_lockfile_aware_graph(&root, JsPackageManager::pnpm9());
            assert!(
                !graph
                    .javascript()
                    .lockfile()
                    .unwrap()
                    .global_change(previous.as_ref()),
                "{before:?} -> {after:?}: patch changes must not be global"
            );
            let mut changed = graph
                .changed_packages_from_lockfile(previous.as_ref())
                .unwrap()
                .into_iter()
                .map(|change| change.package.name)
                .collect::<Vec<_>>();
            changed.sort();

            assert_eq!(
                changed,
                expected
                    .into_iter()
                    .map(PackageName::from)
                    .collect::<Vec<_>>(),
                "{before:?} -> {after:?}"
            );
        }
    }

    // `overrides` is the lockfile's override map. `function_bind` and `inner`
    // are the versions pnpm resolved after applying it.
    fn pnpm_v9_lockfile_with_overrides(
        overrides: &[(&str, &str)],
        function_bind: &str,
        inner: &str,
    ) -> String {
        let overrides = if overrides.is_empty() {
            String::new()
        } else {
            let entries = overrides
                .iter()
                .map(|(selector, version)| format!("  {selector}: {version}\n"))
                .collect::<String>();
            format!("overrides:\n{entries}\n")
        };
        let function_bind_specifier = if function_bind == "1.1.1" {
            "^1.1.1"
        } else {
            function_bind
        };
        format!(
            r#"lockfileVersion: '9.0'

settings:
  autoInstallPeers: true
  excludeLinksFromLockfile: false

{overrides}importers:

  .: {{}}

  apps/a:
    dependencies:
      has-symbols:
        specifier: ^1.0.3
        version: 1.0.3

  apps/b:
    dependencies:
      function-bind:
        specifier: {function_bind_specifier}
        version: {function_bind}

packages:

  function-bind@{function_bind}:
    resolution: {{integrity: sha512-function-bind}}

  has-symbols@1.0.3:
    resolution: {{integrity: sha512-has-symbols}}

  inner@{inner}:
    resolution: {{integrity: sha512-inner}}

snapshots:

  function-bind@{function_bind}: {{}}

  has-symbols@1.0.3:
    dependencies:
      inner: {inner}

  inner@{inner}: {{}}
"#
        )
    }

    #[test]
    fn pnpm_v9_overrides_only_affect_consumers() {
        let base = pnpm_v9_lockfile_with_overrides(&[], "1.1.1", "1.0.0");
        // (lockfile after the override change, expected changed workspaces): a
        // scoped override of a direct dependency affects only that workspace,
        // an override of a transitive dependency affects only the workspace
        // that reaches it, and an override that changes no resolution affects
        // nothing.
        let cases = [
            (
                pnpm_v9_lockfile_with_overrides(&[("b>function-bind", "1.1.2")], "1.1.2", "1.0.0"),
                vec!["b"],
            ),
            (
                pnpm_v9_lockfile_with_overrides(&[("inner", "1.0.1")], "1.1.1", "1.0.1"),
                vec!["a"],
            ),
            (
                pnpm_v9_lockfile_with_overrides(&[("left-pad", "1.3.0")], "1.1.1", "1.0.0"),
                vec![],
            ),
        ];

        for (after, expected) in cases {
            assert_eq!(
                pnpm_v9_changed_packages(&base, &after),
                expected
                    .into_iter()
                    .map(PackageName::from)
                    .collect::<Vec<_>>(),
                "{after}"
            );
        }
    }

    #[test]
    fn pnpm_v9_override_rewritten_range_specifier_affects_consumer() {
        let lockfile = |override_value: &str, version: &str, inner: &str| {
            format!(
                r#"lockfileVersion: '9.0'

settings:
  autoInstallPeers: true
  excludeLinksFromLockfile: false

overrides:
  has-symbols@>=1 <1.2.0: {override_value}

importers:

  .: {{}}

  apps/a:
    dependencies:
      has-symbols:
        specifier: {override_value}
        version: {version}

  apps/b:
    dependencies:
      function-bind:
        specifier: ^1.1.1
        version: 1.1.1

packages:

  function-bind@1.1.1:
    resolution: {{integrity: sha512-function-bind}}

  has-symbols@{version}:
    resolution: {{integrity: sha512-has-symbols}}

  inner@{inner}:
    resolution: {{integrity: sha512-inner}}

snapshots:

  function-bind@1.1.1: {{}}

  has-symbols@{version}:
    dependencies:
      inner: {inner}

  inner@{inner}: {{}}
"#
            )
        };
        let expected = vec![PackageName::from("a")];
        assert_eq!(
            pnpm_v9_changed_packages(
                &lockfile("^1.2.0", "1.2.0", "1.0.0"),
                &lockfile("^1.2.0", "1.2.0", "1.0.1")
            ),
            expected
        );
        assert_eq!(
            pnpm_v9_changed_packages(
                &lockfile("^1.2.0", "1.2.0", "1.0.0"),
                &lockfile("^1.2.1", "1.2.1", "1.0.0")
            ),
            expected
        );
    }

    // The workspaces `changed_packages_from_lockfile` reports, sorted, when the
    // lockfile_aware_caching fixture's pnpm v9 lockfile changes from `before`
    // to `after`.
    fn pnpm_v9_changed_packages(before: &str, after: &str) -> Vec<PackageName> {
        let tempdir = tempfile::tempdir().unwrap();
        setup_lockfile_aware_fixture(tempdir.path(), "pnpm");
        fs::write(
            tempdir.path().join("package.json"),
            r#"{"name": "monorepo", "packageManager": "pnpm@9.15.0"}"#,
        )
        .unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tempdir.path()).unwrap();
        let root_package_json = PackageJson::load(&root.join_component("package.json")).unwrap();

        fs::write(tempdir.path().join("pnpm-lock.yaml"), before).unwrap();
        let previous = JsPackageManager::pnpm9()
            .read_lockfile(&root, &root_package_json, &RepoFiles::new())
            .unwrap();

        fs::write(tempdir.path().join("pnpm-lock.yaml"), after).unwrap();
        let graph = build_lockfile_aware_graph(&root, JsPackageManager::pnpm9());
        assert!(
            !graph
                .javascript()
                .lockfile()
                .unwrap()
                .global_change(previous.as_ref()),
            "override changes must not be global:\n{after}"
        );
        let names = |changes: Vec<ExternalDependencyChange>| {
            let mut names = changes
                .into_iter()
                .map(|change| change.package.name)
                .collect::<Vec<_>>();
            names.sort();
            names
        };
        let changed = names(
            graph
                .changed_packages_from_lockfile(previous.as_ref())
                .unwrap(),
        );
        // Comparing two refs' lockfiles directly must agree with comparing
        // against the checkout.
        let between_refs = names(
            graph
                .changed_packages_from_lockfile_snapshots(
                    AnchoredSystemPath::new("pnpm-lock.yaml").unwrap(),
                    before.as_bytes(),
                    after.as_bytes(),
                    &RepoFiles::new(),
                    |path| fs::read(path.as_std_path()).ok(),
                )
                .unwrap(),
        );
        assert_eq!(between_refs, changed, "comparing refs:\n{after}");
        changed
    }

    // `a` reaches both `inner@1.0.0` and `inner@2.0.0` no matter which one
    // `mid` gets, so moving `mid` between them leaves `a`'s package set as is.
    // `b` reaches `inner` but not `mid`. `root` is the root importer's entry
    // and `mid_dependency` is `mid`'s single dependency line.
    fn pnpm_v9_lockfile_with_installed_override(
        overrides: &str,
        root: &str,
        mid_dependency: &str,
    ) -> String {
        format!(
            r#"lockfileVersion: '9.0'

settings:
  autoInstallPeers: true
  excludeLinksFromLockfile: false

{overrides}importers:

  .:{root}

  apps/a:
    dependencies:
      has-symbols:
        specifier: ^1.0.3
        version: 1.0.3

  apps/b:
    dependencies:
      function-bind:
        specifier: ^1.1.1
        version: 1.1.1

packages:

  function-bind@1.1.1:
    resolution: {{integrity: sha512-function-bind}}

  has-symbols@1.0.3:
    resolution: {{integrity: sha512-has-symbols}}

  inner@1.0.0:
    resolution: {{integrity: sha512-inner-1}}

  inner@2.0.0:
    resolution: {{integrity: sha512-inner-2}}

  mid@1.0.0:
    resolution: {{integrity: sha512-mid}}

  other@1.0.0:
    resolution: {{integrity: sha512-other}}

snapshots:

  function-bind@1.1.1:
    dependencies:
      inner: 1.0.0

  has-symbols@1.0.3:
    dependencies:
      inner: 1.0.0
      mid: 1.0.0
      other: 1.0.0

  inner@1.0.0: {{}}

  inner@2.0.0: {{}}

  mid@1.0.0:
    dependencies:
      {mid_dependency}

  other@1.0.0:
    dependencies:
      inner: 2.0.0
"#
        )
    }

    #[test]
    fn pnpm_v9_override_to_installed_version_affects_consumers() {
        let lockfile = pnpm_v9_lockfile_with_installed_override;
        let no_root = " {}";
        let root_with_has_symbols = "\n    devDependencies:\n      has-symbols:\n        \
                                     specifier: ^1.0.3\n        version: 1.0.3";
        // (lockfile before, lockfile after the override change, expected
        // changed workspaces): a scoped override that rewires `mid` to an
        // installed `inner` affects the workspace that reaches `mid`, also
        // when the root reaches it or the override is an `npm:` alias, and an
        // unscoped override affects every workspace that reaches its target.
        let cases = [
            (
                lockfile("", no_root, "inner: 1.0.0"),
                lockfile(
                    "overrides:\n  mid>inner: 2.0.0\n\n",
                    no_root,
                    "inner: 2.0.0",
                ),
                vec!["a"],
            ),
            (
                lockfile("", root_with_has_symbols, "inner: 1.0.0"),
                lockfile(
                    "overrides:\n  mid>inner: 2.0.0\n\n",
                    root_with_has_symbols,
                    "inner: 2.0.0",
                ),
                vec!["a"],
            ),
            (
                lockfile(
                    "overrides:\n  mid>alias: npm:inner@1.0.0\n\n",
                    no_root,
                    "alias: inner@1.0.0",
                ),
                lockfile(
                    "overrides:\n  mid>alias: npm:inner@2.0.0\n\n",
                    no_root,
                    "alias: inner@2.0.0",
                ),
                vec!["a"],
            ),
            (
                lockfile("", no_root, "inner: 1.0.0"),
                lockfile(
                    "overrides:\n  '@scope/x@^1>mid@>=1': 1.0.0\n  function-bind@^1: 1.1.1\n\n",
                    no_root,
                    "inner: 1.0.0",
                ),
                vec!["b"],
            ),
        ];
        for (before, after, expected) in cases {
            let expected = expected
                .into_iter()
                .map(PackageName::from)
                .collect::<Vec<_>>();
            assert_eq!(
                pnpm_v9_changed_packages(&before, &after),
                expected,
                "{after}"
            );
            assert_eq!(
                pnpm_v9_changed_packages(&after, &before),
                expected,
                "{after}"
            );
        }
    }

    #[tokio::test]
    async fn test_single_package_is_depends_on_root() {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();
        let pkg_graph = turborepo_javascript::graph_builder(
            &root,
            PackageJson {
                name: Some(Spanned::new("my-package".to_owned())),
                ..Default::default()
            },
        )
        .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
        .with_single_package_mode(true)
        .build()
        .await
        .unwrap();

        let closure =
            pkg_graph.transitive_closure(Some(&PackageNode::Workspace(PackageName::Root)));
        assert!(closure.contains(&PackageNode::Root));
        let result = pkg_graph.validate();
        assert!(result.is_ok(), "expected ok {result:?}");
    }

    #[tokio::test]
    async fn test_internal_dependencies_get_split_out() {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();
        let pkg_graph = turborepo_javascript::graph_builder(
            &root,
            PackageJson::from_value(
                json!({ "name": "root", "dependencies": { "a": "workspace:*"} }),
            )
            .unwrap(),
        )
        .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
        .with_package_jsons(Some({
            let mut map = HashMap::new();
            map.insert(
                root.join_components(&["package_a", "package.json"]),
                PackageJson::from_value(json!({
                    "name": "a",
                    "dependencies": {
                        "b": "workspace:*"
                    }
                }))
                .unwrap(),
            );
            map.insert(
                root.join_components(&["package_b", "package.json"]),
                PackageJson::from_value(json!({
                    "name": "b",
                    "dependencies": {
                        "c": "1.2.3",
                    }
                }))
                .unwrap(),
            );
            map
        }))
        .build()
        .await
        .unwrap();

        assert!(pkg_graph.validate().is_ok());
        let closure = pkg_graph.transitive_closure(Some(&PackageNode::Workspace("a".into())));
        assert_eq!(
            closure,
            [
                PackageNode::Root,
                PackageNode::Workspace("a".into()),
                PackageNode::Workspace("b".into())
            ]
            .iter()
            .collect::<HashSet<_>>()
        );
        let b_external: std::collections::BTreeMap<_, _> = pkg_graph
            .external_declarations(&PackageName::from("b"))
            .iter()
            .map(|declaration| {
                (
                    declaration.package_name().to_string(),
                    declaration.specifier().to_string(),
                )
            })
            .collect();

        let pkg_version = b_external.get("c").unwrap();
        assert_eq!(pkg_version, "1.2.3");
        let closure =
            pkg_graph.transitive_closure(Some(&PackageNode::Workspace(PackageName::Root)));
        assert_eq!(
            closure,
            [
                PackageNode::Root,
                PackageNode::Workspace(PackageName::Root),
                PackageNode::Workspace("a".into()),
                PackageNode::Workspace("b".into()),
            ]
            .iter()
            .collect::<HashSet<_>>()
        );
    }

    #[tokio::test]
    async fn relationship_views_expose_direct_neighbors_and_edges() {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();
        let pkg_graph = turborepo_javascript::graph_builder(
            &root,
            PackageJson::from_value(
                json!({ "name": "root", "dependencies": { "a": "workspace:*"} }),
            )
            .unwrap(),
        )
        .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
        .with_package_jsons(Some({
            let mut map = HashMap::new();
            map.insert(
                root.join_components(&["package_a", "package.json"]),
                PackageJson::from_value(json!({
                    "name": "a",
                    "dependencies": { "b": "workspace:*" }
                }))
                .unwrap(),
            );
            map.insert(
                root.join_components(&["package_b", "package.json"]),
                PackageJson::from_value(json!({
                    "name": "b",
                    "dependencies": { "c": "1.2.3" }
                }))
                .unwrap(),
            );
            map
        }))
        .build()
        .await
        .unwrap();

        let a = PackageName::from("a");
        let b = PackageName::from("b");
        let relationships = pkg_graph.relationships();
        assert_eq!(
            relationships
                .ordering()
                .direct_dependencies(&a)
                .unwrap()
                .cloned()
                .collect::<Vec<_>>(),
            vec![b.clone()]
        );
        assert_eq!(
            relationships
                .ordering()
                .direct_dependencies_with_kind(&a)
                .unwrap()
                .map(|(name, kind)| (name.clone(), kind))
                .collect::<Vec<_>>(),
            vec![(b.clone(), DependencyKind::Production)]
        );
        assert_eq!(
            relationships
                .ordering()
                .direct_dependents(&a)
                .unwrap()
                .cloned()
                .collect::<Vec<_>>(),
            vec![PackageName::Root]
        );
        assert_eq!(
            relationships
                .ordering()
                .direct_dependents(&b)
                .unwrap()
                .cloned()
                .collect::<Vec<_>>(),
            vec![a.clone()]
        );
        let edges = relationships
            .ordering()
            .dependency_edges()
            .map(|(source, target, kind)| (source.clone(), target.clone(), kind))
            .collect::<Vec<_>>();
        assert_eq!(edges.len(), 2);
        assert!(edges.contains(&(PackageName::Root, a.clone(), DependencyKind::Production)));
        assert!(edges.contains(&(a.clone(), b.clone(), DependencyKind::Production)));
        assert_eq!(
            relationships
                .ordering()
                .direct_dependencies(&b)
                .unwrap()
                .count(),
            0,
            "shared relationship views exclude the structural root fallback"
        );
        assert!(
            pkg_graph
                .immediate_dependencies(&PackageNode::Workspace(b.clone()))
                .unwrap()
                .contains(&PackageNode::Root)
        );

        let nodes: HashSet<_> = pkg_graph
            .node_indices()
            .filter_map(|index| pkg_graph.get_package_by_index(index).cloned())
            .collect();
        assert_eq!(nodes.len(), 4);
        assert_eq!(
            pkg_graph.edges().len(),
            4,
            "root fallback and workspace relationships remain graph edges"
        );
        assert_eq!(
            pkg_graph.dependency_kind(
                &PackageNode::Workspace(PackageName::Root),
                &PackageNode::Workspace(a.clone()),
            ),
            Some(DependencyKind::Production)
        );
        assert_eq!(
            pkg_graph.immediate_dependencies(&PackageNode::Workspace(a.clone())),
            Some(
                [PackageNode::Workspace(b.clone())]
                    .iter()
                    .collect::<HashSet<_>>()
            )
        );
        assert_eq!(
            pkg_graph
                .immediate_dependencies_iter(&PackageNode::Workspace(a.clone()))
                .unwrap()
                .count(),
            1
        );
        assert_eq!(
            pkg_graph.immediate_ancestors(&PackageNode::Workspace(b.clone())),
            Some([PackageNode::Workspace(a)].iter().collect::<HashSet<_>>())
        );
    }

    #[derive(Debug)]
    struct MockLockfile {}
    impl turborepo_lockfiles::Lockfile for MockLockfile {
        fn resolve_package(
            &self,
            _workspace_path: &str,
            name: &str,
            _version: &str,
        ) -> std::result::Result<Option<turborepo_lockfiles::Package>, turborepo_lockfiles::Error>
        {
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

    #[tokio::test]
    async fn test_lockfile_traversal() {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();
        let pkg_graph = turborepo_javascript::graph_builder(
            &root,
            PackageJson::from_value(json!({ "name": "root" })).unwrap(),
        )
        .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
        .with_package_jsons(Some({
            let mut map = HashMap::new();
            map.insert(
                root.join_components(&["package_a", "package.json"]),
                PackageJson::from_value(json!({
                    "name": "foo",
                    "dependencies": {
                        "a": "1"
                    }
                }))
                .unwrap(),
            );
            map.insert(
                root.join_components(&["package_b", "package.json"]),
                PackageJson::from_value(json!({
                    "name": "bar",
                    "dependencies": {
                        "b": "1",
                    }
                }))
                .unwrap(),
            );
            map
        }))
        .with_lockfile(Some(Box::new(MockLockfile {})))
        .build()
        .await
        .unwrap();

        assert!(pkg_graph.validate().is_ok());
        let foo = PackageName::from("foo");
        let bar = PackageName::from("bar");

        let a = turborepo_lockfiles::Package::new("key:a", "1");
        let _b = turborepo_lockfiles::Package::new("key:b", "1");
        let _c = turborepo_lockfiles::Package::new("key:c", "1");

        let identities = pkg_graph.external_package_identities();
        assert_eq!(
            identities
                .iter()
                .map(|identity| (identity.key(), identity.version()))
                .collect::<HashSet<_>>(),
            HashSet::from([("key:a", "1"), ("key:b", "1"), ("key:c", "1")])
        );

        let a_dependents = pkg_graph
            .internal_dependencies_for_external_dependency(&a)
            .expect("a should have dependents");
        assert!(a_dependents.contains(&PackageNode::Workspace(foo.clone())));
        assert!(!a_dependents.contains(&PackageNode::Workspace(bar.clone())));

        let c_dependents = pkg_graph
            .internal_dependencies_for_external_identity(&ExternalPackageIdentity::new(
                "key:c", "1",
            ))
            .expect("c should have dependents");
        assert!(c_dependents.contains(&PackageNode::Workspace(foo.clone())));
        assert!(c_dependents.contains(&PackageNode::Workspace(bar.clone())));

        let foo_identities = pkg_graph.external_package_identities_for_packages([&foo]);
        assert_eq!(
            foo_identities
                .iter()
                .map(|identity| (identity.key(), identity.version()))
                .collect::<Vec<_>>(),
            vec![("key:a", "1"), ("key:c", "1")]
        );
        let bar_identities = pkg_graph.external_package_identities_for_packages([&bar]);
        assert_eq!(
            bar_identities
                .iter()
                .map(|identity| identity.key())
                .collect::<HashSet<_>>(),
            HashSet::from(["key:b", "key:c"])
        );
    }

    #[tokio::test]
    async fn required_external_peer_declarations_preserve_required_external_manifest_entries() {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();
        let pkg_graph = turborepo_javascript::graph_builder(
            &root,
            PackageJson::from_value(json!({ "name": "root" })).unwrap(),
        )
        .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
        .with_package_jsons(Some(HashMap::from([
            (
                root.join_components(&["packages", "app", "package.json"]),
                PackageJson::from_value(json!({
                    "name": "app",
                    "dependencies": {
                        "declared-twice": "1.0.0"
                    },
                    "peerDependencies": {
                        "external-peer": "^1.0.0",
                        "react-legacy": "npm:react@^18.0.0",
                        "optional-peer": "^2.0.0",
                        "declared-twice": "^2.0.0",
                        "workspace-peer": "^2.0.0"
                    },
                    "peerDependenciesMeta": {
                        "optional-peer": { "optional": true }
                    }
                }))
                .unwrap(),
            ),
            (
                root.join_components(&["packages", "workspace-peer", "package.json"]),
                PackageJson::from_value(json!({
                    "name": "workspace-peer",
                    "version": "1.0.0"
                }))
                .unwrap(),
            ),
        ])))
        .build()
        .await
        .unwrap();

        let declarations = pkg_graph
            .required_external_peer_declarations(&PackageName::from("app"))
            .collect::<BTreeMap<_, _>>();

        assert_eq!(
            declarations,
            BTreeMap::from([
                ("declared-twice", "^2.0.0"),
                ("external-peer", "^1.0.0"),
                ("react-legacy", "npm:react@^18.0.0"),
            ])
        );
    }

    #[tokio::test]
    async fn external_dependency_reverse_index_is_lazy_and_cached() {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();
        let mut package_jsons = HashMap::new();
        for index in 0..64 {
            package_jsons.insert(
                root.join_components(&[&format!("package_{index}"), "package.json"]),
                PackageJson::from_value(json!({
                    "name": format!("pkg-{index}"),
                    "dependencies": { "a": "1" }
                }))
                .unwrap(),
            );
        }
        let pkg_graph = turborepo_javascript::graph_builder(
            &root,
            PackageJson::from_value(json!({ "name": "root" })).unwrap(),
        )
        .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
        .with_package_jsons(Some(package_jsons))
        .with_lockfile(Some(Box::new(MockLockfile {})))
        .build()
        .await
        .unwrap();

        let start = std::time::Instant::now();
        let first = pkg_graph
            .internal_dependencies_for_external_dependency(&turborepo_lockfiles::Package::new(
                "key:a", "1",
            ))
            .expect("reverse index should resolve key:a");
        let first_elapsed = start.elapsed();
        assert!(first.len() >= 64);

        let start = std::time::Instant::now();
        let second = pkg_graph
            .internal_dependencies_for_external_dependency(&turborepo_lockfiles::Package::new(
                "key:a", "1",
            ))
            .expect("cached reverse index should resolve key:a");
        let second_elapsed = start.elapsed();

        assert!(Arc::ptr_eq(&first, &second));
        assert!(
            second_elapsed * 10 < first_elapsed.max(std::time::Duration::from_micros(50)),
            "cached reverse-index lookup should be much cheaper than the first build \
             (first={first_elapsed:?}, second={second_elapsed:?})"
        );
        assert!(
            first_elapsed < std::time::Duration::from_secs(2),
            "reverse-index build took too long: {first_elapsed:?}"
        );
    }

    #[test]
    fn external_package_identity_equality_ignores_human_name() {
        let left = ExternalPackageIdentity::new("key:a", "1").with_human_name("a@1");
        let right = ExternalPackageIdentity::new("key:a", "1");
        assert_eq!(left, right);
        assert_eq!(left.display_name(), "a@1");
        assert_eq!(right.display_name(), "key:a");
    }

    #[tokio::test]
    async fn javascript_resolution_distinguishes_resolved_empty_from_unavailable() {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();
        let root_package = || PackageJson::from_value(json!({ "name": "root" })).unwrap();

        let resolved = turborepo_javascript::graph_builder(&root, root_package())
            .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
            .with_lockfile(Some(Box::new(MockLockfile {})))
            .build()
            .await
            .unwrap();
        let resolved_generation = resolved
            .external_resolution_generation()
            .expect("resolved generation should be retained");
        let resolved_domain = &resolved_generation.domains()[0];
        assert_eq!(
            resolved_domain.definition_sources()[0].as_str(),
            "package-lock.json"
        );
        let turborepo_repository::external_resolution::ExternalResolutionData::Resolved {
            completeness,
            packages,
        } = resolved_domain.data()
        else {
            panic!("expected resolved terminal data")
        };
        assert_eq!(
            completeness,
            &turborepo_repository::external_resolution::ResolutionCompleteness::Complete
        );
        assert_eq!(packages.len(), 1);
        assert_eq!(packages[0].package(), ROOT_PKG_NAME);
        assert!(packages[0].identities().is_empty());
        assert!(packages[0].fingerprint().is_some());
        assert!(
            resolved
                .external_package_identities_for_packages([&PackageName::Root])
                .is_empty()
        );

        let unavailable = turborepo_javascript::graph_builder(&root, root_package())
            .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
            .build()
            .await
            .unwrap();
        let unavailable_generation = unavailable
            .external_resolution_generation()
            .expect("unavailable generation should be retained");
        let turborepo_repository::external_resolution::ExternalResolutionData::Unavailable(reason) =
            unavailable_generation.domains()[0].data()
        else {
            panic!("expected unavailable terminal data")
        };
        assert_eq!(reason.code(), "lockfile-unavailable");
        assert!(unavailable.external_resolution_fallback_inputs().is_some());

        let fallback = unavailable
            .external_resolution_fallback_inputs()
            .expect("unavailable JS resolution should expose a global file fallback");
        assert!(
            fallback
                .iter()
                .any(|path| path.file_name() == Some("package.json"))
        );
        assert!(
            resolved.external_resolution_fallback_inputs().is_none(),
            "resolved domains must not use the global file fallback"
        );
    }

    /// A contributor with an open toolchain id whose full discovery reports
    /// an external-resolution domain that is unavailable or partial. A loaded
    /// member must carry a consumer-scoped fallback fingerprint — hashed from
    /// the domain's declared fallback inputs — so a JavaScript package hashing
    /// a commandless native transit task invalidates when the native files
    /// change, while the repo-wide hash stays unperturbed: a native domain's
    /// availability must not move an unrelated task's hash.
    struct FallbackDomainContributor {
        root: AbsoluteSystemPathBuf,
        /// What full discovery reports for the domain.
        full: FullDomainData,
    }

    /// The terminal data an observation reports for the test domain.
    #[derive(Clone, Copy)]
    enum FullDomainData {
        Resolved,
        Unavailable(&'static str),
        Partial,
    }

    impl turborepo_repository::toolchain::RepositoryContributor for FallbackDomainContributor {
        fn id(&self) -> turborepo_repository::toolchain::ToolchainId {
            turborepo_repository::toolchain::ToolchainId::new("fallback-native")
        }

        fn discover_packages(
            &self,
        ) -> Result<
            turborepo_repository::toolchain::DiscoveredPackages,
            turborepo_repository::toolchain::Error,
        > {
            let observation = self.observation(self.full);
            Ok(observation)
        }

        fn discover_package_scopes(
            &self,
        ) -> Result<
            turborepo_repository::toolchain::DiscoveredPackageScopes,
            turborepo_repository::toolchain::Error,
        > {
            let scope = turborepo_repository::toolchain::DiscoveredPackageScope::new(
                Some("native-pkg".to_string()),
                self.root.join_components(&["native", "manifest"]),
            );
            let root = self.root.clone();
            {
                Ok(
                    turborepo_repository::toolchain::DiscoveredPackageScopes::new(
                        vec![scope],
                        vec![turborepo_repository::toolchain::WorkspaceRoot::new(
                            "fallback-native",
                            root,
                        )],
                    ),
                )
            }
        }
    }

    impl FallbackDomainContributor {
        fn observation(
            &self,
            data: FullDomainData,
        ) -> turborepo_repository::toolchain::DiscoveredPackages {
            use turborepo_repository::external_resolution::{
                ExternalResolutionData, ExternalResolutionDomain, ExternalResolutionDomainId,
                ResolutionIncompleteReason, ResolutionUnavailableReason,
            };

            let package = turborepo_repository::toolchain::DiscoveredPackage::package(
                Some("native-pkg".to_string()),
                self.root.join_components(&["native", "manifest"]),
            )
            .with_native_relationships(Vec::new());
            let lock: AnchoredSystemPathBuf =
                AnchoredSystemPathBuf::new(&self.root, self.root.join_component("native"))
                    .unwrap()
                    .join_component("manifest.lock");
            let data = match data {
                FullDomainData::Unavailable(code) => ExternalResolutionData::Unavailable(
                    ResolutionUnavailableReason::new(code, "this domain could not be resolved"),
                ),
                FullDomainData::Partial => ExternalResolutionData::Resolved {
                    completeness:
                        turborepo_repository::external_resolution::ResolutionCompleteness::Partial(
                            ResolutionIncompleteReason::new(
                                "native-partial",
                                "the native lockfile resolved only partially",
                            ),
                        ),
                    packages: vec![
                        turborepo_repository::external_resolution::PackageResolution::new(
                            "native-pkg",
                            Vec::new(),
                        ),
                    ],
                },
                FullDomainData::Resolved => ExternalResolutionData::Resolved {
                    completeness:
                        turborepo_repository::external_resolution::ResolutionCompleteness::Complete,
                    packages: vec![
                        turborepo_repository::external_resolution::PackageResolution::new(
                            "native-pkg",
                            Vec::new(),
                        ),
                    ],
                },
            };
            // An open domain id: core reserves only the JavaScript domain,
            // and this test contributes a custom one.
            let domain = ExternalResolutionDomain::new(
                ExternalResolutionDomainId::new("fallback-native"),
                turborepo_repository::toolchain::ToolchainId::new("fallback-native"),
                AnchoredSystemPathBuf::default(),
                ["native-pkg".to_string()],
                [lock],
                data,
            );
            turborepo_repository::toolchain::DiscoveredPackages::new(
                vec![package],
                vec![turborepo_repository::toolchain::WorkspaceRoot::new(
                    "fallback-native",
                    self.root.clone(),
                )],
            )
            .with_external_resolution(domain)
        }
    }

    /// The inventory graph carries the native scope as exact identity with no
    /// resolution claims: an inventory is scope metadata, never a pretend
    /// catalogue of authoritative facts.
    #[tokio::test]
    async fn inventory_scope_makes_no_resolution_claims() {
        let tempdir = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tempdir.path()).unwrap();
        fs::create_dir_all(root.join_component("native")).unwrap();
        fs::write(
            root.join_components(&["native", "manifest.lock"]),
            b"lock-v1",
        )
        .unwrap();

        let lazy = turborepo_javascript::graph_builder(
            &root,
            PackageJson::from_value(json!({ "name": "root" })).unwrap(),
        )
        .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
        .with_contributor(Arc::new(FallbackDomainContributor {
            root: root.clone(),
            full: FullDomainData::Resolved,
        }))
        .build_lazy()
        .await
        .unwrap();
        let graph = lazy.graph();

        assert_eq!(
            graph.unloaded_scope_owner(&PackageName::from("native-pkg")),
            Some(&turborepo_repository::toolchain::ToolchainId::new(
                "fallback-native"
            ))
        );
        let states = graph.package_resolution_states();
        assert!(
            matches!(
                states.get("native-pkg"),
                Some(PackageResolutionState::NotApplicable) | None
            ),
            "an inventory-only scope claims no resolution state; got {:?}",
            states.get("native-pkg")
        );
        let global_fallback = graph.external_resolution_fallback_inputs();
        assert!(
            global_fallback.as_ref().is_none_or(|paths| {
                !paths
                    .iter()
                    .any(|path| path.file_name() == Some("manifest.lock"))
            }),
            "an inventory-only scope contributes no fallback inputs; got {global_fallback:?}"
        );
    }

    /// A loaded toolchain whose full discovery still cannot resolve its
    /// domain (an invalid native lockfile) must route the failure
    /// per-consumer — the member carries the conservative fingerprint — so
    /// the domain's availability cannot move an unrelated JavaScript task's
    /// hash. The core JavaScript lockfile domain, attempted and failed in the
    /// same graph, keeps its historical behavior: no member fingerprint and
    /// the global file fallback.
    #[tokio::test]
    async fn loaded_unavailable_native_domain_is_routed_per_consumer() {
        let tempdir = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tempdir.path()).unwrap();
        fs::create_dir_all(root.join_component("native")).unwrap();
        fs::write(
            root.join_components(&["native", "manifest.lock"]),
            b"lock-v1",
        )
        .unwrap();

        let (_inventory, mut plan) = turborepo_javascript::graph_builder(
            &root,
            PackageJson::from_value(json!({ "name": "root" })).unwrap(),
        )
        .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
        .with_contributor(Arc::new(FallbackDomainContributor {
            root: root.clone(),
            full: FullDomainData::Unavailable("native-lockfile-invalid"),
        }))
        .build_lazy()
        .await
        .unwrap()
        .into_parts();

        let native: HashSet<turborepo_repository::toolchain::ToolchainId> = std::iter::once(
            turborepo_repository::toolchain::ToolchainId::new("fallback-native"),
        )
        .collect();
        let loaded = plan.load(&native).await.unwrap();
        let loaded_states = loaded.package_resolution_states();

        // The contributor-supplied domain's member carries the conservative
        // fingerprint, never a stable empty one.
        match loaded_states.get("native-pkg") {
            Some(PackageResolutionState::Unavailable { fallback, .. }) => assert!(
                fallback.is_some(),
                "a contributor-supplied unavailable domain contributes a per-consumer fingerprint"
            ),
            other => panic!("expected an unavailable state, got {other:?}"),
        }
        // The core lockfile domain keeps its historical semantics: no member
        // fingerprint, delivered globally instead.
        match loaded_states.get(ROOT_PKG_NAME) {
            Some(PackageResolutionState::Unavailable { fallback, .. }) => assert!(
                fallback.is_none(),
                "the core lockfile domain must not change behavior"
            ),
            other => panic!("expected an unavailable state, got {other:?}"),
        }
        // The repo-wide fallback contains the core domain's inputs but never
        // the contributor-supplied domain's.
        let global_fallback = loaded.external_resolution_fallback_inputs();
        assert!(
            global_fallback.as_ref().is_some_and(|paths| {
                paths
                    .iter()
                    .any(|path| path.file_name() == Some("package.json"))
                    && !paths
                        .iter()
                        .any(|path| path.file_name() == Some("manifest.lock"))
            }),
            "the global fallback keeps the core lockfile inputs and excludes the \
             contributor-supplied domain; got {global_fallback:?}"
        );
    }

    /// A loaded toolchain whose full discovery resolves its domain only
    /// partially must route the partial fallback per-consumer too: the
    /// member's fingerprint combines its partial exact resolution with the
    /// declared fallback files, and the domain contributes nothing to the
    /// repo-wide hash — so an unrelated co-selected JavaScript task's hash is
    /// unaffected while consumers of the member see lock/source changes.
    /// Partial cache eligibility is unchanged: still not eligible.
    #[tokio::test]
    async fn loaded_partial_native_domain_is_routed_per_consumer() {
        let tempdir = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tempdir.path()).unwrap();
        let lockfile = root.join_components(&["native", "manifest.lock"]);
        fs::create_dir_all(root.join_component("native")).unwrap();
        fs::write(&lockfile, b"lock-v1").unwrap();

        let build_and_load = || async {
            let (_inventory, mut plan) = turborepo_javascript::graph_builder(
                &root,
                PackageJson::from_value(json!({ "name": "root" })).unwrap(),
            )
            .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
            .with_contributor(Arc::new(FallbackDomainContributor {
                root: root.clone(),
                full: FullDomainData::Partial,
            }))
            .build_lazy()
            .await
            .unwrap()
            .into_parts();
            let native: HashSet<turborepo_repository::toolchain::ToolchainId> = std::iter::once(
                turborepo_repository::toolchain::ToolchainId::new("fallback-native"),
            )
            .collect();
            plan.load(&native).await.unwrap()
        };

        let loaded = build_and_load().await;
        let states = loaded.package_resolution_states();
        let state = states
            .get("native-pkg")
            .expect("the partial domain's member claims a state");
        let first = match state {
            PackageResolutionState::Resolved {
                completeness:
                    turborepo_repository::external_resolution::ResolutionCompleteness::Partial(reason),
                fingerprint,
            } => {
                assert_eq!(reason.code(), "native-partial");
                assert!(
                    !fingerprint.as_str().is_empty(),
                    "the member combines its partial exact fingerprint with the fallback"
                );
                assert!(
                    !state.cache_eligible(),
                    "partial resolution stays cache-ineligible"
                );
                fingerprint.clone()
            }
            other => panic!("expected a partial resolved state, got {other:?}"),
        };
        // No global contribution: the core lockfile inputs stay, the
        // contributor-supplied partial domain's never appear.
        let global_fallback = loaded.external_resolution_fallback_inputs();
        assert!(
            global_fallback.as_ref().is_none_or(|paths| {
                paths
                    .iter()
                    .any(|path| path.file_name() == Some("package.json"))
                    && !paths
                        .iter()
                        .any(|path| path.file_name() == Some("manifest.lock"))
            }),
            "the global fallback keeps the core lockfile inputs and excludes the \
             contributor-supplied partial domain; got {global_fallback:?}"
        );

        // The member hash tracks the fallback files: a changed lockfile
        // changes what every consumer of this member hashes.
        fs::write(&lockfile, b"lock-v2").unwrap();
        let loaded = build_and_load().await;
        let states = loaded.package_resolution_states();
        match states.get("native-pkg") {
            Some(PackageResolutionState::Resolved { fingerprint, .. }) => assert_ne!(
                first.as_str(),
                fingerprint.as_str(),
                "a changed fallback input must change the member fingerprint"
            ),
            other => panic!("expected a partial resolved state, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_circular_dependency() {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();
        let pkg_graph = turborepo_javascript::graph_builder(
            &root,
            PackageJson::from_value(json!({ "name": "root" })).unwrap(),
        )
        .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
        .with_package_jsons(Some({
            let mut map = HashMap::new();
            map.insert(
                root.join_components(&["package_a", "package.json"]),
                PackageJson::from_value(json!({
                    "name": "foo",
                    "dependencies": {
                        "bar": "*"
                    }
                }))
                .unwrap(),
            );
            map.insert(
                root.join_components(&["package_b", "package.json"]),
                PackageJson::from_value(json!({
                    "name": "bar",
                    "dependencies": {
                        "baz": "*",
                    }
                }))
                .unwrap(),
            );
            map.insert(
                root.join_components(&["package_c", "package.json"]),
                PackageJson::from_value(json!({
                    "name": "baz",
                    "dependencies": {
                        "foo": "*",
                    }
                }))
                .unwrap(),
            );
            map
        }))
        .with_lockfile(Some(Box::new(MockLockfile {})))
        .build()
        .await
        .unwrap();

        // Package graph cycles are intentionally allowed (#2559) — only task
        // graph cycles block execution (checked in the engine builder).
        assert!(pkg_graph.validate().is_ok());

        let foo_node = PackageNode::Workspace("foo".into());
        let bar_node = PackageNode::Workspace("bar".into());
        let baz_node = PackageNode::Workspace("baz".into());

        // transitive_closure starting from any cycle member includes all members
        let closure = pkg_graph.transitive_closure(Some(&foo_node));
        assert!(
            closure.contains(&foo_node)
                && closure.contains(&bar_node)
                && closure.contains(&baz_node),
            "transitive_closure on a cycle member should include all cycle members: {closure:?}"
        );

        // dependencies of a cycle member includes the other cycle members
        let deps = pkg_graph.dependencies(&foo_node);
        assert!(
            deps.contains(&bar_node) && deps.contains(&baz_node),
            "dependencies on a cycle member should include other cycle members: {deps:?}"
        );

        // ancestors of a cycle member includes the other cycle members
        let anc = pkg_graph.ancestors(&foo_node);
        assert!(
            anc.contains(&bar_node) && anc.contains(&baz_node),
            "ancestors on a cycle member should include other cycle members: {anc:?}"
        );
    }

    #[tokio::test]
    async fn test_self_dependency() {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();
        let pkg_graph = turborepo_javascript::graph_builder(
            &root,
            PackageJson::from_value(json!({ "name": "root" })).unwrap(),
        )
        .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
        .with_package_jsons(Some({
            let mut map = HashMap::new();
            map.insert(
                root.join_component("package_a"),
                PackageJson::from_value(json!({
                    "name": "foo",
                    "dependencies": {
                        "foo": "*"
                    }
                }))
                .unwrap(),
            );
            map
        }))
        .with_lockfile(Some(Box::new(MockLockfile {})))
        .build()
        .await
        .unwrap();

        // Package graph self-dependencies are intentionally allowed (#2559) —
        // if this causes a task-level cycle it will be caught by the engine
        // builder.
        assert!(pkg_graph.validate().is_ok());

        let foo_node = PackageNode::Workspace("foo".into());

        // Self-dep doesn't cause infinite loops in traversal methods
        let closure = pkg_graph.transitive_closure(Some(&foo_node));
        assert!(
            closure.contains(&foo_node),
            "transitive_closure on self-dep should include the package itself: {closure:?}"
        );

        let deps = pkg_graph.dependencies(&foo_node);
        assert!(
            !deps.contains(&foo_node),
            "dependencies() excludes the node itself: {deps:?}"
        );

        let anc = pkg_graph.ancestors(&foo_node);
        assert!(
            !anc.contains(&foo_node),
            "ancestors() excludes the node itself: {anc:?}"
        );
    }

    #[tokio::test]
    async fn test_find_cycles_simple() {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();
        let pkg_graph = turborepo_javascript::graph_builder(
            &root,
            PackageJson::from_value(json!({ "name": "root" })).unwrap(),
        )
        .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
        .with_package_jsons(Some({
            let mut map = HashMap::new();
            map.insert(
                root.join_components(&["package_a", "package.json"]),
                PackageJson::from_value(json!({
                    "name": "foo",
                    "dependencies": { "bar": "*" }
                }))
                .unwrap(),
            );
            map.insert(
                root.join_components(&["package_b", "package.json"]),
                PackageJson::from_value(json!({
                    "name": "bar",
                    "dependencies": { "baz": "*" }
                }))
                .unwrap(),
            );
            map.insert(
                root.join_components(&["package_c", "package.json"]),
                PackageJson::from_value(json!({
                    "name": "baz",
                    "dependencies": { "foo": "*" }
                }))
                .unwrap(),
            );
            map
        }))
        .with_lockfile(Some(Box::new(MockLockfile {})))
        .build()
        .await
        .unwrap();

        let cycles = pkg_graph.find_cycles();
        assert_eq!(cycles.len(), 1, "expected exactly one cycle: {cycles:?}");

        let cycle = &cycles[0];
        assert_eq!(cycle.len(), 3, "cycle should contain 3 packages: {cycle:?}");
        // Rotated so lexicographically smallest name comes first
        assert_eq!(cycle[0], PackageName::from("bar"));
        let members: HashSet<_> = cycle.iter().collect();
        assert!(members.contains(&PackageName::from("foo")));
        assert!(members.contains(&PackageName::from("bar")));
        assert!(members.contains(&PackageName::from("baz")));
    }

    #[tokio::test]
    async fn test_find_cycles_two_independent() {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();
        let pkg_graph = turborepo_javascript::graph_builder(
            &root,
            PackageJson::from_value(json!({ "name": "root" })).unwrap(),
        )
        .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
        .with_package_jsons(Some({
            let mut map = HashMap::new();
            // Cycle 1: a -> b -> a
            map.insert(
                root.join_components(&["package_a", "package.json"]),
                PackageJson::from_value(json!({
                    "name": "a",
                    "dependencies": { "b": "*" }
                }))
                .unwrap(),
            );
            map.insert(
                root.join_components(&["package_b", "package.json"]),
                PackageJson::from_value(json!({
                    "name": "b",
                    "dependencies": { "a": "*" }
                }))
                .unwrap(),
            );
            // Cycle 2: x -> y -> x
            map.insert(
                root.join_components(&["package_x", "package.json"]),
                PackageJson::from_value(json!({
                    "name": "x",
                    "dependencies": { "y": "*" }
                }))
                .unwrap(),
            );
            map.insert(
                root.join_components(&["package_y", "package.json"]),
                PackageJson::from_value(json!({
                    "name": "y",
                    "dependencies": { "x": "*" }
                }))
                .unwrap(),
            );
            map
        }))
        .with_lockfile(Some(Box::new(MockLockfile {})))
        .build()
        .await
        .unwrap();

        let cycles = pkg_graph.find_cycles();
        assert_eq!(
            cycles.len(),
            2,
            "expected two independent cycles: {cycles:?}"
        );

        // Sorted by first element: "a" < "x"
        let first_members: HashSet<_> = cycles[0].iter().collect();
        assert!(first_members.contains(&PackageName::from("a")));
        assert!(first_members.contains(&PackageName::from("b")));

        let second_members: HashSet<_> = cycles[1].iter().collect();
        assert!(second_members.contains(&PackageName::from("x")));
        assert!(second_members.contains(&PackageName::from("y")));
    }

    #[tokio::test]
    async fn test_find_cycles_self_dep_excluded() {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();
        let pkg_graph = turborepo_javascript::graph_builder(
            &root,
            PackageJson::from_value(json!({ "name": "root" })).unwrap(),
        )
        .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
        .with_package_jsons(Some({
            let mut map = HashMap::new();
            map.insert(
                root.join_component("package_a"),
                PackageJson::from_value(json!({
                    "name": "foo",
                    "dependencies": { "foo": "*" }
                }))
                .unwrap(),
            );
            map
        }))
        .with_lockfile(Some(Box::new(MockLockfile {})))
        .build()
        .await
        .unwrap();

        let cycles = pkg_graph.find_cycles();
        assert!(
            cycles.is_empty(),
            "self-dependency should not produce a cycle: {cycles:?}"
        );
    }

    #[tokio::test]
    async fn test_find_cycles_no_cycles() {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();
        let pkg_graph = turborepo_javascript::graph_builder(
            &root,
            PackageJson::from_value(json!({ "name": "root" })).unwrap(),
        )
        .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
        .with_package_jsons(Some({
            let mut map = HashMap::new();
            map.insert(
                root.join_component("package_a"),
                PackageJson::from_value(json!({
                    "name": "a",
                    "dependencies": { "b": "*" }
                }))
                .unwrap(),
            );
            map.insert(
                root.join_component("package_b"),
                PackageJson::from_value(json!({ "name": "b" })).unwrap(),
            );
            map
        }))
        .with_lockfile(Some(Box::new(MockLockfile {})))
        .build()
        .await
        .unwrap();

        let cycles = pkg_graph.find_cycles();
        assert!(
            cycles.is_empty(),
            "acyclic graph should produce no cycles: {cycles:?}"
        );
    }

    #[tokio::test]
    async fn test_find_cycles_complex_scc() {
        // a -> b -> c -> a and b -> d -> c creates one large SCC {a, b, c, d}
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();
        let pkg_graph = turborepo_javascript::graph_builder(
            &root,
            PackageJson::from_value(json!({ "name": "root" })).unwrap(),
        )
        .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
        .with_package_jsons(Some({
            let mut map = HashMap::new();
            map.insert(
                root.join_components(&["package_a", "package.json"]),
                PackageJson::from_value(json!({
                    "name": "a",
                    "dependencies": { "b": "*" }
                }))
                .unwrap(),
            );
            map.insert(
                root.join_components(&["package_b", "package.json"]),
                PackageJson::from_value(json!({
                    "name": "b",
                    "dependencies": { "c": "*", "d": "*" }
                }))
                .unwrap(),
            );
            map.insert(
                root.join_components(&["package_c", "package.json"]),
                PackageJson::from_value(json!({
                    "name": "c",
                    "dependencies": { "a": "*" }
                }))
                .unwrap(),
            );
            map.insert(
                root.join_components(&["package_d", "package.json"]),
                PackageJson::from_value(json!({
                    "name": "d",
                    "dependencies": { "c": "*" }
                }))
                .unwrap(),
            );
            map
        }))
        .with_lockfile(Some(Box::new(MockLockfile {})))
        .build()
        .await
        .unwrap();

        let cycles = pkg_graph.find_cycles();
        assert_eq!(
            cycles.len(),
            1,
            "overlapping cycles should form one SCC: {cycles:?}"
        );

        // The traced path covers a representative cycle within the SCC.
        // It must contain at least 2 members (it's a cycle) and all members
        // must be from the SCC.
        let all_scc_members: HashSet<PackageName> = ["a", "b", "c", "d"]
            .iter()
            .map(|s| PackageName::from(*s))
            .collect();
        let traced: HashSet<_> = cycles[0].iter().cloned().collect();
        assert!(
            traced.len() >= 2,
            "traced cycle should have at least 2 members: {traced:?}"
        );
        assert!(
            traced.is_subset(&all_scc_members),
            "all traced members should be in the SCC: {traced:?}"
        );
        // First element is lexicographic min of traced members
        let min_traced = traced.iter().min().unwrap();
        assert_eq!(&cycles[0][0], min_traced);
    }

    #[tokio::test]
    async fn test_does_not_require_name_for_root_package_json() {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();
        let pkg_graph =
            turborepo_javascript::graph_builder(&root, PackageJson::from_value(json!({})).unwrap())
                .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
                .build()
                .await
                .unwrap();

        assert!(pkg_graph.validate().is_ok());
    }
}
