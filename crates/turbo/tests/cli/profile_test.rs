#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]

use std::fs;

use crate::common::{run_turbo, run_turbo_with_env, setup};

fn setup_and_run(args: &[&str]) -> (tempfile::TempDir, std::process::Output) {
    let tempdir = tempfile::tempdir().unwrap();
    setup::setup_integration_test(tempdir.path(), "basic_monorepo", "npm@10.5.0", false).unwrap();
    let output = run_turbo(tempdir.path(), args);
    assert!(output.status.success());
    (tempdir, output)
}

fn assert_valid_trace_and_markdown(dir: &std::path::Path, trace_name: &str) {
    let trace_path = dir.join(trace_name);
    assert!(trace_path.exists(), "{trace_name} should exist");
    let trace_contents = fs::read_to_string(&trace_path).unwrap();
    let _: serde_json::Value =
        serde_json::from_str(&trace_contents).expect("trace file should be valid JSON");
    assert!(
        trace_contents.contains(r#""name":"resolve_remote_cache_status""#),
        "expected profile to cover remote cache status resolution"
    );
    assert!(
        trace_contents.contains(r#""name":"log_flush""#),
        "expected profile to cover log flushing"
    );
    assert!(
        trace_contents.contains(r#""name":"signal_handler_close""#),
        "expected profile to cover signal handler shutdown"
    );

    let md_path = dir.join(format!("{trace_name}.md"));
    assert!(md_path.exists(), "{trace_name}.md should exist");
    let md_contents = fs::read_to_string(&md_path).unwrap();
    assert!(
        md_contents.starts_with("# CPU Profile"),
        "expected markdown to start with '# CPU Profile'"
    );
    assert!(
        md_contents.contains("Hot Functions"),
        "expected 'Hot Functions' section in profile"
    );
    assert!(
        md_contents.contains("Call Tree"),
        "expected 'Call Tree' section in profile"
    );
}

fn assert_default_profile_files_exist(dir: &std::path::Path) {
    let entries: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().starts_with("profile."))
        .collect();
    let trace_files: Vec<_> = entries
        .iter()
        .filter(|e| !e.file_name().to_string_lossy().ends_with(".md"))
        .collect();
    let md_files: Vec<_> = entries
        .iter()
        .filter(|e| e.file_name().to_string_lossy().ends_with(".md"))
        .collect();
    assert_eq!(
        trace_files.len(),
        1,
        "expected exactly one trace file, got: {trace_files:?}"
    );
    assert_eq!(
        md_files.len(),
        1,
        "expected exactly one .md file, got: {md_files:?}"
    );
}

#[test]
fn test_profile_generates_valid_trace() {
    let (tempdir, _) = setup_and_run(&["build", "--profile=build.trace"]);
    assert_valid_trace_and_markdown(tempdir.path(), "build.trace");
}

#[test]
fn test_profile_before_the_command_generates_the_same_trace() {
    // A run flag may come before the command. Start-up reads the line the parse
    // reads, so this placement still writes the profile.
    let (tempdir, _) = setup_and_run(&["--profile=leading.trace", "build"]);
    assert_valid_trace_and_markdown(tempdir.path(), "leading.trace");
}

#[test]
fn test_profile_on_a_task_named_trace_generates_the_trace() {
    // With the gate off, `turbo trace` is a task named trace. Start-up reads the
    // line the parse reads, so the profile it was asked for still appears.
    let tempdir = tempfile::tempdir().unwrap();
    setup::setup_integration_test(tempdir.path(), "basic_monorepo", "npm@10.5.0", false).unwrap();
    let output = run_turbo_with_env(
        tempdir.path(),
        &["trace", "--profile=trace.trace"],
        &[("TURBO_EXPERIMENTAL_TRACE", "0")],
    );
    assert_eq!(output.status.code(), Some(1));
    let trace_path = tempdir.path().join("trace.trace");
    assert!(trace_path.exists(), "trace.trace should exist");
    let trace_contents = fs::read_to_string(&trace_path).unwrap();
    let _: serde_json::Value =
        serde_json::from_str(&trace_contents).expect("trace file should be valid JSON");
}

#[test]
fn test_profile_on_the_configuration_question_generates_the_trace() {
    // `turbo --concurrency=5 --profile=cfg.trace config` asks for the
    // configuration the run would use. Start-up reads the line the parse reads,
    // so the profile it was asked for still appears.
    let tempdir = tempfile::tempdir().unwrap();
    setup::setup_integration_test(tempdir.path(), "basic_monorepo", "npm@10.5.0", false).unwrap();
    let output = run_turbo(
        tempdir.path(),
        &["--concurrency=5", "--profile=cfg.trace", "config"],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let trace_path = tempdir.path().join("cfg.trace");
    assert!(trace_path.exists(), "cfg.trace should exist");
    let trace_contents = fs::read_to_string(&trace_path).unwrap();
    let _: serde_json::Value =
        serde_json::from_str(&trace_contents).expect("trace file should be valid JSON");
}

#[test]
fn test_profile_default_filename() {
    let (tempdir, _) = setup_and_run(&["build", "--profile"]);
    assert_default_profile_files_exist(tempdir.path());
}

#[test]
fn test_anon_profile_generates_valid_trace() {
    let (tempdir, _) = setup_and_run(&["build", "--anon-profile=anon.trace"]);
    assert_valid_trace_and_markdown(tempdir.path(), "anon.trace");
}

#[test]
fn test_anon_profile_default_filename() {
    let (tempdir, _) = setup_and_run(&["build", "--anon-profile"]);
    assert_default_profile_files_exist(tempdir.path());
}

#[test]
fn test_profile_does_not_record_environment_values() {
    let tempdir = tempfile::tempdir().unwrap();
    setup::setup_integration_test(tempdir.path(), "basic_monorepo", "npm@10.5.0", false).unwrap();

    const SENTINEL: &str = "sentinel-profile-environment-secret";
    for (args, trace_name) in [
        (
            &["build", "--dry=json", "--profile=dry.trace"][..],
            "dry.trace",
        ),
        (
            &["build", "--summarize", "--profile=summary.trace"][..],
            "summary.trace",
        ),
    ] {
        let output = run_turbo_with_env(
            tempdir.path(),
            args,
            &[("UNRELATED_PROFILE_SECRET", SENTINEL)],
        );
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );

        let trace_path = tempdir.path().join(trace_name);
        assert!(trace_path.exists(), "{trace_name} should exist");
        let trace_contents = fs::read_to_string(&trace_path).unwrap();
        let _: serde_json::Value =
            serde_json::from_str(&trace_contents).expect("trace file should be valid JSON");
        assert!(
            !trace_contents.contains(SENTINEL),
            "{trace_name} recorded an environment variable value"
        );
    }
}

#[test]
fn test_profile_no_tasks_generates_markdown() {
    let tempdir = tempfile::tempdir().unwrap();
    setup::setup_integration_test(tempdir.path(), "basic_monorepo", "npm@10.5.0", false).unwrap();
    let output = run_turbo(tempdir.path(), &["run", "--profile=no-tasks.trace"]);
    assert_eq!(output.status.code(), Some(1));

    let trace_path = tempdir.path().join("no-tasks.trace");
    assert!(trace_path.exists(), "no-tasks.trace should exist");
    let trace_contents = fs::read_to_string(&trace_path).unwrap();
    let _: serde_json::Value =
        serde_json::from_str(&trace_contents).expect("trace file should be valid JSON");

    let md_path = tempdir.path().join("no-tasks.trace.md");
    assert!(md_path.exists(), "no-tasks.trace.md should exist");
}
