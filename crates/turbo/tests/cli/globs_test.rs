#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]

use std::fs;

use crate::common::{run_turbo, setup};

#[test]
fn test_input_directory_glob_causes_cache_miss() {
    let tempdir = tempfile::tempdir().unwrap();
    setup::setup_integration_test(tempdir.path(), "dir_globs", "npm@10.5.0", false).unwrap();

    let output1 = run_turbo(
        tempdir.path(),
        &["build", "--filter=util", "--output-logs=hash-only"],
    );
    assert!(output1.status.success());
    let stdout1 = String::from_utf8_lossy(&output1.stdout);
    assert!(stdout1.contains("cache miss"));

    fs::write(tempdir.path().join("packages/util/src/oops.txt"), "").unwrap();

    let output2 = run_turbo(
        tempdir.path(),
        &["build", "--filter=util", "--output-logs=hash-only"],
    );
    assert!(output2.status.success());
    let stdout2 = String::from_utf8_lossy(&output2.stdout);
    assert!(
        stdout2.contains("cache miss"),
        "expected cache miss after adding file, got: {stdout2}"
    );

    let hello = fs::read_to_string(tempdir.path().join("packages/util/dist/hello.txt")).unwrap();
    assert!(hello.contains("world"));

    fs::remove_file(tempdir.path().join("packages/util/dist/hello.txt")).unwrap();

    let output3 = run_turbo(
        tempdir.path(),
        &["build", "--filter=util", "--output-logs=hash-only"],
    );
    assert!(output3.status.success());
    let stdout3 = String::from_utf8_lossy(&output3.stdout);
    assert!(
        stdout3.contains("cache hit"),
        "expected cache hit, got: {stdout3}"
    );

    let hello_restored =
        fs::read_to_string(tempdir.path().join("packages/util/dist/hello.txt")).unwrap();
    assert!(hello_restored.contains("world"));
}
