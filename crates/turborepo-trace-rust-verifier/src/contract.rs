use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::{
    model::{CorpusManifest, RepoCoverage, RequiredRepo},
    reconcile::{ReconciliationReport, ReconciliationStatus},
};

/// Specific gate preventing a verification run from producing an official score.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "code", rename_all = "kebab-case")]
pub enum GateBlocker {
    MissingRequiredRepo {
        repo: String,
        reason: String,
    },
    IncompleteRepoCoverage {
        repo: String,
        covered_crates: usize,
        total_workspace_crates: usize,
    },
    MissingPinnedCommit {
        repo: String,
    },
    EmptyInventory {
        package: String,
    },
    InventoryReconciliationFailed {
        package: String,
        missing: usize,
        extra: usize,
        verifier_duplicates: usize,
        oracle_duplicates: usize,
    },
    InventoryCrateBlocked {
        package: String,
        stage: String,
        cause: String,
    },
    InventoryIncomplete {
        repo: String,
        attempted_crates: usize,
        total_workspace_crates: usize,
        unattempted_crates: usize,
        blocked_crates: usize,
        mismatch_crates: usize,
    },
    SelectionEvaluationMissing {
        reason: String,
    },
    ExecutionVerificationMissing {
        missing_paths: Vec<String>,
    },
    FalseNegativesDetected {
        count: usize,
    },
    UndocumentedExemption {
        count: usize,
    },
}

/// Verified execution paths required before a run may be scored.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionGates {
    pub cold_verified: bool,
    pub incremental_verified: bool,
    pub restored_verified: bool,
    pub actual_execution_verified: bool,
}

impl ExecutionGates {
    pub fn missing_paths(&self) -> Vec<String> {
        let mut missing = Vec::new();
        if !self.cold_verified {
            missing.push("cold".to_owned());
        }
        if !self.incremental_verified {
            missing.push("incremental".to_owned());
        }
        if !self.restored_verified {
            missing.push("restored".to_owned());
        }
        if !self.actual_execution_verified {
            missing.push("actual-execution".to_owned());
        }
        missing
    }
}

/// Selection outcome counts supplied once selector evaluation runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelectionEvaluation {
    pub total_eligible_non_affected: usize,
    pub safely_excluded: usize,
    pub documented_exemptions: usize,
    pub undocumented_exemptions: usize,
    pub false_negatives: usize,
}

/// Official metric output when every contract gate passes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScoreBreakdown {
    pub raw_safe_exclusion_rate: f64,
    pub adjusted_safe_exclusion_rate: f64,
    pub total_eligible_non_affected: usize,
    pub safely_excluded: usize,
    pub documented_exemptions: usize,
    pub false_negatives: usize,
}

/// Makes scored output unrepresentable whenever any contract gate fails or the
/// corpus is incomplete.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "kebab-case")]
pub enum ScoreState {
    Unscored { blockers: Vec<GateBlocker> },
    Scored(ScoreBreakdown),
}

impl ScoreState {
    pub fn is_scored(&self) -> bool {
        matches!(self, Self::Scored(_))
    }

    pub fn blockers(&self) -> &[GateBlocker] {
        match self {
            Self::Unscored { blockers } => blockers,
            Self::Scored(_) => &[],
        }
    }
}

