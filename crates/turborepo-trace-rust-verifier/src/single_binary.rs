use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs,
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicU64, Ordering},
};

use anyhow::{Context, Result, anyhow, ensure};
use serde::{Deserialize, Serialize};
use tempfile::TempDir;
use turborepo_trace_lang_rust::functions::{Index, Selection, standard_harness};

use crate::{
    cargo_env::{StableCargoEnv, ensure_success, git_head_commit},
    discovery::{discover_package_inventory, load_workspace_package_info},
    model::{RequiredRepo, TargetKind, TestId},
};

/// Pinned single-binary function-body edit scenario on `turborepo-spanned`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SingleBinaryEditSpec {
    pub repo_slug: String,
    pub package: String,
    pub target_kind: TargetKind,
    pub target_source: String,
    pub edited_file: String,
    pub edited_symbol: String,
    pub edited_method_ident: String,
    pub signature_anchor: String,
    pub body_anchor: String,
    pub benign_body_anchor: String,
    pub benign_body_replacement: String,
    pub fault_probe_marker: String,
    pub declared_caller: String,
    pub declared_unrelated_sibling: String,
}

pub fn default_turborepo_spanned_spec() -> SingleBinaryEditSpec {
    SingleBinaryEditSpec {
        repo_slug: RequiredRepo::Turborepo.slug().to_owned(),
        package: "turborepo-spanned".to_owned(),
        target_kind: TargetKind::UnitTest,
        target_source: "src/lib.rs".to_owned(),
        edited_file: "crates/turborepo-spanned/src/lib.rs".to_owned(),
        edited_symbol: "Spanned::span_and_shared_text".to_owned(),
        edited_method_ident: "span_and_shared_text".to_owned(),
        signature_anchor: "pub fn span_and_shared_text(".to_owned(),
        body_anchor: concat!(
            "    ) -> (Option<SourceSpan>, NamedSource<Arc<str>>) {\n",
            "        let path = self.path.as_ref().map_or(default_path, |p| p.as_ref());"
        )
        .to_owned(),
        benign_body_anchor: "None => (None, NamedSource::new(path, Arc::<str>::from(\"\"))),"
            .to_owned(),
        benign_body_replacement: concat!(
            "None => {\n",
            "                let empty: Arc<str> = Arc::from(\"\");\n",
            "                (None, NamedSource::new(path, empty))\n",
            "            }"
        )
        .to_owned(),
        fault_probe_marker: "turborepo-trace-rust-verifier-probe:Spanned::span_and_shared_text"
            .to_owned(),
        declared_caller: "tests::test_spanned_span_and_shared_text_shares_source_buffer".to_owned(),
        declared_unrelated_sibling: "tests::test_from_biome_diagnostics_empty".to_owned(),
    }
}

/// Independently established ground-truth label for one test in the target binary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum GroundTruthLabel {
    Affected,
    UnrelatedSibling,
    Unknown,
}

/// One compiler-verified static reference site found by renaming the target symbol.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompilerReferenceSite {
    pub file: String,
    pub line: usize,
    pub error_code: Option<String>,
    pub enclosing_fn: Option<String>,
    pub message: String,
}

/// Independently established labels and supporting dynamic + compiler evidence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroundTruthReport {
    pub labels: BTreeMap<String, GroundTruthLabel>,
    pub affected_ids: Vec<TestId>,
    pub unrelated_sibling_ids: Vec<TestId>,
    pub unknown_ids: Vec<TestId>,
    pub dynamic_failing_ids: Vec<TestId>,
    pub dynamic_passing_ids: Vec<TestId>,
    pub dynamic_probe_markers_verified: bool,
    pub compiler_reference_sites: Vec<CompilerReferenceSite>,
    pub static_references_contained_in_dynamic_callers: bool,
}

/// Recorded result of probing one real Cargo/rustc command on the stable baseline.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandProbe {
    pub label: String,
    pub args: Vec<String>,
    pub exit_code: Option<i32>,
    pub success: bool,
    pub diagnostic_excerpt: Vec<String>,
}

/// Result of running the unmodified `turborepo_trace_lang_rust::functions` selector.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "kebab-case")]
pub enum FunctionSelectorOutcome {
    Discriminated {
        skip_exact: BTreeSet<String>,
        selected: BTreeMap<String, Vec<String>>,
        harness_names: Option<BTreeSet<String>>,
    },
    FailOpen {
        stage: String,
        detail: String,
    },
}

/// End-to-end real selector probe across workspace Cargo selector and Rust
/// function-level selector layers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RealSelectorReport {
    pub workspace_selector_stable_build: CommandProbe,
    pub cargo_unit_graph_stable_probe: CommandProbe,
    pub standard_harness: bool,
    pub function_selector: FunctionSelectorOutcome,
    pub function_selector_alone_can_discriminate: bool,
    pub can_discriminate: bool,
    pub runner_filter_args: Vec<String>,
    pub predicted_run_ids: Vec<TestId>,
    pub predicted_skip_ids: Vec<TestId>,
    pub selector_unknown_ids: Vec<TestId>,
}

/// Parsed results from running `cargo test` on the single binary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunnerExecutionReport {
    pub command_args: Vec<String>,
    pub exit_code: Option<i32>,
    pub exit_success: bool,
    pub executed_ids: Vec<TestId>,
    pub passed_ids: Vec<TestId>,
    pub failed_ids: Vec<TestId>,
    pub ignored_ids: Vec<TestId>,
    pub passed_count: usize,
    pub failed_count: usize,
    pub ignored_count: usize,
    pub filtered_out_count: usize,
}

