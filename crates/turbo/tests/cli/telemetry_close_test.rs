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

/// Runs `turbo` with standard telemetry enabled, a user config directory
/// outside the repository, debug output of every flushed event, and a local
/// proxy that accepts connections but never answers.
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

fn has_command_ui_mode(run: &TelemetryRun, command: &str, mode: &str) -> bool {
    run.events.iter().any(|event| {
        let Some(body) = event.get("command") else {
            return false;
        };
        body.get("command").and_then(Value::as_str) == Some(command)
            && body.get("key").and_then(Value::as_str) == Some("ui")
            && body.get("value").and_then(Value::as_str) == Some(mode)
    })
}

fn command_event<'a>(
    run: &'a TelemetryRun,
    command: &str,
    key: &str,
    value: &str,
) -> Option<&'a Value> {
    run.events.iter().find(|event| {
        let Some(body) = event.get("command") else {
            return false;
        };
        body.get("command").and_then(Value::as_str) == Some(command)
            && body.get("key").and_then(Value::as_str) == Some(key)
            && body.get("value").and_then(Value::as_str) == Some(value)
    })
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
    assert!(has_command_call(&run, "bin"), "{}", run.stdout);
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
    assert!(has_command_call(&run, "boundaries"), "{}", run.stdout);
}

#[test]
fn telemetry_closes_when_boundaries_context_fails() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("turbo.json"), "{}").unwrap();
    let run = run_with_telemetry(
        dir.path(),
        &["boundaries"],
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
        !run.stderr.contains("Unable to read package.json"),
        "command ran after context failed: {}",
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
    assert!(has_command_call(&run, "boundaries"), "{}", run.stdout);
}

#[cfg(unix)]
#[test]
fn telemetry_closes_after_trace_succeeds() {
    let dir = tempfile::tempdir().unwrap();
    setup::copy_fixture("trace_jest", dir.path()).unwrap();
    setup::setup_git(dir.path()).unwrap();
    let run = run_with_telemetry(
        dir.path(),
        &[
            "trace",
            "affected",
            "--changed",
            "packages/app/src/greet.js",
        ],
        &[("TURBO_EXPERIMENTAL_TRACE", "1")],
    );

    assert_eq!(run.status, Some(0), "{}", run.stderr);
    assert!(
        run.stdout
            .lines()
            .any(|line| line == "packages/app/test/greet.test.js"),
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
    assert!(has_command_call(&run, "trace"), "{}", run.stdout);
}

#[test]
fn telemetry_closes_when_trace_context_fails() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("turbo.json"), "{}").unwrap();
    let run = run_with_telemetry(
        dir.path(),
        &["trace"],
        &[
            ("TURBO_EXPERIMENTAL_TRACE", "1"),
            ("TURBO_CONCURRENCY", "invalid"),
        ],
    );

    assert_eq!(run.status, Some(1), "{}", run.stdout);
    assert!(
        run.stderr.contains("Invalid value for"),
        "expected run option error, got: {}",
        run.stderr
    );
    assert!(
        !run.stderr.contains("turbo trace affected"),
        "command ran after context failed: {}",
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
    assert!(has_command_call(&run, "trace"), "{}", run.stdout);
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
    assert!(has_command_call(&run, "login"), "{}", run.stdout);
}

#[test]
fn telemetry_closes_when_devtools_context_fails() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("turbo.json"), "{}").unwrap();
    let run = run_with_telemetry(
        dir.path(),
        &["devtools", "--no-open"],
        &[("TURBO_LOG_ORDER", "sideways")],
    );

    assert_eq!(
        run.status,
        Some(1),
        "stdout: {}\nstderr: {}",
        run.stdout,
        run.stderr
    );
    assert!(
        run.stderr.contains("Invalid value for TURBO_LOG_ORDER"),
        "expected configuration error, got: {}",
        run.stderr
    );
    assert!(
        !run.stdout.contains("Turborepo Devtools"),
        "command ran after context failed: {}",
        run.stdout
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
    assert!(has_command_call(&run, "devtools"), "{}", run.stdout);
}

#[test]
fn telemetry_closes_after_devtools_fails() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("turbo.json"), "{}").unwrap();
    let run = run_with_telemetry(
        dir.path(),
        &["devtools", "--no-open"],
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
        run.stdout.contains("Turborepo Devtools"),
        "expected the command to run, got: {}",
        run.stdout
    );
    assert!(
        run.stderr.contains("Devtools error"),
        "expected devtools error, got: {}",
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
    assert!(has_command_call(&run, "devtools"), "{}", run.stdout);
}

