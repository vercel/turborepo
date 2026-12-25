use std::{collections::BinaryHeap, sync::Arc};

use miette::{Diagnostic, NamedSource, SourceSpan};
use thiserror::Error;
use turborepo_repository::package_graph::{PackageGraph, PackageName};
use turborepo_task_id::TaskId;
use turborepo_types::{TaskCommandOverride, TaskDefinition, UIMode};

use crate::{Built, TaskGraph, TaskNode};

/// Maximum number of individual validation errors retained by
/// [`TaskGraph::validate`].
const MAX_VALIDATION_ERRORS: usize = 50;

/// Maximum aggregate byte size of owned string fields retained across
/// validation errors before truncating.
const MAX_VALIDATION_ERROR_BYTES: usize = 64 * 1024;

#[derive(Debug, Error, Diagnostic, PartialEq, PartialOrd, Eq, Ord)]
pub enum ValidateError {
    #[error("Cannot find task definition for {task_id} in package {package_name}")]
    MissingTask {
        task_id: String,
        package_name: String,
    },
    #[error("Cannot find package {package}")]
    MissingPackageJson { package: String },
    #[error("\"{persistent_task}\" is a persistent task, \"{dependant}\" cannot depend on it")]
    DependencyOnPersistentTask {
        persistent_task: String,
        dependant: String,
        #[label("persistent task")]
        span: Option<SourceSpan>,
        #[source_code]
        text: NamedSource<Arc<str>>,
    },
    #[error(
        "You have {persistent_count} persistent tasks but `turbo` is configured for concurrency \
         of {concurrency}. Set `--concurrency` to at least {} or configure `\"concurrency\"` \
         in `turbo.json`", persistent_count+1
    )]
    PersistentTasksExceedConcurrency {
        persistent_count: u32,
        concurrency: u32,
    },
    #[error(
        "Cannot run interactive task \"{task}\" without Terminal UI. Set `\"ui\": \"tui\"` in \
         `turbo.json`, use the `--ui=tui` flag, or set `TURBO_UI=true` as an environment variable."
    )]
    InteractiveNeedsUI { task: String },
    #[error("Additional validation errors omitted (showing first {shown}).")]
    AdditionalErrorsOmitted { shown: usize },
}

impl ValidateError {
    fn retained_bytes(&self) -> usize {
        match self {
            Self::MissingTask {
                task_id,
                package_name,
            } => task_id.len() + package_name.len(),
            Self::MissingPackageJson { package } => package.len(),
            Self::DependencyOnPersistentTask {
                persistent_task,
                dependant,
                text,
                ..
            } => persistent_task.len() + dependant.len() + text.name().len(),
            Self::PersistentTasksExceedConcurrency { .. } => 0,
            Self::InteractiveNeedsUI { task } => task.len(),
            Self::AdditionalErrorsOmitted { .. } => 0,
        }
    }
}

struct ValidationErrors {
    errors: Vec<ValidateError>,
    retained_bytes: usize,
    max_errors: usize,
    max_bytes: usize,
    truncated: bool,
}

impl ValidationErrors {
    fn new(max_errors: usize, max_bytes: usize) -> Self {
        Self {
            errors: Vec::new(),
            retained_bytes: 0,
            max_errors,
            max_bytes,
            truncated: false,
        }
    }

    fn is_truncated(&self) -> bool {
        self.truncated
    }

    fn remaining_slots(&self) -> usize {
        self.max_errors.saturating_sub(self.errors.len())
    }

    fn mark_truncated(&mut self) {
        self.truncated = true;
    }

    fn push(&mut self, error: ValidateError) -> bool {
        if self.truncated || self.errors.len() >= self.max_errors {
            self.truncated = true;
            return false;
        }

        let error_bytes = error.retained_bytes();
        if !self.errors.is_empty()
            && self.retained_bytes.saturating_add(error_bytes) > self.max_bytes
        {
            self.truncated = true;
            return false;
        }

        self.retained_bytes = self.retained_bytes.saturating_add(error_bytes);
        self.errors.push(error);
        true
    }

