//! Interface types for the turborepo query layer.
//!
//! This crate defines the traits that bridge `turborepo-run` (the run
//! orchestrator) and `turborepo-query` (the GraphQL implementation).
//! By placing the interface here, `turborepo-run` and `turborepo-query`
//! can compile in parallel — neither depends on the other.
//!
//! ```text
//! turborepo (binary)
//!   ├── turborepo-cli ──────► turborepo-run ──► turborepo-query-api (traits)
//!   └── turborepo-query ────► turborepo-query-api (traits)
//! ```
//!
//! The binary crate implements `QueryServer` and passes it to
//! `turborepo_cli::main()`, connecting the two halves at runtime.

use std::{
    collections::{HashMap, HashSet},
    future::Future,
    io,
    pin::Pin,
    sync::Arc,
};

use thiserror::Error;
use turborepo_repository::{change_mapper::PackageInclusionReason, package_graph::PackageName};
use turborepo_run_context::Workspace;
use turborepo_types::TaskDefinition;

/// A task identity used by the query contract without exposing the engine's
/// typestate or graph representation.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct QueryTaskId {
    pub package: String,
    pub task: String,
}

impl QueryTaskId {
    pub fn new(package: impl Into<String>, task: impl Into<String>) -> Self {
        Self {
            package: package.into(),
            task: task.into(),
        }
    }

    pub fn full_name(&self) -> String {
        self.to_string()
    }
}

impl std::fmt::Display for QueryTaskId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}#{}", self.package, self.task)
    }
}

/// A boundary violation projected into the data needed by the query schema.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BoundaryDiagnostic {
    pub message: String,
    pub reason: Option<String>,
    pub path: Option<String>,
    pub import: Option<String>,
    pub start: Option<usize>,
    pub end: Option<usize>,
}

pub type BoundariesFuture<'a> =
    Pin<Box<dyn Future<Output = Result<Vec<BoundaryDiagnostic>, Error>> + Send + 'a>>;

/// A task's hash, as a dry-run summary reports it.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct QueryTaskHash {
    /// The task hash, or `None` when hashing waits until execution.
    pub hash: Option<String>,
    /// Why the hash waits until execution, when it does.
    pub hash_reason: Option<String>,
}

pub type TaskHashesFuture<'a> = Pin<
    Box<dyn Future<Output = Result<Arc<HashMap<QueryTaskId, QueryTaskHash>>, Error>> + Send + 'a>,
>;

/// Inputs from the resolved run, never reconstructed from the query process.
pub struct TestTraceContext<'a> {
    pub config: &'a turbopath::AbsoluteSystemPath,
    pub cache_dir: turbopath::AbsoluteSystemPathBuf,
    pub probe_env: turborepo_repository::toolchain::ProbeEnv,
    /// `cacheMaxAge` for evicting the trace graph's caches after selection.
    pub cache_max_age: Option<std::time::Duration>,
    /// `cacheMaxSize` for evicting the trace graph's caches after selection.
    pub cache_max_size: Option<u64>,
}

