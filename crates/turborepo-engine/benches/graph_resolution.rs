//! Cold task-graph resolution over a synthetic 1,200-package monorepo.
//!
//! One sample is the full in-memory path a cold `turbo run` walks before any
//! task can start: build the package graph from the discovered packages, build
//! the task engine from a freshly loaded turbo.json set, then resolve every
//! task's hash inputs from the finished graph (its own definition fields plus
//! the sorted ids of its direct graph dependencies).
//!
//! Manifest parsing and lockfile IO happen once, outside the timed region, and
//! the discovered packages and turbo.json values are handed in already parsed:
//! this measures graph resolution, not disk IO.

// A benchmark is a fixture and a stopwatch, not library code: a fixture that
// cannot be built must stop the run, and the measurement is reported on stdout
// for the harness that reads it.
#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::print_stdout,
    clippy::print_stderr,
    clippy::result_large_err
)]

use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};

use serde_json::json;
use tempfile::TempDir;
use turbopath::AbsoluteSystemPathBuf;
use turborepo_engine::{BuilderError, Built, Engine, EngineBuilder, TurboJsonLoader};
use turborepo_errors::Spanned;
use turborepo_repository::{
    discovery::{DiscoveryResponse, PackageDiscovery},
    package_graph::{PackageGraph, PackageName},
    package_json::DependencyKind,
    package_manager::PackageManager,
    relationships::Relationship,
    toolchain::{
        DiscoverPackageScopesFuture, DiscoverPackagesFuture, DiscoveredPackage,
        DiscoveredPackageScopes, DiscoveredPackages, RepositoryContributor, ToolchainId,
        WorkspaceRoot,
    },
};
use turborepo_task_id::{TaskId, TaskName};
use turborepo_turbo_json::{RawPackageTurboJson, RawRootTurboJson, RawTurboJson, TurboJson};
use turborepo_types::TaskDefinition;

/// 40 layers of 30 packages, each package depending on two packages in the
/// layer below it. Matches the shape of a large layered monorepo: wide, deep,
/// and heavily fan-in.
const LAYERS: usize = 40;
const PER_LAYER: usize = 30;
const PACKAGE_COUNT: usize = LAYERS * PER_LAYER;
const DEPENDENCIES_PER_PACKAGE: usize = 2;

const TASKS: [&str; 3] = ["build", "test", "lint"];

fn package_name(index: usize) -> String {
    format!("pkg-{index:04}")
}

/// Dependencies of `index`: two packages in the layer below, picked so the
/// graph fans in without forming cycles.
fn dependencies_of(index: usize) -> Vec<String> {
    let layer = index / PER_LAYER;
    if layer == 0 {
        return Vec::new();
    }
    let slot = index % PER_LAYER;
    (0..DEPENDENCIES_PER_PACKAGE)
        .map(|offset| {
            let target_layer = layer - 1;
            let target_slot = (slot * 7 + offset * 11) % PER_LAYER;
            package_name(target_layer * PER_LAYER + target_slot)
        })
        .collect()
}

struct SyntheticDiscovery;

impl PackageDiscovery for SyntheticDiscovery {
    async fn discover_packages(
        &self,
    ) -> Result<DiscoveryResponse, turborepo_repository::discovery::Error> {
        Ok(DiscoveryResponse {
            package_manager: PackageManager::Npm,
            workspaces: Vec::new(),
        })
    }

    async fn discover_packages_blocking(
        &self,
    ) -> Result<DiscoveryResponse, turborepo_repository::discovery::Error> {
        self.discover_packages().await
    }
}

struct SyntheticContributor {
    repo_root: AbsoluteSystemPathBuf,
}

impl RepositoryContributor for SyntheticContributor {
    fn id(&self) -> ToolchainId {
        ToolchainId::new("graph-resolution-bench")
    }

