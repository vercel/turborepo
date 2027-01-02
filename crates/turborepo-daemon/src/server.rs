//! Daemon Server
//!
//! This module houses the daemon server. For more information, go to the
//! [daemon module](std::daemon).

#![allow(clippy::result_large_err)]

use std::{
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use futures::Future;
use prost::UnknownEnumValue;
use semver::Version;
use tokio::{
    select,
    sync::{mpsc, oneshot},
    task::JoinHandle,
};
use tonic::{server::NamedService, transport::Server};
use tower::ServiceBuilder;
use tracing::{info, trace, warn};
use turbopath::{AbsoluteSystemPath, AbsoluteSystemPathBuf};
use turborepo_filewatch::{FileSystemWatcher, WatchError, WatchScope};
use turborepo_repository::package_manager;
use turborepo_repository_watcher::WatchStack;
use turborepo_scm::{FileHashMode, ScmOptions};

use super::{bump_timeout::BumpTimeout, endpoint::SocketOpenError, proto};
use crate::{
    PackageChangesWatcher, PackageChangesWatcherArgs, Paths, bump_timeout_layer::BumpTimeoutLayer,
    default_timeout_layer::DefaultTimeoutLayer, endpoint::listen_socket,
};

#[derive(Debug)]
#[allow(dead_code)]
pub enum CloseReason {
    Timeout,
    Shutdown,
    WatcherClosed,
    WatcherSetupError(WatchError),
    ServerClosed,
    Interrupt,
    SocketOpenError(SocketOpenError),
}

/// We may need to pass out references to a subset of these, so
/// we'll make them public Arcs. Eventually we can stabilize on
/// a general API and close this up.
pub struct FileWatching<W: PackageChangesWatcher + 'static> {
    repo_root: AbsoluteSystemPathBuf,
    stack: WatchStack,
    pub package_changes_watcher: OnceLock<Arc<W>>,
    custom_turbo_json_path: Option<AbsoluteSystemPathBuf>,
    allow_no_package_manager: bool,
    package_changes_watcher_factory: Arc<dyn Fn(PackageChangesWatcherArgs) -> W + Send + Sync>,
}

impl<W: PackageChangesWatcher + 'static> Clone for FileWatching<W> {
    fn clone(&self) -> Self {
        let new_package_changes_watcher = OnceLock::new();
        if let Some(watcher) = self.package_changes_watcher.get() {
            let _ = new_package_changes_watcher.set(Arc::clone(watcher));
        }

        Self {
            repo_root: self.repo_root.clone(),
            stack: self.stack.clone(),
            package_changes_watcher: new_package_changes_watcher,
            custom_turbo_json_path: self.custom_turbo_json_path.clone(),
            allow_no_package_manager: self.allow_no_package_manager,
            package_changes_watcher_factory: self.package_changes_watcher_factory.clone(),
        }
    }
}

impl<W: PackageChangesWatcher + 'static> FileWatching<W> {
    /// This function is called in the constructor for the `TurboGrpcService`
    /// and should defer ALL heavy computation to the background, making use
    /// of `OptionalWatch` to ensure that the server can start up without
    /// waiting for the filewatcher to be ready. Using `OptionalWatch`,
    /// dependent services can wait for resources they need to become
    /// available, and the server can start up without waiting for them.
    pub fn new<F>(
        repo_root: AbsoluteSystemPathBuf,
        custom_turbo_json_path: Option<AbsoluteSystemPathBuf>,
        allow_no_package_manager: bool,
        package_changes_watcher_factory: F,
    ) -> Result<FileWatching<W>, WatchError>
    where
        F: Fn(PackageChangesWatcherArgs) -> W + Send + Sync + 'static,
    {
        let stack = WatchStack::start(
            repo_root.clone(),
            allow_no_package_manager,
            ScmOptions::new(FileHashMode::ContentOnly),
            false,
        )?;

        Ok(FileWatching {
            repo_root,
            stack,
            package_changes_watcher: OnceLock::new(),
            custom_turbo_json_path,
            allow_no_package_manager,
            package_changes_watcher_factory: Arc::new(package_changes_watcher_factory),
        })
    }

    pub fn get_or_init_package_changes_watcher(&self) -> Arc<W> {
        self.package_changes_watcher
            .get_or_init(|| {
                let args = PackageChangesWatcherArgs {
                    repo_root: self.repo_root.clone(),
                    file_events: self.stack.source(),
                    package_discovery: self.stack.package_watcher().watch_discovery(),
                    hash_watcher: self.stack.hash_watcher().clone(),
                    custom_turbo_json_path: self.custom_turbo_json_path.clone(),
                    allow_no_package_manager: self.allow_no_package_manager,
                };
                Arc::new((self.package_changes_watcher_factory)(args))
            })
            .clone()
    }

    /// Get the file system watcher
    pub fn file_watcher(&self) -> &Arc<FileSystemWatcher> {
        self.stack.watcher()
    }
}

