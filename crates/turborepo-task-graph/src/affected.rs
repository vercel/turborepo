//! Shared task-level affected detection for both `turbo run --affected`
//! and `turbo query { affectedTasks }`.
//!
//! Iterates **all** engine tasks and checks each task's `inputs` globs
//! against a set of changed files. This is the canonical implementation
//! that both code paths must use to avoid divergence on which tasks are
//! considered (e.g. tasks with `$TURBO_ROOT$` inputs in non-affected
//! packages).

use std::collections::HashMap;

use turborepo_repository::package_graph::{PackageGraph, PackageName};
use turborepo_scm::input_matching::{
    CompiledEffectiveInputs, GlobCache, SymlinkIndex, unescape_literal_path,
};
use turborepo_task_id::TaskId;
use turborepo_types::{
    EffectiveTaskInputs, TaskDefinition, TaskInputChanges, TaskInputs, TaskOutputs,
};

use crate::{Built, TaskGraph};

const GLOB_META: [char; 13] = [
    '?', '*', '$', ':', '<', '>', '(', ')', '[', ']', '{', '}', ',',
];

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
    #[error("symlink alias expansion required a conservative all-task fallback")]
    ConservativeSymlinkFallback,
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
    engine: &TaskGraph<Built, TaskDefinition>,
    pkg_dep_graph: &PackageGraph,
    changed_files: &TaskInputChanges,
) -> Result<HashMap<TaskId<'static>, String>, AffectednessError> {
    let mut matched = HashMap::new();

    let changed_unix: Vec<_> = changed_files
        .files
        .iter()
        .map(|f| (f.to_unix().to_string(), changed_files.tracked.contains(f)))
        .collect();

    let mut compiled_inputs: Vec<CompiledEffectiveInputs> = Vec::new();
    let mut compiled_cache: HashMap<(String, EffectiveTaskInputs<'_>), usize> = HashMap::new();
    let mut glob_cache = GlobCache::default();
    let mut tasks: Vec<(TaskId<'static>, String, String, usize, bool)> = Vec::new();
    let mut scan_ignored_roots: Vec<String> = Vec::new();
    let mut scan_ignored_literals: Vec<String> = Vec::new();

    for task_id in engine.task_ids() {
        let pkg_name = PackageName::from(task_id.package());
        let pkg_dir = pkg_dep_graph
            .package_dir(&pkg_name)
            .ok_or_else(|| AffectednessError::UnknownTaskPackage(pkg_name.clone()))?;
        let pkg_str = pkg_dir.to_unix().to_string();
        let pkg_prefix_slash = if pkg_str.is_empty() {
            String::new()
        } else {
            format!("{pkg_str}/")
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
        let has_explicit_inputs = !inputs.declared.globs.is_empty()
            || !inputs.declared.derived_globs.is_empty()
            || !inputs.declared.jit_globs.is_empty();
        let has_patterns = has_explicit_inputs || !inputs.tracked_outputs.inclusions.is_empty();

        let cache_key = (pkg_str.clone(), inputs);
        let compiled_idx = if let Some(&idx) = compiled_cache.get(&cache_key) {
            idx
        } else {
            let compiled = CompiledEffectiveInputs::compile(
                inputs,
                pkg_dep_graph.repo_root(),
                pkg_dir,
                &mut glob_cache,
            )
            .map_err(|error| AffectednessError::InvalidGlob {
                task: task_id.clone(),
                glob: error.glob,
                error: error.error.to_string(),
            })?;
            let idx = compiled_inputs.len();
            compiled_inputs.push(compiled);
            compiled_cache.insert(cache_key, idx);
            idx
        };
        if has_explicit_inputs {
            let patterns = compiled_inputs[compiled_idx].explicit_probe_patterns();
            let literal_paths: Vec<String> = patterns
                .iter()
                .filter(|pattern| !pattern_has_glob_meta(pattern))
                .map(|pattern| unescape_literal_path(pattern))
                .collect();
            for literal in &literal_paths {
                scan_ignored_literals.push(literal.clone());
            }
            for pattern in patterns {
                if !pattern_has_glob_meta(pattern) {
                    continue;
                }
                let unescaped = unescape_literal_path(pattern);
                if literal_paths
                    .iter()
                    .any(|literal| unescaped == format!("{literal}/**"))
                {
                    continue;
                }
                if let Some(root) =
                    scan_root_for_pattern(pkg_dep_graph.repo_root().as_std_path(), pattern)
                {
                    scan_ignored_roots.push(root);
                }
            }
        }
        tasks.push((
            task_id.clone(),
            pkg_str,
            pkg_prefix_slash,
            compiled_idx,
            has_patterns,
        ));
    }

    let relevance_cache = std::cell::RefCell::new(HashMap::new());
    let is_relevant = |path: &str| -> bool {
        if let Some(&value) = relevance_cache.borrow().get(path) {
            return value;
        }
        let result = tasks.iter().any(
            |(_, pkg_str, pkg_prefix_slash, compiled_idx, has_patterns)| {
                *has_patterns && {
                    let compiled = &compiled_inputs[*compiled_idx];
                    compiled.matches_declared_explicit(path, pkg_str, pkg_prefix_slash)
                        || compiled.matches_explicit_descendants_of(path)
                        || compiled.matches_tracked_output(path)
                        || compiled.matches_tracked_output_descendants_of(path)
                }
            },
        );
        relevance_cache.borrow_mut().insert(path.to_owned(), result);
        result
    };

    let suffix_cache: std::cell::RefCell<HashMap<String, Vec<String>>> =
        std::cell::RefCell::new(HashMap::new());
    let link_suffixes = |path: &str| -> Vec<String> {
        if let Some(suffixes) = suffix_cache.borrow().get(path) {
            return suffixes.clone();
        }
        let mut suffixes = Vec::new();
        for (_, _, _, compiled_idx, has_patterns) in &tasks {
            if !*has_patterns {
                continue;
            }
            suffixes.extend(compiled_inputs[*compiled_idx].explicit_link_suffixes(path));
        }
        suffixes.sort();
        suffixes.dedup();
        suffix_cache
            .borrow_mut()
            .insert(path.to_owned(), suffixes.clone());
        suffixes
    };

    let (expanded_changed, symlinks) = if changed_unix.is_empty() {
        (Vec::new(), None)
    } else {
        scan_ignored_roots.sort();
        scan_ignored_roots.dedup();
        scan_ignored_literals.sort();
        scan_ignored_literals.dedup();
        let mut symlinks = SymlinkIndex::new(
            pkg_dep_graph.repo_root(),
            &scan_ignored_roots,
            &scan_ignored_literals,
        );
        symlinks.mark_relevant_links(&is_relevant, &link_suffixes);
        let mut expanded = Vec::with_capacity(changed_unix.len());
        for (file, tracked) in &changed_unix {
            let (aliases, overflow) = symlinks.expand(file, &is_relevant);
            if overflow {
                return Err(AffectednessError::ConservativeSymlinkFallback);
            }
            expanded.push((file.as_str(), *tracked, aliases));
        }
        (expanded, Some(symlinks))
    };

    for (task_id, pkg_str, pkg_prefix_slash, compiled_idx, _) in &tasks {
        let compiled = &compiled_inputs[*compiled_idx];
        for (file_unix, tracked_change, aliases) in &expanded_changed {
            let matches = compiled.matches(file_unix, pkg_str, pkg_prefix_slash, *tracked_change)
                || aliases.iter().any(|alias| {
                    let declared = if alias.ignored {
                        compiled.matches_declared_explicit(&alias.path, pkg_str, pkg_prefix_slash)
                    } else {
                        compiled.matches_declared(&alias.path, pkg_str, pkg_prefix_slash)
                    };
                    let descendants = alias.descendants
                        && if alias.ignored {
                            compiled.matches_explicit_descendants_of(&alias.path)
                        } else {
                            compiled.matches_descendants_of(&alias.path, pkg_str, pkg_prefix_slash)
                        };
                    declared
                        || (*tracked_change
                            && compiled.matches_tracked_output(&alias.path)
                            && symlinks
                                .as_ref()
                                .is_some_and(|index| index.alias_is_tracked(&alias.path)))
                        || (alias.descendants
                            && *tracked_change
                            && compiled.matches_tracked_output_descendants_of(&alias.path)
                            && symlinks
                                .as_ref()
                                .is_some_and(|index| index.alias_is_tracked(&alias.path)))
                        || descendants
                });
            if matches {
                matched.insert(task_id.clone(), (*file_unix).to_owned());
                break;
            }
        }
    }

    Ok(matched)
}

fn pattern_has_glob_meta(pattern: &str) -> bool {
    let mut chars = pattern.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            chars.next();
            continue;
        }
        if GLOB_META.contains(&ch) {
            return true;
        }
    }
    false
}

