#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]

use crate::common::turbo_command;

const DEPRECATION_WARNING: &str =
    "`turbo scan` is deprecated and will be removed in a future major version.";

#[test]
fn scan_reports_deprecation_on_stderr_and_exits_one() {
    let dir = tempfile::tempdir().unwrap();
    let output = turbo_command(dir.path())
        .args(["--skip-infer", "scan"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert_eq!(
        output.status.code(),
        Some(1),
        "stdout: {stdout}\nstderr: {stderr}"
    );
    assert!(stdout.is_empty(), "unexpected stdout: {stdout}");
    assert!(stderr.contains(DEPRECATION_WARNING), "{stderr}");
}

#[test]
fn scan_skips_configuration_and_run_option_resolution() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("turbo.json"), "{").unwrap();
    let output = turbo_command(dir.path())
        .env("TURBO_CONCURRENCY", "invalid")
        .args(["--skip-infer", "scan"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert_eq!(
        output.status.code(),
        Some(1),
        "stdout: {stdout}\nstderr: {stderr}"
    );
    assert!(stdout.is_empty(), "unexpected stdout: {stdout}");
    assert!(stderr.contains(DEPRECATION_WARNING), "{stderr}");
    assert!(!stderr.contains("turbo_json_parse_error"), "{stderr}");
    assert!(!stderr.contains("Invalid value for"), "{stderr}");
}

#[test]
fn scan_rejects_an_unknown_flag_before_dispatch() {
    let dir = tempfile::tempdir().unwrap();
    let output = turbo_command(dir.path())
        .args(["--skip-infer", "scan", "--not-a-flag"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert_eq!(
        output.status.code(),
        Some(1),
        "stdout: {stdout}\nstderr: {stderr}"
    );
    assert!(stdout.is_empty(), "unexpected stdout: {stdout}");
    assert!(
        stderr.contains("unexpected argument '--not-a-flag' found"),
        "{stderr}"
    );
    assert!(!stderr.contains(DEPRECATION_WARNING), "{stderr}");
}
