#[cfg(unix)]
use turbopath::AbsoluteSystemPath;
use turbopath::{AnchoredSystemPathBuf, RelativeUnixPathBuf};

use crate::{FileHashMode, GitHashes, OidHash, SCM, test_utils};

fn path(value: &str) -> RelativeUnixPathBuf {
    RelativeUnixPathBuf::new(value).unwrap()
}

#[test]
fn content_only_does_not_stat_files() {
    let (_tmp, root) = test_utils::tmp_dir();
    let hashes = GitHashes::from([(
        path("missing"),
        OidHash::from_hex_str("0123456789abcdef0123456789abcdef01234567"),
    )]);
    assert_eq!(
        FileHashMode::ContentOnly
            .apply(&root, hashes.clone(), false)
            .unwrap(),
        hashes
    );
    assert!(
        FileHashMode::ExecutableBit
            .apply(&root, hashes.clone(), true)
            .unwrap()
            .is_empty()
    );
    assert!(
        FileHashMode::ExecutableBit
            .apply(&root, hashes, false)
            .is_err()
    );
}

#[cfg(unix)]
#[test]
fn metadata_errors_are_not_treated_as_missing() {
    let (_tmp, root) = test_utils::tmp_dir();
    root.join_component("file")
        .create_with_contents("content")
        .unwrap();
    let hashes = GitHashes::from([(
        path("file/child"),
        OidHash::from_hex_str("0123456789abcdef0123456789abcdef01234567"),
    )]);
    assert!(
        FileHashMode::ExecutableBit
            .apply(&root, hashes, true)
            .is_err()
    );
}

#[cfg(unix)]
#[test]
fn executable_bit_permission_mask_and_symlink_target_modes() {
    let (_tmp, root) = test_utils::tmp_dir();
    root.join_component("script.sh")
        .create_with_contents("echo hello\n")
        .unwrap();
    std::os::unix::fs::symlink("script.sh", root.join_component("link.sh")).unwrap();

    let base_oid = crate::crlf::hash_bytes_as_blob(b"echo hello\n").unwrap();
    let script_key = path("script.sh");
    let link_key = path("link.sh");
    let base_hashes =
        GitHashes::from([(script_key.clone(), base_oid), (link_key.clone(), base_oid)]);

    chmod(&root, "script.sh", 0o644);
    let non_exec = FileHashMode::ExecutableBit
        .apply(&root, base_hashes.clone(), false)
        .unwrap();
    assert_eq!(non_exec[&script_key], non_exec[&link_key]);
    assert_ne!(non_exec[&script_key], base_oid);

    chmod(&root, "script.sh", 0o755);
    let exec = FileHashMode::ExecutableBit
        .apply(&root, base_hashes.clone(), false)
        .unwrap();
    assert_eq!(exec[&script_key], exec[&link_key]);
    assert_ne!(exec[&script_key], non_exec[&script_key]);

    for (mode, expected_exec) in [
        (0o600, false),
        (0o644, false),
        (0o666, false),
        (0o744, true),
        (0o654, true),
        (0o645, true),
        (0o755, true),
        (0o777, true),
    ] {
        chmod(&root, "script.sh", mode);
        let applied = FileHashMode::ExecutableBit
            .apply(&root, base_hashes.clone(), false)
            .unwrap();
        let expected = if expected_exec {
            exec[&script_key]
        } else {
            non_exec[&script_key]
        };
        assert_eq!(applied[&script_key], expected, "mode {mode:o}");
        assert_eq!(applied[&link_key], expected, "symlink mode {mode:o}");
    }
}

