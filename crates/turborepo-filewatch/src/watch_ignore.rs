use std::{
    any::Any,
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    sync::Arc,
};

/// The outcome of refreshing the repository ignore snapshot for one event.
pub struct WatchIgnoreRefresh {
    /// Whether consumers cannot infer the change from the event alone.
    pub invalidates_consumers: bool,
    /// The control paths before a refresh ran, when the event required one.
    pub previous_controls: Option<Vec<PathBuf>>,
}

pub type WatchIgnoreRefreshFuture<'a> =
    Pin<Box<dyn Future<Output = Result<WatchIgnoreRefresh, tokio::task::JoinError>> + Send + 'a>>;

/// The repository ignore rules the operating-system watcher consults.
///
/// The rules themselves live outside this crate, so the watcher asks this
/// interface which paths matter, when a snapshot must be reloaded, and which
/// control paths to watch.
pub trait WatchIgnore: Any + Send + Sync + 'static {
    fn refresh_for_event<'a>(&'a self, paths: &'a [PathBuf]) -> WatchIgnoreRefreshFuture<'a>;

    fn control_paths(&self) -> Vec<PathBuf>;

    fn is_relevant(&self, path: &Path, is_dir: bool) -> bool;

    fn should_refresh(&self, path: &Path) -> bool;

    /// Recover the concrete ignore handle from a `WatchSource`.
    fn into_any(self: Arc<Self>) -> Arc<dyn Any + Send + Sync>;
}
