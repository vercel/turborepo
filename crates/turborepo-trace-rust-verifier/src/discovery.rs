use std::{
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Context, Result, anyhow, ensure};
use serde::Deserialize;

use crate::{
    cargo_env::{StableCargoEnv, ensure_success},
    model::{TargetKind, TargetSummary, TestId},
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspacePackageInfo {
    pub package_id: String,
    pub package_name: String,
    pub manifest_dir: PathBuf,
    pub total_workspace_crates: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredInventory {
    pub test_ids: Vec<TestId>,
    pub targets: Vec<TargetSummary>,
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

pub fn load_workspace_package_info(
    workspace_root: &Path,
    package_name: &str,
    env: &StableCargoEnv,
) -> Result<WorkspacePackageInfo> {
    let output = env
        .cargo_command(workspace_root)
        .args(["metadata", "--no-deps", "--format-version=1", "--locked"])
        .output()
        .context("failed to run `cargo metadata`")?;
    ensure_success(&output, "cargo metadata --no-deps --format-version=1 --locked")?;

    let meta: CargoMetadata =
        serde_json::from_slice(&output.stdout).context("failed to parse `cargo metadata` JSON")?;
    let total_workspace_crates = meta.workspace_members.len();

    let pkg = meta
        .packages
        .into_iter()
        .find(|p| p.name == package_name)
        .ok_or_else(|| anyhow!("package `{package_name}` not found in workspace metadata"))?;

    let manifest_dir = Path::new(&pkg.manifest_path)
        .parent()
        .ok_or_else(|| anyhow!("manifest path `{}` has no parent directory", pkg.manifest_path))?
        .to_path_buf();

    Ok(WorkspacePackageInfo {
        package_id: pkg.id,
        package_name: pkg.name,
        manifest_dir,
        total_workspace_crates,
    })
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

    let mut test_ids = Vec::new();
    let mut targets = Vec::new();
    let mut doctest_lib_name: Option<String> = None;

    for target in &compiled_targets {
        if target.has_doctests && doctest_lib_name.is_none() {
            doctest_lib_name = Some(target.target_name.clone());
        }

        let list_output = Command::new(&target.executable)
            .current_dir(&pkg.manifest_dir)
            .args(["--list", "--format", "terse"])
            .output()
            .with_context(|| {
                format!(
                    "failed to execute compiled test binary `{}`",
                    target.executable.display()
                )
            })?;
        ensure_success(
            &list_output,
            &format!("{} --list --format terse", target.executable.display()),
        )?;

        let list_stdout = String::from_utf8(list_output.stdout)
            .context("test binary `--list --format terse` emitted non-UTF-8 stdout")?;
        let (parsed_ids, bench_count) = parse_terse_list(
            repo_slug,
            &pkg.package_name,
            target.target_kind,
            &target.target_source,
            &list_stdout,
        )?;
        targets.push(TargetSummary {
            target_kind: target.target_kind,
            target_source: target.target_source.clone(),
            test_count: parsed_ids.len(),
            benchmark_count: bench_count,
        });
        test_ids.extend(parsed_ids);
    }

    if let Some(lib_name) = doctest_lib_name {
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
            .output()
            .context("failed to run `cargo test --doc -- --list --format terse`")?;
        ensure_success(
            &doc_output,
            "cargo test --locked --doc -- --list --format terse",
        )?;

        let doc_stdout = String::from_utf8(doc_output.stdout)
            .context("`cargo test --doc -- --list --format terse` emitted non-UTF-8 stdout")?;
        let target_source = format!("doctests:{lib_name}");
        let (doc_ids, bench_count) = parse_terse_list(
            repo_slug,
            &pkg.package_name,
            TargetKind::Doctest,
            &target_source,
            &doc_stdout,
        )?;
        targets.push(TargetSummary {
            target_kind: TargetKind::Doctest,
            target_source,
            test_count: doc_ids.len(),
            benchmark_count: bench_count,
        });
        test_ids.extend(doc_ids);
    }

    Ok(DiscoveredInventory { test_ids, targets })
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
        } else {
            return Err(anyhow!(
                "unexpected line in `--list --format terse` output for `{target_source}`: {line:?}"
            ));
        }
    }

    Ok((ids, bench_count))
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
}
