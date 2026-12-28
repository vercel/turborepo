use std::{
    collections::{BTreeSet, HashMap, HashSet},
    sync::Arc,
};

use turbopath::{AbsoluteSystemPathBuf, AnchoredSystemPathBuf};
use turborepo_repository::{
    task_contracts::{
        DependencySourceInputs, PrunePackageMode, ScopeTaskContract, TaskContract,
        TaskEntrypointDomain, TaskEnvironmentDomain, TaskEnvironmentRequirement,
        VariantInputExclusions,
    },
    toolchain::{self, ToolchainId},
};

use crate::{
    PRUNE_DOMAIN,
    layout::{cargo_output_layout, deliverable_output_paths, target_platform},
    metadata::{Deliverable, DeliverableKind, TestTarget},
};

/// How a Cargo-toolchain package participates in task execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CargoPackageKind {
    /// An internal library crate. Filtered build and verification tasks execute
    /// `cargo <verb> --package=<crate>`; unfiltered builds prefer entrypoints
    /// because Cargo builds their library dependency closures implicitly.
    Library,
    /// A crate with `bin`/`cdylib`/`staticlib` targets: a deliverable.
    /// Build, run, and verification tasks execute
    /// `cargo <verb> --package=<crate>`.
    Entrypoint,
    /// The user-named workspace aggregate hosting workspace-scoped
    /// verification tasks (`cargo test --workspace`, ...).
    Workspace,
}

/// Cargo-specific details captured in immutable task-contract knowledge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CargoPackageDetails {
    pub kind: CargoPackageKind,
    /// The crate's deliverable targets (empty for libraries and the
    /// workspace aggregate).
    pub deliverables: Vec<Deliverable>,
    pub manifest_alters_output_layout: bool,
}

const VERIFICATION_SUBCOMMANDS: &[(&str, &str)] = &[
    ("test", "test"),
    ("check", "check"),
    ("lint", "clippy"),
    ("format", "fmt"),
];

const ENTRYPOINT_SUBCOMMANDS: &[(&str, &str)] =
    &[("build", "build"), ("run", "run"), ("dev", "run")];

const LIBRARY_SUBCOMMANDS: &[(&str, &str)] = &[("build", "build")];

fn subcommand(task: &str, tasks: &'static [(&'static str, &'static str)]) -> Option<&'static str> {
    tasks
        .iter()
        .find_map(|(name, subcommand)| (*name == task).then_some(*subcommand))
}

/// Map a Turborepo task name to the Cargo subcommand that implements it for
/// an entrypoint crate.
pub fn entrypoint_subcommand(task: &str) -> Option<&'static str> {
    subcommand(task, ENTRYPOINT_SUBCOMMANDS).or_else(|| library_subcommand(task))
}

/// Map a Turborepo task name to the Cargo subcommand that implements it for a
/// library crate.
pub fn library_subcommand(task: &str) -> Option<&'static str> {
    subcommand(task, LIBRARY_SUBCOMMANDS).or_else(|| subcommand(task, VERIFICATION_SUBCOMMANDS))
}

/// Map a verification task to the Cargo subcommand that implements it at
/// workspace scope (the synthetic user-named package).
pub fn workspace_subcommand(task: &str) -> Option<&'static str> {
    subcommand(task, VERIFICATION_SUBCOMMANDS)
}

pub(super) fn registered_tasks(details: &CargoPackageDetails) -> Vec<&'static str> {
    let runnable = details
        .deliverables
        .iter()
        .filter(|deliverable| deliverable.kind == DeliverableKind::Bin)
        .count()
        == 1;
    let mut tasks: Vec<_> = match details.kind {
        CargoPackageKind::Entrypoint => ENTRYPOINT_SUBCOMMANDS,
        CargoPackageKind::Library => LIBRARY_SUBCOMMANDS,
        CargoPackageKind::Workspace => VERIFICATION_SUBCOMMANDS,
    }
    .iter()
    .map(|(task, _)| *task)
    .collect();
    if details.kind != CargoPackageKind::Workspace {
        tasks.extend(VERIFICATION_SUBCOMMANDS.iter().map(|(task, _)| *task));
    }
    tasks.retain(|task| runnable || !matches!(*task, "run" | "dev"));
    tasks
}