#[test]
fn telemetry_closes_after_daemon_returns_early() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("turbo.json"), "{}").unwrap();
    let run = run_with_telemetry(dir.path(), &["daemon", "status"], &[]);

    assert_eq!(run.status, Some(0), "{}", run.stderr);
    assert!(
        run.stdout.contains("daemon is not running"),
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
    assert!(has_command_call(&run, "daemon"), "{}", run.stdout);
    assert!(
        has_command_ui_mode(&run, "daemon", "stream"),
        "{}",
        run.stdout
    );
}

#[test]
fn telemetry_closes_when_daemon_context_fails() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("turbo.json"), "{}").unwrap();
    let run = run_with_telemetry(
        dir.path(),
        &["daemon", "status"],
        &[("TURBO_LOG_ORDER", "sideways")],
    );

    assert_eq!(
        run.status,
        Some(1),
        "stdout: {}\nstderr: {}",
        run.stdout,
        run.stderr
    );
    assert!(
        run.stderr.contains("Invalid value for TURBO_LOG_ORDER"),
        "expected configuration error, got: {}",
        run.stderr
    );
    assert!(
        !run.stdout.contains("daemon is not running"),
        "command ran after context failed: {}",
        run.stdout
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
    assert!(has_command_call(&run, "daemon"), "{}", run.stdout);
}

#[test]
fn telemetry_closes_after_docs_fails() {
    let dir = tempfile::tempdir().unwrap();
    let run = run_with_telemetry(
        dir.path(),
        &[
            "--skip-infer",
            "docs",
            "configuration",
            "--docs-version",
            "2.7.4",
        ],
        &[],
    );

    assert_eq!(
        run.status,
        Some(1),
        "stdout: {}\nstderr: {}",
        run.stdout,
        run.stderr
    );
    assert!(
        run.stderr
            .contains("Version '2.7.4' is too old. Minimum supported version is 2.7.5"),
        "expected version error, got: {}",
        run.stderr
    );
    assert!(!run.stdout.contains("Found "), "{}", run.stdout);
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
    assert!(has_command_call(&run, "docs"), "{}", run.stdout);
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
    let call = command_event(&run, "generate", "command", "called").expect("command call");
    let tag = command_event(&run, "generate", "tag", "1.2.3").expect("generator tag");
    let option = command_event(&run, "generate", "option", "run").expect("generator option");
    assert_eq!(tag["command"]["parent_id"], call["command"]["id"]);
    assert_eq!(option["command"]["parent_id"], call["command"]["id"]);
}

#[test]
fn telemetry_closes_after_generate_fails() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("package.json"),
        r#"{"name":"root","packageManager":"npm@10.5.0"}"#,
    )
    .unwrap();
    let empty_bin = dir.path().join("empty-bin");
    fs::create_dir_all(&empty_bin).unwrap();
    let run = run_with_telemetry(
        dir.path(),
        &["--skip-infer", "generate", "--tag", "1.2.3"],
        &[("PATH", empty_bin.to_str().unwrap())],
    );

    assert_eq!(
        run.status,
        Some(1),
        "stdout: {}\nstderr: {}",
        run.stdout,
        run.stderr
    );
    assert!(
        run.stderr
            .contains("Unable to run generate - missing requirements (npx)"),
        "expected missing package manager error, got: {}",
        run.stderr
    );
    assert!(!run.stdout.contains("generator stdout"), "{}", run.stdout);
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
    assert!(has_command_call(&run, "generate"), "{}", run.stdout);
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
    assert!(has_command_call(&run, "docs"), "{}", run.stdout);
    assert_eq!(upstream.requests(), 1);
}

#[test]
fn telemetry_closes_after_info_succeeds() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("package.json"),
        r#"{"name":"root","private":true,"packageManager":"pnpm@12.0.0"}"#,
    )
    .unwrap();
    fs::write(dir.path().join("turbo.json"), r#"{"tasks":{}}"#).unwrap();
    let run = run_with_telemetry(dir.path(), &["--skip-infer", "info"], &[]);

    assert_eq!(run.status, Some(0), "{}", run.stderr);
    assert!(run.stdout.contains("CLI:\n"), "{}", run.stdout);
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
    assert!(has_command_call(&run, "info"), "{}", run.stdout);
    assert!(
        has_command_ui_mode(&run, "info", "stream"),
        "{}",
        run.stdout
    );
}

