use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    sync::Arc,
};

use miette::{Diagnostic, Report};
use petgraph::graph::{Graph, NodeIndex};
use tracing::warn;
use turbopath::{AbsoluteSystemPath, AbsoluteSystemPathBuf, AnchoredSystemPathBuf};
use turborepo_lockfiles::Lockfile;

use super::{
    ExternalResolutionKnowledge, PackageGraph, PackageName, PackageNode,
    dep_splitter::{ManifestRelationshipClassifier, WorkspaceNameIndex, WorkspacePathIndex},
    javascript,
};
use crate::{
    bootstrap::{ContributorOptions, ContributorPlan, Registry},
    discovery::{
        self, CachingPackageDiscovery, LocalPackageDiscoveryBuilder, PackageDiscovery,
        PackageDiscoveryBuilder,
    },
    external_resolution::{ExternalResolutionDomain, ExternalResolutionGeneration},
    knowledge::{
        PackageScopeObservation, RelationshipGroup, RelationshipKnowledge, RepositoryKnowledge,
        ScopeKind, WorkspaceRootObservation,
    },
    package_json::{DependencyKind, PackageJson, PackageJsonLoader},
    package_manager::PackageManager,
    relationships::{Relationship, RelationshipTarget},
    repo_files::RepoFiles,
    toolchain::{
        DiscoveredPackage, DiscoveredPackageParts, DiscoveredPackageScopes, DiscoveredPackages,
        DiscoveredScopeKind, JavaScriptContributor, RepositoryContributor, ToolchainId,
    },
};

pub struct PackageGraphBuilder<'a, T> {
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
    lockfile: Option<Box<dyn Lockfile>>,
    load_lockfile: bool,
    package_discovery: T,
    package_manager: Option<PackageManager>,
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
    #[error("missing construction descriptor for discovered scope {name}")]
    MissingDescriptor { name: String },
    #[error("construction descriptor {name} has no authoritative discovered scope")]
    UnexpectedDescriptor { name: String },
    #[error("repository package knowledge was not constructed")]
    MissingRepositoryKnowledge,
    #[error("repository relationship knowledge was not constructed")]
    MissingRelationshipKnowledge,
    #[error("external resolution generation failed: {0}")]
    ExternalResolution(String),
    #[error("native task knowledge generation failed: {0}")]
    NativeTasks(String),
    #[error("Task contract knowledge error: {0}")]
    TaskContracts(String),
    #[error("Prune knowledge error: {0}")]
    PruneKnowledge(String),
    #[error("change knowledge is invalid: {0}")]
    ChangeKnowledge(String),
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

/// Attempts to extract the file path that caused the error from the error chain
/// Falls back to the lockfile path if no specific file can be determined
fn extract_file_path_from_error(
    error: &Error,
    package_manager: &crate::package_manager::PackageManager,
    repo_root: &AbsoluteSystemPath,
) -> AbsoluteSystemPathBuf {
    match error {
        Error::PackageJsonMissingName(path)
        | Error::PackageManager(crate::package_manager::Error::LockfileMissing(path))
        | Error::PackageManager(crate::package_manager::Error::UnrecognizedYarnLockfile(path)) => {
            path.clone()
        }
        Error::PackageManager(crate::package_manager::Error::Yarnrc(_)) => {
            repo_root.join_component(crate::package_manager::yarnrc::YARNRC_FILENAME)
        }
        _ => package_manager.lockfile_path(repo_root),
    }
}

impl<'a> PackageGraphBuilder<'a, LocalPackageDiscoveryBuilder> {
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
            package_discovery,
            repo_root,
            repo_files: RepoFiles::new(),
            root_package_json,
            is_single_package: false,
            package_jsons: None,
            package_json_loader: None,
            lockfile: None,
            load_lockfile: true,
            package_manager: None,
            extra_contributors: Vec::new(),
            extra_resolution_diffs: Vec::new(),
            bootstrap_registries: Vec::new(),
            bootstrap_plans: Vec::new(),
            prefetch_contributors: false,
        }
    }

    pub fn with_allow_no_package_manager(mut self, allow_no_package_manager: bool) -> Self {
        self.package_discovery
            .with_allow_no_package_manager(allow_no_package_manager);
        self
    }

    pub fn with_package_manager(mut self, package_manager: PackageManager) -> Self {
        self.package_manager = Some(package_manager.clone());
        self.package_discovery
            .with_package_manager(Some(package_manager));
        self
    }

    /// Share the calling invocation's parsed repository files with this graph
    /// and with workspace discovery.
    pub fn with_repo_files(mut self, repo_files: RepoFiles) -> Self {
        self.repo_files = repo_files.clone();
        self.package_discovery.with_repo_files(repo_files);
        self
    }
}

impl<'a, P> PackageGraphBuilder<'a, P> {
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
        self.lockfile = lockfile;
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

    fn register_bootstrap_contributors(&mut self) -> Result<(), Error> {
        let options = ContributorOptions {
            resolve_external_dependencies: self.load_lockfile,
        };
        // Legacy convenience registration observes once at construction. Root
        // loaders instead supply a retained plan, so no second probe occurs.
        for registry in std::mem::take(&mut self.bootstrap_registries) {
            self.bootstrap_plans
                .push(registry.contributor_plan(self.repo_root)?);
        }
        for plan in std::mem::take(&mut self.bootstrap_plans) {
            self.extra_contributors.extend(plan.contributors(options));
            self.extra_resolution_diffs.extend(plan.resolution_diffs());
        }
        Ok(())
    }

    /// Enable Cargo repository contribution for this graph generation.
    pub fn with_cargo(self) -> Self {
        self.with_bootstrap_registry(&Registry::new([ToolchainId::RUST]))
    }

    /// Enable uv (Python) repository contribution for this graph generation.
    pub fn with_uv(self) -> Self {
        self.with_bootstrap_registry(&Registry::new([ToolchainId::PYTHON]))
    }

    /// Enable Go repository contribution for this graph generation.
    pub fn with_go(self) -> Self {
        self.with_bootstrap_registry(&Registry::new([ToolchainId::GO]))
    }

    /// Set the package discovery strategy to use. Note that whatever strategy
    /// selected here will be wrapped in a `CachingPackageDiscovery` to
    /// prevent unnecessary work during building.
    pub fn with_package_discovery<P2: PackageDiscoveryBuilder>(
        self,
        discovery: P2,
    ) -> PackageGraphBuilder<'a, P2> {
        PackageGraphBuilder {
            repo_root: self.repo_root,
            repo_files: self.repo_files,
            root_package_json: self.root_package_json,
            is_single_package: self.is_single_package,
            package_jsons: self.package_jsons,
            package_json_loader: self.package_json_loader,
            lockfile: self.lockfile,
            load_lockfile: self.load_lockfile,
            package_discovery: discovery,
            package_manager: self.package_manager,
            extra_contributors: self.extra_contributors,
            extra_resolution_diffs: self.extra_resolution_diffs,
            bootstrap_registries: self.bootstrap_registries,
            bootstrap_plans: self.bootstrap_plans,
            prefetch_contributors: self.prefetch_contributors,
        }
    }
}

