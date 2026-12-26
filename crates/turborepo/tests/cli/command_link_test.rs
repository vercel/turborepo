#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]

use crate::common::{combined_output, mock_turbo_config, turbo_command};

fn run_turbo_with_config(args: &[&str]) -> std::process::Output {
    let tempdir = tempfile::tempdir().unwrap();
    let config_dir = tempfile::tempdir().unwrap();
    mock_turbo_config(config_dir.path());

    let mut cmd = turbo_command(tempdir.path());
    cmd.env("TURBO_CONFIG_DIR_PATH", config_dir.path());
    for arg in args {
        cmd.arg(arg);
    }
    cmd.output().expect("failed to execute turbo")
}

#[test]
fn test_link_test_run() {
    let output = run_turbo_with_config(&["link", "--__test-run"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(0),
        "stdout: {stdout}\nstderr: {stderr}"
    );
    assert!(
        stdout.contains("Link test run successful"),
        "expected link test run success, got: {stdout}"
    );
    assert!(stderr.is_empty(), "unexpected stderr: {stderr}");
}

#[test]
fn test_link_test_run_with_yes() {
    let output = run_turbo_with_config(&["link", "--__test-run", "--yes"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(0),
        "stdout: {stdout}\nstderr: {stderr}"
    );
    assert!(
        stdout.contains("Link test run successful"),
        "expected link test run success, got: {stdout}"
    );
    assert!(stderr.is_empty(), "unexpected stderr: {stderr}");
}

#[test]
fn test_link_test_run_with_team_flag_warns() {
    let output = run_turbo_with_config(&["link", "--__test-run", "--team=my-team"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let combined = combined_output(&output);
    assert_eq!(
        output.status.code(),
        Some(0),
        "stdout: {stdout}\nstderr: {stderr}"
    );
    assert!(
        stderr.contains("team flag does not set the scope for linking"),
        "expected team flag warning on stderr, got: {stderr}"
    );
    assert!(
        stdout.contains("Link test run successful"),
        "expected link test run success, got: {stdout}"
    );
    assert!(combined.contains("Use --scope instead."), "{combined}");
}

#[test]
fn test_link_full_run_writes_team_and_skips_run_options() {
    use serde_json::json;

    let server = httpmock::MockServer::start();
    let user = server.mock(|when, then| {
        when.method(httpmock::Method::GET).path("/v2/user");
        then.status(200).json_body(json!({
            "user": {
                "id": "user_1",
                "username": "user",
                "email": "user@example.com",
                "name": "User"
            }
        }));
    });
    let teams = server.mock(|when, then| {
        when.method(httpmock::Method::GET).path("/v2/teams");
        then.status(200).json_body(json!({
            "teams": [{
                "id": "team_123",
                "slug": "my-team",
                "name": "My Team",
                "createdAt": 0,
                "created": "2024-01-01T00:00:00Z",
                "membership": {"role": "OWNER"}
            }]
        }));
    });
    let status = server.mock(|when, then| {
        when.method(httpmock::Method::GET)
            .path("/v8/artifacts/status");
        then.status(200).json_body(json!({
            "status": "enabled",
            "readOnly": false
        }));
    });

    let repo = tempfile::tempdir().unwrap();
    std::fs::write(
        repo.path().join("package.json"),
        r#"{"name":"root","packageManager":"npm@10.5.0"}"#,
    )
    .unwrap();
    std::fs::write(repo.path().join("turbo.json"), r#"{"tasks":{}}"#).unwrap();
    std::fs::write(
        repo.path().join("package-lock.json"),
        r#"{"name":"root","lockfileVersion":3,"packages":{"":{"name":"root"}}}"#,
    )
    .unwrap();

    let config_dir = tempfile::tempdir().unwrap();
    let mut cmd = turbo_command(repo.path());
    cmd.env("TURBO_CONFIG_DIR_PATH", config_dir.path())
        .env("TURBO_TOKEN", "token")
        .env("TURBO_API", server.base_url())
        .env("TURBO_CONCURRENCY", "invalid")
        .args([
            "--skip-infer",
            "link",
            "--yes",
            "--scope",
            "my-team",
            "--no-gitignore",
        ]);
    let output = cmd.output().expect("failed to execute turbo");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert_eq!(
        output.status.code(),
        Some(0),
        "stdout: {stdout}\nstderr: {stderr}"
    );
    assert!(
        stdout.contains("Turborepo CLI authorized for My Team"),
        "{stdout}"
    );
    assert!(stdout.contains(">>> Success!"), "{stdout}");
    assert!(stderr.is_empty(), "unexpected stderr: {stderr}");
    assert!(!repo.path().join(".gitignore").exists());
    let config = std::fs::read_to_string(repo.path().join(".turbo/config.json"))
        .expect("expected linked config");
    assert!(config.contains("team_123"), "{config}");
    user.assert();
    teams.assert();
    status.assert();
}

#[test]
fn test_link_reports_missing_token_without_validating_run_options() {
    let repo = tempfile::tempdir().unwrap();
    std::fs::write(
        repo.path().join("package.json"),
        r#"{"name":"root","packageManager":"npm@10.5.0"}"#,
    )
    .unwrap();
    std::fs::write(repo.path().join("turbo.json"), r#"{"tasks":{}}"#).unwrap();
    let config_dir = tempfile::tempdir().unwrap();

    let mut cmd = turbo_command(repo.path());
    cmd.env("TURBO_CONFIG_DIR_PATH", config_dir.path())
        .env("VERCEL_CONFIG_DIR_PATH", config_dir.path())
        .env("TURBO_CONCURRENCY", "invalid")
        .args([
            "--skip-infer",
            "link",
            "--yes",
            "--scope",
            "my-team",
            "--no-gitignore",
        ]);
    let output = cmd.output().expect("failed to execute turbo");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert_eq!(
        output.status.code(),
        Some(1),
        "stdout: {stdout}\nstderr: {stderr}"
    );
    assert!(stdout.is_empty(), "unexpected stdout: {stdout}");
    assert!(
        stderr.contains("User not found. Please login to Turborepo first"),
        "expected missing token diagnostic, got: {stderr}"
    );
    assert!(
        !stderr.contains("Invalid value for"),
        "link should not validate run options: {stderr}"
    );
}
