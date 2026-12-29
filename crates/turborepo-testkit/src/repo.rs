use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

use anyhow::{Context, Result};
use tempfile::TempDir;

use crate::{
    command::{turbo_command, turbo_command_with_binary},
    run::{RunOutcome, run_in_process},
    setup::{
        copy_fixture, corepack_dir_for_test_dir, git, git_commit_staged_if_changed, init_git,
        install_deps, read_package_manager_from_package_json, setup_corepack,
        setup_package_manager_with_commit,
    },
};

/// How [`TestRepoBuilder`] initializes git in the created repository.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GitSetup {
    /// Do not initialize a git repository.
    None,
    /// Initialize git on `main` with a test author and an initial commit,
    /// without writing `.npmrc`.
    Minimal,
    /// Initialize git on `main` with a test author, write `.npmrc`, and create
    /// an initial commit.
    #[default]
    Standard,
}

/// An isolated temporary repository with a separate `TURBO_CONFIG_DIR_PATH`.
///
/// Dropping a [`TestRepo`] removes the repository tempdir, the config tempdir,
/// and any sibling `<root>-corepack` shim directory created for it.
#[derive(Debug)]
pub struct TestRepo {
    root: TempDir,
    config_dir: TempDir,
}

impl Drop for TestRepo {
    fn drop(&mut self) {
        if let Ok(corepack_dir) = corepack_dir_for_test_dir(self.root.path())
            && corepack_dir.exists()
        {
            let _ = fs::remove_dir_all(corepack_dir);
        }
    }
}

impl TestRepo {
    /// Creates a repository copied from `fixture` with [`GitSetup::Standard`].
    pub fn from_fixture(fixture: &str) -> Result<Self> {
        Self::builder().fixture(fixture).build()
    }

    /// Returns a [`TestRepoBuilder`] for customizing a test repository.
    pub fn builder() -> TestRepoBuilder {
        TestRepoBuilder::new()
    }

    /// Returns the path to the temporary repository root.
    pub fn root(&self) -> &Path {
        self.root.path()
    }

    /// Returns the path to the isolated `TURBO_CONFIG_DIR_PATH` directory.
    pub fn config_dir(&self) -> &Path {
        self.config_dir.path()
    }

    /// Writes `contents` to `rel` under [`TestRepo::root`], creating parent
    /// directories as needed.
    pub fn write_file(&self, rel: impl AsRef<Path>, contents: impl AsRef<[u8]>) -> Result<()> {
        let dest = self.root().join(rel.as_ref());
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("create parent directory {}", parent.display()))?;
        }
        fs::write(&dest, contents.as_ref())
            .with_context(|| format!("write file {}", dest.display()))?;
        Ok(())
    }

    /// Runs a `git` command in [`TestRepo::root`], returning an error if it
    /// exits non-zero.
    pub fn git(&self, args: &[&str]) -> Result<Output> {
        git(self.root(), args)
    }

    /// Stages all changes under [`TestRepo::root`] and commits them with
    /// `message` if anything changed.
    pub fn commit_all(&self, message: &str) -> Result<()> {
        git(self.root(), &["add", "."])?;
        git_commit_staged_if_changed(self.root(), message)
    }

    /// Builds a [`Command`] for the workspace `turbo` binary targeting this
    /// repository with `TURBO_CONFIG_DIR_PATH` set to [`TestRepo::config_dir`].
    pub fn turbo(&self) -> Result<Command> {
        let mut cmd = turbo_command(self.root())?;
        cmd.env("TURBO_CONFIG_DIR_PATH", self.config_dir());
        Ok(cmd)
    }

    /// Builds a [`Command`] for `binary` targeting this repository with
    /// `TURBO_CONFIG_DIR_PATH` set to [`TestRepo::config_dir`].
    pub fn turbo_with_binary(&self, binary: &Path) -> Command {
        let mut cmd = turbo_command_with_binary(binary, self.root());
        cmd.env("TURBO_CONFIG_DIR_PATH", self.config_dir());
        cmd
    }

    /// Runs a `turbo` command in this process and returns its typed outcome.
    ///
    /// `args` are the words after `turbo`, such as `["run", "build"]`.
    pub fn run(&self, args: &[&str]) -> Result<RunOutcome> {
        self.run_with_env(args, &[])
    }

    /// Runs a `turbo` command in this process with `env` set for the run, and
    /// returns its typed outcome.
    pub fn run_with_env(&self, args: &[&str], env: &[(&str, &str)]) -> Result<RunOutcome> {
        run_in_process(self, args, env)
    }
}

