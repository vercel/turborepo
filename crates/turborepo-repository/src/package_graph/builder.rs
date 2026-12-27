use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    sync::Arc,
};

use miette::Diagnostic;
use petgraph::graph::{Graph, NodeIndex};
use tracing::warn;
use turbopath::{AbsoluteSystemPath, AbsoluteSystemPathBuf, AnchoredSystemPathBuf};
use turborepo_lockfiles::Lockfile;

use super::{
    ExternalResolutionKnowledge, JavaScriptFacts, PackageGraph, PackageName, PackageNode,
    dep_splitter::{ManifestRelationshipClassifier, WorkspaceNameIndex, WorkspacePathIndex},
};
use crate::{
    bootstrap::{
        ContributorOptions, ContributorPlan, Registry,
        javascript::{JavaScriptWorkspace, PackageManagerFallback, ResolvedJavaScript},
    },
    discovery::{self, LocalPackageDiscoveryBuilder, PackageDiscovery, PackageDiscoveryBuilder},
    external_resolution::{ExternalResolutionDomain, ExternalResolutionGeneration},
    knowledge::{
        PackageScopeObservation, RelationshipGroup, RelationshipKnowledge, RepositoryKnowledge,
        ScopeKind, WorkspaceRootObservation,
    },
    package_json::{DependencyKind, PackageJson, PackageJsonLoader},
    package_manager::JsPackageManager,
    relationships::{Relationship, RelationshipTarget},
    repo_files::RepoFiles,
    toolchain::{
        DiscoveredPackage, DiscoveredPackageParts, DiscoveredPackageScopes, DiscoveredPackages,
        DiscoveredScopeKind, JavaScriptContributorFactory, JavaScriptContributorInputs,
        JavaScriptToolchain, ProbeEnv, RepositoryContributor, ToolchainId,
    },
};

pub struct PackageGraphBuilder<'a> {
    repo_root: &'a AbsoluteSystemPath,
    /// The calling invocation's parsed repository files, shared by discovery,
    /// lockfile reading, and dependency splitting.
    repo_files: RepoFiles,
    /// The root `package.json`, when the repository has one. Absent for a
    /// pure Cargo workspace (`futureFlags.experimentalCargoWorkspaces` with
    /// no root `package.json`): there is no JavaScript project, so no
    /// package manager, lockfile, or root manifest to resolve.
    root_package_json: Option<PackageJson>,
    is_single_package: bool,
    package_jsons: Option<HashMap<AbsoluteSystemPathBuf, PackageJson>>,
    package_json_loader: Option<Arc<dyn PackageJsonLoader>>,
    lockfile: Option<Arc<dyn Lockfile>>,
    load_lockfile: bool,
    package_discovery: PackageDiscoveryStrategy,
    package_manager: Option<JsPackageManager>,
    resolved_javascript: Option<ResolvedJavaScript>,
    /// Builds the JavaScript contributor behind the repository traits.
    javascript_factory: Option<JavaScriptContributorFactory>,
    /// Toolchains registered in addition to JavaScript (e.g. Cargo when
    /// `futureFlags.experimentalCargoWorkspaces` is enabled). Their packages
    /// are discovered alongside JavaScript packages.
    extra_contributors: Vec<Arc<dyn RepositoryContributor>>,
    extra_resolution_diffs: Vec<Arc<dyn crate::resolution_diff::ResolutionDiff>>,
    /// Resolve registry contributors at construction, after all builder options
    /// are known. Only adapters recognizing this repository root participate.
    bootstrap_registries: Vec<Registry>,
    bootstrap_plans: Vec<ContributorPlan>,
    /// The caller will load every contributor, so lazy construction may start
    /// their toolchain subprocesses up front.
    prefetch_contributors: bool,
    /// Managed-tool overrides passed to each contributor's toolchain probes.
    probe_env: ProbeEnv,
}

enum PackageDiscoveryStrategy {
    Local(Box<LocalPackageDiscoveryBuilder>),
    Supplied(Box<dyn PackageDiscovery + Send + Sync>),
}

impl PackageDiscoveryStrategy {
    fn with_resolved_javascript(self, resolved: Option<ResolvedJavaScript>) -> Self {
        match self {
            Self::Local(builder) => {
                Self::Local(Box::new((*builder).with_resolved_javascript(resolved)))
            }
            Self::Supplied(discovery) => Self::Supplied(discovery),
        }
    }

    fn build(
        self,
    ) -> Result<Box<dyn PackageDiscovery + Send + Sync>, crate::package_manager::Error> {
        match self {
            Self::Local(builder) => Ok(Box::new((*builder).build()?)),
            Self::Supplied(discovery) => Ok(discovery),
        }
    }
}

