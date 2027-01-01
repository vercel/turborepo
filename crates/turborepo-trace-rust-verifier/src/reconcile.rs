use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::model::{TargetSummary, TestId};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DuplicateId {
    pub id: TestId,
    pub occurrences: usize,
}

/// Same `test_name` appearing across distinct Cargo harnesses inside one package.
///
/// Not an inventory error on its own, because Cargo isolates each harness binary,
/// but critical metadata for selectors emitting shared `libtest --exact --skip=...`
/// filters.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CrossTargetNameCollision {
    pub package: String,
    pub test_name: String,
    pub target_sources: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ReconciliationStatus {
    Matched,
    Mismatch,
    EmptyInventory,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReconciliationReport {
    pub repo: String,
    pub package: String,
    pub status: ReconciliationStatus,
    pub verifier_total: usize,
    pub verifier_unique: usize,
    pub oracle_total: usize,
    pub oracle_unique: usize,
    pub verifier_targets: Vec<TargetSummary>,
    pub oracle_targets: Vec<TargetSummary>,
    pub missing_from_verifier: Vec<TestId>,
    pub extra_in_verifier: Vec<TestId>,
    pub verifier_duplicates: Vec<DuplicateId>,
    pub oracle_duplicates: Vec<DuplicateId>,
    pub cross_target_name_collisions: Vec<CrossTargetNameCollision>,
}

impl ReconciliationReport {
    pub fn is_clean(&self) -> bool {
        self.status == ReconciliationStatus::Matched
    }
}

/// Reconcile verifier-discovered test IDs against an independent `cargo test -- --list`
/// oracle. Detects missing IDs, unexpected extra IDs, duplicate IDs in either stream,
/// empty inventories, and cross-target test name collisions.
pub fn reconcile(
    repo: impl Into<String>,
    package: impl Into<String>,
    verifier_ids: &[TestId],
    verifier_targets: Vec<TargetSummary>,
    oracle_ids: &[TestId],
    oracle_targets: Vec<TargetSummary>,
) -> ReconciliationReport {
    let repo = repo.into();
    let package = package.into();

    let (verifier_set, verifier_duplicates) = count_and_find_duplicates(verifier_ids);
    let (oracle_set, oracle_duplicates) = count_and_find_duplicates(oracle_ids);

    let missing_from_verifier: Vec<TestId> =
        oracle_set.difference(&verifier_set).cloned().collect();
    let extra_in_verifier: Vec<TestId> = verifier_set.difference(&oracle_set).cloned().collect();

    let cross_target_name_collisions = find_cross_target_collisions(&oracle_set);

    let status = if oracle_set.is_empty() && verifier_set.is_empty() {
        ReconciliationStatus::EmptyInventory
    } else if missing_from_verifier.is_empty()
        && extra_in_verifier.is_empty()
        && verifier_duplicates.is_empty()
        && oracle_duplicates.is_empty()
    {
        ReconciliationStatus::Matched
    } else {
        ReconciliationStatus::Mismatch
    };

    ReconciliationReport {
        repo,
        package,
        status,
        verifier_total: verifier_ids.len(),
        verifier_unique: verifier_set.len(),
        oracle_total: oracle_ids.len(),
        oracle_unique: oracle_set.len(),
        verifier_targets,
        oracle_targets,
        missing_from_verifier,
        extra_in_verifier,
        verifier_duplicates,
        oracle_duplicates,
        cross_target_name_collisions,
    }
}

fn count_and_find_duplicates(ids: &[TestId]) -> (BTreeSet<TestId>, Vec<DuplicateId>) {
    let mut counts: BTreeMap<&TestId, usize> = BTreeMap::new();
    for id in ids {
        *counts.entry(id).or_insert(0) += 1;
    }

    let mut unique = BTreeSet::new();
    let mut duplicates = Vec::new();
    for (id, occurrences) in counts {
        unique.insert(id.clone());
        if occurrences > 1 {
            duplicates.push(DuplicateId {
                id: id.clone(),
                occurrences,
            });
        }
    }
    (unique, duplicates)
}

fn find_cross_target_collisions(ids: &BTreeSet<TestId>) -> Vec<CrossTargetNameCollision> {
    let mut by_pkg_and_name: BTreeMap<(&str, &str), BTreeSet<&str>> = BTreeMap::new();
    for id in ids {
        by_pkg_and_name
            .entry((id.package.as_str(), id.test_name.as_str()))
            .or_default()
            .insert(id.target_source.as_str());
    }

    by_pkg_and_name
        .into_iter()
        .filter(|(_, targets)| targets.len() > 1)
        .map(|((package, test_name), targets)| CrossTargetNameCollision {
            package: package.to_owned(),
            test_name: test_name.to_owned(),
            target_sources: targets.into_iter().map(str::to_owned).collect(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::TargetKind;

    fn test_id(target_kind: TargetKind, target_source: &str, test_name: &str) -> TestId {
        TestId {
            repo: "vercel/turborepo".to_owned(),
            package: "demo".to_owned(),
            target_kind,
            target_source: target_source.to_owned(),
            test_name: test_name.to_owned(),
        }
    }

    #[test]
    fn exact_match_passes_reconciliation() {
        let ids = vec![
            test_id(TargetKind::UnitTest, "src/lib.rs", "tests::a"),
            test_id(TargetKind::IntegrationTest, "tests/it.rs", "b"),
        ];
        let report = reconcile("vercel/turborepo", "demo", &ids, vec![], &ids, vec![]);
        assert_eq!(report.status, ReconciliationStatus::Matched);
        assert!(report.is_clean());
        assert_eq!(report.verifier_unique, 2);
        assert_eq!(report.oracle_unique, 2);
        assert!(report.missing_from_verifier.is_empty());
        assert!(report.extra_in_verifier.is_empty());
        assert!(report.verifier_duplicates.is_empty());
        assert!(report.oracle_duplicates.is_empty());
    }

    #[test]
    fn detects_missing_and_extra_ids() {
        let a = test_id(TargetKind::UnitTest, "src/lib.rs", "tests::a");
        let b = test_id(TargetKind::UnitTest, "src/lib.rs", "tests::b");
        let c = test_id(TargetKind::UnitTest, "src/lib.rs", "tests::c");

        let report = reconcile(
            "vercel/turborepo",
            "demo",
            &[a.clone(), c.clone()],
            vec![],
            &[a, b.clone()],
            vec![],
        );
        assert_eq!(report.status, ReconciliationStatus::Mismatch);
        assert_eq!(report.missing_from_verifier, vec![b]);
        assert_eq!(report.extra_in_verifier, vec![c]);
    }

    #[test]
    fn detects_duplicate_verifier_and_oracle_ids() {
        let a = test_id(TargetKind::UnitTest, "src/lib.rs", "tests::a");
        let b = test_id(TargetKind::UnitTest, "src/lib.rs", "tests::b");

        let report = reconcile(
            "vercel/turborepo",
            "demo",
            &[a.clone(), a.clone(), b.clone()],
            vec![],
            &[a.clone(), b.clone(), b.clone()],
            vec![],
        );
        assert_eq!(report.status, ReconciliationStatus::Mismatch);
        assert_eq!(report.verifier_total, 3);
        assert_eq!(report.verifier_unique, 2);
        assert_eq!(
            report.verifier_duplicates,
            vec![DuplicateId {
                id: a,
                occurrences: 2
            }]
        );
        assert_eq!(
            report.oracle_duplicates,
            vec![DuplicateId {
                id: b,
                occurrences: 2
            }]
        );
    }

    #[test]
    fn rejects_empty_inventory() {
        let report = reconcile("vercel/turborepo", "demo", &[], vec![], &[], vec![]);
        assert_eq!(report.status, ReconciliationStatus::EmptyInventory);
        assert!(!report.is_clean());
    }

    #[test]
    fn flags_cross_target_name_collisions_without_conflating_ids() {
        let lib_t = test_id(TargetKind::UnitTest, "src/lib.rs", "smoke");
        let int_t = test_id(TargetKind::IntegrationTest, "tests/it.rs", "smoke");
        let ids = vec![lib_t, int_t];

        let report = reconcile("vercel/turborepo", "demo", &ids, vec![], &ids, vec![]);
        assert_eq!(report.status, ReconciliationStatus::Matched);
        assert_eq!(report.verifier_unique, 2);
        assert_eq!(report.cross_target_name_collisions.len(), 1);
        assert_eq!(report.cross_target_name_collisions[0].test_name, "smoke");
        assert_eq!(
            report.cross_target_name_collisions[0].target_sources,
            vec!["src/lib.rs".to_owned(), "tests/it.rs".to_owned()]
        );
    }
}
