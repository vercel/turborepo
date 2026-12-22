//! Filter pattern parsing and resolution.
//!
//! This module handles --filter flag parsing and package filtering.

use std::{
    collections::{HashMap, HashSet},
    path::Path,
    str::FromStr,
};

use miette::Diagnostic;
use tracing::debug;
use turbopath::{AbsoluteSystemPath, AbsoluteSystemPathBuf, AnchoredSystemPathBuf};
use turborepo_repository::{
    change_mapper::{ChangeMapError, PackageInclusionReason, merge_changed_packages},
    package_graph::{PackageGraph, PackageName},
};
use turborepo_types::FilterMode;
use wax::Program;

use crate::{
    change_detector::GitChangeDetector,
    simple_glob::{Match, SimpleGlob},
    target_selector::{GitRange, InvalidSelectorError, TargetSelector},
};

/// Package inference for directory-based filtering.
pub struct PackageInference {
    package_names: Vec<String>,
    directory_root: AnchoredSystemPathBuf,
}

impl PackageInference {
    // calculate, based on the directory that global turbo was invoked in,
    // the pieces of a filter spec that we will infer. If turbo was invoked
    // somewhere between the root and packages, scope turbo invocations to the
    // packages below where turbo was invoked. If turbo was invoked at or within
    // a package directory, scope the invocation to every package at that directory.
    pub fn calculate(
        turbo_root: &AbsoluteSystemPath,
        pkg_inference_path: &AnchoredSystemPathBuf,
        pkg_graph: &PackageGraph,
    ) -> Self {
        debug!(
            "Using {} as a basis for selecting packages",
            pkg_inference_path
        );
        let full_inference_path = turbo_root.resolve(pkg_inference_path);

        // Keep every package at the most specific directory containing cwd.
        // Different toolchains may contribute distinct identities at the same path.
        let mut best_match: Option<(Vec<PackageName>, AnchoredSystemPathBuf)> = None;

        for (graph_name, package_path) in pkg_graph.package_scope_directories() {
            if !pkg_graph.is_real_package(&graph_name) {
                continue;
            }
            let pkg_path = turbo_root.resolve(package_path);

            // Check if the inference path is inside this package (pkg_path is a prefix of
            // full_inference_path)
            let inferred_path_is_below = pkg_path.contains(&full_inference_path);

            // We skip over the root package as the inferred path will always be below it
            if inferred_path_is_below && (&pkg_path as &AbsoluteSystemPath) != turbo_root {
                // This package contains the inference path. Track it if it's a better
                // (longer/more specific) match than what we've found so far.
                let package_depth = package_path.components().count();
                let is_better_match = match &best_match {
                    None => true,
                    Some((_, existing_path)) => package_depth > existing_path.components().count(),
                };

                if is_better_match {
                    best_match = Some((vec![graph_name], package_path.to_owned()));
                } else if let Some((names, directory)) = &mut best_match
                    && &**directory == package_path
                {
                    names.push(graph_name);
                }
            }
        }

        if let Some((packages, directory_root)) = best_match {
            // Inference selects identities, not every package sharing a bare name.
            let mut package_names = packages
                .iter()
                .filter_map(|package| {
                    pkg_graph
                        .package_selectors(package)
                        .map(|(_, qualified)| qualified)
                })
                .collect::<Vec<_>>();
            // Selector expansion must not depend on contributor discovery order.
            package_names.sort();
            return Self {
                package_names,
                directory_root,
            };
        }

        Self {
            package_names: Vec::new(),
            directory_root: pkg_inference_path.to_owned(),
        }
    }

    pub fn apply(
        &self,
        mut selector: TargetSelector,
    ) -> Result<Vec<TargetSelector>, ResolutionError> {
        // Explicit name patterns bypass inference.
        if !selector.name_pattern.is_empty() || selector.tag.is_some() {
            return Ok(vec![selector]);
        }

        // Infer package names with no directory filter, or when navigating up
        // (backwards compatibility). Local directory filters such as ./* instead
        // explicitly select packages relative to the inferred directory.
        let should_inject_names = !self.package_names.is_empty()
            && match selector.parent_dir.as_deref() {
                None => true,
                Some(parent_dir) => parent_dir.as_str().starts_with(".."),
            };

        if let Some(parent_dir) = selector.parent_dir.as_deref() {
            let repo_relative_parent_dir = self.directory_root.join(parent_dir);
            let clean_parent_dir = path_clean::clean(Path::new(repo_relative_parent_dir.as_path()))
                .into_os_string()
                .into_string()
                .map_err(|_| {
                    ResolutionError::InvalidSelector(InvalidSelectorError::InvalidAnchoredPath(
                        repo_relative_parent_dir.as_str().to_string(),
                    ))
                })?;
            selector.parent_dir = Some(
                AnchoredSystemPathBuf::try_from(clean_parent_dir.as_str()).map_err(|_| {
                    ResolutionError::InvalidSelector(InvalidSelectorError::InvalidAnchoredPath(
                        clean_parent_dir.clone(),
                    ))
                })?,
            );
        } else if self.package_names.is_empty() {
            // Outside a package, infer every package below the current directory.
            let mut parent_dir = self.directory_root.clone();
            parent_dir.push("**");
            selector.parent_dir = Some(parent_dir);
        }

        if should_inject_names {
            // Expand rather than inventing a name glob: each package keeps the
            // original selector's dependency, exclusion, and Git-range modifiers.
            Ok(self
                .package_names
                .iter()
                .map(|name| TargetSelector {
                    name_pattern: name.clone(),
                    ..selector.clone()
                })
                .collect())
        } else {
            Ok(vec![selector])
        }
    }
}

/// Resolves filter patterns to package sets.
pub struct FilterResolver<'a, T: GitChangeDetector> {
    pkg_graph: &'a PackageGraph,
    turbo_root: &'a AbsoluteSystemPath,
    inference: Option<PackageInference>,
    change_detector: T,
}

impl<'a, T: GitChangeDetector> FilterResolver<'a, T> {
    pub fn new_with_change_detector(
        pkg_graph: &'a PackageGraph,
        turbo_root: &'a AbsoluteSystemPath,
        inference: Option<PackageInference>,
        change_detector: T,
    ) -> Self {
        Self {
            pkg_graph,
            turbo_root,
            inference,
            change_detector,
        }
    }

    /// Resolve the set of packages matching the given filter patterns.
    ///
    /// Returns the matched packages alongside a [`FilterMode`] that
    /// describes the kind of filter that was applied. The caller uses
    /// `FilterMode` to decide whether root tasks should be injected
    /// without re-parsing raw filter strings.
    ///
    /// Root (`//`) is never included in the returned package set — the
    /// caller is responsible for adding it when appropriate (see
    /// `RunBuilder::calculate_filtered_packages`).
    pub fn resolve(
        &self,
        affected: &Option<(Option<String>, Option<String>)>,
        patterns: &[String],
    ) -> Result<(HashMap<PackageName, PackageInclusionReason>, FilterMode), ResolutionError> {
        let is_all_packages = patterns.is_empty() && self.inference.is_none() && affected.is_none();

        if is_all_packages {
            let packages = self
                .selectable_packages()
                .map(|name| {
                    (
                        name,
                        PackageInclusionReason::IncludedByFilter {
                            filters: patterns.to_vec(),
                        },
                    )
                })
                .collect();
            return Ok((packages, FilterMode::AllPackages));
        }

        // Parse selectors once — reused for both mode classification and resolution.
        let selectors: Vec<TargetSelector> = patterns
            .iter()
            .map(|pattern| TargetSelector::from_str(pattern))
            .collect::<Result<Vec<_>, _>>()?;

        let mode = self.classify_filter_mode(&selectors, affected);

        let affected_selector = affected.as_ref().map(|(from_ref, to_ref)| TargetSelector {
            git_range: Some(GitRange {
                from_ref: from_ref.clone(),
                to_ref: to_ref.clone(),
                include_uncommitted: true,
                allow_unknown_objects: true,
                merge_base: true,
            }),
            include_dependents: true,
            ..Default::default()
        });

        if let Some(affected_sel) = affected_selector {
            let affected_pkgs = self.filter_graph(vec![affected_sel])?;

            if selectors.is_empty() {
                if self.inference.is_none() {
                    return Ok((affected_pkgs, mode));
                }

                let inferred_pkgs = self.get_filtered_packages(vec![])?;
                let packages = affected_pkgs
                    .into_iter()
                    .filter(|(name, _)| inferred_pkgs.contains_key(name))
                    .collect();
                return Ok((packages, mode));
            }

            // Explicit include/exclude ordering that mirrors task_filter.rs:
            //   (filter_includes ∩ affected) - filter_excludes
            let (include_sels, exclude_sels): (Vec<_>, Vec<_>) =
                selectors.into_iter().partition(|s| !s.exclude);

            let included = if include_sels.is_empty() {
                // No include selectors → start from full affected set
                affected_pkgs
            } else {
                let filter_pkgs = self.get_filtered_packages(include_sels)?;
                filter_pkgs
                    .into_iter()
                    .filter(|(name, _)| affected_pkgs.contains_key(name))
                    .collect()
            };

            if exclude_sels.is_empty() {
                return Ok((included, mode));
            }

            // Resolve exclude selectors to the set of package names to subtract.
            // Flip the exclude flag so filter_graph resolves them as normal
            // includes — we just need the matching package names.
            let exclude_names: HashSet<PackageName> = {
                let as_includes: Vec<_> = exclude_sels
                    .into_iter()
                    .map(|mut s| {
                        s.exclude = false;
                        s
                    })
                    .collect();
                self.get_filtered_packages(as_includes)?
                    .into_keys()
                    .collect()
            };

            let packages = included
                .into_iter()
                .filter(|(name, _)| !exclude_names.contains(name))
                .collect();

            return Ok((packages, mode));
        }

        let packages = self.get_filtered_packages(selectors)?;
        Ok((packages, mode))
    }

    /// Classify the filter mode from parsed selectors.
    ///
    /// Only patterns from the CLI are considered — affected ranges and
    /// package inference are separate selection mechanisms that always
    /// produce an explicit selection.
    fn classify_filter_mode(
        &self,
        pattern_selectors: &[TargetSelector],
        affected: &Option<(Option<String>, Option<String>)>,
    ) -> FilterMode {
        if self.inference.is_some() || affected.is_some() || pattern_selectors.is_empty() {
            return FilterMode::ExplicitSelection;
        }

        if pattern_selectors.iter().all(|s| s.exclude) {
            let root_excluded = pattern_selectors
                .iter()
                .any(|s| self.selector_matches_root(s));
            FilterMode::ExcludeOnly { root_excluded }
        } else {
            FilterMode::ExplicitSelection
        }
    }

    /// Check whether a selector would match the root package.
    ///
    /// Uses the same glob matching as `match_package_names` for name
    /// patterns, and checks `parent_dir` for the repo root directory.
    fn selector_matches_root(&self, selector: &TargetSelector) -> bool {
        if !selector.name_pattern.is_empty()
            && let Ok(matcher) = SimpleGlob::new(&selector.name_pattern)
            && matcher.is_match(PackageName::Root.as_ref())
        {
            return true;
        }

        if let Some(ref parent_dir) = selector.parent_dir {
            let dir_str = parent_dir.as_str();
            if dir_str == "." || dir_str.is_empty() {
                return true;
            }
        }

        false
    }

    fn get_filtered_packages(
        &self,
        selectors: Vec<TargetSelector>,
    ) -> Result<HashMap<PackageName, PackageInclusionReason>, ResolutionError> {
        let (_prod_selectors, all_selectors) = self
            .apply_inference(selectors)?
            .into_iter()
            .partition::<Vec<_>, _>(|t| t.follow_prod_deps_only);

        if !all_selectors.is_empty() {
            self.filter_graph(all_selectors)
        } else {
            Ok(Default::default())
        }
    }

