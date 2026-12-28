use test_case::test_case;

use super::*;

#[test_case("^build", json!({"extends": false}), true; "excluded_topological_dependency")]
#[test_case("lib#build", json!({"extends": false}), true; "excluded_explicit_dependency")]
#[test_case("^build", json!({"extends": false, "cache": false}), false; "fresh_dependency_definition")]
#[test_case("^build", json!({}), false; "inherited_dependency_definition")]
fn test_dependency_task_exclusion(dependency: &str, definition: serde_json::Value, excluded: bool) {
    let repo = TempDir::new().unwrap();
    let repo_root = AbsoluteSystemPathBuf::try_from(repo.path().to_path_buf()).unwrap();
    let package_graph = mock_package_graph(
        &repo_root,
        package_jsons! { repo_root, "app" => ["lib"], "lib" => [] },
    );
    let loader = TestTurboJsonLoader::new(HashMap::from([
        (
            PackageName::Root,
            turbo_json(json!({"tasks": {"build": {}, "app#build": {"dependsOn": [dependency]}}})),
        ),
        (
            PackageName::from("lib"),
            turbo_json(json!({"extends": ["//"], "tasks": {"build": definition}})),
        ),
    ]));
    let engine = EngineBuilder::new(&repo_root, &package_graph, &loader, false)
        .with_tasks(Some(Spanned::new(TaskName::from("build"))))
        .with_workspaces(vec![PackageName::from("app")])
        .build()
        .unwrap();

    assert_eq!(
        task_definition(&engine, "lib#build").command,
        excluded.then_some(turborepo_types::TaskCommandOverride::OptOut),
    );
    assert!(
        all_dependencies(&engine)[&TaskId::try_from("app#build").unwrap()]
            .contains(&TaskNode::Task(TaskId::try_from("lib#build").unwrap()))
    );
}

#[test]
fn test_task_tags_inheritance() {
    let repo = TempDir::new().unwrap();
    let repo_root = AbsoluteSystemPathBuf::try_from(repo.path().to_path_buf()).unwrap();
    let package_graph = mock_package_graph(
        &repo_root,
        package_jsons! { repo_root, "app" => [], "shared-config" => [] },
    );
    for (shared, local, expected, fresh) in [
        (json!({}), json!({}), vec!["root", "root"], false),
        (
            json!({"tags": ["$TURBO_EXTENDS$", "shared", "shared"]}),
            json!({"tags": ["$TURBO_EXTENDS$", "local", "shared"]}),
            vec!["root", "root", "shared", "shared", "local", "shared"],
            false,
        ),
        (
            json!({"tags": ["$TURBO_EXTENDS$"]}),
            json!({"tags": ["$TURBO_EXTENDS$"]}),
            vec!["root", "root"],
            false,
        ),
        (
            json!({"tags": []}),
            json!({"tags": ["$TURBO_EXTENDS$"]}),
            vec![],
            false,
        ),
        (
            json!({"tags": ["$TURBO_EXTENDS$", "shared"]}),
            json!({"tags": ["local", "local"]}),
            vec!["local", "local"],
            false,
        ),
        (
            json!({"tags": ["shared"]}),
            json!({}),
            vec!["shared"],
            false,
        ),
        (
            json!({"tags": ["shared"]}),
            json!({"tags": ["local", "$TURBO_EXTENDS$", "local"]}),
            vec!["shared", "local", "local"],
            false,
        ),
        (
            json!({"tags": ["shared"]}),
            json!({"tags": []}),
            vec![],
            false,
        ),
        (
            json!({}),
            json!({"extends": false, "tags": ["$TURBO_EXTENDS$", "fresh"]}),
            vec!["fresh"],
            true,
        ),
        (
            json!({}),
            json!({"extends": false, "tags": []}),
            vec![],
            true,
        ),
        (
            json!({}),
            json!({"extends": false, "tags": ["$TURBO_EXTENDS$"]}),
            vec![],
            true,
        ),
    ] {
        let loader = TestTurboJsonLoader::new(HashMap::from([
            (
                PackageName::Root,
                turbo_json(json!({"tasks": {"build": {"tags": ["root", "root"], "cache": false}}})),
            ),
            (
                PackageName::from("shared-config"),
                turbo_json(json!({"extends": ["//"], "tasks": {"build": shared}})),
            ),
            (
                PackageName::from("app"),
                turbo_json(json!({"extends": ["//", "shared-config"], "tasks": {"build": local}})),
            ),
        ]));
        let tasks = ConfigResolver::new(ChainLoaderAdapter(&loader), Validator::new())
            .task_names(&PackageName::from("app"), &HashSet::new())
            .unwrap();
        assert!(tasks.contains(&TaskName::from("build")));
        let engine = EngineBuilder::new(&repo_root, &package_graph, &loader, false)
            .with_tasks(Some(Spanned::new(TaskName::from("build"))))
            .with_workspaces(vec![PackageName::from("app")])
            .build()
            .unwrap();
        let task = engine
            .task_definition(&TaskId::new("app", "build"))
            .unwrap();
        assert_eq!(task.tags, expected);
        assert_eq!(
            task.cache, fresh,
            "tags-only extends:false must reset inherited configuration"
        );
    }
}

#[test]
fn test_task_extends_false_excludes_task() {
    let turbo_jsons = vec![
        (
            PackageName::Root,
            turbo_json(json!({
                "tasks": {
                    "test": {}
                }
            })),
        ),
        (
            PackageName::from("shared-config"),
            turbo_json(json!({
                "extends": ["//"],
                "tasks": {
                    "build": { "outputs": ["dist/**"] },
                    "lint": {}
                }
            })),
        ),
        (
            PackageName::from("app"),
            turbo_json(json!({
                "extends": ["//", "shared-config"],
                "tasks": {
                    "lint": { "extends": false }
                }
            })),
        ),
    ]
    .into_iter()
    .collect();

    let loader = TestTurboJsonLoader::new(turbo_jsons);

    let mut tasks = HashSet::new();
    let mut visited = HashSet::new();
    collect_tasks_from_extends_chain(&loader, &PackageName::from("app"), &mut tasks, &mut visited)
        .unwrap();

    assert!(
        tasks.contains(&TaskName::from("build")),
        "Should have build from shared-config"
    );
    assert!(
        tasks.contains(&TaskName::from("test")),
        "Should have test from root"
    );
    assert!(
        !tasks.contains(&TaskName::from("lint")),
        "Should NOT have lint - excluded with extends: false"
    );
}

