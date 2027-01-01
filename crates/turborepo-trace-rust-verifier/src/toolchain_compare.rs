use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, anyhow, ensure};
use serde::{Deserialize, Serialize};
use syn::{Attribute, Expr, ImplItem, Item, spanned::Spanned as SynSpanned};
use turborepo_trace_lang_rust::functions::Index;

use crate::{
    cargo_env::{StableCargoEnv, ensure_success, git_head_commit},
    discovery::{discover_package_inventory, load_workspace_package_info},
    model::{TestId, ToolchainProvenance},
    single_binary::{
        CommandProbe, DiscriminationComparison, FunctionSelectorOutcome, GroundTruthLabel,
        GroundTruthReport, RealSelectorReport, RunnerExecutionReport, SingleBinaryEditSpec,
        TempWorktree, apply_unique_replacement, build_narrowed_libtest_args,
        compare_discrimination, default_turborepo_spanned_spec, establish_ground_truth,
        extract_error_lines, run_cargo_lib_tests, run_real_rust_function_selector,
    },
};

/// Pinned nightly toolchain declared by the workspace's `rust-toolchain.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PinnedToolchainSpec {
    pub source_file: String,
    pub channel: String,
}

/// Summary extracted from real `cargo test --workspace --locked --offline -Z unstable-options --unit-graph`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnitGraphSummary {
    pub version: u32,
    pub roots_count: usize,
    pub units_count: usize,
    pub packages_reaching_target_crate: usize,
    pub non_excluded_packages_reaching_target_crate: usize,
    pub target_crate_units: Vec<String>,
}

/// Non-`FileChanged` / non-`TestChanged` target selected by `turborepo-trace`
/// alongside its `turborepo_trace::why` witness.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NonFileChangedTarget {
    pub path: String,
    pub reason: String,
    pub in_workspace_cargo_selection: bool,
    pub why_witness: Option<String>,
}

/// Output captured from invoking the real `turborepo-trace` workspace selector
/// (`affected_cargo_packages` + `affected` + `why`) on pinned nightly.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceSelectorProbeOutcome {
    pub status: String,
    pub error: Option<String>,
    pub workspace_member_count: usize,
    pub excluded_packages: Vec<String>,
    pub selected_packages: BTreeMap<String, String>,
    pub selected_package_count: usize,
    pub target_package_selected_as: Option<String>,
    pub extra_packages_outside_unit_graph_reach: Vec<String>,
    pub selected_packages_with_build_rs: Vec<String>,
    pub selected_packages_rs_file_count: usize,
    pub skip_exact: BTreeSet<String>,
    pub harness_names_count: Option<usize>,
    pub source_only: bool,
    pub standalone_run_all: Option<bool>,
    pub standalone_selected_target_count: usize,
    pub non_file_changed_targets: Vec<NonFileChangedTarget>,
}

/// One ordered gate evaluated inside `crates/turborepo-trace/src/rust_functions.rs::refine`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FallbackGateStep {
    pub order: usize,
    pub code_location: String,
    pub gate: String,
    pub triggered: bool,
    pub is_first_fallback: bool,
    pub evidence: String,
}

/// One concrete rejection site inside `File::parse_with_cfg_test` / `Index::add_with_cfg_test`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AddWithCfgTestRejection {
    pub order: usize,
    pub file: String,
    pub line: usize,
    pub rule_location: String,
    pub rule: String,
    pub snippet: String,
    pub is_first_rejection: bool,
}

/// Direct diagnostic trace explaining why `Index::add_with_cfg_test` returns
/// `None` on the edited target file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AddWithCfgTestTrace {
    pub target_file: String,
    pub direct_call_returned_none: bool,
    pub first_rejection: Option<AddWithCfgTestRejection>,
    pub still_returns_none_after_removing_first_rejection: bool,
    pub subsequent_rejections: Vec<AddWithCfgTestRejection>,
}

/// Complete replay measurements for one toolchain arm (`stable` or `pinned-nightly`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolchainReplayArm {
    pub arm_label: String,
    pub rustup_home: Option<String>,
    pub toolchain: ToolchainProvenance,
    pub turborepo_trace_compile_probe: CommandProbe,
    pub cargo_unit_graph_probe: CommandProbe,
    pub unit_graph_summary: Option<UnitGraphSummary>,
    pub workspace_selector: Option<WorkspaceSelectorProbeOutcome>,
    pub standard_harness: bool,
    pub function_selector: FunctionSelectorOutcome,
    pub runner_filter_args: Vec<String>,
    pub predicted_run_ids: Vec<TestId>,
    pub predicted_skip_ids: Vec<TestId>,
    pub selector_unknown_ids: Vec<TestId>,
    pub executed_runner: RunnerExecutionReport,
    pub comparison: DiscriminationComparison,
}

/// Deterministic stable-vs-pinned-nightly replay report for the identical
/// `turborepo-spanned` single-binary edit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StableVsNightlyReplayReport {
    pub pinned_commit: Option<String>,
    pub spec: SingleBinaryEditSpec,
    pub pinned_nightly_spec: PinnedToolchainSpec,
    pub binary_inventory: Vec<TestId>,
    pub ground_truth: GroundTruthReport,
    pub stable_arm: ToolchainReplayArm,
    pub nightly_arm: Option<ToolchainReplayArm>,
    pub nightly_unavailable_reason: Option<String>,
    pub fallback_is_toolchain_only: Option<bool>,
    pub nightly_refine_fallback_trace: Vec<FallbackGateStep>,
    pub add_with_cfg_test_trace: AddWithCfgTestTrace,
}

#[derive(Debug, Deserialize)]
struct RustToolchainToml {
    toolchain: RustToolchainSection,
}

#[derive(Debug, Deserialize)]
struct RustToolchainSection {
    channel: String,
}

#[derive(Debug, Deserialize)]
struct RawUnitGraph {
    version: u32,
    roots: Vec<usize>,
    units: Vec<RawUnit>,
}

