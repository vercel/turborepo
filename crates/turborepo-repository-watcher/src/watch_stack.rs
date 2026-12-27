use std::{sync::Arc, time::Duration};

use thiserror::Error;
use turbopath::AbsoluteSystemPathBuf;
use turborepo_filewatch::{FileSystemWatcher, WatchError, WatchSource, cookies::CookieWriter};
use turborepo_scm::{SCM, ScmOptions};

use crate::{
    RepositoryIgnore, globwatcher::GlobWatcher, hash_watcher::HashWatcher,
    package_watcher::PackageWatcher,
};

#[derive(Debug, Error)]
pub enum WatchStackError {
    #[error(transparent)]
    Watch(#[from] WatchError),
    #[error("package watcher failed to start: {0}")]
    PackageWatcher(String),
}

impl From<WatchStackError> for WatchError {
    fn from(error: WatchStackError) -> Self {
        match error {
            WatchStackError::Watch(error) => error,
            WatchStackError::PackageWatcher(error) => WatchError::Setup(error),
        }
    }
}

#[derive(Clone)]
pub struct WatchStack {
    watcher: Arc<FileSystemWatcher>,
    source: WatchSource,
    package_watcher: Arc<PackageWatcher>,
    hash_watcher: Arc<HashWatcher>,
    glob_watcher: Option<Arc<GlobWatcher>>,
}

impl WatchStack {
    pub fn start(
        repo_root: AbsoluteSystemPathBuf,
        allow_no_package_manager: bool,
        scm_options: ScmOptions,
        watch_outputs: bool,
    ) -> Result<Self, WatchStackError> {
        let repository_ignore = Arc::new(RepositoryIgnore::new(repo_root.as_std_path()));
        let watcher = Arc::new(FileSystemWatcher::new_with_default_cookie_dir(
            &repo_root,
            repository_ignore,
        )?);
        let source = watcher.source();
        let cookie_writer = CookieWriter::new(
            watcher.cookie_dir(),
            Duration::from_millis(100),
            source.clone(),
        );
        let glob_watcher = watch_outputs.then(|| {
            Arc::new(GlobWatcher::new(
                repo_root.clone(),
                cookie_writer.clone(),
                source.clone(),
            ))
        });
        let package_watcher = Arc::new(
            PackageWatcher::new(
                repo_root.clone(),
                source.clone(),
                cookie_writer,
                allow_no_package_manager,
            )
            .map_err(|error| WatchStackError::PackageWatcher(format!("{error:?}")))?,
        );
        let scm = turborepo_blocking::block_in_place(|| SCM::from_options(&repo_root, scm_options));
        let hash_watcher = Arc::new(HashWatcher::new(
            repo_root,
            package_watcher.watch_discovery(),
            source.clone(),
            scm,
        ));

        Ok(Self {
            watcher,
            source,
            package_watcher,
            hash_watcher,
            glob_watcher,
        })
    }

    pub fn watcher(&self) -> &Arc<FileSystemWatcher> {
        &self.watcher
    }

    pub fn source(&self) -> WatchSource {
        self.source.clone()
    }

    pub fn package_watcher(&self) -> &Arc<PackageWatcher> {
        &self.package_watcher
    }

    pub fn hash_watcher(&self) -> &Arc<HashWatcher> {
        &self.hash_watcher
    }

    pub fn glob_watcher(&self) -> Option<&Arc<GlobWatcher>> {
        self.glob_watcher.as_ref()
    }
}

#[cfg(test)]
mod tests {
    use std::{process::Command, sync::Arc, time::Duration};

    use tempfile::{TempDir, tempdir};
    use turbopath::{
        AbsoluteSystemPath, AbsoluteSystemPathBuf, AnchoredSystemPathBuf, RelativeUnixPathBuf,
    };
    use turborepo_scm::{FileHashMode, GitHashes, ScmOptions};

    use super::WatchStack;
    use crate::hash_watcher::{HashSpec, InputGlobs};

    fn commit_all(repo_root: &AbsoluteSystemPath) {
        for args in [
            vec!["init"],
            vec!["config", "user.name", "test"],
            vec!["config", "user.email", "test@example.com"],
            vec!["add", "."],
            vec!["commit", "-m", "Commit"],
        ] {
            let status = Command::new("git")
                .args(&args)
                .current_dir(repo_root.as_std_path())
                .status()
                .unwrap();
            assert!(status.success(), "git {} failed", args.join(" "));
        }
    }

