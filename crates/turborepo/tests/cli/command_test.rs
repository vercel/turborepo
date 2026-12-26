#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]

use std::fs;

use crate::common::{run_turbo, run_turbo_with_env, setup, turbo_output_filters};

fn version_txt() -> String {
    let path = crate::common::manifest_dir().join("../../version.txt");
    let contents = fs::read_to_string(&path).expect("failed to read version.txt");
    contents
        .lines()
        .next()
        .expect("version.txt is empty")
        .to_string()
}

#[test]
fn test_no_args_prints_help() {
    let tempdir = tempfile::tempdir().unwrap();
    let output = run_turbo(tempdir.path(), &[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success());
    // `arg_required_else_help` prints help to stderr (clap parity).
    assert!(
        stderr.contains("The build system that makes ship happen")
            && stderr.contains("Usage: turbo")
            && stderr.contains("Commands:"),
        "expected top-level help in stderr, got: {stderr}"
    );
}

#[test]
fn test_version_flag_matches_version_txt() {
    let tempdir = tempfile::tempdir().unwrap();
    let output = run_turbo(tempdir.path(), &["--version"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let version = stdout.trim();
    assert_eq!(version, version_txt());
    assert_eq!(version, turborepo_build_info::TurboState::version());
}

#[test]
fn test_parser_exits_before_starting_worker_pools() {
    let tempdir = tempfile::tempdir().unwrap();
    // Tokio rejects zero workers when constructing a runtime. Parser-only
    // invocations must still succeed (or report their own argument error).
    for (args, code, expected) in [
        (vec!["--version"], 0, version_txt()),
        (vec!["--help"], 0, "Usage: turbo".to_string()),
        (vec!["run", "--help"], 0, "Usage:".to_string()),
        (vec!["--bad-flag"], 1, "--bad-flag".to_string()),
    ] {
        let output = crate::common::run_turbo_with_env(
            tempdir.path(),
            &args,
            &[
                ("TOKIO_WORKER_THREADS", "0"),
                ("TURBO_LOG_VERBOSITY", "info"),
            ],
        );
        let combined = crate::common::combined_output(&output);
        assert_eq!(output.status.code(), Some(code), "{args:?}: {combined}");
        assert!(combined.contains(&expected), "{args:?}: {combined}");
        assert!(
            !combined.contains("initializing rayon global pool"),
            "parser-only invocation initialized rayon: {combined}"
        );
    }
}

#[test]
fn test_parser_outcomes_print_to_their_streams_and_exit_early() {
    let tempdir = tempfile::tempdir().unwrap();
    let version = version_txt();
    for (args, code, stdout_contains, stdout_empty, stderr_contains, stderr_empty) in [
        (
            vec!["--version"],
            0,
            Some(version.as_str()),
            false,
            None,
            true,
        ),
        (vec!["--help"], 0, Some("Usage: turbo"), false, None, true),
        (
            vec!["--bad-flag"],
            1,
            None,
            true,
            Some("unexpected argument '--bad-flag' found"),
            false,
        ),
        (
            vec!["--concurrency=1", "--concurrency=2", "run", "build"],
            1,
            None,
            true,
            Some("cannot be used multiple times"),
            false,
        ),
    ] {
        let output = crate::common::run_turbo_with_env(
            tempdir.path(),
            &args,
            &[
                ("TOKIO_WORKER_THREADS", "0"),
                ("TURBO_LOG_VERBOSITY", "info"),
            ],
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(
            output.status.code(),
            Some(code),
            "{args:?}: stdout={stdout} stderr={stderr}"
        );
        if let Some(expected) = stdout_contains {
            assert!(stdout.contains(expected), "{args:?}: {stdout}");
        }
        if stdout_empty {
            assert!(stdout.is_empty(), "{args:?}: {stdout}");
        }
        if let Some(expected) = stderr_contains {
            assert!(stderr.contains(expected), "{args:?}: {stderr}");
        }
        if stderr_empty {
            assert!(stderr.is_empty(), "{args:?}: {stderr}");
        }
        assert!(
            !stdout.contains("initializing rayon global pool")
                && !stderr.contains("initializing rayon global pool"),
            "parser-only invocation initialized rayon: {args:?}"
        );
    }
}

#[test]
fn test_leading_run_flags_execute_task() {
    let tempdir = tempfile::tempdir().unwrap();
    setup::setup_integration_test(tempdir.path(), "basic_monorepo", "npm@10.5.0", false).unwrap();
    let output = run_turbo(
        tempdir.path(),
        &[
            "-F",
            "my-app",
            "build",
            "--env-mode",
            "loose",
            "--output-logs=errors-only",
            "--log-order=stream",
        ],
    );
    let combined = crate::common::combined_output(&output);
    assert_eq!(output.status.code(), Some(0), "{combined}");
    assert!(combined.contains("1 successful, 1 total"), "{combined}");
}

#[test]
fn test_leading_run_flags_help() {
    let tempdir = tempfile::tempdir().unwrap();
    let explicit = run_turbo(tempdir.path(), &["run", "--help"]);
    assert!(explicit.status.success());
    for args in [
        vec!["-F", "web", "build", "--help"],
        vec!["--filter=web", "build", "--help"],
        vec!["--filter=web", "--help"],
        vec!["--single-package", "-F", "web", "build", "--help"],
    ] {
        let output = run_turbo(tempdir.path(), &args);
        assert_eq!(
            output.status.code(),
            Some(0),
            "{args:?}: {}",
            crate::common::combined_output(&output)
        );
        assert_eq!(output.stdout, explicit.stdout, "{args:?}");
    }
}

#[test]
fn test_short_v_flag_errors() {
    let tempdir = tempfile::tempdir().unwrap();
    let output = run_turbo(tempdir.path(), &["-v"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success());
    assert!(
        stderr.contains("No command specified"),
        "expected 'No command specified' in stderr, got: {stderr}"
    );
}

#[test]
fn test_login_test_run() {
    let tempdir = tempfile::tempdir().unwrap();
    let output = run_turbo(tempdir.path(), &["login", "--__test-run"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success());
    assert!(
        stdout.contains("Login test run successful"),
        "expected 'Login test run successful' in stdout, got: {stdout}"
    );
}

#[test]
fn test_run_triggers_return_before_configuration_resolution() {
    let tempdir = tempfile::tempdir().unwrap();
    fs::write(tempdir.path().join("turbo.json"), "{").unwrap();
    for (command, expected) in [
        ("login", "Login test run successful"),
        ("link", "Link test run successful"),
        ("unlink", "Unlink test run successful"),
    ] {
        let output = run_turbo_with_env(
            tempdir.path(),
            &[command, "--skip-infer"],
            &[("TURBO_TEST_RUN", "1")],
        );
        assert_eq!(
            output.status.code(),
            Some(0),
            "{command}: {}",
            crate::common::combined_output(&output)
        );
        assert_eq!(
            String::from_utf8_lossy(&output.stdout).trim(),
            expected,
            "{command}"
        );
        assert!(
            output.stderr.is_empty(),
            "{command} returns before configuration errors: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[test]
fn test_login_test_run_from_the_environment() {
    let tempdir = tempfile::tempdir().unwrap();
    let output = run_turbo_with_env(tempdir.path(), &["login"], &[("TURBO_TEST_RUN", "1")]);
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        crate::common::combined_output(&output)
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        "Login test run successful"
    );
    assert!(
        output.stderr.is_empty(),
        "the trigger returns before any setup output: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn test_test_run_trigger_renamed() {
    let tempdir = tempfile::tempdir().unwrap();
    let renamed = run_turbo_with_env(tempdir.path(), &["unlink"], &[("TURBO_TEST_RUN", "1")]);
    assert_eq!(
        renamed.status.code(),
        Some(0),
        "{}",
        crate::common::combined_output(&renamed)
    );
    assert_eq!(
        String::from_utf8_lossy(&renamed.stdout).trim(),
        "Unlink test run successful"
    );

    let old_name = run_turbo_with_env(tempdir.path(), &["unlink"], &[("TEST_RUN", "1")]);
    assert_eq!(
        old_name.status.code(),
        Some(0),
        "{}",
        crate::common::combined_output(&old_name)
    );
    let stdout = String::from_utf8_lossy(&old_name.stdout);
    assert!(
        stdout.contains("No Remote Caching config found"),
        "the bare TEST_RUN name no longer skips the command: {stdout}"
    );
    assert!(!stdout.contains("test run successful"), "{stdout}");
}

#[test]
fn test_test_run_from_the_environment_refuses_setup() {
    let tempdir = tempfile::tempdir().unwrap();
    fs::write(
        tempdir.path().join("turbo.json"),
        r#"{"futureFlags":{"experimentalSetup":true}}"#,
    )
    .unwrap();
    let output = run_turbo_with_env(
        tempdir.path(),
        &["setup", "--plan"],
        &[("TURBO_TEST_RUN", "1")],
    );
    assert_eq!(
        output.status.code(),
        Some(1),
        "{}",
        crate::common::combined_output(&output)
    );
    assert!(
        output.stdout.is_empty(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("this setup mode is not implemented"),
        "{stderr}"
    );
}

/// Runs `turbo login --sso-team my-team` with a stored token, in a repository
/// whose `turbo.json` points at a self-hosted Remote Cache that accepts that
/// token for `my-team`, and returns what it printed. `remote_cache` holds any
/// further `remoteCache` fields.
fn self_hosted_sso_login(remote_cache: &str) -> String {
    let server = httpmock::MockServer::start();
    server.mock(|when, then| {
        when.path("/v5/user/tokens/current");
        then.status(200)
            .json_body(serde_json::json!({"token": {"scopes": [], "activeAt": 0}}));
    });
    server.mock(|when, then| {
        when.path("/v2/user");
        then.status(200).json_body(serde_json::json!({
            "user": {"id": "id", "username": "username", "email": "user@example.com"}
        }));
    });
    server.mock(|when, then| {
        when.path("/v2/teams/my-team");
        then.status(200).json_body(serde_json::json!({
            "id": "team_123",
            "slug": "my-team",
            "name": "My Team",
            "createdAt": 0,
            "created": "2024-01-01T00:00:00Z",
            "membership": {"role": "MEMBER"}
        }));
    });

    // `loginUrl` is what makes this a self-hosted login. Setting it in
    // `turbo.json` also means a rejected token ends in an error: a login URL
    // from there is never opened in a browser.
    let url = server.base_url();
    let repo = tempfile::tempdir().unwrap();
    fs::write(
        repo.path().join("turbo.json"),
        format!(r#"{{"remoteCache": {{"apiUrl": "{url}", "loginUrl": "{url}"{remote_cache}}}}}"#),
    )
    .unwrap();
    fs::write(repo.path().join("package.json"), "{}").unwrap();
    let config_dir = tempfile::tempdir().unwrap();
    crate::common::mock_turbo_config(config_dir.path());

    let output = crate::common::turbo_command(repo.path())
        .env("TURBO_CONFIG_DIR_PATH", config_dir.path())
        .args(["login", "--sso-team", "my-team"])
        .output()
        .expect("failed to execute turbo");
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(
        output.status.success(),
        "expected login to reuse the stored token, got: {stdout}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    stdout
}

#[test]
fn test_self_hosted_sso_login_reports_a_configured_team_as_connected() {
    let connected = self_hosted_sso_login(r#", "teamSlug": "my-team""#);
    assert!(connected.contains("already connected"), "{connected}");
    assert!(!connected.contains("remoteCache.teamSlug"), "{connected}");

    let unconfigured = self_hosted_sso_login("");
    assert!(
        unconfigured.contains("remoteCache.teamSlug"),
        "{unconfigured}"
    );
    assert!(
        !unconfigured.contains("already connected"),
        "{unconfigured}"
    );
}

#[test]
fn test_login_reports_configuration_error() {
    let tempdir = tempfile::tempdir().unwrap();
    fs::write(
        tempdir.path().join("package.json"),
        r#"{"name":"root","packageManager":"npm@10.5.0"}"#,
    )
    .unwrap();
    fs::write(tempdir.path().join("turbo.json"), "{").unwrap();
    let output = run_turbo(tempdir.path(), &["login", "--sso-team", "my-team"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(1),
        "stdout: {stdout}\nstderr: {stderr}"
    );
    assert!(stdout.is_empty(), "unexpected stdout: {stdout}");
    assert!(
        stderr.contains("Unable to read repository configuration"),
        "{stderr}"
    );
    assert!(stderr.contains("invalid JSON"), "{stderr}");
}

#[test]
fn test_unlink_succeeds_without_remote_cache_config() {
    let tempdir = tempfile::tempdir().unwrap();
    let output = run_turbo(tempdir.path(), &["unlink"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(0),
        "stdout: {stdout}\nstderr: {stderr}"
    );
    assert!(
        stdout.contains("No Remote Caching config found"),
        "{stdout}"
    );
    assert!(stderr.is_empty(), "unexpected stderr: {stderr}");
}

#[test]
fn test_unlink_reports_configuration_error() {
    let tempdir = tempfile::tempdir().unwrap();
    fs::write(
        tempdir.path().join("package.json"),
        r#"{"name":"root","packageManager":"npm@10.5.0"}"#,
    )
    .unwrap();
    fs::write(tempdir.path().join("turbo.json"), "{").unwrap();
    let output = run_turbo(tempdir.path(), &["unlink"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(1),
        "stdout: {stdout}\nstderr: {stderr}"
    );
    assert!(stdout.is_empty(), "unexpected stdout: {stdout}");
    assert!(
        stderr.contains("Unable to read repository configuration"),
        "{stderr}"
    );
    assert!(stderr.contains("invalid JSON"), "{stderr}");
}

#[test]
fn test_unlink_test_run() {
    let tempdir = tempfile::tempdir().unwrap();
    let output = run_turbo(tempdir.path(), &["unlink", "--__test-run"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success());
    assert!(
        stdout.contains("Unlink test run successful"),
        "expected 'Unlink test run successful' in stdout, got: {stdout}"
    );
}

#[test]
fn test_bad_flag_top_level() {
    let tempdir = tempfile::tempdir().unwrap();
    let output = run_turbo(tempdir.path(), &["--bad-flag"]);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    insta::with_settings!({ filters => turbo_output_filters() }, {
        insta::assert_snapshot!("bad_flag_top_level", stderr.to_string());
    });
}

#[test]
fn test_bad_flag_implied_run() {
    let tempdir = tempfile::tempdir().unwrap();
    let output = run_turbo(tempdir.path(), &["build", "--bad-flag"]);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    insta::with_settings!({ filters => turbo_output_filters() }, {
        insta::assert_snapshot!("bad_flag_implied_run", stderr.to_string());
    });
}

#[test]
fn test_conflicting_daemon_flags() {
    let tempdir = tempfile::tempdir().unwrap();
    setup::setup_integration_test(tempdir.path(), "basic_monorepo", "npm@10.5.0", false).unwrap();
    let output = run_turbo(tempdir.path(), &["run", "build", "--daemon", "--no-daemon"]);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("cannot be used with")
            && stderr.contains("--daemon")
            && stderr.contains("--no-daemon"),
        "expected conflict error in stderr, got: {stderr}"
    );
}

#[test]
fn test_managed_repository_reports_argument_errors_like_the_normal_cli() {
    let tempdir = tempfile::tempdir().unwrap();
    let dir = tempdir.path();
    setup::setup_integration_test(dir, "basic_monorepo", "npm@10.5.0", false).unwrap();
    fs::write(
        dir.join("turbo.json"),
        r#"{"futureFlags":{"experimentalSetup":true},"tasks":{"build":{}}}"#,
    )
    .unwrap();
    fs::write(dir.join("turbo.lock"), "{}").unwrap();
    let output = run_turbo(dir, &["run", "build", "--daemon", "--no-daemon"]);
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("cannot be used with") && !stderr.contains("managed setup"),
        "{stderr}"
    );
}
