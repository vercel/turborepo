use super::{manifest::*, *};

// ---------------------------------------------------------------------------
// Native tasks
// ---------------------------------------------------------------------------

/// How a Python-toolchain package participates in task execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UvPackageKind {
    /// A buildable workspace member.
    Package,
    /// A workspace member uv cannot build as a distribution. It receives the
    /// quality tasks but no built-in build task.
    VirtualPackage,
    /// The user-named workspace aggregate hosting workspace-scoped quality
    /// tasks.
    Workspace,
}

/// Package scope and identified toolchain used when generating uv tasks.
#[derive(Clone, Copy)]
pub(super) struct PythonTaskContext<'a> {
    pub(super) kind: UvPackageKind,
    pub(super) package: &'a str,
    pub(super) package_directory: &'a str,
    pub(super) workspace_directories: &'a [String],
    pub(super) toolchain_identified: bool,
}

/// Per-scope behavior that does not belong to the package identity.
#[derive(Clone, Copy)]
pub(super) struct PythonTaskOptions {
    pub(super) emit_formatter_warning: bool,
    pub(super) build_cacheable: bool,
}

pub(super) fn uv_command_task(
    kind: UvPackageKind,
    name: &str,
    prefix: Vec<String>,
    suffix: Vec<String>,
    serial_group: Option<String>,
    cacheable: bool,
) -> turborepo_repository::native_tasks::NativeTask {
    use turborepo_repository::native_tasks::{
        NativeCommandArguments, NativeCommandProgram, NativeTask, NativeTaskContract,
        PassThroughPlacement, WorkingDirectoryPolicy,
    };

    let display = std::iter::once("uv".to_string())
        .chain(prefix.iter().cloned())
        .chain(suffix.iter().cloned())
        .collect::<Vec<_>>()
        .join(" ");
    NativeTask::command_task(
        name,
        display,
        NativeCommandProgram::Tool("uv".to_string()),
        NativeCommandArguments {
            prefix,
            pass_through_placement: PassThroughPlacement::BeforeSuffix,
            pass_through_separator: None,
            suffix,
        },
        serial_group,
        WorkingDirectoryPolicy::RepositoryRoot,
    )
    .with_contract(NativeTaskContract::new(
        toolchain::TaskDefaults {
            cache: Some(cacheable),
        },
        Some(uv_task_entrypoint(kind, name)),
        true,
    ))
}

