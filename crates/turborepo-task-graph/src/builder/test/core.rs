use test_case::test_case;

use super::*;

#[test_case("dependsOn", "^build", false; "topological dependency")]
#[test_case("dependsOn", "a#build", false; "explicit dependency")]
#[test_case("with", "a#build", false; "with task")]
#[test_case("dependsOn", "^build", true; "topological dependency with only")]
#[test_case("dependsOn", "a#build", true; "explicit dependency with only")]
fn test_entrypoint_exclusions_preserve_referenced_tasks(
    field: &str,
    reference: &str,
    tasks_only: bool,
) {
    let repo_root_dir = TempDir::new().unwrap();
    let repo_root = AbsoluteSystemPathBuf::try_from(repo_root_dir.path()).unwrap();
    let package_graph = mock_package_graph(
        &repo_root,
        package_jsons! {
            repo_root,
            "a" => [],
            "b" => ["a"],
            "unrelated" => []
        },
    );
    let loader = TestTurboJsonLoader::new(HashMap::from([(
        PackageName::Root,
        turbo_json(json!({
            "tasks": {
                "build": {},
                "b#build": { (field): [reference] }
            }
        })),
    )]));
    let engine = EngineBuilder::new(&repo_root, &package_graph, &loader, false)
        .with_workspaces(vec![
            PackageName::from("a"),
            PackageName::from("b"),
            PackageName::from("unrelated"),
        ])
        .with_tasks([Spanned::new(TaskName::from("build"))])
        .with_tasks_only(tasks_only)
        .with_entrypoint_exclusions(HashSet::from([
            TaskId::new("a", "build"),
            TaskId::new("unrelated", "build"),
        ]))
        .build()
        .unwrap();

    // Exclusions choose entrypoints, not which referenced tasks may be visited.
    assert!(engine.task_definition(&TaskId::new("a", "build")).is_some());
    assert!(
        engine
            .task_definition(&TaskId::new("unrelated", "build"))
            .is_none()
    );
    let expected = if field == "dependsOn" {
        deps! {
            "b#build" => ["a#build"],
            "a#build" => ["___ROOT___"]
        }
    } else {
        deps! {
            "b#build" => ["___ROOT___"],
            "a#build" => ["___ROOT___"]
        }
    };
    assert_eq!(all_dependencies(&engine), expected);
}

#[test]
fn test_default_engine() {
    let repo_root_dir = TempDir::with_prefix("repo").unwrap();
    let repo_root = AbsoluteSystemPathBuf::new(repo_root_dir.path().to_str().unwrap()).unwrap();
    let package_graph = mock_package_graph(
        &repo_root,
        package_jsons! {
            repo_root,
            "a" => [],
            "b" => [],
            "c" => ["a", "b"]
        },
    );
    let turbo_jsons = vec![(
        PackageName::Root,
        turbo_json(json!({
            "tasks": {
                "test": { "dependsOn": ["^build", "prepare"] },
                "build": { "dependsOn": ["^build", "prepare"] },
                "prepare": {},
                "side-quest": { "dependsOn": ["prepare"] },
            }
        })),
    )]
    .into_iter()
    .collect();
    let loader = TestTurboJsonLoader::new(turbo_jsons);
    let engine = EngineBuilder::new(&repo_root, &package_graph, &loader, false)
        .with_tasks(Some(Spanned::new(TaskName::from("test"))))
        .with_workspaces(vec![
            PackageName::from("a"),
            PackageName::from("b"),
            PackageName::from("c"),
        ])
        .build()
        .unwrap();

    let expected = deps! {
        "a#test" => ["a#prepare"],
        "a#build" => ["a#prepare"],
        "a#prepare" => ["___ROOT___"],
        "b#test" => ["b#prepare"],
        "b#build" => ["b#prepare"],
        "b#prepare" => ["___ROOT___"],
        "c#prepare" => ["___ROOT___"],
        "c#test" => ["a#build", "b#build", "c#prepare"]
    };
    assert_eq!(all_dependencies(&engine), expected);
}

#[test]
fn ignore_package_dependencies_keeps_same_package_and_explicit_dependencies() {
    let repo_root_dir = TempDir::with_prefix("repo").unwrap();
    let repo_root = AbsoluteSystemPathBuf::new(repo_root_dir.path().to_str().unwrap()).unwrap();
    let package_graph = mock_package_graph(
        &repo_root,
        package_jsons! {
            repo_root,
            "a" => [],
            "b" => ["a"],
            "c" => ["b"]
        },
    );
    let loader = TestTurboJsonLoader::new(HashMap::from([(
        PackageName::Root,
        turbo_json(json!({
            "tasks": {
                "build": { "dependsOn": ["^build", "prepare", "a#special"] },
                "prepare": {},
                "a#special": {}
            }
        })),
    )]));
    let engine = EngineBuilder::new(&repo_root, &package_graph, &loader, false)
        .with_tasks(Some(Spanned::new(TaskName::from("build"))))
        .with_workspaces(vec![
            PackageName::from("a"),
            PackageName::from("b"),
            PackageName::from("c"),
        ])
        .ignore_package_dependencies()
        .build()
        .unwrap();

    let expected = deps! {
        "a#build" => ["a#prepare", "a#special"],
        "a#prepare" => ["___ROOT___"],
        "a#special" => ["___ROOT___"],
        "b#build" => ["a#special", "b#prepare"],
        "b#prepare" => ["___ROOT___"],
        "c#build" => ["a#special", "c#prepare"],
        "c#prepare" => ["___ROOT___"]
    };
    assert_eq!(all_dependencies(&engine), expected);
}

fn aggregate_engine(
    repo_root: &AbsoluteSystemPathBuf,
    root_config: serde_json::Value,
    aggregate_config: Option<serde_json::Value>,
    pass_through_args: Vec<String>,
) -> Result<TaskGraph<Built, TaskDefinition>, BuilderError> {
    aggregate_engine_for_task(
        repo_root,
        root_config,
        aggregate_config,
        pass_through_args,
        "all",
    )
}

fn aggregate_engine_for_task(
    repo_root: &AbsoluteSystemPathBuf,
    root_config: serde_json::Value,
    aggregate_config: Option<serde_json::Value>,
    pass_through_args: Vec<String>,
    task: &str,
) -> Result<TaskGraph<Built, TaskDefinition>, BuilderError> {
    aggregate_engine_for_tasks(
        repo_root,
        root_config,
        aggregate_config,
        pass_through_args,
        vec![task.to_string()],
        false,
    )
}

