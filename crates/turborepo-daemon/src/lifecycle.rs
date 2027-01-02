use std::{future::Future, path::PathBuf, time::Duration};

use pidlock::PidlockError::AlreadyOwned;
use serde::Serialize;
use tracing::{trace, warn};
use turbopath::{AbsoluteSystemPath, AbsoluteSystemPathBuf};
use which::which;

use crate::{
    CloseReason, DaemonConnector, DaemonConnectorError, DaemonError, PackageChangesWatcher,
    PackageChangesWatcherArgs, Paths, TurboGrpcService, connector::ConnectPolicy,
    endpoint::SocketOpenError,
};

#[derive(Clone, Copy, Debug)]
pub enum DaemonLifecycleCommand {
    Restart,
    Start,
    Status,
    Stop,
}

#[derive(Debug)]
pub enum DaemonLifecycleOutput {
    Restarted,
    Running,
    Status(Option<DaemonStatus>),
    Stopped,
}

#[derive(Debug, Serialize)]
pub struct DaemonStatus {
    pub uptime_ms: u64,
    pub log_file: String,
    pub pid_file: AbsoluteSystemPathBuf,
    pub sock_file: AbsoluteSystemPathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LifecycleConnectOutcome {
    Connected,
    NotRunning,
    OtherError,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LifecycleConnectDecision {
    ReturnRunning,
    QueryStatus,
    ReturnStatusNone,
    StopClient,
    ReturnStopped,
    RestartClient,
    FallbackCleanAndStart,
    PropagateError,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RestartRecoveryDecision {
    ReturnRestarted,
    FallbackCleanAndStart,
}

fn command_policy(command: DaemonLifecycleCommand) -> ConnectPolicy {
    let (can_start_server, can_kill_server) = match command {
        DaemonLifecycleCommand::Status => (false, false),
        DaemonLifecycleCommand::Stop => (false, true),
        DaemonLifecycleCommand::Restart | DaemonLifecycleCommand::Start => (true, true),
    };
    ConnectPolicy {
        can_start_server,
        can_kill_server,
        max_attempts: DaemonConnector::CONNECT_RETRY_MAX,
    }
}

fn decide_lifecycle_connect(
    command: DaemonLifecycleCommand,
    outcome: LifecycleConnectOutcome,
) -> LifecycleConnectDecision {
    match (command, outcome) {
        (DaemonLifecycleCommand::Start, LifecycleConnectOutcome::Connected) => {
            LifecycleConnectDecision::ReturnRunning
        }
        (
            DaemonLifecycleCommand::Start,
            LifecycleConnectOutcome::NotRunning | LifecycleConnectOutcome::OtherError,
        ) => LifecycleConnectDecision::PropagateError,
        (DaemonLifecycleCommand::Status, LifecycleConnectOutcome::Connected) => {
            LifecycleConnectDecision::QueryStatus
        }
        (DaemonLifecycleCommand::Status, LifecycleConnectOutcome::NotRunning) => {
            LifecycleConnectDecision::ReturnStatusNone
        }
        (DaemonLifecycleCommand::Status, LifecycleConnectOutcome::OtherError) => {
            LifecycleConnectDecision::PropagateError
        }
        (DaemonLifecycleCommand::Stop, LifecycleConnectOutcome::Connected) => {
            LifecycleConnectDecision::StopClient
        }
        (DaemonLifecycleCommand::Stop, LifecycleConnectOutcome::NotRunning) => {
            LifecycleConnectDecision::ReturnStopped
        }
        (DaemonLifecycleCommand::Stop, LifecycleConnectOutcome::OtherError) => {
            LifecycleConnectDecision::PropagateError
        }
        (DaemonLifecycleCommand::Restart, LifecycleConnectOutcome::Connected) => {
            LifecycleConnectDecision::RestartClient
        }
        (
            DaemonLifecycleCommand::Restart,
            LifecycleConnectOutcome::NotRunning | LifecycleConnectOutcome::OtherError,
        ) => LifecycleConnectDecision::FallbackCleanAndStart,
    }
}

fn decide_restart_result(restarted_ok: bool) -> RestartRecoveryDecision {
    if restarted_ok {
        RestartRecoveryDecision::ReturnRestarted
    } else {
        RestartRecoveryDecision::FallbackCleanAndStart
    }
}

#[allow(clippy::result_large_err)]
fn classify_close_reason(reason: CloseReason) -> Result<(), DaemonError> {
    match reason {
        CloseReason::SocketOpenError(SocketOpenError::LockError(AlreadyOwned)) => {
            warn!("daemon already running");
            Ok(())
        }
        CloseReason::SocketOpenError(error) => Err(error.into()),
        CloseReason::WatcherSetupError(error) => Err(error.into()),
        CloseReason::Interrupt
        | CloseReason::ServerClosed
        | CloseReason::WatcherClosed
        | CloseReason::Timeout
        | CloseReason::Shutdown => {
            trace!(?reason, "shutting down daemon");
            Ok(())
        }
    }
}

#[allow(clippy::result_large_err)]
pub async fn run_lifecycle_command(
    command: DaemonLifecycleCommand,
    repo_root: &AbsoluteSystemPath,
    custom_turbo_json_path: Option<AbsoluteSystemPathBuf>,
) -> Result<DaemonLifecycleOutput, DaemonError> {
    let policy = command_policy(command);
    let connector = DaemonConnector::new(
        policy.can_start_server,
        policy.can_kill_server,
        repo_root,
        custom_turbo_json_path,
    )?;

    let connect_result = connector.clone().connect().await;
    let outcome = match &connect_result {
        Ok(_) => LifecycleConnectOutcome::Connected,
        Err(DaemonConnectorError::NotRunning) => LifecycleConnectOutcome::NotRunning,
        Err(_) => LifecycleConnectOutcome::OtherError,
    };

    match decide_lifecycle_connect(command, outcome) {
        LifecycleConnectDecision::ReturnRunning => Ok(DaemonLifecycleOutput::Running),
        LifecycleConnectDecision::QueryStatus => {
            let mut client = connect_result?;
            let status = client.status().await?;
            let paths = client.paths();
            Ok(DaemonLifecycleOutput::Status(Some(DaemonStatus {
                uptime_ms: status.uptime_msec,
                log_file: daemon_log_filename(&status.log_file),
                pid_file: paths.pid_file.clone(),
                sock_file: paths.sock_file.clone(),
            })))
        }
        LifecycleConnectDecision::ReturnStatusNone => Ok(DaemonLifecycleOutput::Status(None)),
        LifecycleConnectDecision::StopClient => {
            let client = connect_result?;
            client.stop().await?;
            Ok(DaemonLifecycleOutput::Stopped)
        }
        LifecycleConnectDecision::ReturnStopped => Ok(DaemonLifecycleOutput::Stopped),
        LifecycleConnectDecision::RestartClient => {
            let client = connect_result?;
            let restart_result = client.restart().await;
            if let Err(ref error) = restart_result {
                tracing::debug!(
                    ?error,
                    "failed to restart the daemon; falling back to clean"
                );
            }
            match decide_restart_result(restart_result.is_ok()) {
                RestartRecoveryDecision::ReturnRestarted => Ok(DaemonLifecycleOutput::Restarted),
                RestartRecoveryDecision::FallbackCleanAndStart => {
                    clean_daemon_files(&connector.paths.pid_file, &connector.paths.sock_file)?;
                    let _ = connector.connect().await?;
                    Ok(DaemonLifecycleOutput::Restarted)
                }
            }
        }
        LifecycleConnectDecision::FallbackCleanAndStart => {
            if let Err(error) = connect_result {
                tracing::debug!(
                    ?error,
                    "failed to restart the daemon; falling back to clean"
                );
            }
            clean_daemon_files(&connector.paths.pid_file, &connector.paths.sock_file)?;
            let _ = connector.connect().await?;
            Ok(DaemonLifecycleOutput::Restarted)
        }
        LifecycleConnectDecision::PropagateError => {
            let _ = connect_result?;
            Ok(DaemonLifecycleOutput::Running)
        }
    }
}

#[allow(clippy::result_large_err)]
pub fn clean_daemon_files(
    pid_file: &AbsoluteSystemPath,
    sock_file: &AbsoluteSystemPath,
) -> Result<(), DaemonError> {
    let mut success = true;
    trace!("cleaning up daemon files");
    if pid_file.exists()
        && let Err(error) = pid_file.remove_file()
    {
        turborepo_stdio::stdoutln!("Failed to remove pid file: {error}");
        turborepo_stdio::stdoutln!("Please remove manually: {pid_file}");
        success = false;
    }
    if sock_file.exists()
        && let Err(error) = sock_file.remove_file()
    {
        turborepo_stdio::stdoutln!("Failed to remove socket file: {error}");
        turborepo_stdio::stdoutln!("Please remove manually: {sock_file}");
        success = false;
    }

    if success {
        Ok(())
    } else {
        Err(DaemonError::CleanFailed)
    }
}

#[allow(clippy::result_large_err)]
pub async fn clean_daemon(
    repo_root: &AbsoluteSystemPath,
    custom_turbo_json_path: Option<AbsoluteSystemPathBuf>,
    clean_logs: bool,
) -> Result<(), DaemonError> {
    let connector = DaemonConnector::new(false, true, repo_root, custom_turbo_json_path)?;
    let paths = connector.paths.clone();
    match connector.connect().await {
        Ok(client) => {
            if let Err(error) = client.stop().await {
                trace!(?error, "unable to stop daemon before cleaning");
            }
        }
        Err(error) => trace!(?error, "unable to connect to daemon before cleaning"),
    }

    clean_daemon_files(&paths.pid_file, &paths.sock_file)?;
    if clean_logs {
        clean_daemon_logs(&paths.log_folder)?;
    }
    Ok(())
}

#[allow(clippy::result_large_err)]
pub async fn follow_daemon_logs(
    repo_root: &AbsoluteSystemPath,
    custom_turbo_json_path: Option<AbsoluteSystemPathBuf>,
) -> Result<(), DaemonError> {
    let connector = DaemonConnector::new(false, false, repo_root, custom_turbo_json_path)?;
    let log_file = match get_log_file_from_daemon(connector).await {
        Ok(log_file) => log_file,
        Err(_) => {
            warn!("couldn't connect to daemon, looking for old log files");
            latest_log_file_from_dir(&repo_root.join_components(&[".turbo", "daemon"]))?
        }
    };
    let tail = which("tail").map_err(|_| DaemonError::TailNotInstalled)?;

    if let Err(error) = std::process::Command::new(tail)
        .arg("-f")
        .arg(log_file)
        .status()
    {
        tracing::error!(%error, "failed to execute tail");
    }
    Ok(())
}

#[allow(clippy::result_large_err)]
pub async fn serve<W, F, S>(
    repo_root: AbsoluteSystemPathBuf,
    timeout: Duration,
    external_shutdown: S,
    custom_turbo_json_path: Option<AbsoluteSystemPathBuf>,
    allow_no_package_manager: bool,
    package_changes_watcher_factory: F,
) -> Result<(), DaemonError>
where
    W: PackageChangesWatcher + 'static,
    F: Fn(PackageChangesWatcherArgs) -> W + Send + Sync + 'static,
    S: Future<Output = CloseReason>,
{
    let paths = Paths::from_repo_root(&repo_root)?;
    let server = TurboGrpcService::new(
        repo_root,
        paths,
        timeout,
        external_shutdown,
        custom_turbo_json_path,
        allow_no_package_manager,
        package_changes_watcher_factory,
    );

    let reason = server.serve().await?;
    classify_close_reason(reason)
}

pub fn daemon_log_filename(base_filename: &str) -> String {
    let seconds = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs());
    let (year, month, day) = utc_date(seconds);
    format!("{base_filename}.{year:04}-{month:02}-{day:02}")
}

fn utc_date(seconds: u64) -> (u64, u64, u64) {
    let days = seconds / 86_400;
    let z = days + 719_468;
    let era = z / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + u64::from(month <= 2);
    (year, month, day)
}

#[allow(clippy::result_large_err)]
async fn get_log_file_from_daemon(connector: DaemonConnector) -> Result<PathBuf, DaemonError> {
    let mut client = connector.connect().await?;
    let status = client.status().await?;
    Ok(PathBuf::from(daemon_log_filename(&status.log_file)))
}

#[allow(clippy::result_large_err)]
fn latest_log_file_from_dir(log_folder: &AbsoluteSystemPath) -> Result<PathBuf, DaemonError> {
    let Ok(dir) = std::fs::read_dir(log_folder) else {
        return Err(DaemonError::LogFileNotFound);
    };

    let (latest_file, _) = dir
        .flatten()
        .filter_map(|entry| {
            let modified_time = entry.metadata().ok()?.modified().ok()?;
            Some((entry, modified_time))
        })
        .max_by(|(_, first), (_, second)| first.cmp(second))
        .ok_or(DaemonError::LogFileNotFound)?;

    Ok(latest_file.path())
}

#[allow(clippy::result_large_err)]
fn clean_daemon_logs(log_folder: &AbsoluteSystemPath) -> Result<(), DaemonError> {
    trace!("cleaning up daemon logs");
    log_folder.remove_dir_all().map_err(|error| {
        turborepo_stdio::stdoutln!("Failed to remove log files: {error}");
        turborepo_stdio::stdoutln!("Please remove manually: {log_folder}");
        DaemonError::CleanFailed
    })
}

#[cfg(test)]
mod tests {
    use std::assert_matches;

    use pidlock::PidlockError;
    use proptest::prelude::*;
    use turborepo_filewatch::WatchError;

    use super::{
        DaemonLifecycleCommand, LifecycleConnectDecision, LifecycleConnectOutcome,
        RestartRecoveryDecision, classify_close_reason, command_policy, decide_lifecycle_connect,
        decide_restart_result,
    };
    use crate::{
        CloseReason, DaemonConnector, DaemonError,
        connector::{
            ConnectAction, ConnectEvent, ConnectFailure, ConnectState, LiveShutdownStopOutcome,
            LiveShutdownWaitOutcome,
        },
        endpoint::SocketOpenError,
    };

    #[test]
    fn lifecycle_policy_connect_and_close_reason_tables() {
        let status_policy = command_policy(DaemonLifecycleCommand::Status);
        assert!(!status_policy.can_start_server);
        assert!(!status_policy.can_kill_server);
        assert_eq!(
            status_policy.max_attempts,
            DaemonConnector::CONNECT_RETRY_MAX
        );

        let stop_policy = command_policy(DaemonLifecycleCommand::Stop);
        assert!(!stop_policy.can_start_server);
        assert!(stop_policy.can_kill_server);
        assert_eq!(stop_policy.max_attempts, DaemonConnector::CONNECT_RETRY_MAX);

        for cmd in [
            DaemonLifecycleCommand::Start,
            DaemonLifecycleCommand::Restart,
        ] {
            let policy = command_policy(cmd);
            assert!(policy.can_start_server);
            assert!(policy.can_kill_server);
            assert_eq!(policy.max_attempts, DaemonConnector::CONNECT_RETRY_MAX);
        }

        assert_eq!(
            decide_lifecycle_connect(
                DaemonLifecycleCommand::Start,
                LifecycleConnectOutcome::Connected
            ),
            LifecycleConnectDecision::ReturnRunning
        );
        assert_eq!(
            decide_lifecycle_connect(
                DaemonLifecycleCommand::Start,
                LifecycleConnectOutcome::NotRunning
            ),
            LifecycleConnectDecision::PropagateError
        );
        assert_eq!(
            decide_lifecycle_connect(
                DaemonLifecycleCommand::Start,
                LifecycleConnectOutcome::OtherError
            ),
            LifecycleConnectDecision::PropagateError
        );

        assert_eq!(
            decide_lifecycle_connect(
                DaemonLifecycleCommand::Status,
                LifecycleConnectOutcome::Connected
            ),
            LifecycleConnectDecision::QueryStatus
        );
        assert_eq!(
            decide_lifecycle_connect(
                DaemonLifecycleCommand::Status,
                LifecycleConnectOutcome::NotRunning
            ),
            LifecycleConnectDecision::ReturnStatusNone
        );
        assert_eq!(
            decide_lifecycle_connect(
                DaemonLifecycleCommand::Status,
                LifecycleConnectOutcome::OtherError
            ),
            LifecycleConnectDecision::PropagateError
        );

        assert_eq!(
            decide_lifecycle_connect(
                DaemonLifecycleCommand::Stop,
                LifecycleConnectOutcome::Connected
            ),
            LifecycleConnectDecision::StopClient
        );
        assert_eq!(
            decide_lifecycle_connect(
                DaemonLifecycleCommand::Stop,
                LifecycleConnectOutcome::NotRunning
            ),
            LifecycleConnectDecision::ReturnStopped
        );
        assert_eq!(
            decide_lifecycle_connect(
                DaemonLifecycleCommand::Stop,
                LifecycleConnectOutcome::OtherError
            ),
            LifecycleConnectDecision::PropagateError
        );

        assert_eq!(
            decide_lifecycle_connect(
                DaemonLifecycleCommand::Restart,
                LifecycleConnectOutcome::Connected
            ),
            LifecycleConnectDecision::RestartClient
        );
        assert_eq!(
            decide_lifecycle_connect(
                DaemonLifecycleCommand::Restart,
                LifecycleConnectOutcome::NotRunning
            ),
            LifecycleConnectDecision::FallbackCleanAndStart
        );
        assert_eq!(
            decide_lifecycle_connect(
                DaemonLifecycleCommand::Restart,
                LifecycleConnectOutcome::OtherError
            ),
            LifecycleConnectDecision::FallbackCleanAndStart
        );

        assert_eq!(
            decide_restart_result(true),
            RestartRecoveryDecision::ReturnRestarted
        );
        assert_eq!(
            decide_restart_result(false),
            RestartRecoveryDecision::FallbackCleanAndStart
        );

        assert!(
            classify_close_reason(CloseReason::SocketOpenError(SocketOpenError::LockError(
                PidlockError::AlreadyOwned
            )))
            .is_ok()
        );
        assert_matches!(
            classify_close_reason(CloseReason::SocketOpenError(SocketOpenError::LockError(
                PidlockError::InvalidState
            ))),
            Err(DaemonError::SocketOpen(SocketOpenError::LockError(
                PidlockError::InvalidState
            )))
        );
        assert_matches!(
            classify_close_reason(CloseReason::WatcherSetupError(WatchError::Setup(
                "boom".to_string()
            ))),
            Err(DaemonError::WatcherSetup(_))
        );
        for clean_reason in [
            CloseReason::Interrupt,
            CloseReason::ServerClosed,
            CloseReason::WatcherClosed,
            CloseReason::Timeout,
            CloseReason::Shutdown,
        ] {
            assert!(classify_close_reason(clean_reason).is_ok());
        }
    }

    fn command_strategy() -> impl Strategy<Value = DaemonLifecycleCommand> {
        prop_oneof![
            Just(DaemonLifecycleCommand::Start),
            Just(DaemonLifecycleCommand::Stop),
            Just(DaemonLifecycleCommand::Restart),
            Just(DaemonLifecycleCommand::Status),
        ]
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(128))]

        #[test]
        fn lifecycle_command_reconnect_histories(
            command in command_strategy(),
            owner_present in any::<bool>(),
            socket_ready in any::<bool>(),
            version_matches in any::<bool>(),
            shutdown_deletes_pid in any::<bool>(),
        ) {
            let policy = command_policy(command);
            let (mut state, mut action) = ConnectState::start(policy);
            let mut spawned = false;
            let mut stopped = false;

            for _ in 0..32 {
                let event = match action {
                    ConnectAction::LookupOwner | ConnectAction::SleepThenLookupOwner => {
                        let owner = if owner_present || spawned {
                            Some(500)
                        } else {
                            None
                        };
                        ConnectEvent::OwnerChecked(Ok(owner))
                    }
                    ConnectAction::SpawnDaemon => {
                        prop_assert!(matches!(
                            command,
                            DaemonLifecycleCommand::Start | DaemonLifecycleCommand::Restart
                        ));
                        spawned = true;
                        ConnectEvent::Spawned(Ok(500))
                    }
                    ConnectAction::ConnectSocket(_) => {
                        if socket_ready {
                            ConnectEvent::SocketConnected
                        } else {
                            ConnectEvent::SocketTimedOut
                        }
                    }
                    ConnectAction::Handshake => {
                        if version_matches || stopped {
                            ConnectEvent::HandshakeOk
                        } else {
                            ConnectEvent::HandshakeVersionMismatch
                        }
                    }
                    ConnectAction::StopLiveServer => {
                        prop_assert!(!matches!(command, DaemonLifecycleCommand::Status));
                        stopped = true;
                        ConnectEvent::LiveStop(LiveShutdownStopOutcome::Sent)
                    }
                    ConnectAction::WaitForPidDeleted => {
                        if shutdown_deletes_pid {
                            ConnectEvent::PidDeleteWait(LiveShutdownWaitOutcome::Deleted)
                        } else {
                            ConnectEvent::PidDeleteWait(LiveShutdownWaitOutcome::TimedOut)
                        }
                    }
                    ConnectAction::Connected => {
                        let decision =
                            decide_lifecycle_connect(command, LifecycleConnectOutcome::Connected);
                        match command {
                            DaemonLifecycleCommand::Start => {
                                prop_assert_eq!(decision, LifecycleConnectDecision::ReturnRunning);
                            }
                            DaemonLifecycleCommand::Status => {
                                prop_assert_eq!(decision, LifecycleConnectDecision::QueryStatus);
                            }
                            DaemonLifecycleCommand::Stop => {
                                prop_assert_eq!(decision, LifecycleConnectDecision::StopClient);
                            }
                            DaemonLifecycleCommand::Restart => {
                                prop_assert_eq!(decision, LifecycleConnectDecision::RestartClient);
                            }
                        }
                        return Ok(());
                    }
                    ConnectAction::Fail(failure) => {
                        let outcome = match failure {
                            ConnectFailure::NotRunning => LifecycleConnectOutcome::NotRunning,
                            _ => LifecycleConnectOutcome::OtherError,
                        };
                        let decision = decide_lifecycle_connect(command, outcome);
                        match (command, outcome) {
                            (DaemonLifecycleCommand::Status, LifecycleConnectOutcome::NotRunning) => {
                                prop_assert_eq!(
                                    decision,
                                    LifecycleConnectDecision::ReturnStatusNone
                                );
                            }
                            (DaemonLifecycleCommand::Stop, LifecycleConnectOutcome::NotRunning) => {
                                prop_assert_eq!(decision, LifecycleConnectDecision::ReturnStopped);
                            }
                            (DaemonLifecycleCommand::Restart, _) => {
                                prop_assert_eq!(
                                    decision,
                                    LifecycleConnectDecision::FallbackCleanAndStart
                                );
                            }
                            _ => {
                                prop_assert_eq!(decision, LifecycleConnectDecision::PropagateError);
                            }
                        }
                        return Ok(());
                    }
                    _ => unreachable!("unexpected action in lifecycle history: {action:?}"),
                };

                (state, action) = state.step(policy, event);
            }

            prop_assert!(false, "lifecycle history did not terminate");
        }
    }

