use std::time::Duration;

use futures::FutureExt;
use serde_json::json;
use turborepo_daemon::{
    CloseReason, DaemonError, DaemonLifecycleCommand, DaemonLifecycleOutput, Paths, clean_daemon,
    follow_daemon_logs, serve,
};
use turborepo_repository_watcher::package_changes_watcher::PackageChangesWatcher;
use turborepo_signals::Interrupts;
use turborepo_style::{BOLD_GREEN, BOLD_RED, GREY, color};
use turborepo_telemetry::events::command::CommandEventBuilder;
use turborepo_tracing::{DailyFileAppender, TurboSubscriber};

use super::ConfigCtx;
use crate::cli::{CliCommand, DaemonCommand, Error as CliError};

const DAEMON_NOT_RUNNING_MESSAGE: &str =
    "daemon is not running, run `turbo daemon start` to start it";

/// Runs `turbo daemon`, either the server or one lifecycle client command.
pub(crate) struct Daemon<'a> {
    pub command: Option<DaemonCommand>,
    pub idle_time: &'a str,
    pub turbo_json_path: Option<&'a camino::Utf8Path>,
    pub logger: &'a TurboSubscriber,
}

impl CliCommand for Daemon<'_> {
    type Context = ConfigCtx;
    const NAME: &'static str = "daemon";

    async fn run(self, base: ConfigCtx, event: CommandEventBuilder) -> Result<i32, CliError> {
        event.track_ui_mode(base.ui_mode());
        let Daemon {
            command,
            idle_time,
            turbo_json_path,
            logger,
        } = self;
        let turbo_json_path = turbo_json_path.map(camino::Utf8Path::to_owned);
        match command {
            Some(command) => daemon_client(&command, &base, turbo_json_path).await?,
            None => daemon_server(&base, idle_time, turbo_json_path, logger).await?,
        }
        Ok(0)
    }
}

/// Converts an optional turbo.json path to an absolute system path.
fn convert_turbo_json_path(
    path: Option<&camino::Utf8Path>,
) -> Result<Option<turbopath::AbsoluteSystemPathBuf>, DaemonError> {
    match path {
        Some(p) => match turbopath::AbsoluteSystemPathBuf::from_cwd(p) {
            Ok(path) => Ok(Some(path)),
            Err(e) => {
                tracing::error!("Failed to convert custom turbo.json path: {}", e);
                Err(DaemonError::Unavailable(format!(
                    "Invalid turbo.json path: {}",
                    e
                )))
            }
        },
        None => Ok(None),
    }
}

