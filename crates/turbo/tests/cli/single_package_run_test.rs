#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]

use crate::common::{combined_output, run_turbo, setup};

#[test]
fn test_single_package_run_cache_and_exit_contract() {
    let tempdir = tempfile::tempdir().unwrap();
    setup::setup_integration_test(tempdir.path(), "single_package", "npm@10.5.0", false).unwrap();

    // Inferred single-package execution runs the dependency chain (`test` ->
    // `build`).
    let first = run_turbo(tempdir.path(), &["run", "test"]);
    assert!(
        first.status.success(),
        "inferred single-package run should succeed: {}",
        combined_output(&first)
    );
    let stdout1 = String::from_utf8_lossy(&first.stdout);
    assert!(
        stdout1.contains("cache miss"),
        "expected cache miss: {stdout1}"
    );
    assert!(stdout1.contains("2 successful, 2 total"), "{stdout1}");
    assert!(stdout1.contains("0 cached, 2 total"), "{stdout1}");
    assert!(
        !tempdir.path().join(".turbo/runs").exists(),
        ".turbo/runs/ should not exist"
    );

    // Explicit `--single-package` resolves the same task identity and hits the
    // cache.
    let second = run_turbo(tempdir.path(), &["run", "--single-package", "test"]);
    assert!(
        second.status.success(),
        "explicit single-package run should succeed: {}",
        combined_output(&second)
    );
    let stdout2 = String::from_utf8_lossy(&second.stdout);
    assert!(
        stdout2.contains("FULL TURBO"),
        "expected full turbo cache hit, got: {stdout2}"
    );
    assert!(stdout2.contains("2 cached, 2 total"), "{stdout2}");

    // Missing task exits nonzero with an error pointing at the requested task.
    let missing = run_turbo(tempdir.path(), &["run", "nonexistent"]);
    assert!(
        !missing.status.success(),
        "missing task should exit nonzero"
    );
    let missing_output = combined_output(&missing);
    assert!(
        missing_output.contains("nonexistent"),
        "expected missing task name in error output, got: {missing_output}"
    );
}