/// Evaluate all verification contract gates and compute scores only if every
/// required repo, inventory reconciliation, execution path, and correctness gate
/// passed.
pub fn evaluate_contract(
    manifest: &CorpusManifest,
    reconciliations: &[ReconciliationReport],
    selection: Option<&SelectionEvaluation>,
    execution: &ExecutionGates,
) -> ScoreState {
    let mut blockers = Vec::new();

    let mut seen_repos = BTreeSet::new();
    for scope in &manifest.repos {
        seen_repos.insert(scope.repo);
        match &scope.coverage {
            RepoCoverage::Missing { reason } => {
                blockers.push(GateBlocker::MissingRequiredRepo {
                    repo: scope.repo_slug.clone(),
                    reason: reason.clone(),
                });
            }
            RepoCoverage::PinnedCrateSubset {
                crates,
                total_workspace_crates,
            } => {
                blockers.push(GateBlocker::IncompleteRepoCoverage {
                    repo: scope.repo_slug.clone(),
                    covered_crates: crates.len(),
                    total_workspace_crates: *total_workspace_crates,
                });
            }
            RepoCoverage::AllWorkspaceCrates { crate_count } => {
                if *crate_count == 0 {
                    blockers.push(GateBlocker::IncompleteRepoCoverage {
                        repo: scope.repo_slug.clone(),
                        covered_crates: 0,
                        total_workspace_crates: 0,
                    });
                }
            }
        }
        if !matches!(scope.coverage, RepoCoverage::Missing { .. }) && scope.pinned_commit.is_none()
        {
            blockers.push(GateBlocker::MissingPinnedCommit {
                repo: scope.repo_slug.clone(),
            });
        }
    }

    for required in RequiredRepo::ALL {
        if !seen_repos.contains(&required) {
            blockers.push(GateBlocker::MissingRequiredRepo {
                repo: required.slug().to_owned(),
                reason: "required repository absent from corpus manifest".to_owned(),
            });
        }
    }

    if reconciliations.is_empty() {
        blockers.push(GateBlocker::EmptyInventory {
            package: "<workspace>".to_owned(),
        });
    }

    for report in reconciliations {
        match report.status {
            ReconciliationStatus::Matched => {}
            ReconciliationStatus::EmptyInventory => {
                blockers.push(GateBlocker::EmptyInventory {
                    package: report.package.clone(),
                });
            }
            ReconciliationStatus::Mismatch => {
                blockers.push(GateBlocker::InventoryReconciliationFailed {
                    package: report.package.clone(),
                    missing: report.missing_from_verifier.len(),
                    extra: report.extra_in_verifier.len(),
                    verifier_duplicates: report.verifier_duplicates.len(),
                    oracle_duplicates: report.oracle_duplicates.len(),
                });
            }
        }
    }

    let missing_paths = execution.missing_paths();
    if !missing_paths.is_empty() {
        blockers.push(GateBlocker::ExecutionVerificationMissing { missing_paths });
    }

    let Some(eval) = selection else {
        blockers.push(GateBlocker::SelectionEvaluationMissing {
            reason: "inventory-only verification run; selector evaluation not executed".to_owned(),
        });
        return ScoreState::Unscored { blockers };
    };

    if eval.false_negatives > 0 {
        blockers.push(GateBlocker::FalseNegativesDetected {
            count: eval.false_negatives,
        });
    }
    if eval.undocumented_exemptions > 0 {
        blockers.push(GateBlocker::UndocumentedExemption {
            count: eval.undocumented_exemptions,
        });
    }
    if eval.total_eligible_non_affected == 0 {
        blockers.push(GateBlocker::EmptyInventory {
            package: "<selection-evaluation>".to_owned(),
        });
    }

    if !blockers.is_empty() {
        return ScoreState::Unscored { blockers };
    }

    let adjusted_denom = eval
        .total_eligible_non_affected
        .saturating_sub(eval.documented_exemptions);
    if adjusted_denom == 0 {
        blockers.push(GateBlocker::EmptyInventory {
            package: "<adjusted-denominator>".to_owned(),
        });
        return ScoreState::Unscored { blockers };
    }

    let raw = (eval.safely_excluded as f64 / eval.total_eligible_non_affected as f64) * 100.0;
    let adjusted = ((eval.safely_excluded.min(adjusted_denom)) as f64 / adjusted_denom as f64) * 100.0;

    ScoreState::Scored(ScoreBreakdown {
        raw_safe_exclusion_rate: raw,
        adjusted_safe_exclusion_rate: adjusted,
        total_eligible_non_affected: eval.total_eligible_non_affected,
        safely_excluded: eval.safely_excluded,
        documented_exemptions: eval.documented_exemptions,
        false_negatives: eval.false_negatives,
    })
}

