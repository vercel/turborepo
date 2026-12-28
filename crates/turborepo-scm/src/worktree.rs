//! Git worktree detection for cache sharing between linked worktrees.
//!
//! This module provides functionality to detect whether the current repository
//! is a Git worktree and, if so, locate the main worktree's root directory.
//! This enables linked worktrees to share the local cache with the main
//! worktree.
#![allow(clippy::disallowed_methods)]

use turbopath::{AbsoluteSystemPath, AbsoluteSystemPathBuf};

use crate::Error;

/// Information about the Git worktree configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeInfo {
    /// The root of the current worktree
    pub worktree_root: AbsoluteSystemPathBuf,
    /// The root of the main worktree
    pub main_worktree_root: AbsoluteSystemPathBuf,
    /// The root of the git repository (resolved from `--show-cdup`).
    /// Captured here to avoid a redundant subprocess in `SCM::new`.
    pub git_root: AbsoluteSystemPathBuf,
}

impl WorktreeInfo {
    /// Returns true if running in a linked worktree (not the main worktree).
    pub fn is_linked_worktree(&self) -> bool {
        self.worktree_root != self.main_worktree_root
    }

    /// Detect worktree configuration from a path within a Git repository.
    ///
    /// Walks up from `path` to the nearest directory Git treats as a
    /// repository, then reads the git metadata directly from the filesystem
    /// instead of spawning a `git rev-parse` subprocess.
    #[tracing::instrument]
    pub fn detect(path: &AbsoluteSystemPath) -> Result<Self, Error> {
        let worktree_root = find_git_ancestor(path)?;
        let dot_git = worktree_root.join_component(".git");
        let dot_git_meta = std::fs::symlink_metadata(dot_git.as_std_path())
            .map_err(|e| Error::git_error(format!("failed to stat .git: {}", e)))?;

        if dot_git_meta.is_dir() {
            // Main worktree: .git is a directory.
            Ok(Self {
                worktree_root: worktree_root.clone(),
                main_worktree_root: worktree_root.clone(),
                git_root: worktree_root,
            })
        } else if dot_git_meta.is_file() {
            // Linked worktree: .git is a file containing "gitdir: <path>".
            let content = std::fs::read_to_string(dot_git.as_std_path())
                .map_err(|e| Error::git_error(format!("failed to read .git file: {}", e)))?;
            let gitdir_path = content
                .strip_prefix("gitdir: ")
                .ok_or_else(|| {
                    Error::git_error(format!(
                        ".git file has unexpected format (expected 'gitdir: ...'): {:?}",
                        content.trim()
                    ))
                })?
                .trim();

            // Resolve the gitdir path (may be relative to the worktree root)
            let gitdir = if std::path::Path::new(gitdir_path).is_absolute() {
                AbsoluteSystemPathBuf::try_from(gitdir_path)?
            } else {
                let resolved = worktree_root.as_std_path().join(gitdir_path);
                AbsoluteSystemPathBuf::try_from(resolved.as_path())?.to_realpath()?
            };

            // Read commondir to find the main .git directory.
            // commondir is relative to the gitdir (e.g., "../.." points from
            // .git/worktrees/<name> back to .git).
            let commondir_file = gitdir.join_component("commondir");
            let commondir_content = std::fs::read_to_string(commondir_file.as_std_path())
                .map_err(|e| Error::git_error(format!("failed to read commondir: {}", e)))?;
            let commondir_rel = commondir_content.trim();

            let git_common_path = if std::path::Path::new(commondir_rel).is_absolute() {
                AbsoluteSystemPathBuf::try_from(commondir_rel)?
            } else {
                let resolved = gitdir.as_std_path().join(commondir_rel);
                AbsoluteSystemPathBuf::try_from(resolved.as_path())?.to_realpath()?
            };

            // The main worktree root is the parent of the common .git directory.
            let main_worktree_root = git_common_path
                .parent()
                .map(|p| p.to_owned())
                .ok_or_else(|| Error::git_error("git common dir has no parent directory"))?;

            Ok(Self {
                worktree_root: worktree_root.clone(),
                main_worktree_root,
                git_root: worktree_root,
            })
        } else {
            Err(Error::git_error(
                ".git exists but is neither a directory nor a file",
            ))
        }
    }
}

