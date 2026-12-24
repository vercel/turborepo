//! Language-agnostic orchestration for selecting packages and materializing a
//! pruned monorepo. Ecosystem-specific rendering stays in private modules or
//! enters through package graph prune domains.

// Prune errors carry rich diagnostics from repository, configuration, and
// engine layers across 26 result-returning functions. Boxing them would change
// the shared CLI error boundary without reducing the underlying error size.
#![allow(clippy::result_large_err)]

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::{
    borrow::Cow,
    collections::{BTreeMap, HashMap, HashSet},
    fs::OpenOptions,
    io::{self, ErrorKind, Write},
    str::FromStr,
    sync::{
        LazyLock, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
};

use globwalk::{ValidatedGlob, WalkType};
use miette::Diagnostic;
use tracing::{trace, warn};
use turbopath::{
    AbsoluteSystemPath, AbsoluteSystemPathBuf, AnchoredSystemPath, AnchoredSystemPathBuf,
    RelativeUnixPath, RelativeUnixPathBuf,
};
use turborepo_config::{CONFIG_FILE, CONFIG_FILE_JSONC};
use turborepo_repository::{
    package_graph::{
        self, PackageGraph, PackageName, PackageNode, PackageTaskContext, PackageTaskContextKind,
    },
    package_json::PackageJson,
    package_manager::{PackageManager, npmrc::NpmRc},
    prune_knowledge::{PruneDomainId, PrunePlan},
    repo_files::RepoFiles,
    task_contracts::PrunePackageMode,
};
use turborepo_style::{BOLD, ColorConfig};
use turborepo_telemetry::events::command::CommandEventBuilder;
use turborepo_turbo_json::{FutureFlags, RootConfig};

pub const DEFAULT_OUTPUT_DIR: &str = "out";

#[derive(Debug, thiserror::Error, Diagnostic)]
pub enum Error {
    #[error(transparent)]
    #[diagnostic(transparent)]
    ManagedSetup(#[from] managed_setup::Error),
    #[error("I/O error while pruning: {0}")]
    Io(#[from] std::io::Error),
    #[error("File system error while pruning. The error from the operating system is: {0}")]
    Fs(#[from] copy::Error),
    #[error("JSON error while pruning: {0}")]
    Json(#[from] serde_json::Error),
    #[error("Path error while pruning: {0}")]
    Path(#[from] turbopath::PathError),
    #[error(transparent)]
    #[diagnostic(transparent)]
    TurboJsonParser(#[from] turborepo_turbo_json::parser::BiomeParseError),
    #[error(transparent)]
    PackageJson(#[from] turborepo_repository::package_json::Error),
    #[error(transparent)]
    PackageGraph(#[from] package_graph::Error),
    #[error(transparent)]
    RelationshipProjection(
        #[from] turborepo_repository::package_graph::RelationshipProjectionError,
    ),
    #[error(transparent)]
    Lockfile(#[from] turborepo_lockfiles::Error),
    #[error(transparent)]
    PackageManager(#[from] turborepo_repository::package_manager::Error),
    #[error("`turbo` does not support workspaces at file system root.")]
    WorkspaceAtFilesystemRoot,
    #[error("At least one target must be specified.")]
    NoWorkspaceSpecified,
    #[error("Invalid scope. Package with name {0} in `package.json` not found.")]
    MissingWorkspace(PackageName),
    #[error("Missing native package definition for {0}")]
    MissingPackageDefinition(PackageName),
    #[error("Missing prune package mode for {0}")]
    MissingPrunePackageMode(PackageName),
    #[error(
        "Invalid patched dependency path `{0}`: path escapes the repository or output directory"
    )]
    InvalidPatchPath(RelativeUnixPathBuf),
    #[error("Cannot prune without parsed lockfile.")]
    MissingLockfile,
    #[error("Unable to read config: {0}")]
    Config(#[from] turborepo_config::Error),
    #[error("Glob error while resolving globalDependencies: {0}")]
    Glob(#[from] globwalk::GlobError),
    #[error("Walk error while resolving globalDependencies: {0}")]
    Walk(#[from] globwalk::WalkError),
    #[error(transparent)]
    #[diagnostic(transparent)]
    TurboJson(#[from] turborepo_turbo_json::Error),
    #[error(
        "Cannot prune {0}: it has no directory of its own (it represents the whole repository).          Prune a specific package instead."
    )]
    PackageNotPruneable(String),
    #[error(transparent)]
    Contribution(#[from] turborepo_repository::toolchain::Error),
    #[error(transparent)]
    PruneKnowledge(#[from] turborepo_repository::prune_knowledge::Error),
    #[error(transparent)]
    #[diagnostic(transparent)]
    Engine(#[from] turborepo_engine::BuilderError),
}

static ADDITIONAL_FILES: LazyLock<Vec<(&'static RelativeUnixPath, Option<CopyDestination>)>> =
    LazyLock::new(|| {
        vec![
            (relative_unix_path(".gitattributes"), None),
            (relative_unix_path(".gitignore"), None),
            (relative_unix_path(".npmrc"), Some(CopyDestination::Docker)),
            (
                relative_unix_path(".yarnrc.yml"),
                Some(CopyDestination::Docker),
            ),
            (
                relative_unix_path("bunfig.toml"),
                Some(CopyDestination::Docker),
            ),
        ]
    });
static ADDITIONAL_DIRECTORIES: LazyLock<Vec<(&'static RelativeUnixPath, Option<CopyDestination>)>> =
    LazyLock::new(|| {
        vec![
            (
                relative_unix_path(".yarn/plugins"),
                Some(CopyDestination::Docker),
            ),
            (
                relative_unix_path(".yarn/releases"),
                Some(CopyDestination::Docker),
            ),
        ]
    });

mod copy;
mod javascript;
mod managed_setup;
mod tasks;

use javascript::{
    JavaScriptPruneLockfileArtifact, JavaScriptPruneRenderInput, JavaScriptPruneRenderResult,
    bin_paths, prune_package_json_dev_dependencies, render_javascript_prune,
    resolve_patch_source_path,
};

fn relative_unix_path(path: &'static str) -> &'static RelativeUnixPath {
    match RelativeUnixPath::new(path) {
        Ok(path) => path,
        Err(_) => unreachable!("static relative Unix path should be valid"),
    }
}

fn anchored_path(path: &'static str) -> &'static AnchoredSystemPath {
    match AnchoredSystemPath::new(path) {
        Ok(path) => path,
        Err(_) => unreachable!("static anchored path should be valid"),
    }
}

fn turbo_json() -> &'static AnchoredSystemPath {
    static PATH: OnceLock<&'static AnchoredSystemPath> = OnceLock::new();
    PATH.get_or_init(|| anchored_path(CONFIG_FILE))
}

fn turbo_jsonc() -> &'static AnchoredSystemPath {
    static PATH: OnceLock<&'static AnchoredSystemPath> = OnceLock::new();
    PATH.get_or_init(|| anchored_path(CONFIG_FILE_JSONC))
}

#[derive(Debug, Clone)]
pub struct PruneInput {
    pub repo_root: AbsoluteSystemPathBuf,
    pub color_config: ColorConfig,
    pub scope: Vec<String>,
    pub docker: bool,
    pub production: bool,
    pub output_dir: String,
    pub use_gitignore: bool,
    pub allow_missing_package_manager: bool,
    pub future_flags: FutureFlags,
    pub root_turbo_json_path: AbsoluteSystemPathBuf,
    pub root_config: Option<RootConfig>,
}

/// Decisions made before pruning writes any workspace or native-domain files.
/// The materializer consumes the same selection that in-process tests inspect.
#[derive(Debug)]
struct PruneSelectionPlan {
    workspaces: Vec<PackageName>,
    javascript_workspaces: Vec<PackageName>,
    javascript_paths: Vec<String>,
    native_domains: HashMap<PruneDomainId, Vec<String>>,
    docker: bool,
}

impl PruneSelectionPlan {
    fn new(
        graph: &PackageGraph,
        workspaces: Vec<PackageName>,
        docker: bool,
    ) -> Result<Self, Error> {
        let mut javascript_workspaces = Vec::new();
        let mut javascript_paths = Vec::new();
        let mut native_domains: HashMap<PruneDomainId, Vec<String>> = HashMap::new();
        for workspace in &workspaces {
            let PackageName::Other(name) = workspace else {
                // The root has no directory to copy, but its JavaScript
                // dependencies still belong to the lockfile subgraph.
                if graph
                    .package_task_context(workspace)
                    .is_some_and(|context| {
                        context.task_contract().prune_package_mode()
                            == Some(&PrunePackageMode::JavaScript)
                    })
                {
                    javascript_workspaces.push(PackageName::Root);
                }
                continue;
            };
            let context = graph
                .package_task_context(workspace)
                .ok_or_else(|| Error::MissingWorkspace(workspace.clone()))?;
            let mode = context
                .task_contract()
                .prune_package_mode()
                .ok_or_else(|| Error::MissingPrunePackageMode(workspace.clone()))?;
            match mode {
                PrunePackageMode::JavaScript => {
                    javascript_workspaces.push(workspace.clone());
                    javascript_paths.push(context.directory().to_unix().to_string());
                }
                PrunePackageMode::NativeDomain(domain)
                    if context.kind() != PackageTaskContextKind::Aggregate
                        && context.directory().components().next().is_some() =>
                {
                    native_domains
                        .entry(domain.clone())
                        .or_default()
                        .push(name.clone());
                }
                PrunePackageMode::NativeDomain(_) | PrunePackageMode::NativeCopy => {}
            }
        }
        Ok(Self {
            workspaces,
            javascript_workspaces,
            javascript_paths,
            native_domains,
            docker,
        })
    }
}

fn plan_native_domains(
    package_graph: &PackageGraph,
    kept_by_domain: &HashMap<PruneDomainId, Vec<String>>,
) -> Result<Vec<(PruneDomainId, PrunePlan)>, Error> {
    package_graph
        .prune_domains()
        .filter_map(|domain| {
            let kept = kept_by_domain
                .get(domain)
                .map(Vec::as_slice)
                .unwrap_or_default();
            match package_graph.prune_plan(domain, kept) {
                Ok(Some(plan)) => Some(Ok((domain.clone(), plan))),
                Ok(None) => None,
                Err(error) => Some(Err(error.into())),
            }
        })
        .collect()
}

pub async fn prune(input: PruneInput, telemetry: CommandEventBuilder) -> Result<(), Error> {
    telemetry.track_arg_usage("docker", input.docker);
    telemetry.track_arg_usage("production", input.production);
    telemetry.track_arg_usage("out-dir", input.output_dir != DEFAULT_OUTPUT_DIR);

    let managed_setup = managed_setup::ManagedSetup::plan(&input)?;
    let prune = Prune::new(&input, telemetry).await?;
    managed_setup.copy(&prune)?;

    turborepo_stdio::stdoutln!(
        "Generating pruned monorepo for {} in {}",
        input
            .color_config
            .apply(BOLD.apply_to(input.scope.join(", "))),
        input
            .color_config
            .apply(BOLD.apply_to(&prune.out_directory)),
    );

    let mut workspace_names = Vec::new();
    // A lockfile can link workspaces that no manifest of the selection names.
    // They join the seeds until the selection holds everything it links.
    let mut linked_workspaces = Vec::new();
    let selection = loop {
        let mut workspaces = prune.internal_dependencies(&linked_workspaces)?;
        if input.future_flags.affected_using_task_inputs {
            workspaces = tasks::retain_task_dependencies(
                &input,
                &prune.package_graph,
                workspaces,
                input.production,
            )?;
        }
        let selection = PruneSelectionPlan::new(&prune.package_graph, workspaces, prune.docker)?;
        let missing = prune.linked_workspaces(&selection, &linked_workspaces)?;
        if missing.is_empty() {
            break selection;
        }
        linked_workspaces.extend(missing);
    };
    prune.plan_package_copies(&selection.workspaces)?;
    let workspaces = selection.workspaces.clone();
    let workspace_paths = selection.javascript_paths;
    let docker = selection.docker;
    let excluded_dev_workspaces = if prune.production
        && prune
            .package_graph
            .javascript()
            .package_manager()
            .is_some_and(PackageManager::requires_dev_workspaces_on_install)
    {
        // Decide membership by graph identity before translating to the names
        // package.json uses. An omitted native namesake is not a JS exclusion.
        let retained: HashSet<_> = workspaces.iter().collect();
        prune
            .package_graph
            .package_task_contexts()
            .filter(|context| {
                context.is_package_json_scope() && !retained.contains(context.package())
            })
            .filter_map(|context| {
                prune
                    .package_graph
                    .package_selectors(context.package())
                    .map(|(name, _)| name.to_owned())
            })
            .collect()
    } else {
        HashSet::new()
    };
    // The JS lockfile subgraph only exists when there is a JavaScript package
    // manager. Native external identities never leak into its keys.
    let lockfile_keys = if prune.package_graph.javascript().package_manager().is_some() {
        prune.lockfile_keys(&selection.javascript_workspaces)?
    } else {
        Vec::new()
    };
    // Rendering the pruned lockfile and root manifest only reads the original
    // repository and is independent of the files copied below, so it runs
    // alongside the copies instead of after them.
    let planned_domains = std::thread::scope(|scope| -> Result<HashSet<PruneDomainId>, Error> {
        let render = match prune.package_graph.javascript().package_manager() {
            Some(package_manager) => {
                let original_lockfile = prune
                    .package_graph
                    .javascript()
                    .lockfile()
                    .ok_or(Error::MissingLockfile)?;
                let root_definition = prune
                    .package_graph
                    .package_definition_path(&PackageName::Root)
                    .ok_or_else(|| Error::MissingPackageDefinition(PackageName::Root))?;
                let root_package_json = PackageJson::load(&prune.root.resolve(root_definition))?;
                let original_root_contents =
                    prune.root.resolve(root_definition).read_to_string()?;
                let workspace_paths = &workspace_paths;
                let lockfile_keys = &lockfile_keys;
                let excluded_dev_workspaces = &excluded_dev_workspaces;
                let root_workspace_dependencies =
                    prune.workspace_dependency_names(&PackageName::Root);
                let repo_root = &prune.root;
                let uses_per_workspace_lockfiles = prune.uses_per_workspace_lockfiles;
                let handle = scope.spawn(move || {
                    render_javascript_prune(JavaScriptPruneRenderInput {
                        package_manager,
                        root_package_json: &root_package_json,
                        original_lockfile,
                        workspace_paths,
                        lockfile_keys,
                        excluded_dev_workspaces,
                        root_workspace_dependencies: &root_workspace_dependencies,
                        repo_root,
                        original_root_package_json_contents: &original_root_contents,
                        uses_per_workspace_lockfiles,
                    })
                });
                Some((root_definition, handle))
            }
            None => None,
        };

        let mut planned_domains = HashSet::new();
        for workspace in workspaces {
            let context = prune.package_context(&workspace)?;

            // We don't want to do any copying for the root workspace
            if let PackageName::Other(workspace) = workspace {
                let mode = context
                    .task_contract()
                    .prune_package_mode()
                    .cloned()
                    .ok_or_else(|| Error::MissingPrunePackageMode(context.package().clone()))?;
                let definition_path = prune.package_definition_path(&context)?;
                if matches!(
                    mode,
                    PrunePackageMode::NativeCopy | PrunePackageMode::NativeDomain(_)
                ) {
                    // A package anchored at the repo root (the synthetic Cargo
                    // workspace package) has no directory of its own; its
                    // workspace-level files come from the toolchain's prune
                    // plan below.
                    if context.kind() == PackageTaskContextKind::Aggregate
                        || context.directory().components().next().is_none()
                    {
                        if input.future_flags.affected_using_task_inputs {
                            // No directory copy does not mean no task namespace:
                            // preserve configured tasks and native task overrides.
                            // The aggregate's install closure retains its members,
                            // which seed the domain plan below (not the aggregate,
                            // which is not itself a lockfile package).
                            workspace_names.push(workspace);
                        }
                        continue;
                    }
                    prune.copy_package_dir(context.directory(), definition_path)?;
                    turborepo_stdio::stdoutln!(" - Added {workspace}");
                    // Non-JS packages participate in turbo.json task pruning,
                    // but not in the JS lockfile subgraph or package.json
                    // workspaces.
                    workspace_names.push(workspace);
                    continue;
                }
                prune.copy_workspace(
                    context.package(),
                    context.directory(),
                    definition_path,
                    &excluded_dev_workspaces,
                )?;

                turborepo_stdio::stdoutln!(" - Added {workspace}");
                workspace_names.push(workspace);
            }
        }

        // Project plans from immutable knowledge captured by this graph's
        // discovery generation; live toolchains retain no prune authority.
        let native_plans = plan_native_domains(&prune.package_graph, &selection.native_domains)?;
        for (domain, plan) in native_plans {
            planned_domains.insert(domain.clone());
            for extra in plan.extra_packages {
                let name = PackageName::Other(extra.clone());
                let context = prune.package_context(&name)?;
                let definition_path = prune.package_definition_path(&context)?;
                prune.copy_package_dir(context.directory(), definition_path)?;
                turborepo_stdio::stdoutln!(" - Added {extra} (required by kept packages)");
                workspace_names.push(extra);
            }
            for (path, contents) in plan.root_files {
                let rel = RelativeUnixPath::new(&path)?.to_anchored_system_path_buf();
                let source_perms = regular_source_permissions(&prune.root.resolve(&rel));
                let full_path = prune.full_directory.resolve(&rel);
                write_output_file(
                    &prune.full_directory,
                    &full_path,
                    contents.as_bytes(),
                    source_perms.as_ref(),
                )?;
                if docker {
                    let docker_dir = prune.docker_directory();
                    let docker_path = docker_dir.resolve(&rel);
                    write_output_file(
                        &docker_dir,
                        &docker_path,
                        contents.as_bytes(),
                        source_perms.as_ref(),
                    )?;
                }
            }
            for path in plan.copy_paths {
                let rel = RelativeUnixPath::new(&path)?.to_anchored_system_path_buf();
                prune.copy_file(&rel, Some(CopyDestination::Docker))?;
            }
        }
        prune.copy_file_dependencies(&workspace_names)?;

        trace!("new workspaces: {}", workspace_paths.join(", "));
        trace!("lockfile key count: {}", lockfile_keys.len());

        // Files carried into every pruned repository regardless of toolchain.
        // These do not depend on the JavaScript lockfile subgraph, so they run
        // for a pure Cargo workspace too.
        for (relative_path, required_for_install) in ADDITIONAL_FILES.as_slice() {
            let path = relative_path.to_anchored_system_path_buf();
            prune.copy_file(&path, *required_for_install)?;
        }

        for (relative_path, required_for_install) in ADDITIONAL_DIRECTORIES.as_slice() {
            let path = relative_path.to_anchored_system_path_buf();
            prune.copy_directory(&path, *required_for_install)?;
        }

        let root_turbo_json = prune.root_turbo_json()?;
        if let Some((root_config, turbo_json_name)) = root_turbo_json.as_ref() {
            prune.copy_turbo_json(
                root_config,
                turbo_json_name,
                &workspace_names,
                managed_setup.enabled(),
            )?;
            prune.copy_global_dependencies(root_config)?;
        }

        // Distinct JavaScript rendering + materialization: core already selected
        // closures and laid out packages. Format rewriting lives entirely in
        // `render_javascript_prune`; orchestration only writes the artifacts.
        let mut rendered_workspace_config_path: Option<&'static str> = None;
        if let Some((root_definition, handle)) = render {
            let rendered = handle
                .join()
                .unwrap_or_else(|panic| std::panic::resume_unwind(panic))?;
            rendered_workspace_config_path = rendered.workspace_config.as_ref().map(|cfg| cfg.path);
            prune.materialize_javascript_render(root_definition, &rendered)?;
        }

        if let Some(package_manager) = prune.package_graph.javascript().package_manager() {
            let repo_files = RepoFiles::new();
            for workspace_config_path in
                package_manager.workspace_configuration_paths(&prune.root, &repo_files)?
            {
                if rendered_workspace_config_path == Some(workspace_config_path) {
                    continue;
                }
                prune.copy_file(
                    &AnchoredSystemPathBuf::from_raw(workspace_config_path)?,
                    Some(CopyDestination::All),
                )?;
            }
        }
        Ok(planned_domains)
    })?;

    // The pruned output is complete; let each planned generation-owned domain
    // polish its own files in place (e.g. Cargo canonicalizes its lockfile).
    for domain in planned_domains {
        let finalized_files = prune
            .package_graph
            .finalize_prune(&domain, &prune.full_directory);
        if docker {
            sync_prune_finalize_files(
                &prune.full_directory,
                &prune.docker_directory(),
                finalized_files,
            );
        }
    }

    Ok(())
}

static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Reject a prune output directory that is a symlink so we never traverse or
/// write outside the intended output root.
fn verify_output_dir(dir: &AbsoluteSystemPath) -> Result<(), Error> {
    match dir.symlink_metadata() {
        Ok(metadata) if metadata.file_type().is_symlink() => Err(io::Error::other(format!(
            "refusing to write into symlinked prune output directory: {dir}"
        ))
        .into()),
        Ok(_) => Ok(()),
        Err(error) if error.is_io_error(ErrorKind::NotFound) => Ok(()),
        Err(error) => Err(error.into()),
    }
}

/// Verify that `dest` is contained within `root` and that neither `root`, any
/// existing intermediate directory component inside `root`, nor `dest` itself
/// is a symlink.
fn verify_output_destination(
    root: &AbsoluteSystemPath,
    dest: &AbsoluteSystemPath,
) -> Result<(), Error> {
    if !root.contains(dest) {
        return Err(io::Error::other(format!(
            "prune output path escapes output directory: {dest}"
        ))
        .into());
    }
    verify_output_dir(root)?;

    let relative = root.anchor(dest)?;
    let mut cursor = root.to_owned();
    for component in relative.components() {
        let piece = component.as_os_str().to_string_lossy();
        cursor = cursor.join_component(&piece);
        match cursor.symlink_metadata() {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(io::Error::other(format!(
                    "refusing to overwrite or traverse symlink in prune output directory: {cursor}"
                ))
                .into());
            }
            Ok(_) => {}
            Err(error) if error.is_io_error(ErrorKind::NotFound) => break,
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

fn create_staging_file(
    parent: &AbsoluteSystemPath,
    prefix: &str,
) -> Result<(AbsoluteSystemPathBuf, std::fs::File), Error> {
    let pid = std::process::id();
    for _ in 0..64 {
        let seq = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let name = format!(".{prefix}.turbo-tmp-{pid}-{seq}");
        let candidate = parent.join_component(&name);
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        match options.open(candidate.as_std_path()) {
            Ok(file) => return Ok((candidate, file)),
            Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error.into()),
        }
    }
    Err(io::Error::new(
        ErrorKind::AlreadyExists,
        "unable to allocate staging file in prune output directory",
    )
    .into())
}

/// Read permissions from the regular target file at `path` (following symlinks
/// to the target rather than reading a symlink inode's `0777` mode on Linux).
/// Returns `None` if `path` does not exist or does not resolve to a regular
/// file, and strips group/world-write and special mode bits on Unix.
fn regular_source_permissions(path: &AbsoluteSystemPath) -> Option<std::fs::Permissions> {
    let meta = std::fs::metadata(path.as_std_path()).ok()?;
    if !meta.is_file() {
        return None;
    }
    #[cfg(unix)]
    {
        Some(std::fs::Permissions::from_mode(
            meta.permissions().mode() & 0o755,
        ))
    }
    #[cfg(not(unix))]
    {
        Some(meta.permissions())
    }
}

fn resolve_output_permissions(
    source: Option<&std::fs::Permissions>,
    existing_dest: Option<&std::fs::Permissions>,
) -> Option<std::fs::Permissions> {
    #[cfg(unix)]
    {
        match (source, existing_dest) {
            (Some(src), Some(dst)) => Some(std::fs::Permissions::from_mode(
                (src.mode() & dst.mode()) & 0o755,
            )),
            (None, Some(dst)) => Some(std::fs::Permissions::from_mode(dst.mode() & 0o755)),
            (Some(src), None) => Some(std::fs::Permissions::from_mode(src.mode() & 0o755)),
            (None, None) => None,
        }
    }
    #[cfg(not(unix))]
    {
        source.or(existing_dest).cloned()
    }
}

/// Atomically write `contents` to `dest` under `root` without following
/// symlinks at any path component. Staging files are created with owner-only
/// permissions before any bytes are written, and final permissions preserve
/// restrictive source or existing destination modes.
fn write_output_file(
    root: &AbsoluteSystemPath,
    dest: &AbsoluteSystemPath,
    contents: &[u8],
    source_permissions: Option<&std::fs::Permissions>,
) -> Result<(), Error> {
    verify_output_destination(root, dest)?;
    dest.ensure_dir()?;
    verify_output_destination(root, dest)?;

    let existing_dest_permissions = dest.symlink_metadata().ok().map(|meta| meta.permissions());
    let final_permissions =
        resolve_output_permissions(source_permissions, existing_dest_permissions.as_ref());

    let parent = dest.parent().ok_or_else(|| {
        io::Error::other(format!("prune output path has no parent directory: {dest}"))
    })?;
    let file_name = dest.file_name().unwrap_or("prune");
    let (staging_path, mut file) = create_staging_file(parent, file_name)?;
    let result = (|| -> io::Result<()> {
        file.write_all(contents)?;
        if let Some(permissions) = final_permissions {
            file.set_permissions(permissions)?;
        }
        drop(file);
        std::fs::rename(staging_path.as_std_path(), dest.as_std_path())
    })();
    if let Err(error) = result {
        let _ = std::fs::remove_file(staging_path.as_std_path());
        return Err(error.into());
    }
    Ok(())
}

/// Copy `from` to `dest` under `root` without following symlinks at any
/// component of `dest`. Staging files are created with owner-only permissions
/// before copying any bytes, and final permissions are applied before rename.
fn copy_output_file(
    root: &AbsoluteSystemPath,
    from: &AbsoluteSystemPath,
    dest: &AbsoluteSystemPath,
) -> Result<(), Error> {
    verify_output_destination(root, dest)?;
    dest.ensure_dir()?;
    verify_output_destination(root, dest)?;

    let metadata = from.symlink_metadata()?;
    if metadata.file_type().is_symlink() {
        copy::copy_file(from, dest)?;
        return Ok(());
    }

    let existing_dest_permissions = dest.symlink_metadata().ok().map(|meta| meta.permissions());
    let parent = dest.parent().ok_or_else(|| {
        io::Error::other(format!("prune output path has no parent directory: {dest}"))
    })?;
    let file_name = dest.file_name().unwrap_or("prune");
    let (staging_path, mut out_file) = create_staging_file(parent, file_name)?;
    let result = (|| -> io::Result<()> {
        let mut src_file = std::fs::File::open(from.as_std_path())?;
        let src_permissions = src_file.metadata()?.permissions();
        io::copy(&mut src_file, &mut out_file)?;
        if let Some(permissions) =
            resolve_output_permissions(Some(&src_permissions), existing_dest_permissions.as_ref())
        {
            out_file.set_permissions(permissions)?;
        }
        drop(out_file);
        std::fs::rename(staging_path.as_std_path(), dest.as_std_path())
    })();
    if let Err(error) = result {
        let _ = std::fs::remove_file(staging_path.as_std_path());
        return Err(error.into());
    }
    Ok(())
}

fn finalized_path_is_contained(root: &AbsoluteSystemPath, path: &AbsoluteSystemPath) -> bool {
    if !root.contains(path) {
        return false;
    }

    let Ok(root_realpath) = root.to_realpath() else {
        return false;
    };
    match path.symlink_metadata() {
        Ok(_) => {
            return path
                .to_realpath()
                .is_ok_and(|realpath| root_realpath.contains(&realpath));
        }
        Err(error) if !error.is_io_error(std::io::ErrorKind::NotFound) => {
            return false;
        }
        Err(_) => {}
    }

    for ancestor in path.ancestors().skip(1) {
        match ancestor.try_exists() {
            Ok(true) => {
                return ancestor
                    .to_realpath()
                    .is_ok_and(|realpath| root_realpath.contains(&realpath));
            }
            Ok(false) => {}
            Err(_) => return false,
        }
    }
    false
}

fn sync_prune_finalize_files(
    source_root: &AbsoluteSystemPath,
    destination_root: &AbsoluteSystemPath,
    files: Vec<String>,
) {
    for path in files {
        let Ok(relative_path) = RelativeUnixPath::new(&path) else {
            warn!("unable to synchronize invalid finalized prune path {path:?}");
            continue;
        };
        let relative_path = relative_path.to_anchored_system_path_buf();
        let source = source_root.resolve(&relative_path);
        let destination = destination_root.resolve(&relative_path);
        let source_is_regular_file = source
            .symlink_metadata()
            .is_ok_and(|metadata| metadata.is_file());
        if !source_is_regular_file
            || !finalized_path_is_contained(source_root, &source)
            || !finalized_path_is_contained(destination_root, &destination)
        {
            warn!("unable to synchronize unsafe finalized prune path: {path:?}");
            continue;
        }

        if let Err(error) = copy::copy_file(&source, destination) {
            warn!("unable to synchronize finalized prune file {path:?}: {error}");
        }
    }
}

struct Prune {
    package_graph: PackageGraph,
    root: AbsoluteSystemPathBuf,
    out_directory: AbsoluteSystemPathBuf,
    full_directory: AbsoluteSystemPathBuf,
    docker: bool,
    production: bool,
    scope: Vec<PackageName>,
    use_gitignore: bool,
    uses_per_workspace_lockfiles: bool,
    root_config: Option<RootConfig>,
    /// The contents of the package directories being copied, resolved by a
    /// single walk of the repository. See [`Prune::plan_package_copies`].
    copy_plan: OnceLock<copy::CopyPlan>,
}

#[derive(Copy, Clone, PartialEq, Eq)]
enum CopyDestination {
    // Copies to full and json
    Docker,
    // Copies to out, full, and json
    // This behavior comes from a bug in the Go impl that people depend on.
    All,
}

fn resolve_prune_targets(
    package_graph: &PackageGraph,
    scope: &[String],
) -> Result<Vec<PackageName>, Error> {
    let mut targets = Vec::new();
    for selector in scope {
        let matches = package_graph.resolve_package_selector(selector);
        if matches.is_empty() {
            return Err(Error::MissingWorkspace(PackageName::from(
                selector.as_str(),
            )));
        }
        targets.extend(matches);
    }
    targets.sort_unstable();
    targets.dedup();
    for workspace in &targets {
        let Some(context) = package_graph.package_task_context(workspace) else {
            return Err(Error::MissingWorkspace(workspace.clone()));
        };
        // A package anchored at the repository root (e.g. the synthetic
        // Cargo workspace package) has no directory of its own; pruning it
        // would mean copying the whole repository.
        if context.kind() == PackageTaskContextKind::Aggregate
            || context.directory().components().next().is_none()
        {
            return Err(Error::PackageNotPruneable(workspace.to_string()));
        }
        let definition_path = package_graph
            .package_definition_path(context.package())
            .ok_or_else(|| Error::MissingPackageDefinition(context.package().clone()))?;
        trace!("target: {}", context.package());
        trace!("workspace directory: {}", context.directory());
        trace!("workspace definition: {definition_path}");
        trace!(
            "external dependency count: {}",
            package_graph
                .external_declarations(context.package())
                .iter()
                .count()
        );
    }
    Ok(targets)
}

impl Prune {
    fn package_context(&self, package: &PackageName) -> Result<PackageTaskContext<'_>, Error> {
        self.package_graph
            .package_task_context(package)
            .ok_or_else(|| Error::MissingWorkspace(package.clone()))
    }

    fn package_definition_path<'graph>(
        &'graph self,
        context: &PackageTaskContext<'graph>,
    ) -> Result<&'graph AnchoredSystemPath, Error> {
        self.package_graph
            .package_definition_path(context.package())
            .ok_or_else(|| Error::MissingPackageDefinition(context.package().clone()))
    }

    async fn new(input: &PruneInput, telemetry: CommandEventBuilder) -> Result<Self, Error> {
        telemetry.track_arg_usage(
            "dangerously-allow-missing-package-manager",
            input.allow_missing_package_manager,
        );

        if input.scope.is_empty() {
            return Err(Error::NoWorkspaceSpecified);
        }

        let features = turborepo_package_watcher::repository_graph::RepositoryGraphFeatures::new(
            &input.future_flags,
        );
        let root_package_json = features.load_root_package_json(&input.repo_root)?;

        let graph_builder = PackageGraph::builder_optional(&input.repo_root, root_package_json)
            .with_allow_no_package_manager(input.allow_missing_package_manager);
        let package_graph = features.configure(graph_builder).build().await?;

        let out_directory =
            AbsoluteSystemPathBuf::from_unknown(&input.repo_root, &input.output_dir);

        let full_directory = match input.docker {
            true => out_directory.join_component("full"),
            false => out_directory.clone(),
        };

        trace!("scope: {}", input.scope.join(", "));
        trace!("docker: {}", input.docker);
        trace!("production: {}", input.production);
        trace!("out directory: {}", &out_directory);

        let scope = resolve_prune_targets(&package_graph, &input.scope)?;

        // A JavaScript project must have a lockfile to subgraph. A pure Cargo
        // workspace has no JavaScript package manager and no JS lockfile; its
        // Cargo.lock is pruned by the Cargo toolchain's prune plan.
        if package_graph.javascript().package_manager().is_some()
            && package_graph.javascript().lockfile().is_none()
        {
            return Err(Error::MissingLockfile);
        }

        let uses_per_workspace_lockfiles = package_graph
            .javascript()
            .package_manager()
            .is_some_and(|pm| pm.is_pnpm_family())
            && NpmRc::from_file(&input.repo_root)
                .unwrap_or_default()
                .shared_workspace_lockfile
                == Some(false);

        verify_output_dir(&out_directory)?;
        verify_output_dir(&full_directory)?;
        full_directory.create_dir_all()?;
        if input.docker {
            let docker_dir = out_directory.join_component("json");
            verify_output_dir(&docker_dir)?;
            docker_dir.create_dir_all()?;
        }

        Ok(Self {
            package_graph,
            root: input.repo_root.clone(),
            out_directory,
            full_directory,
            docker: input.docker,
            production: input.production,
            scope,
            use_gitignore: input.use_gitignore,
            uses_per_workspace_lockfiles,
            root_config: input.root_config.clone(),
            copy_plan: OnceLock::new(),
        })
    }

    /// Resolve the contents of every package directory this prune will copy in
    /// one walk of the repository.
    ///
    /// Copying a package has to honor the ignore files above it, which anchors
    /// its walk at the repository root. Doing that once per package makes the
    /// cost of a prune grow with `packages * repository fan-out`, which is
    /// most of the runtime in a repository with hundreds of packages.
    fn plan_package_copies(&self, workspaces: &[PackageName]) -> Result<(), Error> {
        let directories: Vec<AbsoluteSystemPathBuf> = workspaces
            .iter()
            .filter(|workspace| !matches!(workspace, PackageName::Root))
            .filter_map(|workspace| self.package_graph.package_task_context(workspace))
            // A package anchored at the repository root has no directory of
            // its own and is never copied as a unit.
            .filter(|context| context.directory().components().next().is_some())
            .map(|context| self.root.resolve(context.directory()))
            .collect();

        let plan = copy::CopyPlan::new(
            directories.iter().map(|directory| directory.as_ref()),
            self.use_gitignore,
            Some(&self.root),
        )?;
        let _ = self.copy_plan.set(plan);

        Ok(())
    }

    /// The planned copies, falling back to walking each source on demand for
    /// directories that were not known ahead of time.
    fn copy_plan(&self) -> &copy::CopyPlan {
        self.copy_plan
            .get_or_init(|| copy::CopyPlan::unplanned(self.use_gitignore, Some(&self.root)))
    }

    fn docker_directory(&self) -> AbsoluteSystemPathBuf {
        self.out_directory.join_component("json")
    }

    fn copy_file(
        &self,
        path: &AnchoredSystemPath,
        destination: Option<CopyDestination>,
    ) -> Result<(), Error> {
        let from_path = self.root.resolve(path);
        if !from_path.try_exists()? {
            trace!("{from_path} doesn't exist, skipping copying");
            return Ok(());
        }
        let full_to = self.full_directory.resolve(path);
        copy_output_file(&self.full_directory, &from_path, &full_to)?;
        if matches!(destination, Some(CopyDestination::All))
            && self.out_directory != self.full_directory
        {
            let out_to = self.out_directory.resolve(path);
            copy_output_file(&self.out_directory, &from_path, &out_to)?;
        }
        if self.docker
            && matches!(
                destination,
                Some(CopyDestination::Docker) | Some(CopyDestination::All)
            )
        {
            let docker_dir = self.docker_directory();
            let docker_to = docker_dir.resolve(path);
            copy_output_file(&docker_dir, &from_path, &docker_to)?;
        }
        Ok(())
    }

    fn copy_patch_file(&self, patch: &RelativeUnixPathBuf) -> Result<(), Error> {
        // Revalidate at the copy boundary and read only the canonical source
        // that was checked. Never traverse the original symlink/.. path again.
        let source = resolve_patch_source_path(&self.root, patch)?;
        let full_to = self.validate_patch_destination_path(patch, &self.full_directory)?;
        let docker_to = self
            .docker
            .then(|| self.validate_patch_destination_path(patch, &self.docker_directory()))
            .transpose()?;
        let Some(source) = source else {
            return Ok(());
        };
        copy_output_file(&self.full_directory, &source, &full_to)?;
        if let Some(docker_to) = docker_to {
            let docker_dir = self.docker_directory();
            copy_output_file(&docker_dir, &source, &docker_to)?;
        }
        Ok(())
    }

    fn validate_patch_destination_path(
        &self,
        patch: &RelativeUnixPathBuf,
        destination_root: &AbsoluteSystemPath,
    ) -> Result<AbsoluteSystemPathBuf, Error> {
        let destination_root_realpath = destination_root.to_realpath()?;
        let patch_path = destination_root.join_unix_path(patch);

        if !patch_path.starts_with(destination_root.as_std_path()) {
            return Err(Error::InvalidPatchPath(patch.clone()));
        }

        if patch_path.symlink_metadata().is_ok() {
            let patch_realpath = patch_path.to_realpath()?;
            if !patch_realpath.starts_with(destination_root_realpath.as_std_path()) {
                return Err(Error::InvalidPatchPath(patch.clone()));
            }
        }

        for ancestor in patch_path.ancestors().skip(1) {
            if ancestor.try_exists()? {
                let ancestor_realpath = ancestor.to_realpath()?;
                if !ancestor_realpath.starts_with(destination_root_realpath.as_std_path()) {
                    return Err(Error::InvalidPatchPath(patch.clone()));
                }
                break;
            }
        }

        // Return the normalized path so copying cannot follow components that
        // were eliminated during validation (particularly symlink/..).
        Ok(patch_path)
    }

    /// Materialize a rendered JavaScript prune artifact set with path-safe
    /// writes. Contains no lockfile/manifest/patch format interpretation.
    fn materialize_javascript_render(
        &self,
        root_definition: &AnchoredSystemPath,
        rendered: &JavaScriptPruneRenderResult,
    ) -> Result<(), Error> {
        match &rendered.lockfile {
            JavaScriptPruneLockfileArtifact::CopyOriginalRoot => {
                // Per-workspace lockfiles are already in the pruned output from
                // recursive_copy in copy_workspace. Copy the original root
                // lockfile as-is (it only contains root-level dependencies).
                let original_root_lockfile = self.root.join_component(rendered.lockfile_name);
                let out_lockfile = self.out_directory.join_component(rendered.lockfile_name);
                copy_output_file(&self.out_directory, &original_root_lockfile, &out_lockfile)?;
                if self.docker {
                    let docker_dir = self.docker_directory();
                    let docker_lockfile = docker_dir.join_component(rendered.lockfile_name);
                    copy_output_file(&docker_dir, &original_root_lockfile, &docker_lockfile)?;
                }
            }
            JavaScriptPruneLockfileArtifact::Encoded(lockfile_contents) => {
                let source_perms =
                    regular_source_permissions(&self.root.join_component(rendered.lockfile_name));
                let lockfile_path = self.out_directory.join_component(rendered.lockfile_name);
                write_output_file(
                    &self.out_directory,
                    &lockfile_path,
                    lockfile_contents,
                    source_perms.as_ref(),
                )?;
                if self.docker {
                    let docker_dir = self.docker_directory();
                    let docker_lockfile = docker_dir.join_component(rendered.lockfile_name);
                    write_output_file(
                        &docker_dir,
                        &docker_lockfile,
                        lockfile_contents,
                        source_perms.as_ref(),
                    )?;
                }
            }
        }

        if let Some(pruned_json_contents) = &rendered.root_package_json_contents {
            let original = self.root.resolve(root_definition);
            let permissions = regular_source_permissions(&original);
            let new_package_json_path = self.full_directory.resolve(root_definition);
            write_output_file(
                &self.full_directory,
                &new_package_json_path,
                pruned_json_contents.as_bytes(),
                permissions.as_ref(),
            )?;
            if self.docker {
                let docker_dir = self.docker_directory();
                let docker_package_json = docker_dir.resolve(root_definition);
                copy_output_file(&docker_dir, &new_package_json_path, &docker_package_json)?;
            }
        } else {
            self.copy_file(root_definition, Some(CopyDestination::Docker))?;
        }

        for patch in &rendered.pruned_patches {
            self.copy_patch_file(patch)?;
        }

        if let Some(workspace_config) = &rendered.workspace_config {
            let ws_path = AnchoredSystemPathBuf::from_raw(workspace_config.path)?;
            let source_perms = regular_source_permissions(&self.root.resolve(&ws_path));
            let out_ws = self.out_directory.resolve(&ws_path);
            write_output_file(
                &self.out_directory,
                &out_ws,
                workspace_config.contents.as_bytes(),
                source_perms.as_ref(),
            )?;
            if self.full_directory != self.out_directory {
                let full_ws = self.full_directory.resolve(&ws_path);
                write_output_file(
                    &self.full_directory,
                    &full_ws,
                    workspace_config.contents.as_bytes(),
                    source_perms.as_ref(),
                )?;
            }
            if self.docker {
                let docker_dir = self.docker_directory();
                let docker_ws = docker_dir.resolve(&ws_path);
                write_output_file(
                    &docker_dir,
                    &docker_ws,
                    workspace_config.contents.as_bytes(),
                    source_perms.as_ref(),
                )?;
            }
        }

        Ok(())
    }

    fn copy_directory(
        &self,
        path: &AnchoredSystemPath,
        destination: Option<CopyDestination>,
    ) -> Result<(), Error> {
        let from_path = self.root.resolve(path);
        if !from_path.try_exists()? {
            trace!("{from_path} doesn't exist, skipping copying");
            return Ok(());
        }
        let full_to = self.full_directory.resolve(path);
        self.copy_plan().copy(&from_path, full_to)?;
        if matches!(destination, Some(CopyDestination::All)) {
            let out_to = self.out_directory.resolve(path);
            self.copy_plan().copy(&from_path, out_to)?;
        }
        if self.docker
            && matches!(
                destination,
                Some(CopyDestination::Docker) | Some(CopyDestination::All)
            )
        {
            let docker_to = self.docker_directory().resolve(path);
            self.copy_plan().copy(&from_path, docker_to)?;
        }
        Ok(())
    }

    /// Copy a non-JavaScript package's directory into the pruned output.
    /// Mirrors [`Self::copy_workspace`], except the docker "json" layer
    /// receives the package's actual manifest (e.g. `Cargo.toml`) rather
    /// than a `package.json`, and there are no npm bin stubs to create.
    fn copy_package_dir(
        &self,
        package_directory: &AnchoredSystemPath,
        definition_path: &AnchoredSystemPath,
    ) -> Result<(), Error> {
        let original_dir = self.root.resolve(package_directory);
        let abs_manifest_path = self.root.resolve(definition_path);
        if !original_dir.contains(&abs_manifest_path) {
            return Err(Error::MissingPackageDefinition(PackageName::Other(
                package_directory.to_string(),
            )));
        }
        let metadata = original_dir.symlink_metadata()?;
        let target_dir = self.full_directory.resolve(package_directory);
        target_dir.create_dir_all_with_permissions(metadata.permissions())?;

        self.copy_plan().copy(&original_dir, &target_dir)?;

        if self.docker {
            let docker_package_dir = self.docker_directory().resolve(package_directory);
            docker_package_dir.ensure_dir()?;
            if let Some(manifest_name) = abs_manifest_path.file_name() {
                copy::copy_file(
                    &abs_manifest_path,
                    docker_package_dir.join_component(manifest_name),
                )?;
            }
        }

        Ok(())
    }

    fn copy_workspace(
        &self,
        workspace: &PackageName,
        workspace_directory: &AnchoredSystemPath,
        definition_path: &AnchoredSystemPath,
        excluded_dev_workspaces: &HashSet<String>,
    ) -> Result<(), Error> {
        let package_json_path = self.root.resolve(definition_path);
        let original_dir = self.root.resolve(workspace_directory);
        if !original_dir.contains(&package_json_path) {
            return Err(Error::MissingPackageDefinition(workspace.clone()));
        }
        let definition_name = package_json_path
            .file_name()
            .ok_or(Error::WorkspaceAtFilesystemRoot)?;
        // Load from the authoritative definition path, not retained graph data.
        let workspace_package_json =
            PackageJson::load(&package_json_path).map_err(|error| match error {
                turborepo_repository::package_json::Error::Io(io)
                    if io.kind() == ErrorKind::NotFound =>
                {
                    Error::MissingPackageDefinition(workspace.clone())
                }
                other => Error::PackageJson(other),
            })?;
        let pruned_package_json = if excluded_dev_workspaces.is_empty() {
            None
        } else {
            let mut value: serde_json::Value =
                serde_json::from_str(&package_json_path.read_to_string()?)?;
            if prune_package_json_dev_dependencies(
                &mut value,
                excluded_dev_workspaces,
                &self.workspace_dependency_names(workspace),
            ) {
                let mut contents = serde_json::to_string_pretty(&value)?;
                contents.push('\n');
                Some(contents)
            } else {
                None
            }
        };
        let metadata = original_dir.symlink_metadata()?;
        let target_dir = self.full_directory.resolve(workspace_directory);
        target_dir.create_dir_all_with_permissions(metadata.permissions())?;

        self.copy_plan().copy(&original_dir, &target_dir)?;
        if let Some(contents) = &pruned_package_json {
            target_dir
                .join_component(definition_name)
                .create_with_contents(contents)?;
        }

        if self.docker {
            let docker_workspace_dir = self.docker_directory().resolve(workspace_directory);
            docker_workspace_dir.ensure_dir()?;
            let docker_package_json = docker_workspace_dir.join_component(definition_name);
            if let Some(contents) = &pruned_package_json {
                docker_package_json.ensure_dir()?;
                docker_package_json.create_with_contents(contents)?;
            } else {
                copy::copy_file(&package_json_path, docker_package_json)?;
            }
            self.create_docker_bin_stubs(
                &workspace_package_json,
                &original_dir,
                &docker_workspace_dir,
            )?;

            // Per-workspace lockfiles are a pnpm feature, so a package manager
            // is always present here.
            if let Some(package_manager) = self
                .package_graph
                .javascript()
                .package_manager()
                .filter(|_| self.uses_per_workspace_lockfiles)
            {
                let lockfile_name = package_manager.lockfile_name();
                let ws_lockfile = original_dir.join_component(lockfile_name);
                if ws_lockfile.try_exists()? {
                    copy::copy_file(
                        &ws_lockfile,
                        docker_workspace_dir.join_component(lockfile_name),
                    )?;
                }
            }
        }

        Ok(())
    }

    fn create_docker_bin_stubs(
        &self,
        package_json: &PackageJson,
        original_dir: &turbopath::AbsoluteSystemPath,
        docker_workspace_dir: &turbopath::AbsoluteSystemPath,
    ) -> Result<(), Error> {
        for bin_path in bin_paths(package_json) {
            let Ok(relative_bin_path) = RelativeUnixPathBuf::new(bin_path) else {
                trace!("bin entry {bin_path} is not relative, skipping stub");
                continue;
            };

            let original_bin_path = original_dir.join_unix_path(&relative_bin_path);
            if !original_bin_path.starts_with(original_dir.as_std_path()) {
                trace!("bin entry {bin_path} escapes workspace, skipping stub");
                continue;
            }

            let docker_bin_path = docker_workspace_dir.join_unix_path(relative_bin_path);
            if !docker_bin_path.try_exists()? {
                docker_bin_path.ensure_dir()?;
                docker_bin_path.create_with_contents("")?;
            }
        }

        Ok(())
    }

    /// Copy directories for `file:` protocol dependencies into the pruned
    /// output. These are local packages referenced by path that aren't
    /// workspaces, so they wouldn't otherwise be included.
    fn copy_file_dependencies(&self, workspace_names: &[String]) -> Result<(), Error> {
        let all_workspaces = std::iter::once(PackageName::Root).chain(
            workspace_names
                .iter()
                .map(|name| PackageName::Other(name.clone())),
        );

        // Several retained workspaces can declare the same `file:` dependency
        // (e.g. two apps both using `file:../../vendor/sdk`). Every reference
        // that survives the checks below resolves to the same anchored source
        // path, so copying per reference would walk and copy the identical
        // directory into the same destinations once per reference. Track the
        // sources already copied so each distinct dependency is copied once
        // per destination. Only exact normalized paths are deduplicated:
        // overlapping ancestor/descendant paths and symlink aliases are not
        // collapsed.
        let mut copied_sources: HashSet<AnchoredSystemPathBuf> = HashSet::new();

        for workspace in all_workspaces {
            let context = self.package_context(&workspace)?;
            let workspace_abs_dir = self.root.resolve(context.directory());

            // `file:` dependencies from declaration knowledge.
            for declaration in context.external_declarations().iter() {
                let Some(path_str) = declaration.specifier().strip_prefix("file:") else {
                    continue;
                };

                let Ok(relative_path) = RelativeUnixPathBuf::new(path_str) else {
                    continue;
                };

                // Resolve the file: path relative to the workspace directory.
                // join_unix_path normalizes the result (resolves ..)
                let abs_dep_path = workspace_abs_dir.join_unix_path(relative_path);

                // Skip if the path is outside the repo root
                let Ok(anchored) = AnchoredSystemPathBuf::new(&self.root, &abs_dep_path) else {
                    trace!(
                        "file: dependency {path_str} from {workspace} is outside repo root, \
                         skipping"
                    );
                    continue;
                };

                if !abs_dep_path.try_exists()? {
                    trace!("file: dependency {path_str} from {workspace} doesn't exist, skipping");
                    continue;
                }

                if copied_sources.contains(&anchored) {
                    trace!(
                        "file: dependency {path_str} from {workspace} -> {} was already copied, \
                         skipping duplicate",
                        anchored
                    );
                    continue;
                }
                copied_sources.insert(anchored.clone());

                trace!(
                    "Copying file: dependency {path_str} from {workspace} -> {}",
                    anchored
                );

                self.copy_directory(&anchored, Some(CopyDestination::Docker))?;
            }
        }

        Ok(())
    }

    /// Workspaces the lockfile links into the selection that are neither part
    /// of it nor already known.
    fn linked_workspaces(
        &self,
        selection: &PruneSelectionPlan,
        known: &[PackageName],
    ) -> Result<Vec<PackageName>, Error> {
        let Some(lockfile) = self.package_graph.javascript().lockfile() else {
            return Ok(Vec::new());
        };
        let linked = lockfile.linked_workspaces(&selection.javascript_paths)?;
        if linked.is_empty() {
            return Ok(Vec::new());
        }
        let linked: HashSet<_> = linked.into_iter().collect();
        Ok(self
            .package_graph
            .package_task_contexts()
            .filter(|context| linked.contains(context.directory().to_unix().as_str()))
            .map(|context| context.package().clone())
            .filter(|package| !selection.workspaces.contains(package) && !known.contains(package))
            .collect())
    }

    /// Names of the workspaces a package depends on, whatever the specifier
    /// that made the package graph link them.
    fn workspace_dependency_names(&self, package: &PackageName) -> HashSet<String> {
        self.package_graph
            .immediate_dependencies(&PackageNode::Workspace(package.clone()))
            .into_iter()
            .flatten()
            .filter_map(|dependency| match dependency {
                PackageNode::Workspace(package) => self
                    .package_graph
                    .package_selectors(package)
                    .map(|(name, _)| name.to_owned()),
                _ => None,
            })
            .collect()
    }

    fn internal_dependencies(&self, linked: &[PackageName]) -> Result<Vec<PackageName>, Error> {
        // Install-oriented package closure including required same-name peer
        // workspaces — from relationship knowledge, not PackageJson peer tables.
        let seeds: Vec<_> = self.scope.iter().chain(linked).cloned().collect();
        let mode = if self.production {
            turborepo_repository::package_graph::PruneDependencyMode::ProductionOnly
        } else {
            turborepo_repository::package_graph::PruneDependencyMode::IncludeDevDependencies
        };
        Ok(self
            .package_graph
            .prune_relationships()
            .package_closure(&seeds, mode)?)
    }

    fn lockfile_keys(&self, workspaces: &[PackageName]) -> Result<Vec<String>, Error> {
        let mut keys = self
            .package_graph
            .external_package_identities_for_packages(workspaces.iter())
            .into_iter()
            .map(|identity| identity.key().to_string())
            .collect::<HashSet<_>>();

        let lockfile = self
            .package_graph
            .javascript()
            .lockfile()
            .ok_or(Error::MissingLockfile)?;

        for workspace in workspaces {
            let context = self.package_context(workspace)?;
            // Required external peers (not same-workspace packages) from
            // declaration knowledge — not PackageJson peer tables.
            let peer_dependencies = self
                .package_graph
                .required_external_peer_declarations(workspace)
                .map(|(name, specifier)| (name.to_string(), specifier.to_string()))
                .collect::<BTreeMap<_, _>>();

            if peer_dependencies.is_empty() {
                continue;
            }

            let workspace_path = context.directory().to_unix();
            keys.extend(
                turborepo_lockfiles::transitive_closure(
                    lockfile,
                    workspace_path.as_str(),
                    peer_dependencies,
                    false,
                )?
                .into_iter()
                .map(|pkg| pkg.key),
            );
        }

        let mut keys = keys.into_iter().collect::<Vec<_>>();
        keys.sort();
        Ok(keys)
    }

    /// Copy files matched by `globalDependencies` globs when the
    /// `pruneIncludesGlobalFiles` future flag is enabled.
    fn copy_global_dependencies(&self, root_config: &RootConfig) -> Result<(), Error> {
        if !root_config.future_flags().prune_includes_global_files {
            return Ok(());
        }

        let Some(global_deps) = &root_config.raw.global_dependencies else {
            return Ok(());
        };

        let global_dep_globs: Vec<&str> = global_deps.iter().map(|s| s.value.as_ref()).collect();
        if global_dep_globs.is_empty() {
            return Ok(());
        }

        let (raw_inclusions, raw_exclusions): (Vec<&str>, Vec<&str>) =
            global_dep_globs.iter().partition(|g| !g.starts_with('!'));

        let inclusions = raw_inclusions
            .iter()
            .map(|i| ValidatedGlob::from_str(i))
            .collect::<Result<Vec<_>, _>>()?;
        let exclusions = raw_exclusions
            .iter()
            .map(|e| ValidatedGlob::from_str(e.strip_prefix('!').unwrap_or(e)))
            .collect::<Result<Vec<_>, _>>()?;

        let matched_files =
            globwalk::globwalk(&self.root, &inclusions, &exclusions, WalkType::Files)?;

        for file_path in &matched_files {
            let anchored = AnchoredSystemPathBuf::new(&self.root, file_path)?;
            // turbo.json is already written by copy_turbo_json as a pruned
            // version. Don't overwrite it with the original.
            if anchored.as_str() == CONFIG_FILE || anchored.as_str() == CONFIG_FILE_JSONC {
                continue;
            }
            trace!("Copying global dependency: {}", anchored);
            self.copy_file(&anchored, Some(CopyDestination::Docker))?;
        }

        Ok(())
    }

    fn copy_turbo_json(
        &self,
        root_config: &RootConfig,
        turbo_json_name: &AnchoredSystemPath,
        workspaces: &[String],
        managed_setup: bool,
    ) -> Result<(), Error> {
        // A retained package can have both a shared definition and a more
        // specific toolchain override, regardless of its current graph ID.
        let selectors = workspaces
            .iter()
            .filter_map(|identity| {
                self.package_graph
                    .package_selectors(&PackageName::from(identity.as_str()))
                    .map(|(bare, qualified)| [bare.to_owned(), qualified])
            })
            .flatten()
            .collect::<Vec<_>>();
        let pruned_turbo_json = root_config.prune_tasks(&selectors);
        let new_turbo_path = self.full_directory.resolve(turbo_json_name);
        new_turbo_path.create_with_contents(serde_json::to_string_pretty(&pruned_turbo_json)?)?;
        if self.docker && managed_setup {
            copy::copy_file(
                new_turbo_path,
                self.docker_directory().resolve(turbo_json_name),
            )?;
        }

        Ok(())
    }

    fn root_turbo_json(
        &self,
    ) -> Result<Option<(Cow<'_, RootConfig>, &'static AnchoredSystemPath)>, Error> {
        self.get_turbo_json(turbo_json())
            .transpose()
            .or_else(|| self.get_turbo_json(turbo_jsonc()).transpose())
            .transpose()
    }

    fn get_turbo_json<'b>(
        &self,
        turbo_json_name: &'b AnchoredSystemPath,
    ) -> Result<Option<(Cow<'_, RootConfig>, &'b AnchoredSystemPath)>, Error> {
        let original_turbo_path = self.root.resolve(turbo_json_name);
        if let Some(root_config) = self
            .root_config
            .as_ref()
            .filter(|root| root.path == original_turbo_path)
        {
            return Ok(Some((Cow::Borrowed(root_config), turbo_json_name)));
        }

        let Some(root_config) = RootConfig::read(&self.root, &original_turbo_path)? else {
            return Ok(None);
        };
        Ok(Some((Cow::Owned(root_config), turbo_json_name)))
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::{BTreeMap, HashMap, HashSet},
        fs,
        sync::{Arc, OnceLock},
    };

    use serde_json::json;
    use turbopath::AbsoluteSystemPathBuf;
    use turborepo_errors::Spanned;
    use turborepo_repository::{
        cargo,
        discovery::{DiscoveryResponse, PackageDiscovery},
        go,
        native_tasks::{
            NativeCommandArguments, NativeCommandProgram, NativeTask, WorkingDirectoryPolicy,
        },
        package_graph::{PackageGraph, PackageName},
        package_json::PackageJson,
        package_manager::PackageManager,
        prune_knowledge::{PruneDomain, PruneDomainId, PrunePlan},
        relationships::{DependencyKind, Relationship},
        task_contracts::{PrunePackageMode, ScopeTaskContract},
        toolchain::{
            DiscoverPackageScopesFuture, DiscoverPackagesFuture, DiscoveredPackage,
            DiscoveredPackageScopes, DiscoveredPackages, RepositoryContributor, ToolchainId,
            WorkspaceRoot,
        },
        uv,
    };

    use super::{
        ADDITIONAL_FILES, ColorConfig, CommandEventBuilder, Error, FutureFlags, Prune, PruneInput,
        PruneSelectionPlan, finalized_path_is_contained, plan_native_domains,
        resolve_prune_targets, sync_prune_finalize_files,
    };

    struct MockDiscovery;

    #[test]
    fn finalized_files_are_synchronized_nonfatally() {
        let tempdir = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tempdir.path()).unwrap();
        let full = root.join_component("full");
        let json = root.join_component("json");
        full.create_dir_all().unwrap();
        json.create_dir_all().unwrap();
        full.join_component("Cargo.lock")
            .create_with_contents("canonical")
            .unwrap();
        json.join_component("Cargo.lock")
            .create_with_contents("stale")
            .unwrap();

        sync_prune_finalize_files(&full, &json, vec!["missing".into(), "Cargo.lock".into()]);

        assert_eq!(
            json.join_component("Cargo.lock").read_to_string().unwrap(),
            "canonical"
        );
    }

    #[cfg(unix)]
    #[test]
    fn finalized_files_reject_path_escapes() {
        let tempdir = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tempdir.path()).unwrap();
        let full = root.join_component("full");
        let json = root.join_component("json");
        full.create_dir_all().unwrap();
        json.create_dir_all().unwrap();

        let traversal = full.join_component("..").join_component("outside.lock");
        assert!(!finalized_path_is_contained(&full, &traversal));

        let source_target = root.join_component("source-target.lock");
        fs::write(source_target.as_std_path(), "outside source").unwrap();
        let source_link = full.join_component("source-link.lock");
        std::os::unix::fs::symlink(source_target.as_std_path(), source_link.as_std_path()).unwrap();
        let source_copy = json.join_component("source-link.lock");
        fs::write(source_copy.as_std_path(), "stale").unwrap();

        let internal_source_target = full.join_component("internal-source-target.lock");
        fs::write(internal_source_target.as_std_path(), "inside source").unwrap();
        let internal_source_link = full.join_component("internal-source-link.lock");
        std::os::unix::fs::symlink(
            internal_source_target.as_std_path(),
            internal_source_link.as_std_path(),
        )
        .unwrap();
        let internal_source_copy = json.join_component("internal-source-link.lock");
        fs::write(internal_source_copy.as_std_path(), "stale").unwrap();

        let destination_target = root.join_component("destination-target.lock");
        fs::write(destination_target.as_std_path(), "outside destination").unwrap();
        full.join_component("destination-link.lock")
            .create_with_contents("canonical")
            .unwrap();
        let destination_link = json.join_component("destination-link.lock");
        std::os::unix::fs::symlink(
            destination_target.as_std_path(),
            destination_link.as_std_path(),
        )
        .unwrap();

        sync_prune_finalize_files(
            &full,
            &json,
            vec![
                "source-link.lock".into(),
                "internal-source-link.lock".into(),
                "destination-link.lock".into(),
            ],
        );

        assert_eq!(
            fs::read_to_string(source_target.as_std_path()).unwrap(),
            "outside source"
        );
        assert_eq!(
            fs::read_to_string(destination_target.as_std_path()).unwrap(),
            "outside destination"
        );
        assert_eq!(
            fs::read_to_string(source_copy.as_std_path()).unwrap(),
            "stale"
        );
        assert_eq!(
            fs::read_to_string(internal_source_copy.as_std_path()).unwrap(),
            "stale"
        );
    }

    impl PackageDiscovery for MockDiscovery {
        async fn discover_packages(
            &self,
        ) -> Result<DiscoveryResponse, turborepo_repository::discovery::Error> {
            Ok(DiscoveryResponse {
                package_manager: PackageManager::Npm,
                workspaces: vec![],
            })
        }

        async fn discover_packages_blocking(
            &self,
        ) -> Result<DiscoveryResponse, turborepo_repository::discovery::Error> {
            self.discover_packages().await
        }
    }

    #[derive(Debug)]
    struct NativePlanDomain(PruneDomainId);

    impl PruneDomain for NativePlanDomain {
        fn id(&self) -> &PruneDomainId {
            &self.0
        }

        fn plan(
            &self,
            kept: &[String],
        ) -> Result<Option<PrunePlan>, turborepo_repository::prune_knowledge::Error> {
            Ok((!kept.is_empty()).then(|| PrunePlan {
                copy_paths: vec![format!("{}.lock", self.0)],
                ..Default::default()
            }))
        }
    }

    struct NativePruneObservation {
        root: AbsoluteSystemPathBuf,
        domain: PruneDomainId,
    }

    impl RepositoryContributor for NativePruneObservation {
        fn id(&self) -> ToolchainId {
            ToolchainId::RUST
        }

        fn discover_packages(&self) -> DiscoverPackagesFuture<'_> {
            Box::pin(async move {
                let native_contract = || {
                    ScopeTaskContract::derived(
                        ToolchainId::RUST,
                        None,
                        BTreeMap::new(),
                        BTreeMap::new(),
                    )
                    .with_prune_package_mode(PrunePackageMode::NativeDomain(self.domain.clone()))
                };
                Ok(DiscoveredPackages::new(
                    vec![
                        DiscoveredPackage::package(
                            Some("cargo-app".to_string()),
                            self.root.join_components(&["crates", "app", "Cargo.toml"]),
                        )
                        .with_native_relationships(Vec::new())
                        .with_task_contract(native_contract()),
                        DiscoveredPackage::aggregate(
                            "cargo-workspace".to_string(),
                            self.root.join_component("Cargo.toml"),
                        )
                        .with_native_relationships(vec![Relationship::internal(
                            "cargo-app",
                            DependencyKind::Production,
                        )])
                        .with_task_contract(native_contract()),
                    ],
                    vec![WorkspaceRoot::new("cargo", self.root.clone())],
                )
                .with_prune_domain(Arc::new(NativePlanDomain(self.domain.clone()))))
            })
        }

        fn discover_package_scopes(&self) -> DiscoverPackageScopesFuture<'_> {
            Box::pin(async move {
                let observed = self.discover_packages().await?;
                Ok(DiscoveredPackageScopes::from_full_observation(
                    observed.packages(),
                    observed.workspace_roots(),
                ))
            })
        }
    }

    /// Add two independent native domains to the existing JS/Cargo graph.
    /// Scope identity and prune intent come from observations, not executables.
    struct OtherNativePruneObservation {
        root: AbsoluteSystemPathBuf,
        domain: PruneDomainId,
        toolchain: ToolchainId,
    }

    impl RepositoryContributor for OtherNativePruneObservation {
        fn id(&self) -> ToolchainId {
            self.toolchain.clone()
        }

        fn discover_packages(&self) -> DiscoverPackagesFuture<'_> {
            Box::pin(async move {
                let (member, aggregate, manifest, root_manifest) =
                    if self.toolchain == ToolchainId::GO {
                        ("go-app", "go-workspace", "apps/go/go.mod", "go.work")
                    } else {
                        (
                            "py-app",
                            "python-workspace",
                            "packages/python/pyproject.toml",
                            "pyproject.toml",
                        )
                    };
                let contract = || {
                    ScopeTaskContract::derived(
                        self.toolchain.clone(),
                        None,
                        BTreeMap::new(),
                        BTreeMap::new(),
                    )
                    .with_prune_package_mode(PrunePackageMode::NativeDomain(self.domain.clone()))
                };
                let member_path = self
                    .root
                    .join_components(&manifest.split('/').collect::<Vec<_>>());
                Ok(DiscoveredPackages::new(
                    vec![
                        DiscoveredPackage::package(Some(member.into()), member_path)
                            .with_native_relationships(Vec::new())
                            .with_native_tasks(vec![NativeTask::command_task(
                                "build",
                                format!("{} build", self.toolchain),
                                NativeCommandProgram::Tool(self.toolchain.as_str().into()),
                                NativeCommandArguments::new(vec!["build".into()]),
                                None,
                                WorkingDirectoryPolicy::RepositoryRoot,
                            )])
                            .with_task_contract(contract()),
                        DiscoveredPackage::aggregate(
                            aggregate.into(),
                            self.root.join_component(root_manifest),
                        )
                        .with_native_relationships(vec![Relationship::internal(
                            member,
                            DependencyKind::Production,
                        )])
                        .with_task_contract(contract()),
                    ],
                    vec![WorkspaceRoot::new(
                        self.toolchain.as_str(),
                        self.root.clone(),
                    )],
                )
                .with_prune_domain(Arc::new(NativePlanDomain(self.domain.clone()))))
            })
        }

        fn discover_package_scopes(&self) -> DiscoverPackageScopesFuture<'_> {
            Box::pin(async move {
                let observed = self.discover_packages().await?;
                Ok(DiscoveredPackageScopes::from_full_observation(
                    observed.packages(),
                    observed.workspace_roots(),
                ))
            })
        }
    }

    async fn cargo_prune_graph(
        root: &AbsoluteSystemPathBuf,
        include_javascript: bool,
    ) -> PackageGraph {
        let native = || {
            Arc::new(NativePruneObservation {
                root: root.clone(),
                domain: cargo::PRUNE_DOMAIN.clone(),
            })
        };
        if include_javascript {
            PackageGraph::builder(
                root,
                PackageJson::from_value(json!({
                    "name": "repo",
                    "packageManager": "npm@10.5.0"
                }))
                .unwrap(),
            )
            .with_package_discovery(MockDiscovery)
            .with_package_jsons(Some(HashMap::from([(
                root.join_components(&["packages", "js-pkg", "package.json"]),
                PackageJson::from_value(json!({ "name": "js-pkg" })).unwrap(),
            )])))
            .with_contributor(native())
            .build()
            .await
            .unwrap()
        } else {
            PackageGraph::builder_optional(root, None)
                .with_contributor(native())
                .build()
                .await
                .unwrap()
        }
    }

    fn in_memory_prune(
        root: &AbsoluteSystemPathBuf,
        package_graph: PackageGraph,
        scope: Vec<PackageName>,
        docker: bool,
    ) -> Prune {
        let out_directory = root.join_component("out");
        Prune {
            package_graph,
            root: root.clone(),
            out_directory: out_directory.clone(),
            full_directory: if docker {
                out_directory.join_component("full")
            } else {
                out_directory
            },
            docker,
            production: false,
            scope,
            use_gitignore: false,
            uses_per_workspace_lockfiles: false,
            root_config: None,
            copy_plan: OnceLock::new(),
        }
    }

    fn prune_input(root: &AbsoluteSystemPathBuf, future_flags: FutureFlags) -> PruneInput {
        PruneInput {
            repo_root: root.clone(),
            color_config: ColorConfig::new(true),
            scope: vec!["cargo-app".to_string()],
            docker: false,
            production: false,
            output_dir: "out".to_string(),
            use_gitignore: false,
            allow_missing_package_manager: false,
            future_flags,
            root_turbo_json_path: root.join_component("turbo.json"),
            root_config: None,
        }
    }

    async fn prune_initialization_error(input: &PruneInput) -> Error {
        match Prune::new(input, CommandEventBuilder::new("prune")).await {
            Ok(_) => panic!("expected prune initialization to fail"),
            Err(error) => error,
        }
    }

    #[tokio::test]
    async fn pure_cargo_prune_plan_covers_full_and_docker_layouts_without_js_assets() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();

        for docker in [false, true] {
            let graph = cargo_prune_graph(&root, false).await;
            let scope = vec![PackageName::from("cargo-app")];
            let prune = in_memory_prune(&root, graph, scope, docker);
            let workspaces = prune.internal_dependencies(&[]).unwrap();
            let selection =
                PruneSelectionPlan::new(&prune.package_graph, workspaces, docker).unwrap();

            assert!(selection.javascript_workspaces.is_empty());
            assert!(selection.javascript_paths.is_empty());
            assert_eq!(
                selection.native_domains[&cargo::PRUNE_DOMAIN],
                ["cargo-app"]
            );
            assert_eq!(selection.docker, docker);

            let native_plans =
                plan_native_domains(&prune.package_graph, &selection.native_domains).unwrap();
            assert_eq!(native_plans.len(), 1);
            assert_eq!(native_plans[0].0, cargo::PRUNE_DOMAIN.clone());
            assert_eq!(native_plans[0].1.copy_paths, ["cargo.lock"]);
            assert!(
                !root.join_component("out").exists(),
                "planning must not materialize a prune layout"
            );
        }
    }

    #[tokio::test]
    async fn javascript_prune_plan_does_not_select_or_finalize_cargo() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();

        for docker in [false, true] {
            let graph = cargo_prune_graph(&root, true).await;
            let scope = vec![PackageName::from("js-pkg")];
            let prune = in_memory_prune(&root, graph, scope, docker);
            let workspaces = prune.internal_dependencies(&[]).unwrap();
            let selection =
                PruneSelectionPlan::new(&prune.package_graph, workspaces, docker).unwrap();

            assert_eq!(selection.javascript_paths, ["packages/js-pkg"]);
            assert!(selection.native_domains.is_empty());
            assert!(
                plan_native_domains(&prune.package_graph, &selection.native_domains)
                    .unwrap()
                    .is_empty(),
                "a JS-only plan must not finalize Cargo"
            );
            assert_eq!(selection.docker, docker);
            assert!(!root.join_component("out").exists());
        }
    }

    #[tokio::test]
    async fn cargo_prune_rejects_aggregate_targets_before_materialization() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
        let graph = cargo_prune_graph(&root, false).await;

        let error = resolve_prune_targets(&graph, &["cargo-workspace".to_string()]).unwrap_err();

        assert!(matches!(
            error,
            Error::PackageNotPruneable(name) if name == "cargo-workspace"
        ));
    }

    #[tokio::test]
    async fn pure_cargo_prune_rejects_malformed_package_json_in_process() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
        root.join_component("Cargo.toml")
            .create_with_contents("[workspace]\n")
            .unwrap();
        root.join_component("package.json")
            .create_with_contents("{")
            .unwrap();
        let future_flags = FutureFlags {
            experimental_cargo_workspaces: true,
            ..Default::default()
        };

        let error = prune_initialization_error(&prune_input(&root, future_flags)).await;

        assert!(
            error.to_string().contains("Unable to parse package.json"),
            "unexpected error: {error}"
        );
    }

    #[tokio::test]
    async fn pure_cargo_prune_requires_the_feature_for_missing_package_json() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
        root.join_component("Cargo.toml")
            .create_with_contents("[workspace]\n")
            .unwrap();

        let error = prune_initialization_error(&prune_input(&root, FutureFlags::default())).await;

        assert!(
            error.to_string().contains("Unable to read package.json"),
            "unexpected error: {error}"
        );
    }

    #[tokio::test]
    async fn pure_cargo_prune_requires_root_manifest_for_missing_package_json() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
        let future_flags = FutureFlags {
            experimental_cargo_workspaces: true,
            ..Default::default()
        };

        let error = prune_initialization_error(&prune_input(&root, future_flags)).await;

        assert!(
            error.to_string().contains("Unable to read package.json"),
            "unexpected error: {error}"
        );
    }

    #[tokio::test]
    async fn prune_selection_plan_separates_js_native_and_docker_intent_in_memory() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
        let domain = cargo::PRUNE_DOMAIN.clone();
        let go_domain = go::PRUNE_DOMAIN.clone();
        let python_domain = uv::PRUNE_DOMAIN.clone();
        let graph = PackageGraph::builder(
            &root,
            PackageJson::from_value(json!({
                "name": "repo", "packageManager": "npm@10.5.0"
            }))
            .unwrap(),
        )
        .with_package_discovery(MockDiscovery)
        .with_package_jsons(Some(HashMap::from([
            (
                root.join_components(&["packages", "app", "package.json"]),
                PackageJson::from_value(json!({
                    "name": "app", "dependencies": { "lib": "*" }
                }))
                .unwrap(),
            ),
            (
                root.join_components(&["packages", "lib", "package.json"]),
                PackageJson::from_value(json!({ "name": "lib" })).unwrap(),
            ),
        ])))
        .with_contributor(Arc::new(NativePruneObservation {
            root: root.clone(),
            domain: domain.clone(),
        }))
        .with_contributor(Arc::new(OtherNativePruneObservation {
            root: root.clone(),
            domain: go_domain.clone(),
            toolchain: ToolchainId::GO,
        }))
        .with_contributor(Arc::new(OtherNativePruneObservation {
            root: root.clone(),
            domain: python_domain.clone(),
            toolchain: ToolchainId::PYTHON,
        }))
        .build()
        .await
        .unwrap();
        let scope = ["app", "cargo-app", "go-app", "py-app"]
            .map(PackageName::from)
            .to_vec();
        let out = root.join_component("out");
        let prune = Prune {
            package_graph: graph,
            root: root.clone(),
            out_directory: out.clone(),
            full_directory: out.clone(),
            docker: true,
            production: false,
            scope,
            use_gitignore: false,
            uses_per_workspace_lockfiles: false,
            root_config: None,
            copy_plan: OnceLock::new(),
        };
        let mut closure = prune.internal_dependencies(&[]).unwrap();
        let selected = closure.iter().cloned().collect::<HashSet<_>>();
        for name in ["app", "lib", "cargo-app", "go-app", "py-app"] {
            assert!(selected.contains(&PackageName::from(name)), "{selected:?}");
        }
        assert!(selected.contains(&PackageName::Root));
        for aggregate in ["cargo-workspace", "go-workspace", "python-workspace"] {
            assert!(!selected.contains(&PackageName::from(aggregate)));
            // Task-aware selection can retain aggregate namespaces, but must
            // not copy root directories or seed a native domain with them.
            closure.push(PackageName::from(aggregate));
        }
        let plan = PruneSelectionPlan::new(&prune.package_graph, closure, true).unwrap();
        assert!(plan.docker);
        let js = plan
            .javascript_workspaces
            .iter()
            .cloned()
            .collect::<HashSet<_>>();
        assert_eq!(
            js,
            [
                PackageName::Root,
                PackageName::from("app"),
                PackageName::from("lib"),
            ]
            .into()
        );
        let mut paths = plan.javascript_paths.clone();
        paths.sort();
        assert_eq!(paths, ["packages/app", "packages/lib"]);
        for (domain, member) in [
            (&domain, "cargo-app"),
            (&go_domain, "go-app"),
            (&python_domain, "py-app"),
        ] {
            assert_eq!(plan.native_domains[domain], [member]);
            let native = prune
                .package_graph
                .prune_plan(domain, &plan.native_domains[domain])
                .unwrap()
                .expect("domain has a selected member");
            assert_eq!(native.copy_paths, [format!("{domain}.lock")]);
        }
        for aggregate in ["cargo-workspace", "go-workspace", "python-workspace"] {
            assert!(plan.workspaces.contains(&PackageName::from(aggregate)));
        }
        assert!(
            !PruneSelectionPlan::new(&prune.package_graph, plan.workspaces, false)
                .unwrap()
                .docker
        );
        assert!(!out.exists(), "planning must not create output directories");
    }

    #[tokio::test]
    async fn task_aware_prune_closes_explicit_task_owners_before_layout() {
        use super::{ColorConfig, FutureFlags, PruneInput, tasks};

        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
        let config = root.join_component("turbo.json");
        config
            .create_with_contents(
                json!({
                    "tasks": {
                        "build": {}, "generate": {},
                        "web#build": {
                            "dependsOn": [
                                "tool#generate", "cargo-workspace#generate",
                                "go-app#build", "py-app#build"
                            ]
                        },
                        "cargo-workspace#generate": {
                            "dependsOn": ["cargo-workspace#check"]
                        },
                        "cargo-workspace#check": {
                            "cache": false,
                            "env": ["AGGREGATE_CHECK"],
                            "dependsOn": ["cargo-app#build"]
                        },
                        "tool#generate": {"dependsOn": ["leaf#generate"]}
                    }
                })
                .to_string(),
            )
            .unwrap();
        let manifests = [
            (
                "web",
                json!({
                    "scripts": {"build": "echo web"},
                    "dependencies": {"install": "*"},
                    "devDependencies": {"dev-only": "*"}
                }),
            ),
            ("install", json!({"scripts": {"build": "echo install"}})),
            ("dev-only", json!({"scripts": {"build": "echo dev"}})),
            ("tool", json!({"scripts": {"generate": "echo tool"}})),
            ("leaf", json!({"scripts": {"generate": "echo leaf"}})),
            ("unrelated", json!({"scripts": {"build": "echo unrelated"}})),
        ]
        .into_iter()
        .map(|(name, fields)| {
            let mut fields = fields;
            fields["name"] = json!(name);
            (
                root.join_components(&["packages", name, "package.json"]),
                PackageJson::from_value(fields).unwrap(),
            )
        })
        .collect();
        let graph = PackageGraph::builder(
            &root,
            PackageJson::from_value(json!({
                "name": "repo", "packageManager": "npm@10.5.0",
                "workspaces": ["packages/*"]
            }))
            .unwrap(),
        )
        .with_package_discovery(MockDiscovery)
        .with_package_jsons(Some(manifests))
        .with_contributor(Arc::new(NativePruneObservation {
            root: root.clone(),
            domain: cargo::PRUNE_DOMAIN.clone(),
        }))
        .with_contributor(Arc::new(OtherNativePruneObservation {
            root: root.clone(),
            domain: go::PRUNE_DOMAIN.clone(),
            toolchain: ToolchainId::GO,
        }))
        .with_contributor(Arc::new(OtherNativePruneObservation {
            root: root.clone(),
            domain: uv::PRUNE_DOMAIN.clone(),
            toolchain: ToolchainId::PYTHON,
        }))
        .without_external_dependencies()
        .build()
        .await
        .unwrap();
        let scope = vec![PackageName::from("web")];
        let output = root.join_component("out");
        let mut prune = Prune {
            package_graph: graph,
            root: root.clone(),
            out_directory: output.clone(),
            full_directory: output.clone(),
            docker: true,
            production: false,
            scope,
            use_gitignore: false,
            uses_per_workspace_lockfiles: false,
            root_config: None,
            copy_plan: OnceLock::new(),
        };
        let invalid_config = root.join_components(&["packages", "web", "turbo.json"]);
        invalid_config.ensure_dir().unwrap();
        invalid_config.create_with_contents("not JSON").unwrap();
        // Legacy closure must not load task configuration when task-aware
        // selection is disabled, even if the selected package config is bad.
        let initial = prune.internal_dependencies(&[]).unwrap();
        prune.production = true;
        let production = prune.internal_dependencies(&[]).unwrap();
        prune.production = false;
        let production_set = production.into_iter().collect::<HashSet<_>>();
        assert!(production_set.contains(&PackageName::from("install")));
        assert!(!production_set.contains(&PackageName::from("dev-only")));
        std::fs::remove_file(invalid_config.as_std_path()).unwrap();
        let initial_set = initial.iter().cloned().collect::<HashSet<_>>();
        for name in ["web", "install", "dev-only"] {
            assert!(initial_set.contains(&PackageName::from(name)));
        }
        for name in ["tool", "leaf", "go-app", "py-app", "unrelated"] {
            assert!(!initial_set.contains(&PackageName::from(name)));
        }
        let input = PruneInput {
            repo_root: root.clone(),
            color_config: ColorConfig::new(true),
            scope: vec!["web".to_string()],
            docker: true,
            production: false,
            output_dir: "out".into(),
            use_gitignore: false,
            allow_missing_package_manager: false,
            future_flags: FutureFlags {
                affected_using_task_inputs: true,
                ..Default::default()
            },
            root_turbo_json_path: config,
            root_config: None,
        };
        let retained =
            tasks::retain_task_dependencies(&input, &prune.package_graph, initial, false).unwrap();
        let selected = retained.iter().cloned().collect::<HashSet<_>>();
        for name in [
            "web",
            "install",
            "dev-only",
            "tool",
            "leaf",
            "cargo-app",
            "cargo-workspace",
            "go-app",
            "py-app",
        ] {
            assert!(selected.contains(&PackageName::from(name)));
        }
        assert!(!selected.contains(&PackageName::from("unrelated")));
        let plan = PruneSelectionPlan::new(&prune.package_graph, retained, true).unwrap();
        assert!(
            plan.workspaces
                .contains(&PackageName::from("cargo-workspace"))
        );
        assert_eq!(plan.native_domains[&cargo::PRUNE_DOMAIN], ["cargo-app"]);
        assert_eq!(plan.native_domains[&go::PRUNE_DOMAIN], ["go-app"]);
        let native_plans = plan_native_domains(&prune.package_graph, &plan.native_domains).unwrap();
        let cargo_plan = native_plans
            .iter()
            .find(|(domain, _)| domain == &cargo::PRUNE_DOMAIN.clone())
            .expect("the kept Cargo member produces a domain plan");
        assert_eq!(cargo_plan.1.copy_paths, ["cargo.lock"]);

        let workspace_names = plan
            .workspaces
            .iter()
            .filter_map(|workspace| match workspace {
                PackageName::Root => None,
                PackageName::Other(name) => Some(name.as_str()),
            })
            .collect::<Vec<_>>();
        let (root_turbo_json, _) = prune
            .get_turbo_json(super::turbo_json())
            .unwrap()
            .expect("root turbo.json exists");
        let pruned_turbo_json =
            serde_json::to_value(root_turbo_json.prune_tasks(&workspace_names)).unwrap();
        assert_eq!(
            pruned_turbo_json["tasks"]["cargo-workspace#generate"]["dependsOn"][0],
            "cargo-workspace#check"
        );
        assert_eq!(
            pruned_turbo_json["tasks"]["cargo-workspace#check"]["cache"],
            false
        );
        assert_eq!(
            pruned_turbo_json["tasks"]["cargo-workspace#check"]["env"][0],
            "AGGREGATE_CHECK"
        );
        assert_eq!(plan.native_domains[&uv::PRUNE_DOMAIN], ["py-app"]);
        let paths = plan.javascript_paths.into_iter().collect::<HashSet<_>>();
        assert_eq!(
            paths,
            [
                "packages/web",
                "packages/install",
                "packages/dev-only",
                "packages/tool",
                "packages/leaf"
            ]
            .map(str::to_string)
            .into()
        );
        assert!(plan.docker);
        assert!(
            !output.exists(),
            "planning must not materialize the Docker tree"
        );
    }

    #[tokio::test]
    async fn internal_dependencies_includes_all_cycle_members() {
        let tempdir = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tempdir.path()).unwrap();
        let package_graph = PackageGraph::builder(
            &root,
            PackageJson::from_value(json!({
                "name": "repo",
                "packageManager": "npm@10.5.0"
            }))
            .unwrap(),
        )
        .with_package_discovery(MockDiscovery)
        .with_package_jsons(Some(HashMap::from([
            (
                root.join_components(&["packages", "pkg-a", "package.json"]),
                PackageJson {
                    name: Some(Spanned::new("pkg-a".to_string())),
                    dependencies: Some(BTreeMap::from([("pkg-b".to_string(), "*".to_string())])),
                    ..Default::default()
                },
            ),
            (
                root.join_components(&["packages", "pkg-b", "package.json"]),
                PackageJson {
                    name: Some(Spanned::new("pkg-b".to_string())),
                    dependencies: Some(BTreeMap::from([("pkg-a".to_string(), "*".to_string())])),
                    ..Default::default()
                },
            ),
        ])))
        .build()
        .await
        .unwrap();
        let scope = vec![PackageName::from("pkg-a")];
        let out_directory = root.join_component("out");
        let prune = Prune {
            package_graph,
            root: root.clone(),
            out_directory: out_directory.clone(),
            full_directory: out_directory,
            docker: false,
            production: false,
            scope,
            use_gitignore: false,
            uses_per_workspace_lockfiles: false,
            root_config: None,
            copy_plan: OnceLock::new(),
        };

        assert_eq!(
            prune.internal_dependencies(&[]).unwrap(),
            vec![
                PackageName::Root,
                PackageName::from("pkg-a"),
                PackageName::from("pkg-b")
            ]
        );
    }

    #[tokio::test]
    async fn workspace_copy_uses_authoritative_path_and_provenance() {
        let tempdir = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tempdir.path()).unwrap();
        let workspace_dir = root.join_components(&["packages", "web"]);
        workspace_dir.create_dir_all().unwrap();
        workspace_dir
            .join_component("package.json")
            .create_with_contents("{\n  \"name\": \"web\",\n  \"bin\": \"bin/cli.js\"\n}\n")
            .unwrap();
        workspace_dir
            .join_component("index.js")
            .create_with_contents("export const answer = 42;\n")
            .unwrap();

        let web = PackageName::from("web");
        let package_graph = PackageGraph::builder(
            &root,
            PackageJson::from_value(json!({
                "name": "repo",
                "packageManager": "npm@10.5.0"
            }))
            .unwrap(),
        )
        .with_package_discovery(MockDiscovery)
        .with_package_jsons(Some(HashMap::from([(
            workspace_dir.join_component("package.json"),
            PackageJson::from_value(json!({ "name": "web" })).unwrap(),
        )])))
        .build()
        .await
        .unwrap();
        let out_directory = root.join_component("out");
        let full_directory = out_directory.join_component("full");
        let json_directory = out_directory.join_component("json");
        full_directory.create_dir_all().unwrap();
        json_directory.create_dir_all().unwrap();
        let scope = vec![PackageName::from("web")];
        let prune = Prune {
            package_graph,
            root: root.clone(),
            out_directory,
            full_directory,
            docker: true,
            production: false,
            scope,
            use_gitignore: false,
            uses_per_workspace_lockfiles: false,
            root_config: None,
            copy_plan: OnceLock::new(),
        };

        let context = prune.package_context(&web).unwrap();
        assert_eq!(context.directory().to_unix().as_str(), "packages/web");
        assert_eq!(context.toolchain(), Some(&ToolchainId::JAVASCRIPT));
        let definition_path = prune.package_definition_path(&context).unwrap();
        assert_eq!(
            definition_path.to_unix().as_str(),
            "packages/web/package.json"
        );
        prune
            .copy_workspace(&web, context.directory(), definition_path, &HashSet::new())
            .unwrap();

        assert_eq!(
            prune
                .full_directory
                .join_components(&["packages", "web", "index.js"])
                .read_to_string()
                .unwrap(),
            "export const answer = 42;\n"
        );
        assert_eq!(
            prune
                .docker_directory()
                .join_components(&["packages", "web", "package.json"])
                .read_to_string()
                .unwrap(),
            "{\n  \"name\": \"web\",\n  \"bin\": \"bin/cli.js\"\n}\n"
        );
        assert!(
            prune
                .docker_directory()
                .join_components(&["packages", "web", "bin", "cli.js"])
                .exists()
        );
        assert!(!prune.full_directory.join_component("stale").exists());

        // Definition-path IO is the fail-closed source for package.json during
        // workspace copy.
        assert!(prune.internal_dependencies(&[]).is_ok());
        let context = prune.package_context(&web).unwrap();
        let definition_path = prune.package_definition_path(&context).unwrap();
        assert!(
            prune
                .copy_workspace(&web, context.directory(), definition_path, &HashSet::new())
                .is_ok()
        );

        let package_json_path = root.resolve(definition_path);
        package_json_path.create_with_contents("not json").unwrap();
        assert!(matches!(
            prune.copy_workspace(&web, context.directory(), definition_path, &HashSet::new()),
            Err(Error::PackageJson(_))
        ));

        std::fs::remove_file(package_json_path.as_std_path()).unwrap();
        assert!(matches!(
            prune.copy_workspace(&web, context.directory(), definition_path, &HashSet::new()),
            Err(Error::MissingPackageDefinition(package)) if package == web
        ));

        package_json_path.create_dir_all().unwrap();
        let result =
            prune.copy_workspace(&web, context.directory(), definition_path, &HashSet::new());
        std::fs::remove_dir(package_json_path.as_std_path()).unwrap();
        assert!(matches!(result, Err(Error::PackageJson(_))));
    }

    #[tokio::test]
    async fn internal_dependencies_excludes_dev_dependencies_with_production() {
        let tempdir = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tempdir.path()).unwrap();
        let package_graph = PackageGraph::builder(
            &root,
            PackageJson::from_value(json!({
                "name": "repo",
                "packageManager": "npm@10.5.0",
                "devDependencies": {
                    "root-tooling": "workspace:*"
                }
            }))
            .unwrap(),
        )
        .with_package_discovery(MockDiscovery)
        .with_package_jsons(Some(HashMap::from([
            (
                root.join_components(&["apps", "web", "package.json"]),
                PackageJson {
                    name: Some(Spanned::new("web".to_string())),
                    dependencies: Some(BTreeMap::from([(
                        "lib".to_string(),
                        "workspace:*".to_string(),
                    )])),
                    dev_dependencies: Some(BTreeMap::from([(
                        "tooling".to_string(),
                        "workspace:*".to_string(),
                    )])),
                    ..Default::default()
                },
            ),
            (
                root.join_components(&["packages", "lib", "package.json"]),
                PackageJson {
                    name: Some(Spanned::new("lib".to_string())),
                    ..Default::default()
                },
            ),
            (
                root.join_components(&["packages", "tooling", "package.json"]),
                PackageJson {
                    name: Some(Spanned::new("tooling".to_string())),
                    ..Default::default()
                },
            ),
            (
                root.join_components(&["packages", "root-tooling", "package.json"]),
                PackageJson {
                    name: Some(Spanned::new("root-tooling".to_string())),
                    ..Default::default()
                },
            ),
        ])))
        .build()
        .await
        .unwrap();
        let scope = vec![PackageName::from("web")];
        let out_directory = root.join_component("out");
        let prune = Prune {
            package_graph,
            root: root.clone(),
            out_directory: out_directory.clone(),
            full_directory: out_directory,
            docker: false,
            production: true,
            scope,
            use_gitignore: false,
            uses_per_workspace_lockfiles: false,
            root_config: None,
            copy_plan: OnceLock::new(),
        };

        assert_eq!(
            prune.internal_dependencies(&[]).unwrap(),
            vec![
                PackageName::Root,
                PackageName::from("lib"),
                PackageName::from("web"),
            ]
        );
    }

    #[tokio::test]
    async fn internal_dependencies_includes_non_optional_peer_workspaces() {
        let tempdir = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tempdir.path()).unwrap();
        let package_graph = PackageGraph::builder(
            &root,
            PackageJson::from_value(json!({
                "name": "repo",
                "packageManager": "npm@10.5.0"
            }))
            .unwrap(),
        )
        .with_package_discovery(MockDiscovery)
        .with_package_jsons(Some(HashMap::from([
            (
                root.join_components(&["packages", "pkg-b", "package.json"]),
                PackageJson::from_value(json!({
                    "name": "pkg-b",
                    "peerDependencies": {
                        "pkg-c": "*",
                        "pkg-e": "*"
                    },
                    "peerDependenciesMeta": {
                        "pkg-e": { "optional": true }
                    }
                }))
                .unwrap(),
            ),
            (
                root.join_components(&["packages", "pkg-c", "package.json"]),
                PackageJson {
                    name: Some(Spanned::new("pkg-c".to_string())),
                    dependencies: Some(BTreeMap::from([("pkg-d".to_string(), "*".to_string())])),
                    ..Default::default()
                },
            ),
            (
                root.join_components(&["packages", "pkg-d", "package.json"]),
                PackageJson {
                    name: Some(Spanned::new("pkg-d".to_string())),
                    ..Default::default()
                },
            ),
            (
                root.join_components(&["packages", "pkg-e", "package.json"]),
                PackageJson {
                    name: Some(Spanned::new("pkg-e".to_string())),
                    ..Default::default()
                },
            ),
        ])))
        .build()
        .await
        .unwrap();
        let scope = vec![PackageName::from("pkg-b")];
        let out_directory = root.join_component("out");
        let prune = Prune {
            package_graph,
            root: root.clone(),
            out_directory: out_directory.clone(),
            full_directory: out_directory,
            docker: false,
            production: false,
            scope,
            use_gitignore: false,
            uses_per_workspace_lockfiles: false,
            root_config: None,
            copy_plan: OnceLock::new(),
        };

        assert_eq!(
            prune.internal_dependencies(&[]).unwrap(),
            vec![
                PackageName::Root,
                PackageName::from("pkg-b"),
                PackageName::from("pkg-c"),
                PackageName::from("pkg-d")
            ]
        );
    }

    #[tokio::test]
    async fn internal_dependencies_includes_non_optional_peer_workspaces_with_production() {
        let tempdir = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tempdir.path()).unwrap();
        let package_graph = PackageGraph::builder(
            &root,
            PackageJson::from_value(json!({
                "name": "repo",
                "packageManager": "npm@10.5.0"
            }))
            .unwrap(),
        )
        .with_package_discovery(MockDiscovery)
        .with_package_jsons(Some(HashMap::from([
            (
                root.join_components(&["packages", "pkg-b", "package.json"]),
                PackageJson::from_value(json!({
                    "name": "pkg-b",
                    "peerDependencies": {
                        "pkg-c": "*",
                        "pkg-e": "*"
                    },
                    "peerDependenciesMeta": {
                        "pkg-e": { "optional": true }
                    }
                }))
                .unwrap(),
            ),
            (
                root.join_components(&["packages", "pkg-c", "package.json"]),
                PackageJson {
                    name: Some(Spanned::new("pkg-c".to_string())),
                    dependencies: Some(BTreeMap::from([("pkg-d".to_string(), "*".to_string())])),
                    ..Default::default()
                },
            ),
            (
                root.join_components(&["packages", "pkg-d", "package.json"]),
                PackageJson {
                    name: Some(Spanned::new("pkg-d".to_string())),
                    ..Default::default()
                },
            ),
            (
                root.join_components(&["packages", "pkg-e", "package.json"]),
                PackageJson {
                    name: Some(Spanned::new("pkg-e".to_string())),
                    ..Default::default()
                },
            ),
        ])))
        .build()
        .await
        .unwrap();
        let scope = vec![PackageName::from("pkg-b")];
        let out_directory = root.join_component("out");
        let prune = Prune {
            package_graph,
            root: root.clone(),
            out_directory: out_directory.clone(),
            full_directory: out_directory,
            docker: false,
            production: true,
            scope,
            use_gitignore: false,
            uses_per_workspace_lockfiles: false,
            root_config: None,
            copy_plan: OnceLock::new(),
        };

        assert_eq!(
            prune.internal_dependencies(&[]).unwrap(),
            vec![
                PackageName::Root,
                PackageName::from("pkg-b"),
                PackageName::from("pkg-c"),
                PackageName::from("pkg-d")
            ]
        );
    }

    #[test]
    fn additional_files_snapshot() {
        let file_names: Vec<&str> = ADDITIONAL_FILES
            .iter()
            .map(|(path, _)| path.as_str())
            .collect();
        // Update this list when adding new entries to ADDITIONAL_FILES.
        assert_eq!(
            file_names,
            vec![
                ".gitattributes",
                ".gitignore",
                ".npmrc",
                ".yarnrc.yml",
                "bunfig.toml"
            ],
            "ADDITIONAL_FILES changed — update this snapshot and the prune integration tests \
             (prune_test.rs) accordingly"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn prune_rejects_preexisting_output_symlinks_with_and_without_docker() {
        let cases: &[(&str, bool)] = &[
            ("out/vlt-lock.json", false),
            ("out/vlt.json", false),
            ("out/vlt-lock.json", true),
            ("out/json/vlt-lock.json", true),
            ("out/full/vlt.json", true),
            ("out/json/vlt.json", true),
            ("out/json", true),
        ];

        for &(symlink_rel, docker) in cases {
            let repo_dir = tempfile::tempdir().unwrap();
            let outside_dir = tempfile::tempdir().unwrap();
            let repo_root = AbsoluteSystemPathBuf::try_from(repo_dir.path()).unwrap();
            let external_target = outside_dir.path().join("protected.txt");
            std::fs::write(&external_target, "do-not-overwrite").unwrap();

            repo_root
                .join_component("package.json")
                .create_with_contents(r#"{"name": "root", "packageManager": "vlt@1.9.0"}"#)
                .unwrap();
            repo_root
                .join_component("vlt.json")
                .create_with_contents(r#"{"workspaces": ["apps/*"]}"#)
                .unwrap();
            repo_root
                .join_component("turbo.json")
                .create_with_contents(r#"{"tasks": {"build": {}}}"#)
                .unwrap();
            repo_root
                .join_component("vlt-lock.json")
                .create_with_contents(
                    r#"{
  "lockfileVersion": 1,
  "options": {},
  "nodes": {},
  "edges": {}
}
"#,
                )
                .unwrap();
            let app_dir = repo_root.join_components(&["apps", "web"]);
            app_dir.create_dir_all().unwrap();
            app_dir
                .join_component("package.json")
                .create_with_contents(r#"{"name": "web", "version": "1.0.0"}"#)
                .unwrap();

            let link_path = repo_dir.path().join(symlink_rel);
            if let Some(parent) = link_path.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::os::unix::fs::symlink(&external_target, &link_path).unwrap();

            let input = PruneInput {
                repo_root: repo_root.clone(),
                scope: vec!["web".to_string()],
                docker,
                output_dir: crate::DEFAULT_OUTPUT_DIR.to_string(),
                use_gitignore: false,
                production: false,
                allow_missing_package_manager: false,
                future_flags: FutureFlags::default(),
                color_config: ColorConfig::new(true),
                root_turbo_json_path: repo_root.join_component("turbo.json"),
                root_config: None,
            };
            let result = crate::prune(input, CommandEventBuilder::new("prune")).await;
            assert!(
                result.is_err(),
                "expected prune (docker={docker}) to reject symlink at {symlink_rel}"
            );
            assert_eq!(
                std::fs::read_to_string(&external_target).unwrap(),
                "do-not-overwrite",
                "external symlink target was modified for {symlink_rel} (docker={docker})"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn staging_files_are_owner_only_and_preserve_private_permissions() {
        use std::os::unix::fs::PermissionsExt;

        use crate::{copy_output_file, create_staging_file, write_output_file};

        let dir = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(dir.path()).unwrap();

        // Staging files must be born 0600 before any bytes are written.
        let (staging_path, staging_file) = create_staging_file(&root, ".npmrc").unwrap();
        let staging_mode = staging_file.metadata().unwrap().permissions().mode() & 0o777;
        assert_eq!(staging_mode, 0o600);
        drop(staging_file);
        std::fs::remove_file(staging_path.as_std_path()).unwrap();

        // Copying a 0600 .npmrc preserves 0600 permissions.
        let src_dir = root.join_component("src");
        let out_dir = root.join_component("out");
        src_dir.create_dir_all().unwrap();
        out_dir.create_dir_all().unwrap();
        let src_npmrc = src_dir.join_component(".npmrc");
        src_npmrc
            .create_with_contents("//registry.example.com/:_authToken=secret\n")
            .unwrap();
        src_npmrc.set_mode(0o600).unwrap();

        let dest_npmrc = out_dir.join_component(".npmrc");
        copy_output_file(&out_dir, &src_npmrc, &dest_npmrc).unwrap();
        let copied_mode = dest_npmrc.symlink_metadata().unwrap().permissions().mode() & 0o777;
        assert_eq!(copied_mode, 0o600);

        // Overwriting an existing 0600 generated file preserves 0600 even if
        // source permissions are broader.
        let dest_lock = out_dir.join_component("vlt-lock.json");
        dest_lock.create_with_contents("{}").unwrap();
        dest_lock.set_mode(0o600).unwrap();
        let broad_perms = std::fs::Permissions::from_mode(0o644);
        write_output_file(&out_dir, &dest_lock, b"{\"v\":1}", Some(&broad_perms)).unwrap();
        let rewritten_mode = dest_lock.symlink_metadata().unwrap().permissions().mode() & 0o777;
        assert_eq!(rewritten_mode, 0o600);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn prune_symlinked_source_lockfile_uses_target_permissions() {
        use std::os::unix::fs::PermissionsExt;

        for (target_mode, docker) in [(0o644, false), (0o600, true)] {
            let repo_dir = tempfile::tempdir().unwrap();
            let target_dir = tempfile::tempdir().unwrap();
            let repo_root = AbsoluteSystemPathBuf::try_from(repo_dir.path()).unwrap();

            repo_root
                .join_component("package.json")
                .create_with_contents(r#"{"name": "root", "packageManager": "vlt@1.9.0"}"#)
                .unwrap();
            repo_root
                .join_component("vlt.json")
                .create_with_contents(r#"{"workspaces": ["apps/*"]}"#)
                .unwrap();
            repo_root
                .join_component("turbo.json")
                .create_with_contents(r#"{"tasks": {"build": {}}}"#)
                .unwrap();

            let real_lockfile = target_dir.path().join("vlt-lock.json");
            std::fs::write(
                &real_lockfile,
                r#"{
  "lockfileVersion": 1,
  "options": {},
  "nodes": {},
  "edges": {}
}
"#,
            )
            .unwrap();
            std::fs::set_permissions(&real_lockfile, std::fs::Permissions::from_mode(target_mode))
                .unwrap();
            std::os::unix::fs::symlink(&real_lockfile, repo_dir.path().join("vlt-lock.json"))
                .unwrap();

            let app_dir = repo_root.join_components(&["apps", "web"]);
            app_dir.create_dir_all().unwrap();
            app_dir
                .join_component("package.json")
                .create_with_contents(r#"{"name": "web", "version": "1.0.0"}"#)
                .unwrap();

            let input = PruneInput {
                repo_root: repo_root.clone(),
                scope: vec!["web".to_string()],
                docker,
                output_dir: crate::DEFAULT_OUTPUT_DIR.to_string(),
                use_gitignore: false,
                production: false,
                allow_missing_package_manager: false,
                future_flags: FutureFlags::default(),
                color_config: ColorConfig::new(true),
                root_turbo_json_path: repo_root.join_component("turbo.json"),
                root_config: None,
            };
            crate::prune(input, CommandEventBuilder::new("prune"))
                .await
                .unwrap();

            let out_lock = repo_root.join_components(&["out", "vlt-lock.json"]);
            let out_mode = out_lock.symlink_metadata().unwrap().permissions().mode() & 0o777;
            assert_eq!(out_mode, target_mode);
            assert_eq!(out_mode & 0o022, 0);

            if docker {
                let json_lock = repo_root.join_components(&["out", "json", "vlt-lock.json"]);
                let json_mode = json_lock.symlink_metadata().unwrap().permissions().mode() & 0o777;
                assert_eq!(json_mode, target_mode);
                assert_eq!(json_mode & 0o022, 0);
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn prune_without_docker_copies_symlinked_pnpm_workspace_yaml_once() {
        let repo_dir = tempfile::tempdir().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(repo_dir.path()).unwrap();

        repo_root
            .join_component("package.json")
            .create_with_contents(r#"{"name": "root", "packageManager": "pnpm@9.0.0"}"#)
            .unwrap();
        repo_root
            .join_component("real-workspace.yaml")
            .create_with_contents("packages:\n  - \"apps/*\"\n")
            .unwrap();
        std::os::unix::fs::symlink(
            "real-workspace.yaml",
            repo_dir.path().join("pnpm-workspace.yaml"),
        )
        .unwrap();
        repo_root
            .join_component("pnpm-lock.yaml")
            .create_with_contents(
                "lockfileVersion: '9.0'\n\nimporters:\n  .:\n    {}\n  apps/web:\n    {}\n",
            )
            .unwrap();
        repo_root
            .join_component("turbo.json")
            .create_with_contents(r#"{"tasks": {"build": {}}}"#)
            .unwrap();
        let app_dir = repo_root.join_components(&["apps", "web"]);
        app_dir.create_dir_all().unwrap();
        app_dir
            .join_component("package.json")
            .create_with_contents(r#"{"name": "web", "version": "1.0.0"}"#)
            .unwrap();

        let input = PruneInput {
            repo_root: repo_root.clone(),
            scope: vec!["web".to_string()],
            docker: false,
            output_dir: crate::DEFAULT_OUTPUT_DIR.to_string(),
            use_gitignore: false,
            production: false,
            allow_missing_package_manager: false,
            future_flags: FutureFlags::default(),
            color_config: ColorConfig::new(true),
            root_turbo_json_path: repo_root.join_component("turbo.json"),
            root_config: None,
        };
        crate::prune(input, CommandEventBuilder::new("prune"))
            .await
            .unwrap();

        let out_ws = repo_root.join_components(&["out", "pnpm-workspace.yaml"]);
        assert!(out_ws.symlink_metadata().unwrap().file_type().is_file());

        // Also verify a vlt repo falling back to a symlinked pnpm-workspace.yaml
        // (copied directly by `Prune::copy_file`) succeeds without `--docker`.
        let vlt_dir = tempfile::tempdir().unwrap();
        let vlt_root = AbsoluteSystemPathBuf::try_from(vlt_dir.path()).unwrap();
        vlt_root
            .join_component("package.json")
            .create_with_contents(r#"{"name": "root", "packageManager": "vlt@1.9.0"}"#)
            .unwrap();
        vlt_root
            .join_component("real-workspace.yaml")
            .create_with_contents("packages:\n  - \"apps/*\"\n")
            .unwrap();
        std::os::unix::fs::symlink(
            "real-workspace.yaml",
            vlt_dir.path().join("pnpm-workspace.yaml"),
        )
        .unwrap();
        vlt_root
            .join_component("vlt-lock.json")
            .create_with_contents(
                r#"{"lockfileVersion": 1, "options": {}, "nodes": {}, "edges": {}}"#,
            )
            .unwrap();
        vlt_root
            .join_component("turbo.json")
            .create_with_contents(r#"{"tasks": {"build": {}}}"#)
            .unwrap();
        let vlt_app = vlt_root.join_components(&["apps", "web"]);
        vlt_app.create_dir_all().unwrap();
        vlt_app
            .join_component("package.json")
            .create_with_contents(r#"{"name": "web", "version": "1.0.0"}"#)
            .unwrap();

        let vlt_input = PruneInput {
            repo_root: vlt_root.clone(),
            scope: vec!["web".to_string()],
            docker: false,
            output_dir: crate::DEFAULT_OUTPUT_DIR.to_string(),
            use_gitignore: false,
            production: false,
            allow_missing_package_manager: false,
            future_flags: FutureFlags::default(),
            color_config: ColorConfig::new(true),
            root_turbo_json_path: vlt_root.join_component("turbo.json"),
            root_config: None,
        };
        crate::prune(vlt_input, CommandEventBuilder::new("prune"))
            .await
            .unwrap();

        let vlt_out_ws = vlt_root.join_components(&["out", "pnpm-workspace.yaml"]);
        assert!(
            vlt_out_ws
                .symlink_metadata()
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }

    #[tokio::test]
    async fn prune_reuses_root_config_preserves_global_block_and_copies_global_inputs() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
        root.join_component("package.json")
            .create_with_contents(
                r#"{"name": "root", "packageManager": "pnpm@9.0.0", "private": true}"#,
            )
            .unwrap();
        root.join_component("pnpm-workspace.yaml")
            .create_with_contents("packages:\n  - 'apps/*'\n")
            .unwrap();
        root.join_component("pnpm-lock.yaml")
            .create_with_contents(
                "lockfileVersion: '9.0'\nimporters:\n  .:\n    dependencies: {}\n  apps/web:\n    \
                 dependencies: {}\n  apps/api:\n    dependencies: {}\n",
            )
            .unwrap();
        root.join_component("global.txt")
            .create_with_contents("shared")
            .unwrap();
        let turbo_json_path = root.join_component("turbo.json");
        let loaded_root = turborepo_turbo_json::RootConfig::load(
            &root,
            &turbo_json_path,
            r#"{
                "futureFlags": {
                    "globalConfiguration": true,
                    "pruneIncludesGlobalFiles": true
                },
                "global": {
                    "inputs": ["global.txt"]
                },
                "tasks": {
                    "web#build": {},
                    "api#build": {}
                }
            }"#,
        )
        .unwrap();
        // Write invalid JSON on disk so prune fails if it re-reads instead of
        // reusing the supplied RootConfig.
        turbo_json_path
            .create_with_contents("not valid json")
            .unwrap();

        for name in ["web", "api"] {
            let app = root.join_components(&["apps", name]);
            app.create_dir_all().unwrap();
            app.join_component("package.json")
                .create_with_contents(format!(r#"{{"name": "{name}", "version": "1.0.0"}}"#))
                .unwrap();
        }

        let input = PruneInput {
            repo_root: root.clone(),
            scope: vec!["web".to_string()],
            docker: false,
            output_dir: crate::DEFAULT_OUTPUT_DIR.to_string(),
            use_gitignore: false,
            production: false,
            allow_missing_package_manager: false,
            future_flags: loaded_root.future_flags(),
            color_config: ColorConfig::new(true),
            root_turbo_json_path: turbo_json_path,
            root_config: Some(loaded_root),
        };
        crate::prune(input, CommandEventBuilder::new("prune"))
            .await
            .unwrap();

        let pruned_json = root
            .join_components(&["out", "turbo.json"])
            .read_to_string()
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&pruned_json).unwrap();
        assert_eq!(parsed["global"]["inputs"][0], "global.txt");
        assert!(parsed.get("globalDependencies").is_none());
        assert!(parsed["tasks"].get("web#build").is_some());
        assert!(parsed["tasks"].get("api#build").is_none());
        assert_eq!(
            root.join_components(&["out", "global.txt"])
                .read_to_string()
                .unwrap(),
            "shared"
        );
    }
}
