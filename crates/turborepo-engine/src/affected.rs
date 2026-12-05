//! Shared task-level affected detection for both `turbo run --affected`
//! and `turbo query { affectedTasks }`.
//!
//! Iterates **all** engine tasks and checks each task's `inputs` globs
//! against a set of changed files. This is the canonical implementation
//! that both code paths must use to avoid divergence on which tasks are
//! considered (e.g. tasks with `$TURBO_ROOT$` inputs in non-affected
//! packages).

use std::collections::{HashMap, hash_map::Entry};

use turborepo_repository::package_graph::{PackageGraph, PackageName};
use turborepo_task_id::TaskId;
use turborepo_types::{
    EffectiveTaskInputs, TaskDefinition, TaskInputChanges, TaskInputs, TaskOutputs,
    task_input_matching::{
        CompiledEffectiveInputs, CompiledPackageLocalInputs, is_plain_package_path,
    },
};

use crate::{Built, Engine};

#[derive(Debug, thiserror::Error)]
pub enum AffectednessError {
    #[error("engine task refers to unknown package {0}")]
    UnknownTaskPackage(PackageName),
    #[error("invalid input glob {glob:?} for task {task}: {error}")]
    InvalidGlob {
        task: TaskId<'static>,
        glob: String,
        error: String,
    },
}

/// Fallback inputs when a task has no definition in the engine.
/// `default: true` means all files in the package directory are considered
/// inputs, matching turbo's default hashing behavior.
static DEFAULT_TASK_INPUTS: TaskInputs = TaskInputs {
    globs: Vec::new(),
    derived_globs: Vec::new(),
    default: true,
    jit_globs: Vec::new(),
    jit_default: false,
    dependency_outputs: None,
    eager: true,
};

static DEFAULT_TASK_OUTPUTS: TaskOutputs = TaskOutputs {
    inclusions: Vec::new(),
    exclusions: Vec::new(),
};

