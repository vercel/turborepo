use std::sync::Arc;

use turbopath::{AnchoredSystemPathBuf, RelativeUnixPathBuf};

use crate::{Error, GitHashes, RepoGitIndex, SCM, test_utils};

fn path(s: &str) -> RelativeUnixPathBuf {
    RelativeUnixPathBuf::new(s).unwrap()
}

struct TestRepo {
    _tmp: tempfile::TempDir,
    root: turbopath::AbsoluteSystemPathBuf,
}

impl TestRepo {
    fn new() -> Self {
        let (tmp, root) = test_utils::tmp_dir();
        test_utils::init_repo(&root);
        TestRepo { _tmp: tmp, root }
    }

    fn new_with_object_format(object_format: &str) -> Self {
        let (tmp, root) = test_utils::tmp_dir();
        test_utils::init_repo_with_object_format(&root, object_format);
        TestRepo { _tmp: tmp, root }
    }

    fn create_file(&self, rel_path: &str, content: &str) {
        let full = self.root.join_unix_path(path(rel_path));
        full.ensure_dir().unwrap();
        full.create_with_contents(content).unwrap();
        let backdated = std::time::SystemTime::now() - std::time::Duration::from_secs(10);
        let file = std::fs::File::options()
            .write(true)
            .open(full.as_std_path())
            .unwrap();
        file.set_modified(backdated).unwrap();
    }

    fn delete_file(&self, rel_path: &str) {
        let full = self.root.join_unix_path(path(rel_path));
        full.remove().unwrap();
    }

    fn create_gitignore(&self, rel_path: &str, content: &str) {
        self.create_file(rel_path, content);
    }

    fn commit_all(&self) {
        test_utils::commit_all(&self.root);
    }

    fn stage_file(&self, rel_path: &str) {
        test_utils::require_git_cmd(&self.root, &["add", rel_path]);
    }

    fn git_cmd(&self, args: &[&str]) {
        test_utils::require_git_cmd(&self.root, args);
    }

    fn scm(&self) -> SCM {
        let scm = SCM::new(&self.root);
        assert!(matches!(scm, SCM::Git(_)), "expected Git SCM, got Manual");
        scm
    }

    fn build_repo_index(&self) -> Arc<RepoGitIndex> {
        Arc::new(
            self.scm()
                .build_repo_index(16)
                .expect("failed to build repo index"),
        )
    }

    fn build_scoped_repo_index(&self, prefixes: &[&str]) -> Arc<RepoGitIndex> {
        let scm = self.scm();
        let mut index = scm
            .build_tracked_repo_index_eager()
            .expect("failed to build tracked repo index");
        let prefixes = prefixes
            .iter()
            .map(|prefix| path(prefix))
            .collect::<Vec<_>>();
        scm.populate_repo_index_untracked(&mut index, &prefixes)
            .expect("failed to scope repo index");
        Arc::new(index)
    }

    fn get_hashes(&self, package_path: &str) -> GitHashes {
        let scm = self.scm();
        let pkg = AnchoredSystemPathBuf::try_from(package_path).unwrap();
        let index = self.build_repo_index();
        scm.with_repo_index(index)
            .get_package_file_hashes::<&str>(&self.root, &pkg, &[], false, None)
            .unwrap()
    }

    fn get_hashes_with_index(&self, package_path: &str, index: &Arc<RepoGitIndex>) -> GitHashes {
        let scm = self.scm();
        let pkg = AnchoredSystemPathBuf::try_from(package_path).unwrap();
        scm.with_repo_index(Arc::clone(index))
            .get_package_file_hashes::<&str>(&self.root, &pkg, &[], false, None)
            .unwrap()
    }

    fn get_hashes_no_index(&self, package_path: &str) -> GitHashes {
        let scm = self.scm();
        let pkg = AnchoredSystemPathBuf::try_from(package_path).unwrap();
        scm.get_package_file_hashes::<&str>(&self.root, &pkg, &[], false, None)
            .unwrap()
    }
}

#[cfg(unix)]
#[test]
fn test_repo_index_defers_non_utf8_paths_until_matching_package_query() {
    use std::{ffi::OsString, os::unix::ffi::OsStringExt, path::PathBuf};

    let repo = TestRepo::new();

    repo.create_file("apps/web/src/index.ts", "console.log('hello')");
    repo.create_file("apps/web/package.json", "{}");

    let invalid_rel = PathBuf::from(OsString::from_vec(b"outside-\xff.txt".to_vec()));
    let invalid_abs = repo.root.as_std_path().join(invalid_rel);
    if std::fs::write(&invalid_abs, b"bad").is_err() {
        return;
    }

    repo.commit_all();

    let index = repo.build_repo_index();
    let web_hashes = repo.get_hashes_with_index("apps/web", &index);
    assert_eq!(web_hashes.len(), 2);
    assert!(web_hashes.contains_key(&path("src/index.ts")));
    assert!(web_hashes.contains_key(&path("package.json")));

    let scm = repo.scm().with_repo_index(Arc::clone(&index));
    let root_pkg = AnchoredSystemPathBuf::try_from("").unwrap();
    let mut reported = Vec::new();
    let err = scm
        .get_package_file_hashes::<&str>(
            &repo.root,
            &root_pkg,
            &[],
            false,
            Some(&mut |method| reported.push(method)),
        )
        .unwrap_err();
    assert!(matches!(err, Error::UnsupportedGitPath { .. }));
    assert!(reported.is_empty());
}

