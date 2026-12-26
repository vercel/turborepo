use std::{
    ffi::OsStr,
    fs,
    path::{Component, Path, PathBuf},
    process::Command,
};

use bstr::io::BufReadExt;

use crate::Error;

/// Single gateway for building `git` subprocesses in a repository.
///
/// Holds the located `git` binary and the repository root. Every command drops
/// inherited `GIT_DIR`, `GIT_WORK_TREE`, and `GIT_INDEX_FILE` redirections,
/// drops pathspec-environment overrides, and sets `GIT_OPTIONAL_LOCKS=0` so
/// queries answer for the directory they run in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitCli {
    bin: PathBuf,
    root: PathBuf,
}

impl GitCli {
    /// Locate the `git` binary on `PATH`.
    pub fn find_bin() -> Result<PathBuf, which::Error> {
        which::which("git")
    }

    /// Locate `git` on `PATH` and bind commands to `root`.
    pub fn new(root: impl Into<PathBuf>) -> Result<Self, Error> {
        let bin = Self::find_bin()?;
        Ok(Self::with_bin(bin, root))
    }

    /// Bind an already-located `git` binary to `root`.
    pub fn with_bin(bin: impl Into<PathBuf>, root: impl Into<PathBuf>) -> Self {
        Self {
            bin: bin.into(),
            root: root.into(),
        }
    }

    /// Locate `git`, resolve the repository root containing `path_in_repo`,
    /// and return a `GitCli` bound to that root.
    pub fn discover(path_in_repo: impl AsRef<Path>) -> Result<Self, Error> {
        let probe = Self::new(path_in_repo.as_ref())?;
        let root = probe.find_git_root()?;
        Ok(probe.with_root(root))
    }

    pub fn bin(&self) -> &Path {
        &self.bin
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Return a `GitCli` that reuses the located `git` binary in `root`.
    pub fn with_root(&self, root: impl Into<PathBuf>) -> Self {
        Self {
            bin: self.bin.clone(),
            root: root.into(),
        }
    }

    /// Build a sanitized `git` command targeting [`Self::root`].
    ///
    /// Git exports `GIT_DIR`, with no `GIT_WORK_TREE`, to hooks run inside a
    /// linked worktree. A command that inherits it treats its own working
    /// directory as the top of the worktree: the repository's index and ignore
    /// rules stop applying, and a package's `node_modules` is reported as
    /// untracked. Dropping the inherited redirections lets Git find the
    /// worktree from the working directory.
    pub fn command(&self) -> Command {
        self.command_in(&self.root)
    }

    /// Build a sanitized `git` command targeting `dir` instead of
    /// [`Self::root`].
    pub fn command_in(&self, dir: impl AsRef<Path>) -> Command {
        let mut command = Command::new(&self.bin);
        command
            .current_dir(dir.as_ref())
            .env("GIT_OPTIONAL_LOCKS", "0")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .env_remove("GIT_LITERAL_PATHSPECS")
            .env_remove("GIT_GLOB_PATHSPECS")
            .env_remove("GIT_NOGLOB_PATHSPECS")
            .env_remove("GIT_ICASE_PATHSPECS");
        command
    }

    /// Run `git` in [`Self::root`] and return stdout bytes when it exits 0.
    pub fn output<I, S>(&self, args: I) -> Result<Vec<u8>, Error>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.output_in(&self.root, args)
    }