#[test]
fn test_task_extends_false_with_config_creates_fresh_task() {
    let turbo_jsons = vec![
        (
            PackageName::Root,
            turbo_json(json!({
                "tasks": {}
            })),
        ),
        (
            PackageName::from("shared-config"),
            turbo_json(json!({
                "extends": ["//"],
                "tasks": {
                    "build": { "outputs": ["dist/**"], "cache": true }
                }
            })),
        ),
        (
            PackageName::from("app"),
            turbo_json(json!({
                "extends": ["//", "shared-config"],
                "tasks": {
                    "build": {
                        "extends": false,
                        "outputs": ["custom-dist/**"],
                        "cache": false
                    }
                }
            })),
        ),
    ]
    .into_iter()
    .collect();

    let loader = TestTurboJsonLoader::new(turbo_jsons);

    let mut tasks = HashSet::new();
    let mut visited = HashSet::new();
    collect_tasks_from_extends_chain(&loader, &PackageName::from("app"), &mut tasks, &mut visited)
        .unwrap();

    assert!(
        tasks.contains(&TaskName::from("build")),
        "Should have build as a fresh definition"
    );
}

#[test]
fn test_task_extends_false_on_nonexistent_task_errors() {
    let turbo_jsons = vec![
        (
            PackageName::Root,
            turbo_json(json!({
                "tasks": {
                    "build": {}
                }
            })),
        ),
        (
            PackageName::from("app"),
            turbo_json(json!({
                "extends": ["//"],
                "tasks": {
                    "nonexistent": { "extends": false }
                }
            })),
        ),
    ]
    .into_iter()
    .collect();

    let loader = TestTurboJsonLoader::new(turbo_jsons);

    let mut tasks = HashSet::new();
    let mut visited = HashSet::new();
    let result = collect_tasks_from_extends_chain(
        &loader,
        &PackageName::from("app"),
        &mut tasks,
        &mut visited,
    );

    assert!(
        result.is_err(),
        "Should error when extends: false is used on non-inherited task"
    );
    let err = result.unwrap_err();
    assert!(
        err.to_string().contains("nonexistent"),
        "Error should mention the task name"
    );
}

#[test]
fn test_task_extends_true_is_noop() {
    let turbo_jsons = vec![
        (
            PackageName::Root,
            turbo_json(json!({
                "tasks": {
                    "build": { "cache": true }
                }
            })),
        ),
        (
            PackageName::from("app"),
            turbo_json(json!({
                "extends": ["//"],
                "tasks": {
                    "build": { "extends": true }
                }
            })),
        ),
    ]
    .into_iter()
    .collect();

    let loader = TestTurboJsonLoader::new(turbo_jsons);

    let mut tasks = HashSet::new();
    let mut visited = HashSet::new();
    collect_tasks_from_extends_chain(&loader, &PackageName::from("app"), &mut tasks, &mut visited)
        .unwrap();

    assert!(
        tasks.contains(&TaskName::from("build")),
        "Should have build task with extends: true"
    );
}

#[test]
fn test_has_task_definition_returns_false_for_excluded_tasks() {
    let turbo_jsons = vec![
        (
            PackageName::Root,
            turbo_json(json!({
                "tasks": {
                    "build": {},
                    "lint": {}
                }
            })),
        ),
        (
            PackageName::from("app"),
            turbo_json(json!({
                "extends": ["//"],
                "tasks": {
                    "lint": { "extends": false }
                }
            })),
        ),
    ]
    .into_iter()
    .collect();

    let loader = TestTurboJsonLoader::new(turbo_jsons);

    let task_name = TaskName::from("build");
    let task_id = TaskId::try_from("app#build").unwrap();
    let has_build = EngineBuilder::has_task_definition_in_run(
        &loader,
        &PackageName::from("app"),
        &task_name,
        &task_id,
    )
    .unwrap();
    assert!(has_build, "build should be found via extends chain");

    let task_name = TaskName::from("lint");
    let task_id = TaskId::try_from("app#lint").unwrap();
    let has_lint = EngineBuilder::has_task_definition_in_run(
        &loader,
        &PackageName::from("app"),
        &task_name,
        &task_id,
    )
    .unwrap();
    assert!(
        !has_lint,
        "lint should NOT be found - excluded with extends: false"
    );
}

#[test]
fn test_has_task_definition_returns_true_for_excluded_tasks_with_config() {
    let turbo_jsons = vec![
        (
            PackageName::Root,
            turbo_json(json!({
                "tasks": {
                    "build": { "cache": true }
                }
            })),
        ),
        (
            PackageName::from("app"),
            turbo_json(json!({
                "extends": ["//"],
                "tasks": {
                    "build": {
                        "extends": false,
                        "cache": false
                    }
                }
            })),
        ),
    ]
    .into_iter()
    .collect();

    let loader = TestTurboJsonLoader::new(turbo_jsons);

    let task_name = TaskName::from("build");
    let task_id = TaskId::try_from("app#build").unwrap();
    let has_build = EngineBuilder::has_task_definition_in_run(
        &loader,
        &PackageName::from("app"),
        &task_name,
        &task_id,
    )
    .unwrap();
    assert!(
        has_build,
        "build should be found - extends: false with config creates fresh definition"
    );
}

