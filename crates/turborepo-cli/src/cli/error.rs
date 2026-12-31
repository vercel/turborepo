use std::collections::{BTreeMap, BTreeSet};

use itertools::Itertools;
use miette::Diagnostic;
use thiserror::Error;
use turborepo_daemon::DaemonError;
use turborepo_json_rewrite::RewriteError;
use turborepo_repository::package_graph::{self, PackageName, ROOT_PKG_NAME};
use turborepo_run::{self as run, builder::RunBuilder};
use turborepo_style::{BOLD, GREY, color};
use turborepo_task_graph::task_participates;
use turborepo_telemetry::events::command::CommandEventBuilder;
use turborepo_watch as watch;

use crate::{
    cli::picker::escape_terminal_controls,
    commands::{RunCtx, bin, docs, generate, get_mfe_port, link, login, ls, prune},
};

#[derive(Debug, Error, Diagnostic)]
pub enum Error {
    #[error("No command specified.")]
    NoCommand,
    #[error(transparent)]
    #[diagnostic(transparent)]
    Setup(Box<crate::commands::setup::Error>),
    #[error(transparent)]
    #[diagnostic(transparent)]
    Exec(Box<crate::commands::exec::Error>),
    #[error("Query server not available. The turbo query command requires the full turbo binary.")]
    QueryNotAvailable,
    #[error("{0}")]
    Bin(#[source] Box<bin::Error>),
    #[error(transparent)]
    Boundaries(Box<turborepo_boundaries::Error>),
    #[error(transparent)]
    #[diagnostic(transparent)]
    Trace(Box<turborepo_trace::Error>),
    #[error(transparent)]
    Path(Box<turbopath::PathError>),
    #[error(transparent)]
    #[diagnostic(transparent)]
    Config(Box<crate::config::Error>),
    #[error(transparent)]
    ChromeTracing(Box<turborepo_tracing::Error>),
    #[error(transparent)]
    #[diagnostic(transparent)]
    BuildPackageGraph(Box<package_graph::builder::Error>),
    #[error(transparent)]
    Rewrite(Box<RewriteError>),
    #[error(transparent)]
    Auth(Box<turborepo_auth::Error>),
    #[error(transparent)]
    #[diagnostic(transparent)]
    Daemon(Box<DaemonError>),
    #[error(transparent)]
    Docs(Box<docs::Error>),
    #[error(transparent)]
    Generate(Box<generate::Error>),
    #[error(transparent)]
    GetMfePort(Box<get_mfe_port::Error>),
    #[error(transparent)]
    #[diagnostic(transparent)]
    Ls(Box<ls::Error>),
    #[error(transparent)]
    Login(Box<login::Error>),
    #[error(transparent)]
    Link(Box<link::Error>),
    #[error(transparent)]
    #[diagnostic(transparent)]
    Prune(Box<prune::Error>),
    #[error(transparent)]
    #[diagnostic(transparent)]
    PackageJson(Box<turborepo_repository::package_json::Error>),
    #[error(transparent)]
    #[diagnostic(transparent)]
    PackageManager(Box<turborepo_repository::package_manager::Error>),
    #[error(transparent)]
    #[diagnostic(transparent)]
    Run(Box<run::Error>),
    #[error(transparent)]
    #[diagnostic(transparent)]
    Query(Box<turborepo_query_api::Error>),
    #[error(transparent)]
    SerdeJson(Box<serde_json::Error>),
    #[error(transparent)]
    #[diagnostic(transparent)]
    TurboJson(Box<turborepo_turbo_json::Error>),
    #[error(transparent)]
    #[diagnostic(transparent)]
    Watch(Box<watch::Error>),
    #[error("Devtools error: {0}")]
    Devtools(Box<turborepo_devtools::ServerError>),
    #[error(transparent)]
    Opts(Box<turborepo_run::opts::Error>),
    #[error(transparent)]
    SignalListener(Box<turborepo_signals::listeners::Error>),
    #[error("Failed to read user input. {0}")]
    UserInput(#[from] turbopath::IoError),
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

macro_rules! boxed_error_from {
    ($variant:ident, $ty:ty) => {
        impl From<$ty> for Error {
            fn from(error: $ty) -> Self {
                Self::$variant(Box::new(error))
            }
        }
    };
}

boxed_error_from!(Setup, crate::commands::setup::Error);
boxed_error_from!(Exec, crate::commands::exec::Error);
boxed_error_from!(Bin, bin::Error);
boxed_error_from!(Boundaries, turborepo_boundaries::Error);
boxed_error_from!(Trace, turborepo_trace::Error);
boxed_error_from!(Path, turbopath::PathError);
boxed_error_from!(Config, crate::config::Error);
boxed_error_from!(ChromeTracing, turborepo_tracing::Error);
boxed_error_from!(BuildPackageGraph, package_graph::builder::Error);
boxed_error_from!(Rewrite, RewriteError);
boxed_error_from!(Auth, turborepo_auth::Error);
boxed_error_from!(Daemon, DaemonError);
boxed_error_from!(Docs, docs::Error);
boxed_error_from!(Generate, generate::Error);
boxed_error_from!(GetMfePort, get_mfe_port::Error);
boxed_error_from!(Ls, ls::Error);
boxed_error_from!(Login, login::Error);
boxed_error_from!(Link, link::Error);
boxed_error_from!(Prune, prune::Error);
boxed_error_from!(PackageJson, turborepo_repository::package_json::Error);
boxed_error_from!(PackageManager, turborepo_repository::package_manager::Error);
boxed_error_from!(Run, run::Error);
boxed_error_from!(Query, turborepo_query_api::Error);
boxed_error_from!(SerdeJson, serde_json::Error);
boxed_error_from!(TurboJson, turborepo_turbo_json::Error);
boxed_error_from!(Watch, watch::Error);
boxed_error_from!(Opts, turborepo_run::opts::Error);
boxed_error_from!(SignalListener, turborepo_signals::listeners::Error);

const _: () = assert!(std::mem::size_of::<Error>() <= 32);

const MAX_CHARS_PER_TASK_LINE: usize = 100;

pub(crate) struct DiscoveredTasks {
    pub tasks: BTreeMap<String, Vec<String>>,
    pub potential_tasks: BTreeMap<String, Vec<String>>,
    pub root_tasks: BTreeSet<String>,
    pub single_package: bool,
}

pub(crate) async fn discover_picker_tasks(
    base: &RunCtx,
    telemetry: CommandEventBuilder,
) -> Result<DiscoveredTasks, Error> {
    let run_builder = RunBuilder::new(base.discovery_builder_input()?, None)?
        .add_all_tasks()
        .do_not_validate_engine();
    let run = run_builder.plan(telemetry).await?;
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

pub(crate) async fn potential_tasks(
    base: &RunCtx,
    telemetry: CommandEventBuilder,
) -> Result<BTreeMap<String, Vec<String>>, Error> {
    let run_builder = RunBuilder::new(base.discovery_builder_input()?, None)?;
    let run = run_builder.plan(telemetry).await?;
    Ok(run.get_potential_tasks()?)
}

pub(crate) fn print_potential_tasks(
    potential_tasks: std::collections::BTreeMap<String, Vec<String>>,
    color_config: turborepo_style::ColorConfig,
) {
    turborepo_stdio::stdoutln!("No tasks provided, here are some potential ones\n",);

    for (task, packages) in potential_tasks
        .into_iter()
        .sorted_by(|(_, a), (_, b)| b.len().cmp(&a.len()))
    {
        let task = escape_terminal_controls(&task);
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

            let package = escape_terminal_controls(package);
            line_length += package.len() + 2;
            if idx != 0 {
                packages_str.push_str(", ");
            }
            packages_str.push_str(&package);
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
                    inner.as_ref(),
                    get_mfe_port::Error::PortResolution(PortResolutionError::NoPackageJson)
                ));
            }
            _ => panic!("Expected GetMfePort error variant"),
        }
    }
    #[test]
    fn test_bin_error_keeps_its_source_chain() {
        let err: Error = bin::Error::NoCurrentExe {
            operation: "print_current_exe",
            source: std::io::Error::new(std::io::ErrorKind::NotFound, "gone"),
        }
        .into();
        assert_eq!(
            err.to_string(),
            "Could not get path to `turbo` binary: gone"
        );
        let Some(source) = std::error::Error::source(&err) else {
            panic!("bin error keeps its source");
        };
        assert_eq!(
            source.to_string(),
            "Could not get path to `turbo` binary: gone"
        );
        assert_eq!(
            source.source().map(|cause| cause.to_string()),
            Some("gone".to_string())
        );
    }

    #[test]
    fn test_wrapped_diagnostics_are_forwarded() {
        use miette::{Diagnostic, NamedSource, SourceSpan};

        let err = Error::Daemon(Box::new(DaemonError::VersionMismatch("0.1.0".to_string())));
        assert_eq!(
            err.help().map(|help| help.to_string()),
            Some("try restarting the daemon with `turbo daemon restart`.".to_string())
        );

        let parse_err =
            turborepo_repository::package_json::PackageJson::load_from_str("{", "package.json")
                .unwrap_err();
        let err = Error::PackageJson(Box::new(parse_err));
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
        let err = Error::PackageManager(Box::new(manager_err));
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
        let err = Error::TurboJson(Box::new(turbo_err));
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