#[test]
fn missing_files_remain_optional_only_for_discovery() {
    let (_tmp, root) = test_utils::tmp_dir();
    test_utils::init_repo(&root);
    let missing = AnchoredSystemPathBuf::try_from("missing-global-dependency.txt").unwrap();
    let directory = AnchoredSystemPathBuf::try_from("directory").unwrap();
    root.resolve(&directory).create_dir_all().unwrap();

    for scm in [SCM::new(&root), SCM::Manual(FileHashMode::ContentOnly)] {
        for mode in [FileHashMode::ContentOnly, FileHashMode::ExecutableBit] {
            let scm = scm.clone().with_file_hash_mode(mode);
            let hash_err = scm.hash_files(&root, [&missing].into_iter()).unwrap_err();
            assert!(
                hash_err
                    .to_string()
                    .contains("missing-global-dependency.txt"),
                "missing file error must include path context: {hash_err}"
            );
            assert!(
                scm.hash_discovered_files(&root, [&missing].into_iter())
                    .unwrap()
                    .is_empty()
            );
            assert!(
                scm.get_hashes_for_files(&root, &[&missing], true)
                    .unwrap()
                    .is_empty()
            );
            let explicit_err = scm
                .get_hashes_for_files(&root, &[&missing], false)
                .unwrap_err();
            assert!(
                explicit_err
                    .to_string()
                    .contains("missing-global-dependency.txt"),
                "missing explicit dependency error must include path context: {explicit_err}"
            );
        }
    }

    assert!(
        SCM::Manual(FileHashMode::ContentOnly)
            .hash_discovered_files(&root, [missing, directory].iter())
            .unwrap()
            .is_empty()
    );
}

