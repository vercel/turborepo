//! Repository files parsed more than once during a single `turbo` invocation.
//!
//! A command reads `pnpm-workspace.yaml`, and compiles the same workspace
//! globs, several times: repository inference, workspace discovery, and the
//! catalog and `linkWorkspacePackages` lookups. Each entry here is keyed by the
//! exact inputs of its parse and every call reads the file again, so a change
//! on disk is always picked up and only identical work is reused.
//!
//! The cache belongs to the invocation rather than the process, so a long-lived
//! host (the daemon, the language server) starts each request without the
//! previous request's parses.

use std::{fmt, sync::Arc};

use turbopath::AbsoluteSystemPath;

use crate::{
    package_manager::{
        self,
        pnpm::{PnpmWorkspace, PnpmWorkspaceCache},
    },
    workspaces::{self, WorkspaceGlobs, WorkspaceGlobsCache},
};

#[derive(Clone, Default)]
pub struct RepoFiles {
    workspace_globs: Arc<WorkspaceGlobsCache>,
    pnpm_workspace: Arc<PnpmWorkspaceCache>,
}

impl fmt::Debug for RepoFiles {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Cached repository files (such as `pnpm-workspace.yaml`) may contain
        // raw file contents including credentials; never format them into logs
        // or traces.
        f.debug_struct("RepoFiles").finish_non_exhaustive()
    }
}

impl RepoFiles {
    pub fn new() -> Self {
        Self::default()
    }

    /// The workspace globs compiled from these exact pattern lists.
    pub(crate) fn workspace_globs(
        &self,
        inclusions: Vec<String>,
        exclusions: Vec<String>,
    ) -> Result<WorkspaceGlobs, workspaces::Error> {
        self.workspace_globs.workspace_globs(inclusions, exclusions)
    }

    /// The parsed `pnpm-workspace.yaml` at `repo_root`.
    pub(crate) fn pnpm_workspace(
        &self,
        repo_root: &AbsoluteSystemPath,
        workspace_configuration_path: &str,
    ) -> Result<Arc<PnpmWorkspace>, package_manager::Error> {
        self.pnpm_workspace
            .parse(repo_root, workspace_configuration_path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn separate_invocations_do_not_share_a_cache() {
        let first = RepoFiles::new();
        let second = RepoFiles::new();
        assert!(!Arc::ptr_eq(
            &first.workspace_globs,
            &second.workspace_globs
        ));
        assert!(!Arc::ptr_eq(&first.pnpm_workspace, &second.pnpm_workspace));
    }

    #[test]
    fn clones_share_one_cache() {
        let files = RepoFiles::new();
        let clone = files.clone();
        assert!(Arc::ptr_eq(&files.workspace_globs, &clone.workspace_globs));
        assert!(Arc::ptr_eq(&files.pnpm_workspace, &clone.pnpm_workspace));
    }

    #[test]
    fn identical_pnpm_workspace_contents_reuse_one_parse() {
        let temp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(temp.path()).unwrap();
        let path = root.join_component("pnpm-workspace.yaml");
        path.create_with_contents("packages:\n  - \"apps/*\"\n")
            .unwrap();
        let repo_files = RepoFiles::new();
        let first = repo_files
            .pnpm_workspace(root, "pnpm-workspace.yaml")
            .unwrap();
        let again = repo_files
            .pnpm_workspace(root, "pnpm-workspace.yaml")
            .unwrap();
        assert!(Arc::ptr_eq(&first, &again));

        // The file is read on every call, so a change on disk is picked up
        // instead of serving the previous parse.
        path.create_with_contents("packages:\n  - \"libs/*\"\n")
            .unwrap();
        let changed = repo_files
            .pnpm_workspace(root, "pnpm-workspace.yaml")
            .unwrap();
        assert_eq!(changed.packages, vec!["libs/*"]);
        assert!(!Arc::ptr_eq(&first, &changed));
    }

    #[test]
    fn debug_does_not_leak_cached_file_contents() {
        let temp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(temp.path()).unwrap();
        let path = root.join_component("pnpm-workspace.yaml");
        path.create_with_contents("packages:\n  - \"apps/*\"\n# secret-registry-token\n")
            .unwrap();
        let repo_files = RepoFiles::new();
        let _ = repo_files
            .pnpm_workspace(root, "pnpm-workspace.yaml")
            .unwrap();
        let formatted = format!("{repo_files:?}");
        assert!(!formatted.contains("secret-registry-token"), "{formatted}");
    }
}
