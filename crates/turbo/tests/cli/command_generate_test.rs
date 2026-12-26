#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]

use std::{
    fs,
    path::{Path, PathBuf},
    process::Output,
};

use crate::common::{setup::prepend_to_path, turbo_command};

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

fn setup_repo(dir: &Path) {
    fs::write(
        dir.join("package.json"),
        r#"{"name":"generate-fixture","packageManager":"npm@10.5.0"}"#,
    )
    .unwrap();
}

fn run_generate(repo: &Path, args: &[&str], env: &[(&str, &str)]) -> Output {
    let config = tempfile::tempdir().unwrap();
    let mut command = turbo_command(repo);
    command
        .env("HOME", config.path())
        .env("XDG_CONFIG_HOME", config.path())
        .env("TURBO_CONFIG_DIR_PATH", config.path())
        .env("VERCEL_CONFIG_DIR_PATH", config.path())
        .arg("--skip-infer");
    for variable in AGENT_ENV {
        command.env_remove(variable);
    }
    for (key, value) in env {
        command.env(key, value);
    }
    command.args(args);
    command.output().expect("run turbo generate")
}

#[cfg(unix)]
fn write_fake_npx(dir: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;

    let bin = dir.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let npx = bin.join("npx");
    fs::write(
        &npx,
        r#"#!/bin/sh
if [ -n "$GENERATE_ARGS_FILE" ]; then
  : > "$GENERATE_ARGS_FILE"
  for arg in "$@"; do
    printf '%s\n' "$arg" >> "$GENERATE_ARGS_FILE"
  done
fi
printf 'generator stdout\n'
printf 'generator stderr\n' >&2
exit "${GENERATE_EXIT:-0}"
"#,
    )
    .unwrap();
    fs::set_permissions(&npx, fs::Permissions::from_mode(0o755)).unwrap();
    bin
}

#[cfg(unix)]
fn captured_args(path: &Path) -> Vec<String> {
    fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect()
}

#[cfg(unix)]
#[test]
fn generate_runs_with_supported_flags_without_resolving_configuration() {
    let dir = tempfile::tempdir().unwrap();
    setup_repo(dir.path());
    fs::write(dir.path().join("turbo.json"), "{").unwrap();
    let args_file = dir.path().join("generate-args");
    let bin = write_fake_npx(dir.path());
    let path = prepend_to_path(&bin);

    let output = run_generate(
        dir.path(),
        &[
            "generate",
            "--tag",
            "9.9.9",
            "my-generator",
            "--config",
            "gen-config",
            "--root",
            "repo-root",
            "--args",
            "first",
            "--args",
            "second",
        ],
        &[
            ("PATH", &path),
            ("GENERATE_ARGS_FILE", args_file.to_str().unwrap()),
            ("TURBO_CONCURRENCY", "invalid"),
        ],
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert_eq!(
        output.status.code(),
        Some(0),
        "stdout: {stdout}\nstderr: {stderr}"
    );
    assert_eq!(stdout, "generator stdout\n");
    assert_eq!(stderr, "generator stderr\n");

    let args = captured_args(&args_file);
    assert_eq!(
        &args[..5],
        ["--yes", "@turbo/gen@9.9.9", "raw", "run", "--json"]
    );
    let payload: serde_json::Value = serde_json::from_str(&args[5]).unwrap();
    assert_eq!(payload["generator_name"], "my-generator");
    assert_eq!(payload["config"], "gen-config");
    assert_eq!(payload["root"], "repo-root");
    assert_eq!(payload["args"], serde_json::json!(["first", "second"]));
    assert!(payload.get("repo_description").is_some());
}

#[cfg(unix)]
#[test]
fn generate_workspace_subcommand_passes_workspace_arguments() {
    let dir = tempfile::tempdir().unwrap();
    setup_repo(dir.path());
    let args_file = dir.path().join("generate-args");
    let bin = write_fake_npx(dir.path());
    let path = prepend_to_path(&bin);

    let output = run_generate(
        dir.path(),
        &[
            "generate",
            "--tag",
            "1.2.3",
            "workspace",
            "--name",
            "new-package",
            "--empty",
        ],
        &[
            ("PATH", &path),
            ("GENERATE_ARGS_FILE", args_file.to_str().unwrap()),
        ],
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert_eq!(
        output.status.code(),
        Some(0),
        "stdout: {stdout}\nstderr: {stderr}"
    );
    assert_eq!(stdout, "generator stdout\n");
    assert_eq!(stderr, "generator stderr\n");

    let args = captured_args(&args_file);
    assert_eq!(
        &args[..5],
        ["--yes", "@turbo/gen@1.2.3", "raw", "workspace", "--json"]
    );
    let payload: serde_json::Value = serde_json::from_str(&args[5]).unwrap();
    assert_eq!(payload["name"], "new-package");
    assert_eq!(payload["empty"], true);
}

#[cfg(unix)]
#[test]
fn generate_propagates_the_generator_exit_code_and_output() {
    let dir = tempfile::tempdir().unwrap();
    setup_repo(dir.path());
    let bin = write_fake_npx(dir.path());
    let path = prepend_to_path(&bin);

    let output = run_generate(
        dir.path(),
        &["generate", "--tag", "1.2.3"],
        &[("PATH", &path), ("GENERATE_EXIT", "7")],
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert_eq!(
        output.status.code(),
        Some(7),
        "stdout: {stdout}\nstderr: {stderr}"
    );
    assert_eq!(stdout, "generator stdout\n");
    assert_eq!(stderr, "generator stderr\n");
}

#[test]
fn generate_reports_a_missing_package_manager() {
    let dir = tempfile::tempdir().unwrap();
    setup_repo(dir.path());
    let empty_bin = dir.path().join("empty-bin");
    fs::create_dir_all(&empty_bin).unwrap();

    let output = run_generate(
        dir.path(),
        &["generate", "--tag", "1.2.3"],
        &[("PATH", empty_bin.to_str().unwrap())],
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert_eq!(
        output.status.code(),
        Some(1),
        "stdout: {stdout}\nstderr: {stderr}"
    );
    assert!(stdout.is_empty(), "{stdout}");
    assert!(
        stderr.contains("Unable to run generate - missing requirements (npx)"),
        "expected missing package manager error, got: {stderr}"
    );
}

#[test]
fn generate_help_exits_before_dispatch() {
    let dir = tempfile::tempdir().unwrap();
    let output = run_generate(dir.path(), &["generate", "--help"], &[]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert_eq!(
        output.status.code(),
        Some(0),
        "stdout: {stdout}\nstderr: {stderr}"
    );
    assert!(stdout.contains("Usage:"), "{stdout}");
    assert!(stderr.is_empty(), "{stderr}");
}

#[test]
fn generate_rejects_an_unknown_flag_before_dispatch() {
    let dir = tempfile::tempdir().unwrap();
    let output = run_generate(dir.path(), &["generate", "--not-a-flag"], &[]);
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
    assert!(
        !stderr.contains("Unable to run generate"),
        "command ran after parse failure: {stderr}"
    );
}
