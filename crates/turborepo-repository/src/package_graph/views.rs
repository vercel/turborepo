//! Consumer-oriented views over one immutable package graph generation.
//!
//! Each view groups the queries for one concern and borrows the graph
//! generation it belongs to. The historical `PackageGraph` methods forward to
//! these views so existing callers keep working while they migrate.

use std::{
    collections::{BTreeSet, HashMap, HashSet},
    sync::Arc,
};

use turbopath::{AbsoluteSystemPath, AnchoredSystemPath};

use super::{
    AffectedRelationships, ChangedPackagesError, Error, ExternalDependencyChange,
    FilteringRelationships, HashRelationships, JavaScriptFacts, JavascriptExternalResolution,
    OrderingRelationships, PackageGraph, PackageGraphNodeView, PackageName, PackageNode,
    PackageTaskContext, PruneRelationships, RepositoryDiscoverySnapshot, TaskEntrypointPreference,
    WorkspacePackage,
};
use crate::{
    change_knowledge::{ChangeKnowledge, ResolutionFile},
    change_mapper::PackageInclusionReason,
    external_resolution::{
        ExternalPackageIdentity, PackageExternalDeclarations, PackageResolutionState,
    },
    prune_knowledge::{PruneDomainId, PruneOptions, PrunePlan},
    task_contracts::TaskEnvironmentDomain,
    toolchain::{RootDependencyInputs, ToolchainId, WatchSpec},
};

/// Authoritative package and execution-scope identities and layout.
#[derive(Debug, Clone, Copy)]
pub struct PackageGraphScopes<'a> {
    graph: &'a PackageGraph,
}

impl<'a> PackageGraphScopes<'a> {
    pub fn validate(&self) -> Result<(), Error> {
        self.graph.validate_inner()
    }

    pub fn len(&self) -> usize {
        self.graph.len_inner()
    }

    pub fn is_empty(&self) -> bool {
        self.graph.is_empty_inner()
    }

    pub fn repository_discovery_snapshot(&self) -> RepositoryDiscoverySnapshot {
        self.graph.repository_discovery_snapshot_inner()
    }

    pub fn repo_root(&self) -> &'a AbsoluteSystemPath {
        self.graph.repo_root_inner()
    }

    pub fn has_root_javascript_scope(&self) -> bool {
        self.graph.has_root_javascript_scope_inner()
    }

    pub fn root_javascript_scope_name(&self) -> Option<Option<&'a str>> {
        self.graph.root_javascript_scope_name_inner()
    }

    pub fn node_view(&self, node: &PackageNode) -> Option<PackageGraphNodeView<'a>> {
        self.graph.node_view_inner(node)
    }

    pub fn package_view(&self, package: &PackageName) -> Option<PackageGraphNodeView<'a>> {
        self.graph.package_view_inner(package)
    }

    pub fn node_views(
        &self,
    ) -> impl Iterator<Item = (PackageNode, PackageGraphNodeView<'a>)> + use<'a> {
        self.graph.node_views_inner()
    }

    pub fn real_package_names(&self) -> impl Iterator<Item = &'a str> + use<'a> {
        self.graph.real_package_names_inner()
    }

    pub fn aggregate_scope_names(&self) -> impl Iterator<Item = &'a str> + use<'a> {
        self.graph.aggregate_scope_names_inner()
    }

    pub fn package_scope_directories(
        &self,
    ) -> impl Iterator<Item = (PackageName, &'a AnchoredSystemPath)> + use<'a> {
        self.graph.package_scope_directories_inner()
    }

    pub fn resolved_single_package(&self, requested: bool) -> bool {
        self.graph.resolved_single_package_inner(requested)
    }

    pub fn package_definition_path(&self, package: &PackageName) -> Option<&'a AnchoredSystemPath> {
        self.graph.package_definition_path_inner(package)
    }

    pub fn package_dir(&self, package: &PackageName) -> Option<&'a AnchoredSystemPath> {
        self.graph.package_dir_inner(package)
    }

    pub fn package_toolchain(&self, package: &PackageName) -> Option<&'a ToolchainId> {
        self.graph.package_toolchain_inner(package)
    }

    pub fn package_selectors(&self, package: &'a PackageName) -> Option<(&'a str, String)> {
        self.graph.package_selectors_inner(package)
    }

    pub fn resolve_package_selector(&self, selector: &str) -> Vec<PackageName> {
        self.graph.resolve_package_selector_inner(selector)
    }

    pub fn unloaded_scope_owner(&self, package: &PackageName) -> Option<&'a ToolchainId> {
        self.graph.unloaded_scope_owner_inner(package)
    }

    pub fn unloaded_owners(&self) -> BTreeSet<ToolchainId> {
        self.graph.unloaded_owners_inner()
    }

    pub fn has_unloaded_scopes(&self) -> bool {
        self.graph.has_unloaded_scopes_inner()
    }

    pub fn is_real_package(&self, package: &PackageName) -> bool {
        self.graph.is_real_package_inner(package)
    }

    pub fn is_aggregate_scope(&self, package: &PackageName) -> bool {
        self.graph.is_aggregate_scope_inner(package)
    }

    pub fn root_dependency_inputs(&self, package: &PackageName) -> RootDependencyInputs {
        self.graph.root_dependency_inputs_inner(package)
    }
}

