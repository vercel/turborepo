//! Task selection for one run.
//!
//! [`SelectionStrategy`] is the resolved form of the selection future flags and
//! the run's options. Its resolver is the only place the run builder reads
//! those flags, and the builder derives its selection booleans from the
//! strategy.

use turborepo_scope::TargetSelector;
use turborepo_turbo_json::FutureFlags;
use turborepo_types::ScopeOpts;

/// How a watch rerun narrows the tasks it keeps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WatchSelection {
    /// No watch narrowing is active.
    None,
    /// Narrow to the watcher's entrypoint packages.
    ByPackage,
    /// Narrow to tasks whose declared inputs include changed files.
    ByChangedFiles,
}

/// How one run selects the packages and tasks it plans.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SelectionStrategy {
    /// Package-level `--filter` and `--affected` selection.
    Packages { strict_entrypoints: bool },
    /// Task-level filtering from tag selectors or `filterUsingTasks`.
    Tasks {
        has_tag_filter: bool,
        filter_using_tasks: bool,
        affected_uses_task_inputs: bool,
        watch: WatchSelection,
        strict_entrypoints: bool,
    },
    /// Task-level `--affected` selection from `affectedUsingTaskInputs`.
    AffectedTaskInputs {
        package_scope: bool,
        watch: WatchSelection,
        strict_entrypoints: bool,
    },
    /// A watch rerun narrowed to the watcher's entrypoint packages.
    WatchByPackage { strict_entrypoints: bool },
    /// A watch rerun narrowed to tasks whose inputs changed.
    WatchByChangedFiles { strict_entrypoints: bool },
    /// Whole-graph selection with every task in the graph.
    Everything {
        watch: WatchSelection,
        strict_entrypoints: bool,
    },
}

impl SelectionStrategy {
    /// Resolves the selection mode for one run.
    pub(crate) fn resolve(
        flags: &FutureFlags,
        scope: &ScopeOpts,
        selectors: &[TargetSelector],
        has_entrypoint_packages: bool,
        has_changed_files: bool,
        add_all_tasks: bool,
    ) -> Self {
        let has_tag_filter = selectors.iter().any(|selector| selector.tag.is_some());
        let has_selectors = !selectors.is_empty();
        let has_affected = scope.affected_range.is_some();

        let use_task_level_filter =
            has_tag_filter || (flags.filter_using_tasks && (has_selectors || has_affected));
        let use_task_level_affected =
            !use_task_level_filter && has_affected && flags.affected_using_task_inputs;

        let watch = if has_changed_files && flags.watch_using_task_inputs {
            WatchSelection::ByChangedFiles
        } else if has_entrypoint_packages {
            WatchSelection::ByPackage
        } else {
            WatchSelection::None
        };

        let strict_entrypoints = flags.strict_task_entrypoint_selection;

        if use_task_level_filter {
            SelectionStrategy::Tasks {
                has_tag_filter,
                filter_using_tasks: flags.filter_using_tasks,
                affected_uses_task_inputs: flags.filter_using_tasks
                    || flags.affected_using_task_inputs,
                watch,
                strict_entrypoints,
            }
        } else if use_task_level_affected {
            SelectionStrategy::AffectedTaskInputs {
                package_scope: has_selectors || scope.pkg_inference_root.is_some(),
                watch,
                strict_entrypoints,
            }
        } else if add_all_tasks {
            SelectionStrategy::Everything {
                watch,
                strict_entrypoints,
            }
        } else {
            match watch {
                WatchSelection::ByChangedFiles => {
                    SelectionStrategy::WatchByChangedFiles { strict_entrypoints }
                }
                WatchSelection::ByPackage => {
                    SelectionStrategy::WatchByPackage { strict_entrypoints }
                }
                WatchSelection::None => SelectionStrategy::Packages { strict_entrypoints },
            }
        }
    }

    pub(crate) fn use_task_level_filter(&self) -> bool {
        matches!(self, Self::Tasks { .. })
    }

    pub(crate) fn use_task_level_affected(&self) -> bool {
        matches!(self, Self::AffectedTaskInputs { .. })
    }

    pub(crate) fn has_tag_filter(&self) -> bool {
        matches!(
            self,
            Self::Tasks {
                has_tag_filter: true,
                ..
            }
        )
    }

    pub(crate) fn filter_using_tasks(&self) -> bool {
        matches!(
            self,
            Self::Tasks {
                filter_using_tasks: true,
                ..
            }
        )
    }

    pub(crate) fn affected_uses_task_inputs(&self) -> bool {
        matches!(
            self,
            Self::Tasks {
                affected_uses_task_inputs: true,
                ..
            }
        )
    }

