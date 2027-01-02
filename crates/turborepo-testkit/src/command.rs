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
pub(crate) static TEST_ENV_LOCK: Mutex<()> = Mutex::new(());

#[cfg(test)]
mod tests {
    use std::{
        collections::BTreeMap,
        ffi::{OsStr, OsString},
        fs,
        path::{Path, PathBuf},
    };

    use super::{
        TEST_ENV_LOCK, ambient_turbo_env_keys, is_ambient_turbo_env_key, test_env_edits,
        turbo_command_with_binary,
    };
    use crate::setup::require_tool;

    const CHILD_DUMP_SCRIPT: &str = r#"
const keys = JSON.parse(process.argv[1]);
const env = {};
for (const key of keys) {
  env[key] = Object.prototype.hasOwnProperty.call(process.env, key)
    ? process.env[key]
    : null;
}
process.stdout.write(JSON.stringify({
  cwd: process.cwd(),
  path: process.env.PATH || "",
  env,
}));
"#;

    fn sibling_corepack_path(test_dir: &Path) -> PathBuf {
        let name = test_dir
            .file_name()
            .and_then(|n| n.to_str())
            .expect("test dir has UTF-8 file name");
        test_dir.with_file_name(format!("{name}-corepack"))
    }

    fn is_valid_corepack_home(value: &OsStr) -> bool {
        let path = Path::new(value);
        let temp_dir = std::env::temp_dir();
        if path.parent() != Some(temp_dir.as_path()) {
            return false;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            return false;
        };
        let Some(suffix) = name.strip_prefix("turborepo-test-corepack-") else {
            return false;
        };
        !suffix.is_empty()
            && suffix
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    }

    fn sentinel_path_entries() -> Vec<PathBuf> {
        if cfg!(windows) {
            vec![
                PathBuf::from(r"C:\sentinel\alpha"),
                PathBuf::from(r"C:\sentinel\beta"),
            ]
        } else {
            vec![
                PathBuf::from("/sentinel/alpha"),
                PathBuf::from("/sentinel/beta"),
            ]
        }
    }

    fn join_path_entries(entries: &[PathBuf]) -> OsString {
        std::env::join_paths(entries).expect("join sentinel PATH entries")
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
    fn in_process_and_subprocess_env_isolation_matches_explicit_cases() -> anyhow::Result<()> {
        let _guard = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if !require_tool("node") {
            return Ok(());
        }
        let node = which::which("node")?;

        let outer = tempfile::tempdir()?;
        let plain_dir = outer.path().join("plain");
        let corepack_root = outer.path().join("with-corepack");
        let config_dir = outer.path().join("config");
        let expected_corepack_dir = sibling_corepack_path(&corepack_root);
        fs::create_dir_all(&plain_dir)?;
        fs::create_dir_all(&corepack_root)?;
        fs::create_dir_all(&config_dir)?;
        fs::create_dir_all(&expected_corepack_dir)?;

        let config_dir_str = config_dir.to_string_lossy().into_owned();
        let sentinel_entries = sentinel_path_entries();
        let sentinel_path = join_path_entries(&sentinel_entries);
        let corepack_path_entries = vec![
            expected_corepack_dir.clone(),
            sentinel_entries[0].clone(),
            sentinel_entries[1].clone(),
        ];

        struct ExplicitCase<'a> {
            name: &'a str,
            test_dir: &'a Path,
            with_config_dir: bool,
            expect_corepack: bool,
            overrides: &'a [(&'a str, &'a str)],
            expected_absent: &'a [&'a str],
            expected_present: &'a [(&'a str, &'a str)],
            expected_path: &'a [PathBuf],
        }

