use miette::Diagnostic;
use thiserror::Error;
use turborepo_repository::package_graph;
use turborepo_scope::filter::ResolutionError;
use turborepo_task_executor::VisitorError;
use turborepo_task_graph::{BuilderError, GraphVisualizerError, ValidateError};
use turborepo_task_hash::{Error as TaskHashError, global_hash};
use turborepo_tui as tui;

use crate::opts::Error as OptsError;

#[derive(Debug, Error, Diagnostic)]
pub enum Error {
    #[error("managed setup validation failed: {0}")]
    ManagedTools(String),
    #[error("Invalid task configuration")]
    EngineValidation(#[related] Vec<ValidateError>),
    #[error(transparent)]
    Graph(#[from] GraphVisualizerError),
    #[error(transparent)]
    #[diagnostic(transparent)]
    Builder(#[from] BuilderError),
    #[error(transparent)]
    Env(#[from] turborepo_env::Error),
    #[error(transparent)]
    Opts(#[from] OptsError),
    #[error(transparent)]
    #[diagnostic(transparent)]
    PackageJson(#[from] turborepo_repository::package_json::Error),
    #[error(transparent)]
    #[diagnostic(transparent)]
    PackageManager(#[from] turborepo_repository::package_manager::Error),
    #[error(transparent)]
    #[diagnostic(transparent)]
    Config(#[from] turborepo_config::Error),
    #[error(transparent)]
    #[diagnostic(transparent)]
    PackageGraphBuilder(#[from] package_graph::builder::Error),
    #[error(transparent)]
    Cache(#[from] turborepo_cache::CacheError),
    #[error(transparent)]
    Path(#[from] turbopath::PathError),
    #[error(transparent)]
    Scope(#[from] ResolutionError),
    #[error(transparent)]
    GlobalHash(#[from] global_hash::Error),
    #[error(transparent)]
    RunSummary(#[from] turborepo_run_summary::Error),
    #[error(transparent)]
    TaskHash(#[from] TaskHashError),
    #[error(transparent)]
    #[diagnostic(transparent)]
    Visitor(#[from] VisitorError),
    #[error(transparent)]
    SignalHandler(#[from] turborepo_signals::listeners::Error),
    #[error(transparent)]
    UI(#[from] turborepo_ui::Error),
    #[error(transparent)]
    Tui(#[from] tui::Error),
    #[error(transparent)]
    MicroFrontends(#[from] turborepo_microfrontends::Error),
    #[error("Microfrontends proxy error: {0}")]
    Proxy(String),
    #[error(transparent)]
    ApiClient(#[from] turborepo_api_client::Error),
    #[error(transparent)]
    Scm(#[from] turborepo_scm::Error),
    #[error("Background task failed: {0}")]
    Join(#[from] tokio::task::JoinError),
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
    #[error("No package found with name '{name}' in workspace")]
    #[diagnostic(help("{help}"))]
    PackageInDisabledEcosystem { name: String, help: String },
}

impl From<turborepo_task_filter::Error> for Error {
    fn from(error: turborepo_task_filter::Error) -> Self {
        match error {
            turborepo_task_filter::Error::Scm(error) => Self::Scm(error),
            turborepo_task_filter::Error::Scope(error) => Self::Scope(*error),
        }
    }
}