#[test]
fn test_modified_tracked_files_detected() {
    let repo = TestRepo::new();

    repo.create_file("my-pkg/src/index.ts", "original content");
    repo.create_file("my-pkg/package.json", "{}");
    repo.commit_all();

    let committed_hashes = repo.get_hashes("my-pkg");
    let committed_oid = *committed_hashes.get(&path("src/index.ts")).unwrap();

    repo.create_file("my-pkg/src/index.ts", "modified content");

    let modified_hashes = repo.get_hashes("my-pkg");
    assert_eq!(modified_hashes.len(), 2);

    assert_ne!(
        modified_hashes.get(&path("src/index.ts")).unwrap(),
        &committed_oid,
        "modified file should have a different hash than committed"
    );

    assert_eq!(
        modified_hashes.get(&path("package.json")),
        committed_hashes.get(&path("package.json")),
        "unmodified file should keep its committed hash"
    );
}

#[test]
fn test_scoped_untracked_files_only_include_selected_package() {
    let repo = TestRepo::new();

    repo.create_file("pkg-a/committed.ts", "committed a");
    repo.create_file("pkg-a/package.json", "{}");
    repo.create_file("pkg-b/committed.ts", "committed b");
    repo.create_file("pkg-b/package.json", "{}");
    repo.commit_all();

    repo.create_file("pkg-a/untracked-a.ts", "new a");
    repo.create_file("pkg-b/untracked-b.ts", "new b");

    let index = repo.build_scoped_repo_index(&["pkg-a"]);

    let pkg_a_hashes = repo.get_hashes_with_index("pkg-a", &index);
    let pkg_a_no_index = repo.get_hashes_no_index("pkg-a");
    assert_eq!(pkg_a_hashes, pkg_a_no_index);
    assert!(pkg_a_hashes.contains_key(&path("untracked-a.ts")));

    let pkg_b_hashes = repo.get_hashes_with_index("pkg-b", &index);
    assert!(
        !pkg_b_hashes.contains_key(&path("untracked-b.ts")),
        "scoped repo index should not include untracked files for packages outside the selected \
         scope"
    );
}

#[test]
fn test_scoped_untracked_files_respect_ancestor_gitignore() {
    let repo = TestRepo::new();

    repo.create_file("apps/web/src/index.ts", "code");
    repo.create_file("apps/web/package.json", "{}");
    repo.commit_all();

    repo.create_file("apps/.gitignore", "ignored.ts\n");
    repo.create_file("apps/web/keep.ts", "keep");
    repo.create_file("apps/web/ignored.ts", "ignore");

    let index = repo.build_scoped_repo_index(&["apps/web"]);

    let hashes = repo.get_hashes_with_index("apps/web", &index);
    assert!(hashes.contains_key(&path("keep.ts")));
    assert!(
        !hashes.contains_key(&path("ignored.ts")),
        "ancestor .gitignore files discovered during the scoped walk should still apply"
    );

    let hashes_no_index = repo.get_hashes_no_index("apps/web");
    assert_eq!(hashes, hashes_no_index);
}

#[test]
fn test_mixed_state_comprehensive() {
    let repo = TestRepo::new();

    repo.create_gitignore(".gitignore", "my-pkg/dir/ignored-file\n");
    repo.create_file("my-pkg/committed-file", "committed bytes");
    repo.create_file("my-pkg/delete-me", "will be deleted");
    repo.create_file("my-pkg/dir/nested-file", "nested");
    repo.create_file("my-pkg/package.json", "{}");
    repo.create_file("other-pkg/other.ts", "other");
    repo.create_file("other-pkg/package.json", "{}");
    repo.create_file("package.json", "{}");

    repo.commit_all();

    repo.delete_file("my-pkg/delete-me");
    repo.create_file("my-pkg/uncommitted-file", "uncommitted bytes");
    repo.create_file("my-pkg/dir/ignored-file", "should be ignored");
    repo.create_file("other-pkg/new-other.ts", "new in other");

    let hashes = repo.get_hashes("my-pkg");

    assert!(hashes.contains_key(&path("committed-file")));
    assert!(!hashes.contains_key(&path("delete-me")));
    assert!(hashes.contains_key(&path("uncommitted-file")));
    assert!(hashes.contains_key(&path("dir/nested-file")));
    assert!(!hashes.contains_key(&path("dir/ignored-file")));
    assert!(hashes.contains_key(&path("package.json")));
    assert_eq!(hashes.len(), 4);

    let other_hashes = repo.get_hashes("other-pkg");
    assert!(other_hashes.contains_key(&path("other.ts")));
    assert!(other_hashes.contains_key(&path("new-other.ts")));
    assert!(other_hashes.contains_key(&path("package.json")));
    assert_eq!(other_hashes.len(), 3);
}

#[test]
fn test_symlink_file_skipped() {
    let repo = TestRepo::new();

    repo.create_file("my-pkg/real-file.ts", "real content");
    repo.create_file("my-pkg/package.json", "{}");
    repo.commit_all();

    let link_path = repo.root.join_unix_path(path("my-pkg/link"));
    link_path.symlink_to_file("real-file.ts").unwrap();

    let hashes = repo.get_hashes("my-pkg");
    assert!(hashes.contains_key(&path("real-file.ts")));
    assert!(hashes.contains_key(&path("package.json")));
}

#[test]
fn test_modified_then_staged_file_has_working_tree_hash() {
    let repo = TestRepo::new();

    repo.create_file("my-pkg/file.ts", "original");
    repo.create_file("my-pkg/package.json", "{}");
    repo.commit_all();

    repo.create_file("my-pkg/file.ts", "modified");
    test_utils::require_git_cmd(&repo.root, &["add", "my-pkg/file.ts"]);

    let hashes_staged = repo.get_hashes("my-pkg");

    repo.create_file("my-pkg/file.ts", "modified again");

    let hashes_dirty = repo.get_hashes("my-pkg");

    assert_ne!(
        hashes_staged.get(&path("file.ts")),
        hashes_dirty.get(&path("file.ts")),
    );
}