fn aggregate_engine_for_tasks(
    repo_root: &AbsoluteSystemPathBuf,
    root_config: serde_json::Value,
    aggregate_config: Option<serde_json::Value>,
    pass_through_args: Vec<String>,
    tasks: Vec<String>,
    tasks_only: bool,
) -> Result<TaskGraph<Built, TaskDefinition>, BuilderError> {
    let package_graph = mock_aggregate_package_graph(repo_root);
    let flags = FutureFlags {
        experimental_task_command: true,
        ..Default::default()
    };
    let mut root_config = turbo_json(root_config);
    root_config.future_flags = flags;
    let mut configs = HashMap::from([(PackageName::Root, root_config)]);
    if let Some(config) = aggregate_config {
        let mut config = turbo_json(config);
        config.future_flags = flags;
        configs.insert(PackageName::from("cargo-workspace"), config);
    }
    EngineBuilder::new(
        repo_root,
        &package_graph,
        &TestTurboJsonLoader::new(configs),
        false,
    )
    .with_tasks(
        tasks
            .iter()
            .map(|task| Spanned::new(TaskName::from(task.as_str()).into_owned()))
            .collect::<Vec<_>>(),
    )
    .with_workspaces(vec![PackageName::from("cargo-workspace")])
    .with_task_io_context(pass_through_args, tasks, HashMap::new())
    .with_tasks_only(tasks_only)
    .with_future_flags(flags)
    .build()
}

#[test]
fn native_commands_share_an_executable_prerequisite() {
    let repo = TempDir::new().unwrap();
    let root = AbsoluteSystemPathBuf::try_from(repo.path().to_path_buf()).unwrap();
    let engine = aggregate_engine_for_task(
        &root,
        json!({"tasks": {"unit": {"dependsOn": ["cargo-workspace#compile", "lint"]}}}),
        None,
        vec![],
        "test",
    )
    .unwrap();
    assert_eq!(
        all_dependencies(&engine),
        deps! {
            "cargo-workspace#test" => ["cargo-workspace#unit", "cargo-workspace#integration"],
            "cargo-workspace#unit" => ["cargo-workspace#compile", "cargo-workspace#lint"],
            "cargo-workspace#integration" => ["cargo-workspace#compile"],
            "cargo-workspace#compile" => ["___ROOT___"],
            "cargo-workspace#lint" => ["___ROOT___"]
        }
    );
    for id in [
        "cargo-workspace#unit",
        "cargo-workspace#integration",
        "cargo-workspace#compile",
    ] {
        assert!(task_definition(&engine, id).command.is_none());
    }
    assert_eq!(
        task_definition(&engine, "cargo-workspace#unit")
            .task_dependencies
            .len(),
        2
    );
}

#[test]
fn replacing_a_native_command_drops_only_its_inferred_prerequisites() {
    let repo = TempDir::new().unwrap();
    let root = AbsoluteSystemPathBuf::try_from(repo.path().to_path_buf()).unwrap();
    let config = json!({
        "tasks": {"cargo-workspace#unit": {
            "command": ["echo", "replacement"],
            "dependsOn": ["lint"]
        }}
    });
    let engine = aggregate_engine_for_task(&root, config, None, vec![], "unit").unwrap();
    assert_eq!(
        all_dependencies(&engine),
        deps! {
            "cargo-workspace#unit" => ["cargo-workspace#lint"],
            "cargo-workspace#lint" => ["___ROOT___"]
        }
    );
}

#[test]
fn tasks_only_preserves_selected_inferred_prerequisites() {
    let repo = TempDir::new().unwrap();
    let root = AbsoluteSystemPathBuf::try_from(repo.path().to_path_buf()).unwrap();
    let tasks_only_engine = |tasks: &[&str]| {
        aggregate_engine_for_tasks(
            &root,
            json!({ "tasks": {} }),
            None,
            vec![],
            tasks.iter().map(|task| (*task).to_owned()).collect(),
            true,
        )
        .unwrap()
    };

    let both = tasks_only_engine(&["unit", "compile"]);
    assert_eq!(
        all_dependencies(&both),
        deps! {
            "cargo-workspace#unit" => ["cargo-workspace#compile"],
            "cargo-workspace#compile" => ["___ROOT___"]
        }
    );

    let unit_only = tasks_only_engine(&["unit"]);
    assert_eq!(
        all_dependencies(&unit_only),
        deps! {
            "cargo-workspace#unit" => ["___ROOT___"]
        }
    );
}

#[test]
fn native_aggregate_composes_same_scope_dependencies() {
    let repo = TempDir::new().unwrap();
    let repo_root = AbsoluteSystemPathBuf::try_from(repo.path().to_path_buf()).unwrap();
    let engine = aggregate_engine(
        &repo_root,
        json!({ "tasks": { "all": { "dependsOn": ["check"] } } }),
        None,
        Vec::new(),
    )
    .unwrap();

    assert_eq!(
        all_dependencies(&engine),
        deps! {
            "cargo-workspace#all" => ["cargo-workspace#check", "cargo-workspace#lint"],
            "cargo-workspace#check" => ["___ROOT___"],
            "cargo-workspace#lint" => ["___ROOT___"]
        }
    );
}

#[test]
fn native_aggregate_deduplicates_by_effective_task_id() {
    let repo = TempDir::new().unwrap();
    let repo_root = AbsoluteSystemPathBuf::try_from(repo.path().to_path_buf()).unwrap();
    let engine = aggregate_engine(
        &repo_root,
        json!({
            "tasks": {
                "all": {
                    "dependsOn": ["cargo-workspace#check", "other-workspace#check"]
                }
            }
        }),
        None,
        Vec::new(),
    )
    .unwrap();

    let definition = task_definition(&engine, "cargo-workspace#all");
    assert_eq!(definition.task_dependencies.len(), 3);
    assert_eq!(
        all_dependencies(&engine),
        deps! {
            "cargo-workspace#all" => [
                "cargo-workspace#check",
                "cargo-workspace#lint",
                "other-workspace#check"
            ],
            "cargo-workspace#check" => ["___ROOT___"],
            "cargo-workspace#lint" => ["___ROOT___"],
            "other-workspace#check" => ["___ROOT___"]
        }
    );
}

#[test]
fn native_aggregate_execution_is_part_of_definition_memoization() {
    let repo = TempDir::new().unwrap();
    let repo_root = AbsoluteSystemPathBuf::try_from(repo.path().to_path_buf()).unwrap();
    let package_graph = mock_aggregate_package_graph(&repo_root);
    let loader = TestTurboJsonLoader::new(HashMap::from([(
        PackageName::Root,
        turbo_json(json!({ "tasks": {} })),
    )]));
    let engine = EngineBuilder::new(&repo_root, &package_graph, &loader, false)
        .with_tasks(Some(Spanned::new(TaskName::from("all"))))
        .with_workspaces(vec![
            PackageName::from("cargo-workspace"),
            PackageName::from("other-workspace"),
        ])
        .build()
        .unwrap();

    assert_eq!(
        all_dependencies(&engine),
        deps! {
            "cargo-workspace#all" => ["cargo-workspace#check", "cargo-workspace#lint"],
            "cargo-workspace#check" => ["___ROOT___"],
            "cargo-workspace#lint" => ["___ROOT___"],
            "other-workspace#all" => ["other-workspace#check"],
            "other-workspace#check" => ["___ROOT___"]
        }
    );
}