#[derive(Debug, Diagnostic, thiserror::Error)]
pub enum Error {
    #[error("Could not resolve workspace.")]
    #[diagnostic(transparent)]
    PackageManager(#[from] crate::package_manager::Error),
    #[error(
        "Failed to add workspace \"{name}\" from \"{path}\", it already exists at \
         \"{existing_path}\". Rename one package or module so every Turborepo package identity is \
         unique."
    )]
    DuplicateWorkspace {
        name: String,
        path: String,
        existing_path: String,
    },
    #[error("Path error: {0}")]
    Path(#[from] turbopath::PathError),
    #[diagnostic(transparent)]
    #[error(transparent)]
    PackageJson(#[from] crate::package_json::Error),
    #[error("package.json must have a name field:\n{0}")]
    PackageJsonMissingName(AbsoluteSystemPathBuf),
    #[error("package definition {path} is outside repository root {repository_root}")]
    DefinitionOutsideRepository {
        path: AbsoluteSystemPathBuf,
        repository_root: AbsoluteSystemPathBuf,
    },
    #[error("external resolution generation failed: {0}")]
    ExternalResolution(#[source] ExternalResolutionSource),
    #[error("native task knowledge generation failed: {0}")]
    NativeTasks(#[from] crate::native_tasks::NativeTaskError),
    #[error("Task contract knowledge error: {0}")]
    TaskContracts(#[from] crate::task_contracts::TaskContractError),
    #[error("Prune knowledge error: {0}")]
    PruneKnowledge(#[from] crate::prune_knowledge::Error),
    #[error("change knowledge is invalid: {0}")]
    ChangeKnowledge(#[from] crate::change_knowledge::Error),
    #[error("package definition {path} is claimed by both {existing_identity} and {identity}")]
    DuplicateDefinitionPath {
        path: AnchoredSystemPathBuf,
        identity: String,
        existing_identity: String,
    },
    #[error("package or aggregate scope at {path} uses reserved root identity //")]
    ReservedRootIdentity { path: AnchoredSystemPathBuf },
    #[error("relationship source {identity} has no authoritative repository scope")]
    UnknownRelationshipSource { identity: String },
    #[error("internal relationship target {identity} has no authoritative repository scope")]
    UnknownRelationshipTarget { identity: String },
    #[error("repository contributor {id} was registered more than once")]
    DuplicateContributor { id: ToolchainId },
    #[error(
        "toolchain {toolchain} contributed multiple workspace roots: accepted {accepted_kind} \
         root {accepted_root}, conflicting {conflicting_kind} root {conflicting_root}"
    )]
    MultipleWorkspaceRoots {
        toolchain: ToolchainId,
        accepted_kind: String,
        accepted_root: AnchoredSystemPathBuf,
        conflicting_kind: String,
        conflicting_root: AnchoredSystemPathBuf,
    },
    #[error("{kind} workspace root {path} is outside repository root {repository_root}")]
    WorkspaceRootOutsideRepository {
        kind: String,
        path: AbsoluteSystemPathBuf,
        repository_root: AbsoluteSystemPathBuf,
    },
    #[error("ecosystem {toolchain} contributed packages without a workspace root")]
    MissingWorkspaceRoot { toolchain: ToolchainId },
    #[error(transparent)]
    Lockfile(#[from] turborepo_lockfiles::Error),
    #[error(transparent)]
    Discovery(#[from] crate::discovery::Error),
    #[error(transparent)]
    Contribution(Box<dyn std::error::Error + Send + Sync>),
    #[error(transparent)]
    Bootstrap(#[from] crate::bootstrap::BootstrapError),
    #[error("JavaScript contributor factory is not registered for this graph")]
    MissingJavaScriptContributor,
}

/// Failure while constructing the external-resolution generation.
#[derive(Debug, thiserror::Error)]
pub enum ExternalResolutionSource {
    #[error(transparent)]
    JavaScript(#[from] crate::package_graph::ResolutionError),
    #[error(transparent)]
    Generation(#[from] crate::external_resolution::ExternalResolutionError),
}

// JavaScript contribution errors map onto the pre-existing variants rather than
// new ones: consumers match on `Error::PackageJson` (diagnostic rendering,
// io-NotFound telemetry in the run builder), and those contracts must not
// depend on whether the error surfaced through a contributor.
impl From<crate::toolchain::Error> for Error {
    fn from(err: crate::toolchain::Error) -> Self {
        match err {
            crate::toolchain::Error::Discovery(err) => Error::Discovery(err),
            crate::toolchain::Error::Descriptor(err) => Error::PackageJson(err),
            crate::toolchain::Error::Failed(err) => Error::Contribution(err),
        }
    }
}

impl From<crate::knowledge::Error> for Error {
    fn from(error: crate::knowledge::Error) -> Self {
        match error {
            crate::knowledge::Error::DuplicateScope {
                name,
                path,
                existing_path,
            } => Error::DuplicateWorkspace {
                name,
                path: path.to_string(),
                existing_path: existing_path.to_string(),
            },
            crate::knowledge::Error::DefinitionOutsideRepository {
                path,
                repository_root,
            } => Error::DefinitionOutsideRepository {
                path,
                repository_root,
            },
            crate::knowledge::Error::DuplicateDefinitionPath {
                path,
                identity,
                existing_identity,
            } => Error::DuplicateDefinitionPath {
                path,
                identity,
                existing_identity,
            },
            crate::knowledge::Error::MultipleWorkspaceRoots {
                toolchain,
                accepted_kind,
                accepted_root,
                conflicting_kind,
                conflicting_root,
            } => Error::MultipleWorkspaceRoots {
                toolchain,
                accepted_kind,
                accepted_root,
                conflicting_kind,
                conflicting_root,
            },
            crate::knowledge::Error::WorkspaceRootOutsideRepository {
                kind,
                path,
                repository_root,
            } => Error::WorkspaceRootOutsideRepository {
                kind,
                path,
                repository_root,
            },
            crate::knowledge::Error::MissingWorkspaceRoot { toolchain } => {
                Error::MissingWorkspaceRoot { toolchain }
            }
            crate::knowledge::Error::ReservedRootIdentity { path } => {
                Error::ReservedRootIdentity { path }
            }
            crate::knowledge::Error::UnknownRelationshipSource { identity } => {
                Error::UnknownRelationshipSource { identity }
            }
            crate::knowledge::Error::UnknownRelationshipTarget { identity } => {
                Error::UnknownRelationshipTarget { identity }
            }
            crate::knowledge::Error::Path(error) => Error::Path(error),
        }
    }
}

impl<'a> PackageGraphBuilder<'a> {
    pub fn new(repo_root: &'a AbsoluteSystemPath, root_package_json: PackageJson) -> Self {
        Self::new_optional(repo_root, Some(root_package_json))
    }

    /// Build over a repository that may have no root `package.json`. When
    /// `root_package_json` is `None`, the JavaScript contributor supplies
    /// nothing (no package manager, no lockfile); the graph is populated
    /// entirely by the extra contributors registered via
    /// [`PackageGraphBuilder::with_contributor`] (Cargo). When it is `Some`,
    /// this behaves exactly like [`PackageGraphBuilder::new`].
    pub fn new_optional(
        repo_root: &'a AbsoluteSystemPath,
        root_package_json: Option<PackageJson>,
    ) -> Self {
        let mut package_discovery = LocalPackageDiscoveryBuilder::new(
            repo_root.to_owned(),
            None,
            root_package_json.clone(),
        );
        package_discovery.with_turbo_json_discovery(false);

        Self {
            package_discovery: PackageDiscoveryStrategy::Local(Box::new(package_discovery)),
            repo_root,
            repo_files: RepoFiles::new(),
            root_package_json,
            is_single_package: false,
            package_jsons: None,
            package_json_loader: None,
            lockfile: None,
            load_lockfile: true,
            package_manager: None,
            resolved_javascript: None,
            javascript_factory: None,
            extra_contributors: Vec::new(),
            extra_resolution_diffs: Vec::new(),
            bootstrap_registries: Vec::new(),
            bootstrap_plans: Vec::new(),
            prefetch_contributors: false,
            probe_env: ProbeEnv::default(),
        }
    }

    pub fn with_allow_no_package_manager(mut self, allow_no_package_manager: bool) -> Self {
        if let PackageDiscoveryStrategy::Local(builder) = &mut self.package_discovery {
            builder.with_allow_no_package_manager(allow_no_package_manager);
        }
        self
    }

    pub fn with_package_manager(mut self, package_manager: JsPackageManager) -> Self {
        self.package_manager = Some(package_manager);
        if let PackageDiscoveryStrategy::Local(builder) = &mut self.package_discovery {
            builder.with_package_manager(Some(package_manager));
        }
        self
    }

    /// Share the calling invocation's parsed repository files with this graph
    /// and with workspace discovery.
    pub fn with_repo_files(mut self, repo_files: RepoFiles) -> Self {
        self.repo_files = repo_files.clone();
        if let PackageDiscoveryStrategy::Local(builder) = &mut self.package_discovery {
            builder.with_repo_files(repo_files);
        }
        self
    }
}

impl<'a> PackageGraphBuilder<'a> {
    /// Use the workspace resolution already performed for this repository
    /// instead of resolving its package manager and workspace configuration
    /// again.
    pub fn with_resolved_javascript(mut self, resolved: Option<ResolvedJavaScript>) -> Self {
        self.resolved_javascript = resolved;
        self
    }

    /// Register the JavaScript contributor factory that construction uses when
    /// a root `package.json` is present.
    pub fn with_javascript_factory(mut self, factory: JavaScriptContributorFactory) -> Self {
        self.javascript_factory = Some(factory);
        self
    }

    fn resolve_javascript(&mut self) -> Option<ResolvedJavaScript> {
        if self.package_manager.is_some() {
            self.resolved_javascript = None;
            return None;
        }
        if let Some(resolved) = self.resolved_javascript.take() {
            return Some(resolved);
        }
        let root_package_json = self.root_package_json.as_ref()?;
        JavaScriptWorkspace::resolve(
            self.repo_root,
            root_package_json,
            &self.repo_files,
            PackageManagerFallback::DeclarationOnly,
        )
        .ok()
    }

    pub fn with_single_package_mode(mut self, is_single: bool) -> Self {
        self.is_single_package = is_single;
        self
    }

    pub fn with_package_jsons(
        mut self,
        package_jsons: Option<HashMap<AbsoluteSystemPathBuf, PackageJson>>,
    ) -> Self {
        self.package_jsons = package_jsons;
        self
    }

    /// Load discovered JavaScript manifests through an injected source instead
    /// of the default filesystem loader. Discovery still determines which
    /// workspaces exist; this seam controls how their manifests are parsed.
    pub fn with_package_json_loader(mut self, loader: impl PackageJsonLoader + 'static) -> Self {
        self.package_json_loader = Some(Arc::new(loader));
        self
    }

    pub fn with_lockfile(mut self, lockfile: Option<Box<dyn Lockfile>>) -> Self {
        self.lockfile = lockfile.map(Arc::from);
        self
    }

    /// Skip reading and resolving the lockfile when the caller only needs the
    /// workspace graph. Internal package relationships still come from the
    /// package manifests.
    pub fn without_external_dependencies(mut self) -> Self {
        self.load_lockfile = false;
        self.lockfile = None;
        self
    }

    /// Register a contributor in addition to JavaScript. Its packages are
    /// discovered alongside JavaScript packages. Shared names are qualified
    /// by toolchain before graph assembly.
    pub fn with_contributor(mut self, contributor: Arc<dyn RepositoryContributor>) -> Self {
        self.extra_contributors.push(contributor);
        self
    }

    /// Register a comparator for a non-JavaScript ecosystem's resolution file.
    pub fn with_resolution_diff(
        mut self,
        diff: Arc<dyn crate::resolution_diff::ResolutionDiff>,
    ) -> Self {
        self.extra_resolution_diffs.push(diff);
        self
    }

    /// Register enabled bootstrap adapters for this graph generation.
    ///
    /// Construction probes the native root before creating its contributor,
    /// preserving probe errors even for callers that did not validate the root
    /// first. Factories receive the final external-resolution setting,
    /// regardless of the order of this call and
    /// `without_external_dependencies`.
    pub fn with_bootstrap_registry(mut self, registry: &Registry) -> Self {
        self.bootstrap_registries.push(registry.clone());
        self
    }

    /// Consume a recognized immutable plan; construction never re-probes it.
    /// Factories receive final options regardless of builder call order.
    pub fn with_bootstrap_plan(mut self, plan: &ContributorPlan) -> Self {
        assert_eq!(
            self.repo_root,
            plan.root(),
            "bootstrap plan belongs to another root"
        );
        self.bootstrap_plans.push(plan.clone());
        self
    }

    pub fn repository_root(&self) -> &AbsoluteSystemPath {
        self.repo_root
    }

    /// Declare that the caller will load every contributor of a lazy graph,
    /// letting [`PackageGraphBuilder::build_lazy`] start a contributor's full
    /// discovery subprocesses once its subprocess-free inventory has
    /// succeeded with at least one scope, overlapping the rest of
    /// construction. Results, errors, and warnings are unchanged; only
    /// scheduling differs.
    pub fn with_contributor_prefetch(mut self, prefetch: bool) -> Self {
        self.prefetch_contributors = prefetch;
        self
    }

    /// Pass managed-tool environment overrides to every native contributor's
    /// toolchain probes on their `Command`s instead of reading mutated process
    /// state.
    pub fn with_probe_env(mut self, probe_env: ProbeEnv) -> Self {
        self.probe_env = probe_env;
        self
    }

    fn register_bootstrap_contributors(&mut self) -> Result<(), Error> {
        let options = ContributorOptions {
            resolve_external_dependencies: self.load_lockfile,
            probe_env: self.probe_env.clone(),
        };
        // Legacy convenience registration observes once at construction. Root
        // loaders instead supply a retained plan, so no second probe occurs.
        for registry in std::mem::take(&mut self.bootstrap_registries) {
            self.bootstrap_plans
                .push(registry.contributor_plan(self.repo_root)?);
        }
        for plan in std::mem::take(&mut self.bootstrap_plans) {
            self.extra_contributors
                .extend(plan.contributors(options.clone()));
            self.extra_resolution_diffs.extend(plan.resolution_diffs());
        }
        Ok(())
    }

    /// Set the package discovery strategy to use. Note that whatever strategy
    /// selected here will be wrapped in a `CachingPackageDiscovery` to
    /// prevent unnecessary work during building.
    pub fn with_package_discovery(
        mut self,
        discovery: impl PackageDiscovery + Send + Sync + 'static,
    ) -> Self {
        self.package_discovery = PackageDiscoveryStrategy::Supplied(Box::new(discovery));
        self
    }
}

impl PackageGraphBuilder<'_> {
    /// Build the `PackageGraph`.
    #[tracing::instrument(skip(self))]
    pub async fn build(mut self) -> Result<PackageGraph, Error> {
        self.register_bootstrap_contributors()?;
        // Single-package mode is a JavaScript optimization, not permission to
        // discard the scopes of explicitly registered native contributors.
        self.is_single_package &= self.extra_contributors.is_empty();
        let is_single_package = self.is_single_package;

        // Resolve the package manager once so the JavaScript contributor does
        // not re-run discovery for it. A pure Cargo workspace has no root
        // package.json and therefore no JavaScript package manager.
        let resolved_javascript = self.resolve_javascript();
        let known_pm = self
            .package_manager
            .take()
            .or_else(|| {
                resolved_javascript
                    .as_ref()
                    .map(|resolved| *resolved.package_manager())
            })
            .map(|pm| pm.with_resolved_nub_lockfile(self.repo_root));
        self.package_manager.clone_from(&known_pm);
        self.package_discovery = self
            .package_discovery
            .with_resolved_javascript(resolved_javascript.clone());
        self.resolved_javascript = resolved_javascript;

        let state = ResolvedPackageManager::new(self)?;

        match is_single_package {
            true => Ok(state.build_single_package_graph().await?),
            false => {
                let state = state.parse_package_jsons().await?;
                let state = state.resolve_lockfile().await?;
                Ok(state.build_inner().await?)
            }
        }
    }

    /// Build a graph from subprocess-free scope inventories, retaining a
    /// construction-scoped plan that can later load the contributors whose
    /// scopes or task metadata a consumer actually consults.
    ///
    /// JavaScript is always discovered authoritatively (its discovery is
    /// in-process manifest parsing); every additional contributor starts as
    /// an inventory-only observation: its scopes appear as graph nodes with
    /// names, directories, and owner provenance, but no task catalogue, no
    /// edges, and no contracts. An inventory is scope metadata for query
    /// narrowing — never a pretend executable task graph.
    ///
    /// Nothing outside the plan is retained: [`LazyPlan::load`] consumes
    /// loading requests and yields immutable completed graphs that own no
    /// toolchains.
    #[tracing::instrument(skip(self))]
    pub async fn build_lazy(mut self) -> Result<LazyPackageGraph, Error> {
        self.register_bootstrap_contributors()?;
        self.is_single_package &= self.extra_contributors.is_empty();
        if self.is_single_package {
            // Only a JavaScript-only graph may skip contributor inventories.
            let repo_root = self.repo_root.to_owned();
            let graph = Arc::new(self.build().await?);
            return Ok(LazyPackageGraph {
                graph,
                plan: LazyPlan::empty(repo_root),
            });
        }

        let repo_root = self.repo_root;
        let PackageGraphBuilder {
            repo_files,
            root_package_json,
            package_discovery,
            package_manager,
            resolved_javascript,
            javascript_factory,
            extra_contributors,
            extra_resolution_diffs,
            lockfile,
            load_lockfile,
            package_jsons,
            package_json_loader,
            prefetch_contributors,
            ..
        } = self;

        // Resolve the package manager up front exactly as `build` does, so the
        // typed JavaScript contributor never re-runs discovery for it.
        let resolved_javascript = if package_manager.is_some() {
            None
        } else if let Some(resolved) = resolved_javascript {
            Some(resolved)
        } else {
            root_package_json.as_ref().and_then(|root_package_json| {
                JavaScriptWorkspace::resolve(
                    repo_root,
                    root_package_json,
                    &repo_files,
                    PackageManagerFallback::DeclarationOnly,
                )
                .ok()
            })
        };
        let known_pm = package_manager
            .or_else(|| {
                resolved_javascript
                    .as_ref()
                    .map(|resolved| *resolved.package_manager())
            })
            .map(|pm| pm.with_resolved_nub_lockfile(repo_root));
        let package_discovery =
            package_discovery.with_resolved_javascript(resolved_javascript.clone());

        let (javascript, extra_contributors) = build_contributors(
            repo_root,
            &root_package_json,
            package_discovery,
            known_pm,
            resolved_javascript.clone(),
            package_json_loader,
            extra_contributors,
            repo_files.clone(),
            load_lockfile,
            lockfile,
            javascript_factory.as_ref(),
        )?;

        // JavaScript is authoritative from the start; every other contributor
        // contributes its subprocess-free scope inventory. An inventory that
        // fails (for example a malformed manifest) fails construction with
        // the existing diagnostics — core never falls back to running the
        // toolchain for a run that may not need it.
        //
        // Inventories are taken before JavaScript discovery so that a
        // prefetch, when requested, can start as soon as a contributor's
        // static inventory proves it owns scopes, and still overlap the rest
        // of construction. A contributor whose inventory fails or is empty is
        // never prefetched: no toolchain subprocess starts until static
        // analysis says the toolchain is in play. Errors still surface in
        // their original order: JavaScript first, then each inventory.
        let inventory_results = turborepo_blocking::block_in_place(|| {
            use rayon::prelude::*;
            extra_contributors
                .par_iter()
                .map(|contributor| (contributor.id(), contributor.discover_package_scopes()))
                .collect::<Vec<_>>()
        });
        let mut inventories = Vec::with_capacity(extra_contributors.len());
        for (contributor, (id, inventory)) in extra_contributors.iter().zip(inventory_results) {
            let failed = match &inventory {
                Ok(inventory) => {
                    if prefetch_contributors && !inventory.scopes().is_empty() {
                        contributor.prefetch_packages();
                    }
                    false
                }
                Err(_) => true,
            };
            inventories.push((id, inventory));
            if failed {
                break;
            }
        }

        let mut observations = Vec::with_capacity(extra_contributors.len() + 1);
        if let Some(javascript) = javascript.as_ref() {
            let output = match package_jsons.as_ref() {
                Some(package_jsons) => {
                    javascript
                        .discover_preparsed_packages(package_jsons.clone())
                        .await?
                }
                None => javascript.discover_packages().await?,
            };
            observations.push((
                ToolchainId::JAVASCRIPT,
                ContributorObservation::Full(output),
            ));
        }
        for (id, inventory) in inventories {
            observations.push((id, ContributorObservation::Inventory(inventory?)));
        }

        let plan = LazyPlan {
            repo_root: repo_root.to_owned(),
            repo_files,
            root_package_json,
            load_lockfile,
            resolved_javascript,
            javascript,
            extra_contributors,
            extra_resolution_diffs,
            observations,
        };
        let graph = Arc::new(plan.reassemble().await?);
        Ok(LazyPackageGraph { graph, plan })
    }
}

/// A package graph built from scope inventories plus the construction state
/// required to authoritatively load the contributors whose scopes or task
/// metadata a consumer consults.
///
/// The plan is construction-scoped: [`LazyPackageGraph::into_parts`] splits
/// them, [`LazyPlan::load`] fulfills loading requests, and every completed
/// [`PackageGraph`] is immutable and retains no contributor.
pub struct LazyPackageGraph {
    graph: Arc<PackageGraph>,
    plan: LazyPlan,
}

impl LazyPackageGraph {
    /// The inventory graph: JavaScript is authoritative; every other
    /// contributor's scopes are inventory-only (no tasks, edges, or
    /// contracts). Package-level identity and directory queries are exact;
    /// anything that needs an unloaded scope's task metadata must load its
    /// owner first.
    pub fn graph(&self) -> &PackageGraph {
        &self.graph
    }

    /// Split into the graph and the load plan.
    ///
    /// The graph is returned as a uniquely owned `Arc` so callers such as
    /// `--parallel` may mutate it before loading.
    pub fn into_parts(self) -> (Arc<PackageGraph>, LazyPlan) {
        (self.graph, self.plan)
    }
}

/// One contributor's retained observation during lazy construction.
#[derive(Clone)]
enum ContributorObservation {
    /// Authoritative full discovery output.
    Full(DiscoveredPackages),
    /// Subprocess-free scope inventory: identities and workspace roots only.
    Inventory(DiscoveredPackageScopes),
}

// Compute names from the entire inventory, not just the loaded contributors.
// Same-toolchain duplicates still reach the normal duplicate-scope diagnostic.
fn qualify_shared_names(
    outputs: &mut [(ToolchainId, ContributorObservation)],
) -> HashMap<String, Vec<String>> {
    let mut qualified = HashMap::<String, Vec<String>>::new();
    if outputs.len() < 2 {
        return qualified;
    }
    let mut owners = HashMap::new();
    let mut shared = HashSet::new();
    for (id, output) in outputs.iter() {
        for name in output.names() {
            if name != "//" && owners.insert(name, id).is_some_and(|first| first != id) {
                shared.insert(name.to_owned());
            }
        }
    }
    if shared.is_empty() {
        return qualified;
    }
    for (id, output) in outputs {
        let names: HashMap<_, _> = output
            .names()
            .filter(|name| shared.contains(*name))
            .map(|name| (name.to_owned(), format!("{id}:{name}")))
            .collect();
        if names.is_empty() {
            continue;
        }
        for (native, identity) in &names {
            qualified
                .entry(native.clone())
                .or_default()
                .push(identity.clone());
        }
        match output {
            ContributorObservation::Full(output) => output.qualify_names(&names),
            ContributorObservation::Inventory(output) => output.qualify_names(&names),
        }
    }
    qualified
}

impl ContributorObservation {
    fn names(&self) -> impl Iterator<Item = &str> {
        match self {
            Self::Full(output) => {
                itertools::Either::Left(output.packages().iter().filter_map(|p| p.name()))
            }
            Self::Inventory(output) => {
                itertools::Either::Right(output.scopes().iter().filter_map(|p| p.name()))
            }
        }
    }

    fn is_full(&self) -> bool {
        matches!(self, ContributorObservation::Full(_))
    }
}

/// Construction-scoped plan retained between inventory construction and
/// authoritative loading. Contributors are held only here; completed graphs
/// own none, so a shared graph snapshot never retains live toolchains at
/// runtime.
pub struct LazyPlan {
    repo_root: AbsoluteSystemPathBuf,
    repo_files: RepoFiles,
    root_package_json: Option<PackageJson>,
    load_lockfile: bool,
    resolved_javascript: Option<ResolvedJavaScript>,
    javascript: Option<Arc<dyn JavaScriptToolchain>>,
    extra_contributors: Vec<Arc<dyn RepositoryContributor>>,
    extra_resolution_diffs: Vec<Arc<dyn crate::resolution_diff::ResolutionDiff>>,
    /// One observation per contributor, JavaScript first when present.
    /// Inventory-only contributors are replaced — monotonically — by full
    /// discovery when loaded.
    observations: Vec<(ToolchainId, ContributorObservation)>,
}

impl LazyPlan {
    /// Read manifest-only dependency inputs without promoting any owner to
    /// authoritative discovery or retaining contributors in the result.
    pub async fn static_affectedness(
        &self,
        graph: &PackageGraph,
    ) -> Result<crate::static_dependencies::StaticAffectedness, Error> {
        let mut result = crate::static_dependencies::StaticAffectedness::default();
        let owners = graph.unloaded_owners().into_iter().collect::<Vec<_>>();
        let discoveries = turborepo_blocking::block_in_place(|| {
            use rayon::prelude::*;
            owners
                .par_iter()
                .map(|owner| {
                    self.contributor(owner)
                        .map(|contributor| contributor.discover_static_dependencies())
                })
                .collect::<Vec<_>>()
        });
        for (owner, discovery) in owners.into_iter().zip(discoveries) {
            match discovery {
                Some(Ok(Some(packages))) => {
                    let reported = packages
                        .iter()
                        .map(|package| package.package.clone())
                        .collect::<HashSet<_>>();
                    let expected = graph
                        .package_task_contexts()
                        .filter(|context| {
                            graph.is_real_package(context.package())
                                && context.toolchain() == Some(&owner)
                        })
                        .map(|context| context.package().to_string())
                        .collect::<HashSet<_>>();
                    result.unsupported |= reported != expected;
                    result.packages.extend(packages);
                }
                Some(Ok(None)) | None => result.unsupported = true,
                Some(Err(error)) => return Err(error.into()),
            }
        }
        result.index_inputs();
        Ok(result)
    }

    fn empty(repo_root: AbsoluteSystemPathBuf) -> Self {
        Self {
            repo_root,
            repo_files: RepoFiles::new(),
            root_package_json: None,
            load_lockfile: false,
            resolved_javascript: None,
            javascript: None,
            extra_contributors: Vec::new(),
            extra_resolution_diffs: Vec::new(),
            observations: Vec::new(),
        }
    }

    fn contributor(&self, owner: &ToolchainId) -> Option<&Arc<dyn RepositoryContributor>> {
        self.extra_contributors
            .iter()
            .find(|contributor| &contributor.id() == owner)
    }
}

impl LazyPlan {
    /// The toolchains whose observations are authoritative for the current
    /// generation. JavaScript is present whenever the repository has a
    /// JavaScript project; inventory-only contributors are absent until
    /// loaded. Loading is monotone: an id never leaves this set.
    pub fn loaded_owners(&self) -> BTreeSet<ToolchainId> {
        self.observations
            .iter()
            .filter(|(_, observation)| observation.is_full())
            .map(|(id, _)| id.clone())
            .collect()
    }

    /// Authoritatively discover `owners` and return the recomputed graph.
    ///
    /// Every requested contributor that is still inventory-only is replaced
    /// by its full [`RepositoryContributor::discover_packages`] observation;
    /// already-loaded contributors are reused verbatim and never invoked
    /// again. Loading is monotone — it never unloads — so repeated calls
    /// converge, and the graph a consumer finalizes is built only after its
    /// demands have settled.
    pub async fn load(&mut self, owners: &HashSet<ToolchainId>) -> Result<PackageGraph, Error> {
        let mut requests = Vec::new();
        for owner in owners {
            if self
                .observations
                .iter()
                .any(|(id, observation)| id == owner && observation.is_full())
            {
                continue;
            }
            let Some(contributor) = self.contributor(owner) else {
                // Owners originate from the graph's unloaded scopes, which
                // only registered contributors produce. Unknown ids cannot
                // be requested through the public flow; ignore defensively
                // rather than inventing an error for a caller bug.
                tracing::debug!(toolchain = %owner, "load requested for an unregistered toolchain");
                continue;
            };
            requests.push((owner.clone(), contributor.clone()));
        }
        let discoveries = turborepo_blocking::block_in_place(|| {
            use rayon::prelude::*;
            requests
                .par_iter()
                .map(|(owner, contributor)| (owner.clone(), contributor.discover_packages()))
                .collect::<Vec<_>>()
        });
        for (owner, output) in discoveries {
            let output = output?;
            if let Some(slot) = self.observations.iter_mut().find(|(id, _)| id == &owner) {
                slot.1 = ContributorObservation::Full(output);
            }
        }
        let graph = self.reassemble().await?;
        Ok(graph)
    }

    /// Recompute the graph from the retained observations: JavaScript and
    /// loaded contributors assemble authoritatively; inventory-only
    /// contributors contribute scope nodes and workspace roots. Contributors
    /// are never invoked here.
    async fn reassemble(&self) -> Result<PackageGraph, Error> {
        let contributions: Vec<(ToolchainId, ContributorObservation)> = self.observations.clone();
        let repo_root: &AbsoluteSystemPath = &self.repo_root;

        let state = ResolvedPackageManager {
            repo_root,
            repo_files: self.repo_files.clone(),
            single: false,
            assembler: PackageGraphAssembler::new(self.root_package_json.clone()),
            root_package_json: self.root_package_json.clone(),
            lockfile: None,
            load_lockfile: self.load_lockfile,
            package_jsons: None,
            resolved_javascript: self.resolved_javascript.clone(),
            javascript: self.javascript.clone(),
            extra_contributors: self.extra_contributors.clone(),
            extra_resolution_diffs: self.extra_resolution_diffs.clone(),
            contributions: Some(contributions),
        };
        let state = state.parse_package_jsons().await?;
        let state = state.resolve_lockfile().await?;
        Ok(state.build_inner().await?)
    }
}

/// The builder's state after the package manager and discovery strategy are
/// resolved: everything contributor discovery needs, and nothing later phases
/// own.
struct ResolvedPackageManager<'a> {
    repo_root: &'a AbsoluteSystemPath,
    repo_files: RepoFiles,
    single: bool,
    assembler: PackageGraphAssembler,
    root_package_json: Option<PackageJson>,
    lockfile: Option<Arc<dyn Lockfile>>,
    load_lockfile: bool,
    package_jsons: Option<HashMap<AbsoluteSystemPathBuf, PackageJson>>,
    resolved_javascript: Option<ResolvedJavaScript>,
    javascript: Option<Arc<dyn JavaScriptToolchain>>,
    extra_contributors: Vec<Arc<dyn RepositoryContributor>>,
    extra_resolution_diffs: Vec<Arc<dyn crate::resolution_diff::ResolutionDiff>>,
    /// Precomputed contributor observations. When `Some`, assembly consumes
    /// them instead of invoking discovery: the lazy construction path
    /// supplies one entry per registered contributor (JavaScript first when
    /// present), each either authoritative full discovery or an
    /// inventory-only scope observation. The eager
    /// [`super::PackageGraphBuilder::build`] path leaves this `None`.
    contributions: Option<Vec<(ToolchainId, ContributorObservation)>>,
}

/// The builder's state after contributor discovery, before internal
/// relationships and the lockfile are resolved.
struct ResolvedWorkspaces<'a> {
    repo_root: &'a AbsoluteSystemPath,
    repo_files: RepoFiles,
    assembler: PackageGraphAssembler,
    knowledge: Arc<RepositoryKnowledge>,
    native_relationships: HashMap<String, Vec<Relationship>>,
    native_external_resolutions: Vec<ExternalResolutionDomain>,
    native_task_observations: Vec<crate::native_tasks::NativeTaskObservation>,
    native_change_observations: Vec<crate::change_knowledge::ChangeObservation>,
    native_prune_domains: Vec<Arc<dyn crate::prune_knowledge::PruneDomain>>,
    native_resolution_diffs: Vec<Arc<dyn crate::resolution_diff::ResolutionDiff>>,
    /// The root `package.json`, absent for a pure Cargo workspace. See
    /// [`PackageGraphBuilder::root_package_json`].
    root_package_json: Option<PackageJson>,
    load_lockfile: bool,
    resolved_javascript: Option<ResolvedJavaScript>,
    /// The JavaScript contributor, kept typed: it reads the lockfile and
    /// computes the JavaScript external versions, and its package manager and
    /// lockfile serve dependency splitting and the changed-lockfile comparison
    /// — documented debt, see `crate::toolchain` module docs. Absent for a
    /// pure Cargo workspace, where there is no JavaScript project.
    javascript: Option<Arc<dyn JavaScriptToolchain>>,
    /// Scopes contributed by inventory-only observations, keyed by scope
    /// identity and mapped to the owning, not-yet-loaded toolchain. Eager
    /// construction is always empty. These scopes are graph nodes for
    /// identity/directory queries — never executable task metadata.
    unloaded_scopes: BTreeMap<PackageName, ToolchainId>,
}

/// The builder's state after internal relationships and the lockfile are
/// resolved, ready to assemble the immutable package graph.
struct ResolvedLockfile {
    assembler: PackageGraphAssembler,
    knowledge: Arc<RepositoryKnowledge>,
    relationship_knowledge: Arc<RelationshipKnowledge>,
    native_external_resolutions: Vec<ExternalResolutionDomain>,
    native_task_observations: Vec<crate::native_tasks::NativeTaskObservation>,
    native_change_observations: Vec<crate::change_knowledge::ChangeObservation>,
    native_prune_domains: Vec<Arc<dyn crate::prune_knowledge::PruneDomain>>,
    native_resolution_diffs: Vec<Arc<dyn crate::resolution_diff::ResolutionDiff>>,
    /// The root `package.json`, absent for a pure Cargo workspace. See
    /// [`PackageGraphBuilder::root_package_json`].
    root_package_json: Option<PackageJson>,
    lockfile: Option<Arc<dyn Lockfile>>,
    load_lockfile: bool,
    package_manager: Option<JsPackageManager>,
    /// The JavaScript contributor, kept typed: it reads the lockfile and
    /// computes the JavaScript external versions, and its package manager and
    /// lockfile serve dependency splitting and the changed-lockfile comparison
    /// — documented debt, see `crate::toolchain` module docs. Absent for a
    /// pure Cargo workspace, where there is no JavaScript project.
    javascript: Option<Arc<dyn JavaScriptToolchain>>,
    /// Scopes contributed by inventory-only observations, keyed by scope
    /// identity and mapped to the owning, not-yet-loaded toolchain. Eager
    /// construction is always empty. These scopes are graph nodes for
    /// identity/directory queries — never executable task metadata.
    unloaded_scopes: BTreeMap<PackageName, ToolchainId>,
}

struct PackageGraphAssembler {
    /// JavaScript workspace manifests keyed by graph identity, for the root
    /// manifest's dependency classification.
    javascript_manifests: HashMap<PackageName, PackageJson>,
    workspace_graph: Graph<PackageNode, DependencyKind>,
    root_node_index: NodeIndex,
    root_workspace_index: NodeIndex,
    node_lookup: HashMap<PackageNode, NodeIndex>,
}

struct PackageGraphAssembly {
    workspace_graph: Graph<PackageNode, DependencyKind>,
    root_workspace_index: NodeIndex,
    node_lookup: HashMap<PackageNode, NodeIndex>,
}

struct ObservedPackage {
    scope: PackageScopeObservation,
    native_relationships: Option<(String, Vec<Relationship>)>,
    native_tasks: Option<crate::native_tasks::NativeTaskObservation>,
}

impl PackageGraphAssembler {
    fn new(root_package_json: Option<PackageJson>) -> Self {
        let mut javascript_manifests = HashMap::new();
        if let Some(root_package_json) = root_package_json {
            javascript_manifests.insert(PackageName::Root, root_package_json);
        }

        let mut workspace_graph = Graph::new();
        let root_node_index = workspace_graph.add_node(PackageNode::Root);
        let root_workspace = PackageNode::Workspace(PackageName::Root);
        let root_workspace_index = workspace_graph.add_node(root_workspace.clone());
        workspace_graph.add_edge(
            root_workspace_index,
            root_node_index,
            DependencyKind::Production,
        );

        let mut node_lookup = HashMap::new();
        node_lookup.insert(PackageNode::Root, root_node_index);
        node_lookup.insert(root_workspace, root_workspace_index);

        Self {
            javascript_manifests,
            workspace_graph,
            root_node_index,
            root_workspace_index,
            node_lookup,
        }
    }

    fn reserve(&mut self, additional: usize) {
        self.javascript_manifests.reserve(additional);
        self.node_lookup.reserve(additional);
    }

    fn add_scope(&mut self, name: PackageName) {
        let node = PackageNode::Workspace(name);
        let idx = self.workspace_graph.add_node(node.clone());
        self.node_lookup.insert(node, idx);
    }

    fn add_knowledge(
        &mut self,
        knowledge: &RepositoryKnowledge,
        javascript_manifests: HashMap<PackageName, PackageJson>,
    ) {
        self.reserve(knowledge.packages().count() + knowledge.aggregate_scopes().count());
        self.javascript_manifests.extend(javascript_manifests);

        for package in knowledge.packages() {
            self.add_scope(PackageName::Other(package.identity().to_string()));
        }
        for aggregate in knowledge.aggregate_scopes() {
            self.add_scope(PackageName::Other(aggregate.identity().to_string()));
        }
    }

    fn project_relationships(
        &mut self,
        relationships: &RelationshipKnowledge,
    ) -> Result<(), Error> {
        // Index workspace nodes by identity string once, so each group and
        // each dependency edge probes by `&str` instead of allocating a
        // `PackageName` + `PackageNode` per lookup (previously one per edge).
        // Borrow the graph fields disjointly: the index reads `node_lookup`
        // while `add_edge` mutates `workspace_graph`.
        let Self {
            node_lookup,
            workspace_graph,
            root_node_index,
            ..
        } = self;
        let root_node_index = *root_node_index;
        let node_of: HashMap<&str, NodeIndex> = node_lookup
            .iter()
            .filter_map(|(node, &idx)| match node {
                PackageNode::Workspace(PackageName::Other(name)) => Some((name.as_str(), idx)),
                PackageNode::Workspace(PackageName::Root) => Some(("//", idx)),
                PackageNode::Root => None,
            })
            .collect();
        for group in relationships.groups() {
            let identity = group.source();
            let internal = crate::relationships::internal_task_dependencies(group.relationships());
            let node_idx =
                *node_of
                    .get(identity)
                    .ok_or_else(|| Error::UnknownRelationshipSource {
                        identity: identity.to_string(),
                    })?;
            if internal.is_empty() {
                workspace_graph.add_edge(node_idx, root_node_index, DependencyKind::Production);
            }
            for (dependency, kind) in &internal {
                let dependency_idx =
                    *node_of
                        .get(*dependency)
                        .ok_or_else(|| Error::UnknownRelationshipTarget {
                            identity: (*dependency).to_string(),
                        })?;
                workspace_graph.add_edge(node_idx, dependency_idx, *kind);
            }
        }
        Ok(())
    }

    fn finish(self) -> PackageGraphAssembly {
        PackageGraphAssembly {
            workspace_graph: self.workspace_graph,
            root_workspace_index: self.root_workspace_index,
            node_lookup: self.node_lookup,
        }
    }
}

impl<'a> ResolvedPackageManager<'a> {
    fn new(builder: PackageGraphBuilder<'a>) -> Result<Self, Error> {
        let PackageGraphBuilder {
            repo_root,
            repo_files,
            root_package_json,
            is_single_package: single,
            package_jsons,
            package_json_loader,
            lockfile,
            load_lockfile,
            package_discovery,
            package_manager,
            resolved_javascript,
            javascript_factory,
            extra_contributors,
            extra_resolution_diffs,
            ..
        } = builder;
        let assembler = PackageGraphAssembler::new(root_package_json.clone());

        // The discovery strategy is shared (via the JavaScript contributor)
        // between package discovery and package-manager resolution; the
        // caching wrapper guarantees the underlying strategy runs once. For a
        // pure Cargo workspace there is no JavaScript project, so discovery and
        // the typed contributor are not constructed.
        let (javascript, extra_contributors) = build_contributors(
            repo_root,
            &root_package_json,
            package_discovery,
            package_manager,
            resolved_javascript.clone(),
            package_json_loader,
            extra_contributors,
            repo_files.clone(),
            load_lockfile,
            lockfile.clone(),
            javascript_factory.as_ref(),
        )?;

        Ok(Self {
            repo_root,
            repo_files,
            single,
            assembler,
            root_package_json,
            lockfile,
            load_lockfile,
            package_jsons,
            resolved_javascript,
            javascript,
            extra_contributors,
            extra_resolution_diffs,
            contributions: None,
        })
    }
}

/// The typed JavaScript contributor (when a root `package.json` exists) plus
/// the additional registered contributors, as produced by
/// [`build_contributors`].
type ContributorPair = (
    Option<Arc<dyn JavaScriptToolchain>>,
    Vec<Arc<dyn RepositoryContributor>>,
);

/// Construct the typed JavaScript contributor (when a root `package.json`
/// exists) plus the additional contributors, rejecting duplicate toolchain
/// ids. Shared by eager construction and lazy (re)computation.
#[expect(clippy::too_many_arguments)]
fn build_contributors(
    repo_root: &AbsoluteSystemPath,
    root_package_json: &Option<PackageJson>,
    package_discovery: PackageDiscoveryStrategy,
    package_manager: Option<JsPackageManager>,
    resolved_javascript: Option<ResolvedJavaScript>,
    package_json_loader: Option<Arc<dyn PackageJsonLoader>>,
    extra_contributors: Vec<Arc<dyn RepositoryContributor>>,
    repo_files: RepoFiles,
    load_lockfile: bool,
    lockfile: Option<Arc<dyn Lockfile>>,
    javascript_factory: Option<&JavaScriptContributorFactory>,
) -> Result<ContributorPair, Error> {
    // Pure Cargo workspace: with no root package.json there is no JavaScript
    // project, so the typed JavaScript contributor is neither constructed nor
    // queried for a package manager. The graph is built entirely from the
    // extra contributors (Cargo).
    let javascript = match root_package_json {
        None => None,
        Some(root_package_json) => {
            let discovery = package_discovery.build()?;
            let factory = javascript_factory.ok_or(Error::MissingJavaScriptContributor)?;
            Some(factory(JavaScriptContributorInputs {
                repo_root: repo_root.to_owned(),
                root_package_json: root_package_json.clone(),
                package_discovery: discovery,
                package_manager,
                resolved_javascript,
                package_json_loader,
                repo_files,
                resolve_external_dependencies: load_lockfile,
                lockfile,
            }))
        }
    };
    let mut additional_contributors: Vec<Arc<dyn RepositoryContributor>> = Vec::new();
    for contributor in extra_contributors {
        let id = contributor.id();
        if (javascript.is_some() && id == ToolchainId::JAVASCRIPT)
            || additional_contributors
                .iter()
                .any(|existing| existing.id() == id)
        {
            return Err(Error::DuplicateContributor { id });
        }
        additional_contributors.push(contributor);
    }
    Ok((javascript, additional_contributors))
}

/// Workspace manifests for the JavaScript scopes in `knowledge`, keyed by
/// graph identity.
///
/// The builder classifies the root manifest's dependencies itself, and that
/// rule resolves a workspace specifier against the workspace's declared
/// version. Known debt, see `crate::toolchain` module docs.
fn javascript_workspace_manifests(
    javascript: Option<&dyn JavaScriptToolchain>,
    knowledge: &RepositoryKnowledge,
) -> HashMap<PackageName, PackageJson> {
    let Some(javascript) = javascript else {
        return HashMap::new();
    };
    let manifests = javascript.workspace_manifests();
    knowledge
        .package_json_packages()
        .filter(|(identity, _)| *identity != "//")
        .filter_map(|(identity, _)| {
            let manifest = manifests.get(knowledge.scope(identity)?.definition_path())?;
            Some((PackageName::from(identity), manifest.clone()))
        })
        .collect()
}

fn observe_package(
    toolchain: ToolchainId,
    package: DiscoveredPackage,
) -> Result<ObservedPackage, Error> {
    let DiscoveredPackageParts {
        name,
        name_source,
        scope_kind,
        manifest_path,
        native_relationships,
        native_tasks,
        task_contract,
    } = package.into_parts();
    // Producer-resolved external identities are contributed to the
    // resolution generation separately.
    let mut task_contract =
        task_contract.unwrap_or_else(crate::task_contracts::ScopeTaskContract::empty);
    if let Some(contract_toolchain) = task_contract.toolchain()
        && contract_toolchain != &toolchain
    {
        return Err(Error::TaskContracts(
            crate::task_contracts::TaskContractError::ToolchainMismatch {
                contract: contract_toolchain.clone(),
                toolchain: toolchain.clone(),
            },
        ));
    }
    if matches!(scope_kind, DiscoveredScopeKind::Aggregate) {
        task_contract = task_contract.without_package_json_scope();
    }
    let native_task_observation =
        name.clone()
            .map(|identity| crate::native_tasks::NativeTaskObservation {
                scope: identity,
                tasks: native_tasks.unwrap_or_default(),
                task_contract: task_contract.clone(),
            });
    let observation = PackageScopeObservation {
        identity: name.clone(),
        name_source,
        definition_path: manifest_path.clone(),
        toolchain,
        scope_kind: match scope_kind {
            DiscoveredScopeKind::Package => ScopeKind::Package,
            DiscoveredScopeKind::Aggregate => ScopeKind::Aggregate,
        },
        task_contract,
    };
    let native_relationships = name.clone().map(|name| (name, native_relationships));
    if name.is_none() {
        tracing::debug!(
            "ignoring package definition at {} since it has no name",
            manifest_path
        );
    }
    Ok(ObservedPackage {
        scope: observation,
        native_relationships,
        native_tasks: native_task_observation,
    })
}

impl<'a> ResolvedPackageManager<'a> {
    // need our own type
    #[tracing::instrument(skip(self))]
    async fn parse_package_jsons(self) -> Result<ResolvedWorkspaces<'a>, Error> {
        let Self {
            repo_root,
            repo_files,
            single: _,
            mut assembler,
            root_package_json,
            lockfile: _,
            load_lockfile,
            mut package_jsons,
            resolved_javascript,
            javascript,
            extra_contributors,
            extra_resolution_diffs,
            mut contributions,
        } = self;
        let mut discovered: Vec<(ToolchainId, DiscoveredPackage)> = Vec::new();
        let mut workspace_roots = Vec::new();
        // Scope observations contributed by inventory-only observations. They
        // become graph nodes (exactly what full native discovery contributes)
        // but carry no task, relationship, or contract facts.
        let mut inventory_scopes: Vec<PackageScopeObservation> = Vec::new();
        let mut native_relationships = HashMap::new();
        let mut native_external_resolutions = Vec::new();
        let mut native_task_observations = Vec::new();
        let mut native_change_observations = Vec::new();
        let mut native_prune_domains = Vec::new();
        let mut unloaded_scopes = BTreeMap::new();
        // Lazy assembly injects precomputed observations; eager assembly
        // discovers from the contributors now.
        let mut contributor_outputs = match contributions.take() {
            Some(outputs) => outputs,
            None => {
                // A pre-supplied set of parsed package.json files (used by the
                // package-change watcher and tests) stands in for JavaScript
                // discovery only; other toolchains always discover for themselves.
                let mut contributor_outputs = Vec::with_capacity(extra_contributors.len() + 1);
                if let Some(javascript) = javascript.as_ref() {
                    let output = match package_jsons.take() {
                        Some(package_jsons) => {
                            javascript
                                .discover_preparsed_packages(package_jsons)
                                .await?
                        }
                        None => javascript.discover_packages().await?,
                    };
                    contributor_outputs.push((
                        ToolchainId::JAVASCRIPT,
                        ContributorObservation::Full(output),
                    ));
                }
                let native_outputs = turborepo_blocking::block_in_place(|| {
                    use rayon::prelude::*;
                    extra_contributors
                        .par_iter()
                        .map(|contributor| (contributor.id(), contributor.discover_packages()))
                        .collect::<Vec<_>>()
                });
                for (id, output) in native_outputs {
                    contributor_outputs.push((id, ContributorObservation::Full(output?)));
                }
                contributor_outputs
            }
        };
        let qualified_scopes = qualify_shared_names(&mut contributor_outputs);
        for (id, observation) in contributor_outputs {
            match observation {
                ContributorObservation::Full(output) => {
                    let (packages, roots, external_resolutions, changes, prune_domains) =
                        output.into_parts();
                    // Mark every contributor-supplied resolution domain at
                    // collection: the core lockfile pipeline (the root
                    // JavaScript domain, appended during assembly) is the only
                    // other producer, so marking here is exact provenance —
                    // capability-owned versus core-owned — without naming any
                    // toolchain.
                    for mut domain in external_resolutions {
                        domain.mark_contributor_supplied();
                        native_external_resolutions.push(domain);
                    }
                    native_change_observations.extend(changes);
                    native_prune_domains.extend(prune_domains);
                    workspace_roots.extend(
                        roots
                            .into_iter()
                            .map(|root| WorkspaceRootObservation::new(root, id.clone())),
                    );
                    discovered.extend(packages.into_iter().map(|package| (id.clone(), package)));
                }
                ContributorObservation::Inventory(inventory) => {
                    let (scopes, roots) = inventory.into_parts();
                    workspace_roots.extend(
                        roots
                            .into_iter()
                            .map(|root| WorkspaceRootObservation::new(root, id.clone())),
                    );
                    for scope in scopes {
                        let identity = scope.name().map(str::to_string);
                        // Inventory-only scopes become graph nodes without
                        // carrying native facts. JavaScript dependency lookup
                        // uses manifest provenance, so native names cannot
                        // capture npm dependencies before or after their owner
                        // is loaded.
                        if let Some(name) = identity.clone() {
                            unloaded_scopes.insert(PackageName::Other(name), id.clone());
                        }
                        let scope_kind = scope.scope_kind();
                        let task_contract = if matches!(scope_kind, DiscoveredScopeKind::Package)
                            && scope.is_package_json_scope()
                        {
                            crate::task_contracts::ScopeTaskContract::empty()
                                .with_package_json_scope()
                        } else {
                            crate::task_contracts::ScopeTaskContract::empty()
                        };
                        let observation = PackageScopeObservation {
                            identity,
                            name_source: None,
                            definition_path: scope.manifest_path().to_owned(),
                            toolchain: id.clone(),
                            scope_kind: match scope_kind {
                                DiscoveredScopeKind::Package => ScopeKind::Package,
                                DiscoveredScopeKind::Aggregate => ScopeKind::Aggregate,
                            },
                            task_contract,
                        };
                        inventory_scopes.push(observation);
                    }
                }
            }
        }

        let _span = tracing::info_span!("add_packages").entered();
        let mut observations = Vec::with_capacity(discovered.len());
        for (toolchain, package) in discovered {
            let observed = observe_package(toolchain, package)?;
            observations.push(observed.scope);
            if let Some((source, relationships)) = observed.native_relationships {
                native_relationships.insert(source, relationships);
            }
            if let Some(tasks) = observed.native_tasks {
                native_task_observations.push(tasks);
            }
        }
        // Inventory-only scopes join the same knowledge set: identity and
        // directory queries see them, and task metadata never claims anything
        // on their behalf.
        observations.extend(inventory_scopes);
        let root_name = root_package_json.as_ref().map(|package_json| {
            package_json
                .name
                .as_ref()
                .map(|name| name.as_inner().clone())
        });
        let mut knowledge =
            RepositoryKnowledge::build(repo_root, root_name, &observations, &workspace_roots)?;
        knowledge.qualified_scopes = qualified_scopes;
        let knowledge = Arc::new(knowledge);
        for root in knowledge.workspace_roots() {
            tracing::debug!(
                kind = root.kind(),
                path = %root.path(),
                toolchain = %root.toolchain(),
                "observed native workspace root"
            );
        }
        assembler.add_knowledge(
            &knowledge,
            javascript_workspace_manifests(javascript.as_deref(), &knowledge),
        );

        Ok(ResolvedWorkspaces {
            repo_root,
            repo_files,
            assembler,
            knowledge,
            native_relationships,
            native_external_resolutions,
            native_task_observations,
            native_change_observations,
            native_prune_domains,
            native_resolution_diffs: extra_resolution_diffs,
            root_package_json,
            load_lockfile,
            resolved_javascript,
            javascript,
            unloaded_scopes,
        })
    }
}

impl<'a> ResolvedPackageManager<'a> {
    async fn build_single_package_graph(self) -> Result<PackageGraph, Error> {
        let Self {
            single,
            assembler,
            root_package_json,
            lockfile,
            javascript,
            repo_root,
            extra_resolution_diffs: native_resolution_diffs,
            ..
        } = self;
        let workspace_roots = match &javascript {
            Some(javascript) => vec![WorkspaceRootObservation::new(
                javascript.workspace_root().await?,
                ToolchainId::JAVASCRIPT,
            )],
            None => Vec::new(),
        };
        let root_name = root_package_json.as_ref().map(|package_json| {
            package_json
                .name
                .as_ref()
                .map(|name| name.as_inner().clone())
        });
        let knowledge = Arc::new(RepositoryKnowledge::build(
            repo_root,
            root_name,
            &[],
            &workspace_roots,
        )?);
        let mut native_task_observations = Vec::new();
        let relationship_groups = root_package_json
            .as_ref()
            .map(|package_json| {
                RelationshipGroup::new(
                    "//",
                    package_json
                        .dependencies_with_kind()
                        .map(|(name, specifier, kind)| {
                            Relationship::new(
                                name,
                                kind,
                                RelationshipTarget::UnresolvedExternal {
                                    name: name.clone(),
                                    specifier: specifier.clone(),
                                },
                            )
                        })
                        .collect(),
                )
            })
            .into_iter()
            .collect();
        let relationship_knowledge = Arc::new(RelationshipKnowledge::build(
            &knowledge,
            relationship_groups,
        )?);
        let PackageGraphAssembly {
            workspace_graph,
            root_workspace_index,
            node_lookup,
        } = assembler.finish();

        let package_manager = match &javascript {
            Some(javascript) => {
                let package_manager = javascript
                    .package_manager()
                    .await?
                    .with_resolved_nub_lockfile(repo_root);
                // Command resolution is synchronous; record the resolved
                // package manager on the toolchain so it does not re-run
                // discovery.
                Some(package_manager)
            }
            None => None,
        };

        debug_assert!(single, "expected single package graph");
        if let Some(root_package_json) = &root_package_json {
            native_task_observations.push(crate::native_tasks::observation_from_package_json(
                "//",
                root_package_json,
            ));
        }
        let task_contract_observations = native_task_observations
            .iter()
            .map(|observation| (observation.scope.clone(), observation.task_contract.clone()))
            .collect::<Vec<_>>();
        let native_task_knowledge = Arc::new(
            crate::native_tasks::NativeTaskKnowledge::build(&knowledge, native_task_observations)
                .map_err(Error::NativeTasks)?,
        );

        let task_contract_knowledge = Arc::new({
            let root_engines = root_package_json
                .as_ref()
                .and_then(|package_json| package_json.engines())
                .map(|engines| {
                    engines
                        .into_iter()
                        .map(|(key, value)| (key.to_string(), value.to_string()))
                        .collect()
                })
                .unwrap_or_default();
            crate::task_contracts::TaskContractKnowledge::build_with_engines(
                task_contract_observations,
                root_engines,
            )
            .map_err(Error::TaskContracts)?
        });
        let change_knowledge = Arc::new(
            crate::change_knowledge::ChangeKnowledge::build(
                &knowledge,
                package_manager.as_ref(),
                Vec::new(),
            )
            .map_err(Error::ChangeKnowledge)?,
        );
        let mut prune_domains: Vec<Arc<dyn crate::prune_knowledge::PruneDomain>> = Vec::new();
        if let (Some(javascript), Some(package_manager), Some(root_package_json)) = (
            javascript.as_ref(),
            package_manager.as_ref(),
            root_package_json.as_ref(),
        ) {
            let workspace_manifest_contents = javascript.workspace_manifest_contents();
            prune_domains.push(javascript.prune_domain(
                repo_root,
                &knowledge,
                &relationship_knowledge,
                package_manager,
                root_package_json,
                Some(workspace_manifest_contents.as_ref()),
                lockfile.clone(),
                None,
            ));
        }
        let referenced_prune_domains =
            task_contract_knowledge
                .scopes()
                .filter_map(|(_, contract)| match contract.prune_package_mode() {
                    Some(crate::task_contracts::PrunePackageMode::NativeDomain(domain)) => {
                        Some(domain.clone())
                    }
                    _ => None,
                });
        let prune_knowledge = Arc::new(
            crate::prune_knowledge::PruneKnowledge::new(prune_domains, referenced_prune_domains)
                .map_err(Error::PruneKnowledge)?,
        );

        Ok(PackageGraph {
            graph: workspace_graph,
            root_workspace_index,
            node_lookup,
            javascript: JavaScriptFacts {
                root_package_json,
                package_manager,
                lockfile,
            },
            knowledge,
            relationship_knowledge,
            external_declarations: std::sync::OnceLock::new(),
            relationship_projections: std::sync::OnceLock::new(),
            external_resolution: ExternalResolutionKnowledge::absent(),
            external_package_identities: std::sync::OnceLock::new(),
            external_dep_to_internal_dependents: std::sync::OnceLock::new(),
            root_internal_dependencies: std::sync::OnceLock::new(),
            native_task_knowledge,
            task_contract_knowledge,
            change_knowledge,
            prune_knowledge,
            resolution_diffs: native_resolution_diffs,
            // Single-package construction is always eager: every contributor
            // was fully discovered, so no scope is inventory-only.
            unloaded_scopes: BTreeMap::new(),
        })
    }
}

impl<'a> ResolvedWorkspaces<'a> {
    #[tracing::instrument(skip(self, lockfile))]
    fn connect_internal_dependencies(
        &mut self,
        package_manager: Option<&JsPackageManager>,
        lockfile: Option<&dyn Lockfile>,
    ) -> Result<Arc<RelationshipKnowledge>, Error> {
        let knowledge = self.knowledge.as_ref();
        let path_index = WorkspacePathIndex::from_knowledge(knowledge);
        // Built once so alias dependency lookups borrow workspace entries
        // instead of allocating an owned `PackageName` per dependency query.
        let name_index =
            WorkspaceNameIndex::from_knowledge(knowledge, &self.assembler.javascript_manifests);
        // Compute once — for pnpm/Berry this reads a config file from disk.
        let (link_workspace_packages, catalogs) = match (&self.resolved_javascript, package_manager)
        {
            (Some(resolved), Some(pm)) => {
                let settings = resolved.pnpm_settings();
                (
                    pm.link_workspace_packages_resolved(self.repo_root, settings),
                    pm.read_catalogs_resolved(self.repo_root, settings),
                )
            }
            (Some(resolved), None) => {
                let settings = resolved.pnpm_settings();
                (
                    resolved
                        .package_manager()
                        .link_workspace_packages_resolved(self.repo_root, settings),
                    resolved
                        .package_manager()
                        .read_catalogs_resolved(self.repo_root, settings),
                )
            }
            (None, Some(pm)) => (
                pm.link_workspace_packages(self.repo_root, &self.repo_files),
                pm.read_catalogs(self.repo_root, &self.repo_files),
            ),
            (None, None) => (false, None),
        };
        // Lockfile workspace links are a JavaScript package-manager fact: apply
        // them to the authored `package.json` scopes that may name a workspace
        // dependency.
        let javascript_scopes: HashSet<&str> = knowledge
            .package_json_packages()
            .map(|(identity, _)| identity)
            .collect();
        let identities: Vec<_> = knowledge
            .root_javascript_scope()
            .map(|_| "//")
            .into_iter()
            .chain(knowledge.scopes().map(|scope| scope.identity()))
            .collect();
        let mut native_relationships = std::mem::take(&mut self.native_relationships);
        let inputs: Vec<_> = identities
            .into_iter()
            .map(|identity| (identity, native_relationships.remove(identity)))
            .collect();
        debug_assert!(native_relationships.is_empty());
        // Release the map's retained capacity before classification allocates
        // results.
        drop(native_relationships);
        // Every discovered package supplies its own classified relationships.
        // Only the root manifest, which no contributor owns, is classified here.
        let classifier = ManifestRelationshipClassifier::new(
            self.repo_root,
            &self.assembler.javascript_manifests,
            &path_index,
            &name_index,
            link_workspace_packages,
            catalogs.as_ref(),
        );
        let mut root_relationships = knowledge
            .root_javascript_scope()
            .zip(self.root_package_json.as_ref())
            .map(|(scope, root_package_json)| {
                classifier.classify(
                    scope.definition_path(),
                    root_package_json.dependencies_with_kind(),
                )
            });
        // RelationshipKnowledge sorts the indexed results before retaining the
        // immutable generation, so evaluation order doesn't matter.
        let groups = inputs
            .into_iter()
            .map(|(identity, native)| -> Result<_, Error> {
                let mut relationships = match native {
                    Some(relationships) => relationships,
                    None if identity == "//" => root_relationships.take().unwrap_or_default(),
                    // Inventory-only scopes and custom contributors that supply
                    // no relationships have none.
                    None => Vec::new(),
                };
                if javascript_scopes.contains(identity)
                    && let Some(lockfile) = lockfile
                {
                    let workspace_dir = knowledge
                        .scope(identity)
                        .map(|scope| scope.directory().to_unix().to_string())
                        .unwrap_or_default();
                    if let Ok(linked) = lockfile.workspace_linked_workspaces(&workspace_dir) {
                        for linked_ws in linked {
                            let Ok(rel) = turbopath::RelativeUnixPath::new(&linked_ws.path) else {
                                continue;
                            };
                            let anchored = rel.to_anchored_system_path_buf();
                            let Some(target) = path_index.get(&anchored) else {
                                continue;
                            };
                            let target_id = target.as_str();
                            if target_id == identity {
                                continue;
                            }
                            let already_internal = relationships.iter().any(|existing| {
                                matches!(
                                    existing.target(),
                                    RelationshipTarget::Internal(existing_target)
                                        if existing_target == target_id
                                ) && matches!(
                                    existing.kind(),
                                    DependencyKind::Production
                                        | DependencyKind::Optional
                                        | DependencyKind::Development
                                )
                            });
                            if already_internal {
                                continue;
                            }
                            let kind = if linked_ws.dev_only {
                                DependencyKind::Development
                            } else {
                                DependencyKind::Production
                            };
                            // Use a synthetic declaration name so a same-name
                            // external declaration on this manifest cannot
                            // shadow the lockfile-resolved workspace link in
                            // relationship projections.
                            relationships.push(Relationship::new(
                                format!("__lockfile_workspace__:{target_id}"),
                                kind,
                                RelationshipTarget::Internal(target_id.to_string()),
                            ));
                        }
                    }
                }
                Ok(RelationshipGroup::new(identity, relationships))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let relationship_knowledge = Arc::new(RelationshipKnowledge::build(knowledge, groups)?);
        self.assembler
            .project_relationships(&relationship_knowledge)?;

        Ok(relationship_knowledge)
    }

    #[tracing::instrument(skip(self))]
    async fn resolve_lockfile(mut self) -> Result<ResolvedLockfile, Error> {
        // Since we've already performed package discovery, this should just be
        // a cache hit. A pure Cargo workspace has no JavaScript toolchain and
        // therefore no package manager or lockfile.
        let package_manager = match &self.javascript {
            Some(javascript) => Some(
                javascript
                    .package_manager()
                    .await?
                    .with_resolved_nub_lockfile(self.repo_root),
            ),
            None => None,
        };
        // The JavaScript contributor read the lockfile during discovery; the
        // graph keeps the handle for workspace links. A pure Cargo workspace
        // has no JavaScript lockfile: Cargo's own lockfile is handled by the
        // Cargo toolchain.
        let lockfile = if self.load_lockfile {
            self.javascript
                .as_ref()
                .and_then(|javascript| javascript.lockfile())
        } else {
            None
        };

        let relationship_knowledge = turborepo_blocking::block_in_place(|| {
            self.connect_internal_dependencies(package_manager.as_ref(), lockfile.as_deref())
        })?;

        let Self {
            assembler,
            knowledge,
            native_external_resolutions,
            native_task_observations,
            native_change_observations,
            native_prune_domains,
            native_resolution_diffs,
            root_package_json,
            load_lockfile,
            javascript,
            unloaded_scopes,
            ..
        } = self;
        Ok(ResolvedLockfile {
            assembler,
            knowledge,
            relationship_knowledge,
            native_external_resolutions,
            native_task_observations,
            native_change_observations,
            native_prune_domains,
            native_resolution_diffs,
            root_package_json,
            lockfile,
            load_lockfile,
            package_manager,
            javascript,
            unloaded_scopes,
        })
    }
}

fn build_failure(error: Error) -> discovery::Error {
    discovery::Error::Failed(Box::new(error))
}

impl ResolvedLockfile {
    #[tracing::instrument(skip(self))]
    async fn build_inner(self) -> Result<PackageGraph, discovery::Error> {
        let Self {
            assembler,
            knowledge,
            relationship_knowledge,
            mut native_external_resolutions,
            mut native_task_observations,
            native_change_observations,
            mut native_prune_domains,
            mut native_resolution_diffs,
            root_package_json,
            lockfile: arc_lockfile,
            load_lockfile,
            package_manager,
            javascript,
            unloaded_scopes,
        } = self;
        // External resolution is produced during repository construction and
        // retained as an immutable generation. The root JavaScript lockfile
        // domain's external versions are computed by its contributor; every
        // other ecosystem supplies its own domain through discovery.
        let mut external_resolution = ExternalResolutionKnowledge::absent();
        let mut javascript_resolution_domain = None;
        if load_lockfile
            && let (Some(javascript), Some(package_manager)) =
                (javascript.as_ref(), package_manager.as_ref())
        {
            let domain = javascript
                .external_resolution_domain(&knowledge, &relationship_knowledge, package_manager)
                .map_err(|error| {
                    build_failure(Error::ExternalResolution(
                        ExternalResolutionSource::JavaScript(error),
                    ))
                })?;
            javascript_resolution_domain = Some(domain.clone());
            native_external_resolutions.push(domain);
        }
        if load_lockfile && !native_external_resolutions.is_empty() {
            let generation =
                ExternalResolutionGeneration::build(&knowledge, native_external_resolutions)
                    .map_err(|error| {
                        build_failure(Error::ExternalResolution(
                            ExternalResolutionSource::Generation(error),
                        ))
                    })?;
            external_resolution = ExternalResolutionKnowledge::complete(Arc::new(generation));
        }
        // A changed JavaScript lockfile is compared against the same
        // declarations and resolution this graph was built from.
        if let (Some(javascript), Some(package_manager), Some(root_package_json)) = (
            javascript.as_ref(),
            package_manager.as_ref(),
            root_package_json.as_ref(),
        ) {
            native_resolution_diffs.push(javascript.resolution_differ(
                *package_manager,
                root_package_json.clone(),
                &knowledge,
                &relationship_knowledge,
                arc_lockfile.clone(),
            ));
        }
        let PackageGraphAssembly {
            workspace_graph,
            root_workspace_index,
            node_lookup,
        } = assembler.finish();

        // Include root JavaScript scripts when a root package.json exists.
        if let Some(root_package_json) = &root_package_json {
            native_task_observations.push(crate::native_tasks::observation_from_package_json(
                "//",
                root_package_json,
            ));
        }
        let task_contract_observations = native_task_observations
            .iter()
            .map(|observation| (observation.scope.clone(), observation.task_contract.clone()))
            .collect::<Vec<_>>();
        let native_task_knowledge = Arc::new(
            crate::native_tasks::NativeTaskKnowledge::build(&knowledge, native_task_observations)
                .map_err(|error| discovery::Error::Failed(Box::new(Error::NativeTasks(error))))?,
        );
        let task_contract_knowledge = Arc::new({
            let root_engines = root_package_json
                .as_ref()
                .and_then(|package_json| package_json.engines())
                .map(|engines| {
                    engines
                        .into_iter()
                        .map(|(key, value)| (key.to_string(), value.to_string()))
                        .collect()
                })
                .unwrap_or_default();
            crate::task_contracts::TaskContractKnowledge::build_with_engines(
                task_contract_observations,
                root_engines,
            )
            .map_err(|error| discovery::Error::Failed(Box::new(Error::TaskContracts(error))))?
        });
        let change_knowledge = Arc::new(
            crate::change_knowledge::ChangeKnowledge::build(
                &knowledge,
                package_manager.as_ref(),
                native_change_observations,
            )
            .map_err(|error| discovery::Error::Failed(Box::new(Error::ChangeKnowledge(error))))?,
        );
        if let (Some(javascript), Some(package_manager), Some(root_package_json)) = (
            javascript.as_ref(),
            package_manager.as_ref(),
            root_package_json.as_ref(),
        ) {
            let workspace_manifest_contents = javascript.workspace_manifest_contents();
            native_prune_domains.push(javascript.prune_domain(
                knowledge.repository_root(),
                &knowledge,
                &relationship_knowledge,
                package_manager,
                root_package_json,
                Some(workspace_manifest_contents.as_ref()),
                arc_lockfile.clone(),
                javascript_resolution_domain.as_ref(),
            ));
        }
        let referenced_prune_domains =
            task_contract_knowledge
                .scopes()
                .filter_map(|(_, contract)| match contract.prune_package_mode() {
                    Some(crate::task_contracts::PrunePackageMode::NativeDomain(domain)) => {
                        Some(domain.clone())
                    }
                    _ => None,
                });
        let prune_knowledge = Arc::new(
            crate::prune_knowledge::PruneKnowledge::new(
                native_prune_domains,
                referenced_prune_domains,
            )
            .map_err(|error| discovery::Error::Failed(Box::new(Error::PruneKnowledge(error))))?,
        );

        Ok(PackageGraph {
            graph: workspace_graph,
            root_workspace_index,
            node_lookup,
            javascript: JavaScriptFacts {
                root_package_json,
                package_manager,
                lockfile: arc_lockfile,
            },
            knowledge,
            relationship_knowledge,
            external_declarations: std::sync::OnceLock::new(),
            relationship_projections: std::sync::OnceLock::new(),
            external_resolution,
            external_package_identities: std::sync::OnceLock::new(),
            external_dep_to_internal_dependents: std::sync::OnceLock::new(),
            root_internal_dependencies: std::sync::OnceLock::new(),
            native_task_knowledge,
            task_contract_knowledge,
            change_knowledge,
            prune_knowledge,
            resolution_diffs: native_resolution_diffs,
            unloaded_scopes,
        })
    }
}
