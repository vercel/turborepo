use std::{
    process::Command,
    sync::Arc,
    time::{Duration, SystemTime},
};

use turbopath::{AbsoluteSystemPath, AnchoredSystemPathBuf, RelativeUnixPath, RelativeUnixPathBuf};

use crate::{
    GitHashes, OidHash, RepoGitIndex, SCM,
    crlf::{
        TextAttr, hash_file_as_git_blob, hash_file_for_verification,
        manual_hash_file_maybe_normalized,
    },
    hash_object::{hash_discovered_objects, hash_objects},
    manual::{get_package_file_hashes_without_git, hash_discovered_files, hash_files},
    object_format::ObjectFormat,
    test_utils,
};

const EMPTY_BLOB_OID: &str = "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391";
const READ_BUF_SIZE: usize = 64 * 1024;

fn content_corpus() -> Vec<(&'static str, Vec<u8>)> {
    let mut boundary_crlf = vec![b'x'; READ_BUF_SIZE - 1];
    boundary_crlf.extend_from_slice(b"\r\nafter-boundary");

    vec![
        ("empty.txt", b"".to_vec()),
        ("lf.txt", b"hello world\n".to_vec()),
        ("utf8.txt", "café — 日本語\n".as_bytes().to_vec()),
        ("crlf.txt", b"a\r\nb\r\nc\r\n".to_vec()),
        ("mixed-eol.txt", b"line1\nline2\r\nline3\n".to_vec()),
        ("lone-cr.txt", b"hello\rworld\n".to_vec()),
        ("trailing-cr.bin", b"data\r".to_vec()),
        ("binary.bin", vec![0x00, 0x01, 0x02, 0xFF, 0xFE, 0xFD]),
        (
            "crlf-in-binary.bin",
            vec![0x89, 0x50, 0x4E, 0x47, b'\r', b'\n', 0x1A, 0x0A, 0x00, 0xFF],
        ),
        ("medium.txt", vec![b'x'; 10_000]),
        ("exact-buf.bin", vec![b'B'; READ_BUF_SIZE]),
        ("multi-buf.bin", vec![b'A'; READ_BUF_SIZE * 2]),
        ("boundary-crlf.txt", boundary_crlf),
    ]
}

fn write_file(root: &AbsoluteSystemPath, rel_unix: &str, bytes: &[u8]) {
    let path = root.join_unix_path(RelativeUnixPath::new(rel_unix).unwrap());
    path.ensure_dir().unwrap();
    std::fs::write(path.as_std_path(), bytes).unwrap();
}

fn git_ls_tree_oid(repo_root: &AbsoluteSystemPath, path: &str) -> OidHash {
    let output = Command::new("git")
        .args(["ls-tree", "HEAD", "--", path])
        .current_dir(repo_root)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git ls-tree failed for {path}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    let line = stdout.lines().next().expect("ls-tree entry");
    let oid = line.split_whitespace().nth(2).expect("ls-tree oid");
    OidHash::from_hex_str(oid)
}

fn bump_mtime(path: &AbsoluteSystemPath, seconds: u64) {
    let file = std::fs::OpenOptions::new()
        .write(true)
        .open(path.as_std_path())
        .unwrap();
    file.set_modified(SystemTime::now() + Duration::from_secs(seconds))
        .unwrap();
}