#[test]
fn native_aggregate_dependencies_use_normal_cycle_validation() {
    let repo = TempDir::new().unwrap();
    let repo_root = AbsoluteSystemPathBuf::try_from(repo.path().to_path_buf()).unwrap();
    let error = aggregate_engine(
        &repo_root,
        json!({ "tasks": { "check": { "dependsOn": ["all"] } } }),
        None,
        Vec::new(),
    )
    .unwrap_err();

    assert!(matches!(error, BuilderError::Graph(_)), "got {error:?}");
}

#[test]
fn command_override_and_opt_out_disable_native_aggregate_dependencies() {
    for command in [json!(["echo", "all"]), serde_json::Value::Null] {
        let repo = TempDir::new().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(repo.path().to_path_buf()).unwrap();
        let engine = aggregate_engine(
            &repo_root,
            json!({
                "tasks": {
                    "cargo-workspace#all": { "command": command }
                }
            }),
            None,
            Vec::new(),
        )
        .unwrap();

        assert_eq!(
            all_dependencies(&engine),
            deps! { "cargo-workspace#all" => ["___ROOT___"] }
        );
    }
}

#[test]
fn extends_false_preserves_native_aggregate_opt_out() {
    let repo = TempDir::new().unwrap();
    let repo_root = AbsoluteSystemPathBuf::try_from(repo.path().to_path_buf()).unwrap();
    let engine = aggregate_engine(
        &repo_root,
        json!({ "tasks": { "all": {} } }),
        Some(json!({
            "extends": ["//"],
            "tasks": { "all": { "extends": false } }
        })),
        Vec::new(),
    )
    .unwrap();

    assert!(all_dependencies(&engine).is_empty());
}

#[test]
fn qualified_extends_false_suppresses_and_scoped_config_readds_native_aggregate() {
    let repo = TempDir::new().unwrap();
    let repo_root = AbsoluteSystemPathBuf::try_from(repo.path().to_path_buf()).unwrap();
    let suppressed = aggregate_engine_for_task(
        &repo_root,
        json!({ "tasks": {} }),
        Some(json!({
            "extends": ["//"],
            "tasks": { "all": { "extends": false } }
        })),
        Vec::new(),
        "cargo-workspace#all",
    )
    .unwrap();
    assert!(all_dependencies(&suppressed).is_empty());

    let readded = aggregate_engine_for_task(
        &repo_root,
        json!({ "tasks": {} }),
        Some(json!({
            "extends": ["//"],
            "tasks": {
                "all": {
                    "extends": false,
                    "dependsOn": ["check"]
                }
            }
        })),
        Vec::new(),
        "cargo-workspace#all",
    )
    .unwrap();
    assert_eq!(
        all_dependencies(&readded),
        deps! {
            "cargo-workspace#all" => ["cargo-workspace#check", "cargo-workspace#lint"],
            "cargo-workspace#check" => ["___ROOT___"],
            "cargo-workspace#lint" => ["___ROOT___"]
        }
    );
}

#[test]
fn native_aggregate_rejects_pass_through_with_qualified_children() {
    let repo = TempDir::new().unwrap();
    let repo_root = AbsoluteSystemPathBuf::try_from(repo.path().to_path_buf()).unwrap();
    let error = aggregate_engine(
        &repo_root,
        json!({ "tasks": {} }),
        None,
        vec!["--fix".to_string()],
    )
    .unwrap_err();

    assert!(matches!(error, BuilderError::AggregatePassThrough { .. }));
    let message = error.to_string();
    assert!(message.contains("cargo-workspace#check"));
    assert!(message.contains("cargo-workspace#lint"));
}

#[test]
fn test_dependencies_on_unspecified_packages() {
    let repo_root_dir = TempDir::with_prefix("repo").unwrap();
    let repo_root = AbsoluteSystemPathBuf::new(repo_root_dir.path().to_str().unwrap()).unwrap();
    // app1 -> libA
    //              \
    //                > libB -> libD
    //              /
    //       app2 <
    //              \ libC
    let package_graph = mock_package_graph(
        &repo_root,
        package_jsons! {
            repo_root,
            "app1" => ["libA"],
            "app2" => ["libB", "libC"],
            "libA" => ["libB"],
            "libB" => ["libD"],
            "libC" => [],
            "libD" => []
        },
    );
    let turbo_jsons = vec![(
        PackageName::Root,
        turbo_json(json!({
            "tasks": {
                "test": { "dependsOn": ["^build"] },
                "build": { "dependsOn": ["^build"] },
            }
        })),
    )]
    .into_iter()
    .collect();
    let loader = TestTurboJsonLoader::new(turbo_jsons);
    let engine = EngineBuilder::new(&repo_root, &package_graph, &loader, false)
        .with_tasks(Some(Spanned::new(TaskName::from("test"))))
        .with_workspaces(vec![PackageName::from("app2")])
        .build()
        .unwrap();

    let expected = deps! {
        "app2#test" => ["libB#build", "libC#build"],
        "libB#build" => ["libD#build"],
        "libC#build" => ["___ROOT___"],
        "libD#build" => ["___ROOT___"]
    };
    assert_eq!(all_dependencies(&engine), expected);
}

#[test]
fn test_run_package_task() {
    let repo_root_dir = TempDir::with_prefix("repo").unwrap();
    let repo_root = AbsoluteSystemPathBuf::new(repo_root_dir.path().to_str().unwrap()).unwrap();
    let package_graph = mock_package_graph(
        &repo_root,
        package_jsons! {
            repo_root,
            "app1" => ["libA"],
            "libA" => []
        },
    );
    let turbo_jsons = vec![(
        PackageName::Root,
        turbo_json(json!({
            "tasks": {
                "build": { "dependsOn": ["^build"] },
                "app1#special": { "dependsOn": ["^build"] },
            }
        })),
    )]
    .into_iter()
    .collect();
    let loader = TestTurboJsonLoader::new(turbo_jsons);
    let engine = EngineBuilder::new(&repo_root, &package_graph, &loader, false)
        .with_tasks(Some(Spanned::new(TaskName::from("special"))))
        .with_workspaces(vec![PackageName::from("app1"), PackageName::from("libA")])
        .build()
        .unwrap();

    let expected = deps! {
        "app1#special" => ["libA#build"],
        "libA#build" => ["___ROOT___"]
    };
    assert_eq!(all_dependencies(&engine), expected);
}