#[test]
fn test_multi_level_task_extends_false() {
    let repo_root_dir = TempDir::with_prefix("repo").unwrap();
    let repo_root = AbsoluteSystemPathBuf::new(repo_root_dir.path().to_str().unwrap()).unwrap();
    let _package_graph = mock_package_graph(
        &repo_root,
        package_jsons! {
            repo_root,
            "pkg-a" => [],
            "pkg-b" => [],
            "pkg-c" => []
        },
    );

    let turbo_jsons = vec![
        (
            PackageName::Root,
            turbo_json(json!({
                "tasks": {
                    "build": {}
                }
            })),
        ),
        (
            PackageName::from("pkg-c"),
            turbo_json(json!({
                "extends": ["//"],
                "tasks": {
                    "lint": { "cache": true }
                }
            })),
        ),
        (
            PackageName::from("pkg-b"),
            turbo_json(json!({
                "extends": ["//", "pkg-c"],
                "tasks": {
                    "lint": { "extends": false }
                }
            })),
        ),
        (
            PackageName::from("pkg-a"),
            turbo_json(json!({
                "extends": ["//", "pkg-b"],
                "tasks": {}
            })),
        ),
    ]
    .into_iter()
    .collect();

    let loader = TestTurboJsonLoader::new(turbo_jsons);

    let mut tasks = HashSet::new();
    let mut visited = HashSet::new();
    collect_tasks_from_extends_chain(
        &loader,
        &PackageName::from("pkg-a"),
        &mut tasks,
        &mut visited,
    )
    .unwrap();

    assert!(
        tasks.contains(&TaskName::from("build")),
        "Should have build from root"
    );
    assert!(
        !tasks.contains(&TaskName::from("lint")),
        "Should NOT have lint - exclusions propagate through extends chain"
    );

    let mut tasks_b = HashSet::new();
    let mut visited_b = HashSet::new();
    collect_tasks_from_extends_chain(
        &loader,
        &PackageName::from("pkg-b"),
        &mut tasks_b,
        &mut visited_b,
    )
    .unwrap();
    assert!(
        !tasks_b.contains(&TaskName::from("lint")),
        "pkg-b should NOT have lint - excluded locally"
    );
}

#[test]
fn test_multi_level_task_extends_false_re_add() {
    let repo_root_dir = TempDir::with_prefix("repo").unwrap();
    let repo_root = AbsoluteSystemPathBuf::new(repo_root_dir.path().to_str().unwrap()).unwrap();
    let _package_graph = mock_package_graph(
        &repo_root,
        package_jsons! {
            repo_root,
            "pkg-a" => [],
            "pkg-b" => [],
            "pkg-c" => []
        },
    );

    let turbo_jsons = vec![
        (
            PackageName::Root,
            turbo_json(json!({
                "tasks": {
                    "build": {}
                }
            })),
        ),
        (
            PackageName::from("pkg-c"),
            turbo_json(json!({
                "extends": ["//"],
                "tasks": {
                    "lint": { "cache": true }
                }
            })),
        ),
        (
            PackageName::from("pkg-b"),
            turbo_json(json!({
                "extends": ["//", "pkg-c"],
                "tasks": {
                    "lint": { "extends": false }
                }
            })),
        ),
        (
            PackageName::from("pkg-a"),
            turbo_json(json!({
                "extends": ["//", "pkg-b"],
                "tasks": {
                    "lint": { "cache": false }
                }
            })),
        ),
    ]
    .into_iter()
    .collect();

    let loader = TestTurboJsonLoader::new(turbo_jsons);

    let mut tasks = HashSet::new();
    let mut visited = HashSet::new();
    collect_tasks_from_extends_chain(
        &loader,
        &PackageName::from("pkg-a"),
        &mut tasks,
        &mut visited,
    )
    .unwrap();

    assert!(
        tasks.contains(&TaskName::from("build")),
        "Should have build from root"
    );
    assert!(
        tasks.contains(&TaskName::from("lint")),
        "Should have lint - pkg-a re-added it explicitly"
    );
}

#[test]
fn test_multiple_tasks_excluded_with_extends_false() {
    let turbo_jsons = vec![
        (
            PackageName::Root,
            turbo_json(json!({
                "tasks": {
                    "build": {},
                    "lint": {},
                    "test": {},
                    "deploy": {}
                }
            })),
        ),
        (
            PackageName::from("app"),
            turbo_json(json!({
                "extends": ["//"],
                "tasks": {
                    "lint": { "extends": false },
                    "test": { "extends": false },
                    "custom": {}
                }
            })),
        ),
    ]
    .into_iter()
    .collect();

    let loader = TestTurboJsonLoader::new(turbo_jsons);

    let mut tasks = HashSet::new();
    let mut visited = HashSet::new();
    collect_tasks_from_extends_chain(&loader, &PackageName::from("app"), &mut tasks, &mut visited)
        .unwrap();

    assert!(
        tasks.contains(&TaskName::from("build")),
        "Should have build"
    );
    assert!(
        tasks.contains(&TaskName::from("deploy")),
        "Should have deploy"
    );
    assert!(
        tasks.contains(&TaskName::from("custom")),
        "Should have custom"
    );
    assert!(
        !tasks.contains(&TaskName::from("lint")),
        "Should NOT have lint"
    );
    assert!(
        !tasks.contains(&TaskName::from("test")),
        "Should NOT have test"
    );
}

#[test]
fn test_extends_false_same_task_multiple_packages() {
    let repo_root_dir = TempDir::with_prefix("repo").unwrap();
    let repo_root = AbsoluteSystemPathBuf::new(repo_root_dir.path().to_str().unwrap()).unwrap();
    let _package_graph = mock_package_graph(
        &repo_root,
        package_jsons! {
            repo_root,
            "pkg-a" => [],
            "pkg-b" => []
        },
    );

    let turbo_jsons = vec![
        (
            PackageName::Root,
            turbo_json(json!({
                "tasks": {
                    "build": {},
                    "lint": {}
                }
            })),
        ),
        (
            PackageName::from("pkg-b"),
            turbo_json(json!({
                "extends": ["//"],
                "tasks": {
                    "lint": { "extends": false }
                }
            })),
        ),
        (
            PackageName::from("pkg-a"),
            turbo_json(json!({
                "extends": ["//", "pkg-b"],
                "tasks": {
                    "lint": { "extends": false }
                }
            })),
        ),
    ]
    .into_iter()
    .collect();

    let loader = TestTurboJsonLoader::new(turbo_jsons);

    let mut tasks = HashSet::new();
    let mut visited = HashSet::new();
    collect_tasks_from_extends_chain(
        &loader,
        &PackageName::from("pkg-a"),
        &mut tasks,
        &mut visited,
    )
    .unwrap();

    assert!(
        tasks.contains(&TaskName::from("build")),
        "Should have build"
    );
    assert!(
        !tasks.contains(&TaskName::from("lint")),
        "Should NOT have lint - excluded in both packages"
    );
}