/// The Cargo subcommand a task resolves to for a package, given its
/// [`CargoPackageKind`]. `None` means the task is a no-op for this package
/// (like a missing package.json script).
pub fn task_subcommand(kind: CargoPackageKind, task: &str) -> Option<&'static str> {
    match kind {
        CargoPackageKind::Entrypoint => entrypoint_subcommand(task),
        CargoPackageKind::Workspace => workspace_subcommand(task),
        CargoPackageKind::Library => library_subcommand(task),
    }
}

/// The display string for a Cargo task's command, derived from the same
/// tables as execution so it cannot drift.
pub fn display_command(kind: CargoPackageKind, task: &str, package: &str) -> Option<String> {
    let subcommand = task_subcommand(kind, task)?;
    Some(match (kind, subcommand) {
        (CargoPackageKind::Entrypoint | CargoPackageKind::Library, "fmt") => {
            format!("cargo fmt --package={package}")
        }
        (CargoPackageKind::Workspace, "fmt") => "cargo fmt --all".to_string(),
        (CargoPackageKind::Entrypoint | CargoPackageKind::Library, _) => {
            format!("cargo {subcommand} --package={package} --locked")
        }
        (CargoPackageKind::Workspace, _) => format!("cargo {subcommand} --workspace --locked"),
    })
}

/// Build native-task facts for a Cargo package from its verb tables.
pub fn native_tasks_for_package(
    details: &CargoPackageDetails,
    package: &str,
) -> Vec<turborepo_repository::native_tasks::NativeTask> {
    use turborepo_repository::native_tasks::{
        NativeCommandArguments, NativeCommandProgram, NativeTask, NativeTaskContract,
        PassThroughPlacement, PassThroughSeparator, WorkingDirectoryPolicy,
    };

    let mut tasks: Vec<_> = registered_tasks(details)
        .into_iter()
        .filter_map(|task| {
            let subcommand = task_subcommand(details.kind, task)?;
            let display = display_command(details.kind, task, package)?;
            let scope_arg = match (details.kind, subcommand) {
                (CargoPackageKind::Workspace, "fmt") => "--all".to_string(),
                (CargoPackageKind::Workspace, _) => "--workspace".to_string(),
                (CargoPackageKind::Entrypoint | CargoPackageKind::Library, _) => {
                    format!("--package={package}")
                }
            };
            Some(
                NativeTask::command_task(
                    task,
                    display,
                    NativeCommandProgram::Tool("cargo".to_string()),
                    NativeCommandArguments {
                        prefix: vec![subcommand.to_string(), scope_arg],
                        pass_through_placement: PassThroughPlacement::AfterSuffix,
                        pass_through_separator: pass_through_uses_separator(subcommand)
                            .then(|| PassThroughSeparator::Fixed("--".to_string())),
                        suffix: (subcommand != "fmt")
                            .then(|| "--locked".to_string())
                            .into_iter()
                            .collect(),
                    },
                    (!matches!(subcommand, "run" | "fmt")).then(|| "cargo".to_string()),
                    WorkingDirectoryPolicy::RepositoryRoot,
                )
                .with_contract(NativeTaskContract::new(
                    cargo_task_defaults(details, task),
                    cargo_task_entrypoint(details.kind, task),
                    true,
                )),
            )
        })
        .collect();
    if !tasks.iter().any(|task| task.name() == "build") {
        tasks.push(NativeTask::contract_task(
            "build",
            NativeTaskContract::new(
                cargo_task_defaults(details, "build"),
                cargo_task_entrypoint(details.kind, "build"),
                false,
            ),
        ));
    }
    tasks
}

