use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    time::Instant,
};

use anyhow::{Context, Result, anyhow, ensure};
use serde::{Deserialize, Serialize};

use crate::{
    DEFAULT_PINNED_SEED,
    cargo_env::{StableCargoEnv, git_head_commit},
    contract::{ExecutionGates, ScoreState, evaluate_workspace_inventory_contract},
    discovery::{
        CompiledTestTarget, DeclaredCargoTarget, WorkspacePackageInfo,
        discover_package_from_compiled_targets, extract_compiler_errors_for_package,
        load_workspace_packages, parse_compiler_artifacts, parse_compiler_artifacts_for_packages,
    },
    model::{
        CorpusManifest, RepoCoverage, RepoScope, RequiredRepo, TargetKind, TargetSummary,
        ToolchainProvenance,
    },
    oracle::parse_cargo_test_list,
    reconcile::{ReconciliationReport, ReconciliationStatus, reconcile},
};

pub const DEFAULT_BATCH_SIZE: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FailureStage {
    Compile,
    TargetList,
    DoctestList,
    OracleList,
    OracleParse,
    TargetParity,
}

impl FailureStage {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Compile => "compile",
            Self::TargetList => "target-list",
            Self::DoctestList => "doctest-list",
            Self::OracleList => "oracle-list",
            Self::OracleParse => "oracle-parse",
            Self::TargetParity => "target-parity",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailedTarget {
    pub target_kind: Option<TargetKind>,
    pub target_name: String,
    pub target_source: String,
    pub stage: FailureStage,
    pub cause: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "kebab-case")]
pub enum CrateInventoryOutcome {
    Matched {
        report: ReconciliationReport,
    },
    ZeroTests {
        report: ReconciliationReport,
    },
    Mismatch {
        report: ReconciliationReport,
    },
    Blocked {
        stage: FailureStage,
        failed_targets: Vec<FailedTarget>,
        cause: String,
    },
    Unattempted {
        reason: String,
    },
}