#[test]
fn content_corpus_matches_git_and_all_hashing_paths_without_attributes() {
    let (_repo_tmp, repo_root) = test_utils::tmp_dir();
    let (_pruned_tmp, pruned_root) = test_utils::tmp_dir();
    let corpus = content_corpus();

    test_utils::init_repo(&repo_root);
    test_utils::require_git_cmd(&repo_root, &["config", "--local", "core.autocrlf", "false"]);

    let pkg_rel = "packages/pkg";
    let pkg_path = AnchoredSystemPathBuf::try_from(pkg_rel).unwrap();
    let pkg_abs = repo_root.resolve(&pkg_path);

    let mut repo_paths = Vec::with_capacity(corpus.len());
    for (name, bytes) in &corpus {
        let rel = format!("{pkg_rel}/{name}");
        write_file(&repo_root, &rel, bytes);
        write_file(&pruned_root, &rel, bytes);
        repo_paths.push(rel);
    }
    test_utils::commit_all(&repo_root);

    let path_refs: Vec<&str> = repo_paths.iter().map(String::as_str).collect();
    let git_oids = test_utils::git_hash_objects(&repo_root, &path_refs, false);

    let expected_pkg_hashes: GitHashes = corpus
        .iter()
        .zip(&git_oids)
        .map(|((name, _), oid)| (RelativeUnixPathBuf::new(*name).unwrap(), *oid))
        .collect();
    let expected_repo_hashes: GitHashes = repo_paths
        .iter()
        .zip(&git_oids)
        .map(|(rel, oid)| (RelativeUnixPathBuf::new(rel).unwrap(), *oid))
        .collect();

    assert_eq!(
        expected_pkg_hashes[&RelativeUnixPathBuf::new("empty.txt").unwrap()],
        EMPTY_BLOB_OID
    );

    let to_hash_unix: Vec<_> = repo_paths
        .iter()
        .map(|rel| RelativeUnixPathBuf::new(rel).unwrap())
        .collect();
    let mut git_object_hashes = GitHashes::new();
    hash_objects(
        &repo_root,
        &pkg_abs,
        to_hash_unix,
        &mut git_object_hashes,
        ObjectFormat::Sha1,
        None,
        None,
    )
    .unwrap();
    assert_eq!(
        git_object_hashes, expected_pkg_hashes,
        "hash_objects must match git hash-object across content corpus"
    );

    let anchored_files: Vec<_> = repo_paths
        .iter()
        .map(|rel| AnchoredSystemPathBuf::try_from(rel.as_str()).unwrap())
        .collect();
    let manual_file_hashes =
        hash_files(&repo_root, anchored_files.iter(), false, None, None).unwrap();
    assert_eq!(
        manual_file_hashes, expected_repo_hashes,
        "manual::hash_files must match git hash-object across content corpus"
    );

    let scm = SCM::new(&repo_root);
    let git_pkg_hashes = scm
        .get_package_file_hashes::<&str>(&repo_root, &pkg_path, &[], false, None)
        .unwrap();
    assert_eq!(
        git_pkg_hashes, expected_pkg_hashes,
        "SCM::Git package hashes must match git hash-object"
    );

    let indexed_scm = scm
        .clone()
        .with_repo_index(Arc::new(scm.build_repo_index(16).unwrap()));
    let indexed_pkg_hashes = indexed_scm
        .get_package_file_hashes::<&str>(&repo_root, &pkg_path, &[], false, None)
        .unwrap();
    assert_eq!(
        indexed_pkg_hashes, expected_pkg_hashes,
        "RepoGitIndex package hashes must match git hash-object"
    );

    let manual_pkg_hashes = get_package_file_hashes_without_git::<&str>(
        &pruned_root,
        &pkg_path,
        &[],
        false,
        None,
        None,
    )
    .unwrap();
    assert_eq!(
        manual_pkg_hashes, expected_pkg_hashes,
        "SCM::Manual hashes on pruned copy must match git hash-object"
    );
}