pub(super) fn uv_task_entrypoint(
    kind: UvPackageKind,
    task: &str,
) -> turborepo_repository::native_tasks::TaskEntrypoint {
    use turborepo_repository::native_tasks::TaskEntrypoint;

    match (kind, task) {
        (UvPackageKind::Workspace, "test") => TaskEntrypoint::Candidate,
        (UvPackageKind::Workspace, _) => TaskEntrypoint::PreferredOnly,
        (UvPackageKind::Package | UvPackageKind::VirtualPackage, _) => TaskEntrypoint::Candidate,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum UvTaskClass {
    Build,
    Quality,
    Test,
}

pub(super) fn fallback_task_class(kind: UvPackageKind, task: &str) -> Option<UvTaskClass> {
    match (kind, task) {
        (UvPackageKind::Package, "build") => Some(UvTaskClass::Build),
        (
            _,
            "lint:ruff" | "format" | "format:ruff" | "format:black" | "check" | "check:mypy"
            | "check:ty" | "check:pyright",
        ) => Some(UvTaskClass::Quality),
        (_, "test") => Some(UvTaskClass::Test),
        _ => None,
    }
}

pub(super) fn excluded_uv_task(name: &str) -> turborepo_repository::native_tasks::NativeTask {
    use turborepo_repository::native_tasks::{NativeTask, NativeTaskContract, TaskEntrypoint};

    NativeTask::contract_task(
        name,
        NativeTaskContract::new(
            toolchain::TaskDefaults::default(),
            Some(TaskEntrypoint::Excluded),
            false,
        ),
    )
}

/// Build the built-in uv fallbacks used when no authored command exists.
pub fn native_tasks_for_package(
    kind: UvPackageKind,
    package: &str,
    package_directory: &str,
    workspace_directories: &[String],
    toolchain_identified: bool,
    build_cacheable: bool,
) -> Vec<turborepo_repository::native_tasks::NativeTask> {
    let mut tasks = Vec::with_capacity(3);
    if kind == UvPackageKind::Package {
        tasks.push(uv_command_task(
            kind,
            "build",
            vec!["build".to_string(), format!("--package={package}")],
            Vec::new(),
            None,
            build_cacheable,
        ));
    }

    let format_arguments = match kind {
        UvPackageKind::Package | UvPackageKind::VirtualPackage => {
            vec![
                "format".to_string(),
                "--".to_string(),
                package_directory.to_string(),
            ]
        }
        UvPackageKind::Workspace => std::iter::once("format".to_string())
            .chain(std::iter::once("--".to_string()))
            .chain(workspace_directories.iter().cloned())
            .collect(),
    };
    tasks.push(uv_command_task(
        kind,
        "format",
        format_arguments,
        Vec::new(),
        None,
        false,
    ));

    let check_arguments = match kind {
        UvPackageKind::Package | UvPackageKind::VirtualPackage => vec![
            "check".to_string(),
            "--frozen".to_string(),
            format!("--package={package}"),
        ],
        UvPackageKind::Workspace => vec![
            "check".to_string(),
            "--frozen".to_string(),
            "--all-packages".to_string(),
        ],
    };
    tasks.push(uv_command_task(
        kind,
        "check",
        check_arguments,
        Vec::new(),
        Some("uv".to_string()),
        toolchain_identified,
    ));

    if kind != UvPackageKind::Package {
        tasks.push(excluded_uv_task("build"));
    }
    tasks
}

pub(super) fn aggregate_task(
    kind: UvPackageKind,
    name: &str,
    children: Vec<String>,
) -> turborepo_repository::native_tasks::NativeTask {
    use turborepo_repository::native_tasks::{NativeTask, NativeTaskContract};

    NativeTask::aggregate(name, children).with_contract(NativeTaskContract::new(
        toolchain::TaskDefaults::default(),
        Some(uv_task_entrypoint(kind, name)),
        false,
    ))
}

pub(super) fn declared_tool_task(
    context: PythonTaskContext<'_>,
    task: &str,
    tool: PythonTool,
    execution: &ToolExecution,
    targets: &[String],
    serial_group: Option<String>,
) -> turborepo_repository::native_tasks::NativeTask {
    let PythonTaskContext {
        kind,
        package,
        toolchain_identified,
        ..
    } = context;
    let mut prefix = vec![
        "run".to_string(),
        "--active".to_string(),
        "--frozen".to_string(),
    ];
    match execution.owner {
        ExecutionOwner::Root if kind == UvPackageKind::Workspace && tool == PythonTool::Pytest => {
            prefix.push("--all-packages".to_string());
        }
        ExecutionOwner::Root => {}
        ExecutionOwner::Member => {
            prefix.extend(["--package".to_string(), package.to_string()]);
        }
        ExecutionOwner::AllMembers => prefix.push("--all-packages".to_string()),
    }
    if let Some(group) = execution.activation_group() {
        prefix.extend([
            "--no-default-groups".to_string(),
            "--group".to_string(),
            group.to_string(),
        ]);
    }
    prefix.push(tool.name().to_string());
    match tool {
        PythonTool::Ruff => prefix.push(
            if task.starts_with("lint") {
                "check"
            } else {
                "format"
            }
            .to_string(),
        ),
        PythonTool::Ty => prefix.push("check".to_string()),
        PythonTool::Black | PythonTool::Mypy | PythonTool::Pyright | PythonTool::Pytest => {}
    }
    uv_command_task(
        kind,
        task,
        prefix,
        targets.to_vec(),
        serial_group,
        toolchain_identified && !task.starts_with("format"),
    )
}

pub(super) fn pytest_task(
    context: PythonTaskContext<'_>,
    execution: &ToolExecution,
) -> turborepo_repository::native_tasks::NativeTask {
    let targets = match context.kind {
        UvPackageKind::Package | UvPackageKind::VirtualPackage => {
            vec![context.package_directory.to_string()]
        }
        UvPackageKind::Workspace => Vec::new(),
    };
    declared_tool_task(
        context,
        "test",
        PythonTool::Pytest,
        execution,
        &targets,
        None,
    )
}

pub(super) fn warn_formatter_precedence(
    scope: &str,
    formatters: &[PythonTool],
    selected: PythonTool,
) {
    if formatters.len() < 2 {
        return;
    }
    let detected = formatters
        .iter()
        .map(|tool| tool.name())
        .collect::<Vec<_>>()
        .join(", ");
    let alternatives = formatters
        .iter()
        .map(|tool| format!("format:{}", tool.name()))
        .collect::<Vec<_>>()
        .join(", ");
    tracing::warn!(
        "Python scope {scope:?} declares multiple formatters ({detected}); selected {} because \
         the formatter precedence is Ruff before Black. Run a qualified task to choose \
         explicitly: {alternatives}.",
        selected.name()
    );
}

/// Layer declared tools over the built-in uv fallback tasks.
pub(super) fn python_tasks_for_package(
    context: PythonTaskContext<'_>,
    plan: &QualityPlan,
    pytest: Option<&ToolExecution>,
    options: PythonTaskOptions,
) -> Vec<turborepo_repository::native_tasks::NativeTask> {
    let PythonTaskContext {
        kind,
        package,
        package_directory,
        workspace_directories,
        toolchain_identified,
    } = context;
    let PythonTaskOptions {
        emit_formatter_warning,
        build_cacheable,
    } = options;
    let targets = match kind {
        UvPackageKind::Package | UvPackageKind::VirtualPackage => {
            vec![package_directory.to_string()]
        }
        UvPackageKind::Workspace => workspace_directories.to_vec(),
    };
    let mut tasks = native_tasks_for_package(
        kind,
        package,
        package_directory,
        workspace_directories,
        toolchain_identified,
        build_cacheable,
    );

    if plan.lint_homogeneous {
        let children: Vec<_> = plan
            .lint
            .iter()
            .map(|(tool, execution)| {
                let name = format!("lint:{}", tool.name());
                tasks.push(declared_tool_task(
                    context,
                    &name,
                    *tool,
                    execution,
                    &targets,
                    Some("uv".to_string()),
                ));
                name
            })
            .collect();
        if !children.is_empty() {
            tasks.push(aggregate_task(kind, "lint", children));
        }
    }

    if plan.format_homogeneous {
        let formatters: Vec<_> = plan.format.keys().copied().collect();
        if let Some(selected) = [PythonTool::Ruff, PythonTool::Black]
            .into_iter()
            .find(|tool| plan.format.contains_key(tool))
        {
            tasks.retain(|task| task.name() != "format");
            for (tool, execution) in &plan.format {
                let name = format!("format:{}", tool.name());
                tasks.push(declared_tool_task(
                    context,
                    &name,
                    *tool,
                    execution,
                    &targets,
                    Some("uv".to_string()),
                ));
            }
            if emit_formatter_warning {
                warn_formatter_precedence(package, &formatters, selected);
            }
            tasks.push(declared_tool_task(
                context,
                "format",
                selected,
                &plan.format[&selected],
                &targets,
                Some("uv".to_string()),
            ));
        }
    } else {
        tasks.retain(|task| task.name() != "format");
    }

    if plan.check_homogeneous {
        let children: Vec<_> = plan
            .check
            .iter()
            .map(|(tool, execution)| {
                let name = format!("check:{}", tool.name());
                tasks.push(declared_tool_task(
                    context,
                    &name,
                    *tool,
                    execution,
                    &targets,
                    Some("uv".to_string()),
                ));
                name
            })
            .collect();
        if !children.is_empty() {
            tasks.retain(|task| task.name() != "check");
            tasks.push(aggregate_task(kind, "check", children));
        }
    } else {
        tasks.retain(|task| task.name() != "check");
    }

    if let Some(execution) = pytest {
        tasks.push(pytest_task(context, execution));
    }

    const CLASSIFIED_TASKS: &[&str] = &[
        "build",
        "lint",
        "lint:ruff",
        "format",
        "format:ruff",
        "format:black",
        "check",
        "check:mypy",
        "check:ty",
        "check:pyright",
    ];
    for name in CLASSIFIED_TASKS {
        if !tasks.iter().any(|task| task.name() == *name) {
            tasks.push(excluded_uv_task(name));
        }
    }
    tasks
}

// ---------------------------------------------------------------------------
// Task contract
// ---------------------------------------------------------------------------

/// Standard uv environment variables that can change what an invocation
/// executes or builds. Download locations are deliberately excluded because
/// frozen tasks are identified by their lockfile closure and URLs can contain
/// credentials, which must never enter a task hash.
pub const HASHED_ENV_VARS: &[&str] = &[
    "UV_BUILD_CONSTRAINT",
    "UV_COMPILE_BYTECODE",
    "UV_CONFIG_FILE",
    "UV_CONSTRAINT",
    "UV_EXCLUDE",
    "UV_ENV_FILE",
    "UV_FORK_STRATEGY",
    "UV_GIT_LFS",
    "UV_LINK_MODE",
    "UV_NO_BUILD_ISOLATION",
    "UV_NO_BUILD_ISOLATION_PACKAGE",
    "UV_PROJECT",
    "UV_PROJECT_ENVIRONMENT",
    "UV_NO_BINARY",
    "UV_NO_BINARY_PACKAGE",
    "UV_NO_BUILD",
    "UV_NO_BUILD_PACKAGE",
    "UV_NO_CONFIG",
    "UV_NO_DEFAULT_GROUPS",
    "UV_NO_DEV",
    "UV_NO_EDITABLE",
    "UV_NO_ENV_FILE",
    "UV_NO_PROJECT",
    "UV_NO_GROUP",
    "UV_NO_SOURCES_PACKAGE",
    "UV_NO_SYSTEM_CONFIG",
    "UV_NO_SOURCES",
    "UV_NO_SYNC",
    "UV_OFFLINE",
    "UV_OVERRIDE",
    "UV_ISOLATED",
    "UV_WORKING_DIR",
    "PYTHONHOME",
    "PYTHONPATH",
    "VIRTUAL_ENV",
];

pub(super) const UV_DOWNLOAD_POLICY_ENV_VARS: &[&str] = &[
    "UV_DEFAULT_INDEX",
    "UV_EXCLUDE_NEWER",
    "UV_INDEX",
    "UV_INDEX_STRATEGY",
    "UV_INDEX_URL",
    "UV_EXTRA_INDEX_URL",
    "UV_FIND_LINKS",
    "UV_INSECURE_HOST",
    "UV_RESOLUTION",
    "UV_PRERELEASE",
    "UV_SYSTEM_CERTS",
    "PIP_INDEX_URL",
    "PIP_EXTRA_INDEX_URL",
];

pub(super) const UV_PATH_ENV_VARS: &[&str] = &[
    "UV_BUILD_CONSTRAINT",
    "UV_CONFIG_FILE",
    "UV_CONSTRAINT",
    "UV_ENV_FILE",
    "UV_EXCLUDE",
    "UV_OVERRIDE",
    "UV_PROJECT",
    "UV_WORKING_DIR",
    "PYTHONHOME",
    "PYTHONPATH",
];

pub(super) fn effective_virtual_environment(environment: &toolchain::TaskIOEnvironment) -> &str {
    environment
        .get("VIRTUAL_ENV")
        .filter(|path| !path.is_empty())
        .or_else(|| {
            environment
                .get("UV_PROJECT_ENVIRONMENT")
                .filter(|path| !path.is_empty())
        })
        .unwrap_or(".venv")
}

pub(super) fn virtual_environment_path(
    package: &turborepo_repository::package_graph::PackageTaskContext<'_>,
    environment: &toolchain::TaskIOEnvironment,
) -> Option<String> {
    let configured = effective_virtual_environment(environment);
    let absolute = AbsoluteSystemPathBuf::from_unknown(package.repository_root(), configured);
    let repo_root = package.repository_root().to_realpath().ok()?;
    let absolute = absolute.to_realpath().unwrap_or(absolute);
    let repo_relative = repo_root.anchor(&absolute).ok()?;
    Some(
        turbopath::AnchoredSystemPathBuf::relative_path_between(
            &repo_root.resolve(package.directory()),
            &repo_root.resolve(&repo_relative),
        )
        .to_unix()
        .to_string(),
    )
}

pub(super) fn environment_flag(environment: &toolchain::TaskIOEnvironment, name: &str) -> bool {
    environment.get(name).is_some_and(|value| {
        !matches!(
            value.to_ascii_lowercase().as_str(),
            "" | "0" | "false" | "no"
        )
    })
}

pub(super) const FROZEN_VERIFICATION_CONFIG_KEYS: &[&str] = &[
    // Resolution and download policy cannot change an already-locked frozen
    // invocation. Credentials are deliberately neither inspected nor hashed.
    "allow-insecure-host",
    "default-index",
    "exclude-newer",
    "exclude-newer-package",
    "extra-index-url",
    "find-links",
    "fork-strategy",
    "index",
    "index-strategy",
    "index-url",
    "keyring-provider",
    "native-tls",
    "offline",
    "prerelease",
    "resolution",
    "system-certs",
    // These only control local storage or environment materialization.
    "cache-dir",
    "compile-bytecode",
    "link-mode",
    "no-cache",
    "refresh",
    "refresh-package",
];

pub(super) fn external_uv_config_paths(
    environment: &toolchain::TaskIOEnvironment,
) -> Vec<std::path::PathBuf> {
    let mut paths = Vec::new();
    if let Some(config_home) = environment.get("XDG_CONFIG_HOME") {
        paths.push(std::path::PathBuf::from(config_home).join("uv/uv.toml"));
    } else if let Some(home) = environment.get("HOME") {
        paths.push(std::path::PathBuf::from(home).join(".config/uv/uv.toml"));
    }
    if let Some(app_data) = environment.get("APPDATA") {
        paths.push(std::path::PathBuf::from(app_data).join("uv/uv.toml"));
    }
    if let Some(program_data) = std::env::var_os("PROGRAMDATA") {
        paths.push(std::path::PathBuf::from(program_data).join("uv/uv.toml"));
    }
    #[cfg(unix)]
    paths.push(std::path::PathBuf::from("/etc/uv/uv.toml"));
    paths
}

pub(super) fn external_uv_config_is_safe_for_frozen_verification(path: &std::path::Path) -> bool {
    let Ok(contents) = std::fs::read_to_string(path) else {
        return false;
    };
    let Ok(toml::Value::Table(settings)) = toml::from_str(&contents) else {
        return false;
    };
    settings
        .keys()
        .all(|key| FROZEN_VERIFICATION_CONFIG_KEYS.contains(&key.as_str()))
}

pub(super) fn untracked_uv_configuration_reason(
    task_class: UvTaskClass,
    environment: &toolchain::TaskIOEnvironment,
) -> Option<String> {
    if let Some(name) = UV_PATH_ENV_VARS
        .iter()
        .find(|name| environment.get(name).is_some())
    {
        return Some(format!("{name} points to inputs Turborepo cannot hash"));
    }
    if task_class == UvTaskClass::Build
        && let Some(name) = UV_DOWNLOAD_POLICY_ENV_VARS
            .iter()
            .find(|name| environment.get(name).is_some())
    {
        return Some(format!(
            "{name} can change build inputs without exposing credentials to the task hash"
        ));
    }
    if environment_flag(environment, "UV_NO_SYNC") {
        return Some("UV_NO_SYNC can use an environment Turborepo cannot hash".to_string());
    }
    if environment_flag(environment, "UV_NO_PROJECT") {
        return Some("UV_NO_PROJECT can select inputs Turborepo cannot hash".to_string());
    }
    if environment_flag(environment, "UV_NO_CONFIG") {
        return None;
    }

    let external_config = external_uv_config_paths(environment)
        .into_iter()
        .filter(|path| path.is_file())
        .any(|path| {
            task_class == UvTaskClass::Build
                || !external_uv_config_is_safe_for_frozen_verification(&path)
        });
    external_config
        .then(|| "user or system uv configuration contains untracked semantic inputs".to_string())
}

/// Configuration files read by uv and the Python tools it runs, hashed at
/// the repository root.
pub(super) const CONFIG_FILES: [&str; 17] = [
    PYPROJECT_TOML,
    "uv.toml",
    ".python-version",
    "ruff.toml",
    ".ruff.toml",
    "mypy.ini",
    ".mypy.ini",
    "pyrightconfig.json",
    ".pytest.ini",
    ".pytest.toml",
    "pytest.ini",
    "pytest.toml",
    "setup.py",
    "setup.cfg",
    "tox.ini",
    "ty.toml",
    "conftest.py",
];

/// Configuration files that also apply from directories between the
/// repository root and a package. uv tasks run from the repository root, so
/// configuration discovered from the working directory (`uv.toml`,
/// `.python-version`, mypy, pyright, ty) only matters at the root. Ruff and
/// pytest instead resolve configuration per file or path: ruff uses the
/// closest `ruff.toml`, `.ruff.toml`, or `pyproject.toml` above each file,
/// pytest searches for its ini file upward from the common ancestor of its
/// arguments, and pytest loads `conftest.py` files from its rootdir down.
pub(super) const INTERMEDIATE_CONFIG_FILES: [&str; 10] = [
    PYPROJECT_TOML,
    "ruff.toml",
    ".ruff.toml",
    ".pytest.ini",
    ".pytest.toml",
    "pytest.ini",
    "pytest.toml",
    "setup.cfg",
    "tox.ini",
    "conftest.py",
];

/// Paths of the directories strictly between a directory and the one
/// `path` is relative to, ordered by length: `../../..` yields `..` then
/// `../..`, and `packages/group/app` yields `packages` then
/// `packages/group`. Empty when `path` has fewer than two components.
pub(super) fn intermediate_prefixes(path: &str) -> Vec<String> {
    let components: Vec<&str> = path
        .split('/')
        .filter(|component| !component.is_empty() && *component != ".")
        .collect();
    (1..components.len())
        .map(|depth| components[..depth].join("/"))
        .collect()
}

/// [`INTERMEDIATE_CONFIG_FILES`] globs for every directory strictly between
/// the two ends of `path` (see [`intermediate_prefixes`]).
pub(super) fn intermediate_config_globs(path: &str) -> impl Iterator<Item = String> {
    intermediate_prefixes(path)
        .into_iter()
        .flat_map(|directory| INTERMEDIATE_CONFIG_FILES.map(|rel| format!("{directory}/{rel}")))
}

/// Input globs whose changes should invalidate a Python task's cache: the
/// workspace root manifest (workspace membership, sources, and
/// requires-python live there), uv's optional configuration file, the
/// pinned interpreter version, and tool configuration — expressed relative
/// to the task's package directory via `prefix` (the path from the package
/// to the repo root, e.g. `../..`; empty for the workspace package). Globs
/// that don't match anything (e.g. a missing `.python-version`) simply
/// contribute nothing.
///
/// Root entries come first, followed by the ruff and pytest configuration
/// of each directory strictly between the package and the root (nearest the
/// package first; see [`INTERMEDIATE_CONFIG_FILES`]). The package's own
/// directory is covered by its default inputs.
///
/// uv.lock is deliberately absent: uv workspace metadata supplies each package
/// task's external-dependency hash, scoped to that package's transitive closure
/// (see [`external_closures`]), so a dependency bump only invalidates packages
/// that actually depend on it.
pub fn hash_input_globs(prefix: &str) -> Vec<String> {
    CONFIG_FILES
        .iter()
        .map(|rel| join_prefix(prefix, rel))
        .chain(intermediate_config_globs(prefix))
        .collect()
}

pub(super) const PYTHON_CACHE_GLOBS: [&str; 7] = [
    "**/.venv/**",
    "**/.pytest_cache/**",
    "**/.ruff_cache/**",
    "**/.mypy_cache/**",
    "**/.pyright/**",
    "**/.ty/**",
    "**/__pycache__/**",
];

pub(super) fn join_prefix(prefix: &str, rel: &str) -> String {
    if prefix.is_empty() {
        rel.to_string()
    } else {
        format!("{prefix}/{rel}")
    }
}

/// uv-specific details captured in immutable task-contract knowledge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UvTaskContract {
    pub(super) kind: UvPackageKind,
    /// The package's distribution file-name stem (normalized name with `_`
    /// separators), used to derive `uv build` output globs. Empty for the
    /// workspace aggregate.
    pub(super) dist_name: String,
    /// Repository-relative member directories for workspace-wide quality
    /// tasks. Empty for member packages.
    pub(super) workspace_directories: Vec<String>,
}

impl UvTaskContract {
    pub(super) fn new(kind: UvPackageKind, package_name: &str) -> Self {
        Self {
            kind,
            dist_name: match kind {
                UvPackageKind::Package | UvPackageKind::VirtualPackage => dist_name(package_name),
                UvPackageKind::Workspace => String::new(),
            },
            workspace_directories: Vec::new(),
        }
    }

    pub(super) fn workspace(package_name: &str, workspace_directories: Vec<String>) -> Self {
        Self {
            workspace_directories,
            ..Self::new(UvPackageKind::Workspace, package_name)
        }
    }

    pub(crate) fn into_scope_contract(self) -> ScopeTaskContract {
        let mut environment_vars = HASHED_ENV_VARS.to_vec();
        environment_vars.extend(PROJECTED_ONLY_ENV_VARS);
        ScopeTaskContract::dynamic(
            ToolchainId::PYTHON,
            Some(TaskEnvironmentRequirement::new(
                TaskEnvironmentDomain::new("uv-task-io"),
                environment_vars,
            )),
            Arc::new(self),
        )
        .with_command_map_key(ToolchainId::PYTHON.into_command_map_key())
        .with_entrypoint_domain(TaskEntrypointDomain::new("uv"))
        .with_prune_package_mode(PrunePackageMode::NativeDomain(PRUNE_DOMAIN.clone()))
    }
}

impl TaskContract for UvTaskContract {
    /// Classifies Python package sources for dependent derived-input
    /// closures. Workspace aggregates have no package source directory to
    /// include.
    fn dependency_source_inputs(&self) -> DependencySourceInputs {
        match self.kind {
            UvPackageKind::Package | UvPackageKind::VirtualPackage => {
                DependencySourceInputs::Include
            }
            UvPackageKind::Workspace => DependencySourceInputs::Exclude,
        }
    }

    fn derived_task_io(
        &self,
        package: &turborepo_repository::package_graph::PackageTaskContext<'_>,
        task: &str,
        path_to_root: &str,
        dependencies: &[turborepo_repository::package_graph::PackageTaskContext<'_>],
        wants_automatic_inputs: bool,
        context: &toolchain::TaskIOContext<'_>,
    ) -> Option<toolchain::DerivedTaskIO> {
        let task_class = fallback_task_class(self.kind, task)?;
        let mut io = toolchain::DerivedTaskIO {
            input_globs: hash_input_globs(path_to_root),
            env: HASHED_ENV_VARS.iter().map(|var| var.to_string()).collect(),
            ..Default::default()
        };
        io.input_globs
            .extend(PYTHON_CACHE_GLOBS.map(|cache| format!("!{cache}")));
        if let Some(venv) = virtual_environment_path(package, context.environment) {
            io.input_globs.push(format!("!{venv}/**"));
            io.forbidden_output_prefixes.push(venv);
        }
        // These variables point at files whose contents affect uv. Until the
        // paths can be resolved against the repository safely, fail closed
        // instead of restoring an artifact hashed only by the path string.
        if let Some(reason) = untracked_uv_configuration_reason(task_class, context.environment) {
            io.input_safety = toolchain::DerivedInputSafety::Untracked;
            io.cache_reason = Some(reason);
        }
        if context.task_args.is_some_and(|args| !args.is_empty()) {
            // Native tools accept path-valued and mutating options that cannot
            // be inferred uniformly. Explicit cache configuration can opt in.
            io.input_safety = toolchain::DerivedInputSafety::Untracked;
            io.cache_reason =
                Some("pass-through arguments can select inputs Turborepo cannot hash".to_string());
        }
        match self.kind {
            UvPackageKind::Package | UvPackageKind::VirtualPackage => {
                if wants_automatic_inputs {
                    io.package_default_inputs = Some(true);
                    if task == "test" || task == "check" || task.starts_with("check:") {
                        let mut unknown = false;
                        let mut globs: Vec<String> = dependencies
                            .iter()
                            .filter(|dependency| {
                                match dependency.task_contract().dependency_source_inputs() {
                                    DependencySourceInputs::Include => true,
                                    DependencySourceInputs::Exclude => false,
                                    DependencySourceInputs::Unknown => {
                                        unknown = true;
                                        false
                                    }
                                }
                            })
                            .flat_map(|dependency| {
                                let directory = join_prefix(
                                    path_to_root,
                                    dependency.directory().to_unix().as_str(),
                                );
                                toolchain::directory_source_globs(&directory)
                                    .into_iter()
                                    .chain(
                                        PYTHON_CACHE_GLOBS
                                            .map(|cache| format!("!{directory}/{cache}")),
                                    )
                            })
                            .collect();
                        globs.sort();
                        globs.dedup();
                        io.input_globs.extend(globs);
                        if unknown {
                            io.input_safety = toolchain::DerivedInputSafety::Untracked;
                            io.cache_reason.get_or_insert_with(|| {
                                "a Python dependency has unclassified source inputs".to_string()
                            });
                        }
                    }
                }
                if task_class == UvTaskClass::Build {
                    // `uv build` writes `<dist_name>-<version>*` sdists and
                    // wheels into the workspace root's dist directory. Extra
                    // task args can relocate the output (`--out-dir`), so
                    // outputs resolve only for the bare invocation.
                    io.outputs = if context.task_args.is_some_and(|args| !args.is_empty()) {
                        toolchain::DerivedOutputs::Unavailable
                    } else {
                        toolchain::DerivedOutputs::Resolved(vec![join_prefix(
                            path_to_root,
                            &format!("dist/{}-*", self.dist_name),
                        )])
                    };
                }
            }
            UvPackageKind::Workspace => {
                if wants_automatic_inputs {
                    if task_class == UvTaskClass::Test {
                        // Bare pytest can collect root tests and files outside
                        // uv members, so the workspace test hashes the whole
                        // repository rather than guessing collection roots.
                        io.package_default_inputs = Some(true);
                    } else {
                        // Quality aggregates target only discovered members;
                        // default-hashing the entire repository would be wrong.
                        io.package_default_inputs = Some(false);
                        let mut globs: Vec<String> = self
                            .workspace_directories
                            .iter()
                            .flat_map(|directory| {
                                // Tools resolve configuration per file, so
                                // config between the root and each member
                                // applies as well.
                                let ancestors: Vec<String> = intermediate_config_globs(directory)
                                    .map(|glob| join_prefix(path_to_root, &glob))
                                    .collect();
                                let directory = join_prefix(path_to_root, directory);
                                toolchain::directory_source_globs(&directory)
                                    .into_iter()
                                    .chain(
                                        PYTHON_CACHE_GLOBS
                                            .map(|cache| format!("!{directory}/{cache}")),
                                    )
                                    .chain(ancestors)
                            })
                            .collect();
                        globs.sort();
                        globs.dedup();
                        io.input_globs.extend(globs);
                    }
                }
            }
        }
        Some(io)
    }
}
