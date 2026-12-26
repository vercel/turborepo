#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]

use std::path::{Path, PathBuf};

/// Copy a fixture directory into `target_dir`.
pub(crate) fn copy_fixture(fixture: &str, target_dir: &Path) -> Result<(), anyhow::Error> {
    turborepo_testkit::copy_fixture(fixture, target_dir)
}

pub(crate) fn copy_dir_all(src: &Path, dst: &Path) -> Result<(), anyhow::Error> {
    turborepo_testkit::copy_dir_all(src, dst)
}

/// Initialize a git repository in `target_dir` with a single commit.
pub(crate) fn setup_git(target_dir: &Path) -> Result<(), anyhow::Error> {
    turborepo_testkit::setup_git(target_dir)
}

/// Pre-warm the corepack cache for the declared package manager.
pub(crate) fn prepare_corepack_from_package_json(dir: &Path) {
    turborepo_testkit::prepare_corepack_from_package_json(dir)
        .expect("failed to configure corepack");
}

/// The full integration test setup.
pub(crate) fn setup_integration_test(
    target_dir: &Path,
    fixture: &str,
    package_manager: &str,
    install: bool,
) -> Result<(), anyhow::Error> {
    turborepo_testkit::setup_integration_test(target_dir, fixture, package_manager, install)
}

pub(crate) fn corepack_dir_for_test_dir(target_dir: &Path) -> PathBuf {
    turborepo_testkit::corepack_dir_for_test_dir(target_dir)
        .expect("target_dir should have a file name")
}

/// One Corepack home per checkout, named by where the checkout's fixtures are.
pub(crate) fn corepack_home() -> PathBuf {
    turborepo_testkit::corepack_home()
}

pub(crate) fn prepend_to_path(dir: &Path) -> String {
    turborepo_testkit::prepend_to_path(dir)
}

/// The tool store turbo locates under `home` when `XDG_DATA_HOME` is
/// `xdg_data_home`, or unset, as integration tests run the binary.
#[cfg(all(
    any(target_arch = "x86_64", target_arch = "aarch64"),
    any(target_os = "macos", all(target_os = "linux", target_env = "gnu"))
))]
pub(crate) fn user_tool_store(home: &Path, xdg_data_home: Option<&Path>) -> PathBuf {
    turborepo_testkit::setup::user_tool_store(home, xdg_data_home)
}

/// What `root`'s setup record in `store` names, if anything.
pub(crate) fn installed(
    root: &Path,
    store: &Path,
) -> Option<turborepo_testkit::RecordedInstallation> {
    turborepo_testkit::installed(root, store)
}
