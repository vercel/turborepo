#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]

use std::fs;

use crate::common::{combined_output, run_turbo_with_env, setup};

fn get_package_manager(dir: &std::path::Path) -> String {
    let output = run_turbo_with_env(dir, &["config"], &[("TURBO_LOG_VERBOSITY", "off")]);
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    json["packageManager"].as_str().unwrap().to_string()
}

fn set_package_manager(dir: &std::path::Path, pm: &str) {
    let pkg_path = dir.join("package.json");
    let contents = fs::read_to_string(&pkg_path).unwrap();
    let mut pkg: serde_json::Value = serde_json::from_str(&contents).unwrap();
    pkg["packageManager"] = serde_json::Value::String(pm.to_string());
    fs::write(&pkg_path, serde_json::to_string_pretty(&pkg).unwrap()).unwrap();
}

fn remove_package_manager(dir: &std::path::Path) {
    let pkg_path = dir.join("package.json");
    let contents = fs::read_to_string(&pkg_path).unwrap();
    let mut pkg: serde_json::Value = serde_json::from_str(&contents).unwrap();
    pkg.as_object_mut().unwrap().remove("packageManager");
    fs::write(&pkg_path, serde_json::to_string_pretty(&pkg).unwrap()).unwrap();
}

fn set_dev_engines_package_manager(dir: &std::path::Path, name: &str, version: &str) {
    let pkg_path = dir.join("package.json");
    let contents = fs::read_to_string(&pkg_path).unwrap();
    let mut pkg: serde_json::Value = serde_json::from_str(&contents).unwrap();
    pkg.as_object_mut().unwrap().remove("packageManager");
    pkg["devEngines"]["packageManager"] = serde_json::json!({
        "name": name,
        "version": version,
    });
    fs::write(&pkg_path, serde_json::to_string_pretty(&pkg).unwrap()).unwrap();
}

#[test]
fn test_detect_npm() {
    let tempdir = tempfile::tempdir().unwrap();
    setup::setup_integration_test(tempdir.path(), "basic_monorepo", "npm@8.19.4", false).unwrap();
    assert_eq!(get_package_manager(tempdir.path()), "npm");
}

#[test]
fn test_detect_npm_from_dev_engines_package_manager() {
    let tempdir = tempfile::tempdir().unwrap();
    setup::setup_integration_test(tempdir.path(), "basic_monorepo", "npm@8.19.4", false).unwrap();
    set_dev_engines_package_manager(tempdir.path(), "npm", "8.19.4");
    assert_eq!(get_package_manager(tempdir.path()), "npm");
}

#[test]
fn test_detect_aube_from_dev_engines_package_manager() {
    let tempdir = tempfile::tempdir().unwrap();
    setup::setup_integration_test(tempdir.path(), "basic_monorepo", "npm@8.19.4", false).unwrap();
    set_dev_engines_package_manager(tempdir.path(), "aube", "0.1.0");
    assert_eq!(get_package_manager(tempdir.path()), "aube");
}

#[test]
fn test_detect_vlt() {
    let tempdir = tempfile::tempdir().unwrap();
    setup::setup_integration_test(tempdir.path(), "basic_monorepo", "npm@8.19.4", false).unwrap();
    set_package_manager(tempdir.path(), "vlt@1.8.0");
    assert_eq!(get_package_manager(tempdir.path()), "vlt");
}

#[test]
fn test_detect_vlt_from_dev_engines_package_manager() {
    let tempdir = tempfile::tempdir().unwrap();
    setup::setup_integration_test(tempdir.path(), "basic_monorepo", "npm@8.19.4", false).unwrap();
    // a devEngines declaration has to agree with the lockfile on disk
    fs::remove_file(tempdir.path().join("package-lock.json")).unwrap();
    fs::write(
        tempdir.path().join("vlt-lock.json"),
        r#"{"lockfileVersion": 1, "options": {}, "nodes": {}, "edges": {}}"#,
    )
    .unwrap();
    set_dev_engines_package_manager(tempdir.path(), "vlt", "1.8.0");
    assert_eq!(get_package_manager(tempdir.path()), "vlt");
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
    // as `vlt install` writes it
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
    // the catalog entry that is not a workspace stays an external dependency
    assert_ne!(app["hashOfExternalDependencies"], json!(""));
}

// vlt can satisfy a registry package's dependency with a local workspace
// (`app -> is-odd (registry) -> is-number (workspace) -> base (workspace)`).
// Changing `is-number` or `base` must select `app` under `--affected` and
// establish task/input dependencies even though `app/package.json` never names
// either workspace.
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

    // Modify only `packages/is-number/index.js`: `app` must be selected by
    // `--affected`.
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

    // Revert `is-number` and modify only `packages/base/index.js`:
    // transitive chain `app -> is-odd (registry) -> is-number -> base` must also
    // select `app`.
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
    setup::setup_integration_test(tempdir.path(), "basic_monorepo", "npm@8.19.4", false).unwrap();
    remove_package_manager(tempdir.path());

    let output = run_turbo_with_env(
        tempdir.path(),
        &["config"],
        &[("TURBO_LOG_VERBOSITY", "off")],
    );

    assert!(!output.status.success());
    assert!(
        combined_output(&output).contains("devEngines.packageManager"),
        "expected missing declaration error, got {}",
        combined_output(&output)
    );
}

#[test]
fn test_detect_yarn() {
    let tempdir = tempfile::tempdir().unwrap();
    setup::setup_integration_test(tempdir.path(), "basic_monorepo", "npm@8.19.4", false).unwrap();
    set_package_manager(tempdir.path(), "yarn@1.22.7");
    assert_eq!(get_package_manager(tempdir.path()), "yarn");
}

#[test]
fn test_detect_berry() {
    let tempdir = tempfile::tempdir().unwrap();
    setup::setup_integration_test(tempdir.path(), "basic_monorepo", "npm@8.19.4", false).unwrap();
    set_package_manager(tempdir.path(), "yarn@2.0.0");
    fs::write(
        tempdir.path().join(".yarnrc.yml"),
        "nodeLinker: node-modules\n",
    )
    .unwrap();
    assert_eq!(get_package_manager(tempdir.path()), "berry");
}

#[test]
fn test_detect_pnpm6() {
    let tempdir = tempfile::tempdir().unwrap();
    setup::setup_integration_test(tempdir.path(), "basic_monorepo", "npm@8.19.4", false).unwrap();
    set_package_manager(tempdir.path(), "pnpm@6.0.0");
    fs::write(
        tempdir.path().join("pnpm-workspace.yaml"),
        "packages:\n  - apps/*\n",
    )
    .unwrap();
    assert_eq!(get_package_manager(tempdir.path()), "pnpm6");
}

#[test]
fn test_detect_pnpm() {
    let tempdir = tempfile::tempdir().unwrap();
    setup::setup_integration_test(tempdir.path(), "basic_monorepo", "npm@8.19.4", false).unwrap();
    set_package_manager(tempdir.path(), "pnpm@7.0.0");
    fs::write(
        tempdir.path().join("pnpm-workspace.yaml"),
        "packages:\n  - apps/*\n",
    )
    .unwrap();
    assert_eq!(get_package_manager(tempdir.path()), "pnpm");
}