/// Package relationship projections and graph-level relationship queries.
#[derive(Debug, Clone, Copy)]
pub struct PackageGraphRelationships<'a> {
    graph: &'a PackageGraph,
}

impl<'a> PackageGraphRelationships<'a> {
    pub fn ordering(&self) -> &'a OrderingRelationships {
        self.graph.ordering_relationships_inner()
    }

    pub fn filtering(&self) -> &'a FilteringRelationships {
        self.graph.filtering_relationships_inner()
    }

    pub fn affected(&self) -> &'a AffectedRelationships {
        self.graph.affected_relationships_inner()
    }

    pub fn hash(&self) -> &'a HashRelationships {
        self.graph.hash_relationships_inner()
    }

    pub fn prune(&self) -> &'a PruneRelationships {
        self.graph.prune_relationships_inner()
    }

    pub fn external_declarations(
        &self,
        package: &'a PackageName,
    ) -> PackageExternalDeclarations<'a> {
        self.graph.external_declarations_inner(package)
    }

    pub fn has_dependency_declaration(
        &self,
        package: &PackageName,
        declaration_name: &str,
    ) -> bool {
        self.graph
            .has_dependency_declaration_inner(package, declaration_name)
    }

    pub fn required_external_peer_declarations<'p>(
        &self,
        package: &'p PackageName,
    ) -> impl Iterator<Item = (&'a str, &'a str)> + use<'a, 'p> {
        self.graph
            .required_external_peer_declarations_inner(package)
    }

    pub fn find_cycles(&self) -> Vec<Vec<PackageName>> {
        self.graph.find_cycles_inner()
    }

    pub fn dependencies(&self, node: &PackageNode) -> HashSet<&'a PackageNode> {
        self.graph.dependencies_inner(node)
    }

    pub fn ancestors(&self, node: &PackageNode) -> HashSet<&'a PackageNode> {
        self.graph.ancestors_inner(node)
    }

    pub fn root_internal_package_dependencies(&self) -> HashSet<WorkspacePackage> {
        self.graph.root_internal_package_dependencies_inner()
    }

    pub fn root_internal_package_dependencies_paths(&self) -> Vec<&'a AnchoredSystemPath> {
        self.graph.root_internal_package_dependencies_paths_inner()
    }

    pub fn root_internal_dependency_explanation(
        &self,
        package: &WorkspacePackage,
    ) -> Option<String> {
        self.graph
            .root_internal_dependency_explanation_inner(package)
    }

    pub fn transitive_closure<'b, I: IntoIterator<Item = &'b PackageNode>>(
        &self,
        nodes: I,
    ) -> HashSet<&'a PackageNode> {
        self.graph.transitive_closure_inner(nodes)
    }

    pub fn production_transitive_closure<'b, I: IntoIterator<Item = &'b PackageNode>>(
        &self,
        nodes: I,
    ) -> HashSet<&'a PackageNode> {
        self.graph.production_transitive_closure_inner(nodes)
    }
}

/// External-resolution facts and lockfile-backed queries.
#[derive(Debug, Clone, Copy)]
pub struct PackageGraphResolution<'a> {
    graph: &'a PackageGraph,
}

