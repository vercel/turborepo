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
            (tests, _) => *tests = Self::Package,
        }
    }
}

/// Whether Cargo's build command may be narrowed with `--exclude` / `--lib` /
/// `--test` or must preserve the full workspace compilation context.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CargoBuildPlan {
    /// Same-revision Cargo unit-graph parity verified that `cargo_args` keeps
    /// identical compilation features and target resolution for every retained
    /// unit.
    #[default]
    Narrowed,
    /// Shrinking the Cargo build was not proven equivalent (unit-graph parity
    /// mismatch or proof unavailable). Preserve the full workspace compilation
    /// context and apply this selection at test execution time.
    FullWorkspace,
}

/// Test targets and the package features Cargo enabled for them in the
/// workspace.
#[derive(Debug, Default)]
pub struct CargoSelection {
    /// Exact libtest names safe to skip in every target of this invocation.
    pub skip_exact: BTreeSet<String>,
    /// All names in the shared harnesses when configured skips can be expanded.
    pub harness_names: Option<BTreeSet<String>>,
    /// Every edit is source trivia with no selected byte reader.
    pub source_only: bool,
    /// Tests selected by package name.
    pub packages: BTreeMap<String, CargoTests>,
    /// Non-default features, qualified by package for Cargo's `--features`.
    pub features: BTreeSet<String>,
    /// Whether the build command itself may be narrowed or must preserve the
    /// full workspace build.
    pub build_plan: CargoBuildPlan,
}

impl CargoSelection {
    /// Cargo flags before `--` that narrow the workspace test invocation for
    /// `crates`. Returns an empty list when [`Self::build_plan`] is
    /// [`CargoBuildPlan::FullWorkspace`], preventing unverified `--exclude`
    /// flags from altering Cargo feature unification.
    pub fn cargo_args(&self, crates: &BTreeSet<String>) -> Vec<String> {
        if self.packages.is_empty() || self.build_plan == CargoBuildPlan::FullWorkspace {
            return Vec::new();
        }
        let mut args: Vec<_> = crates
            .iter()
            .filter(|name| !self.packages.contains_key(*name))
            .flat_map(|name| ["--exclude".to_owned(), name.clone()])
            .collect();
        if !args.is_empty() {
            for feature in &self.features {
                args.push(format!("--features={feature}"));
            }
        }
        if self
            .packages
            .values()
            .all(|tests| matches!(tests, CargoTests::Integration(_)))
        {
            let names: BTreeSet<&String> = self
                .packages
                .values()
                .flat_map(|tests| match tests {
                    CargoTests::Integration(names) => names.iter(),
                    _ => unreachable!(),
                })
                .collect();
            for name in names {
                args.extend(["--test".to_owned(), name.clone()]);
            }
        } else if self
            .packages
            .values()
            .all(|tests| matches!(tests, CargoTests::Library { doctests: false }))
        {
            args.push("--lib".to_owned());
        }
        args
    }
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
    let Ok(mut doc) = crate::commands::finish_anyhow(run_selection(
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
            // Only an unmapped task that actually adds a Cargo package can
            // introduce harnesses outside the analyzed set.
            doc.skip_exact.clear();
            doc.harness_names = None;
            selected.insert(name, CargoTests::Package);
        }
    }
    let eligible: BTreeSet<String> = members
        .values()
        .filter(|name| !excluded.iter().any(|excluded| excluded == *name))
        .cloned()
        .collect();
    selected.retain(|name, _| eligible.contains(name));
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
    let mut selection = CargoSelection {
        skip_exact: doc.skip_exact,
        harness_names: doc.harness_names,
        source_only: doc.source_only,
        packages: selected,
        features,
        build_plan: CargoBuildPlan::Narrowed,
    };
    let proposed_args = selection.cargo_args(&eligible);
    if !proposed_args.is_empty() {
        match UnitGraph::load_with_args(
            &plan.cargo_root,
            &plan.cargo_root.join("Cargo.toml"),
            &plan.probe_env,
            &plan.excluded,
            &proposed_args,
        ) {
            Ok(proposed) => {
                if let Err(mismatch) = parity::verify(
                    &plan.graph,
                    &proposed,
                    &plan.cargo_root,
                    members,
                    &selection,
                ) {
                    tracing::debug!(
                        args = ?proposed_args,
                        reason = %mismatch,
                        "same-revision Cargo unit-graph parity mismatch; keeping full build and \
                         filtering test execution"
                    );
                    selection.build_plan = CargoBuildPlan::FullWorkspace;
                }
            }
            Err(_) => {
                tracing::debug!(
                    args = ?proposed_args,
                    "same-revision Cargo unit-graph proof unavailable; keeping full build and \
                     filtering test execution"
                );
                selection.build_plan = CargoBuildPlan::FullWorkspace;
            }
        }
    }
    Ok(Some(selection))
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
    #[serde(default)]
    profile: Option<serde_json::Value>,
    #[serde(default)]
    platform: Option<String>,
    mode: String,
    dependencies: Vec<Dependency>,
    features: BTreeSet<String>,
}

