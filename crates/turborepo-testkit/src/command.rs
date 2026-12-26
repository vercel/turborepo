#![allow(clippy::disallowed_methods)]

use std::{
    ffi::{OsStr, OsString},
    path::{Path, PathBuf},
    process::{Command, Output},
};

use anyhow::{Context, Result};

use crate::setup::{corepack_dir_for_test_dir, corepack_home, prepend_to_path};

pub(crate) fn is_ambient_turbo_env_key(key: &OsStr) -> bool {
    let key = key.to_string_lossy();
    key.starts_with("TURBO_")
        || key == "RUSTC_WRAPPER"
        || key == "VERCEL_ARTIFACTS_OWNER"
        || key == "VERCEL_ARTIFACTS_TOKEN"
}

/// Returns environment variable names in the current process that could leak
/// host or CI turbo configuration into spawned `turbo` children.
///
/// Includes all `TURBO_*` variables, `RUSTC_WRAPPER` (used by turbo's embedded
/// sccache), `VERCEL_ARTIFACTS_OWNER`, and `VERCEL_ARTIFACTS_TOKEN`.
pub fn ambient_turbo_env_keys() -> Vec<OsString> {
    std::env::vars_os()
        .map(|(key, _)| key)
        .filter(|key| is_ambient_turbo_env_key(key))
        .collect()
}

/// Locates the `turbo` binary built for the current Cargo target directory.
///
/// Prefers `CARGO_BIN_EXE_turbo` when set and non-empty, otherwise looks next
/// to the current test executable (stepping out of `deps/` when needed).
pub fn turbo_binary() -> Result<PathBuf> {
    let path = match std::env::var_os("CARGO_BIN_EXE_turbo").filter(|v| !v.is_empty()) {
        Some(path) => PathBuf::from(path),
        None => {
            let mut dir = std::env::current_exe().context("resolve current test executable")?;
            dir.pop();
            if dir.ends_with("deps") {
                dir.pop();
            }
            dir.join(format!("turbo{}", std::env::consts::EXE_SUFFIX))
        }
    };
    if !path.is_file() {
        anyhow::bail!("turbo binary not found at {}", path.display());
    }
    Ok(path)
}

/// Builds a [`Command`] for the workspace `turbo` binary pointed at `test_dir`
/// with standard environment isolation applied.
pub fn turbo_command(test_dir: &Path) -> Result<Command> {
    let binary = turbo_binary()?;
    Ok(turbo_command_with_binary(&binary, test_dir))
}

/// Builds a [`Command`] for `binary` pointed at `test_dir` with standard
/// environment isolation applied.
///
/// Removes ambient turbo variables, `CI`, and `GITHUB_ACTIONS`, suppresses
/// update/version/tracking prompts, and prepends the sibling Corepack shim
/// directory to `PATH` when it exists.
pub fn turbo_command_with_binary(binary: &Path, test_dir: &Path) -> Command {
    let mut cmd = Command::new(binary);
    apply_turbo_env(&mut cmd, test_dir, ambient_turbo_env_keys());
    cmd
}

/// Every environment edit a test run makes, in order, for both the spawned
/// `turbo` binary and an in-process run.
///
/// `None` removes the variable. Ambient keys come first, so the suppression
/// values below win over any of them that happen to name the same variable.
pub(crate) fn test_env_edits(
    test_dir: &Path,
    ambient_keys: impl IntoIterator<Item = OsString>,
) -> Vec<(OsString, Option<OsString>)> {
    let mut edits: Vec<(OsString, Option<OsString>)> =
        ambient_keys.into_iter().map(|key| (key, None)).collect();

    if let Ok(corepack_dir) = corepack_dir_for_test_dir(test_dir)
        && corepack_dir.exists()
    {
        edits.push((
            OsString::from("PATH"),
            Some(OsString::from(prepend_to_path(&corepack_dir))),
        ));
        edits.push((
            OsString::from("COREPACK_HOME"),
            Some(corepack_home().into_os_string()),
        ));
    }

    for (key, value) in [
        ("TURBO_GLOBAL_WARNING_DISABLED", "1"),
        ("TURBO_PRINT_VERSION_DISABLED", "1"),
        ("DO_NOT_TRACK", "1"),
        ("NPM_CONFIG_UPDATE_NOTIFIER", "false"),
        // Safety net against interactive Corepack prompts if the pre-warmed cache is cold.
        ("COREPACK_ENABLE_DOWNLOAD_PROMPT", "0"),
    ] {
        edits.push((OsString::from(key), Some(OsString::from(value))));
    }
    for key in ["CI", "GITHUB_ACTIONS"] {
        edits.push((OsString::from(key), None));
    }

    edits
}

