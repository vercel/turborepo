#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]

use std::fs;

use crate::common::{combined_output, run_turbo_with_env};

#[test]
fn test_config_serializes_compatibility_package_manager_name() {
    let tempdir = tempfile::tempdir().unwrap();
    fs::write(
        tempdir.path().join("package.json"),
        r#"{"name":"root","private":true,"packageManager":"yarn@2.0.0"}"#,
    )
    .unwrap();
    fs::write(
        tempdir.path().join(".yarnrc.yml"),
        "nodeLinker: node-modules\n",
    )
    .unwrap();
    fs::write(tempdir.path().join("turbo.json"), r#"{"tasks":{}}"#).unwrap();

    let output = run_turbo_with_env(
        tempdir.path(),
        &["--skip-infer", "config"],
        &[("TURBO_LOG_VERBOSITY", "off")],
    );

    assert!(
        output.status.success(),
        "expected turbo config to succeed, got {}",
        combined_output(&output)
    );
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["packageManager"], "berry");
}

// vlt links a workspace for a `catalog:` dependency whose catalog entry is a
// range the workspace satisfies or the `workspace:` protocol, so tasks have
// to follow those workspaces.
#[test]
fn test_vlt_catalog_dependencies_on_workspaces() {
    use serde_json::json;

    let tempdir = tempfile::tempdir().unwrap();
    let dir = tempdir.path();
    let write = |path: &str, contents: serde_json::Value| {
        let path = dir.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents.to_string()).unwrap();
    };
    write(
        "package.json",
        json!({"name": "vlt-catalogs", "private": true, "packageManager": "vlt@1.9.0"}),
    );
    write(
        "vlt.json",
        json!({
            "workspaces": ["packages/*"],
            "catalog": {"lib": "^1.0.0", "left-pad": "^1.3.0"},
            "catalogs": {"internal": {"ui": "workspace:*"}}
        }),
    );
    write(
        "turbo.json",
        json!({"tasks": {"build": {"dependsOn": ["^build"]}}}),
    );
    write(
        "vlt-lock.json",
        json!({
            "lockfileVersion": 1,
            "options": {
                "catalog": {"lib": "^1.0.0", "left-pad": "^1.3.0"},
                "catalogs": {"internal": {"ui": "workspace:*"}}
            },
            "nodes": {"~npm~left-pad@1.3.0": [0, "left-pad"]},
            "edges": {
                "workspace~packages+app left-pad": "prod catalog: ~npm~left-pad@1.3.0",
                "workspace~packages+app lib": "prod catalog: workspace~packages+lib",
                "workspace~packages+app ui": "prod catalog:internal workspace~packages+ui"
            }
        }),
    );
    for (name, dependencies) in [
        (
            "app",
            json!({"lib": "catalog:", "ui": "catalog:internal", "left-pad": "catalog:"}),
        ),
        ("lib", json!({})),
        ("ui", json!({})),
        ("other", json!({})),
    ] {
        write(
            &format!("packages/{name}/package.json"),
            json!({
                "name": name,
                "version": "1.0.0",
                "scripts": {"build": "echo build"},
                "dependencies": dependencies
            }),
        );
    }

    let output = run_turbo_with_env(
        dir,
        &["run", "build", "--filter=app", "--dry=json"],
        &[("TURBO_LOG_VERBOSITY", "off")],
    );
    assert!(output.status.success(), "{}", combined_output(&output));
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let app = json["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|task| task["taskId"] == "app#build")
        .unwrap();
    assert_eq!(app["dependencies"], json!(["lib#build", "ui#build"]));
    assert_ne!(app["hashOfExternalDependencies"], json!(""));
}

