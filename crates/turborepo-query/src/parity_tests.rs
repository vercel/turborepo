use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    sync::Arc,
};

use serde_json::Value;
use turbopath::AbsoluteSystemPath;
use turborepo_query_api::{
    AffectedPackagesError, BoundariesFuture, Error, QueryPackage, QueryPackageDetail, QueryRun,
    QueryTaskId, SCHEMA_QUERY, TaskHashesFuture,
};
use turborepo_repository::{
    change_mapper::PackageInclusionReason,
    discovery::{DiscoveryResponse, WorkspaceData},
    package_graph::{PackageGraph, PackageName},
    package_json::PackageJson,
    package_manager::JsPackageManager,
    test_support::StaticPackageDiscovery,
};
use turborepo_run_context::Workspace;
use turborepo_scm::SCM;
use turborepo_style::ColorConfig;
use turborepo_turbo_json::{TurboJson, TurboJsonLoader};
use turborepo_types::{TaskCommandOverride, TaskDefinition, TaskInputChanges};

use crate::{
    execute_query,
    graphql::{parser, schema},
    list_packages, package_details,
};

#[derive(Debug, Clone, Eq, PartialEq)]
struct NormalizedPackage {
    name: String,
    path: String,
}

#[derive(Debug, Clone, Eq, PartialEq)]
struct NormalizedTask {
    name: String,
    full_name: String,
    command: Option<String>,
}

#[derive(Debug, Clone, Eq, PartialEq)]
struct NormalizedPackageDetail {
    name: String,
    path: String,
    tasks: Vec<NormalizedTask>,
    all_dependencies: Vec<String>,
    all_dependents: Vec<String>,
}

#[derive(Debug, Clone, Eq, PartialEq)]
struct NormalizedPackageRelationships {
    direct_dependencies: Vec<String>,
    indirect_dependencies: Vec<String>,
    all_dependencies: Vec<String>,
    direct_dependents: Vec<String>,
    indirect_dependents: Vec<String>,
    all_dependents: Vec<String>,
}

#[derive(Debug, Clone, Eq, PartialEq, Ord, PartialOrd)]
struct NormalizedWorkspaceTask {
    package: String,
    name: String,
    full_name: String,
    command: Option<String>,
}

struct ParityRun {
    workspace: Workspace,
    tasks: BTreeMap<QueryTaskId, TaskDefinition>,
}

impl QueryRun for ParityRun {
    fn workspace(&self) -> &Workspace {
        &self.workspace
    }

    fn package_tags(&self, _package: &PackageName) -> Vec<String> {
        Vec::new()
    }

    fn task_ids(&self) -> Vec<QueryTaskId> {
        self.tasks.keys().cloned().collect()
    }

    fn task_ids_for_package(&self, package: &str) -> Vec<QueryTaskId> {
        self.tasks
            .keys()
            .filter(|id| id.package == package)
            .cloned()
            .collect()
    }

    fn task_definition(&self, task_id: &QueryTaskId) -> Option<&TaskDefinition> {
        self.tasks.get(task_id)
    }

    fn task_dependencies(&self, _task_id: &QueryTaskId) -> Vec<QueryTaskId> {
        unreachable!("task-graph traversal belongs to TaskPlan's QueryRun adapter in turborepo-run")
    }

    fn task_dependents(&self, _task_id: &QueryTaskId) -> Vec<QueryTaskId> {
        unreachable!("task-graph traversal belongs to TaskPlan's QueryRun adapter in turborepo-run")
    }

    fn transitive_task_dependencies(&self, _task_id: &QueryTaskId) -> Vec<QueryTaskId> {
        unreachable!("task-graph traversal belongs to TaskPlan's QueryRun adapter in turborepo-run")
    }

    fn transitive_task_dependents(&self, _task_id: &QueryTaskId) -> Vec<QueryTaskId> {
        unreachable!("task-graph traversal belongs to TaskPlan's QueryRun adapter in turborepo-run")
    }

    fn collect_task_dependencies(&self, _task_ids: &HashSet<QueryTaskId>) -> HashSet<QueryTaskId> {
        unreachable!("task-graph traversal belongs to TaskPlan's QueryRun adapter in turborepo-run")
    }

    fn collect_task_dependents(&self, _task_ids: &HashSet<QueryTaskId>) -> HashSet<QueryTaskId> {
        unreachable!("task-graph traversal belongs to TaskPlan's QueryRun adapter in turborepo-run")
    }

