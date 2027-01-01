use std::{fs, path::Path};

use turborepo_trace_rust_verifier::{
    DEFAULT_PINNED_CRATE,
    cargo_env::{StableCargoEnv, ensure_success},
    contract::GateBlocker,
    model::TargetKind,
    workspace_inventory::{
        CrateInventoryOutcome, FailureStage, WorkspaceInventoryConfig, run_workspace_inventory,
    },
};

fn workspace_root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .unwrap_or_else(|| Path::new("."))
}

fn write_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap_or_else(|e| panic!("mkdir {}: {e}", parent.display()));
    }
    fs::write(path, content).unwrap_or_else(|e| panic!("write {}: {e}", path.display()));
}

fn init_locked_workspace(root: &Path, env: &StableCargoEnv) {
    let out = env
        .cargo_command(root)
        .arg("generate-lockfile")
        .output()
        .unwrap_or_else(|e| panic!("failed to run cargo generate-lockfile: {e}"));
    ensure_success(&out, "cargo generate-lockfile")
        .unwrap_or_else(|e| panic!("generate-lockfile failed: {e:#}"));
}

#[test]
fn batch_inventory_reconciles_duplicate_names_across_targets_and_packages_and_resumes_checkpoints() {
    let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("tempdir failed: {e}"));
    let root = dir.path();

    write_file(
        &root.join("Cargo.toml"),
        r#"[workspace]
members = ["crates/dup-crate", "crates/peer-crate"]
resolver = "2"
"#,
    );

    write_file(
        &root.join("crates/dup-crate/Cargo.toml"),
        r#"[package]
name = "dup-crate"
version = "0.1.0"
edition = "2024"
"#,
    );
    write_file(
        &root.join("crates/dup-crate/src/lib.rs"),
        r#"#[cfg(test)]
mod tests {
    #[test]
    fn duplicate_case() {}
}
"#,
    );
    write_file(
        &root.join("crates/dup-crate/src/main.rs"),
        r#"fn main() {}

#[cfg(test)]
mod tests {
    #[test]
    fn duplicate_case() {}
}
"#,
    );
    write_file(
        &root.join("crates/dup-crate/tests/it.rs"),
        r#"mod tests {
    #[test]
    fn duplicate_case() {}
}
"#,
    );

    write_file(
        &root.join("crates/peer-crate/Cargo.toml"),
        r#"[package]
name = "peer-crate"
version = "0.1.0"
edition = "2024"
"#,
    );
    write_file(
        &root.join("crates/peer-crate/src/lib.rs"),
        r#"/// ```
/// assert_eq!(peer_crate::value(), 1);
/// ```
pub fn value() -> usize {
    1
}

#[cfg(test)]
mod tests {
    #[test]
    fn duplicate_case() {
        assert_eq!(super::value(), 1);
    }
}
"#,
    );

    let env = StableCargoEnv::default();
    init_locked_workspace(root, &env);

    let checkpoint_path = root.join("inventory-checkpoint.json");

    // Bounded first run: 1 batch of 1 crate leaves the second crate Unattempted.
    let bounded_cfg = WorkspaceInventoryConfig {
        repo_slug: "test/dup-workspace".to_owned(),
        batch_size: 1,
        max_batches: Some(1),
        max_crates: None,
        time_budget_secs: None,
        checkpoint_path: Some(checkpoint_path.clone()),
        package_filter: vec![],
    };
    let partial = run_workspace_inventory(root, &bounded_cfg, &env)
        .unwrap_or_else(|e| panic!("bounded workspace inventory failed: {e:#}"));
    assert!(!partial.complete);
    assert_eq!(partial.counts.total_workspace_crates, 2);
    assert_eq!(partial.counts.matched_crates, 1);
    assert_eq!(partial.counts.unattempted_crates, 1);
    assert!(!partial.score_state.is_scored());
    assert!(
        partial
            .score_state
            .blockers()
            .iter()
            .any(|b| matches!(b, GateBlocker::InventoryIncomplete { unattempted_crates: 1, .. }))
    );

    // Resume from checkpoint: only the remaining unattempted crate runs.
    let resume_cfg = WorkspaceInventoryConfig {
        max_batches: None,
        batch_size: 2,
        ..bounded_cfg
    };
    let resumed = run_workspace_inventory(root, &resume_cfg, &env)
        .unwrap_or_else(|e| panic!("resumed workspace inventory failed: {e:#}"));
    assert!(resumed.complete);
    assert_eq!(resumed.batches_completed, 1);
    assert_eq!(resumed.counts.matched_crates, 2);
    assert_eq!(resumed.counts.blocked_crates, 0);
    assert_eq!(resumed.counts.unattempted_crates, 0);
    assert_eq!(resumed.counts.total_verified_test_ids, 5);
    assert_eq!(resumed.counts.total_cross_target_name_collisions, 1);
    assert!(!resumed.score_state.is_scored());

    let dup_rec = resumed
        .crates
        .iter()
        .find(|c| c.package == "dup-crate")
        .unwrap_or_else(|| panic!("missing dup-crate record"));
    assert_eq!(dup_rec.declared_targets.len(), 3);
    match &dup_rec.outcome {
        CrateInventoryOutcome::Matched { report } => {
            assert_eq!(report.verifier_unique, 3);
            assert_eq!(report.oracle_unique, 3);
            assert_eq!(report.cross_target_name_collisions.len(), 1);
            assert_eq!(
                report.cross_target_name_collisions[0].test_name,
                "tests::duplicate_case"
            );
            assert_eq!(
                report.cross_target_name_collisions[0].target_sources,
                vec!["src/lib.rs", "src/main.rs", "tests/it.rs"]
            );
        }
        other => panic!("expected Matched for dup-crate, got {other:?}"),
    }

    let peer_rec = resumed
        .crates
        .iter()
        .find(|c| c.package == "peer-crate")
        .unwrap_or_else(|| panic!("missing peer-crate record"));
    match &peer_rec.outcome {
        CrateInventoryOutcome::Matched { report } => {
            assert_eq!(report.verifier_unique, 2);
            assert_eq!(report.oracle_unique, 2);
            assert!(
                report
                    .oracle_targets
                    .iter()
                    .any(|t| t.target_kind == TargetKind::Doctest && t.test_count == 1)
            );
        }
        other => panic!("expected Matched for peer-crate, got {other:?}"),
    }
}

