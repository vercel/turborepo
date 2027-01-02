#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]

use std::{
    collections::BTreeSet,
    fs,
    io::{BufRead, BufReader, ErrorKind, Read, Write},
    net::{TcpListener, TcpStream},
    path::Path,
    process::{Child, Output, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use serde_json::Value;

use crate::common::turbo_command;

const SAMPLE_WS_KEY: &str = "dGhlIHNhbXBsZSBub25jZQ==";
const SAMPLE_WS_ACCEPT: &str = "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=";
const OPCODE_TEXT: u8 = 0x1;

struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn new(child: Child) -> Self {
        Self(Some(child))
    }

    fn as_mut(&mut self) -> &mut Child {
        self.0.as_mut().expect("child process active")
    }

    fn into_inner(mut self) -> Child {
        self.0.take().expect("child process active")
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn setup_repo(dir: &Path) {
    fs::write(
        dir.join("package.json"),
        r#"{"name":"root","packageManager":"npm@10.5.0","workspaces":["packages/*"]}"#,
    )
    .unwrap();
    set_workspace_package(dir, "web", "build", "echo web");
}

fn set_workspace_package(dir: &Path, name: &str, script_name: &str, script_cmd: &str) {
    let packages_dir = dir.join("packages");
    if packages_dir.exists() {
        for entry in fs::read_dir(&packages_dir).unwrap() {
            let entry = entry.unwrap();
            if entry.file_name() != name {
                fs::remove_dir_all(entry.path()).unwrap();
            }
        }
    }
    let pkg_dir = packages_dir.join(name);
    fs::create_dir_all(&pkg_dir).unwrap();
    fs::write(
        pkg_dir.join("package.json"),
        format!(r#"{{"name":"{name}","scripts":{{"{script_name}":"{script_cmd}"}}}}"#),
    )
    .unwrap();
    fs::write(
        dir.join("turbo.json"),
        format!(
            r#"{{"$schema":"https://turbo.build/schema.json","tasks":{{"{script_name}":{{}}}}}}"#
        ),
    )
    .unwrap();
    fs::write(
        dir.join("package-lock.json"),
        format!(
            r#"{{"name":"root","lockfileVersion":3,"packages":{{"":{{"name":"root","workspaces":["packages/*"]}},"packages/{name}":{{"name":"{name}"}},"node_modules/{name}":{{"resolved":"packages/{name}","link":true}}}}}}"#
        ),
    )
    .unwrap();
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

fn parse_browser_line(banner: &str) -> (String, u16, String) {
    let browser_line = banner
        .lines()
        .find_map(|line| line.strip_prefix("  Browser:   "))
        .unwrap_or_else(|| panic!("missing Browser line in banner:\n{banner}"));
    let (base_url, query_and_fragment) = browser_line
        .split_once('?')
        .unwrap_or_else(|| panic!("missing query in browser URL: {browser_line}"));
    let origin = base_url
        .strip_suffix("/devtools")
        .unwrap_or_else(|| panic!("unexpected browser URL path: {browser_line}"))
        .to_string();
    let (query, fragment) = query_and_fragment
        .split_once('#')
        .unwrap_or_else(|| panic!("missing token fragment in browser URL: {browser_line}"));
    let port = query
        .strip_prefix("port=")
        .unwrap_or_else(|| panic!("missing port query in browser URL: {browser_line}"))
        .parse::<u16>()
        .unwrap_or_else(|e| panic!("invalid port in browser URL {browser_line}: {e}"));
    let token = fragment
        .strip_prefix("token=")
        .unwrap_or_else(|| panic!("missing token in browser URL: {browser_line}"))
        .to_string();
    assert!(!token.is_empty(), "expected non-empty token in banner");
    (origin, port, token)
}

fn connect_ws_when_ready(
    child: &mut Child,
    port: u16,
    origin: &str,
    token: &str,
    deadline: Instant,
) -> (TcpStream, Vec<u8>) {
    let mut stream = loop {
        match TcpStream::connect(("127.0.0.1", port)) {
            Ok(stream) => break stream,
            Err(error)
                if matches!(
                    error.kind(),
                    ErrorKind::ConnectionRefused | ErrorKind::TimedOut
                ) =>
            {
                if let Some(status) = child.try_wait().unwrap() {
                    panic!("devtools exited before listening on port {port}: {status}");
                }
                assert!(
                    Instant::now() < deadline,
                    "devtools did not listen on port {port} before timeout"
                );
                thread::sleep(Duration::from_millis(10));
            }
            Err(error) => panic!("failed connecting to devtools on port {port}: {error}"),
        }
    };

    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .unwrap();

    let request = format!(
        "GET /?token={token} HTTP/1.1\r\nHost: localhost:{port}\r\nUpgrade: \
         websocket\r\nConnection: Upgrade\r\nOrigin: {origin}\r\nSec-WebSocket-Key: \
         {SAMPLE_WS_KEY}\r\nSec-WebSocket-Version: 13\r\n\r\n"
    );
    stream.write_all(request.as_bytes()).unwrap();

    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    let head = loop {
        let read = stream.read(&mut chunk).expect("read WebSocket handshake");
        assert!(read > 0, "connection closed before WebSocket handshake");
        buffer.extend_from_slice(&chunk[..read]);
        if let Some(position) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buffer[..position]).into_owned();
            buffer.drain(..position + 4);
            break head;
        }
    };

    assert!(
        head.starts_with("HTTP/1.1 101 Switching Protocols"),
        "expected 101 Switching Protocols, got:\n{head}"
    );
    assert!(
        head.contains(&format!("Sec-WebSocket-Accept: {SAMPLE_WS_ACCEPT}")),
        "missing expected Sec-WebSocket-Accept header:\n{head}"
    );

    (stream, buffer)
}

fn read_ws_json(stream: &mut TcpStream, buffer: &mut Vec<u8>) -> Value {
    let mut chunk = [0u8; 4096];
    loop {
        if buffer.len() >= 2 {
            assert_eq!(buffer[1] & 0x80, 0, "server frame must not be masked");
            let opcode = buffer[0] & 0x0f;
            let length_code = buffer[1] & 0x7f;
            let (header_len, payload_len) = if length_code <= 125 {
                (2, usize::from(length_code))
            } else if length_code == 126 {
                if buffer.len() < 4 {
                    (0, 0)
                } else {
                    (4, usize::from(u16::from_be_bytes([buffer[2], buffer[3]])))
                }
            } else if buffer.len() < 10 {
                (0, 0)
            } else {
                let mut bytes = [0u8; 8];
                bytes.copy_from_slice(&buffer[2..10]);
                (
                    10,
                    usize::try_from(u64::from_be_bytes(bytes)).expect("frame length"),
                )
            };
            if header_len > 0 && buffer.len() >= header_len + payload_len {
                let payload = buffer[header_len..header_len + payload_len].to_vec();
                buffer.drain(..header_len + payload_len);
                assert_eq!(opcode, OPCODE_TEXT, "expected text WebSocket frame");
                return serde_json::from_slice(&payload).expect("valid server JSON payload");
            }
        }
        let read = match stream.read(&mut chunk) {
            Ok(read) => read,
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(error) => panic!("read WebSocket frame: {error}"),
        };
        assert!(read > 0, "WebSocket closed before next message");
        buffer.extend_from_slice(&chunk[..read]);
    }
}

fn package_ids(message: &Value) -> BTreeSet<String> {
    message["data"]["packageGraph"]["nodes"]
        .as_array()
        .expect("packageGraph.nodes array")
        .iter()
        .map(|node| node["id"].as_str().expect("package node id").to_string())
        .collect()
}

fn task_scripts(message: &Value) -> BTreeSet<(String, String)> {
    message["data"]["taskGraph"]["nodes"]
        .as_array()
        .expect("taskGraph.nodes array")
        .iter()
        .map(|node| {
            (
                node["id"].as_str().expect("task node id").to_string(),
                node["script"]
                    .as_str()
                    .expect("task node script")
                    .to_string(),
            )
        })
        .collect()
}

fn assert_root_node(message: &Value) {
    let nodes = message["data"]["packageGraph"]["nodes"]
        .as_array()
        .expect("packageGraph.nodes array");
    assert!(
        nodes
            .iter()
            .any(|node| node["id"] == "__ROOT__" && node["isRoot"] == Value::Bool(true)),
        "expected __ROOT__ with isRoot: true in {nodes:?}"
    );
}

fn wait_for_graph_update(
    stream: &mut TcpStream,
    buffer: &mut Vec<u8>,
    expected_packages: &BTreeSet<String>,
    expected_tasks: &BTreeSet<(String, String)>,
) -> Value {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for graph update packages={expected_packages:?} \
             tasks={expected_tasks:?}"
        );
        let msg = read_ws_json(stream, buffer);
        assert_eq!(msg["type"], "update", "expected update message: {msg}");
        assert_root_node(&msg);
        if &package_ids(&msg) == expected_packages && &task_scripts(&msg) == expected_tasks {
            return msg;
        }
    }
}

fn stop_devtools(child: &mut Child) {
    #[cfg(unix)]
    {
        let pid = nix::unistd::Pid::from_raw(child.id().try_into().expect("valid child pid"));
        nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGINT)
            .expect("send SIGINT to devtools");
    }
    #[cfg(not(unix))]
    {
        child.kill().expect("stop devtools");
    }
}

