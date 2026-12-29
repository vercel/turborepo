#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]

use crate::common::{run_turbo_with_env, setup};

fn setup_basic(dir: &std::path::Path) {
    setup::setup_integration_test(dir, "basic_monorepo", "npm@10.5.0", false).unwrap();
}

#[test]
fn test_thash_env_var_does_not_break_graph() {
    let tempdir = tempfile::tempdir().unwrap();
    setup_basic(tempdir.path());

    let output = run_turbo_with_env(
        tempdir.path(),
        &["run", "build", "--filter=util", "--graph"],
        &[("SOMETHING_THASH_YES", "hi")],
    );
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("digraph {"),
        "expected DOT graph output, got: {stdout}"
    );
}