impl CrateInventoryOutcome {
    pub fn is_terminal(&self) -> bool {
        !matches!(self, Self::Unattempted { .. })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CrateInventoryRecord {
    pub package: String,
    pub manifest_dir: String,
    pub declared_targets: Vec<DeclaredCargoTarget>,
    pub outcome: CrateInventoryOutcome,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceInventoryCounts {
    pub total_workspace_crates: usize,
    pub selected_crates: usize,
    pub attempted_crates: usize,
    pub matched_crates: usize,
    pub zero_test_crates: usize,
    pub mismatch_crates: usize,
    pub blocked_crates: usize,
    pub unattempted_crates: usize,
    pub total_declared_targets: usize,
    pub total_verified_test_ids: usize,
    pub total_cross_target_name_collisions: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceInventoryConfig {
    pub repo_slug: String,
    pub batch_size: usize,
    pub max_batches: Option<usize>,
    pub max_crates: Option<usize>,
    pub time_budget_secs: Option<u64>,
    pub checkpoint_path: Option<PathBuf>,
    pub package_filter: Vec<String>,
}

impl Default for WorkspaceInventoryConfig {
    fn default() -> Self {
        Self {
            repo_slug: RequiredRepo::Turborepo.slug().to_owned(),
            batch_size: DEFAULT_BATCH_SIZE,
            max_batches: None,
            max_crates: None,
            time_budget_secs: None,
            checkpoint_path: None,
            package_filter: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkspaceInventoryReport {
    pub repo_slug: String,
    pub pinned_commit: Option<String>,
    pub toolchain: ToolchainProvenance,
    pub batch_size: usize,
    pub batches_completed: usize,
    pub elapsed_secs: u64,
    pub complete: bool,
    pub counts: WorkspaceInventoryCounts,
    pub crates: Vec<CrateInventoryRecord>,
    pub score_state: ScoreState,
}

/// Enumerate all Cargo workspace packages and targets, reconcile target-qualified
/// test IDs in bounded batches against independent `cargo test -- --list` listings,
/// checkpoint counts after each batch, and evaluate the verification contract.
pub fn run_workspace_inventory(
    workspace_root: &Path,
    config: &WorkspaceInventoryConfig,
    env: &StableCargoEnv,
) -> Result<WorkspaceInventoryReport> {
    ensure!(config.batch_size > 0, "batch_size must be at least 1");

    let started = Instant::now();
    let toolchain = env.probe_provenance(workspace_root)?;
    let pinned_commit = git_head_commit(workspace_root).ok();
    let all_packages = load_workspace_packages(workspace_root, env)?;
    let total_workspace_crates = all_packages.len();

    let filter_set: BTreeSet<&str> = config.package_filter.iter().map(String::as_str).collect();
    let selected_packages: Vec<WorkspacePackageInfo> = if filter_set.is_empty() {
        all_packages
    } else {
        let filtered: Vec<WorkspacePackageInfo> = all_packages
            .into_iter()
            .filter(|p| filter_set.contains(p.package_name.as_str()))
            .collect();
        for requested in &filter_set {
            if !filtered.iter().any(|p| p.package_name == *requested) {
                return Err(anyhow!(
                    "requested package `{requested}` not found in workspace metadata"
                ));
            }
        }
        filtered
    };

    let mut restored_outcomes = if let Some(path) = &config.checkpoint_path {
        load_checkpoint_outcomes(path, &config.repo_slug, pinned_commit.as_deref())?
    } else {
        BTreeMap::new()
    };

    let mut records: Vec<CrateInventoryRecord> = selected_packages
        .iter()
        .map(|pkg| {
            let outcome = restored_outcomes
                .remove(&pkg.package_name)
                .unwrap_or_else(|| CrateInventoryOutcome::Unattempted {
                    reason: "pending".to_owned(),
                });
            CrateInventoryRecord {
                package: pkg.package_name.clone(),
                manifest_dir: relative_manifest_dir(workspace_root, &pkg.manifest_dir),
                declared_targets: pkg.targets.clone(),
                outcome,
            }
        })
        .collect();

    let mut pending_indices: Vec<usize> = records
        .iter()
        .enumerate()
        .filter(|(_, r)| !r.outcome.is_terminal())
        .map(|(idx, _)| idx)
        .collect();

    if let Some(max_crates) = config.max_crates
        && pending_indices.len() > max_crates
    {
        for &idx in &pending_indices[max_crates..] {
            records[idx].outcome = CrateInventoryOutcome::Unattempted {
                reason: format!("max-crates limit ({max_crates}) reached"),
            };
        }
        pending_indices.truncate(max_crates);
    }

    let mut batches_completed = 0usize;
    let total_batches = pending_indices.len().div_ceil(config.batch_size);

    for (batch_idx, index_chunk) in pending_indices.chunks(config.batch_size).enumerate() {
        if let Some(max_batches) = config.max_batches
            && batches_completed >= max_batches
        {
            mark_unattempted(
                &mut records,
                &pending_indices[batch_idx * config.batch_size..],
                &format!("max-batches limit ({max_batches}) reached"),
            );
            break;
        }
        if time_budget_exceeded(started, config.time_budget_secs) {
            mark_unattempted(
                &mut records,
                &pending_indices[batch_idx * config.batch_size..],
                &format!(
                    "time-budget-secs ({}) reached",
                    config.time_budget_secs.unwrap_or(0)
                ),
            );
            break;
        }

        let batch_pkgs: Vec<WorkspacePackageInfo> = index_chunk
            .iter()
            .map(|&idx| selected_packages[idx].clone())
            .collect();

        if batch_pkgs.len() > 1 {
            match compile_batch(workspace_root, &batch_pkgs, env) {
                Ok(compiled_by_pkg) => {
                    for (pos, &record_idx) in index_chunk.iter().enumerate() {
                        if time_budget_exceeded(started, config.time_budget_secs) {
                            let reason = format!(
                                "time-budget-secs ({}) reached",
                                config.time_budget_secs.unwrap_or(0)
                            );
                            mark_unattempted(&mut records, &index_chunk[pos..], &reason);
                            let next_start =
                                ((batch_idx + 1) * config.batch_size).min(pending_indices.len());
                            mark_unattempted(&mut records, &pending_indices[next_start..], &reason);
                            break;
                        }
                        let pkg = &selected_packages[record_idx];
                        let compiled = compiled_by_pkg
                            .get(&pkg.package_name)
                            .map(Vec::as_slice)
                            .unwrap_or(&[]);
                        records[record_idx].outcome = reconcile_compiled_package(
                            workspace_root,
                            &config.repo_slug,
                            pkg,
                            compiled,
                            env,
                        );
                    }
                }
                Err(_) => {
                    // Isolate failing crate(s) while letting healthy crates in the
                    // batch reuse already-compiled dependencies and reconcile cleanly.
                    for (pos, &record_idx) in index_chunk.iter().enumerate() {
                        if time_budget_exceeded(started, config.time_budget_secs) {
                            let reason = format!(
                                "time-budget-secs ({}) reached",
                                config.time_budget_secs.unwrap_or(0)
                            );
                            mark_unattempted(&mut records, &index_chunk[pos..], &reason);
                            let next_start =
                                ((batch_idx + 1) * config.batch_size).min(pending_indices.len());
                            mark_unattempted(&mut records, &pending_indices[next_start..], &reason);
                            break;
                        }
                        let pkg = &selected_packages[record_idx];
                        records[record_idx].outcome = compile_and_reconcile_single_package(
                            workspace_root,
                            &config.repo_slug,
                            pkg,
                            env,
                        );
                    }
                }
            }
        } else if let Some(&record_idx) = index_chunk.first() {
            let pkg = &selected_packages[record_idx];
            records[record_idx].outcome =
                compile_and_reconcile_single_package(workspace_root, &config.repo_slug, pkg, env);
        }

        batches_completed += 1;

        let report = build_report(
            config,
            pinned_commit.clone(),
            toolchain.clone(),
            batches_completed,
            started.elapsed().as_secs(),
            total_workspace_crates,
            records.clone(),
        );
        if let Some(path) = &config.checkpoint_path {
            write_checkpoint_atomic(path, &report)?;
        }
        emit_progress_line(batch_idx + 1, total_batches, &report);
    }

    // Ensure no crate remains labeled "pending" if a loop broke early.
    for rec in &mut records {
        if let CrateInventoryOutcome::Unattempted { reason } = &mut rec.outcome
            && reason == "pending"
        {
            *reason = "run bound reached before crate was attempted".to_owned();
        }
    }

    let report = build_report(
        config,
        pinned_commit,
        toolchain,
        batches_completed,
        started.elapsed().as_secs(),
        total_workspace_crates,
        records,
    );
    if let Some(path) = &config.checkpoint_path {
        write_checkpoint_atomic(path, &report)?;
    }

    Ok(report)
}

fn compile_batch(
    workspace_root: &Path,
    packages: &[WorkspacePackageInfo],
    env: &StableCargoEnv,
) -> Result<BTreeMap<String, Vec<CompiledTestTarget>>> {
    let mut cmd = env.cargo_command(workspace_root);
    cmd.args(["test", "--locked", "--no-run", "--message-format=json"]);
    for pkg in packages {
        cmd.arg("-p").arg(&pkg.package_name);
    }
    let output = cmd
        .output()
        .context("failed to run batch `cargo test --no-run --message-format=json`")?;
    if !output.status.success() {
        return Err(anyhow!(
            "batch compile exited with {:?}",
            output.status.code()
        ));
    }
    let stdout = String::from_utf8(output.stdout)
        .context("batch `cargo test --no-run --message-format=json` emitted non-UTF-8 stdout")?;
    parse_compiler_artifacts_for_packages(&stdout, packages)
}

fn compile_and_reconcile_single_package(
    workspace_root: &Path,
    repo_slug: &str,
    pkg: &WorkspacePackageInfo,
    env: &StableCargoEnv,
) -> CrateInventoryOutcome {
    let output = match env
        .cargo_command(workspace_root)
        .args([
            "test",
            "--locked",
            "-p",
            &pkg.package_name,
            "--no-run",
            "--message-format=json",
        ])
        .output()
    {
        Ok(out) => out,
        Err(err) => {
            return CrateInventoryOutcome::Blocked {
                stage: FailureStage::Compile,
                failed_targets: vec![],
                cause: format!("failed to spawn `cargo test --no-run`: {err}"),
            };
        }
    };

    let stdout_lossy = String::from_utf8_lossy(&output.stdout);
    if !output.status.success() {
        let target_errors = extract_compiler_errors_for_package(
            &stdout_lossy,
            &pkg.package_id,
            &pkg.manifest_dir,
        );
        let failed_targets: Vec<FailedTarget> = target_errors
            .into_iter()
            .map(|e| FailedTarget {
                target_kind: e.target_kind,
                target_name: e.target_name,
                target_source: e.target_source,
                stage: FailureStage::Compile,
                cause: e.message,
            })
            .collect();
        let cause = if !failed_targets.is_empty() {
            failed_targets
                .iter()
                .take(3)
                .map(|t| format!("{} ({}): {}", t.target_source, t.target_name, t.cause))
                .collect::<Vec<_>>()
                .join("; ")
        } else {
            compact_stderr(&output.stderr, &output.stdout)
        };
        return CrateInventoryOutcome::Blocked {
            stage: FailureStage::Compile,
            failed_targets,
            cause: truncate_cause(cause),
        };
    }

    let compiled_targets =
        match parse_compiler_artifacts(&stdout_lossy, &pkg.package_id, &pkg.manifest_dir) {
            Ok(targets) => targets,
            Err(err) => {
                return CrateInventoryOutcome::Blocked {
                    stage: FailureStage::Compile,
                    failed_targets: vec![],
                    cause: truncate_cause(format!(
                        "failed to parse compiler-artifact JSON: {err:#}"
                    )),
                };
            }
        };

    reconcile_compiled_package(workspace_root, repo_slug, pkg, &compiled_targets, env)
}

fn reconcile_compiled_package(
    workspace_root: &Path,
    repo_slug: &str,
    pkg: &WorkspacePackageInfo,
    compiled_targets: &[CompiledTestTarget],
    env: &StableCargoEnv,
) -> CrateInventoryOutcome {
    let discovered = match discover_package_from_compiled_targets(
        workspace_root,
        repo_slug,
        pkg,
        compiled_targets,
        env,
    ) {
        Ok(inv) => inv,
        Err(failures) => {
            let stage = if failures.iter().all(|f| f.is_doctest) {
                FailureStage::DoctestList
            } else {
                FailureStage::TargetList
            };
            let failed_targets: Vec<FailedTarget> = failures
                .into_iter()
                .map(|f| FailedTarget {
                    target_kind: Some(f.target_kind),
                    target_name: f.target_name,
                    target_source: f.target_source,
                    stage: if f.is_doctest {
                        FailureStage::DoctestList
                    } else {
                        FailureStage::TargetList
                    },
                    cause: f.cause,
                })
                .collect();
            let cause = failed_targets
                .iter()
                .take(3)
                .map(|t| format!("{}: {}", t.target_source, t.cause))
                .collect::<Vec<_>>()
                .join("; ");
            return CrateInventoryOutcome::Blocked {
                stage,
                failed_targets,
                cause: truncate_cause(cause),
            };
        }
    };

    let oracle_output = match env
        .cargo_command(workspace_root)
        .args(["test", "--locked", "-p", &pkg.package_name, "--", "--list"])
        .output()
    {
        Ok(out) => out,
        Err(err) => {
            return CrateInventoryOutcome::Blocked {
                stage: FailureStage::OracleList,
                failed_targets: vec![],
                cause: truncate_cause(format!(
                    "failed to spawn independent `cargo test -- --list`: {err}"
                )),
            };
        }
    };

    if !oracle_output.status.success() {
        return CrateInventoryOutcome::Blocked {
            stage: FailureStage::OracleList,
            failed_targets: vec![],
            cause: truncate_cause(format!(
                "`cargo test --locked -p {} -- --list` exited with {:?}: {}",
                pkg.package_name,
                oracle_output.status.code(),
                compact_stderr(&oracle_output.stderr, &oracle_output.stdout)
            )),
        };
    }

    let oracle_stdout = match String::from_utf8(oracle_output.stdout) {
        Ok(s) => s,
        Err(err) => {
            return CrateInventoryOutcome::Blocked {
                stage: FailureStage::OracleParse,
                failed_targets: vec![],
                cause: truncate_cause(format!(
                    "`cargo test -- --list` emitted non-UTF-8 stdout: {err}"
                )),
            };
        }
    };
    let oracle_stderr = match String::from_utf8(oracle_output.stderr) {
        Ok(s) => s,
        Err(err) => {
            return CrateInventoryOutcome::Blocked {
                stage: FailureStage::OracleParse,
                failed_targets: vec![],
                cause: truncate_cause(format!(
                    "`cargo test -- --list` emitted non-UTF-8 stderr: {err}"
                )),
            };
        }
    };

    let oracle = match parse_cargo_test_list(
        repo_slug,
        &pkg.package_name,
        &oracle_stdout,
        &oracle_stderr,
    ) {
        Ok(inv) => inv,
        Err(err) => {
            return CrateInventoryOutcome::Blocked {
                stage: FailureStage::OracleParse,
                failed_targets: vec![],
                cause: truncate_cause(format!(
                    "failed to parse independent `cargo test -- --list` output: {err}"
                )),
            };
        }
    };

    let report = reconcile(
        repo_slug,
        &pkg.package_name,
        &discovered.test_ids,
        discovered.targets,
        &oracle.test_ids,
        oracle.targets,
    );
    reconcile_package_outcome(report)
}

/// Pure classification of a reconciled package report, enforcing target parity
/// across verifier and independent Cargo oracle harnesses.
pub fn reconcile_package_outcome(report: ReconciliationReport) -> CrateInventoryOutcome {
    let parity_failures = check_target_parity(&report.verifier_targets, &report.oracle_targets);
    if !parity_failures.is_empty() {
        let cause = parity_failures
            .iter()
            .take(3)
            .map(|t| format!("{}: {}", t.target_source, t.cause))
            .collect::<Vec<_>>()
            .join("; ");
        return CrateInventoryOutcome::Blocked {
            stage: FailureStage::TargetParity,
            failed_targets: parity_failures,
            cause: truncate_cause(cause),
        };
    }

    match report.status {
        ReconciliationStatus::Matched => CrateInventoryOutcome::Matched { report },
        ReconciliationStatus::EmptyInventory => CrateInventoryOutcome::ZeroTests { report },
        ReconciliationStatus::Mismatch => CrateInventoryOutcome::Mismatch { report },
    }
}

pub fn check_target_parity(
    verifier_targets: &[TargetSummary],
    oracle_targets: &[TargetSummary],
) -> Vec<FailedTarget> {
    let v_set: BTreeSet<(TargetKind, &str)> = verifier_targets
        .iter()
        .map(|t| (t.target_kind, t.target_source.as_str()))
        .collect();
    let o_set: BTreeSet<(TargetKind, &str)> = oracle_targets
        .iter()
        .map(|t| (t.target_kind, t.target_source.as_str()))
        .collect();

    let mut failures = Vec::new();
    for (kind, src) in o_set.difference(&v_set) {
        failures.push(FailedTarget {
            target_kind: Some(*kind),
            target_name: (*src).to_owned(),
            target_source: (*src).to_owned(),
            stage: FailureStage::TargetParity,
            cause: "target listed by Cargo oracle was missing from verifier discovery".to_owned(),
        });
    }
    for (kind, src) in v_set.difference(&o_set) {
        failures.push(FailedTarget {
            target_kind: Some(*kind),
            target_name: (*src).to_owned(),
            target_source: (*src).to_owned(),
            stage: FailureStage::TargetParity,
            cause: "target discovered by verifier was absent from Cargo oracle listing".to_owned(),
        });
    }
    failures
}

pub fn summarize_counts(
    total_workspace_crates: usize,
    records: &[CrateInventoryRecord],
) -> WorkspaceInventoryCounts {
    let mut counts = WorkspaceInventoryCounts {
        total_workspace_crates,
        selected_crates: records.len(),
        ..WorkspaceInventoryCounts::default()
    };

    for rec in records {
        counts.total_declared_targets += rec.declared_targets.len();
        match &rec.outcome {
            CrateInventoryOutcome::Matched { report } => {
                counts.attempted_crates += 1;
                counts.matched_crates += 1;
                counts.total_verified_test_ids += report.oracle_unique;
                counts.total_cross_target_name_collisions +=
                    report.cross_target_name_collisions.len();
            }
            CrateInventoryOutcome::ZeroTests { report } => {
                counts.attempted_crates += 1;
                counts.zero_test_crates += 1;
                counts.total_verified_test_ids += report.oracle_unique;
            }
            CrateInventoryOutcome::Mismatch { report } => {
                counts.attempted_crates += 1;
                counts.mismatch_crates += 1;
                counts.total_cross_target_name_collisions +=
                    report.cross_target_name_collisions.len();
            }
            CrateInventoryOutcome::Blocked { .. } => {
                counts.attempted_crates += 1;
                counts.blocked_crates += 1;
            }
            CrateInventoryOutcome::Unattempted { .. } => {
                counts.unattempted_crates += 1;
            }
        }
    }

    counts
}

fn build_report(
    config: &WorkspaceInventoryConfig,
    pinned_commit: Option<String>,
    toolchain: ToolchainProvenance,
    batches_completed: usize,
    elapsed_secs: u64,
    total_workspace_crates: usize,
    crates: Vec<CrateInventoryRecord>,
) -> WorkspaceInventoryReport {
    let counts = summarize_counts(total_workspace_crates, &crates);
    let complete = counts.attempted_crates == total_workspace_crates
        && counts.unattempted_crates == 0
        && counts.blocked_crates == 0
        && counts.mismatch_crates == 0
        && counts.total_verified_test_ids > 0;

    let covered_crates: Vec<String> = crates
        .iter()
        .filter(|r| {
            matches!(
                r.outcome,
                CrateInventoryOutcome::Matched { .. } | CrateInventoryOutcome::ZeroTests { .. }
            )
        })
        .map(|r| r.package.clone())
        .collect();

    let repo_coverage = if complete {
        RepoCoverage::AllWorkspaceCrates {
            crate_count: total_workspace_crates,
        }
    } else {
        RepoCoverage::PinnedCrateSubset {
            crates: covered_crates,
            total_workspace_crates,
        }
    };

    let manifest = CorpusManifest {
        pinned_seed: DEFAULT_PINNED_SEED,
        repos: vec![
            RepoScope {
                repo: RequiredRepo::Turborepo,
                repo_slug: config.repo_slug.clone(),
                pinned_commit: pinned_commit.clone(),
                coverage: repo_coverage,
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

    let mut matched_or_mismatch = Vec::new();
    let mut zero_test_packages = Vec::new();
    let mut blocked_packages = Vec::new();

    for rec in &crates {
        match &rec.outcome {
            CrateInventoryOutcome::Matched { report }
            | CrateInventoryOutcome::Mismatch { report } => {
                matched_or_mismatch.push(report.clone());
            }
            CrateInventoryOutcome::ZeroTests { .. } => {
                zero_test_packages.push(rec.package.clone());
            }
            CrateInventoryOutcome::Blocked { stage, cause, .. } => {
                blocked_packages.push((
                    rec.package.clone(),
                    stage.as_str().to_owned(),
                    cause.clone(),
                ));
            }
            CrateInventoryOutcome::Unattempted { .. } => {}
        }
    }

    let total_unattempted = total_workspace_crates.saturating_sub(counts.attempted_crates);
    let score_state = evaluate_workspace_inventory_contract(
        &manifest,
        &matched_or_mismatch,
        &zero_test_packages,
        &blocked_packages,
        total_unattempted,
        total_workspace_crates,
        &config.repo_slug,
        None,
        &ExecutionGates::default(),
    );

    WorkspaceInventoryReport {
        repo_slug: config.repo_slug.clone(),
        pinned_commit,
        toolchain,
        batch_size: config.batch_size,
        batches_completed,
        elapsed_secs,
        complete,
        counts,
        crates,
        score_state,
    }
}

fn load_checkpoint_outcomes(
    path: &Path,
    repo_slug: &str,
    pinned_commit: Option<&str>,
) -> Result<BTreeMap<String, CrateInventoryOutcome>> {
    if !path.is_file() {
        return Ok(BTreeMap::new());
    }
    let raw = fs::read_to_string(path)
        .with_context(|| format!("failed to read checkpoint file `{}`", path.display()))?;
    let saved: WorkspaceInventoryReport = serde_json::from_str(&raw)
        .with_context(|| format!("failed to parse checkpoint JSON `{}`", path.display()))?;
    if saved.repo_slug != repo_slug || saved.pinned_commit.as_deref() != pinned_commit {
        return Ok(BTreeMap::new());
    }
    let mut restored = BTreeMap::new();
    for rec in saved.crates {
        if rec.outcome.is_terminal() {
            restored.insert(rec.package, rec.outcome);
        }
    }
    Ok(restored)
}

pub fn write_checkpoint_atomic(path: &Path, report: &WorkspaceInventoryReport) -> Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create checkpoint dir `{}`", parent.display()))?;
    }
    let tmp_name = format!(
        "{}.tmp.{}",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("checkpoint.json"),
        std::process::id()
    );
    let tmp_path = path.with_file_name(tmp_name);
    let json = serde_json::to_vec_pretty(report)?;
    fs::write(&tmp_path, json)
        .with_context(|| format!("failed to write temp checkpoint `{}`", tmp_path.display()))?;
    fs::rename(&tmp_path, path).with_context(|| {
        format!(
            "failed to rename temp checkpoint `{}` to `{}`",
            tmp_path.display(),
            path.display()
        )
    })?;
    Ok(())
}

fn emit_progress_line(batch_num: usize, total_batches: usize, report: &WorkspaceInventoryReport) {
    let c = &report.counts;
    let mut stderr = io::stderr().lock();
    let _ = writeln!(
        stderr,
        "[workspace-inventory batch {batch_num}/{total_batches}] elapsed={}s attempted={}/{} matched={} zero_tests={} mismatch={} blocked={} unattempted={} verified_tests={}",
        report.elapsed_secs,
        c.attempted_crates,
        c.selected_crates,
        c.matched_crates,
        c.zero_test_crates,
        c.mismatch_crates,
        c.blocked_crates,
        c.unattempted_crates,
        c.total_verified_test_ids
    );
}

fn mark_unattempted(records: &mut [CrateInventoryRecord], indices: &[usize], reason: &str) {
    for &idx in indices {
        if !records[idx].outcome.is_terminal() {
            records[idx].outcome = CrateInventoryOutcome::Unattempted {
                reason: reason.to_owned(),
            };
        }
    }
}

fn time_budget_exceeded(started: Instant, budget_secs: Option<u64>) -> bool {
    budget_secs.is_some_and(|secs| started.elapsed().as_secs() >= secs)
}

fn relative_manifest_dir(workspace_root: &Path, manifest_dir: &Path) -> String {
    manifest_dir
        .strip_prefix(workspace_root)
        .unwrap_or(manifest_dir)
        .to_string_lossy()
        .replace('\\', "/")
}

fn compact_stderr(stderr: &[u8], stdout: &[u8]) -> String {
    let err_text = String::from_utf8_lossy(stderr);
    let primary = if !err_text.trim().is_empty() {
        err_text
    } else {
        String::from_utf8_lossy(stdout)
    };
    let error_lines: Vec<&str> = primary
        .lines()
        .map(str::trim)
        .filter(|l| l.starts_with("error") || l.contains("error[") || l.contains("failed"))
        .take(4)
        .collect();
    if !error_lines.is_empty() {
        return error_lines.join(" | ");
    }
    primary
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .take(4)
        .collect::<Vec<_>>()
        .join(" | ")
}

fn truncate_cause(cause: String) -> String {
    const MAX_LEN: usize = 500;
    if cause.len() <= MAX_LEN {
        cause
    } else {
        let mut cut = MAX_LEN;
        while !cause.is_char_boundary(cut) {
            cut -= 1;
        }
        format!("{}...", &cause[..cut])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::TestId;

    fn mk_id(pkg: &str, kind: TargetKind, src: &str, name: &str) -> TestId {
        TestId {
            repo: "vercel/turborepo".to_owned(),
            package: pkg.to_owned(),
            target_kind: kind,
            target_source: src.to_owned(),
            test_name: name.to_owned(),
        }
    }

    fn mk_target(kind: TargetKind, src: &str, count: usize) -> TargetSummary {
        TargetSummary {
            target_kind: kind,
            target_source: src.to_owned(),
            test_count: count,
            benchmark_count: 0,
        }
    }

    #[test]
    fn target_qualified_duplicate_names_reconcile_without_conflation() {
        let ids = vec![
            mk_id("dup", TargetKind::UnitTest, "src/lib.rs", "shared_case"),
            mk_id("dup", TargetKind::UnitTest, "src/main.rs", "shared_case"),
            mk_id(
                "dup",
                TargetKind::IntegrationTest,
                "tests/it.rs",
                "shared_case",
            ),
        ];
        let targets = vec![
            mk_target(TargetKind::UnitTest, "src/lib.rs", 1),
            mk_target(TargetKind::UnitTest, "src/main.rs", 1),
            mk_target(TargetKind::IntegrationTest, "tests/it.rs", 1),
        ];
        let report = reconcile(
            "vercel/turborepo",
            "dup",
            &ids,
            targets.clone(),
            &ids,
            targets,
        );
        let outcome = reconcile_package_outcome(report);
        match outcome {
            CrateInventoryOutcome::Matched { report } => {
                assert_eq!(report.oracle_unique, 3);
                assert_eq!(report.cross_target_name_collisions.len(), 1);
                assert_eq!(
                    report.cross_target_name_collisions[0].target_sources,
                    vec!["src/lib.rs", "src/main.rs", "tests/it.rs"]
                );
            }
            other => panic!("expected Matched outcome, got {other:?}"),
        }
    }

    #[test]
    fn intra_target_duplicate_names_fail_as_mismatch() {
        let dup_id = mk_id("dup", TargetKind::UnitTest, "src/lib.rs", "same");
        let targets = vec![mk_target(TargetKind::UnitTest, "src/lib.rs", 2)];
        let report = reconcile(
            "vercel/turborepo",
            "dup",
            &[dup_id.clone(), dup_id.clone()],
            targets.clone(),
            &[dup_id],
            targets,
        );
        let outcome = reconcile_package_outcome(report);
        assert!(matches!(outcome, CrateInventoryOutcome::Mismatch { .. }));
    }

    #[test]
    fn missing_target_even_with_zero_tests_fails_target_parity() {
        let verifier_targets = vec![mk_target(TargetKind::UnitTest, "src/lib.rs", 0)];
        let oracle_targets = vec![
            mk_target(TargetKind::UnitTest, "src/lib.rs", 0),
            mk_target(TargetKind::Doctest, "doctests:empty", 0),
        ];
        let report = reconcile(
            "vercel/turborepo",
            "empty",
            &[],
            verifier_targets,
            &[],
            oracle_targets,
        );
        let outcome = reconcile_package_outcome(report);
        match outcome {
            CrateInventoryOutcome::Blocked {
                stage,
                failed_targets,
                ..
            } => {
                assert_eq!(stage, FailureStage::TargetParity);
                assert_eq!(failed_targets.len(), 1);
                assert_eq!(failed_targets[0].target_source, "doctests:empty");
            }
            other => panic!("expected Blocked TargetParity, got {other:?}"),
        }
    }

    #[test]
    fn summarize_counts_tracks_matched_zero_blocked_mismatch_and_unattempted() {
        let id = mk_id("a", TargetKind::UnitTest, "src/lib.rs", "t1");
        let matched = reconcile(
            "vercel/turborepo",
            "a",
            std::slice::from_ref(&id),
            vec![mk_target(TargetKind::UnitTest, "src/lib.rs", 1)],
            std::slice::from_ref(&id),
            vec![mk_target(TargetKind::UnitTest, "src/lib.rs", 1)],
        );
        let zero = reconcile(
            "vercel/turborepo",
            "b",
            &[],
            vec![mk_target(TargetKind::UnitTest, "src/lib.rs", 0)],
            &[],
            vec![mk_target(TargetKind::UnitTest, "src/lib.rs", 0)],
        );
        let records = vec![
            CrateInventoryRecord {
                package: "a".to_owned(),
                manifest_dir: "crates/a".to_owned(),
                declared_targets: vec![],
                outcome: CrateInventoryOutcome::Matched { report: matched },
            },
            CrateInventoryRecord {
                package: "b".to_owned(),
                manifest_dir: "crates/b".to_owned(),
                declared_targets: vec![],
                outcome: CrateInventoryOutcome::ZeroTests { report: zero },
            },
            CrateInventoryRecord {
                package: "c".to_owned(),
                manifest_dir: "crates/c".to_owned(),
                declared_targets: vec![],
                outcome: CrateInventoryOutcome::Blocked {
                    stage: FailureStage::Compile,
                    failed_targets: vec![],
                    cause: "compile failed".to_owned(),
                },
            },
            CrateInventoryRecord {
                package: "d".to_owned(),
                manifest_dir: "crates/d".to_owned(),
                declared_targets: vec![],
                outcome: CrateInventoryOutcome::Unattempted {
                    reason: "max-batches limit reached".to_owned(),
                },
            },
        ];

        let counts = summarize_counts(10, &records);
        assert_eq!(counts.total_workspace_crates, 10);
        assert_eq!(counts.selected_crates, 4);
        assert_eq!(counts.attempted_crates, 3);
        assert_eq!(counts.matched_crates, 1);
        assert_eq!(counts.zero_test_crates, 1);
        assert_eq!(counts.blocked_crates, 1);
        assert_eq!(counts.unattempted_crates, 1);
        assert_eq!(counts.total_verified_test_ids, 1);
    }

    #[test]
    fn checkpoint_round_trip_restores_only_terminal_outcomes() {
        let dir = match tempfile::tempdir() {
            Ok(d) => d,
            Err(err) => panic!("tempdir failed: {err}"),
        };
        let path = dir.path().join("checkpoint.json");
        let report = WorkspaceInventoryReport {
            repo_slug: "vercel/turborepo".to_owned(),
            pinned_commit: Some("deadbeef".to_owned()),
            toolchain: ToolchainProvenance {
                rustup_toolchain: "stable".to_owned(),
                rustc_version: "rustc 1.100.1".to_owned(),
                cargo_version: "cargo 1.100.1".to_owned(),
                rustflags: String::new(),
                rustdocflags: String::new(),
            },
            batch_size: 4,
            batches_completed: 1,
            elapsed_secs: 2,
            complete: false,
            counts: WorkspaceInventoryCounts::default(),
            crates: vec![
                CrateInventoryRecord {
                    package: "done".to_owned(),
                    manifest_dir: "crates/done".to_owned(),
                    declared_targets: vec![],
                    outcome: CrateInventoryOutcome::Blocked {
                        stage: FailureStage::Compile,
                        failed_targets: vec![],
                        cause: "broken".to_owned(),
                    },
                },
                CrateInventoryRecord {
                    package: "later".to_owned(),
                    manifest_dir: "crates/later".to_owned(),
                    declared_targets: vec![],
                    outcome: CrateInventoryOutcome::Unattempted {
                        reason: "budget".to_owned(),
                    },
                },
            ],
            score_state: ScoreState::Unscored { blockers: vec![] },
        };

        if let Err(err) = write_checkpoint_atomic(&path, &report) {
            panic!("write_checkpoint_atomic failed: {err:#}");
        }
        let restored = match load_checkpoint_outcomes(&path, "vercel/turborepo", Some("deadbeef")) {
            Ok(m) => m,
            Err(err) => panic!("load_checkpoint_outcomes failed: {err:#}"),
        };
        assert_eq!(restored.len(), 1);
        assert!(restored.contains_key("done"));
        assert!(!restored.contains_key("later"));

        // Mismatched commit ignores stale checkpoint.
        let stale = match load_checkpoint_outcomes(&path, "vercel/turborepo", Some("other")) {
            Ok(m) => m,
            Err(err) => panic!("load_checkpoint_outcomes failed: {err:#}"),
        };
        assert!(stale.is_empty());
    }
}
