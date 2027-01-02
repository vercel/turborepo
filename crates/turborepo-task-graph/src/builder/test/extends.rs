use super::*;

#[test]
fn test_cyclic_extends() {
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
                "extends": ["//"],
                "tasks": {
                    "build": {}
                }
            })),
        ),
        (
            PackageName::from("app1"),
            turbo_json(json!({
                "extends": ["//"],
                "tasks": {}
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
    let engine_result = EngineBuilder::new(&repo_root, &package_graph, &loader, false)
        .with_tasks(Some(Spanned::new(TaskName::from("build"))))
        .with_workspaces(vec![PackageName::from("app1")])
        .build();

    assert!(engine_result.is_err());
    if let Err(BuilderError::CyclicExtends(boxed)) = engine_result {
        let CyclicExtends { cycle, .. } = *boxed;
        assert!(cycle.contains(&"//".to_string()));
        assert!(cycle.len() >= 2);
    } else {
        panic!("Expected CyclicExtends error, got {:?}", engine_result);
    }
}

#[test]
fn test_extends_inherits_tasks_from_non_root_package() {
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
                    "build": { "inputs": ["src/**"] }
                }
            })),
        ),
        (
            PackageName::from("app"),
            turbo_json(json!({
                "extends": ["//", "shared-config"]
            })),
        ),
    ]
    .into_iter()
    .collect();

    let loader = TestTurboJsonLoader::new(turbo_jsons);

    let task_name = TaskName::from("build");
    let task_id = TaskId::try_from("app#build").unwrap();
    let has_def = EngineBuilder::has_task_definition_in_run(
        &loader,
        &PackageName::from("app"),
        &task_name,
        &task_id,
    )
    .unwrap();
    assert!(
        has_def,
        "app should inherit 'build' task from shared-config via extends"
    );

    let engine = EngineBuilder::new(&repo_root, &package_graph, &loader, false)
        .with_future_flags(FutureFlags::default())
        .with_tasks(Some(Spanned::new(TaskName::from("build"))))
        .with_workspaces(vec![PackageName::from("app")])
        .build()
        .unwrap();

    let expected = deps! {
        "app#build" => ["___ROOT___"]
    };
    assert_eq!(all_dependencies(&engine), expected);
}