/// Summary comparing predicted IDs, executed IDs, and ground-truth labels.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscriminationComparison {
    pub total_tests_in_binary: usize,
    pub ground_truth_affected_count: usize,
    pub ground_truth_unrelated_sibling_count: usize,
    pub ground_truth_unknown_count: usize,
    pub selector_unknown_count: usize,
    pub predicted_run_count: usize,
    pub predicted_skip_count: usize,
    pub executed_count: usize,
    pub misses: Vec<TestId>,
    pub extras: Vec<TestId>,
    pub unknowns: Vec<TestId>,
    pub prediction_execution_mismatches: Vec<TestId>,
    pub selector_can_discriminate_in_binary: bool,
    pub function_selector_alone_can_discriminate_in_binary: bool,
    pub runner_can_discriminate_in_binary: bool,
    pub end_to_end_can_discriminate_in_binary: bool,
}

/// Deterministic persisted replay output for the single-binary discrimination check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SingleBinaryReplayReport {
    pub pinned_commit: Option<String>,
    pub spec: SingleBinaryEditSpec,
    pub binary_inventory: Vec<TestId>,
    pub ground_truth: GroundTruthReport,
    pub selector: RealSelectorReport,
    pub end_to_end_runner: RunnerExecutionReport,
    pub runner_capability_probe: RunnerExecutionReport,
    pub comparison: DiscriminationComparison,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedExecutionOutput {
    passed_names: BTreeSet<String>,
    failed_names: BTreeSet<String>,
    ignored_names: BTreeSet<String>,
    passed_count: usize,
    failed_count: usize,
    ignored_count: usize,
    filtered_out_count: usize,
}

pub(crate) struct TempWorktree {
    repo_root: PathBuf,
    worktree_dir: PathBuf,
    _tempdir: TempDir,
}

static WORKTREE_COUNTER: AtomicU64 = AtomicU64::new(0);

impl TempWorktree {
    pub(crate) fn create(repo_root: &Path) -> Result<Self> {
        let tempdir = tempfile::tempdir().context("failed to create temporary directory")?;
        let seq = WORKTREE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let worktree_dir = tempdir
            .path()
            .join(format!("wt-{}-{seq}", std::process::id()));
        let output = Command::new("git")
            .current_dir(repo_root)
            .args(["worktree", "add", "--detach"])
            .arg(&worktree_dir)
            .arg("HEAD")
            .output()
            .context("failed to invoke `git worktree add --detach`")?;
        ensure_success(&output, "git worktree add --detach")?;
        Ok(Self {
            repo_root: repo_root.to_path_buf(),
            worktree_dir,
            _tempdir: tempdir,
        })
    }

    pub(crate) fn path(&self) -> &Path {
        &self.worktree_dir
    }
}

impl Drop for TempWorktree {
    fn drop(&mut self) {
        let _ = Command::new("git")
            .current_dir(&self.repo_root)
            .args(["worktree", "remove", "--force"])
            .arg(&self.worktree_dir)
            .output();
    }
}

/// Mirror `crates/turborepo-cli/src/commands/affected_tests.rs:223-231` verbatim.
pub fn build_narrowed_libtest_args(skip_exact: &BTreeSet<String>) -> Vec<String> {
    if skip_exact.is_empty() {
        return Vec::new();
    }
    let mut args = Vec::with_capacity(skip_exact.len() + 2);
    args.push("--".to_owned());
    args.push("--exact".to_owned());
    for name in skip_exact {
        args.push(format!("--skip={name}"));
    }
    args
}

/// Run the real unmodified `turborepo_trace_lang_rust::functions` selector over
/// one Rust harness root and its child modules, mirroring
/// `crates/turborepo-trace/src/rust_functions.rs:124-188`.
pub fn run_real_rust_function_selector<F>(
    manifest: &str,
    target_path: &str,
    root_before: &str,
    root_after: &str,
    mut read_child_module: F,
) -> (bool, FunctionSelectorOutcome)
where
    F: FnMut(&str) -> Option<String>,
{
    let is_standard = standard_harness(manifest);
    if !is_standard {
        return (
            false,
            FunctionSelectorOutcome::FailOpen {
                stage: "standard_harness".to_owned(),
                detail: "Cargo.toml does not satisfy `standard_harness`".to_owned(),
            },
        );
    }

    let mut index = Index::default();
    let folder = target_path.rsplit_once('/').map_or("", |(dir, _)| dir);
    let mut pending = vec![(
        target_path.to_owned(),
        String::new(),
        folder.to_owned(),
        false,
        true,
    )];
    let mut seen = BTreeSet::new();

    while let Some((path, module, dir, cfg_test, is_root)) = pending.pop() {
        if !seen.insert(path.clone()) {
            return (
                true,
                FunctionSelectorOutcome::FailOpen {
                    stage: "module_graph".to_owned(),
                    detail: format!("duplicate module visit `{path}`"),
                },
            );
        }
        let (text, old) = if is_root {
            (root_after.to_owned(), Some(root_before))
        } else {
            let Some(child_text) = read_child_module(&path) else {
                return (
                    true,
                    FunctionSelectorOutcome::FailOpen {
                        stage: "module_read".to_owned(),
                        detail: format!("unable to read child module `{path}`"),
                    },
                );
            };
            (child_text, None)
        };
        let Some(children) = index.add_with_cfg_test(target_path, &module, &text, old, cfg_test)
        else {
            return (
                true,
                FunctionSelectorOutcome::FailOpen {
                    stage: "add_with_cfg_test".to_owned(),
                    detail: format!(
                        "`turborepo_trace_lang_rust::functions::Index::add_with_cfg_test` returned `None` on `{path}`"
                    ),
                },
            );
        };
        for child in children {
            let rel = child.path.join("/");
            let base = if dir.is_empty() {
                rel
            } else {
                format!("{dir}/{rel}")
            };
            let direct = format!("{base}.rs");
            let mod_rs = format!("{base}/mod.rs");
            let child_path = match (read_child_module(&direct), read_child_module(&mod_rs)) {
                (Some(_), None) => direct,
                (None, Some(_)) => mod_rs,
                _ => {
                    return (
                        true,
                        FunctionSelectorOutcome::FailOpen {
                            stage: "module_resolve".to_owned(),
                            detail: format!("could not uniquely resolve submodule `{base}`"),
                        },
                    );
                }
            };
            pending.push((child_path, child.name, base, child.cfg_test, false));
        }
    }

    let targets = BTreeSet::from([target_path]);
    match index.finish(&targets) {
        Some(Selection {
            skip,
            harness_names,
            selected,
        }) => (
            true,
            FunctionSelectorOutcome::Discriminated {
                skip_exact: skip,
                selected,
                harness_names,
            },
        ),
        None => (
            true,
            FunctionSelectorOutcome::FailOpen {
                stage: "finish".to_owned(),
                detail: "`turborepo_trace_lang_rust::functions::Index::finish` returned `None`"
                    .to_owned(),
            },
        ),
    }
}

