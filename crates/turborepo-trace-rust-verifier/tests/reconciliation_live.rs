use std::path::Path;

use turborepo_trace_rust_verifier::{
    DEFAULT_PINNED_CRATE,
    cargo_env::StableCargoEnv,
    contract::GateBlocker,
    model::TargetKind,
    reconcile::ReconciliationStatus,
    reconcile_workspace_package, run_verify,
};

fn workspace_root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .unwrap_or_else(|| Path::new("."))
}

#[test]
fn pinned_turborepo_crate_reconciles_against_independent_cargo_test_list() {
    let env = StableCargoEnv::default();
    let result = reconcile_workspace_package(
        workspace_root(),
        "vercel/turborepo",
        DEFAULT_PINNED_CRATE,
        &env,
    );
    let (report, total_workspace_crates) = match result {
        Ok(pair) => pair,
        Err(err) => panic!("live reconciliation failed: {err:#}"),
    };

    assert_eq!(report.status, ReconciliationStatus::Matched);
    assert!(report.is_clean());
    assert!(
        report.oracle_unique > 0,
        "expected non-empty pinned crate inventory"
    );
    assert_eq!(report.verifier_total, report.oracle_total);
    assert_eq!(report.verifier_unique, report.oracle_unique);
    assert!(report.missing_from_verifier.is_empty());
    assert!(report.extra_in_verifier.is_empty());
    assert!(report.verifier_duplicates.is_empty());
    assert!(report.oracle_duplicates.is_empty());
    assert!(total_workspace_crates > 1);

    // Pinned crate `turborepo-spanned` exercises unit tests, integration tests, and doctests.
    assert!(
        report
            .verifier_targets
            .iter()
            .any(|t| t.target_kind == TargetKind::UnitTest && t.test_count > 0)
    );
    assert!(
        report
            .verifier_targets
            .iter()
            .any(|t| t.target_kind == TargetKind::IntegrationTest && t.test_count > 0)
    );
    assert!(
        report
            .verifier_targets
            .iter()
            .any(|t| t.target_kind == TargetKind::Doctest)
    );
}

#[test]
fn verify_keeps_incomplete_corpus_unscored() {
    let report = match run_verify(workspace_root(), DEFAULT_PINNED_CRATE) {
        Ok(r) => r,
        Err(err) => panic!("run_verify failed: {err:#}"),
    };

    assert_eq!(report.toolchain.rustup_toolchain, "stable");
    assert!(report.toolchain.rustflags.is_empty());
    assert!(report.toolchain.rustdocflags.is_empty());
    assert_eq!(report.reconciliations.len(), 1);
    assert!(report.reconciliations[0].is_clean());

    assert!(
        !report.score_state.is_scored(),
        "incomplete corpus must stay unscored"
    );
    let blockers = report.score_state.blockers();
    assert!(
        blockers
            .iter()
            .any(|b| matches!(b, GateBlocker::IncompleteRepoCoverage { .. }))
    );
    assert!(
        blockers
            .iter()
            .any(|b| matches!(b, GateBlocker::MissingRequiredRepo { repo, .. } if repo == "vercel/next.js"))
    );
    assert!(
        blockers
            .iter()
            .any(|b| matches!(b, GateBlocker::MissingRequiredRepo { repo, .. } if repo == "vercel-labs/vpg"))
    );
}
