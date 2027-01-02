use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    io::Write as _,
    path::{Path, PathBuf},
};

use anyhow::{Context, ensure};
use serde::{Deserialize, Serialize};
use turborepo_repository::toolchain::ProbeEnv;
use turborepo_trace_graph::{EdgeAttr, GraphView, NodeSet, Patch, Phase, RefFlags, RefKind};

use super::{
    ChangeInput, Error, Framework, Repo, run_selection, scm_source, supported, unsupported_config,
};
use crate::{
    affected::Entries,
    selection::{GraphFreshness, Run},
};

const SELECTION_REPORT_ENV: &str = "TURBO_TRACE_CARGO_SELECTION_REPORT";
const SELECTION_REPORT_SCHEMA: &str = "turbotrace-cargo-selection-report";
const SELECTION_REPORT_VERSION: u32 = 1;

#[derive(Debug, Serialize)]
struct CargoSelectionReport {
    schema: &'static str,
    version: u32,
    outcome: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    fallback: Option<FallbackCause>,
    #[serde(skip_serializing_if = "Option::is_none")]
    base: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    head: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    changed_file_count: Option<usize>,
    workspace_members: Vec<String>,
    workspace_member_ids: Vec<String>,
    configured_exclusions: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    graph_freshness: Option<GraphFreshness>,
    source_only: bool,
    selected_roots: Vec<SelectedRootReport>,
    unselected_roots: Vec<String>,
    unmapped_packages: Vec<UnmappedPackageReport>,
    selected_packages: BTreeMap<String, SelectedPackagePlan>,
    features: Vec<String>,
    skip_exact: Vec<String>,
}

#[derive(Debug, Serialize)]
struct FallbackCause {
    kind: &'static str,
    detail: String,
}

#[derive(Debug, Serialize)]
struct SelectedRootReport {
    path: String,
    reason: super::Reason,
    owners: Vec<RootOwnerReport>,
}

#[derive(Debug, Serialize)]
struct RootOwnerReport {
    package: String,
    plan: SelectedPackagePlan,
    doctest: bool,
    requires_features: bool,
}

#[derive(Debug, Serialize)]
struct UnmappedPackageReport {
    package: String,
    dir: String,
    tasks: Vec<UnmappedTaskReport>,
}

#[derive(Debug, Serialize)]
struct UnmappedTaskReport {
    name: String,
    detail: String,
}

#[derive(Debug, Serialize)]
struct SelectedPackagePlan {
    kind: &'static str,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    targets: Vec<String>,
    doctests: bool,
}

impl SelectedPackagePlan {
    fn from_cargo_tests(tests: &CargoTests) -> Self {
        match tests {
            CargoTests::Package => Self {
                kind: "package",
                targets: Vec::new(),
                doctests: false,
            },
            CargoTests::Integration(names) => Self {
                kind: "integration",
                targets: names.iter().cloned().collect(),
                doctests: false,
            },
            CargoTests::Library { doctests } => Self {
                kind: "library",
                targets: Vec::new(),
                doctests: *doctests,
            },
        }
    }
}

fn selection_report_path(probe_env: &ProbeEnv) -> Option<PathBuf> {
    probe_env
        .var_os(SELECTION_REPORT_ENV)
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
}

fn write_selection_report(path: Option<&Path>, report: &CargoSelectionReport) -> Result<(), Error> {
    let Some(path) = path else {
        return Ok(());
    };
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent).map_err(|source| Error::Io {
            operation: "create cargo selection report directory",
            source,
        })?;
    }
    if path.extension().and_then(|ext| ext.to_str()) == Some("jsonl") {
        let mut body = serde_json::to_vec(report)
            .map_err(|err| Error::Failed(format!("serialize cargo selection report: {err}")))?;
        body.push(b'\n');
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .map_err(|source| Error::Io {
                operation: "open cargo selection report",
                source,
            })?;
        return file.write_all(&body).map_err(|source| Error::Io {
            operation: "append cargo selection report",
            source,
        });
    }
    let body = serde_json::to_vec_pretty(report)
        .map_err(|err| Error::Failed(format!("serialize cargo selection report: {err}")))?;
    std::fs::write(path, body).map_err(|source| Error::Io {
        operation: "write cargo selection report",
        source,
    })
}

