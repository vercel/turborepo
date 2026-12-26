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
        PackageResolutionState, ResolutionFingerprint,
    },
    knowledge::{RelationshipKnowledge, RepositoryKnowledge},
    package_json::PackageJson,
    package_manager::JsPackageManager,
    relationships::RelationshipTarget,
    toolchain::RootDependencyInputs,
};

pub mod builder;
pub(crate) mod dep_splitter;
pub(crate) mod javascript;
pub(crate) mod javascript_prune;
pub mod lockfile_closure;
mod lockfile_snapshot;
mod projections;
mod views;

pub use builder::{Error, LazyPackageGraph, LazyPlan, PackageGraphBuilder};
pub use javascript::{ChangedPackagesError, ResolutionError};
pub use javascript_prune::{
    PRUNE_DOMAIN, PatchPathError, resolve_patch_source_path as resolve_prune_patch_source_path,
};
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
    #[cfg(test)]
    #[rustfmt::skip]
    pub(crate) fn new_for_test(package: PackageName, repository_root: &'a AbsoluteSystemPath, directory: &'a AnchoredSystemPath, kind: PackageTaskContextKind, toolchain: Option<&'a crate::toolchain::ToolchainId>) -> Self {
        Self::new_for_test_with_native_tasks(package, repository_root, directory, kind, toolchain, None, None)
    }

    #[cfg(test)]
    pub(crate) fn new_for_test_with_native_tasks(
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

    #[cfg(test)]
    pub(crate) fn repository_knowledge(&self) -> &RepositoryKnowledge {
        &self.knowledge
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

    #[cfg(test)]
    pub(crate) fn external_resolution_generation(
        &self,
    ) -> Option<Arc<ExternalResolutionGeneration>> {
        self.external_resolution.generation.clone()
    }

    #[cfg(test)]
    pub(crate) fn remove_external_resolution_for_test(&mut self) {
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

    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "crate-private graph primitives used by internal parity tests"
        )
    )]
    pub(crate) fn get_package_by_index(&self, index: NodeIndex) -> Option<&PackageNode> {
        self.graph.node_weight(index)
    }

    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "crate-private graph primitives used by internal parity tests"
        )
    )]
    pub(crate) fn node_indices(&self) -> impl Iterator<Item = NodeIndex> {
        self.graph.node_indices()
    }

    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "crate-private graph primitives used by internal parity tests"
        )
    )]
    pub(crate) fn edges(&self) -> &[Edge<DependencyKind>] {
        self.graph.raw_edges()
    }

    /// Returns the dependency kind for a directed edge between two workspace
    /// packages, if one exists.
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "crate-private graph primitives used by internal parity tests"
        )
    )]
    pub(crate) fn dependency_kind(
        &self,
        from: &PackageNode,
        to: &PackageNode,
    ) -> Option<DependencyKind> {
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
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "crate-private graph primitives used by internal parity tests"
        )
    )]
    pub(crate) fn immediate_dependencies(
        &self,
        package: &PackageNode,
    ) -> Option<HashSet<&PackageNode>> {
        Some(self.immediate_dependencies_iter(package)?.collect())
    }

    /// [`PackageGraph::immediate_dependencies`] without materializing a
    /// set. Hot paths that only iterate the dependencies (engine graph
    /// construction queries this once per task) skip hashing every
    /// package name into a `HashSet`.
    #[expect(clippy::expect_used, reason = "neighbor indexes refer to graph nodes")]
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "crate-private graph primitives used by internal parity tests"
        )
    )]
    pub(crate) fn immediate_dependencies_iter(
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
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "crate-private graph primitives used by internal parity tests"
        )
    )]
    pub(crate) fn immediate_ancestors(
        &self,
        package: &PackageNode,
    ) -> Option<HashSet<&PackageNode>> {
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
        let Some(domain) = generation.domain(&javascript::RESOLUTION_DOMAIN) else {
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
            if domain.id() != &javascript::RESOLUTION_DOMAIN {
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

#[cfg(test)]
mod test {
    use std::{collections::BTreeMap, fs, path::Path, process::Command};

    use serde_json::json;
    use turbopath::AbsoluteSystemPathBuf;
    use turborepo_spanned::Spanned;

    use super::*;
    use crate::{
        change_mapper::{
            AllPackageChangeReason, ChangeMapper, ChangedResolutionFile,
            GlobalDepsPackageChangeMapper, LockfileContents, PackageChanges,
        },
        repo_files::RepoFiles,
        test_support::StaticPackageDiscovery,
    };

    #[test]
    fn package_json_scope_is_independent_of_toolchain_provenance() {
        let custom_toolchain = crate::toolchain::ToolchainId::new("custom");
        let package_json_contract =
            crate::task_contracts::ScopeTaskContract::empty().with_package_json_scope();
        let custom_view = PackageGraphNodeView {
            kind: PackageGraphNodeKind::Package,
            name_source: None,
            directory: None,
            definition_path: None,
            toolchain: Some(&custom_toolchain),
            task_contract: Some(&package_json_contract),
        };
        assert!(
            custom_view
                .task_contract()
                .is_some_and(crate::task_contracts::ScopeTaskContract::is_package_json_scope)
        );

        let native_contract = crate::task_contracts::ScopeTaskContract::empty();
        let javascript_view = PackageGraphNodeView {
            kind: PackageGraphNodeKind::Package,
            name_source: None,
            directory: None,
            definition_path: None,
            toolchain: Some(&crate::toolchain::ToolchainId::JAVASCRIPT),
            task_contract: Some(&native_contract),
        };
        assert!(
            !javascript_view
                .task_contract()
                .is_some_and(crate::task_contracts::ScopeTaskContract::is_package_json_scope)
        );
    }

    fn repo_root() -> std::path::PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(Path::parent)
            .expect("crate is under <repo>/crates")
            .to_owned()
    }

    fn copy_dir_all(from: &Path, to: &Path) {
        fs::create_dir_all(to).unwrap();
        for entry in fs::read_dir(from).unwrap() {
            let entry = entry.unwrap();
            let file_type = entry.file_type().unwrap();
            let dest = to.join(entry.file_name());
            if file_type.is_dir() {
                copy_dir_all(&entry.path(), &dest);
            } else {
                fs::copy(entry.path(), dest).unwrap();
            }
        }
    }

    fn apply_patch(dir: &Path, target: &str, patch_file: &str) {
        let patch = fs::read_to_string(dir.join(patch_file))
            .unwrap()
            .lines()
            .map(|line| {
                line.strip_prefix("+++ ")
                    .map_or_else(|| line.to_string(), |_| format!("+++ {target}"))
            })
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        let rewritten = tempfile::NamedTempFile::new().unwrap();
        fs::write(rewritten.path(), patch).unwrap();
        let status = Command::new("git")
            .args(["apply", "--unsafe-paths"])
            .arg(rewritten.path())
            .current_dir(dir)
            .stdout(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "git apply {patch_file} failed");
    }

    fn setup_lockfile_aware_fixture(dir: &Path, pm_name: &str) {
        let root = repo_root();
        copy_dir_all(
            &root.join("turborepo-tests/integration/fixtures/lockfile_aware_caching"),
            dir,
        );
        copy_dir_all(
            &root.join(format!(
                "turborepo-tests/integration/fixtures/lockfile_aware_caching_overlays/{pm_name}"
            )),
            dir,
        );
    }

    fn build_lockfile_aware_graph(
        root: &AbsoluteSystemPath,
        package_manager: JsPackageManager,
    ) -> PackageGraph {
        let root_package_json = PackageJson::load(&root.join_component("package.json")).unwrap();
        let builder = PackageGraph::builder(root, root_package_json)
            .with_package_manager(package_manager)
            .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
            .with_package_jsons(Some(HashMap::from([
                (
                    root.join_components(&["apps", "a", "package.json"]),
                    PackageJson::load(&root.join_components(&["apps", "a", "package.json"]))
                        .unwrap(),
                ),
                (
                    root.join_components(&["apps", "b", "package.json"]),
                    PackageJson::load(&root.join_components(&["apps", "b", "package.json"]))
                        .unwrap(),
                ),
            ])));

        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(builder.build())
            .unwrap()
    }

    #[test]
    fn lockfile_changes_are_scoped_by_package_manager() {
        let cases = [
            (
                JsPackageManager::npm(),
                "npm",
                "package-lock.json",
                "package-lock.patch",
                "turbo-bump.patch",
            ),
            (
                JsPackageManager::yarn(),
                "yarn",
                "yarn.lock",
                "yarn-lock.patch",
                "turbo-bump.patch",
            ),
            (
                JsPackageManager::pnpm(),
                "pnpm",
                "pnpm-lock.yaml",
                "pnpm-lock.patch",
                "turbo-bump.patch",
            ),
            (
                JsPackageManager::berry(),
                "berry",
                "yarn.lock",
                "yarn-lock.patch",
                "turbo-bump.patch",
            ),
            (
                JsPackageManager::bun(),
                "bun",
                "bun.lock",
                "bun-lock.patch",
                "turbo-bump.patch",
            ),
            (
                JsPackageManager::vlt(),
                "vlt",
                "vlt-lock.json",
                "vlt-lock.patch",
                "turbo-bump.patch",
            ),
        ];

        for (package_manager, pm_name, lockfile, dep_patch, root_patch) in cases {
            let tempdir = tempfile::tempdir().unwrap();
            setup_lockfile_aware_fixture(tempdir.path(), pm_name);
            let root = AbsoluteSystemPathBuf::try_from(tempdir.path()).unwrap();
            let root_package_json =
                PackageJson::load(&root.join_component("package.json")).unwrap();

            let previous_contents = fs::read(tempdir.path().join(lockfile)).unwrap();
            let previous = package_manager
                .read_lockfile(&root, &root_package_json, &RepoFiles::new())
                .unwrap();

            apply_patch(tempdir.path(), lockfile, dep_patch);
            let mut dep_graph = build_lockfile_aware_graph(&root, package_manager);
            let javascript = dep_graph.javascript();
            assert_eq!(javascript.package_manager(), Some(&package_manager));
            assert_eq!(javascript.root_package_json(), Some(&root_package_json));
            assert!(
                javascript.lockfile().is_some(),
                "{pm_name}: the graph keeps the lockfile it resolved from"
            );
            let mut dep_changed = dep_graph
                .changed_packages_from_lockfile(previous.as_ref())
                .unwrap();
            dep_changed.sort_by(|a, b| a.package.name.cmp(&b.package.name));

            assert_eq!(
                dep_changed
                    .iter()
                    .map(|change| change.package.name.clone())
                    .collect::<Vec<_>>(),
                vec![PackageName::from("b")],
                "{pm_name}: dependency lockfile change should only affect b"
            );

            {
                let detector =
                    GlobalDepsPackageChangeMapper::new(&dep_graph, std::iter::empty::<&str>())
                        .unwrap();
                let mapper = ChangeMapper::new(&dep_graph, Vec::new(), detector);
                assert_eq!(
                    mapper
                        .changed_packages(
                            HashSet::new(),
                            LockfileContents::Changed(vec![ChangedResolutionFile {
                                path: AnchoredSystemPathBuf::try_from("package-lock.json").unwrap(),
                                previous_contents: b"invalid lockfile".to_vec(),
                            }]),
                        )
                        .unwrap(),
                    PackageChanges::All(AllPackageChangeReason::LockfileChangeDetectionFailed)
                );
            }

            let changed = PackageName::from("b");
            assert_eq!(
                dep_graph
                    .changed_packages_from_lockfile(previous.as_ref())
                    .unwrap()
                    .into_iter()
                    .map(|change| change.package.name)
                    .collect::<Vec<_>>(),
                vec![changed]
            );

            dep_graph.remove_external_resolution_for_test();
            let detector =
                GlobalDepsPackageChangeMapper::new(&dep_graph, std::iter::empty::<&str>()).unwrap();
            let mapper = ChangeMapper::new(&dep_graph, Vec::new(), detector);
            assert_eq!(
                mapper
                    .changed_packages(
                        HashSet::new(),
                        LockfileContents::Changed(vec![ChangedResolutionFile {
                            path: AnchoredSystemPathBuf::try_from(lockfile).unwrap(),
                            previous_contents,
                        }]),
                    )
                    .unwrap(),
                PackageChanges::All(AllPackageChangeReason::LockfileChangeDetectionFailed)
            );

            let previous_dep = package_manager
                .read_lockfile(&root, &root_package_json, &RepoFiles::new())
                .unwrap();
            apply_patch(tempdir.path(), lockfile, root_patch);
            let root_graph = build_lockfile_aware_graph(&root, package_manager);
            let mut root_changed = root_graph
                .changed_packages_from_lockfile(previous_dep.as_ref())
                .unwrap();
            root_changed.sort_by(|a, b| a.package.name.cmp(&b.package.name));

            let root_changed_names = root_changed
                .iter()
                .map(|change| change.package.name.clone())
                .collect::<HashSet<_>>();
            assert!(
                root_changed_names.contains(&PackageName::Root)
                    && root_changed_names.contains(&PackageName::from("a"))
                    && root_changed_names.contains(&PackageName::from("b")),
                "{pm_name}: root lockfile change should affect all workspaces: \
                 {root_changed_names:?}"
            );
        }
    }

    /// A pnpm lockfile declares each workspace's external versions. The
    /// JavaScript resolution comparator compares a changed lockfile against the
    /// graph's own resolution: membership and internal edges come from the
    /// manifests, a bumped external version selects only the workspace whose
    /// closure moved, and an unchanged lockfile selects nothing.
    #[tokio::test]
    async fn javascript_lockfile_change_is_scoped_to_its_affected_workspaces() {
        let tempdir = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tempdir.path()).unwrap();
        let manifest = |name: &str, dependencies: serde_json::Value| {
            PackageJson::from_value(serde_json::json!({
                "name": name,
                "version": "0.0.0",
                "dependencies": dependencies,
            }))
            .unwrap()
        };
        fs::write(
            tempdir.path().join("package.json"),
            r#"{"name":"root","private":true,"packageManager":"pnpm@9.15.0"}"#,
        )
        .unwrap();
        fs::write(
            tempdir.path().join("pnpm-workspace.yaml"),
            "packages:\n  - packages/*\n",
        )
        .unwrap();
        let lockfile = |picocolors: &str| {
            format!(
                r#"lockfileVersion: '9.0'

importers:

  .: {{}}

  packages/app:
    dependencies:
      is-number:
        specifier: ^7.0.0
        version: 7.0.0
      shared:
        specifier: workspace:*
        version: link:../shared

  packages/shared:
    dependencies:
      picocolors:
        specifier: ^1.0.0
        version: {picocolors}

packages:

  is-number@7.0.0:
    resolution: {{integrity: sha512-is-number}}

  picocolors@{picocolors}:
    resolution: {{integrity: sha512-picocolors}}

snapshots:

  is-number@7.0.0: {{}}

  picocolors@{picocolors}: {{}}
"#
            )
        };
        let lockfile_path = root.join_component("pnpm-lock.yaml");
        lockfile_path
            .create_with_contents(lockfile("1.0.0"))
            .unwrap();
        let previous_contents = fs::read(lockfile_path.as_std_path()).unwrap();
        lockfile_path
            .create_with_contents(lockfile("1.0.1"))
            .unwrap();

        let graph = PackageGraph::builder(
            &root,
            PackageJson::load(&root.join_component("package.json")).unwrap(),
        )
        .with_package_manager(JsPackageManager::pnpm9())
        .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
        .with_package_jsons(Some(HashMap::from([
            (
                root.join_components(&["packages", "app", "package.json"]),
                manifest(
                    "app",
                    serde_json::json!({ "shared": "workspace:*", "is-number": "^7.0.0" }),
                ),
            ),
            (
                root.join_components(&["packages", "shared", "package.json"]),
                manifest("shared", serde_json::json!({ "picocolors": "^1.0.0" })),
            ),
        ])))
        .build()
        .await
        .unwrap();

        let mut members = graph
            .package_task_contexts()
            .map(|context| context.package().as_str().to_string())
            .collect::<Vec<_>>();
        members.sort();
        assert_eq!(members, ["//", "app", "shared"]);
        assert!(
            graph
                .immediate_dependencies(&PackageNode::Workspace(PackageName::from("app")))
                .unwrap()
                .contains(&PackageNode::Workspace(PackageName::from("shared"))),
            "app's workspace dependency on shared stays an internal edge"
        );
        assert!(
            graph
                .resolution_diffs
                .iter()
                .any(|diff| diff.resolution_file() == "pnpm-lock.yaml"),
            "the JavaScript lockfile is compared by JavaScript's own comparator"
        );

        let path = AnchoredSystemPathBuf::try_from("pnpm-lock.yaml").unwrap();
        let unchanged = graph
            .changed_packages_from_lockfile_contents(
                &path,
                &fs::read(lockfile_path.as_std_path()).unwrap(),
            )
            .unwrap();
        assert!(
            unchanged.is_empty(),
            "an unchanged lockfile selects nothing: {unchanged:?}"
        );

        let changed = graph
            .changed_packages_from_lockfile_contents(&path, &previous_contents)
            .unwrap();
        assert_eq!(
            changed
                .iter()
                .map(|change| change.package.name.clone())
                .collect::<Vec<_>>(),
            [PackageName::from("shared")],
            "only the workspace whose external version moved is selected"
        );
        assert_eq!(
            changed[0]
                .added
                .iter()
                .map(|package| package.version.as_str())
                .collect::<Vec<_>>(),
            ["1.0.1"]
        );
        assert_eq!(
            changed[0]
                .removed
                .iter()
                .map(|package| package.version.as_str())
                .collect::<Vec<_>>(),
            ["1.0.0"]
        );
    }

    fn pnpm_v9_lockfile(patch: Option<(&str, &str)>) -> String {
        let suffix = |name: &str| match patch {
            Some((patched, hash)) if patched == name => format!("(patch_hash={hash})"),
            _ => String::new(),
        };
        let patched_dependencies = patch.map_or_else(String::new, |(name, hash)| {
            let version = if name == "function-bind" {
                "1.1.1"
            } else {
                "1.0.0"
            };
            format!("patchedDependencies:\n  {name}@{version}: {hash}\n\n")
        });
        let function_bind = suffix("function-bind");
        let inner = suffix("inner");
        format!(
            r#"lockfileVersion: '9.0'

settings:
  autoInstallPeers: true
  excludeLinksFromLockfile: false

{patched_dependencies}importers:

  .: {{}}

  apps/a:
    dependencies:
      has-symbols:
        specifier: ^1.0.3
        version: 1.0.3

  apps/b:
    dependencies:
      function-bind:
        specifier: ^1.1.1
        version: 1.1.1{function_bind}

packages:

  function-bind@1.1.1:
    resolution: {{integrity: sha512-function-bind}}

  has-symbols@1.0.3:
    resolution: {{integrity: sha512-has-symbols}}

  inner@1.0.0:
    resolution: {{integrity: sha512-inner}}

snapshots:

  function-bind@1.1.1{function_bind}: {{}}

  has-symbols@1.0.3:
    dependencies:
      inner: 1.0.0{inner}

  inner@1.0.0{inner}: {{}}
"#
        )
    }

    #[test]
    fn pnpm_v9_patched_dependencies_only_affect_consumers() {
        // (patch, expected changed workspaces): a direct patch affects only
        // its direct consumer, a transitive patch affects only the workspace
        // that reaches it, and editing a patch keeps the same scope.
        let cases = [
            (None, Some(("function-bind", "aaaa")), vec!["b"]),
            (None, Some(("inner", "aaaa")), vec!["a"]),
            (Some(("function-bind", "aaaa")), None, vec!["b"]),
            (
                Some(("function-bind", "aaaa")),
                Some(("function-bind", "bbbb")),
                vec!["b"],
            ),
        ];

        for (before, after, expected) in cases {
            let tempdir = tempfile::tempdir().unwrap();
            setup_lockfile_aware_fixture(tempdir.path(), "pnpm");
            fs::write(
                tempdir.path().join("package.json"),
                r#"{"name": "monorepo", "packageManager": "pnpm@9.15.0"}"#,
            )
            .unwrap();
            let root = AbsoluteSystemPathBuf::try_from(tempdir.path()).unwrap();
            let root_package_json =
                PackageJson::load(&root.join_component("package.json")).unwrap();

            fs::write(
                tempdir.path().join("pnpm-lock.yaml"),
                pnpm_v9_lockfile(before),
            )
            .unwrap();
            let previous = JsPackageManager::pnpm9()
                .read_lockfile(&root, &root_package_json, &RepoFiles::new())
                .unwrap();

            fs::write(
                tempdir.path().join("pnpm-lock.yaml"),
                pnpm_v9_lockfile(after),
            )
            .unwrap();
            let graph = build_lockfile_aware_graph(&root, JsPackageManager::pnpm9());
            assert!(
                !graph
                    .javascript()
                    .lockfile()
                    .unwrap()
                    .global_change(previous.as_ref()),
                "{before:?} -> {after:?}: patch changes must not be global"
            );
            let mut changed = graph
                .changed_packages_from_lockfile(previous.as_ref())
                .unwrap()
                .into_iter()
                .map(|change| change.package.name)
                .collect::<Vec<_>>();
            changed.sort();

            assert_eq!(
                changed,
                expected
                    .into_iter()
                    .map(PackageName::from)
                    .collect::<Vec<_>>(),
                "{before:?} -> {after:?}"
            );
        }
    }

    // `overrides` is the lockfile's override map. `function_bind` and `inner`
    // are the versions pnpm resolved after applying it.
    fn pnpm_v9_lockfile_with_overrides(
        overrides: &[(&str, &str)],
        function_bind: &str,
        inner: &str,
    ) -> String {
        let overrides = if overrides.is_empty() {
            String::new()
        } else {
            let entries = overrides
                .iter()
                .map(|(selector, version)| format!("  {selector}: {version}\n"))
                .collect::<String>();
            format!("overrides:\n{entries}\n")
        };
        let function_bind_specifier = if function_bind == "1.1.1" {
            "^1.1.1"
        } else {
            function_bind
        };
        format!(
            r#"lockfileVersion: '9.0'

settings:
  autoInstallPeers: true
  excludeLinksFromLockfile: false

{overrides}importers:

  .: {{}}

  apps/a:
    dependencies:
      has-symbols:
        specifier: ^1.0.3
        version: 1.0.3

  apps/b:
    dependencies:
      function-bind:
        specifier: {function_bind_specifier}
        version: {function_bind}

packages:

  function-bind@{function_bind}:
    resolution: {{integrity: sha512-function-bind}}

  has-symbols@1.0.3:
    resolution: {{integrity: sha512-has-symbols}}

  inner@{inner}:
    resolution: {{integrity: sha512-inner}}

snapshots:

  function-bind@{function_bind}: {{}}

  has-symbols@1.0.3:
    dependencies:
      inner: {inner}

  inner@{inner}: {{}}
"#
        )
    }

    #[test]
    fn pnpm_v9_overrides_only_affect_consumers() {
        let base = pnpm_v9_lockfile_with_overrides(&[], "1.1.1", "1.0.0");
        // (lockfile after the override change, expected changed workspaces): a
        // scoped override of a direct dependency affects only that workspace,
        // an override of a transitive dependency affects only the workspace
        // that reaches it, and an override that changes no resolution affects
        // nothing.
        let cases = [
            (
                pnpm_v9_lockfile_with_overrides(&[("b>function-bind", "1.1.2")], "1.1.2", "1.0.0"),
                vec!["b"],
            ),
            (
                pnpm_v9_lockfile_with_overrides(&[("inner", "1.0.1")], "1.1.1", "1.0.1"),
                vec!["a"],
            ),
            (
                pnpm_v9_lockfile_with_overrides(&[("left-pad", "1.3.0")], "1.1.1", "1.0.0"),
                vec![],
            ),
        ];

        for (after, expected) in cases {
            assert_eq!(
                pnpm_v9_changed_packages(&base, &after),
                expected
                    .into_iter()
                    .map(PackageName::from)
                    .collect::<Vec<_>>(),
                "{after}"
            );
        }
    }

    #[test]
    fn pnpm_v9_override_rewritten_range_specifier_affects_consumer() {
        let lockfile = |override_value: &str, version: &str, inner: &str| {
            format!(
                r#"lockfileVersion: '9.0'

settings:
  autoInstallPeers: true
  excludeLinksFromLockfile: false

overrides:
  has-symbols@>=1 <1.2.0: {override_value}

importers:

  .: {{}}

  apps/a:
    dependencies:
      has-symbols:
        specifier: {override_value}
        version: {version}

  apps/b:
    dependencies:
      function-bind:
        specifier: ^1.1.1
        version: 1.1.1

packages:

  function-bind@1.1.1:
    resolution: {{integrity: sha512-function-bind}}

  has-symbols@{version}:
    resolution: {{integrity: sha512-has-symbols}}

  inner@{inner}:
    resolution: {{integrity: sha512-inner}}

snapshots:

  function-bind@1.1.1: {{}}

  has-symbols@{version}:
    dependencies:
      inner: {inner}

  inner@{inner}: {{}}
"#
            )
        };
        let expected = vec![PackageName::from("a")];
        assert_eq!(
            pnpm_v9_changed_packages(
                &lockfile("^1.2.0", "1.2.0", "1.0.0"),
                &lockfile("^1.2.0", "1.2.0", "1.0.1")
            ),
            expected
        );
        assert_eq!(
            pnpm_v9_changed_packages(
                &lockfile("^1.2.0", "1.2.0", "1.0.0"),
                &lockfile("^1.2.1", "1.2.1", "1.0.0")
            ),
            expected
        );
    }

    // The workspaces `changed_packages_from_lockfile` reports, sorted, when the
    // lockfile_aware_caching fixture's pnpm v9 lockfile changes from `before`
    // to `after`.
    fn pnpm_v9_changed_packages(before: &str, after: &str) -> Vec<PackageName> {
        let tempdir = tempfile::tempdir().unwrap();
        setup_lockfile_aware_fixture(tempdir.path(), "pnpm");
        fs::write(
            tempdir.path().join("package.json"),
            r#"{"name": "monorepo", "packageManager": "pnpm@9.15.0"}"#,
        )
        .unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tempdir.path()).unwrap();
        let root_package_json = PackageJson::load(&root.join_component("package.json")).unwrap();

        fs::write(tempdir.path().join("pnpm-lock.yaml"), before).unwrap();
        let previous = JsPackageManager::pnpm9()
            .read_lockfile(&root, &root_package_json, &RepoFiles::new())
            .unwrap();

        fs::write(tempdir.path().join("pnpm-lock.yaml"), after).unwrap();
        let graph = build_lockfile_aware_graph(&root, JsPackageManager::pnpm9());
        assert!(
            !graph
                .javascript()
                .lockfile()
                .unwrap()
                .global_change(previous.as_ref()),
            "override changes must not be global:\n{after}"
        );
        let names = |changes: Vec<ExternalDependencyChange>| {
            let mut names = changes
                .into_iter()
                .map(|change| change.package.name)
                .collect::<Vec<_>>();
            names.sort();
            names
        };
        let changed = names(
            graph
                .changed_packages_from_lockfile(previous.as_ref())
                .unwrap(),
        );
        // Comparing two refs' lockfiles directly must agree with comparing
        // against the checkout.
        let between_refs = names(
            graph
                .changed_packages_from_lockfile_snapshots(
                    AnchoredSystemPath::new("pnpm-lock.yaml").unwrap(),
                    before.as_bytes(),
                    after.as_bytes(),
                    &RepoFiles::new(),
                    |path| fs::read(path.as_std_path()).ok(),
                )
                .unwrap(),
        );
        assert_eq!(between_refs, changed, "comparing refs:\n{after}");
        changed
    }

    // `a` reaches both `inner@1.0.0` and `inner@2.0.0` no matter which one
    // `mid` gets, so moving `mid` between them leaves `a`'s package set as is.
    // `b` reaches `inner` but not `mid`. `root` is the root importer's entry
    // and `mid_dependency` is `mid`'s single dependency line.
    fn pnpm_v9_lockfile_with_installed_override(
        overrides: &str,
        root: &str,
        mid_dependency: &str,
    ) -> String {
        format!(
            r#"lockfileVersion: '9.0'

settings:
  autoInstallPeers: true
  excludeLinksFromLockfile: false

{overrides}importers:

  .:{root}

  apps/a:
    dependencies:
      has-symbols:
        specifier: ^1.0.3
        version: 1.0.3

  apps/b:
    dependencies:
      function-bind:
        specifier: ^1.1.1
        version: 1.1.1

packages:

  function-bind@1.1.1:
    resolution: {{integrity: sha512-function-bind}}

  has-symbols@1.0.3:
    resolution: {{integrity: sha512-has-symbols}}

  inner@1.0.0:
    resolution: {{integrity: sha512-inner-1}}

  inner@2.0.0:
    resolution: {{integrity: sha512-inner-2}}

  mid@1.0.0:
    resolution: {{integrity: sha512-mid}}

  other@1.0.0:
    resolution: {{integrity: sha512-other}}

snapshots:

  function-bind@1.1.1:
    dependencies:
      inner: 1.0.0

  has-symbols@1.0.3:
    dependencies:
      inner: 1.0.0
      mid: 1.0.0
      other: 1.0.0

  inner@1.0.0: {{}}

  inner@2.0.0: {{}}

  mid@1.0.0:
    dependencies:
      {mid_dependency}

  other@1.0.0:
    dependencies:
      inner: 2.0.0
"#
        )
    }

    #[test]
    fn pnpm_v9_override_to_installed_version_affects_consumers() {
        let lockfile = pnpm_v9_lockfile_with_installed_override;
        let no_root = " {}";
        let root_with_has_symbols = "\n    devDependencies:\n      has-symbols:\n        \
                                     specifier: ^1.0.3\n        version: 1.0.3";
        // (lockfile before, lockfile after the override change, expected
        // changed workspaces): a scoped override that rewires `mid` to an
        // installed `inner` affects the workspace that reaches `mid`, also
        // when the root reaches it or the override is an `npm:` alias, and an
        // unscoped override affects every workspace that reaches its target.
        let cases = [
            (
                lockfile("", no_root, "inner: 1.0.0"),
                lockfile(
                    "overrides:\n  mid>inner: 2.0.0\n\n",
                    no_root,
                    "inner: 2.0.0",
                ),
                vec!["a"],
            ),
            (
                lockfile("", root_with_has_symbols, "inner: 1.0.0"),
                lockfile(
                    "overrides:\n  mid>inner: 2.0.0\n\n",
                    root_with_has_symbols,
                    "inner: 2.0.0",
                ),
                vec!["a"],
            ),
            (
                lockfile(
                    "overrides:\n  mid>alias: npm:inner@1.0.0\n\n",
                    no_root,
                    "alias: inner@1.0.0",
                ),
                lockfile(
                    "overrides:\n  mid>alias: npm:inner@2.0.0\n\n",
                    no_root,
                    "alias: inner@2.0.0",
                ),
                vec!["a"],
            ),
            (
                lockfile("", no_root, "inner: 1.0.0"),
                lockfile(
                    "overrides:\n  '@scope/x@^1>mid@>=1': 1.0.0\n  function-bind@^1: 1.1.1\n\n",
                    no_root,
                    "inner: 1.0.0",
                ),
                vec!["b"],
            ),
        ];
        for (before, after, expected) in cases {
            let expected = expected
                .into_iter()
                .map(PackageName::from)
                .collect::<Vec<_>>();
            assert_eq!(
                pnpm_v9_changed_packages(&before, &after),
                expected,
                "{after}"
            );
            assert_eq!(
                pnpm_v9_changed_packages(&after, &before),
                expected,
                "{after}"
            );
        }
    }

    #[tokio::test]
    async fn test_single_package_is_depends_on_root() {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();
        let pkg_graph = PackageGraph::builder(
            &root,
            PackageJson {
                name: Some(Spanned::new("my-package".to_owned())),
                ..Default::default()
            },
        )
        .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
        .with_single_package_mode(true)
        .build()
        .await
        .unwrap();

        let closure =
            pkg_graph.transitive_closure(Some(&PackageNode::Workspace(PackageName::Root)));
        assert!(closure.contains(&PackageNode::Root));
        let result = pkg_graph.validate();
        assert!(result.is_ok(), "expected ok {result:?}");
    }

    #[tokio::test]
    async fn test_internal_dependencies_get_split_out() {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();
        let pkg_graph = PackageGraph::builder(
            &root,
            PackageJson::from_value(
                json!({ "name": "root", "dependencies": { "a": "workspace:*"} }),
            )
            .unwrap(),
        )
        .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
        .with_package_jsons(Some({
            let mut map = HashMap::new();
            map.insert(
                root.join_components(&["package_a", "package.json"]),
                PackageJson::from_value(json!({
                    "name": "a",
                    "dependencies": {
                        "b": "workspace:*"
                    }
                }))
                .unwrap(),
            );
            map.insert(
                root.join_components(&["package_b", "package.json"]),
                PackageJson::from_value(json!({
                    "name": "b",
                    "dependencies": {
                        "c": "1.2.3",
                    }
                }))
                .unwrap(),
            );
            map
        }))
        .build()
        .await
        .unwrap();

        assert!(pkg_graph.validate().is_ok());
        let closure = pkg_graph.transitive_closure(Some(&PackageNode::Workspace("a".into())));
        assert_eq!(
            closure,
            [
                PackageNode::Root,
                PackageNode::Workspace("a".into()),
                PackageNode::Workspace("b".into())
            ]
            .iter()
            .collect::<HashSet<_>>()
        );
        let b_external: std::collections::BTreeMap<_, _> = pkg_graph
            .external_declarations(&PackageName::from("b"))
            .iter()
            .map(|declaration| {
                (
                    declaration.package_name().to_string(),
                    declaration.specifier().to_string(),
                )
            })
            .collect();

        let pkg_version = b_external.get("c").unwrap();
        assert_eq!(pkg_version, "1.2.3");
        let closure =
            pkg_graph.transitive_closure(Some(&PackageNode::Workspace(PackageName::Root)));
        assert_eq!(
            closure,
            [
                PackageNode::Root,
                PackageNode::Workspace(PackageName::Root),
                PackageNode::Workspace("a".into()),
                PackageNode::Workspace("b".into()),
            ]
            .iter()
            .collect::<HashSet<_>>()
        );
    }

    #[tokio::test]
    async fn relationship_views_expose_direct_neighbors_and_edges() {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();
        let pkg_graph = PackageGraph::builder(
            &root,
            PackageJson::from_value(
                json!({ "name": "root", "dependencies": { "a": "workspace:*"} }),
            )
            .unwrap(),
        )
        .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
        .with_package_jsons(Some({
            let mut map = HashMap::new();
            map.insert(
                root.join_components(&["package_a", "package.json"]),
                PackageJson::from_value(json!({
                    "name": "a",
                    "dependencies": { "b": "workspace:*" }
                }))
                .unwrap(),
            );
            map.insert(
                root.join_components(&["package_b", "package.json"]),
                PackageJson::from_value(json!({
                    "name": "b",
                    "dependencies": { "c": "1.2.3" }
                }))
                .unwrap(),
            );
            map
        }))
        .build()
        .await
        .unwrap();

        let a = PackageName::from("a");
        let b = PackageName::from("b");
        let relationships = pkg_graph.relationships();
        assert_eq!(
            relationships
                .ordering()
                .direct_dependencies(&a)
                .unwrap()
                .cloned()
                .collect::<Vec<_>>(),
            vec![b.clone()]
        );
        assert_eq!(
            relationships
                .ordering()
                .direct_dependencies_with_kind(&a)
                .unwrap()
                .map(|(name, kind)| (name.clone(), kind))
                .collect::<Vec<_>>(),
            vec![(b.clone(), DependencyKind::Production)]
        );
        assert_eq!(
            relationships
                .ordering()
                .direct_dependents(&a)
                .unwrap()
                .cloned()
                .collect::<Vec<_>>(),
            vec![PackageName::Root]
        );
        assert_eq!(
            relationships
                .ordering()
                .direct_dependents(&b)
                .unwrap()
                .cloned()
                .collect::<Vec<_>>(),
            vec![a.clone()]
        );
        let edges = relationships
            .ordering()
            .dependency_edges()
            .map(|(source, target, kind)| (source.clone(), target.clone(), kind))
            .collect::<Vec<_>>();
        assert_eq!(edges.len(), 2);
        assert!(edges.contains(&(PackageName::Root, a.clone(), DependencyKind::Production)));
        assert!(edges.contains(&(a.clone(), b.clone(), DependencyKind::Production)));
        assert_eq!(
            relationships
                .ordering()
                .direct_dependencies(&b)
                .unwrap()
                .count(),
            0,
            "shared relationship views exclude the structural root fallback"
        );
        assert!(
            pkg_graph
                .immediate_dependencies(&PackageNode::Workspace(b.clone()))
                .unwrap()
                .contains(&PackageNode::Root)
        );

        let nodes: HashSet<_> = pkg_graph
            .node_indices()
            .filter_map(|index| pkg_graph.get_package_by_index(index).cloned())
            .collect();
        assert_eq!(nodes.len(), 4);
        assert_eq!(
            pkg_graph.edges().len(),
            4,
            "root fallback and workspace relationships remain graph edges"
        );
        assert_eq!(
            pkg_graph.dependency_kind(
                &PackageNode::Workspace(PackageName::Root),
                &PackageNode::Workspace(a.clone()),
            ),
            Some(DependencyKind::Production)
        );
        assert_eq!(
            pkg_graph.immediate_dependencies(&PackageNode::Workspace(a.clone())),
            Some(
                [PackageNode::Workspace(b.clone())]
                    .iter()
                    .collect::<HashSet<_>>()
            )
        );
        assert_eq!(
            pkg_graph
                .immediate_dependencies_iter(&PackageNode::Workspace(a.clone()))
                .unwrap()
                .count(),
            1
        );
        assert_eq!(
            pkg_graph.immediate_ancestors(&PackageNode::Workspace(b.clone())),
            Some([PackageNode::Workspace(a)].iter().collect::<HashSet<_>>())
        );
    }

    #[derive(Debug)]
    struct MockLockfile {}
    impl turborepo_lockfiles::Lockfile for MockLockfile {
        fn resolve_package(
            &self,
            _workspace_path: &str,
            name: &str,
            _version: &str,
        ) -> std::result::Result<Option<turborepo_lockfiles::Package>, turborepo_lockfiles::Error>
        {
            Ok(match name {
                "a" => Some(turborepo_lockfiles::Package::new("key:a", "1")),
                "b" => Some(turborepo_lockfiles::Package::new("key:b", "1")),
                "c" => Some(turborepo_lockfiles::Package::new("key:c", "1")),
                _ => None,
            })
        }

        fn all_dependencies(
            &self,
            key: &str,
        ) -> std::result::Result<
            Option<std::borrow::Cow<'_, BTreeMap<String, String>>>,
            turborepo_lockfiles::Error,
        > {
            match key {
                "key:a" => Ok(Some(std::borrow::Cow::Owned(
                    [("c", "1")]
                        .iter()
                        .map(|(k, v)| (k.to_string(), v.to_string()))
                        .collect(),
                ))),
                "key:b" => Ok(Some(std::borrow::Cow::Owned(
                    [("c", "1")]
                        .iter()
                        .map(|(k, v)| (k.to_string(), v.to_string()))
                        .collect(),
                ))),
                "key:c" => Ok(None),
                _ => Ok(None),
            }
        }

        fn subgraph(
            &self,
            _workspace_packages: &[String],
            _packages: &[String],
        ) -> std::result::Result<Box<dyn Lockfile>, turborepo_lockfiles::Error> {
            unreachable!("lockfile pruning not necessary for package graph construction")
        }

        fn encode(&self) -> std::result::Result<Vec<u8>, turborepo_lockfiles::Error> {
            unreachable!("lockfile encoding not necessary for package graph construction")
        }

        fn global_change(&self, _other: &dyn Lockfile) -> bool {
            unreachable!("global change detection not necessary for package graph construction")
        }

        fn turbo_version(&self) -> Option<String> {
            None
        }
    }

    #[tokio::test]
    async fn test_lockfile_traversal() {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();
        let pkg_graph = PackageGraph::builder(
            &root,
            PackageJson::from_value(json!({ "name": "root" })).unwrap(),
        )
        .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
        .with_package_jsons(Some({
            let mut map = HashMap::new();
            map.insert(
                root.join_components(&["package_a", "package.json"]),
                PackageJson::from_value(json!({
                    "name": "foo",
                    "dependencies": {
                        "a": "1"
                    }
                }))
                .unwrap(),
            );
            map.insert(
                root.join_components(&["package_b", "package.json"]),
                PackageJson::from_value(json!({
                    "name": "bar",
                    "dependencies": {
                        "b": "1",
                    }
                }))
                .unwrap(),
            );
            map
        }))
        .with_lockfile(Some(Box::new(MockLockfile {})))
        .build()
        .await
        .unwrap();

        assert!(pkg_graph.validate().is_ok());
        let foo = PackageName::from("foo");
        let bar = PackageName::from("bar");

        let a = turborepo_lockfiles::Package::new("key:a", "1");
        let _b = turborepo_lockfiles::Package::new("key:b", "1");
        let _c = turborepo_lockfiles::Package::new("key:c", "1");

        let identities = pkg_graph.external_package_identities();
        assert_eq!(
            identities
                .iter()
                .map(|identity| (identity.key(), identity.version()))
                .collect::<HashSet<_>>(),
            HashSet::from([("key:a", "1"), ("key:b", "1"), ("key:c", "1")])
        );

        let a_dependents = pkg_graph
            .internal_dependencies_for_external_dependency(&a)
            .expect("a should have dependents");
        assert!(a_dependents.contains(&PackageNode::Workspace(foo.clone())));
        assert!(!a_dependents.contains(&PackageNode::Workspace(bar.clone())));

        let c_dependents = pkg_graph
            .internal_dependencies_for_external_identity(&ExternalPackageIdentity::new(
                "key:c", "1",
            ))
            .expect("c should have dependents");
        assert!(c_dependents.contains(&PackageNode::Workspace(foo.clone())));
        assert!(c_dependents.contains(&PackageNode::Workspace(bar.clone())));

        let foo_identities = pkg_graph.external_package_identities_for_packages([&foo]);
        assert_eq!(
            foo_identities
                .iter()
                .map(|identity| (identity.key(), identity.version()))
                .collect::<Vec<_>>(),
            vec![("key:a", "1"), ("key:c", "1")]
        );
        let bar_identities = pkg_graph.external_package_identities_for_packages([&bar]);
        assert_eq!(
            bar_identities
                .iter()
                .map(|identity| identity.key())
                .collect::<HashSet<_>>(),
            HashSet::from(["key:b", "key:c"])
        );
    }

    #[tokio::test]
    async fn required_external_peer_declarations_preserve_required_external_manifest_entries() {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();
        let pkg_graph = PackageGraph::builder(
            &root,
            PackageJson::from_value(json!({ "name": "root" })).unwrap(),
        )
        .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
        .with_package_jsons(Some(HashMap::from([
            (
                root.join_components(&["packages", "app", "package.json"]),
                PackageJson::from_value(json!({
                    "name": "app",
                    "dependencies": {
                        "declared-twice": "1.0.0"
                    },
                    "peerDependencies": {
                        "external-peer": "^1.0.0",
                        "react-legacy": "npm:react@^18.0.0",
                        "optional-peer": "^2.0.0",
                        "declared-twice": "^2.0.0",
                        "workspace-peer": "^2.0.0"
                    },
                    "peerDependenciesMeta": {
                        "optional-peer": { "optional": true }
                    }
                }))
                .unwrap(),
            ),
            (
                root.join_components(&["packages", "workspace-peer", "package.json"]),
                PackageJson::from_value(json!({
                    "name": "workspace-peer",
                    "version": "1.0.0"
                }))
                .unwrap(),
            ),
        ])))
        .build()
        .await
        .unwrap();

        let declarations = pkg_graph
            .required_external_peer_declarations(&PackageName::from("app"))
            .collect::<BTreeMap<_, _>>();

        assert_eq!(
            declarations,
            BTreeMap::from([
                ("declared-twice", "^2.0.0"),
                ("external-peer", "^1.0.0"),
                ("react-legacy", "npm:react@^18.0.0"),
            ])
        );
    }

    #[tokio::test]
    async fn external_dependency_reverse_index_is_lazy_and_cached() {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();
        let mut package_jsons = HashMap::new();
        for index in 0..64 {
            package_jsons.insert(
                root.join_components(&[&format!("package_{index}"), "package.json"]),
                PackageJson::from_value(json!({
                    "name": format!("pkg-{index}"),
                    "dependencies": { "a": "1" }
                }))
                .unwrap(),
            );
        }
        let pkg_graph = PackageGraph::builder(
            &root,
            PackageJson::from_value(json!({ "name": "root" })).unwrap(),
        )
        .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
        .with_package_jsons(Some(package_jsons))
        .with_lockfile(Some(Box::new(MockLockfile {})))
        .build()
        .await
        .unwrap();

        let start = std::time::Instant::now();
        let first = pkg_graph
            .internal_dependencies_for_external_dependency(&turborepo_lockfiles::Package::new(
                "key:a", "1",
            ))
            .expect("reverse index should resolve key:a");
        let first_elapsed = start.elapsed();
        assert!(first.len() >= 64);

        let start = std::time::Instant::now();
        let second = pkg_graph
            .internal_dependencies_for_external_dependency(&turborepo_lockfiles::Package::new(
                "key:a", "1",
            ))
            .expect("cached reverse index should resolve key:a");
        let second_elapsed = start.elapsed();

        assert!(Arc::ptr_eq(&first, &second));
        assert!(
            second_elapsed * 10 < first_elapsed.max(std::time::Duration::from_micros(50)),
            "cached reverse-index lookup should be much cheaper than the first build \
             (first={first_elapsed:?}, second={second_elapsed:?})"
        );
        assert!(
            first_elapsed < std::time::Duration::from_secs(2),
            "reverse-index build took too long: {first_elapsed:?}"
        );
    }

    #[test]
    fn external_package_identity_equality_ignores_human_name() {
        let left = ExternalPackageIdentity::new("key:a", "1").with_human_name("a@1");
        let right = ExternalPackageIdentity::new("key:a", "1");
        assert_eq!(left, right);
        assert_eq!(left.display_name(), "a@1");
        assert_eq!(right.display_name(), "key:a");
    }

    #[tokio::test]
    async fn javascript_resolution_distinguishes_resolved_empty_from_unavailable() {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();
        let root_package = || PackageJson::from_value(json!({ "name": "root" })).unwrap();

        let resolved = PackageGraph::builder(&root, root_package())
            .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
            .with_lockfile(Some(Box::new(MockLockfile {})))
            .build()
            .await
            .unwrap();
        let resolved_generation = resolved
            .external_resolution_generation()
            .expect("resolved generation should be retained");
        let resolved_domain = &resolved_generation.domains()[0];
        assert_eq!(
            resolved_domain.definition_sources()[0].as_str(),
            "package-lock.json"
        );
        let crate::external_resolution::ExternalResolutionData::Resolved {
            completeness,
            packages,
        } = resolved_domain.data()
        else {
            panic!("expected resolved terminal data")
        };
        assert_eq!(
            completeness,
            &crate::external_resolution::ResolutionCompleteness::Complete
        );
        assert_eq!(packages.len(), 1);
        assert_eq!(packages[0].package(), ROOT_PKG_NAME);
        assert!(packages[0].identities().is_empty());
        assert!(packages[0].fingerprint().is_some());
        assert!(
            resolved
                .external_package_identities_for_packages([&PackageName::Root])
                .is_empty()
        );

        let unavailable = PackageGraph::builder(&root, root_package())
            .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
            .build()
            .await
            .unwrap();
        let unavailable_generation = unavailable
            .external_resolution_generation()
            .expect("unavailable generation should be retained");
        let crate::external_resolution::ExternalResolutionData::Unavailable(reason) =
            unavailable_generation.domains()[0].data()
        else {
            panic!("expected unavailable terminal data")
        };
        assert_eq!(reason.code(), "lockfile-unavailable");
        assert!(unavailable.external_resolution_fallback_inputs().is_some());

        let fallback = unavailable
            .external_resolution_fallback_inputs()
            .expect("unavailable JS resolution should expose a global file fallback");
        assert!(
            fallback
                .iter()
                .any(|path| path.file_name() == Some("package.json"))
        );
        assert!(
            resolved.external_resolution_fallback_inputs().is_none(),
            "resolved domains must not use the global file fallback"
        );
    }

    /// A contributor with an open toolchain id whose full discovery reports
    /// an external-resolution domain that is unavailable or partial. A loaded
    /// member must carry a consumer-scoped fallback fingerprint — hashed from
    /// the domain's declared fallback inputs — so a JavaScript package hashing
    /// a commandless native transit task invalidates when the native files
    /// change, while the repo-wide hash stays unperturbed: a native domain's
    /// availability must not move an unrelated task's hash.
    struct FallbackDomainContributor {
        root: AbsoluteSystemPathBuf,
        /// What full discovery reports for the domain.
        full: FullDomainData,
    }

    /// The terminal data an observation reports for the test domain.
    #[derive(Clone, Copy)]
    enum FullDomainData {
        Resolved,
        Unavailable(&'static str),
        Partial,
    }

    impl crate::toolchain::RepositoryContributor for FallbackDomainContributor {
        fn id(&self) -> crate::toolchain::ToolchainId {
            crate::toolchain::ToolchainId::new("fallback-native")
        }

        fn discover_packages(&self) -> crate::toolchain::DiscoverPackagesFuture<'_> {
            let observation = self.observation(self.full);
            Box::pin(async move { Ok(observation) })
        }

        fn discover_package_scopes(&self) -> crate::toolchain::DiscoverPackageScopesFuture<'_> {
            let scope = crate::toolchain::DiscoveredPackageScope::new(
                Some("native-pkg".to_string()),
                self.root.join_components(&["native", "manifest"]),
            );
            let root = self.root.clone();
            Box::pin(async move {
                Ok(crate::toolchain::DiscoveredPackageScopes::new(
                    vec![scope],
                    vec![crate::toolchain::WorkspaceRoot::new(
                        "fallback-native",
                        root,
                    )],
                ))
            })
        }
    }

    impl FallbackDomainContributor {
        fn observation(&self, data: FullDomainData) -> crate::toolchain::DiscoveredPackages {
            use crate::external_resolution::{
                ExternalResolutionData, ExternalResolutionDomain, ExternalResolutionDomainId,
                ResolutionIncompleteReason, ResolutionUnavailableReason,
            };

            let package = crate::toolchain::DiscoveredPackage::package(
                Some("native-pkg".to_string()),
                self.root.join_components(&["native", "manifest"]),
            )
            .with_native_relationships(Vec::new());
            let lock: AnchoredSystemPathBuf =
                AnchoredSystemPathBuf::new(&self.root, self.root.join_component("native"))
                    .unwrap()
                    .join_component("manifest.lock");
            let data = match data {
                FullDomainData::Unavailable(code) => ExternalResolutionData::Unavailable(
                    ResolutionUnavailableReason::new(code, "this domain could not be resolved"),
                ),
                FullDomainData::Partial => ExternalResolutionData::Resolved {
                    completeness: crate::external_resolution::ResolutionCompleteness::Partial(
                        ResolutionIncompleteReason::new(
                            "native-partial",
                            "the native lockfile resolved only partially",
                        ),
                    ),
                    packages: vec![crate::external_resolution::PackageResolution::new(
                        "native-pkg",
                        Vec::new(),
                    )],
                },
                FullDomainData::Resolved => ExternalResolutionData::Resolved {
                    completeness: crate::external_resolution::ResolutionCompleteness::Complete,
                    packages: vec![crate::external_resolution::PackageResolution::new(
                        "native-pkg",
                        Vec::new(),
                    )],
                },
            };
            // An open domain id: core reserves only the JavaScript domain,
            // and this test contributes a custom one.
            let domain = ExternalResolutionDomain::new(
                ExternalResolutionDomainId::new("fallback-native"),
                crate::toolchain::ToolchainId::new("fallback-native"),
                AnchoredSystemPathBuf::default(),
                ["native-pkg".to_string()],
                [lock],
                data,
            );
            crate::toolchain::DiscoveredPackages::new(
                vec![package],
                vec![crate::toolchain::WorkspaceRoot::new(
                    "fallback-native",
                    self.root.clone(),
                )],
            )
            .with_external_resolution(domain)
        }
    }

    /// The inventory graph carries the native scope as exact identity with no
    /// resolution claims: an inventory is scope metadata, never a pretend
    /// catalogue of authoritative facts.
    #[tokio::test]
    async fn inventory_scope_makes_no_resolution_claims() {
        let tempdir = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tempdir.path()).unwrap();
        fs::create_dir_all(root.join_component("native")).unwrap();
        fs::write(
            root.join_components(&["native", "manifest.lock"]),
            b"lock-v1",
        )
        .unwrap();

        let lazy = PackageGraph::builder(
            &root,
            PackageJson::from_value(json!({ "name": "root" })).unwrap(),
        )
        .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
        .with_contributor(Arc::new(FallbackDomainContributor {
            root: root.clone(),
            full: FullDomainData::Resolved,
        }))
        .build_lazy()
        .await
        .unwrap();
        let graph = lazy.graph();

        assert_eq!(
            graph.unloaded_scope_owner(&PackageName::from("native-pkg")),
            Some(&crate::toolchain::ToolchainId::new("fallback-native"))
        );
        let states = graph.package_resolution_states();
        assert!(
            matches!(
                states.get("native-pkg"),
                Some(PackageResolutionState::NotApplicable) | None
            ),
            "an inventory-only scope claims no resolution state; got {:?}",
            states.get("native-pkg")
        );
        let global_fallback = graph.external_resolution_fallback_inputs();
        assert!(
            global_fallback.as_ref().is_none_or(|paths| {
                !paths
                    .iter()
                    .any(|path| path.file_name() == Some("manifest.lock"))
            }),
            "an inventory-only scope contributes no fallback inputs; got {global_fallback:?}"
        );
    }

    /// A loaded toolchain whose full discovery still cannot resolve its
    /// domain (an invalid native lockfile) must route the failure
    /// per-consumer — the member carries the conservative fingerprint — so
    /// the domain's availability cannot move an unrelated JavaScript task's
    /// hash. The core JavaScript lockfile domain, attempted and failed in the
    /// same graph, keeps its historical behavior: no member fingerprint and
    /// the global file fallback.
    #[tokio::test]
    async fn loaded_unavailable_native_domain_is_routed_per_consumer() {
        let tempdir = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tempdir.path()).unwrap();
        fs::create_dir_all(root.join_component("native")).unwrap();
        fs::write(
            root.join_components(&["native", "manifest.lock"]),
            b"lock-v1",
        )
        .unwrap();

        let (_inventory, mut plan) = PackageGraph::builder(
            &root,
            PackageJson::from_value(json!({ "name": "root" })).unwrap(),
        )
        .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
        .with_contributor(Arc::new(FallbackDomainContributor {
            root: root.clone(),
            full: FullDomainData::Unavailable("native-lockfile-invalid"),
        }))
        .build_lazy()
        .await
        .unwrap()
        .into_parts();

        let native: HashSet<crate::toolchain::ToolchainId> =
            std::iter::once(crate::toolchain::ToolchainId::new("fallback-native")).collect();
        let loaded = plan.load(&native).await.unwrap();
        let loaded_states = loaded.package_resolution_states();

        // The contributor-supplied domain's member carries the conservative
        // fingerprint, never a stable empty one.
        match loaded_states.get("native-pkg") {
            Some(PackageResolutionState::Unavailable { fallback, .. }) => assert!(
                fallback.is_some(),
                "a contributor-supplied unavailable domain contributes a per-consumer fingerprint"
            ),
            other => panic!("expected an unavailable state, got {other:?}"),
        }
        // The core lockfile domain keeps its historical semantics: no member
        // fingerprint, delivered globally instead.
        match loaded_states.get(ROOT_PKG_NAME) {
            Some(PackageResolutionState::Unavailable { fallback, .. }) => assert!(
                fallback.is_none(),
                "the core lockfile domain must not change behavior"
            ),
            other => panic!("expected an unavailable state, got {other:?}"),
        }
        // The repo-wide fallback contains the core domain's inputs but never
        // the contributor-supplied domain's.
        let global_fallback = loaded.external_resolution_fallback_inputs();
        assert!(
            global_fallback.as_ref().is_some_and(|paths| {
                paths
                    .iter()
                    .any(|path| path.file_name() == Some("package.json"))
                    && !paths
                        .iter()
                        .any(|path| path.file_name() == Some("manifest.lock"))
            }),
            "the global fallback keeps the core lockfile inputs and excludes the \
             contributor-supplied domain; got {global_fallback:?}"
        );
    }

    /// A loaded toolchain whose full discovery resolves its domain only
    /// partially must route the partial fallback per-consumer too: the
    /// member's fingerprint combines its partial exact resolution with the
    /// declared fallback files, and the domain contributes nothing to the
    /// repo-wide hash — so an unrelated co-selected JavaScript task's hash is
    /// unaffected while consumers of the member see lock/source changes.
    /// Partial cache eligibility is unchanged: still not eligible.
    #[tokio::test]
    async fn loaded_partial_native_domain_is_routed_per_consumer() {
        let tempdir = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tempdir.path()).unwrap();
        let lockfile = root.join_components(&["native", "manifest.lock"]);
        fs::create_dir_all(root.join_component("native")).unwrap();
        fs::write(&lockfile, b"lock-v1").unwrap();

        let build_and_load = || async {
            let (_inventory, mut plan) = PackageGraph::builder(
                &root,
                PackageJson::from_value(json!({ "name": "root" })).unwrap(),
            )
            .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
            .with_contributor(Arc::new(FallbackDomainContributor {
                root: root.clone(),
                full: FullDomainData::Partial,
            }))
            .build_lazy()
            .await
            .unwrap()
            .into_parts();
            let native: HashSet<crate::toolchain::ToolchainId> =
                std::iter::once(crate::toolchain::ToolchainId::new("fallback-native")).collect();
            plan.load(&native).await.unwrap()
        };

        let loaded = build_and_load().await;
        let states = loaded.package_resolution_states();
        let state = states
            .get("native-pkg")
            .expect("the partial domain's member claims a state");
        let first = match state {
            PackageResolutionState::Resolved {
                completeness: crate::external_resolution::ResolutionCompleteness::Partial(reason),
                fingerprint,
            } => {
                assert_eq!(reason.code(), "native-partial");
                assert!(
                    !fingerprint.as_str().is_empty(),
                    "the member combines its partial exact fingerprint with the fallback"
                );
                assert!(
                    !state.cache_eligible(),
                    "partial resolution stays cache-ineligible"
                );
                fingerprint.clone()
            }
            other => panic!("expected a partial resolved state, got {other:?}"),
        };
        // No global contribution: the core lockfile inputs stay, the
        // contributor-supplied partial domain's never appear.
        let global_fallback = loaded.external_resolution_fallback_inputs();
        assert!(
            global_fallback.as_ref().is_none_or(|paths| {
                paths
                    .iter()
                    .any(|path| path.file_name() == Some("package.json"))
                    && !paths
                        .iter()
                        .any(|path| path.file_name() == Some("manifest.lock"))
            }),
            "the global fallback keeps the core lockfile inputs and excludes the \
             contributor-supplied partial domain; got {global_fallback:?}"
        );

        // The member hash tracks the fallback files: a changed lockfile
        // changes what every consumer of this member hashes.
        fs::write(&lockfile, b"lock-v2").unwrap();
        let loaded = build_and_load().await;
        let states = loaded.package_resolution_states();
        match states.get("native-pkg") {
            Some(PackageResolutionState::Resolved { fingerprint, .. }) => assert_ne!(
                first.as_str(),
                fingerprint.as_str(),
                "a changed fallback input must change the member fingerprint"
            ),
            other => panic!("expected a partial resolved state, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_circular_dependency() {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();
        let pkg_graph = PackageGraph::builder(
            &root,
            PackageJson::from_value(json!({ "name": "root" })).unwrap(),
        )
        .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
        .with_package_jsons(Some({
            let mut map = HashMap::new();
            map.insert(
                root.join_components(&["package_a", "package.json"]),
                PackageJson::from_value(json!({
                    "name": "foo",
                    "dependencies": {
                        "bar": "*"
                    }
                }))
                .unwrap(),
            );
            map.insert(
                root.join_components(&["package_b", "package.json"]),
                PackageJson::from_value(json!({
                    "name": "bar",
                    "dependencies": {
                        "baz": "*",
                    }
                }))
                .unwrap(),
            );
            map.insert(
                root.join_components(&["package_c", "package.json"]),
                PackageJson::from_value(json!({
                    "name": "baz",
                    "dependencies": {
                        "foo": "*",
                    }
                }))
                .unwrap(),
            );
            map
        }))
        .with_lockfile(Some(Box::new(MockLockfile {})))
        .build()
        .await
        .unwrap();

        // Package graph cycles are intentionally allowed (#2559) — only task
        // graph cycles block execution (checked in the engine builder).
        assert!(pkg_graph.validate().is_ok());

        let foo_node = PackageNode::Workspace("foo".into());
        let bar_node = PackageNode::Workspace("bar".into());
        let baz_node = PackageNode::Workspace("baz".into());

        // transitive_closure starting from any cycle member includes all members
        let closure = pkg_graph.transitive_closure(Some(&foo_node));
        assert!(
            closure.contains(&foo_node)
                && closure.contains(&bar_node)
                && closure.contains(&baz_node),
            "transitive_closure on a cycle member should include all cycle members: {closure:?}"
        );

        // dependencies of a cycle member includes the other cycle members
        let deps = pkg_graph.dependencies(&foo_node);
        assert!(
            deps.contains(&bar_node) && deps.contains(&baz_node),
            "dependencies on a cycle member should include other cycle members: {deps:?}"
        );

        // ancestors of a cycle member includes the other cycle members
        let anc = pkg_graph.ancestors(&foo_node);
        assert!(
            anc.contains(&bar_node) && anc.contains(&baz_node),
            "ancestors on a cycle member should include other cycle members: {anc:?}"
        );
    }

    #[tokio::test]
    async fn test_self_dependency() {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();
        let pkg_graph = PackageGraph::builder(
            &root,
            PackageJson::from_value(json!({ "name": "root" })).unwrap(),
        )
        .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
        .with_package_jsons(Some({
            let mut map = HashMap::new();
            map.insert(
                root.join_component("package_a"),
                PackageJson::from_value(json!({
                    "name": "foo",
                    "dependencies": {
                        "foo": "*"
                    }
                }))
                .unwrap(),
            );
            map
        }))
        .with_lockfile(Some(Box::new(MockLockfile {})))
        .build()
        .await
        .unwrap();

        // Package graph self-dependencies are intentionally allowed (#2559) —
        // if this causes a task-level cycle it will be caught by the engine
        // builder.
        assert!(pkg_graph.validate().is_ok());

        let foo_node = PackageNode::Workspace("foo".into());

        // Self-dep doesn't cause infinite loops in traversal methods
        let closure = pkg_graph.transitive_closure(Some(&foo_node));
        assert!(
            closure.contains(&foo_node),
            "transitive_closure on self-dep should include the package itself: {closure:?}"
        );

        let deps = pkg_graph.dependencies(&foo_node);
        assert!(
            !deps.contains(&foo_node),
            "dependencies() excludes the node itself: {deps:?}"
        );

        let anc = pkg_graph.ancestors(&foo_node);
        assert!(
            !anc.contains(&foo_node),
            "ancestors() excludes the node itself: {anc:?}"
        );
    }

    #[tokio::test]
    async fn test_find_cycles_simple() {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();
        let pkg_graph = PackageGraph::builder(
            &root,
            PackageJson::from_value(json!({ "name": "root" })).unwrap(),
        )
        .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
        .with_package_jsons(Some({
            let mut map = HashMap::new();
            map.insert(
                root.join_components(&["package_a", "package.json"]),
                PackageJson::from_value(json!({
                    "name": "foo",
                    "dependencies": { "bar": "*" }
                }))
                .unwrap(),
            );
            map.insert(
                root.join_components(&["package_b", "package.json"]),
                PackageJson::from_value(json!({
                    "name": "bar",
                    "dependencies": { "baz": "*" }
                }))
                .unwrap(),
            );
            map.insert(
                root.join_components(&["package_c", "package.json"]),
                PackageJson::from_value(json!({
                    "name": "baz",
                    "dependencies": { "foo": "*" }
                }))
                .unwrap(),
            );
            map
        }))
        .with_lockfile(Some(Box::new(MockLockfile {})))
        .build()
        .await
        .unwrap();

        let cycles = pkg_graph.find_cycles();
        assert_eq!(cycles.len(), 1, "expected exactly one cycle: {cycles:?}");

        let cycle = &cycles[0];
        assert_eq!(cycle.len(), 3, "cycle should contain 3 packages: {cycle:?}");
        // Rotated so lexicographically smallest name comes first
        assert_eq!(cycle[0], PackageName::from("bar"));
        let members: HashSet<_> = cycle.iter().collect();
        assert!(members.contains(&PackageName::from("foo")));
        assert!(members.contains(&PackageName::from("bar")));
        assert!(members.contains(&PackageName::from("baz")));
    }

    #[tokio::test]
    async fn test_find_cycles_two_independent() {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();
        let pkg_graph = PackageGraph::builder(
            &root,
            PackageJson::from_value(json!({ "name": "root" })).unwrap(),
        )
        .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
        .with_package_jsons(Some({
            let mut map = HashMap::new();
            // Cycle 1: a -> b -> a
            map.insert(
                root.join_components(&["package_a", "package.json"]),
                PackageJson::from_value(json!({
                    "name": "a",
                    "dependencies": { "b": "*" }
                }))
                .unwrap(),
            );
            map.insert(
                root.join_components(&["package_b", "package.json"]),
                PackageJson::from_value(json!({
                    "name": "b",
                    "dependencies": { "a": "*" }
                }))
                .unwrap(),
            );
            // Cycle 2: x -> y -> x
            map.insert(
                root.join_components(&["package_x", "package.json"]),
                PackageJson::from_value(json!({
                    "name": "x",
                    "dependencies": { "y": "*" }
                }))
                .unwrap(),
            );
            map.insert(
                root.join_components(&["package_y", "package.json"]),
                PackageJson::from_value(json!({
                    "name": "y",
                    "dependencies": { "x": "*" }
                }))
                .unwrap(),
            );
            map
        }))
        .with_lockfile(Some(Box::new(MockLockfile {})))
        .build()
        .await
        .unwrap();

        let cycles = pkg_graph.find_cycles();
        assert_eq!(
            cycles.len(),
            2,
            "expected two independent cycles: {cycles:?}"
        );

        // Sorted by first element: "a" < "x"
        let first_members: HashSet<_> = cycles[0].iter().collect();
        assert!(first_members.contains(&PackageName::from("a")));
        assert!(first_members.contains(&PackageName::from("b")));

        let second_members: HashSet<_> = cycles[1].iter().collect();
        assert!(second_members.contains(&PackageName::from("x")));
        assert!(second_members.contains(&PackageName::from("y")));
    }

    #[tokio::test]
    async fn test_find_cycles_self_dep_excluded() {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();
        let pkg_graph = PackageGraph::builder(
            &root,
            PackageJson::from_value(json!({ "name": "root" })).unwrap(),
        )
        .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
        .with_package_jsons(Some({
            let mut map = HashMap::new();
            map.insert(
                root.join_component("package_a"),
                PackageJson::from_value(json!({
                    "name": "foo",
                    "dependencies": { "foo": "*" }
                }))
                .unwrap(),
            );
            map
        }))
        .with_lockfile(Some(Box::new(MockLockfile {})))
        .build()
        .await
        .unwrap();

        let cycles = pkg_graph.find_cycles();
        assert!(
            cycles.is_empty(),
            "self-dependency should not produce a cycle: {cycles:?}"
        );
    }

    #[tokio::test]
    async fn test_find_cycles_no_cycles() {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();
        let pkg_graph = PackageGraph::builder(
            &root,
            PackageJson::from_value(json!({ "name": "root" })).unwrap(),
        )
        .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
        .with_package_jsons(Some({
            let mut map = HashMap::new();
            map.insert(
                root.join_component("package_a"),
                PackageJson::from_value(json!({
                    "name": "a",
                    "dependencies": { "b": "*" }
                }))
                .unwrap(),
            );
            map.insert(
                root.join_component("package_b"),
                PackageJson::from_value(json!({ "name": "b" })).unwrap(),
            );
            map
        }))
        .with_lockfile(Some(Box::new(MockLockfile {})))
        .build()
        .await
        .unwrap();

        let cycles = pkg_graph.find_cycles();
        assert!(
            cycles.is_empty(),
            "acyclic graph should produce no cycles: {cycles:?}"
        );
    }

    #[tokio::test]
    async fn test_find_cycles_complex_scc() {
        // a -> b -> c -> a and b -> d -> c creates one large SCC {a, b, c, d}
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();
        let pkg_graph = PackageGraph::builder(
            &root,
            PackageJson::from_value(json!({ "name": "root" })).unwrap(),
        )
        .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
        .with_package_jsons(Some({
            let mut map = HashMap::new();
            map.insert(
                root.join_components(&["package_a", "package.json"]),
                PackageJson::from_value(json!({
                    "name": "a",
                    "dependencies": { "b": "*" }
                }))
                .unwrap(),
            );
            map.insert(
                root.join_components(&["package_b", "package.json"]),
                PackageJson::from_value(json!({
                    "name": "b",
                    "dependencies": { "c": "*", "d": "*" }
                }))
                .unwrap(),
            );
            map.insert(
                root.join_components(&["package_c", "package.json"]),
                PackageJson::from_value(json!({
                    "name": "c",
                    "dependencies": { "a": "*" }
                }))
                .unwrap(),
            );
            map.insert(
                root.join_components(&["package_d", "package.json"]),
                PackageJson::from_value(json!({
                    "name": "d",
                    "dependencies": { "c": "*" }
                }))
                .unwrap(),
            );
            map
        }))
        .with_lockfile(Some(Box::new(MockLockfile {})))
        .build()
        .await
        .unwrap();

        let cycles = pkg_graph.find_cycles();
        assert_eq!(
            cycles.len(),
            1,
            "overlapping cycles should form one SCC: {cycles:?}"
        );

        // The traced path covers a representative cycle within the SCC.
        // It must contain at least 2 members (it's a cycle) and all members
        // must be from the SCC.
        let all_scc_members: HashSet<PackageName> = ["a", "b", "c", "d"]
            .iter()
            .map(|s| PackageName::from(*s))
            .collect();
        let traced: HashSet<_> = cycles[0].iter().cloned().collect();
        assert!(
            traced.len() >= 2,
            "traced cycle should have at least 2 members: {traced:?}"
        );
        assert!(
            traced.is_subset(&all_scc_members),
            "all traced members should be in the SCC: {traced:?}"
        );
        // First element is lexicographic min of traced members
        let min_traced = traced.iter().min().unwrap();
        assert_eq!(&cycles[0][0], min_traced);
    }

    fn write_cargo_workspace_fixture(root: &AbsoluteSystemPathBuf) {
        let write = |rel: &[&str], contents: &str| {
            let path = root.join_components(rel);
            std::fs::create_dir_all(path.parent().unwrap().as_std_path()).unwrap();
            std::fs::write(path.as_std_path(), contents).unwrap();
        };
        write(
            &["Cargo.toml"],
            "[workspace]\nmembers = [\"rust/*\"]\nresolver = \"2\"\n\n[workspace.metadata]\nname \
             = \"acme\"\n",
        );
        write(
            &["rust", "app", "Cargo.toml"],
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \
             \"2021\"\n\n[dependencies]\nlib-a = { path = \"../lib-a\" }\n",
        );
        write(&["rust", "app", "src", "main.rs"], "fn main() {}\n");
        write(
            &["rust", "lib-a", "Cargo.toml"],
            "[package]\nname = \"lib-a\"\nversion = \"0.1.0\"\nedition = \
             \"2021\"\n\n[dependencies]\nlib-b = { path = \"../lib-b\" }\n",
        );
        write(&["rust", "lib-a", "src", "lib.rs"], "");
        write(
            &["rust", "lib-b", "Cargo.toml"],
            "[package]\nname = \"lib-b\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        write(&["rust", "lib-b", "src", "lib.rs"], "");
        write(
            &["Cargo.lock"],
            r#"version = 4

[[package]]
name = "app"
version = "0.1.0"
dependencies = ["lib-a"]

[[package]]
name = "lib-a"
version = "0.1.0"
dependencies = ["lib-b"]

[[package]]
name = "lib-b"
version = "0.1.0"
"#,
        );
    }

    fn canonical_tempdir() -> (tempfile::TempDir, AbsoluteSystemPathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        // dunce: `cargo metadata` reports plain (non-verbatim) paths on
        // Windows, so the fixture root must be plain too.
        let root = AbsoluteSystemPathBuf::new(
            dunce::canonicalize(tmp.path())
                .unwrap()
                .to_string_lossy()
                .to_string(),
        )
        .unwrap();
        (tmp, root)
    }

    /// Crates from a registered Cargo toolchain join the graph alongside JS
    /// packages: crate->crate edges come from Cargo path dependencies, the
    /// synthetic `cargo` workspace package depends on every crate, and the
    /// JS lockfile closure of the root package is untouched by the Cargo
    /// packages (the workspace package shares the repo-root directory with
    /// the root package, which previously made closure attribution
    /// nondeterministic).
    #[tokio::test(flavor = "multi_thread")]
    async fn test_cargo_toolchain_packages_in_graph() {
        let (_tmp, root) = canonical_tempdir();
        write_cargo_workspace_fixture(&root);

        // Several iterations: the closure-attribution regression this guards
        // was decided by HashMap iteration order, roughly a coin flip per
        // process/build.
        let mut expected_cargo_fingerprints = None;
        for iteration in 0..8 {
            let _defer_resolution = iteration % 2 == 1;
            let pkg_graph = PackageGraph::builder(
                &root,
                PackageJson::from_value(json!({ "name": "root", "dependencies": { "a": "1" } }))
                    .unwrap(),
            )
            .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
            .with_package_jsons(Some({
                let mut map = HashMap::new();
                map.insert(
                    root.join_components(&["js-pkg", "package.json"]),
                    PackageJson::from_value(json!({ "name": "js-pkg" })).unwrap(),
                );
                map
            }))
            .with_lockfile(Some(Box::new(MockLockfile {})))
            .with_bootstrap_registry(&crate::bootstrap::Registry::new([
                crate::toolchain::ToolchainId::RUST,
            ]))
            .build()
            .await
            .unwrap();

            assert!(pkg_graph.validate().is_ok());
            assert!(
                pkg_graph
                    .package_task_contexts()
                    .all(|context| { pkg_graph.package_task_context(context.package()).is_some() })
            );

            let app_name = PackageName::from("app");
            assert_eq!(
                pkg_graph.package_task_context(&app_name).unwrap().package(),
                &app_name
            );

            // All packages are present with knowledge-backed provenance.
            assert_eq!(
                pkg_graph.package_toolchain(&PackageName::from("app")),
                Some(&crate::toolchain::ToolchainId::RUST)
            );
            assert_eq!(
                pkg_graph.package_toolchain(&PackageName::from("js-pkg")),
                Some(&crate::toolchain::ToolchainId::JAVASCRIPT)
            );
            assert_eq!(
                pkg_graph.package_toolchain(&PackageName::from("acme")),
                Some(&crate::toolchain::ToolchainId::RUST)
            );

            let discovery = pkg_graph.repository_discovery_snapshot();
            assert!(discovery.scopes.iter().any(|scope| {
                scope.name == PackageName::from("js-pkg")
                    && scope.toolchain == crate::toolchain::ToolchainId::JAVASCRIPT
                    && scope.manifest_path.ends_with("js-pkg/package.json")
                    && scope.tasks.is_empty()
            }));
            assert!(discovery.scopes.iter().any(|scope| {
                scope.name == PackageName::from("app")
                    && scope.toolchain == crate::toolchain::ToolchainId::RUST
                    && scope.manifest_path.ends_with("rust/app/Cargo.toml")
                    && scope.tasks.contains(&"build".to_string())
            }));
            assert!(discovery.workspace_roots.iter().any(|workspace_root| {
                workspace_root.toolchain == crate::toolchain::ToolchainId::JAVASCRIPT
                    && workspace_root.kind == "npm"
                    && workspace_root.path == root
            }));
            assert!(discovery.workspace_roots.iter().any(|workspace_root| {
                workspace_root.toolchain == crate::toolchain::ToolchainId::RUST
                    && workspace_root.kind == "cargo"
                    && workspace_root.path == root
            }));

            let knowledge = pkg_graph.repository_knowledge();
            let cargo_app = knowledge.scope("app").expect("Cargo crate is a package");
            assert_eq!(
                cargo_app.definition_path().to_unix().as_str(),
                "rust/app/Cargo.toml"
            );
            assert_eq!(cargo_app.toolchain(), &crate::toolchain::ToolchainId::RUST);
            assert_eq!(cargo_app.kind(), crate::knowledge::ScopeKind::Package);
            let cargo_app_view = pkg_graph
                .package_view(&PackageName::from("app"))
                .expect("Cargo contributes a real package");
            assert_eq!(cargo_app_view.kind(), PackageGraphNodeKind::Package);
            assert_eq!(
                cargo_app_view
                    .directory()
                    .map(|path| path.to_unix().to_string()),
                Some("rust/app".to_string())
            );
            assert_eq!(
                cargo_app_view
                    .definition_path()
                    .map(|path| path.to_unix().to_string()),
                Some("rust/app/Cargo.toml".to_string())
            );
            assert_eq!(
                cargo_app_view.toolchain(),
                Some(&crate::toolchain::ToolchainId::RUST)
            );
            let cargo_workspace = knowledge
                .scope("acme")
                .expect("Cargo workspace compatibility package is an aggregate scope");
            assert_eq!(
                cargo_workspace.kind(),
                crate::knowledge::ScopeKind::Aggregate
            );
            assert_eq!(cargo_workspace.directory().to_unix().as_str(), "");
            assert_eq!(
                cargo_workspace.definition_path().to_unix().as_str(),
                "Cargo.toml"
            );
            assert_eq!(
                pkg_graph.package_dir(&PackageName::from("acme")),
                Some(cargo_workspace.directory())
            );
            let cargo_workspace_view = pkg_graph
                .node_view(&PackageNode::Workspace(PackageName::from("acme")))
                .expect("Cargo contributes an aggregate execution scope");
            assert_eq!(cargo_workspace_view.kind(), PackageGraphNodeKind::Aggregate);
            assert_eq!(
                cargo_workspace_view
                    .definition_path()
                    .map(|path| path.to_unix().to_string()),
                Some("Cargo.toml".to_string())
            );
            assert_eq!(
                cargo_workspace_view.toolchain(),
                Some(&crate::toolchain::ToolchainId::RUST)
            );

            // Crate path dependencies became graph edges.
            let app_deps = pkg_graph
                .immediate_dependencies(&PackageNode::Workspace(PackageName::from("app")))
                .unwrap();
            assert!(
                app_deps.contains(&PackageNode::Workspace(PackageName::from("lib-a"))),
                "app should depend on lib-a, got {app_deps:?}"
            );
            assert_eq!(
                pkg_graph
                    .ordering_relationships()
                    .direct_dependencies(&PackageName::from("app"))
                    .map(|dependencies| dependencies.cloned().collect::<Vec<_>>()),
                Ok(vec![PackageName::from("lib-a")])
            );
            assert_eq!(
                pkg_graph
                    .hash_relationships()
                    .dependency_inputs(&PackageName::from("app")),
                Ok(vec![PackageName::from("lib-a"), PackageName::from("lib-b")]),
                "mixed repositories retain transitive native hash inputs"
            );
            let workspace_deps = pkg_graph
                .immediate_dependencies(&PackageNode::Workspace(PackageName::from("acme")))
                .unwrap();
            assert!(
                workspace_deps.contains(&PackageNode::Workspace(PackageName::from("app")))
                    && workspace_deps.contains(&PackageNode::Workspace(PackageName::from("lib-a"))),
                "workspace package should depend on every crate, got {workspace_deps:?}"
            );

            // The root's JS resolution identities are attributed to the root
            // package, not stolen by the Cargo workspace package sharing its
            // directory.
            let root_identities =
                pkg_graph.external_package_identities_for_packages([&PackageName::Root]);
            assert_eq!(
                root_identities
                    .iter()
                    .map(|identity| (identity.key(), identity.version()))
                    .collect::<Vec<_>>(),
                vec![("key:a", "1"), ("key:c", "1")],
            );
            // Cargo packages contribute identities through the Rust resolution
            // domain, never JS lockfile entries.

            let resolution = pkg_graph
                .external_resolution_generation()
                .expect("mixed repository should retain external resolution knowledge");
            assert_eq!(resolution.domains().len(), 2);
            let cargo_domain = resolution
                .domain(&crate::cargo::RESOLUTION_DOMAIN)
                .expect("Cargo should contribute one resolution domain");
            assert_eq!(
                resolution
                    .domain(&javascript::RESOLUTION_DOMAIN)
                    .unwrap()
                    .id(),
                &javascript::RESOLUTION_DOMAIN
            );
            assert_eq!(cargo_domain.definition_sources()[0].as_str(), "Cargo.lock");
            let crate::external_resolution::ExternalResolutionData::Resolved {
                completeness,
                packages,
            } = cargo_domain.data()
            else {
                panic!("Cargo resolution must be available")
            };
            assert_eq!(
                completeness,
                &crate::external_resolution::ResolutionCompleteness::Complete
            );
            let fingerprints = packages
                .iter()
                .map(|package| package.fingerprint().unwrap().clone())
                .collect::<Vec<_>>();
            if let Some(expected) = &expected_cargo_fingerprints {
                assert_eq!(&fingerprints, expected);
            } else {
                expected_cargo_fingerprints = Some(fingerprints);
            }
            assert_eq!(packages.len(), 4);
            for package in packages {
                assert!(
                    package
                        .identities()
                        .iter()
                        .any(|identity| identity.key() == "rustc"),
                    "{} must include the compiler identity",
                    package.package()
                );
                assert!(
                    package
                        .identities()
                        .iter()
                        .all(|identity| identity.key() == "rustc"),
                    "{} should only carry the compiler identity in this fixture, got {:?}",
                    package.package(),
                    package.identities()
                );
            }
        }
    }

    /// A pure Cargo workspace has no root package.json and no JavaScript
    /// package manager: the graph is built entirely from the Cargo toolchain,
    /// and `javascript()` reports none of its facts.
    #[tokio::test(flavor = "multi_thread")]
    async fn test_pure_cargo_workspace_has_no_javascript() {
        let (_tmp, root) = canonical_tempdir();
        write_cargo_workspace_fixture(&root);

        let mut pkg_graph = PackageGraph::builder_optional(&root, None)
            .with_bootstrap_registry(&crate::bootstrap::Registry::new([
                crate::toolchain::ToolchainId::RUST,
            ]))
            .build()
            .await
            .unwrap();

        assert!(pkg_graph.validate().is_ok());
        let resolution = pkg_graph
            .external_resolution_generation()
            .expect("pure Cargo repository should retain external resolution knowledge");
        assert_eq!(resolution.domains().len(), 1);
        assert_eq!(
            resolution.domains()[0].id(),
            &crate::cargo::RESOLUTION_DOMAIN
        );
        let states = pkg_graph.package_resolution_states();
        assert_eq!(states["//"], PackageResolutionState::NotApplicable);
        assert!(matches!(
            states["app"],
            PackageResolutionState::Resolved { .. }
        ));
        assert!(
            pkg_graph.relationship_projections.get().is_none(),
            "relationship projections must remain lazy for current consumers"
        );

        pkg_graph.remove_external_resolution_for_test();
        let missing_states = pkg_graph.package_resolution_states();
        assert_eq!(missing_states["//"], PackageResolutionState::NotApplicable);
        assert_eq!(missing_states["app"], PackageResolutionState::Missing);

        assert_eq!(
            pkg_graph
                .ordering_relationships()
                .direct_dependencies(&PackageName::Root)
                .map(|dependencies| dependencies.cloned().collect::<Vec<_>>()),
            Ok(Vec::new()),
            "pure Cargo recognizes the root Turbo namespace without JS edges"
        );
        assert!(pkg_graph.relationship_projections.get().is_some());
        let app = PackageName::from("app");
        let expected_dependencies = vec![PackageName::from("lib-a"), PackageName::from("lib-b")];
        assert_eq!(
            pkg_graph.hash_relationships().dependency_inputs(&app),
            Ok(expected_dependencies.clone()),
            "Cargo hash inputs include transitive path dependencies"
        );
        assert_eq!(
            pkg_graph
                .filtering_relationships()
                .transitive_dependencies(&app),
            Ok(expected_dependencies.clone())
        );
        let mut graph_dependencies: Vec<_> = pkg_graph
            .dependencies(&PackageNode::Workspace(app.clone()))
            .into_iter()
            .filter_map(|node| match node {
                PackageNode::Workspace(name) if name != &app => Some(name.clone()),
                PackageNode::Root | PackageNode::Workspace(_) => None,
            })
            .collect();
        graph_dependencies.sort();
        assert_eq!(graph_dependencies, expected_dependencies);
        assert_eq!(
            pkg_graph.prune_relationships().package_closure(
                std::slice::from_ref(&app),
                PruneDependencyMode::ProductionOnly,
            ),
            Ok(vec![
                PackageName::Root,
                PackageName::from("app"),
                PackageName::from("lib-a"),
                PackageName::from("lib-b"),
            ])
        );

        assert!(
            pkg_graph
                .repository_knowledge()
                .root_javascript_scope()
                .is_none(),
            "a pure Cargo repository has no root JavaScript execution scope"
        );
        assert!(!pkg_graph.has_root_javascript_scope());
        let root_context = pkg_graph
            .package_task_context(&PackageName::Root)
            .expect("pure Cargo still has a root Turbo task namespace");
        assert_eq!(root_context.package(), &PackageName::Root);
        assert_eq!(
            root_context.directory(),
            pkg_graph.repository_knowledge().repository_directory()
        );
        assert_eq!(root_context.kind(), PackageTaskContextKind::Root);
        assert_eq!(root_context.toolchain(), None);
        assert!(!root_context.task_contract().is_package_json_scope());
        assert_eq!(pkg_graph.package_definition_path(&PackageName::Root), None);
        assert_eq!(pkg_graph.package_toolchain(&PackageName::Root), None);
        assert!(
            pkg_graph
                .node_view(&PackageNode::Workspace(PackageName::Root))
                .is_none(),
            "the compatibility root workspace is not a JavaScript scope"
        );
        assert_eq!(
            pkg_graph
                .node_view(&PackageNode::Root)
                .map(|view| view.kind()),
            Some(PackageGraphNodeKind::GraphSentinel)
        );
        assert!(
            pkg_graph
                .node_views()
                .all(|(_, view)| view.kind() != PackageGraphNodeKind::RootJavaScript)
        );
        let scope_directories = pkg_graph
            .package_scope_directories()
            .map(|(name, directory)| (name, directory.to_owned()))
            .collect::<BTreeMap<_, _>>();
        assert!(!scope_directories.contains_key(&PackageName::Root));
        assert_eq!(
            scope_directories.get(&PackageName::from("acme")),
            Some(&AnchoredSystemPathBuf::try_from("").unwrap())
        );
        assert!(
            pkg_graph
                .repository_knowledge()
                .scope("acme")
                .is_some_and(|scope| scope.kind() == crate::knowledge::ScopeKind::Aggregate),
            "existing workspace-scoped Cargo behavior is represented as an aggregate"
        );

        // No JavaScript project: no package manager or root JavaScript scope.
        assert!(
            pkg_graph.javascript().package_manager().is_none(),
            "a pure Cargo workspace has no JavaScript package manager"
        );
        assert!(
            pkg_graph.javascript().lockfile().is_none(),
            "a pure Cargo workspace has no JavaScript lockfile"
        );
        assert!(
            pkg_graph.javascript().root_package_json().is_none(),
            "a pure Cargo workspace has no root package.json"
        );
        assert!(!pkg_graph.has_root_javascript_scope());

        // The Cargo crates and workspace aggregate populate the graph.
        assert_eq!(
            pkg_graph.package_toolchain(&PackageName::from("app")),
            Some(&crate::toolchain::ToolchainId::RUST)
        );
        assert_eq!(
            pkg_graph.package_toolchain(&PackageName::from("lib-a")),
            Some(&crate::toolchain::ToolchainId::RUST)
        );
        assert_eq!(
            pkg_graph.package_toolchain(&PackageName::from("acme")),
            Some(&crate::toolchain::ToolchainId::RUST)
        );

        let app_name = PackageName::from("app");
        let app_context = pkg_graph.package_task_context(&app_name).unwrap();
        assert_eq!(app_context.package(), &app_name);
        assert_eq!(
            app_context.directory(),
            AnchoredSystemPath::new("rust/app").unwrap()
        );
        assert_eq!(
            app_context.toolchain(),
            Some(&crate::toolchain::ToolchainId::RUST)
        );
        assert!(
            pkg_graph
                .task_entrypoint_exclusions(
                    "test",
                    &[PackageName::Root],
                    std::slice::from_ref(&app_name),
                    TaskEntrypointPreference::Always,
                )
                .is_empty(),
            "an unclassified root candidate must not activate Cargo exclusions"
        );
        // Crate path dependencies still become graph edges without a package
        // manager: the `workspace:*` protocol resolves internally regardless.
        let app_deps = pkg_graph
            .immediate_dependencies(&PackageNode::Workspace(PackageName::from("app")))
            .unwrap();
        assert!(
            app_deps.contains(&PackageNode::Workspace(PackageName::from("lib-a"))),
            "app should depend on lib-a, got {app_deps:?}"
        );

        let contexts = pkg_graph.package_task_contexts().collect::<Vec<_>>();
        assert_eq!(
            contexts.first().map(|context| context.package()),
            Some(&PackageName::Root)
        );
        assert_eq!(
            contexts
                .iter()
                .filter(|context| context.package() == &PackageName::Root)
                .count(),
            1
        );
        assert!(contexts.iter().any(|context| {
            context.package() == &app_name && context.kind() == PackageTaskContextKind::Package
        }));
        assert!(contexts.iter().any(|context| {
            context.package() == &PackageName::from("acme")
                && context.kind() == PackageTaskContextKind::Aggregate
        }));
        for enumerated in &contexts {
            let point = pkg_graph
                .package_task_context(enumerated.package())
                .expect("enumerated authoritative name must support point lookup");
            assert_eq!(enumerated.package(), point.package());
            assert_eq!(enumerated.repository_root(), point.repository_root());
            assert_eq!(enumerated.directory(), point.directory());
            assert_eq!(enumerated.kind(), point.kind());
            assert_eq!(enumerated.toolchain(), point.toolchain());
        }
        let root_context = pkg_graph
            .package_task_context(&PackageName::Root)
            .expect("root Turbo namespace always has a context");
        assert_eq!(root_context.repository_root(), root.as_ref());
    }

    /// The enabled registry decides native membership, not the presence of a
    /// root manifest: the ecosystem's flag brings its crates and their path
    /// dependencies into the graph, no flag leaves them out, and the flagless
    /// registry a caller without configuration builds recognizes the same root.
    #[tokio::test(flavor = "multi_thread")]
    async fn test_registry_descriptors_decide_native_membership() {
        let (_tmp, root) = canonical_tempdir();
        write_cargo_workspace_fixture(&root);

        let enabled = PackageGraph::builder_optional(&root, None)
            .with_bootstrap_registry(&crate::bootstrap::Registry::from_flags(
                &json!({ "experimentalCargoWorkspaces": true }),
            ))
            .build()
            .await
            .unwrap();
        let disabled = PackageGraph::builder_optional(&root, None)
            .with_bootstrap_registry(&crate::bootstrap::Registry::from_flags(&json!({})))
            .build()
            .await
            .unwrap();
        let detected = PackageGraph::builder_optional(&root, None)
            .with_bootstrap_registry(&crate::bootstrap::Registry::from_root_manifests(&root))
            .build()
            .await
            .unwrap();

        let cargo_packages = |graph: &PackageGraph| {
            let mut names = graph
                .package_task_contexts()
                .filter(|context| context.toolchain() == Some(&crate::toolchain::ToolchainId::RUST))
                .map(|context| context.package().to_string())
                .collect::<Vec<_>>();
            names.sort();
            names
        };
        let expected = ["acme", "app", "lib-a", "lib-b"];
        assert_eq!(cargo_packages(&enabled), expected);
        assert_eq!(
            cargo_packages(&detected),
            expected,
            "a caller without configuration recognizes the root its manifest defines"
        );
        assert!(
            cargo_packages(&disabled).is_empty(),
            "a root manifest is not an opt-in"
        );

        let app_dependencies = enabled
            .immediate_dependencies(&PackageNode::Workspace(PackageName::from("app")))
            .unwrap();
        assert!(
            app_dependencies.contains(&PackageNode::Workspace(PackageName::from("lib-a"))),
            "crate path dependencies stay graph edges, got {app_dependencies:?}"
        );
        assert!(detected.validate().is_ok() && disabled.validate().is_ok());
    }

    /// A Cargo.lock change is attributed to the crates whose external closure
    /// changed, the same way JavaScript and uv lockfile changes are, instead of
    /// failing detection and marking every package changed.
    #[tokio::test(flavor = "multi_thread")]
    async fn test_cargo_lockfile_change_affects_only_crates_whose_closure_changed() {
        let (_tmp, root) = canonical_tempdir();
        let write = |rel: &[&str], contents: &str| {
            let path = root.join_components(rel);
            std::fs::create_dir_all(path.parent().unwrap().as_std_path()).unwrap();
            std::fs::write(path.as_std_path(), contents).unwrap();
        };
        write(
            &["Cargo.toml"],
            "[workspace]\nmembers = [\"crates/*\"]\nresolver = \
             \"2\"\n\n[workspace.metadata]\nname = \"acme\"\n",
        );
        for (name, dependency) in [("app", "reg-a"), ("lib", "reg-b")] {
            write(
                &["crates", name, "Cargo.toml"],
                &format!(
                    "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \
                     \"2021\"\n\n[dependencies]\n{dependency} = \"1\"\n"
                ),
            );
            write(&["crates", name, "src", "lib.rs"], "");
        }
        let lockfile = |reg_a_version: &str| {
            format!(
                r#"version = 4

[[package]]
name = "app"
version = "0.1.0"
dependencies = ["reg-a"]

[[package]]
name = "lib"
version = "0.1.0"
dependencies = ["reg-b"]

[[package]]
name = "reg-a"
version = "{reg_a_version}"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "reg-a-{reg_a_version}"

[[package]]
name = "reg-b"
version = "1.0.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "reg-b-1.0.0"
"#
            )
        };
        let initial_lock = lockfile("1.0.0");
        let lock_path = AnchoredSystemPathBuf::try_from("Cargo.lock").unwrap();

        let classify = |current: String| {
            let root = root.clone();
            let lock_path = lock_path.clone();
            let previous_contents = initial_lock.as_bytes().to_vec();
            async move {
                root.join_component("Cargo.lock")
                    .create_with_contents(&current)
                    .unwrap();
                let graph = PackageGraph::builder_optional(&root, None)
                    .with_contributor(
                        crate::cargo::CargoContributor::new_without_external_dependencies(
                            root.clone(),
                        ),
                    )
                    .with_resolution_diff(Arc::new(crate::cargo::CargoResolutionDiff))
                    .build()
                    .await
                    .unwrap();
                let detector =
                    GlobalDepsPackageChangeMapper::new(&graph, std::iter::empty::<&str>()).unwrap();
                ChangeMapper::new(&graph, Vec::new(), detector)
                    .changed_packages(
                        HashSet::from([lock_path.clone()]),
                        LockfileContents::Changed(vec![ChangedResolutionFile {
                            path: lock_path,
                            previous_contents,
                        }]),
                    )
                    .unwrap()
            }
        };
        let changed_names = |changes: PackageChanges| match changes {
            PackageChanges::Some(changes) => changes
                .into_keys()
                .map(|package| package.name)
                .collect::<HashSet<_>>(),
            PackageChanges::All(reason) => {
                panic!("a Cargo.lock change must not invalidate every package: {reason:?}")
            }
        };

        let comment_only = changed_names(classify(format!("{initial_lock}\n# comment\n")).await);
        assert_eq!(
            comment_only,
            HashSet::from([PackageName::Root]),
            "a Cargo.lock edit that changes no closure affects no crate"
        );

        let upgraded = changed_names(classify(lockfile("1.0.1")).await);
        assert!(upgraded.contains(&PackageName::from("app")), "{upgraded:?}");
        assert!(
            upgraded.contains(&PackageName::from("acme")),
            "the workspace aggregate depends on every crate: {upgraded:?}"
        );
        assert!(
            !upgraded.contains(&PackageName::from("lib")),
            "lib's closure did not change: {upgraded:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn cargo_and_javascript_keep_separate_dependency_graphs() {
        let (_tmp, root) = canonical_tempdir();
        write_cargo_workspace_fixture(&root);

        let graph = PackageGraph::builder(
            &root,
            PackageJson::from_value(json!({ "name": "root" })).unwrap(),
        )
        .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
        .with_package_jsons(Some({
            let mut map = HashMap::new();
            map.insert(
                root.join_components(&["js-app", "package.json"]),
                PackageJson::from_value(json!({ "name": "app", "dependencies": {"lib-a": "*"} }))
                    .unwrap(),
            );
            map.insert(
                root.join_components(&["js-lib", "package.json"]),
                PackageJson::from_value(json!({ "name": "lib-a", "version": "1.0.0" })).unwrap(),
            );
            map
        }))
        .with_lockfile(Some(Box::new(MockLockfile {})))
        .with_bootstrap_registry(&crate::bootstrap::Registry::new([
            crate::toolchain::ToolchainId::RUST,
        ]))
        .build()
        .await
        .unwrap();
        let app = PackageName::from("rust:app");
        let context = graph.package_task_context(&app).unwrap();
        assert_eq!(
            context.native_tasks().get("build").unwrap().display(),
            Some("cargo build --package=app --locked")
        );
        assert_eq!(
            graph
                .filtering_relationships()
                .transitive_dependencies(&PackageName::from("javascript:app"))
                .unwrap(),
            [PackageName::from("javascript:lib-a")]
        );
        assert_eq!(
            graph
                .filtering_relationships()
                .transitive_dependencies(&app)
                .unwrap(),
            [PackageName::from("lib-b"), PackageName::from("rust:lib-a")]
        );
        assert!(graph.package_resolution_states().contains_key("rust:app"));
        let plan = graph
            .prune_plan(
                &crate::cargo::PRUNE_DOMAIN,
                &["rust:app".into()],
                &crate::prune_knowledge::PruneOptions::default(),
            )
            .unwrap()
            .unwrap();
        assert!(plan.extra_packages.contains(&"rust:lib-a".to_owned()));
    }

    #[tokio::test]
    async fn test_does_not_require_name_for_root_package_json() {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();
        let pkg_graph = PackageGraph::builder(&root, PackageJson::from_value(json!({})).unwrap())
            .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
            .build()
            .await
            .unwrap();

        assert!(pkg_graph.validate().is_ok());
    }
}
