#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]

use crate::common::{
    git, git_commit_staged_if_changed, run_turbo, run_turbo_with_env, setup, turbo_command,
};

#[test]
fn test_github_actions_grouped_logging_smoke() {
    let tempdir = tempfile::tempdir().unwrap();
    setup::setup_integration_test(tempdir.path(), "ordered", "npm@10.5.0", false).unwrap();

    let output = run_turbo_with_env(
        tempdir.path(),
        &[
            "run",
            "build",
            "--force",
            "--log-prefix=task",
            "--filter=util",
        ],
        &[("GITHUB_ACTIONS", "1")],
    );

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("::group::util:build"));
    assert!(stdout.contains("util:build: cache bypass"));
    assert!(stdout.contains("::endgroup::"));

    let output = run_turbo_with_env(tempdir.path(), &["run", "fail"], &[("GITHUB_ACTIONS", "1")]);

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert!(
        stderr.contains("::error::"),
        "stderr should contain ::error:: annotation for GitHub Actions, got: {}",
        &stderr[..stderr.len().min(500)]
    );
}

// --- log-prefix.t ---

#[test]
fn test_log_prefix_modes() {
    let tempdir = tempfile::tempdir().unwrap();
    setup::setup_integration_test(tempdir.path(), "run_logging", "npm@10.5.0", false).unwrap();

    let output = run_turbo(tempdir.path(), &["run", "build", "--log-prefix=none"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("cache miss, executing"));
    assert!(stdout.contains("build-app-a"));
    assert!(!stdout.contains("app-a:build:"));

    let log_spec = turborepo_types::TaskLogSpec::new(
        "app-a",
        turbopath::AnchoredSystemPath::new("app-a").unwrap(),
        "build",
        None,
    );
    let log = std::fs::read_to_string(tempdir.path().join(log_spec.disk_path().as_str())).unwrap();
    assert!(log.contains("build-app-a"));
    assert!(!log.contains("app-a:build:"));
    assert!(!tempdir.path().join("app-a/.turbo").exists());

    let output = run_turbo(tempdir.path(), &["run", "build", "--log-prefix=none"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("cache hit, replaying logs"));
    assert!(stdout.contains("FULL TURBO"));
    assert!(!stdout.contains("app-a:build:"));
}

fn strip_timestamp_prefix(line: &str) -> Option<&str> {
    let rest = line.strip_prefix('[')?;
    let (clock, message) = rest.split_once("] ")?;
    let (hours, rest) = clock.split_once(':')?;
    let (minutes, rest) = rest.split_once(':')?;
    let (seconds, millis) = rest.split_once('.')?;
    let digits = |part: &str, width: usize| {
        part.len() == width && part.bytes().all(|byte| byte.is_ascii_digit())
    };
    (digits(hours, 2) && digits(minutes, 2) && digits(seconds, 2) && digits(millis, 3))
        .then_some(message)
}

#[test]
fn timestamps_mode_prefixes_noninteractive_stream_output() {
    let tempdir = tempfile::tempdir().unwrap();
    setup::setup_integration_test(tempdir.path(), "run_logging", "npm@10.5.0", false).unwrap();

    let output = run_turbo(
        tempdir.path(),
        &[
            "run",
            "build",
            "--force",
            "--filter=app-a",
            "--ui=stream-with-experimental-timestamps",
        ],
    );

    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    assert!(!lines.is_empty(), "run should produce streamed output");
    for line in &lines {
        assert!(
            strip_timestamp_prefix(line).is_some(),
            "expected a timestamp on {line:?}\n{stdout}"
        );
    }

    let status = lines
        .iter()
        .position(|line| line.contains("force executing"))
        .unwrap_or_else(|| panic!("missing cache status in {stdout}"));
    let task_output = lines
        .iter()
        .position(|line| strip_timestamp_prefix(line) == Some("app-a:build: build-app-a"))
        .unwrap_or_else(|| panic!("missing task output in {stdout}"));
    assert!(
        status < task_output,
        "cache status should precede task output in {stdout}"
    );
}

fn clock_millis(line: &str) -> u64 {
    let clock = line.split_once("] ").unwrap().0.trim_start_matches('[');
    let (hours, rest) = clock.split_once(':').unwrap();
    let (minutes, rest) = rest.split_once(':').unwrap();
    let (seconds, millis) = rest.split_once('.').unwrap();
    let field = |value: &str| value.parse::<u64>().unwrap();
    field(hours) * 3_600_000 + field(minutes) * 60_000 + field(seconds) * 1_000 + field(millis)
}

#[test]
fn timestamps_mode_grouped_output_keeps_emission_times() {
    let tempdir = tempfile::tempdir().unwrap();
    let dir = tempdir.path();
    setup::setup_integration_test(dir, "run_logging", "npm@10.5.0", false).unwrap();
    let build = "node -e \"console.log('first'); setTimeout(() => console.log('second'), 200)\"";
    std::fs::write(
        dir.join("app-a/package.json"),
        serde_json::json!({ "name": "app-a", "scripts": { "build": build } }).to_string(),
    )
    .unwrap();
    std::fs::write(dir.join("turbo.json"), r#"{ "tasks": { "build": {} } }"#).unwrap();
    git(dir, &["add", "."]);
    git_commit_staged_if_changed(dir, "add grouped timestamp task");

    let output = run_turbo(
        dir,
        &[
            "run",
            "build",
            "--force",
            "--filter=app-a",
            "--log-order=grouped",
            "--ui=stream-with-experimental-timestamps",
        ],
    );

    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let first = stdout
        .lines()
        .find(|line| strip_timestamp_prefix(line) == Some("app-a:build: first"))
        .unwrap_or_else(|| panic!("missing first line in {stdout}"));
    let second = stdout
        .lines()
        .find(|line| strip_timestamp_prefix(line) == Some("app-a:build: second"))
        .unwrap_or_else(|| panic!("missing second line in {stdout}"));
    let gap = clock_millis(second)
        .wrapping_sub(clock_millis(first))
        .wrapping_rem(86_400_000);
    assert!(
        gap >= 100,
        "grouped lines should keep their emission gap, got {gap}ms in {stdout}"
    );
}

#[test]
fn timestamps_mode_keeps_existing_turbo_json_spelling() {
    let tempdir = tempfile::tempdir().unwrap();
    setup::setup_integration_test(tempdir.path(), "run_logging", "npm@10.5.0", false).unwrap();

    let turbo_json_path = tempdir.path().join("turbo.json");
    let mut turbo_json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&turbo_json_path).unwrap()).unwrap();
    turbo_json["ui"] = "stream-with-experimental-timestamps".into();
    std::fs::write(
        &turbo_json_path,
        serde_json::to_string_pretty(&turbo_json).unwrap(),
    )
    .unwrap();

    let config_dir = tempfile::tempdir().unwrap();
    let mut cmd = turbo_command(tempdir.path());
    cmd.env("TURBO_CONFIG_DIR_PATH", config_dir.path())
        .env_remove("NO_COLOR")
        .args(["run", "build", "--force", "--filter=app-a"]);
    let output = cmd.output().unwrap();

    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout
            .lines()
            .any(|line| strip_timestamp_prefix(line) == Some("app-a:build: build-app-a")),
        "turbo.json ui spelling should enable timestamps, got: {stdout}"
    );
}