fn scan_root_for_pattern(root: &std::path::Path, pattern: &str) -> Option<String> {
    let pattern = unescape_literal_path(pattern);
    let cut = pattern.find(GLOB_META).unwrap_or(pattern.len());
    let prefix = &pattern[..cut];
    let ends_component = cut == pattern.len() || prefix.ends_with('/');
    let mut parts: Vec<&str> = prefix
        .split('/')
        .filter(|part| !part.is_empty() && *part != ".")
        .collect();
    if !ends_component {
        parts.pop();
    }
    if parts.contains(&"..") {
        return None;
    }
    let mut current = root.to_path_buf();
    for (index, part) in parts.iter().enumerate() {
        current.push(part);
        match std::fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Some(parts[..index].join("/"));
            }
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) | Err(_) => return None,
        }
    }
    Some(parts.join("/"))
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use turbopath::{AbsoluteSystemPath, AnchoredSystemPathBuf};
    use turborepo_repository::{
        package_graph::PackageGraph, package_json::PackageJson, package_manager::JsPackageManager,
        test_support::StaticPackageDiscovery,
    };
    use turborepo_spanned::Spanned;
    use turborepo_task_id::TaskId;
    use turborepo_types::{TaskDefinition, TaskInputs};

    use super::*;
    use crate::Building;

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
        turborepo_javascript::graph_builder(repo_root, PackageJson::default())
            .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
            .with_package_jsons(Some(pkgs))
            .build()
            .await
            .unwrap()
    }

    fn make_engine(
        tasks: &[(TaskId<'static>, TaskDefinition)],
    ) -> TaskGraph<crate::Built, TaskDefinition> {
        let mut engine: TaskGraph<Building, TaskDefinition> = TaskGraph::new();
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
                .map(|f| AnchoredSystemPathBuf::try_from(*f).unwrap())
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
    // `turborepo_scm::input_matching::tests`. The tests below only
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
        let mut engine: TaskGraph<Building, TaskDefinition> = TaskGraph::new();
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
    #[cfg(unix)]
    #[tokio::test]
    async fn symlink_target_changes_match_logical_inputs() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        std::fs::create_dir_all(root.join_components(&["packages", "lib-a"]).as_std_path())
            .unwrap();
        std::fs::create_dir_all(root.join_component("shared").as_std_path()).unwrap();
        std::fs::create_dir_all(root.join_component("other").as_std_path()).unwrap();
        std::fs::write(
            root.join_components(&["shared", "input.txt"]).as_std_path(),
            "input",
        )
        .unwrap();
        std::fs::write(
            root.join_components(&["other", "single.txt"]).as_std_path(),
            "single",
        )
        .unwrap();
        let package = root.join_components(&["packages", "lib-a"]);
        std::os::unix::fs::symlink(
            "../../shared",
            package.join_component("linked").as_std_path(),
        )
        .unwrap();
        std::os::unix::fs::symlink(
            "../../other/single.txt",
            package.join_component("single.txt").as_std_path(),
        )
        .unwrap();
        let pkg_graph = make_pkg_graph(root, &["lib-a"]).await;

        let linked = TaskId::new("lib-a", "linked");
        let single = TaskId::new("lib-a", "single");
        let excluded = TaskId::new("lib-a", "excluded");
        let default = TaskId::new("lib-a", "default");
        let engine = make_engine(&[
            (linked.clone(), def_with_inputs(&["linked"], false)),
            (single.clone(), def_with_inputs(&["single.txt"], false)),
            (
                excluded.clone(),
                def_with_inputs(&["linked", "!linked/input.txt"], false),
            ),
            (default.clone(), TaskDefinition::default()),
        ]);

        let result =
            match_tasks_against_changed_files(&engine, &pkg_graph, &changed(&["shared/input.txt"]))
                .unwrap();
        assert!(
            result.contains_key(&linked),
            "directory link target: {result:?}"
        );
        assert!(
            !result.contains_key(&single),
            "unrelated file link target: {result:?}"
        );
        assert!(
            !result.contains_key(&excluded),
            "excluded logical path: {result:?}"
        );
        assert!(
            result.contains_key(&default),
            "default inputs follow the package link: {result:?}"
        );

        let result =
            match_tasks_against_changed_files(&engine, &pkg_graph, &changed(&["other/single.txt"]))
                .unwrap();
        assert!(result.contains_key(&single), "file link target: {result:?}");
        assert!(
            result.contains_key(&default),
            "default file link: {result:?}"
        );
        assert!(
            !result.contains_key(&linked),
            "unrelated directory link target: {result:?}"
        );

        std::fs::remove_file(root.join_components(&["shared", "input.txt"]).as_std_path()).unwrap();
        let result =
            match_tasks_against_changed_files(&engine, &pkg_graph, &changed(&["shared/input.txt"]))
                .unwrap();
        assert!(
            result.contains_key(&linked),
            "deleted directory link target: {result:?}"
        );
        assert!(
            !result.contains_key(&excluded),
            "deleted excluded logical path: {result:?}"
        );

        std::fs::remove_file(root.join_components(&["other", "single.txt"]).as_std_path()).unwrap();
        let result =
            match_tasks_against_changed_files(&engine, &pkg_graph, &changed(&["other/single.txt"]))
                .unwrap();
        assert!(
            result.contains_key(&single),
            "deleted file link target: {result:?}"
        );
        assert!(
            result.contains_key(&default),
            "deleted default file link target: {result:?}"
        );
        assert!(
            !result.contains_key(&linked),
            "unrelated directory link target after deletion: {result:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cyclic_symlink_elsewhere_leaves_unrelated_tasks_unaffected() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        let fixture_dir = root.join_components(&["tests", "fixtures"]);
        std::fs::create_dir_all(fixture_dir.as_std_path()).unwrap();
        std::os::unix::fs::symlink("loop", fixture_dir.join_component("loop").as_std_path())
            .unwrap();
        let pkg_graph = make_pkg_graph(root, &["lib-a", "lib-b"]).await;

        let a_build = TaskId::new("lib-a", "build");
        let b_build = TaskId::new("lib-b", "build");
        let engine = make_engine(&[
            (a_build.clone(), def_with_inputs(&["src/**"], false)),
            (b_build.clone(), def_with_inputs(&["src/**"], false)),
        ]);

        let result = match_tasks_against_changed_files(
            &engine,
            &pkg_graph,
            &changed(&["packages/lib-b/src/index.ts"]),
        )
        .unwrap();
        assert!(
            !result.contains_key(&a_build),
            "cyclic link must not force unrelated task: {result:?}"
        );
        assert!(
            result.contains_key(&b_build),
            "changed package task still matches: {result:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn output_aliases_require_a_tracked_link() {
        use std::process::Command;

        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        std::fs::create_dir_all(
            root.join_components(&["packages", "b", "shared"])
                .as_std_path(),
        )
        .unwrap();
        std::fs::write(
            root.join_components(&["packages", "b", "shared", "file.txt"])
                .as_std_path(),
            "target",
        )
        .unwrap();
        let untracked_pkg = root.join_components(&["packages", "a"]);
        let tracked_pkg = root.join_components(&["packages", "c"]);
        std::fs::create_dir_all(untracked_pkg.as_std_path()).unwrap();
        std::fs::create_dir_all(tracked_pkg.as_std_path()).unwrap();
        std::os::unix::fs::symlink(
            "../b/shared",
            untracked_pkg.join_component("dist").as_std_path(),
        )
        .unwrap();
        std::os::unix::fs::symlink(
            "../b/shared",
            tracked_pkg.join_component("dist").as_std_path(),
        )
        .unwrap();

        let pkg_graph = make_pkg_graph(root, &["a", "b", "c"]).await;
        let git = |args: &[&str]| {
            let output = Command::new("git")
                .args(args)
                .current_dir(tmp.path())
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "git {args:?} failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        git(&["init", "--quiet"]);
        git(&["config", "user.email", "test@example.com"]);
        git(&["config", "user.name", "Test"]);
        git(&["add", "packages/b/shared/file.txt", "packages/c/dist"]);
        git(&[
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-m",
            "fixture",
            "--quiet",
        ]);

        let untracked = TaskId::new("a", "build");
        let tracked = TaskId::new("c", "build");
        let def = TaskDefinition {
            inputs: TaskInputs {
                globs: vec!["src/**".to_string()],
                ..Default::default()
            },
            outputs: TaskOutputs {
                inclusions: vec!["dist/**".to_string()],
                ..Default::default()
            },
            ..Default::default()
        };
        let engine = make_engine(&[(untracked.clone(), def.clone()), (tracked.clone(), def)]);

        let result = match_tasks_against_changed_files(
            &engine,
            &pkg_graph,
            &changed(&["packages/b/shared/file.txt"]),
        )
        .unwrap();
        assert!(
            !result.contains_key(&untracked),
            "untracked output link must not match: {result:?}"
        );
        assert!(
            result.contains_key(&tracked),
            "tracked output link must still match: {result:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn visible_outer_alias_reaches_two_ignored_layers_for_default_inputs() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        for dir in [
            vec!["packages", "app", "node_modules", "@repo"],
            vec!["packages", "ui", "node_modules"],
            vec!["packages", "core"],
        ] {
            std::fs::create_dir_all(root.join_components(&dir).as_std_path()).unwrap();
        }
        std::fs::write(
            root.join_components(&["packages", "core", "index.ts"])
                .as_std_path(),
            "export {}",
        )
        .unwrap();
        std::os::unix::fs::symlink(
            "node_modules",
            root.join_components(&["packages", "app", "vendor"])
                .as_std_path(),
        )
        .unwrap();
        std::os::unix::fs::symlink(
            "../../../ui/node_modules/core-link",
            root.join_components(&["packages", "app", "node_modules", "@repo", "core-link"])
                .as_std_path(),
        )
        .unwrap();
        std::os::unix::fs::symlink(
            "../../core",
            root.join_components(&["packages", "ui", "node_modules", "core-link"])
                .as_std_path(),
        )
        .unwrap();
        let pkg_graph = make_pkg_graph(root, &["app", "ui", "core"]).await;
        let task = TaskId::new("app", "build");
        let engine = make_engine(&[(task.clone(), TaskDefinition::default())]);
        let result = match_tasks_against_changed_files(
            &engine,
            &pkg_graph,
            &changed(&["packages/core/index.ts"]),
        )
        .unwrap();
        assert!(
            result.contains_key(&task),
            "visible outer alias must traverse two ignored layers: {result:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn visible_outer_alias_reaches_ignored_intermediate_for_default_inputs() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        for dir in [
            vec!["packages", "app"],
            vec!["packages", "ui", "node_modules", "@repo"],
            vec!["packages", "core"],
        ] {
            std::fs::create_dir_all(root.join_components(&dir).as_std_path()).unwrap();
        }
        std::fs::write(
            root.join_components(&["packages", "core", "index.ts"])
                .as_std_path(),
            "export {}",
        )
        .unwrap();
        std::os::unix::fs::symlink(
            "../ui/node_modules",
            root.join_components(&["packages", "app", "vendor"])
                .as_std_path(),
        )
        .unwrap();
        std::os::unix::fs::symlink(
            "../../../core",
            root.join_components(&["packages", "ui", "node_modules", "@repo", "core"])
                .as_std_path(),
        )
        .unwrap();
        let pkg_graph = make_pkg_graph(root, &["app", "ui", "core"]).await;
        let task = TaskId::new("app", "build");
        let engine = make_engine(&[(task.clone(), TaskDefinition::default())]);
        let result = match_tasks_against_changed_files(
            &engine,
            &pkg_graph,
            &changed(&["packages/core/index.ts"]),
        )
        .unwrap();
        assert!(
            result.contains_key(&task),
            "visible outer alias must expose default input: {result:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shallow_explicit_input_does_not_expand_deep_ignored_layers() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        let mut names = vec!["core".to_string()];
        for layer in 1..=7 {
            for index in 0..6 {
                names.push(format!("l{layer}-{index}"));
            }
        }
        let pkg_graph =
            make_pkg_graph(root, &names.iter().map(String::as_str).collect::<Vec<_>>()).await;
        std::fs::create_dir_all(root.join_components(&["packages", "core"]).as_std_path()).unwrap();
        std::fs::write(
            root.join_components(&["packages", "core", "index.ts"])
                .as_std_path(),
            "export {}",
        )
        .unwrap();
        for layer in 1..=7 {
            for index in 0..6 {
                let name = format!("l{layer}-{index}");
                let node_modules =
                    root.join_components(&["packages", &name, "node_modules", "@repo"]);
                std::fs::create_dir_all(node_modules.as_std_path()).unwrap();
                for dep in 0..6 {
                    let target = if layer == 1 {
                        "core".to_string()
                    } else {
                        format!("l{}-{dep}", layer - 1)
                    };
                    let link_name = if layer == 1 {
                        dep.to_string()
                    } else {
                        format!("l{}-{dep}", layer - 1)
                    };
                    let target_path = format!("../../../{target}");
                    std::os::unix::fs::symlink(
                        target_path,
                        node_modules.join_component(&link_name).as_std_path(),
                    )
                    .unwrap();
                }
            }
        }
        let tasks: Vec<(TaskId<'static>, TaskDefinition)> = names
            .iter()
            .map(|name| {
                let id: TaskId<'static> =
                    TaskId::new(Box::leak(name.clone().into_boxed_str()), "build");
                let def = if name == "l7-0" {
                    def_with_inputs(&["node_modules/@repo/l6-0/index.ts"], false)
                } else {
                    TaskDefinition::default()
                };
                (id, def)
            })
            .collect();
        let engine = make_engine(&tasks);
        let result = match_tasks_against_changed_files(
            &engine,
            &pkg_graph,
            &changed(&["packages/core/index.ts"]),
        )
        .unwrap();
        assert!(result.contains_key(&TaskId::new("core", "build")));
        assert!(!result.contains_key(&TaskId::new("l7-0", "build")));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn default_only_tasks_do_not_expand_ignored_workspace_graphs() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        let mut names = vec!["core".to_string()];
        for layer in 1..=4 {
            for index in 0..6 {
                names.push(format!("l{layer}-{index}"));
            }
        }
        let pkg_graph =
            make_pkg_graph(root, &names.iter().map(String::as_str).collect::<Vec<_>>()).await;
        std::fs::create_dir_all(root.join_components(&["packages", "core"]).as_std_path()).unwrap();
        std::fs::write(
            root.join_components(&["packages", "core", "index.ts"])
                .as_std_path(),
            "export {}",
        )
        .unwrap();
        for layer in 1..=4 {
            for index in 0..6 {
                let name = format!("l{layer}-{index}");
                let node_modules =
                    root.join_components(&["packages", &name, "node_modules", "@repo"]);
                std::fs::create_dir_all(node_modules.as_std_path()).unwrap();
                let dependencies: Vec<String> = if layer == 1 {
                    vec!["core".to_string()]
                } else {
                    (0..6).map(|dep| format!("l{}-{dep}", layer - 1)).collect()
                };
                for dep in dependencies {
                    let target = format!("../../../{}", dep);
                    std::os::unix::fs::symlink(
                        target,
                        node_modules.join_component(&dep).as_std_path(),
                    )
                    .unwrap();
                }
            }
        }
        let tasks: Vec<(TaskId<'static>, TaskDefinition)> = names
            .iter()
            .map(|name| {
                let id: TaskId<'static> =
                    TaskId::new(Box::leak(name.clone().into_boxed_str()), "build");
                (id, TaskDefinition::default())
            })
            .collect();
        let engine = make_engine(&tasks);
        let result = match_tasks_against_changed_files(
            &engine,
            &pkg_graph,
            &changed(&["packages/core/index.ts"]),
        )
        .unwrap();
        assert!(result.contains_key(&TaskId::new("core", "build")));
        assert!(!result.contains_key(&TaskId::new("l4-0", "build")));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn excessive_symlink_aliases_request_conservative_fallback() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        let shared = root.join_component("shared");
        std::fs::create_dir_all(shared.as_std_path()).unwrap();
        std::fs::write(shared.join_component("file.txt").as_std_path(), "target").unwrap();
        let links = root.join_component("links");
        std::fs::create_dir_all(links.as_std_path()).unwrap();
        for index in 0..8300 {
            std::os::unix::fs::symlink(
                "../shared",
                links.join_component(&format!("link-{index}")).as_std_path(),
            )
            .unwrap();
        }
        let pkg_graph = make_pkg_graph(root, &["lib-a"]).await;
        let task = TaskId::new("lib-a", "build");
        let engine = make_engine(&[(task, def_with_inputs(&["../../shared"], false))]);

        let result =
            match_tasks_against_changed_files(&engine, &pkg_graph, &changed(&["shared/file.txt"]));
        assert!(matches!(
            result,
            Err(AffectednessError::ConservativeSymlinkFallback)
        ));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn broken_link_elsewhere_leaves_unrelated_tasks_unaffected() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        std::fs::create_dir_all(root.join_components(&["packages", "lib-a"]).as_std_path())
            .unwrap();
        std::fs::create_dir_all(root.join_components(&["packages", "lib-b"]).as_std_path())
            .unwrap();
        std::fs::create_dir_all(root.join_components(&["tests", "fixtures"]).as_std_path())
            .unwrap();
        std::fs::write(root.join_component("README.md").as_std_path(), "readme").unwrap();
        std::os::unix::fs::symlink(
            "../../README.md/child",
            root.join_components(&["tests", "fixtures", "broken"])
                .as_std_path(),
        )
        .unwrap();
        let pkg_graph = make_pkg_graph(root, &["lib-a", "lib-b"]).await;

        let a_build = TaskId::new("lib-a", "build");
        let b_build = TaskId::new("lib-b", "build");
        let engine = make_engine(&[
            (a_build.clone(), def_with_inputs(&["src/**"], false)),
            (b_build.clone(), TaskDefinition::default()),
        ]);

        let result = match_tasks_against_changed_files(
            &engine,
            &pkg_graph,
            &changed(&["packages/lib-b/src/index.ts"]),
        )
        .unwrap();
        assert!(result.contains_key(&b_build), "{result:?}");
        assert!(
            !result.contains_key(&a_build),
            "a definitively broken link must not select every task: {result:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn symlink_target_below_regular_file_still_matches_consumer() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        std::fs::create_dir_all(root.join_components(&["packages", "lib-a"]).as_std_path())
            .unwrap();
        // The target's parent directory was replaced by a regular file.
        std::fs::write(root.join_component("shared").as_std_path(), "regular file").unwrap();
        std::os::unix::fs::symlink(
            "../../shared/input.txt",
            root.join_components(&["packages", "lib-a", "linked"])
                .as_std_path(),
        )
        .unwrap();
        let pkg_graph = make_pkg_graph(root, &["lib-a"]).await;

        let task = TaskId::new("lib-a", "build");
        let engine = make_engine(&[(task.clone(), def_with_inputs(&["linked"], false))]);
        let result =
            match_tasks_against_changed_files(&engine, &pkg_graph, &changed(&["shared/input.txt"]))
                .unwrap();
        assert!(
            result.contains_key(&task),
            "a broken target below a regular file must still match its consumer: {result:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn deleted_intermediary_symlink_still_matches_consumer() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        std::fs::create_dir_all(root.join_components(&["packages", "lib-a"]).as_std_path())
            .unwrap();
        std::fs::create_dir_all(root.join_components(&["real"]).as_std_path()).unwrap();
        std::fs::write(
            root.join_components(&["real", "file.txt"]).as_std_path(),
            "physical input",
        )
        .unwrap();
        std::fs::create_dir_all(root.join_component("shared").as_std_path()).unwrap();
        std::os::unix::fs::symlink(
            "../real",
            root.join_components(&["shared", "mid"]).as_std_path(),
        )
        .unwrap();
        std::os::unix::fs::symlink(
            "../../shared/mid/file.txt",
            root.join_components(&["packages", "lib-a", "linked"])
                .as_std_path(),
        )
        .unwrap();
        // Replacing `shared` with a regular file deletes the intermediary
        // symlink `shared/mid` without touching the physical input.
        std::fs::remove_file(root.join_components(&["shared", "mid"]).as_std_path()).unwrap();
        std::fs::remove_dir(root.join_component("shared").as_std_path()).unwrap();
        std::fs::write(root.join_component("shared").as_std_path(), "regular file").unwrap();

        let pkg_graph = make_pkg_graph(root, &["lib-a"]).await;
        let task = TaskId::new("lib-a", "build");
        let engine = make_engine(&[(task.clone(), def_with_inputs(&["linked"], false))]);
        for changed_path in ["shared", "shared/mid"] {
            let result =
                match_tasks_against_changed_files(&engine, &pkg_graph, &changed(&[changed_path]))
                    .unwrap();
            assert!(
                result.contains_key(&task),
                "changing {changed_path:?} must still select the consumer: {result:?}"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn deleted_directory_symlink_parent_still_matches_consumer() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        std::fs::create_dir_all(root.join_components(&["packages", "lib-a"]).as_std_path())
            .unwrap();
        std::fs::create_dir_all(root.join_components(&["real"]).as_std_path()).unwrap();
        std::fs::write(
            root.join_components(&["real", "file.txt"]).as_std_path(),
            "physical input",
        )
        .unwrap();
        std::fs::create_dir_all(root.join_component("shared").as_std_path()).unwrap();
        std::os::unix::fs::symlink(
            "../real",
            root.join_components(&["shared", "mid"]).as_std_path(),
        )
        .unwrap();
        std::os::unix::fs::symlink(
            "../../shared/mid",
            root.join_components(&["packages", "lib-a", "linked"])
                .as_std_path(),
        )
        .unwrap();
        std::fs::remove_file(root.join_components(&["shared", "mid"]).as_std_path()).unwrap();
        std::fs::remove_dir(root.join_component("shared").as_std_path()).unwrap();
        std::fs::write(root.join_component("shared").as_std_path(), "regular file").unwrap();

        let pkg_graph = make_pkg_graph(root, &["lib-a"]).await;
        let task = TaskId::new("lib-a", "build");
        let engine = make_engine(&[(task.clone(), def_with_inputs(&["linked/file.txt"], false))]);
        for changed_path in ["shared", "shared/mid"] {
            let result =
                match_tasks_against_changed_files(&engine, &pkg_graph, &changed(&[changed_path]))
                    .unwrap();
            assert!(
                result.contains_key(&task),
                "changing {changed_path:?} must still select the consumer: {result:?}"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn retargeted_intermediary_symlink_still_matches_consumer() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        std::fs::create_dir_all(root.join_components(&["packages", "app"]).as_std_path()).unwrap();
        for target in ["old", "new"] {
            let dir = root.join_component(target);
            std::fs::create_dir_all(dir.as_std_path()).unwrap();
            std::fs::write(
                dir.join_component("file.txt").as_std_path(),
                format!("{target} input"),
            )
            .unwrap();
        }
        std::fs::create_dir_all(root.join_component("shared").as_std_path()).unwrap();
        let mid = root.join_components(&["shared", "mid"]);
        std::os::unix::fs::symlink("../old", mid.as_std_path()).unwrap();
        std::os::unix::fs::symlink(
            "../../shared/mid/file.txt",
            root.join_components(&["packages", "app", "linked"])
                .as_std_path(),
        )
        .unwrap();
        // Retarget the intermediary link without touching the physical files.
        std::fs::remove_file(mid.as_std_path()).unwrap();
        std::os::unix::fs::symlink("../new", mid.as_std_path()).unwrap();

        let pkg_graph = make_pkg_graph(root, &["app"]).await;
        let task = TaskId::new("app", "build");
        let engine = make_engine(&[(task.clone(), def_with_inputs(&["linked"], false))]);
        let result =
            match_tasks_against_changed_files(&engine, &pkg_graph, &changed(&["shared/mid"]))
                .unwrap();
        assert!(
            result.contains_key(&task),
            "retargeting an intermediary must still select the consumer: {result:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn deleted_intermediary_symlink_matches_directory_link_glob_input() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        std::fs::create_dir_all(root.join_components(&["packages", "app"]).as_std_path()).unwrap();
        std::fs::create_dir_all(root.join_components(&["real", "lib"]).as_std_path()).unwrap();
        std::fs::write(
            root.join_components(&["real", "lib", "index.ts"])
                .as_std_path(),
            "input",
        )
        .unwrap();
        std::fs::create_dir_all(root.join_component("shared").as_std_path()).unwrap();
        let mid = root.join_components(&["shared", "mid"]);
        std::os::unix::fs::symlink("../real", mid.as_std_path()).unwrap();
        std::os::unix::fs::symlink(
            "../../shared/mid/lib",
            root.join_components(&["packages", "app", "vendor-a"])
                .as_std_path(),
        )
        .unwrap();
        std::fs::remove_file(mid.as_std_path()).unwrap();

        let pkg_graph = make_pkg_graph(root, &["app"]).await;
        let task = TaskId::new("app", "build");
        let engine = make_engine(&[(task.clone(), def_with_inputs(&["vendor*/**/*.ts"], false))]);
        let result =
            match_tasks_against_changed_files(&engine, &pkg_graph, &changed(&["shared/mid"]))
                .unwrap();
        assert!(
            result.contains_key(&task),
            "deleting an intermediary below a directory link must select its consumer: {result:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn retargeted_intermediary_propagates_through_enclosing_directory_link() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        std::fs::create_dir_all(root.join_components(&["packages", "app"]).as_std_path()).unwrap();
        for target in ["old", "new"] {
            let dir = root.join_component(target);
            std::fs::create_dir_all(dir.as_std_path()).unwrap();
            std::fs::write(
                dir.join_component("index.ts").as_std_path(),
                format!("{target} input"),
            )
            .unwrap();
        }
        std::fs::create_dir_all(root.join_component("shared").as_std_path()).unwrap();
        let mid = root.join_components(&["shared", "mid"]);
        std::os::unix::fs::symlink("../old", mid.as_std_path()).unwrap();
        std::os::unix::fs::symlink(
            "../../shared/mid",
            root.join_components(&["packages", "app", "vendor"])
                .as_std_path(),
        )
        .unwrap();
        std::os::unix::fs::symlink("packages", root.join_component("rootlink").as_std_path())
            .unwrap();
        std::fs::remove_file(mid.as_std_path()).unwrap();
        std::os::unix::fs::symlink("../new", mid.as_std_path()).unwrap();

        let pkg_graph = make_pkg_graph(root, &["app"]).await;
        let task = TaskId::new("app", "build");
        let engine = make_engine(&[(
            task.clone(),
            def_with_inputs(&["../../rootlink/app/vendor/**/*.ts"], false),
        )]);
        let result =
            match_tasks_against_changed_files(&engine, &pkg_graph, &changed(&["shared/mid"]))
                .unwrap();
        assert!(
            result.contains_key(&task),
            "intermediary aliases must propagate through enclosing links: {result:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn tracked_output_descendant_symlink_matches_after_retarget() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        std::fs::create_dir_all(root.join_components(&["packages", "app"]).as_std_path()).unwrap();
        for target in ["old", "new"] {
            let dir = root.join_component(target);
            std::fs::create_dir_all(dir.as_std_path()).unwrap();
            std::fs::write(
                dir.join_component("bundle.js").as_std_path(),
                format!("{target} output"),
            )
            .unwrap();
        }
        std::fs::create_dir_all(root.join_component("shared").as_std_path()).unwrap();
        let mid = root.join_components(&["shared", "mid"]);
        std::os::unix::fs::symlink("../old", mid.as_std_path()).unwrap();
        std::os::unix::fs::symlink(
            "../../shared/mid",
            root.join_components(&["packages", "app", "dist"])
                .as_std_path(),
        )
        .unwrap();
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git")
                .arg("-C")
                .arg(tmp.path())
                .args([
                    "-c",
                    "user.email=task-graph-test@example.com",
                    "-c",
                    "user.name=Task Graph Test",
                    "-c",
                    "commit.gpgsign=false",
                ])
                .args(args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        git(&["init", "--quiet"]);
        git(&["add", "-A"]);
        git(&["commit", "--quiet", "-m", "initial"]);
        std::fs::remove_file(mid.as_std_path()).unwrap();
        std::os::unix::fs::symlink("../new", mid.as_std_path()).unwrap();

        let pkg_graph = make_pkg_graph(root, &["app"]).await;
        let task = TaskId::new("app", "build");
        let mut def = def_with_inputs(&["src/**"], false);
        def.outputs = TaskOutputs {
            inclusions: vec!["dist/**/*.js".to_string()],
            exclusions: Vec::new(),
        };
        let engine = make_engine(&[(task.clone(), def)]);
        let result =
            match_tasks_against_changed_files(&engine, &pkg_graph, &changed(&["shared/mid"]))
                .unwrap();
        assert!(
            result.contains_key(&task),
            "tracked output descendants must match after retargeting: {result:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn replaced_intermediary_directory_with_file_matches_consumer() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        std::fs::create_dir_all(root.join_components(&["packages", "app"]).as_std_path()).unwrap();
        std::fs::create_dir_all(root.join_component("real").as_std_path()).unwrap();
        std::fs::write(
            root.join_components(&["real", "index.ts"]).as_std_path(),
            "physical input",
        )
        .unwrap();
        std::fs::create_dir_all(root.join_component("shared").as_std_path()).unwrap();
        let mid = root.join_components(&["shared", "mid"]);
        std::os::unix::fs::symlink("../real", mid.as_std_path()).unwrap();
        std::os::unix::fs::symlink(
            "../../shared/mid",
            root.join_components(&["packages", "app", "vendor"])
                .as_std_path(),
        )
        .unwrap();
        // Replace the intermediary directory symlink with a regular file.
        std::fs::remove_file(mid.as_std_path()).unwrap();
        std::fs::write(mid.as_std_path(), "regular file").unwrap();

        let pkg_graph = make_pkg_graph(root, &["app"]).await;
        let task = TaskId::new("app", "build");
        let engine = make_engine(&[(task.clone(), def_with_inputs(&["vendor/**/*.ts"], false))]);
        let result =
            match_tasks_against_changed_files(&engine, &pkg_graph, &changed(&["shared/mid"]))
                .unwrap();
        assert!(
            result.contains_key(&task),
            "replacing an intermediary directory symlink must select its consumer: {result:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn explicit_node_modules_symlink_matches_target_change() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        std::fs::create_dir_all(
            root.join_components(&["packages", "app", "node_modules", "data"])
                .as_std_path(),
        )
        .unwrap();
        std::fs::create_dir_all(root.join_component("shared").as_std_path()).unwrap();
        std::fs::write(
            root.join_components(&["shared", "schema.json"])
                .as_std_path(),
            "{}",
        )
        .unwrap();
        std::os::unix::fs::symlink(
            "../../../../shared/schema.json",
            root.join_components(&["packages", "app", "node_modules", "data", "schema.json"])
                .as_std_path(),
        )
        .unwrap();
        let pkg_graph = make_pkg_graph(root, &["app"]).await;
        let task = TaskId::new("app", "build");
        let engine = make_engine(&[(
            task.clone(),
            def_with_inputs(&["node_modules/data/schema.json"], false),
        )]);
        let result = match_tasks_against_changed_files(
            &engine,
            &pkg_graph,
            &changed(&["shared/schema.json"]),
        )
        .unwrap();
        assert!(
            result.contains_key(&task),
            "explicit node_modules link must match its target: {result:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn explicit_input_through_three_ignored_links() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        for pkg in ["app", "ui", "lib", "core"] {
            std::fs::create_dir_all(root.join_components(&["packages", pkg]).as_std_path())
                .unwrap();
        }
        std::fs::write(
            root.join_components(&["packages", "core", "index.ts"])
                .as_std_path(),
            "export {}",
        )
        .unwrap();
        std::fs::create_dir_all(
            root.join_components(&["packages", "app", "node_modules"])
                .as_std_path(),
        )
        .unwrap();
        std::os::unix::fs::symlink(
            "../../ui",
            root.join_components(&["packages", "app", "node_modules", "ui"])
                .as_std_path(),
        )
        .unwrap();
        std::fs::create_dir_all(
            root.join_components(&["packages", "ui", "node_modules"])
                .as_std_path(),
        )
        .unwrap();
        std::os::unix::fs::symlink(
            "../../lib",
            root.join_components(&["packages", "ui", "node_modules", "lib"])
                .as_std_path(),
        )
        .unwrap();
        std::fs::create_dir_all(
            root.join_components(&["packages", "lib", "node_modules"])
                .as_std_path(),
        )
        .unwrap();
        std::os::unix::fs::symlink(
            "../../core",
            root.join_components(&["packages", "lib", "node_modules", "core"])
                .as_std_path(),
        )
        .unwrap();
        let pkg_graph = make_pkg_graph(root, &["app", "ui", "lib", "core"]).await;
        let task = TaskId::new("app", "build");
        let engine = make_engine(&[(
            task.clone(),
            def_with_inputs(
                &["node_modules/ui/node_modules/lib/node_modules/core/index.ts"],
                false,
            ),
        )]);
        let result = match_tasks_against_changed_files(
            &engine,
            &pkg_graph,
            &changed(&["packages/core/index.ts"]),
        )
        .unwrap();
        assert!(
            result.contains_key(&task),
            "explicit multi-hop ignored input must select app: {result:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn default_inputs_ignore_symlink_under_node_modules() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        std::fs::create_dir_all(
            root.join_components(&["packages", "app", "node_modules", "data"])
                .as_std_path(),
        )
        .unwrap();
        std::fs::create_dir_all(root.join_component("shared").as_std_path()).unwrap();
        std::fs::write(
            root.join_components(&["shared", "schema.json"])
                .as_std_path(),
            "{}",
        )
        .unwrap();
        std::os::unix::fs::symlink(
            "../../../../shared/schema.json",
            root.join_components(&["packages", "app", "node_modules", "data", "schema.json"])
                .as_std_path(),
        )
        .unwrap();
        let pkg_graph = make_pkg_graph(root, &["app"]).await;
        let task = TaskId::new("app", "build");
        let engine = make_engine(&[(task.clone(), TaskDefinition::default())]);
        let result = match_tasks_against_changed_files(
            &engine,
            &pkg_graph,
            &changed(&["shared/schema.json"]),
        )
        .unwrap();
        assert!(
            !result.contains_key(&task),
            "default inputs must not follow ignored node_modules links: {result:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn enclosing_visible_alias_keeps_nested_node_modules_ignored() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        for dir in [
            vec!["packages", "app"],
            vec!["packages", "ui", "node_modules", "@repo"],
            vec!["packages", "core"],
        ] {
            std::fs::create_dir_all(root.join_components(&dir).as_std_path()).unwrap();
        }
        std::fs::write(
            root.join_components(&["packages", "core", "index.ts"])
                .as_std_path(),
            "export {}",
        )
        .unwrap();
        std::os::unix::fs::symlink(
            "../ui",
            root.join_components(&["packages", "app", "shared"])
                .as_std_path(),
        )
        .unwrap();
        std::os::unix::fs::symlink(
            "../../../core",
            root.join_components(&["packages", "ui", "node_modules", "@repo", "core"])
                .as_std_path(),
        )
        .unwrap();
        let pkg_graph = make_pkg_graph(root, &["app", "ui", "core"]).await;
        let task = TaskId::new("app", "build");
        let engine = make_engine(&[(task.clone(), TaskDefinition::default())]);
        let result = match_tasks_against_changed_files(
            &engine,
            &pkg_graph,
            &changed(&["packages/core/index.ts"]),
        )
        .unwrap();
        assert!(
            !result.contains_key(&task),
            "nested node_modules link stay ignored through enclosing alias: {result:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn excluded_file_alias_does_not_select_task() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        std::fs::create_dir_all(root.join_components(&["packages", "app"]).as_std_path()).unwrap();
        std::fs::create_dir_all(root.join_component("shared").as_std_path()).unwrap();
        std::fs::write(
            root.join_components(&["shared", "config.json"])
                .as_std_path(),
            "{}",
        )
        .unwrap();
        std::os::unix::fs::symlink(
            "../../shared/config.json",
            root.join_components(&["packages", "app", "config.json"])
                .as_std_path(),
        )
        .unwrap();
        let pkg_graph = make_pkg_graph(root, &["app"]).await;
        let task = TaskId::new("app", "build");
        let engine = make_engine(&[(task.clone(), def_with_inputs(&["**", "!config.json"], true))]);
        let result = match_tasks_against_changed_files(
            &engine,
            &pkg_graph,
            &changed(&["shared/config.json"]),
        )
        .unwrap();
        assert!(
            !result.contains_key(&task),
            "an excluded alias must not select the task: {result:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn tracked_output_link_unfollowable_retarget_keeps_identity() {
        let outside = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(outside.path()).unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        std::fs::create_dir_all(root.join_components(&["packages", "app"]).as_std_path()).unwrap();
        std::fs::create_dir_all(root.join_components(&["old"]).as_std_path()).unwrap();
        std::fs::write(
            root.join_components(&["old", "bundle.js"]).as_std_path(),
            "old",
        )
        .unwrap();
        std::fs::create_dir_all(root.join_component("shared").as_std_path()).unwrap();
        let mid = root.join_components(&["shared", "mid"]);
        std::os::unix::fs::symlink("../old", mid.as_std_path()).unwrap();
        std::os::unix::fs::symlink(
            "../../shared/mid",
            root.join_components(&["packages", "app", "dist"])
                .as_std_path(),
        )
        .unwrap();
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git")
                .arg("-C")
                .arg(tmp.path())
                .args([
                    "-c",
                    "user.email=task-graph-test@example.com",
                    "-c",
                    "user.name=Task Graph Test",
                    "-c",
                    "commit.gpgsign=false",
                ])
                .args(args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        git(&["init", "--quiet"]);
        git(&["add", "-A"]);
        git(&["commit", "--quiet", "-m", "initial"]);
        std::fs::remove_file(mid.as_std_path()).unwrap();
        std::os::unix::fs::symlink(outside.path(), mid.as_std_path()).unwrap();

        let pkg_graph = make_pkg_graph(root, &["app"]).await;
        let task = TaskId::new("app", "build");
        let mut def = def_with_inputs(&["src/**"], false);
        def.outputs = TaskOutputs {
            inclusions: vec!["dist/**/*.js".to_string()],
            exclusions: Vec::new(),
        };
        let engine = make_engine(&[(task.clone(), def)]);
        let result =
            match_tasks_against_changed_files(&engine, &pkg_graph, &changed(&["shared/mid"]))
                .unwrap();
        assert!(
            result.contains_key(&task),
            "an unfollowable tracked output link must keep its identity: {result:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn intermediary_retargeted_outside_repo_keeps_consumers() {
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("index.ts"), "outside input").unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        std::fs::create_dir_all(root.join_components(&["packages", "app"]).as_std_path()).unwrap();
        std::fs::create_dir_all(root.join_component("old").as_std_path()).unwrap();
        std::fs::write(
            root.join_components(&["old", "index.ts"]).as_std_path(),
            "old input",
        )
        .unwrap();
        std::fs::create_dir_all(root.join_component("shared").as_std_path()).unwrap();
        let mid = root.join_components(&["shared", "mid"]);
        std::os::unix::fs::symlink("../old", mid.as_std_path()).unwrap();
        std::os::unix::fs::symlink(
            "../../shared/mid",
            root.join_components(&["packages", "app", "vendor"])
                .as_std_path(),
        )
        .unwrap();
        std::fs::remove_file(mid.as_std_path()).unwrap();
        std::os::unix::fs::symlink(outside.path(), mid.as_std_path()).unwrap();

        let pkg_graph = make_pkg_graph(root, &["app"]).await;
        let task = TaskId::new("app", "build");
        let engine = make_engine(&[(task.clone(), def_with_inputs(&["vendor/**/*.ts"], false))]);
        let result =
            match_tasks_against_changed_files(&engine, &pkg_graph, &changed(&["shared/mid"]))
                .unwrap();
        assert!(
            result.contains_key(&task),
            "retargeting an intermediary outside the repo must keep consumers: {result:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn non_utf8_link_intermediary_requests_conservative_fallback() {
        use std::os::unix::ffi::OsStrExt;

        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        let shared = root.join_component("shared");
        std::fs::create_dir_all(shared.as_std_path()).unwrap();
        std::fs::write(shared.join_component("file.txt").as_std_path(), "target").unwrap();
        let consumer = root.join_components(&["packages", "lib-a"]);
        std::fs::create_dir_all(consumer.as_std_path()).unwrap();
        // A UTF-8 logical link points into a path whose component cannot be
        // represented as UTF-8. The matcher must not silently drop this path.
        std::os::unix::fs::symlink(
            std::ffi::OsStr::from_bytes(b"../../inter\xff"),
            consumer.join_component("linked").as_std_path(),
        )
        .unwrap();
        let pkg_graph = make_pkg_graph(root, &["lib-a"]).await;
        let task = TaskId::new("lib-a", "build");
        let engine = make_engine(&[(task, def_with_inputs(&["linked"], false))]);

        let result =
            match_tasks_against_changed_files(&engine, &pkg_graph, &changed(&["shared/file.txt"]));
        assert!(
            matches!(result, Err(AffectednessError::ConservativeSymlinkFallback)),
            "unrepresentable links must select tasks conservatively: {result:?}"
        );
    }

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