impl<T> PackageGraphBuilder<'_, T>
where
    T: PackageDiscoveryBuilder,
    T::Output: Send + Sync + 'static,
    T::Error: Into<crate::package_manager::Error>,
{
    /// Build the `PackageGraph`.
    #[tracing::instrument(skip(self))]
    pub async fn build(mut self) -> Result<PackageGraph, Error> {
        self.register_bootstrap_contributors()?;
        // Single-package mode is a JavaScript optimization, not permission to
        // discard the scopes of explicitly registered native contributors.
        self.is_single_package &= self.extra_contributors.is_empty();
        let is_single_package = self.is_single_package;

        // If no pre-supplied lockfile, start reading it on a blocking thread
        // concurrently with package discovery + JSON parsing. A pure Cargo
        // workspace has no root package.json and therefore no JavaScript
        // package manager or lockfile to read.
        let known_pm = self
            .package_manager
            .take()
            .or_else(|| {
                self.root_package_json
                    .as_ref()
                    .and_then(|root_package_json| {
                        PackageManager::get_package_manager(self.repo_root, root_package_json).ok()
                    })
            })
            .map(|pm| pm.with_resolved_nub_lockfile(self.repo_root));
        self.package_manager.clone_from(&known_pm);
        let lockfile_future = if self.load_lockfile && !is_single_package && self.lockfile.is_none()
        {
            if let (Some(pm), Some(root_package_json)) =
                (known_pm.clone(), self.root_package_json.clone())
            {
                let repo_root = self.repo_root.to_owned();
                let repo_files = self.repo_files.clone();
                Some(tokio::task::spawn_blocking(
                    move || -> Option<Box<dyn Lockfile>> {
                        pm.read_lockfile(&repo_root, &root_package_json, &repo_files)
                            .ok()
                    },
                ))
            } else {
                None
            }
        } else {
            None
        };

        let state = BuildState::new(self)?;

        match is_single_package {
            true => Ok(state.build_single_package_graph().await?),
            false => {
                let state = state.parse_package_jsons().await?;
                let state = state.resolve_lockfile(lockfile_future).await?;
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
    pub async fn build_lazy(
        mut self,
    ) -> Result<LazyPackageGraph<CachingPackageDiscovery<T::Output>>, Error> {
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
            extra_contributors,
            extra_resolution_diffs,
            lockfile,
            load_lockfile,
            package_jsons,
            package_json_loader,
            prefetch_contributors,
            ..
        } = self;

        // Preserve a caller-supplied lockfile across every recomputation.
        let lockfile: Option<Arc<dyn Lockfile>> = lockfile.map(Arc::from);

        // Resolve the package manager up front exactly as `build` does, so the
        // typed JavaScript contributor never re-runs discovery for it.
        let known_pm = package_manager
            .or_else(|| {
                root_package_json.as_ref().and_then(|root_package_json| {
                    PackageManager::get_package_manager(repo_root, root_package_json).ok()
                })
            })
            .map(|pm| pm.with_resolved_nub_lockfile(repo_root));

        let (javascript, extra_contributors) = build_contributors(
            repo_root,
            &root_package_json,
            package_discovery,
            known_pm.clone(),
            package_json_loader,
            extra_contributors,
            repo_files.clone(),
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
        let mut inventories = Vec::with_capacity(extra_contributors.len());
        for contributor in &extra_contributors {
            let inventory = contributor.discover_package_scopes().await;
            let failed = match &inventory {
                Ok(inventory) => {
                    if prefetch_contributors && !inventory.scopes().is_empty() {
                        contributor.prefetch_packages();
                    }
                    false
                }
                Err(_) => true,
            };
            inventories.push((contributor.id(), inventory));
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

        let mut plan = LazyPlan {
            repo_root: repo_root.to_owned(),
            repo_files,
            root_package_json,
            lockfile,
            load_lockfile,
            package_manager: known_pm,
            javascript,
            extra_contributors,
            extra_resolution_diffs,
            observations,
        };
        let graph = Arc::new(plan.reassemble().await?);
        // Retain the initial graph's parsed lockfile so loading an inventory-only
        // contributor does not read and parse the same lockfile again.
        plan.lockfile = graph.shared_lockfile().cloned();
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
pub struct LazyPackageGraph<P> {
    graph: Arc<PackageGraph>,
    plan: LazyPlan<P>,
}

impl<P> LazyPackageGraph<P> {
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
    pub fn into_parts(self) -> (Arc<PackageGraph>, LazyPlan<P>) {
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
pub struct LazyPlan<P> {
    repo_root: AbsoluteSystemPathBuf,
    repo_files: RepoFiles,
    root_package_json: Option<PackageJson>,
    /// Reused across every recomputation so `with_lockfile` inputs are not
    /// lost or re-read. Refreshed from each produced graph.
    lockfile: Option<Arc<dyn Lockfile>>,
    load_lockfile: bool,
    package_manager: Option<PackageManager>,
    javascript: Option<Arc<JavaScriptContributor<P>>>,
    extra_contributors: Vec<Arc<dyn RepositoryContributor>>,
    extra_resolution_diffs: Vec<Arc<dyn crate::resolution_diff::ResolutionDiff>>,
    /// One observation per contributor, JavaScript first when present.
    /// Inventory-only contributors are replaced — monotonically — by full
    /// discovery when loaded.
    observations: Vec<(ToolchainId, ContributorObservation)>,
}

impl<P> LazyPlan<P> {
    /// Read manifest-only dependency inputs without promoting any owner to
    /// authoritative discovery or retaining contributors in the result.
    pub async fn static_affectedness(
        &self,
        graph: &PackageGraph,
    ) -> Result<crate::static_dependencies::StaticAffectedness, Error> {
        let mut result = crate::static_dependencies::StaticAffectedness::default();
        for owner in graph.unloaded_owners() {
            match self.contributor(&owner) {
                Some(contributor) => match contributor.discover_static_dependencies().await? {
                    Some(packages) => {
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
                    None => result.unsupported = true,
                },
                None => result.unsupported = true,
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
            lockfile: None,
            load_lockfile: false,
            package_manager: None,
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

impl<P: PackageDiscovery + Send + Sync> LazyPlan<P> {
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
            let output = contributor.discover_packages().await?;
            if let Some(slot) = self.observations.iter_mut().find(|(id, _)| id == owner) {
                slot.1 = ContributorObservation::Full(output);
            }
        }
        let graph = self.reassemble().await?;
        // Retain the lockfile the graph consumed so the next recomputation
        // reuses it instead of re-reading it mid-run.
        self.lockfile = graph.shared_lockfile().cloned();
        Ok(graph)
    }

    /// Recompute the graph from the retained observations: JavaScript and
    /// loaded contributors assemble authoritatively; inventory-only
    /// contributors contribute scope nodes and workspace roots. Contributors
    /// are never invoked here.
    async fn reassemble(&self) -> Result<PackageGraph, Error> {
        let contributions: Vec<(ToolchainId, ContributorObservation)> = self.observations.clone();
        let repo_root: &AbsoluteSystemPath = &self.repo_root;

        // If no retained lockfile, start reading it on a blocking thread
        // concurrently with assembly. A pure Cargo workspace has no root
        // package.json and therefore no lockfile to read.
        let lockfile_future = if self.load_lockfile && self.lockfile.is_none() {
            match (self.package_manager.clone(), self.root_package_json.clone()) {
                (Some(pm), Some(root_package_json)) => {
                    let repo_root = self.repo_root.clone();
                    let repo_files = self.repo_files.clone();
                    Some(tokio::task::spawn_blocking(
                        move || -> Option<Box<dyn Lockfile>> {
                            pm.read_lockfile(&repo_root, &root_package_json, &repo_files)
                                .ok()
                        },
                    ))
                }
                _ => None,
            }
        } else {
            None
        };

        let state = BuildState {
            repo_root,
            repo_files: self.repo_files.clone(),
            single: false,
            assembler: PackageGraphAssembler::new(self.root_package_json.clone()),
            knowledge: None,
            relationship_knowledge: None,
            native_relationships: HashMap::new(),
            native_external_resolutions: Vec::new(),
            native_task_observations: Vec::new(),
            native_change_observations: Vec::new(),
            native_prune_domains: Vec::new(),
            native_resolution_diffs: self.extra_resolution_diffs.clone(),
            root_package_json: self.root_package_json.clone(),
            lockfile: self.lockfile.clone(),
            load_lockfile: self.load_lockfile,
            package_manager: self.package_manager.clone(),
            package_jsons: None,
            state: std::marker::PhantomData,
            javascript: self.javascript.clone(),
            extra_contributors: self.extra_contributors.clone(),
            contributions: Some(contributions),
            unloaded_scopes: BTreeMap::new(),
        };
        let state = state.parse_package_jsons().await?;
        let state = state.resolve_lockfile(lockfile_future).await?;
        Ok(state.build_inner().await?)
    }
}

struct BuildState<'a, S, T> {
    repo_root: &'a AbsoluteSystemPath,
    repo_files: RepoFiles,
    single: bool,
    assembler: PackageGraphAssembler,
    knowledge: Option<Arc<RepositoryKnowledge>>,
    relationship_knowledge: Option<Arc<RelationshipKnowledge>>,
    native_relationships: HashMap<String, Vec<Relationship>>,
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
    package_manager: Option<PackageManager>,
    package_jsons: Option<HashMap<AbsoluteSystemPathBuf, PackageJson>>,
    state: std::marker::PhantomData<S>,
    /// The JavaScript contributor, kept typed. Package-manager resolution for
    /// dependency splitting and lockfile handling reaches through this —
    /// documented debt, see `crate::toolchain` module docs. Absent for a
    /// pure Cargo workspace, where there is no JavaScript project to resolve
    /// a package manager or lockfile from.
    javascript: Option<Arc<JavaScriptContributor<T>>>,
    /// Additional package contributors. JavaScript is kept typed above so
    /// pre-parsed manifest input cannot be routed through an open ID.
    extra_contributors: Vec<Arc<dyn RepositoryContributor>>,
    /// Precomputed contributor observations. When `Some`, assembly consumes
    /// them instead of invoking discovery: the lazy construction path
    /// supplies one entry per registered contributor (JavaScript first when
    /// present), each either authoritative full discovery or an
    /// inventory-only scope observation. The eager
    /// [`super::PackageGraphBuilder::build`] path leaves this `None`.
    contributions: Option<Vec<(ToolchainId, ContributorObservation)>>,
    /// Scopes contributed by inventory-only observations, keyed by scope
    /// identity and mapped to the owning, not-yet-loaded toolchain. Eager
    /// construction is always empty. These scopes are graph nodes for
    /// identity/directory queries — never executable task metadata.
    unloaded_scopes: BTreeMap<PackageName, ToolchainId>,
}

struct PackageGraphAssembler {
    package_jsons: HashMap<PackageName, PackageJson>,
    workspace_graph: Graph<PackageNode, DependencyKind>,
    root_node_index: NodeIndex,
    root_workspace_index: NodeIndex,
    node_lookup: HashMap<PackageNode, NodeIndex>,
}

struct PackageGraphAssembly {
    workspace_graph: Graph<PackageNode, DependencyKind>,
    root_node_index: NodeIndex,
    root_workspace_index: NodeIndex,
    node_lookup: HashMap<PackageNode, NodeIndex>,
}

struct ObservedPackage {
    scope: PackageScopeObservation,
    descriptor: Option<(String, PackageJson)>,
    native_relationships: Option<(String, Vec<Relationship>)>,
    native_tasks: Option<crate::native_tasks::NativeTaskObservation>,
}

impl PackageGraphAssembler {
    fn new(root_package_json: Option<PackageJson>) -> Self {
        let mut package_jsons = HashMap::new();
        if let Some(root_package_json) = root_package_json {
            package_jsons.insert(PackageName::Root, root_package_json);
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
            package_jsons,
            workspace_graph,
            root_node_index,
            root_workspace_index,
            node_lookup,
        }
    }

    fn reserve(&mut self, additional: usize) {
        self.package_jsons.reserve(additional);
        self.node_lookup.reserve(additional);
    }

    fn add_scope(&mut self, name: PackageName, descriptor: Option<PackageJson>) {
        if let Some(descriptor) = descriptor {
            self.package_jsons.insert(name.clone(), descriptor);
        }
        let node = PackageNode::Workspace(name);
        let idx = self.workspace_graph.add_node(node.clone());
        self.node_lookup.insert(node, idx);
    }

    fn add_knowledge(
        &mut self,
        knowledge: &RepositoryKnowledge,
        descriptors: Vec<(String, PackageJson)>,
    ) -> Result<(), Error> {
        let mut descriptors: HashMap<_, _> = descriptors.into_iter().collect();
        self.reserve(knowledge.packages().count() + knowledge.aggregate_scopes().count());

        for package in knowledge.packages() {
            let name = package.identity();
            self.add_scope(
                PackageName::Other(name.to_string()),
                Some(
                    descriptors
                        .remove(name)
                        .ok_or_else(|| Error::MissingDescriptor {
                            name: name.to_string(),
                        })?,
                ),
            );
        }
        for aggregate in knowledge.aggregate_scopes() {
            let name = aggregate.identity();
            self.add_scope(
                PackageName::Other(name.to_string()),
                Some(
                    descriptors
                        .remove(name)
                        .ok_or_else(|| Error::MissingDescriptor {
                            name: name.to_string(),
                        })?,
                ),
            );
        }
        if let Some(name) = descriptors.keys().next() {
            return Err(Error::UnexpectedDescriptor { name: name.clone() });
        }
        Ok(())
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
            package_jsons,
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
        let mut seen = HashSet::new();
        let mut internal = HashMap::<&str, DependencyKind>::new();
        for group in relationships.groups() {
            let identity = group.source();
            if !package_jsons.contains_key(&package_name_from_identity(identity)) {
                return Err(Error::MissingDescriptor {
                    name: identity.to_string(),
                });
            }
            seen.clear();
            internal.clear();
            for relationship in group.relationships() {
                if !relationship.orders_tasks() {
                    continue;
                }
                if !seen.insert(relationship.declaration_name()) {
                    continue;
                }
                match (relationship.kind(), relationship.target()) {
                    (DependencyKind::Peer { .. }, _) => {}
                    (
                        DependencyKind::Production
                        | DependencyKind::Optional
                        | DependencyKind::Development,
                        RelationshipTarget::Internal(target),
                    ) => {
                        let kind = match relationship.kind() {
                            DependencyKind::Optional => DependencyKind::Production,
                            kind => kind,
                        };
                        internal.entry(target).or_insert(kind);
                    }
                    (
                        DependencyKind::Production
                        | DependencyKind::Optional
                        | DependencyKind::Development,
                        RelationshipTarget::UnresolvedExternal { .. },
                    ) => {}
                }
            }
            let node_idx = *node_of
                .get(identity)
                .ok_or_else(|| Error::MissingDescriptor {
                    name: identity.to_string(),
                })?;
            if internal.is_empty() {
                workspace_graph.add_edge(node_idx, root_node_index, DependencyKind::Production);
            }
            for (dependency, kind) in &internal {
                let dependency_idx =
                    *node_of
                        .get(*dependency)
                        .ok_or_else(|| Error::UnknownRelationshipTarget {
                            identity: dependency.to_string(),
                        })?;
                workspace_graph.add_edge(node_idx, dependency_idx, *kind);
            }
        }
        Ok(())
    }

    fn finish(self) -> PackageGraphAssembly {
        PackageGraphAssembly {
            workspace_graph: self.workspace_graph,
            root_node_index: self.root_node_index,
            root_workspace_index: self.root_workspace_index,
            node_lookup: self.node_lookup,
        }
    }
}

// Allows us to perform workspace discovery and parse package jsons
enum ResolvedPackageManager {}

// Allows us to build the workspace graph and list over external dependencies
enum ResolvedWorkspaces {}

// Allows us to collect all transitive deps
enum ResolvedLockfile {}

impl<'a, T> BuildState<'a, ResolvedPackageManager, T>
where
    T: PackageDiscoveryBuilder,
    T::Output: Send + Sync + 'static,
    T::Error: Into<crate::package_manager::Error>,
{
    fn new(
        builder: PackageGraphBuilder<'a, T>,
    ) -> Result<BuildState<'a, ResolvedPackageManager, CachingPackageDiscovery<T::Output>>, Error>
    {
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
            extra_contributors,
            extra_resolution_diffs,
            bootstrap_registries: _,
            bootstrap_plans: _,
            prefetch_contributors: _,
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
            package_json_loader,
            extra_contributors,
            repo_files.clone(),
        )?;

        Ok(BuildState {
            repo_root,
            repo_files,
            single,

            assembler,
            knowledge: None,
            relationship_knowledge: None,
            native_relationships: HashMap::new(),
            native_external_resolutions: Vec::new(),
            native_task_observations: Vec::new(),
            native_change_observations: Vec::new(),
            native_prune_domains: Vec::new(),
            native_resolution_diffs: extra_resolution_diffs,
            lockfile: lockfile.map(Arc::from),
            load_lockfile,
            package_manager: None,
            package_jsons,
            root_package_json,
            state: std::marker::PhantomData,
            javascript,
            extra_contributors,
            contributions: None,
            unloaded_scopes: BTreeMap::new(),
        })
    }
}

/// The typed JavaScript contributor (when a root `package.json` exists) plus
/// the additional registered contributors, as produced by
/// [`build_contributors`].
type ContributorPair<D> = (
    Option<Arc<JavaScriptContributor<CachingPackageDiscovery<D>>>>,
    Vec<Arc<dyn RepositoryContributor>>,
);

/// Construct the typed JavaScript contributor (when a root `package.json`
/// exists) plus the additional contributors, rejecting duplicate toolchain
/// ids. Shared by eager construction and lazy (re)computation.
fn build_contributors<T>(
    repo_root: &AbsoluteSystemPath,
    root_package_json: &Option<PackageJson>,
    package_discovery: T,
    package_manager: Option<PackageManager>,
    package_json_loader: Option<Arc<dyn PackageJsonLoader>>,
    extra_contributors: Vec<Arc<dyn RepositoryContributor>>,
    repo_files: RepoFiles,
) -> Result<ContributorPair<T::Output>, Error>
where
    T: PackageDiscoveryBuilder,
    T::Output: Send + Sync + 'static,
    T::Error: Into<crate::package_manager::Error>,
{
    // Pure Cargo workspace: with no root package.json there is no JavaScript
    // project, so the typed JavaScript contributor is neither constructed nor
    // queried for a package manager. The graph is built entirely from the
    // extra contributors (Cargo).
    let javascript = if root_package_json.is_none() {
        None
    } else {
        let mut contributor = JavaScriptContributor::new(
            CachingPackageDiscovery::new(package_discovery.build().map_err(Into::into)?),
            repo_root.to_owned(),
            package_manager,
            root_package_json.clone(),
        )
        .with_repo_files(repo_files);
        if let Some(loader) = package_json_loader {
            contributor = contributor.with_package_json_loader(loader);
        }
        Some(Arc::new(contributor))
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

impl<'a, T: PackageDiscovery + Send + Sync> BuildState<'a, ResolvedPackageManager, T> {
    fn observe_package(
        &self,
        toolchain: ToolchainId,
        package: DiscoveredPackage,
    ) -> Result<ObservedPackage, Error> {
        let DiscoveredPackageParts {
            name,
            name_source,
            scope_kind,
            descriptor: json,
            manifest_path,
            native_relationships,
            native_tasks,
            task_contract,
        } = package.into_parts();
        // Producer-resolved external identities are contributed to the
        // resolution generation separately.
        let task_contract =
            task_contract.unwrap_or_else(crate::task_contracts::ScopeTaskContract::empty);
        if let Some(contract_toolchain) = task_contract.toolchain()
            && contract_toolchain != &toolchain
        {
            return Err(Error::TaskContracts(format!(
                "scope task contract belongs to {contract_toolchain}, not {toolchain}"
            )));
        }
        let native_task_observation = match (name.as_ref(), native_tasks) {
            (Some(identity), Some(tasks)) => Some(crate::native_tasks::NativeTaskObservation {
                scope: identity.clone(),
                tasks,
                task_contract,
            }),
            (Some(identity), None) => {
                let mut observation =
                    crate::native_tasks::observation_from_package_json(identity.clone(), &json);
                observation.task_contract = task_contract;
                Some(observation)
            }
            (None, _) => None,
        };
        let observation = PackageScopeObservation {
            identity: name.clone(),
            name_source,
            definition_path: manifest_path.clone(),
            toolchain,
            scope_kind: match scope_kind {
                DiscoveredScopeKind::Package => ScopeKind::Package,
                DiscoveredScopeKind::Aggregate => ScopeKind::Aggregate,
            },
        };
        let native_relationships = name.clone().map(|name| (name, native_relationships));
        let descriptor = name.map(|name| (name, json));
        if descriptor.is_none() {
            tracing::debug!(
                "ignoring package definition at {} since it has no name",
                manifest_path
            );
        }
        Ok(ObservedPackage {
            scope: observation,
            descriptor,
            native_relationships,
            native_tasks: native_task_observation,
        })
    }

    // need our own type
    #[tracing::instrument(skip(self))]
    async fn parse_package_jsons(mut self) -> Result<BuildState<'a, ResolvedWorkspaces, T>, Error> {
        let mut discovered: Vec<(ToolchainId, DiscoveredPackage)> = Vec::new();
        let mut workspace_roots = Vec::new();
        // Scope observations contributed by inventory-only observations. They
        // become graph nodes with a default descriptor (exactly what full
        // native discovery contributes) but no task, relationship, or
        // contract facts.
        let mut inventory_scopes: Vec<PackageScopeObservation> = Vec::new();
        let mut inventory_descriptors: Vec<(String, PackageJson)> = Vec::new();
        // Lazy assembly injects precomputed observations; eager assembly
        // discovers from the contributors now.
        let mut contributor_outputs = match self.contributions.take() {
            Some(outputs) => outputs,
            None => {
                // A pre-supplied set of parsed package.json files (used by the
                // package-change watcher and tests) stands in for JavaScript
                // discovery only; other toolchains always discover for themselves.
                let mut contributor_outputs = Vec::with_capacity(self.extra_contributors.len() + 1);
                if let Some(javascript) = self.javascript.as_ref() {
                    let output = match self.package_jsons.take() {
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
                for contributor in &self.extra_contributors {
                    let id = contributor.id();
                    let output = contributor.discover_packages().await?;
                    contributor_outputs.push((id, ContributorObservation::Full(output)));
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
                    // collection: core's own lockfile pipeline (which appends
                    // the JavaScript domain during assembly) is the only other
                    // producer, so marking here is exact provenance —
                    // capability-owned versus core-owned — without naming any
                    // toolchain.
                    for mut domain in external_resolutions {
                        domain.mark_contributor_supplied();
                        self.native_external_resolutions.push(domain);
                    }
                    self.native_change_observations.extend(changes);
                    self.native_prune_domains.extend(prune_domains);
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
                        // A default descriptor makes the node addressable without
                        // carrying native facts. JavaScript dependency lookup uses
                        // manifest provenance, so native names cannot capture npm
                        // dependencies before or after their owner is loaded.
                        if let Some(name) = identity.clone() {
                            inventory_descriptors.push((name.clone(), PackageJson::default()));
                            self.unloaded_scopes
                                .insert(PackageName::Other(name), id.clone());
                        }
                        let observation = PackageScopeObservation {
                            identity,
                            name_source: None,
                            definition_path: scope.manifest_path().to_owned(),
                            toolchain: id.clone(),
                            scope_kind: match scope.scope_kind() {
                                DiscoveredScopeKind::Package => ScopeKind::Package,
                                DiscoveredScopeKind::Aggregate => ScopeKind::Aggregate,
                            },
                        };
                        inventory_scopes.push(observation);
                    }
                }
            }
        }

        let _span = tracing::info_span!("add_packages").entered();
        let mut observations = Vec::with_capacity(discovered.len());
        let mut descriptors = Vec::with_capacity(discovered.len());
        for (toolchain, package) in discovered {
            let observed = self.observe_package(toolchain, package)?;
            observations.push(observed.scope);
            if let Some(descriptor) = observed.descriptor {
                descriptors.push(descriptor);
            }
            if let Some((source, relationships)) = observed.native_relationships {
                self.native_relationships.insert(source, relationships);
            }
            if let Some(tasks) = observed.native_tasks {
                self.native_task_observations.push(tasks);
            }
        }
        // Inventory-only scopes join the same knowledge and descriptor sets:
        // identity and directory queries see them, and task metadata never
        // claims anything on their behalf.
        observations.extend(inventory_scopes);
        descriptors.extend(inventory_descriptors);
        let root_name = self.root_package_json.as_ref().map(|package_json| {
            package_json
                .name
                .as_ref()
                .map(|name| name.as_inner().clone())
        });
        let mut knowledge =
            RepositoryKnowledge::build(self.repo_root, root_name, &observations, &workspace_roots)?;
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
        self.assembler.add_knowledge(&knowledge, descriptors)?;
        self.knowledge = Some(knowledge);

        let Self {
            repo_root,
            single,
            assembler,
            knowledge,
            relationship_knowledge,
            native_relationships,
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
            extra_contributors,
            unloaded_scopes,
            repo_files,
            ..
        } = self;
        Ok(BuildState {
            repo_root,
            repo_files,
            single,
            assembler,
            knowledge,
            relationship_knowledge,
            native_relationships,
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
            extra_contributors,
            package_jsons: None,
            state: std::marker::PhantomData,
            contributions: None,
            unloaded_scopes,
        })
    }

    async fn build_single_package_graph(self) -> Result<PackageGraph, Error> {
        let Self {
            single,
            assembler,
            knowledge,
            relationship_knowledge: _,
            native_relationships: _,
            native_external_resolutions: _,
            native_task_observations,
            native_resolution_diffs,
            root_package_json,
            lockfile,
            javascript,
            repo_root,
            ..
        } = self;
        let workspace_roots = match &javascript {
            Some(javascript) => vec![WorkspaceRootObservation::new(
                javascript.workspace_root().await?,
                ToolchainId::JAVASCRIPT,
            )],
            None => Vec::new(),
        };
        let knowledge = match knowledge {
            Some(knowledge) => knowledge,
            None => {
                let root_name = root_package_json.as_ref().map(|package_json| {
                    package_json
                        .name
                        .as_ref()
                        .map(|name| name.as_inner().clone())
                });
                Arc::new(RepositoryKnowledge::build(
                    repo_root,
                    root_name,
                    &[],
                    &workspace_roots,
                )?)
            }
        };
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
            root_node_index,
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
        let mut native_task_observations = native_task_observations;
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
                .map_err(|error| Error::NativeTasks(error.to_string()))?,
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
            .map_err(|error| Error::TaskContracts(error.to_string()))?
        });
        let change_knowledge = Arc::new(
            crate::change_knowledge::ChangeKnowledge::build(
                &knowledge,
                package_manager.as_ref(),
                Vec::new(),
            )
            .map_err(|error| Error::ChangeKnowledge(error.to_string()))?,
        );
        let prune_knowledge = Arc::new(crate::prune_knowledge::PruneKnowledge::default());

        Ok(PackageGraph {
            graph: workspace_graph,
            root_node_index,
            root_workspace_index,
            node_lookup,
            root_package_json,
            lockfile,
            package_manager,
            knowledge,
            relationship_knowledge,
            external_declarations: std::sync::OnceLock::new(),
            relationship_projections: std::sync::OnceLock::new(),
            external_resolution: std::sync::Mutex::new(ExternalResolutionKnowledge::absent()),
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

impl<'a, T: PackageDiscovery + Send + Sync> BuildState<'a, ResolvedWorkspaces, T> {
    #[tracing::instrument(skip(self, lockfile))]
    fn connect_internal_dependencies(
        &mut self,
        package_manager: Option<&PackageManager>,
        lockfile: Option<&dyn Lockfile>,
    ) -> Result<(), Error> {
        let knowledge = self
            .knowledge
            .as_deref()
            .ok_or(Error::MissingRepositoryKnowledge)?;
        let path_index = WorkspacePathIndex::from_knowledge(knowledge);
        // Built once so alias dependency lookups borrow workspace entries
        // instead of allocating an owned `PackageName` per dependency query.
        let name_index =
            WorkspaceNameIndex::from_knowledge(knowledge, &self.assembler.package_jsons);
        // Compute once — for pnpm/Berry this reads a config file from disk.
        let link_workspace_packages = package_manager
            .is_some_and(|pm| pm.link_workspace_packages(self.repo_root, &self.repo_files));
        let catalogs =
            package_manager.and_then(|pm| pm.read_catalogs(self.repo_root, &self.repo_files));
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
            &self.assembler.package_jsons,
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
        self.relationship_knowledge = Some(relationship_knowledge);

        Ok(())
    }

    #[expect(
        clippy::expect_used,
        reason = "JavaScript package managers require the root package.json"
    )]
    #[tracing::instrument(skip(self, package_manager))]
    async fn populate_lockfile(
        &mut self,
        package_manager: &PackageManager,
    ) -> Result<Arc<dyn Lockfile>, Error> {
        match self.lockfile.take() {
            Some(lockfile) => Ok(lockfile),
            None => {
                let root_package_json = self
                    .root_package_json
                    .as_ref()
                    .expect("JavaScript package manager requires a root package.json");
                let lockfile = package_manager.read_lockfile(
                    self.repo_root,
                    root_package_json,
                    &self.repo_files,
                )?;
                Ok(Arc::from(lockfile))
            }
        }
    }

    #[tracing::instrument(skip(self, lockfile_future))]
    async fn resolve_lockfile(
        mut self,
        lockfile_future: Option<tokio::task::JoinHandle<Option<Box<dyn Lockfile>>>>,
    ) -> Result<BuildState<'a, ResolvedLockfile, T>, Error> {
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
        if self.load_lockfile
            && let Some(handle) = lockfile_future
            && let Ok(Some(lockfile)) = handle.await
        {
            self.lockfile = Some(Arc::from(lockfile));
        }

        let lockfile = if self.load_lockfile {
            match package_manager.as_ref() {
                // No JavaScript package manager (pure Cargo): no JS lockfile to
                // parse. Cargo's own lockfile is handled by the Cargo toolchain.
                None => None,
                Some(package_manager) => match self.populate_lockfile(package_manager).await {
                    Ok(lockfile) => Some(lockfile),
                    Err(e) => {
                        let problematic_file_path =
                            extract_file_path_from_error(&e, package_manager, self.repo_root);

                        warn!(
                            "An issue occurred while attempting to parse {}. Turborepo will still \
                             function, but some features may not be available:\n {:?}",
                            problematic_file_path,
                            Report::new(e)
                        );
                        None
                    }
                },
            }
        } else {
            None
        };

        turborepo_rayon_compat::block_in_place(|| {
            self.connect_internal_dependencies(package_manager.as_ref(), lockfile.as_deref())
        })?;

        let Self {
            repo_root,
            single,
            assembler,
            knowledge,
            relationship_knowledge,
            native_external_resolutions,
            native_task_observations,
            native_change_observations,
            native_prune_domains,
            native_resolution_diffs,
            root_package_json,
            load_lockfile,
            javascript,
            extra_contributors,
            unloaded_scopes,
            repo_files,
            ..
        } = self;
        Ok(BuildState {
            repo_root,
            repo_files,
            single,
            assembler,
            knowledge,
            relationship_knowledge,
            // Native contributions were consumed before lockfile setup.
            native_relationships: HashMap::new(),
            native_external_resolutions,
            native_task_observations,
            native_change_observations,
            native_prune_domains,
            native_resolution_diffs,
            root_package_json,
            lockfile,
            load_lockfile,
            package_manager,
            package_jsons: None,
            state: std::marker::PhantomData,
            javascript,
            extra_contributors,
            contributions: None,
            unloaded_scopes,
        })
    }
}

fn build_failure(error: Error) -> discovery::Error {
    discovery::Error::Failed(Box::new(error))
}

impl<T: PackageDiscovery + Send + Sync> BuildState<'_, ResolvedLockfile, T> {
    fn all_external_dependencies(
        &self,
    ) -> Result<HashMap<String, BTreeMap<String, String>>, Error> {
        let knowledge = self
            .knowledge
            .as_deref()
            .ok_or(Error::MissingRepositoryKnowledge)?;
        let relationships = self
            .relationship_knowledge
            .as_deref()
            .ok_or(Error::MissingRelationshipKnowledge)?;
        Ok(javascript::external_dependencies(knowledge, relationships))
    }

    #[tracing::instrument(skip(self))]
    async fn build_inner(mut self) -> Result<PackageGraph, discovery::Error> {
        // External resolution is produced during repository construction and
        // retained as an immutable generation. Readiness belongs to build().
        let knowledge = self
            .knowledge
            .clone()
            .ok_or_else(|| build_failure(Error::MissingRepositoryKnowledge))?;
        let package_manager = self.package_manager.clone();
        let definition_source = package_manager
            .as_ref()
            .map(|package_manager| AnchoredSystemPathBuf::from_raw(package_manager.lockfile_name()))
            .transpose()
            .map_err(Error::from)
            .map_err(build_failure)?;
        let arc_lockfile: Option<Arc<dyn Lockfile>> = self.lockfile.take();
        let mut external_resolution = ExternalResolutionKnowledge::absent();
        let mut native_external_resolutions = std::mem::take(&mut self.native_external_resolutions);

        if self.load_lockfile
            && let Some(definition_source) = definition_source
        {
            if let Some(lockfile) = arc_lockfile.clone() {
                match self.all_external_dependencies() {
                    Ok(external_dependencies) => {
                        let mut snapshot = turborepo_rayon_compat::block_in_place(|| {
                            javascript::resolve_dependencies(
                                self.repo_root,
                                &knowledge,
                                std::mem::take(&mut native_external_resolutions),
                                lockfile.as_ref(),
                                external_dependencies,
                                false,
                                definition_source,
                            )
                        })
                        .map_err(|message| build_failure(Error::ExternalResolution(message)))?;
                        if let Some(warning) = snapshot.warning.take() {
                            warn!("Unable to calculate transitive closures: {}", warning);
                        }
                        external_resolution =
                            ExternalResolutionKnowledge::complete(snapshot.generation);
                    }
                    Err(error) => {
                        warn!("Unable to calculate transitive closures: {}", error);
                        let snapshot = javascript::unavailable_resolution(
                            &knowledge,
                            std::mem::take(&mut native_external_resolutions),
                            definition_source,
                            "declarations-unavailable",
                            error.to_string(),
                            None,
                        )
                        .map_err(|message| build_failure(Error::ExternalResolution(message)))?;
                        external_resolution =
                            ExternalResolutionKnowledge::complete(snapshot.generation);
                    }
                }
            } else {
                let snapshot = javascript::unavailable_resolution(
                    &knowledge,
                    std::mem::take(&mut native_external_resolutions),
                    definition_source,
                    "lockfile-unavailable",
                    "JavaScript lockfile could not be read or parsed".to_string(),
                    None,
                )
                .map_err(|message| build_failure(Error::ExternalResolution(message)))?;
                external_resolution = ExternalResolutionKnowledge::complete(snapshot.generation);
            }
        } else if self.load_lockfile && !native_external_resolutions.is_empty() {
            let generation =
                ExternalResolutionGeneration::build(&knowledge, native_external_resolutions)
                    .map_err(|error| build_failure(Error::ExternalResolution(error.to_string())))?;
            external_resolution = ExternalResolutionKnowledge::complete(Arc::new(generation));
        }
        let Self {
            assembler,
            knowledge,
            relationship_knowledge,
            native_task_observations,
            native_change_observations,
            native_prune_domains,
            native_resolution_diffs,
            root_package_json,
            unloaded_scopes,
            ..
        } = self;
        let knowledge = knowledge.ok_or(discovery::Error::Failed(Box::new(
            Error::MissingRepositoryKnowledge,
        )))?;
        let relationship_knowledge = relationship_knowledge.ok_or(discovery::Error::Failed(
            Box::new(Error::MissingRelationshipKnowledge),
        ))?;
        let PackageGraphAssembly {
            workspace_graph,
            root_node_index,
            root_workspace_index,
            node_lookup,
        } = assembler.finish();

        // Include root JavaScript scripts when a root package.json exists.
        let mut native_task_observations = native_task_observations;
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
                .map_err(|error| {
                discovery::Error::Failed(Box::new(Error::NativeTasks(error.to_string())))
            })?,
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
            .map_err(|error| {
                discovery::Error::Failed(Box::new(Error::TaskContracts(error.to_string())))
            })?
        });
        let change_knowledge = Arc::new(
            crate::change_knowledge::ChangeKnowledge::build(
                &knowledge,
                package_manager.as_ref(),
                native_change_observations,
            )
            .map_err(|error| {
                discovery::Error::Failed(Box::new(Error::ChangeKnowledge(error.to_string())))
            })?,
        );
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
            .map_err(|error| {
                discovery::Error::Failed(Box::new(Error::PruneKnowledge(error.to_string())))
            })?,
        );

        Ok(PackageGraph {
            graph: workspace_graph,
            root_node_index,
            root_workspace_index,
            node_lookup,
            root_package_json,
            package_manager,
            lockfile: arc_lockfile,
            knowledge,
            relationship_knowledge,
            external_declarations: std::sync::OnceLock::new(),
            relationship_projections: std::sync::OnceLock::new(),
            external_resolution: std::sync::Mutex::new(external_resolution),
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

fn package_name_from_identity(identity: &str) -> PackageName {
    if identity == "//" {
        PackageName::Root
    } else {
        PackageName::Other(identity.to_string())
    }
}

#[cfg(test)]
mod test {
    use std::{
        collections::{HashMap, HashSet},
        sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    };

    use turbopath::AnchoredSystemPath;
    use turborepo_errors::Spanned;

    use super::*;
    use crate::toolchain::{
        DiscoverPackageScopesFuture, DiscoverPackagesFuture, DiscoveredPackageScope,
        DiscoveredPackageScopes, DiscoveredPackages, WorkspaceRoot,
    };

    #[tokio::test]
    async fn injected_sources_control_discovery_and_manifest_errors() {
        let dir = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(dir.path()).unwrap();
        let selected = root.join_components(&["apps", "selected", "package.json"]);
        let undiscovered = root.join_components(&["apps", "undiscovered", "package.json"]);
        let response = crate::discovery::DiscoveryResponse {
            package_manager: PackageManager::Pnpm6,
            workspaces: vec![crate::discovery::WorkspaceData::new(selected.clone(), None).unwrap()],
        };
        let manifests = HashMap::from([
            (
                selected,
                PackageJson {
                    name: Some(Spanned::new("selected".to_string())),
                    ..Default::default()
                },
            ),
            (
                undiscovered,
                PackageJson {
                    name: Some(Spanned::new("undiscovered".to_string())),
                    ..Default::default()
                },
            ),
        ]);
        let graph = PackageGraph::builder(root, PackageJson::default())
            .with_package_discovery({
                let response = response.clone();
                move || {
                    let response = response.clone();
                    async move { Ok(response) }
                }
            })
            .with_package_json_loader(move |path: &AbsoluteSystemPath| {
                manifests.get(path).cloned().ok_or_else(|| {
                    std::io::Error::new(std::io::ErrorKind::NotFound, "missing fixture manifest")
                        .into()
                })
            })
            .without_external_dependencies()
            .build()
            .await
            .unwrap();
        assert_eq!(graph.package_manager(), Some(&PackageManager::Pnpm6));
        assert!(
            graph
                .package_task_context(&PackageName::Other("selected".into()))
                .is_some()
        );
        assert!(
            graph
                .package_task_context(&PackageName::Other("undiscovered".into()))
                .is_none()
        );

        let error = PackageGraph::builder(root, PackageJson::default())
            .with_package_discovery(move || {
                let response = response.clone();
                async move { Ok(response) }
            })
            .with_package_json_loader(|_path: &AbsoluteSystemPath| {
                Err(
                    std::io::Error::new(std::io::ErrorKind::NotFound, "missing fixture manifest")
                        .into(),
                )
            })
            .without_external_dependencies()
            .build()
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            Error::PackageJson(crate::package_json::Error::Io(ref io))
                if io.kind() == std::io::ErrorKind::NotFound
        ));
    }

    struct MockDiscovery;
    impl PackageDiscovery for MockDiscovery {
        async fn discover_packages(
            &self,
        ) -> Result<crate::discovery::DiscoveryResponse, crate::discovery::Error> {
            Ok(crate::discovery::DiscoveryResponse {
                package_manager: crate::package_manager::PackageManager::Npm,
                workspaces: vec![],
            })
        }

        async fn discover_packages_blocking(
            &self,
        ) -> Result<crate::discovery::DiscoveryResponse, crate::discovery::Error> {
            self.discover_packages().await
        }
    }

    #[derive(Clone)]
    struct ManagerDiscovery(PackageManager);

    impl PackageDiscovery for ManagerDiscovery {
        async fn discover_packages(
            &self,
        ) -> Result<crate::discovery::DiscoveryResponse, crate::discovery::Error> {
            Ok(crate::discovery::DiscoveryResponse {
                package_manager: self.0.clone(),
                workspaces: Vec::new(),
            })
        }

        async fn discover_packages_blocking(
            &self,
        ) -> Result<crate::discovery::DiscoveryResponse, crate::discovery::Error> {
            self.discover_packages().await
        }
    }

    #[tokio::test]
    async fn missing_bun_patch_fails_with_external_resolution_error() {
        let temp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(temp.path()).unwrap();
        let manifest = root.join_component("package.json");
        std::fs::write(
            &manifest,
            r#"{"name":"root","dependencies":{"foo":"1.0.0"}}"#,
        )
        .unwrap();
        let lockfile: turborepo_lockfiles::BunLockfile = r#"{
            "lockfileVersion": 1,
            "workspaces": { "": { "name": "root" } },
            "packages": { "foo": ["foo@1.0.0", "", {}, "sha512-foo"] },
            "patchedDependencies": { "foo@1.0.0": "missing.patch" }
        }"#
        .parse()
        .unwrap();
        let error = PackageGraph::builder(root, PackageJson::load(&manifest).unwrap())
            .with_package_manager(PackageManager::Bun)
            .with_package_discovery(ManagerDiscovery(PackageManager::Bun))
            .with_package_jsons(Some(HashMap::new()))
            .with_lockfile(Some(Box::new(lockfile)))
            .build()
            .await
            .unwrap_err();
        let Error::Discovery(discovery::Error::Failed(source)) = &error else {
            panic!("expected a discovery failure, got {error}");
        };
        assert!(
            matches!(source.downcast_ref::<Error>(), Some(Error::ExternalResolution(message))
                if message.contains("missing.patch") && message.contains("foo@1.0.0")),
            "{error}"
        );
    }

    // npm lets an `optionalDependencies` entry override a same-named
    // `dependencies` entry, so the workspace declaration it shadows must not
    // keep the installed registry package out of the external resolution.
    #[tokio::test]
    async fn optional_override_resolves_the_installed_external_package() {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();
        let manifest = |value: serde_json::Value| PackageJson::from_value(value).unwrap();

        let package_jsons = HashMap::from([
            (
                root.join_components(&["packages", "app", "package.json"]),
                manifest(serde_json::json!({
                    "name": "app",
                    "version": "1.0.0",
                    "dependencies": { "lib": "workspace:*" },
                    "optionalDependencies": { "lib": "npm:external-lib@^1.0.0" }
                })),
            ),
            (
                root.join_components(&["packages", "lib", "package.json"]),
                manifest(serde_json::json!({ "name": "lib", "version": "1.0.0" })),
            ),
        ]);
        // npm installs the optional override, so `lib` under `node_modules` is
        // the registry package the lockfile pins, not the workspace link.
        let lockfile = turborepo_lockfiles::NpmLockfile::load(
            br#"{
                "name": "root",
                "version": "1.0.0",
                "lockfileVersion": 3,
                "requires": true,
                "packages": {
                    "": { "name": "root", "version": "1.0.0", "workspaces": ["packages/*"] },
                    "node_modules/app": { "resolved": "packages/app", "link": true },
                    "packages/app": { "name": "app", "version": "1.0.0" },
                    "packages/lib": { "name": "lib", "version": "1.0.0" },
                    "node_modules/lib": {
                        "name": "external-lib",
                        "version": "1.2.0",
                        "resolved": "https://registry.npmjs.org/external-lib/-/external-lib-1.2.0.tgz",
                        "dependencies": { "transitive": "^1.0.0" }
                    },
                    "node_modules/transitive": {
                        "version": "1.0.0",
                        "resolved": "https://registry.npmjs.org/transitive/-/transitive-1.0.0.tgz"
                    }
                }
            }"#,
        )
        .unwrap();

        let graph =
            PackageGraphBuilder::new(&root, manifest(serde_json::json!({ "name": "root" })))
                .with_single_package_mode(false)
                .with_package_discovery(MockDiscovery)
                .with_package_jsons(Some(package_jsons))
                .with_lockfile(Some(Box::new(lockfile)))
                .build()
                .await
                .unwrap();

        let mut identities: Vec<&str> = graph
            .external_package_identities()
            .iter()
            .map(|identity| identity.display_name())
            .collect();
        identities.sort_unstable();
        assert_eq!(identities, vec!["external-lib@1.2.0", "transitive@1.0.0"]);
    }

    struct RootObservingContributor {
        id: ToolchainId,
        roots: Vec<WorkspaceRoot>,
    }

    impl RepositoryContributor for RootObservingContributor {
        fn id(&self) -> ToolchainId {
            self.id.clone()
        }

        fn discover_packages(&self) -> DiscoverPackagesFuture<'_> {
            Box::pin(async move { Ok(DiscoveredPackages::new(Vec::new(), self.roots.clone())) })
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

    struct PackageWithoutRootContributor {
        root: AbsoluteSystemPathBuf,
    }

    impl RepositoryContributor for PackageWithoutRootContributor {
        fn id(&self) -> ToolchainId {
            ToolchainId::new("missing-root")
        }

        fn discover_packages(&self) -> DiscoverPackagesFuture<'_> {
            Box::pin(async move {
                Ok(DiscoveredPackages::new(
                    vec![DiscoveredPackage::package(
                        Some("orphan".to_string()),
                        PackageJson::default(),
                        self.root.join_components(&["orphan", "manifest"]),
                    )],
                    Vec::new(),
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

    struct PackageContributor {
        id: ToolchainId,
        root: AbsoluteSystemPathBuf,
        packages: Vec<DiscoveredPackage>,
    }

    impl RepositoryContributor for PackageContributor {
        fn id(&self) -> ToolchainId {
            self.id.clone()
        }

        fn discover_packages(&self) -> DiscoverPackagesFuture<'_> {
            Box::pin(async move {
                Ok(DiscoveredPackages::new(
                    self.packages.clone(),
                    vec![WorkspaceRoot::new("custom", self.root.clone())],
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

    fn custom_package(
        root: &AbsoluteSystemPath,
        name: &str,
        descriptor: PackageJson,
    ) -> DiscoveredPackage {
        let directory = name.replace(['/', '@'], "_");
        DiscoveredPackage::package(
            Some(name.to_string()),
            descriptor,
            root.join_components(&["custom-packages", &directory, "custom-manifest"]),
        )
    }

    /// Generic lazy-loading fake: counts scope-inventory and full-discovery
    /// observations separately so substitution is observable. It uses only
    /// the open `ToolchainId` — no language-specific branches.
    struct LazyContributor {
        id: ToolchainId,
        root: AbsoluteSystemPathBuf,
        scopes: Vec<DiscoveredPackageScope>,
        full_packages: Vec<DiscoveredPackage>,
        inventory_calls: Arc<AtomicUsize>,
        full_calls: Arc<AtomicUsize>,
        prefetch_calls: Arc<AtomicUsize>,
        inventory_fails: bool,
    }

    impl LazyContributor {
        fn new(
            id: ToolchainId,
            root: &AbsoluteSystemPath,
            scope_names: &[&str],
            full_packages: Vec<DiscoveredPackage>,
        ) -> Self {
            let scopes = scope_names
                .iter()
                .map(|&name| {
                    DiscoveredPackageScope::new(
                        Some(name.to_string()),
                        root.join_components(&["native", name, "manifest"]),
                    )
                })
                .collect();
            Self {
                id,
                root: root.to_owned(),
                scopes,
                full_packages,
                inventory_calls: Arc::new(AtomicUsize::new(0)),
                full_calls: Arc::new(AtomicUsize::new(0)),
                prefetch_calls: Arc::new(AtomicUsize::new(0)),
                inventory_fails: false,
            }
        }

        fn native_package(root: &AbsoluteSystemPath, name: &str) -> DiscoveredPackage {
            DiscoveredPackage::package(
                Some(name.to_string()),
                PackageJson::default(),
                root.join_components(&["native", name, "manifest"]),
            )
            .with_native_relationships(Vec::new())
            .with_native_tasks(vec![crate::native_tasks::NativeTask::command_task(
                format!("{name}-check"),
                format!("{name} check"),
                crate::native_tasks::NativeCommandProgram::Tool("native".to_string()),
                crate::native_tasks::NativeCommandArguments::new(vec!["check".to_string()]),
                None,
                crate::native_tasks::WorkingDirectoryPolicy::PackageDirectory,
            )])
        }
    }

    impl RepositoryContributor for LazyContributor {
        fn id(&self) -> ToolchainId {
            self.id.clone()
        }

        fn discover_packages(&self) -> DiscoverPackagesFuture<'_> {
            self.full_calls.fetch_add(1, Ordering::SeqCst);
            let packages = self.full_packages.clone();
            let root = self.root.clone();
            Box::pin(async move {
                Ok(DiscoveredPackages::new(
                    packages,
                    vec![WorkspaceRoot::new("lazy", root)],
                ))
            })
        }

        fn prefetch_packages(&self) {
            self.prefetch_calls.fetch_add(1, Ordering::SeqCst);
        }

        fn discover_package_scopes(&self) -> DiscoverPackageScopesFuture<'_> {
            self.inventory_calls.fetch_add(1, Ordering::SeqCst);
            let scopes = self.scopes.clone();
            let root = self.root.clone();
            let fails = self.inventory_fails;
            Box::pin(async move {
                if fails {
                    return Err(crate::toolchain::Error::Failed(
                        "malformed native manifest".into(),
                    ));
                }
                Ok(DiscoveredPackageScopes::new(
                    scopes,
                    vec![WorkspaceRoot::new("lazy", root)],
                ))
            })
        }
    }

    struct TestBootstrap {
        contributor: Arc<LazyContributor>,
        recognizes_root: bool,
        external_dependencies: Arc<AtomicBool>,
        factory_calls: Arc<AtomicUsize>,
    }

    impl crate::bootstrap::ToolchainBootstrap for TestBootstrap {
        fn id(&self) -> ToolchainId {
            self.contributor.id()
        }

        fn probe(
            &self,
            root: &AbsoluteSystemPath,
        ) -> Result<Option<crate::bootstrap::BootstrapWorkspace>, crate::bootstrap::BootstrapError>
        {
            Ok(self.recognizes_root.then(|| {
                crate::bootstrap::BootstrapWorkspace::new(
                    root.to_owned(),
                    root.join_component("native-root"),
                    self.contributor.clone(),
                )
            }))
        }

        fn contributor(
            &self,
            _root: &AbsoluteSystemPath,
            options: ContributorOptions,
        ) -> Option<Arc<dyn RepositoryContributor>> {
            self.factory_calls.fetch_add(1, Ordering::SeqCst);
            self.external_dependencies
                .store(options.resolve_external_dependencies, Ordering::SeqCst);
            Some(self.contributor.clone())
        }
    }

    #[tokio::test]
    async fn bootstrap_registry_only_registers_applicable_roots_with_final_options() {
        let temp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(temp.path()).unwrap();
        for recognizes_root in [false, true] {
            let contributor = Arc::new(LazyContributor::new(
                ToolchainId::new("custom-bootstrap"),
                root,
                &["native-pkg"],
                vec![LazyContributor::native_package(root, "native-pkg")],
            ));
            let external_dependencies = Arc::new(AtomicBool::new(true));
            let factory_calls = Arc::new(AtomicUsize::new(0));
            let registry = Registry::default().with_adapter(Arc::new(TestBootstrap {
                contributor: contributor.clone(),
                recognizes_root,
                external_dependencies: external_dependencies.clone(),
                factory_calls: factory_calls.clone(),
            }));
            let lazy = PackageGraphBuilder::new_optional(root, None)
                .with_bootstrap_registry(&registry)
                // This must work even when set after registry registration.
                .without_external_dependencies()
                .with_package_discovery(MockDiscovery)
                .build_lazy()
                .await
                .unwrap();
            assert_eq!(
                factory_calls.load(Ordering::SeqCst),
                usize::from(recognizes_root)
            );
            assert_eq!(
                contributor.inventory_calls.load(Ordering::SeqCst),
                usize::from(recognizes_root)
            );
            assert_eq!(contributor.full_calls.load(Ordering::SeqCst), 0);
            assert_eq!(lazy.graph().has_unloaded_scopes(), recognizes_root);
            if recognizes_root {
                assert!(!external_dependencies.load(Ordering::SeqCst));
            }
        }
    }

    #[tokio::test]
    async fn bootstrap_registry_preserves_probe_errors_in_eager_and_lazy_builds() {
        let temp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(temp.path()).unwrap();
        let path = root.join_component("Cargo.toml");
        path.create_with_contents("[workspace").unwrap();
        let builder = || PackageGraphBuilder::new_optional(root, None).with_cargo();
        for error in [
            builder().build().await.err().unwrap(),
            builder().build_lazy().await.err().unwrap(),
        ] {
            let Error::Bootstrap(error) = error else {
                panic!("expected bootstrap error, got {error}");
            };
            assert_eq!(error.toolchain, ToolchainId::RUST);
            assert_eq!(error.path, path);
        }
    }

    #[tokio::test]
    async fn single_package_mode_does_not_discard_registered_native_contributors() {
        let temp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(temp.path()).unwrap();
        let id = ToolchainId::new("native");
        let contributor = Arc::new(LazyContributor::new(
            id.clone(),
            root,
            &["native-pkg"],
            vec![LazyContributor::native_package(root, "native-pkg")],
        ));
        let builder = || {
            PackageGraphBuilder::new_optional(root, None)
                .with_single_package_mode(true)
                .with_contributor(contributor.clone())
        };
        let graph = builder().build().await.unwrap();
        let native = PackageName::from("native-pkg");
        assert_eq!(graph.package_toolchain(&native), Some(&id));
        assert!(!graph.has_unloaded_scopes());
        let (graph, mut plan) = builder().build_lazy().await.unwrap().into_parts();
        assert_eq!(graph.unloaded_scope_owner(&native), Some(&id));
        assert_eq!(contributor.inventory_calls.load(Ordering::SeqCst), 1);
        assert_eq!(contributor.full_calls.load(Ordering::SeqCst), 1);
        let graph = plan.load(&HashSet::from([id.clone()])).await.unwrap();
        assert_eq!(graph.package_toolchain(&native), Some(&id));
        assert!(!graph.has_unloaded_scopes());
        assert_eq!(contributor.full_calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn shared_names_survive_partial_and_full_loading() {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();
        let mut builder = PackageGraphBuilder::new(&root, PackageJson::default())
            .with_package_discovery(MockDiscovery);
        let owners = [ToolchainId::GO, ToolchainId::PYTHON, ToolchainId::RUST];
        for id in &owners {
            let dir = root.join_components(&[id.as_str()]);
            builder = builder.with_contributor(Arc::new(LazyContributor::new(
                id.clone(),
                &dir,
                &["vercel-blob"],
                vec![LazyContributor::native_package(&dir, "vercel-blob")],
            )));
        }
        let (mut graph, mut plan) = builder.build_lazy().await.unwrap().into_parts();
        for id in &owners {
            let name = PackageName::from(format!("{id}:vercel-blob"));
            assert_eq!(graph.unloaded_scope_owner(&name), Some(id));
            graph = Arc::new(plan.load(&HashSet::from([id.clone()])).await.unwrap());
            assert!(
                graph
                    .package_task_context(&name)
                    .unwrap()
                    .native_tasks()
                    .registers("vercel-blob-check")
            );
        }
        assert!(!graph.has_unloaded_scopes());
    }

    #[tokio::test]
    async fn lazy_build_inventories_scopes_without_full_discovery() {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();
        let contributor = LazyContributor::new(
            ToolchainId::new("lazy-native"),
            &root,
            &["native-pkg"],
            vec![LazyContributor::native_package(&root, "native-pkg")],
        );
        let (inventory_calls, full_calls) = (
            contributor.inventory_calls.clone(),
            contributor.full_calls.clone(),
        );

        let lazy = PackageGraphBuilder::new(&root, PackageJson::default())
            .with_package_discovery(MockDiscovery)
            .with_contributor(Arc::new(contributor))
            .build_lazy()
            .await
            .unwrap();
        let graph = lazy.graph();

        assert_eq!(
            full_calls.load(Ordering::SeqCst),
            0,
            "an inventory-only graph never invokes full native discovery"
        );
        assert_eq!(inventory_calls.load(Ordering::SeqCst), 1);
        // The inventory scope is an exact graph node: identity, directory,
        // and provenance are addressable, and it is marked as belonging to a
        // not-yet-loaded owner.
        let native = PackageName::from("native-pkg");
        assert_eq!(
            graph.unloaded_scope_owner(&native),
            Some(&ToolchainId::new("lazy-native"))
        );
        assert!(graph.has_unloaded_scopes());
        assert_eq!(
            graph.unloaded_owners(),
            BTreeSet::from([ToolchainId::new("lazy-native")])
        );
        assert_eq!(
            graph.package_toolchain(&native),
            Some(&ToolchainId::new("lazy-native"))
        );
    }

    #[tokio::test]
    async fn lazy_prefetch_waits_for_a_successful_non_empty_inventory() {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();
        // (scope names, inventory fails, prefetch requested, expected prefetches)
        let cases: [(&[&str], bool, bool, usize); 4] = [
            (&["native-pkg"], false, true, 1),
            (&["native-pkg"], false, false, 0),
            // Static analysis found nothing to own: no toolchain subprocess.
            (&[], false, true, 0),
            // Static analysis rejected the workspace: no toolchain subprocess.
            (&["native-pkg"], true, true, 0),
        ];
        for (scope_names, inventory_fails, prefetch, expected) in cases {
            let mut contributor = LazyContributor::new(
                ToolchainId::new("lazy-native"),
                &root,
                scope_names,
                Vec::new(),
            );
            contributor.inventory_fails = inventory_fails;
            let (inventory_calls, prefetch_calls, full_calls) = (
                contributor.inventory_calls.clone(),
                contributor.prefetch_calls.clone(),
                contributor.full_calls.clone(),
            );
            let result = PackageGraphBuilder::new(&root, PackageJson::default())
                .with_package_discovery(MockDiscovery)
                .with_contributor(Arc::new(contributor))
                .with_contributor_prefetch(prefetch)
                .build_lazy()
                .await;
            assert_eq!(result.is_err(), inventory_fails);
            assert_eq!(inventory_calls.load(Ordering::SeqCst), 1);
            assert_eq!(prefetch_calls.load(Ordering::SeqCst), expected);
            assert_eq!(full_calls.load(Ordering::SeqCst), 0);
        }
    }

    #[tokio::test]
    async fn lazy_load_replaces_inventory_with_authoritative_facts() {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();
        let contributor = LazyContributor::new(
            ToolchainId::new("lazy-native"),
            &root,
            &["native-pkg"],
            vec![LazyContributor::native_package(&root, "native-pkg")],
        );
        let full_calls = contributor.full_calls.clone();

        let (graph, mut plan) = PackageGraphBuilder::new(&root, PackageJson::default())
            .with_package_discovery(MockDiscovery)
            .with_contributor(Arc::new(contributor))
            .build_lazy()
            .await
            .unwrap()
            .into_parts();
        // The inventory graph marks the scope as belonging to a
        // not-yet-loaded owner; loading replaces that marking below.
        assert_eq!(
            graph.unloaded_scope_owner(&PackageName::from("native-pkg")),
            Some(&ToolchainId::new("lazy-native"))
        );
        assert!(
            !plan
                .loaded_owners()
                .contains(&ToolchainId::new("lazy-native"))
        );

        let owners = std::iter::once(ToolchainId::new("lazy-native")).collect();
        let graph = Arc::new(plan.load(&owners).await.unwrap());
        assert_eq!(full_calls.load(Ordering::SeqCst), 1);
        assert!(
            plan.loaded_owners()
                .contains(&ToolchainId::new("lazy-native"))
        );

        // The loaded scope is authoritative: no longer inventory-only, with
        // its native task catalogue present.
        let native = PackageName::from("native-pkg");
        assert_eq!(graph.unloaded_scope_owner(&native), None);
        assert!(!graph.has_unloaded_scopes());
        assert!(
            graph
                .package_task_context(&native)
                .is_some_and(|context| context.native_tasks().registers("native-pkg-check"))
        );
    }

    #[tokio::test]
    async fn lazy_load_is_monotone() {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();
        let contributor = LazyContributor::new(
            ToolchainId::new("lazy-native"),
            &root,
            &["native-pkg"],
            vec![LazyContributor::native_package(&root, "native-pkg")],
        );
        let full_calls = contributor.full_calls.clone();

        let (_graph, mut plan) = PackageGraphBuilder::new(&root, PackageJson::default())
            .with_package_discovery(MockDiscovery)
            .with_contributor(Arc::new(contributor))
            .build_lazy()
            .await
            .unwrap()
            .into_parts();

        let owners = std::iter::once(ToolchainId::new("lazy-native")).collect();
        let _ = plan.load(&owners).await.unwrap();
        let _ = plan.load(&owners).await.unwrap();
        assert_eq!(
            full_calls.load(Ordering::SeqCst),
            1,
            "loading an already-loaded owner never rediscovers it"
        );
    }

    #[tokio::test]
    async fn custom_toolchain_relationships_come_only_from_native_observations() {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();
        let dependency_descriptor = || PackageJson {
            dependencies: Some(
                [("custom-lib".to_string(), "workspace:*".to_string())]
                    .into_iter()
                    .collect(),
            ),
            ..Default::default()
        };
        let described = custom_package(&root, "described-app", dependency_descriptor());
        let declared = custom_package(&root, "declared-app", dependency_descriptor())
            .with_native_relationships(vec![Relationship::internal(
                "custom-lib",
                DependencyKind::Production,
            )]);
        let library = custom_package(&root, "custom-lib", PackageJson::default());
        let toolchain = PackageContributor {
            id: ToolchainId::new("custom-relationships"),
            root: root.clone(),
            packages: vec![described, declared, library],
        };

        let graph = PackageGraphBuilder::new(&root, PackageJson::default())
            .with_package_discovery(MockDiscovery)
            .with_contributor(Arc::new(toolchain))
            .build()
            .await
            .unwrap();

        let described_dependencies = graph
            .immediate_dependencies(&PackageNode::Workspace(PackageName::from("described-app")))
            .unwrap();
        assert_eq!(described_dependencies.len(), 1);
        assert!(described_dependencies.contains(&PackageNode::Root));
        assert!(
            graph
                .relationship_knowledge
                .groups()
                .iter()
                .find(|group| group.source() == "described-app")
                .unwrap()
                .relationships()
                .is_empty(),
            "descriptor dependencies are not classified in the builder"
        );
        assert!(
            graph
                .immediate_dependencies(&PackageNode::Workspace(PackageName::from("declared-app")))
                .unwrap()
                .contains(&PackageNode::Workspace(PackageName::from("custom-lib")))
        );
        let custom_context = graph
            .package_task_context(&PackageName::from("described-app"))
            .unwrap();
        let custom_contract = custom_context.task_contract();
        assert_eq!(custom_contract.toolchain(), None);
        assert_eq!(
            custom_contract.command_map_argv(&[("javascript".into(), vec!["node".into()])]),
            None
        );
    }

    #[tokio::test]
    async fn javascript_relationships_target_the_qualified_shared_name() {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();
        let package_jsons = HashMap::from([
            (
                root.join_components(&["packages", "app", "package.json"]),
                PackageJson {
                    name: Some(Spanned::new("app".into())),
                    dependencies: Some(
                        [("shared".to_string(), "workspace:*".to_string())]
                            .into_iter()
                            .collect(),
                    ),
                    ..Default::default()
                },
            ),
            (
                root.join_components(&["packages", "shared", "package.json"]),
                PackageJson {
                    name: Some(Spanned::new("shared".into())),
                    version: Some("1.0.0".to_string()),
                    ..Default::default()
                },
            ),
        ]);
        let native = PackageContributor {
            id: ToolchainId::new("native-shared"),
            root: root.clone(),
            packages: vec![
                custom_package(&root, "shared", PackageJson::default())
                    .with_native_relationships(Vec::new()),
            ],
        };

        let graph = PackageGraphBuilder::new(
            &root,
            PackageJson {
                name: Some(Spanned::new("root".into())),
                ..Default::default()
            },
        )
        .with_package_discovery(MockDiscovery)
        .with_package_jsons(Some(package_jsons))
        .with_contributor(Arc::new(native))
        .build()
        .await
        .unwrap();

        assert!(
            graph
                .immediate_dependencies(&PackageNode::Workspace(PackageName::from("app")))
                .unwrap()
                .contains(&PackageNode::Workspace(PackageName::from(
                    "javascript:shared"
                ))),
            "a JavaScript workspace dependency resolves to the JavaScript identity"
        );
    }

    #[tokio::test]
    async fn lockfile_linked_workspaces_stay_internal_relationships() {
        #[derive(Debug)]
        struct LinkedLockfile;
        impl Lockfile for LinkedLockfile {
            fn resolve_package(
                &self,
                _workspace_path: &str,
                _name: &str,
                _version: &str,
            ) -> Result<Option<turborepo_lockfiles::Package>, turborepo_lockfiles::Error>
            {
                Ok(None)
            }

            fn all_dependencies(
                &self,
                _key: &str,
            ) -> Result<
                Option<std::borrow::Cow<'_, BTreeMap<String, String>>>,
                turborepo_lockfiles::Error,
            > {
                Ok(None)
            }

            fn subgraph(
                &self,
                _workspace_packages: &[String],
                _packages: &[String],
            ) -> Result<Box<dyn Lockfile>, turborepo_lockfiles::Error> {
                unreachable!("lockfile pruning is not part of graph construction")
            }

            fn encode(&self) -> Result<Vec<u8>, turborepo_lockfiles::Error> {
                unreachable!("lockfile encoding is not part of graph construction")
            }

            fn global_change(&self, _other: &dyn Lockfile) -> bool {
                false
            }

            fn turbo_version(&self) -> Option<String> {
                None
            }

            fn workspace_linked_workspaces(
                &self,
                workspace_path: &str,
            ) -> Result<Vec<turborepo_lockfiles::LinkedWorkspace>, turborepo_lockfiles::Error>
            {
                if workspace_path != "packages/app" {
                    return Ok(Vec::new());
                }
                Ok(vec![turborepo_lockfiles::LinkedWorkspace {
                    path: "packages/lib".to_string(),
                    dev_only: false,
                }])
            }
        }

        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();
        let package_jsons = HashMap::from([
            (
                root.join_components(&["packages", "app", "package.json"]),
                PackageJson {
                    name: Some(Spanned::new("app".into())),
                    version: Some("1.0.0".to_string()),
                    ..Default::default()
                },
            ),
            (
                root.join_components(&["packages", "lib", "package.json"]),
                PackageJson {
                    name: Some(Spanned::new("lib".into())),
                    version: Some("1.0.0".to_string()),
                    ..Default::default()
                },
            ),
        ]);

        let graph = PackageGraphBuilder::new(
            &root,
            PackageJson {
                name: Some(Spanned::new("root".into())),
                ..Default::default()
            },
        )
        .with_package_discovery(MockDiscovery)
        .with_package_jsons(Some(package_jsons))
        .with_lockfile(Some(Box::new(LinkedLockfile)))
        .build()
        .await
        .unwrap();

        assert!(
            graph
                .immediate_dependencies(&PackageNode::Workspace(PackageName::from("app")))
                .unwrap()
                .contains(&PackageNode::Workspace(PackageName::from("lib")))
        );
        assert!(graph.relationship_knowledge.groups().iter().any(|group| {
            group.source() == "app"
                && group.relationships().iter().any(|relationship| {
                    relationship.kind() == DependencyKind::Production
                        && relationship.target() == &RelationshipTarget::Internal("lib".to_string())
                })
        }));
    }

    #[tokio::test]
    async fn reserved_root_identity_is_rejected_in_pure_native_and_mixed_repositories() {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();
        for mixed in [false, true] {
            let toolchain = PackageContributor {
                id: ToolchainId::new("reserved-root"),
                root: root.clone(),
                packages: vec![
                    custom_package(&root, "//", PackageJson::default())
                        .with_native_relationships(Vec::new()),
                ],
            };
            let result = PackageGraphBuilder::new_optional(&root, mixed.then(PackageJson::default))
                .with_package_discovery(MockDiscovery)
                .with_contributor(Arc::new(toolchain))
                .build()
                .await;

            assert!(matches!(result, Err(Error::ReservedRootIdentity { .. })));
        }
    }

    #[tokio::test]
    async fn javascript_packages_have_canonical_identities_paths_and_root_scope() {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();

        for root_name in [Some("named-root"), None] {
            let package_jsons = HashMap::from([
                (
                    root.join_components(&["apps", "app", "package.json"]),
                    PackageJson {
                        name: Some(
                            Spanned::new("app".to_string())
                                .with_range(9..14)
                                .with_text(r#"{"name": "app"}"#)
                                .with_path("apps/app/package.json".into()),
                        ),
                        ..Default::default()
                    },
                ),
                (
                    root.join_components(&["packages", "group", "nested", "package.json"]),
                    PackageJson {
                        name: Some(Spanned::new("@scope/nested".into())),
                        ..Default::default()
                    },
                ),
                (
                    root.join_components(&["packages", "unnamed", "package.json"]),
                    PackageJson::default(),
                ),
            ]);
            let root_package_json = PackageJson {
                name: root_name.map(|name| Spanned::new(name.to_string())),
                ..Default::default()
            };

            let graph = PackageGraphBuilder::new(&root, root_package_json)
                .with_package_discovery(MockDiscovery)
                .with_package_jsons(Some(package_jsons))
                .build()
                .await
                .unwrap();

            let knowledge = graph.repository_knowledge();
            assert_eq!(knowledge.repository_root(), root.as_ref());
            let root_scope = knowledge
                .root_javascript_scope()
                .expect("a root package.json creates a JavaScript execution scope");
            assert_eq!(root_scope.user_facing_name(), root_name);
            assert_eq!(
                graph
                    .package_dir(&PackageName::Root)
                    .expect("root graph scope has a directory")
                    .to_unix()
                    .as_str(),
                ""
            );
            assert_eq!(
                root_scope.definition_path().to_unix().as_str(),
                "package.json"
            );
            assert_eq!(knowledge.packages().count(), 2);
            assert!(knowledge.scope("//").is_none());
            assert!(knowledge.scope("unnamed").is_none());
            assert_eq!(knowledge.aggregate_scopes().count(), 0);
            assert_ne!(
                PackageNode::Root,
                PackageNode::Workspace(PackageName::Root),
                "the graph sentinel and root execution scope node are distinct"
            );
            assert_eq!(graph.root_javascript_scope_name(), Some(root_name));
            let sentinel = graph
                .node_view(&PackageNode::Root)
                .expect("the graph sentinel is always present");
            assert_eq!(
                sentinel.kind(),
                super::super::PackageGraphNodeKind::GraphSentinel
            );
            assert_eq!(sentinel.directory(), None);
            assert_eq!(sentinel.definition_path(), None);
            assert_eq!(sentinel.toolchain(), None);

            let root_view = graph
                .node_view(&PackageNode::Workspace(PackageName::Root))
                .expect("a package.json contributes the root JavaScript scope");
            assert_eq!(
                root_view.kind(),
                super::super::PackageGraphNodeKind::RootJavaScript
            );
            assert_eq!(
                root_view.directory(),
                Some(knowledge.repository_directory())
            );
            assert_eq!(
                root_view
                    .definition_path()
                    .map(|path| path.to_unix().to_string()),
                Some("package.json".to_string())
            );
            assert_eq!(root_view.toolchain(), Some(&ToolchainId::JAVASCRIPT));

            let app_view = graph
                .node_view(&PackageNode::Workspace(PackageName::from("app")))
                .expect("the real package has an authoritative view");
            assert_eq!(app_view.kind(), super::super::PackageGraphNodeKind::Package);
            assert_eq!(
                app_view.directory().map(|path| path.to_unix().to_string()),
                Some("apps/app".to_string())
            );
            assert_eq!(
                app_view
                    .definition_path()
                    .map(|path| path.to_unix().to_string()),
                Some("apps/app/package.json".to_string())
            );
            assert_eq!(app_view.toolchain(), Some(&ToolchainId::JAVASCRIPT));
            let app_contract = graph
                .package_task_context(&PackageName::from("app"))
                .unwrap()
                .task_contract()
                .clone();
            assert_eq!(app_contract.toolchain(), Some(&ToolchainId::JAVASCRIPT));
            assert_eq!(
                app_contract.command_map_argv(&[("javascript".into(), vec!["node".into()])]),
                Some(vec!["node".into()])
            );
            let app_name_source = app_view
                .name_source()
                .expect("the authored JavaScript name retains diagnostic provenance");
            assert_eq!(app_name_source.range, Some(9..14));
            assert_eq!(app_name_source.text.as_deref(), Some(r#"{"name": "app"}"#));
            assert_eq!(
                app_name_source.path.as_deref(),
                Some("apps/app/package.json")
            );
            assert_eq!(graph.node_views().count(), 4);

            let mut packages = graph
                .package_task_contexts()
                .map(|context| {
                    let definition = graph
                        .package_definition_path(context.package())
                        .map(|path| path.to_unix().to_string());
                    (
                        context.package().as_str().to_string(),
                        context.directory().to_unix().to_string(),
                        definition,
                    )
                })
                .collect::<Vec<_>>();
            packages.sort();

            assert_eq!(
                packages,
                vec![
                    (
                        "//".to_string(),
                        "".to_string(),
                        Some("package.json".to_string()),
                    ),
                    (
                        "@scope/nested".to_string(),
                        "packages/group/nested".to_string(),
                        Some("packages/group/nested/package.json".to_string()),
                    ),
                    (
                        "app".to_string(),
                        "apps/app".to_string(),
                        Some("apps/app/package.json".to_string()),
                    ),
                ]
            );
        }
    }

    #[tokio::test]
    async fn single_package_mode_exposes_only_the_canonical_root_scope() {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();
        let graph = PackageGraphBuilder::new(
            &root,
            PackageJson {
                name: Some(Spanned::new("user-facing-root-name".into())),
                dependencies: Some(
                    [("prod".to_string(), "1".to_string())]
                        .into_iter()
                        .collect(),
                ),
                optional_dependencies: Some(
                    [("optional".to_string(), "1".to_string())]
                        .into_iter()
                        .collect(),
                ),
                dev_dependencies: Some(
                    [("dev".to_string(), "1".to_string())].into_iter().collect(),
                ),
                peer_dependencies: Some(
                    [("peer".to_string(), "1".to_string())]
                        .into_iter()
                        .collect(),
                ),
                ..Default::default()
            },
        )
        .with_single_package_mode(true)
        .with_package_discovery(MockDiscovery)
        .build()
        .await
        .unwrap();

        let retained_generation = graph.knowledge.clone();
        assert!(Arc::ptr_eq(&retained_generation, &graph.knowledge));
        assert_eq!(
            retained_generation
                .root_javascript_scope()
                .expect("single-package mode retains the root execution scope")
                .user_facing_name(),
            Some("user-facing-root-name")
        );
        assert_eq!(retained_generation.packages().count(), 0);
        assert_eq!(
            graph.external_resolution_fallback_inputs(),
            Some(vec![root.join_component("package.json")]),
            "single-package mode must preserve package.json as a global hash input"
        );

        let contexts = graph.package_task_contexts().collect::<Vec<_>>();
        assert_eq!(contexts.len(), 1);
        assert_eq!(contexts[0].package(), &PackageName::Root);
        assert_eq!(
            contexts[0]
                .external_declarations()
                .iter()
                .map(|declaration| (declaration.declaration_name(), declaration.kind()))
                .collect::<Vec<_>>(),
            vec![
                ("prod", DependencyKind::Production),
                ("optional", DependencyKind::Optional),
                ("dev", DependencyKind::Development),
                ("peer", DependencyKind::Peer { optional: false }),
            ]
        );
        assert_eq!(
            graph
                .package_dir(&PackageName::Root)
                .unwrap()
                .to_unix()
                .to_string(),
            ""
        );
        assert_eq!(
            graph.package_definition_path(&PackageName::Root),
            Some(AnchoredSystemPath::new("package.json").unwrap())
        );
    }

    // Regression test: relationship projection must produce correct graph
    // edges and external declaration views regardless of iteration order or
    // parallelism. This captures edges and declaration projections so any
    // refactor of the collection phase (e.g. rayon parallelization) is safe.
    #[tokio::test]
    async fn test_connect_internal_dependencies_produces_correct_edges() {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();

        let mut package_jsons = HashMap::new();
        // "web" depends on "ui" (workspace:*) and "react" (external)
        package_jsons.insert(
            root.join_components(&["apps", "web", "package.json"]),
            PackageJson {
                name: Some(Spanned::new("web".into())),
                version: Some("1.0.0".to_string()),
                dependencies: Some(
                    [
                        ("ui".to_string(), "workspace:*".to_string()),
                        ("react".to_string(), "^18.0.0".to_string()),
                    ]
                    .into_iter()
                    .collect(),
                ),
                ..Default::default()
            },
        );
        // "api" depends on "utils" (workspace:*) and "express" (external)
        package_jsons.insert(
            root.join_components(&["apps", "api", "package.json"]),
            PackageJson {
                name: Some(Spanned::new("api".into())),
                version: Some("1.0.0".to_string()),
                dependencies: Some(
                    [
                        ("utils".to_string(), "workspace:*".to_string()),
                        ("express".to_string(), "^4.0.0".to_string()),
                    ]
                    .into_iter()
                    .collect(),
                ),
                ..Default::default()
            },
        );
        // "ui" has no workspace deps, only "csstype" (external)
        package_jsons.insert(
            root.join_components(&["packages", "ui", "package.json"]),
            PackageJson {
                name: Some(Spanned::new("ui".into())),
                version: Some("1.0.0".to_string()),
                dependencies: Some(
                    [("csstype".to_string(), "^3.0.0".to_string())]
                        .into_iter()
                        .collect(),
                ),
                ..Default::default()
            },
        );
        // "utils" has no deps at all
        package_jsons.insert(
            root.join_components(&["packages", "utils", "package.json"]),
            PackageJson {
                name: Some(Spanned::new("utils".into())),
                version: Some("1.0.0".to_string()),
                ..Default::default()
            },
        );

        let graph = PackageGraphBuilder::new(
            &root,
            PackageJson {
                name: Some(Spanned::new("root".into())),
                ..Default::default()
            },
        )
        .with_single_package_mode(false)
        .with_package_discovery(MockDiscovery)
        .with_package_jsons(Some(package_jsons))
        .build()
        .await
        .unwrap();

        let web_relationships = graph
            .relationship_knowledge
            .groups()
            .iter()
            .find(|group| group.source() == "web")
            .unwrap()
            .relationships();
        assert!(web_relationships.iter().any(|relationship| {
            relationship.kind() == DependencyKind::Production
                && relationship.target() == &RelationshipTarget::Internal("ui".to_string())
        }));
        assert!(web_relationships.iter().any(|relationship| {
            relationship.target()
                == &RelationshipTarget::UnresolvedExternal {
                    name: "react".to_string(),
                    specifier: "^18.0.0".to_string(),
                }
        }));

        // Verify internal dependency edges via the package graph API
        let web_name = PackageName::from("web");
        let api_name = PackageName::from("api");
        let ui_name = PackageName::from("ui");
        let utils_name = PackageName::from("utils");

        // web -> ui (internal)
        let web_deps = graph
            .immediate_dependencies(&PackageNode::Workspace(web_name.clone()))
            .unwrap();
        assert!(
            web_deps.contains(&PackageNode::Workspace(ui_name.clone())),
            "web should depend on ui, got: {:?}",
            web_deps
        );
        let mut graph_ordering: Vec<_> = web_deps
            .iter()
            .filter_map(|node| match node {
                PackageNode::Workspace(name) => Some(name.clone()),
                PackageNode::Root => None,
            })
            .collect();
        graph_ordering.sort();
        let projected_ordering: Vec<_> = graph
            .ordering_relationships()
            .direct_dependencies(&web_name)
            .expect("web is authoritative")
            .cloned()
            .collect();
        assert_eq!(projected_ordering, graph_ordering);

        let mut graph_dependencies: Vec<_> = graph
            .dependencies(&PackageNode::Workspace(web_name.clone()))
            .into_iter()
            .filter_map(|node| match node {
                PackageNode::Workspace(name) if name != &web_name => Some(name.clone()),
                PackageNode::Root | PackageNode::Workspace(_) => None,
            })
            .collect();
        graph_dependencies.sort();
        assert_eq!(
            graph
                .filtering_relationships()
                .transitive_dependencies(&web_name),
            Ok(graph_dependencies.clone())
        );
        assert_eq!(
            graph.hash_relationships().dependency_inputs(&web_name),
            Ok(graph_dependencies)
        );

        let mut graph_dependents: Vec<_> = graph
            .ancestors(&PackageNode::Workspace(ui_name.clone()))
            .into_iter()
            .filter_map(|node| match node {
                PackageNode::Workspace(name) if name != &ui_name => Some(name.clone()),
                PackageNode::Root | PackageNode::Workspace(_) => None,
            })
            .collect();
        graph_dependents.sort();
        assert_eq!(
            graph
                .filtering_relationships()
                .transitive_dependents(&ui_name),
            Ok(graph_dependents.clone())
        );
        graph_dependents.push(ui_name.clone());
        graph_dependents.sort();
        assert_eq!(
            graph
                .affected_relationships()
                .affected_by(std::slice::from_ref(&ui_name)),
            Ok(graph_dependents)
        );

        // api -> utils (internal)
        let api_deps = graph
            .immediate_dependencies(&PackageNode::Workspace(api_name.clone()))
            .unwrap();
        assert!(
            api_deps.contains(&PackageNode::Workspace(utils_name.clone())),
            "api should depend on utils, got: {:?}",
            api_deps
        );

        // ui has no internal deps -> should connect to root
        let ui_deps = graph
            .immediate_dependencies(&PackageNode::Workspace(ui_name.clone()))
            .unwrap();
        assert!(
            ui_deps.contains(&PackageNode::Root),
            "ui should depend on root (no internal deps), got: {:?}",
            ui_deps
        );

        // utils has no internal deps -> should connect to root
        let utils_deps = graph
            .immediate_dependencies(&PackageNode::Workspace(utils_name.clone()))
            .unwrap();
        assert!(
            utils_deps.contains(&PackageNode::Root),
            "utils should depend on root (no internal deps), got: {:?}",
            utils_deps
        );

        // Verify external deps are recorded correctly
        let web_ext: std::collections::BTreeMap<_, _> = graph
            .external_declarations(&web_name)
            .iter()
            .map(|declaration| {
                (
                    declaration.package_name().to_string(),
                    declaration.specifier().to_string(),
                )
            })
            .collect();
        assert_eq!(web_ext.get("react").map(|v| v.as_str()), Some("^18.0.0"));
        assert!(
            !web_ext.contains_key("ui"),
            "ui should be internal, not external"
        );

        let api_ext: std::collections::BTreeMap<_, _> = graph
            .external_declarations(&api_name)
            .iter()
            .map(|declaration| {
                (
                    declaration.package_name().to_string(),
                    declaration.specifier().to_string(),
                )
            })
            .collect();
        assert_eq!(api_ext.get("express").map(|v| v.as_str()), Some("^4.0.0"));
        assert!(
            !api_ext.contains_key("utils"),
            "utils should be internal, not external"
        );

        let ui_ext: std::collections::BTreeMap<_, _> = graph
            .external_declarations(&ui_name)
            .iter()
            .map(|declaration| {
                (
                    declaration.package_name().to_string(),
                    declaration.specifier().to_string(),
                )
            })
            .collect();
        assert_eq!(ui_ext.get("csstype").map(|v| v.as_str()), Some("^3.0.0"));

        let utils_ext: std::collections::BTreeMap<_, _> = graph
            .external_declarations(&utils_name)
            .iter()
            .map(|declaration| {
                (
                    declaration.package_name().to_string(),
                    declaration.specifier().to_string(),
                )
            })
            .collect();
        assert!(
            utils_ext.is_empty(),
            "utils should have no external deps, got: {:?}",
            utils_ext
        );
    }

    #[tokio::test]
    async fn test_dev_dependency_edge_kind() {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();

        let graph = PackageGraphBuilder::new(
            &root,
            PackageJson {
                name: Some(Spanned::new("root".into())),
                ..Default::default()
            },
        )
        .with_single_package_mode(false)
        .with_package_discovery(MockDiscovery)
        .with_package_jsons(Some({
            let mut package_jsons = HashMap::new();
            package_jsons.insert(
                root.join_components(&["apps", "web", "package.json"]),
                PackageJson {
                    name: Some(Spanned::new("web".into())),
                    version: Some("1.0.0".to_string()),
                    dependencies: Some(
                        [("lib".to_string(), "workspace:*".to_string())]
                            .into_iter()
                            .collect(),
                    ),
                    dev_dependencies: Some(
                        [("tooling".to_string(), "workspace:*".to_string())]
                            .into_iter()
                            .collect(),
                    ),
                    ..Default::default()
                },
            );
            package_jsons.insert(
                root.join_components(&["packages", "lib", "package.json"]),
                PackageJson {
                    name: Some(Spanned::new("lib".into())),
                    version: Some("1.0.0".to_string()),
                    ..Default::default()
                },
            );
            package_jsons.insert(
                root.join_components(&["packages", "tooling", "package.json"]),
                PackageJson {
                    name: Some(Spanned::new("tooling".into())),
                    version: Some("1.0.0".to_string()),
                    ..Default::default()
                },
            );
            package_jsons
        }))
        .build()
        .await
        .unwrap();

        let web = PackageNode::Workspace(PackageName::from("web"));
        let lib = PackageNode::Workspace(PackageName::from("lib"));
        let tooling = PackageNode::Workspace(PackageName::from("tooling"));

        assert_eq!(
            graph.dependency_kind(&web, &lib),
            Some(DependencyKind::Production)
        );
        assert_eq!(
            graph.dependency_kind(&web, &tooling),
            Some(DependencyKind::Development)
        );

        let web_closure = graph.production_transitive_closure([&web]);
        assert!(web_closure.contains(&web));
        assert!(web_closure.contains(&lib));
        assert!(!web_closure.contains(&tooling));
    }

    #[tokio::test]
    async fn test_duplicate_dependency_prefers_production_kind() {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();

        let graph = PackageGraphBuilder::new(
            &root,
            PackageJson {
                name: Some(Spanned::new("root".into())),
                ..Default::default()
            },
        )
        .with_single_package_mode(false)
        .with_package_discovery(MockDiscovery)
        .with_package_jsons(Some({
            let mut package_jsons = HashMap::new();
            package_jsons.insert(
                root.join_components(&["apps", "web", "package.json"]),
                PackageJson {
                    name: Some(Spanned::new("web".into())),
                    version: Some("1.0.0".to_string()),
                    dependencies: Some(
                        [("shared".to_string(), "workspace:*".to_string())]
                            .into_iter()
                            .collect(),
                    ),
                    dev_dependencies: Some(
                        [("shared".to_string(), "workspace:*".to_string())]
                            .into_iter()
                            .collect(),
                    ),
                    peer_dependencies: Some(
                        [("shared".to_string(), "workspace:*".to_string())]
                            .into_iter()
                            .collect(),
                    ),
                    ..Default::default()
                },
            );
            package_jsons.insert(
                root.join_components(&["packages", "shared", "package.json"]),
                PackageJson {
                    name: Some(Spanned::new("shared".into())),
                    version: Some("1.0.0".to_string()),
                    ..Default::default()
                },
            );
            package_jsons
        }))
        .build()
        .await
        .unwrap();

        let web = PackageNode::Workspace(PackageName::from("web"));
        let shared = PackageNode::Workspace(PackageName::from("shared"));

        assert_eq!(
            graph.dependency_kind(&web, &shared),
            Some(DependencyKind::Production)
        );
        let retained_kinds: Vec<_> = graph
            .relationship_knowledge
            .groups()
            .iter()
            .find(|group| group.source() == "web")
            .unwrap()
            .relationships()
            .iter()
            .filter(|relationship| relationship.declaration_name() == "shared")
            .map(Relationship::kind)
            .collect();
        assert_eq!(
            retained_kinds,
            [
                DependencyKind::Production,
                DependencyKind::Development,
                DependencyKind::Peer { optional: false },
            ]
        );
    }

    #[tokio::test]
    async fn test_peer_workspace_dep_does_not_override_concrete_external_dep() {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();

        let graph = PackageGraphBuilder::new(
            &root,
            PackageJson {
                name: Some(Spanned::new("root".into())),
                ..Default::default()
            },
        )
        .with_single_package_mode(false)
        .with_package_discovery(MockDiscovery)
        .with_package_jsons(Some({
            let mut package_jsons = HashMap::new();
            package_jsons.insert(
                root.join_components(&["packages", "a", "package.json"]),
                PackageJson {
                    name: Some(Spanned::new("a".into())),
                    version: Some("1.0.0".to_string()),
                    dependencies: Some(
                        [("b".to_string(), "workspace:*".to_string())]
                            .into_iter()
                            .collect(),
                    ),
                    ..Default::default()
                },
            );
            package_jsons.insert(
                root.join_components(&["packages", "b", "package.json"]),
                PackageJson {
                    name: Some(Spanned::new("b".into())),
                    version: Some("1.0.0".to_string()),
                    dev_dependencies: Some(
                        [("buffer".to_string(), "npm:buffer@6.0.3".to_string())]
                            .into_iter()
                            .collect(),
                    ),
                    peer_dependencies: Some(
                        [("buffer".to_string(), "workspace:*".to_string())]
                            .into_iter()
                            .collect(),
                    ),
                    ..Default::default()
                },
            );
            package_jsons.insert(
                root.join_components(&["packages", "buffer", "package.json"]),
                PackageJson {
                    name: Some(Spanned::new("buffer".into())),
                    version: Some("6.0.3".to_string()),
                    ..Default::default()
                },
            );
            package_jsons
        }))
        .build()
        .await
        .unwrap();

        let b = PackageName::from("b");
        let buffer = PackageName::from("buffer");
        let b_deps = graph
            .immediate_dependencies(&PackageNode::Workspace(b.clone()))
            .unwrap();
        assert!(
            !b_deps.contains(&PackageNode::Workspace(buffer)),
            "peer workspace specifier should not create an internal edge when a concrete external \
             dependency exists, got: {:?}",
            b_deps
        );

        let b_external = {
            let decls: std::collections::BTreeMap<_, _> = graph
                .external_declarations(&b)
                .iter()
                .map(|d| (d.package_name().to_string(), d.specifier().to_string()))
                .collect();
            decls
        };
        assert_eq!(
            b_external.get("buffer").map(|v| v.as_str()),
            Some("npm:buffer@6.0.3")
        );
    }

    #[tokio::test]
    async fn test_pure_peer_workspace_dep_does_not_create_edge() {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();

        let graph = PackageGraphBuilder::new(
            &root,
            PackageJson {
                name: Some(Spanned::new("root".into())),
                ..Default::default()
            },
        )
        .with_single_package_mode(false)
        .with_package_discovery(MockDiscovery)
        .with_package_jsons(Some({
            let mut package_jsons = HashMap::new();
            package_jsons.insert(
                root.join_components(&["packages", "a", "package.json"]),
                PackageJson {
                    name: Some(Spanned::new("a".into())),
                    version: Some("1.0.0".to_string()),
                    dependencies: Some(
                        [("b".to_string(), "workspace:*".to_string())]
                            .into_iter()
                            .collect(),
                    ),
                    ..Default::default()
                },
            );
            package_jsons.insert(
                root.join_components(&["packages", "b", "package.json"]),
                PackageJson {
                    name: Some(Spanned::new("b".into())),
                    version: Some("1.0.0".to_string()),
                    peer_dependencies: Some(
                        [("a".to_string(), "workspace:*".to_string())]
                            .into_iter()
                            .collect(),
                    ),
                    ..Default::default()
                },
            );
            package_jsons
        }))
        .build()
        .await
        .unwrap();

        let a = PackageName::from("a");
        let b = PackageName::from("b");

        let a_deps = graph
            .immediate_dependencies(&PackageNode::Workspace(a.clone()))
            .unwrap();
        assert!(
            a_deps.contains(&PackageNode::Workspace(b.clone())),
            "a should depend on b, got: {:?}",
            a_deps
        );

        let b_deps = graph
            .immediate_dependencies(&PackageNode::Workspace(b.clone()))
            .unwrap();
        assert!(
            !b_deps.contains(&PackageNode::Workspace(a)),
            "pure peer workspace specifier should not create an internal edge, got: {:?}",
            b_deps
        );

        assert!(
            graph.find_cycles().is_empty(),
            "package graph should be acyclic once the pure peer edge is dropped"
        );
    }

    #[tokio::test]
    async fn test_external_peer_dep_is_retained_as_peer_declaration() {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();

        let graph = PackageGraphBuilder::new(
            &root,
            PackageJson {
                name: Some(Spanned::new("root".into())),
                ..Default::default()
            },
        )
        .with_single_package_mode(false)
        .with_package_discovery(MockDiscovery)
        .with_package_jsons(Some({
            let mut package_jsons = HashMap::new();
            package_jsons.insert(
                root.join_components(&["packages", "a", "package.json"]),
                PackageJson {
                    name: Some(Spanned::new("a".into())),
                    version: Some("1.0.0".to_string()),
                    peer_dependencies: Some(
                        [("react".to_string(), "*".to_string())]
                            .into_iter()
                            .collect(),
                    ),
                    ..Default::default()
                },
            );
            package_jsons
        }))
        .build()
        .await
        .unwrap();

        let a = PackageName::from("a");
        let declaration = graph
            .external_declarations(&a)
            .iter()
            .find(|declaration| declaration.package_name() == "react")
            .expect("external peer should remain available to declaration consumers");
        assert_eq!(declaration.kind(), DependencyKind::Peer { optional: false });
        let resolution_inputs =
            javascript::external_dependencies(&graph.knowledge, &graph.relationship_knowledge);
        assert!(
            resolution_inputs
                .values()
                .all(|dependencies| !dependencies.contains_key("react")),
            "external peer dependency must not reach JavaScript resolution inputs, got: \
             {resolution_inputs:?}"
        );
    }

    #[tokio::test]
    async fn test_external_peers_preserve_optional_metadata() {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();

        let graph = PackageGraphBuilder::new(
            &root,
            PackageJson {
                name: Some(Spanned::new("root".into())),
                ..Default::default()
            },
        )
        .with_single_package_mode(false)
        .with_package_discovery(MockDiscovery)
        .with_package_jsons(Some({
            let mut package_jsons = HashMap::new();
            package_jsons.insert(
                root.join_components(&["packages", "a", "package.json"]),
                PackageJson::from_value(serde_json::json!({
                    "name": "a",
                    "version": "1.0.0",
                    "peerDependencies": {
                        "react": "*",
                        "lodash": "*"
                    },
                    "peerDependenciesMeta": {
                        "react": { "optional": true }
                    }
                }))
                .unwrap(),
            );
            package_jsons
        }))
        .build()
        .await
        .unwrap();

        let a = PackageName::from("a");
        let peers: std::collections::BTreeMap<_, _> = graph
            .external_declarations(&a)
            .iter()
            .map(|declaration| (declaration.package_name(), declaration.kind()))
            .collect();
        assert_eq!(
            peers.get("react"),
            Some(&DependencyKind::Peer { optional: true })
        );
        assert_eq!(
            peers.get("lodash"),
            Some(&DependencyKind::Peer { optional: false })
        );
        let resolution_inputs =
            javascript::external_dependencies(&graph.knowledge, &graph.relationship_knowledge);
        assert!(
            resolution_inputs.values().all(|dependencies| {
                !dependencies.contains_key("react") && !dependencies.contains_key("lodash")
            }),
            "peer dependencies must not reach JavaScript resolution inputs, got: \
             {resolution_inputs:?}"
        );
    }

    #[tokio::test]
    async fn test_peer_dependencies_do_not_create_internal_edges() {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();

        let graph = PackageGraphBuilder::new(
            &root,
            PackageJson {
                name: Some(Spanned::new("root".into())),
                ..Default::default()
            },
        )
        .with_single_package_mode(false)
        .with_package_discovery(MockDiscovery)
        .with_package_jsons(Some({
            let mut package_jsons = HashMap::new();
            package_jsons.insert(
                root.join_components(&["packages", "app", "package.json"]),
                PackageJson {
                    name: Some(Spanned::new("app".into())),
                    version: Some("1.0.0".to_string()),
                    dependencies: Some(
                        [("lib".to_string(), "workspace:*".to_string())]
                            .into_iter()
                            .collect(),
                    ),
                    ..Default::default()
                },
            );
            package_jsons.insert(
                root.join_components(&["packages", "lib", "package.json"]),
                PackageJson {
                    name: Some(Spanned::new("lib".into())),
                    version: Some("1.0.0".to_string()),
                    peer_dependencies: Some(
                        [
                            ("app".to_string(), "workspace:*".to_string()),
                            ("react".to_string(), "*".to_string()),
                        ]
                        .into_iter()
                        .collect(),
                    ),
                    ..Default::default()
                },
            );
            package_jsons
        }))
        .build()
        .await
        .unwrap();

        let app = PackageNode::Workspace(PackageName::from("app"));
        let lib_name = PackageName::from("lib");
        let lib = PackageNode::Workspace(lib_name.clone());

        let lib_closure = graph.transitive_closure([&lib]);
        assert!(
            !lib_closure.contains(&app),
            "package graph closure for lib should exclude pure-peer workspace app, got: \
             {lib_closure:?}"
        );
        assert!(
            graph.transitive_closure([&app]).contains(&lib),
            "prune closure for app should include its regular dependency lib"
        );

        let react = graph
            .external_declarations(&lib_name)
            .iter()
            .find(|declaration| declaration.package_name() == "react")
            .expect("external peer should remain available to declaration consumers");
        assert_eq!(react.kind(), DependencyKind::Peer { optional: false });
        let resolution_inputs =
            javascript::external_dependencies(&graph.knowledge, &graph.relationship_knowledge);
        assert!(
            resolution_inputs
                .values()
                .all(|dependencies| !dependencies.contains_key("react")),
            "external peer must not reach JavaScript resolution inputs, got: {resolution_inputs:?}"
        );
    }

    #[tokio::test]
    async fn test_duplicate_package_names() {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();
        let builder = PackageGraphBuilder::new(
            &root,
            PackageJson {
                name: Some(Spanned::new("root".into())),
                ..Default::default()
            },
        )
        .with_package_discovery(MockDiscovery)
        .with_package_jsons(Some({
            let mut map = HashMap::new();
            map.insert(
                root.join_components(&["packages", "a", "package.json"]),
                PackageJson {
                    name: Some(Spanned::new("foo".into())),
                    ..Default::default()
                },
            );
            map.insert(
                root.join_components(&["packages", "b", "package.json"]),
                PackageJson {
                    name: Some(Spanned::new("foo".into())),
                    ..Default::default()
                },
            );
            map
        }));
        let error = builder.build().await.unwrap_err();
        let Error::DuplicateWorkspace {
            name,
            path,
            existing_path,
        } = error
        else {
            panic!("expected duplicate workspace error, got {error:?}");
        };
        let mut paths = [path.replace('\\', "/"), existing_path.replace('\\', "/")];
        paths.sort();

        assert_eq!(name, "foo");
        assert_eq!(
            paths,
            ["packages/a/package.json", "packages/b/package.json"]
        );
    }

    #[tokio::test]
    async fn package_definition_outside_repository_is_a_typed_error() {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();
        let outside = AbsoluteSystemPathBuf::new(if cfg!(windows) {
            r"C:\outside\package.json"
        } else {
            "/outside/package.json"
        })
        .unwrap();
        let result = PackageGraphBuilder::new(&root, PackageJson::default())
            .with_package_discovery(MockDiscovery)
            .with_package_jsons(Some(HashMap::from([(
                outside.clone(),
                PackageJson {
                    name: Some(Spanned::new("escaped".into())),
                    ..Default::default()
                },
            )])))
            .build()
            .await;

        assert!(matches!(
            result,
            Err(Error::DefinitionOutsideRepository {
                path,
                repository_root,
            }) if path == outside && repository_root == root
        ));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn package_definition_escaping_through_symlink_is_a_typed_error() {
        let tempdir = tempfile::tempdir().unwrap();
        let repository = tempdir.path().join("repository");
        let outside = tempdir.path().join("outside");
        std::fs::create_dir_all(repository.join("packages")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("package.json"), "{}").unwrap();
        std::os::unix::fs::symlink(&outside, repository.join("packages/escaped")).unwrap();

        let root = AbsoluteSystemPathBuf::new(
            dunce::canonicalize(&repository)
                .unwrap()
                .to_string_lossy()
                .into_owned(),
        )
        .unwrap();
        let definition = root.join_components(&["packages", "escaped", "package.json"]);
        let result = PackageGraphBuilder::new(&root, PackageJson::default())
            .with_package_discovery(MockDiscovery)
            .with_package_jsons(Some(HashMap::from([(
                definition.clone(),
                PackageJson {
                    name: Some(Spanned::new("escaped".into())),
                    ..Default::default()
                },
            )])))
            .build()
            .await;

        assert!(matches!(
            result,
            Err(Error::DefinitionOutsideRepository {
                path,
                repository_root,
            }) if path == definition && repository_root == root
        ));
    }

    #[tokio::test]
    async fn single_package_reports_javascript_and_registered_contributor_roots() {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();
        let graph = PackageGraphBuilder::new(&root, PackageJson::default())
            .with_package_manager(PackageManager::Npm)
            .with_package_discovery(MockDiscovery)
            .with_package_jsons(Some(HashMap::new()))
            .with_single_package_mode(true)
            .with_contributor(Arc::new(RootObservingContributor {
                id: ToolchainId::new("extra"),
                roots: vec![WorkspaceRoot::new("extra", root.clone())],
            }))
            .build()
            .await
            .unwrap();
        let roots = graph
            .repository_knowledge()
            .workspace_roots()
            .collect::<Vec<_>>();
        assert_eq!(roots.len(), 2);
        assert!(roots.iter().any(|root| root.kind() == "npm"));
        assert!(roots.iter().any(|root| root.kind() == "extra"));
    }

    #[tokio::test]
    async fn contributor_ids_are_unique() {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();
        let id = ToolchainId::new("duplicate");
        let result = PackageGraphBuilder::new(&root, PackageJson::default())
            .with_package_discovery(MockDiscovery)
            .with_package_jsons(Some(HashMap::new()))
            .with_contributor(Arc::new(RootObservingContributor {
                id: id.clone(),
                roots: Vec::new(),
            }))
            .with_contributor(Arc::new(RootObservingContributor {
                id: id.clone(),
                roots: Vec::new(),
            }))
            .build()
            .await;

        assert!(
            matches!(result, Err(Error::DuplicateContributor { id: duplicate }) if duplicate == id)
        );

        let result = PackageGraphBuilder::new(&root, PackageJson::default())
            .with_package_discovery(MockDiscovery)
            .with_contributor(Arc::new(RootObservingContributor {
                id: ToolchainId::JAVASCRIPT,
                roots: Vec::new(),
            }))
            .build()
            .await;
        assert!(matches!(
            result,
            Err(Error::DuplicateContributor { id }) if id == ToolchainId::JAVASCRIPT
        ));
    }

    #[tokio::test]
    async fn contributor_cannot_contribute_multiple_workspace_root_kinds() {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();
        let first = root.join_component("first");
        let second = root.join_component("second");

        let duplicate = PackageGraphBuilder::new(&root, PackageJson::default())
            .with_package_discovery(MockDiscovery)
            .with_package_jsons(Some(HashMap::new()))
            .with_contributor(Arc::new(RootObservingContributor {
                id: ToolchainId::new("future-one"),
                roots: vec![
                    WorkspaceRoot::new("npm", first.clone()),
                    WorkspaceRoot::new("pnpm", second.clone()),
                ],
            }))
            .build()
            .await;
        assert!(matches!(
            duplicate,
            Err(Error::MultipleWorkspaceRoots {
                ref toolchain,
                ref accepted_kind,
                ref conflicting_kind,
                ..
            }) if toolchain == &ToolchainId::new("future-one")
                && accepted_kind == "npm"
                && conflicting_kind == "pnpm"
        ));

        let graph = PackageGraphBuilder::new(&root, PackageJson::default())
            .with_package_discovery(MockDiscovery)
            .with_package_jsons(Some(HashMap::new()))
            .with_contributor(Arc::new(RootObservingContributor {
                id: ToolchainId::new("future-two"),
                roots: vec![WorkspaceRoot::new("future-a", first)],
            }))
            .with_contributor(Arc::new(RootObservingContributor {
                id: ToolchainId::new("future-three"),
                roots: vec![WorkspaceRoot::new("future-b", second)],
            }))
            .build()
            .await
            .unwrap();
        assert_eq!(graph.repository_knowledge().workspace_roots().count(), 3);
    }

    #[tokio::test]
    async fn same_physical_root_retains_each_core_bound_producer() {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();
        let first = ToolchainId::new("future-first");
        let second = ToolchainId::new("future-second");
        let graph = PackageGraphBuilder::new(&root, PackageJson::default())
            .with_package_discovery(MockDiscovery)
            .with_package_jsons(Some(HashMap::new()))
            .with_contributor(Arc::new(RootObservingContributor {
                id: first.clone(),
                roots: vec![WorkspaceRoot::new("shared", root.clone())],
            }))
            .with_contributor(Arc::new(RootObservingContributor {
                id: second.clone(),
                roots: vec![WorkspaceRoot::new("shared", root.clone())],
            }))
            .build()
            .await
            .unwrap();
        let owners = graph
            .repository_knowledge()
            .workspace_roots()
            .filter(|root| root.kind() == "shared")
            .map(|root| root.toolchain().clone())
            .collect::<HashSet<_>>();

        assert_eq!(owners, HashSet::from([first, second]));
    }

    #[tokio::test]
    async fn contributed_packages_require_a_workspace_root() {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();
        let result = PackageGraphBuilder::new(&root, PackageJson::default())
            .with_package_discovery(MockDiscovery)
            .with_package_jsons(Some(HashMap::new()))
            .with_contributor(Arc::new(PackageWithoutRootContributor {
                root: root.clone(),
            }))
            .build()
            .await;
        assert!(matches!(
            result,
            Err(Error::MissingWorkspaceRoot { ref toolchain })
                if toolchain == &ToolchainId::new("missing-root")
        ));

        // A root returned by another registry entry cannot claim ownership for
        // the package producer, even when its kind and path would otherwise be
        // accepted.
        let cross_producer = PackageGraphBuilder::new(&root, PackageJson::default())
            .with_package_discovery(MockDiscovery)
            .with_package_jsons(Some(HashMap::new()))
            .with_contributor(Arc::new(RootObservingContributor {
                id: ToolchainId::new("spoof-attempt"),
                roots: vec![WorkspaceRoot::new("claimed", root.clone())],
            }))
            .with_contributor(Arc::new(PackageWithoutRootContributor {
                root: root.clone(),
            }))
            .build()
            .await;
        assert!(matches!(
            cross_producer,
            Err(Error::MissingWorkspaceRoot { ref toolchain })
                if toolchain == &ToolchainId::new("missing-root")
        ));

        PackageGraphBuilder::new(&root, PackageJson::default())
            .with_package_discovery(MockDiscovery)
            .with_package_jsons(Some(HashMap::new()))
            .with_contributor(Arc::new(RootObservingContributor {
                id: ToolchainId::new("empty-no-op"),
                roots: Vec::new(),
            }))
            .build()
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn discovery_manager_must_match_the_authoritative_command_family() {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();
        let mismatch = PackageGraphBuilder::new(&root, PackageJson::default())
            .with_package_manager(PackageManager::Npm)
            .with_package_discovery(ManagerDiscovery(PackageManager::Pnpm9))
            .build()
            .await;
        assert!(matches!(
            mismatch,
            Err(Error::Discovery(crate::discovery::Error::InvalidResponse(
                _
            )))
        ));

        for (authoritative, discovered, family) in [
            (PackageManager::Pnpm9, PackageManager::Pnpm6, "pnpm"),
            (PackageManager::Berry, PackageManager::Yarn, "yarn"),
        ] {
            let graph = PackageGraphBuilder::new(&root, PackageJson::default())
                .with_package_manager(authoritative.clone())
                .with_package_discovery(ManagerDiscovery(discovered))
                .build()
                .await
                .unwrap();
            assert_eq!(graph.package_manager(), Some(&authoritative));
            assert!(
                graph
                    .repository_knowledge()
                    .workspace_roots()
                    .any(|root| root.kind() == family)
            );
        }
    }

    #[tokio::test]
    async fn multiple_contributed_cargo_roots_use_generic_core_validation() {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();
        let result = PackageGraphBuilder::new(&root, PackageJson::default())
            .with_package_discovery(MockDiscovery)
            .with_package_jsons(Some(HashMap::new()))
            .with_contributor(Arc::new(RootObservingContributor {
                id: ToolchainId::new("future-cargo-adapter"),
                roots: vec![
                    WorkspaceRoot::new("cargo", root.join_component("first")),
                    WorkspaceRoot::new("cargo", root.join_component("second")),
                ],
            }))
            .build()
            .await;
        assert!(matches!(
            result,
            Err(Error::MultipleWorkspaceRoots { ref toolchain, .. })
                if toolchain == &ToolchainId::new("future-cargo-adapter")
        ));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn workspace_root_symlink_aliases_deduplicate_by_physical_path() {
        let tempdir = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tempdir.path()).unwrap();
        let physical = root.join_component("physical");
        std::fs::create_dir_all(physical.as_std_path()).unwrap();
        let alias = root.join_component("alias");
        std::os::unix::fs::symlink(physical.as_std_path(), alias.as_std_path()).unwrap();

        let graph = PackageGraphBuilder::new(&root, PackageJson::default())
            .with_package_discovery(MockDiscovery)
            .with_package_jsons(Some(HashMap::new()))
            .with_contributor(Arc::new(RootObservingContributor {
                id: ToolchainId::new("future-symlink"),
                roots: vec![
                    WorkspaceRoot::new("future-build", physical),
                    WorkspaceRoot::new("future-build", alias),
                ],
            }))
            .build()
            .await
            .unwrap();
        assert_eq!(
            graph
                .repository_knowledge()
                .workspace_roots()
                .filter(|root| root.kind() == "future-build")
                .count(),
            1
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn workspace_root_symlink_escape_is_rejected() {
        let repository = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(repository.path()).unwrap();
        let outside_root = AbsoluteSystemPathBuf::try_from(outside.path()).unwrap();
        let alias = root.join_component("escaped");
        std::os::unix::fs::symlink(outside_root.as_std_path(), alias.as_std_path()).unwrap();
        let unresolved_root = alias.join_component("not-created");

        let result = PackageGraphBuilder::new(&root, PackageJson::default())
            .with_package_discovery(MockDiscovery)
            .with_package_jsons(Some(HashMap::new()))
            .with_contributor(Arc::new(RootObservingContributor {
                id: ToolchainId::new("future-symlink-escape"),
                roots: vec![WorkspaceRoot::new("future-build", unresolved_root.clone())],
            }))
            .build()
            .await;
        assert!(matches!(
            result,
            Err(Error::WorkspaceRootOutsideRepository {
                ref kind,
                ref path,
                ..
            }) if kind == "future-build" && path == &unresolved_root
        ));
    }

    #[test]
    #[cfg(unix)]
    fn test_missing_name_field_warning_message() {
        let package_json_path =
            AbsoluteSystemPathBuf::new("/my-project/packages/app/package.json").unwrap();
        let missing_name_error = Error::PackageJsonMissingName(package_json_path.clone());

        let fake_repo_root = AbsoluteSystemPathBuf::new("/my-project").unwrap();
        let fake_package_manager = crate::package_manager::PackageManager::Npm;
        let extracted_path = extract_file_path_from_error(
            &missing_name_error,
            &fake_package_manager,
            &fake_repo_root,
        );
        assert_eq!(extracted_path, package_json_path);

        let warning_message = format!(
            "An issue occurred while attempting to parse {}. Turborepo will still function, but \
             some features may not be available:\n {:?}",
            package_json_path,
            miette::Report::new(missing_name_error)
        );

        insta::assert_snapshot!("missing_name_field_warning_message", warning_message);
    }

    #[test]
    #[cfg(unix)]
    fn test_package_manager_errors_report_their_source_file() {
        let repo_root = AbsoluteSystemPathBuf::new("/my-project").unwrap();
        let berry = crate::package_manager::PackageManager::Berry;
        let yarnrc_error = Error::PackageManager(crate::package_manager::Error::Yarnrc(
            crate::package_manager::yarnrc::Error::Io(std::io::Error::other("invalid yarnrc")),
        ));
        assert_eq!(
            extract_file_path_from_error(&yarnrc_error, &berry, &repo_root),
            repo_root.join_component(crate::package_manager::yarnrc::YARNRC_FILENAME)
        );

        let pnpm = crate::package_manager::PackageManager::Pnpm9;
        let workspace_lockfile = repo_root.join_components(&["packages", "app", "pnpm-lock.yaml"]);
        let missing_lockfile_error = Error::PackageManager(
            crate::package_manager::Error::LockfileMissing(workspace_lockfile.clone()),
        );
        assert_eq!(
            extract_file_path_from_error(&missing_lockfile_error, &pnpm, &repo_root),
            workspace_lockfile
        );
    }
}
