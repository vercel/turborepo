#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]

use crate::common::{run_turbo_with_env, setup};

fn output_text(output: &std::process::Output) -> (String, String) {
    (
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

fn run_daemon_status(dir: &std::path::Path, env_val: &str, extra_args: &[&str]) -> String {
    let config_dir = tempfile::tempdir().unwrap();
    let mut cmd = assert_cmd::Command::cargo_bin("turbo").unwrap();
    for key in crate::common::ambient_turbo_env_keys() {
        cmd.env_remove(&key);
    }
    cmd.env("TURBO_GLOBAL_WARNING_DISABLED", "1")
        .env("TURBO_PRINT_VERSION_DISABLED", "1")
        .env("TURBO_CONFIG_DIR_PATH", config_dir.path())
        .env("DO_NOT_TRACK", "1")
        .env("TURBO_LOG_VERBOSITY", env_val)
        .env_remove("CI")
        .env_remove("GITHUB_ACTIONS")
        .args(["daemon", "status"])
        .current_dir(dir);
    for arg in extra_args {
        cmd.arg(arg);
    }
    let output = cmd.output().unwrap();
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    )
}

#[test]
fn test_log_verbosity_debug() {
    let tempdir = tempfile::tempdir().unwrap();
    setup::setup_integration_test(tempdir.path(), "basic_monorepo", "npm@10.5.0", false).unwrap();

    let output = run_daemon_status(tempdir.path(), "debug", &[]);
    assert!(output.contains("[DEBUG]"), "expected [DEBUG] in output");
    assert!(
        output.contains("daemon is not running"),
        "expected daemon not running message"
    );
}

#[test]
fn test_v_flag_overrides_global_log_verbosity() {
    let tempdir = tempfile::tempdir().unwrap();
    setup::setup_integration_test(tempdir.path(), "basic_monorepo", "npm@10.5.0", false).unwrap();

    let output = run_daemon_status(tempdir.path(), "debug", &["-v"]);
    assert!(
        !output.contains("[DEBUG]"),
        "-v should override global debug setting"
    );
    assert!(
        output.contains("daemon is not running"),
        "expected daemon not running message"
    );
}

#[test]
fn test_package_specific_verbosity_preserved_with_v_flag() {
    let tempdir = tempfile::tempdir().unwrap();
    setup::setup_integration_test(tempdir.path(), "basic_monorepo", "npm@10.5.0", false).unwrap();

    let output = run_daemon_status(tempdir.path(), "turborepo_daemon=debug", &["-v"]);
    assert!(
        output.contains("[DEBUG]"),
        "package-specific verbosity should be preserved with -v"
    );
    assert!(
        output.contains("daemon is not running"),
        "expected daemon not running message"
    );
}

#[test]
fn daemon_status_returns_early_when_no_daemon_is_running() {
    let dir = tempfile::tempdir().unwrap();
    let output = run_turbo_with_env(dir.path(), &["daemon", "status"], &[]);
    let (stdout, stderr) = output_text(&output);

    assert_eq!(
        output.status.code(),
        Some(0),
        "stdout: {stdout}\nstderr: {stderr}"
    );
    assert!(stdout.contains("daemon is not running"), "{stdout}");
    assert!(stderr.is_empty(), "{stderr}");
}

#[test]
fn daemon_status_json_reports_not_running_without_error() {
    let dir = tempfile::tempdir().unwrap();
    let output = run_turbo_with_env(dir.path(), &["daemon", "status", "--json"], &[]);
    let (stdout, stderr) = output_text(&output);

    assert_eq!(
        output.status.code(),
        Some(0),
        "stdout: {stdout}\nstderr: {stderr}"
    );
    let value: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(
        value["error"],
        "daemon is not running, run `turbo daemon start` to start it"
    );
    assert!(stderr.is_empty(), "{stderr}");
}

#[test]
fn daemon_reports_an_invalid_idle_time() {
    let dir = tempfile::tempdir().unwrap();
    let output = run_turbo_with_env(dir.path(), &["daemon", "--idle-time=invalid"], &[]);
    let (stdout, stderr) = output_text(&output);

    assert_eq!(
        output.status.code(),
        Some(1),
        "stdout: {stdout}\nstderr: {stderr}"
    );
    assert!(stdout.is_empty(), "{stdout}");
    assert!(
        stderr.contains("invalid timeout specified"),
        "expected invalid timeout error, got: {stderr}"
    );
}

#[test]
fn daemon_status_does_not_resolve_run_options() {
    let dir = tempfile::tempdir().unwrap();
    let output = run_turbo_with_env(
        dir.path(),
        &["daemon", "status"],
        &[("TURBO_CONCURRENCY", "invalid")],
    );
    let (stdout, stderr) = output_text(&output);

    assert_eq!(
        output.status.code(),
        Some(0),
        "stdout: {stdout}\nstderr: {stderr}"
    );
    assert!(stdout.contains("daemon is not running"), "{stdout}");
    assert!(stderr.is_empty(), "{stderr}");
}