    fn apply_inference(
        &self,
        selectors: Vec<TargetSelector>,
    ) -> Result<Vec<TargetSelector>, ResolutionError> {
        let inference = match self.inference {
            Some(ref inference) => inference,
            None => return Ok(selectors),
        };

        // if there is no selector provided, synthesize one
        let selectors = if selectors.is_empty() {
            vec![Default::default()]
        } else {
            selectors
        };

        let mut inferred_selectors = Vec::with_capacity(selectors.len());
        for selector in selectors {
            inferred_selectors.extend(inference.apply(selector)?);
        }

        Ok(inferred_selectors)
    }

    fn filter_graph(
        &self,
        selectors: Vec<TargetSelector>,
    ) -> Result<HashMap<PackageName, PackageInclusionReason>, ResolutionError> {
        let (include_selectors, exclude_selectors) =
            selectors.into_iter().partition::<Vec<_>, _>(|t| !t.exclude);
        // Inference can expand one Git selector into several package selectors.
        // Reuse one change snapshot per complete range within this filter pass.
        let mut changes_by_range = HashMap::new();

        let mut include = if !include_selectors.is_empty() {
            // TODO: add telemetry for each selector
            self.filter_graph_with_selectors(include_selectors, &mut changes_by_range)?
        } else {
            self.selectable_packages()
                .map(|name| {
                    (
                        name,
                        PackageInclusionReason::IncludedByFilter {
                            filters: exclude_selectors
                                .iter()
                                .map(|s| s.raw.to_string())
                                .collect(),
                        },
                    )
                })
                .collect()
        };

        // We want to just collect the names, not the reasons, so when we check for
        // inclusion we don't need to check the reason
        let exclude: HashSet<PackageName> = self
            .filter_graph_with_selectors(exclude_selectors, &mut changes_by_range)?
            .into_keys()
            .collect();

        include.retain(|i, _| !exclude.contains(i));

        Ok(include)
    }

    fn filter_graph_with_selectors(
        &self,
        selectors: Vec<TargetSelector>,
        changes_by_range: &mut HashMap<GitRange, HashMap<PackageName, PackageInclusionReason>>,
    ) -> Result<HashMap<PackageName, PackageInclusionReason>, ResolutionError> {
        let mut unmatched_selectors = Vec::new();
        let mut walked_dependencies = HashMap::new();
        let mut walked_dependents = HashMap::new();
        let mut walked_dependent_dependencies = HashMap::new();
        let mut cherry_picked_packages = HashMap::new();

        let empty_changes = HashMap::new();
        for selector in selectors {
            let changed_packages = if let Some(range) = &selector.git_range {
                match changes_by_range.entry(range.clone()) {
                    std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                    std::collections::hash_map::Entry::Vacant(entry) => {
                        entry.insert(self.packages_changed_in_range(range)?)
                    }
                }
            } else {
                &empty_changes
            };
            let selector_packages = self.filter_graph_with_selector(&selector, changed_packages)?;

            if selector_packages.is_empty() {
                unmatched_selectors.push(selector);
                continue;
            }

            for (package, reason) in selector_packages {
                if selector.include_dependencies {
                    let dependencies = self
                        .pkg_graph
                        .filtering_relationships()
                        .transitive_dependencies(&package)?
                        .into_iter()
                        .map(|dependency| {
                            (
                                dependency,
                                // While we're adding dependencies, from their
                                // perspective, they were changed because
                                // of a *dependent*
                                PackageInclusionReason::DependentChanged {
                                    dependent: package.to_owned(),
                                },
                            )
                        })
                        .collect::<Vec<_>>();

                    // Merge the explicit, validated filtering projection.
                    merge_changed_packages(&mut walked_dependencies, dependencies);
                }

                if selector.include_dependents {
                    let dependents = self
                        .pkg_graph
                        .filtering_relationships()
                        .transitive_dependents(&package)?;
                    for dependent in &dependents {
                        walked_dependents.insert(
                            dependent.clone(),
                            // While we're adding dependents, from their
                            // perspective, they were changed because
                            // of a *dependency*
                            PackageInclusionReason::DependencyChanged {
                                dependency: package.to_owned(),
                            },
                        );
                    }

                    // Get the dependents' dependencies with a single
                    // multi-source traversal instead of one traversal per
                    // dependent. The closure includes the dependents
                    // themselves, but they already carry the same inclusion
                    // reason via `walked_dependents`, which takes precedence
                    // in the merge below. Like the dependency projection, the root
                    // package's own dependencies count as implied
                    // dependencies of every dependent.
                    if selector.include_dependencies && !dependents.is_empty() {
                        let dependent_dependencies = self
                            .pkg_graph
                            .filtering_relationships()
                            .dependency_closure(&dependents)?
                            .into_iter()
                            .map(|name| {
                                (
                                    name,
                                    PackageInclusionReason::DependencyChanged {
                                        dependency: package.to_owned(),
                                    },
                                )
                            })
                            .collect::<HashSet<_>>();

                        merge_changed_packages(
                            &mut walked_dependent_dependencies,
                            dependent_dependencies,
                        );
                    }
                }

                if (selector.include_dependents || selector.include_dependencies)
                    && !selector.exclude_self
                {
                    // if we are including dependents or dependencies, and we are not excluding
                    // ourselves, then we should add ourselves to the list of packages
                    walked_dependencies.insert(package, reason);
                } else if !selector.include_dependencies && !selector.include_dependents {
                    // if we are neither including dependents or dependencies, then
                    // add  to the list of cherry picked packages
                    cherry_picked_packages.insert(package, reason);
                }
            }
        }

        let mut all_packages = HashMap::new();
        merge_changed_packages(&mut all_packages, walked_dependencies);
        merge_changed_packages(&mut all_packages, walked_dependents);
        merge_changed_packages(&mut all_packages, walked_dependent_dependencies);
        merge_changed_packages(&mut all_packages, cherry_picked_packages);

        Ok(all_packages)
    }

    fn filter_graph_with_selector(
        &self,
        selector: &TargetSelector,
        changed_packages: &HashMap<PackageName, PackageInclusionReason>,
    ) -> Result<HashMap<PackageName, PackageInclusionReason>, ResolutionError> {
        if selector.match_dependencies {
            self.filter_subtrees_with_selector(selector, changed_packages)
        } else {
            self.filter_nodes_with_selector(selector, changed_packages)
        }
    }

    /// returns the set of nodes where the node or any of its dependencies match
    /// the selector.
    ///
    /// Example:
    /// a -> b -> c
    /// a -> d
    ///
    /// filter(b) = {a, b, c}
    /// filter(d) = {a, d}
    fn filter_subtrees_with_selector(
        &self,
        selector: &TargetSelector,
        changed_packages: &HashMap<PackageName, PackageInclusionReason>,
    ) -> Result<HashMap<PackageName, PackageInclusionReason>, ResolutionError> {
        let mut entry_packages = HashMap::new();

        // Compile glob pattern ONCE outside the loop to avoid O(n) compilation overhead
        let parent_dir_matcher = selector
            .parent_dir
            .as_deref()
            .map(|parent_dir| {
                let path = parent_dir.to_unix();
                wax::Glob::new(path.as_str()).map(wax::Glob::into_owned)
            })
            .transpose()?;

        for name in self.all_packages() {
            if let Some((parent_dir, matcher)) = selector
                .parent_dir
                .as_ref()
                .zip(parent_dir_matcher.as_ref())
            {
                let matches = if name == PackageName::Root {
                    // Root-directory selectors address the root Turbo task
                    // namespace even when no root JavaScript scope exists.
                    matcher.matched(&Path::new(".").into()).is_some()
                } else {
                    self.pkg_graph
                        .package_view(&name)
                        .and_then(|view| view.directory())
                        .is_some_and(|path| matcher.is_match(path.as_path()))
                };

                if matches {
                    entry_packages.insert(
                        name,
                        PackageInclusionReason::InFilteredDirectory {
                            directory: parent_dir.to_owned(),
                        },
                    );
                }
            } else {
                entry_packages.insert(
                    name,
                    PackageInclusionReason::IncludedByFilter {
                        filters: vec![selector.raw.to_string()],
                    },
                );
            }
        }

        // if we have a filter, use it to filter the entry packages
        let filtered_entry_packages = if !selector.name_pattern.is_empty() {
            self.match_package_names(&selector.name_pattern, entry_packages)?
        } else {
            entry_packages
        };

        // A package is selected if it is itself changed (unless excluded) or
        // if it transitively depends on a changed package. Answering the
        // latter with reverse traversals from the changed set is much cheaper
        // than computing a forward dependency closure for every candidate
        // package: the changed set is typically far smaller than the package
        // count. The reverse filtering projection matches forward dependency
        // semantics, including treating the root package's dependencies as implied
        // dependencies of every package.
        let mut dependent_on_changed = HashSet::new();
        for changed_package in changed_packages.keys() {
            for ancestor in self
                .pkg_graph
                .filtering_relationships()
                .transitive_dependents(changed_package)?
            {
                // Filtering projections never include the package itself, so a
                // package's own change must not mark it as depending on a
                // changed package; self-selection is handled below.
                dependent_on_changed.insert(ancestor);
            }
        }

        let mut roots = HashMap::new();
        for (package, reason) in filtered_entry_packages {
            let self_matched = !selector.exclude_self && changed_packages.contains_key(&package);
            if self_matched || dependent_on_changed.contains(&package) {
                roots.insert(package, reason);
            }
        }

        Ok(roots)
    }

    fn filter_nodes_with_selector(
        &self,
        selector: &TargetSelector,
        changed_packages: &HashMap<PackageName, PackageInclusionReason>,
    ) -> Result<HashMap<PackageName, PackageInclusionReason>, ResolutionError> {
        let mut entry_packages = HashMap::new();
        let mut selector_valid = false;

        let parent_dir_unix = selector.parent_dir.as_deref().map(|path| path.to_unix());
        let parent_dir_globber = parent_dir_unix
            .as_deref()
            .map(|path| {
                wax::Glob::new(path.as_str()).map_err(|err| ResolutionError::InvalidDirectoryGlob {
                    glob: path.as_str().to_string(),
                    err: Box::new(err),
                })
            })
            .transpose()?;

        if let Some(globber) = parent_dir_globber.clone() {
            let (base, _) = globber.partition();
            // wax takes a unix-like glob, but partition will return a system path.
            // Keep leading `.` and `..` components while rejecting absolute paths.
            let base = base.to_str().ok_or_else(|| {
                ResolutionError::InvalidSelector(InvalidSelectorError::InvalidAnchoredPath(
                    base.to_string_lossy().into_owned(),
                ))
            })?;
            let base = AnchoredSystemPathBuf::try_from(base).map_err(|_| {
                ResolutionError::InvalidSelector(InvalidSelectorError::InvalidAnchoredPath(
                    base.to_string(),
                ))
            })?;
            // need to join this with globbing's current dir :)
            let path = self.turbo_root.resolve(&base);
            if !path.exists() {
                return Err(ResolutionError::DirectoryDoesNotExist(path));
            }
        }

        if selector.git_range.is_some() {
            selector_valid = true;
            let package_path_lookup = self
                .pkg_graph
                .package_scope_directories()
                .collect::<HashMap<_, _>>();

            for (package, reason) in changed_packages
                .iter()
                .map(|(package, reason)| (package.clone(), reason.clone()))
            {
                if let Some(parent_dir_globber) = parent_dir_globber.as_ref() {
                    if package == PackageName::Root {
                        // `{.}` addresses the root Turbo namespace even when
                        // there is no root JavaScript package.
                        if parent_dir_globber.matched(&Path::new(".").into()).is_some() {
                            entry_packages.insert(package, reason);
                        }
                    } else {
                        let path = package_path_lookup
                            .get(&package)
                            .ok_or(ResolutionError::MissingPackageInfo(package.to_string()))?;

                        if parent_dir_globber.is_match(path.as_path()) {
                            entry_packages.insert(package, reason);
                        }
                    }
                } else {
                    entry_packages.insert(package, reason);
                }
            }
        } else if let Some((parent_dir, parent_dir_globber)) = selector
            .parent_dir
            .as_deref()
            .zip(parent_dir_globber.as_ref())
        {
            selector_valid = true;
            if parent_dir.as_str() == "." {
                entry_packages.insert(
                    PackageName::Root,
                    PackageInclusionReason::InFilteredDirectory {
                        directory: parent_dir.to_owned(),
                    },
                );
            } else {
                for (name, _) in self
                    .pkg_graph
                    .package_scope_directories()
                    .filter(|(_, path)| parent_dir_globber.is_match(path.as_path()))
                {
                    entry_packages.insert(
                        name,
                        PackageInclusionReason::InFilteredDirectory {
                            directory: parent_dir.to_owned(),
                        },
                    );
                }
            }
        }

        if !selector.name_pattern.is_empty() {
            if !selector_valid {
                entry_packages = self
                    .all_packages()
                    .into_iter()
                    .map(|name| {
                        (
                            name,
                            PackageInclusionReason::IncludedByFilter {
                                filters: vec![selector.raw.to_string()],
                            },
                        )
                    })
                    .collect();
                selector_valid = true;
            }
            entry_packages = self.match_package_names(&selector.name_pattern, entry_packages)?;
        }

        // if neither a name pattern, parent dir, or from ref is provided, then
        // the selector is invalid
        if !selector_valid {
            Err(ResolutionError::InvalidSelector(
                InvalidSelectorError::InvalidSelector(selector.raw.clone()),
            ))
        } else {
            Ok(entry_packages)
        }
    }

