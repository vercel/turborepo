use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    path::Path,
    sync::{Arc, Mutex},
};

use serde_json::Value;
use turbopath::{AbsoluteSystemPath, AnchoredSystemPathBuf};
use turborepo_query_api::{
    AffectedPackagesError, AffectedQueryRequest, BoundariesFuture, Error, QueryPackage,
    QueryPackageDetail, QueryRun, QueryTaskId, SCHEMA_QUERY, TaskHashesFuture,
};
use turborepo_repository::{
    change_mapper::{AllPackageChangeReason, PackageInclusionReason},
    discovery::{DiscoveryResponse, WorkspaceData},
    package_graph::{PackageGraph, PackageName},
    package_json::PackageJson,
    package_manager::JsPackageManager,
    test_support::StaticPackageDiscovery,
};
use turborepo_run_context::Workspace;
use turborepo_scm::SCM;
use turborepo_style::ColorConfig;
use turborepo_task_graph::{Building, Built, TaskGraph, TaskNode};
use turborepo_task_id::TaskId;
use turborepo_turbo_json::{TurboJson, TurboJsonLoader};
use turborepo_types::{TaskCommandOverride, TaskDefinition, TaskInputChanges};

use crate::{
    execute_affected_packages, execute_affected_tasks, execute_query,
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

#[derive(Debug, Clone, Eq, PartialEq)]
struct NormalizedTaskRelationships {
    name: String,
    full_name: String,
    direct_dependencies: Vec<String>,
    indirect_dependencies: Vec<String>,
    all_dependencies: Vec<String>,
    direct_dependents: Vec<String>,
    all_dependents: Vec<String>,
}

#[derive(Debug, Clone, Eq, PartialEq)]
struct NormalizedAffectedPackage {
    name: String,
    path: String,
    reason_typename: String,
}

#[derive(Debug, Clone, Eq, PartialEq)]
struct NormalizedAffectedTask {
    name: String,
    full_name: String,
    package_name: String,
    reason_typename: String,
}

struct ParityRun {
    workspace: Workspace,
    engine: TaskGraph<Built, TaskDefinition>,
    affected_packages: HashMap<PackageName, PackageInclusionReason>,
    changed_files: HashSet<AnchoredSystemPathBuf>,
    fail_affected: bool,
    recorded_calls: Arc<Mutex<Vec<String>>>,
}

impl ParityRun {
    fn query_task_id(task_id: &TaskId<'_>) -> QueryTaskId {
        QueryTaskId::new(task_id.package(), task_id.task())
    }

    fn engine_task_id(task_id: &QueryTaskId) -> TaskId<'static> {
        TaskId::from_static(task_id.package.clone(), task_id.task.clone())
    }

    fn query_task_nodes<'a>(nodes: impl IntoIterator<Item = &'a TaskNode>) -> Vec<QueryTaskId> {
        nodes
            .into_iter()
            .filter_map(|node| match node {
                TaskNode::Root => None,
                TaskNode::Task(task_id) => Some(Self::query_task_id(task_id)),
            })
            .collect()
    }

    fn disabled_ecosystem_error() -> AffectedPackagesError {
        AffectedPackagesError::PackageInDisabledEcosystem {
            name: "missing-eco".to_string(),
            help: "enable ecosystem support".to_string(),
        }
    }
}

impl QueryRun for ParityRun {
    fn workspace(&self) -> &Workspace {
        &self.workspace
    }

    fn package_tags(&self, _package: &PackageName) -> Vec<String> {
        Vec::new()
    }

    fn task_ids(&self) -> Vec<QueryTaskId> {
        self.engine.task_ids().map(Self::query_task_id).collect()
    }

    fn task_ids_for_package(&self, package: &str) -> Vec<QueryTaskId> {
        self.engine
            .task_ids_for_packages(&HashSet::from([PackageName::from(package)]))
            .iter()
            .map(Self::query_task_id)
            .collect()
    }

    fn task_definition(&self, task_id: &QueryTaskId) -> Option<&TaskDefinition> {
        self.engine.task_definition(&Self::engine_task_id(task_id))
    }

    fn task_dependencies(&self, task_id: &QueryTaskId) -> Vec<QueryTaskId> {
        Self::query_task_nodes(
            self.engine
                .dependencies(&Self::engine_task_id(task_id))
                .into_iter()
                .flatten(),
        )
    }

    fn task_dependents(&self, task_id: &QueryTaskId) -> Vec<QueryTaskId> {
        Self::query_task_nodes(
            self.engine
                .dependents(&Self::engine_task_id(task_id))
                .into_iter()
                .flatten(),
        )
    }

    fn transitive_task_dependencies(&self, task_id: &QueryTaskId) -> Vec<QueryTaskId> {
        Self::query_task_nodes(
            self.engine
                .transitive_dependencies(&Self::engine_task_id(task_id)),
        )
    }

    fn transitive_task_dependents(&self, task_id: &QueryTaskId) -> Vec<QueryTaskId> {
        Self::query_task_nodes(
            self.engine
                .transitive_dependents(&Self::engine_task_id(task_id)),
        )
    }

    fn collect_task_dependencies(&self, task_ids: &HashSet<QueryTaskId>) -> HashSet<QueryTaskId> {
        let task_ids = task_ids.iter().map(Self::engine_task_id).collect();
        self.engine
            .collect_task_dependencies(&task_ids)
            .iter()
            .map(Self::query_task_id)
            .collect()
    }

