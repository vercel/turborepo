pub mod cargo_env;
pub mod contract;
pub mod discovery;
pub mod model;
pub mod oracle;
pub mod reconcile;
pub mod single_binary;
pub mod toolchain_compare;
pub mod workspace_inventory;

use std::path::Path;

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::{
    cargo_env::{StableCargoEnv, git_head_commit},
    contract::{ExecutionGates, ScoreState, evaluate_contract},
    discovery::{discover_package_inventory, load_workspace_package_info},
    model::{CorpusManifest, RepoCoverage, RepoScope, RequiredRepo, ToolchainProvenance},
    oracle::run_independent_cargo_test_list,
    reconcile::{ReconciliationReport, reconcile},
    single_binary::{SingleBinaryReplayReport, run_turborepo_spanned_single_binary_replay},
    toolchain_compare::{StableVsNightlyReplayReport, run_stable_vs_nightly_spanned_replay},
};

/// Default Turborepo crate pinned for Iteration #8 real inventory reconciliation.
pub const DEFAULT_PINNED_CRATE: &str = "turborepo-spanned";

/// Deterministic seed pinned for Iteration #8 replay provenance.
pub const DEFAULT_PINNED_SEED: u64 = 2026_0008;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VerificationReport {
    pub toolchain: ToolchainProvenance,
    pub manifest: CorpusManifest,
    pub reconciliations: Vec<ReconciliationReport>,
    pub single_binary_replay: Option<SingleBinaryReplayReport>,
    pub toolchain_comparison: Option<StableVsNightlyReplayReport>,
    pub score_state: ScoreState,
}

/// Run real inventory discovery and independent `cargo test -- --list`
/// reconciliation on one pinned Turborepo workspace crate.
pub fn reconcile_workspace_package(
    workspace_root: &Path,
    repo_slug: &str,
    package_name: &str,
    env: &StableCargoEnv,
) -> Result<(ReconciliationReport, usize)> {
    let pkg = load_workspace_package_info(workspace_root, package_name, env)?;
    let discovered = discover_package_inventory(workspace_root, repo_slug, &pkg, env)?;
    let oracle = run_independent_cargo_test_list(workspace_root, repo_slug, package_name, env)?;

    let report = reconcile(
        repo_slug,
        package_name,
        &discovered.test_ids,
        discovered.targets,
        &oracle.test_ids,
        oracle.targets,
    );
    Ok((report, pkg.total_workspace_crates))
}

/// Execute the full verifier command (`verify`) for the currently pinned scope.
///
/// Runs real inventory discovery and reconciliation for the pinned Turborepo
/// crate on stable Rust with empty `RUSTFLAGS`/`RUSTDOCFLAGS`, then evaluates
/// the 3-repo contract. Because the corpus is incomplete, `score_state` stays
/// `ScoreState::Unscored` with explicit blockers.
pub fn run_verify(workspace_root: &Path, pinned_crate: &str) -> Result<VerificationReport> {
    let env = StableCargoEnv::default();
    let toolchain = env.probe_provenance(workspace_root)?;
    let pinned_commit = git_head_commit(workspace_root).ok();

    let (reconciliation, total_workspace_crates) = reconcile_workspace_package(
        workspace_root,
        RequiredRepo::Turborepo.slug(),
        pinned_crate,
        &env,
    )?;

    let manifest = CorpusManifest {
        pinned_seed: DEFAULT_PINNED_SEED,
        repos: vec![
            RepoScope {
                repo: RequiredRepo::Turborepo,
                repo_slug: RequiredRepo::Turborepo.slug().to_owned(),
                pinned_commit,
                coverage: RepoCoverage::PinnedCrateSubset {
                    crates: vec![pinned_crate.to_owned()],
                    total_workspace_crates,
                },
            },
            RepoScope {
                repo: RequiredRepo::NextJs,
                repo_slug: RequiredRepo::NextJs.slug().to_owned(),
                pinned_commit: None,
                coverage: RepoCoverage::Missing {
                    reason: "vercel/next.js checkout and workspace inventory not yet pinned"
                        .to_owned(),
                },
            },
            RepoScope {
                repo: RequiredRepo::Vpg,
                repo_slug: RequiredRepo::Vpg.slug().to_owned(),
                pinned_commit: None,
                coverage: RepoCoverage::Missing {
                    reason: "vercel-labs/vpg checkout and workspace inventory not yet pinned"
                        .to_owned(),
                },
            },
        ],
    };

    let reconciliations = vec![reconciliation];
    let single_binary_replay = if pinned_crate == DEFAULT_PINNED_CRATE {
        Some(run_turborepo_spanned_single_binary_replay(
            workspace_root,
            &env,
        )?)
    } else {
        None
    };
    let toolchain_comparison = if pinned_crate == DEFAULT_PINNED_CRATE {
        Some(run_stable_vs_nightly_spanned_replay(workspace_root, &env)?)
    } else {
        None
    };
    let execution = ExecutionGates::default();
    let score_state = evaluate_contract(&manifest, &reconciliations, None, &execution);

    Ok(VerificationReport {
        toolchain,
        manifest,
        reconciliations,
        single_binary_replay,
        toolchain_comparison,
        score_state,
    })
}