/// Compare predicted IDs, executed IDs, and independent ground-truth labels.
pub fn compare_discrimination(
    inventory: &[TestId],
    ground_truth: &GroundTruthReport,
    selector: &RealSelectorReport,
    end_to_end_runner: &RunnerExecutionReport,
    runner_capability_probe: &RunnerExecutionReport,
) -> DiscriminationComparison {
    let affected_set: BTreeSet<TestId> = ground_truth.affected_ids.iter().cloned().collect();
    let sibling_set: BTreeSet<TestId> = ground_truth
        .unrelated_sibling_ids
        .iter()
        .cloned()
        .collect();
    let gt_unknown_set: BTreeSet<TestId> = ground_truth.unknown_ids.iter().cloned().collect();

    let predicted_run_set: BTreeSet<TestId> = selector.predicted_run_ids.iter().cloned().collect();
    let selector_unknown_set: BTreeSet<TestId> =
        selector.selector_unknown_ids.iter().cloned().collect();
    let executed_set: BTreeSet<TestId> = end_to_end_runner.executed_ids.iter().cloned().collect();

    let misses: Vec<TestId> = affected_set
        .iter()
        .filter(|id| !predicted_run_set.contains(*id) || !executed_set.contains(*id))
        .cloned()
        .collect();

    let extras: Vec<TestId> = sibling_set
        .iter()
        .filter(|id| predicted_run_set.contains(*id) || executed_set.contains(*id))
        .cloned()
        .collect();

    let unknowns: Vec<TestId> = gt_unknown_set
        .union(&selector_unknown_set)
        .cloned()
        .collect();

    let prediction_execution_mismatches: Vec<TestId> = predicted_run_set
        .symmetric_difference(&executed_set)
        .cloned()
        .collect();

    let cap_executed_set: BTreeSet<TestId> = runner_capability_probe
        .executed_ids
        .iter()
        .cloned()
        .collect();
    let runner_can_discriminate = runner_capability_probe.exit_success
        && cap_executed_set == affected_set
        && runner_capability_probe.filtered_out_count == sibling_set.len();

    let end_to_end_can_discriminate = selector.can_discriminate
        && misses.is_empty()
        && extras.len() < sibling_set.len()
        && end_to_end_runner.filtered_out_count > 0;

    DiscriminationComparison {
        total_tests_in_binary: inventory.len(),
        ground_truth_affected_count: affected_set.len(),
        ground_truth_unrelated_sibling_count: sibling_set.len(),
        ground_truth_unknown_count: gt_unknown_set.len(),
        selector_unknown_count: selector_unknown_set.len(),
        predicted_run_count: predicted_run_set.len(),
        predicted_skip_count: selector.predicted_skip_ids.len(),
        executed_count: executed_set.len(),
        misses,
        extras,
        unknowns,
        prediction_execution_mismatches,
        selector_can_discriminate_in_binary: selector.can_discriminate,
        function_selector_alone_can_discriminate_in_binary: selector
            .function_selector_alone_can_discriminate,
        runner_can_discriminate_in_binary: runner_can_discriminate,
        end_to_end_can_discriminate_in_binary: end_to_end_can_discriminate,
    }
}

/// Execute the full deterministic single-binary discrimination replay on
/// `turborepo-spanned` under `StableCargoEnv`.
pub fn run_turborepo_spanned_single_binary_replay(
    workspace_root: &Path,
    env: &StableCargoEnv,
) -> Result<SingleBinaryReplayReport> {
    let spec = default_turborepo_spanned_spec();
    let pinned_commit = git_head_commit(workspace_root).ok();

    let pkg = load_workspace_package_info(workspace_root, &spec.package, env)?;
    let discovered = discover_package_inventory(workspace_root, &spec.repo_slug, &pkg, env)?;
    let binary_inventory: Vec<TestId> = discovered
        .test_ids
        .into_iter()
        .filter(|id| id.target_kind == spec.target_kind && id.target_source == spec.target_source)
        .collect();
    ensure!(
        !binary_inventory.is_empty(),
        "no tests discovered for {} ({} {})",
        spec.package,
        spec.target_kind.as_str(),
        spec.target_source
    );

    let shared_target_dir = env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| workspace_root.join("target"));

    let worktree = TempWorktree::create(workspace_root)?;
    let edited_path = worktree.path().join(&spec.edited_file);
    let original_source = fs::read_to_string(&edited_path)
        .with_context(|| format!("failed to read `{}`", edited_path.display()))?;

    let ground_truth = establish_ground_truth(
        worktree.path(),
        &edited_path,
        &original_source,
        &spec,
        &binary_inventory,
        &shared_target_dir,
        env,
    )?;

    ensure!(
        ground_truth
            .labels
            .get(&spec.declared_caller)
            .copied()
            == Some(GroundTruthLabel::Affected),
        "declared caller `{}` was not independently established as Affected",
        spec.declared_caller
    );
    ensure!(
        ground_truth
            .labels
            .get(&spec.declared_unrelated_sibling)
            .copied()
            == Some(GroundTruthLabel::UnrelatedSibling),
        "declared unrelated sibling `{}` was not independently established as UnrelatedSibling",
        spec.declared_unrelated_sibling
    );

    let benign_source = apply_unique_replacement(
        &original_source,
        &spec.benign_body_anchor,
        &spec.benign_body_replacement,
        "benign function-body edit",
    )?;
    fs::write(&edited_path, &benign_source)
        .with_context(|| format!("failed to write benign edit to `{}`", edited_path.display()))?;

    let selector = probe_real_selector(
        workspace_root,
        worktree.path(),
        &spec,
        &original_source,
        &benign_source,
        &binary_inventory,
        &shared_target_dir,
        env,
    )?;

    let end_to_end_runner = run_cargo_lib_tests(
        worktree.path(),
        &spec,
        &selector.runner_filter_args,
        &shared_target_dir,
        env,
    )?;

    let sibling_skips: BTreeSet<String> = ground_truth
        .unrelated_sibling_ids
        .iter()
        .map(|id| id.test_name.clone())
        .collect();
    let capability_filter_args = build_narrowed_libtest_args(&sibling_skips);
    let runner_capability_probe = run_cargo_lib_tests(
        worktree.path(),
        &spec,
        &capability_filter_args,
        &shared_target_dir,
        env,
    )?;

    let comparison = compare_discrimination(
        &binary_inventory,
        &ground_truth,
        &selector,
        &end_to_end_runner,
        &runner_capability_probe,
    );

    Ok(SingleBinaryReplayReport {
        pinned_commit,
        spec,
        binary_inventory,
        ground_truth,
        selector,
        end_to_end_runner,
        runner_capability_probe,
        comparison,
    })
}

