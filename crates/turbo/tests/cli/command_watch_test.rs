#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]

use std::{fs, path::Path};

use crate::common::{run_turbo, run_turbo_with_env, setup};

fn setup_watch_workspace(dir: &Path) {
    fs::create_dir_all(dir.join("packages/web")).unwrap();
    fs::write(
        dir.join("package.json"),
        r#"{"name":"root","private":true,"packageManager":"npm@10.5.0","workspaces":["packages/*"]}"#,
    )
    .unwrap();
    fs::write(
        dir.join("package-lock.json"),
        r#"{"name":"root","lockfileVersion":3,"packages":{"":{"name":"root","workspaces":["packages/*"]},"packages/web":{"name":"web","version":"1.0.0"},"node_modules/web":{"resolved":"packages/web","link":true}}}"#,
    )
    .unwrap();
    fs::write(
        dir.join("packages/web/package.json"),
        r#"{"name":"web","version":"1.0.0","scripts":{"build":"echo built"}}"#,
    )
    .unwrap();
    fs::write(dir.join("turbo.json"), r#"{"tasks":{"build":{}}}"#).unwrap();
    setup::setup_git(dir).unwrap();
}

#[test]
fn watch_without_tasks_prints_potential_tasks_and_returns_one() {
    let dir = tempfile::tempdir().unwrap();
    setup_watch_workspace(dir.path());
    let output = run_turbo(dir.path(), &["--skip-infer", "watch"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert_eq!(
        output.status.code(),
        Some(1),
        "stdout: {stdout}\nstderr: {stderr}"
    );
    assert!(
        stdout.contains("No tasks provided, here are some potential ones"),
        "{stdout}"
    );
    assert!(
        stdout.contains("build") && stdout.contains("web"),
        "{stdout}"
    );
    assert!(stderr.is_empty(), "unexpected stderr: {stderr}");
}

#[test]
fn watch_without_tasks_preserves_experimental_write_cache_flag() {
    let dir = tempfile::tempdir().unwrap();
    setup_watch_workspace(dir.path());
    let output = run_turbo(
        dir.path(),
        &["--skip-infer", "watch", "--experimental-write-cache"],
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert_eq!(
        output.status.code(),
        Some(1),
        "stdout: {stdout}\nstderr: {stderr}"
    );
    assert!(
        stdout.contains("No tasks provided, here are some potential ones"),
        "{stdout}"
    );
    assert!(stderr.is_empty(), "unexpected stderr: {stderr}");
}

#[test]
fn watch_reports_configuration_error() {
    let dir = tempfile::tempdir().unwrap();
    setup_watch_workspace(dir.path());
    fs::write(dir.path().join("turbo.json"), "{").unwrap();
    let output = run_turbo(dir.path(), &["--skip-infer", "watch", "build"]);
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
}

#[test]
fn watch_rejects_invalid_run_options_before_starting() {
    let dir = tempfile::tempdir().unwrap();
    setup_watch_workspace(dir.path());
    let output = run_turbo_with_env(
        dir.path(),
        &["--skip-infer", "watch", "build"],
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
    assert!(stderr.contains("TURBO_CONCURRENCY"), "{stderr}");
    assert!(!stdout.contains("Packages in scope"), "{stdout}");
}

#[test]
fn watch_rejects_an_unknown_flag_before_dispatch() {
    let dir = tempfile::tempdir().unwrap();
    setup_watch_workspace(dir.path());
    let output = run_turbo(
        dir.path(),
        &["--skip-infer", "watch", "build", "--bad-flag"],
    );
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
    assert!(!stderr.contains("Packages in scope"), "{stderr}");
}
