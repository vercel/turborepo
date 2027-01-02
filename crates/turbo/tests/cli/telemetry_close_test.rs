#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]

use std::{fs, net::TcpListener, path::Path};

use serde_json::Value;

#[cfg(all(
    feature = "rustls-tls",
    not(feature = "native-tls"),
    any(target_os = "linux", target_os = "macos")
))]
use crate::common::docs_upstream::{CA_PATH, DocsUpstream};
use crate::common::{setup, turbo_command};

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

fn run_with_telemetry(repo: &Path, args: &[&str], env: &[(&str, &str)]) -> TelemetryRun {
    let proxy = TcpListener::bind("127.0.0.1:0").expect("bind telemetry proxy");
    proxy.set_nonblocking(true).expect("nonblocking proxy");
    let proxy_url = format!("http://{}", proxy.local_addr().expect("proxy address"));
    run_with_telemetry_proxy(repo, args, env, &proxy_url)
}

fn run_with_telemetry_proxy(
    repo: &Path,
    args: &[&str],
    env: &[(&str, &str)],
    proxy_url: &str,
) -> TelemetryRun {
    let config = tempfile::tempdir().expect("create telemetry config directory");
    let mut command = turbo_command(repo);
    command
        .env("HOME", config.path())
        .env("XDG_CONFIG_HOME", config.path())
        .env("TURBO_CONFIG_DIR_PATH", config.path())
        .env("VERCEL_CONFIG_DIR_PATH", config.path())
        .env("DO_NOT_TRACK", "0")
        .env("TURBO_TELEMETRY_DEBUG", "1")
        .env("HTTP_PROXY", proxy_url)
        .env("HTTPS_PROXY", proxy_url)
        .env("ALL_PROXY", proxy_url)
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

fn command_event_count(run: &TelemetryRun, command: &str, key: &str, value: &str) -> usize {
    run.events
        .iter()
        .filter(|event| {
            event.get("command").is_some_and(|body| {
                body.get("command").and_then(Value::as_str) == Some(command)
                    && body.get("key").and_then(Value::as_str) == Some(key)
                    && body.get("value").and_then(Value::as_str) == Some(value)
            })
        })
        .count()
}

#[cfg(unix)]
fn command_event<'a>(
    run: &'a TelemetryRun,
    command: &str,
    key: &str,
    value: &str,
) -> Option<&'a Value> {
    run.events.iter().find(|event| {
        event.get("command").is_some_and(|body| {
            body.get("command").and_then(Value::as_str) == Some(command)
                && body.get("key").and_then(Value::as_str) == Some(key)
                && body.get("value").and_then(Value::as_str) == Some(value)
        })
    })
}

fn assert_single_execution_telemetry(run: &TelemetryRun, command: &str) {
    assert_eq!(
        root_event_count(run, "execution", "started"),
        1,
        "{}",
        run.stdout
    );
    assert_eq!(
        root_event_count(run, "execution", "ended"),
        1,
        "{}",
        run.stdout
    );
    assert_eq!(
        command_event_count(run, command, "command", "called"),
        1,
        "{}",
        run.stdout
    );
}

fn write_run_workspace(dir: &Path) {
    fs::write(
        dir.join("package.json"),
        r#"{"name":"root","packageManager":"npm@10.5.0","workspaces":["packages/*"],"scripts":{"build":"echo ok"}}"#,
    )
    .unwrap();
    fs::write(
        dir.join("package-lock.json"),
        r#"{"name":"root","lockfileVersion":3,"packages":{"":{"name":"root","workspaces":["packages/*"]},"packages/web":{"name":"web"},"node_modules/web":{"resolved":"packages/web","link":true}}}"#,
    )
    .unwrap();
    fs::write(dir.join("turbo.json"), r#"{"tasks":{"build":{}}}"#).unwrap();
    fs::create_dir_all(dir.join("packages/web")).unwrap();
    fs::write(
        dir.join("packages/web/package.json"),
        r#"{"name":"web","version":"1.0.0","scripts":{"build":"echo ok"}}"#,
    )
    .unwrap();
    setup::setup_git(dir).unwrap();
}

#[test]
fn telemetry_closes_after_a_successful_command() {
    let dir = tempfile::tempdir().unwrap();
    let run = run_with_telemetry(dir.path(), &["bin"], &[]);

    assert_eq!(run.status, Some(0), "{}", run.stderr);
    let first_line = run.stdout.lines().next().unwrap_or_default();
    assert!(
        first_line.ends_with(&format!("turbo{}", std::env::consts::EXE_SUFFIX)),
        "expected the turbo binary path first, got: {}",
        run.stdout
    );
    assert!(run.stderr.is_empty(), "{}", run.stderr);
    assert_single_execution_telemetry(&run, "bin");
}

#[cfg(all(
    feature = "rustls-tls",
    not(feature = "native-tls"),
    any(target_os = "linux", target_os = "macos")
))]
#[test]
fn telemetry_closes_after_docs_succeeds() {
    let upstream = DocsUpstream::new(
        r#"[{"content":"Configuration","url":"/reference/configuration","type":"page"}]"#,
    );
    let dir = tempfile::tempdir().unwrap();
    let run = run_with_telemetry_proxy(
        dir.path(),
        &[
            "--skip-infer",
            "docs",
            "configuration",
            "--docs-version",
            "2.7.5",
        ],
        &[("SSL_CERT_FILE", CA_PATH)],
        upstream.proxy(),
    );

    assert_eq!(run.status, Some(0), "{}", run.stderr);
    assert!(
        run.stdout.contains("Found 1 result for 'configuration':"),
        "{}",
        run.stdout
    );
    assert!(run.stderr.is_empty(), "{}", run.stderr);
    assert_eq!(upstream.requests(), 1);
    let paths = upstream.paths();
    assert_eq!(paths.len(), 1, "{paths:?}");
    assert!(
        paths[0].starts_with("/api/search?") && paths[0].contains("query=configuration"),
        "{paths:?}"
    );
    assert_single_execution_telemetry(&run, "docs");
}