pub(crate) fn establish_ground_truth(
    worktree_root: &Path,
    edited_path: &Path,
    original_source: &str,
    spec: &SingleBinaryEditSpec,
    binary_inventory: &[TestId],
    target_dir: &Path,
    env: &StableCargoEnv,
) -> Result<GroundTruthReport> {
    let fault_replacement = spec.body_anchor.replacen(
        "{\n",
        &format!(
            "{{\n        if std::hint::black_box(true) {{ panic!(\"{}\"); }}\n",
            spec.fault_probe_marker
        ),
        1,
    );
    ensure!(
        fault_replacement != spec.body_anchor,
        "fault probe body_anchor must contain `{{\\n`"
    );
    let fault_source = apply_unique_replacement(
        original_source,
        &spec.body_anchor,
        &fault_replacement,
        "fault-injection probe",
    )?;
    fs::write(edited_path, &fault_source)
        .with_context(|| format!("failed to write fault probe to `{}`", edited_path.display()))?;

    let mut cmd = env.cargo_command(worktree_root);
    cmd.env("CARGO_TARGET_DIR", target_dir).args([
        "test",
        "--locked",
        "--no-fail-fast",
        "-p",
        &spec.package,
        "--lib",
    ]);
    let fault_out = cmd
        .output()
        .context("failed to run dynamic fault-injection probe")?;
    let fault_stdout = String::from_utf8_lossy(&fault_out.stdout);
    let parsed_fault = parse_cargo_test_execution_output(&fault_stdout).with_context(|| {
        format!(
            "fault probe failed to emit libtest summary (status={:?}, stderr={})",
            fault_out.status.code(),
            String::from_utf8_lossy(&fault_out.stderr)
        )
    })?;

    let dynamic_probe_markers_verified = !parsed_fault.failed_names.is_empty()
        && parsed_fault
            .failed_names
            .iter()
            .all(|name| failure_block_contains_marker(&fault_stdout, name, &spec.fault_probe_marker));

    let renamed_sig = spec.signature_anchor.replace(
        &spec.edited_method_ident,
        &format!("{}_verifier_renamed", spec.edited_method_ident),
    );
    let renamed_source = apply_unique_replacement(
        original_source,
        &spec.signature_anchor,
        &renamed_sig,
        "compiler static-reference probe",
    )?;
    fs::write(edited_path, &renamed_source).with_context(|| {
        format!(
            "failed to write compiler reference probe to `{}`",
            edited_path.display()
        )
    })?;

    let mut check_cmd = env.cargo_command(worktree_root);
    check_cmd.env("CARGO_TARGET_DIR", target_dir).args([
        "test",
        "--locked",
        "-p",
        &spec.package,
        "--lib",
        "--no-run",
        "--message-format=json",
    ]);
    let check_out = check_cmd
        .output()
        .context("failed to run compiler static-reference probe")?;
    ensure!(
        !check_out.status.success(),
        "expected compiler static-reference probe to report missing method errors"
    );
    let compiler_reference_sites = parse_compiler_reference_sites(
        &String::from_utf8_lossy(&check_out.stdout),
        worktree_root,
        &spec.edited_method_ident,
    )?;

    fs::write(edited_path, original_source).with_context(|| {
        format!(
            "failed to restore original source to `{}`",
            edited_path.display()
        )
    })?;

    let failing_short_names: BTreeSet<&str> = parsed_fault
        .failed_names
        .iter()
        .map(|full| full.rsplit("::").next().unwrap_or(full.as_str()))
        .collect();

    let static_references_contained_in_dynamic_callers = !compiler_reference_sites.is_empty()
        && compiler_reference_sites.iter().all(|site| {
            site.enclosing_fn
                .as_deref()
                .is_some_and(|fn_name| failing_short_names.contains(fn_name))
        });

    let mut labels = BTreeMap::new();
    let mut affected_ids = Vec::new();
    let mut unrelated_sibling_ids = Vec::new();
    let mut unknown_ids = Vec::new();
    let mut dynamic_failing_ids = Vec::new();
    let mut dynamic_passing_ids = Vec::new();

    for id in binary_inventory {
        if parsed_fault.failed_names.contains(&id.test_name) {
            dynamic_failing_ids.push(id.clone());
            let label = if dynamic_probe_markers_verified {
                GroundTruthLabel::Affected
            } else {
                GroundTruthLabel::Unknown
            };
            labels.insert(id.test_name.clone(), label);
            match label {
                GroundTruthLabel::Affected => affected_ids.push(id.clone()),
                GroundTruthLabel::Unknown => unknown_ids.push(id.clone()),
                GroundTruthLabel::UnrelatedSibling => {}
            }
        } else if parsed_fault.passed_names.contains(&id.test_name) {
            dynamic_passing_ids.push(id.clone());
            let label = if static_references_contained_in_dynamic_callers {
                GroundTruthLabel::UnrelatedSibling
            } else {
                GroundTruthLabel::Unknown
            };
            labels.insert(id.test_name.clone(), label);
            match label {
                GroundTruthLabel::UnrelatedSibling => unrelated_sibling_ids.push(id.clone()),
                GroundTruthLabel::Unknown => unknown_ids.push(id.clone()),
                GroundTruthLabel::Affected => {}
            }
        } else {
            labels.insert(id.test_name.clone(), GroundTruthLabel::Unknown);
            unknown_ids.push(id.clone());
        }
    }

    Ok(GroundTruthReport {
        labels,
        affected_ids,
        unrelated_sibling_ids,
        unknown_ids,
        dynamic_failing_ids,
        dynamic_passing_ids,
        dynamic_probe_markers_verified,
        compiler_reference_sites,
        static_references_contained_in_dynamic_callers,
    })
}

