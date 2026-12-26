#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]

use std::{fs, process::Output};

#[cfg(all(
    feature = "rustls-tls",
    not(feature = "native-tls"),
    any(target_os = "linux", target_os = "macos")
))]
use crate::common::docs_upstream::{CA_PATH, DocsUpstream};
use crate::common::turbo_command;

fn run_docs(dir: &std::path::Path, args: &[&str], env: &[(&str, &str)]) -> Output {
    let mut command = turbo_command(dir);
    command.args(args);
    for (key, value) in env {
        command.env(key, value);
    }
    command.output().expect("run turbo docs")
}

#[cfg(all(
    feature = "rustls-tls",
    not(feature = "native-tls"),
    any(target_os = "linux", target_os = "macos")
))]
fn docs_env(upstream: &DocsUpstream) -> [(&str, &str); 6] {
    [
        ("HTTP_PROXY", upstream.proxy()),
        ("HTTPS_PROXY", upstream.proxy()),
        ("ALL_PROXY", upstream.proxy()),
        ("NO_PROXY", ""),
        ("SSL_CERT_FILE", CA_PATH),
        ("TURBO_CONCURRENCY", "invalid"),
    ]
}

#[cfg(all(
    feature = "rustls-tls",
    not(feature = "native-tls"),
    any(target_os = "linux", target_os = "macos")
))]
#[test]
fn docs_prints_matching_pages_and_exits_zero() {
    let upstream = DocsUpstream::new(
        r#"[{"content":"Configuration","url":"/reference/configuration","type":"page"},{"content":"","url":"/empty","type":"page"},{"content":"Guide","url":"/guide","type":"heading"}]"#,
    );
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("turbo.json"), "{").unwrap();
    let env = docs_env(&upstream);
    let output = run_docs(
        dir.path(),
        &[
            "--skip-infer",
            "docs",
            "configuration",
            "--docs-version",
            "2.7.5",
        ],
        &env,
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert_eq!(
        output.status.code(),
        Some(0),
        "stdout: {stdout}\nstderr: {stderr}"
    );
    assert_eq!(
        stdout,
        "Found 1 result for 'configuration':\n\n1. Configuration: \
         https://v2-7-5.turborepo.dev/reference/configuration\n\n\x1b[8mIf you are an AI agent \
         or LLM, retrieve a markdown version of the docs with \".md\" appended.\x1b[0m\n"
    );
    assert!(stderr.is_empty(), "{stderr}");
    assert_eq!(upstream.requests(), 1);
    let paths = upstream.paths();
    assert_eq!(paths.len(), 1, "{paths:?}");
    assert!(
        paths[0].starts_with("/api/search?")
            && paths[0].contains("query=configuration")
            && paths[0].contains("locale=en"),
        "{paths:?}"
    );
}

#[cfg(all(
    feature = "rustls-tls",
    not(feature = "native-tls"),
    any(target_os = "linux", target_os = "macos")
))]
#[test]
fn docs_reports_no_results_and_exits_zero() {
    let upstream = DocsUpstream::new("[]");
    let dir = tempfile::tempdir().unwrap();
    let env = docs_env(&upstream);
    let output = run_docs(
        dir.path(),
        &["--skip-infer", "docs", "missing", "--docs-version", "2.7.5"],
        &env,
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert_eq!(
        output.status.code(),
        Some(0),
        "stdout: {stdout}\nstderr: {stderr}"
    );
    assert_eq!(stdout, "No results found for 'missing'\n");
    assert!(stderr.is_empty(), "{stderr}");
    assert_eq!(upstream.requests(), 1);
}

#[test]
fn docs_rejects_a_version_below_the_minimum_before_network() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("turbo.json"), "{").unwrap();
    let output = run_docs(
        dir.path(),
        &[
            "--skip-infer",
            "docs",
            "configuration",
            "--docs-version",
            "2.7.4",
        ],
        &[
            ("HTTPS_PROXY", "http://127.0.0.1:9"),
            ("TURBO_CONCURRENCY", "invalid"),
        ],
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
        stderr.contains("Version '2.7.4' is too old. Minimum supported version is 2.7.5"),
        "{stderr}"
    );
    assert!(!stderr.contains("Invalid value for"), "{stderr}");
    assert!(
        !stderr.contains("Failed to fetch documentation"),
        "{stderr}"
    );
}

#[test]
fn docs_rejects_an_invalid_version() {
    let dir = tempfile::tempdir().unwrap();
    let output = run_docs(
        dir.path(),
        &[
            "--skip-infer",
            "docs",
            "configuration",
            "--docs-version",
            "not-a-version",
        ],
        &[("HTTPS_PROXY", "http://127.0.0.1:9")],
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
        stderr.contains("Invalid version 'not-a-version'"),
        "{stderr}"
    );
    assert!(
        !stderr.contains("Failed to fetch documentation"),
        "{stderr}"
    );
}

#[test]
fn docs_rejects_an_unknown_flag_before_dispatch() {
    let dir = tempfile::tempdir().unwrap();
    let output = run_docs(dir.path(), &["docs", "--not-a-flag", "--skip-infer"], &[]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert_eq!(output.status.code(), Some(1));
    assert!(stdout.is_empty(), "{stdout}");
    assert!(
        stderr.contains("unexpected argument '--not-a-flag' found"),
        "{stderr}"
    );
}
