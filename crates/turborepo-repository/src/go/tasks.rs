use super::{discovery::*, *};

pub(super) fn go_command_task(
    name: &'static str,
    subcommand: &'static str,
    targets: Vec<String>,
    pass_through_placement: crate::native_tasks::PassThroughPlacement,
    cache: Option<bool>,
    entrypoint: crate::native_tasks::TaskEntrypoint,
    cwd_policy: crate::native_tasks::WorkingDirectoryPolicy,
) -> crate::native_tasks::NativeTask {
    use crate::native_tasks::{NativeCommandArguments, NativeCommandProgram, NativeTask};

    let display = format!("go {subcommand} {}", targets.join(" "));
    NativeTask::command_task(
        name,
        display,
        NativeCommandProgram::Tool("go".to_string()),
        NativeCommandArguments {
            prefix: vec![subcommand.to_string()],
            pass_through_placement,
            pass_through_separator: None,
            suffix: targets,
        },
        None,
        cwd_policy,
    )
    .with_contract(NativeTaskContract::new(
        toolchain::TaskDefaults { cache },
        Some(entrypoint),
        true,
    ))
}

pub(super) fn runnable_output_name(module: &GoModule) -> Option<String> {
    let target = module.runnable_target.as_deref()?;
    let import_path = if target == "." {
        module.module_path.clone()
    } else {
        format!("{}/{}", module.module_path, target.trim_start_matches("./"))
    };
    let mut components = import_path.rsplit('/');
    let name = components.next()?;
    // Match cmd/go/internal/load's exeFromImportPath: binary names skip one
    // trailing major version, unlike Turborepo package names which retain it.
    Some(
        if is_version_element(name) {
            components.next().unwrap_or(name)
        } else {
            name
        }
        .to_string(),
    )
}

/// Build the conservative built-in task table for one Go module.
pub fn native_tasks_for_module(module: &GoModule) -> Vec<crate::native_tasks::NativeTask> {
    let build_entrypoint = if module.runnable_target.is_some() {
        TaskEntrypoint::Preferred
    } else {
        TaskEntrypoint::Candidate
    };
    // Select the sole main explicitly: `go build ./...` writes a binary only
    // when the selection contains exactly one package, not merely one main.
    let build_targets = vec![
        module
            .runnable_target
            .clone()
            .unwrap_or_else(|| "./...".to_string()),
    ];
    let mut tasks = vec![
        go_command_task(
            "build",
            "build",
            build_targets,
            PassThroughPlacement::BeforeSuffix,
            module.runnable_target.is_none().then_some(false),
            build_entrypoint,
            WorkingDirectoryPolicy::PackageDirectory,
        ),
        go_command_task(
            "test",
            "test",
            vec!["./...".to_string()],
            PassThroughPlacement::AfterSuffix,
            None,
            TaskEntrypoint::Candidate,
            WorkingDirectoryPolicy::PackageDirectory,
        ),
        go_command_task(
            "lint",
            "vet",
            vec!["./...".to_string()],
            PassThroughPlacement::BeforeSuffix,
            None,
            TaskEntrypoint::Candidate,
            WorkingDirectoryPolicy::PackageDirectory,
        ),
        go_command_task(
            "format",
            "fmt",
            vec!["./...".to_string()],
            PassThroughPlacement::BeforeSuffix,
            Some(false),
            TaskEntrypoint::Candidate,
            WorkingDirectoryPolicy::PackageDirectory,
        ),
    ];
    if let Some(target) = &module.runnable_target {
        tasks.push(go_command_task(
            "dev",
            "run",
            vec![target.clone()],
            PassThroughPlacement::AfterSuffix,
            Some(false),
            TaskEntrypoint::Candidate,
            WorkingDirectoryPolicy::PackageDirectory,
        ));
    }
    tasks
}

