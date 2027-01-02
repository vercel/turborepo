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
fn test_jsonc_target_selection_and_output() {
    let tempdir = tempfile::tempdir().unwrap();
    setup::setup_integration_test(tempdir.path(), "basic_monorepo", "npm@10.5.0", false).unwrap();

    fs::rename(
        tempdir.path().join("turbo.json"),
        tempdir.path().join("turbo.jsonc"),
    )
    .unwrap();
    fs::copy(
        basic_with_extends_json(),
        tempdir.path().join("apps/my-app/turbo.jsonc"),
    )
    .unwrap();
    fs::copy(
        basic_with_extends_json(),
        tempdir.path().join("packages/util/turbo.json"),
    )
    .unwrap();
    git_commit(tempdir.path(), "use turbo.jsonc in root and my-app");

    let output = run_turbo(tempdir.path(), &["build", "--output-logs=none"]);
    assert!(
        output.status.success(),
        "turbo build failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("2 successful, 2 total"), "{stdout}");
}

#[test]
fn test_duplicate_json_and_jsonc_errors_leave_files_unchanged() {
    let tempdir = tempfile::tempdir().unwrap();
    setup::setup_integration_test(tempdir.path(), "basic_monorepo", "npm@10.5.0", false).unwrap();

    let root_json = tempdir.path().join("turbo.json");
    let root_jsonc = tempdir.path().join("turbo.jsonc");
    fs::copy(&root_json, &root_jsonc).unwrap();
    let root_json_before = fs::read(&root_json).unwrap();
    let root_jsonc_before = fs::read(&root_jsonc).unwrap();

    let output = run_turbo(tempdir.path(), &["build"]);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("Remove either turbo.json or turbo.jsonc so there is only one"),
        "expected root duplicate config error, got: {stderr}"
    );
    assert_eq!(fs::read(&root_json).unwrap(), root_json_before);
    assert_eq!(fs::read(&root_jsonc).unwrap(), root_jsonc_before);

    fs::remove_file(&root_jsonc).unwrap();
    let app_dir = tempdir.path().join("apps/my-app");
    let pkg_json = app_dir.join("turbo.json");
    let pkg_jsonc = app_dir.join("turbo.jsonc");
    fs::copy(basic_with_extends_json(), &pkg_json).unwrap();
    fs::copy(basic_with_extends_json(), &pkg_jsonc).unwrap();
    let pkg_json_before = fs::read(&pkg_json).unwrap();
    let pkg_jsonc_before = fs::read(&pkg_jsonc).unwrap();

    let output = run_turbo(tempdir.path(), &["build"]);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("Remove either turbo.json or turbo.jsonc so there is only one"),
        "expected package duplicate config error, got: {stderr}"
    );
    assert_eq!(fs::read(&pkg_json).unwrap(), pkg_json_before);
    assert_eq!(fs::read(&pkg_jsonc).unwrap(), pkg_jsonc_before);
}

#[test]
fn test_unlink_target_selection_output_and_no_write_on_error() {
    let tempdir = tempfile::tempdir().unwrap();
    fs::write(
        tempdir.path().join("package.json"),
        r#"{"name":"root","packageManager":"npm@10.5.0"}"#,
    )
    .unwrap();
    let turbo_jsonc_path = tempdir.path().join("turbo.jsonc");
    let turbo_jsonc_before = "// repo root config\n{\n  \"tasks\": {}\n}\n";
    fs::write(&turbo_jsonc_path, turbo_jsonc_before).unwrap();

    let local_config_path = tempdir.path().join(".turbo/config.json");
    fs::create_dir_all(local_config_path.parent().unwrap()).unwrap();
    fs::write(
        &local_config_path,
        r#"{"apiurl":"https://cache.example","teamId":"team_123"}"#,
    )
    .unwrap();

    let output = run_turbo(tempdir.path(), &["unlink"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "expected unlink to succeed\nstdout: {stdout}\nstderr: {stderr}"
    );
    assert!(stdout.contains("Disabled Remote Caching"), "{stdout}");
    let updated: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&local_config_path).unwrap()).unwrap();
    assert_eq!(updated["apiurl"], "https://cache.example");
    assert!(updated.get("teamId").is_none(), "{updated}");
    assert_eq!(
        fs::read_to_string(&turbo_jsonc_path).unwrap(),
        turbo_jsonc_before,
        "unlink must not touch turbo.jsonc"
    );

    let malformed = "{";
    fs::write(&local_config_path, malformed).unwrap();
    let output = run_turbo(tempdir.path(), &["unlink"]);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("EOF while parsing an object"),
        "expected JSON parse error, got: {stderr}"
    );
    assert_eq!(fs::read_to_string(&local_config_path).unwrap(), malformed);
    assert_eq!(
        fs::read_to_string(&turbo_jsonc_path).unwrap(),
        turbo_jsonc_before
    );
}