#[test]
fn test_oid_from_index_matches_hash_object() {
    let repo = TestRepo::new();

    repo.create_file("my-pkg/verify.txt", "known content for hash verification");
    repo.create_file("my-pkg/package.json", "{}");
    repo.commit_all();

    let index = repo.build_repo_index();
    let (committed_hashes, to_hash) = index.get_package_hashes(&path("my-pkg")).unwrap();
    assert!(to_hash.is_empty());

    let committed_oid = committed_hashes.get(&path("verify.txt")).unwrap();

    let full_path = repo.root.join_unix_path(path("my-pkg/verify.txt"));
    let file_contents = std::fs::read(&full_path).unwrap();
    let oid = gix_object::compute_hash(
        gix_index::hash::Kind::Sha1,
        gix_object::Kind::Blob,
        &file_contents,
    )
    .unwrap();
    let hash_object_oid = oid.to_string();

    assert_eq!(
        committed_oid,
        hash_object_oid.as_str(),
        "ls-tree OID must match hash_object OID for the same content"
    );
}

#[test]
fn test_racy_entries_still_produce_correct_final_hashes() {
    let repo = TestRepo::new();

    repo.create_file("my-pkg/file-a.ts", "content a");
    repo.create_file("my-pkg/file-b.ts", "content b");
    repo.create_file("my-pkg/package.json", "{}");
    repo.commit_all();

    let hashes_immediate = repo.get_hashes("my-pkg");

    std::thread::sleep(std::time::Duration::from_secs(1));
    let hashes_after_wait = repo.get_hashes("my-pkg");

    assert_eq!(
        hashes_immediate, hashes_after_wait,
        "hashes must be identical whether entries are racy or not"
    );
    assert_eq!(hashes_immediate.len(), 3);
}

#[test]
fn test_gix_index_sorted_order_preserved_through_pipeline() {
    let repo = TestRepo::new();

    repo.create_file("zzz-pkg/file.ts", "z");
    repo.create_file("mmm-pkg/file.ts", "m");
    repo.create_file("aaa-pkg/file.ts", "a");
    repo.create_file("aaa-pkg/sub/deep.ts", "deep");
    repo.create_file("mmm-pkg-extra/file.ts", "m-extra");
    repo.create_file("package.json", "{}");
    repo.commit_all();

    repo.create_file("mmm-pkg/new.ts", "new");

    let aaa = repo.get_hashes("aaa-pkg");
    assert_eq!(aaa.len(), 2);
    assert!(aaa.contains_key(&path("file.ts")));
    assert!(aaa.contains_key(&path("sub/deep.ts")));

    let mmm = repo.get_hashes("mmm-pkg");
    assert_eq!(mmm.len(), 2);
    assert!(mmm.contains_key(&path("file.ts")));
    assert!(mmm.contains_key(&path("new.ts")));

    let mmm_extra = repo.get_hashes("mmm-pkg-extra");
    assert_eq!(mmm_extra.len(), 1);
    assert!(mmm_extra.contains_key(&path("file.ts")));

    let zzz = repo.get_hashes("zzz-pkg");
    assert_eq!(zzz.len(), 1);
}

#[test]
fn test_gitignore_negation_patterns() {
    let repo = TestRepo::new();

    repo.create_gitignore(".gitignore", "*.log\n!important.log\n");
    repo.create_file("my-pkg/src/index.ts", "code");
    repo.create_file("my-pkg/package.json", "{}");
    repo.commit_all();

    repo.create_file("my-pkg/debug.log", "debug output");
    repo.create_file("my-pkg/important.log", "keep me");
    repo.create_file("my-pkg/error.log", "error output");

    let hashes = repo.get_hashes("my-pkg");
    assert!(
        !hashes.contains_key(&path("debug.log")),
        "debug.log should be gitignored"
    );
    assert!(
        !hashes.contains_key(&path("error.log")),
        "error.log should be gitignored"
    );
    assert!(
        hashes.contains_key(&path("important.log")),
        "important.log should NOT be gitignored (negation pattern)"
    );

    let hashes_no_index = repo.get_hashes_no_index("my-pkg");
    assert_eq!(hashes, hashes_no_index);
}

#[test]
fn test_gitignore_in_untracked_directory() {
    let repo = TestRepo::new();

    repo.create_file("my-pkg/src/index.ts", "code");
    repo.create_file("my-pkg/package.json", "{}");
    repo.commit_all();

    repo.create_file("my-pkg/new-dir/.gitignore", "*.tmp\n");
    repo.create_file("my-pkg/new-dir/keep.ts", "keep");
    repo.create_file("my-pkg/new-dir/skip.tmp", "should be ignored");
    repo.create_file("my-pkg/new-dir/sub/also-keep.ts", "also keep");
    repo.create_file("my-pkg/new-dir/sub/also-skip.tmp", "also ignored");

    let hashes = repo.get_hashes("my-pkg");
    assert!(hashes.contains_key(&path("new-dir/keep.ts")));
    assert!(hashes.contains_key(&path("new-dir/sub/also-keep.ts")));
    assert!(hashes.contains_key(&path("new-dir/.gitignore")));
    assert!(
        !hashes.contains_key(&path("new-dir/skip.tmp")),
        ".gitignore in untracked dir should be respected"
    );
    assert!(
        !hashes.contains_key(&path("new-dir/sub/also-skip.tmp")),
        ".gitignore in untracked dir should apply to subdirs"
    );

    let hashes_no_index = repo.get_hashes_no_index("my-pkg");
    assert_eq!(hashes, hashes_no_index);
}