    /// Run `git` in `dir` and return stdout bytes when it exits 0.
    pub fn output_in<I, S>(&self, dir: impl AsRef<Path>, args: I) -> Result<Vec<u8>, Error>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let output =
            self.command_in(dir)
                .args(args)
                .output()
                .map_err(|source| crate::Error::Io {
                    operation: "output_in",
                    source,
                    backtrace: std::backtrace::Backtrace::capture(),
                })?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
            return Err(Error::git_error(stderr));
        }
        Ok(output.stdout)
    }

    /// Ask git where one of its own paths lives, such as `index` or
    /// `info/exclude`.
    pub fn git_path(&self, name: &str) -> Option<PathBuf> {
        let stdout = self.output(["rev-parse", "--git-path", name]).ok()?;
        resolve_path(&self.root, stdout.split(|byte| *byte == b'\n').next()?)
    }

    /// Resolve the Git repository root containing [`Self::root`] via
    /// `git rev-parse --show-cdup`, preserving any symlinks in [`Self::root`].
    pub fn find_git_root(&self) -> Result<PathBuf, Error> {
        let rev_parse = self
            .command()
            .args(["rev-parse", "--show-cdup"])
            .output()
            .map_err(|source| crate::Error::Io {
                operation: "find_git_root",
                source,
                backtrace: std::backtrace::Backtrace::capture(),
            })?;
        if !rev_parse.status.success() {
            let stderr = String::from_utf8_lossy(&rev_parse.stderr);
            return Err(Error::git_error(format!(
                "git rev-parse --show-cdup error: {stderr}"
            )));
        }
        let cursor = std::io::Cursor::new(rev_parse.stdout);
        let mut lines = cursor.byte_lines();
        if let Some(line) = lines.next() {
            let tail = cdup_bytes_to_path(line.map_err(|source| crate::Error::Io {
                operation: "find_git_root",
                source,
                backtrace: std::backtrace::Backtrace::capture(),
            })?)?;
            Ok(normalize_lexically(&self.root.join(tail)))
        } else {
            let stderr = String::from_utf8_lossy(&rev_parse.stderr);
            Err(Error::git_error(format!(
                "git rev-parse --show-cdup error: no values on stdout. stderr: {stderr}"
            )))
        }
    }
}

fn cdup_bytes_to_path(raw: Vec<u8>) -> Result<PathBuf, Error> {
    #[cfg(unix)]
    {
        use std::{ffi::OsString, os::unix::ffi::OsStringExt};
        Ok(PathBuf::from(OsString::from_vec(raw)))
    }
    #[cfg(not(unix))]
    {
        let line = String::from_utf8(raw)?;
        Ok(PathBuf::from(line.replace('/', "\\")))
    }
}

/// Resolve a path git printed against `base`, the directory its command ran
/// in, and normalize it so a caller can compare it with a path of its own that
/// it normalized the same way.
pub(crate) fn resolve_path(base: &Path, raw: &[u8]) -> Option<PathBuf> {
    let raw = raw.strip_suffix(b"\r").unwrap_or(raw);
    if raw.is_empty() {
        return None;
    }
    let path = bytes_to_path(raw);
    let path = if path.is_absolute() {
        path
    } else {
        base.join(path)
    };
    Some(normalize_path(&path))
}

/// Resolve symlinks and `.`/`..` on the deepest existing ancestor, then append
/// any still-missing components lexically. A path that does not exist yet then
/// keeps the same spelling as when it appears, including symlinked parents.
pub(crate) fn normalize_path(path: &Path) -> PathBuf {
    let mut suffix = Vec::new();
    let mut ancestor = path;
    loop {
        if let Ok(canonical) = fs::canonicalize(ancestor) {
            let mut normalized = canonical;
            for component in suffix.iter().rev() {
                normalized.push(component);
            }
            return normalize_lexically(&normalized);
        }
        match (ancestor.parent(), ancestor.file_name()) {
            (Some(parent), Some(name)) if !parent.as_os_str().is_empty() => {
                suffix.push(name.to_os_string());
                ancestor = parent;
            }
            _ => return normalize_lexically(path),
        }
    }
}

fn bytes_to_path(raw: &[u8]) -> PathBuf {
    #[cfg(unix)]
    {
        use std::{ffi::OsString, os::unix::ffi::OsStringExt};
        PathBuf::from(OsString::from_vec(raw.to_vec()))
    }
    #[cfg(not(unix))]
    {
        PathBuf::from(String::from_utf8_lossy(raw).into_owned())
    }
}

fn normalize_lexically(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => normalized.push(prefix.as_os_str()),
            Component::RootDir => normalized.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                let can_pop = normalized
                    .components()
                    .next_back()
                    .is_some_and(|last| matches!(last, Component::Normal(_)));
                if can_pop {
                    normalized.pop();
                } else if !path.is_absolute() {
                    normalized.push(component.as_os_str());
                }
            }
            Component::Normal(part) => normalized.push(part),
        }
    }
    if normalized.as_os_str().is_empty() && !path.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        normalized
    }
}

