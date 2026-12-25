#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]

use crate::common::turbo_command;

/// The version the binary reports, so a success case can name it exactly.
fn version() -> String {
    std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../version.txt"))
        .map(|contents| {
            contents
                .lines()
                .next()
                .unwrap_or_default()
                .trim()
                .to_owned()
        })
        .unwrap()
}

#[test]
fn a_successful_invocation_answers_on_stdout_and_exits_zero() {
    let tempdir = tempfile::tempdir().unwrap();
    // Start-up reads the verbosity and the parse answers `--version`, which
    // returns before inference, hand-off, or any repository work.
    let output = turbo_command(tempdir.path())
        .args(["--verbosity=1", "--version"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), version());
    assert!(
        output.stderr.is_empty(),
        "expected no stderr, got: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[cfg(unix)]
#[test]
fn a_bare_invocation_named_config_reports_help_instead_of_crashing() {
    use std::os::unix::process::CommandExt;

    // `exec -a config turbo` hands the binary one word, its own program name,
    // and no arguments. The trailing `config` question needs a word before it.
    let tempdir = tempfile::tempdir().unwrap();
    let mut command = turborepo_testkit::turbo_command(tempdir.path()).unwrap();
    command.arg0("config");
    let output = command.output().unwrap();
    assert_eq!(output.status.code(), Some(1));

    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!combined.contains("crashed"), "{combined}");
    assert!(combined.contains("Usage: turbo"), "{combined}");
}

#[test]
fn test_cwd_no_value() {
    let tempdir = tempfile::tempdir().unwrap();
    let output = turbo_command(tempdir.path())
        .args(["foo", "bar", "--cwd"])
        .output()
        .unwrap();
    // Start-up refuses the line before inference or a hand-off, and writes
    // nothing to stdout.
    assert_eq!(output.status.code(), Some(1));
    assert!(
        output.stdout.is_empty(),
        "expected no stdout, got: {}",
        String::from_utf8_lossy(&output.stdout)
    );

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("No value assigned to `--cwd` flag"),
        "expected empty cwd error, got: {stderr}"
    );
    assert!(
        stderr.contains("foo bar --cwd"),
        "expected the command line in the diagnostic, got: {stderr}"
    );
}

#[cfg(unix)]
#[test]
fn non_utf8_arguments_never_crash_the_shim() {
    use std::{ffi::OsString, os::unix::ffi::OsStringExt};

    let tempdir = tempfile::tempdir().unwrap();
    let bad = OsString::from_vec(vec![b'a', 0xff]);
    for (args, expected) in [
        // Forwarded arguments reach the CLI parser intact instead of panicking.
        (
            vec!["run".into(), "build".into(), "--".into(), bad.clone()],
            None,
        ),
        (vec!["run".into(), bad.clone()], Some("must be valid UTF-8")),
        // Diagnostics that echo the command line stay lossy, not fatal.
        (
            vec!["--cwd".into(), "--".into(), bad.clone()],
            Some("No value assigned to `--cwd` flag"),
        ),
    ] {
        let output = turbo_command(tempdir.path()).args(&args).output().unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{args:?}: {stderr}");
        assert!(!stderr.contains("crashed"), "{args:?}: {stderr}");
        if let Some(expected) = expected {
            assert!(stderr.contains(expected), "{args:?}: {stderr}");
        }
    }
}

#[test]
fn test_multiple_cwd_flags() {
    let tempdir = tempfile::tempdir().unwrap();
    let output = turbo_command(tempdir.path())
        .args([
            "--cwd", "foo", "--cwd", "--bar", "--cwd", "baz", "--cwd", "qux",
        ])
        .output()
        .unwrap();
    assert!(!output.status.success());

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("cannot have multiple `--cwd` flags"),
        "expected multiple cwd error, got: {stderr}"
    );
}
