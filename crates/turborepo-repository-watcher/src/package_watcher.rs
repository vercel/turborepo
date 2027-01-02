use std::{
    collections::HashMap,
    path::Path,
    sync::{
        Arc, RwLock,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use futures::FutureExt;
use notify::Event;
use thiserror::Error;
use tokio::{
    join, select,
    sync::{
        broadcast::{self, error::RecvError},
        mpsc, oneshot, watch,
    },
};
use turbopath::{AbsoluteSystemPath, AbsoluteSystemPathBuf};
use turborepo_filewatch::{
    SubscribeError, WatchScope, WatchSource, WatchSubscription,
    cookies::{CookieRegister, CookieWriter, CookiedOptionalWatch},
};
use turborepo_repository::{
    discovery::{
        DiscoveryResponse, LocalPackageDiscoveryBuilder, PackageDiscovery, PackageDiscoveryBuilder,
        WorkspaceData, discover_turbo_config_path,
    },
    package_manager::{self, JsPackageManager},
    repo_files::RepoFiles,
    workspaces::WorkspaceGlobs,
};

use crate::debouncer::{Debouncer, PendingRefresh, RefreshCompletion, RefreshVersion};

#[derive(Debug, Error)]
enum PackageWatcherProcessError {
    #[error("filewatching not available, so package watching is not available")]
    Filewatching(SubscribeError),
    #[error("filewatching closed, package watching no longer available")]
    FilewatchingClosed(broadcast::error::RecvError),
}

#[derive(Debug, Error)]
pub enum PackageWatchError {
    #[error("package layout is in an invalid state {0}")]
    InvalidState(String),
    #[error("package layout is not available")]
    Unavailable,
}

pub(crate) type DiscoveryData = Result<DiscoveryResponse, String>;

struct DiscoveryResult {
    version: RefreshVersion,
    state: PackageState,
}

pub struct PackageWatcher {
    _exit_tx: oneshot::Sender<()>,
    _handle: tokio::task::JoinHandle<()>,
    package_discovery_lazy: CookiedOptionalWatch<DiscoveryData, ()>,
}

impl PackageWatcher {
    #[expect(
        clippy::result_large_err,
        reason = "preserve package discovery error details"
    )]
    pub fn new(
        root: AbsoluteSystemPathBuf,
        source: impl Into<WatchSource>,
        cookie_writer: CookieWriter,
        allow_no_package_manager: bool,
    ) -> Result<Self, package_manager::Error> {
        let source = source.into();
        let (exit_tx, exit_rx) = oneshot::channel();
        let repository_ignore = source
            .repository_ignore::<crate::RepositoryIgnore>()
            .unwrap_or_else(|| Arc::new(crate::RepositoryIgnore::new(root.as_std_path())));
        let subscriber = Subscriber::new(
            root,
            cookie_writer,
            allow_no_package_manager,
            repository_ignore,
        )?;
        let package_discovery_lazy = subscriber.package_discovery();
        let handle = tokio::spawn(subscriber.watch(exit_rx, source));
        Ok(Self {
            _exit_tx: exit_tx,
            _handle: handle,
            package_discovery_lazy,
        })
    }

    pub fn watch_discovery(&self) -> watch::Receiver<Option<DiscoveryData>> {
        self.package_discovery_lazy.watch()
    }

    pub async fn discover_packages(&self) -> Option<Result<DiscoveryResponse, PackageWatchError>> {
        tracing::debug!("discovering packages using watcher implementation");

        let mut recv = self.package_discovery_lazy.clone();
        recv.get_immediate().await.map(|resp| {
            resp.map_err(|_| PackageWatchError::Unavailable)
                .and_then(|resp| match resp.to_owned() {
                    Ok(resp) => Ok(resp),
                    Err(error_reason) => Err(PackageWatchError::InvalidState(error_reason)),
                })
        })
    }

    pub async fn discover_packages_blocking(&self) -> Result<DiscoveryResponse, PackageWatchError> {
        let mut recv = self.package_discovery_lazy.clone();
        recv.get()
            .await
            .map_err(|_| PackageWatchError::Unavailable)
            .and_then(|resp| match resp.to_owned() {
                Ok(resp) => Ok(resp),
                Err(error_reason) => Err(PackageWatchError::InvalidState(error_reason)),
            })
    }
}

#[cfg(test)]
type DiscoveryHook = std::sync::Arc<
    dyn Fn(
            AbsoluteSystemPathBuf,
            bool,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = PackageState> + Send>>
        + Send
        + Sync,
>;

struct Subscriber {
    repo_root: AbsoluteSystemPathBuf,
    invalidation_paths: Vec<AbsoluteSystemPathBuf>,
    watch_scope: WatchScope,
    workspace_globs: Arc<RwLock<Option<WorkspaceGlobs>>>,

    package_discovery_tx: watch::Sender<Option<DiscoveryData>>,
    package_discovery_lazy: CookiedOptionalWatch<DiscoveryData, ()>,
    cookie_tx: CookieRegister,
    next_version: AtomicUsize,
    allow_no_package_manager: bool,
    #[cfg(test)]
    discovery_hook: Option<DiscoveryHook>,
}

#[derive(Debug)]
enum PackageState {
    NoPackageManager(String),
    InvalidGlobs(String),
    ValidWorkspaces {
        package_manager: JsPackageManager,
        filter: Box<WorkspaceGlobs>,
        workspaces: HashMap<AbsoluteSystemPathBuf, WorkspaceData>,
    },
}

#[derive(Debug)]
enum State {
    Pending(PendingRefresh),
    Ready(Box<PackageState>),
}

const INVALIDATION_PATHS: &[&str] = &[
    "package.json",
    package_manager::aube::WORKSPACE_CONFIGURATION_PATH,
    package_manager::aube::LOCKFILE,
    "pnpm-workspace.yaml",
    package_manager::nub::LOCKFILE,
    package_manager::nub::LEGACY_LOCKFILE,
    package_manager::pnpm::LOCKFILE,
    package_manager::npm::LOCKFILE,
    package_manager::yarn::LOCKFILE,
    package_manager::bun::LOCKFILE_BINARY,
    package_manager::bun::LOCKFILE,
    package_manager::vlt::WORKSPACE_CONFIGURATION_PATH,
    package_manager::vlt::LOCKFILE,
];

fn matches_workspace_glob(
    repo_root: &AbsoluteSystemPath,
    workspace_globs: &WorkspaceGlobs,
    path: &AbsoluteSystemPath,
) -> bool {
    workspace_globs
        .target_is_workspace(repo_root, path)
        .unwrap_or(false)
}

fn workspace_event_is_relevant(
    repo_root: &AbsoluteSystemPath,
    workspace_globs: &WorkspaceGlobs,
    path: &AbsoluteSystemPath,
) -> bool {
    std::iter::once(path)
        .chain(path.parent())
        .any(|candidate| matches_workspace_glob(repo_root, workspace_globs, candidate))
}

fn workspace_path_for_event<'a>(
    repo_root: &AbsoluteSystemPath,
    workspace_globs: &WorkspaceGlobs,
    workspaces: &HashMap<AbsoluteSystemPathBuf, WorkspaceData>,
    path: &'a AbsoluteSystemPath,
) -> Option<&'a AbsoluteSystemPath> {
    if workspaces.contains_key(path) {
        return Some(path);
    }

    let parent = path.parent();
    if parent.is_some_and(|parent| workspaces.contains_key(parent)) {
        return parent;
    }

    if path.as_std_path().is_dir() && matches_workspace_glob(repo_root, workspace_globs, path) {
        return Some(path);
    }
    if parent.is_some_and(|parent| matches_workspace_glob(repo_root, workspace_globs, parent)) {
        return parent;
    }
    matches_workspace_glob(repo_root, workspace_globs, path).then_some(path)
}

