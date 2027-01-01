use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Context, Result, anyhow, ensure};
use serde::{Deserialize, Serialize};

use crate::{
    cargo_env::{StableCargoEnv, ensure_success},
    model::{TargetKind, TargetSummary, TestId},
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeclaredCargoTarget {
    pub name: String,
    pub kinds: Vec<String>,
    pub target_kind: Option<TargetKind>,
    pub target_source: String,
    pub test: bool,
    pub doctest: bool,
    pub required_features: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspacePackageInfo {
    pub package_id: String,
    pub package_name: String,
    pub manifest_dir: PathBuf,
    pub total_workspace_crates: usize,
    pub targets: Vec<DeclaredCargoTarget>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredInventory {
    pub test_ids: Vec<TestId>,
    pub targets: Vec<TargetSummary>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompilerTargetError {
    pub target_kind: Option<TargetKind>,
    pub target_name: String,
    pub target_source: String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetListFailure {
    pub target_kind: TargetKind,
    pub target_name: String,
    pub target_source: String,
    pub is_doctest: bool,
    pub cause: String,
}

#[derive(Debug, Deserialize)]
struct CargoMetadata {
    workspace_members: Vec<String>,
    packages: Vec<MetadataPackage>,
}

#[derive(Debug, Deserialize)]
struct MetadataPackage {
    id: String,
    name: String,
    manifest_path: String,
    #[serde(default)]
    targets: Vec<MetadataTarget>,
}

#[derive(Debug, Deserialize)]
struct MetadataTarget {
    name: String,
    kind: Vec<String>,
    src_path: String,
    #[serde(default)]
    test: bool,
    #[serde(default)]
    doctest: bool,
    #[serde(default, rename = "required-features")]
    required_features: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct CargoMessage {
    reason: String,
    #[serde(default)]
    package_id: Option<String>,
    #[serde(default)]
    manifest_path: Option<String>,
    #[serde(default)]
    target: Option<ArtifactTarget>,
    #[serde(default)]
    profile: Option<ArtifactProfile>,
    #[serde(default)]
    executable: Option<String>,
    #[serde(default)]
    message: Option<CompilerDiagnostic>,
}

#[derive(Debug, Deserialize)]
struct CompilerDiagnostic {
    #[serde(default)]
    level: String,
    #[serde(default)]
    message: String,
    #[serde(default)]
    rendered: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ArtifactTarget {
    kind: Vec<String>,
    name: String,
    src_path: String,
    #[serde(default)]
    doctest: bool,
}

#[derive(Debug, Deserialize)]
struct ArtifactProfile {
    #[serde(default)]
    test: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompiledTestTarget {
    pub target_kind: TargetKind,
    pub target_name: String,
    pub target_source: String,
    pub executable: PathBuf,
    pub has_doctests: bool,
}

pub fn load_workspace_packages(
    workspace_root: &Path,
    env: &StableCargoEnv,
) -> Result<Vec<WorkspacePackageInfo>> {
    let output = env
        .cargo_command(workspace_root)
        .args(["metadata", "--no-deps", "--format-version=1", "--locked"])
        .output()
        .context("failed to run `cargo metadata`")?;
    ensure_success(&output, "cargo metadata --no-deps --format-version=1 --locked")?;

    let meta: CargoMetadata =
        serde_json::from_slice(&output.stdout).context("failed to parse `cargo metadata` JSON")?;
    let member_ids: BTreeSet<String> = meta.workspace_members.into_iter().collect();
    let total_workspace_crates = member_ids.len();

    let mut packages = Vec::with_capacity(total_workspace_crates);
    for pkg in meta.packages {
        if !member_ids.contains(&pkg.id) {
            continue;
        }
        let manifest_dir = Path::new(&pkg.manifest_path)
            .parent()
            .ok_or_else(|| {
                anyhow!(
                    "manifest path `{}` has no parent directory",
                    pkg.manifest_path
                )
            })?
            .to_path_buf();

        let mut targets: Vec<DeclaredCargoTarget> = pkg
            .targets
            .into_iter()
            .map(|t| {
                let target_source =
                    normalize_target_source(&t.src_path, &manifest_dir, Some(&pkg.manifest_path));
                let target_kind = classify_declared_target_kind(&t.kind);
                DeclaredCargoTarget {
                    name: t.name,
                    kinds: t.kind,
                    target_kind,
                    target_source,
                    test: t.test,
                    doctest: t.doctest,
                    required_features: t.required_features,
                }
            })
            .collect();
        targets.sort_by(|a, b| {
            a.target_kind
                .cmp(&b.target_kind)
                .then_with(|| a.target_source.cmp(&b.target_source))
                .then_with(|| a.name.cmp(&b.name))
        });

        packages.push(WorkspacePackageInfo {
            package_id: pkg.id,
            package_name: pkg.name,
            manifest_dir,
            total_workspace_crates,
            targets,
        });
    }

    packages.sort_by(|a, b| a.package_name.cmp(&b.package_name));
    Ok(packages)
}

pub fn load_workspace_package_info(
    workspace_root: &Path,
    package_name: &str,
    env: &StableCargoEnv,
) -> Result<WorkspacePackageInfo> {
    let packages = load_workspace_packages(workspace_root, env)?;
    packages
        .into_iter()
        .find(|p| p.package_name == package_name)
        .ok_or_else(|| anyhow!("package `{package_name}` not found in workspace metadata"))
}

pub fn default_doctest_lib_name(
    pkg: &WorkspacePackageInfo,
    compiled_targets: &[CompiledTestTarget],
) -> Option<String> {
    if let Some(t) = pkg.targets.iter().find(|t| {
        t.doctest
            && t.required_features.is_empty()
            && t.kinds
                .iter()
                .any(|k| matches!(k.as_str(), "lib" | "rlib" | "proc-macro"))
    }) {
        return Some(t.name.clone());
    }
    compiled_targets
        .iter()
        .find(|t| t.has_doctests)
        .map(|t| t.target_name.clone())
}

/// Discover test IDs from already-compiled targets for one package, collecting
/// structured per-target failures instead of aborting on the first failure.
pub fn discover_package_from_compiled_targets(
    workspace_root: &Path,
    repo_slug: &str,
    pkg: &WorkspacePackageInfo,
    compiled_targets: &[CompiledTestTarget],
    env: &StableCargoEnv,
) -> std::result::Result<DiscoveredInventory, Vec<TargetListFailure>> {
    let mut test_ids = Vec::new();
    let mut targets = Vec::new();
    let mut failures = Vec::new();

    for target in compiled_targets {
        let list_output = match Command::new(&target.executable)
            .current_dir(&pkg.manifest_dir)
            .args(["--list", "--format", "terse"])
            .output()
        {
            Ok(out) => out,
            Err(err) => {
                failures.push(TargetListFailure {
                    target_kind: target.target_kind,
                    target_name: target.target_name.clone(),
                    target_source: target.target_source.clone(),
                    is_doctest: false,
                    cause: format!(
                        "failed to execute compiled test binary `{}`: {err}",
                        target.executable.display()
                    ),
                });
                continue;
            }
        };

        if !list_output.status.success() {
            failures.push(TargetListFailure {
                target_kind: target.target_kind,
                target_name: target.target_name.clone(),
                target_source: target.target_source.clone(),
                is_doctest: false,
                cause: format!(
                    "`{} --list --format terse` exited with {:?}: {}",
                    target.executable.display(),
                    list_output.status.code(),
                    compact_output(&list_output.stderr, &list_output.stdout)
                ),
            });
            continue;
        }

        let list_stdout = match String::from_utf8(list_output.stdout) {
            Ok(s) => s,
            Err(err) => {
                failures.push(TargetListFailure {
                    target_kind: target.target_kind,
                    target_name: target.target_name.clone(),
                    target_source: target.target_source.clone(),
                    is_doctest: false,
                    cause: format!("test binary emitted non-UTF-8 stdout: {err}"),
                });
                continue;
            }
        };

        match parse_terse_list(
            repo_slug,
            &pkg.package_name,
            target.target_kind,
            &target.target_source,
            &list_stdout,
        ) {
            Ok((parsed_ids, bench_count)) => {
                targets.push(TargetSummary {
                    target_kind: target.target_kind,
                    target_source: target.target_source.clone(),
                    test_count: parsed_ids.len(),
                    benchmark_count: bench_count,
                });
                test_ids.extend(parsed_ids);
            }
            Err(err) => {
                failures.push(TargetListFailure {
                    target_kind: target.target_kind,
                    target_name: target.target_name.clone(),
                    target_source: target.target_source.clone(),
                    is_doctest: false,
                    cause: format!("{err:#}"),
                });
            }
        }
    }

    if let Some(lib_name) = default_doctest_lib_name(pkg, compiled_targets) {
        let target_source = format!("doctests:{lib_name}");
        let doc_output = env
            .cargo_command(workspace_root)
            .args([
                "test",
                "--locked",
                "-p",
                &pkg.package_name,
                "--doc",
                "--",
                "--list",
                "--format",
                "terse",
            ])
            .output();
        match doc_output {
            Err(err) => {
                failures.push(TargetListFailure {
                    target_kind: TargetKind::Doctest,
                    target_name: lib_name,
                    target_source,
                    is_doctest: true,
                    cause: format!("failed to run `cargo test --doc -- --list --format terse`: {err}"),
                });
            }
            Ok(out) if !out.status.success() => {
                failures.push(TargetListFailure {
                    target_kind: TargetKind::Doctest,
                    target_name: lib_name,
                    target_source,
                    is_doctest: true,
                    cause: format!(
                        "`cargo test --locked -p {} --doc -- --list --format terse` exited with {:?}: {}",
                        pkg.package_name,
                        out.status.code(),
                        compact_output(&out.stderr, &out.stdout)
                    ),
                });
            }
            Ok(out) => match String::from_utf8(out.stdout) {
                Err(err) => {
                    failures.push(TargetListFailure {
                        target_kind: TargetKind::Doctest,
                        target_name: lib_name,
                        target_source,
                        is_doctest: true,
                        cause: format!("`cargo test --doc` emitted non-UTF-8 stdout: {err}"),
                    });
                }
                Ok(doc_stdout) => match parse_terse_list(
                    repo_slug,
                    &pkg.package_name,
                    TargetKind::Doctest,
                    &target_source,
                    &doc_stdout,
                ) {
                    Ok((doc_ids, bench_count)) => {
                        targets.push(TargetSummary {
                            target_kind: TargetKind::Doctest,
                            target_source,
                            test_count: doc_ids.len(),
                            benchmark_count: bench_count,
                        });
                        test_ids.extend(doc_ids);
                    }
                    Err(err) => {
                        failures.push(TargetListFailure {
                            target_kind: TargetKind::Doctest,
                            target_name: lib_name,
                            target_source,
                            is_doctest: true,
                            cause: format!("{err:#}"),
                        });
                    }
                },
            },
        }
    }

    if failures.is_empty() {
        Ok(DiscoveredInventory { test_ids, targets })
    } else {
        Err(failures)
    }
}

/// Discover test IDs via Cargo's structured compiler-artifact JSON (`--no-run --message-format=json`),
/// direct libtest execution (`<binary> --list --format terse`), and `--doc -- --list --format terse`.
pub fn discover_package_inventory(
    workspace_root: &Path,
    repo_slug: &str,
    pkg: &WorkspacePackageInfo,
    env: &StableCargoEnv,
) -> Result<DiscoveredInventory> {
    let output = env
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
        .context("failed to run `cargo test --no-run --message-format=json`")?;
    ensure_success(
        &output,
        "cargo test --locked --no-run --message-format=json",
    )?;

    let stdout = String::from_utf8(output.stdout)
        .context("`cargo test --no-run --message-format=json` emitted non-UTF-8 stdout")?;
    let compiled_targets = parse_compiler_artifacts(&stdout, &pkg.package_id, &pkg.manifest_dir)?;

    discover_package_from_compiled_targets(workspace_root, repo_slug, pkg, &compiled_targets, env)
        .map_err(|failures| {
            let detail = failures
                .into_iter()
                .map(|f| format!("{} ({}): {}", f.target_source, f.target_name, f.cause))
                .collect::<Vec<_>>()
                .join("; ");
            anyhow!("failed to list targets for `{}`: {detail}", pkg.package_name)
        })
}

/// Parse NDJSON from a multi-package `cargo test --no-run --message-format=json`
/// batch and group compiled test targets by package name.
pub fn parse_compiler_artifacts_for_packages(
    ndjson: &str,
    packages: &[WorkspacePackageInfo],
) -> Result<BTreeMap<String, Vec<CompiledTestTarget>>> {
    let by_id: BTreeMap<&str, &WorkspacePackageInfo> = packages
        .iter()
        .map(|p| (p.package_id.as_str(), p))
        .collect();
    let mut grouped: BTreeMap<String, Vec<CompiledTestTarget>> = packages
        .iter()
        .map(|p| (p.package_name.clone(), Vec::new()))
        .collect();

    for line in ndjson.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let msg: CargoMessage = serde_json::from_str(trimmed)
            .with_context(|| format!("failed to parse Cargo JSON message: {trimmed}"))?;
        if msg.reason != "compiler-artifact" {
            continue;
        }
        let Some(pkg_id) = msg.package_id.as_deref() else {
            continue;
        };
        let Some(pkg) = by_id.get(pkg_id) else {
            continue;
        };
        let is_test = msg.profile.as_ref().is_some_and(|p| p.test);
        let (Some(target), Some(executable)) = (msg.target, msg.executable) else {
            continue;
        };
        if !is_test {
            continue;
        }

        let target_kind = classify_target_kind(&target.kind)?;
        let target_source = normalize_target_source(
            &target.src_path,
            &pkg.manifest_dir,
            msg.manifest_path.as_deref(),
        );
        let has_doctests = target.doctest
            && target
                .kind
                .iter()
                .any(|k| k == "lib" || k == "rlib" || k == "proc-macro");

        grouped
            .entry(pkg.package_name.clone())
            .or_default()
            .push(CompiledTestTarget {
                target_kind,
                target_name: target.name,
                target_source,
                executable: PathBuf::from(executable),
                has_doctests,
            });
    }

    for targets in grouped.values_mut() {
        targets.sort_by(|a, b| {
            a.target_kind
                .cmp(&b.target_kind)
                .then_with(|| a.target_source.cmp(&b.target_source))
        });
    }

    Ok(grouped)
}

/// Extract per-target compiler error diagnostics from Cargo `--message-format=json` NDJSON.
pub fn extract_compiler_errors_for_package(
    ndjson: &str,
    package_id: &str,
    manifest_dir: &Path,
) -> Vec<CompilerTargetError> {
    let mut errors = Vec::new();
    let mut seen: BTreeSet<(String, String, String)> = BTreeSet::new();

    for line in ndjson.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || !trimmed.starts_with('{') {
            continue;
        }
        let Ok(msg) = serde_json::from_str::<CargoMessage>(trimmed) else {
            continue;
        };
        if msg.reason != "compiler-message" {
            continue;
        }
        let Some(diag) = msg.message else {
            continue;
        };
        if diag.level != "error" {
            continue;
        }
        let Some(target) = msg.target else {
            continue;
        };
        // Include errors in this package or in a dependency blocking this package.
        let is_own = msg.package_id.as_deref() == Some(package_id);
        let target_source = if is_own {
            normalize_target_source(&target.src_path, manifest_dir, msg.manifest_path.as_deref())
        } else {
            let dep_label = msg.package_id.as_deref().unwrap_or("dependency");
            format!("{dep_label}:{}", target.name)
        };
        let target_kind = classify_declared_target_kind(&target.kind);
        let summary = if !diag.message.trim().is_empty() {
            diag.message.trim().to_owned()
        } else {
            diag.rendered
                .as_deref()
                .unwrap_or("compiler error")
                .lines()
                .next()
                .unwrap_or("compiler error")
                .trim()
                .to_owned()
        };
        let key = (target.name.clone(), target_source.clone(), summary.clone());
        if seen.insert(key) {
            errors.push(CompilerTargetError {
                target_kind,
                target_name: target.name,
                target_source,
                message: summary,
            });
        }
    }

    errors
}

/// Pure parser for NDJSON lines from `cargo test --no-run --message-format=json`.
pub fn parse_compiler_artifacts(
    ndjson: &str,
    package_id: &str,
    manifest_dir: &Path,
) -> Result<Vec<CompiledTestTarget>> {
    let mut targets = Vec::new();

    for line in ndjson.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let msg: CargoMessage = serde_json::from_str(trimmed)
            .with_context(|| format!("failed to parse Cargo JSON message: {trimmed}"))?;
        if msg.reason != "compiler-artifact" {
            continue;
        }
        if msg.package_id.as_deref() != Some(package_id) {
            continue;
        }
        let is_test = msg.profile.as_ref().is_some_and(|p| p.test);
        let (Some(target), Some(executable)) = (msg.target, msg.executable) else {
            continue;
        };
        if !is_test {
            continue;
        }

        let target_kind = classify_target_kind(&target.kind)?;
        let target_source = normalize_target_source(&target.src_path, manifest_dir, msg.manifest_path.as_deref());
        let has_doctests = target.doctest && target.kind.iter().any(|k| k == "lib" || k == "rlib" || k == "proc-macro");

        targets.push(CompiledTestTarget {
            target_kind,
            target_name: target.name,
            target_source,
            executable: PathBuf::from(executable),
            has_doctests,
        });
    }

    targets.sort_by(|a, b| {
        a.target_kind
            .cmp(&b.target_kind)
            .then_with(|| a.target_source.cmp(&b.target_source))
    });
    Ok(targets)
}

fn classify_declared_target_kind(kinds: &[String]) -> Option<TargetKind> {
    if kinds.iter().any(|k| k == "custom-build") {
        None
    } else {
        classify_target_kind(kinds).ok()
    }
}

fn classify_target_kind(kinds: &[String]) -> Result<TargetKind> {
    if kinds.iter().any(|k| k == "test") {
        Ok(TargetKind::IntegrationTest)
    } else if kinds.iter().any(|k| k == "bench") {
        Ok(TargetKind::Bench)
    } else if kinds.iter().any(|k| k == "example") {
        Ok(TargetKind::Example)
    } else if kinds.iter().any(|k| {
        matches!(
            k.as_str(),
            "lib" | "rlib" | "dylib" | "cdylib" | "staticlib" | "proc-macro" | "bin"
        )
    }) {
        Ok(TargetKind::UnitTest)
    } else {
        Err(anyhow!("unsupported Cargo target kind list: {kinds:?}"))
    }
}

fn normalize_target_source(
    src_path: &str,
    manifest_dir: &Path,
    artifact_manifest_path: Option<&str>,
) -> String {
    let src = Path::new(src_path);
    let base = artifact_manifest_path
        .and_then(|p| Path::new(p).parent())
        .unwrap_or(manifest_dir);
    let rel = src.strip_prefix(base).unwrap_or(src);
    rel.to_string_lossy().replace('\\', "/")
}

/// Pure parser for `<test_binary> --list --format terse` output.
pub fn parse_terse_list(
    repo: &str,
    package: &str,
    target_kind: TargetKind,
    target_source: &str,
    stdout: &str,
) -> Result<(Vec<TestId>, usize)> {
    let mut ids = Vec::new();
    let mut bench_count = 0usize;

    for raw_line in stdout.lines() {
        let line = raw_line.trim_end_matches('\r');
        if line.is_empty() {
            continue;
        }
        if let Some(name) = line.strip_suffix(": test") {
            ensure!(!name.is_empty(), "empty test name in terse listing");
            ids.push(TestId {
                repo: repo.to_owned(),
                package: package.to_owned(),
                target_kind,
                target_source: target_source.to_owned(),
                test_name: name.to_owned(),
            });
        } else if line.ends_with(": benchmark") {
            bench_count += 1;
        } else if target_kind == TargetKind::Doctest && is_merged_doctest_timing_line(line) {
            continue;
        } else {
            return Err(anyhow!(
                "unexpected line in `--list --format terse` output for `{target_source}`: {line:?}"
            ));
        }
    }

    Ok((ids, bench_count))
}

fn is_merged_doctest_timing_line(line: &str) -> bool {
    line.starts_with("all doctests ran in ") && line.contains("; merged doctests compilation took ")
}

fn compact_output(stderr: &[u8], stdout: &[u8]) -> String {
    let err_str = String::from_utf8_lossy(stderr);
    let trimmed = err_str.trim();
    let chosen = if !trimmed.is_empty() {
        trimmed.to_owned()
    } else {
        String::from_utf8_lossy(stdout).trim().to_owned()
    };
    let lines: Vec<&str> = chosen
        .lines()
        .filter(|l| !l.trim().is_empty())
        .take(6)
        .collect();
    lines.join(" | ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_compiler_artifact_ndjson() {
        let ndjson = r#"
{"reason":"compiler-artifact","package_id":"path+file:///repo/crates/demo#0.1.0","manifest_path":"/repo/crates/demo/Cargo.toml","target":{"kind":["lib"],"name":"demo","src_path":"/repo/crates/demo/src/lib.rs","doctest":true},"profile":{"test":true},"executable":"/repo/target/debug/deps/demo-123"}
{"reason":"compiler-artifact","package_id":"path+file:///repo/crates/demo#0.1.0","manifest_path":"/repo/crates/demo/Cargo.toml","target":{"kind":["test"],"name":"it","src_path":"/repo/crates/demo/tests/it/main.rs","doctest":false},"profile":{"test":true},"executable":"/repo/target/debug/deps/it-456"}
{"reason":"compiler-artifact","package_id":"path+file:///repo/crates/other#0.1.0","manifest_path":"/repo/crates/other/Cargo.toml","target":{"kind":["lib"],"name":"other","src_path":"/repo/crates/other/src/lib.rs","doctest":true},"profile":{"test":true},"executable":"/repo/target/debug/deps/other-789"}
{"reason":"build-finished","success":true}
"#;
        let parsed = parse_compiler_artifacts(
            ndjson,
            "path+file:///repo/crates/demo#0.1.0",
            Path::new("/repo/crates/demo"),
        );
        let targets = match parsed {
            Ok(t) => t,
            Err(err) => panic!("unexpected parse error: {err}"),
        };
        assert_eq!(targets.len(), 2);
        assert_eq!(targets[0].target_kind, TargetKind::UnitTest);
        assert_eq!(targets[0].target_source, "src/lib.rs");
        assert!(targets[0].has_doctests);
        assert_eq!(targets[1].target_kind, TargetKind::IntegrationTest);
        assert_eq!(targets[1].target_source, "tests/it/main.rs");
        assert!(!targets[1].has_doctests);
    }

    #[test]
    fn parses_terse_list_and_preserves_duplicates() {
        let out = "a::one: test\na::one: test\nb::bench: benchmark\n";
        let res = parse_terse_list("vercel/turborepo", "demo", TargetKind::UnitTest, "src/lib.rs", out);
        let (ids, benches) = match res {
            Ok(pair) => pair,
            Err(err) => panic!("unexpected parse error: {err}"),
        };
        assert_eq!(ids.len(), 2);
        assert_eq!(ids[0].test_name, "a::one");
        assert_eq!(ids[1].test_name, "a::one");
        assert_eq!(benches, 1);
    }

    #[test]
    fn parses_terse_doctest_list_with_merged_timing_footer() {
        let out = "crates/demo/src/lib.rs - Demo (line 10): test\nall doctests ran in 0.15s; merged doctests compilation took 0.15s\n";
        let res = parse_terse_list(
            "vercel/turborepo",
            "demo",
            TargetKind::Doctest,
            "doctests:demo",
            out,
        );
        let (ids, benches) = match res {
            Ok(pair) => pair,
            Err(err) => panic!("unexpected parse error: {err}"),
        };
        assert_eq!(ids.len(), 1);
        assert_eq!(ids[0].test_name, "crates/demo/src/lib.rs - Demo (line 10)");
        assert_eq!(benches, 0);
    }

    #[test]
    fn groups_batch_compiler_artifacts_and_extracts_failed_targets() {
        let pkgs = vec![
            WorkspacePackageInfo {
                package_id: "path+file:///repo/crates/a#0.1.0".to_owned(),
                package_name: "a".to_owned(),
                manifest_dir: PathBuf::from("/repo/crates/a"),
                total_workspace_crates: 2,
                targets: vec![],
            },
            WorkspacePackageInfo {
                package_id: "path+file:///repo/crates/b#0.1.0".to_owned(),
                package_name: "b".to_owned(),
                manifest_dir: PathBuf::from("/repo/crates/b"),
                total_workspace_crates: 2,
                targets: vec![],
            },
        ];
        let ndjson = r#"
{"reason":"compiler-artifact","package_id":"path+file:///repo/crates/a#0.1.0","manifest_path":"/repo/crates/a/Cargo.toml","target":{"kind":["lib"],"name":"a","src_path":"/repo/crates/a/src/lib.rs","doctest":true},"profile":{"test":true},"executable":"/repo/target/debug/deps/a-111"}
{"reason":"compiler-message","package_id":"path+file:///repo/crates/b#0.1.0","manifest_path":"/repo/crates/b/Cargo.toml","target":{"kind":["test"],"name":"broken_it","src_path":"/repo/crates/b/tests/broken_it.rs","doctest":false},"message":{"level":"error","message":"cannot find value `missing` in this scope"}}
"#;
        let grouped = match parse_compiler_artifacts_for_packages(ndjson, &pkgs) {
            Ok(g) => g,
            Err(err) => panic!("unexpected parse error: {err}"),
        };
        assert_eq!(grouped["a"].len(), 1);
        assert_eq!(grouped["b"].len(), 0);

        let errs = extract_compiler_errors_for_package(
            ndjson,
            "path+file:///repo/crates/b#0.1.0",
            Path::new("/repo/crates/b"),
        );
        assert_eq!(errs.len(), 1);
        assert_eq!(errs[0].target_kind, Some(TargetKind::IntegrationTest));
        assert_eq!(errs[0].target_name, "broken_it");
        assert_eq!(errs[0].target_source, "tests/broken_it.rs");
        assert!(errs[0].message.contains("cannot find value `missing`"));
    }
}
