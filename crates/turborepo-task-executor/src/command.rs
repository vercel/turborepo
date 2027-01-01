//! Command provider infrastructure for task execution.
//!
//! This module provides the trait and factory for creating commands to execute
//! tasks.
#![allow(clippy::disallowed_methods)]

use std::collections::{HashMap, HashSet};

use tracing::debug;
use turbopath::RelativeUnixPath;
use turborepo_env::EnvironmentVariableMap;
use turborepo_microfrontends_config::MicrofrontendsConfigs;
use turborepo_process::Command;
use turborepo_repository::{
    native_tasks::NativeCommandProgram,
    package_graph::{PackageGraph, PackageName, PackageTaskContext, PackageTaskContextKind},
};
use turborepo_task_id::TaskId;
use turborepo_types::{TaskArgs, TaskCommandOverride};

/// Dependency that brings a package its own `microfrontends` proxy binary.
const MICROFRONTENDS_PACKAGE: &str = "@vercel/microfrontends";

/// Whether a microfrontends config path could leave the repository once joined
/// onto a package directory. The path is already a relative unix path, so only
/// its segments can still point outside.
fn config_path_escapes_repository(path: &RelativeUnixPath) -> bool {
    path.as_str().contains('\\')
        || path.as_str().split('/').any(|component| component == "..")
        || path
            .as_str()
            .split('/')
            .next()
            .is_some_and(|component| component.contains(':'))
}

fn apply_environment(cmd: &mut Command, environment: &EnvironmentVariableMap) {
    cmd.env_clear();
    cmd.envs(environment.iter());
}

/// Trait for providing commands to execute tasks.
///
/// Implementors of this trait are responsible for determining how to execute
/// a given task, including:
/// - Finding the appropriate script/binary to run
/// - Setting up the working directory
/// - Configuring environment variables
///
/// # Type Parameters
/// - `E`: The error type returned when command creation fails
///
/// # Implementors
/// - `ToolchainCommandProvider` (resolves commands from the package's immutable
///   native-task catalog: package.json scripts for JavaScript, Cargo verbs for
///   Rust)
/// - `MicroFrontendProxyProvider` in this crate (starts MFE proxy)
pub trait CommandProvider<E> {
    /// Create a command for the given task.
    ///
    /// Returns `Ok(Some(command))` if the provider can handle this task,
    /// `Ok(None)` if this provider doesn't handle this task (allows
    /// fallthrough), or `Err(e)` if an error occurred.
    fn command(
        &self,
        task_id: &TaskId,
        environment: &EnvironmentVariableMap,
    ) -> Result<Option<Command>, E>;

    /// Whether [`CommandProvider::command`] would produce a command for this
    /// task, decided from the repository alone. Which provider handles a task
    /// never depends on the environment, so asking this resolves no binary.
    fn has_command(&self, _task_id: &TaskId) -> bool {
        false
    }
}

/// A collection of command providers.
///
/// Will attempt to find a command from any of the providers it contains.
/// Ordering of the providers matters as the first present command will be
/// returned. Any errors returned by the providers will be immediately returned.
///
/// # Type Parameters
/// - `'a`: Lifetime of the providers
/// - `E`: The error type returned by providers
pub struct CommandFactory<'a, E> {
    providers: Vec<Box<dyn CommandProvider<E> + 'a + Send>>,
}

impl<'a, E> CommandFactory<'a, E> {
    /// Create a new empty command factory.
    pub fn new() -> Self {
        Self {
            providers: Vec::new(),
        }
    }

    /// Add a command provider to this factory.
    ///
    /// Providers are checked in the order they are added.
    pub fn add_provider(&mut self, provider: impl CommandProvider<E> + 'a + Send) -> &mut Self {
        self.providers.push(Box::new(provider));
        self
    }

    /// Get a command for the given task.
    ///
    /// Iterates through providers in order until one returns a command.
    /// Returns `Ok(None)` if no provider can handle the task.
    pub fn command(
        &self,
        task_id: &TaskId,
        environment: &EnvironmentVariableMap,
    ) -> Result<Option<Command>, E> {
        for provider in self.providers.iter() {
            let cmd = provider.command(task_id, environment)?;
            if cmd.is_some() {
                return Ok(cmd);
            }
        }
        Ok(None)
    }

    /// Whether [`CommandFactory::command`] could produce a command for this
    /// task, without resolving one.
    pub fn has_command(&self, task_id: &TaskId) -> bool {
        self.providers
            .iter()
            .any(|provider| provider.has_command(task_id))
    }
}

impl<'a, E> Default for CommandFactory<'a, E> {
    fn default() -> Self {
        Self::new()
    }
}

/// Error type for package graph command provider operations.
#[derive(Debug, thiserror::Error)]
pub enum CommandProviderError {
    #[error("Cannot find package {package_name} for task {task_id}.")]
    MissingPackage {
        package_name: PackageName,
        task_id: TaskId<'static>,
    },
    #[error("Package {package_name} is not a package.json-backed package execution scope.")]
    InvalidMfePackageContext { package_name: PackageName },
    #[error("Package directory {directory} is outside repository root {repository_root}.")]
    PackageDirectoryOutsideRepository {
        repository_root: String,
        directory: String,
    },
    #[error("Missing microfrontends config path for package {package_name}.")]
    MissingMfeConfigPath { package_name: PackageName },
    #[error("Unsafe microfrontends config path {path} for package {package_name}.")]
    UnsafeMfeConfigPath {
        package_name: PackageName,
        path: String,
    },
    #[error("Microfrontends config path {path} is outside repository root {repository_root}.")]
    MfeConfigOutsideRepository {
        repository_root: String,
        path: String,
    },
    #[error("Microfrontends require a package manager")]
    MissingPackageManager,
    #[error("Unable to find package manager binary: {0}")]
    Which(#[from] which::Error),
    #[error(transparent)]
    NativeTask(#[from] turborepo_repository::toolchain::Error),
}

/// Command provider that resolves commands through the native-task catalog.
///
/// The catalog owns native command templates (JavaScript: package-manager
/// `run <script>`; Cargo: `cargo <verb>` scoped to crate/workspace; uv:
/// `uv <verb>` scoped to package/workspace). This provider adapts the
/// resolved [`TaskCommand`] data into a process command and applies concerns
/// that are not native-task-specific: the task environment, stdin policy,
/// and microfrontends proxy decorations.
#[derive(Debug)]
pub struct ToolchainCommandProvider<'a> {
    package_graph: &'a PackageGraph,
    task_args: TaskArgs<'a>,
    mfe_configs: Option<&'a MicrofrontendsConfigs>,
    /// Resolved `command` overrides by task, from the engine's task
    /// definitions. An argv replaces the native catalog resolution; an
    /// opt-out makes the task an explicit no-op.
    command_overrides: HashMap<TaskId<'static>, TaskCommandOverride>,
    /// The arguments the run adds to the native command of a task, from the
    /// engine's task definitions (`TaskDefinition::added_args`).
    added_args: HashMap<TaskId<'static>, Vec<String>>,
    /// Lazily resolved package-manager binary path for JS framing.
    package_manager_binary: std::sync::OnceLock<Result<std::path::PathBuf, which::Error>>,
    managed_path: bool,
    /// Lazily resolved native tool binary paths keyed by tool name.
    tool_binaries: std::sync::Mutex<HashMap<String, Option<std::path::PathBuf>>>,
}

impl<'a> ToolchainCommandProvider<'a> {
    pub fn new(
        package_graph: &'a PackageGraph,
        task_args: TaskArgs<'a>,
        mfe_configs: Option<&'a MicrofrontendsConfigs>,
        command_overrides: HashMap<TaskId<'static>, TaskCommandOverride>,
    ) -> Self {
        Self {
            package_graph,
            task_args,
            mfe_configs,
            command_overrides,
            added_args: HashMap::new(),
            package_manager_binary: std::sync::OnceLock::new(),
            managed_path: false,
            tool_binaries: std::sync::Mutex::new(HashMap::new()),
        }
    }