#[test]
fn test_empty_tasks_in_intermediate_packages() {
    let repo_root_dir = TempDir::with_prefix("repo").unwrap();
    let repo_root = AbsoluteSystemPathBuf::new(repo_root_dir.path().to_str().unwrap()).unwrap();
    let _package_graph = mock_package_graph(
        &repo_root,
        package_jsons! {
            repo_root,
            "pkg-a" => [],
            "pkg-b" => [],
            "pkg-c" => []
        },
    );

    let turbo_jsons = vec![
        (
            PackageName::Root,
            turbo_json(json!({
                "tasks": {
                    "root-task": {}
                }
            })),
        ),
        (
            PackageName::from("pkg-c"),
            turbo_json(json!({
                "extends": ["//"],
                "tasks": {
                    "c-task": {}
                }
            })),
        ),
        (
            PackageName::from("pkg-b"),
            turbo_json(json!({
                "extends": ["//", "pkg-c"],
                "tasks": {}
            })),
        ),
        (
            PackageName::from("pkg-a"),
            turbo_json(json!({
                "extends": ["//", "pkg-b"],
                "tasks": {
                    "a-task": {}
                }
            })),
        ),
    ]
    .into_iter()
    .collect();

    let loader = TestTurboJsonLoader::new(turbo_jsons);

    let mut tasks = HashSet::new();
    let mut visited = HashSet::new();
    collect_tasks_from_extends_chain(
        &loader,
        &PackageName::from("pkg-a"),
        &mut tasks,
        &mut visited,
    )
    .unwrap();

    assert!(
        tasks.contains(&TaskName::from("root-task")),
        "Should have root-task from root"
    );
    assert!(
        tasks.contains(&TaskName::from("c-task")),
        "Should have c-task from pkg-c"
    );
    assert!(
        tasks.contains(&TaskName::from("a-task")),
        "Should have a-task from pkg-a"
    );
}

#[test]
fn test_extends_false_with_various_configs() {
    let repo_root_dir = TempDir::with_prefix("repo").unwrap();
    let repo_root = AbsoluteSystemPathBuf::new(repo_root_dir.path().to_str().unwrap()).unwrap();
    let package_graph = mock_package_graph(
        &repo_root,
        package_jsons! {
            repo_root,
            "app" => []
        },
    );

    let turbo_jsons = vec![
        (
            PackageName::Root,
            turbo_json(json!({
                "tasks": {
                    "build": { "outputs": ["dist/**"], "cache": true },
                    "lint": {},
                    "test": {}
                }
            })),
        ),
        (
            PackageName::from("app"),
            turbo_json(json!({
                "extends": ["//"],
                "tasks": {
                    "build": {
                        "extends": false,
                        "outputs": ["custom-dist/**"],
                        "inputs": ["src/**"],
                        "env": ["NODE_ENV"]
                    },
                    "lint": {
                        "extends": false,
                        "persistent": true
                    },
                    "test": {
                        "extends": false,
                        "dependsOn": ["build"]
                    }
                }
            })),
        ),
    ]
    .into_iter()
    .collect();

    let loader = TestTurboJsonLoader::new(turbo_jsons);

    let engine = EngineBuilder::new(&repo_root, &package_graph, &loader, false)
        .with_future_flags(FutureFlags::default())
        .with_tasks(vec![
            Spanned::new(TaskName::from("build")),
            Spanned::new(TaskName::from("lint")),
            Spanned::new(TaskName::from("test")),
        ])
        .with_workspaces(vec![PackageName::from("app")])
        .build()
        .unwrap();

    let expected = deps! {
        "app#build" => ["___ROOT___"],
        "app#lint" => ["___ROOT___"],
        "app#test" => ["app#build"]
    };
    assert_eq!(all_dependencies(&engine), expected);
}

#[test]
fn test_extends_false_description_and_env_mode_are_config() {
    let repo_root_dir = TempDir::with_prefix("repo").unwrap();
    let repo_root = AbsoluteSystemPathBuf::new(repo_root_dir.path().to_str().unwrap()).unwrap();
    let package_graph = mock_package_graph(
        &repo_root,
        package_jsons! {
            repo_root,
            "app" => []
        },
    );

    let turbo_jsons = vec![
        (
            PackageName::Root,
            turbo_json(json!({
                "tasks": {
                    "build": { "outputs": ["dist/**"] },
                    "lint": {}
                }
            })),
        ),
        (
            PackageName::from("app"),
            turbo_json(json!({
                "extends": ["//"],
                "tasks": {
                    "build": {
                        "extends": false,
                        "description": "fresh build"
                    },
                    "lint": {
                        "extends": false,
                        "envMode": "loose"
                    }
                }
            })),
        ),
    ]
    .into_iter()
    .collect();

    let loader = TestTurboJsonLoader::new(turbo_jsons);
    let engine = EngineBuilder::new(&repo_root, &package_graph, &loader, false)
        .with_tasks(vec![
            Spanned::new(TaskName::from("build")),
            Spanned::new(TaskName::from("lint")),
        ])
        .with_workspaces(vec![PackageName::from("app")])
        .build()
        .unwrap();

    assert_eq!(
        all_dependencies(&engine),
        deps! {
            "app#build" => ["___ROOT___"],
            "app#lint" => ["___ROOT___"]
        }
    );
}

