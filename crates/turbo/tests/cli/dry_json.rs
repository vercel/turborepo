#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]

use std::path::Path;

use serde_json::{Value, json};

use crate::common::{git, run_turbo, run_turbo_with_env, setup};

fn turbo_dry_json(test_dir: &Path, args: &[&str]) -> Result<Value, anyhow::Error> {
    turbo_dry_json_with_env(test_dir, args, &[])
}

fn turbo_dry_json_with_env(
    test_dir: &Path,
    args: &[&str],
    env: &[(&str, &str)],
) -> Result<Value, anyhow::Error> {
    let output = run_turbo_with_env(test_dir, args, env);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "expected dry-run JSON success for {args:?}\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stderr.is_empty(),
        "expected clean stderr for --dry=json {args:?}, got:\n{stderr}"
    );
    let json: Value = serde_json::from_str(&stdout)?;
    Ok(json)
}

fn turbo_dry_json_expect_failure(test_dir: &Path, args: &[&str]) -> String {
    let output = run_turbo(test_dir, args);
    assert!(!output.status.success());
    assert!(
        output.stdout.is_empty(),
        "expected empty stdout on dry-run JSON failure, got:\n{}",
        String::from_utf8_lossy(&output.stdout)
    );
    String::from_utf8_lossy(&output.stderr).to_string()
}

#[test]
fn test_monorepo_dry_json_wire_contract() -> Result<(), anyhow::Error> {
    let tempdir = tempfile::tempdir()?;
    setup::setup_integration_test(tempdir.path(), "basic_monorepo", "npm@10.5.0", false)?;

    let json = turbo_dry_json(tempdir.path(), &["run", "build", "--dry=json"])?;

    let version = json["turboVersion"]
        .as_str()
        .expect("turboVersion should be a string");
    assert!(
        version
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-'),
        "turboVersion should match [a-z0-9.-]+, got: {version}"
    );

    let mut keys: Vec<String> = json.as_object().unwrap().keys().cloned().collect();
    keys.sort();
    insta::assert_json_snapshot!("monorepo_top_level_keys", keys);
    assert!(json.get("execution").is_none());

    insta::assert_json_snapshot!("monorepo_global_cache_inputs", json["globalCacheInputs"]);

    let tasks = json["tasks"].as_array().unwrap();
    let my_app_task = tasks
        .iter()
        .find(|t| t["taskId"] == "my-app#build")
        .expect("my-app#build task not found")
        .clone();
    let util_task = tasks
        .iter()
        .find(|t| t["taskId"] == "util#build")
        .expect("util#build task not found")
        .clone();

    insta::with_settings!({ filters => vec![(r"\\\\", "/"), (r#""hash": "[0-9a-f]{16}""#, r#""hash": "[HASH]""#)] }, {
        insta::assert_json_snapshot!("monorepo_my_app_build_task", my_app_task);
        insta::assert_json_snapshot!("monorepo_util_build_task", util_task);
    });

    let env_json = turbo_dry_json_with_env(
        tempdir.path(),
        &["run", "build", "--dry=json", "--filter=util"],
        &[("NODE_ENV", "banana")],
    )?;
    let env_vars = env_json["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["taskId"] == "util#build")
        .unwrap()["environmentVariables"]
        .clone();
    insta::assert_json_snapshot!("monorepo_util_build_env_vars_with_node_env", env_vars);

    let no_changes = turbo_dry_json(
        tempdir.path(),
        &["run", "build", "--dry=json", "--filter=[main]"],
    )?;
    assert_eq!(no_changes["packages"], json!([]));
    assert_eq!(no_changes["tasks"], json!([]));

    let stderr =
        turbo_dry_json_expect_failure(tempdir.path(), &["run", "doesnotexist", "--dry=json"]);
    assert!(
        stderr.contains("Could not find task `doesnotexist` in project"),
        "Expected missing task error, got: {stderr}"
    );
    Ok(())
}

#[test]
fn test_single_package_dry_json_wire_contract() -> Result<(), anyhow::Error> {
    let tempdir = tempfile::tempdir()?;
    setup::setup_integration_test(tempdir.path(), "single_package", "npm@10.5.0", false)?;

    let json = turbo_dry_json(tempdir.path(), &["run", "test", "--dry=json"])?;
    assert!(json.get("packages").is_none());
    assert!(json.get("execution").is_none());

    insta::with_settings!({ filters => vec![(r"\\\\", "/"), (r#""hash": "[0-9a-f]{16}""#, r#""hash": "[HASH]""#)] }, {
        insta::assert_json_snapshot!(
            "single_package_with_deps",
            json,
            {
                ".id" => "[id]",
                ".turboVersion" => "[turboVersion]",
                ".user" => "[user]",
                ".scm.sha" => "[sha]",
                ".scm.branch" => "[branch]",
            }
        );
    });

    let no_changes = turbo_dry_json(
        tempdir.path(),
        &["run", "build", "--dry=json", "--filter=[main]"],
    )?;
    assert!(no_changes.get("packages").is_none());
    assert_eq!(no_changes["tasks"], json!([]));
    Ok(())
}

#[test]
fn test_single_package_no_config() -> Result<(), anyhow::Error> {
    let tempdir = tempfile::tempdir()?;
    setup::setup_integration_test(tempdir.path(), "single_package", "npm@10.5.0", false)?;

    std::fs::remove_file(tempdir.path().join("turbo.json"))?;
    git(
        tempdir.path(),
        &["commit", "-am", "Delete turbo config", "--quiet"],
    );

    let json = turbo_dry_json(tempdir.path(), &["run", "build", "--dry=json"])?;

    insta::with_settings!({ filters => vec![(r"\\\\", "/"), (r#""hash": "[0-9a-f]{16}""#, r#""hash": "[HASH]""#)] }, {
        insta::assert_json_snapshot!(
            "single_package_no_config",
            json,
            {
                ".id" => "[id]",
                ".turboVersion" => "[turboVersion]",
                ".user" => "[user]",
                ".scm.sha" => "[sha]",
                ".scm.branch" => "[branch]",
            }
        );
    });
    Ok(())
}
