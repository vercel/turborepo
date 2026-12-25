use turbopath::AbsoluteSystemPath;

use super::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ErrorKind {
    CyclicExtends,
    MissingTurboJsonExtends,
    NoExtends,
    TaskNotInExtendsChain,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OutcomeKind {
    Present,
    Absent,
    Error(ErrorKind),
}

#[derive(Debug, Clone, Copy)]
enum Expected {
    Present,
    Absent,
    Error(ErrorKind, &'static str),
}

impl Expected {
    fn outcome(self) -> OutcomeKind {
        match self {
            Self::Present => OutcomeKind::Present,
            Self::Absent => OutcomeKind::Absent,
            Self::Error(kind, _) => OutcomeKind::Error(kind),
        }
    }
}

#[derive(Debug)]
struct Observation {
    outcome: OutcomeKind,
    detail: String,
}

impl Observation {
    fn present() -> Self {
        Self {
            outcome: OutcomeKind::Present,
            detail: String::new(),
        }
    }

    fn absent() -> Self {
        Self {
            outcome: OutcomeKind::Absent,
            detail: String::new(),
        }
    }

    fn error(err: &BuilderError) -> Self {
        Self {
            outcome: OutcomeKind::Error(classify_error(err)),
            detail: diagnostic_detail(err),
        }
    }
}

struct Case {
    name: &'static str,
    workspace: &'static str,
    task_name: &'static str,
    task_id: &'static str,
    files: Vec<(&'static str, serde_json::Value)>,
    existence: Expected,
    definition: Expected,
    inheritance: Expected,
    last_cache: Option<bool>,
    diverges: bool,
}

fn classify_error(err: &BuilderError) -> ErrorKind {
    match err {
        BuilderError::CyclicExtends(_) => ErrorKind::CyclicExtends,
        BuilderError::MissingTurboJsonExtends(_) => ErrorKind::MissingTurboJsonExtends,
        BuilderError::TurboJson(turborepo_turbo_json::Error::TaskNotInExtendsChain { .. }) => {
            ErrorKind::TaskNotInExtendsChain
        }
        BuilderError::TurboJson(turborepo_turbo_json::Error::NoExtends { .. }) => {
            ErrorKind::NoExtends
        }
        BuilderError::Validation { errors } => {
            if errors.iter().any(|error| {
                matches!(
                    error,
                    turborepo_config::Error::TurboJsonError(
                        turborepo_turbo_json::Error::NoExtends { .. }
                    )
                )
            }) {
                ErrorKind::NoExtends
            } else {
                ErrorKind::Other
            }
        }
        _ => ErrorKind::Other,
    }
}

fn diagnostic_detail(err: &BuilderError) -> String {
    match err {
        BuilderError::Validation { errors } => errors
            .iter()
            .map(|error| format!("{error:?}"))
            .collect::<Vec<_>>()
            .join("; "),
        _ => err.to_string(),
    }
}

fn observe_existence(
    loader: &TestTurboJsonLoader,
    workspace: &'static str,
    task_name: &'static str,
    task_id: &'static str,
) -> Observation {
    let workspace = PackageName::from(workspace);
    let task_name = TaskName::from(task_name);
    let task_id = TaskId::try_from(task_id).unwrap();
    match EngineBuilder::has_task_definition_in_run(loader, &workspace, &task_name, &task_id) {
        Ok(true) => Observation::present(),
        Ok(false) => Observation::absent(),
        Err(err) => Observation::error(&err),
    }
}

fn observe_definition(
    repo_root: &AbsoluteSystemPath,
    package_graph: &PackageGraph,
    loader: &TestTurboJsonLoader,
    task_name: &'static str,
    task_id: &'static str,
) -> (Observation, Option<bool>) {
    let task_name = TaskName::from(task_name);
    let task_id = Spanned::new(TaskId::try_from(task_id).unwrap());
    let builder =
        EngineBuilder::new(repo_root, package_graph, loader, false).do_not_validate_engine();
    match builder.task_definition_chain(loader, &task_id, &task_name) {
        Ok(definitions) => {
            let last_cache = definitions
                .last()
                .and_then(|definition| definition.cache.as_ref().map(|cache| *cache.as_inner()));
            let observation = if definitions.is_empty() {
                Observation::absent()
            } else {
                Observation::present()
            };
            (observation, last_cache)
        }
        Err(err) => (Observation::error(&err), None),
    }
}

fn observe_inheritance(
    loader: &TestTurboJsonLoader,
    workspace: &'static str,
    task_id: &'static str,
) -> Observation {
    let workspace = PackageName::from(workspace);
    let task_id = TaskId::try_from(task_id).unwrap();
    let resolver = ConfigResolver::new(ChainLoaderAdapter(loader), Validator::new());
    match resolver.task_names(&workspace, &HashSet::new()) {
        Ok(tasks) => {
            let present = tasks.iter().any(|task| {
                task.task() == task_id.task()
                    && match task.package() {
                        None => true,
                        Some(package) => package == task_id.package(),
                    }
            });
            if present {
                Observation::present()
            } else {
                Observation::absent()
            }
        }
        Err(err) => {
            let err: BuilderError = err.into();
            Observation::error(&err)
        }
    }
}

fn run_case(case: &Case) -> (Observation, Observation, Observation, Option<bool>) {
    let repo = TempDir::with_prefix("extends-walkers").unwrap();
    let repo_root = AbsoluteSystemPathBuf::new(repo.path().to_str().unwrap()).unwrap();

    let mut package_names = HashSet::new();
    for (name, _) in &case.files {
        if *name != "//" {
            package_names.insert(*name);
        }
    }
    if case.workspace != "//" {
        package_names.insert(case.workspace);
    }
    let package_jsons = package_names
        .into_iter()
        .map(|name| {
            let path = repo_root.join_components(&["packages", name, "package.json"]);
            let package_json = PackageJson {
                name: Some(Spanned::new(name.to_string())),
                dependencies: Some(Default::default()),
                ..Default::default()
            };
            (path, package_json)
        })
        .collect();
    let package_graph = mock_package_graph(&repo_root, package_jsons);

    let turbo_jsons = case
        .files
        .iter()
        .map(|(name, value)| (PackageName::from(*name), turbo_json(value.clone())))
        .collect();
    let loader = TestTurboJsonLoader::new(turbo_jsons);

    let existence = observe_existence(&loader, case.workspace, case.task_name, case.task_id);
    let (definition, last_cache) = observe_definition(
        &repo_root,
        &package_graph,
        &loader,
        case.task_name,
        case.task_id,
    );
    let inheritance = observe_inheritance(&loader, case.workspace, case.task_id);
    (existence, definition, inheritance, last_cache)
}

fn assert_observation(case: &str, walker: &str, expected: Expected, actual: &Observation) {
    assert_eq!(
        actual.outcome,
        expected.outcome(),
        "case `{case}`, {walker} walker returned {:?} ({})",
        actual.outcome,
        actual.detail
    );
    if let Expected::Error(_, mention) = expected {
        assert!(
            actual.detail.contains(mention),
            "case `{case}`, {walker} walker diagnostic {:?} did not mention {mention:?}",
            actual.detail
        );
    }
}

/// Records each walker's current answer over shared fixtures so a later
/// migration has to decide which behavior to keep before an answer changes.
#[test]
fn test_extends_walkers_table() {
    let cases = vec![
        Case {
            name: "inherits_task_from_root",
            workspace: "app",
            task_name: "build",
            task_id: "app#build",
            files: vec![
                ("//", json!({"tasks": {"build": {"cache": true}}})),
                ("app", json!({"extends": ["//"], "tasks": {}})),
            ],
            existence: Expected::Present,
            definition: Expected::Present,
            inheritance: Expected::Present,
            last_cache: Some(true),
            diverges: false,
        },
        Case {
            name: "missing_task",
            workspace: "app",
            task_name: "missing",
            task_id: "app#missing",
            files: vec![
                ("//", json!({"tasks": {"build": {"cache": true}}})),
                ("app", json!({"extends": ["//"], "tasks": {}})),
            ],
            existence: Expected::Absent,
            definition: Expected::Absent,
            inheritance: Expected::Absent,
            last_cache: None,
            diverges: false,
        },
        Case {
            name: "workspace_without_config_falls_back_to_root",
            workspace: "app",
            task_name: "build",
            task_id: "app#build",
            files: vec![("//", json!({"tasks": {"build": {}}}))],
            existence: Expected::Present,
            definition: Expected::Present,
            inheritance: Expected::Present,
            last_cache: None,
            diverges: false,
        },
        Case {
            name: "root_scoped_key_overrides_bare",
            workspace: "app",
            task_name: "build",
            task_id: "app#build",
            files: vec![
                (
                    "//",
                    json!({"tasks": {
                        "build": {"cache": true},
                        "app#build": {"cache": false}
                    }}),
                ),
                ("app", json!({"extends": ["//"], "tasks": {}})),
            ],
            existence: Expected::Present,
            definition: Expected::Present,
            inheritance: Expected::Present,
            last_cache: Some(false),
            diverges: false,
        },
        Case {
            name: "other_package_scoped_key_not_visible",
            workspace: "app",
            task_name: "build",
            task_id: "app#build",
            files: vec![
                ("//", json!({"tasks": {"other#build": {}}})),
                ("app", json!({"extends": ["//"], "tasks": {}})),
            ],
            existence: Expected::Absent,
            definition: Expected::Absent,
            inheritance: Expected::Absent,
            last_cache: None,
            diverges: false,
        },
        Case {
            name: "bare_name_only_checked_for_root_or_own_package",
            workspace: "b",
            task_name: "c#build",
            task_id: "c#build",
            files: vec![
                ("//", json!({"tasks": {}})),
                ("shared", json!({"extends": ["//"], "tasks": {"build": {}}})),
                ("b", json!({"extends": ["//", "shared"], "tasks": {}})),
                ("c", json!({"extends": ["//", "shared"], "tasks": {}})),
            ],
            existence: Expected::Absent,
            definition: Expected::Present,
            inheritance: Expected::Present,
            last_cache: None,
            diverges: true,
        },
        Case {
            name: "cycle_between_packages",
            workspace: "pkg-a",
            task_name: "task-b",
            task_id: "pkg-a#task-b",
            files: vec![
                ("//", json!({"tasks": {"root-task": {}}})),
                (
                    "pkg-a",
                    json!({"extends": ["//", "pkg-b"], "tasks": {"task-a": {}}}),
                ),
                (
                    "pkg-b",
                    json!({"extends": ["//", "pkg-a"], "tasks": {"task-b": {}}}),
                ),
            ],
            existence: Expected::Error(ErrorKind::CyclicExtends, "pkg-a -> pkg-b -> pkg-a"),
            definition: Expected::Error(ErrorKind::CyclicExtends, "pkg-a -> pkg-b -> pkg-a"),
            inheritance: Expected::Error(ErrorKind::CyclicExtends, "pkg-a -> pkg-b -> pkg-a"),
            last_cache: None,
            diverges: false,
        },
        Case {
            name: "missing_extends_target",
            workspace: "app",
            task_name: "build",
            task_id: "app#build",
            files: vec![
                ("//", json!({"tasks": {"build": {}}})),
                (
                    "app",
                    json!({"extends": ["//", "missing-config"], "tasks": {}}),
                ),
            ],
            existence: Expected::Error(ErrorKind::MissingTurboJsonExtends, "missing-config"),
            definition: Expected::Error(ErrorKind::MissingTurboJsonExtends, "missing-config"),
            inheritance: Expected::Error(ErrorKind::MissingTurboJsonExtends, "missing-config"),
            last_cache: None,
            diverges: false,
        },
        Case {
            name: "package_config_without_extends",
            workspace: "app",
            task_name: "build",
            task_id: "app#build",
            files: vec![
                ("//", json!({"tasks": {"build": {}}})),
                ("app", json!({"extends": [], "tasks": {}})),
            ],
            existence: Expected::Error(ErrorKind::NoExtends, "NoExtends"),
            definition: Expected::Error(ErrorKind::NoExtends, "NoExtends"),
            inheritance: Expected::Error(ErrorKind::NoExtends, "NoExtends"),
            last_cache: None,
            diverges: false,
        },
        Case {
            name: "extends_false_without_inherited_task",
            workspace: "app",
            task_name: "missing",
            task_id: "app#missing",
            files: vec![
                ("//", json!({"tasks": {"build": {}}})),
                (
                    "app",
                    json!({"extends": ["//"], "tasks": {"missing": {"extends": false}}}),
                ),
            ],
            existence: Expected::Absent,
            definition: Expected::Absent,
            inheritance: Expected::Error(ErrorKind::TaskNotInExtendsChain, "missing"),
            last_cache: None,
            diverges: true,
        },
        Case {
            name: "extends_false_excludes_inherited_task",
            workspace: "app",
            task_name: "lint",
            task_id: "app#lint",
            files: vec![
                ("//", json!({"tasks": {"build": {}, "lint": {}}})),
                (
                    "app",
                    json!({"extends": ["//"], "tasks": {"lint": {"extends": false}}}),
                ),
            ],
            existence: Expected::Absent,
            definition: Expected::Absent,
            inheritance: Expected::Absent,
            last_cache: None,
            diverges: false,
        },
        Case {
            name: "extends_false_with_config_is_fresh",
            workspace: "app",
            task_name: "build",
            task_id: "app#build",
            files: vec![
                ("//", json!({"tasks": {"build": {"cache": true}}})),
                (
                    "app",
                    json!({"extends": ["//"], "tasks": {
                        "build": {"extends": false, "cache": false}
                    }}),
                ),
            ],
            existence: Expected::Present,
            definition: Expected::Present,
            inheritance: Expected::Present,
            last_cache: Some(false),
            diverges: false,
        },
        Case {
            name: "multiple_extends_later_entry_wins_definition",
            workspace: "app",
            task_name: "build",
            task_id: "app#build",
            files: vec![
                ("//", json!({"tasks": {"build": {"cache": true}}})),
                (
                    "base1",
                    json!({"extends": ["//"], "tasks": {"build": {"cache": true}}}),
                ),
                (
                    "base2",
                    json!({"extends": ["//"], "tasks": {"build": {"cache": false}}}),
                ),
                (
                    "app",
                    json!({"extends": ["//", "base1", "base2"], "tasks": {}}),
                ),
            ],
            existence: Expected::Present,
            definition: Expected::Present,
            inheritance: Expected::Present,
            last_cache: Some(false),
            diverges: false,
        },
    ];

    for case in cases {
        let (existence, definition, inheritance, last_cache) = run_case(&case);
        assert_observation(case.name, "existence", case.existence, &existence);
        assert_observation(case.name, "definition", case.definition, &definition);
        assert_observation(case.name, "inheritance", case.inheritance, &inheritance);
        if let Some(expected_cache) = case.last_cache {
            assert_eq!(
                last_cache,
                Some(expected_cache),
                "case `{}` definition walker cache precedence",
                case.name
            );
        }
        let differs =
            existence.outcome != definition.outcome || definition.outcome != inheritance.outcome;
        assert_eq!(
            differs, case.diverges,
            "case `{}` divergence record changed: existence={:?}, definition={:?}, \
             inheritance={:?}",
            case.name, existence.outcome, definition.outcome, inheritance.outcome
        );
    }
}
