//! Separated Cargo workspace build and filtered test execution.
//!
//! When narrowing a Cargo build with `--exclude` is not proven equivalent
//! (for example when an excluded workspace member contributes transitive
//! features) or when per-package target selection cannot be expressed by a
//! single `cargo test` command (mixed `--lib` and `--test` targets, or
//! library + doctests without integration tests), this module preserves the
//! Cargo compilation context via `--no-run
//! --message-format=json-render-diagnostics` and applies the structured
//! [`CargoTestExecutionFilter`] to the compiled test binaries, exact libtest
//! IDs, and doctest phase.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    ffi::{OsStr, OsString},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use serde::Deserialize;
use turbopath::AbsoluteSystemPathBuf;
use turborepo_process::{ChildExit, ChildStdin, Command, ProcessManager};
use turborepo_task_id::TaskId;
use turborepo_types::{CargoTestExecutionFilter, CargoTestPackageSelection};

use crate::exec::{CancelReason, InternalError, emit_output_wait_status, wait_for_output};

const STOP_TIMEOUT: Duration = Duration::from_millis(500);

/// Parsed components of an eligible `cargo test --workspace ...` command.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedCargoTestCommand {
    /// Arguments before `--` (starting with `"test"`).
    cargo_args: Vec<OsString>,
    /// Arguments after `--` (configured substring skips and user pass-through
    /// args).
    harness_args: Vec<OsString>,
    /// Whether `--no-fail-fast` was present in `cargo_args`.
    no_fail_fast: bool,
    /// Whether an explicit target selector (`--lib`, `--tests`, `--test`) was
    /// present in `cargo_args`, which disables Cargo's doctest pass and cannot
    /// be combined with `--doc`.
    has_target_selector: bool,
    /// Workspace root cwd for the Cargo invocation.
    cwd: AbsoluteSystemPathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CargoConfigEnvEntry {
    value: OsString,
    force: bool,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct CargoConfig {
    env: BTreeMap<String, CargoConfigEnvEntry>,
    rustc: Option<OsString>,
}

#[derive(Debug, Deserialize)]
struct CargoMetadata {
    packages: Vec<MetadataPackage>,
    target_directory: PathBuf,
    workspace_root: PathBuf,
}

#[derive(Debug, Deserialize)]
struct MetadataPackage {
    id: String,
    name: String,
    version: String,
    #[serde(default)]
    authors: Vec<String>,
    manifest_path: PathBuf,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    homepage: Option<String>,
    #[serde(default)]
    license: Option<String>,
    #[serde(default)]
    license_file: Option<String>,
    #[serde(default)]
    readme: Option<String>,
    #[serde(default)]
    repository: Option<String>,
    #[serde(default)]
    rust_version: Option<String>,
    #[serde(default)]
    targets: Vec<MetadataTarget>,
}

impl MetadataPackage {
    fn manifest_dir(&self) -> Option<&Path> {
        self.manifest_path.parent()
    }

    fn has_doctests(&self) -> bool {
        self.targets
            .iter()
            .any(|target| target.doctest && is_library_kind(&target.kind))
    }

    fn target_harness(&self, target: &ArtifactTarget) -> bool {
        let normalized_src = normalize_path(&target.src_path);
        if let Some(found) = self.targets.iter().find(|meta| {
            meta.name == target.name
                && meta.kind == target.kind
                && normalize_path(&meta.src_path) == normalized_src
        }) {
            return found.harness;
        }
        if let Some(found) = self
            .targets
            .iter()
            .find(|meta| meta.name == target.name && meta.kind == target.kind)
        {
            return found.harness;
        }
        true
    }
}

#[derive(Debug, Deserialize)]
struct MetadataTarget {
    name: String,
    kind: Vec<String>,
    src_path: PathBuf,
    // `cargo metadata` does not emit `harness`; populated from `Cargo.toml`
    // in `populate_manifest_harnesses`.
    #[serde(default = "default_true")]
    harness: bool,
    #[serde(default)]
    doctest: bool,
}

#[derive(Debug, Default, Deserialize)]
struct ManifestTargets {
    lib: Option<ManifestTargetEntry>,
    #[serde(default)]
    bin: Vec<ManifestTargetEntry>,
    #[serde(default)]
    test: Vec<ManifestTargetEntry>,
    #[serde(default)]
    example: Vec<ManifestTargetEntry>,
    #[serde(default)]
    bench: Vec<ManifestTargetEntry>,
}

#[derive(Debug, Deserialize)]
struct ManifestTargetEntry {
    name: Option<String>,
    path: Option<PathBuf>,
    harness: Option<bool>,
}

fn default_true() -> bool {
    true
}

fn populate_manifest_harnesses(packages: &mut [MetadataPackage]) {
    for pkg in packages {
        match std::fs::read_to_string(&pkg.manifest_path) {
            Ok(text) => apply_manifest_harness(pkg, &text),
            Err(_) => {
                // Fail safe: if we cannot read `Cargo.toml`, do not assume the
                // standard libtest harness (avoids invoking `--list` or
                // injecting `--exact` on a custom harness).
                for target in &mut pkg.targets {
                    target.harness = false;
                }
            }
        }
    }
}

fn apply_manifest_harness(pkg: &mut MetadataPackage, manifest_toml: &str) {
    let Ok(parsed) = toml::from_str::<ManifestTargets>(manifest_toml) else {
        for target in &mut pkg.targets {
            target.harness = false;
        }
        return;
    };

    let manifest_dir = pkg.manifest_dir().map(Path::to_path_buf);

    for target in &mut pkg.targets {
        if is_library_kind(&target.kind) {
            if let Some(harness) = parsed.lib.as_ref().and_then(|lib| lib.harness) {
                target.harness = harness;
            }
            continue;
        }

        let entries: &[ManifestTargetEntry] = if target.kind.iter().any(|k| k == "test") {
            &parsed.test
        } else if target.kind.iter().any(|k| k == "bin") {
            &parsed.bin
        } else if target.kind.iter().any(|k| k == "example") {
            &parsed.example
        } else if target.kind.iter().any(|k| k == "bench") {
            &parsed.bench
        } else {
            &[]
        };

        if let Some(harness) = find_manifest_target_harness(
            entries,
            &target.name,
            &target.src_path,
            manifest_dir.as_deref(),
        ) {
            target.harness = harness;
        }
    }
}

fn find_manifest_target_harness(
    entries: &[ManifestTargetEntry],
    target_name: &str,
    target_src_path: &Path,
    manifest_dir: Option<&Path>,
) -> Option<bool> {
    if let Some(entry) = entries
        .iter()
        .find(|entry| entry.name.as_deref() == Some(target_name))
    {
        return entry.harness;
    }

    let manifest_dir = manifest_dir?;
    let normalized_target = normalize_path(target_src_path);
    entries
        .iter()
        .find(|entry| {
            entry
                .path
                .as_ref()
                .is_some_and(|rel| normalize_path(&manifest_dir.join(rel)) == normalized_target)
        })
        .and_then(|entry| entry.harness)
}

#[derive(Debug, Deserialize)]
#[serde(tag = "reason")]
enum CargoMessage {
    #[serde(rename = "compiler-artifact")]
    CompilerArtifact {
        package_id: String,
        target: ArtifactTarget,
        profile: ArtifactProfile,
        #[serde(default)]
        executable: Option<PathBuf>,
    },
    #[serde(rename = "build-script-executed")]
    BuildScriptExecuted {
        package_id: String,
        #[serde(default)]
        env: Vec<(String, String)>,
        #[serde(default)]
        out_dir: Option<PathBuf>,
        #[serde(default)]
        linked_paths: Vec<String>,
    },
    #[serde(rename = "build-finished")]
    BuildFinished { success: bool },
    #[serde(other)]
    Other,
}

#[derive(Debug, Deserialize)]
struct ArtifactTarget {
    name: String,
    kind: Vec<String>,
    src_path: PathBuf,
}

#[derive(Debug, Deserialize)]
struct ArtifactProfile {
    #[serde(default)]
    test: bool,
}

#[derive(Debug, Default)]
struct BuildScriptInfo {
    out_dir: Option<PathBuf>,
    env: Vec<(String, String)>,
    linked_paths: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CompiledTestBinary {
    package_id: String,
    package_name: String,
    target_name: String,
    target_kinds: Vec<String>,
    src_path: PathBuf,
    executable: PathBuf,
    harness: bool,
}

#[derive(Debug, Default)]
struct BuildArtifacts {
    test_binaries: Vec<CompiledTestBinary>,
    bin_executables: HashMap<String, Vec<(String, PathBuf)>>,
    build_scripts: HashMap<String, BuildScriptInfo>,
    build_finished_ok: bool,
}

/// Validated state after the executor accepts a runtime Cargo test execution
/// filter.
pub(crate) struct PreparedCargoTestFilter {
    parsed: ParsedCargoTestCommand,
    config: CargoConfig,
    target_directory: PathBuf,
    workspace_root: PathBuf,
    packages_by_id: HashMap<String, MetadataPackage>,
    ids_by_name: HashMap<String, Vec<String>>,
}

/// Result of validating whether the executor can run a filtered Cargo test
/// task.
pub(crate) enum PrepareOutcome {
    Ready(Box<PreparedCargoTestFilter>),
    Fallback(&'static str),
    Canceled(CancelReason),
}

/// Validates whether the executor can safely apply `filter` to `cmd`.
///
/// Returns `PrepareOutcome::Fallback(reason)` before running any build or test
/// process whenever the command or workspace metadata is unsupported, so the
/// caller logs the fallback and runs the original unfiltered command unchanged.
/// Returns `PrepareOutcome::Canceled` if the metadata probe is stopped by the
/// process manager.
pub(crate) async fn prepare_filtered_execution(
    cmd: &Command,
    filter: &CargoTestExecutionFilter,
    manager: &ProcessManager,
    managed_environment: Option<&Arc<dyn crate::ManagedEnvironment>>,
    task_id: &TaskId<'static>,
    task_id_for_display: &str,
) -> Result<PrepareOutcome, InternalError> {
    let Some(parsed) = parse_cargo_workspace_test_command(cmd) else {
        tracing::debug!(
            task = %task_id,
            command = %cmd.label(),
            "cargo test execution filter skipped: unsupported command shape; running original command"
        );
        return Ok(PrepareOutcome::Fallback(
            "unsupported Cargo command configuration",
        ));
    };

    let config = match load_cargo_config(cmd, parsed.cwd.as_std_path()) {
        Ok(config) => config,
        Err(reason) => {
            tracing::debug!(
                task = %task_id,
                reason,
                "cargo test execution filter skipped: unsupported Cargo config; running original command"
            );
            return Ok(PrepareOutcome::Fallback(reason));
        }
    };

    let metadata = match load_cargo_metadata(
        cmd,
        &parsed,
        manager,
        managed_environment,
        task_id,
        task_id_for_display,
    )
    .await?
    {
        ProbeResult::Value(Some(metadata)) => metadata,
        ProbeResult::Value(None) => {
            tracing::debug!(
                task = %task_id,
                "cargo test execution filter skipped: cargo metadata unavailable; running original command"
            );
            return Ok(PrepareOutcome::Fallback("cargo metadata unavailable"));
        }
        ProbeResult::Canceled(reason) => return Ok(PrepareOutcome::Canceled(reason)),
    };

    let mut packages_by_id: HashMap<String, MetadataPackage> = HashMap::new();
    let mut ids_by_name: HashMap<String, Vec<String>> = HashMap::new();
    for pkg in metadata.packages {
        ids_by_name
            .entry(pkg.name.clone())
            .or_default()
            .push(pkg.id.clone());
        packages_by_id.insert(pkg.id.clone(), pkg);
    }

    for package_name in filter.packages.keys() {
        if !matches!(ids_by_name.get(package_name).map(Vec::as_slice), Some([_])) {
            tracing::debug!(
                task = %task_id,
                package = %package_name,
                "cargo test execution filter skipped: selected package missing or ambiguous in \
                 cargo metadata; running original command"
            );
            return Ok(PrepareOutcome::Fallback(
                "selected package missing or ambiguous in cargo metadata",
            ));
        }
    }

    Ok(PrepareOutcome::Ready(Box::new(PreparedCargoTestFilter {
        parsed,
        config,
        target_directory: metadata.target_directory,
        workspace_root: metadata.workspace_root,
        packages_by_id,
        ids_by_name,
    })))
}

pub(crate) type StdinOffer<'a> =
    &'a (dyn Fn(Box<dyn Write + Send>) -> Option<Box<dyn Write + Send>> + Sync);

/// Executes separated build + filtered test execution for a prepared Cargo
/// workspace test task.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn execute_filtered<W: Write>(
    prepared: PreparedCargoTestFilter,
    cmd: &Command,
    filter: &CargoTestExecutionFilter,
    manager: &ProcessManager,
    managed_environment: Option<&Arc<dyn crate::ManagedEnvironment>>,
    task_id: &TaskId<'static>,
    task_id_for_display: &str,
    takes_input: bool,
    offer_stdin: Option<StdinOffer<'_>>,
    stdout_writer: &mut W,
) -> Result<StepOutcome, InternalError> {
    let PreparedCargoTestFilter {
        parsed,
        config,
        target_directory,
        workspace_root,
        packages_by_id,
        ids_by_name,
    } = prepared;

    let total_crates = filter.total_crates.max(filter.packages.len());
    if filter.full_workspace_build {
        let _ = writeln!(
            stdout_writer,
            "affected tests: {task_id} runs the tests of {} of {total_crates} crates (full \
             workspace build preserved)",
            filter.packages.len(),
        );
    } else {
        let _ = writeln!(
            stdout_writer,
            "affected tests: {task_id} runs the tests of {} of {total_crates} crates",
            filter.packages.len(),
        );
    }

    let rustc_lib_dirs = match resolve_rustc_lib_dirs(
        cmd,
        &parsed.cwd,
        &config,
        manager,
        managed_environment,
        task_id,
        task_id_for_display,
    )
    .await?
    {
        ProbeResult::Value(dirs) => dirs,
        ProbeResult::Canceled(reason) => return Ok(StepOutcome::Canceled(reason)),
    };

    // Phase 1: Compile the workspace test targets preserving Cargo's full
    // compilation and discovery context.
    let mut build_cmd = clone_base_command(cmd, parsed.cwd.clone());
    let mut build_args = parsed.cargo_args.clone();
    build_args.push(OsString::from("--no-run"));
    build_args.push(OsString::from("--message-format=json-render-diagnostics"));
    build_cmd.args(build_args);

    let build_start = Instant::now();
    let mut json_stdout = Vec::new();
    let build_exit = run_piped_split(
        build_cmd,
        manager,
        managed_environment,
        task_id,
        task_id_for_display,
        &mut json_stdout,
        stdout_writer,
    )
    .await?;
    let build_elapsed = build_start.elapsed();

    match build_exit {
        ProcessStep::Exited {
            exit: ChildExit::Finished(Some(0)),
            is_closing: false,
            ..
        } => {}
        ProcessStep::Exited {
            exit,
            label,
            is_closing,
        } => {
            if let Some(reason) = cancel_reason_for_exit(exit, is_closing) {
                return Ok(StepOutcome::Canceled(reason));
            }
            return Ok(StepOutcome::Failed {
                exit,
                label,
                is_closing,
            });
        }
        ProcessStep::SpawnError(err) => {
            return Ok(StepOutcome::SpawnError(err));
        }
        ProcessStep::Canceled => {
            return Ok(StepOutcome::Canceled(CancelReason::Shutdown));
        }
    }

    let artifacts = parse_build_messages(&json_stdout, &packages_by_id);
    if !artifacts.build_finished_ok {
        tracing::debug!(
            task = %task_id,
            "cargo --no-run exited 0 without build-finished JSON message"
        );
    }

    // Phase 2: Filter discovered test binaries and execute only retained ones.
    let test_start = Instant::now();
    let discovered_count = artifacts.test_binaries.len();
    let mut retained: Vec<&CompiledTestBinary> = artifacts
        .test_binaries
        .iter()
        .filter(|bin| selects_binary(filter, bin))
        .collect();
    retained.sort_by(|a, b| {
        (
            &a.package_name,
            target_kind_order(&a.target_kinds),
            &a.target_name,
            &a.executable,
        )
            .cmp(&(
                &b.package_name,
                target_kind_order(&b.target_kinds),
                &b.target_name,
                &b.executable,
            ))
    });
    let retained_count = retained.len();
    let skipped_count = discovered_count.saturating_sub(retained_count);

    let all_linked_paths: Vec<PathBuf> = artifacts
        .build_scripts
        .values()
        .flat_map(|info| info.linked_paths.iter())
        .map(|raw| PathBuf::from(strip_linked_path_prefix(raw)))
        .collect();

    let mut first_failure: Option<(ChildExit, String, bool)> = None;

    for bin in &retained {
        let Some(pkg) = packages_by_id.get(&bin.package_id) else {
            continue;
        };
        let Some(manifest_dir) = pkg.manifest_dir() else {
            continue;
        };
        let Ok(manifest_abs) = AbsoluteSystemPathBuf::try_from(manifest_dir) else {
            continue;
        };

        let mut test_cmd = build_test_binary_command(
            cmd,
            &config,
            pkg,
            manifest_abs,
            &target_directory,
            bin,
            &artifacts,
            &all_linked_paths,
            &rustc_lib_dirs,
        );

        let args = if !bin.harness || filter.skip_exact.is_empty() {
            parsed.harness_args.clone()
        } else {
            let listed = match list_binary_tests_async(
                &test_cmd,
                manager,
                managed_environment,
                task_id,
                task_id_for_display,
            )
            .await?
            {
                ProbeResult::Value(listed) => listed,
                ProbeResult::Canceled(reason) => return Ok(StepOutcome::Canceled(reason)),
            };
            plan_libtest_args(&parsed.harness_args, &filter.skip_exact, || listed)
        };
        test_cmd.args(args);

        let banner = format_running_banner(bin, &parsed.cwd, &target_directory);
        let _ = writeln!(stdout_writer, "{banner}");

        match run_streaming(
            test_cmd,
            manager,
            managed_environment,
            task_id,
            task_id_for_display,
            takes_input,
            offer_stdin,
            stdout_writer,
        )
        .await?
        {
            ProcessStep::Exited {
                exit: ChildExit::Finished(Some(0)),
                is_closing: false,
                ..
            } => {}
            ProcessStep::Exited {
                exit,
                label,
                is_closing,
            } => {
                if let Some(reason) = cancel_reason_for_exit(exit, is_closing) {
                    return Ok(StepOutcome::Canceled(reason));
                }
                if first_failure.is_none() {
                    first_failure = Some((exit, label, is_closing));
                }
                if !parsed.no_fail_fast {
                    break;
                }
            }
            ProcessStep::SpawnError(err) => {
                return Ok(StepOutcome::SpawnError(err));
            }
            ProcessStep::Canceled => {
                return Ok(StepOutcome::Canceled(CancelReason::Shutdown));
            }
        }
    }

    // Phase 3: Separate doctest phase (only when no explicit target selector
    // was passed and a selected package requires doctests).
    let selected_doc_pkgs =
        selected_doctest_packages(filter, &parsed.cargo_args, &ids_by_name, &packages_by_id);
    let mut ran_doctests = false;
    if !parsed.has_target_selector
        && !selected_doc_pkgs.is_empty()
        && (first_failure.is_none() || parsed.no_fail_fast)
    {
        let workspace_doc_pkgs =
            workspace_doctestable_packages(&parsed.cargo_args, &packages_by_id);
        let listed_doctests = if selected_doc_pkgs == workspace_doc_pkgs {
            None
        } else {
            match list_doctests_async(
                cmd,
                &parsed,
                manager,
                managed_environment,
                task_id,
                task_id_for_display,
            )
            .await?
            {
                ProbeResult::Value(listed) => listed,
                ProbeResult::Canceled(reason) => return Ok(StepOutcome::Canceled(reason)),
            }
        };
        let doctest_plan = plan_doctest_invocation(
            &parsed,
            &workspace_root,
            &selected_doc_pkgs,
            &workspace_doc_pkgs,
            &packages_by_id,
            listed_doctests.as_deref(),
            filter.full_workspace_build,
        );
        if let Some(doc_args) = build_doctest_command_args(&parsed, &doctest_plan, &packages_by_id)
        {
            ran_doctests = true;
            let mut doc_cmd = clone_base_command(cmd, parsed.cwd.clone());
            doc_cmd.args(doc_args);

            match run_streaming(
                doc_cmd,
                manager,
                managed_environment,
                task_id,
                task_id_for_display,
                takes_input,
                offer_stdin,
                stdout_writer,
            )
            .await?
            {
                ProcessStep::Exited {
                    exit: ChildExit::Finished(Some(0)),
                    is_closing: false,
                    ..
                } => {}
                ProcessStep::Exited {
                    exit,
                    label,
                    is_closing,
                } => {
                    if let Some(reason) = cancel_reason_for_exit(exit, is_closing) {
                        return Ok(StepOutcome::Canceled(reason));
                    }
                    if first_failure.is_none() {
                        first_failure = Some((exit, label, is_closing));
                    }
                }
                ProcessStep::SpawnError(err) => {
                    return Ok(StepOutcome::SpawnError(err));
                }
                ProcessStep::Canceled => {
                    return Ok(StepOutcome::Canceled(CancelReason::Shutdown));
                }
            }
        }
    }

    let test_elapsed = test_start.elapsed();
    let doctest_label = if ran_doctests { "ran" } else { "skipped" };
    tracing::debug!(
        task = %task_id,
        retained = retained_count,
        discovered = discovered_count,
        skipped = skipped_count,
        doctests = doctest_label,
        build_ms = build_elapsed.as_millis() as u64,
        test_ms = test_elapsed.as_millis() as u64,
        "completed separated Cargo workspace build and filtered test execution"
    );
    let _ = writeln!(
        stdout_writer,
        "turbo: cargo test filter ran {retained_count}/{discovered_count} test binaries \
         ({skipped_count} skipped, doctests: {doctest_label}) [build: {}ms, test: {}ms]",
        build_elapsed.as_millis(),
        test_elapsed.as_millis(),
    );

    if let Some((exit, label, is_closing)) = first_failure {
        Ok(StepOutcome::Failed {
            exit,
            label,
            is_closing,
        })
    } else {
        Ok(StepOutcome::Success)
    }
}

pub(crate) enum StepOutcome {
    Success,
    Failed {
        exit: ChildExit,
        label: String,
        is_closing: bool,
    },
    SpawnError(io::Error),
    Canceled(CancelReason),
}

enum ProbeResult<T> {
    Value(T),
    Canceled(CancelReason),
}

fn cancel_reason_for_exit(exit: ChildExit, is_closing: bool) -> Option<CancelReason> {
    if is_closing {
        Some(CancelReason::Shutdown)
    } else if matches!(exit, ChildExit::Killed | ChildExit::Interrupted) {
        Some(CancelReason::Restarted)
    } else {
        None
    }
}

async fn run_probe_stdout(
    cmd: Command,
    manager: &ProcessManager,
    managed_environment: Option<&Arc<dyn crate::ManagedEnvironment>>,
    task_id: &TaskId<'static>,
    task_id_for_display: &str,
) -> Result<ProbeResult<Option<Vec<u8>>>, InternalError> {
    let mut stdout = Vec::new();
    let mut stderr = io::sink();
    match run_piped_split(
        cmd,
        manager,
        managed_environment,
        task_id,
        task_id_for_display,
        &mut stdout,
        &mut stderr,
    )
    .await?
    {
        ProcessStep::Exited {
            exit, is_closing, ..
        } => {
            if let Some(reason) = cancel_reason_for_exit(exit, is_closing) {
                Ok(ProbeResult::Canceled(reason))
            } else if matches!(exit, ChildExit::Finished(Some(0))) {
                Ok(ProbeResult::Value(Some(stdout)))
            } else {
                Ok(ProbeResult::Value(None))
            }
        }
        ProcessStep::SpawnError(_) => Ok(ProbeResult::Value(None)),
        ProcessStep::Canceled => Ok(ProbeResult::Canceled(CancelReason::Shutdown)),
    }
}

enum ProcessStep {
    Exited {
        exit: ChildExit,
        label: String,
        is_closing: bool,
    },
    SpawnError(io::Error),
    Canceled,
}

async fn run_piped_split<W1: Write, W2: Write>(
    cmd: Command,
    manager: &ProcessManager,
    managed_environment: Option<&Arc<dyn crate::ManagedEnvironment>>,
    task_id: &TaskId<'static>,
    task_id_for_display: &str,
    stdout_pipe: &mut W1,
    stderr_pipe: &mut W2,
) -> Result<ProcessStep, InternalError> {
    if let Some(tools) = managed_environment {
        tools.revalidate().map_err(InternalError::ManagedTools)?;
    }
    let mut process = match manager.spawn_piped(cmd, STOP_TIMEOUT, task_id.clone()) {
        Some(Ok(child)) => child,
        Some(Err(err)) => return Ok(ProcessStep::SpawnError(err)),
        None => return Ok(ProcessStep::Canceled),
    };
    let label = process.label().to_owned();
    let mut exit_observer = process.clone();
    let log = turborepo_log::log(turborepo_log::Source::turbo(turborepo_log::Subsystem::Run));
    let result = wait_for_output(
        exit_observer.wait(),
        process.wait_with_split_outputs(stdout_pipe, stderr_pipe),
        || emit_output_wait_status(&log, task_id_for_display),
    )
    .await;
    match result {
        Ok(Some(exit)) => Ok(ProcessStep::Exited {
            exit,
            label,
            is_closing: process.is_closing(),
        }),
        Err(e) => Err(InternalError::Io(turbopath::IoError::new("run", e))),
        Ok(None) => Err(InternalError::UnknownChildExit),
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_streaming<W: Write>(
    cmd: Command,
    manager: &ProcessManager,
    managed_environment: Option<&Arc<dyn crate::ManagedEnvironment>>,
    task_id: &TaskId<'static>,
    task_id_for_display: &str,
    takes_input: bool,
    offer_stdin: Option<StdinOffer<'_>>,
    stdout_writer: &mut W,
) -> Result<ProcessStep, InternalError> {
    if let Some(tools) = managed_environment {
        tools.revalidate().map_err(InternalError::ManagedTools)?;
    }
    let mut process = match manager.spawn(cmd, STOP_TIMEOUT, task_id.clone()) {
        Some(Ok(child)) => child,
        Some(Err(err)) => return Ok(ProcessStep::SpawnError(err)),
        None => return Ok(ProcessStep::Canceled),
    };
    let _stdin_guard = if takes_input {
        match process.take_stdin() {
            Some(ChildStdin::Writable(stdin)) => match offer_stdin {
                Some(offer) => offer(stdin).map(ChildStdin::Writable),
                None => Some(ChildStdin::Writable(stdin)),
            },
            Some(stdin) => Some(stdin),
            None => None,
        }
    } else {
        None
    };
    let _non_interactive_stdin_guard = if !takes_input {
        if manager.use_pty() {
            process.take_stdin()
        } else if !manager.closing_stdin_ends_process() {
            process.stdin();
            None
        } else {
            None
        }
    } else {
        None
    };
    let label = process.label().to_owned();
    let mut exit_observer = process.clone();
    let log = turborepo_log::log(turborepo_log::Source::turbo(turborepo_log::Subsystem::Run));
    let result = wait_for_output(
        exit_observer.wait(),
        process.wait_with_piped_outputs(stdout_writer),
        || emit_output_wait_status(&log, task_id_for_display),
    )
    .await;
    match result {
        Ok(Some(exit)) => Ok(ProcessStep::Exited {
            exit,
            label,
            is_closing: process.is_closing(),
        }),
        Err(e) => Err(InternalError::Io(turbopath::IoError::new("run", e))),
        Ok(None) => Err(InternalError::UnknownChildExit),
    }
}

fn clone_probe_command(
    program: &OsStr,
    cwd: Option<AbsoluteSystemPathBuf>,
    template: &Command,
) -> Command {
    let mut cmd = Command::new(program);
    if let Some(cwd) = cwd {
        cmd.current_dir(cwd);
    }
    if template.is_env_clear() {
        cmd.env_clear();
    }
    cmd.envs(template.get_env().iter());
    cmd
}

fn clone_base_command(template: &Command, cwd: AbsoluteSystemPathBuf) -> Command {
    let mut cmd = Command::new(template.program());
    cmd.current_dir(cwd);
    if template.is_env_clear() {
        cmd.env_clear();
    }
    cmd.envs(template.get_env().iter());
    if template.will_open_stdin() {
        cmd.open_stdin();
    }
    if let Some(group) = template.serial_group_name() {
        cmd.serial_group(group);
    }
    cmd
}

fn is_cargo_program(program: &OsStr) -> bool {
    Path::new(program)
        .file_name()
        .and_then(OsStr::to_str)
        .is_some_and(|name| {
            name.eq_ignore_ascii_case("cargo") || name.eq_ignore_ascii_case("cargo.exe")
        })
}

fn find_env_entry<'a>(cmd: &'a Command, name: &str) -> Option<(&'a OsStr, &'a OsStr)> {
    if cfg!(windows) {
        cmd.get_env()
            .iter()
            .find(|(k, _)| k.to_str().is_some_and(|s| s.eq_ignore_ascii_case(name)))
            .map(|(k, v)| (k.as_os_str(), v.as_os_str()))
    } else {
        cmd.get_env()
            .get_key_value(OsStr::new(name))
            .map(|(k, v)| (k.as_os_str(), v.as_os_str()))
    }
}

// Only consulted when `!cmd.is_env_clear()`, i.e. the caller's Command
// explicitly inherits the ambient process environment instead of carrying a
// cleared captured env map.
#[allow(clippy::disallowed_methods)]
fn effective_env_value(cmd: &Command, name: &str) -> Option<OsString> {
    if let Some((_, value)) = find_env_entry(cmd, name) {
        return Some(value.to_os_string());
    }
    if cmd.is_env_clear() {
        return None;
    }
    std::env::var_os(name)
}

fn is_cargo_runner_env_key(key: &str) -> bool {
    if cfg!(windows) {
        let upper = key.to_ascii_uppercase();
        upper.starts_with("CARGO_TARGET_") && upper.ends_with("_RUNNER")
    } else {
        key.starts_with("CARGO_TARGET_") && key.ends_with("_RUNNER")
    }
}

#[allow(clippy::disallowed_methods)]
fn has_cargo_runner_env(cmd: &Command) -> bool {
    if cmd
        .get_env()
        .iter()
        .any(|(k, v)| !v.is_empty() && k.to_str().is_some_and(is_cargo_runner_env_key))
    {
        return true;
    }
    if cmd.is_env_clear() {
        return false;
    }
    std::env::vars_os().any(|(k, v)| {
        !v.is_empty()
            && k.to_str()
                .is_some_and(|s| is_cargo_runner_env_key(s) && find_env_entry(cmd, s).is_none())
    })
}

fn has_cargo_build_target_env(cmd: &Command) -> bool {
    effective_env_value(cmd, "CARGO_BUILD_TARGET").is_some_and(|v| !v.is_empty())
}

fn cargo_home_dirs(cmd: &Command, cwd: &Path) -> Vec<PathBuf> {
    if let Some(cargo_home) = effective_env_value(cmd, "CARGO_HOME")
        && !cargo_home.is_empty()
    {
        let path = PathBuf::from(cargo_home);
        return vec![if path.is_absolute() {
            path
        } else {
            cwd.join(path)
        }];
    }

    let mut dirs = Vec::new();
    if cfg!(windows)
        && let Some(user_profile) = effective_env_value(cmd, "USERPROFILE")
        && !user_profile.is_empty()
    {
        dirs.push(PathBuf::from(user_profile).join(".cargo"));
    }
    if let Some(home) = effective_env_value(cmd, "HOME")
        && !home.is_empty()
    {
        let path = PathBuf::from(home).join(".cargo");
        if !dirs.contains(&path) {
            dirs.push(path);
        }
    }
    dirs
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum RawCargoEnvEntry {
    String(OsString),
    Table {
        value: Option<(String, PathBuf)>,
        relative: Option<bool>,
        force: Option<bool>,
    },
}

fn cargo_config_file_in_dir(dir: &Path) -> Result<Option<PathBuf>, &'static str> {
    // Cargo prefers the legacy extensionless `config` file over `config.toml`
    // when both exist in the same directory.
    for name in ["config", "config.toml"] {
        let candidate = dir.join(name);
        match std::fs::symlink_metadata(&candidate) {
            Ok(_) => return Ok(Some(candidate)),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(_) => return Err("unsupported Cargo command configuration"),
        }
    }
    Ok(None)
}

fn load_cargo_config(cmd: &Command, cwd: &Path) -> Result<CargoConfig, &'static str> {
    let mut ancestor_dirs: Vec<PathBuf> = cwd.ancestors().map(|dir| dir.join(".cargo")).collect();
    ancestor_dirs.reverse();

    let mut ordered_dirs: Vec<PathBuf> = Vec::new();
    let mut seen_dirs: HashSet<PathBuf> = HashSet::new();

    // Lower precedence: CARGO_HOME config (only when not already covered by
    // the ancestor chain).
    let ancestor_normalized: HashSet<PathBuf> = ancestor_dirs
        .iter()
        .map(|dir| normalize_path(dir))
        .collect();
    for home_dir in cargo_home_dirs(cmd, cwd) {
        let norm = normalize_path(&home_dir);
        if !ancestor_normalized.contains(&norm) && seen_dirs.insert(norm) {
            ordered_dirs.push(home_dir);
        }
    }
    for dir in ancestor_dirs {
        let norm = normalize_path(&dir);
        if seen_dirs.insert(norm) {
            ordered_dirs.push(dir);
        }
    }

    let mut config = CargoConfig::default();
    let mut raw_env: BTreeMap<String, RawCargoEnvEntry> = BTreeMap::new();
    let mut visited_files: HashSet<PathBuf> = HashSet::new();
    for dir in ordered_dirs {
        if let Some(file) = cargo_config_file_in_dir(&dir)? {
            load_cargo_config_file(&file, &mut config, &mut raw_env, &mut visited_files)?;
        }
    }
    for (key, raw_entry) in raw_env {
        let entry = match raw_entry {
            RawCargoEnvEntry::String(value) => CargoConfigEnvEntry {
                value,
                force: false,
            },
            RawCargoEnvEntry::Table {
                value,
                relative,
                force,
            } => {
                let Some((raw, rel_base)) = value else {
                    return Err("unsupported Cargo command configuration");
                };
                let resolved = if relative.unwrap_or(false) {
                    rel_base.join(raw).into_os_string()
                } else {
                    OsString::from(raw)
                };
                CargoConfigEnvEntry {
                    value: resolved,
                    force: force.unwrap_or(false),
                }
            }
        };
        config.env.insert(key, entry);
    }
    Ok(config)
}

fn load_cargo_config_file(
    path: &Path,
    config: &mut CargoConfig,
    raw_env: &mut BTreeMap<String, RawCargoEnvEntry>,
    visited: &mut HashSet<PathBuf>,
) -> Result<(), &'static str> {
    let canonical = normalize_path(path);
    if !visited.insert(canonical.clone()) {
        return Ok(());
    }

    let text =
        std::fs::read_to_string(path).map_err(|_| "unsupported Cargo command configuration")?;
    let table = text
        .parse::<toml::Table>()
        .map_err(|_| "unsupported Cargo command configuration")?;

    // Cargo loads `include` entries before the current file's own keys so the
    // including file overrides included values and later includes override
    // earlier ones.
    if let Some(include) = table.get("include") {
        let include_dir = path.parent().unwrap_or_else(|| Path::new(""));
        let items: &[toml::Value] = match include {
            toml::Value::Array(items) => items,
            _ => return Err("unsupported Cargo command configuration"),
        };
        for item in items {
            let (rel_path, optional) = match item {
                toml::Value::String(s) => (s.as_str(), false),
                toml::Value::Table(entry) => {
                    let Some(p) = entry.get("path").and_then(toml::Value::as_str) else {
                        return Err("unsupported Cargo command configuration");
                    };
                    let optional = match entry.get("optional") {
                        None => false,
                        Some(toml::Value::Boolean(b)) => *b,
                        Some(_) => return Err("unsupported Cargo command configuration"),
                    };
                    (p, optional)
                }
                _ => return Err("unsupported Cargo command configuration"),
            };
            let include_path = include_dir.join(rel_path);
            match std::fs::symlink_metadata(&include_path) {
                Ok(_) => load_cargo_config_file(&include_path, config, raw_env, visited)?,
                Err(err) if err.kind() == io::ErrorKind::NotFound && optional => {}
                Err(_) => return Err("unsupported Cargo command configuration"),
            }
        }
    }

    // Any `target.<spec>.runner` requires Cargo's runner dispatch rather than
    // executing test artifacts directly.
    if let Some(targets) = table.get("target").and_then(toml::Value::as_table) {
        for target_cfg in targets.values() {
            if target_cfg
                .as_table()
                .is_some_and(|t| t.contains_key("runner"))
            {
                return Err("unsupported Cargo command configuration");
            }
        }
    }

    if let Some(build) = table.get("build").and_then(toml::Value::as_table) {
        if build.contains_key("target") {
            return Err("unsupported Cargo command configuration");
        }
        if let Some(rustc) = build.get("rustc") {
            match rustc.as_str() {
                Some(prog) if !prog.is_empty() => {
                    config.rustc = Some(OsString::from(prog));
                }
                _ => return Err("unsupported Cargo command configuration"),
            }
        }
    }

    if let Some(env_val) = table.get("env") {
        let Some(env_table) = env_val.as_table() else {
            return Err("unsupported Cargo command configuration");
        };
        // Cargo resolves `[env]` `relative = true` paths against the parent of
        // the directory containing the config file that defined `value` (for
        // example `/repo` for `/repo/.cargo/config.toml`).
        let rel_base = path
            .parent()
            .and_then(Path::parent)
            .or_else(|| path.parent())
            .unwrap_or_else(|| Path::new(""));
        for (key, value) in env_table {
            match value {
                toml::Value::String(s) => {
                    if matches!(raw_env.get(key), Some(RawCargoEnvEntry::Table { .. })) {
                        return Err("unsupported Cargo command configuration");
                    }
                    raw_env.insert(key.clone(), RawCargoEnvEntry::String(OsString::from(s)));
                }
                toml::Value::Table(t) => {
                    for field in t.keys() {
                        if !matches!(field.as_str(), "value" | "relative" | "force") {
                            return Err("unsupported Cargo command configuration");
                        }
                    }
                    let new_value = match t.get("value") {
                        None => None,
                        Some(toml::Value::String(raw)) => {
                            Some((raw.clone(), rel_base.to_path_buf()))
                        }
                        Some(_) => return Err("unsupported Cargo command configuration"),
                    };
                    let new_relative = match t.get("relative") {
                        None => None,
                        Some(toml::Value::Boolean(b)) => Some(*b),
                        Some(_) => return Err("unsupported Cargo command configuration"),
                    };
                    let new_force = match t.get("force") {
                        None => None,
                        Some(toml::Value::Boolean(b)) => Some(*b),
                        Some(_) => return Err("unsupported Cargo command configuration"),
                    };
                    match raw_env.entry(key.clone()) {
                        std::collections::btree_map::Entry::Vacant(slot) => {
                            slot.insert(RawCargoEnvEntry::Table {
                                value: new_value,
                                relative: new_relative,
                                force: new_force,
                            });
                        }
                        std::collections::btree_map::Entry::Occupied(mut slot) => {
                            let RawCargoEnvEntry::Table {
                                value: cur_value,
                                relative: cur_relative,
                                force: cur_force,
                            } = slot.get_mut()
                            else {
                                return Err("unsupported Cargo command configuration");
                            };
                            if let Some(v) = new_value {
                                *cur_value = Some(v);
                            }
                            if let Some(r) = new_relative {
                                *cur_relative = Some(r);
                            }
                            if let Some(f) = new_force {
                                *cur_force = Some(f);
                            }
                        }
                    }
                }
                _ => return Err("unsupported Cargo command configuration"),
            }
        }
    }

    Ok(())
}

fn parse_cargo_workspace_test_command(cmd: &Command) -> Option<ParsedCargoTestCommand> {
    if !is_cargo_program(cmd.program()) {
        return None;
    }
    if has_cargo_runner_env(cmd) || has_cargo_build_target_env(cmd) {
        return None;
    }
    let cwd = cmd.get_cwd()?.clone();
    let args = cmd.get_args();
    let (cargo_slice, harness_slice) = match args.iter().position(|arg| arg == "--") {
        Some(idx) => (&args[..idx], &args[idx + 1..]),
        None => (args, &[][..]),
    };

    if cargo_slice.first().and_then(|arg| arg.to_str()) != Some("test") {
        return None;
    }

    let mut has_workspace = false;
    let mut no_fail_fast = false;
    let mut has_target_selector = false;
    let mut idx = 1;
    while idx < cargo_slice.len() {
        let s = cargo_slice[idx].to_str()?;
        match s {
            "--workspace" | "--all" => {
                has_workspace = true;
                idx += 1;
            }
            "--no-fail-fast" => {
                no_fail_fast = true;
                idx += 1;
            }
            "--lib" | "--tests" => {
                has_target_selector = true;
                idx += 1;
            }
            "--test" => {
                has_target_selector = true;
                if idx + 1 >= cargo_slice.len()
                    || cargo_slice[idx + 1]
                        .to_str()
                        .is_none_or(|val| val.starts_with('-'))
                {
                    return None;
                }
                idx += 2;
            }
            _ if s.starts_with("--test=") => {
                has_target_selector = true;
                idx += 1;
            }
            "--no-run" | "--doc" | "--examples" | "--benches" | "--bins" | "--all-targets"
            | "--message-format" | "--package" | "-p" | "--target" | "--bin" | "--example"
            | "--bench" | "--config" | "-h" | "--help" => return None,
            _ if s.starts_with("--message-format=")
                || s.starts_with("--package=")
                || s.starts_with("-p=")
                || s.starts_with("--target=")
                || s.starts_with("--bin=")
                || s.starts_with("--example=")
                || s.starts_with("--bench=")
                || s.starts_with("--config=") =>
            {
                return None;
            }
            "--exclude" | "--features" | "-F" | "--manifest-path" | "--target-dir"
            | "--profile" | "--jobs" | "-j" | "--color" | "-Z" | "--timings" => {
                // Value-taking Cargo flags: consume the following value.
                if idx + 1 >= cargo_slice.len() {
                    return None;
                }
                idx += 2;
            }
            _ if s.starts_with('-') => {
                idx += 1;
            }
            _ => {
                // Positional test name filter before `--`: preserve original
                // Cargo invocation so filter semantics cannot diverge.
                return None;
            }
        }
    }

    if !has_workspace {
        return None;
    }

    Some(ParsedCargoTestCommand {
        cargo_args: cargo_slice.to_vec(),
        harness_args: harness_slice.to_vec(),
        no_fail_fast,
        has_target_selector,
        cwd,
    })
}

fn metadata_flags_from_cargo_args(cargo_args: &[OsString]) -> Vec<OsString> {
    let mut out = Vec::new();
    let mut iter = cargo_args.iter().skip(1);
    while let Some(arg) = iter.next() {
        let Some(s) = arg.to_str() else {
            continue;
        };
        match s {
            "--locked" | "--frozen" | "--offline" => out.push(arg.clone()),
            "--manifest-path" => {
                if let Some(val) = iter.next() {
                    out.push(arg.clone());
                    out.push(val.clone());
                }
            }
            _ if s.starts_with("--manifest-path=") => out.push(arg.clone()),
            _ => {}
        }
    }
    out
}

async fn load_cargo_metadata(
    cmd: &Command,
    parsed: &ParsedCargoTestCommand,
    manager: &ProcessManager,
    managed_environment: Option<&Arc<dyn crate::ManagedEnvironment>>,
    task_id: &TaskId<'static>,
    task_id_for_display: &str,
) -> Result<ProbeResult<Option<CargoMetadata>>, InternalError> {
    let mut meta_cmd = clone_probe_command(cmd.program(), Some(parsed.cwd.clone()), cmd);
    let mut meta_args = vec![
        OsString::from("metadata"),
        OsString::from("--no-deps"),
        OsString::from("--format-version"),
        OsString::from("1"),
    ];
    meta_args.extend(metadata_flags_from_cargo_args(&parsed.cargo_args));
    meta_cmd.args(meta_args);

    let stdout = match run_probe_stdout(
        meta_cmd,
        manager,
        managed_environment,
        task_id,
        task_id_for_display,
    )
    .await?
    {
        ProbeResult::Value(Some(stdout)) => stdout,
        ProbeResult::Value(None) => return Ok(ProbeResult::Value(None)),
        ProbeResult::Canceled(reason) => return Ok(ProbeResult::Canceled(reason)),
    };
    let Ok(mut metadata) = serde_json::from_slice::<CargoMetadata>(&stdout) else {
        return Ok(ProbeResult::Value(None));
    };
    populate_manifest_harnesses(&mut metadata.packages);
    Ok(ProbeResult::Value(Some(metadata)))
}

async fn resolve_rustc_lib_dirs(
    cmd: &Command,
    cwd: &AbsoluteSystemPathBuf,
    config: &CargoConfig,
    manager: &ProcessManager,
    managed_environment: Option<&Arc<dyn crate::ManagedEnvironment>>,
    task_id: &TaskId<'static>,
    task_id_for_display: &str,
) -> Result<ProbeResult<Vec<PathBuf>>, InternalError> {
    let config_env_value = |name: &str| {
        config.env.get(name).and_then(|entry| {
            if entry.force || effective_env_value(cmd, name).is_none() {
                Some(entry.value.clone())
            } else {
                None
            }
        })
    };
    let rustc_prog = config_env_value("RUSTC")
        .filter(|v| !v.is_empty())
        .or_else(|| effective_env_value(cmd, "RUSTC").filter(|v| !v.is_empty()))
        .or_else(|| config_env_value("CARGO_BUILD_RUSTC").filter(|v| !v.is_empty()))
        .or_else(|| effective_env_value(cmd, "CARGO_BUILD_RUSTC").filter(|v| !v.is_empty()))
        .or_else(|| config.rustc.clone())
        .unwrap_or_else(|| OsString::from("rustc"));
    let mut rustc_cmd = clone_probe_command(&rustc_prog, Some(cwd.clone()), cmd);
    for (key, entry) in &config.env {
        let existing = find_env_entry(cmd, key);
        if entry.force || effective_env_value(cmd, key).is_none() {
            let env_key = existing
                .map(|(k, _)| k)
                .unwrap_or_else(|| OsStr::new(key.as_str()));
            rustc_cmd.env(env_key, &entry.value);
        }
    }
    rustc_cmd.args(["--print", "target-libdir", "--print", "sysroot"]);

    let stdout = match run_probe_stdout(
        rustc_cmd,
        manager,
        managed_environment,
        task_id,
        task_id_for_display,
    )
    .await?
    {
        ProbeResult::Value(Some(stdout)) => stdout,
        ProbeResult::Value(None) => return Ok(ProbeResult::Value(Vec::new())),
        ProbeResult::Canceled(reason) => return Ok(ProbeResult::Canceled(reason)),
    };
    let Ok(stdout) = String::from_utf8(stdout) else {
        return Ok(ProbeResult::Value(Vec::new()));
    };
    Ok(ProbeResult::Value(parse_rustc_lib_dirs(&stdout)))
}

fn parse_rustc_lib_dirs(stdout: &str) -> Vec<PathBuf> {
    let mut lines = stdout
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty());
    let mut dirs = Vec::new();
    if let Some(target_libdir) = lines.next() {
        dirs.push(PathBuf::from(target_libdir));
    }
    if let Some(sysroot) = lines.next() {
        let sysroot_lib = PathBuf::from(sysroot).join("lib");
        if !dirs.contains(&sysroot_lib) {
            dirs.push(sysroot_lib);
        }
    }
    dirs
}