#[test]
fn telemetry_closes_when_info_context_fails() {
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
    assert!(has_command_call(&run, "info"), "{}", run.stdout);
    assert!(
        !has_command_ui_mode(&run, "info", "stream"),
        "ui mode recorded after context failed: {}",
        run.stdout
    );
}

#[test]
fn telemetry_closes_after_telemetry_succeeds() {
    let dir = tempfile::tempdir().unwrap();
    let run = run_with_telemetry(dir.path(), &["telemetry", "status"], &[]);

    assert_eq!(run.status, Some(0), "{}", run.stderr);
    assert!(run.stdout.contains("Status: Enabled"), "{}", run.stdout);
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
    assert!(has_command_call(&run, "telemetry"), "{}", run.stdout);
    assert!(
        has_command_ui_mode(&run, "telemetry", "stream"),
        "{}",
        run.stdout
    );
}

#[test]
fn telemetry_closes_when_telemetry_context_fails() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("package.json"),
        r#"{"name":"root","private":true,"packageManager":"pnpm@12.0.0"}"#,
    )
    .unwrap();
    fs::write(dir.path().join("turbo.json"), "{").unwrap();
    let run = run_with_telemetry(dir.path(), &["--skip-infer", "telemetry", "status"], &[]);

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
    assert!(!run.stdout.contains("Status:"), "{}", run.stdout);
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
    assert!(has_command_call(&run, "telemetry"), "{}", run.stdout);
    assert!(
        !has_command_ui_mode(&run, "telemetry", "stream"),
        "ui mode recorded after context failed: {}",
        run.stdout
    );
}

#[test]
fn telemetry_closes_after_config_succeeds() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("package.json"),
        r#"{"name":"root","packageManager":"npm@10.5.0"}"#,
    )
    .unwrap();
    fs::write(
        dir.path().join("package-lock.json"),
        r#"{"name":"root","lockfileVersion":3,"packages":{"":{"name":"root"}}}"#,
    )
    .unwrap();
    fs::write(dir.path().join("turbo.json"), r#"{"tasks":{}}"#).unwrap();
    let run = run_with_telemetry(dir.path(), &["--skip-infer", "config"], &[]);

    assert_eq!(run.status, Some(0), "{}", run.stderr);
    assert!(
        run.stdout.contains("\"packageManager\": \"npm\""),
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
    assert!(has_command_call(&run, "config"), "{}", run.stdout);
    assert!(
        !has_command_ui_mode(&run, "config", "stream"),
        "config does not track a ui mode: {}",
        run.stdout
    );
}

#[test]
fn telemetry_closes_when_config_context_fails() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("turbo.json"), "{").unwrap();
    let run = run_with_telemetry(dir.path(), &["--skip-infer", "config"], &[]);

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
    assert!(!run.stdout.contains("\"apiUrl\""), "{}", run.stdout);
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
    assert!(has_command_call(&run, "config"), "{}", run.stdout);
    assert!(
        !has_command_ui_mode(&run, "config", "stream"),
        "ui mode recorded after context failed: {}",
        run.stdout
    );
}

#[test]
fn telemetry_closes_after_config_fails() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("turbo.json"), r#"{"tasks":{}}"#).unwrap();
    let run = run_with_telemetry(dir.path(), &["--skip-infer", "config"], &[]);

    assert_eq!(
        run.status,
        Some(1),
        "stdout: {}\nstderr: {}",
        run.stdout,
        run.stderr
    );
    assert!(
        run.stderr.contains("Unable to read package.json"),
        "{}",
        run.stderr
    );
    assert!(!run.stdout.contains("\"apiUrl\""), "{}", run.stdout);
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
    assert!(has_command_call(&run, "config"), "{}", run.stdout);
}