    fn finish(mut self) -> Result<(), Vec<ValidateError>> {
        if self.errors.is_empty() && !self.truncated {
            return Ok(());
        }

        self.errors.sort();
        if self.truncated {
            let shown = self.errors.len();
            let notice = ValidateError::AdditionalErrorsOmitted { shown };
            self.errors.push(notice);
        }
        Err(self.errors)
    }
}

/// Returns whether a task resolves to a runnable command.
pub fn task_has_command(
    engine: &TaskGraph<Built, TaskDefinition>,
    package_graph: &PackageGraph,
    task: &TaskId<'static>,
) -> bool {
    if task.task() == "proxy" {
        return true;
    }

    let Some(context) = package_graph.package_task_context(&PackageName::from(task.package()))
    else {
        return false;
    };

    match engine
        .task_definition(task)
        .and_then(|definition| definition.command.as_ref())
    {
        Some(TaskCommandOverride::Argv(_)) => true,
        Some(TaskCommandOverride::OptOut) => false,
        None => context.native_tasks().defines(task.task()),
    }
}

/// Returns whether a task participates in its package's native task catalog.
pub fn task_participates(
    engine: &TaskGraph<Built, TaskDefinition>,
    package_graph: &PackageGraph,
    task: &TaskId<'static>,
) -> bool {
    let Some(context) = package_graph.package_task_context(&PackageName::from(task.package()))
    else {
        return false;
    };

    match engine
        .task_definition(task)
        .and_then(|definition| definition.command.as_ref())
    {
        Some(TaskCommandOverride::Argv(_)) => true,
        Some(TaskCommandOverride::OptOut) => false,
        None => context.native_tasks().participates(task.task()),
    }
}

impl TaskGraph<Built, TaskDefinition> {
    /// Returns all tasks that have a command to run.
    pub fn tasks_with_command(&self, package_graph: &PackageGraph) -> Vec<String> {
        self.tasks()
            .filter_map(|node| match node {
                TaskNode::Root => None,
                TaskNode::Task(task) => Some(task),
            })
            .filter(|task| {
                // Ask the native-task catalog whether the task resolves to a
                // runnable command — the same authority execution uses. A
                // resolved `command` override is authoritative in both
                // directions: an argv executes even where the catalog defines
                // nothing, and an opt-out never executes even where it does.
                task_has_command(self, package_graph, task)
            })
            .map(ToString::to_string)
            .collect()
    }

    /// Validates the engine against a package graph and execution settings.
    pub fn validate(
        &self,
        package_graph: &PackageGraph,
        concurrency: u32,
        ui_mode: UIMode,
        will_execute_tasks: bool,
    ) -> Result<(), Vec<ValidateError>> {
        self.validate_with_limits(
            package_graph,
            concurrency,
            ui_mode,
            will_execute_tasks,
            MAX_VALIDATION_ERRORS,
            MAX_VALIDATION_ERROR_BYTES,
        )
    }

    fn validate_with_limits(
        &self,
        package_graph: &PackageGraph,
        concurrency: u32,
        ui_mode: UIMode,
        will_execute_tasks: bool,
        max_errors: usize,
        max_error_bytes: usize,
    ) -> Result<(), Vec<ValidateError>> {
        let mut persistent_count = 0u32;
        let mut validation_errors = ValidationErrors::new(max_errors, max_error_bytes);

        for node_index in self.task_graph().node_indices() {
            match self.validate_node(node_index, package_graph) {
                Ok(true) => persistent_count += 1,
                Ok(false) => (),
                Err(error) => {
                    if !validation_errors.push(error) {
                        break;
                    }
                }
            }
        }

        // there must always be at least one concurrency 'slot' available for
        // non-persistent tasks otherwise we get race conditions
        if !validation_errors.is_truncated()
            && will_execute_tasks
            && persistent_count >= concurrency
        {
            validation_errors.push(ValidateError::PersistentTasksExceedConcurrency {
                persistent_count,
                concurrency,
            });
        }

        if !validation_errors.is_truncated() && will_execute_tasks {
            validate_interactive(self, ui_mode, &mut validation_errors);
        }

        validation_errors.finish()
    }