    fn discover_packages(&self) -> DiscoverPackagesFuture<'_> {
        Box::pin(async move {
            let packages = (0..PACKAGE_COUNT)
                .map(|index| {
                    let name = package_name(index);
                    DiscoveredPackage::package(
                        Some(name.clone()),
                        self.repo_root
                            .join_components(&["packages", &name, "package.json"]),
                    )
                    .with_native_relationships(
                        dependencies_of(index)
                            .into_iter()
                            .map(|dependency| {
                                Relationship::internal(dependency, DependencyKind::Production)
                            })
                            .collect(),
                    )
                })
                .collect();
            Ok(DiscoveredPackages::new(
                packages,
                vec![WorkspaceRoot::new(
                    "graph-resolution-bench",
                    self.repo_root.clone(),
                )],
            ))
        })
    }

    fn discover_package_scopes(&self) -> DiscoverPackageScopesFuture<'_> {
        Box::pin(async move {
            let output = self.discover_packages().await?;
            Ok(DiscoveredPackageScopes::from_full_observation(
                output.packages(),
                output.workspace_roots(),
            ))
        })
    }
}

fn parse_turbo_json(value: serde_json::Value) -> TurboJson {
    let is_package = value
        .as_object()
        .is_some_and(|object| object.contains_key("extends"));
    let text = serde_json::to_string(&value).expect("fixture turbo.json serializes");
    let raw: RawTurboJson = if is_package {
        RawPackageTurboJson::parse(&text, "")
            .expect("fixture package turbo.json parses")
            .into()
    } else {
        RawRootTurboJson::parse(&text, "")
            .expect("fixture root turbo.json parses")
            .try_into()
            .expect("fixture root turbo.json converts")
    };
    TurboJson::try_from(raw).expect("fixture turbo.json validates")
}

/// A package's turbo.json is `extends: ["//"]`, the common shape in real
/// monorepos: the task catalogue and its definitions come from the root.
fn fixture_turbo_jsons() -> HashMap<PackageName, TurboJson> {
    let mut turbo_jsons = HashMap::with_capacity(PACKAGE_COUNT + 1);
    turbo_jsons.insert(
        PackageName::Root,
        parse_turbo_json(json!({
            "tasks": {
                "build": {
                    "dependsOn": ["^build"],
                    "outputs": ["dist/**", ".next/**", "!.next/cache/**"],
                    "inputs": ["$TURBO_DEFAULT$", "src/**", "package.json"],
                },
                "test": {
                    "dependsOn": ["build"],
                    "outputs": ["coverage/**"],
                    "inputs": ["$TURBO_DEFAULT$", "src/**", "test/**"],
                },
                "lint": {
                    "outputs": [],
                    "inputs": ["$TURBO_DEFAULT$", "src/**"],
                }
            }
        })),
    );
    for index in 0..PACKAGE_COUNT {
        turbo_jsons.insert(
            PackageName::from(package_name(index)),
            parse_turbo_json(json!({ "extends": ["//"] })),
        );
    }
    turbo_jsons
}

struct FixtureTurboJsonLoader {
    turbo_jsons: HashMap<PackageName, TurboJson>,
}

impl TurboJsonLoader for FixtureTurboJsonLoader {
    fn load(&self, package: &PackageName) -> Result<&TurboJson, BuilderError> {
        self.turbo_jsons
            .get(package)
            .ok_or_else(|| BuilderError::TurboJson(turborepo_turbo_json::Error::NoTurboJSON))
    }
}

struct Fixture {
    _repo: TempDir,
    repo_root: AbsoluteSystemPathBuf,
    runtime: tokio::runtime::Runtime,
    workspace_names: Vec<PackageName>,
    task_names: Vec<Spanned<TaskName<'static>>>,
}

impl Fixture {
    fn new() -> Self {
        let repo = TempDir::new().expect("fixture directory");
        let repo_root =
            AbsoluteSystemPathBuf::try_from(repo.path().to_path_buf()).expect("fixture repo root");
        // The package directories exist, as they do in a real monorepo, so the
        // package graph's path resolution is not measuring ENOENT.
        for index in 0..PACKAGE_COUNT {
            std::fs::create_dir_all(repo.path().join("packages").join(package_name(index)))
                .expect("fixture package directory");
        }
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");

        let workspace_names = (0..PACKAGE_COUNT)
            .map(|index| PackageName::from(package_name(index)))
            .collect();
        let task_names = TASKS
            .iter()
            .map(|task| Spanned::new(TaskName::from(task.to_string())))
            .collect();

        Self {
            _repo: repo,
            repo_root,
            runtime,
            workspace_names,
            task_names,
        }
    }