#[test]
fn test_untracked_detection_equivalence_comprehensive() {
    let repo = TestRepo::new();

    repo.create_gitignore(".gitignore", "*.log\ndist/\n.cache/\n");

    repo.create_file("apps/web/src/index.ts", "web code");
    repo.create_file("apps/web/src/utils.ts", "utils");
    repo.create_file("apps/web/package.json", "{}");
    repo.create_file("apps/docs/README.md", "docs");
    repo.create_file("apps/docs/package.json", "{}");
    repo.create_file("packages/ui/src/button.tsx", "button");
    repo.create_file("packages/ui/package.json", "{}");
    repo.create_file("packages/shared/lib/helpers.ts", "helpers");
    repo.create_file("packages/shared/package.json", "{}");

    repo.create_gitignore("packages/ui/.gitignore", "storybook-static/\n");

    repo.create_file("package.json", "{}");
    repo.commit_all();

    repo.create_file("apps/web/src/index.ts", "modified web code");
    repo.delete_file("apps/web/src/utils.ts");
    repo.create_file("apps/web/src/new-component.tsx", "new component");
    repo.create_file("packages/ui/src/dialog.tsx", "dialog");
    repo.create_file("apps/web/tests/app.test.ts", "test");
    repo.create_file("packages/shared/lib/internal/deep.ts", "deep file");
    repo.create_file("apps/web/debug.log", "log output");
    repo.create_file("apps/web/dist/bundle.js", "compiled");
    repo.create_file("packages/ui/storybook-static/index.html", "storybook");
    repo.create_file("apps/web/.cache/data.json", "cache");
    repo.create_file("turbo.json", "{}");

    let packages = [
        "apps/web",
        "apps/docs",
        "packages/ui",
        "packages/shared",
        "",
    ];
    for pkg in packages {
        let with_index = repo.get_hashes(pkg);
        let without_index = repo.get_hashes_no_index(pkg);
        assert_eq!(
            with_index, without_index,
            "index vs no-index mismatch for package {:?}",
            pkg,
        );
    }

    let web = repo.get_hashes("apps/web");
    assert!(
        web.contains_key(&path("src/index.ts")),
        "modified file should be present"
    );
    assert!(
        !web.contains_key(&path("src/utils.ts")),
        "deleted file should be absent"
    );
    assert!(
        web.contains_key(&path("src/new-component.tsx")),
        "untracked in existing dir"
    );
    assert!(
        web.contains_key(&path("tests/app.test.ts")),
        "untracked in new dir"
    );
    assert!(
        !web.contains_key(&path("debug.log")),
        "gitignored by root .gitignore"
    );
    assert!(
        !web.contains_key(&path("dist/bundle.js")),
        "gitignored directory"
    );
    assert!(
        !web.contains_key(&path(".cache/data.json")),
        "gitignored directory"
    );

    let ui = repo.get_hashes("packages/ui");
    assert!(
        ui.contains_key(&path("src/dialog.tsx")),
        "untracked in existing dir"
    );
    assert!(
        !ui.contains_key(&path("storybook-static/index.html")),
        "gitignored by nested .gitignore"
    );
}

#[test]
fn test_superset_prefixes_produce_same_hashes_as_scoped_prefixes() {
    let repo = TestRepo::new();

    repo.create_file("pkg-a/src/index.ts", "a code");
    repo.create_file("pkg-a/package.json", "{}");
    repo.create_file("pkg-b/src/index.ts", "b code");
    repo.create_file("pkg-b/package.json", "{}");
    repo.create_file("pkg-c/src/index.ts", "c code");
    repo.create_file("pkg-c/package.json", "{}");
    repo.create_file("pkg-d/src/index.ts", "d code");
    repo.create_file("pkg-d/package.json", "{}");
    repo.create_file("package.json", "{}");
    repo.commit_all();

    repo.create_file("pkg-a/untracked-a.ts", "new a");
    repo.create_file("pkg-b/untracked-b.ts", "new b");
    repo.create_file("pkg-c/untracked-c.ts", "new c");
    repo.create_file("pkg-d/untracked-d.ts", "new d");

    let scoped_index = repo.build_scoped_repo_index(&["pkg-a", "pkg-b"]);

    let superset_index = repo.build_scoped_repo_index(&["pkg-a", "pkg-b", "pkg-c", "pkg-d"]);

    let scoped_a = repo.get_hashes_with_index("pkg-a", &scoped_index);
    let superset_a = repo.get_hashes_with_index("pkg-a", &superset_index);
    assert_eq!(
        scoped_a, superset_a,
        "pkg-a hashes differ between scoped and superset"
    );

    let scoped_b = repo.get_hashes_with_index("pkg-b", &scoped_index);
    let superset_b = repo.get_hashes_with_index("pkg-b", &superset_index);
    assert_eq!(
        scoped_b, superset_b,
        "pkg-b hashes differ between scoped and superset"
    );

    let superset_c = repo.get_hashes_with_index("pkg-c", &superset_index);
    assert!(superset_c.contains_key(&path("untracked-c.ts")));
    let superset_d = repo.get_hashes_with_index("pkg-d", &superset_index);
    assert!(superset_d.contains_key(&path("untracked-d.ts")));

    let no_index_a = repo.get_hashes_no_index("pkg-a");
    let no_index_b = repo.get_hashes_no_index("pkg-b");
    assert_eq!(
        superset_a, no_index_a,
        "pkg-a superset vs no-index mismatch"
    );
    assert_eq!(
        superset_b, no_index_b,
        "pkg-b superset vs no-index mismatch"
    );
}