    #[allow(clippy::expect_used)]
    fn validate_node(
        &self,
        node_index: petgraph::graph::NodeIndex,
        package_graph: &PackageGraph,
    ) -> Result<bool, ValidateError> {
        let task_node = self
            .task_graph()
            .node_weight(node_index)
            .expect("graph should contain weight for node index");
        let TaskNode::Task(task_id) = task_node else {
            // No need to check the root node if that's where we are.
            return Ok(false);
        };

        for dep_index in self
            .task_graph()
            .neighbors_directed(node_index, petgraph::Direction::Outgoing)
        {
            let dep_node = self
                .task_graph()
                .node_weight(dep_index)
                .expect("index comes from iterating the graph and must be present");
            let TaskNode::Task(dep_id) = dep_node else {
                // No need to check the root node
                continue;
            };

            let Some(task_definition) = self.task_definition(dep_id) else {
                return Err(ValidateError::MissingTask {
                    task_id: dep_id.to_string(),
                    package_name: dep_id.package().to_string(),
                });
            };

            let package_name = PackageName::from(dep_id.package());
            let Some(_dep_context) = package_graph.package_task_context(&package_name) else {
                return Err(ValidateError::MissingPackageJson {
                    package: dep_id.package().to_string(),
                });
            };
            if task_definition.persistent && task_has_command(self, package_graph, dep_id) {
                let (span, text) = self
                    .task_locations()
                    .get(dep_id)
                    .map(|spanned| spanned.span_and_shared_text("turbo.json"))
                    .unwrap_or_else(|| (None, NamedSource::new("", Arc::<str>::from(""))));

                return Err(ValidateError::DependencyOnPersistentTask {
                    persistent_task: dep_id.to_string(),
                    dependant: task_id.to_string(),
                    span,
                    text,
                });
            }
        }

        // check if the package for the task defines an executable native task
        let package_name = PackageName::from(task_id.package().to_string());
        let Some(_context) = package_graph.package_task_context(&package_name) else {
            return Err(ValidateError::MissingPackageJson {
                package: task_id.package().to_string(),
            });
        };

        let package_has_task = task_has_command(self, package_graph, task_id);

        let task_is_persistent = self
            .task_definition(task_id)
            .is_some_and(|task_def| task_def.persistent);

        Ok(task_is_persistent && package_has_task)
    }
}

// Validates that UI is setup if any interactive tasks will be executed
fn validate_interactive(
    engine: &TaskGraph<Built, TaskDefinition>,
    ui_mode: UIMode,
    validation_errors: &mut ValidationErrors,
) {
    // If experimental_ui is being used, then we don't need check for interactive
    // tasks
    if matches!(ui_mode, UIMode::Tui) {
        return;
    }
    let remaining = validation_errors.remaining_slots();
    if remaining == 0 {
        if engine
            .task_definitions()
            .values()
            .any(|def| def.interactive)
        {
            validation_errors.mark_truncated();
        }
        return;
    }

    // Retain the lexicographically smallest interactive task IDs so capped
    // diagnostics do not depend on HashMap iteration order.
    let mut smallest = BinaryHeap::with_capacity(remaining.min(engine.task_definitions().len()));
    let mut overflowed = false;
    for (task, definition) in engine.task_definitions() {
        if !definition.interactive {
            continue;
        }
        if smallest.len() < remaining {
            smallest.push(task);
        } else {
            overflowed = true;
            if smallest.peek().is_some_and(|largest| task < *largest) {
                smallest.pop();
                smallest.push(task);
            }
        }
    }

    for task in smallest.into_sorted_vec() {
        let error = ValidateError::InteractiveNeedsUI {
            task: task.to_string(),
        };
        if !validation_errors.push(error) {
            return;
        }
    }
    if overflowed {
        validation_errors.mark_truncated();
    }
}

#[cfg(test)]
mod test {
    use std::collections::BTreeMap;