    /// The arguments to add to the native commands of these tasks. A task
    /// with a `command` override runs the override as it is.
    pub fn with_added_args(mut self, added_args: HashMap<TaskId<'static>, Vec<String>>) -> Self {
        self.added_args = added_args;
        self
    }

    /// Use the caller's freshly authorized task PATH for managed dispatch only.
    /// Ordinary repositories retain their original process-PATH lookup.
    pub fn with_managed_path(mut self) -> Self {
        self.managed_path = true;
        self
    }

    /// Managed dispatch resolves only through the freshly authorized task
    /// PATH, whose managed bin comes first, and never falls back to the host
    /// PATH. On Windows the managed exports are `.exe` hard links and `.cmd`
    /// forwarders, found through PATHEXT like any other PATH lookup.
    fn lookup(
        &self,
        name: &str,
        environment: &EnvironmentVariableMap,
    ) -> Result<std::path::PathBuf, which::Error> {
        if self.managed_path {
            which::which_in(
                name,
                environment.get("PATH"),
                self.package_graph.repo_root().as_std_path(),
            )
        } else {
            which::which(name)
        }
    }

    fn package_manager_binary(
        &self,
        environment: &EnvironmentVariableMap,
    ) -> Result<Option<&std::path::Path>, CommandProviderError> {
        let Some(package_manager) = self.package_graph.javascript().package_manager() else {
            return Ok(None);
        };
        match self
            .package_manager_binary
            .get_or_init(|| self.lookup(package_manager.command(), environment))
        {
            Ok(path) => Ok(Some(path.as_path())),
            Err(error) => Err(CommandProviderError::Which(*error)),
        }
    }

    /// Native tool binaries stay optional here so the native command resolver
    /// reports missing tools with its own guidance.
    fn tool_binary(
        &self,
        name: &str,
        environment: &EnvironmentVariableMap,
    ) -> Option<std::path::PathBuf> {
        let mut cache = self
            .tool_binaries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(cached) = cache.get(name) {
            return cached.clone();
        }
        let resolved = self.lookup(name, environment).ok();
        cache.insert(name.to_string(), resolved.clone());
        resolved
    }

    fn package_context(
        &self,
        task_id: &TaskId,
    ) -> Result<PackageTaskContext<'_>, CommandProviderError> {
        self.package_graph
            .package_task_context(&PackageName::from(task_id.package()))
            .ok_or_else(|| CommandProviderError::MissingPackage {
                package_name: task_id.package().into(),
                task_id: task_id.clone().into_owned(),
            })
    }
}

impl<'a, E: From<CommandProviderError>> CommandProvider<E> for ToolchainCommandProvider<'a> {
    fn has_command(&self, task_id: &TaskId) -> bool {
        match self.command_overrides.get(task_id) {
            Some(TaskCommandOverride::OptOut | TaskCommandOverride::Aggregate) => false,
            Some(TaskCommandOverride::Argv(argv)) => !argv.is_empty(),
            None => self
                .package_graph
                .package_task_context(&PackageName::from(task_id.package()))
                .and_then(|context| context.native_tasks().get(task_id.task()))
                .is_some_and(|task| task.command().is_some()),
        }
    }

    fn command(
        &self,
        task_id: &TaskId,
        environment: &EnvironmentVariableMap,
    ) -> Result<Option<Command>, E> {
        let package_context = self.package_context(task_id)?;

        // A resolved `command` override is authoritative in both
        // directions: an opt-out is an explicit no-op (same outcome as a
        // missing script), and an argv replaces native-catalog resolution
        // while retaining ecosystem framing.
        let command_override = self.command_overrides.get(task_id);
        let override_command = match command_override {
            Some(TaskCommandOverride::OptOut | TaskCommandOverride::Aggregate) => return Ok(None),
            Some(TaskCommandOverride::Argv(argv)) => Some(argv.as_slice()),
            None => None,
        };

        let spec = if let Some(native_task) = package_context.native_tasks().get(task_id.task()) {
            let (package_manager_binary, tool_binary) = if override_command.is_some() {
                (None, None)
            } else {
                match native_task.command().map(|command| &command.program) {
                    Some(NativeCommandProgram::PackageManager) => {
                        (self.package_manager_binary(environment)?, None)
                    }
                    Some(NativeCommandProgram::Tool(tool)) => {
                        (None, self.tool_binary(tool, environment))
                    }
                    None => (None, None),
                }
            };
            // What the run adds narrows the native command only.
            let added_args = match (override_command, self.added_args.get(task_id)) {
                (None, Some(added_args)) => added_args.as_slice(),
                _ => &[],
            };
            let native_task = if added_args.is_empty() {
                std::borrow::Cow::Borrowed(native_task)
            } else {
                std::borrow::Cow::Owned(native_task.clone().with_added_arguments(added_args))
            };
            turborepo_repository::native_tasks::resolve_task_command(
                &package_context,
                &native_task,
                self.package_graph.javascript().package_manager(),
                package_manager_binary,
                tool_binary.as_deref(),
                self.task_args.args_for_task(task_id),
                override_command,
            )
            .map_err(|error| {
                CommandProviderError::NativeTask(turborepo_repository::toolchain::Error::Failed(
                    Box::new(error),
                ))
            })?
        } else if let Some(override_command) = override_command {
            let serial_group = package_context
                .native_tasks()
                .override_serial_group(override_command);
            turborepo_repository::toolchain::override_task_command(
                &package_context,
                override_command,
                self.task_args.args_for_task(task_id),
                serial_group,
            )
        } else {
            None
        };
        let Some(spec) = spec else {
            return Ok(None);
        };

        let mut cmd = Command::new(spec.program);
        cmd.args(spec.args);
        cmd.current_dir(spec.cwd);
        if let Some(group) = spec.serial_group {
            cmd.serial_group(group);
        }

        apply_environment(&mut cmd, environment);

        // If the task has an associated proxy, then we indicate this to the underlying
        // task via an env var
        if self
            .mfe_configs
            .is_some_and(|mfe_configs| mfe_configs.task_has_mfe_proxy(task_id))
        {
            cmd.env("TURBO_TASK_HAS_MFE_PROXY", "true");
        }
        if let Some(port) = self
            .mfe_configs
            .and_then(|mfe_configs| mfe_configs.dev_task_port(task_id))
        {
            debug!("Found port {port} for {task_id}");
            cmd.env("TURBO_PORT", port.to_string());
        }

        // If this task is using the Turborepo proxy (not @vercel/microfrontends),
        // set the local port value in an env var
        if let Some(mfe_configs) = self.mfe_configs
            && mfe_configs.task_uses_turborepo_proxy(task_id)
            && let Some(port) = mfe_configs.dev_task_port(task_id)
        {
            cmd.env("TURBO_MFE_PORT", port.to_string());
        }

        // We always open stdin and the scheduler will close it depending on task
        // configuration
        cmd.open_stdin();

        Ok(Some(cmd))
    }
}