#[derive(Debug, Deserialize)]
struct RawUnit {
    pkg_id: String,
    mode: String,
    target: RawUnitTarget,
    dependencies: Vec<RawUnitDep>,
}

#[derive(Debug, Deserialize)]
struct RawUnitTarget {
    name: String,
    kind: Vec<String>,
    src_path: String,
}

#[derive(Debug, Deserialize)]
struct RawUnitDep {
    index: usize,
}

#[derive(Debug, Deserialize)]
struct RawNightlyProbeOutput {
    workspace_member_count: usize,
    excluded_packages: Vec<String>,
    affected_cargo_status: String,
    affected_cargo_error: Option<String>,
    selected_packages: BTreeMap<String, String>,
    skip_exact: BTreeSet<String>,
    harness_names_count: Option<usize>,
    source_only: bool,
    standalone_run_all: Option<bool>,
    standalone_selected_targets: Vec<RawStandaloneTarget>,
    non_file_changed_witnesses: BTreeMap<String, String>,
}

#[derive(Debug, Deserialize)]
struct RawStandaloneTarget {
    path: String,
    reason: String,
}

#[derive(Debug, Deserialize)]
struct CargoMetadataMinimal {
    packages: Vec<CargoMetadataPackage>,
}

#[derive(Debug, Deserialize)]
struct CargoMetadataPackage {
    id: String,
    name: String,
    manifest_path: String,
}

/// Read `[toolchain].channel` from `<workspace_root>/rust-toolchain.toml`.
pub fn read_pinned_nightly_toolchain(workspace_root: &Path) -> Result<PinnedToolchainSpec> {
    let path = workspace_root.join("rust-toolchain.toml");
    let text = fs::read_to_string(&path)
        .with_context(|| format!("failed to read `{}`", path.display()))?;
    let parsed: RustToolchainToml = toml::from_str(&text)
        .with_context(|| format!("failed to parse `{}`", path.display()))?;
    ensure!(
        !parsed.toolchain.channel.trim().is_empty(),
        "empty `[toolchain].channel` in `{}`",
        path.display()
    );
    Ok(PinnedToolchainSpec {
        source_file: "rust-toolchain.toml".to_owned(),
        channel: parsed.toolchain.channel,
    })
}

/// Replay the identical `turborepo-spanned` benign edit on stable vs the real
/// pinned nightly toolchain using the real Cargo `--unit-graph`.
pub fn run_stable_vs_nightly_spanned_replay(
    workspace_root: &Path,
    stable_env: &StableCargoEnv,
) -> Result<StableVsNightlyReplayReport> {
    let spec = default_turborepo_spanned_spec();
    let pinned_commit = git_head_commit(workspace_root).ok();
    let pinned_nightly_spec = read_pinned_nightly_toolchain(workspace_root)?;

    let pkg = load_workspace_package_info(workspace_root, &spec.package, stable_env)?;
    let discovered = discover_package_inventory(workspace_root, &spec.repo_slug, &pkg, stable_env)?;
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
    let nightly_target_dir = shared_target_dir.join("verifier-nightly");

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
        stable_env,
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

    let sibling_skips: BTreeSet<String> = ground_truth
        .unrelated_sibling_ids
        .iter()
        .map(|id| id.test_name.clone())
        .collect();
    let capability_filter_args = build_narrowed_libtest_args(&sibling_skips);
    let stable_capability_probe = run_cargo_lib_tests(
        worktree.path(),
        &spec,
        &capability_filter_args,
        &shared_target_dir,
        stable_env,
    )?;

    let crate_dir = Path::new(&spec.edited_file)
        .parent()
        .and_then(Path::parent)
        .ok_or_else(|| anyhow!("invalid edited_file path `{}`", spec.edited_file))?;
    let manifest_path = worktree.path().join(crate_dir).join("Cargo.toml");
    let manifest_text = fs::read_to_string(&manifest_path)
        .with_context(|| format!("failed to read `{}`", manifest_path.display()))?;

    let add_with_cfg_test_trace =
        trace_add_with_cfg_test_on_source(&spec.edited_file, &original_source, &benign_source);

    let stable_arm = run_stable_arm(
        workspace_root,
        worktree.path(),
        &spec,
        &manifest_text,
        &original_source,
        &benign_source,
        &binary_inventory,
        &ground_truth,
        &stable_capability_probe,
        &shared_target_dir,
        stable_env,
    )?;

    let nightly_env = StableCargoEnv::with_toolchain(&pinned_nightly_spec.channel);
    let (nightly_arm, nightly_unavailable_reason, nightly_refine_fallback_trace) =
        match nightly_env.probe_provenance(workspace_root) {
            Ok(nightly_provenance) => {
                let (arm, trace) = run_nightly_arm(
                    workspace_root,
                    worktree.path(),
                    &spec,
                    &manifest_text,
                    &original_source,
                    &benign_source,
                    &binary_inventory,
                    &ground_truth,
                    &nightly_provenance,
                    &nightly_target_dir,
                    &nightly_env,
                    &add_with_cfg_test_trace,
                )?;
                (Some(arm), None, trace)
            }
            Err(err) => (
                None,
                Some(format!(
                    "pinned nightly toolchain `{}` unavailable in RUSTUP_HOME={:?}: {err}",
                    pinned_nightly_spec.channel,
                    env::var("RUSTUP_HOME").ok()
                )),
                Vec::new(),
            ),
        };

    let fallback_is_toolchain_only = nightly_arm.as_ref().map(|nightly| {
        !stable_arm.comparison.end_to_end_can_discriminate_in_binary
            && nightly.comparison.end_to_end_can_discriminate_in_binary
    });

    Ok(StableVsNightlyReplayReport {
        pinned_commit,
        spec,
        pinned_nightly_spec,
        binary_inventory,
        ground_truth,
        stable_arm,
        nightly_arm,
        nightly_unavailable_reason,
        fallback_is_toolchain_only,
        nightly_refine_fallback_trace,
        add_with_cfg_test_trace,
    })
}

