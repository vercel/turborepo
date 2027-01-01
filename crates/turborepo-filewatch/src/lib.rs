//! File watching utilities for Turborepo. Includes a file watcher that is
//! designed to work across multiple platforms, with consistent behavior and
//! consistent ordering.

#![deny(clippy::all)]
#![allow(clippy::mutable_key_type)]
#![allow(clippy::disallowed_macros)]

use std::{
    collections::{HashMap, HashSet},
    fmt::Debug,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

use notify::Event;
use thiserror::Error;
use tokio::sync::{broadcast, mpsc, watch};
use tracing::debug;
use turbopath::{AbsoluteSystemPath, AbsoluteSystemPathBuf};

mod backend;
pub mod cookies;
#[cfg(target_os = "macos")]
mod fsevent;
mod optional_watch;
pub mod watch_ignore;

pub use optional_watch::OptionalWatch;
pub use watch_ignore::{WatchIgnore, WatchIgnoreRefresh, WatchIgnoreRefreshFuture};

type EventResult = Result<Event, notify::Error>;

const EVENT_CHANNEL_CAPACITY: usize = 1024;

type EventFilter = dyn Fn(&mut Event) + Send + Sync;

#[derive(Default)]
struct PhysicalInterestState {
    paths: HashSet<PathBuf>,
    controls: Vec<mpsc::UnboundedSender<WatcherControl>>,
}

/// Mutable, explicit physical watch roots for paths that ordinary git-aware
/// recursion would omit. A root may be nonexistent; Linux watches its nearest
/// existing ancestor and extends the watch when the path is created.
#[derive(Clone, Default)]
pub struct WatchInterest(Arc<Mutex<PhysicalInterestState>>);

impl WatchInterest {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn replace(&self, paths: impl IntoIterator<Item = PathBuf>) {
        let paths = paths.into_iter().collect();
        let mut state = self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.paths == paths {
            return;
        }
        state.paths = paths;
        state
            .controls
            .retain(|control| control.send(WatcherControl::Refresh(None)).is_ok());
    }

    pub fn extend(&self, paths: impl IntoIterator<Item = PathBuf>) {
        let mut state = self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let previous_len = state.paths.len();
        state.paths.extend(paths);
        if state.paths.len() == previous_len {
            return;
        }
        state
            .controls
            .retain(|control| control.send(WatcherControl::Refresh(None)).is_ok());
    }

    /// Waits until every attached Linux driver has applied the current roots.
    /// This is a no-op for detached interests and non-Linux backends.
    pub async fn flush(&self) {
        let controls = self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .controls
            .clone();
        for control in controls {
            let (tx, rx) = tokio::sync::oneshot::channel();
            if control.send(WatcherControl::Refresh(Some(tx))).is_ok() {
                let _ = rx.await;
            }
        }
    }

    fn bind(&self, control: mpsc::UnboundedSender<WatcherControl>) {
        let mut state = self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.controls.push(control.clone());
        let _ = control.send(WatcherControl::Refresh(None));
    }

    #[cfg(target_os = "linux")]
    fn paths(&self) -> Vec<PathBuf> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .paths
            .iter()
            .cloned()
            .collect()
    }
}

#[derive(Debug)]
enum WatcherControl {
    Refresh(
        #[cfg_attr(not(target_os = "linux"), expect(dead_code))]
        Option<tokio::sync::oneshot::Sender<()>>,
    ),
}

#[derive(Clone, Debug)]
enum SourceState {
    Starting,
    Ready,
    Failed(Arc<WatchError>),
    Closed,
}

#[derive(Debug, Error)]
pub enum SubscribeError {
    #[error("file watching closed before the subscription was ready")]
    Closed,
    #[error("{0}")]
    Startup(Arc<WatchError>),
}

/// Declares which filesystem paths are relevant to a watcher consumer.
#[derive(Clone)]
pub struct WatchScope {
    filter: Arc<EventFilter>,
    physical: Option<WatchInterest>,
}

impl WatchScope {
    pub fn all() -> Self {
        Self {
            filter: Arc::new(|_| {}),
            physical: None,
        }
    }

    pub fn predicate(predicate: impl Fn(&Path) -> bool + Send + Sync + 'static) -> Self {
        Self {
            filter: Arc::new(move |event| event.paths.retain(|path| predicate(path))),
            physical: None,
        }
    }

    pub fn event_filter(filter: impl Fn(&mut Event) + Send + Sync + 'static) -> Self {
        Self {
            filter: Arc::new(filter),
            physical: None,
        }
    }

    /// Adds explicit physical coverage without changing event filtering.
    pub fn with_physical_interest(mut self, interest: WatchInterest) -> Self {
        self.physical = Some(interest);
        self
    }

    fn filter(&self, event: &mut Event) {
        (self.filter)(event);
    }
}

#[derive(Clone)]
struct SubscriptionEntry {
    scope: WatchScope,
    sender: broadcast::Sender<Result<Event, NotifyError>>,
}

struct SubscriptionRegistry {
    next_id: AtomicU64,
    state: Mutex<SubscriptionRegistryState>,
    control: Option<mpsc::UnboundedSender<WatcherControl>>,
}

#[derive(Default)]
struct SubscriptionRegistryState {
    closed: bool,
    entries: HashMap<u64, SubscriptionEntry>,
}

impl SubscriptionRegistry {
    fn new(control: Option<mpsc::UnboundedSender<WatcherControl>>) -> Self {
        Self {
            next_id: AtomicU64::new(0),
            state: Mutex::new(SubscriptionRegistryState::default()),
            control,
        }
    }

    fn close(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.closed = true;
        state.entries.clear();
    }

    #[cfg(target_os = "linux")]
    fn physical_paths(&self) -> Vec<PathBuf> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .entries
            .values()
            .filter_map(|entry| entry.scope.physical.as_ref())
            .flat_map(WatchInterest::paths)
            .collect()
    }
}

/// A demand-driven source of filesystem events. Each subscription receives only
/// paths matching its declared scope, so irrelevant bursts do not consume its
/// bounded channel capacity.
#[derive(Clone)]
pub struct WatchSource {
    ready: watch::Receiver<SourceState>,
    registry: Arc<SubscriptionRegistry>,
    repository_ignore: Option<Arc<dyn WatchIgnore>>,
}

impl WatchSource {
    #[doc(hidden)]
    pub fn channel() -> (WatchEventSender, Self) {
        let registry = Arc::new(SubscriptionRegistry::new(None));
        let (ready_tx, ready) = watch::channel(SourceState::Starting);
        let source = Self {
            ready,
            registry: registry.clone(),
            repository_ignore: None,
        };
        let _ = ready_tx.send(SourceState::Ready);
        (
            WatchEventSender {
                ready: ready_tx,
                registry,
                repository_ignore: None,
            },
            source,
        )
    }

    #[doc(hidden)]
    pub fn channel_with_ignore(ignore: Arc<dyn WatchIgnore>) -> (WatchEventSender, Self) {
        let (mut sender, mut source) = Self::channel();
        sender.repository_ignore = Some(ignore.clone());
        source.repository_ignore = Some(ignore);
        (sender, source)
    }

    pub fn repository_ignore<T: WatchIgnore>(&self) -> Option<Arc<T>> {
        self.repository_ignore
            .clone()?
            .into_any()
            .downcast::<T>()
            .ok()
    }

    pub async fn ready(&self) -> Result<(), SubscribeError> {
        let mut ready = self.ready.clone();
        let state = ready
            .wait_for(|state| !matches!(state, SourceState::Starting))
            .await
            .map_err(|_| SubscribeError::Closed)?;
        match &*state {
            SourceState::Ready => Ok(()),
            SourceState::Failed(error) => Err(SubscribeError::Startup(error.clone())),
            SourceState::Closed | SourceState::Starting => Err(SubscribeError::Closed),
        }
    }

    pub async fn subscribe(&self, scope: WatchScope) -> Result<WatchSubscription, SubscribeError> {
        let id = self.registry.next_id.fetch_add(1, Ordering::Relaxed);
        let (sender, receiver) = broadcast::channel(EVENT_CHANNEL_CAPACITY);
        {
            let mut state = self
                .registry
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if state.closed {
                return match &*self.ready.borrow() {
                    SourceState::Failed(error) => Err(SubscribeError::Startup(error.clone())),
                    _ => Err(SubscribeError::Closed),
                };
            }
            state.entries.insert(
                id,
                SubscriptionEntry {
                    scope: scope.clone(),
                    sender,
                },
            );
        }

        if let Some(control) = &self.registry.control {
            if let Some(interest) = &scope.physical {
                interest.bind(control.clone());
            } else {
                let _ = control.send(WatcherControl::Refresh(None));
            }
        }

        if let Err(error) = self.ready().await {
            self.registry
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .entries
                .remove(&id);
            return Err(error);
        }

        Ok(WatchSubscription {
            id,
            receiver,
            registry: self.registry.clone(),
        })
    }
}

pub struct WatchEventSender {
    ready: watch::Sender<SourceState>,
    registry: Arc<SubscriptionRegistry>,
    repository_ignore: Option<Arc<dyn WatchIgnore>>,
}

impl WatchEventSender {
    pub fn receiver_count(&self) -> usize {
        self.registry
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .entries
            .len()
    }

    pub async fn send(
        &self,
        event: Result<Event, NotifyError>,
    ) -> Result<(), broadcast::error::SendError<Result<Event, NotifyError>>> {
        let git_control_changed =
            if let (Some(repository_ignore), Ok(event)) = (&self.repository_ignore, &event) {
                match repository_ignore.refresh_for_event(&event.paths).await {
                    Ok(refresh) => refresh.invalidates_consumers,
                    Err(error) => {
                        debug!(%error, "repository ignore refresh failed");
                        false
                    }
                }
            } else {
                false
            };
        if git_control_changed {
            route_event(
                &self.registry,
                Err(NotifyError::invalidation(
                    "Git index or exclude state changed",
                )),
            );
            return Ok(());
        }
        match &event {
            Ok(event) => route_event(&self.registry, Ok(event)),
            Err(error) => route_event(&self.registry, Err(error.clone())),
        }
        Ok(())
    }
}

impl Drop for WatchEventSender {
    fn drop(&mut self) {
        self.registry.close();
        let _ = self.ready.send(SourceState::Closed);
    }
}

pub struct WatchSubscription {
    id: u64,
    receiver: broadcast::Receiver<Result<Event, NotifyError>>,
    registry: Arc<SubscriptionRegistry>,
}

impl WatchSubscription {
    pub async fn recv(
        &mut self,
    ) -> Result<Result<Event, NotifyError>, broadcast::error::RecvError> {
        self.receiver.recv().await
    }
}

impl Drop for WatchSubscription {
    fn drop(&mut self) {
        self.registry
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .entries
            .remove(&self.id);
        if let Some(control) = &self.registry.control {
            let _ = control.send(WatcherControl::Refresh(None));
        }
    }
}