#[test]
fn test_include_root_tasks() {
    let repo_root_dir = TempDir::with_prefix("repo").unwrap();
    let repo_root = AbsoluteSystemPathBuf::new(repo_root_dir.path().to_str().unwrap()).unwrap();
    let package_graph = mock_package_graph(
        &repo_root,
        package_jsons! {
            repo_root,
            "app1" => ["libA"],
            "libA" => []
        },
    );
    let turbo_jsons = vec![(
        PackageName::Root,
        turbo_json(json!({
            "tasks": {
                "build": { "dependsOn": ["^build"] },
                "test": { "dependsOn": ["^build"] },
                "//#test": {},
            }
        })),
    )]
    .into_iter()
    .collect();
    let loader = TestTurboJsonLoader::new(turbo_jsons);
    let engine = EngineBuilder::new(&repo_root, &package_graph, &loader, false)
        .with_tasks(vec![
            Spanned::new(TaskName::from("build")),
            Spanned::new(TaskName::from("test")),
        ])
        .with_workspaces(vec![
            PackageName::Root,
            PackageName::from("app1"),
            PackageName::from("libA"),
        ])
        .with_root_tasks(vec![
            TaskName::from("//#test"),
            TaskName::from("build"),
            TaskName::from("test"),
        ])
        .build()
        .unwrap();

    let expected = deps! {
        "//#test" => ["___ROOT___"],
        "app1#build" => ["libA#build"],
        "app1#test" => ["libA#build"],
        "libA#build" => ["___ROOT___"],
        "libA#test" => ["___ROOT___"]
    };
    assert_eq!(all_dependencies(&engine), expected);
}

#[test]
fn test_depend_on_root_task() {
    let repo_root_dir = TempDir::with_prefix("repo").unwrap();
    let repo_root = AbsoluteSystemPathBuf::new(repo_root_dir.path().to_str().unwrap()).unwrap();
    let package_graph = mock_package_graph(
        &repo_root,
        package_jsons! {
            repo_root,
            "app1" => ["libA"],
            "libA" => []
        },
    );
    let turbo_jsons = vec![(
        PackageName::Root,
        turbo_json(json!({
            "tasks": {
                "build": { "dependsOn": ["^build"] },
                "libA#build": { "dependsOn": ["//#root-task"] },
                "//#root-task": {},
            }
        })),
    )]
    .into_iter()
    .collect();
    let loader = TestTurboJsonLoader::new(turbo_jsons);
    let engine = EngineBuilder::new(&repo_root, &package_graph, &loader, false)
        .with_tasks(Some(Spanned::new(TaskName::from("build"))))
        .with_workspaces(vec![PackageName::from("app1")])
        .with_root_tasks(vec![
            TaskName::from("//#root-task"),
            TaskName::from("libA#build"),
            TaskName::from("build"),
        ])
        .build()
        .unwrap();

    let expected = deps! {
        "//#root-task" => ["___ROOT___"],
        "app1#build" => ["libA#build"],
        "libA#build" => ["//#root-task"]
    };
    assert_eq!(all_dependencies(&engine), expected);
}

#[test]
fn test_root_task_depends_on_workspace_task() {
    let repo_root_dir = TempDir::with_prefix("repo").unwrap();
    let repo_root = AbsoluteSystemPathBuf::new(repo_root_dir.path().to_str().unwrap()).unwrap();
    let package_graph = mock_package_graph(
        &repo_root,
        package_jsons! {
            repo_root,
            "lib-a" => []
        },
    );
    let turbo_jsons = vec![(
        PackageName::Root,
        turbo_json(json!({
            "tasks": {
                "//#mytask": { "dependsOn": ["lib-a#build"] },
                "build": {}
            }
        })),
    )]
    .into_iter()
    .collect();
    let loader = TestTurboJsonLoader::new(turbo_jsons);
    let engine = EngineBuilder::new(&repo_root, &package_graph, &loader, false)
        .with_tasks(Some(Spanned::new(TaskName::from("mytask"))))
        .with_workspaces(vec![PackageName::Root, PackageName::from("lib-a")])
        .with_root_tasks(vec![TaskName::from("//#mytask")])
        .build()
        .unwrap();

    let expected = deps! {
        "//#mytask" => ["lib-a#build"],
        "lib-a#build" => ["___ROOT___"]
    };
    assert_eq!(all_dependencies(&engine), expected);
}

#[test]
fn test_depend_on_missing_task() {
    let repo_root_dir = TempDir::with_prefix("repo").unwrap();
    let repo_root = AbsoluteSystemPathBuf::new(repo_root_dir.path().to_str().unwrap()).unwrap();
    let package_graph = mock_package_graph(
        &repo_root,
        package_jsons! {
            repo_root,
            "app1" => ["libA"],
            "libA" => []
        },
    );
    let turbo_jsons = vec![(
        PackageName::Root,
        turbo_json(json!({
            "tasks": {
                "build": { "dependsOn": ["^build"] },
                "libA#build": { "dependsOn": ["//#root-task"] },
            }
        })),
    )]
    .into_iter()
    .collect();
    let loader = TestTurboJsonLoader::new(turbo_jsons);
    let engine = EngineBuilder::new(&repo_root, &package_graph, &loader, false)
        .with_tasks(Some(Spanned::new(TaskName::from("build"))))
        .with_workspaces(vec![PackageName::from("app1")])
        .with_root_tasks(vec![TaskName::from("libA#build"), TaskName::from("build")])
        .build();

    let err = engine.unwrap_err();
    assert!(matches!(err, BuilderError::MissingRootTaskInTurboJson(_)));
    let message = err.to_string();
    assert!(
        message.contains("//#root-task requires an entry in turbo.json")
            && message.contains("because it is a task declared in the root package.json"),
        "unexpected missing root task message: {message}"
    );
}

#[test]
fn test_depend_on_missing_package_task_errors() {
    let repo_root_dir = TempDir::with_prefix("repo").unwrap();
    let repo_root = AbsoluteSystemPathBuf::new(repo_root_dir.path().to_str().unwrap()).unwrap();
    let package_graph = mock_package_graph(
        &repo_root,
        package_jsons! {
            repo_root,
            "app-a" => [],
            "app-b" => []
        },
    );
    let turbo_jsons = vec![(
        PackageName::Root,
        turbo_json(json!({
            "tasks": {
                "build2": { "dependsOn": ["app-a#custom"] }
            }
        })),
    )]
    .into_iter()
    .collect();
    let loader = TestTurboJsonLoader::new(turbo_jsons);
    let result = EngineBuilder::new(&repo_root, &package_graph, &loader, false)
        .with_tasks(Some(Spanned::new(TaskName::from("build2"))))
        .with_workspaces(vec![PackageName::from("app-b")])
        .build();

    let err = result.unwrap_err();
    assert!(matches!(err, BuilderError::MissingPackageTask(_)));
    assert!(
        err.to_string()
            .contains("Could not find \"app-a#custom\" in root turbo.json"),
        "unexpected missing package task error: {err}"
    );
}