/// Returns the set of tasks whose effective inputs match a changed file.
///
/// Iterates every task in the engine regardless of which packages are
/// "affected" at the package level. This is critical for correctness:
/// a task in a non-affected package may declare `$TURBO_ROOT$` inputs
/// (resolved to `../../` globs) that reference changed root-level files.
///
/// The returned map associates each affected task with the repo-relative
/// path of the first file that matched its inputs. Callers that don't
/// need the file path can discard the values.
///
/// Does NOT include transitive dependents. Callers should propagate
/// through the task graph separately if needed.
///
/// # Errors
///
/// Returns an error when an engine task refers to a package absent from
/// authoritative repository knowledge or contains an invalid input glob.
pub fn match_tasks_against_changed_files(
    engine: &Engine<Built, TaskDefinition>,
    pkg_dep_graph: &PackageGraph,
    changed_files: &TaskInputChanges,
) -> Result<HashMap<TaskId<'static>, String>, AffectednessError> {
    struct PackageMatchInfo {
        pkg_str: String,
        pkg_prefix_slash: String,
        plain_path: bool,
        in_package_range: std::ops::Range<usize>,
    }

    let mut matched = HashMap::new();

    // Sort once by Unix path so every non-root package's changed files form a
    // contiguous range retrievable in O(log F) via binary search.
    let mut changed_unix: Vec<(String, bool)> = changed_files
        .files
        .iter()
        .map(|f| (f.to_unix().to_string(), changed_files.tracked.contains(f)))
        .collect();
    changed_unix.sort_unstable_by(|(a, _), (b, _)| a.cmp(b));

    let mut pkg_info_cache: HashMap<&str, PackageMatchInfo> = HashMap::new();
    // Package-local inputs compile once per distinct `EffectiveTaskInputs`
    // across all packages instead of once per `(package, inputs)` pair.
    // `None` indicates inputs containing patterns that may reach outside the
    // package (e.g. `$TURBO_ROOT$` / `../`) and must compile per package.
    let mut local_compiled_cache: HashMap<
        EffectiveTaskInputs<'_>,
        Option<CompiledPackageLocalInputs>,
    > = HashMap::new();
    let mut per_pkg_compiled_cache: HashMap<
        (String, EffectiveTaskInputs<'_>),
        CompiledEffectiveInputs,
    > = HashMap::new();
    let mut upper_bound = String::new();

    for task_id in engine.task_ids() {
        let pkg_key = task_id.package();
        let pkg_info = match pkg_info_cache.entry(pkg_key) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => {
                let pkg_name = PackageName::from(pkg_key);
                let pkg_dir = pkg_dep_graph
                    .package_dir(&pkg_name)
                    .ok_or_else(|| AffectednessError::UnknownTaskPackage(pkg_name.clone()))?;
                let pkg_str = pkg_dir.to_unix().to_string();
                let plain_path = is_plain_package_path(&pkg_str);
                let (pkg_prefix_slash, in_package_range) = if pkg_str.is_empty() {
                    (String::new(), 0..changed_unix.len())
                } else {
                    let prefix = format!("{pkg_str}/");
                    // `'/'` is 0x2F and `'0'` is 0x30, so every path starting
                    // with `"{pkg_str}/"` lies in `[prefix, "{pkg_str}0")`.
                    upper_bound.clear();
                    upper_bound.push_str(&pkg_str);
                    upper_bound.push('0');
                    let start = changed_unix.partition_point(|(f, _)| f.as_str() < prefix.as_str());
                    let end = changed_unix[start..]
                        .partition_point(|(f, _)| f.as_str() < upper_bound.as_str())
                        + start;
                    (prefix, start..end)
                };
                entry.insert(PackageMatchInfo {
                    pkg_str,
                    pkg_prefix_slash,
                    plain_path,
                    in_package_range,
                })
            }
        };

        let inputs = engine
            .task_definition(task_id)
            .map(|def| EffectiveTaskInputs {
                declared: &def.inputs,
                tracked_outputs: &def.outputs,
            })
            .unwrap_or(EffectiveTaskInputs {
                declared: &DEFAULT_TASK_INPUTS,
                tracked_outputs: &DEFAULT_TASK_OUTPUTS,
            });

        if pkg_info.plain_path {
            let local_compiled = match local_compiled_cache.entry(inputs) {
                Entry::Occupied(entry) => entry.into_mut().as_ref(),
                Entry::Vacant(entry) => {
                    let compiled =
                        CompiledPackageLocalInputs::try_compile(inputs).map_err(|error| {
                            AffectednessError::InvalidGlob {
                                task: task_id.clone(),
                                glob: error.glob,
                                error: error.error.to_string(),
                            }
                        })?;
                    entry.insert(compiled).as_ref()
                }
            };

            if let Some(local) = local_compiled {
                for (file_unix, tracked_change) in &changed_unix[pkg_info.in_package_range.clone()]
                {
                    let rel = file_unix
                        .strip_prefix(pkg_info.pkg_prefix_slash.as_str())
                        .unwrap_or(file_unix);
                    if local.matches_relative(rel, *tracked_change) {
                        matched.insert(task_id.clone(), file_unix.clone());
                        break;
                    }
                }
                continue;
            }
        }

        let cache_key = (pkg_info.pkg_str.clone(), inputs);
        let compiled = match per_pkg_compiled_cache.entry(cache_key) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => {
                let compiled = CompiledEffectiveInputs::compile(inputs, &pkg_info.pkg_str)
                    .map_err(|error| AffectednessError::InvalidGlob {
                        task: task_id.clone(),
                        glob: error.glob,
                        error: error.error.to_string(),
                    })?;
                entry.insert(compiled)
            }
        };

        let candidates = if compiled.reaches_outside_package() {
            &changed_unix[..]
        } else {
            &changed_unix[pkg_info.in_package_range.clone()]
        };

        for (file_unix, tracked_change) in candidates {
            if compiled.matches(
                file_unix,
                &pkg_info.pkg_str,
                &pkg_info.pkg_prefix_slash,
                *tracked_change,
            ) {
                matched.insert(task_id.clone(), file_unix.clone());
                break;
            }
        }
    }

    Ok(matched)
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use turbopath::{AbsoluteSystemPath, AnchoredSystemPathBuf};
    use turborepo_errors::Spanned;
    use turborepo_repository::{
        discovery::{DiscoveryResponse, PackageDiscovery},
        package_graph::PackageGraph,
        package_json::PackageJson,
        package_manager::PackageManager,
    };
    use turborepo_task_id::TaskId;
    use turborepo_types::{TaskDefinition, TaskInputs};

    use super::*;
    use crate::Building;

    struct MockDiscovery;

    impl PackageDiscovery for MockDiscovery {
        async fn discover_packages(
            &self,
        ) -> Result<DiscoveryResponse, turborepo_repository::discovery::Error> {
            Ok(DiscoveryResponse {
                package_manager: PackageManager::Npm,
                workspaces: vec![],
            })
        }

        async fn discover_packages_blocking(
            &self,
        ) -> Result<DiscoveryResponse, turborepo_repository::discovery::Error> {
            self.discover_packages().await
        }
    }

    async fn make_pkg_graph(repo_root: &AbsoluteSystemPath, packages: &[&str]) -> PackageGraph {
        let mut pkgs = HashMap::new();
        for name in packages {
            let path = repo_root.join_components(&["packages", name, "package.json"]);
            let pkg = PackageJson {
                name: Some(Spanned::new(name.to_string())),
                ..Default::default()
            };
            pkgs.insert(path, pkg);
        }
        PackageGraph::builder(repo_root, PackageJson::default())
            .with_package_discovery(MockDiscovery)
            .with_package_jsons(Some(pkgs))
            .build()
            .await
            .unwrap()
    }

    fn make_engine(
        tasks: &[(TaskId<'static>, TaskDefinition)],
    ) -> Engine<crate::Built, TaskDefinition> {
        let mut engine: Engine<Building, TaskDefinition> = Engine::new();
        for (task_id, def) in tasks {
            engine.get_index(task_id);
            engine.add_definition(task_id.clone(), def.clone());
        }
        engine.seal()
    }

    fn changed(files: &[&str]) -> TaskInputChanges {
        TaskInputChanges::from_tracked(
            files
                .iter()
                .map(|f| AnchoredSystemPathBuf::from_raw(f).unwrap())
                .collect(),
        )
    }

    fn def_with_inputs(globs: &[&str], default: bool) -> TaskDefinition {
        TaskDefinition {
            inputs: TaskInputs {
                globs: globs.iter().map(|s| s.to_string()).collect(),
                default,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    // Single-file matching (default inputs, exclusions, explicit globs,
    // $TURBO_ROOT$ traversal) is thoroughly tested in
    // `turborepo_types::task_input_matching::tests`. The tests below only
    // cover behavior unique to `match_tasks_against_changed_files`:
    // multi-task iteration, the DEFAULT_TASK_INPUTS fallback, and the
    // cross-package $TURBO_ROOT$ scenario that motivated this module.

    #[tokio::test]
    async fn multiple_tasks_selective_matching() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        let pkg_graph = make_pkg_graph(root, &["lib-a"]).await;

        let a_build = TaskId::new("lib-a", "build");
        let a_test = TaskId::new("lib-a", "test");
        let a_typecheck = TaskId::new("lib-a", "typecheck");

        let engine = make_engine(&[
            (a_build.clone(), TaskDefinition::default()),
            (a_test.clone(), def_with_inputs(&["!**/*.md"], true)),
            (
                a_typecheck.clone(),
                def_with_inputs(&["!**/*.md", "!**/*.test.ts"], true),
            ),
        ]);

        // .md change: only build is affected
        let result = match_tasks_against_changed_files(
            &engine,
            &pkg_graph,
            &changed(&["packages/lib-a/README.md"]),
        )
        .unwrap();
        assert_eq!(result.len(), 1, "only build should match .md: {result:?}");
        assert!(result.contains_key(&a_build));

        // .test.ts change: build and test are affected, typecheck is not
        let result = match_tasks_against_changed_files(
            &engine,
            &pkg_graph,
            &changed(&["packages/lib-a/foo.test.ts"]),
        )
        .unwrap();
        assert_eq!(
            result.len(),
            2,
            "build+test should match .test.ts: {result:?}"
        );
        assert!(result.contains_key(&a_build));
        assert!(result.contains_key(&a_test));
        assert!(!result.contains_key(&a_typecheck));
    }

    #[tokio::test]
    async fn task_without_definition_uses_default_inputs() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        let pkg_graph = make_pkg_graph(root, &["lib-a"]).await;

        // Register task in the graph but do NOT add a definition.
        let mut engine: Engine<Building, TaskDefinition> = Engine::new();
        let a_build = TaskId::new("lib-a", "build");
        engine.get_index(&a_build);
        let engine = engine.seal();

        let result = match_tasks_against_changed_files(
            &engine,
            &pkg_graph,
            &changed(&["packages/lib-a/src/index.ts"]),
        )
        .unwrap();
        assert_eq!(
            result.len(),
            1,
            "task with no definition should use default inputs: {result:?}"
        );
    }

    /// The key scenario: a task in package B has $TURBO_ROOT$ inputs
    /// but package B itself has no source file changes. The function
    /// must still detect it because it iterates ALL engine tasks.
    #[tokio::test]
    async fn turbo_root_input_in_non_affected_package() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        let pkg_graph = make_pkg_graph(root, &["lib-a", "lib-b"]).await;

        let a_build = TaskId::new("lib-a", "build");
        let b_build = TaskId::new("lib-b", "build");

        let engine = make_engine(&[
            (a_build.clone(), TaskDefinition::default()),
            (
                b_build.clone(),
                def_with_inputs(&["../../config.txt"], true),
            ),
        ]);

        // Only a root-level file changed. lib-a has default inputs so its
        // source dir didn't change. lib-b's $TURBO_ROOT$ input DID change.
        let result =
            match_tasks_against_changed_files(&engine, &pkg_graph, &changed(&["config.txt"]))
                .unwrap();
        assert!(
            result.contains_key(&b_build),
            "lib-b#build should match via $TURBO_ROOT$ input: {result:?}"
        );
        // lib-a's default inputs only match files within packages/lib-a/
        assert!(
            !result.contains_key(&a_build),
            "lib-a#build should not match a root file with default inputs: {result:?}"
        );
    }

    /// Regression test for https://github.com/vercel/turborepo/issues/12338
    ///
    /// Two tasks both use $TURBO_DEFAULT$ but reference different $TURBO_ROOT$
    /// files. Changing only one root file should only affect the task that
    /// declared it, not the other.
    #[tokio::test]
    async fn turbo_root_inputs_are_isolated_between_tasks() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        let pkg_graph = make_pkg_graph(root, &["lib-a"]).await;

        let a_build = TaskId::new("lib-a", "build");
        let a_test = TaskId::new("lib-a", "test");

        let engine = make_engine(&[
            (
                a_build.clone(),
                def_with_inputs(&["../../build-config.txt"], true),
            ),
            (
                a_test.clone(),
                def_with_inputs(&["../../test-config.txt"], true),
            ),
        ]);

        // Only build-config.txt changes at the root.
        let result =
            match_tasks_against_changed_files(&engine, &pkg_graph, &changed(&["build-config.txt"]))
                .unwrap();
        assert!(
            result.contains_key(&a_build),
            "lib-a#build should match its declared $TURBO_ROOT$ input: {result:?}"
        );
        assert!(
            !result.contains_key(&a_test),
            "lib-a#test should NOT match a root file it didn't declare: {result:?}"
        );
    }

    #[tokio::test]
    async fn unknown_task_package_is_an_error() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        let pkg_graph = make_pkg_graph(root, &[]).await;
        let unknown = TaskId::new("missing", "build");
        let engine = make_engine(&[(unknown, TaskDefinition::default())]);

        assert!(matches!(
            match_tasks_against_changed_files(&engine, &pkg_graph, &changed(&["file.txt"])),
            Err(AffectednessError::UnknownTaskPackage(package))
                if package == PackageName::from("missing")
        ));
    }
}
