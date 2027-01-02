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
    collections::{BTreeSet, HashMap},
    ffi::{OsStr, OsString},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use serde::Deserialize;
use turbopath::AbsoluteSystemPathBuf;
use turborepo_process::{ChildExit, Command, ProcessManager};
use turborepo_task_id::TaskId;
use turborepo_types::{CargoTestExecutionFilter, CargoTestPackageSelection};

use crate::exec::{InternalError, emit_output_wait_status, wait_for_output};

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
    /// Workspace root cwd for the Cargo invocation.
    cwd: AbsoluteSystemPathBuf,
}

#[derive(Debug, Deserialize)]
struct CargoMetadata {
    packages: Vec<MetadataPackage>,
    target_directory: PathBuf,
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
    target_directory: PathBuf,
    packages_by_id: HashMap<String, MetadataPackage>,
    ids_by_name: HashMap<String, Vec<String>>,
}

/// Validates whether the executor can safely apply `filter` to `cmd`.
///
/// Returns `Err(reason)` before running any build or test process whenever the
/// command or workspace metadata is unsupported, so the caller logs the
/// fallback and runs the original unfiltered command unchanged.
pub(crate) async fn prepare_filtered_execution(
    cmd: &Command,
    filter: &CargoTestExecutionFilter,
    task_id: &TaskId<'static>,
) -> Result<PreparedCargoTestFilter, &'static str> {
    let Some(parsed) = parse_cargo_workspace_test_command(cmd) else {
        tracing::debug!(
            task = %task_id,
            command = %cmd.label(),
            "cargo test execution filter skipped: unsupported command shape; running original command"
        );
        return Err("unsupported Cargo command configuration");
    };

    let Some(metadata) = load_cargo_metadata(cmd, &parsed).await else {
        tracing::debug!(
            task = %task_id,
            "cargo test execution filter skipped: cargo metadata unavailable; running original command"
        );
        return Err("cargo metadata unavailable");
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
            return Err("selected package missing or ambiguous in cargo metadata");
        }
    }

    Ok(PreparedCargoTestFilter {
        parsed,
        target_directory: metadata.target_directory,
        packages_by_id,
        ids_by_name,
    })
}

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
    stdout_writer: &mut W,
) -> Result<StepOutcome, InternalError> {
    let PreparedCargoTestFilter {
        parsed,
        target_directory,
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

    let rustc_sysroot_lib = resolve_rustc_sysroot_lib(cmd, &parsed.cwd).await;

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
            ..
        } => {}
        ProcessStep::Exited {
            exit,
            label,
            is_closing,
        } => {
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
            return Ok(StepOutcome::Canceled);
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
            pkg,
            manifest_abs,
            &target_directory,
            bin,
            &artifacts,
            &all_linked_paths,
            rustc_sysroot_lib.as_deref(),
        );

        let args = if !bin.harness || filter.skip_exact.is_empty() {
            parsed.harness_args.clone()
        } else {
            let listed = list_binary_tests_async(&test_cmd).await;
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
            stdout_writer,
        )
        .await?
        {
            ProcessStep::Exited {
                exit: ChildExit::Finished(Some(0)),
                ..
            } => {}
            ProcessStep::Exited {
                exit,
                label,
                is_closing,
            } => {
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
                return Ok(StepOutcome::Canceled);
            }
        }
    }

    // Phase 3: Separate doctest phase (only when a selected package requires
    // doctests and has a doctestable library target).
    let needs_doctests = needs_doctest_phase(filter, &ids_by_name, &packages_by_id);
    let mut ran_doctests = false;
    if needs_doctests && (first_failure.is_none() || parsed.no_fail_fast) {
        ran_doctests = true;
        let mut doc_cmd = clone_base_command(cmd, parsed.cwd.clone());
        let mut doc_args = parsed.cargo_args.clone();
        doc_args.push(OsString::from("--doc"));
        if !parsed.harness_args.is_empty() {
            doc_args.push(OsString::from("--"));
            doc_args.extend(parsed.harness_args.iter().cloned());
        }
        doc_cmd.args(doc_args);

        match run_streaming(
            doc_cmd,
            manager,
            managed_environment,
            task_id,
            task_id_for_display,
            takes_input,
            stdout_writer,
        )
        .await?
        {
            ProcessStep::Exited {
                exit: ChildExit::Finished(Some(0)),
                ..
            } => {}
            ProcessStep::Exited {
                exit,
                label,
                is_closing,
            } => {
                if first_failure.is_none() {
                    first_failure = Some((exit, label, is_closing));
                }
            }
            ProcessStep::SpawnError(err) => {
                return Ok(StepOutcome::SpawnError(err));
            }
            ProcessStep::Canceled => {
                return Ok(StepOutcome::Canceled);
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
    Canceled,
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

async fn run_streaming<W: Write>(
    cmd: Command,
    manager: &ProcessManager,
    managed_environment: Option<&Arc<dyn crate::ManagedEnvironment>>,
    task_id: &TaskId<'static>,
    task_id_for_display: &str,
    takes_input: bool,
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

fn has_cargo_runner_env(cmd: &Command) -> bool {
    cmd.get_env().iter().any(|(k, v)| {
        !v.is_empty()
            && k.to_str().is_some_and(|s| {
                if cfg!(windows) {
                    let upper = s.to_ascii_uppercase();
                    upper.starts_with("CARGO_TARGET_") && upper.ends_with("_RUNNER")
                } else {
                    s.starts_with("CARGO_TARGET_") && s.ends_with("_RUNNER")
                }
            })
    })
}

fn parse_cargo_workspace_test_command(cmd: &Command) -> Option<ParsedCargoTestCommand> {
    if !is_cargo_program(cmd.program()) {
        return None;
    }
    if has_cargo_runner_env(cmd) {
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
            "--no-run" | "--doc" | "--examples" | "--benches" | "--bins" | "--all-targets"
            | "--message-format" | "--package" | "-p" | "--target" | "--bin" | "--example"
            | "--bench" | "-h" | "--help" => return None,
            _ if s.starts_with("--message-format=")
                || s.starts_with("--package=")
                || s.starts_with("-p=")
                || s.starts_with("--target=")
                || s.starts_with("--bin=")
                || s.starts_with("--example=")
                || s.starts_with("--bench=") =>
            {
                return None;
            }
            "--exclude" | "--features" | "-F" | "--test" | "--manifest-path" | "--target-dir"
            | "--profile" | "--jobs" | "-j" | "--color" | "--config" | "-Z" | "--timings" => {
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
) -> Option<CargoMetadata> {
    let mut meta_cmd = std::process::Command::new(cmd.program());
    meta_cmd.current_dir(parsed.cwd.as_std_path());
    if cmd.is_env_clear() {
        meta_cmd.env_clear();
    }
    meta_cmd.envs(cmd.get_env().iter());
    meta_cmd.args(["metadata", "--no-deps", "--format-version", "1"]);
    meta_cmd.args(metadata_flags_from_cargo_args(&parsed.cargo_args));

    let output = tokio::task::spawn_blocking(move || meta_cmd.output())
        .await
        .ok()?
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let mut metadata: CargoMetadata = serde_json::from_slice(&output.stdout).ok()?;
    populate_manifest_harnesses(&mut metadata.packages);
    Some(metadata)
}

async fn resolve_rustc_sysroot_lib(cmd: &Command, cwd: &AbsoluteSystemPathBuf) -> Option<PathBuf> {
    let rustc_prog = find_env_entry(cmd, "RUSTC")
        .map(|(_, value)| value.to_os_string())
        .unwrap_or_else(|| OsString::from("rustc"));
    let mut rustc_cmd = std::process::Command::new(rustc_prog);
    rustc_cmd.current_dir(cwd.as_std_path());
    if cmd.is_env_clear() {
        rustc_cmd.env_clear();
    }
    rustc_cmd.envs(cmd.get_env().iter());
    rustc_cmd.args(["--print", "sysroot"]);

    let output = tokio::task::spawn_blocking(move || rustc_cmd.output())
        .await
        .ok()?
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let sysroot = String::from_utf8(output.stdout).ok()?;
    let trimmed = sysroot.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(PathBuf::from(trimmed).join("lib"))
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

fn needs_doctest_phase(
    filter: &CargoTestExecutionFilter,
    ids_by_name: &HashMap<String, Vec<String>>,
    packages_by_id: &HashMap<String, MetadataPackage>,
) -> bool {
    filter.packages.iter().any(|(name, selection)| {
        let wants_doctests = matches!(
            selection,
            CargoTestPackageSelection::All | CargoTestPackageSelection::Library { doctests: true }
        );
        if !wants_doctests {
            return false;
        }
        ids_by_name
            .get(name)
            .into_iter()
            .flatten()
            .filter_map(|id| packages_by_id.get(id))
            .any(MetadataPackage::has_doctests)
    })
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
    rustc_sysroot_lib: Option<&Path>,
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
    if let Some(sysroot_lib) = rustc_sysroot_lib
        && !paths.iter().any(|p| p == sysroot_lib)
    {
        paths.push(sysroot_lib.to_path_buf());
    }
    let existing = find_env_entry(base_cmd, default_key);
    if cfg!(windows) && !base_cmd.is_env_clear() && existing.is_none() {
        return None;
    }
    let env_key = existing
        .map(|(k, _)| k.to_os_string())
        .unwrap_or_else(|| OsString::from(default_key));
    if let Some((_, existing_value)) = existing {
        for path in std::env::split_paths(existing_value) {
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
    pkg: &MetadataPackage,
    manifest_dir: AbsoluteSystemPathBuf,
    target_directory: &Path,
    bin: &CompiledTestBinary,
    artifacts: &BuildArtifacts,
    all_linked_paths: &[PathBuf],
    rustc_sysroot_lib: Option<&Path>,
) -> Command {
    let mut test_cmd = Command::new(&bin.executable);
    test_cmd.current_dir(manifest_dir.clone());
    if base_cmd.is_env_clear() {
        test_cmd.env_clear();
    }
    test_cmd.envs(base_cmd.get_env().iter());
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

    if let Some((dylib_key, dylib_path)) = build_dylib_search_path(
        base_cmd,
        &bin.executable,
        all_linked_paths,
        rustc_sysroot_lib,
    ) {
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

async fn list_binary_tests_async(template: &Command) -> Option<BTreeSet<String>> {
    let mut cmd = std::process::Command::new(template.program());
    if let Some(cwd) = template.get_cwd() {
        cmd.current_dir(cwd.as_std_path());
    }
    if template.is_env_clear() {
        cmd.env_clear();
    }
    cmd.envs(template.get_env().iter());
    cmd.args(["--list", "--format=terse"]);
    let output = tokio::task::spawn_blocking(move || cmd.output())
        .await
        .ok()?
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8(output.stdout).ok()?;
    Some(parse_terse_test_list(&stdout))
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
        assert!(!needs_doctest_phase(&filter, &ids_by_name, &packages));

        let mut filter_with_doc = filter.clone();
        filter_with_doc.packages.insert(
            "a".to_owned(),
            CargoTestPackageSelection::Library { doctests: true },
        );
        assert!(needs_doctest_phase(
            &filter_with_doc,
            &ids_by_name,
            &packages
        ));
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

    async fn run_filtered(
        root: &Path,
        args: &[&str],
        filter: &CargoTestExecutionFilter,
    ) -> (Option<StepOutcome>, String) {
        let cmd = cargo_cmd(root, args);
        let manager = ProcessManager::new(false, false);
        let task_id = TaskId::new("workspace", "test").into_owned();
        let mut output = Vec::new();
        let outcome = match prepare_filtered_execution(&cmd, filter, &task_id).await {
            Ok(prepared) => Some(
                execute_filtered(
                    prepared,
                    &cmd,
                    filter,
                    &manager,
                    None,
                    &task_id,
                    "workspace#test",
                    false,
                    &mut output,
                )
                .await
                .expect("executor must not return internal error"),
            ),
            Err(_) => None,
        };
        let _ = manager.stop().await;
        (outcome, String::from_utf8_lossy(&output).into_owned())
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
}
