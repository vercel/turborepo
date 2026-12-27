//! Cargo supplies the compilation graph for the inferred workspace test task.
//! Trace resolves files inside each unit and the inputs read at runtime.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    path::{Path, PathBuf},
};

use anyhow::{Context, ensure};
use serde::Deserialize;
use turborepo_repository::toolchain::ProbeEnv;
use turborepo_trace_graph::{EdgeAttr, GraphView, NodeSet, Patch, Phase, RefFlags, RefKind};

use super::{
    ChangeInput, Error, Framework, Repo, run_selection, scm_source, supported, unsupported_config,
};
use crate::{affected::Entries, selection::Run};

/// The Cargo targets required by a selected package.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CargoTests {
    /// Run every target in the package.
    Package,
    /// Run just these integration test binaries, by Cargo target name.
    Integration(BTreeSet<String>),
    /// Run the library harness without the package's integration targets.
    Library {
        /// Cargo runs these separately from `--lib`.
        doctests: bool,
    },
}

impl CargoTests {
    fn include(&mut self, other: &Self) {
        match (self, other) {
            (Self::Integration(names), Self::Integration(more)) => {
                names.extend(more.iter().cloned())
            }
            (Self::Library { doctests }, Self::Library { doctests: more }) => *doctests |= more,
            // Never let a target flag suppress another kind of test.
            (tests, _) => *tests = Self::Package,
        }
    }
}

/// Test targets and the package features Cargo enabled for them in the
/// workspace.
#[derive(Debug, Default)]
pub struct CargoSelection {
    /// Tests selected by package name.
    pub packages: BTreeMap<String, CargoTests>,
    /// Non-default features, qualified by package for Cargo's `--features`.
    pub features: BTreeSet<String>,
}

/// `None` leaves the inferred `cargo test --workspace --locked` unchanged.
/// Join Cargo's opaque package IDs to the workspace's existing metadata.
pub fn affected_cargo_packages(
    repo: &Repo<'_>,
    members: &HashMap<String, String>,
    excluded: &[String],
    base: Option<String>,
    head: Option<String>,
    probe_env: &ProbeEnv,
) -> Result<Option<CargoSelection>, Error> {
    if !cfg!(windows) {
        supported()?;
    }
    if unsupported_config(repo).is_some() || members.is_empty() {
        return Ok(None);
    }
    let Ok((source, changed)) = scm_source(repo, base.as_deref(), head.as_deref()) else {
        return Ok(None);
    };
    if changed == 0 {
        return Ok(None);
    }
    let plan = TestPlan::load(repo.root.as_std_path(), members, excluded, probe_env)?;
    let Ok(doc) = crate::commands::finish_anyhow(run_selection(
        repo,
        ChangeInput::Source(source),
        vec![Framework::CargoTest.as_str().to_owned()],
        false,
        Some(&plan),
    )) else {
        return Ok(None);
    };
    if doc.run == Run::All {
        return Ok(None);
    }
    let mut selected = BTreeMap::new();
    for pkg in doc.packages {
        for test in pkg.selected {
            let Some(owners) = plan.roots.get(&test.path) else {
                return Ok(None);
            };
            for root in owners {
                // Another workspace member may be the only reason Cargo
                // enabled this target. Excluding it can invalidate --test.
                if root.requires_features {
                    return Ok(None);
                }
                selected
                    .entry(root.package.clone())
                    .and_modify(|tests: &mut CargoTests| tests.include(&root.tests))
                    .or_insert_with(|| root.tests.clone());
            }
        }
        if pkg.tasks.iter().any(|task| task.unmapped.is_some())
            && let Some(name) = super::package_name(repo.packages, &pkg.dir)
            && members.values().any(|member| member == &name)
        {
            selected.insert(name, CargoTests::Package);
        }
    }
    // Excluding a workspace member can silently remove #[cfg(feature)] tests in
    // a package it depends on, even when the binary has no required-features.
    let features = plan
        .features
        .into_iter()
        .filter(|(package, _)| selected.contains_key(package))
        .flat_map(|(package, features)| {
            features
                .into_iter()
                .filter(|feature| feature != "default")
                .map(move |feature| format!("{package}/{feature}"))
        })
        .collect();
    Ok(Some(CargoSelection {
        packages: selected,
        features,
    }))
}

#[derive(Deserialize)]
struct UnitGraph {
    version: u32,
    roots: Vec<usize>,
    units: Vec<Unit>,
}

#[derive(Deserialize)]
struct Unit {
    pkg_id: String,
    target: Target,
    mode: String,
    dependencies: Vec<Dependency>,
    features: BTreeSet<String>,
}

#[derive(Deserialize)]
struct Target {
    name: String,
    kind: Vec<String>,
    #[serde(default, rename = "required-features")]
    required_features: Vec<String>,
    src_path: String,
}

#[derive(Deserialize)]
struct Dependency {
    index: usize,
}

