//! Narrow test entrypoints before scheduling dependencies. Keep any task that
//! trace cannot map to a complete test inventory.
use std::collections::HashMap;

use turborepo_cargo::CargoTaskContract;
use turborepo_query_api::{QueryRun, QueryTaskId};
use turborepo_repository::package_graph::PackageName;
use turborepo_trace::{Packages, Repo, affected_cargo_packages};
use turborepo_types::TaskCommandOverride;

use crate::affected_tasks::TaskChangeReason;

pub(super) fn narrow(
    run: &dyn QueryRun,
    selected: &mut HashMap<QueryTaskId, TaskChangeReason>,
    changes: &turborepo_types::TaskInputChanges,
    base: Option<String>,
    head: Option<String>,
) {
    let workspace = run.workspace();
    let flags = &workspace.root_turbo_json().future_flags;
    // Package-level queries intentionally include every task of a changed package.
    if !flags.experimental_cargo_workspaces
        || !(flags.affected_using_task_inputs || flags.filter_using_tasks)
        || !selected
            .keys()
            .any(|id| id.task == "test" || id.task.starts_with("test:"))
        || selected
            .values()
            .any(|reason| !matches!(reason, TaskChangeReason::FileChanged { .. }))
    {
        return;
    }
    if changes.files.is_empty()
        || changes
            .files
            .iter()
            .any(|file| !file.as_str().ends_with(".rs"))
    {
        return;
    }
    let Some(cx) = run.test_trace_context() else {
        return;
    };
    let graph = workspace.pkg_dep_graph();
    let packages = Packages::new(graph);
    let repo = Repo {
        root: workspace.repo_root(),
        cwd: workspace.repo_root(),
        packages: &packages,
        scm: &workspace.scm,
        root_turbo_json: cx.config,
        cache_dir: &cx.cache_dir,
    };
    let mut workspace_has_tests = HashMap::new();
    let mut refreshed = false;
    selected.retain(|id, _| {
        let Some(def) = run.task_definition(id) else {
            return true;
        };
        if !def.inputs.globs.is_empty()
            || def.inputs.has_deferred_inputs()
            || def.persistent
            || def.interactive
            || def.with.is_some()
        {
            return true;
        }
        let Some(context) = graph.package_task_context(&PackageName::from(id.package.as_str()))
        else {
            return true;
        };
        let Some(contract) = context.task_contract().contract::<CargoTaskContract>() else {
            return true;
        };
        let Some(members) = contract.workspace_members() else {
            return true;
        };
        if !matches!(def.command, None | Some(TaskCommandOverride::Aggregate)) {
            return true;
        }
        let native = context.native_tasks();
        let Some(test) = native.get("test").and_then(|t| t.command()) else {
            return true;
        };
        if test.arguments.prefix != ["test", "--workspace"]
            || !test.arguments.suffix.iter().any(|arg| arg == "--locked")
        {
            return true;
        }
        // A test expansion may also contain a build of the examples. An
        // empty test selection says nothing about that command.
        if id.task != "test"
            && !native
                .get(&id.task)
                .and_then(|t| t.command())
                .is_some_and(|cmd| {
                    cmd.expansion_parent.as_deref() == Some("test")
                        && cmd
                            .arguments
                            .prefix
                            .first()
                            .is_some_and(|sub| sub == "test")
                })
        {
            return true;
        }
        *workspace_has_tests
            .entry(id.package.clone())
            .or_insert_with(|| {
                refreshed = true;
                let Ok(Some(selection)) = affected_cargo_packages(
                    &repo,
                    members,
                    contract.excluded_tests(),
                    base.clone(),
                    head.clone(),
                    &cx.probe_env,
                ) else {
                    return true;
                };
                selection
                    .packages
                    .keys()
                    .any(|name| contract.includes_tests(name))
            })
    });
    // The selector refreshes the persistent graph and its per-machine caches;
    // apply the same retention as Session::select_if after the selection.
    if refreshed && (cx.cache_max_age.is_some() || cx.cache_max_size.is_some()) {
        turborepo_trace::evict_graph(
            workspace.repo_root().as_std_path(),
            cx.cache_max_age,
            cx.cache_max_size,
        );
    }
}