#[test]
fn telemetry_closes_after_scan_returns_early() {
    let dir = tempfile::tempdir().unwrap();
    let run = run_with_telemetry(dir.path(), &["--skip-infer", "scan"], &[]);

    assert_eq!(run.status, Some(1), "{}", run.stderr);
    assert!(
        run.stderr
            .contains("`turbo scan` is deprecated and will be removed in a future major version."),
        "{}",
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
    assert!(has_command_call(&run, "scan"), "{}", run.stdout);
    assert!(
        !has_command_ui_mode(&run, "scan", "stream"),
        "scan does not track a ui mode: {}",
        run.stdout
    );
}

#[test]
fn telemetry_closes_after_ls_succeeds() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("package.json"),
        r#"{"name":"root","packageManager":"npm@10.5.0","workspaces":["packages/*"]}"#,
    )
    .unwrap();
    fs::write(
        dir.path().join("package-lock.json"),
        r#"{"name":"root","lockfileVersion":3,"packages":{"":{"name":"root","workspaces":["packages/*"]},"packages/web":{"name":"web"},"node_modules/web":{"resolved":"packages/web","link":true}}}"#,
    )
    .unwrap();
    fs::write(dir.path().join("turbo.json"), r#"{"tasks":{}}"#).unwrap();
    fs::create_dir_all(dir.path().join("packages/web")).unwrap();
    fs::write(
        dir.path().join("packages/web/package.json"),
        r#"{"name":"web","version":"1.0.0"}"#,
    )
    .unwrap();
    setup::setup_git(dir.path()).unwrap();

    let run = run_with_telemetry(dir.path(), &["--skip-infer", "ls", "--output=json"], &[]);

    assert_eq!(run.status, Some(0), "{}", run.stderr);
    assert!(run.stdout.contains("\"name\": \"web\""), "{}", run.stdout);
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
    assert!(has_command_call(&run, "ls"), "{}", run.stdout);
    assert!(has_command_ui_mode(&run, "ls", "stream"), "{}", run.stdout);
}

#[test]
fn telemetry_closes_when_ls_context_fails() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("package.json"),
        r#"{"name":"root","packageManager":"npm@10.5.0"}"#,
    )
    .unwrap();
    fs::write(dir.path().join("turbo.json"), "{").unwrap();
    let run = run_with_telemetry(dir.path(), &["--skip-infer", "ls"], &[]);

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
    assert!(!run.stdout.contains("\"packages\""), "{}", run.stdout);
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
    assert!(has_command_call(&run, "ls"), "{}", run.stdout);
    assert!(
        !has_command_ui_mode(&run, "ls", "stream"),
        "ui mode recorded after context failed: {}",
        run.stdout
    );
}

#[test]
fn telemetry_closes_after_link_test_run_returns_early() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("turbo.json"), "{").unwrap();
    let run = run_with_telemetry(
        dir.path(),
        &["--skip-infer", "link"],
        &[("TURBO_TEST_RUN", "1")],
    );

    assert_eq!(run.status, Some(0), "{}", run.stderr);
    assert_eq!(
        run.stdout.lines().next(),
        Some("Link test run successful"),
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
    assert!(has_command_call(&run, "link"), "{}", run.stdout);
    assert!(
        !has_command_ui_mode(&run, "link", "stream"),
        "test run does not track a ui mode: {}",
        run.stdout
    );
}

#[test]
fn telemetry_closes_when_link_context_fails() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("package.json"),
        r#"{"name":"root","packageManager":"npm@10.5.0"}"#,
    )
    .unwrap();
    fs::write(dir.path().join("turbo.json"), "{").unwrap();
    let run = run_with_telemetry(
        dir.path(),
        &["--skip-infer", "link", "--yes", "--scope", "my-team"],
        &[],
    );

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
    assert!(!run.stdout.contains("Remote Caching"), "{}", run.stdout);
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
    assert!(has_command_call(&run, "link"), "{}", run.stdout);
    assert!(
        !has_command_ui_mode(&run, "link", "stream"),
        "ui mode recorded after context failed: {}",
        run.stdout
    );
}

#[test]
fn telemetry_closes_after_logout_succeeds() {
    let dir = tempfile::tempdir().unwrap();
    let run = run_with_telemetry(
        dir.path(),
        &["--skip-infer", "logout", "--invalidate=false"],
        &[],
    );

    assert_eq!(run.status, Some(0), "{}", run.stderr);
    assert!(run.stdout.contains("Logged out"), "{}", run.stdout);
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
    assert!(has_command_call(&run, "logout"), "{}", run.stdout);
    assert!(
        has_command_ui_mode(&run, "logout", "stream"),
        "{}",
        run.stdout
    );
}