        let cases = [
            ExplicitCase {
                name: "plain fixture strips ambient leaks and preserves passthrough",
                test_dir: &plain_dir,
                with_config_dir: false,
                expect_corepack: false,
                overrides: &[],
                expected_absent: &[
                    "TURBO_TOKEN",
                    "TURBO_TEAM",
                    "TURBO_CUSTOM_LEAK",
                    "TURBO_CONFIG_DIR_PATH",
                    "RUSTC_WRAPPER",
                    "VERCEL_ARTIFACTS_OWNER",
                    "VERCEL_ARTIFACTS_TOKEN",
                    "CI",
                    "GITHUB_ACTIONS",
                    "COREPACK_HOME",
                    "CALLER_ONLY",
                ],
                expected_present: &[
                    ("TURBO_GLOBAL_WARNING_DISABLED", "1"),
                    ("TURBO_PRINT_VERSION_DISABLED", "1"),
                    ("DO_NOT_TRACK", "1"),
                    ("NPM_CONFIG_UPDATE_NOTIFIER", "false"),
                    ("COREPACK_ENABLE_DOWNLOAD_PROMPT", "0"),
                    ("TESTKIT_KEEP", "sentinel-keep"),
                    ("TURBO", "not-prefixed"),
                ],
                expected_path: &sentinel_entries,
            },
            ExplicitCase {
                name: "sibling corepack dir wires PATH and COREPACK_HOME alongside config dir",
                test_dir: &corepack_root,
                with_config_dir: true,
                expect_corepack: true,
                overrides: &[],
                expected_absent: &[
                    "TURBO_TOKEN",
                    "TURBO_TEAM",
                    "TURBO_CUSTOM_LEAK",
                    "RUSTC_WRAPPER",
                    "VERCEL_ARTIFACTS_OWNER",
                    "VERCEL_ARTIFACTS_TOKEN",
                    "CI",
                    "GITHUB_ACTIONS",
                    "CALLER_ONLY",
                ],
                expected_present: &[
                    ("TURBO_GLOBAL_WARNING_DISABLED", "1"),
                    ("TURBO_PRINT_VERSION_DISABLED", "1"),
                    ("DO_NOT_TRACK", "1"),
                    ("NPM_CONFIG_UPDATE_NOTIFIER", "false"),
                    ("COREPACK_ENABLE_DOWNLOAD_PROMPT", "0"),
                    ("TURBO_CONFIG_DIR_PATH", &config_dir_str),
                    ("TESTKIT_KEEP", "sentinel-keep"),
                    ("TURBO", "not-prefixed"),
                ],
                expected_path: &corepack_path_entries,
            },
            ExplicitCase {
                name: "caller overrides win over ambient values and defaults",
                test_dir: &corepack_root,
                with_config_dir: true,
                expect_corepack: true,
                overrides: &[
                    ("TURBO_TEAM", "override-team"),
                    ("CI", "override-ci"),
                    ("TURBO_GLOBAL_WARNING_DISABLED", "0"),
                    ("DO_NOT_TRACK", "0"),
                    ("TESTKIT_KEEP", "override-keep"),
                    ("CALLER_ONLY", "from-caller"),
                ],
                expected_absent: &[
                    "TURBO_TOKEN",
                    "TURBO_CUSTOM_LEAK",
                    "RUSTC_WRAPPER",
                    "VERCEL_ARTIFACTS_OWNER",
                    "VERCEL_ARTIFACTS_TOKEN",
                    "GITHUB_ACTIONS",
                ],
                expected_present: &[
                    ("TURBO_TEAM", "override-team"),
                    ("CI", "override-ci"),
                    ("TURBO_GLOBAL_WARNING_DISABLED", "0"),
                    ("TURBO_PRINT_VERSION_DISABLED", "1"),
                    ("DO_NOT_TRACK", "0"),
                    ("NPM_CONFIG_UPDATE_NOTIFIER", "false"),
                    ("COREPACK_ENABLE_DOWNLOAD_PROMPT", "0"),
                    ("TURBO_CONFIG_DIR_PATH", &config_dir_str),
                    ("TESTKIT_KEEP", "override-keep"),
                    ("TURBO", "not-prefixed"),
                    ("CALLER_ONLY", "from-caller"),
                ],
                expected_path: &corepack_path_entries,
            },
            ExplicitCase {
                name: "plain fixture caller overrides replace config dir and remaining defaults",
                test_dir: &plain_dir,
                with_config_dir: true,
                expect_corepack: false,
                overrides: &[
                    ("TURBO_CONFIG_DIR_PATH", "/caller/config"),
                    ("TURBO_PRINT_VERSION_DISABLED", "0"),
                    ("NPM_CONFIG_UPDATE_NOTIFIER", "true"),
                    ("COREPACK_ENABLE_DOWNLOAD_PROMPT", "1"),
                ],
                expected_absent: &[
                    "TURBO_TOKEN",
                    "TURBO_TEAM",
                    "TURBO_CUSTOM_LEAK",
                    "RUSTC_WRAPPER",
                    "VERCEL_ARTIFACTS_OWNER",
                    "VERCEL_ARTIFACTS_TOKEN",
                    "CI",
                    "GITHUB_ACTIONS",
                    "COREPACK_HOME",
                    "CALLER_ONLY",
                ],
                expected_present: &[
                    ("TURBO_GLOBAL_WARNING_DISABLED", "1"),
                    ("TURBO_PRINT_VERSION_DISABLED", "0"),
                    ("DO_NOT_TRACK", "1"),
                    ("NPM_CONFIG_UPDATE_NOTIFIER", "true"),
                    ("COREPACK_ENABLE_DOWNLOAD_PROMPT", "1"),
                    ("TURBO_CONFIG_DIR_PATH", "/caller/config"),
                    ("TESTKIT_KEEP", "sentinel-keep"),
                    ("TURBO", "not-prefixed"),
                ],
                expected_path: &sentinel_entries,
            },
        ];

