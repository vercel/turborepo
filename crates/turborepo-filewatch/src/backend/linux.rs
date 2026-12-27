use std::{
    collections::HashSet,
    future::IntoFuture,
    path::{Path, PathBuf},
    sync::Arc,
};

use notify::{
    Config, Event, EventHandler, EventKind, RecommendedWatcher, RecursiveMode, Watcher,
    event::CreateKind,
};
use tokio::sync::{mpsc, oneshot};
use tracing::{debug, trace, warn};
use turbopath::{AbsoluteSystemPath, AbsoluteSystemPathBuf};
use walkdir::WalkDir;

use crate::{
    EventResult, NotifyError, SubscriptionRegistry, WatchError, WatchIgnore, WatcherControl,
    backend::{
        READINESS_COOKIE_TIMEOUT, WatchHandle, add_control_watches, allow_all_control_parents,
        ancestors, is_cookie_event, is_missing_watch, is_not_found, prepare_cookie_dir,
        reconcile_control_watches, remove_readiness_cookie, write_readiness_cookie,
    },
    route_event, route_fatal_driver_error,
};

pub(crate) type ControlReceiver = mpsc::UnboundedReceiver<WatcherControl>;

pub(crate) fn control_channel() -> (
    Option<mpsc::UnboundedSender<WatcherControl>>,
    ControlReceiver,
) {
    let (tx, rx) = mpsc::unbounded_channel();
    (Some(tx), rx)
}

pub(crate) struct StartedWatcher {
    watcher: RecommendedWatcher,
    watch_root: AbsoluteSystemPathBuf,
    cookie_dir: AbsoluteSystemPathBuf,
    recv_file_events: mpsc::UnboundedReceiver<EventResult>,
    registry: Arc<SubscriptionRegistry>,
    watch_control_rx: ControlReceiver,
    watched: HashSet<PathBuf>,
    explicit_watched: HashSet<PathBuf>,
    repository_ignore: Arc<dyn WatchIgnore>,
}

impl StartedWatcher {
    pub(crate) fn mark_ready(&self) {}