/// Command provider for microfrontends proxy tasks.
///
/// This provider handles the `proxy` task for microfrontends configurations,
/// creating commands to start the proxy server.
#[derive(Debug)]
pub struct MicroFrontendProxyProvider<'a> {
    package_graph: &'a PackageGraph,
    tasks_in_graph: HashSet<TaskId<'a>>,
    mfe_configs: &'a MicrofrontendsConfigs,
    managed_path: bool,
}

impl<'a> MicroFrontendProxyProvider<'a> {
    /// Creates a new `MicroFrontendProxyProvider`.
    ///
    /// # Arguments
    /// * `package_graph` - The package graph provider
    /// * `tasks_in_graph` - Iterator of tasks that are part of the current
    ///   execution graph
    /// * `micro_frontends_configs` - The microfrontends configuration
    pub fn new<'b>(
        package_graph: &'a PackageGraph,
        tasks_in_graph: impl Iterator<Item = &'b TaskId<'static>>,
        micro_frontends_configs: &'a MicrofrontendsConfigs,
    ) -> Self {
        Self {
            package_graph,
            tasks_in_graph: tasks_in_graph.cloned().collect(),
            mfe_configs: micro_frontends_configs,
            managed_path: false,
        }
    }

    /// Resolve custom proxy launchers from the freshly authorized task PATH.
    /// Ordinary repositories retain their existing process-global lookup.
    pub fn with_managed_path(mut self) -> Self {
        self.managed_path = true;
        self
    }

    fn dev_tasks(&self, task_id: &TaskId) -> Option<&HashMap<TaskId<'static>, String>> {
        if task_id.task() != "proxy" {
            return None;
        }
        self.mfe_configs.get(task_id.package())
    }

    fn package_context(
        &self,
        task_id: &TaskId,
    ) -> Result<PackageTaskContext<'_>, CommandProviderError> {
        self.package_graph
            .package_task_context(&PackageName::from(task_id.package()))
            .ok_or_else(|| CommandProviderError::MissingPackage {
                package_name: task_id.package().into(),
                task_id: task_id.clone().into_owned(),
            })
    }

    fn validated_package_context(
        &self,
        task_id: &TaskId,
    ) -> Result<PackageTaskContext<'_>, CommandProviderError> {
        let context = self.package_context(task_id)?;
        Self::validate_package_context(context)
    }

    fn validate_package_context<'b>(
        context: PackageTaskContext<'b>,
    ) -> Result<PackageTaskContext<'b>, CommandProviderError> {
        let package_directory = context.repository_root().resolve(context.directory());
        if !context.repository_root().contains(&package_directory) {
            return Err(CommandProviderError::PackageDirectoryOutsideRepository {
                repository_root: context.repository_root().to_string(),
                directory: package_directory.to_string(),
            });
        }
        if !matches!(
            context.kind(),
            PackageTaskContextKind::Root | PackageTaskContextKind::Package
        ) || !context.task_contract().is_package_json_scope()
        {
            return Err(CommandProviderError::InvalidMfePackageContext {
                package_name: context.package().clone(),
            });
        }
        Ok(context)
    }
}

impl<'a, E: From<CommandProviderError>> CommandProvider<E> for MicroFrontendProxyProvider<'a> {
    fn has_command(&self, task_id: &TaskId) -> bool {
        if self.dev_tasks(task_id).is_none() {
            return false;
        }
        let Ok(package_context) = self.validated_package_context(task_id) else {
            return false;
        };
        package_context.native_tasks().defines("proxy")
            || self
                .package_graph
                .has_dependency_declaration(package_context.package(), MICROFRONTENDS_PACKAGE)
    }