/// Builder for creating a [`TestRepo`] or populating an existing directory.
#[derive(Debug, Default)]
pub struct TestRepoBuilder {
    fixture: Option<String>,
    files: Vec<(PathBuf, Vec<u8>)>,
    package_manager: Option<String>,
    install_deps: bool,
    git: GitSetup,
}

impl TestRepoBuilder {
    /// Creates a new builder with [`GitSetup::Standard`] and no fixture or
    /// files.
    pub fn new() -> Self {
        Self::default()
    }

    /// Copies the named integration fixture into the repository root before
    /// applying any synthetic files.
    pub fn fixture(mut self, name: impl Into<String>) -> Self {
        self.fixture = Some(name.into());
        self
    }

    /// Writes a file at `path` relative to the repository root.
    pub fn file(mut self, path: impl Into<PathBuf>, contents: impl Into<Vec<u8>>) -> Self {
        self.files.push((path.into(), contents.into()));
        self
    }

    /// Sets the `packageManager` field in `package.json` (and commits it when
    /// git is initialized).
    pub fn package_manager(mut self, package_manager: impl Into<String>) -> Self {
        self.package_manager = Some(package_manager.into());
        self
    }

    /// Controls whether Corepack setup and package manager dependency
    /// installation run during build.
    pub fn install_deps(mut self, install: bool) -> Self {
        self.install_deps = install;
        self
    }

    /// Selects how git is initialized in the repository.
    pub fn git(mut self, setup: GitSetup) -> Self {
        self.git = setup;
        self
    }

    /// Creates a new temporary [`TestRepo`] and populates it.
    pub fn build(self) -> Result<TestRepo> {
        let repo = TestRepo {
            root: tempfile::tempdir().context("create test repository tempdir")?,
            config_dir: tempfile::tempdir().context("create turbo config tempdir")?,
        };
        self.build_in(repo.root())?;
        Ok(repo)
    }

    /// Populates `target_dir` with the configured fixture, files, git state,
    /// package manager, and dependencies.
    pub fn build_in(self, target_dir: &Path) -> Result<()> {
        fs::create_dir_all(target_dir)
            .with_context(|| format!("create target directory {}", target_dir.display()))?;

        if let Some(name) = self.fixture {
            copy_fixture(&name, target_dir)?;
        }

        for (rel, contents) in self.files {
            let dest = target_dir.join(&rel);
            if let Some(parent) = dest.parent() {
                fs::create_dir_all(parent)
                    .with_context(|| format!("create parent directory {}", parent.display()))?;
            }
            fs::write(&dest, contents).with_context(|| format!("write file {}", dest.display()))?;
        }

        init_git(target_dir, self.git)?;

        let commit = self.git != GitSetup::None;

        if let Some(ref pm) = self.package_manager {
            setup_package_manager_with_commit(target_dir, pm, commit)?;
        }

        if self.install_deps {
            let pm = match self.package_manager {
                Some(pm) => pm,
                None => read_package_manager_from_package_json(target_dir)?.ok_or_else(|| {
                    anyhow::anyhow!(
                        "install_deps requested, but neither package_manager nor package.json \
                         \"packageManager\" is set in {}",
                        target_dir.display()
                    )
                })?,
            };
            let corepack_dir = corepack_dir_for_test_dir(target_dir)?;
            setup_corepack(target_dir, &pm, &corepack_dir)?;
            install_deps(target_dir, &pm, &corepack_dir, commit)?;
        }

        Ok(())
    }
}