    fn calculate_affected_packages(
        &self,
        _base: Option<String>,
        _head: Option<String>,
    ) -> Result<HashMap<PackageName, PackageInclusionReason>, AffectedPackagesError> {
        unreachable!("affected execution is tested by its dedicated suites")
    }

    fn changed_files(
        &self,
        _base: Option<&str>,
        _head: Option<&str>,
    ) -> Result<TaskInputChanges, AffectedPackagesError> {
        unreachable!("affected execution is tested by its dedicated suites")
    }

    fn match_tasks_against_changed_files(
        &self,
        _changed_files: &TaskInputChanges,
    ) -> Result<HashMap<QueryTaskId, String>, AffectedPackagesError> {
        unreachable!("affected execution is tested by its dedicated suites")
    }

    fn task_hashes(&self) -> TaskHashesFuture<'_> {
        Box::pin(std::future::ready(Ok(Arc::new(HashMap::new()))))
    }

    fn check_boundaries(&self, _show_progress: bool) -> BoundariesFuture<'_> {
        Box::pin(std::future::ready(Ok(Vec::new())))
    }
}

async fn build_diamond_graph(root: &AbsoluteSystemPath) -> PackageGraph {
    let entries = [
        (
            root.join_components(&["apps", "web", "package.json"]),
            serde_json::json!({
                "name": "web",
                "dependencies": { "ui": "*", "utils": "*" },
                "scripts": {
                    "build": "echo web build",
                    "test": "echo web test",
                    "optout": "echo ignored"
                }
            }),
        ),
        (
            root.join_components(&["packages", "ui", "package.json"]),
            serde_json::json!({
                "name": "ui",
                "dependencies": { "core": "*" },
                "scripts": { "build": "echo ui build" }
            }),
        ),
        (
            root.join_components(&["packages", "utils", "package.json"]),
            serde_json::json!({
                "name": "utils",
                "dependencies": { "core": "*" },
                "scripts": { "build": "echo utils build" }
            }),
        ),
        (
            root.join_components(&["packages", "core", "package.json"]),
            serde_json::json!({
                "name": "core",
                "scripts": { "build": "echo core build" }
            }),
        ),
        (
            root.join_components(&["apps", "docs", "package.json"]),
            serde_json::json!({
                "name": "docs"
            }),
        ),
    ];

    let workspaces = entries
        .iter()
        .map(|(path, _)| WorkspaceData::new(path.clone(), None).unwrap())
        .collect();
    let discovery = StaticPackageDiscovery::from(DiscoveryResponse {
        package_manager: JsPackageManager::npm(),
        workspaces,
    });
    let manifests: HashMap<_, _> = entries
        .into_iter()
        .map(|(path, value)| (path, PackageJson::from_value(value).unwrap()))
        .collect();
    let root_manifest = PackageJson::from_value(serde_json::json!({
        "name": "root",
        "scripts": { "lint": "echo root lint" }
    }))
    .unwrap();

    turborepo_javascript::graph_builder(root, root_manifest)
        .with_package_discovery(discovery)
        .with_package_json_loader(move |path: &AbsoluteSystemPath| {
            manifests.get(path).cloned().ok_or_else(|| {
                turborepo_repository::package_json::Error::Io {
                    operation: "parity_manifest_loader",
                    source: std::io::Error::new(
                        std::io::ErrorKind::NotFound,
                        format!("missing manifest for {path}"),
                    ),
                }
            })
        })
        .without_external_dependencies()
        .build()
        .await
        .unwrap()
}

fn build_diamond_tasks() -> BTreeMap<QueryTaskId, TaskDefinition> {
    BTreeMap::from([
        (QueryTaskId::new("//", "lint"), TaskDefinition::default()),
        (QueryTaskId::new("web", "build"), TaskDefinition::default()),
        (QueryTaskId::new("web", "test"), TaskDefinition::default()),
        (QueryTaskId::new("web", "check"), TaskDefinition::default()),
        (
            QueryTaskId::new("web", "local-command"),
            TaskDefinition {
                command: Some(TaskCommandOverride::Argv(vec![
                    "echo".to_string(),
                    "local".to_string(),
                ])),
                ..Default::default()
            },
        ),
        (
            QueryTaskId::new("web", "optout"),
            TaskDefinition {
                command: Some(TaskCommandOverride::OptOut),
                ..Default::default()
            },
        ),
        (
            QueryTaskId::new("web", "all"),
            TaskDefinition {
                command: Some(TaskCommandOverride::Aggregate),
                ..Default::default()
            },
        ),
        (QueryTaskId::new("ui", "build"), TaskDefinition::default()),
        (
            QueryTaskId::new("utils", "build"),
            TaskDefinition::default(),
        ),
        (QueryTaskId::new("core", "build"), TaskDefinition::default()),
    ])
}

