use super::*;

#[tokio::test]
async fn internal_deps_hash_separates_same_path_in_different_packages() {
    let tmp = tempdir().unwrap();
    let repo_root = AbsoluteSystemPathBuf::new(tmp.path().to_string_lossy().to_string()).unwrap();
    let write = |package: &str, contents: &str| {
        repo_root
            .join_components(&["packages", package, "src"])
            .create_dir_all()
            .unwrap();
        repo_root
            .join_components(&["packages", package, "src", "index.js"])
            .create_with_contents(contents)
            .unwrap();
    };
    write("app", "app-v1");
    write("other", "other-v1");

    let app = AnchoredSystemPathBuf::from_raw("packages/app").unwrap();
    let other = AnchoredSystemPathBuf::from_raw("packages/other").unwrap();
    let scm = SCM::new(&repo_root);
    let hash = |dirs: &[&AnchoredSystemPath]| {
        get_internal_deps_hash(&scm, &repo_root, dirs.to_vec(), None).unwrap()
    };

    let baseline = hash(&[&app, &other]);
    assert_eq!(
        baseline,
        hash(&[&other, &app]),
        "the aggregate must not depend on the order of the dependencies"
    );

    write("app", "app-v2");
    assert_ne!(
        baseline,
        hash(&[&app, &other]),
        "a change in app's src/index.js must reach the aggregate"
    );
    write("app", "app-v1");

    write("other", "other-v2");
    assert_ne!(
        baseline,
        hash(&[&app, &other]),
        "a change in other's src/index.js must reach the aggregate"
    );
}

#[tokio::test]
async fn internal_deps_hash_handles_the_repository_root() {
    let tmp = tempdir().unwrap();
    let repo_root = AbsoluteSystemPathBuf::new(tmp.path().to_string_lossy().to_string()).unwrap();
    let root_file = repo_root.join_component("root.txt");
    root_file.create_with_contents("v1").unwrap();

    let root = AnchoredSystemPathBuf::from_raw("").unwrap();
    let scm = SCM::new(&repo_root);
    let baseline = get_internal_deps_hash(&scm, &repo_root, vec![&root], None).unwrap();

    root_file.create_with_contents("v2").unwrap();
    assert_ne!(
        baseline,
        get_internal_deps_hash(&scm, &repo_root, vec![&root], None).unwrap()
    );
}