// --- https://github.com/vercel/turborepo/issues/15033 ---

#[test]
fn test_no_color_strips_task_output_live_and_replayed() {
    let tempdir = tempfile::tempdir().unwrap();
    let dir = tempdir.path();
    setup::setup_integration_test(dir, "run_logging", "npm@10.5.0", false).unwrap();
    let paint = "node -e \"process.stdout.write('color=' + (process.env.FORCE_COLOR ? \
                 '\\x1b[31mred\\x1b[39m' : 'plain') + '\\n')\"";
    std::fs::write(
        dir.join("app-a/package.json"),
        serde_json::json!({ "name": "app-a", "scripts": { "paint": paint } }).to_string(),
    )
    .unwrap();
    std::fs::write(dir.join("turbo.json"), r#"{ "tasks": { "paint": {} } }"#).unwrap();
    git(dir, &["add", "."]);
    git_commit_staged_if_changed(dir, "add paint task");

    let paint_line = |extra_args: &[&str], env: &[(&str, &str)]| {
        let mut cmd = turbo_command(dir);
        cmd.env_remove("FORCE_COLOR").env_remove("NO_COLOR");
        cmd.args(["run", "paint", "--filter=app-a", "--ui=stream"]);
        cmd.args(extra_args).envs(env.iter().copied());
        let output = cmd.output().unwrap();
        assert!(output.status.success(), "{output:?}");
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        let line = stdout
            .lines()
            .find(|line| line.contains("color=") && !line.contains("node -e"))
            .unwrap_or_else(|| panic!("no color= line in {stdout}"))
            .to_owned();
        (stdout.contains("cache hit, replaying logs"), line)
    };

    let (hit, line) = paint_line(&[], &[("FORCE_COLOR", "3")]);
    assert!(!hit);
    assert!(line.ends_with("color=\x1b[31mred\x1b[39m"), "{line:?}");

    let (hit, line) = paint_line(&["--no-color"], &[]);
    assert!(hit);
    assert_eq!(line, "app-a:paint: color=red");

    let (hit, line) = paint_line(&[], &[("NO_COLOR", "1")]);
    assert!(hit);
    assert_eq!(line, "app-a:paint: color=red");

    // Without a request for no color, the replay keeps the recorded codes.
    let (hit, line) = paint_line(&[], &[]);
    assert!(hit);
    assert!(line.ends_with("color=\x1b[31mred\x1b[39m"), "{line:?}");

    // Live output is stripped too, even when the task emits color.
    let (hit, line) = paint_line(&["--no-color", "--force"], &[("FORCE_COLOR", "3")]);
    assert!(!hit);
    assert_eq!(line, "app-a:paint: color=red");
}

#[test]
fn remote_cache_warning_redacts_api_url_credentials_in_stream_and_json_output() {
    let tempdir = tempfile::tempdir().unwrap();
    setup::setup_integration_test(tempdir.path(), "run_logging", "npm@10.5.0", false).unwrap();

    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    let port = listener.local_addr().expect("read listener addr").port();
    std::thread::spawn(move || {
        use std::io::Write as _;
        for mut stream in listener.incoming().flatten() {
            let _ = stream.write_all(
                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
        }
    });
    let api_url = format!(
        "http://cache-user:cache-password@127.0.0.1:{port}/team-secret/artifacts?token=query-secret"
    );
    let env = [
        ("TURBO_API", api_url.as_str()),
        ("TURBO_TOKEN", "test-token"),
        ("TURBO_TEAM", "test-team"),
    ];

    for args in [
        &[
            "run",
            "build",
            "--filter=app-a",
            "--cache=local:rw,remote:r",
            "--ui=stream",
        ][..],
        &[
            "run",
            "build",
            "--filter=app-a",
            "--cache=local:rw,remote:r",
            "--json",
        ][..],
    ] {
        let output = run_turbo_with_env(tempdir.path(), args, &env);
        assert!(output.status.success(), "{output:?}");
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            text.contains("Remote caching unavailable (Could not connect to")
                && text.contains(&format!("http://127.0.0.1:{port}")),
            "expected sanitized remote cache warning, got: {text}"
        );
        for secret in [
            "cache-user",
            "cache-password",
            "team-secret",
            "query-secret",
        ] {
            assert!(!text.contains(secret), "leaked {secret}: {text}");
        }
    }
}
