use std::{
    collections::HashSet,
    future::IntoFuture,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use notify::{EventHandler, RecursiveMode};
use tokio::sync::{mpsc, oneshot};
use tracing::debug;
use turbopath::{AbsoluteSystemPath, AbsoluteSystemPathBuf};

use crate::{
    EventResult, NotifyError, RepositoryIgnore, SubscriptionRegistry, WatchError,
    backend::{
        READINESS_COOKIE_NAME, READINESS_COOKIE_TIMEOUT, WatchHandle, add_control_watches,
        ancestors, is_cookie_event, reconcile_control_watches, remove_readiness_cookie,
        write_readiness_cookie,
    },
    route_event, route_fatal_driver_error,
};

#[derive(Clone, Copy)]
pub(crate) struct RecursivePolicy {
    pub(crate) watch_ancestors: bool,
    pub(crate) ignore_startup_errors: bool,
    pub(crate) allow_control_parent: fn(&Path, &Path, &Path) -> bool,
}

pub(crate) struct RecursiveEventHandler {
    backend_ready: Arc<AtomicBool>,
    ordered_driver_delivery: Arc<AtomicBool>,
    startup_sender: mpsc::UnboundedSender<EventResult>,
    readiness_cookie: AbsoluteSystemPathBuf,
    watch_root: AbsoluteSystemPathBuf,
    registry: Arc<SubscriptionRegistry>,
    repository_ignore: RepositoryIgnore,
    watch_ancestors: bool,
}

impl EventHandler for RecursiveEventHandler {
    fn handle_event(&mut self, event: EventResult) {
        dispatch_event(
            &self.backend_ready,
            &self.ordered_driver_delivery,
            &self.startup_sender,
            &self.readiness_cookie,
            &self.watch_root,
            &self.registry,
            &self.repository_ignore,
            self.watch_ancestors,
            event,
        );
    }
}

pub(crate) struct RecursiveStarted<W> {
    watcher: W,
    watch_root: AbsoluteSystemPathBuf,
    recv_file_events: mpsc::UnboundedReceiver<EventResult>,
    registry: Arc<SubscriptionRegistry>,
    watched: HashSet<PathBuf>,
    repository_ignore: RepositoryIgnore,
    backend_ready: Arc<AtomicBool>,
    policy: RecursivePolicy,
}

impl<W: WatchHandle> RecursiveStarted<W> {
    pub(crate) fn mark_ready(&self) {
        // Keep the startup channel for pre-ready handoff, then route ordinary
        // events directly on the backend callback thread once ready.
        self.backend_ready.store(true, Ordering::Release);
    }

    pub(crate) async fn run(mut self, mut exit_signal: oneshot::Receiver<()>) {
        loop {
            tokio::select! {
                _ = &mut exit_signal => break,
                Some(event) = self.recv_file_events.recv().into_future() => {
                    if let Err(error) = route_driver_event(
                        &self.watch_root,
                        &self.registry,
                        &self.repository_ignore,
                        &mut self.watcher,
                        &mut self.watched,
                        self.policy,
                        event,
                    ) {
                        route_fatal_driver_error(
                            &self.registry,
                            "failed to refresh Git control watches",
                            &error,
                        );
                        break;
                    }
                }
            }
        }
    }
}

pub(crate) async fn start_recursive<W, F>(
    watch_root: AbsoluteSystemPathBuf,
    cookie_dir: AbsoluteSystemPathBuf,
    repository_ignore: RepositoryIgnore,
    registry: Arc<SubscriptionRegistry>,
    make_watcher: F,
    policy: RecursivePolicy,
) -> Result<RecursiveStarted<W>, WatchError>
where
    W: WatchHandle + 'static,
    F: FnOnce(RecursiveEventHandler) -> Result<W, notify::Error> + Send + 'static,
{
    let (send_file_events, mut recv_file_events) = mpsc::unbounded_channel();
    let backend_ready = Arc::new(AtomicBool::new(false));
    let ordered_driver_delivery = Arc::new(AtomicBool::new(false));

    let handler = RecursiveEventHandler {
        backend_ready: backend_ready.clone(),
        ordered_driver_delivery,
        startup_sender: send_file_events,
        readiness_cookie: cookie_dir.join_component(READINESS_COOKIE_NAME),
        watch_root: watch_root.clone(),
        registry: registry.clone(),
        repository_ignore: repository_ignore.clone(),
        watch_ancestors: policy.watch_ancestors,
    };

    let task_root = watch_root.clone();
    let task_ignore = repository_ignore.clone();
    let task = tokio::task::spawn_blocking(move || {
        let mut watcher = make_watcher(handler)?;
        watcher.watch_path(task_root.as_std_path(), RecursiveMode::Recursive)?;

        let mut watched = HashSet::new();
        add_control_watches(
            task_root.as_std_path(),
            &task_ignore.control_paths(),
            &mut watcher,
            &mut watched,
            false,
            policy.allow_control_parent,
        )?;

        if policy.watch_ancestors {
            ancestors::watch_parents(&task_root, &mut watcher)?;
        }

        Ok::<_, WatchError>((watcher, watched))
    });

    let (watcher, watched) = task.await.map_err(|error| {
        WatchError::Setup(format!("file-watcher startup task failed: {error}"))
    })??;

    debug!("waiting for initial filesystem cookie");
    wait_for_cookie(
        &cookie_dir,
        &mut recv_file_events,
        policy.ignore_startup_errors,
    )
    .await?;

    Ok(RecursiveStarted {
        watcher,
        watch_root,
        recv_file_events,
        registry,
        watched,
        repository_ignore,
        backend_ready,
        policy,
    })
}

async fn wait_for_cookie(
    cookie_dir: &AbsoluteSystemPath,
    recv: &mut mpsc::UnboundedReceiver<EventResult>,
    ignore_startup_errors: bool,
) -> Result<(), WatchError> {
    let cookie_path = write_readiness_cookie(cookie_dir)?;
    let deadline = tokio::time::Instant::now() + READINESS_COOKIE_TIMEOUT;
    loop {
        let result = tokio::time::timeout_at(deadline, recv.recv())
            .await
            .map_err(|e| WatchError::Setup(format!("waiting for cookie timed out: {e}")))?
            .ok_or_else(|| {
                WatchError::Setup("filewatching closed before cookie file was observed".to_string())
            })?;
        let event = match result {
            Ok(event) => event,
            Err(error) if ignore_startup_errors => {
                // PollWatcher can report an unreadable descendant while still
                // watching the root and readiness cookie successfully.
                debug!(%error, "polling encountered an error during its initial scan");
                continue;
            }
            Err(error) => {
                return Err(WatchError::Setup(format!(
                    "initial watch encountered errors: {error}"
                )));
            }
        };
        if is_cookie_event(&event, &cookie_path) {
            remove_readiness_cookie(&cookie_path);
            return Ok(());
        }
    }
}

#[expect(clippy::too_many_arguments)]
pub(crate) fn dispatch_event(
    backend_ready: &AtomicBool,
    ordered_driver_delivery: &AtomicBool,
    startup_sender: &mpsc::UnboundedSender<EventResult>,
    readiness_cookie: &AbsoluteSystemPath,
    watch_root: &AbsoluteSystemPath,
    registry: &SubscriptionRegistry,
    repository_ignore: &RepositoryIgnore,
    watch_ancestors: bool,
    event: EventResult,
) {
    if backend_ready.load(Ordering::Acquire) && !ordered_driver_delivery.load(Ordering::Acquire) {
        let requires_driver = event.as_ref().is_ok_and(|event| {
            event
                .paths
                .iter()
                .any(|path| repository_ignore.should_refresh(path))
        });
        if requires_driver {
            // Refreshing RepositoryIgnore can spawn Git and walk the worktree.
            // Backend callback threads only classify control events and hand
            // them to the async driver; ordinary bursts remain direct.
            ordered_driver_delivery.store(true, Ordering::Release);
            let _ = startup_sender.send(event);
        } else {
            route_direct_event(watch_root, registry, watch_ancestors, event);
        }
    } else {
        let establishes_readiness = event
            .as_ref()
            .is_ok_and(|event| is_cookie_event(event, readiness_cookie));
        if startup_sender.send(event).is_ok() && establishes_readiness {
            // Event handlers are invoked in backend order. Publishing only
            // after the cookie is queued keeps pre-ready events on the startup
            // channel while allowing the next callback to route directly.
            backend_ready.store(true, Ordering::Release);
        }
    }
}

fn route_direct_event(
    watch_root: &AbsoluteSystemPath,
    registry: &SubscriptionRegistry,
    watch_ancestors: bool,
    event: EventResult,
) {
    match event {
        Ok(mut event) => {
            if watch_ancestors {
                ancestors::filter_relevant(watch_root, &mut event);
            }
            route_event(registry, Ok(&event));
        }
        Err(error) => route_event(registry, Err(NotifyError::from(error))),
    }
}

pub(crate) fn route_driver_event<W: WatchHandle>(
    watch_root: &AbsoluteSystemPath,
    registry: &SubscriptionRegistry,
    repository_ignore: &RepositoryIgnore,
    watcher: &mut W,
    watched: &mut HashSet<PathBuf>,
    policy: RecursivePolicy,
    event: EventResult,
) -> Result<(), WatchError> {
    match event {
        Ok(mut event) => {
            let repository_state_changed = event
                .paths
                .iter()
                .any(|path| repository_ignore.should_refresh(path));
            let mut git_control_changed = event
                .paths
                .iter()
                .any(|path| repository_ignore.invalidates_consumers(path));
            if repository_state_changed {
                let previous_controls = repository_ignore.control_paths();
                git_control_changed |= repository_ignore.refresh();
                reconcile_control_watches(
                    watch_root.as_std_path(),
                    &previous_controls,
                    &repository_ignore.control_paths(),
                    watcher,
                    watched,
                    false,
                    policy.allow_control_parent,
                    |path| {
                        is_ordinary_owner(watch_root.as_std_path(), path, policy.watch_ancestors)
                    },
                )?;
            }

            if policy.watch_ancestors {
                ancestors::filter_relevant(watch_root, &mut event);
            }

            if git_control_changed {
                route_event(
                    registry,
                    Err(NotifyError::invalidation(
                        "Git index or exclude state changed",
                    )),
                );
            } else {
                route_event(registry, Ok(&event));
            }
        }
        Err(error) => route_event(registry, Err(NotifyError::from(error))),
    }
    Ok(())
}

fn is_ordinary_owner(repo_root: &Path, path: &Path, watch_ancestors: bool) -> bool {
    if path == repo_root {
        return true;
    }
    watch_ancestors && repo_root.starts_with(path)
}