    pub(crate) async fn run(mut self, mut exit_signal: oneshot::Receiver<()>) {
        'outer: loop {
            tokio::select! {
                _ = &mut exit_signal => break 'outer,
                control = self.watch_control_rx.recv() => {
                    if let Some(WatcherControl::Refresh(ack)) = control {
                        let mut acknowledgements = ack.into_iter().collect::<Vec<_>>();
                        while let Ok(WatcherControl::Refresh(ack)) = self.watch_control_rx.try_recv() {
                            acknowledgements.extend(ack);
                        }
                        let explicit = self.registry.physical_paths();
                        if let Err(error) = refresh_explicit_watches(
                            self.watch_root.as_std_path(),
                            self.cookie_dir.as_std_path(),
                            &explicit,
                            &mut self.watcher,
                            &mut self.watched,
                            &mut self.explicit_watched,
                            self.repository_ignore.as_ref(),
                        ) {
                            warn!("failed to refresh explicit filesystem watches: {error}");
                            route_fatal_driver_error(
                                &self.registry,
                                "failed to refresh explicit filesystem watches",
                                &error,
                            );
                            break 'outer;
                        }
                        for acknowledgement in acknowledgements {
                            let _ = acknowledgement.send(());
                        }
                    }
                }
                Some(event) = self.recv_file_events.recv().into_future() => {
                    match event {
                        Ok(mut event) => {
                            let refresh = match self
                                .repository_ignore
                                .refresh_for_event(&event.paths)
                                .await
                            {
                                Ok(refresh) => refresh,
                                Err(error) => {
                                    route_fatal_driver_error(
                                        &self.registry,
                                        "failed to refresh Git control watches",
                                        &WatchError::Setup(format!(
                                            "repository ignore refresh task failed: {error}"
                                        )),
                                    );
                                    break 'outer;
                                }
                            };
                            let repository_state_changed = refresh.previous_controls.is_some();
                            let previous_controls = refresh.previous_controls;
                            let git_control_changed = refresh.invalidates_consumers;

                            // Filter ancestor events before manual recursive watching so we
                            // never add watches to siblings of ancestors along the path to root.
                            ancestors::filter_relevant(&self.watch_root, &mut event);

                            if matches!(event.kind, EventKind::Remove(_)) {
                                for removed in &event.paths {
                                    self.watched.retain(|path| !path.starts_with(removed));
                                    self.explicit_watched.retain(|path| !path.starts_with(removed));
                                }
                            }
                            if let Some(previous_controls) = previous_controls.as_deref()
                                && let Err(error) = reconcile_control_watches(
                                    self.watch_root.as_std_path(),
                                    previous_controls,
                                    &self.repository_ignore.control_paths(),
                                    &mut self.watcher,
                                    &mut self.watched,
                                    true,
                                    allow_all_control_parents,
                                    |path| {
                                        self.watch_root.as_std_path().starts_with(path)
                                            || self.repository_ignore.is_relevant(path, true)
                                            || self.explicit_watched.contains(path)
                                            || self.cookie_dir.as_std_path().starts_with(path)
                                            || path.starts_with(self.cookie_dir.as_std_path())
                                    },
                                )
                            {
                                route_fatal_driver_error(
                                    &self.registry,
                                    "failed to reconcile Git control watches",
                                    &error,
                                );
                                break 'outer;
                            }
                            if repository_state_changed
                                && let Err(error) = reconcile_ordinary_watches(
                                    self.watch_root.as_std_path(),
                                    self.cookie_dir.as_std_path(),
                                    &self.registry.physical_paths(),
                                    &mut self.watcher,
                                    &mut self.watched,
                                    self.repository_ignore.as_ref(),
                                )
                            {
                                warn!("failed to reconcile git-aware filesystem watches: {error}");
                                route_fatal_driver_error(
                                    &self.registry,
                                    "failed to reconcile git-aware filesystem watches",
                                    &error,
                                );
                                break 'outer;
                            }
                            if event.kind == EventKind::Create(CreateKind::Folder) {
                                for new_path in &event.paths {
                                    let explicit = self.registry.physical_paths();
                                    if explicit.iter().any(|interest| {
                                        interest.starts_with(new_path) || new_path.starts_with(interest)
                                    }) {
                                        if let Err(error) = refresh_explicit_watches(
                                            self.watch_root.as_std_path(),
                                            self.cookie_dir.as_std_path(),
                                            &explicit,
                                            &mut self.watcher,
                                            &mut self.watched,
                                            &mut self.explicit_watched,
                                            self.repository_ignore.as_ref(),
                                        ) {
                                            warn!(
                                                "failed to refresh materialized explicit filesystem watches: {error}"
                                            );
                                            route_fatal_driver_error(
                                                &self.registry,
                                                "failed to refresh materialized explicit filesystem watches",
                                                &error,
                                            );
                                            break 'outer;
                                        }
                                        route_materialized_interests(
                                            &self.registry,
                                            &explicit,
                                            new_path,
                                        );
                                    } else {
                                        let result = add_ordinary_watches(
                                            self.watch_root.as_std_path(),
                                            new_path,
                                            &mut self.watcher,
                                            &mut self.watched,
                                            Some(&self.registry),
                                            self.repository_ignore.as_ref(),
                                        );
                                        if let Err(err) = result {
                                            match err {
                                                WatchError::WalkDir(err) => {
                                                    debug!("encountered error watching filesystem {err}");
                                                    continue;
                                                }
                                                _ => {
                                                    warn!("encountered error watching filesystem {err}");
                                                    route_fatal_driver_error(
                                                        &self.registry,
                                                        "failed to extend recursive filesystem watches",
                                                        &err,
                                                    );
                                                    break 'outer;
                                                }
                                            }
                                        }
                                    }
                                }
                            }

                            if git_control_changed {
                                route_event(
                                    &self.registry,
                                    Err(NotifyError::invalidation(
                                        "Git index or exclude state changed",
                                    )),
                                );
                            } else {
                                route_event(&self.registry, Ok(&event));
                            }
                        }
                        Err(error) => {
                            route_event(&self.registry, Err(NotifyError::from(error)));
                        }
                    }
                }
            }
        }
    }
}