    pub(crate) fn has_task_level_affected_package_scope(&self) -> bool {
        matches!(
            self,
            Self::AffectedTaskInputs {
                package_scope: true,
                ..
            }
        )
    }

    pub(crate) fn watch_selection(&self) -> WatchSelection {
        match self {
            Self::Tasks { watch, .. }
            | Self::AffectedTaskInputs { watch, .. }
            | Self::Everything { watch, .. } => *watch,
            Self::WatchByPackage { .. } => WatchSelection::ByPackage,
            Self::WatchByChangedFiles { .. } => WatchSelection::ByChangedFiles,
            Self::Packages { .. } => WatchSelection::None,
        }
    }

    pub(crate) fn use_watch_task_level_filter(&self) -> bool {
        self.watch_selection() == WatchSelection::ByChangedFiles
    }

    pub(crate) fn strict_entrypoints(&self) -> bool {
        match self {
            Self::Packages { strict_entrypoints }
            | Self::Tasks {
                strict_entrypoints, ..
            }
            | Self::AffectedTaskInputs {
                strict_entrypoints, ..
            }
            | Self::WatchByPackage { strict_entrypoints }
            | Self::WatchByChangedFiles { strict_entrypoints }
            | Self::Everything {
                strict_entrypoints, ..
            } => *strict_entrypoints,
        }
    }

    pub(crate) fn needs_all_packages(&self) -> bool {
        matches!(
            self,
            Self::Tasks { .. }
                | Self::AffectedTaskInputs { .. }
                | Self::WatchByChangedFiles { .. }
                | Self::Everything { .. }
        )
    }

    pub(crate) fn needs_task_graph_for_scope(&self) -> bool {
        self.use_task_level_filter() || self.use_task_level_affected()
    }
}

#[cfg(test)]
mod tests {
    use turbopath::AnchoredSystemPathBuf;

    use super::*;

    fn include_selector() -> TargetSelector {
        TargetSelector {
            name_pattern: "app".into(),
            raw: "app".into(),
            ..Default::default()
        }
    }

    fn exclude_selector() -> TargetSelector {
        TargetSelector {
            name_pattern: "app".into(),
            raw: "!app".into(),
            exclude: true,
            ..Default::default()
        }
    }