/// Timeout for every RPC the server handles
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

pub struct TurboGrpcService<S, W>
where
    W: PackageChangesWatcher + 'static,
{
    repo_root: AbsoluteSystemPathBuf,
    paths: Paths,
    timeout: Duration,
    external_shutdown: S,
    custom_turbo_json_path: Option<AbsoluteSystemPathBuf>,
    allow_no_package_manager: bool,
    package_changes_watcher_factory: Arc<dyn Fn(PackageChangesWatcherArgs) -> W + Send + Sync>,
}

impl<S, W> TurboGrpcService<S, W>
where
    S: Future<Output = CloseReason>,
    W: PackageChangesWatcher + 'static,
{
    /// Create a gRPC server providing the Turbod interface. external_shutdown
    /// can be used to deliver a signal to shutdown the server. This is expected
    /// to be wired to signal handling. By default, the server will set up a
    /// file system watcher for the purposes of managing package discovery
    /// state, and use a `LocalPackageDiscovery` instance to refresh the
    /// state if the filewatcher encounters errors.
    pub fn new<F>(
        repo_root: AbsoluteSystemPathBuf,
        paths: Paths,
        timeout: Duration,
        external_shutdown: S,
        custom_turbo_json_path: Option<AbsoluteSystemPathBuf>,
        allow_no_package_manager: bool,
        package_changes_watcher_factory: F,
    ) -> Self
    where
        F: Fn(PackageChangesWatcherArgs) -> W + Send + Sync + 'static,
    {
        TurboGrpcService {
            repo_root,
            paths,
            timeout,
            external_shutdown,
            custom_turbo_json_path,
            allow_no_package_manager,
            package_changes_watcher_factory: Arc::new(package_changes_watcher_factory),
        }
    }

    pub async fn serve(self) -> Result<CloseReason, package_manager::Error> {
        let Self {
            external_shutdown,
            paths,
            repo_root,
            timeout,
            custom_turbo_json_path,
            allow_no_package_manager,
            package_changes_watcher_factory,
        } = self;

        let (trigger_shutdown, mut shutdown_signal) = mpsc::channel::<()>(1);

        let factory = package_changes_watcher_factory.clone();
        let (service, exit_root_watch, watch_root_handle) = match TurboGrpcServiceInner::new(
            repo_root.clone(),
            trigger_shutdown,
            paths.log_file,
            custom_turbo_json_path,
            allow_no_package_manager,
            move |args| (factory)(args),
        ) {
            Ok(inner) => inner,
            Err(err) => return Ok(CloseReason::WatcherSetupError(err)),
        };

        let running = Arc::new(AtomicBool::new(true));
        let (_pid_lock, stream) =
            match listen_socket(&paths.pid_file, &paths.sock_file, running.clone()).await {
                Ok((pid_lock, stream)) => (pid_lock, stream),
                Err(e) => return Ok(CloseReason::SocketOpenError(e)),
            };
        trace!("acquired connection stream for socket");

        let bump_timeout = Arc::new(BumpTimeout::new(timeout));
        let timeout_fut = bump_timeout.wait();

        let (grpc_shutdown_tx, shutdown_reason) = oneshot::channel();
        let shutdown_fut = async move {
            select! {
                _ = shutdown_signal.recv() => grpc_shutdown_tx.send(CloseReason::Shutdown).ok(),
                _ = timeout_fut => grpc_shutdown_tx.send(CloseReason::Timeout).ok(),
                reason = external_shutdown => grpc_shutdown_tx.send(reason).ok(),
            };
        };

        let server_fut = {
            let service = ServiceBuilder::new()
                .layer(BumpTimeoutLayer::new(bump_timeout.clone()))
                .layer(DefaultTimeoutLayer)
                .service(proto::turbod_server::TurbodServer::new(service));

            Server::builder()
                .timeout(REQUEST_TIMEOUT)
                .add_service(service)
                .serve_with_incoming_shutdown(stream, shutdown_fut)
        };
        tracing::debug!("server started");
        let _ = server_fut.await;
        tracing::debug!("server exited");
        running.store(false, Ordering::SeqCst);
        let close_reason = shutdown_reason.await.unwrap_or(CloseReason::ServerClosed);
        let _ = exit_root_watch.send(());
        let _ = watch_root_handle.await;
        trace!("root watching exited");
        Ok(close_reason)
    }
}