#[allow(clippy::too_many_arguments)]
fn run_stable_arm(
    workspace_root: &Path,
    worktree_root: &Path,
    spec: &SingleBinaryEditSpec,
    manifest_text: &str,
    original_source: &str,
    benign_source: &str,
    binary_inventory: &[TestId],
    ground_truth: &GroundTruthReport,
    capability_probe: &RunnerExecutionReport,
    target_dir: &Path,
    stable_env: &StableCargoEnv,
) -> Result<ToolchainReplayArm> {
    let toolchain = stable_env.probe_provenance(workspace_root)?;
    let turborepo_trace_compile_probe =
        probe_turborepo_trace_compile(workspace_root, target_dir, stable_env, "stable")?;
    let (cargo_unit_graph_probe, _) =
        probe_cargo_unit_graph(worktree_root, stable_env, "stable")?;

    let (standard_harness, function_selector) = run_real_rust_function_selector(
        manifest_text,
        &spec.edited_file,
        original_source,
        benign_source,
        |rel_path| fs::read_to_string(worktree_root.join(rel_path)).ok(),
    );

    let function_alone_ok = matches!(
        &function_selector,
        FunctionSelectorOutcome::Discriminated { skip_exact, .. } if !skip_exact.is_empty()
    );
    let can_discriminate = turborepo_trace_compile_probe.success
        && cargo_unit_graph_probe.success
        && function_alone_ok;

    let effective_skip_exact = if can_discriminate {
        match &function_selector {
            FunctionSelectorOutcome::Discriminated { skip_exact, .. } => skip_exact.clone(),
            FunctionSelectorOutcome::FailOpen { .. } => BTreeSet::new(),
        }
    } else {
        BTreeSet::new()
    };

    let (predicted_run_ids, predicted_skip_ids, selector_unknown_ids) =
        partition_predictions(binary_inventory, &effective_skip_exact, can_discriminate);
    let runner_filter_args = build_narrowed_libtest_args(&effective_skip_exact);
    let executed_runner = run_cargo_lib_tests(
        worktree_root,
        spec,
        &runner_filter_args,
        target_dir,
        stable_env,
    )?;

    let selector_report = RealSelectorReport {
        workspace_selector_stable_build: turborepo_trace_compile_probe.clone(),
        cargo_unit_graph_stable_probe: cargo_unit_graph_probe.clone(),
        standard_harness,
        function_selector: function_selector.clone(),
        function_selector_alone_can_discriminate: function_alone_ok,
        can_discriminate,
        runner_filter_args: runner_filter_args.clone(),
        predicted_run_ids: predicted_run_ids.clone(),
        predicted_skip_ids: predicted_skip_ids.clone(),
        selector_unknown_ids: selector_unknown_ids.clone(),
    };

    let comparison = compare_discrimination(
        binary_inventory,
        ground_truth,
        &selector_report,
        &executed_runner,
        capability_probe,
    );

    Ok(ToolchainReplayArm {
        arm_label: "stable".to_owned(),
        rustup_home: env::var("RUSTUP_HOME").ok(),
        toolchain,
        turborepo_trace_compile_probe,
        cargo_unit_graph_probe,
        unit_graph_summary: None,
        workspace_selector: None,
        standard_harness,
        function_selector,
        runner_filter_args,
        predicted_run_ids,
        predicted_skip_ids,
        selector_unknown_ids,
        executed_runner,
        comparison,
    })
}