    use turbopath::AbsoluteSystemPath;
    use turborepo_errors::Spanned;
    use turborepo_repository::{
        bootstrap::Registry,
        discovery::{DiscoveryResponse, PackageDiscovery, WorkspaceData},
        package_graph::PackageGraph,
        package_json::PackageJson,
        toolchain::ToolchainId,
    };

    use super::*;
    use crate::Building;

    type TaskDefinitionEngine<S = Built> = TaskGraph<S, TaskDefinition>;

    struct DummyDiscovery(turbopath::AbsoluteSystemPathBuf);

    impl PackageDiscovery for DummyDiscovery {
        async fn discover_packages(
            &self,
        ) -> Result<
            turborepo_repository::discovery::DiscoveryResponse,
            turborepo_repository::discovery::Error,
        > {
            // our workspace has three packages, two of which have a build script
            let workspaces = [("a", true), ("b", true), ("c", false)]
                .into_iter()
                .map(|(name, had_build)| {
                    let path = &self.0;
                    let package_json = path.join_component(&format!("{}.json", name));

                    let scripts = if had_build {
                        BTreeMap::from_iter([
                            ("build".to_string(), Spanned::new("echo built!".to_string())),
                            (
                                "dev".to_string(),
                                Spanned::new("echo running dev!".to_string()),
                            ),
                        ])
                    } else {
                        BTreeMap::default()
                    };

                    let package = PackageJson {
                        name: Some(Spanned::new(name.to_string())),
                        scripts,
                        ..Default::default()
                    };

                    let file = std::fs::File::create(package_json.as_std_path()).unwrap();
                    serde_json::to_writer(file, &package).unwrap();

                    WorkspaceData::new(package_json, None).unwrap()
                })
                .collect();

            Ok(DiscoveryResponse {
                package_manager: turborepo_repository::package_manager::PackageManager::Pnpm,
                workspaces,
            })
        }

