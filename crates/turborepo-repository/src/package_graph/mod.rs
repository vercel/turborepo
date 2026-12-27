use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    fmt,
    sync::{Arc, Mutex, OnceLock},
};

use itertools::Itertools;
use petgraph::{
    graph::{Edge, NodeIndex},
    visit::EdgeRef,
};
use turbopath::{
    AbsoluteSystemPath, AbsoluteSystemPathBuf, AnchoredSystemPath, AnchoredSystemPathBuf,
};
use turborepo_lockfiles::Lockfile;

use crate::{
    external_resolution::{
        ExternalDeclarations, ExternalPackageIdentity, ExternalResolutionData,
        ExternalResolutionDomainId, ExternalResolutionGeneration, PackageExternalDeclarations,
        PackageResolutionChange, PackageResolutionState, ResolutionFingerprint,
    },
    knowledge::{RelationshipKnowledge, RepositoryKnowledge},
    package_json::PackageJson,
    package_manager::JsPackageManager,
    relationships::RelationshipTarget,
    toolchain::RootDependencyInputs,
};

pub mod builder;
pub mod dep_splitter;
pub mod lockfile_closure;
mod projections;
mod views;

pub use builder::{Error, LazyPackageGraph, LazyPlan, PackageGraphBuilder};
/// External resolution domain for JavaScript package-manager lockfile data.
pub static JAVASCRIPT_RESOLUTION_DOMAIN: ExternalResolutionDomainId =
    ExternalResolutionDomainId::from_static("javascript");

/// Native prune domain for JavaScript workspaces.
pub static PRUNE_DOMAIN: crate::prune_knowledge::PruneDomainId =
    crate::prune_knowledge::PruneDomainId::from_static("javascript");

/// A fatal failure while computing JavaScript external resolution.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct ResolutionError(String);

impl From<String> for ResolutionError {
    fn from(message: String) -> Self {
        Self(message)
    }
}

#[derive(thiserror::Error, Debug)]
pub enum ChangedPackagesError {
    #[error("No lockfile")]
    NoLockfile,
    #[error("External resolution unavailable")]
    ResolutionUnavailable,
    #[error("External resolution failed: {0}")]
    Resolution(String),
    #[error(transparent)]
    Path(#[from] turbopath::PathError),
    #[error("Package manager error: {0}")]
    PackageManager(#[from] crate::package_manager::Error),
    #[error("Yarn config error: {0}")]
    Yarnrc(#[from] crate::package_manager::yarnrc::Error),
    #[error("uv lockfile error: {0}")]
    Uv(#[from] turborepo_lockfiles::UvLockError),
    #[error("Cargo lockfile error: {0}")]
    Cargo(#[from] turborepo_lockfiles::CargoLockError),
    #[error("Lockfile content is not UTF-8")]
    NonUtf8Lockfile,
}

pub use projections::{
    AffectedRelationships, FilteringRelationships, HashRelationships, OrderingRelationships,
    PruneDependencyMode, PruneRelationships, RelationshipProjectionError,
};
pub use turborepo_task_id::{PackageName, ROOT_PKG_NAME};
pub use views::{
    PackageGraphChanges, PackageGraphPrune, PackageGraphRelationships, PackageGraphResolution,
    PackageGraphScopes, PackageGraphTasks,
};

pub use crate::{change_knowledge::ResolutionFile, package_json::DependencyKind};

/// Outcome of reading the JavaScript external resolution (lockfile) domain.
///
/// Distinguishes a resolved listing (which may legitimately be empty when a
/// workspace has no external dependencies) from an unavailable one that
/// carries a machine-readable reason, so consumers such as build tooling can
/// emit metrics describing why a lockfile could not be parsed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JavascriptExternalResolution {
    /// The lockfile was read and resolved; `identities` is the deduplicated,
    /// sorted set of external packages it references (possibly empty).
    Resolved(Vec<ExternalPackageIdentity>),
    /// The lockfile could not be read or parsed. `code` is a stable
    /// classifier (e.g. `lockfile-unavailable`, `closure-unavailable`) and
    /// `message` is a human-readable explanation.
    Unavailable { code: String, message: String },
    /// No JavaScript resolution data exists for this workspace (for example a
    /// single-package workspace, or one with no lockfile at all).
    NotAvailable,
}

#[derive(Debug)]
struct ExternalResolutionKnowledge {
    generation: Option<Arc<ExternalResolutionGeneration>>,
    claims: HashMap<String, ExternalResolutionDomainId>,
}

impl ExternalResolutionKnowledge {
    fn absent() -> Self {
        Self {
            generation: None,
            claims: HashMap::new(),
        }
    }

    fn complete(generation: Arc<ExternalResolutionGeneration>) -> Self {
        let claims = generation
            .domains()
            .iter()
            .flat_map(|domain| {
                domain
                    .members()
                    .iter()
                    .cloned()
                    .map(|member| (member, domain.id().clone()))
            })
            .collect();
        Self {
            generation: Some(generation),
            claims,
        }
    }
}

/// JavaScript-only facts a completed package graph retains: the root manifest,
/// the package manager it resolves with, and that manager's lockfile.
///
/// Core code reads these through [`PackageGraph::javascript`] rather than from
/// separate graph fields, so every JavaScript question has one owner.
#[derive(Debug)]
pub struct JavaScriptFacts {
    root_package_json: Option<PackageJson>,
    package_manager: Option<JsPackageManager>,
    lockfile: Option<Arc<dyn Lockfile>>,
}

impl JavaScriptFacts {
    /// The root `package.json` captured at construction, when the repository
    /// has one.
    pub fn root_package_json(&self) -> Option<&PackageJson> {
        self.root_package_json.as_ref()
    }

    /// The JavaScript package manager resolved at construction, when the
    /// repository has one.
    pub fn package_manager(&self) -> Option<&JsPackageManager> {
        self.package_manager.as_ref()
    }

    /// The JavaScript lockfile read at construction, when it could be read.
    pub fn lockfile(&self) -> Option<&dyn Lockfile> {
        self.lockfile.as_deref()
    }
}

#[derive(Debug)]
pub struct PackageGraph {
    graph: petgraph::Graph<PackageNode, DependencyKind>,
    root_workspace_index: NodeIndex,
    node_lookup: HashMap<PackageNode, petgraph::graph::NodeIndex>,
    javascript: JavaScriptFacts,
    knowledge: Arc<RepositoryKnowledge>,
    /// The exact normalized relationship generation projected into `graph` and
    /// unresolved external declaration maps.
    relationship_knowledge: Arc<RelationshipKnowledge>,
    external_declarations: OnceLock<ExternalDeclarations>,
    relationship_projections: OnceLock<projections::RelationshipProjections>,
    /// The sole owner of external-resolution terminal knowledge across
    /// toolchains. Resolution is complete when the package graph is returned
    /// from construction.
    external_resolution: ExternalResolutionKnowledge,
    /// Unique external identities from the resolution generation, collected
    /// without the reverse dependents index.
    external_package_identities: OnceLock<Vec<ExternalPackageIdentity>>,
    /// Lazy reverse index from exact external identities to internal
    /// dependents.
    external_dep_to_internal_dependents: OnceLock<ExternalDependencyIndex>,
    /// Lazily computed internal dependencies of the root package. They are
    /// implied dependencies of every package, so per-package operations like
    /// `dependencies` and `ancestors` consult them on every call; the set is
    /// invariant once the graph is built.
    root_internal_dependencies: OnceLock<HashSet<PackageNode>>,
    /// Immutable native-task catalog produced during repository construction.
    native_task_knowledge: Arc<crate::native_tasks::NativeTaskKnowledge>,
    /// Immutable task-contract catalog produced during repository construction.
    task_contract_knowledge: Arc<crate::task_contracts::TaskContractKnowledge>,
    /// Immutable change knowledge for watch/affectedness classification.
    change_knowledge: Arc<crate::change_knowledge::ChangeKnowledge>,
    /// Immutable native prune domains from the same discovery generation.
    prune_knowledge: Arc<crate::prune_knowledge::PruneKnowledge>,
    resolution_diffs: Vec<Arc<dyn crate::resolution_diff::ResolutionDiff>>,
    /// Scopes this graph carries as inventory-only metadata, keyed by scope
    /// identity and mapped to the owning, not-yet-loaded toolchain. The set
    /// is fixed at construction: loading a toolchain produces a new graph.
    /// Generic knowledge — no toolchain is named by core.
    unloaded_scopes: BTreeMap<PackageName, crate::toolchain::ToolchainId>,
}

/// The WorkspacePackage.
///
/// It follows the Vercel glossary of terms where "Workspace"
/// is the collection of packages and "Package" is a single package within the
/// workspace. https://vercel.com/docs/vercel-platform/glossary
/// There are other structs in this module that have "Workspace" in the name,
/// but they do NOT follow the glossary, and instead mean "package" when they
/// say Workspace. Some of these are labeled as such.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepositoryDiscoveryScope {
    pub name: PackageName,
    pub toolchain: crate::toolchain::ToolchainId,
    pub manifest_path: AbsoluteSystemPathBuf,
    pub tasks: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepositoryDiscoveryWorkspaceRoot {
    pub toolchain: crate::toolchain::ToolchainId,
    pub kind: String,
    pub path: AbsoluteSystemPathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepositoryDiscoverySnapshot {
    pub scopes: Vec<RepositoryDiscoveryScope>,
    pub workspace_roots: Vec<RepositoryDiscoveryWorkspaceRoot>,
}

#[derive(Debug, Eq, PartialEq, Hash, Clone)]
pub struct WorkspacePackage {
    pub name: PackageName,
    pub path: AnchoredSystemPathBuf,
}

impl WorkspacePackage {
    pub fn root() -> Self {
        Self {
            name: PackageName::Root,
            path: AnchoredSystemPathBuf::default(),
        }
    }
}

#[derive(Debug, Clone, Hash, Eq, PartialEq, Ord, PartialOrd)]
pub enum PackageNode {
    Root,
    Workspace(PackageName),
}

impl PackageNode {
    pub fn as_package_name(&self) -> &PackageName {
        match self {
            PackageNode::Workspace(name) => name,
            PackageNode::Root => &PackageName::Root,
        }
    }
}

/// The role of an identity-bearing scope or structural node in the package
/// graph. In particular, the graph sentinel and the root JavaScript execution
/// scope are separate nodes even though both have historically been called
/// "root".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PackageGraphNodeKind {
    Package,
    Aggregate,
    RootJavaScript,
    GraphSentinel,
}

/// Manifest-independent facts about a package graph node.
///
/// Paths and provenance come from the graph's immutable repository knowledge,
/// The graph sentinel has no directory, native definition, or toolchain
/// provenance.
#[derive(Debug, Clone, Copy)]
pub struct PackageGraphNodeView<'a> {
    kind: PackageGraphNodeKind,
    name_source: Option<&'a turborepo_spanned::Spanned<()>>,
    directory: Option<&'a AnchoredSystemPath>,
    definition_path: Option<&'a AnchoredSystemPath>,
    toolchain: Option<&'a crate::toolchain::ToolchainId>,
    task_contract: Option<&'a crate::task_contracts::ScopeTaskContract>,
}

impl<'a> PackageGraphNodeView<'a> {
    /// Minimal view construction for downstream parity tests.
    #[doc(hidden)]
    pub fn new_for_test(
        kind: PackageGraphNodeKind,
        toolchain: Option<&'a crate::toolchain::ToolchainId>,
        task_contract: Option<&'a crate::task_contracts::ScopeTaskContract>,
    ) -> Self {
        Self {
            kind,
            name_source: None,
            directory: None,
            definition_path: None,
            toolchain,
            task_contract,
        }
    }
}

/// Identity-bearing execution context for a Turbo task namespace.
///
/// Only [`PackageGraph::package_task_context`] can construct this value, so
/// its identity and authoritative directory cannot be assembled from unrelated
/// graph entries. The root Turbo namespace
/// exists at the repository directory even when the repository has no root
/// JavaScript scope (for example, a pure Cargo workspace).
#[derive(Debug, Clone)]
pub struct PackageTaskContext<'a> {
    package: PackageName,
    repository_root: &'a AbsoluteSystemPath,
    directory: &'a AnchoredSystemPath,
    definition_path: Option<&'a AnchoredSystemPath>,
    external_declarations: &'a ExternalDeclarations,
    native_tasks: &'a crate::native_tasks::ScopeNativeTasks,
    task_contract: crate::task_contracts::ScopeTaskContract,
    directory_is_shared: bool,
    shared_physical_directories: Option<&'a Arc<HashSet<std::path::PathBuf>>>,
    kind: PackageTaskContextKind,
    toolchain: Option<&'a crate::toolchain::ToolchainId>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PackageTaskContextKind {
    Root,
    Package,
    Aggregate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskEntrypointPreference {
    Always,
    Never,
    WhenSingleCandidate,
}

impl<'a> PackageTaskContext<'a> {
    #[cfg(any(test, feature = "test-support"))]
    #[rustfmt::skip]
    pub fn new_for_test(package: PackageName, repository_root: &'a AbsoluteSystemPath, directory: &'a AnchoredSystemPath, kind: PackageTaskContextKind, toolchain: Option<&'a crate::toolchain::ToolchainId>) -> Self {
        Self::new_for_test_with_native_tasks(package, repository_root, directory, kind, toolchain, None, None)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn new_for_test_with_native_tasks(
        package: PackageName,
        repository_root: &'a AbsoluteSystemPath,
        directory: &'a AnchoredSystemPath,
        kind: PackageTaskContextKind,
        toolchain: Option<&'a crate::toolchain::ToolchainId>,
        native_tasks: Option<Vec<crate::native_tasks::NativeTask>>,
        task_contract: Option<crate::task_contracts::ScopeTaskContract>,
    ) -> Self {
        static EXTERNAL_DECLARATIONS: OnceLock<ExternalDeclarations> = OnceLock::new();
        static UNKNOWN_NATIVE_TASKS: crate::native_tasks::ScopeNativeTasks =
            crate::native_tasks::ScopeNativeTasks::UnknownScope;
        let external_declarations =
            EXTERNAL_DECLARATIONS.get_or_init(ExternalDeclarations::default);
        let native_tasks = if let Some(tasks) = native_tasks {
            let scope = if tasks.is_empty() {
                crate::native_tasks::ScopeNativeTasks::Empty
            } else {
                crate::native_tasks::ScopeNativeTasks::Available(tasks.into_boxed_slice())
            };
            Box::leak(Box::new(scope)) as &'static _
        } else {
            &UNKNOWN_NATIVE_TASKS
        };
        let task_contract =
            task_contract.unwrap_or_else(crate::task_contracts::ScopeTaskContract::empty);
        Self {
            package,
            repository_root,
            directory,
            definition_path: None,
            external_declarations,
            native_tasks,
            task_contract,
            directory_is_shared: false,
            shared_physical_directories: None,
            kind,
            toolchain,
        }
    }

    pub fn package(&self) -> &PackageName {
        &self.package
    }

    pub fn repository_root(&self) -> &'a AbsoluteSystemPath {
        self.repository_root
    }

    pub fn directory(&self) -> &'a AnchoredSystemPath {
        self.directory
    }

    /// A stable identity to namespace task logs when multiple execution scopes
    /// share this directory. Based on the complete inventory, not task
    /// selection.
    pub fn log_namespace(&self) -> Option<&str> {
        self.directory_is_shared.then(|| self.package.as_str())
    }

    pub fn task_log(&self, task_name: &str) -> turborepo_types::TaskLogSpec {
        turborepo_types::TaskLogSpec::new(
            self.package.as_str(),
            self.directory,
            task_name,
            self.log_namespace(),
        )
    }

    /// Shared execution directories in this inventory. Cache output filtering
    /// uses their physical identities, even when another scope captures them.
    pub fn shared_physical_directories(&self) -> Arc<HashSet<std::path::PathBuf>> {
        self.shared_physical_directories
            .cloned()
            .unwrap_or_default()
    }

    pub fn external_declarations(&self) -> PackageExternalDeclarations<'_> {
        self.external_declarations
            .for_package(self.package.as_str())
    }

    pub fn native_tasks(&self) -> &'a crate::native_tasks::ScopeNativeTasks {
        self.native_tasks
    }