#[test]
fn test_depend_on_missing_package_errors() {
    let repo_root_dir = TempDir::with_prefix("repo").unwrap();
    let repo_root = AbsoluteSystemPathBuf::new(repo_root_dir.path().to_str().unwrap()).unwrap();
    let package_graph = mock_package_graph(
        &repo_root,
        package_jsons! {
            repo_root,
            "app-b" => []
        },
    );
    let turbo_jsons = vec![(
        PackageName::Root,
        turbo_json(json!({
            "tasks": {
                "build3": { "dependsOn": ["unknown#custom"] }
            }
        })),
    )]
    .into_iter()
    .collect();
    let loader = TestTurboJsonLoader::new(turbo_jsons);
    let result = EngineBuilder::new(&repo_root, &package_graph, &loader, false)
        .with_tasks(Some(Spanned::new(TaskName::from("build3"))))
        .with_workspaces(vec![PackageName::from("app-b")])
        .build();

    let err = result.unwrap_err();
    assert!(matches!(err, BuilderError::MissingPackageFromTask(_)));
    assert!(
        err.to_string()
            .contains("Could not find package \"unknown\" referenced by task"),
        "unexpected missing package error: {err}"
    );
}

#[test]
fn test_depend_on_multiple_package_tasks() {
    let repo_root_dir = TempDir::with_prefix("repo").unwrap();
    let repo_root = AbsoluteSystemPathBuf::new(repo_root_dir.path().to_str().unwrap()).unwrap();
    let package_graph = mock_package_graph(
        &repo_root,
        package_jsons! {
            repo_root,
            "app1" => ["libA"],
            "libA" => []
        },
    );
    let turbo_jsons = vec![(
        PackageName::Root,
        turbo_json(json!({
            "tasks": {
                "libA#build": { "dependsOn": ["app1#compile", "app1#test"] },
                "build": { "dependsOn": ["^build"] },
                "compile": {},
                "test": {}
            }
        })),
    )]
    .into_iter()
    .collect();
    let loader = TestTurboJsonLoader::new(turbo_jsons);
    let engine = EngineBuilder::new(&repo_root, &package_graph, &loader, false)
        .with_tasks(Some(Spanned::new(TaskName::from("build"))))
        .with_workspaces(vec![PackageName::from("app1")])
        .with_root_tasks(vec![
            TaskName::from("libA#build"),
            TaskName::from("build"),
            TaskName::from("compile"),
        ])
        .build()
        .unwrap();

    let expected = deps! {
        "app1#compile" => ["___ROOT___"],
        "app1#test" => ["___ROOT___"],
        "app1#build" => ["libA#build"],
        "libA#build" => ["app1#compile", "app1#test"]
    };
    assert_eq!(all_dependencies(&engine), expected);
}

#[test]
fn test_package_specific_task_overrides_depends_on() {
    let repo_root_dir = TempDir::with_prefix("repo").unwrap();
    let repo_root = AbsoluteSystemPathBuf::new(repo_root_dir.path().to_str().unwrap()).unwrap();
    let package_graph = mock_package_graph(
        &repo_root,
        package_jsons! {
            repo_root,
            "workspace-a" => [],
            "workspace-b" => []
        },
    );
    let turbo_jsons = vec![(
        PackageName::Root,
        turbo_json(json!({
            "tasks": {
                "build": { "dependsOn": ["generate"] },
                "generate": {},
                "workspace-b#build": { "dependsOn": [] }
            }
        })),
    )]
    .into_iter()
    .collect();
    let loader = TestTurboJsonLoader::new(turbo_jsons);
    let engine = EngineBuilder::new(&repo_root, &package_graph, &loader, false)
        .with_tasks(Some(Spanned::new(TaskName::from("build"))))
        .with_workspaces(vec![
            PackageName::from("workspace-a"),
            PackageName::from("workspace-b"),
        ])
        .build()
        .unwrap();

    let expected = deps! {
        "workspace-a#build" => ["workspace-a#generate"],
        "workspace-a#generate" => ["___ROOT___"],
        "workspace-b#build" => ["___ROOT___"]
    };
    assert_eq!(all_dependencies(&engine), expected);
}

#[test]
fn test_explicit_task_self_dependency_errors() {
    let repo_root_dir = TempDir::with_prefix("repo").unwrap();
    let repo_root = AbsoluteSystemPathBuf::new(repo_root_dir.path().to_str().unwrap()).unwrap();
    let package_graph = mock_package_graph(
        &repo_root,
        package_jsons! {
            repo_root,
            "app" => []
        },
    );
    let turbo_jsons = vec![(
        PackageName::Root,
        turbo_json(json!({
            "tasks": {
                "build4": { "dependsOn": ["build4"] }
            }
        })),
    )]
    .into_iter()
    .collect();
    let loader = TestTurboJsonLoader::new(turbo_jsons);
    let result = EngineBuilder::new(&repo_root, &package_graph, &loader, false)
        .with_tasks(Some(Spanned::new(TaskName::from("build4"))))
        .with_workspaces(vec![PackageName::from("app")])
        .build();

    assert!(
        matches!(
            result,
            Err(BuilderError::Graph(
                turborepo_graph_utils::Error::SelfDependency(ref task)
            )) if task == "app#build4"
        ),
        "expected explicit task self-dependency error, got: {result:?}"
    );
}

#[test]
fn test_depends_on_disabled_root_task() {
    let repo_root_dir = TempDir::with_prefix("repo").unwrap();
    let repo_root = AbsoluteSystemPathBuf::new(repo_root_dir.path().to_str().unwrap()).unwrap();
    let package_graph = mock_package_graph(
        &repo_root,
        package_jsons! {
            repo_root,
            "app1" => ["libA"],
            "libA" => []
        },
    );
    let turbo_jsons = vec![(
        PackageName::Root,
        turbo_json(json!({
            "tasks": {
                "build": { "dependsOn": ["^build"] },
                "foo": {},
                "libA#build": { "dependsOn": ["//#foo"] }
            }
        })),
    )]
    .into_iter()
    .collect();
    let loader = TestTurboJsonLoader::new(turbo_jsons);
    let engine = EngineBuilder::new(&repo_root, &package_graph, &loader, false)
        .with_tasks(Some(Spanned::new(TaskName::from("build"))))
        .with_workspaces(vec![PackageName::from("app1")])
        .with_root_tasks(vec![
            TaskName::from("libA#build"),
            TaskName::from("build"),
            TaskName::from("foo"),
        ])
        .build();

    assert!(
        matches!(engine, Err(BuilderError::MissingRootTaskInTurboJson(_))),
        "Expected MissingRootTaskInTurboJson error"
    );
}

