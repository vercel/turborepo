use miette::Diagnostic;
use thiserror::Error;
use turborepo_repository::package_graph;
use turborepo_scope::filter::ResolutionError;
use turborepo_setup_engine::ManagedError;
use turborepo_task_executor::ScheduleError;
use turborepo_task_graph::{BuilderError, GraphVisualizerError, ValidateError};
use turborepo_task_hash::{Error as TaskHashError, global_hash};
use turborepo_tui as tui;

use crate::opts::Error as OptsError;

#[derive(Debug, Error, Diagnostic)]
pub enum ConfigurationError {
    #[error(transparent)]
    #[diagnostic(transparent)]
    Config(Box<turborepo_config::Error>),
    #[error(transparent)]
    Opts(Box<OptsError>),
    #[error(transparent)]
    Env(Box<turborepo_env::Error>),
    #[error(transparent)]
    MicroFrontends(Box<turborepo_microfrontends::Error>),
}

#[derive(Debug, Error, Diagnostic)]
pub enum RepositoryError {
    #[error(transparent)]
    #[diagnostic(transparent)]
    PackageJson(Box<turborepo_repository::package_json::Error>),
    #[error(transparent)]
    #[diagnostic(transparent)]
    PackageManager(Box<turborepo_repository::package_manager::Error>),
    #[error(transparent)]
    #[diagnostic(transparent)]
    PackageGraphBuilder(Box<package_graph::builder::Error>),
    #[error(transparent)]
    Scm(Box<turborepo_scm::Error>),
}

#[derive(Debug, Error, Diagnostic)]
pub enum GraphError {
    #[error(transparent)]
    #[diagnostic(transparent)]
    Builder(Box<BuilderError>),
    #[error(transparent)]
    Graph(Box<GraphVisualizerError>),
    #[error(transparent)]
    Scope(Box<ResolutionError>),
}