#[test]
fn telemetry_closes_when_logout_context_fails() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("package.json"),
        r#"{"name":"root","packageManager":"npm@10.5.0"}"#,
    )
    .unwrap();
    fs::write(dir.path().join("turbo.json"), "{").unwrap();
    let run = run_with_telemetry(
        dir.path(),
        &["--skip-infer", "logout", "--invalidate=false"],
        &[],
    );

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
    assert!(!run.stdout.contains("Logged out"), "{}", run.stdout);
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
    assert!(has_command_call(&run, "logout"), "{}", run.stdout);
    assert!(
        !has_command_ui_mode(&run, "logout", "stream"),
        "ui mode recorded after context failed: {}",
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
fn telemetry_closes_when_login_context_fails() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("package.json"),
        r#"{"name":"root","packageManager":"npm@10.5.0"}"#,
    )
    .unwrap();
    fs::write(dir.path().join("turbo.json"), "{").unwrap();
    let run = run_with_telemetry(
        dir.path(),
        &["--skip-infer", "login", "--sso-team", "my-team"],
        &[],
    );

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
    assert!(
        !run.stdout.contains("Login test run successful"),
        "{}",
        run.stdout
    );
    assert_eq_execution_telemetry(&run, "login");
    assert!(
        !has_command_ui_mode(&run, "login", "stream"),
        "ui mode recorded after context failed: {}",
        run.stdout
    );
}

#[test]
fn telemetry_closes_after_unlink_succeeds() {
    let dir = tempfile::tempdir().unwrap();
    let run = run_with_telemetry(dir.path(), &["--skip-infer", "unlink"], &[]);

    assert_eq!(run.status, Some(0), "{}", run.stderr);
    assert!(
        run.stdout.contains("No Remote Caching config found"),
        "{}",
        run.stdout
    );
    assert!(run.stderr.is_empty(), "{}", run.stderr);
    assert_eq_execution_telemetry(&run, "unlink");
    assert!(
        has_command_ui_mode(&run, "unlink", "stream"),
        "{}",
        run.stdout
    );
}

#[test]
fn telemetry_closes_when_unlink_context_fails() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("package.json"),
        r#"{"name":"root","packageManager":"npm@10.5.0"}"#,
    )
    .unwrap();
    fs::write(dir.path().join("turbo.json"), "{").unwrap();
    let run = run_with_telemetry(dir.path(), &["--skip-infer", "unlink"], &[]);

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
    assert!(
        !run.stdout.contains("No Remote Caching config found"),
        "{}",
        run.stdout
    );
    assert_eq_execution_telemetry(&run, "unlink");
    assert!(
        !has_command_ui_mode(&run, "unlink", "stream"),
        "ui mode recorded after context failed: {}",
        run.stdout
    );
}

#[test]
fn telemetry_closes_when_unlink_test_run_returns_early() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("turbo.json"), "{").unwrap();
    let run = run_with_telemetry(
        dir.path(),
        &["--skip-infer", "unlink"],
        &[("TURBO_TEST_RUN", "1")],
    );

    assert_eq!(run.status, Some(0), "{}", run.stderr);
    assert_eq!(
        run.stdout.lines().next(),
        Some("Unlink test run successful"),
        "{}",
        run.stdout
    );
    assert!(run.stderr.is_empty(), "{}", run.stderr);
    assert_eq_execution_telemetry(&run, "unlink");
    assert!(
        !has_command_ui_mode(&run, "unlink", "stream"),
        "test run does not track a ui mode: {}",
        run.stdout
    );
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
    assert_eq_execution_telemetry(&run, "run");
    assert!(has_command_ui_mode(&run, "run", "stream"), "{}", run.stdout);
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
    assert_eq_execution_telemetry(&run, "run");
    assert!(
        !has_command_ui_mode(&run, "run", "stream"),
        "ui mode recorded after context failed: {}",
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
    assert_eq_execution_telemetry(&run, "run");
    assert!(has_command_ui_mode(&run, "run", "stream"), "{}", run.stdout);
}

#[test]
fn telemetry_closes_after_query_succeeds() {
    let dir = tempfile::tempdir().unwrap();
    write_run_workspace(dir.path());
    let run = run_with_telemetry(dir.path(), &["--skip-infer", "query", "{ version }"], &[]);

    assert_eq!(run.status, Some(0), "{}", run.stderr);
    assert!(run.stdout.contains("\"version\""), "{}", run.stdout);
    assert!(run.stderr.is_empty(), "{}", run.stderr);
    assert_eq_execution_telemetry(&run, "query");
    assert!(
        has_command_ui_mode(&run, "query", "stream"),
        "{}",
        run.stdout
    );
}

