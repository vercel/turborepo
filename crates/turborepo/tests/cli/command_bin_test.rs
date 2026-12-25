#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]

use crate::common::{run_turbo, setup};

#[test]
fn test_bin_shows_turbo_path() {
    let tempdir = tempfile::tempdir().unwrap();
    setup::setup_integration_test(tempdir.path(), "basic_monorepo", "npm@10.5.0", false).unwrap();

    let output = run_turbo(tempdir.path(), &["bin", "-vvv"]);
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    assert!(
        combined.contains("Global turbo version:"),
        "expected global turbo version log, got: {combined}"
    );
    assert!(
        combined.contains("No local turbo binary found at"),
        "expected no local turbo message, got: {combined}"
    );
    assert!(
        combined.contains("Running command as global turbo"),
        "expected global turbo message, got: {combined}"
    );

    // The output should contain a path to the turbo binary
    let has_turbo_path = combined.lines().any(|line| {
        let trimmed = line.trim();
        trimmed.contains("target") && trimmed.contains("turbo")
    });
    assert!(
        has_turbo_path,
        "expected path to turbo binary in output, got: {combined}"
    );
}

#[test]
fn test_bin_prints_the_binary_path_without_reading_configuration() {
    let tempdir = tempfile::tempdir().unwrap();
    std::fs::write(tempdir.path().join("turbo.json"), "{").unwrap();
    std::fs::create_dir(tempdir.path().join("other")).unwrap();
    let expected = std::fs::canonicalize(env!("CARGO_BIN_EXE_turbo")).unwrap();

    for args in [
        vec!["bin", "--skip-infer"],
        vec!["bin", "--skip-infer", "--cwd", "other"],
    ] {
        let output = crate::common::turbo_command(tempdir.path())
            .env("TURBO_CONCURRENCY", "invalid")
            .args(&args)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(0), "{args:?}: {stderr}");
        let lines: Vec<_> = stdout.lines().collect();
        assert_eq!(lines.len(), 1, "{args:?}: {stdout}");
        assert_eq!(
            std::fs::canonicalize(lines[0]).unwrap(),
            expected,
            "{args:?}: {stdout}"
        );
        assert!(output.stderr.is_empty(), "{args:?}: {stderr}");
    }
}

#[test]
fn test_bin_rejects_an_unknown_flag_before_dispatch() {
    let tempdir = tempfile::tempdir().unwrap();
    let output = crate::common::turbo_command(tempdir.path())
        .args(["bin", "--not-a-flag", "--skip-infer"])
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("unexpected argument '--not-a-flag' found"),
        "{stderr}"
    );
}