    #[test]
    fn utc_date_formats_dates() {
        assert_eq!(super::utc_date(0), (1970, 1, 1));
        assert_eq!(super::utc_date(1_704_067_199), (2023, 12, 31));
        assert_eq!(super::utc_date(1_704_067_200), (2024, 1, 1));
        assert_eq!(super::utc_date(951_782_400), (2000, 2, 29));
        assert_eq!(super::utc_date(1_709_164_800), (2024, 2, 29));
        assert_eq!(super::utc_date(1_709_251_200), (2024, 3, 1));
        assert_eq!(super::utc_date(4_107_542_400), (2100, 3, 1));
        assert_eq!(super::utc_date(253_402_300_799), (9999, 12, 31));
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn latest_log_file_from_dir_returns_non_utf8_path() {
        use std::{ffi::OsString, os::unix::ffi::OsStringExt};

        use turbopath::AbsoluteSystemPathBuf;

        let tempdir = tempfile::tempdir().unwrap();
        let log_folder = AbsoluteSystemPathBuf::try_from(tempdir.path()).unwrap();
        let log_file = log_folder
            .as_std_path()
            .join(OsString::from_vec(b"turbo-\xFF.log".to_vec()));
        std::fs::write(&log_file, "").unwrap();

        assert_eq!(
            super::latest_log_file_from_dir(&log_folder).unwrap(),
            log_file
        );
    }
}