#[test]
fn test_superset_prefixes_with_gitignore_produce_same_hashes() {
    let repo = TestRepo::new();

    repo.create_gitignore(".gitignore", "*.log\nbuild/\n");
    repo.create_gitignore("pkg-b/.gitignore", "tmp/\n");
    repo.create_file("pkg-a/src/index.ts", "a");
    repo.create_file("pkg-a/package.json", "{}");
    repo.create_file("pkg-b/src/index.ts", "b");
    repo.create_file("pkg-b/package.json", "{}");
    repo.create_file("pkg-c/src/index.ts", "c");
    repo.create_file("pkg-c/package.json", "{}");
    repo.create_file("package.json", "{}");
    repo.commit_all();

    repo.create_file("pkg-a/new.ts", "new");
    repo.create_file("pkg-a/debug.log", "log");
    repo.create_file("pkg-b/new.ts", "new");
    repo.create_file("pkg-b/tmp/cache.dat", "cache");
    repo.create_file("pkg-b/build/out.js", "out");
    repo.create_file("pkg-c/new.ts", "new");

    let scoped = repo.build_scoped_repo_index(&["pkg-a", "pkg-b"]);
    let superset = repo.build_scoped_repo_index(&["pkg-a", "pkg-b", "pkg-c"]);

    let scoped_a = repo.get_hashes_with_index("pkg-a", &scoped);
    let superset_a = repo.get_hashes_with_index("pkg-a", &superset);
    assert_eq!(
        scoped_a, superset_a,
        "pkg-a with gitignore: scoped vs superset"
    );
    assert!(
        !scoped_a.contains_key(&path("debug.log")),
        "log file should be gitignored"
    );
    assert!(scoped_a.contains_key(&path("new.ts")));

    let scoped_b = repo.get_hashes_with_index("pkg-b", &scoped);
    let superset_b = repo.get_hashes_with_index("pkg-b", &superset);
    assert_eq!(
        scoped_b, superset_b,
        "pkg-b with gitignore: scoped vs superset"
    );
    assert!(
        !scoped_b.contains_key(&path("tmp/cache.dat")),
        "tmp should be gitignored"
    );
    assert!(
        !scoped_b.contains_key(&path("build/out.js")),
        "build should be gitignored"
    );
}

#[test]
fn test_index_equivalence_with_staged_changes() {
    let repo = TestRepo::new();

    repo.create_file("pkg-a/src/index.ts", "original");
    repo.create_file("pkg-a/package.json", "{}");
    repo.create_file("package.json", "{}");
    repo.commit_all();

    repo.create_file("pkg-a/src/index.ts", "modified and staged");
    repo.stage_file("pkg-a/src/index.ts");

    let index_hashes = repo.get_hashes("pkg-a");
    let no_index_hashes = repo.get_hashes_no_index("pkg-a");

    assert_eq!(
        index_hashes, no_index_hashes,
        "staged file: index path must match no-index subprocess path"
    );

    let original_hash = {
        repo.create_file("pkg-a/src/index.ts", "original");
        let h = repo.get_hashes_no_index("pkg-a");
        repo.create_file("pkg-a/src/index.ts", "modified and staged");
        h
    };
    assert_ne!(
        index_hashes.get(&path("src/index.ts")),
        original_hash.get(&path("src/index.ts")),
        "staged file hash must differ from original committed content"
    );
}

#[test]
fn test_index_equivalence_with_staged_new_file() {
    let repo = TestRepo::new();

    repo.create_file("pkg-a/src/index.ts", "a");
    repo.create_file("pkg-a/package.json", "{}");
    repo.create_file("package.json", "{}");
    repo.commit_all();

    repo.create_file("pkg-a/src/new-file.ts", "brand new");
    repo.stage_file("pkg-a/src/new-file.ts");

    let index_hashes = repo.get_hashes("pkg-a");
    let no_index_hashes = repo.get_hashes_no_index("pkg-a");

    assert_eq!(
        index_hashes, no_index_hashes,
        "staged new file: index must match no-index"
    );
    assert!(
        index_hashes.contains_key(&path("src/new-file.ts")),
        "staged new file must appear in hashes"
    );
}

#[test]
fn test_index_equivalence_with_staged_deletion() {
    let repo = TestRepo::new();

    repo.create_file("pkg-a/src/index.ts", "a");
    repo.create_file("pkg-a/src/helper.ts", "helper");
    repo.create_file("pkg-a/package.json", "{}");
    repo.create_file("package.json", "{}");
    repo.commit_all();

    repo.delete_file("pkg-a/src/helper.ts");
    repo.git_cmd(&["add", "pkg-a/src/helper.ts"]);

    let index_hashes = repo.get_hashes("pkg-a");
    let no_index_hashes = repo.get_hashes_no_index("pkg-a");

    assert_eq!(
        index_hashes, no_index_hashes,
        "staged deletion: index must match no-index"
    );
    assert!(!index_hashes.contains_key(&path("src/helper.ts")));
}

#[test]
fn test_index_equivalence_comprehensive() {
    let repo = TestRepo::new();

    repo.create_gitignore(".gitignore", "*.log\ndist/\n");
    repo.create_file("pkg-a/src/index.ts", "a");
    repo.create_file("pkg-a/src/utils.ts", "utils");
    repo.create_file("pkg-a/package.json", "{}");
    repo.create_file("pkg-b/src/index.ts", "b");
    repo.create_file("pkg-b/package.json", "{}");
    repo.create_file("pkg-c/src/index.ts", "c");
    repo.create_file("pkg-c/package.json", "{}");
    repo.create_file("package.json", "{}");
    repo.commit_all();

    repo.create_file("pkg-a/src/index.ts", "a modified and staged");
    repo.stage_file("pkg-a/src/index.ts");

    repo.create_file("pkg-a/src/utils.ts", "utils modified");

    repo.create_file("pkg-a/src/new.ts", "new");

    repo.create_file("pkg-a/debug.log", "log");
    repo.create_file("pkg-a/dist/bundle.js", "bundle");

    repo.delete_file("pkg-b/src/index.ts");

    for pkg in &["pkg-a", "pkg-b", "pkg-c"] {
        let index_hashes = repo.get_hashes(pkg);
        let no_index_hashes = repo.get_hashes_no_index(pkg);
        assert_eq!(
            index_hashes, no_index_hashes,
            "{}: comprehensive equivalence failed",
            pkg
        );
    }

    let a = repo.get_hashes("pkg-a");
    assert!(
        a.contains_key(&path("src/new.ts")),
        "untracked file present"
    );
    assert!(
        !a.contains_key(&path("debug.log")),
        "gitignored log excluded"
    );
    assert!(
        !a.contains_key(&path("dist/bundle.js")),
        "gitignored dist excluded"
    );

    let b = repo.get_hashes("pkg-b");
    assert!(
        !b.contains_key(&path("src/index.ts")),
        "deleted file excluded"
    );
}

