// Test code: helpers outside `#[test]` functions unwrap and expect as the tests
// do.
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

        // Non-Berry package managers do not treat `.yarnrc.yml` as a default global
        // file.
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
}
