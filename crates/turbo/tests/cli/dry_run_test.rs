#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]

use crate::common::{git, run_turbo, run_turbo_with_env, setup};

#[test]
fn test_dry_run_packages_in_scope() {
    let tempdir = tempfile::tempdir().unwrap();
    setup::setup_integration_test(tempdir.path(), "basic_monorepo", "npm@10.5.0", false).unwrap();

    let output = run_turbo(tempdir.path(), &["run", "build", "--dry"]);
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);

    assert!(stdout.contains("Packages in Scope"));
    assert!(stdout.contains("another"));
    assert!(stdout.contains("my-app"));
    assert!(stdout.contains("util"));
}

#[test]
fn test_dry_run_global_hash_inputs() {
    let tempdir = tempfile::tempdir().unwrap();
    setup::setup_integration_test(tempdir.path(), "basic_monorepo", "npm@10.5.0", false).unwrap();

    let output = run_turbo(tempdir.path(), &["run", "build", "--dry"]);
    let stdout = String::from_utf8_lossy(&output.stdout);

    assert!(stdout.contains("Global Hash Inputs"));
    assert!(stdout.contains("Global Env Vars"));
    assert!(stdout.contains("SOME_ENV_VAR"));
}

#[test]
fn test_dry_run_task_details() {
    let tempdir = tempfile::tempdir().unwrap();
    setup::setup_integration_test(tempdir.path(), "basic_monorepo", "npm@10.5.0", false).unwrap();

    let output = run_turbo(tempdir.path(), &["run", "build", "--dry"]);
    let stdout = String::from_utf8_lossy(&output.stdout);

    // Check my-app task details
    assert!(stdout.contains("my-app#build"));
    assert!(stdout.contains("echo building"));

    // Check util task details
    assert!(stdout.contains("util#build"));
    assert!(stdout.contains("Env Vars"));
    assert!(stdout.contains("NODE_ENV"));
}

#[test]
fn test_dry_run_env_var_not_in_output() {
    let tempdir = tempfile::tempdir().unwrap();
    setup::setup_integration_test(tempdir.path(), "basic_monorepo", "npm@10.5.0", false).unwrap();

    // Set NODE_ENV and verify it doesn't leak into the output as "Environment
    // Variables"
    let output = run_turbo_with_env(
        tempdir.path(),
        &["run", "build", "--dry", "--filter=util"],
        &[("NODE_ENV", "banana")],
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    // "Environment Variables" header should NOT appear in dry-run output for
    // output
    assert!(
        !stdout.contains("Environment Variables"),
        "should not contain 'Environment Variables' header: {stdout}"
    );
}

#[test]
fn test_dry_json_plan_serializes_without_execution_output() {
    let tempdir = tempfile::tempdir().unwrap();
    setup::setup_integration_test(tempdir.path(), "basic_monorepo", "npm@10.5.0", false).unwrap();

    let output = run_turbo(
        tempdir.path(),
        &["run", "build", "--filter=my-app", "--dry=json"],
    );
    assert!(output.status.success(), "dry run failed: {output:?}");
    let json: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("stdout contains one dry-run JSON document");
    assert!(json.get("execution").is_none());
    let tasks = json["tasks"].as_array().expect("planned tasks");
    let app = tasks
        .iter()
        .find(|task| task["taskId"] == "my-app#build")
        .unwrap();
    assert_eq!(app["command"], "echo building");
    assert!(app["dependencies"].is_array());
    assert_eq!(app["cache"]["status"], "MISS");
}

#[test]
fn test_dry_run_cache_hit_after_real_run() {
    // Regression test for https://github.com/vercel/turborepo/issues/9044
    // After a real run populates the cache, --dry=json should report HIT.
    let tempdir = tempfile::tempdir().unwrap();
    setup::setup_integration_test(tempdir.path(), "basic_monorepo", "npm@10.5.0", false).unwrap();

    // First: real run to populate cache
    let output = run_turbo(tempdir.path(), &["run", "build"]);
    assert!(output.status.success(), "real run should succeed");

    // Second: dry run should see cache hits
    let output = run_turbo(tempdir.path(), &["run", "build", "--dry=json"]);
    assert!(output.status.success(), "dry run should succeed");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let json: serde_json::Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("failed to parse dry run JSON: {e}\nstdout: {stdout}"));

    let tasks = json["tasks"].as_array().expect("tasks should be an array");
    for task in tasks {
        let task_id = task["taskId"].as_str().unwrap_or("<unknown>");
        let command = task["command"].as_str().unwrap_or("");
        // Skip tasks that don't have a real command (transit nodes, etc.)
        if command == "<NONEXISTENT>" {
            continue;
        }
        let status = task["cache"]["status"].as_str().unwrap_or("UNKNOWN");
        assert_eq!(
            status, "HIT",
            "task {task_id} should be a cache HIT in dry run after a real run"
        );
    }
}

