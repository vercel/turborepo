use std::{
    ffi::OsStr,
    process::Stdio,
    sync::Arc,
    time::{Duration, Instant},
};

use command_group::AsyncCommandGroup;
use notify::{Config, Event, EventKind, Watcher};
use pidlock::PidFileError;
use thiserror::Error;
use tokio::{sync::mpsc, time::timeout};
use tonic::transport::Endpoint;
use tracing::debug;
use turbopath::{AbsoluteSystemPath, AbsoluteSystemPathBuf};

use super::{DaemonClient, Paths, proto::turbod_client::TurbodClient};
use crate::DaemonError;

#[derive(Error, Debug)]
pub enum DaemonConnectorError {
    /// There was a problem when forking to start the daemon.
    #[error("unable to fork")]
    Fork(ForkError),
    /// There was a problem reading the pid file.
    #[error("the process in the pid is not the daemon ({0}) and still running ({1})")]
    WrongPidProcess(u32, u32),
    /// The daemon is not running and will not be started.
    #[error("daemon is not running")]
    NotRunning,
    /// There was an issue connecting to the socket.
    #[error("unable to connect to socket: {0}")]
    Socket(#[from] tonic::transport::Error),
    /// There was an issue performing the handshake.
    #[error("unable to make handshake: {0}")]
    Handshake(#[from] Box<DaemonError>),
    /// Waiting for the socket timed out.
    #[error("timeout while watching directory: {0}")]
    Timeout(#[from] tokio::time::error::Elapsed),
    /// There was an issue in the file watcher.
    #[error("unable to watch directory: {0}")]
    Watcher(#[from] FileWaitError),

    #[error("unable to connect to daemon after {0} retries")]
    ConnectRetriesExceeded(usize),

    #[error("unable to use pid file: {0}")]
    PidFile(#[from] PidFileError),

    #[error("unable to construct daemon paths: {0}")]
    Path(#[from] turbopath::PathError),
}

#[derive(Error, Debug)]
pub enum ForkError {
    #[error("daemon exited before we could connect")]
    Exited,
    #[error("unable to spawn daemon: {source}")]
    Spawn {
        operation: &'static str,
        #[source]
        source: std::io::Error,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ConnectPolicy {
    pub(crate) can_start_server: bool,
    pub(crate) can_kill_server: bool,
    pub(crate) max_attempts: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DaemonLookupDecision {
    UseExisting(u32),
    StartDaemon,
    NotRunning,
}

fn decide_daemon_lookup(can_start_server: bool, owner: Option<u32>) -> DaemonLookupDecision {
    match owner {
        Some(pid) => DaemonLookupDecision::UseExisting(pid),
        None if can_start_server => DaemonLookupDecision::StartDaemon,
        None => DaemonLookupDecision::NotRunning,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DeadServerDecision {
    AlreadyGone,
    Kill(u32),
    WrongOwner { expected: u32, actual: u32 },
}

fn decide_dead_server(expected_pid: u32, owner: Option<u32>) -> DeadServerDecision {
    match owner {
        Some(actual) if actual == expected_pid => DeadServerDecision::Kill(expected_pid),
        Some(actual) => DeadServerDecision::WrongOwner {
            expected: expected_pid,
            actual,
        },
        None => DeadServerDecision::AlreadyGone,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LiveShutdownStopOutcome {
    Sent,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LiveShutdownStopStep {
    WaitForPidDeletion,
    KillDeadThenWaitForPidDeletion,
}

fn decide_live_shutdown_stop(outcome: LiveShutdownStopOutcome) -> LiveShutdownStopStep {
    match outcome {
        LiveShutdownStopOutcome::Sent => LiveShutdownStopStep::WaitForPidDeletion,
        LiveShutdownStopOutcome::Failed => LiveShutdownStopStep::KillDeadThenWaitForPidDeletion,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LiveShutdownWaitOutcome {
    Deleted,
    WatcherError,
    TimedOut,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LiveShutdownWaitStep {
    Complete,
    KillDeadServer,
    FailTimeout,
}

fn decide_live_shutdown_wait(outcome: LiveShutdownWaitOutcome) -> LiveShutdownWaitStep {
    match outcome {
        LiveShutdownWaitOutcome::Deleted => LiveShutdownWaitStep::Complete,
        LiveShutdownWaitOutcome::WatcherError => LiveShutdownWaitStep::KillDeadServer,
        LiveShutdownWaitOutcome::TimedOut => LiveShutdownWaitStep::FailTimeout,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConnectFailure {
    NotRunning,
    PidFile,
    Fork,
    Timeout,
    SocketFatal,
    Handshake,
    WrongPidProcess { expected: u32, actual: u32 },
    RetriesExceeded(usize),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConnectState {
    LookupOwner { attempt: usize },
    SpawnDaemon { attempt: usize },
    ConnectSocket { attempt: usize, pid: u32 },
    Handshake { attempt: usize, pid: u32 },
    StopLiveServer { attempt: usize, pid: u32 },
    KillBeforeShutdownWait { attempt: usize, pid: u32 },
    WaitForPidDeleted { attempt: usize, pid: u32 },
    KillDeadServer { attempt: usize, pid: u32 },
    Connected,
    Failed(ConnectFailure),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConnectEvent {
    OwnerChecked(Result<Option<u32>, ()>),
    Spawned(Result<u32, ()>),
    SocketConnected,
    SocketWatcherError,
    SocketTransportError,
    SocketTimedOut,
    SocketFatal,
    HandshakeOk,
    HandshakeVersionMismatch,
    HandshakeUnavailable,
    HandshakeFatal,
    LiveStop(LiveShutdownStopOutcome),
    KillOwnerChecked(Result<Option<u32>, ()>),
    PidDeleteWait(LiveShutdownWaitOutcome),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConnectAction {
    LookupOwner,
    SleepThenLookupOwner,
    KillProcessThenLookupOwner(u32),
    KillProcessThenFailRetriesExceeded { pid: u32, max_attempts: usize },
    SpawnDaemon,
    ConnectSocket(u32),
    Handshake,
    StopLiveServer,
    CheckOwnerForKill(u32),
    KillProcessThenWaitForPidDeleted(u32),
    WaitForPidDeleted,
    Connected,
    Fail(ConnectFailure),
}

impl ConnectState {
    pub(crate) fn start(policy: ConnectPolicy) -> (Self, ConnectAction) {
        if policy.max_attempts == 0 {
            let failure = ConnectFailure::RetriesExceeded(0);
            (Self::Failed(failure), ConnectAction::Fail(failure))
        } else {
            (Self::LookupOwner { attempt: 0 }, ConnectAction::LookupOwner)
        }
    }

    fn advance_attempt(
        attempt: usize,
        max_attempts: usize,
        backoff: bool,
    ) -> (Self, ConnectAction) {
        let next = attempt + 1;
        if next < max_attempts {
            let action = if backoff {
                ConnectAction::SleepThenLookupOwner
            } else {
                ConnectAction::LookupOwner
            };
            (Self::LookupOwner { attempt: next }, action)
        } else {
            let failure = ConnectFailure::RetriesExceeded(max_attempts);
            (Self::Failed(failure), ConnectAction::Fail(failure))
        }
    }

    pub(crate) fn step(self, policy: ConnectPolicy, event: ConnectEvent) -> (Self, ConnectAction) {
        match (self, event) {
            (Self::LookupOwner { attempt }, ConnectEvent::OwnerChecked(Ok(owner))) => {
                match decide_daemon_lookup(policy.can_start_server, owner) {
                    DaemonLookupDecision::UseExisting(pid) => (
                        Self::ConnectSocket { attempt, pid },
                        ConnectAction::ConnectSocket(pid),
                    ),
                    DaemonLookupDecision::StartDaemon => {
                        (Self::SpawnDaemon { attempt }, ConnectAction::SpawnDaemon)
                    }
                    DaemonLookupDecision::NotRunning => (
                        Self::Failed(ConnectFailure::NotRunning),
                        ConnectAction::Fail(ConnectFailure::NotRunning),
                    ),
                }
            }
            (Self::LookupOwner { .. }, ConnectEvent::OwnerChecked(Err(()))) => (
                Self::Failed(ConnectFailure::PidFile),
                ConnectAction::Fail(ConnectFailure::PidFile),
            ),
            (Self::SpawnDaemon { attempt }, ConnectEvent::Spawned(Ok(pid))) => (
                Self::ConnectSocket { attempt, pid },
                ConnectAction::ConnectSocket(pid),
            ),
            (Self::SpawnDaemon { .. }, ConnectEvent::Spawned(Err(()))) => (
                Self::Failed(ConnectFailure::Fork),
                ConnectAction::Fail(ConnectFailure::Fork),
            ),
            (Self::ConnectSocket { attempt, pid }, ConnectEvent::SocketConnected) => {
                (Self::Handshake { attempt, pid }, ConnectAction::Handshake)
            }
            (Self::ConnectSocket { attempt, .. }, ConnectEvent::SocketWatcherError) => {
                Self::advance_attempt(attempt, policy.max_attempts, false)
            }
            (Self::ConnectSocket { attempt, .. }, ConnectEvent::SocketTransportError) => {
                Self::advance_attempt(attempt, policy.max_attempts, true)
            }
            (Self::ConnectSocket { .. }, ConnectEvent::SocketTimedOut) => (
                Self::Failed(ConnectFailure::Timeout),
                ConnectAction::Fail(ConnectFailure::Timeout),
            ),
            (Self::ConnectSocket { .. }, ConnectEvent::SocketFatal) => (
                Self::Failed(ConnectFailure::SocketFatal),
                ConnectAction::Fail(ConnectFailure::SocketFatal),
            ),
            (Self::Handshake { .. }, ConnectEvent::HandshakeOk) => {
                (Self::Connected, ConnectAction::Connected)
            }
            (Self::Handshake { attempt, pid }, ConnectEvent::HandshakeVersionMismatch)
                if policy.can_kill_server =>
            {
                (
                    Self::StopLiveServer { attempt, pid },
                    ConnectAction::StopLiveServer,
                )
            }
            (
                Self::Handshake { .. },
                ConnectEvent::HandshakeVersionMismatch | ConnectEvent::HandshakeFatal,
            ) => (
                Self::Failed(ConnectFailure::Handshake),
                ConnectAction::Fail(ConnectFailure::Handshake),
            ),
            (Self::Handshake { attempt, pid }, ConnectEvent::HandshakeUnavailable) => (
                Self::KillDeadServer { attempt, pid },
                ConnectAction::CheckOwnerForKill(pid),
            ),
            (Self::StopLiveServer { attempt, pid }, ConnectEvent::LiveStop(outcome)) => {
                match decide_live_shutdown_stop(outcome) {
                    LiveShutdownStopStep::WaitForPidDeletion => (
                        Self::WaitForPidDeleted { attempt, pid },
                        ConnectAction::WaitForPidDeleted,
                    ),
                    LiveShutdownStopStep::KillDeadThenWaitForPidDeletion => (
                        Self::KillBeforeShutdownWait { attempt, pid },
                        ConnectAction::CheckOwnerForKill(pid),
                    ),
                }
            }
            (
                Self::KillBeforeShutdownWait { attempt, pid },
                ConnectEvent::KillOwnerChecked(Ok(owner)),
            ) => match decide_dead_server(pid, owner) {
                DeadServerDecision::Kill(target) => (
                    Self::WaitForPidDeleted { attempt, pid },
                    ConnectAction::KillProcessThenWaitForPidDeleted(target),
                ),
                DeadServerDecision::AlreadyGone => (
                    Self::WaitForPidDeleted { attempt, pid },
                    ConnectAction::WaitForPidDeleted,
                ),
                DeadServerDecision::WrongOwner { expected, actual } => {
                    let failure = ConnectFailure::WrongPidProcess { expected, actual };
                    (Self::Failed(failure), ConnectAction::Fail(failure))
                }
            },
            (Self::KillBeforeShutdownWait { .. }, ConnectEvent::KillOwnerChecked(Err(()))) => (
                Self::Failed(ConnectFailure::PidFile),
                ConnectAction::Fail(ConnectFailure::PidFile),
            ),
            (Self::WaitForPidDeleted { attempt, pid }, ConnectEvent::PidDeleteWait(outcome)) => {
                match decide_live_shutdown_wait(outcome) {
                    LiveShutdownWaitStep::Complete => {
                        Self::advance_attempt(attempt, policy.max_attempts, false)
                    }
                    LiveShutdownWaitStep::KillDeadServer => (
                        Self::KillDeadServer { attempt, pid },
                        ConnectAction::CheckOwnerForKill(pid),
                    ),
                    LiveShutdownWaitStep::FailTimeout => (
                        Self::Failed(ConnectFailure::Timeout),
                        ConnectAction::Fail(ConnectFailure::Timeout),
                    ),
                }
            }
            (Self::KillDeadServer { attempt, pid }, ConnectEvent::KillOwnerChecked(Ok(owner))) => {
                match decide_dead_server(pid, owner) {
                    DeadServerDecision::Kill(target) => {
                        let next = attempt + 1;
                        if next < policy.max_attempts {
                            (
                                Self::LookupOwner { attempt: next },
                                ConnectAction::KillProcessThenLookupOwner(target),
                            )
                        } else {
                            let failure = ConnectFailure::RetriesExceeded(policy.max_attempts);
                            (
                                Self::Failed(failure),
                                ConnectAction::KillProcessThenFailRetriesExceeded {
                                    pid: target,
                                    max_attempts: policy.max_attempts,
                                },
                            )
                        }
                    }
                    DeadServerDecision::AlreadyGone => {
                        Self::advance_attempt(attempt, policy.max_attempts, false)
                    }
                    DeadServerDecision::WrongOwner { expected, actual } => {
                        let failure = ConnectFailure::WrongPidProcess { expected, actual };
                        (Self::Failed(failure), ConnectAction::Fail(failure))
                    }
                }
            }
            (Self::KillDeadServer { .. }, ConnectEvent::KillOwnerChecked(Err(()))) => (
                Self::Failed(ConnectFailure::PidFile),
                ConnectAction::Fail(ConnectFailure::PidFile),
            ),
            (Self::Connected, _) => (Self::Connected, ConnectAction::Connected),
            (Self::Failed(failure), _) => (Self::Failed(failure), ConnectAction::Fail(failure)),
            (other, _) => {
                debug_assert!(false, "unexpected event for connect state {other:?}");
                let failure = ConnectFailure::RetriesExceeded(policy.max_attempts);
                (Self::Failed(failure), ConnectAction::Fail(failure))
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct DaemonConnector {
    /// Whether the connector is allowed to start a daemon if it is not already
    /// running.
    pub can_start_server: bool,
    /// Whether the connector is allowed to kill a running daemon (for example,
    /// in the event of a version mismatch).
    pub can_kill_server: bool,
    pub paths: Paths,
    repo_root: AbsoluteSystemPathBuf,
    /// Optional custom turbo.json path to watch
    pub custom_turbo_json_path: Option<AbsoluteSystemPathBuf>,
}

impl DaemonConnector {
    pub fn new(
        can_start_server: bool,
        can_kill_server: bool,
        repo_root: &AbsoluteSystemPath,
        custom_turbo_json_path: Option<AbsoluteSystemPathBuf>,
    ) -> Result<Self, DaemonConnectorError> {
        let paths = Paths::from_repo_root(repo_root)?;
        Ok(Self {
            can_start_server,
            can_kill_server,
            paths,
            repo_root: repo_root.to_owned(),
            custom_turbo_json_path,
        })
    }

    pub(crate) const CONNECT_RETRY_MAX: usize = 5;
    const CONNECT_TIMEOUT: Duration = Duration::from_secs(1);
    const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(1);
    const SOCKET_TIMEOUT: Duration = Duration::from_secs(5);
    const SOCKET_ERROR_WAIT: Duration = Duration::from_millis(100);

    fn policy(&self) -> ConnectPolicy {
        ConnectPolicy {
            can_start_server: self.can_start_server,
            can_kill_server: self.can_kill_server,
            max_attempts: Self::CONNECT_RETRY_MAX,
        }
    }

    /// Attempt, with retries, to:
    /// 1. find (or start) the daemon process
    /// 2. locate its unix socket
    /// 3. connect to the socket
    /// 4. send the 'hello' message, negotiating versions
    ///
    /// A new server will be spawned (and the old one killed) if
    /// dont_kill is unset and one of these cases is hit:
    /// 1. the versions do not match
    /// 2. the server is not running
    /// 3. the server is unresponsive
    #[tracing::instrument(skip(self))]
    pub async fn connect(self) -> Result<DaemonClient<DaemonConnector>, DaemonConnectorError> {
        let time = Instant::now();
        let policy = self.policy();
        let (mut state, mut action) = ConnectState::start(policy);
        let mut client: Option<DaemonClient<()>> = None;
        let mut last_error: Option<DaemonConnectorError> = None;

        loop {
            let event = match action {
                ConnectAction::LookupOwner => self.check_owner_event(&mut last_error),
                ConnectAction::SleepThenLookupOwner => {
                    tokio::time::sleep(Self::SOCKET_ERROR_WAIT).await;
                    self.check_owner_event(&mut last_error)
                }
                ConnectAction::KillProcessThenLookupOwner(pid) => {
                    debug!("killing dead server with pid: {}", pid);
                    kill_process(pid);
                    self.check_owner_event(&mut last_error)
                }
                ConnectAction::KillProcessThenFailRetriesExceeded { pid, max_attempts } => {
                    debug!("killing dead server with pid: {}", pid);
                    kill_process(pid);
                    return Err(DaemonConnectorError::ConnectRetriesExceeded(max_attempts));
                }
                ConnectAction::SpawnDaemon => {
                    debug!("no pid found, starting daemon");
                    match self.start_daemon().await {
                        Ok(pid) => ConnectEvent::Spawned(Ok(pid)),
                        Err(err) => {
                            last_error = Some(err);
                            ConnectEvent::Spawned(Err(()))
                        }
                    }
                }
                ConnectAction::ConnectSocket(pid) => {
                    debug!("got daemon with pid: {}", pid);
                    match self.get_connection(self.paths.sock_file.clone()).await {
                        Ok(conn) => {
                            client = Some(DaemonClient::new(conn));
                            ConnectEvent::SocketConnected
                        }
                        Err(DaemonConnectorError::Watcher(_)) => ConnectEvent::SocketWatcherError,
                        Err(DaemonConnectorError::Socket(e)) => {
                            debug!("socket error: {}", e);
                            ConnectEvent::SocketTransportError
                        }
                        Err(DaemonConnectorError::Timeout(elapsed)) => {
                            last_error = Some(DaemonConnectorError::Timeout(elapsed));
                            ConnectEvent::SocketTimedOut
                        }
                        Err(err) => {
                            last_error = Some(err);
                            ConnectEvent::SocketFatal
                        }
                    }
                }
                ConnectAction::Handshake => {
                    let Some(active_client) = client.as_mut() else {
                        return Err(DaemonConnectorError::ConnectRetriesExceeded(
                            policy.max_attempts,
                        ));
                    };
                    match active_client.handshake().await {
                        Ok(()) => ConnectEvent::HandshakeOk,
                        Err(DaemonError::VersionMismatch(msg)) => {
                            last_error = Some(DaemonConnectorError::Handshake(Box::new(
                                DaemonError::VersionMismatch(msg),
                            )));
                            ConnectEvent::HandshakeVersionMismatch
                        }
                        Err(DaemonError::Unavailable(_)) => {
                            client = None;
                            ConnectEvent::HandshakeUnavailable
                        }
                        Err(err) => {
                            client = None;
                            last_error = Some(DaemonConnectorError::Handshake(Box::new(err)));
                            ConnectEvent::HandshakeFatal
                        }
                    }
                }
                ConnectAction::StopLiveServer => {
                    let stop_outcome = match client.take() {
                        Some(active_client) => match active_client.stop().await {
                            Ok(_) => LiveShutdownStopOutcome::Sent,
                            Err(_) => LiveShutdownStopOutcome::Failed,
                        },
                        None => LiveShutdownStopOutcome::Failed,
                    };
                    ConnectEvent::LiveStop(stop_outcome)
                }
                ConnectAction::CheckOwnerForKill(_) => match self.pid_lock().get_owner() {
                    Ok(owner) => ConnectEvent::KillOwnerChecked(Ok(owner)),
                    Err(err) => {
                        last_error = Some(err.into());
                        ConnectEvent::KillOwnerChecked(Err(()))
                    }
                },
                ConnectAction::KillProcessThenWaitForPidDeleted(pid) => {
                    debug!("killing dead server with pid: {}", pid);
                    kill_process(pid);
                    self.wait_for_pid_deleted_event(&mut last_error).await
                }
                ConnectAction::WaitForPidDeleted => {
                    self.wait_for_pid_deleted_event(&mut last_error).await
                }
                ConnectAction::Connected => {
                    debug!("connected in {}µs", time.elapsed().as_micros());
                    return match client.take() {
                        Some(active_client) => Ok(active_client.with_connect_settings(self)),
                        None => Err(DaemonConnectorError::ConnectRetriesExceeded(
                            policy.max_attempts,
                        )),
                    };
                }
                ConnectAction::Fail(failure) => {
                    return Err(match failure {
                        ConnectFailure::NotRunning => DaemonConnectorError::NotRunning,
                        ConnectFailure::WrongPidProcess { expected, actual } => {
                            debug!("pidfile is owned by another process, ignoring");
                            DaemonConnectorError::WrongPidProcess(expected, actual)
                        }
                        ConnectFailure::RetriesExceeded(max) => {
                            DaemonConnectorError::ConnectRetriesExceeded(max)
                        }
                        ConnectFailure::PidFile
                        | ConnectFailure::Fork
                        | ConnectFailure::Timeout
                        | ConnectFailure::SocketFatal
                        | ConnectFailure::Handshake => last_error.unwrap_or(
                            DaemonConnectorError::ConnectRetriesExceeded(policy.max_attempts),
                        ),
                    });
                }
            };

            (state, action) = state.step(policy, event);
        }
    }

    fn check_owner_event(&self, last_error: &mut Option<DaemonConnectorError>) -> ConnectEvent {
        debug!("looking for pid in lockfile: {:?}", self.paths.pid_file);
        match self.pid_lock().get_owner() {
            Ok(owner) => {
                if let Some(pid) = owner {
                    debug!("found pid: {}", pid);
                }
                ConnectEvent::OwnerChecked(Ok(owner))
            }
            Err(err) => {
                *last_error = Some(err.into());
                ConnectEvent::OwnerChecked(Err(()))
            }
        }
    }

    async fn wait_for_pid_deleted_event(
        &self,
        last_error: &mut Option<DaemonConnectorError>,
    ) -> ConnectEvent {
        match timeout(
            Self::SHUTDOWN_TIMEOUT,
            wait_for_file(&self.paths.pid_file, WaitAction::Deleted),
        )
        .await
        {
            Ok(Ok(())) => ConnectEvent::PidDeleteWait(LiveShutdownWaitOutcome::Deleted),
            Ok(Err(_)) => ConnectEvent::PidDeleteWait(LiveShutdownWaitOutcome::WatcherError),
            Err(elapsed) => {
                *last_error = Some(DaemonConnectorError::Timeout(elapsed));
                ConnectEvent::PidDeleteWait(LiveShutdownWaitOutcome::TimedOut)
            }
        }
    }

    /// Starts the daemon process, returning its PID.
    async fn start_daemon(&self) -> Result<u32, DaemonConnectorError> {
        let binary_path = std::env::current_exe().map_err(|e| {
            DaemonConnectorError::Fork(ForkError::Spawn {
                operation: "start_daemon",
                source: e,
            })
        })?;
        let mut command =
            Self::daemon_command(binary_path, &self.repo_root, &self.custom_turbo_json_path);

        let mut group = command
            .stderr(Stdio::null())
            .stdout(Stdio::null())
            .group()
            .kill_on_drop(false)
            .spawn()
            .map_err(|e| {
                DaemonConnectorError::Fork(ForkError::Spawn {
                    operation: "start_daemon",
                    source: e,
                })
            })?;

        group
            .inner()
            .id()
            .ok_or(DaemonConnectorError::Fork(ForkError::Exited))
    }

    fn daemon_command(
        binary_path: impl AsRef<OsStr>,
        repo_root: &AbsoluteSystemPath,
        custom_turbo_json_path: &Option<AbsoluteSystemPathBuf>,
    ) -> tokio::process::Command {
        Self::daemon_command_with_config_dirs(
            binary_path,
            repo_root,
            custom_turbo_json_path,
            turborepo_dirs::ConfigDirs::installed(),
        )
    }

    fn daemon_command_with_config_dirs(
        binary_path: impl AsRef<OsStr>,
        repo_root: &AbsoluteSystemPath,
        custom_turbo_json_path: &Option<AbsoluteSystemPathBuf>,
        config_dirs: Option<&turborepo_dirs::ConfigDirs>,
    ) -> tokio::process::Command {
        let mut command = tokio::process::Command::new(binary_path);
        command
            .current_dir(repo_root.as_std_path())
            .arg("--skip-infer")
            .arg("daemon");

        if let Some(path) = custom_turbo_json_path {
            command.arg("--turbo-json-path").arg(path.as_str());
        }

        if let Some(config_dirs) = config_dirs {
            for (key, value) in config_dirs.env_pairs() {
                command.env(key, value);
            }
        }

        command
    }

    /// Gets a connection to given path
    ///
    /// On Windows the socket file cannot be interacted with via any filesystem
    /// apis, due to this we need to just naively attempt to connect on that
    /// platform and retry in case of error.
    #[tracing::instrument(skip(self))]
    async fn get_connection(
        &self,
        path: turbopath::AbsoluteSystemPathBuf,
    ) -> Result<TurbodClient<tonic::transport::Channel>, DaemonConnectorError> {
        // windows doesn't treat sockets as files, so don't attempt to wait
        #[cfg(not(target_os = "windows"))]
        self.wait_for_socket().await?;

        debug!("connecting to socket: {}", path);
        let path = Arc::new(path);

        #[cfg(not(target_os = "windows"))]
        let make_service = move |_| {
            let path = path.clone();
            async move {
                let stream = tokio::net::UnixStream::connect(path.as_path()).await?;
                super::endpoint::authorize_peer(&stream)?;
                Ok::<_, std::io::Error>(hyper_util::rt::TokioIo::new(stream))
            }
        };

        #[cfg(target_os = "windows")]
        let make_service = move |_| {
            let path = path.clone();
            async move {
                super::endpoint::validate_socket_owner(&path)?;
                win(path)
            }
        };

        Endpoint::from_static("http://[::]:50051")
            .timeout(Self::CONNECT_TIMEOUT)
            .connect_with_connector(tower::service_fn(make_service))
            .await
            .map(TurbodClient::new)
            .map_err(DaemonConnectorError::Socket)
    }

    #[tracing::instrument(skip(self))]
    async fn wait_for_socket(&self) -> Result<(), DaemonConnectorError> {
        timeout(
            Self::SOCKET_TIMEOUT,
            wait_for_file(&self.paths.pid_file, WaitAction::Exists),
        )
        .await??;
        timeout(
            Self::SOCKET_TIMEOUT,
            wait_for_file(&self.paths.sock_file, WaitAction::Exists),
        )
        .await?
        .map_err(Into::into)
    }

    fn pid_lock(&self) -> pidlock::Pidlock {
        pidlock::Pidlock::new(self.paths.pid_file.clone().into())
    }
}

fn kill_process(pid: u32) {
    #[cfg(unix)]
    unsafe {
        libc::kill(pid as libc::pid_t, libc::SIGKILL);
    }
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::{
            Foundation::CloseHandle,
            System::Threading::{OpenProcess, PROCESS_TERMINATE, TerminateProcess},
        };
        let handle = OpenProcess(PROCESS_TERMINATE, 0, pid);
        if !handle.is_null() {
            TerminateProcess(handle, 1);
            CloseHandle(handle);
        }
    }
    #[cfg(not(any(unix, windows)))]
    let _ = pid;
}

#[cfg(target_os = "windows")]
fn win(
    path: Arc<turbopath::AbsoluteSystemPathBuf>,
) -> Result<
    hyper_util::rt::TokioIo<
        tokio_util::compat::Compat<async_io::Async<super::endpoint::SafeUnixStream>>,
    >,
    std::io::Error,
> {
    use tokio_util::compat::FuturesAsyncReadCompatExt;
    uds_windows::UnixStream::connect(&*path)
        .map(super::endpoint::SafeUnixStream)
        .and_then(async_io::Async::new)
        .map(FuturesAsyncReadCompatExt::compat)
        .map(hyper_util::rt::TokioIo::new)
}

#[derive(Debug, Error)]
pub enum FileWaitError {
    #[error("failed to register notifier {0}")]
    Notify(#[from] notify::Error),
    #[error("failed to wait for event {source}")]
    Io {
        operation: &'static str,
        #[source]
        source: std::io::Error,
    },
    #[error("invalid path {0}")]
    InvalidPath(turbopath::AbsoluteSystemPathBuf),
}

/// Waits for a file at some path on the filesystem to be created or deleted.
///
/// It does this by watching the parent directory of the path, and waiting for
/// events on that path.
#[tracing::instrument]
pub(crate) async fn wait_for_file(
    path: &turbopath::AbsoluteSystemPathBuf,
    action: WaitAction,
) -> Result<(), FileWaitError> {
    let parent = path
        .parent()
        .ok_or_else(|| FileWaitError::InvalidPath(path.to_owned()))?;

    let file_name = path
        .file_name()
        .map(|f| f.to_owned())
        .ok_or_else(|| FileWaitError::InvalidPath(path.to_owned()))?;

    let (tx, mut rx) = mpsc::channel(1);

    let mut watcher = notify::PollWatcher::new(
        move |res| {
            if let Ok(Event { kind, paths, .. }) = res
                && action.matches_event(&kind, &paths, OsStr::new(&file_name))
            {
                futures::executor::block_on(async {
                    tx.send(()).await.ok();
                });
            }
        },
        Config::default().with_poll_interval(Duration::from_millis(10)),
    )?;

    debug!("creating {:?}", parent);
    std::fs::create_dir_all(parent.as_path()).map_err(|source| {
        crate::connector::FileWaitError::Io {
            operation: "wait_for_file",
            source,
        }
    })?;

    debug!("watching {:?}", parent);
    watcher.watch(parent.as_std_path(), notify::RecursiveMode::NonRecursive)?;

    if action.is_satisfied(path.exists()) {
        return Ok(());
    }

    let _ = rx.recv().await;

    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WaitAction {
    /// Wait for the file to exist.
    Exists,
    /// Wait for the file to be deleted.
    Deleted,
}

impl WaitAction {
    fn is_satisfied(self, path_exists: bool) -> bool {
        match (self, path_exists) {
            (Self::Exists, true) | (Self::Deleted, false) => true,
            (Self::Exists, false) | (Self::Deleted, true) => false,
        }
    }

    fn matches_event(
        self,
        kind: &EventKind,
        paths: &[std::path::PathBuf],
        target_file_name: &OsStr,
    ) -> bool {
        let kind_matches = match self {
            // For some reason, socket creation is not always reported as Create;
            // any non-delete event implies readiness.
            Self::Exists => matches!(
                kind,
                EventKind::Access(_) | EventKind::Create(_) | EventKind::Modify(_)
            ),
            Self::Deleted => matches!(kind, EventKind::Remove(_)),
        };

        kind_matches
            && paths
                .iter()
                .any(|p| p.file_name().is_some_and(|name| name == target_file_name))
    }
}

#[cfg(test)]
mod test {
    use std::{
        assert_matches,
        path::PathBuf,
        sync::atomic::{AtomicBool, Ordering},
    };

    use notify::event::{AccessKind, CreateKind, ModifyKind, RemoveKind};
    use proptest::prelude::*;
    use tokio::sync::{Mutex, oneshot::Sender};
    use tower::ServiceBuilder;
    use tracing::info;
    use turbopath::AbsoluteSystemPathBuf;

    use super::*;
    use crate::{default_timeout_layer::DefaultTimeoutLayer, endpoint::listen_socket, proto};

    #[cfg(not(target_os = "windows"))]
    const NODE_EXE: &str = "node";
    #[cfg(target_os = "windows")]
    const NODE_EXE: &str = "node.exe";

    #[test]
    fn wait_action_decision_table() {
        assert!(WaitAction::Exists.is_satisfied(true));
        assert!(!WaitAction::Exists.is_satisfied(false));
        assert!(WaitAction::Deleted.is_satisfied(false));
        assert!(!WaitAction::Deleted.is_satisfied(true));

        let target = OsStr::new("turbod.sock");
        let matching = [PathBuf::from("/tmp/turbod/turbod.sock")];
        let other = [PathBuf::from("/tmp/turbod/turbod.pid")];
        let mixed = [
            PathBuf::from("/tmp/turbod/turbod.pid"),
            PathBuf::from("/tmp/turbod/turbod.sock"),
        ];

        for kind in [
            EventKind::Access(AccessKind::Any),
            EventKind::Create(CreateKind::Any),
            EventKind::Modify(ModifyKind::Any),
        ] {
            assert!(WaitAction::Exists.matches_event(&kind, &matching, target));
            assert!(WaitAction::Exists.matches_event(&kind, &mixed, target));
            assert!(!WaitAction::Exists.matches_event(&kind, &other, target));
            assert!(!WaitAction::Exists.matches_event(&kind, &[], target));
            assert!(!WaitAction::Deleted.matches_event(&kind, &matching, target));
        }

        let remove = EventKind::Remove(RemoveKind::Any);
        assert!(!WaitAction::Exists.matches_event(&remove, &matching, target));
        assert!(WaitAction::Deleted.matches_event(&remove, &matching, target));
        assert!(WaitAction::Deleted.matches_event(&remove, &mixed, target));
        assert!(!WaitAction::Deleted.matches_event(&remove, &other, target));
        assert!(!WaitAction::Deleted.matches_event(&remove, &[], target));

        for ignored in [EventKind::Any, EventKind::Other] {
            assert!(!WaitAction::Exists.matches_event(&ignored, &matching, target));
            assert!(!WaitAction::Deleted.matches_event(&ignored, &matching, target));
        }
    }

    #[test]
    fn daemon_lookup_and_shutdown_decision_tables() {
        assert_eq!(
            decide_daemon_lookup(false, Some(42)),
            DaemonLookupDecision::UseExisting(42)
        );
        assert_eq!(
            decide_daemon_lookup(true, Some(42)),
            DaemonLookupDecision::UseExisting(42)
        );
        assert_eq!(
            decide_daemon_lookup(true, None),
            DaemonLookupDecision::StartDaemon
        );
        assert_eq!(
            decide_daemon_lookup(false, None),
            DaemonLookupDecision::NotRunning
        );

        assert_eq!(
            decide_dead_server(42, None),
            DeadServerDecision::AlreadyGone
        );
        assert_eq!(
            decide_dead_server(42, Some(42)),
            DeadServerDecision::Kill(42)
        );
        assert_eq!(
            decide_dead_server(42, Some(99)),
            DeadServerDecision::WrongOwner {
                expected: 42,
                actual: 99,
            }
        );

        assert_eq!(
            decide_live_shutdown_stop(LiveShutdownStopOutcome::Sent),
            LiveShutdownStopStep::WaitForPidDeletion
        );
        assert_eq!(
            decide_live_shutdown_stop(LiveShutdownStopOutcome::Failed),
            LiveShutdownStopStep::KillDeadThenWaitForPidDeletion
        );

        assert_eq!(
            decide_live_shutdown_wait(LiveShutdownWaitOutcome::Deleted),
            LiveShutdownWaitStep::Complete
        );
        assert_eq!(
            decide_live_shutdown_wait(LiveShutdownWaitOutcome::WatcherError),
            LiveShutdownWaitStep::KillDeadServer
        );
        assert_eq!(
            decide_live_shutdown_wait(LiveShutdownWaitOutcome::TimedOut),
            LiveShutdownWaitStep::FailTimeout
        );
    }

    #[test]
    fn connect_state_transition_table() {
        let full = ConnectPolicy {
            can_start_server: true,
            can_kill_server: true,
            max_attempts: 3,
        };
        let readonly = ConnectPolicy {
            can_start_server: false,
            can_kill_server: false,
            max_attempts: 3,
        };

        assert_eq!(
            ConnectState::start(ConnectPolicy {
                max_attempts: 0,
                ..full
            }),
            (
                ConnectState::Failed(ConnectFailure::RetriesExceeded(0)),
                ConnectAction::Fail(ConnectFailure::RetriesExceeded(0)),
            )
        );
        assert_eq!(
            ConnectState::start(full),
            (
                ConnectState::LookupOwner { attempt: 0 },
                ConnectAction::LookupOwner,
            )
        );

        assert_eq!(
            ConnectState::LookupOwner { attempt: 0 }
                .step(readonly, ConnectEvent::OwnerChecked(Ok(Some(7)))),
            (
                ConnectState::ConnectSocket { attempt: 0, pid: 7 },
                ConnectAction::ConnectSocket(7),
            )
        );
        assert_eq!(
            ConnectState::LookupOwner { attempt: 0 }
                .step(full, ConnectEvent::OwnerChecked(Ok(None))),
            (
                ConnectState::SpawnDaemon { attempt: 0 },
                ConnectAction::SpawnDaemon,
            )
        );
        assert_eq!(
            ConnectState::LookupOwner { attempt: 0 }
                .step(readonly, ConnectEvent::OwnerChecked(Ok(None))),
            (
                ConnectState::Failed(ConnectFailure::NotRunning),
                ConnectAction::Fail(ConnectFailure::NotRunning),
            )
        );
        assert_eq!(
            ConnectState::LookupOwner { attempt: 0 }
                .step(full, ConnectEvent::OwnerChecked(Err(()))),
            (
                ConnectState::Failed(ConnectFailure::PidFile),
                ConnectAction::Fail(ConnectFailure::PidFile),
            )
        );

        assert_eq!(
            ConnectState::SpawnDaemon { attempt: 0 }.step(full, ConnectEvent::Spawned(Ok(12))),
            (
                ConnectState::ConnectSocket {
                    attempt: 0,
                    pid: 12,
                },
                ConnectAction::ConnectSocket(12),
            )
        );
        assert_eq!(
            ConnectState::SpawnDaemon { attempt: 0 }.step(full, ConnectEvent::Spawned(Err(()))),
            (
                ConnectState::Failed(ConnectFailure::Fork),
                ConnectAction::Fail(ConnectFailure::Fork),
            )
        );

        assert_eq!(
            ConnectState::ConnectSocket { attempt: 0, pid: 7 }
                .step(full, ConnectEvent::SocketConnected),
            (
                ConnectState::Handshake { attempt: 0, pid: 7 },
                ConnectAction::Handshake,
            )
        );
        assert_eq!(
            ConnectState::ConnectSocket { attempt: 0, pid: 7 }
                .step(full, ConnectEvent::SocketWatcherError),
            (
                ConnectState::LookupOwner { attempt: 1 },
                ConnectAction::LookupOwner,
            )
        );
        assert_eq!(
            ConnectState::ConnectSocket { attempt: 0, pid: 7 }
                .step(full, ConnectEvent::SocketTransportError),
            (
                ConnectState::LookupOwner { attempt: 1 },
                ConnectAction::SleepThenLookupOwner,
            )
        );
        assert_eq!(
            ConnectState::ConnectSocket { attempt: 2, pid: 7 }
                .step(full, ConnectEvent::SocketTransportError),
            (
                ConnectState::Failed(ConnectFailure::RetriesExceeded(3)),
                ConnectAction::Fail(ConnectFailure::RetriesExceeded(3)),
            )
        );
        assert_eq!(
            ConnectState::ConnectSocket { attempt: 0, pid: 7 }
                .step(full, ConnectEvent::SocketTimedOut),
            (
                ConnectState::Failed(ConnectFailure::Timeout),
                ConnectAction::Fail(ConnectFailure::Timeout),
            )
        );
        assert_eq!(
            ConnectState::ConnectSocket { attempt: 0, pid: 7 }
                .step(full, ConnectEvent::SocketFatal),
            (
                ConnectState::Failed(ConnectFailure::SocketFatal),
                ConnectAction::Fail(ConnectFailure::SocketFatal),
            )
        );

        assert_eq!(
            ConnectState::Handshake { attempt: 0, pid: 7 }.step(full, ConnectEvent::HandshakeOk),
            (ConnectState::Connected, ConnectAction::Connected)
        );
        assert_eq!(
            ConnectState::Handshake { attempt: 0, pid: 7 }
                .step(full, ConnectEvent::HandshakeVersionMismatch),
            (
                ConnectState::StopLiveServer { attempt: 0, pid: 7 },
                ConnectAction::StopLiveServer,
            )
        );
        assert_eq!(
            ConnectState::Handshake { attempt: 0, pid: 7 }
                .step(readonly, ConnectEvent::HandshakeVersionMismatch),
            (
                ConnectState::Failed(ConnectFailure::Handshake),
                ConnectAction::Fail(ConnectFailure::Handshake),
            )
        );
        assert_eq!(
            ConnectState::Handshake { attempt: 0, pid: 7 }
                .step(readonly, ConnectEvent::HandshakeUnavailable),
            (
                ConnectState::KillDeadServer { attempt: 0, pid: 7 },
                ConnectAction::CheckOwnerForKill(7),
            )
        );
        assert_eq!(
            ConnectState::Handshake { attempt: 0, pid: 7 }.step(full, ConnectEvent::HandshakeFatal),
            (
                ConnectState::Failed(ConnectFailure::Handshake),
                ConnectAction::Fail(ConnectFailure::Handshake),
            )
        );

        assert_eq!(
            ConnectState::StopLiveServer { attempt: 0, pid: 7 }
                .step(full, ConnectEvent::LiveStop(LiveShutdownStopOutcome::Sent)),
            (
                ConnectState::WaitForPidDeleted { attempt: 0, pid: 7 },
                ConnectAction::WaitForPidDeleted,
            )
        );
        assert_eq!(
            ConnectState::StopLiveServer { attempt: 0, pid: 7 }.step(
                full,
                ConnectEvent::LiveStop(LiveShutdownStopOutcome::Failed)
            ),
            (
                ConnectState::KillBeforeShutdownWait { attempt: 0, pid: 7 },
                ConnectAction::CheckOwnerForKill(7),
            )
        );
        assert_eq!(
            ConnectState::KillBeforeShutdownWait { attempt: 0, pid: 7 }
                .step(full, ConnectEvent::KillOwnerChecked(Ok(Some(7)))),
            (
                ConnectState::WaitForPidDeleted { attempt: 0, pid: 7 },
                ConnectAction::KillProcessThenWaitForPidDeleted(7),
            )
        );
        assert_eq!(
            ConnectState::KillBeforeShutdownWait { attempt: 0, pid: 7 }
                .step(full, ConnectEvent::KillOwnerChecked(Ok(None))),
            (
                ConnectState::WaitForPidDeleted { attempt: 0, pid: 7 },
                ConnectAction::WaitForPidDeleted,
            )
        );
        assert_eq!(
            ConnectState::KillBeforeShutdownWait { attempt: 0, pid: 7 }
                .step(full, ConnectEvent::KillOwnerChecked(Ok(Some(99)))),
            (
                ConnectState::Failed(ConnectFailure::WrongPidProcess {
                    expected: 7,
                    actual: 99,
                }),
                ConnectAction::Fail(ConnectFailure::WrongPidProcess {
                    expected: 7,
                    actual: 99,
                }),
            )
        );
        assert_eq!(
            ConnectState::WaitForPidDeleted { attempt: 0, pid: 7 }.step(
                full,
                ConnectEvent::PidDeleteWait(LiveShutdownWaitOutcome::Deleted)
            ),
            (
                ConnectState::LookupOwner { attempt: 1 },
                ConnectAction::LookupOwner,
            )
        );
        assert_eq!(
            ConnectState::WaitForPidDeleted { attempt: 0, pid: 7 }.step(
                full,
                ConnectEvent::PidDeleteWait(LiveShutdownWaitOutcome::WatcherError),
            ),
            (
                ConnectState::KillDeadServer { attempt: 0, pid: 7 },
                ConnectAction::CheckOwnerForKill(7),
            )
        );
        assert_eq!(
            ConnectState::WaitForPidDeleted { attempt: 0, pid: 7 }.step(
                full,
                ConnectEvent::PidDeleteWait(LiveShutdownWaitOutcome::TimedOut)
            ),
            (
                ConnectState::Failed(ConnectFailure::Timeout),
                ConnectAction::Fail(ConnectFailure::Timeout),
            )
        );

        assert_eq!(
            ConnectState::KillDeadServer { attempt: 0, pid: 7 }
                .step(full, ConnectEvent::KillOwnerChecked(Ok(Some(7)))),
            (
                ConnectState::LookupOwner { attempt: 1 },
                ConnectAction::KillProcessThenLookupOwner(7),
            )
        );
        assert_eq!(
            ConnectState::KillDeadServer { attempt: 2, pid: 7 }
                .step(full, ConnectEvent::KillOwnerChecked(Ok(Some(7)))),
            (
                ConnectState::Failed(ConnectFailure::RetriesExceeded(3)),
                ConnectAction::KillProcessThenFailRetriesExceeded {
                    pid: 7,
                    max_attempts: 3,
                },
            )
        );
        assert_eq!(
            ConnectState::KillDeadServer { attempt: 0, pid: 7 }
                .step(full, ConnectEvent::KillOwnerChecked(Ok(None))),
            (
                ConnectState::LookupOwner { attempt: 1 },
                ConnectAction::LookupOwner,
            )
        );
        assert_eq!(
            ConnectState::KillDeadServer { attempt: 0, pid: 7 }
                .step(full, ConnectEvent::KillOwnerChecked(Ok(Some(88)))),
            (
                ConnectState::Failed(ConnectFailure::WrongPidProcess {
                    expected: 7,
                    actual: 88,
                }),
                ConnectAction::Fail(ConnectFailure::WrongPidProcess {
                    expected: 7,
                    actual: 88,
                }),
            )
        );
    }

    #[derive(Debug, Clone, Copy)]
    struct AttemptScript {
        owner: Result<Option<u32>, ()>,
        spawn: Result<u32, ()>,
        socket: u8,
        handshake: u8,
        live_stop_ok: bool,
        kill_owner_before_wait: Result<Option<u32>, ()>,
        pid_delete_wait: u8,
        kill_owner_dead: Result<Option<u32>, ()>,
    }

    fn owner_strategy() -> impl Strategy<Value = Result<Option<u32>, ()>> {
        prop_oneof![
            3 => Just(Ok(None)),
            4 => prop_oneof![Just(10u32), Just(20u32), Just(30u32)].prop_map(|pid| Ok(Some(pid))),
            1 => Just(Err(())),
        ]
    }

    fn attempt_script_strategy() -> impl Strategy<Value = AttemptScript> {
        (
            owner_strategy(),
            prop_oneof![
                3 => prop_oneof![Just(10u32), Just(20u32)].prop_map(Ok),
                1 => Just(Err(())),
            ],
            0u8..5,
            0u8..4,
            any::<bool>(),
            owner_strategy(),
            0u8..3,
            owner_strategy(),
        )
            .prop_map(
                |(
                    owner,
                    spawn,
                    socket,
                    handshake,
                    live_stop_ok,
                    kill_owner_before_wait,
                    pid_delete_wait,
                    kill_owner_dead,
                )| AttemptScript {
                    owner,
                    spawn,
                    socket,
                    handshake,
                    live_stop_ok,
                    kill_owner_before_wait,
                    pid_delete_wait,
                    kill_owner_dead,
                },
            )
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(256))]

        #[test]
        fn reconnect_histories_enforce_policy_and_retry_bounds(
            can_start_server in any::<bool>(),
            can_kill_server in any::<bool>(),
            max_attempts in 0usize..=6,
            scripts in proptest::collection::vec(attempt_script_strategy(), 1..=8),
        ) {
            let policy = ConnectPolicy {
                can_start_server,
                can_kill_server,
                max_attempts,
            };
            let (mut state, mut action) = ConnectState::start(policy);
            let mut lookups = 0usize;
            let mut steps = 0usize;
            let mut expected_pid: Option<u32> = None;

            loop {
                steps += 1;
                prop_assert!(steps <= max_attempts * 10 + 4, "reconnect must terminate in bounded steps");

                let script = scripts[lookups.saturating_sub(1) % scripts.len()];
                let event = match action {
                    ConnectAction::LookupOwner | ConnectAction::SleepThenLookupOwner => {
                        lookups += 1;
                        prop_assert!(lookups <= max_attempts);
                        expected_pid = None;
                        let s = scripts[(lookups - 1) % scripts.len()];
                        ConnectEvent::OwnerChecked(s.owner)
                    }
                    ConnectAction::KillProcessThenLookupOwner(pid) => {
                        prop_assert_eq!(Some(pid), expected_pid);
                        lookups += 1;
                        prop_assert!(lookups <= max_attempts);
                        expected_pid = None;
                        let s = scripts[(lookups - 1) % scripts.len()];
                        ConnectEvent::OwnerChecked(s.owner)
                    }
                    ConnectAction::KillProcessThenFailRetriesExceeded { pid, max_attempts: m } => {
                        prop_assert_eq!(Some(pid), expected_pid);
                        prop_assert_eq!(m, max_attempts);
                        prop_assert_eq!(lookups, max_attempts);
                        break;
                    }
                    ConnectAction::SpawnDaemon => {
                        prop_assert!(can_start_server, "must never spawn when can_start_server is false");
                        ConnectEvent::Spawned(script.spawn)
                    }
                    ConnectAction::ConnectSocket(pid) => {
                        expected_pid = Some(pid);
                        match script.socket {
                            0 | 1 => ConnectEvent::SocketConnected,
                            2 => ConnectEvent::SocketWatcherError,
                            3 => ConnectEvent::SocketTransportError,
                            4 => ConnectEvent::SocketTimedOut,
                            _ => ConnectEvent::SocketFatal,
                        }
                    }
                    ConnectAction::Handshake => match script.handshake {
                        0 => ConnectEvent::HandshakeOk,
                        1 => ConnectEvent::HandshakeVersionMismatch,
                        2 => ConnectEvent::HandshakeUnavailable,
                        _ => ConnectEvent::HandshakeFatal,
                    },
                    ConnectAction::StopLiveServer => {
                        prop_assert!(can_kill_server, "must never stop mismatched daemon when can_kill_server is false");
                        let outcome = if script.live_stop_ok {
                            LiveShutdownStopOutcome::Sent
                        } else {
                            LiveShutdownStopOutcome::Failed
                        };
                        ConnectEvent::LiveStop(outcome)
                    }
                    ConnectAction::CheckOwnerForKill(pid) => {
                        prop_assert_eq!(Some(pid), expected_pid);
                        let owner = match state {
                            ConnectState::KillBeforeShutdownWait { .. } => {
                                script.kill_owner_before_wait
                            }
                            _ => script.kill_owner_dead,
                        };
                        ConnectEvent::KillOwnerChecked(owner)
                    }
                    ConnectAction::KillProcessThenWaitForPidDeleted(pid) => {
                        prop_assert_eq!(Some(pid), expected_pid);
                        let outcome = match script.pid_delete_wait {
                            0 => LiveShutdownWaitOutcome::Deleted,
                            1 => LiveShutdownWaitOutcome::WatcherError,
                            _ => LiveShutdownWaitOutcome::TimedOut,
                        };
                        ConnectEvent::PidDeleteWait(outcome)
                    }
                    ConnectAction::WaitForPidDeleted => {
                        let outcome = match script.pid_delete_wait {
                            0 => LiveShutdownWaitOutcome::Deleted,
                            1 => LiveShutdownWaitOutcome::WatcherError,
                            _ => LiveShutdownWaitOutcome::TimedOut,
                        };
                        ConnectEvent::PidDeleteWait(outcome)
                    }
                    ConnectAction::Connected => {
                        prop_assert!(lookups >= 1 && lookups <= max_attempts);
                        break;
                    }
                    ConnectAction::Fail(failure) => {
                        if let ConnectFailure::RetriesExceeded(m) = failure {
                            prop_assert_eq!(m, max_attempts);
                            prop_assert_eq!(lookups, max_attempts);
                        }
                        if matches!(failure, ConnectFailure::NotRunning) {
                            prop_assert!(!can_start_server);
                        }
                        if let ConnectFailure::WrongPidProcess { expected, actual } = failure {
                            prop_assert_ne!(expected, actual);
                            prop_assert_eq!(Some(expected), expected_pid);
                        }
                        break;
                    }
                };

                (state, action) = state.step(policy, event);
            }
        }
    }

    #[tokio::test]
    async fn wait_for_file_observes_create_and_delete() {
        let tmp_dir = tempfile::tempdir().unwrap();
        let target = AbsoluteSystemPathBuf::try_from(tmp_dir.path())
            .unwrap()
            .join_component("marker.sock");

        timeout(
            Duration::from_secs(2),
            wait_for_file(&target, WaitAction::Deleted),
        )
        .await
        .expect("already-deleted file should resolve immediately")
        .unwrap();

        let mut wait_exists = std::pin::pin!(wait_for_file(&target, WaitAction::Exists));
        assert!(
            futures::poll!(&mut wait_exists).is_pending(),
            "wait_for_file(Exists) must wait for a watcher notification before creation"
        );
        target.create_with_contents("ready").unwrap();
        timeout(Duration::from_secs(2), wait_exists)
            .await
            .expect("wait_for_file(Exists) must observe creation")
            .unwrap();

        timeout(
            Duration::from_secs(2),
            wait_for_file(&target, WaitAction::Exists),
        )
        .await
        .expect("existing file should resolve immediately")
        .unwrap();

        let mut wait_deleted = std::pin::pin!(wait_for_file(&target, WaitAction::Deleted));
        assert!(
            futures::poll!(&mut wait_deleted).is_pending(),
            "wait_for_file(Deleted) must wait for a watcher notification before removal"
        );
        target.remove_file().unwrap();
        timeout(Duration::from_secs(2), wait_deleted)
            .await
            .expect("wait_for_file(Deleted) must observe removal")
            .unwrap();
    }

    #[tokio::test]
    async fn handles_invalid_pid() {
        let tmp_dir = tempfile::tempdir().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(tmp_dir.path()).unwrap();

        let connector = DaemonConnector::new(false, false, &repo_root, None).unwrap();
        connector.paths.pid_file.ensure_dir().unwrap();
        connector
            .paths
            .pid_file
            .create_with_contents("not a pid")
            .unwrap();

        assert_matches!(
            connector.connect().await,
            Err(DaemonConnectorError::PidFile(PidFileError::Invalid { .. }))
        );
    }

    #[tokio::test]
    async fn handles_missing_server_connect() {
        let tmp_dir = tempfile::tempdir().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(tmp_dir.path()).unwrap();
        let connector = DaemonConnector::new(false, false, &repo_root, None).unwrap();

        assert_matches!(
            connector.connect().await,
            Err(DaemonConnectorError::NotRunning)
        );
    }

    #[tokio::test]
    async fn connect_clears_stale_pid_and_returns_not_running() {
        let tmp_dir = tempfile::tempdir().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(tmp_dir.path()).unwrap();
        let connector = DaemonConnector::new(false, false, &repo_root, None).unwrap();

        connector.paths.pid_file.ensure_dir().unwrap();
        connector
            .paths
            .pid_file
            .create_with_contents(i32::MAX.to_string())
            .unwrap();

        let pid_file = connector.paths.pid_file.clone();
        assert_matches!(
            connector.connect().await,
            Err(DaemonConnectorError::NotRunning)
        );
        assert!(
            !pid_file.exists(),
            "stale pid file must be cleared during owner lookup"
        );
    }

    #[test]
    fn daemon_command_uses_repo_root_as_current_dir() {
        let tmp_dir = tempfile::tempdir().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(tmp_dir.path()).unwrap();
        let mut command = DaemonConnector::daemon_command("turbo", &repo_root, &None);
        let command = command.as_std_mut();

        assert_eq!(command.get_current_dir(), Some(repo_root.as_std_path()));
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            vec![OsStr::new("--skip-infer"), OsStr::new("daemon")]
        );
    }

    #[test]
    fn daemon_command_passes_custom_turbo_json_path() {
        let tmp_dir = tempfile::tempdir().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(tmp_dir.path()).unwrap();
        let custom_turbo_json_path = Some(repo_root.join_component("custom-turbo.json"));
        let mut command =
            DaemonConnector::daemon_command("turbo", &repo_root, &custom_turbo_json_path);
        let command = command.as_std_mut();

        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            vec![
                OsStr::new("--skip-infer"),
                OsStr::new("daemon"),
                OsStr::new("--turbo-json-path"),
                OsStr::new(custom_turbo_json_path.as_ref().unwrap().as_str()),
            ]
        );
    }

    #[tokio::test]
    async fn os_kill_process_terminates_child() {
        let mut proc = tokio::process::Command::new(NODE_EXE)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .arg("-e")
            .arg("setInterval(() => {}, 1000)")
            .kill_on_drop(true)
            .spawn()
            .unwrap();

        let pid = proc.id().unwrap();
        kill_process(pid);

        let status = timeout(Duration::from_secs(5), proc.wait())
            .await
            .expect("killed child process should exit")
            .unwrap();
        assert!(!status.success(), "killed process must not exit cleanly");
    }

    struct DummyServer {
        shutdown: Mutex<Option<Sender<bool>>>,
    }

    #[tonic::async_trait]
    impl proto::turbod_server::Turbod for DummyServer {
        async fn shutdown(
            &self,
            req: tonic::Request<proto::ShutdownRequest>,
        ) -> tonic::Result<tonic::Response<proto::ShutdownResponse>> {
            info!("shutdown request: {:?}", req);
            self.shutdown
                .lock()
                .await
                .take()
                .unwrap()
                .send(true)
                .unwrap();
            Ok(tonic::Response::new(proto::ShutdownResponse {}))
        }

        async fn hello(
            &self,
            request: tonic::Request<proto::HelloRequest>,
        ) -> tonic::Result<tonic::Response<proto::HelloResponse>> {
            let client_version = request.into_inner().version;
            Err(tonic::Status::failed_precondition(format!(
                "version mismatch. Client {} Server test-version",
                client_version
            )))
        }

        async fn status(
            &self,
            _req: tonic::Request<proto::StatusRequest>,
        ) -> tonic::Result<tonic::Response<proto::StatusResponse>> {
            unimplemented!()
        }

        async fn discover_packages_blocking(
            &self,
            _req: tonic::Request<proto::DiscoverPackagesRequest>,
        ) -> Result<tonic::Response<proto::DiscoverPackagesResponse>, tonic::Status> {
            unimplemented!()
        }
    }

    #[tokio::test]
    async fn connect_handles_version_mismatch_according_to_kill_policy() {
        let tmp_dir = tempfile::tempdir().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(tmp_dir.path()).unwrap();
        let paths = Paths::from_repo_root(&repo_root).unwrap();

        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
        let running = Arc::new(AtomicBool::new(true));
        let (pid_lock, stream) = listen_socket(&paths.pid_file, &paths.sock_file, running.clone())
            .await
            .unwrap();

        let service = ServiceBuilder::new().layer(DefaultTimeoutLayer).service(
            proto::turbod_server::TurbodServer::new(DummyServer {
                shutdown: Mutex::new(Some(shutdown_tx)),
            }),
        );

        let server_handle = tokio::spawn({
            let running = running.clone();
            async move {
                let _pid_lock = pid_lock;
                let _ = tonic::transport::Server::builder()
                    .add_service(service)
                    .serve_with_incoming_shutdown(stream, async {
                        let _ = shutdown_rx.await;
                    })
                    .await;
                running.store(false, Ordering::SeqCst);
            }
        });

        let readonly = DaemonConnector::new(false, false, &repo_root, None).unwrap();
        let err = readonly.connect().await.unwrap_err();
        assert_matches!(
            err,
            DaemonConnectorError::Handshake(inner) if matches!(*inner, DaemonError::VersionMismatch(_))
        );
        assert!(paths.pid_file.exists(), "server must remain running");

        let killer = DaemonConnector::new(false, true, &repo_root, None).unwrap();
        assert_matches!(
            killer.connect().await,
            Err(DaemonConnectorError::NotRunning)
        );

        timeout(Duration::from_secs(5), server_handle)
            .await
            .expect("mismatched server should shut down")
            .unwrap();
        assert!(
            !paths.pid_file.exists(),
            "pid file must be removed when server exits"
        );
    }

    #[test]
    fn daemon_command_exports_resolved_config_dirs() {
        let tmp_dir = tempfile::tempdir().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(tmp_dir.path()).unwrap();
        let config_dirs = turborepo_dirs::ConfigDirs::from_overrides(
            Some("/repo/packages/app/config".to_owned()),
            Some("/repo/packages/app/vercel".to_owned()),
        );
        let command = DaemonConnector::daemon_command_with_config_dirs(
            "turbo",
            &repo_root,
            &None,
            Some(&config_dirs),
        );
        let envs: Vec<_> = command.as_std().get_envs().collect();
        assert!(envs.contains(&(
            OsStr::new("TURBO_CONFIG_DIR_PATH"),
            Some(OsStr::new("/repo/packages/app/config"))
        )));
        assert!(envs.contains(&(
            OsStr::new("VERCEL_CONFIG_DIR_PATH"),
            Some(OsStr::new("/repo/packages/app/vercel"))
        )));
    }
}