/// Keep Cargo in charge of running the harness, including doctests, companion
/// binaries and the runtime environment. Never partition a workspace command
/// by package: Cargo would resolve a different set of dependency features.
pub(super) fn package_tasks_with_tests(
    details: &CargoPackageDetails,
    package: &str,
    targets: Vec<TestTarget>,
    filters: &crate::metadata::TestFilters,
) -> Vec<turborepo_repository::native_tasks::NativeTask> {
    let mut tasks = native_tasks_for_package(details, package);

    let Some(test) = tasks.iter_mut().find(|task| task.name() == "test") else {
        return tasks;
    };
    use turborepo_repository::native_tasks::{
        NativeCommandArguments, NativeCommandProgram, NativeTask, WorkingDirectoryPolicy,
    };

    let excludes: Vec<_> = filters
        .exclude
        .iter()
        .flat_map(|name| ["--exclude".to_string(), name.clone()])
        .collect();
    let skips: Vec<_> = filters
        .skip
        .iter()
        .flat_map(|name| ["--skip".to_string(), name.clone()])
        .collect();
    *test = test.clone().with_added_arguments(&excludes);
    let mut children = Vec::new();
    let mut individual = Vec::new();
    let mut examples = false;
    let mut units = Vec::new();
    let mut integrations = Vec::new();
    let mut unit_members = Vec::new();
    let mut integration_members = Vec::new();
    // Keep every named selector available. In a workspace with several
    // binaries share compilation with the library harnesses. Integration
    // tests already build their companion binaries, so batch them together.
    let workspace = details.kind == CargoPackageKind::Workspace;
    let batch_units = workspace
        && targets
            .iter()
            .filter(|t| matches!(t, TestTarget::Bin(_)))
            .count()
            > 1;
    let batch_tests = workspace
        && targets
            .iter()
            .filter(|t| matches!(t, TestTarget::Integration(_)))
            .count()
            > 1;
    let parent_name = test.name().to_string();
    for target in targets {
        let is_integration = matches!(target, TestTarget::Integration(_));
        let (name, args, batch) = match target {
            TestTarget::Lib => (
                "test:lib".into(),
                vec!["--lib".into()],
                batch_units.then_some(&mut units),
            ),
            TestTarget::Doc => ("test:doc".into(), vec!["--doc".into()], None),
            TestTarget::Bin(name) => (
                format!("test:bin:{name}"),
                vec!["--bin".into(), name],
                batch_units.then_some(&mut units),
            ),
            TestTarget::Integration(name) => (
                format!("test:integration:{name}"),
                vec!["--test".into(), name],
                batch_tests.then_some(&mut integrations),
            ),
            TestTarget::BuildExamples => {
                examples = true;
                continue;
            }
        };
        let mut variant = test
            .command_variant(name.clone(), &args)
            .with_harness_arguments(&skips);
        if let Some(batch) = batch {
            batch.extend(args);
            if is_integration {
                integration_members.push(name);
            } else {
                unit_members.push(name);
            }
            variant.set_expansion_parent(parent_name.clone());
            variant.set_batch_parent(if is_integration {
                "test:integration"
            } else {
                "test:unit"
            });
            individual.push(variant);
        } else {
            children.push(variant);
        }
    }
    for (name, args, members) in [
        ("test:unit", units, unit_members),
        ("test:integration", integrations, integration_members),
    ] {
        if !args.is_empty() {
            let mut batch = test
                .command_variant(name.into(), &args)
                .with_harness_arguments(&skips);
            batch.set_batch_members(members);
            children.push(batch);
        }
    }
    *test = test.clone().with_harness_arguments(&skips);
    if examples {
        // `cargo test --examples` would run harnesses instead of compiling
        // the ordinary example binaries checked by a default test run.
        let args = [
            "build",
            "--workspace",
            "--locked",
            "--profile",
            "test",
            "--examples",
        ];
        children.push(
            NativeTask::command_task(
                "test:examples",
                format!("cargo {}", args.join(" ")),
                NativeCommandProgram::Tool("cargo".into()),
                NativeCommandArguments::new(args.map(String::from).into()),
                Some("cargo".into()),
                WorkingDirectoryPolicy::RepositoryRoot,
            )
            .with_contract(test.contract().clone())
            .with_added_arguments(&excludes),
        );
    }
    test.set_expansion(&mut children);
    tasks.extend(children);
    tasks.extend(individual);
    tasks
}

