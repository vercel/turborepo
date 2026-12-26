#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]

use crate::common::{run_turbo, turbo_command};

fn write_npm_repo(root: &std::path::Path) {
    std::fs::write(
        root.join("package.json"),
        r#"{"name":"root","packageManager":"npm@10.5.0"}"#,
    )
    .unwrap();
    std::fs::write(
        root.join("package-lock.json"),
        r#"{"name":"root","lockfileVersion":3,"packages":{"":{"name":"root"}}}"#,
    )
    .unwrap();
    std::fs::write(root.join("turbo.json"), r#"{"tasks":{}}"#).unwrap();
}

fn write_cargo_workspace(root: &std::path::Path, turbo_json: &str) {
    std::fs::create_dir_all(root.join("crates/app/src")).unwrap();
    std::fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"crates/*\"]\nresolver = \"2\"\n\n[workspace.metadata]\nname = \
         \"acme\"\n",
    )
    .unwrap();
    std::fs::write(
        root.join("crates/app/Cargo.toml"),
        "[package]\nname = \"cargo-app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(root.join("crates/app/src/main.rs"), "fn main() {}\n").unwrap();
    std::fs::write(
        root.join("Cargo.lock"),
        "version = 4\n\n[[package]]\nname = \"cargo-app\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    std::fs::write(root.join("turbo.json"), turbo_json).unwrap();
}

fn config_json(stdout: &[u8]) -> serde_json::Value {
    serde_json::from_slice(stdout).expect("expected valid JSON from turbo config")
}

#[test]
fn config_prints_resolved_json_and_exits_zero() {
    let dir = tempfile::tempdir().unwrap();
    write_npm_repo(dir.path());

    let output = run_turbo(dir.path(), &["--skip-infer", "config"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert_eq!(
        output.status.code(),
        Some(0),
        "stdout: {stdout}\nstderr: {stderr}"
    );
    assert!(stderr.is_empty(), "{stderr}");
    let config = config_json(&output.stdout);
    assert_eq!(config["apiUrl"], "https://vercel.com/api");
    assert_eq!(config["packageManager"], "npm");
}

#[test]
fn config_reports_malformed_root_config_without_output() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("turbo.json"), "{").unwrap();

    let output = run_turbo(dir.path(), &["--skip-infer", "config"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert_eq!(
        output.status.code(),
        Some(1),
        "stdout: {stdout}\nstderr: {stderr}"
    );
    assert!(stdout.is_empty(), "{stdout}");
    assert!(stderr.contains("turbo_json_parse_error"), "{stderr}");
}

#[test]
fn config_reports_package_discovery_errors_without_output() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("turbo.json"), r#"{"tasks":{}}"#).unwrap();

    let output = run_turbo(dir.path(), &["--skip-infer", "config"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert_eq!(
        output.status.code(),
        Some(1),
        "stdout: {stdout}\nstderr: {stderr}"
    );
    assert!(stdout.is_empty(), "{stdout}");
    assert!(stderr.contains("Unable to read package.json"), "{stderr}");
}

#[test]
fn config_honors_root_turbo_json_future_flags() {
    let dir = tempfile::tempdir().unwrap();
    write_cargo_workspace(dir.path(), r#"{"tasks":{"build":{}}}"#);
    let custom = dir.path().join("custom.json");
    std::fs::write(
        &custom,
        r#"{"futureFlags":{"experimentalCargoWorkspaces":true},"daemon":false,"tasks":{"build":{}}}"#,
    )
    .unwrap();

    let output = run_turbo(
        dir.path(),
        &[
            "--skip-infer",
            "--root-turbo-json",
            custom.to_str().unwrap(),
            "config",
        ],
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert_eq!(
        output.status.code(),
        Some(0),
        "stdout: {stdout}\nstderr: {stderr}"
    );
    assert!(stderr.is_empty(), "{stderr}");
    let config = config_json(&output.stdout);
    assert_eq!(config["daemon"], false);
    assert!(config.get("packageManager").is_none(), "{config}");
}

#[test]
fn config_rejects_an_unknown_flag_before_dispatch() {
    let dir = tempfile::tempdir().unwrap();
    let output = turbo_command(dir.path())
        .args(["--skip-infer", "config", "--not-a-flag"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert_eq!(
        output.status.code(),
        Some(1),
        "stdout: {stdout}\nstderr: {stderr}"
    );
    assert!(stdout.is_empty(), "{stdout}");
    assert!(
        stderr.contains("unexpected argument '--not-a-flag' found"),
        "{stderr}"
    );
}