/// The interface that the query layer requires from a run context.
///
/// Repository data is exposed through `Workspace`, while engine data is
/// projected into task IDs, definitions, and graph traversals. This keeps the
/// engine's built-state type and graph implementation out of the interface.
pub trait QueryRun: Send + Sync + 'static {
    fn workspace(&self) -> &Workspace;

    fn test_trace_context(&self) -> Option<TestTraceContext<'_>> {
        None
    }

    /// Package labels from the package's loaded turbo.json, not task labels.
    /// Returns an empty list when no configuration or tags can be loaded.
    fn package_tags(&self, package: &PackageName) -> Vec<String>;

    fn task_ids(&self) -> Vec<QueryTaskId>;
    fn task_ids_for_package(&self, package: &str) -> Vec<QueryTaskId>;
    fn task_definition(&self, task_id: &QueryTaskId) -> Option<&TaskDefinition>;
    fn task_dependencies(&self, task_id: &QueryTaskId) -> Vec<QueryTaskId>;
    fn task_dependents(&self, task_id: &QueryTaskId) -> Vec<QueryTaskId>;
    fn transitive_task_dependencies(&self, task_id: &QueryTaskId) -> Vec<QueryTaskId>;
    fn transitive_task_dependents(&self, task_id: &QueryTaskId) -> Vec<QueryTaskId>;
    fn collect_task_dependencies(&self, task_ids: &HashSet<QueryTaskId>) -> HashSet<QueryTaskId>;
    fn collect_task_dependents(&self, task_ids: &HashSet<QueryTaskId>) -> HashSet<QueryTaskId>;

    fn calculate_affected_packages(
        &self,
        base: Option<String>,
        head: Option<String>,
    ) -> Result<HashMap<PackageName, PackageInclusionReason>, AffectedPackagesError>;

    /// Returns the set of files that changed between two git refs.
    /// Used by `affectedTasks` to match changed files against task input globs.
    fn changed_files(
        &self,
        base: Option<&str>,
        head: Option<&str>,
    ) -> Result<turborepo_types::TaskInputChanges, AffectedPackagesError>;

    /// Matches changed files against task inputs without exposing the engine.
    fn match_tasks_against_changed_files(
        &self,
        changed_files: &turborepo_types::TaskInputChanges,
    ) -> Result<HashMap<QueryTaskId, String>, AffectedPackagesError>;

    /// Every task's hash in the Task Graph, keyed by task identity, matching
    /// the hashes a dry-run summary reports. Computed at most once per run.
    fn task_hashes(&self) -> TaskHashesFuture<'_>;

    fn check_boundaries(&self, show_progress: bool) -> BoundariesFuture<'_>;
}

/// Why the affected-package calculation could not finish.
#[derive(Debug, Error, miette::Diagnostic)]
pub enum AffectedPackagesError {
    /// Package selection could not be resolved.
    #[error(transparent)]
    Selection(Box<turborepo_scope::ResolutionError>),
    /// A filter named a package in an ecosystem whose workspace support is
    /// disabled. `help` is that ecosystem's opt-in diagnostic.
    #[error("No package found with name '{name}' in workspace")]
    #[diagnostic(help("{help}"))]
    PackageInDisabledEcosystem { name: String, help: String },
    /// Source control change detection failed.
    #[error(transparent)]
    Scm(Box<turborepo_scm::Error>),
    /// An engine task could not be matched against the changed files.
    #[error(transparent)]
    Affectedness(Box<turborepo_task_graph::AffectednessError>),
}

impl From<turborepo_scope::ResolutionError> for AffectedPackagesError {
    fn from(error: turborepo_scope::ResolutionError) -> Self {
        Self::Selection(Box::new(error))
    }
}

impl From<turborepo_scm::Error> for AffectedPackagesError {
    fn from(error: turborepo_scm::Error) -> Self {
        Self::Scm(Box::new(error))
    }
}

impl From<turborepo_task_graph::AffectednessError> for AffectedPackagesError {
    fn from(error: turborepo_task_graph::AffectednessError) -> Self {
        Self::Affectedness(Box::new(error))
    }
}

/// Why a run's inputs or task hashes could not be calculated.
#[derive(Debug, Error)]
pub enum TaskHashError {
    #[error(transparent)]
    TaskHash(Box<turborepo_task_hash::Error>),
    #[error(transparent)]
    GlobalHash(Box<turborepo_task_hash::global_hash::Error>),
    #[error(transparent)]
    Env(Box<turborepo_env::Error>),
    #[error("Task Graph is missing an entry for a task being hashed")]
    MissingTaskGraphEntry,
    #[error("File hash task did not complete")]
    FileHashTaskIncomplete,
    #[error("Internal dependency hash task did not complete")]
    InternalDepsTaskIncomplete,
    #[error("Global file hash task did not complete")]
    GlobalFileHashTaskIncomplete,
}

impl From<turborepo_task_hash::Error> for TaskHashError {
    fn from(error: turborepo_task_hash::Error) -> Self {
        Self::TaskHash(Box::new(error))
    }
}

impl From<turborepo_task_hash::global_hash::Error> for TaskHashError {
    fn from(error: turborepo_task_hash::global_hash::Error) -> Self {
        Self::GlobalHash(Box::new(error))
    }
}

