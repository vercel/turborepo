#![allow(clippy::disallowed_methods)]

use std::{
    ffi::{OsStr, OsString},
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::Mutex,
};

use anyhow::{Context, Result};

use crate::setup::{corepack_dir_for_test_dir, corepack_home, prepend_to_path, workspace_root};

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

static BUILT_BINARIES: Mutex<Vec<(String, PathBuf)>> = Mutex::new(Vec::new());

fn profile_for_executable(executable: &Path) -> Option<String> {
    for ancestor in executable.ancestors().skip(1) {
        if matches!(
            ancestor.file_name().and_then(|name| name.to_str()),
            Some("deps" | "build")
        ) {
            let directory = ancestor.parent()?.file_name()?.to_str()?;
            return Some(if directory == "debug" {
                "dev".to_owned()
            } else {
                directory.to_owned()
            });
        }
    }
    None
}

fn selected_profile() -> Result<String> {
    let executable = std::env::current_exe().context("resolve current test executable")?;
    Ok(profile_for_executable(&executable).unwrap_or_else(|| "dev".to_owned()))
}

fn turbo_build_feature_args(native_tls: bool, heap_dhat: bool, pprof: bool) -> Vec<String> {
    let mut args = Vec::new();
    let mut features = Vec::new();
    if native_tls {
        args.push("--no-default-features".to_owned());
        features.push("native-tls");
    }
    if heap_dhat {
        features.push("heap-dhat");
    }
    if pprof {
        features.push("pprof");
    }
    if !features.is_empty() {
        args.push("--features".to_owned());
        args.push(features.join(","));
    }
    args
}

fn selected_turbo_feature_args() -> Vec<String> {
    turbo_build_feature_args(
        cfg!(feature = "native-tls"),
        cfg!(feature = "heap-dhat"),
        cfg!(feature = "pprof"),
    )
}

fn build_turbo_binary(name: &str) -> Result<PathBuf> {
    let root = workspace_root()?;
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let profile = selected_profile()?;
    let mut args = vec![
        "build".to_owned(),
        "--locked".to_owned(),
        "--package".to_owned(),
        "turbo".to_owned(),
        "--bin".to_owned(),
        name.to_owned(),
        "--profile".to_owned(),
        profile,
    ];
    args.extend(selected_turbo_feature_args());
    args.push("--message-format=json-render-diagnostics".to_owned());
    let output = Command::new(cargo)
        .current_dir(&root)
        .args(&args)
        .output()
        .with_context(|| format!("build turbo binary `{name}`"))?;
    if !output.status.success() {
        anyhow::bail!(
            "cargo build --package turbo --bin {name} failed:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        let Ok(message) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if message["reason"] != "compiler-artifact" || message["target"]["name"] != name {
            continue;
        }
        if let Some(executable) = message["executable"].as_str() {
            let path = PathBuf::from(executable);
            if path.is_file() {
                return Ok(path);
            }
        }
    }
    anyhow::bail!("cargo build did not report an executable for turbo binary `{name}`")
}

fn workspace_binary(name: &str, env_var: &str) -> Result<PathBuf> {
    if let Some(path) = std::env::var_os(env_var).filter(|value| !value.is_empty()) {
        let path = PathBuf::from(path);
        if path.is_file() {
            return Ok(path);
        }
    }
    let mut built = BUILT_BINARIES
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some((_, path)) = built.iter().find(|(built, _)| built == name)
        && path.is_file()
    {
        return Ok(path.clone());
    }
    let path = build_turbo_binary(name)?;
    built.retain(|(built, _)| built != name);
    built.push((name.to_owned(), path.clone()));
    Ok(path)
}

/// Locates the `turbo` binary for the workspace.
///
/// Prefers `CARGO_BIN_EXE_turbo` when set and non-empty. Otherwise builds the
/// workspace `turbo` binary through Cargo once per test process, so Cargo
/// rechecks freshness against the current sources.
pub fn turbo_binary() -> Result<PathBuf> {
    workspace_binary("turbo", "CARGO_BIN_EXE_turbo")
}

/// Locates the workspace `echo_args` test peer binary.
///
/// Prefers `CARGO_BIN_EXE_echo_args` when set and non-empty. Otherwise builds
/// the workspace binary through Cargo once per test process, so Cargo
/// rechecks freshness against the current sources.
pub fn echo_args_binary() -> Result<PathBuf> {
    workspace_binary("echo_args", "CARGO_BIN_EXE_echo_args")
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

/// Combines a command's stdout and stderr into one string.
pub fn combined_output(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    )
}

/// Runs `turbo` with standard environment isolation.
pub fn run_turbo(test_dir: &Path, args: &[&str]) -> Output {
    run_turbo_with_env(test_dir, args, &[])
}

/// Runs `turbo` in `test_dir` with standard environment isolation, a fresh
/// temporary `TURBO_CONFIG_DIR_PATH`, and any caller-supplied `env` overrides.
#[allow(clippy::expect_used)]
pub fn run_turbo_with_env(test_dir: &Path, args: &[&str], env: &[(&str, &str)]) -> Output {
    let config_dir = tempfile::tempdir().expect("create turbo config tempdir");
    let mut cmd = turbo_command(test_dir).expect("turbo binary not found");
    cmd.env("TURBO_CONFIG_DIR_PATH", config_dir.path());
    for (key, value) in env {
        cmd.env(key, value);
    }
    cmd.args(args);
    cmd.output().unwrap_or_else(|error| {
        panic!("failed to execute turbo in {}: {error}", test_dir.display())
    })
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

    #[test]
    fn binary_build_forwards_selected_features() {
        assert!(super::turbo_build_feature_args(false, false, false).is_empty());
        assert_eq!(
            super::turbo_build_feature_args(true, false, false),
            ["--no-default-features", "--features", "native-tls"]
        );
        assert_eq!(
            super::turbo_build_feature_args(false, true, true),
            ["--features", "heap-dhat,pprof"]
        );
        assert_eq!(
            super::turbo_build_feature_args(true, true, true),
            [
                "--no-default-features",
                "--features",
                "native-tls,heap-dhat,pprof"
            ]
        );
    }

    #[test]
    fn binary_build_profile_follows_the_test_executable_profile() {
        assert_eq!(
            super::profile_for_executable(Path::new("/w/target/debug/deps/cli-1")).as_deref(),
            Some("dev")
        );
        assert_eq!(
            super::profile_for_executable(Path::new("/w/target/release/deps/cli-1")).as_deref(),
            Some("release")
        );
        assert_eq!(
            super::profile_for_executable(Path::new("/w/target/custom/build/pkg/hash/out/cli"))
                .as_deref(),
            Some("custom")
        );
        assert_eq!(
            super::profile_for_executable(Path::new("/w/other/place/cli")),
            None
        );
    }
}