#[allow(clippy::too_many_arguments)]
fn run_nightly_arm(
    workspace_root: &Path,
    worktree_root: &Path,
    spec: &SingleBinaryEditSpec,
    manifest_text: &str,
    original_source: &str,
    benign_source: &str,
    binary_inventory: &[TestId],
    ground_truth: &GroundTruthReport,
    nightly_provenance: &ToolchainProvenance,
    nightly_target_dir: &Path,
    nightly_env: &StableCargoEnv,
    add_with_cfg_test_trace: &AddWithCfgTestTrace,
) -> Result<(ToolchainReplayArm, Vec<FallbackGateStep>)> {
    let turborepo_trace_compile_probe = probe_turborepo_trace_compile(
        workspace_root,
        nightly_target_dir,
        nightly_env,
        "pinned-nightly",
    )?;
    let (cargo_unit_graph_probe, unit_graph_stdout) =
        probe_cargo_unit_graph(worktree_root, nightly_env, "pinned-nightly")?;

    let (standard_harness, function_selector) = run_real_rust_function_selector(
        manifest_text,
        &spec.edited_file,
        original_source,
        benign_source,
        |rel_path| fs::read_to_string(worktree_root.join(rel_path)).ok(),
    );

    let raw_probe = invoke_nightly_selector_probe(
        workspace_root,
        worktree_root,
        nightly_target_dir,
        nightly_env,
    )?;

    let metadata = load_cargo_metadata_minimal(worktree_root, nightly_env)?;
    let pkg_id_to_info: BTreeMap<String, (String, PathBuf)> = metadata
        .packages
        .into_iter()
        .filter_map(|p| {
            let manifest = PathBuf::from(&p.manifest_path);
            let dir = manifest.parent()?.to_path_buf();
            Some((p.id, (p.name, dir)))
        })
        .collect();

    let excluded_set: BTreeSet<&str> = raw_probe
        .excluded_packages
        .iter()
        .map(String::as_str)
        .collect();

    let (unit_graph_summary, ug_reaching_pkgs) = if let Some(stdout) = unit_graph_stdout.as_deref()
    {
        summarize_real_unit_graph(stdout, &pkg_id_to_info, &excluded_set, &spec.package)?
    } else {
        (None, BTreeSet::new())
    };

    let selected_pkg_names: BTreeSet<String> =
        raw_probe.selected_packages.keys().cloned().collect();
    let extra_packages_outside_unit_graph_reach: Vec<String> = selected_pkg_names
        .difference(&ug_reaching_pkgs)
        .cloned()
        .collect();

    let mut pkg_name_to_dir: BTreeMap<String, PathBuf> = BTreeMap::new();
    for (name, dir) in pkg_id_to_info.values() {
        pkg_name_to_dir.insert(name.clone(), dir.clone());
    }

    let mut selected_packages_with_build_rs = Vec::new();
    let mut selected_packages_rs_file_count = 0usize;
    for name in &selected_pkg_names {
        if let Some(dir) = pkg_name_to_dir.get(name) {
            if dir.join("build.rs").is_file() {
                selected_packages_with_build_rs.push(name.clone());
            }
            selected_packages_rs_file_count += count_rs_files_under(dir);
        }
    }

    let non_file_changed_targets: Vec<NonFileChangedTarget> = raw_probe
        .standalone_selected_targets
        .iter()
        .filter(|t| !t.reason.starts_with("FileChanged") && !t.reason.starts_with("TestChanged"))
        .map(|t| {
            let in_workspace_cargo_selection = selected_pkg_names.iter().any(|pkg_name| {
                pkg_name_to_dir.get(pkg_name).is_some_and(|dir| {
                    worktree_root.join(&t.path).starts_with(dir)
                })
            });
            NonFileChangedTarget {
                path: t.path.clone(),
                reason: t.reason.clone(),
                in_workspace_cargo_selection,
                why_witness: raw_probe.non_file_changed_witnesses.get(&t.path).cloned(),
            }
        })
        .collect();

    let workspace_selector = WorkspaceSelectorProbeOutcome {
        status: raw_probe.affected_cargo_status.clone(),
        error: raw_probe.affected_cargo_error.clone(),
        workspace_member_count: raw_probe.workspace_member_count,
        excluded_packages: raw_probe.excluded_packages.clone(),
        selected_package_count: raw_probe.selected_packages.len(),
        target_package_selected_as: raw_probe.selected_packages.get(&spec.package).cloned(),
        selected_packages: raw_probe.selected_packages.clone(),
        extra_packages_outside_unit_graph_reach,
        selected_packages_with_build_rs,
        selected_packages_rs_file_count,
        skip_exact: raw_probe.skip_exact.clone(),
        harness_names_count: raw_probe.harness_names_count,
        source_only: raw_probe.source_only,
        standalone_run_all: raw_probe.standalone_run_all,
        standalone_selected_target_count: raw_probe.standalone_selected_targets.len(),
        non_file_changed_targets,
    };

    let fallback_trace =
        build_nightly_refine_fallback_trace(&workspace_selector, add_with_cfg_test_trace);

    let can_discriminate =
        workspace_selector.status == "selected" && !workspace_selector.skip_exact.is_empty();
    let effective_skip_exact = if can_discriminate {
        workspace_selector.skip_exact.clone()
    } else {
        BTreeSet::new()
    };

    let (predicted_run_ids, predicted_skip_ids, selector_unknown_ids) =
        partition_predictions(binary_inventory, &effective_skip_exact, can_discriminate);
    let runner_filter_args = build_narrowed_libtest_args(&effective_skip_exact);

    let executed_runner = run_cargo_lib_tests(
        worktree_root,
        spec,
        &runner_filter_args,
        nightly_target_dir,
        nightly_env,
    )?;

    let sibling_skips: BTreeSet<String> = ground_truth
        .unrelated_sibling_ids
        .iter()
        .map(|id| id.test_name.clone())
        .collect();
    let capability_filter_args = build_narrowed_libtest_args(&sibling_skips);
    let nightly_capability_probe = run_cargo_lib_tests(
        worktree_root,
        spec,
        &capability_filter_args,
        nightly_target_dir,
        nightly_env,
    )?;

    let function_alone_ok = matches!(
        &function_selector,
        FunctionSelectorOutcome::Discriminated { skip_exact, .. } if !skip_exact.is_empty()
    );

    let selector_report = RealSelectorReport {
        workspace_selector_stable_build: turborepo_trace_compile_probe.clone(),
        cargo_unit_graph_stable_probe: cargo_unit_graph_probe.clone(),
        standard_harness,
        function_selector: function_selector.clone(),
        function_selector_alone_can_discriminate: function_alone_ok,
        can_discriminate,
        runner_filter_args: runner_filter_args.clone(),
        predicted_run_ids: predicted_run_ids.clone(),
        predicted_skip_ids: predicted_skip_ids.clone(),
        selector_unknown_ids: selector_unknown_ids.clone(),
    };

    let comparison = compare_discrimination(
        binary_inventory,
        ground_truth,
        &selector_report,
        &executed_runner,
        &nightly_capability_probe,
    );

    let arm = ToolchainReplayArm {
        arm_label: "pinned-nightly".to_owned(),
        rustup_home: env::var("RUSTUP_HOME").ok(),
        toolchain: nightly_provenance.clone(),
        turborepo_trace_compile_probe,
        cargo_unit_graph_probe,
        unit_graph_summary,
        workspace_selector: Some(workspace_selector),
        standard_harness,
        function_selector,
        runner_filter_args,
        predicted_run_ids,
        predicted_skip_ids,
        selector_unknown_ids,
        executed_runner,
        comparison,
    };

    Ok((arm, fallback_trace))
}

