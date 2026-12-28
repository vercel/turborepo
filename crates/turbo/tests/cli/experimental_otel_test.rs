#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]

use std::fs;

use crate::common::{run_turbo_with_env, setup};

fn setup_otel_fixture(dir: &std::path::Path) {
    setup::setup_integration_test(dir, "basic_monorepo", "npm@10.5.0", false).unwrap();

    // Enable experimentalObservability by inserting futureFlags after the opening
    // brace
    let turbo_json = dir.join("turbo.json");
    let contents = fs::read_to_string(&turbo_json).unwrap();
    let new_contents = contents.replacen(
        "{",
        "{\n  \"futureFlags\": {\"experimentalObservability\": true},",
        1,
    );
    fs::write(&turbo_json, new_contents).unwrap();
}

#[test]
fn test_otel_env_vars_do_not_break_run() {
    let tempdir = tempfile::tempdir().unwrap();
    setup_otel_fixture(tempdir.path());

    // Exercise the env configuration without depending on a running collector.
    let output = run_turbo_with_env(
        tempdir.path(),
        &["run", "build", "--filter=my-app"],
        &[
            ("TURBO_EXPERIMENTAL_OTEL_ENABLED", "1"),
            ("TURBO_EXPERIMENTAL_OTEL_ENDPOINT", "https://localhost:4318"),
            ("TURBO_EXPERIMENTAL_OTEL_METRICS_RUN_SUMMARY", "0"),
            ("TURBO_EXPERIMENTAL_OTEL_TIMEOUT_MS", "1000"),
            ("TURBO_CACHE_DIR", ".turbo/cache-experimental-otel"),
        ],
    );
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("1 successful, 1 total"));
}

#[test]
fn test_otel_cli_flags_do_not_break_run() {
    let tempdir = tempfile::tempdir().unwrap();
    setup_otel_fixture(tempdir.path());

    // Prime the cache without attempting to export metrics to a missing collector.
    let primed = run_turbo_with_env(
        tempdir.path(),
        &["run", "build", "--filter=my-app"],
        &[
            ("TURBO_EXPERIMENTAL_OTEL_ENABLED", "1"),
            ("TURBO_EXPERIMENTAL_OTEL_ENDPOINT", "https://localhost:4318"),
            ("TURBO_EXPERIMENTAL_OTEL_METRICS_RUN_SUMMARY", "0"),
            ("TURBO_EXPERIMENTAL_OTEL_TIMEOUT_MS", "1000"),
            ("TURBO_CACHE_DIR", ".turbo/cache-experimental-otel"),
        ],
    );
    assert!(
        primed.status.success(),
        "cache priming failed: {}",
        String::from_utf8_lossy(&primed.stderr)
    );

    let output = run_turbo_with_env(
        tempdir.path(),
        &[
            "run",
            "build",
            "--filter=my-app",
            "--experimental-otel-enabled",
            "--experimental-otel-endpoint=https://localhost:4318",
            "--experimental-otel-metrics-run-summary=false",
            "--experimental-otel-timeout-ms=1000",
        ],
        &[("TURBO_CACHE_DIR", ".turbo/cache-experimental-otel")],
    );
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("FULL TURBO"));
}