impl<'a> PackageGraphResolution<'a> {
    pub fn javascript(&self) -> &'a JavaScriptFacts {
        self.graph.javascript_inner()
    }

    pub fn resolution_files(&self) -> &'a [ResolutionFile] {
        self.graph.resolution_files_inner()
    }

    pub fn changed_packages_from_lockfile_contents(
        &self,
        path: &AnchoredSystemPath,
        previous_contents: &[u8],
    ) -> Result<Vec<ExternalDependencyChange>, ChangedPackagesError> {
        self.graph
            .changed_packages_from_lockfile_contents_inner(path, previous_contents)
    }

    pub fn package_resolution_states(&self) -> HashMap<String, PackageResolutionState> {
        self.graph.package_resolution_states_inner()
    }

    pub fn external_package_identities(&self) -> &'a [ExternalPackageIdentity] {
        self.graph.external_package_identities_inner()
    }

    pub fn external_package_identities_for_packages<'p, I>(
        &self,
        packages: I,
    ) -> Vec<ExternalPackageIdentity>
    where
        I: IntoIterator<Item = &'p PackageName>,
    {
        self.graph
            .external_package_identities_for_packages_inner(packages)
    }

    pub fn external_resolution_fallback_inputs(
        &self,
    ) -> Option<Vec<turbopath::AbsoluteSystemPathBuf>> {
        self.graph.external_resolution_fallback_inputs_inner()
    }

    pub fn changed_external_resolution_fallback<'p>(
        &self,
        changed_files: &'p HashSet<turbopath::AnchoredSystemPathBuf>,
    ) -> Option<&'p AnchoredSystemPath> {
        self.graph
            .changed_external_resolution_fallback_inner(changed_files)
    }

    pub fn resolve_external_package_identity(
        &self,
        package: &turborepo_lockfiles::Package,
    ) -> Option<&'a ExternalPackageIdentity> {
        self.graph.resolve_external_package_identity_inner(package)
    }

    pub fn javascript_external_resolution(&self) -> JavascriptExternalResolution {
        self.graph.javascript_external_resolution_inner()
    }

    pub fn javascript_external_package_identities(&self) -> Vec<ExternalPackageIdentity> {
        self.graph.javascript_external_package_identities_inner()
    }

    pub fn internal_dependencies_for_external_dependency(
        &self,
        external_package: &turborepo_lockfiles::Package,
    ) -> Option<Arc<HashSet<PackageNode>>> {
        self.graph
            .internal_dependencies_for_external_dependency_inner(external_package)
    }

    pub fn internal_dependencies_for_external_identity(
        &self,
        identity: &ExternalPackageIdentity,
    ) -> Option<Arc<HashSet<PackageNode>>> {
        self.graph
            .internal_dependencies_for_external_identity_inner(identity)
    }
}

/// Task namespaces, native task catalogs, and task contracts.
#[derive(Debug, Clone, Copy)]
pub struct PackageGraphTasks<'a> {
    graph: &'a PackageGraph,
}

impl<'a> PackageGraphTasks<'a> {
    pub fn root_engines(&self) -> &'a std::collections::BTreeMap<String, String> {
        self.graph.root_engines_inner()
    }

    pub fn task_io_env_vars_by_domain(
        &self,
    ) -> std::collections::BTreeMap<TaskEnvironmentDomain, Vec<&'static str>> {
        self.graph.task_io_env_vars_by_domain_inner()
    }

    pub fn task_entrypoint_exclusions(
        &self,
        task: &str,
        candidates: &[PackageName],
        exclusion_candidates: &[PackageName],
        preference: TaskEntrypointPreference,
    ) -> Vec<PackageName> {
        self.graph.task_entrypoint_exclusions_inner(
            task,
            candidates,
            exclusion_candidates,
            preference,
        )
    }

    pub fn package_task_context(&self, package: &PackageName) -> Option<PackageTaskContext<'a>> {
        self.graph.package_task_context_inner(package)
    }

    pub fn package_task_contexts(&self) -> impl Iterator<Item = PackageTaskContext<'a>> + use<'a> {
        self.graph.package_task_contexts_inner()
    }
}

/// Watch and affectedness change knowledge.
#[derive(Debug, Clone, Copy)]
pub struct PackageGraphChanges<'a> {
    graph: &'a PackageGraph,
}

impl<'a> PackageGraphChanges<'a> {
    pub fn change_knowledge(&self) -> &'a ChangeKnowledge {
        self.graph.change_knowledge_inner()
    }

    pub fn active_watch_spec(&self) -> WatchSpec {
        self.graph.active_watch_spec_inner()
    }

    pub fn packages_with_root_dependency_inputs(
        &self,
    ) -> impl Iterator<Item = PackageName> + use<'a> {
        self.graph.packages_with_root_dependency_inputs_inner()
    }

    pub fn every_package_inherits_root_dependencies(&self) -> bool {
        self.graph.every_package_inherits_root_dependencies_inner()
    }

    pub fn mark_root_dependency_change(
        &self,
        changed: &mut HashMap<WorkspacePackage, PackageInclusionReason>,
        root_internal_dep: &PackageName,
    ) {
        self.graph
            .mark_root_dependency_change_inner(changed, root_internal_dep)
    }
}