pub(crate) async fn start(
    watch_root: AbsoluteSystemPathBuf,
    cookie_dir: AbsoluteSystemPathBuf,
    repository_ignore: Arc<dyn WatchIgnore>,
    registry: Arc<SubscriptionRegistry>,
    mut watch_control_rx: ControlReceiver,
) -> Result<StartedWatcher, WatchError> {
    prepare_cookie_dir(&watch_root, &cookie_dir).await?;

    let (send_file_events, mut recv_file_events) = mpsc::unbounded_channel();
    let task_root = watch_root.clone();
    let task_cookie_dir = cookie_dir.clone();
    let task_ignore = repository_ignore.clone();

    let task = tokio::task::spawn_blocking(move || {
        let mut watcher = make_watcher(move |event| {
            let _ = send_file_events.send(event);
        })?;
        let mut watched = HashSet::new();
        watch_recursively(&task_root, &mut watcher, &mut watched, task_ignore.as_ref())?;
        add_control_watches(
            task_root.as_std_path(),
            &task_ignore.control_paths(),
            &mut watcher,
            &mut watched,
            true,
            allow_all_control_parents,
        )?;
        add_cookie_dir_watches(task_cookie_dir.as_std_path(), &mut watcher, &mut watched)?;
        ancestors::watch_parents(&task_root, &mut watcher)?;
        Ok::<_, WatchError>((watcher, watched))
    });

    let (mut watcher, watched) = task.await.map_err(|error| {
        WatchError::Setup(format!("file-watcher startup task failed: {error}"))
    })??;

    debug!("waiting for initial filesystem cookie");
    let (mut watched, mut explicit_watched) = wait_for_cookie(
        &cookie_dir,
        &watch_root,
        &mut watcher,
        &mut recv_file_events,
        &registry,
        &mut watch_control_rx,
        watched,
    )
    .await?;

    // Apply any physical interests registered before readiness so explicit
    // watches are installed before Ready is published and never desync from
    // explicit_watched.
    let mut acknowledgements = Vec::new();
    while let Ok(WatcherControl::Refresh(ack)) = watch_control_rx.try_recv() {
        acknowledgements.extend(ack);
    }
    refresh_explicit_watches(
        watch_root.as_std_path(),
        cookie_dir.as_std_path(),
        &registry.physical_paths(),
        &mut watcher,
        &mut watched,
        &mut explicit_watched,
        repository_ignore.as_ref(),
    )?;
    for acknowledgement in acknowledgements {
        let _ = acknowledgement.send(());
    }

    Ok(StartedWatcher {
        watcher,
        watch_root,
        cookie_dir,
        recv_file_events,
        registry,
        watch_control_rx,
        watched,
        explicit_watched,
        repository_ignore,
    })
}

pub(crate) fn make_watcher<F: EventHandler>(
    event_handler: F,
) -> Result<RecommendedWatcher, notify::Error> {
    RecommendedWatcher::new(event_handler, Config::default())
}

async fn wait_for_cookie(
    cookie_dir: &AbsoluteSystemPath,
    watch_root: &AbsoluteSystemPath,
    watcher: &mut RecommendedWatcher,
    recv: &mut mpsc::UnboundedReceiver<EventResult>,
    registry: &SubscriptionRegistry,
    watch_control_rx: &mut ControlReceiver,
    mut watched: HashSet<PathBuf>,
) -> Result<(HashSet<PathBuf>, HashSet<PathBuf>), WatchError> {
    let cookie_path = write_readiness_cookie(cookie_dir)?;
    let deadline = tokio::time::Instant::now() + READINESS_COOKIE_TIMEOUT;
    let mut explicit_watched = HashSet::new();

    loop {
        let event = tokio::select! {
            biased;
            control = watch_control_rx.recv() => {
                if let Some(WatcherControl::Refresh(ack)) = control {
                    let mut acknowledgements = ack.into_iter().collect::<Vec<_>>();
                    while let Ok(WatcherControl::Refresh(ack)) = watch_control_rx.try_recv() {
                        acknowledgements.extend(ack);
                    }
                    add_explicit_watches(
                        watch_root.as_std_path(),
                        &registry.physical_paths(),
                        watcher,
                        &mut watched,
                        &mut explicit_watched,
                    )?;
                    for acknowledgement in acknowledgements {
                        let _ = acknowledgement.send(());
                    }
                }
                continue;
            }
            result = tokio::time::timeout_at(deadline, recv.recv()) => {
                let result = result
                    .map_err(|e| WatchError::Setup(format!("waiting for cookie timed out: {e}")))?
                    .ok_or_else(|| WatchError::Setup(
                        "filewatching closed before cookie file was observed".to_string(),
                    ))?;
                match result {
                    Ok(event) => event,
                    Err(error) => return Err(WatchError::Setup(format!(
                        "initial watch encountered errors: {error}"
                    ))),
                }
            }
        };
        if is_cookie_event(&event, &cookie_path) {
            remove_readiness_cookie(&cookie_path);
            return Ok((watched, explicit_watched));
        }
    }
}