struct TurboGrpcServiceInner<W: PackageChangesWatcher + 'static> {
    shutdown: mpsc::Sender<()>,
    file_watching: FileWatching<W>,
    start_time: Instant,
    log_file: AbsoluteSystemPathBuf,
}

type TurboGrpcServiceInnerInit<W> = Result<
    (
        TurboGrpcServiceInner<W>,
        oneshot::Sender<()>,
        JoinHandle<Result<(), WatchError>>,
    ),
    WatchError,
>;

impl<W: PackageChangesWatcher + 'static> TurboGrpcServiceInner<W> {
    pub(crate) fn new<F>(
        repo_root: AbsoluteSystemPathBuf,
        trigger_shutdown: mpsc::Sender<()>,
        log_file: AbsoluteSystemPathBuf,
        custom_turbo_json_path: Option<AbsoluteSystemPathBuf>,
        allow_no_package_manager: bool,
        package_changes_watcher_factory: F,
    ) -> TurboGrpcServiceInnerInit<W>
    where
        F: Fn(PackageChangesWatcherArgs) -> W + Send + Sync + 'static,
    {
        let file_watching = FileWatching::new(
            repo_root.clone(),
            custom_turbo_json_path,
            allow_no_package_manager,
            package_changes_watcher_factory,
        )?;

        tracing::debug!("initing package discovery");

        let (exit_root_watch, root_watch_exit_signal) = oneshot::channel();
        let watch_root_handle = tokio::task::spawn(watch_root(
            file_watching.clone(),
            repo_root.clone(),
            trigger_shutdown.clone(),
            root_watch_exit_signal,
        ));

        Ok((
            TurboGrpcServiceInner {
                shutdown: trigger_shutdown,
                file_watching,
                start_time: Instant::now(),
                log_file,
            },
            exit_root_watch,
            watch_root_handle,
        ))
    }

    async fn trigger_shutdown(&self) {
        info!("triggering shutdown");
        let _ = self.shutdown.send(()).await;
    }
}