    fn command(
        &self,
        task_id: &TaskId,
        environment: &EnvironmentVariableMap,
    ) -> Result<Option<Command>, E> {
        debug!(
            "MicroFrontendProxyProvider::command - called for task: {}",
            task_id
        );

        let Some(dev_tasks) = self.dev_tasks(task_id) else {
            debug!(
                "MicroFrontendProxyProvider::command - no dev tasks found for {}",
                task_id
            );
            return Ok(None);
        };

        debug!(
            "MicroFrontendProxyProvider::command - found {} dev tasks for {}",
            dev_tasks.len(),
            task_id
        );

        let package_context = self.validated_package_context(task_id)?;
        let has_custom_proxy = package_context.native_tasks().defines("proxy");

        // Check if package depends on @vercel/microfrontends via declarations.
        let has_mfe_dependency = self
            .package_graph
            .has_dependency_declaration(package_context.package(), MICROFRONTENDS_PACKAGE);

        debug!(
            "MicroFrontendProxyProvider::command - has_custom_proxy: {}, has_mfe_dependency: {}",
            has_custom_proxy, has_mfe_dependency
        );

        let local_apps: Vec<&str> = dev_tasks
            .iter()
            .filter_map(|(task, app_name)| {
                self.tasks_in_graph
                    .contains(task)
                    .then_some(app_name.as_str())
            })
            .collect();
        let package_dir = package_context
            .repository_root()
            .resolve(package_context.directory());
        let mfe_config_path = self
            .mfe_configs
            .config_filename(package_context.package().as_ref())
            .ok_or_else(|| CommandProviderError::MissingMfeConfigPath {
                package_name: package_context.package().clone(),
            })?;
        if config_path_escapes_repository(mfe_config_path) {
            return Err(CommandProviderError::UnsafeMfeConfigPath {
                package_name: package_context.package().clone(),
                path: mfe_config_path.to_string(),
            }
            .into());
        }
        let mfe_path = package_context
            .repository_root()
            .join_unix_path(mfe_config_path);
        if !package_context.repository_root().contains(&mfe_path) {
            return Err(CommandProviderError::MfeConfigOutsideRepository {
                repository_root: package_context.repository_root().to_string(),
                path: mfe_path.to_string(),
            }
            .into());
        }

        let cmd = if has_custom_proxy {
            debug!("MicroFrontendProxyProvider::command - using custom proxy script");
            let package_manager = self
                .package_graph
                .javascript()
                .package_manager()
                .ok_or(CommandProviderError::MissingPackageManager)?;
            let mut proxy_args: Vec<&str> = vec![mfe_path.as_str(), "--names"];
            proxy_args.extend(local_apps);
            let mut args = vec!["run", "proxy"];
            if let Some(sep) = package_manager.arg_separator(&proxy_args) {
                args.push(sep);
            }
            args.extend(proxy_args);

            let program = if self.managed_path {
                let path = environment
                    .get("PATH")
                    .ok_or(which::Error::CannotFindBinaryPath)
                    .map_err(CommandProviderError::from)?;
                which::which_in(
                    package_manager.command(),
                    Some(path),
                    package_context.repository_root(),
                )
            } else {
                which::which(package_manager.command())
            }
            .map_err(CommandProviderError::from)?;
            let mut cmd = Command::new(&program);
            cmd.current_dir(package_dir).args(args).open_stdin();
            apply_environment(&mut cmd, environment);
            Some(cmd)
        } else if has_mfe_dependency {
            debug!("MicroFrontendProxyProvider::command - using @vercel/microfrontends proxy");
            let mut args: Vec<&str> = vec!["proxy", mfe_path.as_str(), "--names"];
            args.extend(local_apps);

            // On Windows, a package manager will rework the binary to be a .cmd extension
            // since that's what Windows needs
            let bin_name = if cfg!(windows) {
                "microfrontends.cmd"
            } else {
                "microfrontends"
            };

            // TODO: leverage package manager to find the local proxy
            let program = package_dir.join_components(&["node_modules", ".bin", bin_name]);
            let mut cmd = Command::new(program.as_std_path());
            cmd.current_dir(package_dir).args(args).open_stdin();
            apply_environment(&mut cmd, environment);
            Some(cmd)
        } else {
            debug!("MicroFrontendProxyProvider::command - using Turborepo built-in proxy");
            // No custom proxy and no @vercel/microfrontends dependency.
            // The Turborepo proxy will be started separately.
            None
        };

        debug!(
            "MicroFrontendProxyProvider::command - returning command: {}",
            if cmd.is_some() { "Some" } else { "None" }
        );

        Ok(cmd)
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::{BTreeMap, HashMap},
        ffi::OsStr,
        fs,
        path::{Path, PathBuf},
    };

    use tempfile::TempDir;
    use turbopath::{AbsoluteSystemPathBuf, AnchoredSystemPath};
    use turborepo_microfrontends::TurborepoMfeConfig as MfeConfig;
    use turborepo_repository::{
        package_json::PackageJson, package_manager::JsPackageManager, toolchain::ToolchainId,
    };
    use turborepo_spanned::Spanned;
    use turborepo_task_id::TaskName;

    use super::*;

    /// The microfrontends configurations a repository with a `web` package and
    /// a repository root proxy would load: both name `docs-app` as their
    /// local application, and the config file sits in `configs/`.
    fn mfe_configs(config_dir: &str) -> MicrofrontendsConfigs {
        let config_for = || {
            let mut config = MfeConfig::from_str(
                r#"{"version":"1","applications":{"docs-app":{"packageName":"docs"}}}"#,
                "microfrontends.json",
            )
            .unwrap();
            config.set_path(AnchoredSystemPath::new(config_dir).unwrap());
            config
        };
        MicrofrontendsConfigs::from_configs(
            ["web", "docs"].iter().copied().collect(),
            [("web", config_for()), ("//", config_for())]
                .into_iter()
                .map(|(package, config)| (package, Ok(Some(config)))),
            HashMap::new(),
        )
        .unwrap()
        .unwrap()
    }

    #[tokio::test]
    async fn command_override_does_not_resolve_package_manager_binary() {
        let (_tempdir, repo_root, package_dir) = create_test_repo();
        let package_graph = package_graph(
            &repo_root,
            &package_dir,
            PackageJson {
                scripts: BTreeMap::from([(
                    "build".to_owned(),
                    Spanned::new("next build".to_owned()),
                )]),
                ..Default::default()
            },
        )
        .await;
        let task_id = TaskId::new("web", "build").into_owned();
        let provider = ToolchainCommandProvider::new(
            &package_graph,
            TaskArgs::new(&[], &[]),
            None,
            HashMap::from([(
                task_id.clone(),
                TaskCommandOverride::Argv(vec!["custom-build".to_string()]),
            )]),
        );
        provider
            .package_manager_binary
            .set(Err(which::Error::CannotFindBinaryPath))
            .unwrap();

        let command = CommandProvider::<CommandProviderError>::command(
            &provider,
            &task_id,
            &EnvironmentVariableMap::default(),
        )
        .unwrap();
        assert!(command.is_some(), "override should bypass binary lookup");
    }

    #[tokio::test]
    async fn pure_root_override_uses_generic_command_path() {
        let (_tempdir, repo_root, _package_dir) = create_test_repo();
        let graph = turborepo_javascript::graph_builder_optional(&repo_root, None)
            .build()
            .await
            .unwrap();
        let task_id = TaskId::from_graph(&PackageName::Root, &TaskName::from("build"));
        let provider = ToolchainCommandProvider::new(
            &graph,
            TaskArgs::new(&[], &[]),
            None,
            HashMap::from([(
                task_id.clone(),
                TaskCommandOverride::Argv(vec!["custom-build".to_string()]),
            )]),
        );

        let command = CommandProvider::<CommandProviderError>::command(
            &provider,
            &task_id,
            &EnvironmentVariableMap::default(),
        )
        .unwrap()
        .expect("root override should execute");

        assert_eq!(command.program(), OsStr::new("custom-build"));
        let label = command.label();
        assert!(
            label.contains(repo_root.as_str()),
            "unexpected label: {label}"
        );
        assert_eq!(command.serial_group_name(), None);
        assert!(command.will_open_stdin());
    }

    fn create_test_repo() -> (TempDir, AbsoluteSystemPathBuf, PathBuf) {
        let tempdir = tempfile::tempdir().unwrap();
        let repo_root =
            AbsoluteSystemPathBuf::new(tempdir.path().to_string_lossy().to_string()).unwrap();
        let package_dir = tempdir.path().join("apps").join("site").join("web");
        fs::create_dir_all(&package_dir).unwrap();

        (tempdir, repo_root, package_dir)
    }

