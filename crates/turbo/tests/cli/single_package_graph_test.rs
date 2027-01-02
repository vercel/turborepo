#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]

use std::fs;

use crate::common::{run_turbo, setup};

#[test]
fn test_single_package_graph_stdout_and_dot_file() {
    let tempdir = tempfile::tempdir().unwrap();
    setup::setup_integration_test(tempdir.path(), "single_package", "npm@10.5.0", false).unwrap();

    let stdout_output = run_turbo(tempdir.path(), &["run", "test", "--graph"]);
    assert!(stdout_output.status.success());

    let stdout = String::from_utf8_lossy(&stdout_output.stdout);
    assert!(stdout.contains("digraph {"));
    assert!(
        stdout.contains(r#""[root] test" -> "[root] build""#),
        "expected test -> build edge, got: {stdout}"
    );
    assert!(
        stdout.contains(r#""[root] build" -> "[root] ___ROOT___""#),
        "expected build -> ROOT edge, got: {stdout}"
    );
    assert!(
        !stdout.contains("//#build") && !stdout.contains("//#test"),
        "single-package graph should use unqualified task labels, got: {stdout}"
    );

    let file_output = run_turbo(tempdir.path(), &["build", "--graph=graph.dot"]);
    assert!(file_output.status.success());

    let dot = fs::read_to_string(tempdir.path().join("graph.dot")).unwrap();
    assert!(dot.contains("digraph {"));
    assert!(dot.contains(r#""[root] build" -> "[root] ___ROOT___""#));
}