impl Subscriber {
    #[expect(
        clippy::result_large_err,
        reason = "preserve package discovery error details"
    )]
    fn new(
        repo_root: AbsoluteSystemPathBuf,
        writer: CookieWriter,
        allow_no_package_manager: bool,
        repository_ignore: Arc<crate::RepositoryIgnore>,
    ) -> Result<Self, package_manager::Error> {
        let cookie_root = writer.root().to_owned();
        let (package_discovery_tx, cookie_tx, package_discovery_lazy) =
            CookiedOptionalWatch::new(writer);
        let invalidation_paths = INVALIDATION_PATHS
            .iter()
            .map(|p| repo_root.join_component(p))
            .collect::<Vec<_>>();
        let workspace_globs = Arc::new(RwLock::new(None::<WorkspaceGlobs>));
        let watch_scope = {
            let repo_root = repo_root.clone();
            let invalidation_paths = invalidation_paths.clone();
            let workspace_globs = workspace_globs.clone();
            WatchScope::predicate(move |path| {
                if invalidation_paths
                    .iter()
                    .any(|invalidation_path| path == invalidation_path.as_std_path())
                    || path.starts_with(cookie_root.as_std_path())
                {
                    return true;
                }

                let Ok(path) = AbsoluteSystemPath::from_std_path(path) else {
                    return false;
                };
                let workspace_globs = workspace_globs
                    .read()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let Some(globs) = workspace_globs.as_ref() else {
                    return path.file_name() == Some("package.json")
                        && repository_ignore.is_relevant(path.as_std_path(), false);
                };
                workspace_event_is_relevant(&repo_root, globs, path)
            })
        };
        Ok(Self {
            repo_root,
            invalidation_paths,
            watch_scope,
            workspace_globs,
            package_discovery_tx,
            package_discovery_lazy,
            cookie_tx,
            next_version: AtomicUsize::new(0),
            allow_no_package_manager,
            #[cfg(test)]
            discovery_hook: None,
        })
    }

    fn queue_rediscovery(
        &self,
        immediate: bool,
        package_state_tx: mpsc::Sender<DiscoveryResult>,
    ) -> PendingRefresh {
        self.reset_discovery_data();
        let version = RefreshVersion(self.next_version.fetch_add(1, Ordering::SeqCst));
        let debouncer = if immediate {
            Debouncer::new(Duration::from_millis(0))
        } else {
            Debouncer::default()
        };
        let debouncer = Arc::new(debouncer);
        let debouncer_copy = debouncer.clone();
        let repo_root = self.repo_root.clone();
        let allow_no_package_manager = self.allow_no_package_manager;
        #[cfg(test)]
        let hook = self.discovery_hook.clone();
        tokio::task::spawn(async move {
            debouncer_copy.debounce().await;
            #[cfg(test)]
            let state = match hook {
                Some(hook) => hook(repo_root, allow_no_package_manager).await,
                None => discover_packages(repo_root, allow_no_package_manager).await,
            };
            #[cfg(not(test))]
            let state = discover_packages(repo_root, allow_no_package_manager).await;
            let _ = package_state_tx
                .send(DiscoveryResult { version, state })
                .await;
        });
        PendingRefresh::new(version, debouncer)
    }

    async fn watch_process(mut self, source: WatchSource) -> PackageWatcherProcessError {
        tracing::debug!("starting package watcher");
        let mut recv: WatchSubscription = match source.subscribe(self.watch_scope.clone()).await {
            Ok(subscription) => subscription,
            Err(e) => return PackageWatcherProcessError::Filewatching(e),
        };

        let (package_state_tx, mut package_state_rx) = mpsc::channel::<DiscoveryResult>(256);

        let mut state = State::Pending(self.queue_rediscovery(true, package_state_tx.clone()));

        tracing::debug!("package watcher ready {:?}", state);
        loop {
            select! {
                Some(discovery_result) = package_state_rx.recv() => {
                    self.handle_discovery_result(discovery_result, &mut state, &package_state_tx);
                },
                file_event = recv.recv() => {
                    match file_event {
                        Ok(Ok(event)) => self.handle_file_event(&mut state, &event, &package_state_tx).await,
                        Ok(Err(_)) => self.bump_or_queue_rediscovery(&mut state, &package_state_tx),
                        Err(e @ RecvError::Closed) => {
                            return PackageWatcherProcessError::FilewatchingClosed(e)
                        }
                        Err(RecvError::Lagged(count)) => {
                            tracing::warn!("lagged behind {count} processing file watching events");
                            self.bump_or_queue_rediscovery(&mut state, &package_state_tx);
                        }
                    }
                }
            }
            tracing::trace!("package watcher state: {:?}", state);
        }
    }

    fn handle_discovery_result(
        &self,
        package_result: DiscoveryResult,
        state: &mut State,
        package_state_tx: &mpsc::Sender<DiscoveryResult>,
    ) {
        let State::Pending(pending) = state else {
            return;
        };
        match pending.complete(package_result.version) {
            RefreshCompletion::IgnoreStale => {}
            RefreshCompletion::Rerun => {
                *state = State::Pending(self.queue_rediscovery(false, package_state_tx.clone()));
            }
            RefreshCompletion::Publish => {
                self.update_workspace_globs(&package_result.state);
                self.write_state(&package_result.state);
                *state = State::Ready(Box::new(package_result.state));
            }
        }
    }

    async fn watch(self, exit_rx: oneshot::Receiver<()>, source: WatchSource) {
        let process = tokio::spawn(self.watch_process(source));
        tokio::select! {
            biased;
            _ = exit_rx => {
                tracing::debug!("exiting package watcher due to signal");
            },
            err = process => {
                if let Ok(err) = err {
                    tracing::debug!("exiting package watcher due to {err}");
                } else {
                    tracing::debug!("package watcher process exited");
                }
            }
        }
    }

    fn package_discovery(&self) -> CookiedOptionalWatch<DiscoveryData, ()> {
        self.package_discovery_lazy.clone()
    }

    fn update_workspace_globs(&self, state: &PackageState) {
        let globs = match state {
            PackageState::ValidWorkspaces { filter, .. } => Some((**filter).clone()),
            PackageState::NoPackageManager(_) | PackageState::InvalidGlobs(_) => None,
        };
        *self
            .workspace_globs
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = globs;
    }

    fn path_invalidates_everything(&self, path: &Path) -> bool {
        self.invalidation_paths
            .iter()
            .any(|invalidation_path| path.eq(invalidation_path as &AbsoluteSystemPath))
    }

    async fn handle_file_event(
        &mut self,
        state: &mut State,
        file_event: &Event,
        package_state_tx: &mpsc::Sender<DiscoveryResult>,
    ) {
        tracing::trace!("file event: {:?} {:?}", file_event.kind, file_event.paths);

        if file_event
            .paths
            .iter()
            .any(|path| self.path_invalidates_everything(path))
        {
            self.bump_or_queue_rediscovery(state, package_state_tx);
        } else {
            tracing::trace!("handling non-root package.json change");
            self.handle_workspace_changes(state, file_event, package_state_tx)
                .await;
        }

        tracing::trace!("updating the cookies");

        self.cookie_tx.register(
            &file_event
                .paths
                .iter()
                .filter_map(|p| AbsoluteSystemPath::from_std_path(p).ok())
                .collect::<Vec<_>>(),
        );
    }

    fn bump_or_queue_rediscovery(
        &self,
        state: &mut State,
        package_state_tx: &mpsc::Sender<DiscoveryResult>,
    ) {
        if let State::Pending(pending) = state {
            pending.invalidate();
            return;
        }
        *state = State::Pending(self.queue_rediscovery(false, package_state_tx.clone()));
    }

    async fn handle_workspace_changes(
        &mut self,
        state: &mut State,
        file_event: &Event,
        package_state_tx: &mpsc::Sender<DiscoveryResult>,
    ) {
        let package_state = match state {
            State::Pending(_) => {
                self.bump_or_queue_rediscovery(state, package_state_tx);
                return;
            }
            State::Ready(package_state) => package_state,
        };

        let PackageState::ValidWorkspaces {
            ref filter,
            ref mut workspaces,
            ..
        } = **package_state
        else {
            return;
        };

        let mut changed = false;
        let mut rediscover = false;
        for path in file_event
            .paths
            .iter()
            .filter_map(|p| p.as_os_str().to_str())
        {
            let Ok(path_file) = AbsoluteSystemPathBuf::new(path) else {
                continue;
            };
            let Some(path_workspace) =
                workspace_path_for_event(&self.repo_root, filter, workspaces, &path_file)
            else {
                continue;
            };

            tracing::debug!("handling change to workspace {path_workspace}");
            let package_json = path_workspace.join_component("package.json");
            let (package_exists, turbo_json) = join!(
                tokio::fs::try_exists(&package_json).map(|result| result.unwrap_or(false)),
                discover_turbo_config_path(path_workspace)
            );

            changed |= if package_exists {
                let turbo_json = match turbo_json {
                    Ok(path) => path,
                    Err(_) => {
                        rediscover = true;
                        break;
                    }
                };
                let workspace_data = match WorkspaceData::new(package_json, turbo_json) {
                    Ok(workspace_data) => workspace_data,
                    Err(_) => {
                        rediscover = true;
                        break;
                    }
                };
                let changed = workspaces.get(path_workspace) != Some(&workspace_data);
                workspaces.insert(path_workspace.to_owned(), workspace_data);
                changed
            } else {
                workspaces.remove(path_workspace).is_some()
            }
        }

        if rediscover {
            self.bump_or_queue_rediscovery(state, package_state_tx);
        } else if changed {
            self.write_state(package_state);
        }
    }

    fn reset_discovery_data(&self) {
        self.package_discovery_tx.send_if_modified(|existing| {
            if existing.is_some() {
                *existing = None;
                true
            } else {
                false
            }
        });
    }

    fn write_state(&self, state: &PackageState) {
        match state {
            PackageState::NoPackageManager(e) | PackageState::InvalidGlobs(e) => {
                self.package_discovery_tx.send_if_modified(|existing| {
                    let error_msg = e.to_string();
                    match existing {
                        Some(Err(existing_error)) if *existing_error == error_msg => false,
                        Some(_) | None => {
                            *existing = Some(Err(error_msg));
                            true
                        }
                    }
                });
            }
            PackageState::ValidWorkspaces {
                package_manager,
                workspaces,
                ..
            } => {
                let resp = DiscoveryResponse {
                    package_manager: *package_manager,
                    workspaces: workspaces.values().cloned().collect(),
                };
                let _ = self.package_discovery_tx.send(Some(Ok(resp)));
            }
        }
    }
}