    fn setup_fixture(executable_script: bool) -> (TempDir, AbsoluteSystemPathBuf) {
        let tmp = tempdir().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(tmp.path())
            .unwrap()
            .to_realpath()
            .unwrap();
        repo_root
            .join_component(".gitignore")
            .create_with_contents("ignored/\n")
            .unwrap();
        repo_root
            .join_component("package.json")
            .create_with_contents(
                r#"{"workspaces": ["packages/*"], "packageManager": "npm@10.0.0"}"#,
            )
            .unwrap();
        repo_root
            .join_component("package-lock.json")
            .create_with_contents("{}")
            .unwrap();
        let package_dir = repo_root.join_components(&["packages", "foo"]);
        package_dir.create_dir_all().unwrap();
        package_dir
            .join_component("package.json")
            .create_with_contents(r#"{"name": "foo"}"#)
            .unwrap();
        package_dir
            .join_component("keep.txt")
            .create_with_contents("kept")
            .unwrap();
        package_dir
            .join_component("ignored")
            .create_dir_all()
            .unwrap();
        package_dir
            .join_components(&["ignored", "secret.txt"])
            .create_with_contents("ignored")
            .unwrap();
        let script = package_dir.join_component("run.sh");
        script
            .create_with_contents("#!/bin/sh\necho run\n")
            .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = if executable_script { 0o755 } else { 0o644 };
            std::fs::set_permissions(script.as_std_path(), std::fs::Permissions::from_mode(mode))
                .unwrap();
        }
        commit_all(&repo_root);
        (tmp, repo_root)
    }

    async fn package_hashes(stack: &WatchStack, package_path: &str) -> Arc<GitHashes> {
        let spec = HashSpec {
            package_path: AnchoredSystemPathBuf::try_from(package_path).unwrap(),
            inputs: InputGlobs::Default,
        };
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        loop {
            if let Ok(hashes) = stack.hash_watcher().get_file_hashes(spec.clone()).await {
                return hashes;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for package discovery"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    #[tokio::test]
    async fn start_without_output_watcher_omits_glob_watcher() {
        let (_tmp, repo_root) = setup_fixture(true);
        let stack = WatchStack::start(
            repo_root,
            false,
            ScmOptions::new(FileHashMode::ContentOnly),
            false,
        )
        .unwrap();
        assert!(stack.glob_watcher().is_none());
    }

    #[tokio::test]
    async fn start_with_output_watcher_creates_glob_watcher() {
        let (_tmp, repo_root) = setup_fixture(true);
        let stack = WatchStack::start(
            repo_root,
            false,
            ScmOptions::new(FileHashMode::ContentOnly),
            true,
        )
        .unwrap();
        assert!(stack.glob_watcher().is_some());
    }

    #[tokio::test]
    #[cfg_attr(
        windows,
        ignore = "package discovery from a temp repository times out on Windows CI"
    )]
    async fn start_wires_hashes_that_skip_gitignored_paths() {
        let (_tmp, repo_root) = setup_fixture(true);
        let stack = WatchStack::start(
            repo_root,
            false,
            ScmOptions::new(FileHashMode::ContentOnly),
            false,
        )
        .unwrap();
        let hashes = package_hashes(&stack, "packages/foo").await;
        assert!(hashes.contains_key(&RelativeUnixPathBuf::new("keep.txt").unwrap()));
        assert!(hashes.contains_key(&RelativeUnixPathBuf::new("package.json").unwrap()));
        assert!(!hashes.contains_key(&RelativeUnixPathBuf::new("ignored/secret.txt").unwrap()));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn start_applies_requested_file_hash_mode() {
        let (_executable_tmp, executable_root) = setup_fixture(true);
        let (_content_tmp, content_root) = setup_fixture(false);

        let executable_content_stack = WatchStack::start(
            executable_root.clone(),
            false,
            ScmOptions::new(FileHashMode::ContentOnly),
            false,
        )
        .unwrap();
        let content_content_stack = WatchStack::start(
            content_root.clone(),
            false,
            ScmOptions::new(FileHashMode::ContentOnly),
            false,
        )
        .unwrap();
        let executable_content_hashes =
            package_hashes(&executable_content_stack, "packages/foo").await;
        let content_content_hashes = package_hashes(&content_content_stack, "packages/foo").await;

        let executable_bit_stack = WatchStack::start(
            executable_root,
            false,
            ScmOptions::new(FileHashMode::ExecutableBit),
            false,
        )
        .unwrap();
        let content_bit_stack = WatchStack::start(
            content_root,
            false,
            ScmOptions::new(FileHashMode::ExecutableBit),
            false,
        )
        .unwrap();
        let executable_bit_hashes = package_hashes(&executable_bit_stack, "packages/foo").await;
        let content_bit_hashes = package_hashes(&content_bit_stack, "packages/foo").await;

        let script = RelativeUnixPathBuf::new("run.sh").unwrap();
        assert_eq!(
            executable_content_hashes.get(&script),
            content_content_hashes.get(&script)
        );
        assert_ne!(
            executable_bit_hashes.get(&script),
            content_bit_hashes.get(&script)
        );
    }
}
