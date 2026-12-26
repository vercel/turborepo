#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]

use std::{fs, path::Path};

use crate::common::run_turbo_with_env;
#[cfg(unix)]
use crate::common::setup::prepend_to_path;

#[cfg(unix)]
fn write_fake_manager(dir: &Path, name: &str, log_env: &str) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;

    let bin = dir.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let script = bin.join(name);
    fs::write(
        &script,
        format!(
            r#"#!/bin/sh
if [ "$1" = "--version" ]; then
  echo "9.0.0"
  exit 0
fi
if [ -n "${log_env}" ]; then
  printf '%s\n' "$*" >> "${log_env}"
fi
exit 0
"#
        ),
    )
    .unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    bin
}

#[cfg(unix)]
fn setup_npm_repo(dir: &Path) {
    fs::write(
        dir.join("package.json"),
        serde_json::to_string_pretty(&serde_json::json!({
            "name": "convert-fixture",
            "packageManager": "npm@10.0.0",
            "workspaces": ["packages/*"],
            "devDependencies": { "ui": "*" }
        }))
        .unwrap(),
    )
    .unwrap();
    fs::write(dir.join("package-lock.json"), "{}\n").unwrap();
    fs::create_dir_all(dir.join("packages/app")).unwrap();
    fs::write(
        dir.join("packages/app/package.json"),
        serde_json::to_string_pretty(&serde_json::json!({
            "name": "app",
            "dependencies": { "ui": "*" }
        }))
        .unwrap(),
    )
    .unwrap();
    fs::create_dir_all(dir.join("packages/ui")).unwrap();
    fs::write(dir.join("packages/ui/package.json"), r#"{"name":"ui"}"#).unwrap();
}

#[cfg(unix)]
#[test]
fn convert_to_pnpm_through_the_cli() {
    let tempdir = tempfile::tempdir().unwrap();
    let dir = tempdir.path();
    setup_npm_repo(dir);
    let log = dir.join("pnpm.log");
    let bin = write_fake_manager(dir, "pnpm", "PNPM_CONVERT_LOG");
    let path = prepend_to_path(&bin);

    let output = run_turbo_with_env(
        dir,
        &["convert", "--to", "pnpm"],
        &[("PATH", &path), ("PNPM_CONVERT_LOG", log.to_str().unwrap())],
    );
    let combined = crate::common::combined_output(&output);
    assert!(output.status.code() == Some(0), "{combined}");

    let package_json: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(dir.join("package.json")).unwrap()).unwrap();
    assert_eq!(
        package_json["devEngines"]["packageManager"],
        serde_json::json!({ "name": "pnpm", "version": "9.0.0" })
    );
    assert!(package_json.get("packageManager").is_none());
    assert!(package_json.get("workspaces").is_none());
    assert_eq!(
        package_json["devDependencies"]["ui"],
        serde_json::Value::String("workspace:*".to_string())
    );
    assert_eq!(
        fs::read_to_string(dir.join("pnpm-workspace.yaml")).unwrap(),
        "packages:\n  - \"packages/*\""
    );
    assert!(!dir.join("package-lock.json").exists());
    assert_eq!(
        fs::read_to_string(&log).unwrap(),
        "import\ninstall --fix-lockfile\n"
    );

    let discovered =
        turborepo_repository::workspace_conversion::Project::discover(dir.to_str().unwrap())
            .unwrap();
    assert_eq!(discovered.package_manager.name(), "pnpm");
    assert_eq!(discovered.workspace_data.globs, vec!["packages/*"]);
}

#[cfg(unix)]
#[test]
fn convert_dry_preserves_every_file() {
    let tempdir = tempfile::tempdir().unwrap();
    let dir = tempdir.path();
    setup_npm_repo(dir);
    let original_package_json = fs::read_to_string(dir.join("package.json")).unwrap();
    let bin = write_fake_manager(dir, "yarn", "YARN_CONVERT_LOG");
    let path = prepend_to_path(&bin);

    let output = run_turbo_with_env(
        dir,
        &["convert", "--to", "yarn", "--dry", "--skip-install"],
        &[("PATH", &path)],
    );
    let combined = crate::common::combined_output(&output);
    assert!(output.status.code() == Some(0), "{combined}");
    assert_eq!(
        fs::read_to_string(dir.join("package.json")).unwrap(),
        original_package_json
    );
    assert!(dir.join("package-lock.json").exists());
    assert!(!dir.join("node_modules").exists());
}

#[cfg(unix)]
#[test]
fn convert_reports_an_already_converted_repository() {
    let tempdir = tempfile::tempdir().unwrap();
    let dir = tempdir.path();
    setup_npm_repo(dir);
    let bin = write_fake_manager(dir, "npm", "NPM_CONVERT_LOG");
    let path = prepend_to_path(&bin);

    let output = run_turbo_with_env(
        dir,
        &["convert", "--to", "npm", "--skip-install"],
        &[("PATH", &path)],
    );
    let combined = crate::common::combined_output(&output);
    assert!(output.status.code() == Some(1), "{combined}");
    assert!(combined.contains("You are already using this package manager"));
}

#[test]
fn convert_rejects_an_unknown_package_manager() {
    let tempdir = tempfile::tempdir().unwrap();
    let dir = tempdir.path();
    fs::write(
        dir.join("package.json"),
        r#"{"name":"fixture","packageManager":"npm@10.0.0"}"#,
    )
    .unwrap();
    let output = run_turbo_with_env(dir, &["convert", "--to", "unknown"], &[]);
    let combined = crate::common::combined_output(&output);
    assert!(output.status.code() == Some(1), "{combined}");
    assert!(
        combined.contains("Unknown package manager: unknown"),
        "{combined}"
    );
}