    pub fn task_contract(&self) -> &crate::task_contracts::ScopeTaskContract {
        &self.task_contract
    }

    pub fn kind(&self) -> PackageTaskContextKind {
        self.kind
    }

    pub fn toolchain(&self) -> Option<&'a crate::toolchain::ToolchainId> {
        self.toolchain
    }

    pub fn root_dependency_inputs(&self) -> RootDependencyInputs {
        RootDependencyInputs::for_namespace(
            self.kind == PackageTaskContextKind::Root,
            Some(&self.task_contract),
        )
    }
}

impl<'a> PackageGraphNodeView<'a> {
    pub fn kind(&self) -> PackageGraphNodeKind {
        self.kind
    }

    pub fn name_source(&self) -> Option<&'a turborepo_spanned::Spanned<()>> {
        self.name_source
    }

    pub fn directory(&self) -> Option<&'a AnchoredSystemPath> {
        self.directory
    }

    pub fn definition_path(&self) -> Option<&'a AnchoredSystemPath> {
        self.definition_path
    }

    pub fn toolchain(&self) -> Option<&'a crate::toolchain::ToolchainId> {
        self.toolchain
    }

    pub fn task_contract(&self) -> Option<&'a crate::task_contracts::ScopeTaskContract> {
        self.task_contract
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ExternalDependencyChange {
    pub package: WorkspacePackage,
    /// Dependencies that were added to the package
    pub added: Vec<turborepo_lockfiles::Package>,
    /// Dependencies that were removed from the package
    pub removed: Vec<turborepo_lockfiles::Package>,
}

/// Lazy reverse index from exact external identities to internal dependents.
#[derive(Debug, Default)]
struct ExternalDependencyIndex {
    /// Exact identity -> the nodes that declare it.
    declarations: HashMap<ExternalPackageIdentity, Declarations>,
    /// Dependents computed so far, one entry per identity asked for.
    dependents: Mutex<HashMap<ExternalPackageIdentity, Arc<HashSet<PackageNode>>>>,
    /// The whole graph, shared by every identity whose dependents are all
    /// nodes.
    every_node: OnceLock<Arc<HashSet<PackageNode>>>,
}

impl ExternalDependencyIndex {
    fn cached_dependents(
        &self,
        identity: &ExternalPackageIdentity,
    ) -> Option<Arc<HashSet<PackageNode>>> {
        self.dependents
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(identity)
            .cloned()
    }

    fn cache_dependents(
        &self,
        identity: &ExternalPackageIdentity,
        dependents: Arc<HashSet<PackageNode>>,
    ) {
        self.dependents
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(identity.clone(), dependents);
    }
}

/// The nodes that declare one external identity.
#[derive(Debug, Default)]
struct Declarations {
    /// The root package declares it, so every node that inherits root
    /// dependency inputs depends on it.
    root: bool,
    /// Nodes that declare it directly.
    nodes: HashSet<PackageNode>,
}

impl PackageGraph {
    fn external_declaration_view(&self) -> &ExternalDeclarations {
        self.external_declarations
            .get_or_init(|| ExternalDeclarations::build(&self.relationship_knowledge))
    }

