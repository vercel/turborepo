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
    let empty = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    fs::write(
        workspace.path().join("package.json"),
        r#"{"name":"root","packageManager":"npm@10.5.0"}"#,
    )
    .unwrap();
    fs::write(
        workspace.path().join("turbo.json"),
        r#"{"tasks":{"build":{}}}"#,
    )
    .unwrap();

    for (label, dir, extra_env) in [
        ("empty directory", empty.path(), None),
        (
            "workspace with run env",
            workspace.path(),
            Some(("TURBO_LOG_ORDER", "stream")),
        ),
    ] {
        let mut env = vec![
            ("TOKIO_WORKER_THREADS", "0"),
            ("TURBO_LOG_VERBOSITY", "info"),
        ];
        if let Some(pair) = extra_env {
            env.push(pair);
        }
        let output = run_turbo_with_env(dir, &[], &env);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(
            output.status.code(),
            Some(1),
            "{label}: stdout={stdout} stderr={stderr}"
        );
        assert!(stdout.is_empty(), "{label}: unexpected stdout: {stdout}");
        assert_eq!(
            stderr.lines().next().unwrap_or(""),
            "The build system that makes ship happen",
            "{label}: expected help text as first line of stderr, got: {stderr}"
        );
        assert!(
            stderr.contains("Usage: turbo") && stderr.contains("Commands:"),
            "{label}: expected top-level help in stderr, got: {stderr}"
        );
        assert!(
            !stderr.contains("initializing rayon global pool"),
            "{label}: no-args invocation initialized rayon: {stderr}"
        );
        assert!(
            !dir.join(".turbo/cache").exists(),
            "{label}: no-args invocation opened a cache"
        );
    }
}

#[test]
fn test_parser_outcomes_print_to_their_streams_and_exit_early() {
    let tempdir = tempfile::tempdir().unwrap();
    let version = version_txt();
    assert_eq!(version, turborepo_build_info::TurboState::version());
    let mut explicit_run_help = None;
    let mut leading_run_help = None;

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
        (vec!["run", "--help"], 0, Some("Usage:"), false, None, true),
        (
            vec!["-F", "web", "build", "--help"],
            0,
            Some("Usage:"),
            false,
            None,
            true,
        ),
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
        let output = run_turbo_with_env(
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
        if args == ["--version"] {
            assert_eq!(stdout.trim(), version);
        }
        if args == ["run", "--help"] {
            explicit_run_help = Some(stdout.into_owned());
        } else if args == ["-F", "web", "build", "--help"] {
            leading_run_help = Some(stdout.into_owned());
        } else {
            if let Some(expected) = stdout_contains {
                assert!(stdout.contains(expected), "{args:?}: {stdout}");
            }
            if stdout_empty {
                assert!(stdout.is_empty(), "{args:?}: {stdout}");
            }
            assert!(
                !stdout.contains("initializing rayon global pool"),
                "parser-only invocation initialized rayon: {args:?}"
            );
        }
        if let Some(expected) = stderr_contains {
            assert!(stderr.contains(expected), "{args:?}: {stderr}");
        }
        if stderr_empty {
            assert!(stderr.is_empty(), "{args:?}: {stderr}");
        }
        assert!(
            !stderr.contains("initializing rayon global pool"),
            "parser-only invocation initialized rayon: {args:?}"
        );
    }

    let explicit_run_help = explicit_run_help.expect("explicit run --help output");
    let leading_run_help = leading_run_help.expect("leading-flag run --help output");
    assert!(explicit_run_help.contains("Usage:"), "{explicit_run_help}");
    assert!(
        !explicit_run_help.contains("initializing rayon global pool"),
        "{explicit_run_help}"
    );
    assert_eq!(leading_run_help, explicit_run_help);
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
fn test_managed_repository_reports_argument_errors_like_the_normal_cli() {
    let tempdir = tempfile::tempdir().unwrap();
    let dir = tempdir.path();
    fs::write(
        dir.join("package.json"),
        r#"{"name":"root","packageManager":"npm@10.5.0"}"#,
    )
    .unwrap();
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
        stderr.contains("cannot be used with")
            && stderr.contains("--daemon")
            && stderr.contains("--no-daemon")
            && !stderr.contains("managed setup"),
        "{stderr}"
    );
}