#[test]
fn test_otel_verbose_initialization_redacts_endpoint_credentials() {
    let tempdir = tempfile::tempdir().unwrap();
    setup_otel_fixture(tempdir.path());

    let output = run_turbo_with_env(
        tempdir.path(),
        &["run", "build", "--filter=my-app", "-vv"],
        &[
            ("TURBO_EXPERIMENTAL_OTEL_ENABLED", "1"),
            (
                "TURBO_EXPERIMENTAL_OTEL_ENDPOINT",
                "https://localhost:4318/collector-secret-path?token=synthetic-otel-token#synthetic-otel-fragment",
            ),
            ("TURBO_EXPERIMENTAL_OTEL_METRICS_RUN_SUMMARY", "0"),
            ("TURBO_EXPERIMENTAL_OTEL_TIMEOUT_MS", "1000"),
            ("TURBO_CACHE_DIR", ".turbo/cache-experimental-otel"),
        ],
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "run failed: {stderr}");

    let debug_dir = tempdir.path().join(".turbo").join("debug-logs");
    let debug_logs: String = fs::read_dir(&debug_dir)
        .expect("debug-logs directory should exist after a verbose run")
        .map(|entry| fs::read_to_string(entry.unwrap().path()).unwrap())
        .collect();
    assert!(
        debug_logs.contains("initialized otel exporter: endpoint=https://localhost:4318"),
        "missing sanitized initialization log: {debug_logs}"
    );
    for secret in [
        "collector-secret-path",
        "synthetic-otel-token",
        "synthetic-otel-fragment",
    ] {
        assert!(
            !debug_logs.contains(secret),
            "debug log leaked {secret}: {debug_logs}"
        );
        assert!(!stderr.contains(secret), "stderr leaked {secret}: {stderr}");
    }
}

#[test]
fn test_otel_origin_mismatch_warning_redacts_endpoint_credentials() {
    let tempdir = tempfile::tempdir().unwrap();
    setup_otel_fixture(tempdir.path());

    let endpoint =
        "https://otel-user:otel-pass@127.0.0.1:4318/v1/metrics?token=synthetic-otel-token#section";
    let output = run_turbo_with_env(
        tempdir.path(),
        &["run", "build", "--filter=my-app"],
        &[
            ("TURBO_EXPERIMENTAL_OTEL_ENABLED", "1"),
            ("TURBO_EXPERIMENTAL_OTEL_ENDPOINT", endpoint),
            ("TURBO_EXPERIMENTAL_OTEL_USE_REMOTE_CACHE_TOKEN", "1"),
            ("TURBO_EXPERIMENTAL_OTEL_METRICS_RUN_SUMMARY", "0"),
            ("TURBO_EXPERIMENTAL_OTEL_TIMEOUT_MS", "1000"),
            ("TURBO_CACHE_DIR", ".turbo/cache-experimental-otel"),
        ],
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "run failed: {stderr}");
    assert!(
        stderr.contains("OTEL endpoint is not an allowed match for the API URL"),
        "missing endpoint-mismatch warning: {stderr}"
    );
    for secret in [
        "otel-user",
        "otel-pass",
        "synthetic-otel-token",
        "/v1/metrics",
        "#section",
    ] {
        assert!(!stderr.contains(secret), "stderr leaked {secret}: {stderr}");
    }
}

#[test]
fn test_otel_same_origin_userinfo_warning_does_not_claim_origin_mismatch() {
    let tempdir = tempfile::tempdir().unwrap();
    setup_otel_fixture(tempdir.path());

    let output = run_turbo_with_env(
        tempdir.path(),
        &["run", "build", "--filter=my-app"],
        &[
            ("TURBO_EXPERIMENTAL_OTEL_ENABLED", "1"),
            (
                "TURBO_EXPERIMENTAL_OTEL_ENDPOINT",
                "https://synthetic-token@api.vercel.com/otel",
            ),
            ("TURBO_EXPERIMENTAL_OTEL_USE_REMOTE_CACHE_TOKEN", "1"),
            ("TURBO_EXPERIMENTAL_OTEL_METRICS_RUN_SUMMARY", "0"),
            ("TURBO_EXPERIMENTAL_OTEL_TIMEOUT_MS", "1000"),
            ("TURBO_CACHE_DIR", ".turbo/cache-experimental-otel"),
        ],
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "run failed: {stderr}");
    assert!(
        stderr.contains("OTEL endpoint is not an allowed match for the API URL"),
        "missing userinfo warning: {stderr}"
    );
    assert!(
        !stderr.contains("does not match the API URL"),
        "warning claimed an origin mismatch for equal origins: {stderr}"
    );
    assert!(
        !stderr.contains("synthetic-token"),
        "stderr leaked endpoint userinfo: {stderr}"
    );
}