#[test]
fn test_engine_tasks_only() {
    let repo_root_dir = TempDir::with_prefix("repo").unwrap();
    let repo_root = AbsoluteSystemPathBuf::new(repo_root_dir.path().to_str().unwrap()).unwrap();
    let package_graph = mock_package_graph(
        &repo_root,
        package_jsons! {
            repo_root,
            "a" => [],
            "b" => [],
            "c" => ["a", "b"]
        },
    );
    let turbo_jsons = vec![(
        PackageName::Root,
        turbo_json(json!({
            "tasks": {
                "build": { "dependsOn": ["^build", "prepare"] },
                "test": { "dependsOn": ["^build", "prepare"] },
                "prepare": {},
            }
        })),
    )]
    .into_iter()
    .collect();
    let loader = TestTurboJsonLoader::new(turbo_jsons);
    let engine = EngineBuilder::new(&repo_root, &package_graph, &loader, false)
        .with_tasks_only(true)
        .with_tasks(Some(Spanned::new(TaskName::from("test"))))
        .with_workspaces(vec![
            PackageName::from("a"),
            PackageName::from("b"),
            PackageName::from("c"),
        ])
        .with_root_tasks(vec![
            TaskName::from("build"),
            TaskName::from("test"),
            TaskName::from("prepare"),
        ])
        .build()
        .unwrap();

    let expected = deps! {
        "a#test" => ["___ROOT___"],
        "b#test" => ["___ROOT___"],
        "c#test" => ["___ROOT___"]
    };
    assert_eq!(all_dependencies(&engine), expected);
}

#[test]
fn test_engine_tasks_only_package_deps() {
    let repo_root_dir = TempDir::with_prefix("repo").unwrap();
    let repo_root = AbsoluteSystemPathBuf::new(repo_root_dir.path().to_str().unwrap()).unwrap();
    let package_graph = mock_package_graph(
        &repo_root,
        package_jsons! {
            repo_root,
            "a" => [],
            "b" => ["a"]
        },
    );
    let turbo_jsons = vec![(
        PackageName::Root,
        turbo_json(json!({
            "tasks": {
                "build": { "dependsOn": ["^build"] },
            }
        })),
    )]
    .into_iter()
    .collect();
    let loader = TestTurboJsonLoader::new(turbo_jsons);
    let engine = EngineBuilder::new(&repo_root, &package_graph, &loader, false)
        .with_tasks_only(true)
        .with_tasks(Some(Spanned::new(TaskName::from("build"))))
        .with_workspaces(vec![PackageName::from("b")])
        .with_root_tasks(vec![TaskName::from("build")])
        .build()
        .unwrap();

    // With task only we shouldn't do package tasks dependencies either
    let expected = deps! {
        "b#build" => ["___ROOT___"]
    };
    assert_eq!(all_dependencies(&engine), expected);
}

#[test]
fn test_engine_tasks_only_task_dep() {
    let repo_root_dir = TempDir::with_prefix("repo").unwrap();
    let repo_root = AbsoluteSystemPathBuf::new(repo_root_dir.path().to_str().unwrap()).unwrap();
    let package_graph = mock_package_graph(
        &repo_root,
        package_jsons! {
            repo_root,
            "a" => [],
            "b" => []
        },
    );
    let turbo_jsons = vec![(
        PackageName::Root,
        turbo_json(json!({
            "tasks": {
                "a#build": { },
                "b#build": { "dependsOn": ["a#build"] }
            }
        })),
    )]
    .into_iter()
    .collect();
    let loader = TestTurboJsonLoader::new(turbo_jsons);
    let engine = EngineBuilder::new(&repo_root, &package_graph, &loader, false)
        .with_tasks_only(true)
        .with_tasks(Some(Spanned::new(TaskName::from("build"))))
        .with_workspaces(vec![PackageName::from("b")])
        .with_root_tasks(vec![TaskName::from("build")])
        .build()
        .unwrap();

    // With task only we shouldn't do package tasks dependencies either
    let expected = deps! {
        "b#build" => ["___ROOT___"]
    };
    assert_eq!(all_dependencies(&engine), expected);
}

// Note: test_validate_task_name has been moved to turborepo-task-graph crate
// See: crates/turborepo-task-graph/src/validate.rs

#[test]
fn test_run_package_task_exact() {
    let repo_root_dir = TempDir::with_prefix("repo").unwrap();
    let repo_root = AbsoluteSystemPathBuf::new(repo_root_dir.path().to_str().unwrap()).unwrap();
    let package_graph = mock_package_graph(
        &repo_root,
        package_jsons! {
            repo_root,
            "app1" => ["libA"],
            "app2" => ["libA"],
            "libA" => []
        },
    );
    let turbo_jsons = vec![
        (
            PackageName::Root,
            turbo_json(json!({
                "tasks": {
                    "build": { "dependsOn": ["^build"] },
                    "special": { "dependsOn": ["^build"] },
                }
            })),
        ),
        (
            PackageName::from("app2"),
            turbo_json(json!({
                "extends": ["//"],
                "tasks": {
                    "another": { "dependsOn": ["^build"] },
                }
            })),
        ),
    ]
    .into_iter()
    .collect();
    let loader = TestTurboJsonLoader::new(turbo_jsons);
    let engine = EngineBuilder::new(&repo_root, &package_graph, &loader, false)
        .with_tasks(vec![
            Spanned::new(TaskName::from("app1#special")),
            Spanned::new(TaskName::from("app2#another")),
        ])
        .with_workspaces(vec![PackageName::from("app1"), PackageName::from("app2")])
        .build()
        .unwrap();

    let expected = deps! {
        "app1#special" => ["libA#build"],
        "app2#another" => ["libA#build"],
        "libA#build" => ["___ROOT___"]
    };
    assert_eq!(all_dependencies(&engine), expected);
}

#[test]
fn test_with_task() {
    let repo_root_dir = TempDir::with_prefix("repo").unwrap();
    let repo_root = AbsoluteSystemPathBuf::new(repo_root_dir.path().to_str().unwrap()).unwrap();
    let package_graph = mock_package_graph(
        &repo_root,
        package_jsons! {
            repo_root,
            "web" => [],
            "api" => []
        },
    );
    let turbo_jsons = vec![(PackageName::Root, {
        turbo_json(json!({
            "tasks": {
                "web#dev": { "persistent": true, "with": ["api#serve"] },
                "api#serve": { "persistent": true }
            }
        }))
    })]
    .into_iter()
    .collect();
    let loader = TestTurboJsonLoader::new(turbo_jsons);
    let engine = EngineBuilder::new(&repo_root, &package_graph, &loader, false)
        .with_tasks(Some(Spanned::new(TaskName::from("dev"))))
        .with_workspaces(vec![PackageName::from("web")])
        .build()
        .unwrap();

    let expected = deps! {
        "web#dev" => ["___ROOT___"],
        "api#serve" => ["___ROOT___"]
    };
    assert_eq!(all_dependencies(&engine), expected);
}