fn build_nightly_refine_fallback_trace(
    ws: &WorkspaceSelectorProbeOutcome,
    add_trace: &AddWithCfgTestTrace,
) -> Vec<FallbackGateStep> {
    let workspace_non_file_changed: Vec<&NonFileChangedTarget> = ws
        .non_file_changed_targets
        .iter()
        .filter(|t| t.in_workspace_cargo_selection)
        .collect();

    let gate1_triggered = !workspace_non_file_changed.is_empty();
    let gate1_evidence = if let Some(first) = workspace_non_file_changed.first() {
        format!(
            "selected target `{}` has reason `{}` (and `{}` is outside the Cargo unit-graph reach of turborepo-spanned); `rust_functions::refine` rejects any selected test whose reason is not `TestChanged` or `FileChanged`",
            first.path,
            first.reason,
            ws.extra_packages_outside_unit_graph_reach.join(", ")
        )
    } else {
        "all selected workspace Cargo test targets had `TestChanged` or `FileChanged` reasons"
            .to_owned()
    };

    let gate2_triggered = !ws.selected_packages_with_build_rs.is_empty();
    let gate2_evidence = if gate2_triggered {
        format!(
            "{} selected packages in `plan.harnesses(&selected)` contain `build.rs`: {} (first visited alphabetically: `{}`)",
            ws.selected_packages_with_build_rs.len(),
            ws.selected_packages_with_build_rs.join(", "),
            ws.selected_packages_with_build_rs[0]
        )
    } else {
        "no selected packages contain `build.rs`".to_owned()
    };

    let gate3_triggered = ws.selected_packages_rs_file_count >= 256;
    let gate3_evidence = format!(
        "the {} selected packages contain {} `.rs` files (cap is `seen.len() >= 256`)",
        ws.selected_package_count, ws.selected_packages_rs_file_count
    );

    let gate4_triggered = add_trace.direct_call_returned_none;
    let gate4_evidence = match &add_trace.first_rejection {
        Some(rej) => format!(
            "`Index::add_with_cfg_test` returns `None` on `{}` at line {} (`{}`: `{}`), with {} subsequent independent AST rejections in the same file",
            add_trace.target_file,
            rej.line,
            rej.rule,
            rej.snippet,
            add_trace.subsequent_rejections.len()
        ),
        None => format!(
            "`Index::add_with_cfg_test` direct_call_returned_none={}",
            add_trace.direct_call_returned_none
        ),
    };

    let raw_steps = vec![
        (
            "crates/turborepo-trace/src/rust_functions.rs:54-59",
            "selected_test_reason_must_be_test_or_file_changed",
            gate1_triggered,
            gate1_evidence,
        ),
        (
            "crates/turborepo-trace/src/rust_functions.rs:127-129",
            "selected_crate_must_have_no_build_rs_and_standard_harness",
            gate2_triggered,
            gate2_evidence,
        ),
        (
            "crates/turborepo-trace/src/rust_functions.rs:134-136",
            "module_file_count_cap_256",
            gate3_triggered,
            gate3_evidence,
        ),
        (
            "crates/turborepo-trace/src/rust_functions.rs:155-156",
            "index_add_with_cfg_test_returns_none",
            gate4_triggered,
            gate4_evidence,
        ),
    ];

    let mut first_seen = false;
    raw_steps
        .into_iter()
        .enumerate()
        .map(|(idx, (loc, gate, triggered, evidence))| {
            let is_first_fallback = triggered && !first_seen;
            if is_first_fallback {
                first_seen = true;
            }
            FallbackGateStep {
                order: idx + 1,
                code_location: loc.to_owned(),
                gate: gate.to_owned(),
                triggered,
                is_first_fallback,
                evidence,
            }
        })
        .collect()
}

/// Trace `Index::add_with_cfg_test` returning `None` on a Rust source file:
/// confirms the real `Index::add_with_cfg_test` return value, locates the exact
/// first rejection site in `File::parse_with_cfg_test`, proves whether removing
/// that first rejection alone still returns `None`, and enumerates subsequent
/// independent AST rejections in the same file.
pub fn trace_add_with_cfg_test_on_source(
    target_file: &str,
    before_source: &str,
    after_source: &str,
) -> AddWithCfgTestTrace {
    let mut index = Index::default();
    let direct_call_returned_none = index
        .add_with_cfg_test(target_file, "", after_source, Some(before_source), false)
        .is_none();

    let mut rejections = Vec::new();

    if let Some((line, raw_ident, snippet)) = find_first_raw_ident(after_source) {
        rejections.push(AddWithCfgTestRejection {
            order: 1,
            file: target_file.to_owned(),
            line,
            rule_location: "crates/turborepo-trace-lang-rust/src/functions.rs:1116-1122".to_owned(),
            rule: format!("TokKind::RawIdent (`{raw_ident}`) rejected before `syn::parse_file`"),
            snippet,
            is_first_rejection: true,
        });
    }

    let still_returns_none_after_removing_first_rejection =
        if let Some((_line, raw_ident, _snippet)) = find_first_raw_ident(after_source) {
            let stripped_ident = raw_ident.trim_start_matches("r#");
            let before_patched = before_source.replace(&raw_ident, stripped_ident);
            let after_patched = after_source.replace(&raw_ident, stripped_ident);
            let mut probe_index = Index::default();
            probe_index
                .add_with_cfg_test(
                    target_file,
                    "",
                    &after_patched,
                    Some(&before_patched),
                    false,
                )
                .is_none()
        } else {
            direct_call_returned_none
        };

    if let Ok(parsed) = syn::parse_file(after_source) {
        let lines: Vec<&str> = after_source.lines().collect();
        collect_ast_rejections(target_file, &parsed.items, &lines, &mut rejections);
    }

    for (idx, item) in rejections.iter_mut().enumerate() {
        item.order = idx + 1;
        item.is_first_rejection = idx == 0;
    }

    let first_rejection = rejections.first().cloned();
    let subsequent_rejections = if rejections.len() > 1 {
        rejections[1..].to_vec()
    } else {
        Vec::new()
    };

    AddWithCfgTestTrace {
        target_file: target_file.to_owned(),
        direct_call_returned_none,
        first_rejection,
        still_returns_none_after_removing_first_rejection,
        subsequent_rejections,
    }
}

