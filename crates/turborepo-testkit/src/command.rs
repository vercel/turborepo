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
        collections::{BTreeMap, HashMap},
        ffi::{OsStr, OsString},
        fs,
        path::Path,
        process::Command,
    };

    use proptest::{
        prelude::*,
        test_runner::{Config as ProptestConfig, FileFailurePersistence, contextualize_config},
    };

    use super::{
        ambient_turbo_env_keys, apply_turbo_env, is_ambient_turbo_env_key, test_env_edits,
        turbo_command_with_binary,
    };
    use crate::setup::{corepack_dir_for_test_dir, corepack_home};

    const DEFAULT_CASES: u32 = 64;
    const EXTENDED_CASES: u32 = 512;

    fn proptest_config(cases: u32) -> ProptestConfig {
        contextualize_config(ProptestConfig {
            cases,
            source_file: Some(file!()),
            failure_persistence: Some(Box::new(FileFailurePersistence::WithSource(
                "proptest-regressions",
            ))),
            ..ProptestConfig::default()
        })
    }

    fn expected_isolated_env(
        parent_env: &BTreeMap<OsString, OsString>,
        corepack_dir: Option<&Path>,
        config_dir: Option<&Path>,
        overrides: &[(OsString, OsString)],
    ) -> BTreeMap<OsString, OsString> {
        let mut expected = parent_env.clone();
        expected.retain(|key, _| {
            let key = key.to_string_lossy();
            !(key.starts_with("TURBO_")
                || matches!(
                    key.as_ref(),
                    "RUSTC_WRAPPER"
                        | "VERCEL_ARTIFACTS_OWNER"
                        | "VERCEL_ARTIFACTS_TOKEN"
                        | "CI"
                        | "GITHUB_ACTIONS"
                ))
        });

        if let Some(dir) = corepack_dir {
            let sep = if cfg!(windows) { ";" } else { ":" };
            let current_path = std::env::var("PATH").unwrap_or_default();
            let joined_path = if current_path.is_empty() {
                dir.display().to_string()
            } else {
                format!("{}{sep}{current_path}", dir.display())
            };
            expected.insert(OsString::from("PATH"), OsString::from(joined_path));
            expected.insert(
                OsString::from("COREPACK_HOME"),
                corepack_home().into_os_string(),
            );
        }

        for (key, value) in [
            ("TURBO_GLOBAL_WARNING_DISABLED", "1"),
            ("TURBO_PRINT_VERSION_DISABLED", "1"),
            ("DO_NOT_TRACK", "1"),
            ("NPM_CONFIG_UPDATE_NOTIFIER", "false"),
            ("COREPACK_ENABLE_DOWNLOAD_PROMPT", "0"),
        ] {
            expected.insert(OsString::from(key), OsString::from(value));
        }

        if let Some(cfg) = config_dir {
            expected.insert(
                OsString::from("TURBO_CONFIG_DIR_PATH"),
                cfg.as_os_str().to_os_string(),
            );
        }

        for (key, value) in overrides {
            expected.insert(key.clone(), value.clone());
        }

        expected
    }

    fn fold_env_edits(
        parent_env: &BTreeMap<OsString, OsString>,
        edits: impl IntoIterator<Item = (OsString, Option<OsString>)>,
    ) -> BTreeMap<OsString, OsString> {
        let mut effective = parent_env.clone();
        for (key, value) in edits {
            match value {
                Some(value) => {
                    effective.insert(key, value);
                }
                None => {
                    effective.remove(&key);
                }
            }
        }
        effective
    }

    fn env_key_strategy() -> impl Strategy<Value = String> {
        prop_oneof![
            Just("TURBO_TEAM".to_owned()),
            Just("TURBO_TOKEN".to_owned()),
            Just("TURBO_API".to_owned()),
            Just("TURBO_CONFIG_DIR_PATH".to_owned()),
            Just("TURBO_GLOBAL_WARNING_DISABLED".to_owned()),
            Just("TURBO_PRINT_VERSION_DISABLED".to_owned()),
            Just("RUSTC_WRAPPER".to_owned()),
            Just("VERCEL_ARTIFACTS_OWNER".to_owned()),
            Just("VERCEL_ARTIFACTS_TOKEN".to_owned()),
            Just("CI".to_owned()),
            Just("GITHUB_ACTIONS".to_owned()),
            Just("DO_NOT_TRACK".to_owned()),
            Just("NPM_CONFIG_UPDATE_NOTIFIER".to_owned()),
            Just("COREPACK_ENABLE_DOWNLOAD_PROMPT".to_owned()),
            Just("COREPACK_HOME".to_owned()),
            Just("HOME".to_owned()),
            Just("NODE_ENV".to_owned()),
            Just("VERCEL_URL".to_owned()),
            Just("TURBO".to_owned()),
            Just("MY_TURBO_VAR".to_owned()),
            Just("CUSTOM_KEEP".to_owned()),
            "[A-Z0-9_]{1,8}".prop_map(|suffix| format!("TURBO_{suffix}")),
        ]
    }

    fn env_value_strategy() -> impl Strategy<Value = String> {
        prop_oneof![
            Just("0".to_owned()),
            Just("1".to_owned()),
            Just("true".to_owned()),
            Just("false".to_owned()),
            Just("leak".to_owned()),
            "[a-z0-9_-]{1,12}",
        ]
    }

    #[derive(Debug)]
    struct EnvIsolationCase {
        raw_parent: BTreeMap<String, String>,
        corepack_exists: bool,
        with_config_dir: bool,
        raw_overrides: Vec<(String, String)>,
    }

    struct IsolationDirs<'a> {
        plain_dir: &'a Path,
        corepack_root: &'a Path,
        corepack_dir: &'a Path,
        config_root: &'a Path,
    }

    fn env_case_strategy() -> impl Strategy<Value = EnvIsolationCase> {
        (
            proptest::collection::btree_map(env_key_strategy(), env_value_strategy(), 0..16),
            any::<bool>(),
            any::<bool>(),
            proptest::collection::vec((env_key_strategy(), env_value_strategy()), 0..4),
        )
            .prop_map(
                |(raw_parent, corepack_exists, with_config_dir, raw_overrides)| EnvIsolationCase {
                    raw_parent,
                    corepack_exists,
                    with_config_dir,
                    raw_overrides,
                },
            )
    }

    fn assert_in_process_and_subprocess_match_oracle(
        case: EnvIsolationCase,
        dirs: &IsolationDirs<'_>,
    ) -> std::result::Result<(), TestCaseError> {
        let mut parent_env: BTreeMap<OsString, OsString> = case
            .raw_parent
            .into_iter()
            .map(|(k, v)| (OsString::from(k), OsString::from(v)))
            .collect();
        parent_env.insert(
            OsString::from("PATH"),
            OsString::from(std::env::var("PATH").unwrap_or_default()),
        );

        let overrides: Vec<(OsString, OsString)> = case
            .raw_overrides
            .into_iter()
            .map(|(k, v)| (OsString::from(k), OsString::from(v)))
            .collect();
        let test_dir = if case.corepack_exists {
            dirs.corepack_root
        } else {
            dirs.plain_dir
        };
        let active_corepack = case.corepack_exists.then_some(dirs.corepack_dir);
        let active_config = case.with_config_dir.then_some(dirs.config_root);

        let ambient_keys: Vec<OsString> = parent_env
            .keys()
            .filter(|key| is_ambient_turbo_env_key(key))
            .cloned()
            .collect();

        let mut cmd = Command::new(Path::new("fake-turbo"));
        apply_turbo_env(&mut cmd, test_dir, ambient_keys.clone());
        if let Some(cfg) = active_config {
            cmd.env("TURBO_CONFIG_DIR_PATH", cfg);
        }
        for (key, value) in &overrides {
            cmd.env(key, value);
        }
        prop_assert_eq!(cmd.get_current_dir(), Some(test_dir));
        let subprocess_env = fold_env_edits(
            &parent_env,
            cmd.get_envs()
                .map(|(k, v)| (k.to_os_string(), v.map(ToOwned::to_owned))),
        );

        let mut in_process_edits = test_env_edits(test_dir, ambient_keys);
        if let Some(cfg) = active_config {
            in_process_edits.push((
                OsString::from("TURBO_CONFIG_DIR_PATH"),
                Some(cfg.as_os_str().to_os_string()),
            ));
        }
        for (key, value) in &overrides {
            in_process_edits.push((key.clone(), Some(value.clone())));
        }
        let in_process_env = fold_env_edits(&parent_env, in_process_edits);

        let expected =
            expected_isolated_env(&parent_env, active_corepack, active_config, &overrides);
        prop_assert_eq!(&subprocess_env, &expected);
        prop_assert_eq!(&in_process_env, &expected);
        Ok(())
    }

    fn run_isolation_oracle_property(cases: u32) -> anyhow::Result<()> {
        let outer = tempfile::tempdir()?;
        let plain_dir = outer.path().join("plain");
        let corepack_root = outer.path().join("with-corepack");
        let config_root = outer.path().join("config");
        fs::create_dir_all(&plain_dir)?;
        fs::create_dir_all(&corepack_root)?;
        fs::create_dir_all(&config_root)?;
        let corepack_dir = corepack_dir_for_test_dir(&corepack_root)?;
        fs::create_dir_all(&corepack_dir)?;

        let dirs = IsolationDirs {
            plain_dir: &plain_dir,
            corepack_root: &corepack_root,
            corepack_dir: &corepack_dir,
            config_root: &config_root,
        };
        let mut runner = proptest::test_runner::TestRunner::new(proptest_config(cases));
        runner
            .run(&env_case_strategy(), |case| {
                assert_in_process_and_subprocess_match_oracle(case, &dirs)
            })
            .map_err(|err| anyhow::anyhow!("{err}"))
    }

    #[test]
    fn classifies_ambient_turbo_env_keys() {
        for key in [
            "TURBO_TEAM",
            "TURBO_TOKEN",
            "TURBO_API",
            "TURBO_CONFIG_DIR_PATH",
            "TURBO_GLOBAL_WARNING_DISABLED",
            "TURBO_",
            "RUSTC_WRAPPER",
            "VERCEL_ARTIFACTS_OWNER",
            "VERCEL_ARTIFACTS_TOKEN",
        ] {
            assert!(
                is_ambient_turbo_env_key(OsStr::new(key)),
                "expected {key} to be classified as ambient turbo env"
            );
        }

        for key in [
            "PATH",
            "HOME",
            "CARGO_HOME",
            "VERCEL_URL",
            "NODE_ENV",
            "TURBO",
            "MY_TURBO_VAR",
            "turbo_team",
            "VERCEL_ARTIFACTS_OTHER",
        ] {
            assert!(
                !is_ambient_turbo_env_key(OsStr::new(key)),
                "expected {key} not to be classified as ambient turbo env"
            );
        }
    }

    #[test]
    fn in_process_and_subprocess_env_isolation_match_independent_oracle() -> anyhow::Result<()> {
        run_isolation_oracle_property(DEFAULT_CASES)
    }

    #[test]
    #[ignore = "extended proptest exploration"]
    fn extended_env_isolation_exploration() -> anyhow::Result<()> {
        run_isolation_oracle_property(EXTENDED_CASES)
    }

    #[test]
    fn bare_turbo_command_removes_inherited_ambient_env_and_keeps_passthrough() -> anyhow::Result<()>
    {
        let dir = tempfile::tempdir()?;
        let envs = temp_env::with_vars(
            [
                ("TURBO_CONFIG_DIR_PATH", Some("/leaked/config")),
                ("TURBO_TOKEN", Some("leaked-token")),
                ("TURBO_GLOBAL_WARNING_DISABLED", Some("0")),
                ("TURBO_PRINT_VERSION_DISABLED", Some("0")),
                ("RUSTC_WRAPPER", Some("leaked-sccache")),
                ("VERCEL_ARTIFACTS_OWNER", Some("leaked-owner")),
                ("VERCEL_ARTIFACTS_TOKEN", Some("leaked-artifacts")),
                ("TESTKIT_PASSTHROUGH_UNIT", Some("keep-me")),
            ],
            || {
                let detected = ambient_turbo_env_keys();
                for expected_key in [
                    "TURBO_CONFIG_DIR_PATH",
                    "TURBO_TOKEN",
                    "TURBO_GLOBAL_WARNING_DISABLED",
                    "TURBO_PRINT_VERSION_DISABLED",
                    "RUSTC_WRAPPER",
                    "VERCEL_ARTIFACTS_OWNER",
                    "VERCEL_ARTIFACTS_TOKEN",
                ] {
                    assert!(
                        detected.iter().any(|k| k == expected_key),
                        "expected ambient_turbo_env_keys to detect {expected_key}"
                    );
                }
                assert!(
                    !detected.iter().any(|k| k == "TESTKIT_PASSTHROUGH_UNIT"),
                    "passthrough key must not be classified as ambient turbo env"
                );

                let cmd = turbo_command_with_binary(Path::new("fake-turbo"), dir.path());
                assert_eq!(cmd.get_current_dir(), Some(dir.path()));
                cmd.get_envs()
                    .map(|(k, v)| (k.to_os_string(), v.map(ToOwned::to_owned)))
                    .collect::<HashMap<OsString, Option<OsString>>>()
            },
        );

        for removed in [
            "TURBO_CONFIG_DIR_PATH",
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
                "expected {removed} to be explicitly removed"
            );
        }
        for (key, value) in [
            ("TURBO_GLOBAL_WARNING_DISABLED", "1"),
            ("TURBO_PRINT_VERSION_DISABLED", "1"),
            ("DO_NOT_TRACK", "1"),
            ("NPM_CONFIG_UPDATE_NOTIFIER", "false"),
            ("COREPACK_ENABLE_DOWNLOAD_PROMPT", "0"),
        ] {
            assert_eq!(
                envs.get(OsStr::new(key)),
                Some(&Some(OsString::from(value))),
                "expected {key} to be set to {value}"
            );
        }
        assert!(
            !envs.contains_key(OsStr::new("TESTKIT_PASSTHROUGH_UNIT")),
            "passthrough env var must remain inherited, not edited"
        );
        Ok(())
    }

    #[test]
    fn binary_build_forwards_selected_features() {
        let cases: [(bool, bool, bool, &[&str]); 8] = [
            (false, false, false, &[]),
            (
                true,
                false,
                false,
                &["--no-default-features", "--features", "native-tls"],
            ),
            (false, true, false, &["--features", "heap-dhat"]),
            (false, false, true, &["--features", "pprof"]),
            (
                true,
                true,
                false,
                &[
                    "--no-default-features",
                    "--features",
                    "native-tls,heap-dhat",
                ],
            ),
            (
                true,
                false,
                true,
                &["--no-default-features", "--features", "native-tls,pprof"],
            ),
            (false, true, true, &["--features", "heap-dhat,pprof"]),
            (
                true,
                true,
                true,
                &[
                    "--no-default-features",
                    "--features",
                    "native-tls,heap-dhat,pprof",
                ],
            ),
        ];

        for (native_tls, heap_dhat, pprof, expected) in cases {
            assert_eq!(
                super::turbo_build_feature_args(native_tls, heap_dhat, pprof),
                expected,
                "unexpected feature args for native_tls={native_tls}, heap_dhat={heap_dhat}, \
                 pprof={pprof}"
            );
        }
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