fn parse_build_messages(
    json_stdout: &[u8],
    packages_by_id: &HashMap<String, MetadataPackage>,
) -> BuildArtifacts {
    let mut artifacts = BuildArtifacts::default();
    let mut seen_binaries = BTreeSet::new();

    for line in json_stdout.split(|&b| b == b'\n') {
        if line.is_empty() || !line.starts_with(b"{") {
            continue;
        }
        let Ok(message) = serde_json::from_slice::<CargoMessage>(line) else {
            continue;
        };
        match message {
            CargoMessage::CompilerArtifact {
                package_id,
                target,
                profile,
                executable: Some(executable),
            } => {
                if !profile.test && target.kind.iter().any(|k| k == "bin") {
                    artifacts
                        .bin_executables
                        .entry(package_id)
                        .or_default()
                        .push((target.name, executable));
                } else if profile.test {
                    let Some(pkg) = packages_by_id.get(&package_id) else {
                        continue;
                    };
                    if !seen_binaries.insert(executable.clone()) {
                        continue;
                    }
                    let harness = pkg.target_harness(&target);
                    artifacts.test_binaries.push(CompiledTestBinary {
                        package_id,
                        package_name: pkg.name.clone(),
                        target_name: target.name,
                        target_kinds: target.kind,
                        src_path: target.src_path,
                        executable,
                        harness,
                    });
                }
            }
            CargoMessage::BuildScriptExecuted {
                package_id,
                env,
                out_dir,
                linked_paths,
            } => {
                let entry = artifacts.build_scripts.entry(package_id).or_default();
                if out_dir.is_some() {
                    entry.out_dir = out_dir;
                }
                entry.env.extend(env);
                entry.linked_paths.extend(linked_paths);
            }
            CargoMessage::BuildFinished { success } => {
                artifacts.build_finished_ok = success;
            }
            CargoMessage::CompilerArtifact {
                executable: None, ..
            }
            | CargoMessage::Other => {}
        }
    }

    artifacts
}