/// Resolve the git directory for a repository root, handling both a main
/// worktree (`.git` is a directory) and a linked worktree (`.git` is a
/// `gitdir: <path>` pointer file). The per-worktree files — most notably
/// `index` — live in the resolved directory.
pub fn resolve_git_dir(worktree_root: &AbsoluteSystemPath) -> Result<AbsoluteSystemPathBuf, Error> {
    let dot_git = worktree_root.join_component(".git");
    let dot_git_meta = std::fs::symlink_metadata(dot_git.as_std_path())
        .map_err(|e| Error::git_error(format!("failed to stat .git: {}", e)))?;

    if dot_git_meta.is_dir() {
        return Ok(dot_git);
    }
    if !dot_git_meta.is_file() {
        return Err(Error::git_error(
            ".git exists but is neither a directory nor a file",
        ));
    }

    let content = std::fs::read_to_string(dot_git.as_std_path())
        .map_err(|e| Error::git_error(format!("failed to read .git file: {}", e)))?;
    let gitdir_path = content
        .strip_prefix("gitdir: ")
        .ok_or_else(|| {
            Error::git_error(format!(
                ".git file has unexpected format (expected 'gitdir: ...'): {:?}",
                content.trim()
            ))
        })?
        .trim();

    if std::path::Path::new(gitdir_path).is_absolute() {
        Ok(AbsoluteSystemPathBuf::try_from(gitdir_path)?)
    } else {
        let resolved = worktree_root.as_std_path().join(gitdir_path);
        Ok(AbsoluteSystemPathBuf::try_from(resolved.as_path())?.to_realpath()?)
    }
}

/// Whether `dot_git` holds the metadata Git resolves a repository through: a
/// pointer file, or a directory with `HEAD` and the common directory's
/// `objects` and `refs`.
///
/// Git walks past an empty or half-initialized `.git` directory and keeps
/// looking up the tree. A repository may keep refs and objects in a common
/// directory (`commondir` / `GIT_COMMON_DIR`) or objects in an external store
/// (`GIT_OBJECT_DIRECTORY`).
fn is_git_repository_entry(dot_git: &AbsoluteSystemPath, cwd: &std::path::Path) -> bool {
    let objects_dir = std::env::var_os("GIT_OBJECT_DIRECTORY");
    let common_dir = std::env::var_os("GIT_COMMON_DIR");
    is_git_repository_entry_with(dot_git, objects_dir.as_deref(), common_dir.as_deref(), cwd)
}

fn is_git_repository_entry_with(
    dot_git: &AbsoluteSystemPath,
    objects_dir: Option<&std::ffi::OsStr>,
    common_dir: Option<&std::ffi::OsStr>,
    cwd: &std::path::Path,
) -> bool {
    let dot_git = dot_git.as_std_path();
    if dot_git.is_file() {
        return true;
    }
    if !dot_git.is_dir() || !dot_git.join("HEAD").is_file() {
        return false;
    }

    let common_dir = match common_dir {
        Some(dir) if !dir.is_empty() => resolve_relative_dir(cwd, std::path::Path::new(dir)),
        _ => {
            let commondir = dot_git.join("commondir");
            if commondir.is_file() {
                let Ok(dir) = std::fs::read_to_string(&commondir) else {
                    return false;
                };
                let dir = dir.trim();
                if dir.is_empty() {
                    return false;
                }
                resolve_relative_dir(dot_git, std::path::Path::new(dir))
            } else {
                dot_git.to_path_buf()
            }
        }
    };
    if !common_dir.join("refs").is_dir() {
        return false;
    }
    if common_dir.join("objects").is_dir() {
        return true;
    }
    objects_dir.is_some_and(|objects_dir| {
        let objects_dir = std::path::Path::new(objects_dir);
        !objects_dir.as_os_str().is_empty() && resolve_relative_dir(cwd, objects_dir).is_dir()
    })
}