/// Build the workspace's non-executing build contract.
pub fn native_tasks_for_workspace() -> Vec<crate::native_tasks::NativeTask> {
    use crate::native_tasks::NativeTask;

    // Verification runs per module so filtered and unfiltered invocations select
    // the same tasks and share cache entries. Formatting is also module-scoped:
    // go fmt does not support cross-module workspace patterns.
    vec![NativeTask::contract_task(
        "build",
        NativeTaskContract::new(
            toolchain::TaskDefaults::default(),
            Some(TaskEntrypoint::Excluded),
            false,
        ),
    )]
}

/// Effective `go env` values that alter compilation, package selection, tests,
/// module/workspace selection, target platform, or tool selection.
///
/// Values are captured from structured `go env` output so settings persisted
/// with `go env -w` participate even when they are absent from the process
/// environment. Checkout-root paths are normalized before fingerprinting.
pub(super) const FINGERPRINTED_GO_ENV_VARS: &[&str] = &[
    // Tool selection and cgo compilation.
    "AR",
    "CC",
    "CGO_CFLAGS",
    "CGO_CPPFLAGS",
    "CGO_CXXFLAGS",
    "CGO_ENABLED",
    "CGO_FFLAGS",
    "CGO_LDFLAGS",
    "CXX",
    "GCCGO",
    "PKG_CONFIG",
    // Module/workspace mode, command flags (including build tags), experiments,
    // and runtime knobs that can alter tests.
    "GO111MODULE",
    "GOCACHEPROG",
    "GODEBUG",
    "GOEXPERIMENT",
    "GOFIPS140",
    "GOFLAGS",
    "GOTOOLCHAIN",
    "GOWORK",
    // Target platform and architecture feature levels.
    "GO386",
    "GOAMD64",
    "GOARCH",
    "GOARM",
    "GOARM64",
    "GOMIPS",
    "GOMIPS64",
    "GOOS",
    "GOPPC64",
    "GORISCV64",
    "GOWASM",
];

/// Process environment variables that alter Go compilation, package
/// selection, tests, or target platform. This existing direct task-hash input
/// remains alongside the effective `go env` fingerprint above.
pub const HASHED_ENV_VARS: &[&str] = &[
    "GO111MODULE",
    "GO386",
    "GOAMD64",
    "GOARCH",
    "GOARM",
    "GOARM64",
    "GODEBUG",
    "GOEXPERIMENT",
    "GOFIPS140",
    "GOMIPS",
    "GOMIPS64",
    "GOOS",
    "GOPPC64",
    "GORISCV64",
    "GOTOOLCHAIN",
    "GOWASM",
    "CGO_ENABLED",
];