fn base_report(
    base: Option<&str>,
    head: Option<&str>,
    members: &HashMap<String, String>,
    excluded: &[String],
) -> CargoSelectionReport {
    let workspace_members: Vec<String> = members
        .values()
        .cloned()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let workspace_member_ids: Vec<String> = members
        .keys()
        .cloned()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    CargoSelectionReport {
        schema: SELECTION_REPORT_SCHEMA,
        version: SELECTION_REPORT_VERSION,
        outcome: "fallback",
        fallback: None,
        base: base.map(str::to_owned),
        head: head.map(str::to_owned),
        changed_file_count: None,
        workspace_members,
        workspace_member_ids,
        configured_exclusions: excluded.to_vec(),
        graph_freshness: None,
        source_only: false,
        selected_roots: Vec::new(),
        unselected_roots: Vec::new(),
        unmapped_packages: Vec::new(),
        selected_packages: BTreeMap::new(),
        features: Vec::new(),
        skip_exact: Vec::new(),
    }
}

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
}

impl CargoSelection {
    /// Cargo flags before `--` that narrow the workspace test invocation for
    /// `crates`. Shared between same-revision parity verification and CLI
    /// execution so both inspect the exact same Cargo command.
    pub fn cargo_args(&self, crates: &BTreeSet<String>) -> Vec<String> {
        if self.packages.is_empty() {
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
    let report_path = selection_report_path(probe_env);
    let mut report = report_path
        .as_ref()
        .map(|_| base_report(base.as_deref(), head.as_deref(), members, excluded));

    if !cfg!(windows)
        && let Err(err) = supported()
    {
        if let Some(report) = &mut report {
            report.outcome = "error";
            report.fallback = Some(FallbackCause {
                kind: "unsupported_platform",
                detail: err.to_string(),
            });
            let _ = write_selection_report(report_path.as_deref(), report);
        }
        return Err(err);
    }
    if let Some(reason) = unsupported_config(repo) {
        if let Some(report) = &mut report {
            report.fallback = Some(FallbackCause {
                kind: "unsupported_config",
                detail: reason,
            });
            write_selection_report(report_path.as_deref(), report)?;
        }
        return Ok(None);
    }
    if members.is_empty() {
        if let Some(report) = &mut report {
            report.fallback = Some(FallbackCause {
                kind: "empty_members",
                detail: "no Cargo workspace members".to_owned(),
            });
            write_selection_report(report_path.as_deref(), report)?;
        }
        return Ok(None);
    }
    let (source, changed) = match scm_source(repo, base.as_deref(), head.as_deref()) {
        Ok(pair) => pair,
        Err(err) => {
            if let Some(report) = &mut report {
                report.fallback = Some(FallbackCause {
                    kind: "scm_unavailable",
                    detail: err,
                });
                write_selection_report(report_path.as_deref(), report)?;
            }
            return Ok(None);
        }
    };
    if let Some(report) = &mut report {
        report.changed_file_count = Some(changed);
    }
    if changed == 0 {
        if let Some(report) = &mut report {
            report.fallback = Some(FallbackCause {
                kind: "no_changes",
                detail: "no changed files reported by SCM".to_owned(),
            });
            write_selection_report(report_path.as_deref(), report)?;
        }
        return Ok(None);
    }
    let plan = match TestPlan::load(repo.root.as_std_path(), members, excluded, probe_env) {
        Ok(plan) => plan,
        Err(err) => {
            if let Some(report) = &mut report {
                report.outcome = "error";
                report.fallback = Some(FallbackCause {
                    kind: "test_plan_failed",
                    detail: format!("{err:#}"),
                });
                let _ = write_selection_report(report_path.as_deref(), report);
            }
            return Err(err.into());
        }
    };
    let mut doc = match crate::commands::finish_anyhow(run_selection(
        repo,
        ChangeInput::Source(source),
        vec![Framework::CargoTest.as_str().to_owned()],
        false,
        Some(&plan),
    )) {
        Ok(doc) => doc,
        Err(err) => {
            if let Some(report) = &mut report {
                report.fallback = Some(FallbackCause {
                    kind: "selection_failed",
                    detail: format!("{err:#}"),
                });
                write_selection_report(report_path.as_deref(), report)?;
            }
            return Ok(None);
        }
    };
    if let Some(report) = &mut report {
        report.graph_freshness = doc.graph_freshness.clone();
        report.source_only = doc.source_only;
    }
    if doc.run == Run::All {
        if let Some(report) = &mut report {
            report.fallback = Some(FallbackCause {
                kind: "run_all",
                detail: format!("{}: {}", doc.reason.code, doc.reason.detail),
            });
            write_selection_report(report_path.as_deref(), report)?;
        }
        return Ok(None);
    }
    let mut selected = BTreeMap::new();
    let mut selected_roots = Vec::new();
    let mut unselected_roots = Vec::new();
    let mut unmapped_packages = Vec::new();
    for pkg in doc.packages {
        if report.is_some() {
            unselected_roots.extend(pkg.unselected);
        }
        for test in pkg.selected {
            let Some(owners) = plan.roots.get(&test.path) else {
                if let Some(report) = &mut report {
                    report.selected_roots = selected_roots;
                    report.unselected_roots = unselected_roots;
                    report.fallback = Some(FallbackCause {
                        kind: "unknown_root",
                        detail: format!(
                            "selected path missing from Cargo test plan: {}",
                            test.path
                        ),
                    });
                    write_selection_report(report_path.as_deref(), report)?;
                }
                return Ok(None);
            };
            let mut owner_reports = Vec::new();
            for root in owners {
                if root.requires_features {
                    if let Some(report) = &mut report {
                        report.selected_roots = selected_roots;
                        report.unselected_roots = unselected_roots;
                        report.fallback = Some(FallbackCause {
                            kind: "requires_features",
                            detail: format!(
                                "target {} in {} declares required-features",
                                test.path, root.package
                            ),
                        });
                        write_selection_report(report_path.as_deref(), report)?;
                    }
                    return Ok(None);
                }
                if report.is_some() {
                    #[cfg(feature = "rust")]
                    let doctest = root.doctest;
                    #[cfg(not(feature = "rust"))]
                    let doctest = false;
                    owner_reports.push(RootOwnerReport {
                        package: root.package.clone(),
                        plan: SelectedPackagePlan::from_cargo_tests(&root.tests),
                        doctest,
                        requires_features: root.requires_features,
                    });
                }
                selected
                    .entry(root.package.clone())
                    .and_modify(|tests: &mut CargoTests| tests.include(&root.tests))
                    .or_insert_with(|| root.tests.clone());
            }
            if report.is_some() {
                selected_roots.push(SelectedRootReport {
                    path: test.path,
                    reason: test.reason,
                    owners: owner_reports,
                });
            }
        }
        if pkg.tasks.iter().any(|task| task.unmapped.is_some())
            && let Some(name) = super::package_name(repo.packages, &pkg.dir)
            && members.values().any(|member| member == &name)
        {
            // Only an unmapped task that actually adds a Cargo package can
            // introduce harnesses outside the analyzed set.
            if report.is_some() {
                let tasks = pkg
                    .tasks
                    .iter()
                    .filter_map(|task| {
                        task.unmapped.as_ref().map(|detail| UnmappedTaskReport {
                            name: task.name.clone(),
                            detail: detail.clone(),
                        })
                    })
                    .collect();
                unmapped_packages.push(UnmappedPackageReport {
                    package: name.clone(),
                    dir: pkg.dir,
                    tasks,
                });
            }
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
    let selection = CargoSelection {
        skip_exact: doc.skip_exact,
        harness_names: doc.harness_names,
        source_only: doc.source_only,
        packages: selected,
        features,
    };
    let proposed_args = selection.cargo_args(&eligible);
    if !proposed_args.is_empty() {
        let Ok(proposed) = UnitGraph::load_with_args(
            &plan.cargo_root,
            &plan.cargo_root.join("Cargo.toml"),
            &plan.probe_env,
            &plan.excluded,
            &proposed_args,
        ) else {
            tracing::debug!(
                args = ?proposed_args,
                "same-revision Cargo unit-graph proof unavailable; keeping full build"
            );
            if let Some(report) = &mut report {
                report.fallback = Some(FallbackCause {
                    kind: "unit_graph_unavailable",
                    detail: "could not load the proposed Cargo unit graph".to_owned(),
                });
                write_selection_report(report_path.as_deref(), report)?;
            }
            return Ok(None);
        };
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
                "same-revision Cargo unit-graph parity mismatch; keeping full build"
            );
            if let Some(report) = &mut report {
                report.fallback = Some(FallbackCause {
                    kind: "unit_graph_mismatch",
                    detail: mismatch.to_string(),
                });
                write_selection_report(report_path.as_deref(), report)?;
            }
            return Ok(None);
        }
    }
    if let Some(report) = &mut report {
        selected_roots.sort_by(|a, b| a.path.cmp(&b.path));
        unselected_roots.sort();
        unselected_roots.dedup();
        report.outcome = "selected";
        report.selected_roots = selected_roots;
        report.unselected_roots = unselected_roots;
        report.unmapped_packages = unmapped_packages;
        report.selected_packages = selection
            .packages
            .iter()
            .map(|(pkg, plan)| (pkg.clone(), SelectedPackagePlan::from_cargo_tests(plan)))
            .collect();
        report.features = selection.features.iter().cloned().collect();
        report.skip_exact = selection.skip_exact.iter().cloned().collect();
        write_selection_report(report_path.as_deref(), report)?;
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
