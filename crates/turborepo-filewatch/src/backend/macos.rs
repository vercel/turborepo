use std::{os::unix::fs::MetadataExt, path::Path, sync::Arc, time::Duration};

use notify::{EventHandler, PollWatcher, RecursiveMode, Watcher};
use tokio::sync::{mpsc, oneshot};
use tracing::{debug, warn};
use turbopath::AbsoluteSystemPathBuf;

use crate::{
    SubscriptionRegistry, WatchError, WatchIgnore, WatcherControl,
    backend::{
        WatchHandle, allow_all_control_parents, prepare_cookie_dir,
        recursive::{RecursivePolicy, RecursiveStarted, start_recursive},
    },
    fsevent::FsEventWatcher,
};

pub(crate) type ControlReceiver = ();

pub(crate) fn control_channel() -> (
    Option<mpsc::UnboundedSender<WatcherControl>>,
    ControlReceiver,
) {
    (None, ())
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum MacOsBackend {
    Fsevents,
    Poll,
}

enum MacOsWatcher {
    Fsevents(FsEventWatcher),
    Poll(PollWatcher),
}

impl WatchHandle for MacOsWatcher {
    fn watch_path(&mut self, path: &Path, recursive_mode: RecursiveMode) -> notify::Result<()> {
        match self {
            Self::Fsevents(watcher) => watcher.watch(path, recursive_mode),
            Self::Poll(watcher) => watcher.watch(path, recursive_mode),
        }
    }

    fn unwatch_path(&mut self, path: &Path) -> notify::Result<()> {
        match self {
            Self::Fsevents(watcher) => watcher.unwatch(path),
            Self::Poll(watcher) => watcher.unwatch(path),
        }
    }
}

pub(crate) struct StartedWatcher(RecursiveStarted<MacOsWatcher>);

impl StartedWatcher {
    pub(crate) fn mark_ready(&self) {
        self.0.mark_ready();
    }

    pub(crate) async fn run(self, exit_signal: oneshot::Receiver<()>) {
        self.0.run(exit_signal).await;
    }
}

pub(crate) async fn start(
    watch_root: AbsoluteSystemPathBuf,
    cookie_dir: AbsoluteSystemPathBuf,
    repository_ignore: Arc<dyn WatchIgnore>,
    registry: Arc<SubscriptionRegistry>,
    _watch_control_rx: ControlReceiver,
) -> Result<StartedWatcher, WatchError> {
    prepare_cookie_dir(&watch_root, &cookie_dir).await?;
    let fsevents = match start_attempt(
        MacOsBackend::Fsevents,
        watch_root.clone(),
        cookie_dir.clone(),
        repository_ignore.clone(),
        registry.clone(),
    )
    .await
    {
        Ok(started) => return Ok(started),
        Err(error) => error,
    };

    warn!(
        "FSEvents failed during file-watcher startup: {fsevents}. Falling back to filesystem \
         polling, which may use additional CPU and I/O"
    );
    prepare_cookie_dir(&watch_root, &cookie_dir).await?;
    start_attempt(
        MacOsBackend::Poll,
        watch_root,
        cookie_dir,
        repository_ignore,
        registry,
    )
    .await
    .map_err(|poll| WatchError::BackendAttempts {
        fsevents: Box::new(fsevents),
        poll: Box::new(poll),
    })
}

pub(crate) async fn start_attempt(
    backend: MacOsBackend,
    watch_root: AbsoluteSystemPathBuf,
    cookie_dir: AbsoluteSystemPathBuf,
    repository_ignore: Arc<dyn WatchIgnore>,
    registry: Arc<SubscriptionRegistry>,
) -> Result<StartedWatcher, WatchError> {
    start_recursive(
        watch_root,
        cookie_dir,
        repository_ignore,
        registry,
        move |handler| make_watcher(backend, handler),
        policy_for(backend),
    )
    .await
    .map(StartedWatcher)
}

fn make_watcher<F: EventHandler>(
    backend: MacOsBackend,
    event_handler: F,
) -> Result<MacOsWatcher, notify::Error> {
    match backend {
        MacOsBackend::Fsevents => FsEventWatcher::new(event_handler, notify::Config::default())
            .map(MacOsWatcher::Fsevents),
        MacOsBackend::Poll => PollWatcher::new(
            event_handler,
            notify::Config::default()
                .with_poll_interval(Duration::from_millis(100))
                // notify 6 stores mtimes at whole-second precision. Content hashes
                // prevent polling from missing rapid edits within the same second.
                .with_compare_contents(true),
        )
        .map(MacOsWatcher::Poll),
    }
}

fn policy_for(backend: MacOsBackend) -> RecursivePolicy {
    match backend {
        MacOsBackend::Fsevents => RecursivePolicy {
            watch_ancestors: false,
            ignore_startup_errors: false,
            allow_control_parent: shares_device_with_root,
        },
        MacOsBackend::Poll => RecursivePolicy {
            watch_ancestors: false,
            ignore_startup_errors: true,
            allow_control_parent: allow_all_control_parents,
        },
    }
}

fn shares_device_with_root(repo_root: &Path, control: &Path, parent: &Path) -> bool {
    let root_device = std::fs::metadata(repo_root).map(|metadata| metadata.dev());
    let parent_device = std::fs::metadata(parent).map(|metadata| metadata.dev());
    if matches!((root_device, parent_device), (Ok(root), Ok(parent)) if root != parent) {
        debug!(
            path = %control.display(),
            "skipping cross-device Git control watch"
        );
        return false;
    }
    true
}