async fn make_parity_run(root: &AbsoluteSystemPath) -> Arc<ParityRun> {
    let graph = Arc::new(build_diamond_graph(root).await);
    let root_turbo_json = TurboJson::default();
    let workspace = Workspace {
        repo_root: root.to_owned(),
        color_config: ColorConfig::new(true),
        version: "test",
        scm: SCM::new(root),
        pkg_dep_graph: graph,
        turbo_json_loader: TurboJsonLoader::noop(HashMap::from([(
            PackageName::Root,
            root_turbo_json.clone(),
        )])),
        root_turbo_json,
    };
    Arc::new(ParityRun {
        workspace,
        tasks: build_diamond_tasks(),
    })
}

async fn execute_valid_graphql(
    run: Arc<dyn QueryRun>,
    query: &str,
    variables: Option<&str>,
) -> Value {
    let doc = parser::parse(query).expect("parity query should parse");
    let validation_errors = schema::validate(&doc, schema::schema_data());
    assert!(
        validation_errors.is_empty(),
        "parity query failed schema validation: {validation_errors:?}\nquery:\n{query}"
    );
    let result = execute_query(run, query, variables).await.unwrap();
    assert!(
        result.errors.is_empty(),
        "unexpected GraphQL errors: {}",
        result.result_json
    );
    serde_json::from_str(&result.result_json).unwrap()
}

fn required_nullable_string(value: &Value, field: &str) -> Option<String> {
    let obj = value
        .as_object()
        .unwrap_or_else(|| panic!("expected JSON object when reading `{field}`, got: {value}"));
    let field_value = obj
        .get(field)
        .unwrap_or_else(|| panic!("missing required field `{field}` in JSON object: {value}"));
    match field_value {
        Value::String(text) => Some(text.clone()),
        Value::Null => None,
        other => panic!(
            "expected string or null for field `{field}`, got {other} in JSON object: {value}"
        ),
    }
}

fn strings_from_items(value: &Value, key: &str) -> Vec<String> {
    let items = value["items"].as_array().unwrap();
    assert_eq!(value["length"].as_u64().unwrap() as usize, items.len());
    items
        .iter()
        .map(|item| item[key].as_str().unwrap().to_string())
        .collect()
}

fn normalize_typed_packages(packages: Vec<QueryPackage>) -> Vec<NormalizedPackage> {
    packages
        .into_iter()
        .map(|pkg| NormalizedPackage {
            name: pkg.name,
            path: pkg.path,
        })
        .collect()
}

fn normalize_graphql_packages(value: &Value) -> Vec<NormalizedPackage> {
    let items = value["items"].as_array().unwrap();
    assert_eq!(value["length"].as_u64().unwrap() as usize, items.len());
    items
        .iter()
        .map(|item| NormalizedPackage {
            name: item["name"].as_str().unwrap().to_string(),
            path: item["path"].as_str().unwrap().to_string(),
        })
        .collect()
}

fn normalize_typed_detail(detail: QueryPackageDetail) -> NormalizedPackageDetail {
    let pkg_name = detail.name.clone();
    let tasks = detail
        .tasks
        .into_iter()
        .map(|task| {
            let full_name = QueryTaskId::new(pkg_name.as_str(), task.name.as_str()).full_name();
            NormalizedTask {
                name: task.name,
                full_name,
                command: task.command,
            }
        })
        .collect();
    NormalizedPackageDetail {
        name: detail.name,
        path: detail.path,
        tasks,
        all_dependencies: detail.all_dependencies,
        all_dependents: detail.all_dependents,
    }
}