#[derive(Debug, Error, Diagnostic)]
pub enum ExecutionError {
    #[error(transparent)]
    #[diagnostic(transparent)]
    Scheduler(Box<ScheduleError>),
    #[error(transparent)]
    RunSummary(Box<turborepo_run_summary::Error>),
    #[error("Background task failed: {0}")]
    Join(#[source] Box<tokio::task::JoinError>),
}

#[derive(Debug, Error)]
pub enum CacheError {
    #[error(transparent)]
    Cache(Box<turborepo_cache::CacheError>),
    #[error(transparent)]
    GlobalHash(Box<global_hash::Error>),
    #[error(transparent)]
    TaskHash(Box<TaskHashError>),
}

#[derive(Debug, Error)]
pub enum IoError {
    #[error(transparent)]
    Path(Box<turbopath::PathError>),
    #[error(transparent)]
    SignalHandler(Box<turborepo_signals::listeners::Error>),
    #[error(transparent)]
    Tui(Box<tui::Error>),
    #[error(transparent)]
    ApiClient(Box<turborepo_api_client::Error>),
}

#[derive(Debug, Error, Diagnostic)]
pub enum Error {
    #[error(transparent)]
    #[diagnostic(transparent)]
    Configuration(ConfigurationError),
    #[error(transparent)]
    #[diagnostic(transparent)]
    Repository(RepositoryError),
    #[error(transparent)]
    #[diagnostic(transparent)]
    Graph(GraphError),
    #[error(transparent)]
    #[diagnostic(transparent)]
    Execution(ExecutionError),
    #[error(transparent)]
    Cache(CacheError),
    #[error(transparent)]
    Io(IoError),
    #[error("managed setup validation failed: {0}")]
    ManagedTools(ManagedError),
    #[error("Invalid task configuration")]
    EngineValidation(#[related] Vec<ValidateError>),
    #[error("Microfrontends proxy error: {0}")]
    Proxy(String),
    #[error("Missing root workspace")]
    MissingRootWorkspace,
    #[error("Task Graph is missing an entry for a task being hashed")]
    MissingTaskGraphEntry,
    #[error("File hash task did not complete")]
    FileHashTaskIncomplete,
    #[error("Internal dependency hash task did not complete")]
    InternalDepsTaskIncomplete,
    #[error("Global file hash task did not complete")]
    GlobalFileHashTaskIncomplete,
    #[error("Affected range was not configured")]
    MissingAffectedRange,
    /// A filter that matched no package in a repository that defines an
    /// ecosystem's workspace root without enabling that ecosystem. `help` is
    /// the ecosystem's own opt-in diagnostic.
    #[error(transparent)]
    #[diagnostic(transparent)]
    PackageInDisabledEcosystem(Box<PackageInDisabledEcosystem>),
}

#[derive(Debug, Error, Diagnostic)]
#[error("No package found with name '{name}' in workspace")]
#[diagnostic(help("{help}"))]
pub struct PackageInDisabledEcosystem {
    pub name: String,
    pub help: String,
}

impl From<turborepo_config::Error> for Error {
    fn from(error: turborepo_config::Error) -> Self {
        Self::Configuration(ConfigurationError::Config(Box::new(error)))
    }
}

impl From<OptsError> for Error {
    fn from(error: OptsError) -> Self {
        Self::Configuration(ConfigurationError::Opts(Box::new(error)))
    }
}

impl From<turborepo_env::Error> for Error {
    fn from(error: turborepo_env::Error) -> Self {
        Self::Configuration(ConfigurationError::Env(Box::new(error)))
    }
}

impl From<turborepo_microfrontends::Error> for Error {
    fn from(error: turborepo_microfrontends::Error) -> Self {
        Self::Configuration(ConfigurationError::MicroFrontends(Box::new(error)))
    }
}

impl From<turborepo_repository::package_json::Error> for Error {
    fn from(error: turborepo_repository::package_json::Error) -> Self {
        Self::Repository(RepositoryError::PackageJson(Box::new(error)))
    }
}

impl From<turborepo_repository::package_manager::Error> for Error {
    fn from(error: turborepo_repository::package_manager::Error) -> Self {
        Self::Repository(RepositoryError::PackageManager(Box::new(error)))
    }
}

impl From<package_graph::builder::Error> for Error {
    fn from(error: package_graph::builder::Error) -> Self {
        Self::Repository(RepositoryError::PackageGraphBuilder(Box::new(error)))
    }
}

impl From<turborepo_scm::Error> for Error {
    fn from(error: turborepo_scm::Error) -> Self {
        Self::Repository(RepositoryError::Scm(Box::new(error)))
    }
}

impl From<BuilderError> for Error {
    fn from(error: BuilderError) -> Self {
        Self::Graph(GraphError::Builder(Box::new(error)))
    }
}

impl From<GraphVisualizerError> for Error {
    fn from(error: GraphVisualizerError) -> Self {
        Self::Graph(GraphError::Graph(Box::new(error)))
    }
}

impl From<ResolutionError> for Error {
    fn from(error: ResolutionError) -> Self {
        Self::Graph(GraphError::Scope(Box::new(error)))
    }
}

impl From<ScheduleError> for Error {
    fn from(error: ScheduleError) -> Self {
        Self::Execution(ExecutionError::Scheduler(Box::new(error)))
    }
}

impl From<turborepo_run_summary::Error> for Error {
    fn from(error: turborepo_run_summary::Error) -> Self {
        Self::Execution(ExecutionError::RunSummary(Box::new(error)))
    }
}

impl From<tokio::task::JoinError> for Error {
    fn from(error: tokio::task::JoinError) -> Self {
        Self::Execution(ExecutionError::Join(Box::new(error)))
    }
}

impl From<turborepo_cache::CacheError> for Error {
    fn from(error: turborepo_cache::CacheError) -> Self {
        Self::Cache(CacheError::Cache(Box::new(error)))
    }
}

impl From<global_hash::Error> for Error {
    fn from(error: global_hash::Error) -> Self {
        Self::Cache(CacheError::GlobalHash(Box::new(error)))
    }
}

impl From<TaskHashError> for Error {
    fn from(error: TaskHashError) -> Self {
        Self::Cache(CacheError::TaskHash(Box::new(error)))
    }
}

impl From<turborepo_query_api::TaskHashError> for Error {
    fn from(error: turborepo_query_api::TaskHashError) -> Self {
        use turborepo_query_api::TaskHashError;
        match error {
            TaskHashError::TaskHash(error) => Self::Cache(CacheError::TaskHash(error)),
            TaskHashError::GlobalHash(error) => Self::Cache(CacheError::GlobalHash(error)),
            TaskHashError::Env(error) => Self::Configuration(ConfigurationError::Env(error)),
            TaskHashError::MissingTaskGraphEntry => Self::MissingTaskGraphEntry,
            TaskHashError::FileHashTaskIncomplete => Self::FileHashTaskIncomplete,
            TaskHashError::InternalDepsTaskIncomplete => Self::InternalDepsTaskIncomplete,
            TaskHashError::GlobalFileHashTaskIncomplete => Self::GlobalFileHashTaskIncomplete,
        }
    }
}

impl From<turbopath::PathError> for Error {
    fn from(error: turbopath::PathError) -> Self {
        Self::Io(IoError::Path(Box::new(error)))
    }
}

impl From<turborepo_signals::listeners::Error> for Error {
    fn from(error: turborepo_signals::listeners::Error) -> Self {
        Self::Io(IoError::SignalHandler(Box::new(error)))
    }
}

impl From<tui::Error> for Error {
    fn from(error: tui::Error) -> Self {
        Self::Io(IoError::Tui(Box::new(error)))
    }
}

impl From<turborepo_api_client::Error> for Error {
    fn from(error: turborepo_api_client::Error) -> Self {
        Self::Io(IoError::ApiClient(Box::new(error)))
    }
}

impl From<turborepo_task_filter::Error> for Error {
    fn from(error: turborepo_task_filter::Error) -> Self {
        match error {
            turborepo_task_filter::Error::Scm(error) => Self::from(error),
            turborepo_task_filter::Error::Scope(error) => Self::from(*error),
        }
    }
}

#[cfg(test)]
mod tests {
    use miette::{Diagnostic, NamedSource};

    use super::{Error, RepositoryError};

    #[test]
    fn grouped_error_is_small() {
        assert!(
            std::mem::size_of::<Error>() <= 32,
            "run error is {} bytes",
            std::mem::size_of::<Error>()
        );
    }

    #[test]
    fn grouped_error_preserves_display_and_diagnostics() {
        let inner = turborepo_repository::package_manager::Error::InvalidPackageManager {
            pattern: "^pnpm@".to_string(),
            span: Some((0, 4).into()),
            text: NamedSource::new("package.json", "pnpm".to_string()),
        };
        let expected_display = inner.to_string();
        let expected_code = inner.code().map(|code| code.to_string());
        let expected_labels: Vec<_> = inner.labels().into_iter().flatten().collect();

        let error = Error::from(inner);

        assert!(matches!(
            error,
            Error::Repository(RepositoryError::PackageManager(_))
        ));
        assert_eq!(error.to_string(), expected_display);
        assert_eq!(error.code().map(|code| code.to_string()), expected_code);
        let labels: Vec<_> = error.labels().into_iter().flatten().collect();
        assert_eq!(labels, expected_labels);
        assert!(error.source_code().is_some());
    }
}