#[test]
fn test_add_all_tasks_with_excluded_tasks_full_build() {
    let repo_root_dir = TempDir::with_prefix("repo").unwrap();
    let repo_root = AbsoluteSystemPathBuf::new(repo_root_dir.path().to_str().unwrap()).unwrap();
    let package_graph = mock_package_graph(
        &repo_root,
        package_jsons! {
            repo_root,
            "app" => []
        },
    );

    let turbo_jsons = vec![
        (
            PackageName::Root,
            turbo_json(json!({
                "tasks": {
                    "build": {},
                    "lint": {},
                    "test": {}
                }
            })),
        ),
        (
            PackageName::from("app"),
            turbo_json(json!({
                "extends": ["//"],
                "tasks": {
                    "lint": { "extends": false }
                }
            })),
        ),
    ]
    .into_iter()
    .collect();

    let loader = TestTurboJsonLoader::new(turbo_jsons);

    let engine = EngineBuilder::new(&repo_root, &package_graph, &loader, false)
        .with_future_flags(FutureFlags::default())
        .add_all_tasks()
        .with_workspaces(vec![PackageName::from("app")])
        .build()
        .unwrap();

    let task_ids: HashSet<_> = engine
        .task_lookup()
        .keys()
        .map(|id| id.to_string())
        .collect();

    assert!(task_ids.contains("app#build"), "Should have app#build");
    assert!(task_ids.contains("app#test"), "Should have app#test");
    assert!(
        !task_ids.contains("app#lint"),
        "Should NOT have app#lint - excluded"
    );
}

// Test that transit node pattern works with add_all_tasks (GitHub issue #11301)
// This tests the case where a root task like "transit" is defined without the
// //# prefix in turbo.json, but is used as a dependency from other tasks.
//
// The scenario: User has a turbo.json with:
//   "type-check": { "dependsOn": ["transit"] }
//   "transit": { "dependsOn": ["^transit"] }
//
// And a root package.json with a "type-check" script (but NOT a "transit"
// script). When devtools runs:
// 1. //#type-check is enabled as a root task (from package.json script)
// 2. Processing //#type-check adds //#transit as a dependency
// 3. //#transit should be allowed because it has a definition in turbo.json
#[test]
fn test_add_all_tasks_with_transit_node() {
    let repo_root_dir = TempDir::with_prefix("repo").unwrap();
    let repo_root = AbsoluteSystemPathBuf::new(repo_root_dir.path().to_str().unwrap()).unwrap();
    let package_graph = mock_package_graph(
        &repo_root,
        package_jsons! {
            repo_root,
            "app" => ["lib"],
            "lib" => []
        },
    );

    let turbo_jsons = vec![(
        PackageName::Root,
        turbo_json(json!({
            "tasks": {
                "type-check": { "dependsOn": ["transit"] },
                "transit": { "dependsOn": ["^transit"] }
            }
        })),
    )]
    .into_iter()
    .collect();

    let loader = TestTurboJsonLoader::new(turbo_jsons);

    let engine = EngineBuilder::new(&repo_root, &package_graph, &loader, false)
        .with_root_tasks(vec![TaskName::from("//#type-check")])
        .add_all_tasks()
        .with_workspaces(vec![
            PackageName::Root,
            PackageName::from("app"),
            PackageName::from("lib"),
        ])
        .build()
        .expect("Engine build should succeed with transit node pattern");

    let task_ids: HashSet<_> = engine
        .task_lookup()
        .keys()
        .map(|id| id.to_string())
        .collect();

    assert!(
        task_ids.contains("//#type-check"),
        "Should have //#type-check"
    );
    assert!(task_ids.contains("//#transit"), "Should have //#transit");

    assert!(task_ids.contains("app#transit"), "Should have app#transit");
    assert!(task_ids.contains("lib#transit"), "Should have lib#transit");

    let deps = all_dependencies(&engine);

    let type_check_deps = deps.get(&TaskId::try_from("//#type-check").unwrap());
    assert!(
        type_check_deps.is_some(),
        "//#type-check should have dependencies"
    );
    assert!(
        type_check_deps
            .unwrap()
            .contains(&TaskNode::Task(TaskId::try_from("//#transit").unwrap())),
        "//#type-check should depend on //#transit"
    );
}

#[test]
fn test_extends_false_with_dependson_topo() {
    let repo_root_dir = TempDir::with_prefix("repo").unwrap();
    let repo_root = AbsoluteSystemPathBuf::new(repo_root_dir.path().to_str().unwrap()).unwrap();
    let package_graph = mock_package_graph(
        &repo_root,
        package_jsons! {
            repo_root,
            "app" => ["lib"],
            "lib" => []
        },
    );

    let turbo_jsons = vec![
        (
            PackageName::Root,
            turbo_json(json!({
                "tasks": {
                    "build": { "dependsOn": ["^build"] },
                    "lint": { "dependsOn": ["build"] }
                }
            })),
        ),
        (
            PackageName::from("app"),
            turbo_json(json!({
                "extends": ["//"],
                "tasks": {
                    "build": {
                        "extends": false,
                        "dependsOn": ["^build", "prepare"]
                    },
                    "prepare": {}
                }
            })),
        ),
    ]
    .into_iter()
    .collect();

    let loader = TestTurboJsonLoader::new(turbo_jsons);

    let engine = EngineBuilder::new(&repo_root, &package_graph, &loader, false)
        .with_future_flags(FutureFlags::default())
        .with_tasks(Some(Spanned::new(TaskName::from("build"))))
        .with_workspaces(vec![PackageName::from("app")])
        .build()
        .unwrap();

    let expected = deps! {
        "app#build" => ["lib#build", "app#prepare"],
        "lib#build" => ["___ROOT___"],
        "app#prepare" => ["___ROOT___"]
    };
    assert_eq!(all_dependencies(&engine), expected);
}