#[test]
fn batch_inventory_isolates_failed_target_without_blocking_healthy_peer_in_same_batch() {
    let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("tempdir failed: {e}"));
    let root = dir.path();

    write_file(
        &root.join("Cargo.toml"),
        r#"[workspace]
members = ["crates/broken-crate", "crates/healthy-crate"]
resolver = "2"
"#,
    );

    write_file(
        &root.join("crates/broken-crate/Cargo.toml"),
        r#"[package]
name = "broken-crate"
version = "0.1.0"
edition = "2024"
"#,
    );
    write_file(
        &root.join("crates/broken-crate/src/lib.rs"),
        r#"#[cfg(test)]
mod tests {
    #[test]
    fn unit_ok() {}
}
"#,
    );
    write_file(
        &root.join("crates/broken-crate/tests/broken_target.rs"),
        r#"#[test]
fn fails_to_compile() {
    let _x = nonexistent_symbol_for_verifier_test;
}
"#,
    );

    write_file(
        &root.join("crates/healthy-crate/Cargo.toml"),
        r#"[package]
name = "healthy-crate"
version = "0.1.0"
edition = "2024"
"#,
    );
    write_file(
        &root.join("crates/healthy-crate/src/lib.rs"),
        r#"#[cfg(test)]
mod tests {
    #[test]
    fn healthy_ok() {}
}
"#,
    );

    let env = StableCargoEnv::default();
    init_locked_workspace(root, &env);

    let cfg = WorkspaceInventoryConfig {
        repo_slug: "test/failed-target-workspace".to_owned(),
        batch_size: 2,
        ..WorkspaceInventoryConfig::default()
    };
    let report = run_workspace_inventory(root, &cfg, &env)
        .unwrap_or_else(|e| panic!("workspace inventory failed: {e:#}"));

    assert!(!report.complete);
    assert_eq!(report.counts.total_workspace_crates, 2);
    assert_eq!(report.counts.attempted_crates, 2);
    assert_eq!(report.counts.matched_crates, 1);
    assert_eq!(report.counts.blocked_crates, 1);
    assert_eq!(report.counts.unattempted_crates, 0);
    assert!(!report.score_state.is_scored());
    assert!(report.score_state.blockers().iter().any(|b| matches!(
        b,
        GateBlocker::InventoryCrateBlocked { package, stage, .. }
            if package == "broken-crate" && stage == "compile"
    )));

    let healthy = report
        .crates
        .iter()
        .find(|c| c.package == "healthy-crate")
        .unwrap_or_else(|| panic!("missing healthy-crate"));
    assert!(matches!(
        healthy.outcome,
        CrateInventoryOutcome::Matched { .. }
    ));

    let broken = report
        .crates
        .iter()
        .find(|c| c.package == "broken-crate")
        .unwrap_or_else(|| panic!("missing broken-crate"));
    match &broken.outcome {
        CrateInventoryOutcome::Blocked {
            stage,
            failed_targets,
            cause,
        } => {
            assert_eq!(*stage, FailureStage::Compile);
            assert!(
                failed_targets
                    .iter()
                    .any(|t| t.target_source == "tests/broken_target.rs"
                        && t.target_kind == Some(TargetKind::IntegrationTest)),
                "expected tests/broken_target.rs in failed_targets, got {failed_targets:?}"
            );
            assert!(
                cause.contains("tests/broken_target.rs"),
                "expected cause to name failing target, got {cause}"
            );
        }
        other => panic!("expected Blocked for broken-crate, got {other:?}"),
    }
}