pub(super) fn cargo_task_defaults(
    details: &CargoPackageDetails,
    task: &str,
) -> toolchain::TaskDefaults {
    let cache = task_subcommand(details.kind, task).and_then(|subcommand| {
        (subcommand == "run"
            || subcommand == "fmt"
            || (details.kind == CargoPackageKind::Library && subcommand == "build"))
            .then_some(false)
    });
    toolchain::TaskDefaults { cache }
}

pub(super) fn cargo_task_entrypoint(
    kind: CargoPackageKind,
    task: &str,
) -> Option<turborepo_repository::native_tasks::TaskEntrypoint> {
    use turborepo_repository::native_tasks::TaskEntrypoint;

    library_subcommand(task)?;
    Some(match (task == "build", kind) {
        (true, CargoPackageKind::Workspace) => TaskEntrypoint::Excluded,
        (true, CargoPackageKind::Entrypoint) => TaskEntrypoint::Preferred,
        (false, CargoPackageKind::Workspace) => TaskEntrypoint::PreferredOnly,
        _ => TaskEntrypoint::Candidate,
    })
}

/// Whether pass-through args for `subcommand` must follow a `--` separator.
/// These subcommands forward everything after `--` to the underlying tool
/// (the built binary for `run`, the test harness, clippy's lint flags, or
/// rustfmt); the remaining subcommands take no trailing args, so pass-through
/// args are attached directly as cargo flags.
pub fn pass_through_uses_separator(subcommand: &str) -> bool {
    matches!(subcommand, "test" | "run" | "clippy" | "fmt")
}

/// Standard Cargo and cc-rs environment variables that can change build
/// outputs or select the tools that produce them. Patterns cover Cargo's
/// profile/target configuration and cc-rs's target-qualified forms without
/// pulling unrelated Cargo credentials or network settings into task hashes.
/// Build-script-specific variables remain explicit task config.
pub const HASHED_ENV_VARS: &[&str] = &[
    // Compiler and rustdoc selection and flags.
    "RUSTC",
    "RUSTC_WRAPPER",
    "RUSTC_WORKSPACE_WRAPPER",
    "RUSTC_BOOTSTRAP",
    "RUSTUP_TOOLCHAIN",
    "RUSTFLAGS",
    "CARGO_ENCODED_RUSTFLAGS",
    "RUSTDOC",
    "RUSTDOCFLAGS",
    "CARGO_ENCODED_RUSTDOCFLAGS",
    // Environment equivalents of Cargo's [build] configuration. Location-only
    // settings are projected for derived I/O below, but are not hashed
    // verbatim. Cargo home configuration is checked separately; supported
    // target directories participate through derived output paths; unsupported
    // automatic layouts fail closed to uncached execution.
    "CARGO_BUILD_BUILD_DIR",
    "CARGO_BUILD_TARGET",
    "CARGO_BUILD_RUSTC",
    "CARGO_BUILD_RUSTC_WRAPPER",
    "CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER",
    "CARGO_BUILD_RUSTDOC",
    "CARGO_BUILD_RUSTFLAGS",
    "CARGO_BUILD_RUSTDOCFLAGS",
    "CARGO_INCREMENTAL",
    "CARGO_BUILD_INCREMENTAL",
    // Cargo normalizes profile names and target triples into these families.
    "CARGO_PROFILE_*",
    "CARGO_PROFILE_*_DIR_NAME",
    // Target-table settings have at least a target and key component. Avoid
    // matching the location-only CARGO_TARGET_DIR variable.
    "CARGO_TARGET_*_*",
    // Native toolchain variables recognized by cc-rs. `VAR_*` covers both
    // raw and underscore-normalized target suffixes.
    "CC",
    "CC_*",
    "HOST_CC",
    "TARGET_CC",
    "CFLAGS",
    "CFLAGS_*",
    "HOST_CFLAGS",
    "TARGET_CFLAGS",
    "CXX",
    "CXX_*",
    "HOST_CXX",
    "TARGET_CXX",
    "CXXFLAGS",
    "CXXFLAGS_*",
    "HOST_CXXFLAGS",
    "TARGET_CXXFLAGS",
    "CXXSTDLIB",
    "CXXSTDLIB_*",
    "HOST_CXXSTDLIB",
    "TARGET_CXXSTDLIB",
    "AR",
    "AR_*",
    "HOST_AR",
    "TARGET_AR",
    "ARFLAGS",
    "ARFLAGS_*",
    "HOST_ARFLAGS",
    "TARGET_ARFLAGS",
    "RANLIB",
    "RANLIB_*",
    "HOST_RANLIB",
    "TARGET_RANLIB",
    "RANLIBFLAGS",
    "RANLIBFLAGS_*",
    "HOST_RANLIBFLAGS",
    "TARGET_RANLIBFLAGS",
    "NVCC",
    "NVCC_*",
    "HOST_NVCC",
    "TARGET_NVCC",
    "CRATE_CC_NO_DEFAULTS",
    "CROSS_COMPILE",
    // SDK selection is consumed directly by cc-rs on these platforms.
    "SDKROOT",
    "MACOSX_DEPLOYMENT_TARGET",
    "IPHONEOS_DEPLOYMENT_TARGET",
    "WATCHOS_DEPLOYMENT_TARGET",
    "TVOS_DEPLOYMENT_TARGET",
    "XROS_DEPLOYMENT_TARGET",
    "WASI_SDK_PATH",
    "WASI_SYSROOT",
    "WASM_MUSL_SYSROOT",
];