fn find_first_raw_ident(source: &str) -> Option<(usize, String, String)> {
    let bytes = source.as_bytes();
    let mut i = 0;
    let mut line = 1usize;
    let mut in_line_comment = false;
    let mut block_comment_depth = 0usize;
    let mut in_string = false;

    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\n' {
            in_line_comment = false;
            line += 1;
            i += 1;
            continue;
        }
        if in_line_comment {
            i += 1;
            continue;
        }
        if block_comment_depth > 0 {
            if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
                block_comment_depth += 1;
                i += 2;
            } else if b == b'*' && bytes.get(i + 1) == Some(&b'/') {
                block_comment_depth -= 1;
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        if in_string {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if b == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }

        if b == b'/' && bytes.get(i + 1) == Some(&b'/') {
            in_line_comment = true;
            i += 2;
            continue;
        }
        if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            block_comment_depth = 1;
            i += 2;
            continue;
        }
        if b == b'"' {
            in_string = true;
            i += 1;
            continue;
        }

        if b == b'r'
            && bytes.get(i + 1) == Some(&b'#')
            && bytes
                .get(i + 2)
                .is_some_and(|c| c.is_ascii_alphabetic() || *c == b'_')
        {
            let prev_is_ident = i > 0
                && (bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
            if !prev_is_ident {
                let mut end = i + 2;
                while end < bytes.len()
                    && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_')
                {
                    end += 1;
                }
                let raw_ident = source[i..end].to_owned();
                let snippet = source
                    .lines()
                    .nth(line.saturating_sub(1))
                    .unwrap_or("")
                    .trim()
                    .to_owned();
                return Some((line, raw_ident, snippet));
            }
        }
        i += 1;
    }
    None
}

fn is_ordinary_attr(attr: &Attribute) -> bool {
    if attr.path().is_ident("cfg_attr") {
        type Args = syn::punctuated::Punctuated<syn::Meta, syn::Token![,]>;
        let Ok(args) = attr.parse_args_with(Args::parse_terminated) else {
            return false;
        };
        let mut iter = args.iter();
        return matches!(iter.next(), Some(syn::Meta::Path(path)) if path.is_ident("test"))
            && iter.len() > 0
            && iter.all(|arg| matches!(arg, syn::Meta::List(list) if list.path.is_ident("allow")));
    }
    if attr.path().is_ident("cfg") {
        return attr
            .parse_args::<syn::Ident>()
            .is_ok_and(|ident| ident == "test");
    }
    [
        "test",
        "ignore",
        "should_panic",
        "inline",
        "allow",
        "warn",
        "deny",
        "forbid",
        "doc",
        "must_use",
        "cold",
    ]
    .iter()
    .any(|key| attr.path().is_ident(key))
}

fn line_snippet(lines: &[&str], line_1based: usize) -> String {
    lines
        .get(line_1based.saturating_sub(1))
        .map(|s| s.trim().to_owned())
        .unwrap_or_default()
}

fn check_attrs(
    target_file: &str,
    attrs: &[Attribute],
    context: &str,
    rule_location: &str,
    lines: &[&str],
    out: &mut Vec<AddWithCfgTestRejection>,
) {
    for attr in attrs {
        if !is_ordinary_attr(attr) {
            let line = attr.span().start().line;
            let name = attr
                .path()
                .segments
                .iter()
                .map(|seg| seg.ident.to_string())
                .collect::<Vec<_>>()
                .join("::");
            out.push(AddWithCfgTestRejection {
                order: 0,
                file: target_file.to_owned(),
                line,
                rule_location: rule_location.to_owned(),
                rule: format!("non-ordinary attribute `#[{name}(...)]` on {context} rejected by `ordinary()`"),
                snippet: line_snippet(lines, line),
                is_first_rejection: false,
            });
        }
    }
}

fn collect_ast_rejections(
    target_file: &str,
    items: &[Item],
    lines: &[&str],
    out: &mut Vec<AddWithCfgTestRejection>,
) {
    for item in items {
        match item {
            Item::Const(c) => {
                if !matches!(*c.expr, Expr::Lit(_)) {
                    let line = c.const_token.span.start().line;
                    out.push(AddWithCfgTestRejection {
                        order: 0,
                        file: target_file.to_owned(),
                        line,
                        rule_location:
                            "crates/turborepo-trace-lang-rust/src/functions.rs:1298,1340"
                                .to_owned(),
                        rule: format!(
                            "non-literal `Item::Const` (`{}`) rejected (`expr` is not `Expr::Lit`)",
                            c.ident
                        ),
                        snippet: line_snippet(lines, line),
                        is_first_rejection: false,
                    });
                } else {
                    check_attrs(
                        target_file,
                        &c.attrs,
                        &format!("const `{}`", c.ident),
                        "crates/turborepo-trace-lang-rust/src/functions.rs:1053-1091,1298",
                        lines,
                        out,
                    );
                }
            }
            Item::Struct(s) => {
                check_attrs(
                    target_file,
                    &s.attrs,
                    &format!("struct `{}`", s.ident),
                    "crates/turborepo-trace-lang-rust/src/functions.rs:1053-1091,1300",
                    lines,
                    out,
                );
            }
            Item::Enum(e) => {
                check_attrs(
                    target_file,
                    &e.attrs,
                    &format!("enum `{}`", e.ident),
                    "crates/turborepo-trace-lang-rust/src/functions.rs:1053-1091,1311",
                    lines,
                    out,
                );
            }
            Item::Fn(f) => {
                check_attrs(
                    target_file,
                    &f.attrs,
                    &format!("fn `{}`", f.sig.ident),
                    "crates/turborepo-trace-lang-rust/src/functions.rs:1053-1091,1464",
                    lines,
                    out,
                );
            }
            Item::Impl(i) => {
                check_attrs(
                    target_file,
                    &i.attrs,
                    "impl block",
                    "crates/turborepo-trace-lang-rust/src/functions.rs:1053-1091,1280",
                    lines,
                    out,
                );
                for member in &i.items {
                    match member {
                        ImplItem::Fn(f) => {
                            check_attrs(
                                target_file,
                                &f.attrs,
                                &format!("method `{}`", f.sig.ident),
                                "crates/turborepo-trace-lang-rust/src/functions.rs:1053-1091,1464",
                                lines,
                                out,
                            );
                        }
                        ImplItem::Type(t) => {
                            let line = t.type_token.span.start().line;
                            out.push(AddWithCfgTestRejection {
                                order: 0,
                                file: target_file.to_owned(),
                                line,
                                rule_location:
                                    "crates/turborepo-trace-lang-rust/src/functions.rs:1288-1290"
                                        .to_owned(),
                                rule: format!(
                                    "non-fn `ImplItem::Type` (`type {}`) inside impl block rejected",
                                    t.ident
                                ),
                                snippet: line_snippet(lines, line),
                                is_first_rejection: false,
                            });
                        }
                        other => {
                            let line = other.span().start().line;
                            out.push(AddWithCfgTestRejection {
                                order: 0,
                                file: target_file.to_owned(),
                                line,
                                rule_location:
                                    "crates/turborepo-trace-lang-rust/src/functions.rs:1288-1290"
                                        .to_owned(),
                                rule: "non-fn `ImplItem` inside impl block rejected".to_owned(),
                                snippet: line_snippet(lines, line),
                                is_first_rejection: false,
                            });
                        }
                    }
                }
            }
            Item::Mod(m) => {
                check_attrs(
                    target_file,
                    &m.attrs,
                    &format!("mod `{}`", m.ident),
                    "crates/turborepo-trace-lang-rust/src/functions.rs:1053-1091,1262",
                    lines,
                    out,
                );
                if let Some((_, content)) = &m.content {
                    collect_ast_rejections(target_file, content, lines, out);
                }
            }
            _ => {}
        }
    }
}