fn apply_turbo_env(
    cmd: &mut Command,
    test_dir: &Path,
    ambient_keys: impl IntoIterator<Item = OsString>,
) {
    for (key, value) in test_env_edits(test_dir, ambient_keys) {
        match value {
            Some(value) => {
                cmd.env(key, value);
            }
            None => {
                cmd.env_remove(key);
            }
        }
    }
    cmd.current_dir(test_dir);
}

/// Runs `turbo` in `test_dir` with standard environment isolation, a fresh
/// temporary `TURBO_CONFIG_DIR_PATH`, and any caller-supplied `env` overrides.
pub fn run_turbo_with_env(test_dir: &Path, args: &[&str], env: &[(&str, &str)]) -> Result<Output> {
    let config_dir = tempfile::tempdir().context("create turbo config tempdir")?;
    let mut cmd = turbo_command(test_dir)?;
    cmd.env("TURBO_CONFIG_DIR_PATH", config_dir.path());
    for (key, value) in env {
        cmd.env(key, value);
    }
    cmd.args(args);
    cmd.output()
        .with_context(|| format!("failed to execute turbo in {}", test_dir.display()))
}

#[cfg(test)]
mod tests {
    use std::{
        collections::HashMap,
        ffi::{OsStr, OsString},
        path::Path,
        process::Command,
    };

    use super::{apply_turbo_env, is_ambient_turbo_env_key, test_env_edits};

    #[test]
    fn classifies_ambient_turbo_env_keys() {
        for key in [
            "TURBO_TEAM",
            "TURBO_TOKEN",
            "TURBO_API",
            "RUSTC_WRAPPER",
            "VERCEL_ARTIFACTS_OWNER",
            "VERCEL_ARTIFACTS_TOKEN",
        ] {
            assert!(
                is_ambient_turbo_env_key(OsStr::new(key)),
                "expected {key} to be classified as ambient turbo env"
            );
        }

        for key in ["PATH", "HOME", "CARGO_HOME", "VERCEL_URL", "NODE_ENV"] {
            assert!(
                !is_ambient_turbo_env_key(OsStr::new(key)),
                "expected {key} not to be classified as ambient turbo env"
            );
        }
    }

    #[test]
    fn in_process_edits_match_the_spawned_command_environment() {
        let dir = tempfile::tempdir().unwrap();
        let ambient = [
            "TURBO_TEAM",
            "TURBO_GLOBAL_WARNING_DISABLED",
            "RUSTC_WRAPPER",
        ]
        .into_iter()
        .map(OsString::from);
        let mut cmd = Command::new(Path::new("fake-turbo"));
        apply_turbo_env(&mut cmd, dir.path(), ambient.clone());
        let command_envs: HashMap<OsString, Option<OsString>> = cmd
            .get_envs()
            .map(|(k, v)| (k.to_os_string(), v.map(ToOwned::to_owned)))
            .collect();

        let mut run_envs: HashMap<OsString, Option<OsString>> = HashMap::new();
        for (key, value) in test_env_edits(dir.path(), ambient) {
            run_envs.insert(key, value);
        }

        assert_eq!(command_envs, run_envs);
    }

    #[test]
    fn suppression_policy_wins_over_removed_ambient_keys() {
        let dir = tempfile::tempdir().unwrap();
        let mut cmd = Command::new(Path::new("fake-turbo"));
        apply_turbo_env(
            &mut cmd,
            dir.path(),
            [
                "TURBO_TEAM",
                "TURBO_TOKEN",
                "RUSTC_WRAPPER",
                "VERCEL_ARTIFACTS_OWNER",
                "VERCEL_ARTIFACTS_TOKEN",
                "TURBO_GLOBAL_WARNING_DISABLED",
                "TURBO_PRINT_VERSION_DISABLED",
            ]
            .into_iter()
            .map(OsString::from),
        );

        let envs: HashMap<OsString, Option<OsString>> = cmd
            .get_envs()
            .map(|(k, v)| (k.to_os_string(), v.map(ToOwned::to_owned)))
            .collect();

        for removed in [
            "TURBO_TEAM",
            "TURBO_TOKEN",
            "RUSTC_WRAPPER",
            "VERCEL_ARTIFACTS_OWNER",
            "VERCEL_ARTIFACTS_TOKEN",
            "CI",
            "GITHUB_ACTIONS",
        ] {
            assert_eq!(
                envs.get(OsStr::new(removed)),
                Some(&None),
                "expected {removed} to be removed"
            );
        }
        assert_eq!(
            envs.get(OsStr::new("TURBO_GLOBAL_WARNING_DISABLED")),
            Some(&Some(OsString::from("1")))
        );
        assert_eq!(
            envs.get(OsStr::new("TURBO_PRINT_VERSION_DISABLED")),
            Some(&Some(OsString::from("1")))
        );
    }
}