// Cargo 1.99 and later use these markers to disable incremental compilation by
// default. Do not infer the Cargo version from rustc: they can differ.
pub(super) fn incremental_ci_inputs(env: &toolchain::TaskIOEnvironment) -> &'static [&'static str] {
    if env.get("CARGO_INCREMENTAL").is_some() || env.get("CARGO_BUILD_INCREMENTAL").is_some() {
        &[]
    } else {
        &["CI", "TF_BUILD"]
    }
}

pub(crate) const TASK_IO_ENV_VARS: &[&str] = &[
    "CARGO_INCREMENTAL",
    "CARGO_BUILD_INCREMENTAL",
    "RUSTFLAGS",
    "CARGO_ENCODED_RUSTFLAGS",
    "CARGO_BUILD_RUSTFLAGS",
    "CARGO_TARGET_*_RUSTFLAGS",
    "CARGO_BUILD_ARTIFACT_DIR",
    "CARGO_BUILD_TARGET",
    "CARGO_BUILD_TARGET_DIR",
    "CARGO_HOME",
    "CARGO_PROFILE_*_DIR_NAME",
    "CARGO_TARGET_DIR",
    "RUSTC",
    "CARGO_BUILD_RUSTC",
    "RUSTUP_HOME",
    "RUSTUP_TOOLCHAIN",
];

pub(super) fn join_prefix(prefix: &str, rel: &str) -> String {
    if prefix.is_empty() {
        rel.to_string()
    } else {
        format!("{prefix}/{rel}")
    }
}