#[test]
fn workspace_inventory_reconciles_turborepo_spanned_31_of_31() {
    let env = StableCargoEnv::default();
    let cfg = WorkspaceInventoryConfig {
        package_filter: vec![DEFAULT_PINNED_CRATE.to_owned()],
        batch_size: 1,
        ..WorkspaceInventoryConfig::default()
    };
    let report = run_workspace_inventory(workspace_root(), &cfg, &env)
        .unwrap_or_else(|e| panic!("spanned workspace inventory failed: {e:#}"));

    assert!(report.counts.total_workspace_crates > 1);
    assert_eq!(report.counts.selected_crates, 1);
    assert_eq!(report.counts.matched_crates, 1);
    assert_eq!(report.counts.blocked_crates, 0);
    assert_eq!(report.counts.total_verified_test_ids, 31);
    assert!(!report.complete);
    assert!(!report.score_state.is_scored());

    let rec = &report.crates[0];
    assert_eq!(rec.package, DEFAULT_PINNED_CRATE);
    assert!(
        rec.declared_targets
            .iter()
            .any(|t| t.target_source == "src/lib.rs" && t.target_kind == Some(TargetKind::UnitTest))
    );
    assert!(rec.declared_targets.iter().any(|t| {
        t.target_source == "tests/diagnostic_checker/main.rs"
            && t.target_kind == Some(TargetKind::IntegrationTest)
    }));
    match &rec.outcome {
        CrateInventoryOutcome::Matched { report } => {
            assert_eq!(report.verifier_total, 31);
            assert_eq!(report.verifier_unique, 31);
            assert_eq!(report.oracle_total, 31);
            assert_eq!(report.oracle_unique, 31);
            assert!(report.missing_from_verifier.is_empty());
            assert!(report.extra_in_verifier.is_empty());
            assert!(report.verifier_duplicates.is_empty());
            assert!(report.oracle_duplicates.is_empty());
        }
        other => panic!("expected Matched 31/31 for turborepo-spanned, got {other:?}"),
    }
}