    pub fn packages_changed_in_range(
        &self,
        git_range: &GitRange,
    ) -> Result<HashMap<PackageName, PackageInclusionReason>, ResolutionError> {
        self.change_detector.changed_packages(
            git_range.from_ref.as_deref(),
            git_range.to_ref.as_deref(),
            git_range.include_uncommitted,
            git_range.allow_unknown_objects,
            git_range.merge_base,
        )
    }

    fn all_packages(&self) -> HashSet<PackageName> {
        let mut packages = self.selectable_packages().collect::<HashSet<_>>();
        packages.insert(PackageName::Root);
        packages
    }

    fn selectable_packages(&self) -> impl Iterator<Item = PackageName> + '_ {
        self.pkg_graph
            .real_package_names()
            .chain(self.pkg_graph.aggregate_scope_names())
            .map(|name| PackageName::Other(name.to_string()))
    }

    fn match_package_names(
        &self,
        name_pattern: &str,
        mut packages: HashMap<PackageName, PackageInclusionReason>,
    ) -> Result<HashMap<PackageName, PackageInclusionReason>, ResolutionError> {
        let matcher = SimpleGlob::new(name_pattern)?;
        // Validate against the whole graph, not just the directory/Git range.
        if matcher.is_exact()
            && self
                .pkg_graph
                .resolve_package_selector(name_pattern)
                .is_empty()
        {
            return Err(ResolutionError::NoPackagesMatchedWithName(
                name_pattern.to_owned(),
            ));
        }
        let matches = matcher.package_matcher(self.pkg_graph);
        packages.retain(|package, _| matches(package));
        Ok(packages)
    }
}