fn resolve_relative_dir(base: &std::path::Path, path: &std::path::Path) -> std::path::PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        base.join(path)
    }
}

/// Walk up from `path` looking for a directory Git itself treats as a
/// repository.
fn find_git_ancestor(path: &AbsoluteSystemPath) -> Result<AbsoluteSystemPathBuf, Error> {
    let mut current = path.to_owned();
    loop {
        let dot_git = current.join_component(".git");
        if is_git_repository_entry(&dot_git, path.as_std_path()) {
            return Ok(current);
        }
        match current.parent() {
            Some(parent) => current = parent.to_owned(),
            None => {
                return Err(Error::git_error(format!(
                    "not a git repository (or any parent up to root): {}",
                    path
                )));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    use turbopath::AbsoluteSystemPathBuf;

    use super::*;

    /// Derive the main worktree root from the git common directory path.
    /// Only used by the subprocess-based test helper for equivalence testing.
    fn resolve_main_worktree_root(
        cwd: &AbsoluteSystemPath,
        git_common_dir: &str,
    ) -> Result<AbsoluteSystemPathBuf, Error> {
        let git_common_path = if std::path::Path::new(git_common_dir).is_absolute() {
            AbsoluteSystemPathBuf::try_from(git_common_dir).unwrap()
        } else {
            let resolved = cwd.as_std_path().join(git_common_dir);
            AbsoluteSystemPathBuf::try_from(resolved.as_path())
                .unwrap()
                .to_realpath()
                .unwrap()
        };

        git_common_path
            .parent()
            .map(|p| p.to_owned())
            .ok_or_else(|| Error::git_error("git common dir has no parent directory"))
    }

    fn tmp_dir() -> (tempfile::TempDir, AbsoluteSystemPathBuf) {
        let tmp_dir = tempfile::tempdir().unwrap();
        let dir = AbsoluteSystemPathBuf::try_from(tmp_dir.path())
            .unwrap()
            .to_realpath()
            .unwrap();
        (tmp_dir, dir)
    }

    fn require_git_cmd(cwd: &AbsoluteSystemPath, args: &[&str]) {
        let mut cmd = Command::new("git");
        cmd.args(args).current_dir(cwd);
        let output = cmd.output().unwrap();
        assert!(
            output.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn setup_repository(repo_root: &AbsoluteSystemPath) {
        let cmds: &[&[&str]] = &[
            &["init", "."],
            &["config", "--local", "user.name", "test"],
            &["config", "--local", "user.email", "test@example.com"],
        ];
        for cmd in cmds {
            require_git_cmd(repo_root, cmd);
        }
        // Create an initial commit so we can create worktrees
        repo_root
            .join_component("README.md")
            .create_with_contents("# Test")
            .unwrap();
        require_git_cmd(repo_root, &["add", "."]);
        require_git_cmd(repo_root, &["commit", "-m", "Initial commit"]);
    }

    #[test]
    fn test_main_worktree_detection() {
        let (_tmp, repo_root) = tmp_dir();
        setup_repository(&repo_root);

        let info = WorktreeInfo::detect(&repo_root).unwrap();

        assert_eq!(info.worktree_root, repo_root);
        assert_eq!(info.main_worktree_root, repo_root);
        assert_eq!(info.git_root, repo_root);
        assert!(!info.is_linked_worktree());
    }

    #[test]
    fn test_linked_worktree_detection() {
        let (_tmp, repo_root) = tmp_dir();
        setup_repository(&repo_root);

        // Create a linked worktree inside our temp directory
        let worktree_path = repo_root.join_component("worktree-linked");
        require_git_cmd(
            &repo_root,
            &[
                "worktree",
                "add",
                worktree_path.as_str(),
                "-b",
                "test-branch-detection",
            ],
        );

        let info = WorktreeInfo::detect(&worktree_path).unwrap();

        assert_eq!(info.worktree_root, worktree_path);
        assert_eq!(info.main_worktree_root, repo_root);
        assert_eq!(info.git_root, worktree_path);
        assert!(info.is_linked_worktree());
    }

    #[test]
    fn test_resolve_git_dir_main_and_linked() {
        let (_tmp, repo_root) = tmp_dir();
        setup_repository(&repo_root);

        // Main worktree: .git directory.
        let main_git_dir = resolve_git_dir(&repo_root).unwrap();
        assert_eq!(main_git_dir, repo_root.join_component(".git"));

        let worktree_path = repo_root.join_component("worktree-gitdir");
        require_git_cmd(
            &repo_root,
            &[
                "worktree",
                "add",
                worktree_path.as_str(),
                "-b",
                "test-branch-gitdir",
            ],
        );

        // Linked worktree: .git is a pointer file; the resolved gitdir holds
        // the per-worktree index.
        let linked_git_dir = resolve_git_dir(&worktree_path).unwrap();
        assert_ne!(linked_git_dir, worktree_path.join_component(".git"));
        assert!(linked_git_dir.join_component("index").exists());
    }

    #[test]
    fn test_repo_index_works_in_linked_worktree() {
        let (_tmp, repo_root) = tmp_dir();
        setup_repository(&repo_root);

        let worktree_path = repo_root.join_component("worktree-index");
        require_git_cmd(
            &repo_root,
            &[
                "worktree",
                "add",
                worktree_path.as_str(),
                "-b",
                "test-branch-index",
            ],
        );

        // The repo-index fast path must work from a linked worktree; before the
        // `.git` pointer file was resolved, this returned None and every
        // package fell back to git subprocesses.
        let scm = crate::SCM::new(&worktree_path);
        let index = scm
            .build_tracked_repo_index_eager()
            .expect("tracked repo index should build in a linked worktree");
        let (hashes, _to_hash) = index
            .get_package_hashes(&turbopath::RelativeUnixPathBuf::new("").unwrap())
            .unwrap();
        assert!(
            hashes.keys().any(|path| path.as_str() == "README.md"),
            "committed file should be present in the worktree index: {hashes:?}"
        );
    }

    #[test]
    fn test_non_git_directory() {
        let (_tmp, dir) = tmp_dir();
        // Don't initialize git - just use the temp directory

        let result = WorktreeInfo::detect(&dir);
        assert!(result.is_err());
    }

    #[test]
    fn test_subdirectory_detection() {
        let (_tmp, repo_root) = tmp_dir();
        setup_repository(&repo_root);

        // Create a subdirectory
        let subdir = repo_root.join_component("packages").join_component("app");
        subdir.create_dir_all().unwrap();

        let info = WorktreeInfo::detect(&subdir).unwrap();

        assert_eq!(info.worktree_root, repo_root);
        assert_eq!(info.main_worktree_root, repo_root);
        // git_root should resolve to repo_root even when called from subdir
        assert_eq!(info.git_root, repo_root);
        assert!(!info.is_linked_worktree());
    }

    #[test]
    fn test_external_git_object_store_is_a_repository_entry() {
        let (_tmp, repo_root) = tmp_dir();
        let worktree = repo_root.join_component("workspace");
        let dot_git = worktree.join_component(".git");
        dot_git.create_dir_all().unwrap();
        dot_git
            .join_component("HEAD")
            .create_with_contents("ref: refs/heads/main\n")
            .unwrap();
        dot_git.join_component("refs").create_dir_all().unwrap();
        let objects = repo_root.join_component("objects");
        objects.create_dir_all().unwrap();
        let cwd = worktree.as_std_path();

        assert!(!is_git_repository_entry_with(&dot_git, None, None, cwd));
        assert!(is_git_repository_entry_with(
            &dot_git,
            Some(objects.as_std_path().as_os_str()),
            None,
            cwd
        ));
        assert!(is_git_repository_entry_with(
            &dot_git,
            Some(std::ffi::OsStr::new("../objects")),
            None,
            cwd
        ));
        assert!(!is_git_repository_entry_with(
            &dot_git,
            Some(std::ffi::OsStr::new("../missing")),
            None,
            cwd
        ));
        assert!(!is_git_repository_entry_with(
            &dot_git,
            Some(std::ffi::OsStr::new("")),
            None,
            cwd
        ));

        // A relative store is interpreted from the directory Git runs in, not
        // from the repository root found above it.
        let subdir = worktree.join_component("packages").join_component("app");
        subdir.create_dir_all().unwrap();
        let subdir_cwd = subdir.as_std_path();
        assert!(!is_git_repository_entry_with(
            &dot_git,
            Some(std::ffi::OsStr::new("../../objects")),
            None,
            subdir_cwd
        ));
        assert!(is_git_repository_entry_with(
            &dot_git,
            Some(std::ffi::OsStr::new("../../../objects")),
            None,
            subdir_cwd
        ));
    }

    #[test]
    fn test_common_directory_metadata_is_a_repository_entry() {
        let (_tmp, repo_root) = tmp_dir();
        setup_repository(&repo_root);

        let nested = repo_root.join_component("nested");
        let dot_git = nested.join_component(".git");
        dot_git.create_dir_all().unwrap();
        dot_git
            .join_component("HEAD")
            .create_with_contents("ref: refs/heads/main\n")
            .unwrap();
        let common = nested.join_component("common");
        common.join_component("objects").create_dir_all().unwrap();
        common.join_component("refs").create_dir_all().unwrap();
        dot_git
            .join_component("commondir")
            .create_with_contents("../common\n")
            .unwrap();

        let info = WorktreeInfo::detect(&nested).unwrap();
        let subprocess = detect_via_subprocess(&nested).unwrap();

        assert_eq!(info.worktree_root, nested);
        assert_eq!(info.git_root, nested);
        assert_eq!(info.worktree_root, subprocess.worktree_root);
    }

    #[test]
    fn test_empty_nested_git_directory_is_not_the_git_root() {
        let (_tmp, repo_root) = tmp_dir();
        setup_repository(&repo_root);

        let subdir = repo_root.join_component("workspace");
        subdir.create_dir_all().unwrap();
        subdir.join_component(".git").create_dir_all().unwrap();

        let info = WorktreeInfo::detect(&subdir).unwrap();
        let subprocess = detect_via_subprocess(&subdir).unwrap();

        assert_eq!(info.worktree_root, repo_root);
        assert_eq!(
            info.git_root, subprocess.git_root,
            "an empty .git directory must resolve to the same root as git"
        );
        assert!(!info.is_linked_worktree());
    }

    #[test]
    fn test_linked_worktree_outside_main_repo() {
        // Reproduces the real-world scenario where the worktree lives at a sibling
        // path (e.g. ~/Vercel/front-worktree/branch) rather than inside the main
        // repo (~/Vercel/front). git_root must resolve to the worktree root so
        // that path anchoring works correctly in the SCM layer.
        let (_tmp_main, repo_root) = tmp_dir();
        let (_tmp_wt, worktree_parent) = tmp_dir();
        setup_repository(&repo_root);

        let worktree_path = worktree_parent.join_component("my-branch");
        require_git_cmd(
            &repo_root,
            &[
                "worktree",
                "add",
                worktree_path.as_str(),
                "-b",
                "test-branch-outside",
            ],
        );

        let info = WorktreeInfo::detect(&worktree_path).unwrap();

        assert_eq!(info.worktree_root, worktree_path);
        assert_eq!(info.main_worktree_root, repo_root);
        // git_root must be the worktree root, NOT the main worktree root,
        // otherwise path anchoring fails with "is not parent of"
        assert_eq!(info.git_root, worktree_path);
        assert!(info.is_linked_worktree());
    }

    #[test]
    fn test_linked_worktree_subdirectory_detection() {
        let (_tmp, repo_root) = tmp_dir();
        setup_repository(&repo_root);

        // Create a linked worktree inside our temp directory
        let worktree_path = repo_root.join_component("worktree-subdir-test");
        require_git_cmd(
            &repo_root,
            &[
                "worktree",
                "add",
                worktree_path.as_str(),
                "-b",
                "test-branch-subdir",
            ],
        );

        // Create a subdirectory in the linked worktree
        let subdir = worktree_path.join_component("packages");
        subdir.create_dir_all().unwrap();

        let info = WorktreeInfo::detect(&subdir).unwrap();

        assert_eq!(info.worktree_root, worktree_path);
        assert_eq!(info.main_worktree_root, repo_root);
        assert!(info.is_linked_worktree());
    }

    /// Detect worktree info using a git subprocess (the old implementation).
    /// Used as a reference to verify the pure-Rust implementation.
    fn detect_via_subprocess(
        path: &AbsoluteSystemPath,
    ) -> Result<WorktreeInfo, Box<dyn std::error::Error>> {
        let output = Command::new("git")
            .args([
                "rev-parse",
                "--show-toplevel",
                "--git-common-dir",
                "--show-cdup",
            ])
            .current_dir(path)
            .output()?;

        if !output.status.success() {
            return Err(format!(
                "git rev-parse failed: {}",
                String::from_utf8_lossy(&output.stderr)
            )
            .into());
        }

        let stdout = String::from_utf8(output.stdout)?;
        let mut lines = stdout.lines();

        let toplevel = lines.next().unwrap().trim();
        let worktree_root = AbsoluteSystemPathBuf::try_from(toplevel)?;

        let git_common_dir = lines.next().unwrap().trim().to_string();

        let show_cdup = lines.next().unwrap().trim();
        let git_root = if show_cdup.is_empty() {
            path.to_owned()
        } else {
            let resolved = path.as_std_path().join(show_cdup);
            AbsoluteSystemPathBuf::try_from(resolved.as_path())?.to_realpath()?
        };

        let main_worktree_root = resolve_main_worktree_root(path, &git_common_dir)?;

        Ok(WorktreeInfo {
            worktree_root,
            main_worktree_root,
            git_root,
        })
    }

    #[test]
    fn test_equivalence_with_subprocess() {
        let (_tmp, repo_root) = tmp_dir();
        setup_repository(&repo_root);

        // Create a linked worktree
        let worktree_path = repo_root.join_component("worktree-equiv");
        require_git_cmd(
            &repo_root,
            &[
                "worktree",
                "add",
                worktree_path.as_str(),
                "-b",
                "test-equiv",
            ],
        );

        let subdir = repo_root.join_component("packages").join_component("app");
        subdir.create_dir_all().unwrap();

        let wt_subdir = worktree_path.join_component("src");
        wt_subdir.create_dir_all().unwrap();

        // Verify both implementations agree for every scenario
        let test_paths = [
            ("main root", &repo_root),
            ("main subdir", &subdir),
            ("worktree root", &worktree_path),
            ("worktree subdir", &wt_subdir),
        ];

        for (label, path) in &test_paths {
            let pure_rust = WorktreeInfo::detect(path).unwrap();
            let subprocess = detect_via_subprocess(path).unwrap();
            assert_eq!(
                pure_rust.worktree_root, subprocess.worktree_root,
                "{label}: worktree_root mismatch"
            );
            assert_eq!(
                pure_rust.main_worktree_root, subprocess.main_worktree_root,
                "{label}: main_worktree_root mismatch"
            );
            assert_eq!(
                pure_rust.git_root, subprocess.git_root,
                "{label}: git_root mismatch"
            );
        }
    }
}
