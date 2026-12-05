//! Typed, consumer-oriented projections of normalized package relationships.

use std::{collections::HashMap, sync::Arc};

use super::PackageName;
use crate::{
    knowledge::{RelationshipKnowledge, RepositoryKnowledge},
    relationships::{DependencyKind, RelationshipTarget},
    toolchain::RootDependencyInputs,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct ScopeId(usize);

impl ScopeId {
    fn index(self) -> usize {
        self.0
    }
}

type Adjacency = Box<[Box<[ScopeId]>]>;

/// Controls whether package pruning follows development dependencies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PruneDependencyMode {
    /// Follow production, development, and required internal peer
    /// relationships.
    IncludeDevDependencies,
    /// Follow production and required internal peer relationships only.
    ProductionOnly,
}

/// An invalid package identity supplied to a batch relationship query.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RelationshipProjectionError {
    /// The package is not an authoritative package scope or the always-present
    /// root Turbo task namespace.
    #[error("unknown package {0}")]
    UnknownPackage(PackageName),
}

#[derive(Debug)]
struct RelationshipIndex {
    names: Box<[PackageName]>,
    non_root_lookup: HashMap<Box<str>, ScopeId>,
    ordering: Adjacency,
    reverse_ordering: Adjacency,
    inputs: Adjacency,
    reverse_inputs: Adjacency,
    prune_all: Adjacency,
    prune_production: Adjacency,
    root: ScopeId,
    root_ordering_inputs: Box<[ScopeId]>,
    is_root_ordering_input: Box<[bool]>,
    root_input_dependencies: Box<[ScopeId]>,
    is_root_input_dependency: Box<[bool]>,
    inherits_root_inputs: Box<[bool]>,
}

impl RelationshipIndex {
    fn build(repository: &RepositoryKnowledge, relationships: &RelationshipKnowledge) -> Self {
        // Root is the always-present Turbo task namespace, not PackageNode::Root.
        let mut names = vec![PackageName::Root];
        names.extend(
            repository
                .scopes()
                .map(|scope| PackageName::Other(scope.identity().to_string())),
        );
        names[1..].sort();
        let names = names.into_boxed_slice();
        let non_root_lookup: HashMap<_, _> = names
            .iter()
            .enumerate()
            .filter_map(|(index, name)| match name {
                PackageName::Root => None,
                PackageName::Other(name) => Some((name.clone().into_boxed_str(), ScopeId(index))),
            })
            .collect();
        let root = ScopeId(0);
        let mut ordering = vec![Vec::new(); names.len()];
        let mut inputs = vec![Vec::new(); names.len()];
        let mut prune_all = vec![Vec::new(); names.len()];
        let mut prune_production = vec![Vec::new(); names.len()];

        for group in relationships.groups() {
            let Some(source) = lookup_identity(&non_root_lookup, root, group.source()) else {
                unreachable!("validated relationship source must have a scope ID")
            };
            let mut seen_input_declarations = std::collections::HashSet::new();
            let mut seen_input_targets = std::collections::HashSet::new();
            let mut seen_ordering_declarations = std::collections::HashSet::new();
            let mut seen_ordering_targets = std::collections::HashSet::new();
            let mut effective_inputs = Vec::new();
            let mut effective_ordering = Vec::new();
            let mut required_peers = Vec::new();

            for relationship in group.relationships() {
                // Existing prune semantics intentionally use the required peer's
                // declaration name, independently of classification and ordinary
                // declaration precedence. This retains an authoritative same-name
                // workspace even when the peer specifier was classified external
                // or a duplicate dev declaration won the graph projection.
                // Optional peers are never retained here.
                if relationship.kind() == (DependencyKind::Peer { optional: false })
                    && let Some(target) =
                        lookup_identity(&non_root_lookup, root, relationship.declaration_name())
                {
                    required_peers.push(target);
                }

                let input_declaration_is_first =
                    seen_input_declarations.insert(relationship.declaration_name());
                let ordering_declaration_is_first = relationship.orders_tasks()
                    && seen_ordering_declarations.insert(relationship.declaration_name());
                let kind = relationship.kind();
                let RelationshipTarget::Internal(target) = relationship.target() else {
                    continue;
                };
                if !matches!(
                    kind,
                    DependencyKind::Production
                        | DependencyKind::Optional
                        | DependencyKind::Development
                ) {
                    continue;
                }
                let Some(target) = lookup_identity(&non_root_lookup, root, target) else {
                    unreachable!("validated internal relationship target must have a scope ID")
                };
                if input_declaration_is_first && seen_input_targets.insert(target) {
                    effective_inputs.push((target, kind));
                }
                if ordering_declaration_is_first && seen_ordering_targets.insert(target) {
                    effective_ordering.push((target, kind));
                }
            }

            ordering[source.index()].extend(effective_ordering.iter().map(|(target, _)| *target));
            inputs[source.index()].extend(effective_inputs.iter().map(|(target, _)| *target));
            prune_all[source.index()].extend(effective_ordering.iter().map(|(target, _)| *target));
            prune_all[source.index()].extend(required_peers.iter().copied());
            prune_production[source.index()].extend(
                effective_ordering
                    .iter()
                    .filter(|(_, kind)| {
                        matches!(kind, DependencyKind::Production | DependencyKind::Optional)
                    })
                    .map(|(target, _)| *target),
            );
            prune_production[source.index()].extend(required_peers);
        }

        let ordering = normalize_adjacency(ordering);
        let inputs = normalize_adjacency(inputs);
        let prune_all = normalize_adjacency(prune_all);
        let prune_production = normalize_adjacency(prune_production);
        let reverse_ordering = reverse_adjacency(names.len(), &ordering);
        let reverse_inputs = reverse_adjacency(names.len(), &inputs);
        let mut root_ordering_members = closure_members(&ordering, &[root]);
        root_ordering_members[root.index()] = false;
        let root_ordering_inputs = member_ids(&root_ordering_members);
        let mut root_input_members = closure_members(&inputs, &[root]);
        root_input_members[root.index()] = false;
        let root_input_dependencies = member_ids(&root_input_members);
        let inherits_root_inputs = names
            .iter()
            .map(|name| {
                let inputs = match name {
                    PackageName::Root => RootDependencyInputs::for_namespace(true, None),
                    PackageName::Other(identity) => RootDependencyInputs::for_namespace(
                        false,
                        repository.scope(identity).map(|scope| scope.toolchain()),
                    ),
                };
                inputs == RootDependencyInputs::Inherited
            })
            .collect();

        Self {
            names,
            non_root_lookup,
            ordering,
            reverse_ordering,
            inputs,
            reverse_inputs,
            prune_all,
            prune_production,
            root,
            root_ordering_inputs,
            is_root_ordering_input: root_ordering_members.into_boxed_slice(),
            root_input_dependencies,
            is_root_input_dependency: root_input_members.into_boxed_slice(),
            inherits_root_inputs,
        }
    }