/// Machine-local Go variables required by task execution but excluded from
/// verbatim task hashes. Path-bearing behavior is already represented by its
/// checkout-normalized external identity; cache locations never participate.

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum GoContractKind {
    Module { output_name: Option<String> },
    Workspace,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoTaskContract {
    pub(super) kind: GoContractKind,
    pub(super) source_input_exclusions: Vec<String>,
    pub(super) output_overlaps_source: bool,
    pub(super) target_os: String,
    pub(super) cache_prefixes: Vec<String>,
    pub(super) go_flags: String,
}

impl GoTaskContract {
    #[expect(clippy::expect_used, reason = "Go module manifests have a parent path")]
    pub(super) fn module(module: &GoModule, target_os: &str, cache_prefixes: &[String]) -> Self {
        let output_name = runnable_output_name(module);
        let is_source = |name: &str| {
            module
                .root_source_inputs
                .as_ref()
                .is_none_or(|inputs| inputs.contains(name))
        };
        let output_overlaps_source = output_name.as_ref().is_some_and(|name| {
            let extension = if target_os == "windows" { ".exe" } else { "" };
            is_source(&format!("{name}{extension}"))
        });
        let source_input_exclusions = output_name
            .iter()
            .flat_map(|name| [name.clone(), format!("{name}.exe")])
            // Only untracked, non-source output names are artifacts. Preserve
            // sources even when absent, embedded, or themselves executables.
            .filter(|name| !is_source(name))
            // Never prune a same-named source directory either.
            .filter(|name| {
                !module
                    .manifest_path
                    .parent()
                    .expect("Go manifest has a parent")
                    .join_component(name)
                    .as_std_path()
                    .is_dir()
            })
            .collect();
        Self {
            kind: GoContractKind::Module { output_name },
            source_input_exclusions,
            output_overlaps_source,
            target_os: target_os.to_string(),
            cache_prefixes: cache_prefixes.to_vec(),
            go_flags: String::new(),
        }
    }

    pub(super) fn workspace(target_os: &str, cache_prefixes: &[String]) -> Self {
        Self {
            kind: GoContractKind::Workspace,
            source_input_exclusions: Vec::new(),
            output_overlaps_source: false,
            target_os: target_os.to_string(),
            cache_prefixes: cache_prefixes.to_vec(),
            go_flags: String::new(),
        }
    }

    pub(super) fn with_go_flags(mut self, go_flags: &str) -> Self {
        self.go_flags = go_flags.to_string();
        self
    }

    pub(crate) fn into_scope_contract(self) -> ScopeTaskContract {
        let mut environment_vars = HASHED_ENV_VARS.to_vec();
        environment_vars.extend(PROJECTED_ONLY_ENV_VARS);
        ScopeTaskContract::dynamic(
            ToolchainId::GO,
            Some(TaskEnvironmentRequirement::new(
                TaskEnvironmentDomain::new("go-task-io"),
                environment_vars,
            )),
            Arc::new(self),
        )
        .with_command_map_key(ToolchainId::GO.into_command_map_key())
        .with_entrypoint_domain(TaskEntrypointDomain::new("go"))
        .with_prune_package_mode(PrunePackageMode::NativeDomain(PRUNE_DOMAIN.clone()))
    }
}

impl TaskContract for GoTaskContract {
    fn source_input_exclusions(&self) -> &[String] {
        &self.source_input_exclusions
    }

    fn dependency_source_inputs(&self) -> DependencySourceInputs {
        match &self.kind {
            GoContractKind::Module { .. } => DependencySourceInputs::Include,
            GoContractKind::Workspace => DependencySourceInputs::Exclude,
        }
    }

    fn derived_task_io(
        &self,
        _package: &crate::package_graph::PackageTaskContext<'_>,
        task: &str,
        path_to_root: &str,
        dependencies: &[crate::package_graph::PackageTaskContext<'_>],
        wants_automatic_inputs: bool,
        context: &toolchain::TaskIOContext<'_>,
    ) -> Option<toolchain::DerivedTaskIO> {
        if !matches!(task, "build" | "test" | "lint" | "format" | "dev") {
            return None;
        }

        let root_input = |path: &str| {
            if path_to_root.is_empty() {
                path.to_string()
            } else {
                format!("{path_to_root}/{path}")
            }
        };
        let mut io = toolchain::DerivedTaskIO {
            input_globs: [GO_WORK, GO_WORK_SUM].map(root_input).to_vec(),
            env: HASHED_ENV_VARS
                .iter()
                .map(|name| name.to_string())
                .collect(),
            forbidden_output_prefixes: vec![root_input(".git"), root_input(".turbo")],
            ..Default::default()
        };
        for prefix in &self.cache_prefixes {
            let prefix = root_input(prefix);
            io.input_globs.push(format!("!{prefix}/**"));
            io.forbidden_output_prefixes.push(prefix);
        }

        if wants_automatic_inputs {
            match &self.kind {
                GoContractKind::Module { .. } => {
                    io.package_default_inputs = Some(true);
                    io.input_globs.extend(
                        self.source_input_exclusions()
                            .iter()
                            .map(|name| format!("!{name}")),
                    );
                }
                GoContractKind::Workspace => io.package_default_inputs = Some(false),
            }
            for dependency in dependencies {
                match dependency.task_contract().dependency_source_inputs() {
                    DependencySourceInputs::Include => {
                        let directory = root_input(dependency.directory().to_unix().as_str());
                        io.input_globs
                            .extend(toolchain::directory_source_globs(&directory));
                        io.input_globs.extend(
                            dependency
                                .task_contract()
                                .source_input_exclusions()
                                .iter()
                                .map(|name| format!("!{directory}/{name}")),
                        );
                    }
                    DependencySourceInputs::Exclude => {}
                    DependencySourceInputs::Unknown => {
                        io.input_safety = DerivedInputSafety::Untracked;
                        io.cache_reason =
                            Some("a Go dependency has unclassified source inputs".to_string());
                    }
                }
            }
            io.input_globs.sort();
            io.input_globs.dedup();
        }

        if task == "build" {
            io.outputs = match &self.kind {
                GoContractKind::Module {
                    output_name: Some(output_name),
                } if context.task_args.is_none_or(<[_]>::is_empty) => {
                    let extension = if self.target_os == "windows" {
                        ".exe"
                    } else {
                        ""
                    };
                    DerivedOutputs::Resolved(vec![format!("{output_name}{extension}")])
                }
                GoContractKind::Module {
                    output_name: Some(_),
                } => {
                    io.cache_reason =
                        Some("Go build arguments can change the derived binary output".to_string());
                    DerivedOutputs::Unavailable
                }
                GoContractKind::Module { output_name: None } => {
                    io.cache_reason = Some(
                        "Go library builds have no stable outputs for Turborepo to restore"
                            .to_string(),
                    );
                    DerivedOutputs::Unavailable
                }
                GoContractKind::Workspace => DerivedOutputs::Resolved(Vec::new()),
            };
        }
        if task == "build" && self.output_overlaps_source {
            // Restoring an inferred output must never overwrite a source input,
            // even if the user explicitly declares that path as an output.
            io.input_safety = DerivedInputSafety::Untracked;
            io.outputs = DerivedOutputs::Unavailable;
            io.cache_reason = Some("Go binary output may overlap a source input".to_string());
        }
        // Explicit arguments and GOFLAGS can redirect Go to files or module
        // selections outside the discovered workspace. Output declarations do
        // not make those additional source inputs safe to cache.
        let untracked = context
            .task_args
            .into_iter()
            .flatten()
            .any(|arg| go_argument_has_untracked_inputs(arg))
            || self
                .go_flags
                .split_whitespace()
                .any(go_argument_has_untracked_inputs)
            || context.environment.get("GOFLAGS").is_some_and(|flags| {
                flags
                    .split_whitespace()
                    .any(go_argument_has_untracked_inputs)
            });
        if untracked {
            io.input_safety = DerivedInputSafety::Untracked;
            io.outputs = DerivedOutputs::Unavailable;
            io.cache_reason =
                Some("Go arguments can select untracked inputs or outputs".to_string());
        }
        Some(io)
    }
}

pub(super) fn go_argument_has_untracked_inputs(argument: &str) -> bool {
    // An allowlist is intentional: Go flags can select files, execute tools,
    // or create side artifacts. Knowing only their spelling is insufficient.
    let flag = argument.split('=').next().unwrap_or(argument);
    !matches!(
        flag,
        "-a" | "-n"
            | "-race"
            | "-msan"
            | "-asan"
            | "-v"
            | "-x"
            | "-trimpath"
            | "-buildvcs"
            | "-p"
            | "-tags"
            | "-count"
            | "-run"
            | "-skip"
            | "-short"
            | "-failfast"
            | "-fullpath"
            | "-timeout"
            | "-parallel"
            | "-shuffle"
            | "-list"
            | "-bench"
            | "-benchtime"
            | "-benchmem"
            | "-cpu"
            | "-cover"
            | "-covermode"
            | "-coverpkg"
            | "-json"
    )
}

pub(super) fn go_cache_prefixes(
    repo_root: &AbsoluteSystemPath,
    environment: &GoEnvironment,
) -> Vec<String> {
    let mut prefixes = Vec::new();
    for path in [&environment.build_cache, &environment.module_cache] {
        let path = AbsoluteSystemPathBuf::from_unknown(repo_root, path);
        if let Ok(prefix) = AnchoredSystemPathBuf::new(repo_root, &path)
            && prefix.components().next().is_some()
        {
            prefixes.push(prefix.to_unix().to_string());
        }
    }
    prefixes.sort();
    prefixes.dedup();
    prefixes
}
