use std::{io, sync::Arc, time::Duration};

use miette::Diagnostic;
use thiserror::Error;
use tokio::sync::Mutex;
use tracing::info;
use turbopath::{AbsoluteSystemPathBuf, PathError};
use turborepo_repository::{
    package_graph::{
        PackageName, RepositoryDiscoveryScope, RepositoryDiscoverySnapshot,
        RepositoryDiscoveryWorkspaceRoot,
    },
    toolchain::ToolchainId,
};

use super::{
    Paths,
    connector::{DaemonConnector, DaemonConnectorError},
    endpoint::{DaemonStream, SocketOpenError},
    proto::DiscoverPackagesResponse,
    rpc::{RpcError, RpcErrorCode, RpcRequest, RpcResponse, read_frame, write_frame},
};
use crate::proto;

#[allow(clippy::result_large_err)]
fn repository_discovery_from_proto(
    response: DiscoverPackagesResponse,
) -> Result<RepositoryDiscoverySnapshot, DaemonError> {
    let scopes = response
        .scopes
        .into_iter()
        .map(|scope| {
            Ok::<_, DaemonError>(RepositoryDiscoveryScope {
                name: PackageName::from(scope.name),
                toolchain: ToolchainId::new(scope.toolchain),
                manifest_path: AbsoluteSystemPathBuf::new(scope.manifest_path)
                    .map_err(|_| DaemonError::MalformedResponse)?,
                tasks: scope.tasks,
            })
        })
        .collect::<Result<_, _>>()?;
    let workspace_roots = response
        .workspace_roots
        .into_iter()
        .map(|root| {
            Ok::<_, DaemonError>(RepositoryDiscoveryWorkspaceRoot {
                toolchain: ToolchainId::new(root.toolchain),
                kind: root.kind,
                path: AbsoluteSystemPathBuf::new(root.path)
                    .map_err(|_| DaemonError::MalformedResponse)?,
            })
        })
        .collect::<Result<_, _>>()?;

    Ok(RepositoryDiscoverySnapshot {
        scopes,
        workspace_roots,
    })
}

fn rpc_error(error: RpcError) -> DaemonError {
    match error.code {
        RpcErrorCode::FailedPrecondition => DaemonError::VersionMismatch(error.message),
        RpcErrorCode::Unimplemented => {
            DaemonError::VersionMismatch("rpc not implemented on daemon".to_string())
        }
        RpcErrorCode::Unavailable => DaemonError::Unavailable(error.message),
        code => DaemonError::RpcFailure(format!("{code:?}: {}", error.message)),
    }
}

/// A JSON RPC connection to the daemon.
#[derive(Debug, Clone)]
pub struct DaemonConnection {
    stream: Arc<Mutex<DaemonStream>>,
}

#[allow(clippy::result_large_err)]
impl DaemonConnection {
    const REQUEST_TIMEOUT: Duration = Duration::from_secs(1);

    pub(crate) fn new(stream: DaemonStream) -> Self {
        Self {
            stream: Arc::new(Mutex::new(stream)),
        }
    }

    #[allow(clippy::result_large_err)]
    async fn call(&self, request: RpcRequest) -> Result<RpcResponse, DaemonError> {
        let mut stream = self.stream.lock().await;
        let exchange = async {
            write_frame(&mut *stream, &request)
                .await
                .map_err(|err| DaemonError::Transport(err.to_string()))?;
            let frame = read_frame(&mut *stream)
                .await
                .map_err(|err| DaemonError::Transport(err.to_string()))?
                .ok_or_else(|| DaemonError::Transport("daemon closed connection".to_string()))?;
            serde_json::from_slice::<RpcResponse>(&frame)
                .map_err(|_| DaemonError::MalformedResponse)
        };
        tokio::time::timeout(Self::REQUEST_TIMEOUT, exchange)
            .await
            .map_err(|_| DaemonError::Timeout)?
    }