    fn root_input_dependents(&self, reverse: &Adjacency, seeds: &[ScopeId]) -> Vec<bool> {
        let mut seeds = seeds.to_vec();
        seeds.extend(member_ids(&self.inherits_root_inputs));
        closure_members(reverse, &seeds)
    }

    fn id(&self, package: &PackageName) -> Result<ScopeId, RelationshipProjectionError> {
        match package {
            PackageName::Root => Ok(self.root),
            PackageName::Other(name) => self
                .non_root_lookup
                .get(name.as_str())
                .copied()
                .ok_or_else(|| RelationshipProjectionError::UnknownPackage(package.clone())),
        }
    }

    fn ids(&self, packages: &[PackageName]) -> Result<Vec<ScopeId>, RelationshipProjectionError> {
        packages.iter().map(|package| self.id(package)).collect()
    }

    fn transitive_dependencies(
        &self,
        package: &PackageName,
    ) -> Result<Vec<PackageName>, RelationshipProjectionError> {
        let package = self.id(package)?;
        let mut members = closure_members(&self.ordering, &[package]);
        if self.inherits_root_inputs[package.index()] {
            include_ids(&mut members, &self.root_ordering_inputs);
        }
        members[package.index()] = false;
        Ok(self.names_from_members(&members))
    }

    fn transitive_dependents(
        &self,
        package: &PackageName,
    ) -> Result<Vec<PackageName>, RelationshipProjectionError> {
        let package = self.id(package)?;
        let mut members = if self.is_root_ordering_input[package.index()] {
            self.root_input_dependents(&self.reverse_ordering, &[package])
        } else {
            closure_members(&self.reverse_ordering, &[package])
        };
        members[package.index()] = false;
        Ok(self.names_from_members(&members))
    }

    fn transitive_input_dependencies(
        &self,
        package: &PackageName,
    ) -> Result<Vec<PackageName>, RelationshipProjectionError> {
        let package = self.id(package)?;
        let mut members = closure_members(&self.inputs, &[package]);
        if self.inherits_root_inputs[package.index()] {
            include_ids(&mut members, &self.root_input_dependencies);
        }
        members[package.index()] = false;
        Ok(self.names_from_members(&members))
    }

    fn names_from_members(&self, members: &[bool]) -> Vec<PackageName> {
        members
            .iter()
            .enumerate()
            .filter(|(_, included)| **included)
            .map(|(index, _)| self.names[index].clone())
            .collect()
    }

    fn names_from_ids(&self, ids: &[ScopeId]) -> Vec<PackageName> {
        ids.iter()
            .map(|id| self.names[id.index()].clone())
            .collect()
    }

    fn attributed_pairs(&self, state: &[Attribution]) -> Vec<(PackageName, PackageName)> {
        state
            .iter()
            .enumerate()
            .filter_map(|(index, attr)| {
                let origin = attr.origin_other_than(ScopeId(index))?;
                Some((
                    self.names[index].clone(),
                    self.names[origin.index()].clone(),
                ))
            })
            .collect()
    }