    fn inherited_env_name() -> &'static str {
        let candidates: &[&str] = if cfg!(windows) {
            &["USERNAME", "CARGO_MANIFEST_DIR"]
        } else {
            &["USER", "CARGO_MANIFEST_DIR"]
        };
        candidates
            .iter()
            .copied()
            .find(|name| std::env::var_os(name).is_some())
            .expect(
                "an inherited env var must be set for this environment filtering regression test",
            )
    }

    fn filtered_environment() -> EnvironmentVariableMap {
        let mut environment = path_only(&std::env::var("PATH").unwrap());
        environment.insert("ALLOWED_VAR".to_owned(), "allowed".to_owned());
        environment
    }

    async fn package_graph(
        repo_root: &AbsoluteSystemPathBuf,
        package_dir: &Path,
        package_json: PackageJson,
    ) -> PackageGraph {
        let mut package_json = package_json;
        package_json.name = Some(Spanned::new("web".to_owned()));
        let package_path = AbsoluteSystemPathBuf::try_from(package_dir)
            .unwrap()
            .join_component("package.json");
        turborepo_javascript::graph_builder(repo_root, PackageJson::default())
            .with_package_manager(JsPackageManager::npm())
            .with_package_jsons(Some(HashMap::from([(package_path, package_json)])))
            .with_allow_no_package_manager(true)
            .build()
            .await
            .unwrap()
    }

    async fn root_package_graph(
        repo_root: &AbsoluteSystemPathBuf,
        root_json: PackageJson,
    ) -> PackageGraph {
        turborepo_javascript::graph_builder(repo_root, root_json)
            .with_package_manager(JsPackageManager::npm())
            .with_package_jsons(Some(HashMap::new()))
            .with_allow_no_package_manager(true)
            .build()
            .await
            .unwrap()
    }

    async fn cargo_package_graph(repo_root: &AbsoluteSystemPathBuf) -> PackageGraph {
        repo_root
            .join_component("Cargo.toml")
            .create_with_contents(
                "[workspace]\nmembers = [\"member\"]\n\n[workspace.metadata]\nname = \
                 \"workspace\"\n",
            )
            .unwrap();
        repo_root
            .join_components(&["member", "src"])
            .create_dir_all()
            .unwrap();
        repo_root
            .join_components(&["member", "Cargo.toml"])
            .create_with_contents(
                "[package]\nname = \"member\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            )
            .unwrap();
        repo_root
            .join_components(&["member", "src", "lib.rs"])
            .create_with_contents("")
            .unwrap();
        repo_root
            .join_component("Cargo.lock")
            .create_with_contents(
                "version = 4\n\n[[package]]\nname = \"member\"\nversion = \"0.1.0\"\n",
            )
            .unwrap();

        turborepo_javascript::graph_builder_optional(repo_root, None)
            .with_bootstrap_registry(&turborepo_ecosystems::registry([ToolchainId::RUST]))
            .build()
            .await
            .unwrap()
    }

    fn proxy_command(
        package_graph: &PackageGraph,
        environment: &EnvironmentVariableMap,
    ) -> Command {
        let mfe_config = mfe_configs("configs");
        proxy_command_result(package_graph, environment, &mfe_config, "web")
            .unwrap()
            .unwrap()
    }

    fn proxy_command_result(
        package_graph: &PackageGraph,
        environment: &EnvironmentVariableMap,
        mfe_config: &MicrofrontendsConfigs,
        package: &str,
    ) -> Result<Option<Command>, CommandProviderError> {
        let tasks = [TaskId::new("docs", "dev"), TaskId::new("web", "proxy")];
        let provider = MicroFrontendProxyProvider::new(package_graph, tasks.iter(), mfe_config);

        let task_id = if package == "//" {
            TaskId::from_graph(&PackageName::Root, &TaskName::from("proxy"))
        } else {
            TaskId::new(package, "proxy").into_owned()
        };
        assert_eq!(task_id.package(), package);
        CommandProvider::<CommandProviderError>::command(&provider, &task_id, environment)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn custom_proxy_uses_authorized_lookup_path_and_never_host_fallback() {
        let (_directory, root, package_dir) = create_test_repo();
        let graph = package_graph(
            &root,
            &package_dir,
            PackageJson {
                scripts: BTreeMap::from([("proxy".into(), Spanned::new("node proxy.js".into()))]),
                ..Default::default()
            },
        )
        .await;
        let bin = root.join_components(&["managed", "bin"]);
        bin.create_dir_all().unwrap();
        let launcher = bin.join_component("npm");
        write_unix_executable_script(
            launcher.as_std_path(),
            "#!/bin/sh\nprintf 'authorized-manager\\nALLOWED_VAR=%s\\n' \"$ALLOWED_VAR\"\n",
        );
        let config = mfe_configs("configs");
        let tasks = [TaskId::new("docs", "dev"), TaskId::new("web", "proxy")];
        let provider =
            MicroFrontendProxyProvider::new(&graph, tasks.iter(), &config).with_managed_path();
        let environment = EnvironmentVariableMap::from(HashMap::from([
            ("PATH".into(), bin.to_string()),
            ("ALLOWED_VAR".into(), "kept".into()),
        ]));
        let task = TaskId::new("web", "proxy");
        let command =
            CommandProvider::<CommandProviderError>::command(&provider, &task, &environment)
                .unwrap()
                .unwrap();
        assert_eq!(command.program(), launcher.as_std_path().as_os_str());
        assert_eq!(
            command_stdout(command).await,
            "authorized-manager\nALLOWED_VAR=kept\n"
        );
        assert!(
            CommandProvider::<CommandProviderError>::command(
                &provider,
                &task,
                &EnvironmentVariableMap::default()
            )
            .is_err()
        );
        fs::remove_file(launcher).unwrap();
        assert!(
            CommandProvider::<CommandProviderError>::command(&provider, &task, &environment)
                .is_err()
        );
        // The authorized task PATH is not a new override for ordinary repos.
        let ordinary = MicroFrontendProxyProvider::new(&graph, tasks.iter(), &config);
        let result =
            CommandProvider::<CommandProviderError>::command(&ordinary, &task, &environment);
        match which::which("npm") {
            Ok(host) => assert_eq!(result.unwrap().unwrap().program(), host.as_os_str()),
            Err(_) => assert!(result.is_err()),
        }
    }

    fn path_only(path: &str) -> EnvironmentVariableMap {
        let mut environment = HashMap::from([("PATH".to_owned(), path.to_owned())]);
        // cmd.exe runs `.cmd` exports; it needs these, and strict mode keeps them.
        for name in ["SYSTEMROOT", "COMSPEC", "PATHEXT"] {
            if let Ok(value) = std::env::var(name) {
                environment.insert(name.to_owned(), value);
            }
        }
        EnvironmentVariableMap::from(environment)
    }

    fn native_command(
        provider: &ToolchainCommandProvider<'_>,
        package: &str,
        environment: &EnvironmentVariableMap,
    ) -> Result<Option<Command>, CommandProviderError> {
        let task = TaskId::new(package, "build");
        CommandProvider::<CommandProviderError>::command(provider, &task, environment)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn managed_native_tools_resolve_only_through_the_authorized_task_path() {
        let (_directory, root, _package_dir) = create_test_repo();
        let graph = cargo_package_graph(&root).await;
        let bin = root.join_components(&["managed", "bin"]);
        bin.create_dir_all().unwrap();
        let cargo = bin.join_component("cargo");
        write_unix_executable_script(
            cargo.as_std_path(),
            "#!/bin/sh\necho managed-cargo \"$@\"\n",
        );
        let provider =
            || ToolchainCommandProvider::new(&graph, TaskArgs::new(&[], &[]), None, HashMap::new());
        let managed = path_only(bin.as_str());
        let command = native_command(&provider().with_managed_path(), "member", &managed)
            .unwrap()
            .unwrap();
        assert_eq!(command.program(), cargo.as_std_path().as_os_str());
        assert!(command_stdout(command).await.starts_with("managed-cargo "));
        // A managed task PATH without cargo never falls back to the host's.
        let empty = path_only(root.as_str());
        assert!(native_command(&provider().with_managed_path(), "member", &empty).is_err());
        // Ordinary repositories keep the process-PATH lookup.
        let ordinary = native_command(&provider(), "member", &managed);
        match which::which("cargo") {
            Ok(host) => assert_eq!(ordinary.unwrap().unwrap().program(), host.as_os_str()),
            Err(_) => assert!(ordinary.is_err()),
        }
    }

    /// The prefetch probe only asks whether a task has a command, so it must
    /// not resolve anything: in a managed run it is asked with no task PATH,
    /// where any resolution would fail.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_command_probe_resolves_no_binary() {
        let (_directory, root, package_dir) = create_test_repo();
        let graph = package_graph(
            &root,
            &package_dir,
            PackageJson {
                scripts: BTreeMap::from([("build".into(), Spanned::new("next build".into()))]),
                ..Default::default()
            },
        )
        .await;
        let bin = root.join_components(&["managed", "bin"]);
        bin.create_dir_all().unwrap();
        let npm = bin.join_component("npm");
        write_unix_executable_script(npm.as_std_path(), "#!/bin/sh\necho managed-npm \"$@\"\n");
        let no_bin = root.join_component("no-bin");
        no_bin.create_dir_all().unwrap();
        let build = TaskId::new("web", "build").into_owned();
        let provider = |overrides| {
            ToolchainCommandProvider::new(&graph, TaskArgs::new(&[], &[]), None, overrides)
                .with_managed_path()
        };

        let mut factory: CommandFactory<'_, CommandProviderError> = CommandFactory::new();
        factory.add_provider(provider(HashMap::new()));
        // Answered from the task definition, without a task PATH.
        assert!(factory.has_command(&build));
        assert!(!factory.has_command(&TaskId::new("web", "test")));
        // The dispatch that follows still resolves the package manager.
        let command = factory
            .command(&build, &path_only(bin.as_str()))
            .unwrap()
            .unwrap();
        assert_eq!(command.program(), npm.as_std_path().as_os_str());
        assert!(command_stdout(command).await.starts_with("managed-npm "));

        // A task PATH without the binary still fails closed.
        let mut unset: CommandFactory<'_, CommandProviderError> = CommandFactory::new();
        unset.add_provider(provider(HashMap::new()));
        assert!(unset.command(&build, &path_only(no_bin.as_str())).is_err());

        // An override decides the answer without the catalog.
        let mut opt_out: CommandFactory<'_, CommandProviderError> = CommandFactory::new();
        opt_out.add_provider(provider(HashMap::from([(
            build.clone(),
            TaskCommandOverride::OptOut,
        )])));
        assert!(!opt_out.has_command(&build));
        let mut argv: CommandFactory<'_, CommandProviderError> = CommandFactory::new();
        argv.add_provider(provider(HashMap::from([(
            build.clone(),
            TaskCommandOverride::Argv(vec!["custom-build".to_owned()]),
        )])));
        assert!(argv.has_command(&build));
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn managed_cmd_exports_resolve_through_pathext_on_the_task_path() {
        let (_directory, root, package_dir) = create_test_repo();
        let scripts = BTreeMap::from([("build".to_owned(), Spanned::new("build".to_owned()))]);
        let package = PackageJson {
            scripts,
            ..Default::default()
        };
        let graph = package_graph(&root, &package_dir, package).await;
        // Setup's Windows exports are `.exe` hard links and `.cmd` forwarders.
        let bin = root.join_components(&["managed", "bin"]);
        bin.create_dir_all().unwrap();
        let npm = bin.join_component("npm.cmd");
        fs::write(&npm, "@echo managed-npm %*\r\n").unwrap();
        let provider =
            ToolchainCommandProvider::new(&graph, TaskArgs::new(&[], &[]), None, HashMap::new())
                .with_managed_path();
        let command = native_command(&provider, "web", &path_only(bin.as_str()))
            .unwrap()
            .unwrap();
        assert_eq!(command.program(), npm.as_std_path().as_os_str());
        assert!(
            command_stdout(command)
                .await
                .starts_with("managed-npm run build")
        );
        let unmanaged =
            ToolchainCommandProvider::new(&graph, TaskArgs::new(&[], &[]), None, HashMap::new())
                .with_managed_path();
        assert!(native_command(&unmanaged, "web", &path_only(root.as_str())).is_err());
    }

    async fn command_stdout(cmd: Command) -> String {
        let output = tokio::process::Command::from(cmd).output().await.unwrap();
        assert!(
            output.status.success(),
            "command failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );

        String::from_utf8(output.stdout).unwrap()
    }

    fn assert_filtered_environment(stdout: &str, inherited_env: &str) {
        assert!(
            stdout.lines().any(|line| line == "ALLOWED_VAR=allowed"),
            "allowed env var missing from stdout: {stdout}"
        );
        assert!(
            stdout
                .lines()
                .any(|line| line == format!("{inherited_env}=")),
            "inherited env var leaked into stdout: {stdout}"
        );
    }

    fn write_custom_proxy_package(package_dir: &Path, inherited_env: &str) {
        fs::write(
            package_dir.join("package.json"),
            r#"{"scripts":{"proxy":"node print-env.js"}}"#,
        )
        .unwrap();
        fs::write(
            package_dir.join("print-env.js"),
            format!(
                "const inherited = {inherited_env:?};\nconsole.log('ALLOWED_VAR=' + \
                 (process.env.ALLOWED_VAR ?? ''));\nconsole.log(inherited + '=' + \
                 (process.env[inherited] ?? ''));\n"
            ),
        )
        .unwrap();
    }

    #[cfg(unix)]
    fn write_unix_executable_script(path: &Path, contents: &str) {
        use std::{
            io::Write,
            process::{Command as StdCommand, Stdio},
        };

        // Write in a child process so the test binary never holds an `O_WRONLY`
        // fd to the script inode across a sibling thread's `fork()` (ETXTBSY).
        let mut child = StdCommand::new("/bin/sh")
            .args(["-c", "cat > \"$1\" && chmod 755 \"$1\"", "sh"])
            .arg(path)
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(contents.as_bytes())
            .unwrap();
        let status = child.wait().unwrap();
        assert!(
            status.success(),
            "failed to write executable script {}",
            path.display()
        );
    }

    fn write_microfrontends_binary(package_dir: &Path, inherited_env: &str) {
        let bin_dir = package_dir.join("node_modules").join(".bin");
        fs::create_dir_all(&bin_dir).unwrap();

        let binary_path = bin_dir.join(if cfg!(windows) {
            "microfrontends.cmd"
        } else {
            "microfrontends"
        });
        let script = if cfg!(windows) {
            format!(
                "@echo off\r\necho ALLOWED_VAR=%ALLOWED_VAR%\r\necho \
                 {inherited_env}=%{inherited_env}%\r\n"
            )
        } else {
            format!(
                "#!/bin/sh\nprintf 'ALLOWED_VAR=%s\\n' \"${{ALLOWED_VAR-}}\"\nprintf \
                 '{inherited_env}=%s\\n' \"${{{inherited_env}-}}\"\n"
            )
        };
        #[cfg(unix)]
        write_unix_executable_script(&binary_path, &script);
        #[cfg(not(unix))]
        fs::write(&binary_path, script).unwrap();
    }

    struct EchoProvider;

    impl CommandProvider<String> for EchoProvider {
        fn command(
            &self,
            _task_id: &TaskId,
            _environment: &EnvironmentVariableMap,
        ) -> Result<Option<Command>, String> {
            Ok(Some(Command::new("echo")))
        }
    }

    struct NoneProvider;

    impl CommandProvider<String> for NoneProvider {
        fn command(
            &self,
            _task_id: &TaskId,
            _environment: &EnvironmentVariableMap,
        ) -> Result<Option<Command>, String> {
            Ok(None)
        }
    }

    struct ErrProvider;

    impl CommandProvider<String> for ErrProvider {
        fn command(
            &self,
            _task_id: &TaskId,
            _environment: &EnvironmentVariableMap,
        ) -> Result<Option<Command>, String> {
            Err("error".to_string())
        }
    }

    #[test]
    fn test_first_present_cmd_returned() {
        let mut factory = CommandFactory::new();
        factory.add_provider(EchoProvider).add_provider(ErrProvider);
        let task_id = TaskId::new("foo", "build");
        let cmd = factory
            .command(&task_id, &EnvironmentVariableMap::default())
            .unwrap()
            .unwrap();
        assert_eq!(cmd.program(), OsStr::new("echo"));
    }

    #[test]
    fn test_error_short_circuits_factory() {
        let mut factory = CommandFactory::new();
        factory.add_provider(ErrProvider).add_provider(EchoProvider);
        let task_id = TaskId::new("foo", "build");
        let err = factory
            .command(&task_id, &EnvironmentVariableMap::default())
            .unwrap_err();
        assert_eq!(err, "error");
    }

    #[test]
    fn test_none_values_filtered() {
        let mut factory = CommandFactory::new();
        factory
            .add_provider(NoneProvider)
            .add_provider(EchoProvider);
        let task_id = TaskId::new("foo", "build");
        let cmd = factory
            .command(&task_id, &EnvironmentVariableMap::default())
            .unwrap()
            .unwrap();
        assert_eq!(cmd.program(), OsStr::new("echo"));
    }

    #[test]
    fn test_none_returned_if_no_commands_found() {
        let factory: CommandFactory<String> = CommandFactory::new();
        let task_id = TaskId::new("foo", "build");
        let cmd = factory
            .command(&task_id, &EnvironmentVariableMap::default())
            .unwrap();
        assert!(cmd.is_none(), "expected no cmd, got {cmd:?}");
    }

    #[tokio::test]
    async fn test_custom_microfrontend_proxy_command_applies_filtered_environment() {
        let (_tempdir, repo_root, package_dir) = create_test_repo();
        let inherited_env = inherited_env_name();
        write_custom_proxy_package(&package_dir, inherited_env);
        let package_graph = package_graph(
            &repo_root,
            &package_dir,
            PackageJson {
                scripts: BTreeMap::from([(
                    "proxy".to_owned(),
                    Spanned::new("node print-env.js".to_owned()),
                )]),
                ..Default::default()
            },
        )
        .await;
        let cmd = proxy_command(&package_graph, &filtered_environment());
        assert!(
            cmd.label()
                .starts_with(&format!("({})", package_dir.display()))
                && (cmd.program().to_string_lossy().contains("npm")
                    || cmd.program().to_string_lossy().contains("node"))
        );
        let config_path = repo_root.join_components(&["configs", "microfrontends.json"]);
        assert!(cmd.label().ends_with(&format!(
            " run proxy -- {} --names docs-app",
            config_path.as_str()
        )));
        let stdout = command_stdout(cmd).await;

        assert_filtered_environment(&stdout, inherited_env);
    }

    #[tokio::test]
    async fn test_microfrontends_binary_proxy_command_applies_filtered_environment() {
        let (_tempdir, repo_root, package_dir) = create_test_repo();
        let inherited_env = inherited_env_name();
        write_microfrontends_binary(&package_dir, inherited_env);
        let package_graph = package_graph(
            &repo_root,
            &package_dir,
            PackageJson {
                dependencies: Some(BTreeMap::from([(
                    "@vercel/microfrontends".to_owned(),
                    "1.0.0".to_owned(),
                )])),
                ..Default::default()
            },
        )
        .await;
        let cmd = proxy_command(&package_graph, &filtered_environment());
        assert_eq!(
            cmd.program(),
            package_dir
                .join("node_modules")
                .join(".bin")
                .join(if cfg!(windows) {
                    "microfrontends.cmd"
                } else {
                    "microfrontends"
                })
                .as_os_str()
        );
        assert!(
            cmd.label()
                .starts_with(&format!("({})", package_dir.display()))
        );
        let config_path = repo_root.join_components(&["configs", "microfrontends.json"]);
        assert!(
            cmd.label()
                .ends_with(&format!(" proxy {} --names docs-app", config_path.as_str()))
        );
        let stdout = command_stdout(cmd).await;

        assert_filtered_environment(&stdout, inherited_env);
    }

    #[tokio::test]
    async fn test_microfrontend_proxy_uses_declaration_knowledge() {
        let (_tempdir, repo_root, package_dir) = create_test_repo();
        write_microfrontends_binary(&package_dir, inherited_env_name());
        let graph = package_graph(
            &repo_root,
            &package_dir,
            PackageJson {
                dependencies: Some(BTreeMap::from([(
                    "@vercel/microfrontends".to_owned(),
                    "1.0.0".to_owned(),
                )])),
                ..Default::default()
            },
        )
        .await;
        let mfe_config = mfe_configs("configs");
        let tasks = [TaskId::new("docs", "dev"), TaskId::new("web", "proxy")];
        let command_provider = MicroFrontendProxyProvider::new(&graph, tasks.iter(), &mfe_config);

        let command = CommandProvider::<CommandProviderError>::command(
            &command_provider,
            &TaskId::new("web", "proxy"),
            &EnvironmentVariableMap::default(),
        )
        .unwrap()
        .expect("declaration knowledge should select the package binary");
        assert!(
            command
                .program()
                .to_string_lossy()
                .contains("microfrontends")
        );
    }

    #[test]
    fn microfrontend_config_paths_that_leave_the_repository_are_unsafe() {
        for escapes in [
            "../microfrontends.json",
            "web/../../microfrontends.json",
            r"web\microfrontends.json",
            "C:/microfrontends.json",
        ] {
            assert!(
                config_path_escapes_repository(RelativeUnixPath::new(escapes).unwrap()),
                "{escapes} should be rejected"
            );
        }
        assert!(!config_path_escapes_repository(
            RelativeUnixPath::new("web/microfrontends.json").unwrap()
        ));
    }

    #[tokio::test]
    async fn test_root_javascript_proxy_uses_repository_root() {
        let (_tempdir, repo_root, _package_dir) = create_test_repo();
        let environment = EnvironmentVariableMap::default();
        let config = mfe_configs("configs");
        let pure_root = turborepo_javascript::graph_builder_optional(&repo_root, None)
            .build()
            .await
            .unwrap();
        let error = MicroFrontendProxyProvider::validate_package_context(
            pure_root.package_task_context(&PackageName::Root).unwrap(),
        )
        .unwrap_err();
        assert!(matches!(
            error,
            CommandProviderError::InvalidMfePackageContext { .. }
        ));
        let custom_graph = root_package_graph(
            &repo_root,
            PackageJson {
                name: Some(Spanned::new("root-name".to_owned())),
                scripts: BTreeMap::from([("proxy".to_owned(), Spanned::new("proxy".to_owned()))]),
                ..Default::default()
            },
        )
        .await;
        assert!(
            custom_graph
                .package_task_context(&PackageName::Root)
                .unwrap()
                .native_tasks()
                .get("proxy")
                .is_some()
        );
        let custom = proxy_command_result(&custom_graph, &environment, &config, "//")
            .unwrap()
            .unwrap();
        assert!(
            custom
                .label()
                .starts_with(&format!("({}", custom_graph.repo_root().as_str())),
            "unexpected root command: {}",
            custom.label()
        );
        assert!(custom.label().contains(" run proxy "));

        let binary_graph = root_package_graph(
            &repo_root,
            PackageJson {
                dependencies: Some(BTreeMap::from([(
                    "@vercel/microfrontends".to_owned(),
                    "1.0.0".to_owned(),
                )])),
                ..Default::default()
            },
        )
        .await;
        let binary = proxy_command_result(&binary_graph, &environment, &config, "//")
            .unwrap()
            .unwrap();
        assert_eq!(
            binary.program(),
            binary_graph
                .repo_root()
                .join_components(&[
                    "node_modules",
                    ".bin",
                    if cfg!(windows) {
                        "microfrontends.cmd"
                    } else {
                        "microfrontends"
                    },
                ])
                .as_std_path()
                .as_os_str()
        );
    }

    #[tokio::test]
    async fn test_microfrontend_proxy_rejects_cargo_package_context() {
        let (_tempdir, repo_root, _package_dir) = create_test_repo();
        let graph = cargo_package_graph(&repo_root).await;
        let error = MicroFrontendProxyProvider::validate_package_context(
            graph
                .package_task_context(&PackageName::from("member"))
                .expect("Cargo member context"),
        )
        .unwrap_err();

        assert!(matches!(
            error,
            CommandProviderError::InvalidMfePackageContext { .. }
        ));
    }

    #[tokio::test]
    async fn test_toolchain_command_provider_resolves_arbitrary_native_tool_binary() {
        use std::sync::Arc;

        use turborepo_repository::{
            native_tasks::{
                NativeCommandArguments, NativeCommandProgram, NativeTask, WorkingDirectoryPolicy,
            },
            package_graph::PackageGraphBuilder,
            toolchain::{
                DiscoveredPackage, DiscoveredPackageScopes, DiscoveredPackages,
                RepositoryContributor, ToolchainId, WorkspaceRoot,
            },
        };

        struct CustomToolContributor {
            root: AbsoluteSystemPathBuf,
        }

        impl RepositoryContributor for CustomToolContributor {
            fn id(&self) -> ToolchainId {
                ToolchainId::new("custom")
            }

            fn discover_package_scopes(
                &self,
            ) -> Result<DiscoveredPackageScopes, turborepo_repository::toolchain::Error>
            {
                let (packages, roots, _, _, _) = self.discover_packages()?.into_parts();
                Ok(DiscoveredPackageScopes::from_full_observation(
                    &packages, &roots,
                ))
            }

            fn discover_packages(
                &self,
            ) -> Result<DiscoveredPackages, turborepo_repository::toolchain::Error> {
                let manifest = self.root.join_components(&["pkg", "custom.toml"]);
                let task = NativeTask::command_task(
                    "check",
                    "custom-tool check".to_string(),
                    NativeCommandProgram::Tool("custom-tool".to_string()),
                    NativeCommandArguments::new(vec!["check".to_string()]),
                    None,
                    WorkingDirectoryPolicy::RepositoryRoot,
                );
                Ok(DiscoveredPackages::new(
                    vec![
                        DiscoveredPackage::package(Some("custom-pkg".to_string()), manifest)
                            .with_native_tasks(vec![task]),
                    ],
                    vec![WorkspaceRoot::new("custom", self.root.clone())],
                ))
            }
        }

        let (_tempdir, repo_root, _package_dir) = create_test_repo();
        let pkg_dir = repo_root.join_component("pkg");
        pkg_dir.create_dir_all().unwrap();
        pkg_dir
            .join_component("custom.toml")
            .create_with_contents("")
            .unwrap();

        let bin_dir = tempfile::tempdir().unwrap();
        let tool_name = if cfg!(windows) {
            "custom-tool.cmd"
        } else {
            "custom-tool"
        };
        let tool_path = bin_dir.path().join(tool_name);
        std::fs::write(&tool_path, "#!/bin/sh\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&tool_path).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&tool_path, perms).unwrap();
        }

        let graph = PackageGraphBuilder::new_optional(&repo_root, None)
            .with_contributor(Arc::new(CustomToolContributor {
                root: repo_root.clone(),
            }))
            .build()
            .await
            .unwrap();

        let provider =
            ToolchainCommandProvider::new(&graph, TaskArgs::new(&[], &[]), None, HashMap::new())
                .with_managed_path();
        let mut env = EnvironmentVariableMap::default();
        env.insert("PATH".into(), bin_dir.path().to_string_lossy().into_owned());
        let cmd: Option<Command> = <ToolchainCommandProvider<'_> as CommandProvider<
            CommandProviderError,
        >>::command(
            &provider, &TaskId::new("custom-pkg", "check"), &env
        )
        .unwrap();
        let cmd = cmd.expect("custom tool command resolved");
        assert_eq!(cmd.program(), tool_path.as_os_str());
    }
}