fn is_library_kind(kinds: &[String]) -> bool {
    kinds.iter().any(|kind| {
        matches!(
            kind.as_str(),
            "lib" | "rlib" | "dylib" | "cdylib" | "staticlib" | "proc-macro"
        )
    })
}

fn target_kind_order(kinds: &[String]) -> u8 {
    if is_library_kind(kinds) {
        0
    } else if kinds.iter().any(|k| k == "bin") {
        1
    } else if kinds.iter().any(|k| k == "test") {
        2
    } else if kinds.iter().any(|k| k == "example") {
        3
    } else {
        4
    }
}

fn selects_binary(filter: &CargoTestExecutionFilter, bin: &CompiledTestBinary) -> bool {
    let Some(selection) = filter.packages.get(&bin.package_name) else {
        return false;
    };
    match selection {
        CargoTestPackageSelection::All => true,
        CargoTestPackageSelection::Library { .. } => is_library_kind(&bin.target_kinds),
        CargoTestPackageSelection::Integration(names) => {
            bin.target_kinds.iter().any(|k| k == "test") && names.contains(&bin.target_name)
        }
    }
}

fn selected_doctest_packages(
    filter: &CargoTestExecutionFilter,
    cargo_args: &[OsString],
    ids_by_name: &HashMap<String, Vec<String>>,
    packages_by_id: &HashMap<String, MetadataPackage>,
) -> BTreeSet<String> {
    let excluded = excluded_packages_from_cargo_args(cargo_args);
    filter
        .packages
        .iter()
        .filter(|(name, selection)| {
            let wants_doctests = matches!(
                selection,
                CargoTestPackageSelection::All
                    | CargoTestPackageSelection::Library { doctests: true }
            );
            wants_doctests
                && !excluded.contains(*name)
                && ids_by_name
                    .get(*name)
                    .into_iter()
                    .flatten()
                    .filter_map(|id| packages_by_id.get(id))
                    .any(MetadataPackage::has_doctests)
        })
        .map(|(name, _)| name.clone())
        .collect()
}

