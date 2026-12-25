#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]

use std::fs;

use crate::common::{git, run_turbo, setup};

/// This test validates that running turbo from within a package subdirectory
/// correctly infers the package scope. We use `current_dir` to simulate
/// invoking turbo from packages/util.
#[test]
fn test_package_inference_from_subdirectory() {
    let tempdir = tempfile::tempdir().unwrap();
    setup::setup_integration_test(tempdir.path(), "basic_monorepo", "npm@10.5.0", false).unwrap();

    let util_dir = tempdir.path().join("packages/util");
    let output = run_turbo(&util_dir, &["build"]);
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("Packages in scope: util"),
        "expected only util in scope when run from packages/util, got: {stdout}"
    );
    assert!(stdout.contains("1 successful, 1 total"));
}

#[test]
fn test_affected_from_subdirectory_propagates_upstream_changes() {
    let tempdir = tempfile::tempdir().unwrap();
    let root = tempdir.path();
    setup::setup_integration_test(root, "basic_monorepo", "npm@10.5.0", false).unwrap();
    git(root, &["checkout", "-b", "my-branch"]);

    fs::write(root.join("packages/util/changed.txt"), "changed").unwrap();
    fs::write(root.join("packages/another/changed.txt"), "changed").unwrap();

    let dry_packages = |cwd: &std::path::Path, args: &[&str]| -> Vec<String> {
        let output = run_turbo(cwd, args);
        assert!(
            output.status.success(),
            "turbo failed in {}: {}",
            cwd.display(),
            String::from_utf8_lossy(&output.stderr)
        );
        let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        json["packages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|pkg| pkg.as_str().unwrap().to_string())
            .collect()
    };

    let my_app_dir = root.join("apps/my-app");
    assert_eq!(
        dry_packages(&my_app_dir, &["run", "build", "--affected", "--dry=json"]),
        vec!["my-app"]
    );
    assert_eq!(
        dry_packages(
            &root.join("apps"),
            &["run", "build", "--affected", "--dry=json"]
        ),
        vec!["my-app"]
    );
    assert_eq!(
        dry_packages(
            &my_app_dir,
            &["run", "build", "--affected", "--filter=util", "--dry=json"]
        ),
        vec!["util"]
    );
    assert_eq!(
        dry_packages(
            &root.join("packages/another"),
            &[
                "run",
                "build",
                "--affected",
                "--filter=my-app",
                "--dry=json"
            ]
        ),
        vec!["my-app"]
    );
}