/// Prune domain planning and finalization.
#[derive(Debug, Clone, Copy)]
pub struct PackageGraphPrune<'a> {
    graph: &'a PackageGraph,
}

impl<'a> PackageGraphPrune<'a> {
    pub fn prune_domains(&self) -> impl Iterator<Item = &'a PruneDomainId> + use<'a> {
        self.graph.prune_domains_inner()
    }

    pub fn prune_plan(
        &self,
        domain: &PruneDomainId,
        kept_packages: &[String],
        options: &PruneOptions,
    ) -> Result<Option<PrunePlan>, crate::prune_knowledge::Error> {
        self.graph.prune_plan_inner(domain, kept_packages, options)
    }

    pub fn finalize_prune(
        &self,
        domain: &PruneDomainId,
        pruned_root: &AbsoluteSystemPath,
    ) -> Vec<String> {
        self.graph.finalize_prune_inner(domain, pruned_root)
    }
}

impl PackageGraph {
    pub fn scopes(&self) -> PackageGraphScopes<'_> {
        PackageGraphScopes { graph: self }
    }

    pub fn relationships(&self) -> PackageGraphRelationships<'_> {
        PackageGraphRelationships { graph: self }
    }

    pub fn resolution(&self) -> PackageGraphResolution<'_> {
        PackageGraphResolution { graph: self }
    }

    pub fn tasks(&self) -> PackageGraphTasks<'_> {
        PackageGraphTasks { graph: self }
    }

    pub fn changes(&self) -> PackageGraphChanges<'_> {
        PackageGraphChanges { graph: self }
    }

    pub fn prune(&self) -> PackageGraphPrune<'_> {
        PackageGraphPrune { graph: self }
    }
}