fn normalize_graphql_detail(value: &Value) -> NormalizedPackageDetail {
    let task_items = value["tasks"]["items"].as_array().unwrap();
    assert_eq!(
        value["tasks"]["length"].as_u64().unwrap() as usize,
        task_items.len()
    );
    let tasks = task_items
        .iter()
        .map(|task| {
            let _ = required_nullable_string(task, "script");
            NormalizedTask {
                name: task["name"].as_str().unwrap().to_string(),
                full_name: task["fullName"].as_str().unwrap().to_string(),
                command: required_nullable_string(task, "command"),
            }
        })
        .collect();
    NormalizedPackageDetail {
        name: value["name"].as_str().unwrap().to_string(),
        path: value["path"].as_str().unwrap().to_string(),
        tasks,
        all_dependencies: strings_from_items(&value["allDependencies"], "name"),
        all_dependents: strings_from_items(&value["allDependents"], "name"),
    }
}

#[tokio::test]
async fn package_listing_and_detail_parity_match_independent_expectations() {
    let tmp = tempfile::tempdir().unwrap();
    let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
    let run = make_parity_run(root).await;

    let expected_packages = vec![
        NormalizedPackage {
            name: "//".to_string(),
            path: "".to_string(),
        },
        NormalizedPackage {
            name: "core".to_string(),
            path: "packages/core".to_string(),
        },
        NormalizedPackage {
            name: "docs".to_string(),
            path: "apps/docs".to_string(),
        },
        NormalizedPackage {
            name: "ui".to_string(),
            path: "packages/ui".to_string(),
        },
        NormalizedPackage {
            name: "utils".to_string(),
            path: "packages/utils".to_string(),
        },
        NormalizedPackage {
            name: "web".to_string(),
            path: "apps/web".to_string(),
        },
    ];

    let typed_packages = normalize_typed_packages(list_packages(run.clone()).unwrap());
    let gql_packages_response = execute_valid_graphql(
        run.clone(),
        "{ packages { length items { name path } } }",
        None,
    )
    .await;
    let gql_packages = normalize_graphql_packages(&gql_packages_response["data"]["packages"]);

    assert_eq!(typed_packages, expected_packages);
    assert_eq!(gql_packages, expected_packages);

    let requested = ["ui", "web", "ui", "docs", "//"];
    let typed_details: Vec<_> = package_details(
        run.clone(),
        requested.iter().map(|name| (*name).to_string()).collect(),
    )
    .unwrap()
    .into_iter()
    .map(normalize_typed_detail)
    .collect();

    let detail_query = r#"query {
        p0: package(name: "ui") { ...Detail }
        p1: package(name: "web") { ...Detail }
        p2: package(name: "ui") { ...Detail }
        p3: package(name: "docs") { ...Detail }
        p4: package(name: "//") { ...Detail }
    }
    fragment Detail on Package {
        name
        path
        tasks { length items { name fullName command script } }
        allDependencies { length items { name } }
        allDependents { length items { name } }
    }"#;
    let gql_details_response = execute_valid_graphql(run.clone(), detail_query, None).await;
    let gql_details: Vec<_> = (0..requested.len())
        .map(|idx| normalize_graphql_detail(&gql_details_response["data"][format!("p{idx}")]))
        .collect();

    let ui_detail = NormalizedPackageDetail {
        name: "ui".to_string(),
        path: "packages/ui".to_string(),
        tasks: vec![NormalizedTask {
            name: "build".to_string(),
            full_name: "ui#build".to_string(),
            command: Some("echo ui build".to_string()),
        }],
        all_dependencies: vec!["core".to_string()],
        all_dependents: vec!["web".to_string()],
    };
    let expected_details = vec![
        ui_detail.clone(),
        NormalizedPackageDetail {
            name: "web".to_string(),
            path: "apps/web".to_string(),
            tasks: vec![
                NormalizedTask {
                    name: "all".to_string(),
                    full_name: "web#all".to_string(),
                    command: None,
                },
                NormalizedTask {
                    name: "build".to_string(),
                    full_name: "web#build".to_string(),
                    command: Some("echo web build".to_string()),
                },
                NormalizedTask {
                    name: "check".to_string(),
                    full_name: "web#check".to_string(),
                    command: None,
                },
                NormalizedTask {
                    name: "local-command".to_string(),
                    full_name: "web#local-command".to_string(),
                    command: Some("echo local".to_string()),
                },
                NormalizedTask {
                    name: "optout".to_string(),
                    full_name: "web#optout".to_string(),
                    command: None,
                },
                NormalizedTask {
                    name: "test".to_string(),
                    full_name: "web#test".to_string(),
                    command: Some("echo web test".to_string()),
                },
            ],
            all_dependencies: vec!["core".to_string(), "ui".to_string(), "utils".to_string()],
            all_dependents: vec![],
        },
        ui_detail,
        NormalizedPackageDetail {
            name: "docs".to_string(),
            path: "apps/docs".to_string(),
            tasks: vec![],
            all_dependencies: vec![],
            all_dependents: vec![],
        },
        NormalizedPackageDetail {
            name: "//".to_string(),
            path: "".to_string(),
            tasks: vec![NormalizedTask {
                name: "lint".to_string(),
                full_name: "//#lint".to_string(),
                command: Some("echo root lint".to_string()),
            }],
            all_dependencies: vec![],
            all_dependents: vec![],
        },
    ];

    assert_eq!(typed_details, expected_details);
    assert_eq!(gql_details, expected_details);

    // GraphQL `script` keeps manifest scripts distinct from resolved `command`
    // (scriptless engine tasks have `script: null`; OptOut keeps its manifest
    // script while resolving `command: null`).
    let web_scripts: BTreeMap<String, Option<String>> = gql_details_response["data"]["p1"]["tasks"]
        ["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|task| {
            (
                task["name"].as_str().unwrap().to_string(),
                required_nullable_string(task, "script"),
            )
        })
        .collect();
    assert_eq!(
        web_scripts,
        BTreeMap::from([
            ("all".to_string(), None),
            ("build".to_string(), Some("echo web build".to_string())),
            ("check".to_string(), None),
            ("local-command".to_string(), None),
            ("optout".to_string(), Some("echo ignored".to_string())),
            ("test".to_string(), Some("echo web test".to_string())),
        ])
    );

    // Missing package fails on the first unknown name in both typed and GraphQL.
    let typed_err = package_details(
        run.clone(),
        vec!["web".to_string(), "missing".to_string(), "ui".to_string()],
    )
    .unwrap_err();
    assert!(matches!(
        typed_err,
        Error::PackageNotFound(ref name) if name.as_ref() == "missing"
    ));

    let gql_missing = execute_query(
        run,
        r#"{ p0: package(name: "web") { name } p1: package(name: "missing") { name } }"#,
        None,
    )
    .await
    .unwrap();
    let gql_missing_json: Value = serde_json::from_str(&gql_missing.result_json).unwrap();
    assert_eq!(
        gql_missing_json.as_object().unwrap().get("data"),
        Some(&Value::Null)
    );
    assert_eq!(gql_missing.errors.len(), 1);
    assert_eq!(gql_missing.errors[0].message, typed_err.to_string());
}