#[cfg(unix)]
fn build_backends(root: &AbsoluteSystemPath) -> [(&'static str, SCM); 4] {
    let git = SCM::new(root);
    let index = std::sync::Arc::new(git.build_repo_index(16).unwrap());
    let indexed = git.clone().with_repo_index(index);
    let manual = SCM::Manual(FileHashMode::ContentOnly);
    let mut fallback = git.clone();
    let SCM::Git(fallback_git) = &mut fallback else {
        panic!("expected Git")
    };
    fallback_git.set_bin(root.join_component("missing-git"));
    [
        ("git", git),
        ("index", indexed),
        ("manual", manual),
        ("fallback", fallback),
    ]
}

#[cfg(unix)]
fn chmod(root: &AbsoluteSystemPath, filename: &str, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(
        root.join_unix_path(path(filename)),
        std::fs::Permissions::from_mode(mode),
    )
    .unwrap();
}

#[cfg(unix)]
#[test]
fn executable_permissions_across_backends_and_inputs() {
    let (_tmp, root) = test_utils::tmp_dir();
    test_utils::init_repo(&root);
    let package = AnchoredSystemPathBuf::try_from("packages/pkg").unwrap();
    let script = root.join_unix_path(path("packages/pkg/script.sh"));
    script.ensure_dir().unwrap();
    script.create_with_contents("echo hello\n").unwrap();
    root.join_unix_path(path("packages/pkg/package.json"))
        .create_with_contents("{}")
        .unwrap();
    chmod(&root, "packages/pkg/script.sh", 0o644);
    test_utils::commit_all(&root);

    let script_key = path("script.sh");
    let base_git = SCM::new(&root);
    let legacy = base_git
        .get_package_file_hashes::<&str>(&root, &package, &[], false, None)
        .unwrap()[&script_key];
    let plain = base_git
        .clone()
        .with_file_hash_mode(FileHashMode::ExecutableBit)
        .get_package_file_hashes::<&str>(&root, &package, &[], false, None)
        .unwrap()[&script_key];
    assert_ne!(legacy, plain);

    for filemode in ["true", "false"] {
        test_utils::require_git_cmd(&root, &["config", "core.filemode", filemode]);
        for (mode, committed) in [(0o755, false), (0o755, true), (0o644, false), (0o644, true)] {
            chmod(&root, "packages/pkg/script.sh", mode);
            if committed {
                test_utils::require_git_cmd(
                    &root,
                    &[
                        "update-index",
                        if mode == 0o755 {
                            "--chmod=+x"
                        } else {
                            "--chmod=-x"
                        },
                        "packages/pkg/script.sh",
                    ],
                );
                test_utils::require_git_cmd(
                    &root,
                    &["commit", "--allow-empty", "-m", "permissions"],
                );
            }

            let backends = build_backends(&root);
            let expected = backends[0]
                .1
                .clone()
                .with_file_hash_mode(FileHashMode::ExecutableBit)
                .get_package_file_hashes::<&str>(&root, &package, &[], false, None)
                .unwrap()[&script_key];
            assert_eq!(expected == plain, mode == 0o644);

            for (backend_name, base_scm) in &backends {
                let exec_scm = base_scm
                    .clone()
                    .with_file_hash_mode(FileHashMode::ExecutableBit);
                let content_scm = base_scm
                    .clone()
                    .with_file_hash_mode(FileHashMode::ContentOnly);

                for (inputs, defaults) in [
                    (&[][..], false),
                    (&["script.sh"][..], false),
                    (&["script.sh"][..], true),
                ] {
                    assert_eq!(
                        exec_scm
                            .get_package_file_hashes(&root, &package, inputs, defaults, None)
                            .unwrap()[&script_key],
                        expected,
                        "{backend_name}, {inputs:?}, {defaults}, {filemode}, {mode:o}, {committed}"
                    );
                    assert_eq!(
                        content_scm
                            .get_package_file_hashes(&root, &package, inputs, defaults, None)
                            .unwrap()[&script_key],
                        legacy,
                        "{backend_name}, {inputs:?}, {defaults}, {filemode}, {mode:o}, {committed}"
                    );
                }

                let explicit_exec = exec_scm
                    .get_explicit_input_file_hashes(&root, &package, &["script.sh"])
                    .unwrap();
                assert_eq!(explicit_exec.len(), 1, "{backend_name}, ExecutableBit");
                assert_eq!(explicit_exec[&script_key], expected);

                let explicit_content = content_scm
                    .get_explicit_input_file_hashes(&root, &package, &["script.sh"])
                    .unwrap();
                assert_eq!(explicit_content.len(), 1, "{backend_name}, ContentOnly");
                assert_eq!(explicit_content[&script_key], legacy);
            }
        }
    }
}

#[cfg(unix)]
#[test]
fn symlink_hashes_follow_target_permissions() {
    let (_tmp, root) = test_utils::tmp_dir();
    test_utils::init_repo(&root);
    root.join_component("target")
        .create_with_contents("hello")
        .unwrap();
    std::os::unix::fs::symlink("target", root.join_component("link")).unwrap();
    test_utils::commit_all(&root);
    let link = AnchoredSystemPathBuf::try_from("link").unwrap();
    let scms = [SCM::new(&root), SCM::Manual(FileHashMode::ContentOnly)];
    for mode in [FileHashMode::ContentOnly, FileHashMode::ExecutableBit] {
        let mut states = Vec::new();
        for permissions in [0o644, 0o755] {
            chmod(&root, "target", permissions);
            let mut backends = Vec::new();
            for scm in &scms {
                let scm = scm.clone().with_file_hash_mode(mode);
                let hash = scm.hash_files(&root, [&link].into_iter()).unwrap();
                assert_eq!(
                    hash,
                    scm.hash_discovered_files(&root, [&link].into_iter())
                        .unwrap()
                );
                assert_eq!(
                    hash,
                    scm.get_hashes_for_files(&root, &[&link], false).unwrap()
                );
                backends.push(hash);
            }
            assert_eq!(backends[0], backends[1]);
            states.push(backends.remove(0));
        }
        assert_eq!(states[0] == states[1], mode == FileHashMode::ContentOnly);
    }
}

#[test]
fn platform_default_and_aliases_hash_once() {
    let (_tmp, root) = test_utils::tmp_dir();
    test_utils::init_repo(&root);
    root.join_component("file")
        .create_with_contents("hello")
        .unwrap();
    #[cfg(unix)]
    chmod(&root, "file", 0o644);
    let file = AnchoredSystemPathBuf::try_from("file").unwrap();
    let scm = SCM::new(&root);
    assert_eq!(scm.file_hash_mode(), FileHashMode::ContentOnly);
    let legacy = scm.hash_files(&root, [&file].into_iter()).unwrap();
    let expected = FileHashMode::ExecutableBit
        .apply(&root, legacy, false)
        .unwrap();
    let scm = scm.with_file_hash_mode(FileHashMode::ExecutableBit);
    assert_eq!(scm.clone().file_hash_mode(), FileHashMode::ExecutableBit);
    assert_eq!(
        scm.hash_files(&root, [&file].into_iter()).unwrap(),
        expected
    );
    assert_eq!(
        scm.hash_existing_of(&root, [&file].into_iter()).unwrap(),
        expected
    );
    assert_eq!(
        scm.get_hashes_for_files(&root, &[&file], false).unwrap(),
        expected
    );
    assert_eq!(
        scm.get_hashes_for_files(&root, &[&file], true).unwrap(),
        expected
    );
    assert_eq!(
        expected[&path("file")],
        "9c23df3300626b4eab36fb84bfe6c8d758fc9fef"
    );
}
