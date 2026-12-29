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