    fn build_package_graph(&self) -> PackageGraph {
        self.runtime
            .block_on(
                PackageGraph::builder_optional(&self.repo_root, None)
                    .with_package_discovery(SyntheticDiscovery)
                    .with_package_jsons(Some(HashMap::new()))
                    .with_contributor(Arc::new(SyntheticContributor {
                        repo_root: self.repo_root.clone(),
                    }))
                    .build(),
            )
            .expect("fixture package graph")
    }

    fn build_engine(
        &self,
        package_graph: &PackageGraph,
        loader: &FixtureTurboJsonLoader,
    ) -> Result<Engine<Built, TaskDefinition>, BuilderError> {
        EngineBuilder::new(&self.repo_root, package_graph, loader, false)
            .with_workspaces(self.workspace_names.clone())
            .with_tasks(self.task_names.iter().cloned())
            .build()
    }
}

/// FNV-1a over the resolved hash inputs, so both sides of a comparison can
/// prove they produced the same per-task inputs and not merely the same count.
#[derive(Default)]
struct Digest(u64);

impl Digest {
    fn write(&mut self, bytes: &[u8]) {
        let mut hash = if self.0 == 0 {
            0xcbf2_9ce4_8422_2325
        } else {
            self.0
        };
        for byte in bytes {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        self.0 = hash;
    }

    fn finish(&self) -> u64 {
        self.0
    }
}

struct Resolution {
    digest: u64,
    task_count: usize,
    edge_count: usize,
}

/// The hash-resolution stage: every task's inputs, folded in dependency order
/// so the digest covers graph structure as well as task identity.
fn resolve_hash_inputs(engine: &Engine<Built, TaskDefinition>) -> Resolution {
    let mut task_ids: Vec<&TaskId<'static>> = engine.task_ids().collect();
    task_ids.sort();

    let mut digest = Digest::default();
    for task_id in &task_ids {
        let definition = engine.task_definition(task_id);
        digest.write(task_id.package().as_bytes());
        digest.write(task_id.task().as_bytes());
        if let Some(definition) = definition {
            digest.write(&(definition.outputs.inclusions.len() as u64).to_le_bytes());
            digest.write(&(definition.outputs.exclusions.len() as u64).to_le_bytes());
            digest.write(&(definition.inputs.globs.len() as u64).to_le_bytes());
            digest.write(&(definition.task_dependencies.len() as u64).to_le_bytes());
        }

        let mut dependencies: Vec<String> = engine
            .dependencies(task_id)
            .unwrap_or_default()
            .iter()
            .map(|node| node.to_string())
            .collect();
        dependencies.sort();
        for dependency in &dependencies {
            digest.write(dependency.as_bytes());
        }
    }

    Resolution {
        digest: digest.finish(),
        task_count: task_ids.len(),
        edge_count: engine.task_graph().edge_count(),
    }
}

fn percentile(sorted: &[Duration], percentile: f64) -> Duration {
    let rank = ((sorted.len() - 1) as f64 * percentile).round() as usize;
    sorted[rank]
}

struct Phases {
    package_graph: Duration,
    engine_build: Duration,
    hash_resolution: Duration,
}

fn main() {
    let mut json_only = false;
    let mut iterations = 25;
    let mut warmup = 2;
    let mut arguments = std::env::args().skip(1);
    while let Some(argument) = arguments.next() {
        match argument.as_str() {
            "--json" => json_only = true,
            "--iterations" => {
                iterations = arguments
                    .next()
                    .and_then(|value| value.parse().ok())
                    .expect("--iterations takes a sample count");
            }
            "--warmup" => {
                warmup = arguments
                    .next()
                    .and_then(|value| value.parse().ok())
                    .expect("--warmup takes a sample count");
            }
            // Cargo runs a `harness = false` target with its own libtest-style
            // flags (`--bench`, `--test`); they say nothing about this run.
            _ => {}
        }
    }

    let fixture = Fixture::new();
    let loader = FixtureTurboJsonLoader {
        turbo_jsons: fixture_turbo_jsons(),
    };

    let mut samples = Vec::with_capacity(iterations);
    let mut phases: Vec<Phases> = Vec::with_capacity(iterations);
    let mut errors = 0usize;
    let mut resolution = None;
    for sample in 0..(warmup + iterations) {
        let start = Instant::now();
        let package_graph = fixture.build_package_graph();
        let package_graph_elapsed = start.elapsed();

        let engine_start = Instant::now();
        let engine = match fixture.build_engine(&package_graph, &loader) {
            Ok(engine) => engine,
            Err(error) => {
                errors += 1;
                if !json_only {
                    eprintln!("engine build failed: {error}");
                }
                break;
            }
        };
        let engine_elapsed = engine_start.elapsed();

        let hash_start = Instant::now();
        let resolved = resolve_hash_inputs(&engine);
        let hash_elapsed = hash_start.elapsed();

        let elapsed = start.elapsed();
        if resolution
            .as_ref()
            .is_some_and(|previous: &Resolution| previous.digest != resolved.digest)
        {
            errors += 1;
            if !json_only {
                eprintln!("digest changed between samples");
            }
        }
        resolution = Some(resolved);
        if sample >= warmup {
            samples.push(elapsed);
            phases.push(Phases {
                package_graph: package_graph_elapsed,
                engine_build: engine_elapsed,
                hash_resolution: hash_elapsed,
            });
        }
    }

    if samples.is_empty() {
        println!(
            "{}",
            json!({ "metric": "graph_resolution_p95_ms", "p95_ms": null, "errors": errors })
        );
        std::process::exit(1);
    }

    samples.sort();
    let resolution = resolution.expect("at least one sample resolved");
    let p50 = percentile(&samples, 0.50).as_secs_f64() * 1e3;
    let p95 = percentile(&samples, 0.95).as_secs_f64() * 1e3;
    let min = samples[0].as_secs_f64() * 1e3;
    let max = samples[samples.len() - 1].as_secs_f64() * 1e3;

    let mut package_graph_phases: Vec<Duration> =
        phases.iter().map(|phase| phase.package_graph).collect();
    let mut engine_phases: Vec<Duration> = phases.iter().map(|phase| phase.engine_build).collect();
    let mut hash_phases: Vec<Duration> = phases.iter().map(|phase| phase.hash_resolution).collect();
    package_graph_phases.sort();
    engine_phases.sort();
    hash_phases.sort();
    let median_ms = |sorted: &[Duration]| percentile(sorted, 0.50).as_secs_f64() * 1e3;
    let package_graph_p50 = median_ms(&package_graph_phases);
    let engine_build_p50 = median_ms(&engine_phases);
    let hash_resolution_p50 = median_ms(&hash_phases);

    if !json_only {
        println!(
            "graph resolution: p50 {p50:.2}ms p95 {p95:.2}ms min {min:.2}ms max {max:.2}ms over \
             {} samples ({} warmup discarded)",
            samples.len(),
            warmup
        );
        println!(
            "work: {} packages, {} tasks, {} edges, digest {:016x}, {} errors",
            PACKAGE_COUNT, resolution.task_count, resolution.edge_count, resolution.digest, errors
        );
        println!(
            "phases (p50): package graph {package_graph_p50:.2}ms, engine build \
             {engine_build_p50:.2}ms, hash resolution {hash_resolution_p50:.2}ms"
        );
    }
    println!(
        "{}",
        json!({
            "metric": "graph_resolution_p95_ms",
            "score": p95,
            "p95_ms": p95,
            "p50_ms": p50,
            "package_graph_p50_ms": package_graph_p50,
            "engine_build_p50_ms": engine_build_p50,
            "hash_resolution_p50_ms": hash_resolution_p50,
            "min_ms": min,
            "max_ms": max,
            "samples": samples.len(),
            "warmup_discarded": warmup,
            "packages": PACKAGE_COUNT,
            "tasks": resolution.task_count,
            "edges": resolution.edge_count,
            "digest": format!("{:016x}", resolution.digest),
            "errors": errors,
        })
    );
}
