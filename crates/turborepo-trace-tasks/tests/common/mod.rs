//! Test support shared by the task-source integration tests.
// Test code: helpers outside `#[test]` functions unwrap and expect as the tests do.
#![allow(dead_code, clippy::unwrap_used, clippy::expect_used)]

use std::path::Path;

use turborepo_trace_tasks::sources::Workspace;

/// The fixture repository's workspace, from the member directories its
/// manifests declare.
pub(crate) fn workspace(root: &Path) -> Workspace {
    let mut ws =
        Workspace::from_roots(root, turborepo_trace_testkit::declared_workspace_dirs(root));
    ws.model = turborepo_trace_testkit::repo_model(root);
    ws
}