fn partition_predictions(
    binary_inventory: &[TestId],
    effective_skip_exact: &BTreeSet<String>,
    can_discriminate: bool,
) -> (Vec<TestId>, Vec<TestId>, Vec<TestId>) {
    let mut predicted_run_ids = Vec::new();
    let mut predicted_skip_ids = Vec::new();
    let mut selector_unknown_ids = Vec::new();

    if can_discriminate {
        for id in binary_inventory {
            if effective_skip_exact.contains(&id.test_name) {
                predicted_skip_ids.push(id.clone());
            } else {
                predicted_run_ids.push(id.clone());
            }
        }
    } else {
        predicted_run_ids.extend(binary_inventory.iter().cloned());
        selector_unknown_ids.extend(binary_inventory.iter().cloned());
    }

    (predicted_run_ids, predicted_skip_ids, selector_unknown_ids)
}

fn probe_turborepo_trace_compile(
    workspace_root: &Path,
    target_dir: &Path,
    env: &StableCargoEnv,
    arm_label: &str,
) -> Result<CommandProbe> {
    let args = vec![
        "check".to_owned(),
        "--locked".to_owned(),
        "-p".to_owned(),
        "turborepo-trace".to_owned(),
    ];
    let mut cmd = env.cargo_command(workspace_root);
    cmd.env("CARGO_TARGET_DIR", target_dir).args(&args);
    let out = cmd
        .output()
        .with_context(|| format!("failed to probe `cargo check -p turborepo-trace` on {arm_label}"))?;
    Ok(CommandProbe {
        label: format!("turborepo-trace {arm_label} compile probe"),
        args,
        exit_code: out.status.code(),
        success: out.status.success(),
        diagnostic_excerpt: extract_error_lines(&String::from_utf8_lossy(&out.stderr), 6),
    })
}

