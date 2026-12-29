#![allow(clippy::unwrap_used, clippy::expect_used)]
#![allow(clippy::disallowed_methods)]

use std::path::PathBuf;

pub(crate) fn harness() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_trace_test_harness"))
}

#[allow(dead_code)]
pub(crate) fn outside_tmp() -> PathBuf {
    let in_a_package =
        |d: &std::path::Path| d.ancestors().any(|a| a.join("package.json").is_file());
    let target = PathBuf::from(env!("CARGO_TARGET_TMPDIR"));
    if !in_a_package(&target) {
        return target;
    }
    let home = std::env::var_os("HOME").map(PathBuf::from).expect("HOME");
    let dir = home.join(".cache/turborepo-trace-tests");
    assert!(
        !in_a_package(&dir),
        "{} is below a package.json",
        dir.display()
    );
    std::fs::create_dir_all(&dir).expect("create the test directory");
    dir
}