fn discovery_response(
    snapshot: &turborepo_repository::package_graph::RepositoryDiscoverySnapshot,
) -> proto::DiscoverPackagesResponse {
    proto::DiscoverPackagesResponse {
        scopes: snapshot
            .scopes
            .iter()
            .map(|scope| proto::RepositoryScope {
                name: scope.name.as_str().to_string(),
                toolchain: scope.toolchain.as_str().to_string(),
                manifest_path: scope.manifest_path.to_string(),
                tasks: scope.tasks.clone(),
            })
            .collect(),
        workspace_roots: snapshot
            .workspace_roots
            .iter()
            .map(|root| proto::RepositoryWorkspaceRoot {
                toolchain: root.toolchain.as_str().to_string(),
                kind: root.kind.clone(),
                path: root.path.to_string(),
            })
            .collect(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RootWatchSignal {
    RootPathChanged { root_exists: bool },
    OtherPathChanged,
    WatchError { is_invalidation: bool },
}

fn should_shutdown_on_root_signal(signal: RootWatchSignal) -> bool {
    match signal {
        RootWatchSignal::RootPathChanged { root_exists } => !root_exists,
        RootWatchSignal::OtherPathChanged => false,
        RootWatchSignal::WatchError { is_invalidation } => !is_invalidation,
    }
}

async fn watch_root<W: PackageChangesWatcher + 'static>(
    filewatching_access: FileWatching<W>,
    root: AbsoluteSystemPathBuf,
    trigger_shutdown: mpsc::Sender<()>,
    mut exit_signal: oneshot::Receiver<()>,
) -> Result<(), WatchError> {
    let watched_root = root.clone();
    let mut recv_events = filewatching_access
        .stack
        .source()
        .subscribe(WatchScope::predicate(move |path| {
            path == watched_root.as_std_path()
        }))
        .await
        .map_err(|_| WatchError::Setup("file watching shut down".to_string()))?;

    tracing::debug!("watching root: {:?}", root);

    if !root.exists() {
        warn!("Root directory missing after watcher subscription; triggering shutdown");
        let _ = trigger_shutdown.send(()).await;
        return Ok(());
    }

    loop {
        select! {
            _ = &mut exit_signal => break,
            event = recv_events.recv() => {
                let Ok(event) = event else {
                    break;
                };
                tracing::debug!("root watcher received event: {:?}", event);
                let signal = match event {
                    Ok(event) if event.paths.iter().any(|p| p == (&root as &AbsoluteSystemPath)) => {
                        RootWatchSignal::RootPathChanged {
                            root_exists: root.exists(),
                        }
                    }
                    Ok(_) => RootWatchSignal::OtherPathChanged,
                    Err(error) => RootWatchSignal::WatchError {
                        is_invalidation: error.is_invalidation(),
                    },
                };
                if should_shutdown_on_root_signal(signal) {
                    warn!("Root watcher triggering shutdown");
                    let _ = trigger_shutdown.send(()).await;
                    break;
                }
            }
        }
    }

    tracing::debug!("no longer watching root");

    Ok(())
}

#[tonic::async_trait]
impl<W: PackageChangesWatcher + 'static> proto::turbod_server::Turbod for TurboGrpcServiceInner<W> {
    async fn hello(
        &self,
        request: tonic::Request<proto::HelloRequest>,
    ) -> Result<tonic::Response<proto::HelloResponse>, tonic::Status> {
        let request = request.into_inner();

        let client_version = request.version;
        let server_version = proto::VERSION;

        let passes_version_check = match (
            proto::VersionRange::try_from(request.supported_version_range),
            Version::parse(&client_version),
            Version::parse(server_version),
        ) {
            (_, Err(_), _) | (_, _, Err(_)) | (Err(UnknownEnumValue(_)), _, _) => false,
            (Ok(range), Ok(client), Ok(server)) => compare_versions(client, server, range),
        };

        if passes_version_check {
            Ok(tonic::Response::new(proto::HelloResponse {}))
        } else {
            Err(tonic::Status::failed_precondition(format!(
                "version mismatch. Client {client_version} Server {server_version}"
            )))
        }
    }

    async fn shutdown(
        &self,
        _request: tonic::Request<proto::ShutdownRequest>,
    ) -> Result<tonic::Response<proto::ShutdownResponse>, tonic::Status> {
        self.trigger_shutdown().await;

        Ok(tonic::Response::new(proto::ShutdownResponse {}))
    }

    async fn status(
        &self,
        _request: tonic::Request<proto::StatusRequest>,
    ) -> Result<tonic::Response<proto::StatusResponse>, tonic::Status> {
        Ok(tonic::Response::new(proto::StatusResponse {
            daemon_status: Some(proto::DaemonStatus {
                uptime_msec: self.start_time.elapsed().as_millis() as u64,
                log_file: self.log_file.to_string(),
            }),
        }))
    }

    async fn discover_packages_blocking(
        &self,
        _request: tonic::Request<proto::DiscoverPackagesRequest>,
    ) -> Result<tonic::Response<proto::DiscoverPackagesResponse>, tonic::Status> {
        match self
            .file_watching
            .get_or_init_package_changes_watcher()
            .repository_discovery_blocking()
            .await
        {
            Ok(snapshot) => Ok(tonic::Response::new(discovery_response(&snapshot))),
            Err(crate::RepositoryDiscoveryError::Unavailable) => Err(tonic::Status::unavailable(
                "repository discovery unavailable",
            )),
            Err(crate::RepositoryDiscoveryError::InvalidState(reason)) => {
                Err(tonic::Status::failed_precondition(reason))
            }
        }
    }
}

/// Determine whether a server can serve a client's request based on its
/// version.
///
/// When the `proto::VersionRange` is anything other than `Exact` it means that
/// the server's version must exceed the client's version. For example, if the
/// client is `1.2.3` and the server is `1.2.4`, then the client's request can
/// be served if the `proto::VersionRange` is `Patch`, `Minor`, or `Major`.
/// However, if the server is `1.3.0`, then the client's request can only be
/// served if the `proto::VersionRange` is `Minor` or `Major`.
fn compare_versions(client: Version, server: Version, constraint: proto::VersionRange) -> bool {
    match constraint {
        proto::VersionRange::Exact => client == server,
        proto::VersionRange::Patch => {
            client.major == server.major
                && client.minor == server.minor
                && client.patch <= server.patch
        }
        proto::VersionRange::Minor => client.major == server.major && client.minor <= server.minor,
        proto::VersionRange::Major => client.major == server.major,
    }
}

impl<W: PackageChangesWatcher + 'static> NamedService for TurboGrpcServiceInner<W> {
    const NAME: &'static str = "turborepo.Daemon";
}

#[cfg(test)]
mod test {
    use std::{
        assert_matches,
        time::{Duration, Instant},
    };

    use futures::FutureExt;
    use semver::Version;
    use test_case::test_case;
    use tokio::sync::{broadcast, oneshot};
    use turbopath::AbsoluteSystemPathBuf;