#[test]
fn test_index_equivalence_no_commits_graceful() {
    let (tmp, root) = test_utils::tmp_dir();
    test_utils::init_repo(&root);

    let full = root.join_unix_path(path("pkg-a/src/index.ts"));
    full.ensure_dir().unwrap();
    full.create_with_contents("a").unwrap();
    let pkg_json = root.join_unix_path(path("pkg-a/package.json"));
    pkg_json.create_with_contents("{}").unwrap();

    let scm = SCM::new(&root);
    let pkg = turbopath::AnchoredSystemPathBuf::try_from("pkg-a").unwrap();

    // Unborn repo has no .git/index yet, so build_repo_index returns None and
    // fallback package hashing still hashes the working-tree files.
    assert!(scm.build_repo_index(16).is_none());
    let hashes = scm
        .get_package_file_hashes::<&str>(&root, &pkg, &[], false, None)
        .unwrap();
    assert!(hashes.contains_key(&path("src/index.ts")));
    assert!(hashes.contains_key(&path("package.json")));
    assert_eq!(hashes.len(), 2);

    drop(tmp);
}

#[test]
fn test_index_equivalence_many_packages_mixed_state() {
    let repo = TestRepo::new();

    for i in 1..=6 {
        repo.create_file(&format!("pkg-{}/src/index.ts", i), &format!("pkg {}", i));
        repo.create_file(&format!("pkg-{}/package.json", i), "{}");
    }
    repo.create_file("package.json", "{}");
    repo.commit_all();

    repo.create_file("pkg-2/src/index.ts", "modified");
    repo.create_file("pkg-3/src/index.ts", "staged");
    repo.stage_file("pkg-3/src/index.ts");
    repo.create_file("pkg-4/src/new.ts", "new");
    repo.delete_file("pkg-5/src/index.ts");
    repo.create_file("pkg-6/src/staged-new.ts", "staged new");
    repo.stage_file("pkg-6/src/staged-new.ts");
    repo.create_file("pkg-6/src/untracked.ts", "untracked");

    for i in 1..=6 {
        let pkg = format!("pkg-{}", i);
        let index_hashes = repo.get_hashes(&pkg);
        let no_index_hashes = repo.get_hashes_no_index(&pkg);
        assert_eq!(
            index_hashes, no_index_hashes,
            "{}: mixed state equivalence failed",
            pkg
        );
    }
}

fn oidc_hashes_across_scm_paths(
    repo: &TestRepo,
    package_path: &str,
    inputs: &[&str],
    include_default_files: bool,
) -> GitHashes {
    let git = repo.scm();
    let manual = SCM::Manual(crate::FileHashMode::ContentOnly);
    let package = AnchoredSystemPathBuf::try_from(package_path).unwrap();
    let index = repo.build_repo_index();
    let indexed_scm = git.clone().with_repo_index(index);
    let indexed = indexed_scm
        .get_package_file_hashes(&repo.root, &package, inputs, include_default_files, None)
        .unwrap();

    for (label, scm) in [("Git without repo index", &git), ("Manual SCM", &manual)] {
        let hashes = scm
            .get_package_file_hashes(&repo.root, &package, inputs, include_default_files, None)
            .unwrap();
        assert_eq!(indexed, hashes, "{label}: package hashes must agree");
    }

    let global_expected: GitHashes = indexed
        .iter()
        .map(|(relative, hash)| (path(&format!("{package_path}/{relative}")), *hash))
        .collect();
    let files: Vec<_> = global_expected
        .keys()
        .map(|relative| AnchoredSystemPathBuf::try_from(relative.as_str()).unwrap())
        .collect();
    for (label, scm) in [("Git", &git), ("Manual", &manual)] {
        let strict = scm.hash_files(&repo.root, files.iter()).unwrap();
        let discovered = scm.hash_discovered_files(&repo.root, files.iter()).unwrap();
        assert_eq!(global_expected, strict, "{label}: hash_files must agree");
        assert_eq!(
            global_expected, discovered,
            "{label}: hash_discovered_files must agree"
        );
    }
    indexed
}

fn oidc_env_content(token: &str, other: &str) -> String {
    format!("# preserve this comment\nexport VERCEL_OIDC_TOKEN=\"{token}\"\nOTHER={other}\n")
}

fn oidc_env_hashes(repo: &TestRepo) -> GitHashes {
    let defaults = oidc_hashes_across_scm_paths(repo, "apps/web", &[], false);
    assert_eq!(defaults.len(), 1);
    assert!(defaults.contains_key(&path(".env.local")));
    for include_default_files in [false, true] {
        let explicit =
            oidc_hashes_across_scm_paths(repo, "apps/web", &[".env.local"], include_default_files);
        assert_eq!(defaults, explicit, "explicit and default inputs must agree");
    }
    defaults
}