// vlt can satisfy a registry package's dependency with a local workspace
// (`app -> is-odd (registry) -> is-number (workspace) -> base (workspace)`).
#[test]
fn test_vlt_transitive_workspace_link_selects_consumer_in_affected() {
    use serde_json::json;

    let tempdir = tempfile::tempdir().unwrap();
    let dir = tempdir.path();
    let write = |path: &str, contents: String| {
        let path = dir.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    };
    let write_json = |path: &str, contents: serde_json::Value| {
        write(path, contents.to_string());
    };

    write_json(
        "package.json",
        json!({"name": "vlt-peer-workspace", "private": true, "packageManager": "vlt@1.9.0"}),
    );
    write_json("vlt.json", json!({"workspaces": ["packages/*"]}));
    write_json(
        "turbo.json",
        json!({"tasks": {"build": {"dependsOn": ["^build"]}}}),
    );
    write_json(
        "vlt-lock.json",
        json!({
            "lockfileVersion": 1,
            "options": {},
            "nodes": {
                "~npm~is-odd@3.0.1": [0, "is-odd"]
            },
            "edges": {
                "workspace~packages+app is-odd": "prod ^3.0.1 ~npm~is-odd@3.0.1",
                "~npm~is-odd@3.0.1 is-number": "prod ^6.0.0 workspace~packages+is-number",
                "workspace~packages+is-number base": "prod workspace:* workspace~packages+base"
            }
        }),
    );

    write_json(
        "packages/app/package.json",
        json!({
            "name": "app",
            "version": "1.0.0",
            "scripts": {"build": "echo build"},
            "dependencies": {"is-odd": "^3.0.1"}
        }),
    );
    write_json(
        "packages/is-number/package.json",
        json!({
            "name": "is-number",
            "version": "6.0.0",
            "scripts": {"build": "echo build"},
            "dependencies": {"base": "workspace:*"}
        }),
    );
    write_json(
        "packages/base/package.json",
        json!({
            "name": "base",
            "version": "1.0.0",
            "scripts": {"build": "echo build"}
        }),
    );
    write_json(
        "packages/other/package.json",
        json!({
            "name": "other",
            "version": "1.0.0",
            "scripts": {"build": "echo build"}
        }),
    );
    write(
        "packages/is-number/index.js",
        "export const n = 1;\n".into(),
    );
    write("packages/base/index.js", "export const b = 1;\n".into());

    crate::common::git(dir, &["init", "-b", "main"]);
    crate::common::git(dir, &["config", "user.email", "test@example.com"]);
    crate::common::git(dir, &["config", "user.name", "Test"]);
    crate::common::git(dir, &["add", "."]);
    crate::common::git(dir, &["commit", "-m", "initial"]);

    write(
        "packages/is-number/index.js",
        "export const n = 2;\n".into(),
    );
    let output = run_turbo_with_env(
        dir,
        &["run", "build", "--affected", "--dry=json"],
        &[("TURBO_LOG_VERBOSITY", "off")],
    );
    assert!(output.status.success(), "{}", combined_output(&output));
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let packages: Vec<&str> = report["packages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p.as_str().unwrap())
        .collect();
    assert!(
        packages.contains(&"is-number"),
        "expected is-number in affected packages: {packages:?}"
    );
    assert!(
        packages.contains(&"app"),
        "expected app in affected packages: {packages:?}"
    );
    assert!(
        !packages.contains(&"other"),
        "did not expect unrelated package in affected packages: {packages:?}"
    );
    let app_task = report["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|task| task["taskId"] == "app#build")
        .unwrap();
    assert_eq!(app_task["dependencies"], json!(["is-number#build"]));

    write(
        "packages/is-number/index.js",
        "export const n = 1;\n".into(),
    );
    write("packages/base/index.js", "export const b = 2;\n".into());
    let output = run_turbo_with_env(
        dir,
        &["run", "build", "--affected", "--dry=json"],
        &[("TURBO_LOG_VERBOSITY", "off")],
    );
    assert!(output.status.success(), "{}", combined_output(&output));
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let packages: Vec<&str> = report["packages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p.as_str().unwrap())
        .collect();
    assert!(
        packages.contains(&"base") && packages.contains(&"is-number") && packages.contains(&"app"),
        "expected base, is-number, and app in affected packages: {packages:?}"
    );
    assert!(!packages.contains(&"other"));
}

#[test]
fn test_errors_without_package_manager_declaration() {
    let tempdir = tempfile::tempdir().unwrap();
    fs::write(
        tempdir.path().join("package.json"),
        r#"{"name":"root","private":true}"#,
    )
    .unwrap();
    fs::write(
        tempdir.path().join("package-lock.json"),
        r#"{"name":"root","lockfileVersion":3,"packages":{"":{"name":"root"}}}"#,
    )
    .unwrap();
    fs::write(tempdir.path().join("turbo.json"), r#"{"tasks":{}}"#).unwrap();

    let output = run_turbo_with_env(
        tempdir.path(),
        &["--skip-infer", "config"],
        &[("TURBO_LOG_VERBOSITY", "off")],
    );

    assert!(!output.status.success());
    assert!(
        combined_output(&output).contains("devEngines.packageManager"),
        "expected missing declaration error, got {}",
        combined_output(&output)
    );
}
