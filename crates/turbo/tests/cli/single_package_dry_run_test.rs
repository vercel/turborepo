#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]

use crate::common::{run_turbo, setup, turbo_output_filters};

#[test]
fn test_single_package_dry_run() {
    let tempdir = tempfile::tempdir().unwrap();
    setup::setup_integration_test(tempdir.path(), "single_package", "npm@10.5.0", false).unwrap();

    let output = run_turbo(tempdir.path(), &["run", "build", "--dry"]);
    assert!(output.status.success());

    let stdout = String::from_utf8_lossy(&output.stdout);
    insta::with_settings!({ filters => turbo_output_filters() }, {
        insta::assert_snapshot!("single_package_dry_run", stdout.to_string());
    });

    let deps_output = run_turbo(tempdir.path(), &["run", "test", "--dry"]);
    assert!(
        deps_output.status.success(),
        "human-readable single-package dependency dry-run should succeed, stderr: {}",
        String::from_utf8_lossy(&deps_output.stderr)
    );

    let deps_stdout = String::from_utf8_lossy(&deps_output.stdout);
    let (_, tasks_section) = deps_stdout
        .split_once("Tasks to Run\n")
        .expect("expected Tasks to Run section in --dry output");
    let (build_section, test_section) = tasks_section
        .split_once("\ntest\n")
        .expect("expected build and test sections in --dry output");
    let build_dependents = build_section
        .lines()
        .find_map(|line| line.trim().strip_prefix("Dependents"))
        .and_then(|rest| rest.split_once('='))
        .map(|(_, value)| value.trim());
    assert_eq!(
        build_dependents,
        Some("test"),
        "expected unqualified build dependent in --dry output, got:\n{build_section}"
    );
    let test_dependencies = test_section
        .lines()
        .find_map(|line| line.trim().strip_prefix("Dependencies"))
        .and_then(|rest| rest.split_once('='))
        .map(|(_, value)| value.trim());
    assert_eq!(
        test_dependencies,
        Some("build"),
        "expected unqualified test dependency in --dry output, got:\n{test_section}"
    );
    assert!(
        !tasks_section.contains("//#build") && !tasks_section.contains("//#test"),
        "single-package --dry output should use unqualified task names, got:\n{tasks_section}"
    );
}

#[test]
fn test_single_package_dry_run_pnpm() {
    let tempdir = tempfile::tempdir().unwrap();
    setup::setup_integration_test(tempdir.path(), "single_package", "pnpm@8.0.0", false).unwrap();

    let inferred = run_turbo(tempdir.path(), &["run", "test", "--dry=json"]);
    assert!(
        inferred.status.success(),
        "inferred dry-run with pnpm should succeed, stderr: {}",
        String::from_utf8_lossy(&inferred.stderr)
    );
    assert!(
        inferred.stderr.is_empty(),
        "expected clean stderr on --dry=json, got: {}",
        String::from_utf8_lossy(&inferred.stderr)
    );

    let explicit = run_turbo(
        tempdir.path(),
        &["run", "--single-package", "test", "--dry=json"],
    );
    assert!(
        explicit.status.success(),
        "explicit --single-package dry-run with pnpm should succeed, stderr: {}",
        String::from_utf8_lossy(&explicit.stderr)
    );
    assert!(
        explicit.stderr.is_empty(),
        "expected clean stderr on --dry=json, got: {}",
        String::from_utf8_lossy(&explicit.stderr)
    );

    let inferred_json: serde_json::Value = serde_json::from_slice(&inferred.stdout).unwrap();
    let explicit_json: serde_json::Value = serde_json::from_slice(&explicit.stdout).unwrap();

    assert_eq!(inferred_json["monorepo"], false);
    assert!(inferred_json.get("packages").is_none());
    assert_eq!(explicit_json["monorepo"], false);
    assert!(explicit_json.get("packages").is_none());

    let inferred_tasks = inferred_json["tasks"].as_array().unwrap();
    let explicit_tasks = explicit_json["tasks"].as_array().unwrap();
    assert_eq!(inferred_tasks.len(), 2);
    assert_eq!(inferred_tasks, explicit_tasks);
    assert_eq!(inferred_tasks[0]["taskId"], "build");
    assert_eq!(inferred_tasks[0]["dependents"], serde_json::json!(["test"]));
    assert_eq!(inferred_tasks[1]["taskId"], "test");
    assert_eq!(
        inferred_tasks[1]["dependencies"],
        serde_json::json!(["build"])
    );
}
