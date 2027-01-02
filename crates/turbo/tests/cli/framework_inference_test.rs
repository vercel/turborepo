#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]

use std::fs;

use crate::common::{run_turbo_with_env, setup};

#[test]
fn test_framework_inference_env_projection_smoke() {
    let tempdir = tempfile::tempdir().unwrap();
    setup::setup_integration_test(tempdir.path(), "framework_inference", "npm@10.5.0", false)
        .unwrap();

    fs::write(
        tempdir.path().join("turbo.json"),
        r#"{
  "$schema": "https://turborepo.dev/schema.json",
  "globalEnv": ["!NEXT_PUBLIC_GLOBAL_EXCLUDED"],
  "globalPassThroughEnv": [],
  "tasks": {
    "build": {
      "env": ["!NEXT_PUBLIC_TASK_EXCLUDED"]
    }
  }
}"#,
    )
    .unwrap();

    let enabled = run_turbo_with_env(
        tempdir.path(),
        &["run", "build", "--framework-inference=true", "--dry=json"],
        &[
            ("NEXT_PUBLIC_CHANGED", "true"),
            ("NEXT_PUBLIC_TASK_EXCLUDED", "true"),
            ("NEXT_PUBLIC_GLOBAL_EXCLUDED", "true"),
            ("NEXT_PUBLIC_IGNORED_VALUE", "true"),
            ("TURBO_CI_VENDOR_ENV_KEY", "NEXT_PUBLIC_IGNORED_"),
        ],
    );
    assert!(
        enabled.status.success(),
        "dry run failed: {}",
        String::from_utf8_lossy(&enabled.stderr)
    );
    let enabled_json: serde_json::Value = serde_json::from_slice(&enabled.stdout).unwrap();
    assert_eq!(enabled_json["frameworkInference"], true);
    assert_eq!(enabled_json["tasks"][0]["framework"], "nextjs");
    let inferred = enabled_json["tasks"][0]["environmentVariables"]["inferred"]
        .as_array()
        .unwrap();
    assert_eq!(inferred.len(), 1);
    assert!(
        inferred[0]
            .as_str()
            .unwrap()
            .starts_with("NEXT_PUBLIC_CHANGED=")
    );

    let disabled = run_turbo_with_env(
        tempdir.path(),
        &["run", "build", "--framework-inference=false", "--dry=json"],
        &[("NEXT_PUBLIC_CHANGED", "true")],
    );
    assert!(
        disabled.status.success(),
        "disabled dry run failed: {}",
        String::from_utf8_lossy(&disabled.stderr)
    );
    let disabled_json: serde_json::Value = serde_json::from_slice(&disabled.stdout).unwrap();
    assert_eq!(disabled_json["frameworkInference"], false);
    assert_eq!(disabled_json["tasks"][0]["framework"], "");
    assert_eq!(
        disabled_json["tasks"][0]["environmentVariables"]["inferred"],
        serde_json::json!([])
    );
}
