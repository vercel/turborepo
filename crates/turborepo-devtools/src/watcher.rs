//! File watching for devtools.
//!
//! Watches the repository for changes to relevant files (package.json,
//! turbo.json, etc.) and emits events when changes are detected.

use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use thiserror::Error;
use tokio::sync::{broadcast, oneshot, watch};
use tracing::{debug, trace, warn};
use turbopath::AbsoluteSystemPathBuf;
use turborepo_filewatch::{FileSystemWatcher, WatchInterest, WatchScope, WatchSource};
use turborepo_repository_watcher::RepositoryIgnore;

/// Errors that can occur during file watching
#[derive(Debug, Error)]
pub enum WatchError {
    #[error("Failed to initialize file watcher: {0}")]
    FileWatcher(#[from] turborepo_filewatch::WatchError),
    #[error("File watching stopped unexpectedly")]
    WatchingStopped,
}

/// Events emitted by the devtools watcher
#[derive(Clone, Debug)]
pub enum WatchEvent {
    /// Files changed that require a graph rebuild
    FilesChanged,
}

/// File names that trigger a rebuild when changed
const RELEVANT_FILES: &[&str] = &[
    "package.json",
    "turbo.json",
    "turbo.jsonc",
    "pnpm-workspace.yaml",
    "pnpm-workspace.yml",
    "package-lock.json",
    "yarn.lock",
    "pnpm-lock.yaml",
    "nub.lock",
    "lock.yaml",
    "bun.lock",
    "bun.lockb",
    "vlt.json",
    "vlt-lock.json",
    "Cargo.toml",
    "Cargo.lock",
];

/// Directories to ignore entirely
const IGNORED_DIRS: &[&str] = &[".git", "node_modules", ".turbo", ".next", "dist", "build"];

/// Watches for file changes in the repository and emits events
pub struct DevtoolsWatcher {
    _exit_tx: oneshot::Sender<()>,
    event_rx: broadcast::Receiver<WatchEvent>,
    ready_rx: watch::Receiver<bool>,
    _file_watcher: Option<FileSystemWatcher>,
}

impl DevtoolsWatcher {
    /// Creates a watcher with exact paths that bypass filename and ignored
    /// directory filtering.
    pub fn new_with_paths(
        repo_root: AbsoluteSystemPathBuf,
        exact_paths: Vec<AbsoluteSystemPathBuf>,
    ) -> Result<Self, WatchError> {
        let repository_ignore = Arc::new(RepositoryIgnore::new(repo_root.as_std_path()));
        let file_watcher =
            FileSystemWatcher::new_with_default_cookie_dir(&repo_root, repository_ignore)?;
        let source = file_watcher.source();
        Ok(Self::from_watch_source(
            repo_root,
            source,
            exact_paths,
            Some(file_watcher),
        ))
    }

    pub(crate) fn from_watch_source(
        repo_root: AbsoluteSystemPathBuf,
        source: WatchSource,
        exact_paths: Vec<AbsoluteSystemPathBuf>,
        file_watcher: Option<FileSystemWatcher>,
    ) -> Self {
        let exact_paths = exact_watch_paths(&repo_root, exact_paths);

        let (exit_tx, exit_rx) = oneshot::channel();
        let (event_tx, event_rx) = broadcast::channel(16);
        let (ready_tx, ready_rx) = watch::channel(false);

        tokio::spawn(watch_loop(
            repo_root,
            source,
            exact_paths,
            event_tx,
            ready_tx,
            exit_rx,
        ));

        Self {
            _exit_tx: exit_tx,
            event_rx,
            ready_rx,
            _file_watcher: file_watcher,
        }
    }

    /// Subscribe to watch events
    pub fn subscribe(&self) -> broadcast::Receiver<WatchEvent> {
        self.event_rx.resubscribe()
    }