/// Input globs for tool configuration that applies to a crate from the
/// repository root and from every directory between the root and the crate:
/// Clippy reads `clippy.toml` from the linted crate's manifest directory
/// upward, and rustfmt resolves `rustfmt.toml` per formatted file. Unlike
/// Cargo's own config, neither depends on the task's working directory.
/// `crate_directories` are repository-relative; the crate's own directory is
/// already covered by its sources.
pub(super) fn ancestor_config_globs(
    path_to_root: &str,
    crate_directories: &[String],
    files: &[&str],
) -> Vec<String> {
    let mut directories = BTreeSet::from([String::new()]);
    for directory in crate_directories {
        let mut ancestor = directory.as_str();
        while let Some((parent, _)) = ancestor.rsplit_once('/') {
            directories.insert(parent.to_string());
            ancestor = parent;
        }
    }
    directories
        .iter()
        .flat_map(|directory| {
            files
                .iter()
                .map(move |file| join_prefix(path_to_root, &join_prefix(directory, file)))
        })
        .collect()
}

/// Input globs whose changes should invalidate a Cargo task's cache: the
/// workspace root manifest (profiles, lints, `[patch]`, and feature
/// unification all live there), Cargo config files, and pinned toolchain
/// files — expressed relative to the task's package directory via `prefix`
/// (the path from the package to the repo root, e.g. `../..`; empty for the
/// workspace package). Globs that don't match anything (e.g. a missing
/// `rust-toolchain` file) simply contribute nothing.
///
/// Cargo.lock is deliberately absent: locked dependencies participate in
/// each crate task's external-dependency hash, scoped to that crate's
/// transitive closure (see `external_closures`), so a dependency bump only
/// invalidates the crates that actually depend on it. The compiler identity
/// participates the same way (see `rustc_info`).
pub fn hash_input_globs(prefix: &str) -> Vec<String> {
    [
        "Cargo.toml",
        ".cargo/config.toml",
        ".cargo/config",
        "rust-toolchain.toml",
        "rust-toolchain",
    ]
    .iter()
    .map(|rel| join_prefix(prefix, rel))
    .collect()
}

