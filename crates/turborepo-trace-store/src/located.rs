use std::{
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
};

use turborepo_trace_frameworks::location::{self, Tree};

pub(crate) struct Places {
    repo: PathBuf,
    files: Arc<Vec<String>>,
    chain: Arc<OnceLock<bool>>,
    memo: dashmap::DashMap<String, Arc<str>>,
}

impl Places {
    pub(crate) fn new(repo: &Path, files: Arc<Vec<String>>) -> Self {
        Places {
            repo: repo.to_path_buf(),
            files,
            chain: Arc::default(),
            memo: Default::default(),
        }
    }

    pub(crate) fn state(&self, spec: &str) -> Arc<str> {
        if let Some(s) = self.memo.get(spec) {
            return Arc::clone(&s);
        }
        let tree = Tree::sharing(&self.files, &self.chain);
        let state: Arc<str> = Arc::from(location::state(spec, &self.repo, &tree));
        self.memo.insert(spec.to_owned(), Arc::clone(&state));
        state
    }
}
