use std::{path::Path, sync::Arc, time::Duration};

use notify::{EventHandler, PollWatcher, RecursiveMode, Watcher};
use tokio::sync::{mpsc, oneshot};
use tracing::warn;
use turbopath::AbsoluteSystemPathBuf;

use crate::{
    SubscriptionRegistry, WatchError, WatchIgnore, WatcherControl,
    backend::{
        WatchHandle, prepare_cookie_dir,
        recursive::{ControlWatchPolicy, RecursivePolicy, RecursiveStarted, start_recursive},
    },
    fsevent::FsEventWatcher,
};

const CONTROL_FILE_POLL_INTERVAL: Duration = Duration::from_millis(100);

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
            control_watch: ControlWatchPolicy::ExactPaths {
                poll_interval: CONTROL_FILE_POLL_INTERVAL,
            },
        },
        MacOsBackend::Poll => RecursivePolicy {
            watch_ancestors: false,
            ignore_startup_errors: true,
            control_watch: ControlWatchPolicy::ExactPaths {
                poll_interval: CONTROL_FILE_POLL_INTERVAL,
            },
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn macos_backends_watch_external_controls_by_exact_path() {
        assert!(matches!(
            policy_for(MacOsBackend::Fsevents).control_watch,
            ControlWatchPolicy::ExactPaths { .. }
        ));
        assert!(matches!(
            policy_for(MacOsBackend::Poll).control_watch,
            ControlWatchPolicy::ExactPaths { .. }
        ));
    }
}
