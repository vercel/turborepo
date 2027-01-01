use std::sync::Arc;

use notify::{Config, EventHandler, RecommendedWatcher, Watcher};
use tokio::sync::{mpsc, oneshot};
use turbopath::AbsoluteSystemPathBuf;

use crate::{
    SubscriptionRegistry, WatchError, WatchIgnore, WatcherControl,
    backend::{
        allow_all_control_parents, prepare_cookie_dir,
        recursive::{ControlWatchPolicy, RecursivePolicy, RecursiveStarted, start_recursive},
    },
};

pub(crate) type ControlReceiver = ();

pub(crate) fn control_channel() -> (
    Option<mpsc::UnboundedSender<WatcherControl>>,
    ControlReceiver,
) {
    (None, ())
}

pub(crate) struct StartedWatcher(RecursiveStarted<RecommendedWatcher>);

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
    start_recursive(
        watch_root,
        cookie_dir,
        repository_ignore,
        registry,
        make_watcher,
        RecursivePolicy {
            watch_ancestors: false,
            ignore_startup_errors: false,
            control_watch: ControlWatchPolicy::ParentDirectories {
                allow_parent: allow_all_control_parents,
            },
        },
    )
    .await
    .map(StartedWatcher)
}

fn make_watcher<F: EventHandler>(event_handler: F) -> Result<RecommendedWatcher, notify::Error> {
    RecommendedWatcher::new(event_handler, Config::default())
}