    use super::{RootWatchSignal, compare_versions, should_shutdown_on_root_signal};
    use crate::{
        CloseReason, PackageChangeEvent, PackageChangesWatcher, Paths, TurboGrpcService,
        connector::{WaitAction, wait_for_file},
        proto::VersionRange,
    };

    async fn wait_for_server_ready(paths: &Paths) {
        tokio::time::timeout(
            Duration::from_secs(5),
            wait_for_file(&paths.pid_file, WaitAction::Exists),
        )
        .await
        .expect("timed out waiting for daemon pid file")
        .expect("watching daemon pid file failed");

        #[cfg(not(target_os = "windows"))]
        tokio::time::timeout(
            Duration::from_secs(5),
            wait_for_file(&paths.sock_file, WaitAction::Exists),
        )
        .await
        .expect("timed out waiting for daemon socket file")
        .expect("watching daemon socket file failed");
    }

    #[test]
    fn root_watch_shutdown_decision_table() {
        assert!(should_shutdown_on_root_signal(
            RootWatchSignal::RootPathChanged { root_exists: false }
        ));
        assert!(!should_shutdown_on_root_signal(
            RootWatchSignal::RootPathChanged { root_exists: true }
        ));
        assert!(!should_shutdown_on_root_signal(
            RootWatchSignal::OtherPathChanged
        ));
        assert!(!should_shutdown_on_root_signal(
            RootWatchSignal::WatchError {
                is_invalidation: true,
            }
        ));
        assert!(should_shutdown_on_root_signal(
            RootWatchSignal::WatchError {
                is_invalidation: false,
            }
        ));
    }

    struct MockPackageChangesWatcher {
        tx: broadcast::Sender<PackageChangeEvent>,
    }

    impl MockPackageChangesWatcher {
        fn new(_args: crate::PackageChangesWatcherArgs) -> Self {
            let (tx, _) = broadcast::channel(16);
            Self { tx }
        }
    }

    impl PackageChangesWatcher for MockPackageChangesWatcher {
        async fn package_changes(&self) -> broadcast::Receiver<PackageChangeEvent> {
            self.tx.subscribe()
        }

        async fn repository_discovery(
            &self,
        ) -> Option<
            Result<
                std::sync::Arc<turborepo_repository::package_graph::RepositoryDiscoverySnapshot>,
                crate::RepositoryDiscoveryError,
            >,
        > {
            None
        }

        async fn repository_discovery_blocking(
            &self,
        ) -> Result<
            std::sync::Arc<turborepo_repository::package_graph::RepositoryDiscoverySnapshot>,
            crate::RepositoryDiscoveryError,
        > {
            Err(crate::RepositoryDiscoveryError::Unavailable)
        }
    }

    #[test_case("1.2.3", "1.2.3", VersionRange::Exact, true ; "exact match")]
    #[test_case("1.2.3", "1.2.3", VersionRange::Patch, true ; "patch match")]
    #[test_case("1.2.3", "1.2.3", VersionRange::Minor, true ; "minor match")]
    #[test_case("1.2.3", "1.2.3", VersionRange::Major, true ; "major match")]
    #[test_case("1.2.3", "1.2.4", VersionRange::Exact, false ; "exact mismatch")]
    #[test_case("1.2.3", "1.2.4", VersionRange::Patch, true ; "patch greater match")]
    #[test_case("1.2.3", "1.2.4", VersionRange::Minor, true ; "minor greater match")]
    #[test_case("1.2.3", "1.2.4", VersionRange::Major, true ; "major greater match")]
    #[test_case("1.2.3", "1.2.2", VersionRange::Patch, false ; "patch lesser mismatch")]
    #[test_case("1.2.3", "1.1.3", VersionRange::Patch, false ; "patch lesser minor mismatch")]
    #[test_case("1.2.3", "1.1.0", VersionRange::Minor, false ; "minor lesser mismatch")]
    #[test_case("1.2.3", "0.1.0", VersionRange::Major, false ; "major lesser mismatch")]
    #[test_case("1.10.17-canary.0", "1.10.17-canary.1", VersionRange::Exact, false ; "canary mismatch")]
    #[test_case("1.10.17-canary.0", "1.10.17-canary.1", VersionRange::Patch, true ; "canary match")]
    #[test_case("1.0.0", "2.0.0", VersionRange::Major, false ; "major breaking changes")]

    fn version_match(a: &str, b: &str, constraint: VersionRange, expected: bool) {
        assert_eq!(
            compare_versions(
                Version::parse(a).unwrap(),
                Version::parse(b).unwrap(),
                constraint
            ),
            expected
        )
    }

