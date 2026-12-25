//! `RepositoryIgnore` must answer for its own repository root even when the
//! process inherits `GIT_DIR`, `GIT_WORK_TREE`, or `GIT_INDEX_FILE` (for
//! example, when `turbo` runs inside a Git hook in a linked worktree).
//!
//! Environment variables are process-wide, so this file holds a single test
//! binary of its own.

#![allow(clippy::unwrap_used, clippy::expect_used)]
#![allow(clippy::disallowed_methods)]

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use turborepo_repository_watcher::RepositoryIgnore;

fn git(dir: &Path, args: &[&str]) {
    let output = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .output()
        .expect("failed to run git");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn hook_git_dir(worktree: &Path) -> PathBuf {
    let dot_git = fs::read_to_string(worktree.join(".git")).unwrap();
    let gitdir = dot_git
        .strip_prefix("gitdir: ")
        .expect("linked worktree .git is a gitdir pointer")
        .trim();
    let gitdir = PathBuf::from(gitdir);
    if gitdir.is_absolute() {
        gitdir
    } else {
        worktree.join(gitdir)
    }
}

fn assert_ignore_contract(model: &RepositoryIgnore, nested_root: &Path, worktree: &Path) {
    assert!(
        !model.is_relevant(&nested_root.join("untracked.parent"), false),
        "parent .gitignore rule must apply to nested root"
    );
    assert!(
        !model.is_relevant(&nested_root.join("untracked.info"), false),
        "shared info/exclude rule must apply in linked worktree"
    );
    assert!(
        !model.is_relevant(&nested_root.join("ignored_dir/inside.txt"), false),
        "files below an ignored directory must stay ignored"
    );
    assert!(
        model.is_relevant(&nested_root.join("tracked.parent"), false),
        "force-tracked file must stay relevant even when ignored"
    );
    assert!(
        model.is_relevant(&nested_root.join("src/index.ts"), false),
        "ordinary source file must stay relevant"
    );

    let parent_gitignore = fs::canonicalize(worktree.join(".gitignore")).unwrap();
    assert!(
        model.control_paths().contains(&parent_gitignore),
        "parent .gitignore from the linked worktree must be a control path"
    );
}

#[test]
fn repository_ignore_ignores_inherited_git_env_redirections() {
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("repo");
    let app = repo.join("packages/app");
    fs::create_dir_all(app.join("src")).unwrap();
    fs::write(repo.join(".gitignore"), "*.parent\nignored_dir/\n").unwrap();
    fs::write(app.join("package.json"), "{\"name\":\"app\"}\n").unwrap();
    fs::write(app.join("src/index.ts"), "export {};\n").unwrap();
    fs::write(app.join("tracked.parent"), "tracked\n").unwrap();

    git(&repo, &["init", "-q"]);
    git(&repo, &["config", "user.name", "test"]);
    git(&repo, &["config", "user.email", "test@example.com"]);
    fs::write(repo.join(".git/info/exclude"), "*.info\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["add", "-f", "packages/app/tracked.parent"]);
    git(&repo, &["commit", "-qm", "init"]);

    let worktree = temp.path().join("worktree");
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            worktree.to_str().unwrap(),
            "-b",
            "side",
        ],
    );
    let nested_root = worktree.join("packages/app");
    fs::create_dir_all(nested_root.join("ignored_dir")).unwrap();
    fs::write(nested_root.join("untracked.parent"), "ignored\n").unwrap();
    fs::write(nested_root.join("untracked.info"), "ignored\n").unwrap();
    fs::write(nested_root.join("ignored_dir/inside.txt"), "ignored\n").unwrap();

    let other = temp.path().join("other");
    fs::create_dir_all(&other).unwrap();
    git(&other, &["init", "-q"]);

    struct EnvGuard;
    impl Drop for EnvGuard {
        fn drop(&mut self) {
            // SAFETY: this test binary contains a single test.
            unsafe {
                std::env::remove_var("GIT_DIR");
                std::env::remove_var("GIT_WORK_TREE");
                std::env::remove_var("GIT_INDEX_FILE");
            }
        }
    }
    let _guard = EnvGuard;

    // SAFETY: this test binary contains a single test.
    unsafe {
        std::env::set_var("GIT_DIR", hook_git_dir(&worktree));
        std::env::remove_var("GIT_WORK_TREE");
        std::env::remove_var("GIT_INDEX_FILE");
    }
    let hook_model = RepositoryIgnore::new(&nested_root);
    assert_ignore_contract(&hook_model, &nested_root, &worktree);

    // SAFETY: this test binary contains a single test.
    unsafe {
        std::env::set_var("GIT_DIR", other.join(".git"));
        std::env::set_var("GIT_WORK_TREE", &other);
        std::env::set_var("GIT_INDEX_FILE", other.join(".git/index"));
    }
    let redirected_model = RepositoryIgnore::new(&nested_root);
    assert_ignore_contract(&redirected_model, &nested_root, &worktree);

    assert!(!redirected_model.refresh());
    assert_ignore_contract(&redirected_model, &nested_root, &worktree);
}