    fn collect_task_dependents(&self, task_ids: &HashSet<QueryTaskId>) -> HashSet<QueryTaskId> {
        let task_ids = task_ids.iter().map(Self::engine_task_id).collect();
        self.engine
            .collect_task_dependents(&task_ids)
            .iter()
            .map(Self::query_task_id)
            .collect()
    }

    fn calculate_affected_packages(
        &self,
        base: Option<String>,
        head: Option<String>,
    ) -> Result<HashMap<PackageName, PackageInclusionReason>, AffectedPackagesError> {
        self.recorded_calls
            .lock()
            .unwrap()
            .push(format!("calculate_affected_packages:{base:?}:{head:?}"));
        if self.fail_affected {
            return Err(Self::disabled_ecosystem_error());
        }
        Ok(self.affected_packages.clone())
    }

    fn changed_files(
        &self,
        base: Option<&str>,
        head: Option<&str>,
    ) -> Result<TaskInputChanges, AffectedPackagesError> {
        self.recorded_calls
            .lock()
            .unwrap()
            .push(format!("changed_files:{base:?}:{head:?}"));
        if self.fail_affected {
            return Err(Self::disabled_ecosystem_error());
        }
        Ok(TaskInputChanges::from_tracked(self.changed_files.clone()))
    }

    fn match_tasks_against_changed_files(
        &self,
        changed_files: &TaskInputChanges,
    ) -> Result<HashMap<QueryTaskId, String>, AffectedPackagesError> {
        turborepo_task_graph::match_tasks_against_changed_files(
            &self.engine,
            self.workspace.pkg_dep_graph(),
            changed_files,
        )
        .map(|matched| {
            matched
                .into_iter()
                .map(|(task_id, file)| (Self::query_task_id(&task_id), file))
                .collect()
        })
        .map_err(|error| AffectedPackagesError::Affectedness(Box::new(error)))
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

fn build_diamond_engine() -> TaskGraph<Built, TaskDefinition> {
    let tasks = [
        (TaskId::new("//", "lint"), TaskDefinition::default()),
        (TaskId::new("web", "build"), TaskDefinition::default()),
        (TaskId::new("web", "test"), TaskDefinition::default()),
        (TaskId::new("web", "check"), TaskDefinition::default()),
        (
            TaskId::new("web", "local-command"),
            TaskDefinition {
                command: Some(TaskCommandOverride::Argv(vec![
                    "echo".to_string(),
                    "local".to_string(),
                ])),
                ..Default::default()
            },
        ),
        (
            TaskId::new("web", "optout"),
            TaskDefinition {
                command: Some(TaskCommandOverride::OptOut),
                ..Default::default()
            },
        ),
        (
            TaskId::new("web", "all"),
            TaskDefinition {
                command: Some(TaskCommandOverride::Aggregate),
                ..Default::default()
            },
        ),
        (TaskId::new("ui", "build"), TaskDefinition::default()),
        (TaskId::new("utils", "build"), TaskDefinition::default()),
        (TaskId::new("core", "build"), TaskDefinition::default()),
    ];
    let edges = [
        (TaskId::new("web", "test"), TaskId::new("web", "build")),
        (TaskId::new("web", "all"), TaskId::new("web", "build")),
        (TaskId::new("web", "build"), TaskId::new("ui", "build")),
        (TaskId::new("web", "build"), TaskId::new("utils", "build")),
        (TaskId::new("ui", "build"), TaskId::new("core", "build")),
        (TaskId::new("utils", "build"), TaskId::new("core", "build")),
    ];

    let mut engine: TaskGraph<Building, TaskDefinition> = TaskGraph::new();
    for (task_id, definition) in tasks {
        engine.get_index(&task_id);
        engine.add_definition(task_id, definition);
    }
    for (from, to) in edges {
        let from_idx = engine.get_index(&from);
        let to_idx = engine.get_index(&to);
        engine.task_graph_mut().add_edge(from_idx, to_idx, ());
    }
    engine.seal()
}

fn make_parity_run_with_graph(
    root: &AbsoluteSystemPath,
    graph: Arc<PackageGraph>,
    affected_packages: HashMap<PackageName, PackageInclusionReason>,
    changed_files: HashSet<AnchoredSystemPathBuf>,
    fail_affected: bool,
) -> Arc<ParityRun> {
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
        engine: build_diamond_engine(),
        affected_packages,
        changed_files,
        fail_affected,
        recorded_calls: Default::default(),
    })
}