#[allow(clippy::too_many_arguments)]
fn probe_real_selector(
    workspace_root: &Path,
    worktree_root: &Path,
    spec: &SingleBinaryEditSpec,
    before_source: &str,
    after_source: &str,
    binary_inventory: &[TestId],
    target_dir: &Path,
    env: &StableCargoEnv,
) -> Result<RealSelectorReport> {
    let check_args = vec![
        "check".to_owned(),
        "--locked".to_owned(),
        "-p".to_owned(),
        "turborepo-trace".to_owned(),
    ];
    let mut check_cmd = env.cargo_command(workspace_root);
    check_cmd
        .env("CARGO_TARGET_DIR", target_dir)
        .args(&check_args);
    let check_out = check_cmd
        .output()
        .context("failed to probe `cargo check --locked -p turborepo-trace`")?;
    let workspace_selector_stable_build = CommandProbe {
        label: "turborepo-trace stable compile probe".to_owned(),
        args: check_args,
        exit_code: check_out.status.code(),
        success: check_out.status.success(),
        diagnostic_excerpt: extract_error_lines(&String::from_utf8_lossy(&check_out.stderr), 6),
    };

    let unit_graph_args = vec![
        "test".to_owned(),
        "--workspace".to_owned(),
        "--locked".to_owned(),
        "--offline".to_owned(),
        "-Z".to_owned(),
        "unstable-options".to_owned(),
        "--unit-graph".to_owned(),
        "--manifest-path".to_owned(),
        "Cargo.toml".to_owned(),
    ];
    let mut ug_cmd = env.cargo_command(worktree_root);
    ug_cmd.args(&unit_graph_args);
    let ug_out = ug_cmd
        .output()
        .context("failed to probe Cargo `--unit-graph` on stable")?;
    let cargo_unit_graph_stable_probe = CommandProbe {
        label: "Cargo --unit-graph stable probe".to_owned(),
        args: unit_graph_args,
        exit_code: ug_out.status.code(),
        success: ug_out.status.success(),
        diagnostic_excerpt: extract_error_lines(&String::from_utf8_lossy(&ug_out.stderr), 4),
    };

    let crate_dir = Path::new(&spec.edited_file)
        .parent()
        .and_then(Path::parent)
        .ok_or_else(|| anyhow!("invalid edited_file path `{}`", spec.edited_file))?;
    let manifest_path = worktree_root.join(crate_dir).join("Cargo.toml");
    let manifest_text = fs::read_to_string(&manifest_path)
        .with_context(|| format!("failed to read `{}`", manifest_path.display()))?;

    let (is_standard_harness, function_selector) = run_real_rust_function_selector(
        &manifest_text,
        &spec.edited_file,
        before_source,
        after_source,
        |rel_path| fs::read_to_string(worktree_root.join(rel_path)).ok(),
    );

    let function_selector_alone_can_discriminate = matches!(
        &function_selector,
        FunctionSelectorOutcome::Discriminated { skip_exact, .. } if !skip_exact.is_empty()
    );

    let can_discriminate = workspace_selector_stable_build.success
        && cargo_unit_graph_stable_probe.success
        && function_selector_alone_can_discriminate;

    let effective_skip_exact: BTreeSet<String> = if can_discriminate {
        match &function_selector {
            FunctionSelectorOutcome::Discriminated { skip_exact, .. } => skip_exact.clone(),
            FunctionSelectorOutcome::FailOpen { .. } => BTreeSet::new(),
        }
    } else {
        BTreeSet::new()
    };

    let runner_filter_args = build_narrowed_libtest_args(&effective_skip_exact);

    let mut predicted_run_ids = Vec::new();
    let mut predicted_skip_ids = Vec::new();
    let mut selector_unknown_ids = Vec::new();

    if can_discriminate {
        let selected_names: BTreeSet<&str> = match &function_selector {
            FunctionSelectorOutcome::Discriminated { selected, .. } => selected
                .values()
                .flat_map(|names| names.iter().map(String::as_str))
                .collect(),
            FunctionSelectorOutcome::FailOpen { .. } => BTreeSet::new(),
        };
        for id in binary_inventory {
            if effective_skip_exact.contains(&id.test_name) {
                predicted_skip_ids.push(id.clone());
            } else {
                predicted_run_ids.push(id.clone());
                if !selected_names.contains(id.test_name.as_str()) {
                    selector_unknown_ids.push(id.clone());
                }
            }
        }
    } else {
        predicted_run_ids.extend(binary_inventory.iter().cloned());
        selector_unknown_ids.extend(binary_inventory.iter().cloned());
    }

    Ok(RealSelectorReport {
        workspace_selector_stable_build,
        cargo_unit_graph_stable_probe,
        standard_harness: is_standard_harness,
        function_selector,
        function_selector_alone_can_discriminate,
        can_discriminate,
        runner_filter_args,
        predicted_run_ids,
        predicted_skip_ids,
        selector_unknown_ids,
    })
}