#[cfg(test)]
mod tests {
    use std::{assert_matches, collections::HashMap, ffi::OsStr};

    use turbopath::AbsoluteSystemPathBuf;

    use super::GitCli;
    use crate::{Error, test_utils};

    #[test]
    fn command_sanitizes_git_redirection_env_and_disables_optional_locks() {
        let (_tmp, root) = test_utils::tmp_dir();
        let bin = root.join_component("fake-git");
        let cli = GitCli::with_bin(bin.clone(), root.clone());

        let cmd = cli.command();
        assert_eq!(cmd.get_program(), bin.as_std_path().as_os_str());
        assert_eq!(cmd.get_current_dir(), Some(root.as_std_path()));

        let envs: HashMap<&OsStr, Option<&OsStr>> = cmd.get_envs().collect();
        assert_eq!(
            envs.get(OsStr::new("GIT_OPTIONAL_LOCKS")),
            Some(&Some(OsStr::new("0")))
        );
        assert_eq!(envs.get(OsStr::new("GIT_DIR")), Some(&None));
        assert_eq!(envs.get(OsStr::new("GIT_WORK_TREE")), Some(&None));
        assert_eq!(envs.get(OsStr::new("GIT_INDEX_FILE")), Some(&None));
        assert_eq!(envs.get(OsStr::new("GIT_LITERAL_PATHSPECS")), Some(&None));
        assert_eq!(envs.get(OsStr::new("GIT_GLOB_PATHSPECS")), Some(&None));
        assert_eq!(envs.get(OsStr::new("GIT_NOGLOB_PATHSPECS")), Some(&None));
        assert_eq!(envs.get(OsStr::new("GIT_ICASE_PATHSPECS")), Some(&None));

        let other = root.join_component("sub");
        let sub_cmd = cli.command_in(&other);
        assert_eq!(sub_cmd.get_current_dir(), Some(other.as_std_path()));
    }

    #[test]
    fn discover_resolves_nested_and_symlinked_roots() {
        let (_tmp, tmp_root) = test_utils::tmp_dir();
        let repo = tmp_root.join_component("actual_repo");
        repo.create_dir_all().unwrap();
        test_utils::init_repo(&repo);
        let nested = repo.join_components(&["packages", "app"]);
        nested.create_dir_all().unwrap();

        let cli = GitCli::discover(&nested).unwrap();
        assert_eq!(cli.root(), &*repo);

        let link = tmp_root.join_component("link");
        link.symlink_to_dir("actual_repo").unwrap();
        let linked_nested = link.join_components(&["packages", "app"]);
        let linked_cli = GitCli::discover(&linked_nested).unwrap();
        assert_eq!(linked_cli.root(), &*link);
    }

    #[test]
    fn discover_resolves_linked_worktree_root() {
        let (_tmp, tmp_root) = test_utils::tmp_dir();
        let main_repo = tmp_root.join_component("main");
        main_repo.create_dir_all().unwrap();
        test_utils::init_repo(&main_repo);
        main_repo
            .join_component("README.md")
            .create_with_contents("hello\n")
            .unwrap();
        test_utils::commit_all(&main_repo);

        let worktree = tmp_root.join_component("linked");
        test_utils::require_git_cmd(
            &main_repo,
            &["worktree", "add", "-q", worktree.as_str(), "-b", "side"],
        );
        let nested = worktree.join_component("pkg");
        nested.create_dir_all().unwrap();

        let cli = GitCli::discover(&nested).unwrap();
        assert_eq!(cli.root(), &*worktree);
    }

    #[test]
    fn discover_fails_outside_git_repository() {
        let (_tmp, tmp_root) = test_utils::tmp_dir();
        let err = GitCli::discover(&tmp_root).unwrap_err();
        assert_matches!(err, Error::Git(_, _));
    }