#[test]
fn telemetry_closes_after_run_succeeds() {
    let dir = tempfile::tempdir().unwrap();
    write_run_workspace(dir.path());
    let run = run_with_telemetry(
        dir.path(),
        &["--skip-infer", "run", "build", "--output-logs=none"],
        &[],
    );

    assert_eq!(run.status, Some(0), "{}", run.stderr);
    assert!(
        run.stdout.contains("1 successful, 1 total"),
        "{}",
        run.stdout
    );
    assert!(run.stderr.is_empty(), "{}", run.stderr);
    assert_single_execution_telemetry(&run, "run");
    assert_eq!(
        command_event_count(&run, "run", "ui", "stream"),
        1,
        "{}",
        run.stdout
    );
}

#[cfg(unix)]
fn write_generate_npx(dir: &Path) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;

    let bin = dir.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let npx = bin.join("npx");
    fs::write(&npx, "#!/bin/sh\nprintf 'generator stdout\\n'\nexit 0\n").unwrap();
    fs::set_permissions(&npx, fs::Permissions::from_mode(0o755)).unwrap();
    bin
}

#[cfg(unix)]
#[test]
fn telemetry_closes_after_generate_succeeds() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("package.json"),
        r#"{"name":"root","packageManager":"npm@10.5.0"}"#,
    )
    .unwrap();
    let bin = write_generate_npx(dir.path());
    let path = setup::prepend_to_path(&bin);
    let run = run_with_telemetry(
        dir.path(),
        &["--skip-infer", "generate", "--tag", "1.2.3"],
        &[("PATH", &path)],
    );

    assert_eq!(run.status, Some(0), "{}", run.stderr);
    assert!(run.stdout.contains("generator stdout"), "{}", run.stdout);
    assert!(run.stderr.is_empty(), "{}", run.stderr);
    assert_single_execution_telemetry(&run, "generate");
    let call = command_event(&run, "generate", "command", "called").expect("command call");
    let tag = command_event(&run, "generate", "tag", "1.2.3").expect("generator tag");
    let option = command_event(&run, "generate", "option", "run").expect("generator option");
    assert_eq!(tag["command"]["parent_id"], call["command"]["id"]);
    assert_eq!(option["command"]["parent_id"], call["command"]["id"]);
}

#[test]
fn telemetry_closes_after_a_failed_command() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("turbo.json"), "{}").unwrap();
    let run = run_with_telemetry(dir.path(), &["boundaries"], &[]);

    assert_eq!(
        run.status,
        Some(1),
        "stdout: {}\nstderr: {}",
        run.stdout,
        run.stderr
    );
    assert!(
        run.stderr.contains("Unable to read package.json"),
        "expected the package discovery diagnostic on stderr, got: {}",
        run.stderr
    );
    assert!(
        !run.stdout.contains("Unable to read package.json"),
        "errors stay on stderr, got: {}",
        run.stdout
    );
    assert_single_execution_telemetry(&run, "boundaries");
}

#[test]
fn telemetry_closes_when_config_context_fails() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("package.json"),
        r#"{"name":"root","private":true,"packageManager":"pnpm@12.0.0"}"#,
    )
    .unwrap();
    fs::write(dir.path().join("turbo.json"), "{").unwrap();
    let run = run_with_telemetry(dir.path(), &["--skip-infer", "info"], &[]);

    assert_eq!(
        run.status,
        Some(1),
        "stdout: {}\nstderr: {}",
        run.stdout,
        run.stderr
    );
    assert!(
        run.stderr.contains("turbo_json_parse_error"),
        "{}",
        run.stderr
    );
    assert!(!run.stdout.contains("CLI:"), "{}", run.stdout);
    assert_single_execution_telemetry(&run, "info");
    assert_eq!(
        command_event_count(&run, "info", "ui", "stream"),
        0,
        "ui mode recorded after context failed: {}",
        run.stdout
    );
}