        let tracked_keys = [
            "TURBO_TOKEN",
            "TURBO_TEAM",
            "TURBO_CUSTOM_LEAK",
            "TURBO_CONFIG_DIR_PATH",
            "TURBO_GLOBAL_WARNING_DISABLED",
            "TURBO_PRINT_VERSION_DISABLED",
            "RUSTC_WRAPPER",
            "VERCEL_ARTIFACTS_OWNER",
            "VERCEL_ARTIFACTS_TOKEN",
            "CI",
            "GITHUB_ACTIONS",
            "DO_NOT_TRACK",
            "NPM_CONFIG_UPDATE_NOTIFIER",
            "COREPACK_ENABLE_DOWNLOAD_PROMPT",
            "COREPACK_HOME",
            "TESTKIT_KEEP",
            "TURBO",
            "CALLER_ONLY",
        ];
        let tracked_keys_json = serde_json::to_string(&tracked_keys)?;

        temp_env::with_vars(
            [
                ("PATH", Some(sentinel_path.as_os_str())),
                ("TURBO_TOKEN", Some(OsStr::new("ambient-token"))),
                ("TURBO_TEAM", Some(OsStr::new("ambient-team"))),
                ("TURBO_CUSTOM_LEAK", Some(OsStr::new("ambient-custom"))),
                ("TURBO_CONFIG_DIR_PATH", Some(OsStr::new("/ambient/config"))),
                ("TURBO_GLOBAL_WARNING_DISABLED", Some(OsStr::new("0"))),
                ("TURBO_PRINT_VERSION_DISABLED", Some(OsStr::new("0"))),
                ("RUSTC_WRAPPER", Some(OsStr::new("ambient-sccache"))),
                ("VERCEL_ARTIFACTS_OWNER", Some(OsStr::new("ambient-owner"))),
                ("VERCEL_ARTIFACTS_TOKEN", Some(OsStr::new("ambient-tok"))),
                ("CI", Some(OsStr::new("1"))),
                ("GITHUB_ACTIONS", Some(OsStr::new("true"))),
                ("DO_NOT_TRACK", Some(OsStr::new("0"))),
                ("NPM_CONFIG_UPDATE_NOTIFIER", Some(OsStr::new("true"))),
                ("COREPACK_ENABLE_DOWNLOAD_PROMPT", Some(OsStr::new("1"))),
                ("COREPACK_HOME", None),
                ("TESTKIT_KEEP", Some(OsStr::new("sentinel-keep"))),
                ("TURBO", Some(OsStr::new("not-prefixed"))),
                ("CALLER_ONLY", None),
            ],
            || -> anyhow::Result<()> {
                for case in &cases {
                    let mut cmd = turbo_command_with_binary(&node, case.test_dir);
                    if case.with_config_dir {
                        cmd.env("TURBO_CONFIG_DIR_PATH", &config_dir);
                    }
                    for (key, value) in case.overrides {
                        cmd.env(key, value);
                    }
                    cmd.args(["-e", CHILD_DUMP_SCRIPT, &tracked_keys_json]);
                    let output = cmd.output()?;
                    assert!(
                        output.status.success(),
                        "case `{}`: child failed: {}",
                        case.name,
                        String::from_utf8_lossy(&output.stderr)
                    );
                    let child: serde_json::Value = serde_json::from_slice(&output.stdout)?;
                    assert_eq!(
                        Path::new(child["cwd"].as_str().unwrap_or_default()).canonicalize()?,
                        case.test_dir.canonicalize()?,
                        "case `{}`: child cwd mismatch",
                        case.name
                    );
                    let child_path: Vec<PathBuf> =
                        std::env::split_paths(child["path"].as_str().unwrap_or_default()).collect();
                    assert_eq!(
                        child_path, case.expected_path,
                        "case `{}`: child PATH mismatch",
                        case.name
                    );

                    let mut in_process_edits =
                        test_env_edits(case.test_dir, ambient_turbo_env_keys());
                    if case.with_config_dir {
                        in_process_edits.push((
                            OsString::from("TURBO_CONFIG_DIR_PATH"),
                            Some(config_dir.as_os_str().to_os_string()),
                        ));
                    }
                    for (key, value) in case.overrides {
                        in_process_edits.push((OsString::from(key), Some(OsString::from(value))));
                    }

                    let (in_process_env, in_process_path) =
                        temp_env::with_vars(in_process_edits, || {
                            let observed: BTreeMap<&str, Option<OsString>> = tracked_keys
                                .iter()
                                .map(|&k| (k, std::env::var_os(k)))
                                .collect();
                            let path: Vec<PathBuf> = std::env::split_paths(
                                &std::env::var_os("PATH").unwrap_or_default(),
                            )
                            .collect();
                            (observed, path)
                        });

                    assert_eq!(
                        in_process_path, case.expected_path,
                        "case `{}`: in-process PATH mismatch",
                        case.name
                    );

                    for &key in case.expected_absent {
                        assert_eq!(
                            child["env"][key],
                            serde_json::Value::Null,
                            "case `{}`: expected child {key} to be absent",
                            case.name
                        );
                        assert_eq!(
                            in_process_env[key], None,
                            "case `{}`: expected in-process {key} to be absent",
                            case.name
                        );
                    }

                    for &(key, expected_value) in case.expected_present {
                        assert_eq!(
                            child["env"][key].as_str(),
                            Some(expected_value),
                            "case `{}`: child {key} mismatch",
                            case.name
                        );
                        assert_eq!(
                            in_process_env[key].as_deref(),
                            Some(OsStr::new(expected_value)),
                            "case `{}`: in-process {key} mismatch",
                            case.name
                        );
                    }

                    if case.expect_corepack {
                        let child_home = child["env"]["COREPACK_HOME"]
                            .as_str()
                            .expect("child COREPACK_HOME set");
                        let in_process_home = in_process_env["COREPACK_HOME"]
                            .as_deref()
                            .expect("in-process COREPACK_HOME set");
                        assert!(
                            is_valid_corepack_home(OsStr::new(child_home)),
                            "case `{}`: invalid child COREPACK_HOME {child_home}",
                            case.name
                        );
                        assert_eq!(
                            in_process_home,
                            OsStr::new(child_home),
                            "case `{}`: child and in-process COREPACK_HOME differ",
                            case.name
                        );
                    }
                }

                assert_eq!(
                    std::env::var_os("TURBO_TOKEN").as_deref(),
                    Some(OsStr::new("ambient-token"))
                );
                assert_eq!(std::env::var_os("CI").as_deref(), Some(OsStr::new("1")));
                assert_eq!(
                    std::env::var_os("TESTKIT_KEEP").as_deref(),
                    Some(OsStr::new("sentinel-keep"))
                );
                assert_eq!(std::env::var_os("PATH"), Some(sentinel_path.clone()));
                assert_eq!(std::env::var_os("CALLER_ONLY"), None);
                Ok(())
            },
        )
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
