#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]

use std::{fs, net::TcpListener, path::Path};

use serde_json::Value;

use crate::common::turbo_command;

fn setup_microfrontends_repo(dir: &Path) {
    fs::create_dir_all(dir.join("apps/web")).unwrap();
    fs::write(
        dir.join("package.json"),
        r#"{"name":"root","packageManager":"npm@10.5.0","workspaces":["apps/*"]}"#,
    )
    .unwrap();
    fs::write(
        dir.join("package-lock.json"),
        r#"{"name":"root","lockfileVersion":3,"packages":{"":{"name":"root","workspaces":["apps/*"]},"apps/web":{"name":"web"},"node_modules/web":{"resolved":"apps/web","link":true}}}"#,
    )
    .unwrap();
    fs::write(
        dir.join("turbo.json"),
        r#"{"$schema":"https://turbo.build/schema.json"}"#,
    )
    .unwrap();
    fs::write(dir.join("apps/web/package.json"), r#"{"name":"web"}"#).unwrap();
    fs::write(
        dir.join("apps/web/microfrontends.json"),
        r#"{"version":"1","applications":{"web":{"development":{"local":3001}}}}"#,
    )
    .unwrap();
}

fn run_get_mfe_port(app_dir: &Path, env: &[(&str, &str)]) -> std::process::Output {
    let app_dir = app_dir.canonicalize().expect("canonical app directory");
    let mut command = turbo_command(&app_dir);
    command.args(["--skip-infer", "--cwd", "../..", "get-mfe-port"]);
    for (key, value) in env {
        command.env(key, value);
    }
    command.output().expect("run turbo get-mfe-port")
}

#[test]
fn test_get_mfe_port_prints_the_configured_port() {
    let tempdir = tempfile::tempdir().unwrap();
    setup_microfrontends_repo(tempdir.path());
    let output = run_get_mfe_port(&tempdir.path().join("apps/web"), &[]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert_eq!(
        output.status.code(),
        Some(0),
        "stdout: {stdout}\nstderr: {stderr}"
    );
    assert_eq!(stdout, "3001\n");
    assert!(stderr.is_empty(), "unexpected stderr: {stderr}");
}

#[test]
fn test_get_mfe_port_reports_missing_microfrontends_configuration() {
    let tempdir = tempfile::tempdir().unwrap();
    setup_microfrontends_repo(tempdir.path());
    fs::remove_file(tempdir.path().join("apps/web/microfrontends.json")).unwrap();

    let output = run_get_mfe_port(&tempdir.path().join("apps/web"), &[]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert_eq!(
        output.status.code(),
        Some(1),
        "stdout: {stdout}\nstderr: {stderr}"
    );
    assert!(stdout.is_empty(), "unexpected stdout: {stdout}");
    assert!(
        stderr.contains("No microfrontends configuration found"),
        "expected missing configuration error, got: {stderr}"
    );
}

#[test]
fn test_get_mfe_port_returns_before_running_on_invalid_concurrency() {
    let tempdir = tempfile::tempdir().unwrap();
    setup_microfrontends_repo(tempdir.path());
    fs::remove_file(tempdir.path().join("apps/web/microfrontends.json")).unwrap();

    let output = run_get_mfe_port(
        &tempdir.path().join("apps/web"),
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
    assert!(
        stderr.contains("Invalid value for"),
        "expected run option error, got: {stderr}"
    );
    assert!(
        !stderr.contains("No microfrontends configuration found"),
        "command ran after context failed: {stderr}"
    );
}

/// Variables that would let `maintain_agent_guidance` write a file into the
/// fixture repository before the command runs.
const AGENT_ENV: &[&str] = &[
    "AI_AGENT",
    "CURSOR_TRACE_ID",
    "CURSOR_AGENT",
    "GEMINI_CLI",
    "CODEX_SANDBOX",
    "AUGMENT_AGENT",
    "OPENCODE_CLIENT",
    "OPENCODE",
    "CLAUDECODE",
    "CLAUDE_CODE",
    "REPL_ID",
];

struct TelemetryRun {
    status: Option<i32>,
    stdout: String,
    stderr: String,
    events: Vec<Value>,
}

fn run_with_telemetry(app_dir: &Path, args: &[&str], env: &[(&str, &str)]) -> TelemetryRun {
    let config = tempfile::tempdir().expect("create telemetry config directory");
    let proxy = TcpListener::bind("127.0.0.1:0").expect("bind telemetry proxy");
    proxy.set_nonblocking(true).expect("nonblocking proxy");
    let proxy_url = format!("http://{}", proxy.local_addr().expect("proxy address"));
    let app_dir = app_dir.canonicalize().expect("canonical app directory");
    let mut command = turbo_command(&app_dir);
    command
        .env("HOME", config.path())
        .env("XDG_CONFIG_HOME", config.path())
        .env("TURBO_CONFIG_DIR_PATH", config.path())
        .env("VERCEL_CONFIG_DIR_PATH", config.path())
        .env("DO_NOT_TRACK", "0")
        .env("TURBO_TELEMETRY_DEBUG", "1")
        .env("HTTP_PROXY", &proxy_url)
        .env("HTTPS_PROXY", &proxy_url)
        .env("ALL_PROXY", &proxy_url)
        .env("NO_PROXY", "")
        .args(args);
    for variable in AGENT_ENV {
        command.env_remove(variable);
    }
    for (key, value) in env {
        command.env(key, value);
    }
    let output = command.output().expect("run turbo");
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    let events = telemetry_events(&stdout);
    TelemetryRun {
        status: output.status.code(),
        stdout,
        stderr,
        events,
    }
}

fn telemetry_events(stdout: &str) -> Vec<Value> {
    stdout
        .split("[telemetry event]")
        .skip(1)
        .map(|chunk| {
            serde_json::Deserializer::from_str(chunk.trim_start())
                .into_iter::<Value>()
                .next()
                .expect("telemetry event")
                .expect("telemetry event JSON")
        })
        .collect()
}

fn root_event_count(run: &TelemetryRun, key: &str, value: &str) -> usize {
    run.events
        .iter()
        .filter(|event| {
            event.get("generic").is_some_and(|body| {
                body.get("key").and_then(Value::as_str) == Some(key)
                    && body.get("value").and_then(Value::as_str) == Some(value)
                    && body.get("parent_id").is_none_or(Value::is_null)
            })
        })
        .count()
}

fn has_command_call(run: &TelemetryRun, command: &str) -> bool {
    run.events.iter().any(|event| {
        let Some(body) = event.get("command") else {
            return false;
        };
        body.get("command").and_then(Value::as_str) == Some(command)
            && body.get("key").and_then(Value::as_str) == Some("command")
            && body.get("value").and_then(Value::as_str) == Some("called")
    })
}

fn command_stdout(stdout: &str) -> &str {
    stdout.split("[telemetry event]").next().unwrap_or_default()
}

#[test]
fn telemetry_closes_after_get_mfe_port_succeeds() {
    let tempdir = tempfile::tempdir().unwrap();
    setup_microfrontends_repo(tempdir.path());
    let run = run_with_telemetry(
        &tempdir.path().join("apps/web"),
        &["--skip-infer", "--cwd", "../..", "get-mfe-port"],
        &[],
    );

    assert_eq!(run.status, Some(0), "{}", run.stderr);
    assert_eq!(
        command_stdout(&run.stdout).trim_end(),
        "3001",
        "{}",
        run.stdout
    );
    assert!(run.stderr.is_empty(), "{}", run.stderr);
    assert_eq!(
        root_event_count(&run, "execution", "started"),
        1,
        "{}",
        run.stdout
    );
    assert_eq!(
        root_event_count(&run, "execution", "ended"),
        1,
        "{}",
        run.stdout
    );
    assert!(has_command_call(&run, "get-mfe-port"), "{}", run.stdout);
}

#[test]
fn telemetry_closes_when_get_mfe_port_returns_before_running() {
    let tempdir = tempfile::tempdir().unwrap();
    setup_microfrontends_repo(tempdir.path());
    let run = run_with_telemetry(
        &tempdir.path().join("apps/web"),
        &["--skip-infer", "--cwd", "../..", "get-mfe-port"],
        &[("TURBO_CONCURRENCY", "invalid")],
    );

    assert_eq!(run.status, Some(1), "{}", run.stdout);
    let output = command_stdout(&run.stdout);
    assert!(
        output.trim().is_empty(),
        "port printed after context failed: {output}"
    );
    assert!(
        run.stderr.contains("Invalid value for"),
        "expected run option error, got: {}",
        run.stderr
    );
    assert_eq!(
        root_event_count(&run, "execution", "started"),
        1,
        "{}",
        run.stdout
    );
    assert_eq!(
        root_event_count(&run, "execution", "ended"),
        1,
        "{}",
        run.stdout
    );
    assert!(has_command_call(&run, "get-mfe-port"), "{}", run.stdout);
}