#[test]
fn test_extends_order_affects_resolution() {
    let repo_root_dir = TempDir::with_prefix("repo").unwrap();
    let repo_root = AbsoluteSystemPathBuf::new(repo_root_dir.path().to_str().unwrap()).unwrap();
    let _package_graph = mock_package_graph(
        &repo_root,
        package_jsons! {
            repo_root,
            "app" => [],
            "config-a" => [],
            "config-b" => []
        },
    );

    let turbo_jsons = vec![
        (
            PackageName::Root,
            turbo_json(json!({
                "tasks": {}
            })),
        ),
        (
            PackageName::from("config-a"),
            turbo_json(json!({
                "extends": ["//"],
                "tasks": {
                    "build": { "outputs": ["dist-a/**"] }
                }
            })),
        ),
        (
            PackageName::from("config-b"),
            turbo_json(json!({
                "extends": ["//"],
                "tasks": {
                    "build": { "outputs": ["dist-b/**"] }
                }
            })),
        ),
        (
            PackageName::from("app"),
            turbo_json(json!({
                "extends": ["//", "config-a", "config-b"],
                "tasks": {}
            })),
        ),
    ]
    .into_iter()
    .collect();

    let loader = TestTurboJsonLoader::new(turbo_jsons);

    let mut tasks = HashSet::new();
    let mut visited = HashSet::new();
    collect_tasks_from_extends_chain(&loader, &PackageName::from("app"), &mut tasks, &mut visited)
        .unwrap();

    assert!(
        tasks.contains(&TaskName::from("build")),
        "Should have build task"
    );
    assert_eq!(tasks.len(), 1, "Should only have one unique task");
}

#[test]
fn test_multiple_extends_merge_in_extends_order() {
    let repo_root_dir = TempDir::with_prefix("repo").unwrap();
    let repo_root = AbsoluteSystemPathBuf::new(repo_root_dir.path().to_str().unwrap()).unwrap();
    let package_graph = mock_package_graph(
        &repo_root,
        package_jsons! {
            repo_root,
            "app" => [],
            "preset-a" => [],
            "preset-b" => []
        },
    );

    let turbo_jsons = vec![
        (
            PackageName::Root,
            turbo_json(json!({
                "tasks": {
                    "build": { "outputs": ["dist/**"], "env": ["NODE_ENV"] }
                }
            })),
        ),
        (
            PackageName::from("preset-a"),
            turbo_json(json!({
                "extends": ["//"],
                "tasks": {
                    "build": { "outputs": [".output/**"], "env": ["VITE_*"] }
                }
            })),
        ),
        (
            PackageName::from("preset-b"),
            turbo_json(json!({
                "extends": ["//"],
                "tasks": {
                    "build": { "dependsOn": ["^build"] }
                }
            })),
        ),
        (
            PackageName::from("app"),
            turbo_json(json!({
                "extends": ["//", "preset-a", "preset-b"],
                "tasks": {}
            })),
        ),
    ]
    .into_iter()
    .collect();

    let loader = TestTurboJsonLoader::new(turbo_jsons);
    let engine = EngineBuilder::new(&repo_root, &package_graph, &loader, false)
        .with_tasks(Some(Spanned::new(TaskName::from("build"))))
        .with_workspaces(vec![PackageName::from("app")])
        .build()
        .unwrap();

    let task = task_definition(&engine, "app#build");
    assert_eq!(task.outputs.inclusions, vec![".output/**"]);
    assert_eq!(task.env, vec!["VITE_*"]);
    assert_eq!(
        task.topological_dependencies
            .iter()
            .map(|dep| dep.as_inner().to_string())
            .collect::<Vec<_>>(),
        vec!["build"]
    );
}

#[test]
fn test_multiple_extends_later_entry_overrides_earlier() {
    let repo_root_dir = TempDir::with_prefix("repo").unwrap();
    let repo_root = AbsoluteSystemPathBuf::new(repo_root_dir.path().to_str().unwrap()).unwrap();
    let package_graph = mock_package_graph(
        &repo_root,
        package_jsons! {
            repo_root,
            "app" => [],
            "preset-a" => [],
            "preset-b" => []
        },
    );

    let turbo_jsons = vec![
        (
            PackageName::Root,
            turbo_json(json!({"tasks": {"build": {}}})),
        ),
        (
            PackageName::from("preset-a"),
            turbo_json(json!({
                "extends": ["//"],
                "tasks": {"build": {"outputs": ["a/**"]}}
            })),
        ),
        (
            PackageName::from("preset-b"),
            turbo_json(json!({
                "extends": ["//"],
                "tasks": {"build": {"outputs": ["b/**"]}}
            })),
        ),
        (
            PackageName::from("app"),
            turbo_json(json!({
                "extends": ["//", "preset-a", "preset-b"],
                "tasks": {}
            })),
        ),
    ]
    .into_iter()
    .collect();

    let loader = TestTurboJsonLoader::new(turbo_jsons);
    let engine = EngineBuilder::new(&repo_root, &package_graph, &loader, false)
        .with_tasks(Some(Spanned::new(TaskName::from("build"))))
        .with_workspaces(vec![PackageName::from("app")])
        .build()
        .unwrap();

    let task = task_definition(&engine, "app#build");
    assert_eq!(task.outputs.inclusions, vec!["b/**"]);
}

#[test]
fn test_nested_extends_respects_explicit_later_entry() {
    let repo_root_dir = TempDir::with_prefix("repo").unwrap();
    let repo_root = AbsoluteSystemPathBuf::new(repo_root_dir.path().to_str().unwrap()).unwrap();
    let package_graph = mock_package_graph(
        &repo_root,
        package_jsons! {
            repo_root,
            "app-a" => [],
            "app-b" => [],
            "preset-a" => [],
            "preset-b" => []
        },
    );

    let turbo_jsons = vec![
        (
            PackageName::Root,
            turbo_json(json!({"tasks": {"build": {}}})),
        ),
        (
            PackageName::from("preset-a"),
            turbo_json(json!({
                "extends": ["//", "preset-b"],
                "tasks": {"build": {"cache": true}}
            })),
        ),
        (
            PackageName::from("preset-b"),
            turbo_json(json!({
                "extends": ["//"],
                "tasks": {"build": {"cache": false}}
            })),
        ),
        (
            PackageName::from("app-a"),
            turbo_json(json!({
                "extends": ["//", "preset-a"],
                "tasks": {}
            })),
        ),
        (
            PackageName::from("app-b"),
            turbo_json(json!({
                "extends": ["//", "preset-a", "preset-b"],
                "tasks": {}
            })),
        ),
    ]
    .into_iter()
    .collect();

    let loader = TestTurboJsonLoader::new(turbo_jsons);
    let engine = EngineBuilder::new(&repo_root, &package_graph, &loader, false)
        .with_tasks(Some(Spanned::new(TaskName::from("build"))))
        .with_workspaces(vec![PackageName::from("app-a"), PackageName::from("app-b")])
        .build()
        .unwrap();

    assert!(task_definition(&engine, "app-a#build").cache);
    assert!(!task_definition(&engine, "app-b#build").cache);
}

