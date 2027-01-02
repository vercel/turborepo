#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]

use std::fs;

use crate::common::{combined_output, git, run_turbo, setup};

fn setup_with_turbo_json(dir: &std::path::Path, turbo_json: &str) {
    setup::setup_integration_test(dir, "basic_monorepo", "npm@10.5.0", false).unwrap();
    fs::write(dir.join("turbo.json"), turbo_json).unwrap();
    git(
        dir,
        &["commit", "-am", "turbo.json", "--quiet", "--allow-empty"],
    );
}

#[test]
fn test_command_replaces_script() {
    let tempdir = tempfile::tempdir().unwrap();
    setup_with_turbo_json(
        tempdir.path(),
        r#"{
            "futureFlags": { "experimentalTaskCommand": true },
            "tasks": {
                "build": { "outputs": [] },
                "util#build": {
                    "command": [
                        "node",
                        "-e",
                        "console.log(JSON.stringify(process.argv.slice(1)))",
                        "from-override",
                        "two words"
                    ]
                }
            }
        }"#,
    );

    let output = run_turbo(
        tempdir.path(),
        &[
            "run",
            "build",
            "--filter=util",
            "--",
            "--flag",
            "arg with spaces",
        ],
    );
    let combined = combined_output(&output);
    assert!(output.status.success(), "run failed: {combined}");
    assert!(
        combined.contains(r#"["from-override","two words","--flag","arg with spaces"]"#),
        "override argv and forwarded args should reach the process verbatim: {combined}"
    );
    assert!(
        !combined.contains("echo building"),
        "the package.json script must not run: {combined}"
    );
}

#[test]
fn test_command_defines_task_without_script() {
    let tempdir = tempfile::tempdir().unwrap();
    setup_with_turbo_json(
        tempdir.path(),
        r#"{
            "futureFlags": { "experimentalTaskCommand": true },
            "tasks": {
                "util#saluton": {
                    "command": [
                        "node",
                        "-e",
                        "console.log(JSON.stringify(process.argv.slice(1)))",
                        "saluton-mondo"
                    ]
                }
            }
        }"#,
    );

    let output = run_turbo(
        tempdir.path(),
        &[
            "run",
            "saluton",
            "--filter=util",
            "--",
            "extra arg",
            "--count=2",
        ],
    );
    let combined = combined_output(&output);
    assert!(output.status.success(), "run failed: {combined}");
    assert!(
        combined.contains(r#"["saluton-mondo","extra arg","--count=2"]"#),
        "command-only task should execute with forwarded argv: {combined}"
    );
}

#[test]
fn test_command_requires_flag() {
    let tempdir = tempfile::tempdir().unwrap();
    setup_with_turbo_json(
        tempdir.path(),
        r#"{
            "tasks": {
                "util#build": { "command": ["echo", "nope"] }
            }
        }"#,
    );

    let output = run_turbo(tempdir.path(), &["run", "build", "--filter=util"]);
    let combined = combined_output(&output);
    assert!(!output.status.success(), "should fail without the flag");
    assert!(
        combined.contains("experimentalTaskCommand"),
        "the error should point at the flag: {combined}"
    );
}

#[test]
fn test_command_propagates_nonzero_exit() {
    let tempdir = tempfile::tempdir().unwrap();
    setup_with_turbo_json(
        tempdir.path(),
        r#"{
            "futureFlags": { "experimentalTaskCommand": true },
            "tasks": {
                "util#fail": { "command": ["node", "-e", "process.exit(7)"] }
            }
        }"#,
    );

    let output = run_turbo(tempdir.path(), &["run", "fail", "--filter=util"]);
    let combined = combined_output(&output);
    assert!(!output.status.success(), "failing command should fail run");
    assert_eq!(
        output.status.code(),
        Some(7),
        "command exit code should propagate through turbo: {combined}"
    );
}