    #[test]
    fn find_git_root_and_output_use_configured_binary() {
        let (_tmp, root) = test_utils::tmp_dir();
        test_utils::init_repo(&root);
        let missing = root.join_component("missing-git");
        let cli = GitCli::with_bin(missing, root);

        let root_err = cli.find_git_root().unwrap_err();
        assert_matches!(root_err, Error::Io { .. });

        let output_err = cli.output(["status"]).unwrap_err();
        assert_matches!(output_err, Error::Io { .. });
    }

    #[test]
    fn output_returns_stdout_and_reports_failing_commands() {
        let (_tmp, root) = test_utils::tmp_dir();
        test_utils::init_repo(&root);
        root.join_component(".gitignore")
            .create_with_contents("ignored.txt\n")
            .unwrap();
        root.join_component("tracked.txt")
            .create_with_contents("tracked\n")
            .unwrap();
        root.join_component("ignored.txt")
            .create_with_contents("ignored\n")
            .unwrap();
        test_utils::require_git_cmd(&root, &["add", "tracked.txt"]);

        let cli = GitCli::new(root.clone()).unwrap();
        let stdout = cli.output(["ls-files", "-z", "--cached"]).unwrap();
        assert_eq!(stdout, b"tracked.txt\0");

        let err = cli
            .output(["rev-parse", "--verify", "refs/heads/does-not-exist"])
            .unwrap_err();
        assert_matches!(err, Error::Git(_, _));

        let non_existent_dir = AbsoluteSystemPathBuf::try_from(root.as_std_path())
            .unwrap()
            .join_component("no-such-dir");
        let dir_err = cli
            .output_in(&non_existent_dir, ["rev-parse", "--show-toplevel"])
            .unwrap_err();
        assert_matches!(dir_err, Error::Io { .. });
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn discover_and_output_preserve_non_utf8_paths_and_env_cleanup() {
        use std::{
            ffi::OsString,
            fs,
            os::unix::{ffi::OsStringExt, fs::symlink},
            process::Command,
        };

        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join(OsString::from_vec(b"repo-\xff".to_vec()));
        let nested = repo.join("packages/app");
        fs::create_dir_all(&nested).unwrap();
        assert!(
            Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(["init", "-q"])
                .status()
                .unwrap()
                .success()
        );
        fs::write(repo.join("tracked.txt"), "tracked\n").unwrap();
        assert!(
            Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(["add", "tracked.txt"])
                .status()
                .unwrap()
                .success()
        );

        let cli = GitCli::discover(&nested).unwrap();
        assert_eq!(cli.root(), repo.as_path());
        assert_eq!(
            cli.output(["ls-files", "-z", "--cached"]).unwrap(),
            b"tracked.txt\0"
        );

        let link = tmp.path().join("utf8-link");
        symlink(&repo, &link).unwrap();
        let linked = GitCli::discover(link.join("packages/app")).unwrap();
        assert_eq!(linked.root(), link.as_path());

        let canonical_link = fs::canonicalize(&link).unwrap();
        let canonical = GitCli::discover(&canonical_link).unwrap();
        assert_eq!(canonical.root(), fs::canonicalize(&repo).unwrap().as_path());
        assert_eq!(
            canonical.output(["ls-files", "-z", "--cached"]).unwrap(),
            b"tracked.txt\0"
        );

        let cmd = canonical.command();
        let envs: HashMap<&OsStr, Option<&OsStr>> = cmd.get_envs().collect();
        assert_eq!(
            envs.get(OsStr::new("GIT_OPTIONAL_LOCKS")),
            Some(&Some(OsStr::new("0")))
        );
        assert_eq!(envs.get(OsStr::new("GIT_DIR")), Some(&None));
        assert_eq!(envs.get(OsStr::new("GIT_WORK_TREE")), Some(&None));
        assert_eq!(envs.get(OsStr::new("GIT_INDEX_FILE")), Some(&None));
        assert_eq!(envs.get(OsStr::new("GIT_LITERAL_PATHSPECS")), Some(&None));
        assert_eq!(envs.get(OsStr::new("GIT_GLOB_PATHSPECS")), Some(&None));
        assert_eq!(envs.get(OsStr::new("GIT_NOGLOB_PATHSPECS")), Some(&None));
        assert_eq!(envs.get(OsStr::new("GIT_ICASE_PATHSPECS")), Some(&None));
    }
}