pub(crate) fn run_cargo_lib_tests(
    worktree_root: &Path,
    spec: &SingleBinaryEditSpec,
    extra_args: &[String],
    target_dir: &Path,
    env: &StableCargoEnv,
) -> Result<RunnerExecutionReport> {
    let mut command_args = vec![
        "test".to_owned(),
        "--locked".to_owned(),
        "-p".to_owned(),
        spec.package.clone(),
        "--lib".to_owned(),
    ];
    command_args.extend(extra_args.iter().cloned());

    let mut cmd = env.cargo_command(worktree_root);
    cmd.env("CARGO_TARGET_DIR", target_dir).args(&command_args);
    let output = cmd
        .output()
        .context("failed to execute `cargo test --lib` runner")?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let parsed = parse_cargo_test_execution_output(&stdout).with_context(|| {
        format!(
            "runner failed to emit libtest summary (status={:?}, stderr={})",
            output.status.code(),
            String::from_utf8_lossy(&output.stderr)
        )
    })?;

    let to_id = |test_name: &String| TestId {
        repo: spec.repo_slug.clone(),
        package: spec.package.clone(),
        target_kind: spec.target_kind,
        target_source: spec.target_source.clone(),
        test_name: test_name.clone(),
    };

    let passed_ids: Vec<TestId> = parsed.passed_names.iter().map(to_id).collect();
    let failed_ids: Vec<TestId> = parsed.failed_names.iter().map(to_id).collect();
    let ignored_ids: Vec<TestId> = parsed.ignored_names.iter().map(to_id).collect();
    let executed_ids: Vec<TestId> = parsed
        .passed_names
        .iter()
        .chain(parsed.failed_names.iter())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .map(to_id)
        .collect();

    Ok(RunnerExecutionReport {
        command_args,
        exit_code: output.status.code(),
        exit_success: output.status.success(),
        executed_ids,
        passed_ids,
        failed_ids,
        ignored_ids,
        passed_count: parsed.passed_count,
        failed_count: parsed.failed_count,
        ignored_count: parsed.ignored_count,
        filtered_out_count: parsed.filtered_out_count,
    })
}

pub(crate) fn apply_unique_replacement(
    source: &str,
    needle: &str,
    replacement: &str,
    label: &str,
) -> Result<String> {
    let matches = source.matches(needle).count();
    ensure!(
        matches == 1,
        "{label}: expected anchor `{needle}` to appear once, found {matches}"
    );
    Ok(source.replacen(needle, replacement, 1))
}

fn parse_cargo_test_execution_output(stdout: &str) -> Result<ParsedExecutionOutput> {
    let mut passed_names = BTreeSet::new();
    let mut failed_names = BTreeSet::new();
    let mut ignored_names = BTreeSet::new();
    let mut summary: Option<(usize, usize, usize, usize)> = None;

    for raw_line in stdout.lines() {
        let line = raw_line.trim();
        if let Some(rest) = line.strip_prefix("test ")
            && let Some((name, outcome)) = rest.rsplit_once(" ... ")
        {
            let name = name.trim();
            let outcome = outcome.trim();
            if outcome == "ok" {
                passed_names.insert(name.to_owned());
            } else if outcome.starts_with("FAILED") {
                failed_names.insert(name.to_owned());
            } else if outcome.starts_with("ignored") {
                ignored_names.insert(name.to_owned());
            }
        } else if let Some(counts) = parse_test_result_summary(line) {
            summary = Some(counts);
        }
    }

    let (passed_count, failed_count, ignored_count, filtered_out_count) = summary
        .ok_or_else(|| anyhow!("missing `test result:` summary line in cargo test stdout"))?;

    Ok(ParsedExecutionOutput {
        passed_names,
        failed_names,
        ignored_names,
        passed_count,
        failed_count,
        ignored_count,
        filtered_out_count,
    })
}

fn parse_test_result_summary(line: &str) -> Option<(usize, usize, usize, usize)> {
    let rest = line.strip_prefix("test result: ")?;
    let (_, stats) = rest.split_once(". ")?;
    let mut passed = None;
    let mut failed = None;
    let mut ignored = None;
    let mut filtered_out = None;
    for part in stats.split(';') {
        let trimmed = part.trim();
        if let Some(n) = trimmed.strip_suffix(" passed") {
            passed = n.trim().parse().ok();
        } else if let Some(n) = trimmed.strip_suffix(" failed") {
            failed = n.trim().parse().ok();
        } else if let Some(n) = trimmed.strip_suffix(" ignored") {
            ignored = n.trim().parse().ok();
        } else if let Some(n) = trimmed.strip_suffix(" filtered out") {
            filtered_out = n.trim().parse().ok();
        }
    }
    Some((passed?, failed?, ignored?, filtered_out?))
}

fn failure_block_contains_marker(stdout: &str, test_name: &str, marker: &str) -> bool {
    let header = format!("---- {test_name} stdout ----");
    let Some(start) = stdout.find(&header) else {
        return false;
    };
    let tail = &stdout[start + header.len()..];
    let end = tail
        .find("\n---- ")
        .or_else(|| tail.find("\nfailures:"))
        .unwrap_or(tail.len());
    tail[..end].contains(marker)
}

#[derive(Deserialize)]
struct CargoCompilerMessage {
    reason: String,
    #[serde(default)]
    message: Option<RustcDiagnostic>,
}

#[derive(Deserialize)]
struct RustcDiagnostic {
    level: String,
    message: String,
    #[serde(default)]
    code: Option<RustcCode>,
    #[serde(default)]
    spans: Vec<RustcSpan>,
}

#[derive(Deserialize)]
struct RustcCode {
    code: String,
}

#[derive(Deserialize)]
struct RustcSpan {
    file_name: String,
    line_start: usize,
    is_primary: bool,
}