/// Errors that can occur during scope resolution.
#[derive(Debug, thiserror::Error, Diagnostic)]
pub enum ResolutionError {
    #[error("missing path for package {0}")]
    MissingPackageInfo(String),
    #[error("No packages matched the provided filter")]
    NoPackagesMatched,
    #[error("Multiple packages matched the provided filter")]
    MultiplePackagesMatched,
    #[error("The provided filter matched a package that is not in the workspace")]
    PackageNotInWorkspace,
    #[error("No package found with name '{0}' in workspace")]
    NoPackagesMatchedWithName(String),
    #[error("selector not used: {0}")]
    InvalidSelector(#[from] InvalidSelectorError),
    #[error("Invalid regex pattern")]
    InvalidRegex(#[from] regex::Error),
    #[error("Invalid glob pattern")]
    InvalidGlob(#[from] wax::BuildError),
    #[error("Unable to query SCM: {0}")]
    Scm(#[from] turborepo_scm::Error),
    #[error("Unable to calculate changes: {0}")]
    ChangeDetectError(#[from] ChangeMapError),
    #[error("'Invalid directory filter '{glob}': {err}")]
    InvalidDirectoryGlob {
        glob: String,
        err: Box<wax::BuildError>,
    },
    #[error("Directory '{0}' specified in filter does not exist")]
    DirectoryDoesNotExist(AbsoluteSystemPathBuf),
    #[error("failed to construct glob for globalDependencies")]
    GlobalDependenciesGlob(#[from] turborepo_repository::change_mapper::Error),
    #[error(transparent)]
    RelationshipProjection(
        #[from] turborepo_repository::package_graph::RelationshipProjectionError,
    ),
}

#[cfg(test)]
mod test {
    use std::{
        collections::{HashMap, HashSet},
        str::FromStr,
        sync::Arc,
    };

    use pretty_assertions::assert_eq;
    use tempfile::TempDir;
    use test_case::test_case;
    use turbopath::{AbsoluteSystemPathBuf, AnchoredSystemPathBuf, RelativeUnixPathBuf};
    use turborepo_errors::Spanned;
    use turborepo_repository::{
        change_mapper::{AllPackageChangeReason, PackageInclusionReason},
        discovery::PackageDiscovery,
        package_graph::{PackageGraph, PackageName, ROOT_PKG_NAME},
        package_json::PackageJson,
        package_manager::PackageManager,
        relationships::{DependencyKind, Relationship, RelationshipTarget},
        toolchain::{
            DiscoverPackagesFuture, DiscoveredPackage, DiscoveredPackages, RepositoryContributor,
            ToolchainId, WorkspaceRoot,
        },
    };

    use super::{FilterResolver, PackageInference};
    use crate::{
        FilterMode,
        change_detector::{GitChangeDetector, all_package_changes},
        filter::ResolutionError,
        target_selector::{GitRange, TargetSelector},
    };

    fn get_name(name: &str) -> (Option<&str>, &str) {
        if let Some(idx) = name.rfind('/') {
            // check if the rightmost slash has an @
            if let Some(idx) = name[..idx].find('@') {
                return (Some(&name[..idx - 1]), &name[idx..]);
            }

            return (Some(&name[..idx]), &name[idx + 1..]);
        }

        (None, name)
    }

    struct MockDiscovery;
    impl PackageDiscovery for MockDiscovery {
        async fn discover_packages(
            &self,
        ) -> Result<
            turborepo_repository::discovery::DiscoveryResponse,
            turborepo_repository::discovery::Error,
        > {
            Ok(turborepo_repository::discovery::DiscoveryResponse {
                package_manager: PackageManager::Pnpm6,
                workspaces: vec![], // we don't care about this
            })
        }

        async fn discover_packages_blocking(
            &self,
        ) -> Result<
            turborepo_repository::discovery::DiscoveryResponse,
            turborepo_repository::discovery::Error,
        > {
            self.discover_packages().await
        }
    }

    struct AggregateContributor {
        definition_path: AbsoluteSystemPathBuf,
    }

    impl RepositoryContributor for AggregateContributor {
        fn id(&self) -> ToolchainId {
            ToolchainId::new("aggregate-test")
        }

        fn discover_packages(&self) -> DiscoverPackagesFuture<'_> {
            Box::pin(async move {
                let root = self
                    .definition_path
                    .parent()
                    .map(ToOwned::to_owned)
                    .unwrap_or_else(|| self.definition_path.clone());
                Ok(DiscoveredPackages::new(
                    vec![DiscoveredPackage::aggregate(
                        "cargo-workspace".to_string(),
                        self.definition_path.clone(),
                    )],
                    vec![WorkspaceRoot::new("cargo", root)],
                ))
            })
        }

        fn discover_package_scopes(
            &self,
        ) -> turborepo_repository::toolchain::DiscoverPackageScopesFuture<'_> {
            Box::pin(async move {
                let output = self.discover_packages().await?;
                Ok(
                    turborepo_repository::toolchain::DiscoveredPackageScopes::from_full_observation(
                        output.packages(),
                        output.workspace_roots(),
                    ),
                )
            })
        }
    }

    /// Make a project resolver with the provided dependencies. Extras is for
    /// packages that are not dependencies of any other package.
    fn make_project<T: GitChangeDetector>(
        dependencies: &[(&str, &str)],
        extras: &[&str],
        package_inference: Option<PackageInference>,
        change_detector: T,
    ) -> (TempDir, super::FilterResolver<'static, T>) {
        let temp_folder = tempfile::tempdir().unwrap();
        let turbo_root = Box::leak(Box::new(
            AbsoluteSystemPathBuf::new(temp_folder.path().as_os_str().to_str().unwrap()).unwrap(),
        ));

        let package_dirs = dependencies
            .iter()
            .flat_map(|(a, b)| vec![a, b])
            .chain(extras.iter())
            .collect::<HashSet<_>>();

        let dependencies =
            dependencies
                .iter()
                .fold(HashMap::<&str, Vec<&str>>::new(), |mut acc, (k, v)| {
                    let k = get_name(k).1;
                    let v = get_name(v).1;
                    acc.entry(k).or_default().push(v);
                    acc
                });

        let package_jsons = package_dirs
            .iter()
            .map(|package_path| {
                let (_, name) = get_name(package_path);
                (
                    turbo_root.join_unix_path(
                        RelativeUnixPathBuf::new(format!("{package_path}/package.json")).unwrap(),
                    ),
                    PackageJson {
                        name: Some(Spanned::new(name.to_string())),
                        dependencies: dependencies.get(name).map(|v| {
                            v.iter()
                                .map(|name| (name.to_string(), "*".to_string()))
                                .collect()
                        }),
                        ..Default::default()
                    },
                )
            })
            .collect::<HashMap<_, _>>();

        for package_dir in package_jsons.keys() {
            package_dir.ensure_dir().unwrap();
        }

        let graph = {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(
                PackageGraph::builder(turbo_root, Default::default())
                    .with_package_discovery(MockDiscovery)
                    .with_package_jsons(Some(package_jsons))
                    .build(),
            )
            .unwrap()
        };

        let pkg_graph = Box::leak(Box::new(graph));

        let resolver = FilterResolver::<'static>::new_with_change_detector(
            pkg_graph,
            turbo_root,
            package_inference,
            change_detector,
        );

        // TempDir's drop implementation will mark the folder as ready for cleanup
        // which can lead to non-deterministic test results if the folder is removed
        // before the test finishes.
        (temp_folder, resolver)
    }

    #[test_case(
        vec![
            TargetSelector {
                name_pattern: ROOT_PKG_NAME.to_string(),
                ..Default::default()
            }
        ],
        None,
        &[ROOT_PKG_NAME] ;
        "select root package"
    )]
    #[test_case(
        vec![
            TargetSelector {
                exclude_self: true,
                include_dependencies: true,
                name_pattern: "project-1".to_string(),
                ..Default::default()
            }
        ],
        None,
        &["project-2", "project-4"] ;
        "select only package dependencies (excluding the package itself)"
    )]
    #[test_case(
        vec![
            TargetSelector {
                exclude_self: false,
                include_dependencies: true,
                name_pattern: "project-1".to_string(),
                ..Default::default()
            }
        ],
        None,
        &["project-1", "project-2", "project-4"] ;
        "select package with dependencies"
    )]
    #[test_case(
        vec![
            TargetSelector {
                exclude_self: false,
                include_dependencies: true,
                name_pattern: "project-0".to_string(),
                ..Default::default()
            }
        ],
        None,
        &["project-0", "project-1", "project-2", "project-4", "project-5"] ;
        "select package with transitive dependencies"
    )]
    #[test_case(
        vec![
            TargetSelector {
                exclude_self: true,
                include_dependencies: true,
                include_dependents: true,
                name_pattern: "project-1".to_string(),
                ..Default::default()
            }
        ],
        None,
        &["project-0", "project-1", "project-2", "project-4", "project-5"] ;
        "select package with dependencies and dependents, including dependent
    dependencies" )]
    #[test_case(
        vec![
            TargetSelector {
                include_dependents: true,
                name_pattern: "project-2".to_string(),
                ..Default::default()
            }
        ],
        None,
        &["project-1", "project-2", "project-0"] ;
        "select package with dependents"
    )]
    #[test_case(
        vec![
            TargetSelector {
                exclude_self: true,
                include_dependents: true,
                name_pattern: "project-2".to_string(),
                ..Default::default()
            }
        ],
        None,
        &["project-0", "project-1"] ;
        "select dependents excluding package itself"
    )]
    #[test_case(
        vec![
            TargetSelector {
                exclude_self: true,
                include_dependents: true,
                name_pattern: "project-2".to_string(),
                ..Default::default()
            },
            TargetSelector {
                include_dependencies: true,
                exclude_self: true,
                name_pattern: "project-1".to_string(),
                ..Default::default()
            }
        ],
        None,
        &["project-0", "project-1", "project-2", "project-4"] ;
        "filter using two selectors: one selects dependencies another selects
    dependents" )]
    #[test_case(
        vec![
            TargetSelector {
                name_pattern: "project-2".to_string(),
                ..Default::default()
            }
        ],
        None,
        &["project-2"] ;
        "select just a package by name"
    )]
    #[test_case(
        vec![
            TargetSelector {
                parent_dir:
    Some(AnchoredSystemPathBuf::try_from("packages/*").unwrap()),
    ..Default::default()         }
        ],
        None,
        &["project-0", "project-1"] ;
        "select by parentDir using glob"
    )]
    #[test_case(
        vec![TargetSelector {
            parent_dir: Some(AnchoredSystemPathBuf::try_from(if cfg!(windows) { "..\\packages\\*" } else { "../packages/*" }).unwrap()),
            ..Default::default()
        }],
        Some(PackageInference{
            package_names: Vec::new(),
            directory_root: AnchoredSystemPathBuf::try_from("project-5").unwrap(),
        }),
        &["project-0", "project-1"] ;
        "select sibling directory"
    )]
    #[test_case(
        vec![
            TargetSelector {
                parent_dir:
    Some(AnchoredSystemPathBuf::try_from("project-5/**").unwrap()),
    ..Default::default()         }
        ],
        None,
        &["project-5", "project-6"] ;
        "select by parentDir using globstar"
    )]
    #[test_case(
        vec![
            TargetSelector {
                parent_dir:
    Some(AnchoredSystemPathBuf::try_from("project-5").unwrap()),
    ..Default::default()         }
        ],
        None,
        &["project-5"] ;
        "select by parentDir with no glob"
    )]
    #[test_case(
        vec![
            TargetSelector {
                exclude: true,
                name_pattern: "project-1".to_string(),
                ..Default::default()
            }
        ],
        None,
        &["project-0", "project-2", "project-3", "project-4", "project-5", "project-6"] ;
        "select all packages except one"
    )]
    #[test_case(
        vec![
            TargetSelector {
                parent_dir: Some(AnchoredSystemPathBuf::try_from("packages/*").unwrap()),
                ..Default::default()
            },
            TargetSelector {
                exclude: true,
                name_pattern: "*-1".to_string(),
                ..Default::default()
            }
        ],
        None,
        &["project-0"] ;
        "select by parentDir and exclude one package by pattern"
    )]
    #[test_case(
        vec![
            TargetSelector {
                parent_dir: Some(AnchoredSystemPathBuf::try_from(".").unwrap()),
                ..Default::default()
            }
        ],
        None,
        &[ROOT_PKG_NAME] ;
        "select root package by directory"
    )]
    #[test_case(
        vec![],
        Some(PackageInference{
            package_names: Vec::new(),
            directory_root: AnchoredSystemPathBuf::try_from("packages").unwrap(),
        }),
        &["project-0", "project-1"] ;
        "select packages directory"
    )]
    #[test_case(
        vec![],
        Some(PackageInference{
            package_names: vec!["project-0".to_string()],
            directory_root: AnchoredSystemPathBuf::try_from("packages/project-0").unwrap(),
        }),
        &["project-0"] ;
        "infer single package"
    )]
    #[test_case(
        vec![],
        Some(PackageInference{
            package_names: vec!["project-0".to_string()],
            directory_root: AnchoredSystemPathBuf::try_from("packages/project-0/src").unwrap(),
        }),
        &["project-0"] ;
        "infer single package from subdirectory"
    )]
    fn filter(
        selectors: Vec<TargetSelector>,
        package_inference: Option<PackageInference>,
        expected: &[&str],
    ) {
        let (_tempdir, resolver) = make_project(
            &[
                ("packages/project-0", "packages/project-1"),
                ("packages/project-0", "project-5"),
                ("packages/project-1", "project-2"),
                ("packages/project-1", "project-4"),
            ],
            &["project-3", "project-5/packages/project-6"],
            package_inference,
            TestChangeDetector::new(&[]),
        );

        let packages = resolver.get_filtered_packages(selectors).unwrap();

        assert_eq!(
            packages.into_keys().collect::<HashSet<_>>(),
            expected.iter().map(|s| PackageName::from(*s)).collect()
        );
    }

    #[test]
    fn filter_name_on_cyclic_package_graph_selects_only_matching_package() {
        let (_tempdir, resolver) = make_project(
            &[
                ("packages/pkg-a", "packages/pkg-b"),
                ("packages/pkg-b", "packages/pkg-a"),
            ],
            &[],
            None,
            TestChangeDetector::new(&[]),
        );

        let packages = resolver
            .get_filtered_packages(vec![TargetSelector {
                name_pattern: "pkg-a".to_string(),
                raw: "pkg-a".to_string(),
                ..Default::default()
            }])
            .unwrap();

        assert_eq!(
            packages.into_keys().collect::<HashSet<_>>(),
            HashSet::from([PackageName::from("pkg-a")])
        );
    }

    #[test]
    fn match_exact() {
        let (_tempdir, resolver) = make_project(
            &[],
            &["packages/@foo/bar", "packages/bar"],
            None,
            TestChangeDetector::new(&[]),
        );
        let packages = resolver
            .get_filtered_packages(vec![TargetSelector {
                name_pattern: "bar".to_string(),
                raw: "bar".to_string(),
                ..Default::default()
            }])
            .unwrap();

        assert_eq!(
            packages,
            vec![(
                PackageName::Other("bar".to_string()),
                PackageInclusionReason::IncludedByFilter {
                    filters: vec!["bar".to_string()]
                }
            )]
            .into_iter()
            .collect()
        );
    }

    #[test]
    fn match_scoped_package() {
        let (_tempdir, resolver) = make_project(
            &[],
            &["packages/bar/@foo/bar"],
            None,
            TestChangeDetector::new(&[]),
        );
        let packages = resolver.get_filtered_packages(vec![TargetSelector {
            name_pattern: "bar".to_string(),
            raw: "bar".to_string(),
            ..Default::default()
        }]);

        assert!(packages.is_err(), "non existing package name should error",);

        let packages = resolver
            .get_filtered_packages(vec![TargetSelector {
                name_pattern: "@foo/bar".to_string(),
                raw: "@foo/bar".to_string(),
                ..Default::default()
            }])
            .unwrap();

        assert_eq!(
            packages,
            vec![(
                PackageName::from("@foo/bar"),
                PackageInclusionReason::IncludedByFilter {
                    filters: vec!["@foo/bar".to_string()]
                }
            )]
            .into_iter()
            .collect()
        );
    }

    #[test]
    fn test_no_matching_name() {
        let (_tempdir, resolver) = make_project(
            &[],
            &["packages/bar/@foo/bar"],
            None,
            TestChangeDetector::new(&[]),
        );
        let packages = resolver.get_filtered_packages(vec![TargetSelector {
            name_pattern: "bar".to_string(),
            ..Default::default()
        }]);

        assert!(packages.is_err(), "non existing package name should error",);

        let packages = resolver
            .get_filtered_packages(vec![TargetSelector {
                name_pattern: "baz*".to_string(),
                ..Default::default()
            }])
            .unwrap();
        assert!(
            packages.is_empty(),
            "expected no matches, got {:?}",
            packages
        );
    }

    #[test]
    fn test_no_directory() {
        let (_tempdir, resolver) = make_project(
            &[("packages/foo", "packages/bar")],
            &[],
            None,
            TestChangeDetector::new(&[]),
        );
        let packages = resolver.get_filtered_packages(vec![TargetSelector {
            parent_dir: Some(AnchoredSystemPathBuf::try_from("pakcages/*").unwrap()),
            ..Default::default()
        }]);

        assert!(packages.is_err(), "non existing dir should error",);
    }

    #[test_case(
        vec![
            TargetSelector {
                git_range: Some(GitRange { from_ref: Some("HEAD~1".to_string()), to_ref: None, ..Default::default() }),
                ..Default::default()
            }
        ],
        &["package-1", "package-2", ROOT_PKG_NAME] ;
        "all changed packages"
    )]
    #[test_case(
        vec![
            TargetSelector {
                git_range: Some(GitRange { from_ref: Some("HEAD~1".to_string()), to_ref: None, ..Default::default() }),
                parent_dir: Some(AnchoredSystemPathBuf::try_from(".").unwrap()),
                ..Default::default()
            }
        ],
        &[ROOT_PKG_NAME] ;
        "all changed packages with parent dir exact match"
    )]
    #[test_case(
        vec![
            TargetSelector {
                git_range: Some(GitRange { from_ref: Some("HEAD~1".to_string()), to_ref: None, ..Default::default() }),
                parent_dir: Some(AnchoredSystemPathBuf::try_from("package-2").unwrap()),
                ..Default::default()
            }
        ],
        &["package-2"] ;
        "changed packages in directory"
    )]
    #[test_case(
        vec![
            TargetSelector {
                git_range: Some(GitRange { from_ref: Some("HEAD~1".to_string()), to_ref: None, ..Default::default() }),
                name_pattern: "package-2*".to_string(),
                ..Default::default()
            }
        ],
        &["package-2"] ;
        "changed packages matching pattern"
    )]
    #[test_case(
        vec![
            TargetSelector {
                git_range: Some(GitRange { from_ref: Some("HEAD~1".to_string()), to_ref: None, ..Default::default() }),
                name_pattern: "package-1".to_string(),
                match_dependencies: true,
                ..Default::default()
            }
        ],
        &["package-1"] ;
        "changed package was requested scope, and we're matching dependencies"
    )]
    #[test_case(
        vec![
            TargetSelector {
                git_range: Some(GitRange { from_ref: Some("HEAD~2".to_string()), to_ref: None, ..Default::default() }),
                ..Default::default()
            }
        ],
        &["package-1", "package-2", "package-3", ROOT_PKG_NAME] ;
        "older commit"
    )]
    #[test_case(
        vec![
            TargetSelector {
                git_range: Some(GitRange { from_ref: Some("HEAD~2".to_string()), to_ref: Some("HEAD~1".to_string()), ..Default::default() }),
                ..Default::default()
            }
        ],
        &["package-3"] ;
        "commit range"
    )]
    #[test_case(
        vec![
            TargetSelector {
                git_range: Some(GitRange { from_ref: Some("HEAD~1".to_string()), to_ref: None, ..Default::default() }),
                parent_dir: Some(AnchoredSystemPathBuf::try_from("package-*").unwrap()),
                match_dependencies: true,             ..Default::default()
            }
        ],
        &["package-1", "package-2"] ;
        "match dependency subtree"
    )]
    #[test_case(
        vec![
            TargetSelector {
                name_pattern: "package-3".to_string(),
                git_range: Some(GitRange { from_ref: Some("HEAD~1".to_string()), to_ref: None, ..Default::default() }),
                ..Default::default()
            }
        ],
        &[] ;
        "gh 9096"
    )]
    fn scm(selectors: Vec<TargetSelector>, expected: &[&str]) {
        let scm_resolver = TestChangeDetector::new(&[
            ("HEAD~1", None, &["package-1", "package-2", ROOT_PKG_NAME]),
            ("HEAD~2", Some("HEAD~1"), &["package-3"]),
            (
                "HEAD~2",
                None,
                &["package-1", "package-2", "package-3", ROOT_PKG_NAME],
            ),
        ]);

        let (_tempdir, resolver) = make_project(
            &[("package-3", "package-20")],
            &["package-1", "package-2"],
            None,
            scm_resolver,
        );

        let packages = resolver.get_filtered_packages(selectors).unwrap();
        assert_eq!(
            packages.into_keys().collect::<HashSet<_>>(),
            expected.iter().map(|s| PackageName::from(*s)).collect()
        );
    }

    struct TestChangeDetector<'a>(
        HashMap<(&'a str, Option<&'a str>), HashMap<PackageName, PackageInclusionReason>>,
    );

    impl<'a> TestChangeDetector<'a> {
        fn new(pairs: &[(&'a str, Option<&'a str>, &[&'a str])]) -> Self {
            let mut map = HashMap::new();
            for (from, to, changed) in pairs {
                map.insert(
                    (*from, *to),
                    changed
                        .iter()
                        .map(|s| {
                            (
                                PackageName::from(*s),
                                // This is just a random reason,
                                PackageInclusionReason::IncludedByFilter { filters: vec![] },
                            )
                        })
                        .collect(),
                );
            }

            Self(map)
        }
    }

    impl<'a> GitChangeDetector for TestChangeDetector<'a> {
        fn changed_packages(
            &self,
            from: Option<&str>,
            to: Option<&str>,
            _include_uncommitted: bool,
            _allow_unknown_objects: bool,
            _merge_base: bool,
        ) -> Result<HashMap<PackageName, PackageInclusionReason>, ResolutionError> {
            Ok(self
                .0
                .get(&(from.expect("expected base branch"), to))
                .map(|h| h.to_owned())
                .expect("unsupported range"))
        }
    }

    /// Creates a package graph for testing PackageInference::calculate
    fn make_package_graph(
        package_paths: &[&str],
    ) -> (TempDir, &'static AbsoluteSystemPathBuf, PackageGraph) {
        let temp_folder = tempfile::tempdir().unwrap();
        let turbo_root = Box::leak(Box::new(
            AbsoluteSystemPathBuf::new(temp_folder.path().as_os_str().to_str().unwrap()).unwrap(),
        ));

        let package_jsons = package_paths
            .iter()
            .map(|package_path| {
                let (_, name) = get_name(package_path);
                (
                    turbo_root.join_unix_path(
                        RelativeUnixPathBuf::new(format!("{package_path}/package.json")).unwrap(),
                    ),
                    PackageJson {
                        name: Some(Spanned::new(name.to_string())),
                        ..Default::default()
                    },
                )
            })
            .collect::<HashMap<_, _>>();

        for package_dir in package_jsons.keys() {
            package_dir.ensure_dir().unwrap();
        }

        let graph = {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(
                PackageGraph::builder(turbo_root, Default::default())
                    .with_package_discovery(MockDiscovery)
                    .with_package_jsons(Some(package_jsons))
                    .build(),
            )
            .unwrap()
        };

        (temp_folder, turbo_root, graph)
    }

    fn make_aggregate_resolver_with_root(
        root_package_json: Option<PackageJson>,
    ) -> (
        TempDir,
        FilterResolver<'static, TestChangeDetector<'static>>,
    ) {
        make_aggregate_resolver_with_changes(root_package_json, TestChangeDetector::new(&[]))
    }

    fn make_aggregate_resolver_with_changes(
        root_package_json: Option<PackageJson>,
        change_detector: TestChangeDetector<'static>,
    ) -> (
        TempDir,
        FilterResolver<'static, TestChangeDetector<'static>>,
    ) {
        let temp_folder = tempfile::tempdir().unwrap();
        let turbo_root = Box::leak(Box::new(
            AbsoluteSystemPathBuf::new(temp_folder.path().as_os_str().to_str().unwrap()).unwrap(),
        ));
        let aggregate = Arc::new(AggregateContributor {
            definition_path: turbo_root.join_component("Cargo.toml"),
        });
        let graph = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(
                PackageGraph::builder_optional(turbo_root, root_package_json)
                    .with_package_discovery(MockDiscovery)
                    .with_package_jsons(Some(HashMap::new()))
                    .with_contributor(aggregate)
                    .build(),
            )
            .unwrap();
        let graph = Box::leak(Box::new(graph));
        let resolver =
            FilterResolver::new_with_change_detector(graph, turbo_root, None, change_detector);
        (temp_folder, resolver)
    }

    fn make_aggregate_resolver() -> (
        TempDir,
        FilterResolver<'static, TestChangeDetector<'static>>,
    ) {
        make_aggregate_resolver_with_root(Some(PackageJson::default()))
    }

    #[test]
    fn aggregate_scope_preserves_name_and_root_directory_filter_semantics() {
        let (_tempdir, resolver) = make_aggregate_resolver();

        let (all_packages, mode) = resolver.resolve(&None, &[]).unwrap();
        assert_eq!(mode, FilterMode::AllPackages);
        assert_eq!(
            all_packages.into_keys().collect::<HashSet<_>>(),
            HashSet::from([PackageName::from("cargo-workspace")])
        );

        let by_name = resolver
            .get_filtered_packages(vec![TargetSelector {
                name_pattern: "cargo-workspace".to_string(),
                ..Default::default()
            }])
            .unwrap();
        assert_eq!(
            by_name.into_keys().collect::<HashSet<_>>(),
            HashSet::from([PackageName::from("cargo-workspace")])
        );

        let by_root_directory = resolver
            .get_filtered_packages(vec![TargetSelector {
                parent_dir: Some(AnchoredSystemPathBuf::try_from(".").unwrap()),
                ..Default::default()
            }])
            .unwrap();
        assert_eq!(
            by_root_directory.into_keys().collect::<HashSet<_>>(),
            HashSet::from([PackageName::Root])
        );

        let inference = PackageInference::calculate(
            resolver.turbo_root,
            &AnchoredSystemPathBuf::default(),
            resolver.pkg_graph,
        );
        assert!(inference.package_names.is_empty());
        assert_eq!(inference.directory_root, AnchoredSystemPathBuf::default());
    }

    #[test]
    fn native_root_scope_is_distinct_from_turbo_root_namespace() {
        let (_tempdir, resolver) = make_aggregate_resolver_with_root(None);

        assert!(!resolver.pkg_graph.has_root_javascript_scope());

        let (all_packages, mode) = resolver.resolve(&None, &[]).unwrap();
        assert_eq!(mode, FilterMode::AllPackages);
        assert_eq!(
            all_packages.into_keys().collect::<HashSet<_>>(),
            HashSet::from([PackageName::from("cargo-workspace")]),
            "default scope output contains the aggregate but not a synthetic root package"
        );

        let by_root_directory = resolver
            .get_filtered_packages(vec![TargetSelector {
                parent_dir: Some(AnchoredSystemPathBuf::try_from(".").unwrap()),
                ..Default::default()
            }])
            .unwrap();
        assert_eq!(
            by_root_directory.into_keys().collect::<HashSet<_>>(),
            HashSet::from([PackageName::Root]),
            "{{.}} selects the root Turbo namespace without creating a root package"
        );

        let aggregate = resolver
            .get_filtered_packages(vec![TargetSelector {
                name_pattern: "cargo-workspace".to_string(),
                ..Default::default()
            }])
            .unwrap();
        assert_eq!(
            aggregate.into_keys().collect::<HashSet<_>>(),
            HashSet::from([PackageName::from("cargo-workspace")]),
            "aggregate scopes remain selectable without a JavaScript root"
        );

        let turbo_root_namespace = resolver
            .get_filtered_packages(vec![TargetSelector {
                name_pattern: "//".to_string(),
                ..Default::default()
            }])
            .unwrap();
        assert_eq!(
            turbo_root_namespace.into_keys().collect::<HashSet<_>>(),
            HashSet::from([PackageName::Root]),
            "the root Turbo task namespace remains explicitly selectable"
        );
    }

    #[test]
    fn pure_native_root_filter_modes_follow_resolved_root_identity() {
        let (_tempdir, resolver) = make_aggregate_resolver_with_root(None);
        let aggregate = PackageName::from("cargo-workspace");

        let (root_directory, mode) = resolver.resolve(&None, &["{.}".to_string()]).unwrap();
        assert_eq!(
            root_directory.into_keys().collect::<HashSet<_>>(),
            HashSet::from([PackageName::Root])
        );
        assert_eq!(mode, FilterMode::ExplicitSelection);

        let (without_root_directory, mode) =
            resolver.resolve(&None, &["!{.}".to_string()]).unwrap();
        assert_eq!(
            without_root_directory.into_keys().collect::<HashSet<_>>(),
            HashSet::from([aggregate.clone()])
        );
        assert_eq!(
            mode,
            FilterMode::ExcludeOnly {
                root_excluded: true
            },
            "!{{.}} explicitly excludes the root Turbo namespace"
        );

        let (root_namespace, mode) = resolver.resolve(&None, &["//".to_string()]).unwrap();
        assert_eq!(
            root_namespace.into_keys().collect::<HashSet<_>>(),
            HashSet::from([PackageName::Root])
        );
        assert_eq!(mode, FilterMode::ExplicitSelection);

        let (without_root_namespace, mode) = resolver.resolve(&None, &["!//".to_string()]).unwrap();
        assert_eq!(
            without_root_namespace.into_keys().collect::<HashSet<_>>(),
            HashSet::from([aggregate])
        );
        assert_eq!(
            mode,
            FilterMode::ExcludeOnly {
                root_excluded: true
            },
            "explicitly excluding // suppresses root task injection"
        );
    }

    #[test]
    fn pure_native_root_git_dependency_selector_matches_root_namespace() {
        let (_tempdir, resolver) = make_aggregate_resolver_with_changes(
            None,
            TestChangeDetector::new(&[("main", None, &["//", "cargo-workspace"])]),
        );

        let (packages, mode) = resolver
            .resolve(&None, &["{.}...[main]".to_string()])
            .unwrap();

        assert_eq!(mode, FilterMode::ExplicitSelection);
        assert_eq!(
            packages.into_keys().collect::<HashSet<_>>(),
            HashSet::from([PackageName::Root]),
            "root-directory git dependency filters preserve the root Turbo namespace"
        );
    }

    #[test]
    fn all_package_changes_include_pure_native_root_task_namespace() {
        let (_tempdir, resolver) = make_aggregate_resolver_with_root(None);

        let changed = all_package_changes(
            resolver.pkg_graph,
            AllPackageChangeReason::GitRefNotFound {
                from_ref: None,
                to_ref: None,
            },
        );

        assert_eq!(
            changed.into_keys().collect::<HashSet<_>>(),
            HashSet::from([PackageName::Root, PackageName::from("cargo-workspace")])
        );
    }

    struct ColocatedContributor {
        id: ToolchainId,
        output: DiscoveredPackages,
    }

    impl RepositoryContributor for ColocatedContributor {
        fn id(&self) -> ToolchainId {
            self.id.clone()
        }

        fn discover_packages(&self) -> DiscoverPackagesFuture<'_> {
            Box::pin(async { Ok(self.output.clone()) })
        }

        fn discover_package_scopes(
            &self,
        ) -> turborepo_repository::toolchain::DiscoverPackageScopesFuture<'_> {
            Box::pin(async {
                Ok(
                    turborepo_repository::toolchain::DiscoveredPackageScopes::from_full_observation(
                        self.output.packages(),
                        self.output.workspace_roots(),
                    ),
                )
            })
        }
    }

    async fn make_colocated_graph(
        native_packages: &[(ToolchainId, &str, &str)],
    ) -> (TempDir, AbsoluteSystemPathBuf, PackageGraph) {
        let tempdir = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::new(tempdir.path().to_str().unwrap()).unwrap();
        let mut package_jsons = HashMap::new();
        for (directory, name) in [
            ("apps", "apps"),
            ("apps/shared", "@repo/js"),
            ("apps/shared/child", "child"),
            ("packages/unrelated", "unrelated"),
            ("packages/native-dep", "native-dep"),
        ] {
            let path = root.join_unix_path(
                RelativeUnixPathBuf::new(format!("{directory}/package.json")).unwrap(),
            );
            path.ensure_dir().unwrap();
            package_jsons.insert(
                path,
                PackageJson {
                    name: Some(Spanned::new(name.to_string())),
                    dependencies: match name {
                        "@repo/js" => Some([("unrelated".to_string(), "*".to_string())].into()),
                        _ => None,
                    },
                    ..Default::default()
                },
            );
        }
        // Contribute the cross-language edge explicitly: an npm dependency
        // declaration cannot resolve to a Cargo package just by sharing a name.
        let consumer_relationships = native_packages
            .iter()
            .any(|(_, name, _)| *name == "rust-pkg")
            .then(|| Relationship::internal("rust-pkg", DependencyKind::Production))
            .into_iter()
            .collect();
        let mut builder = PackageGraph::builder(&root, PackageJson::default())
            .with_package_discovery(MockDiscovery)
            .with_package_jsons(Some(package_jsons))
            .with_contributor(Arc::new(ColocatedContributor {
                id: ToolchainId::new("test-consumer"),
                output: DiscoveredPackages::new(
                    vec![
                        DiscoveredPackage::package(
                            Some("consumer".to_string()),
                            root.join_components(&["packages", "consumer", "package.json"]),
                        )
                        .with_native_relationships(consumer_relationships),
                    ],
                    vec![WorkspaceRoot::new("test-consumer", root.clone())],
                ),
            }));
        for (id, name, manifest) in native_packages {
            builder = builder.with_contributor(Arc::new(ColocatedContributor {
                id: id.clone(),
                output: DiscoveredPackages::new(
                    vec![
                        DiscoveredPackage::package(
                            Some(name.to_string()),
                            root.join_components(&["apps", "shared", manifest]),
                        )
                        .with_native_relationships(vec![
                            Relationship::new(
                                "native-dep",
                                DependencyKind::Production,
                                RelationshipTarget::Internal("native-dep".to_string()),
                            ),
                        ]),
                    ],
                    vec![WorkspaceRoot::new(id.as_str(), root.clone())],
                ),
            }));
        }
        let graph = builder.build().await.unwrap();
        (tempdir, root, graph)
    }

    #[tokio::test]
    async fn package_filters_match_bare_and_toolchain_qualified_names() {
        let (_tempdir, root, graph) = make_colocated_graph(&[
            (ToolchainId::RUST, "child", "Cargo.toml"),
            (ToolchainId::GO, "child", "go.mod"),
            (ToolchainId::PYTHON, "unique", "pyproject.toml"),
        ])
        .await;
        let resolver = FilterResolver::new_with_change_detector(
            &graph,
            &root,
            None,
            TestChangeDetector::new(&[]),
        );
        for (pattern, expected) in [
            ("child", &["javascript:child", "rust:child", "go:child"][..]),
            ("chi*", &["javascript:child", "rust:child", "go:child"]),
            ("rust:child", &["rust:child"]),
            ("go:*", &["go:child"]),
            ("python:unique", &["unique"]),
            ("python:*", &["unique"]),
            ("javascript:child", &["javascript:child"]),
            ("javascript:@repo/js", &["@repo/js"]),
            (
                "javascript:*",
                &[
                    "apps",
                    "javascript:child",
                    "@repo/js",
                    "unrelated",
                    "native-dep",
                ],
            ),
            ("rust*", &[]),
        ] {
            let (selected, _) = resolver.resolve(&None, &[pattern.to_string()]).unwrap();
            assert_eq!(
                selected.into_keys().collect::<HashSet<_>>(),
                expected.iter().copied().map(PackageName::from).collect(),
                "{pattern}"
            );
        }

        let inference = PackageInference::calculate(
            &root,
            &AnchoredSystemPathBuf::from_raw("apps/shared/child").unwrap(),
            &graph,
        );
        let inferred = FilterResolver::new_with_change_detector(
            &graph,
            &root,
            Some(inference),
            TestChangeDetector::new(&[]),
        );
        let (selected, _) = inferred.resolve(&None, &[]).unwrap();
        assert_eq!(
            selected.into_keys().collect::<Vec<_>>(),
            [PackageName::from("javascript:child")]
        );
    }

    #[tokio::test]
    async fn test_colocated_package_inference_selects_all_deepest_packages() {
        let go = (ToolchainId::GO, "example.com/go", "go.mod");
        let rust = (ToolchainId::RUST, "rust-pkg", "Cargo.toml");
        for native_packages in [
            vec![go.clone()],
            vec![go.clone(), rust.clone()],
            vec![rust, go],
        ] {
            let (_tempdir, root, graph) = make_colocated_graph(&native_packages).await;
            let expected: HashSet<_> = std::iter::once(PackageName::from("@repo/js"))
                .chain(
                    native_packages
                        .iter()
                        .map(|(_, name, _)| PackageName::from(*name)),
                )
                .collect();
            for cwd in ["apps/shared", "apps/shared/src"] {
                let inference = PackageInference::calculate(
                    &root,
                    &AnchoredSystemPathBuf::from_raw(cwd).unwrap(),
                    &graph,
                );
                let resolver = FilterResolver::new_with_change_detector(
                    &graph,
                    &root,
                    Some(inference),
                    TestChangeDetector::new(&[]),
                );
                let selected = resolver.get_filtered_packages(vec![]).unwrap();
                assert_eq!(
                    selected.into_keys().collect::<HashSet<_>>(),
                    expected,
                    "{cwd}"
                );
            }
            let resolver = FilterResolver::new_with_change_detector(
                &graph,
                &root,
                None,
                TestChangeDetector::new(&[]),
            );
            let selected = resolver
                .get_filtered_packages(vec![TargetSelector::from_str("./apps/shared").unwrap()])
                .unwrap();
            assert_eq!(selected.into_keys().collect::<HashSet<_>>(), expected);

            // A nested package still takes precedence over every co-located parent.
            let inference = PackageInference::calculate(
                &root,
                &AnchoredSystemPathBuf::from_raw("apps/shared/child/src").unwrap(),
                &graph,
            );
            let resolver = FilterResolver::new_with_change_detector(
                &graph,
                &root,
                Some(inference),
                TestChangeDetector::new(&[]),
            );
            let selected = resolver.get_filtered_packages(vec![]).unwrap();
            assert_eq!(
                selected.into_keys().collect::<HashSet<_>>(),
                [PackageName::from("child")].into()
            );
        }
    }

    #[tokio::test]
    async fn test_colocated_package_inference_preserves_filter_semantics() {
        let (_tempdir, root, graph) = make_colocated_graph(&[
            (ToolchainId::GO, "example.com/go", "go.mod"),
            (ToolchainId::RUST, "rust-pkg", "Cargo.toml"),
        ])
        .await;
        let inference = PackageInference::calculate(
            &root,
            &AnchoredSystemPathBuf::from_raw("apps/shared/src").unwrap(),
            &graph,
        );
        let resolver = FilterResolver::new_with_change_detector(
            &graph,
            &root,
            Some(inference),
            TestChangeDetector::new(&[("main", None, &["rust-pkg", "unrelated"])]),
        );
        let all = &["@repo/js", "example.com/go", "rust-pkg"][..];
        for (patterns, expected) in [
            (
                vec!["..."],
                &[
                    "@repo/js",
                    "example.com/go",
                    "rust-pkg",
                    "unrelated",
                    "native-dep",
                ][..],
            ),
            (vec!["^..."], &["unrelated", "native-dep"][..]),
            (
                vec!["...", "!example.com/go"],
                &["@repo/js", "rust-pkg", "unrelated", "native-dep"][..],
            ),
            (
                vec!["...", "![main]"],
                &["@repo/js", "example.com/go", "unrelated", "native-dep"][..],
            ),
            (vec!["...", "!^..."], all),
            (
                vec!["...{../*}"],
                &["@repo/js", "example.com/go", "rust-pkg", "consumer"][..],
            ),
            (vec!["...^{../*}"], &["consumer"][..]),
            (vec!["{../*}...[main]"], &["@repo/js", "rust-pkg"][..]),
            (vec!["rust-pkg"], &["rust-pkg"][..]),
            (vec!["unrelated"], &["unrelated"][..]),
            (vec!["./child"], &["child"][..]),
            (vec!["./*"], &["child"][..]),
            (vec!["./"], all),
            (vec!["{../*}"], all),
            (vec!["[main]"], &["rust-pkg"][..]),
        ] {
            let selectors = patterns
                .iter()
                .map(|pattern| TargetSelector::from_str(pattern).unwrap())
                .collect();
            let selected = resolver.get_filtered_packages(selectors).unwrap();
            assert_eq!(
                selected.into_keys().collect::<HashSet<_>>(),
                expected
                    .iter()
                    .map(|name| PackageName::from(*name))
                    .collect(),
                "{patterns:?}"
            );
        }
    }

    #[tokio::test]
    async fn test_colocated_package_inference_reuses_git_range_snapshot() {
        struct CountingChangeDetector {
            calls: std::cell::Cell<usize>,
        }

        impl GitChangeDetector for CountingChangeDetector {
            fn changed_packages(
                &self,
                from_ref: Option<&str>,
                to_ref: Option<&str>,
                include_uncommitted: bool,
                allow_unknown_objects: bool,
                merge_base: bool,
            ) -> Result<HashMap<PackageName, PackageInclusionReason>, ResolutionError> {
                self.calls.set(self.calls.get() + 1);
                TestChangeDetector::new(&[("main", None, &["rust-pkg", "unrelated"])])
                    .changed_packages(
                        from_ref,
                        to_ref,
                        include_uncommitted,
                        allow_unknown_objects,
                        merge_base,
                    )
            }
        }

        let (_tempdir, root, graph) = make_colocated_graph(&[
            (ToolchainId::GO, "example.com/go", "go.mod"),
            (ToolchainId::RUST, "rust-pkg", "Cargo.toml"),
        ])
        .await;
        let inference = PackageInference::calculate(
            &root,
            &AnchoredSystemPathBuf::from_raw("apps/shared").unwrap(),
            &graph,
        );
        let resolver = FilterResolver::new_with_change_detector(
            &graph,
            &root,
            Some(inference),
            CountingChangeDetector {
                calls: std::cell::Cell::new(0),
            },
        );

        let (selected, _) = resolver
            .resolve(&None, &["...[main]".to_string(), "!@repo/js".to_string()])
            .unwrap();
        assert_eq!(
            selected.into_keys().collect::<HashSet<_>>(),
            [PackageName::from("rust-pkg"), PackageName::from("consumer")].into()
        );
        assert_eq!(resolver.change_detector.calls.get(), 1);

        // Includes and exclusions of the same range share a snapshot. A new
        // filter pass must observe changes again rather than retain stale data.
        let selector = TargetSelector::from_str("[main]").unwrap();
        let mut excluded = selector.clone();
        excluded.exclude = true;
        assert!(
            resolver
                .get_filtered_packages(vec![selector.clone(), excluded])
                .unwrap()
                .is_empty()
        );
        assert_eq!(resolver.change_detector.calls.get(), 2);

        // The key includes every range option, not just the ref names.
        for option in ["include_uncommitted", "allow_unknown_objects", "merge_base"] {
            let mut different = selector.clone();
            let range = different.git_range.as_mut().unwrap();
            match option {
                "include_uncommitted" => range.include_uncommitted = !range.include_uncommitted,
                "allow_unknown_objects" => {
                    range.allow_unknown_objects = !range.allow_unknown_objects
                }
                "merge_base" => range.merge_base = !range.merge_base,
                _ => unreachable!(),
            }
            let before = resolver.change_detector.calls.get();
            resolver
                .get_filtered_packages(vec![selector.clone(), different])
                .unwrap();
            assert_eq!(resolver.change_detector.calls.get(), before + 2, "{option}");
        }
    }

    /// Test that PackageInference::calculate is deterministic when invoked from
    /// a directory that contains nested packages (regression test for
    /// GitHub issue #11428).
    ///
    /// The bug was that HashMap iteration order is non-deterministic, and the
    /// previous implementation would return early when it found ANY package
    /// below the inference path, rather than finding the most specific one.
    #[test]
    fn test_package_inference_deterministic_with_nested_packages() {
        // Simulate the structure from the issue:
        // apps/onprem/          <- invocation directory
        // apps/onprem/backend/  <- nested package
        // apps/onprem/web/      <- nested package
        // packages/shared/      <- unrelated package
        let (_tempdir, turbo_root, graph) =
            make_package_graph(&["apps/onprem/backend", "apps/onprem/web", "packages/shared"]);

        // Invoke from apps/onprem (a directory containing packages)
        let inference_path = AnchoredSystemPathBuf::try_from("apps/onprem").unwrap();

        // Run the calculation multiple times to verify determinism
        // (with the bug, different runs could give different results)
        for _ in 0..10 {
            let inference = PackageInference::calculate(turbo_root, &inference_path, &graph);

            // We should NOT infer a specific package - we're in a directory that contains
            // packages, not inside a specific package
            assert!(
                inference.package_names.is_empty(),
                "Expected no package to be inferred when running from a directory containing \
                 packages, but got {:?}",
                inference.package_names
            );

            // The directory root should be the inference path itself
            assert_eq!(
                inference.directory_root, inference_path,
                "Expected directory_root to be the inference path"
            );
        }
    }

    /// Test that PackageInference::calculate correctly identifies when we're
    /// inside a specific package (at or below the package root).
    #[test]
    fn test_package_inference_inside_package() {
        let (_tempdir, turbo_root, graph) =
            make_package_graph(&["apps/onprem/backend", "apps/onprem/web", "packages/shared"]);

        // Invoke from inside apps/onprem/backend
        let inference_path = AnchoredSystemPathBuf::try_from("apps/onprem/backend").unwrap();
        let inference = PackageInference::calculate(turbo_root, &inference_path, &graph);

        assert_eq!(
            inference.package_names,
            vec!["javascript:backend".to_string()],
            "Expected to infer 'backend' package"
        );
        assert_eq!(
            inference.directory_root,
            AnchoredSystemPathBuf::try_from("apps/onprem/backend").unwrap()
        );

        // Invoke from a subdirectory inside apps/onprem/backend/src
        let inference_path = AnchoredSystemPathBuf::try_from("apps/onprem/backend/src").unwrap();
        let inference = PackageInference::calculate(turbo_root, &inference_path, &graph);

        assert_eq!(
            inference.package_names,
            vec!["javascript:backend".to_string()],
            "Expected to infer 'backend' package from subdirectory"
        );
        assert_eq!(
            inference.directory_root,
            AnchoredSystemPathBuf::try_from("apps/onprem/backend").unwrap()
        );
    }

    /// Test that PackageInference selects the most specific (deepest) package
    /// when packages are nested.
    #[test]
    fn test_package_inference_selects_deepest_package() {
        // Create a structure with nested packages
        let (_tempdir, turbo_root, graph) = make_package_graph(&[
            "apps",        // shallow package
            "apps/web",    // deeper package inside apps
            "apps/web/ui", // even deeper package
            "packages/shared",
        ]);

        // When invoked from apps/web/ui/src, should infer apps/web/ui (the deepest)
        let inference_path = AnchoredSystemPathBuf::try_from("apps/web/ui/src").unwrap();
        let inference = PackageInference::calculate(turbo_root, &inference_path, &graph);

        assert_eq!(
            inference.package_names,
            vec!["javascript:ui".to_string()],
            "Expected to infer the deepest package 'ui'"
        );
        assert_eq!(
            inference.directory_root,
            AnchoredSystemPathBuf::try_from("apps/web/ui").unwrap()
        );

        // When invoked from apps/web/src (outside ui), should infer apps/web
        let inference_path = AnchoredSystemPathBuf::try_from("apps/web/src").unwrap();
        let inference = PackageInference::calculate(turbo_root, &inference_path, &graph);

        assert_eq!(
            inference.package_names,
            vec!["javascript:web".to_string()],
            "Expected to infer 'web' package"
        );
        assert_eq!(
            inference.directory_root,
            AnchoredSystemPathBuf::try_from("apps/web").unwrap()
        );
    }

    /// End-to-end test for GitHub issue #11428: running `turbo -F "{./*}^..."
    /// build` from a directory containing packages should select those
    /// packages' dependencies.
    ///
    /// This test verifies that running from apps/onprem with filter {./*}^...
    /// correctly selects packages under apps/onprem/* and their dependencies,
    /// rather than randomly returning 0 packages.
    #[test]
    fn test_issue_11428_filter_from_directory_with_nested_packages() {
        // Create the structure from the issue:
        // apps/onprem/backend depends on packages/shared
        // apps/onprem/web depends on packages/shared
        let (_tempdir, resolver) = make_project(
            &[
                ("apps/onprem/backend", "packages/shared"),
                ("apps/onprem/web", "packages/shared"),
            ],
            &[],
            // Simulate running from apps/onprem
            Some(PackageInference {
                package_names: Vec::new(),
                directory_root: AnchoredSystemPathBuf::try_from("apps/onprem").unwrap(),
            }),
            TestChangeDetector::new(&[]),
        );

        // The filter {./*}^... means:
        // - {./*} = packages matching "./*" relative to inference directory
        //   (apps/onprem/*)
        // - ^... = exclude self, include dependencies
        //
        // So this should select: packages/shared (dependency of backend and web)
        // but NOT backend or web themselves (^ excludes self)
        let selector = TargetSelector::from_str("{./*}^...").unwrap();
        let packages = resolver.get_filtered_packages(vec![selector]).unwrap();

        // We should get the dependencies of apps/onprem/* packages
        // which is packages/shared
        assert!(
            !packages.is_empty(),
            "Expected to find packages, but got none. This is the bug from issue #11428!"
        );

        assert!(
            packages.contains_key(&PackageName::from("shared")),
            "Expected 'shared' to be selected as a dependency. Got: {:?}",
            packages.keys().collect::<Vec<_>>()
        );

        // backend and web should NOT be included (^ excludes self)
        assert!(
            !packages.contains_key(&PackageName::from("backend")),
            "backend should be excluded due to ^ in filter"
        );
        assert!(
            !packages.contains_key(&PackageName::from("web")),
            "web should be excluded due to ^ in filter"
        );
    }

    /// Test that running from a directory containing packages with filter {./*}
    /// (without dependency traversal) selects those packages directly.
    #[test]
    fn test_filter_from_directory_selects_child_packages() {
        let (_tempdir, resolver) = make_project(
            &[
                ("apps/onprem/backend", "packages/shared"),
                ("apps/onprem/web", "packages/shared"),
            ],
            &[],
            Some(PackageInference {
                package_names: Vec::new(),
                directory_root: AnchoredSystemPathBuf::try_from("apps/onprem").unwrap(),
            }),
            TestChangeDetector::new(&[]),
        );

        // {./*} without ^... should select the packages themselves
        let selector = TargetSelector::from_str("{./*}").unwrap();
        let packages = resolver.get_filtered_packages(vec![selector]).unwrap();

        assert!(
            packages.contains_key(&PackageName::from("backend")),
            "Expected 'backend' to be selected. Got: {:?}",
            packages.keys().collect::<Vec<_>>()
        );
        assert!(
            packages.contains_key(&PackageName::from("web")),
            "Expected 'web' to be selected. Got: {:?}",
            packages.keys().collect::<Vec<_>>()
        );

        // shared should NOT be selected (it's not under apps/onprem/*)
        assert!(
            !packages.contains_key(&PackageName::from("shared")),
            "shared should not be selected as it's not under apps/onprem/*"
        );
    }

    /// Test for filter bug where running from a directory that is BOTH a
    /// workspace itself AND contains child workspaces, using a subdirectory
    /// filter like `./*` fails to match the child packages.
    ///
    /// Reproduction structure:
    /// - `apps` is a workspace (has package.json with name "apps")
    /// - `apps/app-a` is a workspace
    /// - `apps/app-b` is a workspace
    /// - `apps/app-a/app-a-client` is a nested workspace
    /// - `packages/*` are workspaces
    ///
    /// When running `turbo run build -F ./*` from the `apps` directory:
    /// - The filter `./*` should match `app-a` and `app-b` (direct children)
    /// - It should NOT match `apps` itself
    /// - It should NOT match `app-a-client` (too deeply nested)
    #[test]
    fn test_subdirectory_filter_from_workspace_directory() {
        // Create the structure from the reproduction:
        // - apps (workspace itself)
        // - apps/app-a depends on pkg-a
        // - apps/app-b depends on pkg-c
        // - apps/app-a/app-a-client depends on app-a
        // - packages/pkg-a, pkg-b, pkg-c, tooling-config
        let (_tempdir, resolver) = make_project(
            &[
                ("apps/app-a", "packages/pkg-a"),
                ("apps/app-b", "packages/pkg-c"),
                ("apps/app-a/app-a-client", "apps/app-a"),
            ],
            &[
                "apps", // apps directory is ALSO a workspace
                "packages/pkg-b",
                "packages/tooling-config",
            ],
            // Simulate running from apps directory
            // PackageInference::calculate would set package_names to ["apps"]
            // because apps is a workspace at that path
            Some(PackageInference {
                package_names: vec!["apps".to_string()],
                directory_root: AnchoredSystemPathBuf::try_from("apps").unwrap(),
            }),
            TestChangeDetector::new(&[]),
        );

        // Filter "./*" means: packages matching "./*" relative to current directory
        // (apps) This should resolve to "apps/*" and match app-a, app-b
        let selector = TargetSelector::from_str("./*").unwrap();
        let packages = resolver.get_filtered_packages(vec![selector]).unwrap();

        // We should get app-a and app-b
        assert!(
            packages.contains_key(&PackageName::from("app-a")),
            "Expected 'app-a' to be selected with filter './*' from apps directory. Got: {:?}",
            packages.keys().collect::<Vec<_>>()
        );
        assert!(
            packages.contains_key(&PackageName::from("app-b")),
            "Expected 'app-b' to be selected with filter './*' from apps directory. Got: {:?}",
            packages.keys().collect::<Vec<_>>()
        );

        // Should NOT include the apps package itself (it's at "apps", not "apps/*")
        assert!(
            !packages.contains_key(&PackageName::from("apps")),
            "The 'apps' package itself should not match './*' filter"
        );

        // Should NOT include nested packages like app-a-client
        assert!(
            !packages.contains_key(&PackageName::from("app-a-client")),
            "Deeply nested 'app-a-client' should not match './*' filter"
        );

        // Should NOT include packages outside apps/
        assert!(
            !packages.contains_key(&PackageName::from("pkg-a")),
            "pkg-a should not match './*' filter from apps directory"
        );
    }

    // -- FilterMode classification tests --------------------------------------
    //
    // These test `classify_filter_mode` (private) and `selector_matches_root`
    // through the public `resolve()` method, asserting on the returned
    // `FilterMode`. This validates the core decision logic for root task
    // injection without needing expensive integration tests.

    fn resolve_filter_mode(
        patterns: &[&str],
        affected: &Option<(Option<String>, Option<String>)>,
        package_inference: Option<PackageInference>,
    ) -> FilterMode {
        resolve_filter_mode_with_changes(patterns, affected, package_inference, &[])
    }

    fn resolve_filter_mode_with_changes(
        patterns: &[&str],
        affected: &Option<(Option<String>, Option<String>)>,
        package_inference: Option<PackageInference>,
        changed: &[(&str, Option<&str>, &[&str])],
    ) -> FilterMode {
        let (_tempdir, resolver) = make_project(
            &[
                ("packages/project-0", "packages/project-1"),
                ("packages/project-0", "project-5"),
            ],
            &["project-3"],
            package_inference,
            TestChangeDetector::new(changed),
        );
        let patterns: Vec<String> = patterns.iter().map(|s| s.to_string()).collect();
        let (_, mode) = resolver.resolve(affected, &patterns).unwrap();
        mode
    }

    #[test]
    fn filter_mode_no_patterns_is_all_packages() {
        let mode = resolve_filter_mode(&[], &None, None);
        assert_eq!(mode, FilterMode::AllPackages);
    }

    #[test]
    fn filter_mode_single_exclude_is_exclude_only() {
        let mode = resolve_filter_mode(&["!project-3"], &None, None);
        assert_eq!(
            mode,
            FilterMode::ExcludeOnly {
                root_excluded: false
            }
        );
    }

    #[test]
    fn filter_mode_multiple_excludes_is_exclude_only() {
        let mode = resolve_filter_mode(&["!project-3", "!project-5"], &None, None);
        assert_eq!(
            mode,
            FilterMode::ExcludeOnly {
                root_excluded: false
            }
        );
    }

    #[test]
    fn filter_mode_exclude_root_by_name() {
        let mode = resolve_filter_mode(&["!//"], &None, None);
        assert_eq!(
            mode,
            FilterMode::ExcludeOnly {
                root_excluded: true
            }
        );
    }

    #[test]
    fn filter_mode_exclude_root_by_directory() {
        let mode = resolve_filter_mode(&["!{.}"], &None, None);
        assert_eq!(
            mode,
            FilterMode::ExcludeOnly {
                root_excluded: true
            }
        );
    }

    #[test]
    fn filter_mode_wildcard_exclude_matches_root() {
        // !* should match all packages including root (//).
        let mode = resolve_filter_mode(&["!*"], &None, None);
        assert_eq!(
            mode,
            FilterMode::ExcludeOnly {
                root_excluded: true
            }
        );
    }

    #[test]
    fn filter_mode_include_is_explicit_selection() {
        let mode = resolve_filter_mode(&["project-3"], &None, None);
        assert_eq!(mode, FilterMode::ExplicitSelection);
    }

    #[test]
    fn filter_mode_mixed_include_exclude_is_explicit_selection() {
        let mode = resolve_filter_mode(&["project-3", "!project-5"], &None, None);
        assert_eq!(mode, FilterMode::ExplicitSelection);
    }

    #[test]
    fn filter_mode_affected_forces_explicit_selection() {
        // Even with exclude-only patterns, affected overrides to ExplicitSelection.
        let affected = Some((Some("main".to_string()), None));
        let mode = resolve_filter_mode_with_changes(
            &["!project-3"],
            &affected,
            None,
            &[("main", None, &["project-3"])],
        );
        assert_eq!(mode, FilterMode::ExplicitSelection);
    }

    #[test]
    fn filter_mode_inference_forces_explicit_selection() {
        let inference = Some(PackageInference {
            package_names: vec!["project-0".to_string()],
            directory_root: AnchoredSystemPathBuf::try_from("packages/project-0").unwrap(),
        });
        // Exclude-only patterns with inference should still be ExplicitSelection.
        let mode = resolve_filter_mode(&["!project-3"], &None, inference);
        assert_eq!(mode, FilterMode::ExplicitSelection);
    }

    #[test]
    fn filter_mode_exclude_root_among_multiple() {
        // One of several excludes targets root — root_excluded should be true.
        let mode = resolve_filter_mode(&["!project-3", "!//"], &None, None);
        assert_eq!(
            mode,
            FilterMode::ExcludeOnly {
                root_excluded: true
            }
        );
    }

    /// Helper that resolves with both affected and filter patterns and returns
    /// the selected package names.
    fn resolve_affected_with_filter(
        patterns: &[&str],
        changed: &[(&str, Option<&str>, &[&str])],
    ) -> HashSet<PackageName> {
        let (_tempdir, resolver) = make_project(
            &[
                ("packages/project-0", "packages/project-1"),
                ("packages/project-0", "project-5"),
            ],
            &["project-3"],
            None,
            TestChangeDetector::new(changed),
        );
        let affected = Some((Some("main".to_string()), None));
        let patterns: Vec<String> = patterns.iter().map(|s| s.to_string()).collect();
        let (pkgs, _) = resolver.resolve(&affected, &patterns).unwrap();
        pkgs.into_keys().collect()
    }

    #[test]
    fn affected_with_include_filter_intersects() {
        // project-5 changed → affected = {project-5, project-0}
        // filter = project-0 → result = {project-0}
        let pkgs = resolve_affected_with_filter(&["project-0"], &[("main", None, &["project-5"])]);
        assert_eq!(pkgs, HashSet::from([PackageName::from("project-0")]));
    }

    #[test]
    fn affected_with_exclude_filter_subtracts() {
        // project-5 changed → affected = {project-5, project-0}
        // filter = !project-0 → result = {project-5}
        let pkgs = resolve_affected_with_filter(&["!project-0"], &[("main", None, &["project-5"])]);
        assert_eq!(pkgs, HashSet::from([PackageName::from("project-5")]));
    }

    #[test]
    fn affected_with_filter_no_overlap_is_empty() {
        // project-5 changed → affected = {project-5, project-0}
        // filter = project-3 → result = {} (project-3 not affected)
        let pkgs = resolve_affected_with_filter(&["project-3"], &[("main", None, &["project-5"])]);
        assert!(pkgs.is_empty(), "expected empty, got {pkgs:?}");
    }

    #[test]
    fn affected_with_include_and_exclude_filter() {
        // project-1 changed → affected = {project-1, project-0}
        // filter = project-0, !project-1 → filter_result = {project-0}
        // intersection = {project-0}
        let pkgs = resolve_affected_with_filter(
            &["project-0", "!project-1"],
            &[("main", None, &["project-1"])],
        );
        assert_eq!(pkgs, HashSet::from([PackageName::from("project-0")]));
    }

    #[test]
    fn affected_with_git_range_filter_different_ref() {
        // affected("main") → project-5 changed → {project-5, project-0}
        // filter `...[develop]` → project-1 changed + dependents → {project-1,
        // project-0} intersection = {project-0}
        let pkgs = resolve_affected_with_filter(
            &["...[develop]"],
            &[
                ("main", None, &["project-5"]),
                ("develop", None, &["project-1"]),
            ],
        );
        assert_eq!(pkgs, HashSet::from([PackageName::from("project-0")]));
    }

    #[test]
    fn affected_with_git_range_filter_same_ref() {
        // Both affected and filter resolve against "main" with the same
        // changed packages. Intersection should equal the full affected set.
        let pkgs = resolve_affected_with_filter(&["...[main]"], &[("main", None, &["project-5"])]);
        assert_eq!(
            pkgs,
            HashSet::from([
                PackageName::from("project-5"),
                PackageName::from("project-0"),
            ])
        );
    }

    #[test]
    fn affected_with_dependents_filter() {
        // project-5 changed → affected = {project-5, project-0}
        // filter `...project-1` → {project-1, project-0} (project-1 + dependent
        // project-0) intersection = {project-0}
        let pkgs =
            resolve_affected_with_filter(&["...project-1"], &[("main", None, &["project-5"])]);
        assert_eq!(pkgs, HashSet::from([PackageName::from("project-0")]));
    }

    #[test]
    fn affected_with_multiple_include_filters() {
        // project-5 changed → affected = {project-5, project-0}
        // filter = project-0 ∪ project-3 = {project-0, project-3}
        // intersection = {project-0}
        let pkgs = resolve_affected_with_filter(
            &["project-0", "project-3"],
            &[("main", None, &["project-5"])],
        );
        assert_eq!(pkgs, HashSet::from([PackageName::from("project-0")]));
    }

    #[test]
    fn affected_with_multiple_exclude_filters() {
        // project-5 changed → affected = {project-5, project-0}
        // no includes → start from affected, exclude both → empty
        let pkgs = resolve_affected_with_filter(
            &["!project-0", "!project-5"],
            &[("main", None, &["project-5"])],
        );
        assert!(pkgs.is_empty(), "expected empty, got {pkgs:?}");
    }

    #[test]
    fn affected_alone_unchanged() {
        // Verify that --affected without --filter still works as before.
        let (_tempdir, resolver) = make_project(
            &[
                ("packages/project-0", "packages/project-1"),
                ("packages/project-0", "project-5"),
            ],
            &["project-3"],
            None,
            TestChangeDetector::new(&[("main", None, &["project-5"])]),
        );
        let affected = Some((Some("main".to_string()), None));
        let (pkgs, _) = resolver.resolve(&affected, &[]).unwrap();
        let names: HashSet<PackageName> = pkgs.into_keys().collect();
        assert_eq!(
            names,
            HashSet::from([
                PackageName::from("project-5"),
                PackageName::from("project-0"),
            ])
        );
    }

    fn resolve_affected_with_inference(
        inference_path: &str,
        patterns: &[&str],
        changed: &[(&str, Option<&str>, &[&str])],
    ) -> HashMap<PackageName, PackageInclusionReason> {
        let (_tempdir, base_resolver) = make_project(
            &[
                ("packages/project-0", "packages/project-1"),
                ("packages/project-0", "project-5"),
            ],
            &["project-3"],
            None,
            TestChangeDetector::new(changed),
        );
        let inference = PackageInference::calculate(
            base_resolver.turbo_root,
            &AnchoredSystemPathBuf::from_raw(inference_path).unwrap(),
            base_resolver.pkg_graph,
        );
        let resolver = FilterResolver::new_with_change_detector(
            base_resolver.pkg_graph,
            base_resolver.turbo_root,
            Some(inference),
            TestChangeDetector::new(changed),
        );
        let affected = Some((Some("main".to_string()), None));
        let patterns: Vec<String> = patterns.iter().map(|s| s.to_string()).collect();
        let (pkgs, _) = resolver.resolve(&affected, &patterns).unwrap();
        pkgs
    }

    #[test]
    fn affected_from_dependent_package_subdirectory() {
        let pkgs = resolve_affected_with_inference(
            "packages/project-0",
            &[],
            &[("main", None, &["project-5"])],
        );
        assert_eq!(
            pkgs.keys().cloned().collect::<HashSet<_>>(),
            HashSet::from([PackageName::from("project-0")])
        );
        assert_eq!(
            pkgs.get(&PackageName::from("project-0")),
            Some(&PackageInclusionReason::DependencyChanged {
                dependency: PackageName::from("project-5"),
            })
        );
    }

    #[test]
    fn affected_from_non_package_subdirectory() {
        let pkgs = resolve_affected_with_inference(
            "packages",
            &[],
            &[("main", None, &["project-5", "project-3"])],
        );
        assert_eq!(
            pkgs.into_keys().collect::<HashSet<_>>(),
            HashSet::from([PackageName::from("project-0")])
        );
    }

    #[test]
    fn affected_with_explicit_filter_from_package_subdirectory() {
        let pkgs = resolve_affected_with_inference(
            "packages/project-0",
            &["project-3"],
            &[("main", None, &["project-3"])],
        );
        assert_eq!(
            pkgs.into_keys().collect::<HashSet<_>>(),
            HashSet::from([PackageName::from("project-3")])
        );
    }

    #[test]
    fn affected_with_explicit_filter_from_non_package_subdirectory() {
        let pkgs = resolve_affected_with_inference(
            "packages",
            &["project-3"],
            &[("main", None, &["project-3"])],
        );
        assert_eq!(
            pkgs.into_keys().collect::<HashSet<_>>(),
            HashSet::from([PackageName::from("project-3")])
        );
    }

    #[test]
    fn affected_with_exclude_filter_from_package_subdirectory() {
        let pkgs = resolve_affected_with_inference(
            "packages/project-0",
            &["!project-0"],
            &[("main", None, &["project-5"])],
        );
        assert_eq!(
            pkgs.into_keys().collect::<HashSet<_>>(),
            HashSet::from([PackageName::from("project-5")])
        );
    }

    #[test]
    fn affected_from_unaffected_package_subdirectory_is_empty() {
        let pkgs = resolve_affected_with_inference(
            "packages/project-0",
            &[],
            &[("main", None, &["project-3"])],
        );
        assert!(pkgs.is_empty(), "expected empty, got {pkgs:?}");
    }

    #[test]
    fn affected_from_changed_dependency_package_subdirectory_stays_scoped() {
        let pkgs =
            resolve_affected_with_inference("project-5", &[], &[("main", None, &["project-5"])]);
        assert_eq!(
            pkgs.into_keys().collect::<HashSet<_>>(),
            HashSet::from([PackageName::from("project-5")])
        );
    }
}