        async fn discover_packages_blocking(
            &self,
        ) -> Result<
            turborepo_repository::discovery::DiscoveryResponse,
            turborepo_repository::discovery::Error,
        > {
            self.discover_packages().await
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_tasks_with_command_asks_toolchains() {
        // The TUI task list must come from the same authority execution
        // uses: the package's toolchain. JS packages resolve via
        // package.json scripts; Cargo packages resolve via the toolchain's
        // verb tables — no scripts anywhere.
        let tmp = tempfile::TempDir::with_prefix("tasks_with_command").unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();

        // A minimal Cargo workspace with one binary crate.
        root.join_component("Cargo.toml")
            .create_with_contents(
                "[workspace]\nmembers = [\"crates/*\"]\nresolver = \
                 \"2\"\n\n[workspace.metadata]\nname = \"acme\"\n",
            )
            .unwrap();
        let crate_dir = root.join_components(&["crates", "my-crate"]);
        crate_dir.join_component("src").create_dir_all().unwrap();
        crate_dir
            .join_component("Cargo.toml")
            .create_with_contents(
                "[package]\nname = \"my-crate\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            )
            .unwrap();
        crate_dir
            .join_components(&["src", "main.rs"])
            .create_with_contents("fn main() {}\n")
            .unwrap();
        root.join_component("Cargo.lock")
            .create_with_contents(
                "version = 4\n\n[[package]]\nname = \"my-crate\"\nversion = \"0.1.0\"\n",
            )
            .unwrap();

        let mut engine: TaskDefinitionEngine<Building> = TaskGraph::new();
        for (package, task) in [
            // JS package with a build script (DummyDiscovery gives "a" one).
            ("a", "build"),
            // JS package without any scripts.
            ("c", "build"),
            // The synthetic Cargo workspace package.
            ("acme", "test"),
            // A binary crate.
            ("my-crate", "build"),
        ] {
            let task_id = TaskId::new(package, task);
            engine.get_index(&task_id);
            engine.add_definition(task_id, TaskDefinition::default());
        }
        let engine = engine.seal();

        let graph = PackageGraph::builder(root, PackageJson::default())
            .with_package_discovery(DummyDiscovery(
                turbopath::AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap(),
            ))
            .with_bootstrap_registry(&Registry::new([ToolchainId::RUST]))
            .build()
            .await
            .unwrap();

        let mut tasks = engine.tasks_with_command(&graph);
        tasks.sort();
        // "c#build" is absent: no script defines it. Both Cargo tasks are
        // present without any package.json involvement.
        assert_eq!(tasks, vec!["a#build", "acme#test", "my-crate#build"]);
    }

    #[tokio::test]
    async fn command_overrides_are_authoritative() {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        let mut engine: TaskDefinitionEngine<Building> = TaskGraph::new();

        let argv = TaskId::new("c", "custom");
        let opt_out = TaskId::new("a", "build");
        let native = TaskId::new("a", "dev");
        for (task, command) in [
            (
                argv.clone(),
                Some(TaskCommandOverride::Argv(vec!["custom".to_string()])),
            ),
            (opt_out.clone(), Some(TaskCommandOverride::OptOut)),
            (native.clone(), None),
        ] {
            engine.get_index(&task);
            engine.add_definition(
                task,
                TaskDefinition {
                    command,
                    ..Default::default()
                },
            );
        }
        let engine = engine.seal();
        let graph = PackageGraph::builder(root, PackageJson::default())
            .with_package_discovery(DummyDiscovery(
                turbopath::AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap(),
            ))
            .build()
            .await
            .unwrap();

        assert!(task_has_command(&engine, &graph, &argv));
        assert!(task_participates(&engine, &graph, &argv));
        assert!(!task_has_command(&engine, &graph, &opt_out));
        assert!(!task_participates(&engine, &graph, &opt_out));
        assert!(task_has_command(&engine, &graph, &native));
        assert!(task_participates(&engine, &graph, &native));
    }

    #[tokio::test]
    async fn issue_4291() {
        // we had an issue where our engine validation would reject running persistent
        // tasks if the number of _total packages_ exceeded the concurrency limit,
        // rather than the number of package that had that task. in this test, we
        // set up a workspace with three packages, two of which have a persistent build
        // task. we expect concurrency limit 1 to fail, but 2 and 3 to pass.

        let tmp = tempfile::TempDir::with_prefix("issue_4291").unwrap();

        let mut engine: TaskDefinitionEngine<Building> = TaskGraph::new();

        // add two packages with a persistent build task
        for package in ["a", "b"] {
            let task_id = TaskId::new(package, "build");
            engine.get_index(&task_id);
            engine.add_definition(
                task_id,
                TaskDefinition {
                    persistent: true,
                    ..Default::default()
                },
            );
        }

        let engine = engine.seal();

        let graph_builder = PackageGraph::builder(
            AbsoluteSystemPath::from_std_path(tmp.path()).unwrap(),
            PackageJson::default(),
        )
        .with_package_discovery(DummyDiscovery(
            turbopath::AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap(),
        ));

        let graph = graph_builder.build().await.unwrap();

        // if our limit is less than, it should fail
        engine
            .validate(&graph, 1, UIMode::Stream, true)
            .expect_err("not enough");

        // if our limit is less than, it should fail
        engine
            .validate(&graph, 2, UIMode::Stream, true)
            .expect_err("not enough");

        // we have two persistent tasks, and a slot for all other tasks, so this should
        // pass
        engine
            .validate(&graph, 3, UIMode::Stream, true)
            .expect("ok");

        // if our limit is greater, then it should pass
        engine
            .validate(&graph, 4, UIMode::Stream, true)
            .expect("ok");
    }

    #[tokio::test]
    async fn test_interactive_validation() {
        let tmp = tempfile::TempDir::new().unwrap();

        let mut engine: TaskDefinitionEngine<Building> = TaskGraph::new();

        // add two packages with a persistent build task
        for package in ["a", "b"] {
            let task_id = TaskId::new(package, "build");
            engine.get_index(&task_id);
            engine.add_definition(
                task_id,
                TaskDefinition {
                    persistent: true,
                    interactive: true,
                    ..Default::default()
                },
            );
        }

        let engine = engine.seal();

        let graph_builder = PackageGraph::builder(
            AbsoluteSystemPath::from_std_path(tmp.path()).unwrap(),
            PackageJson::default(),
        )
        .with_package_discovery(DummyDiscovery(
            turbopath::AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap(),
        ));

        let graph = graph_builder.build().await.unwrap();

        assert!(engine.validate(&graph, 3, UIMode::Stream, false).is_ok());
        assert!(engine.validate(&graph, 3, UIMode::Stream, true).is_err());
    }

    #[tokio::test]
    async fn test_dry_run_skips_concurrency_validation() {
        let tmp = tempfile::TempDir::new().unwrap();

        let mut engine: TaskDefinitionEngine<Building> = TaskGraph::new();

        // add two packages with a persistent build task
        for package in ["a", "b"] {
            let task_id = TaskId::new(package, "build");
            engine.get_index(&task_id);
            engine.add_definition(
                task_id,
                TaskDefinition {
                    persistent: true,
                    ..Default::default()
                },
            );
        }

        let engine = engine.seal();

        let graph_builder = PackageGraph::builder(
            AbsoluteSystemPath::from_std_path(tmp.path()).unwrap(),
            PackageJson::default(),
        )
        .with_package_discovery(DummyDiscovery(
            turbopath::AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap(),
        ));

        let graph = graph_builder.build().await.unwrap();

        assert!(engine.validate(&graph, 1, UIMode::Stream, false).is_ok());
        assert!(engine.validate(&graph, 1, UIMode::Stream, true).is_err());
    }

    #[tokio::test]
    async fn validation_rejects_dependency_on_persistent_task() {
        let tmp = tempfile::TempDir::new().unwrap();
        let mut engine: TaskDefinitionEngine<Building> = TaskGraph::new();

        let build = TaskId::new("a", "build");
        let dev = TaskId::new("a", "dev");
        let build_idx = engine.get_index(&build);
        let dev_idx = engine.get_index(&dev);
        engine.add_definition(build.clone(), TaskDefinition::default());
        engine.add_definition(
            dev.clone(),
            TaskDefinition {
                persistent: true,
                ..Default::default()
            },
        );
        engine.task_graph_mut().add_edge(build_idx, dev_idx, ());
        engine.connect_to_root(&dev);
        let engine = engine.seal();

        let graph = PackageGraph::builder(
            AbsoluteSystemPath::from_std_path(tmp.path()).unwrap(),
            PackageJson::default(),
        )
        .with_package_discovery(DummyDiscovery(
            turbopath::AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap(),
        ))
        .build()
        .await
        .unwrap();

        let errors = engine
            .validate(&graph, 10, UIMode::Stream, true)
            .expect_err("persistent dependency should be rejected");

        assert!(errors.iter().any(|error| matches!(
            error,
            ValidateError::DependencyOnPersistentTask { persistent_task, dependant, .. }
                if persistent_task == "a#dev" && dependant == "a#build"
        )));
    }

    #[tokio::test]
    async fn validation_allows_dependency_on_persistent_task_without_script() {
        let tmp = tempfile::TempDir::new().unwrap();
        let mut engine: TaskDefinitionEngine<Building> = TaskGraph::new();

        let build = TaskId::new("a", "build");
        let dev = TaskId::new("c", "dev");
        let build_idx = engine.get_index(&build);
        let dev_idx = engine.get_index(&dev);
        engine.add_definition(build.clone(), TaskDefinition::default());
        engine.add_definition(
            dev.clone(),
            TaskDefinition {
                persistent: true,
                ..Default::default()
            },
        );
        engine.task_graph_mut().add_edge(build_idx, dev_idx, ());
        engine.connect_to_root(&dev);
        let engine = engine.seal();

        let graph = PackageGraph::builder(
            AbsoluteSystemPath::from_std_path(tmp.path()).unwrap(),
            PackageJson::default(),
        )
        .with_package_discovery(DummyDiscovery(
            turbopath::AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap(),
        ))
        .build()
        .await
        .unwrap();

        engine.validate(&graph, 10, UIMode::Stream, true).unwrap();
    }

    #[tokio::test]
    async fn validation_shares_source_and_caps_persistent_dependency_errors() {
        let tmp = tempfile::TempDir::new().unwrap();
        let mut engine: TaskDefinitionEngine<Building> = TaskGraph::new();

        let source: Arc<str> = Arc::from(format!(
            r#"{{"tasks":{{"dev":{{"persistent":true}},"pad":"{}"}}}}"#,
            "x".repeat(64 * 1024)
        ));
        let dev = TaskId::new("a", "dev");
        let dev_idx = engine.get_index(&dev);
        engine.add_definition(
            dev.clone(),
            TaskDefinition {
                persistent: true,
                ..Default::default()
            },
        );
        engine.add_task_location(
            dev.clone(),
            Spanned::new(())
                .with_path(Arc::from("turbo.json"))
                .with_range(10..15)
                .with_text(Arc::clone(&source)),
        );
        engine.connect_to_root(&dev);

        for i in 0..(MAX_VALIDATION_ERRORS + 20) {
            let task = TaskId::from_static("a".to_string(), format!("task_{i:03}"));
            let task_idx = engine.get_index(&task);
            engine.add_definition(task, TaskDefinition::default());
            engine.task_graph_mut().add_edge(task_idx, dev_idx, ());
        }
        let engine = engine.seal();

        let graph = PackageGraph::builder(
            AbsoluteSystemPath::from_std_path(tmp.path()).unwrap(),
            PackageJson::default(),
        )
        .with_package_discovery(DummyDiscovery(
            turbopath::AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap(),
        ))
        .build()
        .await
        .unwrap();

        let errors = engine
            .validate(&graph, 10, UIMode::Stream, false)
            .expect_err("persistent dependencies should be rejected");

        let shown = MAX_VALIDATION_ERRORS;
        assert_eq!(errors.len(), shown + 1);
        assert_eq!(
            errors.last(),
            Some(&ValidateError::AdditionalErrorsOmitted { shown })
        );
        assert_eq!(
            errors.last().unwrap().to_string(),
            format!("Additional validation errors omitted (showing first {shown}).")
        );

        let retained = &errors[..shown];
        assert!(retained.windows(2).all(|pair| pair[0] <= pair[1]));
        for error in retained {
            let ValidateError::DependencyOnPersistentTask {
                persistent_task,
                span,
                text,
                ..
            } = error
            else {
                panic!("expected DependencyOnPersistentTask, got {error:?}");
            };
            assert_eq!(persistent_task, "a#dev");
            assert_eq!(*span, Some((10..15).into()));
            assert_eq!(text.name(), "turbo.json");
            assert!(Arc::ptr_eq(&source, text.inner()));
        }
    }

    #[tokio::test]
    async fn validation_does_not_truncate_at_exact_limit() {
        let tmp = tempfile::TempDir::new().unwrap();
        let mut engine: TaskDefinitionEngine<Building> = TaskGraph::new();

        let dev = TaskId::new("a", "dev");
        let dev_idx = engine.get_index(&dev);
        engine.add_definition(
            dev.clone(),
            TaskDefinition {
                persistent: true,
                ..Default::default()
            },
        );
        engine.connect_to_root(&dev);

        for i in 0..MAX_VALIDATION_ERRORS {
            let task = TaskId::from_static("a".to_string(), format!("task_{i:03}"));
            let task_idx = engine.get_index(&task);
            engine.add_definition(task, TaskDefinition::default());
            engine.task_graph_mut().add_edge(task_idx, dev_idx, ());
        }
        let engine = engine.seal();

        let graph = PackageGraph::builder(
            AbsoluteSystemPath::from_std_path(tmp.path()).unwrap(),
            PackageJson::default(),
        )
        .with_package_discovery(DummyDiscovery(
            turbopath::AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap(),
        ))
        .build()
        .await
        .unwrap();

        let errors = engine
            .validate(&graph, 10, UIMode::Stream, false)
            .expect_err("persistent dependencies should be rejected");

        assert_eq!(errors.len(), MAX_VALIDATION_ERRORS);
        for error in &errors {
            let is_omitted = matches!(error, ValidateError::AdditionalErrorsOmitted { .. });
            assert!(!is_omitted);
        }
    }

    #[tokio::test]
    async fn validation_caps_aggregate_error_bytes() {
        let tmp = tempfile::TempDir::new().unwrap();
        let mut engine: TaskDefinitionEngine<Building> = TaskGraph::new();

        let source: Arc<str> = Arc::from(r#"{"tasks":{"dev":{"persistent":true}}}"#);
        let dev = TaskId::new("a", "dev");
        let dev_idx = engine.get_index(&dev);
        engine.add_definition(
            dev.clone(),
            TaskDefinition {
                persistent: true,
                ..Default::default()
            },
        );
        engine.add_task_location(
            dev.clone(),
            Spanned::new(())
                .with_path(Arc::from("turbo.json"))
                .with_range(10..15)
                .with_text(Arc::clone(&source)),
        );
        engine.connect_to_root(&dev);

        for i in 0..3 {
            let task = TaskId::from_static("a".to_string(), format!("task_{i}"));
            let task_idx = engine.get_index(&task);
            engine.add_definition(task, TaskDefinition::default());
            engine.task_graph_mut().add_edge(task_idx, dev_idx, ());
        }
        let engine = engine.seal();

        let graph = PackageGraph::builder(
            AbsoluteSystemPath::from_std_path(tmp.path()).unwrap(),
            PackageJson::default(),
        )
        .with_package_discovery(DummyDiscovery(
            turbopath::AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap(),
        ))
        .build()
        .await
        .unwrap();

        // Each error owns "a#dev" (5) + "a#task_N" (8) + "turbo.json" (10) = 23
        // bytes, so a 32-byte budget retains the first error and omits the
        // rest.
        let errors = engine
            .validate_with_limits(&graph, 10, UIMode::Stream, false, 10, 32)
            .expect_err("persistent dependencies should be rejected");

        assert_eq!(errors.len(), 2);
        let first = &errors[0];
        let is_dep = matches!(first, ValidateError::DependencyOnPersistentTask { .. });
        assert!(is_dep);
        assert_eq!(
            errors[1],
            ValidateError::AdditionalErrorsOmitted { shown: 1 }
        );
    }

    #[tokio::test]
    async fn validation_caps_interactive_errors() {
        let tmp = tempfile::TempDir::new().unwrap();
        let mut engine: TaskDefinitionEngine<Building> = TaskGraph::new();

        for i in 0..(MAX_VALIDATION_ERRORS + 10) {
            let task = TaskId::from_static("a".to_string(), format!("interactive_{i:03}"));
            engine.get_index(&task);
            engine.add_definition(
                task,
                TaskDefinition {
                    interactive: true,
                    ..Default::default()
                },
            );
        }
        let engine = engine.seal();

        let graph = PackageGraph::builder(
            AbsoluteSystemPath::from_std_path(tmp.path()).unwrap(),
            PackageJson::default(),
        )
        .with_package_discovery(DummyDiscovery(
            turbopath::AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap(),
        ))
        .build()
        .await
        .unwrap();

        let errors = engine
            .validate(&graph, 100, UIMode::Stream, true)
            .expect_err("interactive tasks without tui should be rejected");

        let shown = MAX_VALIDATION_ERRORS;
        let expected: Vec<ValidateError> = (0..shown)
            .map(|i| ValidateError::InteractiveNeedsUI {
                task: format!("a#interactive_{i:03}"),
            })
            .collect();
        assert_eq!(errors.len(), shown + 1);
        assert_eq!(&errors[..shown], expected.as_slice());
        assert_eq!(
            errors.last(),
            Some(&ValidateError::AdditionalErrorsOmitted { shown })
        );
    }
}