#[test]
fn test_run_package_task_exact_error() {
    let repo_root_dir = TempDir::with_prefix("repo").unwrap();
    let repo_root = AbsoluteSystemPathBuf::new(repo_root_dir.path().to_str().unwrap()).unwrap();
    let package_graph = mock_package_graph(
        &repo_root,
        package_jsons! {
            repo_root,
            "app1" => ["libA"],
            "libA" => []
        },
    );
    let turbo_jsons = vec![
        (
            PackageName::Root,
            turbo_json(json!({
                "tasks": {
                    "build": { "dependsOn": ["^build"] },
                }
            })),
        ),
        (
            PackageName::from("app1"),
            turbo_json(json!({
                "extends": ["//"],
                "tasks": {
                    "another": { "dependsOn": ["^build"] },
                }
            })),
        ),
    ]
    .into_iter()
    .collect();
    let loader = TestTurboJsonLoader::new(turbo_jsons);
    let engine = EngineBuilder::new(&repo_root, &package_graph, &loader, false)
        .with_tasks(vec![Spanned::new(TaskName::from("app1#special"))])
        .with_workspaces(vec![PackageName::from("app1")])
        .build();
    assert!(engine.is_err());
    let report = miette::Report::new(engine.unwrap_err());
    let mut msg = String::new();
    miette::JSONReportHandler::new()
        .render_report(&mut msg, report.as_ref())
        .unwrap();
    assert_json_snapshot!(msg);

    let engine = EngineBuilder::new(&repo_root, &package_graph, &loader, false)
        .with_tasks(vec![Spanned::new(TaskName::from("app1#another"))])
        .with_workspaces(vec![PackageName::from("libA")])
        .build()
        .unwrap();
    assert_eq!(engine.tasks().collect::<Vec<_>>(), &[&TaskNode::Root]);
}

#[test]
fn test_run_package_task_invalid_package() {
    let repo_root_dir = TempDir::with_prefix("repo").unwrap();
    let repo_root = AbsoluteSystemPathBuf::new(repo_root_dir.path().to_str().unwrap()).unwrap();
    let package_graph = mock_package_graph(
        &repo_root,
        package_jsons! {
            repo_root,
            "app1" => ["libA"],
            "libA" => []
        },
    );
    let turbo_jsons = vec![(
        PackageName::Root,
        turbo_json(json!({
            "tasks": {
                "build": { "dependsOn": ["^build"] },
            }
        })),
    )]
    .into_iter()
    .collect();
    let loader = TestTurboJsonLoader::new(turbo_jsons);
    let engine = EngineBuilder::new(&repo_root, &package_graph, &loader, false)
        .with_tasks(vec![Spanned::new(TaskName::from("app2#bad-task"))])
        .with_workspaces(vec![PackageName::from("app1"), PackageName::from("libA")])
        .build();
    assert!(engine.is_err());
    let report = miette::Report::new(engine.unwrap_err());
    let mut msg = String::new();
    miette::NarratableReportHandler::new()
        .render_report(&mut msg, report.as_ref())
        .unwrap();
    assert_snapshot!(msg);
}

#[test]
fn test_filter_removes_task_def() {
    let repo_root_dir = TempDir::with_prefix("repo").unwrap();
    let repo_root = AbsoluteSystemPathBuf::new(repo_root_dir.path().to_str().unwrap()).unwrap();
    let package_graph = mock_package_graph(
        &repo_root,
        package_jsons! {
            repo_root,
            "app1" => ["libA"],
            "libA" => []
        },
    );
    let turbo_jsons = vec![
        (
            PackageName::Root,
            turbo_json(json!({
                "tasks": {
                    "build": { "dependsOn": ["^build"] },
                }
            })),
        ),
        (
            PackageName::from("app1"),
            turbo_json(json!({
                "extends": ["//"],
                "tasks": {
                    "app1-only": {},
                }
            })),
        ),
    ]
    .into_iter()
    .collect();
    let loader = TestTurboJsonLoader::new(turbo_jsons);
    let engine = EngineBuilder::new(&repo_root, &package_graph, &loader, false)
        .with_tasks(vec![Spanned::new(TaskName::from("app1-only"))])
        .with_workspaces(vec![PackageName::from("libA")])
        .build()
        .unwrap();
    assert_eq!(
        engine.tasks().collect::<Vec<_>>(),
        &[&TaskNode::Root],
        "only the root task node should be present"
    );
}

#[test]
fn test_path_to_root() {
    let repo_root_dir = TempDir::with_prefix("repo").unwrap();
    let repo_root = AbsoluteSystemPathBuf::new(repo_root_dir.path().to_str().unwrap()).unwrap();
    let package_graph = mock_package_graph(
        &repo_root,
        package_jsons! {
            repo_root,
            "app1" => ["libA"],
            "libA" => []
        },
    );
    let turbo_jsons = vec![(
        PackageName::Root,
        turbo_json(json!({
            "tasks": {
                "build": { "dependsOn": ["^build"] },
            }
        })),
    )]
    .into_iter()
    .collect();
    let loader = TestTurboJsonLoader::new(turbo_jsons);
    let engine = EngineBuilder::new(&repo_root, &package_graph, &loader, false);
    assert_eq!(
        engine
            .path_to_root(&TaskId::new("//", "build"))
            .unwrap()
            .as_str(),
        "."
    );
    // libA is located at packages/libA
    assert_eq!(
        engine
            .path_to_root(&TaskId::new("libA", "build"))
            .unwrap()
            .as_str(),
        "../.."
    );
}

fn stub_io_engine(
    task_definition: serde_json::Value,
    outputs: turborepo_repository::toolchain::DerivedOutputs,
    task: &str,
    pass_through_args: Vec<String>,
    requested_tasks: Vec<String>,
    global_env: Vec<String>,
) -> StubIOEngineResult {
    stub_io_engine_with_safety(
        task_definition,
        outputs,
        DerivedInputSafety::Tracked,
        task,
        pass_through_args,
        requested_tasks,
        global_env,
    )
}