async fn make_parity_run(
    root: &AbsoluteSystemPath,
    affected_packages: HashMap<PackageName, PackageInclusionReason>,
    changed_files: HashSet<AnchoredSystemPathBuf>,
    fail_affected: bool,
) -> Arc<ParityRun> {
    let graph = Arc::new(build_diamond_graph(root).await);
    make_parity_run_with_graph(root, graph, affected_packages, changed_files, fail_affected)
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
        .map(|task| NormalizedTask {
            name: task["name"].as_str().unwrap().to_string(),
            full_name: task["fullName"].as_str().unwrap().to_string(),
            command: task["command"].as_str().map(str::to_string),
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

fn normalize_affected_packages(value: &Value) -> Vec<NormalizedAffectedPackage> {
    let collection = &value["data"]["affectedPackages"];
    let items = collection["items"].as_array().unwrap();
    assert_eq!(collection["length"].as_u64().unwrap() as usize, items.len());
    items
        .iter()
        .map(|item| NormalizedAffectedPackage {
            name: item["name"].as_str().unwrap().to_string(),
            path: item["path"].as_str().unwrap().to_string(),
            reason_typename: item["reason"]["__typename"].as_str().unwrap().to_string(),
        })
        .collect()
}

fn normalize_affected_tasks(value: &Value) -> Vec<NormalizedAffectedTask> {
    let collection = &value["data"]["affectedTasks"];
    let items = collection["items"].as_array().unwrap();
    assert_eq!(collection["length"].as_u64().unwrap() as usize, items.len());
    items
        .iter()
        .map(|item| NormalizedAffectedTask {
            name: item["name"].as_str().unwrap().to_string(),
            full_name: item["fullName"].as_str().unwrap().to_string(),
            package_name: item["package"]["name"].as_str().unwrap().to_string(),
            reason_typename: item["reason"]["__typename"].as_str().unwrap().to_string(),
        })
        .collect()
}

fn anchored(path: &str) -> AnchoredSystemPathBuf {
    AnchoredSystemPathBuf::from_system_path(Path::new(path)).unwrap()
}

fn graphql_package_filter_arg(packages: &[String]) -> String {
    match packages {
        [] => String::new(),
        [name] => format!(r#", filter: {{ equal: {{ field: NAME, value: "{name}" }} }}"#),
        many => {
            let clauses: Vec<_> = many
                .iter()
                .map(|name| format!(r#"{{ equal: {{ field: NAME, value: "{name}" }} }}"#))
                .collect();
            format!(", filter: {{ or: [{}] }}", clauses.join(", "))
        }
    }
}

#[tokio::test]
async fn package_listing_and_detail_parity_match_independent_expectations() {
    let tmp = tempfile::tempdir().unwrap();
    let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
    let run = make_parity_run(root, HashMap::new(), HashSet::new(), false).await;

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
                task["script"].as_str().map(str::to_string),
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
    assert_eq!(gql_missing_json["data"], Value::Null);
    assert_eq!(gql_missing.errors.len(), 1);
    assert_eq!(gql_missing.errors[0].message, typed_err.to_string());
}

#[tokio::test]
async fn package_and_task_relationships_parity_match_independent_expectations() {
    let tmp = tempfile::tempdir().unwrap();
    let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
    let run = make_parity_run(root, HashMap::new(), HashSet::new(), false).await;

    let expected_pkg_rels = BTreeMap::from([
        (
            "//",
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
            "core",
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
            "docs",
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
            "ui",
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
            "utils",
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
            "web",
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

    let all_names: Vec<String> = expected_pkg_rels
        .keys()
        .map(|name| (*name).to_string())
        .collect();
    let typed_details = package_details(run.clone(), all_names).unwrap();

    let gql_rels = execute_valid_graphql(
        run.clone(),
        r#"{
            packages {
                length
                items {
                    name
                    directDependencies { length items { name } }
                    indirectDependencies { length items { name } }
                    allDependencies { length items { name } }
                    directDependents { length items { name } }
                    indirectDependents { length items { name } }
                    allDependents { length items { name } }
                }
            }
            packageGraph {
                nodes { length items { name } }
                edges { length items { source target } }
            }
        }"#,
        None,
    )
    .await;

    let gql_pkg_rels: BTreeMap<String, NormalizedPackageRelationships> = gql_rels["data"]
        ["packages"]["items"]
        .as_array()
        .unwrap()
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

    for (typed_detail, (&expected_name, expected_rel)) in
        typed_details.iter().zip(expected_pkg_rels.iter())
    {
        assert_eq!(typed_detail.name, expected_name);
        assert_eq!(
            typed_detail.all_dependencies, expected_rel.all_dependencies,
            "typed all_dependencies mismatch for {expected_name}"
        );
        assert_eq!(
            typed_detail.all_dependents, expected_rel.all_dependents,
            "typed all_dependents mismatch for {expected_name}"
        );
        let actual_gql = &gql_pkg_rels[expected_name];
        assert_eq!(
            actual_gql, expected_rel,
            "GraphQL package relationships mismatch for {expected_name}"
        );

        // Relationship partition invariant: direct and indirect are disjoint and union
        // to all.
        let direct_deps: BTreeSet<_> = actual_gql.direct_dependencies.iter().collect();
        let indirect_deps: BTreeSet<_> = actual_gql.indirect_dependencies.iter().collect();
        let all_deps: BTreeSet<_> = actual_gql.all_dependencies.iter().collect();
        assert!(direct_deps.is_disjoint(&indirect_deps));
        assert_eq!(&direct_deps | &indirect_deps, all_deps);

        let direct_rdeps: BTreeSet<_> = actual_gql.direct_dependents.iter().collect();
        let indirect_rdeps: BTreeSet<_> = actual_gql.indirect_dependents.iter().collect();
        let all_rdeps: BTreeSet<_> = actual_gql.all_dependents.iter().collect();
        assert!(direct_rdeps.is_disjoint(&indirect_rdeps));
        assert_eq!(&direct_rdeps | &indirect_rdeps, all_rdeps);
    }

    // `packageGraph` nodes exclude root `//` and its edges match the direct
    // workspace edges.
    assert_eq!(
        strings_from_items(&gql_rels["data"]["packageGraph"]["nodes"], "name"),
        vec!["core", "docs", "ui", "utils", "web"]
    );
    let mut graph_edges: Vec<(String, String)> = gql_rels["data"]["packageGraph"]["edges"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|edge| {
            (
                edge["source"].as_str().unwrap().to_string(),
                edge["target"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    graph_edges.sort();
    assert_eq!(
        graph_edges,
        vec![
            ("ui".to_string(), "core".to_string()),
            ("utils".to_string(), "core".to_string()),
            ("web".to_string(), "ui".to_string()),
            ("web".to_string(), "utils".to_string()),
        ]
    );

    // Count predicates agree with the relationship sizes.
    let predicate_counts = execute_valid_graphql(
        run.clone(),
        r#"{
            indirectDepOne: packages(filter: { equal: { field: INDIRECT_DEPENDENCY_COUNT, value: 1 } }) {
                length items { name }
            }
            allDepsThree: packages(filter: { equal: { field: ALL_DEPENDENCY_COUNT, value: 3 } }) {
                length items { name }
            }
            indirectRdepOne: packages(filter: { equal: { field: INDIRECT_DEPENDENT_COUNT, value: 1 } }) {
                length items { name }
            }
            allRdepsThree: packages(filter: { equal: { field: ALL_DEPENDENT_COUNT, value: 3 } }) {
                length items { name }
            }
        }"#,
        None,
    )
    .await;
    assert_eq!(
        strings_from_items(&predicate_counts["data"]["indirectDepOne"], "name"),
        vec!["web"]
    );
    assert_eq!(
        strings_from_items(&predicate_counts["data"]["allDepsThree"], "name"),
        vec!["web"]
    );
    assert_eq!(
        strings_from_items(&predicate_counts["data"]["indirectRdepOne"], "name"),
        vec!["core"]
    );
    assert_eq!(
        strings_from_items(&predicate_counts["data"]["allRdepsThree"], "name"),
        vec!["core"]
    );

    // Task identity and task relationships: compare QueryRun typed task graph vs
    // GraphQL `tasks`.
    let expected_task_rels = BTreeMap::from([
        (
            "core#build",
            NormalizedTaskRelationships {
                name: "build".to_string(),
                full_name: "core#build".to_string(),
                direct_dependencies: vec![],
                indirect_dependencies: vec![],
                all_dependencies: vec![],
                direct_dependents: vec!["ui#build".to_string(), "utils#build".to_string()],
                all_dependents: vec![
                    "ui#build".to_string(),
                    "utils#build".to_string(),
                    "web#all".to_string(),
                    "web#build".to_string(),
                    "web#test".to_string(),
                ],
            },
        ),
        (
            "ui#build",
            NormalizedTaskRelationships {
                name: "build".to_string(),
                full_name: "ui#build".to_string(),
                direct_dependencies: vec!["core#build".to_string()],
                indirect_dependencies: vec![],
                all_dependencies: vec!["core#build".to_string()],
                direct_dependents: vec!["web#build".to_string()],
                all_dependents: vec![
                    "web#all".to_string(),
                    "web#build".to_string(),
                    "web#test".to_string(),
                ],
            },
        ),
        (
            "web#build",
            NormalizedTaskRelationships {
                name: "build".to_string(),
                full_name: "web#build".to_string(),
                direct_dependencies: vec!["ui#build".to_string(), "utils#build".to_string()],
                indirect_dependencies: vec!["core#build".to_string()],
                all_dependencies: vec![
                    "core#build".to_string(),
                    "ui#build".to_string(),
                    "utils#build".to_string(),
                ],
                direct_dependents: vec!["web#all".to_string(), "web#test".to_string()],
                all_dependents: vec!["web#all".to_string(), "web#test".to_string()],
            },
        ),
        (
            "web#test",
            NormalizedTaskRelationships {
                name: "test".to_string(),
                full_name: "web#test".to_string(),
                direct_dependencies: vec!["web#build".to_string()],
                indirect_dependencies: vec![
                    "core#build".to_string(),
                    "ui#build".to_string(),
                    "utils#build".to_string(),
                ],
                all_dependencies: vec![
                    "core#build".to_string(),
                    "ui#build".to_string(),
                    "utils#build".to_string(),
                    "web#build".to_string(),
                ],
                direct_dependents: vec![],
                all_dependents: vec![],
            },
        ),
    ]);

    let gql_tasks = execute_valid_graphql(
        run.clone(),
        r#"{
            tasks {
                length
                items {
                    name
                    fullName
                    package { name }
                    directDependencies { length items { fullName } }
                    indirectDependencies { length items { fullName } }
                    allDependencies { length items { fullName } }
                    directDependents { length items { fullName } }
                    allDependents { length items { fullName } }
                }
            }
        }"#,
        None,
    )
    .await;

    let mut typed_task_ids: Vec<String> = run
        .task_ids()
        .into_iter()
        .map(|id| id.full_name())
        .collect();
    typed_task_ids.sort();
    let gql_task_ids = strings_from_items(&gql_tasks["data"]["tasks"], "fullName");
    let expected_all_task_ids = vec![
        "//#lint",
        "core#build",
        "ui#build",
        "utils#build",
        "web#all",
        "web#build",
        "web#check",
        "web#local-command",
        "web#optout",
        "web#test",
    ];
    assert_eq!(typed_task_ids, expected_all_task_ids);
    assert_eq!(gql_task_ids, expected_all_task_ids);

    let gql_task_map: BTreeMap<String, NormalizedTaskRelationships> = gql_tasks["data"]["tasks"]
        ["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| {
            let full_name = item["fullName"].as_str().unwrap().to_string();
            let pkg_name = item["package"]["name"].as_str().unwrap();
            let name = item["name"].as_str().unwrap().to_string();
            assert_eq!(full_name, QueryTaskId::new(pkg_name, &name).full_name());
            (
                full_name.clone(),
                NormalizedTaskRelationships {
                    name,
                    full_name,
                    direct_dependencies: strings_from_items(
                        &item["directDependencies"],
                        "fullName",
                    ),
                    indirect_dependencies: strings_from_items(
                        &item["indirectDependencies"],
                        "fullName",
                    ),
                    all_dependencies: strings_from_items(&item["allDependencies"], "fullName"),
                    direct_dependents: strings_from_items(&item["directDependents"], "fullName"),
                    all_dependents: strings_from_items(&item["allDependents"], "fullName"),
                },
            )
        })
        .collect();

    for (&task_key, expected) in &expected_task_rels {
        let (pkg, task) = task_key.split_once('#').unwrap();
        let id = QueryTaskId::new(pkg, task);
        let sorted_names = |ids: Vec<QueryTaskId>| -> Vec<String> {
            let mut names: Vec<_> = ids
                .into_iter()
                .filter(|other| other != &id)
                .map(|other| other.full_name())
                .collect();
            names.sort();
            names
        };
        let typed_direct_deps = sorted_names(run.task_dependencies(&id));
        let typed_all_deps = sorted_names(run.transitive_task_dependencies(&id));
        let direct_set: HashSet<_> = typed_direct_deps.iter().cloned().collect();
        let typed_indirect_deps: Vec<_> = typed_all_deps
            .iter()
            .filter(|dep| !direct_set.contains(*dep))
            .cloned()
            .collect();
        let typed_rel = NormalizedTaskRelationships {
            name: id.task.clone(),
            full_name: id.full_name(),
            direct_dependencies: typed_direct_deps,
            indirect_dependencies: typed_indirect_deps,
            all_dependencies: typed_all_deps,
            direct_dependents: sorted_names(run.task_dependents(&id)),
            all_dependents: sorted_names(run.transitive_task_dependents(&id)),
        };

        assert_eq!(&typed_rel, expected, "typed task rels for {task_key}");
        assert_eq!(
            &gql_task_map[task_key], expected,
            "GraphQL task rels for {task_key}"
        );
    }
}

#[tokio::test]
async fn affected_packages_and_tasks_typed_vs_graphql_parity() {
    let tmp = tempfile::tempdir().unwrap();
    let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
    let affected_packages = HashMap::from([
        (
            PackageName::from("core"),
            PackageInclusionReason::FileChanged {
                file: anchored("packages/core/index.ts"),
            },
        ),
        (
            PackageName::from("ui"),
            PackageInclusionReason::DependencyChanged {
                dependency: PackageName::from("core"),
            },
        ),
        (
            PackageName::from("web"),
            PackageInclusionReason::DependencyChanged {
                dependency: PackageName::from("ui"),
            },
        ),
    ]);
    let changed_files = HashSet::from([anchored("packages/core/index.ts")]);
    let run = make_parity_run(root, affected_packages, changed_files, false).await;

    let pkg_cases: &[(&[&str], Vec<NormalizedAffectedPackage>)] = &[
        (
            &[],
            vec![
                NormalizedAffectedPackage {
                    name: "core".to_string(),
                    path: "packages/core".to_string(),
                    reason_typename: "FileChanged".to_string(),
                },
                NormalizedAffectedPackage {
                    name: "ui".to_string(),
                    path: "packages/ui".to_string(),
                    reason_typename: "DependencyChanged".to_string(),
                },
                NormalizedAffectedPackage {
                    name: "web".to_string(),
                    path: "apps/web".to_string(),
                    reason_typename: "DependencyChanged".to_string(),
                },
            ],
        ),
        (
            &["ui"],
            vec![NormalizedAffectedPackage {
                name: "ui".to_string(),
                path: "packages/ui".to_string(),
                reason_typename: "DependencyChanged".to_string(),
            }],
        ),
        (
            &["web", "core"],
            vec![
                NormalizedAffectedPackage {
                    name: "core".to_string(),
                    path: "packages/core".to_string(),
                    reason_typename: "FileChanged".to_string(),
                },
                NormalizedAffectedPackage {
                    name: "web".to_string(),
                    path: "apps/web".to_string(),
                    reason_typename: "DependencyChanged".to_string(),
                },
            ],
        ),
        (&["docs"], vec![]),
    ];

    for (packages, expected) in pkg_cases {
        let packages: Vec<String> = packages.iter().map(|p| (*p).to_string()).collect();
        run.recorded_calls.lock().unwrap().clear();
        let typed = execute_affected_packages(
            run.clone(),
            AffectedQueryRequest {
                base: Some("origin/main".to_string()),
                head: Some("HEAD".to_string()),
                packages: packages.clone(),
                tasks: vec![],
            },
        )
        .unwrap();
        assert!(typed.errors.is_empty());
        let typed_calls = std::mem::take(&mut *run.recorded_calls.lock().unwrap());

        let filter_arg = graphql_package_filter_arg(&packages);
        let query = format!(
            r#"{{ affectedPackages(base: "origin/main", head: "HEAD"{filter_arg}) {{ items {{ name path reason {{ __typename }} }} length }} }}"#
        );
        let gql_json = execute_valid_graphql(run.clone(), &query, None).await;
        let gql_calls = std::mem::take(&mut *run.recorded_calls.lock().unwrap());

        let typed_json: Value = serde_json::from_str(&typed.result_json).unwrap();
        assert_eq!(typed_calls, gql_calls);
        assert_eq!(
            typed_calls,
            vec![r#"calculate_affected_packages:Some("origin/main"):Some("HEAD")"#]
        );
        assert_eq!(typed_json, gql_json);
        assert_eq!(normalize_affected_packages(&typed_json), *expected);
        assert_eq!(normalize_affected_packages(&gql_json), *expected);
    }

    let task_cases: &[(&[&str], &[&str], Vec<NormalizedAffectedTask>)] = &[
        (
            &[],
            &[],
            vec![
                NormalizedAffectedTask {
                    name: "lint".to_string(),
                    full_name: "//#lint".to_string(),
                    package_name: "//".to_string(),
                    reason_typename: "TaskFileChanged".to_string(),
                },
                NormalizedAffectedTask {
                    name: "build".to_string(),
                    full_name: "core#build".to_string(),
                    package_name: "core".to_string(),
                    reason_typename: "TaskFileChanged".to_string(),
                },
                NormalizedAffectedTask {
                    name: "build".to_string(),
                    full_name: "ui#build".to_string(),
                    package_name: "ui".to_string(),
                    reason_typename: "TaskDependencyTaskChanged".to_string(),
                },
                NormalizedAffectedTask {
                    name: "build".to_string(),
                    full_name: "utils#build".to_string(),
                    package_name: "utils".to_string(),
                    reason_typename: "TaskDependencyTaskChanged".to_string(),
                },
                NormalizedAffectedTask {
                    name: "all".to_string(),
                    full_name: "web#all".to_string(),
                    package_name: "web".to_string(),
                    reason_typename: "TaskDependencyTaskChanged".to_string(),
                },
                NormalizedAffectedTask {
                    name: "build".to_string(),
                    full_name: "web#build".to_string(),
                    package_name: "web".to_string(),
                    reason_typename: "TaskDependencyTaskChanged".to_string(),
                },
                NormalizedAffectedTask {
                    name: "local-command".to_string(),
                    full_name: "web#local-command".to_string(),
                    package_name: "web".to_string(),
                    reason_typename: "TaskAllChanged".to_string(),
                },
                NormalizedAffectedTask {
                    name: "test".to_string(),
                    full_name: "web#test".to_string(),
                    package_name: "web".to_string(),
                    reason_typename: "TaskDependencyTaskChanged".to_string(),
                },
            ],
        ),
        (
            &["web#test"],
            &[],
            vec![
                NormalizedAffectedTask {
                    name: "build".to_string(),
                    full_name: "core#build".to_string(),
                    package_name: "core".to_string(),
                    reason_typename: "TaskFileChanged".to_string(),
                },
                NormalizedAffectedTask {
                    name: "build".to_string(),
                    full_name: "ui#build".to_string(),
                    package_name: "ui".to_string(),
                    reason_typename: "TaskDependencyTaskChanged".to_string(),
                },
                NormalizedAffectedTask {
                    name: "build".to_string(),
                    full_name: "utils#build".to_string(),
                    package_name: "utils".to_string(),
                    reason_typename: "TaskDependencyTaskChanged".to_string(),
                },
                NormalizedAffectedTask {
                    name: "build".to_string(),
                    full_name: "web#build".to_string(),
                    package_name: "web".to_string(),
                    reason_typename: "TaskDependencyTaskChanged".to_string(),
                },
                NormalizedAffectedTask {
                    name: "test".to_string(),
                    full_name: "web#test".to_string(),
                    package_name: "web".to_string(),
                    reason_typename: "TaskDependencyTaskChanged".to_string(),
                },
            ],
        ),
        (
            &["build"],
            &["ui", "core"],
            vec![
                NormalizedAffectedTask {
                    name: "build".to_string(),
                    full_name: "core#build".to_string(),
                    package_name: "core".to_string(),
                    reason_typename: "TaskFileChanged".to_string(),
                },
                NormalizedAffectedTask {
                    name: "build".to_string(),
                    full_name: "ui#build".to_string(),
                    package_name: "ui".to_string(),
                    reason_typename: "TaskDependencyTaskChanged".to_string(),
                },
            ],
        ),
    ];

    for (tasks, packages, expected) in task_cases {
        let tasks: Vec<String> = tasks.iter().map(|t| (*t).to_string()).collect();
        let packages: Vec<String> = packages.iter().map(|p| (*p).to_string()).collect();
        run.recorded_calls.lock().unwrap().clear();
        let typed = execute_affected_tasks(
            run.clone(),
            AffectedQueryRequest {
                base: Some("origin/main".to_string()),
                head: Some("HEAD".to_string()),
                packages: packages.clone(),
                tasks: tasks.clone(),
            },
        )
        .unwrap();
        assert!(typed.errors.is_empty());
        let typed_calls = std::mem::take(&mut *run.recorded_calls.lock().unwrap());

        let tasks_arg = if tasks.is_empty() {
            String::new()
        } else {
            let quoted: Vec<_> = tasks.iter().map(|t| format!(r#""{t}""#)).collect();
            format!(", tasks: [{}]", quoted.join(", "))
        };
        let filter_arg = graphql_package_filter_arg(&packages);
        let query = format!(
            r#"{{ affectedTasks(base: "origin/main", head: "HEAD"{tasks_arg}{filter_arg}) {{ items {{ name fullName package {{ name }} reason {{ __typename }} }} length }} }}"#
        );
        let gql_json = execute_valid_graphql(run.clone(), &query, None).await;
        let gql_calls = std::mem::take(&mut *run.recorded_calls.lock().unwrap());

        let typed_json: Value = serde_json::from_str(&typed.result_json).unwrap();
        assert_eq!(typed_calls, gql_calls);
        assert_eq!(typed_json, gql_json);
        assert_eq!(normalize_affected_tasks(&typed_json), *expected);
        assert_eq!(normalize_affected_tasks(&gql_json), *expected);
    }

    // Error response parity: typed affected errors produce the same GraphQL
    // envelope and location.
    let failing_run = make_parity_run(root, HashMap::new(), HashSet::new(), true).await;
    for (typed_result, gql_query, field) in [
        (
            execute_affected_packages(failing_run.clone(), AffectedQueryRequest::default())
                .unwrap(),
            "{ affectedPackages { items { name } length } }",
            "affectedPackages",
        ),
        (
            execute_affected_tasks(failing_run.clone(), AffectedQueryRequest::default()).unwrap(),
            "{ affectedTasks { items { fullName } length } }",
            "affectedTasks",
        ),
    ] {
        let gql_result = execute_query(failing_run.clone(), gql_query, None)
            .await
            .unwrap();
        let typed_json: Value = serde_json::from_str(&typed_result.result_json).unwrap();
        let gql_json: Value = serde_json::from_str(&gql_result.result_json).unwrap();
        let expected_message = "Failed to calculate affected packages: No package found with name \
                                'missing-eco' in workspace";

        assert_eq!(typed_json, gql_json);
        assert_eq!(typed_json["data"], Value::Null);
        assert_eq!(typed_json["errors"][0]["message"], expected_message);
        assert_eq!(typed_json["errors"][0]["path"], serde_json::json!([field]));
        assert_eq!(
            typed_json["errors"][0]["locations"],
            serde_json::json!([{ "line": 1, "column": 3 }])
        );
        assert_eq!(typed_result.errors.len(), 1);
        assert_eq!(gql_result.errors.len(), 1);
        assert_eq!(typed_result.errors[0].message, expected_message);
        assert_eq!(typed_result.errors[0].line, gql_result.errors[0].line);
        assert_eq!(typed_result.errors[0].column, gql_result.errors[0].column);
    }
}

#[tokio::test]
async fn change_reason_typenames_match_between_typed_and_graphql() {
    let tmp = tempfile::tempdir().unwrap();
    let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
    let graph = Arc::new(build_diamond_graph(root).await);

    let package_reason_cases = vec![
        (
            PackageInclusionReason::All(AllPackageChangeReason::GlobalDepsChanged {
                file: anchored("global.txt"),
            }),
            "GlobalDepsChanged",
        ),
        (
            PackageInclusionReason::All(AllPackageChangeReason::DefaultGlobalFileChanged {
                file: anchored("turbo.json"),
            }),
            "DefaultGlobalFileChanged",
        ),
        (
            PackageInclusionReason::All(AllPackageChangeReason::LockfileChangeDetectionFailed),
            "LockfileChangeDetectionFailed",
        ),
        (
            PackageInclusionReason::All(AllPackageChangeReason::LockfileChangedWithoutDetails),
            "LockfileChangedWithoutDetails",
        ),
        (
            PackageInclusionReason::All(AllPackageChangeReason::RootInternalDepChanged {
                root_internal_dep: PackageName::from("core"),
            }),
            "RootInternalDepChanged",
        ),
        (
            PackageInclusionReason::RootInternalDepChanged {
                root_internal_dep: PackageName::from("core"),
            },
            "RootInternalDepChanged",
        ),
        (
            PackageInclusionReason::All(AllPackageChangeReason::GitRefNotFound {
                from_ref: Some("origin/main".to_string()),
                to_ref: Some("HEAD".to_string()),
            }),
            "GitRefNotFound",
        ),
        (
            PackageInclusionReason::All(AllPackageChangeReason::ScmError {
                error: "git diff failed".to_string(),
            }),
            "ScmError",
        ),
        (
            PackageInclusionReason::All(AllPackageChangeReason::ConservativeFallback),
            "AllPackagesChanged",
        ),
        (
            PackageInclusionReason::IncludedByFilter {
                filters: vec!["core".to_string()],
            },
            "IncludedByFilter",
        ),
        (
            PackageInclusionReason::RootTask {
                task: "lint".to_string(),
            },
            "RootTask",
        ),
        (
            PackageInclusionReason::ConservativeRootLockfileChanged,
            "ConservativeRootLockfileChanged",
        ),
        (
            PackageInclusionReason::LockfileChanged {
                removed: Vec::new(),
                added: Vec::new(),
            },
            "LockfileChanged",
        ),
        (
            PackageInclusionReason::DependencyChanged {
                dependency: PackageName::from("core"),
            },
            "DependencyChanged",
        ),
        (
            PackageInclusionReason::DependentChanged {
                dependent: PackageName::from("web"),
            },
            "DependentChanged",
        ),
        (
            PackageInclusionReason::FileChanged {
                file: anchored("packages/core/index.ts"),
            },
            "FileChanged",
        ),
        (
            PackageInclusionReason::InFilteredDirectory {
                directory: anchored("packages/core"),
            },
            "InFilteredDirectory",
        ),
    ];

    for (reason, expected_typename) in package_reason_cases {
        let run = make_parity_run_with_graph(
            root,
            graph.clone(),
            HashMap::from([(PackageName::from("core"), reason)]),
            HashSet::new(),
            false,
        );
        let typed =
            execute_affected_packages(run.clone(), AffectedQueryRequest::default()).unwrap();
        let typed_json: Value = serde_json::from_str(&typed.result_json).unwrap();
        let gql_json = execute_valid_graphql(
            run,
            "{ affectedPackages { items { name path reason { __typename } } length } }",
            None,
        )
        .await;

        assert_eq!(typed_json, gql_json, "mismatch for {expected_typename}");
        assert_eq!(
            normalize_affected_packages(&typed_json),
            vec![NormalizedAffectedPackage {
                name: "core".to_string(),
                path: "packages/core".to_string(),
                reason_typename: expected_typename.to_string(),
            }]
        );
    }

    struct TaskReasonCase {
        affected_pkgs: HashMap<PackageName, PackageInclusionReason>,
        files: HashSet<AnchoredSystemPathBuf>,
        target_task: &'static str,
        expected_typename: &'static str,
    }

    // All 6 TaskChangeReason union members via typed vs GraphQL `affectedTasks`.
    let task_reason_cases = vec![
        TaskReasonCase {
            affected_pkgs: HashMap::from([(
                PackageName::from("core"),
                PackageInclusionReason::FileChanged {
                    file: anchored("packages/core/index.ts"),
                },
            )]),
            files: HashSet::from([anchored("packages/core/index.ts")]),
            target_task: "core#build",
            expected_typename: "TaskFileChanged",
        },
        TaskReasonCase {
            affected_pkgs: HashMap::from([(
                PackageName::from("core"),
                PackageInclusionReason::FileChanged {
                    file: anchored("packages/core/index.ts"),
                },
            )]),
            files: HashSet::from([anchored("packages/core/index.ts")]),
            target_task: "ui#build",
            expected_typename: "TaskDependencyTaskChanged",
        },
        TaskReasonCase {
            affected_pkgs: HashMap::from([(
                PackageName::from("core"),
                PackageInclusionReason::LockfileChanged {
                    removed: Vec::new(),
                    added: Vec::new(),
                },
            )]),
            files: HashSet::new(),
            target_task: "core#build",
            expected_typename: "TaskPackageDependencyChanged",
        },
        TaskReasonCase {
            affected_pkgs: HashMap::from([(
                PackageName::from("core"),
                PackageInclusionReason::All(AllPackageChangeReason::DefaultGlobalFileChanged {
                    file: anchored("turbo.json"),
                }),
            )]),
            files: HashSet::new(),
            target_task: "core#build",
            expected_typename: "TaskGlobalFileChanged",
        },
        TaskReasonCase {
            affected_pkgs: HashMap::from([(
                PackageName::from("core"),
                PackageInclusionReason::All(AllPackageChangeReason::GlobalDepsChanged {
                    file: anchored("global.txt"),
                }),
            )]),
            files: HashSet::new(),
            target_task: "core#build",
            expected_typename: "TaskGlobalDepsChanged",
        },
        TaskReasonCase {
            affected_pkgs: HashMap::from([(
                PackageName::from("core"),
                PackageInclusionReason::All(AllPackageChangeReason::ConservativeFallback),
            )]),
            files: HashSet::new(),
            target_task: "core#build",
            expected_typename: "TaskAllChanged",
        },
    ];

    for TaskReasonCase {
        affected_pkgs,
        files,
        target_task,
        expected_typename,
    } in task_reason_cases
    {
        let run = make_parity_run_with_graph(root, graph.clone(), affected_pkgs, files, false);
        let typed = execute_affected_tasks(run.clone(), AffectedQueryRequest::default()).unwrap();
        let typed_json: Value = serde_json::from_str(&typed.result_json).unwrap();
        let gql_json = execute_valid_graphql(
            run,
            "{ affectedTasks { items { name fullName package { name } reason { __typename } } \
             length } }",
            None,
        )
        .await;

        assert_eq!(typed_json, gql_json, "mismatch for {expected_typename}");
        let items = normalize_affected_tasks(&typed_json);
        let found = items
            .iter()
            .find(|item| item.full_name == target_task)
            .unwrap_or_else(|| panic!("expected {target_task} in {items:?}"));
        assert_eq!(found.reason_typename, expected_typename);
    }
}

#[tokio::test]
async fn schema_introspection_covers_typed_and_graphql_parity_contracts() {
    let tmp = tempfile::tempdir().unwrap();
    let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
    let run = make_parity_run(root, HashMap::new(), HashSet::new(), false).await;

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
