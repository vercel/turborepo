#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]

use std::{collections::HashSet, fs, path::Path};

use crate::common::{git, run_turbo, run_turbo_with_env, setup};

fn set_filter_using_tasks(dir: &Path, filter_using_tasks: bool) {
    let config_path = dir.join("turbo.json");
    let mut config: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&config_path).unwrap()).unwrap();
    config["futureFlags"]["filterUsingTasks"] = filter_using_tasks.into();
    fs::write(config_path, serde_json::to_string_pretty(&config).unwrap()).unwrap();
}

fn setup_fixture(dir: &Path, filter_using_tasks: bool) {
    setup::setup_integration_test(dir, "basic_monorepo", "npm@10.5.0", false).unwrap();

    let mut root_pkg: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(dir.join("package.json")).unwrap()).unwrap();
    root_pkg["scripts"]["lint"] = "echo root lint".into();
    fs::write(
        dir.join("package.json"),
        serde_json::to_string_pretty(&root_pkg).unwrap(),
    )
    .unwrap();

    let mut app: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(dir.join("apps/my-app/package.json")).unwrap())
            .unwrap();
    app["scripts"]["test"] = "echo testing".into();
    fs::write(
        dir.join("apps/my-app/package.json"),
        serde_json::to_string_pretty(&app).unwrap(),
    )
    .unwrap();

    let mut another: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(dir.join("packages/another/package.json")).unwrap(),
    )
    .unwrap();
    another["scripts"]["build"] = "echo building".into();
    fs::write(
        dir.join("packages/another/package.json"),
        serde_json::to_string_pretty(&another).unwrap(),
    )
    .unwrap();

    let turbo_json = serde_json::json!({
        "futureFlags": {
            "filterUsingTasks": filter_using_tasks
        },
        "tasks": {
            "build": { "dependsOn": ["^build"] },
            "test": { "dependsOn": ["build"] },
            "//#lint": {}
        }
    });
    fs::write(
        dir.join("turbo.json"),
        serde_json::to_string_pretty(&turbo_json).unwrap(),
    )
    .unwrap();
    git(dir, &["add", "."]);
    git(dir, &["commit", "-m", "package scope fixture", "--quiet"]);
}

fn setup_tag_fixture(dir: &Path, filter_using_tasks: bool) {
    setup_fixture(dir, filter_using_tasks);
    let mut json: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(dir.join("turbo.json")).unwrap()).unwrap();
    json["tags"] = serde_json::json!(["root-only"]);
    json["tasks"]["another#build"] = serde_json::json!({"tags": ["ci", "ci..."]});
    fs::write(
        dir.join("turbo.json"),
        serde_json::to_string_pretty(&json).unwrap(),
    )
    .unwrap();
    fs::write(
        dir.join("apps/my-app/turbo.json"),
        r#"{"extends": ["//"], "tags": ["ci", "ci..."]}"#,
    )
    .unwrap();
}