    fn external_declarations_inner<'a>(
        &'a self,
        package: &'a PackageName,
    ) -> PackageExternalDeclarations<'a> {
        self.external_declaration_view()
            .for_package(package.as_str())
    }

    /// Whether a package declared a dependency under this exact manifest key.
    /// This includes internal and unresolved-external relationships and does
    /// not treat an alias target as a declaration under the target's name.
    fn has_dependency_declaration_inner(
        &self,
        package: &PackageName,
        declaration_name: &str,
    ) -> bool {
        self.relationship_knowledge
            .relationships_for_source(package.as_str())
            .iter()
            .any(|relationship| relationship.declaration_name() == declaration_name)
    }

    /// Required peer declarations that remain external after relationship
    /// classification. Declaration keys are preserved for lockfile traversal,
    /// including npm aliases and peers shadowed in other dependency tables.
    fn required_external_peer_declarations_inner(
        &self,
        package: &PackageName,
    ) -> impl Iterator<Item = (&str, &str)> {
        self.relationship_knowledge
            .relationships_for_source(package.as_str())
            .iter()
            .filter_map(|relationship| {
                if relationship.kind()
                    != (crate::relationships::DependencyKind::Peer { optional: false })
                {
                    return None;
                }
                let RelationshipTarget::UnresolvedExternal { specifier, .. } =
                    relationship.target()
                else {
                    return None;
                };
                if self
                    .package_task_context(&PackageName::from(relationship.declaration_name()))
                    .is_some()
                {
                    return None;
                }
                Some((relationship.declaration_name(), specifier.as_str()))
            })
    }

    fn relationship_projections(&self) -> &projections::RelationshipProjections {
        self.relationship_projections.get_or_init(|| {
            projections::RelationshipProjections::build(
                &self.knowledge,
                &self.relationship_knowledge,
            )
        })
    }

    /// Returns direct graph-forming relationships for task ordering.
    ///
    /// The view shares this graph generation's immutable relationship index and
    /// never exposes the structural [`PackageNode::Root`] sentinel.
    fn ordering_relationships_inner(&self) -> &OrderingRelationships {
        self.relationship_projections().ordering()
    }

    /// Returns transitive relationships with root-implied filtering semantics.
    fn filtering_relationships_inner(&self) -> &FilteringRelationships {
        self.relationship_projections().filtering()
    }

    /// Returns reverse input relationships for affectedness propagation.
    fn affected_relationships_inner(&self) -> &AffectedRelationships {
        self.relationship_projections().affected()
    }

    /// Returns full transitive internal dependency inputs for hashing.
    fn hash_relationships_inner(&self) -> &HashRelationships {
        self.relationship_projections().hash()
    }

    /// Returns install-oriented package relationships for pruning.
    ///
    /// Required peers whose declaration names match authoritative workspaces
    /// are included independently of classification and graph declaration
    /// precedence; optional peers are excluded.
    fn prune_relationships_inner(&self) -> &PruneRelationships {
        self.relationship_projections().prune()
    }

    pub fn builder(
        repo_root: &AbsoluteSystemPath,
        root_package_json: PackageJson,
    ) -> PackageGraphBuilder<'_> {
        PackageGraphBuilder::new(repo_root, root_package_json)
    }

    /// Build over a repository that may have no root `package.json` (a pure
    /// Cargo workspace). See [`PackageGraphBuilder::new_optional`].
    pub fn builder_optional(
        repo_root: &AbsoluteSystemPath,
        root_package_json: Option<PackageJson>,
    ) -> PackageGraphBuilder<'_> {
        PackageGraphBuilder::new_optional(repo_root, root_package_json)
    }

    /// Validates that every non-root package has a `name` field in its
    /// package.json.
    ///
    /// Structural invariants (cycles, self-dependencies) are intentionally not
    /// checked here — those are caught at the task graph level by the engine
    /// builder, since package-level cycles don't necessarily produce invalid
    /// task execution orders. A warning is logged when cycles or
    /// self-dependencies are detected so users have visibility into the graph
    /// structure.
    ///
    /// # Errors
    ///
    /// Returns `Error::PackageJsonMissingName` if any non-root package is
    /// missing a `name` field in its package.json.
    #[tracing::instrument(skip(self))]
    fn validate_inner(&self) -> Result<(), Error> {
        for package in self.knowledge.packages() {
            if package.user_facing_name().is_empty() {
                return Err(Error::PackageJsonMissingName(
                    self.repo_root().resolve(package.definition_path()),
                ));
            }
        }
        for aggregate in self.knowledge.aggregate_scopes() {
            if aggregate.user_facing_name().is_empty() {
                return Err(Error::PackageJsonMissingName(
                    self.repo_root().resolve(aggregate.definition_path()),
                ));
            }
        }

        for edge in self.graph.edge_references() {
            if edge.source() == edge.target()
                && let Some(PackageNode::Workspace(PackageName::Other(name))) =
                    self.graph.node_weight(edge.source())
            {
                tracing::warn!("Package \"{name}\" depends on itself");
            }
        }

        if petgraph::algo::is_cyclic_directed(&self.graph) {
            let sccs = petgraph::algo::tarjan_scc(&self.graph);
            let cycle_members: Vec<String> = sccs
                .into_iter()
                .filter(|scc| scc.len() > 1)
                .flat_map(|scc| {
                    scc.into_iter()
                        .filter_map(|idx| match self.graph.node_weight(idx)? {
                            PackageNode::Workspace(PackageName::Other(name)) => {
                                Some(name.to_string())
                            }
                            _ => None,
                        })
                })
                .collect();
            if !cycle_members.is_empty() {
                tracing::warn!(
                    "Circular package dependency detected: {}",
                    cycle_members.join(", ")
                );
            }
        }

        Ok(())
    }

    /// Returns strongly connected components with more than one member,
    /// representing circular dependency chains in the package graph.
    /// Each inner Vec is ordered to trace a representative cycle path
    /// through the SCC, rotated so the lexicographically smallest name
    /// comes first.
    fn find_cycles_inner(&self) -> Vec<Vec<PackageName>> {
        if !petgraph::algo::is_cyclic_directed(&self.graph) {
            return Vec::new();
        }

        let sccs = petgraph::algo::tarjan_scc(&self.graph);
        let mut cycles: Vec<Vec<PackageName>> = sccs
            .into_iter()
            .filter(|scc| scc.len() > 1)
            .filter_map(|scc| {
                let scc_set: HashSet<NodeIndex> = scc.into_iter().collect();
                self.trace_cycle_path(&scc_set)
            })
            .collect();

        // Sort for deterministic output
        cycles.sort();
        cycles
    }

    /// Trace a representative cycle path through an SCC by following edges
    /// deterministically. Starts from the smallest NodeIndex and always
    /// picks the smallest NodeIndex neighbor to ensure consistent results
    /// across runs and platforms.
    fn trace_cycle_path(&self, scc: &HashSet<NodeIndex>) -> Option<Vec<PackageName>> {
        let start = *scc.iter().min()?;
        let mut path: Vec<NodeIndex> = Vec::new();
        let mut visited: HashMap<NodeIndex, usize> = HashMap::new();
        let mut current = start;

        loop {
            if let Some(&cycle_start_idx) = visited.get(&current) {
                let cycle_indices = &path[cycle_start_idx..];
                let mut names: Vec<PackageName> = cycle_indices
                    .iter()
                    .filter_map(|idx| match self.graph.node_weight(*idx)? {
                        PackageNode::Workspace(name) if !matches!(name, PackageName::Root) => {
                            Some(name.clone())
                        }
                        _ => None,
                    })
                    .collect();

                if names.is_empty() {
                    return None;
                }

                // Rotate so the lexicographically smallest name comes first
                if let Some(min_pos) = names
                    .iter()
                    .enumerate()
                    .min_by_key(|(_, name)| (*name).clone())
                    .map(|(i, _)| i)
                {
                    names.rotate_left(min_pos);
                }

                return Some(names);
            }

            visited.insert(current, path.len());
            path.push(current);

            // Pick the smallest NodeIndex neighbor within the SCC for
            // deterministic traversal
            current = self
                .graph
                .neighbors_directed(current, petgraph::Outgoing)
                .filter(|n| scc.contains(n))
                .min()?;
        }
    }

    /// Returns the number of packages in the repo
    /// *including* the root package.
    fn len_inner(&self) -> usize {
        self.package_task_contexts().count()
    }

    fn is_empty_inner(&self) -> bool {
        false
    }

    /// The JavaScript-only facts this graph retained at construction.
    fn javascript_inner(&self) -> &JavaScriptFacts {
        &self.javascript
    }

    /// The resolution-file comparators registered for this graph generation.
    pub fn resolution_diffs(&self) -> &[Arc<dyn crate::resolution_diff::ResolutionDiff>] {
        &self.resolution_diffs
    }

    /// Immutable repository knowledge shared with ecosystem crates that
    /// implement graph-owned behaviours.
    pub fn repository_knowledge(&self) -> &RepositoryKnowledge {
        &self.knowledge
    }

    /// Immutable relationship knowledge shared with ecosystem crates that
    /// implement graph-owned behaviours.
    pub fn relationship_knowledge(&self) -> &RelationshipKnowledge {
        &self.relationship_knowledge
    }

    /// Repository-relative external file inputs (such as Bun patch files)
    /// mapped to the packages whose resolution fingerprints depend on them.
    pub fn external_file_input_packages(
        &self,
    ) -> HashMap<AnchoredSystemPathBuf, Vec<WorkspacePackage>> {
        let Some(generation) = self.resolution_generation() else {
            return HashMap::new();
        };
        let mut owners: HashMap<AnchoredSystemPathBuf, Vec<WorkspacePackage>> = HashMap::new();
        for domain in generation.domains() {
            let ExternalResolutionData::Resolved { packages, .. } = domain.data() else {
                continue;
            };
            for resolution in packages {
                let Some(file_inputs) = resolution.file_inputs() else {
                    continue;
                };
                let name = PackageName::from(resolution.package().to_string());
                let workspace = if name == PackageName::Root {
                    WorkspacePackage::root()
                } else {
                    let Some(context) = self.package_task_context(&name) else {
                        continue;
                    };
                    WorkspacePackage {
                        name,
                        path: context.directory().to_owned(),
                    }
                };
                for path in file_inputs.keys() {
                    owners
                        .entry(path.to_anchored_system_path_buf())
                        .or_default()
                        .push(workspace.clone());
                }
            }
        }
        for packages in owners.values_mut() {
            packages.sort_by(|left, right| left.name.cmp(&right.name));
            packages.dedup();
        }
        owners
    }

    /// Turns compared package resolutions into graph packages: core resolves
    /// each package identity to its directory, so a comparison needs no other
    /// graph knowledge.
    pub fn external_dependency_changes(
        &self,
        changes: Vec<PackageResolutionChange>,
    ) -> Result<Vec<ExternalDependencyChange>, ChangedPackagesError> {
        let to_lockfile_package = |identity: ExternalPackageIdentity| {
            turborepo_lockfiles::Package::new(identity.key(), identity.version())
        };
        changes
            .into_iter()
            .map(|change| {
                let name = PackageName::from(change.package);
                let context = self
                    .package_task_context(&name)
                    .ok_or(ChangedPackagesError::ResolutionUnavailable)?;
                Ok(ExternalDependencyChange {
                    package: WorkspacePackage {
                        name,
                        path: context.directory().to_owned(),
                    },
                    added: change.added.into_iter().map(to_lockfile_package).collect(),
                    removed: change
                        .removed
                        .into_iter()
                        .map(to_lockfile_package)
                        .collect(),
                })
            })
            .collect()
    }

    /// Immutable, parser-neutral discovery facts suitable for sharing with
    /// repository consumers such as the daemon.
    fn repository_discovery_snapshot_inner(&self) -> RepositoryDiscoverySnapshot {
        let scopes = self
            .package_task_contexts()
            .filter_map(|context| {
                Some(RepositoryDiscoveryScope {
                    name: context.package().clone(),
                    toolchain: context.toolchain()?.clone(),
                    manifest_path: self.repo_root().resolve(context.definition_path?),
                    tasks: context
                        .native_tasks()
                        .tasks()
                        .iter()
                        .filter(|task| task.authored() || task.registered())
                        .map(|task| task.name().to_string())
                        .collect(),
                })
            })
            .collect();
        let workspace_roots = self
            .knowledge
            .workspace_roots()
            .map(|root| RepositoryDiscoveryWorkspaceRoot {
                toolchain: root.toolchain().clone(),
                kind: root.kind().to_string(),
                path: self.repo_root().resolve(root.path()),
            })
            .collect();

        RepositoryDiscoverySnapshot {
            scopes,
            workspace_roots,
        }
    }

    /// Root `engines` captured into task-contract knowledge at construction.
    fn root_engines_inner(&self) -> &std::collections::BTreeMap<String, String> {
        self.task_contract_knowledge.root_engines()
    }

    fn task_io_env_vars_by_domain_inner(
        &self,
    ) -> std::collections::BTreeMap<crate::task_contracts::TaskEnvironmentDomain, Vec<&'static str>>
    {
        self.task_contract_knowledge.env_vars_by_domain()
    }

    fn task_entrypoint_exclusions_inner(
        &self,
        task: &str,
        candidates: &[PackageName],
        exclusion_candidates: &[PackageName],
        preference: TaskEntrypointPreference,
    ) -> Vec<PackageName> {
        let mut classified = BTreeMap::<_, Vec<_>>::new();
        for candidate in candidates {
            let Some(context) = self.package_task_context(candidate) else {
                continue;
            };
            let contract = context.task_contract();
            let Some(domain) = contract.task_entrypoint_domain() else {
                continue;
            };
            let Some(entrypoint) = context.native_tasks().get(task).map_or_else(
                || contract.task_entrypoint(task),
                |task| task.contract().entrypoint(),
            ) else {
                continue;
            };
            classified
                .entry(domain.clone())
                .or_default()
                .push((candidate.clone(), entrypoint));
        }
        let active_domains: BTreeSet<_> = classified.keys().cloned().collect();
        let selected: HashSet<_> = classified
            .into_values()
            .flat_map(|classified| {
                let prefer = match preference {
                    TaskEntrypointPreference::Always => true,
                    TaskEntrypointPreference::Never => false,
                    TaskEntrypointPreference::WhenSingleCandidate => classified.len() == 1,
                };
                let has_preferred = classified.iter().any(|(_, entrypoint)| {
                    matches!(
                        entrypoint,
                        crate::task_contracts::TaskEntrypoint::Preferred
                            | crate::task_contracts::TaskEntrypoint::PreferredOnly
                    )
                });
                classified
                    .into_iter()
                    .filter_map(move |(name, entrypoint)| {
                        let selected = if prefer && has_preferred {
                            matches!(
                                entrypoint,
                                crate::task_contracts::TaskEntrypoint::Preferred
                                    | crate::task_contracts::TaskEntrypoint::PreferredOnly
                            )
                        } else {
                            !matches!(
                                entrypoint,
                                crate::task_contracts::TaskEntrypoint::Excluded
                                    | crate::task_contracts::TaskEntrypoint::PreferredOnly
                            )
                        };
                        selected.then_some(name)
                    })
            })
            .collect();

        exclusion_candidates
            .iter()
            .filter(|candidate| !selected.contains(*candidate))
            .filter(|candidate| {
                let Some(context) = self.package_task_context(candidate) else {
                    return false;
                };
                let contract = context.task_contract();
                let classified = context.native_tasks().get(task).map_or_else(
                    || contract.task_entrypoint(task),
                    |task| task.contract().entrypoint(),
                );
                contract
                    .task_entrypoint_domain()
                    .is_some_and(|domain| active_domains.contains(domain))
                    && classified.is_some()
            })
            .cloned()
            .collect()
    }

    /// Foundational change knowledge for watch classification.
    fn change_knowledge_inner(&self) -> &crate::change_knowledge::ChangeKnowledge {
        &self.change_knowledge
    }

    /// Every repository-root-relative resolution file known to this graph,
    /// paired with the external-resolution domain that owns it.
    fn resolution_files_inner(&self) -> &[ResolutionFile] {
        self.change_knowledge.resolution_files()
    }

    /// The resolution file this graph knows at `path`, paired with its owning
    /// external-resolution domain.
    fn resolution_file(&self, path: &AnchoredSystemPath) -> Option<&ResolutionFile> {
        self.resolution_files()
            .iter()
            .find(|file| file.path() == path)
    }

    /// The comparison adapter registered for `file`, matched by both the
    /// file's owning domain and its resolution path.
    fn resolution_diff_for(
        &self,
        file: &ResolutionFile,
    ) -> Option<&Arc<dyn crate::resolution_diff::ResolutionDiff>> {
        self.resolution_diffs.iter().find(|diff| {
            diff.domain() == file.domain()
                && diff.resolution_file() == file.path().to_unix().as_str()
        })
    }

    /// Whether this graph has a comparison adapter that diffs `file` when it
    /// changes, matched by the file's owning domain and path.
    pub(crate) fn compares_resolution_file(&self, file: &ResolutionFile) -> bool {
        self.resolution_diff_for(file).is_some()
    }

    /// Watch classification facts retained by this graph generation.
    fn active_watch_spec_inner(&self) -> crate::toolchain::WatchSpec {
        self.change_knowledge.to_watch_spec()
    }

    fn prune_domains_inner(&self) -> impl Iterator<Item = &crate::prune_knowledge::PruneDomainId> {
        self.prune_knowledge.domains()
    }

    fn prune_plan_inner(
        &self,
        domain: &crate::prune_knowledge::PruneDomainId,
        kept_packages: &[String],
        options: &crate::prune_knowledge::PruneOptions,
    ) -> Result<Option<crate::prune_knowledge::PrunePlan>, crate::prune_knowledge::Error> {
        self.prune_knowledge.plan(domain, kept_packages, options)
    }

    fn finalize_prune_inner(
        &self,
        domain: &crate::prune_knowledge::PruneDomainId,
        pruned_root: &AbsoluteSystemPath,
    ) -> Vec<String> {
        self.prune_knowledge.finalize(domain, pruned_root)
    }

    fn repo_root_inner(&self) -> &AbsoluteSystemPath {
        self.knowledge.repository_root()
    }

    /// Whether a root `package.json` contributed a JavaScript execution scope.
    fn has_root_javascript_scope_inner(&self) -> bool {
        self.knowledge.root_javascript_scope().is_some()
    }

    /// The root JavaScript scope's user-facing package name. The outer option
    /// distinguishes no JavaScript scope (pure Cargo) from an unnamed root
    /// JavaScript scope.
    fn root_javascript_scope_name_inner(&self) -> Option<Option<&str>> {
        self.knowledge
            .root_javascript_scope()
            .map(|scope| scope.user_facing_name())
    }

    /// Looks up manifest-independent facts for an identity-bearing scope or
    /// the structural graph sentinel. In a pure Cargo repository,
    /// `Workspace(Root)` has no corresponding scope and therefore returns
    /// `None`; `Root` still returns the graph sentinel view.
    fn node_view_inner(&self, node: &PackageNode) -> Option<PackageGraphNodeView<'_>> {
        match node {
            PackageNode::Root => Some(PackageGraphNodeView {
                kind: PackageGraphNodeKind::GraphSentinel,
                name_source: None,
                directory: None,
                definition_path: None,
                toolchain: None,
                task_contract: None,
            }),
            PackageNode::Workspace(package) => self.package_view(package),
        }
    }

    /// Looks up manifest-independent facts for a package
    /// identity. Unlike [`Self::package_dir`], this returns `None` for the
    /// synthetic root workspace when no root JavaScript scope exists.
    fn package_view_inner(&self, package: &PackageName) -> Option<PackageGraphNodeView<'_>> {
        match package {
            PackageName::Root => {
                let scope = self.knowledge.root_javascript_scope()?;
                Some(PackageGraphNodeView {
                    kind: PackageGraphNodeKind::RootJavaScript,
                    name_source: None,
                    directory: Some(self.knowledge.repository_directory()),
                    definition_path: Some(scope.definition_path()),
                    toolchain: Some(scope.toolchain()),
                    task_contract: Some(scope.task_contract()),
                })
            }
            PackageName::Other(name) => {
                let scope = self.knowledge.scope(name)?;
                let kind = match scope.kind() {
                    crate::knowledge::ScopeKind::Package => PackageGraphNodeKind::Package,
                    crate::knowledge::ScopeKind::Aggregate => PackageGraphNodeKind::Aggregate,
                };
                Some(PackageGraphNodeView {
                    kind,
                    name_source: scope.name_source(),
                    directory: Some(scope.directory()),
                    definition_path: Some(scope.definition_path()),
                    toolchain: Some(scope.toolchain()),
                    task_contract: Some(scope.task_contract()),
                })
            }
        }
    }

    /// Resolves the complete context for tasks in `package`.
    ///
    /// Non-root identities must exist in repository knowledge. The root
    /// identity denotes Turbo's root task namespace and is always anchored at
    /// the repository directory.
    fn package_task_context_inner(&self, package: &PackageName) -> Option<PackageTaskContext<'_>> {
        let (package, directory, definition_path, kind, toolchain) = match package {
            PackageName::Root => {
                let scope = self.knowledge.root_javascript_scope();
                (
                    PackageName::Root,
                    self.knowledge.repository_directory(),
                    scope.map(|scope| scope.definition_path()),
                    PackageTaskContextKind::Root,
                    scope.map(|scope| scope.toolchain()),
                )
            }
            PackageName::Other(name) => {
                let scope = self.knowledge.scope(name)?;
                let kind = match scope.kind() {
                    crate::knowledge::ScopeKind::Package => PackageTaskContextKind::Package,
                    crate::knowledge::ScopeKind::Aggregate => PackageTaskContextKind::Aggregate,
                };
                (
                    PackageName::Other(scope.identity().to_owned()),
                    scope.directory(),
                    Some(scope.definition_path()),
                    kind,
                    Some(scope.toolchain()),
                )
            }
        };
        let native_tasks = self.native_task_knowledge.for_scope(package.as_str());
        let task_contract = self.task_contract_knowledge.for_scope(package.as_str());

        Some(PackageTaskContext {
            package,
            repository_root: self.knowledge.repository_root(),
            directory,
            definition_path,
            external_declarations: self.external_declaration_view(),
            native_tasks,
            task_contract,
            directory_is_shared: self.knowledge.is_directory_shared(directory),
            shared_physical_directories: Some(self.knowledge.shared_physical_directories()),
            kind,
            toolchain,
        })
    }

    /// Iterates every authoritative Turbo task namespace.
    ///
    /// The root namespace is always first and present exactly once, including
    /// in repositories without a root JavaScript scope. All other identities
    /// follow authoritative repository observation order.
    fn package_task_contexts_inner(&self) -> impl Iterator<Item = PackageTaskContext<'_>> + '_ {
        std::iter::once(PackageName::Root)
            .chain(
                self.knowledge
                    .scopes()
                    .map(|scope| PackageName::Other(scope.identity().to_owned())),
            )
            .map(|package| match self.package_task_context(&package) {
                Some(context) => context,
                None => unreachable!("authoritative package name must resolve to a task context"),
            })
    }

    /// Iterates the structural graph sentinel followed by every authoritative
    /// execution scope. The root JavaScript scope is omitted when no root
    /// `package.json` exists.
    fn node_views_inner(
        &self,
    ) -> impl Iterator<Item = (PackageNode, PackageGraphNodeView<'_>)> + '_ {
        std::iter::once((PackageNode::Root, self.node_view(&PackageNode::Root)))
            .chain(std::iter::once((
                PackageNode::Workspace(PackageName::Root),
                self.node_view(&PackageNode::Workspace(PackageName::Root)),
            )))
            .chain(self.knowledge.scopes().map(|scope| {
                let node = PackageNode::Workspace(PackageName::Other(scope.identity().to_string()));
                let view = PackageGraphNodeView {
                    kind: match scope.kind() {
                        crate::knowledge::ScopeKind::Package => PackageGraphNodeKind::Package,
                        crate::knowledge::ScopeKind::Aggregate => PackageGraphNodeKind::Aggregate,
                    },
                    name_source: scope.name_source(),
                    directory: Some(scope.directory()),
                    definition_path: Some(scope.definition_path()),
                    toolchain: Some(scope.toolchain()),
                    task_contract: Some(scope.task_contract()),
                };
                (node, Some(view))
            }))
            .filter_map(|(node, view)| view.map(|view| (node, view)))
    }

    /// User-facing identities of real packages, excluding root and aggregate
    /// execution scopes.
    fn real_package_names_inner(&self) -> impl Iterator<Item = &str> {
        self.knowledge.packages().map(|scope| scope.identity())
    }

    /// User-facing identities of non-package aggregate execution scopes.
    fn aggregate_scope_names_inner(&self) -> impl Iterator<Item = &str> {
        self.knowledge
            .aggregate_scopes()
            .map(|scope| scope.identity())
    }

    /// Iterates authoritative execution-scope identities and their directories.
    /// The structural graph sentinel is excluded, while aggregate scopes are
    /// included and the root JavaScript scope is present only when it exists.
    fn package_scope_directories_inner(
        &self,
    ) -> impl Iterator<Item = (PackageName, &AnchoredSystemPath)> + '_ {
        self.node_views().filter_map(|(node, view)| match node {
            PackageNode::Root => None,
            PackageNode::Workspace(package) => {
                view.directory().map(|directory| (package, directory))
            }
        })
    }

    /// Resolve the legacy single-package execution optimization from both the
    /// requested mode and authoritative execution scopes. Native package and
    /// aggregate scopes veto it; a root-only empty workspace does not enable it
    /// unless it was requested. Run and watch loaders must use the same
    /// decision.
    fn resolved_single_package_inner(&self, requested: bool) -> bool {
        let mut scopes = self.package_scope_directories();
        requested
            && matches!(scopes.next(), Some((PackageName::Root, _)))
            && scopes.next().is_none()
    }

    /// Native definition path for a package or execution scope. A pure Cargo
    /// repository's compatibility root node has no native definition.
    fn package_definition_path_inner(&self, package: &PackageName) -> Option<&AnchoredSystemPath> {
        self.package_view(package)?.definition_path()
    }

    /// Ecosystem provenance for a package or execution scope.
    fn package_toolchain_inner(
        &self,
        package: &PackageName,
    ) -> Option<&crate::toolchain::ToolchainId> {
        self.package_view(package)?.toolchain()
    }

    /// Both public spellings of one concrete graph node. The root namespace
    /// is always addressed as `//`, never via a toolchain selector.
    fn package_selectors_inner<'a>(
        &'a self,
        package: &'a PackageName,
    ) -> Option<(&'a str, String)> {
        let identity = package.as_str();
        let owner = self.knowledge.scope(identity)?.toolchain();
        let name = self.knowledge.manifest_name(identity);
        Some((name, format!("{owner}:{name}")))
    }

    /// Resolve an exact user selector to concrete graph identities. A bare
    /// name includes every toolchain; a qualified name always selects one.
    fn resolve_package_selector_inner(&self, selector: &str) -> Vec<PackageName> {
        if selector == ROOT_PKG_NAME {
            return vec![PackageName::Root];
        }
        let mut matches = Vec::new();
        if let Some(ids) = self.knowledge.qualified_scopes.get(selector) {
            matches.extend(ids.iter().cloned().map(PackageName::Other));
        }
        if self.knowledge.scope(selector).is_some() {
            matches.push(PackageName::from(selector));
        } else if let Some((owner, name)) = selector.split_once(':')
            && let Some(scope) = self.knowledge.scope(name)
            && scope.toolchain().as_str() == owner
            && self.knowledge.manifest_name(name) == name
        {
            matches.push(PackageName::from(name));
        }
        matches.sort_unstable();
        matches
    }

    /// The owning, not-yet-loaded toolchain for a scope that this graph
    /// carries as inventory-only metadata.
    ///
    /// Inventory scopes are graph nodes with exact identity, directory, and
    /// provenance — addressable for package-level queries — but they carry no
    /// task catalogue, edges, or contracts. `None` means the scope is either
    /// not an inventory scope or not a scope at all; consult
    /// [`PackageGraph::package_view`] to distinguish. Consumers that need an
    /// inventory scope's task metadata must load its owner first.
    fn unloaded_scope_owner_inner(
        &self,
        package: &PackageName,
    ) -> Option<&crate::toolchain::ToolchainId> {
        self.unloaded_scopes.get(package)
    }

    /// Every toolchain that still owns at least one inventory-only scope in
    /// this graph. Generic provenance — no toolchain is named here.
    fn unloaded_owners_inner(&self) -> BTreeSet<crate::toolchain::ToolchainId> {
        self.unloaded_scopes.values().cloned().collect()
    }

    /// Whether this graph carries any inventory-only scope. A graph with no
    /// unloaded scopes is a complete snapshot that any consumer can reuse;
    /// a graph with some must re-inventory (or load) before finalizing
    /// selections that could consult them.
    fn has_unloaded_scopes_inner(&self) -> bool {
        !self.unloaded_scopes.is_empty()
    }

    /// Whether this identity represents a real package rather than an
    /// execution-only scope.
    fn is_real_package_inner(&self, package: &PackageName) -> bool {
        self.package_view(package)
            .is_some_and(|view| view.kind() == PackageGraphNodeKind::Package)
    }

    /// Whether this identity represents a non-package aggregate scope.
    fn is_aggregate_scope_inner(&self, package: &PackageName) -> bool {
        self.package_view(package)
            .is_some_and(|view| view.kind() == PackageGraphNodeKind::Aggregate)
    }

    /// The changes a changed resolution file makes to the packages whose
    /// external resolution it defines.
    ///
    /// The comparison belongs to the domain that owns `path` in
    /// [`PackageGraph::resolution_files`]. A domain with no comparison for the
    /// file cannot attribute the change, so every package the domain owns is
    /// selected as a written rule; a path no domain owns is not a resolution
    /// change.
    fn changed_packages_from_lockfile_contents_inner(
        &self,
        path: &AnchoredSystemPath,
        previous_contents: &[u8],
    ) -> Result<Vec<ExternalDependencyChange>, ChangedPackagesError> {
        let Some(file) = self.resolution_file(path) else {
            return Err(ChangedPackagesError::NoLockfile);
        };
        let Some(diff) = self.resolution_diff_for(file) else {
            return self.resolution_domain_changes(file.domain());
        };

        let changes = {
            let resolution = &self.external_resolution;
            let domain = resolution
                .generation
                .as_deref()
                .and_then(|generation| generation.domain(diff.domain()));
            let aggregates = domain
                .map(|domain| {
                    domain
                        .members()
                        .iter()
                        .filter(|member| {
                            self.is_aggregate_scope(&PackageName::from(member.as_str()))
                        })
                        .cloned()
                        .collect::<Vec<String>>()
                })
                .unwrap_or_default();
            let context = crate::resolution_diff::ResolutionDiffContext::new(
                self.repo_root(),
                domain,
                &aggregates,
            );
            diff.changed_packages(&context, previous_contents)?
        };

        self.external_dependency_changes(changes)
    }

    /// Every package owned by a resolution domain whose comparison is absent.
    ///
    /// Without a comparison the domain cannot narrow a changed resolution file
    /// to particular members, so the written rule selects all of them. If the
    /// graph carries no membership for the domain, selection stays
    /// undetermined rather than guessing another domain.
    fn resolution_domain_changes(
        &self,
        domain: &ExternalResolutionDomainId,
    ) -> Result<Vec<ExternalDependencyChange>, ChangedPackagesError> {
        let members = {
            let resolution = &self.external_resolution;
            resolution
                .generation
                .as_deref()
                .and_then(|generation| generation.domain(domain))
                .map(|domain| domain.members().to_vec())
                .ok_or(ChangedPackagesError::ResolutionUnavailable)?
        };
        self.external_dependency_changes(
            members
                .into_iter()
                .map(
                    |package| crate::external_resolution::PackageResolutionChange {
                        package,
                        added: Vec::new(),
                        removed: Vec::new(),
                    },
                )
                .collect(),
        )
    }

    fn package_resolution_states_inner(&self) -> HashMap<String, PackageResolutionState> {
        let resolution = &self.external_resolution;
        // One conservative fingerprint per unresolved domain, computed once
        // per call: consumer-scoping comes from routing it through each
        // member's task hash, so only tasks that (transitively) consume a
        // member invalidate on these files.
        let mut fallbacks = HashMap::<ExternalResolutionDomainId, ResolutionFingerprint>::new();
        self.package_task_contexts()
            .map(|context| {
                let state = match resolution.claims.get(context.package().as_str()) {
                    None => PackageResolutionState::NotApplicable,
                    Some(domain_id) => resolution
                        .generation
                        .as_deref()
                        .and_then(|generation| generation.domain(domain_id))
                        .map_or(PackageResolutionState::Missing, |domain| {
                            match domain.data() {
                                ExternalResolutionData::Resolved { completeness, .. } => domain
                                    .data()
                                    .package_resolution(context.package().as_str())
                                    .and_then(|package| package.fingerprint())
                                    .map_or(PackageResolutionState::Missing, |fingerprint| {
                                        // Contributor-supplied partial resolution
                                        // combines the member's partial exact
                                        // fingerprint with the domain's fallback
                                        // file fingerprint, so consumers see
                                        // lock/source changes the partial listing
                                        // does not capture — without perturbing
                                        // the repo-wide hash. Cache eligibility
                                        // is unchanged: partial stays ineligible.
                                        let fingerprint = if matches!(
                                            completeness,
                                            crate::external_resolution::ResolutionCompleteness::Partial(_)
                                        ) && domain.is_contributor_supplied()
                                            && let Some(fallback) = self
                                                .domain_fallback_fingerprint(
                                                    domain,
                                                    &mut fallbacks,
                                                ) {
                                            combine_resolution_fingerprints(
                                                fingerprint,
                                                &fallback,
                                            )
                                        } else {
                                            fingerprint.clone()
                                        };
                                        PackageResolutionState::Resolved {
                                            completeness: completeness.clone(),
                                            fingerprint,
                                        }
                                    }),
                                ExternalResolutionData::Unavailable(reason) => {
                                    // Contributor-supplied domains route their
                                    // conservative fallback per-consumer: the
                                    // domain's availability must not be able
                                    // to move co-selected task hashes, so the
                                    // member carries a fingerprint instead of
                                    // contributing to the repo-wide hash. The
                                    // core lockfile domain keeps the historical
                                    // stable empty fingerprint and global
                                    // fallback.
                                    let fallback = if domain.is_contributor_supplied() {
                                        self.domain_fallback_fingerprint(domain, &mut fallbacks)
                                    } else {
                                        None
                                    };
                                    PackageResolutionState::Unavailable {
                                        reason: reason.clone(),
                                        fallback,
                                    }
                                }
                            }
                        }),
                };
                (context.package().as_str().to_string(), state)
            })
            .collect()
    }

    /// The conservative fingerprint for a domain whose exact package-level
    /// resolution is unavailable or partial: a deterministic hash of the
    /// domain's declared fallback inputs, anchored at the domain root.
    ///
    /// Each input contributes its anchored path, a presence marker, and a
    /// content hash, so a file appearing, disappearing, or changing content
    /// changes the fingerprint. `None` when the domain declares no fallback
    /// inputs.
    fn domain_fallback_fingerprint(
        &self,
        domain: &crate::external_resolution::ExternalResolutionDomain,
        cache: &mut HashMap<ExternalResolutionDomainId, ResolutionFingerprint>,
    ) -> Option<ResolutionFingerprint> {
        // `xxhash-rust` 0.8 exposes only the one-shot `xxh64` function, so the
        // per-input digests are folded into one small combined buffer.
        use xxhash_rust::xxh64::xxh64;

        if domain.fallback_inputs().is_empty() {
            return None;
        }
        if let Some(fingerprint) = cache.get(domain.id()) {
            return Some(fingerprint.clone());
        }
        let domain_root = self.repo_root().resolve(domain.root());
        let mut combined = Vec::new();
        for input in domain.fallback_inputs() {
            combined.extend_from_slice(input.as_str().as_bytes());
            combined.push(0);
            match std::fs::read(domain_root.resolve(input)) {
                Ok(contents) => {
                    combined.push(1);
                    combined.extend_from_slice(&xxh64(&contents, 0).to_be_bytes());
                }
                // Absence is state: a file appearing changes the fingerprint.
                Err(_) => combined.push(2),
            }
        }
        let fingerprint = ResolutionFingerprint::new(format!("{:016x}", xxh64(&combined, 0)));
        cache.insert(domain.id().clone(), fingerprint.clone());
        Some(fingerprint)
    }

    /// The external resolution generation this graph was built with, when any
    /// domain could be resolved.
    pub fn external_resolution_generation(&self) -> Option<Arc<ExternalResolutionGeneration>> {
        self.external_resolution.generation.clone()
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn remove_external_resolution_for_test(&mut self) {
        self.external_resolution.generation = None;
    }

    fn package_dir_inner(&self, package: &PackageName) -> Option<&AnchoredSystemPath> {
        match package {
            // Compatibility: the synthetic root workspace has historically
            // had the repository directory even when no JavaScript scope
            // exists. `node_view` is the API that distinguishes those cases.
            PackageName::Root => Some(self.knowledge.repository_directory()),
            PackageName::Other(_) => self.package_view(package)?.directory(),
        }
    }

    fn package_dir_for_node(&self, node: &PackageNode) -> Option<&AnchoredSystemPath> {
        match node {
            PackageNode::Workspace(package) => self.package_dir(package),
            PackageNode::Root => None,
        }
    }

    #[doc(hidden)]
    pub fn get_package_by_index(&self, index: NodeIndex) -> Option<&PackageNode> {
        self.graph.node_weight(index)
    }

    #[doc(hidden)]
    pub fn node_indices(&self) -> impl Iterator<Item = NodeIndex> {
        self.graph.node_indices()
    }

    #[doc(hidden)]
    pub fn edges(&self) -> &[Edge<DependencyKind>] {
        self.graph.raw_edges()
    }

    /// Returns the dependency kind for a directed edge between two workspace
    /// packages, if one exists.
    #[doc(hidden)]
    pub fn dependency_kind(&self, from: &PackageNode, to: &PackageNode) -> Option<DependencyKind> {
        let from_index = self.node_lookup.get(from)?;
        let to_index = self.node_lookup.get(to)?;
        self.graph
            .edges_connecting(*from_index, *to_index)
            .next()
            .map(|edge| *edge.weight())
    }

    /// Gets all the nodes that directly depend on this one, that is to say
    /// have a edge to `package`.
    ///
    /// Example:
    ///
    /// a -> b -> c
    ///
    /// immediate_dependencies(a) -> {b}
    pub fn immediate_dependencies(&self, package: &PackageNode) -> Option<HashSet<&PackageNode>> {
        Some(self.immediate_dependencies_iter(package)?.collect())
    }

    /// [`PackageGraph::immediate_dependencies`] without materializing a
    /// set. Hot paths that only iterate the dependencies (engine graph
    /// construction queries this once per task) skip hashing every
    /// package name into a `HashSet`.
    #[expect(clippy::expect_used, reason = "neighbor indexes refer to graph nodes")]
    #[doc(hidden)]
    pub fn immediate_dependencies_iter(
        &self,
        package: &PackageNode,
    ) -> Option<impl Iterator<Item = &PackageNode> + Clone + '_> {
        let index = self.node_lookup.get(package)?;
        Some(
            self.graph
                .neighbors_directed(*index, petgraph::Outgoing)
                .map(|index| {
                    self.graph
                        .node_weight(index)
                        .expect("node index from neighbors should be present")
                }),
        )
    }

    /// Gets all the nodes that directly depend on this one, that is to say
    /// have a edge to `package`.
    ///
    /// Example:
    ///
    /// a -> b -> c
    ///
    /// immediate_ancestors(c) -> {b}
    #[expect(clippy::expect_used, reason = "neighbor indexes refer to graph nodes")]
    #[doc(hidden)]
    pub fn immediate_ancestors(&self, package: &PackageNode) -> Option<HashSet<&PackageNode>> {
        let index = self.node_lookup.get(package)?;
        Some(
            self.graph
                .neighbors_directed(*index, petgraph::Incoming)
                .map(|index| {
                    self.graph
                        .node_weight(index)
                        .expect("node index from neighbors should be present")
                })
                .collect(),
        )
    }

    /// For a given package in the repo, returns the set of packages
    /// that this one depends on, excluding those that are unresolved.
    ///
    /// Example:
    ///
    /// a -> b -> c (external)
    ///
    /// dependencies(a) = {b, c}
    ///
    /// If the package graph contains cycles, the returned set will include
    /// all members of any cycle reachable from `node`.
    fn dependencies_inner<'a>(&'a self, node: &PackageNode) -> HashSet<&'a PackageNode> {
        let mut dependencies = turborepo_graph_utils::transitive_closure(
            &self.graph,
            self.node_lookup.get(node).cloned(),
            petgraph::Direction::Outgoing,
        );
        if self.node_root_dependency_inputs(node) == RootDependencyInputs::Inherited {
            dependencies.extend(self.root_internal_dependencies());
        }
        dependencies.remove(node);
        dependencies
    }

    /// For a given package in the repo, returns the set of packages
    /// that depend on this one, excluding those that are unresolved.
    ///
    /// Example:
    ///
    /// a -> b -> c (external)
    ///
    /// ancestors(c) = {a, b}
    ///
    /// If the package graph contains cycles, the returned set will include
    /// all members of any cycle reachable from `node`.
    fn ancestors_inner(&self, node: &PackageNode) -> HashSet<&PackageNode> {
        let mut dependents = if self.root_internal_dependencies().contains(node) {
            return self.inheriting_nodes_and_dependents(&self.inheriting_node_indices(), [node]);
        } else {
            turborepo_graph_utils::transitive_closure(
                &self.graph,
                self.node_lookup.get(node).cloned(),
                petgraph::Direction::Incoming,
            )
        };
        dependents.remove(node);
        dependents
    }

    fn root_internal_package_dependencies_inner(&self) -> HashSet<WorkspacePackage> {
        let dependencies = self.root_internal_dependencies();
        dependencies
            .iter()
            .filter_map(|node| match node {
                PackageNode::Workspace(package) => {
                    let path = self.package_dir_for_node(node)?;
                    Some(WorkspacePackage {
                        name: package.clone(),
                        path: path.to_owned(),
                    })
                }
                PackageNode::Root => None,
            })
            .collect()
    }

    /// Whether `package` inherits the root JavaScript package's dependency
    /// closure. Unknown names inherit.
    fn root_dependency_inputs_inner(&self, package: &PackageName) -> RootDependencyInputs {
        self.package_task_context(package)
            .map_or(RootDependencyInputs::Inherited, |context| {
                context.root_dependency_inputs()
            })
    }

    fn node_root_dependency_inputs(&self, node: &PackageNode) -> RootDependencyInputs {
        match node {
            PackageNode::Root => RootDependencyInputs::Inherited,
            PackageNode::Workspace(package) => self.root_dependency_inputs(package),
        }
    }

    /// Every task namespace that inherits root dependency inputs, root first.
    fn packages_with_root_dependency_inputs_inner(&self) -> impl Iterator<Item = PackageName> + '_ {
        self.package_task_contexts()
            .filter(|context| context.root_dependency_inputs() == RootDependencyInputs::Inherited)
            .map(|context| context.package().clone())
    }

    fn every_package_inherits_root_dependencies_inner(&self) -> bool {
        self.package_task_contexts()
            .all(|context| context.root_dependency_inputs() == RootDependencyInputs::Inherited)
    }

    /// Marks every inheriting namespace changed by `root_internal_dep`,
    /// replacing any existing reason.
    fn mark_root_dependency_change_inner(
        &self,
        changed: &mut HashMap<WorkspacePackage, crate::change_mapper::PackageInclusionReason>,
        root_internal_dep: &PackageName,
    ) {
        for context in self.package_task_contexts() {
            if context.root_dependency_inputs() == RootDependencyInputs::Inherited {
                changed.insert(
                    WorkspacePackage {
                        name: context.package().clone(),
                        path: context.directory().to_owned(),
                    },
                    crate::change_mapper::PackageInclusionReason::RootInternalDepChanged {
                        root_internal_dep: root_internal_dep.clone(),
                    },
                );
            }
        }
    }

    fn inheriting_node_indices(&self) -> Vec<petgraph::graph::NodeIndex> {
        self.graph
            .node_indices()
            .filter(|index| {
                self.node_root_dependency_inputs(&self.graph[*index])
                    == RootDependencyInputs::Inherited
            })
            .collect()
    }

    fn inheriting_nodes_and_dependents<'b>(
        &self,
        inheriting: &[petgraph::graph::NodeIndex],
        seeds: impl IntoIterator<Item = &'b PackageNode>,
    ) -> HashSet<&PackageNode> {
        if inheriting.len() == self.graph.node_count() {
            return self.graph.node_weights().collect();
        }
        let seeds = seeds
            .into_iter()
            .filter_map(|node| self.node_lookup.get(node).copied());
        turborepo_graph_utils::transitive_closure(
            &self.graph,
            inheriting.iter().copied().chain(seeds),
            petgraph::Direction::Incoming,
        )
    }

    fn root_internal_package_dependencies_paths_inner(&self) -> Vec<&AnchoredSystemPath> {
        let dependencies = self.root_internal_dependencies();
        dependencies
            .iter()
            .filter_map(|node| match node {
                PackageNode::Workspace(_) => self.package_dir_for_node(node),
                PackageNode::Root => None,
            })
            .sorted()
            .collect()
    }

    /// Provides a path from the root package to package.
    ///
    /// Currently only provides the shortest path as calculating all paths can
    /// be O(n!). If the package graph contains cycles, the shortest path may
    /// traverse through cycle members.
    fn root_internal_dependency_explanation_inner(
        &self,
        package: &WorkspacePackage,
    ) -> Option<String> {
        let from = self.root_workspace_index;
        let to = *self
            .node_lookup
            .get(&PackageNode::Workspace(package.name.clone()))?;
        let (_cost, path) =
            petgraph::algo::astar(&self.graph, from, |node| node == to, |_| 1, |_| 1)?;
        self.path_display(&path)
    }

    fn path_display(&self, path: &[petgraph::graph::NodeIndex]) -> Option<String> {
        let mut package_names = Vec::with_capacity(path.len());
        for index in path {
            let node = self.graph.node_weight(*index)?;
            let name = node.as_package_name().to_string();
            package_names.push(name);
        }

        Some(package_names.join(" -> "))
    }

    fn root_internal_dependencies(&self) -> &HashSet<PackageNode> {
        self.root_internal_dependencies.get_or_init(|| {
            // We cannot call self.dependencies(&PackageNode::Workspace(PackageName::Root))
            // as it will infinitely recurse.
            let mut dependencies: HashSet<PackageNode> = turborepo_graph_utils::transitive_closure(
                &self.graph,
                Some(self.root_workspace_index),
                petgraph::Direction::Outgoing,
            )
            .into_iter()
            .cloned()
            .collect();
            dependencies.remove(&PackageNode::Workspace(PackageName::Root));
            dependencies
        })
    }

    /// Returns the transitive closure of the given nodes in the package
    /// graph. Note that this includes the nodes themselves. If you want just
    /// the dependencies, or the dependents, use `dependencies` or `ancestors`.
    /// Alternatively, if you need just direct dependents, use
    /// `immediate_dependents`.
    ///
    /// If the package graph contains cycles, the returned set will include
    /// all members of any cycle reachable from the starting nodes.
    fn transitive_closure_inner<'a, 'b, I: IntoIterator<Item = &'b PackageNode>>(
        &'a self,
        nodes: I,
    ) -> HashSet<&'a PackageNode> {
        turborepo_graph_utils::transitive_closure(
            &self.graph,
            nodes
                .into_iter()
                .flat_map(|node| self.node_lookup.get(node).cloned()),
            petgraph::Direction::Outgoing,
        )
    }

    /// Like [`Self::transitive_closure`], but only follows edges with
    /// [`DependencyKind::Production`].
    fn production_transitive_closure_inner<'a, 'b, I: IntoIterator<Item = &'b PackageNode>>(
        &'a self,
        nodes: I,
    ) -> HashSet<&'a PackageNode> {
        let mut visited = HashSet::new();
        let mut stack: Vec<NodeIndex> = nodes
            .into_iter()
            .filter_map(|node| self.node_lookup.get(node).cloned())
            .collect();

        while let Some(index) = stack.pop() {
            let Some(node) = self.graph.node_weight(index) else {
                continue;
            };
            if !visited.insert(node) {
                continue;
            }

            for edge in self.graph.edges(index) {
                if matches!(*edge.weight(), DependencyKind::Production) {
                    stack.push(edge.target());
                }
            }
        }

        visited
    }

    /// Unique external package identities from the resolution generation.
    ///
    /// Display names are the producer-supplied human names captured during
    /// observation. This is the query authority for external package listing.
    fn external_package_identities_inner(&self) -> &[ExternalPackageIdentity] {
        self.external_package_identities
            .get_or_init(|| self.build_external_package_identities())
    }

    fn build_external_package_identities(&self) -> Vec<ExternalPackageIdentity> {
        let Some(generation) = self.resolution_generation() else {
            return Vec::new();
        };

        let mut seen_identities = HashSet::new();
        let mut identities = Vec::new();
        for domain in generation.domains() {
            let ExternalResolutionData::Resolved { packages, .. } = domain.data() else {
                continue;
            };
            for package_resolution in packages {
                for identity in package_resolution.identities() {
                    if seen_identities.insert(identity.clone()) {
                        identities.push(identity.clone());
                    }
                }
            }
        }

        identities.sort();
        identities
    }

    /// Exact external identities attributed to the given packages by the
    /// resolution generation. Used by prune lockfile-key unions so they no
    /// read resolution generation identities.
    fn external_package_identities_for_packages_inner<'a, I>(
        &self,
        packages: I,
    ) -> Vec<ExternalPackageIdentity>
    where
        I: IntoIterator<Item = &'a PackageName>,
    {
        let wanted: HashSet<&str> = packages.into_iter().map(PackageName::as_str).collect();
        if wanted.is_empty() {
            return Vec::new();
        }
        let Some(generation) = self.resolution_generation() else {
            return Vec::new();
        };

        let mut seen = HashSet::new();
        let mut identities = Vec::new();
        for domain in generation.domains() {
            let ExternalResolutionData::Resolved {
                packages: resolved, ..
            } = domain.data()
            else {
                continue;
            };
            for package in resolved {
                if !wanted.contains(package.package()) {
                    continue;
                }
                for identity in package.identities() {
                    if seen.insert(identity.clone()) {
                        identities.push(identity.clone());
                    }
                }
            }
        }
        identities.sort();
        identities
    }

    /// Conservative global-hash inputs for domains whose exact external
    /// resolution is unavailable or partial — restricted to core's own
    /// lockfile domain.
    ///
    /// Contributors declare these paths on their resolution domains, keeping
    /// the main engine parser-neutral. The historical single-package
    /// JavaScript fallback is retained for graphs without a generation.
    ///
    /// Contributor-supplied unavailable and partial domains never contribute
    /// here: their conservative fallback is routed per-consumer through the
    /// claiming members' fingerprints (see
    /// [`PackageResolutionState::Unavailable`] and the partial fingerprint
    /// combination in [`Self::package_resolution_states`]), so a native
    /// domain's availability or partiality cannot move an unrelated task's
    /// hash. The core lockfile domain keeps its historical global fallback
    /// for both.
    fn external_resolution_fallback_inputs_inner(&self) -> Option<Vec<AbsoluteSystemPathBuf>> {
        let Some(generation) = self.resolution_generation() else {
            let package_manager = self.javascript().package_manager()?;
            let mut paths = vec![self.repo_root().join_component("package.json")];
            let lockfile_path = package_manager.lockfile_path(self.repo_root());
            if lockfile_path.exists() {
                paths.push(lockfile_path);
            }
            return Some(paths);
        };

        let mut paths = Vec::new();
        for domain in generation.domains() {
            // Contributor-supplied unavailable and partial domains never
            // contribute here: their conservative fallback is routed
            // per-consumer through the claiming members' fingerprints (see
            // [`PackageResolutionState::Unavailable`] and the partial
            // fingerprint combination in [`Self::package_resolution_states`]),
            // so a native domain's availability or partiality cannot move an
            // unrelated task's hash. The core lockfile domain keeps the
            // historical global fallback for both.
            let needs_fallback = match domain.data() {
                ExternalResolutionData::Unavailable(_) => !domain.is_contributor_supplied(),
                ExternalResolutionData::Resolved {
                    completeness: crate::external_resolution::ResolutionCompleteness::Partial(_),
                    ..
                } => !domain.is_contributor_supplied(),
                _ => false,
            };
            if !needs_fallback {
                continue;
            }
            let domain_root = self.repo_root().resolve(domain.root());
            for input in domain.fallback_inputs() {
                let path = domain_root.resolve(input);
                if path.exists() || !domain.definition_sources().contains(input) {
                    paths.push(path);
                }
            }
        }
        paths.sort();
        paths.dedup();
        (!paths.is_empty()).then_some(paths)
    }

    /// The changed file that this graph hashes as a conservative
    /// external-resolution fallback, if any.
    ///
    /// A fallback input is a global hash input, so its change moves every task
    /// hash. Affected detection reads the same inputs to stay consistent with
    /// hashing when no lockfile path changed, as in a workspace whose lockfile
    /// cannot be read and whose root `package.json` is the fallback.
    fn changed_external_resolution_fallback_inner<'a>(
        &self,
        changed_files: &'a HashSet<AnchoredSystemPathBuf>,
    ) -> Option<&'a AnchoredSystemPath> {
        let repo_root = self.repo_root();
        let fallback_inputs: HashSet<AnchoredSystemPathBuf> = self
            .external_resolution_fallback_inputs()?
            .iter()
            .filter_map(|path| repo_root.anchor(path).ok())
            .collect();
        changed_files
            .iter()
            .find(|changed| fallback_inputs.contains(*changed))
            .map(|changed| &**changed)
    }

    /// Resolve a lockfile package to the generation identity that shares its
    /// exact `(key, version)`, retaining any stored human name.
    ///
    /// A lockfile `Package` names the entry only, while an identity also
    /// records the artifact that entry installs, so the match is on key and
    /// version.
    fn resolve_external_package_identity_inner(
        &self,
        package: &turborepo_lockfiles::Package,
    ) -> Option<&ExternalPackageIdentity> {
        self.external_package_identities().iter().find(|identity| {
            identity.key() == package.key.as_str() && identity.version() == package.version.as_str()
        })
    }

    /// JavaScript-domain external resolution outcome, preserving the reason a
    /// lockfile could not be read or parsed. Unlike
    /// [`Self::javascript_external_package_identities`], which collapses every
    /// non-resolved state to an empty list, this distinguishes a resolved
    /// (possibly empty) listing from an unavailable one so callers can emit
    /// metrics on parse failures.
    fn javascript_external_resolution_inner(&self) -> JavascriptExternalResolution {
        let Some(generation) = self.resolution_generation() else {
            return JavascriptExternalResolution::NotAvailable;
        };
        let Some(domain) = generation.domain(&JAVASCRIPT_RESOLUTION_DOMAIN) else {
            return JavascriptExternalResolution::NotAvailable;
        };
        match domain.data() {
            ExternalResolutionData::Resolved { packages, .. } => {
                let mut seen = HashSet::new();
                let mut identities = Vec::new();
                for package in packages {
                    for identity in package.identities() {
                        if seen.insert(identity.clone()) {
                            identities.push(identity.clone());
                        }
                    }
                }
                identities.sort();
                JavascriptExternalResolution::Resolved(identities)
            }
            ExternalResolutionData::Unavailable(reason) => {
                JavascriptExternalResolution::Unavailable {
                    code: reason.code().to_string(),
                    message: reason.message().to_string(),
                }
            }
        }
    }

    /// JavaScript-domain external identities only. Used by N-API lockfile
    /// listing which historically filtered through the JS lockfile human-name
    /// path and therefore excluded Cargo identities.
    fn javascript_external_package_identities_inner(&self) -> Vec<ExternalPackageIdentity> {
        let Some(generation) = self.resolution_generation() else {
            return Vec::new();
        };
        let mut seen = HashSet::new();
        let mut identities = Vec::new();
        for domain in generation.domains() {
            if domain.id() != &JAVASCRIPT_RESOLUTION_DOMAIN {
                continue;
            }
            let ExternalResolutionData::Resolved { packages, .. } = domain.data() else {
                continue;
            };
            for package in packages {
                for identity in package.identities() {
                    if seen.insert(identity.clone()) {
                        identities.push(identity.clone());
                    }
                }
            }
        }
        identities.sort();
        identities
    }

    fn internal_dependencies_for_external_dependency_inner(
        &self,
        external_package: &turborepo_lockfiles::Package,
    ) -> Option<Arc<HashSet<PackageNode>>> {
        let identity = self.resolve_external_package_identity(external_package)?;
        self.internal_dependencies_for_external_identity(identity)
    }

    /// Internal dependents of one external identity, computed on first request
    /// and retained for later ones.
    fn internal_dependencies_for_external_identity_inner(
        &self,
        identity: &ExternalPackageIdentity,
    ) -> Option<Arc<HashSet<PackageNode>>> {
        let index = self.external_dependency_index();
        if let Some(cached) = index.cached_dependents(identity) {
            return Some(cached);
        }
        let declarations = index.declarations.get(identity)?;
        let dependents = self.external_identity_dependents(declarations, &index.every_node);
        index.cache_dependents(identity, Arc::clone(&dependents));
        Some(dependents)
    }

    /// The nodes that depend on one external identity, computed once and never
    /// retained per identity when every node is a dependent.
    fn external_identity_dependents(
        &self,
        declarations: &Declarations,
        every_node: &OnceLock<Arc<HashSet<PackageNode>>>,
    ) -> Arc<HashSet<PackageNode>> {
        if declarations.root
            || !self
                .root_internal_dependencies()
                .is_disjoint(&declarations.nodes)
        {
            let inheriting = self.inheriting_node_indices();
            if self.every_node_depends(&inheriting, declarations) {
                return Arc::clone(
                    every_node
                        .get_or_init(|| Arc::new(self.graph.node_weights().cloned().collect())),
                );
            }
            let mut dependents = declarations.nodes.clone();
            dependents.extend(
                self.inheriting_nodes_and_dependents(&inheriting, declarations.nodes.iter())
                    .into_iter()
                    .cloned(),
            );
            return Arc::new(dependents);
        }

        let mut dependents = declarations.nodes.clone();
        dependents.extend(
            turborepo_graph_utils::transitive_closure(
                &self.graph,
                declarations
                    .nodes
                    .iter()
                    .filter_map(|node| self.node_lookup.get(node).copied()),
                petgraph::Direction::Incoming,
            )
            .into_iter()
            .cloned(),
        );
        Arc::new(dependents)
    }

    /// Whether every node in the graph depends on these declarations.
    fn every_node_depends(
        &self,
        inheriting: &[petgraph::graph::NodeIndex],
        declarations: &Declarations,
    ) -> bool {
        // A declaring node outside the graph keeps its own entry in the set.
        declarations
            .nodes
            .iter()
            .all(|node| self.node_lookup.contains_key(node))
            && inheriting.len() == self.graph.node_count()
    }

    fn external_dependency_index(&self) -> &ExternalDependencyIndex {
        self.external_dep_to_internal_dependents
            .get_or_init(|| self.build_external_dependency_index())
    }

    fn resolution_generation(&self) -> Option<Arc<ExternalResolutionGeneration>> {
        self.external_resolution.generation.clone()
    }

    fn build_external_dependency_index(&self) -> ExternalDependencyIndex {
        let Some(generation) = self.resolution_generation() else {
            return ExternalDependencyIndex::default();
        };

        let mut declarations: HashMap<ExternalPackageIdentity, Declarations> = HashMap::new();

        for domain in generation.domains() {
            let ExternalResolutionData::Resolved { packages, .. } = domain.data() else {
                continue;
            };
            for package_resolution in packages {
                let workspace = PackageNode::Workspace(PackageName::from(
                    package_resolution.package().to_string(),
                ));
                let is_root = package_resolution.package() == ROOT_PKG_NAME
                    || package_resolution.package() == "//";
                for identity in package_resolution.identities() {
                    let declarations = declarations.entry(identity.clone()).or_default();
                    declarations.root |= is_root;
                    declarations.nodes.insert(workspace.clone());
                }
            }
        }

        ExternalDependencyIndex {
            declarations,
            ..Default::default()
        }
    }
}

impl fmt::Display for PackageNode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PackageNode::Root => f.write_str("___ROOT___"),
            PackageNode::Workspace(package) => package.fmt(f),
        }
    }
}
/// Deterministically combines a member's partial exact resolution
/// fingerprint with its domain's fallback file fingerprint, so consumers
/// invalidate on either the partial listing or the underlying lock/source
/// files changing.
fn combine_resolution_fingerprints(
    resolved: &ResolutionFingerprint,
    fallback: &ResolutionFingerprint,
) -> ResolutionFingerprint {
    use xxhash_rust::xxh64::xxh64;

    let mut combined = Vec::new();
    combined.extend_from_slice(resolved.as_str().as_bytes());
    combined.push(0);
    combined.extend_from_slice(fallback.as_str().as_bytes());
    ResolutionFingerprint::new(format!("{:016x}", xxh64(&combined, 0)))
}
