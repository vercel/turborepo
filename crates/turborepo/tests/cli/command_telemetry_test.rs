#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]

use std::{fs, path::Path, process::Output};

use crate::common::{mock_telemetry_config, turbo_command};

fn run_telemetry_in_repo(
    repo: &Path,
    config_dir: &Path,
    args: &[&str],
    env: &[(&str, &str)],
) -> Output {
    let mut cmd = turbo_command(repo);
    cmd.env("TURBO_CONFIG_DIR_PATH", config_dir)
        .env("DO_NOT_TRACK", "0"); // override: allow telemetry commands to function
    for (key, value) in env {
        cmd.env(key, value);
    }
    for arg in args {
        cmd.arg(arg);
    }
    cmd.output().expect("failed to execute turbo")
}

fn run_telemetry(config_dir: &Path, args: &[&str]) -> Output {
    let tempdir = tempfile::tempdir().unwrap();
    run_telemetry_in_repo(tempdir.path(), config_dir, args, &[])
}

#[test]
fn test_telemetry_status() {
    let config_dir = tempfile::tempdir().unwrap();
    mock_telemetry_config(config_dir.path());

    let output = run_telemetry(config_dir.path(), &["telemetry", "status"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "stderr: {stderr}");
    assert!(
        stdout.contains("Status: Enabled"),
        "expected telemetry enabled, got: {stdout}"
    );
    assert!(
        stdout.contains("Turborepo telemetry is completely anonymous."),
        "{stdout}"
    );
    assert!(
        stdout.contains("Learn more: https://turborepo.dev/docs/telemetry"),
        "{stdout}"
    );
    assert!(stderr.is_empty(), "{stderr}");
}

#[test]
fn test_telemetry_no_subcommand() {
    let config_dir = tempfile::tempdir().unwrap();
    mock_telemetry_config(config_dir.path());

    let output = run_telemetry(config_dir.path(), &["telemetry"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "stderr: {stderr}");
    assert!(
        stdout.contains("Status: Enabled"),
        "expected telemetry enabled, got: {stdout}"
    );
    assert!(stderr.is_empty(), "{stderr}");
}

#[test]
fn test_telemetry_disable() {
    let config_dir = tempfile::tempdir().unwrap();
    mock_telemetry_config(config_dir.path());

    let output = run_telemetry(config_dir.path(), &["telemetry", "disable"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "stderr: {stderr}");
    assert!(
        stdout.contains("Status: Disabled"),
        "expected telemetry disabled, got: {stdout}"
    );
    assert!(stderr.is_empty(), "{stderr}");
}

#[test]
fn test_telemetry_enable() {
    let config_dir = tempfile::tempdir().unwrap();
    mock_telemetry_config(config_dir.path());

    run_telemetry(config_dir.path(), &["telemetry", "disable"]);

    let output = run_telemetry(config_dir.path(), &["telemetry", "enable"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "stderr: {stderr}");
    assert!(
        stdout.contains("Status: Enabled"),
        "expected telemetry re-enabled, got: {stdout}"
    );
    assert!(stderr.is_empty(), "{stderr}");
}

#[test]
fn telemetry_does_not_validate_run_options() {
    let repo = tempfile::tempdir().unwrap();
    fs::write(
        repo.path().join("package.json"),
        r#"{"name":"telemetry-fixture","private":true}"#,
    )
    .unwrap();
    fs::write(repo.path().join("turbo.json"), "{}").unwrap();
    let config_dir = tempfile::tempdir().unwrap();
    mock_telemetry_config(config_dir.path());

    let output = run_telemetry_in_repo(
        repo.path(),
        config_dir.path(),
        &["--skip-infer", "telemetry", "status"],
        &[("TURBO_CONCURRENCY", "invalid")],
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "stderr: {stderr}");
    assert!(stdout.contains("Status: Enabled"), "{stdout}");
    assert!(stderr.is_empty(), "{stderr}");
}

#[test]
fn telemetry_reports_configuration_error_before_running() {
    let repo = tempfile::tempdir().unwrap();
    fs::write(
        repo.path().join("package.json"),
        r#"{"name":"telemetry-fixture","private":true}"#,
    )
    .unwrap();
    fs::write(repo.path().join("turbo.json"), "{").unwrap();
    let config_dir = tempfile::tempdir().unwrap();
    mock_telemetry_config(config_dir.path());

    let output = run_telemetry_in_repo(
        repo.path(),
        config_dir.path(),
        &["--skip-infer", "telemetry", "status"],
        &[],
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(1),
        "stdout: {stdout}\nstderr: {stderr}"
    );
    assert!(stdout.is_empty(), "{stdout}");
    assert!(stderr.contains("turbo_json_parse_error"), "{stderr}");
    assert!(stderr.contains("Failed to parse turbo.json"), "{stderr}");
}

#[test]
fn telemetry_reports_telemetry_config_error_and_exits_zero() {
    let repo = tempfile::tempdir().unwrap();
    fs::write(repo.path().join("turbo.json"), "{}").unwrap();
    let config_dir = tempfile::tempdir().unwrap();
    let turbo_dir = config_dir.path().join("turborepo");
    fs::create_dir_all(&turbo_dir).unwrap();
    fs::write(turbo_dir.join("telemetry.json"), "{}").unwrap();

    let output = run_telemetry_in_repo(
        repo.path(),
        config_dir.path(),
        &["--skip-infer", "telemetry", "status"],
        &[],
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "stderr: {stderr}");
    assert!(
        stdout.contains("Failed to load telemetry config"),
        "{stdout}"
    );
    assert!(!stdout.contains("Status:"), "{stdout}");
    assert!(stderr.is_empty(), "{stderr}");
}
