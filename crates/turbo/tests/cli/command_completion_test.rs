#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]

use crate::common::{run_turbo, run_turbo_with_env};

#[test]
fn completion_writes_the_requested_shell_script() {
    let dir = tempfile::tempdir().unwrap();
    let output = run_turbo(dir.path(), &["--skip-infer", "completion", "bash"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert_eq!(
        output.status.code(),
        Some(0),
        "stdout: {stdout}\nstderr: {stderr}"
    );
    assert!(stdout.contains("_usage_complete_turbo()"), "{stdout}");
    assert!(stderr.is_empty(), "unexpected stderr: {stderr}");
}

#[test]
fn completion_skips_configuration_and_run_option_resolution() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("turbo.json"), "{").unwrap();
    let output = run_turbo_with_env(
        dir.path(),
        &["--skip-infer", "completion", "bash"],
        &[("TURBO_CONCURRENCY", "invalid")],
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert_eq!(
        output.status.code(),
        Some(0),
        "stdout: {stdout}\nstderr: {stderr}"
    );
    assert!(stdout.contains("_usage_complete_turbo()"), "{stdout}");
    assert!(stderr.is_empty(), "unexpected stderr: {stderr}");
    assert!(!stdout.contains("turbo_json_parse_error"), "{stdout}");
    assert!(!stderr.contains("Invalid value for"), "{stderr}");
}

#[test]
fn completion_reports_an_unsupported_shell() {
    let dir = tempfile::tempdir().unwrap();
    let output = run_turbo(dir.path(), &["--skip-infer", "completion", "bogus"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert_eq!(
        output.status.code(),
        Some(1),
        "stdout: {stdout}\nstderr: {stderr}"
    );
    assert!(stdout.is_empty(), "unexpected stdout: {stdout}");
    assert!(stderr.contains("unsupported shell: bogus"), "{stderr}");
    assert!(!stdout.contains("_usage_complete_turbo"), "{stdout}");
}

#[test]
fn completion_rejects_an_unknown_flag_before_dispatch() {
    let dir = tempfile::tempdir().unwrap();
    let output = run_turbo(
        dir.path(),
        &["--skip-infer", "completion", "bash", "--bad-flag"],
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert_eq!(
        output.status.code(),
        Some(1),
        "stdout: {stdout}\nstderr: {stderr}"
    );
    assert!(stdout.is_empty(), "unexpected stdout: {stdout}");
    assert!(
        stderr.contains("unexpected argument '--bad-flag' found"),
        "{stderr}"
    );
    assert!(!stdout.contains("_usage_complete_turbo"), "{stdout}");
}
