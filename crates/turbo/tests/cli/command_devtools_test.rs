#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]

use std::{
    fs,
    io::Read,
    net::{TcpListener, TcpStream},
    path::Path,
    process::{Output, Stdio},
    thread,
    time::{Duration, Instant},
};

use crate::common::turbo_command;

fn setup_repo(dir: &Path) {
    fs::create_dir_all(dir.join("packages/web")).unwrap();
    fs::write(
        dir.join("package.json"),
        r#"{"name":"root","packageManager":"npm@10.5.0","workspaces":["packages/*"]}"#,
    )
    .unwrap();
    fs::write(
        dir.join("package-lock.json"),
        r#"{"name":"root","lockfileVersion":3,"packages":{"":{"name":"root","workspaces":["packages/*"]},"packages/web":{"name":"web"},"node_modules/web":{"resolved":"packages/web","link":true}}}"#,
    )
    .unwrap();
    fs::write(
        dir.join("turbo.json"),
        r#"{"$schema":"https://turbo.build/schema.json"}"#,
    )
    .unwrap();
    fs::write(dir.join("packages/web/package.json"), r#"{"name":"web"}"#).unwrap();
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn run_devtools(dir: &Path, env: &[(&str, &str)]) -> Output {
    let mut command = turbo_command(dir);
    command.args(["devtools", "--no-open"]);
    for (key, value) in env {
        command.env(key, value);
    }
    command.output().expect("run turbo devtools")
}

#[test]
fn devtools_serves_the_graph_and_prints_the_banner() {
    let dir = tempfile::tempdir().unwrap();
    setup_repo(dir.path());
    let port = free_port();
    let port_arg = port.to_string();
    let mut child = turborepo_testkit::turbo_command(dir.path())
        .expect("turbo command")
        .args(["devtools", "--no-open", "--port", &port_arg])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if TcpStream::connect(("127.0.0.1", port)).is_ok() {
            break;
        }
        if let Some(status) = child.try_wait().unwrap() {
            let mut stdout = String::new();
            let mut stderr = String::new();
            child
                .stdout
                .take()
                .unwrap()
                .read_to_string(&mut stdout)
                .unwrap();
            child
                .stderr
                .take()
                .unwrap()
                .read_to_string(&mut stderr)
                .unwrap();
            panic!("devtools exited with {status}\nstdout: {stdout}\nstderr: {stderr}");
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            let output = child.wait_with_output().unwrap();
            panic!(
                "devtools did not serve on port {port}\nstdout: {}\nstderr: {}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
        thread::sleep(Duration::from_millis(50));
    }

    assert!(
        child.try_wait().unwrap().is_none(),
        "devtools exited instead of serving"
    );
    let _ = child.kill();
    let output = child.wait_with_output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert!(stdout.contains("  Turborepo Devtools"), "{stdout}");
    assert!(
        stdout.contains(&format!(
            "  WebSocket: ws://localhost:{port} (token required)"
        )),
        "{stdout}"
    );
    assert!(stdout.contains(&format!("?port={port}#token=")), "{stdout}");
    assert!(stdout.contains("  Press Ctrl+C to stop"), "{stdout}");
    assert!(stderr.is_empty(), "{stderr}");
}

#[test]
fn devtools_reports_a_configuration_error_before_starting() {
    let dir = tempfile::tempdir().unwrap();
    setup_repo(dir.path());
    let output = run_devtools(dir.path(), &[("TURBO_LOG_ORDER", "sideways")]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert_eq!(
        output.status.code(),
        Some(1),
        "stdout: {stdout}\nstderr: {stderr}"
    );
    assert!(stdout.is_empty(), "{stdout}");
    assert!(
        stderr.contains("Invalid value for TURBO_LOG_ORDER"),
        "{stderr}"
    );
    assert!(
        !stderr.contains("Turborepo Devtools"),
        "command ran after context failed: {stderr}"
    );
}

#[test]
fn devtools_does_not_resolve_run_options_before_running() {
    let dir = tempfile::tempdir().unwrap();
    setup_repo(dir.path());
    let output = run_devtools(dir.path(), &[("TURBO_CONCURRENCY", "invalid")]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert_eq!(
        output.status.code(),
        Some(1),
        "stdout: {stdout}\nstderr: {stderr}"
    );
    assert!(
        stdout.contains("  Turborepo Devtools"),
        "command was skipped before reporting its build error: {stdout}"
    );
    assert!(stdout.contains("?port="), "{stdout}");
    assert!(stdout.contains("#token="), "{stdout}");
    assert!(stderr.contains("Devtools error"), "{stderr}");
    assert!(
        stderr.contains("Invalid value for `concurrency`"),
        "{stderr}"
    );
}