    pub async fn hello(
        &self,
        request: proto::HelloRequest,
    ) -> Result<proto::HelloResponse, DaemonError> {
        match self.call(RpcRequest::Hello(request)).await? {
            RpcResponse::Hello(response) => Ok(response),
            RpcResponse::Error(error) => Err(rpc_error(error)),
            _ => Err(DaemonError::MalformedResponse),
        }
    }

    pub async fn shutdown(
        &self,
        _request: proto::ShutdownRequest,
    ) -> Result<proto::ShutdownResponse, DaemonError> {
        match self.call(RpcRequest::Shutdown).await? {
            RpcResponse::Shutdown(response) => Ok(response),
            RpcResponse::Error(error) => Err(rpc_error(error)),
            _ => Err(DaemonError::MalformedResponse),
        }
    }

    pub async fn status(
        &self,
        _request: proto::StatusRequest,
    ) -> Result<proto::StatusResponse, DaemonError> {
        match self.call(RpcRequest::Status).await? {
            RpcResponse::Status(response) => Ok(response),
            RpcResponse::Error(error) => Err(rpc_error(error)),
            _ => Err(DaemonError::MalformedResponse),
        }
    }

    pub async fn discover_packages_blocking(
        &self,
        _request: proto::DiscoverPackagesRequest,
    ) -> Result<proto::DiscoverPackagesResponse, DaemonError> {
        match self.call(RpcRequest::DiscoverPackagesBlocking).await? {
            RpcResponse::DiscoverPackagesBlocking(response) => Ok(response),
            RpcResponse::Error(error) => Err(rpc_error(error)),
            _ => Err(DaemonError::MalformedResponse),
        }
    }
}

#[derive(Debug, Clone)]
pub struct DaemonClient<T> {
    client: DaemonConnection,
    connect_settings: T,
}

impl DaemonClient<()> {
    pub fn new(client: DaemonConnection) -> Self {
        Self {
            client,
            connect_settings: (),
        }
    }

    /// Augment the client with the connect settings, allowing it to be
    /// restarted.
    pub fn with_connect_settings(
        self,
        connect_settings: DaemonConnector,
    ) -> DaemonClient<DaemonConnector> {
        DaemonClient {
            client: self.client,
            connect_settings,
        }
    }
}

#[allow(clippy::result_large_err)]
impl<T> DaemonClient<T> {
    /// Interrogate the server for its version.
    #[tracing::instrument(skip(self))]
    pub(super) async fn handshake(&mut self) -> Result<(), DaemonError> {
        let _ret = self
            .client
            .hello(proto::HelloRequest {
                version: proto::VERSION.to_string(),
                // minor version means that we need the daemon server to have at least the
                // same features as us, but it can have more. it is unlikely that we will
                // ever want to change the version range but we can tune it if, for example,
                // we need to lock to a specific minor version.
                supported_version_range: proto::VersionRange::Minor.into(),
                // todo(arlyon): add session id
                ..Default::default()
            })
            .await?;

        Ok(())
    }

    /// Stops the daemon and closes the connection, returning
    /// the connection settings that were used to connect.
    pub async fn stop(self) -> Result<T, DaemonError> {
        info!("Stopping daemon");
        self.client.shutdown(proto::ShutdownRequest {}).await?;
        Ok(self.connect_settings)
    }

    /// Get the status of the daemon.
    pub async fn status(&mut self) -> Result<proto::DaemonStatus, DaemonError> {
        self.client
            .status(proto::StatusRequest {})
            .await?
            .daemon_status
            .ok_or(DaemonError::MalformedResponse)
    }

    pub async fn discover_packages_blocking(
        &mut self,
    ) -> Result<DiscoverPackagesResponse, DaemonError> {
        let response = self
            .client
            .discover_packages_blocking(proto::DiscoverPackagesRequest {})
            .await?;

        Ok(response)
    }

    pub async fn discover_repository_blocking(
        &mut self,
    ) -> Result<RepositoryDiscoverySnapshot, DaemonError> {
        repository_discovery_from_proto(self.discover_packages_blocking().await?)
    }
}