fn excluded_packages_from_cargo_args(cargo_args: &[OsString]) -> BTreeSet<String> {
    let mut excluded = BTreeSet::new();
    let mut iter = cargo_args.iter().skip(1);
    while let Some(arg) = iter.next() {
        let Some(s) = arg.to_str() else {
            continue;
        };
        if s == "--exclude" {
            if let Some(name) = iter.next().and_then(|v| v.to_str()) {
                excluded.insert(name.to_owned());
            }
        } else if let Some(name) = s.strip_prefix("--exclude=") {
            excluded.insert(name.to_owned());
        }
    }
    excluded
}

fn workspace_doctestable_packages(
    cargo_args: &[OsString],
    packages_by_id: &HashMap<String, MetadataPackage>,
) -> BTreeSet<String> {
    let excluded = excluded_packages_from_cargo_args(cargo_args);
    packages_by_id
        .values()
        .filter(|pkg| pkg.has_doctests() && !excluded.contains(&pkg.name))
        .map(|pkg| pkg.name.clone())
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum DoctestPlan {
    Skip,
    RunWorkspace { extra_skip_paths: Vec<String> },
    RunScopedPackages(BTreeSet<String>),
}

async fn list_doctests_async(
    cmd: &Command,
    parsed: &ParsedCargoTestCommand,
    manager: &ProcessManager,
    managed_environment: Option<&Arc<dyn crate::ManagedEnvironment>>,
    task_id: &TaskId<'static>,
    task_id_for_display: &str,
) -> Result<ProbeResult<Option<Vec<String>>>, InternalError> {
    let mut list_cmd = clone_probe_command(cmd.program(), Some(parsed.cwd.clone()), cmd);
    let mut list_args = parsed.cargo_args.clone();
    list_args.extend(["--doc", "--", "--list"].into_iter().map(OsString::from));
    list_cmd.args(list_args);

    let stdout = match run_probe_stdout(
        list_cmd,
        manager,
        managed_environment,
        task_id,
        task_id_for_display,
    )
    .await?
    {
        ProbeResult::Value(Some(stdout)) => stdout,
        ProbeResult::Value(None) => return Ok(ProbeResult::Value(None)),
        ProbeResult::Canceled(reason) => return Ok(ProbeResult::Canceled(reason)),
    };
    let Ok(stdout) = String::from_utf8(stdout) else {
        return Ok(ProbeResult::Value(None));
    };
    Ok(ProbeResult::Value(Some(
        stdout
            .lines()
            .filter_map(|line| line.strip_suffix(": test"))
            .map(str::to_owned)
            .collect(),
    )))
}

fn owner_package_for_doctest<'a>(
    file_path: &str,
    cwd: &Path,
    packages_by_id: &'a HashMap<String, MetadataPackage>,
) -> Option<&'a str> {
    let norm_cwd = normalize_path(cwd);
    let abs_doc = normalize_path(&norm_cwd.join(file_path));
    let mut best: Option<(usize, &'a str)> = None;
    for pkg in packages_by_id.values() {
        let Some(manifest_dir) = pkg.manifest_dir() else {
            continue;
        };
        let norm_dir = normalize_path(manifest_dir);
        if abs_doc.starts_with(&norm_dir) {
            let depth = norm_dir.components().count();
            if best.is_none_or(|(best_depth, _)| depth > best_depth) {
                best = Some((depth, pkg.name.as_str()));
            }
        }
    }
    best.map(|(_, name)| name)
}

fn plan_doctest_invocation(
    parsed: &ParsedCargoTestCommand,
    workspace_root: &Path,
    selected_pkgs: &BTreeSet<String>,
    workspace_pkgs: &BTreeSet<String>,
    packages_by_id: &HashMap<String, MetadataPackage>,
    listed_doctests: Option<&[String]>,
    full_workspace_build: bool,
) -> DoctestPlan {
    if parsed.has_target_selector || selected_pkgs.is_empty() {
        return DoctestPlan::Skip;
    }
    if selected_pkgs == workspace_pkgs {
        return DoctestPlan::RunWorkspace {
            extra_skip_paths: Vec::new(),
        };
    }

    // When `full_workspace_build` is required, narrowing to `-p <pkg>` would
    // drop transitive features contributed by unselected workspace members, so
    // any fallback must keep `--workspace --doc` intact.
    let fallback = || {
        if full_workspace_build {
            DoctestPlan::RunWorkspace {
                extra_skip_paths: Vec::new(),
            }
        } else {
            DoctestPlan::RunScopedPackages(selected_pkgs.clone())
        }
    };

    let Some(listed) = listed_doctests else {
        return fallback();
    };

    let mut selected_names: Vec<&str> = Vec::new();
    let mut unselected_paths: BTreeSet<String> = BTreeSet::new();
    for entry in listed {
        let Some((file_path, _)) = entry.split_once(" - ") else {
            return fallback();
        };
        let Some(owner) = owner_package_for_doctest(file_path, workspace_root, packages_by_id)
        else {
            return fallback();
        };
        if selected_pkgs.contains(owner) {
            selected_names.push(entry.as_str());
        } else {
            unselected_paths.insert(file_path.to_owned());
        }
    }

    if selected_names.is_empty() {
        return DoctestPlan::Skip;
    }
    if unselected_paths.is_empty() {
        return DoctestPlan::RunWorkspace {
            extra_skip_paths: Vec::new(),
        };
    }

    // Preserve full workspace feature unification via `--workspace --doc` by
    // skipping only unselected source files whenever substring `--skip` is
    // unambiguous and compatible with `harness_args`.
    let harness_blocks_substring_skip = parsed
        .harness_args
        .iter()
        .any(|arg| arg == "--exact" || arg == "--list");
    let skip_arg_bytes: usize = unselected_paths
        .iter()
        .map(|path| "--skip ".len() + path.len() + 1)
        .sum();
    let paths_safe = !harness_blocks_substring_skip
        && skip_arg_bytes <= 8192
        && unselected_paths.iter().all(|path| {
            !path.is_empty()
                && !path.chars().any(char::is_whitespace)
                && !selected_names
                    .iter()
                    .any(|name| name.contains(path.as_str()))
        });

    if paths_safe {
        DoctestPlan::RunWorkspace {
            extra_skip_paths: unselected_paths.into_iter().collect(),
        }
    } else {
        fallback()
    }
}

fn scope_doc_cargo_args(
    cargo_args: &[OsString],
    selected_pkgs: &BTreeSet<String>,
    packages_by_id: &HashMap<String, MetadataPackage>,
) -> Vec<OsString> {
    let workspace_names: HashSet<&str> = packages_by_id
        .values()
        .map(|pkg| pkg.name.as_str())
        .collect();
    let mut out = Vec::with_capacity(cargo_args.len() + selected_pkgs.len() * 2);
    let mut idx = 0;
    while idx < cargo_args.len() {
        let Some(s) = cargo_args[idx].to_str() else {
            out.push(cargo_args[idx].clone());
            idx += 1;
            continue;
        };
        match s {
            "--workspace" | "--all" => {
                idx += 1;
            }
            "--exclude" => {
                idx += 2;
            }
            _ if s.starts_with("--exclude=") => {
                idx += 1;
            }
            "--features" | "-F" => {
                if let Some(val) = cargo_args.get(idx + 1).and_then(|v| v.to_str()) {
                    let kept: Vec<&str> = val
                        .split(|c: char| c == ',' || c.is_ascii_whitespace())
                        .filter(|tok| !tok.is_empty())
                        .filter(|tok| {
                            tok.split_once('/').is_none_or(|(pkg, _)| {
                                !workspace_names.contains(pkg) || selected_pkgs.contains(pkg)
                            })
                        })
                        .collect();
                    if !kept.is_empty() {
                        out.push(cargo_args[idx].clone());
                        out.push(OsString::from(kept.join(",")));
                    }
                    idx += 2;
                } else {
                    idx += 1;
                }
            }
            _ if s.starts_with("--features=") => {
                let val = &s["--features=".len()..];
                let kept: Vec<&str> = val
                    .split(|c: char| c == ',' || c.is_ascii_whitespace())
                    .filter(|tok| !tok.is_empty())
                    .filter(|tok| {
                        tok.split_once('/').is_none_or(|(pkg, _)| {
                            !workspace_names.contains(pkg) || selected_pkgs.contains(pkg)
                        })
                    })
                    .collect();
                if !kept.is_empty() {
                    out.push(OsString::from(format!("--features={}", kept.join(","))));
                }
                idx += 1;
            }
            _ => {
                out.push(cargo_args[idx].clone());
                idx += 1;
            }
        }
    }
    for pkg in selected_pkgs {
        out.push(OsString::from("-p"));
        out.push(OsString::from(pkg));
    }
    out
}

fn build_doctest_command_args(
    parsed: &ParsedCargoTestCommand,
    plan: &DoctestPlan,
    packages_by_id: &HashMap<String, MetadataPackage>,
) -> Option<Vec<OsString>> {
    match plan {
        DoctestPlan::Skip => None,
        DoctestPlan::RunWorkspace { extra_skip_paths } => {
            let mut doc_args = parsed.cargo_args.clone();
            doc_args.push(OsString::from("--doc"));
            if !extra_skip_paths.is_empty() || !parsed.harness_args.is_empty() {
                doc_args.push(OsString::from("--"));
                for path in extra_skip_paths {
                    doc_args.push(OsString::from("--skip"));
                    doc_args.push(OsString::from(path));
                }
                doc_args.extend(parsed.harness_args.iter().cloned());
            }
            Some(doc_args)
        }
        DoctestPlan::RunScopedPackages(pkgs) => {
            let mut doc_args = scope_doc_cargo_args(&parsed.cargo_args, pkgs, packages_by_id);
            doc_args.push(OsString::from("--doc"));
            if !parsed.harness_args.is_empty() {
                doc_args.push(OsString::from("--"));
                doc_args.extend(parsed.harness_args.iter().cloned());
            }
            Some(doc_args)
        }
    }
}

fn split_semver(version: &str) -> (&str, &str, &str, &str) {
    let without_build = version.split('+').next().unwrap_or(version);
    let (core, pre) = match without_build.split_once('-') {
        Some((core, pre)) => (core, pre),
        None => (without_build, ""),
    };
    let mut parts = core.split('.');
    let major = parts.next().unwrap_or("");
    let minor = parts.next().unwrap_or("");
    let patch = parts.next().unwrap_or("");
    (major, minor, patch, pre)
}

fn strip_linked_path_prefix(raw: &str) -> &str {
    for prefix in ["native=", "all=", "dependency=", "crate=", "framework="] {
        if let Some(rest) = raw.strip_prefix(prefix) {
            return rest;
        }
    }
    raw
}

fn dylib_path_env_var() -> &'static str {
    if cfg!(target_os = "macos") {
        "DYLD_FALLBACK_LIBRARY_PATH"
    } else if cfg!(windows) {
        "PATH"
    } else {
        "LD_LIBRARY_PATH"
    }
}

fn build_dylib_search_path(
    base_cmd: &Command,
    executable: &Path,
    linked_paths: &[PathBuf],
    rustc_lib_dirs: &[PathBuf],
) -> Option<(OsString, OsString)> {
    let default_key = dylib_path_env_var();
    let mut paths: Vec<PathBuf> = Vec::new();
    if let Some(deps_dir) = executable.parent() {
        paths.push(deps_dir.to_path_buf());
        if let Some(profile_dir) = deps_dir.parent() {
            paths.push(profile_dir.to_path_buf());
        }
    }
    for path in linked_paths {
        if !paths.contains(path) {
            paths.push(path.clone());
        }
    }
    for lib_dir in rustc_lib_dirs {
        if !paths.contains(lib_dir) {
            paths.push(lib_dir.clone());
        }
    }
    let existing = find_env_entry(base_cmd, default_key);
    let env_key = existing
        .map(|(k, _)| k.to_os_string())
        .unwrap_or_else(|| OsString::from(default_key));
    if let Some(existing_value) = effective_env_value(base_cmd, default_key) {
        for path in std::env::split_paths(&existing_value) {
            if !path.as_os_str().is_empty() && !paths.contains(&path) {
                paths.push(path);
            }
        }
    }
    let joined = std::env::join_paths(paths).ok()?;
    Some((env_key, joined))
}