async fn discover_packages(
    repo_root: AbsoluteSystemPathBuf,
    allow_no_package_manager: bool,
) -> PackageState {
    let repo_files = RepoFiles::new();
    let mut builder = LocalPackageDiscoveryBuilder::new(repo_root.clone(), None, None);
    builder.with_allow_no_package_manager(allow_no_package_manager);
    builder.with_repo_files(repo_files.clone());
    let discovery = match builder.build() {
        Ok(discovery) => discovery,
        Err(e) => return PackageState::NoPackageManager(e.to_string()),
    };
    let initial_discovery = match discovery.discover_packages().await {
        Ok(discovery) => discovery,
        Err(e) => {
            tracing::debug!("failed to rediscover packages: {}", e);
            return PackageState::NoPackageManager(e.to_string());
        }
    };

    tracing::debug!("rediscovered packages: {:?}", initial_discovery);
    let filter = match discovery.workspace_globs() {
        Ok(filter) => filter,
        Err(e) => {
            tracing::debug!("failed to get workspace globs: {}", e);
            return PackageState::InvalidGlobs(e);
        }
    };

    let workspaces = initial_discovery
        .workspaces
        .into_iter()
        .map(|workspace| (workspace.workspace_root().to_owned(), workspace))
        .collect::<HashMap<_, _>>();
    PackageState::ValidWorkspaces {
        package_manager: initial_discovery.package_manager,
        filter: Box::new(filter),
        workspaces,
    }
}

#[cfg(test)]
mod test {
    use std::{collections::HashMap, sync::Arc, time::Duration};

    use turbopath::AbsoluteSystemPathBuf;
    use turborepo_filewatch::{FileSystemWatcher, WatchSource, cookies::CookieWriter};
    use turborepo_repository::{
        discovery::WorkspaceData, package_manager::JsPackageManager, workspaces::WorkspaceGlobs,
    };

    use crate::package_watcher::{PackageWatcher, workspace_path_for_event};

    fn fs_watcher(root: &AbsoluteSystemPathBuf) -> FileSystemWatcher {
        FileSystemWatcher::new_with_default_cookie_dir(
            root,
            Arc::new(crate::RepositoryIgnore::new(root.as_std_path())),
        )
        .unwrap()
    }