#[test]
fn test_extends_false_error_message_quality() {
    let turbo_jsons = vec![
        (
            PackageName::Root,
            turbo_json(json!({
                "tasks": {
                    "build": {},
                    "test": {}
                }
            })),
        ),
        (
            PackageName::from("app"),
            turbo_json(json!({
                "extends": ["//"],
                "tasks": {
                    "nonexistent-task": { "extends": false }
                }
            })),
        ),
    ]
    .into_iter()
    .collect();

    let loader = TestTurboJsonLoader::new(turbo_jsons);

    let mut tasks = HashSet::new();
    let mut visited = HashSet::new();
    let result = collect_tasks_from_extends_chain(
        &loader,
        &PackageName::from("app"),
        &mut tasks,
        &mut visited,
    );

    assert!(result.is_err());
    let err = result.unwrap_err();
    let err_string = err.to_string();

    assert!(
        err_string.contains("nonexistent-task"),
        "Error should mention the task name: {}",
        err_string
    );
}

#[test]
fn test_extends_true_and_false_mixed() {
    let turbo_jsons = vec![
        (
            PackageName::Root,
            turbo_json(json!({
                "tasks": {
                    "build": { "cache": true },
                    "lint": { "cache": true },
                    "test": { "cache": true }
                }
            })),
        ),
        (
            PackageName::from("app"),
            turbo_json(json!({
                "extends": ["//"],
                "tasks": {
                    "build": { "extends": true },
                    "lint": { "extends": false },
                    "test": {}
                }
            })),
        ),
    ]
    .into_iter()
    .collect();

    let loader = TestTurboJsonLoader::new(turbo_jsons);

    let mut tasks = HashSet::new();
    let mut visited = HashSet::new();
    collect_tasks_from_extends_chain(&loader, &PackageName::from("app"), &mut tasks, &mut visited)
        .unwrap();

    assert!(
        tasks.contains(&TaskName::from("build")),
        "Should have build"
    );
    assert!(tasks.contains(&TaskName::from("test")), "Should have test");
    assert!(
        !tasks.contains(&TaskName::from("lint")),
        "Should NOT have lint"
    );
}

#[test]
fn test_workspace_without_turbo_json_with_extends_in_root() {
    let repo_root_dir = TempDir::with_prefix("repo").unwrap();
    let repo_root = AbsoluteSystemPathBuf::new(repo_root_dir.path().to_str().unwrap()).unwrap();
    let _package_graph = mock_package_graph(
        &repo_root,
        package_jsons! {
            repo_root,
            "shared-config" => [],
            "app-with-config" => [],
            "app-without-config" => []
        },
    );

    let turbo_jsons = vec![
        (
            PackageName::Root,
            turbo_json(json!({
                "tasks": {
                    "root-build": {}
                }
            })),
        ),
        (
            PackageName::from("shared-config"),
            turbo_json(json!({
                "extends": ["//"],
                "tasks": {
                    "shared-build": {}
                }
            })),
        ),
        (
            PackageName::from("app-with-config"),
            turbo_json(json!({
                "extends": ["//", "shared-config"],
                "tasks": {}
            })),
        ),
    ]
    .into_iter()
    .collect();

    let loader = TestTurboJsonLoader::new(turbo_jsons);

    let mut tasks1 = HashSet::new();
    let mut visited1 = HashSet::new();
    collect_tasks_from_extends_chain(
        &loader,
        &PackageName::from("app-with-config"),
        &mut tasks1,
        &mut visited1,
    )
    .unwrap();

    assert!(tasks1.contains(&TaskName::from("root-build")));
    assert!(tasks1.contains(&TaskName::from("shared-build")));

    let mut tasks2 = HashSet::new();
    let mut visited2 = HashSet::new();
    collect_tasks_from_extends_chain(
        &loader,
        &PackageName::from("app-without-config"),
        &mut tasks2,
        &mut visited2,
    )
    .unwrap();

    assert!(tasks2.contains(&TaskName::from("root-build")));
    assert!(!tasks2.contains(&TaskName::from("shared-build")));
}

#[test]
fn test_partial_exclusion_specific_package() {
    let repo_root_dir = TempDir::with_prefix("repo").unwrap();
    let repo_root = AbsoluteSystemPathBuf::new(repo_root_dir.path().to_str().unwrap()).unwrap();
    let _package_graph = mock_package_graph(
        &repo_root,
        package_jsons! {
            repo_root,
            "app1" => [],
            "app2" => []
        },
    );

    let turbo_jsons = vec![
        (
            PackageName::Root,
            turbo_json(json!({
                "tasks": {
                    "build": {},
                    "lint": {}
                }
            })),
        ),
        (
            PackageName::from("app1"),
            turbo_json(json!({
                "extends": ["//"],
                "tasks": {
                    "lint": { "extends": false }
                }
            })),
        ),
        (
            PackageName::from("app2"),
            turbo_json(json!({
                "extends": ["//"],
                "tasks": {}
            })),
        ),
    ]
    .into_iter()
    .collect();

    let loader = TestTurboJsonLoader::new(turbo_jsons);

    let mut tasks1 = HashSet::new();
    let mut visited1 = HashSet::new();
    collect_tasks_from_extends_chain(
        &loader,
        &PackageName::from("app1"),
        &mut tasks1,
        &mut visited1,
    )
    .unwrap();
    assert!(tasks1.contains(&TaskName::from("build")));
    assert!(!tasks1.contains(&TaskName::from("lint")));

    let mut tasks2 = HashSet::new();
    let mut visited2 = HashSet::new();
    collect_tasks_from_extends_chain(
        &loader,
        &PackageName::from("app2"),
        &mut tasks2,
        &mut visited2,
    )
    .unwrap();
    assert!(tasks2.contains(&TaskName::from("build")));
    assert!(tasks2.contains(&TaskName::from("lint")));
}