    fn tag_selector() -> TargetSelector {
        TargetSelector {
            name_pattern: "*".into(),
            raw: "tag:ci".into(),
            tag: Some("ci".into()),
            ..Default::default()
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn resolve(
        filter_using_tasks: bool,
        affected_using_task_inputs: bool,
        strict_task_entrypoint_selection: bool,
        watch_using_task_inputs: bool,
        selectors: &[TargetSelector],
        affected: bool,
        inference: bool,
        entrypoint_packages: bool,
        changed_files: bool,
        add_all_tasks: bool,
    ) -> SelectionStrategy {
        let flags = FutureFlags {
            filter_using_tasks,
            affected_using_task_inputs,
            strict_task_entrypoint_selection,
            watch_using_task_inputs,
            ..Default::default()
        };
        let scope = ScopeOpts {
            affected_range: affected.then_some((None, None)),
            pkg_inference_root: inference
                .then(|| AnchoredSystemPathBuf::from_raw("packages/app").unwrap()),
            ..Default::default()
        };
        SelectionStrategy::resolve(
            &flags,
            &scope,
            selectors,
            entrypoint_packages,
            changed_files,
            add_all_tasks,
        )
    }

    #[test]
    fn derived_booleans_match_the_selection_rules() {
        let selector_cases = [
            vec![],
            vec![include_selector()],
            vec![exclude_selector()],
            vec![tag_selector()],
        ];
        for filter_using_tasks in [false, true] {
            for affected_using_task_inputs in [false, true] {
                for strict in [false, true] {
                    for watch_using_task_inputs in [false, true] {
                        for selectors in &selector_cases {
                            for affected in [false, true] {
                                for inference in [false, true] {
                                    for entrypoint_packages in [false, true] {
                                        for changed_files in [false, true] {
                                            for add_all_tasks in [false, true] {
                                                let selection = resolve(
                                                    filter_using_tasks,
                                                    affected_using_task_inputs,
                                                    strict,
                                                    watch_using_task_inputs,
                                                    selectors,
                                                    affected,
                                                    inference,
                                                    entrypoint_packages,
                                                    changed_files,
                                                    add_all_tasks,
                                                );

                                                let has_tag_filter = selectors
                                                    .iter()
                                                    .any(|selector| selector.tag.is_some());
                                                let has_selectors = !selectors.is_empty();
                                                let use_task_level_filter = has_tag_filter
                                                    || (filter_using_tasks
                                                        && (has_selectors || affected));
                                                let use_task_level_affected = !use_task_level_filter
                                                    && affected
                                                    && affected_using_task_inputs;
                                                let package_scope = use_task_level_affected
                                                    && (has_selectors || inference);
                                                let watch_filter =
                                                    changed_files && watch_using_task_inputs;
                                                let needs_all = use_task_level_affected
                                                    || use_task_level_filter
                                                    || watch_filter
                                                    || add_all_tasks;
                                                let expected_watch = if watch_filter {
                                                    WatchSelection::ByChangedFiles
                                                } else if entrypoint_packages {
                                                    WatchSelection::ByPackage
                                                } else {
                                                    WatchSelection::None
                                                };

                                                assert_eq!(
                                                    selection.use_task_level_filter(),
                                                    use_task_level_filter
                                                );
                                                assert_eq!(
                                                    selection.use_task_level_affected(),
                                                    use_task_level_affected
                                                );
                                                assert_eq!(
                                                    selection.has_tag_filter(),
                                                    has_tag_filter
                                                );
                                                assert_eq!(
                                                    selection.filter_using_tasks(),
                                                    filter_using_tasks
                                                        && (has_selectors || affected)
                                                );
                                                assert_eq!(
                                                    selection.affected_uses_task_inputs(),
                                                    use_task_level_filter
                                                        && (filter_using_tasks
                                                            || affected_using_task_inputs)
                                                );
                                                assert_eq!(
                                                    selection
                                                        .has_task_level_affected_package_scope(),
                                                    package_scope
                                                );
                                                assert_eq!(
                                                    selection.use_watch_task_level_filter(),
                                                    watch_filter
                                                );
                                                assert_eq!(
                                                    selection.watch_selection(),
                                                    expected_watch
                                                );
                                                assert_eq!(
                                                    selection.needs_all_packages(),
                                                    needs_all
                                                );
                                                assert_eq!(selection.strict_entrypoints(), strict);
                                                assert_eq!(
                                                    selection.needs_task_graph_for_scope(),
                                                    (filter_using_tasks
                                                        && (has_selectors || affected))
                                                        || (affected_using_task_inputs && affected)
                                                        || has_tag_filter
                                                );
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn strategies_name_their_modes() {
        assert!(matches!(
            resolve(
                false,
                false,
                false,
                false,
                &[],
                false,
                false,
                false,
                false,
                false
            ),
            SelectionStrategy::Packages { .. }
        ));
        assert!(matches!(
            resolve(
                true,
                false,
                false,
                false,
                &[include_selector()],
                false,
                false,
                false,
                false,
                false
            ),
            SelectionStrategy::Tasks { .. }
        ));
        assert!(matches!(
            resolve(
                false,
                true,
                false,
                false,
                &[],
                true,
                false,
                false,
                false,
                false
            ),
            SelectionStrategy::AffectedTaskInputs { .. }
        ));
        assert!(matches!(
            resolve(
                false,
                false,
                false,
                false,
                &[],
                false,
                false,
                true,
                false,
                false
            ),
            SelectionStrategy::WatchByPackage { .. }
        ));
        assert!(matches!(
            resolve(
                false,
                false,
                false,
                true,
                &[],
                false,
                false,
                false,
                true,
                false
            ),
            SelectionStrategy::WatchByChangedFiles { .. }
        ));
        assert!(matches!(
            resolve(
                false,
                false,
                false,
                false,
                &[],
                false,
                false,
                false,
                false,
                true
            ),
            SelectionStrategy::Everything { .. }
        ));
    }

    #[test]
    fn watch_and_task_selection_combine() {
        let tasks = resolve(
            true,
            false,
            false,
            true,
            &[include_selector()],
            false,
            false,
            true,
            true,
            false,
        );
        assert!(matches!(
            tasks,
            SelectionStrategy::Tasks {
                watch: WatchSelection::ByChangedFiles,
                ..
            }
        ));
        assert!(tasks.use_task_level_filter());
        assert!(tasks.use_watch_task_level_filter());
        assert!(tasks.needs_all_packages());

        let affected = resolve(
            false,
            true,
            false,
            true,
            &[include_selector()],
            true,
            false,
            true,
            true,
            false,
        );
        assert!(matches!(
            affected,
            SelectionStrategy::AffectedTaskInputs {
                watch: WatchSelection::ByChangedFiles,
                package_scope: true,
                ..
            }
        ));
        assert!(affected.use_task_level_affected());
        assert!(affected.use_watch_task_level_filter());
        assert!(affected.needs_all_packages());

        let everything = resolve(
            false,
            false,
            true,
            true,
            &[],
            false,
            false,
            true,
            true,
            true,
        );
        assert!(matches!(
            everything,
            SelectionStrategy::Everything {
                watch: WatchSelection::ByChangedFiles,
                strict_entrypoints: true,
            }
        ));
        assert!(!everything.needs_task_graph_for_scope());
    }
}