#[test]
fn test_dry_run_respects_cache_false() {
    // When a task has cache:false, --dry=json should report MISS,
    // matching what a normal run would do (cache bypass).
    let tempdir = tempfile::tempdir().unwrap();
    setup::setup_integration_test(tempdir.path(), "basic_monorepo", "npm@10.5.0", false).unwrap();

    // Replace turbo.json with a config that disables caching for build
    std::fs::write(
        tempdir.path().join("turbo.json"),
        r#"{
  "$schema": "https://turborepo.dev/schema.json",
  "tasks": {
    "build": {
      "cache": false
    }
  }
}"#,
    )
    .unwrap();
    git(
        tempdir.path(),
        &["commit", "-am", "disable cache", "--quiet"],
    );

    // Real run (cache won't be written since cache:false)
    let output = run_turbo(tempdir.path(), &["run", "build"]);
    assert!(output.status.success());

    // Dry run should also report MISS since caching is disabled
    let output = run_turbo(tempdir.path(), &["run", "build", "--dry=json"]);
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    let json: serde_json::Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("failed to parse dry run JSON: {e}\nstdout: {stdout}"));

    let tasks = json["tasks"].as_array().expect("tasks should be an array");
    for task in tasks {
        let command = task["command"].as_str().unwrap_or("");
        if command == "<NONEXISTENT>" {
            continue;
        }
        let task_id = task["taskId"].as_str().unwrap_or("<unknown>");
        let status = task["cache"]["status"].as_str().unwrap_or("UNKNOWN");
        assert_eq!(
            status, "MISS",
            "task {task_id} with cache:false should be MISS in dry run"
        );
    }
}

#[test]
fn test_dry_run_text_escapes_workflow_command_delimiters() {
    let tempdir = tempfile::tempdir().unwrap();
    setup::setup_integration_test(tempdir.path(), "basic_monorepo", "npm@10.5.0", false).unwrap();

    let manifest_path = tempdir.path().join("apps/my-app/package.json");
    let mut manifest: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&manifest_path).unwrap()).unwrap();
    let malicious = "echo building && echo ::error::forged && echo ::stop-commands::token && echo \
                     ##[stop-commands]token\n::error::next"
        .to_string();
    manifest["scripts"]["build"] = serde_json::Value::String(malicious.clone());
    std::fs::write(
        &manifest_path,
        serde_json::to_string_pretty(&manifest).unwrap(),
    )
    .unwrap();
    git(
        tempdir.path(),
        &["commit", "-am", "malicious script", "--quiet"],
    );

    let output = run_turbo(tempdir.path(), &["run", "build", "--dry"]);
    assert!(output.status.success(), "dry run failed: {output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);

    assert!(
        !stdout.contains("::error::forged"),
        "modern workflow command leaked into stdout:\n{stdout}"
    );
    assert!(
        !stdout.contains("::stop-commands::"),
        "modern stop-commands leaked into stdout:\n{stdout}"
    );
    assert!(
        !stdout.contains("##["),
        "legacy workflow command leaked into stdout:\n{stdout}"
    );
    assert!(
        stdout
            .lines()
            .all(|line| !line.trim_start().starts_with("::")),
        "a dry-run line starts with a workflow delimiter:\n{stdout}"
    );
    assert!(
        stdout.contains(":\\:error:\\:forged"),
        "escaped command missing from stdout:\n{stdout}"
    );
    assert!(
        stdout.contains("##\\[stop-commands]"),
        "escaped legacy command missing from stdout:\n{stdout}"
    );

    let output = run_turbo(tempdir.path(), &["run", "build", "--dry=json"]);
    assert!(output.status.success(), "dry JSON run failed: {output:?}");
    let raw_json = String::from_utf8_lossy(&output.stdout);
    assert!(
        !raw_json.contains("::error::forged"),
        "modern workflow command leaked into raw JSON stdout:\n{raw_json}"
    );
    assert!(
        !raw_json.contains("##["),
        "legacy workflow command leaked into raw JSON stdout:\n{raw_json}"
    );
    let json: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("dry JSON output parses");
    let command = json["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|task| task["taskId"] == "my-app#build")
        .unwrap()["command"]
        .as_str()
        .unwrap();
    assert_eq!(
        command, malicious,
        "JSON command fact stays unchanged after delimiter escaping"
    );
}
