#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]

use std::{fs, path::Path};

use crate::common::{run_turbo, setup};

fn git_commit(dir: &Path, msg: &str) {
    std::process::Command::new("git")
        .args(["add", "."])
        .current_dir(dir)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .unwrap();
    std::process::Command::new("git")
        .args(["commit", "-am", msg, "--quiet", "--allow-empty"])
        .current_dir(dir)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .unwrap();
}

fn basic_with_extends_json() -> std::path::PathBuf {
    crate::common::manifest_dir()
        .join("../../turborepo-tests/integration/fixtures/turbo-configs/basic-with-extends.json")
}

#[test]
fn test_both_json_and_jsonc_in_root_is_error() {
    let tempdir = tempfile::tempdir().unwrap();
    setup::setup_integration_test(tempdir.path(), "basic_monorepo", "npm@10.5.0", false).unwrap();

    fs::copy(
        tempdir.path().join("turbo.json"),
        tempdir.path().join("turbo.jsonc"),
    )
    .unwrap();
    git_commit(tempdir.path(), "add turbo.jsonc");

    let output = run_turbo(tempdir.path(), &["build"]);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("Remove either turbo.json or turbo.jsonc so there is only one"),
        "expected duplicate config error, got: {stderr}"
    );
}

#[test]
fn test_turbo_jsonc_only_in_root() {
    let tempdir = tempfile::tempdir().unwrap();
    setup::setup_integration_test(tempdir.path(), "basic_monorepo", "npm@10.5.0", false).unwrap();

    fs::rename(
        tempdir.path().join("turbo.json"),
        tempdir.path().join("turbo.jsonc"),
    )
    .unwrap();
    git_commit(tempdir.path(), "rename to turbo.jsonc");

    let output = run_turbo(tempdir.path(), &["build", "--output-logs=none"]);
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("2 successful, 2 total"));
}

#[test]
fn test_root_json_package_jsonc() {
    let tempdir = tempfile::tempdir().unwrap();
    setup::setup_integration_test(tempdir.path(), "basic_monorepo", "npm@10.5.0", false).unwrap();

    fs::copy(
        basic_with_extends_json(),
        tempdir.path().join("apps/my-app/turbo.jsonc"),
    )
    .unwrap();
    git_commit(tempdir.path(), "add package turbo.jsonc");

    let output = run_turbo(tempdir.path(), &["build", "--output-logs=none"]);
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("2 successful, 2 total"));
}

#[test]
fn test_root_jsonc_package_json() {
    let tempdir = tempfile::tempdir().unwrap();
    setup::setup_integration_test(tempdir.path(), "basic_monorepo", "npm@10.5.0", false).unwrap();

    fs::rename(
        tempdir.path().join("turbo.json"),
        tempdir.path().join("turbo.jsonc"),
    )
    .unwrap();
    fs::copy(
        basic_with_extends_json(),
        tempdir.path().join("apps/my-app/turbo.json"),
    )
    .unwrap();
    git_commit(tempdir.path(), "jsonc root, json package");

    let output = run_turbo(tempdir.path(), &["build", "--output-logs=none"]);
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("2 successful, 2 total"));
}

#[test]
fn test_both_json_and_jsonc_in_package_is_error() {
    let tempdir = tempfile::tempdir().unwrap();
    setup::setup_integration_test(tempdir.path(), "basic_monorepo", "npm@10.5.0", false).unwrap();

    let app_dir = tempdir.path().join("apps/my-app");
    fs::copy(basic_with_extends_json(), app_dir.join("turbo.json")).unwrap();
    fs::copy(basic_with_extends_json(), app_dir.join("turbo.jsonc")).unwrap();
    git_commit(tempdir.path(), "both in package");

    let output = run_turbo(tempdir.path(), &["build"]);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("Remove either turbo.json or turbo.jsonc so there is only one"),
        "expected duplicate config error, got: {stderr}"
    );
}