fn dry_task_ids(dir: &Path, args: &[&str]) -> HashSet<String> {
    let mut command = vec!["run"];
    command.extend_from_slice(args);
    command.push("--dry=json");
    let output = run_turbo(dir, &command);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "dry run failed: stdout={stdout}, stderr={stderr}"
    );
    let summary: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    summary["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|task| task["taskId"].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn tag_filter_cli_routing_and_cross_mode_equivalence() {
    let tempdir = tempfile::tempdir().unwrap();
    let dir = tempdir.path();
    setup_tag_fixture(dir, false);

    let cases: &[(&[&str], &[&str])] = &[
        (
            &["build", "test", "--filter=tag:ci"],
            &["my-app#build", "my-app#test", "another#build", "util#build"],
        ),
        (
            &["build", "test", "--filter=tag:ci", "--only"],
            &["my-app#build", "my-app#test", "another#build", "util#build"],
        ),
        (
            &["build", r#"--filter=tag:"ci...""#],
            &["my-app#build", "another#build", "util#build"],
        ),
        (&["lint", "build", "--filter=tag:root-only"], &["//#lint"]),
        (&["test", "--filter=my-app", "--only"], &["my-app#test"]),
    ];

    let mut legacy_results = Vec::with_capacity(cases.len());
    for &(args, expected) in cases {
        let actual = dry_task_ids(dir, args);
        let expected_set: HashSet<String> = expected.iter().map(|&id| id.to_string()).collect();
        assert_eq!(actual, expected_set, "filterUsingTasks=false args={args:?}");
        legacy_results.push(actual);
    }

    set_filter_using_tasks(dir, true);
    for ((args, _), legacy) in cases.iter().zip(legacy_results) {
        let task_mode = dry_task_ids(dir, args);
        assert_eq!(
            task_mode, legacy,
            "cross-mode mismatch between filterUsingTasks=false and true for {args:?}"
        );
    }
}

#[test]
fn composed_task_tags_cli_routing_smoke() {
    let tempdir = tempfile::tempdir().unwrap();
    let dir = tempdir.path();
    setup::setup_integration_test(dir, "task_tags_extends", "npm@10.5.0", false).unwrap();

    for filter_using_tasks in [false, true] {
        set_filter_using_tasks(dir, filter_using_tasks);
        let expected: HashSet<String> = ["app#build", "shared#build"]
            .into_iter()
            .map(ToString::to_string)
            .collect();
        assert_eq!(
            dry_task_ids(dir, &["build", "--filter=tag:shared"]),
            expected,
            "composed tag:shared mismatch for filterUsingTasks={filter_using_tasks}"
        );
        assert!(
            dry_task_ids(
                dir,
                &[
                    "build",
                    "test",
                    "untagged",
                    "fresh",
                    "markerOnly",
                    "--filter=tag:$TURBO_EXTENDS$",
                ],
            )
            .is_empty(),
            "$TURBO_EXTENDS$ marker leaked for filterUsingTasks={filter_using_tasks}"
        );
    }
}

#[test]
fn adding_tag_filter_preserves_package_affected_semantics() {
    let tempdir = tempfile::tempdir().unwrap();
    let dir = tempdir.path();
    setup_tag_fixture(dir, false);
    let mut json: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(dir.join("turbo.json")).unwrap()).unwrap();
    json["tasks"]["build"]["inputs"] = serde_json::json!(["src/**"]);
    fs::write(
        dir.join("turbo.json"),
        serde_json::to_string_pretty(&json).unwrap(),
    )
    .unwrap();
    git(dir, &["add", "."]);
    git(dir, &["commit", "-m", "tag fixture", "--quiet"]);
    fs::write(dir.join("apps/my-app/README.md"), "changed outside inputs").unwrap();

    let run = |cwd: &Path, filter: &str| {
        let output = run_turbo_with_env(
            cwd,
            &["run", "build", "--affected", filter, "--dry=json"],
            &[("TURBO_SCM_BASE", "HEAD")],
        );
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        json["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|task| task["taskId"].as_str().unwrap().to_string())
            .collect::<HashSet<_>>()
    };

    let normal = run(dir, "--filter=my-app");
    assert!(!normal.is_empty());
    assert_eq!(normal, run(dir, "--filter=tag:ci"));
    assert_eq!(normal, run(&dir.join("packages/util"), "--filter=tag:ci"));
}

#[test]
fn missing_task_error_matches_across_filter_modes() {
    let tempdir = tempfile::tempdir().unwrap();
    let dir = tempdir.path();
    setup_fixture(dir, false);

    let args = [
        "run",
        "does-not-exist",
        "--filter=my-app",
        "--only",
        "--dry=json",
    ];
    let legacy = run_turbo(dir, &args);
    set_filter_using_tasks(dir, true);
    let task_mode = run_turbo(dir, &args);

    assert!(!legacy.status.success());
    assert_eq!(legacy.status.success(), task_mode.status.success());
    assert_eq!(
        String::from_utf8_lossy(&legacy.stderr),
        String::from_utf8_lossy(&task_mode.stderr)
    );
}