impl From<turborepo_env::Error> for TaskHashError {
    fn from(error: turborepo_env::Error) -> Self {
        Self::Env(Box::new(error))
    }
}

#[derive(Error, Debug, miette::Diagnostic)]
pub enum Error {
    #[error(transparent)]
    Boundaries(Box<turborepo_boundaries::Error>),
    #[error("Failed to start GraphQL server.")]
    Server {
        operation: &'static str,
        #[source]
        source: io::Error,
    },
    #[error(transparent)]
    Path(#[from] turbopath::PathError),
    #[error("Failed to calculate affected packages: {0}")]
    #[diagnostic(transparent)]
    AffectedPackages(#[from] AffectedPackagesError),
    #[error("Failed to calculate task hashes: {0}")]
    TaskHash(#[from] TaskHashError),
    #[error(transparent)]
    SignalListener(#[from] turborepo_signals::listeners::Error),
    #[error("No signal handler.")]
    NoSignalHandler,
    #[error("File `{0}` not found.")]
    FileNotFound(String),
    #[error("File `{0}` is outside the repository root.")]
    FileOutsideRepository(String),
    #[error("Package not found: {0}")]
    PackageNotFound(PackageName),
    #[error("Failed to serialize result: {0}")]
    Serde(#[from] serde_json::Error),
    #[error("Failed to parse file: {0}")]
    Parse(String),
    #[error("Failed to determine affected tasks.")]
    AffectedTasks,
}

/// An error with optional source location information from a GraphQL query.
pub struct QueryErrorLocation {
    pub message: String,
    pub line: Option<usize>,
    pub column: Option<usize>,
}

/// The result of executing a GraphQL query.
pub struct QueryResult {
    pub result_json: String,
    pub errors: Vec<QueryErrorLocation>,
}

/// The standard GraphQL introspection query used by `turbo query --schema`.
pub const SCHEMA_QUERY: &str = include_str!("schema_query.graphql");

/// A package as the typed package queries report it to `turbo ls`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct QueryPackage {
    pub name: String,
    pub path: String,
}

/// One task of a package in the typed `turbo ls <package>` result.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct QueryPackageTask {
    pub name: String,
    pub command: Option<String>,
}

/// Task and relationship details for one package in `turbo ls <package>`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct QueryPackageDetail {
    pub name: String,
    pub path: String,
    pub tasks: Vec<QueryPackageTask>,
    pub all_dependencies: Vec<String>,
    pub all_dependents: Vec<String>,
}

/// Inputs for the typed `turbo query affected` collections.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct AffectedQueryRequest {
    pub base: Option<String>,
    pub head: Option<String>,
    pub packages: Vec<String>,
    pub tasks: Vec<String>,
}

/// Abstraction over the query execution layer.
///
/// `turborepo-run` uses this trait to dispatch query operations without
/// depending on `turborepo-query` directly. The concrete implementation
/// lives in the binary crate, which depends on `turborepo-cli`,
/// `turborepo-run`, and `turborepo-query`.
///
/// [`QueryServer::execute_query`] answers GraphQL documents supplied by the
/// user, while the typed methods answer the CLI's built-in query commands.
pub trait QueryServer: Send + Sync {
    /// Execute a single GraphQL query and return the result as JSON.
    ///
    /// `variables_json` is an optional JSON string of query variables.
    fn execute_query<'a>(
        &'a self,
        run: Arc<dyn QueryRun>,
        query: &'a str,
        variables_json: Option<&'a str>,
    ) -> Pin<Box<dyn Future<Output = Result<QueryResult, Error>> + Send + 'a>>;

    /// Start an interactive GraphiQL server on localhost.
    ///
    /// Blocks until the signal handler fires. Opens the browser automatically.
    fn run_query_server(
        &self,
        run: Arc<dyn QueryRun>,
        signal: turborepo_signals::SignalHandler,
    ) -> Pin<Box<dyn Future<Output = Result<(), Error>> + Send + '_>>;

    /// Answer `turbo query affected --packages` from the resolved run.
    fn affected_packages(
        &self,
        run: Arc<dyn QueryRun>,
        request: AffectedQueryRequest,
    ) -> Result<QueryResult, Error>;