/// Self-check proving the contract rejects every invalid or incomplete run as
/// unscored and only scores a complete, reconciled, zero-false-negative run.
pub fn run_contract_self_check() -> Result<(), String> {
    let complete_manifest = CorpusManifest {
        pinned_seed: 2026_0008,
        repos: RequiredRepo::ALL
            .into_iter()
            .map(|repo| crate::model::RepoScope {
                repo,
                repo_slug: repo.slug().to_owned(),
                pinned_commit: Some("0123456789abcdef".to_owned()),
                coverage: RepoCoverage::AllWorkspaceCrates { crate_count: 10 },
            })
            .collect(),
    };

    let matched_report = ReconciliationReport {
        repo: "vercel/turborepo".to_owned(),
        package: "turborepo-spanned".to_owned(),
        status: ReconciliationStatus::Matched,
        verifier_total: 31,
        verifier_unique: 31,
        oracle_total: 31,
        oracle_unique: 31,
        verifier_targets: vec![],
        oracle_targets: vec![],
        missing_from_verifier: vec![],
        extra_in_verifier: vec![],
        verifier_duplicates: vec![],
        oracle_duplicates: vec![],
        cross_target_name_collisions: vec![],
    };

    let full_exec = ExecutionGates {
        cold_verified: true,
        incremental_verified: true,
        restored_verified: true,
        actual_execution_verified: true,
    };

    let clean_eval = SelectionEvaluation {
        total_eligible_non_affected: 100,
        safely_excluded: 90,
        documented_exemptions: 10,
        undocumented_exemptions: 0,
        false_negatives: 0,
    };

    // 1. Complete, clean run produces both raw (90%) and adjusted (100%) rates.
    match evaluate_contract(
        &complete_manifest,
        std::slice::from_ref(&matched_report),
        Some(&clean_eval),
        &full_exec,
    ) {
        ScoreState::Scored(b) => {
            if (b.raw_safe_exclusion_rate - 90.0).abs() > 1e-9
                || (b.adjusted_safe_exclusion_rate - 100.0).abs() > 1e-9
            {
                return Err(format!("unexpected complete-run rates: {b:?}"));
            }
        }
        other => return Err(format!("expected Scored for complete clean run, got {other:?}")),
    }

    // 2. Incomplete corpus (1 repo subset, 2 repos missing) must stay unscored.
    let partial_manifest = CorpusManifest {
        pinned_seed: 2026_0008,
        repos: vec![crate::model::RepoScope {
            repo: RequiredRepo::Turborepo,
            repo_slug: RequiredRepo::Turborepo.slug().to_owned(),
            pinned_commit: Some("0123456789abcdef".to_owned()),
            coverage: RepoCoverage::PinnedCrateSubset {
                crates: vec!["turborepo-spanned".to_owned()],
                total_workspace_crates: 100,
            },
        }],
    };
    let partial_state = evaluate_contract(
        &partial_manifest,
        std::slice::from_ref(&matched_report),
        Some(&clean_eval),
        &full_exec,
    );
    if partial_state.is_scored() {
        return Err("incomplete corpus was illegally scored".to_owned());
    }

    // 3. Empty inventory must stay unscored.
    let empty_state = evaluate_contract(&complete_manifest, &[], Some(&clean_eval), &full_exec);
    if empty_state.is_scored() {
        return Err("empty inventory was illegally scored".to_owned());
    }

    // 4. False negative must stay unscored (correctness outranks precision).
    let fn_eval = SelectionEvaluation {
        false_negatives: 1,
        ..clean_eval
    };
    let fn_state = evaluate_contract(
        &complete_manifest,
        std::slice::from_ref(&matched_report),
        Some(&fn_eval),
        &full_exec,
    );
    if fn_state.is_scored() {
        return Err("run with false negatives was illegally scored".to_owned());
    }

    // 5. Inventory mismatch must stay unscored.
    let mismatch_report = ReconciliationReport {
        status: ReconciliationStatus::Mismatch,
        ..matched_report.clone()
    };
    let mismatch_state = evaluate_contract(
        &complete_manifest,
        &[mismatch_report],
        Some(&clean_eval),
        &full_exec,
    );
    if mismatch_state.is_scored() {
        return Err("inventory mismatch was illegally scored".to_owned());
    }

    // 6. Workspace inventory with blocked or unattempted crates must stay unscored.
    let incomplete_ws = evaluate_workspace_inventory_contract(
        &complete_manifest,
        &[matched_report.clone()],
        &[],
        &[(
            "broken-crate".to_owned(),
            "compile".to_owned(),
            "failed to compile target".to_owned(),
        )],
        1,
        10,
        "vercel/turborepo",
        Some(&clean_eval),
        &full_exec,
    );
    if incomplete_ws.is_scored() {
        return Err("incomplete/blocked workspace inventory was illegally scored".to_owned());
    }

    Ok(())
}