#[allow(clippy::too_many_arguments)]
fn build_test_binary_command(
    base_cmd: &Command,
    config: &CargoConfig,
    pkg: &MetadataPackage,
    manifest_dir: AbsoluteSystemPathBuf,
    target_directory: &Path,
    bin: &CompiledTestBinary,
    artifacts: &BuildArtifacts,
    all_linked_paths: &[PathBuf],
    rustc_lib_dirs: &[PathBuf],
) -> Command {
    let mut test_cmd = Command::new(&bin.executable);
    test_cmd.current_dir(manifest_dir.clone());
    if base_cmd.is_env_clear() {
        test_cmd.env_clear();
    }
    test_cmd.envs(base_cmd.get_env().iter());
    for (key, entry) in &config.env {
        let existing = find_env_entry(base_cmd, key);
        if entry.force || effective_env_value(base_cmd, key).is_none() {
            let env_key = existing
                .map(|(k, _)| k)
                .unwrap_or_else(|| OsStr::new(key.as_str()));
            test_cmd.env(env_key, &entry.value);
        }
    }
    if base_cmd.will_open_stdin() {
        test_cmd.open_stdin();
    }
    if let Some(group) = base_cmd.serial_group_name() {
        test_cmd.serial_group(group);
    }

    let (major, minor, patch, pre) = split_semver(&pkg.version);
    test_cmd.env("CARGO", base_cmd.program());
    test_cmd.env("CARGO_MANIFEST_DIR", manifest_dir.as_std_path());
    test_cmd.env("CARGO_MANIFEST_PATH", &pkg.manifest_path);
    test_cmd.env("CARGO_PKG_NAME", &pkg.name);
    test_cmd.env("CARGO_PKG_VERSION", &pkg.version);
    test_cmd.env("CARGO_PKG_VERSION_MAJOR", major);
    test_cmd.env("CARGO_PKG_VERSION_MINOR", minor);
    test_cmd.env("CARGO_PKG_VERSION_PATCH", patch);
    test_cmd.env("CARGO_PKG_VERSION_PRE", pre);
    test_cmd.env("CARGO_PKG_AUTHORS", pkg.authors.join(":"));
    test_cmd.env(
        "CARGO_PKG_DESCRIPTION",
        pkg.description.as_deref().unwrap_or_default(),
    );
    test_cmd.env(
        "CARGO_PKG_HOMEPAGE",
        pkg.homepage.as_deref().unwrap_or_default(),
    );
    test_cmd.env(
        "CARGO_PKG_LICENSE",
        pkg.license.as_deref().unwrap_or_default(),
    );
    test_cmd.env(
        "CARGO_PKG_LICENSE_FILE",
        pkg.license_file.as_deref().unwrap_or_default(),
    );
    test_cmd.env(
        "CARGO_PKG_README",
        pkg.readme.as_deref().unwrap_or_default(),
    );
    test_cmd.env(
        "CARGO_PKG_REPOSITORY",
        pkg.repository.as_deref().unwrap_or_default(),
    );
    test_cmd.env(
        "CARGO_PKG_RUST_VERSION",
        pkg.rust_version.as_deref().unwrap_or_default(),
    );

    if let Some(script) = artifacts.build_scripts.get(&bin.package_id) {
        if let Some(out_dir) = &script.out_dir {
            test_cmd.env("OUT_DIR", out_dir);
        }
        for (key, value) in &script.env {
            test_cmd.env(key, value);
        }
    }

    if bin
        .target_kinds
        .iter()
        .any(|kind| matches!(kind.as_str(), "test" | "bench" | "example"))
    {
        if bin.target_kinds.iter().any(|kind| kind == "test") {
            let tmpdir = target_directory.join("tmp");
            let _ = std::fs::create_dir_all(&tmpdir);
            test_cmd.env("CARGO_TARGET_TMPDIR", tmpdir);
        }
        if let Some(bins) = artifacts.bin_executables.get(&bin.package_id) {
            for (bin_name, exe_path) in bins {
                test_cmd.env(format!("CARGO_BIN_EXE_{bin_name}"), exe_path);
            }
        }
    }

    if let Some((dylib_key, dylib_path)) =
        build_dylib_search_path(&test_cmd, &bin.executable, all_linked_paths, rustc_lib_dirs)
    {
        test_cmd.env(dylib_key, dylib_path);
    }

    test_cmd
}

/// Plans standard libtest arguments combining `harness_args` (configured
/// substring skips + user pass-through args) with `skip_exact`.
///
/// Because libtest's `--exact` applies globally to every positional filter and
/// every `--skip`, this function only adds `--exact --skip=<id>` when every
/// argument in `harness_args` is a known libtest flag or `--skip` pattern, and
/// expands any `--skip <pattern>` substrings against the binary's actual
/// `--list --format=terse` output. When `harness_args` contains a positional
/// filter, `--exact`, `--list`, an unrecognized flag, or when listing fails,
/// `harness_args` is returned untouched.
fn plan_libtest_args(
    harness_args: &[OsString],
    skip_exact: &BTreeSet<String>,
    list_tests: impl FnOnce() -> Option<BTreeSet<String>>,
) -> Vec<OsString> {
    if skip_exact.is_empty() {
        return harness_args.to_vec();
    }

    let mut passthrough_flags: Vec<OsString> = Vec::new();
    let mut skip_patterns: Vec<String> = Vec::new();

    let mut idx = 0;
    while idx < harness_args.len() {
        let Some(arg) = harness_args[idx].to_str() else {
            return harness_args.to_vec();
        };
        match arg {
            "--nocapture" | "--ignored" | "--include-ignored" | "--show-output" | "--quiet"
            | "-q" | "--report-time" | "--ensure-time" | "--shuffle" => {
                passthrough_flags.push(harness_args[idx].clone());
                idx += 1;
            }
            "--test-threads" | "--color" | "--format" | "--logfile" | "--shuffle-seed" => {
                let Some(val) = harness_args.get(idx + 1) else {
                    return harness_args.to_vec();
                };
                passthrough_flags.push(harness_args[idx].clone());
                passthrough_flags.push(val.clone());
                idx += 2;
            }
            _ if arg.starts_with("--test-threads=")
                || arg.starts_with("--color=")
                || arg.starts_with("--format=")
                || arg.starts_with("--logfile=")
                || arg.starts_with("--shuffle-seed=")
                || arg.starts_with("--report-time=") =>
            {
                passthrough_flags.push(harness_args[idx].clone());
                idx += 1;
            }
            "--skip" => {
                let Some(pat) = harness_args.get(idx + 1).and_then(|v| v.to_str()) else {
                    return harness_args.to_vec();
                };
                skip_patterns.push(pat.to_owned());
                idx += 2;
            }
            _ if arg.starts_with("--skip=") => {
                skip_patterns.push(arg["--skip=".len()..].to_owned());
                idx += 1;
            }
            _ => {
                // Positional filter, `--exact`, `--list`, or unknown flag:
                // keep `harness_args` untouched so `--exact` never alters its
                // semantics.
                return harness_args.to_vec();
            }
        }
    }

    let Some(listed) = list_tests() else {
        return harness_args.to_vec();
    };

    let mut effective_skips: BTreeSet<String> = skip_exact
        .iter()
        .filter(|name| listed.contains(*name))
        .cloned()
        .collect();
    if effective_skips.is_empty() {
        return harness_args.to_vec();
    }
    for pattern in &skip_patterns {
        for name in &listed {
            if name.contains(pattern.as_str()) {
                effective_skips.insert(name.clone());
            }
        }
    }

    let mut args = passthrough_flags;
    args.push(OsString::from("--exact"));
    for name in effective_skips {
        args.push(OsString::from(format!("--skip={name}")));
    }
    args
}

async fn list_binary_tests_async(
    template: &Command,
    manager: &ProcessManager,
    managed_environment: Option<&Arc<dyn crate::ManagedEnvironment>>,
    task_id: &TaskId<'static>,
    task_id_for_display: &str,
) -> Result<ProbeResult<Option<BTreeSet<String>>>, InternalError> {
    let mut cmd = clone_probe_command(template.program(), template.get_cwd().cloned(), template);
    cmd.args(["--list", "--format=terse"]);
    let stdout = match run_probe_stdout(
        cmd,
        manager,
        managed_environment,
        task_id,
        task_id_for_display,
    )
    .await?
    {
        ProbeResult::Value(Some(stdout)) => stdout,
        ProbeResult::Value(None) => return Ok(ProbeResult::Value(None)),
        ProbeResult::Canceled(reason) => return Ok(ProbeResult::Canceled(reason)),
    };
    let Ok(stdout) = String::from_utf8(stdout) else {
        return Ok(ProbeResult::Value(None));
    };
    Ok(ProbeResult::Value(Some(parse_terse_test_list(&stdout))))
}

fn parse_terse_test_list(stdout: &str) -> BTreeSet<String> {
    stdout
        .lines()
        .filter_map(|line| line.strip_suffix(": test"))
        .map(str::to_owned)
        .collect()
}

fn format_running_banner(
    bin: &CompiledTestBinary,
    cwd: &AbsoluteSystemPathBuf,
    target_dir: &Path,
) -> String {
    let rel_src = bin
        .src_path
        .strip_prefix(cwd.as_std_path())
        .unwrap_or(&bin.src_path);
    let rel_exe = bin
        .executable
        .strip_prefix(cwd.as_std_path())
        .or_else(|_| bin.executable.strip_prefix(target_dir))
        .unwrap_or(&bin.executable);
    let prefix =
        if is_library_kind(&bin.target_kinds) || bin.target_kinds.iter().any(|k| k == "bin") {
            "unittests "
        } else {
            ""
        };
    format!(
        "     Running {prefix}{} ({})",
        rel_src.display(),
        rel_exe.display()
    )
}

