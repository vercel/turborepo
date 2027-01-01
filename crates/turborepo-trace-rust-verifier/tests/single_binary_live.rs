use std::path::Path;

use turborepo_trace_rust_verifier::{
    DEFAULT_PINNED_CRATE,
    cargo_env::StableCargoEnv,
    run_verify,
    single_binary::{
        FunctionSelectorOutcome, GroundTruthLabel, run_turborepo_spanned_single_binary_replay,
    },
};

fn workspace_root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .unwrap_or_else(|| Path::new("."))
}

#[test]
fn turborepo_spanned_single_binary_replay_establishes_labels_and_discriminability() {
    let env = StableCargoEnv::default();
    let report = match run_turborepo_spanned_single_binary_replay(workspace_root(), &env) {
        Ok(r) => r,
        Err(err) => panic!("single-binary replay failed: {err:#}"),
    };

    assert_eq!(report.spec.package, DEFAULT_PINNED_CRATE);
    assert_eq!(report.binary_inventory.len(), 15);

    // Independent ground truth: dynamic fault probe + compiler static reference check.
    assert!(report.ground_truth.dynamic_probe_markers_verified);
    assert!(
        report
            .ground_truth
            .static_references_contained_in_dynamic_callers
    );
    assert_eq!(report.ground_truth.affected_ids.len(), 2);
    assert_eq!(report.ground_truth.unrelated_sibling_ids.len(), 13);
    assert!(report.ground_truth.unknown_ids.is_empty());
    assert_eq!(
        report
            .ground_truth
            .labels
            .get(&report.spec.declared_caller)
            .copied(),
        Some(GroundTruthLabel::Affected)
    );
    assert_eq!(
        report
            .ground_truth
            .labels
            .get(&report.spec.declared_unrelated_sibling)
            .copied(),
        Some(GroundTruthLabel::UnrelatedSibling)
    );

    // Real selector on stable fails open across workspace build, Cargo --unit-graph, and
    // Rust function-level analysis.
    assert!(!report.selector.workspace_selector_stable_build.success);
    assert!(!report.selector.cargo_unit_graph_stable_probe.success);
    assert!(report.selector.standard_harness);
    assert!(matches!(
        report.selector.function_selector,
        FunctionSelectorOutcome::FailOpen { ref stage, .. } if stage == "add_with_cfg_test"
    ));
    assert!(!report.selector.function_selector_alone_can_discriminate);
    assert!(!report.selector.can_discriminate);
    assert!(report.selector.runner_filter_args.is_empty());

    // End-to-end execution runs all 15 tests because the selector failed open.
    assert!(report.end_to_end_runner.exit_success);
    assert_eq!(report.end_to_end_runner.passed_count, 15);
    assert_eq!(report.end_to_end_runner.failed_count, 0);
    assert_eq!(report.end_to_end_runner.filtered_out_count, 0);

    // Real Cargo/libtest runner can discriminate within the single binary using
    // `-- --exact --skip=<name>`.
    assert!(report.runner_capability_probe.exit_success);
    assert_eq!(report.runner_capability_probe.passed_count, 2);
    assert_eq!(report.runner_capability_probe.failed_count, 0);
    assert_eq!(report.runner_capability_probe.filtered_out_count, 13);

    // Comparison: 0 misses, 13 extras, 15 selector fail-open unknowns, 0 mismatches.
    assert!(report.comparison.misses.is_empty());
    assert_eq!(report.comparison.extras.len(), 13);
    assert_eq!(report.comparison.ground_truth_unknown_count, 0);
    assert_eq!(report.comparison.selector_unknown_count, 15);
    assert_eq!(report.comparison.unknowns.len(), 15);
    assert!(report.comparison.prediction_execution_mismatches.is_empty());
    assert!(!report.comparison.selector_can_discriminate_in_binary);
    assert!(
        !report
            .comparison
            .function_selector_alone_can_discriminate_in_binary
    );
    assert!(report.comparison.runner_can_discriminate_in_binary);
    assert!(!report.comparison.end_to_end_can_discriminate_in_binary);
}

#[test]
fn verify_embeds_deterministic_single_binary_replay_and_stays_unscored() {
    let report = match run_verify(workspace_root(), DEFAULT_PINNED_CRATE) {
        Ok(r) => r,
        Err(err) => panic!("run_verify failed: {err:#}"),
    };

    assert!(!report.score_state.is_scored());
    let Some(replay) = report.single_binary_replay else {
        panic!("expected run_verify on turborepo-spanned to include single_binary_replay");
    };
    assert_eq!(replay.comparison.total_tests_in_binary, 15);
    assert!(replay.comparison.misses.is_empty());
    assert_eq!(replay.comparison.extras.len(), 13);
    assert_eq!(replay.comparison.unknowns.len(), 15);
    assert!(replay.comparison.runner_can_discriminate_in_binary);
    assert!(!replay.comparison.end_to_end_can_discriminate_in_binary);
}