/// Input globs covering a Cargo crate's sources. See
/// [`toolchain::directory_source_globs`] for the excluded directories.
pub(super) fn crate_source_globs(prefix: &str, crate_path: &str) -> [String; 4] {
    toolchain::directory_source_globs(&join_prefix(prefix, crate_path))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CargoWorkspaceDetails {
    pub(super) target_directory: AbsoluteSystemPathBuf,
    pub(super) host_target: Option<String>,
    pub(super) supported_targets: HashSet<String>,
    pub(super) compiler: Option<Arc<str>>,
    pub(super) repository_config_alters_output_layout: bool,
    pub(super) repository_config_untracked: bool,
    pub(super) external_config_present: bool,
    pub(super) manifest_alters_profile_dirs: bool,
    /// Whether internal crate dependencies come from Cargo's resolved package
    /// graph. Declared manifest paths omit a registry dependency that a local
    /// `[patch]` or `[replace]` redirects to a workspace member, so without
    /// the resolved graph the dependency closure is not complete.
    pub(super) internal_relationships_resolved: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CargoTaskContract {
    /// Only the aggregate runs `cargo test --workspace`. Package IDs are
    /// opaque: join them to the unit graph, never parse them as URLs.
    pub(crate) members: Option<Arc<HashMap<String, String>>>,
    pub(crate) excluded_tests: Vec<String>,
    pub(super) test_sources: crate::test_inputs::Sources,
    repo_root: AbsoluteSystemPathBuf,
    package: CargoPackageDetails,
    workspace: Option<CargoWorkspaceDetails>,
}

impl CargoTaskContract {
    pub(super) fn new(
        repo_root: AbsoluteSystemPathBuf,
        package: CargoPackageDetails,
        workspace: Option<CargoWorkspaceDetails>,
    ) -> Self {
        Self {
            members: None,
            excluded_tests: Vec::new(),
            test_sources: Default::default(),
            repo_root,
            package,
            workspace,
        }
    }

    /// Package IDs and names from `cargo metadata` for a Cargo workspace
    /// aggregate.
    pub fn workspace_members(&self) -> Option<&HashMap<String, String>> {
        self.members.as_deref()
    }

    /// Members permanently excluded from the default test suite.
    pub fn excluded_tests(&self) -> &[String] {
        &self.excluded_tests
    }

    /// Members omitted from the default suite are still dependencies in
    /// Cargo's unit graph, but must never contribute test selectors.
    pub fn includes_tests(&self, package: &str) -> bool {
        !self.excluded_tests.iter().any(|name| name == package)
    }

    pub(crate) fn into_scope_contract(self) -> ScopeTaskContract {
        ScopeTaskContract::dynamic(
            ToolchainId::RUST,
            Some(TaskEnvironmentRequirement::new(
                TaskEnvironmentDomain::new("cargo-task-io"),
                TASK_IO_ENV_VARS.to_vec(),
            )),
            Arc::new(self),
        )
        .with_command_map_key(ToolchainId::RUST.into_command_map_key())
        .with_entrypoint_domain(TaskEntrypointDomain::new("cargo"))
        .with_prune_package_mode(PrunePackageMode::NativeDomain(PRUNE_DOMAIN.clone()))
    }
}

impl TaskContract for CargoTaskContract {
    /// Classifies Cargo package sources for dependent derived-input closures.
    /// Workspace aggregates have no package source directory to include.
    fn dependency_source_inputs(&self) -> DependencySourceInputs {
        if self.package.kind == CargoPackageKind::Workspace {
            DependencySourceInputs::Exclude
        } else {
            DependencySourceInputs::Include
        }
    }

    fn compiler_cache(
        &self,
        task: &str,
        command: &std::process::Command,
        version: &str,
    ) -> Option<turborepo_repository::task_contracts::CompilerCachePlan> {
        crate::build_state::plan(
            &self.repo_root,
            self.workspace.as_ref()?,
            &self.package,
            task,
            command,
            version,
        )
    }

    fn variant_input_exclusions(
        &self,
        package: &turborepo_repository::package_graph::PackageTaskContext<'_>,
        environment: &toolchain::TaskIOEnvironment,
    ) -> VariantInputExclusions {
        self.test_sources.exclusions(
            self.repo_root.as_std_path(),
            package.native_tasks(),
            environment,
        )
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
        let subcommand = task_subcommand(self.package.kind, task).or_else(|| {
            let command = package.native_tasks().get(task)?.command()?;
            command.arguments.prefix.first().map(String::as_str)
        })?;
        let mut io = toolchain::DerivedTaskIO {
            input_globs: hash_input_globs(path_to_root),
            env: HASHED_ENV_VARS.iter().map(|var| var.to_string()).collect(),
            ..Default::default()
        };
        if subcommand != "fmt" {
            io.env.extend(
                incremental_ci_inputs(context.environment)
                    .iter()
                    .map(|name| name.to_string()),
            );
        }
        let dependency_directories = || {
            dependencies
                .iter()
                .map(|dependency| dependency.directory().to_unix().to_string())
        };
        // The workspace package's commands cover every member. A crate's own
        // `cargo fmt` formats only that crate, while its `cargo clippy` also
        // lints the local crates it depends on.
        let own_directories: Vec<String> = match self.package.kind {
            CargoPackageKind::Workspace => dependency_directories().collect(),
            CargoPackageKind::Entrypoint | CargoPackageKind::Library => {
                vec![package.directory().to_unix().to_string()]
            }
        };
        if subcommand == "fmt" {
            io.input_globs.extend(ancestor_config_globs(
                path_to_root,
                &own_directories,
                &["rustfmt.toml", ".rustfmt.toml"],
            ));
            io.env.push("RUSTFMT".to_string());
        }
        if subcommand == "clippy" {
            let mut linted_directories = own_directories;
            linted_directories.extend(dependency_directories());
            io.input_globs.extend(ancestor_config_globs(
                path_to_root,
                &linted_directories,
                &["clippy.toml", ".clippy.toml"],
            ));
            io.env.push("CLIPPY_CONF_DIR".to_string());
        }
        if let Some(workspace) = &self.workspace
            && workspace.compiler.is_none()
        {
            io.input_safety = toolchain::DerivedInputSafety::Untracked;
            io.cache_reason = Some("Turborepo could not identify the Rust compiler".to_string());
        } else if let Some(workspace) = &self.workspace
            && (workspace.repository_config_untracked || workspace.external_config_present)
        {
            io.input_safety = toolchain::DerivedInputSafety::Untracked;
            if workspace.repository_config_untracked {
                io.cache_reason =
                    Some("repository Cargo configuration cannot be hashed safely".to_string());
                io.input_globs.retain(|glob| {
                    !glob.ends_with(".cargo/config.toml") && !glob.ends_with(".cargo/config")
                });
            } else {
                io.cache_reason = Some(
                    "Cargo configuration outside the repository is not included in the task hash"
                        .to_string(),
                );
            }
        } else if let Some(workspace) = &self.workspace
            && !workspace.internal_relationships_resolved
        {
            io.input_safety = toolchain::DerivedInputSafety::Untracked;
            io.cache_reason = Some(
                "Cargo's resolved package graph is unavailable, so local crate dependencies \
                 cannot be verified"
                    .to_string(),
            );
        }

        let dependency_globs = || {
            let mut unknown = false;
            let mut globs: Vec<String> = dependencies
                .iter()
                .filter(
                    |dependency| match dependency.task_contract().dependency_source_inputs() {
                        turborepo_repository::task_contracts::DependencySourceInputs::Include => {
                            true
                        }
                        turborepo_repository::task_contracts::DependencySourceInputs::Exclude => {
                            false
                        }
                        turborepo_repository::task_contracts::DependencySourceInputs::Unknown => {
                            unknown = true;
                            false
                        }
                    },
                )
                .flat_map(|dependency| {
                    crate_source_globs(path_to_root, dependency.directory().to_unix().as_str())
                })
                .collect();
            globs.sort();
            globs.dedup();
            (globs, unknown)
        };

        match self.package.kind {
            CargoPackageKind::Entrypoint | CargoPackageKind::Library => {
                if wants_automatic_inputs {
                    io.package_default_inputs = Some(true);
                    let (globs, unknown) = dependency_globs();
                    io.input_globs.extend(globs);
                    if unknown {
                        io.input_safety = toolchain::DerivedInputSafety::Untracked;
                    }
                }
                if subcommand == "build" {
                    if self.package.kind == CargoPackageKind::Library {
                        io.outputs = toolchain::DerivedOutputs::Unavailable;
                        io.cache_reason = Some(
                            "Cargo library artifacts have no stable outputs for Turborepo to \
                             restore"
                                .to_string(),
                        );
                    } else {
                        io.outputs = self
                            .workspace
                            .as_ref()
                            .and_then(|workspace| {
                                let layout = cargo_output_layout(
                                    &self.repo_root,
                                    workspace,
                                    &self.package,
                                    context,
                                )?;
                                let effective_target = layout
                                    .target
                                    .as_deref()
                                    .or(workspace.host_target.as_deref())?;
                                let platform = target_platform(effective_target)?;
                                let package_directory = self.repo_root.resolve(package.directory());
                                let target_directory =
                                    AnchoredSystemPathBuf::relative_path_between(
                                        &package_directory,
                                        &layout.target_directory,
                                    )
                                    .to_unix();
                                Some(toolchain::DerivedOutputs::Resolved(
                                    deliverable_output_paths(
                                        target_directory.as_str(),
                                        layout.target.as_deref(),
                                        &layout.profile,
                                        platform,
                                        &self.package.deliverables,
                                    ),
                                ))
                            })
                            .unwrap_or(toolchain::DerivedOutputs::Unavailable);
                    }
                }
            }
            CargoPackageKind::Workspace => {
                if wants_automatic_inputs {
                    io.package_default_inputs = Some(false);
                    let (globs, unknown) = dependency_globs();
                    io.input_globs.extend(globs);
                    if unknown {
                        io.input_safety = toolchain::DerivedInputSafety::Untracked;
                    }
                }
            }
        }
        Some(io)
    }
}
