//! Repository files shared by a command's callers.
//!
//! Workspace resolution reads `pnpm-workspace.yaml` and the workspace globs
//! once and passes the result on. Callers that still construct a `RepoFiles`
//! only share the type that owns those repository file helpers; no parse or
//! compiled glob is retained across calls.

use std::fmt;

#[derive(Clone, Default)]
pub struct RepoFiles;

impl fmt::Debug for RepoFiles {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RepoFiles").finish_non_exhaustive()
    }
}

impl RepoFiles {
    pub fn new() -> Self {
        Self
    }
}