fn stub_io_engine_with_safety(
    task_definition: serde_json::Value,
    outputs: turborepo_repository::toolchain::DerivedOutputs,
    input_safety: DerivedInputSafety,
    task: &str,
    pass_through_args: Vec<String>,
    requested_tasks: Vec<String>,
    global_env: Vec<String>,
) -> StubIOEngineResult {
    let repo_root_dir = TempDir::with_prefix("stub-io").unwrap();
    let repo_root = AbsoluteSystemPathBuf::new(repo_root_dir.path().to_str().unwrap()).unwrap();
    let toolchain = Arc::new(StubIOContributor {
        repo_root: repo_root.clone(),
        outputs,
        input_safety,
        environment: vec!["STUB_LAYOUT"],
    });
    let package_graph = stub_io_package_graph(&repo_root, toolchain);
    let loader = TestTurboJsonLoader::new(
        vec![(
            PackageName::Root,
            turbo_json(json!({
                "globalEnv": global_env.clone(),
                "tasks": task_definition
            })),
        )]
        .into_iter()
        .collect(),
    );
    let environments = HashMap::from([(
        turborepo_repository::task_contracts::TaskEnvironmentDomain::new("stub-io"),
        turborepo_repository::toolchain::TaskIOEnvironment::new(HashMap::from([(
            "STUB_LAYOUT".to_string(),
            "layout-value".to_string(),
        )])),
    )]);
    EngineBuilder::new(&repo_root, &package_graph, &loader, false)
        .with_tasks(Some(Spanned::new(TaskName::from(task).into_owned())))
        .with_workspaces(vec![PackageName::from("app")])
        .with_global_env(global_env)
        .with_task_io_context(pass_through_args, requested_tasks, environments)
        .build()
        .unwrap()
}

#[test]
fn test_unavailable_outputs_respect_merged_task_configuration() {
    for (definition, expected_cache, expected_outputs) in [
        (json!({ "build": {} }), false, Vec::<String>::new()),
        (json!({ "build": { "cache": true } }), true, Vec::new()),
        (json!({ "build": { "cache": false } }), false, Vec::new()),
        (
            json!({ "build": { "outputs": ["configured/**"] } }),
            true,
            vec!["configured/**".to_string()],
        ),
        (json!({ "build": { "outputs": [] } }), true, Vec::new()),
    ] {
        let engine = stub_io_engine(
            definition,
            DerivedOutputs::Unavailable,
            "build",
            Vec::new(),
            vec!["build".to_string()],
            Vec::new(),
        );
        let task = engine
            .task_definition(&TaskId::new("app", "build"))
            .unwrap();
        assert_eq!(task.cache, expected_cache);
        assert_eq!(task.outputs.inclusions, expected_outputs);
        assert!(
            task.pass_through_env
                .as_ref()
                .is_some_and(|env| env.contains(&"STUB_LAYOUT".to_string()))
        );
    }
}

#[test]
fn test_untracked_inputs_respect_only_explicit_cache_configuration() {
    for (definition, expected_cache, expected_outputs) in [
        (json!({ "build": {} }), false, Vec::<String>::new()),
        (json!({ "build": { "cache": true } }), true, Vec::new()),
        (json!({ "build": { "cache": false } }), false, Vec::new()),
        (
            json!({ "build": { "outputs": ["configured/**"] } }),
            false,
            vec!["configured/**".to_string()],
        ),
        (
            json!({ "build": { "cache": true, "outputs": ["configured/**"] } }),
            true,
            vec!["configured/**".to_string()],
        ),
    ] {
        let engine = stub_io_engine_with_safety(
            definition,
            DerivedOutputs::Resolved(Vec::new()),
            DerivedInputSafety::Untracked,
            "build",
            Vec::new(),
            vec!["build".to_string()],
            Vec::new(),
        );
        let task = engine
            .task_definition(&TaskId::new("app", "build"))
            .unwrap();
        assert_eq!(task.cache, expected_cache);
        assert_eq!(task.outputs.inclusions, expected_outputs);
    }
}

#[test]
fn test_layout_env_exclusions_disable_implicit_outputs_in_all_env_modes() {
    for env_mode in ["strict", "loose"] {
        for exclusion in ["!STUB_LAYOUT", "!STUB_*"] {
            let engine = stub_io_engine(
                json!({
                    "build": {
                        "env": [exclusion],
                        "envMode": env_mode
                    }
                }),
                DerivedOutputs::Resolved(vec!["automatic-output".to_string()]),
                "build",
                Vec::new(),
                vec!["build".to_string()],
                Vec::new(),
            );
            let task = engine
                .task_definition(&TaskId::new("app", "build"))
                .unwrap();
            assert!(!task.cache, "{env_mode} {exclusion} must fail closed");
            assert!(task.outputs.inclusions.is_empty());
            assert!(task.env.contains(&exclusion.to_string()));
            assert!(
                task.pass_through_env
                    .as_ref()
                    .is_some_and(|env| env.contains(&"STUB_LAYOUT".to_string()))
            );
        }
    }

    let engine = stub_io_engine(
        json!({ "build": { "envMode": "loose" } }),
        DerivedOutputs::Resolved(vec!["automatic-output".to_string()]),
        "build",
        Vec::new(),
        vec!["build".to_string()],
        vec!["!STUB_*".to_string()],
    );
    let task = engine
        .task_definition(&TaskId::new("app", "build"))
        .unwrap();
    assert!(!task.cache, "global env exclusions must also fail closed");
    assert!(task.outputs.inclusions.is_empty());
}

#[test]
fn test_nonconflicting_env_exclusions_keep_resolved_outputs() {
    for env_mode in ["strict", "loose"] {
        let engine = stub_io_engine(
            json!({
                "build": {
                    "env": ["!UNRELATED_*"],
                    "envMode": env_mode
                }
            }),
            DerivedOutputs::Resolved(vec!["automatic-output".to_string()]),
            "build",
            Vec::new(),
            vec!["build".to_string()],
            Vec::new(),
        );
        let task = engine
            .task_definition(&TaskId::new("app", "build"))
            .unwrap();
        assert!(task.cache);
        assert_eq!(task.outputs.inclusions, ["automatic-output"]);
    }
}

#[test_case(
    json!({ "dev": { "interruptible": true } }),
    "dev",
    "Interruptible tasks must be persistent."
    ; "interruptible task must be persistent"
)]
#[test_case(
    json!({ "build": { "inputs": [{ "mode": "dependencyOutputs" }] } }),
    "build",
    "dependencyOutputs mode was used for task \"build\", but this task has no dependency tasks to select."
    ; "dependency outputs require a dependency task to select"
)]
fn test_task_definition_validation_errors(tasks: serde_json::Value, task: &str, expected: &str) {
    let repo_root_dir = TempDir::new().unwrap();
    let repo_root = AbsoluteSystemPathBuf::try_from(repo_root_dir.path()).unwrap();
    let package_graph = mock_package_graph(
        &repo_root,
        package_jsons! {
            repo_root,
            "a" => []
        },
    );
    let loader = TestTurboJsonLoader::new(HashMap::from([(
        PackageName::Root,
        turbo_json(json!({ "tasks": tasks })),
    )]));
    let err = EngineBuilder::new(&repo_root, &package_graph, &loader, false)
        .with_workspaces(vec![PackageName::from("a")])
        .with_tasks(vec![Spanned::new(TaskName::from(task).into_owned())])
        .build()
        .unwrap_err();
    assert!(
        err.to_string().contains(expected),
        "expected {expected:?}, got {err}"
    );
}