    pub(crate) async fn wait_ready(&self) -> Result<(), WatchError> {
        let mut ready = self.ready_rx.clone();
        ready
            .wait_for(|is_ready| *is_ready)
            .await
            .map(|_| ())
            .map_err(|_| WatchError::WatchingStopped)
    }
}

fn exact_watch_paths(
    repo_root: &AbsoluteSystemPathBuf,
    paths: Vec<AbsoluteSystemPathBuf>,
) -> HashSet<PathBuf> {
    let mut paths: HashSet<PathBuf> = paths
        .into_iter()
        .map(|path| path.as_std_path().to_owned())
        .collect();
    paths.insert(
        repo_root
            .join_components(&[".turbo", "config.json"])
            .as_std_path()
            .to_owned(),
    );
    paths
}

/// Check if a path is in an ignored directory
fn is_in_ignored_dir(path: &Path) -> bool {
    path.components().any(|c| {
        c.as_os_str()
            .to_str()
            .map(|s| IGNORED_DIRS.contains(&s))
            .unwrap_or(false)
    })
}

/// Check if a file is relevant for triggering a rebuild
fn is_relevant_file(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .map(|name| RELEVANT_FILES.contains(&name))
        .unwrap_or(false)
}

fn should_watch_path(path: &Path, exact_paths: &HashSet<PathBuf>) -> bool {
    exact_paths.contains(path) || (!is_in_ignored_dir(path) && is_relevant_file(path))
}

/// Main watch loop that processes file events
async fn watch_loop(
    _repo_root: AbsoluteSystemPathBuf,
    file_events: WatchSource,
    exact_paths: HashSet<PathBuf>,
    event_tx: broadcast::Sender<WatchEvent>,
    ready_tx: watch::Sender<bool>,
    exit_rx: oneshot::Receiver<()>,
) {
    let physical_interest = WatchInterest::new();
    physical_interest.replace(exact_paths.iter().cloned());
    let exact_paths = Arc::new(exact_paths);
    let scope = WatchScope::predicate(move |path| should_watch_path(path, &exact_paths))
        .with_physical_interest(physical_interest.clone());
    let Ok(mut file_events) = file_events.subscribe(scope).await else {
        warn!("File watching not available");
        return;
    };
    physical_interest.flush().await;
    let _ = ready_tx.send(true);
    let mut pending_rebuild = false;
    let mut debounce_interval = tokio::time::interval(Duration::from_millis(100));
    debounce_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    tokio::pin!(exit_rx);

    loop {
        tokio::select! {
            biased;

            _ = &mut exit_rx => {
                debug!("Devtools watcher shutting down");
                break;
            }

            _ = debounce_interval.tick() => {
                if pending_rebuild {
                    pending_rebuild = false;
                    debug!("Sending FilesChanged event");
                    let _ = event_tx.send(WatchEvent::FilesChanged);
                }
            }

            result = file_events.recv() => {
                match result {
                    Ok(Ok(event)) => {
                        let has_relevant_change = !event.paths.is_empty();

                        if has_relevant_change {
                            trace!(paths = ?event.paths, "Relevant files changed");
                            pending_rebuild = true;
                        }
                    }
                    Ok(Err(e)) => {
                        warn!("File watch error: {:?}", e);
                        pending_rebuild = true;
                    }
                    Err(broadcast::error::RecvError::Lagged(n)) => {
                        warn!("File watcher lagged by {} events, triggering rebuild", n);
                        pending_rebuild = true;
                    }
                    Err(broadcast::error::RecvError::Closed) => {
                        debug!("File event channel closed");
                        break;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    #[test]
    fn watch_predicate_filters_relevant_ignored_and_exact_paths() {
        let tempdir = tempfile::tempdir().expect("create temporary repository");
        let repo_root =
            AbsoluteSystemPathBuf::try_from(tempdir.path()).expect("absolute repository root");
        let custom = repo_root.join_components(&[".turbo", "custom.config"]);
        let arbitrary = repo_root.join_components(&["config", "devtools.conf"]);
        let local_config = repo_root.join_components(&[".turbo", "config.json"]);
        let exact_paths = exact_watch_paths(&repo_root, vec![custom.clone(), arbitrary.clone()]);

        for relevant in [
            "package.json",
            "/some/path/package.json",
            "/repo/packages/app/package.json",
            "turbo.json",
            "turbo.jsonc",
            "pnpm-workspace.yaml",
            "pnpm-workspace.yml",
            "package-lock.json",
            "yarn.lock",
            "pnpm-lock.yaml",
            "nub.lock",
            "lock.yaml",
            "bun.lock",
            "bun.lockb",
            "vlt.json",
            "vlt-lock.json",
            "crates/app/Cargo.toml",
            "Cargo.lock",
        ] {
            assert!(
                should_watch_path(Path::new(relevant), &exact_paths),
                "expected relevant path to be watched: {relevant}"
            );
        }

        for excluded in [
            "index.ts",
            "README.md",
            ".git/config",
            ".git/package.json",
            "node_modules/foo/package.json",
            "/repo/.turbo/cache",
            ".next/package.json",
            "dist/package.json",
            "build/package.json",
        ] {
            assert!(
                !should_watch_path(Path::new(excluded), &exact_paths),
                "expected path to be excluded: {excluded}"
            );
        }

        assert!(should_watch_path(custom.as_std_path(), &exact_paths));
        assert!(should_watch_path(arbitrary.as_std_path(), &exact_paths));
        assert!(should_watch_path(local_config.as_std_path(), &exact_paths));
        assert!(!should_watch_path(
            repo_root
                .join_components(&[".turbo", "unrelated.json"])
                .as_std_path(),
            &exact_paths
        ));
        assert!(!should_watch_path(
            repo_root
                .join_components(&[".turbo", "turbo.json"])
                .as_std_path(),
            &exact_paths
        ));
    }

    async fn assert_watches_and_releases(
        relative_path: &[&str],
        explicit_exact: bool,
        contents: &str,
    ) {
        let tempdir = tempfile::tempdir().expect("create temporary repository");
        let repo_root = AbsoluteSystemPathBuf::try_from(tempdir.path())
            .expect("absolute repository root")
            .to_realpath()
            .expect("canonical repository root");
        let target = repo_root.join_components(relative_path);
        if let Some(parent) = target.as_std_path().parent() {
            fs::create_dir_all(parent).expect("create target parent directory");
        }

        let exact_paths = if explicit_exact {
            vec![target.clone()]
        } else {
            Vec::new()
        };
        let watcher = DevtoolsWatcher::new_with_paths(repo_root, exact_paths)
            .expect("create devtools watcher");
        let mut watch_rx = watcher.subscribe();
        let mut source_sub = watcher
            ._file_watcher
            .as_ref()
            .expect("watcher holds underlying file watcher")
            .source()
            .subscribe(WatchScope::all())
            .await
            .expect("subscribe to underlying file watcher");
        watcher
            .wait_ready()
            .await
            .expect("watcher should become ready");

        fs::write(target.as_std_path(), contents).expect("write watched file");
        let event = tokio::time::timeout(Duration::from_secs(5), watch_rx.recv())
            .await
            .unwrap_or_else(|_| panic!("timeout waiting for change to {target}"))
            .expect("receive file change event");
        assert!(matches!(event, WatchEvent::FilesChanged));

        drop(watcher);

        loop {
            match tokio::time::timeout(Duration::from_secs(2), watch_rx.recv())
                .await
                .expect("watcher channel should close on drop")
            {
                Err(broadcast::error::RecvError::Closed) => break,
                Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
            }
        }
        loop {
            match tokio::time::timeout(Duration::from_secs(2), source_sub.recv())
                .await
                .expect("underlying file watcher should close on drop")
            {
                Err(broadcast::error::RecvError::Closed) => break,
                Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
            }
        }
    }

    #[tokio::test]
    async fn emits_events_for_relevant_and_exact_paths_and_releases_watcher_on_drop() {
        tokio::join!(
            assert_watches_and_releases(
                &["packages", "web", "package.json"],
                false,
                r#"{"name":"web"}"#,
            ),
            assert_watches_and_releases(&[".turbo", "custom.config"], true, r#"{"custom":true}"#,),
            assert_watches_and_releases(&[".turbo", "config.json"], false, r#"{"team":"acme"}"#),
        );
    }

    #[tokio::test]
    async fn wait_ready_reports_error_when_subscription_is_unavailable() {
        let tempdir = tempfile::tempdir().expect("create temporary repository");
        let repo_root = AbsoluteSystemPathBuf::try_from(tempdir.path())
            .expect("absolute repository root")
            .to_realpath()
            .expect("canonical repository root");
        let repository_ignore = Arc::new(RepositoryIgnore::new(repo_root.as_std_path()));
        let file_watcher =
            FileSystemWatcher::new_with_default_cookie_dir(&repo_root, repository_ignore)
                .expect("create underlying file watcher");
        let closed_source = file_watcher.source();
        drop(file_watcher);

        let watcher =
            DevtoolsWatcher::from_watch_source(repo_root, closed_source, Vec::new(), None);
        let err = tokio::time::timeout(Duration::from_secs(2), watcher.wait_ready())
            .await
            .expect("wait_ready should complete promptly when subscription fails")
            .expect_err("wait_ready must fail when subscription is unavailable");
        assert!(matches!(err, WatchError::WatchingStopped));
    }
}