fn watch_recursively<W: WatchHandle>(
    root: &AbsoluteSystemPath,
    watcher: &mut W,
    watched: &mut HashSet<PathBuf>,
    repository_ignore: &dyn WatchIgnore,
) -> Result<(), WatchError> {
    add_ordinary_watches(
        root.as_std_path(),
        root.as_std_path(),
        watcher,
        watched,
        None,
        repository_ignore,
    )
}

fn add_cookie_dir_watches<W: WatchHandle>(
    root: &Path,
    watcher: &mut W,
    watched: &mut HashSet<PathBuf>,
) -> Result<(), WatchError> {
    for dir in WalkDir::new(root)
        .follow_links(false)
        .into_iter()
        .filter_entry(|e| {
            let name = e.file_name();
            name != ".git" && name != "node_modules"
        })
    {
        let dir = dir?;
        if dir.file_type().is_dir() {
            if !watched.insert(dir.path().to_owned()) {
                continue;
            }
            trace!("manually watching {}", dir.path().display());
            match watcher.watch_path(dir.path(), RecursiveMode::NonRecursive) {
                Ok(()) => {}
                Err(e) if is_not_found(&e) => continue,
                Err(e) => return Err(e.into()),
            }
        }
    }
    Ok(())
}

fn add_ordinary_watches<W: WatchHandle>(
    repo_root: &Path,
    subtree: &Path,
    watcher: &mut W,
    watched: &mut HashSet<PathBuf>,
    registry: Option<&SubscriptionRegistry>,
    repository_ignore: &dyn WatchIgnore,
) -> Result<(), WatchError> {
    let mut paths: Vec<_> = ordinary_watch_paths(repo_root, subtree, repository_ignore)?
        .into_iter()
        .collect();
    paths.sort_by_key(|path| path.components().count());
    for path in paths {
        if !watched.insert(path.clone()) {
            continue;
        }
        watcher.watch_path(&path, RecursiveMode::NonRecursive)?;
        if let Some(registry) = registry {
            let event = Event {
                paths: vec![path],
                kind: EventKind::Create(CreateKind::Folder),
                attrs: Default::default(),
            };
            route_event(registry, Ok(&event));
        }
    }
    Ok(())
}

fn ordinary_watch_paths(
    repo_root: &Path,
    subtree: &Path,
    repository_ignore: &dyn WatchIgnore,
) -> Result<HashSet<PathBuf>, WatchError> {
    let subtree = subtree.to_owned();
    let mut paths = HashSet::new();
    for entry in WalkDir::new(repo_root).into_iter().filter_entry(|entry| {
        let path = entry.path();
        (subtree.starts_with(path) || path.starts_with(&subtree))
            && !matches!(entry.file_name().to_str(), Some(".git" | "node_modules"))
            && (path == repo_root || repository_ignore.is_relevant(path, true))
    }) {
        let entry = entry?;
        if entry.file_type().is_dir() {
            paths.insert(entry.into_path());
        }
    }
    Ok(paths)
}