// Compatibility forwarders for the historical `PackageGraph` method names.
// New code should call the views directly.
impl PackageGraph {
    pub fn external_declarations<'a>(
        &'a self,
        package: &'a PackageName,
    ) -> PackageExternalDeclarations<'a> {
        self.relationships().external_declarations(package)
    }

    pub fn has_dependency_declaration(
        &self,
        package: &PackageName,
        declaration_name: &str,
    ) -> bool {
        self.relationships()
            .has_dependency_declaration(package, declaration_name)
    }

    pub fn required_external_peer_declarations(
        &self,
        package: &PackageName,
    ) -> impl Iterator<Item = (&str, &str)> {
        self.relationships()
            .required_external_peer_declarations(package)
    }

    pub fn ordering_relationships(&self) -> &OrderingRelationships {
        self.relationships().ordering()
    }

    pub fn filtering_relationships(&self) -> &FilteringRelationships {
        self.relationships().filtering()
    }

    pub fn affected_relationships(&self) -> &AffectedRelationships {
        self.relationships().affected()
    }

    pub fn hash_relationships(&self) -> &HashRelationships {
        self.relationships().hash()
    }

    pub fn prune_relationships(&self) -> &PruneRelationships {
        self.relationships().prune()
    }

    pub fn validate(&self) -> Result<(), Error> {
        self.scopes().validate()
    }

    pub fn find_cycles(&self) -> Vec<Vec<PackageName>> {
        self.relationships().find_cycles()
    }

    pub fn len(&self) -> usize {
        self.scopes().len()
    }

    pub fn is_empty(&self) -> bool {
        self.scopes().is_empty()
    }

    pub fn javascript(&self) -> &JavaScriptFacts {
        self.resolution().javascript()
    }

    pub fn repository_discovery_snapshot(&self) -> RepositoryDiscoverySnapshot {
        self.scopes().repository_discovery_snapshot()
    }

    pub fn root_engines(&self) -> &std::collections::BTreeMap<String, String> {
        self.tasks().root_engines()
    }

    pub fn task_io_env_vars_by_domain(
        &self,
    ) -> std::collections::BTreeMap<crate::task_contracts::TaskEnvironmentDomain, Vec<&'static str>>
    {
        self.tasks().task_io_env_vars_by_domain()
    }

    pub fn task_entrypoint_exclusions(
        &self,
        task: &str,
        candidates: &[PackageName],
        exclusion_candidates: &[PackageName],
        preference: TaskEntrypointPreference,
    ) -> Vec<PackageName> {
        self.tasks()
            .task_entrypoint_exclusions(task, candidates, exclusion_candidates, preference)
    }

    pub fn change_knowledge(&self) -> &crate::change_knowledge::ChangeKnowledge {
        self.changes().change_knowledge()
    }

    pub fn resolution_files(&self) -> &[ResolutionFile] {
        self.resolution().resolution_files()
    }

    pub fn active_watch_spec(&self) -> WatchSpec {
        self.changes().active_watch_spec()
    }

    pub fn prune_domains(&self) -> impl Iterator<Item = &PruneDomainId> {
        self.prune().prune_domains()
    }

    pub fn prune_plan(
        &self,
        domain: &PruneDomainId,
        kept_packages: &[String],
        options: &PruneOptions,
    ) -> Result<Option<PrunePlan>, crate::prune_knowledge::Error> {
        self.prune().prune_plan(domain, kept_packages, options)
    }

    pub fn finalize_prune(
        &self,
        domain: &PruneDomainId,
        pruned_root: &AbsoluteSystemPath,
    ) -> Vec<String> {
        self.prune().finalize_prune(domain, pruned_root)
    }

    pub fn repo_root(&self) -> &AbsoluteSystemPath {
        self.scopes().repo_root()
    }

    pub fn has_root_javascript_scope(&self) -> bool {
        self.scopes().has_root_javascript_scope()
    }

    pub fn root_javascript_scope_name(&self) -> Option<Option<&str>> {
        self.scopes().root_javascript_scope_name()
    }

    pub fn node_view(&self, node: &PackageNode) -> Option<PackageGraphNodeView<'_>> {
        self.scopes().node_view(node)
    }

    pub fn package_view(&self, package: &PackageName) -> Option<PackageGraphNodeView<'_>> {
        self.scopes().package_view(package)
    }

    pub fn package_task_context(&self, package: &PackageName) -> Option<PackageTaskContext<'_>> {
        self.tasks().package_task_context(package)
    }

    pub fn package_task_contexts(&self) -> impl Iterator<Item = PackageTaskContext<'_>> + '_ {
        self.tasks().package_task_contexts()
    }

    pub fn node_views(&self) -> impl Iterator<Item = (PackageNode, PackageGraphNodeView<'_>)> + '_ {
        self.scopes().node_views()
    }

    pub fn real_package_names(&self) -> impl Iterator<Item = &str> {
        self.scopes().real_package_names()
    }

    pub fn aggregate_scope_names(&self) -> impl Iterator<Item = &str> {
        self.scopes().aggregate_scope_names()
    }

    pub fn package_scope_directories(
        &self,
    ) -> impl Iterator<Item = (PackageName, &AnchoredSystemPath)> + '_ {
        self.scopes().package_scope_directories()
    }

    pub fn resolved_single_package(&self, requested: bool) -> bool {
        self.scopes().resolved_single_package(requested)
    }

    pub fn package_definition_path(&self, package: &PackageName) -> Option<&AnchoredSystemPath> {
        self.scopes().package_definition_path(package)
    }

    pub fn package_toolchain(&self, package: &PackageName) -> Option<&ToolchainId> {
        self.scopes().package_toolchain(package)
    }

    pub fn package_selectors<'a>(&'a self, package: &'a PackageName) -> Option<(&'a str, String)> {
        self.scopes().package_selectors(package)
    }

    pub fn resolve_package_selector(&self, selector: &str) -> Vec<PackageName> {
        self.scopes().resolve_package_selector(selector)
    }

    pub fn unloaded_scope_owner(&self, package: &PackageName) -> Option<&ToolchainId> {
        self.scopes().unloaded_scope_owner(package)
    }

    pub fn unloaded_owners(&self) -> BTreeSet<ToolchainId> {
        self.scopes().unloaded_owners()
    }

    pub fn has_unloaded_scopes(&self) -> bool {
        self.scopes().has_unloaded_scopes()
    }

    pub fn is_real_package(&self, package: &PackageName) -> bool {
        self.scopes().is_real_package(package)
    }

    pub fn is_aggregate_scope(&self, package: &PackageName) -> bool {
        self.scopes().is_aggregate_scope(package)
    }

    pub fn changed_packages_from_lockfile_contents(
        &self,
        path: &AnchoredSystemPath,
        previous_contents: &[u8],
    ) -> Result<Vec<ExternalDependencyChange>, ChangedPackagesError> {
        self.resolution()
            .changed_packages_from_lockfile_contents(path, previous_contents)
    }

    pub fn package_resolution_states(&self) -> HashMap<String, PackageResolutionState> {
        self.resolution().package_resolution_states()
    }

    pub fn package_dir(&self, package: &PackageName) -> Option<&AnchoredSystemPath> {
        self.scopes().package_dir(package)
    }

    pub fn dependencies<'a>(&'a self, node: &PackageNode) -> HashSet<&'a PackageNode> {
        self.relationships().dependencies(node)
    }

    pub fn ancestors(&self, node: &PackageNode) -> HashSet<&PackageNode> {
        self.relationships().ancestors(node)
    }

    pub fn root_internal_package_dependencies(&self) -> HashSet<WorkspacePackage> {
        self.relationships().root_internal_package_dependencies()
    }

    pub fn root_dependency_inputs(&self, package: &PackageName) -> RootDependencyInputs {
        self.scopes().root_dependency_inputs(package)
    }

    pub fn packages_with_root_dependency_inputs(&self) -> impl Iterator<Item = PackageName> + '_ {
        self.changes().packages_with_root_dependency_inputs()
    }

    pub fn every_package_inherits_root_dependencies(&self) -> bool {
        self.changes().every_package_inherits_root_dependencies()
    }

    pub fn mark_root_dependency_change(
        &self,
        changed: &mut HashMap<WorkspacePackage, PackageInclusionReason>,
        root_internal_dep: &PackageName,
    ) {
        self.changes()
            .mark_root_dependency_change(changed, root_internal_dep)
    }

    pub fn root_internal_package_dependencies_paths(&self) -> Vec<&AnchoredSystemPath> {
        self.relationships()
            .root_internal_package_dependencies_paths()
    }

    pub fn root_internal_dependency_explanation(
        &self,
        package: &WorkspacePackage,
    ) -> Option<String> {
        self.relationships()
            .root_internal_dependency_explanation(package)
    }

    pub fn transitive_closure<'a, 'b, I: IntoIterator<Item = &'b PackageNode>>(
        &'a self,
        nodes: I,
    ) -> HashSet<&'a PackageNode> {
        self.relationships().transitive_closure(nodes)
    }

    pub fn production_transitive_closure<'a, 'b, I: IntoIterator<Item = &'b PackageNode>>(
        &'a self,
        nodes: I,
    ) -> HashSet<&'a PackageNode> {
        self.relationships().production_transitive_closure(nodes)
    }

    pub fn external_package_identities(&self) -> &[ExternalPackageIdentity] {
        self.resolution().external_package_identities()
    }

    pub fn external_package_identities_for_packages<'a, I>(
        &self,
        packages: I,
    ) -> Vec<ExternalPackageIdentity>
    where
        I: IntoIterator<Item = &'a PackageName>,
    {
        self.resolution()
            .external_package_identities_for_packages(packages)
    }

    pub fn external_resolution_fallback_inputs(
        &self,
    ) -> Option<Vec<turbopath::AbsoluteSystemPathBuf>> {
        self.resolution().external_resolution_fallback_inputs()
    }

    pub fn changed_external_resolution_fallback<'a>(
        &self,
        changed_files: &'a HashSet<turbopath::AnchoredSystemPathBuf>,
    ) -> Option<&'a AnchoredSystemPath> {
        self.resolution()
            .changed_external_resolution_fallback(changed_files)
    }

    pub fn resolve_external_package_identity(
        &self,
        package: &turborepo_lockfiles::Package,
    ) -> Option<&ExternalPackageIdentity> {
        self.resolution().resolve_external_package_identity(package)
    }

    pub fn javascript_external_resolution(&self) -> JavascriptExternalResolution {
        self.resolution().javascript_external_resolution()
    }

    pub fn javascript_external_package_identities(&self) -> Vec<ExternalPackageIdentity> {
        self.resolution().javascript_external_package_identities()
    }

    pub fn internal_dependencies_for_external_dependency(
        &self,
        external_package: &turborepo_lockfiles::Package,
    ) -> Option<Arc<HashSet<PackageNode>>> {
        self.resolution()
            .internal_dependencies_for_external_dependency(external_package)
    }

    pub fn internal_dependencies_for_external_identity(
        &self,
        identity: &ExternalPackageIdentity,
    ) -> Option<Arc<HashSet<PackageNode>>> {
        self.resolution()
            .internal_dependencies_for_external_identity(identity)
    }
}
