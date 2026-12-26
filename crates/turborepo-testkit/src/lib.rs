//! Test support for building throwaway Turborepo repositories and running
//! `turbo` against them with deterministic environment isolation.
//!
//! Use [`TestRepo::from_fixture`] for a fixture-backed repository with standard
//! git initialization, or [`TestRepo::builder`] to overlay synthetic files,
//! configure a package manager, install dependencies, or control git setup.
//! Calling [`TestRepo::turbo`] returns a [`std::process::Command`] pointed at
//! the repository with an isolated `TURBO_CONFIG_DIR_PATH`, ambient turbo and
//! CI variables stripped, update/version noise suppressed, and Corepack wired
//! when present. [`TestRepo::run`] runs the command in the test's own process
//! and returns a typed [`RunOutcome`].

#![warn(missing_docs)]

mod command;
mod repo;
mod run;
mod setup;

pub use command::{
    ambient_turbo_env_keys, run_turbo_with_env, turbo_binary, turbo_command,
    turbo_command_with_binary,
};
pub use repo::{GitSetup, TestRepo, TestRepoBuilder};
pub use run::RunOutcome;
pub use setup::{
    copy_dir_all, copy_fixture, corepack_dir_for_test_dir, corepack_home, git,
    git_commit_if_changed, git_commit_staged_if_changed, prepare_corepack_from_package_json,
    prepend_to_path, setup_git, setup_package_manager, workspace_root,
};
