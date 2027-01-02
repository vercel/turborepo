#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]

use crate::common::{git, run_turbo, run_turbo_with_env, setup};

#[test]
fn test_dry_run_text_output_and_env_redaction() {
    let tempdir = tempfile::tempdir().unwrap();
    setup::setup_integration_test(tempdir.path(), "basic_monorepo", "npm@10.5.0", false).unwrap();

    let output = run_turbo(tempdir.path(), &["run", "build", "--dry"]);
    assert!(output.status.success());
    assert!(
        output.stderr.is_empty(),
        "expected empty stderr for --dry, got:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);

    assert!(stdout.contains("Packages in Scope"));
    assert!(stdout.contains("another"));
    assert!(stdout.contains("my-app"));
    assert!(stdout.contains("util"));

    assert!(stdout.contains("Global Hash Inputs"));
    assert!(stdout.contains("Global Env Vars"));
    assert!(stdout.contains("SOME_ENV_VAR"));

    assert!(stdout.contains("my-app#build"));
    assert!(stdout.contains("echo building"));
    assert!(stdout.contains("util#build"));
    assert!(stdout.contains("Env Vars"));
    assert!(stdout.contains("NODE_ENV"));

    let env_output = run_turbo_with_env(
        tempdir.path(),
        &["run", "build", "--dry", "--filter=util"],
        &[("NODE_ENV", "banana")],
    );
    assert!(env_output.status.success());
    let env_stdout = String::from_utf8_lossy(&env_output.stdout);
    assert!(
        !env_stdout.contains("Environment Variables"),
        "should not contain 'Environment Variables' header: {env_stdout}"
    );
    assert!(
        !env_stdout.contains("banana"),
        "raw environment variable value leaked into dry-run text: {env_stdout}"
    );
}

#[test]
fn test_dry_run_cache_hit_after_real_run() {
    let tempdir = tempfile::tempdir().unwrap();
    setup::setup_integration_test(tempdir.path(), "basic_monorepo", "npm@10.5.0", false).unwrap();

    let output = run_turbo(tempdir.path(), &["run", "build"]);
    assert!(output.status.success(), "real run should succeed");

    let output = run_turbo(tempdir.path(), &["run", "build", "--dry=json"]);
    assert!(output.status.success(), "dry run should succeed");
    assert!(output.stderr.is_empty(), "expected clean stderr");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let json: serde_json::Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("failed to parse dry run JSON: {e}\nstdout: {stdout}"));

    let tasks = json["tasks"].as_array().expect("tasks should be an array");
    for task in tasks {
        let task_id = task["taskId"].as_str().unwrap_or("<unknown>");
        let command = task["command"].as_str().unwrap_or("");
        if command == "<NONEXISTENT>" {
            continue;
        }
        let status = task["cache"]["status"].as_str().unwrap_or("UNKNOWN");
        assert_eq!(
            status, "HIT",
            "task {task_id} should be a cache HIT in dry run after a real run"
        );
        assert_eq!(
            task["cache"]["source"].as_str(),
            Some("LOCAL"),
            "task {task_id} should report LOCAL cache source"
        );
    }
}

#[test]
fn test_dry_run_respects_cache_false() {
    let tempdir = tempfile::tempdir().unwrap();
    setup::setup_integration_test(tempdir.path(), "basic_monorepo", "npm@10.5.0", false).unwrap();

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

    let output = run_turbo(tempdir.path(), &["run", "build"]);
    assert!(output.status.success());

    let output = run_turbo(tempdir.path(), &["run", "build", "--dry=json"]);
    assert!(output.status.success());
    assert!(output.stderr.is_empty(), "expected clean stderr");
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
        assert!(
            task["cache"].get("source").is_none(),
            "task {task_id} cache miss must omit cache.source"
        );
        assert!(
            task.get("logFile").is_none(),
            "task {task_id} with cache:false must omit logFile"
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