struct TestRoot {
    package: String,
    tests: CargoTests,
    requires_features: bool,
    /// Whether `cargo test` runs tests of this root (a test harness or
    /// doctests), as opposed to a target it only compiles, such as an example.
    tested: bool,
    /// Whether the target root is below its owning package's directory, where
    /// the `cargo-test` adapter discovers tests. A root outside its package is
    /// not traced for that package even when another package's discovery
    /// happens to cover the same file.
    in_package: bool,
}

#[derive(Deserialize)]
struct Metadata {
    packages: Vec<MetadataPackage>,
}

#[derive(Deserialize)]
struct MetadataPackage {
    id: String,
    manifest_path: String,
}

#[cfg(feature = "rust")]
mod base;

/// A single Cargo graph on Windows can mix verbatim workspace paths with
/// ordinary dependency paths. Keep the original spelling for long paths
/// and simplify only when the native prefix comparison fails.
fn cargo_relative<'a>(src: &'a Path, root: &Path) -> Option<&'a Path> {
    src.strip_prefix(root)
        .or_else(|_| dunce::simplified(src).strip_prefix(dunce::simplified(root)))
        .ok()
}

impl UnitGraph {
    fn load(root: &Path, manifest: &Path, probe_env: &ProbeEnv) -> anyhow::Result<Self> {
        Self::load_excluding(root, manifest, probe_env, &[])
    }

    fn load_excluding(
        root: &Path,
        manifest: &Path,
        probe_env: &ProbeEnv,
        excluded: &[String],
    ) -> anyhow::Result<Self> {
        let mut command = probe_env.command("cargo", root);
        command.current_dir(root).args([
            "test",
            "--workspace",
            "--locked",
            "--offline",
            "-Z",
            "unstable-options",
            "--unit-graph",
        ]);
        for name in excluded {
            command.arg("--exclude").arg(name);
        }
        let output = command
            .arg("--manifest-path")
            .arg(manifest)
            .output()
            .context("could not ask Cargo for the test plan")?;
        ensure!(
            output.status.success(),
            "Cargo test plan unavailable (requires nightly Cargo with --unit-graph): {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
        let graph: UnitGraph =
            serde_json::from_slice(&output.stdout).context("invalid Cargo unit graph")?;
        ensure!(
            graph.version == 1 && !graph.roots.is_empty(),
            "unsupported or empty Cargo unit graph"
        );
        Ok(graph)
    }
}

pub(crate) struct TestPlan {
    // Cargo preserves the spelling of --manifest-path in its unit paths.
    // The trace canonicalizes the checkout, adding a verbatim prefix on Windows.
    #[cfg(feature = "rust")]
    cargo_root: PathBuf,
    #[cfg(feature = "rust")]
    graph: UnitGraph,
    #[cfg(feature = "rust")]
    probe_env: ProbeEnv,
    // Cargo can compile one source as several targets, even in different packages.
    roots: HashMap<String, Vec<TestRoot>>,
    features: BTreeMap<String, BTreeSet<String>>,
    // The same source can be built in several modes. Keep ordinary and
    // test-only dependencies distinct even when the source paths coincide.
    deps: BTreeMap<String, BTreeSet<(String, bool)>>,
    excluded: Vec<String>,
}

impl TestPlan {
    fn load(
        root: &Path,
        members: &HashMap<String, String>,
        excluded: &[String],
        probe_env: &ProbeEnv,
    ) -> anyhow::Result<Self> {
        let graph = UnitGraph::load_excluding(root, &root.join("Cargo.toml"), probe_env, excluded)?;
        let metadata_output = probe_env
            .command("cargo", root)
            .current_dir(root)
            .args([
                "metadata",
                "--format-version",
                "1",
                "--no-deps",
                "--offline",
            ])
            .output()
            .context("could not ask Cargo for package metadata")?;
        ensure!(
            metadata_output.status.success(),
            "Cargo package metadata unavailable: {}",
            String::from_utf8_lossy(&metadata_output.stderr).trim()
        );
        let metadata: Metadata = serde_json::from_slice(&metadata_output.stdout)
            .context("invalid Cargo package metadata")?;
        let package_dirs: HashMap<String, PathBuf> = metadata
            .packages
            .into_iter()
            .filter_map(|package| {
                let manifest =
                    turborepo_trace_core::fs::normalize(Path::new(&package.manifest_path));
                manifest.parent().map(|dir| (package.id, dir.to_path_buf()))
            })
            .collect();
        let mut roots = HashMap::<String, Vec<_>>::new();
        let mut deps = BTreeMap::<String, BTreeSet<_>>::new();
        let path = |unit: &Unit| -> anyhow::Result<String> {
            let src = turborepo_trace_core::fs::normalize(Path::new(&unit.target.src_path));
            let path = cargo_relative(&src, root).with_context(|| {
                format!(
                    "Cargo target {} is outside {}",
                    src.display(),
                    root.display()
                )
            })?;
            Ok(turborepo_trace_core::fs::graph_path(path).into_owned())
        };
        let in_package = |unit: &Unit| -> bool {
            let src = turborepo_trace_core::fs::normalize(Path::new(&unit.target.src_path));
            package_dirs
                .get(&unit.pkg_id)
                .is_some_and(|dir| cargo_relative(&src, dir).is_some())
        };
        // Only split library tests where that can save an integration binary.
        // In particular, a doctest-only library must not acquire a --lib run.
        let packages_with = |kind: &str| {
            graph
                .roots
                .iter()
                .filter_map(|&i| graph.units.get(i))
                .filter(|unit| unit.mode == "test" && unit.target.kind == [kind])
                .map(|unit| unit.pkg_id.as_str())
                .collect::<HashSet<_>>()
        };
        let libraries = packages_with("lib");
        let integrations = packages_with("test");
        let mut features = BTreeMap::new();
        for &i in &graph.roots {
            let unit = graph.units.get(i).context("invalid Cargo root")?;
            let name = members
                .get(&unit.pkg_id)
                .context("Cargo root missing from metadata")?;
            if let Some(other) = features.insert(name.clone(), unit.features.clone()) {
                ensure!(
                    other == unit.features,
                    "Cargo roots of {name} have different feature sets"
                );
            }
            let tests = if unit.mode == "test" && unit.target.kind == ["test"] {
                CargoTests::Integration(BTreeSet::from([unit.target.name.clone()]))
            } else if unit.target.kind == ["lib"]
                && matches!(unit.mode.as_str(), "test" | "doctest")
                && libraries.contains(unit.pkg_id.as_str())
                && integrations.contains(unit.pkg_id.as_str())
            {
                CargoTests::Library {
                    doctests: unit.mode == "doctest",
                }
            } else {
                CargoTests::Package
            };
            roots.entry(path(unit)?).or_default().push(TestRoot {
                package: name.clone(),
                tests,
                requires_features: !unit.target.required_features.is_empty(),
                tested: matches!(unit.mode.as_str(), "test" | "doctest"),
                in_package: in_package(unit),
            });
        }
        for unit in &graph.units {
            if !members.contains_key(&unit.pkg_id) {
                continue;
            }
            let edges = deps.entry(path(unit)?).or_default();
            let test = matches!(unit.mode.as_str(), "test" | "doctest");
            for dep in &unit.dependencies {
                let target = graph
                    .units
                    .get(dep.index)
                    .context("invalid Cargo dependency")?;
                if members.contains_key(&target.pkg_id) {
                    edges.insert((path(target)?, test));
                }
            }
        }
        Ok(Self {
            #[cfg(feature = "rust")]
            cargo_root: root.to_owned(),
            #[cfg(feature = "rust")]
            graph,
            #[cfg(feature = "rust")]
            probe_env: probe_env.clone(),
            roots,
            deps,
            features,
            excluded: excluded.to_vec(),
        })
    }