#[test]
fn telemetry_closes_when_run_context_fails() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("package.json"),
        r#"{"name":"root","packageManager":"npm@10.5.0"}"#,
    )
    .unwrap();
    fs::write(dir.path().join("turbo.json"), r#"{"tasks":{}}"#).unwrap();
    let run = run_with_telemetry(
        dir.path(),
        &["--skip-infer", "run", "build"],
        &[("TURBO_CONCURRENCY", "invalid")],
    );

    assert_eq!(
        run.status,
        Some(1),
        "stdout: {}\nstderr: {}",
        run.stdout,
        run.stderr
    );
    assert!(
        run.stderr.contains("Invalid value for"),
        "expected run option error, got: {}",
        run.stderr
    );
    assert!(
        !run.stdout.contains("Packages in scope"),
        "command ran after context failed: {}",
        run.stdout
    );
    assert_single_execution_telemetry(&run, "run");
    assert_eq!(
        command_event_count(&run, "run", "ui", "stream"),
        0,
        "ui mode recorded after context failed: {}",
        run.stdout
    );
}

#[test]
fn telemetry_closes_when_a_command_returns_early() {
    let dir = tempfile::tempdir().unwrap();
    let run = run_with_telemetry(dir.path(), &["login"], &[("TURBO_TEST_RUN", "1")]);

    assert_eq!(run.status, Some(0), "{}", run.stderr);
    assert_eq!(
        run.stdout.lines().next(),
        Some("Login test run successful"),
        "{}",
        run.stdout
    );
    assert!(run.stderr.is_empty(), "{}", run.stderr);
    assert_single_execution_telemetry(&run, "login");
    assert_eq!(
        command_event_count(&run, "login", "ui", "stream"),
        0,
        "test run does not track a ui mode: {}",
        run.stdout
    );
}

#[test]
fn telemetry_closes_after_run_returns_early() {
    let dir = tempfile::tempdir().unwrap();
    write_run_workspace(dir.path());
    let run = run_with_telemetry(dir.path(), &["--skip-infer", "run"], &[]);

    assert_eq!(run.status, Some(1), "{}", run.stderr);
    assert!(
        run.stdout
            .contains("No tasks provided, here are some potential ones"),
        "{}",
        run.stdout
    );
    assert!(run.stderr.is_empty(), "{}", run.stderr);
    assert_single_execution_telemetry(&run, "run");
    assert_eq!(
        command_event_count(&run, "run", "ui", "stream"),
        1,
        "{}",
        run.stdout
    );
}

#[test]
fn telemetry_disabled_emits_no_events() {
    let dir = tempfile::tempdir().unwrap();
    for env in [[("DO_NOT_TRACK", "1")], [("TURBO_TELEMETRY_DISABLED", "1")]] {
        let run = run_with_telemetry(dir.path(), &["bin"], &env);
        assert_eq!(run.status, Some(0), "{}", run.stderr);
        let first_line = run.stdout.lines().next().unwrap_or_default();
        assert!(
            first_line.ends_with(&format!("turbo{}", std::env::consts::EXE_SUFFIX)),
            "expected the turbo binary path, got: {}",
            run.stdout
        );
        assert!(run.stderr.is_empty(), "{}", run.stderr);
        assert!(
            run.events.is_empty(),
            "disabled telemetry must emit no events for {env:?}, got: {}",
            run.stdout
        );
    }
}

#[test]
fn pre_runtime_dispatch_skips_telemetry() {
    let dir = tempfile::tempdir().unwrap();

    let shell = if cfg!(windows) { "powershell" } else { "bash" };
    let hook = run_with_telemetry(dir.path(), &["--skip-infer", "hook", shell], &[]);
    assert_eq!(hook.status, Some(0), "{}", hook.stderr);
    assert!(hook.events.is_empty(), "{}", hook.stdout);

    let setup = run_with_telemetry(dir.path(), &["--skip-infer", "setup"], &[]);
    assert_eq!(setup.status, Some(1), "{}", setup.stderr);
    assert!(setup.events.is_empty(), "{}", setup.stdout);
}

#[test]
fn pre_telemetry_error_exits_without_telemetry() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("package.json"),
        r#"{"name":"root","packageManager":"npm@10.5.0"}"#,
    )
    .unwrap();
    fs::write(dir.path().join("turbo.json"), "{").unwrap();

    let run = run_with_telemetry(dir.path(), &["--skip-infer", "run", "build"], &[]);
    assert_eq!(run.status, Some(1), "{}", run.stdout);
    assert!(
        run.stderr.contains("turbo_json_parse_error"),
        "{}",
        run.stderr
    );
    assert!(run.events.is_empty(), "{}", run.stdout);
}
