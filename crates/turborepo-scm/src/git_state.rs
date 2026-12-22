use std::sync::{Arc, OnceLock};

use serde::{Deserialize, Serialize};

/// Git state captured once at the beginning of a `turbo run`.
///
/// Consumers pass it on as data: each cache entry records the state that
/// produced it, in the local `-meta.json` sidecar and in the remote cache's
/// `x-artifact-sha` and `x-artifact-dirty-hash` headers.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GitState {
    /// The HEAD commit SHA, if available.
    pub sha: Option<String>,
    /// A hash summarizing all uncommitted changes (staged, unstaged,
    /// and untracked files). `None` when the working tree is clean or
    /// when git is unavailable.
    pub dirty_hash: Option<String>,
}

/// SCM state that is computed in the background and resolved lazily.
///
/// Git operations (rev-parse, status, diff) are spawned at run start but
/// the run does not block on them synchronously. Consumers that need the
/// SCM state should call [`get_resolved()`](Self::get_resolved) to await
/// the background computation. This keeps git subprocesses off the
/// critical startup path while guaranteeing that cache artifacts carry
/// provenance metadata once the computation finishes.
#[derive(Debug, Clone)]
pub struct LazyGitState {
    state: Arc<OnceLock<Option<GitState>>>,
    notify: Arc<tokio::sync::Notify>,
}

impl LazyGitState {
    pub fn new() -> Self {
        Self {
            state: Arc::new(OnceLock::new()),
            notify: Arc::new(tokio::sync::Notify::new()),
        }
    }

    /// Create an already-resolved instance (useful in tests).
    pub fn resolved(state: Option<GitState>) -> Self {
        let lock = OnceLock::new();
        let _ = lock.set(state);
        Self {
            state: Arc::new(lock),
            notify: Arc::new(tokio::sync::Notify::new()),
        }
    }

    /// Set the resolved value. No-op if already set.
    pub fn resolve(&self, state: Option<GitState>) {
        let _ = self.state.set(state);
        self.notify.notify_waiters();
    }

    /// Returns the SCM state without waiting. Returns `None` if the
    /// background computation hasn't finished or git was unavailable.
    pub fn get(&self) -> Option<&GitState> {
        self.state.get().and_then(|s| s.as_ref())
    }

    /// Waits for the background computation to finish, then returns the
    /// SCM state (if git was available). Returns immediately if already
    /// resolved.
    pub async fn get_resolved(&self) -> Option<&GitState> {
        if let Some(state) = self.state.get() {
            return state.as_ref();
        }
        // Register the waiter before re-checking to avoid a race where
        // resolve() fires between our check and the registration.
        let notified = self.notify.notified();
        if let Some(state) = self.state.get() {
            return state.as_ref();
        }
        notified.await;
        self.state.get().and_then(|s| s.as_ref())
    }
}

impl Default for LazyGitState {
    fn default() -> Self {
        Self::new()
    }
}