    /// Replace only workspace package links. In particular an `include_str!`
    /// of a target's source remains an input regardless of the Cargo graph.
    ///
    /// `inventory` is the graph's `cargo-test` test files. A test root the
    /// inventory does not hold (a target outside its package directory, which
    /// the adapter does not discover) has no traced inputs: the selection
    /// cannot tell whether it is affected, so it fails and every test runs.
    pub(crate) fn apply(
        &self,
        g: &impl GraphView,
        inventory: &NodeSet,
        patch: &mut Patch,
    ) -> anyhow::Result<Entries> {
        let node = |path: &str| {
            g.node_by_path(path)
                .with_context(|| format!("Cargo target missing from trace: {path}"))
        };
        let mut set = NodeSet::new(g.node_count());
        for (path, owners) in &self.roots {
            let n = node(path)?;
            // A build root (`cargo test` compiles examples) is no test: Cargo
            // runs no test of it, so the inventory need not know it. Every
            // owning package's test root must also be below its package
            // directory, where the adapter discovers tests.
            for root in owners.iter().filter(|root| root.tested) {
                ensure!(
                    root.in_package && inventory.contains(n),
                    "Cargo test target {path} is not a test the trace knows; the selection cannot \
                     decide whether it is affected"
                );
            }
            set.insert(n);
        }
        for (path, deps) in &self.deps {
            let from = node(path)?;
            // A cut removes *all* links between two files, so never cut a
            // package link that shares its endpoints with e.g. an embed.
            let keep: HashSet<_> = g
                .out_edges(from)
                .filter(|e| e.kind() != RefKind::Package)
                .filter_map(|e| e.to)
                .collect();
            for edge in g.out_edges(from) {
                if edge.kind() == RefKind::Package
                    && let Some(to) = edge.to
                    && self.deps.contains_key(g.path(to))
                    && !keep.contains(&to)
                {
                    patch.cut(from, to);
                }
            }
            for (target, test) in deps {
                let to = node(target)?;
                if from != to {
                    let attr = EdgeAttr::new(RefKind::Package, Phase::Build, RefFlags::NONE);
                    patch.edge(
                        from,
                        to,
                        if *test { attr.test() } else { attr },
                        "cargo test --unit-graph",
                    );
                }
            }
        }
        Ok(Entries {
            set,
            missing: Vec::new(),
        })
    }
}