impl DaemonClient<DaemonConnector> {
    /// Stops the daemon, closes the connection, and opens a new connection.
    #[allow(clippy::result_large_err)]
    pub async fn restart(self) -> Result<DaemonClient<DaemonConnector>, DaemonError> {
        self.stop().await?.connect().await.map_err(Into::into)
    }

    pub fn paths(&self) -> &Paths {
        &self.connect_settings.paths
    }
}

#[derive(Error, Debug, Diagnostic)]
pub enum DaemonError {
    /// The server was connected but is now unavailable.
    #[error("server is unavailable: {0}")]
    Unavailable(String),
    #[error("error opening socket: {0}")]
    SocketOpen(#[from] SocketOpenError),
    /// The server is running a different version of turborepo.
    #[error("version mismatch: {0}")]
    #[diagnostic(help("try restarting the daemon with `turbo daemon restart`."))]
    VersionMismatch(String),
    /// There is an issue with the underlying RPC transport.
    #[error("bad rpc transport: {0}")]
    Transport(String),
    /// The daemon returned an unexpected error code.
    #[error("bad rpc status code: {0}")]
    RpcFailure(String),
    /// The daemon returned a malformed response.
    #[error("malformed response")]
    MalformedResponse,
    /// There was an issue connecting to the daemon.
    #[error("unable to connect: {0}")]
    DaemonConnect(#[from] DaemonConnectorError),
    /// The timeout specified was invalid.
    #[error("invalid timeout specified ({0})")]
    #[allow(dead_code)]
    InvalidTimeout(String),

    #[error("request timed out")]
    Timeout,

    #[error("unable to display output: {0}")]
    DisplayError(#[from] serde_json::Error),

    #[error("unable to construct log file name: {0}")]
    InvalidLogFile(#[from] time::Error),

    #[error("unable to complete daemon clean")]
    CleanFailed,

    #[error("failed to setup cookie dir {1}: {0}")]
    CookieDir(io::Error, AbsoluteSystemPathBuf),

    #[error("unable to construct daemon paths: {0}")]
    Path(#[from] PathError),

    #[error("failed to determine package manager: {0}")]
    PackageManager(#[from] turborepo_repository::package_manager::Error),

    #[error("failed to setup file watching: {0}")]
    WatcherSetup(#[from] turborepo_filewatch::WatchError),

    #[error("`tail` is not installed. Please install it to use this feature.")]
    TailNotInstalled,

    #[error("could not find log file")]
    LogFileNotFound,
}

#[cfg(test)]
mod test {
    use crate::{
        client::repository_discovery_from_proto,
        proto::{DiscoverPackagesResponse, RepositoryScope, RepositoryWorkspaceRoot},
    };

    #[test]
    fn decodes_generic_repository_discovery() {
        let manifest_path = if cfg!(windows) {
            r"C:\repo\Cargo.toml"
        } else {
            "/repo/Cargo.toml"
        };
        let response = DiscoverPackagesResponse {
            scopes: vec![RepositoryScope {
                name: "api".to_string(),
                toolchain: "rust".to_string(),
                manifest_path: manifest_path.to_string(),
                tasks: vec!["build".to_string(), "test".to_string()],
            }],
            workspace_roots: vec![RepositoryWorkspaceRoot {
                toolchain: "rust".to_string(),
                kind: "cargo".to_string(),
                path: if cfg!(windows) {
                    r"C:\repo".to_string()
                } else {
                    "/repo".to_string()
                },
            }],
        };

        let snapshot = repository_discovery_from_proto(response).unwrap();
        assert_eq!(snapshot.scopes[0].name.as_str(), "api");
        assert_eq!(snapshot.scopes[0].toolchain.as_str(), "rust");
        assert_eq!(snapshot.scopes[0].tasks, ["build", "test"]);
        assert_eq!(snapshot.workspace_roots[0].kind, "cargo");
    }
}