    /// Answer `turbo query affected` tasks from the resolved run.
    fn affected_tasks(
        &self,
        run: Arc<dyn QueryRun>,
        request: AffectedQueryRequest,
    ) -> Result<QueryResult, Error>;

    /// List every queryable package for `turbo ls`.
    fn list_packages(&self, run: Arc<dyn QueryRun>) -> Result<Vec<QueryPackage>, Error>;

    /// Return task and relationship details for the named packages, in order.
    fn package_details(
        &self,
        run: Arc<dyn QueryRun>,
        packages: Vec<String>,
    ) -> Result<Vec<QueryPackageDetail>, Error>;
}

const _: () = {
    fn _assert_query_run_object_safe(_: &dyn QueryRun) {}
    fn _assert_query_server_object_safe(_: &dyn QueryServer) {}
};

#[cfg(test)]
mod task_identity_tests;

#[cfg(test)]
mod tests {
    use miette::Diagnostic;
    use turbopath::{AbsoluteSystemPathBuf, PathError};
    use turborepo_repository::package_graph::PackageName;
    use turborepo_scope::ResolutionError;
    use turborepo_task_graph::AffectednessError;

    use super::{AffectedPackagesError, Error, TaskHashError};

    fn test_root() -> AbsoluteSystemPathBuf {
        let root = if cfg!(windows) { "C:/repo" } else { "/repo" };
        AbsoluteSystemPathBuf::new(root).expect("test path is absolute")
    }

    #[test]
    fn affected_packages_errors_keep_their_display_text() {
        let selection = Error::AffectedPackages(AffectedPackagesError::from(
            ResolutionError::NoPackagesMatched,
        ));
        assert_eq!(
            selection.to_string(),
            "Failed to calculate affected packages: No packages matched the provided filter"
        );

        let scm = Error::AffectedPackages(AffectedPackagesError::from(
            turborepo_scm::Error::InvalidGitRef("--all".to_string()),
        ));
        assert_eq!(
            scm.to_string(),
            "Failed to calculate affected packages: Invalid git ref `--all`: refs must not begin \
             with `-`"
        );

        let affectedness = Error::AffectedPackages(AffectedPackagesError::from(
            AffectednessError::UnknownTaskPackage(PackageName::from("missing")),
        ));
        assert_eq!(
            affectedness.to_string(),
            "Failed to calculate affected packages: engine task refers to unknown package missing"
        );
    }

    #[test]
    fn affected_packages_error_forwards_the_disabled_ecosystem_help() {
        let error = Error::AffectedPackages(AffectedPackagesError::PackageInDisabledEcosystem {
            name: "api".to_string(),
            help: "enable experimentalGoWorkspaces".to_string(),
        });

        assert_eq!(
            error.to_string(),
            "Failed to calculate affected packages: No package found with name 'api' in workspace"
        );
        assert_eq!(
            Diagnostic::help(&error)
                .map(|help| help.to_string())
                .as_deref(),
            Some("enable experimentalGoWorkspaces")
        );
    }

    #[test]
    fn task_hash_errors_keep_their_display_text() {
        let cycle = Error::TaskHash(TaskHashError::from(
            turborepo_task_hash::Error::TaskGraphCycle,
        ));
        assert_eq!(
            cycle.to_string(),
            "Failed to calculate task hashes: The task graph contains a cycle."
        );

        let global = Error::TaskHash(TaskHashError::from(
            turborepo_task_hash::global_hash::Error::Path(PathError::MalformedPath(
                "bad".to_string(),
            )),
        ));
        assert_eq!(
            global.to_string(),
            "Failed to calculate task hashes: path is malformed: bad"
        );

        let incomplete = Error::TaskHash(TaskHashError::MissingTaskGraphEntry);
        assert_eq!(
            incomplete.to_string(),
            "Failed to calculate task hashes: Task Graph is missing an entry for a task being \
             hashed"
        );
    }

    #[test]
    fn boundaries_errors_keep_their_display_text() {
        let root = test_root();
        let error = Error::Boundaries(Box::new(turborepo_boundaries::Error::FileNotFound(
            root.clone(),
        )));
        assert_eq!(error.to_string(), format!("failed to read file: {root}"));
    }
}