#[tokio::test]
async fn package_relationships_and_task_identity_parity_match_independent_expectations() {
    let tmp = tempfile::tempdir().unwrap();
    let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
    let run = make_parity_run(root).await;

    let expected_pkg_rels = BTreeMap::from([
        (
            "//".to_string(),
            NormalizedPackageRelationships {
                direct_dependencies: vec![],
                indirect_dependencies: vec![],
                all_dependencies: vec![],
                direct_dependents: vec![],
                indirect_dependents: vec![],
                all_dependents: vec![],
            },
        ),
        (
            "core".to_string(),
            NormalizedPackageRelationships {
                direct_dependencies: vec![],
                indirect_dependencies: vec![],
                all_dependencies: vec![],
                direct_dependents: vec!["ui".to_string(), "utils".to_string()],
                indirect_dependents: vec!["web".to_string()],
                all_dependents: vec!["ui".to_string(), "utils".to_string(), "web".to_string()],
            },
        ),
        (
            "docs".to_string(),
            NormalizedPackageRelationships {
                direct_dependencies: vec![],
                indirect_dependencies: vec![],
                all_dependencies: vec![],
                direct_dependents: vec![],
                indirect_dependents: vec![],
                all_dependents: vec![],
            },
        ),
        (
            "ui".to_string(),
            NormalizedPackageRelationships {
                direct_dependencies: vec!["core".to_string()],
                indirect_dependencies: vec![],
                all_dependencies: vec!["core".to_string()],
                direct_dependents: vec!["web".to_string()],
                indirect_dependents: vec![],
                all_dependents: vec!["web".to_string()],
            },
        ),
        (
            "utils".to_string(),
            NormalizedPackageRelationships {
                direct_dependencies: vec!["core".to_string()],
                indirect_dependencies: vec![],
                all_dependencies: vec!["core".to_string()],
                direct_dependents: vec!["web".to_string()],
                indirect_dependents: vec![],
                all_dependents: vec!["web".to_string()],
            },
        ),
        (
            "web".to_string(),
            NormalizedPackageRelationships {
                direct_dependencies: vec!["ui".to_string(), "utils".to_string()],
                indirect_dependencies: vec!["core".to_string()],
                all_dependencies: vec!["core".to_string(), "ui".to_string(), "utils".to_string()],
                direct_dependents: vec![],
                indirect_dependents: vec![],
                all_dependents: vec![],
            },
        ),
    ]);

    let all_names: Vec<String> = expected_pkg_rels.keys().cloned().collect();
    let typed_details = package_details(run.clone(), all_names).unwrap();

    let gql_rels = execute_valid_graphql(
        run.clone(),
        r#"{
            packages {
                length
                items {
                    name
                    tasks { length items { name fullName command } }
                    directDependencies { length items { name } }
                    indirectDependencies { length items { name } }
                    allDependencies { length items { name } }
                    directDependents { length items { name } }
                    indirectDependents { length items { name } }
                    allDependents { length items { name } }
                }
            }
            tasks {
                length
                items {
                    name
                    fullName
                    package { name }
                    command
                }
            }
        }"#,
        None,
    )
    .await;

    let gql_pkg_items = gql_rels["data"]["packages"]["items"].as_array().unwrap();
    assert_eq!(
        gql_rels["data"]["packages"]["length"].as_u64().unwrap() as usize,
        gql_pkg_items.len()
    );
    let gql_pkg_rels: BTreeMap<String, NormalizedPackageRelationships> = gql_pkg_items
        .iter()
        .map(|item| {
            let name = item["name"].as_str().unwrap().to_string();
            let rel = NormalizedPackageRelationships {
                direct_dependencies: strings_from_items(&item["directDependencies"], "name"),
                indirect_dependencies: strings_from_items(&item["indirectDependencies"], "name"),
                all_dependencies: strings_from_items(&item["allDependencies"], "name"),
                direct_dependents: strings_from_items(&item["directDependents"], "name"),
                indirect_dependents: strings_from_items(&item["indirectDependents"], "name"),
                all_dependents: strings_from_items(&item["allDependents"], "name"),
            };
            (name, rel)
        })
        .collect();
    assert_eq!(gql_pkg_rels.len(), gql_pkg_items.len());

    // Compare typed details and complete GraphQL relationships independently
    // against expectations.
    assert_eq!(typed_details.len(), expected_pkg_rels.len());
    for (typed_detail, (expected_name, expected_rel)) in
        typed_details.iter().zip(expected_pkg_rels.iter())
    {
        assert_eq!(&typed_detail.name, expected_name);
        assert_eq!(
            typed_detail.all_dependencies, expected_rel.all_dependencies,
            "typed all_dependencies mismatch for {expected_name}"
        );
        assert_eq!(
            typed_detail.all_dependents, expected_rel.all_dependents,
            "typed all_dependents mismatch for {expected_name}"
        );
    }

    assert_eq!(
        gql_pkg_rels, expected_pkg_rels,
        "GraphQL package relationships mismatch"
    );
    for (pkg_name, actual_gql) in &gql_pkg_rels {
        // Relationship partition invariant: direct and indirect are disjoint and union
        // to all.
        let direct_deps: BTreeSet<_> = actual_gql.direct_dependencies.iter().collect();
        let indirect_deps: BTreeSet<_> = actual_gql.indirect_dependencies.iter().collect();
        let all_deps: BTreeSet<_> = actual_gql.all_dependencies.iter().collect();
        assert!(
            direct_deps.is_disjoint(&indirect_deps),
            "dependency sets overlap for {pkg_name}"
        );
        assert_eq!(&direct_deps | &indirect_deps, all_deps);

        let direct_rdeps: BTreeSet<_> = actual_gql.direct_dependents.iter().collect();
        let indirect_rdeps: BTreeSet<_> = actual_gql.indirect_dependents.iter().collect();
        let all_rdeps: BTreeSet<_> = actual_gql.all_dependents.iter().collect();
        assert!(
            direct_rdeps.is_disjoint(&indirect_rdeps),
            "dependent sets overlap for {pkg_name}"
        );
        assert_eq!(&direct_rdeps | &indirect_rdeps, all_rdeps);
    }

    let expected_workspace_tasks = vec![
        NormalizedWorkspaceTask {
            package: "//".to_string(),
            name: "lint".to_string(),
            full_name: "//#lint".to_string(),
            command: Some("echo root lint".to_string()),
        },
        NormalizedWorkspaceTask {
            package: "core".to_string(),
            name: "build".to_string(),
            full_name: "core#build".to_string(),
            command: Some("echo core build".to_string()),
        },
        NormalizedWorkspaceTask {
            package: "ui".to_string(),
            name: "build".to_string(),
            full_name: "ui#build".to_string(),
            command: Some("echo ui build".to_string()),
        },
        NormalizedWorkspaceTask {
            package: "utils".to_string(),
            name: "build".to_string(),
            full_name: "utils#build".to_string(),
            command: Some("echo utils build".to_string()),
        },
        NormalizedWorkspaceTask {
            package: "web".to_string(),
            name: "all".to_string(),
            full_name: "web#all".to_string(),
            command: None,
        },
        NormalizedWorkspaceTask {
            package: "web".to_string(),
            name: "build".to_string(),
            full_name: "web#build".to_string(),
            command: Some("echo web build".to_string()),
        },
        NormalizedWorkspaceTask {
            package: "web".to_string(),
            name: "check".to_string(),
            full_name: "web#check".to_string(),
            command: None,
        },
        NormalizedWorkspaceTask {
            package: "web".to_string(),
            name: "local-command".to_string(),
            full_name: "web#local-command".to_string(),
            command: Some("echo local".to_string()),
        },
        NormalizedWorkspaceTask {
            package: "web".to_string(),
            name: "optout".to_string(),
            full_name: "web#optout".to_string(),
            command: None,
        },
        NormalizedWorkspaceTask {
            package: "web".to_string(),
            name: "test".to_string(),
            full_name: "web#test".to_string(),
            command: Some("echo web test".to_string()),
        },
    ];

    let mut typed_workspace_tasks: Vec<NormalizedWorkspaceTask> = typed_details
        .iter()
        .flat_map(|detail| {
            detail.tasks.iter().map(|task| NormalizedWorkspaceTask {
                package: detail.name.clone(),
                name: task.name.clone(),
                full_name: QueryTaskId::new(detail.name.as_str(), task.name.as_str()).full_name(),
                command: task.command.clone(),
            })
        })
        .collect();
    typed_workspace_tasks.sort();

    let mut gql_package_tasks: Vec<NormalizedWorkspaceTask> = gql_pkg_items
        .iter()
        .flat_map(|pkg| {
            let pkg_name = pkg["name"].as_str().unwrap().to_string();
            let task_items = pkg["tasks"]["items"].as_array().unwrap();
            assert_eq!(
                pkg["tasks"]["length"].as_u64().unwrap() as usize,
                task_items.len()
            );
            task_items.iter().map(move |task| NormalizedWorkspaceTask {
                package: pkg_name.clone(),
                name: task["name"].as_str().unwrap().to_string(),
                full_name: task["fullName"].as_str().unwrap().to_string(),
                command: required_nullable_string(task, "command"),
            })
        })
        .collect();
    gql_package_tasks.sort();

    let gql_root_task_items = gql_rels["data"]["tasks"]["items"].as_array().unwrap();
    assert_eq!(
        gql_rels["data"]["tasks"]["length"].as_u64().unwrap() as usize,
        gql_root_task_items.len()
    );
    let mut gql_root_tasks: Vec<NormalizedWorkspaceTask> = gql_root_task_items
        .iter()
        .map(|item| NormalizedWorkspaceTask {
            package: item["package"]["name"].as_str().unwrap().to_string(),
            name: item["name"].as_str().unwrap().to_string(),
            full_name: item["fullName"].as_str().unwrap().to_string(),
            command: required_nullable_string(item, "command"),
        })
        .collect();
    gql_root_tasks.sort();

    assert_eq!(
        typed_workspace_tasks, expected_workspace_tasks,
        "typed package_details task inventory mismatch"
    );
    assert_eq!(
        gql_package_tasks, expected_workspace_tasks,
        "GraphQL packages.tasks inventory mismatch"
    );
    assert_eq!(
        gql_root_tasks, expected_workspace_tasks,
        "GraphQL root tasks inventory mismatch"
    );
}