    #[tokio::test]
    async fn rediscovery_coalesces_during_in_flight_scan() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        use tokio::sync::{mpsc, oneshot};

        use super::{PackageState, State, Subscriber};

        let tmp = tempfile::tempdir().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(tmp.path())
            .unwrap()
            .to_realpath()
            .unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let in_flight = Arc::new(AtomicUsize::new(0));
        let max_in_flight = Arc::new(AtomicUsize::new(0));
        let (started_tx, mut started_rx) = mpsc::unbounded_channel();

        let hook = {
            let calls = calls.clone();
            let in_flight = in_flight.clone();
            let max_in_flight = max_in_flight.clone();
            Arc::new(move |_, _| {
                let calls = calls.clone();
                let in_flight = in_flight.clone();
                let max_in_flight = max_in_flight.clone();
                let started_tx = started_tx.clone();
                Box::pin(async move {
                    let call = calls.fetch_add(1, Ordering::SeqCst) + 1;
                    let now = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                    max_in_flight.fetch_max(now, Ordering::SeqCst);
                    let (release_tx, release_rx) = oneshot::channel::<()>();
                    started_tx.send((call, release_tx)).unwrap();
                    release_rx.await.unwrap();
                    in_flight.fetch_sub(1, Ordering::SeqCst);
                    PackageState::NoPackageManager(format!("scan-{call}"))
                })
                    as std::pin::Pin<Box<dyn std::future::Future<Output = PackageState> + Send>>
            })
        };

        let (_file_event_tx, source) = WatchSource::channel();
        let cookie_writer = CookieWriter::new(
            &repo_root.join_component("cookies"),
            Duration::from_secs(5),
            source,
        );
        let mut subscriber = Subscriber::new(
            repo_root.clone(),
            cookie_writer,
            false,
            Arc::new(crate::RepositoryIgnore::new(repo_root.as_std_path())),
        )
        .unwrap();
        subscriber.discovery_hook = Some(hook);
        let published = subscriber.package_discovery_tx.subscribe();
        let (package_state_tx, mut package_state_rx) = mpsc::channel(256);
        let pending = subscriber.queue_rediscovery(true, package_state_tx.clone());
        let version = pending.version();
        let mut state = State::Pending(pending);

