use std::collections::{BTreeMap, BTreeSet};

use itertools::Itertools;
use miette::Diagnostic;
use thiserror::Error;
use turborepo_daemon::DaemonError;
use turborepo_json_rewrite::RewriteError;
use turborepo_repository::package_graph::{self, PackageName, ROOT_PKG_NAME};
use turborepo_run::{self as run, builder::RunBuilder};
use turborepo_signals::{SignalHandler, listeners::get_signal};
use turborepo_style::{BOLD, GREY, color};
use turborepo_task_graph::task_participates;
use turborepo_telemetry::events::command::CommandEventBuilder;
use turborepo_watch as watch;

use crate::commands::{RunCtx, bin, docs, generate, get_mfe_port, link, login, ls, prune};

#[derive(Debug, Error, Diagnostic)]
pub enum Error {
    #[error("No command specified.")]
    NoCommand,
    #[error(transparent)]
    #[diagnostic(transparent)]
    Setup(#[from] crate::commands::setup::Error),
    #[error(transparent)]
    #[diagnostic(transparent)]
    Exec(#[from] crate::commands::exec::Error),
    #[error("Query server not available. The turbo query command requires the full turbo binary.")]
    QueryNotAvailable,
    #[error("{0}")]
    Bin(#[from] bin::Error),
    #[error(transparent)]
    Boundaries(#[from] turborepo_boundaries::Error),
    #[error(transparent)]
    #[diagnostic(transparent)]
    Trace(#[from] turborepo_trace::Error),
    #[error(transparent)]
    Path(#[from] turbopath::PathError),
    #[error(transparent)]
    #[diagnostic(transparent)]
    Config(#[from] crate::config::Error),
    #[error(transparent)]
    ChromeTracing(#[from] turborepo_tracing::Error),
    #[error(transparent)]
    #[diagnostic(transparent)]
    BuildPackageGraph(#[from] package_graph::builder::Error),
    #[error(transparent)]
    Rewrite(#[from] RewriteError),
    #[error(transparent)]
    Auth(#[from] turborepo_auth::Error),
    #[error(transparent)]
    #[diagnostic(transparent)]
    Daemon(#[from] DaemonError),
    #[error(transparent)]
    Docs(#[from] docs::Error),
    #[error(transparent)]
    Generate(#[from] generate::Error),
    #[error(transparent)]
    GetMfePort(#[from] get_mfe_port::Error),
    #[error(transparent)]
    #[diagnostic(transparent)]
    Ls(#[from] ls::Error),
    #[error(transparent)]
    Login(#[from] login::Error),
    #[error(transparent)]
    Link(#[from] link::Error),
    #[error(transparent)]
    #[diagnostic(transparent)]
    Prune(#[from] prune::Error),
    #[error(transparent)]
    #[diagnostic(transparent)]
    PackageJson(#[from] turborepo_repository::package_json::Error),
    #[error(transparent)]
    #[diagnostic(transparent)]
    PackageManager(#[from] turborepo_repository::package_manager::Error),
    #[error(transparent)]
    #[diagnostic(transparent)]
    Run(#[from] run::Error),
    #[error(transparent)]
    #[diagnostic(transparent)]
    Query(#[from] turborepo_query_api::Error),
    #[error(transparent)]
    SerdeJson(#[from] serde_json::Error),
    #[error(transparent)]
    #[diagnostic(transparent)]
    TurboJson(#[from] turborepo_turbo_json::Error),
    #[error(transparent)]
    #[diagnostic(transparent)]
    Watch(#[from] watch::Error),
    #[error("Devtools error: {0}")]
    Devtools(Box<turborepo_devtools::ServerError>),
    #[error(transparent)]
    Opts(#[from] turborepo_run::opts::Error),
    #[error(transparent)]
    SignalListener(#[from] turborepo_signals::listeners::Error),
    #[error(transparent)]
    Dialoguer(#[from] dialoguer::Error),
    #[error("Task picker failed: {0}")]
    Picker(#[source] std::io::Error),
    #[error("Failed to write query output: {source}")]
    QueryOutput {
        operation: &'static str,
        #[source]
        source: std::io::Error,
    },
    #[error("Failed to build Tokio runtime: {0}")]
    Runtime(#[source] std::io::Error),
}

const MAX_CHARS_PER_TASK_LINE: usize = 100;

pub struct DiscoveredTasks {
    pub tasks: BTreeMap<String, Vec<String>>,
    pub potential_tasks: BTreeMap<String, Vec<String>>,
    pub root_tasks: BTreeSet<String>,
    pub single_package: bool,
}

pub async fn discover_picker_tasks(
    base: &RunCtx,
    telemetry: CommandEventBuilder,
    handler: &SignalHandler,
) -> Result<DiscoveredTasks, Error> {
    let run_builder = RunBuilder::new(base.discovery_builder_input()?, None)?
        .add_all_tasks()
        .do_not_validate_engine();
    let (run, _analytics) = run_builder.build(handler, telemetry).await?;
    let root_tasks = run
        .root_turbo_json()
        .tasks
        .keys()
        .filter(|name| name.package() == Some(ROOT_PKG_NAME))
        .map(|name| name.task().to_owned())
        .collect();
    let mut executable: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for task_id in run.engine().task_ids() {
        let package = PackageName::from(task_id.package());
        if !run.filtered_pkgs().contains(&package) {
            continue;
        }
        if !task_participates(run.engine(), run.pkg_dep_graph(), task_id) {
            continue;
        }
        executable
            .entry(task_id.task().to_owned())
            .or_default()
            .insert(task_id.package().to_owned());
    }
    let tasks = executable
        .into_iter()
        .map(|(task, packages)| (task, packages.into_iter().collect()))
        .collect();
    Ok(DiscoveredTasks {
        tasks,
        potential_tasks: run.get_potential_tasks()?,
        root_tasks,
        single_package: run.opts().run_opts.single_package,
    })
}

pub async fn potential_tasks(
    base: &RunCtx,
    telemetry: CommandEventBuilder,
) -> Result<BTreeMap<String, Vec<String>>, Error> {
    let signal = get_signal()?;
    let handler = SignalHandler::new(signal);
    let run_builder = RunBuilder::new(base.discovery_builder_input()?, None)?;
    let result = run_builder.build(&handler, telemetry).await;
    handler.close().await;
    let (run, _analytics) = result?;
    Ok(run.get_potential_tasks()?)
}

pub fn print_potential_tasks(
    potential_tasks: std::collections::BTreeMap<String, Vec<String>>,
    color_config: turborepo_style::ColorConfig,
) {
    turborepo_stdio::stdoutln!("No tasks provided, here are some potential ones\n",);

    for (task, packages) in potential_tasks
        .into_iter()
        .sorted_by(|(_, a), (_, b)| b.len().cmp(&a.len()))
    {
        let task = color!(color_config, BOLD, "{}", task);
        let mut line_length = 0;

        let mut packages_str = String::with_capacity(MAX_CHARS_PER_TASK_LINE);
        for (idx, package) in packages.iter().sorted().enumerate() {
            if line_length > MAX_CHARS_PER_TASK_LINE {
                if idx != packages.len() {
                    packages_str.push_str(&format!(" and {} more", packages.len() - idx));
                }

                break;
            }

            line_length += package.len() + 2;
            if idx != 0 {
                packages_str.push_str(", ");
            }
            packages_str.push_str(package);
        }

        let packages = color!(color_config, GREY, "{}", packages_str);

        turborepo_stdio::stdoutln!("  {task}\n    {packages}")
    }
}

#[cfg(test)]
mod tests {
    use turborepo_microfrontends_config::port::PortResolutionError;

    use super::*;

    #[test]
    fn test_get_mfe_port_error_conversion() {
        let err = get_mfe_port::Error::PortResolution(PortResolutionError::NoPackageJson);
        let cli_err: Error = err.into();
        assert!(matches!(cli_err, Error::GetMfePort(_)));
        assert_eq!(
            cli_err.to_string(),
            "Current directory does not belong to a named JavaScript package"
        );
    }

    #[test]
    fn test_get_mfe_port_error_source() {
        let err = get_mfe_port::Error::PortResolution(PortResolutionError::NoPackageJson);
        let cli_err: Error = err.into();

        match cli_err {
            Error::GetMfePort(inner) => {
                assert!(matches!(
                    inner,
                    get_mfe_port::Error::PortResolution(PortResolutionError::NoPackageJson)
                ));
            }
            _ => panic!("Expected GetMfePort error variant"),
        }
    }
    #[test]
    fn test_wrapped_diagnostics_are_forwarded() {
        use miette::{Diagnostic, NamedSource, SourceSpan};

        let err = Error::Daemon(DaemonError::VersionMismatch("0.1.0".to_string()));
        assert_eq!(
            err.help().map(|help| help.to_string()),
            Some("try restarting the daemon with `turbo daemon restart`.".to_string())
        );

        let parse_err =
            turborepo_repository::package_json::PackageJson::load_from_str("{", "package.json")
                .unwrap_err();
        let err = Error::PackageJson(parse_err);
        assert_eq!(
            err.code().map(|code| code.to_string()),
            Some("package_json_parse_error".to_string())
        );
        assert!(
            err.related()
                .is_some_and(|mut related| related.next().is_some())
        );

        let manager_err = turborepo_repository::package_manager::Error::InvalidPackageManager {
            pattern: "^\\d+$".to_string(),
            span: Some(SourceSpan::new(1.into(), 3)),
            text: NamedSource::new("package.json", "{\"packageManager\":\"bad\"}".to_string()),
        };
        let err = Error::PackageManager(manager_err);
        assert_eq!(
            err.code().map(|code| code.to_string()),
            Some("invalid_package_manager_field".to_string())
        );
        assert!(
            err.labels()
                .is_some_and(|mut labels| labels.next().is_some())
        );

        let turbo_err = turborepo_turbo_json::Error::InvalidEnvPrefix(Box::new(
            turborepo_turbo_json::InvalidEnvPrefixError {
                value: "TURBO_FOO".to_string(),
                key: "env".to_string(),
                text: NamedSource::new("turbo.json", "{\"env\":[\"TURBO_FOO\"]}".to_string()),
                span: Some(SourceSpan::new(8.into(), 9)),
                env_pipeline_delimiter: "_",
            },
        ));
        let err = Error::TurboJson(turbo_err);
        assert_eq!(
            err.code().map(|code| code.to_string()),
            Some("invalid_env_prefix".to_string())
        );
        assert!(err.url().is_some());
        assert!(
            err.labels()
                .is_some_and(|mut labels| labels.next().is_some())
        );
    }
}
