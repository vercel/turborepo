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
/// Configures user, writes .npmrc, adds all files, and commits.
pub(crate) fn setup_git(target_dir: &Path) -> Result<(), anyhow::Error> {
    turborepo_testkit::setup_git(target_dir)
}

/// Write the `packageManager` field into `package.json`.
pub(crate) fn setup_package_manager(
    target_dir: &Path,
    package_manager: &str,
) -> Result<(), anyhow::Error> {
    turborepo_testkit::setup_package_manager(target_dir, package_manager)
}

/// Read the `packageManager` field from `package.json` in `dir` and run
/// `corepack prepare <value> --activate` to pre-warm the corepack cache.
/// This is used by test setups that copy fixtures with a pre-existing
/// `packageManager` field (e.g. lockfile-aware-caching tests) and don't go
/// through `setup_package_manager`.
pub(crate) fn prepare_corepack_from_package_json(dir: &Path) {
    turborepo_testkit::prepare_corepack_from_package_json(dir)
        .expect("failed to configure corepack");
}

/// The full integration test setup.
///
/// The corepack install directory is placed outside `target_dir` (in a sibling
/// temp directory) so that corepack shims don't appear as turbo task inputs.
pub(crate) fn setup_integration_test(
    target_dir: &Path,
    fixture: &str,
    package_manager: &str,
    install: bool,
) -> Result<(), anyhow::Error> {
    turborepo_testkit::TestRepo::builder()
        .fixture(fixture)
        .package_manager(package_manager)
        .install_deps(install)
        .build_in(target_dir)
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
/// `xdg_data_home`, or unset, as integration tests run the binary. Windows
/// locates it through the shell, not `HOME`; tests there set
/// `TURBO_TOOL_STORE` instead.
#[cfg(all(
    any(target_arch = "x86_64", target_arch = "aarch64"),
    any(target_os = "macos", all(target_os = "linux", target_env = "gnu"))
))]
pub(crate) fn user_tool_store(home: &Path, xdg_data_home: Option<&Path>) -> PathBuf {
    let data = xdg_data_home.map_or_else(|| home.join(".local/share"), Path::to_owned);
    data.join("turborepo").join("tools")
}

/// Installs `tools` for `root` into `store` exactly as setup publishes them,
/// without downloads, and returns what the repository's record names.
/// `selection` is a `--no-lock` clone's recorded selection.
pub(crate) fn install_tools(
    root: &Path,
    store: &Path,
    tools: Vec<turborepo_tool_install::Tool>,
    selection: Option<&[u8]>,
    stage: impl FnMut(&turborepo_tool_install::Tool, &Path) -> Result<(), turborepo_tool_install::Error>,
) -> turborepo_cli::test_support::RecordedInstallation {
    turborepo_cli::test_support::install_tools_for_tests(
        root,
        Some(store),
        tools,
        selection,
        stage,
    )
    .expect("install fixture tools");
    installed(root, store).expect("recorded installation")
}

/// What `root`'s setup record in `store` names, if anything.
pub(crate) fn installed(
    root: &Path,
    store: &Path,
) -> Option<turborepo_cli::test_support::RecordedInstallation> {
    turborepo_cli::test_support::recorded_installation_for_tests(root, store)
        .expect("read the recorded installation")
}