    #[tokio::test(flavor = "multi_thread")]
    #[tracing_test::traced_test]
    async fn lifecycle() {
        let tempdir = tempfile::tempdir().unwrap();
        let path = AbsoluteSystemPathBuf::try_from(tempdir.path())
            .unwrap()
            .to_realpath()
            .unwrap();

        let repo_root = path.join_component("repo");
        let paths = Paths::from_repo_root(&repo_root).unwrap();
        tracing::info!("start");

        let (tx, rx) = oneshot::channel::<CloseReason>();
        let exit_signal = rx.map(|_result| CloseReason::Interrupt);

        let service = TurboGrpcService::new(
            repo_root.clone(),
            paths.clone(),
            Duration::from_secs(60 * 60),
            exit_signal,
            None,
            false,
            MockPackageChangesWatcher::new,
        );

        repo_root.create_dir_all().unwrap();
        let package_json = repo_root.join_component("package.json");
        package_json
            .create_with_contents(r#"{"workspaces": ["packages/*"]}"#)
            .unwrap();
        repo_root
            .join_component("package-lock.json")
            .create_with_contents("")
            .unwrap();

        let handle = tokio::task::spawn(service.serve());

        wait_for_server_ready(&paths).await;
        assert!(
            paths.pid_file.exists(),
            "pid file must be present at {:?}",
            paths.pid_file
        );
        tx.send(CloseReason::Interrupt).unwrap();
        let close_reason = handle.await.unwrap().unwrap();
        assert_matches!(close_reason, CloseReason::Interrupt);

        tracing::info!("yay we are done");

        assert!(!paths.pid_file.exists(), "pid file must be deleted");

        tracing::info!("and files cleaned up");
    }

    #[tokio::test(flavor = "multi_thread")]
    #[tracing_test::traced_test]
    async fn timeout() {
        let tempdir = tempfile::tempdir().unwrap();
        let path = AbsoluteSystemPathBuf::try_from(tempdir.path())
            .unwrap()
            .to_realpath()
            .unwrap();

        let repo_root = path.join_component("repo");
        let paths = Paths::from_repo_root(&repo_root).unwrap();

        let now = Instant::now();
        let (_tx, rx) = oneshot::channel::<CloseReason>();
        let exit_signal = rx.map(|_result| CloseReason::Interrupt);

        let server = TurboGrpcService::new(
            repo_root.clone(),
            paths.clone(),
            Duration::from_millis(10),
            exit_signal,
            None,
            false,
            MockPackageChangesWatcher::new,
        );

        repo_root.create_dir_all().unwrap();
        let package_json = repo_root.join_component("package.json");
        package_json
            .create_with_contents(r#"{"workspaces": ["packages/*"]}"#)
            .unwrap();
        repo_root
            .join_component("package-lock.json")
            .create_with_contents("")
            .unwrap();

        let close_reason = server.serve().await;

        assert!(
            now.elapsed() >= Duration::from_millis(10),
            "must wait at least 5ms"
        );
        assert_matches!(
            close_reason,
            Ok(CloseReason::Timeout),
            "must close due to timeout"
        );
        assert!(!paths.pid_file.exists(), "pid file must be deleted");
    }

    #[tokio::test(flavor = "multi_thread")]
    #[tracing_test::traced_test]
    async fn test_delete_root() {
        let tempdir = tempfile::tempdir().unwrap();
        let path = AbsoluteSystemPathBuf::try_from(tempdir.path())
            .unwrap()
            .to_realpath()
            .unwrap();

        let repo_root = path.join_component("repo");
        repo_root.create_dir_all().unwrap();
        let package_json = repo_root.join_component("package.json");
        package_json
            .create_with_contents(r#"{"workspaces": ["packages/*"]}"#)
            .unwrap();
        repo_root
            .join_component("package-lock.json")
            .create_with_contents("")
            .unwrap();
        let paths = Paths::from_repo_root(&repo_root).unwrap();

        let (_tx, rx) = oneshot::channel::<CloseReason>();
        let exit_signal = rx.map(|_result| CloseReason::Interrupt);
        let (watch_source_tx, watch_source_rx) =
            oneshot::channel::<turborepo_filewatch::WatchSource>();
        let watch_source_tx = std::sync::Mutex::new(Some(watch_source_tx));

        let server = TurboGrpcService::new(
            repo_root.clone(),
            paths.clone(),
            Duration::from_secs(60 * 60),
            exit_signal,
            None,
            false,
            move |args| {
                if let Some(tx) = watch_source_tx.lock().unwrap().take() {
                    let _ = tx.send(args.file_events.clone());
                }
                MockPackageChangesWatcher::new(args)
            },
        );

        let handle = tokio::task::spawn(server.serve());

        wait_for_server_ready(&paths).await;
        let mut client = crate::DaemonConnector::new(false, false, &repo_root, None)
            .unwrap()
            .connect()
            .await
            .expect("client should connect to daemon server");
        let _ = client.discover_packages_blocking().await;
        let watch_source = tokio::time::timeout(Duration::from_secs(5), watch_source_rx)
            .await
            .expect("watcher factory should capture WatchSource")
            .expect("WatchSource channel should stay open");
        tokio::time::timeout(Duration::from_secs(5), watch_source.ready())
            .await
            .expect("file watcher should become ready")
            .expect("file watcher startup failed");
        drop(client);

        repo_root.remove_dir_all().unwrap();

        let close_reason = tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("no timeout")
            .expect("server exited");
        assert_matches!(close_reason, Ok(CloseReason::Shutdown));
    }

    fn create_temp_workspace() -> (tempfile::TempDir, AbsoluteSystemPathBuf) {
        let tempdir = tempfile::tempdir().unwrap();
        let path = AbsoluteSystemPathBuf::try_from(tempdir.path())
            .unwrap()
            .to_realpath()
            .unwrap();
        let repo_root = path.join_component("repo");
        repo_root.create_dir_all().unwrap();
        repo_root
            .join_component("package.json")
            .create_with_contents(
                r#"{"name": "root", "workspaces": ["packages/*"], "packageManager": "npm@10.5.0"}"#,
            )
            .unwrap();
        repo_root
            .join_component("package-lock.json")
            .create_with_contents("")
            .unwrap();
        let web_dir = repo_root.join_components(&["packages", "web"]);
        web_dir.create_dir_all().unwrap();
        web_dir
            .join_component("package.json")
            .create_with_contents(r#"{"name": "web", "scripts": {"build": "echo web"}}"#)
            .unwrap();
        (tempdir, repo_root)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn supported_rpcs_and_discovery_against_temp_tree() {
        let (_tempdir, repo_root) = create_temp_workspace();
        let paths = Paths::from_repo_root(&repo_root).unwrap();

        let (_tx, rx) = oneshot::channel::<CloseReason>();
        let exit_signal = rx.map(|_result| CloseReason::Interrupt);

        let service = TurboGrpcService::new(
            repo_root.clone(),
            paths.clone(),
            Duration::from_secs(60 * 60),
            exit_signal,
            None,
            false,
            crate::RediscoveringPackageChangesWatcher::new,
        );

        let handle = tokio::task::spawn(service.serve());

        wait_for_server_ready(&paths).await;
        let connector = crate::DaemonConnector::new(false, false, &repo_root, None).unwrap();
        let mut client = tokio::time::timeout(Duration::from_secs(5), connector.connect())
            .await
            .expect("timed out connecting to daemon server")
            .expect("client should connect to daemon server");

        let status = client.status().await.unwrap();
        assert_eq!(status.log_file, paths.log_file.to_string());

        let snapshot = client.discover_repository_blocking().await.unwrap();
        let web = snapshot
            .scopes
            .iter()
            .find(|scope| scope.name.as_str() == "web")
            .expect("web workspace package should be discovered");
        assert_eq!(
            web.manifest_path,
            repo_root.join_components(&["packages", "web", "package.json"])
        );
        assert!(web.tasks.iter().any(|task| task == "build"));

        client.stop().await.unwrap();
        let close_reason = tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("server should shut down")
            .expect("server task should not panic");
        assert_matches!(close_reason, Ok(CloseReason::Shutdown));
        assert!(!paths.pid_file.exists(), "pid file must be deleted");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn removed_rpcs_return_unimplemented_and_reject_old_protocol_version() {
        let (_tempdir, repo_root) = create_temp_workspace();
        let paths = Paths::from_repo_root(&repo_root).unwrap();
        let (trigger_shutdown, mut shutdown_rx) = tokio::sync::mpsc::channel(1);
        let (inner, exit_root_watch, watch_root_handle) = super::TurboGrpcServiceInner::new(
            repo_root,
            trigger_shutdown,
            paths.log_file,
            None,
            false,
            MockPackageChangesWatcher::new,
        )
        .unwrap();

        let (conn_tx, mut conn_rx) = tokio::sync::mpsc::channel(8);
        let incoming = async_stream::stream! {
            while let Some(item) = conn_rx.recv().await {
                yield item;
            }
        };

        let server_handle = tokio::spawn(
            tonic::transport::Server::builder()
                .add_service(crate::proto::turbod_server::TurbodServer::new(inner))
                .serve_with_incoming_shutdown(incoming, async move {
                    let _ = shutdown_rx.recv().await;
                }),
        );

        let channel = tonic::transport::Endpoint::try_from("http://[::]:50051")
            .unwrap()
            .connect_with_connector(tower::service_fn(move |_| {
                let conn_tx = conn_tx.clone();
                async move {
                    let (client, server) = tokio::io::duplex(4096);
                    let server: Result<_, std::io::Error> = Ok(server);
                    conn_tx.send(server).await.unwrap();
                    Ok::<_, std::io::Error>(hyper_util::rt::TokioIo::new(client))
                }
            }))
            .await
            .unwrap();

        let mut raw_client = crate::proto::turbod_client::TurbodClient::new(channel.clone());
        let hello_err = raw_client
            .hello(crate::proto::HelloRequest {
                version: "3.1.0".to_string(),
                supported_version_range: VersionRange::Minor.into(),
                ..Default::default()
            })
            .await
            .expect_err("pre-removal protocol version must fail handshake");
        assert_eq!(hello_err.code(), tonic::Code::FailedPrecondition);

        let mut grpc = tonic::client::Grpc::new(channel);
        for removed_path in [
            "/turbodprotocol.Turbod/NotifyOutputsWritten",
            "/turbodprotocol.Turbod/GetChangedOutputs",
            "/turbodprotocol.Turbod/GetFileHashes",
            "/turbodprotocol.Turbod/PackageChanges",
            "/turbodprotocol.Turbod/DiscoverPackages",
        ] {
            grpc.ready().await.unwrap();
            let path = tonic::codegen::http::uri::PathAndQuery::from_static(removed_path);
            let codec = tonic_prost::ProstCodec::<
                crate::proto::DiscoverPackagesRequest,
                crate::proto::DiscoverPackagesResponse,
            >::default();
            let status = grpc
                .unary(
                    tonic::Request::new(crate::proto::DiscoverPackagesRequest {}),
                    path,
                    codec,
                )
                .await
                .expect_err("removed RPC must return Unimplemented");
            assert_eq!(
                status.code(),
                tonic::Code::Unimplemented,
                "expected Unimplemented for {removed_path}"
            );
        }

        raw_client
            .shutdown(crate::proto::ShutdownRequest {})
            .await
            .unwrap();
        let _ = server_handle.await;
        let _ = exit_root_watch.send(());
        let _ = watch_root_handle.await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn discovery_ignores_turbo_and_git_paths_and_refreshes_on_new_workspace() {
        let (_tempdir, repo_root) = create_temp_workspace();
        let turbo_dir = repo_root.join_components(&[".turbo", "daemon"]);
        turbo_dir.create_dir_all().unwrap();
        let git_dir = repo_root.join_component(".git");
        git_dir.create_dir_all().unwrap();

        let watching = super::FileWatching::new(
            repo_root.clone(),
            None,
            false,
            crate::RediscoveringPackageChangesWatcher::new,
        )
        .unwrap();
        let watcher = watching.get_or_init_package_changes_watcher();
        let initial = watcher.repository_discovery_blocking().await.unwrap();
        assert!(initial.scopes.iter().any(|s| s.name.as_str() == "web"));
        assert!(!initial.scopes.iter().any(|s| s.name.as_str() == "api"));

        let mut changes = watcher.package_changes().await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        while changes.try_recv().is_ok() {}

        turbo_dir
            .join_component("ignored.log")
            .create_with_contents("daemon log")
            .unwrap();
        git_dir
            .join_component("index")
            .create_with_contents("git index")
            .unwrap();

        let ignored = tokio::time::timeout(Duration::from_millis(300), changes.recv()).await;
        assert!(
            ignored.is_err(),
            "writes under .turbo and .git must not trigger package rediscovery"
        );

        let api_dir = repo_root.join_components(&["packages", "api"]);
        api_dir.create_dir_all().unwrap();
        api_dir
            .join_component("package.json")
            .create_with_contents(r#"{"name": "api", "scripts": {"test": "echo api"}}"#)
            .unwrap();

        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                changes
                    .recv()
                    .await
                    .expect("package changes channel should stay open");
                let refreshed = watcher.repository_discovery_blocking().await.unwrap();
                if refreshed.scopes.iter().any(|s| s.name.as_str() == "api") {
                    break;
                }
            }
        })
        .await
        .expect("adding a workspace package should refresh discovery with api");
    }
}