#[derive(Deserialize)]
struct Target {
    name: String,
    kind: Vec<String>,
    #[serde(default)]
    crate_types: Vec<String>,
    #[serde(default)]
    edition: Option<String>,
    #[serde(default)]
    doc: Option<bool>,
    #[serde(default)]
    doctest: Option<bool>,
    #[serde(default)]
    test: Option<bool>,
    #[serde(default, rename = "required-features")]
    required_features: Vec<String>,
    src_path: String,
}

#[derive(Deserialize)]
struct Dependency {
    index: usize,
    #[serde(default)]
    extern_crate_name: Option<String>,
    #[serde(default)]
    public: bool,
    #[serde(default)]
    noprelude: bool,
    #[serde(default)]
    nounused: bool,
}

struct TestRoot {
    package: String,
    tests: CargoTests,
    requires_features: bool,
    tested: bool,
    #[cfg(feature = "rust")]
    doctest: bool,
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
mod parity;

fn cargo_relative<'a>(src: &'a Path, root: &Path) -> Option<&'a Path> {
    src.strip_prefix(root)
        .or_else(|_| dunce::simplified(src).strip_prefix(dunce::simplified(root)))
        .ok()
}

impl UnitGraph {
    fn load_excluding(
        root: &Path,
        manifest: &Path,
        probe_env: &ProbeEnv,
        excluded: &[String],
    ) -> anyhow::Result<Self> {
        Self::load_with_args(root, manifest, probe_env, excluded, &[])
    }

    fn load_with_args(
        root: &Path,
        manifest: &Path,
        probe_env: &ProbeEnv,
        excluded: &[String],
        extra_args: &[String],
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
        command.args(extra_args);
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
    cargo_root: PathBuf,
    graph: UnitGraph,
    pub(crate) probe_env: ProbeEnv,
    roots: HashMap<String, Vec<TestRoot>>,
    features: BTreeMap<String, BTreeSet<String>>,
    deps: BTreeMap<String, BTreeSet<(String, bool)>>,
    #[cfg(feature = "rust")]
    pub(crate) externs: BTreeMap<String, BTreeSet<(String, String)>>,
    excluded: Vec<String>,
}

impl TestPlan {
    #[cfg(feature = "rust")]
    pub(crate) fn runs_doctests(&self, target: &str) -> bool {
        self.roots[target].iter().any(|owner| owner.doctest)
    }

    /// All test binaries which can share a Cargo invocation with the selected
    /// roots. Even a sibling harness can contain an identically named test.
    #[cfg(feature = "rust")]
    pub(crate) fn harnesses<'a>(&'a self, paths: &BTreeSet<&str>) -> Option<BTreeSet<&'a str>> {
        let mut packages = HashSet::new();
        let mut integrations = BTreeSet::<&String>::new();
        let mut only_integrations = true;
        for path in paths {
            for owner in self.roots.get(*path)? {
                packages.insert(&owner.package);
                if let CargoTests::Integration(names) = &owner.tests {
                    integrations.extend(names);
                } else {
                    only_integrations = false;
                }
            }
        }
        let mut targets = BTreeSet::new();
        for (path, owners) in &self.roots {
            // `--test` runs the union of target names in each selected
            // package. Libraries and other binaries won't see these filters.
            if owners.iter().any(|owner| {
                if !owner.tested || !packages.contains(&owner.package) {
                    return false;
                }
                if !only_integrations {
                    return true;
                }
                match &owner.tests {
                    CargoTests::Integration(names) => {
                        names.iter().any(|n| integrations.contains(n))
                    }
                    _ => false,
                }
            }) {
                targets.insert(path.as_str());
            }
        }
        Some(targets)
    }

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
        #[cfg(feature = "rust")]
        let mut externs = BTreeMap::<String, BTreeSet<_>>::new();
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
                #[cfg(feature = "rust")]
                doctest: unit.mode == "doctest",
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
                    #[cfg(feature = "rust")]
                    if let Some(name) = &dep.extern_crate_name
                        && target.target.kind == ["lib"]
                    {
                        externs
                            .entry(path(unit)?)
                            .or_default()
                            .insert((name.clone(), path(target)?));
                    }
                    edges.insert((path(target)?, test));
                }
            }
        }
        Ok(Self {
            cargo_root: root.to_owned(),
            graph,
            probe_env: probe_env.clone(),
            roots,
            deps,
            #[cfg(feature = "rust")]
            externs,
            features,
            excluded: excluded.to_vec(),
        })
    }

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