#[test]
fn test_engine_multiple_workspaces_with_exclusions() {
    let repo_root_dir = TempDir::with_prefix("repo").unwrap();
    let repo_root = AbsoluteSystemPathBuf::new(repo_root_dir.path().to_str().unwrap()).unwrap();
    let package_graph = mock_package_graph(
        &repo_root,
        package_jsons! {
            repo_root,
            "app1" => [],
            "app2" => []
        },
    );

    let turbo_jsons = vec![
        (
            PackageName::Root,
            turbo_json(json!({
                "tasks": {
                    "build": {}
                }
            })),
        ),
        (
            PackageName::from("app1"),
            turbo_json(json!({
                "extends": ["//"],
                "tasks": {
                    "build": { "extends": false }
                }
            })),
        ),
        (
            PackageName::from("app2"),
            turbo_json(json!({
                "extends": ["//"],
                "tasks": {}
            })),
        ),
    ]
    .into_iter()
    .collect();

    let loader = TestTurboJsonLoader::new(turbo_jsons);

    let engine = EngineBuilder::new(&repo_root, &package_graph, &loader, false)
        .with_future_flags(FutureFlags::default())
        .with_tasks(Some(Spanned::new(TaskName::from("build"))))
        .with_workspaces(vec![PackageName::from("app1"), PackageName::from("app2")])
        .build()
        .unwrap();

    let task_ids: HashSet<_> = engine
        .task_lookup()
        .keys()
        .map(|id| id.to_string())
        .collect();

    assert!(
        !task_ids.contains("app1#build"),
        "Should NOT have app1#build - excluded"
    );
    assert!(task_ids.contains("app2#build"), "Should have app2#build");
}

#[test]
fn test_cyclic_extends_with_task_exclusion_errors() {
    let repo_root_dir = TempDir::with_prefix("repo").unwrap();
    let repo_root = AbsoluteSystemPathBuf::new(repo_root_dir.path().to_str().unwrap()).unwrap();
    let _package_graph = mock_package_graph(
        &repo_root,
        package_jsons! {
            repo_root,
            "pkg-a" => [],
            "pkg-b" => []
        },
    );

    let turbo_jsons = vec![
        (
            PackageName::Root,
            turbo_json(json!({
                "tasks": {
                    "build": {},
                    "lint": {}
                }
            })),
        ),
        (
            PackageName::from("pkg-a"),
            turbo_json(json!({
                "extends": ["//", "pkg-b"],
                "tasks": {
                    "lint": { "extends": false }
                }
            })),
        ),
        (
            PackageName::from("pkg-b"),
            turbo_json(json!({
                "extends": ["//", "pkg-a"],
                "tasks": {
                    "custom-b": {}
                }
            })),
        ),
    ]
    .into_iter()
    .collect();

    let loader = TestTurboJsonLoader::new(turbo_jsons);

    let mut tasks = HashSet::new();
    let mut visited = HashSet::new();
    let err = collect_tasks_from_extends_chain(
        &loader,
        &PackageName::from("pkg-a"),
        &mut tasks,
        &mut visited,
    )
    .unwrap_err();
    assert!(matches!(err, BuilderError::CyclicExtends(_)), "got {err:?}");
    assert!(
        err.to_string().contains("pkg-a -> pkg-b -> pkg-a"),
        "cycle diagnostic should show the cycle: {err}"
    );
}

#[test]
fn test_task_definition_chain_with_extends_false_in_intermediate() {
    let turbo_jsons = vec![
        (
            PackageName::Root,
            turbo_json(json!({
                "tasks": {
                    "build": { "cache": true, "outputs": ["dist/**"] }
                }
            })),
        ),
        (
            PackageName::from("shared-config"),
            turbo_json(json!({
                "extends": ["//"],
                "tasks": {
                    "build": {
                        "extends": false,
                        "cache": false
                    }
                }
            })),
        ),
        (
            PackageName::from("app"),
            turbo_json(json!({
                "extends": ["//", "shared-config"],
                "tasks": {}
            })),
        ),
    ]
    .into_iter()
    .collect();

    let repo_root_dir = TempDir::with_prefix("repo").unwrap();
    let repo_root = AbsoluteSystemPathBuf::new(repo_root_dir.path().to_str().unwrap()).unwrap();
    let package_graph = mock_package_graph(
        &repo_root,
        package_jsons! {
            repo_root,
            "shared-config" => [],
            "app" => []
        },
    );

    let loader = TestTurboJsonLoader::new(turbo_jsons);
    let engine_builder = EngineBuilder::new(&repo_root, &package_graph, &loader, false)
        .with_future_flags(FutureFlags::default());

    let task_name = TaskName::from("build");
    let task_id = TaskId::try_from("app#build").unwrap();
    let task_id_spanned = Spanned::new(task_id);
    let definitions = engine_builder
        .task_definition_chain(&loader, &task_id_spanned, &task_name)
        .unwrap();

    assert!(
        !definitions.is_empty(),
        "task_definition_chain should return definitions for app#build"
    );

    if let Some(first_def) = definitions.first() {
        assert_eq!(
            first_def.cache.as_ref().map(|c| *c.as_inner()),
            Some(false),
            "Should use shared-config cache: false, not root cache: true"
        );
    }

    assert_eq!(
        definitions.len(),
        1,
        "Should only have one definition from shared-config, not root + shared-config"
    );
}
