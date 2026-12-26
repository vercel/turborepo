#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]

use std::{fs, path::Path};

use crate::common::{run_turbo, run_turbo_with_env, setup};

fn setup_prune_workspace(dir: &Path) {
    fs::create_dir_all(dir.join("packages/web")).unwrap();
    fs::create_dir_all(dir.join("packages/util")).unwrap();
    fs::write(
        dir.join("package.json"),
        r#"{"name":"root","private":true,"packageManager":"npm@10.5.0","workspaces":["packages/*"]}"#,
    )
    .unwrap();
    fs::write(
        dir.join("package-lock.json"),
        r#"{"name":"root","lockfileVersion":3,"packages":{"":{"name":"root","workspaces":["packages/*"]},"packages/web":{"name":"web","version":"1.0.0","dependencies":{"util":"*"}},"node_modules/web":{"resolved":"packages/web","link":true},"packages/util":{"name":"util","version":"1.0.0"},"node_modules/util":{"resolved":"packages/util","link":true}}}"#,
    )
    .unwrap();
    fs::write(
        dir.join("packages/web/package.json"),
        r#"{"name":"web","version":"1.0.0","dependencies":{"util":"*"}}"#,
    )
    .unwrap();
    fs::write(
        dir.join("packages/util/package.json"),
        r#"{"name":"util","version":"1.0.0"}"#,
    )
    .unwrap();
    fs::write(dir.join("turbo.json"), r#"{"tasks":{"build":{}}}"#).unwrap();
    setup::setup_git(dir).unwrap();
}

#[test]
fn prune_succeeds_and_preserves_out_dir_flag() {
    let dir = tempfile::tempdir().unwrap();
    setup_prune_workspace(dir.path());
    let output = run_turbo(
        dir.path(),
        &["--skip-infer", "prune", "web", "--out-dir", "pruned-out"],
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert_eq!(
        output.status.code(),
        Some(0),
        "stdout: {stdout}\nstderr: {stderr}"
    );
    assert!(
        stdout.contains("Generating pruned monorepo for web"),
        "{stdout}"
    );
    assert!(stdout.contains(" - Added util"), "{stdout}");
    assert!(stdout.contains(" - Added web"), "{stdout}");
    assert!(stderr.is_empty(), "unexpected stderr: {stderr}");
    assert!(dir.path().join("pruned-out/package.json").is_file());
    assert!(dir.path().join("pruned-out/turbo.json").is_file());
    assert!(
        dir.path()
            .join("pruned-out/packages/web/package.json")
            .is_file()
    );
    assert!(
        dir.path()
            .join("pruned-out/packages/util/package.json")
            .is_file()
    );
}

#[test]
fn prune_accepts_deprecated_scope_flag() {
    let dir = tempfile::tempdir().unwrap();
    setup_prune_workspace(dir.path());
    let output = run_turbo(
        dir.path(),
        &[
            "--skip-infer",
            "prune",
            "--scope",
            "web",
            "--out-dir",
            "scoped",
        ],
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert_eq!(
        output.status.code(),
        Some(0),
        "stdout: {stdout}\nstderr: {stderr}"
    );
    assert!(
        stdout.contains("Generating pruned monorepo for web"),
        "{stdout}"
    );
    assert!(stdout.contains(" - Added web"), "{stdout}");
    assert!(stderr.contains("--scope is deprecated"), "{stderr}");
}

#[test]
fn prune_reports_configuration_error() {
    let dir = tempfile::tempdir().unwrap();
    setup_prune_workspace(dir.path());
    fs::write(dir.path().join("turbo.json"), "{").unwrap();
    let output = run_turbo(dir.path(), &["--skip-infer", "prune", "web"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert_eq!(
        output.status.code(),
        Some(1),
        "stdout: {stdout}\nstderr: {stderr}"
    );
    assert!(stdout.is_empty(), "unexpected stdout: {stdout}");
    assert!(stderr.contains("turbo_json_parse_error"), "{stderr}");
    assert!(stderr.contains("Failed to parse turbo.json"), "{stderr}");
    assert!(
        !dir.path().join("out").exists(),
        "prune wrote output after configuration failed"
    );
}

#[test]
fn prune_rejects_invalid_run_options_before_running() {
    let dir = tempfile::tempdir().unwrap();
    setup_prune_workspace(dir.path());
    let output = run_turbo_with_env(
        dir.path(),
        &["--skip-infer", "prune", "web", "--out-dir", "pruned-out"],
        &[("TURBO_CONCURRENCY", "invalid")],
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert_eq!(
        output.status.code(),
        Some(1),
        "stdout: {stdout}\nstderr: {stderr}"
    );
    assert!(stdout.is_empty(), "unexpected stdout: {stdout}");
    assert!(stderr.contains("Invalid value for"), "{stderr}");
    assert!(stderr.contains("concurrency"), "{stderr}");
    assert!(!dir.path().join("pruned-out").exists());
}

#[test]
fn prune_rejects_an_unknown_flag_before_dispatch() {
    let dir = tempfile::tempdir().unwrap();
    setup_prune_workspace(dir.path());
    let output = run_turbo(dir.path(), &["--skip-infer", "prune", "web", "--bad-flag"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert_eq!(
        output.status.code(),
        Some(1),
        "stdout: {stdout}\nstderr: {stderr}"
    );
    assert!(stdout.is_empty(), "unexpected stdout: {stdout}");
    assert!(
        stderr.contains("unexpected argument '--bad-flag' found"),
        "{stderr}"
    );
    assert!(!stderr.contains("Generating pruned monorepo"), "{stderr}");
}