#[test]
fn line_ending_attributes_and_exceptions_match_contract() {
    let (_repo_tmp, repo_root) = test_utils::tmp_dir();
    let (_pruned_tmp, pruned_root) = test_utils::tmp_dir();

    test_utils::init_repo(&repo_root);
    test_utils::require_git_cmd(&repo_root, &["config", "--local", "core.autocrlf", "false"]);

    let gitattributes = "\
packages/pkg/set/* text
packages/pkg/auto/* text=auto
packages/pkg/unset/* -text
packages/pkg/scoped.md text
";
    write_file(&repo_root, ".gitattributes", gitattributes.as_bytes());
    write_file(&pruned_root, ".gitattributes", gitattributes.as_bytes());

    let mut boundary_crlf = vec![b'x'; READ_BUF_SIZE - 1];
    boundary_crlf.extend_from_slice(b"\r\nafter-boundary");

    let eol_corpus: Vec<(&str, Vec<u8>)> = vec![
        ("empty.txt", vec![]),
        ("lf.txt", b"line1\nline2\n".to_vec()),
        ("crlf.txt", b"a\r\nb\r\nc\r\n".to_vec()),
        ("mixed.txt", b"line1\nline2\r\nline3\n".to_vec()),
        ("lone-cr.txt", b"a\nb\rc\n".to_vec()),
        ("trailing-cr.txt", b"data\r".to_vec()),
        (
            "binary-crlf.bin",
            vec![0x89, 0x50, 0x4E, 0x47, b'\r', b'\n', 0x1A, 0x0A, 0x00, 0xFF],
        ),
        ("boundary-crlf.txt", boundary_crlf),
    ];

    let attr_groups = [
        ("set", TextAttr::Set),
        ("auto", TextAttr::Auto),
        ("unset", TextAttr::Unset),
        ("unspecified", TextAttr::Unspecified),
    ];

    let mut entries: Vec<(String, String, TextAttr)> = Vec::new();
    for (group, attr) in attr_groups {
        for (name, bytes) in &eol_corpus {
            let pkg_rel = format!("{group}/{name}");
            let repo_rel = format!("packages/pkg/{pkg_rel}");
            write_file(&repo_root, &repo_rel, bytes);
            write_file(&pruned_root, &repo_rel, bytes);
            entries.push((repo_rel, pkg_rel, attr));
        }
    }
    write_file(&repo_root, "packages/pkg/scoped.md", b"Hello\r\nWorld\r\n");
    write_file(
        &pruned_root,
        "packages/pkg/scoped.md",
        b"Hello\r\nWorld\r\n",
    );
    entries.push((
        "packages/pkg/scoped.md".to_owned(),
        "scoped.md".to_owned(),
        TextAttr::Set,
    ));

    test_utils::commit_all(&repo_root);

    let repo_path_refs: Vec<&str> = entries.iter().map(|(r, _, _)| r.as_str()).collect();
    let git_filtered = test_utils::git_hash_objects(&repo_root, &repo_path_refs, false);
    let git_raw = test_utils::git_hash_objects(&repo_root, &repo_path_refs, true);

    let expected_pkg_hashes: GitHashes = entries
        .iter()
        .zip(&git_filtered)
        .map(|((_, pkg_rel, _), oid)| (RelativeUnixPathBuf::new(pkg_rel).unwrap(), *oid))
        .collect();
    let expected_repo_hashes: GitHashes = entries
        .iter()
        .zip(&git_filtered)
        .map(|((repo_rel, _, _), oid)| (RelativeUnixPathBuf::new(repo_rel).unwrap(), *oid))
        .collect();

    for (((repo_rel, pkg_rel, attr), filtered_oid), raw_oid) in
        entries.iter().zip(&git_filtered).zip(&git_raw)
    {
        let full_path = repo_root.join_unix_path(RelativeUnixPath::new(repo_rel).unwrap());
        let blob_hash = hash_file_as_git_blob(&repo_root, &full_path, *attr, ObjectFormat::Sha1)
            .unwrap()
            .unwrap();
        let manual_hash = manual_hash_file_maybe_normalized(&full_path, *attr).unwrap();
        let (verify_hash, _) = hash_file_for_verification(&full_path, *attr).unwrap();

        assert_eq!(
            blob_hash, *filtered_oid,
            "hash_file_as_git_blob mismatch for {pkg_rel} ({attr:?})"
        );
        assert_eq!(
            manual_hash, *filtered_oid,
            "manual_hash_file_maybe_normalized mismatch for {pkg_rel} ({attr:?})"
        );
        assert_eq!(
            verify_hash, *filtered_oid,
            "hash_file_for_verification mismatch for {pkg_rel} ({attr:?})"
        );

        let should_differ_from_raw = match attr {
            TextAttr::Set => matches!(
                pkg_rel.as_str(),
                "set/crlf.txt"
                    | "set/mixed.txt"
                    | "set/binary-crlf.bin"
                    | "set/boundary-crlf.txt"
                    | "scoped.md"
            ),
            TextAttr::Auto => matches!(
                pkg_rel.as_str(),
                "auto/crlf.txt" | "auto/mixed.txt" | "auto/boundary-crlf.txt"
            ),
            TextAttr::Unset | TextAttr::Unspecified => false,
        };
        assert_eq!(
            blob_hash != *raw_oid,
            should_differ_from_raw,
            "unexpected CRLF normalization behavior for {pkg_rel} ({attr:?})"
        );
    }

    let anchored: Vec<_> = entries
        .iter()
        .map(|(repo_rel, _, _)| AnchoredSystemPathBuf::try_from(repo_rel.as_str()).unwrap())
        .collect();
    assert_eq!(
        hash_files(&repo_root, anchored.iter(), false, None, None).unwrap(),
        expected_repo_hashes,
        "manual::hash_files must respect .gitattributes"
    );

    let pkg_path = AnchoredSystemPathBuf::try_from("packages/pkg").unwrap();
    let scm = SCM::new(&repo_root);
    let git_hashes = scm
        .get_package_file_hashes::<&str>(&repo_root, &pkg_path, &[], false, None)
        .unwrap();
    let indexed_scm = scm
        .clone()
        .with_repo_index(Arc::new(scm.build_repo_index(16).unwrap()));
    let indexed_hashes = indexed_scm
        .get_package_file_hashes::<&str>(&repo_root, &pkg_path, &[], false, None)
        .unwrap();
    let manual_pruned_hashes = get_package_file_hashes_without_git::<&str>(
        &pruned_root,
        &pkg_path,
        &[],
        false,
        None,
        None,
    )
    .unwrap();

    assert_eq!(git_hashes, expected_pkg_hashes);
    assert_eq!(indexed_hashes, expected_pkg_hashes);
    assert_eq!(
        manual_pruned_hashes, expected_pkg_hashes,
        "pruned manual package hashes must match git across all .gitattributes rules"
    );

    // Dirty rewrite with identical CRLF bytes and updated mtime must preserve the
    // committed hash.
    let auto_crlf =
        repo_root.join_unix_path(RelativeUnixPath::new("packages/pkg/auto/crlf.txt").unwrap());
    let crlf_bytes = std::fs::read(auto_crlf.as_std_path()).unwrap();
    std::fs::write(auto_crlf.as_std_path(), &crlf_bytes).unwrap();
    bump_mtime(&auto_crlf, 2);
    let dirty_hashes = scm
        .get_package_file_hashes::<&str>(&repo_root, &pkg_path, &[], false, None)
        .unwrap();
    let auto_crlf_key = RelativeUnixPathBuf::new("auto/crlf.txt").unwrap();
    assert_eq!(
        dirty_hashes[&auto_crlf_key], expected_pkg_hashes[&auto_crlf_key],
        "stat-dirty CRLF file with identical content must match committed hash"
    );

    // Under text=auto, lone CR classifies content as binary: editing LF->CRLF must
    // change hash.
    let SCM::Git(git) = &scm else {
        panic!("expected git SCM");
    };
    let auto_lone_cr_rel = "packages/pkg/auto/lone-cr.txt";
    let auto_lone_cr_key = RelativeUnixPathBuf::new("auto/lone-cr.txt").unwrap();
    let auto_lone_cr_abs =
        repo_root.join_unix_path(RelativeUnixPath::new(auto_lone_cr_rel).unwrap());
    let repo_index_hash = || {
        let index = RepoGitIndex::new(git).unwrap();
        scm.clone()
            .with_repo_index(Arc::new(index))
            .get_package_file_hashes::<&str>(&repo_root, &pkg_path, &[], false, None)
            .unwrap()[&auto_lone_cr_key]
    };
    let committed_lone_cr = repo_index_hash();
    std::fs::write(auto_lone_cr_abs.as_std_path(), b"a\r\nb\rc\r\n").unwrap();
    let edited_lone_cr = repo_index_hash();
    let expected_edited_oid =
        test_utils::git_hash_objects(&repo_root, &[auto_lone_cr_rel], false)[0];
    assert_eq!(edited_lone_cr, expected_edited_oid);
    assert_ne!(
        edited_lone_cr, committed_lone_cr,
        "CRLF edit of text=auto binary-classified file must not reuse committed hash"
    );
    test_utils::commit_all(&repo_root);
    std::fs::write(auto_lone_cr_abs.as_std_path(), b"a\r\nb\rc\r\n").unwrap();
    bump_mtime(&auto_lone_cr_abs, 2);
    assert_eq!(
        repo_index_hash(),
        edited_lone_cr,
        "rewriting committed bytes must keep the index hash"
    );

    // Explicit line-ending exception: core.autocrlf=true affects Git on Unspecified
    // files, while filesystem hashing only reads .gitattributes. Files covered
    // by .gitattributes (auto/crlf.txt, set/crlf.txt) still agree between Git
    // and pruned manual runs.
    test_utils::require_git_cmd(&repo_root, &["config", "--local", "core.autocrlf", "true"]);
    let autocrlf_oids = test_utils::git_hash_objects(
        &repo_root,
        &[
            "packages/pkg/auto/crlf.txt",
            "packages/pkg/set/crlf.txt",
            "packages/pkg/unspecified/crlf.txt",
        ],
        false,
    );
    let unspecified_raw =
        test_utils::git_hash_objects(&repo_root, &["packages/pkg/unspecified/crlf.txt"], true)[0];
    assert_eq!(
        autocrlf_oids[0],
        manual_pruned_hashes[&RelativeUnixPathBuf::new("auto/crlf.txt").unwrap()],
        "core.autocrlf=true + text=auto still matches pruned manual hash"
    );
    assert_eq!(
        autocrlf_oids[1],
        manual_pruned_hashes[&RelativeUnixPathBuf::new("set/crlf.txt").unwrap()],
        "core.autocrlf=true + text still matches pruned manual hash"
    );
    let unspecified_manual =
        manual_pruned_hashes[&RelativeUnixPathBuf::new("unspecified/crlf.txt").unwrap()];
    assert_eq!(
        unspecified_manual, unspecified_raw,
        "without .gitattributes, filesystem hashing preserves raw CRLF bytes"
    );
    assert_ne!(
        autocrlf_oids[2], unspecified_manual,
        "core.autocrlf=true without .gitattributes is an explicit Git vs filesystem exception"
    );

    // Explicit filename exception: .env.local with VERCEL_OIDC_TOKEN diverges from
    // raw git hash-object on both Git and manual cache-hashing paths, while
    // verification still matches git.
    let env_rel = "packages/pkg/.env.local";
    let env_abs = repo_root.join_unix_path(RelativeUnixPath::new(env_rel).unwrap());
    write_file(&repo_root, env_rel, b"VERCEL_OIDC_TOKEN=tok1\nKEEP=1\n");
    let git_env_oid = test_utils::git_hash_objects(&repo_root, &[env_rel], false)[0];
    let env_cache_git = hash_file_as_git_blob(
        &repo_root,
        &env_abs,
        TextAttr::Unspecified,
        ObjectFormat::Sha1,
    )
    .unwrap()
    .unwrap();
    let env_cache_manual = hash_files(
        &repo_root,
        [AnchoredSystemPathBuf::try_from(env_rel).unwrap()].iter(),
        false,
        None,
        None,
    )
    .unwrap()[&RelativeUnixPathBuf::new(env_rel).unwrap()];
    let (env_verify, _) = hash_file_for_verification(&env_abs, TextAttr::Unspecified).unwrap();
    assert_eq!(env_cache_git, env_cache_manual);
    assert_ne!(env_cache_git, git_env_oid);
    assert_eq!(env_verify, git_env_oid);
}

#[test]
fn directory_symlink_package_hash_matches_between_git_and_manual() {
    let (_tmp, tmp_root) = test_utils::tmp_dir();
    let repo_root = tmp_root.join_component("repo");
    repo_root.create_dir_all().unwrap();
    test_utils::init_repo(&repo_root);
    repo_root.join_component("inside").create_dir_all().unwrap();
    repo_root
        .join_components(&["inside", "input.txt"])
        .create_with_contents("input")
        .unwrap();
    repo_root
        .join_component("link")
        .symlink_to_dir("inside")
        .unwrap();

    let pkg_path = repo_root.anchor(&repo_root).unwrap();
    let git_hashes = SCM::new(&repo_root)
        .get_package_file_hashes(&repo_root, &pkg_path, &["link"], false, None)
        .unwrap();
    let manual_hashes =
        get_package_file_hashes_without_git(&repo_root, &pkg_path, &["link"], false, None, None)
            .unwrap();

    let key = RelativeUnixPathBuf::new("link/input.txt").unwrap();
    assert!(git_hashes.contains_key(&key));
    assert_eq!(git_hashes, manual_hashes);
}

#[cfg(unix)]
#[test]
fn symlink_content_hash_exceptions_match_contract() {
    let (_repo_tmp, repo_root) = test_utils::tmp_dir();
    let (_outside_tmp, outside_root) = test_utils::tmp_dir();

    test_utils::init_repo(&repo_root);
    test_utils::require_git_cmd(&repo_root, &["config", "--local", "core.autocrlf", "false"]);

    let pkg_path = AnchoredSystemPathBuf::try_from("packages/pkg").unwrap();
    let pkg_abs = repo_root.resolve(&pkg_path);
    pkg_abs.create_dir_all().unwrap();
    write_file(&repo_root, "shared/target.txt", b"referent v1\n");
    write_file(&outside_root, "secret.txt", b"outside secret\n");

    let file_link = pkg_abs.join_component("file-link.txt");
    let dir_link = pkg_abs.join_component("dir-link");
    let external_link = pkg_abs.join_component("external-link.txt");
    let git_meta_link = pkg_abs.join_component("git-meta-link");
    let dangling_link = pkg_abs.join_component("dangling-link.txt");

    let external_target = outside_root.join_component("secret.txt");
    std::os::unix::fs::symlink("../../shared/target.txt", &file_link).unwrap();
    std::os::unix::fs::symlink("../../shared", &dir_link).unwrap();
    std::os::unix::fs::symlink(external_target.as_std_path(), &external_link).unwrap();
    std::os::unix::fs::symlink("../../.git/config", &git_meta_link).unwrap();
    std::os::unix::fs::symlink("does-not-exist.txt", &dangling_link).unwrap();
    test_utils::commit_all(&repo_root);

    let git_file_link_oid = git_ls_tree_oid(&repo_root, "packages/pkg/file-link.txt");
    let git_dir_link_oid = git_ls_tree_oid(&repo_root, "packages/pkg/dir-link");
    let git_external_link_oid = git_ls_tree_oid(&repo_root, "packages/pkg/external-link.txt");
    let git_meta_link_oid = git_ls_tree_oid(&repo_root, "packages/pkg/git-meta-link");
    let git_dangling_link_oid = git_ls_tree_oid(&repo_root, "packages/pkg/dangling-link.txt");
    let referent_oid = test_utils::git_hash_objects(&repo_root, &["shared/target.txt"], false)[0];

    // 1. In-repo file symlink: Turborepo hashes referent content across Git and
    //    manual paths,
    // intentionally diverging from Git's 120000 link-target blob OID.
    let mut direct_file_link = GitHashes::new();
    hash_objects(
        &repo_root,
        &pkg_abs,
        vec![RelativeUnixPathBuf::new("packages/pkg/file-link.txt").unwrap()],
        &mut direct_file_link,
        ObjectFormat::Sha1,
        None,
        None,
    )
    .unwrap();
    let file_link_key = RelativeUnixPathBuf::new("file-link.txt").unwrap();
    assert_eq!(direct_file_link[&file_link_key], referent_oid);
    assert_ne!(
        direct_file_link[&file_link_key], git_file_link_oid,
        "in-repo file symlink hashes referent content, not Git's 120000 link target"
    );

    let manual_file_link = hash_files(
        &repo_root,
        [AnchoredSystemPathBuf::try_from("packages/pkg/file-link.txt").unwrap()].iter(),
        false,
        None,
        None,
    )
    .unwrap();
    assert_eq!(
        manual_file_link[&RelativeUnixPathBuf::new("packages/pkg/file-link.txt").unwrap()],
        referent_oid
    );

    let scm = SCM::new(&repo_root);
    let indexed_scm = scm
        .clone()
        .with_repo_index(Arc::new(scm.build_repo_index(16).unwrap()));
    for (label, hashes) in [
        (
            "git",
            scm.get_package_file_hashes(&repo_root, &pkg_path, &["file-link.txt"], false, None)
                .unwrap(),
        ),
        (
            "repo-index",
            indexed_scm
                .get_package_file_hashes(&repo_root, &pkg_path, &["file-link.txt"], false, None)
                .unwrap(),
        ),
        (
            "manual",
            get_package_file_hashes_without_git(
                &repo_root,
                &pkg_path,
                &["file-link.txt"],
                false,
                None,
                None,
            )
            .unwrap(),
        ),
    ] {
        assert_eq!(
            hashes[&file_link_key], referent_oid,
            "{label}: in-repo file symlink must hash referent content"
        );
    }

    // 2. Direct hashing of directory, external, and .git metadata symlinks falls
    //    back to
    // link-target text matching Git's 120000 blob OID.
    let mut link_text_hashes = GitHashes::new();
    hash_objects(
        &repo_root,
        &pkg_abs,
        vec![
            RelativeUnixPathBuf::new("packages/pkg/dir-link").unwrap(),
            RelativeUnixPathBuf::new("packages/pkg/external-link.txt").unwrap(),
            RelativeUnixPathBuf::new("packages/pkg/git-meta-link").unwrap(),
        ],
        &mut link_text_hashes,
        ObjectFormat::Sha1,
        None,
        None,
    )
    .unwrap();
    assert_eq!(
        link_text_hashes[&RelativeUnixPathBuf::new("dir-link").unwrap()],
        git_dir_link_oid
    );
    assert_eq!(
        link_text_hashes[&RelativeUnixPathBuf::new("external-link.txt").unwrap()],
        git_external_link_oid
    );
    assert_eq!(
        link_text_hashes[&RelativeUnixPathBuf::new("git-meta-link").unwrap()],
        git_meta_link_oid
    );

    // 3. Dangling symlink: Git stores a 120000 link-target blob, while explicit
    //    Turborepo
    // hashing errors with NotFound and discovery hashing skips it cleanly.
    assert_eq!(
        git_dangling_link_oid,
        crate::crlf::hash_bytes_as_blob(b"does-not-exist.txt").unwrap()
    );
    let mut dangling_explicit = GitHashes::new();
    assert!(
        hash_objects(
            &repo_root,
            &pkg_abs,
            vec![RelativeUnixPathBuf::new("packages/pkg/dangling-link.txt").unwrap()],
            &mut dangling_explicit,
            ObjectFormat::Sha1,
            None,
            None,
        )
        .is_err()
    );
    assert!(
        hash_files(
            &repo_root,
            [AnchoredSystemPathBuf::try_from("packages/pkg/dangling-link.txt").unwrap()].iter(),
            false,
            None,
            None,
        )
        .is_err()
    );
    let mut dangling_discovered = GitHashes::new();
    hash_discovered_objects(
        &repo_root,
        &repo_root,
        &pkg_abs,
        vec![RelativeUnixPathBuf::new("packages/pkg/dangling-link.txt").unwrap()],
        &mut dangling_discovered,
        ObjectFormat::Sha1,
        None,
        None,
    )
    .unwrap();
    assert!(dangling_discovered.is_empty());
    assert!(
        hash_discovered_files(
            &repo_root,
            [AnchoredSystemPathBuf::try_from("packages/pkg/dangling-link.txt").unwrap()].iter(),
            None,
            None,
        )
        .unwrap()
        .is_empty()
    );
}