#[test]
fn test_oidc_env_local_clean_tracked_and_dirty_rotation() {
    let repo = TestRepo::new();
    repo.create_file("package.json", "{}");
    repo.commit_all();
    repo.create_file("apps/web/.env.local", &oidc_env_content("initial", "keep"));
    let before_commit = oidc_env_hashes(&repo);
    repo.commit_all();

    let index = repo.build_repo_index();
    let (raw_hashes, to_hash) = index.get_package_hashes(&path("apps/web")).unwrap();
    assert!(to_hash.is_empty(), "fixture must be clean after committing");
    assert_eq!(raw_hashes.len(), 1);
    assert_ne!(
        raw_hashes[&path(".env.local")],
        before_commit[&path(".env.local")]
    );
    assert_eq!(before_commit, oidc_env_hashes(&repo));

    repo.create_file(
        "apps/web/.env.local",
        &oidc_env_content("a-much-longer-rotated-token", "keep"),
    );
    let dirty_index = repo.build_repo_index();
    let (_, to_hash) = dirty_index.get_package_hashes(&path("apps/web")).unwrap();
    assert!(to_hash.contains(&path("apps/web/.env.local")));
    assert_eq!(before_commit, oidc_env_hashes(&repo));

    repo.commit_all();
    let clean_index = repo.build_repo_index();
    let (rotated_raw_hashes, to_hash) = clean_index.get_package_hashes(&path("apps/web")).unwrap();
    assert!(to_hash.is_empty());
    assert_ne!(
        raw_hashes, rotated_raw_hashes,
        "Git's raw token OID changes"
    );
    assert_eq!(before_commit, oidc_env_hashes(&repo));

    repo.create_file(
        "apps/web/.env.local",
        &oidc_env_content("a-much-longer-rotated-token", "changed-other-value"),
    );
    let other_changed = oidc_env_hashes(&repo);
    assert_ne!(
        before_commit, other_changed,
        "OTHER must invalidate the hash"
    );
    repo.commit_all();
    assert_eq!(other_changed, oidc_env_hashes(&repo));
}

#[test]
fn test_oidc_env_local_untracked_rotation() {
    let repo = TestRepo::new();
    repo.create_file("package.json", "{}");
    repo.commit_all();
    repo.create_file("apps/web/.env.local", &oidc_env_content("initial", "keep"));

    let index = repo.build_repo_index();
    let (raw_hashes, to_hash) = index.get_package_hashes(&path("apps/web")).unwrap();
    assert!(raw_hashes.is_empty(), "token fixture must not be tracked");
    assert!(to_hash.contains(&path("apps/web/.env.local")));
    let original = oidc_env_hashes(&repo);

    repo.create_file(
        "apps/web/.env.local",
        &oidc_env_content("rotated-untracked-token", "keep"),
    );
    assert_eq!(original, oidc_env_hashes(&repo));
    repo.create_file(
        "apps/web/.env.local",
        &oidc_env_content("rotated-untracked-token", "changed-other-value"),
    );
    assert_ne!(original, oidc_env_hashes(&repo));
}

#[test]
fn test_oidc_env_local_ignored_explicit_inputs() {
    let repo = TestRepo::new();
    repo.create_gitignore(".gitignore", ".env.local\n");
    repo.create_file("package.json", "{}");
    repo.commit_all();
    repo.create_file("apps/web/.env.local", &oidc_env_content("initial", "keep"));
    repo.git_cmd(&["check-ignore", "apps/web/.env.local"]);

    let index = repo.build_repo_index();
    let (raw_hashes, to_hash) = index.get_package_hashes(&path("apps/web")).unwrap();
    assert!(raw_hashes.is_empty());
    assert!(
        to_hash.is_empty(),
        "ignored token must not enter default inputs"
    );
    assert!(oidc_hashes_across_scm_paths(&repo, "apps/web", &[], false).is_empty());

    let mut original = None;
    for input in [".env.local", ".env.*"] {
        for include_default_files in [false, true] {
            let hashes =
                oidc_hashes_across_scm_paths(&repo, "apps/web", &[input], include_default_files);
            assert_eq!(hashes.len(), 1, "explicit input must include ignored token");
            assert!(hashes.contains_key(&path(".env.local")));
            if let Some(ref expected) = original {
                assert_eq!(expected, &hashes);
            } else {
                original = Some(hashes);
            }
        }
    }
    let original = original.unwrap();
    repo.create_file(
        "apps/web/.env.local",
        &oidc_env_content("rotated-ignored-token", "keep"),
    );
    for include_default_files in [false, true] {
        assert_eq!(
            original,
            oidc_hashes_across_scm_paths(&repo, "apps/web", &[".env.local"], include_default_files,),
        );
    }
    repo.create_file(
        "apps/web/.env.local",
        &oidc_env_content("rotated-ignored-token", "changed-other-value"),
    );
    let changed = oidc_hashes_across_scm_paths(&repo, "apps/web", &[".env.local"], false);
    assert_ne!(original, changed);
    assert_eq!(
        changed,
        oidc_hashes_across_scm_paths(&repo, "apps/web", &[".env.local"], true),
    );
}

