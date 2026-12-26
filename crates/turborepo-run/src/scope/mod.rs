//! Package scope resolution.
//!
//! This module delegates to the `turborepo_scope` crate for all scope
//! resolution logic.

use std::collections::HashMap;

use turbopath::AbsoluteSystemPath;
use turborepo_repository::{
    change_mapper::PackageInclusionReason,
    package_graph::{PackageGraph, PackageName},
    repo_files::RepoFiles,
};
use turborepo_scm::SCM;
use turborepo_scope::{GitChangeDetector, ScopeChangeDetector, Selection, filter::ResolutionError};
use turborepo_turbo_json::TurboJson;
use turborepo_types::{FilterMode, ScopeOpts};

#[expect(
    clippy::result_large_err,
    reason = "scope resolution returns turborepo-scope's resolution error"
)]
pub(crate) fn change_detector<'a>(
    opts: &'a ScopeOpts,
    selection: &Selection,
    turbo_root: &'a AbsoluteSystemPath,
    pkg_graph: &'a PackageGraph,
    scm: &'a SCM,
    root_turbo_json: &'a TurboJson,
    repo_files: &RepoFiles,
) -> Result<ScopeChangeDetector<'a>, ResolutionError> {
    let root_global_deps = root_global_deps(selection, root_turbo_json);
    let global_deps = opts
        .global_deps
        .iter()
        .map(String::as_str)
        .chain(root_global_deps.iter().map(String::as_str));
    ScopeChangeDetector::new(
        turbo_root,
        scm,
        pkg_graph,
        repo_files.clone(),
        global_deps,
        vec![],
    )
    .map(|detector| {
        detector.with_managed_setup(has_committed_setup_lock(turbo_root, scm, root_turbo_json))
    })
    .map_err(ResolutionError::GlobalDependenciesGlob)
}

fn root_global_deps<'a>(selection: &Selection, root_turbo_json: &'a TurboJson) -> &'a [String] {
    // With `globalConfiguration`, `global.inputs` are task inputs only for an
    // affected-range request that opted into task-input matching; package-level
    // queries keep the legacy all-packages behavior even when `filterUsingTasks`
    // is on. Without this, that early return skips lockfile and root-dependency
    // resolution, and tasks that exclude the global input still need those
    // changes.
    let task_level_inputs = selection.affected_range().is_some()
        && root_turbo_json.future_flags.affected_using_task_inputs;
    if task_level_inputs {
        root_turbo_json.global_deps_for_hash()
    } else {
        root_turbo_json.global_deps.as_slice()
    }
}

/// A local, uncommitted setup lock does not opt change detection into managed
/// mode. Reading HEAD also keeps a working-tree deletion globally affected.
pub(crate) fn has_committed_setup_lock(
    turbo_root: &AbsoluteSystemPath,
    scm: &SCM,
    root_turbo_json: &TurboJson,
) -> bool {
    root_turbo_json.future_flags.experimental_setup
        && scm
            .is_path_committed(&turbo_root.join_component("turbo.lock"))
            .unwrap_or(false)
}

#[expect(
    clippy::result_large_err,
    reason = "scope resolution returns turborepo-scope's resolution error"
)]
pub(crate) fn resolve_packages_with_change_detector<T: GitChangeDetector>(
    selection: &Selection,
    turbo_root: &AbsoluteSystemPath,
    pkg_graph: &PackageGraph,
    change_detector: T,
) -> Result<(HashMap<PackageName, PackageInclusionReason>, FilterMode), ResolutionError> {
    turborepo_scope::resolve_packages_with_change_detector(
        selection,
        turbo_root,
        pkg_graph,
        change_detector,
    )
}

#[cfg(test)]
mod tests {
    use turborepo_turbo_json::{FutureFlags, TurboJson};

    use super::*;

    #[test]
    fn change_detector_reads_affected_policy_from_selection() {
        let mut root_turbo_json = TurboJson::default();
        root_turbo_json.global_deps = vec!["tsconfig.json".to_string()];
        root_turbo_json.future_flags = FutureFlags {
            affected_using_task_inputs: true,
            global_configuration: true,
            ..Default::default()
        };
        let affected =
            Selection::default().with_affected_range(Some((Some("main".to_string()), None)));

        assert_eq!(
            root_global_deps(&affected, &root_turbo_json),
            &[] as &[String],
            "task-input matching excludes global inputs from the global hash"
        );
        assert_eq!(
            root_global_deps(&Selection::default(), &root_turbo_json),
            ["tsconfig.json"],
            "a selection without an affected range keeps package-level globals"
        );
    }
}
