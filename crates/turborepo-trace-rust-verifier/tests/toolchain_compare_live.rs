use std::path::Path;

use turborepo_trace_rust_verifier::{
    DEFAULT_PINNED_CRATE,
    cargo_env::StableCargoEnv,
    single_binary::FunctionSelectorOutcome,
    toolchain_compare::run_stable_vs_nightly_spanned_replay,
};

fn workspace_root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .unwrap_or_else(|| Path::new("."))
}

#[test]
fn stable_vs_pinned_nightly_replay_proves_spanned_fallback_is_not_toolchain_only() {
    let stable_env = StableCargoEnv::default();
    let report = match run_stable_vs_nightly_spanned_replay(workspace_root(), &stable_env) {
        Ok(r) => r,
        Err(err) => panic!("stable-vs-nightly replay failed: {err:#}"),
    };

    assert_eq!(report.spec.package, DEFAULT_PINNED_CRATE);
    assert_eq!(report.binary_inventory.len(), 15);
    assert_eq!(report.ground_truth.affected_ids.len(), 2);
    assert_eq!(report.ground_truth.unrelated_sibling_ids.len(), 13);
    assert!(report.ground_truth.unknown_ids.is_empty());

    // Stable arm: compile & --unit-graph fail, function selector fails open -> 15/15 executed.
    assert!(!report.stable_arm.turborepo_trace_compile_probe.success);
    assert!(!report.stable_arm.cargo_unit_graph_probe.success);
    assert_eq!(report.stable_arm.comparison.executed_count, 15);
    assert!(report.stable_arm.comparison.misses.is_empty());
    assert_eq!(report.stable_arm.comparison.extras.len(), 13);
    assert_eq!(report.stable_arm.comparison.unknowns.len(), 15);
    assert!(
        report
            .stable_arm
            .comparison
            .prediction_execution_mismatches
            .is_empty()
    );

    // Index::add_with_cfg_test root cause trace: first rejection is r#gen RawIdent on line 21,
    // and removing r#gen alone still returns None due to subsequent AST rejections.
    assert!(report.add_with_cfg_test_trace.direct_call_returned_none);
    assert!(
        report
            .add_with_cfg_test_trace
            .still_returns_none_after_removing_first_rejection
    );
    let Some(first_rej) = report.add_with_cfg_test_trace.first_rejection.as_ref() else {
        panic!("expected first rejection in add_with_cfg_test_trace");
    };
    assert_eq!(first_rej.line, 21);
    assert!(first_rej.rule.contains("TokKind::RawIdent"));
    assert!(!report.add_with_cfg_test_trace.subsequent_rejections.is_empty());

    // Pinned nightly arm: when installed in RUSTUP_HOME, real Cargo --unit-graph and
    // turborepo-trace both succeed at workspace level, yet skip_exact is still empty -> 15/15.
    if let Some(nightly) = report.nightly_arm.as_ref() {
        assert_eq!(report.fallback_is_toolchain_only, Some(false));
        assert!(nightly.turborepo_trace_compile_probe.success);
        assert!(nightly.cargo_unit_graph_probe.success);
        assert!(nightly.unit_graph_summary.is_some());

        let Some(ws) = nightly.workspace_selector.as_ref() else {
            panic!("expected workspace_selector output on nightly arm");
        };
        assert_eq!(ws.status, "selected");
        assert!(ws.selected_packages.contains_key(DEFAULT_PINNED_CRATE));
        assert!(ws.skip_exact.is_empty());
        assert!(ws.harness_names_count.is_none());

        assert!(matches!(
            nightly.function_selector,
            FunctionSelectorOutcome::FailOpen { ref stage, .. } if stage == "add_with_cfg_test"
        ));

        assert_eq!(nightly.comparison.executed_count, 15);
        assert!(nightly.comparison.misses.is_empty());
        assert_eq!(nightly.comparison.extras.len(), 13);
        assert_eq!(nightly.comparison.unknowns.len(), 15);
        assert!(nightly.comparison.prediction_execution_mismatches.is_empty());
        assert!(!nightly.comparison.end_to_end_can_discriminate_in_binary);
        assert!(nightly.comparison.runner_can_discriminate_in_binary);

        let first_fallback = report
            .nightly_refine_fallback_trace
            .iter()
            .find(|step| step.is_first_fallback);
        let Some(first_fallback) = first_fallback else {
            panic!("expected a first fallback step in nightly_refine_fallback_trace");
        };
        assert_eq!(
            first_fallback.gate,
            "selected_test_reason_must_be_test_or_file_changed"
        );
    } else {
        assert!(report.nightly_unavailable_reason.is_some());
    }
}