pub(crate) fn reconcile_ordinary_watches<W: WatchHandle>(
    repo_root: &Path,
    cookie_dir: &Path,
    explicit: &[PathBuf],
    watcher: &mut W,
    watched: &mut HashSet<PathBuf>,
    repository_ignore: &dyn WatchIgnore,
) -> Result<(), WatchError> {
    let desired = ordinary_watch_paths(repo_root, repo_root, repository_ignore)?;
    for path in &desired {
        if watched.insert(path.clone()) {
            watcher.watch_path(path, RecursiveMode::NonRecursive)?;
        }
    }

    let stale: Vec<_> = watched
        .iter()
        .filter(|path| {
            !desired.contains(*path)
                && !cookie_dir.starts_with(path)
                && !path.starts_with(cookie_dir)
                && !explicit
                    .iter()
                    .any(|interest| interest.starts_with(path) || path.starts_with(interest))
                && !repository_ignore
                    .control_paths()
                    .iter()
                    .any(|control| control.starts_with(path) || path.starts_with(control))
        })
        .cloned()
        .collect();
    for path in stale {
        match watcher.unwatch_path(&path) {
            Ok(()) => {
                watched.remove(&path);
            }
            Err(error) if is_missing_watch(&error) => {
                watched.remove(&path);
            }
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

fn add_explicit_watches<W: WatchHandle>(
    repo_root: &Path,
    interests: &[PathBuf],
    watcher: &mut W,
    watched: &mut HashSet<PathBuf>,
    explicit_watched: &mut HashSet<PathBuf>,
) -> Result<(), WatchError> {
    for path in explicit_watch_paths(repo_root, interests)? {
        if watched.insert(path.clone()) {
            watcher.watch_path(&path, RecursiveMode::NonRecursive)?;
        }
        explicit_watched.insert(path);
    }
    Ok(())
}

fn explicit_watch_paths(
    repo_root: &Path,
    interests: &[PathBuf],
) -> Result<HashSet<PathBuf>, WatchError> {
    let mut paths = HashSet::new();
    for interest in interests.iter().filter(|path| path.starts_with(repo_root)) {
        let mut guard = interest.parent().unwrap_or(repo_root);
        while !guard.is_dir() {
            let Some(parent) = guard.parent() else {
                break;
            };
            guard = parent;
        }
        if guard.starts_with(repo_root) {
            paths.insert(guard.to_owned());
        }

        let target_is_dir = interest.is_dir();
        let mut existing = if target_is_dir {
            interest.as_path()
        } else {
            interest.parent().unwrap_or(repo_root)
        };
        while !existing.is_dir() {
            let Some(parent) = existing.parent() else {
                break;
            };
            existing = parent;
        }
        if existing.starts_with(repo_root) {
            if target_is_dir && existing == interest {
                for entry in WalkDir::new(existing)
                    .follow_links(false)
                    .into_iter()
                    .filter_entry(|entry| {
                        !matches!(entry.file_name().to_str(), Some(".git" | "node_modules"))
                    })
                {
                    let entry = entry?;
                    if entry.file_type().is_dir() {
                        paths.insert(entry.into_path());
                    }
                }
            } else {
                paths.insert(existing.to_owned());
            }
        }
    }
    Ok(paths)
}

pub(crate) fn refresh_explicit_watches<W: WatchHandle>(
    repo_root: &Path,
    cookie_dir: &Path,
    interests: &[PathBuf],
    watcher: &mut W,
    watched: &mut HashSet<PathBuf>,
    explicit_watched: &mut HashSet<PathBuf>,
    repository_ignore: &dyn WatchIgnore,
) -> Result<(), WatchError> {
    let desired = explicit_watch_paths(repo_root, interests)?;
    for path in desired.difference(explicit_watched) {
        if watched.insert(path.clone()) {
            watcher.watch_path(path, RecursiveMode::NonRecursive)?;
        }
    }

    let stale: Vec<_> = explicit_watched.difference(&desired).cloned().collect();
    let controls = repository_ignore.control_paths();
    for path in stale {
        if !repository_ignore.is_relevant(&path, true)
            && !cookie_dir.starts_with(&path)
            && !path.starts_with(cookie_dir)
            && !controls
                .iter()
                .any(|control| control.starts_with(&path) || path.starts_with(control))
        {
            match watcher.unwatch_path(&path) {
                Ok(()) => {
                    watched.remove(&path);
                }
                Err(error) if is_missing_watch(&error) => {
                    watched.remove(&path);
                }
                Err(error) => return Err(error.into()),
            }
        }
    }
    *explicit_watched = desired;
    Ok(())
}

fn route_materialized_interests(
    registry: &SubscriptionRegistry,
    interests: &[PathBuf],
    created: &Path,
) {
    let paths: Vec<_> = interests
        .iter()
        .filter(|interest| interest.starts_with(created) || created.starts_with(interest))
        .filter(|interest| interest.exists())
        .flat_map(|interest| {
            if interest.is_dir() {
                WalkDir::new(interest)
                    .follow_links(false)
                    .into_iter()
                    .filter_map(Result::ok)
                    .map(|entry| entry.into_path())
                    .collect()
            } else {
                vec![interest.clone()]
            }
        })
        .collect();
    if paths.is_empty() {
        return;
    }
    let event = Event {
        paths,
        kind: EventKind::Create(CreateKind::Any),
        attrs: Default::default(),
    };
    route_event(registry, Ok(&event));
}