        tokio::time::timeout(Duration::from_secs(5), async {
            let (call, release_first) = started_rx.recv().await.unwrap();
            assert_eq!(call, 1);
            let event = notify::Event {
                kind: notify::EventKind::Modify(notify::event::ModifyKind::Data(
                    notify::event::DataChange::Content,
                )),
                paths: vec![repo_root.join_component("package.json").into()],
                attrs: Default::default(),
            };
            for _ in 0..20 {
                subscriber
                    .handle_file_event(&mut state, &event, &package_state_tx)
                    .await;
            }
            assert!(matches!(
                &state,
                State::Pending(pending)
                    if pending.version() == version && pending.is_rerun_scheduled()
            ));
            assert_eq!(calls.load(Ordering::SeqCst), 1);
            assert_eq!(in_flight.load(Ordering::SeqCst), 1);
            assert!(published.borrow().is_none());

            release_first.send(()).unwrap();
            let first = package_state_rx.recv().await.unwrap();
            subscriber.handle_discovery_result(first, &mut state, &package_state_tx);
            assert!(published.borrow().is_none(), "stale state was published");
            assert!(
                !published.has_changed().unwrap(),
                "stale state was briefly published"
            );

            let (call, release_second) = started_rx.recv().await.unwrap();
            assert_eq!(call, 2);
            assert_eq!(calls.load(Ordering::SeqCst), 2);
            assert_eq!(in_flight.load(Ordering::SeqCst), 1);
            assert_eq!(
                max_in_flight.load(Ordering::SeqCst),
                1,
                "discoveries overlapped"
            );
            release_second.send(()).unwrap();
            let second = package_state_rx.recv().await.unwrap();
            subscriber.handle_discovery_result(second, &mut state, &package_state_tx);

            assert!(matches!(state, State::Ready(_)));
            assert!(
                matches!(published.borrow().as_ref(), Some(Err(message)) if message == "scan-2")
            );
            assert_eq!(calls.load(Ordering::SeqCst), 2);
            assert_eq!(in_flight.load(Ordering::SeqCst), 0);
            assert_eq!(subscriber.next_version.load(Ordering::SeqCst), 2);
        })
        .await
        .expect("gated discoveries should complete");
    }

    #[test]
    fn workspace_event_paths_resolve_without_filename_knowledge() {
        let tmp = tempfile::tempdir().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
        let workspace = repo_root.join_components(&["apps", "web"]);
        let globs = WorkspaceGlobs::new(vec!["apps/*"], Vec::<&str>::new()).unwrap();
        let workspaces = HashMap::new();

        assert_eq!(
            workspace_path_for_event(&repo_root, &globs, &workspaces, &workspace),
            Some(&*workspace)
        );
        assert_eq!(
            workspace_path_for_event(
                &repo_root,
                &globs,
                &workspaces,
                &workspace.join_component("future-workspace-metadata.toml")
            ),
            Some(&*workspace)
        );
        assert_eq!(
            workspace_path_for_event(
                &repo_root,
                &globs,
                &workspaces,
                &workspace.join_components(&["src", "index.ts"])
            ),
            None
        );

        let recursive_globs = WorkspaceGlobs::new(vec!["**"], Vec::<&str>::new()).unwrap();
        let package_json = workspace.join_component("package.json");
        package_json.ensure_dir().unwrap();
        package_json.create_with_contents("{}").unwrap();
        assert_eq!(
            workspace_path_for_event(&repo_root, &recursive_globs, &workspaces, &package_json),
            Some(&*workspace),
            "recursive globs must not resolve a manifest event to the manifest itself"
        );
    }

    #[tokio::test]
    #[tracing_test::traced_test]
    async fn initial_discovery_detects_package_turbo_jsonc() {
        let tmp = tempfile::tempdir().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(tmp.path())
            .unwrap()
            .to_realpath()
            .unwrap();
        let workspace_dir = repo_root.join_components(&["apps", "web"]);
        let package_json = workspace_dir.join_component("package.json");
        let turbo_jsonc = workspace_dir.join_component("turbo.jsonc");

        package_json.ensure_dir().unwrap();
        package_json
            .create_with_contents(r#"{"name":"web"}"#)
            .unwrap();
        turbo_jsonc.create_with_contents("{}").unwrap();
        repo_root
            .join_component("package.json")
            .create_with_contents(r#"{"workspaces":["apps/*"], "packageManager":"npm@10.0.0"}"#)
            .unwrap();
        repo_root
            .join_component("package-lock.json")
            .create_with_contents("")
            .unwrap();

        let watcher = fs_watcher(&repo_root);
        let recv = watcher.watch();
        let cookie_writer = CookieWriter::new(
            watcher.cookie_dir(),
            Duration::from_millis(100),
            recv.clone(),
        );
        let package_watcher = PackageWatcher::new(repo_root, recv, cookie_writer, false).unwrap();

        let data = package_watcher.discover_packages_blocking().await.unwrap();

        assert_eq!(
            data.workspaces,
            vec![WorkspaceData::new(package_json, Some(turbo_jsonc)).unwrap()]
        );
    }

    #[tokio::test]
    #[tracing_test::traced_test]
    async fn incremental_discovery_updates_package_turbo_config() {
        let tmp = tempfile::tempdir().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(tmp.path())
            .unwrap()
            .to_realpath()
            .unwrap();
        let workspace_dir = repo_root.join_components(&["apps", "web"]);
        let package_json = workspace_dir.join_component("package.json");
        let turbo_json = workspace_dir.join_component("turbo.json");
        let turbo_jsonc = workspace_dir.join_component("turbo.jsonc");

        package_json.ensure_dir().unwrap();
        package_json
            .create_with_contents(r#"{"name":"web"}"#)
            .unwrap();
        repo_root
            .join_component("package.json")
            .create_with_contents(r#"{"workspaces":["apps/*"], "packageManager":"npm@10.0.0"}"#)
            .unwrap();
        repo_root
            .join_component("package-lock.json")
            .create_with_contents("")
            .unwrap();

        let watcher = fs_watcher(&repo_root);
        let recv = watcher.watch();
        let cookie_writer = CookieWriter::new(
            watcher.cookie_dir(),
            Duration::from_millis(100),
            recv.clone(),
        );
        let package_watcher = PackageWatcher::new(repo_root, recv, cookie_writer, false).unwrap();

        let data = package_watcher.discover_packages_blocking().await.unwrap();
        assert_eq!(data.workspaces[0].turbo_json(), None);

        let mut discovery = package_watcher.watch_discovery();
        let mut expect_config = async |expected: Option<&turbopath::AbsoluteSystemPath>| {
            tokio::time::timeout(Duration::from_secs(2), discovery.wait_for(|state| {
                matches!(state, Some(Ok(data)) if data.workspaces[0].turbo_json() == expected)
            }))
            .await
            .unwrap_or_else(|_| panic!("discovery did not publish {expected:?}"))
            .unwrap();
        };

        turbo_json.create_with_contents("{}").unwrap();
        expect_config(Some(&turbo_json)).await;

        turbo_json.remove_file().unwrap();
        turbo_jsonc.create_with_contents("{}").unwrap();
        expect_config(Some(&turbo_jsonc)).await;

        turbo_jsonc.remove_file().unwrap();
        expect_config(None).await;
    }

    #[tokio::test]
    #[tracing_test::traced_test]
    async fn subscriber_test() {
        let tmp = tempfile::tempdir().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(tmp.path())
            .unwrap()
            .to_realpath()
            .unwrap();

        let package_data = vec![
            WorkspaceData::new(
                repo_root.join_components(&["packages", "foo", "package.json"]),
                None,
            )
            .unwrap(),
            WorkspaceData::new(
                repo_root.join_components(&["packages", "bar", "package.json"]),
                None,
            )
            .unwrap(),
        ];

        for data in &package_data {
            data.package_json().ensure_dir().unwrap();
            let name = data.workspace_root().file_name().unwrap();
            data.package_json()
                .create_with_contents(format!("{{\"name\": \"{name}\"}}"))
                .unwrap();
        }
        repo_root
            .join_component("package-lock.json")
            .create_with_contents("")
            .unwrap();

        repo_root
            .join_component("package.json")
            .create_with_contents(
                r#"{"workspaces":["packages/*"], "packageManager": "npm@10.0.0"}"#,
            )
            .unwrap();

        let watcher = fs_watcher(&repo_root);
        let recv = watcher.watch();
        let cookie_writer = CookieWriter::new(
            watcher.cookie_dir(),
            Duration::from_millis(100),
            recv.clone(),
        );

        let package_watcher =
            PackageWatcher::new(repo_root.clone(), recv, cookie_writer, false).unwrap();

        let mut data = package_watcher.discover_packages_blocking().await.unwrap();
        data.workspaces
            .sort_by_key(|workspace| workspace.package_json().to_owned());
        assert_eq!(
            data.workspaces,
            vec![
                WorkspaceData::new(
                    repo_root.join_components(&["packages", "bar", "package.json",]),
                    None
                )
                .unwrap(),
                WorkspaceData::new(
                    repo_root.join_components(&["packages", "foo", "package.json",]),
                    None
                )
                .unwrap(),
            ]
        );

        tracing::info!("removing subpackage");

        repo_root
            .join_components(&["packages", "foo", "package.json"])
            .remove_file()
            .unwrap();

        let mut data = package_watcher.discover_packages_blocking().await.unwrap();
        data.workspaces
            .sort_by_key(|workspace| workspace.package_json().to_owned());
        assert_eq!(
            data.workspaces,
            vec![
                WorkspaceData::new(
                    repo_root.join_components(&["packages", "bar", "package.json"]),
                    None
                )
                .unwrap()
            ]
        );

        repo_root
            .join_components(&["packages", "bar"])
            .rename(&repo_root.join_component("bar"))
            .unwrap();

        let mut data = package_watcher.discover_packages_blocking().await.unwrap();
        data.workspaces
            .sort_by_key(|workspace| workspace.package_json().to_owned());
        assert_eq!(data.workspaces, vec![]);
    }

    #[tokio::test]
    #[tracing_test::traced_test]
    async fn subscriber_update_workspaces() {
        let tmp = tempfile::tempdir().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(tmp.path())
            .unwrap()
            .to_realpath()
            .unwrap();

        let package_data = vec![
            WorkspaceData::new(
                repo_root
                    .join_component("packages")
                    .join_component("foo")
                    .join_component("package.json"),
                None,
            )
            .unwrap(),
            WorkspaceData::new(
                repo_root
                    .join_component("packages2")
                    .join_component("bar")
                    .join_component("package.json"),
                None,
            )
            .unwrap(),
        ];

        for data in &package_data {
            data.package_json().ensure_dir().unwrap();
            let name = data.workspace_root().file_name().unwrap();
            data.package_json()
                .create_with_contents(format!("{{\"name\": \"{name}\"}}"))
                .unwrap();
        }
        repo_root
            .join_component("package-lock.json")
            .create_with_contents("")
            .unwrap();

        repo_root
            .join_component("package.json")
            .create_with_contents(
                r#"{"workspaces":["packages/*", "packages2/*"], "packageManager": "npm@10.0.0"}"#,
            )
            .unwrap();

        let watcher = fs_watcher(&repo_root);
        let recv = watcher.watch();
        let cookie_writer = CookieWriter::new(
            watcher.cookie_dir(),
            Duration::from_millis(100),
            recv.clone(),
        );

        let package_watcher =
            PackageWatcher::new(repo_root.clone(), recv, cookie_writer, false).unwrap();

        let mut data = package_watcher.discover_packages_blocking().await.unwrap();
        data.workspaces
            .sort_by_key(|workspace| workspace.package_json().to_owned());

        assert_eq!(
            data.workspaces,
            vec![
                WorkspaceData::new(
                    repo_root
                        .join_component("packages")
                        .join_component("foo")
                        .join_component("package.json"),
                    None
                )
                .unwrap(),
                WorkspaceData::new(
                    repo_root
                        .join_component("packages2")
                        .join_component("bar")
                        .join_component("package.json"),
                    None
                )
                .unwrap(),
            ]
        );

        repo_root
            .join_component("package.json")
            .create_with_contents(
                r#"{"workspaces":["packages/*"], "packageManager": "npm@10.0.0"}"#,
            )
            .unwrap();

        let mut data = package_watcher.discover_packages_blocking().await.unwrap();
        data.workspaces
            .sort_by_key(|workspace| workspace.package_json().to_owned());

        assert_eq!(
            data.workspaces,
            vec![
                WorkspaceData::new(
                    repo_root
                        .join_component("packages")
                        .join_component("foo")
                        .join_component("package.json"),
                    None
                )
                .unwrap()
            ]
        );

        repo_root
            .join_components(&["packages2", "bar"])
            .rename(&repo_root.join_components(&["packages", "bar"]))
            .unwrap();
        let mut data = package_watcher.discover_packages_blocking().await.unwrap();
        data.workspaces
            .sort_by_key(|workspace| workspace.package_json().to_owned());
        assert_eq!(
            data.workspaces,
            vec![
                WorkspaceData::new(
                    repo_root
                        .join_component("packages")
                        .join_component("bar")
                        .join_component("package.json"),
                    None
                )
                .unwrap(),
                WorkspaceData::new(
                    repo_root
                        .join_component("packages")
                        .join_component("foo")
                        .join_component("package.json"),
                    None
                )
                .unwrap(),
            ]
        );
    }

    #[tokio::test]
    #[tracing_test::traced_test]
    async fn pnpm_invalid_states_test() {
        let tmp = tempfile::tempdir().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(tmp.path())
            .unwrap()
            .to_realpath()
            .unwrap();

        let workspaces_path = repo_root.join_component("pnpm-workspace.yaml");
        let root_package_json_path = repo_root.join_component("package.json");
        root_package_json_path
            .create_with_contents(r#"{"packageManager": "pnpm@7.0.0"}"#)
            .unwrap();
        repo_root
            .join_component("pnpm-lock.yaml")
            .create_with_contents("")
            .unwrap();

        let watcher = fs_watcher(&repo_root);
        let recv = watcher.watch();
        let cookie_writer = CookieWriter::new(
            watcher.cookie_dir(),
            Duration::from_millis(100),
            recv.clone(),
        );

        let package_watcher =
            PackageWatcher::new(repo_root.clone(), recv, cookie_writer, false).unwrap();

        package_watcher
            .discover_packages_blocking()
            .await
            .unwrap_err();

        workspaces_path
            .create_with_contents(r#"packages: ["foo/*"]"#)
            .unwrap();

        let resp = package_watcher.discover_packages_blocking().await.unwrap();
        assert_eq!(resp.package_manager, JsPackageManager::pnpm());

        workspaces_path.remove_file().unwrap();
        package_watcher
            .discover_packages_blocking()
            .await
            .unwrap_err();

        workspaces_path
            .create_with_contents(r#"packages: ["foo/***"]"#)
            .unwrap();

        package_watcher
            .discover_packages_blocking()
            .await
            .unwrap_err();

        workspaces_path
            .create_with_contents(r#"packages: ["foo/*"]"#)
            .unwrap();

        let resp = package_watcher.discover_packages_blocking().await.unwrap();
        assert_eq!(resp.package_manager, JsPackageManager::pnpm());
    }

    #[tokio::test]
    #[tracing_test::traced_test]
    async fn npm_invalid_states_test() {
        let tmp = tempfile::tempdir().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(tmp.path())
            .unwrap()
            .to_realpath()
            .unwrap();

        let root_package_json_path = repo_root.join_component("package.json");
        root_package_json_path
            .create_with_contents(r#"{"packageManager": "npm@7.0.0"}"#)
            .unwrap();
        repo_root
            .join_component("package-lock.json")
            .create_with_contents("")
            .unwrap();

        let watcher = fs_watcher(&repo_root);
        let recv = watcher.watch();
        let cookie_writer = CookieWriter::new(
            watcher.cookie_dir(),
            Duration::from_millis(100),
            recv.clone(),
        );

        let package_watcher =
            PackageWatcher::new(repo_root.clone(), recv, cookie_writer, false).unwrap();
        package_watcher
            .discover_packages_blocking()
            .await
            .unwrap_err();

        root_package_json_path
            .create_with_contents(r#"{"packageManager": "npm@7.0.0", "workspaces": ["foo/*"]}"#)
            .unwrap();

        let resp = package_watcher.discover_packages_blocking().await.unwrap();
        assert_eq!(resp.package_manager, JsPackageManager::npm());

        root_package_json_path.remove_file().unwrap();
        package_watcher
            .discover_packages_blocking()
            .await
            .unwrap_err();

        root_package_json_path
            .create_with_contents(r#"{"packageManager": "npm@7.0.0", "workspaces": ["foo/***"]}"#)
            .unwrap();

        package_watcher
            .discover_packages_blocking()
            .await
            .unwrap_err();

        root_package_json_path
            .create_with_contents(r#"{"packageManager": "npm@7.0.0", "workspaces": ["foo/*"]}"#)
            .unwrap();
        let resp = package_watcher.discover_packages_blocking().await.unwrap();
        assert_eq!(resp.package_manager, JsPackageManager::npm());
    }

    #[tokio::test]
    #[tracing_test::traced_test]
    async fn test_change_package_manager() {
        let tmp = tempfile::tempdir().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(tmp.path())
            .unwrap()
            .to_realpath()
            .unwrap();

        let workspaces_path = repo_root.join_component("pnpm-workspace.yaml");
        workspaces_path
            .create_with_contents(r#"packages: ["foo/*"]"#)
            .unwrap();
        let root_package_json_path = repo_root.join_component("package.json");
        root_package_json_path
            .create_with_contents(r#"{"packageManager": "pnpm@7.0.0"}"#)
            .unwrap();
        let pnpm_lock_file = repo_root.join_component("pnpm-lock.yaml");
        pnpm_lock_file.create_with_contents("").unwrap();

        let watcher = fs_watcher(&repo_root);
        let recv = watcher.watch();
        let cookie_writer = CookieWriter::new(
            watcher.cookie_dir(),
            Duration::from_millis(100),
            recv.clone(),
        );

        let package_watcher =
            PackageWatcher::new(repo_root.clone(), recv, cookie_writer, false).unwrap();

        let resp = package_watcher.discover_packages_blocking().await.unwrap();
        assert_eq!(resp.package_manager, JsPackageManager::pnpm());

        workspaces_path.remove_file().unwrap();
        package_watcher
            .discover_packages_blocking()
            .await
            .unwrap_err();

        let npm_lock_file = repo_root.join_component("package-lock.json");
        npm_lock_file.create_with_contents("").unwrap();
        package_watcher
            .discover_packages_blocking()
            .await
            .unwrap_err();

        root_package_json_path
            .create_with_contents(r#"{"packageManager": "npm@7.0.0", "workspaces": ["foo/*"]}"#)
            .unwrap();
        let resp = package_watcher.discover_packages_blocking().await.unwrap();
        assert_eq!(resp.package_manager, JsPackageManager::npm());
    }

    #[tokio::test]
    #[tracing_test::traced_test]
    async fn allow_no_package_manager_infers_from_lockfile() {
        let tmp = tempfile::tempdir().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(tmp.path())
            .unwrap()
            .to_realpath()
            .unwrap();

        repo_root
            .join_component("package.json")
            .create_with_contents(r#"{"name": "root"}"#)
            .unwrap();
        repo_root
            .join_component("pnpm-workspace.yaml")
            .create_with_contents(r#"packages: ["foo/*"]"#)
            .unwrap();
        repo_root
            .join_component("pnpm-lock.yaml")
            .create_with_contents("")
            .unwrap();

        let watcher = fs_watcher(&repo_root);
        let recv = watcher.watch();
        let cookie_writer = CookieWriter::new(
            watcher.cookie_dir(),
            Duration::from_millis(100),
            recv.clone(),
        );

        let package_watcher =
            PackageWatcher::new(repo_root.clone(), recv, cookie_writer, true).unwrap();

        let resp = package_watcher.discover_packages_blocking().await.unwrap();
        assert_eq!(resp.package_manager, JsPackageManager::pnpm());
    }

    #[derive(Debug, Clone)]
    enum PackageWatcherStep {
        RootFileInvalidation,
        WatcherErrorInvalidation,
        AdvanceMs(u64),
        ReleaseInFlight,
        DeliverPendingResult,
        DeliverStaleResult(usize),
    }

    fn package_watcher_step_strategy()
    -> impl proptest::strategy::Strategy<Value = PackageWatcherStep> {
        use proptest::prelude::*;
        prop_oneof![
            4 => Just(PackageWatcherStep::RootFileInvalidation),
            2 => Just(PackageWatcherStep::WatcherErrorInvalidation),
            5 => prop_oneof![Just(4u64), Just(10u64), Just(15u64)]
                .prop_map(PackageWatcherStep::AdvanceMs),
            4 => Just(PackageWatcherStep::ReleaseInFlight),
            4 => Just(PackageWatcherStep::DeliverPendingResult),
            3 => (0usize..8usize).prop_map(PackageWatcherStep::DeliverStaleResult),
        ]
    }

    fn package_watcher_proptest_config(cases: u32) -> proptest::test_runner::Config {
        proptest::test_runner::contextualize_config(proptest::test_runner::Config {
            cases,
            source_file: Some(file!()),
            failure_persistence: Some(Box::new(
                proptest::test_runner::FileFailurePersistence::WithSource("proptest-regressions"),
            )),
            ..proptest::test_runner::Config::default()
        })
    }

    fn parse_epoch_tag(tag: &str) -> Option<usize> {
        let rest = tag.strip_prefix("epoch-")?;
        let (epoch_str, _) = rest.split_once("-call-")?;
        epoch_str.parse().ok()
    }

    fn verify_package_watcher_sequence(
        repo_root: &AbsoluteSystemPathBuf,
        repository_ignore: &Arc<crate::RepositoryIgnore>,
        steps: Vec<PackageWatcherStep>,
    ) -> Result<(), proptest::test_runner::TestCaseError> {
        use std::sync::atomic::{AtomicUsize, Ordering};

        use proptest::{prop_assert, prop_assert_eq};
        use tokio::sync::{mpsc, oneshot};

        use super::{DiscoveryResult, PackageState, State, Subscriber};
        use crate::debouncer::RefreshVersion;

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .unwrap();

        rt.block_on(async move {
            let invalidation_epoch = Arc::new(AtomicUsize::new(1));
            let calls = Arc::new(AtomicUsize::new(0));
            let in_flight = Arc::new(AtomicUsize::new(0));
            let max_in_flight = Arc::new(AtomicUsize::new(0));
            let (started_tx, mut started_rx) = mpsc::unbounded_channel();

            let hook = {
                let invalidation_epoch = invalidation_epoch.clone();
                let calls = calls.clone();
                let in_flight = in_flight.clone();
                let max_in_flight = max_in_flight.clone();
                Arc::new(move |_, _| {
                    let invalidation_epoch = invalidation_epoch.clone();
                    let calls = calls.clone();
                    let in_flight = in_flight.clone();
                    let max_in_flight = max_in_flight.clone();
                    let started_tx = started_tx.clone();
                    Box::pin(async move {
                        let call = calls.fetch_add(1, Ordering::SeqCst) + 1;
                        let snapshot_epoch = invalidation_epoch.load(Ordering::SeqCst);
                        let now_active = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                        max_in_flight.fetch_max(now_active, Ordering::SeqCst);
                        let (release_tx, release_rx) = oneshot::channel::<()>();
                        let _ = started_tx.send((call, snapshot_epoch, release_tx));
                        let _ = release_rx.await;
                        in_flight.fetch_sub(1, Ordering::SeqCst);
                        PackageState::NoPackageManager(format!("epoch-{snapshot_epoch}-call-{call}"))
                    })
                        as std::pin::Pin<Box<dyn std::future::Future<Output = PackageState> + Send>>
                })
            };

            let (_file_event_tx, source) = WatchSource::channel();
            let cookie_writer = CookieWriter::new(
                &repo_root.join_component("cookies"),
                Duration::from_secs(5),
                source,
            );
            let mut subscriber = Subscriber::new(
                repo_root.clone(),
                cookie_writer,
                false,
                repository_ignore.clone(),
            )
            .unwrap();
            subscriber.discovery_hook = Some(hook);
            let published = subscriber.package_discovery_tx.subscribe();
            let (package_state_tx, mut package_state_rx) = mpsc::channel(256);

            let mut state = State::Pending(subscriber.queue_rediscovery(true, package_state_tx.clone()));
            let mut gated_scan: Option<(usize, usize, oneshot::Sender<()>)> = None;
            let mut stale_results: Vec<(RefreshVersion, String)> = Vec::new();
            let mut last_published_epoch: usize = 0;

            let root_event = notify::Event {
                kind: notify::EventKind::Modify(notify::event::ModifyKind::Data(
                    notify::event::DataChange::Content,
                )),
                paths: vec![repo_root.join_component("package.json").into()],
                attrs: Default::default(),
            };

            let yield_tasks = || async {
                for _ in 0..6 {
                    tokio::task::yield_now().await;
                }
            };

            yield_tasks().await;
            if let Ok(scan) = started_rx.try_recv() {
                gated_scan = Some(scan);
            }

            for step in steps {
                match step {
                    PackageWatcherStep::RootFileInvalidation => {
                        invalidation_epoch.fetch_add(1, Ordering::SeqCst);
                        subscriber
                            .handle_file_event(&mut state, &root_event, &package_state_tx)
                            .await;
                        yield_tasks().await;
                    }
                    PackageWatcherStep::WatcherErrorInvalidation => {
                        invalidation_epoch.fetch_add(1, Ordering::SeqCst);
                        subscriber.bump_or_queue_rediscovery(&mut state, &package_state_tx);
                        yield_tasks().await;
                    }
                    PackageWatcherStep::AdvanceMs(ms) => {
                        tokio::time::advance(Duration::from_millis(ms)).await;
                        yield_tasks().await;
                    }
                    PackageWatcherStep::ReleaseInFlight => {
                        if let Some((_, _, release_tx)) = gated_scan.take() {
                            let _ = release_tx.send(());
                            yield_tasks().await;
                        }
                    }
                    PackageWatcherStep::DeliverPendingResult => {
                        if let Ok(result) = package_state_rx.try_recv() {
                            let tag = match &result.state {
                                PackageState::NoPackageManager(msg) => msg.clone(),
                                _ => String::new(),
                            };
                            let result_epoch = parse_epoch_tag(&tag).unwrap_or(0);
                            stale_results.push((result.version, tag.clone()));
                            let latest_epoch = invalidation_epoch.load(Ordering::SeqCst);

                            subscriber.handle_discovery_result(
                                result,
                                &mut state,
                                &package_state_tx,
                            );
                            yield_tasks().await;

                            if result_epoch < latest_epoch {
                                prop_assert!(
                                    matches!(state, State::Pending(_)),
                                    "stale discovery from epoch {} must trigger rerun at epoch {}",
                                    result_epoch,
                                    latest_epoch
                                );
                                prop_assert!(
                                    published.borrow().is_none(),
                                    "stale discovery from epoch {} must not publish at epoch {}",
                                    result_epoch,
                                    latest_epoch
                                );
                            } else {
                                prop_assert!(matches!(state, State::Ready(_)));
                                prop_assert!(
                                    matches!(published.borrow().as_ref(), Some(Err(msg)) if msg == &tag),
                                    "un-invalidated discovery must publish its tag"
                                );
                                prop_assert!(result_epoch >= last_published_epoch);
                                last_published_epoch = result_epoch;
                            }
                        }
                    }
                    PackageWatcherStep::DeliverStaleResult(idx) => {
                        if let Some((stale_version, stale_tag)) =
                            stale_results.get(idx % stale_results.len().max(1))
                        {
                            let read_published_tag = || match published.borrow().as_ref() {
                                Some(Err(tag)) => Some(tag.clone()),
                                _ => None,
                            };
                            let before_published = read_published_tag();
                            let was_ready = matches!(state, State::Ready(_));
                            let active_version = match &state {
                                State::Pending(pending) => Some(pending.version()),
                                State::Ready(_) => None,
                            };
                            if active_version != Some(*stale_version) {
                                subscriber.handle_discovery_result(
                                    DiscoveryResult {
                                        version: *stale_version,
                                        state: PackageState::NoPackageManager(format!(
                                            "STALE-{stale_tag}"
                                        )),
                                    },
                                    &mut state,
                                    &package_state_tx,
                                );
                                prop_assert_eq!(
                                    read_published_tag(),
                                    before_published,
                                    "stale discovery result must never overwrite published state"
                                );
                                prop_assert_eq!(matches!(state, State::Ready(_)), was_ready);
                            }
                        }
                    }
                }

                if gated_scan.is_none()
                    && let Ok(scan) = started_rx.try_recv()
                {
                    gated_scan = Some(scan);
                }
                prop_assert!(
                    max_in_flight.load(Ordering::SeqCst) <= 1,
                    "package discovery scans must never overlap"
                );
            }

            // Quiescent drain: complete any active scan and follow-up rerun.
            for _ in 0..4 {
                if matches!(state, State::Ready(_)) && gated_scan.is_none() {
                    break;
                }
                if gated_scan.is_none() {
                    tokio::time::advance(Duration::from_millis(20)).await;
                    yield_tasks().await;
                    if let Ok(scan) = started_rx.try_recv() {
                        gated_scan = Some(scan);
                    }
                }
                if let Some((_, _, release_tx)) = gated_scan.take() {
                    let _ = release_tx.send(());
                    yield_tasks().await;
                }
                while let Ok(result) = package_state_rx.try_recv() {
                    subscriber.handle_discovery_result(result, &mut state, &package_state_tx);
                    yield_tasks().await;
                }
                if gated_scan.is_none()
                    && let Ok(scan) = started_rx.try_recv()
                {
                    gated_scan = Some(scan);
                }
            }

            prop_assert!(matches!(state, State::Ready(_)));
            prop_assert_eq!(in_flight.load(Ordering::SeqCst), 0);
            prop_assert!(max_in_flight.load(Ordering::SeqCst) <= 1);
            let final_epoch = invalidation_epoch.load(Ordering::SeqCst);
            let published_epoch = match published.borrow().as_ref() {
                Some(Err(tag)) => parse_epoch_tag(tag),
                _ => None,
            };
            prop_assert_eq!(
                published_epoch,
                Some(final_epoch),
                "final published discovery must reflect the latest invalidation epoch"
            );
            Ok(())
        })
    }

    #[test]
    fn subscriber_rejects_stale_discoveries_and_coalesces_invalidations() {
        let tmp = tempfile::tempdir().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(tmp.path())
            .unwrap()
            .to_realpath()
            .unwrap();
        let repository_ignore = Arc::new(crate::RepositoryIgnore::new(repo_root.as_std_path()));
        let mut runner =
            proptest::test_runner::TestRunner::new(package_watcher_proptest_config(64));
        runner
            .run(
                &proptest::collection::vec(package_watcher_step_strategy(), 1..35),
                |steps| verify_package_watcher_sequence(&repo_root, &repository_ignore, steps),
            )
            .unwrap();
    }

    #[test]
    #[ignore = "extended package watcher invalidation exploration"]
    fn subscriber_invalidations_extended_exploration() {
        let tmp = tempfile::tempdir().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(tmp.path())
            .unwrap()
            .to_realpath()
            .unwrap();
        let repository_ignore = Arc::new(crate::RepositoryIgnore::new(repo_root.as_std_path()));
        let mut runner =
            proptest::test_runner::TestRunner::new(package_watcher_proptest_config(512));
        runner
            .run(
                &proptest::collection::vec(package_watcher_step_strategy(), 1..50),
                |steps| verify_package_watcher_sequence(&repo_root, &repository_ignore, steps),
            )
            .unwrap();
    }
}