fn parse_compiler_reference_sites(
    stdout: &str,
    worktree_root: &Path,
    method_ident: &str,
) -> Result<Vec<CompilerReferenceSite>> {
    let mut sites = Vec::new();
    let mut file_cache: BTreeMap<String, String> = BTreeMap::new();

    for line in stdout.lines() {
        let Ok(msg) = serde_json::from_str::<CargoCompilerMessage>(line) else {
            continue;
        };
        if msg.reason != "compiler-message" {
            continue;
        }
        let Some(diag) = msg.message else {
            continue;
        };
        if diag.level != "error" || !diag.message.contains(method_ident) {
            continue;
        }
        let primary_span = diag
            .spans
            .iter()
            .find(|s| s.is_primary)
            .or_else(|| diag.spans.first());
        let Some(span) = primary_span else {
            continue;
        };
        let file = span.file_name.replace('\\', "/");
        if !file_cache.contains_key(&file)
            && let Ok(text) = fs::read_to_string(worktree_root.join(&file))
        {
            file_cache.insert(file.clone(), text);
        }
        let enclosing_fn = file_cache
            .get(&file)
            .and_then(|src| find_enclosing_fn_name(src, span.line_start));

        sites.push(CompilerReferenceSite {
            file,
            line: span.line_start,
            error_code: diag.code.map(|c| c.code),
            enclosing_fn,
            message: diag.message,
        });
    }

    Ok(sites)
}

fn find_enclosing_fn_name(source: &str, target_line_1based: usize) -> Option<String> {
    let lines: Vec<&str> = source.lines().collect();
    if target_line_1based == 0 || target_line_1based > lines.len() {
        return None;
    }
    for idx in (0..target_line_1based).rev() {
        let trimmed = lines[idx].trim_start();
        let rest = trimmed
            .strip_prefix("fn ")
            .or_else(|| trimmed.strip_prefix("pub fn "))
            .or_else(|| trimmed.strip_prefix("pub(crate) fn "))
            .or_else(|| trimmed.strip_prefix("async fn "))
            .or_else(|| trimmed.strip_prefix("pub async fn "));
        if let Some(after_fn) = rest {
            let ident: String = after_fn
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect();
            if !ident.is_empty() {
                return Some(ident);
            }
        }
    }
    None
}