/// Evaluate the verification contract for a workspace-wide inventory run.
///
/// Any blocked crate, mismatched crate, unattempted crate, missing required
/// repository, or all-empty workspace forces `ScoreState::Unscored`.
#[allow(clippy::too_many_arguments)]
pub fn evaluate_workspace_inventory_contract(
    manifest: &CorpusManifest,
    matched_or_mismatch_reports: &[ReconciliationReport],
    zero_test_packages: &[String],
    blocked_packages: &[(String, String, String)],
    unattempted_crates: usize,
    total_workspace_crates: usize,
    repo_slug: &str,
    selection: Option<&SelectionEvaluation>,
    execution: &ExecutionGates,
) -> ScoreState {
    let mut extra_blockers = Vec::new();
    let attempted_crates =
        matched_or_mismatch_reports.len() + zero_test_packages.len() + blocked_packages.len();
    let mismatch_crates = matched_or_mismatch_reports
        .iter()
        .filter(|r| r.status != ReconciliationStatus::Matched)
        .count();

    if unattempted_crates > 0
        || attempted_crates < total_workspace_crates
        || !blocked_packages.is_empty()
        || mismatch_crates > 0
    {
        extra_blockers.push(GateBlocker::InventoryIncomplete {
            repo: repo_slug.to_owned(),
            attempted_crates,
            total_workspace_crates,
            unattempted_crates,
            blocked_crates: blocked_packages.len(),
            mismatch_crates,
        });
    }

    for (package, stage, cause) in blocked_packages {
        extra_blockers.push(GateBlocker::InventoryCrateBlocked {
            package: package.clone(),
            stage: stage.clone(),
            cause: cause.clone(),
        });
    }

    let base_state = evaluate_contract(
        manifest,
        matched_or_mismatch_reports,
        selection,
        execution,
    );

    match base_state {
        ScoreState::Scored(breakdown) if extra_blockers.is_empty() => ScoreState::Scored(breakdown),
        ScoreState::Scored(_) => ScoreState::Unscored {
            blockers: extra_blockers,
        },
        ScoreState::Unscored { mut blockers } => {
            blockers.extend(extra_blockers);
            ScoreState::Unscored { blockers }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contract_self_check_passes() {
        assert_eq!(run_contract_self_check(), Ok(()));
    }

    #[test]
    fn rejects_undocumented_exemptions_and_missing_execution_paths() {
        let manifest = CorpusManifest {
            pinned_seed: 1,
            repos: RequiredRepo::ALL
                .into_iter()
                .map(|repo| crate::model::RepoScope {
                    repo,
                    repo_slug: repo.slug().to_owned(),
                    pinned_commit: Some("abc".to_owned()),
                    coverage: RepoCoverage::AllWorkspaceCrates { crate_count: 1 },
                })
                .collect(),
        };
        let report = ReconciliationReport {
            repo: "vercel/turborepo".to_owned(),
            package: "demo".to_owned(),
            status: ReconciliationStatus::Matched,
            verifier_total: 1,
            verifier_unique: 1,
            oracle_total: 1,
            oracle_unique: 1,
            verifier_targets: vec![],
            oracle_targets: vec![],
            missing_from_verifier: vec![],
            extra_in_verifier: vec![],
            verifier_duplicates: vec![],
            oracle_duplicates: vec![],
            cross_target_name_collisions: vec![],
        };
        let eval = SelectionEvaluation {
            total_eligible_non_affected: 10,
            safely_excluded: 9,
            documented_exemptions: 0,
            undocumented_exemptions: 1,
            false_negatives: 0,
        };
        let exec = ExecutionGates {
            cold_verified: true,
            incremental_verified: false,
            restored_verified: true,
            actual_execution_verified: true,
        };

        let state = evaluate_contract(&manifest, &[report], Some(&eval), &exec);
        assert!(!state.is_scored());
        assert!(state
            .blockers()
            .iter()
            .any(|b| matches!(b, GateBlocker::UndocumentedExemption { count: 1 })));
        assert!(state
            .blockers()
            .iter()
            .any(|b| matches!(b, GateBlocker::ExecutionVerificationMissing { .. })));
    }
}