fn probe_cargo_unit_graph(
    worktree_root: &Path,
    env: &StableCargoEnv,
    arm_label: &str,
) -> Result<(CommandProbe, Option<String>)> {
    let args = vec![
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
    let mut cmd = env.cargo_command(worktree_root);
    cmd.args(&args);
    let out = cmd
        .output()
        .with_context(|| format!("failed to probe Cargo `--unit-graph` on {arm_label}"))?;
    let success = out.status.success();
    let stdout = success.then(|| String::from_utf8_lossy(&out.stdout).into_owned());
    let probe = CommandProbe {
        label: format!("Cargo --unit-graph {arm_label} probe"),
        args,
        exit_code: out.status.code(),
        success,
        diagnostic_excerpt: extract_error_lines(&String::from_utf8_lossy(&out.stderr), 4),
    };
    Ok((probe, stdout))
}

fn invoke_nightly_selector_probe(
    workspace_root: &Path,
    worktree_root: &Path,
    nightly_target_dir: &Path,
    nightly_env: &StableCargoEnv,
) -> Result<RawNightlyProbeOutput> {
    let mut build_cmd = nightly_env.cargo_command(workspace_root);
    build_cmd
        .env("CARGO_TARGET_DIR", nightly_target_dir)
        .args([
            "build",
            "--locked",
            "-p",
            "turborepo-trace-rust-verifier",
            "--features",
            "nightly-selector",
            "--bin",
            "nightly_selector_probe",
        ]);
    let build_out = build_cmd
        .output()
        .context("failed to build `nightly_selector_probe` on pinned nightly")?;
    ensure_success(&build_out, "cargo build nightly_selector_probe")?;

    let bin_path = nightly_target_dir
        .join("debug")
        .join("nightly_selector_probe");
    ensure!(
        bin_path.is_file(),
        "expected nightly probe binary at `{}`",
        bin_path.display()
    );

    let mut run_cmd = std::process::Command::new(&bin_path);
    run_cmd
        .current_dir(worktree_root)
        .args(["--worktree"])
        .arg(worktree_root)
        .args(["--base", "HEAD"]);
    nightly_env.apply(&mut run_cmd);

    let run_out = run_cmd
        .output()
        .context("failed to run `nightly_selector_probe`")?;
    ensure_success(&run_out, "nightly_selector_probe")?;

    serde_json::from_slice(&run_out.stdout)
        .context("failed to parse JSON output from `nightly_selector_probe`")
}

fn load_cargo_metadata_minimal(
    worktree_root: &Path,
    env: &StableCargoEnv,
) -> Result<CargoMetadataMinimal> {
    let out = env
        .cargo_command(worktree_root)
        .args([
            "metadata",
            "--format-version",
            "1",
            "--no-deps",
            "--offline",
        ])
        .output()
        .context("failed to invoke `cargo metadata --no-deps --offline`")?;
    ensure_success(&out, "cargo metadata")?;
    serde_json::from_slice(&out.stdout).context("failed to parse `cargo metadata` JSON")
}

fn summarize_real_unit_graph(
    unit_graph_json: &str,
    pkg_id_to_info: &BTreeMap<String, (String, PathBuf)>,
    excluded_set: &BTreeSet<&str>,
    target_package: &str,
) -> Result<(Option<UnitGraphSummary>, BTreeSet<String>)> {
    let graph: RawUnitGraph =
        serde_json::from_str(unit_graph_json).context("failed to parse real Cargo unit graph")?;

    let mut target_unit_indices = BTreeSet::new();
    let mut target_crate_units = Vec::new();
    for (idx, unit) in graph.units.iter().enumerate() {
        if let Some((pkg_name, _)) = pkg_id_to_info.get(&unit.pkg_id)
            && pkg_name == target_package
        {
            target_unit_indices.insert(idx);
            target_crate_units.push(format!(
                "unit#{idx} mode={} kind=[{}] name={} src={}",
                unit.mode,
                unit.target.kind.join(","),
                unit.target.name,
                unit.target.src_path
            ));
        }
    }

    let mut reaching_pkgs = BTreeSet::new();
    for &root_idx in &graph.roots {
        if reaches_any(&graph.units, root_idx, &target_unit_indices)
            && let Some(unit) = graph.units.get(root_idx)
            && let Some((pkg_name, _)) = pkg_id_to_info.get(&unit.pkg_id)
        {
            reaching_pkgs.insert(pkg_name.clone());
        }
    }

    let non_excluded_reaching: BTreeSet<String> = reaching_pkgs
        .iter()
        .filter(|name| !excluded_set.contains(name.as_str()))
        .cloned()
        .collect();

    let summary = UnitGraphSummary {
        version: graph.version,
        roots_count: graph.roots.len(),
        units_count: graph.units.len(),
        packages_reaching_target_crate: reaching_pkgs.len(),
        non_excluded_packages_reaching_target_crate: non_excluded_reaching.len(),
        target_crate_units,
    };

    Ok((Some(summary), non_excluded_reaching))
}

fn reaches_any(units: &[RawUnit], start: usize, targets: &BTreeSet<usize>) -> bool {
    let mut seen = BTreeSet::new();
    let mut stack = vec![start];
    while let Some(idx) = stack.pop() {
        if !seen.insert(idx) {
            continue;
        }
        if targets.contains(&idx) {
            return true;
        }
        if let Some(unit) = units.get(idx) {
            for dep in &unit.dependencies {
                stack.push(dep.index);
            }
        }
    }
    false
}

fn count_rs_files_under(dir: &Path) -> usize {
    let mut count = 0usize;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(cur) = stack.pop() {
        let Ok(entries) = fs::read_dir(&cur) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                if path.file_name().is_some_and(|n| n == "target") {
                    continue;
                }
                stack.push(path);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                count += 1;
            }
        }
    }
    count
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn traces_raw_ident_first_rejection_and_subsequent_ast_rejections_on_real_spanned() {
        let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(Path::parent)
            .unwrap_or_else(|| Path::new("."));
        let spec = default_turborepo_spanned_spec();
        let before = match fs::read_to_string(workspace_root.join(&spec.edited_file)) {
            Ok(text) => text,
            Err(err) => panic!("failed to read `{}`: {err}", spec.edited_file),
        };
        let after = match apply_unique_replacement(
            &before,
            &spec.benign_body_anchor,
            &spec.benign_body_replacement,
            "test benign edit",
        ) {
            Ok(text) => text,
            Err(err) => panic!("failed to build benign edit: {err}"),
        };

        let trace = trace_add_with_cfg_test_on_source(&spec.edited_file, &before, &after);
        assert!(trace.direct_call_returned_none);
        assert!(trace.still_returns_none_after_removing_first_rejection);

        let Some(first) = trace.first_rejection else {
            panic!("expected first rejection for turborepo-spanned/src/lib.rs");
        };
        assert_eq!(first.line, 21);
        assert!(first.is_first_rejection);
        assert!(first.rule.contains("TokKind::RawIdent"));
        assert!(first.rule.contains("r#gen"));
        assert!(first.snippet.contains("r#gen::SchemaGenerator"));

        assert!(
            trace
                .subsequent_rejections
                .iter()
                .any(|r| r.rule.contains("Item::Const") && r.rule.contains("TURBO_SITE")),
            "expected TURBO_SITE non-literal const rejection"
        );
        assert!(
            trace
                .subsequent_rejections
                .iter()
                .any(|r| r.rule.contains("derive") && r.rule.contains("ParseDiagnostic")),
            "expected #[derive] rejection on ParseDiagnostic"
        );
        assert!(
            trace
                .subsequent_rejections
                .iter()
                .any(|r| r.rule.contains("ImplItem::Type")),
            "expected ImplItem::Type rejection"
        );
        assert!(
            trace
                .subsequent_rejections
                .iter()
                .any(|r| r.rule.contains("test_case")),
            "expected #[test_case] attribute rejection"
        );
    }

    #[test]
    fn reads_pinned_nightly_channel_from_workspace_rust_toolchain_toml() {
        let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(Path::parent)
            .unwrap_or_else(|| Path::new("."));
        let spec = match read_pinned_nightly_toolchain(workspace_root) {
            Ok(s) => s,
            Err(err) => panic!("failed to read rust-toolchain.toml: {err:#}"),
        };
        assert_eq!(spec.source_file, "rust-toolchain.toml");
        assert!(
            spec.channel.starts_with("nightly-"),
            "expected nightly channel in rust-toolchain.toml, got `{}`",
            spec.channel
        );
    }
}