pub(crate) fn extract_error_lines(stderr: &str, max_lines: usize) -> Vec<String> {
    let mut lines: Vec<String> = stderr
        .lines()
        .map(str::trim)
        .filter(|line| {
            line.starts_with("error")
                || line.starts_with("--> ")
                || line.starts_with("#![feature")
        })
        .take(max_lines)
        .map(str::to_owned)
        .collect();
    if lines.is_empty() {
        lines = stderr
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .take(max_lines)
            .map(str::to_owned)
            .collect();
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_id(name: &str) -> TestId {
        TestId {
            repo: "vercel/turborepo".to_owned(),
            package: "turborepo-spanned".to_owned(),
            target_kind: TargetKind::UnitTest,
            target_source: "src/lib.rs".to_owned(),
            test_name: name.to_owned(),
        }
    }

    #[test]
    fn real_function_selector_discriminates_minimal_single_binary_control() {
        let manifest = "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";
        let before = r#"
pub fn helper() -> u32 {
    1
}

pub fn other() -> u32 {
    2
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caller() {
        helper();
    }

    #[test]
    fn unrelated() {
        other();
    }
}
"#;
        let after = before.replace("pub fn helper() -> u32 {\n    1\n}", "pub fn helper() -> u32 {\n    2\n}");

        let (is_standard, outcome) = run_real_rust_function_selector(
            manifest,
            "crates/demo/src/lib.rs",
            before,
            &after,
            |_| None,
        );
        assert!(is_standard);
        match outcome {
            FunctionSelectorOutcome::Discriminated {
                skip_exact,
                selected,
                ..
            } => {
                assert_eq!(skip_exact, BTreeSet::from(["tests::unrelated".to_owned()]));
                assert_eq!(
                    selected.get("crates/demo/src/lib.rs"),
                    Some(&vec!["tests::caller".to_owned()])
                );
            }
            FunctionSelectorOutcome::FailOpen { stage, detail } => {
                panic!("expected control fixture to discriminate, failed open at {stage}: {detail}");
            }
        }
    }

    #[test]
    fn real_function_selector_fails_open_on_real_turborepo_spanned_lib() {
        let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(Path::parent)
            .unwrap_or_else(|| Path::new("."));
        let spec = default_turborepo_spanned_spec();
        let manifest = fs::read_to_string(
            workspace_root.join("crates/turborepo-spanned/Cargo.toml"),
        );
        let manifest = match manifest {
            Ok(text) => text,
            Err(err) => panic!("failed to read turborepo-spanned Cargo.toml: {err}"),
        };
        let before = fs::read_to_string(workspace_root.join(&spec.edited_file));
        let before = match before {
            Ok(text) => text,
            Err(err) => panic!("failed to read turborepo-spanned lib.rs: {err}"),
        };
        let after = match apply_unique_replacement(
            &before,
            &spec.benign_body_anchor,
            &spec.benign_body_replacement,
            "unit test benign edit",
        ) {
            Ok(text) => text,
            Err(err) => panic!("failed to build benign edit: {err}"),
        };

        let (is_standard, outcome) = run_real_rust_function_selector(
            &manifest,
            &spec.edited_file,
            &before,
            &after,
            |rel| fs::read_to_string(workspace_root.join(rel)).ok(),
        );
        assert!(is_standard);
        assert!(
            matches!(
                outcome,
                FunctionSelectorOutcome::FailOpen { ref stage, .. }
                    if stage == "add_with_cfg_test"
            ),
            "expected fail-open at add_with_cfg_test on real turborepo-spanned, got {outcome:?}"
        );
    }

    #[test]
    fn execution_parser_extracts_ok_failed_ignored_and_filtered_counts() {
        let sample = "\
running 3 tests
test tests::test_spanned_span_and_shared_text_shares_source_buffer ... ok
test tests::test_spanned_span_and_shared_text_missing_metadata ... FAILED
test tests::ignored_case ... ignored

test result: FAILED. 1 passed; 1 failed; 1 ignored; 0 measured; 13 filtered out; finished in 0.00s
";
        let parsed = match parse_cargo_test_execution_output(sample) {
            Ok(p) => p,
            Err(err) => panic!("parse failed: {err}"),
        };
        assert_eq!(parsed.passed_count, 1);
        assert_eq!(parsed.failed_count, 1);
        assert_eq!(parsed.ignored_count, 1);
        assert_eq!(parsed.filtered_out_count, 13);
        assert!(
            parsed
                .passed_names
                .contains("tests::test_spanned_span_and_shared_text_shares_source_buffer")
        );
        assert!(
            parsed
                .failed_names
                .contains("tests::test_spanned_span_and_shared_text_missing_metadata")
        );
        assert!(parsed.ignored_names.contains("tests::ignored_case"));
    }

    #[test]
    fn comparison_detects_misses_extras_and_unknowns() {
        let caller = test_id("tests::caller");
        let sibling = test_id("tests::sibling");
        let inventory = vec![caller.clone(), sibling.clone()];
        let gt = GroundTruthReport {
            labels: BTreeMap::from([
                ("tests::caller".to_owned(), GroundTruthLabel::Affected),
                (
                    "tests::sibling".to_owned(),
                    GroundTruthLabel::UnrelatedSibling,
                ),
            ]),
            affected_ids: vec![caller.clone()],
            unrelated_sibling_ids: vec![sibling.clone()],
            unknown_ids: vec![],
            dynamic_failing_ids: vec![caller.clone()],
            dynamic_passing_ids: vec![sibling.clone()],
            dynamic_probe_markers_verified: true,
            compiler_reference_sites: vec![],
            static_references_contained_in_dynamic_callers: true,
        };
        let dummy_probe = CommandProbe {
            label: "probe".to_owned(),
            args: vec![],
            exit_code: Some(101),
            success: false,
            diagnostic_excerpt: vec![],
        };
        let cap_probe = RunnerExecutionReport {
            command_args: vec![],
            exit_code: Some(0),
            exit_success: true,
            executed_ids: vec![caller.clone()],
            passed_ids: vec![caller.clone()],
            failed_ids: vec![],
            ignored_ids: vec![],
            passed_count: 1,
            failed_count: 0,
            ignored_count: 0,
            filtered_out_count: 1,
        };

        // Case 1: Fail-open selector -> 0 misses, 1 extra, 2 unknowns.
        let fail_open_selector = RealSelectorReport {
            workspace_selector_stable_build: dummy_probe.clone(),
            cargo_unit_graph_stable_probe: dummy_probe.clone(),
            standard_harness: true,
            function_selector: FunctionSelectorOutcome::FailOpen {
                stage: "add_with_cfg_test".to_owned(),
                detail: "failed open".to_owned(),
            },
            function_selector_alone_can_discriminate: false,
            can_discriminate: false,
            runner_filter_args: vec![],
            predicted_run_ids: inventory.clone(),
            predicted_skip_ids: vec![],
            selector_unknown_ids: inventory.clone(),
        };
        let all_ran = RunnerExecutionReport {
            command_args: vec![],
            exit_code: Some(0),
            exit_success: true,
            executed_ids: inventory.clone(),
            passed_ids: inventory.clone(),
            failed_ids: vec![],
            ignored_ids: vec![],
            passed_count: 2,
            failed_count: 0,
            ignored_count: 0,
            filtered_out_count: 0,
        };
        let cmp = compare_discrimination(&inventory, &gt, &fail_open_selector, &all_ran, &cap_probe);
        assert!(cmp.misses.is_empty());
        assert_eq!(cmp.extras, vec![sibling.clone()]);
        assert_eq!(cmp.unknowns, inventory);
        assert!(cmp.prediction_execution_mismatches.is_empty());
        assert!(!cmp.selector_can_discriminate_in_binary);
        assert!(cmp.runner_can_discriminate_in_binary);
        assert!(!cmp.end_to_end_can_discriminate_in_binary);

        // Case 2: Unsound selector drops the caller -> 1 miss detected.
        let unsound_selector = RealSelectorReport {
            workspace_selector_stable_build: CommandProbe {
                success: true,
                exit_code: Some(0),
                ..dummy_probe.clone()
            },
            cargo_unit_graph_stable_probe: CommandProbe {
                success: true,
                exit_code: Some(0),
                ..dummy_probe
            },
            standard_harness: true,
            function_selector: FunctionSelectorOutcome::Discriminated {
                skip_exact: BTreeSet::from(["tests::caller".to_owned()]),
                selected: BTreeMap::from([("src/lib.rs".to_owned(), vec!["tests::sibling".to_owned()])]),
                harness_names: None,
            },
            function_selector_alone_can_discriminate: true,
            can_discriminate: true,
            runner_filter_args: vec!["--".to_owned(), "--exact".to_owned(), "--skip=tests::caller".to_owned()],
            predicted_run_ids: vec![sibling.clone()],
            predicted_skip_ids: vec![caller.clone()],
            selector_unknown_ids: vec![],
        };
        let wrong_ran = RunnerExecutionReport {
            command_args: vec![],
            exit_code: Some(0),
            exit_success: true,
            executed_ids: vec![sibling.clone()],
            passed_ids: vec![sibling.clone()],
            failed_ids: vec![],
            ignored_ids: vec![],
            passed_count: 1,
            failed_count: 0,
            ignored_count: 0,
            filtered_out_count: 1,
        };
        let cmp = compare_discrimination(&inventory, &gt, &unsound_selector, &wrong_ran, &cap_probe);
        assert_eq!(cmp.misses, vec![caller]);
        assert_eq!(cmp.extras, vec![sibling]);
        assert!(cmp.unknowns.is_empty());
    }
}