#[derive(Debug, Error)]
pub enum WatchError {
    #[error("filewatching backend error: {0}")]
    Notify(#[from] notify::Error),
    #[error("filewatching stopped")]
    Stopped(#[from] std::sync::mpsc::RecvError),
    #[error("enumerating recursive watch: {0}")]
    WalkDir(#[from] walkdir::Error),
    #[error("enumerating git-aware recursive watch: {0}")]
    Ignore(#[from] ignore::Error),
    #[error("filewatching failed to start: {0}")]
    Setup(String),
    #[cfg(target_os = "macos")]
    #[error("both macOS file-watching backends failed (FSEvents: {fsevents}; polling: {poll})")]
    BackendAttempts {
        fsevents: Box<WatchError>,
        poll: Box<WatchError>,
    },
}

// We want to broadcast the errors we get, but notify::Error does not implement
// Clone. We provide a wrapper that uses an Arc to implement Clone so that we
// can send errors on a broadcast channel.
#[derive(Clone, Debug, Error)]
#[error("{error}")]
pub struct NotifyError {
    error: Arc<notify::Error>,
    invalidation: bool,
}

impl NotifyError {
    fn invalidation(message: &str) -> Self {
        Self {
            error: Arc::new(notify::Error::generic(message)),
            invalidation: true,
        }
    }

    fn fatal(message: String) -> Self {
        Self {
            error: Arc::new(notify::Error::generic(&message)),
            invalidation: false,
        }
    }

    pub fn is_invalidation(&self) -> bool {
        self.invalidation
    }
}

impl From<notify::Error> for NotifyError {
    fn from(value: notify::Error) -> Self {
        Self {
            error: Arc::new(value),
            invalidation: false,
        }
    }
}

pub struct FileSystemWatcher {
    _exit_ch: tokio::sync::oneshot::Sender<()>,
    cookie_dir: AbsoluteSystemPathBuf,
    source: WatchSource,
}

impl FileSystemWatcher {
    pub fn new_with_default_cookie_dir(
        root: &AbsoluteSystemPath,
        repository_ignore: Arc<dyn WatchIgnore>,
    ) -> Result<Self, WatchError> {
        Self::new(
            root,
            root.join_components(&[".turbo", "cookies"]),
            repository_ignore,
        )
    }

    pub fn new(
        root: &AbsoluteSystemPath,
        cookie_dir: AbsoluteSystemPathBuf,
        repository_ignore: Arc<dyn WatchIgnore>,
    ) -> Result<Self, WatchError> {
        tracing::debug!("initing file-system watcher");

        backend::validate_cookie_dir(root, &cookie_dir)?;

        let (exit_ch, exit_signal) = tokio::sync::oneshot::channel();
        let (ready_tx, ready_rx) = watch::channel(SourceState::Starting);
        let (watch_control_tx, watch_control_rx) = backend::active::control_channel();
        let registry = Arc::new(SubscriptionRegistry::new(watch_control_tx));
        let source_repository_ignore = repository_ignore.clone();

        tokio::task::spawn({
            let cookie_dir = cookie_dir.clone();
            let watch_root = root.to_owned();
            let registry = registry.clone();
            let repository_ignore = repository_ignore.clone();
            async move {
                let started = match backend::active::start(
                    watch_root,
                    cookie_dir,
                    repository_ignore,
                    registry.clone(),
                    watch_control_rx,
                )
                .await
                {
                    Ok(started) => started,
                    Err(error) => {
                        let error = Arc::new(error);
                        debug!(%error, "file watcher failed to start");
                        let _ = ready_tx.send(SourceState::Failed(error));
                        registry.close();
                        return;
                    }
                };
                debug!("filewatching ready");

                started.mark_ready();

                if ready_tx.send(SourceState::Ready).is_err() {
                    tracing::debug!("no scoped downstream listeners");
                }

                started.run(exit_signal).await;
                registry.close();
                let _ = ready_tx.send(SourceState::Closed);
            }
        });

        Ok(Self {
            _exit_ch: exit_ch,
            cookie_dir,
            source: WatchSource {
                ready: ready_rx,
                registry,
                repository_ignore: Some(source_repository_ignore),
            },
        })
    }

    /// A convenience method around the sender watcher that waits for file
    /// watching to be ready and then returns a handle to the file stream.
    pub async fn subscribe(&self) -> Result<WatchSubscription, SubscribeError> {
        self.source.subscribe(WatchScope::all()).await
    }

    pub fn watch(&self) -> WatchSource {
        self.source()
    }

    pub fn source(&self) -> WatchSource {
        self.source.clone()
    }

    pub fn cookie_dir(&self) -> &AbsoluteSystemPath {
        &self.cookie_dir
    }
}

fn route_fatal_driver_error(registry: &SubscriptionRegistry, context: &str, error: &WatchError) {
    route_event(
        registry,
        Err(NotifyError::fatal(format!("{context}: {error}"))),
    );
}

fn route_event(registry: &SubscriptionRegistry, event: Result<&Event, NotifyError>) {
    let event = match event {
        Ok(event) if event.need_rescan() => Err(NotifyError::invalidation(
            "file watching backend requires a full rescan",
        )),
        event => event,
    };
    let entries: Vec<_> = registry
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .entries
        .iter()
        .map(|(id, entry)| (*id, entry.clone()))
        .collect();
    let mut closed = Vec::new();
    for (id, entry) in entries {
        let scoped_event = match &event {
            Ok(event) => {
                let mut event = (*event).clone();
                entry.scope.filter(&mut event);
                if event.paths.is_empty() {
                    continue;
                }
                Ok(event)
            }
            Err(error) => Err((*error).clone()),
        };
        if entry.sender.send(scoped_event).is_err() {
            closed.push(id);
        }
    }
    if !closed.is_empty() {
        let mut entries = registry
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for id in closed {
            entries.entries.remove(&id);
        }
    }
}

#[cfg(test)]
mod test {
    use std::{
        assert_matches,
        path::Path,
        sync::{Arc, atomic::AtomicUsize},
        time::Duration,
    };

    #[cfg(not(target_os = "windows"))]
    use notify::event::RenameMode;
    use notify::{Event, EventKind, event::ModifyKind};
    use tokio::sync::{broadcast, mpsc};
    use turbopath::{AbsoluteSystemPath, AbsoluteSystemPathBuf};

    use crate::FileSystemWatcher;

    fn temp_dir() -> (AbsoluteSystemPathBuf, tempfile::TempDir) {
        let tmp = tempfile::tempdir().unwrap();
        let path = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
        (path, tmp)
    }

    struct TestIgnore {
        root: std::path::PathBuf,
        ignored: Arc<std::sync::RwLock<std::collections::HashSet<String>>>,
    }

    impl TestIgnore {
        fn new(root: &Path) -> Arc<Self> {
            Arc::new(Self {
                root: root.to_path_buf(),
                ignored: Arc::new(std::sync::RwLock::new(Self::load(root))),
            })
        }

        fn load(root: &Path) -> std::collections::HashSet<String> {
            std::fs::read_to_string(root.join(".gitignore"))
                .unwrap_or_default()
                .lines()
                .map(|line| line.trim().trim_end_matches('/').to_owned())
                .filter(|line| !line.is_empty())
                .collect()
        }

        fn refresh(&self) {
            *self
                .ignored
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Self::load(&self.root);
        }
    }

    impl crate::WatchIgnore for TestIgnore {
        fn refresh_for_event<'a>(
            &'a self,
            paths: &'a [std::path::PathBuf],
        ) -> crate::WatchIgnoreRefreshFuture<'a> {
            let gitignore = paths.iter().any(|path| {
                path.file_name()
                    .is_some_and(|name| name == std::ffi::OsStr::new(".gitignore"))
            });
            let invalidates_consumers = paths.iter().any(|path| {
                path.file_name()
                    .is_some_and(|name| name == std::ffi::OsStr::new(".gitignore"))
                    && !path.starts_with(&self.root)
            });
            if gitignore {
                self.refresh();
            }
            Box::pin(async move {
                Ok(crate::WatchIgnoreRefresh {
                    invalidates_consumers,
                    previous_controls: gitignore.then(Vec::new),
                })
            })
        }

        fn control_paths(&self) -> Vec<std::path::PathBuf> {
            Vec::new()
        }

        fn is_relevant(&self, path: &Path, _is_dir: bool) -> bool {
            if path
                .components()
                .any(|component| matches!(component.as_os_str().to_str(), Some("dist" | ".cache")))
            {
                return false;
            }
            let Ok(relative) = path.strip_prefix(&self.root) else {
                return true;
            };
            let ignored = self
                .ignored
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            !relative
                .components()
                .any(|component| ignored.contains(component.as_os_str().to_string_lossy().as_ref()))
        }

        fn should_refresh(&self, path: &Path) -> bool {
            path.file_name()
                .is_some_and(|name| name == std::ffi::OsStr::new(".gitignore"))
        }

        fn into_any(self: Arc<Self>) -> Arc<dyn std::any::Any + Send + Sync> {
            self
        }
    }

    fn fs_watcher(root: &AbsoluteSystemPath) -> FileSystemWatcher {
        FileSystemWatcher::new_with_default_cookie_dir(root, TestIgnore::new(root.as_std_path()))
            .unwrap()
    }

    #[test]
    fn missing_watch_errors_are_only_tolerated_during_cleanup() {
        let missing_watch = notify::Error::watch_not_found();
        assert!(crate::backend::is_missing_watch(&missing_watch));
        assert!(!crate::backend::is_not_found(&missing_watch));
        assert!(crate::backend::is_missing_watch(&notify::Error::io(
            std::io::ErrorKind::NotFound.into(),
        )));
        for error in [
            notify::Error::io(std::io::ErrorKind::PermissionDenied.into()),
            notify::Error::generic("backend failure"),
            notify::Error::new(notify::ErrorKind::MaxFilesWatch),
            notify::Error::path_not_found(),
        ] {
            assert!(!crate::backend::is_missing_watch(&error), "{error}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn explicit_watch_cleanup_tolerates_already_removed_watch() {
        use notify::Watcher;

        for ordinary_cleanup in [false, true] {
            let (repo_root, _tmp) = temp_dir();
            let repo_root = repo_root.to_realpath().unwrap();
            repo_root
                .join_component(".gitignore")
                .create_with_contents("dist/\n")
                .unwrap();
            let output = repo_root.join_components(&["apps", "api", "dist"]);
            output.create_dir_all().unwrap();
            let output = output.as_std_path().to_owned();
            let cookie_dir = repo_root.join_components(&[".turbo", "cookies"]);
            let repository_ignore: Arc<dyn super::WatchIgnore> =
                TestIgnore::new(repo_root.as_std_path());
            assert!(!repository_ignore.is_relevant(&output, true));
            let mut watcher =
                crate::backend::active::make_watcher(|_: notify::Result<Event>| {}).unwrap();
            let mut watched = Default::default();
            let mut explicit_watched = Default::default();
            crate::backend::active::refresh_explicit_watches(
                repo_root.as_std_path(),
                cookie_dir.as_std_path(),
                std::slice::from_ref(&output),
                &mut watcher,
                &mut watched,
                &mut explicit_watched,
                repository_ignore.as_ref(),
            )
            .unwrap();
            assert!(watched.contains(&output));
            assert!(explicit_watched.contains(&output));

            if ordinary_cleanup {
                crate::backend::active::reconcile_ordinary_watches(
                    repo_root.as_std_path(),
                    cookie_dir.as_std_path(),
                    &[],
                    &mut watcher,
                    &mut watched,
                    repository_ignore.as_ref(),
                )
                .unwrap();
                assert!(!watched.contains(&output));
            } else {
                watcher.unwatch(&output).unwrap();
            }

            for _ in 0..2 {
                crate::backend::active::refresh_explicit_watches(
                    repo_root.as_std_path(),
                    cookie_dir.as_std_path(),
                    &[],
                    &mut watcher,
                    &mut watched,
                    &mut explicit_watched,
                    repository_ignore.as_ref(),
                )
                .unwrap();
                assert!(!watched.contains(&output));
                assert!(explicit_watched.is_empty());
            }

            crate::backend::active::refresh_explicit_watches(
                repo_root.as_std_path(),
                cookie_dir.as_std_path(),
                std::slice::from_ref(&output),
                &mut watcher,
                &mut watched,
                &mut explicit_watched,
                repository_ignore.as_ref(),
            )
            .unwrap();
            assert!(watched.contains(&output));
            assert!(explicit_watched.contains(&output));
            watcher.unwatch(&output).unwrap();
        }
    }

    #[test]
    fn control_watch_changes_add_new_and_preserve_other_owners() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("repo");
        let added = temp.path().join("added");
        let removed = temp.path().join("removed");
        let ordinary = root.clone();
        let explicit = temp.path().join("explicit");
        for directory in [&root, &added, &removed, &explicit] {
            std::fs::create_dir_all(directory).unwrap();
        }
        let previous = [
            removed.join("control"),
            ordinary.join("control"),
            explicit.join("control"),
        ];
        let current = [added.join("control")];
        let watched = [removed.clone(), ordinary.clone(), explicit.clone()]
            .into_iter()
            .collect();

        let (additions, removals) = crate::backend::control_watch_changes(
            &root,
            &previous,
            &current,
            &watched,
            true,
            crate::backend::allow_all_control_parents,
            |path| path == ordinary || path == explicit,
        );

        assert_eq!(additions, [added].into_iter().collect());
        assert_eq!(removals, [removed].into_iter().collect());
    }

    #[tokio::test]
    async fn scoped_subscription_drops_irrelevant_burst_before_channel() {
        let registry = Arc::new(super::SubscriptionRegistry::new(None));
        let (_ready_tx, ready) = tokio::sync::watch::channel(super::SourceState::Ready);
        let source = super::WatchSource {
            ready,
            registry: registry.clone(),
            repository_ignore: None,
        };
        let mut subscription = source
            .subscribe(super::WatchScope::predicate(|path| {
                !path
                    .components()
                    .any(|component| component.as_os_str() == ".cache")
            }))
            .await
            .unwrap();

        for index in 0..30_000 {
            let event = Event {
                paths: vec![Path::new("repo/.cache").join(format!("output-{index}"))],
                kind: EventKind::Create(notify::event::CreateKind::File),
                attrs: Default::default(),
            };
            super::route_event(&registry, Ok(&event));
        }

        let source_path = Path::new("repo/src/index.ts").to_path_buf();
        let event = Event {
            paths: vec![source_path.clone()],
            kind: EventKind::Create(notify::event::CreateKind::File),
            attrs: Default::default(),
        };
        super::route_event(&registry, Ok(&event));

        let received = subscription.recv().await.unwrap().unwrap();
        assert_eq!(received.paths, vec![source_path]);
    }

    #[tokio::test]
    async fn startup_failure_reaches_waiting_subscriber() {
        let registry = Arc::new(super::SubscriptionRegistry::new(None));
        let (ready_tx, ready) = tokio::sync::watch::channel(super::SourceState::Starting);
        let source = super::WatchSource {
            ready,
            registry: registry.clone(),
            repository_ignore: None,
        };
        let subscription = tokio::spawn({
            let source = source.clone();
            async move { source.subscribe(super::WatchScope::all()).await }
        });
        tokio::task::yield_now().await;

        let cause = Arc::new(super::WatchError::Setup(
            "injected startup failure".to_string(),
        ));
        ready_tx
            .send(super::SourceState::Failed(cause.clone()))
            .unwrap();
        registry.close();

        let error = match subscription.await.unwrap() {
            Ok(_) => panic!("expected startup failure"),
            Err(error) => error,
        };
        let super::SubscribeError::Startup(received) = error else {
            panic!("expected startup failure, got {error}");
        };
        assert!(Arc::ptr_eq(&cause, &received));
    }

    #[tokio::test]
    async fn startup_failure_reaches_late_subscriber() {
        let registry = Arc::new(super::SubscriptionRegistry::new(None));
        let cause = Arc::new(super::WatchError::Setup(
            "retained startup failure".to_string(),
        ));
        let (_ready_tx, ready) =
            tokio::sync::watch::channel(super::SourceState::Failed(cause.clone()));
        registry.close();
        let source = super::WatchSource {
            ready,
            registry,
            repository_ignore: None,
        };

        let error = match source.subscribe(super::WatchScope::all()).await {
            Ok(_) => panic!("expected startup failure"),
            Err(error) => error,
        };
        let super::SubscribeError::Startup(received) = error else {
            panic!("expected startup failure, got {error}");
        };
        assert!(Arc::ptr_eq(&cause, &received));
    }

    #[tokio::test]
    async fn setup_task_failure_preserves_concrete_cause() {
        let (repo_root, _tmp) = temp_dir();
        let repo_root = repo_root.to_realpath().unwrap();
        let blocked_parent = repo_root.join_component("blocked");
        blocked_parent
            .create_with_contents("not a directory")
            .unwrap();
        let watcher = FileSystemWatcher::new(
            &repo_root,
            blocked_parent.join_component("cookies"),
            TestIgnore::new(repo_root.as_std_path()),
        )
        .unwrap();
        let source = watcher.source();

        let error = source.ready().await.unwrap_err();
        assert!(error.to_string().contains("failed to setup cookie dir"));
        let late_error = match source.subscribe(super::WatchScope::all()).await {
            Ok(_) => panic!("expected startup failure"),
            Err(error) => error,
        };
        assert_eq!(late_error.to_string(), error.to_string());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_combined_failure_preserves_both_causes() {
        let error = super::WatchError::BackendAttempts {
            fsevents: Box::new(super::WatchError::Setup("FSEvents cause".to_string())),
            poll: Box::new(super::WatchError::Setup("polling cause".to_string())),
        }
        .to_string();

        assert!(error.contains("FSEvents cause"));
        assert!(error.contains("polling cause"));
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn forced_poll_backend_starts_and_observes_changes() {
        let (repo_root, _tmp) = temp_dir();
        let repo_root = repo_root.to_realpath().unwrap();
        let cookie_dir = repo_root.join_components(&[".turbo", "cookies"]);
        let repository_ignore: Arc<dyn super::WatchIgnore> =
            TestIgnore::new(repo_root.as_std_path());
        let registry = Arc::new(super::SubscriptionRegistry::new(None));
        crate::backend::prepare_cookie_dir(&repo_root, &cookie_dir)
            .await
            .unwrap();
        let _started = crate::backend::active::start_attempt(
            crate::backend::active::MacOsBackend::Poll,
            repo_root.clone(),
            cookie_dir,
            repository_ignore.clone(),
            registry.clone(),
        )
        .await
        .unwrap();
        let (_ready_tx, ready) = tokio::sync::watch::channel(super::SourceState::Ready);
        let source = super::WatchSource {
            ready,
            registry,
            repository_ignore: Some(repository_ignore),
        };
        let mut subscription = source.subscribe(super::WatchScope::all()).await.unwrap();
        let changed = repo_root.join_component("changed.txt");
        changed.create_with_contents("changed").unwrap();

        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let event = subscription.recv().await.unwrap().unwrap();
                if event.paths.iter().any(|path| path == changed.as_std_path()) {
                    break;
                }
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn post_ready_backend_events_route_without_bounded_channel() {
        let (repo_root, _tmp) = temp_dir();
        let repo_root = repo_root.to_realpath().unwrap();
        let registry = Arc::new(super::SubscriptionRegistry::new(None));
        let (_ready_tx, ready) = tokio::sync::watch::channel(super::SourceState::Ready);
        let source = super::WatchSource {
            ready,
            registry: registry.clone(),
            repository_ignore: None,
        };
        let expected = repo_root.join_components(&["src", "index.ts"]);
        let mut subscription = source
            .subscribe(super::WatchScope::predicate({
                let expected = expected.clone();
                move |path| path == expected.as_std_path()
            }))
            .await
            .unwrap();
        let (startup_sender, mut startup_receiver) = mpsc::unbounded_channel();
        let backend_ready = std::sync::atomic::AtomicBool::new(true);
        let ordered_driver_delivery = std::sync::atomic::AtomicBool::new(false);
        let repository_ignore: Arc<dyn super::WatchIgnore> =
            TestIgnore::new(repo_root.as_std_path());

        for index in 0..30_000 {
            crate::backend::recursive::dispatch_event(
                &backend_ready,
                &ordered_driver_delivery,
                &startup_sender,
                &repo_root.join_components(&[".turbo", "cookies", ".turbo-cookie"]),
                &repo_root,
                &registry,
                repository_ignore.as_ref(),
                false,
                Ok(
                    Event::new(EventKind::Create(notify::event::CreateKind::File)).add_path(
                        repo_root
                            .join_components(&[".cache", &format!("output-{index}")])
                            .as_std_path()
                            .to_owned(),
                    ),
                ),
            );
        }
        crate::backend::recursive::dispatch_event(
            &backend_ready,
            &ordered_driver_delivery,
            &startup_sender,
            &repo_root.join_components(&[".turbo", "cookies", ".turbo-cookie"]),
            &repo_root,
            &registry,
            repository_ignore.as_ref(),
            false,
            Ok(
                Event::new(EventKind::Create(notify::event::CreateKind::File))
                    .add_path(expected.as_std_path().to_owned()),
            ),
        );

        assert!(startup_receiver.try_recv().is_err());
        let event = subscription.recv().await.unwrap().unwrap();
        assert_eq!(event.paths, vec![expected.as_std_path().to_owned()]);
    }

    #[test]
    fn post_ready_ignore_events_are_deferred_to_driver() {
        let (repo_root, _tmp) = temp_dir();
        let repo_root = repo_root.to_realpath().unwrap();
        let registry = Arc::new(super::SubscriptionRegistry::new(None));
        let (startup_sender, mut startup_receiver) = mpsc::unbounded_channel();
        let backend_ready = std::sync::atomic::AtomicBool::new(true);
        let ordered_driver_delivery = std::sync::atomic::AtomicBool::new(false);
        let repository_ignore: Arc<dyn super::WatchIgnore> =
            TestIgnore::new(repo_root.as_std_path());
        let gitignore = repo_root.join_component(".gitignore");

        crate::backend::recursive::dispatch_event(
            &backend_ready,
            &ordered_driver_delivery,
            &startup_sender,
            &repo_root.join_components(&[".turbo", "cookies", ".turbo-cookie"]),
            &repo_root,
            &registry,
            repository_ignore.as_ref(),
            false,
            Ok(Event::new(EventKind::Modify(ModifyKind::Any))
                .add_path(gitignore.as_std_path().to_owned())),
        );

        let queued = startup_receiver.try_recv().unwrap().unwrap();
        assert_eq!(queued.paths, vec![gitignore.as_std_path().to_owned()]);

        let source = repo_root.join_components(&["src", "index.ts"]);
        crate::backend::recursive::dispatch_event(
            &backend_ready,
            &ordered_driver_delivery,
            &startup_sender,
            &repo_root.join_components(&[".turbo", "cookies", ".turbo-cookie"]),
            &repo_root,
            &registry,
            repository_ignore.as_ref(),
            false,
            Ok(Event::new(EventKind::Modify(ModifyKind::Any))
                .add_path(source.as_std_path().to_owned())),
        );
        let queued = startup_receiver.try_recv().unwrap().unwrap();
        assert_eq!(queued.paths, vec![source.as_std_path().to_owned()]);
    }

    #[tokio::test]
    async fn fatal_driver_failure_reaches_subscriber_before_close() {
        let registry = Arc::new(super::SubscriptionRegistry::new(None));
        let (_ready_tx, ready) = tokio::sync::watch::channel(super::SourceState::Ready);
        let source = super::WatchSource {
            ready,
            registry: registry.clone(),
            repository_ignore: None,
        };
        let mut subscription = source.subscribe(super::WatchScope::all()).await.unwrap();

        super::route_fatal_driver_error(
            &registry,
            "failed to reconcile filesystem watches",
            &super::WatchError::Setup("injected failure".to_string()),
        );
        registry.close();

        let error = subscription.recv().await.unwrap().unwrap_err();
        assert!(!error.is_invalidation());
        assert!(error.to_string().contains("injected failure"));
    }

    #[tokio::test]
    async fn rescan_events_bypass_subscription_scopes() {
        let (sender, source) = super::WatchSource::channel();
        let mut first = source
            .subscribe(super::WatchScope::predicate(|path| path.ends_with("first")))
            .await
            .unwrap();
        let mut second = source
            .subscribe(super::WatchScope::predicate(|path| {
                path.ends_with("second")
            }))
            .await
            .unwrap();
        sender
            .send(Ok(Event::new(EventKind::Other)
                .set_flag(notify::event::Flag::Rescan)
                .add_path(Path::new("outside-both-scopes").to_path_buf())))
            .await
            .unwrap();

        assert!(first.recv().await.unwrap().is_err());
        assert!(second.recv().await.unwrap().is_err());
    }

    #[tokio::test]
    async fn dropping_scoped_subscription_unregisters_it() {
        let registry = Arc::new(super::SubscriptionRegistry::new(None));
        let (_ready_tx, ready) = tokio::sync::watch::channel(super::SourceState::Ready);
        let source = super::WatchSource {
            ready,
            registry: registry.clone(),
            repository_ignore: None,
        };
        let subscription = source.subscribe(super::WatchScope::all()).await.unwrap();
        assert_eq!(
            registry
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .entries
                .len(),
            1
        );

        drop(subscription);

        assert!(
            registry
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .entries
                .is_empty()
        );
    }

    macro_rules! expect_filesystem_event {
        ($recv:ident, $expected_path:expr, $pattern:pat) => {
            'outer: loop {
                let event = tokio::time::timeout(Duration::from_millis(3000), $recv.recv())
                    .await
                    .expect("timed out waiting for filesystem event")
                    .expect("sender was dropped")
                    .expect("filewatching error");
                for path in event.paths {
                    if path == (&$expected_path as &AbsoluteSystemPath)
                        && matches!(event.kind, $pattern)
                    {
                        break 'outer;
                    }
                }
            }
        };
    }

    static WATCH_COUNT: AtomicUsize = AtomicUsize::new(0);

    async fn expect_watching(recv: &mut super::WatchSubscription, dirs: &[&AbsoluteSystemPath]) {
        for dir in dirs {
            let count = WATCH_COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let filename = dir.join_component(format!("test-{count}").as_str());
            filename.create_with_contents("hello").unwrap();

            expect_filesystem_event!(recv, filename, EventKind::Create(_));
        }
    }

    #[tokio::test]
    async fn test_file_watching() {
        let (repo_root, _tmp_repo_root) = temp_dir();
        let repo_root = repo_root.to_realpath().unwrap();

        repo_root.join_component(".git").create_dir_all().unwrap();
        repo_root
            .join_components(&["node_modules", "some-dep"])
            .create_dir_all()
            .unwrap();
        let parent_path = repo_root.join_component("parent");
        let child_path = parent_path.join_component("child");
        child_path.create_dir_all().unwrap();
        let sibling_path = parent_path.join_component("sibling");
        sibling_path.create_dir_all().unwrap();

        let watcher = fs_watcher(&repo_root);
        let mut recv = watcher.subscribe().await.unwrap();

        expect_watching(&mut recv, &[&repo_root, &parent_path, &child_path]).await;
        let foo_path = child_path.join_component("foo");
        foo_path.create_with_contents("hello").unwrap();
        expect_filesystem_event!(recv, foo_path, EventKind::Create(_));

        let deep_path = sibling_path.join_components(&["deep", "path"]);
        deep_path.create_dir_all().unwrap();
        expect_filesystem_event!(
            recv,
            sibling_path.join_component("deep"),
            EventKind::Create(_)
        );
        expect_filesystem_event!(recv, deep_path, EventKind::Create(_));
        expect_watching(
            &mut recv,
            &[
                &repo_root,
                &parent_path,
                &child_path,
                &deep_path,
                &sibling_path.join_component("deep"),
            ],
        )
        .await;

        let test_file_path = repo_root.join_component("test-file");
        test_file_path
            .create_with_contents("test contents")
            .unwrap();
        expect_filesystem_event!(recv, test_file_path, EventKind::Create(_));
    }

    #[tokio::test]
    async fn test_file_watching_subfolder_deletion() {
        let (repo_root, _tmp_repo_root) = temp_dir();
        let repo_root = repo_root.to_realpath().unwrap();

        repo_root.join_component(".git").create_dir_all().unwrap();
        repo_root
            .join_components(&["node_modules", "some-dep"])
            .create_dir_all()
            .unwrap();
        let parent_path = repo_root.join_component("parent");
        let child_path = parent_path.join_component("child");
        child_path.create_dir_all().unwrap();

        let watcher = fs_watcher(&repo_root);
        let mut recv = watcher.subscribe().await.unwrap();

        expect_watching(&mut recv, &[&repo_root, &parent_path, &child_path]).await;

        parent_path.remove_dir_all().unwrap();
        expect_filesystem_event!(recv, parent_path, EventKind::Remove(_));

        child_path.create_dir_all().unwrap();
        expect_filesystem_event!(recv, parent_path, EventKind::Create(_));
        expect_filesystem_event!(recv, child_path, EventKind::Create(_));

        let foo_path = child_path.join_component("foo");
        foo_path.create_with_contents("hello").unwrap();
        expect_filesystem_event!(recv, foo_path, EventKind::Create(_));
        // We cannot guarantee no more events, windows sends multiple delete
        // events
    }

    #[tokio::test]
    async fn test_file_watching_root_deletion() {
        let (repo_root, _tmp_repo_root) = temp_dir();
        let repo_root = repo_root.to_realpath().unwrap();

        repo_root.join_component(".git").create_dir_all().unwrap();
        repo_root
            .join_components(&["node_modules", "some-dep"])
            .create_dir_all()
            .unwrap();
        let parent_path = repo_root.join_component("parent");
        let child_path = parent_path.join_component("child");
        child_path.create_dir_all().unwrap();

        let watcher = fs_watcher(&repo_root);
        let mut recv = watcher.subscribe().await.unwrap();
        expect_watching(&mut recv, &[&repo_root, &parent_path, &child_path]).await;

        repo_root.remove_dir_all().unwrap();
        expect_filesystem_event!(recv, repo_root, EventKind::Remove(_));
    }

    #[tokio::test]
    async fn test_file_watching_subfolder_rename() {
        let (repo_root, _tmp_repo_root) = temp_dir();
        let repo_root = repo_root.to_realpath().unwrap();

        repo_root.join_component(".git").create_dir_all().unwrap();
        repo_root
            .join_components(&["node_modules", "some-dep"])
            .create_dir_all()
            .unwrap();
        let parent_path = repo_root.join_component("parent");
        let child_path = parent_path.join_component("child");
        child_path.create_dir_all().unwrap();

        let watcher = fs_watcher(&repo_root);
        let mut recv = watcher.subscribe().await.unwrap();
        expect_watching(&mut recv, &[&repo_root, &parent_path, &child_path]).await;

        let new_parent = repo_root.join_component("new_parent");
        parent_path.rename(&new_parent).unwrap();

        expect_filesystem_event!(recv, new_parent, EventKind::Modify(ModifyKind::Name(_)));
    }

    #[tokio::test]
    async fn test_file_watching_root_rename() {
        let (tmp_root, _tmp_repo_root) = temp_dir();
        let tmp_root = tmp_root.to_realpath().unwrap();
        let repo_root = tmp_root.join_component("repo_root");

        repo_root.join_component(".git").create_dir_all().unwrap();
        repo_root
            .join_components(&["node_modules", "some-dep"])
            .create_dir_all()
            .unwrap();
        let parent_path = repo_root.join_component("parent");
        let child_path = parent_path.join_component("child");
        child_path.create_dir_all().unwrap();

        let watcher = fs_watcher(&repo_root);
        let mut recv = watcher.subscribe().await.unwrap();
        expect_watching(&mut recv, &[&repo_root, &parent_path, &child_path]).await;

        let new_repo_root = repo_root.parent().unwrap().join_component("new_repo_root");
        repo_root.rename(&new_repo_root).unwrap();

        expect_filesystem_event!(recv, repo_root, EventKind::Modify(ModifyKind::Name(_)));
    }

    #[tokio::test]
    async fn test_file_watching_symlink_create() {
        let (repo_root, _tmp_repo_root) = temp_dir();
        let repo_root = repo_root.to_realpath().unwrap();

        repo_root.join_component(".git").create_dir_all().unwrap();
        repo_root
            .join_components(&["node_modules", "some-dep"])
            .create_dir_all()
            .unwrap();
        let parent_path = repo_root.join_component("parent");
        let child_path = parent_path.join_component("child");
        child_path.create_dir_all().unwrap();

        let watcher = fs_watcher(&repo_root);
        let mut recv = watcher.subscribe().await.unwrap();
        expect_watching(&mut recv, &[&repo_root, &parent_path, &child_path]).await;

        let symlink_path = repo_root.join_component("symlink");
        symlink_path.symlink_to_dir(child_path.as_str()).unwrap();
        expect_filesystem_event!(recv, symlink_path, EventKind::Create(_));

        let symlink_subfile = symlink_path.join_component("symlink_subfile");
        symlink_subfile.create_with_contents("hello").unwrap();
        let expected_subfile_path = child_path.join_component("symlink_subfile");
        expect_filesystem_event!(recv, expected_subfile_path, EventKind::Create(_));
    }

    #[tokio::test]
    async fn test_file_watching_symlink_delete() {
        let (repo_root, _tmp_repo_root) = temp_dir();
        let repo_root = repo_root.to_realpath().unwrap();

        repo_root.join_component(".git").create_dir_all().unwrap();
        repo_root
            .join_components(&["node_modules", "some-dep"])
            .create_dir_all()
            .unwrap();
        let parent_path = repo_root.join_component("parent");
        let child_path = parent_path.join_component("child");
        child_path.create_dir_all().unwrap();
        let symlink_path = repo_root.join_component("symlink");
        symlink_path.symlink_to_dir(child_path.as_str()).unwrap();

        let watcher = fs_watcher(&repo_root);
        let mut recv = watcher.subscribe().await.unwrap();
        expect_watching(&mut recv, &[&repo_root, &parent_path, &child_path]).await;

        // Note that on Windows, to remove a symlink to a directory
        // remove_dir is required.
        #[cfg(windows)]
        symlink_path.remove_dir().unwrap();
        #[cfg(not(windows))]
        symlink_path.remove().unwrap();
        expect_filesystem_event!(recv, symlink_path, EventKind::Remove(_));
    }

    #[tokio::test]
    async fn test_file_watching_symlink_rename() {
        let (repo_root, _tmp_repo_root) = temp_dir();
        let repo_root = repo_root.to_realpath().unwrap();

        repo_root.join_component(".git").create_dir_all().unwrap();
        repo_root
            .join_components(&["node_modules", "some-dep"])
            .create_dir_all()
            .unwrap();
        let parent_path = repo_root.join_component("parent");
        let child_path = parent_path.join_component("child");
        child_path.create_dir_all().unwrap();
        let symlink_path = repo_root.join_component("symlink");
        symlink_path.symlink_to_dir(child_path.as_str()).unwrap();

        let watcher = fs_watcher(&repo_root);
        let mut recv = watcher.subscribe().await.unwrap();
        expect_watching(&mut recv, &[&repo_root, &parent_path, &child_path]).await;

        let new_symlink_path = repo_root.join_component("new_symlink");
        symlink_path.rename(&new_symlink_path).unwrap();
        expect_filesystem_event!(
            recv,
            new_symlink_path,
            EventKind::Modify(ModifyKind::Name(_))
        );
    }

    // Watching a directory on windows locks it, so we cannot rename it.
    // Since we are recursively watching parents, we also cannot rename parents.
    #[cfg(not(target_os = "windows"))]
    #[tokio::test]
    async fn test_file_watching_root_parent_rename() {
        let (tmp_root, _tmp_repo_root) = temp_dir();
        let tmp_root = tmp_root.to_realpath().unwrap().join_component("layer");
        let repo_root = tmp_root.join_components(&["repo_parent", "repo_root"]);

        repo_root.join_component(".git").create_dir_all().unwrap();
        repo_root
            .join_components(&["node_modules", "some-dep"])
            .create_dir_all()
            .unwrap();
        let parent_path = repo_root.join_component("parent");
        let child_path = parent_path.join_component("child");
        child_path.create_dir_all().unwrap();

        let watcher = fs_watcher(&repo_root);
        let mut recv = watcher.subscribe().await.unwrap();
        expect_watching(&mut recv, &[&repo_root, &parent_path, &child_path]).await;

        let repo_parent = repo_root.parent().unwrap();
        let new_parent = tmp_root.join_component("new_parent");
        repo_parent.rename(&new_parent).unwrap();

        expect_filesystem_event!(
            recv,
            repo_root,
            EventKind::Modify(ModifyKind::Name(RenameMode::From))
        );
    }

    #[tokio::test]
    async fn test_file_watching_root_parent_delete() {
        let (tmp_root, _tmp_repo_root) = temp_dir();
        let tmp_root = tmp_root.to_realpath().unwrap();
        let repo_root = tmp_root.join_components(&["repo_parent", "repo_root"]);

        repo_root.join_component(".git").create_dir_all().unwrap();
        repo_root
            .join_components(&["node_modules", "some-dep"])
            .create_dir_all()
            .unwrap();
        let parent_path = repo_root.join_component("parent");
        let child_path = parent_path.join_component("child");
        child_path.create_dir_all().unwrap();

        let watcher = fs_watcher(&repo_root);
        let mut recv = watcher.subscribe().await.unwrap();
        expect_watching(&mut recv, &[&repo_root, &parent_path, &child_path]).await;

        let repo_parent = repo_root.parent().unwrap();
        repo_parent.remove_dir_all().unwrap();
        expect_filesystem_event!(
            recv,
            repo_root,
            EventKind::Modify(ModifyKind::Name(_)) | EventKind::Remove(_)
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn test_file_watching_hardcoded_exclusions() {
        let (repo_root, _tmp_repo_root) = temp_dir();
        let repo_root = repo_root.to_realpath().unwrap();

        let node_modules = repo_root.join_component("node_modules");
        node_modules
            .join_components(&["some-dep", "lib"])
            .create_dir_all()
            .unwrap();

        let git_dir = repo_root.join_component(".git");
        git_dir.create_dir_all().unwrap();

        let src_dir = repo_root.join_component("src");
        src_dir.create_dir_all().unwrap();

        let watcher = fs_watcher(&repo_root);
        let mut recv = watcher.subscribe().await.unwrap();

        expect_watching(&mut recv, &[&repo_root, &src_dir]).await;

        node_modules
            .join_components(&["some-dep", "lib", "index.js"])
            .create_with_contents("module.exports = {}")
            .unwrap();
        git_dir
            .join_component("COMMIT_EDITMSG")
            .create_with_contents("initial commit")
            .unwrap();

        let sentinel = src_dir.join_component("sentinel.js");
        sentinel.create_with_contents("export {}").unwrap();

        let ignored_dirs = [&node_modules, &git_dir];
        loop {
            let event = tokio::time::timeout(Duration::from_millis(3000), recv.recv())
                .await
                .expect("timed out waiting for sentinel event")
                .expect("sender was dropped")
                .expect("filewatching error");
            for path in &event.paths {
                for ignored in &ignored_dirs {
                    assert!(
                        !path.starts_with(ignored.as_std_path()),
                        "received unexpected event from excluded dir {ignored}: {path:?}"
                    );
                }
            }
            if event.paths.iter().any(|p| {
                let p: &std::path::Path = p;
                p == (&sentinel as &AbsoluteSystemPath)
            }) {
                break;
            }
        }
    }

    #[cfg(target_os = "linux")]
    async fn assert_unseen_before_sentinel(
        recv: &mut super::WatchSubscription,
        unseen: &AbsoluteSystemPath,
        sentinel: &AbsoluteSystemPath,
    ) {
        loop {
            let event = tokio::time::timeout(Duration::from_secs(3), recv.recv())
                .await
                .expect("timed out waiting for sentinel")
                .expect("watch source closed")
                .expect("filewatching error");
            assert!(
                event.paths.iter().all(|path| !path.starts_with(unseen)),
                "received event from physically pruned tree: {:?}",
                event.paths
            );
            if event.paths.iter().any(|path| path == sentinel) {
                return;
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn ignored_startup_tree_is_not_watched() {
        let (repo_root, _tmp) = temp_dir();
        let repo_root = repo_root.to_realpath().unwrap();
        repo_root
            .join_component(".gitignore")
            .create_with_contents("ignored/\n")
            .unwrap();
        let ignored = repo_root.join_components(&["ignored", "nested"]);
        ignored.create_dir_all().unwrap();

        let watcher = fs_watcher(&repo_root);
        let mut recv = watcher.subscribe().await.unwrap();
        let unseen = ignored.join_component("file");
        unseen.create_with_contents("ignored").unwrap();
        let sentinel = repo_root.join_component("sentinel");
        sentinel.create_with_contents("seen").unwrap();
        assert_unseen_before_sentinel(&mut recv, &unseen, &sentinel).await;
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn explicit_ignored_interest_is_watched() {
        let (repo_root, _tmp) = temp_dir();
        let repo_root = repo_root.to_realpath().unwrap();
        repo_root
            .join_component(".gitignore")
            .create_with_contents("ignored/\n")
            .unwrap();
        let ignored = repo_root.join_component("ignored");
        ignored.create_dir_all().unwrap();

        let watcher = fs_watcher(&repo_root);
        let interest = super::WatchInterest::new();
        interest.replace([ignored.as_std_path().to_owned()]);
        let mut recv = watcher
            .source()
            .subscribe(super::WatchScope::all().with_physical_interest(interest.clone()))
            .await
            .unwrap();
        interest.flush().await;

        let file = ignored.join_component("output");
        file.create_with_contents("watched").unwrap();
        expect_filesystem_event!(recv, file, EventKind::Create(_));
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn nonexistent_explicit_interest_is_watched_after_creation() {
        let (repo_root, _tmp) = temp_dir();
        let repo_root = repo_root.to_realpath().unwrap();
        repo_root
            .join_component(".gitignore")
            .create_with_contents("ignored/\n")
            .unwrap();
        let future_dir = repo_root.join_components(&["ignored", "generated", "deep"]);

        let watcher = fs_watcher(&repo_root);
        let interest = super::WatchInterest::new();
        interest.replace([future_dir.as_std_path().to_owned()]);
        let mut recv = watcher
            .source()
            .subscribe(super::WatchScope::all().with_physical_interest(interest.clone()))
            .await
            .unwrap();
        interest.flush().await;

        future_dir.create_dir_all().unwrap();
        let file = future_dir.join_component("input");
        file.create_with_contents("watched").unwrap();
        expect_filesystem_event!(recv, file, EventKind::Create(_));
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn existing_ignored_interest_is_watched_after_recreation() {
        let (repo_root, _tmp) = temp_dir();
        let repo_root = repo_root.to_realpath().unwrap();
        repo_root
            .join_component(".gitignore")
            .create_with_contents("ignored/\n")
            .unwrap();
        let ignored = repo_root.join_component("ignored");
        ignored.create_dir_all().unwrap();

        let watcher = fs_watcher(&repo_root);
        let interest = super::WatchInterest::new();
        interest.replace([ignored.as_std_path().to_owned()]);
        let mut recv = watcher
            .source()
            .subscribe(super::WatchScope::all().with_physical_interest(interest.clone()))
            .await
            .unwrap();
        interest.flush().await;

        ignored.remove_dir_all().unwrap();
        expect_filesystem_event!(recv, ignored, EventKind::Remove(_));
        ignored.create_dir_all().unwrap();
        let file = ignored.join_component("recreated-output");
        file.create_with_contents("watched").unwrap();
        expect_filesystem_event!(recv, file, EventKind::Create(_));
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn newly_created_uninterested_ignored_dir_is_not_recursed() {
        let (repo_root, _tmp) = temp_dir();
        let repo_root = repo_root.to_realpath().unwrap();
        repo_root
            .join_component(".gitignore")
            .create_with_contents("ignored/\n")
            .unwrap();
        let watcher = fs_watcher(&repo_root);
        let mut recv = watcher.subscribe().await.unwrap();

        let ignored = repo_root.join_components(&["ignored", "nested"]);
        ignored.create_dir_all().unwrap();
        let unseen = ignored.join_component("file");
        unseen.create_with_contents("ignored").unwrap();
        let sentinel = repo_root.join_component("sentinel");
        sentinel.create_with_contents("seen").unwrap();
        assert_unseen_before_sentinel(&mut recv, &unseen, &sentinel).await;
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn gitignore_changes_reconcile_physical_watches() {
        let (repo_root, _tmp) = temp_dir();
        let repo_root = repo_root.to_realpath().unwrap();
        let gitignore = repo_root.join_component(".gitignore");
        gitignore.create_with_contents("ignored/\n").unwrap();
        let ignored = repo_root.join_component("ignored");
        ignored.create_dir_all().unwrap();

        let watcher = fs_watcher(&repo_root);
        let mut recv = watcher.subscribe().await.unwrap();

        gitignore.create_with_contents("").unwrap();
        expect_filesystem_event!(recv, gitignore, EventKind::Modify(_));
        let newly_visible = ignored.join_component("visible");
        newly_visible.create_with_contents("visible").unwrap();
        expect_filesystem_event!(recv, newly_visible, EventKind::Create(_));

        gitignore.create_with_contents("ignored/\n").unwrap();
        expect_filesystem_event!(recv, gitignore, EventKind::Modify(_));
        let newly_hidden = ignored.join_component("hidden");
        newly_hidden.create_with_contents("hidden").unwrap();
        let sentinel = repo_root.join_component("sentinel-after-reignore");
        sentinel.create_with_contents("seen").unwrap();
        assert_unseen_before_sentinel(&mut recv, &newly_hidden, &sentinel).await;
    }

    #[tokio::test]
    async fn test_close() {
        let (repo_root, _tmp_repo_root) = temp_dir();
        let repo_root = repo_root.to_realpath().unwrap();

        let mut recv = {
            let watcher = fs_watcher(&repo_root);
            watcher.subscribe().await.unwrap()
        };

        tokio::time::timeout(Duration::from_millis(100), async move {
            loop {
                if let Err(e) = recv.recv().await {
                    assert_matches!(e, broadcast::error::RecvError::Closed);
                    return;
                }
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn scoped_subscription_closes_with_watcher() {
        let (repo_root, _tmp_repo_root) = temp_dir();
        let repo_root = repo_root.to_realpath().unwrap();

        let watcher = fs_watcher(&repo_root);
        let source = watcher.source();
        let mut subscription = source.subscribe(super::WatchScope::all()).await.unwrap();
        drop(watcher);

        tokio::time::timeout(Duration::from_millis(100), async {
            loop {
                if matches!(
                    subscription.recv().await,
                    Err(broadcast::error::RecvError::Closed)
                ) {
                    break;
                }
            }
        })
        .await
        .unwrap();
        assert!(matches!(
            source.subscribe(super::WatchScope::all()).await,
            Err(super::SubscribeError::Closed)
        ));
    }

    #[test]
    fn cookie_dir_outside_root_is_rejected() {
        let (outer, _tmp) = temp_dir();
        let outer = outer.to_realpath().unwrap();
        let repo_root = outer.join_component("repo");
        let outside_cookie = outer.join_component("other-cookies");
        repo_root.create_dir_all().unwrap();
        outside_cookie.create_dir_all().unwrap();

        let err = match FileSystemWatcher::new(
            &repo_root,
            outside_cookie,
            TestIgnore::new(repo_root.as_std_path()),
        ) {
            Ok(_) => panic!("expected cookie directory outside root to fail"),
            Err(err) => err,
        };
        assert!(matches!(err, super::WatchError::Setup(_)), "{err}");
    }

    #[tokio::test]
    async fn cookie_dir_symlink_is_rejected_without_touching_external_directory() {
        for cookies_is_symlink in [false, true] {
            let (outer, _tmp) = temp_dir();
            let outer = outer.to_realpath().unwrap();
            let repo_root = outer.join_component("repo");
            let external = outer.join_component("external");
            repo_root.create_dir_all().unwrap();
            external.create_dir_all().unwrap();
            let external_cookies = external.join_component("cookies");
            external_cookies.create_dir_all().unwrap();
            let sentinel = external_cookies.join_component("keep.txt");
            sentinel.create_with_contents("keep").unwrap();

            if cookies_is_symlink {
                repo_root.join_component(".turbo").create_dir_all().unwrap();
                repo_root
                    .join_components(&[".turbo", "cookies"])
                    .symlink_to_dir(external_cookies.as_str())
                    .unwrap();
            } else {
                repo_root
                    .join_component(".turbo")
                    .symlink_to_dir(external.as_str())
                    .unwrap();
            }

            let err = match FileSystemWatcher::new_with_default_cookie_dir(
                &repo_root,
                TestIgnore::new(repo_root.as_std_path()),
            ) {
                Ok(watcher) => {
                    let _ = watcher.source().ready().await;
                    panic!(
                        "expected symlink rejection (sentinel exists: {})",
                        sentinel.exists()
                    )
                }
                Err(err) => err,
            };
            assert!(matches!(err, super::WatchError::Setup(_)), "{err}");
            assert!(sentinel.exists(), "external file was removed");
            assert!(external_cookies.exists(), "external directory was removed");
        }
    }

    #[tokio::test]
    async fn prepare_cookie_dir_preserves_unrelated_files_and_clears_cookies() {
        let (outer, _tmp) = temp_dir();
        let outer = outer.to_realpath().unwrap();
        let repo_root = outer.join_component("repo");
        repo_root.create_dir_all().unwrap();
        let cookie_dir = repo_root.join_components(&[".turbo", "cookies"]);
        cookie_dir.create_dir_all().unwrap();
        let stale_cookie = cookie_dir.join_component("1.cookie");
        let stale_readiness = cookie_dir.join_component(".turbo-cookie");
        let unrelated = cookie_dir.join_component("keep.txt");
        let nested = cookie_dir.join_component("nested");
        let nested_file = nested.join_component("keep.txt");
        stale_cookie.create_with_contents("stale").unwrap();
        stale_readiness.create_with_contents("stale").unwrap();
        unrelated.create_with_contents("keep").unwrap();
        nested.create_dir_all().unwrap();
        nested_file.create_with_contents("keep").unwrap();

        crate::backend::prepare_cookie_dir(&repo_root, &cookie_dir)
            .await
            .unwrap();

        assert!(!stale_cookie.exists());
        assert!(!stale_readiness.exists());
        assert!(unrelated.exists());
        assert!(nested_file.exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn prepare_cookie_dir_removes_case_variant_cookie_links() {
        let (outer, _tmp) = temp_dir();
        let outer = outer.to_realpath().unwrap();
        let repo_root = outer.join_component("repo");
        repo_root.create_dir_all().unwrap();
        let external = outer.join_component("external.txt");
        external.create_with_contents("keep").unwrap();
        let cookie_dir = repo_root.join_components(&[".turbo", "cookies"]);
        cookie_dir.create_dir_all().unwrap();
        let stale_readiness = cookie_dir.join_component(".TURBO-COOKIE");
        let stale_numbered = cookie_dir.join_component("7.COOKIE");
        stale_readiness.symlink_to_file(external.as_str()).unwrap();
        stale_numbered.symlink_to_file(external.as_str()).unwrap();

        crate::backend::prepare_cookie_dir(&repo_root, &cookie_dir)
            .await
            .unwrap();

        assert!(
            std::fs::symlink_metadata(stale_readiness.as_std_path()).is_err(),
            "case-variant readiness cookie link must be removed"
        );
        assert!(
            std::fs::symlink_metadata(stale_numbered.as_std_path()).is_err(),
            "case-variant numbered cookie link must be removed"
        );
        assert!(external.exists(), "external target must be preserved");
    }

    #[test]
    fn control_watch_policy_handles_in_root_and_filter() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("repo");
        let in_root_git = root.join(".git");
        let allowed_external = temp.path().join("allowed-external");
        let rejected_external = temp.path().join("rejected-external");
        for directory in [&root, &in_root_git, &allowed_external, &rejected_external] {
            std::fs::create_dir_all(directory).unwrap();
        }
        let controls = [
            in_root_git.join("index"),
            allowed_external.join("exclude"),
            rejected_external.join("exclude"),
        ];
        let watched = Default::default();

        let (manual_additions, _) = crate::backend::control_watch_changes(
            &root,
            &[],
            &controls,
            &watched,
            true,
            crate::backend::allow_all_control_parents,
            |_| false,
        );
        assert!(manual_additions.contains(&in_root_git));
        assert!(manual_additions.contains(&allowed_external));
        assert!(manual_additions.contains(&rejected_external));

        let (recursive_additions, _) = crate::backend::control_watch_changes(
            &root,
            &[],
            &controls,
            &watched,
            false,
            |_repo_root, _control, parent| parent != rejected_external,
            |_| false,
        );
        assert!(!recursive_additions.contains(&in_root_git));
        assert!(recursive_additions.contains(&allowed_external));
        assert!(!recursive_additions.contains(&rejected_external));
    }

    #[test]
    fn ancestor_filter_drops_siblings_and_rewrites_ancestor_modifications() {
        let (outer, _tmp) = temp_dir();
        let outer = outer.to_realpath().unwrap();
        let ancestor = outer.join_component("workspace");
        let repo_root = ancestor.join_component("repo");
        let in_root = repo_root.join_components(&["src", "index.ts"]);
        let sibling = ancestor.join_component("sibling-repo");

        let mut modify_event = Event::new(EventKind::Modify(ModifyKind::Any))
            .add_path(in_root.as_std_path().to_owned())
            .add_path(sibling.as_std_path().to_owned())
            .add_path(ancestor.as_std_path().to_owned());
        crate::backend::ancestors::filter_relevant(&repo_root, &mut modify_event);
        assert_eq!(
            modify_event.paths,
            vec![
                in_root.as_std_path().to_owned(),
                repo_root.as_std_path().to_owned(),
            ]
        );

        let mut create_event = Event::new(EventKind::Create(notify::event::CreateKind::Any))
            .add_path(sibling.as_std_path().to_owned())
            .add_path(ancestor.as_std_path().to_owned());
        crate::backend::ancestors::filter_relevant(&repo_root, &mut create_event);
        assert_eq!(create_event.paths, vec![ancestor.as_std_path().to_owned()]);
    }

    #[tokio::test]
    async fn recursive_driver_starts_filters_ancestors_and_refreshes_outside_ignore() {
        use std::sync::Mutex;

        use notify::{EventHandler, RecursiveMode};

        struct RecordingWatcher {
            watched: Arc<Mutex<Vec<(std::path::PathBuf, RecursiveMode)>>>,
        }

        impl crate::backend::WatchHandle for RecordingWatcher {
            fn watch_path(
                &mut self,
                path: &Path,
                recursive_mode: RecursiveMode,
            ) -> notify::Result<()> {
                self.watched
                    .lock()
                    .unwrap()
                    .push((path.to_owned(), recursive_mode));
                Ok(())
            }

            fn unwatch_path(&mut self, _path: &Path) -> notify::Result<()> {
                Ok(())
            }
        }

        let (outer, _tmp) = temp_dir();
        let outer = outer.to_realpath().unwrap();
        let repo_root = outer.join_component("repo");
        repo_root.create_dir_all().unwrap();
        let cookie_dir = repo_root.join_components(&[".turbo", "cookies"]);
        crate::backend::prepare_cookie_dir(&repo_root, &cookie_dir)
            .await
            .unwrap();
        let cookie_path = cookie_dir.join_component(".turbo-cookie");
        let repository_ignore: Arc<dyn super::WatchIgnore> =
            TestIgnore::new(repo_root.as_std_path());
        let registry = Arc::new(super::SubscriptionRegistry::new(None));

        let strict_err = crate::backend::recursive::start_recursive(
            repo_root.clone(),
            cookie_dir.clone(),
            repository_ignore.clone(),
            registry.clone(),
            move |mut handler| {
                handler.handle_event(Err(notify::Error::generic("initial scan failed")));
                Ok(RecordingWatcher {
                    watched: Arc::new(Mutex::new(Vec::new())),
                })
            },
            crate::backend::recursive::RecursivePolicy {
                watch_ancestors: false,
                ignore_startup_errors: false,
                control_watch: crate::backend::recursive::ControlWatchPolicy::ParentDirectories {
                    allow_parent: crate::backend::allow_all_control_parents,
                },
            },
        )
        .await;
        let strict_err = match strict_err {
            Ok(_) => panic!("expected strict recursive startup to fail on initial error"),
            Err(err) => err,
        };
        assert!(strict_err.to_string().contains("initial scan failed"));

        crate::backend::prepare_cookie_dir(&repo_root, &cookie_dir)
            .await
            .unwrap();
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let recorded_clone = recorded.clone();
        let (event_tx, mut event_rx) = mpsc::unbounded_channel();
        let cookie_for_task = cookie_path.clone();

        let started = crate::backend::recursive::start_recursive(
            repo_root.clone(),
            cookie_dir.clone(),
            repository_ignore.clone(),
            registry.clone(),
            move |mut handler| {
                handler.handle_event(Err(notify::Error::generic("unreadable descendant")));
                handler.handle_event(Ok(Event::new(EventKind::Create(
                    notify::event::CreateKind::File,
                ))
                .add_path(cookie_for_task.as_std_path().to_owned())));
                tokio::spawn(async move {
                    while let Some(event) = event_rx.recv().await {
                        handler.handle_event(event);
                    }
                });
                Ok(RecordingWatcher {
                    watched: recorded_clone,
                })
            },
            crate::backend::recursive::RecursivePolicy {
                watch_ancestors: true,
                ignore_startup_errors: true,
                control_watch: crate::backend::recursive::ControlWatchPolicy::ParentDirectories {
                    allow_parent: crate::backend::allow_all_control_parents,
                },
            },
        )
        .await
        .unwrap();

        {
            let recorded = recorded.lock().unwrap();
            assert!(
                recorded.contains(&(repo_root.as_std_path().to_owned(), RecursiveMode::Recursive))
            );
            assert!(
                recorded.contains(&(outer.as_std_path().to_owned(), RecursiveMode::NonRecursive))
            );
        }

        let (_ready_tx, ready) = tokio::sync::watch::channel(super::SourceState::Ready);
        let source = super::WatchSource {
            ready,
            registry: registry.clone(),
            repository_ignore: Some(repository_ignore),
        };
        let mut subscription = source.subscribe(super::WatchScope::all()).await.unwrap();

        started.mark_ready();
        let (exit_tx, exit_rx) = tokio::sync::oneshot::channel();
        let driver = tokio::spawn(started.run(exit_rx));

        let sibling_file = outer.join_component("unrelated-sibling.txt");
        let in_root_file = repo_root.join_component("tracked.txt");
        event_tx
            .send(Ok(Event::new(EventKind::Create(
                notify::event::CreateKind::File,
            ))
            .add_path(sibling_file.as_std_path().to_owned())))
            .unwrap();
        event_tx
            .send(Ok(Event::new(EventKind::Create(
                notify::event::CreateKind::File,
            ))
            .add_path(in_root_file.as_std_path().to_owned())))
            .unwrap();
        let received = tokio::time::timeout(Duration::from_secs(2), subscription.recv())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(received.paths, vec![in_root_file.as_std_path().to_owned()]);

        let parent_gitignore = outer.join_component(".gitignore");
        event_tx
            .send(Ok(Event::new(EventKind::Modify(ModifyKind::Any))
                .add_path(parent_gitignore.as_std_path().to_owned())))
            .unwrap();
        let invalidation = tokio::time::timeout(Duration::from_secs(2), subscription.recv())
            .await
            .unwrap()
            .unwrap()
            .unwrap_err();
        assert!(invalidation.is_invalidation());

        let _ = exit_tx.send(());
        driver.await.unwrap();
    }

    #[tokio::test]
    async fn exact_control_watch_omits_home_parent_and_detects_external_ignore_updates() {
        use std::sync::{Mutex, RwLock};

        use notify::{EventHandler, RecursiveMode};

        struct RecordingWatcher(Arc<Mutex<Vec<(std::path::PathBuf, RecursiveMode)>>>);

        impl crate::backend::WatchHandle for RecordingWatcher {
            fn watch_path(&mut self, path: &Path, mode: RecursiveMode) -> notify::Result<()> {
                self.0.lock().unwrap().push((path.to_owned(), mode));
                Ok(())
            }

            fn unwatch_path(&mut self, _path: &Path) -> notify::Result<()> {
                Ok(())
            }
        }

        struct ExternalControlIgnore {
            git_config: std::path::PathBuf,
            next_global: std::path::PathBuf,
            controls: RwLock<Vec<std::path::PathBuf>>,
            loaded_next_rules: RwLock<Option<String>>,
        }

        impl crate::WatchIgnore for ExternalControlIgnore {
            fn refresh_for_event<'a>(
                &'a self,
                paths: &'a [std::path::PathBuf],
            ) -> crate::WatchIgnoreRefreshFuture<'a> {
                let mut controls = self.controls.write().unwrap();
                let previous = controls.clone();
                let config_changed = paths.iter().any(|path| path == &self.git_config);
                let control_changed = paths.iter().any(|path| controls.contains(path));
                if config_changed {
                    *controls = vec![self.git_config.clone(), self.next_global.clone()];
                    *self.loaded_next_rules.write().unwrap() =
                        std::fs::read_to_string(&self.next_global).ok();
                    // Simulate an edit to the new excludes file between this
                    // config refresh read and `ControlFileWatcher::reconcile`
                    // snapshotting its baseline.
                    std::fs::write(&self.next_global, "v2/\n").unwrap();
                } else if paths.iter().any(|path| path == &self.next_global) {
                    *self.loaded_next_rules.write().unwrap() =
                        std::fs::read_to_string(&self.next_global).ok();
                }
                Box::pin(async move {
                    Ok(crate::WatchIgnoreRefresh {
                        invalidates_consumers: config_changed || control_changed,
                        previous_controls: (config_changed || control_changed).then_some(previous),
                    })
                })
            }

            fn control_paths(&self) -> Vec<std::path::PathBuf> {
                self.controls.read().unwrap().clone()
            }

            fn is_relevant(&self, _path: &Path, _is_dir: bool) -> bool {
                true
            }

            fn should_refresh(&self, path: &Path) -> bool {
                self.controls.read().unwrap().iter().any(|c| c == path)
            }

            fn into_any(self: Arc<Self>) -> Arc<dyn std::any::Any + Send + Sync> {
                self
            }
        }

        async fn expect_invalidation(sub: &mut super::WatchSubscription) {
            let err = tokio::time::timeout(Duration::from_secs(2), sub.recv())
                .await
                .unwrap()
                .unwrap()
                .unwrap_err();
            assert!(err.is_invalidation());
        }

        let (home, _tmp) = temp_dir();
        let home = home.to_realpath().unwrap();
        let repo_root = home.join_component("repo");
        repo_root.create_dir_all().unwrap();
        let git_config = repo_root.join_components(&[".git", "config"]);
        git_config.ensure_dir().unwrap();
        git_config.create_with_contents("[core]\n").unwrap();
        let global_ignore = home.join_component(".gitignore_global");
        global_ignore.create_with_contents("aaa/\n").unwrap();
        let missing_control = home.join_components(&[".config", "git", "ignore"]);
        let next_global_ignore = home.join_component(".gitignore_next");
        next_global_ignore.create_with_contents("v1/\n").unwrap();
        let sibling_icons = home.join_components(&["sibling", "node_modules", "icons"]);
        sibling_icons.create_dir_all().unwrap();

        let cookie_dir = repo_root.join_components(&[".turbo", "cookies"]);
        crate::backend::prepare_cookie_dir(&repo_root, &cookie_dir)
            .await
            .unwrap();
        let cookie_path = cookie_dir.join_component(".turbo-cookie");

        let external_ignore = Arc::new(ExternalControlIgnore {
            git_config: git_config.as_std_path().to_owned(),
            next_global: next_global_ignore.as_std_path().to_owned(),
            controls: RwLock::new(vec![
                git_config.as_std_path().to_owned(),
                global_ignore.as_std_path().to_owned(),
                missing_control.as_std_path().to_owned(),
            ]),
            loaded_next_rules: RwLock::new(None),
        });
        let repository_ignore: Arc<dyn super::WatchIgnore> = external_ignore.clone();
        let registry = Arc::new(super::SubscriptionRegistry::new(None));
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let recorded_clone = recorded.clone();
        let (event_tx, mut event_rx) = mpsc::unbounded_channel();

        let started = crate::backend::recursive::start_recursive(
            repo_root.clone(),
            cookie_dir,
            repository_ignore.clone(),
            registry.clone(),
            move |mut handler| {
                handler.handle_event(Ok(Event::new(EventKind::Create(
                    notify::event::CreateKind::File,
                ))
                .add_path(cookie_path.as_std_path().to_owned())));
                tokio::spawn(async move {
                    while let Some(event) = event_rx.recv().await {
                        handler.handle_event(event);
                    }
                });
                Ok(RecordingWatcher(recorded_clone))
            },
            crate::backend::recursive::RecursivePolicy {
                watch_ancestors: false,
                ignore_startup_errors: false,
                control_watch: crate::backend::recursive::ControlWatchPolicy::ExactPaths {
                    poll_interval: Duration::from_millis(20),
                },
            },
        )
        .await
        .unwrap();

        assert_eq!(
            recorded.lock().unwrap().as_slice(),
            &[(repo_root.as_std_path().to_owned(), RecursiveMode::Recursive)],
            "primary recursive watcher must watch only repo_root, never $HOME"
        );

        let (_ready_tx, ready) = tokio::sync::watch::channel(super::SourceState::Ready);
        let source = super::WatchSource {
            ready,
            registry,
            repository_ignore: Some(repository_ignore),
        };
        let mut subscription = source.subscribe(super::WatchScope::all()).await.unwrap();

        started.mark_ready();
        let (exit_tx, exit_rx) = tokio::sync::oneshot::channel();
        let driver = tokio::spawn(started.run(exit_rx));

        for i in 0..50 {
            let file = sibling_icons.join_component(&format!("icon-{i}.svg"));
            file.create_with_contents("<svg/>").unwrap();
            file.remove_file().unwrap();
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(120), subscription.recv())
                .await
                .is_err(),
            "changes in a sibling directory under $HOME must not emit events or invalidations"
        );

        global_ignore.create_with_contents("bbb/\n").unwrap();
        expect_invalidation(&mut subscription).await;

        let staging = home.join_component(".gitignore_global.tmp");
        staging.create_with_contents("ccc/\n").unwrap();
        std::fs::rename(staging.as_std_path(), global_ignore.as_std_path()).unwrap();
        expect_invalidation(&mut subscription).await;

        global_ignore.remove_file().unwrap();
        expect_invalidation(&mut subscription).await;

        global_ignore.create_with_contents("ddd/\n").unwrap();
        expect_invalidation(&mut subscription).await;

        missing_control.ensure_dir().unwrap();
        missing_control.create_with_contents("ignored/\n").unwrap();
        expect_invalidation(&mut subscription).await;

        event_tx
            .send(Ok(Event::new(EventKind::Modify(ModifyKind::Any))
                .add_path(git_config.as_std_path().to_owned())))
            .unwrap();
        expect_invalidation(&mut subscription).await;
        expect_invalidation(&mut subscription).await;
        assert_eq!(
            external_ignore.loaded_next_rules.read().unwrap().as_deref(),
            Some("v2/\n"),
            "edit between config refresh and reconcile baseline must trigger one follow-up refresh"
        );

        global_ignore.create_with_contents("eee/\n").unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(120), subscription.recv())
                .await
                .is_err(),
            "unchanged watch set and retired control file must not loop or emit invalidations"
        );

        next_global_ignore.create_with_contents("v3/\n").unwrap();
        expect_invalidation(&mut subscription).await;
        assert_eq!(
            external_ignore.loaded_next_rules.read().unwrap().as_deref(),
            Some("v3/\n")
        );

        let _ = exit_tx.send(());
        driver.await.unwrap();
    }

    #[tokio::test]
    async fn service_cookie_synchronizes_external_control_watcher_before_delivery() {
        use std::sync::RwLock;

        use notify::EventHandler;

        struct NoopWatch;

        impl crate::backend::WatchHandle for NoopWatch {
            fn watch_path(
                &mut self,
                _path: &Path,
                _mode: notify::RecursiveMode,
            ) -> notify::Result<()> {
                Ok(())
            }

            fn unwatch_path(&mut self, _path: &Path) -> notify::Result<()> {
                Ok(())
            }
        }

        struct GlobalIgnore {
            global: std::path::PathBuf,
            loaded_rules: RwLock<Option<String>>,
        }

        impl crate::WatchIgnore for GlobalIgnore {
            fn refresh_for_event<'a>(
                &'a self,
                paths: &'a [std::path::PathBuf],
            ) -> crate::WatchIgnoreRefreshFuture<'a> {
                let matched = paths.iter().any(|path| path == &self.global);
                if matched {
                    *self.loaded_rules.write().unwrap() =
                        std::fs::read_to_string(&self.global).ok();
                }
                Box::pin(async move {
                    Ok(crate::WatchIgnoreRefresh {
                        invalidates_consumers: matched,
                        previous_controls: None,
                    })
                })
            }

            fn control_paths(&self) -> Vec<std::path::PathBuf> {
                vec![self.global.clone()]
            }

            fn is_relevant(&self, _path: &Path, _is_dir: bool) -> bool {
                true
            }

            fn should_refresh(&self, path: &Path) -> bool {
                path == self.global
            }

            fn into_any(self: Arc<Self>) -> Arc<dyn std::any::Any + Send + Sync> {
                self
            }
        }

        let (home, _tmp) = temp_dir();
        let home = home.to_realpath().unwrap();
        let repo_root = home.join_component("repo");
        repo_root.create_dir_all().unwrap();
        let global_ignore = home.join_component(".gitignore_global");
        global_ignore.create_with_contents("v1/\n").unwrap();

        let cookie_dir = repo_root.join_components(&[".turbo", "cookies"]);
        crate::backend::prepare_cookie_dir(&repo_root, &cookie_dir)
            .await
            .unwrap();
        let readiness_cookie = cookie_dir.join_component(".turbo-cookie");

        let ignore = Arc::new(GlobalIgnore {
            global: global_ignore.as_std_path().to_owned(),
            loaded_rules: RwLock::new(Some("v1/\n".to_string())),
        });
        let repository_ignore: Arc<dyn super::WatchIgnore> = ignore.clone();
        let registry = Arc::new(super::SubscriptionRegistry::new(None));
        let (event_tx, event_rx) = std::sync::mpsc::channel::<crate::EventResult>();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let mut started_tx = Some(started_tx);

        let start = tokio::spawn({
            let repo_root = repo_root.clone();
            let cookie_dir = cookie_dir.clone();
            let registry = registry.clone();
            async move {
                crate::backend::recursive::start_recursive(
                    repo_root,
                    cookie_dir,
                    repository_ignore,
                    registry,
                    move |mut handler| {
                        if let Some(tx) = started_tx.take() {
                            let _ = tx.send(());
                        }
                        std::thread::spawn(move || {
                            while let Ok(event) = event_rx.recv() {
                                handler.handle_event(event);
                            }
                        });
                        Ok(NoopWatch)
                    },
                    crate::backend::recursive::RecursivePolicy {
                        watch_ancestors: false,
                        ignore_startup_errors: false,
                        control_watch: crate::backend::recursive::ControlWatchPolicy::ExactPaths {
                            poll_interval: Duration::from_secs(60),
                        },
                    },
                )
                .await
            }
        });

        started_rx.await.unwrap();
        event_tx
            .send(Ok(Event::new(EventKind::Create(
                notify::event::CreateKind::File,
            ))
            .add_path(readiness_cookie.as_std_path().to_owned())))
            .unwrap();

        let started = start.await.unwrap().unwrap();
        started.mark_ready();
        let (exit_tx, exit_rx) = tokio::sync::oneshot::channel();
        let driver = tokio::spawn(started.run(exit_rx));

        let (_ready_tx, ready) = tokio::sync::watch::channel(super::SourceState::Ready);
        let source = super::WatchSource {
            ready,
            registry,
            repository_ignore: None,
        };
        let mut subscription = source.subscribe(super::WatchScope::all()).await.unwrap();

        for (serial, rules) in [(1usize, "v2/\n"), (2usize, "v3/\n")] {
            global_ignore.create_with_contents(rules).unwrap();
            let cookie_path = cookie_dir.join_component(&format!("{serial}.cookie"));
            event_tx
                .send(Ok(Event::new(EventKind::Create(
                    notify::event::CreateKind::File,
                ))
                .add_path(cookie_path.as_std_path().to_owned())))
                .unwrap();

            let first = tokio::time::timeout(Duration::from_secs(1), subscription.recv())
                .await
                .expect("timed out waiting for invalidation before cookie")
                .expect("subscription closed");
            assert!(
                first.as_ref().is_err_and(|err| err.is_invalidation()),
                "expected invalidation before service cookie {serial}, got {first:?}"
            );
            assert_eq!(ignore.loaded_rules.read().unwrap().as_deref(), Some(rules));

            let second = tokio::time::timeout(Duration::from_secs(1), subscription.recv())
                .await
                .expect("timed out waiting for service cookie")
                .expect("subscription closed")
                .expect("expected cookie event after invalidation");
            assert_eq!(second.paths, vec![cookie_path.as_std_path().to_owned()]);
        }

        drop(event_tx);
        let _ = exit_tx.send(());
        driver.await.unwrap();
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn pre_ready_explicit_ignored_interest_is_watched_without_flush() {
        let (repo_root, _tmp) = temp_dir();
        let repo_root = repo_root.to_realpath().unwrap();
        repo_root
            .join_component(".gitignore")
            .create_with_contents("ignored/\n")
            .unwrap();
        let ignored = repo_root.join_component("ignored");
        ignored.create_dir_all().unwrap();

        let watcher = fs_watcher(&repo_root);
        let interest = super::WatchInterest::new();
        interest.replace([ignored.as_std_path().to_owned()]);
        let mut recv = watcher
            .source()
            .subscribe(super::WatchScope::all().with_physical_interest(interest))
            .await
            .unwrap();

        let file = ignored.join_component("early-output");
        file.create_with_contents("watched").unwrap();
        expect_filesystem_event!(recv, file, EventKind::Create(_));
    }
}
