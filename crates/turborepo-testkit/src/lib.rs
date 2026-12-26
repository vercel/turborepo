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
#[allow(missing_docs)]
pub mod process;
#[allow(missing_docs)]
pub mod process_launcher;
mod repo;
mod run;
/// Repository, Git, Corepack, and tool-store fixtures.
pub mod setup;
mod wait;

pub use command::{
    ambient_turbo_env_keys, combined_output, echo_args_binary, run_turbo, run_turbo_with_env,
    turbo_binary, turbo_command, turbo_command_with_binary,
};
pub use repo::{GitSetup, TestRepo, TestRepoBuilder};
pub use run::RunOutcome;
pub use setup::{
    copy_dir_all, copy_fixture, corepack_dir_for_test_dir, corepack_home, git,
    git_commit_if_changed, git_commit_staged_if_changed, install_tools, installed,
    prepare_corepack_from_package_json, prepend_to_path, require_tool, setup_git,
    setup_integration_test, setup_package_manager, windows_arm64_host, workspace_root,
};
/// A setup record and the tools it binds, as fixture inspection reads them.
pub use turborepo_cli::test_support::RecordedInstallation;
pub use wait::wait_until;

/// Executes a `turbo` command against a fixture repository and snapshots the
/// JSON output.
///
/// Takes fixture, package manager, and command, and sets of arguments.
/// Creates a snapshot file for each set of arguments.
/// Note that the command must return valid JSON.
/// Defaults to skipping dependency installation; use `@install` when module
/// resolution requires `node_modules`.
#[macro_export]
macro_rules! check_json_output {
    (@with_install $install:expr, $fixture:expr, $package_manager:expr, $command:expr, $($name:expr => [$($query:expr),*$(,)?] $(; $status:expr)?,)*) => {
        {
            let repo = $crate::TestRepo::builder()
                .fixture($fixture)
                .package_manager($package_manager)
                .install_deps($install)
                .build()?;
            $(
                let mut command = repo.turbo()?;
                command.arg($command);

                $(
                    command.arg($query);
                )*

                let output = command.output()?;

                let stdout = String::from_utf8_lossy(&output.stdout);
                let stderr = String::from_utf8_lossy(&output.stderr);
                let expected_status = 0 $(+ $status)?;
                assert_eq!(
                    output.status.code(),
                    Some(expected_status),
                    "turbo {} returned status {}; expected {}\nstdout:\n{}\nstderr:\n{}",
                    $command,
                    output.status,
                    expected_status,
                    stdout,
                    stderr,
                );

                let mut query_output: serde_json::Value = serde_json::from_str(&stdout)?;
                // `turbo query` embeds the CLI version as the first key. Verify
                // it, then drop it so snapshots stay stable across releases.
                if $command == "query" {
                    let object = query_output
                        .as_object_mut()
                        .expect("turbo query output should be a JSON object");
                    assert_eq!(
                        object.keys().next().map(String::as_str),
                        Some("version"),
                        "turbo query output should start with a version key:\n{}",
                        stdout,
                    );
                    let version = object.shift_remove("version").unwrap();
                    assert!(
                        version.as_str().is_some_and(|v| !v.is_empty()),
                        "version should be a non-empty string: {version}"
                    );
                }
                let test_name = format!(
                    "{}_{}_({})",
                    $fixture,
                    $name.replace(' ', "_"),
                    $package_manager
                );

                insta::with_settings!({ filters => vec![(r"\\\\", "/")] }, {
                    insta::assert_json_snapshot!(
                        format!("{}", test_name),
                        query_output
                    )
                });
            )*
        }
    };
    (@install $fixture:expr, $package_manager:expr, $command:expr, $($name:expr => [$($query:expr),*$(,)?] $(; $status:expr)?,)*) => {
        $crate::check_json_output!(@with_install true, $fixture, $package_manager, $command, $($name => [$($query),*] $(; $status)?,)*)
    };
    ($fixture:expr, $package_manager:expr, $command:expr, $($name:expr => [$($query:expr),*$(,)?] $(; $status:expr)?,)*) => {
        $crate::check_json_output!(@with_install false, $fixture, $package_manager, $command, $($name => [$($query),*] $(; $status)?,)*)
    }
}