/// Runs the daemon command.
pub(crate) async fn daemon_client(
    command: &DaemonCommand,
    base: &ConfigCtx,
    custom_turbo_json_path: Option<camino::Utf8PathBuf>,
) -> Result<(), DaemonError> {
    let custom_turbo_json_path = convert_turbo_json_path(custom_turbo_json_path.as_deref())?;

    match command {
        DaemonCommand::Restart => {
            let _ = turborepo_daemon::run_lifecycle_command(
                DaemonLifecycleCommand::Restart,
                &base.repo_root,
                custom_turbo_json_path.clone(),
            )
            .await?;

            turborepo_stdio::stdoutln!(
                "{} restarted daemon",
                color!(base.color_config, BOLD_GREEN, "✓")
            );
        }
        DaemonCommand::Start => {
            let _ = turborepo_daemon::run_lifecycle_command(
                DaemonLifecycleCommand::Start,
                &base.repo_root,
                custom_turbo_json_path.clone(),
            )
            .await?;
            turborepo_stdio::stdoutln!(
                "{} daemon is running",
                color!(base.color_config, BOLD_GREEN, "✓")
            );
        }
        DaemonCommand::Stop => {
            let _ = turborepo_daemon::run_lifecycle_command(
                DaemonLifecycleCommand::Stop,
                &base.repo_root,
                custom_turbo_json_path.clone(),
            )
            .await?;
            turborepo_stdio::stdoutln!(
                "{} stopped daemon",
                color!(base.color_config, BOLD_GREEN, "✓")
            );
        }
        DaemonCommand::Status { json } => {
            let output = turborepo_daemon::run_lifecycle_command(
                DaemonLifecycleCommand::Status,
                &base.repo_root,
                custom_turbo_json_path.clone(),
            )
            .await?;
            let DaemonLifecycleOutput::Status(status) = output else {
                unreachable!("status command must return status output");
            };
            let status = match status {
                Some(status) => status,
                None if *json => {
                    turborepo_stdio::stdoutln!(
                        "{}",
                        json!({ "error": DAEMON_NOT_RUNNING_MESSAGE })
                    );
                    return Ok(());
                }
                None => {
                    turborepo_stdio::stdoutln!(
                        "{} {}",
                        color!(base.color_config, BOLD_RED, "x"),
                        DAEMON_NOT_RUNNING_MESSAGE
                    );
                    return Ok(());
                }
            };

            if *json {
                turborepo_stdio::stdoutln!("{}", serde_json::to_string_pretty(&status)?);
            } else {
                turborepo_stdio::stdoutln!(
                    "{} daemon is running",
                    color!(base.color_config, BOLD_GREEN, "✓")
                );
                turborepo_stdio::stdoutln!(
                    "log file: {}",
                    color!(base.color_config, GREY, "{}", status.log_file)
                );
                turborepo_stdio::stdoutln!(
                    "uptime: {}",
                    color!(
                        base.color_config,
                        GREY,
                        "{}s",
                        humantime::format_duration(Duration::from_millis(status.uptime_ms))
                    )
                );
                turborepo_stdio::stdoutln!(
                    "pid file: {}",
                    color!(base.color_config, GREY, "{}", status.pid_file)
                );
                turborepo_stdio::stdoutln!(
                    "socket file: {}",
                    color!(base.color_config, GREY, "{}", status.sock_file)
                );
            }
        }
        DaemonCommand::Logs => {
            follow_daemon_logs(&base.repo_root, custom_turbo_json_path.clone()).await?;
        }
        DaemonCommand::Clean {
            clean_logs: should_clean_logs,
        } => {
            clean_daemon(
                &base.repo_root,
                custom_turbo_json_path.clone(),
                *should_clean_logs,
            )
            .await?;
            turborepo_stdio::stdoutln!("Done");
        }
    };

    Ok(())
}

#[tracing::instrument(skip(base, logging), fields(repo_root = %base.repo_root))]
pub(crate) async fn daemon_server(
    base: &ConfigCtx,
    idle_time: &str,
    turbo_json_path: Option<camino::Utf8PathBuf>,
    logging: &TurboSubscriber,
) -> Result<(), DaemonError> {
    let paths = Paths::from_repo_root(&base.repo_root)?;

    tracing::trace!("logging to file: {:?}", paths.log_file);
    match DailyFileAppender::new(&paths.log_file) {
        Ok(appender) => {
            if let Err(e) = logging.set_daemon_logger(appender) {
                // error here is not fatal, just log it
                tracing::error!("failed to set file logger: {}", e);
            }
        }
        Err(e) => tracing::error!("failed to set file logger: {}", e),
    }

    let timeout = go_parse_duration::parse_duration(idle_time)
        .map_err(|_| DaemonError::InvalidTimeout(idle_time.to_owned()))
        .map(|d| Duration::from_nanos(d as u64))?;

    let exit_signal = Interrupts::ctrl_c().map(|result| {
        if let Err(e) = result {
            tracing::error!("Error with signal handling: {}", e);
        }
        CloseReason::Interrupt
    });
    let custom_turbo_json_path = convert_turbo_json_path(turbo_json_path.as_deref())?;
    let allow_no_package_manager = base.repo_opts().allow_no_package_manager;
    serve(
        base.repo_root.clone(),
        timeout,
        exit_signal,
        custom_turbo_json_path,
        allow_no_package_manager,
        {
            let graph_features = turborepo_ecosystems::repository_loader::RepositoryLoader::new(
                &base.future_flags(),
            );
            move |args| {
                PackageChangesWatcher::new(
                    args.repo_root,
                    args.file_events,
                    args.package_discovery,
                    args.hash_watcher,
                    args.custom_turbo_json_path,
                    false,
                    args.allow_no_package_manager,
                    graph_features.clone(),
                )
            }
        },
    )
    .await
}