fn normalize_path(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    fn os_vec(items: &[&str]) -> Vec<OsString> {
        items.iter().map(OsString::from).collect()
    }

    fn set(items: &[&str]) -> BTreeSet<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn parses_supported_workspace_test_commands() {
        let cwd =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { "C:\\repo" } else { "/repo" }).unwrap();
        let mut cmd = Command::new("/usr/bin/cargo");
        cmd.current_dir(cwd.clone());
        cmd.args([
            "test",
            "--workspace",
            "--locked",
            "--no-fail-fast",
            "--",
            "--skip",
            "slow",
            "--nocapture",
        ]);
        let parsed = parse_cargo_workspace_test_command(&cmd).expect("supported");
        assert_eq!(
            parsed.cargo_args,
            os_vec(&["test", "--workspace", "--locked", "--no-fail-fast"])
        );
        assert_eq!(
            parsed.harness_args,
            os_vec(&["--skip", "slow", "--nocapture"])
        );
        assert!(parsed.no_fail_fast);
    }

    #[test]
    fn rejects_unsupported_command_shapes() {
        let cwd =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { "C:\\repo" } else { "/repo" }).unwrap();
        for (prog, args) in [
            ("rustc", &["test", "--workspace"][..]),
            ("cargo", &["build", "--workspace"][..]),
            ("cargo", &["test", "--package", "foo"][..]),
            ("cargo", &["test", "--workspace", "--doc"][..]),
            ("cargo", &["test", "--workspace", "--examples"][..]),
            ("cargo", &["test", "--workspace", "--no-run"][..]),
            (
                "cargo",
                &["test", "--workspace", "--message-format=short"][..],
            ),
            ("cargo", &["test", "--workspace", "-p", "foo"][..]),
            (
                "cargo",
                &["test", "--workspace", "--target", "wasm32-unknown-unknown"][..],
            ),
            (
                "cargo",
                &["test", "--workspace", "--target=wasm32-unknown-unknown"][..],
            ),
            ("cargo", &["test", "--workspace", "--bin", "cli"][..]),
            ("cargo", &["test", "--workspace", "--example", "demo"][..]),
            ("cargo", &["test", "--workspace", "--bench", "perf"][..]),
            ("cargo", &["test", "--workspace", "--help"][..]),
            ("cargo", &["test", "--workspace", "positional_filter"][..]),
        ] {
            let mut cmd = Command::new(prog);
            cmd.current_dir(cwd.clone());
            cmd.args(args);
            assert!(
                parse_cargo_workspace_test_command(&cmd).is_none(),
                "expected {prog} {args:?} to be rejected"
            );
        }

        let mut runner_cmd = Command::new("cargo");
        runner_cmd.current_dir(cwd);
        runner_cmd.env(
            "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER",
            "custom-runner",
        );
        runner_cmd.args(["test", "--workspace", "--locked"]);
        assert!(
            parse_cargo_workspace_test_command(&runner_cmd).is_none(),
            "expected CARGO_TARGET_*_RUNNER override to keep original command"
        );
    }

    #[test]
    fn plans_libtest_args_expanding_configured_substring_skips() {
        let listed = set(&["unit_a", "unit_b", "my_slow_case", "other_slow_case"]);
        let args = plan_libtest_args(
            &os_vec(&["--skip", "slow", "--nocapture"]),
            &set(&["unit_a", "nonexistent_in_this_binary"]),
            || Some(listed),
        );
        assert_eq!(
            args,
            os_vec(&[
                "--nocapture",
                "--exact",
                "--skip=my_slow_case",
                "--skip=other_slow_case",
                "--skip=unit_a",
            ])
        );
    }

    #[test]
    fn preserves_user_positional_filters_without_injecting_exact() {
        let original = os_vec(&["my_substr", "--nocapture"]);
        let args = plan_libtest_args(&original, &set(&["unit_a"]), || {
            panic!("should not invoke --list when positional filter is present")
        });
        assert_eq!(args, original);
    }

    #[test]
    fn keeps_original_harness_args_when_no_skip_exact_matches_binary() {
        let original = os_vec(&["--skip", "slow", "--nocapture"]);
        let listed = set(&["other_slow_case", "integ_ok"]);
        let args = plan_libtest_args(&original, &set(&["unit_in_other_binary"]), || Some(listed));
        assert_eq!(args, original);
    }

    #[test]
    fn reads_harness_false_from_cargo_manifest_and_fails_safe_on_invalid_toml() {
        let mut pkg = MetadataPackage {
            id: "pkg-b".to_owned(),
            name: "b".to_owned(),
            version: "0.1.0".to_owned(),
            authors: vec![],
            manifest_path: PathBuf::from("/repo/b/Cargo.toml"),
            description: None,
            homepage: None,
            license: None,
            license_file: None,
            readme: None,
            repository: None,
            rust_version: None,
            targets: vec![
                MetadataTarget {
                    name: "b".to_owned(),
                    kind: vec!["lib".to_owned()],
                    src_path: PathBuf::from("/repo/b/src/lib.rs"),
                    harness: true,
                    doctest: true,
                },
                MetadataTarget {
                    name: "smoke".to_owned(),
                    kind: vec!["test".to_owned()],
                    src_path: PathBuf::from("/repo/b/tests/smoke.rs"),
                    harness: true,
                    doctest: false,
                },
                MetadataTarget {
                    name: "custom".to_owned(),
                    kind: vec!["test".to_owned()],
                    src_path: PathBuf::from("/repo/b/tests/custom.rs"),
                    harness: true,
                    doctest: false,
                },
                MetadataTarget {
                    name: "by_path".to_owned(),
                    kind: vec!["test".to_owned()],
                    src_path: PathBuf::from("/repo/b/tests/by_path.rs"),
                    harness: true,
                    doctest: false,
                },
            ],
        };

        apply_manifest_harness(
            &mut pkg,
            r#"
[package]
name = "b"
version = "0.1.0"

[lib]
harness = false

[[test]]
name = "custom"
harness = false

[[test]]
path = "tests/by_path.rs"
harness = false
"#,
        );
        assert!(!pkg.targets[0].harness, "[lib] harness = false");
        assert!(pkg.targets[1].harness, "auto-discovered test defaults true");
        assert!(!pkg.targets[2].harness, "named [[test]] harness = false");
        assert!(
            !pkg.targets[3].harness,
            "path-matched [[test]] harness = false"
        );

        // Malformed TOML fails safe to harness = false for every target.
        apply_manifest_harness(&mut pkg, "not valid = [toml");
        assert!(pkg.targets.iter().all(|t| !t.harness));
    }

    #[test]
    fn falls_back_to_original_harness_args_when_list_fails() {
        let original = os_vec(&["--skip", "slow"]);
        let args = plan_libtest_args(&original, &set(&["unit_a"]), || None);
        assert_eq!(args, original);
    }

    #[test]
    fn parses_build_messages_and_filters_mixed_lib_and_integration() {
        let json = concat!(
            r#"{"reason":"build-script-executed","package_id":"pkg-a","env":[["GENERATED","42"]],"out_dir":"/target/out/a","linked_paths":["native=/native/lib"]}"#,
            "\n",
            r#"{"reason":"compiler-artifact","package_id":"pkg-a","target":{"name":"cli","kind":["bin"],"src_path":"/repo/a/src/main.rs"},"profile":{"test":false},"executable":"/target/debug/cli"}"#,
            "\n",
            r#"{"reason":"compiler-artifact","package_id":"pkg-a","target":{"name":"a","kind":["lib"],"src_path":"/repo/a/src/lib.rs"},"profile":{"test":true},"executable":"/target/debug/deps/a-1"}"#,
            "\n",
            r#"{"reason":"compiler-artifact","package_id":"pkg-a","target":{"name":"integ","kind":["test"],"src_path":"/repo/a/tests/integ.rs"},"profile":{"test":true},"executable":"/target/debug/deps/integ-1"}"#,
            "\n",
            r#"{"reason":"compiler-artifact","package_id":"pkg-b","target":{"name":"b","kind":["lib"],"src_path":"/repo/b/src/lib.rs"},"profile":{"test":true},"executable":"/target/debug/deps/b-1"}"#,
            "\n",
            r#"{"reason":"compiler-artifact","package_id":"pkg-b","target":{"name":"smoke","kind":["test"],"src_path":"/repo/b/tests/smoke.rs"},"profile":{"test":true},"executable":"/target/debug/deps/smoke-1"}"#,
            "\n",
            r#"{"reason":"compiler-artifact","package_id":"pkg-b","target":{"name":"custom","kind":["test"],"src_path":"/repo/b/tests/custom.rs"},"profile":{"test":true},"executable":"/target/debug/deps/custom-1"}"#,
            "\n",
            r#"{"reason":"compiler-artifact","package_id":"pkg-c","target":{"name":"c","kind":["lib"],"src_path":"/repo/c/src/lib.rs"},"profile":{"test":true},"executable":"/target/debug/deps/c-1"}"#,
            "\n",
            r#"{"reason":"build-finished","success":true}"#,
            "\n",
        );

        let packages = HashMap::from([
            (
                "pkg-a".to_owned(),
                MetadataPackage {
                    id: "pkg-a".to_owned(),
                    name: "a".to_owned(),
                    version: "1.2.3-rc.1+build.9".to_owned(),
                    authors: vec!["Alice".to_owned()],
                    manifest_path: PathBuf::from("/repo/a/Cargo.toml"),
                    description: None,
                    homepage: None,
                    license: None,
                    license_file: None,
                    readme: None,
                    repository: None,
                    rust_version: None,
                    targets: vec![MetadataTarget {
                        name: "a".to_owned(),
                        kind: vec!["lib".to_owned()],
                        src_path: PathBuf::from("/repo/a/src/lib.rs"),
                        harness: true,
                        doctest: true,
                    }],
                },
            ),
            (
                "pkg-b".to_owned(),
                MetadataPackage {
                    id: "pkg-b".to_owned(),
                    name: "b".to_owned(),
                    version: "0.1.0".to_owned(),
                    authors: vec![],
                    manifest_path: PathBuf::from("/repo/b/Cargo.toml"),
                    description: None,
                    homepage: None,
                    license: None,
                    license_file: None,
                    readme: None,
                    repository: None,
                    rust_version: None,
                    targets: vec![
                        MetadataTarget {
                            name: "smoke".to_owned(),
                            kind: vec!["test".to_owned()],
                            src_path: PathBuf::from("/repo/b/tests/smoke.rs"),
                            harness: true,
                            doctest: false,
                        },
                        MetadataTarget {
                            name: "custom".to_owned(),
                            kind: vec!["test".to_owned()],
                            src_path: PathBuf::from("/repo/b/tests/custom.rs"),
                            harness: false,
                            doctest: false,
                        },
                    ],
                },
            ),
            (
                "pkg-c".to_owned(),
                MetadataPackage {
                    id: "pkg-c".to_owned(),
                    name: "c".to_owned(),
                    version: "0.1.0".to_owned(),
                    authors: vec![],
                    manifest_path: PathBuf::from("/repo/c/Cargo.toml"),
                    description: None,
                    homepage: None,
                    license: None,
                    license_file: None,
                    readme: None,
                    repository: None,
                    rust_version: None,
                    targets: vec![],
                },
            ),
        ]);

        let artifacts = parse_build_messages(json.as_bytes(), &packages);
        assert!(artifacts.build_finished_ok);
        assert_eq!(artifacts.bin_executables["pkg-a"].len(), 1);
        assert_eq!(
            artifacts.build_scripts["pkg-a"].env,
            vec![("GENERATED".to_owned(), "42".to_owned())]
        );
        assert_eq!(
            strip_linked_path_prefix(&artifacts.build_scripts["pkg-a"].linked_paths[0]),
            "/native/lib"
        );

        let custom = artifacts
            .test_binaries
            .iter()
            .find(|b| b.target_name == "custom")
            .unwrap();
        assert!(!custom.harness);

        let filter = CargoTestExecutionFilter {
            packages: BTreeMap::from([
                (
                    "a".to_owned(),
                    CargoTestPackageSelection::Library { doctests: false },
                ),
                (
                    "b".to_owned(),
                    CargoTestPackageSelection::Integration(set(&["smoke", "custom"])),
                ),
            ]),
            skip_exact: BTreeSet::new(),
            total_crates: 3,
            full_workspace_build: true,
        };
        let retained: Vec<&str> = artifacts
            .test_binaries
            .iter()
            .filter(|b| selects_binary(&filter, b))
            .map(|b| b.target_name.as_str())
            .collect();
        assert_eq!(retained, vec!["a", "smoke", "custom"]);

        let ids_by_name = HashMap::from([
            ("a".to_owned(), vec!["pkg-a".to_owned()]),
            ("b".to_owned(), vec!["pkg-b".to_owned()]),
            ("c".to_owned(), vec!["pkg-c".to_owned()]),
        ]);
        assert!(
            selected_doctest_packages(
                &filter,
                &os_vec(&["test", "--workspace"]),
                &ids_by_name,
                &packages
            )
            .is_empty()
        );

        let mut filter_with_doc = filter.clone();
        filter_with_doc.packages.insert(
            "a".to_owned(),
            CargoTestPackageSelection::Library { doctests: true },
        );
        assert_eq!(
            selected_doctest_packages(
                &filter_with_doc,
                &os_vec(&["test", "--workspace"]),
                &ids_by_name,
                &packages
            ),
            set(&["a"])
        );
        assert_eq!(split_semver("1.2.3-rc.1+build.9"), ("1", "2", "3", "rc.1"));
    }

    fn write_file(root: &Path, rel: &str, content: &str) {
        let path = root.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, content).unwrap();
    }

    fn cargo_cmd(root: &Path, args: &[&str]) -> Command {
        let cwd = AbsoluteSystemPathBuf::try_from(root).unwrap();
        let mut cmd = Command::new("cargo");
        cmd.current_dir(cwd);
        cmd.args(args);
        cmd
    }

    async fn run_filtered_cmd(
        cmd: Command,
        filter: &CargoTestExecutionFilter,
    ) -> (Option<StepOutcome>, String) {
        let manager = ProcessManager::new(false, false);
        let task_id = TaskId::new("workspace", "test").into_owned();
        let mut output = Vec::new();
        let outcome = match prepare_filtered_execution(
            &cmd,
            filter,
            &manager,
            None,
            &task_id,
            "workspace#test",
        )
        .await
        .expect("prepare must not return internal error")
        {
            PrepareOutcome::Ready(prepared) => Some(
                execute_filtered(
                    *prepared,
                    &cmd,
                    filter,
                    &manager,
                    None,
                    &task_id,
                    "workspace#test",
                    false,
                    None,
                    &mut output,
                )
                .await
                .expect("executor must not return internal error"),
            ),
            PrepareOutcome::Fallback(_) => None,
            PrepareOutcome::Canceled(reason) => Some(StepOutcome::Canceled(reason)),
        };
        let _ = manager.stop().await;
        (outcome, String::from_utf8_lossy(&output).into_owned())
    }

    async fn run_filtered(
        root: &Path,
        args: &[&str],
        filter: &CargoTestExecutionFilter,
    ) -> (Option<StepOutcome>, String) {
        run_filtered_cmd(cargo_cmd(root, args), filter).await
    }

    #[tokio::test]
    async fn separated_execution_preserves_runtime_contract_and_filters_mixed_targets() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();

        write_file(
            root,
            "Cargo.toml",
            "[workspace]\nmembers = [\"crates/alpha\", \"crates/beta\", \
             \"crates/gamma\"]\nresolver = \"2\"\n",
        );

        write_file(
            root,
            "crates/alpha/Cargo.toml",
            "[package]\nname = \"alpha\"\nversion = \"1.2.3\"\nedition = \"2021\"\n",
        );
        write_file(
            root,
            "crates/alpha/build.rs",
            "fn main() {\n    println!(\"cargo::rustc-env=ALPHA_BUILD_VAL=from_script\");\n}\n",
        );
        write_file(root, "crates/alpha/fixtures/hello.txt", "fixture-ok");
        write_file(
            root,
            "crates/alpha/src/lib.rs",
            r#"/// ```
/// std::fs::write(
///     std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("doctest.ran"),
///     "ran",
/// ).unwrap();
/// ```
pub fn greet() -> &'static str {
    "hi"
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    #[test]
    fn checks_cwd_and_runtime_env() {
        let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
        assert_eq!(
            std::fs::canonicalize(std::env::current_dir().unwrap()).unwrap(),
            std::fs::canonicalize(&manifest_dir).unwrap()
        );
        assert_eq!(
            std::fs::read_to_string("fixtures/hello.txt").unwrap(),
            "fixture-ok"
        );
        assert_eq!(std::env::var("ALPHA_BUILD_VAL").unwrap(), "from_script");
        assert!(Path::new(&std::env::var("OUT_DIR").unwrap()).is_dir());
        assert_eq!(std::env::var("CARGO_PKG_NAME").unwrap(), "alpha");
        assert_eq!(std::env::var("CARGO_PKG_VERSION").unwrap(), "1.2.3");
        println!("ALPHA_OUTPUT_MARKER");
    }

    #[test]
    fn skip_by_exact_id() {
        panic!("exact-skipped test must not run");
    }

    #[test]
    fn slow_configured_skip() {
        panic!("configured substring-skipped test must not run");
    }

    #[test]
    #[ignore]
    fn ignored_case() {
        std::fs::write("ignored.ran", "ran").unwrap();
    }
}
"#,
        );
        write_file(
            root,
            "crates/alpha/tests/alpha_integ.rs",
            "#[test]\nfn alpha_integ_must_not_run() {\n    panic!(\"alpha_integ must not execute \
             when alpha selects Library\");\n}\n",
        );
        write_file(
            root,
            "crates/alpha/examples/demo.rs",
            "fn main() {\n    panic!(\"regular example must compile under --no-run without \
             executing\");\n}\n",
        );

        write_file(
            root,
            "crates/beta/Cargo.toml",
            r#"[package]
name = "beta"
version = "0.1.0"
edition = "2021"

[[bin]]
name = "tool"
path = "src/main.rs"

[[test]]
name = "custom_harness"
harness = false
"#,
        );
        write_file(
            root,
            "crates/beta/src/main.rs",
            "fn main() { println!(\"tool-ok\"); }\n",
        );
        write_file(
            root,
            "crates/beta/src/lib.rs",
            "#[test]\nfn beta_lib_must_not_run() {\n    panic!(\"beta lib must not execute when \
             beta selects Integration\");\n}\n",
        );
        write_file(
            root,
            "crates/beta/tests/beta_keep.rs",
            r#"#[test]
fn checks_bin_exe_and_tmpdir() {
    let bin = std::env::var("CARGO_BIN_EXE_tool").expect("CARGO_BIN_EXE_tool must be set");
    assert!(std::path::Path::new(&bin).is_file());
    let tmp = std::env::var("CARGO_TARGET_TMPDIR").expect("CARGO_TARGET_TMPDIR must be set");
    assert!(std::path::Path::new(&tmp).is_dir());
    std::fs::write("beta_keep.ran", "ran").unwrap();
}
"#,
        );
        write_file(
            root,
            "crates/beta/tests/beta_skip.rs",
            "#[test]\nfn beta_skip_must_not_run() {\n    panic!(\"unselected integration target \
             must not execute\");\n}\n",
        );
        write_file(
            root,
            "crates/beta/tests/custom_harness.rs",
            r#"fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    assert!(
        !args.iter().any(|arg| arg == "--exact" || arg == "--list"),
        "custom harness received unexpected libtest flag: {args:?}"
    );
    std::fs::write("custom_harness.ran", "ran").unwrap();
}
"#,
        );

        write_file(
            root,
            "crates/gamma/Cargo.toml",
            "[package]\nname = \"gamma\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        write_file(
            root,
            "crates/gamma/src/lib.rs",
            "#[test]\nfn gamma_must_not_run() {\n    panic!(\"unselected crate gamma must not \
             execute\");\n}\n",
        );

        let lock = std::process::Command::new("cargo")
            .args(["generate-lockfile", "--offline"])
            .current_dir(root)
            .output()
            .unwrap();
        assert!(lock.status.success(), "lockfile generation failed");

        // 1. Mixed lib (doctests=false) + integration (beta_keep + custom_harness) +
        //    configured substring skip (`--skip slow`) + exact skip + `--nocapture`.
        let mixed_filter = CargoTestExecutionFilter {
            packages: BTreeMap::from([
                (
                    "alpha".to_owned(),
                    CargoTestPackageSelection::Library { doctests: false },
                ),
                (
                    "beta".to_owned(),
                    CargoTestPackageSelection::Integration(set(&["beta_keep", "custom_harness"])),
                ),
            ]),
            skip_exact: set(&["tests::skip_by_exact_id"]),
            total_crates: 3,
            full_workspace_build: true,
        };
        let (outcome, log) = run_filtered(
            root,
            &[
                "test",
                "--workspace",
                "--locked",
                "--offline",
                "--",
                "--skip",
                "slow",
                "--nocapture",
            ],
            &mixed_filter,
        )
        .await;
        assert!(
            matches!(outcome, Some(StepOutcome::Success)),
            "mixed lib+integration run should pass:\n{log}"
        );
        assert!(
            log.contains("ALPHA_OUTPUT_MARKER"),
            "user --nocapture output should stream:\n{log}"
        );
        assert!(
            log.contains("turbo: cargo test filter ran 3/"),
            "diagnostic summary should report binary counts and separate build/test timing:\n{log}"
        );
        assert!(log.contains("doctests: skipped"));
        assert!(log.contains("[build: ") && log.contains(", test: "));
        assert!(root.join("crates/beta/beta_keep.ran").exists());
        assert!(root.join("crates/beta/custom_harness.ran").exists());
        assert!(
            !root.join("crates/alpha/doctest.ran").exists(),
            "doctests must not run when doctests=false"
        );
        assert!(
            !root.join("crates/alpha/ignored.ran").exists(),
            "#[ignore] test must not run without --ignored"
        );

        // 2. Ignored test runs when user passes `-- --ignored`.
        let alpha_only = CargoTestExecutionFilter {
            packages: BTreeMap::from([(
                "alpha".to_owned(),
                CargoTestPackageSelection::Library { doctests: false },
            )]),
            skip_exact: BTreeSet::new(),
            total_crates: 3,
            full_workspace_build: true,
        };
        let (outcome, log) = run_filtered(
            root,
            &[
                "test",
                "--workspace",
                "--locked",
                "--offline",
                "--",
                "--ignored",
            ],
            &alpha_only,
        )
        .await;
        assert!(
            matches!(outcome, Some(StepOutcome::Success)),
            "--ignored run should pass:\n{log}"
        );
        assert!(
            root.join("crates/alpha/ignored.ran").exists(),
            "#[ignore] test must execute when --ignored is passed"
        );

        // 3. Separate doctest phase runs when doctests=true.
        let alpha_with_doc = CargoTestExecutionFilter {
            packages: BTreeMap::from([(
                "alpha".to_owned(),
                CargoTestPackageSelection::Library { doctests: true },
            )]),
            skip_exact: set(&["tests::skip_by_exact_id"]),
            total_crates: 3,
            full_workspace_build: true,
        };
        let (outcome, log) = run_filtered(
            root,
            &[
                "test",
                "--workspace",
                "--locked",
                "--offline",
                "--",
                "--skip",
                "slow",
            ],
            &alpha_with_doc,
        )
        .await;
        assert!(
            matches!(outcome, Some(StepOutcome::Success)),
            "doctests=true run should pass:\n{log}"
        );
        assert!(
            log.contains("doctests: ran"),
            "summary should report doctests ran:\n{log}"
        );
        assert!(
            root.join("crates/alpha/doctest.ran").exists(),
            "doctest must execute when doctests=true"
        );

        // 4. Test failure propagation (and --no-fail-fast continues remaining
        //    binaries).
        let fail_filter = CargoTestExecutionFilter {
            packages: BTreeMap::from([
                ("gamma".to_owned(), CargoTestPackageSelection::All),
                (
                    "beta".to_owned(),
                    CargoTestPackageSelection::Integration(set(&["beta_keep"])),
                ),
            ]),
            skip_exact: BTreeSet::new(),
            total_crates: 3,
            full_workspace_build: true,
        };
        let _ = std::fs::remove_file(root.join("crates/beta/beta_keep.ran"));
        let (outcome, log) = run_filtered(
            root,
            &[
                "test",
                "--workspace",
                "--locked",
                "--offline",
                "--no-fail-fast",
            ],
            &fail_filter,
        )
        .await;
        assert!(
            matches!(
                outcome,
                Some(StepOutcome::Failed {
                    exit: ChildExit::Finished(Some(code)),
                    ..
                }) if code != 0
            ),
            "failing test binary must propagate non-zero exit code:\n{log}"
        );
        assert!(
            log.contains("gamma_must_not_run"),
            "failure diagnostics should include failing test name:\n{log}"
        );
        assert!(
            root.join("crates/beta/beta_keep.ran").exists(),
            "--no-fail-fast should still run remaining retained binaries"
        );

        // 5. Build failure propagation: broken example fails --no-run before executing
        //    any test binary.
        write_file(
            root,
            "crates/alpha/examples/demo.rs",
            "fn main() { let _: u32 = \"not_a_number\"; }\n",
        );
        let _ = std::fs::remove_file(root.join("crates/beta/beta_keep.ran"));
        let (outcome, log) = run_filtered(
            root,
            &["test", "--workspace", "--locked", "--offline"],
            &CargoTestExecutionFilter {
                packages: BTreeMap::from([(
                    "beta".to_owned(),
                    CargoTestPackageSelection::Integration(set(&["beta_keep"])),
                )]),
                skip_exact: BTreeSet::new(),
                total_crates: 3,
                full_workspace_build: true,
            },
        )
        .await;
        assert!(
            matches!(
                outcome,
                Some(StepOutcome::Failed {
                    exit: ChildExit::Finished(Some(code)),
                    ..
                }) if code != 0
            ),
            "compile failure in example must propagate non-zero exit code:\n{log}"
        );
        assert!(
            !root.join("crates/beta/beta_keep.ran").exists(),
            "no test binary may execute when --no-run build fails"
        );
        assert!(
            log.contains("mismatched types"),
            "compiler diagnostics must stream on build failure:\n{log}"
        );

        // 6. Unsupported configuration returns Ok(None) so caller keeps original
        //    command.
        let (outcome, _log) =
            run_filtered(root, &["test", "--workspace", "--doc"], &alpha_only).await;
        assert!(
            outcome.is_none(),
            "unsupported command shape must return None to keep original command"
        );
    }

    #[test]
    fn parses_explicit_target_selectors_and_rejects_cli_config() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();

        for args in [
            &["test", "--workspace", "--lib"][..],
            &["test", "--workspace", "--tests"][..],
            &["test", "--workspace", "--test", "smoke"][..],
            &["test", "--workspace", "--test=smoke"][..],
        ] {
            let mut cmd = Command::new("cargo");
            cmd.current_dir(cwd.clone());
            cmd.args(args);
            let parsed = parse_cargo_workspace_test_command(&cmd)
                .unwrap_or_else(|| panic!("expected {args:?} to be parsed"));
            assert!(
                parsed.has_target_selector,
                "expected has_target_selector for {args:?}"
            );
        }

        for args in [
            &["test", "--workspace", "--config", "env.FOO=\"bar\""][..],
            &[
                "test",
                "--workspace",
                "--config=target.x86_64-unknown-linux-gnu.runner=\"./r\"",
            ][..],
            &["test", "--workspace", "--test", "--locked"][..],
        ] {
            let mut cmd = Command::new("cargo");
            cmd.current_dir(cwd.clone());
            cmd.args(args);
            assert!(
                parse_cargo_workspace_test_command(&cmd).is_none(),
                "expected {args:?} to fall back to original cargo command"
            );
        }
    }

    #[test]
    fn parse_rustc_lib_dirs_and_dylib_search_path_include_target_libdir() {
        let parsed = parse_rustc_lib_dirs("/sysroot/lib/rustlib/x86_64/lib\n/sysroot\n");
        assert_eq!(
            parsed,
            vec![
                PathBuf::from("/sysroot/lib/rustlib/x86_64/lib"),
                PathBuf::from("/sysroot/lib"),
            ]
        );

        let tmp = tempfile::tempdir().unwrap();
        let cwd = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
        let mut cmd = Command::new("cargo");
        cmd.current_dir(cwd);
        cmd.env_clear();
        cmd.env(dylib_path_env_var(), "/from/config/lib");

        let exe = PathBuf::from("/target/debug/deps/app-123");
        let (_, joined) =
            build_dylib_search_path(&cmd, &exe, &[PathBuf::from("/native/lib")], &parsed).unwrap();
        let entries: Vec<PathBuf> = std::env::split_paths(&joined).collect();
        assert_eq!(
            entries,
            vec![
                PathBuf::from("/target/debug/deps"),
                PathBuf::from("/target/debug"),
                PathBuf::from("/native/lib"),
                PathBuf::from("/sysroot/lib/rustlib/x86_64/lib"),
                PathBuf::from("/sysroot/lib"),
                PathBuf::from("/from/config/lib"),
            ]
        );
    }

    #[tokio::test]
    async fn doctest_scoping_skips_unselected_and_non_doctest_packages_preserving_features() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();

        write_file(
            root,
            "Cargo.toml",
            "[workspace]\nmembers = [\"crates/common\", \"crates/provider\", \"crates/client\", \
             \"crates/lib_only\", \"crates/integ_only\"]\nresolver = \"2\"\n",
        );

        write_file(
            root,
            "crates/common/Cargo.toml",
            "[package]\nname = \"common\"\nversion = \"0.1.0\"\nedition = \
             \"2021\"\n\n[features]\nextra = []\n",
        );
        write_file(
            root,
            "crates/common/src/lib.rs",
            "pub fn has_extra() -> bool { cfg!(feature = \"extra\") }\n",
        );

        write_file(
            root,
            "crates/provider/Cargo.toml",
            "[package]\nname = \"provider\"\nversion = \"0.1.0\"\nedition = \
             \"2021\"\n\n[dev-dependencies]\ncommon = { path = \"../common\", features = \
             [\"extra\"] }\n",
        );
        write_file(
            root,
            "crates/provider/src/lib.rs",
            "/// ```\n/// panic!(\"unselected provider doctest must not run\");\n/// ```\npub fn \
             provider_fn() {}\n",
        );

        write_file(
            root,
            "crates/client/Cargo.toml",
            "[package]\nname = \"client\"\nversion = \"0.1.0\"\nedition = \
             \"2021\"\n\n[dependencies]\ncommon = { path = \"../common\" }\n",
        );
        write_file(
            root,
            "crates/client/src/lib.rs",
            r#"/// ```
/// assert!(client::extra_enabled(), "workspace feature unification must be preserved in doctests");
/// std::fs::write(
///     std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("client_doctest.ran"),
///     "ran",
/// ).unwrap();
/// ```
pub fn extra_enabled() -> bool {
    common::has_extra()
}
"#,
        );

        write_file(
            root,
            "crates/lib_only/Cargo.toml",
            "[package]\nname = \"lib_only\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        write_file(
            root,
            "crates/lib_only/src/lib.rs",
            "/// ```\n/// panic!(\"lib_only doctest must not run when doctests=false\");\n/// \
             ```\npub fn ok() -> bool { true }\n#[test]\nfn unit_ok() { assert!(ok()); }\n",
        );

        write_file(
            root,
            "crates/integ_only/Cargo.toml",
            "[package]\nname = \"integ_only\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        write_file(
            root,
            "crates/integ_only/src/lib.rs",
            "/// ```\n/// panic!(\"integ_only doctest must not run for Integration \
             selection\");\n/// ```\npub fn ok() -> bool { true }\n",
        );
        write_file(
            root,
            "crates/integ_only/tests/smoke.rs",
            "#[test]\nfn smoke_ok() { assert!(integ_only::ok()); }\n",
        );

        let lock = std::process::Command::new("cargo")
            .args(["generate-lockfile", "--offline"])
            .current_dir(root)
            .output()
            .unwrap();
        assert!(lock.status.success(), "lockfile generation failed");

        let filter = CargoTestExecutionFilter {
            packages: BTreeMap::from([
                ("client".to_owned(), CargoTestPackageSelection::All),
                (
                    "lib_only".to_owned(),
                    CargoTestPackageSelection::Library { doctests: false },
                ),
                (
                    "integ_only".to_owned(),
                    CargoTestPackageSelection::Integration(set(&["smoke"])),
                ),
            ]),
            skip_exact: BTreeSet::new(),
            total_crates: 5,
            full_workspace_build: true,
        };

        let (outcome, log) = run_filtered(
            root,
            &["test", "--workspace", "--locked", "--offline"],
            &filter,
        )
        .await;
        assert!(
            matches!(outcome, Some(StepOutcome::Success)),
            "scoped doctest pass should run only client doctests with workspace features:\n{log}"
        );
        assert!(
            log.contains("doctests: ran"),
            "summary should report doctests ran:\n{log}"
        );
        assert!(
            root.join("crates/client/client_doctest.ran").exists(),
            "selected client doctest must execute"
        );
    }

    #[tokio::test]
    async fn cargo_config_runner_triggers_fallback_and_env_is_restored_with_relative_and_force() {
        let tmp = tempfile::tempdir().unwrap();
        let outer = tmp.path();
        let root = outer.join("ws");
        let inc_dir = outer.join("shared/extra");
        let cargo_home = outer.join("custom_cargo_home");

        write_file(
            &root,
            "Cargo.toml",
            "[workspace]\nmembers = [\"crates/app\"]\nresolver = \"2\"\n",
        );
        write_file(
            &root,
            "crates/app/Cargo.toml",
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        write_file(
            &root,
            "crates/app/src/lib.rs",
            r#"#[test]
fn checks_cargo_config_env() {
    assert_eq!(std::env::var("PLAIN_CFG").unwrap(), "from_ws");
    assert_eq!(std::env::var("FORCE_CFG").unwrap(), "forced_value");
    assert_eq!(std::env::var("NO_FORCE_CFG").unwrap(), "caller_wins");
    assert_eq!(std::env::var("OVERRIDE_CFG").unwrap(), "ws_overrides_home");
    assert_eq!(std::env::var("MERGED_FORCE").unwrap(), env!("MERGED_FORCE"));
    assert_eq!(std::env::var("MERGED_FORCE").unwrap(), "workspace");
    assert_eq!(std::env::var("LEGACY_CFG").unwrap(), env!("LEGACY_CFG"));
    assert_eq!(std::env::var("LEGACY_CFG").unwrap(), "from_legacy_config");

    let ws_root = std::path::PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap())
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf();
    assert_eq!(
        std::path::PathBuf::from(std::env::var("REL_CFG").unwrap()),
        ws_root.join("fixtures")
    );
    let expected_inc = ws_root.parent().unwrap().join("shared/inc_rel");
    assert_eq!(
        std::path::PathBuf::from(std::env::var("INC_REL_CFG").unwrap()),
        expected_inc
    );
    let expected_home = ws_root.parent().unwrap().join("home_rel");
    assert_eq!(
        std::path::PathBuf::from(std::env::var("HOME_REL_CFG").unwrap()),
        expected_home
    );
}
"#,
        );

        write_file(
            outer,
            ".cargo/config.toml",
            "[env]\nMERGED_FORCE = { value = \"parent\", force = true }\nLEGACY_CFG = \
             \"from_toml_ignored\"\n",
        );
        write_file(
            outer,
            ".cargo/config",
            "[env]\nMERGED_FORCE = { value = \"parent\", force = true }\nLEGACY_CFG = \
             \"from_legacy_config\"\n",
        );
        write_file(
            &inc_dir,
            "inc.toml",
            "[env]\nINC_REL_CFG = { value = \"inc_rel\", relative = true }\n",
        );
        write_file(
            &cargo_home,
            "config.toml",
            "[env]\nOVERRIDE_CFG = \"from_home\"\nHOME_REL_CFG = { value = \"home_rel\", relative \
             = true }\n",
        );
        write_file(
            &root,
            ".cargo/config.toml",
            &format!(
                "include = [\"{}\"]\n[env]\nPLAIN_CFG = \"from_ws\"\nREL_CFG = {{ value = \
                 \"fixtures\", relative = true }}\nFORCE_CFG = {{ value = \"forced_value\", force \
                 = true }}\nNO_FORCE_CFG = {{ value = \"config_loses\", force = false \
                 }}\nOVERRIDE_CFG = \"ws_overrides_home\"\nMERGED_FORCE = {{ value = \
                 \"workspace\" }}\n",
                inc_dir
                    .join("inc.toml")
                    .to_string_lossy()
                    .replace('\\', "/")
            ),
        );

        let lock = std::process::Command::new("cargo")
            .args(["generate-lockfile", "--offline"])
            .current_dir(&root)
            .output()
            .unwrap();
        assert!(lock.status.success(), "lockfile generation failed");

        let filter = CargoTestExecutionFilter {
            packages: BTreeMap::from([(
                "app".to_owned(),
                CargoTestPackageSelection::Library { doctests: false },
            )]),
            skip_exact: BTreeSet::new(),
            total_crates: 1,
            full_workspace_build: true,
        };

        let mut cmd = cargo_cmd(&root, &["test", "--workspace", "--locked", "--offline"]);
        cmd.env("CARGO_HOME", &cargo_home);
        cmd.env("FORCE_CFG", "caller_overridden");
        cmd.env("MERGED_FORCE", "caller_overridden");
        cmd.env("NO_FORCE_CFG", "caller_wins");

        let (outcome, log) = run_filtered_cmd(cmd, &filter).await;
        assert!(
            matches!(outcome, Some(StepOutcome::Success)),
            "direct test execution should restore Cargo [env]:\n{log}"
        );

        // Adding a configured Cargo runner must fall back to the original command.
        write_file(
            &root,
            ".cargo/config.toml",
            "[target.'cfg(all())']\nrunner = \"./custom-runner\"\n",
        );
        let mut runner_cmd = cargo_cmd(&root, &["test", "--workspace", "--locked", "--offline"]);
        runner_cmd.env("CARGO_HOME", &cargo_home);
        let (outcome, _log) = run_filtered_cmd(runner_cmd, &filter).await;
        assert!(
            outcome.is_none(),
            "configured target runner in .cargo/config.toml must fall back to original cargo \
             command"
        );
    }

    #[tokio::test]
    async fn prefer_dynamic_and_explicit_target_selectors_succeed_end_to_end() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();

        write_file(
            root,
            "Cargo.toml",
            "[workspace]\nmembers = [\"crates/dynapp\"]\nresolver = \"2\"\n",
        );
        write_file(
            root,
            "crates/dynapp/Cargo.toml",
            "[package]\nname = \"dynapp\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        write_file(
            root,
            "crates/dynapp/src/lib.rs",
            r#"/// ```
/// std::fs::write(
///     std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("doctest.ran"),
///     "ran",
/// ).unwrap();
/// ```
pub fn value() -> i32 {
    7
}

#[test]
fn lib_test_runs() {
    assert_eq!(value(), 7);
}
"#,
        );
        write_file(
            root,
            "crates/dynapp/tests/integ.rs",
            "#[test]\nfn integ_test_runs() { assert_eq!(dynapp::value(), 7); }\n",
        );

        let lock = std::process::Command::new("cargo")
            .args(["generate-lockfile", "--offline"])
            .current_dir(root)
            .output()
            .unwrap();
        assert!(lock.status.success(), "lockfile generation failed");

        let filter = CargoTestExecutionFilter {
            packages: BTreeMap::from([("dynapp".to_owned(), CargoTestPackageSelection::All)]),
            skip_exact: BTreeSet::new(),
            total_crates: 1,
            full_workspace_build: true,
        };

        // Explicit target selectors (--lib, --tests, --test integ) must not invoke
        // --doc.
        for args in [
            &["test", "--workspace", "--locked", "--offline", "--lib"][..],
            &["test", "--workspace", "--locked", "--offline", "--tests"][..],
            &[
                "test",
                "--workspace",
                "--locked",
                "--offline",
                "--test",
                "integ",
            ][..],
        ] {
            let (outcome, log) = run_filtered(root, args, &filter).await;
            assert!(
                matches!(outcome, Some(StepOutcome::Success)),
                "explicit target selector {args:?} should succeed without --doc:\n{log}"
            );
            assert!(
                log.contains("doctests: skipped"),
                "doctest phase must be skipped for {args:?}:\n{log}"
            );
            assert!(
                !root.join("crates/dynapp/doctest.ran").exists(),
                "doctests must not run for {args:?}"
            );
        }

        // Dynamic std linking (`-C prefer-dynamic`) requires rustc's target-libdir
        // on the loader search path.
        let mut dyn_cmd = cargo_cmd(
            root,
            &["test", "--workspace", "--locked", "--offline", "--lib"],
        );
        dyn_cmd.env("RUSTFLAGS", "-C prefer-dynamic");
        let (outcome, log) = run_filtered_cmd(dyn_cmd, &filter).await;
        assert!(
            matches!(outcome, Some(StepOutcome::Success)),
            "RUSTFLAGS=-C prefer-dynamic test binary should find libstd in target-libdir:\n{log}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn filter_probes_are_managed_and_canceled_by_process_manager() {
        use std::os::unix::fs::PermissionsExt;

        fn write_script(dir: &Path, name: &str, body: &str) -> PathBuf {
            let path = dir.join(name);
            std::fs::write(&path, body).unwrap();
            let mut perms = std::fs::metadata(&path).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&path, perms).unwrap();
            path
        }

        async fn wait_for_marker(path: &Path) {
            tokio::time::timeout(Duration::from_secs(5), async {
                while !path.exists() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("probe process did not reach blocking point");
        }

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let cwd = AbsoluteSystemPathBuf::try_from(root).unwrap();
        let task_id = TaskId::new("workspace", "test").into_owned();
        let filter = CargoTestExecutionFilter {
            packages: BTreeMap::from([("alpha".to_owned(), CargoTestPackageSelection::All)]),
            skip_exact: BTreeSet::new(),
            total_crates: 1,
            full_workspace_build: true,
        };

        // 1. Metadata probe in prepare_filtered_execution cancels on manager.stop()
        //    instead of hanging or falling back to the unfiltered command.
        let meta_ready = root.join("meta.ready");
        let fake_cargo_meta = write_script(
            root,
            "cargo",
            &format!(
                "#!/bin/sh\ntouch '{}'\nexec sleep 60\n",
                meta_ready.display()
            ),
        );
        let mut meta_cmd = Command::new(&fake_cargo_meta);
        meta_cmd.current_dir(cwd.clone());
        meta_cmd.args(["test", "--workspace"]);

        let manager = Arc::new(ProcessManager::new(false, false));
        let stop_mgr = manager.clone();
        let meta_ready_wait = meta_ready.clone();
        let stopper = tokio::spawn(async move {
            wait_for_marker(&meta_ready_wait).await;
            stop_mgr.stop().await;
        });
        let outcome = tokio::time::timeout(
            Duration::from_secs(5),
            prepare_filtered_execution(
                &meta_cmd,
                &filter,
                &manager,
                None,
                &task_id,
                "workspace#test",
            ),
        )
        .await
        .expect("prepare_filtered_execution hung during manager.stop()")
        .expect("prepare must not return internal error");
        stopper.await.unwrap();
        assert!(
            matches!(outcome, PrepareOutcome::Canceled(CancelReason::Shutdown)),
            "stopped metadata probe must return Canceled(Shutdown), not Fallback"
        );

        // 2. Blocking RUSTC wrapper probe in execute_filtered cancels on manager.stop()
        //    without starting the --no-run build.
        let rustc_ready = root.join("rustc.ready");
        let build_marker = root.join("build.ran");
        let blocking_rustc = write_script(
            root,
            "blocking-rustc",
            &format!(
                "#!/bin/sh\ntouch '{}'\nexec sleep 60\n",
                rustc_ready.display()
            ),
        );
        let build_dir = root.join("bin");
        std::fs::create_dir_all(&build_dir).unwrap();
        let sentinel_cargo = write_script(
            &build_dir,
            "cargo",
            &format!("#!/bin/sh\ntouch '{}'\nexit 1\n", build_marker.display()),
        );
        let mut rustc_test_cmd = Command::new(&sentinel_cargo);
        rustc_test_cmd.current_dir(cwd.clone());
        rustc_test_cmd.env("RUSTC", &blocking_rustc);
        rustc_test_cmd.args(["test", "--workspace"]);

        let prepared = PreparedCargoTestFilter {
            parsed: parse_cargo_workspace_test_command(&rustc_test_cmd).unwrap(),
            config: CargoConfig::default(),
            target_directory: root.join("target"),
            workspace_root: root.to_path_buf(),
            packages_by_id: HashMap::new(),
            ids_by_name: HashMap::new(),
        };
        let manager = Arc::new(ProcessManager::new(false, false));
        let stop_mgr = manager.clone();
        let rustc_ready_wait = rustc_ready.clone();
        let stopper = tokio::spawn(async move {
            wait_for_marker(&rustc_ready_wait).await;
            stop_mgr.stop().await;
        });
        let mut output = Vec::new();
        let outcome = tokio::time::timeout(
            Duration::from_secs(5),
            execute_filtered(
                prepared,
                &rustc_test_cmd,
                &filter,
                &manager,
                None,
                &task_id,
                "workspace#test",
                false,
                None,
                &mut output,
            ),
        )
        .await
        .expect("execute_filtered hung while RUSTC probe blocked")
        .expect("execute_filtered must not return internal error");
        stopper.await.unwrap();
        assert!(
            matches!(outcome, StepOutcome::Canceled(CancelReason::Shutdown)),
            "stopped RUSTC probe must cancel execute_filtered"
        );
        assert!(
            !build_marker.exists(),
            "build phase must not start after RUSTC probe is canceled"
        );

        // 3. Blocking test-binary --list probe cancels on both selective stop_tasks()
        //    and full manager.stop().
        let list_ready = root.join("list.ready");
        let blocking_bin = write_script(
            root,
            "blocking-test-bin",
            &format!(
                "#!/bin/sh\ntouch '{}'\nexec sleep 60\n",
                list_ready.display()
            ),
        );
        let mut bin_template = Command::new(&blocking_bin);
        bin_template.current_dir(cwd.clone());

        let manager = Arc::new(ProcessManager::new(false, false));
        let stop_mgr = manager.clone();
        let task_to_stop = task_id.clone();
        let list_ready_wait = list_ready.clone();
        let stopper = tokio::spawn(async move {
            wait_for_marker(&list_ready_wait).await;
            stop_mgr.stop_tasks(&[task_to_stop]).await;
        });
        let outcome = tokio::time::timeout(
            Duration::from_secs(5),
            list_binary_tests_async(&bin_template, &manager, None, &task_id, "workspace#test"),
        )
        .await
        .expect("list_binary_tests_async hung during stop_tasks")
        .expect("list_binary_tests_async must not return internal error");
        stopper.await.unwrap();
        assert!(
            matches!(outcome, ProbeResult::Canceled(CancelReason::Restarted)),
            "selective stop_tasks must cancel test-list probe with Restarted"
        );

        // 4. Blocking doctest --doc -- --list probe cancels on manager.stop().
        let doc_ready = root.join("doc.ready");
        let blocking_doc_cargo = write_script(
            &build_dir,
            "cargo-doc",
            &format!(
                "#!/bin/sh\ntouch '{}'\nexec sleep 60\n",
                doc_ready.display()
            ),
        );
        let mut doc_cmd = Command::new(&blocking_doc_cargo);
        doc_cmd.current_dir(cwd.clone());
        let parsed_doc = ParsedCargoTestCommand {
            cargo_args: vec![OsString::from("test"), OsString::from("--workspace")],
            harness_args: Vec::new(),
            no_fail_fast: false,
            has_target_selector: false,
            cwd,
        };
        let manager = Arc::new(ProcessManager::new(false, false));
        let stop_mgr = manager.clone();
        let doc_ready_wait = doc_ready.clone();
        let stopper = tokio::spawn(async move {
            wait_for_marker(&doc_ready_wait).await;
            stop_mgr.stop().await;
        });
        let outcome = tokio::time::timeout(
            Duration::from_secs(5),
            list_doctests_async(
                &doc_cmd,
                &parsed_doc,
                &manager,
                None,
                &task_id,
                "workspace#test",
            ),
        )
        .await
        .expect("list_doctests_async hung during manager.stop()")
        .expect("list_doctests_async must not return internal error");
        stopper.await.unwrap();
        assert!(
            matches!(outcome, ProbeResult::Canceled(CancelReason::Shutdown)),
            "stopped doctest-list probe must cancel with Shutdown"
        );
    }

    #[test]
    fn doctest_fallback_preserves_workspace_features_when_full_workspace_required() {
        let workspace_root = Path::new("/repo");
        let packages_by_id: HashMap<String, MetadataPackage> = HashMap::from([
            (
                "client".to_owned(),
                MetadataPackage {
                    id: "client".to_owned(),
                    name: "client".to_owned(),
                    version: "0.1.0".to_owned(),
                    manifest_path: PathBuf::from("/repo/crates/client/Cargo.toml"),
                    authors: Vec::new(),
                    description: None,
                    homepage: None,
                    license: None,
                    license_file: None,
                    readme: None,
                    repository: None,
                    rust_version: None,
                    targets: Vec::new(),
                },
            ),
            (
                "provider".to_owned(),
                MetadataPackage {
                    id: "provider".to_owned(),
                    name: "provider".to_owned(),
                    version: "0.1.0".to_owned(),
                    manifest_path: PathBuf::from("/repo/crates/my provider/Cargo.toml"),
                    authors: Vec::new(),
                    description: None,
                    homepage: None,
                    license: None,
                    license_file: None,
                    readme: None,
                    repository: None,
                    rust_version: None,
                    targets: Vec::new(),
                },
            ),
        ]);
        let selected = set(&["client"]);
        let workspace = set(&["client", "provider"]);
        let cwd =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();
        let base_parsed = ParsedCargoTestCommand {
            cargo_args: vec![OsString::from("test"), OsString::from("--workspace")],
            harness_args: Vec::new(),
            no_fail_fast: false,
            has_target_selector: false,
            cwd: cwd.clone(),
        };

        // Unselected doctest path containing a space cannot be safely passed
        // via `--skip`; when full_workspace_build is true, fallback must keep
        // `--workspace --doc` rather than narrowing with `-p`.
        let listed_with_space = vec![
            "crates/client/src/lib.rs - ok (line 1)".to_owned(),
            "crates/my provider/src/lib.rs - f (line 1)".to_owned(),
        ];
        assert_eq!(
            plan_doctest_invocation(
                &base_parsed,
                workspace_root,
                &selected,
                &workspace,
                &packages_by_id,
                Some(&listed_with_space),
                true,
            ),
            DoctestPlan::RunWorkspace {
                extra_skip_paths: Vec::new(),
            }
        );
        assert_eq!(
            plan_doctest_invocation(
                &base_parsed,
                workspace_root,
                &selected,
                &workspace,
                &packages_by_id,
                Some(&listed_with_space),
                false,
            ),
            DoctestPlan::RunScopedPackages(selected.clone())
        );

        // Listing failure and `--exact` harness flag also preserve `--workspace`
        // whenever full_workspace_build is required.
        assert_eq!(
            plan_doctest_invocation(
                &base_parsed,
                workspace_root,
                &selected,
                &workspace,
                &packages_by_id,
                None,
                true,
            ),
            DoctestPlan::RunWorkspace {
                extra_skip_paths: Vec::new(),
            }
        );
        let exact_parsed = ParsedCargoTestCommand {
            harness_args: vec![OsString::from("--exact")],
            ..base_parsed
        };
        assert_eq!(
            plan_doctest_invocation(
                &exact_parsed,
                workspace_root,
                &selected,
                &workspace,
                &packages_by_id,
                Some(&listed_with_space),
                true,
            ),
            DoctestPlan::RunWorkspace {
                extra_skip_paths: Vec::new(),
            }
        );
    }

    #[test]
    fn cargo_config_merges_inherited_env_fields_and_rejects_type_mismatch() {
        let tmp = tempfile::tempdir().unwrap();
        let parent = tmp.path().join("parent");
        let child = parent.join("ws");
        let cargo_home = tmp.path().join("empty_home");
        std::fs::create_dir_all(&cargo_home).unwrap();

        write_file(
            &parent,
            ".cargo/config.toml",
            "[env]\nFORCE_INHERIT = { value = \"p\", force = true }\nREL_CHILD_VAL = { value = \
             \"p_rel\", relative = true, force = true }\nREL_PARENT_VAL = { value = \"p_rel\", \
             relative = true }\nREL_CLEARED = { value = \"p_raw\", relative = true }\n",
        );
        write_file(
            &child,
            ".cargo/config.toml",
            "[env]\nFORCE_INHERIT = { value = \"c\" }\nREL_CHILD_VAL = { value = \"c_rel\" \
             }\nREL_PARENT_VAL = { force = true }\nREL_CLEARED = { relative = false }\n",
        );

        let mut cmd = cargo_cmd(&child, &["test", "--workspace"]);
        cmd.env("CARGO_HOME", &cargo_home);
        let cfg = load_cargo_config(&cmd, &child).expect("merged env config should load");

        assert_eq!(
            cfg.env.get("FORCE_INHERIT"),
            Some(&CargoConfigEnvEntry {
                value: OsString::from("c"),
                force: true,
            })
        );
        assert_eq!(
            cfg.env.get("REL_CHILD_VAL"),
            Some(&CargoConfigEnvEntry {
                value: child.join("c_rel").into_os_string(),
                force: true,
            })
        );
        assert_eq!(
            cfg.env.get("REL_PARENT_VAL"),
            Some(&CargoConfigEnvEntry {
                value: parent.join("p_rel").into_os_string(),
                force: true,
            })
        );
        assert_eq!(
            cfg.env.get("REL_CLEARED"),
            Some(&CargoConfigEnvEntry {
                value: OsString::from("p_raw"),
                force: false,
            })
        );

        // Merging a string entry over a table entry is an error in Cargo and
        // must fall back to the original Cargo invocation.
        write_file(
            &child,
            ".cargo/config.toml",
            "[env]\nFORCE_INHERIT = \"string_conflicts_with_table\"\n",
        );
        assert!(
            load_cargo_config(&cmd, &child).is_err(),
            "string overriding table in [env] must fall back"
        );
    }
}