    fn transitive_dependents_state(&self, seeds: &[ScopeId]) -> Vec<Attribution> {
        let mut state = vec![Attribution::None; self.names.len()];
        let mut stack = Vec::with_capacity(seeds.len());
        let mut root_inputs: [Option<ScopeId>; 2] = [None, None];
        for &seed in seeds {
            if state[seed.index()].record(seed) {
                stack.push((seed, seed));
                if self.is_root_ordering_input[seed.index()] {
                    if root_inputs[0].is_none() {
                        root_inputs[0] = Some(seed);
                    } else if root_inputs[1].is_none() {
                        root_inputs[1] = Some(seed);
                    }
                }
            }
        }
        for origin in root_inputs.into_iter().flatten() {
            for (idx, &inherits) in self.inherits_root_inputs.iter().enumerate() {
                if inherits {
                    let node = ScopeId(idx);
                    if state[idx].record(origin) {
                        stack.push((node, origin));
                    }
                }
            }
        }
        propagate_attributions(&self.reverse_ordering, &mut state, &mut stack);
        state
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Attribution {
    None,
    One(ScopeId),
    Two(ScopeId, ScopeId),
}

impl Attribution {
    fn record(&mut self, origin: ScopeId) -> bool {
        match *self {
            Self::None => {
                *self = Self::One(origin);
                true
            }
            Self::One(first) if first != origin => {
                *self = Self::Two(first, origin);
                true
            }
            Self::One(_) | Self::Two(_, _) => false,
        }
    }

    fn origin_other_than(self, node: ScopeId) -> Option<ScopeId> {
        match self {
            Self::None => None,
            Self::One(first) => (first != node).then_some(first),
            Self::Two(first, second) => Some(if first != node { first } else { second }),
        }
    }
}

fn propagate_attributions(
    adjacency: &Adjacency,
    state: &mut [Attribution],
    stack: &mut Vec<(ScopeId, ScopeId)>,
) {
    while let Some((current, origin)) = stack.pop() {
        for &target in &adjacency[current.index()] {
            if state[target.index()].record(origin) {
                stack.push((target, origin));
            }
        }
    }
}

fn lookup_identity(
    non_root_lookup: &HashMap<Box<str>, ScopeId>,
    root: ScopeId,
    identity: &str,
) -> Option<ScopeId> {
    if identity == super::ROOT_PKG_NAME {
        Some(root)
    } else {
        non_root_lookup.get(identity).copied()
    }
}

fn normalize_adjacency(mut adjacency: Vec<Vec<ScopeId>>) -> Adjacency {
    adjacency.iter_mut().for_each(|targets| {
        targets.sort_unstable_by_key(|target| target.index());
        targets.dedup();
    });
    adjacency
        .into_iter()
        .map(Vec::into_boxed_slice)
        .collect::<Vec<_>>()
        .into_boxed_slice()
}

fn reverse_adjacency(scope_count: usize, adjacency: &Adjacency) -> Adjacency {
    let mut reverse = vec![Vec::new(); scope_count];
    for (source, targets) in adjacency.iter().enumerate() {
        for target in targets {
            reverse[target.index()].push(ScopeId(source));
        }
    }
    normalize_adjacency(reverse)
}

fn closure_members(adjacency: &Adjacency, seeds: &[ScopeId]) -> Vec<bool> {
    let mut visited = vec![false; adjacency.len()];
    let mut stack = Vec::with_capacity(seeds.len());
    for seed in seeds {
        if !visited[seed.index()] {
            visited[seed.index()] = true;
            stack.push(*seed);
        }
    }
    while let Some(current) = stack.pop() {
        for target in &adjacency[current.index()] {
            if !visited[target.index()] {
                // Mark on enqueue so duplicate paths cannot grow the stack.
                visited[target.index()] = true;
                stack.push(*target);
            }
        }
    }
    visited
}

fn include_ids(members: &mut [bool], ids: &[ScopeId]) {
    for id in ids {
        members[id.index()] = true;
    }
}

fn member_ids(members: &[bool]) -> Box<[ScopeId]> {
    members
        .iter()
        .enumerate()
        .filter(|(_, included)| **included)
        .map(|(index, _)| ScopeId(index))
        .collect::<Vec<_>>()
        .into_boxed_slice()
}

/// Direct graph-forming package relationships used for task ordering.
///
/// Production and development declarations participate with first-declaration
/// and first-target precedence. Peer relationships, unresolved externals, and
/// the package graph's structural root sentinel are excluded. Results are
/// sorted and deduplicated.
#[derive(Debug, Clone)]
pub struct OrderingRelationships(Arc<RelationshipIndex>);

impl OrderingRelationships {
    /// Returns direct internal dependencies or an explicit unknown-package
    /// error.
    ///
    /// The root Turbo namespace is always recognized. In a pure native
    /// repository it has no declared dependencies. The opaque iterator borrows
    /// the index and has an exact size; items are sorted and deduplicated.
    pub fn direct_dependencies(
        &self,
        package: &PackageName,
    ) -> Result<
        impl ExactSizeIterator<Item = &PackageName> + DoubleEndedIterator + Clone + '_,
        RelationshipProjectionError,
    > {
        let id = self.0.id(package)?;
        Ok(self.0.ordering[id.index()]
            .iter()
            .map(|dependency| &self.0.names[dependency.index()]))
    }
}

/// A list of `(package, origin)` pairs returned by multi-source filtering
/// traversals, where `origin` is a seed package responsible for reaching
/// `package`.
pub type AttributedPackages = Vec<(PackageName, PackageName)>;

/// Transitive package relationships used by package filtering.
///
/// Dependency queries include the root JavaScript package's transitive internal
/// dependencies as implied dependencies of every scope that inherits them (see
/// [`RootDependencyInputs`]). Dependent queries mirror that: a root input's
/// dependents are the inheriting scopes and anything with a real edge to them.
#[derive(Debug, Clone)]
pub struct FilteringRelationships(Arc<RelationshipIndex>);

impl FilteringRelationships {
    /// Returns sorted transitive dependencies excluding `package`.
    pub fn transitive_dependencies(
        &self,
        package: &PackageName,
    ) -> Result<Vec<PackageName>, RelationshipProjectionError> {
        self.0.transitive_dependencies(package)
    }

    /// Returns sorted transitive dependents excluding `package`. A root
    /// internal input has every inheriting identity, and their dependents, as
    /// dependents.
    pub fn transitive_dependents(
        &self,
        package: &PackageName,
    ) -> Result<Vec<PackageName>, RelationshipProjectionError> {
        self.0.transitive_dependents(package)
    }

    /// Returns one sorted, deduplicated dependency closure including all seeds.
    ///
    /// The traversal is performed once for the complete seed set. Empty input
    /// returns an empty vector. If any seed is unknown, no partial result is
    /// returned.
    pub fn dependency_closure(
        &self,
        packages: &[PackageName],
    ) -> Result<Vec<PackageName>, RelationshipProjectionError> {
        let seeds = self.0.ids(packages)?;
        if seeds.is_empty() {
            return Ok(Vec::new());
        }
        let mut members = closure_members(&self.0.ordering, &seeds);
        if members
            .iter()
            .zip(self.0.inherits_root_inputs.iter())
            .any(|(member, inherits)| *member && *inherits)
        {
            include_ids(&mut members, &self.0.root_ordering_inputs);
        }
        Ok(self.0.names_from_members(&members))
    }

    /// Returns the sorted, deduplicated union of
    /// [`Self::transitive_dependents`] across all `packages` in a single
    /// `O(V + E)` multi-source traversal.
    ///
    /// A seed package is included in the result only if it is a transitive
    /// dependent of a *different* seed package (matching the union of
    /// per-seed [`Self::transitive_dependents`] calls).
    pub fn transitive_dependents_of(
        &self,
        packages: &[PackageName],
    ) -> Result<Vec<PackageName>, RelationshipProjectionError> {
        let seeds = self.0.ids(packages)?;
        if seeds.is_empty() {
            return Ok(Vec::new());
        }
        let state = self.0.transitive_dependents_state(&seeds);
        Ok(state
            .iter()
            .enumerate()
            .filter_map(|(index, attr)| {
                attr.origin_other_than(ScopeId(index))?;
                Some(self.0.names[index].clone())
            })
            .collect())
    }

    /// Returns every `(dependency, origin)` pair in the union of
    /// [`Self::transitive_dependencies`] across `packages` in a single
    /// `O(V + E)` traversal, where `origin` is a seed in `packages` whose
    /// transitive dependencies include `dependency` (`dependency != origin`).
    pub fn transitive_dependencies_with_origins(
        &self,
        packages: &[PackageName],
    ) -> Result<Vec<(PackageName, PackageName)>, RelationshipProjectionError> {
        let seeds = self.0.ids(packages)?;
        if seeds.is_empty() {
            return Ok(Vec::new());
        }
        let mut state = vec![Attribution::None; self.0.names.len()];
        let mut stack = Vec::with_capacity(seeds.len());
        let mut root_inheritors: [Option<ScopeId>; 2] = [None, None];
        for seed in seeds {
            if state[seed.index()].record(seed) {
                stack.push((seed, seed));
                if self.0.inherits_root_inputs[seed.index()] {
                    if root_inheritors[0].is_none() {
                        root_inheritors[0] = Some(seed);
                    } else if root_inheritors[1].is_none() {
                        root_inheritors[1] = Some(seed);
                    }
                }
            }
        }
        propagate_attributions(&self.0.ordering, &mut state, &mut stack);
        for origin in root_inheritors.into_iter().flatten() {
            for &root_dep in &self.0.root_ordering_inputs {
                state[root_dep.index()].record(origin);
            }
        }
        Ok(self.0.attributed_pairs(&state))
    }

    /// Returns every `(dependent, origin)` pair in the union of
    /// [`Self::transitive_dependents`] across `packages` in a single
    /// `O(V + E)` traversal, where `origin` is a seed in `packages` whose
    /// transitive dependents include `dependent` (`dependent != origin`).
    pub fn transitive_dependents_with_origins(
        &self,
        packages: &[PackageName],
    ) -> Result<Vec<(PackageName, PackageName)>, RelationshipProjectionError> {
        let seeds = self.0.ids(packages)?;
        if seeds.is_empty() {
            return Ok(Vec::new());
        }
        let state = self.0.transitive_dependents_state(&seeds);
        Ok(self.0.attributed_pairs(&state))
    }

    /// Computes both [`Self::transitive_dependents_with_origins`] and the union
    /// of [`Self::dependency_closure`] over each seed's transitive dependents
    /// (with valid seed attribution) in two `O(V + E)` traversals total.
    pub fn dependents_and_dependency_closure_with_origins(
        &self,
        packages: &[PackageName],
    ) -> Result<(AttributedPackages, AttributedPackages), RelationshipProjectionError> {
        let seeds = self.0.ids(packages)?;
        if seeds.is_empty() {
            return Ok((Vec::new(), Vec::new()));
        }
        let state = self.0.transitive_dependents_state(&seeds);
        let dependents = self.0.attributed_pairs(&state);

        let mut dep_origin: Vec<Option<ScopeId>> = vec![None; self.0.names.len()];
        let mut stack = Vec::with_capacity(dependents.len());
        let mut root_inheritor_origin: Option<ScopeId> = None;

        for (idx, attr) in state.iter().enumerate() {
            let node = ScopeId(idx);
            if let Some(origin) = attr.origin_other_than(node) {
                dep_origin[idx] = Some(origin);
                stack.push((node, origin));
                if root_inheritor_origin.is_none() && self.0.inherits_root_inputs[idx] {
                    root_inheritor_origin = Some(origin);
                }
            }
        }

        while let Some((current, origin)) = stack.pop() {
            for &target in &self.0.ordering[current.index()] {
                if dep_origin[target.index()].is_none() {
                    dep_origin[target.index()] = Some(origin);
                    stack.push((target, origin));
                    if root_inheritor_origin.is_none()
                        && self.0.inherits_root_inputs[target.index()]
                    {
                        root_inheritor_origin = Some(origin);
                    }
                }
            }
        }

        if let Some(origin) = root_inheritor_origin {
            for &root_dep in &self.0.root_ordering_inputs {
                if dep_origin[root_dep.index()].is_none() {
                    dep_origin[root_dep.index()] = Some(origin);
                }
            }
        }

        let dependent_dependencies = dep_origin
            .into_iter()
            .enumerate()
            .filter_map(|(idx, origin)| {
                let origin = origin?;
                Some((
                    self.0.names[idx].clone(),
                    self.0.names[origin.index()].clone(),
                ))
            })
            .collect();

        Ok((dependents, dependent_dependencies))
    }
}

/// Reverse input relationships used to determine affected packages. These may
/// include non-ordering relationships such as cycle-closing Cargo development
/// dependencies.
#[derive(Debug, Clone)]
pub struct AffectedRelationships(Arc<RelationshipIndex>);

impl AffectedRelationships {
    /// Extend only this affectedness query with conservative manifest inputs.
    /// The authoritative relationship index and task ordering remain unchanged.
    pub(crate) fn affected_by_with_inputs(
        &self,
        packages: &[PackageName],
        inputs: &[(PackageName, PackageName)],
    ) -> Result<Vec<PackageName>, RelationshipProjectionError> {
        let seeds = self.0.ids(packages)?;
        let mut reverse = self
            .0
            .reverse_inputs
            .iter()
            .map(|edges| edges.to_vec())
            .collect::<Vec<_>>();
        for (source, target) in inputs {
            reverse[self.0.id(target)?.index()].push(self.0.id(source)?);
        }
        let reverse = reverse
            .into_iter()
            .map(Vec::into_boxed_slice)
            .collect::<Vec<_>>()
            .into_boxed_slice();
        let mut members = closure_members(&reverse, &seeds);
        if members
            .iter()
            .zip(self.0.is_root_input_dependency.iter())
            .any(|(affected, root_input)| *affected && *root_input)
        {
            members = self.0.root_input_dependents(&reverse, &seeds);
        }
        Ok(self.0.names_from_members(&members))
    }

    /// Returns changed seeds and all transitive input dependents.
    ///
    /// If any seed is a root internal input, every inheriting identity,
    /// including the root Turbo namespace, and their dependents are affected.
    /// Empty input is valid. If any seed is unknown, no partial result is
    /// returned. Output is sorted and deduplicated.
    pub fn affected_by(
        &self,
        packages: &[PackageName],
    ) -> Result<Vec<PackageName>, RelationshipProjectionError> {
        let seeds = self.0.ids(packages)?;
        let members = if seeds
            .iter()
            .any(|seed| self.0.is_root_input_dependency[seed.index()])
        {
            self.0.root_input_dependents(&self.0.reverse_inputs, &seeds)
        } else {
            closure_members(&self.0.reverse_inputs, &seeds)
        };
        Ok(self.0.names_from_members(&members))
    }

    /// Returns dependents reached only through non-ordering input
    /// relationships. Ordinary ordering dependents are excluded so callers can
    /// preserve their existing graph-expansion behavior.
    pub fn additional_affected_by(
        &self,
        package: &PackageName,
    ) -> Result<Vec<PackageName>, RelationshipProjectionError> {
        let seed = self.0.id(package)?;
        let input_members = if self.0.is_root_input_dependency[seed.index()] {
            self.0
                .root_input_dependents(&self.0.reverse_inputs, &[seed])
        } else {
            closure_members(&self.0.reverse_inputs, &[seed])
        };
        let ordering_members = if self.0.is_root_ordering_input[seed.index()] {
            self.0
                .root_input_dependents(&self.0.reverse_ordering, &[seed])
        } else {
            closure_members(&self.0.reverse_ordering, &[seed])
        };
        let additional = input_members
            .iter()
            .zip(ordering_members)
            .map(|(input, ordering)| *input && !ordering)
            .collect::<Vec<_>>();
        Ok(self.0.names_from_members(&additional))
    }
}

/// Internal dependency inputs used by derived task hashing and I/O. These may
/// include relationships excluded from task ordering.
///
/// External lockfile closures are deliberately outside this projection.
#[derive(Debug, Clone)]
pub struct HashRelationships(Arc<RelationshipIndex>);

impl HashRelationships {
    /// Returns the full transitive internal dependency inputs, including
    /// implied root inputs when `package` inherits them, and excluding
    /// `package`.
    /// Output is sorted and deduplicated.
    pub fn dependency_inputs(
        &self,
        package: &PackageName,
    ) -> Result<Vec<PackageName>, RelationshipProjectionError> {
        self.0.transitive_input_dependencies(package)
    }

    /// Returns the sorted, deduplicated transitive internal inputs declared by
    /// the root JavaScript package. Pure native repositories return an empty
    /// vector while still recognizing [`PackageName::Root`].
    pub fn root_inputs(&self) -> Vec<PackageName> {
        self.0.names_from_ids(&self.0.root_input_dependencies)
    }
}

/// Install-oriented package relationships used by pruning.
///
/// Unlike ordering, pruning independently resolves a required peer's
/// declaration name to an authoritative same-name workspace, regardless of
/// relationship classification or ordinary graph precedence. This mirrors
/// existing prune behavior for incompatible peer specifiers and aliases.
/// Optional peers are excluded from this package-only closure.
#[derive(Debug, Clone)]
pub struct PruneRelationships(Arc<RelationshipIndex>);

impl PruneRelationships {
    /// Returns a sorted, deduplicated package closure for `mode`.
    ///
    /// The root Turbo namespace is always an implicit seed, including in pure
    /// native repositories, and its mode-appropriate dependency closure is
    /// included. Empty input therefore returns at least the root namespace. The
    /// complete seed set is traversed once. If any explicit seed is unknown, no
    /// partial result is returned.
    pub fn package_closure(
        &self,
        packages: &[PackageName],
        mode: PruneDependencyMode,
    ) -> Result<Vec<PackageName>, RelationshipProjectionError> {
        let mut seeds = self.0.ids(packages)?;
        seeds.push(self.0.root);
        let adjacency = match mode {
            PruneDependencyMode::IncludeDevDependencies => &self.0.prune_all,
            PruneDependencyMode::ProductionOnly => &self.0.prune_production,
        };
        let members = closure_members(adjacency, &seeds);
        Ok(self.0.names_from_members(&members))
    }
}

#[derive(Debug)]
pub(super) struct RelationshipProjections {
    ordering: OrderingRelationships,
    filtering: FilteringRelationships,
    affected: AffectedRelationships,
    hash: HashRelationships,
    prune: PruneRelationships,
}

impl RelationshipProjections {
    pub(super) fn build(
        repository: &RepositoryKnowledge,
        relationships: &RelationshipKnowledge,
    ) -> Self {
        let index = Arc::new(RelationshipIndex::build(repository, relationships));
        Self {
            ordering: OrderingRelationships(Arc::clone(&index)),
            filtering: FilteringRelationships(Arc::clone(&index)),
            affected: AffectedRelationships(Arc::clone(&index)),
            hash: HashRelationships(Arc::clone(&index)),
            prune: PruneRelationships(index),
        }
    }

    pub(super) fn ordering(&self) -> &OrderingRelationships {
        &self.ordering
    }

    pub(super) fn filtering(&self) -> &FilteringRelationships {
        &self.filtering
    }

    pub(super) fn affected(&self) -> &AffectedRelationships {
        &self.affected
    }

    pub(super) fn hash(&self) -> &HashRelationships {
        &self.hash
    }

    pub(super) fn prune(&self) -> &PruneRelationships {
        &self.prune
    }
}

#[cfg(test)]
mod tests {
    use turbopath::AbsoluteSystemPathBuf;

    use super::*;
    use crate::{
        knowledge::{
            PackageScopeObservation, RelationshipGroup, ScopeKind, WorkspaceRootObservation,
        },
        relationships::Relationship,
        toolchain::{ToolchainId, WorkspaceRoot},
    };

    fn name(value: &str) -> PackageName {
        PackageName::Other(value.to_string())
    }

    fn names(values: &[&str]) -> Vec<PackageName> {
        values.iter().map(|value| name(value)).collect()
    }

    fn with_root(mut values: Vec<PackageName>) -> Vec<PackageName> {
        values.push(PackageName::Root);
        values.sort();
        values
    }

    fn fixture(with_javascript_root: bool) -> RelationshipProjections {
        let root = AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" })
            .expect("test root is absolute");
        let identities = [
            "app",
            "dev",
            "optional",
            "prod",
            "required-peer",
            "optional-peer",
            "transitive",
            "root-lib",
            "cycle-a",
            "cycle-b",
            "disconnected",
            "input-only",
        ];
        let toolchain = if with_javascript_root {
            ToolchainId::JAVASCRIPT
        } else {
            ToolchainId::RUST
        };
        let observations: Vec<_> = identities
            .iter()
            .map(|identity| PackageScopeObservation {
                identity: Some((*identity).to_string()),
                name_source: None,
                definition_path: root.join_components(&[identity, "package.json"]),
                toolchain: toolchain.clone(),
                scope_kind: ScopeKind::Package,
            })
            .collect();
        let repository = RepositoryKnowledge::build(
            &root,
            with_javascript_root.then_some(Some("root".to_string())),
            &observations,
            &[WorkspaceRootObservation::new(
                WorkspaceRoot::new(
                    if with_javascript_root { "npm" } else { "cargo" },
                    root.clone(),
                ),
                toolchain,
            )],
        )
        .expect("fixture repository is valid");
        let mut groups = vec![
            RelationshipGroup::new(
                "app",
                vec![
                    Relationship::internal("prod", DependencyKind::Production),
                    Relationship::internal("dev", DependencyKind::Development),
                    Relationship::internal("optional", DependencyKind::Production),
                    Relationship::internal("required-peer", DependencyKind::Development),
                    Relationship::internal_input("input-only", DependencyKind::Development),
                    Relationship::internal(
                        "optional-peer",
                        DependencyKind::Peer { optional: true },
                    ),
                    // The same-name dev declaration wins graph precedence, but
                    // production prune still retains the authoritative workspace
                    // by the required peer's declaration name. Its incompatible
                    // specifier/classification is intentionally irrelevant.
                    Relationship::new(
                        "required-peer",
                        DependencyKind::Peer { optional: false },
                        RelationshipTarget::UnresolvedExternal {
                            name: "required-peer".to_string(),
                            specifier: "^999.0.0".to_string(),
                        },
                    ),
                    Relationship::new(
                        "prod-alias",
                        DependencyKind::Development,
                        RelationshipTarget::Internal("prod".to_string()),
                    ),
                    Relationship::new(
                        "dev-prod-alias",
                        DependencyKind::Production,
                        RelationshipTarget::Internal("dev".to_string()),
                    ),
                    Relationship::new(
                        "external",
                        DependencyKind::Production,
                        RelationshipTarget::UnresolvedExternal {
                            name: "external".to_string(),
                            specifier: "1.0.0".to_string(),
                        },
                    ),
                ],
            ),
            RelationshipGroup::new(
                "prod",
                vec![Relationship::internal(
                    "transitive",
                    DependencyKind::Production,
                )],
            ),
            RelationshipGroup::new(
                "cycle-a",
                vec![
                    Relationship::internal("cycle-a", DependencyKind::Production),
                    Relationship::internal("cycle-b", DependencyKind::Production),
                ],
            ),
            RelationshipGroup::new(
                "cycle-b",
                vec![Relationship::internal(
                    "cycle-a",
                    DependencyKind::Production,
                )],
            ),
        ];
        if with_javascript_root {
            groups.push(RelationshipGroup::new(
                "//",
                vec![
                    Relationship::internal("root-lib", DependencyKind::Production),
                    Relationship::internal_input("optional-peer", DependencyKind::Development),
                ],
            ));
        }
        let relationships =
            RelationshipKnowledge::build(&repository, groups).expect("relationships are valid");
        RelationshipProjections::build(&repository, &relationships)
    }

    #[test]
    fn static_inputs_extend_affectedness_without_mutating_authoritative_projections() {
        let projections = fixture(false);
        let seeds = names(&["disconnected"]);
        let ordering_before = projections
            .ordering()
            .direct_dependencies(&name("app"))
            .unwrap()
            .cloned()
            .collect::<Vec<_>>();
        assert_eq!(
            projections
                .affected()
                .affected_by_with_inputs(&seeds, &[(name("app"), name("disconnected"))]),
            Ok(names(&["app", "disconnected"]))
        );
        assert_eq!(projections.affected().affected_by(&seeds), Ok(seeds));
        assert_eq!(
            projections
                .ordering()
                .direct_dependencies(&name("app"))
                .unwrap()
                .cloned()
                .collect::<Vec<_>>(),
            ordering_before
        );
        assert!(
            projections
                .affected()
                .affected_by_with_inputs(&[], &[(name("missing"), name("app"))])
                .is_err()
        );
    }

    #[test]
    fn static_inputs_propagate_into_global_root_inputs() {
        let projections = fixture(true);
        assert_eq!(
            projections.affected().affected_by_with_inputs(
                &names(&["disconnected"]),
                &[(name("root-lib"), name("disconnected"))]
            ),
            projections.affected().affected_by(&names(&["root-lib"]))
        );
    }

    #[test]
    fn projections_match_order_filter_affected_hash_and_prune_semantics() {
        let projections = fixture(true);
        let app = name("app");

        assert_eq!(
            projections
                .ordering()
                .direct_dependencies(&app)
                .map(|dependencies| dependencies.cloned().collect::<Vec<_>>()),
            Ok(names(&["dev", "optional", "prod", "required-peer"]))
        );
        assert_eq!(
            projections
                .ordering()
                .direct_dependencies(&name("disconnected"))
                .map(|dependencies| dependencies.cloned().collect::<Vec<_>>()),
            Ok(Vec::new())
        );
        let transitive = names(&[
            "dev",
            "optional",
            "prod",
            "required-peer",
            "root-lib",
            "transitive",
        ]);
        assert_eq!(
            projections.filtering().transitive_dependencies(&app),
            Ok(transitive.clone())
        );
        let mut hash_inputs = transitive;
        hash_inputs.push(name("input-only"));
        hash_inputs.push(name("optional-peer"));
        hash_inputs.sort();
        assert_eq!(projections.hash().dependency_inputs(&app), Ok(hash_inputs));
        assert_eq!(
            projections.hash().root_inputs(),
            names(&["optional-peer", "root-lib"])
        );
        assert_eq!(
            projections
                .filtering()
                .dependency_closure(std::slice::from_ref(&app)),
            Ok(names(&[
                "app",
                "dev",
                "optional",
                "prod",
                "required-peer",
                "root-lib",
                "transitive"
            ]))
        );
        assert_eq!(
            projections.affected().affected_by(&[name("transitive")]),
            Ok(names(&["app", "prod", "transitive"]))
        );
        assert_eq!(
            projections.affected().affected_by(&[name("input-only")]),
            Ok(names(&["app", "input-only"]))
        );
        assert_eq!(
            projections
                .affected()
                .additional_affected_by(&name("input-only")),
            Ok(names(&["app"]))
        );
        assert_eq!(
            projections
                .affected()
                .additional_affected_by(&name("transitive")),
            Ok(Vec::new())
        );
        assert_eq!(
            projections
                .affected()
                .additional_affected_by(&name("optional-peer")),
            Ok(with_root(names(&[
                "app",
                "cycle-a",
                "cycle-b",
                "dev",
                "disconnected",
                "input-only",
                "optional",
                "prod",
                "required-peer",
                "root-lib",
                "transitive",
            ])))
        );
        assert_eq!(
            projections.prune().package_closure(
                std::slice::from_ref(&app),
                PruneDependencyMode::IncludeDevDependencies,
            ),
            Ok(with_root(names(&[
                "app",
                "dev",
                "optional",
                "prod",
                "required-peer",
                "root-lib",
                "transitive",
            ])))
        );
        assert_eq!(
            projections
                .prune()
                .package_closure(&[app], PruneDependencyMode::ProductionOnly,),
            Ok(with_root(names(&[
                "app",
                "optional",
                "prod",
                "required-peer",
                "root-lib",
                "transitive",
            ])))
        );
    }

    #[test]
    fn root_implication_cycles_self_edges_and_unknown_batches_are_exact() {
        let projections = fixture(true);
        let root_lib = name("root-lib");
        let cycle_a = name("cycle-a");
        let all_but_root_lib = projections
            .filtering()
            .transitive_dependents(&root_lib)
            .expect("root-lib is authoritative");
        assert_eq!(all_but_root_lib.len(), 12);
        assert!(!all_but_root_lib.contains(&root_lib));
        assert_eq!(
            projections.filtering().transitive_dependencies(&cycle_a),
            Ok(names(&["cycle-b", "root-lib"]))
        );
        assert_eq!(
            projections.prune().package_closure(
                std::slice::from_ref(&cycle_a),
                PruneDependencyMode::IncludeDevDependencies,
            ),
            Ok(with_root(names(&["cycle-a", "cycle-b", "root-lib"])))
        );
        assert_eq!(
            projections.affected().affected_by(&[root_lib]),
            Ok(with_root(names(&[
                "app",
                "cycle-a",
                "cycle-b",
                "dev",
                "disconnected",
                "input-only",
                "optional",
                "optional-peer",
                "prod",
                "required-peer",
                "root-lib",
                "transitive",
            ])))
        );
        let unknown = name("missing");
        assert!(matches!(
            projections.ordering().direct_dependencies(&unknown),
            Err(RelationshipProjectionError::UnknownPackage(package)) if package == unknown
        ));
        assert_eq!(
            projections.filtering().transitive_dependencies(&unknown),
            Err(RelationshipProjectionError::UnknownPackage(unknown.clone()))
        );
        assert_eq!(
            projections.filtering().transitive_dependents(&unknown),
            Err(RelationshipProjectionError::UnknownPackage(unknown.clone()))
        );
        assert_eq!(
            projections.affected().additional_affected_by(&unknown),
            Err(RelationshipProjectionError::UnknownPackage(unknown.clone()))
        );
        assert_eq!(
            projections.hash().dependency_inputs(&unknown),
            Err(RelationshipProjectionError::UnknownPackage(unknown.clone()))
        );
        assert_eq!(
            projections
                .filtering()
                .dependency_closure(&[cycle_a.clone(), unknown.clone()]),
            Err(RelationshipProjectionError::UnknownPackage(unknown.clone()))
        );
        assert_eq!(
            projections
                .affected()
                .affected_by(&[cycle_a.clone(), unknown.clone()]),
            Err(RelationshipProjectionError::UnknownPackage(unknown.clone()))
        );
        assert_eq!(
            projections.prune().package_closure(
                &[cycle_a, unknown.clone()],
                PruneDependencyMode::IncludeDevDependencies,
            ),
            Err(RelationshipProjectionError::UnknownPackage(unknown))
        );
    }

    #[test]
    fn pure_native_generation_keeps_root_namespace_without_declared_edges() {
        let projections = fixture(false);
        assert_eq!(
            projections
                .ordering()
                .direct_dependencies(&PackageName::Root)
                .map(|dependencies| dependencies.cloned().collect::<Vec<_>>()),
            Ok(Vec::new())
        );
        assert!(projections.hash().root_inputs().is_empty());
        assert_eq!(
            projections
                .prune()
                .package_closure(&[], PruneDependencyMode::IncludeDevDependencies,),
            Ok(vec![PackageName::Root])
        );
        assert_eq!(
            projections.affected().affected_by(&[name("disconnected")]),
            Ok(names(&["disconnected"]))
        );
        assert_eq!(
            projections.filtering().dependency_closure(&[]),
            Ok(Vec::new())
        );
    }

    #[test]
    fn multi_source_filtering_methods_match_per_seed_oracle() {
        for with_js_root in [false, true] {
            let projections = fixture(with_js_root);
            let filtering = projections.filtering();
            let seed_sets: Vec<Vec<PackageName>> = vec![
                vec![],
                names(&["app"]),
                names(&["transitive"]),
                names(&["prod", "transitive"]),
                names(&["cycle-a"]),
                names(&["cycle-a", "cycle-a"]),
                names(&["cycle-a", "cycle-b"]),
                names(&["root-lib"]),
                names(&["root-lib", "disconnected"]),
                names(&["root-lib", "prod", "cycle-a"]),
                vec![PackageName::Root, name("prod")],
                names(&["disconnected", "optional"]),
            ];

            for seeds in &seed_sets {
                // Oracle: transitive_dependents_of & transitive_dependents_with_origins
                let mut expected_dependents = std::collections::BTreeSet::new();
                let mut expected_dep_deps = std::collections::BTreeSet::new();
                let mut expected_deps = std::collections::BTreeSet::new();
                for seed in seeds {
                    let seed_deps = filtering.transitive_dependencies(seed).unwrap();
                    expected_deps.extend(seed_deps);
                    let seed_dependents = filtering.transitive_dependents(seed).unwrap();
                    if !seed_dependents.is_empty() {
                        expected_dep_deps
                            .extend(filtering.dependency_closure(&seed_dependents).unwrap());
                    }
                    expected_dependents.extend(seed_dependents);
                }

                let actual_dependents = filtering.transitive_dependents_of(seeds).unwrap();
                assert_eq!(
                    actual_dependents,
                    expected_dependents.iter().cloned().collect::<Vec<_>>(),
                    "with_js_root={with_js_root}, seeds={seeds:?}"
                );

                let actual_deps_with_origins = filtering
                    .transitive_dependencies_with_origins(seeds)
                    .unwrap();
                assert_eq!(
                    actual_deps_with_origins
                        .iter()
                        .map(|(dep, _)| dep.clone())
                        .collect::<std::collections::BTreeSet<_>>(),
                    expected_deps,
                    "deps mismatch with_js_root={with_js_root}, seeds={seeds:?}"
                );
                for (dep, origin) in &actual_deps_with_origins {
                    assert!(seeds.contains(origin));
                    assert_ne!(dep, origin);
                    assert!(
                        filtering
                            .transitive_dependencies(origin)
                            .unwrap()
                            .contains(dep),
                        "{dep} is not a transitive dependency of attributed origin {origin}"
                    );
                }

                let actual_dependents_with_origins =
                    filtering.transitive_dependents_with_origins(seeds).unwrap();
                let (combined_dependents, combined_dep_deps) = filtering
                    .dependents_and_dependency_closure_with_origins(seeds)
                    .unwrap();
                assert_eq!(actual_dependents_with_origins, combined_dependents);
                assert_eq!(
                    combined_dependents
                        .iter()
                        .map(|(d, _)| d.clone())
                        .collect::<std::collections::BTreeSet<_>>(),
                    expected_dependents
                );
                for (dependent, origin) in &combined_dependents {
                    assert!(seeds.contains(origin));
                    assert_ne!(dependent, origin);
                    assert!(
                        filtering
                            .transitive_dependents(origin)
                            .unwrap()
                            .contains(dependent),
                        "{dependent} is not a transitive dependent of attributed origin {origin}"
                    );
                }

                assert_eq!(
                    combined_dep_deps
                        .iter()
                        .map(|(d, _)| d.clone())
                        .collect::<std::collections::BTreeSet<_>>(),
                    expected_dep_deps
                );
                for (pkg, origin) in &combined_dep_deps {
                    assert!(seeds.contains(origin));
                    let origin_dependents = filtering.transitive_dependents(origin).unwrap();
                    assert!(!origin_dependents.is_empty());
                    assert!(
                        filtering
                            .dependency_closure(&origin_dependents)
                            .unwrap()
                            .contains(pkg),
                        "{pkg} is not in dependency_closure(transitive_dependents({origin}))"
                    );
                }
            }

            let unknown = name("missing");
            assert_eq!(
                filtering.transitive_dependents_of(&[name("app"), unknown.clone()]),
                Err(RelationshipProjectionError::UnknownPackage(unknown.clone()))
            );
            assert_eq!(
                filtering.transitive_dependencies_with_origins(&[name("app"), unknown.clone()]),
                Err(RelationshipProjectionError::UnknownPackage(unknown.clone()))
            );
            assert_eq!(
                filtering.transitive_dependents_with_origins(&[name("app"), unknown.clone()]),
                Err(RelationshipProjectionError::UnknownPackage(unknown.clone()))
            );
            assert_eq!(
                filtering.dependents_and_dependency_closure_with_origins(&[
                    name("app"),
                    unknown.clone()
                ]),
                Err(RelationshipProjectionError::UnknownPackage(unknown))
            );
        }
    }
}
