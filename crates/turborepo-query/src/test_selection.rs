//! Narrow test entrypoints before scheduling dependencies. Keep any task that
//! trace cannot map to a complete test inventory.
use std::collections::{HashMap, HashSet};

use turborepo_cargo::CargoTaskContract;
use turborepo_query_api::{QueryRun, QueryTaskId};
use turborepo_repository::package_graph::PackageName;
use turborepo_scm::input_matching::{CompiledEffectiveInputs, GlobCache};
use turborepo_trace::{Packages, Repo, affected_cargo_packages};
use turborepo_types::{EffectiveTaskInputs, TaskCommandOverride, TaskInputs};

use crate::affected_tasks::TaskChangeReason;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Selection {
    NoExecutableChange,
    NoTests,
    Keep,
}

pub(super) fn narrow(
    run: &dyn QueryRun,
    selected: &mut HashMap<QueryTaskId, TaskChangeReason>,
    changes: &turborepo_types::TaskInputChanges,
    base: Option<String>,
    head: Option<String>,
    spared: &mut HashSet<QueryTaskId>,
) {
    let workspace = run.workspace();
    let flags = &workspace.root_turbo_json().future_flags;
    if !flags.experimental_cargo_workspaces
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
    let mut workspaces = HashMap::new();
    for id in selected
        .keys()
        .filter(|id| id.task == "test" || id.task.starts_with("test:"))
    {
        if workspaces.contains_key(&id.package) {
            continue;
        }
        let Some(context) = graph.package_task_context(&PackageName::from(id.package.as_str()))
        else {
            continue;
        };
        let Some(contract) = context.task_contract().contract::<CargoTaskContract>() else {
            continue;
        };
        let Some(members) = contract.workspace_members() else {
            continue;
        };
        let Some(test) = context.native_tasks().get("test").and_then(|t| t.command()) else {
            continue;
        };
        if test.arguments.prefix != ["test", "--workspace"]
            || !test.arguments.suffix.iter().any(|arg| arg == "--locked")
        {
            continue;
        }
        let selection = affected_cargo_packages(
            &repo,
            members,
            contract.excluded_tests(),
            base.clone(),
            head.clone(),
            &cx.probe_env,
        )
        .ok()
        .flatten();
        let decision = match selection {
            Some(s) if !s.packages.keys().any(|name| contract.includes_tests(name)) => {
                if s.source_only {
                    Selection::NoExecutableChange
                } else {
                    Selection::NoTests
                }
            }
            _ => Selection::Keep,
        };
        workspaces.insert(id.package.clone(), decision);
    }
    if workspaces.is_empty() {
        return;
    }
    let source_only = workspaces
        .values()
        .all(|result| *result == Selection::NoExecutableChange);
    let mut cache = GlobCache::default();
    selected.retain(|id, _| {
        if id.task != "build" && id.task != "test" && !id.task.starts_with("test:") {
            return true;
        }
        let Some(def) = run.task_definition(id) else {
            return true;
        };
        if def.inputs.has_deferred_inputs()
            || def.persistent
            || def.interactive
            || def.with.is_some()
            || !matches!(
                def.command,
                None | Some(TaskCommandOverride::Aggregate) | Some(TaskCommandOverride::OptOut)
            )
        {
            return true;
        }
        let package = PackageName::from(id.package.as_str());
        let Some(context) = graph.package_task_context(&package) else {
            return true;
        };
        if context
            .task_contract()
            .contract::<CargoTaskContract>()
            .is_none()
        {
            return true;
        }
        let Some(command) = context
            .native_tasks()
            .get(&id.task)
            .and_then(|t| t.command())
        else {
            return true;
        };
        if id.task.starts_with("test:") && command.expansion_parent.as_deref() != Some("test") {
            return true;
        }
        // Examples are compiled, not executed. A test-only decision must
        // never skip a build or the hash-only dependency of a native binding.
        let empty_test = workspaces.get(&id.package) == Some(&Selection::NoTests)
            && command
                .arguments
                .prefix
                .first()
                .is_some_and(|sub| sub == "test")
            && (flags.affected_using_task_inputs || flags.filter_using_tasks);
        if !source_only && !empty_test {
            return true;
        }
        // Compile only authored globs. Including Cargo's derived globs here
        // would match every source file again, defeating the projection.
        if !def.inputs.globs.is_empty() {
            let Some(dir) = graph.package_dir(&package) else {
                return true;
            };
            let inputs = EffectiveTaskInputs {
                declared: &TaskInputs::new(def.inputs.globs.clone()),
                tracked_outputs: &def.outputs,
            };
            let Ok(compiled) =
                CompiledEffectiveInputs::compile(inputs, workspace.repo_root(), dir, &mut cache)
            else {
                return true;
            };
            let root = dir.to_unix().to_string();
            let prefix = if root.is_empty() {
                String::new()
            } else {
                format!("{root}/")
            };
            if changes.files.iter().any(|file| {
                compiled.matches_declared_explicit(file.to_unix().as_str(), &root, &prefix)
            }) {
                return true;
            }
        }
        spared.insert(id.clone());
        false
    });
    // The selector refreshes the persistent graph and its per-machine caches;
    // apply the same retention as Session::select_if after the selection.
    if cx.cache_max_age.is_some() || cx.cache_max_size.is_some() {
        turborepo_trace::evict_graph(
            workspace.repo_root().as_std_path(),
            cx.cache_max_age,
            cx.cache_max_size,
        );
    }
}