#[test]
fn test_oidc_token_rotation_invalidates_ordinary_env_filenames() {
    let repo = TestRepo::new();
    let filenames = [
        ".env.local",
        ".env",
        ".env.production",
        ".env.development.local",
        "prefixed.env.local",
        ".env.local.bak",
    ];
    for filename in filenames {
        repo.create_file(
            &format!("apps/web/{filename}"),
            &oidc_env_content("initial", "keep"),
        );
    }
    repo.commit_all();
    let original = oidc_hashes_across_scm_paths(&repo, "apps/web", &[], false);
    assert_eq!(original.len(), filenames.len());
    assert_eq!(
        original,
        oidc_hashes_across_scm_paths(&repo, "apps/web", &filenames, false),
    );

    for filename in filenames {
        repo.create_file(
            &format!("apps/web/{filename}"),
            &oidc_env_content("a-longer-rotated-token", "keep"),
        );
    }
    let rotated = oidc_hashes_across_scm_paths(&repo, "apps/web", &[], false);
    assert_eq!(rotated.len(), filenames.len());
    for filename in filenames {
        if filename == ".env.local" {
            assert_eq!(original[&path(filename)], rotated[&path(filename)]);
        } else {
            assert_ne!(
                original[&path(filename)],
                rotated[&path(filename)],
                "token rotation must invalidate ordinary filename {filename}",
            );
        }
    }
    assert_eq!(
        rotated,
        oidc_hashes_across_scm_paths(&repo, "apps/web", &filenames, false),
    );
    repo.commit_all();
    assert_eq!(
        rotated,
        oidc_hashes_across_scm_paths(&repo, "apps/web", &[], false)
    );
    assert_eq!(
        rotated,
        oidc_hashes_across_scm_paths(&repo, "apps/web", &filenames, false),
    );
}

#[test]
fn test_no_index_hashes_follow_the_files_in_both_object_formats() {
    for object_format in ["sha1", "sha256"] {
        let repo = TestRepo::new_with_object_format(object_format);
        let hash = |inputs: &[&str]| {
            let package = AnchoredSystemPathBuf::try_from("packages/a").unwrap();
            repo.scm()
                .get_package_file_hashes(&repo.root, &package, inputs, true, None)
                .unwrap()
        };
        let sorted_paths = |hashes: &GitHashes| {
            let mut paths: Vec<String> = hashes.keys().map(|path| path.to_string()).collect();
            paths.sort();
            paths
        };
        repo.git_cmd(&["config", "core.autocrlf", "false"]);
        repo.create_gitignore(".gitignore", "*.log\n");
        repo.create_file("packages/a/package.json", "{}\n");
        repo.create_file("packages/a/src/index.ts", "index\n");
        repo.create_file("packages/a/tests/index.test.ts", "test\n");
        let untracked = hash(&[]);
        repo.commit_all();

        assert_eq!(
            hash(&[]),
            untracked,
            "{object_format}: a first commit changes no hash"
        );

        repo.create_file("packages/a/tracked.log", "tracked but ignored\n");
        repo.git_cmd(&["add", "--force", "packages/a/tracked.log"]);
        repo.commit_all();
        let clean = hash(&[]);
        assert_eq!(
            sorted_paths(&clean),
            [
                "package.json",
                "src/index.ts",
                "tests/index.test.ts",
                "tracked.log"
            ],
            "{object_format}"
        );
        assert_eq!(
            sorted_paths(&hash(&["!tests/**"])),
            ["package.json", "src/index.ts", "tracked.log"],
            "{object_format}: an exclusion matches committed files"
        );

        repo.create_file("packages/a/src/index.ts", "edited index\n");
        let edited = hash(&[]);
        assert_ne!(edited, clean, "{object_format}");
        repo.commit_all();
        assert_eq!(
            hash(&[]),
            edited,
            "{object_format}: a commit changes no hash"
        );

        repo.delete_file("packages/a/src/index.ts");
        assert_eq!(
            sorted_paths(&hash(&[])),
            ["package.json", "tests/index.test.ts", "tracked.log"],
            "{object_format}: an uncommitted deletion leaves the hash"
        );

        repo.git_cmd(&["config", "core.autocrlf", "true"]);
        repo.git_cmd(&["checkout", "--", "packages/a/src/index.ts"]);
        assert_eq!(
            hash(&[]),
            edited,
            "{object_format}: line endings converted on checkout change no hash"
        );
    }
}

#[test]
fn test_no_index_tracked_output_keeps_its_input_hash_in_both_object_formats() {
    for object_format in ["sha1", "sha256"] {
        let repo = TestRepo::new_with_object_format(object_format);
        repo.create_file("packages/a/gen/api.ts", "generated\n");
        let as_input = repo.get_hashes_no_index("packages/a");
        repo.git_cmd(&["add", "."]);

        let package = AnchoredSystemPathBuf::try_from("packages/a").unwrap();
        let as_tracked_output = repo
            .scm()
            .get_tracked_output_hashes(&repo.root, &package, &["gen/**".to_owned()], &[])
            .unwrap();

        assert_eq!(as_tracked_output, as_input, "{object_format}");
    }
}

#[test]
fn test_no_index_hashes_follow_the_submodule_revision_in_both_object_formats() {
    for (object_format, object_id_len) in [("sha1", 40), ("sha256", 64)] {
        let repo = TestRepo::new_with_object_format(object_format);
        let submodule = repo.root.join_unix_path(path("packages/a/vendor"));
        submodule.create_dir_all().unwrap();
        let hash_at_revision = |digit: &str| {
            let object_id = digit.repeat(object_id_len);
            let cache_info = format!("160000,{object_id},packages/a/vendor");
            repo.git_cmd(&["update-index", "--add", "--cacheinfo", &cache_info]);
            repo.git_cmd(&["commit", "-m", "move the submodule"]);
            repo.get_hashes_no_index("packages/a")
        };

        let before = hash_at_revision("1");
        let after = hash_at_revision("2");

        assert!(before.contains_key(&path("vendor")), "{object_format}");
        assert_ne!(before, after, "{object_format}");
    }
}

#[test]
fn test_sha256_index_is_not_read_as_sha1() {
    let repo = TestRepo::new_with_object_format("sha256");
    // The SHA-1 reader takes bytes 20 and 21 of this id for the length of the
    // path, and slices past the end of the index.
    let object_id = format!("{}008d{}", "11".repeat(20), "11".repeat(10));
    let cache_info = format!("100644,{object_id},package.json");
    repo.git_cmd(&["update-index", "--add", "--cacheinfo", &cache_info]);

    assert!(repo.scm().build_repo_index(16).is_none());
}