#[test]
fn devtools_serves_and_refreshes_graph_over_loopback_websocket() {
    let dir = tempfile::tempdir().unwrap();
    setup_repo(dir.path());
    let port = free_port();
    let port_arg = port.to_string();
    let mut child = ChildGuard::new(
        turborepo_testkit::turbo_command(dir.path())
            .expect("turbo command")
            .args(["devtools", "--no-open", "--port", &port_arg])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );

    let stdout_pipe = child.as_mut().stdout.take().unwrap();
    let stderr_pipe = child.as_mut().stderr.take().unwrap();
    let (line_tx, line_rx) = mpsc::channel();
    let stdout_thread = thread::spawn(move || {
        let mut reader = BufReader::new(stdout_pipe);
        let mut full = String::new();
        let mut line = String::new();
        while reader.read_line(&mut line).unwrap_or(0) > 0 {
            full.push_str(&line);
            let _ = line_tx.send(line.clone());
            line.clear();
        }
        full
    });
    let stderr_thread = thread::spawn(move || {
        let mut reader = stderr_pipe;
        let mut stderr = String::new();
        let _ = reader.read_to_string(&mut stderr);
        stderr
    });

    let deadline = Instant::now() + Duration::from_secs(60);
    let mut banner = String::new();
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match line_rx.recv_timeout(remaining) {
            Ok(line) => {
                banner.push_str(&line);
                if line.contains("  Press Ctrl+C to stop") {
                    break;
                }
            }
            Err(_) => {
                let status = child.as_mut().try_wait().unwrap();
                let mut process = child.into_inner();
                let _ = process.kill();
                let _ = process.wait();
                let stderr = stderr_thread.join().unwrap();
                panic!(
                    "devtools did not print banner (status={status:?})\nstdout: {banner}\nstderr: \
                     {stderr}"
                );
            }
        }
    }

    assert!(banner.contains("  Turborepo Devtools"), "{banner}");
    assert!(
        banner.contains(&format!(
            "  WebSocket: ws://localhost:{port} (token required)"
        )),
        "{banner}"
    );
    assert!(banner.contains(&format!("?port={port}#token=")), "{banner}");
    assert!(banner.contains("  Press Ctrl+C to stop"), "{banner}");

    let (origin, banner_port, token) = parse_browser_line(&banner);
    assert_eq!(banner_port, port);

    let (mut ws, mut ws_buf) =
        connect_ws_when_ready(child.as_mut(), port, &origin, &token, deadline);

    let init = read_ws_json(&mut ws, &mut ws_buf);
    assert_eq!(init["type"], "init", "expected init message: {init}");
    assert_root_node(&init);
    assert_eq!(
        package_ids(&init),
        BTreeSet::from(["__ROOT__".to_string(), "web".to_string()])
    );
    assert_eq!(
        task_scripts(&init),
        BTreeSet::from([("web#build".to_string(), "echo web".to_string())])
    );

    set_workspace_package(dir.path(), "api", "build", "echo api");
    let first_update = wait_for_graph_update(
        &mut ws,
        &mut ws_buf,
        &BTreeSet::from(["__ROOT__".to_string(), "api".to_string()]),
        &BTreeSet::from([("api#build".to_string(), "echo api".to_string())]),
    );
    assert!(!package_ids(&first_update).contains("web"));
    assert!(
        !task_scripts(&first_update)
            .iter()
            .any(|(id, _)| id == "web#build")
    );

    set_workspace_package(dir.path(), "docs", "test", "echo docs");
    let second_update = wait_for_graph_update(
        &mut ws,
        &mut ws_buf,
        &BTreeSet::from(["__ROOT__".to_string(), "docs".to_string()]),
        &BTreeSet::from([("docs#test".to_string(), "echo docs".to_string())]),
    );
    assert!(!package_ids(&second_update).contains("api"));
    assert!(
        !task_scripts(&second_update)
            .iter()
            .any(|(id, _)| id == "api#build")
    );

    assert!(
        child.as_mut().try_wait().unwrap().is_none(),
        "devtools exited instead of serving"
    );
    let mut process = child.into_inner();
    stop_devtools(&mut process);
    let _status = process.wait().expect("wait for devtools exit");

    ws.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let mut drain = [0u8; 256];
    loop {
        match ws.read(&mut drain) {
            Ok(0) => break,
            Ok(_) => {}
            Err(error)
                if matches!(
                    error.kind(),
                    ErrorKind::ConnectionReset | ErrorKind::ConnectionAborted
                ) =>
            {
                break;
            }
            Err(error) => panic!("expected WebSocket EOF after shutdown, got {error}"),
        }
    }
    drop(ws);

    let rebound = TcpListener::bind(("127.0.0.1", port))
        .expect("devtools port should be released after shutdown");
    drop(rebound);

    let _stdout = stdout_thread.join().unwrap();
    let stderr = stderr_thread.join().unwrap();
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
