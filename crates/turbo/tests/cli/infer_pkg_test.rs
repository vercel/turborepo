#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]

use crate::common::{run_turbo, setup};

fn get_packages(output: &std::process::Output) -> Vec<String> {
    let json: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("expected valid JSON from --dry=json");
    let mut pkgs: Vec<String> = json["packages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    pkgs.sort();
    pkgs
}

#[test]
fn test_cli_package_inference_invocation_context() {
    let tempdir = tempfile::tempdir().unwrap();
    setup::setup_integration_test(tempdir.path(), "basic_monorepo", "npm@10.5.0", false).unwrap();

    let packages_dir = tempdir.path().join("packages");
    let util_dir = tempdir.path().join("packages/util");

    // Actual cwd at repository root includes all packages.
    let output = run_turbo(tempdir.path(), &["build", "--dry=json"]);
    assert!(output.status.success());
    assert_eq!(get_packages(&output), vec!["another", "my-app", "util"]);

    // Actual cwd at an intermediate workspace directory anchors relative filters.
    let output = run_turbo(&packages_dir, &["build", "--dry=json", "-F", "../apps/*"]);
    assert!(output.status.success());
    assert_eq!(get_packages(&output), vec!["my-app"]);

    // Actual cwd inside a package scopes execution to that package.
    let output = run_turbo(&util_dir, &["build", "--dry=json"]);
    assert!(output.status.success());
    assert_eq!(get_packages(&output), vec!["util"]);

    // Parent-relative glob from inside a package intersects with inferred package
    // scope.
    let output = run_turbo(&util_dir, &["build", "--dry=json", "-F", "../*"]);
    assert!(output.status.success());
    assert_eq!(get_packages(&output), vec!["util"]);

    // Explicit name glob from inside a package bypasses inferred package scope.
    let output = run_turbo(&util_dir, &["build", "--dry=json", "-F", "*nother"]);
    assert!(output.status.success());
    assert_eq!(get_packages(&output), vec!["another"]);

    // Explicit --cwd overrides package inference from the invocation cwd.
    let output = run_turbo(&util_dir, &["build", "--cwd=../..", "--dry=json"]);
    assert!(output.status.success());
    assert_eq!(get_packages(&output), vec!["another", "my-app", "util"]);

    // Actual cwd reached through a symlink resolves to the target package.
    #[cfg(unix)]
    {
        let symlink_dir = tempdir.path().join("util-link");
        std::os::unix::fs::symlink(&util_dir, &symlink_dir).unwrap();
        let output = run_turbo(&symlink_dir, &["build", "--dry=json"]);
        assert!(output.status.success());
        assert_eq!(get_packages(&output), vec!["util"]);
    }
}
