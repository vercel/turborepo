#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]

use crate::common::{run_turbo, setup};

#[test]
fn log_file_produces_valid_json() {
    let tempdir = tempfile::tempdir().unwrap();
    setup::setup_integration_test(tempdir.path(), "run_logging", "npm@10.5.0", false).unwrap();

    let log_path = tempdir.path().join("structured.json");
    let output = run_turbo(
        tempdir.path(),
        &[
            "run",
            "build",
            "--force",
            &format!("--log-file={}", log_path.display()),
        ],
    );

    assert!(output.status.success(), "turbo run should succeed");
    assert!(log_path.exists(), "structured log file should be created");

    let content = std::fs::read_to_string(&log_path).unwrap();
    let parsed: serde_json::Value =
        serde_json::from_str(&content).expect("structured log file should be valid JSON");
    let entries = parsed.as_array().expect("top-level should be an array");

    assert!(!entries.is_empty(), "should contain at least one entry");

    for entry in entries {
        assert!(entry["source"].is_string(), "entry missing 'source'");
        assert!(entry["level"].is_string(), "entry missing 'level'");
        assert!(entry["timestamp"].is_u64(), "entry missing 'timestamp'");
        assert!(entry["text"].is_string(), "entry missing 'text'");
    }

    let has_task_output = entries.iter().any(|e| {
        e["source"].as_str().is_some_and(|s| s.contains("build"))
            && e["text"]
                .as_str()
                .is_some_and(|t| t.contains("build-app-a"))
    });
    assert!(has_task_output, "should capture task stdout");
}

#[test]
fn json_flag_produces_ndjson() {
    let tempdir = tempfile::tempdir().unwrap();
    setup::setup_integration_test(tempdir.path(), "run_logging", "npm@10.5.0", false).unwrap();

    let output = run_turbo(tempdir.path(), &["run", "build", "--force", "--json"]);

    assert!(output.status.success(), "turbo run should succeed");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let lines: Vec<&str> = stdout.trim().lines().collect();
    assert!(!lines.is_empty(), "should produce output on stdout");

    for line in &lines {
        let parsed: serde_json::Value =
            serde_json::from_str(line).unwrap_or_else(|_| panic!("invalid JSON line: {line}"));
        assert!(parsed["source"].is_string());
        assert!(parsed["level"].is_string());
        assert!(parsed["timestamp"].is_u64());
        assert!(parsed["text"].is_string());
    }
}

#[test]
fn structured_log_strips_ansi() {
    let tempdir = tempfile::tempdir().unwrap();
    setup::setup_integration_test(tempdir.path(), "run_logging", "npm@10.5.0", false).unwrap();

    let log_path = tempdir.path().join("ansi_test.json");
    let output = run_turbo(
        tempdir.path(),
        &[
            "run",
            "build",
            "--force",
            &format!("--log-file={}", log_path.display()),
        ],
    );

    assert!(output.status.success());

    let content = std::fs::read_to_string(&log_path).unwrap();
    let parsed: serde_json::Value = serde_json::from_str(&content).unwrap();
    for entry in parsed.as_array().unwrap() {
        let text = entry["text"].as_str().unwrap();
        assert!(
            !text.contains('\x1b'),
            "structured log text should not contain ANSI escape codes: {text:?}"
        );
    }
}

#[test]
fn log_file_rejects_path_traversal() {
    let tempdir = tempfile::tempdir().unwrap();
    setup::setup_integration_test(tempdir.path(), "run_logging", "npm@10.5.0", false).unwrap();

    let output = run_turbo(
        tempdir.path(),
        &[
            "run",
            "build",
            "--force",
            "--log-file=../../../tmp/evil.json",
        ],
    );

    assert!(output.status.success(), "run should still succeed");

    assert!(
        !std::path::Path::new("/tmp/evil.json").exists(),
        "path traversal should be rejected"
    );

    let turbo_logs = tempdir.path().join(".turbo").join("logs");
    if turbo_logs.exists() {
        let json_files: Vec<_> = std::fs::read_dir(&turbo_logs)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.path().extension().is_some_and(|ext| ext == "json"))
            .collect();
        assert!(
            !json_files.is_empty(),
            "should fall back to default .turbo/logs/ location"
        );
    }
}

#[test]
fn json_flag_with_verbosity_keeps_stdout_machine_readable() {
    let tempdir = tempfile::tempdir().unwrap();
    setup::setup_integration_test(tempdir.path(), "run_logging", "npm@10.5.0", false).unwrap();

    let output = run_turbo(
        tempdir.path(),
        &["run", "build", "--force", "--json", "--verbosity=1"],
    );

    assert!(output.status.success(), "turbo run should succeed");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        !stdout.trim().is_empty(),
        "should produce the NDJSON stream on stdout"
    );
    for line in stdout.trim().lines() {
        assert!(
            serde_json::from_str::<serde_json::Value>(line).is_ok(),
            "stdout must stay machine readable, got: {line}"
        );
    }

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("Verbose logs written to"),
        "the verbose log note belongs on stderr, got: {stderr}"
    );
}