#[test]
fn telemetry_closes_when_query_context_fails() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("package.json"),
        r#"{"name":"root","packageManager":"npm@10.5.0"}"#,
    )
    .unwrap();
    fs::write(dir.path().join("turbo.json"), "{").unwrap();
    let run = run_with_telemetry(dir.path(), &["--skip-infer", "query", "{ version }"], &[]);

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
    assert!(!run.stdout.contains("\"version\""), "{}", run.stdout);
    assert_eq_execution_telemetry(&run, "query");
    assert!(
        !has_command_ui_mode(&run, "query", "stream"),
        "ui mode recorded after context failed: {}",
        run.stdout
    );
}

#[test]
fn telemetry_closes_after_completion_succeeds() {
    let dir = tempfile::tempdir().unwrap();
    let run = run_with_telemetry(dir.path(), &["--skip-infer", "completion", "bash"], &[]);

    assert_eq!(run.status, Some(0), "{}", run.stderr);
    assert!(
        run.stdout.contains("_usage_complete_turbo()"),
        "{}",
        run.stdout
    );
    assert!(run.stderr.is_empty(), "{}", run.stderr);
    assert_eq_execution_telemetry(&run, "completion");
    assert!(
        !has_command_ui_mode(&run, "completion", "stream"),
        "completion does not track a ui mode: {}",
        run.stdout
    );
}

#[test]
fn telemetry_closes_after_prune_succeeds() {
    let dir = tempfile::tempdir().unwrap();
    write_run_workspace(dir.path());
    let run = run_with_telemetry(
        dir.path(),
        &["--skip-infer", "prune", "web", "--out-dir", "pruned-out"],
        &[],
    );

    assert_eq!(run.status, Some(0), "{}", run.stderr);
    assert!(
        run.stdout.contains("Generating pruned monorepo for web"),
        "{}",
        run.stdout
    );
    assert!(run.stdout.contains(" - Added web"), "{}", run.stdout);
    assert!(run.stderr.is_empty(), "{}", run.stderr);
    assert_eq_execution_telemetry(&run, "prune");
    assert!(
        has_command_ui_mode(&run, "prune", "stream"),
        "{}",
        run.stdout
    );
}

#[test]
fn telemetry_closes_when_prune_context_fails() {
    let dir = tempfile::tempdir().unwrap();
    write_run_workspace(dir.path());
    let run = run_with_telemetry(
        dir.path(),
        &["--skip-infer", "prune", "web", "--out-dir", "pruned-out"],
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
        !run.stdout.contains("Generating pruned monorepo"),
        "command ran after context failed: {}",
        run.stdout
    );
    assert_eq_execution_telemetry(&run, "prune");
    assert!(
        !has_command_ui_mode(&run, "prune", "stream"),
        "ui mode recorded after context failed: {}",
        run.stdout
    );
}

#[test]
fn telemetry_closes_after_watch_returns_early() {
    let dir = tempfile::tempdir().unwrap();
    write_run_workspace(dir.path());
    let run = run_with_telemetry(dir.path(), &["--skip-infer", "watch"], &[]);

    assert_eq!(run.status, Some(1), "{}", run.stderr);
    assert!(
        run.stdout
            .contains("No tasks provided, here are some potential ones"),
        "{}",
        run.stdout
    );
    assert!(run.stderr.is_empty(), "{}", run.stderr);
    assert_eq_execution_telemetry(&run, "watch");
    assert!(
        has_command_ui_mode(&run, "watch", "stream"),
        "{}",
        run.stdout
    );
}

#[test]
fn telemetry_closes_when_watch_context_fails() {
    let dir = tempfile::tempdir().unwrap();
    write_run_workspace(dir.path());
    let run = run_with_telemetry(
        dir.path(),
        &["--skip-infer", "watch", "build"],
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
        !run.stdout.contains("Packages in scope") && !run.stdout.contains("No tasks provided"),
        "command ran after context failed: {}",
        run.stdout
    );
    assert_eq_execution_telemetry(&run, "watch");
    assert!(
        !has_command_ui_mode(&run, "watch", "stream"),
        "ui mode recorded after context failed: {}",
        run.stdout
    );
}

fn assert_eq_execution_telemetry(run: &TelemetryRun, command: &str) {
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
    assert!(has_command_call(run, command), "{}", run.stdout);
}