#[tokio::test]
async fn schema_introspection_covers_typed_and_graphql_parity_contracts() {
    let tmp = tempfile::tempdir().unwrap();
    let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
    let run = make_parity_run(root).await;

    let introspection = execute_valid_graphql(run, SCHEMA_QUERY, None).await;
    let schema_obj = &introspection["data"]["__schema"];
    assert_eq!(schema_obj["queryType"]["name"], "RepositoryQuery");

    let types: HashMap<&str, &Value> = schema_obj["types"]
        .as_array()
        .unwrap()
        .iter()
        .map(|ty| (ty["name"].as_str().unwrap(), ty))
        .collect();

    let field_names = |type_name: &str| -> BTreeSet<&str> {
        types[type_name]["fields"]
            .as_array()
            .unwrap()
            .iter()
            .map(|field| field["name"].as_str().unwrap())
            .collect()
    };
    let field_args = |type_name: &str, field_name: &str| -> BTreeSet<&str> {
        let field = types[type_name]["fields"]
            .as_array()
            .unwrap()
            .iter()
            .find(|field| field["name"] == field_name)
            .unwrap();
        field["args"]
            .as_array()
            .unwrap()
            .iter()
            .map(|arg| arg["name"].as_str().unwrap())
            .collect()
    };
    let union_members = |type_name: &str| -> BTreeSet<&str> {
        types[type_name]["possibleTypes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|member| member["name"].as_str().unwrap())
            .collect()
    };

    for required_root_field in [
        "packages",
        "package",
        "tasks",
        "packageGraph",
        "affectedPackages",
        "affectedTasks",
    ] {
        assert!(
            field_names("RepositoryQuery").contains(required_root_field),
            "missing root query field `{required_root_field}`"
        );
    }
    assert_eq!(
        field_args("RepositoryQuery", "package"),
        BTreeSet::from(["name"])
    );
    assert_eq!(
        field_args("RepositoryQuery", "affectedPackages"),
        BTreeSet::from(["base", "head", "filter"])
    );
    assert_eq!(
        field_args("RepositoryQuery", "affectedTasks"),
        BTreeSet::from(["base", "head", "tasks", "filter", "taskFilter"])
    );

    for required_pkg_field in [
        "name",
        "path",
        "tasks",
        "directDependencies",
        "indirectDependencies",
        "allDependencies",
        "directDependents",
        "indirectDependents",
        "allDependents",
    ] {
        assert!(
            field_names("Package").contains(required_pkg_field),
            "missing Package field `{required_pkg_field}`"
        );
        assert!(
            field_names("ChangedPackage").contains(required_pkg_field),
            "missing ChangedPackage field `{required_pkg_field}`"
        );
    }
    assert!(field_names("ChangedPackage").contains("reason"));

    for required_task_field in [
        "name",
        "fullName",
        "package",
        "script",
        "command",
        "directDependencies",
        "indirectDependencies",
        "allDependencies",
        "directDependents",
        "allDependents",
    ] {
        assert!(
            field_names("RepositoryTask").contains(required_task_field),
            "missing RepositoryTask field `{required_task_field}`"
        );
        assert!(
            field_names("ChangedTask").contains(required_task_field),
            "missing ChangedTask field `{required_task_field}`"
        );
    }
    assert!(field_names("ChangedTask").contains("reason"));

    assert_eq!(
        union_members("PackageChangeReason"),
        BTreeSet::from([
            "AllPackagesChanged",
            "ConservativeRootLockfileChanged",
            "DefaultGlobalFileChanged",
            "DependencyChanged",
            "DependentChanged",
            "FileChanged",
            "GitRefNotFound",
            "GlobalDepsChanged",
            "InFilteredDirectory",
            "IncludedByFilter",
            "LockfileChangeDetectionFailed",
            "LockfileChanged",
            "LockfileChangedWithoutDetails",
            "NonPackageFileChanged",
            "RootInternalDepChanged",
            "RootTask",
            "ScmError",
        ])
    );
    assert_eq!(
        union_members("TaskChangeReason"),
        BTreeSet::from([
            "TaskAllChanged",
            "TaskDependencyTaskChanged",
            "TaskFileChanged",
            "TaskGlobalDepsChanged",
            "TaskGlobalFileChanged",
            "TaskPackageDependencyChanged",
        ])
    );
}