#[test]
fn test_add_all_tasks_discovers_extended_tasks() {
    let repo_root_dir = TempDir::with_prefix("repo").unwrap();
    let repo_root = AbsoluteSystemPathBuf::new(repo_root_dir.path().to_str().unwrap()).unwrap();
    let _package_graph = mock_package_graph(
        &repo_root,
        package_jsons! {
            repo_root,
            "shared-config" => [],
            "app" => []
        },
    );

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
                    "build": {}
                }
            })),
        ),
        (
            PackageName::from("app"),
            turbo_json(json!({
                "extends": ["//", "shared-config"]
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
        "Should discover 'build' task from shared-config"
    );
    assert!(
        tasks.contains(&TaskName::from("test")),
        "Should discover 'test' task from root"
    );
}

#[test]
fn test_cyclic_extends_between_packages_errors() {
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
                    "root-task": {}
                }
            })),
        ),
        (
            PackageName::from("pkg-a"),
            turbo_json(json!({
                "extends": ["//", "pkg-b"],
                "tasks": {
                    "task-a": {}
                }
            })),
        ),
        (
            PackageName::from("pkg-b"),
            turbo_json(json!({
                "extends": ["//", "pkg-a"],
                "tasks": {
                    "task-b": {}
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
    .expect_err("cycle must be reported");
    assert!(matches!(err, BuilderError::CyclicExtends(_)), "got {err:?}");
    assert!(
        err.to_string().contains("pkg-a -> pkg-b -> pkg-a"),
        "cycle diagnostic should show the cycle: {err}"
    );

    let task_name = TaskName::from("task-b");
    let task_id = TaskId::try_from("pkg-a#task-b").unwrap();
    let err = EngineBuilder::has_task_definition_in_run(
        &loader,
        &PackageName::from("pkg-a"),
        &task_name,
        &task_id,
    )
    .expect_err("cycle must be reported");
    assert!(matches!(err, BuilderError::CyclicExtends(_)), "got {err:?}");
}

#[test]
fn test_deep_extends_chain() {
    let repo_root_dir = TempDir::with_prefix("repo").unwrap();
    let repo_root = AbsoluteSystemPathBuf::new(repo_root_dir.path().to_str().unwrap()).unwrap();
    let package_graph = mock_package_graph(
        &repo_root,
        package_jsons! {
            repo_root,
            "pkg-a" => [],
            "pkg-b" => [],
            "pkg-c" => [],
            "pkg-d" => []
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
            PackageName::from("pkg-d"),
            turbo_json(json!({
                "extends": ["//"],
                "tasks": {
                    "task-d": {}
                }
            })),
        ),
        (
            PackageName::from("pkg-c"),
            turbo_json(json!({
                "extends": ["//", "pkg-d"],
                "tasks": {
                    "task-c": {}
                }
            })),
        ),
        (
            PackageName::from("pkg-b"),
            turbo_json(json!({
                "extends": ["//", "pkg-c"],
                "tasks": {
                    "task-b": {}
                }
            })),
        ),
        (
            PackageName::from("pkg-a"),
            turbo_json(json!({
                "extends": ["//", "pkg-b"],
                "tasks": {
                    "task-a": {}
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
        tasks.contains(&TaskName::from("task-a")),
        "Should have task-a"
    );
    assert!(
        tasks.contains(&TaskName::from("task-b")),
        "Should have task-b from pkg-b"
    );
    assert!(
        tasks.contains(&TaskName::from("task-c")),
        "Should have task-c from pkg-c"
    );
    assert!(
        tasks.contains(&TaskName::from("task-d")),
        "Should have task-d from pkg-d"
    );
    assert!(
        tasks.contains(&TaskName::from("root-task")),
        "Should have root-task from root"
    );

    let engine = EngineBuilder::new(&repo_root, &package_graph, &loader, false)
        .with_future_flags(FutureFlags::default())
        .with_tasks(Some(Spanned::new(TaskName::from("task-d"))))
        .with_workspaces(vec![PackageName::from("pkg-a")])
        .build()
        .unwrap();

    let expected = deps! {
        "pkg-a#task-d" => ["___ROOT___"]
    };
    assert_eq!(all_dependencies(&engine), expected);
}

#[test]
fn test_diamond_inheritance_deduplication() {
    let repo_root_dir = TempDir::with_prefix("repo").unwrap();
    let repo_root = AbsoluteSystemPathBuf::new(repo_root_dir.path().to_str().unwrap()).unwrap();
    let package_graph = mock_package_graph(
        &repo_root,
        package_jsons! {
            repo_root,
            "base1" => [],
            "base2" => [],
            "app" => []
        },
    );

    let turbo_jsons = vec![
        (
            PackageName::Root,
            turbo_json(json!({
                "tasks": {
                    "root-task": {},
                    "build": {}
                }
            })),
        ),
        (
            PackageName::from("base1"),
            turbo_json(json!({
                "extends": ["//"],
                "tasks": {
                    "build": {},
                    "base1-only": {}
                }
            })),
        ),
        (
            PackageName::from("base2"),
            turbo_json(json!({
                "extends": ["//"],
                "tasks": {
                    "build": {},
                    "base2-only": {}
                }
            })),
        ),
        (
            PackageName::from("app"),
            turbo_json(json!({
                "extends": ["//", "base1", "base2"],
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
        "Should have build"
    );
    assert!(
        tasks.contains(&TaskName::from("root-task")),
        "Should have root-task"
    );
    assert!(
        tasks.contains(&TaskName::from("base1-only")),
        "Should have base1-only"
    );
    assert!(
        tasks.contains(&TaskName::from("base2-only")),
        "Should have base2-only"
    );

    assert_eq!(tasks.len(), 4, "Should have exactly 4 unique tasks");

    let engine = EngineBuilder::new(&repo_root, &package_graph, &loader, false)
        .with_future_flags(FutureFlags::default())
        .with_tasks(Some(Spanned::new(TaskName::from("build"))))
        .with_workspaces(vec![PackageName::from("app")])
        .build()
        .unwrap();

    let expected = deps! {
        "app#build" => ["___ROOT___"]
    };
    assert_eq!(all_dependencies(&engine), expected);
}

#[test]
fn test_missing_workspace_turbo_json_fallback() {
    let repo_root_dir = TempDir::with_prefix("repo").unwrap();
    let repo_root = AbsoluteSystemPathBuf::new(repo_root_dir.path().to_str().unwrap()).unwrap();
    let package_graph = mock_package_graph(
        &repo_root,
        package_jsons! {
            repo_root,
            "app-with-config" => [],
            "app-without-config" => []
        },
    );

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
            PackageName::from("app-with-config"),
            turbo_json(json!({
                "extends": ["//"],
                "tasks": {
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
    collect_tasks_from_extends_chain(
        &loader,
        &PackageName::from("app-without-config"),
        &mut tasks,
        &mut visited,
    )
    .unwrap();

    assert!(
        tasks.contains(&TaskName::from("build")),
        "Should have build from root fallback"
    );
    assert!(
        tasks.contains(&TaskName::from("test")),
        "Should have test from root fallback"
    );

    let task_name = TaskName::from("build");
    let task_id = TaskId::try_from("app-without-config#build").unwrap();
    let has_def = EngineBuilder::has_task_definition_in_run(
        &loader,
        &PackageName::from("app-without-config"),
        &task_name,
        &task_id,
    )
    .unwrap();
    assert!(
        has_def,
        "app-without-config should find 'build' task via root fallback"
    );

    let engine = EngineBuilder::new(&repo_root, &package_graph, &loader, false)
        .with_tasks(Some(Spanned::new(TaskName::from("build"))))
        .with_workspaces(vec![PackageName::from("app-without-config")])
        .build()
        .unwrap();

    let expected = deps! {
        "app-without-config#build" => ["___ROOT___"]
    };
    assert_eq!(all_dependencies(&engine), expected);
}

#[test]
fn test_missing_root_turbo_json_reports_missing_config() {
    let repo_root_dir = TempDir::with_prefix("repo").unwrap();
    let repo_root = AbsoluteSystemPathBuf::new(repo_root_dir.path().to_str().unwrap()).unwrap();
    let package_graph = mock_package_graph(
        &repo_root,
        package_jsons! {
            repo_root,
            "app" => []
        },
    );
    let loader = TestTurboJsonLoader::new(HashMap::new());

    let err = EngineBuilder::new(&repo_root, &package_graph, &loader, false)
        .add_all_tasks()
        .with_workspaces(vec![PackageName::from("app")])
        .build()
        .expect_err("missing root turbo.json must fail task listing");
    assert!(
        matches!(
            err,
            BuilderError::TurboJson(turborepo_turbo_json::Error::NoTurboJSON)
        ),
        "got {err:?}"
    );

    let task_name = TaskName::from("build");
    let task_id = TaskId::try_from("app#build").unwrap();
    let err = EngineBuilder::has_task_definition_in_run(
        &loader,
        &PackageName::from("app"),
        &task_name,
        &task_id,
    )
    .expect_err("missing root turbo.json must fail existence check");
    assert!(
        matches!(
            err,
            BuilderError::TurboJson(turborepo_turbo_json::Error::NoTurboJSON)
        ),
        "got {err:?}"
    );
}
